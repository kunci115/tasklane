//! Is there room on this host for another heavy run? A development run needs a sandbox of its own
//! (memory), a checkout (disk) and a build. When the host is short, the run waits and is asked again
//! later; it never fails for it. The numbers come from the operator (`TASKLANE_MIN_FREE_MEM_MB`,
//! `TASKLANE_MIN_FREE_DISK_GB`); zero turns a check off.
//!
//! A host that cannot report memory must not read as room: with a minimum set, an unreadable host
//! holds the run and says so. That is the whole point of the brake.

use crate::ctx::Config;
use crate::gc::{DiskState, GcMode};

/// `MemAvailable` from the text of `/proc/meminfo`, in MB (Linux parser).
// Used by the Linux `mem_available` and its test; without a Linux target here
// the compiler cannot see either, so silence it off Linux rather than dropping
// the parser the Linux build needs.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn mem_available_mb(meminfo: &str) -> Option<u64> {
    let kb: u64 = meminfo
        .lines()
        .find_map(|l| l.strip_prefix("MemAvailable:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    Some(kb / 1024)
}

/// Available memory in MB, or `None` when this host cannot report it.
#[cfg(target_os = "linux")]
fn mem_available() -> Option<u64> {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|t| mem_available_mb(&t))
}

#[cfg(target_os = "macos")]
fn mem_available() -> Option<u64> {
    let out = |cmd: &str| -> Option<u64> {
        let o = std::process::Command::new(cmd).output().ok()?;
        if !o.status.success() {
            return None;
        }
        std::str::from_utf8(&o.stdout)
            .ok()?
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    };
    let vm_out = std::process::Command::new("vm_stat").output().ok()?;
    if !vm_out.status.success() {
        return None;
    }
    let vm = String::from_utf8_lossy(&vm_out.stdout);
    // "Pages free:       1234." -- the trailing dot is part of the line, not the number.
    let pages = |label: &str| -> Option<u64> {
        vm.lines()
            .find_map(|l| l.strip_prefix(label))?
            .split_whitespace()
            .next()?
            .trim_end_matches('.')
            .parse()
            .ok()
    };
    let total = out("sysctl -n hw.memsize")?;
    let page_kb = out("sysctl -n hw.pagesize")?;
    let wired = pages("Pages wired down")?;
    let active = pages("Pages active")?;
    let swap = pages("Swap occupied")?;
    Some(macos_available_mb(total, page_kb, wired, active, swap))
}

/// Available memory in MB given the total, page size and used page counts.
/// Used pages are wired, active and swap held; the rest is available. This errs
/// toward less room, which is the safe side for an admission brake.
#[cfg(target_os = "macos")]
fn macos_available_mb(total: u64, page_kb: u64, wired: u64, active: u64, swap: u64) -> u64 {
    let used = wired.saturating_add(active).saturating_add(swap);
    total.saturating_sub(used.saturating_mul(page_kb)) / 1024
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn mem_available() -> Option<u64> {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|t| mem_available_mb(&t))
}

/// The available space in GB from the output of `df -Pk <dir>` (the fourth column of the last line).
fn disk_available_gb(df: &str) -> Option<u64> {
    let kb: u64 = df.lines().last()?.split_whitespace().nth(3)?.parse().ok()?;
    Some(kb / 1024 / 1024)
}

