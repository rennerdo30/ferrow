//! `ferrowd`, the Ferrow background index service (M2b).
//!
//! The daemon holds the index as an immutable [`Snapshot`]
//! behind an `Arc` swap: building a new index never blocks
//! readers, and swapping is one pointer store. Connections are
//! served with bounded workers over `ferrow-ipc`. Accept, signal and clean
//! persistence waits park on events; only dirty state arms a one-shot deadline.
//!
//! Until M2c, system replies require an OS-authenticated privileged caller;
//! development replies require the starting user. Refusals contain no index data.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ferrow_index::{Index, IndexBuilder};
use ferrow_ipc::{
    CallerIdentity, Endpoint, ErrorCode, Listener, Request, Response, serve_cancellable,
};
use ferrow_query::{CancelToken, Query, SearchOptions};
use ferrow_walk::{ScanReport, WalkOptions};

pub mod access;
pub mod accounts;
mod admission;
mod cache;
pub mod control;
#[cfg(any(unix, test))]
mod definition;
pub mod eventlog;
pub mod health;
pub mod install;
pub mod live;
#[cfg(windows)]
mod live_windows;
pub mod memory;
pub mod persistence;
pub mod protection;
pub mod saved;

/// One immutable index plus how it was produced.
pub struct Snapshot {
    pub index: Arc<Index>,
    /// Live changes on top of `index` (M2d); `None` for a plain index.
    pub live: Option<Arc<live::LiveView>>,
    /// Short mode label, e.g. `walk`, `loaded index file`, `empty`.
    pub mode: String,
    /// Backend report line for `Status` replies.
    pub report: String,
}

impl Snapshot {
    /// Entries a search can return.
    pub fn entries(&self) -> usize {
        self.live
            .as_ref()
            .map_or(self.index.len(), |live| live.entries)
    }

    /// The index holding a hit.
    fn index_of(&self, hit: Hit) -> &Index {
        match (hit.delta, &self.live) {
            (true, Some(live)) => &live.delta,
            _ => &self.index,
        }
    }

    fn metadata_of(&self, hit: Hit) -> ferrow_index::EntryMetadata {
        match (hit.delta, &self.live) {
            (true, Some(live)) => live.delta.metadata(hit.id),
            (false, Some(live)) => live.base_metadata(&self.index, hit.id),
            _ => self.index.metadata(hit.id),
        }
    }

    pub fn empty() -> Snapshot {
        Snapshot {
            index: Arc::new(IndexBuilder::new().freeze()),
            live: None,
            mode: "empty".into(),
            report: "no index loaded".into(),
        }
    }

    /// Build a snapshot by walking `options`.
    pub fn from_scan(options: &WalkOptions) -> (Snapshot, ScanReport) {
        let (index, report) = ferrow_walk::scan(options);
        let snapshot = Snapshot {
            index: Arc::new(index),
            live: None,
            mode: "walk".into(),
            report: report.summary(),
        };
        (snapshot, report)
    }

    /// Load a snapshot from a saved index file.
    pub fn from_file(path: &std::path::Path) -> std::io::Result<Snapshot> {
        let index = Index::load(path).map_err(std::io::Error::other)?;
        if !index.is_mapped() && !index.is_empty() {
            // An older file version, or a file that could not be mapped:
            // correct, but held in private memory until the next save.
            eventlog::warn(format!(
                "the saved index is read into memory ({} entries), not mapped from its file",
                index.len()
            ));
        }
        Ok(Snapshot {
            report: format!("loaded {} entries from {}", index.len(), path.display()),
            index: Arc::new(index),
            live: None,
            mode: "loaded index file".into(),
        })
    }

    /// Fast-path load for the service's own ACL-protected index file: maps in
    /// < 1 ms without faulting the whole file for CRC-32. `serve` runs full
    /// background verification (`Index::verify_mapped`) on the exact mapped
    /// file once the event log is attached, evicting and rebuilding on error.
    /// Falls back to [`from_file`] for older index versions or non-mappable files.
    pub fn from_trusted_file(path: &std::path::Path) -> std::io::Result<Snapshot> {
        let index = match Index::load_trusted(path) {
            Ok(index) => index,
            Err(_) => return Self::from_file(path),
        };
        Ok(Snapshot {
            report: format!("loaded {} entries from {}", index.len(), path.display()),
            index: Arc::new(index),
            live: None,
            mode: "loaded index file".into(),
        })
    }
}

struct VersionedSnapshot {
    id: u64,
    snapshot: Arc<Snapshot>,
}

/// The current snapshot, swap-able without blocking readers:
/// `get` acquires an immutable Arc through ArcSwap's nonblocking reader path.
#[derive(Clone)]
pub struct SnapshotStore {
    inner: Arc<arc_swap::ArcSwap<VersionedSnapshot>>,
    next_id: Arc<std::sync::atomic::AtomicU64>,
    generation: Arc<std::sync::atomic::AtomicU64>,
    changes: Arc<std::sync::Mutex<Option<std::sync::mpsc::SyncSender<()>>>>,
    /// Wakes `Watch` requests on publication; `true` once the server stops.
    watchers: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    cache: Arc<cache::QueryCache>,
}

impl SnapshotStore {
    pub fn new(snapshot: Snapshot) -> SnapshotStore {
        snapshot.index.warm_trigrams_background();
        SnapshotStore {
            inner: Arc::new(arc_swap::ArcSwap::from_pointee(VersionedSnapshot {
                id: 1,
                snapshot: Arc::new(snapshot),
            })),
            next_id: Arc::new(std::sync::atomic::AtomicU64::new(2)),
            generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            changes: Arc::new(std::sync::Mutex::new(None)),
            watchers: Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new())),
            cache: Arc::new(cache::QueryCache::new(1)),
        }
    }

    /// Publication counter: changes whenever a new snapshot is swapped in.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Block until the generation differs from `seen` (no polling). `None`
    /// once the server is stopping.
    pub fn wait_change(&self, seen: u64) -> Option<u64> {
        let (closing, wake) = &*self.watchers;
        let mut stopped = closing.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if *stopped {
                return None;
            }
            let now = self.generation();
            if now != seen {
                return Some(now);
            }
            stopped = wake.wait(stopped).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Release every waiting `Watch` (server shutdown).
    pub fn close_watchers(&self) {
        self.inner.load().snapshot.index.retire_trigrams();
        let (closing, wake) = &*self.watchers;
        *closing.lock().unwrap_or_else(|e| e.into_inner()) = true;
        wake.notify_all();
    }

    pub fn get(&self) -> Arc<Snapshot> {
        self.inner.load().snapshot.clone()
    }

    fn get_versioned(&self) -> (u64, Arc<Snapshot>) {
        let v = self.inner.load();
        (v.id, v.snapshot.clone())
    }

    /// Replace the current snapshot. Readers that already hold
    /// the old `Arc` keep querying it to completion.
    pub fn swap(&self, snapshot: Snapshot) {
        self.publish(snapshot, drop);
    }

    fn publish(&self, snapshot: Snapshot, retire: impl FnOnce(Arc<Snapshot>)) {
        let new_index = snapshot.index.clone();
        new_index.warm_trigrams_background();
        // swap returns the old Arc: reclamation happens after publication,
        // without holding a reader/writer or application publication lock.
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let old = self.inner.swap(Arc::new(VersionedSnapshot {
            id,
            snapshot: Arc::new(snapshot),
        }));
        self.cache.reset(id);
        // Cancel any in-flight warmup for a replaced base index; live-delta
        // updates share the same \Arc<Index>\ so their warmup keeps running.
        if !Arc::ptr_eq(&old.snapshot.index, &new_index) {
            old.snapshot.index.retire_trigrams();
        }
        // Increment after publishing the pointer, before notifying persistence.
        // A saver reads the generation before acquiring its snapshot, so it
        // may conservatively save again but cannot certify an older snapshot.
        self.generation.fetch_add(1, Ordering::AcqRel);
        {
            // Take the lock so a watcher between its check and its wait
            // cannot miss this wake.
            let (closing, wake) = &*self.watchers;
            drop(closing.lock().unwrap_or_else(|e| e.into_inner()));
            wake.notify_all();
        }
        if let Some(sender) = self
            .changes
            .lock()
            .expect("change subscriber poisoned")
            .as_ref()
        {
            let _ = sender.try_send(());
        }
        let old_snapshot = old.snapshot.clone();
        drop(old);
        retire(old_snapshot);
    }

    /// Scan and swap in the result.
    pub fn rescan(&self, options: &WalkOptions) -> ScanReport {
        let (snapshot, report) = Snapshot::from_scan(options);
        self.swap(snapshot);
        report
    }
}

