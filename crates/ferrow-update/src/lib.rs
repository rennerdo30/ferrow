//! Release metadata and self-update support shared by the app's update check,
//! the Windows elevated updater, and the macOS `.app` bundle updater: version
//! parsing and ordering, platform asset matching, checksum verification, and
//! install-location checks.
//!
//! Release asset contract:
//! - Windows: `Ferrow-<version>-setup.exe` and `SHA256SUMS.txt`.
//! - macOS: `ferrow-<version>-macos-<arch>.zip` (or `-macos-universal.zip`)
//!   and `SHA256SUMS.txt`.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

/// The GitHub repository releases come from. Fixed: neither the app nor
/// the updater accepts a URL from anywhere else.
pub const REPO: &str = "rennerdo30/ferrow";

/// Human-readable product name.
pub const PRODUCT: &str = "Ferrow";

/// macOS `.app` bundle directory name.
pub const BUNDLE_NAME: &str = "Ferrow.app";

/// Expected macOS `CFBundleIdentifier` on downloaded bundles.
pub const BUNDLE_ID: &str = "com.github.rennerdo30.ferrow";

/// Lowercase asset prefix used by macOS release archives.
pub const MACOS_ASSET_PREFIX: &str = "ferrow";

/// Main GUI executable name inside `Ferrow.app/Contents/MacOS`.
pub const GUI_EXECUTABLE: &str = "ferrow-gui";

/// Checksum file published next to every release asset (`sha256sum` format).
pub const SUMS: &str = "SHA256SUMS.txt";

/// Maximum `SHA256SUMS.txt` download size (1 MiB).
pub const MAX_SUMS_BYTES: usize = 1024 * 1024;

/// Maximum macOS update `.zip` download size (256 MiB).
pub const MAX_ARCHIVE_BYTES: usize = 256 * 1024 * 1024;

/// Platform/architecture tuple for selecting the right GitHub release asset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    WindowsX64,
    MacosArm64,
    MacosX64,
    Other,
}

impl Target {
    pub fn current() -> Self {
        #[cfg(windows)]
        {
            Self::WindowsX64
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            Self::MacosArm64
        }
        #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
        {
            Self::MacosX64
        }
        #[cfg(not(any(
            windows,
            all(target_os = "macos", target_arch = "aarch64"),
            all(target_os = "macos", target_arch = "x86_64")
        )))]
        {
            Self::Other
        }
    }
}

/// `https://api.github.com/repos/<REPO>/releases/latest`: newest stable.
pub fn latest_api_url() -> String {
    format!("https://api.github.com/repos/{REPO}/releases/latest")
}

/// The newest 30 releases, betas included (drafts are never listed for
/// anonymous callers).
pub fn list_api_url() -> String {
    format!("https://api.github.com/repos/{REPO}/releases?per_page=30")
}

/// Download URL of one asset of the release tagged `v<version>`.
pub fn asset_url(version: &Version, asset: &str) -> String {
    format!("https://github.com/{REPO}/releases/download/v{version}/{asset}")
}

/// Returns true only for GitHub API or release download URLs belonging to
/// [`REPO`].
pub fn allowed_url(url: &str) -> bool {
    let api_prefix = format!("https://api.github.com/repos/{REPO}/");
    let download_prefix = format!("https://github.com/{REPO}/releases/download/");
    url.starts_with(&api_prefix) || url.starts_with(&download_prefix)
}

/// The human release page.
pub fn release_page(version: &Version) -> String {
    format!("https://github.com/{REPO}/releases/tag/v{version}")
}

/// The Windows setup's asset name. Together with [`SUMS`] this is the
/// contract between the release workflow and the Windows updater.
pub fn setup_name(version: &Version) -> String {
    format!("Ferrow-{version}-setup.exe")
}

/// Preferred release asset name for `target` and `version`.
pub fn asset_name_for(version: &Version, target: Target) -> String {
    match target {
        Target::WindowsX64 | Target::Other => setup_name(version),
        Target::MacosArm64 => format!("{MACOS_ASSET_PREFIX}-{version}-macos-arm64.zip"),
        Target::MacosX64 => format!("{MACOS_ASSET_PREFIX}-{version}-macos-x64.zip"),
    }
}

/// Acceptable release asset names in preference order for `target`.
/// On macOS, an architecture-specific zip is preferred with a universal
/// zip accepted as fallback.
pub fn asset_names_for(version: &Version, target: Target) -> Vec<String> {
    match target {
        Target::MacosArm64 | Target::MacosX64 => vec![
            asset_name_for(version, target),
            format!("{MACOS_ASSET_PREFIX}-{version}-macos-universal.zip"),
        ],
        Target::WindowsX64 | Target::Other => vec![setup_name(version)],
    }
}

