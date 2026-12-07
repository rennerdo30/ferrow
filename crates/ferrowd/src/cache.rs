//! Bounded LRU query result cache for `ferrowd`.
//!
//! Avoids re-scanning millions of entries on:
//! - Virtual-list scrolling (`Request::Page` at successive offsets)
//! - Immediately following `Request::Count` after a complete `Request::Page`
//! - Interactive keystroke narrowing (`foo` -> `foob` -> `foobar`)
//!
//! Strictly bounded in memory (`MAX_ENTRIES`, `MAX_HITS_PER_ENTRY`,
//! `MAX_TOTAL_HITS`) and cleared immediately whenever a new snapshot is
//! published, so idle and live memory stay well within ADR 0007 budgets.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use ferrow_query::{Query, SortKey, TaggedHit};

/// Maximum cached queries retained at once.
const MAX_ENTRIES: usize = 8;
/// Maximum hits stored in a single cache entry (~2 MiB at 8 B/hit).
pub(crate) const MAX_HITS_PER_ENTRY: usize = 250_000;
/// Maximum hits summed across all cached entries (~8 MiB at 8 B/hit).
const MAX_TOTAL_HITS: usize = 1_000_000;

#[derive(Clone)]
pub(crate) struct CacheEntry {
    pub text: String,
    pub query: Query,
    pub sort: SortKey,
    pub descending: bool,
    /// `true` if `hits` contains every matching entry in the snapshot.
    /// `false` if `hits` is an exact sorted prefix.
    pub complete: bool,
    pub hits: Arc<Vec<TaggedHit>>,
}

struct State {
    snapshot_id: u64,
    total_hits: usize,
    /// Back is most recently used; front is least recently used.
    entries: VecDeque<CacheEntry>,
}

pub(crate) struct QueryCache {
    state: Mutex<State>,
}

impl QueryCache {
    pub fn new(snapshot_id: u64) -> Self {
        Self {
            state: Mutex::new(State {
                snapshot_id,
                total_hits: 0,
                entries: VecDeque::new(),
            }),
        }
    }

