//! F17 T6 S8: the Performance tab's system stats — real live samples off
//! the UI thread.
//!
//! The tab the user asked back («aun falta en el dashboard la parte del
//! rendimiento de la pc») shows what the machine actually reports: CPU
//! load from `/proc/stat` deltas, memory from `/proc/meminfo`, the root
//! filesystem's usage from `statvfs(2)` (fraction and used GiB), and
//! temperatures plus GPU load from sysfs where the hardware exposes
//! them. Sensor selection ports upstream caelestia's own rules: the CPU
//! takes «Package id N»/«Tdie» first and falls back to «Tctl»; the GPU
//! averages the primary readings («edge», «GPU core», indexed «tempN»)
//! of every GPU chip and falls back to the «junction»/«mem» mean; the
//! GPU load averages every `card*`'s `gpu_busy_percent`.
//! Anything the machine does not expose stays `None` and the page draws
//! the reference's "—" no-data dash — never an invented number.
//!
//! Sampling runs on a dedicated thread while — and only while — the
//! Performance tab is visible (the wiring owns the lifecycle); the UI
//! reads the latest snapshot behind a mutex and never touches the
//! filesystem itself. Dropping the sampler stops the thread: a hidden
//! tab adds no idle CPU.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// One Performance-tab snapshot. `None` = the machine does not expose
/// the figure (the page draws the no-data dash).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SystemStats {
    /// 0..=1, from a `/proc/stat` delta (the first tick has no delta yet).
    pub cpu_load: Option<f32>,
    /// °C, the best CPU temperature `/sys/class/hwmon` exposes.
    pub cpu_temp: Option<f32>,
    /// °C, the best GPU temperature (hwmon labels), when exposed.
    pub gpu_temp: Option<f32>,
    /// 0..=1, amdgpu's `gpu_busy_percent`, when exposed.
    pub gpu_load: Option<f32>,
    /// GiB of RAM in use (MemTotal − MemAvailable).
    pub memory_used_gib: Option<f32>,
    /// 0..=1 of RAM in use.
    pub memory_fraction: Option<f32>,
    /// 0..=1 of the root filesystem in use.
    pub disk_fraction: Option<f32>,
    /// GiB of the root filesystem in use (the reference's Storage
    /// side-figure, «230GiB»).
    pub disk_used_gib: Option<f32>,
}

/// One `/proc/stat` `cpu` line's counters we need: (idle, total).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuTimes {
    idle: u64,
    total: u64,
}

/// Parses the aggregate `cpu` line of `/proc/stat`:
/// `user nice system idle iowait irq softirq steal guest guest_nice`.
/// The load math uses idle + iowait against the total; guest is already
/// counted in user by the kernel and is excluded from the total like
/// `top` does.
pub fn parse_cpu_times(proc_stat: &str) -> Option<CpuTimes> {
    let line = proc_stat.lines().find(|line| line.starts_with("cpu "))?;
    let fields: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|field| field.parse::<u64>().ok())
        .collect();
    if fields.len() < 4 {
        return None;
    }
    let user = fields.first()?;
    let nice = fields.get(1)?;
    let system = fields.get(2)?;
    let idle = fields.get(3)?;
    let iowait = fields.get(4)?;
    let irq = fields.get(5)?;
    let softirq = fields.get(6)?;
    let steal = fields.get(7)?;
    let idle_total = idle + iowait;
    let total = user + nice + system + idle_total + irq + softirq + steal;
    Some(CpuTimes { idle: idle_total, total })
}

/// The load fraction between two samples: 1 − Δidle/Δtotal. A zero
/// total delta (same tick read twice) answers None, never a fake 0%.
pub fn cpu_load_between(prev: CpuTimes, cur: CpuTimes) -> Option<f32> {
    let total = cur.total.checked_sub(prev.total)?;
    if total == 0 {
        return None;
    }
    let idle = cur.idle.checked_sub(prev.idle)?;
    let busy = 1.0 - (idle as f32 / total as f32);
    Some(busy.clamp(0.0, 1.0))
}

