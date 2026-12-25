use crate::{CancelToken, DateField, Expr, Filter, MetadataFilter, Pattern, Query, Term};
use ferrow_index::{Index, ROOT_PARENT, SortKey, TrigramIndex, flags, fold_name, trigram_bucket};
use memchr::memmem;
use std::ops::Range;

/// Necessary block-level trigram filter derived from a query. Zero false
/// negatives: any block containing a matching entry has its bit set.
pub(crate) enum TrigramPlan {
    All(Vec<usize>),
    And(Vec<TrigramPlan>),
    Or(Vec<TrigramPlan>),
}

impl TrigramPlan {
    pub(crate) fn eval(&self, tri: &TrigramIndex) -> Vec<u64> {
        let w = tri.words_per_bucket();
        match self {
            TrigramPlan::All(buckets) => {
                let mut out = tri.bucket(buckets[0]).to_vec();
                for &b in &buckets[1..] {
                    let mut any = false;
                    for (dst, &src) in out.iter_mut().zip(tri.bucket(b)) {
                        *dst &= src;
                        any |= *dst != 0;
                    }
                    if !any {
                        break;
                    }
                }
                out
            }
            TrigramPlan::And(kids) => {
                let mut out = kids[0].eval(tri);
                for kid in &kids[1..] {
                    if out.iter().all(|&x| x == 0) {
                        break;
                    }
                    let mask = kid.eval(tri);
                    for (dst, src) in out.iter_mut().zip(mask) {
                        *dst &= src;
                    }
                }
                out
            }
            TrigramPlan::Or(kids) => {
                let mut out = vec![0u64; w];
                for kid in kids {
                    let mask = kid.eval(tri);
                    for (dst, src) in out.iter_mut().zip(mask) {
                        *dst |= src;
                    }
                }
                out
            }
        }
    }
}

fn push_trigrams(bytes: &[u8], out: &mut Vec<usize>) {
    if bytes.len() >= 3 {
        for w in bytes.windows(3) {
            out.push(trigram_bucket(w[0], w[1], w[2]));
        }
    }
}

fn finalize_buckets(mut buckets: Vec<usize>) -> Option<TrigramPlan> {
    if buckets.is_empty() {
        return None;
    }
    buckets.sort_unstable();
    buckets.dedup();
    buckets.truncate(16);
    Some(TrigramPlan::All(buckets))
}

fn ascii_lower_if_needed(bytes: &[u8], case_sensitive: bool) -> std::borrow::Cow<'_, [u8]> {
    if case_sensitive {
        std::borrow::Cow::Owned(bytes.to_ascii_lowercase())
    } else {
        std::borrow::Cow::Borrowed(bytes)
    }
}

fn term_trigrams(p: &Prepared) -> Option<TrigramPlan> {
    let t = &p.term;
    if t.negated {
        return None;
    }
    if t.path {
        // For path wildcards like `E:/CAD/inspect/**/*.md`, any trailing
        // separator-free ASCII suffix (`".md"`) must also be a suffix of the
        // entry's basename, letting the trigram index skip non-matching blocks.
        if matches!(t.pattern, Pattern::Wildcard) {
            let sep = std::path::MAIN_SEPARATOR as u8;
            let suffix = p
                .needle
                .rsplit(|b| *b == b'*' || *b == b'?')
                .next()
                .unwrap_or_default();
            let tail = suffix.rsplit(|&b| b == sep).next().unwrap_or_default();
            if tail.len() >= 2 && tail.is_ascii() {
                let lower = tail.to_ascii_lowercase();
                let mut buckets = Vec::new();
                buckets.push(trigram_bucket(
                    lower[lower.len() - 2],
                    lower[lower.len() - 1],
                    0,
                ));
                push_trigrams(&lower, &mut buckets);
                return finalize_buckets(buckets);
            }
        }
        return None;
    }
    match &t.pattern {
        Pattern::Literal => {
            if p.needle.len() < 3 || (t.case_sensitive && !p.needle.is_ascii()) {
                return None;
            }
            let bytes = ascii_lower_if_needed(&p.needle, t.case_sensitive);
            let mut buckets = Vec::new();
            push_trigrams(&bytes, &mut buckets);
            finalize_buckets(buckets)
        }
        Pattern::Wildcard => {
            if t.case_sensitive && !p.needle.is_ascii() {
                return None;
            }
            let bytes = ascii_lower_if_needed(&p.needle, t.case_sensitive);
            let mut buckets = Vec::new();
            let prefix = bytes
                .split(|b| *b == b'*' || *b == b'?')
                .next()
                .unwrap_or_default();
            if prefix.len() >= 2 {
                buckets.push(trigram_bucket(0, prefix[0], prefix[1]));
            }
            let suffix = bytes
                .rsplit(|b| *b == b'*' || *b == b'?')
                .next()
                .unwrap_or_default();
            if suffix.len() >= 2 {
                buckets.push(trigram_bucket(
                    suffix[suffix.len() - 2],
                    suffix[suffix.len() - 1],
                    0,
                ));
            }
            for piece in bytes.split(|b| *b == b'*' || *b == b'?') {
                push_trigrams(piece, &mut buckets);
            }
            finalize_buckets(buckets)
        }
        Pattern::Filter(Filter::Extension(exts)) => {
            if exts.is_empty() || exts.len() > 48 {
                return None;
            }
            let mut plans = Vec::with_capacity(exts.len());
            for ext in exts {
                if ext.is_empty() || (t.case_sensitive && !ext.is_ascii()) {
                    return None;
                }
                let f = folded(ext.as_bytes(), false);
                let mut dot_ext = Vec::with_capacity(1 + f.len());
                dot_ext.push(b'.');
                dot_ext.extend_from_slice(&f);
                let mut buckets = Vec::new();
                buckets.push(trigram_bucket(
                    dot_ext[dot_ext.len() - 2],
                    dot_ext[dot_ext.len() - 1],
                    0,
                ));
                push_trigrams(&dot_ext, &mut buckets);
                plans.push(finalize_buckets(buckets)?);
            }
            if plans.len() == 1 {
                plans.pop()
            } else {
                Some(TrigramPlan::Or(plans))
            }
        }
        Pattern::WordLiteral(r) | Pattern::Regex(r) => {
            if r.prefix.len() < 3 || !r.prefix.is_ascii() {
                return None;
            }
            let lower = r.prefix.to_ascii_lowercase();
            let mut buckets = Vec::new();
            push_trigrams(&lower, &mut buckets);
            finalize_buckets(buckets)
        }
        _ => None,
    }
}

