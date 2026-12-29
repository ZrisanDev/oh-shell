//! F16 T5 (S6): the wallpaper pin.
//!
//! Three halves, one module:
//!
//! - **Scan + thumbnails** (the `>wallpaper` carousel's data): the
//!   wallpapers folder lists image files (bounded count, no recursion),
//!   and each thumbnail decodes OFF the event loop on this module's one
//!   worker thread through the shell's own bounded PNG/JPEG pipeline
//!   ([`crate::artwork`]), sized to [`THUMB_BOX`] — bounded in size and
//!   count, and the memory returns when the drawer closes (the cache
//!   lives in the frame and clears with it).
//! - **The pick flow** (the user's L4 decision — "Fijar el elegido"):
//!   only on a pick, and in this order — the image must exist, swaybg
//!   must be available, THEN `systemctl --user stop` the user's
//!   `wallpapers-rotate.service` IF it is active (never disable, never
//!   edit), THEN draw with `swaybg -m fill` replacing only the swaybg
//!   processes oh-shell itself started, then persist the pick under
//!   `$XDG_STATE_HOME/oh-shell`. The startup pin re-applies a persisted
//!   pick the same way, so it survives a reboot. Missing binaries or a
//!   missing image degrade with a log and no crash — and never leave the
//!   user without a wallpaper: no swaybg, no image → the service keeps
//!   running untouched.
//! - **The theme derivation** (S6): `matugen image --dry-run --prefer
//!   lightness -j hex -m light <image>` (argument arrays, never a shell;
//!   killed after a bounded wait), parsed from matugen 4.2's real JSON
//!   and mapped onto every color token the desktop renderers read, in
//!   light mode so the preset's paper character survives. No matugen or
//!   a failed run: the wallpaper still applies, the theme stays.
//!
//! Every process call uses argument arrays and runs on the worker —
//! never the event loop, never a shell. Tests drive everything through
//! fake executables and temp state: the real service, wallpaper, config
//! and state dir are never touched.

use std::io::Read as _;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// The wallpapers folder the `>wallpaper` carousel scans when the config
/// does not override it (the reference `wallpapersDir` default).
pub fn default_wallpapers_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Pictures/Wallpapers"))
}

/// The user's rotation service (their own setup — stopped ONLY on a
/// pick, only while active, never disabled, never edited).
pub const ROTATE_SERVICE: &str = "wallpapers-rotate.service";

/// Bounded scan: at most this many entries leave one folder listing.
pub const SCAN_MAX: usize = 256;

/// The thumbnail box in device px: decoded wallpapers fit into this
/// square before they become cached results (bounded size — a 4K image
/// lands as ≤ 768px thumb; the carousel draws at ≤ 377 logical px, so
/// the box holds the shell's integer scales 1–2 crisply and stays
/// legible past that at a bounded cost).
pub const THUMB_BOX: u32 = 768;

/// The matugen run's bounded wait before the worker kills it (an image
/// analysis, not a service — seconds, not minutes).
const MATUGEN_TIMEOUT: Duration = Duration::from_secs(20);

/// A systemctl query/stop/start is a user-service request: bounded too,
/// so a wedged manager can never wedge the wallpaper worker.
const SYSTEMCTL_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a freshly started swaybg must stay alive before it is trusted
/// (a crash-on-start binary is a failed draw, not a wallpaper).
const READY_GRACE: Duration = Duration::from_millis(150);

/// Bounded captured stdout: matugen's JSON is a few KiB; anything past
/// this is not a palette and must not grow the worker's memory.
const MATUGEN_OUTPUT_MAX: u64 = 1024 * 1024;

/// Resolves the wallpapers folder for a scan: the configured dir
/// (`~`-expanded) when set, else the default. `None` = no usable HOME.
pub fn wallpapers_dir(configured: Option<&str>) -> Option<PathBuf> {
    match configured {
        Some(dir) if !dir.is_empty() => {
            if let Some(rest) = dir.strip_prefix("~/") {
                let home = std::env::var_os("HOME")?;
                return Some(absolute_path(&PathBuf::from(home).join(rest)));
            }
            Some(absolute_path(Path::new(dir)))
        }
        _ => default_wallpapers_dir(),
    }
}

/// Makes a path absolute before it is handed to a process argument.
///
/// A relative wallpaper dir (or file) starting with `-` would otherwise be
/// parsed as an option by swaybg/matugen; an absolute path can never be.
/// Best effort: if the cwd is unavailable the path is left as given.
pub fn absolute_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

/// Image file names the scan lists (the decoders' own formats: the
/// shell's [`crate::artwork`] pipeline decodes PNG and JPEG only, so
/// anything else would just render the placeholder).
const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg"];

// ---------------------------------------------------------------------------
// Scan + thumbnails (pure helpers, the worker's building blocks)
// ---------------------------------------------------------------------------

/// Lists the folder's images: top level only (a bounded listing of a
/// known dir — the carousel is one folder, not a recursive crawl),
/// regular files with an image extension, sorted by file name, capped
/// at [`SCAN_MAX`]. A missing or unreadable folder scans empty.
pub fn scan_wallpaper_dir(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| {
            let Ok(file_type) = entry.file_type() else {
                return false;
            };
            // `is_file` follows nothing: read_dir entries already carry
            // the type; symlinks are skipped (the tray rasters' rule).
            file_type.is_file()
        })
        .filter(|entry| {
            entry
                .path()
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| IMAGE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
        })
        .map(|entry| entry.path())
        .collect();
    paths.sort_by_key(|path| {
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    });
    paths.truncate(SCAN_MAX);
    paths
}

/// Decodes one wallpaper file into a bounded thumbnail through the
/// shell's own pipeline (symlink-refusing bounded read, PNG/JPEG-only,
/// header-first size caps — no new image crate). `Err` on anything that
/// is not a decodable image: the carousel shows its placeholder.
pub fn decode_thumbnail_file(path: &Path) -> Result<tiny_skia::Pixmap, crate::artwork::ArtworkError> {
    crate::artwork::read_local_image(path)
        .map(|pixmap| crate::artwork::fit_pixmap_into(pixmap, THUMB_BOX))
}

// ---------------------------------------------------------------------------
// Binary resolution (argument-array spawns; never a shell)
// ---------------------------------------------------------------------------

/// Resolves a program name to an executable path using ONLY the given
/// `PATH`-style value (pure — no ambient env read, so tests pin it): an
/// absolute or relative path is used as-is when it exists, a bare name
/// is searched on `path_var`. Missing → `None`, and every caller
/// degrades instead of guessing.
pub fn resolve_binary(name: &str, path_var: &std::ffi::OsStr) -> Option<PathBuf> {
    let candidate = Path::new(name);
    if candidate.components().count() > 1 {
        // A path (absolute or relative): existence is the whole check.
        return candidate.is_file().then(|| candidate.to_path_buf());
    }
    path_var
        .to_str()?
        .split(':')
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .find_map(|dir| {
            let full = dir.join(name);
            full.is_file().then_some(full)
        })
}

fn path_env() -> std::ffi::OsString {
    std::env::var_os("PATH").unwrap_or_default()
}

// ---------------------------------------------------------------------------
// The pick flow
// ---------------------------------------------------------------------------

/// Everything the flow needs from the outside, so tests point every
/// binary at a fake and the state at a temp dir. Production builds this
/// once from the ambient environment (see [`PickEnv::production`]).
#[derive(Clone, Debug)]
pub struct PickEnv {
    /// The swaybg binary; `None` = unavailable (the pick then draws
    /// nothing and stops nothing).
    pub swaybg: Option<PathBuf>,
    /// The systemctl binary; `None` = unavailable (the service is left
    /// as it is, the draw still happens).
    pub systemctl: Option<PathBuf>,
    /// The matugen binary; `None` = unavailable (the theme stays).
    pub matugen: Option<PathBuf>,
    /// The user's rotation service name (their setup's own unit).
    pub service: String,
    /// The persisted pick: `$XDG_STATE_HOME/oh-shell/wallpaper`.
    pub state_file: PathBuf,
    /// Bounded systemctl wait (tests shrink it to keep the suite fast).
    pub systemctl_timeout: Duration,
    /// Bounded matugen wait.
    pub matugen_timeout: Duration,
    /// How long a new swaybg must survive before it is trusted.
    pub ready_grace: Duration,
}

impl PickEnv {
    /// The production environment: binaries resolved off the ambient
    /// PATH (missing ones stay `None` and the flow degrades around
    /// them), the service the user's setup rotates with, and the state
    /// file under `$XDG_STATE_HOME` (XDG default `~/.local/state`).
    pub fn production() -> PickEnv {
        let path_var = path_env();
        let resolve = |name: &str| resolve_binary(name, &path_var);
        PickEnv {
            swaybg: resolve("swaybg"),
            systemctl: resolve("systemctl"),
            matugen: resolve("matugen"),
            service: ROTATE_SERVICE.to_string(),
            state_file: state_file_path(),
            systemctl_timeout: SYSTEMCTL_TIMEOUT,
            matugen_timeout: MATUGEN_TIMEOUT,
            ready_grace: READY_GRACE,
        }
    }
}

/// The pick state file: `$XDG_STATE_HOME/oh-shell/wallpaper`, XDG's
/// `~/.local/state` default when the variable is unset or empty.
fn state_file_path() -> PathBuf {
    let base = match std::env::var_os("XDG_STATE_HOME") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => {
            let home = std::env::var_os("HOME").unwrap_or_default();
            PathBuf::from(home).join(".local/state")
        }
    };
    base.join("oh-shell/wallpaper")
}

