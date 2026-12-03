use std::{
    collections::HashMap,
    env,
    ffi::OsStr,
    fs::{create_dir_all, remove_dir_all, remove_file, File},
    io::Read,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
};

use flate2::read::GzDecoder;
use lazy_static::lazy_static;
use log::{info, warn};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use tar::Archive;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::Mutex,
};
use xz2::read::XzDecoder;

use crate::util::{
    github::{
        clear_download_progress, fetch_github_release, github_download_asset,
        set_download_progress, GithubRelease,
    },
    native::{maxima_dir, DownloadError, NativeError, SafeStr, WineError},
    registry::RegistryError,
};

// MAXIMA-LINUX-PORT-MOD 2026-08-12: the Proton build this port ships against.
// Pinned instead of tracking GE's newest release: every GE release used to force
// a ~500MB re-download, and GE-Proton11-4 renaming its release asset broke the
// launch for everyone at once.
//
// The pin decides what a fresh install downloads and which build auto-detection
// prefers. It is not a requirement: proton_rank() accepts any GE-Proton series
// and proton-cachyos that is already on the machine, so nobody is pushed into a
// download for a build they already have. Users who want a specific one point
// the custom Proton setting at it.
const PROTON_TAG: &str = "GE-Proton11-14";

lazy_static! {
    // MAXIMA-LINUX-PORT-MOD 2026-05-24: cache last logged proton choice so
    // that proton_dir() (called 4-5x per game launch) does not spam the log
    // with identical lines. Logs once per unique resolution, including after
    // a hot-switch from the launcher UI.
    static ref LAST_PROTON_LOG: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
            // MAXIMA-LINUX-PORT-MOD 2026-06-07: process-lifetime memo of the system
    // Proton auto-detection (a ~30-stat scan) so the multiple
    // resolve_effective_proton_path() calls per launch don't re-scan. Outer
    // Option = "computed yet?", inner Option = the detected path (None = none
    // found / managed proton already present).
    static ref AUTO_PROTON: std::sync::Mutex<Option<Option<PathBuf>>> =
        std::sync::Mutex::new(None);
}

// MAXIMA-LINUX-PORT-MOD 2026-05-24: emit a single info! line whenever the
// effective PROTONPATH changes (after launcher start or after a custom path
// switch). Idempotent across repeated proton_dir() calls.
fn log_proton_choice(label: &str, path: &Path) {
    let new = format!("{}|{}", label, path.display());
    if let Ok(mut last) = LAST_PROTON_LOG.lock() {
        if last.as_deref() != Some(&new) {
            info!("[custom-proton] {} = {}", label, path.display());
            *last = Some(new);
        }
    }
}

// A Proton verb to use
pub enum CommandType {
    // Set the prefix up and runs the command
    Run,
    // Waits for any hanging wineserver instances and runs the command
    WaitForExitAndRun,
    // Directly calls the command, doesn't setup the prefix (use with caution)
    RunInPrefix,
}

impl std::fmt::Display for CommandType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let display = match self {
            Self::RunInPrefix => "runinprefix",
            Self::Run => "run",
            Self::WaitForExitAndRun => "waitforexitandrun",
        };
        f.write_str(display)
    }
}

const VERSION_FILE: &str = "dependency-versions.toml";

#[derive(Deserialize, Default)]
pub(crate) struct LutrisRuntime {
    name: String,
    created_at: String,
    url: String,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct Versions {
    proton: String,
    eac_runtime: String,
    umu: String,
}

/// The wineprefix. Always the default Steam-compatdata-linked one, also with a
/// custom Proton: the swap happens at the `wine/proton` symlink, not at the
/// prefix (Option H). Keeps Origin / EA Desktop state shared.
pub fn wine_prefix_dir() -> Result<PathBuf, NativeError> {
    Ok(maxima_dir()?.join("wine/prefix"))
}

// MAXIMA-LINUX-PORT-MOD 2026-05-24: helper that always returns the default
// auto-managed proton path, regardless of KYBER_PROTON_PATH/sidecar override.
// Used by extract_wine() / install_wine() so that auto-download keeps writing
// to the maxima-owned directory even when the user has set a custom override,
// preventing the user's external proton install from being deleted.
pub fn default_proton_dir() -> Result<PathBuf, NativeError> {
    Ok(maxima_dir()?.join("wine/proton"))
}

// MAXIMA-LINUX-PORT-MOD 2026-05-24: layout check for a candidate proton dir.
// umu-run accepts several upstream layouts: GE-Proton ships `files/bin/wine64`,
// stock Valve ships `dist/bin/wine64`, some Lutris/Heroic builds ship a flat
// `bin/wine64`. Top-level `proton` script is also accepted because that's what
// the umu protocol officially looks for. Permission bit check guards against
// archives extracted with `--no-same-permissions` (Bug-Hunter #13).
//
// MAXIMA-LINUX-PORT-MOD 2026-05-25: also accept the Wine-10 WoW64 single-binary
// layout where only `wine` (no `wine64`) exists. proton-cachyos 11.0 and
// upcoming GE-Proton 11+ ship this layout because Wine 10 merged 32/64-bit
// into one multilib binary.
fn is_executable_file(p: &Path) -> bool {
    std::fs::metadata(p)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

pub fn is_valid_proton_layout(p: &Path) -> bool {
    if !p.is_dir() {
        return false;
    }
    p.join("proton").exists()
        || is_executable_file(&p.join("files/bin/wine64"))
        || is_executable_file(&p.join("dist/bin/wine64"))
        || is_executable_file(&p.join("bin/wine64"))
        || is_executable_file(&p.join("files/bin/wine"))
        || is_executable_file(&p.join("dist/bin/wine"))
        || is_executable_file(&p.join("bin/wine"))
}

// MAXIMA-LINUX-PORT-MOD 2026-05-24: resolve a user-supplied custom proton
// path. Resolution order:
//   1. KYBER_PROTON_PATH env-var (power-user override, takes precedence)
//   2. ~/.local/share/maxima/custom_proton_path sidecar file (UI setting,
//      written by the launcher via the set_custom_proton_path FFI)
//   3. None - fall through to default auto-managed path
// Tilde expansion is done in-house (no shellexpand dep needed).
fn resolve_custom_proton_path() -> Option<PathBuf> {
    if let Ok(val) = env::var("KYBER_PROTON_PATH") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Some(expand_tilde(trimmed));
        }
    }
    let sidecar = maxima_dir().ok()?.join("custom_proton_path");
    if let Ok(content) = std::fs::read_to_string(&sidecar) {
        let trimmed = content.trim();
        if !trimmed.is_empty() {
            return Some(expand_tilde(trimmed));
        }
    }
    None
}