/// Daemon configuration shared by the binary, `ferrow service
/// run`, and the platform service hosts.
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub endpoint: Endpoint,
    /// Index file to load at startup (and re-save after a scan).
    pub index_path: Option<PathBuf>,
    pub roots: Vec<PathBuf>,
    pub excludes: Vec<PathBuf>,
    pub follow_symlinks: bool,
}

impl DaemonConfig {
    /// How this configuration scans: MFT for whole NTFS volumes.
    pub fn walk_options(&self) -> WalkOptions {
        WalkOptions {
            columns: Default::default(),
            roots: self.roots.clone(),
            excludes: self.excludes.clone(),
            follow_symlinks: self.follow_symlinks,
            ntfs: ferrow_walk::NtfsMode::VolumeRoots,
        }
    }
}

/// The system service's index file: readable only by the
/// service and administrators. The directory and file policy is validated
/// before system loads and saves, including atomic index replacements.
pub fn default_service_index_path() -> std::io::Result<PathBuf> {
    #[cfg(windows)]
    {
        Ok(
            protection::windows::known_folder(
                &windows_sys::Win32::UI::Shell::FOLDERID_ProgramData,
            )?
            .join("Ferrow")
            .join("index.bin"),
        )
    }
    #[cfg(target_os = "macos")]
    {
        Ok(PathBuf::from("/private/var/lib/ferrow/index.bin"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Ok(PathBuf::from("/var/lib/ferrow/index.bin"))
    }
}

fn prepare_state(config: &DaemonConfig) -> std::io::Result<()> {
    if config.endpoint == Endpoint::default_service() {
        let expected = default_service_index_path()?;
        if config.index_path.as_ref() != Some(&expected) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "system service requires its fixed protected index path",
            ));
        }
        protection::state_directory(expected.parent().unwrap())?;
        if expected.try_exists()? {
            protection::state_file(&expected)?;
        }
    }
    Ok(())
}

/// Initial snapshot for a config: a saved index file wins, then
/// a walk of the configured roots (saved back to `index_path`
/// when set), else an empty index.
pub fn initial_snapshot(config: &DaemonConfig) -> std::io::Result<Snapshot> {
    prepare_state(config)?;
    if let Some(path) = &config.index_path
        && path.exists()
    {
        if config.endpoint == Endpoint::default_service() {
            return Snapshot::from_trusted_file(path);
        }
        return Snapshot::from_file(path);
    }
    if !config.roots.is_empty() {
        let options = config.walk_options();
        // The live maintainer scans in the background (seconds with the MFT
        // reader); answer from an empty index meanwhile rather than delay
        // the start.
        #[cfg(windows)]
        if live_windows::will_run(&options) {
            return Ok(Snapshot {
                // The columns the scan will fill, so sorting by them works
                // (empty) instead of failing while the first scan runs.
                index: Arc::new(IndexBuilder::with_columns(options.columns).freeze()),
                live: None,
                mode: "indexing".into(),
                report: "first scan running".into(),
            });
        }
        health::STATE.scan_started();
        let (snapshot, report) = Snapshot::from_scan(&options);
        for sample in &report.error_samples {
            // Samples name files: stderr only, never the event log.
            eprintln!("ferrowd: warning: {sample}");
        }
        if report.errors > 0 {
            eventlog::warn(format!("the first scan met {} errors", report.errors));
        }
        health::STATE.scan_finished(
            "startup",
            report.elapsed,
            options
                .roots
                .iter()
                .map(|r| health::VolumeState::walked(r.display().to_string(), ""))
                .collect(),
        );
        if let Some(path) = &config.index_path {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            snapshot.index.save(path).map_err(std::io::Error::other)?;
            prepare_state(config)?;
        }
        return Ok(snapshot);
    }
    Ok(Snapshot::empty())
}

/// Start live updates for `options` on `store` (Windows, with raw volume
/// access): a full scan, then change-journal updates. Does nothing when
/// the volumes cannot be read directly. `serve` calls this itself.
pub fn start_live(store: &SnapshotStore, options: WalkOptions) {
    #[cfg(windows)]
    live_windows::start(store.clone(), options, None, None);
    #[cfg(not(windows))]
    let _ = (store, options);
}

/// One search hit: an entry of the frozen index or of the live delta.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Hit {
    delta: bool,
    id: u32,
}

/// Compare two hits' parent folder chains component-by-component `(folded, raw)`,
/// expanding live delta shadow roots back through `snapshot.index` so delta entries
/// under subdirectories sort identically to frozen entries in the same folder.
fn compare_folder_hits(snapshot: &Snapshot, a: Hit, b: Hit) -> std::cmp::Ordering {
    let chain = |hit: Hit| -> Vec<(bool, u32)> {
        let mut out = Vec::new();
        if !hit.delta {
            let mut cur = snapshot.index.parent(hit.id);
            while cur != ferrow_index::ROOT_PARENT {
                out.push((false, cur));
                cur = snapshot.index.parent(cur);
            }
        } else if let Some(live) = &snapshot.live {
            let mut cur = live.delta.parent(hit.id);
            while cur != ferrow_index::ROOT_PARENT {
                let next = live.delta.parent(cur);
                if next == ferrow_index::ROOT_PARENT
                    && let Some(&base_dir) = live.shadow_base.get(&cur)
                {
                    let mut bcur = base_dir;
                    while bcur != ferrow_index::ROOT_PARENT {
                        out.push((false, bcur));
                        bcur = snapshot.index.parent(bcur);
                    }
                    break;
                }
                out.push((true, cur));
                cur = next;
            }
        }
        out.reverse();
        out
    };
    let ca = chain(a);
    let cb = chain(b);
    for (&(da, pa), &(db, pb)) in ca.iter().zip(cb.iter()) {
        let ia = snapshot.index_of(Hit { delta: da, id: pa });
        let ib = snapshot.index_of(Hit { delta: db, id: pb });
        let o = ia
            .folded_name(pa)
            .cmp(ib.folded_name(pb))
            .then_with(|| ia.name(pa).cmp(ib.name(pb)));
        if o != std::cmp::Ordering::Equal {
            return o;
        }
    }
    ca.len().cmp(&cb.len())
}

