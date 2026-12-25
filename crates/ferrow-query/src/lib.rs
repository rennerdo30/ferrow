//! Query parser and parallel name matcher.
//!
//! Space means AND, `|` means OR, `!` means NOT and `<...>` groups terms.
//! Plain terms are substrings; wildcard terms match the whole name.
//! Quotes protect literal phrases. Modifiers and filters are described in
//! ADR 0004. Parsing and matching are bounded; errors carry byte spans.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use ferrow_index::{Index, TRIGRAM_BLOCK, TRIGRAM_MIN_ENTRIES};
pub use ferrow_index::{SortKey, SortStatus};

use rayon::prelude::*;

mod filters;
mod parser;
pub use parser::{
    DateField, Expr, Filter, MetadataFilter, ParseError, Pattern, Query, RegexPlan, Term,
};

/// Shared cancellation flag, checked per chunk while searching.
#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    flag: Arc<AtomicBool>,
}

impl CancelToken {
    /// Share an existing cancellation owner, for event-driven hosts.
    pub fn from_flag(flag: Arc<AtomicBool>) -> Self {
        Self { flag }
    }

    pub fn new() -> CancelToken {
        CancelToken::default()
    }

    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }

    /// A token that starts out cancelled.
    pub fn cancelled() -> CancelToken {
        let t = CancelToken::new();
        t.cancel();
        t
    }
}

/// Cancellation owner for an interactive query stream. Starting the next
/// query cancels the previous token without waiting for its workers.
#[derive(Default)]
pub struct QuerySession {
    active: Mutex<Option<CancelToken>>,
}

impl QuerySession {
    pub fn start(&self) -> CancelToken {
        let token = CancelToken::new();
        if let Some(previous) = self
            .active
            .lock()
            .expect("query session poisoned")
            .replace(token.clone())
        {
            previous.cancel();
        }
        token
    }
}

/// Search options.
#[derive(Clone, Default)]
pub struct SearchOptions {
    pub sort: SortKey,
    pub descending: bool,
    /// Stop after this many hits (in name-sort order).
    pub limit: Option<usize>,
    /// Cancellation flag shared with the caller.
    pub cancel: CancelToken,
    /// Only entries whose bit is set here are considered (bit `id % 64` of
    /// word `id / 64`); `None` considers every entry. Must cover every id
    /// of the index. Live updates use it to hide replaced entries without
    /// rebuilding the index.
    pub allowed: Option<Arc<Vec<u64>>>,
    /// Test hook invoked after a completed chunk with its chunk index.
    /// Other admitted chunks can run concurrently. Only present with the
    /// non-default `test-hooks` feature, so normal builds neither
    /// expose it nor pay for its dispatch.
    #[cfg(feature = "test-hooks")]
    pub on_block: Option<Arc<dyn Fn(usize) + Send + Sync>>,
}

impl fmt::Debug for SearchOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = f.debug_struct("SearchOptions");
        s.field("limit", &self.limit).field("cancel", &self.cancel);
        #[cfg(feature = "test-hooks")]
        s.field("on_block", &self.on_block.is_some());
        s.finish()
    }
}

/// Search outcome. `hits` are entry ids in name-sort order; on
/// cancellation an exact completed prefix of hits is returned.
/// `visited` counts the entries actually examined, so callers (and
/// tests) can prove that `limit`/cancellation stopped the scan early.
#[derive(Debug)]
pub struct SearchResult {
    /// Pending sorts return the existing name order without waiting.
    pub sort_status: SortStatus,
    /// Requested column was not indexed. No fallback results are returned.
    pub sort_unavailable: Option<SortKey>,
    pub hits: Vec<u32>,
    pub cancelled: bool,
    pub visited: usize,
}

/// Disjoint wall-clock spans from one operation. Select a median-total
/// sample, rather than adding independently selected component medians.
#[derive(Debug, Default, Clone, Copy)]
pub struct QueryTimings {
    pub total: std::time::Duration,
    pub prepare: std::time::Duration,
    pub scan: std::time::Duration,
    pub collect: std::time::Duration,
}

impl QueryTimings {
    pub fn unattributed(&self) -> std::time::Duration {
        self.total
            .saturating_sub(self.prepare + self.scan + self.collect)
    }
}

mod matcher;
mod narrow;
#[cfg(feature = "test-hooks")]
pub use matcher::take_compact_plan_for_test;
use matcher::{ArenaAnchor, EntryMatcher, Matcher, Scratch};
pub use matcher::{MAX_REGEX_INPUT_UNITS, highlight_ranges};
pub use narrow::{TaggedHit, filter_hits, filter_tagged_hits, is_refinement};

/// Entries admitted per worker chunk; cancellation also runs inside it.
const BLOCK_SIZE: usize = 4_096;
const CANCEL_INTERVAL: usize = 256;

/// Block size, exposed only to the test-hooks build so integration
/// tests can assert exact per-block behaviour.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub const BLOCK: usize = BLOCK_SIZE;

/// Run a search over the whole index, in name-sort order, in parallel.
///
/// At most one chunk per pool worker is admitted ahead of the completed
/// prefix. A limit stops admission as soon as that prefix has enough hits.
/// Cancellation is checked every 256 entries, including inside a chunk.
pub fn search(index: &Index, query: &Query, options: &SearchOptions) -> SearchResult {
    search_impl::<false>(index, query, options).0
}

/// Instrumented search for CI. The normal entry point compiles timers out.
pub fn search_with_timings(
    index: &Index,
    query: &Query,
    options: &SearchOptions,
) -> (SearchResult, QueryTimings) {
    search_impl::<true>(index, query, options)
}

fn search_impl<const TIMED: bool>(
    index: &Index,
    query: &Query,
    options: &SearchOptions,
) -> (SearchResult, QueryTimings) {
    let started = TIMED.then(std::time::Instant::now);
    let mut matcher = Matcher::new(query);
    matcher.bind_index(index, &options.cancel);
    let (result, mut timings) = match &matcher {
        Matcher::Plain(m) => search_prepared::<TIMED, _>(index, m, options, started),
        Matcher::General(m) => search_prepared::<TIMED, _>(index, m, options, started),
    };
    drop(matcher);
    if let Some(t) = started {
        timings.total = t.elapsed();
    }
    (result, timings)
}