fn expand_tilde(s: &str) -> PathBuf {
    if let Some(rest) = s.strip_prefix("~/") {
        if let Ok(home) = env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    if s == "~" {
        if let Ok(home) = env::var("HOME") {
            return PathBuf::from(home);
        }
    }
    PathBuf::from(s)
}

// MAXIMA-LINUX-PORT-MOD 2026-06-07: non-persistent auto-detect of a system
// proton (any GE-Proton series, proton-cachyos, Valve's own builds). On a fresh
// install (no managed proton downloaded yet, no user-set custom path) this lets
// the launch flow route wine/proton at an already-present build in the Steam
// compatibilitytools.d dirs and skip the GE-Proton download entirely.
// Deliberately does NOT write the
// user custom-proton sidecar, so it never shows up as a user choice in the UI;
// it flows only through resolve_effective_proton_path() into the existing
// Option H symlink machinery. Falls back to the (resumable) download when no
// suitable system proton exists, so behaviour is unchanged on distros without
// a usable Proton present.
fn auto_detect_system_proton() -> Option<PathBuf> {
    if let Ok(guard) = AUTO_PROTON.lock() {
        match guard.as_ref() {
            Some(Some(p)) if is_valid_proton_layout(p) => return Some(p.clone()),
            Some(None) => return None,
            _ => {}
        }
    }
    let result = compute_auto_detect_system_proton();
    if let Ok(mut guard) = AUTO_PROTON.lock() {
        *guard = Some(result.clone());
    }
    result
}

// MAXIMA-LINUX-PORT-MOD 2026-08-12: the release tag a Proton directory actually
// holds. The directory name is not authoritative: on the machine this was found
// on, compatibilitytools.d/GE-Proton10-34 is a symlink to Lutris' "Proton-GE
// Latest", which resolves to 11-3 today, so ranking by name would have run 11-3
// while the log claimed the pinned build. GE-Proton writes "<timestamp> <tag>"
// into `version`; trust that and fall back to the directory name when it is
// absent (Proton-EM and hand-built directories have no version file).
fn proton_tag(path: &Path) -> Option<String> {
    if let Ok(contents) = std::fs::read_to_string(path.join("version")) {
        if let Some(tag) = contents.split_whitespace().last() {
            return Some(tag.to_string());
        }
    }
    path.file_name().and_then(|n| n.to_str()).map(str::to_string)
}

// MAXIMA-LINUX-PORT-MOD 2026-08-12: the x86_64 tarball of a GE-Proton release.
// Matched by shape rather than by an exact-version regex; GE-Proton11-4 renamed
// the asset to `GE-Proton11-4-x86_64.tar.gz` and added an aarch64 build, which
// broke the old pattern and with it every auto-managed install.
fn is_proton_asset(name: &str) -> bool {
    name.starts_with("GE-Proton") && name.ends_with(".tar.gz") && !name.contains("aarch64")
}

// MAXIMA-LINUX-PORT-MOD 2026-08-15: rank a Proton release tag for auto-detection.
// Higher wins, None means the build is not usable. The pin ranks top so "default"
// stays the tested build wherever it is present, but any GE-Proton series and
// proton-cachyos are accepted below it. Accepting only the pin meant a machine
// that already carried a working build still had to pull ~516MB, and a new GE
// series would age out of a hardcoded list; the series number is parsed instead.
fn proton_rank(tag: &str) -> (u32, u32, u32) {
    if tag == PROTON_TAG {
        return (3, 0, 0);
    }
    if let Some((major, minor)) = tag
        .strip_prefix("GE-Proton")
        .and_then(|rest| rest.split_once('-'))
    {
        if let (Ok(major), Ok(minor)) = (major.parse(), minor.parse()) {
            return (2, major, minor);
        }
    }
    if tag.to_ascii_lowercase().starts_with("proton-cachyos") {
        return (1, 0, 0);
    }
    // Everything else, including Valve's own builds: eligibility is decided by
    // is_valid_proton_layout(), never by the name.
    (0, 0, 0)
}

// Where a Proton build can live, with "only entries named Proton*" for the
// steamapps/common roots, which hold every installed game: without the filter
// this would stat hundreds of directories on every launch. Shared with the
// launcher's custom-Proton dialog so both see the same places.
pub fn proton_search_roots() -> Vec<(PathBuf, bool)> {
    let Ok(home) = env::var("HOME") else {
        return Vec::new();
    };
    let roots: Vec<(String, bool)> = vec![
        (format!("{}/.local/share/Steam/compatibilitytools.d", home), false),
        (format!("{}/.steam/steam/compatibilitytools.d", home), false),
        (format!("{}/.steam/root/compatibilitytools.d", home), false),
        (format!("{}/.steam/debian-installation/compatibilitytools.d", home), false),
        (
            format!(
                "{}/.var/app/com.valvesoftware.Steam/data/Steam/compatibilitytools.d",
                home
            ),
            false,
        ),
        ("/usr/share/steam/compatibilitytools.d".to_string(), false),
        ("/usr/local/share/steam/compatibilitytools.d".to_string(), false),
        // MAXIMA-LINUX-PORT-MOD: also probe non-Steam launcher Proton dirs so the
        // Non-Steam path (and any fresh install) can route at an already-present
        // GE-Proton without the ~516MB download. Heroic and Lutris keep GE-Proton
        // under these paths; GE-Proton (10.x/11.x) or proton-cachyos is picked,
        // same as Steam.
        (format!("{}/.config/heroic/tools/proton", home), false),
        (
            format!(
                "{}/.var/app/com.heroicgameslauncher.hgl/config/heroic/tools/proton",
                home
            ),
            false,
        ),
        (format!("{}/.local/share/lutris/runners/proton", home), false),
        (format!("{}/.var/app/net.lutris.Lutris/data/lutris/runners/proton", home), false),
        // MAXIMA-LINUX-PORT-MOD 2026-08-15: Valve ships its own Proton as a
        // regular library entry rather than a compat tool, so it lives here and
        // nowhere above. Ranked last, but detecting it saves a ~516MB download
        // for someone who only ever installed Steam's Proton.
        (format!("{}/.local/share/Steam/steamapps/common", home), true),
        (format!("{}/.steam/steam/steamapps/common", home), true),
        (format!("{}/.steam/root/steamapps/common", home), true),
        (format!("{}/.steam/debian-installation/steamapps/common", home), true),
        (
            format!(
                "{}/.var/app/com.valvesoftware.Steam/data/Steam/steamapps/common",
                home
            ),
            true,
        ),
    ];
    roots.into_iter().map(|(p, named)| (PathBuf::from(p), named)).collect()
}

fn compute_auto_detect_system_proton() -> Option<PathBuf> {
    // Only auto-route on a fresh install: if a real managed proton directory
    // already exists (previously downloaded), keep using it and never displace
    // it. A symlink at the default path (a prior auto-route) does not count as
    // "real", so warm launches re-confirm the same system proton.
    if let Ok(default) = default_proton_dir() {
        if let Ok(meta) = std::fs::symlink_metadata(&default) {
            if !meta.file_type().is_symlink() && meta.is_dir() {
                return None;
            }
        }
        // MAXIMA-LINUX-PORT-MOD 2026-08-12: a managed Proton that is currently
        // moved aside for a custom-Proton symlink still counts as present.
        // Restoring it is exactly what clearing the custom path is supposed to
        // do, so auto-detection must not step in front of it and route at some
        // other system build instead. Without this a user who once downloaded
        // the managed Proton could never get back to it while any GE-Proton sat
        // in compatibilitytools.d.
        if is_valid_proton_layout(&default.with_extension("maxima-backup")) {
            return None;
        }
    }

    let roots = proton_search_roots();

    // Pick the highest-ranking system proton across all roots: the pinned build
    // first, then any other GE-Proton (newest series wins), then proton-cachyos.
    // Ranking uses the tag the build reports, not its directory name, because a
    // compatibilitytools.d entry is often a symlink to a differently named build.
    // active_proton_info() reports what a launch actually resolved to, so a bug
    // report stays reproducible without forcing everyone onto one build.
    let mut best: Option<((u32, u32, u32), PathBuf)> = None;
    for (root, proton_named_only) in roots.iter() {
        let entries = match std::fs::read_dir(root) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            // Cheap string test before any filesystem access. Anything that
            // survives it still has to pass is_valid_proton_layout(), so a game
            // with "proton" in its title costs one extra stat and nothing more.
            if *proton_named_only
                && !entry
                    .file_name()
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .contains("proton")
            {
                continue;
            }
            if !path.is_dir() {
                continue;
            }
            if !is_valid_proton_layout(&path) {
                continue;
            }
            let rank = proton_rank(proton_tag(&path).as_deref().unwrap_or(""));
            if best.as_ref().is_none_or(|(best_rank, _)| rank > *best_rank) {
                best = Some((rank, path));
            }
        }
    }

    if let Some((_, path)) = best.as_ref() {
        info!(
            "[auto-proton] using {} found at {} (skipping download)",
            proton_tag(path).as_deref().unwrap_or("proton"),
            path.display()
        );
    }

    best.map(|(_, path)| path)
}

// MAXIMA-LINUX-PORT-MOD 2026-06-07: the proton path that should actually drive
// routing: an explicit user custom path wins, otherwise an auto-detected
// system Proton. Used by ensure_proton_routing / check_wine_validity /
// install_wine so that both override mechanisms share the Option H symlink
// machinery. resolve_custom_proton_path() (sidecar only) is intentionally left
// untouched so the launcher UI still reports auto-routing as "not user-set".
fn resolve_effective_proton_path() -> Option<PathBuf> {
    resolve_custom_proton_path().or_else(auto_detect_system_proton)
}

// MAXIMA-LINUX-PORT-MOD 2026-08-12: what the next launch will actually run, as
// (path, release tag, origin). The launcher shows this so nobody has to reason
// about the resolution order or read a log to find out. Origin is one of
// "custom", "detected", "managed" or "download". The tag comes from the build
// itself, so a directory named after a different release, or a symlink into a
// rolling "latest" directory, cannot misreport what is running.
pub fn active_proton_info() -> (String, String, String) {
    let describe = |path: PathBuf, origin: &str| {
        let tag = proton_tag(&path).unwrap_or_else(|| "unknown".to_string());
        (path.display().to_string(), tag, origin.to_string())
    };

    if let Some(custom) = resolve_custom_proton_path() {
        return describe(custom, "custom");
    }
    if let Some(detected) = auto_detect_system_proton() {
        return describe(detected, "detected");
    }
    if let Ok(default) = default_proton_dir() {
        let backup = default.with_extension("maxima-backup");
        // Neither custom nor detected applies, so a symlink at the routing point
        // is a leftover of a route that no longer holds. ensure_proton_routing()
        // swaps the backup back in on the next launch, so report the backup and
        // not whatever the stale link still points at.
        let stale_link = std::fs::symlink_metadata(&default)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        if stale_link && is_valid_proton_layout(&backup) {
            return describe(backup, "managed");
        }
        if is_valid_proton_layout(&default) {
            return describe(default, "managed");
        }
        if is_valid_proton_layout(&backup) {
            return describe(backup, "managed");
        }
    }
    (String::new(), PROTON_TAG.to_string(), "download".to_string())
}

// MAXIMA-LINUX-PORT-MOD: true when a Proton build is already on disk, so a
// launch can proceed without the managed GE-Proton download. Covers all
// three no-download sources: a custom path/sidecar, an auto-detected system
// Proton, or a managed GE-Proton already extracted into the default dir. The Non-Steam standalone-prefix path gates on this to fail clean
// ("set KYBER_PROTON_PATH") instead of kicking off a cold download that stalls
// on a Steam Deck.
pub fn proton_resolvable_without_download() -> bool {
    if resolve_effective_proton_path().is_some() {
        return true;
    }
    // Or the Option-H routing point already resolves to a valid Proton: a
    // managed GE-Proton extracted there, or a prior routing symlink pointing at
    // a real build. is_valid_proton_layout follows the symlink, so both cases
    // are caught without a download.
    default_proton_dir()
        .map(|p| is_valid_proton_layout(&p))
        .unwrap_or(false)
}

// MAXIMA-LINUX-PORT-MOD 2026-05-26: Option H. proton_dir() now always returns
// the stable Maxima-default path. Custom-Proton routing happens at the
// filesystem level via ensure_proton_routing() which makes wine/proton itself
// a symlink to the user-chosen Proton install. Keeping PROTONPATH stable
// means Proton's config_info inside the Steam compatdata never sees a path
// change and never triggers a prefix re-init (Mode B fix).
//
// Callers MUST invoke ensure_proton_routing() before reading proton_dir() to
// guarantee the wine/proton symlink (or backup-restored real dir) is in the
// state implied by the current sidecar. Invalid custom paths surface from
// ensure_proton_routing() (NativeError::Wine::CustomProtonInvalid), not from
// proton_dir() itself.
pub fn proton_dir() -> Result<PathBuf, NativeError> {
    let default = default_proton_dir()?;
    let label = if resolve_custom_proton_path().is_some() {
        "custom-symlink"
    } else if auto_detect_system_proton().is_some() {
        "auto-symlink"
    } else {
        "default"
    };
    log_proton_choice(label, &default);
    Ok(default)
}

