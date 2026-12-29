//! F17 T9 S11: the Media tab's radial spectrum — `cava` as an OPTIONAL
//! runtime dependency (S11: «fuera del circulo se muestre el "eco" de
//! como suena», reference image 2).
//!
//! The shell spawns the installed `cava` binary with a GENERATED config
//! (raw binary output on stdout, 60 bars, 30 fps — the frame rate is
//! bounded at the source) and parses its frames off the UI thread, the
//! same seam [`crate::stats::Sampler`] uses: the reader thread owns the
//! pipe, the UI only polls a mutex-guarded snapshot behind
//! [`Visualizer::snapshot`]. The lifecycle belongs to the wiring in
//! `main.rs`: the process (and the repaint pace timer) exist exactly
//! while a Media tab is visible AND its displayed player is playing, and
//! the handle's [`Drop`] kills and reaps the child on hide, pause and
//! exit. An orphan can never outlive the shell either way: the child
//! carries `PR_SET_PDEATHSIG = SIGKILL` (kernel-guaranteed even on
//! `std::process::exit`, which skips destructors) plus the usual
//! getppid race check.
//!
//! Degradation contract: cava absent at spawn or dead mid-run is ONE
//! log line per session each (the wiring owns the flags) and static
//! bars — the renderer falls back to [`static_values`]; the shell never
//! exits over it and never retries per frame.
//!
//! Data contract: cava's `16bit` raw stream is little-endian `u16` bar
//! heights 0..65530 (autosens-normalized). [`normalize_frame`] maps one
//! frame to 0..1 floats and applies upstream caelestia's own Monstercat
//! pass (±1/1.5 falloff, both directions — their `CavaProcessor`) so the
//! crown reads as one smooth ring like the reference.
//!
//! No config file of the user is ever touched: the generated config
//! lives under `XDG_RUNTIME_DIR` (fallback: the temp dir) and is deleted
//! on stop.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

/// The bar count (upstream caelestia `visualiserBars` default) — the
/// crown around the media tab's cover disc.
pub const SPECTRUM_BARS: usize = 60;

/// One frame of normalized bar heights, 0..=1, bass → treble.
pub type SpectrumValues = [f32; SPECTRUM_BARS];

/// One raw frame's bytes: `SPECTRUM_BARS` × little-endian `u16`.
pub const FRAME_BYTES: usize = SPECTRUM_BARS * 2;

/// The cava frame rate (the render pace rides it: ~30 fps max).
pub const FRAMERATE: u32 = 30;

/// Upstream caelestia's `cava_init` window («recommended: 50, 10000»).
const LOWER_CUTOFF_HZ: u32 = 50;
const HIGHER_CUTOFF_HZ: u32 = 10_000;

/// Upstream's Monstercat falloff (their `inv = 1.0 / 1.5`).
const MONSTERCAT_FALLOFF: f32 = 1.0 / 1.5;

/// cava's raw `16bit` ceiling (its own config docs: «0-65530»).
const RAW_MAX: f32 = 65_530.0;

/// Maps ONE little-endian `u16` frame (exactly [`FRAME_BYTES`] bytes) to
/// normalized 0..=1 heights, then smooths neighbors with upstream's
/// double Monstercat pass (left→right, right→left, max-combined) and
/// clamps — a value never escapes 0..=1 in either direction.
pub fn normalize_frame(frame: &[u8]) -> Option<SpectrumValues> {
    if frame.len() != FRAME_BYTES {
        return None;
    }
    let mut values: SpectrumValues = [0.0; SPECTRUM_BARS];
    for (slot, pair) in values.iter_mut().zip(frame.chunks_exact(2)) {
        *slot = (f32::from(u16::from_le_bytes([pair[0], pair[1]])) / RAW_MAX).clamp(0.0, 1.0);
    }
    // Upstream CavaProcessor's Monstercat filter, verbatim: a left→right
    // pass, a right→left pass, each decaying by 1/1.5 per bar and never
    // lowering a value — the crown reads as one smooth ring.
    let mut carry = 0.0;
    for value in &mut values {
        carry = (*value).max(carry * MONSTERCAT_FALLOFF);
        *value = carry;
    }
    carry = 0.0;
    for value in values.iter_mut().rev() {
        carry = (*value).max(carry * MONSTERCAT_FALLOFF);
        *value = carry;
    }
    Some(values)
}

