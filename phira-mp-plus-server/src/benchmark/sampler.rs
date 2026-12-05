//! 进程内 CPU / 内存采样（Linux /proc）。
//!
//! `CpuSampler` 用两次 `/proc/self/stat` 的 utime/stime 差值计算窗口内 CPU
//! 使用率（相对整机 0-100）。`read_rss_bytes` 读 `/proc/self/statm` 的常驻页数。

use std::time::Instant;

/// Linux USER_HZ（多数内核 100）。
const CLK_TCK: f64 = 100.0;

/// 读取进程累计用户态 / 内核态时钟 tick（utime/stime）。
///
/// `/proc/self/stat` 中 comm 可能含空格/括号，不能按空白切分；先找最后一个
/// `)`，其后的字段从 field 3（state）开始：utime=field14 → rest[11]，stime=field15 → rest[12]。
fn read_proc_stat_ticks() -> Option<(u64, u64)> {
    let content = std::fs::read_to_string("/proc/self/stat").ok()?;
    let close = content.rfind(')')?;
    let rest = content[close + 1..].trim();
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some((utime, stime))
}

/// 当前进程常驻内存（RSS，字节）。
/// Page size reported by the OS. The previous hardcoded 4096 under-reported
/// RSS on 16K/64K-page kernels (arm64), so a memory-driven ramp could run far
/// past its threshold.
#[cfg(unix)]
fn page_size_bytes() -> u64 {
    // SAFETY: sysconf is thread-safe and takes no pointers.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if size > 0 {
        size as u64
    } else {
        4096
    }
}

#[cfg(not(unix))]
fn page_size_bytes() -> u64 {
    4096
}

/// Whether this platform exposes `/proc` RSS sampling. Non-Linux builds report
/// `false` so the harness can disable memory-based ramp protection instead of
/// silently treating RSS as 0.
pub const fn rss_sampling_supported() -> bool {
    cfg!(target_os = "linux")
}

pub fn read_rss_bytes() -> u64 {
    let Ok(content) = std::fs::read_to_string("/proc/self/statm") else {
        return 0;
    };
    // 格式: size resident shared text lib data dt；resident 以页为单位。
    let mut parts = content.split_whitespace();
    parts.next(); // size
    parts
        .next()
        .and_then(|v| v.parse::<u64>().ok())
        .map(|pages| pages.saturating_mul(page_size_bytes()))
        .unwrap_or(0)
}

/// 窗口差分 CPU 采样器。
pub struct CpuSampler {
    last_ticks: (u64, u64),
    last_at: Instant,
    last_pct: f64,
}

impl CpuSampler {
    pub fn new() -> Self {
        Self {
            last_ticks: read_proc_stat_ticks().unwrap_or((0, 0)),
            last_at: Instant::now(),
            last_pct: 0.0,
        }
    }

    /// 返回自上次采样以来的整体 CPU 使用率（0-100，100 = 所有逻辑核打满）。
    pub fn sample_pct(&mut self) -> f64 {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_at);
        // A failed /proc read must not be treated as "zero ticks since the
        // last successful read": updating last_ticks to (0,0) on failure made
        // the next successful sample count the whole process lifetime as one
        // window and report a fake 100% spike.
        let Some(ticks) = read_proc_stat_ticks() else {
            return self.last_pct;
        };
        self.last_at = now;
        let dt_user = ticks.0.saturating_sub(self.last_ticks.0);
        let dt_sys = ticks.1.saturating_sub(self.last_ticks.1);
        self.last_ticks = ticks;

        let elapsed_secs = elapsed.as_secs_f64();
        if elapsed_secs <= 0.0 {
            return self.last_pct;
        }
        // 单核口径的占用（可 >100）；除以核数得到相对整机的 0-100 使用率。
        let single_core_pct = (dt_user + dt_sys) as f64 / (elapsed_secs * CLK_TCK) * 100.0;
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1) as f64;
        self.last_pct = (single_core_pct / cores).clamp(0.0, 100.0);
        self.last_pct
    }
}

impl Default for CpuSampler {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::page_size_bytes;
    #[cfg(target_os = "linux")]
    use super::{read_rss_bytes, rss_sampling_supported};

    #[test]
    fn page_size_is_plausible() {
        let size = page_size_bytes();
        assert!(size >= 4096, "page size {size} is too small");
        assert!(
            size.is_power_of_two(),
            "page size {size} should be a power of two"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rss_is_positive_on_linux() {
        assert!(rss_sampling_supported());
        assert!(read_rss_bytes() > 0, "RSS should be readable on Linux");
    }
}