/// Search the snapshot, merging live changes into the frozen index's
/// order. Returns the hits and the frozen search's status fields.
fn snapshot_search(
    snapshot: &Snapshot,
    query: &Query,
    options: &SearchOptions,
) -> (Vec<Hit>, ferrow_query::SearchResult) {
    let Some(live) = &snapshot.live else {
        let mut result = ferrow_query::search(&snapshot.index, query, options);
        let hits = result
            .hits
            .iter()
            .map(|&id| Hit { delta: false, id })
            .collect();
        result.hits.clear();
        return (hits, result);
    };
    let mut result = ferrow_query::search(
        &snapshot.index,
        query,
        &SearchOptions {
            allowed: Some(live.allowed.clone()),
            ..options.clone()
        },
    );
    // The delta is searched in name order, then its hits are ordered the way
    // the frozen search ordered its own. When the result is in name order
    // itself, the delta's first `limit` hits in name order are all the merge
    // can use, so the search stops after them (a first-page query then does
    // not scan the whole delta) and its order is already the merge order
    // (folded name, name, id). Descending name order keeps the full search:
    // reversing the walk would reverse the order of equal names too.
    let key = if result.sort_status == ferrow_query::SortStatus::Ready {
        options.sort
    } else {
        ferrow_query::SortKey::Name
    };
    let descending = options.descending
        && (key != ferrow_query::SortKey::Name || options.sort == ferrow_query::SortKey::Name);
    let by_name_ascending = key == ferrow_query::SortKey::Name && !descending;
    let delta = ferrow_query::search(
        &live.delta,
        query,
        &SearchOptions {
            sort: ferrow_query::SortKey::Name,
            descending: false,
            limit: if by_name_ascending {
                options.limit
            } else {
                None
            },
            allowed: Some(live.delta_allowed.clone()),
            cancel: options.cancel.clone(),
            ..SearchOptions::default()
        },
    );
    result.cancelled |= delta.cancelled;
    let compare = |a: Hit, b: Hit| -> std::cmp::Ordering {
        let (ia, ib) = (snapshot.index_of(a), snapshot.index_of(b));
        let by_name = || {
            ia.folded_name(a.id)
                .cmp(ib.folded_name(b.id))
                .then_with(|| ia.name(a.id).cmp(ib.name(b.id)))
                .then(a.delta.cmp(&b.delta))
        };
        if key == ferrow_query::SortKey::Name {
            let o = by_name();
            return if descending { o.reverse() } else { o };
        }
        if key == ferrow_query::SortKey::Folder {
            let folder_ord = compare_folder_hits(snapshot, a, b);
            return (if descending {
                folder_ord.reverse()
            } else {
                folder_ord
            })
            .then_with(by_name);
        }
        let value = |h: Hit, i: &Index| i.metadata_value(key, h.id);
        match (value(a, ia), value(b, ib)) {
            (Some(x), Some(y)) => {
                let o = x.cmp(&y);
                (if descending { o.reverse() } else { o }).then_with(by_name)
            }
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => by_name(),
        }
    };
    let mut extra: Vec<Hit> = delta
        .hits
        .iter()
        .map(|&id| Hit { delta: true, id })
        .collect();
    if !by_name_ascending {
        extra.sort_by(|&a, &b| compare(a, b));
    }
    let base: Vec<Hit> = result
        .hits
        .iter()
        .map(|&id| Hit { delta: false, id })
        .collect();
    let mut merged = Vec::with_capacity(base.len() + extra.len());
    let (mut i, mut j) = (0, 0);
    while i < base.len() || j < extra.len() {
        let take_base = j == extra.len()
            || (i < base.len() && compare(base[i], extra[j]) != std::cmp::Ordering::Greater);
        if take_base {
            merged.push(base[i]);
            i += 1;
        } else {
            merged.push(extra[j]);
            j += 1;
        }
    }
    if let Some(limit) = options.limit {
        merged.truncate(limit);
    }
    result.hits.clear();
    (merged, result)
}

fn snapshot_count(snapshot: &Snapshot, query: &Query, cancel: &CancelToken) -> (usize, bool) {
    match &snapshot.live {
        None => ferrow_query::count(&snapshot.index, query, cancel),
        Some(live) => {
            let (a, x) =
                ferrow_query::count_allowed(&snapshot.index, query, cancel, Some(&live.allowed));
            let (b, y) =
                ferrow_query::count_allowed(&live.delta, query, cancel, Some(&live.delta_allowed));
            (a + b, x || y)
        }
    }
}

/// Rows per `Page` request.
const MAX_PAGE_ROWS: usize = 2_000;

fn sort_key(sort: ferrow_ipc::Sort) -> ferrow_query::SortKey {
    match sort {
        ferrow_ipc::Sort::Name => ferrow_query::SortKey::Name,
        ferrow_ipc::Sort::Folder => ferrow_query::SortKey::Folder,
        ferrow_ipc::Sort::Size => ferrow_query::SortKey::Size,
        ferrow_ipc::Sort::Modified => ferrow_query::SortKey::Modified,
        ferrow_ipc::Sort::Created => ferrow_query::SortKey::Created,
        ferrow_ipc::Sort::Accessed => ferrow_query::SortKey::Accessed,
    }
}

/// Page budgets for streamed `Results` (well under the frame cap).
const MAX_QUERY_RESULTS: usize = 10_000;
const PAGE_MAX_PATHS: usize = 512;
const PAGE_MAX_BYTES: usize = 256 * 1024;

fn bad_request(msg: String) -> Response {
    Response::Error {
        code: ErrorCode::BadRequest,
        msg,
    }
}

/// Answer one request from the current snapshot.
pub fn handle(store: &SnapshotStore, request: Request) -> Vec<Response> {
    handle_cancel(store, request, CancelToken::new())
}

/// Extra rows fetched beyond a `Page` request for non-regex queries so
/// adjacent scroll pages and follow-up `Count` calls hit the cache in O(1).
const PAGE_PREFETCH_EXTRA: usize = 1_500;

fn query_has_regex(query: &Query) -> bool {
    query.terms.iter().any(|t| {
        matches!(
            t.pattern,
            ferrow_query::Pattern::Regex(_) | ferrow_query::Pattern::WordLiteral(_)
        )
    })
}

fn to_tagged(hits: Vec<Hit>) -> Vec<ferrow_query::TaggedHit> {
    hits.into_iter()
        .map(|h| ferrow_query::TaggedHit {
            secondary: h.delta,
            id: h.id,
        })
        .collect()
}

