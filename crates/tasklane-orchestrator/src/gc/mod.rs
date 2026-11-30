//! The disk cleaner: what takes space in Docker, what may go, and the pass that removes it.
//! Design: docs/design/08-restart-and-disk.md, part B.

pub mod docker;

pub use docker::{
    AnyDocker, BuildCache, CliDocker, ContainerRef, DockerApi, DockerError, FakeDocker, ImageRow,
    Inventory, VolumeRow,
};
pub mod planner;

pub use planner::{
    glob_match, image_matches, plan, Class, Item, Plan, Policy, Protected, Report, Scope,
};
pub mod disk;
pub mod executor;
pub mod level;
pub mod ops;

pub use executor::{run_pass, GcError, PassOpts, PassOutcome, PassResult, LOCK_KEY};

pub mod service;
pub mod status;
pub mod watermark;

pub use status::{DiskStatus, ItemInfo, OpenCleanup, RunInfo};
pub use watermark::{DiskState, Live, Marks};

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// `TASKLANE_GC`: off does nothing, dry plans and stores the plan, on also deletes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GcMode {
    Off,
    Dry,
    On,
}

impl GcMode {
    pub fn as_str(self) -> &'static str {
        match self {
            GcMode::Off => "off",
            GcMode::Dry => "dry",
            GcMode::On => "on",
        }
    }
}

/// Everything the cleaner is set up with. Built from the environment by `from_vars`.
#[derive(Debug, Clone)]
pub struct GcConfig {
    pub mode: GcMode,
    pub policy: Policy,
    pub marks: Marks,
    /// How often free space is looked at (a `df`, nothing more).
    pub check_every: Duration,
    /// How often a pass runs when nothing made it run sooner.
    pub pass_every: Duration,
    /// Let the daemon settle this long before the first look.
    pub first_after: Duration,
    /// Wait after each delete.
    pub pause: Duration,
    /// The filesystem whose free space counts (default: the data directory).
    pub df_path: Option<PathBuf>,
    pub docker: AnyDocker,
    /// The last state and free space seen.
    pub live: Arc<Live>,
    /// `TASKLANE_OPS_REPO` (`owner/repo`): a plan with anything to delete becomes an issue there and waits
    /// for the approval its level asks for. `None` (the default): the pass deletes by policy on its own.
    pub ops_repo: Option<String>,
    /// `TASKLANE_GC_AUTO_GB`: the most a plan may free and still be level 1 (no approval needed).
    pub auto_bytes: u64,
}

impl Default for GcConfig {
    /// Off: code that builds a `Config` by hand (tests, embedders) never starts a cleaner by accident.
    fn default() -> Self {
        GcConfig {
            mode: GcMode::Off,
            policy: Policy::default(),
            marks: Marks::from_gb(100, 50, 20, 10),
            check_every: Duration::from_secs(300),
            pass_every: Duration::from_secs(3600),
            first_after: Duration::from_secs(60),
            pause: Duration::from_millis(500),
            df_path: None,
            docker: AnyDocker::default(),
            live: Arc::new(Live::default()),
            ops_repo: None,
            auto_bytes: 20 * 1_000_000_000,
        }
    }
}

fn list(v: Option<&String>) -> Vec<String> {
    v.map(|s| {
        s.split(',')
            .map(|x| x.trim().to_string())
            .filter(|x| !x.is_empty())
            .collect()
    })
    .unwrap_or_default()
}

fn number(vars: &HashMap<String, String>, k: &str, default: u64) -> Result<u64, String> {
    match vars.get(k).map(|v| v.trim()).filter(|v| !v.is_empty()) {
        None => Ok(default),
        Some(v) => v
            .parse()
            .map_err(|_| format!("{k}: {v:?} is not a whole number")),
    }
}