// MAXIMA-LINUX-PORT-MOD 2026-05-26: Option H state machine for the
// wine/proton mount point.
//
// 4 valid filesystem states for wine/proton + wine/proton.maxima-backup:
//
//   A: proton = real maxima-managed dir,    backup = absent     [DEFAULT mode]
//   B: proton = symlink to <custom-path>,   backup = real dir   [CUSTOM mode]
//   C: proton = absent,                     backup = absent     [INITIAL pre-install]
//   D: proton = absent,                     backup = real dir   [INCONSISTENT after crash]
//
// State A is reached when sidecar is empty.
// State B is reached when sidecar is set to a valid custom-Proton path.
// State C is the fresh-install case before Maxima has run install_wine.
// State D is the failure mode: we crashed mid-swap. ensure_proton_routing()
// detects and heals it.
//
// Idempotent: safe to call from init_app, start_game, set_custom_proton_path
// FFI without worrying about state accumulation.
pub fn ensure_proton_routing() -> Result<(), NativeError> {
    use std::fs;
    use std::os::unix::fs::symlink;

    let proton = default_proton_dir()?;
    let backup = proton.with_extension("maxima-backup");

    // MAXIMA-LINUX-PORT-MOD: ensure the parent (~/.local/share/maxima/wine) exists
    // before any symlink/rename below. A Non-Steam user who sets a custom Proton in
    // the UI before ever launching BF2 has no wine/ dir yet, so the symlink would
    // otherwise fail with a bare "No such file or directory (os error 2)" on save.
    if let Some(parent) = proton.parent() {
        fs::create_dir_all(parent)?;
    }

    match resolve_effective_proton_path() {
        Some(custom) => {
            if !is_valid_proton_layout(&custom) {
                warn!(
                    "[ensure_proton_routing] custom proton path invalid: {}",
                    custom.display()
                );
                return Err(NativeError::Wine(WineError::CustomProtonInvalid(custom)));
            }
            // Target state: proton -> symlink to custom, backup = real dir.

            // Step 1: ensure backup contains the original Maxima-managed dir
            // (if proton today is a real dir, move it aside; if proton is
            // already a symlink, backup should already exist from a previous
            // switch; if backup is missing in that case, log a warning but
            // continue - the user must have manually deleted the backup, the
            // best we can offer is restoring via install_wine on next reset).
            if let Ok(meta) = fs::symlink_metadata(&proton) {
                if !meta.file_type().is_symlink() && meta.is_dir() {
                    if backup.exists() {
                        warn!(
                            "[ensure_proton_routing] proton is a real dir AND \
                             backup already exists at {}. Refusing to clobber; \
                             investigate manually.",
                            backup.display()
                        );
                        return Err(NativeError::Io(std::io::Error::new(
                            std::io::ErrorKind::AlreadyExists,
                            "wine/proton is a directory and wine/proton.maxima-backup also \
                             exists; refusing to overwrite. Move one of them aside manually.",
                        )));
                    }
                    info!(
                        "[ensure_proton_routing] moving Maxima-managed proton aside to {}",
                        backup.display()
                    );
                    fs::rename(&proton, &backup)?;
                }
            }

            // Step 2: replace whatever is at `proton` (nothing, wrong symlink)
            // with a symlink pointing to the custom Proton install.
            if let Ok(meta) = fs::symlink_metadata(&proton) {
                if meta.file_type().is_symlink() {
                    match fs::read_link(&proton) {
                        Ok(target) if target == custom => {
                            // already correct - nothing to do
                            return Ok(());
                        }
                        _ => {
                            fs::remove_file(&proton)?;
                        }
                    }
                }
            }
            info!(
                "[ensure_proton_routing] symlinking wine/proton -> {}",
                custom.display()
            );
            symlink(&custom, &proton)?;
            Ok(())
        }
        None => {
            // Target state: proton = real maxima-managed dir, backup = absent.

            // Step 1: if proton is a symlink, remove it (will be replaced by
            // backup-restore or by install_wine).
            if let Ok(meta) = fs::symlink_metadata(&proton) {
                if meta.file_type().is_symlink() {
                    info!(
                        "[ensure_proton_routing] removing custom-proton symlink at wine/proton"
                    );
                    fs::remove_file(&proton)?;
                }
            }

            // Step 2: if backup exists and proton no longer exists, restore.
            if backup.exists() && !proton.exists() {
                info!(
                    "[ensure_proton_routing] restoring Maxima-managed proton from {}",
                    backup.display()
                );
                fs::rename(&backup, &proton)?;
            }

            // Step 3: if neither proton nor backup exist (state C: fresh
            // install) or proton is a real dir already (state A), do nothing
            // - install_wine will populate / it is already correct.
            Ok(())
        }
    }
}

pub fn wine_dir() -> Result<PathBuf, NativeError> {
    Ok(maxima_dir()?.join("wine"))
}

pub fn eac_dir() -> Result<PathBuf, NativeError> {
    Ok(maxima_dir()?.join("wine/eac_runtime"))
}

pub fn umu_bin() -> Result<PathBuf, NativeError> {
    Ok(maxima_dir()?.join("wine/umu/umu-run"))
}

// MAXIMA-LINUX-PORT-MOD (6.4.4): umu installs its Steam Linux Runtime under its
// own XDG data dir (XDG_DATA_HOME/umu or ~/.local/share/umu), NOT under
// maxima_dir(). run_wine_command does not override XDG_DATA_HOME for the umu
// child, so umu inherits the same value this resolves to. Mirror that exact
// rule so the Deck pre-stage targets the directory umu-run actually reads.
#[cfg(target_os = "linux")]
fn umu_steamrt3_dir() -> Option<PathBuf> {
    let base = if let Ok(xdg) = env::var("XDG_DATA_HOME") {
        PathBuf::from(xdg)
    } else if let Ok(home) = env::var("HOME") {
        PathBuf::from(home).join(".local/share")
    } else {
        return None;
    };
    Some(base.join("umu").join("steamrt3"))
}

fn env_flag(name: &str) -> bool {
    env::var(name).map(|v| v == "1").unwrap_or(false)
}

// MAXIMA-LINUX-PORT-MOD (6.4.4): Steam Deck / SteamOS detection, mirrors the
// signals umu-wrapper.sh already uses (_kyber_is_deck). An explicit Deck signal
// is required so a normal Arch box (SteamOS 3 is Arch-based) is never matched.
#[cfg(target_os = "linux")]
fn is_steam_deck() -> bool {
    if env_flag("SteamDeck") {
        return true;
    }
    if env::var_os("SteamOS").is_some() {
        return true;
    }
    std::fs::read_to_string("/etc/os-release")
        .map(|s| s.lines().any(|l| l == "ID=steamos" || l == "ID=\"steamos\""))
        .unwrap_or(false)
}

// MAXIMA-LINUX-PORT-MOD (6.4.4): a directory is a usable sniper Steam Linux
// Runtime if it carries the entry point, the pressure-vessel pv-verify binary
// (umu's check_runtime runs it against the bundled mtree) and a platform dir.
#[cfg(target_os = "linux")]
fn is_valid_sniper_runtime(dir: &Path) -> bool {
    if !dir.join("_v2-entry-point").is_file() {
        return false;
    }
    if !dir.join("pressure-vessel/bin/pv-verify").is_file() {
        return false;
    }
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten().any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("sniper_platform_")
                    && e.path().is_dir()
            })
        })
        .unwrap_or(false)
}

// MAXIMA-LINUX-PORT-MOD (6.4.4): find Valve's SteamLinuxRuntime_sniper already
// installed via Steam. Reuses Maxima's existing Steam library resolution so SD
// cards and Flatpak Steam are covered (libraryfolders.vdf lists every library
// root). Returns the first valid sniper runtime, or None when Steam never
// installed it (fresh Deck that has not run a Proton game yet).
#[cfg(target_os = "linux")]
fn find_steam_sniper_runtime() -> Option<PathBuf> {
    use crate::util::registry::{parse_libraryfolders_vdf, steam_root_candidates};

    let mut seen: Vec<PathBuf> = Vec::new();
    for root in steam_root_candidates() {
        // Every library root in this Steam's libraryfolders.vdf, plus the root
        // itself as a fallback when the vdf cannot be read.
        let vdf = root.join("steamapps/libraryfolders.vdf");
        let mut libraries = std::fs::read_to_string(&vdf)
            .map(|t| parse_libraryfolders_vdf(&t))
            .unwrap_or_default();
        libraries.push(root.clone());

        for lib in libraries {
            if seen.contains(&lib) {
                continue;
            }
            seen.push(lib.clone());
            let cand = lib.join("steamapps/common/SteamLinuxRuntime_sniper");
            if is_valid_sniper_runtime(&cand) {
                return Some(cand);
            }
        }
    }
    None
}

// MAXIMA-LINUX-PORT-MOD (6.4.4): on the Steam Deck, pre-populate umu's runtime
// dir from Steam's own SteamLinuxRuntime_sniper so the first game launch does
// not have umu download the ~300MB Steam Linux Runtime. That download is the
// Deck launch blocker on slow/unstable links, and UMU_RUNTIME_UPDATE=0 does not
// prevent it: umu only consults that flag after its install-marker check, so a
// missing runtime still triggers a full download.
//
// Best-effort: any failure logs and returns, leaving umu to download as before
// (so non-Deck distros and fresh Decks without a Steam sniper stay unchanged).
// Deliberately does NOT write umu's .installed.ok marker - umu's setup_umu runs
// pv-verify on the copied tree and writes the marker itself only when it
// validates, so a partial/mismatched mirror self-heals to the normal download
// instead of leaving a broken runtime in place.
#[cfg(target_os = "linux")]
pub(crate) fn prestage_steam_runtime_on_deck() {
    if !is_steam_deck() {
        return;
    }
    let dest = match umu_steamrt3_dir() {
        Some(d) => d,
        None => return,
    };
    // umu already has a runtime here (complete, or a partial .parts download):
    // never touch a non-empty dir, let umu validate or resume it.
    if dest.exists() {
        return;
    }
    let src = match find_steam_sniper_runtime() {
        Some(s) => s,
        None => {
            info!("deck SLR pre-stage: no Steam sniper runtime found, umu will download its own");
            return;
        }
    };
    let parent = match dest.parent() {
        Some(p) => p,
        None => return,
    };
    if let Err(e) = create_dir_all(parent) {
        warn!(
            "deck SLR pre-stage: cannot create {}: {}",
            parent.display(),
            e
        );
        return;
    }

    // Stage into a temp sibling on the same filesystem, then atomically rename
    // into place so an interrupted copy never leaves a half-populated runtime.
    let staging = parent.join(".steamrt3.kyber-stage");
    let _ = remove_dir_all(&staging);

    // cp -a preserves the relative `umu -> _v2-entry-point` symlink and all the
    // pressure-vessel symlinks/permissions a naive recursive copy would mangle.
    let status = std::process::Command::new("cp")
        .arg("-a")
        .arg(&src)
        .arg(&staging)
        .status();
    match status {
        Ok(s) if s.success() => {}
        Ok(s) => {
            warn!("deck SLR pre-stage: cp exited {}, leaving umu to download", s);
            let _ = remove_dir_all(&staging);
            return;
        }
        Err(e) => {
            warn!(
                "deck SLR pre-stage: cp failed to start: {}, leaving umu to download",
                e
            );
            let _ = remove_dir_all(&staging);
            return;
        }
    }

    // Steam's sniper dir has no `umu` symlink; umu produces one (umu ->
    // _v2-entry-point). Add it so the layout matches what umu writes itself.
    let umu_link = staging.join("umu");
    if !umu_link.exists() {
        let _ = std::os::unix::fs::symlink("_v2-entry-point", &umu_link);
    }

    if let Err(e) = std::fs::rename(&staging, &dest) {
        warn!(
            "deck SLR pre-stage: rename into place failed: {}, leaving umu to download",
            e
        );
        let _ = remove_dir_all(&staging);
        return;
    }
    info!(
        "deck SLR pre-stage: mirrored Steam sniper runtime {} -> {} (umu will pv-verify and mark it)",
        src.display(),
        dest.display()
    );
}