/// Assembles cava's raw byte stream into frames across arbitrary chunk
/// boundaries (a pipe read may end mid-frame). Holds at most one frame
/// of carry-over; the fixed frame size resynchronizes naturally.
#[derive(Debug, Default)]
pub struct FrameAssembler {
    carry: Vec<u8>,
}

impl FrameAssembler {
    pub fn new() -> Self {
        Self { carry: Vec::with_capacity(FRAME_BYTES) }
    }

    /// Feeds one read; returns the LAST complete frame in the chunk
    /// (the renderer only ever needs the newest), `None` when the chunk
    /// holds no full frame yet.
    pub fn feed(&mut self, chunk: &[u8]) -> Option<SpectrumValues> {
        self.carry.extend_from_slice(chunk);
        let mut newest = None;
        while self.carry.len() >= FRAME_BYTES {
            // Drain one frame; the remainder stays as carry-over. The
            // fixed frame size keeps the stream locked on after any
            // partial read.
            newest = normalize_frame(&self.carry[..FRAME_BYTES]);
            self.carry.drain(..FRAME_BYTES);
        }
        newest
    }
}

/// The generated cava config: raw binary u16 output on stdout at
/// [`FRAMERATE`], [`SPECTRUM_BARS`] bars, upstream's cutoff window,
/// autosens, cava's own noise reduction at upstream's strength, and
/// Monstercat OFF there (the falloff is ours, in [`normalize_frame`] —
/// one filter, one owner). The `[input]` section stays unset: cava then
/// picks its own best supported capture (pipewire where built, else
/// pulse, …) — the most portable default there is.
pub fn config_text() -> String {
    format!(
        "[general]\n\
         bars = {bars}\n\
         framerate = {framerate}\n\
         autosens = 1\n\
         lower_cutoff_freq = {lower}\n\
         higher_cutoff_freq = {higher}\n\
         sleep_timer = 0\n\
         \n\
         [output]\n\
         method = raw\n\
         raw_target = /dev/stdout\n\
         data_format = binary\n\
         bit_format = 16bit\n\
         \n\
         [smoothing]\n\
         monstercat = 0\n\
         noise_reduction = 85\n",
        bars = SPECTRUM_BARS,
        framerate = FRAMERATE,
        lower = LOWER_CUTOFF_HZ,
        higher = HIGHER_CUTOFF_HZ,
    )
}

/// The no-cava fallback heights: ONE deterministic profile per session —
/// a bass-heavy arch with two gentle bumps, the crown's idle shape.
/// Never animated, never random: the same 60 numbers every frame.
pub fn static_values() -> &'static SpectrumValues {
    use std::sync::OnceLock;
    static PROFILE: OnceLock<SpectrumValues> = OnceLock::new();
    PROFILE.get_or_init(|| {
        let mut values: SpectrumValues = [0.0; SPECTRUM_BARS];
        for (index, value) in values.iter_mut().enumerate() {
            let i = index as f32;
            // A bass arch decaying into the treble, with two gentle
            // bumps — a plausible idle crown with real dynamic range,
            // nothing animated.
            let arch = 0.95 * (-(i / 20.0).powi(2)).exp();
            let mid_bump = 0.42 * (-((i - 28.0) / 8.0).powi(2)).exp();
            let treble_bump = 0.26 * (-((i - 47.0) / 5.0).powi(2)).exp();
            // A gentle deterministic wobble keeps neighbor bars from
            // reading as one solid wall (the reference's sunburst has
            // visibly uneven lengths at idle too).
            let wobble = 0.06 * (i * 1.7).sin();
            *value = (arch + mid_bump + treble_bump + wobble).clamp(0.05, 1.0);
        }
        values
    })
}