fn expr_trigrams(expr: &Expr, terms: &[Prepared]) -> Option<TrigramPlan> {
    match expr {
        Expr::Term(i) => term_trigrams(&terms[*i]),
        Expr::And(v) => {
            let mut kids: Vec<TrigramPlan> =
                v.iter().filter_map(|e| expr_trigrams(e, terms)).collect();
            match kids.len() {
                0 => None,
                1 => kids.pop(),
                _ => Some(TrigramPlan::And(kids)),
            }
        }
        Expr::Or(v) => {
            let mut kids = Vec::with_capacity(v.len());
            for e in v {
                kids.push(expr_trigrams(e, terms)?);
            }
            match kids.len() {
                0 => None,
                1 => kids.pop(),
                _ => Some(TrigramPlan::Or(kids)),
            }
        }
        Expr::Not(_) => None,
    }
}

fn folded(bytes: &[u8], case: bool) -> Vec<u8> {
    if case {
        bytes.to_vec()
    } else {
        let mut v = Vec::new();
        fold_name(bytes, &mut v);
        v
    }
}
fn finder(bytes: &[u8]) -> memmem::Finder<'static> {
    memmem::Finder::new(bytes).into_owned()
}

/// Maximum regex target length: UTF-16 units on Windows, bytes on Unix.
#[cfg(windows)]
pub const MAX_REGEX_INPUT_UNITS: usize = 32_767;
#[cfg(target_os = "macos")]
pub const MAX_REGEX_INPUT_UNITS: usize = 1_023;
#[cfg(not(any(windows, target_os = "macos")))]
pub const MAX_REGEX_INPUT_UNITS: usize = 4_095;

fn regex_input_allowed(hay: &[u8], cancel: &CancelToken) -> bool {
    if cancel.is_cancelled() {
        return false;
    }
    if hay.len() <= MAX_REGEX_INPUT_UNITS {
        return true;
    }
    #[cfg(windows)]
    {
        if hay.len() > MAX_REGEX_INPUT_UNITS * 3 {
            return false;
        }
        let (mut at, mut units) = (0, 0usize);
        while at < hay.len() {
            if units.is_multiple_of(256) && cancel.is_cancelled() {
                return false;
            }
            let scalar = width(&hay[at..]);
            let surrogate = hay.get(at..at + 3).is_some_and(|b| {
                b[0] == 0xed && (0xa0..=0xbf).contains(&b[1]) && (0x80..=0xbf).contains(&b[2])
            });
            let bytes = scalar.unwrap_or(if surrogate { 3 } else { 1 });
            units += if bytes == 4 { 2 } else { 1 };
            if units > MAX_REGEX_INPUT_UNITS {
                return false;
            }
            at += bytes;
        }
        true
    }
    #[cfg(not(windows))]
    {
        false
    }
}

struct Prepared {
    term: Term,
    needle: Vec<u8>,
    finder: memmem::Finder<'static>,
    pieces: Vec<memmem::Finder<'static>>,
    has_doublestar_sep: bool,
    extensions: Extensions,
    /// For `Filter::Parent`: exact directory ids matching `needle` (resolved
    /// once via binary search on `index.sorted()` when ASCII-safe).
    resolved_parents: Option<Vec<u32>>,
    /// True for a `path:` literal containing no platform separator and safe to
    /// test per-component with the directory cache.
    fast_path_literal: bool,
}

/// An extension list prepared for one lookup per entry. Extensions of up
/// to 8 bytes (nearly all) are packed into a sorted `u64` list, so the test
/// is a few integer comparisons without touching other memory; longer ones
/// are compared as bytes. Names never contain NUL, so zero padding is
/// unambiguous.
#[derive(Default)]
struct Extensions {
    short: Vec<u64>,
    long: Vec<Vec<u8>>,
}
impl Extensions {
    fn new(exts: impl Iterator<Item = Vec<u8>>) -> Self {
        let mut set = Self::default();
        for ext in exts {
            match pack(&ext) {
                Some(packed) => set.short.push(packed),
                None => set.long.push(ext),
            }
        }
        set.short.sort_unstable();
        set.short.dedup();
        set
    }
    #[inline]
    fn contains(&self, ext: &[u8]) -> bool {
        match pack(ext) {
            Some(packed) => self.short.binary_search(&packed).is_ok(),
            None => self.long.iter().any(|e| e == ext),
        }
    }
}
#[inline]
fn pack(ext: &[u8]) -> Option<u64> {
    (ext.len() <= 8).then(|| {
        let mut bytes = [0u8; 8];
        bytes[..ext.len()].copy_from_slice(ext);
        u64::from_le_bytes(bytes)
    })
}
impl Prepared {
    fn new(term: &Term) -> Self {
        let needle = folded(term.text.as_bytes(), term.case_sensitive);
        let sep = std::path::MAIN_SEPARATOR as u8;
        let has_doublestar_sep = term.path
            && matches!(term.pattern, Pattern::Wildcard)
            && has_doublestar_dir(&needle, sep);
        let pieces = if matches!(term.pattern, Pattern::Wildcard) && !has_doublestar_sep {
            needle
                .split(|b| *b == b'*' || *b == b'?')
                .filter(|p| !p.is_empty())
                .map(finder)
                .collect()
        } else {
            Vec::new()
        };
        let finder = match &term.pattern {
            Pattern::Regex(r) => finder(&r.prefix),
            _ => finder(&needle),
        };
        let sep = std::path::MAIN_SEPARATOR as u8;
        let fast_path_literal = term.path
            && matches!(term.pattern, Pattern::Literal)
            && !needle.is_empty()
            && !needle.contains(&sep)
            && (term.case_sensitive || needle.is_ascii() || std::str::from_utf8(&needle).is_ok());
        Self {
            term: term.clone(),
            needle,
            finder,
            pieces,
            has_doublestar_sep,
            extensions: match &term.pattern {
                Pattern::Filter(Filter::Extension(exts)) => Extensions::new(
                    exts.iter()
                        .map(|v| folded(v.as_bytes(), term.case_sensitive)),
                ),
                _ => Extensions::default(),
            },
            resolved_parents: None,
            fast_path_literal,
        }
    }
    fn text_match(&self, hay: &[u8], cancel: &CancelToken) -> bool {
        let mut scratch = Vec::new();
        self.text_match_with_buf(hay, &mut scratch, cancel)
    }