// The Steam Deck only exists on Linux; on other unix targets (macOS) the Steam
// library resolver does not compile, so this is a no-op.
#[cfg(not(target_os = "linux"))]
pub(crate) fn prestage_steam_runtime_on_deck() {}

/// MAXIMA-LINUX-PORT-MOD: file that the actual game launch (WaitForExitAndRun)
/// mirrors its stdout+stderr into when KYBER_GAME_LOG is set. The launcher
/// reads it on game-stop and forwards it into log.txt so a fast-fail (the BF2
/// stub exits 0 without spawning the real game) is diagnosable from the
/// exported logs.
pub fn game_launch_log_path() -> Result<PathBuf, NativeError> {
    Ok(maxima_dir()?.join("wine/last-game-launch.log"))
}

// MAXIMA-LINUX-PORT-MOD: true if feral `gamemoderun` is on PATH. Used to opt
// the game launch into gamemode only when the user actually has it installed.
fn gamemoderun_in_path() -> bool {
    env::var_os("PATH")
        .map(|paths| {
            env::split_paths(&paths).any(|p| p.join("gamemoderun").is_file())
        })
        .unwrap_or(false)
}

fn versions() -> Result<Versions, NativeError> {
    let file = maxima_dir()?.join(VERSION_FILE);
    if !file.exists() {
        return Ok(Versions::default());
    }

    let data = std::fs::read_to_string(file)?;
    Ok(toml::from_str(&data).unwrap_or_default())
}

fn set_versions(versions: Versions) -> Result<(), NativeError> {
    let file = maxima_dir()?.join(VERSION_FILE);
    std::fs::write(file, toml::to_string(&versions)?)?;
    Ok(())
}

pub(crate) async fn check_wine_validity() -> Result<bool, NativeError> {
    // MAXIMA-LINUX-PORT-MOD 2026-05-24: when a custom proton override is
    // active, skip the version comparison against GE-Proton's GitHub release
    // entirely. The user has opted out of auto-management, so neither
    // dependency-versions.toml nor the upstream release tag are relevant.
    // The layout was checked by ensure_proton_routing() / install_wine(), and
    // an auto-detected system Proton is likewise not version-managed against
    // the GitHub release.
    if resolve_effective_proton_path().is_some() {
        return Ok(proton_dir().is_ok());
    }

    if !proton_dir()?.exists() {
        return Ok(false);
    }

    // MAXIMA-LINUX-PORT-MOD 2026-08-15: any managed build that recorded a version
    // counts as installed. Demanding an exact match against the pin sent a
    // working GE-Proton through a re-download for nothing but a version
    // number; the pin decides what a fresh install fetches, not what an existing
    // install has to be. The directory itself was already checked above, so an
    // empty version is the only thing left that means "nothing installed yet".
    // Still no network call here, so a GitHub outage or rate limit cannot
    // influence a launch.
    Ok(!versions()?.proton.trim().is_empty())
}

pub(crate) async fn get_lutris_runtimes() -> Result<Vec<LutrisRuntime>, WineError> {
    let client = reqwest::Client::builder()
        .user_agent("ArmchairDevelopers/Maxima")
        .timeout(std::time::Duration::from_secs(10))
        .build()?;
    let res = client.get("https://lutris.net/api/runtimes").send().await?;
    let res = res.error_for_status()?;
    let data = res.json().await?;
    Ok(data)
}

pub(crate) async fn check_runtime_validity(
    key: &str,
    runtimes: &[LutrisRuntime],
) -> Result<bool, NativeError> {
    let versions = versions()?;
    let version = match key {
        "umu" => &versions.umu,
        "eac_runtime" => &versions.eac_runtime,
        _ => {
            return Err(NativeError::Wine(WineError::UnimplementedRuntime(
                key.to_string(),
            )))
        }
    };
    let path = wine_dir()?.join(key);
    if !path.exists() {
        return Ok(false);
    }
    let runtime_version = runtimes.iter().find(|r| r.name == key);

    Ok(runtime_version.is_some_and(|r| &r.created_at == version))
}

pub(crate) async fn install_runtime(
    key: &str,
    runtimes: &[LutrisRuntime],
) -> Result<(), NativeError> {
    info!("Downloading {key}");
    let runtime = runtimes
        .iter()
        .find(|r| r.name == key)
        .ok_or(NativeError::Wine(WineError::UnimplementedRuntime(
            key.to_string(),
        )))?;
    let mut versions = versions()?;
    let path = wine_dir()?.join(key);
    let runtime_ver = match key {
        "umu" => &mut versions.umu,
        "eac_runtime" => &mut versions.eac_runtime,
        _ => {
            return Err(NativeError::Wine(WineError::UnimplementedRuntime(
                key.to_string(),
            )))
        }
    };

    let res = match ureq::get(&runtime.url)
        .set("User-Agent", "ArmchairDevelopers/Maxima")
        .call()
    {
        Err(err) => return Err(NativeError::Download(DownloadError::Request1(err))),
        Ok(res) => res,
    };

    if res.status() != StatusCode::OK {
        return Err(NativeError::Download(DownloadError::Http(key.to_string())));
    }

    // MAXIMA-LINUX-PORT-MOD: read in chunks so the start dialog can show MB.
    crate::core::launch::set_launch_step(if key == "umu" {
        "Installing the umu runtime"
    } else {
        "Installing the EAC runtime"
    });
    let total = res
        .header("Content-Length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body: Vec<u8> = vec![];
    let mut reader = res.into_reader();
    let mut chunk = vec![0u8; 1 << 20];
    let read = loop {
        match reader.read(&mut chunk) {
            Ok(0) => break Ok(()),
            Ok(n) => {
                body.extend_from_slice(&chunk[..n]);
                set_download_progress(key, body.len() as u64, total);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => break Err(e),
        }
    };
    // Cleared on errors too, or the next launch would show a stale bar.
    clear_download_progress();
    read?;

    if path.exists() {
        remove_dir_all(&path)?;
    }

    create_dir_all(&path)?;

    let data: Box<dyn std::io::Read> = if runtime.url.ends_with(".xz") {
        Box::new(XzDecoder::new(&body[..]))
    } else {
        Box::new(&body[..])
    };

    let archive = Archive::new(data);
    extract_archive(path, archive)?;

    let created_at = runtime.created_at.clone();
    *runtime_ver = created_at;
    set_versions(versions)
}

fn get_wine_release() -> Result<GithubRelease, WineError> {
    Ok(fetch_github_release(
        "GloriousEggroll",
        "proton-ge-custom",
        &format!("tags/{PROTON_TAG}"),
    )?)
}

// MAXIMA-LINUX-PORT-MOD: await a helper child's output with an optional bound.
// Helper wine calls (reg/inject/DIP) are expected to finish on their own; a hung
// wineserver, umu.lock contention or a stuck umu/SLR runtime download would
// otherwise block the launch flow forever (the user just stares at a spinner).
// On timeout the child is SIGKILLed (caller sets kill_on_drop) and a TimedOut
// error surfaces. The game itself (WaitForExitAndRun) passes None and runs untimed.
async fn wait_output_bounded(
    child: tokio::process::Child,
    timeout: Option<std::time::Duration>,
    wine_path: &str,
    arg_log: &str,
) -> Result<std::process::Output, std::io::Error> {
    match timeout {
        None => child.wait_with_output().await,
        Some(d) => match tokio::time::timeout(d, child.wait_with_output()).await {
            Ok(r) => r,
            Err(_) => {
                log::warn!(
                    "wine command '{} {}' exceeded {}s; killing it (likely wineserver hang, \
                     umu.lock contention or a stuck umu/SLR runtime download)",
                    wine_path,
                    arg_log,
                    d.as_secs()
                );
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("wine helper '{arg_log}' timed out after {}s", d.as_secs()),
                ))
            }
        },
    }
}