/// Locates the `cava` executable on `PATH` (no `which` subprocess, no
/// shell). `None` = the optional dependency is not installed.
pub fn find_cava() -> Option<PathBuf> {
    find_cava_in(&std::env::var("PATH").unwrap_or_default())
}

/// The pure search over one `PATH`-shaped string (testable without
/// touching the process environment).
fn find_cava_in(paths: &str) -> Option<PathBuf> {
    std::env::split_paths(paths)
        .map(|dir| dir.join("cava"))
        .find(|candidate| candidate.is_file())
}

/// Why a spawn refused to happen (the wiring logs it ONCE per session).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpawnFailure {
    /// No `cava` executable on `PATH`.
    Missing,
    /// Found but the spawn itself failed (permissions, fork limits…).
    ExecFailed(String),
}

impl std::fmt::Display for SpawnFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SpawnFailure::Missing => write!(f, "cava not found on PATH"),
            SpawnFailure::ExecFailed(why) => write!(f, "cava spawn failed: {why}"),
        }
    }
}

/// The shared newest-frame slot (reader writes, UI polls).
#[derive(Default)]
struct Shared {
    snapshot: Option<(u64, SpectrumValues)>,
    /// Set once when the child died before the handle stopped it.
    death: Option<String>,
}

/// The running cava process and its reader thread (the stats sampler's
/// seam). Snapshot polling never blocks the UI meaningfully; every
/// blocking IO lives on the reader thread; [`Drop`] kills and reaps the
/// child and deletes the generated config.
pub struct Visualizer {
    shared: Arc<Mutex<Shared>>,
    killer: Arc<Mutex<Option<std::process::Child>>>,
    config_path: PathBuf,
    worker: Option<JoinHandle<()>>,
}

impl Visualizer {
    /// Spawns the system `cava` (PATH lookup) with the generated config.
    pub fn start() -> Result<Self, SpawnFailure> {
        let program = find_cava().ok_or(SpawnFailure::Missing)?;
        let config_path = write_config_file()?;
        let args = vec!["-p".to_string(), config_path.display().to_string()];
        Self::spawn(program.display().to_string(), args, config_path)
    }

    /// The test seam: identical lifecycle, an injected program line.
    pub fn start_with(program: &str, args: &[&str]) -> Result<Self, SpawnFailure> {
        let config_path = write_config_file()?;
        let mut owned: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
        owned.push(config_path.display().to_string());
        Self::spawn(program.to_string(), owned, config_path)
    }