fn cached_snapshot_search(
    store: &SnapshotStore,
    snapshot_id: u64,
    snapshot: &Snapshot,
    text: &str,
    query: &Query,
    options: &SearchOptions,
    allow_prefetch: bool,
) -> (
    Arc<Vec<ferrow_query::TaggedHit>>,
    ferrow_query::SearchResult,
) {
    if let Some(entry) = store.cache.lookup_exact(
        snapshot_id,
        text,
        query,
        options.sort,
        options.descending,
        options.limit,
    ) {
        return (
            entry.hits,
            ferrow_query::SearchResult {
                sort_status: ferrow_query::SortStatus::Ready,
                sort_unavailable: None,
                hits: Vec::new(),
                cancelled: false,
                visited: 0,
            },
        );
    }

    if let Some(parent) =
        store
            .cache
            .lookup_refinement(snapshot_id, query, options.sort, options.descending)
    {
        let secondary = snapshot.live.as_ref().map(|l| &*l.delta);
        let (narrowed, cancelled) = ferrow_query::filter_tagged_hits(
            &snapshot.index,
            secondary,
            query,
            &parent.hits,
            None,
            &options.cancel,
        );
        let hits = Arc::new(narrowed);
        if !cancelled {
            store.cache.insert(
                snapshot_id,
                cache::CacheEntry {
                    text: text.to_owned(),
                    query: query.clone(),
                    sort: options.sort,
                    descending: options.descending,
                    complete: true,
                    hits: hits.clone(),
                },
            );
        }
        return (
            hits,
            ferrow_query::SearchResult {
                sort_status: ferrow_query::SortStatus::Ready,
                sort_unavailable: None,
                hits: Vec::new(),
                cancelled,
                visited: parent.hits.len(),
            },
        );
    }

    let mut search_options = options.clone();
    if allow_prefetch
        && !query_has_regex(query)
        && let Some(req) = options.limit
        && req > 0
        && req < cache::MAX_HITS_PER_ENTRY
    {
        search_options.limit = Some(
            req.saturating_add(PAGE_PREFETCH_EXTRA)
                .min(cache::MAX_HITS_PER_ENTRY),
        );
    }
    let (hits, result) = snapshot_search(snapshot, query, &search_options);
    let tagged = Arc::new(to_tagged(hits));
    if !result.cancelled
        && result.sort_unavailable.is_none()
        && result.sort_status == ferrow_query::SortStatus::Ready
    {
        let complete = search_options
            .limit
            .is_none_or(|fetch_limit| tagged.len() < fetch_limit);
        if complete || !tagged.is_empty() {
            store.cache.insert(
                snapshot_id,
                cache::CacheEntry {
                    text: text.to_owned(),
                    query: query.clone(),
                    sort: options.sort,
                    descending: options.descending,
                    complete,
                    hits: tagged.clone(),
                },
            );
        }
    }
    (tagged, result)
}

fn cached_snapshot_count(
    store: &SnapshotStore,
    snapshot_id: u64,
    snapshot: &Snapshot,
    text: &str,
    query: &Query,
    cancel: &CancelToken,
) -> (usize, bool) {
    if let Some(n) = store.cache.lookup_complete_count(snapshot_id, text, query) {
        return (n, false);
    }
    if let Some(parent) = store.cache.lookup_refinement_any_sort(snapshot_id, query) {
        let secondary = snapshot.live.as_ref().map(|l| &*l.delta);
        let (narrowed, cancelled) = ferrow_query::filter_tagged_hits(
            &snapshot.index,
            secondary,
            query,
            &parent.hits,
            None,
            cancel,
        );
        return (narrowed.len(), cancelled);
    }
    snapshot_count(snapshot, query, cancel)
}

fn handle_cancel(store: &SnapshotStore, request: Request, cancel: CancelToken) -> Vec<Response> {
    let (snapshot_id, snapshot) = store.get_versioned();
    match request {
        Request::Query {
            text,
            limit,
            sort,
            flags,
        } => {
            if flags
                & !(ferrow_ipc::protocol::QUERY_DESCENDING | ferrow_ipc::protocol::QUERY_METADATA)
                != 0
            {
                return vec![bad_request("unsupported query flags".into())];
            }
            let metadata = flags & ferrow_ipc::protocol::QUERY_METADATA != 0;
            if sort != ferrow_ipc::Sort::Name && !metadata {
                return vec![bad_request(
                    "non-name sorts require metadata rows with readiness status".into(),
                )];
            }
            let query = match Query::parse(&text) {
                Ok(q) => q,
                Err(e) => return vec![bad_request(e.to_string())],
            };
            let req_limit = if limit == 0 {
                MAX_QUERY_RESULTS + 1
            } else {
                (limit as usize).min(MAX_QUERY_RESULTS + 1)
            };
            let options = SearchOptions {
                sort: sort_key(sort),
                descending: flags & ferrow_ipc::protocol::QUERY_DESCENDING != 0,
                limit: Some(req_limit),
                cancel,
                ..SearchOptions::default()
            };
            let (all_hits, result) = cached_snapshot_search(
                store,
                snapshot_id,
                &snapshot,
                &text,
                &query,
                &options,
                false,
            );
            let hits = &all_hits[..all_hits.len().min(req_limit)];
            if let Some(key) = result.sort_unavailable {
                return vec![bad_request(format!(
                    "{key:?} column unavailable; enable the column and rebuild"
                ))];
            }
            if result.sort_status == ferrow_query::SortStatus::Failed {
                return vec![bad_request("sort preparation failed".into())];
            }
            if result.cancelled {
                return vec![Response::Error {
                    code: ErrorCode::Cancelled,
                    msg: "query cancelled".into(),
                }];
            }
            if hits.len() > MAX_QUERY_RESULTS {
                return vec![Response::Error {
                    code: ErrorCode::TooLarge,
                    msg: "service result budget exceeded; use --limit".into(),
                }];
            }
            let mut total_bytes = 0usize;
            let mut pages: Vec<Response> = Vec::new();
            let mut page: Vec<Vec<u8>> = Vec::new();
            let mut page_bytes = 0usize;
            let mut buf: Vec<u8> = Vec::new();
            let mut page_start = 0;
            let response = |paths: Vec<Vec<u8>>, ids: &[ferrow_query::TaggedHit], more| {
                if metadata {
                    let rows = paths
                        .into_iter()
                        .zip(ids)
                        .map(|(path, &th)| {
                            let hit = Hit {
                                delta: th.secondary,
                                id: th.id,
                            };
                            let m = snapshot.metadata_of(hit);
                            ferrow_ipc::FileRow {
                                path,
                                size: m.size,
                                modified: m.modified,
                                created: m.created,
                                accessed: m.accessed,
                                attributes: m.attributes,
                                is_dir: snapshot.index_of(hit).flags(hit.id)
                                    & ferrow_index::flags::DIR
                                    != 0,
                            }
                        })
                        .collect();
                    Response::Rows {
                        rows,
                        columns: snapshot.index.columns_present().bits(),
                        sort_pending: result.sort_status == ferrow_query::SortStatus::Pending,
                        more,
                    }
                } else {
                    Response::Results { paths, more }
                }
            };
            for (position, &th) in hits.iter().enumerate() {
                let hit = Hit {
                    delta: th.secondary,
                    id: th.id,
                };
                snapshot.index_of(hit).path_bytes(hit.id, &mut buf);
                total_bytes = total_bytes.saturating_add(buf.len() + if metadata { 41 } else { 4 });
                if total_bytes > ferrow_ipc::MAX_FRAME_BYTES
                    || buf.len() > ferrow_ipc::protocol::MAX_PATH_BYTES
                {
                    return vec![Response::Error {
                        code: ErrorCode::TooLarge,
                        msg: "service path byte budget exceeded; use --limit".into(),
                    }];
                }
                if !page.is_empty()
                    && (page.len() >= PAGE_MAX_PATHS || page_bytes + buf.len() > PAGE_MAX_BYTES)
                {
                    pages.push(response(
                        std::mem::take(&mut page),
                        &hits[page_start..position],
                        true,
                    ));
                    page_start = position;
                    page_bytes = 0;
                }
                page_bytes += buf.len() + if metadata { 41 } else { 4 };
                page.push(buf.clone());
            }
            pages.push(response(page, &hits[page_start..], false));
            pages
        }
        Request::Page {
            text,
            offset,
            limit,
            sort,
            flags,
        } => {
            if flags & !ferrow_ipc::protocol::QUERY_DESCENDING != 0 {
                return vec![bad_request("unsupported page flags".into())];
            }
            if limit as usize > MAX_PAGE_ROWS {
                return vec![bad_request(format!(
                    "at most {MAX_PAGE_ROWS} rows per page"
                ))];
            }
            let query = match Query::parse(&text) {
                Ok(q) => q,
                Err(e) => return vec![bad_request(e.to_string())],
            };
            let options = SearchOptions {
                sort: sort_key(sort),
                descending: flags & ferrow_ipc::protocol::QUERY_DESCENDING != 0,
                limit: Some((offset as usize).saturating_add(limit as usize)),
                cancel,
                ..SearchOptions::default()
            };
            let (hits, result) = cached_snapshot_search(
                store,
                snapshot_id,
                &snapshot,
                &text,
                &query,
                &options,
                true,
            );
            if let Some(key) = result.sort_unavailable {
                return vec![bad_request(format!(
                    "{key:?} column unavailable; enable the column and rebuild"
                ))];
            }
            if result.cancelled {
                return vec![Response::Error {
                    code: ErrorCode::Cancelled,
                    msg: "query cancelled".into(),
                }];
            }
            let mut rows = Vec::new();
            let mut bytes = 32usize;
            let mut buf = Vec::new();
            for &th in hits.iter().skip(offset as usize).take(limit as usize) {
                let hit = Hit {
                    delta: th.secondary,
                    id: th.id,
                };
                snapshot.index_of(hit).path_bytes(hit.id, &mut buf);
                bytes += buf.len() + 41;
                if bytes > ferrow_ipc::MAX_FRAME_BYTES
                    || buf.len() > ferrow_ipc::protocol::MAX_PATH_BYTES
                {
                    break;
                }
                let m = snapshot.metadata_of(hit);
                rows.push(ferrow_ipc::FileRow {
                    path: buf.clone(),
                    size: m.size,
                    modified: m.modified,
                    created: m.created,
                    accessed: m.accessed,
                    attributes: m.attributes,
                    is_dir: snapshot.index_of(hit).flags(hit.id) & ferrow_index::flags::DIR != 0,
                });
            }
            vec![Response::Rows {
                rows,
                columns: snapshot.index.columns_present().bits(),
                sort_pending: result.sort_status == ferrow_query::SortStatus::Pending,
                more: false,
            }]
        }
        Request::Watch { generation } => {
            let now = store.generation();
            if generation == u64::MAX || generation != now {
                return vec![Response::Changed { generation: now }];
            }
            match store.wait_change(generation) {
                Some(generation) => vec![Response::Changed { generation }],
                None => vec![Response::Error {
                    code: ErrorCode::Cancelled,
                    msg: "service stopping".into(),
                }],
            }
        }
        Request::Count { text } => {
            let query = match Query::parse(&text) {
                Ok(q) => q,
                Err(e) => return vec![bad_request(e.to_string())],
            };
            let (n, cancelled) =
                cached_snapshot_count(store, snapshot_id, &snapshot, &text, &query, &cancel);
            if cancelled {
                return vec![Response::Error {
                    code: ErrorCode::Cancelled,
                    msg: "count cancelled".into(),
                }];
            }
            vec![Response::Count { n: n as u64 }]
        }
        Request::Status => vec![Response::Status {
            entries: snapshot.entries() as u64,
            mode: snapshot.mode.clone(),
            report: snapshot.report.clone(),
        }],
        // The envelope-aware dispatcher owns in-flight cancellation; it is
        // one-way and never receives a separate reply under Cancel's own id.
        Request::Cancel { .. } => vec![],
        Request::Hello { .. } => vec![bad_request("unexpected Hello".into())],
        Request::AccessInfo | Request::Health | Request::Rescan => vec![bad_request(
            "answered with the caller's identity, before the snapshot is touched".into(),
        )],
    }
}

