//! The main window: search box, virtual result list, status bar.
// The custom title row (caption buttons, app mark) is Windows-only.
#![cfg_attr(not(windows), allow(dead_code))]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use eframe::egui::{
    self, Align2, Color32, CornerRadius, CursorIcon, FontFamily, FontId, Key, Modifiers, Pos2,
    Rect, Sense, Shape, Stroke, StrokeKind, pos2, text::LayoutJob, vec2,
};
use ferrow_index::{Index, flags};

use crate::engine::{Engine, Event, Hits, ServiceGap};
use crate::logo::TitleLogo;
use crate::settings::{ColumnId, Settings};

#[path = "columns.rs"]
mod columns;

#[path = "settings_page.rs"]
mod settings_page;

#[path = "fit.rs"]
mod fit;

#[path = "screens.rs"]
mod screens;

/// Headless screenshots of the real app (see docs/gui-screenshots.md).
#[cfg(all(test, feature = "screenshots"))]
#[path = "screenshots.rs"]
mod screenshots;
use crate::platform;
use crate::theme::{self, Palette};

const ROW_HEIGHT: f32 = 32.0;
const HEADER_HEIGHT: f32 = 32.0;
const SCROLLBAR_WIDTH: f32 = 12.0;
/// Title row height; matches the Windows 11 tall title bar.
const TITLE_HEIGHT: f32 = 40.0;
/// Settings (gear) button in the title row.
const GEAR_WIDTH: f32 = 40.0;
/// Room for the system minimise / maximise / close buttons.
/// Width of one caption button (Windows 11 metrics).
const CAPTION_BUTTON_WIDTH: f32 = 46.0;
const CAPTION_BUTTONS_WIDTH: f32 = CAPTION_BUTTON_WIDTH * 3.0;
const STATUS_HEIGHT: f32 = 28.0;
/// One notice bar above the list (service lost, search text error).
const NOTICE_HEIGHT: f32 = 28.0;
/// Gap between stacked notice bars and the list.
const NOTICE_GAP: f32 = 4.0;
/// Placeholder for egui's in-process clipboard; never reaches the system
/// clipboard. egui-winit (built without its clipboard feature, see
/// Cargo.toml) turns Ctrl+V and Shift+Insert into a paste event only while
/// its in-process clipboard holds text, so the app primes it once and
/// [`paste_from_system`] swaps in the real clipboard text.
const PASTE_PRIMER: &str = "\u{0}ferrow-paste";

enum State {
    Loading,
    NoIndex,
    Scanning(String),
    Failed(String),
    Ready,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Results,
    Settings,
}

/// Why the Ferrow service is not answering this app.
enum ServiceProblem {
    /// It runs, but does not allow this account.
    Refused,
    /// It answered before and stopped; the text is the raw cause.
    Lost(String),
}

/// How far the running scan is (from the engine, at most twice a second).
#[derive(Clone, Default)]
struct ScanInfo {
    entries: u64,
    location: String,
    elapsed: Duration,
}

/// Which folder list a folder dialog adds to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PickTarget {
    Root,
    Exclude,
}

pub struct FerrowApp {
    engine: Engine,
    state: State,
    index: Option<Arc<Index>>,
    index_source: String,
    load_time: Duration,
    query: String,
    sent_query: Option<String>,
    shown_generation: u64,
    hits: Option<Hits>,
    complete: bool,
    search_time: Duration,
    query_error: Option<(String, std::ops::Range<usize>)>,
    /// Top visible row, fractional for smooth scrolling.
    scroll: f64,
    selected: Option<usize>,
    /// Keep the selection in view after keyboard moves.
    follow_selection: bool,
    palette: Palette,
    backdrop: bool,
    dark: bool,
    accent: Option<[u8; 3]>,
    focus_search: bool,
    /// [`PASTE_PRIMER`] has been handed to egui's in-process clipboard.
    paste_primed: bool,
    title_logo: TitleLogo,
    /// Running inside a Remote Desktop session.
    remote: bool,
    page: Page,
    settings: Settings,
    folder_pick: Option<(PickTarget, std::sync::mpsc::Receiver<Option<PathBuf>>)>,
    /// Set while a rebuild runs; search keeps using the old index.
    scan_status: Option<String>,
    settings_error: Option<String>,
    /// Drives for the "Add drive" menu, loaded off the UI thread.
    drives: Option<Vec<platform::DriveInfo>>,
    drives_rx: Option<std::sync::mpsc::Receiver<Vec<platform::DriveInfo>>>,
    /// Text of the "Add network location" field while it is open.
    network_input: Option<String>,
    /// The on-start automatic rebuild already ran in this session.
    auto_started: bool,
    /// Shown columns need metadata the loaded index does not have.
    columns_need_rebuild: bool,
    /// The chosen sort is still being prepared (results in name order).
    sort_pending: bool,
    /// The index has no data for the chosen sort column.
    sort_unavailable: bool,
    /// Settings → Updates.
    updater: crate::update::Updater,
    /// Settings → Service access.
    access: crate::access::Access,
    /// Settings → Service health.
    service_health: crate::service::ServiceHealth,
    /// Set while the Ferrow service answers searches: its entry count.
    pub(crate) service_entries: Option<u64>,
    /// Why the service is not used (refused account, lost); `None` when it
    /// is simply not installed or not running.
    service_problem: Option<ServiceProblem>,
    /// Progress of the running scan, once the first report arrived.
    scan_info: Option<ScanInfo>,
    /// The service was lost and this app has no index of its own to fall
    /// back on (yet): the last results stay on screen until the service is
    /// back or the user builds an index.
    no_own_index: bool,
    /// While `no_own_index` holds: why the service is still not usable, as
    /// the probe reports it (refused account / not running). The problem
    /// itself stays "lost" so the kept rows never sit under no problem.
    gap_cause: Option<ServiceGap>,
    /// A page asks Settings to scroll to a section (for example "Service
    /// access"); Settings takes it when it is drawn.
    pub(crate) settings_scroll_to: Option<&'static str>,
    /// Fitted folder and name texts of the visible rows.
    fit_cache: fit::FitCache,
    /// Bumped when the rows' ids may refer to something else.
    fit_epoch: u64,
    /// The search syntax popup is open.
    syntax_open: bool,
    /// Re-run the query for a live change without jumping to the top.
    refreshing: bool,
    /// The service changed while the window was hidden or minimized: search
    /// again once it is shown (a hidden window never re-searches).
    live_change_pending: bool,
}