/// Returns the enclosing `.app` bundle path when `exe` is installed in
/// `/Applications/Ferrow.app` or `<home>/Applications/Ferrow.app`.
/// Refuses App Translocation paths and mounted `/Volumes` disk images.
pub fn macos_bundle_at(exe: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let s = exe.to_string_lossy();
    if s.contains("/AppTranslocation/") || s.starts_with("/Volumes/") {
        return None;
    }
    if exe.file_name().and_then(|n| n.to_str()) != Some(GUI_EXECUTABLE) {
        return None;
    }
    let macos_dir = exe.parent()?;
    if macos_dir.file_name().and_then(|n| n.to_str()) != Some("MacOS") {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name().and_then(|n| n.to_str()) != Some("Contents") {
        return None;
    }
    let bundle = contents_dir.parent()?;
    if bundle.file_name().and_then(|n| n.to_str()) != Some(BUNDLE_NAME) {
        return None;
    }
    let parent = bundle.parent()?;
    let in_system_apps = parent == Path::new("/Applications");
    let in_user_apps = home.is_some_and(|h| parent == h.join("Applications"));
    (in_system_apps || in_user_apps).then(|| bundle.to_path_buf())
}

/// Whether the running executable is an installed macOS `.app` copy
/// (`/Applications/Ferrow.app` or `~/Applications/Ferrow.app`) that can
/// self-update. On Windows, `ferrow-gui` uses its Program Files known-folder
/// check.
pub fn is_installed_copy() -> bool {
    #[cfg(target_os = "macos")]
    {
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        let home = std::env::var_os("HOME").map(PathBuf::from);
        macos_bundle_at(&exe, home.as_deref()).is_some()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// `ferrow-update` exit codes; the app turns them into messages.
pub mod exit {
    pub const OK: u8 = 0;
    pub const USAGE: u8 = 2;
    pub const STAGE: u8 = 3;
    pub const DOWNLOAD: u8 = 4;
    pub const CHECKSUM: u8 = 5;
    pub const SETUP_FAILED: u8 = 6;
    pub const SETUP_TIMEOUT: u8 = 7;

    /// What the app shows for an updater exit code.
    pub fn message(code: u32) -> &'static str {
        match code {
            0 => "The update was installed.",
            2 => "The updater was started incorrectly.",
            3 => "The updater could not create its protected download folder.",
            4 => "The update could not be downloaded. Check the network and try again.",
            5 => "The downloaded setup did not match its published checksum, so it was not run.",
            6 => "Setup reported an error. Its log is in the administrator's TEMP folder.",
            7 => "Setup did not finish within 3 minutes.",
            _ => "The updater failed.",
        }
    }
}

/// A semantic version: `MAJOR.MINOR.PATCH[-PRE]`, no build metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    /// Dot-separated pre-release identifiers (`beta.3` → `["beta", "3"]`).
    pub pre: Vec<String>,
}

impl Version {
    /// Parse strictly: no leading zeros, ASCII alphanumerics in the
    /// pre-release, a leading `v` is accepted (tags).
    pub fn parse(text: &str) -> Option<Version> {
        let text = text.strip_prefix('v').unwrap_or(text);
        if text.len() > 64 {
            return None;
        }
        let (core, pre) = match text.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (text, None),
        };
        let mut parts = core.split('.');
        let mut number = || -> Option<u64> {
            let p = parts.next()?;
            if p.is_empty()
                || !p.bytes().all(|b| b.is_ascii_digit())
                || (p.len() > 1 && p.starts_with('0'))
            {
                return None;
            }
            p.parse().ok()
        };
        let (major, minor, patch) = (number()?, number()?, number()?);
        if parts.next().is_some() {
            return None;
        }
        let pre = match pre {
            None => Vec::new(),
            Some(p) => {
                let ids: Vec<String> = p.split('.').map(str::to_owned).collect();
                for id in &ids {
                    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
                        return None;
                    }
                    if id.bytes().all(|b| b.is_ascii_digit()) && id.len() > 1 && id.starts_with('0')
                    {
                        return None;
                    }
                }
                ids
            }
        };
        Some(Version {
            major,
            minor,
            patch,
            pre,
        })
    }

    pub fn is_prerelease(&self) -> bool {
        !self.pre.is_empty()
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.pre.is_empty() {
            write!(f, "-{}", self.pre.join("."))?;
        }
        Ok(())
    }
}