/// What one pick (or startup pin) actually did — the wiring logs the
/// gaps and applies `theme` when present.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PickReport {
    /// The rotation service was ACTIVE and got stopped.
    pub stopped_service: bool,
    /// swaybg was spawned with the image (`-m fill`).
    pub drew: bool,
    /// The pick persisted under the state dir.
    pub persisted: bool,
    /// The matugen-derived token pairs, ready for the config writer.
    pub theme: Option<Vec<(String, String)>>,
    /// The palette reached the config file through the atomic writer (the
    /// event loop only reloads/refreshes; it never does this IO itself).
    pub theme_written: bool,
}

/// The derived palette: the matugen color roles the mapping reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatugenColors {
    pub surface: String,
    pub on_surface: String,
    pub surface_container: String,
    pub surface_container_low: String,
    pub surface_container_high: String,
    pub surface_variant: String,
    pub on_surface_variant: String,
    pub outline: String,
    pub outline_variant: String,
    pub primary: String,
    pub on_primary: String,
    pub on_primary_container: String,
    pub secondary_container: String,
    pub tertiary: String,
    pub error: String,
}

impl MatugenColors {
    fn from_json(value: &serde_json::Value) -> Option<MatugenColors> {
        let colors = value.get("colors")?;
        // Read the `light` mode section; matugen always emits `default`
        // alongside, so fall back to it for robustness across versions.
        let read = |name: &str| -> Option<String> {
            let entry = colors.get(name)?;
            let mode = entry.get("light").or_else(|| entry.get("default"))?;
            let hex = mode.get("color")?.as_str()?;
            Some(hex.to_string())
        };
        Some(MatugenColors {
            surface: read("surface")?,
            on_surface: read("on_surface")?,
            surface_container: read("surface_container")?,
            surface_container_low: read("surface_container_low")?,
            surface_container_high: read("surface_container_high")?,
            surface_variant: read("surface_variant")?,
            on_surface_variant: read("on_surface_variant")?,
            outline: read("outline")?,
            outline_variant: read("outline_variant")?,
            primary: read("primary")?,
            on_primary: read("on_primary")?,
            on_primary_container: read("on_primary_container")?,
            secondary_container: read("secondary_container")?,
            tertiary: read("tertiary")?,
            error: read("error")?,
        })
    }
}

/// Parses matugen 4.2's real JSON output (learned with a `--dry-run` on
/// a generated image under an isolated HOME): `colors.<name>.<mode>
/// .color`. Garbage in, `None` out — the caller keeps the theme.
pub fn parse_matugen_json(json: &str) -> Option<MatugenColors> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    MatugenColors::from_json(&value)
}

/// Maps the matugen roles onto EVERY color token the desktop renderers
/// read (theme.rs's eight, plus the declared extras the rail, popouts,
/// dashboard and controls consume) — so no preset color stays stale and
/// the light/paper character survives (light mode roles throughout).
pub fn map_theme_tokens(colors: &MatugenColors) -> Vec<(&'static str, String)> {
    vec![
        ("bg", colors.surface.clone()),
        ("fg", colors.on_surface.clone()),
        ("accent", colors.primary.clone()),
        ("hover", colors.surface_container_high.clone()),
        ("card", colors.surface_container.clone()),
        ("muted", colors.on_surface_variant.clone()),
        ("on_accent", colors.on_primary.clone()),
        // The declared extras (caelestia_ink.toml's own set): refreshed
        // whenever present, so a wallpaper theme never leaves an Ink
        // leftover behind.
        ("urgent", colors.error.clone()),
        ("pill", colors.surface_container_low.clone()),
        ("selected", colors.secondary_container.clone()),
        ("divider", colors.outline_variant.clone()),
        ("faint", colors.outline_variant.clone()),
        ("accent_deep", colors.on_primary_container.clone()),
        ("blush", colors.secondary_container.clone()),
        ("track", colors.secondary_container.clone()),
        ("umber", colors.outline.clone()),
        ("olive", colors.tertiary.clone()),
    ]
}

/// Waits for a child with a deadline: `Some(status)` when it exited,
/// `None` when the deadline killed it (or the wait failed). Every external
/// process in this module goes through here, so none can hang the worker.
fn wait_bounded(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return None,
        }
    }
}

/// Runs one already-built command with nulled stdio and a bounded wait.
fn run_bounded(mut command: Command, timeout: Duration) -> Option<ExitStatus> {
    let mut child = command.spawn().ok()?;
    wait_bounded(&mut child, timeout)
}

/// Runs matugen bounded: argument array (the image is absolute, never an
/// option), captured stdout capped at [`MATUGEN_OUTPUT_MAX`], killed at the
/// timeout, and the reader joined with its own deadline (a grandchild that
/// inherited the pipe can never wedge the worker). `None` on anything that
/// went wrong — the caller keeps the current theme and logs.
fn run_matugen(matugen: &Path, image: &Path, timeout: Duration) -> Option<MatugenColors> {
    let mut child = Command::new(matugen)
        .args([
            "image",
            "--dry-run",
            "--prefer",
            "lightness",
            "-j",
            "hex",
            "-m",
            "light",
        ])
        .arg(image)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // The reader drains the pipe as it fills (so the child never blocks on
    // a full pipe) but keeps at most the cap: a runaway output is discarded,
    // never buffered.
    let piped = child.stdout.take();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut kept: Vec<u8> = Vec::new();
        if let Some(mut pipe) = piped {
            let mut chunk = [0u8; 8192];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(read) => {
                        let room = MATUGEN_OUTPUT_MAX as usize - kept.len();
                        kept.extend_from_slice(&chunk[..read.min(room)]);
                    }
                    Err(_) => break,
                }
            }
        }
        let _ = tx.send(String::from_utf8_lossy(&kept).into_owned());
    });
    let status = wait_bounded(&mut child, timeout)?;
    if !status.success() {
        return None;
    }
    // Bounded join: the child is gone, so the pipe normally closes at once;
    // an inherited pipe cannot hold the worker past this deadline.
    let stdout = rx.recv_timeout(Duration::from_secs(2)).ok()?;
    parse_matugen_json(&stdout)
}

/// One bounded systemctl call (argument array, nulled stdio).
fn systemctl(
    systemctl: &Path,
    args: &[&str],
    timeout: Duration,
) -> Option<ExitStatus> {
    let mut command = Command::new(systemctl);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    run_bounded(command, timeout)
}

/// Stops the user's rotation service IF it is active. Never disables,
/// never edits the unit or its script; a missing systemctl just logs.
fn stop_service_if_active(systemctl: &Path, service: &str, timeout: Duration) -> bool {
    match self::systemctl(systemctl, &["--user", "is-active", "--quiet", service], timeout) {
        Some(status) if status.success() => {
            match self::systemctl(systemctl, &["--user", "stop", service], timeout) {
                Some(status) if status.success() => true,
                Some(status) => {
                    eprintln!(
                        "oh-shell wallpaper: systemctl stop {service} failed ({status}); rotation may continue"
                    );
                    false
                }
                None => {
                    eprintln!(
                        "oh-shell wallpaper: systemctl stop {service} timed out; rotation may continue"
                    );
                    false
                }
            }
        }
        Some(_) => false, // inactive or failed query — nothing to stop
        None => {
            eprintln!(
                "oh-shell wallpaper: systemctl unavailable; the rotation service is left as it is"
            );
            false
        }
    }
}

/// Starts the rotation service again when a pick had to stop it and the
/// draw then failed (the rollback half of the never-leave-the-user rule).
fn start_service(systemctl: &Path, service: &str, timeout: Duration) -> bool {
    matches!(
        self::systemctl(systemctl, &["--user", "start", service], timeout),
        Some(status) if status.success()
    )
}

/// Whether `path` is a regular, executable file (an `is_file`-only check
/// would happily "draw" with a non-executable path).
fn executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// Spawns swaybg with nulled stdio and an exit-with-parent tie: when
/// oh-shell dies (even by SIGKILL) the compositor's wallpaper process gets
/// SIGTERM, so restarts never accumulate orphans. The child is checked
/// against the already-dead-parent race right after the fork.
fn spawn_swaybg(swaybg: &Path, image: &Path) -> std::io::Result<Child> {
    let mut command = Command::new(swaybg);
    command
        .args(["-m", "fill", "-i"])
        .arg(image)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: pre_exec runs between fork and exec; prctl/getppid/_exit are
    // async-signal-safe and touch no Rust state.
    unsafe {
        command.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // The parent may already be gone before prctl ran.
            if libc::getppid() == 1 {
                libc::_exit(1);
            }
            Ok(())
        });
    }
    command.spawn()
}

/// Spawns swaybg and confirms it SURVIVES the readiness grace: only a
/// process that is still alive (a real wallpaper) is trusted. A crash on
/// start is killed, reaped and reported as a failed draw.
fn spawn_ready_swaybg(
    swaybg: &Path,
    image: &Path,
    grace: Duration,
) -> std::io::Result<Child> {
    let mut child = spawn_swaybg(swaybg, image)?;
    let deadline = Instant::now() + grace;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let _ = child.wait();
                return Err(std::io::Error::other(format!(
                    "swaybg exited before drawing ({status})"
                )));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    return Ok(child);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err);
            }
        }
    }
}

/// Replaces ONLY the swaybg processes oh-shell itself started: the tracked
/// children are killed and reaped here, a swaybg started elsewhere is never
/// touched. The new child stays tracked so the NEXT pick replaces exactly
/// it; dropping the handle elsewhere never kills it.
fn replace_own_swaybg(own: &Mutex<Vec<Child>>, child: Child) {
    let mut own = own.lock().expect("wallpaper swaybg tracker");
    for mut previous in own.drain(..) {
        let _ = previous.kill();
        let _ = previous.wait();
    }
    own.push(child);
}