/// `TASKLANE_OPS_REPO`: empty or unset means none; otherwise it must look like `owner/repo`.
fn ops_repo(vars: &HashMap<String, String>) -> Result<Option<String>, String> {
    let Some(v) = vars
        .get("TASKLANE_OPS_REPO")
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
    else {
        return Ok(None);
    };
    let ok = |p: &str| {
        !p.is_empty()
            && p.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    match v.split_once('/') {
        Some((owner, repo)) if ok(owner) && ok(repo) => Ok(Some(v.to_string())),
        _ => Err(format!("TASKLANE_OPS_REPO: {v:?} is not owner/repo")),
    }
}

impl GcConfig {
    /// Read the settings (names in docs/operations.md). Unset means the default; `TASKLANE_GC` defaults to `dry`.
    pub fn from_vars(vars: &HashMap<String, String>) -> Result<GcConfig, String> {
        let mode = match vars
            .get("TASKLANE_GC")
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref()
        {
            None | Some("") | Some("dry") => GcMode::Dry,
            Some("off") => GcMode::Off,
            Some("on") => GcMode::On,
            Some(other) => return Err(format!("TASKLANE_GC: {other:?} is not off, dry or on")),
        };
        let d = GcConfig::default();
        let gb = 1_000_000_000;
        let mut policy = Policy {
            keep_tags: number(vars, "TASKLANE_GC_KEEP_TAGS", d.policy.keep_tags as u64)? as usize,
            min_age_days: number(vars, "TASKLANE_GC_MIN_AGE_DAYS", d.policy.min_age_days)?,
            cache_cap_bytes: number(
                vars,
                "TASKLANE_GC_CACHE_CAP_GB",
                d.policy.cache_cap_bytes / gb,
            )? * gb,
            cache_until_hours: number(
                vars,
                "TASKLANE_GC_CACHE_UNTIL_HOURS",
                d.policy.cache_until_hours,
            )?,
            volume_min_age_days: number(
                vars,
                "TASKLANE_GC_VOLUME_MIN_AGE_DAYS",
                d.policy.volume_min_age_days,
            )?,
            volume_patterns: list(vars.get("TASKLANE_GC_VOLUME_PATTERNS")),
            leftover_volume_hours: number(
                vars,
                "TASKLANE_GC_LEFTOVER_VOLUME_HOURS",
                d.policy.leftover_volume_hours,
            )?,
            protect: list(vars.get("TASKLANE_GC_PROTECT")),
        };
        if policy.keep_tags == 0 {
            return Err("TASKLANE_GC_KEEP_TAGS must be at least 1".into());
        }
        // the image the agent sandbox starts from is the orchestrator's own and never goes
        if let Some(img) = vars
            .get("TASKLANE_SANDBOX_IMAGE")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            policy.protect.push(img.to_string());
        }
        let marks = Marks::from_gb(
            number(vars, "TASKLANE_GC_SOFT_GB", 100)?,
            number(vars, "TASKLANE_GC_HARD_GB", 50)?,
            number(vars, "TASKLANE_GC_CRITICAL_GB", 20)?,
            number(vars, "TASKLANE_GC_HYSTERESIS_GB", 10)?,
        );
        if !(marks.soft > marks.hard && marks.hard > marks.critical) {
            return Err("the watermarks must satisfy TASKLANE_GC_SOFT_GB > TASKLANE_GC_HARD_GB > TASKLANE_GC_CRITICAL_GB".into());
        }
        Ok(GcConfig {
            mode,
            policy,
            marks,
            check_every: Duration::from_secs(number(vars, "TASKLANE_GC_CHECK_SECS", 300)?.max(5)),
            pass_every: Duration::from_secs(number(vars, "TASKLANE_GC_EVERY_SECS", 3600)?.max(60)),
            first_after: d.first_after,
            pause: Duration::from_millis(number(vars, "TASKLANE_GC_PAUSE_MS", 500)?),
            df_path: vars
                .get("TASKLANE_GC_DF_PATH")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from),
            docker: AnyDocker::default(),
            live: d.live,
            ops_repo: ops_repo(vars)?,
            auto_bytes: number(vars, "TASKLANE_GC_AUTO_GB", d.auto_bytes / gb)? * gb,
        })
    }
}