impl Ord for Version {
    /// SemVer precedence: a release ranks above its pre-releases; numeric
    /// identifiers compare numerically and below alphanumeric ones.
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => {
                    for (a, b) in self.pre.iter().zip(&other.pre) {
                        let order = match (a.parse::<u64>(), b.parse::<u64>()) {
                            (Ok(x), Ok(y)) => x.cmp(&y),
                            (Ok(_), Err(_)) => Ordering::Less,
                            (Err(_), Ok(_)) => Ordering::Greater,
                            (Err(_), Err(_)) => a.cmp(b),
                        };
                        if order != Ordering::Equal {
                            return order;
                        }
                    }
                    self.pre.len().cmp(&other.pre.len())
                }
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Which releases an install is offered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Channel {
    /// Published stable releases only.
    Stable,
    /// The newest published release, beta or stable.
    Beta,
}

impl Channel {
    /// Until the user picks one, the channel follows the running version:
    /// a beta build updates on Beta, a stable build on Stable.
    pub fn default_for(current: &Version) -> Channel {
        if current.is_prerelease() {
            Channel::Beta
        } else {
            Channel::Stable
        }
    }
}

/// One published release from the GitHub API.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    /// Whether the release has this platform's update package and `SHA256SUMS.txt`.
    pub has_setup: bool,
    /// Matched release asset filename listed in `SHA256SUMS.txt` when `has_setup` is true.
    pub asset_name: Option<String>,
}

/// The release a channel offers from a GitHub API response for `target`: the
/// `releases/latest` object (Stable) or the `releases` list (Beta).
/// Drafts and unparseable tags are skipped; Stable never takes a
/// pre-release even if the API marks it latest.
pub fn pick_for(json: &str, channel: Channel, target: Target) -> Result<Option<Release>, String> {
    let value: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("unexpected answer from GitHub: {e}"))?;
    let items: Vec<&serde_json::Value> = match &value {
        serde_json::Value::Array(list) => list.iter().collect(),
        object @ serde_json::Value::Object(_) => vec![object],
        _ => return Err("unexpected answer from GitHub".into()),
    };
    let mut best: Option<Release> = None;
    for item in items {
        let flag = |k: &str| item.get(k).and_then(|v| v.as_bool()).unwrap_or(false);
        if flag("draft") {
            continue;
        }
        let Some(version) = item
            .get("tag_name")
            .and_then(|t| t.as_str())
            .and_then(Version::parse)
        else {
            continue;
        };
        if channel == Channel::Stable && (flag("prerelease") || version.is_prerelease()) {
            continue;
        }
        let names: Vec<&str> = item
            .get("assets")
            .and_then(|a| a.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.get("name").and_then(|n| n.as_str()))
                    .collect()
            })
            .unwrap_or_default();
        let has_sums = names.contains(&SUMS);
        let matched = if has_sums {
            asset_names_for(&version, target)
                .into_iter()
                .find(|candidate| names.contains(&candidate.as_str()))
        } else {
            None
        };
        let has_setup = matched.is_some();
        if best.as_ref().is_none_or(|b| version > b.version) {
            best = Some(Release {
                version,
                has_setup,
                asset_name: matched,
            });
        }
    }
    Ok(best)
}

/// The release a channel offers from a GitHub API response for the current
/// platform.
pub fn pick(json: &str, channel: Channel) -> Result<Option<Release>, String> {
    pick_for(json, channel, Target::current())
}

/// The expected SHA-256 (lowercase hex) of `name` in a `sha256sum` file.
/// Exactly one matching line is required.
pub fn expected_hash(sums: &str, name: &str) -> Result<String, String> {
    let mut found = Vec::new();
    for line in sums.lines() {
        let line = line.trim_end_matches('\r');
        let Some((hash, file)) = line.split_once(' ') else {
            continue;
        };
        let file = file.strip_prefix(['*', ' ']).unwrap_or(file);
        if file == name && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            found.push(hash.to_ascii_lowercase());
        }
    }
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => Err(format!("{SUMS} has no checksum for {name}")),
        _ => Err(format!("{SUMS} lists {name} more than once")),
    }
}

