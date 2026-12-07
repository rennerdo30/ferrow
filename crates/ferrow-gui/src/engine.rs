//! Background search engine.
//!
//! The UI thread never touches the index on the interactive path:
//! loading, scanning and searching all run on one worker thread. Each
//! new query cancels the one in flight, and results arrive by message,
//! so a slow disk or a huge result set can never freeze the window.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use ferrow_index::Index;
use ferrow_query::{CancelToken, Query, SearchOptions, SortKey, SortStatus};

/// Hits shown before the full result list is ready.
const FIRST_PAGE: usize = 200;
/// Rows fetched from the Ferrow service per request.
const REMOTE_PAGE: usize = 500;
/// Loaded service rows kept per query; scrolling far away drops the rest.
const REMOTE_KEEP: usize = 20_000;
/// How often the app checks for a Ferrow service it is not connected to.
const SERVICE_PROBE_INTERVAL: Duration = Duration::from_secs(3);
/// Live changes are reported at most this often: a busy disk publishes
/// up to five times a second, and each report re-runs the search.
const LIVE_COALESCE: Duration = Duration::from_millis(500);

/// The UI hears about a running scan at most this often (and so repaints at
/// most this often while it runs).
const PROGRESS_INTERVAL: Duration = Duration::from_millis(500);

/// Report the scan's progress twice a second until `done`. The walk itself
/// only bumps batched counters; this thread does the timing.
fn spawn_progress_ticker(
    commands: Sender<Command>,
    progress: Arc<ferrow_walk::ScanProgress>,
    done: Arc<AtomicBool>,
    started: Instant,
) {
    let _ = std::thread::Builder::new()
        .name("ferrow-scan-progress".into())
        .spawn(move || {
            loop {
                std::thread::sleep(PROGRESS_INTERVAL);
                if done.load(Ordering::Acquire) {
                    return;
                }
                let event = Event::ScanProgress {
                    entries: progress.entries(),
                    location: progress.location().display().to_string(),
                    elapsed: started.elapsed(),
                };
                if commands.send(Command::Forward(event)).is_err() {
                    return;
                }
            }
        });
}

/// What a failed call on a connected service means.
#[derive(Debug, PartialEq, Eq)]
enum RemoteFailure {
    /// The service's index has no data for the sort column yet.
    SortUnavailable,
    /// The service now refuses this account (access was taken away while the
    /// app ran): the same state as a refused connect, never a search error.
    Revoked,
    /// The service refused the query text.
    QueryRefused,
    /// The connection broke or the service went away.
    Lost,
}

fn remote_failure(e: &std::io::Error) -> RemoteFailure {
    if ferrow_ipc::error_code(e) == Some(ferrow_ipc::ErrorCode::Unauthorized) {
        RemoteFailure::Revoked
    } else if e.kind() == std::io::ErrorKind::InvalidData
        && e.to_string().contains("column unavailable")
    {
        RemoteFailure::SortUnavailable
    } else if e.kind() == std::io::ErrorKind::InvalidData {
        RemoteFailure::QueryRefused
    } else {
        RemoteFailure::Lost
    }
}

/// Raises its flag when dropped, also when the owner panics, so the
/// progress ticker never outlives its scan.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Take the single service-probe slot; false when a probe already runs.
fn claim_probe(flag: &AtomicBool) -> bool {
    !flag.swap(true, Ordering::AcqRel)
}

/// The current result set.
#[derive(Clone)]
pub enum Hits {
    /// The empty query: every entry, in name order (no copy).
    All,
    /// Entry ids in name order.
    Some(Arc<Vec<u32>>),
    /// Results from the Ferrow service: the rows loaded so far, held in
    /// a small index of their own.
    Remote(Arc<RemoteView>),
}

/// The loaded part of a service result list.
pub struct RemoteView {
    pub generation: u64,
    /// Rows in the whole result list.
    pub total: usize,
    /// The loaded rows: each folder is a root, each row an entry below it.
    pub index: Arc<Index>,
    ids: std::collections::HashMap<usize, u32>,
}

impl Hits {
    pub fn len(&self, index: &Index) -> usize {
        match self {
            Hits::All => index.len(),
            Hits::Some(ids) => ids.len(),
            Hits::Remote(view) => view.total,
        }
    }

    /// The entry id shown at `row`, or `None` past the end. An id the
    /// given index does not have (results from an index that was replaced
    /// in the meantime) is `None` too, never an out-of-bounds read.
    pub fn get(&self, index: &Index, row: usize) -> Option<u32> {
        let id = match self {
            Hits::All => index.sorted().get(row).copied(),
            Hits::Some(ids) => ids.get(row).copied(),
            Hits::Remote(view) => view.ids.get(&row).copied(),
        }?;
        ((id as usize) < index.len()).then_some(id)
    }

    /// The index the hit ids refer to, when it is not the app's own.
    pub fn own_index(&self) -> Option<Arc<Index>> {
        match self {
            Hits::Remote(view) => Some(view.index.clone()),
            _ => None,
        }
    }

    /// For service results: the generation whose missing rows to fetch.
    pub fn remote_generation(&self) -> Option<u64> {
        match self {
            Hits::Remote(view) => Some(view.generation),
            _ => None,
        }
    }
}

pub enum Event {
    /// An index is ready to search.
    Loaded {
        index: Arc<Index>,
        elapsed: Duration,
        source: String,
    },
    /// No saved index exists yet.
    NoIndex,
    /// Loading or scanning failed.
    Failed(String),
    /// A scan started (the UI shows progress text).
    Scanning(String),
    /// How far the running scan is (at most twice a second).
    ScanProgress {
        entries: u64,
        /// A folder recently scanned.
        location: String,
        elapsed: Duration,
    },
    /// The Ferrow service cannot be used, so the app searches its own
    /// index: why.
    ServiceGap(ServiceGap),
    /// The service answered before and stopped; the engine continues with
    /// the app's own index. `error` is the raw cause, for a tooltip.
    ServiceLost { error: String },
    /// Results for query generation `generation`. `complete` is false
    /// for the fast first page that precedes the full list.
    Results {
        generation: u64,
        hits: Hits,
        complete: bool,
        elapsed: Duration,
        /// The requested sort order is still being prepared in the
        /// background; these hits are in name order for now.
        sort_pending: bool,
        /// The index has no data for the requested sort column.
        sort_unavailable: bool,
    },
    /// A background sort order became ready: search again.
    SortReady,
    /// The Ferrow service answers this app: searches go to it.
    Remote {
        /// Entries in the service's index.
        entries: u64,
        report: String,
    },
    /// The service's index changed (live update): search again.
    IndexChanged,
    /// The query text does not parse.
    QueryError {
        generation: u64,
        message: String,
        /// Byte range of the problem in the query text.
        span: std::ops::Range<usize>,
    },
}