/// Persists the picked image path so the pin survives a reboot. Raw OS
/// bytes (a path is not UTF-8) in an atomically replaced file: a crash
/// mid-write can never leave a truncated pick behind.
pub fn persist_pick(env: &PickEnv, image: &Path) -> bool {
    if let Some(parent) = env.state_file.parent() {
        if let Err(err) = std::fs::create_dir_all(parent) {
            eprintln!("oh-shell wallpaper: cannot create the state dir: {err}");
            return false;
        }
    }
    let mut bytes = image.as_os_str().as_bytes().to_vec();
    bytes.push(0);
    match crate::settings::write_atomic(&env.state_file, &bytes) {
        Ok(()) => true,
        Err(err) => {
            eprintln!("oh-shell wallpaper: cannot persist the pick: {err}");
            false
        }
    }
}

/// Reads the persisted pick, if any. Blank or missing → `None`.
pub fn load_persisted_pick(env: &PickEnv) -> Option<PathBuf> {
    let bytes = std::fs::read(&env.state_file).ok()?;
    if let Some(end) = bytes.iter().position(|byte| *byte == 0) {
        if end == 0 {
            return None;
        }
        return Some(PathBuf::from(std::ffi::OsString::from_vec(bytes[..end].to_vec())));
    }
    // Legacy newline form: strip the line ending, keep the rest verbatim.
    let end = bytes
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace())
        .map(|index| index + 1)
        .unwrap_or(0);
    if end == 0 {
        return None;
    }
    Some(PathBuf::from(std::ffi::OsString::from_vec(bytes[..end].to_vec())))
}

/// The pick flow (L4), in the one order that never leaves the user without
/// a wallpaper: the image must exist AND decode, swaybg must be executable,
/// the replacement must start and SURVIVE its grace, and only then is the
/// rotation service stopped and the previous swaybg replaced. A failed draw
/// restarts a service it had stopped, and the pick is persisted only after
/// the draw succeeded. Every gap degrades with a log and no crash.
pub fn apply_pick(
    image: &Path,
    env: &PickEnv,
    own_swaybg: &Mutex<Vec<Child>>,
    derive_theme: bool,
) -> PickReport {
    let mut report = PickReport::default();
    let image = absolute_path(image);
    if !image.is_file() {
        eprintln!(
            "oh-shell wallpaper: the picked image is gone ({}) — nothing drawn, rotation untouched",
            image.display()
        );
        return report;
    }
    if decode_thumbnail_file(&image).is_err() {
        eprintln!(
            "oh-shell wallpaper: the picked image does not decode ({}) — nothing drawn, rotation untouched",
            image.display()
        );
        return report;
    }
    let swaybg = match env.swaybg.as_ref().filter(|path| executable_file(path)) {
        Some(path) => path.clone(),
        None => {
            eprintln!(
                "oh-shell wallpaper: swaybg unavailable or not executable — nothing drawn, rotation untouched"
            );
            return report;
        }
    };
    // Start the replacement and prove it survives BEFORE touching the
    // service or the previous wallpaper.
    let child = match spawn_ready_swaybg(&swaybg, &image, env.ready_grace) {
        Ok(child) => child,
        Err(err) => {
            eprintln!(
                "oh-shell wallpaper: swaybg failed to start ({err}) — the previous wallpaper and the rotation stay"
            );
            return report;
        }
    };
    // Now (and only now) the rotation can be stopped: the pick is drawn.
    let mut stopped = false;
    if let Some(systemctl) = env.systemctl.as_ref() {
        stopped = stop_service_if_active(systemctl, &env.service, env.systemctl_timeout);
        report.stopped_service = stopped;
    } else {
        eprintln!(
            "oh-shell wallpaper: systemctl unavailable — the rotation service is left as it is"
        );
    }
    replace_own_swaybg(own_swaybg, child);
    report.drew = true;
    // Rollback: unreachable in this order, but a future reordering that
    // stopped the service before a failed draw must restart it.
    if stopped && !report.drew {
        let systemctl = env.systemctl.as_ref().expect("stopped implies systemctl");
        if start_service(systemctl, &env.service, env.systemctl_timeout) {
            report.stopped_service = false;
        }
    }
    report.persisted = persist_pick(env, &image);
    if derive_theme {
        match env.matugen.as_ref() {
            Some(matugen) => match run_matugen(matugen, &image, env.matugen_timeout) {
                Some(colors) => {
                    report.theme = Some(
                        map_theme_tokens(&colors)
                            .into_iter()
                            .map(|(k, v)| (k.to_string(), v))
                            .collect(),
                    );
                }
                None => eprintln!(
                    "oh-shell wallpaper: matugen failed — the wallpaper applies, the theme stays"
                ),
            },
            None => eprintln!(
                "oh-shell wallpaper: matugen unavailable — the wallpaper applies, the theme stays"
            ),
        }
    }
    report
}

/// The startup pin: a persisted pick re-applies the same way (stop the
/// active rotation, draw) so it survives a reboot. No state, gone image,
/// missing swaybg — nothing happens, the rotation keeps going. It runs as a
/// worker task, serialized with user picks, so a pin can never overwrite a
/// newer pick.
pub fn startup_pin(env: &PickEnv, own_swaybg: &Mutex<Vec<Child>>) -> PickReport {
    let Some(persisted) = load_persisted_pick(env) else {
        return PickReport::default();
    };
    let mut report = apply_pick(&persisted, env, own_swaybg, false);
    // The state file is already there; a re-write only churns the mtime.
    report.persisted = false;
    report
}

// ---------------------------------------------------------------------------
// The worker (one thread; scans, thumbnails and picks off the event loop)
// ---------------------------------------------------------------------------

/// One worker result, delivered on the shell's event channel.
#[derive(Debug)]
pub enum WallpaperEvent {
    /// The folder listing (bounded).
    Scanned { dir: PathBuf, paths: Vec<PathBuf> },
    /// One decoded thumbnail; `None` = undecodable (the placeholder).
    Thumb { path: PathBuf, thumb: Option<Arc<tiny_skia::Pixmap>> },
    /// The pick flow finished; the wiring applies `report.theme`.
    Picked(PickReport),
    /// The derived theme was written AND evaluated on the worker: the event
    /// loop applies this config directly (no file IO on the loop).
    ThemeApplied(Box<crate::render::BarConfig>),
}

/// The config write one pick may own: the file, plus the intent
/// generation it was requested under. A newer pick or a manual theme
/// change bumps the shared generation, so a late matugen can never
/// overwrite the newer intent.
#[derive(Clone, Debug)]
pub struct ThemeWrite {
    pub generation: u64,
    pub config_file: PathBuf,
}

/// One queued job. `origin` is the requesting frame's index: cancellation is
/// per frame, so closing one monitor's launcher never drops another's scan or
/// thumbnails.
#[derive(Debug)]
pub enum WallpaperTask {
    Scan { dir: PathBuf, origin: usize },
    Thumb { path: PathBuf, origin: usize },
    Pick {
        path: PathBuf,
        derive_theme: bool,
        theme: Option<ThemeWrite>,
    },
    /// Re-apply the persisted pick at startup. Queued on the same worker as
    /// user picks, so the restore and a pick are one serialized pipeline and
    /// the newest intent wins.
    Pin,
}

/// State shared between the worker handle and its one thread.
struct WorkerState {
    queue: std::collections::VecDeque<WallpaperTask>,
    /// (origin, path) already queued or in flight as thumbs (dedupe: a fast
    /// keyboard walk must not pile decodes of the same image; per origin so
    /// two carousels can each get their own event).
    pending_thumbs: std::collections::HashSet<(usize, PathBuf)>,
    shutdown: bool,
}

/// The wallpaper worker: ONE thread, FIFO jobs, thumb dedupe. Created
/// with the production [`PickEnv`]; dropping the handle stops the
/// thread (queued work dies with it — a closed drawer's requests are
/// exactly the memory that must return).
pub struct WallpaperWorker {
    env: PickEnv,
    own_swaybg: Arc<Mutex<Vec<Child>>>,
    state: Arc<Mutex<WorkerState>>,
    signal: Arc<Condvar>,
    /// The newest theme intent. A pick captures it; a manual theme change or
    /// a newer pick bumps it. Shared with the event loop.
    intent: Arc<AtomicU64>,
}

impl WallpaperWorker {
    /// Wires the worker to the shell's event channel. Production picks
    /// up the ambient binaries; tests pass their fakes through `env`.
    /// The sink is any `Fn(WallpaperEvent) -> bool` (`true` = delivered),
    /// so the worker rides the event loop's own channel type without
    /// this module depending on it.
    pub fn new<S>(events: S, env: PickEnv) -> WallpaperWorker
    where
        S: Fn(WallpaperEvent) -> bool + Send + 'static,
    {
        let worker = WallpaperWorker {
            env,
            own_swaybg: Arc::new(Mutex::new(Vec::new())),
            state: Arc::new(Mutex::new(WorkerState {
                queue: std::collections::VecDeque::new(),
                pending_thumbs: std::collections::HashSet::new(),
                shutdown: false,
            })),
            signal: Arc::new(Condvar::new()),
            intent: Arc::new(AtomicU64::new(0)),
        };
        worker.spawn(events);
        worker
    }

