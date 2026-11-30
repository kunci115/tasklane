//! Is there room on this host for another heavy run? A development run needs a sandbox of its own
//! (memory), a checkout (disk) and a build. When the host is short, the run waits and is asked again
//! later; it never fails for it. The numbers come from the operator (`TASKLANE_MIN_FREE_MEM_MB`,
//! `TASKLANE_MIN_FREE_DISK_GB`); zero turns a check off, and a figure that cannot be read counts as room.

use crate::ctx::Config;
use crate::gc::{DiskState, GcMode};

/// `MemAvailable` from the text of `/proc/meminfo`, in MB.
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

/// The available space in GB from the output of `df -Pk <dir>` (the fourth column of the last line).
fn disk_available_gb(df: &str) -> Option<u64> {
    let kb: u64 = df.lines().last()?.split_whitespace().nth(3)?.parse().ok()?;
    Some(kb / 1024 / 1024)
}

/// Why no new heavy run should start now, or `None` when there is room.
pub(crate) fn shortfall(cfg: &Config) -> Option<String> {
    if cfg.min_free_mem_mb > 0 {
        if let Some(mb) = std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|t| mem_available_mb(&t))
        {
            if mb < cfg.min_free_mem_mb {
                return Some(format!(
                    "only {mb} MB of memory is available (needs {})",
                    cfg.min_free_mem_mb
                ));
            }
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
    fn reads_the_available_memory_and_disk() {
        let meminfo = "MemTotal:       61262848 kB\nMemFree:        21292032 kB\nMemAvailable:   54534144 kB\n";
        assert_eq!(mem_available_mb(meminfo), Some(53256));
        assert_eq!(mem_available_mb("MemTotal: 1 kB\n"), None);
        let df = "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/mapper/x 512000000 405000000 81920000 84% /\n";
        assert_eq!(disk_available_gb(df), Some(78));
        assert_eq!(disk_available_gb("nonsense"), None);
    }

    #[test]
    fn a_host_with_no_limits_always_has_room_and_an_impossible_limit_never_does() {
        let mut cfg = Config::new("t", std::env::temp_dir());
        assert_eq!(shortfall(&cfg), None);
        cfg.min_free_mem_mb = u64::MAX;
        assert!(shortfall(&cfg).unwrap().contains("memory"));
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
