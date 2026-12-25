#!/usr/bin/env sh
# F0 spike benchmark: sample a process's RSS, peak RSS and CPU usage.
#
# Usage: benchmark.sh <pid> [duration_seconds]
#
# Metrics read from /proc/<pid> (stat + status); no external dependencies.
set -eu

pid="$1"
duration="${2:-5}"

rss_kb() { awk '/^VmRSS:/ {print $2}' "/proc/$pid/status"; }
peak_kb() { awk '/^VmHWM:/ {print $2}' "/proc/$pid/status"; }
cpu_ticks() { awk '{print $14 + $15}' "/proc/$pid/stat"; }

name="$(tr -d '\0' < "/proc/$pid/cmdline" | cut -c1-60)"
hz="$(getconf CLK_TCK)"
t0="$(cpu_ticks)"
r0="$(rss_kb)"
sleep "$duration"
t1="$(cpu_ticks)"
r1="$(rss_kb)"

cpu_pct="$(awk -v d="$((t1 - t0))" -v s="$duration" -v hz="$hz" 'BEGIN {printf "%.2f", d * 100 / (s * hz)}')"
printf 'process: %s (pid %s)\n' "$name" "$pid"
printf 'duration: %ss  (CLK_TCK=%s)\n' "$duration" "$hz"
printf 'rss: %s kB   peak(VmHWM): %s kB   sampled-twice-delta: %s kB\n' "$r1" "$(peak_kb)" "$((r1 - r0))"
printf 'cpu: %s%%\n' "$cpu_pct"
