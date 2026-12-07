//! Query refinement checks and hit-list narrowing.
//!
//! When a user types another character or adds a filter (`foo` -> `foob`,
//! `foo` -> `foo ext:rs`), every match of the new query is guaranteed to be
//! among the hits of the previous query. Filtering the previous sorted hit
//! list directly preserves any sort order (name, size, date, folder,
//! ascending or descending) and runs in microseconds instead of scanning
//! the whole index.

use ferrow_index::{Index, SortStatus, fold_name};
use memchr::memmem;
use rayon::prelude::*;

use crate::matcher::{EntryMatcher, Matcher, Scratch};
use crate::{BLOCK_SIZE, CANCEL_INTERVAL, CancelToken, Expr, Pattern, Query, SearchResult, Term};

/// One entry id from either a primary index (`secondary: false`) or an
/// overlaid secondary index (`secondary: true`, e.g. `ferrowd`'s live delta).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaggedHit {
    pub secondary: bool,
    pub id: u32,
}

/// Returns `true` only when every entry matching `next` is guaranteed to also
/// match `prev` on any index.
///
/// Conservative: returns `false` for non-conjunctive `prev` expressions
/// (unless semantically identical), negated literal extensions, regexes,
/// wildcards, or anything whose subset relationship is not syntactically
/// airtight.
pub fn is_refinement(prev: &Query, next: &Query) -> bool {
    if queries_semantically_eq(prev, next) {
        return true;
    }
    if prev.terms.is_empty() && prev.expression.is_none() {
        return true;
    }
    let Some(prev_terms) = pure_conjuncts(prev) else {
        return false;
    };
    if prev_terms.is_empty() {
        return true;
    }
    let next_terms = guaranteed_conjuncts(next);
    if next_terms.is_empty() {
        return false;
    }
    prev_terms
        .iter()
        .all(|p| next_terms.iter().any(|q| term_implies(p, q)))
}

fn queries_semantically_eq(a: &Query, b: &Query) -> bool {
    if a.terms.len() != b.terms.len() || a.expression != b.expression {
        return false;
    }
    a.terms
        .iter()
        .zip(&b.terms)
        .all(|(x, y)| term_semantically_eq(x, y))
}

fn term_semantically_eq(a: &Term, b: &Term) -> bool {
    a.negated == b.negated
        && a.case_sensitive == b.case_sensitive
        && a.path == b.path
        && a.wholeword == b.wholeword
        && a.directory == b.directory
        && a.pattern == b.pattern
        && a.text == b.text
}

/// Extracts all terms when `query` is a pure conjunction (AND of terms).
/// Returns `None` if `query` contains any OR or expression-level NOT.
fn pure_conjuncts(query: &Query) -> Option<Vec<&Term>> {
    match &query.expression {
        None => Some(query.terms.iter().collect()),
        Some(expr) => {
            let mut out = Vec::new();
            collect_pure_and(expr, &query.terms, &mut out).then_some(out)
        }
    }
}

fn collect_pure_and<'a>(expr: &Expr, terms: &'a [Term], out: &mut Vec<&'a Term>) -> bool {
    match expr {
        Expr::Term(i) => match terms.get(*i) {
            Some(t) => {
                out.push(t);
                true
            }
            None => false,
        },
        Expr::And(children) => children.iter().all(|c| collect_pure_and(c, terms, out)),
        Expr::Or(_) | Expr::Not(_) => false,
    }
}

/// Extracts top-level terms that MUST hold for every entry matching `query`.
/// Sibling OR/NOT subexpressions inside a top-level AND only add further
/// restrictions, so their sibling `Expr::Term` nodes remain guaranteed.
fn guaranteed_conjuncts(query: &Query) -> Vec<&Term> {
    match &query.expression {
        None => query.terms.iter().collect(),
        Some(expr) => {
            let mut out = Vec::new();
            collect_guaranteed(expr, &query.terms, &mut out);
            out
        }
    }
}

fn collect_guaranteed<'a>(expr: &Expr, terms: &'a [Term], out: &mut Vec<&'a Term>) {
    match expr {
        Expr::Term(i) => {
            if let Some(t) = terms.get(*i) {
                out.push(t);
            }
        }
        Expr::And(children) => {
            for c in children {
                collect_guaranteed(c, terms, out);
            }
        }
        Expr::Or(_) | Expr::Not(_) => {}
    }
}