fn search_prepared<const TIMED: bool, M: EntryMatcher>(
    index: &Index,
    matcher: &M,
    options: &SearchOptions,
    started: Option<std::time::Instant>,
) -> (SearchResult, QueryTimings) {
    let mut timings = QueryTimings::default();
    if options.cancel.is_cancelled() {
        let sort_status = index.sort_ticket(options.sort).map_or(
            if options.sort == SortKey::Name {
                SortStatus::Ready
            } else {
                SortStatus::Unavailable
            },
            |ticket| ticket.status(),
        );
        return (
            SearchResult {
                hits: Vec::new(),
                cancelled: true,
                visited: 0,
                sort_unavailable: (sort_status == SortStatus::Unavailable).then_some(options.sort),
                sort_status,
            },
            timings,
        );
    }
    let sort_status = if options.sort == SortKey::Name {
        SortStatus::Ready
    } else {
        index.request_sort_cancellable(options.sort, options.cancel.flag.clone())
    };
    if sort_status == SortStatus::Unavailable {
        if let Some(t) = started {
            timings.total = t.elapsed();
        }
        return (
            SearchResult {
                hits: Vec::new(),
                cancelled: options.cancel.is_cancelled(),
                visited: 0,
                sort_unavailable: Some(options.sort),
                sort_status,
            },
            timings,
        );
    }
    let metadata_order = index.metadata_order(options.sort, options.descending);
    // Name-prefix candidates are ordered by name. A prepared metadata order
    // addresses the complete index, so its positions must never use that slice.
    let sorted = if metadata_order.is_some() {
        index.sorted()
    } else {
        matcher.candidates(index)
    };
    let reverse = options.sort == SortKey::Name && options.descending;
    if let Some(allowed) = &options.allowed {
        assert!(
            allowed.len() * 64 >= index.len(),
            "allowed set must cover every id"
        );
    }
    #[cfg(feature = "test-hooks")]
    let has_block_hook = options.on_block.is_some();
    #[cfg(not(feature = "test-hooks"))]
    let has_block_hook = false;

    // Fast path: when a block-level trigram plan prunes enough of the index
    // (or on an unlimited search), scan ONLY surviving 256-entry blocks in
    // parallel and sort the matching hits directly — skipping both the full
    // arena scan and the 5M-27M `sorted` walk.
    if !has_block_hook
        && sorted.len() == index.len()
        && index.len() >= TRIGRAM_MIN_ENTRIES
        && options.limit != Some(0)
        && let Some(plan) = matcher.trigram_plan()
    {
        let should_build = options.limit.is_none()
            || index.trigrams_if_ready().is_some()
            || sample_is_selective(index, matcher, sorted.len(), options.limit, &options.cancel);
        if should_build && let Some(tri) = index.trigrams_or_build(&options.cancel.flag) {
            let block_mask = plan.eval(tri);
            let surviving: usize = block_mask.iter().map(|w| w.count_ones() as usize).sum();
            let use_sparse = match options.limit {
                None => surviving * 5 <= tri.num_blocks() * 4,
                Some(_) => surviving * 8 <= tri.num_blocks(),
            };
            if use_sparse {
                if let Some(t) = started {
                    timings.prepare = t.elapsed();
                }
                let scan_started = TIMED.then(std::time::Instant::now);
                let (mut hits, examined) = scan_trigram_blocks(
                    index,
                    matcher,
                    &block_mask,
                    options.allowed.as_deref().map(Vec::as_slice),
                    &options.cancel,
                );
                if let Some(t) = scan_started {
                    timings.scan = t.elapsed();
                }
                let collect_started = TIMED.then(std::time::Instant::now);
                let cancelled = options.cancel.is_cancelled();
                if cancelled {
                    hits.clear();
                } else {
                    let (eff_sort, eff_desc) = if metadata_order.is_some() {
                        (options.sort, options.descending)
                    } else if options.sort == SortKey::Name {
                        (SortKey::Name, options.descending)
                    } else {
                        (SortKey::Name, false)
                    };
                    sort_hits_in_place(index, &mut hits, eff_sort, eff_desc, options.limit);
                }
                if let Some(t) = collect_started {
                    timings.collect = t.elapsed();
                }
                let visited_out = if options.limit.is_none() && !cancelled {
                    index.len()
                } else {
                    examined.min(index.len().saturating_sub(1))
                };
                let result = SearchResult {
                    sort_status: if metadata_order.is_some() || options.sort == SortKey::Name {
                        SortStatus::Ready
                    } else {
                        sort_status
                    },
                    sort_unavailable: None,
                    hits,
                    cancelled,
                    visited: visited_out,
                };
                if let Some(t) = started {
                    timings.total = t.elapsed();
                }
                return (result, timings);
            }
        }
    }
    let combine = |pre: Option<Vec<u64>>| -> Option<std::borrow::Cow<'_, [u64]>> {
        match (pre, options.allowed.as_deref()) {
            (Some(mut pre), Some(allowed)) => {
                for (word, allow) in pre.iter_mut().zip(allowed) {
                    *word &= allow;
                }
                Some(std::borrow::Cow::Owned(pre))
            }
            (Some(pre), None) => Some(std::borrow::Cow::Owned(pre)),
            (None, Some(allowed)) => Some(std::borrow::Cow::Borrowed(allowed.as_slice())),
            (None, None) => None,
        }
    };
    // When the sample kept the plain walk but guessed wrong (hits that sit
    // late in the walk, such as CJK names, which sort last), the walk would
    // visit most of the index in random order. So the walk first covers
    // only the front of the index (`PagePlan::walk`); a page that is still
    // not full then switches to the id-order bits for the rest.
    let plan = plan_page(index, matcher, sorted.len(), options.limit, &options.cancel);
    let make_bits =
        |plan: &PagePlan| build_prefilter_bits(index, matcher, plan.anchor, &options.cancel);
    let pre = plan.as_ref().filter(|p| p.now).map(make_bits);
    let switch = plan
        .as_ref()
        .filter(|p| !p.now && options.limit.is_some_and(|limit| limit > 0));
    // The whole result, when the bits leave few entries: tested and sorted
    // here, without walking the order for them.
    let sort_few = |bits: &[u64]| -> Option<Vec<u32>> {
        if has_block_hook || options.limit.is_none() || sorted.len() != index.len() {
            return None;
        }
        let sort = if metadata_order.is_some() {
            options.sort
        } else {
            SortKey::Name
        };
        let few = match sort {
            SortKey::Folder => FEW_HITS_BY_FOLDER,
            _ => FEW_HITS,
        };
        let count: usize = bits.iter().map(|w| w.count_ones() as usize).sum();
        if count > few.min(index.len() / FEW_HITS_SHARE) {
            return None;
        }
        let mut hits = set_bits(bits);
        if !matcher.prefilter_is_exact() {
            hits = keep_matches(index, matcher, &hits, &options.cancel);
        }
        // A cancelled pass marked or tested only a part.
        if options.cancel.is_cancelled() {
            return None;
        }
        let descending = options.descending && (metadata_order.is_some() || reverse);
        sort_hits_in_place(index, &mut hits, sort, descending, options.limit);
        Some(hits)
    };
    // The bits are the prefilter's, not only the visibility set.
    let exact = pre.is_some();
    let mut bits = combine(pre);
    let width = rayon::current_num_threads();
    // Only a window of `width` chunks can be admitted ahead of the
    // completed prefix. A slow early chunk cannot accumulate unbounded
    // later results. One parallel operation owns the whole scan.
    struct Ordered {
        next: usize,
        prefix: usize,
        hits: usize,
        stop: bool,
        chunks: Vec<Option<Vec<u32>>>,
    }
    let ordered = Mutex::new(Ordered {
        next: 0,
        prefix: 0,
        hits: 0,
        stop: options.limit == Some(0),
        chunks: (0..sorted.len().div_ceil(BLOCK_SIZE))
            .map(|_| None)
            .collect(),
    });
    let ready = Condvar::new();
    let visited = AtomicUsize::new(0);
    if let Some(t) = started {
        timings.prepare = t.elapsed();
    }
    let scan_started = TIMED.then(std::time::Instant::now);
    // Admit chunks up to `end_chunk`; a second call continues from there.
    let scan = |end_chunk: usize, bits: Option<&[u64]>| {
        (0..width).into_par_iter().for_each(|_| {
            let mut scratch = Scratch::default();
            loop {
                let chunk = {
                    let mut state = ordered.lock().expect("query progress poisoned");
                    loop {
                        if state.stop || options.cancel.is_cancelled() || state.next >= end_chunk {
                            return;
                        }
                        if state.next < state.prefix + width {
                            let next = state.next;
                            state.next += 1;
                            break next;
                        }
                        // An admitted chunk always owns the missing prefix. Its
                        // completion (including cancellation) wakes every waiter.
                        state = ready.wait(state).expect("query progress poisoned");
                    }
                };
                let start = chunk * BLOCK_SIZE;
                let block = &sorted[start..(start + BLOCK_SIZE).min(sorted.len())];
                let mut found = Vec::new();
                let mut ordered_ids = Vec::new();
                let mut examined = 0;
                for offset in (0..block.len()).step_by(CANCEL_INTERVAL) {
                    if options.cancel.is_cancelled() {
                        break;
                    }
                    let end = (offset + CANCEL_INTERVAL).min(block.len());
                    let ids = if let Some(order) = &metadata_order {
                        ordered_ids.clear();
                        ordered_ids.extend(order.range(start + offset, start + end));
                        ordered_ids.as_slice()
                    } else if reverse {
                        ordered_ids.clear();
                        ordered_ids.extend(
                            (start + offset..start + end).map(|p| sorted[sorted.len() - 1 - p]),
                        );
                        ordered_ids.as_slice()
                    } else {
                        &sorted[start + offset..start + end]
                    };
                    for &id in ids {
                        if bits.is_some_and(|b| b[id as usize / 64] >> (id % 64) & 1 == 0) {
                            continue;
                        }
                        if matcher.matches(index, id, &mut scratch, &options.cancel)
                            && options.limit.is_none_or(|limit| found.len() < limit)
                        {
                            found.push(id);
                        }
                    }
                    if M::CANCELLABLE_TERM && options.cancel.is_cancelled() {
                        break;
                    }
                    examined += end - offset;
                }
                visited.fetch_add(examined, Ordering::Relaxed);
                #[cfg(feature = "test-hooks")]
                if examined == block.len()
                    && let Some(hook) = &options.on_block
                {
                    hook(chunk);
                }
                let mut state = ordered.lock().expect("query progress poisoned");
                if examined == block.len() {
                    state.chunks[chunk] = Some(found);
                    while state.prefix < state.chunks.len() {
                        let Some(hits) = &state.chunks[state.prefix] else {
                            break;
                        };
                        state.hits += hits.len();
                        state.prefix += 1;
                    }
                    if options.limit.is_some_and(|limit| state.hits >= limit) {
                        state.stop = true;
                    }
                }
                if options.cancel.is_cancelled() {
                    state.stop = true;
                }
                ready.notify_all();
            }
        });
    };
    let total_chunks = sorted.len().div_ceil(BLOCK_SIZE);
    let mut few = bits.as_deref().filter(|_| exact).and_then(sort_few);
    let boundary = |plan: &PagePlan| plan.walk.div_ceil(BLOCK_SIZE);
    match switch {
        _ if few.is_some() => {}
        Some(plan) if boundary(plan) < total_chunks => {
            let boundary = boundary(plan);
            scan(boundary, bits.as_deref());
            let unfilled = {
                let state = ordered.lock().expect("query progress poisoned");
                !state.stop && state.prefix == boundary
            };
            if unfilled && !options.cancel.is_cancelled() {
                bits = combine(Some(make_bits(plan)));
                few = bits.as_deref().and_then(sort_few);
                if few.is_none() {
                    scan(total_chunks, bits.as_deref());
                }
            }
        }
        _ => scan(total_chunks, bits.as_deref()),
    }
    if let Some(t) = scan_started {
        timings.scan = t.elapsed();
    }
    let collect_started = TIMED.then(std::time::Instant::now);
    let state = ordered.into_inner().expect("query progress poisoned");
    let sorted_few = few.is_some();
    // Cancellation returns an exact sorted prefix, dropping partial chunks.
    let mut hits: Vec<u32> = few.unwrap_or_else(|| {
        state
            .chunks
            .into_iter()
            .take(state.prefix)
            .flatten()
            .flatten()
            .collect()
    });
    if let Some(limit) = options.limit {
        hits.truncate(limit);
    }
    let visited = if sorted_few {
        index.len() // by the pass that made the bits
    } else {
        visited.into_inner()
    };
    if let Some(t) = collect_started {
        timings.collect = t.elapsed();
    }
    let result = SearchResult {
        sort_status: if metadata_order.is_some() || options.sort == SortKey::Name {
            SortStatus::Ready
        } else {
            sort_status
        },
        sort_unavailable: None,
        hits,
        cancelled: options.cancel.is_cancelled(),
        visited,
    };
    if let Some(t) = started {
        timings.total = t.elapsed();
    }
    (result, timings)
}