pub async fn run_wine_command<I: IntoIterator<Item = T>, T: AsRef<OsStr>>(
    arg: T,
    args: Option<I>,
    cwd: Option<PathBuf>,
    want_output: bool,
    command_type: CommandType,
) -> Result<String, NativeError> {
    let proton_path = proton_dir()?;
    let proton_prefix_path = wine_prefix_dir()?;
    let eac_path = eac_dir()?;
    let umu_bin = umu_bin()?;

    let wine_path =
        env::var("MAXIMA_WINE_COMMAND").unwrap_or_else(|_| umu_bin.to_string_lossy().to_string());

    // MAXIMA-LINUX-PORT-MOD (6.4.3 diag): helper invocations (reg/inject/DIP)
    // are expected to finish in seconds. On the Steam Deck each call was
    // observed to take ~5min; measure and surface that so logs show where the
    // launch flow stalls. The game itself (WaitForExitAndRun) runs long
    // legitimately and is excluded below.
    let arg_log = arg.as_ref().to_string_lossy().into_owned();
    let call_started = std::time::Instant::now();

    // MAXIMA-LINUX-PORT-MOD: bound the helper calls so a hung wineserver,
    // umu.lock contention or a stuck umu/SLR runtime download fails cleanly
    // instead of hanging the launch forever. 600s is generous on purpose: a
    // fresh Steam Deck's first call legitimately downloads the umu SLR runtime
    // (~300MB) and unpacks GE-Proton, which can take minutes on slow links;
    // the bound only catches a true deadlock. Tune via KYBER_WINE_HELPER_TIMEOUT_SECS.
    // The game launch (WaitForExitAndRun) is never timed.
    let helper_timeout = if matches!(command_type, CommandType::WaitForExitAndRun) {
        None
    } else {
        let secs = env::var("KYBER_WINE_HELPER_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|s| *s > 0)
            .unwrap_or(600);
        Some(std::time::Duration::from_secs(secs))
    };

    // MAXIMA-LINUX-PORT-MOD: wrap the actual game launch in `gamemoderun`
    // when feral gamemode is installed. Only WaitForExitAndRun is the game
    // (reg.exe/DIP/inject use Run/RunInPrefix), so scoping it to the game
    // process keeps gamemode tied to the match lifetime instead of leaking
    // into the long-lived launcher. KYBER_DISABLE_GAMEMODE=1 opts out.
    // The LD_PRELOAD="" set in the env chain below lands on gamemoderun,
    // which then adds only libgamemodeauto.so before exec'ing umu-run, so
    // umu-run still sees no inherited host preloads, just gamemode's own.
    let use_gamemode = matches!(command_type, CommandType::WaitForExitAndRun)
        && !env_flag("KYBER_DISABLE_GAMEMODE")
        && gamemoderun_in_path();

    // Create command with all necessary wine env variables
    let mut binding = if use_gamemode {
        let mut c = Command::new("gamemoderun");
        c.arg(&wine_path);
        c
    } else {
        Command::new(wine_path.clone())
    };
    // MAXIMA-LINUX-PORT-MOD: detach stdin so Wine does not spawn a
    // wineconsole for console-subsystem helpers like wine-helper.exe.
    // Wine treats an inherited terminal-stdin as "interactive user
    // present" and pops up a black console window; Stdio::null keeps
    // those helpers headless.
    binding.stdin(Stdio::null());

    // MAXIMA-LINUX-PORT-MOD 2026-08-12: drop the host's per-category locale
    // variables. LC_ALL below already overrides them for everything the game
    // does, but pressure-vessel's pv-locale-gen reads every LC_* it can find and
    // generates that locale inside the container on every single launch. On a
    // German desktop LC_ADDRESS=de_DE.UTF-8 survived LC_ALL and cost a locale
    // build per start for a locale nothing then used. LANGUAGE goes too, it is
    // gettext's list and carries the same de_DE. LANG and LC_ALL are set below.
    for (key, _) in env::vars_os() {
        if let Some(name) = key.to_str() {
            if (name.starts_with("LC_") && name != "LC_ALL") || name == "LANGUAGE" {
                binding.env_remove(name);
            }
        }
    }

    let mut child = binding
        .env("WINEPREFIX", proton_prefix_path)
        .env("GAMEID", "umu-0")
        .env("PROTON_VERB", &command_type.to_string())
        .env("PROTONPATH", proton_path)
        .env("STORE", "ea")
        .env("PROTON_EAC_RUNTIME", eac_path)
        .env("WINEDEBUG", "fixme-all")
        .env("LD_PRELOAD", "") // Fixes some log errors for some games
        // MAXIMA-LINUX-PORT-MOD: force en-US so Wine's prefix initialisation
        // writes Locale=00000409 instead of reading $LANG (e.g. de_DE → 00000407).
        // Both LANG and LC_ALL are set: Wine reads LANG for GetUserDefaultLCID()
        // during prefix init; LC_ALL covers glibc-level locale calls inside
        // pressure-vessel.
        .env("LANG", "en_US.UTF-8")
        .env("LC_ALL", "en_US.UTF-8")
        .arg(arg);

    if !wine_path.ends_with("umu-run") {
        // wsock32 is used as a proxy for Northstar (Titanfall 2). TODO: provide user-facing option for this!
        child = child.env(
            "WINEDLLOVERRIDES",
            "CryptBase,wsock32,bcrypt,dxgi,d3d11,d3d12,d3d12core=n,b;winemenubuilder.exe=d",
        );
    }

    // MAXIMA-LINUX-PORT-MOD: opt-in workaround for the
    // `winegstreamer_create_color_converter` Wine abort in GE-Proton 10.x
    // triggered by EA App's embedded browser on systems without complete
    // system GStreamer plugins. Users hit by the abort can set
    // KYBER_DISABLE_WINEGSTREAMER=1 to disable winegstreamer.dll inside
    // the Proton prefix. The EA App login splash video stays silent but
    // the launch flow completes. PROTON_DLL_OVERRIDES is the umu/Proton
    // friendly variant that gets merged with the Proton built-in
    // overrides rather than replacing them.
    if env_flag("KYBER_DISABLE_WINEGSTREAMER") {
        child = child.env("PROTON_DLL_OVERRIDES", "winegstreamer=d");
    }

    // MAXIMA-LINUX-PORT-MOD (6.4.3): only show umu's zenity progress dialog for
    // the actual game launch. The locale-setup reg.exe calls and the inject
    // helper each spawn umu-run too; with UMU_ZENITY on every call they flashed
    // a "downloading umu runtime" dialog repeatedly (seen 5x on a normal Ubuntu
    // launch). Scope it to the real launch so only that shows progress.
    if matches!(command_type, CommandType::WaitForExitAndRun) {
        child = child.env("UMU_ZENITY", "1");
    }
    // MAXIMA-LINUX-PORT-MOD (6.4.3): stop umu re-checking/re-validating its
    // Steam-Linux-Runtime on every invocation. The runtime installs once; the
    // repeated update check is what re-popped the dialog (and loops forever on
    // slow links, the Steam Deck blocker). User-overridable via the env var.
    if env::var_os("UMU_RUNTIME_UPDATE").is_none() {
        child = child.env("UMU_RUNTIME_UPDATE", "0");
    }

    if let Some(arguments) = args {
        child = child.args(arguments);
    }

    if let Some(cwd) = cwd {
        child.current_dir(cwd);
    }

    let status: ExitStatus;
    let mut output_str = String::new();

    // MAXIMA-LINUX-PORT-MOD: diagnostic capture of the actual game launch.
    // WaitForExitAndRun normally nulls stdout and only surfaces stderr on a
    // non-zero exit; the BF2 stub exits 0 even when the real game never spawns,
    // so the Proton/Wine reason is lost. When KYBER_GAME_LOG is set, mirror
    // stdout+stderr into a file the launcher reads on game-stop and forwards
    // into log.txt. Bounded: this call returns when the stub exits (~14s),
    // not for the whole play session.
    let game_log = matches!(command_type, CommandType::WaitForExitAndRun)
        && env::var("KYBER_GAME_LOG")
            .map(|v| !v.is_empty() && v != "0")
            .unwrap_or(false);

    if game_log {
        let path = game_launch_log_path()?;
        let out = std::fs::File::create(&path)?;
        let err = out.try_clone()?;
        status = child
            .stdout(Stdio::from(out))
            .stderr(Stdio::from(err))
            .spawn()?
            .wait()
            .await?;
    } else if want_output {
        child
            .stdout(Stdio::piped())
            // MAXIMA-LINUX-PORT-MOD: stderr is dropped on success (Wine fixme
            // noise) and its tail goes into the error on failure.
            .stderr(Stdio::piped());
        if helper_timeout.is_some() {
            child.kill_on_drop(true);
        }
        let spawned = child.spawn()?;
        let output = wait_output_bounded(spawned, helper_timeout, &wine_path, &arg_log).await?;
        status = output.status;
        output_str = if status.success() {
            String::from_utf8_lossy(&output.stdout).to_string()
        } else {
            let tail = &output.stderr[output.stderr.len().saturating_sub(4096)..];
            String::from_utf8_lossy(tail).to_string()
        };
    } else {
        // MAXIMA-LINUX-PORT-MOD: capture stderr only for failure diagnostics.
        // Stdout stays null (no useful stdout in the inject path; surfacing
        // Wine fixme spam on systems where this branch succeeds silently
        // would only pollute logs). On systems where the helper crashes
        // (e.g. CachyOS exit 101) the captured stderr is surfaced through
        // WineError::Command::output below so launcher logs show the real
        // Wine error instead of an empty string.
        child.stdout(Stdio::null()).stderr(Stdio::piped());
        if helper_timeout.is_some() {
            child.kill_on_drop(true);
        }
        let spawned = child.spawn()?;
        let output = wait_output_bounded(spawned, helper_timeout, &wine_path, &arg_log).await?;
        status = output.status;
        if !status.success() {
            output_str = String::from_utf8_lossy(&output.stderr).to_string();
        }
    };

    let call_secs = call_started.elapsed().as_secs();
    if !matches!(command_type, CommandType::WaitForExitAndRun) && call_secs > 60 {
        log::warn!(
            "wine command '{} {}' took {}s (exit {}) - umu runtime bootstrap, \
             umu.lock contention or a wineserver hang is likely blocking the launch flow",
            wine_path,
            arg_log,
            call_secs,
            status,
        );
    }

    if !status.success() {
        return Err(NativeError::Wine(WineError::Command {
            output: output_str,
            exit: status,
        }));
    }

    Ok(output_str.to_string())
}

pub(crate) async fn install_wine() -> Result<(), NativeError> {
    // MAXIMA-LINUX-PORT-MOD 2026-05-24: skip auto-download entirely when the
    // user has set a custom proton path. The default-managed directory in
    // ~/.local/share/maxima/wine/proton is intentionally left untouched as a
    // recovery fallback (user can clear the override and get back to a
    // working default without a re-download).
    if let Some(custom) = resolve_custom_proton_path() {
        if is_valid_proton_layout(&custom) {
            info!("Using custom proton at {:?}, skipping GE-Proton download", custom);
            return Ok(());
        }
        // Invalid custom path: surface as hard error rather than silently
        // pulling 600MB from GitHub behind the user's back.
        return Err(NativeError::Wine(WineError::CustomProtonInvalid(custom)));
    }

    // MAXIMA-LINUX-PORT-MOD 2026-06-07: no user custom path, but a system
    // Proton was auto-detected (already layout-validated): route to it
    // and skip the download. Unlike the user-custom branch this never hard-
    // errors; if detection ever returns a bad path we simply fall through to
    // the download below.
    if let Some(auto) = auto_detect_system_proton() {
        if is_valid_proton_layout(&auto) {
            info!(
                "Using auto-detected system proton at {:?}, skipping GE-Proton download",
                auto
            );
            return Ok(());
        }
    }

    let release = get_wine_release()?;
    let asset = match release.assets.iter().find(|x| is_proton_asset(&x.name)) {
        Some(asset) => asset,
        None => return Err(NativeError::Wine(WineError::Fetch)),
    };

    let dir = maxima_dir()?.join("downloads");
    create_dir_all(&dir)?;

    let path = dir.join(&asset.name);
    github_download_asset(asset, &path)?;
    extract_wine(&path)?;

    let mut versions = versions()?;
    versions.proton = release.tag_name;
    set_versions(versions)?;

    if let Err(err) = remove_file(&path) {
        warn!("Failed to delete {:?} - {:?}", path, err);
    }

    let _ = run_wine_command("", None::<[&str; 0]>, None, false, CommandType::Run).await;

    Ok(())
}

fn extract_wine(archive_path: &PathBuf) -> Result<(), NativeError> {
    info!("Extracting proton...");

    // MAXIMA-LINUX-PORT-MOD 2026-05-24: always extract into the default
    // auto-managed path, NEVER into a user-supplied custom path. Without
    // this, install_wine would wipe the user's external proton install via
    // the remove_dir_all() below (Bug-Hunter #7). install_wine() already
    // early-returns when custom is active, but extract_wine is defense-in-
    // depth in case extract_wine is ever called directly.
    let dir = default_proton_dir()?;
    if dir.exists() {
        remove_dir_all(&dir)?;
    }

    create_dir_all(&dir)?;

    let archive_file = File::open(archive_path)?;
    let archive_decoder = GzDecoder::new(archive_file);
    let archive = Archive::new(archive_decoder);
    extract_archive(dir, archive)
}

fn extract_archive<R: Read + Sized>(
    dir: PathBuf,
    mut archive: Archive<R>,
) -> Result<(), NativeError> {
    for entry in archive.entries()? {
        let mut entry = entry?;
        let entry_path = entry.path()?;

        let next = match entry_path.components().next() {
            Some(next) => next,
            None => {
                return Err(NativeError::PathComponentNext(entry_path.clone().into()));
            }
        };
        let destination_path = dir.join(entry_path.strip_prefix(next)?);
        if let Some(parent_dir) = destination_path.parent() {
            create_dir_all(parent_dir)?;
        }

        entry.unpack(destination_path)?;
    }

    Ok(())
}

/// Sets up the Wine prefix registry entries that EA / Origin / BF2 require
/// before launch.
///
/// Originally this wrote a `.reg` file and invoked `regedit` once. That
/// approach was unreliable on Linux because:
///   1. `regedit` started inside the umu pressure-vessel container did not
///      always run protonfixes, leaving the Origin Games keys partially
///      configured.
///   2. The `.reg` import did not honour the WoW6432Node redirector, so
///      32-bit Origin clients could not find the `Origin Games\1035052`
///      key (BF2's catalog ID).
///   3. Without a `Locale` value under that key, `GetUserDefaultLCID()`
///      reported the host's locale (e.g. `de_DE`) and BF2's entitlement
///      check aborted launch with "The title is installed in a language
///      that you are not entitled to play".
///
// MAXIMA-LINUX-PORT-MOD (6.4.3): file-based pre-flight for the registry
// setup. The launcher patches user.reg/system.reg directly before every
// launch (patch_wine_registry_for_bf2 in linux_setup.rs, only when no
// wineserver is running). When those files already carry every entry that
// setup_wine_registry would write, the whole reg.exe batch is redundant.
// Verifying that via `reg query` costs one umu/wine round-trip per key,
// and on the Steam Deck each of those calls was observed to hang ~5min,
// which made the launch flow take >90min and never reach the game.
// Reading the files costs milliseconds and needs no wine at all.

// MAXIMA-LINUX-PORT-MOD: only a wineserver for our own prefix holds our registry
// in memory, so a Steam game or Lutris running next to Kyber must not force the
// slow umu path. A wineserver whose prefix cannot be read counts as ours, which
// only costs time.
pub fn wineserver_running() -> bool {
    let Ok(out) = std::process::Command::new("pgrep").args(["-x", "wineserver"]).output() else {
        return false;
    };
    let Some(ours) = wine_prefix_dir().ok().and_then(|p| p.canonicalize().ok()) else {
        return !out.stdout.is_empty();
    };
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .any(|pid| wineserver_prefix(pid).map_or(true, |p| p == ours))
}

// None when the process is gone, hides its environment or has no usable
// WINEPREFIX. A relative one is relative to the wineserver's cwd, not ours.
fn wineserver_prefix(pid: &str) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let env = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    let prefix = env.split(|b| *b == 0).find_map(|kv| kv.strip_prefix(b"WINEPREFIX="))?;
    let prefix = Path::new(OsStr::from_bytes(prefix));
    if !prefix.is_absolute() {
        return None;
    }
    prefix.canonicalize().ok()
}