/// Interim M2b boundary, removed when M2c provides per-user visibility.
/// The caller must come from the stream after a complete OS-authenticated read.
pub fn handle_authorized(
    store: &SnapshotStore,
    request: Request,
    caller: &CallerIdentity,
    owner: &CallerIdentity,
    system: bool,
) -> Vec<Response> {
    handle_authorized_cancel(
        store,
        request,
        caller,
        owner,
        system,
        None,
        CancelToken::new(),
    )
}

/// Run `f` on the access policy in force: the live store of the system
/// service, or the administrators-only default when there is none.
fn with_policy<T>(access: Option<&access::PolicyStore>, f: impl FnOnce(&access::Policy) -> T) -> T {
    match access {
        Some(store) => f(&store.current()),
        None => f(&access::Policy::default()),
    }
}

fn handle_authorized_cancel(
    store: &SnapshotStore,
    request: Request,
    caller: &CallerIdentity,
    owner: &CallerIdentity,
    system: bool,
    access: Option<&access::PolicyStore>,
    cancel: CancelToken,
) -> Vec<Response> {
    if matches!(request, Request::AccessInfo) {
        // Answered to every authenticated caller of the system endpoint,
        // refused ones included; it carries no index data.
        return if system {
            vec![Response::Access(with_policy(access, |p| p.info(caller)))]
        } else {
            vec![bad_request(
                "the access policy applies to the system service only".into(),
            )]
        };
    }
    let allowed = if system {
        with_policy(access, |p| p.allows(caller))
    } else {
        #[cfg(windows)]
        {
            caller.access_token().is_some()
                && caller.user_sid.is_some()
                && caller.user_sid == owner.user_sid
        }
        #[cfg(unix)]
        {
            caller.uid.is_some() && caller.uid == owner.uid
        }
    };
    if matches!(request, Request::Health | Request::Rescan) {
        return with_policy(access, |policy| {
            let scope = health::Scope {
                system,
                allowed,
                state: &health::STATE,
                store,
                policy,
            };
            health::answer(&request, caller, &scope, rescan_now)
        });
    }
    if !allowed {
        return vec![Response::Error { code: ErrorCode::Unauthorized,
            msg: "per-user visibility not yet available; the system service answers SYSTEM, accounts in the Administrators group (not sandboxed), root and accounts an administrator allowed with `ferrow service access`; development access requires its owner".into() }];
    }
    handle_cancel(store, request, cancel)
}

/// Ask the live maintainer for a rescan of every volume now: `(started, message)`.
fn rescan_now() -> (bool, String) {
    #[cfg(windows)]
    {
        live_windows::request_rescan()
    }
    #[cfg(not(windows))]
    {
        (
            false,
            "this platform's service scans when it starts; restart it to rescan".into(),
        )
    }
}

/// Cooperative shutdown with persistent listener cancellation. Registration
/// observes earlier requests, and callbacks signal without connecting or waiting.
#[derive(Clone, Default)]
pub struct Shutdown {
    flag: Arc<AtomicBool>,
    listener: Arc<std::sync::Mutex<Option<std::sync::Weak<Listener>>>>,
}

impl Shutdown {
    pub fn new() -> Shutdown {
        Shutdown::default()
    }