enum Command {
    Search {
        generation: u64,
        text: String,
        cancel: Arc<AtomicBool>,
        sort: SortKey,
        descending: bool,
    },
    Scan(ferrow_walk::WalkOptions),
    /// Load the service rows around `offset` for query `generation`.
    Rows {
        generation: u64,
        offset: usize,
    },
    /// Pass an event from a background thread to the UI (with a wake).
    Forward(Event),
    /// A background scan finished; swap in its index.
    ScanDone {
        index: Box<Index>,
        elapsed: Duration,
        source: String,
    },
    /// The Ferrow service answers now (it started after the app or came
    /// back after a restart): switch to it.
    ServiceUp,
}

/// Why the Ferrow service is not used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceGap {
    /// Not installed or not running (nothing answers).
    NotRunning,
    /// It runs but does not allow this account.
    Refused,
}

/// Tell "the service refuses this account" from "no service" by the error
/// a connect or status call returned.
pub fn service_gap(error: &std::io::Error) -> ServiceGap {
    if ferrow_ipc::error_code(error) == Some(ferrow_ipc::ErrorCode::Unauthorized)
        || error.kind() == std::io::ErrorKind::PermissionDenied
    {
        ServiceGap::Refused
    } else {
        ServiceGap::NotRunning
    }
}

/// Handle owned by the UI.
pub struct Engine {
    commands: Sender<Command>,
    events: Receiver<Event>,
    generation: u64,
    in_flight: Option<Arc<AtomicBool>>,
    /// Service pages already asked for: `(generation, offset)`.
    requested: std::collections::HashSet<(u64, usize)>,
}

impl Engine {
    /// Start the worker. `wake` is called after every event so the UI
    /// repaints only when there is something new (no idle polling).
    pub fn start(wake: impl Fn() + Send + 'static) -> Engine {
        let (commands, command_rx) = mpsc::channel();
        let (event_tx, events) = mpsc::channel();
        std::thread::Builder::new()
            .name("ferrow-engine".into())
            .spawn({
                let commands = commands.clone();
                move || {
                    Worker::new(event_tx, wake)
                        .with_commands(commands)
                        .run(command_rx)
                }
            })
            .expect("spawn engine thread");
        Engine {
            commands,
            events,
            generation: 0,
            in_flight: None,
            requested: std::collections::HashSet::new(),
        }
    }

    /// An engine for UI tests: no service connection or probe, no index
    /// file, no disk access. Searches run on a worker over `index`; the
    /// returned sender injects the events the worker would report (loaded,
    /// scanning, service connected, failed) so the real app code handles
    /// them.
    #[cfg(test)]
    pub fn isolated(index: Option<Arc<Index>>) -> (Engine, Sender<Event>) {
        let (commands, command_rx) = mpsc::channel();
        let (event_tx, events) = mpsc::channel();
        let injected = event_tx.clone();
        std::thread::Builder::new()
            .name("ferrow-engine-test".into())
            .spawn({
                let commands = commands.clone();
                move || {
                    let mut worker = Worker::new(event_tx, || {}).with_commands(commands);
                    worker.index = index;
                    worker.serve(command_rx);
                }
            })
            .expect("spawn engine thread");
        let engine = Engine {
            commands,
            events,
            generation: 0,
            in_flight: None,
            requested: std::collections::HashSet::new(),
        };
        (engine, injected)
    }

    /// Start a search for `text`; the previous one is cancelled.
    /// Returns the generation that its results will carry.
    pub fn search(&mut self, text: &str, sort: SortKey, descending: bool) -> u64 {
        if let Some(old) = self.in_flight.take() {
            old.store(true, Ordering::Relaxed);
        }
        self.generation += 1;
        self.requested.clear();
        let cancel = Arc::new(AtomicBool::new(false));
        self.in_flight = Some(cancel.clone());
        let _ = self.commands.send(Command::Search {
            generation: self.generation,
            text: text.to_owned(),
            cancel,
            sort,
            descending,
        });
        self.generation
    }

    /// Load the service rows around `row` of the results of `generation`
    /// (no-op for local results or a superseded query).
    pub fn fetch_rows(&mut self, generation: u64, row: usize) {
        let offset = row / REMOTE_PAGE * REMOTE_PAGE;
        if self.requested.insert((generation, offset)) {
            let _ = self.commands.send(Command::Rows { generation, offset });
        }
    }

    /// Rebuild the index in the background. Search keeps working on the
    /// current index until the new one is ready.
    pub fn scan(&mut self, options: ferrow_walk::WalkOptions) {
        let _ = self.commands.send(Command::Scan(options));
    }

    pub fn poll(&self) -> Option<Event> {
        self.events.try_recv().ok()
    }

    /// Who may use the service just changed (Settings → Service access):
    /// look for it now instead of at the next probe.
    pub fn service_changed(&self) {
        let _ = self.commands.send(Command::ServiceUp);
    }
}

/// Maximum hits retained in the local-mode incremental narrowing cache.
const LOCAL_CACHE_MAX_HITS: usize = 250_000;

struct LocalCache {
    index_ptr: usize,
    query: Query,
    sort: SortKey,
    descending: bool,
    hits: Arc<Vec<u32>>,
}

struct Worker<W: Fn()> {
    events: Sender<Event>,
    wake: W,
    index: Option<Arc<Index>>,
    /// Set while the Ferrow service answers searches.
    remote: Option<Remote>,
    /// Lets scan threads hand their result back to this worker.
    commands: Option<Sender<Command>>,
    /// A service probe thread is running (one at a time).
    probing: Arc<AtomicBool>,
    /// Why the service is not in use, as last reported to the UI.
    gap: Option<ServiceGap>,
    /// Last complete local search result for incremental keystroke narrowing.
    local_cache: Option<LocalCache>,
    /// Cancels an active background poller waiting for a remote sort order.
    remote_sort_cancel: Option<Arc<AtomicBool>>,
}

impl<W: Fn()> Drop for Worker<W> {
    fn drop(&mut self) {
        if let Some(cancel) = self.remote_sort_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
    }
}

impl<W: Fn()> Worker<W> {
    fn new(events: Sender<Event>, wake: W) -> Self {
        Worker {
            events,
            wake,
            index: None,
            remote: None,
            commands: None,
            probing: Arc::new(AtomicBool::new(false)),
            gap: None,
            local_cache: None,
            remote_sort_cancel: None,
        }
    }

