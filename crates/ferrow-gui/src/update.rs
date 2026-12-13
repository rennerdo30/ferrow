//! In-app update check (Settings → Updates).
//!
//! Checks run only while the app is open: once when it opens (installed
//! copies, at most every 24 hours) and on **Check now**. The request runs
//! on its own thread through the system `curl` with a hard time limit, so a
//! slow or missing network never touches the UI. Installing hands the
//! version to the elevated `ferrow-update.exe` next to the app (Windows);
//! it downloads, verifies and runs the setup itself.

use std::sync::mpsc::{Receiver, channel};

use ferrow_update::{Channel, Release, Version};

/// What the Updates card shows.
#[derive(Clone, Debug, PartialEq)]
pub enum UpdateState {
    Idle,
    Checking,
    UpToDate,
    Available(Release),
    CheckFailed(String),
    /// Waiting for administrator approval and the updater.
    Installing,
    InstallFailed(String),
}

enum Msg {
    Checked(Result<Option<Release>, String>),
    Installed(Result<(), String>),
}

pub struct Updater {
    pub state: UpdateState,
    /// The once-per-launch check has been considered.
    pub opened: bool,
    /// Set on macOS once the detached bundle updater is waiting for this
    /// process to exit so the app closes cleanly.
    should_close: bool,
    rx: Option<Receiver<Msg>>,
}

/// The version this build reports (`CARGO_PKG_VERSION`).
pub fn current_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or(Version {
        major: 0,
        minor: 0,
        patch: 0,
        pre: vec!["dev".into()],
    })
}

/// A file next to this app, when this is the copy Setup installed in
/// `%ProgramFiles%\Ferrow` (Windows); `None` for development and portable
/// copies. Elevated launches only ever start files from that protected folder.
pub fn installed_sibling(name: &str) -> Option<std::path::PathBuf> {
    #[cfg(windows)]
    {
        let exe = std::env::current_exe().ok()?;
        let dir = exe.parent()?;
        let file = dir.join(name);
        (dir.eq_ignore_ascii_case_path(&program_files()?.join("Ferrow")) && file.is_file())
            .then_some(file)
    }
    #[cfg(not(windows))]
    {
        let _ = name;
        None
    }
}

/// The Program Files folder from the shell's known-folder API (not an
/// environment variable the user could change), read once.
#[cfg(windows)]
fn program_files() -> Option<&'static std::path::Path> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath};
    static FOLDER: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    FOLDER
        .get_or_init(|| {
            let mut text = std::ptr::null_mut();
            // SAFETY: a valid folder id; the API allocates a terminated string.
            let code = unsafe {
                SHGetKnownFolderPath(
                    &FOLDERID_ProgramFiles,
                    0,
                    std::ptr::null_mut(),
                    &raw mut text,
                )
            };
            if code < 0 || text.is_null() {
                return None;
            }
            // SAFETY: terminated string, freed once below.
            let path = unsafe {
                let mut len = 0;
                while *text.add(len) != 0 {
                    len += 1;
                }
                let path = std::ffi::OsString::from_wide(std::slice::from_raw_parts(text, len));
                CoTaskMemFree(text.cast());
                path
            };
            Some(std::path::PathBuf::from(path))
        })
        .as_deref()
}

/// Screenshot tests show the installed copy's "Install update" button.
#[cfg(all(test, feature = "screenshots"))]
static FORCE_CAN_INSTALL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(all(test, feature = "screenshots"))]
pub fn test_can_install(on: bool) {
    FORCE_CAN_INSTALL.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// True for an installed copy that can update itself (`%ProgramFiles%\Ferrow`
/// on Windows; `/Applications/Ferrow.app` or `~/Applications/Ferrow.app` on
/// macOS). Other builds (development, portable) only link to the release page.
pub fn can_install() -> bool {
    #[cfg(all(test, feature = "screenshots"))]
    if FORCE_CAN_INSTALL.load(std::sync::atomic::Ordering::Relaxed) {
        return true;
    }
    #[cfg(windows)]
    {
        installed_sibling("ferrow-update.exe").is_some()
    }
    #[cfg(target_os = "macos")]
    {
        ferrow_update::is_installed_copy()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        false
    }
}

#[cfg(windows)]
trait PathEq {
    fn eq_ignore_ascii_case_path(&self, other: &std::path::Path) -> bool;
}
#[cfg(windows)]
impl PathEq for std::path::Path {
    fn eq_ignore_ascii_case_path(&self, other: &std::path::Path) -> bool {
        self.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&other.as_os_str().to_string_lossy())
    }
}

impl Updater {
    pub fn new() -> Updater {
        Updater {
            state: UpdateState::Idle,
            opened: false,
            should_close: false,
            rx: None,
        }
    }

    /// True once the macOS bundle updater helper is waiting for this app to
    /// exit so it can swap `Ferrow.app` and relaunch it.
    pub fn take_should_close(&mut self) -> bool {
        std::mem::take(&mut self.should_close)
    }

    pub fn busy(&self) -> bool {
        matches!(self.state, UpdateState::Checking | UpdateState::Installing)
    }

    /// Start a check on its own thread; `wake` repaints when it is done.
    pub fn check(&mut self, channel: Channel, wake: impl Fn() + Send + 'static) {
        if self.busy() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("ferrow-update-check".into())
            .spawn(move || {
                let result = fetch(channel);
                let _ = tx.send(Msg::Checked(result));
                wake();
            });
        if spawned.is_ok() {
            self.state = UpdateState::Checking;
            self.rx = Some(rx);
        }
    }