/// FIPS 180-4 SHA-256 digest in lowercase hex, with no external dependencies.
pub fn sha256_hex(bytes: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let compress = |state: &mut [u32; 8], block: &[u8; 64]| {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[4 * i],
                block[4 * i + 1],
                block[4 * i + 2],
                block[4 * i + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (s, delta) in state.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *s = s.wrapping_add(delta);
        }
    };

    let (blocks, rem) = bytes.as_chunks::<64>();
    for block in blocks {
        compress(&mut h, block);
    }
    let mut pad = [0u8; 128];
    pad[..rem.len()].copy_from_slice(rem);
    pad[rem.len()] = 0x80;
    let total_len = if rem.len() < 56 { 64 } else { 128 };
    let bit_len = (bytes.len() as u64).wrapping_mul(8);
    pad[total_len - 8..total_len].copy_from_slice(&bit_len.to_be_bytes());
    compress(&mut h, pad[..64].try_into().expect("first pad block"));
    if total_len == 128 {
        compress(&mut h, pad[64..128].try_into().expect("second pad block"));
    }

    let mut out = String::with_capacity(64);
    for word in h {
        out.push_str(&format!("{word:08x}"));
    }
    out
}

#[cfg(target_os = "macos")]
pub mod macos {
    use super::{
        BUNDLE_ID, BUNDLE_NAME, GUI_EXECUTABLE, MACOS_ASSET_PREFIX, MAX_ARCHIVE_BYTES,
        MAX_SUMS_BYTES, REPO, SUMS, Version, allowed_url, asset_url, expected_hash,
        macos_bundle_at, release_page, sha256_hex,
    };
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::{SystemTime, UNIX_EPOCH};

    const APPLY_SCRIPT: &str = r#"#!/bin/sh
set -eu

OLD_PID="$1"
TARGET_APP="$2"
STAGED_APP="$3"
STAGE_ROOT="$4"
RELAUNCH="$5"

cleanup_stage() {
    rm -rf "$STAGE_ROOT" 2>/dev/null || true
}

# Wait up to 30 seconds for the running app process to exit.
i=0
while [ "$i" -lt 150 ]; do
    if ! kill -0 "$OLD_PID" 2>/dev/null; then
        break
    fi
    sleep 0.2
    i=$((i + 1))
done
if kill -0 "$OLD_PID" 2>/dev/null; then
    cleanup_stage
    exit 2
fi

PARENT="$(dirname "$TARGET_APP")"
BASE="$(basename "$TARGET_APP")"
NEW_APP="$PARENT/.${BASE}.new.$$"
BACKUP_APP="$PARENT/.${BASE}.backup.$$"

rm -rf "$NEW_APP" "$BACKUP_APP" 2>/dev/null || true
/usr/bin/xattr -dr com.apple.quarantine "$STAGED_APP" 2>/dev/null || true

# Copy onto the same filesystem as TARGET_APP so mv is atomic.
if ! /usr/bin/ditto "$STAGED_APP" "$NEW_APP"; then
    rm -rf "$NEW_APP" 2>/dev/null || true
    cleanup_stage
    exit 3
fi

if [ -e "$TARGET_APP" ]; then
    if ! mv "$TARGET_APP" "$BACKUP_APP"; then
        rm -rf "$NEW_APP" 2>/dev/null || true
        cleanup_stage
        exit 4
    fi
fi

if ! mv "$NEW_APP" "$TARGET_APP"; then
    if [ -e "$BACKUP_APP" ]; then
        mv "$BACKUP_APP" "$TARGET_APP" 2>/dev/null || true
    fi
    rm -rf "$NEW_APP" 2>/dev/null || true
    cleanup_stage
    exit 5
fi

rm -rf "$BACKUP_APP" 2>/dev/null || true
cleanup_stage

if [ "$RELAUNCH" = "1" ]; then
    /usr/bin/open "$TARGET_APP" >/dev/null 2>&1 || true
fi
"#;