    /// Drop every cached entry and bind the cache to `snapshot_id` if it is
    /// strictly newer than the currently active snapshot.
    pub fn reset(&self, snapshot_id: u64) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if snapshot_id <= s.snapshot_id {
            return;
        }
        s.snapshot_id = snapshot_id;
        s.total_hits = 0;
        s.entries.clear();
    }

    /// Look up an exact `(text, query, sort, descending)` match that covers at
    /// least `min_len` rows (or is complete when `min_len` is `None`).
    /// Comparing the parsed `Query` prevents stale hits when relative date
    /// filters (e.g. `dm:today`, `dm:last5minutes`) advance across clock ticks.
    pub fn lookup_exact(
        &self,
        snapshot_id: u64,
        text: &str,
        query: &Query,
        sort: SortKey,
        descending: bool,
        min_len: Option<usize>,
    ) -> Option<CacheEntry> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.snapshot_id != snapshot_id {
            return None;
        }
        let pos = s.entries.iter().position(|e| {
            e.text == text
                && e.query == *query
                && e.sort == sort
                && e.descending == descending
                && (e.complete || min_len.is_some_and(|need| e.hits.len() >= need))
        })?;
        let entry = s.entries.remove(pos)?;
        let out = entry.clone();
        s.entries.push_back(entry);
        Some(out)
    }

    /// Look up the exact hit count for `(text, query)` from any complete cached
    /// entry (regardless of sort order).
    pub fn lookup_complete_count(
        &self,
        snapshot_id: u64,
        text: &str,
        query: &Query,
    ) -> Option<usize> {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.snapshot_id != snapshot_id {
            return None;
        }
        s.entries
            .iter()
            .rev()
            .find(|e| e.complete && e.text == text && e.query == *query)
            .map(|e| e.hits.len())
    }

    /// Find the smallest complete cached entry with matching `(sort, descending)`
    /// that `query` is a guaranteed refinement of.
    pub fn lookup_refinement(
        &self,
        snapshot_id: u64,
        query: &Query,
        sort: SortKey,
        descending: bool,
    ) -> Option<CacheEntry> {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.snapshot_id != snapshot_id {
            return None;
        }
        s.entries
            .iter()
            .filter(|e| {
                e.complete
                    && e.sort == sort
                    && e.descending == descending
                    && ferrow_query::is_refinement(&e.query, query)
            })
            .min_by_key(|e| e.hits.len())
            .cloned()
    }

    /// Find the smallest complete cached entry (any sort order) that `query` is
    /// a guaranteed refinement of, for fast `Request::Count`.
    pub fn lookup_refinement_any_sort(
        &self,
        snapshot_id: u64,
        query: &Query,
    ) -> Option<CacheEntry> {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.snapshot_id != snapshot_id {
            return None;
        }
        s.entries
            .iter()
            .filter(|e| e.complete && ferrow_query::is_refinement(&e.query, query))
            .min_by_key(|e| e.hits.len())
            .cloned()
    }

    /// Store `entry` if `snapshot_id` is still active and `entry.hits.len()`
    /// fits within `MAX_HITS_PER_ENTRY`. Evicts LRU entries to honor
    /// `MAX_ENTRIES` and `MAX_TOTAL_HITS`.
    pub fn insert(&self, snapshot_id: u64, entry: CacheEntry) {
        if entry.hits.len() > MAX_HITS_PER_ENTRY {
            return;
        }
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.snapshot_id != snapshot_id {
            return;
        }
        // Replace an existing entry for the same key, unless it has the exact
        // same resolved `Query` and is already strictly better (complete or a
        // longer prefix). A changed relative-date window always replaces stale data.
        if let Some(pos) = s.entries.iter().position(|e| {
            e.text == entry.text && e.sort == entry.sort && e.descending == entry.descending
        }) {
            let existing = &s.entries[pos];
            let existing_better = existing.query == entry.query
                && ((existing.complete && !entry.complete)
                    || (existing.complete == entry.complete
                        && existing.hits.len() > entry.hits.len()));
            if existing_better {
                let keep = s.entries.remove(pos).expect("valid position");
                s.entries.push_back(keep);
                return;
            }
            if let Some(removed) = s.entries.remove(pos) {
                s.total_hits = s.total_hits.saturating_sub(removed.hits.len());
            }
        }
        let new_len = entry.hits.len();
        while s.entries.len() >= MAX_ENTRIES || s.total_hits + new_len > MAX_TOTAL_HITS {
            let Some(evicted) = s.entries.pop_front() else {
                break;
            };
            s.total_hits = s.total_hits.saturating_sub(evicted.hits.len());
        }
        s.total_hits += new_len;
        s.entries.push_back(entry);
    }

    #[cfg(test)]
    pub fn stats(&self) -> (usize, usize) {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (s.entries.len(), s.total_hits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(text: &str, sort: SortKey, complete: bool, n: usize) -> CacheEntry {
        CacheEntry {
            text: text.to_owned(),
            query: Query::parse(text).unwrap(),
            sort,
            descending: false,
            complete,
            hits: Arc::new(
                (0..n as u32)
                    .map(|id| TaggedHit {
                        secondary: false,
                        id,
                    })
                    .collect(),
            ),
        }
    }

    #[test]
    fn enforces_entry_and_total_hit_budgets() {
        let cache = QueryCache::new(1);
        // Oversized entry is ignored.
        cache.insert(
            1,
            entry("huge", SortKey::Name, true, MAX_HITS_PER_ENTRY + 1),
        );
        assert_eq!(cache.stats(), (0, 0));

        // Insert 5 entries of 250k each -> total capped at 1M (4 entries).
        for i in 0..5 {
            cache.insert(
                1,
                entry(&format!("q{i}"), SortKey::Name, true, MAX_HITS_PER_ENTRY),
            );
        }
        let (count, total) = cache.stats();
        assert_eq!(count, 4);
        assert_eq!(total, MAX_TOTAL_HITS);
        // Oldest (`q0`) was evicted; newest (`q4`) stays.
        assert!(
            cache
                .lookup_exact(
                    1,
                    "q0",
                    &Query::parse("q0").unwrap(),
                    SortKey::Name,
                    false,
                    None
                )
                .is_none()
        );
        assert!(
            cache
                .lookup_exact(
                    1,
                    "q4",
                    &Query::parse("q4").unwrap(),
                    SortKey::Name,
                    false,
                    None
                )
                .is_some()
        );
    }

    #[test]
    fn reset_invalidates_stale_inserts_and_lookups() {
        let cache = QueryCache::new(1);
        let foo_q = Query::parse("foo").unwrap();
        cache.insert(1, entry("foo", SortKey::Name, true, 10));
        assert_eq!(cache.lookup_complete_count(1, "foo", &foo_q), Some(10));

        cache.reset(2);
        assert_eq!(cache.stats(), (0, 0));
        assert_eq!(cache.lookup_complete_count(1, "foo", &foo_q), None);
        // Stale in-flight insert from snapshot 1 is discarded.
        cache.insert(1, entry("bar", SortKey::Name, true, 10));
        assert_eq!(cache.stats(), (0, 0));
        // Out-of-order older reset cannot regress the active snapshot id.
        cache.insert(2, entry("bar", SortKey::Name, true, 5));
        cache.reset(1);
        assert_eq!(cache.stats(), (1, 5));
    }

    #[test]
    fn picks_smallest_complete_refinement_and_ignores_incomplete() {
        let cache = QueryCache::new(1);
        cache.insert(1, entry("a", SortKey::Name, true, 1000));
        cache.insert(1, entry("ab", SortKey::Name, true, 100));
        cache.insert(1, entry("abc", SortKey::Name, false, 10));

        let found = cache
            .lookup_refinement(1, &Query::parse("abcd").unwrap(), SortKey::Name, false)
            .unwrap();
        assert_eq!(found.text, "ab");
        assert_eq!(found.hits.len(), 100);
    }
}