/// A first page still not full after this fraction of the walk switches to
/// the id-order prefilter bits for the rest…
const SWITCH_FRACTION: usize = 8;
/// …and after this one when a pass over the name arena makes the bits and
/// hardly any name has the anchor: that pass costs about as much as walking
/// this fraction of the index (names in name order are random memory
/// accesses).
const ARENA_SWITCH_FRACTION: usize = 64;
/// A page that is not expected to fill before that switch, but within
/// [`SWITCH_FRACTION`], gets only this fraction of the walk: its hits may all
/// be at the front. (One that would need even more gets no walk at all.)
const FRONT_FRACTION: usize = 128;
/// The pass stops at each name with the anchor and tests the entry. If every
/// name had it, that would cost at most as much as walking this fraction more.
/// (With a quarter, words of 10 to 30 % of the names gave up the walk too
/// early: often more than twice the work of the walk alone.)
const ANCHOR_WALK_FRACTION: usize = 2;
/// With at most this many marked entries (and at most 1 in
/// [`FEW_HITS_SHARE`]), testing and sorting them is cheaper than looking for
/// them along the whole order.
const FEW_HITS: usize = 32_768;
/// The same in folder order, where a comparison walks up two paths.
const FEW_HITS_BY_FOLDER: usize = FEW_HITS / 8;
const FEW_HITS_SHARE: usize = 128;
/// A count tests the blocks a trigram plan leaves when they are at most this
/// fraction of all, without a look at the anchor…
const FEW_BLOCKS_SHARE: usize = 8;
/// …and otherwise too, unless the anchor is this many times rarer than those
/// blocks: then a pass over the name arena is cheaper.
const RARE_ANCHOR: usize = 4;