    pub fn is_requested(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    pub fn request(&self, _endpoint: &Endpoint) {
        self.flag.store(true, Ordering::SeqCst);
        if let Some(listener) = self
            .listener
            .lock()
            .expect("shutdown poisoned")
            .as_ref()
            .and_then(|l| l.upgrade())
        {
            let _ = listener.cancel();
        }
    }

    fn register(&self, listener: &Arc<Listener>) -> std::io::Result<()> {
        let mut slot = self
            .listener
            .lock()
            .map_err(|_| std::io::Error::other("shutdown poisoned"))?;
        *slot = Some(Arc::downgrade(listener));
        if self.is_requested() {
            listener.cancel()?;
        }
        Ok(())
    }
}

/// Run the daemon until shutdown is requested: bind, accept,
/// one thread per connection. Blocking.
pub fn serve(
    config: &DaemonConfig,
    store: SnapshotStore,
    shutdown: Shutdown,
) -> std::io::Result<()> {
    prepare_state(config)?;
    let listener = Arc::new(Listener::bind(&config.endpoint)?);
    shutdown.register(&listener)?;
    let owner = CallerIdentity::current()?;
    let system = config.endpoint == Endpoint::default_service();
    health::STATE.mark_started();
    if system && let Some(index) = &config.index_path {
        eventlog::attach_beside(index);
    }
    // Verify a trusted-mounted system index in the background against the exact
    // mapped file (after `service.log` is attached). If corruption is ever
    // detected, immediately evict the corrupt snapshot and rebuild cleanly.
    let verify_worker = if system && store.get().index.is_mapped() {
        let mapped_index = store.get().index.clone();
        let verify_store = store.clone();
        let verify_shutdown = shutdown.clone();
        let walk_options = (!config.roots.is_empty()).then(|| config.walk_options());
        let save_path = config.index_path.clone();
        match std::thread::Builder::new()
            .name("ferrow-index-verify".into())
            .spawn(move || {
                if let Err(e) = mapped_index.verify_mapped() {
                    eventlog::warn(format!(
                        "saved index failed background verification ({e}); rebuilding"
                    ));
                    if Arc::ptr_eq(&verify_store.get().index, &mapped_index) {
                        verify_store.swap(Snapshot::empty());
                        if let Some(opts) = walk_options
                            && !verify_shutdown.is_requested()
                        {
                            verify_store.rescan(&opts);
                            if let Some(path) = save_path {
                                let _ = verify_store.get().index.save(&path);
                            }
                        }
                    }
                }
            }) {
            Ok(handle) => Some(handle),
            Err(e) => {
                eventlog::warn(format!(
                    "could not spawn background index verifier ({e}); verifying inline"
                ));
                if let Err(ve) = store.get().index.verify_mapped() {
                    eventlog::warn(format!(
                        "saved index failed verification ({ve}); starting empty"
                    ));
                    store.swap(Snapshot::empty());
                }
                None
            }
        }
    } else {
        None
    };
    // The development endpoint ignores the policy: it serves its owner only.
    let access = if system {
        // Read what the account rules need (the Unix UID_MIN) now, not on a request.
        CallerIdentity::prime_account_rules();
        let store = Arc::new(access::PolicyStore::open(access::default_path()?));
        eventlog::info(format!("access policy: {}", store.current().mode.as_str()));
        Some(store)
    } else {
        None
    };
    let persistence = persistence::Persistence::start(config, &store, &shutdown)?;
    #[cfg(windows)]
    if !config.roots.is_empty() {
        live_windows::start(
            store.clone(),
            config.walk_options(),
            persistence::IndexFile::new(config),
            config.index_path.as_deref().map(saved::path_beside),
        );
    }
    eventlog::info(format!("listening on {}", config.endpoint));
    let budget = admission::Admission::new(32);
    let mut workers: Vec<(ferrow_ipc::Stream, std::thread::JoinHandle<()>)> =
        Vec::with_capacity(32);
    let result = (|| {
        while !shutdown.is_requested() {
            let (stream, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(_) if shutdown.is_requested() => break,
                Err(e) => return Err(e),
            };
            if shutdown.is_requested() {
                break;
            }
            for index in (0..workers.len()).rev() {
                if workers[index].1.is_finished() {
                    let _ = workers.swap_remove(index).1.join();
                }
            }
            if workers.len() >= 32 {
                drop(stream);
                continue;
            }
            let Some(permit) = budget.acquire() else {
                drop(stream);
                continue;
            };
            let control = stream.try_clone()?;
            let store = store.clone();
            let owner = owner.clone();
            let access = access.clone();
            let stopping = shutdown.clone();
            let thread = std::thread::Builder::new()
                .name("ipc-connection".into())
                .spawn(move || {
                    let _permit = permit;
                    let result = serve_cancellable(stream, move |context, request| {
                        handle_authorized_cancel(
                            &store,
                            request,
                            &context.caller,
                            &owner,
                            system,
                            access.as_deref(),
                            CancelToken::from_flag(context.cancellation_flag()),
                        )
                    });
                    if result.is_err() && !stopping.is_requested() {
                        // Counted, not logged: any local account can end a
                        // connection badly, and must not churn the log.
                        health::STATE.connection_error();
                    }
                })?;
            workers.push((control, thread));
        }
        Ok(())
    })();
    store.close_watchers();
    for (control, _) in &workers {
        let _ = control.shutdown();
    }
    for (_, thread) in workers {
        thread
            .join()
            .map_err(|_| std::io::Error::other("connection worker panicked"))?;
    }
    if let Some(worker) = persistence {
        worker.finish()?;
    }
    if let Some(worker) = verify_worker {
        let _ = worker.join();
    }
    result
}

/// Foreground hosts register Unix signals before scanning or starting workers.
pub fn serve_foreground(config: &DaemonConfig) -> std::io::Result<()> {
    let shutdown = Shutdown::new();
    #[cfg(unix)]
    let (signal_handle, signal_worker) = {
        use signal_hook::{
            consts::{SIGINT, SIGTERM},
            iterator::Signals,
        };
        let mut signals = Signals::new([SIGTERM, SIGINT])?;
        let handle = signals.handle();
        let stop = shutdown.clone();
        let endpoint = config.endpoint.clone();
        let thread = std::thread::Builder::new()
            .name("stop-signals".into())
            .spawn(move || {
                if signals.forever().next().is_some() {
                    stop.request(&endpoint);
                }
            })?;
        (handle, thread)
    };
    let result = (|| {
        let store = SnapshotStore::new(initial_snapshot(config)?);
        eventlog::info(store.get().report.clone());
        serve(config, store, shutdown)
    })();
    #[cfg(unix)]
    {
        signal_handle.close();
        signal_worker
            .join()
            .map_err(|_| std::io::Error::other("signal worker panicked"))?;
    }
    result
}

#[cfg(test)]
mod shutdown_tests {
    use super::*;

    #[test]
    fn readers_continue_while_old_snapshot_reclamation_is_paused() {
        let store = SnapshotStore::new(Snapshot::empty());
        let writer = store.clone();
        let (paused_tx, paused_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            writer.publish(Snapshot::empty(), |old| {
                paused_tx.send(()).unwrap();
                resume_rx
                    .recv_timeout(std::time::Duration::from_secs(1))
                    .unwrap();
                drop(old);
            })
        });
        paused_rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap();
        let (read_tx, read_rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            read_tx.send(store.get()).unwrap();
        });
        let result = read_rx.recv_timeout(std::time::Duration::from_millis(150));
        resume_tx.send(()).unwrap();
        thread.join().unwrap();
        reader.join().unwrap();
        assert!(result.is_ok(), "reader waited for reclamation");
    }

    #[test]
    fn stop_before_listener_registration_cannot_be_lost() {
        let endpoint = Endpoint::named(&format!("fr-stop-{}", std::process::id()));
        let shutdown = Shutdown::new();
        shutdown.request(&endpoint);
        let listener = Arc::new(Listener::bind(&endpoint).unwrap());
        shutdown.register(&listener).unwrap();
        let accept = listener.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            tx.send(accept.accept().is_err()).unwrap();
        });
        let stopped = rx.recv_timeout(std::time::Duration::from_millis(200));
        listener.cancel().unwrap(); // bound cleanup even with the handshake broken
        thread.join().unwrap();
        assert!(stopped.unwrap());
    }
}