    /// The one spawn path: PDEATHSIG child (orphan-proof), piped stdout,
    /// silent stderr, the reader thread owns the pipe and the kill slot.
    fn spawn<I: IntoIterator<Item = String>>(
        program: String,
        args: I,
        config_path: PathBuf,
    ) -> Result<Self, SpawnFailure> {
        use std::io::Read;
        use std::os::unix::process::CommandExt;

        let mut command = std::process::Command::new(&program);
        command
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        // Orphan-proofing: the kernel kills the child when the parent
        // THREAD dies (the shell's UI thread lives for the session), and
        // the getppid check closes the died-before-prctl race.
        let parent = std::process::id();
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() != i32::try_from(parent).unwrap_or(-1) {
                    libc::_exit(0);
                }
                Ok(())
            });
        }
        let mut child = command
            .spawn()
            .map_err(|why| SpawnFailure::ExecFailed(why.to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| SpawnFailure::ExecFailed("no stdout pipe".into()))?;

        let shared = Arc::new(Mutex::new(Shared::default()));
        let killer: Arc<Mutex<Option<std::process::Child>>> =
            Arc::new(Mutex::new(Some(child)));
        let config_for_worker = config_path.clone();
        let worker_shared = Arc::clone(&shared);
        let worker_killer = Arc::clone(&killer);
        let worker = std::thread::Builder::new()
            .name("oh-shell-spectrum".into())
            .spawn(move || {
                let shared = worker_shared;
                let killer = worker_killer;
                let mut pipe = stdout;
                let mut assembler = FrameAssembler::new();
                let mut buffer = [0u8; 4096];
                let mut generation = 0u64;
                loop {
                    match pipe.read(&mut buffer) {
                        Ok(0) => break, // the child closed its stdout
                        Ok(read) => {
                            if let Some(values) = assembler.feed(&buffer[..read]) {
                                generation += 1;
                                if let Ok(mut guard) = shared.lock() {
                                    guard.snapshot = Some((generation, values));
                                }
                            }
                        }
                        Err(_) => break, // pipe error: treat as a death
                    }
                }
                // Reap whatever killed the pipe: the Drop may already
                // have emptied the kill slot (a stop, not a death).
                let child = killer.lock().ok().and_then(|mut slot| slot.take());
                if let Some(mut child) = child {
                    let _ = child.kill();
                    let why = match child.wait() {
                        Ok(status) if status.success() => "cava closed its output".to_string(),
                        Ok(status) => format!("cava died ({status})"),
                        Err(why) => format!("cava died (unreapable: {why})"),
                    };
                    if let Ok(mut guard) = shared.lock() {
                        guard.snapshot = None;
                        guard.death = Some(why);
                    }
                }
                let _ = std::fs::remove_file(&config_for_worker);
            })
            .map_err(|why| SpawnFailure::ExecFailed(why.to_string()))?;

        Ok(Self { shared, killer, config_path, worker: Some(worker) })
    }

    /// The newest frame with its monotonic generation (the UI repaints
    /// only when the generation moved), `None` while nothing has landed
    /// (startup) or after a death (static bars until respawn).
    pub fn snapshot(&self) -> Option<(u64, SpectrumValues)> {
        self.shared.lock().ok()?.snapshot.clone()
    }

    /// The child's pid while it runs (tests and the orphan audit).
    pub fn pid(&self) -> Option<u32> {
        self.killer.lock().ok()?.as_ref().map(|child| child.id())
    }

    /// The generated config's path (tests and the orphan audit).
    pub fn config_path(&self) -> &PathBuf {
        &self.config_path
    }

    /// Why the child died, when it died on its own (EOF, non-zero exit,
    /// signal) — read once by the wiring for its single death log.
    pub fn death(&self) -> Option<String> {
        self.shared.lock().ok()?.death.clone()
    }
}