impl FerrowApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Result<FerrowApp, String> {
        let ctx = cc.egui_ctx.clone();
        theme::install_fonts(&ctx)?;
        let settings = Settings::load();
        let accent = platform::accent_color();
        let (dark, palette) = Self::apply_look(&ctx, &settings, accent);
        let backdrop = platform::apply_backdrop(cc, dark);
        let frame_wake = ctx.clone();
        platform::install_frame(cc, dark, move || frame_wake.request_repaint());
        let wake = ctx.clone();
        let engine = Engine::start(move || wake.request_repaint());
        // Setup asks running copies to close before it replaces files.
        let closer = ctx.clone();
        platform::sync_start_at_sign_in(settings.windows.start_at_sign_in);
        platform::set_global_hotkey(settings.windows.hotkey);
        platform::listen_for_setup_exit(move || {
            // An update restarts the app: if it is in the tray now, the
            // updated copy starts there too.
            platform::remember_tray_for_update();
            // The window may be hidden in the tray, where it would not
            // process a close request: quit directly there.
            platform::quit_from_tray();
            closer.send_viewport_cmd(egui::ViewportCommand::Close);
            closer.request_repaint();
        });
        platform::listen_for_activation(platform::show_from_tray);
        let mut app = Self::assemble(
            engine,
            settings,
            palette,
            backdrop,
            dark,
            accent,
            platform::is_remote_session(),
        );
        if app.settings.windows.windows_search {
            app.sync_windows_search();
        }
        Ok(app)
    }

    /// Theme choice, palette and egui style for `settings`; returns whether
    /// the theme is dark and the palette. Shared by the real start and the
    /// screenshot harness so both draw with the same look.
    fn apply_look(
        ctx: &egui::Context,
        settings: &Settings,
        accent: Option<[u8; 3]>,
    ) -> (bool, Palette) {
        settings_page::apply_theme_choice(ctx, settings.theme);
        let dark = ctx.theme() == egui::Theme::Dark;
        let palette = Palette::new(dark, accent);
        theme::apply_style(ctx, &palette);
        (dark, palette)
    }

    /// The app in its initial state, with the parts that touch the system
    /// (engine, settings, palette, backdrop) supplied by the caller.
    fn assemble(
        engine: Engine,
        settings: Settings,
        palette: Palette,
        backdrop: bool,
        dark: bool,
        accent: Option<[u8; 3]>,
        remote: bool,
    ) -> FerrowApp {
        FerrowApp {
            engine,
            state: State::Loading,
            index: None,
            index_source: String::new(),
            load_time: Duration::ZERO,
            query: String::new(),
            sent_query: None,
            shown_generation: 0,
            hits: None,
            complete: true,
            search_time: Duration::ZERO,
            query_error: None,
            scroll: 0.0,
            selected: None,
            follow_selection: false,
            palette,
            backdrop,
            dark,
            accent,
            focus_search: true,
            paste_primed: false,
            title_logo: TitleLogo::new(),
            remote,
            page: Page::Results,
            settings,
            folder_pick: None,
            scan_status: None,
            settings_error: None,
            drives: None,
            drives_rx: None,
            network_input: None,
            auto_started: false,
            columns_need_rebuild: false,
            sort_pending: false,
            sort_unavailable: false,
            updater: crate::update::Updater::new(),
            access: crate::access::Access::new(),
            service_health: crate::service::ServiceHealth::new(),
            service_entries: None,
            service_problem: None,
            scan_info: None,
            no_own_index: false,
            gap_cause: None,
            settings_scroll_to: None,
            fit_cache: fit::FitCache::default(),
            fit_epoch: 0,
            syntax_open: false,
            refreshing: false,
            live_change_pending: false,
        }
    }

    pub(super) fn sync_windows_search(&mut self) {
        let Some(index_path) = crate::engine::default_index_path() else {
            return;
        };
        let Some(data_dir) = index_path.parent().map(std::path::Path::to_path_buf) else {
            return;
        };
        let enabled = self.settings.windows.windows_search;
        if let Err(err) = ferrow_winsearch::sync_state(&data_dir, enabled) {
            self.settings_error = Some(err);
        }
    }

    fn drain_events(&mut self) {
        while let Some(event) = self.engine.poll() {
            // Rows (ids) may change meaning with every event but these.
            if !matches!(
                event,
                Event::ScanProgress { .. } | Event::ServiceGap(_) | Event::IndexChanged
            ) {
                self.fit_epoch += 1;
            }
            match event {
                Event::Loaded {
                    index,
                    elapsed,
                    source,
                } => {
                    let present = index.columns_present();
                    self.columns_need_rebuild = !present.contains(self.settings.index_columns());
                    let data_dir = crate::engine::default_index_path()
                        .and_then(|p| p.parent().map(std::path::Path::to_path_buf));
                    ferrow_winsearch::on_index_loaded(
                        data_dir.as_deref(),
                        index.clone(),
                        self.settings.windows.windows_search,
                    );
                    self.index = Some(index);
                    // Result ids belong to the index they came from; the
                    // re-run below fills the list again.
                    self.hits = None;
                    self.scan_status = None;
                    self.scan_info = None;
                    self.no_own_index = false;
                    self.gap_cause = None;
                    self.load_time = elapsed;
                    self.index_source = source;
                    self.state = State::Ready;
                    self.sent_query = None; // re-run the current query
                }
                Event::NoIndex => {
                    if matches!(self.service_problem, Some(ServiceProblem::Lost(_)))
                        && self.hits.is_some()
                    {
                        // A service-only user whose service restarts: the
                        // rows stay, the notice bar says there is no own
                        // index yet. The first-start page is for people who
                        // never had results.
                        self.no_own_index = true;
                    } else {
                        self.state = State::NoIndex;
                    }
                }
                Event::ServiceGap(gap) if self.no_own_index => {
                    // Rows from the lost service are on screen: whatever the
                    // probe finds, they stay under the "last results" notice;
                    // the cause only changes what the chip says.
                    self.gap_cause = Some(gap);
                }
                Event::ServiceGap(gap) => match gap {
                    ServiceGap::Refused => self.service_problem = Some(ServiceProblem::Refused),
                    // A lost service stays "lost" until it answers again.
                    ServiceGap::NotRunning => {
                        if matches!(self.service_problem, Some(ServiceProblem::Refused)) {
                            self.service_problem = None;
                        }
                    }
                },
                Event::ServiceLost { error } => {
                    // The engine continues with the app's own index. The
                    // rows on screen stay (they carry their own small
                    // index) until the new index is loaded; the notice bar
                    // says what happened.
                    self.service_entries = None;
                    self.service_problem = Some(ServiceProblem::Lost(error));
                    self.scan_status = None;
                    self.scan_info = None;
                }
                Event::ScanProgress {
                    entries,
                    location,
                    elapsed,
                } => {
                    if self.scan_status.is_some() {
                        self.scan_info = Some(ScanInfo {
                            entries,
                            location,
                            elapsed,
                        });
                    }
                }
                Event::Remote { entries, report } => {
                    let first = self.service_entries.is_none();
                    self.service_problem = None;
                    self.no_own_index = false;
                    self.gap_cause = None;
                    self.service_entries = Some(entries);
                    self.index_source = format!("Ferrow service: {report}");
                    if first {
                        let data_dir = crate::engine::default_index_path()
                            .and_then(|p| p.parent().map(std::path::Path::to_path_buf));
                        ferrow_winsearch::on_service_connected(
                            data_dir.as_deref(),
                            self.settings.windows.windows_search,
                        );
                        // The service's index covers every drive and stays
                        // current: no local index or rebuilds needed.
                        self.index = Some(Arc::new(ferrow_index::IndexBuilder::new().freeze()));
                        // Results from the app's own index (when the service
                        // came up after the app) point into the index just
                        // dropped: reading them would go out of bounds.
                        self.hits = None;
                        self.scan_status = None;
                        self.columns_need_rebuild = false;
                        self.state = State::Ready;
                        self.sent_query = None;
                    }
                }
                Event::IndexChanged => {
                    // A live change: search again, keeping the view.
                    if self.service_entries.is_some() {
                        self.live_change_pending = true;
                    }
                }
                Event::Failed(msg) => {
                    self.scan_status = None;
                    self.scan_info = None;
                    if self.service_entries.take().is_some() {
                        // The engine falls back to the app's own index.
                        self.index = None;
                        self.hits = None;
                    }
                    if self.index.is_some() {
                        // Keep searching the current index; report the error.
                        self.settings_error = Some(msg);
                    } else {
                        self.state = State::Failed(msg);
                    }
                }
                Event::Scanning(msg) => {
                    self.scan_info = Some(ScanInfo::default());
                    if self.index.is_none() {
                        self.state = State::Scanning(msg.clone());
                    }
                    self.scan_status = Some(msg);
                }
                Event::SortReady => {
                    // The background sort order is ready: search again.
                    self.sent_query = None;
                }
                Event::Results {
                    generation,
                    hits,
                    complete,
                    elapsed,
                    sort_pending,
                    sort_unavailable,
                } => {
                    if generation < self.shown_generation {
                        continue;
                    }
                    self.sort_pending = sort_pending;
                    self.sort_unavailable = sort_unavailable;
                    if generation > self.shown_generation {
                        if self.refreshing {
                            // The same query after a live change: keep
                            // the scroll position and selection.
                            self.refreshing = false;
                        } else {
                            // A new query: start at the top.
                            self.scroll = 0.0;
                            self.selected = None;
                        }
                    }
                    self.shown_generation = generation;
                    self.hits = Some(hits);
                    self.complete = complete;
                    self.search_time = elapsed;
                    self.query_error = None;
                }
                Event::QueryError {
                    generation,
                    message,
                    span,
                } => {
                    if generation >= self.shown_generation {
                        self.shown_generation = generation;
                        self.query_error = Some((message, span));
                    }
                }
            }
        }
    }

    /// Automatic rebuilds, when the user turned them on. A due rebuild is
    /// scheduled with one delayed repaint, never with a polling timer.
    fn auto_rebuild(&mut self, ctx: &egui::Context) {
        use crate::settings::AutoRebuild;
        if !matches!(self.state, State::Ready | State::NoIndex)
            || self.scan_status.is_some()
            || !self.settings.has_locations()
        {
            return;
        }
        match self.settings.auto_rebuild {
            AutoRebuild::Never => {}
            AutoRebuild::OnStart => {
                if !self.auto_started {
                    self.auto_started = true;
                    self.rebuild_index();
                }
            }
            every => {
                let Some(interval) = every.interval_secs() else {
                    return;
                };
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let due = self.settings.last_rebuild.map_or(now, |t| t + interval);
                if now >= due {
                    self.rebuild_index();
                } else {
                    ctx.request_repaint_after(Duration::from_secs(due - now));
                }
            }
        }
    }

    fn sync_theme(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        let dark = ctx.theme() == egui::Theme::Dark;
        if dark != self.dark {
            self.dark = dark;
            self.palette = Palette::new(dark, self.accent);
            theme::apply_style(ctx, &self.palette);
            platform::set_frame_theme(frame, dark);
        }
    }

    fn row_count(&self) -> usize {
        match (&self.hits, &self.index) {
            (Some(h), Some(i)) => h.len(i),
            _ => 0,
        }
    }

    /// Entries in the index being searched (the service's or the app's).
    fn object_count(&self, index: &Index) -> usize {
        self.service_entries.map_or(index.len(), |n| n as usize)
    }

    fn path_of_row(&self, row: usize) -> Option<PathBuf> {
        let hits = self.hits.as_ref()?;
        let index = hits.own_index().or_else(|| self.index.clone())?;
        let index = &index;
        let id = hits.get(index, row)?;
        Some(index.path(id))
    }

    fn open_selected(&self, reveal: bool) {
        if let Some(path) = self.selected.and_then(|r| self.path_of_row(r)) {
            if reveal {
                platform::reveal(&path);
            } else {
                platform::open(&path);
            }
        }
    }

    fn copy_selected(&self, name_only: bool) {
        let Some(path) = self.selected.and_then(|r| self.path_of_row(r)) else {
            return;
        };
        let text = if name_only {
            path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string())
        } else {
            path.display().to_string()
        };
        platform::copy_text(&text);
    }

    fn handle_keys(&mut self, ctx: &egui::Context, visible_rows: usize) {
        let rows = self.row_count();
        let mut moved = None::<i64>;
        ctx.input_mut(|i| {
            let page = visible_rows.max(1) as i64;
            if i.consume_key(Modifiers::NONE, Key::ArrowDown) {
                moved = Some(1);
            }
            if i.consume_key(Modifiers::NONE, Key::ArrowUp) {
                moved = Some(-1);
            }
            if i.consume_key(Modifiers::NONE, Key::PageDown) {
                moved = Some(page);
            }
            if i.consume_key(Modifiers::NONE, Key::PageUp) {
                moved = Some(-page);
            }
            if i.consume_key(Modifiers::CTRL, Key::Home) {
                moved = Some(i64::MIN);
            }
            if i.consume_key(Modifiers::CTRL, Key::End) {
                moved = Some(i64::MAX);
            }
        });
        if let Some(delta) = moved
            && rows > 0
        {
            let current = self.selected.map(|s| s as i64).unwrap_or(-1);
            let target = match delta {
                i64::MIN => 0,
                i64::MAX => rows as i64 - 1,
                d => (current.saturating_add(d)).clamp(0, rows as i64 - 1),
            };
            self.selected = Some(target as usize);
            self.follow_selection = true;
        }
        let (enter, ctrl_enter, copy_path, escape) = ctx.input_mut(|i| {
            (
                i.consume_key(Modifiers::NONE, Key::Enter),
                i.consume_key(Modifiers::CTRL, Key::Enter),
                i.consume_key(Modifiers::CTRL | Modifiers::SHIFT, Key::C),
                i.consume_key(Modifiers::NONE, Key::Escape),
            )
        });
        if enter {
            self.open_selected(false);
        }
        if ctrl_enter {
            self.open_selected(true);
        }
        if copy_path {
            self.copy_selected(false);
        }
        if escape {
            self.query.clear();
            self.focus_search = true;
        }
    }

    // ---------------------------------------------------------------
    // Drawing

    fn search_box(&mut self, ui: &mut egui::Ui, rect: Rect) {
        let p = self.palette;
        let id = egui::Id::unique("search");
        let focused = ui.memory(|m| m.has_focus(id));
        let hovered = ui.rect_contains_pointer(rect);
        let fill = if focused {
            if p.dark {
                Color32::from_rgba_unmultiplied(0x1E, 0x1E, 0x1E, 0xB3)
            } else {
                Color32::WHITE
            }
        } else if hovered {
            p.control_hover
        } else {
            p.control
        };
        let painter = ui.painter();
        painter.rect(
            rect,
            CornerRadius::same(6),
            fill,
            Stroke::new(1.0, p.control_stroke),
            StrokeKind::Inside,
        );
        // Fluent focus: a 2 px accent underline inside the rounded box.
        if focused {
            let underline = Rect::from_min_max(
                pos2(rect.left() + 1.0, rect.bottom() - 2.0),
                pos2(rect.right() - 1.0, rect.bottom()),
            );
            painter.rect_filled(
                underline,
                CornerRadius {
                    nw: 0,
                    ne: 0,
                    sw: 6,
                    se: 6,
                },
                p.accent_text,
            );
        }
        icon_search(
            painter,
            pos2(rect.left() + 20.0, rect.center().y),
            p.text_secondary,
        );

        let clear_w = if self.query.is_empty() { 0.0 } else { 32.0 };
        let help_w = 30.0;
        let text_rect = Rect::from_min_max(
            pos2(rect.left() + 40.0, rect.top()),
            pos2(rect.right() - 12.0 - clear_w - help_w, rect.bottom()),
        );
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(text_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        // The search box takes the first line of a paste (the event already
        // carries the system clipboard; see `paste_from_system`).
        if focused {
            let pasted = ui.input_mut(|i| {
                let mut pasted = None;
                i.events.retain(|e| match e {
                    egui::Event::Paste(text) => {
                        pasted = Some(text.lines().next().unwrap_or("").to_owned());
                        false
                    }
                    _ => true,
                });
                pasted
            });
            if let Some(line) = pasted {
                insert_at_cursor(ui.ctx(), id, &mut self.query, &line);
            }
        }
        let edit = egui::TextEdit::singleline(&mut self.query)
            .id(id)
            .frame(egui::Frame::NONE)
            .hint_text(egui::RichText::new("Search files and folders").color(p.text_tertiary))
            .font(FontId::proportional(15.0))
            .text_color(p.text)
            .desired_width(text_rect.width())
            .align(Align2::LEFT_CENTER);
        let output = edit.show(&mut child);
        let response = output.response.clone();
        // Red wavy underline under the part of the query that does not parse.
        if let Some((_, span)) = &self.query_error
            && span.start < self.query.len()
        {
            let to_char = |b: usize| self.query[..b.min(self.query.len())].chars().count();
            let a = output
                .galley
                .pos_from_cursor(egui::text::CCursor::new(to_char(span.start)));
            let b = output
                .galley
                .pos_from_cursor(egui::text::CCursor::new(to_char(
                    span.end.max(span.start + 1),
                )));
            let x0 = output.galley_pos.x + a.min.x;
            let x1 = (output.galley_pos.x + b.min.x).max(x0 + 6.0);
            let y = output.galley_pos.y + a.max.y + 1.0;
            let red = Color32::from_rgb(0xE8, 0x5A, 0x4F);
            let mut pts = Vec::new();
            let mut x = x0;
            let mut up = true;
            while x <= x1 {
                pts.push(pos2(x, if up { y } else { y + 2.0 }));
                x += 2.0;
                up = !up;
            }
            ui.painter().add(Shape::line(pts, Stroke::new(1.0, red)));
        }
        // Syntax help.
        let hc = pos2(
            rect.right() - 12.0 - clear_w - help_w / 2.0,
            rect.center().y,
        );
        let hr = Rect::from_center_size(hc, vec2(26.0, 26.0));
        let help = ui.interact(hr, egui::Id::unique("syntax-help"), Sense::click());
        if help.hovered() {
            ui.painter()
                .rect_filled(hr, CornerRadius::same(4), p.row_hover);
        }
        ui.painter().text(
            hc,
            Align2::CENTER_CENTER,
            "?",
            FontId::new(14.0, FontFamily::Name(theme::SEMIBOLD.into())),
            p.text_secondary,
        );
        if help.clicked() {
            self.syntax_open = !self.syntax_open;
        }
        if self.syntax_open {
            self.syntax_help(ui, rect, hr);
        } else {
            help.on_hover_text("Search syntax");
        }
        if self.focus_search {
            response.request_focus();
            self.focus_search = false;
        }
        if clear_w > 0.0 {
            let c = pos2(rect.right() - 24.0, rect.center().y);
            let r = Rect::from_center_size(c, vec2(28.0, 26.0));
            let resp = ui.interact(r, egui::Id::unique("clear"), Sense::click());
            if resp.hovered() {
                ui.painter()
                    .rect_filled(r, CornerRadius::same(4), p.row_hover);
            }
            icon_close(ui.painter(), c, p.text_secondary);
            if resp.on_hover_cursor(CursorIcon::Default).clicked() {
                self.query.clear();
                self.focus_search = true;
            }
        }
    }

    fn results(&mut self, ui: &mut egui::Ui) {
        let p = self.palette;
        let outer = ui.available_rect_before_wrap();
        ui.allocate_rect(outer, Sense::hover());
        let painter = ui.painter_at(outer);
        painter.rect(
            outer,
            CornerRadius::same(8),
            p.card,
            Stroke::new(1.0, p.card_stroke),
            StrokeKind::Inside,
        );

        match &self.state {
            State::Ready => {}
            State::Loading => return self.placeholder(ui, outer, "Loading index…", None),
            State::Scanning(sources) => {
                let sources = sources.clone();
                return self.scanning_page(ui, outer, &sources);
            }
            State::Failed(msg) => {
                let msg = msg.clone();
                return self.placeholder(ui, outer, "Something went wrong", Some(&msg));
            }
            State::NoIndex => return self.first_start(ui, outer),
        }
        let Some(index) = self.index.clone() else {
            return;
        };

        // A search text that does not parse keeps the last results on screen,
        // dimmed (nothing moves); the message is in the bar above the list.
        let stale = self.query_error.is_some();
        let Some(hits) = self.hits.clone() else {
            if stale {
                self.placeholder(ui, outer, "Fix the search text to see results", None);
            }
            return;
        };
        // Service results carry the index of their loaded rows.
        let index = hits.own_index().unwrap_or(index);
        let rows = hits.len(&index);
        if rows == 0 && !stale {
            return self.no_results(ui, outer, &index);
        }
        if rows == 0 {
            return;
        }

        // Header.
        let inner = outer.shrink(1.0);
        let header = Rect::from_min_size(inner.min, vec2(inner.width(), HEADER_HEIGHT));
        let list = Rect::from_min_max(pos2(inner.left(), header.bottom()), inner.max);
        let content_w = list.width() - SCROLLBAR_WIDTH;
        let present = index.columns_present();
        let cols = columns::layout(self, inner.left() + 4.0, inner.left() + content_w - 2.0);
        if self.column_header(ui, header, &cols, present) {
            // A new sort order: search again, from the top.
            self.sent_query = None;
            self.scroll = 0.0;
            self.selected = None;
        }
        if self.sort_unavailable {
            let hint = if self.service_entries.is_some() {
                "The Ferrow service is still building its index; this fills in by itself. Or sort by another column."
            } else {
                "Rebuild the index in Settings to add it, or sort by another column."
            };
            return self.placeholder(
                ui,
                list,
                "This index has no data for that column",
                Some(hint),
            );
        }

        // Scrolling, in rows (f64 so millions of rows stay precise).
        let visible = (list.height() / ROW_HEIGHT).max(1.0);
        let max_scroll = (rows as f64 - visible as f64).max(0.0);
        let list_resp = ui.interact(list, egui::Id::unique("list"), Sense::click_and_drag());
        if ui.rect_contains_pointer(list) {
            // Scroll animation is off (theme.rs), so this is the raw wheel
            // delta: one repaint per notch, no animated frames.
            let dy = ui.input(|i| i.smooth_scroll_delta.y);
            if dy != 0.0 {
                self.scroll -= (dy / ROW_HEIGHT) as f64;
            }
        }
        if self.follow_selection
            && let Some(sel) = self.selected
        {
            let sel = sel as f64;
            let fully = (visible.floor() as f64).max(1.0);
            if sel < self.scroll {
                self.scroll = sel;
            } else if sel + 1.0 > self.scroll + fully {
                self.scroll = sel + 1.0 - fully;
            }
            self.follow_selection = false;
        }

        // Scrollbar.
        let track = Rect::from_min_max(
            pos2(list.right() - SCROLLBAR_WIDTH, list.top() + 4.0),
            pos2(list.right() - 2.0, list.bottom() - 4.0),
        );
        if max_scroll > 0.0 {
            let ratio = (visible as f64 / rows as f64).clamp(0.0, 1.0) as f32;
            let thumb_h = (track.height() * ratio).max(24.0);
            let travel = track.height() - thumb_h;
            let bar_resp = ui.interact(
                track,
                egui::Id::unique("scrollbar"),
                Sense::click_and_drag(),
            );
            if bar_resp.dragged() {
                self.scroll += (bar_resp.drag_delta().y / travel.max(1.0)) as f64 * max_scroll;
            } else if bar_resp.clicked()
                && let Some(pos) = bar_resp.interact_pointer_pos()
            {
                let t = ((pos.y - track.top() - thumb_h / 2.0) / travel.max(1.0)).clamp(0.0, 1.0);
                self.scroll = t as f64 * max_scroll;
            }
            self.scroll = self.scroll.clamp(0.0, max_scroll);
            let t = (self.scroll / max_scroll) as f32;
            let active = bar_resp.hovered() || bar_resp.dragged();
            let width = if active { 6.0 } else { 3.0 };
            let thumb = Rect::from_min_size(
                pos2(track.right() - width - 1.0, track.top() + travel * t),
                vec2(width, thumb_h),
            );
            painter.rect_filled(
                thumb,
                CornerRadius::same(3),
                if active {
                    p.text_secondary
                } else {
                    p.text_tertiary
                },
            );
        } else {
            self.scroll = 0.0;
        }

        // Rows.
        let first = self.scroll.floor() as usize;
        let offset = ((self.scroll - first as f64) as f32) * ROW_HEIGHT;
        let count = (visible.ceil() as usize + 1).min(rows.saturating_sub(first));
        let row_painter = ui.painter_at(list);
        let hover_pos = ui
            .input(|i| i.pointer.hover_pos())
            .filter(|p| list.contains(*p) && p.x < track.left());
        let parsed = ferrow_query::Query::parse(&self.query).ok();
        let name_font = FontId::proportional(14.0);
        let sub_font = FontId::proportional(13.0);
        // Last results while the search text does not parse: text at about
        // half strength, nothing else changes.
        let fade = |c: Color32| if stale { c.gamma_multiply(0.5) } else { c };
        let (name_c, hl_c, sub_c) = (fade(p.text), fade(p.accent_text), fade(p.text_secondary));
        // Fitted folder and name texts are cached per visible row and column
        // width, so a repaint (scroll, hover) costs one lookup per row.
        let width_of = |id: ColumnId, inset: f32| {
            cols.iter()
                .find(|c| c.id == id)
                .map_or(0.0, |c| (c.right - c.left - inset).max(0.0))
        };
        // The cache hands back the whole-pixel widths it is keyed on; text is
        // fitted to those, never to the fractional width.
        let (folder_w, name_w) = self.fit_cache.begin(
            self.fit_epoch,
            width_of(ColumnId::Folder, 16.0),
            width_of(ColumnId::Name, 40.0),
        );
        let ctx = ui.ctx().clone();
        let measure = |font: &FontId, text: &str| {
            ctx.fonts_mut(|f| {
                f.layout_no_wrap(text.to_owned(), font.clone(), Color32::WHITE)
                    .size()
                    .x
            })
        };
        let mut clicked_row = None;
        for i in 0..count {
            let row = first + i;
            let Some(id) = hits.get(&index, row) else {
                // A service row not loaded yet: ask for its page; the
                // reply repaints.
                if let Some(generation) = hits.remote_generation() {
                    self.engine.fetch_rows(generation, row);
                    continue;
                }
                break;
            };
            let top = list.top() + i as f32 * ROW_HEIGHT - offset;
            let rect = Rect::from_min_size(
                pos2(list.left() + 4.0, top + 2.0),
                vec2(content_w - 6.0, ROW_HEIGHT - 4.0),
            );
            let is_sel = self.selected == Some(row);
            let is_hover = hover_pos.is_some_and(|h| h.y >= top && h.y < top + ROW_HEIGHT);
            if is_sel {
                row_painter.rect_filled(rect, CornerRadius::same(4), p.row_selected);
                // WinUI list selection pill.
                let pill = Rect::from_center_size(
                    pos2(rect.left() + 1.5, rect.center().y),
                    vec2(3.0, 16.0),
                );
                row_painter.rect_filled(pill, CornerRadius::same(2), p.accent_text);
            } else if is_hover && !self.remote {
                // No hover fills over RDP: each hover change is a repaint.
                row_painter.rect_filled(rect, CornerRadius::same(4), p.row_hover);
            }
            if is_hover {
                clicked_row = Some(row);
            }
            let cy = rect.center().y;
            let is_dir = index.flags(id) & flags::DIR != 0;
            let name = String::from_utf8_lossy(index.name(id));
            let needs_meta = cols.iter().any(|c| {
                matches!(
                    c.id,
                    ColumnId::Size
                        | ColumnId::Modified
                        | ColumnId::Created
                        | ColumnId::Accessed
                        | ColumnId::Attributes
                )
            });
            let meta = if needs_meta {
                index.metadata(id)
            } else {
                Default::default()
            };
            for col in &cols {
                let clip = Rect::from_min_max(
                    pos2(col.left + 8.0, rect.top()),
                    pos2(col.right - 8.0, rect.bottom()),
                );
                match col.id {
                    ColumnId::Name => {
                        let icon_c = pos2(col.left + 16.0, cy);
                        if is_dir {
                            icon_folder(&row_painter, icon_c, &p);
                        } else {
                            icon_file(&row_painter, icon_c, &p);
                        }
                        let name_clip = Rect::from_min_max(
                            pos2(col.left + 32.0, rect.top()),
                            pos2(col.right - 8.0, rect.bottom()),
                        );
                        // Highlight with the engine's own match ranges, so
                        // wildcards, phrases and `case:` highlight exactly
                        // what matched. Ranges are byte offsets into the raw
                        // name, so only use them when it is shown unchanged.
                        let ranges = match (&parsed, &name) {
                            (Some(q), std::borrow::Cow::Borrowed(_)) => {
                                ferrow_query::highlight_ranges(q, index.name(id))
                            }
                            _ => Vec::new(),
                        };
                        let layout =
                            |ui: &egui::Ui, text: &str, ranges: &[std::ops::Range<usize>]| {
                                let mut job =
                                    highlighted(text, ranges, name_font.clone(), name_c, hl_c);
                                job.wrap.max_width = name_clip.width();
                                job.wrap.overflow_character = Some('…');
                                job.wrap.break_anywhere = true;
                                ui.ctx().fonts_mut(|f| f.layout_job(job))
                            };
                        let mut galley = layout(ui, &name, &ranges);
                        if galley.elided {
                            // Too long: cut in the middle so the extension
                            // (and the end of the name) stays visible.
                            // The first match stays visible, whole.
                            let first = ranges.iter().min_by_key(|r| r.start).cloned();
                            let fitted = self.fit_cache.name(id, || {
                                fit::fit_name(&name, name_w, &|t| measure(&name_font, t), first)
                            });
                            if let Some(fitted) = fitted {
                                let ranges = fit::remap_ranges(&ranges, &fitted);
                                galley = layout(ui, &fitted.text, &ranges);
                            }
                        }
                        row_painter.with_clip_rect(name_clip).galley(
                            pos2(name_clip.left(), cy - galley.size().y / 2.0),
                            galley,
                            name_c,
                        );
                    }
                    ColumnId::Folder => {
                        let parent = index.parent(id);
                        let folder = if parent == ferrow_index::ROOT_PARENT {
                            Arc::<str>::from("")
                        } else {
                            // The drive and top folder, then the last folders:
                            // the end of a path is what tells folders apart.
                            self.fit_cache.folder(parent, || {
                                fit::fit_path(
                                    &index.path(parent).display().to_string(),
                                    folder_w,
                                    &|t| measure(&sub_font, t),
                                )
                            })
                        };
                        let galley = ellipsized(
                            ui,
                            folder.to_string(),
                            sub_font.clone(),
                            sub_c,
                            clip.width(),
                        );
                        row_painter.with_clip_rect(clip).galley(
                            pos2(clip.left(), cy - galley.size().y / 2.0),
                            galley,
                            sub_c,
                        );
                    }
                    ColumnId::Type => {
                        row_painter.with_clip_rect(clip).text(
                            pos2(clip.left(), cy),
                            Align2::LEFT_CENTER,
                            type_label(&name, is_dir),
                            sub_font.clone(),
                            sub_c,
                        );
                    }
                    other => {
                        let (text, color) = if !columns::column_present(present, other) {
                            let (t, c) = columns::missing_text(&p);
                            (t.to_owned(), c)
                        } else {
                            match columns::cell_text(other, &meta, is_dir) {
                                Some(t) => (t, sub_c),
                                None => continue,
                            }
                        };
                        let (x, align) = if columns::right_aligned(other) {
                            (clip.right(), Align2::RIGHT_CENTER)
                        } else {
                            (clip.left(), Align2::LEFT_CENTER)
                        };
                        row_painter.with_clip_rect(clip).text(
                            pos2(x, cy),
                            align,
                            text,
                            sub_font.clone(),
                            color,
                        );
                    }
                }
            }
        }

        // Mouse: click selects, double-click opens, right-click menu.
        if (list_resp.clicked() || list_resp.secondary_clicked() || list_resp.double_clicked())
            && let Some(row) = clicked_row
        {
            self.selected = Some(row);
        }
        if list_resp.double_clicked() && clicked_row.is_some() {
            self.open_selected(false);
        }
        // Dragging a row out of the list hands the file to the drop target
        // (Explorer, the desktop, another app). The row is the one under
        // the press, not under the pointer now.
        if list_resp.drag_started()
            && let Some(origin) = ui.input(|i| i.pointer.press_origin())
            && origin.y >= list.top()
            && origin.x < track.left()
        {
            let row = first + ((origin.y - list.top() + offset) / ROW_HEIGHT) as usize;
            if row < rows
                && let Some(path) = self.path_of_row(row)
            {
                self.selected = Some(row);
                platform::drag_out(&path);
            }
        }
        // Windows: the Explorer menu (on its own thread, so slow shell
        // extensions never stall the window).
        if list_resp.secondary_clicked()
            && let Some(path) = clicked_row.and_then(|row| self.path_of_row(row))
        {
            let extended = ui.input(|i| i.modifiers.shift);
            if platform::show_shell_menu(&path, extended) {
                return;
            }
        }
        let has_sel = self.selected.is_some();
        list_resp.context_menu(|ui| {
            ui.set_min_width(220.0);
            if menu_item(ui, "Open", "Enter", has_sel) {
                self.open_selected(false);
                ui.close();
            }
            if menu_item(ui, "Open file location", "Ctrl+Enter", has_sel) {
                self.open_selected(true);
                ui.close();
            }
            ui.separator();
            if menu_item(ui, "Copy full path", "Ctrl+Shift+C", has_sel) {
                self.copy_selected(false);
                ui.close();
            }
            if menu_item(ui, "Copy name", "", has_sel) {
                self.copy_selected(true);
                ui.close();
            }
        });
    }

    fn placeholder(&self, ui: &mut egui::Ui, rect: Rect, title: &str, detail: Option<&str>) {
        let p = self.palette;
        let painter = ui.painter_at(rect);
        let c = rect.center();
        painter.text(
            c - vec2(0.0, 12.0),
            Align2::CENTER_CENTER,
            title,
            FontId::new(18.0, FontFamily::Name(theme::SEMIBOLD.into())),
            p.text,
        );
        if let Some(d) = detail {
            painter.text(
                c + vec2(0.0, 16.0),
                Align2::CENTER_CENTER,
                d,
                FontId::proportional(13.0),
                p.text_secondary,
            );
        }
    }

    /// Settings button (gear) in the title row.
    fn gear_button(&mut self, ui: &mut egui::Ui, rect: Rect) {
        let p = self.palette;
        let resp = ui.interact(rect, egui::Id::unique("gear"), Sense::click());
        let on = self.page == Page::Settings;
        let inner = rect.shrink2(vec2(4.0, 6.0));
        if resp.hovered() || on {
            ui.painter().rect_filled(
                inner,
                CornerRadius::same(4),
                if on { p.row_selected } else { p.row_hover },
            );
        }
        let c = rect.center();
        if theme::has_icon_font(ui.ctx()) {
            ui.painter().text(
                c,
                Align2::CENTER_CENTER,
                "\u{E713}",
                FontId::new(14.0, FontFamily::Name(theme::ICONS.into())),
                p.text,
            );
        } else {
            ui.painter().circle_stroke(c, 5.0, Stroke::new(1.5, p.text));
        }
        if resp.on_hover_text("Settings").clicked() {
            self.page = if on { Page::Results } else { Page::Settings };
            self.focus_search = on;
        }
    }

    /// Minimise, maximise/restore and close, drawn like Windows 11 with
    /// the system Segoe Fluent Icons glyphs.
    fn caption_buttons(&self, ui: &mut egui::Ui, rect: Rect) {
        let p = self.palette;
        let ctx = ui.ctx().clone();
        let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        let active = ctx.input(|i| i.viewport().focused.unwrap_or(true));
        let glyph_color = if active { p.text } else { p.text_tertiary };
        let icons = FontId::new(10.0, FontFamily::Name(theme::ICONS.into()));
        let has_icons = theme::has_icon_font(&ctx);
        #[cfg(windows)]
        let (max_hover, max_pressed) = crate::frame::max_button_state();
        #[cfg(not(windows))]
        let (max_hover, max_pressed) = (false, false);
        let painter = ui.painter_at(rect);
        let w = CAPTION_BUTTON_WIDTH;
        for (i, kind) in ["min", "max", "close"].into_iter().enumerate() {
            let r = Rect::from_min_size(
                pos2(rect.left() + w * i as f32, rect.top()),
                vec2(w, rect.height()),
            );
            let (hovered, pressed, clicked) = if kind == "max" {
                (max_hover, max_pressed, false)
            } else {
                let resp = ui.interact(r, egui::Id::unique(("caption", kind)), Sense::click());
                (
                    resp.hovered(),
                    resp.is_pointer_button_down_on(),
                    resp.clicked(),
                )
            };
            let close_red = Color32::from_rgb(0xC4, 0x2B, 0x1C);
            let (fill, color) = match (kind, hovered, pressed) {
                ("close", true, true) => (close_red.gamma_multiply(0.9), Color32::WHITE),
                ("close", true, false) => (close_red, Color32::WHITE),
                (_, true, true) => (p.row_selected.gamma_multiply(0.7), glyph_color),
                (_, true, false) => (p.row_hover, glyph_color),
                _ => (Color32::TRANSPARENT, glyph_color),
            };
            painter.rect_filled(r, CornerRadius::ZERO, fill);
            let c = r.center();
            if has_icons {
                let glyph = match kind {
                    "min" => "\u{E921}",
                    "max" if maximized => "\u{E923}",
                    "max" => "\u{E922}",
                    _ => "\u{E8BB}",
                };
                painter.text(c, Align2::CENTER_CENTER, glyph, icons.clone(), color);
            } else {
                let s = Stroke::new(1.0, color);
                match kind {
                    "min" => {
                        painter.line_segment([c + vec2(-5.0, 0.0), c + vec2(5.0, 0.0)], s);
                    }
                    "max" => {
                        painter.rect_stroke(
                            Rect::from_center_size(c, vec2(10.0, 10.0)),
                            CornerRadius::same(1),
                            s,
                            StrokeKind::Inside,
                        );
                    }
                    _ => icon_close(&painter, c, color),
                }
            }
            if clicked {
                match kind {
                    "min" => ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true)),
                    // Keeps running in the tray where there is one.
                    "close" if !platform::hide_to_tray() => {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    _ => {}
                }
            }
        }
    }
}