/// Returns `true` when every entry matching `q` is guaranteed to also match `p`.
fn term_implies(p: &Term, q: &Term) -> bool {
    if term_semantically_eq(p, q) {
        return true;
    }
    if p.negated || q.negated || p.wholeword || q.wholeword {
        return false;
    }
    if !matches!(p.pattern, Pattern::Literal) || !matches!(q.pattern, Pattern::Literal) {
        return false;
    }
    if p.path != q.path {
        return false;
    }
    if p.directory.is_some() && p.directory != q.directory {
        return false;
    }
    if p.case_sensitive {
        return q.case_sensitive && q.text.contains(&p.text);
    }
    if q.case_sensitive {
        // ASCII case-folding is byte-for-byte 1:1 with to_ascii_lowercase.
        // Stay conservative on non-ASCII case-sensitive refinements.
        if !p.text.is_ascii() || !q.text.is_ascii() {
            return false;
        }
        return q
            .text
            .to_ascii_lowercase()
            .contains(&p.text.to_ascii_lowercase());
    }
    let mut fp = Vec::new();
    let mut fq = Vec::new();
    fold_name(p.text.as_bytes(), &mut fp);
    fold_name(q.text.as_bytes(), &mut fq);
    memmem::find(&fq, &fp).is_some()
}

/// Narrow a pre-sorted candidate slice of entry ids against `query`,
/// preserving the input slice's exact sort order.
pub fn filter_hits(
    index: &Index,
    query: &Query,
    candidates: &[u32],
    limit: Option<usize>,
    cancel: &CancelToken,
) -> SearchResult {
    if cancel.is_cancelled() {
        return SearchResult {
            sort_status: SortStatus::Ready,
            sort_unavailable: None,
            hits: Vec::new(),
            cancelled: true,
            visited: 0,
        };
    }
    if limit == Some(0) || candidates.is_empty() {
        return SearchResult {
            sort_status: SortStatus::Ready,
            sort_unavailable: None,
            hits: Vec::new(),
            cancelled: false,
            visited: 0,
        };
    }
    let mut matcher = Matcher::new(query);
    matcher.bind_index(index, cancel);
    let (hits, visited) = match &matcher {
        Matcher::Plain(m) => filter_slice(index, m, candidates, limit, cancel),
        Matcher::General(m) => filter_slice(index, m, candidates, limit, cancel),
    };
    let cancelled = cancel.is_cancelled();
    SearchResult {
        sort_status: SortStatus::Ready,
        sort_unavailable: None,
        hits: if cancelled { Vec::new() } else { hits },
        cancelled,
        visited,
    }
}

fn filter_slice<M: EntryMatcher>(
    index: &Index,
    matcher: &M,
    candidates: &[u32],
    limit: Option<usize>,
    cancel: &CancelToken,
) -> (Vec<u32>, usize) {
    if candidates.len() < BLOCK_SIZE * 2 || limit.is_some_and(|l| l < BLOCK_SIZE) {
        let mut scratch = Scratch::default();
        let mut out = Vec::new();
        let mut visited = 0usize;
        for chunk in candidates.chunks(CANCEL_INTERVAL) {
            if cancel.is_cancelled() {
                return (Vec::new(), visited);
            }
            for &id in chunk {
                visited += 1;
                if matcher.matches(index, id, &mut scratch, cancel) {
                    out.push(id);
                    if limit.is_some_and(|l| out.len() >= l) {
                        return (out, visited);
                    }
                }
            }
        }
        return (out, visited);
    }

    let chunks: Vec<Vec<u32>> = candidates
        .par_chunks(BLOCK_SIZE)
        .map_init(Scratch::default, |scratch, block| {
            let mut local = Vec::new();
            for sub in block.chunks(CANCEL_INTERVAL) {
                if cancel.is_cancelled() {
                    return Vec::new();
                }
                for &id in sub {
                    if matcher.matches(index, id, scratch, cancel) {
                        local.push(id);
                    }
                }
            }
            local
        })
        .collect();
    if cancel.is_cancelled() {
        return (Vec::new(), candidates.len());
    }
    let total: usize = chunks.iter().map(Vec::len).sum();
    let cap = limit.map_or(total, |l| l.min(total));
    let mut out = Vec::with_capacity(cap);
    for mut local in chunks {
        if let Some(l) = limit {
            let rem = l.saturating_sub(out.len());
            if rem == 0 {
                break;
            }
            local.truncate(rem);
        }
        out.extend(local);
    }
    (out, candidates.len())
}