/// How many of the sampled entries have the anchor in their name. The runs
/// are the ones [`plan_page`] samples.
fn sample_anchor(index: &Index, anchor: ArenaAnchor<'_>, cancel: &CancelToken) -> (usize, usize) {
    let (mut anchored, mut sampled) = (0, 0);
    for run in 0..PREFILTER_SAMPLE_RUNS {
        let range = sample_run(index, run);
        sampled += range.len();
        scan_arena(index, anchor, range, cancel, |_| anchored += 1);
    }
    (anchored, sampled)
}

/// The ids of one run of the sample.
fn sample_run(index: &Index, run: usize) -> std::ops::Range<usize> {
    let start = run * (index.len() / PREFILTER_SAMPLE_RUNS);
    start..(start + PREFILTER_SAMPLE_RUN).min(index.len())
}

/// Whether most names have the anchor: a pass over the name arena would stop
/// at them all, and testing every entry is as cheap.
fn is_common((anchored, sampled): (usize, usize)) -> bool {
    anchored * 2 > sampled
}

/// How the prefilter bits help to fill a page (see [`plan_page`]).
struct PagePlan<'a> {
    /// Make them before the walk.
    now: bool,
    /// Else: make them when the page is not full after this many entries.
    walk: usize,
    /// Make them with a pass over the name arena.
    anchor: Option<ArenaAnchor<'a>>,
}

/// Indexes smaller than this always use the plain ordered scan.
const PREFILTER_MIN_ENTRIES: usize = 1 << 16;
/// Selectivity sample: this many runs of `PREFILTER_SAMPLE_RUN` consecutive
/// ids. 8 x 4096 cost about 0.4 ms on a broad 5M query on CI; 8 x 1024
/// still separates "fills the page early" from "visits most of the index".
const PREFILTER_SAMPLE_RUNS: usize = 8;
const PREFILTER_SAMPLE_RUN: usize = 1_024;

/// For a query with cheap conjuncts (name, flags and metadata columns; see
/// `EntryMatcher::prefilter`) that few entries pass, mark the passing ids in
/// one id-order pass first.
///
/// The ordered scan walks name (or metadata) order, so each name or
/// metadata read is a random access into id-ordered storage. With a rare filter the scan
/// visits nearly every entry that way before the page fills; a sequential
/// pass plus one bit test per visited entry is several times cheaper. A
/// broad filter fills the page within a few blocks and keeps the plain scan.
/// The bits only skip entries: unless the cheap conjuncts are the whole query,
/// what they leave is tested in full.
fn plan_page<'a, M: EntryMatcher>(
    index: &Index,
    matcher: &'a M,
    candidates: usize,
    limit: Option<usize>,
    cancel: &CancelToken,
) -> Option<PagePlan<'a>> {
    let n = index.len();
    if !matcher.has_prefilter() || candidates < PREFILTER_MIN_ENTRIES {
        return None;
    }
    let anchor = matcher.arena_anchor();
    // Evenly spaced runs of consecutive ids: sequential reads. `passed`
    // counts the cheap conjuncts (what the bits would keep), `hits` the
    // whole query (how soon the page fills); the full matcher runs only
    // where the cheap part passed.
    let (mut sampled, mut passed, mut hits) = (0usize, 0usize, 0usize);
    let mut anchored = 0usize;
    let mut scratch = Scratch::default();
    let keep_walking = |anchored: usize, sampled: usize| {
        let anchor = anchor.filter(|_| !is_common((anchored, sampled)));
        let most = n / SWITCH_FRACTION;
        let walk = if anchor.is_some() {
            let stops = n.saturating_mul(anchored) / (sampled * ANCHOR_WALK_FRACTION);
            (n / ARENA_SWITCH_FRACTION + stops).min(most)
        } else {
            most
        };
        PagePlan {
            now: false,
            walk,
            anchor,
        }
    };
    for run in 0..PREFILTER_SAMPLE_RUNS {
        let range = sample_run(index, run);
        for id in range.clone() {
            sampled += 1;
            if matcher.prefilter(index, id as u32, &mut scratch, cancel) {
                passed += 1;
                if limit.is_some() {
                    hits += usize::from(matcher.matches(index, id as u32, &mut scratch, cancel));
                }
            }
        }
        if cancel.is_cancelled() {
            return None;
        }
        // A broad query keeps the plain scan; stop sampling as soon as that
        // is clear, so it pays for one run, not eight: the cheap part keeps
        // most entries (bits would skip little), or the page is expected to
        // fill within a small part of the index.
        if passed * 2 > sampled {
            // All of them have the anchor, if there is one.
            return Some(keep_walking(passed, sampled));
        }
        if let Some(anchor) = anchor {
            scan_arena(index, anchor, range, cancel, |_| anchored += 1);
        }
        let fills_early =
            limit.is_some_and(|limit| hits > 0 && limit.saturating_mul(sampled) / hits <= n / 64);
        if fills_early {
            return Some(keep_walking(anchored, sampled));
        }
    }
    let mut plan = keep_walking(anchored, sampled);
    match limit {
        // Every candidate is visited; skip only when most pass anyway.
        None => plan.now = passed * 2 < sampled,
        Some(limit) => {
            // Expected visits to fill the page: limit / hit rate.
            let visits = match hits {
                0 => usize::MAX,
                _ => (limit.saturating_mul(sampled) / hits).min(candidates),
            };
            if visits > n / SWITCH_FRACTION {
                plan.now = true;
            } else if visits > plan.walk {
                // That is if the hits are spread evenly. They can be all at
                // the front too: the newest files, sorted by date.
                plan.walk = n / FRONT_FRACTION;
            }
        }
    }
    Some(plan)
}

/// Call `found` for every entry in `ids` whose name has the anchor, in id
/// order. `memmem` runs over their part of the name arena in one piece, at
/// full SIMD bandwidth, instead of starting again for every name: several
/// times cheaper than testing each entry while few names have the anchor.
#[inline]
fn scan_arena(
    index: &Index,
    (finder, case_sensitive, _): ArenaAnchor<'_>,
    ids: std::ops::Range<usize>,
    cancel: &CancelToken,
    mut found: impl FnMut(usize),
) {
    if ids.is_empty() || cancel.is_cancelled() {
        return;
    }
    let n = index.len();
    let name_off = index.name_offsets();
    let name_len = index.name_lengths();
    let arena = if case_sensitive {
        index.raw_arena()
    } else {
        index.folded_arena()
    };
    let needle_len = finder.needle().len();
    let std::ops::Range { start, end } = ids;
    let byte_start = name_off[start] as usize;
    let byte_end = if end == n {
        arena.len()
    } else {
        name_off[end] as usize
    };
    let slice = &arena[byte_start..byte_end];
    let mut id = start;
    let mut pos = 0usize;
    let mut steps = 0usize;
    while pos < slice.len() {
        if steps.is_multiple_of(CANCEL_INTERVAL) && cancel.is_cancelled() {
            break;
        }
        steps += 1;
        let Some(at) = finder.find(&slice[pos..]) else {
            break;
        };
        let rel = pos + at;
        while id + 1 < end && (name_off[id + 1] as usize - byte_start) <= rel {
            id += 1;
        }
        let entry_start = name_off[id] as usize - byte_start;
        let entry_end = entry_start + name_len[id] as usize;
        // Both an interior hit (already matched `id`) and a cross-boundary
        // match (no valid hit can start later inside `id`) advance directly
        // to the first byte of `id + 1`.
        pos = entry_end;
        if rel + needle_len <= entry_end {
            found(id);
        }
    }
}