impl eframe::App for FerrowApp {
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        if raw_input
            .events
            .iter()
            .any(|e| matches!(e, egui::Event::Paste(_)))
        {
            paste_from_system(&mut raw_input.events, platform::paste_text());
        }
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        if self.backdrop {
            [0.0; 4]
        } else {
            self.palette.window.to_normalized_gamma_f32()
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        // No vsync on Windows (FR-50): keep redraws at the refresh rate.
        // Once per painted frame: a discarded pass's rerun does not wait.
        #[cfg(windows)]
        if ui.ctx().current_pass_index() == 0 {
            crate::pacing::pace_frame();
        }
        let ctx = ui.ctx().clone();
        self.sync_theme(&ctx, frame);
        if platform::take_tray_focus_request() {
            self.focus_search = true;
        }
        self.drain_events();
        self.auto_rebuild(&ctx);
        self.updates_on_open(&ctx);
        self.updater.poll();
        if self.updater.take_should_close() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        // Settings → Service access: results apply whether or not the page is
        // open, and the engine then looks for the service at once.
        if self.access.poll() {
            self.engine.service_changed();
        }
        if self.page != Page::Settings {
            self.access.invalidate();
        }

        let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        // Service health: an action's result applies whether or not Settings
        // is open; the periodic asker runs only while Settings is on screen
        // (never minimized or hidden in the tray).
        if self.service_health.poll() {
            self.engine.service_changed();
        }
        let wake = ctx.clone();
        self.service_health.set_visible(
            crate::service::shown(
                self.page == Page::Settings,
                minimized,
                platform::is_hidden_in_tray(),
            ),
            move || wake.request_repaint(),
        );
        if self.live_change_pending && !minimized && !platform::is_hidden_in_tray() {
            self.live_change_pending = false;
            self.refreshing = true;
            self.sent_query = None;
        }
        // Every keystroke starts a new (cancelling) search on the worker.
        if self.page == Page::Settings
            && self.sent_query.is_some()
            && self.sent_query.as_deref() != Some(self.query.as_str())
        {
            self.page = Page::Results;
        }
        if matches!(self.state, State::Ready)
            && self.sent_query.as_deref() != Some(self.query.as_str())
        {
            self.engine.search(
                &self.query,
                self.settings.sort.key(),
                self.settings.sort_descending,
            );
            self.sent_query = Some(self.query.clone());
        }

        let full = ui.max_rect();
        #[cfg(windows)]
        let ppp = ctx.pixels_per_point();
        let title_h = if platform::CUSTOM_TITLE_ROW {
            TITLE_HEIGHT
        } else {
            0.0
        };
        let p = self.palette;
        // Title row: app mark, name and the search box; on Windows it is
        // the window's title bar (the system caption buttons sit on top
        // at the right).
        let search_rect = if platform::CUSTOM_TITLE_ROW {
            let painter = ui.painter();
            let mid = full.top() + title_h / 2.0;
            if let Some(tex) = self.title_logo.texture(&ctx, 24.0) {
                let r = Rect::from_center_size(pos2(full.left() + 24.0, mid), vec2(24.0, 24.0));
                painter.image(
                    tex.id(),
                    r,
                    Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
            painter.text(
                pos2(full.left() + 44.0, mid),
                Align2::LEFT_CENTER,
                "Ferrow",
                FontId::proportional(13.0),
                p.text_secondary,
            );
            let left = full.left() + 110.0;
            let right = full.right() - CAPTION_BUTTONS_WIDTH - GEAR_WIDTH - 8.0;
            let width = (right - left).clamp(120.0, 640.0);
            let x = (full.center().x - width / 2.0).max(left).min(right - width);
            let r = Rect::from_min_size(pos2(x, mid - 15.0), vec2(width, 30.0));
            let buttons_left = full.right() - CAPTION_BUTTONS_WIDTH;
            let gear = Rect::from_min_max(
                pos2(buttons_left - GEAR_WIDTH, full.top()),
                pos2(buttons_left, full.top() + title_h),
            );
            self.gear_button(ui, gear);
            let max_button = (
                buttons_left + CAPTION_BUTTON_WIDTH,
                buttons_left + 2.0 * CAPTION_BUTTON_WIDTH,
            );
            #[cfg(windows)]
            crate::frame::set_caption(&crate::frame::Caption {
                height: title_h * ppp,
                control: (r.left() * ppp, r.right() * ppp),
                buttons_left: gear.left() * ppp,
                max_button: (max_button.0 * ppp, max_button.1 * ppp),
            });
            let _ = max_button;
            self.caption_buttons(
                ui,
                Rect::from_min_max(
                    pos2(buttons_left, full.top()),
                    pos2(full.right(), full.top() + title_h),
                ),
            );
            r
        } else {
            Rect::from_min_size(full.min + vec2(12.0, 10.0), vec2(full.width() - 24.0, 36.0))
        };
        self.search_box(ui, search_rect);
        let top = if platform::CUSTOM_TITLE_ROW {
            full.top() + title_h
        } else {
            search_rect.bottom() + 10.0
        };
        let content = Rect::from_min_max(
            pos2(full.left() + 8.0, top),
            pos2(full.right() - 8.0, full.bottom() - 2.0),
        );
        if self.page == Page::Settings {
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
                self.page = Page::Results;
                self.focus_search = true;
            }
            let mut page_ui = ui.new_child(egui::UiBuilder::new().max_rect(content));
            self.settings_page(&mut page_ui);
        } else {
            // Notice bars (service lost, search text error) sit above the list
            // and push it down; the list never changes size while a bar
            // stays.
            let notices = self.notices();
            let bars_h = notices.len() as f32 * (NOTICE_HEIGHT + NOTICE_GAP);
            self.draw_notices(ui, &notices, content.min, content.width());
            let list_h = (content.height() - STATUS_HEIGHT - bars_h).max(0.0);
            let visible_rows = ((list_h - HEADER_HEIGHT) / ROW_HEIGHT).floor().max(1.0) as usize;
            self.handle_keys(&ctx, visible_rows);
            let list_rect = Rect::from_min_size(
                content.min + vec2(0.0, bars_h),
                vec2(content.width(), list_h),
            );
            let mut list_ui = ui.new_child(egui::UiBuilder::new().max_rect(list_rect));
            self.results(&mut list_ui);
            let status_rect = Rect::from_min_max(
                pos2(content.left() + 6.0, list_rect.bottom()),
                pos2(content.right() - 6.0, content.bottom()),
            );
            let mut status_ui = ui.new_child(egui::UiBuilder::new().max_rect(status_rect));
            self.status_bar(&mut status_ui);
        }

        if !self.paste_primed {
            ctx.copy_text(PASTE_PRIMER.to_owned());
            self.paste_primed = true;
        }
        // Forward egui copy commands (Ctrl+C and Ctrl+X in text fields) to
        // the system clipboard.
        let copied: Vec<String> = ctx.output(|o| {
            o.commands
                .iter()
                .filter_map(|c| match c {
                    egui::OutputCommand::CopyText(t) if t != PASTE_PRIMER => Some(t.clone()),
                    _ => None,
                })
                .collect()
        });
        if let Some(text) = copied.last() {
            platform::copy_text(text);
        }
    }
}

// -------------------------------------------------------------------
// Helpers

/// Give every paste event the system clipboard text instead of egui's
/// in-process copy (see [`PASTE_PRIMER`]), so all text fields paste what
/// was copied in any program. Without clipboard text the paste is dropped.
fn paste_from_system(events: &mut Vec<egui::Event>, system: Option<String>) {
    let system = system
        .map(|t| t.replace("\r\n", "\n"))
        .filter(|t| !t.is_empty());
    events.retain_mut(|e| match e {
        egui::Event::Paste(text) => match &system {
            Some(s) => {
                text.clone_from(s);
                true
            }
            None => false,
        },
        _ => true,
    });
}

fn insert_at_cursor(ctx: &egui::Context, id: egui::Id, text: &mut String, insert: &str) {
    let mut state = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
    let chars = text.chars().count();
    let (start, end) = state
        .cursor
        .char_range()
        .map(|r| {
            let (a, b) = (
                r.primary.index.0.min(r.secondary.index.0),
                r.primary.index.0.max(r.secondary.index.0),
            );
            (a.min(chars), b.min(chars))
        })
        .unwrap_or((chars, chars));
    let byte = |c: usize| {
        text.char_indices()
            .nth(c)
            .map(|(b, _)| b)
            .unwrap_or(text.len())
    };
    let (bs, be) = (byte(start), byte(end));
    text.replace_range(bs..be, insert);
    let cursor = egui::text::CCursor::new(start + insert.chars().count());
    state
        .cursor
        .set_char_range(Some(egui::text::CCursorRange::one(cursor)));
    state.store(ctx, id);
}

fn ellipsized(
    ui: &egui::Ui,
    text: String,
    font: FontId,
    color: Color32,
    width: f32,
) -> Arc<egui::Galley> {
    let mut job = LayoutJob::simple_singleline(text, font, color);
    job.wrap.max_width = width;
    job.wrap.max_rows = 1;
    job.wrap.overflow_character = Some('…');
    job.wrap.break_anywhere = true;
    ui.fonts_mut(|f| f.layout_job(job))
}

fn menu_item(ui: &mut egui::Ui, label: &str, shortcut: &str, enabled: bool) -> bool {
    let button = egui::Button::new(label)
        .shortcut_text(shortcut)
        .min_size(vec2(200.0, 30.0));
    ui.add_enabled(enabled, button).clicked()
}

/// Lay out `name` with the given byte ranges highlighted.
fn highlighted(
    name: &str,
    ranges: &[std::ops::Range<usize>],
    font: FontId,
    color: Color32,
    highlight: Color32,
) -> LayoutJob {
    let mut marks = vec![false; name.len()];
    for r in ranges {
        let (s, e) = (r.start.min(name.len()), r.end.min(name.len()));
        marks[s..e].iter_mut().for_each(|m| *m = true);
    }
    let mut job = LayoutJob::default();
    let mut start = 0;
    while start < name.len() {
        let on = marks[start];
        let mut end = start + 1;
        while end < name.len() && (marks[end] == on || !name.is_char_boundary(end)) {
            end += 1;
        }
        let fmt = egui::TextFormat::simple(font.clone(), if on { highlight } else { color });
        job.append(&name[start..end], 0.0, fmt);
        start = end;
    }
    job.wrap.max_rows = 1;
    job
}

/// A filter that reads a column this index does not have matches nothing;
/// say which column to show and rebuild.
fn filter_column_hint(query: &str, index: &Index) -> Option<String> {
    use ferrow_index::ColumnSet;
    let needed = ferrow_query::Query::parse(query).ok()?.required_columns();
    let present = index.columns_present();
    if present.contains(needed) {
        return None;
    }
    let missing = [
        (ColumnSet::SIZE, "Size"),
        (ColumnSet::MODIFIED, "Date modified"),
        (ColumnSet::CREATED, "Date created"),
        (ColumnSet::ACCESSED, "Date accessed"),
        (ColumnSet::ATTRIBUTES, "Attributes"),
    ]
    .into_iter()
    .find(|(c, _)| needed.contains(*c) && !present.contains(*c))?
    .1;
    Some(format!(
        "This filter needs the {missing} column: show it (right-click the header) and rebuild the index"
    ))
}

fn type_label(name: &str, is_dir: bool) -> String {
    if is_dir {
        return "Folder".into();
    }
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() && ext.len() <= 12 => {
            format!("{} file", ext.to_uppercase())
        }
        _ => "File".into(),
    }
}