    fn text_match_with_buf(
        &self,
        hay: &[u8],
        glob_buf: &mut Vec<bool>,
        cancel: &CancelToken,
    ) -> bool {
        match &self.term.pattern {
            Pattern::Literal => self.finder.find(hay).is_some(),
            Pattern::Wildcard => {
                let prefix = self
                    .needle
                    .split(|b| *b == b'*' || *b == b'?')
                    .next()
                    .unwrap_or_default();
                let suffix = self
                    .needle
                    .rsplit(|b| *b == b'*' || *b == b'?')
                    .next()
                    .unwrap_or_default();
                if !hay.starts_with(prefix) {
                    return false;
                }
                if self.has_doublestar_sep {
                    let sep = std::path::MAIN_SEPARATOR as u8;
                    let suffix_check = if suffix.first() == Some(&sep) {
                        &suffix[1..]
                    } else {
                        suffix
                    };
                    if !hay.ends_with(suffix_check) {
                        return false;
                    }
                    return glob_path(&self.needle, hay, sep, glob_buf, cancel);
                }
                if !hay.ends_with(suffix) {
                    return false;
                }
                let mut at = 0;
                for piece in &self.pieces {
                    let Some(found) = piece.find(&hay[at..]) else {
                        return false;
                    };
                    at += found + piece.needle().len();
                }
                !self.needle.contains(&b'?') || glob(&self.needle, hay, cancel)
            }
            Pattern::WordLiteral(r) | Pattern::Regex(r) => {
                regex_input_allowed(hay, cancel)
                    && self.finder.find(hay).is_some()
                    && r.regex.is_match(hay)
            }
            _ => false,
        }
    }
}

const DIR_CACHE_SIZE: usize = 1024;
const DIR_CACHE_MASK: usize = DIR_CACHE_SIZE - 1;

/// Per-worker direct-mapped directory match cache entry for `path:<literal>`.
#[derive(Clone, Copy)]
struct DirCacheSlot {
    dir_id: u32,
    term_idx: u16,
    /// 0 = empty, 1 = no match (all ancestors valid UTF-8), 2 = match (valid UTF-8),
    /// 3 = ancestor chain contains `NAME_NOT_UTF8` (needs full-path fallback).
    state: u8,
}

impl Default for DirCacheSlot {
    fn default() -> Self {
        Self {
            dir_id: u32::MAX,
            term_idx: u16::MAX,
            state: 0,
        }
    }
}

/// Buffers belong to one worker and are reused for every candidate.
#[derive(Default)]
pub(crate) struct Scratch {
    path: Vec<u8>,
    folded: Vec<u8>,
    chain: Vec<u32>,
    ready: Option<u32>,
    dir_cache: Option<Box<[DirCacheSlot; DIR_CACHE_SIZE]>>,
    glob_buf: Vec<bool>,
}

#[inline]
fn dir_cache_slot(dir_id: u32, term_idx: u16) -> usize {
    ((dir_id as usize) ^ (term_idx as usize).wrapping_mul(0x517C_C1B7)).wrapping_mul(0x9E37_79B1)
        & DIR_CACHE_MASK
}

impl Scratch {
    fn path(&mut self, index: &Index, id: u32, cancel: &CancelToken) -> bool {
        if self.ready == Some(id) {
            return true;
        }
        self.path.clear();
        self.folded.clear();
        self.chain.clear();
        let mut cur = id;
        loop {
            if self.chain.len().is_multiple_of(64) && cancel.is_cancelled() {
                return false;
            }
            self.chain.push(cur);
            cur = index.parent(cur);
            if cur == ROOT_PARENT {
                break;
            }
        }
        let sep = std::path::MAIN_SEPARATOR as u8;
        let mut any_non_utf8 = false;
        for (i, &part) in self.chain.iter().rev().enumerate() {
            if i.is_multiple_of(64) && cancel.is_cancelled() {
                return false;
            }
            if i > 0 && !self.path.ends_with(&[sep]) {
                self.path.push(sep);
                self.folded.push(sep);
            }
            self.path.extend_from_slice(index.name(part));
            self.folded.extend_from_slice(index.folded_name(part));
            any_non_utf8 |= index.flags(part) & flags::NAME_NOT_UTF8 != 0;
        }
        // One invalid component makes fold_name's full-path contract
        // ASCII-only, including otherwise valid Unicode ancestors.
        if any_non_utf8 {
            self.folded.clear();
            for chunk in self.path.chunks(65536) {
                if cancel.is_cancelled() {
                    return false;
                }
                self.folded.extend(chunk.iter().map(u8::to_ascii_lowercase));
            }
        }
        self.ready = Some(id);
        true
    }

    /// Check whether `dir_id` or any ancestor matches `finder`, caching each
    /// directory's result in `dir_cache`. Returns `1` (no), `2` (yes), or `3`
    /// (needs full-path fallback due to non-UTF-8 ancestor with non-ASCII
    /// case-insensitive needle).
    fn ancestor_literal_state(
        &mut self,
        index: &Index,
        dir_id: u32,
        term_idx: u16,
        p: &Prepared,
        cancel: &CancelToken,
    ) -> Option<u8> {
        if dir_id == ROOT_PARENT {
            return Some(1);
        }
        let case_sensitive = p.term.case_sensitive;
        let ascii_needle = p.needle.is_ascii();
        let finder = &p.finder;
        let cache = self
            .dir_cache
            .get_or_insert_with(|| Box::new([DirCacheSlot::default(); DIR_CACHE_SIZE]));
        let slot_idx = dir_cache_slot(dir_id, term_idx);
        let cached = cache[slot_idx];
        if cached.state != 0 && cached.dir_id == dir_id && cached.term_idx == term_idx {
            return Some(cached.state);
        }
        // Walk up until we hit ROOT_PARENT or a cached directory.
        self.chain.clear();
        let mut cur = dir_id;
        let mut base_state = 1u8;
        while cur != ROOT_PARENT {
            if self.chain.len().is_multiple_of(64) && cancel.is_cancelled() {
                return None;
            }
            let s_idx = dir_cache_slot(cur, term_idx);
            let entry = cache[s_idx];
            if entry.state != 0 && entry.dir_id == cur && entry.term_idx == term_idx {
                base_state = entry.state;
                break;
            }
            self.chain.push(cur);
            cur = index.parent(cur);
        }
        // Propagate top-down and cache every visited directory.
        let mut state = base_state;
        for &d in self.chain.iter().rev() {
            if !case_sensitive && !ascii_needle && (index.flags(d) & flags::NAME_NOT_UTF8 != 0) {
                state = 3;
            } else if state == 1 {
                let hay = if case_sensitive {
                    index.name(d)
                } else {
                    index.folded_name(d)
                };
                if finder.find(hay).is_some() {
                    state = 2;
                }
            }
            let s_idx = dir_cache_slot(d, term_idx);
            cache[s_idx] = DirCacheSlot {
                dir_id: d,
                term_idx,
                state,
            };
        }
        Some(state)
    }
}

