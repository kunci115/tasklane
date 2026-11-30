//! Is there room on this host for another heavy run? A development run needs a sandbox of its own
//! (memory), a checkout (disk) and a build. When the host is short, the run waits and is asked again
//! later; it never fails for it. The numbers come from the operator (`TASKLANE_MIN_FREE_MEM_MB`,
//! `TASKLANE_MIN_FREE_DISK_GB`); zero turns a check off, and a figure that cannot be read counts as room.

use crate::ctx::Config;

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
}
