//! How risky a cleanup plan is, and what identifies it for an approval. Pure functions, no I/O.
//! Design: docs/design/08-restart-and-disk.md, part D.

use sha2::{Digest, Sha256};
use tasklane_core::Level;

use super::planner::{Class, Item, Policy, Protected};

const GB: u64 = 1_000_000_000;

/// A plan above this many bytes needs the owner.
pub const BIG_BYTES: u64 = 100 * GB;

/// One planned item as the level rules see it. `class` is the stored text, so a value the cleaner does not
/// know ("something outside policy") can be told apart from the three it does.
#[derive(Debug, Clone)]
pub struct Line<'a> {
    pub class: &'a str,
    pub reference: &'a str,
    pub tags: &'a [String],
    pub bytes: u64,
}

impl<'a> Line<'a> {
    pub fn of(item: &'a Item) -> Line<'a> {
        Line {
            class: item.class.as_str(),
            reference: &item.reference,
            tags: &item.tags,
            bytes: item.bytes,
        }
    }
}

/// Rebuildable classes: what can be made again from source (images, build cache). Volumes may hold data.
pub fn rebuildable(class: &str) -> bool {
    class == Class::Image.as_str() || class == Class::BuildCache.as_str()
}

/// The 64-hex name Docker gives a volume nobody named. Cost: O(1).
fn anonymous_name(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A volume the cleaner takes without a person: an anonymous one, when the owner switched leftovers on
/// (`Policy::leftover_volume_hours` above 0). Nobody named it, so nobody chose to keep it; any other volume may hold data
/// and goes through an approval. Cost: O(1).
fn routine_leftover(name: &str, policy: &Policy) -> bool {
    policy.leftover_volume_hours > 0 && anonymous_name(name)
}

/// Why an item must not be in an automatic plan at all, if so: a class the cleaner does not know, a volume
/// whose name is no longer on the throw-away list, or a name the owner has protected since the plan was made.
pub fn outside_policy(line: &Line, policy: &Policy) -> Option<String> {
    let protect = Protected {
        globs: policy.protect.clone(),
        ..Default::default()
    };
    let known = [Class::Image, Class::BuildCache, Class::Volume]
        .iter()
        .any(|c| c.as_str() == line.class);
    if !known {
        return Some(format!(
            "class {:?} is not one the cleaner handles",
            line.class
        ));
    }
    if line.class == Class::Volume.as_str() {
        let anonymous = anonymous_name(line.reference);
        if !anonymous
            && !policy
                .volume_patterns
                .iter()
                .any(|p| super::planner::glob_match(p, line.reference))
        {
            return Some(format!(
                "volume {} is not on the throw-away list",
                line.reference
            ));
        }
        return protect.volume(line.reference);
    }
    if line.class == Class::Image.as_str() {
        return protect.image("", line.tags);
    }
    None
}

/// The level of a plan. L1: only rebuildable classes (and routine leftover volumes, when they are switched on) and no more
/// than `budget` bytes, so no approval is needed. L2: any other volume, or more than `budget`. L3: more than 100 GB, or any item outside policy.
/// Returns the level and the reasons, in words for the issue.
pub fn level_for(lines: &[Line], budget: u64, policy: &Policy) -> (Level, Vec<String>) {
    let mut level = Level::L1;
    let mut why = vec![];
    let total: u64 = lines.iter().map(|l| l.bytes).sum();
    let mut raise = |to: Level, reason: String| {
        level = level.max(to);
        why.push(reason);
    };
    if let Some((l, reason)) = lines
        .iter()
        .find_map(|l| outside_policy(l, policy).map(|r| (l, r)))
    {
        raise(
            Level::L3,
            format!("an item is outside policy: {} ({reason})", l.reference),
        );
    }
    if total > BIG_BYTES {
        raise(
            Level::L3,
            format!("the plan frees up to {} (over 100 GB)", gb(total)),
        );
    }
    let volumes = lines
        .iter()
        .filter(|l| l.class == Class::Volume.as_str() && !routine_leftover(l.reference, policy))
        .count();
    if volumes > 0 {
        raise(Level::L2, format!("the plan holds {volumes} volume(s)"));
    }
    if total > budget {
        raise(
            Level::L2,
            format!(
                "the plan frees up to {}, over the {} that may run without a person",
                gb(total),
                gb(budget)
            ),
        );
    }
    (level, why)
}

/// `12.3 GB`: decimal gigabytes, like the console.
pub fn gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / GB as f64)
}