/// Static dispatch is selected once per operation, outside the entry loop.
pub(crate) enum Matcher {
    Plain(PlainMatcher),
    General(GeneralMatcher),
}
#[cfg(feature = "test-hooks")]
thread_local! { static COMPACT_PLAN: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) }; }
/// Consume this thread's last planner decision. No normal-build dispatch cost.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn take_compact_plan_for_test() -> Option<bool> {
    COMPACT_PLAN.with(|plan| plan.take())
}
fn metadata(filter: &MetadataFilter, index: &Index, id: u32) -> bool {
    match filter {
        MetadataFilter::Size { min, max } => {
            index.flags(id) & flags::DIR == 0
                && index.metadata_value(SortKey::Size, id).is_some_and(|v| {
                    min.is_none_or(|m| v >= i128::from(m)) && max.is_none_or(|m| v <= i128::from(m))
                })
        }
        MetadataFilter::Date { field, start, end } => {
            let key = match field {
                DateField::Modified => SortKey::Modified,
                DateField::Created => SortKey::Created,
                DateField::Accessed => SortKey::Accessed,
            };
            index.metadata_value(key, id).is_some_and(|v| {
                start.is_none_or(|s| v >= i128::from(s)) && end.is_none_or(|e| v < i128::from(e))
            })
        }
        MetadataFilter::Attributes(all) => index.attributes(id).is_some_and(|a| a & all == *all),
    }
}
/// What an arena scan looks for: the finder, whether it is case-sensitive,
/// and which of the query's terms it is.
pub(crate) type ArenaAnchor<'a> = (&'a memmem::Finder<'static>, bool, usize);

pub(crate) trait EntryMatcher: Sync {
    const CANCELLABLE_TERM: bool;
    /// `matches_after_anchor` tests the anchor's term again.
    const RETESTS_ANCHOR: bool = true;
    fn candidates<'a>(&self, index: &'a Index) -> &'a [u32] {
        index.sorted()
    }
    fn matches(&self, index: &Index, id: u32, scratch: &mut Scratch, cancel: &CancelToken) -> bool;
    /// Whether the query has conjuncts that read only per-entry data stored
    /// in id order: the name, its flags and the metadata columns.
    fn has_prefilter(&self) -> bool {
        false
    }
    /// Those conjuncts alone: a necessary condition for `matches`. An
    /// id-order pass over them reads memory sequentially, so it is cheap.
    fn prefilter(&self, _index: &Index, _id: u32, _: &mut Scratch, _: &CancelToken) -> bool {
        true
    }
    /// Whether `prefilter` is the whole query, not only a part of it.
    fn prefilter_is_exact(&self) -> bool {
        false
    }
    /// `prefilter` for an entry whose name has the `arena_anchor`.
    fn prefilter_after_anchor(
        &self,
        index: &Index,
        id: u32,
        _skip_idx: usize,
        scratch: &mut Scratch,
        cancel: &CancelToken,
    ) -> bool {
        self.prefilter(index, id, scratch, cancel)
    }
    /// Optional block-level trigram filter plan (zero false negatives).
    fn trigram_plan(&self) -> Option<&TrigramPlan> {
        None
    }
    /// Optional contiguous-arena SIMD scan anchor: `(finder, case_sensitive, skip_idx)`
    /// for queries where every hit must contain `finder` in its name.
    fn arena_anchor(&self) -> Option<ArenaAnchor<'_>> {
        None
    }
    /// Test all conditions other than the `arena_anchor` term `skip_idx`.
    fn matches_after_anchor(
        &self,
        index: &Index,
        id: u32,
        _skip_idx: usize,
        scratch: &mut Scratch,
        cancel: &CancelToken,
    ) -> bool {
        self.matches(index, id, scratch, cancel)
    }
}
pub(crate) struct PlainMatcher {
    // Preserve main's compact layout and exact memmem loop.
    finders: Vec<(memmem::Finder<'static>, bool, bool)>,
    trigrams: Option<TrigramPlan>,
    /// Index of the longest positive literal finder, for contiguous arena scan.
    anchor: Option<usize>,
}
impl EntryMatcher for PlainMatcher {
    const CANCELLABLE_TERM: bool = false;
    const RETESTS_ANCHOR: bool = false;
    #[inline]
    fn matches(&self, index: &Index, id: u32, _: &mut Scratch, _: &CancelToken) -> bool {
        self.test(index, id)
    }
    /// A plain query reads only names. For a rare one (few hits), testing
    /// it in id order, where names lie sequentially in the arena, and then
    /// walking name order over the resulting bits is several times cheaper
    /// than running memmem on every entry in name order (a random access
    /// per entry). The sampling in `prefilter_bits` decides.
    fn has_prefilter(&self) -> bool {
        !self.finders.is_empty()
    }
    #[inline]
    fn prefilter(&self, index: &Index, id: u32, _: &mut Scratch, _: &CancelToken) -> bool {
        self.test(index, id)
    }
    fn prefilter_is_exact(&self) -> bool {
        true
    }
    #[inline]
    fn prefilter_after_anchor(
        &self,
        index: &Index,
        id: u32,
        skip_idx: usize,
        scratch: &mut Scratch,
        cancel: &CancelToken,
    ) -> bool {
        self.matches_after_anchor(index, id, skip_idx, scratch, cancel)
    }
    fn trigram_plan(&self) -> Option<&TrigramPlan> {
        self.trigrams.as_ref()
    }
    fn arena_anchor(&self) -> Option<ArenaAnchor<'_>> {
        let idx = self.anchor?;
        let (finder, _, case_sensitive) = &self.finders[idx];
        Some((finder, *case_sensitive, idx))
    }
    #[inline]
    fn matches_after_anchor(
        &self,
        index: &Index,
        id: u32,
        skip_idx: usize,
        _: &mut Scratch,
        _: &CancelToken,
    ) -> bool {
        if self.finders.len() == 1 {
            return true;
        }
        self.finders
            .iter()
            .enumerate()
            .all(|(i, (finder, negated, case_sensitive))| {
                if i == skip_idx {
                    return true;
                }
                let haystack = if *case_sensitive {
                    index.name(id)
                } else {
                    index.folded_name(id)
                };
                finder.find(haystack).is_some() != *negated
            })
    }
}
impl PlainMatcher {
    #[inline]
    fn test(&self, index: &Index, id: u32) -> bool {
        self.finders
            .iter()
            .all(|(finder, negated, case_sensitive)| {
                let haystack = if *case_sensitive {
                    index.name(id)
                } else {
                    index.folded_name(id)
                };
                finder.find(haystack).is_some() != *negated
            })
    }
}
impl Matcher {
    pub(crate) fn new(query: &Query) -> Self {
        let flat = match &query.expression {
            None | Some(Expr::Term(_)) => true,
            Some(Expr::And(v)) => v.iter().all(|e| matches!(e, Expr::Term(_))),
            _ => false,
        };
        if flat
            && query.terms.iter().all(|t| {
                matches!(t.pattern, Pattern::Literal)
                    && !t.path
                    && !t.wholeword
                    && t.directory.is_none()
            })
        {
            #[cfg(feature = "test-hooks")]
            COMPACT_PLAN.with(|plan| plan.set(Some(true)));
            let finders: Vec<_> = query
                .terms
                .iter()
                .map(|t| {
                    (
                        finder(&folded(t.text.as_bytes(), t.case_sensitive)),
                        t.negated,
                        t.case_sensitive,
                    )
                })
                .collect();
            let mut buckets = Vec::new();
            for (f, negated, case_sensitive) in &finders {
                if *negated {
                    continue;
                }
                let needle = f.needle();
                if needle.len() >= 3 && (!*case_sensitive || needle.is_ascii()) {
                    let bytes = ascii_lower_if_needed(needle, *case_sensitive);
                    push_trigrams(&bytes, &mut buckets);
                }
            }
            let trigrams = finalize_buckets(buckets);
            let anchor = finders
                .iter()
                .enumerate()
                .filter(|(_, (f, negated, _))| !*negated && !f.needle().is_empty())
                .max_by_key(|(_, (f, _, _))| f.needle().len())
                .map(|(i, _)| i);
            return Self::Plain(PlainMatcher {
                finders,
                trigrams,
                anchor,
            });
        }
        #[cfg(feature = "test-hooks")]
        COMPACT_PLAN.with(|plan| plan.set(Some(false)));
        Self::General(GeneralMatcher::new(query))
    }