pub(crate) fn group(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn fmt_ms(d: Duration) -> String {
    let ms = d.as_secs_f64() * 1000.0;
    if ms < 10.0 {
        format!("{ms:.1} ms")
    } else if ms < 1000.0 {
        format!("{ms:.0} ms")
    } else {
        format!("{:.2} s", ms / 1000.0)
    }
}

// Icons are drawn as vector shapes, so no icon font or image asset is
// needed and they stay crisp at every display scale.

fn icon_search(painter: &egui::Painter, c: Pos2, color: Color32) {
    let center = c + vec2(-1.5, -1.5);
    painter.circle_stroke(center, 5.5, Stroke::new(1.4, color));
    painter.line_segment(
        [center + vec2(4.0, 4.0), center + vec2(8.0, 8.0)],
        Stroke::new(1.6, color),
    );
}

fn icon_close(painter: &egui::Painter, c: Pos2, color: Color32) {
    let s = 4.5;
    let stroke = Stroke::new(1.3, color);
    painter.line_segment([c + vec2(-s, -s), c + vec2(s, s)], stroke);
    painter.line_segment([c + vec2(-s, s), c + vec2(s, -s)], stroke);
}

fn icon_folder(painter: &egui::Painter, c: Pos2, p: &Palette) {
    let body = Rect::from_center_size(c + vec2(0.0, 1.0), vec2(16.0, 11.0));
    let tab = Rect::from_min_size(pos2(body.left(), body.top() - 2.5), vec2(7.0, 4.0));
    painter.rect_filled(tab, CornerRadius::same(1), p.folder_dark);
    painter.rect_filled(body, CornerRadius::same(2), p.folder);
}

fn icon_file(painter: &egui::Painter, c: Pos2, p: &Palette) {
    let r = Rect::from_center_size(c, vec2(12.0, 15.0));
    let fold = 4.0;
    let fill = if p.dark {
        Color32::from_rgb(0xDA, 0xDA, 0xDA)
    } else {
        Color32::WHITE
    };
    let edge = if p.dark {
        Color32::from_rgb(0x9A, 0x9A, 0x9A)
    } else {
        Color32::from_rgb(0x8A, 0x8A, 0x8A)
    };
    let pts = vec![
        r.left_top(),
        pos2(r.right() - fold, r.top()),
        pos2(r.right(), r.top() + fold),
        r.right_bottom(),
        r.left_bottom(),
    ];
    painter.add(Shape::convex_polygon(
        pts.clone(),
        fill,
        Stroke::new(1.0, edge),
    ));
    painter.line_segment(
        [
            pos2(r.right() - fold, r.top()),
            pos2(r.right() - fold, r.top() + fold),
        ],
        Stroke::new(1.0, edge),
    );
    painter.line_segment(
        [
            pos2(r.right() - fold, r.top() + fold),
            pos2(r.right(), r.top() + fold),
        ],
        Stroke::new(1.0, edge),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paste_carries_the_system_clipboard() {
        let mut events = vec![
            egui::Event::Text("a".into()),
            egui::Event::Paste(PASTE_PRIMER.into()),
        ];
        paste_from_system(&mut events, Some("C:\\a\r\nb".into()));
        assert_eq!(
            events,
            [
                egui::Event::Text("a".into()),
                egui::Event::Paste("C:\\a\nb".into()),
            ]
        );
    }

    #[test]
    fn paste_without_clipboard_text_is_dropped() {
        for system in [None, Some(String::new())] {
            let mut events = vec![egui::Event::Paste(PASTE_PRIMER.into()), egui::Event::Copy];
            paste_from_system(&mut events, system);
            assert_eq!(events, [egui::Event::Copy]);
        }
    }

    #[test]
    fn groups_thousands() {
        assert_eq!(group(0), "0");
        assert_eq!(group(999), "999");
        assert_eq!(group(1000), "1,000");
        assert_eq!(group(5_000_000), "5,000,000");
    }

    #[test]
    fn type_labels() {
        assert_eq!(type_label("a.rs", false), "RS file");
        assert_eq!(type_label(".gitignore", false), "File");
        assert_eq!(type_label("src", true), "Folder");
    }

    #[test]
    fn highlight_marks_case_insensitive_matches() {
        let job = highlighted(
            "ReadMe.md",
            std::slice::from_ref(&(0..6)),
            FontId::proportional(14.0),
            Color32::WHITE,
            Color32::RED,
        );
        assert_eq!(job.sections.len(), 2);
        assert_eq!(job.sections[0].format.color, Color32::RED);
        assert_eq!(
            &job.text[job.sections[1].byte_range.start.0..job.sections[1].byte_range.end.0],
            ".md"
        );
    }

    #[test]
    fn highlight_handles_non_ascii() {
        let job = highlighted(
            "Ärger.txt",
            std::slice::from_ref(&(0..2)),
            FontId::proportional(14.0),
            Color32::WHITE,
            Color32::RED,
        );
        assert_eq!(job.text, "Ärger.txt");
    }
}
