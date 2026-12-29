//! F10 audio backend (S2, S3): default output and microphone state.
//!
//! WirePlumber/PipeWire state surfaces through two external tools that are
//! already installed on the target systems: `wpctl` carries every state read
//! and every user action, and `pactl subscribe` is the single long-lived
//! event stream that makes the backend reactive. Design contract:
//!
//! - **Independent devices.** Output and mic state (volume, mute, default
//!   name, availability) are tracked separately and never fall back to each
//!   other.
//! - **Event-driven, on demand.** The `pactl subscribe` child is attached
//!   before the first read, so startup-time changes arrive as pulses. After
//!   the initial refresh, refreshes happen only on pulses — filtered to
//!   C-locale sink/source/server lines, so client/card churn (including the
//!   clients our own queries create) never recursively triggers refreshes —
//!   coalesced under an absolute [`COALESCE_WINDOW`] deadline (one refresh
//!   per window even under continuous events), or on explicit
//!   [`AudioCommand`]s. No idle timers, no polling.
//! - **Unavailable, not fabricated.** Missing tools, PipeWire down or
//!   unreadable output mark the device unavailable with a bounded reason
//!   instead of inventing state; failed writes surface
//!   [`AudioEvent::WriteFailed`] and force a resync snapshot.
//! - **Bounded.** One backend thread, one pump thread, one forwarding
//!   thread, one subscriber process; query output is capped at
//!   [`OUTPUT_LIMIT`]; snapshots are only emitted when they actually change.
//! - **Safe cleanup.** The backend stops on [`AudioCommand::Shutdown`], on
//!   handle drop, or when the event receiver is dropped (noticed at the next
//!   emission — liveness is event-driven, never polled). All stop paths kill
//!   the subscriber; the forwarding thread owns the command receiver and
//!   exits exactly when the owning [`AudioHandle`] is dropped; pump threads
//!   own their stream and die with it; `PR_SET_PDEATHSIG` covers process
//!   and backend-thread death.
//! - **Never touches real audio in tests.** Every binary interaction goes
//!   through the [`Executor`] boundary, so tests inject fakes; the production
//!   executor is only constructed inside [`spawn`].
//!
//! Nonblocking integration (T2): keep the [`spawn`] command sender in the
//! shell state and push slider/toggle actions as commands — `send` never
//! blocks on audio work. Register the event channel as a calloop source and
//! route [`AudioEvent`]s into panel state (a `FeedMsg::AudioEvent` variant,
//! mirroring tray). Render unavailable devices as disabled controls instead
//! of retrying. Debounce rapid slider input at the panel edge: every command
//! maps to one bounded `wpctl` invocation.

use std::io::{self, BufRead, BufReader, Read};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender as CommandSender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use calloop::channel::Sender;

type WakeSender = std::sync::mpsc::Sender<Wake>;
type WakeReceiver = std::sync::mpsc::Receiver<Wake>;
/// Remote kill switch for a live event stream; safe to call from any thread.
type Kill = Arc<dyn Fn() + Send + Sync>;

/// Which device a command targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Device {
    /// The default sink (`@DEFAULT_AUDIO_SINK@`).
    Output,
    /// The default source (`@DEFAULT_AUDIO_SOURCE@`).
    Mic,
}

impl Device {
    /// The WirePlumber alias for this device.
    fn alias(self) -> &'static str {
        match self {
            Device::Output => "@DEFAULT_AUDIO_SINK@",
            Device::Mic => "@DEFAULT_AUDIO_SOURCE@",
        }
    }
}

/// Snapshot of one device; [`DeviceState::available`] is the source of truth
/// for whether the other fields mean anything.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct DeviceState {
    /// Default device name as PulseAudio reports it, when known.
    pub name: Option<String>,
    /// Linear volume (1.0 == 100%), when available.
    pub volume: Option<f64>,
    /// Whether the device is muted. Only meaningful when available.
    pub muted: bool,
    /// Whether volume/mute state could actually be read.
    pub available: bool,
    /// Why the device is unavailable, bounded to a short, log-friendly text.
    pub reason: Option<String>,
}

impl DeviceState {
    /// Replaces the state with an unavailable marker carrying `reason`.
    fn unavailable(&mut self, reason: String) {
        self.name = None;
        self.volume = None;
        self.muted = false;
        self.available = false;
        self.reason = Some(reason);
    }
}

/// One device of the popout's radio lists (F16 T3): its PulseAudio name
/// (what [`AudioCommand::SetDefaultSink`] writes) and its human
/// description (what the row shows).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct DeviceEntry {
    pub name: String,
    pub description: String,
}

/// Full audio snapshot pushed to the UI.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct AudioState {
    /// Default output (sink) state.
    pub output: DeviceState,
    /// Default microphone (source) state.
    pub mic: DeviceState,
    /// Every sink, in PulseAudio's order — the audio popout's output
    /// rows (F16 T3). Empty when listing failed: the rows vanish, the
    /// rest of the popout still works.
    pub sinks: Vec<DeviceEntry>,
    /// Every source, in PulseAudio's order — the popout's input rows.
    pub sources: Vec<DeviceEntry>,
}

/// Events pushed from the backend thread to the UI.
#[derive(Clone, Debug, PartialEq)]
pub enum AudioEvent {
    /// A fresh snapshot; sent only when the state actually changed (or the
    /// receiver asked for a forced refresh).
    State(AudioState),
    /// The live event stream ended and needs an explicit refresh to revive.
    StreamLost(String),
    /// A volume/mute write could not be applied; the State snapshot that
    /// follows is forced (even if unchanged) so the UI resyncs with reality.
    WriteFailed { device: Device, reason: String },
    /// T2 S3: a tagged drag write settled — `failed` says whether the write
    /// was applied. Sent AFTER the write's resync snapshot (forced on
    /// failure), so the Shell releases its held value with the resync
    /// already applied — never against an older snapshot. Ordinary
    /// SetVolume commands carry no tag and never settle.
    VolumeSettled { tag: u64, device: Device, failed: bool },
}

/// Commands from the UI to the backend; all of them are nonblocking sends.
#[derive(Clone, Debug, PartialEq)]
pub enum AudioCommand {
    /// Set the absolute volume of one device (clamped to `0.0..=MAX_VOLUME`).
    SetVolume(Device, f64),
    /// T2 S3: one drag-sourced volume write carrying the Shell's unique
    /// tag. The Shell keeps exactly one of these in flight (plus one
    /// pending value at the source), and its settlement — success or
    /// failure, always AFTER the resync snapshot — arrives as
    /// [`AudioEvent::VolumeSettled`] with the same tag.
    DragVolume { device: Device, value: f64, tag: u64 },
    /// Toggle mute on one device.
    ToggleMute(Device),
    /// Re-read state now and emit the snapshot even if unchanged; also
    /// revives a lost event stream. Use when the panel opens.
    Refresh,
    /// F16 T3: make this sink the default (the audio popout's output
    /// row). `pactl set-default-sink`, then the ordinary resync.
    SetDefaultSink(String),
    /// F16 T3: make this source the default (the popout's input row).
    SetDefaultSource(String),
    /// Stop the backend and kill the event stream child.
    Shutdown,
}

/// One finished external command; mirrors `std::process::Output` without the
/// byte buffers.
#[derive(Clone, Debug)]
struct QueryOutput {
    success: bool,
    stdout: String,
    stderr: String,
}

/// The seam that keeps tests off the real audio stack: state reads and user
/// actions go through `run`, the live event stream through `subscribe`.
trait Executor: Send + 'static {
    /// Runs one bounded query or action and captures its output.
    fn run(&mut self, program: &str, args: &[&str]) -> io::Result<QueryOutput>;
    /// Starts the long-lived event stream.
    fn subscribe(&mut self, program: &str, args: &[&str]) -> io::Result<Box<dyn EventStream>>;
}

/// A live external event stream. Owned by the pump thread; [`Kill`] clones
/// let the backend terminate it from the outside.
trait EventStream: Send + 'static {
    /// Next raw line, or `None` once the stream ended.
    fn next_line(&mut self) -> Option<String>;
    /// Terminate the stream and interrupt a blocked `next_line`.
    fn kill_switch(&self) -> Kill;
}

/// `wpctl` aliases for the two devices we track.
const WPCTL: &str = "wpctl";
/// PulseAudio CLI; `pactl subscribe` is the only long-lived child.
const PACTL: &str = "pactl";
/// Burst-settling window: pulses arriving inside it cost a single refresh.
#[cfg(not(test))]
const COALESCE_WINDOW: Duration = Duration::from_millis(150);
#[cfg(test)]
const COALESCE_WINDOW: Duration = Duration::from_millis(20);
/// Sanity ceiling for set volume; matches WirePlumber's usual soft limit.
/// Hardware safety stays wpctl's job.
const MAX_VOLUME: f64 = 1.5;
/// Upper bound when parsing `Volume:` lines; anything above is garbage.
const PARSE_VOLUME_MAX: f64 = 10.0;
/// Cap on captured stdout/stderr per query, so a chatty or wedged tool can
/// never buffer the backend unboundedly.
const OUTPUT_LIMIT: usize = 64 * 1024;
/// Wall-clock ceiling for one external query or action, covering the whole
/// child lifetime — reads AND reap. A silent or pipe-closed process cannot
/// hang the backend: `timeout` TERMs the child at the deadline and KILLs it
/// after the grace, so pipe reads hit EOF and wait() returns. Only
/// query/action children are wrapped; the long-lived subscriber is not.
#[cfg(not(test))]
const RUN_DEADLINE: Duration = Duration::from_secs(5);
#[cfg(test)]
const RUN_DEADLINE: Duration = Duration::from_millis(300);
/// Grace after [`RUN_DEADLINE`] before the harder SIGKILL.
#[cfg(not(test))]
const RUN_KILL_GRACE: Duration = Duration::from_secs(1);
#[cfg(test)]
const RUN_KILL_GRACE: Duration = Duration::from_millis(100);
/// GNU coreutils `timeout` enforces the deadline OS-side, so our code stays
/// polling-free.
const TIMEOUT_BIN: &str = "timeout";
/// `timeout`'s exit codes for TERM and KILL expiry.
const TIMED_OUT_EXIT_CODES: [i32; 2] = [124, 137];
/// Machine-parsed output (`Event … on sink`, `Volume: 0.54`) is matched in
/// the C locale; the child's env override keeps localized output from
/// breaking the parsers without touching the user's environment.
const MACHINE_LOCALE: (&str, &str) = ("LC_ALL", "C");
/// Readiness probe budget (must exceed the probe run deadline).
#[cfg(not(test))]
const READY_BUDGET: Duration = Duration::from_millis(5500);
#[cfg(test)]
const READY_BUDGET: Duration = Duration::from_millis(450);
/// Space between probes; a confirmed line ends every wait early.
#[cfg(not(test))]
const READY_PROBE_INTERVAL: Duration = Duration::from_millis(50);
#[cfg(test)]
const READY_PROBE_INTERVAL: Duration = Duration::from_millis(10);