    pub(crate) fn bind_index(&mut self, index: &Index, cancel: &CancelToken) {
        if let Self::General(g) = self {
            g.bind_index(index, cancel);
        }
    }
}
pub(crate) struct GeneralMatcher {
    terms: Vec<Prepared>,
    expression: Option<Expr>,
    /// Top-level conjuncts that read only id-ordered per-entry data (see
    /// `cheap` in `new`): no path rebuild, no regex, no parent chain.
    prefilter: Vec<Expr>,
    trigrams: Option<TrigramPlan>,
    /// The longest text every hit has in its name: a term, and for a
    /// wildcard which of its pieces.
    anchor: Option<(usize, Option<usize>)>,
}
impl EntryMatcher for GeneralMatcher {
    const CANCELLABLE_TERM: bool = true;
    fn candidates<'a>(&self, index: &'a Index) -> &'a [u32] {
        self.candidates(index)
    }
    fn matches(&self, index: &Index, id: u32, scratch: &mut Scratch, cancel: &CancelToken) -> bool {
        scratch.ready = None;
        self.expression
            .as_ref()
            .is_none_or(|e| self.eval(e, index, id, scratch, cancel))
    }
    fn has_prefilter(&self) -> bool {
        !self.prefilter.is_empty()
    }
    fn prefilter(
        &self,
        index: &Index,
        id: u32,
        scratch: &mut Scratch,
        cancel: &CancelToken,
    ) -> bool {
        scratch.ready = None;
        self.prefilter
            .iter()
            .all(|e| self.eval(e, index, id, scratch, cancel))
    }
    fn prefilter_is_exact(&self) -> bool {
        self.prefilter.len() == conjuncts(self.expression.as_ref()).len()
    }
    fn trigram_plan(&self) -> Option<&TrigramPlan> {
        self.trigrams.as_ref()
    }
    fn arena_anchor(&self) -> Option<ArenaAnchor<'_>> {
        let (term, piece) = self.anchor?;
        let p = &self.terms[term];
        let finder = piece.map_or(&p.finder, |piece| &p.pieces[piece]);
        Some((finder, p.term.case_sensitive, term))
    }
}
/// The parts of an expression that must all hold.
fn conjuncts(expression: Option<&Expr>) -> &[Expr] {
    match expression {
        None => &[],
        Some(Expr::And(all)) => all,
        Some(one) => std::slice::from_ref(one),
    }
}
/// See [`GeneralMatcher::anchor`].
fn anchor(expression: Option<&Expr>, terms: &[Prepared]) -> Option<(usize, Option<usize>)> {
    let mut best: Option<(usize, usize, Option<usize>)> = None;
    let mut offer = |needle: &[u8], term, piece| {
        if needle.len() > best.map_or(0, |(len, ..)| len) {
            best = Some((needle.len(), term, piece));
        }
    };
    for part in conjuncts(expression) {
        let Expr::Term(i) = part else { continue };
        let p = &terms[*i];
        if p.term.negated || p.term.path {
            continue;
        }
        match p.term.pattern {
            Pattern::Literal => offer(&p.needle, *i, None),
            Pattern::Wildcard => {
                for (at, piece) in p.pieces.iter().enumerate() {
                    offer(piece.needle(), *i, Some(at));
                }
            }
            _ => {}
        }
    }
    best.map(|(_, term, piece)| (term, piece))
}
impl GeneralMatcher {
    /// A required anchored name prefix narrows the existing sorted order.
    /// OR keeps only a common prefix; NOT never narrows candidates.
    pub(crate) fn candidates<'a>(&self, index: &'a Index) -> &'a [u32] {
        fn prefix(expr: &Expr, terms: &[Prepared]) -> Option<Vec<u8>> {
            match expr {
                Expr::Term(i) => {
                    let p = &terms[*i];
                    if p.term.negated || p.term.path || !matches!(p.term.pattern, Pattern::Wildcard)
                    {
                        return None;
                    }
                    let end = p
                        .needle
                        .iter()
                        .position(|b| {
                            *b == b'*' || *b == b'?' || (p.term.case_sensitive && !b.is_ascii())
                        })
                        .unwrap_or(0);
                    (end > 0).then(|| folded(&p.needle[..end], false))
                }
                Expr::And(v) => v
                    .iter()
                    .filter_map(|e| prefix(e, terms))
                    .max_by_key(Vec::len),
                Expr::Or(v) => {
                    let mut prefixes = v.iter().map(|e| prefix(e, terms));
                    let mut common = prefixes.next()??;
                    for next in prefixes {
                        let next = next?;
                        let n = common
                            .iter()
                            .zip(next)
                            .take_while(|(a, b)| **a == *b)
                            .count();
                        common.truncate(n);
                    }
                    (!common.is_empty()).then_some(common)
                }
                Expr::Not(_) => None,
            }
        }
        let sorted = index.sorted();
        let Some(prefix) = self
            .expression
            .as_ref()
            .and_then(|e| prefix(e, &self.terms))
        else {
            return sorted;
        };
        let start = sorted.partition_point(|&id| index.folded_name(id) < prefix.as_slice());
        let end = sorted[start..].partition_point(|&id| index.folded_name(id).starts_with(&prefix));
        &sorted[start..start + end]
    }
    pub(crate) fn new(query: &Query) -> Self {
        fn cost(expr: &Expr, terms: &[Term]) -> bool {
            match expr {
                Expr::Term(i) => {
                    terms[*i].path
                        || matches!(
                            terms[*i].pattern,
                            Pattern::Filter(Filter::Parent(_) | Filter::Depth(_))
                        )
                }
                Expr::And(v) | Expr::Or(v) => v.iter().any(|e| cost(e, terms)),
                Expr::Not(e) => cost(e, terms),
            }
        }
        fn order(expr: &mut Expr, terms: &[Term]) {
            match expr {
                Expr::And(v) => {
                    for e in v.iter_mut() {
                        order(e, terms);
                    }
                    v.sort_by_key(|e| cost(e, terms));
                }
                Expr::Or(v) => {
                    for e in v {
                        order(e, terms);
                    }
                }
                Expr::Not(e) => order(e, terms),
                _ => (),
            }
        }
        /// Reads only data stored in id order: metadata columns, flags and
        /// the name (literals, wildcards, extensions, entry type).
        fn cheap(expr: &Expr, terms: &[Term]) -> bool {
            match expr {
                Expr::Term(i) => {
                    let t = &terms[*i];
                    match t.pattern {
                        Pattern::Filter(Filter::Metadata(_) | Filter::Extension(_))
                        | Pattern::EntryType => true,
                        Pattern::Literal | Pattern::Wildcard => !t.path,
                        _ => false,
                    }
                }
                Expr::Not(e) => cheap(e, terms),
                Expr::And(v) | Expr::Or(v) => v.iter().all(|e| cheap(e, terms)),
            }
        }
        let mut expression = query.expression.clone();
        if let Some(e) = &mut expression {
            order(e, &query.terms);
        }
        let prefilter = match &expression {
            Some(Expr::And(v)) => v
                .iter()
                .filter(|e| cheap(e, &query.terms))
                .cloned()
                .collect(),
            Some(e) if cheap(e, &query.terms) => vec![e.clone()],
            _ => Vec::new(),
        };
        let terms: Vec<Prepared> = query.terms.iter().map(Prepared::new).collect();
        let trigrams = expression.as_ref().and_then(|e| expr_trigrams(e, &terms));
        let anchor = anchor(expression.as_ref(), &terms);
        Self {
            terms,
            expression,
            prefilter,
            trigrams,
            anchor,
        }
    }

    /// Resolve `Filter::Parent` terms once via binary search on `index.sorted()`,
    /// turning per-entry full-path reconstruction into an O(1) parent-id check.
    fn bind_index(&mut self, index: &Index, cancel: &CancelToken) {
        if cancel.is_cancelled()
            || !self
                .terms
                .iter()
                .any(|p| matches!(p.term.pattern, Pattern::Filter(Filter::Parent(_))))
        {
            return;
        }
        let sep = std::path::MAIN_SEPARATOR as u8;
        let sorted = index.sorted();
        let mut scratch = Scratch::default();
        for p in &mut self.terms {
            if !matches!(p.term.pattern, Pattern::Filter(Filter::Parent(_))) {
                continue;
            }
            let raw_last = match p.needle.iter().rposition(|&b| b == sep) {
                Some(at) if at + 1 < p.needle.len() => &p.needle[at + 1..],
                _ => p.needle.as_slice(),
            };
            if raw_last.is_empty() || !p.needle.is_ascii() {
                continue;
            }
            let mut matched = Vec::new();
            let mut probe = |slice: &[u8]| {
                let key = slice.to_ascii_lowercase();
                let lo = sorted.partition_point(|&id| index.folded_name(id) < key.as_slice());
                let hi =
                    sorted[lo..].partition_point(|&id| index.folded_name(id) == key.as_slice());
                for &cand in &sorted[lo..lo + hi] {
                    if cancel.is_cancelled() {
                        return;
                    }
                    scratch.ready = None;
                    if scratch.path(index, cand, cancel) {
                        let path_bytes = if p.term.case_sensitive {
                            &scratch.path
                        } else {
                            &scratch.folded
                        };
                        if path_bytes == &p.needle {
                            matched.push(cand);
                        }
                    }
                }
            };
            probe(raw_last);
            if raw_last.len() != p.needle.len() {
                // Also match an indexed root whose own stored name contains separators.
                probe(&p.needle);
            }
            matched.sort_unstable();
            matched.dedup();
            p.resolved_parents = Some(matched);
        }
        let has_resolved_parent = self.terms.iter().any(|t| t.resolved_parents.is_some());
        if has_resolved_parent {
            let is_fast = |expr: &Expr| -> bool {
                fn check(expr: &Expr, terms: &[Prepared]) -> bool {
                    match expr {
                        Expr::Term(i) => {
                            let p = &terms[*i];
                            match p.term.pattern {
                                Pattern::Filter(Filter::Metadata(_) | Filter::Extension(_))
                                | Pattern::EntryType => true,
                                Pattern::Filter(Filter::Parent(_)) => p.resolved_parents.is_some(),
                                Pattern::Literal | Pattern::Wildcard => !p.term.path,
                                _ => false,
                            }
                        }
                        Expr::Not(e) => check(e, terms),
                        Expr::And(v) | Expr::Or(v) => v.iter().all(|e| check(e, terms)),
                    }
                }
                check(expr, &self.terms)
            };
            self.prefilter = match &self.expression {
                Some(Expr::And(v)) => v.iter().filter(|e| is_fast(e)).cloned().collect(),
                Some(e) if is_fast(e) => vec![e.clone()],
                _ => Vec::new(),
            };
        }
    }
    fn eval(
        &self,
        expr: &Expr,
        index: &Index,
        id: u32,
        scratch: &mut Scratch,
        cancel: &CancelToken,
    ) -> bool {
        match expr {
            Expr::And(v) => v.iter().all(|e| self.eval(e, index, id, scratch, cancel)),
            Expr::Or(v) => v.iter().any(|e| self.eval(e, index, id, scratch, cancel)),
            Expr::Not(e) => !self.eval(e, index, id, scratch, cancel),
            Expr::Term(i) => {
                let p = &self.terms[*i];
                let found = p
                    .term
                    .directory
                    .is_none_or(|d| d == (index.flags(id) & flags::DIR != 0))
                    && self.term(*i, p, index, id, scratch, cancel);
                found != p.term.negated
            }
        }
    }
    fn term(
        &self,
        term_idx: usize,
        p: &Prepared,
        index: &Index,
        id: u32,
        s: &mut Scratch,
        cancel: &CancelToken,
    ) -> bool {
        match &p.term.pattern {
            Pattern::EntryType => true,
            Pattern::Filter(Filter::Metadata(filter)) => metadata(filter, index, id),
            Pattern::Filter(Filter::Extension(_)) => {
                let name = if p.term.case_sensitive {
                    index.name(id)
                } else {
                    index.folded_name(id)
                };
                if index.flags(id) & flags::DIR != 0 {
                    return false;
                }
                let Some(dot) = memchr::memrchr(b'.', name) else {
                    return false;
                };
                dot != 0 && dot + 1 < name.len() && p.extensions.contains(&name[dot + 1..])
            }
            Pattern::Filter(Filter::Parent(_)) => {
                let parent_id = index.parent(id);
                if parent_id == ROOT_PARENT {
                    return false;
                }
                if let Some(resolved) = &p.resolved_parents {
                    return match resolved.as_slice() {
                        [] => false,
                        [only] => parent_id == *only,
                        many => many.binary_search(&parent_id).is_ok(),
                    };
                }
                s.path(index, parent_id, cancel)
                    && (if p.term.case_sensitive {
                        &s.path
                    } else {
                        &s.folded
                    }) == &p.needle
            }
            Pattern::Filter(Filter::Depth(want)) => {
                let mut cur = id;
                let mut depth = 0;
                while index.parent(cur) != ROOT_PARENT {
                    if depth > *want || cancel.is_cancelled() {
                        return false;
                    }
                    depth += 1;
                    cur = index.parent(cur);
                }
                depth == *want
            }
            _ => {
                if p.fast_path_literal && term_idx < u16::MAX as usize {
                    let ascii_needle = p.needle.is_ascii();
                    let self_non_utf8 = !p.term.case_sensitive
                        && !ascii_needle
                        && (index.flags(id) & flags::NAME_NOT_UTF8 != 0);
                    if !self_non_utf8 {
                        let parent_id = index.parent(id);
                        let Some(anc_state) =
                            s.ancestor_literal_state(index, parent_id, term_idx as u16, p, cancel)
                        else {
                            return false;
                        };
                        match anc_state {
                            2 => return true,
                            1 => {
                                let name = if p.term.case_sensitive {
                                    index.name(id)
                                } else {
                                    index.folded_name(id)
                                };
                                return p.finder.find(name).is_some();
                            }
                            _ => {}
                        }
                    }
                }
                let regex = matches!(p.term.pattern, Pattern::Regex(_));
                let hay = if p.term.path {
                    if !s.path(index, id, cancel) {
                        return false;
                    }
                    if p.term.case_sensitive || regex {
                        &s.path
                    } else {
                        &s.folded
                    }
                } else if p.term.case_sensitive || regex {
                    index.name(id)
                } else {
                    index.folded_name(id)
                };
                p.text_match_with_buf(hay, &mut s.glob_buf, cancel)
            }
        }
    }
}