    fn spawn<S>(&self, events: S)
    where
        S: Fn(WallpaperEvent) -> bool + Send + 'static,
    {
        let env = self.env.clone();
        let own = self.own_swaybg.clone();
        let state = self.state.clone();
        let signal = self.signal.clone();
        let intent = self.intent.clone();
        std::thread::Builder::new()
            .name("oh-shell-wallpaper".into())
            .spawn(move || worker_loop(env, own, state, signal, intent, events))
            .expect("spawn the wallpaper worker");
    }

    /// The shared tracker of the swaybg processes oh-shell itself
    /// started. The startup pin uses it so a later pick replaces exactly
    /// the processes this shell drew — never a foreign one.
    #[allow(dead_code)] // the shared tracker handle, used by tests and future wiring
    pub fn own_swaybg_handle(&self) -> Arc<Mutex<Vec<Child>>> {
        self.own_swaybg.clone()
    }

    /// The shared theme-intent generation (see [`ThemeWrite`]).
    pub fn intent_handle(&self) -> Arc<AtomicU64> {
        self.intent.clone()
    }

    /// Queues one job — never blocks. Thumb dedupe: a path already
    /// queued or in flight for the same origin is skipped (its event is
    /// coming).
    pub fn request(&self, task: WallpaperTask) {
        let mut state = self.state.lock().expect("wallpaper worker state");
        if state.shutdown {
            return;
        }
        if let WallpaperTask::Thumb { path, origin } = &task {
            if !state.pending_thumbs.insert((*origin, path.clone())) {
                return;
            }
        }
        state.queue.push_back(task);
        self.signal.notify_one();
    }

    /// Drops the queued PREVIEW jobs of ONE frame (its drawer closed; idle
    /// memory rule) while keeping queued picks and every other frame's work:
    /// a scan or decode another monitor still needs is never canceled by a
    /// sibling closing. The in-flight job finishes and delivers — dropping
    /// it mid-decode cannot race the event consumer anyway.
    pub fn cancel_previews(&self, origin: usize) {
        let mut state = self.state.lock().expect("wallpaper worker state");
        let WorkerState { queue, pending_thumbs, .. } = &mut *state;
        retain_previews_for_others(queue, pending_thumbs, origin);
    }
}

/// Keeps every queued job except one frame's previews: another monitor's
/// scan/decodes and every pick (or pin) survive its sibling closing.
fn retain_previews_for_others(
    queue: &mut std::collections::VecDeque<WallpaperTask>,
    pending: &mut std::collections::HashSet<(usize, PathBuf)>,
    origin: usize,
) {
    queue.retain(|task| match task {
        WallpaperTask::Scan { origin: task_origin, .. }
        | WallpaperTask::Thumb { origin: task_origin, .. } => *task_origin != origin,
        WallpaperTask::Pick { .. } | WallpaperTask::Pin => true,
    });
    pending.retain(|(task_origin, _)| *task_origin != origin);
}

impl Drop for WallpaperWorker {
    fn drop(&mut self) {
        let mut state = self.state.lock().expect("wallpaper worker state");
        state.shutdown = true;
        state.queue.clear();
        state.pending_thumbs.clear();
        self.signal.notify_one();
    }
}

/// Applies a derived palette to the config through the shared atomic writer:
/// the candidate is evaluated first, the file is replaced by rename, and the
/// `current` check runs again just before the rename so a manual theme change
/// made meanwhile wins. Runs on the worker, never the event loop.
fn write_theme_palette(
    config_file: &Path,
    palette: &[(String, String)],
    current: impl FnMut() -> bool,
) -> Option<crate::render::BarConfig> {
    // The validator is also the producer: the fully evaluated candidate it
    // accepts is exactly what the event loop applies, so the loop never
    // reads the file again.
    let mut evaluated = None;
    let outcome = crate::settings::write_config_file(
        config_file,
        |text| {
            crate::settings::apply_wallpaper_theme(text, palette)
                .map_err(|err| err.to_string())
        },
        |candidate| match crate::theme::evaluate_bar_config(candidate) {
            Ok(config) => {
                evaluated = Some(config);
                Ok(())
            }
            Err(err) => Err(err),
        },
        current,
    );
    match outcome {
        Ok(_) => evaluated,
        Err(err) => {
            eprintln!("oh-shell wallpaper: the derived theme was not written: {err}");
            None
        }
    }
}