/// Parses `wpctl get-volume` output: `Volume: 0.54` or `Volume: 1.00 [MUTED]`.
fn parse_volume(output: &str) -> Option<(f64, bool)> {
    let rest = output.trim().strip_prefix("Volume:")?.trim();
    let mut parts = rest.split_whitespace();
    let volume: f64 = parts.next()?.parse().ok()?;
    if !(0.0..=PARSE_VOLUME_MAX).contains(&volume) {
        return None;
    }
    let muted = parts.any(|token| token.eq_ignore_ascii_case("[MUTED]"));
    Some((volume, muted))
}

/// Rejects infinite/NaN volumes and clamps into the sane range.
fn clamp_volume(volume: f64) -> f64 {
    if !volume.is_finite() {
        0.0
    } else {
        volume.clamp(0.0, MAX_VOLUME)
    }
}

/// Keeps failure reasons short enough to log and render.
fn bounded_reason(reason: String) -> String {
    const MAX_REASON_CHARS: usize = 200;
    if reason.chars().count() <= MAX_REASON_CHARS {
        return reason;
    }
    let mut text: String = reason.chars().take(MAX_REASON_CHARS).collect();
    text.push('…');
    text
}

/// Reads one device: volume + mute via `wpctl`, default name via `pactl`
/// (best effort — a missing `pactl` must not unmark an available device).
fn device_state(exec: &mut dyn Executor, device: Device) -> DeviceState {
    let mut state = DeviceState::default();
    match exec.run(WPCTL, &["get-volume", device.alias()]) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            state.unavailable(format!("{WPCTL} not found"));
        }
        Err(err) => state.unavailable(format!("{WPCTL} get-volume: {err}")),
        Ok(output) if !output.success => {
            let detail = output.stderr.trim();
            if detail.is_empty() {
                state.unavailable(format!("{WPCTL} get-volume failed"));
            } else {
                state.unavailable(bounded_reason(detail.to_string()));
            }
        }
        Ok(output) => match parse_volume(&output.stdout) {
            Some((volume, muted)) => {
                state.volume = Some(volume);
                state.muted = muted;
                state.available = true;
            }
            None => state.unavailable(format!("unreadable {WPCTL} output")),
        },
    }
    let name_query = match device {
        Device::Output => "get-default-sink",
        Device::Mic => "get-default-source",
    };
    if let Ok(output) = exec.run(PACTL, &[name_query]) {
        if output.success {
            let name = output.stdout.trim();
            if !name.is_empty() {
                state.name = Some(name.to_string());
            }
        }
    }
    state
}

/// Reads both devices; sink and source are queried independently. The
/// device lists ride along (F16 T3) — each is one extra `pactl list`
/// query inside the same coalescing window, so a refresh costs one
/// bounded burst, never a loop.
fn refresh(exec: &mut dyn Executor) -> AudioState {
    AudioState {
        output: device_state(exec, Device::Output),
        mic: device_state(exec, Device::Mic),
        sinks: device_list(exec, "sinks"),
        sources: device_list(exec, "sources"),
    }
}

/// One device kind's list: `pactl list sinks` / `pactl list sources`,
/// parsed best-effort. A failed or unreadable listing degrades to an
/// empty list — the popout's rows vanish, nothing else breaks.
fn device_list(exec: &mut dyn Executor, kind: &str) -> Vec<DeviceEntry> {
    match exec.run(PACTL, &["list", kind]) {
        Ok(output) if output.success => parse_pactl_blocks(&output.stdout),
        _ => Vec::new(),
    }
}

/// Parses `pactl list sinks|sources` output: blocks opened by a
/// `Sink #N` / `Source #N` header line, each contributing its FIRST
/// top-level `Name:` and `Description:` (first-match wins, so the
/// deeper-indented `Properties:` noise below can never override them).
/// A block without a description falls back to its name — a row is
/// never blank. Unreadable input yields an empty list.
fn parse_pactl_blocks(output: &str) -> Vec<DeviceEntry> {
    let mut entries = Vec::new();
    let mut name: Option<String> = None;
    let mut description: Option<String> = None;
    for line in output.lines() {
        let header = line.starts_with("Sink #") || line.starts_with("Source #");
        if header {
            if let Some(name) = name.take() {
                entries.push(DeviceEntry {
                    description: description.take().unwrap_or_else(|| name.clone()),
                    name,
                });
            }
            name = None;
            description = None;
            continue;
        }
        let indent = line.len() - line.trim_start_matches(['\t', ' ']).len();
        if indent != 1 {
            continue; // Properties: noise lives two tabs deep
        }
        let mut fields = line.trim_start().splitn(2, ": ");
        match (fields.next(), fields.next()) {
            (Some("Name"), Some(value)) if name.is_none() => name = Some(value.trim().to_string()),
            (Some("Description"), Some(value)) if description.is_none() => {
                description = Some(value.trim().to_string())
            }
            _ => {}
        }
    }
    if let Some(name) = name {
        entries.push(DeviceEntry {
            description: description.take().unwrap_or(name.clone()),
            name,
        });
    }
    entries
}

/// Emits a snapshot unless an identical one was already sent. Returns `false`
/// when the receiver is gone and the backend should stop.
fn emit(
    events: &Sender<AudioEvent>,
    state: &AudioState,
    last_emitted: &mut Option<AudioState>,
    force: bool,
) -> bool {
    if !force && last_emitted.as_ref() == Some(state) {
        return true;
    }
    if events.send(AudioEvent::State(state.clone())).is_err() {
        return false;
    }
    *last_emitted = Some(state.clone());
    true
}

/// Makes sure the `pactl subscribe` child is alive, spawning it (and its pump
/// thread) if needed. Returns the bounded failure reason on error.
fn ensure_subscriber(
    exec: &mut dyn Executor,
    slot: &mut Option<Subscriber>,
    wake: &WakeSender,
) -> Option<String> {
    if slot.is_some() {
        return None;
    }
    let stream = match exec.subscribe(PACTL, &["subscribe"]) {
        Ok(stream) => stream,
        Err(err) => return Some(bounded_reason(format!("{PACTL} subscribe: {err}"))),
    };
    let kill = stream.kill_switch();
    let ready = Readiness::default();
    let epoch = NEXT_SUBSCRIBER.fetch_add(1, Ordering::Relaxed);
    let pump_wake = wake.clone();
    let pump_ready = ready.clone();
    let spawned = std::thread::Builder::new()
        .name("oh-shell-audio-pump".into())
        .spawn(move || pump(stream, pump_wake, pump_ready, epoch))
        .is_ok();
    if !spawned {
        // No pump means no pulses: kill the child instead of leaking it.
        (kill)();
        return Some(bounded_reason("cannot spawn event pump thread".to_string()));
    }
    *slot = Some(Subscriber { kill, ready, epoch });
    None
}

/// Per-subscriber readiness: pump-set on the first actual stream line.
#[derive(Clone, Default)]
struct Readiness(Arc<(Mutex<bool>, Condvar)>);

impl Readiness {
    fn confirm(&self) {
        let (registered, signal) = &*self.0;
        *registered.lock().unwrap() = true;
        signal.notify_all();
    }

    /// Waits up to `slice`; `true` = registered.
    fn wait(&self, slice: Duration) -> bool {
        let (registered, signal) = &*self.0;
        let (set, _) = signal
            .wait_timeout_while(registered.lock().unwrap(), slice, |set: &mut bool| !*set)
            .unwrap();
        *set
    }
}

