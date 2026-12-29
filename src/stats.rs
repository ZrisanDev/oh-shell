//! F17 T6 S8: the Performance tab's system stats — real live samples off
//! the UI thread.
//!
//! The tab the user asked back («aun falta en el dashboard la parte del
//! rendimiento de la pc») shows what the machine actually reports: CPU
//! load from `/proc/stat` deltas, memory from `/proc/meminfo`, the root
//! filesystem's usage from `statvfs(2)`, temperatures from
//! `/sys/class/hwmon` and GPU load from amdgpu's sysfs when present.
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

/// `statvfs("/")` through libc: the root filesystem's used fraction.
/// A failed stat (no root, weird overlay) answers None — the dial draws
/// its dash.
pub fn read_disk_fraction() -> Option<f32> {
    let path = std::ffi::CString::new("/").ok()?;
    let mut vfs: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(path.as_ptr(), &mut vfs) };
    if rc != 0 {
        return None;
    }
    disk_fraction_from(vfs.f_blocks as u64, vfs.f_bavail as u64)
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

/// The CPU and GPU temperatures from `/sys/class/hwmon`: a label wins
/// (CPU: "CPU"/"Package"/"Tdie"/"Tctl"; GPU: "GPU"/"edge"/"junction"),
/// else an unlabeled chip under a cpu/gpu-named directory. First match
/// wins; nothing readable answers None (the dial draws its dash).
pub fn read_temps(sys_class_hwmon: &Path) -> (Option<f32>, Option<f32>) {
    let Ok(entries) = std::fs::read_dir(sys_class_hwmon) else {
        return (None, None);
    };
    let mut dirs: Vec<_> = entries.flatten().collect();
    dirs.sort_by_key(|entry| entry.file_name());
    let mut cpu = None;
    let mut gpu = None;
    for entry in dirs {
        let dir_name = entry.file_name().to_string_lossy().to_lowercase();
        let dir_hint = if dir_name.contains("gpu") || dir_name.contains("amdgpu") {
            Some("gpu")
        } else if dir_name.contains("cpu") || dir_name.contains("coretemp") || dir_name.contains("k10temp") {
            Some("cpu")
        } else {
            None
        };
        for temp in read_hwmon_dir(&entry.path()) {
            let label = temp.label.to_lowercase();
            let label_hint = if label.contains("gpu") || label.contains("edge") || label.contains("junction") {
                Some("gpu")
            } else if label.contains("cpu") || label.contains("package") || label.contains("tdie") || label.contains("tctl") {
                Some("cpu")
            } else {
                None
            };
            let hint = label_hint.or(dir_hint);
            match hint {
                Some("cpu") if cpu.is_none() => cpu = Some(temp.celsius),
                Some("gpu") if gpu.is_none() => gpu = Some(temp.celsius),
                _ => {}
            }
        }
    }
    (cpu, gpu)
}

/// amdgpu's busy percent: the first `card*/device/gpu_busy_percent`
/// under `/sys/class/drm`. Absent hardware answers None.
pub fn read_gpu_load(sys_class_drm: &Path) -> Option<f32> {
    let Ok(entries) = std::fs::read_dir(sys_class_drm) else {
        return None;
    };
    let mut cards: Vec<_> = entries.flatten().collect();
    cards.sort_by_key(|entry| entry.file_name());
    for card in cards {
        let busy = card.path().join("device").join("gpu_busy_percent");
        if let Ok(contents) = std::fs::read_to_string(busy) {
            if let Some(load) = parse_gpu_busy(&contents) {
                return Some(load);
            }
        }
    }
    None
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
    let disk_fraction = read_disk_fraction();
    SystemStats {
        cpu_load: None,
        cpu_temp,
        gpu_temp,
        gpu_load,
        memory_used_gib,
        memory_fraction,
        disk_fraction,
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
    fn gpu_busy_is_a_plain_percent() {
        assert_eq!(parse_gpu_busy("42\n"), Some(0.42));
        assert_eq!(parse_gpu_busy("0"), Some(0.0));
        assert_eq!(parse_gpu_busy("100"), Some(1.0));
        assert_eq!(parse_gpu_busy("101"), None, "out of range is not a load");
        assert_eq!(parse_gpu_busy("n/a"), None);
    }

    fn hwmon_fixture(name: &str, label: Option<(&str, &str)>, input: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "oh-shell-stats-test-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("hwmon dir");
        if let Some((temp_name, label_text)) = label {
            std::fs::write(dir.join(format!("temp{temp_name}_input")), input).expect("input");
            std::fs::write(dir.join(format!("temp{temp_name}_label")), label_text).expect("label");
        } else {
            std::fs::write(dir.join("temp1_input"), input).expect("input");
        }
        dir
    }

    #[test]
    fn hwmon_labels_route_cpu_and_gpu_temperatures() {
        // A labeled CPU package and a labeled GPU edge: both found.
        let cpu_dir = hwmon_fixture("cpu", Some(("1", "Package id 0")), "55000");
        let gpu_dir = hwmon_fixture("gpu", Some(("1", "edge")), "62000");
        let root = std::env::temp_dir().join(format!("oh-shell-stats-test-root-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("root");
        std::fs::rename(&cpu_dir, root.join("hwmon0")).expect("move cpu");
        std::fs::rename(&gpu_dir, root.join("hwmon1")).expect("move gpu");
        let (cpu, gpu) = read_temps(&root);
        assert_eq!(cpu, Some(55.0), "the Package label is the CPU temp");
        assert_eq!(gpu, Some(62.0), "the edge label is the GPU temp");
        let _ = std::fs::remove_dir_all(&root);

        // Unlabeled chips under k10temp/coretemp still answer the CPU.
        let k10 = hwmon_fixture("k10", None, "48000");
        let root2 =
            std::env::temp_dir().join(format!("oh-shell-stats-test-root2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root2);
        std::fs::create_dir_all(&root2).expect("root2");
        std::fs::rename(&k10, root2.join("k10temp")).expect("move k10");
        let (cpu, gpu) = read_temps(&root2);
        assert_eq!(cpu, Some(48.0), "the k10temp directory names the CPU");
        assert_eq!(gpu, None, "no GPU chip, no invented temp");
        let _ = std::fs::remove_dir_all(&root2);

        // An absent hwmon tree: honest Nones.
        let (cpu, gpu) = read_temps(Path::new("/nonexistent/oh-shell-stats"));
        assert_eq!(cpu, None);
        assert_eq!(gpu, None);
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
        drop(sampler);
        // The named thread joined inside Drop: a second sampler starts
        // cleanly (no leaked worker still writing the old state).
        let sampler2 = Sampler::start();
        drop(sampler2);
    }
}