    /// Install `release` on a worker thread (Windows: elevated `ferrow-update`;
    /// macOS: verified `.zip` bundle swap helper).
    pub fn install(&mut self, release: &Release, wake: impl Fn() + Send + 'static) {
        if self.busy() {
            return;
        }
        let (tx, rx) = channel();
        let release = release.clone();
        let spawned = std::thread::Builder::new()
            .name("ferrow-update-install".into())
            .spawn(move || {
                let _ = tx.send(Msg::Installed(run_updater(&release)));
                wake();
            });
        if spawned.is_ok() {
            self.state = UpdateState::Installing;
            self.rx = Some(rx);
        }
    }

    /// Take a finished result. Returns true when a check completed.
    pub fn poll(&mut self) -> bool {
        let Some(rx) = &self.rx else { return false };
        let Ok(msg) = rx.try_recv() else { return false };
        self.rx = None;
        match msg {
            Msg::Checked(result) => {
                let current = current_version();
                self.state = match result {
                    Ok(Some(release)) if release.version > current => {
                        UpdateState::Available(release)
                    }
                    Ok(_) => UpdateState::UpToDate,
                    Err(e) => UpdateState::CheckFailed(e),
                };
                true
            }
            Msg::Installed(result) => {
                self.state = match result {
                    // Windows setup closes this window itself; macOS waits for
                    // this process to exit before swapping `Ferrow.app`.
                    Ok(()) => {
                        if cfg!(target_os = "macos") {
                            self.should_close = true;
                        }
                        UpdateState::UpToDate
                    }
                    Err(e) => UpdateState::InstallFailed(e),
                };
                false
            }
        }
    }
}

/// Ask GitHub for the release this channel offers.
fn fetch(channel: Channel) -> Result<Option<Release>, String> {
    let url = match channel {
        Channel::Stable => ferrow_update::latest_api_url(),
        Channel::Beta => ferrow_update::list_api_url(),
    };
    let mut command = std::process::Command::new(curl_path());
    command.args([
        "--proto",
        "=https",
        "--fail",
        "--silent",
        "--show-error",
        "--location",
        "--connect-timeout",
        "10",
        "--max-time",
        "20",
        "--max-filesize",
        "4194304",
        "--header",
        "Accept: application/vnd.github+json",
        "--user-agent",
        "ferrow-gui",
        &url,
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let out = command
        .output()
        .map_err(|e| format!("Could not run curl: {e}"))?;
    if !out.status.success() {
        let text = String::from_utf8_lossy(&out.stderr);
        // A repository without any stable release answers 404 on latest.
        if text.contains("404") {
            return Ok(None);
        }
        return Err(format!("Could not reach GitHub: {}", text.trim()));
    }
    ferrow_update::pick(&String::from_utf8_lossy(&out.stdout), channel)
}

fn curl_path() -> std::path::PathBuf {
    #[cfg(windows)]
    {
        let windir = std::env::var_os("SystemRoot")
            .or_else(|| std::env::var_os("WINDIR"))
            .map_or_else(|| std::path::PathBuf::from(r"C:\Windows"), Into::into);
        windir.join("System32").join("curl.exe")
    }
    #[cfg(not(windows))]
    {
        "curl".into()
    }
}

#[cfg(windows)]
fn run_updater(release: &Release) -> Result<(), String> {
    let version = release.version.to_string();
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, GetLastError};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, INFINITE, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };
    let exe = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .with_file_name("ferrow-update.exe");
    let wide = |s: &std::ffi::OsStr| -> Vec<u16> { s.encode_wide().chain(Some(0)).collect() };
    let verb = wide("runas".as_ref());
    let file = wide(exe.as_os_str());
    let params = wide(format!("--version {version}").as_ref());
    // SAFETY: zeroed POD struct with its size set; every string outlives the call.
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = params.as_ptr();
    info.nShow = 0; // SW_HIDE: the updater has no window
    // SAFETY: initialized struct; the shell fills hProcess on success.
    if unsafe { ShellExecuteExW(&raw mut info) } == 0 {
        // SAFETY: reads this thread's last error.
        let code = unsafe { GetLastError() };
        return Err(if code == ERROR_CANCELLED {
            "Administrator approval was declined; nothing was changed.".into()
        } else {
            format!("The updater could not be started (Windows error {code}).")
        });
    }
    if info.hProcess.is_null() {
        return Err("The updater could not be started.".into());
    }
    let mut code = 1u32;
    // SAFETY: the process handle is ours (NOCLOSEPROCESS) and closed once.
    unsafe {
        // The updater bounds its own work (downloads 5 min, setup 3 min);
        // this is a background thread, so waiting never blocks the window.
        WaitForSingleObject(info.hProcess, INFINITE);
        GetExitCodeProcess(info.hProcess, &raw mut code);
        CloseHandle(info.hProcess);
    }
    if code == 0 {
        Ok(())
    } else {
        Err(ferrow_update::exit::message(code).into())
    }
}

#[cfg(target_os = "macos")]
fn run_updater(release: &Release) -> Result<(), String> {
    let asset = release
        .asset_name
        .as_deref()
        .ok_or_else(|| "This release does not include a macOS update archive.".to_string())?;
    ferrow_update::macos::install_update(&release.version, asset).map(|_| ())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn run_updater(_release: &Release) -> Result<(), String> {
    Err("Install updates through your package manager.".into())
}