/// Startup-only gate: `pactl info` probes until the subscriber's first
/// actual line. `false` = expired: caller retires + surfaces the loss.
fn await_subscription(exec: &mut dyn Executor, ready: &Readiness) -> bool {
    let deadline = Instant::now() + READY_BUDGET;
    loop {
        if ready.wait(READY_PROBE_INTERVAL) {
            return true;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining < RUN_DEADLINE {
            return ready.wait(remaining); // probe would blow the budget
        }
        let _ = exec.run(PACTL, &["info"]);
    }
}

/// Forwards event-stream lines into the backend loop as pulses, filtered to
/// the device kinds that can actually change our state.
fn pump(mut stream: Box<dyn EventStream>, wake: WakeSender, ready: Readiness, epoch: u64) {
    while let Some(line) = stream.next_line() {
        if line.trim_start().starts_with("Event ") {
            ready.confirm();
        }
        // Client and card churn — including the clients our own refresh
        // queries create — must never pulse, or every refresh would
        // recursively schedule another one (an idle polling loop).
        if !relevant_event(&line) {
            continue;
        }
        if wake.send(Wake::Pulse).is_err() {
            return;
        }
    }
    let _ = wake.send(Wake::StreamLost(epoch, format!("{PACTL} subscribe ended")));
}

/// Bridges the public command channel into the internal wake channel so the
/// backend can block on a single receiver without polling either side.
fn forward(commands: Receiver<AudioCommand>, wake: WakeSender) {
    for command in commands {
        if wake.send(Wake::Command(command)).is_err() {
            return;
        }
    }
    let _ = wake.send(Wake::Closed);
}

/// Applies one UI command. Returns `true` when the backend must stop.
fn apply_command(
    exec: &mut dyn Executor,
    slot: &mut Option<Subscriber>,
    wake: &WakeSender,
    events: &Sender<AudioEvent>,
    last_emitted: &mut Option<AudioState>,
    command: AudioCommand,
) -> bool {
    match command {
        AudioCommand::Shutdown => true,
        AudioCommand::Refresh => {
            if let Some(reason) = ensure_subscriber(exec, slot, wake) {
                let _ = events.send(AudioEvent::StreamLost(reason));
            }
            let state = refresh(exec);
            !emit(events, &state, last_emitted, true)
        }
        AudioCommand::SetVolume(device, volume) => {
            let clamped = clamp_volume(volume);
            let result = exec.run(
                WPCTL,
                &["set-volume", device.alias(), &format!("{clamped:.3}")],
            );
            finish_write(&result, device, events, exec, last_emitted)
        }
        AudioCommand::DragVolume { device, value, tag } => {
            let clamped = clamp_volume(value);
            let result = exec.run(
                WPCTL,
                &["set-volume", device.alias(), &format!("{clamped:.3}")],
            );
            finish_drag_write(&result, device, tag, events, exec, last_emitted)
        }
        AudioCommand::ToggleMute(device) => {
            let result = exec.run(WPCTL, &["set-mute", device.alias(), "toggle"]);
            finish_write(&result, device, events, exec, last_emitted)
        }
        AudioCommand::SetDefaultSink(name) => {
            let result = exec.run(PACTL, &["set-default-sink", &name]);
            finish_write(&result, Device::Output, events, exec, last_emitted)
        }
        AudioCommand::SetDefaultSource(name) => {
            let result = exec.run(PACTL, &["set-default-source", &name]);
            finish_write(&result, Device::Mic, events, exec, last_emitted)
        }
    }
}

/// Surfaces a failed write and resyncs the UI: failures become a
/// `WriteFailed` event and force the following snapshot even when unchanged,
/// so the panel never shows stale success. Returns `false` when the receiver
/// is gone and the backend should stop.
fn finish_write(
    result: &io::Result<QueryOutput>,
    device: Device,
    events: &Sender<AudioEvent>,
    exec: &mut dyn Executor,
    last_emitted: &mut Option<AudioState>,
) -> bool {
    let failed = match result {
        Err(err) => Some(bounded_reason(err.to_string())),
        Ok(output) if !output.success => {
            let detail = output.stderr.trim();
            Some(bounded_reason(if detail.is_empty() {
                format!("{WPCTL} write failed")
            } else {
                detail.to_string()
            }))
        }
        Ok(_) => None,
    };
    if let Some(reason) = &failed {
        let _ = events.send(AudioEvent::WriteFailed {
            device,
            reason: reason.clone(),
        });
    }
    let state = refresh(exec);
    !emit(events, &state, last_emitted, failed.is_some())
}

/// T2 S3: [`finish_write`] for a tagged drag write. Identical outcome
/// surface (WriteFailed + forced resync on failure, deduped snapshot on
/// success), plus exactly one [`AudioEvent::VolumeSettled`] with the tag —
/// emitted AFTER the snapshot either way, so the Shell releases its held
/// value with the resync already applied. Returns `false` when the receiver
/// is gone and the backend should stop.
fn finish_drag_write(
    result: &io::Result<QueryOutput>,
    device: Device,
    tag: u64,
    events: &Sender<AudioEvent>,
    exec: &mut dyn Executor,
    last_emitted: &mut Option<AudioState>,
) -> bool {
    let failed = match result {
        Err(err) => Some(bounded_reason(err.to_string())),
        Ok(output) if !output.success => {
            let detail = output.stderr.trim();
            Some(bounded_reason(if detail.is_empty() {
                format!("{WPCTL} write failed")
            } else {
                detail.to_string()
            }))
        }
        Ok(_) => None,
    };
    if let Some(reason) = &failed {
        let _ = events.send(AudioEvent::WriteFailed {
            device,
            reason: reason.clone(),
        });
    }
    let state = refresh(exec);
    let alive = emit(events, &state, last_emitted, failed.is_some());
    // Completion, correlated by tag, strictly after the snapshot.
    let _ = events.send(AudioEvent::VolumeSettled {
        tag,
        device,
        failed: failed.is_some(),
    });
    !alive
}

/// Absorbs a pulse burst, serving commands meanwhile, then refreshes once.
/// The deadline is absolute: under a continuous event stream every pulse
/// arrives before the timeout would fire, so the deadline is re-checked up
/// front and exactly one refresh happens per window. Returns `true` when the
/// backend must stop.
fn coalesce(
    wake_rx: &WakeReceiver,
    exec: &mut dyn Executor,
    slot: &mut Option<Subscriber>,
    wake: &WakeSender,
    events: &Sender<AudioEvent>,
    last_emitted: &mut Option<AudioState>,
) -> bool {
    let deadline = Instant::now() + COALESCE_WINDOW;
    loop {
        if Instant::now() >= deadline {
            let state = refresh(exec);
            return !emit(events, &state, last_emitted, false);
        }
        match wake_rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Wake::Pulse) => {}
            Ok(Wake::Command(command)) => {
                if apply_command(exec, slot, wake, events, last_emitted, command) {
                    return true;
                }
            }
            Ok(Wake::StreamLost(epoch, reason))
                if slot.as_ref().is_some_and(|s| s.epoch == epoch) =>
            {
                *slot = None;
                let _ = events.send(AudioEvent::StreamLost(reason));
            }
            Ok(Wake::StreamLost(..)) => {} // stale: retired or replaced
            // Timeout: the deadline passed; the top of the loop refreshes.
            Err(RecvTimeoutError::Timeout) => {}
            Ok(Wake::Closed) | Err(RecvTimeoutError::Disconnected) => return true,
        }
    }
}

fn cleanup(slot: &mut Option<Subscriber>) {
    if let Some(subscriber) = slot.take() {
        (subscriber.kill)();
    }
}

/// C-locale `pactl subscribe` line filter: only sink, source and server
/// events can move default-device state. Everything else — above all the
/// client new/remove churn our own `pactl` queries create — must not pulse,
/// or every refresh would recursively schedule another one.
fn relevant_event(line: &str) -> bool {
    let line = line.trim();
    let Some(rest) = line.strip_prefix("Event ") else {
        return false;
    };
    let Some(rest) = rest.split_once(" on ").map(|(_, rest)| rest) else {
        return false;
    };
    let (kind, has_id) = match rest.split_once('#') {
        Some((kind, _)) => (kind.trim(), true),
        None => (rest.trim(), false),
    };
    match (kind, has_id) {
        ("sink", true) | ("source", true) | ("server", _) => true,
        _ => false,
    }
}

/// Backend main loop: one blocking `recv` as the only idle state — zero
/// wakeups until a pulse, a command or a disconnect arrives.
fn serve(
    mut exec: Box<dyn Executor>,
    events: Sender<AudioEvent>,
    commands: Receiver<AudioCommand>,
) {
    let (wake_tx, wake_rx) = std::sync::mpsc::channel::<Wake>();
    std::thread::Builder::new()
        .name("oh-shell-audio-cmds".into())
        .spawn({
            let wake_tx = wake_tx.clone();
            move || forward(commands, wake_tx)
        })
        .expect("spawn audio command forwarder");

    let mut subscriber: Option<Subscriber> = None;
    let mut last_emitted: Option<AudioState> = None;

    // Subscribe BEFORE the initial read: any external change that happens
    // while the first refresh runs is already queued as a pulse instead of
    // being missed by a late subscription (readiness race). Our own startup
    // queries generate client churn, which the pump filters out.
    let mut start_reason = ensure_subscriber(exec.as_mut(), &mut subscriber, &wake_tx);
    // Confirm registration BEFORE the read; expiry retires + surfaces.
    let expired = match subscriber.as_ref() {
        Some(sub) => !await_subscription(exec.as_mut(), &sub.ready),
        None => false, // no subscriber: nothing to confirm
    };
    if start_reason.is_none() && expired {
        cleanup(&mut subscriber);
        start_reason = Some(bounded_reason("pactl subscribe unconfirmed".into()));
    }
    // real state. Everything below is event-driven from here on.
    let state = refresh(exec.as_mut());
    if !emit(&events, &state, &mut last_emitted, true) {
        cleanup(&mut subscriber);
        return;
    }
    if let Some(reason) = start_reason {
        let _ = events.send(AudioEvent::StreamLost(reason));
    }

    loop {
        match wake_rx.recv() {
            Ok(Wake::Command(command)) => {
                if apply_command(
                    exec.as_mut(),
                    &mut subscriber,
                    &wake_tx,
                    &events,
                    &mut last_emitted,
                    command,
                ) {
                    break;
                }
            }
            Ok(Wake::Pulse) => {
                if coalesce(
                    &wake_rx,
                    exec.as_mut(),
                    &mut subscriber,
                    &wake_tx,
                    &events,
                    &mut last_emitted,
                ) {
                    break;
                }
            }
            Ok(Wake::StreamLost(epoch, reason))
                if subscriber.as_ref().is_some_and(|s| s.epoch == epoch) =>
            {
                // The pump already exited and drops the stream (killing the
                // child); only our kill-switch clone remains to clean up.
                subscriber = None;
                let _ = events.send(AudioEvent::StreamLost(reason));
                // Reflect reality right away; may turn devices unavailable.
                let state = refresh(exec.as_mut());
                if !emit(&events, &state, &mut last_emitted, false) {
                    break;
                }
            }
            Ok(Wake::StreamLost(..)) => {}
            Ok(Wake::Closed) | Err(_) => break,
        }
    }
    cleanup(&mut subscriber);
}

/// Owning, non-Clone handle to a running audio backend.
///
/// This is the only way UI code talks to the backend, and ownership is the
/// cleanup contract: the handle holds the only command sender, so
/// [`AudioHandle::shutdown`] or plain `drop` closes the command channel, the
/// forwarding thread wakes up disconnected and exits (it owns the receiver),
/// and the backend kills the subscriber. Nothing outlives the handle.
pub struct AudioHandle {
    sender: CommandSender<AudioCommand>,
}

impl AudioHandle {
    /// Enqueues a command without blocking on audio work. `false` means the
    /// command channel is closed (backend stopped); an accepted command may
    /// still be discarded if the backend stops before running it.
    pub fn send(&self, command: AudioCommand) -> bool {
        self.sender.send(command).is_ok()
    }

    /// Requests a clean stop and consumes the handle: after the backend
    /// processed the `Shutdown`, the dropped sender also releases the
    /// forwarding thread.
    pub fn shutdown(self) {
        let _ = self.sender.send(AudioCommand::Shutdown);
    }
}

/// Spawns the audio backend and returns the owning command handle for the
/// UI. Events arrive on the calloop channel; the backend (and its
/// subscriber child, pump and forwarding threads) stops on `shutdown()`, on
/// handle drop, or when the event receiver is dropped at its next emission.
pub fn spawn(events: Sender<AudioEvent>) -> AudioHandle {
    let (commands, receiver) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("oh-shell-audio".into())
        .spawn(move || serve(Box::new(ProcessExecutor), events, receiver))
        .expect("spawn audio backend thread");
    AudioHandle { sender: commands }
}