    fn cancel_remote_sort_wait(&mut self) {
        if let Some(cancel) = self.remote_sort_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
    }

    fn with_commands(mut self, commands: Sender<Command>) -> Self {
        self.commands = Some(commands);
        self
    }

    fn send(&self, event: Event) {
        let _ = self.events.send(event);
        (self.wake)();
    }

    fn run(mut self, commands: Receiver<Command>) {
        if !self.connect_service() {
            self.load_default();
            self.probe_service();
        }
        self.serve(commands);
    }

    /// Answer commands until the UI drops its end.
    fn serve(mut self, commands: Receiver<Command>) {
        while let Ok(mut command) = commands.recv() {
            // Only the newest search matters; skip superseded ones.
            while let Ok(next) = commands.try_recv() {
                match next {
                    Command::Search { .. } if matches!(command, Command::Search { .. }) => {
                        command = next;
                    }
                    _ => {
                        self.handle(command);
                        command = next;
                    }
                }
            }
            self.handle(command);
        }
    }

    fn handle(&mut self, command: Command) {
        match command {
            Command::Search {
                generation,
                text,
                cancel,
                sort,
                descending,
            } => {
                if self.remote.is_some() {
                    self.remote_search(generation, &text, cancel, sort, descending);
                } else {
                    self.search(generation, &text, cancel, sort, descending);
                }
            }
            Command::Scan(options) => self.scan(options),
            Command::Rows { generation, offset } => self.remote_rows(generation, offset),
            Command::ScanDone {
                index,
                elapsed,
                source,
            } => {
                // A local rebuild that finishes after the switch to the
                // service is stale.
                if self.remote.is_none() {
                    self.set_index(*index, elapsed, source);
                }
            }
            Command::Forward(event) => self.send(event),
            Command::ServiceUp => {
                if self.remote.is_none() && !self.connect_service() {
                    self.probe_service();
                }
            }
        }
    }

    /// Watch in the background for the Ferrow service to answer, for
    /// example while it still loads its index after boot or an update,
    /// and then switch to it (`Command::ServiceUp`).
    fn probe_service(&self) {
        let Some(commands) = self.commands.clone() else {
            return;
        };
        if !claim_probe(&self.probing) {
            return;
        }
        let probing = self.probing.clone();
        let mut reported = self.gap;
        let started = std::thread::Builder::new()
            .name("ferrow-service-probe".into())
            .spawn(move || {
                let endpoint = ferrow_ipc::Endpoint::default_service();
                loop {
                    std::thread::sleep(SERVICE_PROBE_INTERVAL);
                    let deadline = Instant::now() + Duration::from_millis(800);
                    let result = ferrow_ipc::Client::connect_deadline(&endpoint, deadline)
                        .and_then(|mut client| client.status());
                    match result {
                        Ok(_) => {
                            probing.store(false, Ordering::Release);
                            let _ = commands.send(Command::ServiceUp);
                            return;
                        }
                        Err(e) => {
                            // Tell the UI only when the cause changes (the
                            // account got refused, or the service is gone):
                            // one event per change, nothing while it stays.
                            let gap = service_gap(&e);
                            if reported != Some(gap) {
                                reported = Some(gap);
                                if commands
                                    .send(Command::Forward(Event::ServiceGap(gap)))
                                    .is_err()
                                {
                                    probing.store(false, Ordering::Release);
                                    return;
                                }
                            }
                        }
                    }
                }
            });
        if started.is_err() {
            self.probing.store(false, Ordering::Release);
        }
    }

    fn load_default(&mut self) {
        let Some(path) = default_index_path() else {
            self.send(Event::NoIndex);
            return;
        };
        if !path.exists() {
            self.send(Event::NoIndex);
            return;
        }
        let started = Instant::now();
        match Index::load(&path) {
            Ok(index) => self.set_index(index, started.elapsed(), path.display().to_string()),
            Err(e) => self.send(Event::Failed(format!(
                "Could not load {}: {e}",
                path.display()
            ))),
        }
    }

    fn set_index(&mut self, index: Index, elapsed: Duration, source: String) {
        let index = Arc::new(index);
        self.index = Some(index.clone());
        self.local_cache = None;
        self.send(Event::Loaded {
            index,
            elapsed,
            source,
        });
    }