// Section-aware check for a "Name"="Value" line in Wine .reg file text.
// Case-insensitive on the section header AND the line: Wine writes 32-bit
// redirects as Software\\Wow6432Node\\... while the launcher's direct file
// patch writes Software\\WoW6432Node\\...; both coexist as separate text
// sections and merge case-insensitively when Wine loads the file. Exact
// header matching (no substring contains) avoids false hits like
// [Software\\Origin Games\\...] matching a [Software\\Origin] probe.
fn reg_file_section_has_value(content: &str, section: &str, name: &str, value: &str) -> bool {
    let section_lc = section.to_lowercase();
    let needle_lc = format!("\"{}\"=\"{}\"", name, value).to_lowercase();
    let mut in_section = false;
    for line in content.lines() {
        if line.starts_with('[') {
            in_section = match line.find(']') {
                Some(end) => line[1..end].to_lowercase() == section_lc,
                None => false,
            };
            continue;
        }
        if in_section && line.trim().to_lowercase() == needle_lc {
            return true;
        }
    }
    false
}

// Checks that every entry setup_wine_registry would write is already in
// user.reg/system.reg. /reg:32 HKLM entries are accepted in either the
// Wow6432Node view (where a real reg add lands) or the nominal path (where
// the launcher's file patch writes them) - the point of the check is "the
// locale/Origin state BF2 needs is present", not which writer put it there.
fn verify_registry_files_for_bf2() -> bool {
    let prefix = match wine_prefix_dir() {
        Ok(p) => p,
        Err(_) => return false,
    };
    let user = match std::fs::read_to_string(prefix.join("user.reg")) {
        Ok(c) => c,
        Err(_) => return false,
    };
    let system = match std::fs::read_to_string(prefix.join("system.reg")) {
        Ok(c) => c,
        Err(_) => return false,
    };

    type FileCheck = (&'static str, &'static [&'static str], &'static str, &'static str);
    const USER_CHECKS: &[FileCheck] = &[
        ("user.reg", &[r"Control Panel\\International"], "Locale", "00000409"),
        ("user.reg", &[r"Control Panel\\International"], "LocaleName", "en-US"),
        ("user.reg", &[r"Control Panel\\International"], "sLanguage", "ENU"),
        ("user.reg", &[r"Software\\Valve\\Steam"], "language", "english"),
        ("user.reg", &[r"Environment"], "LANG", "en_US.UTF-8"),
        ("user.reg", &[r"Environment"], "LC_ALL", "en_US.UTF-8"),
    ];
    const SYSTEM_CHECKS: &[FileCheck] = &[
        (
            "system.reg",
            &[r"Software\\Electronic Arts\\EA Desktop"],
            "InstallSuccessful",
            "true",
        ),
        (
            "system.reg",
            &[r"Software\\Wow6432Node\\Origin", r"Software\\Origin"],
            "ClientPath",
            "C:/Windows/System32/conhost.exe",
        ),
        (
            "system.reg",
            &[r"Software\\Wow6432Node\\Origin", r"Software\\Origin"],
            "InstallSuccessful",
            "true",
        ),
        (
            "system.reg",
            &[
                r"Software\\Wow6432Node\\Origin Games\\1035052",
                r"Software\\Origin Games\\1035052",
            ],
            "locale",
            "en_US",
        ),
        (
            "system.reg",
            &[
                r"Software\\Wow6432Node\\Origin Games\\1035052",
                r"Software\\Origin Games\\1035052",
            ],
            "displayname",
            "STAR WARS Battlefront II",
        ),
    ];

    for (file, sections, name, value) in USER_CHECKS.iter().chain(SYSTEM_CHECKS.iter()) {
        let content = if *file == "user.reg" { &user } else { &system };
        let found = sections
            .iter()
            .any(|s| reg_file_section_has_value(content, s, name, value));
        if !found {
            log::info!(
                "registry file pre-flight: {} missing [{}] {}={}",
                file,
                sections[0],
                name,
                value,
            );
            return false;
        }
    }
    true
}

// MAXIMA-LINUX-PORT-MOD: REGEDIT4 text for the 64-bit reg.exe. A /reg:32 entry
// under HKLM\Software is written to Software\Wow6432Node, where /reg:32 lands
// too. Wine's `reg import` returns 0 even for a malformed line, so the format is
// covered by a test. None for anything this mapping does not cover.
fn reg_import_text(entries: &[(&str, &str, &str, &str)]) -> Option<String> {
    let esc = |s: &str| s.replace('\\', r"\\").replace('"', "\\\"");
    let mut text = String::from("REGEDIT4\r\n");
    for (key, name, data, view) in entries {
        let key = match (key.strip_prefix(r"HKLM\"), key.strip_prefix(r"HKCU\")) {
            (Some(rest), _) => format!(r"HKEY_LOCAL_MACHINE\{rest}"),
            (_, Some(rest)) => format!(r"HKEY_CURRENT_USER\{rest}"),
            _ => return None,
        };
        let key = match *view {
            "/reg:64" => key,
            "/reg:32" => key
                .strip_prefix(r"HKEY_LOCAL_MACHINE\Software\")
                .map(|rest| format!(r"HKEY_LOCAL_MACHINE\Software\Wow6432Node\{rest}"))?,
            _ => return None,
        };
        text += &format!("\r\n[{key}]\r\n\"{}\"=\"{}\"\r\n", esc(name), esc(data));
    }
    Some(text)
}

// The given entry, the file's last one, is read back: if it went in, all did.
async fn import_registry(
    text: &str,
    (key, name, data, view): (&str, &str, &str, &str),
) -> Result<(), NativeError> {
    let prefix = wine_prefix_dir()?;
    // A prefix umu has not set up yet is left to the per-entry loop.
    if !prefix.join("system.reg").exists() {
        return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "prefix not set up yet").into());
    }
    let file_name = format!("kyber-registry-{}.reg", std::process::id());
    let file = prefix.join("drive_c/windows/temp").join(&file_name);
    if let Some(dir) = file.parent() {
        create_dir_all(dir)?;
    }
    std::fs::write(&file, text)?;
    let win_file = format!(r"C:\windows\temp\{file_name}");
    let result = run_wine_command(
        "reg",
        Some(vec!["import", win_file.as_str()]),
        None,
        false,
        CommandType::Run,
    )
    .await;
    remove_file(&file).ok();
    result?;

    let out = run_wine_command(
        "reg",
        Some(vec!["query", key, "/v", name, view]),
        None,
        true,
        CommandType::Run,
    )
    .await?;
    if out.lines().any(|l| l.contains(name) && l.contains(data)) {
        Ok(())
    } else {
        Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "imported values not found").into())
    }
}