fn width(bytes: &[u8]) -> Option<usize> {
    let n = match *bytes.first()? {
        0..=0x7f => 1,
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => return None,
    };
    std::str::from_utf8(bytes.get(..n)?).ok().map(|_| n)
}
fn glob(pattern: &[u8], hay: &[u8], cancel: &CancelToken) -> bool {
    let (mut p, mut h, mut star) = (0, 0, None);
    let mut steps = 0usize;
    while h < hay.len() {
        if steps.is_multiple_of(256) && cancel.is_cancelled() {
            return false;
        }
        steps += 1;
        if pattern.get(p) == Some(&b'*') {
            star = Some((p + 1, h));
            p += 1;
            continue;
        }
        if pattern.get(p) == Some(&b'?')
            && let Some(n) = width(&hay[h..])
        {
            p += 1;
            h += n;
            continue;
        }
        if pattern.get(p).is_some_and(|b| *b != b'?' && *b == hay[h]) {
            p += 1;
            h += 1;
            continue;
        }
        let Some((next, retry)) = star else {
            return false;
        };
        h = retry + 1;
        p = next;
        star = Some((next, h));
    }
    while pattern.get(p) == Some(&b'*') {
        p += 1;
    }
    p == pattern.len()
}

fn is_doublestar_dir_at(pattern: &[u8], i: usize, sep: u8) -> bool {
    (i == 0 || pattern[i - 1] == sep) && pattern.get(i..i + 3) == Some(&[b'*', b'*', sep])
}