struct Subscriber {
    kill: Kill,
    ready: Readiness, // pump-set on the subscriber's first actual line
    epoch: u64,       // monotonic identity: stale disconnects carry an older one
}

static NEXT_SUBSCRIBER: AtomicU64 = AtomicU64::new(1);

enum Wake {
    Command(AudioCommand),
    Pulse,
    StreamLost(u64, String), // (subscriber epoch, reason): stale ones dropped
    Closed,
}

/// Production executor: shells out to the installed `wpctl`/`pactl` binaries.
struct ProcessExecutor;

impl Executor for ProcessExecutor {
    fn run(&mut self, program: &str, args: &[&str]) -> io::Result<QueryOutput> {
        // Wall-clock deadline (GNU timeout TERMs at the deadline, KILLs after
        // the grace) + bounded capture: spawn, read each pipe up to
        // OUTPUT_LIMIT, then reap. Dropping a pipe end while a chatty child
        // still writes makes it die via SIGPIPE so wait() cannot hang on it.
        let mut command = Command::new(TIMEOUT_BIN);
        command
            .env(MACHINE_LOCALE.0, MACHINE_LOCALE.1)
            .arg(format!("--kill-after={}", RUN_KILL_GRACE.as_secs_f64()))
            .arg(RUN_DEADLINE.as_secs_f64().to_string())
            .arg(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn()?;
        let stdout = read_bounded(child.stdout.take(), OUTPUT_LIMIT);
        let mut stderr = read_bounded(child.stderr.take(), OUTPUT_LIMIT);
        let status = child.wait()?;
        if status.code() == Some(127) {
            // GNU timeout exits 127 when the wrapped command cannot be run;
            // restore the spawn-failure contract (device_state maps NotFound
            // to its "tool not found" reason).
            return Err(io::Error::new(io::ErrorKind::NotFound, "command not found"));
        }
        if TIMED_OUT_EXIT_CODES.contains(&status.code().unwrap_or_default()) && stderr.is_empty() {
            // Surface the deadline expiry: no tool stderr to report instead.
            stderr = format!("timed out after {}s", RUN_DEADLINE.as_secs_f64());
        }
        Ok(QueryOutput {
            success: status.success(),
            stdout,
            stderr,
        })
    }

    fn subscribe(&mut self, program: &str, args: &[&str]) -> io::Result<Box<dyn EventStream>> {
        let mut command = Command::new(program);
        command
            .env(MACHINE_LOCALE.0, MACHINE_LOCALE.1)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // Belt and braces: if the backend thread (or the whole shell) dies
        // without reaching the cleanup path, the kernel kills the child.
        // PR_SET_PDEATHSIG fires when the spawning thread exits, which is
        // exactly this backend.
        unsafe {
            command.pre_exec(|| {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn()?;
        let reader = BufReader::new(child.stdout.take().expect("pactl stdout is piped"));
        Ok(Box::new(ProcessStream {
            child: Arc::new(Mutex::new(child)),
            reader,
        }))
    }
}

/// `pactl subscribe` child plus its line reader.
struct ProcessStream {
    child: Arc<Mutex<Child>>,
    reader: BufReader<ChildStdout>,
}

/// Reads at most `limit` bytes from an optional pipe into a lossy string;
/// never blocks past EOF, never buffers more than the cap.
fn read_bounded<R: std::io::Read>(pipe: Option<R>, limit: usize) -> String {
    let Some(pipe) = pipe else {
        return String::new();
    };
    let mut buf = Vec::new();
    // Read errors keep whatever was captured; boundedness beats completeness.
    let _ = pipe.take(limit as u64).read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

impl EventStream for ProcessStream {
    fn next_line(&mut self) -> Option<String> {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(line),
        }
    }

    fn kill_switch(&self) -> Kill {
        let child = Arc::clone(&self.child);
        Arc::new(move || {
            if let Ok(mut child) = child.lock() {
                let _ = child.kill();
            }
        })
    }
}

impl Drop for ProcessStream {
    fn drop(&mut self) {
        // Runs on the pump thread after the child dies; kill + wait reaps the
        // zombie. Both calls tolerate an already-dead child.
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

// --- Test fakes -------------------------------------------------------------
//
// Everything below only exists under `cfg(test)`: a scripted executor and a
// controllable event stream so the tests above never touch real audio or
// user configuration.

#[cfg(test)]
mod tests {
    use super::*;
    use calloop::channel::{Channel, channel};
    use std::collections::HashMap;
    use std::sync::Condvar;
    use std::sync::mpsc;

    const TIMEOUT: Duration = Duration::from_secs(5);

    #[derive(Clone, Copy, Default)]
    struct StreamFlags {
        killed: bool,
        dropped: bool,
    }

    /// Scripted executor shared between the test and the backend thread.
    #[derive(Clone)]
    struct FakeBackend {
        inner: Arc<FakeInner>,
    }

    struct FakeInner {
        queries: Mutex<Vec<String>>,
        outputs: Mutex<HashMap<String, QueryOutput>>,
        key_errors: Mutex<HashMap<String, io::ErrorKind>>,
        run_error: Mutex<Option<io::ErrorKind>>,
        stream_lines: Mutex<Vec<String>>,
        stream_blocks: Mutex<bool>,
        repeat_line: Mutex<Option<(String, Duration)>>,
        hold_change: Mutex<Option<(String, QueryOutput)>>,
        flip_after_write: Mutex<Option<(Device, String)>>,
        subscribe_error: Mutex<Option<io::ErrorKind>>,
        flags: Mutex<StreamFlags>,
        signal: Condvar,
    }

    impl FakeBackend {
        fn new() -> Self {
            Self {
                inner: Arc::new(FakeInner {
                    queries: Mutex::new(Vec::new()),
                    outputs: Mutex::new(HashMap::new()),
                    key_errors: Mutex::new(HashMap::new()),
                    run_error: Mutex::new(None),
                    stream_lines: Mutex::new(Vec::new()),
                    stream_blocks: Mutex::new(true),
                    repeat_line: Mutex::new(None),
                    hold_change: Mutex::new(None),
                    flip_after_write: Mutex::new(None),
                    subscribe_error: Mutex::new(None),
                    flags: Mutex::new(StreamFlags::default()),
                    signal: Condvar::new(),
                }),
            }
        }

        /// Scripts one `program args…` query.
        fn script(&self, query: &str, output: QueryOutput) {
            self.inner
                .outputs
                .lock()
                .unwrap()
                .insert(query.to_string(), output);
        }

        /// Scripts one query to fail as if the binary were missing.
        fn script_error(&self, query: &str, kind: io::ErrorKind) {
            self.inner
                .key_errors
                .lock()
                .unwrap()
                .insert(query.to_string(), kind);
        }

        fn script_volume(&self, device: Device, line: &str) {
            self.script(&vol_key(device), output(true, line));
        }

        /// Arms a flip: when the device's next `set-volume` runs, its
        /// scripted `get-volume` line changes to `line` — the write "took
        /// effect" on the fake device, so the post-write resync observes a
        /// real change instead of a deduped identical state.
        fn script_volume_after_set(&self, device: Device, line: &str) {
            *self.inner.flip_after_write.lock().unwrap() = Some((device, line.to_string()));
        }

        /// Applies an armed [`FakeBackend::script_volume_after_set`] flip.
        fn flip_after_write(&self, program: &str, args: &[&str]) {
            if program != WPCTL || args.first() != Some(&"set-volume") {
                return;
            }
            let Some((device, line)) = self.inner.flip_after_write.lock().unwrap().take() else {
                return;
            };
            if args.get(1).is_some_and(|alias| *alias == device.alias()) {
                self.script(&vol_key(device), output(true, &line));
            }
        }

        fn script_name(&self, device: Device, name: &str) {
            self.script(&name_key(device), output(true, name));
        }

        fn set_run_error(&self, kind: Option<io::ErrorKind>) {
            *self.inner.run_error.lock().unwrap() = kind;
        }

        fn set_subscribe_error(&self, kind: Option<io::ErrorKind>) {
            *self.inner.subscribe_error.lock().unwrap() = kind;
        }

        /// Lines delivered by the NEXT subscribe call (drained per call, so
        /// revivals can be scripted separately).
        fn push_stream_lines(&self, lines: &[&str]) {
            *self.inner.stream_lines.lock().unwrap() =
                lines.iter().map(|line| line.to_string()).collect();
        }

        fn set_stream_blocks(&self, blocks: bool) {
            *self.inner.stream_blocks.lock().unwrap() = blocks;
        }

        /// Makes the NEXT subscribe call return a stream that keeps
        /// producing `line` every `interval` (until killed): the
        /// continuous-event pattern the coalescer must survive.
        fn set_repeat_line(&self, line: &str, interval: Duration) {
            *self.inner.repeat_line.lock().unwrap() = Some((line.to_string(), interval));
        }

        /// Next subscribe withholds its first line until a probe ran,
        /// then applies `change` just before it (registration moment).
        fn set_hold_first_line_until_probe(&self, change: Option<(String, QueryOutput)>) {
            *self.inner.hold_change.lock().unwrap() = change;
        }

        fn queries(&self) -> Vec<String> {
            self.inner.queries.lock().unwrap().clone()
        }

        fn queries_matching(&self, needle: &str) -> usize {
            self.queries().iter().filter(|q| q.contains(needle)).count()
        }

        /// Waits while `pred` holds ("still waiting"), then reports whether
        /// the exit condition was met.
        fn wait_flags(&self, timeout: Duration, pred: impl Fn(&StreamFlags) -> bool) -> bool {
            let guard = self.inner.flags.lock().unwrap();
            let (guard, _) = self
                .inner
                .signal
                .wait_timeout_while(guard, timeout, |flags: &mut StreamFlags| pred(flags))
                .unwrap();
            !pred(&guard)
        }

        fn wait_killed(&self, timeout: Duration) -> bool {
            // wait_timeout_while waits while the predicate holds: block until
            // the flag flips, then report whether it did.
            self.wait_flags(timeout, |flags| !flags.killed)
        }

        fn wait_dropped(&self, timeout: Duration) -> bool {
            self.wait_flags(timeout, |flags| !flags.dropped)
        }
    }

    impl Executor for FakeBackend {
        fn run(&mut self, program: &str, args: &[&str]) -> io::Result<QueryOutput> {
            let key = format!("{program} {}", args.join(" "));
            self.inner.queries.lock().unwrap().push(key.clone());
            self.inner.signal.notify_all(); // wakes probe-gated streams
            self.flip_after_write(program, args);
            if let Some(kind) = self.inner.key_errors.lock().unwrap().get(&key) {
                return Err(io::Error::from(*kind));
            }
            if let Some(kind) = *self.inner.run_error.lock().unwrap() {
                return Err(io::Error::from(kind));
            }
            match self.inner.outputs.lock().unwrap().get(&key) {
                Some(output) => Ok(output.clone()),
                None => Ok(failing("unscripted query")),
            }
        }

        fn subscribe(&mut self, program: &str, args: &[&str]) -> io::Result<Box<dyn EventStream>> {
            if let Some(kind) = *self.inner.subscribe_error.lock().unwrap() {
                return Err(io::Error::from(kind));
            }
            let lines = std::mem::take(&mut *self.inner.stream_lines.lock().unwrap());
            let blocks = *self.inner.stream_blocks.lock().unwrap();
            let repeat = self.inner.repeat_line.lock().unwrap().clone();
            Ok(Box::new(FakeStream {
                lines: lines.into_iter(),
                blocks,
                repeat,
                hold_change: self.inner.hold_change.lock().unwrap().take(),
                killed: Arc::new(Mutex::new(false)),
                shared: Arc::clone(&self.inner),
            }))
        }
    }

    struct FakeStream {
        lines: std::vec::IntoIter<String>,
        blocks: bool,
        repeat: Option<(String, Duration)>,
        hold_change: Option<(String, QueryOutput)>,
        killed: Arc<Mutex<bool>>,
        shared: Arc<FakeInner>,
    }

    impl FakeStream {
        /// Blocks until a probe ran or this stream died; applies a
        /// pending change at release — BEFORE the first line.
        fn wait_for_probe(&mut self) -> bool {
            let mut queries = self.shared.queries.lock().unwrap();
            loop {
                if queries.iter().any(|query| query.contains("pactl info")) {
                    if let Some((key, change)) = self.hold_change.take() {
                        self.shared.outputs.lock().unwrap().insert(key, change);
                    }
                    return true;
                }
                if *self.killed.lock().unwrap() {
                    return false;
                }
                let (guard, _) = self
                    .shared
                    .signal
                    .wait_timeout(queries, Duration::from_millis(5))
                    .unwrap();
                queries = guard;
            }
        }
    }

    impl EventStream for FakeStream {
        fn next_line(&mut self) -> Option<String> {
            if self.hold_change.is_some() && !self.wait_for_probe() {
                return None;
            }
            if let Some(line) = self.lines.next() {
                return Some(line);
            }
            if let Some((line, interval)) = &self.repeat {
                // Continuous-event mode: keep producing until killed.
                if *self.killed.lock().unwrap() {
                    return None;
                }
                std::thread::sleep(*interval);
                return Some(line.clone());
            }
            if !self.blocks {
                return None;
            }
            // Simulate a live stream: block until THIS stream is killed.
            let mut killed = self.killed.lock().unwrap();
            while !*killed {
                killed = self.shared.signal.wait(killed).unwrap();
            }
            None
        }

        fn kill_switch(&self) -> Kill {
            let shared = Arc::clone(&self.shared);
            let killed = Arc::clone(&self.killed);
            Arc::new(move || {
                *killed.lock().unwrap() = true;
                shared.flags.lock().unwrap().killed = true; // wait_killed probe
                shared.signal.notify_all();
            })
        }
    }

    impl Drop for FakeStream {
        fn drop(&mut self) {
            let mut flags = self.shared.flags.lock().unwrap();
            flags.dropped = true;
            self.shared.signal.notify_all();
        }
    }

    fn output(success: bool, stdout: &str) -> QueryOutput {
        QueryOutput {
            success,
            stdout: stdout.to_string(),
            stderr: String::new(),
        }
    }

    fn failing(stderr: &str) -> QueryOutput {
        QueryOutput {
            success: false,
            stdout: String::new(),
            stderr: stderr.to_string(),
        }
    }

    fn vol_key(device: Device) -> String {
        format!("wpctl get-volume {}", device.alias())
    }

    fn name_key(device: Device) -> String {
        let query = match device {
            Device::Output => "get-default-sink",
            Device::Mic => "get-default-source",
        };
        format!("pactl {query}")
    }

    /// Runs `serve` on a detached thread with the fake backend and returns
    /// the owning command handle plus the event receiver.
    fn serve_with(fake: &FakeBackend) -> (AudioHandle, Channel<AudioEvent>) {
        let (commands_tx, commands_rx) = mpsc::channel::<AudioCommand>();
        let (events_tx, events_rx) = channel::<AudioEvent>();
        let exec = fake.clone();
        std::thread::spawn(move || serve(Box::new(exec), events_tx, commands_rx));
        (
            AudioHandle {
                sender: commands_tx,
            },
            events_rx,
        )
    }

    /// Bounded event receive; a regression must fail, never hang the suite.
    fn recv_event(rx: &Channel<AudioEvent>) -> AudioEvent {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match rx.try_recv() {
                Ok(event) => return event,
                Err(mpsc::TryRecvError::Empty) if Instant::now() < deadline => {
                    std::thread::park_timeout(Duration::from_millis(5));
                }
                Err(mpsc::TryRecvError::Empty) => panic!("timed out waiting for an audio event"),
                Err(mpsc::TryRecvError::Disconnected) => {
                    panic!("audio event channel closed while waiting for an event")
                }
            }
        }
    }

    fn drain_events(rx: &Channel<AudioEvent>) -> Vec<AudioEvent> {
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    }

    fn wait_disconnected(rx: &Channel<AudioEvent>, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            match rx.try_recv() {
                Err(mpsc::TryRecvError::Disconnected) => return true,
                Err(mpsc::TryRecvError::Empty) => {
                    std::thread::park_timeout(Duration::from_millis(5));
                }
                Ok(_) => {}
            }
        }
        false
    }

    /// Bounded wait until `handle.send` reports a closed command channel
    /// (the backend stopped and the forwarding thread released the receiver).
    fn wait_send_rejected(handle: &AudioHandle, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if !handle.send(AudioCommand::Refresh) {
                return true;
            }
            std::thread::park_timeout(Duration::from_millis(5));
        }
        false
    }

    /// Scripts a healthy sink + source (volumes and default names).
    fn script_both_devices(fake: &FakeBackend) {
        fake.script_volume(Device::Output, "Volume: 0.54\n");
        fake.script_volume(Device::Mic, "Volume: 1.00 [MUTED]\n");
        fake.script_name(
            Device::Output,
            "alsa_output.pci-0000_12_00.6.analog-stereo\n",
        );
        fake.script_name(Device::Mic, "alsa_input.usb-audio.mono-fallback\n");
    }

    // --- Parsing ---------------------------------------------------------

    #[test]
    fn volume_line_parses_plain_value() {
        assert_eq!(parse_volume("Volume: 0.54\n"), Some((0.54, false)));
        assert_eq!(parse_volume("Volume: 0.90"), Some((0.9, false)));
    }

    #[test]
    fn volume_line_parses_muted_flag() {
        assert_eq!(parse_volume("Volume: 1.00 [MUTED]\n"), Some((1.0, true)));
        assert_eq!(parse_volume("Volume: 0.65 [MUTED]"), Some((0.65, true)));
    }

    #[test]
    fn volume_line_rejects_garbage() {
        assert_eq!(parse_volume(""), None);
        assert_eq!(parse_volume("no default sink"), None);
        assert_eq!(parse_volume("Volume: abc"), None);
        assert_eq!(parse_volume("Volume:"), None);
        // Absurd values are parser noise, not volume.
        assert_eq!(parse_volume("Volume: 99"), None);
    }

    // --- F16 T3: device lists (the audio popout's radio rows) ------------

    #[test]
    fn pactl_device_blocks_parse_name_and_description() {
        let output = "\
Sink #55\n\tState: RUNNING\n\tName: alsa_output.pci.analog-stereo\n\tDescription: Built-in Audio Analog Stereo\n\tDriver: PipeWire\n\nSink #61\n\tState: SUSPENDED\n\tName: bluez_output.XX_YY.headset\n\tDescription: WH-1000XM5\n\tDriver: PipeWire\n";
        let sinks = parse_pactl_blocks(output);
        assert_eq!(
            sinks,
            vec![
                DeviceEntry {
                    name: "alsa_output.pci.analog-stereo".into(),
                    description: "Built-in Audio Analog Stereo".into(),
                },
                DeviceEntry {
                    name: "bluez_output.XX_YY.headset".into(),
                    description: "WH-1000XM5".into(),
                },
            ]
        );
    }

    #[test]
    fn pactl_device_blocks_fall_back_to_the_name_and_skip_properties() {
        // A block without a Description falls back to its name (the row is
        // never blank), and property noise after `Properties:` never wins
        // the first-match rule.
        let output = "\
Sink #55\n\tName: bare.output\n\tProperties:\n\t\tdevice.description = \"noise\"\n\t\talsa.card = \"0\"\n";
        let sinks = parse_pactl_blocks(output);
        assert_eq!(
            sinks,
            vec![DeviceEntry {
                name: "bare.output".into(),
                description: "bare.output".into(),
            }]
        );
        assert_eq!(parse_pactl_blocks(""), Vec::new());
    }

    #[test]
    fn refresh_carries_the_device_lists() {
        let mut fake = FakeBackend::new();
        script_both_devices(&fake);
        fake.script(
            "pactl list sinks",
            output(
                true,
                "Sink #55\n\tName: alsa_output.pci.analog-stereo\n\tDescription: Built-in Audio Analog Stereo\n",
            ),
        );
        fake.script(
            "pactl list sources",
            output(true, "Source #60\n\tName: alsa_input.mono-fallback\n\tDescription: Mono Fallback\n"),
        );
        let state = refresh(&mut fake);
        assert_eq!(
            state.sinks,
            vec![DeviceEntry {
                name: "alsa_output.pci.analog-stereo".into(),
                description: "Built-in Audio Analog Stereo".into(),
            }]
        );
        assert_eq!(
            state.sources,
            vec![DeviceEntry {
                name: "alsa_input.mono-fallback".into(),
                description: "Mono Fallback".into(),
            }]
        );
        // A failed or missing listing degrades to an empty list, never a
        // garbage row.
        let mut bare = FakeBackend::new();
        script_both_devices(&bare);
        bare.script("pactl list sinks", failing("pactl: error"));
        let state = refresh(&mut bare);
        assert!(state.sinks.is_empty());
    }

    #[test]
    fn default_device_switching_writes_and_resyncs() {
        let fake = FakeBackend::new();
        script_both_devices(&fake);
        fake.script(
            "pactl list sinks",
            output(true, "Sink #55\n\tName: alsa_output.pci.analog-stereo\n\tDescription: Built-in Audio Analog Stereo\n"),
        );
        fake.script(
            "pactl list sources",
            output(true, "Source #60\n\tName: alsa_input.mono-fallback\n\tDescription: Mono Fallback\n"),
        );
        fake.script("pactl set-default-sink bluez_output.XX_YY.headset", output(true, ""));
        fake.script("pactl set-default-source alsa_input.other", output(true, ""));
        fake.push_stream_lines(&["Event 'new' on client #7"]); // confirms startup
        let (handle, rx) = serve_with(&fake);
        recv_event(&rx); // initial State

        assert!(handle.send(AudioCommand::SetDefaultSink(
            "bluez_output.XX_YY.headset".into()
        )));
        assert!(handle.send(AudioCommand::SetDefaultSource(
            "alsa_input.other".into()
        )));
        assert!(handle.send(AudioCommand::Refresh)); // sentinel
        let AudioEvent::State(_) = recv_event(&rx) else {
            panic!("expected state after refresh");
        };
        assert!(drain_events(&rx).is_empty(), "successful writes stay quiet");
        let queries = fake.queries();
        assert!(queries.contains(
            &"pactl set-default-sink bluez_output.XX_YY.headset".to_string()
        ));
        assert!(queries.contains(&"pactl set-default-source alsa_input.other".to_string()));

        // A failed switch surfaces WriteFailed for the device it targeted.
        fake.script(
            "pactl set-default-sink gone",
            failing("pactl: no such sink"),
        );
        assert!(handle.send(AudioCommand::SetDefaultSink("gone".into())));
        let failed = recv_event(&rx);
        assert!(
            matches!(failed, AudioEvent::WriteFailed { device: Device::Output, .. }),
            "a failed sink switch targets the output: {failed:?}"
        );
        handle.shutdown();
    }

    // --- Refresh ---------------------------------------------------------

    #[test]
    fn refresh_reports_output_and_mic_independently() {
        let fake = FakeBackend::new();
        script_both_devices(&fake);
        let mut exec: Box<dyn Executor> = Box::new(fake);
        let state = refresh(exec.as_mut());
        assert!(state.output.available);
        assert_eq!(state.output.volume, Some(0.54));
        assert!(!state.output.muted);
        assert_eq!(
            state.output.name.as_deref(),
            Some("alsa_output.pci-0000_12_00.6.analog-stereo")
        );
        assert!(state.mic.available);
        assert_eq!(state.mic.volume, Some(1.0));
        assert!(state.mic.muted);
        assert_eq!(
            state.mic.name.as_deref(),
            Some("alsa_input.usb-audio.mono-fallback")
        );
    }

    #[test]
    fn missing_wpctl_marks_only_that_device_unavailable() {
        let fake = FakeBackend::new();
        fake.script_volume(Device::Output, "Volume: 0.54\n");
        fake.script(&vol_key(Device::Mic), failing("wpctl: error"));
        let mut exec: Box<dyn Executor> = Box::new(fake);
        let state = refresh(exec.as_mut());
        assert!(state.output.available);
        assert!(!state.mic.available);
        assert!(state.mic.volume.is_none());
        assert!(
            state
                .mic
                .reason
                .as_deref()
                .unwrap_or_default()
                .contains("wpctl")
        );
    }

    #[test]
    fn failing_wpctl_marks_unavailable_with_bounded_reason() {
        let fake = FakeBackend::new();
        let long_error = "e".repeat(400);
        fake.script(&vol_key(Device::Output), failing(&long_error));
        fake.script_volume(Device::Mic, "Volume: 0.20\n");
        let mut exec: Box<dyn Executor> = Box::new(fake);
        let state = refresh(exec.as_mut());
        assert!(!state.output.available);
        let reason = state.output.reason.as_deref().unwrap_or_default();
        assert!(reason.len() < 220, "reason not bounded: {reason}");
        // Mic independence: unaffected by the sink failure.
        assert!(state.mic.available);
        assert_eq!(state.mic.volume, Some(0.20));
    }

    #[test]
    fn missing_pactl_keeps_device_available_without_name() {
        let fake = FakeBackend::new();
        fake.script_volume(Device::Output, "Volume: 0.54\n");
        fake.script_error(&name_key(Device::Output), io::ErrorKind::NotFound);
        let mut exec: Box<dyn Executor> = Box::new(fake);
        let state = refresh(exec.as_mut());
        // A missing pactl only costs us the device name, never the state.
        assert!(state.output.available);
        assert_eq!(state.output.volume, Some(0.54));
        assert_eq!(state.output.name, None);
    }

    // --- Event loop ------------------------------------------------------

    #[test]
    fn pulses_coalesce_and_dedupe_snapshots() {
        let fake = FakeBackend::new();
        script_both_devices(&fake);
        fake.push_stream_lines(&[
            "Event 'change' on sink #42",
            "Event 'change' on sink #42",
            "Event 'new' on client #61",
            "Event 'change' on source #7",
            "Event 'change' on card #0",
            "Event 'change' on server",
            "Event 'new' on sink-input #0",
        ]);
        let (_handle, rx) = serve_with(&fake);

        let first = recv_event(&rx);
        let AudioEvent::State(state) = first else {
            panic!("expected initial state, got {first:?}");
        };
        assert!(state.output.available);

        // Let the burst settle well past the test coalesce window.
        std::thread::sleep(COALESCE_WINDOW * 8);

        // Exactly one initial refresh and one coalesced refresh: 2 sink
        // queries, not one per pulse; client/card lines never count.
        assert_eq!(fake.queries_matching("get-volume @DEFAULT_AUDIO_SINK@"), 2);
        // Identical snapshot must not be re-emitted.
        assert_eq!(drain_events(&rx).len(), 0);
    }

    #[test]
    fn event_filter_accepts_sink_source_server() {
        assert!(relevant_event("Event 'change' on sink #42"));
        assert!(relevant_event("Event 'new' on source #7"));
        assert!(relevant_event("Event 'remove' on sink #9"));
        assert!(relevant_event("Event 'change' on server"));
        assert!(relevant_event("  Event 'change' on sink #42  "));
    }

    #[test]
    fn event_filter_rejects_client_and_stream_noise() {
        // Client churn: our own pactl queries create exactly these.
        assert!(!relevant_event("Event 'new' on client #61"));
        assert!(!relevant_event("Event 'remove' on client #61"));
        // Stream and hardware noise cannot move default-device state.
        assert!(!relevant_event("Event 'new' on sink-input #0"));
        assert!(!relevant_event("Event 'remove' on source-output #3"));
        assert!(!relevant_event("Event 'change' on card #0"));
        // Not event lines at all.
        assert!(!relevant_event(""));
        assert!(!relevant_event("totally unrelated"));
        assert!(!relevant_event("Event 'change' on sink"));
    }

    #[test]
    fn client_noise_does_not_trigger_refreshes() {
        let fake = FakeBackend::new();
        script_both_devices(&fake);
        // A pactl client churning forever (as our own queries do): every
        // refresh would otherwise recursively schedule the next one.
        fake.set_repeat_line("Event 'remove' on client #61", Duration::from_millis(25));
        let (_handle, rx) = serve_with(&fake);
        recv_event(&rx); // initial State

        std::thread::sleep(Duration::from_millis(200));
        // Startup refresh only (1 sink query): client noise must cost zero
        // additional refreshes.
        assert_eq!(
            fake.queries_matching("get-volume @DEFAULT_AUDIO_SINK@"),
            1,
            "client events leaked into the refresh path"
        );
        assert_eq!(drain_events(&rx).len(), 0);
    }

    #[test]
    fn continuous_events_refresh_on_absolute_deadline() {
        let fake = FakeBackend::new();
        script_both_devices(&fake);
        // Events more frequent than the window: a relative window would
        // never time out and starve the refresh forever.
        fake.set_repeat_line("Event 'change' on sink #42", Duration::from_millis(5));
        let (_handle, rx) = serve_with(&fake);
        recv_event(&rx); // initial State

        std::thread::sleep(COALESCE_WINDOW * 8); // ~8 windows of events
        let sink_queries = fake.queries_matching("get-volume @DEFAULT_AUDIO_SINK@");
        assert!(
            (4..=14).contains(&sink_queries),
            "refreshes under continuous events: {sink_queries}",
        );
    }

    #[test]
    fn delayed_registration_change_is_in_initial_snapshot() {
        let fake = FakeBackend::new();
        script_both_devices(&fake);
        // Registration observable only after a probe; the SINGLE change
        // lands exactly then — event lost, no further device events.
        fake.set_hold_first_line_until_probe(Some((
            vol_key(Device::Output),
            output(true, "Volume: 0.80\n"),
        )));
        fake.push_stream_lines(&["Event 'new' on client #7"]);
        let (_handle, rx) = serve_with(&fake);
        let AudioEvent::State(state) = recv_event(&rx) else {
            panic!("expected initial state");
        };
        assert_eq!(state.output.volume, Some(0.80), "startup change missed");

        // Probing bounded and stopped (no idle polling); no other events.
        let probes = fake.queries_matching("pactl info");
        std::thread::sleep(COALESCE_WINDOW * 4);
        assert!(drain_events(&rx).is_empty());
        assert_eq!(fake.queries_matching("pactl info"), probes);
    }

    #[test]
    fn readiness_expiry_surfaces_and_revival_stays_healthy() {
        let fake = FakeBackend::new();
        script_both_devices(&fake);
        fake.push_stream_lines(&[]); // registration never observable
        let (handle, rx) = serve_with(&fake);

        // Best-effort snapshot, then the explicit expiry loss.
        assert!(matches!(recv_event(&rx), AudioEvent::State(_)));
        let lost = recv_event(&rx);
        let AudioEvent::StreamLost(reason) = lost else {
            panic!("expected surfaced loss on expiry, got {lost:?}");
        };
        assert!(reason.contains("unconfirmed"), "{reason}");

        // Revival on demand; the stale disconnect must not surface.
        fake.set_repeat_line("Event 'change' on sink #42", Duration::from_millis(25));
        fake.push_stream_lines(&[]);
        assert!(handle.send(AudioCommand::Refresh));
        assert!(matches!(recv_event(&rx), AudioEvent::State(_)));
        handle.shutdown();
    }

    #[test]
    fn refresh_command_forces_reemission() {
        let fake = FakeBackend::new();
        script_both_devices(&fake);
        fake.push_stream_lines(&["Event 'new' on client #7"]); // confirms startup
        let (handle, rx) = serve_with(&fake);
        recv_event(&rx); // initial State

        assert!(handle.send(AudioCommand::Refresh));
        let second = recv_event(&rx);
        let AudioEvent::State(state) = second else {
            panic!("expected refreshed state, got {second:?}");
        };
        assert!(state.output.available);
        assert_eq!(state.output.volume, Some(0.54));
    }

    #[test]
    fn stream_loss_then_on_demand_revival() {
        let fake = FakeBackend::new();
        script_both_devices(&fake);
        // First subscriber: ends immediately (natural EOF).
        fake.set_stream_blocks(false);
        fake.push_stream_lines(&[]);
        let (handle, rx) = serve_with(&fake);

        let first = recv_event(&rx);
        let AudioEvent::State(_) = first else {
            panic!("expected initial state, got {first:?}");
        };
        let lost = recv_event(&rx);
        let AudioEvent::StreamLost(reason) = lost else {
            panic!("expected StreamLost, got {lost:?}");
        };
        assert!(!reason.is_empty());

        // Revival is on demand only: script a live stream, then open.
        fake.set_stream_blocks(true);
        fake.push_stream_lines(&["Event 'change' on sink #42"]);
        assert!(handle.send(AudioCommand::Refresh));
        let revived = recv_event(&rx);
        let AudioEvent::State(state) = revived else {
            panic!("expected revived state, got {revived:?}");
        };
        assert!(state.output.available);

        // Still exactly one loss report; the revived pulse does not re-lose.
        let leftovers = drain_events(&rx);
        assert!(leftovers.is_empty(), "unexpected events: {leftovers:?}");
    }

    #[test]
    fn volume_commands_clamp_and_target_default_aliases() {
        let fake = FakeBackend::new();
        script_both_devices(&fake);
        // Successful writes: no WriteFailed, and unchanged state stays quiet.
        for key in [
            "wpctl set-volume @DEFAULT_AUDIO_SINK@ 1.500",
            "wpctl set-volume @DEFAULT_AUDIO_SINK@ 0.000",
            "wpctl set-volume @DEFAULT_AUDIO_SOURCE@ 0.000",
            "wpctl set-volume @DEFAULT_AUDIO_SINK@ 0.300",
        ] {
            fake.script(key, output(true, ""));
        }
        fake.push_stream_lines(&["Event 'new' on client #7"]); // confirms startup
        let (handle, rx) = serve_with(&fake);
        recv_event(&rx); // initial State

        // One write per round, separated by a Refresh sentinel: rounds pin
        // clamping and alias targeting independently while every command
        // applies in order — the ordinary path has no drag coalescing.
        assert!(handle.send(AudioCommand::SetVolume(Device::Output, 2.0)));
        assert!(handle.send(AudioCommand::SetVolume(Device::Mic, -0.5)));
        assert!(handle.send(AudioCommand::SetVolume(Device::Output, f64::NAN)));
        assert!(handle.send(AudioCommand::SetVolume(Device::Output, 0.3)));
        assert!(handle.send(AudioCommand::Refresh)); // sentinel: all sets processed
        let AudioEvent::State(_) = recv_event(&rx) else {
            panic!("expected state after refresh");
        };
        assert!(
            drain_events(&rx).is_empty(),
            "successful writes must stay quiet"
        );

        let queries = fake.queries();
        assert!(queries.contains(&"wpctl set-volume @DEFAULT_AUDIO_SINK@ 1.500".to_string()));
        assert!(queries.contains(&"wpctl set-volume @DEFAULT_AUDIO_SINK@ 0.000".to_string()));
        assert!(queries.contains(&"wpctl set-volume @DEFAULT_AUDIO_SOURCE@ 0.000".to_string()));
        assert!(queries.contains(&"wpctl set-volume @DEFAULT_AUDIO_SINK@ 0.300".to_string()));
    }

    #[test]
    fn failed_writes_are_surfaced_and_resync_state() {
        let fake = FakeBackend::new();
        script_both_devices(&fake);
        fake.script(
            "wpctl set-volume @DEFAULT_AUDIO_SINK@ 0.300",
            failing("wpctl: error: pipewire down"),
        );
        fake.script(
            "wpctl set-mute @DEFAULT_AUDIO_SOURCE@ toggle",
            failing("wpctl: error: no such source"),
        );
        fake.push_stream_lines(&["Event 'new' on client #7"]); // confirms startup
        let (handle, rx) = serve_with(&fake);
        recv_event(&rx); // initial State

        assert!(handle.send(AudioCommand::SetVolume(Device::Output, 0.3)));
        let failed = recv_event(&rx);
        let AudioEvent::WriteFailed { device, reason } = failed else {
            panic!("expected WriteFailed, got {failed:?}");
        };
        assert_eq!(device, Device::Output);
        assert!(reason.contains("pipewire down"));
        // The snapshot after a failed write is forced even though unchanged:
        // the panel must resync instead of showing stale success.
        let AudioEvent::State(state) = recv_event(&rx) else {
            panic!("expected forced state after failed write");
        };
        assert_eq!(state.output.volume, Some(0.54));

        assert!(handle.send(AudioCommand::ToggleMute(Device::Mic)));
        let failed = recv_event(&rx);
        let AudioEvent::WriteFailed { device: mic, .. } = failed else {
            panic!("expected WriteFailed, got {failed:?}");
        };
        assert_eq!(mic, Device::Mic);
        let AudioEvent::State(_) = recv_event(&rx) else {
            panic!("expected forced state after failed write");
        };
        assert!(drain_events(&rx).is_empty());
    }

    #[test]
    fn mute_commands_target_default_aliases() {
        let fake = FakeBackend::new();
        script_both_devices(&fake);
        fake.script(
            "wpctl set-mute @DEFAULT_AUDIO_SINK@ toggle",
            output(true, ""),
        );
        fake.script(
            "wpctl set-mute @DEFAULT_AUDIO_SOURCE@ toggle",
            output(true, ""),
        );
        fake.push_stream_lines(&["Event 'new' on client #7"]); // confirms startup
        let (handle, rx) = serve_with(&fake);
        recv_event(&rx); // initial State

        assert!(handle.send(AudioCommand::ToggleMute(Device::Output)));
        assert!(handle.send(AudioCommand::ToggleMute(Device::Mic)));
        assert!(handle.send(AudioCommand::Refresh)); // sentinel
        let AudioEvent::State(_) = recv_event(&rx) else {
            panic!("expected state after refresh");
        };
        assert!(
            drain_events(&rx).is_empty(),
            "successful writes must stay quiet"
        );

        let queries = fake.queries();
        assert!(queries.contains(&"wpctl set-mute @DEFAULT_AUDIO_SINK@ toggle".to_string()));
        assert!(queries.contains(&"wpctl set-mute @DEFAULT_AUDIO_SOURCE@ toggle".to_string()));
    }

    // --- T2 S3: tagged drag writes settle after their resync snapshot ----

    /// A drag write's settlement — success or failure — arrives AFTER its
    /// resync snapshot, so the Shell releases its held value with the
    /// resync already applied (releasing before it would redraw the older
    /// state). The ordinary SetVolume path stays untouched: no settlement
    /// event, no drag machinery.
    #[test]
    fn t2_drag_volume_settles_after_its_resync_snapshot() {
        let fake = FakeBackend::new();
        script_both_devices(&fake);
        // Startup reads 0.40; the drag write moves the fake device to 0.60,
        // so the resync snapshot after the write is a real change.
        fake.script_volume(Device::Output, "Volume: 0.40\n");
        fake.script(
            "wpctl set-volume @DEFAULT_AUDIO_SINK@ 0.600",
            output(true, ""),
        );
        fake.script_volume_after_set(Device::Output, "Volume: 0.60\n");
        fake.push_stream_lines(&["Event 'change' on sink #42"]); // confirms startup
        let (handle, rx) = serve_with(&fake);
        recv_event(&rx); // initial State

        assert!(handle.send(AudioCommand::DragVolume {
            device: Device::Output,
            value: 0.60,
            tag: 7,
        }));
        let AudioEvent::State(state) = recv_event(&rx) else {
            panic!("expected the resync snapshot first");
        };
        assert_eq!(state.output.volume, Some(0.60));
        assert_eq!(
            recv_event(&rx),
            AudioEvent::VolumeSettled {
                tag: 7,
                device: Device::Output,
                failed: false
            },
            "the settlement follows the snapshot"
        );
        assert!(drain_events(&rx).is_empty());

        // The ordinary command path is preserved: a plain SetVolume writes
        // and resyncs but emits NO settlement.
        fake.script(
            "wpctl set-volume @DEFAULT_AUDIO_SINK@ 0.400",
            output(true, ""),
        );
        assert!(handle.send(AudioCommand::SetVolume(Device::Output, 0.40)));
        assert!(handle.send(AudioCommand::Refresh)); // sentinel
        let AudioEvent::State(_) = recv_event(&rx) else {
            panic!("expected the refresh state");
        };
        assert!(
            drain_events(&rx)
                .iter()
                .all(|event| !matches!(event, AudioEvent::VolumeSettled { .. })),
            "the ordinary path emits no settlement"
        );
        assert!(
            fake.queries()
                .contains(&"wpctl set-volume @DEFAULT_AUDIO_SINK@ 0.400".to_string())
        );

        handle.shutdown();
        assert!(wait_disconnected(&rx, TIMEOUT));
    }

    /// A failed drag write surfaces WriteFailed and the forced resync, and
    /// settles with `failed: true` only AFTER that snapshot — the Shell
    /// drops its held value with the truth already applied.
    #[test]
    fn t2_failed_drag_volume_settles_after_the_forced_snapshot() {
        let fake = FakeBackend::new();
        script_both_devices(&fake);
        fake.script(
            "wpctl set-volume @DEFAULT_AUDIO_SINK@ 0.400",
            failing("wpctl exited 1"),
        );
        fake.push_stream_lines(&["Event 'change' on sink #42"]);
        let (handle, rx) = serve_with(&fake);
        recv_event(&rx); // initial State

        assert!(handle.send(AudioCommand::DragVolume {
            device: Device::Output,
            value: 0.40,
            tag: 9,
        }));
        let AudioEvent::WriteFailed { device, .. } = recv_event(&rx) else {
            panic!("expected the write failure");
        };
        assert_eq!(device, Device::Output);
        let AudioEvent::State(_) = recv_event(&rx) else {
            panic!("expected the forced resync snapshot");
        };
        assert_eq!(
            recv_event(&rx),
            AudioEvent::VolumeSettled {
                tag: 9,
                device: Device::Output,
                failed: true
            },
            "failure settles after the forced snapshot too"
        );
        assert!(drain_events(&rx).is_empty());

        handle.shutdown();
        assert!(wait_disconnected(&rx, TIMEOUT));
    }

    // --- Cleanup ---------------------------------------------------------

    #[test]
    fn shutdown_terminates_the_event_stream() {
        let fake = FakeBackend::new();
        script_both_devices(&fake);
        fake.push_stream_lines(&["Event 'change' on sink #42"]);
        let (handle, rx) = serve_with(&fake);
        recv_event(&rx); // initial State

        handle.shutdown();
        assert!(fake.wait_killed(TIMEOUT), "subscriber was not killed");
        assert!(fake.wait_dropped(TIMEOUT), "stream was not released");
        assert!(
            wait_disconnected(&rx, TIMEOUT),
            "backend did not stop after Shutdown"
        );
    }

    #[test]
    fn dropping_handle_stops_backend_and_forwarding_thread() {
        let fake = FakeBackend::new();
        script_both_devices(&fake);
        let (handle, rx) = serve_with(&fake);
        recv_event(&rx); // initial State

        // The handle owns the only command sender: dropping it closes the
        // channel, the forwarding thread wakes disconnected and exits (it
        // owns the receiver), and the backend cleans up. No leaked threads.
        drop(handle);
        assert!(fake.wait_killed(TIMEOUT), "subscriber was not killed");
        assert!(wait_disconnected(&rx, TIMEOUT), "backend did not stop");
    }

    #[test]
    fn dropping_event_receiver_stops_backend() {
        let fake = FakeBackend::new();
        script_both_devices(&fake);
        let (handle, rx) = serve_with(&fake);
        recv_event(&rx); // initial State

        drop(rx);
        assert!(handle.send(AudioCommand::Refresh));
        assert!(fake.wait_killed(TIMEOUT), "subscriber was not killed");
        // With the backend gone, the forwarding thread exits as soon as the
        // wake channel rejects its next forward; sends then report closed.
        assert!(
            wait_send_rejected(&handle, TIMEOUT),
            "handle.send still reported success after backend stop"
        );
    }

    // --- Production paths (fake processes only, never real audio) --------

    #[test]
    fn process_executor_runs_fake_tool_and_captures_output() {
        let mut exec = ProcessExecutor;
        let result = exec
            .run("/bin/sh", &["-c", "printf 'Volume: 0.72\\n'"])
            .expect("fake tool must run");
        assert!(result.success);
        assert_eq!(parse_volume(&result.stdout), Some((0.72, false)));
    }

    #[test]
    fn process_executor_reports_nonzero_exit_and_stderr() {
        let mut exec = ProcessExecutor;
        let result = exec
            .run("/bin/sh", &["-c", "echo boom >&2; exit 3"])
            .expect("spawn must succeed");
        assert!(!result.success);
        assert!(result.stderr.contains("boom"));
    }

    #[test]
    fn process_executor_reports_spawn_failure() {
        let mut exec = ProcessExecutor;
        let err = exec
            .run("/nonexistent-oh-shell-probe", &[])
            .expect_err("missing binary must error");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn process_executor_bounds_captured_output() {
        let mut exec = ProcessExecutor;
        // 200 KB from a fake tool: capture must stop at OUTPUT_LIMIT and the
        // child must still be reaped (run returns only after wait()).
        let result = exec
            .run("/bin/sh", &["-c", "head -c 200000 /dev/zero | tr '\\0' a"])
            .expect("fake tool must run");
        assert_eq!(result.stdout.len(), OUTPUT_LIMIT);
    }

    #[test]
    fn process_executor_subscribes_kills_and_reaps_fake_stream() {
        let mut exec = ProcessExecutor;
        let mut stream = exec
            .subscribe(
                "/bin/sh",
                &["-c", "printf 'Event change on sink #1\\n'; exec sleep 30"],
            )
            .expect("fake stream must spawn");
        let line = stream
            .next_line()
            .expect("fake stream must produce its first line");
        assert!(line.contains("Event change on sink #1"));

        // Killing must interrupt the blocked read: next_line returns None
        // instead of waiting out the sleep.
        (stream.kill_switch())();
        assert!(stream.next_line().is_none(), "kill did not interrupt read");
        // Drop reaps the (already dead) child; reaping success is implicit in
        // run()/drop not hanging, but exercise it explicitly too.
        drop(stream);
    }

    #[test]
    fn process_executor_subscribe_reports_spawn_failure() {
        let mut exec = ProcessExecutor;
        let err = match exec.subscribe("/nonexistent-oh-shell-probe", &[]) {
            Err(err) => err,
            Ok(_) => panic!("missing binary must error"),
        };
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn process_executor_runs_machine_parsed_queries_in_c_locale() {
        let mut exec = ProcessExecutor;
        // The child must see LC_ALL=C (its own env only — the user's
        // environment is untouched): `Volume: 0.54` and `Event … on sink`
        // are machine-parsed English shapes that localized output breaks.
        let result = exec
            .run("/bin/sh", &["-c", "printf %s \"$LC_ALL\""])
            .expect("locale probe must run");
        assert!(result.success);
        assert_eq!(result.stdout, "C", "run() child did not get LC_ALL=C");
    }

    #[test]
    fn process_executor_subscribes_in_c_locale() {
        let mut exec = ProcessExecutor;
        let mut stream = exec
            .subscribe(
                "/bin/sh",
                // Newline-terminated probe: read_line must return on the
                // line, not on the eventual EOF of the killed sleeper.
                &["-c", "printf '%s\\n' \"$LC_ALL\"; exec sleep 30"],
            )
            .expect("locale probe stream must spawn");
        let line = stream
            .next_line()
            .expect("locale probe stream must produce its first line");
        assert_eq!(line, "C\n", "subscribe() child did not get LC_ALL=C");
        (stream.kill_switch())();
        assert!(stream.next_line().is_none());
    }

    /// One process's parent id, read from `/proc/<pid>/stat`. The comm field
    /// may contain spaces and parentheses, so parse after its LAST `)`:
    /// `state ppid ...`.
    fn proc_ppid(pid: u32) -> Option<u32> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = stat.rsplit_once(')')?.1;
        let mut fields = rest.split_whitespace();
        fields.next()?; // state
        fields.next()?.parse().ok()
    }

    /// Whether `pid` is this test process or one of its descendants. The
    /// executor's `timeout -> sh(sleep)` chain stays in our tree, while an
    /// unrelated user `sleep 9...` does not.
    fn is_our_descendant(mut pid: u32) -> bool {
        let root = std::process::id();
        for _ in 0..256 {
            if pid == root {
                return true;
            }
            if pid <= 1 {
                return false;
            }
            match proc_ppid(pid) {
                Some(parent) => pid = parent,
                None => return false,
            }
        }
        false
    }

    /// True when one of THIS test's own descendants has `marker` in its
    /// cmdline (NUL args joined with spaces). Matching the whole system
    /// would make the test fail whenever an unrelated process happens to
    /// carry the same text (L9's flaky `sleep 9` match); the process tree
    /// identifies only the child the executor spawned.
    fn sleeper_alive(marker: &str) -> bool {
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return false;
        };
        for entry in entries.flatten() {
            let Some(pid) = entry.file_name().to_str().and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            if !is_our_descendant(pid) {
                continue;
            }
            let Ok(cmdline) = std::fs::read_to_string(entry.path().join("cmdline")) else {
                continue;
            };
            if cmdline.replace('\0', " ").contains(marker) {
                return true;
            }
        }
        false
    }

    /// Bounded wait for the killed sleeper to disappear from /proc.
    fn wait_sleeper_gone(marker: &str) -> bool {
        let deadline = Instant::now() + Duration::from_millis(1000);
        while Instant::now() < deadline {
            if !sleeper_alive(marker) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        false
    }

    #[test]
    fn process_executor_recovers_from_silent_sleeper() {
        let mut exec = ProcessExecutor;
        // A process that produces nothing and holds its pipes open for ages:
        // the byte cap cannot help, only a wall-clock deadline can.
        let start = Instant::now();
        let result = exec
            .run("/bin/sh", &["-c", "exec sleep 7"])
            .expect("run must return, not hang");
        let elapsed = start.elapsed();
        assert!(!result.success, "killed sleeper must not report success");
        assert!(
            elapsed < Duration::from_secs(2),
            "no deadline enforced: {elapsed:?}"
        );
        assert!(result.stdout.is_empty());
        // No orphan: the killed (exec'd) sleeper must be gone from /proc.
        assert!(
            wait_sleeper_gone("sleep 7"),
            "sleeper survived the deadline kill"
        );
        // Recovery: the executor must stay usable after the killed query.
        let after = exec
            .run("/bin/sh", &["-c", "printf ok"])
            .expect("recovery query must run");
        assert!(after.success);
        assert_eq!(after.stdout, "ok");
    }

    #[test]
    fn process_executor_recovers_when_pipes_close_early() {
        let mut exec = ProcessExecutor;
        // Pipes close immediately (reads hit EOF) but the process keeps
        // running: child.wait() is the hang; the deadline must cover it too.
        let start = Instant::now();
        let result = exec
            .run("/bin/sh", &["-c", "exec >&- 2>&-; exec sleep 9"])
            .expect("run must return, not hang");
        let elapsed = start.elapsed();
        assert!(!result.success, "killed sleeper must not report success");
        assert!(
            elapsed < Duration::from_secs(2),
            "wait() hung past deadline: {elapsed:?}"
        );
        assert!(
            wait_sleeper_gone("sleep 9"),
            "sleeper survived the deadline kill"
        );
    }
}