    fn fetch_url(url: &str, limit: usize) -> Result<Vec<u8>, String> {
        if !allowed_url(url) {
            return Err(format!("refusing a URL outside {REPO}'s GitHub releases"));
        }
        let ua = format!("ferrow/{}", env!("CARGO_PKG_VERSION"));
        let out = Command::new("/usr/bin/curl")
            .args([
                "--fail",
                "--silent",
                "--show-error",
                "--location",
                "--connect-timeout",
                "20",
                "--max-time",
                "300",
                "--proto",
                "=https",
                "--proto-redir",
                "=https",
                "--max-filesize",
                &limit.to_string(),
                "--user-agent",
                &ua,
                url,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| format!("could not run curl: {e}"))?;
        if !out.status.success() {
            let detail = String::from_utf8_lossy(&out.stderr);
            return Err(format!(
                "download failed (curl {}): {}",
                out.status,
                detail.trim()
            ));
        }
        if out.stdout.len() > limit {
            return Err("download exceeds its size limit".into());
        }
        Ok(out.stdout)
    }

    /// Downloads `SHA256SUMS.txt` and `asset_name` from GitHub Releases for
    /// `version`, returning the archive bytes only when their SHA-256 matches.
    pub fn download_verified(version: &Version, asset_name: &str) -> Result<Vec<u8>, String> {
        let sums_bytes = fetch_url(&asset_url(version, SUMS), MAX_SUMS_BYTES)?;
        let sums = String::from_utf8(sums_bytes).map_err(|_| format!("{SUMS} is not text"))?;
        let expected = expected_hash(&sums, asset_name)?;
        let zip_bytes = fetch_url(&asset_url(version, asset_name), MAX_ARCHIVE_BYTES)?;
        if sha256_hex(&zip_bytes) != expected {
            return Err(
                "the downloaded update does not match its published checksum, so it was not run"
                    .into(),
            );
        }
        Ok(zip_bytes)
    }

    fn check_writable(target_app: &Path) -> Result<(), String> {
        let parent = target_app
            .parent()
            .ok_or_else(|| "invalid app bundle location".to_string())?;
        let probe = parent.join(format!(".ferrow-update-probe-{}", std::process::id()));
        match std::fs::File::create(&probe) {
            Ok(_) => {
                let _ = std::fs::remove_file(&probe);
                Ok(())
            }
            Err(e) => Err(format!(
                "Cannot write to {}: {e}. Move Ferrow.app into ~/Applications or update manually.",
                parent.display()
            )),
        }
    }

    /// Unpacks `zip_bytes`, verifies bundle structure, `CFBundleIdentifier` and
    /// `codesign --verify --strict --deep`, then spawns a detached helper that
    /// waits for `wait_pid` to exit, atomically swaps `target_app`, and
    /// optionally relaunches it via `open`.
    pub fn launch_bundle_update(
        zip_bytes: &[u8],
        version: &Version,
        target_app: &Path,
        expected_bundle_id: &str,
        wait_pid: u32,
        relaunch: bool,
    ) -> Result<PathBuf, String> {
        check_writable(target_app)?;

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let stage_root = std::env::temp_dir().join(format!(
            "{MACOS_ASSET_PREFIX}-update-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir(&stage_root)
            .map_err(|e| format!("could not create the download folder: {e}"))?;
        let _ = std::fs::set_permissions(&stage_root, std::fs::Permissions::from_mode(0o700));

        let cleanup_err = |e: String| -> String {
            let _ = std::fs::remove_dir_all(&stage_root);
            e
        };

        let zip_path = stage_root.join(format!("{MACOS_ASSET_PREFIX}-{version}-update.zip"));
        std::fs::write(&zip_path, zip_bytes)
            .map_err(|e| cleanup_err(format!("could not save the update archive: {e}")))?;
        let on_disk = std::fs::read(&zip_path).map_err(|e| cleanup_err(e.to_string()))?;
        if sha256_hex(&on_disk) != sha256_hex(zip_bytes) {
            return Err(cleanup_err(
                "the saved update archive changed on disk, so it was not run".into(),
            ));
        }

        let extract_dir = stage_root.join("extract");
        std::fs::create_dir(&extract_dir)
            .map_err(|e| cleanup_err(format!("could not create extraction folder: {e}")))?;
        let ditto = Command::new("/usr/bin/ditto")
            .args(["-x", "-k"])
            .arg(&zip_path)
            .arg(&extract_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| cleanup_err(format!("could not run ditto: {e}")))?;
        if !ditto.status.success() {
            return Err(cleanup_err(format!(
                "could not unpack update archive (ditto {})",
                ditto.status
            )));
        }

        let staged_app = extract_dir.join(BUNDLE_NAME);
        let meta = std::fs::symlink_metadata(&staged_app)
            .map_err(|_| cleanup_err(format!("update archive did not contain {BUNDLE_NAME}")))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(cleanup_err(format!(
                "update archive entry {BUNDLE_NAME} is not a valid app bundle"
            )));
        }

        let staged_exe = staged_app.join("Contents/MacOS").join(GUI_EXECUTABLE);
        if !staged_exe.is_file() {
            return Err(cleanup_err(format!(
                "update bundle is missing executable {GUI_EXECUTABLE}"
            )));
        }
        let plist = staged_app.join("Contents/Info.plist");
        if !plist.is_file() {
            return Err(cleanup_err("update bundle is missing Info.plist".into()));
        }

        if !expected_bundle_id.is_empty() {
            let out = Command::new("/usr/libexec/PlistBuddy")
                .args(["-c", "Print :CFBundleIdentifier"])
                .arg(&plist)
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .map_err(|e| cleanup_err(format!("could not inspect Info.plist: {e}")))?;
            let got = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !out.status.success() || got != expected_bundle_id {
                return Err(cleanup_err(format!(
                    "update bundle identifier {got:?} does not match expected {expected_bundle_id:?}"
                )));
            }
        }

        let verify = Command::new("/usr/bin/codesign")
            .args(["--verify", "--strict", "--deep"])
            .arg(&staged_app)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| cleanup_err(format!("could not run codesign: {e}")))?;
        if !verify.success() {
            return Err(cleanup_err(
                "downloaded app bundle failed code signature verification".into(),
            ));
        }

        let script_path = stage_root.join("apply-update.sh");
        std::fs::write(&script_path, APPLY_SCRIPT)
            .map_err(|e| cleanup_err(format!("could not write updater helper: {e}")))?;
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| cleanup_err(format!("could not set helper permissions: {e}")))?;

        Command::new("/bin/sh")
            .arg(&script_path)
            .arg(wait_pid.to_string())
            .arg(target_app)
            .arg(&staged_app)
            .arg(&stage_root)
            .arg(if relaunch { "1" } else { "0" })
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .map_err(|e| cleanup_err(format!("could not start updater helper: {e}")))?;

        Ok(zip_path)
    }