fn worker_loop<S>(
    env: PickEnv,
    own: Arc<Mutex<Vec<Child>>>,
    state: Arc<Mutex<WorkerState>>,
    signal: Arc<Condvar>,
    intent: Arc<AtomicU64>,
    events: S,
) where
    S: Fn(WallpaperEvent) -> bool,
{
    loop {
        let task = {
            let mut guard = state.lock().expect("wallpaper worker state");
            loop {
                if guard.shutdown {
                    return;
                }
                match guard.queue.pop_front() {
                    Some(task) => {
                        if let WallpaperTask::Thumb { path, origin } = &task {
                            guard.pending_thumbs.remove(&(*origin, path.clone()));
                        }
                        break task;
                    }
                    None => {
                        guard = signal.wait(guard).expect("wallpaper worker wait");
                    }
                }
            }
        };
        match task {
            WallpaperTask::Scan { dir, .. } => {
                let paths = scan_wallpaper_dir(&dir);
                if !events(WallpaperEvent::Scanned { dir, paths }) {
                    return;
                }
            }
            WallpaperTask::Thumb { path, .. } => {
                let thumb = decode_thumbnail_file(&path).ok().map(Arc::new);
                if !events(WallpaperEvent::Thumb { path, thumb }) {
                    return;
                }
            }
            WallpaperTask::Pin => {
                // The restore is serialized with user picks on this thread;
                // nothing to report (the theme is already in the config).
                let _ = startup_pin(&env, &own);
            }
            WallpaperTask::Pick { path, derive_theme, theme } => {
                let mut report = apply_pick(&path, &env, &own, derive_theme);
                let mut applied = None;
                if let Some(write) = theme {
                    match report.theme.as_ref() {
                        Some(palette) if intent.load(Ordering::SeqCst) == write.generation => {
                            let current = intent.clone();
                            let generation = write.generation;
                            applied = write_theme_palette(
                                &write.config_file,
                                palette,
                                move || current.load(Ordering::SeqCst) == generation,
                            );
                            report.theme_written = applied.is_some();
                        }
                        Some(_) => eprintln!(
                            "oh-shell wallpaper: a newer theme intent arrived; keeping it"
                        ),
                        None => {}
                    }
                }
                if !events(WallpaperEvent::Picked(report)) {
                    return;
                }
                if let Some(config) = applied {
                    if !events(WallpaperEvent::ThemeApplied(Box::new(config))) {
                        return;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::time::Duration;

    // -----------------------------------------------------------------
    // Fake executables: every test drives the flow through shell scripts
    // in its own temp dir — never the real systemctl/swaybg/matugen.
    // -----------------------------------------------------------------

    /// One fake binary: `name` inside a fresh temp dir, `body` its shell
    /// script. A logging script appends its argv to the test's log file
    /// (baked into the script — no ambient env, no cross-test races), so
    /// a test can assert exactly what the flow invoked.
    struct FakeBin {
        path: PathBuf,
        dir: PathBuf,
    }

    impl FakeBin {
        fn new(name: &str, body: &str) -> FakeBin {
            let dir = std::env::temp_dir().join(format!(
                "oh-f16-fake-{}-{}-{:?}",
                name,
                std::process::id(),
                std::thread::current().id()
            ));
            std::fs::create_dir_all(&dir).expect("fake bin dir");
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}")).expect("fake bin script");
            make_executable(&path);
            FakeBin { path, dir }
        }

        /// A fake that appends its argv to `log`, then runs `body`.
        fn logging(name: &str, log: &Path, body: &str) -> FakeBin {
            let quoted = log.display().to_string().replace('\'', "");
            Self::new(
                name,
                &format!("printf '%s\\n' \"$*\" >> '{quoted}'\n{body}"),
            )
        }

        /// A fake that prints `stdout` then exits 0.
        fn printing(name: &str, stdout: &Path) -> FakeBin {
            Self::new(
                name,
                &format!("cat '{}'\n", stdout.display().to_string().replace('\'', "")),
            )
        }
    }

    impl Drop for FakeBin {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn make_executable(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(path).expect("script exists").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).expect("chmod");
    }

    /// A log file a fake binary appends to.
    struct FakeLog(PathBuf);

    impl FakeLog {
        fn new(dir: &Path) -> FakeLog {
            let path = dir.join("fake.log");
            std::fs::create_dir_all(dir).expect("log dir");
            FakeLog(path)
        }

        fn lines(&self) -> Vec<String> {
            std::fs::read_to_string(&self.0)
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "oh-f16-wall-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    /// A tiny real PNG on disk (valid bytes, decodable).
    fn tiny_png_file(dir: &Path, name: &str) -> PathBuf {
        let mut pixmap = tiny_skia::Pixmap::new(64, 36).expect("pixmap");
        for (index, pixel) in pixmap.pixels_mut().iter_mut().enumerate() {
            let tone = (index % 255) as u8;
            *pixel = tiny_skia::PremultipliedColorU8::from_rgba(tone, 128, 64, 255)
                .expect("opaque");
        }
        let path = dir.join(name);
        std::fs::write(&path, pixmap.encode_png().expect("encode")).expect("write");
        path
    }

    /// A matugen JSON fixture: the REAL output shape, captured from
    /// `matugen image --dry-run --prefer lightness -j hex -m light` on a
    /// generated image (the probe run, only the keys the parser reads).
    const MATUGEN_JSON: &str = r##"{
  "colors": {
    "surface":                  { "dark": { "color": "#1a110e" }, "default": { "color": "#fff8f6" }, "light": { "color": "#fff8f6" } },
    "on_surface":               { "dark": { "color": "#f1dfd9" }, "default": { "color": "#231a16" }, "light": { "color": "#231a16" } },
    "surface_container":        { "dark": { "color": "#271e1a" }, "default": { "color": "#fceae4" }, "light": { "color": "#fceae4" } },
    "surface_container_low":    { "dark": { "color": "#211915" }, "default": { "color": "#fef0eb" }, "light": { "color": "#fef0eb" } },
    "surface_container_high":   { "dark": { "color": "#322824" }, "default": { "color": "#f6e4de" }, "light": { "color": "#f6e4de" } },
    "surface_variant":          { "dark": { "color": "#53433e" }, "default": { "color": "#f5ded6" }, "light": { "color": "#f5ded6" } },
    "on_surface_variant":       { "dark": { "color": "#d8c2ba" }, "default": { "color": "#53433e" }, "light": { "color": "#53433e" } },
    "outline":                  { "dark": { "color": "#a08d86" }, "default": { "color": "#85736d" }, "light": { "color": "#85736d" } },
    "outline_variant":          { "dark": { "color": "#53433e" }, "default": { "color": "#d8c2ba" }, "light": { "color": "#d8c2ba" } },
    "primary":                  { "dark": { "color": "#ffb598" }, "default": { "color": "#8e4d31" }, "light": { "color": "#8e4d31" } },
    "on_primary":               { "dark": { "color": "#552008" }, "default": { "color": "#ffffff" }, "light": { "color": "#ffffff" } },
    "primary_container":        { "dark": { "color": "#6e3a24" }, "default": { "color": "#ffdbce" }, "light": { "color": "#ffdbce" } },
    "on_primary_container":     { "dark": { "color": "#ffdbce" }, "default": { "color": "#33120a" }, "light": { "color": "#33120a" } },
    "secondary_container":      { "dark": { "color": "#5d4035" }, "default": { "color": "#ffdbce" }, "light": { "color": "#ffdbce" } },
    "tertiary":                 { "dark": { "color": "#d3c78e" }, "default": { "color": "#685f30" }, "light": { "color": "#685f30" } },
    "error":                    { "dark": { "color": "#ffb4ab" }, "default": { "color": "#93000a" }, "light": { "color": "#93000a" } }
  },
  "mode": "light"
}
"##;

    fn env_with(
        dir: &Path,
        swaybg: Option<&Path>,
        systemctl: Option<&Path>,
        matugen: Option<&Path>,
        service: &str,
    ) -> PickEnv {
        PickEnv {
            swaybg: swaybg.map(Path::to_path_buf),
            systemctl: systemctl.map(Path::to_path_buf),
            matugen: matugen.map(Path::to_path_buf),
            service: service.to_string(),
            state_file: dir.join("state/oh-shell/wallpaper"),
            // Short bounds keep the suite fast; the production values are
            // the constants above.
            systemctl_timeout: Duration::from_secs(5),
            matugen_timeout: Duration::from_secs(5),
            ready_grace: Duration::from_millis(30),
        }
    }

    /// The full running-fake env: swaybg/systemctl/matugen logging their
    /// argv, systemctl answering `is-active` with exit 0 (active),
    /// matugen printing the fixture JSON.
    fn running_env(dir: &Path) -> (FakeLog, PickEnv, FakeBin, FakeBin, FakeBin) {
        let log = FakeLog::new(dir);
        // A real swaybg lives until replaced; the fake must survive the
        // readiness grace (then exits on its own to leave no process).
        let swaybg = FakeBin::logging("swaybg", &log.0, "sleep 0.5\n");
        let systemctl = FakeBin::logging(
            "systemctl",
            &log.0,
            "if [ \"$2\" = is-active ]; then exit 0; fi\n",
        );
        let json_path = dir.join("matugen.json");
        std::fs::write(&json_path, MATUGEN_JSON).expect("fixture");
        let matugen = FakeBin::printing("matugen", &json_path);
        let env = env_with(
            dir,
            Some(&swaybg.path),
            Some(&systemctl.path),
            Some(&matugen.path),
            "wallpapers-rotate-fake.service",
        );
        (log, env, swaybg, systemctl, matugen)
    }

    // -----------------------------------------------------------------
    // The wallpapers dir scan
    // -----------------------------------------------------------------

    #[test]
    fn scan_lists_images_sorted_skipping_other_files_and_subdirs() {
        let dir = temp_dir("scan");
        tiny_png_file(&dir, "b.png");
        std::fs::write(dir.join("a.JPG"), b"jpeg-magic-not-needed-for-scan").expect("write");
        std::fs::write(dir.join("c.jpeg"), b"x").expect("write");
        std::fs::write(dir.join("notes.txt"), b"nope").expect("write");
        std::fs::create_dir_all(dir.join("nested")).expect("dir");
        tiny_png_file(&dir.join("nested"), "d.png");
        let paths = scan_wallpaper_dir(&dir);
        let names: Vec<String> = paths
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["a.JPG", "b.png", "c.jpeg"], "images only, name order");
        assert!(scan_wallpaper_dir(&dir.join("missing")).is_empty(), "a missing dir scans empty");
        cleanup(&dir);
    }

    #[test]
    fn scan_caps_the_listing_so_a_huge_folder_stays_bounded() {
        let dir = temp_dir("scan-cap");
        for i in 0..(SCAN_MAX + 10) {
            std::fs::write(dir.join(format!("w{i:04}.png")), b"x").expect("write");
        }
        assert_eq!(scan_wallpaper_dir(&dir).len(), SCAN_MAX);
        cleanup(&dir);
    }

    // -----------------------------------------------------------------
    // Thumbnail decode (bounded, off the event loop — the worker's path)
    // -----------------------------------------------------------------

    #[test]
    fn decode_bounds_a_large_image_to_the_thumb_box_keeping_aspect() {
        let dir = temp_dir("thumb");
        let mut pixmap = tiny_skia::Pixmap::new(1600, 900).expect("pixmap");
        for pixel in pixmap.pixels_mut() {
            *pixel = tiny_skia::PremultipliedColorU8::from_rgba(10, 20, 30, 255).expect("opaque");
        }
        let path = dir.join("big.png");
        std::fs::write(&path, pixmap.encode_png().expect("encode")).expect("write");
        let thumb = decode_thumbnail_file(&path).expect("decodes");
        assert!(thumb.width().max(thumb.height()) <= THUMB_BOX, "bounded to the box");
        assert_eq!((thumb.width(), thumb.height()), (THUMB_BOX, 432), "16:9 aspect kept");
        cleanup(&dir);
    }

    #[test]
    fn decode_rejects_non_images_without_panicking() {
        let dir = temp_dir("thumb-bad");
        let path = dir.join("junk.png");
        std::fs::write(&path, b"definitely not an image").expect("write");
        assert!(decode_thumbnail_file(&path).is_err());
        assert!(decode_thumbnail_file(&dir.join("missing.png")).is_err());
        cleanup(&dir);
    }

    // -----------------------------------------------------------------
    // matugen: the real JSON shape, the token mapping, the contrast
    // -----------------------------------------------------------------

    #[test]
    fn matugen_json_parses_the_light_mode_colors() {
        let colors = parse_matugen_json(MATUGEN_JSON).expect("fixture parses");
        assert_eq!(colors.surface, "#fff8f6");
        assert_eq!(colors.on_surface, "#231a16");
        assert_eq!(colors.primary, "#8e4d31");
        assert_eq!(colors.on_primary, "#ffffff");
        assert_eq!(colors.surface_container, "#fceae4");
        assert_eq!(colors.surface_container_low, "#fef0eb");
        assert_eq!(colors.surface_container_high, "#f6e4de");
        assert_eq!(colors.on_surface_variant, "#53433e");
        assert_eq!(colors.outline, "#85736d");
        assert_eq!(colors.outline_variant, "#d8c2ba");
        assert_eq!(colors.on_primary_container, "#33120a");
        assert_eq!(colors.secondary_container, "#ffdbce");
        assert_eq!(colors.tertiary, "#685f30");
        assert_eq!(colors.error, "#93000a");
    }

    #[test]
    fn matugen_json_needs_every_mapped_role_and_garbage_is_none() {
        // A partial JSON is a failed run: the mapping needs every role,
        // so the caller keeps the current theme instead of a half one.
        let minimal = r##"{"colors": {"surface": {"default": {"color": "#abcdef"}}}}"##;
        assert!(parse_matugen_json(minimal).is_none());
        assert!(parse_matugen_json("not json at all").is_none());
        assert!(parse_matugen_json("{}").is_none());
    }

    /// The spawned fake logs from its own process, so the log line lands
    /// asynchronously after `spawn` returns: wait for it, bounded.
    fn wait_for_log(log: &FakeLog, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if log.lines().iter().any(|line| line.contains(needle)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("no log line containing {needle:?}: {:?}", log.lines());
    }

    #[test]
    fn the_theme_mapping_covers_every_color_token_the_desktop_renders() {
        let colors = parse_matugen_json(MATUGEN_JSON).expect("fixture parses");
        let mut map = map_theme_tokens(&colors);
        map.sort();
        let mut expected: Vec<&str> = [
            "bg", "fg", "accent", "hover", "card", "muted", "on_accent",
            "urgent", "pill", "selected", "divider", "faint", "accent_deep",
            "blush", "track", "umber", "olive",
        ]
        .to_vec();
        expected.sort_unstable();
        let keys: Vec<&str> = map.iter().map(|(key, _)| *key).collect();
        assert_eq!(keys, expected, "no preset color token may stay stale");
        let value = |key: &str| map.iter().find(|(k, _)| *k == key).map(|(_, v)| v.clone()).unwrap();
        assert_eq!(value("bg"), "#fff8f6", "paper from the surface");
        assert_eq!(value("fg"), "#231a16", "ink from on_surface");
        assert_eq!(value("accent"), "#8e4d31", "primary");
        assert_eq!(value("hover"), "#f6e4de", "surface_container_high");
        assert_eq!(value("card"), "#fceae4", "surface_container");
        assert_eq!(value("muted"), "#53433e", "on_surface_variant");
        assert_eq!(value("on_accent"), "#ffffff", "on_primary");
        assert_eq!(value("urgent"), "#93000a", "error");
        assert_eq!(value("accent_deep"), "#33120a", "on_primary_container");
    }

    #[test]
    fn the_theme_mapping_keeps_readable_light_contrast() {
        let colors = parse_matugen_json(MATUGEN_JSON).expect("fixture parses");
        let map = map_theme_tokens(&colors);
        let value = |key: &str| {
            map.iter().find(|(k, _)| *k == key).map(|(_, v)| v.clone()).expect("token")
        };
        // WCAG relative-luminance contrast of the pairs that carry text:
        // the paper/ink pair and the accent/content pair must stay
        // readable (light mode's own guarantee, pinned here so a mapping
        // change can never silently break it).
        assert!(contrast_ratio(&value("fg"), &value("bg")) >= 4.5);
        assert!(contrast_ratio(&value("on_accent"), &value("accent")) >= 4.5);
        assert!(contrast_ratio(&value("muted"), &value("bg")) >= 3.0);
        assert!(contrast_ratio(&value("accent_deep"), &value("bg")) >= 4.5);
    }

    /// WCAG 2.x relative-luminance contrast ratio between two `#rrggbb`
    /// colors (the test's own reading of the spec).
    fn contrast_ratio(a: &str, b: &str) -> f64 {
        fn channel(digits: u8) -> f64 {
            let c = f64::from(digits) / 255.0;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        }
        fn luminance(hex: &str) -> f64 {
            let digits = hex.strip_prefix('#').expect("hex");
            let byte = |i: usize| u8::from_str_radix(&digits[i..i + 2], 16).expect("hex");
            0.2126 * channel(byte(0)) + 0.7152 * channel(byte(2)) + 0.0722 * channel(byte(4))
        }
        let (la, lb) = (luminance(a), luminance(b));
        let (hi, lo) = (la.max(lb), la.min(lb));
        (hi + 0.05) / (lo + 0.05)
    }

    // -----------------------------------------------------------------
    // The pick flow with fakes
    // -----------------------------------------------------------------

    #[test]
    fn a_pick_stops_an_active_service_draws_fill_and_persists() {
        let dir = temp_dir("pick");
        let (log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let image = tiny_png_file(&dir, "chosen.png");
        let own = std::sync::Mutex::new(Vec::new());
        let report = apply_pick(&image, &env, &own, true);
        assert!(report.stopped_service, "an active rotation service is stopped");
        assert!(report.drew, "swaybg draws the pick");
        assert!(report.persisted, "the pick persists under the state dir");
        assert!(report.theme.is_some(), "matugen derived the theme");
        // Order contract (L10 defect 1): the draw starts and survives
        // BEFORE the rotation service is stopped.
        let lines = log.lines();
        let stop = lines.iter().position(|l| l.contains("stop wallpapers-rotate-fake.service"));
        let draw = lines.iter().position(|l| l.contains("fill") && l.contains("chosen.png"));
        assert!(stop.is_some(), "systemctl stop ran: {lines:?}");
        assert!(draw.is_some(), "swaybg -m fill -i ran: {lines:?}");
        assert!(draw.unwrap() < stop.unwrap(), "the draw survives BEFORE the stop: {lines:?}");
        assert_eq!(load_persisted_pick(&env), Some(image.clone()));
        cleanup(&dir);
    }

    #[test]
    fn a_pick_never_stops_the_service_when_swaybg_is_unavailable() {
        let dir = temp_dir("pick-nosway");
        let (log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let image = tiny_png_file(&dir, "chosen.png");
        let env = PickEnv { swaybg: None, ..env };
        let own = std::sync::Mutex::new(Vec::new());
        let report = apply_pick(&image, &env, &own, true);
        assert!(!report.drew, "nothing drew");
        assert!(!report.stopped_service, "the rotation service keeps running");
        let lines = log.lines();
        assert!(
            !lines.iter().any(|l| l.contains("stop")),
            "no systemctl stop: {lines:?}"
        );
        cleanup(&dir);
    }

    #[test]
    fn a_pick_of_a_missing_image_leaves_everything_alone() {
        let dir = temp_dir("pick-gone");
        let (log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let ghost = dir.join("ghost.png"); // never created
        let own = std::sync::Mutex::new(Vec::new());
        let report = apply_pick(&ghost, &env, &own, true);
        assert!(!report.drew && !report.stopped_service && !report.persisted);
        assert!(report.theme.is_none(), "no image, no theme");
        assert!(log.lines().is_empty(), "nothing ran: {:?}", log.lines());
        assert!(!env.state_file.exists(), "no state written");
        cleanup(&dir);
    }

    #[test]
    fn a_pick_degrades_without_systemctl_but_still_draws_and_persists() {
        let dir = temp_dir("pick-nosystemd");
        let (log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let image = tiny_png_file(&dir, "chosen.png");
        let env = PickEnv { systemctl: None, ..env };
        let own = std::sync::Mutex::new(Vec::new());
        let report = apply_pick(&image, &env, &own, true);
        assert!(report.drew && report.persisted, "the pick lands");
        assert!(!report.stopped_service, "nothing to stop with");
        let lines = log.lines();
        assert!(lines.iter().any(|l| l.contains("fill")), "the draw ran: {lines:?}");
        assert!(!lines.iter().any(|l| l.contains("stop")), "no stop attempt: {lines:?}");
        cleanup(&dir);
    }

    #[test]
    fn a_failed_matugen_run_keeps_the_wallpaper_and_the_theme() {
        let dir = temp_dir("pick-matu");
        let (log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let image = tiny_png_file(&dir, "chosen.png");
        let failing = FakeBin::logging("matugen", &log.0, "exit 1\n");
        let env = PickEnv { matugen: Some(failing.path.clone()), ..env };
        let own = std::sync::Mutex::new(Vec::new());
        let report = apply_pick(&image, &env, &own, true);
        assert!(report.drew && report.persisted, "the wallpaper still applies");
        assert!(report.theme.is_none(), "no matugen, theme stays");
        cleanup(&dir);
    }

    #[test]
    fn a_pick_replaces_only_the_swaybg_processes_oh_shell_started() {
        let dir = temp_dir("pick-replace");
        let (log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let image = tiny_png_file(&dir, "chosen.png");
        // A previous pick's child: a real process (a fake long-lived swaybg).
        let sleeper = FakeBin::new("swaybg-old", "sleep 30\n");
        let previous = std::process::Command::new(&sleeper.path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn old");
        let own = std::sync::Mutex::new(vec![previous]);
        // The replacement also lives a while, so the test can observe it
        // running before killing it (never a lingering process).
        let long_swaybg = FakeBin::logging("swaybg", &log.0, "sleep 30\n");
        let env = PickEnv { swaybg: Some(long_swaybg.path.clone()), ..env };
        let report = apply_pick(&image, &env, &own, false);
        assert!(report.drew);
        let mut new_child = {
            let mut own = own.lock().expect("lock");
            assert_eq!(own.len(), 1, "exactly one tracked swaybg after the pick");
            own.pop().expect("the new child")
        };
        // The NEW child is alive; the OLD one was killed and reaped.
        assert!(new_child.try_wait().expect("poll new").is_none(), "the new swaybg lives");
        wait_for_log(&log, "fill");
        assert!(log.lines().iter().any(|l| l.contains("fill")), "the new draw ran");
        new_child.kill().expect("stop the test's fake swaybg");
        new_child.wait().expect("reap");
        cleanup(&dir);
    }

    #[test]
    fn a_failed_draw_keeps_the_previous_wallpaper_running() {
        let dir = temp_dir("pick-spawn-fail");
        let env = env_with(&dir, Some(&dir.join("no-such-swaybg")), None, None, "s.service");
        let image = tiny_png_file(&dir, "chosen.png");
        let sleeper = FakeBin::new("swaybg-old", "sleep 30\n");
        let previous = std::process::Command::new(&sleeper.path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn old");
        let own = std::sync::Mutex::new(vec![previous]);
        let report = apply_pick(&image, &env, &own, false);
        assert!(!report.drew, "the spawn failed");
        let mut own = own.lock().expect("lock");
        assert_eq!(own.len(), 1, "the previous swaybg was not killed");
        let mut still = own.pop().expect("previous");
        assert!(still.try_wait().expect("poll").is_none(), "it is still running");
        still.kill().expect("stop the test's fake swaybg");
        still.wait().expect("reap");
        drop(own);
        cleanup(&dir);
    }

    #[test]
    fn the_state_file_round_trips_and_tolerates_dirt() {
        let dir = temp_dir("state");
        let env = env_with(&dir, None, None, None, "s.service");
        let image = PathBuf::from("/tmp/oh-f16-test/walls/x.png");
        persist_pick(&env, &image);
        assert_eq!(load_persisted_pick(&env), Some(image));
        std::fs::write(&env.state_file, "   \n").expect("blank");
        assert_eq!(load_persisted_pick(&env), None, "a blank state file holds no pick");
        let absent = PickEnv {
            state_file: dir.join("state/oh-shell/absent"),
            ..env.clone()
        };
        assert_eq!(load_persisted_pick(&absent), None, "a missing state file holds no pick");
        cleanup(&dir);
    }

    #[test]
    fn the_startup_pin_applies_a_persisted_pick_and_nothing_without_one() {
        let dir = temp_dir("pin");
        let (log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let image = tiny_png_file(&dir, "pinned.png");
        persist_pick(&env, &image);
        let own = std::sync::Mutex::new(Vec::new());
        let report = startup_pin(&env, &own);
        assert!(report.drew && report.stopped_service, "the pin re-applies");
        assert!(!report.persisted, "the state file is already there");
        wait_for_log(&log, "pinned.png");
        let lines = log.lines();
        let stop = lines.iter().position(|l| l.contains("stop"));
        let draw = lines.iter().position(|l| l.contains("fill") && l.contains("pinned.png"));
        assert!(stop.is_some() && draw.is_some(), "both ran: {lines:?}");

        // No state file: nothing runs, the rotation keeps going.
        let empty_env = PickEnv {
            state_file: dir.join("state/oh-shell/absent"),
            ..env.clone()
        };
        let own2 = std::sync::Mutex::new(Vec::new());
        let quiet = startup_pin(&empty_env, &own2);
        assert!(!quiet.drew && !quiet.stopped_service, "no pick, no action");
        cleanup(&dir);
    }

    #[test]
    fn the_startup_pin_skips_a_pick_whose_image_is_gone() {
        let dir = temp_dir("pin-gone");
        let (log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        persist_pick(&env, &dir.join("vanished.png"));
        let own = std::sync::Mutex::new(Vec::new());
        let report = startup_pin(&env, &own);
        assert!(!report.drew && !report.stopped_service, "the rotation service keeps running");
        assert!(log.lines().is_empty());
        cleanup(&dir);
    }

    #[test]
    fn binary_resolution_walks_a_given_path_variable_only() {
        let dir = temp_dir("resolve");
        let bin = FakeBin::logging("swaybg", &dir.join("unused.log"), "");
        // Explicit absolute path: used as-is.
        assert_eq!(
            resolve_binary(bin.path.to_str().expect("utf8"), &std::ffi::OsString::new()),
            Some(bin.path.clone())
        );
        // A name found on the passed PATH (the fake's own directory).
        let path_var = std::ffi::OsString::from(format!("/nonexistent:{}", bin.dir.display()));
        assert_eq!(resolve_binary("swaybg", &path_var), Some(bin.path.clone()));
        // Nowhere on the PATH and not a path: unavailable.
        assert_eq!(resolve_binary("swaybg", &std::ffi::OsString::from("/nonexistent")), None);
        cleanup(&dir);
    }

    // -----------------------------------------------------------------
    // The worker: scans, thumbnails and picks off the event loop
    // -----------------------------------------------------------------

    #[test]
    fn the_worker_delivers_scan_and_deduped_thumb_events() {
        let dir = temp_dir("worker");
        let image = tiny_png_file(&dir, "w.png");
        std::fs::write(dir.join("note.txt"), b"x").expect("write");
        let (tx, rx) = mpsc::channel();
        let env = env_with(&dir, None, None, None, "s.service");
        let worker = WallpaperWorker::new(move |event| tx.send(event).is_ok(), env);
        worker.request(WallpaperTask::Scan { dir: dir.clone(), origin: 0 });
        worker.request(WallpaperTask::Thumb { path: image.clone(), origin: 0 });
        worker.request(WallpaperTask::Thumb { path: image.clone(), origin: 0 });
        let mut scanned = false;
        let mut thumbs = 0usize;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(WallpaperEvent::Scanned { dir: got, paths }) => {
                    assert_eq!(got, dir);
                    assert_eq!(paths, vec![image.clone()], "images only");
                    scanned = true;
                }
                Ok(WallpaperEvent::Thumb { path, thumb }) => {
                    assert_eq!(path, image);
                    assert!(thumb.is_some(), "a decodable image yields a pixmap");
                    thumbs += 1;
                }
                Ok(other) => panic!("unexpected event {other:?}"),
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(err) => panic!("channel: {err}"),
            }
        }
        assert!(scanned, "the scan arrived");
        assert_eq!(thumbs, 1, "a repeated thumb request dedupes to one decode");
        cleanup(&dir);
    }

    #[test]
    fn the_worker_delivers_the_pick_report_with_the_theme() {
        let dir = temp_dir("worker-pick");
        let (_log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let image = tiny_png_file(&dir, "picked.png");
        let (tx, rx) = mpsc::channel();
        let worker = WallpaperWorker::new(move |event| tx.send(event).is_ok(), env);
        worker.request(WallpaperTask::Pick {
            path: image.clone(),
            derive_theme: true,
            theme: None,
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut picked = None;
        while std::time::Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(WallpaperEvent::Picked(report)) => {
                    picked = Some(report);
                    break;
                }
                Ok(WallpaperEvent::Thumb { .. }) => {}
                Ok(other) => panic!("unexpected event {other:?}"),
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(err) => panic!("channel: {err}"),
            }
        }
        let report = picked.expect("the pick event arrived");
        assert!(report.drew && report.stopped_service && report.persisted);
        assert!(report.theme.is_some());
        cleanup(&dir);
    }

    // -----------------------------------------------------------------
    // L10 defects: the draw is proven before anything is given up
    // -----------------------------------------------------------------

    #[test]
    fn a_non_executable_swaybg_is_unavailable_so_nothing_is_stopped() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("pick-noexec");
        let (log, env, swaybg, _systemctl, _matugen) = running_env(&dir);
        let image = tiny_png_file(&dir, "chosen.png");
        std::fs::set_permissions(&swaybg.path, std::fs::Permissions::from_mode(0o644))
            .expect("chmod");
        let own = std::sync::Mutex::new(Vec::new());
        let report = apply_pick(&image, &env, &own, false);
        assert!(!report.drew && !report.stopped_service && !report.persisted);
        assert!(log.lines().is_empty(), "nothing ran: {:?}", log.lines());
        assert!(!env.state_file.exists(), "a failed draw is never persisted");
        cleanup(&dir);
    }

    #[test]
    fn a_swaybg_that_dies_on_start_keeps_the_service_and_the_previous_wallpaper() {
        let dir = temp_dir("pick-dies");
        let (log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let crashing = FakeBin::logging("swaybg", &log.0, "exit 1\n");
        let env = PickEnv { swaybg: Some(crashing.path.clone()), ..env };
        let image = tiny_png_file(&dir, "chosen.png");
        let sleeper = FakeBin::new("swaybg-old", "sleep 30\n");
        let previous = std::process::Command::new(&sleeper.path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn old");
        let own = std::sync::Mutex::new(vec![previous]);
        let report = apply_pick(&image, &env, &own, false);
        assert!(!report.drew && !report.stopped_service && !report.persisted);
        assert!(
            !log.lines().iter().any(|line| line.contains("stop")),
            "the rotation service is never stopped for a failed draw: {:?}",
            log.lines()
        );
        let mut own = own.lock().expect("lock");
        assert_eq!(own.len(), 1, "the previous wallpaper is not killed");
        let mut still = own.pop().expect("previous");
        assert!(still.try_wait().expect("poll").is_none(), "it still runs");
        still.kill().expect("stop");
        still.wait().expect("reap");
        drop(own);
        cleanup(&dir);
    }

    #[test]
    fn a_pick_of_an_undecodable_image_touches_nothing() {
        let dir = temp_dir("pick-junk");
        let (log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let junk = dir.join("junk.png");
        std::fs::write(&junk, b"definitely not an image").expect("write");
        let own = std::sync::Mutex::new(Vec::new());
        let report = apply_pick(&junk, &env, &own, true);
        assert!(!report.drew && !report.stopped_service && !report.persisted);
        assert!(report.theme.is_none());
        assert!(log.lines().is_empty(), "no process ran: {:?}", log.lines());
        assert!(!env.state_file.exists());
        cleanup(&dir);
    }

    #[test]
    fn a_wedged_systemctl_is_bounded_and_never_wedges_the_pick() {
        let dir = temp_dir("pick-hang-systemctl");
        let (log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let hanging = FakeBin::logging(
            "systemctl",
            &log.0,
            "if [ \"$2\" = is-active ]; then exit 0; fi\nsleep 30\n",
        );
        let env = PickEnv {
            systemctl: Some(hanging.path.clone()),
            systemctl_timeout: Duration::from_millis(100),
            ..env
        };
        let image = tiny_png_file(&dir, "chosen.png");
        let own = std::sync::Mutex::new(Vec::new());
        let started = Instant::now();
        let report = apply_pick(&image, &env, &own, false);
        assert!(started.elapsed() < Duration::from_secs(2), "bounded, not 30s");
        assert!(report.drew && report.persisted, "the pick still lands");
        assert!(!report.stopped_service, "a timed-out stop is reported as not stopped");
        cleanup(&dir);
    }

    #[test]
    fn a_wedged_matugen_is_bounded_and_keeps_the_theme() {
        let dir = temp_dir("pick-hang-matugen");
        let (log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let hanging = FakeBin::logging("matugen", &log.0, "sleep 30\n");
        let env = PickEnv {
            matugen: Some(hanging.path.clone()),
            matugen_timeout: Duration::from_millis(100),
            ..env
        };
        let image = tiny_png_file(&dir, "chosen.png");
        let own = std::sync::Mutex::new(Vec::new());
        let started = Instant::now();
        let report = apply_pick(&image, &env, &own, true);
        assert!(started.elapsed() < Duration::from_secs(2), "bounded, not 30s");
        assert!(report.drew && report.persisted, "the wallpaper still applies");
        assert!(report.theme.is_none(), "no palette, the theme stays");
        cleanup(&dir);
    }

    // -----------------------------------------------------------------
    // L10 defects: state, paths, cancellation and serialization
    // -----------------------------------------------------------------

    #[test]
    fn the_state_file_is_atomic_and_lossless_for_non_utf8_paths() {
        use std::ffi::OsString;
        let dir = temp_dir("state-raw");
        let env = env_with(&dir, None, None, None, "s.service");
        let image = PathBuf::from(OsString::from_vec(vec![b'/', b't', b'm', b'p', 0xff, b' ', b'x']));
        assert!(persist_pick(&env, &image));
        assert_eq!(load_persisted_pick(&env), Some(image.clone()));
        let bytes = std::fs::read(&env.state_file).expect("state bytes");
        assert_eq!(bytes.last(), Some(&0), "NUL-terminated, not a lossy display string");
        assert!(bytes.starts_with(image.as_os_str().as_bytes()));
        let leftovers: Vec<_> = std::fs::read_dir(env.state_file.parent().expect("dir"))
            .expect("list")
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "no temp file survives");
        cleanup(&dir);
    }

    #[test]
    fn a_relative_wallpaper_path_is_made_absolute_so_a_dash_is_never_an_option() {
        let cwd = std::env::current_dir().expect("cwd");
        assert_eq!(absolute_path(Path::new("-walls/a.png")), cwd.join("-walls/a.png"));
        assert_eq!(wallpapers_dir(Some("-walls")), Some(cwd.join("-walls")));
        assert_eq!(absolute_path(Path::new("/already/absolute.png")), PathBuf::from("/already/absolute.png"));
    }

    #[test]
    fn closing_one_frame_keeps_another_frames_previews_and_every_pick() {
        let mut queue = std::collections::VecDeque::from(vec![
            WallpaperTask::Scan { dir: PathBuf::from("/wall"), origin: 0 },
            WallpaperTask::Thumb { path: PathBuf::from("/a.png"), origin: 0 },
            WallpaperTask::Pick { path: PathBuf::from("/pick.png"), derive_theme: false, theme: None },
            WallpaperTask::Thumb { path: PathBuf::from("/b.png"), origin: 1 },
            WallpaperTask::Pin,
        ]);
        let mut pending = std::collections::HashSet::from([
            (0usize, PathBuf::from("/a.png")),
            (1usize, PathBuf::from("/b.png")),
        ]);
        retain_previews_for_others(&mut queue, &mut pending, 0);
        let remaining: Vec<String> = queue
            .iter()
            .map(|task| match task {
                WallpaperTask::Scan { origin, .. } => format!("scan{origin}"),
                WallpaperTask::Thumb { origin, .. } => format!("thumb{origin}"),
                WallpaperTask::Pick { .. } => "pick".to_string(),
                WallpaperTask::Pin => "pin".to_string(),
            })
            .collect();
        assert_eq!(remaining, ["pick", "thumb1", "pin"]);
        assert_eq!(pending, std::collections::HashSet::from([(1usize, PathBuf::from("/b.png"))]));
    }

    #[test]
    fn the_startup_pin_and_a_user_pick_are_serialized_old_then_new() {
        let dir = temp_dir("pin-serial");
        let (log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let old = tiny_png_file(&dir, "old.png");
        let new = tiny_png_file(&dir, "new.png");
        assert!(persist_pick(&env, &old));
        let (tx, rx) = mpsc::channel();
        let worker = WallpaperWorker::new(move |event| tx.send(event).is_ok(), env);
        let own = worker.own_swaybg_handle();
        worker.request(WallpaperTask::Pin);
        worker.request(WallpaperTask::Pick {
            path: new.clone(),
            derive_theme: false,
            theme: None,
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut picked = false;
        while Instant::now() < deadline && !picked {
            if let Ok(WallpaperEvent::Picked(_)) = rx.recv_timeout(Duration::from_millis(500)) {
                picked = true;
            }
        }
        assert!(picked, "the pick event arrived after the pin");
        let lines = log.lines();
        let old_at = lines.iter().position(|line| line.contains("old.png")).expect("pin drew");
        let new_at = lines.iter().position(|line| line.contains("new.png")).expect("pick drew");
        assert!(old_at < new_at, "the pin cannot overwrite the newer pick: {lines:?}");
        for mut child in own.lock().expect("lock").drain(..) {
            let _ = child.kill();
            let _ = child.wait();
        }
        cleanup(&dir);
    }

    #[test]
    fn a_late_matugen_never_overwrites_a_newer_theme_intent() {
        let dir = temp_dir("theme-intent");
        let (log, env, _swaybg, _systemctl, _matugen) = running_env(&dir);
        let gate = dir.join("gate");
        let json_path = dir.join("matugen.json");
        std::fs::write(&json_path, MATUGEN_JSON).expect("fixture");
        let matugen = FakeBin::new(
            "matugen",
            &format!(
                "while [ ! -f '{}' ]; do sleep 0.01; done\ncat '{}'\n",
                gate.display(),
                json_path.display()
            ),
        );
        let config = dir.join("config.toml");
        std::fs::write(&config, crate::theme::DEFAULT_CONFIG).expect("config");
        let env = PickEnv { matugen: Some(matugen.path.clone()), ..env };
        let image = tiny_png_file(&dir, "chosen.png");
        let (tx, rx) = mpsc::channel();
        let worker = WallpaperWorker::new(move |event| tx.send(event).is_ok(), env);
        let intent = worker.intent_handle();
        let own = worker.own_swaybg_handle();
        intent.store(2, std::sync::atomic::Ordering::SeqCst);
        worker.request(WallpaperTask::Pick {
            path: image.clone(),
            derive_theme: true,
            theme: Some(ThemeWrite { generation: 1, config_file: config.clone() }),
        });
        std::fs::write(&gate, b"go").expect("release");
        let report = loop {
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(WallpaperEvent::Picked(report)) => break report,
                Ok(_) => {}
                Err(err) => panic!("no pick event: {err}"),
            }
        };
        assert!(!report.theme_written, "the stale generation is dropped");
        assert_eq!(
            std::fs::read_to_string(&config).expect("config"),
            crate::theme::DEFAULT_CONFIG,
            "the manual (newer) theme is never overwritten"
        );

        // The current generation writes through the atomic, evaluated writer.
        worker.request(WallpaperTask::Pick {
            path: image,
            derive_theme: true,
            theme: Some(ThemeWrite { generation: 2, config_file: config.clone() }),
        });
        let report = loop {
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(WallpaperEvent::Picked(report)) => break report,
                Ok(_) => {}
                Err(err) => panic!("no second pick event: {err}"),
            }
        };
        assert!(report.theme_written);
        let written = std::fs::read_to_string(&config).expect("config");
        assert!(written.contains("bg = \"#fff8f6\""), "the derived paper landed: {written}");
        assert!(log.lines().iter().any(|line| line.contains("chosen.png")));
        for mut child in own.lock().expect("lock").drain(..) {
            let _ = child.kill();
            let _ = child.wait();
        }
        cleanup(&dir);
    }

    // -----------------------------------------------------------------
    // L10 defect 3: exit-with-parent, proven across a real process exit
    // -----------------------------------------------------------------

    #[test]
    fn pdeath_child_helper() {
        // Runs only in the nested helper invocation (see the test below):
        // spawn one swaybg through the production path and exit without
        // touching it, so only PR_SET_PDEATHSIG can end it.
        let (Some(swaybg), Some(pid_file)) = (
            std::env::var_os("OH_F16_PDEATH_SWAYBG"),
            std::env::var_os("OH_F16_PDEATH_PIDFILE"),
        ) else {
            return;
        };
        let child = spawn_swaybg(Path::new(&swaybg), Path::new("/tmp/oh-f16-pdeath.png"))
            .expect("spawn the fake swaybg");
        std::fs::write(&pid_file, child.id().to_string()).expect("pid file");
        // `child` drops here: dropping a Child never kills it.
    }

    #[test]
    fn swaybg_exits_with_its_parent_instead_of_accumulating_orphans() {
        let dir = temp_dir("pdeath");
        let sleeper = FakeBin::new("swaybg-pdeath", "sleep 30\n");
        let pid_file = dir.join("child.pid");
        let exe = std::env::current_exe().expect("test executable");
        let status = std::process::Command::new(exe)
            .args(["--exact", "desktop::wallpaper::tests::pdeath_child_helper", "--nocapture"])
            .env("OH_F16_PDEATH_SWAYBG", &sleeper.path)
            .env("OH_F16_PDEATH_PIDFILE", &pid_file)
            .status()
            .expect("run the helper");
        assert!(status.success(), "the helper test passed");
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .expect("pid file")
            .trim()
            .parse()
            .expect("pid");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Path::new(&format!("/proc/{pid}")).exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "the swaybg child died with its parent (no orphan)"
        );
        cleanup(&dir);
    }

    fn cleanup(dir: &Path) {
        // Test scratch lives in the system temp dir; tests remove what
        // they created (the task's temp-dir rule).
        let _ = std::fs::remove_dir_all(dir);
    }
}