/// The ids of one [`BLOCK_SIZE`] chunk.
fn chunk_ids(index: &Index, chunk: usize) -> std::ops::Range<usize> {
    let start = chunk * BLOCK_SIZE;
    start..(start + BLOCK_SIZE).min(index.len())
}

/// The matches among `ids`, in the same order.
fn keep_matches<M: EntryMatcher>(
    index: &Index,
    matcher: &M,
    ids: &[u32],
    cancel: &CancelToken,
) -> Vec<u32> {
    ids.par_chunks(CANCEL_INTERVAL)
        .map_init(Scratch::default, |scratch, ids| {
            if cancel.is_cancelled() {
                return Vec::new();
            }
            let matches = |id: &u32| matcher.matches(index, *id, scratch, cancel);
            ids.iter().copied().filter(matches).collect()
        })
        .flatten_iter()
        .collect()
}

/// The ids whose bit is set, in id order.
fn set_bits(bits: &[u64]) -> Vec<u32> {
    let mut ids = Vec::with_capacity(bits.iter().map(|w| w.count_ones() as usize).sum());
    for (at, &word) in bits.iter().enumerate() {
        let mut word = word;
        while word != 0 {
            ids.push(at as u32 * 64 + word.trailing_zeros());
            word &= word - 1;
        }
    }
    ids
}

/// One parallel id-order pass marking the entries that pass the matcher's
/// cheap conjuncts.
fn build_prefilter_bits<M: EntryMatcher>(
    index: &Index,
    matcher: &M,
    anchor: Option<ArenaAnchor<'_>>,
    cancel: &CancelToken,
) -> Vec<u64> {
    let n = index.len();
    let mut bits = vec![0u64; n.div_ceil(64)];
    if let Some(anchor) = anchor {
        bits.par_chunks_mut(BLOCK_SIZE / 64)
            .enumerate()
            .for_each_init(Scratch::default, |scratch, (chunk, words)| {
                let ids = chunk_ids(index, chunk);
                let start = ids.start;
                scan_arena(index, anchor, ids, cancel, |id| {
                    if matcher.prefilter_after_anchor(index, id as u32, anchor.2, scratch, cancel) {
                        words[(id - start) / 64] |= 1 << (id % 64);
                    }
                });
            });
        return bits;
    }
    bits.par_chunks_mut(BLOCK_SIZE / 64)
        .enumerate()
        .for_each_init(Scratch::default, |scratch, (chunk, words)| {
            let start = chunk * BLOCK_SIZE;
            for (w, word) in words.iter_mut().enumerate() {
                if w % (CANCEL_INTERVAL / 64) == 0 && cancel.is_cancelled() {
                    return;
                }
                let base = start + w * 64;
                let mut value = 0u64;
                for bit in 0..64.min(n - base) {
                    let id = (base + bit) as u32;
                    value |= u64::from(matcher.prefilter(index, id, scratch, cancel)) << bit;
                }
                *word = value;
            }
        });
    // A cancelled build is incomplete; the scan sees the cancellation and
    // returns an empty exact prefix.
    bits
}

fn sample_is_selective<M: EntryMatcher>(
    index: &Index,
    matcher: &M,
    candidates: usize,
    limit: Option<usize>,
    cancel: &CancelToken,
) -> bool {
    let n = index.len();
    if candidates < PREFILTER_MIN_ENTRIES {
        return false;
    }
    let stride = n / PREFILTER_SAMPLE_RUNS;
    let (mut sampled, mut passed, mut hits) = (0usize, 0usize, 0usize);
    let mut scratch = Scratch::default();
    let use_prefilter = matcher.has_prefilter();
    for run in 0..PREFILTER_SAMPLE_RUNS {
        let start = run * stride;
        for id in start..(start + PREFILTER_SAMPLE_RUN).min(n) {
            sampled += 1;
            if use_prefilter {
                if matcher.prefilter(index, id as u32, &mut scratch, cancel) {
                    passed += 1;
                    if limit.is_some() {
                        hits +=
                            usize::from(matcher.matches(index, id as u32, &mut scratch, cancel));
                    }
                }
            } else if matcher.matches(index, id as u32, &mut scratch, cancel) {
                passed += 1;
                hits += 1;
            }
        }
        if cancel.is_cancelled() {
            return false;
        }
        let fills_early =
            limit.is_some_and(|limit| hits > 0 && limit.saturating_mul(sampled) / hits <= n / 64);
        if passed * 2 > sampled || fills_early {
            return false;
        }
    }
    match limit {
        None => passed * 2 < sampled,
        Some(limit) => hits == 0 || (limit.saturating_mul(sampled) / hits).min(candidates) > n / 8,
    }
}

/// Scan only the 256-entry blocks whose bit is set in `block_mask` in parallel,
/// returning all matching entry ids and the exact number of entries examined.
fn scan_trigram_blocks<M: EntryMatcher>(
    index: &Index,
    matcher: &M,
    block_mask: &[u64],
    allowed: Option<&[u64]>,
    cancel: &CancelToken,
) -> (Vec<u32>, usize) {
    let n = index.len();
    let examined = AtomicUsize::new(0);
    let per_word: Vec<Vec<u32>> = block_mask
        .par_iter()
        .enumerate()
        .filter(|(_, word)| **word != 0)
        .map_init(Scratch::default, |scratch, (word_idx, &word)| {
            let mut found = Vec::new();
            let mut w = word;
            let mut local_examined = 0usize;
            while w != 0 {
                if cancel.is_cancelled() {
                    break;
                }
                let bit = w.trailing_zeros() as usize;
                w &= w - 1;
                let block = word_idx * 64 + bit;
                let start = block * TRIGRAM_BLOCK;
                if start >= n {
                    break;
                }
                let end = (start + TRIGRAM_BLOCK).min(n);
                for id in start..end {
                    if let Some(allow) = allowed
                        && (allow[id / 64] >> (id % 64)) & 1 == 0
                    {
                        continue;
                    }
                    if matcher.matches(index, id as u32, scratch, cancel) {
                        found.push(id as u32);
                    }
                }
                local_examined += end - start;
            }
            examined.fetch_add(local_examined, Ordering::Relaxed);
            found
        })
        .collect();
    let total_hits: usize = per_word.iter().map(Vec::len).sum();
    let mut hits = Vec::with_capacity(total_hits);
    for chunk in per_word {
        hits.extend_from_slice(&chunk);
    }
    (hits, examined.into_inner())
}