/// Parses `/proc/meminfo`'s MemTotal and MemAvailable (kB) into the
/// used-GiB and fraction the dials show. Missing keys answer None.
pub fn parse_meminfo(meminfo: &str) -> (Option<f32>, Option<f32>) {
    let mut total_kib = None;
    let mut available_kib = None;
    for line in meminfo.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kib = rest.trim().split_whitespace().next().and_then(|v| v.parse::<f32>().ok());
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            available_kib =
                rest.trim().split_whitespace().next().and_then(|v| v.parse::<f32>().ok());
        }
    }
    let Some(total) = total_kib else {
        return (None, None);
    };
    if total <= 0.0 {
        return (None, None);
    }
    let Some(available) = available_kib else {
        return (None, None);
    };
    let used = (total - available).max(0.0);
    let used_gib = used / (1024.0 * 1024.0);
    let fraction = used / total;
    (Some(used_gib), Some(fraction.clamp(0.0, 1.0)))
}

/// The root filesystem's used fraction from statvfs's counters: used =
/// blocks − bavail (available to unprivileged writes, what the
/// reference's disk gauge means) over blocks. Both counters share the
/// same frsize unit, so the block size cancels.
pub fn disk_fraction_from(blocks: u64, bavail: u64) -> Option<f32> {
    if blocks == 0 {
        return None;
    }
    let used = blocks.saturating_sub(bavail);
    Some(((used as f64 / blocks as f64) as f32).clamp(0.0, 1.0))
}

/// The used-GiB figure behind the reference's «230GiB» Storage
/// side-label: (blocks − bavail) × frsize bytes over the GiB boundary.
/// Zero blocks or a zero fragment size answer None, never a fake 0.
pub fn disk_used_gib_from(blocks: u64, bavail: u64, frsize: u64) -> Option<f32> {
    if blocks == 0 || frsize == 0 {
        return None;
    }
    let used_bytes = blocks.saturating_sub(bavail) as f64 * frsize as f64;
    Some((used_bytes / (1024.0 * 1024.0 * 1024.0)) as f32)
}

/// `statvfs("/")` through libc: the root filesystem's used fraction and
/// used GiB in one stat (the dial's arc and its side figure share it).
/// A failed stat (no root, weird overlay) answers Nones — the dial draws
/// its dashes.
pub fn read_disk_usage() -> (Option<f32>, Option<f32>) {
    let Some(path) = std::ffi::CString::new("/").ok() else {
        return (None, None);
    };
    let mut vfs: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(path.as_ptr(), &mut vfs) };
    if rc != 0 {
        return (None, None);
    }
    let (frsize, blocks, bavail) = (vfs.f_frsize as u64, vfs.f_blocks as u64, vfs.f_bavail as u64);
    (
        disk_fraction_from(blocks, bavail),
        disk_used_gib_from(blocks, bavail, frsize),
    )
}

/// Parses amdgpu's `gpu_busy_percent` (a plain 0..100 integer).
pub fn parse_gpu_busy(contents: &str) -> Option<f32> {
    let value: u32 = contents.trim().parse().ok()?;
    (value <= 100).then_some(value as f32 / 100.0)
}

/// One hwmon temperature reading: milli-°C input plus its label.
struct HwmonTemp {
    label: String,
    celsius: f32,
}

/// One hwmon chip: its `name` file's chip id plus its labelled temps.
/// The chip name is the only GPU hint that exists in practice — the
/// directory is always just `hwmonN` (the old directory-name hint could
/// never match).
struct HwmonChip {
    name: String,
    temps: Vec<HwmonTemp>,
}

/// Whether the chip is a GPU (upstream scopes its GPU labels to PCI-bus
/// chips; hwmon alone cannot see the bus, so the well-known GPU chip
/// names carry the same scoping).
fn is_gpu_chip(name: &str) -> bool {
    name.contains("gpu")
        || matches!(name, "amdgpu" | "radeon" | "nouveau" | "nvidia" | "i915" | "xe")
}

/// Upstream's CPU labels: «Package id N»/«Tdie» are the primary package
/// reading («true»), «Tctl» the fallback («false»), anything else none.
fn cpu_hint(label: &str) -> Option<bool> {
    if label.starts_with("package id") || label == "tdie" {
        Some(true)
    } else if label == "tctl" {
        Some(false)
    } else {
        None
    }
}