impl Drop for Visualizer {
    fn drop(&mut self) {
        // Kill + reap (the reader thread's blocked read unblocks on the
        // closed pipe and finds its slot empty — a stop, not a death),
        // then the config. Joining would wait on the reader; the pipe
        // unblocks within moments, but a drop must never hang the UI on
        // a wedged child — detach instead: the thread's own tail reaps
        // and cleans up either way.
        if let Ok(mut slot) = self.killer.lock() {
            if let Some(mut child) = slot.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        let _ = std::fs::remove_file(&self.config_path);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// The generated config under `XDG_RUNTIME_DIR` (per-user tmpfs; the
/// fallback keeps the shell working where it is unset — never the
/// user's config). Unique per shell process.
fn write_config_file() -> Result<PathBuf, SpawnFailure> {
    let dir = std::env::var("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    let path = dir.join(format!("oh-shell-cava-{}.conf", std::process::id()));
    std::fs::write(&path, config_text())
        .map_err(|why| SpawnFailure::ExecFailed(format!("config write: {why}")))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// One frame of raw LE u16 bytes from `heights` (0..=1 per bar).
    fn frame_bytes(heights: &[f32]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(heights.len() * 2);
        for height in heights {
            let raw = (height.clamp(0.0, 1.0) * RAW_MAX).round() as u16;
            bytes.extend_from_slice(&raw.to_le_bytes());
        }
        bytes
    }

    // --- normalize_frame ---

    #[test]
    fn normalize_maps_little_endian_u16_to_unit_range() {
        // 0, half, full on far-apart slots — LE byte order is
        // load-bearing: 0.5 encodes as FD 7F (32765), never 7F FD; the
        // slots sit far enough apart that the Monstercat spread (±2 bars)
        // never touches another probe.
        let mut heights = [0.0; SPECTRUM_BARS];
        heights[10] = 0.0;
        heights[30] = 0.5;
        heights[55] = 1.0;
        let frame = normalize_frame(&frame_bytes(&heights)).expect("frame");
        assert_eq!(frame.len(), SPECTRUM_BARS);
        assert!(frame[10] < 1e-3, "far from any height the floor is zero-ish, got {}", frame[10]);
        assert!((frame[30] - 0.5).abs() < 1e-3, "half maps to 0.5, got {}", frame[30]);
        assert!((frame[55] - 1.0).abs() < 1e-3, "full maps to 1.0, got {}", frame[55]);
    }

    #[test]
    fn normalize_rejects_short_frames() {
        assert!(normalize_frame(&[0u8; FRAME_BYTES - 1]).is_none());
        assert!(normalize_frame(&[0u8; FRAME_BYTES + 1]).is_none());
        assert!(normalize_frame(&[]).is_none());
    }

    #[test]
    fn normalize_smooths_neighbors_both_ways_monstercat() {
        // A lone full bar between zeros: the peak spreads 1/1.5 to each
        // neighbor, 1/1.5² beyond, symmetric — upstream's exact pass.
        let mut heights = [0.0; SPECTRUM_BARS];
        heights[30] = 1.0;
        let frame = normalize_frame(&frame_bytes(&heights)).expect("frame");
        assert!((frame[30] - 1.0).abs() < 1e-3, "the peak survives");
        assert!((frame[29] - 1.0 / 1.5).abs() < 2e-2, "left neighbor, got {}", frame[29]);
        assert!((frame[31] - 1.0 / 1.5).abs() < 2e-2, "right neighbor, got {}", frame[31]);
        assert!(
            (frame[28] - 1.0 / (1.5 * 1.5)).abs() < 2e-2,
            "second neighbor, got {}",
            frame[28]
        );
        assert!(
            (frame[32] - frame[28]).abs() < 1e-3,
            "the spread is symmetric"
        );
        // Flat frames stay flat (the pass never invents height).
        let flat = normalize_frame(&frame_bytes(&[0.5; SPECTRUM_BARS])).expect("flat");
        assert!(flat.iter().all(|v| (v - 0.5).abs() < 1e-3));
    }

    #[test]
    fn normalize_never_escapes_the_unit_range() {
        let mut heights = [0.0; SPECTRUM_BARS];
        heights[0] = 1.0;
        heights[1] = 1.0;
        heights[2] = 1.0;
        let frame = normalize_frame(&frame_bytes(&heights)).expect("frame");
        assert!(
            frame.iter().all(|v| (0.0..=1.0).contains(v)),
            "a run of peaks must stay bounded: {frame:?}"
        );
    }

    // --- FrameAssembler ---

    #[test]
    fn assembler_joins_frames_across_chunk_boundaries() {
        let mut assembler = FrameAssembler::new();
        let first = frame_bytes(&[0.5; SPECTRUM_BARS]);
        let second = frame_bytes(&[1.0; SPECTRUM_BARS]);
        assert_eq!(assembler.feed(&first[..40]), None, "mid-frame chunk");
        let mut joined_bytes = first[40..].to_vec();
        joined_bytes.extend_from_slice(&second);
        let joined = assembler.feed(&joined_bytes);
        // The last frame's normalized content (the math is normalize's
        // own contract; this pins the assembler's routing to the newest).
        assert_eq!(joined, normalize_frame(&second));
    }

    #[test]
    fn assembler_returns_only_the_last_of_several_frames() {
        let mut assembler = FrameAssembler::new();
        let mut newest = [0.0; SPECTRUM_BARS];
        newest[7] = 2.0 / 3.0; // the third frame's lone distinguishing bar
        let frames = [
            frame_bytes(&[0.0; SPECTRUM_BARS]),
            frame_bytes(&[0.5; SPECTRUM_BARS]),
            frame_bytes(&newest),
        ];
        assert_eq!(assembler.feed(&frames.concat()), normalize_frame(&frame_bytes(&newest)));
    }

    #[test]
    fn assembler_survives_arbitrary_splits_and_empty_feeds() {
        let mut assembler = FrameAssembler::new();
        let frame = frame_bytes(&[1.0; SPECTRUM_BARS]);
        for byte in &frame[..FRAME_BYTES - 1] {
            assert_eq!(assembler.feed(&[*byte]), None);
        }
        assert_eq!(assembler.feed(&[]), None);
        assert_eq!(assembler.feed(&frame[FRAME_BYTES - 1..]), Some([1.0; SPECTRUM_BARS]));
    }

    // --- config_text ---

    #[test]
    fn config_pins_raw_binary_output_at_the_bounded_framerate() {
        let config = config_text();
        for wanted in [
            "bars = 60",
            "framerate = 30",
            "method = raw",
            "raw_target = /dev/stdout",
            "data_format = binary",
            "bit_format = 16bit",
            "autosens = 1",
            "lower_cutoff_freq = 50",
            "higher_cutoff_freq = 10000",
            "noise_reduction = 85",
            "monstercat = 0",
        ] {
            assert!(config.contains(wanted), "config misses `{wanted}`:\n{config}");
        }
    }

    // --- static_values ---

    #[test]
    fn static_profile_is_bounded_and_deterministic() {
        let values = static_values();
        assert_eq!(values.len(), SPECTRUM_BARS);
        assert!(
            values.iter().all(|v| (0.0..=1.0).contains(v)),
            "every height stays in 0..=1: {values:?}"
        );
        // The same 60 numbers on every call (determinism is the
        // "static" in static bars).
        assert_eq!(values.as_ptr(), static_values().as_ptr(), "one shared profile");
        // Some shape: not flat-zero (invisible) and not all-full (a wall).
        let max = values.iter().cloned().fold(0.0, f32::max);
        let min = values.iter().cloned().fold(1.0, f32::min);
        assert!(max > 0.3, "the profile must have visible bars, max {max}");
        assert!(min < max - 0.1, "the profile must vary, min {min} max {max}");
    }

    // --- find_cava_in ---

    #[test]
    fn find_cava_searches_each_dir_in_order() {
        let root = TempDirGuard::new("cava-path");
        let dir_a = root.path().join("a");
        let dir_b = root.path().join("b");
        std::fs::create_dir_all(&dir_a).expect("fixture dir");
        std::fs::create_dir_all(&dir_b).expect("fixture dir");
        let hit = dir_a.join("cava");
        std::fs::write(&hit, b"#!/bin/sh\n").expect("fixture");
        make_executable(&hit);
        // A directory WITHOUT cava between the root and the hit: the
        // search must skip it and keep looking.
        std::fs::write(dir_b.join("other"), b"x").expect("fixture");

        let paths = format!("/nonexistent:{}:{}", dir_b.display(), dir_a.display());
        assert_eq!(find_cava_in(&paths), Some(hit.clone()), "skip the bare dir, find the hit");
        assert_eq!(find_cava_in(""), None, "an empty PATH finds nothing");
        assert_eq!(find_cava_in("/nonexistent"), None);
    }

    /// chmod +x without a subprocess (the fixture's executable bit).
    fn make_executable(path: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(path).expect("fixture").permissions();
        perms.set_mode(perms.mode() | 0o111);
        std::fs::set_permissions(path, perms).expect("fixture");
    }

    /// A scoped temp dir helper (the artwork tests' own shape).
    struct TempDirGuard(std::path::PathBuf);

    impl TempDirGuard {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!("oh-shell-spec-{tag}-{}", std::process::id()));
            std::fs::create_dir_all(&path).expect("fixture dir");
            Self(path)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    // --- Visualizer lifecycle (real children, no real cava) ---

    /// Polls until `done` or the 2s budget lapses (a killed child takes
    /// a moment to be reaped).
    fn wait_until(mut done: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if done() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        done()
    }

    /// A process that emits well-formed 0.5 frames forever (the cava
    /// shape, without cava): 60 × LE 0x7FFD per frame, one frame per
    /// 30ms tick (POSIX octal printf escapes; coreutils sleep takes
    /// fractional seconds on Arch/CachyOS).
    const FEEDER: &str = "sh";
    const FEEDER_ARGS: &[&str] = &[
        "-c",
        "while :; do i=0; while [ $i -lt 60 ]; do printf '\\375\\177'; i=$((i+1)); done; sleep 0.03; done",
    ];

    fn process_alive(pid: u32) -> bool {
        std::path::Path::new("/proc").join(pid.to_string()).exists()
    }

    #[test]
    fn visualizer_frames_arrive_off_thread_and_stop_on_drop() {
        let visualizer = Visualizer::start_with(FEEDER, FEEDER_ARGS).expect("spawn");
        let arrived = wait_until(|| visualizer.snapshot().is_some());
        assert!(arrived, "a frame must arrive within the budget");
        let (generation, values) = visualizer.snapshot().expect("snapshot");
        assert!(generation >= 1);
        assert!(
            values.iter().all(|v| (v - 0.5).abs() < 1e-2),
            "0x7FFD normalizes to 0.5, got {:?}",
            values.first()
        );

        let pid = visualizer.pid().expect("the child is tracked");
        let config = visualizer.config_path().clone();
        assert!(config.exists(), "the generated config exists while running");
        drop(visualizer);
        let gone = wait_until(|| !process_alive(pid));
        assert!(gone, "the child must be killed and reaped on drop");
        assert!(!config.exists(), "the generated config is deleted on drop");
    }

    #[test]
    fn child_death_is_reported_for_the_one_log() {
        let visualizer = Visualizer::start_with("true", &[]).expect("spawn");
        let reported = wait_until(|| visualizer.death().is_some());
        assert!(reported, "an exited child must surface its death");
        assert!(visualizer.snapshot().is_none(), "a dead feeder leaves no frame");
    }

    /// Parse-cost measurement (offscreen, `#[ignore]`d): normalize_frame
    /// per frame at cava's 30 fps — the shell-side share of the
    /// spectrum's CPU. Run with:
    /// `cargo test --release -- --ignored measure_parse --nocapture`.
    #[test]
    #[ignore]
    fn measure_parse() {
        let mut raw = frame_bytes(static_values());
        // A varied stream: alternate two frames so no branch settles.
        let mut alternates = Vec::with_capacity(30_000 * FRAME_BYTES);
        for n in 0..30_000 {
            let flip = n % 2 == 0;
            for pair in raw.chunks_exact_mut(2) {
                if flip {
                    pair[0] = pair[1];
                }
            }
            alternates.extend_from_slice(&raw);
        }
        let started = std::time::Instant::now();
        let mut assembler = FrameAssembler::new();
        let mut last = None;
        for chunk in alternates.chunks(4096) {
            if let Some(values) = assembler.feed(chunk) {
                last = Some(values);
            }
        }
        let elapsed = started.elapsed();
        let frames = 30_000.0;
        println!(
            "parse: {frames:.0} frames in {elapsed:?} → {:.3} µs/frame → {:.2}% of one core at 30 fps (last frame alive: {})",
            elapsed.as_secs_f64() * 1e6 / frames,
            elapsed.as_secs_f64() / 30_000.0 * 30.0 * 100.0,
            last.is_some()
        );
    }

    #[test]
    fn missing_program_reports_spawn_failure_not_panic() {
        let refused = Visualizer::start_with("/oh-shell/no-such-binary-xyz", &[]).is_err();
        assert!(refused, "a missing executable must refuse, not panic");
    }
}