/// Sort `hits` in place into the exact order produced by an ordered scan over
/// `index`, using O(H) partial selection when `limit` is small relative to `hits`.
fn sort_hits_in_place(
    index: &Index,
    hits: &mut Vec<u32>,
    sort: SortKey,
    descending: bool,
    limit: Option<usize>,
) {
    if hits.len() <= 1 {
        if let Some(lim) = limit {
            hits.truncate(lim);
        }
        return;
    }
    let cmp_name = |a: u32, b: u32| -> std::cmp::Ordering {
        index
            .folded_name(a)
            .cmp(index.folded_name(b))
            .then_with(|| index.name(a).cmp(index.name(b)))
            .then_with(|| a.cmp(&b))
    };
    let cmp_folder = |a: u32, b: u32| -> std::cmp::Ordering {
        let pa = index.parent(a);
        let pb = index.parent(b);
        if pa == pb {
            return cmp_name(a, b);
        }
        let mut ca = Vec::with_capacity(8);
        let mut cur = pa;
        while cur != ferrow_index::ROOT_PARENT {
            ca.push(cur);
            cur = index.parent(cur);
        }
        let mut cb = Vec::with_capacity(8);
        let mut cur = pb;
        while cur != ferrow_index::ROOT_PARENT {
            cb.push(cur);
            cur = index.parent(cur);
        }
        let mut ia = ca.len();
        let mut ib = cb.len();
        let folder_ord = loop {
            match (ia > 0, ib > 0) {
                (false, false) => break std::cmp::Ordering::Equal,
                (false, true) => break std::cmp::Ordering::Less,
                (true, false) => break std::cmp::Ordering::Greater,
                (true, true) => {
                    ia -= 1;
                    ib -= 1;
                    let xa = ca[ia];
                    let xb = cb[ib];
                    if xa != xb {
                        break cmp_name(xa, xb);
                    }
                }
            }
        };
        let o = if descending {
            folder_ord.reverse()
        } else {
            folder_ord
        };
        o.then_with(|| cmp_name(a, b))
    };
    let cmp = |&a: &u32, &b: &u32| -> std::cmp::Ordering {
        if sort == SortKey::Name {
            let o = cmp_name(a, b);
            return if descending { o.reverse() } else { o };
        }
        if sort == SortKey::Folder {
            return cmp_folder(a, b);
        }
        let va = index.metadata_value(sort, a);
        let vb = index.metadata_value(sort, b);
        match (va, vb) {
            (Some(x), Some(y)) => {
                let o = x.cmp(&y);
                (if descending { o.reverse() } else { o }).then_with(|| cmp_name(a, b))
            }
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => cmp_name(a, b),
        }
    };
    if let Some(lim) = limit
        && lim < hits.len()
    {
        if lim == 0 {
            hits.clear();
            return;
        }
        if lim * 4 < hits.len() {
            hits.select_nth_unstable_by(lim, cmp);
            hits.truncate(lim);
        }
    }
    hits.par_sort_unstable_by(cmp);
    if let Some(lim) = limit {
        hits.truncate(lim);
    }
}

/// Count all hits without storing them. Returns the count found and
/// whether the count was cut short by cancellation.
pub fn count(index: &Index, query: &Query, cancel: &CancelToken) -> (usize, bool) {
    count_impl::<false>(index, query, cancel, None).0
}

/// [`count`] restricted to entries whose bit is set in `allowed` (see
/// [`SearchOptions::allowed`]).
pub fn count_allowed(
    index: &Index,
    query: &Query,
    cancel: &CancelToken,
    allowed: Option<&[u64]>,
) -> (usize, bool) {
    if let Some(allowed) = allowed {
        assert!(
            allowed.len() * 64 >= index.len(),
            "allowed set must cover every id"
        );
    }
    count_impl::<false>(index, query, cancel, allowed).0
}

pub fn count_with_timings(
    index: &Index,
    query: &Query,
    cancel: &CancelToken,
) -> ((usize, bool), QueryTimings) {
    count_impl::<true>(index, query, cancel, None)
}

fn count_impl<const TIMED: bool>(
    index: &Index,
    query: &Query,
    cancel: &CancelToken,
    allowed: Option<&[u64]>,
) -> ((usize, bool), QueryTimings) {
    let started = TIMED.then(std::time::Instant::now);
    let mut matcher = Matcher::new(query);
    matcher.bind_index(index, cancel);
    let (result, mut timings) = match &matcher {
        Matcher::Plain(m) => count_prepared::<TIMED, _>(index, m, cancel, started, allowed),
        Matcher::General(m) => count_prepared::<TIMED, _>(index, m, cancel, started, allowed),
    };
    drop(matcher);
    if let Some(t) = started {
        timings.total = t.elapsed();
    }
    (result, timings)
}

/// The cheapest way to count: the blocks a trigram plan leaves, else a pass
/// over the name arena for the anchor, else (neither) a test of every entry.
fn plan_count<'a, M: EntryMatcher>(
    index: &Index,
    matcher: &'a M,
    cancel: &CancelToken,
) -> (Option<Vec<u64>>, Option<ArenaAnchor<'a>>) {
    let anchor = matcher.arena_anchor();
    let mask = if index.len() >= TRIGRAM_MIN_ENTRIES
        && let Some(plan) = matcher.trigram_plan()
        && let Some(tri) = index.trigrams_or_build(&cancel.flag)
    {
        let mask = plan.eval(tri);
        let left: usize = mask.iter().map(|w| w.count_ones() as usize).sum();
        (left * 5 <= tri.num_blocks() * 4).then_some((mask, left, tri.num_blocks()))
    } else {
        None
    };
    match (mask, anchor) {
        (Some((mask, left, blocks)), Some(anchor)) if left * FEW_BLOCKS_SHARE > blocks => {
            let (anchored, sampled) = sample_anchor(index, anchor, cancel);
            if anchored * RARE_ANCHOR * blocks <= sampled * left {
                (None, Some(anchor))
            } else {
                (Some(mask), None)
            }
        }
        (Some((mask, ..)), _) => (Some(mask), None),
        (None, Some(anchor))
            if M::RETESTS_ANCHOR && is_common(sample_anchor(index, anchor, cancel)) =>
        {
            (None, None)
        }
        (None, anchor) => (None, anchor),
    }
}