    fn scan(&mut self, options: ferrow_walk::WalkOptions) {
        let source = options
            .roots
            .iter()
            .map(|r| r.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        self.send(Event::Scanning(format!("Indexing {source}…")));
        let Some(commands) = self.commands.clone() else {
            return;
        };
        // The walk runs on its own thread, so searches keep being answered
        // from the current index while it runs (never freeze).
        let spawned = std::thread::Builder::new()
            .name("ferrow-scan".into())
            .spawn(move || {
                let started = Instant::now();
                let progress = Arc::new(ferrow_walk::ScanProgress::new());
                let done = Arc::new(AtomicBool::new(false));
                let stop = StopOnDrop(done.clone());
                spawn_progress_ticker(commands.clone(), progress.clone(), done, started);
                let (index, report) = ferrow_walk::scan_with_progress(&options, &progress);
                drop(stop);
                if let Some(fatal) = report.fatal_error {
                    let _ = commands.send(Command::Forward(Event::Failed(fatal)));
                    return;
                }
                if let Some(path) = default_index_path() {
                    if let Some(dir) = path.parent() {
                        let _ = std::fs::create_dir_all(dir);
                    }
                    if let Err(e) = index.save(&path) {
                        let _ = commands.send(Command::Forward(Event::Failed(format!(
                            "Indexed, but saving failed: {e}"
                        ))));
                    }
                }
                let _ = commands.send(Command::ScanDone {
                    index: Box::new(index),
                    elapsed: started.elapsed(),
                    source,
                });
            });
        if let Err(e) = spawned {
            self.send(Event::Failed(format!("Could not start indexing: {e}")));
        }
    }

    /// Use the Ferrow service when it runs and answers this user: its
    /// index covers every drive and stays current by itself. Starts a
    /// watcher that reports its live changes. Returns false to use the
    /// app's own index instead.
    fn connect_service(&mut self) -> bool {
        let endpoint = ferrow_ipc::Endpoint::default_service();
        let connect = || {
            let deadline = Instant::now() + Duration::from_millis(800);
            let mut client = ferrow_ipc::Client::connect_deadline(&endpoint, deadline)?;
            client.clear_deadline();
            std::io::Result::Ok(client)
        };
        let mut client = match connect() {
            Ok(client) => client,
            Err(e) => {
                self.report_gap(service_gap(&e));
                return false;
            }
        };
        let (entries, _mode, report) = match client.status() {
            Ok(status) => status,
            Err(e) => {
                self.report_gap(service_gap(&e));
                return false;
            }
        };
        self.gap = None;
        self.remote = Some(Remote {
            endpoint: endpoint.clone(),
            client,
            current: None,
        });
        // Searches go to the service now; free the local index.
        self.index = None;
        self.local_cache = None;
        self.send(Event::Remote { entries, report });
        if let (Some(commands), Ok(mut watcher)) = (self.commands.clone(), connect()) {
            let _ = std::thread::Builder::new()
                .name("ferrow-watch".into())
                .spawn(move || {
                    let Ok(mut seen) = watcher.watch(u64::MAX) else {
                        return;
                    };
                    // Sleeps until the service publishes a change.
                    while let Ok(now) = watcher.watch(seen) {
                        seen = now;
                        if let Ok((entries, _, report)) = watcher.status() {
                            let _ =
                                commands.send(Command::Forward(Event::Remote { entries, report }));
                        }
                        if commands
                            .send(Command::Forward(Event::IndexChanged))
                            .is_err()
                        {
                            return;
                        }
                        // Later changes are picked up by the next watch.
                        std::thread::sleep(LIVE_COALESCE);
                    }
                });
        }
        true
    }

    fn report_gap(&mut self, gap: ServiceGap) {
        self.gap = Some(gap);
        self.send(Event::ServiceGap(gap));
    }

    /// A call on the connected service failed: what it means decides what
    /// the app does.
    fn remote_failed(&mut self, error: std::io::Error) {
        match remote_failure(&error) {
            RemoteFailure::Revoked => self.service_revoked(error),
            _ => self.service_lost(error),
        }
    }

    /// The service stopped answering: continue with the app's own index.
    fn service_lost(&mut self, error: std::io::Error) {
        self.cancel_remote_sort_wait();
        self.remote = None;
        self.gap = Some(ServiceGap::NotRunning);
        self.send(Event::ServiceLost {
            error: error.to_string(),
        });
        self.load_default();
        self.probe_service();
    }

    /// The service now refuses this account: the same state as a refused
    /// connect, with the app's own index in the meantime.
    fn service_revoked(&mut self, error: std::io::Error) {
        self.cancel_remote_sort_wait();
        self.remote = None;
        self.send(Event::ServiceLost {
            error: error.to_string(),
        });
        self.report_gap(ServiceGap::Refused);
        self.load_default();
        self.probe_service();
    }

    fn remote_search(
        &mut self,
        generation: u64,
        text: &str,
        cancel: Arc<AtomicBool>,
        sort: SortKey,
        descending: bool,
    ) {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        self.cancel_remote_sort_wait();
        let started = Instant::now();
        if let Err(e) = Query::parse(text) {
            self.send(Event::QueryError {
                generation,
                message: e.to_string(),
                span: e.span(),
            });
            return;
        }
        let Some(remote) = self.remote.as_mut() else {
            return;
        };
        // Fetch page 0 first so the UI paints immediately instead of blocking
        // behind a full-index `count`. When fewer than `REMOTE_PAGE` rows come
        // back, we already know the exact total and skip `count` completely.
        let page_result =
            remote
                .client
                .page(text, 0, REMOTE_PAGE as u32, remote_sort(sort), descending);
        let (rows, columns, pending) = match page_result {
            Ok(r) => r,
            Err(e) if remote_failure(&e) == RemoteFailure::SortUnavailable => {
                // The service's index has no data for this sort column
                // (for example while its first scan runs): say so like a
                // local index does, never as a search-text error.
                let empty = RemoteQuery {
                    generation,
                    text: text.to_owned(),
                    sort,
                    descending,
                    total: 0,
                    columns: 0,
                    rows: std::collections::BTreeMap::new(),
                };
                self.send(Event::Results {
                    generation,
                    hits: empty.hits(),
                    complete: true,
                    elapsed: started.elapsed(),
                    sort_pending: false,
                    sort_unavailable: true,
                });
                return;
            }
            Err(e) if remote_failure(&e) == RemoteFailure::QueryRefused => {
                // The service refused the query: show its reason, keep the
                // connection.
                self.send(Event::QueryError {
                    generation,
                    message: e.to_string(),
                    span: 0..0,
                });
                return;
            }
            Err(e) => return self.remote_failed(e),
        };
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let payload_bytes: usize = rows.iter().map(|r| r.path.len() + 41).sum();
        // Only treat `< REMOTE_PAGE` rows as complete when the response did
        // not approach the IPC frame byte cap (which can truncate a page early).
        let first_is_all =
            rows.len() < REMOTE_PAGE && payload_bytes < ferrow_ipc::MAX_FRAME_BYTES / 2;
        let first_len = rows.len();
        let mut query = RemoteQuery {
            generation,
            text: text.to_owned(),
            sort,
            descending,
            total: first_len,
            columns,
            rows: std::collections::BTreeMap::new(),
        };
        query.insert(0, rows);
        let first_hits = query.hits();
        if let Some(remote) = self.remote.as_mut() {
            remote.current = Some(query);
        }
        if pending {
            self.notify_when_remote_sorted(sort);
        }
        self.send(Event::Results {
            generation,
            hits: first_hits,
            complete: first_is_all,
            elapsed: started.elapsed(),
            sort_pending: pending,
            sort_unavailable: false,
        });
        if first_is_all || cancel.load(Ordering::Relaxed) {
            return;
        }
        let Some(remote) = self.remote.as_mut() else {
            return;
        };
        let total = match remote.client.count(text) {
            Ok(n) => n as usize,
            Err(e) => return self.remote_failed(e),
        };
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let Some(current) = remote
            .current
            .as_mut()
            .filter(|q| q.generation == generation)
        else {
            return;
        };
        current.total = total.max(first_len);
        let hits = current.hits();
        self.send(Event::Results {
            generation,
            hits,
            complete: true,
            elapsed: started.elapsed(),
            sort_pending: pending,
            sort_unavailable: false,
        });
    }

    /// Wake the UI when the Ferrow service finishes preparing `sort`. Without
    /// this, a quiet disk leaves `sort_pending` displayed indefinitely until
    /// an unrelated live change or new keystroke arrives.
    fn notify_when_remote_sorted(&mut self, sort: SortKey) {
        let (Some(commands), Some(endpoint)) = (
            self.commands.clone(),
            self.remote.as_ref().map(|r| r.endpoint.clone()),
        ) else {
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        if let Some(old) = self.remote_sort_cancel.replace(cancel.clone()) {
            old.store(true, Ordering::Relaxed);
        }
        let ipc_sort = remote_sort(sort);
        let _ = std::thread::Builder::new()
            .name("ferrow-remote-sort-wait".into())
            .spawn(move || {
                let deadline = Instant::now() + Duration::from_millis(800);
                let Ok(mut client) = ferrow_ipc::Client::connect_deadline(&endpoint, deadline)
                else {
                    return;
                };
                while !cancel.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(120));
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    let _ = client.set_deadline(Instant::now() + Duration::from_secs(5));
                    match client.page("", 0, 1, ipc_sort, false) {
                        Ok((_, _, false)) => {
                            if !cancel.load(Ordering::Relaxed) {
                                let _ = commands.send(Command::Forward(Event::SortReady));
                            }
                            return;
                        }
                        Ok((_, _, true)) => continue,
                        Err(_) => return,
                    }
                }
            });
    }