fn has_doublestar_dir(pattern: &[u8], sep: u8) -> bool {
    (0..pattern.len()).any(|i| is_doublestar_dir_at(pattern, i, sep))
}

/// Bounded O(|pattern| * |hay|) NFA glob matcher supporting `**<sep>` as
/// zero-or-more directory segments (e.g. `E:\CAD\inspect\**\*.md` matching
/// both `E:\CAD\inspect\README.md` and `E:\CAD\inspect\a\b\README.md`, while
/// `E:\CAD\inspect\**\foo.md` does not match `E:\CAD\inspect\myfoo.md`).
fn glob_path(
    pattern: &[u8],
    hay: &[u8],
    sep: u8,
    buf: &mut Vec<bool>,
    cancel: &CancelToken,
) -> bool {
    if cancel.is_cancelled() {
        return false;
    }
    let m = pattern.len() + 1;
    // Flat 5-slot ring buffer accommodates UTF-8 `?` widths 1..=4 without
    // colliding with the current row (`(h + w) % 5 != h % 5` for `1 <= w <= 4`).
    buf.clear();
    buf.resize(5 * m, false);
    buf[0] = true;

    let close = |states: &mut [bool]| {
        for i in 0..pattern.len() {
            if !states[i] {
                continue;
            }
            if pattern[i] == b'*' {
                states[i + 1] = true;
                if is_doublestar_dir_at(pattern, i, sep) {
                    // `**/` at start or after `/` can match zero directories.
                    states[i + 3] = true;
                }
            }
        }
    };

    for h in 0..hay.len() {
        if h.is_multiple_of(256) && cancel.is_cancelled() {
            return false;
        }
        let cur_off = (h % 5) * m;
        close(&mut buf[cur_off..cur_off + m]);
        let next1_off = ((h + 1) % 5) * m;
        let byte = hay[h];
        let mut char_w: Option<Option<usize>> = None;
        for i in 0..pattern.len() {
            if !buf[cur_off + i] {
                continue;
            }
            match pattern[i] {
                b'*' => {
                    // The first `*` of `**/` only branches via epsilon to 0-dir
                    // (`i + 3`) or 1+-dir (`i + 1`); only the second `*` loops
                    // so 1+-dir paths must still match the trailing separator.
                    if !is_doublestar_dir_at(pattern, i, sep) {
                        buf[next1_off + i] = true;
                    }
                }
                b'?' => {
                    let w = *char_w.get_or_insert_with(|| width(&hay[h..]));
                    if let Some(w) = w {
                        buf[((h + w) % 5) * m + i + 1] = true;
                    }
                }
                b if b == byte => {
                    buf[next1_off + i + 1] = true;
                }
                _ => {}
            }
        }
        buf[cur_off..cur_off + m].fill(false);
    }

    let last_off = (hay.len() % 5) * m;
    close(&mut buf[last_off..last_off + m]);
    buf[last_off + pattern.len()]
}