fn count_prepared<const TIMED: bool, M: EntryMatcher>(
    index: &Index,
    matcher: &M,
    cancel: &CancelToken,
    started: Option<std::time::Instant>,
    allowed: Option<&[u64]>,
) -> ((usize, bool), QueryTimings) {
    let mut timings = QueryTimings::default();
    let candidates = matcher.candidates(index);
    let use_candidates = candidates.len() < index.len();
    let (block_mask, anchor) = if use_candidates {
        (None, None)
    } else {
        plan_count(index, matcher, cancel)
    };
    if let Some(t) = started {
        timings.prepare = t.elapsed();
    }
    let scan_started = TIMED.then(std::time::Instant::now);
    let total: usize = if use_candidates {
        candidates
            .par_chunks(BLOCK_SIZE)
            .map_init(Scratch::default, |scratch, chunk| {
                let mut local = 0usize;
                for sub in chunk.chunks(CANCEL_INTERVAL) {
                    if cancel.is_cancelled() {
                        break;
                    }
                    local += match allowed {
                        None => sub
                            .iter()
                            .filter(|&&id| matcher.matches(index, id, scratch, cancel))
                            .count(),
                        Some(bits) => sub
                            .iter()
                            .filter(|&&id| {
                                (bits[id as usize / 64] >> (id % 64)) & 1 != 0
                                    && matcher.matches(index, id, scratch, cancel)
                            })
                            .count(),
                    };
                }
                local
            })
            .sum()
    } else if let Some(mask) = block_mask {
        let n = index.len();
        mask.par_iter()
            .enumerate()
            .filter(|(_, word)| **word != 0)
            .map_init(Scratch::default, |scratch, (word_idx, &word)| {
                let mut local = 0usize;
                let mut w = word;
                while w != 0 {
                    if cancel.is_cancelled() {
                        break;
                    }
                    let bit = w.trailing_zeros() as usize;
                    w &= w - 1;
                    let start = (word_idx * 64 + bit) * TRIGRAM_BLOCK;
                    if start >= n {
                        break;
                    }
                    let end = (start + TRIGRAM_BLOCK).min(n);
                    local += match allowed {
                        None => (start..end)
                            .filter(|&id| matcher.matches(index, id as u32, scratch, cancel))
                            .count(),
                        Some(bits) => (start..end)
                            .filter(|&id| {
                                (bits[id / 64] >> (id % 64)) & 1 != 0
                                    && matcher.matches(index, id as u32, scratch, cancel)
                            })
                            .count(),
                    };
                }
                local
            })
            .sum()
    } else if let Some(anchor) = anchor {
        (0..index.len().div_ceil(BLOCK_SIZE))
            .into_par_iter()
            .map_init(Scratch::default, |scratch, chunk| {
                let mut local = 0usize;
                scan_arena(index, anchor, chunk_ids(index, chunk), cancel, |id| {
                    let shown = allowed.is_none_or(|bits| bits[id / 64] >> (id % 64) & 1 != 0);
                    local += usize::from(
                        shown
                            && matcher
                                .matches_after_anchor(index, id as u32, anchor.2, scratch, cancel),
                    );
                });
                local
            })
            .sum()
    } else {
        (0..index.len().div_ceil(BLOCK_SIZE))
            .into_par_iter()
            .map_init(Scratch::default, |scratch, chunk| {
                let start = chunk * BLOCK_SIZE;
                let end = (start + BLOCK_SIZE).min(index.len());
                let mut total = 0;
                for start in (start..end).step_by(CANCEL_INTERVAL) {
                    if cancel.is_cancelled() {
                        break;
                    }
                    let range = start..(start + CANCEL_INTERVAL).min(end);
                    total += match allowed {
                        None => range
                            .filter(|&id| matcher.matches(index, id as u32, scratch, cancel))
                            .count(),
                        Some(bits) => range
                            .filter(|&id| {
                                bits[id / 64] >> (id % 64) & 1 != 0
                                    && matcher.matches(index, id as u32, scratch, cancel)
                            })
                            .count(),
                    };
                }
                total
            })
            .sum()
    };
    if let Some(t) = scan_started {
        timings.scan = t.elapsed();
    }
    let result = (total, cancel.is_cancelled());
    if let Some(t) = started {
        timings.total = t.elapsed();
    }
    (result, timings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrow_index::{IndexBuilder, flags};

    fn sample() -> Index {
        let b = IndexBuilder::new();
        let root = b.add_root(b"root", flags::DIR);
        b.add(root, b"Report 2024.txt", 0);
        b.add(root, b"report draft.txt", 0);
        b.add(root, b"Budget 2024.xlsx", 0);
        b.add(root, b"notes tmp.log", 0);
        b.add(root, "Ärger gross.txt".as_bytes(), 0);
        b.freeze()
    }

    fn names(idx: &Index, result: &SearchResult) -> Vec<String> {
        result
            .hits
            .iter()
            .map(|&id| String::from_utf8(idx.name(id).to_vec()).unwrap())
            .collect()
    }

    /// Pictures together, as on a real disk, among names with a rare word.
    fn clustered() -> Index {
        let b = IndexBuilder::new();
        let root = b.add_root(b"root", flags::DIR);
        for i in 0..100_000 {
            let name = match i {
                _ if i / 1_024 % 5 == 0 => format!("holiday {i}.jpg"),
                _ if i % 1_000 == 7 => format!("main 報告 {i}.rs"),
                _ => format!("main {i}.rs"),
            };
            b.add(root, name.as_bytes(), 0);
        }
        b.freeze()
    }

    fn general(query: &str) -> matcher::GeneralMatcher {
        match Matcher::new(&Query::parse(query).unwrap()) {
            Matcher::General(m) => m,
            Matcher::Plain(_) => panic!("{query} is a plain query"),
        }
    }

    /// A pass over the name arena stops at every name with the anchor: with
    /// a common one the walk goes on as long as without the pass.
    #[test]
    fn a_common_letter_does_not_end_the_walk_early() {
        let index = clustered();
        let n = index.len();
        let cancel = CancelToken::new();
        let plan = |matcher: &matcher::GeneralMatcher| {
            let plan = plan_page(&index, matcher, n, Some(2_000), &cancel).unwrap();
            (plan.walk, plan.anchor.is_some())
        };
        assert_eq!(plan(&general("path:src i")), (n / SWITCH_FRACTION, false));
        assert_eq!(plan(&general("ext:jpg a")), (n / SWITCH_FRACTION, false));
        let (walk, anchor) = plan(&general("path:src 7"));
        assert!(anchor && walk > n / 16, "two names of five: {walk}");
        let (walk, anchor) = plan(&general("path:src 報告"));
        assert!(anchor && walk < n / 60, "one name of a thousand: {walk}");
    }

    /// The bits are only made at once when the page would need an eighth of
    /// the index even with evenly spread hits. Below that its hits may all be
    /// at the front, so that is looked at first.
    #[test]
    fn a_page_that_may_fill_early_looks_at_the_front_first() {
        let index = clustered();
        let n = index.len();
        let cancel = CancelToken::new();
        // One name of about 1,250 has the word.
        let matcher = general("path:root 報告");
        let plan = |limit| {
            let plan = plan_page(&index, &matcher, n, Some(limit), &cancel).unwrap();
            (plan.now, plan.walk)
        };
        let (now, walk) = plan(1);
        assert!(!now && walk >= n / ARENA_SWITCH_FRACTION, "{walk}");
        assert_eq!(plan(5), (false, n / FRONT_FRACTION));
        assert!(plan(100).0);
        // Without a hit in the sample there is nothing to wait for.
        assert!(
            plan_page(&index, &general("path:x 報告"), n, Some(5), &cancel)
                .unwrap()
                .now
        );
    }

    #[test]
    fn a_count_uses_the_cheapest_way() {
        let index = clustered();
        let cancel = CancelToken::new();
        let way = |matcher: &matcher::GeneralMatcher| {
            let (blocks, anchor) = plan_count(&index, matcher, &cancel);
            (blocks.is_some(), anchor.is_some())
        };
        // One block in five has pictures.
        assert_eq!(way(&general("ext:jpg a")), (true, false));
        assert_eq!(way(&general("pic: 7")), (true, false));
        // One name of a thousand, in a fifth of the blocks.
        assert_eq!(way(&general("*報告*")), (false, true));
        // Every name, and no trigram.
        assert_eq!(way(&general("path:src i")), (false, false));
    }

    #[test]
    fn allowed_set_hides_entries_from_search_and_count() {
        let idx = sample();
        let q = Query::parse("2024").unwrap();
        let all = search(&idx, &q, &SearchOptions::default());
        assert_eq!(names(&idx, &all).len(), 2);
        let hidden = all.hits[0];
        let mut allowed = vec![u64::MAX; idx.len().div_ceil(64)];
        allowed[hidden as usize / 64] &= !(1 << (hidden % 64));
        let allowed = Arc::new(allowed);
        let opts = SearchOptions {
            allowed: Some(allowed.clone()),
            ..SearchOptions::default()
        };
        let some = search(&idx, &q, &opts);
        assert_eq!(some.hits, vec![all.hits[1]]);
        let cancel = CancelToken::new();
        assert_eq!(count_allowed(&idx, &q, &cancel, Some(&allowed)), (1, false));
        assert_eq!(count_allowed(&idx, &q, &cancel, None), (2, false));
    }

    #[test]
    fn parse_grammar() {
        let q = Query::parse("report 2024").unwrap();
        assert_eq!(
            q.terms.iter().map(|t| t.text.as_str()).collect::<Vec<_>>(),
            ["report", "2024"]
        );
        let q = Query::parse("!tmp log").unwrap();
        assert!(q.terms[0].negated && q.terms[0].text == "tmp");
        assert!(!q.terms[1].negated && q.terms[1].text == "log");
        let q = Query::parse("\"report 2024\"").unwrap();
        assert_eq!(q.terms.len(), 1);
        assert_eq!(q.terms[0].text, "report 2024");
        let q = Query::parse("case:Report").unwrap();
        assert!(q.terms[0].case_sensitive && q.terms[0].text == "Report");
        let q = Query::parse("!case:\"Foo Bar\"").unwrap();
        assert!(q.terms[0].negated && q.terms[0].case_sensitive);
        assert_eq!(q.terms[0].text, "Foo Bar");
        let q = Query::parse("  \t ").unwrap();
        assert!(q.terms.is_empty());
    }

    #[test]
    fn parse_errors_are_precise_and_never_panic() {
        assert_eq!(
            Query::parse("foo \"bar"),
            Err(ParseError::UnclosedQuote { at: 4 })
        );
        assert_eq!(Query::parse("!"), Err(ParseError::EmptyTerm { at: 0 }));
        assert_eq!(
            Query::parse("ok \"\""),
            Err(ParseError::EmptyTerm { at: 3 })
        );
        assert_eq!(Query::parse("case:"), Err(ParseError::EmptyTerm { at: 0 }));
        // Adversarial inputs must not panic.
        for s in [
            "\"",
            "!",
            "case:",
            "!case:",
            "\"\"",
            "!!",
            "a\"b\"c",
            "case:case:",
            "日本語 !",
            "\"\u{10FFFF}\"",
            "casecase:x",
        ] {
            let _ = Query::parse(s);
        }
    }

    #[test]
    fn matches_case_insensitive_by_default() {
        let idx = sample();
        let r = search(
            &idx,
            &Query::parse("REPORT").unwrap(),
            &SearchOptions::default(),
        );
        assert_eq!(names(&idx, &r), ["Report 2024.txt", "report draft.txt"]);
    }

    #[test]
    fn matches_case_sensitive_term() {
        let idx = sample();
        let r = search(
            &idx,
            &Query::parse("case:report").unwrap(),
            &SearchOptions::default(),
        );
        assert_eq!(names(&idx, &r), ["report draft.txt"]);
    }

    #[test]
    fn matches_and_not_and_quotes() {
        let idx = sample();
        let r = search(
            &idx,
            &Query::parse("2024 !budget").unwrap(),
            &SearchOptions::default(),
        );
        assert_eq!(names(&idx, &r), ["Report 2024.txt"]);
        let r = search(
            &idx,
            &Query::parse("\"report 2024\"").unwrap(),
            &SearchOptions::default(),
        );
        assert_eq!(names(&idx, &r), ["Report 2024.txt"]);
        // Without quotes "2024.txt" is one term and still matches 2 files.
        let r = search(
            &idx,
            &Query::parse("2024.txt").unwrap(),
            &SearchOptions::default(),
        );
        assert_eq!(r.hits.len(), 1);
    }

    #[test]
    fn matches_nonascii_case_insensitively() {
        let idx = sample();
        let r = search(
            &idx,
            &Query::parse("ärger GROSS").unwrap(),
            &SearchOptions::default(),
        );
        assert_eq!(names(&idx, &r), ["Ärger gross.txt"]);
    }

    #[test]
    fn limit_truncates_in_sort_order() {
        let idx = sample();
        let opts = SearchOptions {
            limit: Some(2),
            ..SearchOptions::default()
        };
        // Empty query matches everything, in name-sort order.
        let r = search(&idx, &Query::parse("").unwrap(), &opts);
        assert_eq!(r.hits.len(), 2);
        assert_eq!(r.hits[0], idx.sorted()[0]);
        assert_eq!(r.hits[1], idx.sorted()[1]);
    }

    #[test]
    fn default_case_matching_unifies_final_sigma() {
        let b = IndexBuilder::new();
        b.add_root("ς".as_bytes(), 0);
        let idx = b.freeze();
        let r = search(&idx, &Query::parse("Σ").unwrap(), &SearchOptions::default());
        assert_eq!(r.hits.len(), 1);
        let r = search(&idx, &Query::parse("σ").unwrap(), &SearchOptions::default());
        assert_eq!(r.hits.len(), 1);
    }

    #[test]
    fn cancelled_search_reports_it() {
        let idx = sample();
        let opts = SearchOptions {
            cancel: CancelToken::cancelled(),
            ..SearchOptions::default()
        };
        let r = search(&idx, &Query::parse("report").unwrap(), &opts);
        assert!(r.cancelled);
        assert!(r.hits.is_empty());
    }

    #[test]
    fn count_matches_search() {
        let idx = sample();
        let q = Query::parse("2024").unwrap();
        let (n, cancelled) = count(&idx, &q, &CancelToken::new());
        assert_eq!(n, 2);
        assert!(!cancelled);
    }
}