    fn remote_rows(&mut self, generation: u64, offset: usize) {
        let Some(remote) = self.remote.as_mut() else {
            return;
        };
        let Some(query) = remote
            .current
            .as_mut()
            .filter(|q| q.generation == generation)
        else {
            return;
        };
        let started = Instant::now();
        let page = remote.client.page(
            &query.text,
            offset as u32,
            REMOTE_PAGE as u32,
            remote_sort(query.sort),
            query.descending,
        );
        let (rows, _, pending) = match page {
            Ok(page) => page,
            Err(e) => return self.remote_failed(e),
        };
        query.insert(offset, rows);
        let hits = query.hits();
        self.send(Event::Results {
            generation,
            hits,
            complete: true,
            elapsed: started.elapsed(),
            sort_pending: pending,
            sort_unavailable: false,
        });
    }

    #[allow(
        clippy::needless_update,
        reason = "SearchOptions gains fields under ferrow-query's test-hooks feature"
    )]
    fn search(
        &mut self,
        generation: u64,
        text: &str,
        cancel: Arc<AtomicBool>,
        sort: SortKey,
        descending: bool,
    ) {
        let Some(index) = self.index.clone() else {
            return;
        };
        let started = Instant::now();
        let query = match Query::parse(text) {
            Ok(q) => q,
            Err(e) => {
                self.send(Event::QueryError {
                    generation,
                    message: e.to_string(),
                    span: e.span(),
                });
                return;
            }
        };
        let plain_order = sort == SortKey::Name && !descending;
        if query.terms.is_empty() && query.expression.is_none() && plain_order {
            self.send(Event::Results {
                generation,
                hits: Hits::All,
                complete: true,
                elapsed: started.elapsed(),
                sort_pending: false,
                sort_unavailable: false,
            });
            return;
        }
        let token = CancelToken::from_flag(cancel);
        let index_ptr = Arc::as_ptr(&index) as usize;
        if let Some(cached) = self.local_cache.as_ref().filter(|c| {
            c.index_ptr == index_ptr
                && c.sort == sort
                && c.descending == descending
                && ferrow_query::is_refinement(&c.query, &query)
        }) {
            let narrowed = ferrow_query::filter_hits(&index, &query, &cached.hits, None, &token);
            if narrowed.cancelled {
                return;
            }
            let hits = Arc::new(narrowed.hits);
            if hits.len() <= LOCAL_CACHE_MAX_HITS {
                self.local_cache = Some(LocalCache {
                    index_ptr,
                    query,
                    sort,
                    descending,
                    hits: hits.clone(),
                });
            }
            self.send(Event::Results {
                generation,
                hits: Hits::Some(hits),
                complete: true,
                elapsed: started.elapsed(),
                sort_pending: false,
                sort_unavailable: false,
            });
            return;
        }
        let options = |limit| SearchOptions {
            limit,
            cancel: token.clone(),
            sort,
            descending,
            // Other fields exist with the workspace's test-hooks feature.
            ..Default::default()
        };
        // First page: stops early, so typing feels instant even when
        // the full list takes longer.
        let first = ferrow_query::search(&index, &query, &options(Some(FIRST_PAGE)));
        if first.cancelled {
            return;
        }
        let pending = first.sort_status == SortStatus::Pending;
        if pending {
            self.notify_when_sorted(&index, sort);
        }
        let unavailable = first.sort_unavailable.is_some();
        let first_is_all = first.hits.len() < FIRST_PAGE;
        let first_hits = Arc::new(first.hits);
        if first_is_all
            && !pending
            && !unavailable
            && first.sort_status == SortStatus::Ready
            && first_hits.len() <= LOCAL_CACHE_MAX_HITS
        {
            self.local_cache = Some(LocalCache {
                index_ptr,
                query: query.clone(),
                sort,
                descending,
                hits: first_hits.clone(),
            });
        }
        self.send(Event::Results {
            generation,
            hits: Hits::Some(first_hits),
            complete: first_is_all,
            elapsed: started.elapsed(),
            sort_pending: pending,
            sort_unavailable: unavailable,
        });
        if first_is_all {
            return;
        }
        let full = ferrow_query::search(&index, &query, &options(None));
        if full.cancelled {
            return;
        }
        let full_hits = Arc::new(full.hits);
        if full.sort_status == SortStatus::Ready
            && full.sort_unavailable.is_none()
            && full_hits.len() <= LOCAL_CACHE_MAX_HITS
        {
            self.local_cache = Some(LocalCache {
                index_ptr,
                query,
                sort,
                descending,
                hits: full_hits.clone(),
            });
        }
        self.send(Event::Results {
            generation,
            hits: Hits::Some(full_hits),
            complete: true,
            elapsed: started.elapsed(),
            sort_pending: full.sort_status == SortStatus::Pending,
            sort_unavailable: full.sort_unavailable.is_some(),
        });
    }

    /// Ask for a wake-up when a background sort order is ready. A small
    /// helper thread waits on the index's sort ticket, so neither the UI
    /// nor this worker ever blocks. It gives up if the index is replaced.
    fn notify_when_sorted(&self, index: &Arc<Index>, sort: SortKey) {
        let Some(commands) = self.commands.clone() else {
            return;
        };
        let _ = index.request_sort(sort);
        let Some(ticket) = index.sort_ticket(sort) else {
            return;
        };
        let weak = Arc::downgrade(index);
        let _ = std::thread::Builder::new()
            .name("ferrow-sort-wait".into())
            .spawn(move || {
                loop {
                    match ticket.wait_timeout(Duration::from_secs(1)) {
                        SortStatus::Pending => {
                            // Stop waiting for a retired index.
                            if weak.strong_count() == 0 {
                                return;
                            }
                        }
                        SortStatus::Ready => {
                            let _ = commands.send(Command::Forward(Event::SortReady));
                            return;
                        }
                        _ => return,
                    }
                }
            });
    }
}