/// Upstream's GPU labels on a GPU chip: indexed «tempN» labels, «GPU
/// core» and amdgpu's «edge» are the primary reading, «junction»/«mem»
/// only stand in when no primary sensor exists anywhere.
fn gpu_hint(label: &str) -> Option<bool> {
    let indexed = label.len() > 4
        && label.starts_with("temp")
        && label.as_bytes()[4].is_ascii_digit();
    if indexed || label == "gpu core" || label == "edge" {
        Some(true)
    } else if label == "junction" || label == "mem" {
        Some(false)
    } else {
        None
    }
}

/// The mean of a non-empty batch (upstream averages its GPU sensors);
/// an empty batch answers None, never a fake 0.
fn mean_of(values: Vec<f32>) -> Option<f32> {
    let count = values.len();
    (count > 0).then(|| values.iter().sum::<f32>() / count as f32)
}

/// Walks a hwmon chip directory's `name` plus its `tempN_input` /
/// `tempN_label` pairs. A missing or unreadable input is skipped;
/// millidegrees convert to °C.
fn read_hwmon_chip(dir: &Path) -> Option<HwmonChip> {
    let name = std::fs::read_to_string(dir.join("name")).ok()?.trim().to_lowercase();
    Some(HwmonChip { name, temps: read_hwmon_dir(dir) })
}

/// Walks a hwmon directory's `tempN_input` / `tempN_label` pairs. A
/// missing or unreadable input is skipped; millidegrees convert to °C.
fn read_hwmon_dir(dir: &Path) -> Vec<HwmonTemp> {
    let mut temps = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return temps;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(suffix) = name.strip_prefix("temp").and_then(|rest| rest.strip_suffix("_input"))
        else {
            continue;
        };
        if suffix.parse::<u32>().is_err() {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        let Ok(millicelsius) = raw.trim().parse::<f32>() else {
            continue;
        };
        let label = std::fs::read_to_string(entry.path().with_file_name(format!(
            "temp{suffix}_label"
        )))
        .map(|label| label.trim().to_string())
        .unwrap_or_default();
        temps.push(HwmonTemp { label, celsius: millicelsius / 1000.0 });
    }
    temps
}

/// The CPU and GPU temperatures from `/sys/class/hwmon`, upstream's own
/// selection: the CPU takes the first «Package id N»/«Tdie» reading and
/// falls back to «Tctl»; the GPU averages the primary readings («edge»,
/// «GPU core», indexed «tempN») of every GPU chip, falling back to the
/// «junction»/«mem» mean when no chip exposes a primary sensor. Nothing
/// readable answers None (the dial draws its dash).
pub fn read_temps(sys_class_hwmon: &Path) -> (Option<f32>, Option<f32>) {
    let Ok(entries) = std::fs::read_dir(sys_class_hwmon) else {
        return (None, None);
    };
    let mut dirs: Vec<_> = entries.flatten().collect();
    dirs.sort_by_key(|entry| entry.file_name());
    let mut cpu_primary = None;
    let mut cpu_fallback = None;
    let mut gpu_primary = Vec::new();
    let mut gpu_fallback = Vec::new();
    for entry in dirs {
        let Some(chip) = read_hwmon_chip(&entry.path()) else {
            continue;
        };
        let gpu_chip = is_gpu_chip(&chip.name);
        for temp in chip.temps {
            let label = temp.label.to_lowercase();
            match cpu_hint(&label) {
                Some(true) if cpu_primary.is_none() => cpu_primary = Some(temp.celsius),
                Some(false) if cpu_fallback.is_none() => cpu_fallback = Some(temp.celsius),
                _ if gpu_chip => match gpu_hint(&label) {
                    Some(true) => gpu_primary.push(temp.celsius),
                    Some(false) => gpu_fallback.push(temp.celsius),
                    None => {}
                },
                _ => {}
            }
        }
    }
    let cpu = cpu_primary.or(cpu_fallback);
    let gpu = mean_of(gpu_primary).or_else(|| mean_of(gpu_fallback));
    (cpu, gpu)
}