/// Narrow a pre-sorted slice of [`TaggedHit`]s spanning `primary` and an
/// optional `secondary` index, preserving exact order. Returns `(hits, cancelled)`.
///
/// Separate `Scratch` buffers are maintained per index so path caches cannot
/// collide across matching entry ids in `primary` and `secondary`.
pub fn filter_tagged_hits(
    primary: &Index,
    secondary: Option<&Index>,
    query: &Query,
    candidates: &[TaggedHit],
    limit: Option<usize>,
    cancel: &CancelToken,
) -> (Vec<TaggedHit>, bool) {
    if cancel.is_cancelled() {
        return (Vec::new(), true);
    }
    if limit == Some(0) || candidates.is_empty() {
        return (Vec::new(), false);
    }
    let mut primary_matcher = Matcher::new(query);
    primary_matcher.bind_index(primary, cancel);
    let secondary_matcher = secondary.map(|idx| {
        let mut m = Matcher::new(query);
        m.bind_index(idx, cancel);
        m
    });
    let hits = match (&primary_matcher, &secondary_matcher) {
        (Matcher::Plain(mp), Some(Matcher::Plain(ms))) => {
            filter_tagged_slice(primary, secondary, mp, Some(ms), candidates, limit, cancel)
        }
        (Matcher::Plain(mp), None) => {
            filter_tagged_slice(primary, None, mp, None, candidates, limit, cancel)
        }
        (Matcher::General(mp), Some(Matcher::General(ms))) => {
            filter_tagged_slice(primary, secondary, mp, Some(ms), candidates, limit, cancel)
        }
        (Matcher::General(mp), None) => {
            filter_tagged_slice(primary, None, mp, None, candidates, limit, cancel)
        }
        _ => unreachable!("same query always builds the same matcher variant"),
    };
    let cancelled = cancel.is_cancelled();
    (if cancelled { Vec::new() } else { hits }, cancelled)
}