struct Remote {
    endpoint: ferrow_ipc::Endpoint,
    client: ferrow_ipc::Client<ferrow_ipc::Stream>,
    current: Option<RemoteQuery>,
}

struct RemoteQuery {
    generation: u64,
    text: String,
    sort: SortKey,
    descending: bool,
    total: usize,
    columns: u32,
    rows: std::collections::BTreeMap<usize, ferrow_ipc::FileRow>,
}

impl RemoteQuery {
    fn insert(&mut self, offset: usize, rows: Vec<ferrow_ipc::FileRow>) {
        for (i, row) in rows.into_iter().enumerate() {
            self.rows.insert(offset + i, row);
        }
        // Keep memory bounded: drop the rows farthest from this page.
        while self.rows.len() > REMOTE_KEEP {
            let first = *self.rows.keys().next().expect("non-empty");
            let last = *self.rows.keys().next_back().expect("non-empty");
            let drop = if offset.abs_diff(first) > offset.abs_diff(last) {
                first
            } else {
                last
            };
            self.rows.remove(&drop);
        }
    }

    /// The loaded rows as hits over a small index of their own.
    fn hits(&self) -> Hits {
        let columns = ferrow_index::ColumnSet::from_bits(self.columns).unwrap_or_default();
        let builder = ferrow_index::IndexBuilder::with_columns(columns);
        let mut folders: std::collections::HashMap<&[u8], u32> = std::collections::HashMap::new();
        let mut ids = std::collections::HashMap::with_capacity(self.rows.len());
        for (&row, file) in &self.rows {
            let metadata = ferrow_index::EntryMetadata {
                size: file.size,
                modified: file.modified,
                created: file.created,
                accessed: file.accessed,
                attributes: file.attributes,
            };
            let flags = if file.is_dir {
                ferrow_index::flags::DIR
            } else {
                0
            };
            let split = file
                .path
                .iter()
                .rposition(|&b| b == b'\\' || b == b'/')
                .filter(|&at| at + 1 < file.path.len());
            let id = match split {
                Some(at) => {
                    // `C:\a.txt` and `/a.txt` live in the drive root itself:
                    // keep its separator.
                    let folder_end = if file.path[..at].iter().any(|&b| b == b'\\' || b == b'/') {
                        at
                    } else {
                        at + 1
                    };
                    let folder = &file.path[..folder_end];
                    let parent = *folders
                        .entry(folder)
                        .or_insert_with(|| builder.add_root(folder, ferrow_index::flags::DIR));
                    builder.add_with_metadata(parent, &file.path[at + 1..], flags, metadata)
                }
                None => builder.add_with_metadata(
                    ferrow_index::ROOT_PARENT,
                    &file.path,
                    flags,
                    metadata,
                ),
            };
            ids.insert(row, id);
        }
        Hits::Remote(Arc::new(RemoteView {
            generation: self.generation,
            total: self.total,
            index: Arc::new(builder.freeze()),
            ids,
        }))
    }
}

/// Rows as the Ferrow service would answer them, for UI tests: `total` rows
/// in the whole list, the first `rows.len()` loaded.
#[cfg(test)]
pub fn service_hits_for_test(
    generation: u64,
    total: usize,
    rows: Vec<ferrow_ipc::FileRow>,
) -> Hits {
    let mut query = RemoteQuery {
        generation,
        text: String::new(),
        sort: SortKey::Name,
        descending: false,
        total,
        columns: ferrow_index::ColumnSet::DEFAULT.bits(),
        rows: std::collections::BTreeMap::new(),
    };
    query.insert(0, rows);
    query.hits()
}

fn remote_sort(sort: SortKey) -> ferrow_ipc::Sort {
    match sort {
        SortKey::Name => ferrow_ipc::Sort::Name,
        SortKey::Folder => ferrow_ipc::Sort::Folder,
        SortKey::Size => ferrow_ipc::Sort::Size,
        SortKey::Modified => ferrow_ipc::Sort::Modified,
        SortKey::Created => ferrow_ipc::Sort::Created,
        SortKey::Accessed => ferrow_ipc::Sort::Accessed,
    }
}

/// Where tests keep their data. Test builds never look at the real
/// per-user folders: with no folder set here, there is no data location at
/// all (`default_index_path` is `None`), so a test that forgot to isolate
/// itself cannot read or write the user's settings or index.
#[cfg(test)]
pub(crate) mod test_data_dir {
    #[cfg(feature = "screenshots")]
    use std::path::Path;
    use std::path::PathBuf;
    use std::sync::Mutex;

    static DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

    /// Use `dir` (absolute, already created) as the data folder.
    #[cfg(feature = "screenshots")]
    pub fn set(dir: &Path) {
        assert!(dir.is_absolute(), "test data folder must be absolute");
        *DIR.lock().unwrap_or_else(|e| e.into_inner()) = Some(dir.to_path_buf());
    }