/// Each `reg add` invocation is routed through the same wine command
/// runner used for the actual game launch, so it inherits umu-run +
/// protonfixes and writes into the shared Wine prefix.
pub async fn setup_wine_registry() -> Result<(), NativeError> {
    // (key, value-name, value-data, [/reg:32 | /reg:64])
    type RegEntry = (&'static str, &'static str, &'static str, &'static str);
    const ENTRIES: &[RegEntry] = &[
        (
            r"HKLM\Software\Electronic Arts\EA Desktop",
            "InstallSuccessful",
            "true",
            "/reg:64",
        ),
        (
            r"HKLM\Software\Origin",
            "ClientPath",
            "C:/Windows/System32/conhost.exe",
            "/reg:32",
        ),
        (
            r"HKLM\Software\Origin",
            "InstallSuccessful",
            "true",
            "/reg:32",
        ),
        // BF2 catalog ID 1035052: locale + displayname under Origin Games.
        // Both /reg:32 and /reg:64 are needed because the game and the
        // Origin shim disagree on which view they read from.
        (
            r"HKLM\Software\Origin Games\1035052",
            "locale",
            "en_US",
            "/reg:32",
        ),
        (
            r"HKLM\Software\Origin Games\1035052",
            "displayname",
            "STAR WARS Battlefront II",
            "/reg:32",
        ),
        // MAXIMA-LINUX-PORT-MOD: explicitly set the en-US locale values after
        // Wine's own prefix init (which reads $LANG → de_DE → 00000407).
        // Must be the LAST entries so they win over any prior value in user.reg.
        //
        // Locale / LocaleName: fix GetUserDefaultLCID() and GetUserDefaultLocaleName().
        // sLanguage: fix GetSystemDefaultUILanguage() which reads this value
        //   directly (not the numeric Locale field).
        // WoW6432Node duplicate: BF2 is a 32-bit process. /reg:32 should
        //   redirect writes to WoW6432Node, but Wine's redirection is not
        //   perfectly reliable; writing both views guarantees BF2 finds en_US.
        (
            r"HKCU\Control Panel\International",
            "Locale",
            "00000409",
            "/reg:64",
        ),
        (
            r"HKCU\Control Panel\International",
            "LocaleName",
            "en-US",
            "/reg:64",
        ),
        (
            r"HKCU\Control Panel\International",
            "sLanguage",
            "ENU",
            "/reg:64",
        ),
        (
            r"HKLM\Software\WoW6432Node\Origin Games\1035052",
            "locale",
            "en_US",
            "/reg:64",
        ),
        (
            r"HKLM\Software\WoW6432Node\Origin Games\1035052",
            "displayname",
            "STAR WARS Battlefront II",
            "/reg:64",
        ),
        // MAXIMA-LINUX-PORT-MOD: EASteamProxy reads HKCU\Software\Valve\Steam\language
        // and passes it as locale=<lang> to BF2 at launch time. On a German system this
        // key contains "german" (written by Steam or appmanifest_1237950.acf), which
        // causes the "language not entitled" error even after all International patches.
        // Must be last so it overwrites any value Steam or Wine wrote earlier.
        (
            r"HKCU\Software\Valve\Steam",
            "language",
            "english",
            "/reg:64",
        ),
        // MAXIMA-LINUX-PORT-MOD: HKCU\Environment is read by Wine on session
        // start and propagates as a Win32 process environment variable. Setting
        // LANG/LC_ALL here means every wine sub-process the bootstrap → umu →
        // Proton → BF2 chain spawns sees en_US.UTF-8 even if the host process
        // was started with a German locale. Pressure-vessel filters Linux env
        // vars (see memory `feedback_kyber_pressure_vessel_env.md`); this
        // registry path is the documented escape hatch.
        (
            r"HKCU\Environment",
            "LANG",
            "en_US.UTF-8",
            "/reg:64",
        ),
        (
            r"HKCU\Environment",
            "LC_ALL",
            "en_US.UTF-8",
            "/reg:64",
        ),
    ];

    // Critical entries: if any of these fail we abort the whole launch
    // because BF2 will crash with the language-entitlement error and the
    // user has no signal as to why. Non-critical entries (#1-#3 above)
    // continue as warnings.
    const CRITICAL_KEYS: &[&str] = &[
        // BF2 catalog Origin Games\1035052
        "locale",
        "displayname",
        // HKCU\Control Panel\International
        "Locale",
        "LocaleName",
        "sLanguage",
        // HKCU\Software\Valve\Steam
        "language",
    ];

    // MAXIMA-LINUX-PORT-MOD: also replaces a finished runtime install step.
    crate::core::launch::set_launch_step("Checking the Wine registry");

    // MAXIMA-LINUX-PORT-MOD (6.4.3): file-based pre-flight first. When no
    // wineserver is running, user.reg/system.reg are authoritative (Wine only
    // diverges from them while a server holds the registry in memory) and the
    // launcher's direct file patch has already run. If every entry is present,
    // skip the reg.exe batch without a single wine/umu call - on the Steam
    // Deck each such call hung ~5min and the 19-call batch blocked the launch
    // for >90min. With a live wineserver the behaviour below is unchanged.
    if !wineserver_running() && verify_registry_files_for_bf2() {
        log::info!(
            "setup_wine_registry: user.reg/system.reg already contain all {} entries \
             (file pre-flight, no wineserver) - skipping reg setup entirely",
            ENTRIES.len()
        );
        return Ok(());
    }

    // MAXIMA-LINUX-PORT-MOD: the first umu call below creates the prefix and,
    // on a fresh install, downloads the Steam runtime before that.
    #[cfg(target_os = "linux")]
    if umu_steamrt3_dir().is_some_and(|d| !d.exists()) {
        crate::core::launch::set_launch_step("Downloading the Steam runtime (first launch only)");
    } else if !wine_prefix_dir()?.join("system.reg").exists() {
        crate::core::launch::set_launch_step("Preparing the Wine prefix (first launch only)");
    }

    // Pre-flight: skip the expensive 15-reg-add loop entirely if a quick
    // 4-key verify shows the locale-critical state is already correct.
    // Each reg.exe spawn round-trips through umu-run + pressure-vessel
    // (~3s); skipping turns a ~50s warm-launch overhead into ~12s.
    log::info!(
        "setup_wine_registry: reg runner = {}",
        env::var("MAXIMA_WINE_COMMAND").unwrap_or_else(|_| "umu-run (MAXIMA_WINE_COMMAND unset)".into())
    );
    log::info!(
        "setup_wine_registry: pre-flight verifying {} critical locale keys...",
        CRITICAL_KEYS.len()
    );
    if verify_locale_is_english().await {
        log::info!(
            "setup_wine_registry: all critical locale keys already correct, \
             skipping {} reg-add entries (saves ~50s of umu-run overhead)",
            ENTRIES.len()
        );
        return Ok(());
    }
    log::info!(
        "setup_wine_registry: pre-flight verify found mismatches, \
         applying full set of {} reg add entries",
        ENTRIES.len()
    );

    // MAXIMA-LINUX-PORT-MOD: one `reg import` instead of 13 umu round-trips of
    // ~3 s each. If it cannot run, the per-entry loop below does the work as before.
    if let Some(text) = reg_import_text(ENTRIES) {
        crate::core::launch::set_launch_step("Writing the Wine registry");
        match import_registry(&text, ENTRIES[ENTRIES.len() - 1]).await {
            Ok(()) => {
                log::info!(
                    "setup_wine_registry: done ({} entries via reg import)",
                    ENTRIES.len()
                );
                return Ok(());
            }
            Err(err) => log::warn!(
                "setup_wine_registry: reg import failed ({err}), writing entries one by one"
            ),
        }
    }

    let mut failures: Vec<&str> = Vec::new();
    let mut critical_failures: Vec<&str> = Vec::new();
    for (i, (key, name, data, view)) in ENTRIES.iter().enumerate() {
        crate::core::launch::set_launch_step(&format!(
            "Writing the Wine registry ({}/{})",
            i + 1,
            ENTRIES.len()
        ));
        // Place /reg:VIEW *before* /f. Some Wine versions of reg.exe accept
        // the trailing form, others ignore the view selector silently and
        // write to the wrong hive.
        let result = run_wine_command(
            "reg",
            Some(vec!["add", key, "/v", name, view, "/d", data, "/f"]),
            None,
            false,
            CommandType::Run,
        )
        .await;

        match result {
            Ok(_) => {
                log::debug!("reg add OK: [{}] {}={} ({})", key, name, data, view);
            }
            Err(err) => {
                log::error!(
                    "reg add FAILED for [{}] {}={} ({}): {err}",
                    key,
                    name,
                    data,
                    view,
                );
                failures.push(name);
                if CRITICAL_KEYS.contains(name) {
                    critical_failures.push(name);
                }
            }
        }
    }

    if !failures.is_empty() {
        log::warn!(
            "{}/{} Wine registry entries failed: {:?}. \
             Non-critical failures continue; critical failures abort below.",
            failures.len(),
            ENTRIES.len(),
            failures,
        );
    }

    if !critical_failures.is_empty() {
        log::error!(
            "Aborting launch: {} CRITICAL registry entries failed: {:?}. \
             BF2 would crash with the language-entitlement error.",
            critical_failures.len(),
            critical_failures,
        );
        return Err(NativeError::Io(std::io::Error::new(
            std::io::ErrorKind::Other,
            format!(
                "setup_wine_registry: {} critical entries failed: {:?}",
                critical_failures.len(),
                critical_failures,
            ),
        )));
    }

    log::info!("setup_wine_registry: done ({} entries OK)", ENTRIES.len() - failures.len());
    Ok(())
}