fn filter_tagged_slice<M: EntryMatcher>(
    primary: &Index,
    secondary: Option<&Index>,
    primary_matcher: &M,
    secondary_matcher: Option<&M>,
    candidates: &[TaggedHit],
    limit: Option<usize>,
    cancel: &CancelToken,
) -> Vec<TaggedHit> {
    let matches_one =
        |hit: TaggedHit, s_primary: &mut Scratch, s_secondary: &mut Scratch| -> bool {
            if hit.secondary {
                secondary
                    .zip(secondary_matcher)
                    .is_some_and(|(idx, m)| m.matches(idx, hit.id, s_secondary, cancel))
            } else {
                primary_matcher.matches(primary, hit.id, s_primary, cancel)
            }
        };

    if candidates.len() < BLOCK_SIZE * 2 || limit.is_some_and(|l| l < BLOCK_SIZE) {
        let mut s_primary = Scratch::default();
        let mut s_secondary = Scratch::default();
        let mut out = Vec::new();
        for chunk in candidates.chunks(CANCEL_INTERVAL) {
            if cancel.is_cancelled() {
                return Vec::new();
            }
            for &hit in chunk {
                if matches_one(hit, &mut s_primary, &mut s_secondary) {
                    out.push(hit);
                    if limit.is_some_and(|l| out.len() >= l) {
                        return out;
                    }
                }
            }
        }
        return out;
    }

    let chunks: Vec<Vec<TaggedHit>> = candidates
        .par_chunks(BLOCK_SIZE)
        .map_init(
            || (Scratch::default(), Scratch::default()),
            |(s_primary, s_secondary), block| {
                let mut local = Vec::new();
                for sub in block.chunks(CANCEL_INTERVAL) {
                    if cancel.is_cancelled() {
                        return Vec::new();
                    }
                    for &hit in sub {
                        if matches_one(hit, s_primary, s_secondary) {
                            local.push(hit);
                        }
                    }
                }
                local
            },
        )
        .collect();
    if cancel.is_cancelled() {
        return Vec::new();
    }
    let total: usize = chunks.iter().map(Vec::len).sum();
    let cap = limit.map_or(total, |l| l.min(total));
    let mut out = Vec::with_capacity(cap);
    for mut local in chunks {
        if let Some(l) = limit {
            let rem = l.saturating_sub(out.len());
            if rem == 0 {
                break;
            }
            local.truncate(rem);
        }
        out.extend(local);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SearchOptions, search};
    use ferrow_index::{IndexBuilder, flags};

    fn q(s: &str) -> Query {
        Query::parse(s).unwrap()
    }

    #[test]
    fn refinement_rules_are_sound() {
        // Basic typing & adding conjuncts.
        assert!(is_refinement(&q(""), &q("foo")));
        assert!(is_refinement(&q("foo"), &q("foo")));
        assert!(is_refinement(&q("foo"), &q("foobar")));
        assert!(is_refinement(&q("foo"), &q("my_foo_bar")));
        assert!(is_refinement(&q("foo"), &q("foo bar")));
        assert!(is_refinement(&q("foo"), &q("foo !bar")));
        assert!(is_refinement(&q("foo !bar"), &q("foo !bar baz")));
        assert!(is_refinement(&q("foo"), &q("file:foobar")));
        assert!(is_refinement(&q("file:foo"), &q("file:foobar")));
        assert!(is_refinement(&q("path:src"), &q("path:src/main")));
        assert!(is_refinement(&q("foo"), &q("foo <bar|baz>")));
        assert!(is_refinement(&q("foo"), &q("case:FooBar")));
        assert!(is_refinement(&q("case:Foo"), &q("case:FooBar")));
        assert!(is_refinement(&q("är"), &q("ÄRGER")));
        assert!(is_refinement(&q("ext:rs"), &q("ext:rs foo")));

        // Must NOT claim refinement when next can match more entries.
        assert!(!is_refinement(&q("foobar"), &q("foo")));
        assert!(!is_refinement(&q("foo"), &q("")));
        assert!(!is_refinement(&q("foo"), &q("foo | bar")));
        assert!(!is_refinement(&q("foo | bar"), &q("foo | bar | baz")));
        assert!(!is_refinement(&q("!bar"), &q("!barx")));
        assert!(!is_refinement(&q("case:Foo"), &q("foobar")));
        assert!(!is_refinement(&q("case:Foo"), &q("case:foobar")));
        assert!(!is_refinement(&q("file:foo"), &q("foobar")));
        assert!(!is_refinement(&q("foo"), &q("path:foobar")));
        assert!(!is_refinement(&q("path:foo"), &q("foobar")));
        assert!(!is_refinement(&q("wholeword:foo"), &q("wholeword:foobar")));
        assert!(!is_refinement(&q("foo"), &q("foo*")));
    }

    #[test]
    fn filter_hits_matches_full_search_and_preserves_order() {
        let b = IndexBuilder::new();
        let root = b.add_root(b"C:\\work", flags::DIR);
        let sub = b.add(root, b"src", flags::DIR);
        for name in [
            "report_2024.txt",
            "report_2025.txt",
            "Report_final.pdf",
            "other.rs",
            "report_draft.rs",
        ] {
            b.add(sub, name.as_bytes(), 0);
        }
        let idx = b.freeze();

        for descending in [false, true] {
            let opts = SearchOptions {
                descending,
                ..SearchOptions::default()
            };
            let prev = search(&idx, &q("rep"), &opts);
            let next_q = q("report !draft");
            assert!(is_refinement(&q("rep"), &next_q));
            let expected = search(&idx, &next_q, &opts);
            let narrowed = filter_hits(&idx, &next_q, &prev.hits, None, &CancelToken::new());
            assert!(!narrowed.cancelled);
            assert_eq!(narrowed.hits, expected.hits);
        }
    }

    #[test]
    fn filter_tagged_hits_isolates_path_scratch_between_indexes() {
        // Both indexes assign id=1 to a file, under DIFFERENT folders.
        let b1 = IndexBuilder::new();
        let r1 = b1.add_root(b"C:\\alpha", flags::DIR);
        let id1 = b1.add(r1, b"item.txt", 0);
        let idx1 = b1.freeze();

        let b2 = IndexBuilder::new();
        let r2 = b2.add_root(b"C:\\beta", flags::DIR);
        let id2 = b2.add(r2, b"item.txt", 0);
        let idx2 = b2.freeze();
        assert_eq!(id1, id2);

        let candidates = vec![
            TaggedHit {
                secondary: false,
                id: id1,
            },
            TaggedHit {
                secondary: true,
                id: id2,
            },
        ];
        let (hits, cancelled) = filter_tagged_hits(
            &idx1,
            Some(&idx2),
            &q("path:beta item"),
            &candidates,
            None,
            &CancelToken::new(),
        );
        assert!(!cancelled);
        assert_eq!(
            hits,
            vec![TaggedHit {
                secondary: true,
                id: id2
            }]
        );
    }
}
