//! Free space of the filesystem a path lives on, read with `df -Pk` (no library, same as the brake).

use std::path::Path;

/// Available bytes from the output of `df -Pk <dir>` (the fourth column of the last line, in KiB).
pub fn parse_df_free(df: &str) -> Option<u64> {
    let kb: u64 = df.lines().last()?.split_whitespace().nth(3)?.parse().ok()?;
    kb.checked_mul(1024)
}

pub async fn free_bytes(path: &Path) -> Option<u64> {
    let out = tokio::process::Command::new("df")
        .arg("-Pk")
        .arg(path)
        .output()
        .await
        .ok()
        .filter(|o| o.status.success())?;
    parse_df_free(&String::from_utf8_lossy(&out.stdout))
}

/// The same, for code that is not async (the admission brake).
pub fn free_bytes_blocking(path: &Path) -> Option<u64> {
    let out = std::process::Command::new("df")
        .arg("-Pk")
        .arg(path)
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    parse_df_free(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_free_bytes_from_df() {
        let df = "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/mapper/x 511783360 419541060 66171672 87% /\n";
        assert_eq!(parse_df_free(df), Some(66_171_672 * 1024));
        assert_eq!(parse_df_free("nonsense"), None);
    }
}