/// What an approval is bound to: the items in order, with everything the executor acts on, and the cache
/// prune age. The status of an item is not part of it (a run that was half done keeps its hash), but any
/// added, removed, reordered or changed item is.
pub fn plan_hash(until_hours: u64, items: &[Item]) -> String {
    let mut h = Sha256::new();
    h.update(format!("tasklane-gc-plan v1\nuntil_hours={until_hours}\n"));
    for it in items {
        let mut tags = it.tags.clone();
        tags.sort();
        h.update(format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            it.class.as_str(),
            it.reference,
            it.bytes,
            it.keep_bytes,
            it.image_id,
            tags.join(","),
            it.reason
        ));
    }
    format!("{:x}", h.finalize())
}

/// `YYYY-MM-DD` of a time in seconds since the epoch (UTC).
pub fn date_of(secs: i64) -> String {
    let z = secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line<'a>(class: &'a str, reference: &'a str, bytes: u64) -> Line<'a> {
        Line {
            class,
            reference,
            tags: &[],
            bytes,
        }
    }

    fn policy() -> Policy {
        Policy {
            volume_patterns: vec!["*_db-data".into()],
            protect: vec!["keep/*".into(), "*_prod_db-data".into()],
            ..Policy::default()
        }
    }

    const BUDGET: u64 = 20 * GB;

    #[test]
    fn rebuildable_classes_under_the_budget_are_l1() {
        let lines = [
            line("image", "app:t7", 5 * GB),
            line("build_cache", "cache", 10 * GB),
        ];
        let (l, why) = level_for(&lines, BUDGET, &policy());
        assert_eq!(l, Level::L1);
        assert!(why.is_empty());
    }

    #[test]
    fn exactly_the_budget_is_still_l1_and_one_byte_more_is_l2() {
        let (l, _) = level_for(&[line("image", "a", BUDGET)], BUDGET, &policy());
        assert_eq!(l, Level::L1);
        let (l, why) = level_for(&[line("image", "a", BUDGET + 1)], BUDGET, &policy());
        assert_eq!(l, Level::L2);
        assert!(why[0].contains("over the 20.0 GB"), "{why:?}");
    }

    #[test]
    fn an_anonymous_volume_is_inside_policy_and_l2() {
        let anon = "ab".repeat(32);
        let (l, _) = level_for(&[line("volume", &anon, 1)], BUDGET, &policy());
        assert_eq!(l, Level::L2);
    }

    #[test]
    fn a_leftover_volume_is_l1_once_switched_on_and_only_an_anonymous_one() {
        let anon = "ab".repeat(32);
        let on = Policy {
            leftover_volume_hours: 24,
            ..policy()
        };
        let (l, why) = level_for(&[line("volume", &anon, 5 * GB)], BUDGET, &on);
        assert_eq!(l, Level::L1);
        assert!(why.is_empty(), "{why:?}");
        // with the rubbish of the images, still under the budget
        let (l, _) = level_for(
            &[
                line("volume", &anon, 5 * GB),
                line("image", "app:t7", 5 * GB),
            ],
            BUDGET,
            &on,
        );
        assert_eq!(l, Level::L1);
        // a named volume on the owner's list may hold data: still a person
        let (l, _) = level_for(&[line("volume", "x_db-data", 1)], BUDGET, &on);
        assert_eq!(l, Level::L2);
        // a lot of leftovers at once (the first pass of a host with a backlog) is over the budget and waits
        let (l, why) = level_for(&[line("volume", &anon, BUDGET + 1)], BUDGET, &on);
        assert_eq!(l, Level::L2);
        assert!(why[0].contains("over the 20.0 GB"), "{why:?}");
        // off, it is as it was
        let (l, _) = level_for(&[line("volume", &anon, 1)], BUDGET, &policy());
        assert_eq!(l, Level::L2);
    }

    #[test]
    fn a_leftover_the_owner_protected_after_the_plan_was_made_is_outside_policy() {
        let anon = "ab".repeat(32);
        let p = Policy {
            leftover_volume_hours: 24,
            protect: vec![format!("{}*", &anon[..8])],
            ..policy()
        };
        let (l, _) = level_for(&[line("volume", &anon, 1)], BUDGET, &p);
        assert_eq!(l, Level::L3);
    }

    #[test]
    fn any_volume_is_l2_however_small() {
        let (l, why) = level_for(&[line("volume", "x_db-data", 1)], BUDGET, &policy());
        assert_eq!(l, Level::L2);
        assert!(why[0].contains("volume"));
    }

    #[test]
    fn over_100_gb_is_l3_and_exactly_100_is_not() {
        let (l, _) = level_for(&[line("image", "a", 100 * GB)], BUDGET, &policy());
        assert_eq!(l, Level::L2, "over the budget, not over 100 GB");
        let (l, why) = level_for(&[line("image", "a", 100 * GB + 1)], BUDGET, &policy());
        assert_eq!(l, Level::L3);
        assert!(why.iter().any(|w| w.contains("over 100 GB")));
    }

    #[test]
    fn an_item_outside_policy_is_l3_even_when_small() {
        // an unknown class
        let (l, _) = level_for(&[line("bind_mount", "/srv", 1)], BUDGET, &policy());
        assert_eq!(l, Level::L3);
        // a volume that is not on the throw-away list
        let (l, why) = level_for(&[line("volume", "customer_data", 1)], BUDGET, &policy());
        assert_eq!(l, Level::L3);
        assert!(why[0].contains("throw-away"), "{why:?}");
        // a volume the owner protected after the plan was made
        let (l, _) = level_for(&[line("volume", "shop_prod_db-data", 1)], BUDGET, &policy());
        assert_eq!(l, Level::L3);
        // an image whose name is protected now
        let tags = vec!["keep/base:1".to_string()];
        let it = Line {
            class: "image",
            reference: "sha256:a",
            tags: &tags,
            bytes: 1,
        };
        assert_eq!(level_for(&[it], BUDGET, &policy()).0, Level::L3);
    }

    #[test]
    fn the_highest_rule_wins_and_every_reason_is_listed() {
        let lines = [
            line("volume", "x_db-data", 30 * GB),
            line("bind_mount", "/", 1),
        ];
        let (l, why) = level_for(&lines, BUDGET, &policy());
        assert_eq!(l, Level::L3);
        assert!(why.len() >= 3, "{why:?}");
    }

    #[test]
    fn an_empty_plan_is_l1() {
        assert_eq!(level_for(&[], BUDGET, &policy()).0, Level::L1);
    }

    #[test]
    fn rebuildable_means_images_and_cache_only() {
        assert!(rebuildable("image") && rebuildable("build_cache"));
        assert!(!rebuildable("volume") && !rebuildable("anything"));
    }

    fn item(class: Class, reference: &str, bytes: u64) -> Item {
        Item {
            class,
            reference: reference.into(),
            image_id: "sha256:1".into(),
            tags: vec!["b:2".into(), "a:1".into()],
            bytes,
            reason: "old".into(),
            created: 5,
            keep_bytes: 0,
        }
    }

    #[test]
    fn the_hash_follows_every_field_the_executor_acts_on() {
        let base = vec![item(Class::Image, "a", 10), item(Class::Volume, "v", 20)];
        let h = plan_hash(168, &base);
        assert_eq!(h, plan_hash(168, &base), "same plan, same hash");
        assert_eq!(h.len(), 64);
        // tag order and the creation time do not matter
        let mut same = base.clone();
        same[0].tags.reverse();
        same[0].created = 99;
        assert_eq!(h, plan_hash(168, &same));
        // everything else does
        assert_ne!(h, plan_hash(24, &base), "prune age");
        let mut c = base.clone();
        c[0].reference = "b".into();
        assert_ne!(h, plan_hash(168, &c), "reference");
        let mut c = base.clone();
        c[1].bytes += 1;
        assert_ne!(h, plan_hash(168, &c), "bytes");
        let mut c = base.clone();
        c[0].keep_bytes = 1;
        assert_ne!(h, plan_hash(168, &c), "cache keep");
        let mut c = base.clone();
        c[0].image_id = "sha256:2".into();
        assert_ne!(h, plan_hash(168, &c), "image id");
        let mut c = base.clone();
        c[0].class = Class::Volume;
        assert_ne!(h, plan_hash(168, &c), "class");
        let mut c = base.clone();
        c.push(item(Class::Image, "extra", 1));
        assert_ne!(h, plan_hash(168, &c), "an added item");
        let mut c = base.clone();
        c.swap(0, 1);
        assert_ne!(h, plan_hash(168, &c), "order");
        assert_ne!(h, plan_hash(168, &base[..1]), "a removed item");
    }

    #[test]
    fn dates_are_utc_calendar_days() {
        assert_eq!(date_of(0), "1970-01-01");
        assert_eq!(date_of(1_800_000_000), "2027-01-15");
        assert_eq!(date_of(1_795_132_800), "2026-11-20");
        assert_eq!(date_of(951_782_400), "2000-02-29");
        assert_eq!(date_of(951_782_399), "2000-02-28");
    }

    #[test]
    fn gigabytes_are_decimal() {
        assert_eq!(gb(12_340_000_000), "12.3 GB");
        assert_eq!(gb(0), "0.0 GB");
    }
}