/// The delta search is given the page limit when the result is in ascending
/// name order. The merged hits must be exactly what the unlimited search of
/// the delta plus a full re-sort gave (the reference below is that code).
#[cfg(test)]
mod delta_search_tests {
    use super::*;
    use ferrow_fixture::Rng;
    use ferrow_index::{ColumnSet, EntryMetadata, flags};
    use ferrow_query::SortKey;
    use live::LiveView;

    const WORDS: [&str; 7] = ["alpha", "Alpha", "ALPHA", "beta", "report", "Report", "a"];

    fn random_name(rng: &mut Rng) -> String {
        let word = WORDS[rng.below(WORDS.len())];
        match rng.below(3) {
            0 => word.to_string(),
            1 => format!("{word}-{}", rng.below(4)),
            _ => format!("{word}.txt"),
        }
    }

    fn meta(rng: &mut Rng) -> EntryMetadata {
        EntryMetadata {
            size: Some(rng.below(6) as u64),
            modified: Some(rng.below(6) as i64),
            ..EntryMetadata::default()
        }
    }

    /// A frozen index of `n` entries and a delta of `m` entries (below a
    /// shadow root), many with equal or case-different names.
    fn snapshot(rng: &mut Rng, n: usize, m: usize) -> Snapshot {
        let base = IndexBuilder::with_columns(ColumnSet::DEFAULT);
        let root = base.add_root(b"C:", flags::DIR);
        for _ in 0..n {
            let name = random_name(rng);
            base.add_with_metadata(root, name.as_bytes(), 0, meta(rng));
        }
        let base = base.freeze();
        let mut allowed = vec![u64::MAX; base.len().div_ceil(64)];
        for id in 0..base.len() {
            if rng.chance(1, 8) {
                allowed[id / 64] &= !(1 << (id % 64));
            }
        }
        let delta = IndexBuilder::with_columns(ColumnSet::DEFAULT);
        let shadow = delta.add_root(b"C:", flags::DIR);
        for _ in 0..m {
            let name = random_name(rng);
            delta.add_with_metadata(shadow, name.as_bytes(), 0, meta(rng));
        }
        let delta = delta.freeze();
        let mut delta_allowed = vec![u64::MAX; delta.len().div_ceil(64)];
        for id in 0..delta.len() as u32 {
            if delta.parent(id) == ferrow_index::ROOT_PARENT {
                delta_allowed[id as usize / 64] &= !(1 << (id % 64));
            }
        }
        Snapshot {
            index: Arc::new(base),
            live: Some(Arc::new(LiveView {
                entries: 0,
                allowed: Arc::new(allowed),
                delta: Arc::new(delta),
                delta_allowed: Arc::new(delta_allowed),
                overrides: Arc::new(Default::default()),
                shadow_base: Arc::new([(shadow, root)].into_iter().collect()),
            })),
            mode: "live".into(),
            report: String::new(),
        }
    }

    /// The search before the limit was passed down: the whole delta in name
    /// order, then sorted again with the merge's comparison.
    fn reference(snapshot: &Snapshot, query: &Query, options: &SearchOptions) -> Vec<Hit> {
        let live = snapshot.live.as_ref().unwrap();
        let result = ferrow_query::search(
            &snapshot.index,
            query,
            &SearchOptions {
                allowed: Some(live.allowed.clone()),
                ..options.clone()
            },
        );
        let delta = ferrow_query::search(
            &live.delta,
            query,
            &SearchOptions {
                sort: SortKey::Name,
                descending: false,
                limit: None,
                allowed: Some(live.delta_allowed.clone()),
                cancel: options.cancel.clone(),
                ..SearchOptions::default()
            },
        );
        let key = if result.sort_status == ferrow_query::SortStatus::Ready {
            options.sort
        } else {
            SortKey::Name
        };
        let descending =
            options.descending && (key != SortKey::Name || options.sort == SortKey::Name);
        let compare = |a: Hit, b: Hit| -> std::cmp::Ordering {
            let (ia, ib) = (snapshot.index_of(a), snapshot.index_of(b));
            let by_name = || {
                ia.folded_name(a.id)
                    .cmp(ib.folded_name(b.id))
                    .then_with(|| ia.name(a.id).cmp(ib.name(b.id)))
                    .then(a.delta.cmp(&b.delta))
            };
            if key == SortKey::Name {
                let o = by_name();
                return if descending { o.reverse() } else { o };
            }
            if key == SortKey::Folder {
                let folder_ord = compare_folder_hits(snapshot, a, b);
                return (if descending {
                    folder_ord.reverse()
                } else {
                    folder_ord
                })
                .then_with(by_name);
            }
            let value = |h: Hit, i: &Index| i.metadata_value(key, h.id);
            match (value(a, ia), value(b, ib)) {
                (Some(x), Some(y)) => {
                    let o = x.cmp(&y);
                    (if descending { o.reverse() } else { o }).then_with(by_name)
                }
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => by_name(),
            }
        };
        let mut extra: Vec<Hit> = delta
            .hits
            .iter()
            .map(|&id| Hit { delta: true, id })
            .collect();
        extra.sort_by(|&a, &b| compare(a, b));
        let base: Vec<Hit> = result
            .hits
            .iter()
            .map(|&id| Hit { delta: false, id })
            .collect();
        let mut merged = Vec::new();
        let (mut i, mut j) = (0, 0);
        while i < base.len() || j < extra.len() {
            let take_base = j == extra.len()
                || (i < base.len() && compare(base[i], extra[j]) != std::cmp::Ordering::Greater);
            if take_base {
                merged.push(base[i]);
                i += 1;
            } else {
                merged.push(extra[j]);
                j += 1;
            }
        }
        if let Some(limit) = options.limit {
            merged.truncate(limit);
        }
        merged
    }