/// The mean `gpu_busy_percent` across every `card*` under
/// `/sys/class/drm` (upstream sums every card's busy percent and divides
/// by the readable count — a two-GPU machine reports the pair's mean).
/// Nothing readable answers None.
pub fn read_gpu_load(sys_class_drm: &Path) -> Option<f32> {
    let Ok(entries) = std::fs::read_dir(sys_class_drm) else {
        return None;
    };
    let mut cards: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
    cards.sort();
    let mut loads = Vec::new();
    for card in cards {
        let named = card
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("card"));
        let is_card = named.is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()));
        if !is_card {
            continue;
        }
        if let Ok(contents) = std::fs::read_to_string(card.join("device").join("gpu_busy_percent")) {
            if let Some(load) = parse_gpu_busy(&contents) {
                loads.push(load);
            }
        }
    }
    mean_of(loads)
}

/// Reads `/proc/meminfo`, `/sys/class/hwmon`, `/sys/class/drm` and
/// `statvfs("/")` into one snapshot. The CPU load is the sampler's own
/// delta (it keeps the previous tick's [`CpuTimes`]). Only the sampler
/// thread calls this — never the UI thread.
pub fn sample() -> SystemStats {
    let (memory_used_gib, memory_fraction) = std::fs::read_to_string("/proc/meminfo")
        .map(|contents| parse_meminfo(&contents))
        .unwrap_or((None, None));
    let (cpu_temp, gpu_temp) = read_temps(Path::new("/sys/class/hwmon"));
    let gpu_load = read_gpu_load(Path::new("/sys/class/drm"));
    let (disk_fraction, disk_used_gib) = read_disk_usage();
    SystemStats {
        cpu_load: None,
        cpu_temp,
        gpu_temp,
        gpu_load,
        memory_used_gib,
        memory_fraction,
        disk_fraction,
        disk_used_gib,
    }
}