#[cfg(test)]
mod config_tests {
    use super::*;

    fn vars(kv: &[(&str, &str)]) -> HashMap<String, String> {
        kv.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn the_default_is_dry_with_the_documented_numbers() {
        let c = GcConfig::from_vars(&vars(&[])).unwrap();
        assert_eq!(c.mode, GcMode::Dry);
        assert_eq!(c.policy.keep_tags, 5);
        assert_eq!(c.policy.min_age_days, 7);
        assert_eq!(c.policy.cache_cap_bytes, 30_000_000_000);
        assert_eq!(c.policy.cache_until_hours, 168);
        assert!(c.policy.volume_patterns.is_empty());
        assert_eq!(
            c.policy.leftover_volume_hours, 0,
            "leftovers are off by default"
        );
        assert_eq!(c.marks, Marks::from_gb(100, 50, 20, 10));
        assert_eq!(GcConfig::default().mode, GcMode::Off);
    }

    #[test]
    fn reads_the_settings_and_protects_the_sandbox_image() {
        let c = GcConfig::from_vars(&vars(&[
            ("TASKLANE_GC", "on"),
            ("TASKLANE_GC_PROTECT", "ghcr.io/o/app:prod*, base "),
            ("TASKLANE_GC_VOLUME_PATTERNS", "*_db-data"),
            ("TASKLANE_SANDBOX_IMAGE", "tasklane-sandbox:1"),
            ("TASKLANE_GC_KEEP_TAGS", "3"),
            ("TASKLANE_GC_LEFTOVER_VOLUME_HOURS", "24"),
        ]))
        .unwrap();
        assert_eq!(c.policy.leftover_volume_hours, 24);
        assert_eq!(c.mode, GcMode::On);
        assert_eq!(
            c.policy.protect,
            vec!["ghcr.io/o/app:prod*", "base", "tasklane-sandbox:1"]
        );
        assert_eq!(c.policy.volume_patterns, vec!["*_db-data"]);
        assert_eq!(c.policy.keep_tags, 3);
    }

    #[test]
    fn the_ops_repository_is_off_unless_set_and_must_be_owner_slash_repo() {
        let c = GcConfig::from_vars(&vars(&[])).unwrap();
        assert_eq!(c.ops_repo, None);
        assert_eq!(c.auto_bytes, 20_000_000_000);
        let c = GcConfig::from_vars(&vars(&[("TASKLANE_OPS_REPO", "  ")])).unwrap();
        assert_eq!(c.ops_repo, None);
        let c = GcConfig::from_vars(&vars(&[
            ("TASKLANE_OPS_REPO", "acme/ops.repo"),
            ("TASKLANE_GC_AUTO_GB", "5"),
        ]))
        .unwrap();
        assert_eq!(c.ops_repo.as_deref(), Some("acme/ops.repo"));
        assert_eq!(c.auto_bytes, 5_000_000_000);
        for bad in ["ops", "a/b/c", "/b", "a/", "a b/c"] {
            assert!(
                GcConfig::from_vars(&vars(&[("TASKLANE_OPS_REPO", bad)])).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn rejects_nonsense() {
        assert!(GcConfig::from_vars(&vars(&[("TASKLANE_GC", "maybe")])).is_err());
        assert!(GcConfig::from_vars(&vars(&[("TASKLANE_GC_KEEP_TAGS", "0")])).is_err());
        assert!(GcConfig::from_vars(&vars(&[("TASKLANE_GC_HARD_GB", "150")])).is_err());
        assert!(GcConfig::from_vars(&vars(&[("TASKLANE_GC_SOFT_GB", "lots")])).is_err());
    }
}