    #[cfg(feature = "screenshots")]
    pub fn clear() {
        *DIR.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub fn get() -> Option<PathBuf> {
        DIR.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// Same location as the CLI's default index.
pub fn default_index_path() -> Option<PathBuf> {
    #[cfg(test)]
    return test_data_dir::get().map(|dir| dir.join("index.bin"));
    #[cfg(not(test))]
    real_index_path()
}

#[cfg(not(test))]
fn real_index_path() -> Option<PathBuf> {
    let base = |name: &str| {
        let p = PathBuf::from(std::env::var_os(name)?);
        (p.is_absolute()).then_some(p)
    };
    let dir = if cfg!(windows) {
        base("LOCALAPPDATA")?.join("ferrow")
    } else if cfg!(target_os = "macos") {
        base("HOME")?
            .join("Library")
            .join("Application Support")
            .join("ferrow")
    } else if let Some(xdg) = base("XDG_DATA_HOME") {
        xdg.join("ferrow")
    } else {
        base("HOME")?.join(".local").join("share").join("ferrow")
    };
    Some(dir.join("index.bin"))
}

pub fn home_dir() -> Option<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var).map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrow_index::{IndexBuilder, flags};

    fn sample() -> Arc<Index> {
        let b = IndexBuilder::new();
        let root = b.add_root(b"/r", flags::DIR);
        for name in ["alpha.txt", "beta.rs", "Alphabet", "gamma"] {
            b.add(root, name.as_bytes(), 0);
        }
        Arc::new(b.freeze())
    }

    fn worker() -> (Worker<impl Fn()>, Receiver<Event>) {
        let (tx, rx) = mpsc::channel();
        let mut w = Worker::new(tx, || {});
        w.index = Some(sample());
        (w, rx)
    }

    fn final_hits(rx: &Receiver<Event>) -> Option<Hits> {
        let mut last = None;
        while let Ok(e) = rx.try_recv() {
            if let Event::Results {
                hits,
                complete: true,
                ..
            } = e
            {
                last = Some(hits);
            }
        }
        last
    }

    // Service paths are Windows paths.
    #[cfg(windows)]
    #[test]
    fn service_rows_become_folder_and_name_entries() {
        let row = |path: &str, is_dir| ferrow_ipc::FileRow {
            path: path.as_bytes().to_vec(),
            size: Some(5),
            is_dir,
            ..Default::default()
        };
        let mut q = RemoteQuery {
            generation: 3,
            text: String::new(),
            sort: SortKey::Name,
            descending: false,
            total: 10,
            columns: ferrow_index::ColumnSet::SIZE.bits(),
            rows: std::collections::BTreeMap::new(),
        };
        q.insert(
            4,
            vec![
                row(r"C:\a.txt", false),
                row(r"C:\Users\me\Docs", true),
                row(r"C:\", true),
            ],
        );
        let hits = q.hits();
        let index = hits.own_index().unwrap();
        assert_eq!(hits.len(&index), 10);
        assert_eq!(hits.remote_generation(), Some(3));
        assert!(hits.get(&index, 0).is_none(), "not loaded yet");
        let path = |row| {
            let id = hits.get(&index, row).unwrap();
            (
                index.path(id).to_string_lossy().into_owned(),
                index.flags(id) & flags::DIR != 0,
            )
        };
        let sep = std::path::MAIN_SEPARATOR;
        // Folder roots keep the service's spelling; the app joins the name
        // with its own separator.
        assert_eq!(path(4).0, r"C:\a.txt");
        assert_eq!(path(5), (format!(r"C:\Users\me{sep}Docs"), true));
        assert_eq!(path(6), (r"C:\".to_string(), true));
        let id = hits.get(&index, 4).unwrap();
        assert_eq!(index.name(id), b"a.txt");
        assert_eq!(index.metadata(id).size, Some(5));
    }

    /// Regression for beta.11: results from the app's own index, read after
    /// the service came up and the app swapped in an empty placeholder
    /// index, aborted the app with an out-of-bounds read.
    #[test]
    fn hits_from_a_replaced_index_are_ignored_not_read_out_of_bounds() {
        let builder = IndexBuilder::new();
        let root = builder.add_root(b"C:\\data", flags::DIR);
        for n in 0..10 {
            builder.add(root, format!("file{n}.txt").as_bytes(), 0);
        }
        let big = builder.freeze();
        let hits = Hits::Some(Arc::new((0..big.len() as u32).collect()));
        assert!(hits.get(&big, 5).is_some());

        let placeholder = IndexBuilder::new().freeze();
        for row in 0..hits.len(&big) {
            assert_eq!(hits.get(&placeholder, row), None);
        }
    }

    /// Test builds must never see the real per-user folders: the only data
    /// location is the one a test set explicitly.
    #[test]
    fn test_builds_never_resolve_the_real_data_folder() {
        // No test outside the (ignored) screenshot run sets an override, so
        // a test build must resolve no data folder at all; a real-folder
        // fallback would make this fail.
        assert!(test_data_dir::get().is_none());
        assert!(default_index_path().is_none());
    }

    #[test]
    fn empty_query_is_all_without_copy() {
        let (mut w, rx) = worker();
        w.search(
            1,
            "  ",
            Arc::new(AtomicBool::new(false)),
            SortKey::Name,
            false,
        );
        assert!(matches!(final_hits(&rx), Some(Hits::All)));
    }

    #[test]
    fn query_hits_in_name_order() {
        let (mut w, rx) = worker();
        w.search(
            1,
            "alpha",
            Arc::new(AtomicBool::new(false)),
            SortKey::Name,
            false,
        );
        let index = w.index.clone().unwrap();
        let Some(Hits::Some(ids)) = final_hits(&rx) else {
            panic!("no hits")
        };
        let names: Vec<_> = ids.iter().map(|&id| index.name(id).to_vec()).collect();
        assert_eq!(names, vec![b"alpha.txt".to_vec(), b"Alphabet".to_vec()]);
    }

    #[test]
    fn local_search_narrows_cached_hits_on_refinement() {
        let (mut w, rx) = worker();
        w.search(
            1,
            "a",
            Arc::new(AtomicBool::new(false)),
            SortKey::Name,
            false,
        );
        let _ = final_hits(&rx);
        assert!(w.local_cache.is_some());
        w.search(
            2,
            "alpha",
            Arc::new(AtomicBool::new(false)),
            SortKey::Name,
            false,
        );
        let index = w.index.clone().unwrap();
        let Some(Hits::Some(ids)) = final_hits(&rx) else {
            panic!("no hits")
        };
        let names: Vec<_> = ids.iter().map(|&id| index.name(id).to_vec()).collect();
        assert_eq!(names, vec![b"alpha.txt".to_vec(), b"Alphabet".to_vec()]);
        assert_eq!(w.local_cache.as_ref().unwrap().hits.len(), 2);
    }

    #[test]
    fn cancelled_search_sends_nothing() {
        let (mut w, rx) = worker();
        w.search(
            1,
            "a",
            Arc::new(AtomicBool::new(true)),
            SortKey::Name,
            false,
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn only_one_service_probe_runs_at_a_time() {
        let slot = AtomicBool::new(false);
        assert!(claim_probe(&slot), "the first look takes the slot");
        // A look that finds the service still missing (for example after a
        // change in Settings) must not start a second probe thread.
        assert!(!claim_probe(&slot));
        assert!(!claim_probe(&slot));
        slot.store(false, Ordering::Release); // the probe ended
        assert!(claim_probe(&slot));
    }

    #[test]
    fn bad_query_reports_error() {
        let (mut w, rx) = worker();
        w.search(
            7,
            "\"open",
            Arc::new(AtomicBool::new(false)),
            SortKey::Name,
            false,
        );
        match rx.try_recv() {
            Ok(Event::QueryError { generation: 7, .. }) => {}
            _ => panic!("expected a query error"),
        }
    }

    /// An `Unauthorized` answer to the status request is its own state: the
    /// service runs but refuses this account. On the base commit it was
    /// treated exactly like "no service".
    #[test]
    fn an_unauthorized_status_means_refused_not_missing() {
        let refused = ferrow_ipc::server_error(
            ferrow_ipc::ErrorCode::Unauthorized,
            "the system service answers SYSTEM and administrators",
        );
        assert_eq!(service_gap(&refused), ServiceGap::Refused);
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert_eq!(service_gap(&denied), ServiceGap::Refused);
    }

    #[test]
    fn nothing_answering_means_not_running() {
        for kind in [
            std::io::ErrorKind::NotFound,
            std::io::ErrorKind::ConnectionRefused,
            std::io::ErrorKind::TimedOut,
            std::io::ErrorKind::BrokenPipe,
        ] {
            assert_eq!(
                service_gap(&std::io::Error::from(kind)),
                ServiceGap::NotRunning
            );
        }
        // A server error that is not about access is not a refusal.
        let busy = ferrow_ipc::server_error(ferrow_ipc::ErrorCode::Internal, "busy");
        assert_eq!(service_gap(&busy), ServiceGap::NotRunning);
    }

    #[test]
    fn failed_service_calls_are_told_apart() {
        let unauthorized = ferrow_ipc::server_error(ferrow_ipc::ErrorCode::Unauthorized, "no");
        assert_eq!(remote_failure(&unauthorized), RemoteFailure::Revoked);
        let sort =
            ferrow_ipc::server_error(ferrow_ipc::ErrorCode::BadRequest, "column unavailable");
        assert_eq!(remote_failure(&sort), RemoteFailure::SortUnavailable);
        let query = ferrow_ipc::server_error(ferrow_ipc::ErrorCode::BadRequest, "bad regex");
        assert_eq!(remote_failure(&query), RemoteFailure::QueryRefused);
        for kind in [
            std::io::ErrorKind::BrokenPipe,
            std::io::ErrorKind::TimedOut,
            std::io::ErrorKind::UnexpectedEof,
        ] {
            assert_eq!(
                remote_failure(&std::io::Error::from(kind)),
                RemoteFailure::Lost
            );
        }
    }

    /// Access taken away while the app runs (an `Unauthorized` answer to a
    /// search): the app must see a refused account, not a "Check the search
    /// text" error, and fall back to its own index like after a refused
    /// connect. On the base commit this was a search-text error.
    #[test]
    fn a_service_that_starts_refusing_mid_session_is_a_refused_gap() {
        let (mut w, rx) = worker();
        let err = ferrow_ipc::server_error(ferrow_ipc::ErrorCode::Unauthorized, "not allowed");
        assert_eq!(remote_failure(&err), RemoteFailure::Revoked);
        w.remote_failed(err);
        let events: Vec<Event> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(
            matches!(events.first(), Some(Event::ServiceLost { .. })),
            "the UI learns the service is gone first"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::ServiceGap(ServiceGap::Refused))),
            "then that the account is refused"
        );
        assert!(
            !events.iter().any(|e| matches!(e, Event::QueryError { .. })),
            "never as a search-text error"
        );
        assert_eq!(w.gap, Some(ServiceGap::Refused));
        assert!(w.remote.is_none());
    }

    #[test]
    fn a_lost_service_is_not_a_refusal() {
        let (mut w, rx) = worker();
        w.remote_failed(std::io::Error::from(std::io::ErrorKind::BrokenPipe));
        let events: Vec<Event> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(matches!(events.first(), Some(Event::ServiceLost { .. })));
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, Event::ServiceGap(ServiceGap::Refused)))
        );
        assert_eq!(w.gap, Some(ServiceGap::NotRunning));
    }

    /// The scan's progress ticker stops with the scan, also when the scan
    /// thread panics.
    #[test]
    fn the_progress_ticker_stops_when_the_scan_panics() {
        let done = Arc::new(AtomicBool::new(false));
        let flag = done.clone();
        let result = std::panic::catch_unwind(move || {
            let _stop = StopOnDrop(flag);
            panic!("the walk failed");
        });
        assert!(result.is_err());
        assert!(done.load(Ordering::Acquire));
        // And normally: dropping the guard raises it.
        let done = Arc::new(AtomicBool::new(false));
        drop(StopOnDrop(done.clone()));
        assert!(done.load(Ordering::Acquire));
    }

    #[test]
    fn remote_sort_pending_wakes_with_sort_ready_once_prepared() {
        let name = format!("ferrow-remote-sort-wake-{}", std::process::id());
        let endpoint = ferrow_ipc::Endpoint::named(&name);
        let listener = ferrow_ipc::Listener::bind(&endpoint).unwrap();
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let polls_srv = polls.clone();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let _ = ferrow_ipc::serve_cancellable(stream, move |_ctx, req| match req {
                ferrow_ipc::Request::Page { .. } => {
                    let n = polls_srv.fetch_add(1, Ordering::Relaxed);
                    vec![ferrow_ipc::Response::Rows {
                        rows: Vec::new(),
                        columns: 3,
                        sort_pending: n == 0,
                        more: false,
                    }]
                }
                _ => vec![ferrow_ipc::Response::Count { n: 0 }],
            });
        });

        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ev_tx, _ev_rx) = mpsc::channel();
        let mut w = Worker::new(ev_tx, || {}).with_commands(cmd_tx);
        // Connect dummy client so Remote exists, pointing at the mock endpoint.
        let dummy_ep = ferrow_ipc::Endpoint::named(&format!(
            "ferrow-remote-sort-dummy-{}",
            std::process::id()
        ));
        let dummy_listener = ferrow_ipc::Listener::bind(&dummy_ep).unwrap();
        let dummy_srv = std::thread::spawn(move || {
            let (mut s, _) = dummy_listener.accept().unwrap();
            let _ = ferrow_ipc::server_handshake(&mut s);
            s
        });
        let client = ferrow_ipc::Client::connect(&dummy_ep).unwrap();
        let _keep = dummy_srv.join().unwrap();
        w.remote = Some(Remote {
            endpoint,
            client,
            current: None,
        });

        w.notify_when_remote_sorted(SortKey::Modified);
        let cmd = cmd_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("expected SortReady wake");
        assert!(matches!(cmd, Command::Forward(Event::SortReady)));
        assert!(polls.load(Ordering::Relaxed) >= 2);
        drop(w);
        let _ = server.join();
    }
}