/// Samples the machine once a second on its own thread while it lives.
/// The UI polls [`Self::latest`] (a mutex-guarded copy — no IO on the
/// UI thread). Dropping the handle stops the thread before joining it.
pub struct Sampler {
    latest: Arc<Mutex<Option<SystemStats>>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Sampler {
    /// Spawns the sampler thread: an immediate first sample, then one
    /// per second. The CPU load needs two ticks — the first snapshot
    /// carries None for it and the page draws its dash until then.
    pub fn start() -> Self {
        let latest = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let worker_latest = Arc::clone(&latest);
        let worker_stop = Arc::clone(&stop);
        let worker = std::thread::Builder::new()
            .name("oh-shell-stats".into())
            .spawn(move || {
                let mut prev_times: Option<CpuTimes> = None;
                loop {
                    let mut stats = sample();
                    if let Some(times) = std::fs::read_to_string("/proc/stat")
                        .ok()
                        .and_then(|contents| parse_cpu_times(&contents))
                    {
                        stats.cpu_load = prev_times.and_then(|prev| cpu_load_between(prev, times));
                        prev_times = Some(times);
                    }
                    if let Ok(mut guard) = worker_latest.lock() {
                        *guard = Some(stats);
                    }
                    // One second of sleep in short slices so a dropped
                    // handle stops within ~100 ms instead of a full tick.
                    for _ in 0..10 {
                        if worker_stop.load(Ordering::Relaxed) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            })
            .ok();
        Self { latest, stop, worker }
    }

    /// The newest snapshot, when one has landed yet.
    pub fn latest(&self) -> Option<SystemStats> {
        self.latest.lock().ok().and_then(|guard| *guard)
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const PROC_STAT: &str = "cpu  100 0 100 800 100 0 0 0 0 0\ncpu0 1 0 1 8 0 0 0 0 0 0\n";
    // idle = 800+100 = 900, total = 100+0+100+900+0+0+0 = 1100.

    #[test]
    fn the_cpu_load_comes_from_the_idle_delta() {
        let first = parse_cpu_times(PROC_STAT).expect("the aggregate line parses");
        assert_eq!(first, CpuTimes { idle: 900, total: 1100 });
        // +100 busy ticks, +0 idle: load = 1.0.
        let busy = "cpu  200 0 200 800 100 0 0 0 0 0";
        let second = parse_cpu_times(busy).expect("the busy line parses");
        let load = cpu_load_between(first, second).expect("a real delta");
        assert!((load - 1.0).abs() < 1e-6, "all-busy delta loads fully, got {load}");
        // +0 busy, +100 idle: load = 0.
        let idle = "cpu  100 0 100 900 100 0 0 0 0 0";
        let third = parse_cpu_times(idle).expect("the idle line parses");
        let load = cpu_load_between(first, third).expect("a real delta");
        assert!((load - 0.0).abs() < 1e-6, "all-idle delta loads zero, got {load}");
        // Half and half: +100 busy, +100 idle over a 200-tick delta.
        let half = "cpu  150 0 150 900 100 0 0 0 0 0";
        let fourth = parse_cpu_times(half).expect("the half line parses");
        let load = cpu_load_between(first, fourth).expect("a real delta");
        assert!((load - 0.5).abs() < 1e-6, "a half delta loads half, got {load}");
        // The same sample twice: no delta, no invented 0%.
        assert_eq!(cpu_load_between(first, first), None, "no delta, no load");
        // A truncated line answers None, never a partial parse.
        assert_eq!(parse_cpu_times("cpu  1 2 3"), None);
        assert_eq!(parse_cpu_times("whatever"), None);
    }

    #[test]
    fn memory_reads_total_minus_available() {
        let meminfo = "MemTotal:       16384 kB\nMemFree:        1000 kB\nMemAvailable:   11384 kB\n";
        let (used_gib, fraction) = parse_meminfo(meminfo);
        let used_gib = used_gib.expect("both keys present");
        let fraction = fraction.expect("both keys present");
        assert!((used_gib - 5000.0 / (1024.0 * 1024.0)).abs() < 1e-4, "used = total - available");
        assert!((fraction - 5000.0 / 16384.0).abs() < 1e-4, "fraction of total");
        // Missing MemAvailable: honest None.
        let (used, fraction) = parse_meminfo("MemTotal: 16384 kB\n");
        assert_eq!(used, None);
        assert_eq!(fraction, None);
        // Missing everything: None.
        assert_eq!(parse_meminfo("SwapTotal: 0 kB\n"), (None, None));
        // A zero total divides nothing.
        assert_eq!(parse_meminfo("MemTotal: 0 kB\nMemAvailable: 0 kB\n"), (None, None));
    }

    #[test]
    fn the_disk_fraction_uses_available_to_unprivileged() {
        // 40% used: 400 blocks of 1000, 600 available.
        let fraction = disk_fraction_from(1000, 600).expect("real counters");
        assert!((fraction - 0.4).abs() < 1e-6, "400/1000 used, got {fraction}");
        // Zero blocks: None, never a division by zero.
        assert_eq!(disk_fraction_from(0, 0), None);
        // bavail > blocks (weird overlay): clamps to 0, never negative.
        let fraction = disk_fraction_from(1000, 1200).expect("clamped");
        assert_eq!(fraction, 0.0);
    }

    #[test]
    fn the_disk_used_gib_scales_blocks_minus_available() {
        // 250 GiB used of a 1 KiB-block root: blocks 1000×1024², bavail
        // 750×1024², frsize 1024 → exactly 250.0 GiB.
        let kib_blocks = 1024 * 1024;
        let used = disk_used_gib_from(kib_blocks * 1000, kib_blocks * 750, 1024);
        assert!((used.expect("real counters") - 250.0).abs() < 1e-3);
        // Zero blocks or a zero fragment size divide nothing.
        assert_eq!(disk_used_gib_from(0, 0, 1024), None);
        assert_eq!(disk_used_gib_from(100, 0, 0), None);
        // bavail past blocks clamps to an honest 0.0, never negative.
        let used = disk_used_gib_from(1000, 1200, 4096).expect("clamped");
        assert_eq!(used, 0.0);
    }

    #[test]
    fn gpu_busy_is_a_plain_percent() {
        assert_eq!(parse_gpu_busy("42\n"), Some(0.42));
        assert_eq!(parse_gpu_busy("0"), Some(0.0));
        assert_eq!(parse_gpu_busy("100"), Some(1.0));
        assert_eq!(parse_gpu_busy("101"), None, "out of range is not a load");
        assert_eq!(parse_gpu_busy("n/a"), None);
    }

    /// Builds a `/sys/class/hwmon`-shaped root: one directory per chip
    /// carrying a `name` file and `(N, label?, millidegrees)` temps.
    fn hwmon_root(
        tag: &str,
        chips: &[(&str, &str, &[(u32, Option<&str>, &str)])],
    ) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("oh-shell-stats-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for &(dir, chip, temps) in chips.iter() {
            let d = root.join(dir);
            std::fs::create_dir_all(&d).expect("hwmon dir");
            std::fs::write(d.join("name"), chip).expect("chip name");
            for &(n, label, input) in temps.iter() {
                std::fs::write(d.join(format!("temp{n}_input")), input).expect("input");
                if let Some(text) = label {
                    std::fs::write(d.join(format!("temp{n}_label")), text).expect("label");
                }
            }
        }
        root
    }

    #[test]
    fn gpu_temps_average_across_gpu_chips_and_fall_back() {
        // This machine's shape: two amdgpu chips each expose «edge» —
        // upstream averages the pair into one GPU figure.
        let root = hwmon_root(
            "gpu-avg",
            &[
                ("hwmon0", "amdgpu", &[(1, Some("edge"), "38000"), (2, Some("junction"), "42000")]),
                ("hwmon1", "amdgpu", &[(1, Some("edge"), "43000")]),
                ("hwmon2", "k10temp", &[(1, Some("Tctl"), "46875")]),
            ],
        );
        let (cpu, gpu) = read_temps(&root);
        assert_eq!(cpu, Some(46.875), "Tctl is the CPU fallback");
        let gpu = gpu.expect("two edge sensors average");
        assert!((gpu - 40.5).abs() < 1e-4, "(38 + 43) / 2, got {gpu}");
        let _ = std::fs::remove_dir_all(&root);

        // «junction»/«mem» only stand in when no primary sensor exists
        // anywhere: one junction-only chip answers the fallback mean.
        let root = hwmon_root(
            "gpu-fallback",
            &[("hwmon0", "amdgpu", &[(1, Some("junction"), "42000"), (2, Some("mem"), "44000")])],
        );
        let (_, gpu) = read_temps(&root);
        assert!((gpu.expect("fallback mean") - 43.0).abs() < 1e-4, "(42 + 44) / 2");
        let _ = std::fs::remove_dir_all(&root);

        // An «edge» anywhere outranks junctions everywhere: 38 wins over
        // the other chip's 42 (the junction never averages in).
        let root = hwmon_root(
            "gpu-primary-wins",
            &[
                ("hwmon0", "amdgpu", &[(1, Some("edge"), "38000")]),
                ("hwmon1", "amdgpu", &[(1, Some("junction"), "42000")]),
            ],
        );
        let (_, gpu) = read_temps(&root);
        assert!((gpu.expect("primary only") - 38.0).abs() < 1e-4);
        let _ = std::fs::remove_dir_all(&root);

        // Indexed «tempN» labels (nouveau style) count as primary, and a
        // non-GPU chip never becomes a GPU reading.
        let root = hwmon_root(
            "gpu-indexed",
            &[
                ("hwmon0", "nouveau", &[(1, Some("temp1"), "55000")]),
                ("hwmon1", "nvme", &[(1, Some("Composite"), "31000")]),
                ("hwmon2", "spd5118", &[(1, None, "43000")]),
            ],
        );
        let (cpu, gpu) = read_temps(&root);
        assert!((gpu.expect("indexed label is primary") - 55.0).abs() < 1e-4);
        assert_eq!(cpu, None, "no CPU chip, no invented temp");
        let _ = std::fs::remove_dir_all(&root);

        // An absent hwmon tree: honest Nones.
        let (cpu, gpu) = read_temps(Path::new("/nonexistent/oh-shell-stats"));
        assert_eq!(cpu, None);
        assert_eq!(gpu, None);
    }

    #[test]
    fn cpu_temp_prefers_package_and_tdie_over_tctl() {
        // coretemp's «Package id 0» is the primary reading even when a
        // k10temp «Tctl» sits beside it (upstream takes the package).
        let root = hwmon_root(
            "cpu-package",
            &[
                ("hwmon0", "coretemp", &[(1, Some("Package id 0"), "50000"), (2, Some("Core 0"), "48000")]),
                ("hwmon1", "k10temp", &[(1, Some("Tctl"), "47000")]),
            ],
        );
        let (cpu, gpu) = read_temps(&root);
        assert_eq!(cpu, Some(50.0), "the package outranks Tctl");
        assert_eq!(gpu, None, "no GPU chip, no invented temp");
        let _ = std::fs::remove_dir_all(&root);

        // «Tdie» is a primary too; a lone «Tctl» is still the fallback.
        let root = hwmon_root(
            "cpu-tdie",
            &[("hwmon0", "k10temp", &[(1, Some("Tdie"), "60000")])],
        );
        assert_eq!(read_temps(&root).0, Some(60.0));
        let _ = std::fs::remove_dir_all(&root);

        let root = hwmon_root(
            "cpu-tctl",
            &[("hwmon0", "k10temp", &[(1, Some("Tctl"), "47000")])],
        );
        assert_eq!(read_temps(&root).0, Some(47.0));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gpu_load_averages_every_readable_card() {
        let root = std::env::temp_dir().join(format!("oh-shell-stats-drm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (name, percent) in [("card0", "20\n"), ("card1", "60\n"), ("renderD128", "")] {
            let dir = root.join(name).join("device");
            std::fs::create_dir_all(&dir).expect("card dir");
            if !percent.is_empty() {
                std::fs::write(dir.join("gpu_busy_percent"), percent).expect("busy");
            }
        }
        let load = read_gpu_load(&root).expect("two cards average");
        assert!((load - 0.40).abs() < 1e-4, "(20 + 60) / 2 / 100, got {load}");
        let _ = std::fs::remove_dir_all(&root);

        // No card exposes the file (or the tree is absent): honest None.
        let root = std::env::temp_dir().join(format!("oh-shell-stats-drm2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("drm root");
        assert_eq!(read_gpu_load(&root), None);
        assert_eq!(read_gpu_load(Path::new("/nonexistent/oh-shell-stats")), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_sampler_stops_when_dropped() {
        // The lifecycle contract the wiring leans on: start, see a
        // sample land, drop, and the thread goes away — a hidden tab
        // leaves no idle CPU behind.
        let sampler = Sampler::start();
        let mut latest = None;
        for _ in 0..40 {
            if let Some(stats) = sampler.latest() {
                latest = Some(stats);
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let stats = latest.expect("the first sample lands within ~1s");
        // Real machine figures — this test runs on the dev machine; the
        // memory figure exists on any normal Linux. CPU load stays None
        // until the second tick, so nothing is asserted for it here.
        assert!(stats.memory_fraction.is_some(), "meminfo exists on linux");
        // The live probe: what this machine actually resolves (print with
        // --nocapture). Everything the machine exposes must be Some — a
        // None here is exactly what the page draws as «—».
        println!(
            "live sample: cpu_temp={:?} gpu_temp={:?} gpu_load={:?} \
             mem={:?}/{:?} disk={:?}/{:?}",
            stats.cpu_temp,
            stats.gpu_temp,
            stats.gpu_load,
            stats.memory_used_gib,
            stats.memory_fraction,
            stats.disk_used_gib,
            stats.disk_fraction,
        );
        assert!(stats.cpu_temp.is_some(), "this machine's k10temp exposes Tctl");
        assert!(stats.gpu_temp.is_some(), "this machine's amdgpu exposes edge");
        assert!(stats.gpu_load.is_some(), "this machine's drm exposes gpu_busy_percent");
        assert!(stats.disk_used_gib.is_some(), "statvfs resolves the root");
        drop(sampler);
        // The named thread joined inside Drop: a second sampler starts
        // cleanly (no leaked worker still writing the old state).
        let sampler2 = Sampler::start();
        drop(sampler2);
    }
}