/// Positive matching name ranges for visible rows. Path/filter/NOT terms
/// contribute no ranges. Unicode folding preserves original byte offsets.
/// At most 256 candidate ranges per query/row bound regex iteration work.
pub fn highlight_ranges(query: &Query, name: &[u8]) -> Vec<Range<usize>> {
    if !regex_input_allowed(name, &CancelToken::new()) {
        return Vec::new();
    }
    fn visit(expr: &Expr, negated: bool, query: &Query, name: &[u8], out: &mut Vec<Range<usize>>) {
        if out.len() >= 256 {
            return;
        }
        match expr {
            Expr::Not(e) => visit(e, !negated, query, name, out),
            Expr::And(v) | Expr::Or(v) => {
                for e in v {
                    visit(e, negated, query, name, out);
                }
            }
            Expr::Term(i) => {
                let term = &query.terms[*i];
                if negated != term.negated || term.path {
                    return;
                }
                let p = Prepared::new(term);
                let folded = folded(name, term.case_sensitive);
                let hay = if matches!(term.pattern, Pattern::Regex(_)) {
                    name
                } else {
                    &folded
                };
                if !p.text_match(hay, &CancelToken::new()) {
                    return;
                }
                match &term.pattern {
                    Pattern::Literal => out.extend(
                        p.finder
                            .find_iter(hay)
                            .take(256 - out.len())
                            .map(|at| at..at + p.needle.len()),
                    ),
                    Pattern::Wildcard => {
                        if !name.is_empty() {
                            out.push(0..name.len());
                        }
                    }
                    Pattern::WordLiteral(r) | Pattern::Regex(r) => out.extend(
                        r.regex
                            .find_iter(hay)
                            .take(256 - out.len())
                            .map(|m| m.range()),
                    ),
                    _ => (),
                }
            }
        }
    }
    let mut ranges = Vec::new();
    if let Some(e) = &query.expression {
        visit(e, false, query, name, &mut ranges);
    }
    ranges.sort_by_key(|r| (r.start, r.end));
    let mut merged: Vec<Range<usize>> = Vec::new();
    for range in ranges {
        if let Some(last) = merged.last_mut()
            && range.start <= last.end
        {
            last.end = last.end.max(range.end);
        } else {
            merged.push(range);
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrow_index::IndexBuilder;

    #[test]
    fn ordinary_queries_select_the_compact_literal_matcher() {
        for text in [
            "",
            "a",
            "!tmp log",
            "report 2024",
            "case:Report",
            "\"a phrase\"",
            "!case:\"Foo Bar\"",
        ] {
            assert!(
                matches!(
                    Matcher::new(&Query::parse(text).unwrap()),
                    Matcher::Plain(_)
                ),
                "{text}"
            );
        }
        for text in [
            "a|b",
            "*.log",
            "path:docs",
            "wholeword:report",
            "regex:report",
            "file:",
        ] {
            assert!(
                matches!(
                    Matcher::new(&Query::parse(text).unwrap()),
                    Matcher::General(_)
                ),
                "{text}"
            );
        }
    }

    #[test]
    fn name_prefilters_precede_path_work_and_paths_are_cancellable() {
        let b = IndexBuilder::new();
        let root = b.add_root(b"root", flags::DIR);
        let leaf = b.add(root, b"leaf", 0);
        let index = b.freeze();
        let Matcher::General(matcher) = Matcher::new(&Query::parse("path:root absent").unwrap())
        else {
            panic!("path requires general matcher");
        };
        let mut scratch = Scratch::default();
        assert!(!matcher.matches(&index, leaf, &mut scratch, &CancelToken::new()));
        assert!(
            scratch.chain.is_empty(),
            "name rejection must avoid path rebuild"
        );
        assert!(!scratch.path(&index, leaf, &CancelToken::cancelled()));
        assert!(
            scratch.chain.is_empty(),
            "cancellation must stop parent traversal"
        );
        assert!(
            !glob(b"*?a", b"aaaa", &CancelToken::cancelled()),
            "scalar wildcard retry must observe cancellation"
        );
    }
}