/// Probe what BF2 would actually see when it queries the locale-critical
/// keys. Logs the live values of the four most-important keys and warns
/// if any look German/host-locale-derived. Best-effort: a `reg query`
/// failure is treated as a missing/wrong key (returns false) rather
/// than aborting the launch.
///
/// Returns `true` only if all four critical keys resolved cleanly and
/// each value contained the expected English token. `setup_wine_registry()`
/// uses this as a pre-flight to skip its 15 reg adds on warm launches
/// (~3s each via umu-run).
pub async fn verify_locale_is_english() -> bool {
    type ProbeKey = (&'static str, &'static str, &'static str);
    const PROBES: &[ProbeKey] = &[
        (r"HKCU\Control Panel\International", "Locale", "00000409"),
        (r"HKCU\Control Panel\International", "LocaleName", "en-US"),
        (r"HKCU\Control Panel\International", "sLanguage", "ENU"),
        (r"HKCU\Software\Valve\Steam", "language", "english"),
    ];

    let mut all_match = true;

    for (key, name, expected) in PROBES {
        let result = run_wine_command(
            "reg",
            Some(vec!["query", key, "/v", name]),
            None,
            true,
            CommandType::Run,
        )
        .await;

        match result {
            Ok(output) => {
                // Empty stdout with exit 0 means the wine command very likely
                // never executed (degraded umu run, swallowed bootstrap error)
                // rather than "key missing" - log it as its own case.
                if output.trim().is_empty() {
                    log::warn!(
                        "locale verify: empty reg query output for [{}] {} - \
                         the wine command may not have executed; treating as mismatch",
                        key,
                        name,
                    );
                    all_match = false;
                    continue;
                }
                let line_with_value = output
                    .lines()
                    .find(|l| l.contains(name))
                    .unwrap_or("(not found)");
                let trimmed = line_with_value.trim();
                if trimmed.contains(expected) {
                    log::info!(
                        "locale verify OK: [{}] {} -> {}",
                        key,
                        name,
                        trimmed,
                    );
                } else {
                    log::warn!(
                        "locale verify MISMATCH: [{}] {} -> {} (expected to contain '{}')",
                        key,
                        name,
                        trimmed,
                        expected,
                    );
                    all_match = false;
                }
            }
            Err(err) => {
                log::warn!(
                    "locale verify failed for [{}] {}: {err}",
                    key,
                    name,
                );
                all_match = false;
            }
        }
    }

    all_match
}

pub type WineRegistry = HashMap<String, String>;

lazy_static! {
    static ref MX_WINE_REGISTRY: Mutex<WineRegistry> = Mutex::new(WineRegistry::new());
}

async fn parse_wine_registry(file_path: &str) -> WineRegistry {
    let mut registry_map = MX_WINE_REGISTRY.lock().await;
    if !registry_map.is_empty() {
        return registry_map.clone();
    }

    let file = tokio::fs::File::open(file_path)
        .await
        .expect("Could not open file");
    let reader = BufReader::new(file);
    let mut current_section = String::new();

    let mut lines = reader.lines();
    while let Some(line) = lines.next_line().await.expect("Failed to read file") {
        let trimmed_line = line.trim();

        if trimmed_line.starts_with('[') && trimmed_line.contains(']') {
            if let Some(end) = trimmed_line.find(']') {
                current_section = trimmed_line[1..end].to_string();
            }
        } else if trimmed_line.contains('=') && trimmed_line.starts_with('"') {
            let parts: Vec<&str> = trimmed_line.splitn(2, '=').collect();
            if parts.len() == 2 {
                let key = parts[0].trim_matches('"').to_string();
                let value = parts[1].trim_matches('"').to_string();
                let full_key = format!("{}\\{}", current_section, key).replace("\\\\", "\\");
                registry_map.insert(full_key.to_lowercase(), value);
            }
        }
    }

    registry_map.clone()
}

pub async fn parse_mx_wine_registry() -> Result<WineRegistry, NativeError> {
    // MAXIMA-LINUX-PORT-MOD: no system.reg yet (first launch) means an empty
    // registry, not an error, otherwise the launcher shows "Game not installed".
    let path = wine_prefix_dir()?.join("system.reg");
    if !path.exists() {
        return Ok(HashMap::new());
    }

    Ok(parse_wine_registry(path.safe_str()?).await)
}

pub async fn invalidate_mx_wine_registry() {
    MX_WINE_REGISTRY.lock().await.clear();
}

fn normalize_key(key: &str) -> String {
    let lower_key = key.to_lowercase();
    if lower_key.starts_with("hkey_local_machine\\") {
        lower_key
            .trim_start_matches("hkey_local_machine\\")
            .to_string()
    } else {
        lower_key
    }
}

pub async fn get_mx_wine_registry_value(query_key: &str) -> Result<Option<String>, RegistryError> {
    let registry_map = parse_mx_wine_registry().await?;
    let normalized_query_key = normalize_key(query_key);

    let value = if let Some(value) = registry_map.get(&normalized_query_key) {
        Some(value.clone())
    } else {
        let wow6432_query_key =
            normalized_query_key.replace("software\\", "software\\wow6432node\\");
        registry_map.get(&wow6432_query_key).cloned()
    };

    Ok(value.map(|x| x.replace("Z:", "").replace("\\", "/")))
}

// MAXIMA-LINUX-PORT-MOD 2026-08-12: the two decisions that broke every
// auto-managed install when GE-Proton11-4 renamed its release asset.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wineserver_prefix_reads_another_process() {
        let dir = std::env::temp_dir();
        const MARKER: &[u8] = b"MAXIMA_TEST_EXECED=1";
        let spawn = |prefix: Option<&Path>| {
            let mut cmd = std::process::Command::new("sleep");
            cmd.arg("5").env_remove("WINEPREFIX").env("MAXIMA_TEST_EXECED", "1");
            if let Some(p) = prefix {
                cmd.env("WINEPREFIX", p);
            }
            let child = cmd.spawn().unwrap();
            // spawn() can return while the child is still inside exec.
            let environ = format!("/proc/{}/environ", child.id());
            for _ in 0..200 {
                if std::fs::read(&environ).is_ok_and(|e| e.windows(MARKER.len()).any(|w| w == MARKER)) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            child
        };
        let mut with = spawn(Some(&dir));
        let mut without = spawn(None);
        let mut relative = spawn(Some(Path::new(".")));
        assert_eq!(wineserver_prefix(&with.id().to_string()), dir.canonicalize().ok());
        assert_eq!(wineserver_prefix(&without.id().to_string()), None);
        assert_eq!(wineserver_prefix(&relative.id().to_string()), None);
        with.kill().ok();
        without.kill().ok();
        relative.kill().ok();
    }

    #[test]
    fn reg_import_text_maps_views_and_escapes() {
        let text = reg_import_text(&[
            (r"HKLM\Software\Origin", "ClientPath", r#"C:\a "b""#, "/reg:32"),
            (r"HKLM\Software\WoW6432Node\Origin Games\1", "locale", "en_US", "/reg:64"),
            (r"HKCU\Environment", "LANG", "en_US.UTF-8", "/reg:64"),
        ])
        .unwrap();
        assert_eq!(
            text,
            "REGEDIT4\r\n\
             \r\n[HKEY_LOCAL_MACHINE\\Software\\Wow6432Node\\Origin]\r\n\"ClientPath\"=\"C:\\\\a \\\"b\\\"\"\r\n\
             \r\n[HKEY_LOCAL_MACHINE\\Software\\WoW6432Node\\Origin Games\\1]\r\n\"locale\"=\"en_US\"\r\n\
             \r\n[HKEY_CURRENT_USER\\Environment]\r\n\"LANG\"=\"en_US.UTF-8\"\r\n"
        );
        // Anything the mapping does not cover goes through the per-entry loop.
        assert_eq!(reg_import_text(&[(r"HKCU\Software\X", "a", "b", "/reg:32")]), None);
        assert_eq!(reg_import_text(&[(r"HKCR\X", "a", "b", "/reg:64")]), None);
    }

    #[test]
    fn version_file_beats_the_directory_name() {
        // A directory named after one release can hold another. Found in the
        // field: compatibilitytools.d/GE-Proton10-34 was a symlink to Lutris'
        // rolling "Proton-GE Latest", which had moved on to 11-3.
        let dir = std::env::temp_dir().join("maxima-proton-tag-test/GE-Proton10-34");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("version"), "1784964208 GE-Proton11-3\n").unwrap();
        assert_eq!(proton_tag(&dir).as_deref(), Some("GE-Proton11-3"));
        // Which is what auto-detection compares against, so this directory is
        // not the pinned build no matter what it is called.
        assert_ne!(proton_tag(&dir).as_deref(), Some(PROTON_TAG));

        // No version file (Proton-EM, hand-built): the name is all there is.
        std::fs::remove_file(dir.join("version")).unwrap();
        assert_eq!(proton_tag(&dir).as_deref(), Some("GE-Proton10-34"));

        std::fs::remove_dir_all(dir.parent().unwrap()).ok();
    }

    #[test]
    fn the_pin_is_preferred_but_nothing_is_disqualified_by_name() {
        // The pin outranks everything, so "default" stays the tested build
        // wherever it is present.
        let pinned = proton_rank(PROTON_TAG);
        assert!(pinned > proton_rank("GE-Proton11-5"));
        assert!(pinned > proton_rank("proton-cachyos"));

        // A newer GE series outranks an older one, and a series that does not
        // exist yet must not age out of the ordering.
        assert!(proton_rank("GE-Proton11-5") > proton_rank("GE-Proton10-33"));
        assert!(proton_rank("GE-Proton10-40") > proton_rank("GE-Proton10-9"));
        assert!(proton_rank("GE-Proton12-1") > proton_rank("GE-Proton11-5"));

        // GE-Proton beats proton-cachyos, which beats everything unrecognised.
        assert!(proton_rank("GE-Proton10-33") > proton_rank("proton-cachyos-11.0"));
        assert!(proton_rank("proton-cachyos-11.0") > proton_rank("proton-10.0-1c"));

        // proton-cachyos keeps its own tier and is not swallowed by the
        // generic "proton-" shape.
        assert_eq!(proton_rank("proton-cachyos"), (1, 0, 0));

        // The point of the rewrite: no name is disqualifying. Valve's builds,
        // a vendor we have never seen, and a malformed GE name all stay usable,
        // because is_valid_proton_layout() decides eligibility, not the string.
        // Otherwise an unrecognised build would trigger a needless ~516MB
        // download on a machine that already has a working Proton.
        for tag in [
            "proton-10.0-1c",
            "experimental-11.0-20260805",
            "Proton 10.0",
            "Proton - Experimental",
            "Proton Hotfix",
            "some-future-proton-nobody-has-shipped-yet",
            "GE-Protonx-y",
            "",
        ] {
            assert_eq!(proton_rank(tag), (0, 0, 0), "tag {tag:?} must stay usable");
        }
    }

    #[test]
    fn asset_matching_survives_the_rename() {
        // Pre-rename layout (GE-Proton10-34, GE-Proton11-3).
        assert!(is_proton_asset("GE-Proton10-34.tar.gz"));
        // Post-rename layout (GE-Proton11-4 and later).
        assert!(is_proton_asset("GE-Proton11-5-x86_64.tar.gz"));
        // Neither the ARM build nor the checksum may ever be picked.
        assert!(!is_proton_asset("GE-Proton11-5-aarch64.tar.gz"));
        assert!(!is_proton_asset("GE-Proton10-34.sha512sum"));
    }
}