/// Why no new heavy run should start now, or `None` when there is room.
pub(crate) fn shortfall(cfg: &Config) -> Option<String> {
    if cfg.min_free_mem_mb > 0 {
        let Some(mb) = mem_available() else {
            return Some(format!(
                "free memory cannot be read on this host (needs {})",
                cfg.min_free_mem_mb
            ));
        };
        if mb < cfg.min_free_mem_mb {
            return Some(format!(
                "only {mb} MB of memory is available (needs {})",
                cfg.min_free_mem_mb
            ));
        }
    }
    if cfg.min_free_disk_gb > 0 {
        let out = std::process::Command::new("df")
            .arg("-Pk")
            .arg(&cfg.data_dir)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
        if let Some(gb) = out.as_deref().and_then(disk_available_gb) {
            if gb < cfg.min_free_disk_gb {
                return Some(format!(
                    "only {gb} GB of disk is free (needs {})",
                    cfg.min_free_disk_gb
                ));
            }
        }
    }
    // The cleaner's hard watermark holds new runs too, before the old fixed floor is reached. The state is
    // remembered with a margin (hysteresis), so runs do not start and stop around the line.
    if cfg.gc.mode != GcMode::Off {
        let path = cfg
            .gc
            .df_path
            .clone()
            .unwrap_or_else(|| cfg.data_dir.clone());
        if let Some(free) = crate::gc::disk::free_bytes_blocking(&path) {
            let state = cfg.gc.live.observe(free, &cfg.gc.marks);
            if state >= DiskState::Hard {
                return Some(format!(
                    "only {} GB of disk is free, which is the {} watermark (runs wait until {} GB are free)",
                    free / 1_000_000_000,
                    state.as_str(),
                    (cfg.gc.marks.hard + cfg.gc.marks.hysteresis) / 1_000_000_000
                ));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_os = "linux")]
    fn reads_the_available_memory_and_disk() {
        let meminfo = "MemTotal:       61262848 kB\nMemFree:        21292032 kB\nMemAvailable:   54534144 kB\n";
        assert_eq!(mem_available_mb(meminfo), Some(53256));
        assert_eq!(mem_available_mb("MemTotal: 1 kB\n"), None);
        let df = "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/mapper/x 512000000 405000000 81920000 84% /\n";
        assert_eq!(disk_available_gb(df), Some(78));
        assert_eq!(disk_available_gb("nonsense"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_meminfo_parser_reads_the_available_line() {
        assert_eq!(
            mem_available_mb("MemTotal: 61262848 kB\nMemAvailable:   54534144 kB\n"),
            Some(53256)
        );
        assert_eq!(mem_available_mb("MemTotal: 1 kB\n"), None);
        assert_eq!(mem_available_mb("MemAvailable:   0 kB\n"), Some(0));
    }

    #[test]
    fn macos_available_subtracts_wired_active_and_swap() {
        // 16 GiB machine, 4 KiB pages, 1 GiB wired + 512 MiB active -> 14.5 GiB free.
        let mb = macos_available_mb(
            16 * 1024 * 1024 * 1024,
            4096,
            (1024 * 1024 * 1024) / 4096,
            (512 * 1024 * 1024) / 4096,
            0,
        );
        assert_eq!(mb, 16 * 1024 * 1024 - 1024 * 1024 - 512 * 1024);
        // Saturating: an impossible used total still yields zero, not a panic.
        assert_eq!(macos_available_mb(1024, 4096, 1024 * 1024, 0, 0), 0);
    }

    #[test]
    fn a_host_with_no_limits_always_has_room_and_an_impossible_limit_never_does() {
        let mut cfg = Config::new("t", std::env::temp_dir());
        // Without a limit the brake does not need a readable host; with one,
        // a host that cannot report its memory is not room.
        assert_eq!(shortfall(&cfg), None);
        cfg.min_free_mem_mb = u64::MAX;
        let why = shortfall(&cfg).expect("an impossible memory limit must not look like room");
        assert!(why.contains("memory"), "{why}");
        cfg.min_free_mem_mb = 0;
        cfg.min_free_disk_gb = u64::MAX;
        assert!(shortfall(&cfg).unwrap().contains("disk"));
    }

    #[test]
    fn the_cleaners_hard_watermark_holds_runs_and_off_does_not() {
        use crate::gc::Marks;
        let mut cfg = Config::new("t", std::env::temp_dir());
        // every disk is "below" a hard mark of u64::MAX
        cfg.gc.marks = Marks {
            soft: u64::MAX,
            hard: u64::MAX,
            critical: 0,
            hysteresis: 0,
        };
        assert_eq!(shortfall(&cfg), None, "off by default");
        cfg.gc.mode = GcMode::Dry;
        assert!(shortfall(&cfg).unwrap().contains("hard watermark"));
        assert_eq!(cfg.gc.live.state(), DiskState::Hard);
        // a disk with room is not held
        cfg.gc.marks = Marks {
            soft: 2,
            hard: 1,
            critical: 0,
            hysteresis: 0,
        };
        cfg.gc.live = Default::default();
        assert_eq!(shortfall(&cfg), None);
    }
}