    #[test]
    fn the_limited_delta_search_gives_the_same_page_as_the_unlimited_one() {
        let mut compared = 0usize;
        let mut mixed = 0usize;
        for seed in 0..25u64 {
            let mut rng = Rng::new(seed + 1);
            let (n, m) = (40 + rng.below(300), 1 + rng.below(200));
            let snap = snapshot(&mut rng, n, m);
            // Metadata orders are built in the background on first use; a
            // search before they are ready falls back to name order, which
            // would compare a different path with itself.
            for key in [SortKey::Folder, SortKey::Size, SortKey::Modified] {
                let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
                while snap.index.request_sort(key) != ferrow_index::SortStatus::Ready {
                    assert!(std::time::Instant::now() < until, "sort order never ready");
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
            for text in ["", "alpha", "report", "a", "-1", ".txt", "zzz"] {
                let query = Query::parse(text).unwrap();
                for (sort, descending) in [
                    (SortKey::Name, false),
                    (SortKey::Name, true),
                    (SortKey::Folder, false),
                    (SortKey::Folder, true),
                    (SortKey::Size, false),
                    (SortKey::Size, true),
                    (SortKey::Modified, false),
                ] {
                    for limit in [None, Some(0), Some(1), Some(7), Some(50), Some(1000)] {
                        let options = SearchOptions {
                            sort,
                            descending,
                            limit,
                            ..SearchOptions::default()
                        };
                        let (got, _) = snapshot_search(&snap, &query, &options);
                        let want = reference(&snap, &query, &options);
                        assert!(
                            got == want,
                            "seed {seed} query {text:?} sort {sort:?} desc {descending} limit {limit:?}: {} hits against {}",
                            got.len(),
                            want.len()
                        );
                        compared += 1;
                        if got.iter().any(|h| h.delta) && got.iter().any(|h| !h.delta) {
                            mixed += 1;
                        }
                    }
                }
            }
        }
        // The comparison must have exercised pages that mix both sources.
        assert!(
            compared > 4000 && mixed > compared / 4,
            "{mixed}/{compared}"
        );
    }

    #[test]
    fn query_cache_serves_pages_refinements_counts_and_clears_on_swap() {
        let mut rng = Rng::new(42);
        let snap = snapshot(&mut rng, 200, 50);
        let store = SnapshotStore::new(snap);

        // First page populates the cache (complete because 250 < prefetch).
        let page0 = handle(
            &store,
            Request::Page {
                text: "a".into(),
                offset: 0,
                limit: 10,
                sort: ferrow_ipc::Sort::Name,
                flags: 0,
            },
        );
        let rows0 = match &page0[0] {
            Response::Rows { rows, .. } => rows.clone(),
            other => panic!("expected Rows, got {other:?}"),
        };
        assert_eq!(rows0.len(), 10);
        assert_eq!(store.cache.stats().0, 1);

        // Second page reads from cache and matches a single 20-row slice.
        let page1 = handle(
            &store,
            Request::Page {
                text: "a".into(),
                offset: 10,
                limit: 10,
                sort: ferrow_ipc::Sort::Name,
                flags: 0,
            },
        );
        let rows1 = match &page1[0] {
            Response::Rows { rows, .. } => rows.clone(),
            other => panic!("expected Rows, got {other:?}"),
        };
        assert_eq!(rows1.len(), 10);
        let page01 = handle(
            &store,
            Request::Page {
                text: "a".into(),
                offset: 0,
                limit: 20,
                sort: ferrow_ipc::Sort::Name,
                flags: 0,
            },
        );
        let rows01 = match &page01[0] {
            Response::Rows { rows, .. } => rows.clone(),
            other => panic!("expected Rows, got {other:?}"),
        };
        let combined: Vec<_> = rows0.iter().chain(rows1.iter()).map(|r| &r.path).collect();
        let whole: Vec<_> = rows01.iter().map(|r| &r.path).collect();
        assert_eq!(combined, whole);

        // Refinement narrows cached hits and matches a fresh uncached query.
        let narrow = handle(
            &store,
            Request::Page {
                text: "alpha".into(),
                offset: 0,
                limit: 200,
                sort: ferrow_ipc::Sort::Name,
                flags: 0,
            },
        );
        let narrow_rows = match &narrow[0] {
            Response::Rows { rows, .. } => rows.clone(),
            other => panic!("expected Rows, got {other:?}"),
        };
        let count_resp = handle(
            &store,
            Request::Count {
                text: "alpha".into(),
            },
        );
        let count_n = match &count_resp[0] {
            Response::Count { n } => *n as usize,
            other => panic!("expected Count, got {other:?}"),
        };
        assert_eq!(narrow_rows.len(), count_n);

        // Compare against a fresh store with empty cache.
        let fresh = SnapshotStore::new(snapshot(&mut Rng::new(42), 200, 50));
        let fresh_page = handle(
            &fresh,
            Request::Page {
                text: "alpha".into(),
                offset: 0,
                limit: 200,
                sort: ferrow_ipc::Sort::Name,
                flags: 0,
            },
        );
        let fresh_rows = match &fresh_page[0] {
            Response::Rows { rows, .. } => rows.clone(),
            other => panic!("expected Rows, got {other:?}"),
        };
        assert_eq!(
            narrow_rows.iter().map(|r| &r.path).collect::<Vec<_>>(),
            fresh_rows.iter().map(|r| &r.path).collect::<Vec<_>>()
        );

        // Publishing a new snapshot clears the cache immediately.
        store.swap(Snapshot::empty());
        assert_eq!(store.cache.stats(), (0, 0));
        let empty_count = handle(
            &store,
            Request::Count {
                text: "alpha".into(),
            },
        );
        assert!(matches!(empty_count[0], Response::Count { n: 0 }));
    }

    #[test]
    fn folder_sort_merges_delta_entries_under_subdirectories_in_component_order() {
        let base_b = IndexBuilder::new();
        let root = base_b.add_root(b"C:", flags::DIR);
        let d_app = base_b.add(root, b"app", flags::DIR);
        let d_src = base_b.add(d_app, b"src", flags::DIR);
        let d_bak = base_b.add(root, b"app-backup", flags::DIR);
        let d_zzz = base_b.add(root, b"zzz", flags::DIR);
        base_b.add(d_src, b"lib.rs", 0);
        base_b.add(d_bak, b"old.zip", 0);
        base_b.add(d_zzz, b"last.txt", 0);
        let base = base_b.freeze();
        base.request_sort(SortKey::Folder);
        assert_eq!(
            base.sort_ticket(SortKey::Folder)
                .unwrap()
                .wait_timeout(std::time::Duration::from_secs(2)),
            ferrow_index::SortStatus::Ready
        );

        let delta_b = IndexBuilder::new();
        let mut path = Vec::new();
        base.path_bytes(d_src, &mut path);
        let shadow_src = delta_b.add_root(&path, flags::DIR);
        delta_b.add(shadow_src, b"a_new.rs", 0);
        delta_b.add(shadow_src, b"z_new.rs", 0);
        let delta = delta_b.freeze();

        let allowed = vec![u64::MAX; base.len().div_ceil(64)];
        let mut delta_allowed = vec![u64::MAX; delta.len().div_ceil(64)];
        delta_allowed[shadow_src as usize / 64] &= !(1 << (shadow_src % 64));
        let snap = Snapshot {
            index: Arc::new(base),
            live: Some(Arc::new(LiveView {
                entries: 0,
                allowed: Arc::new(allowed),
                delta: Arc::new(delta),
                delta_allowed: Arc::new(delta_allowed),
                overrides: Arc::new(Default::default()),
                shadow_base: Arc::new([(shadow_src, d_src)].into_iter().collect()),
            })),
            mode: "live".into(),
            report: String::new(),
        };

        let query = Query::parse(".rs|.zip|.txt").unwrap();
        let (hits, _) = snapshot_search(
            &snap,
            &query,
            &SearchOptions {
                sort: SortKey::Folder,
                descending: false,
                ..Default::default()
            },
        );
        let names: Vec<String> = hits
            .iter()
            .map(|&h| String::from_utf8_lossy(snap.index_of(h).name(h.id)).into_owned())
            .collect();
        // C:\app\src (a_new.rs, lib.rs, z_new.rs) must come BEFORE C:\app-backup and C:\zzz.
        assert_eq!(
            names,
            vec!["a_new.rs", "lib.rs", "z_new.rs", "old.zip", "last.txt"]
        );

        let (desc_hits, _) = snapshot_search(
            &snap,
            &query,
            &SearchOptions {
                sort: SortKey::Folder,
                descending: true,
                ..Default::default()
            },
        );
        let desc_names: Vec<String> = desc_hits
            .iter()
            .map(|&h| String::from_utf8_lossy(snap.index_of(h).name(h.id)).into_owned())
            .collect();
        // Descending folders, ascending names within C:\app\src.
        assert_eq!(
            desc_names,
            vec!["last.txt", "old.zip", "a_new.rs", "lib.rs", "z_new.rs"]
        );
    }
}