    /// Downloads, verifies and starts the detached macOS `.app` bundle swap for
    /// the running installed copy of `Ferrow.app`. On `Ok`, the caller should
    /// close the app so the helper can swap and relaunch it.
    pub fn install_update(version: &Version, asset_name: &str) -> Result<PathBuf, String> {
        let exe = std::env::current_exe()
            .map_err(|_| "could not locate the running app bundle".to_string())?;
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let Some(target_app) = macos_bundle_at(&exe, home.as_deref()) else {
            return Err(format!(
                "Move {BUNDLE_NAME} into Applications to update automatically, or download Ferrow {version} from {}",
                release_page(version)
            ));
        };
        let zip_bytes = download_verified(version, asset_name)?;
        launch_bundle_update(
            &zip_bytes,
            version,
            &target_app,
            BUNDLE_ID,
            std::process::id(),
            true,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    #[test]
    fn parses_and_prints() {
        assert_eq!(v("v1.2.3").to_string(), "1.2.3");
        assert_eq!(v("0.1.0-beta.12").to_string(), "0.1.0-beta.12");
        for bad in [
            "1.2",
            "1.2.3.4",
            "01.2.3",
            "1.2.3-",
            "1.2.3-beta..1",
            "1.2.3-be_ta",
            "1.2.3-beta.01",
            "1.2.3+build",
            "",
            "x.y.z",
        ] {
            assert!(Version::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn semver_precedence() {
        let order = [
            "0.1.0-alpha",
            "0.1.0-beta.2",
            "0.1.0-beta.10",
            "0.1.0-beta.10.1",
            "0.1.0-rc.1",
            "0.1.0",
            "0.1.1",
            "0.2.0",
            "1.0.0",
        ];
        for pair in order.windows(2) {
            assert!(v(pair[0]) < v(pair[1]), "{} < {}", pair[0], pair[1]);
        }
        assert_eq!(Channel::default_for(&v("0.1.0-beta.1")), Channel::Beta);
        assert_eq!(Channel::default_for(&v("0.1.0")), Channel::Stable);
    }

    fn release_with_assets(tag: &str, pre: bool, draft: bool, assets: &[String]) -> String {
        let mut entries: Vec<String> = assets
            .iter()
            .map(|n| format!(r#"{{"name":"{n}"}}"#))
            .collect();
        if !assets.is_empty() {
            entries.push(format!(r#"{{"name":"{SUMS}"}}"#));
        }
        format!(
            r#"{{"tag_name":"{tag}","prerelease":{pre},"draft":{draft},"assets":[{}]}}"#,
            entries.join(",")
        )
    }

    fn release(tag: &str, pre: bool, draft: bool) -> String {
        let assets = Version::parse(tag)
            .map(|ver| vec![asset_name_for(&ver, Target::current())])
            .unwrap_or_default();
        release_with_assets(tag, pre, draft, &assets)
    }

    #[test]
    fn channels_pick_the_right_release() {
        let list = format!(
            "[{},{},{},{}]",
            release("v0.2.0-beta.1", true, false),
            release("v0.1.0", false, false),
            release("v0.3.0", false, true),
            release("not-a-version", false, false),
        );
        let beta = pick(&list, Channel::Beta).unwrap().unwrap();
        assert_eq!(beta.version, v("0.2.0-beta.1"));
        assert!(beta.has_setup);
        let stable = pick(&list, Channel::Stable).unwrap().unwrap();
        assert_eq!(stable.version, v("0.1.0"), "drafts and betas are skipped");
        let latest = release("v0.1.1", false, false);
        assert_eq!(
            pick(&latest, Channel::Stable).unwrap().unwrap().version,
            v("0.1.1")
        );
        assert!(pick("[]", Channel::Beta).unwrap().is_none());
        assert!(pick("{oops", Channel::Beta).is_err());
        let no_assets = r#"{"tag_name":"v0.4.0","prerelease":false,"draft":false,"assets":[]}"#;
        assert!(!pick(no_assets, Channel::Stable).unwrap().unwrap().has_setup);
    }

    #[test]
    fn platform_asset_names_for_windows_and_macos() {
        let ver = v("0.2.0-beta.1");
        assert_eq!(
            asset_name_for(&ver, Target::WindowsX64),
            "Ferrow-0.2.0-beta.1-setup.exe"
        );
        assert_eq!(
            asset_name_for(&ver, Target::MacosArm64),
            "ferrow-0.2.0-beta.1-macos-arm64.zip"
        );
        assert_eq!(
            asset_name_for(&ver, Target::MacosX64),
            "ferrow-0.2.0-beta.1-macos-x64.zip"
        );

        let body = format!(
            "[{}]",
            release_with_assets(
                "v0.2.0",
                false,
                false,
                &[
                    "Ferrow-0.2.0-setup.exe".into(),
                    "ferrow-0.2.0-macos-arm64.zip".into(),
                    "ferrow-0.2.0-macos-universal.zip".into(),
                ],
            )
        );
        let win = pick_for(&body, Channel::Stable, Target::WindowsX64)
            .unwrap()
            .unwrap();
        assert!(win.has_setup);
        assert_eq!(win.asset_name.as_deref(), Some("Ferrow-0.2.0-setup.exe"));

        let arm = pick_for(&body, Channel::Stable, Target::MacosArm64)
            .unwrap()
            .unwrap();
        assert!(arm.has_setup);
        assert_eq!(
            arm.asset_name.as_deref(),
            Some("ferrow-0.2.0-macos-arm64.zip"),
            "macOS arm64 prefers arch-specific zip over universal"
        );

        let x64 = pick_for(&body, Channel::Stable, Target::MacosX64)
            .unwrap()
            .unwrap();
        assert!(x64.has_setup);
        assert_eq!(
            x64.asset_name.as_deref(),
            Some("ferrow-0.2.0-macos-universal.zip"),
            "macOS x64 falls back to universal zip when x64 zip is absent"
        );
    }

    #[test]
    fn checksum_file_and_sha256() {
        let h = "a".repeat(64);
        let m = "d".repeat(64);
        let sums = format!(
            "{h}  Ferrow-0.1.0-setup.exe\r\n{m}  ferrow-0.1.0-macos-arm64.zip\n{}  other.exe\n",
            "b".repeat(64)
        );
        assert_eq!(expected_hash(&sums, "Ferrow-0.1.0-setup.exe").unwrap(), h);
        assert_eq!(
            expected_hash(&sums, "ferrow-0.1.0-macos-arm64.zip").unwrap(),
            m
        );
        assert_eq!(
            expected_hash(&format!("{} *x.exe", "C".repeat(64)), "x.exe").unwrap(),
            "c".repeat(64)
        );
        assert!(expected_hash(&sums, "missing.exe").is_err());
        let twice = format!("{h}  x.exe\n{h}  x.exe\n");
        assert!(expected_hash(&twice, "x.exe").is_err());
        assert!(expected_hash("short  x.exe", "x.exe").is_err());

        // NIST FIPS 180-4 SHA-256 vectors.
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn only_this_repositorys_release_urls_are_allowed() {
        assert!(allowed_url(&latest_api_url()));
        assert!(allowed_url(&list_api_url()));
        assert!(allowed_url(&asset_url(&v("1.0.0"), SUMS)));
        for bad in [
            "https://api.github.com/repos/rennerdo30/nitrate/releases",
            "https://api.github.com/repos/rennerdo30/ferrow-evil/releases",
            "https://github.com/rennerdo30/ferrow/archive/main.zip",
            "http://github.com/rennerdo30/ferrow/releases/download/v1.0.0/x",
            "https://example.com/",
        ] {
            assert!(!allowed_url(bad), "{bad}");
        }
    }

    #[test]
    fn macos_installed_bundle_detection() {
        let home = Path::new("/Users/alice");
        assert_eq!(
            macos_bundle_at(
                Path::new("/Applications/Ferrow.app/Contents/MacOS/ferrow-gui"),
                Some(home)
            ),
            Some(PathBuf::from("/Applications/Ferrow.app"))
        );
        assert_eq!(
            macos_bundle_at(
                Path::new("/Users/alice/Applications/Ferrow.app/Contents/MacOS/ferrow-gui"),
                Some(home)
            ),
            Some(PathBuf::from("/Users/alice/Applications/Ferrow.app"))
        );
        for non_installed in [
            "/Users/alice/Downloads/Ferrow.app/Contents/MacOS/ferrow-gui",
            "/Volumes/Ferrow 1.0.0/Ferrow.app/Contents/MacOS/ferrow-gui",
            "/private/var/folders/xx/AppTranslocation/1234/d/Ferrow.app/Contents/MacOS/ferrow-gui",
            "/Users/alice/Development/ferrow/target/release/ferrow-gui",
            "/Applications/Other.app/Contents/MacOS/ferrow-gui",
            "/Applications/Ferrow.app/Contents/MacOS/ferrow",
        ] {
            assert_eq!(
                macos_bundle_at(Path::new(non_installed), Some(home)),
                None,
                "{non_installed} must not be treated as an installed bundle"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_bundle_self_update_swaps_atomically_after_process_exits() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;
        use std::time::{Duration, Instant};

        let root = std::env::temp_dir().join(format!(
            "ferrow-update-macos-swap-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let apps = root.join("Applications");
        let src_dir = root.join("src");
        std::fs::create_dir_all(&apps).unwrap();
        std::fs::create_dir_all(&src_dir).unwrap();

        let make_app = |dest: &Path, marker: &str, bundle_id: &str| {
            let macos_dir = dest.join("Contents/MacOS");
            std::fs::create_dir_all(&macos_dir).unwrap();
            let exe = macos_dir.join(GUI_EXECUTABLE);
            std::fs::write(&exe, format!("#!/bin/sh\necho {marker}\n")).unwrap();
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::write(
                dest.join("Contents/Info.plist"),
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>{GUI_EXECUTABLE}</string>
<key>CFBundleIdentifier</key><string>{bundle_id}</string>
<key>CFBundleName</key><string>Ferrow</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>{marker}</string>
</dict></plist>"#
                ),
            )
            .unwrap();
            assert!(
                Command::new("/usr/bin/codesign")
                    .args(["--force", "--sign", "-"])
                    .arg(dest)
                    .status()
                    .unwrap()
                    .success()
            );
        };

        let target_app = apps.join(BUNDLE_NAME);
        make_app(&target_app, "1.0.0", BUNDLE_ID);

        let new_app = src_dir.join(BUNDLE_NAME);
        make_app(&new_app, "2.0.0", BUNDLE_ID);

        let zip_path = root.join("ferrow-2.0.0-macos-arm64.zip");
        assert!(
            Command::new("/usr/bin/ditto")
                .args(["-c", "-k", "--sequesterRsrc", "--keepParent"])
                .arg(&new_app)
                .arg(&zip_path)
                .status()
                .unwrap()
                .success()
        );
        let zip_bytes = std::fs::read(&zip_path).unwrap();

        // Wrong bundle ID must be rejected before swapping anything.
        assert!(
            macos::launch_bundle_update(
                &zip_bytes,
                &v("2.0.0"),
                &target_app,
                "com.example.wrong",
                std::process::id(),
                false,
            )
            .is_err()
        );

        // Spawn a short-lived dummy process that exits after 0.3s, simulating Ferrow closing.
        let mut child = Command::new("/bin/sleep").arg("0.3").spawn().unwrap();
        let pid = child.id();
        macos::launch_bundle_update(&zip_bytes, &v("2.0.0"), &target_app, BUNDLE_ID, pid, false)
            .unwrap();
        let _ = child.wait();

        // Poll up to 5s for the detached swap helper to finish replacing the bundle.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut swapped = false;
        while Instant::now() < deadline {
            if let Ok(text) =
                std::fs::read_to_string(target_app.join("Contents/MacOS").join(GUI_EXECUTABLE))
                && text.contains("2.0.0")
            {
                swapped = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(swapped, "macOS updater helper did not replace Ferrow.app");
        assert!(
            Command::new("/usr/bin/codesign")
                .args(["--verify", "--strict", "--deep"])
                .arg(&target_app)
                .status()
                .unwrap()
                .success()
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
