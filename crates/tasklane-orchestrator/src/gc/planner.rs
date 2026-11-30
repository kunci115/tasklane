//! What may be deleted, decided from a snapshot and nothing else. The planner does no I/O: the same
//! inventory, policy, time and protected set always give the same plan, so it is easy to test and to review.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use super::docker::{ContainerRef, Inventory};

const DAY: i64 = 86_400;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    Image,
    BuildCache,
    Volume,
}

impl Class {
    pub fn as_str(self) -> &'static str {
        match self {
            Class::Image => "image",
            Class::BuildCache => "build_cache",
            Class::Volume => "volume",
        }
    }
}

/// How much a pass may touch. `Safe` is dangling and superseded images, and the leftover volumes when they are switched on
/// (`Policy::leftover_volume_hours`); `All` adds build cache and every other volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Safe,
    All,
}

impl Scope {
    pub fn as_str(self) -> &'static str {
        match self {
            Scope::Safe => "safe",
            Scope::All => "all",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Policy {
    /// Newest tags of each repository that are always kept.
    pub keep_tags: usize,
    /// An image younger than this is never deleted.
    pub min_age_days: u64,
    /// Build cache above this many bytes may be pruned.
    pub cache_cap_bytes: u64,
    /// ... and only entries older than this many hours.
    pub cache_until_hours: u64,
    /// A volume younger than this is never deleted.
    pub volume_min_age_days: u64,
    /// Globs of named volumes that may be deleted when unused and old enough. Empty: named volumes are only reported.
    pub volume_patterns: Vec<String>,
    /// Leftovers: an anonymous volume that no container has and that is older than this many hours is routine rubbish (the
    /// Postgres service container of a CI job leaves one each). With a number above 0 a safe pass takes it, in place of the
    /// `volume_min_age_days` that holds for every other volume, and it needs no approval (`level.rs`). 0: off.
    pub leftover_volume_hours: u64,
    /// Image globs (`repo` or `repo:tag`) that are never deleted. Also matched against volume names.
    pub protect: Vec<String>,
}

impl Default for Policy {
    fn default() -> Self {
        Policy {
            keep_tags: 5,
            min_age_days: 7,
            cache_cap_bytes: 30_000_000_000,
            cache_until_hours: 168,
            volume_min_age_days: 7,
            volume_patterns: vec![],
            leftover_volume_hours: 0,
            protect: vec![],
        }
    }
}

/// `*` matches any run of characters (also `/` and `:`), `?` one character.
pub fn glob_match(pattern: &str, s: &str) -> bool {
    let (p, t): (Vec<char>, Vec<char>) = (pattern.chars().collect(), s.chars().collect());
    let (mut pi, mut ti, mut star, mut mark) = (0, 0, None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// A pattern without a tag (`ghcr.io/org/app`) names a repository; with one (`app:staging-*`) it names `repo:tag`.
pub fn image_matches(pattern: &str, repo: &str, tag: &str) -> bool {
    let last = pattern.rsplit('/').next().unwrap_or(pattern);
    if last.contains(':') {
        glob_match(pattern, &format!("{repo}:{tag}"))
    } else {
        glob_match(pattern, repo)
    }
}

/// What a container, the settings or the owner say must stay.
#[derive(Debug, Clone, Default)]
pub struct Protected {
    pub image_ids: HashSet<String>,
    /// Image names containers were created with (`repo:tag`; a bare name counts as `:latest`).
    pub image_names: HashSet<String>,
    pub volumes: HashSet<String>,
    pub globs: Vec<String>,
}

impl Protected {
    pub fn from_containers(containers: &[ContainerRef], globs: &[String]) -> Protected {
        let mut p = Protected {
            globs: globs.to_vec(),
            ..Default::default()
        };
        for c in containers {
            p.image_ids.insert(c.image_id.clone());
            if !c.image_name.is_empty() {
                let n = &c.image_name;
                let tagged = n.rsplit('/').next().unwrap_or(n).contains(':');
                p.image_names.insert(if tagged || n.starts_with("sha256:") {
                    n.clone()
                } else {
                    format!("{n}:latest")
                });
            }
            p.volumes.extend(c.volumes.iter().cloned());
        }
        p
    }

    /// Why this image (id and its `repo:tag` list) must stay, if it must.
    pub fn image(&self, id: &str, tags: &[String]) -> Option<String> {
        if self.image_ids.contains(id) {
            return Some("used by a container".into());
        }
        if let Some(t) = tags.iter().find(|t| self.image_names.contains(*t)) {
            return Some(format!("{t} is the name of a container's image"));
        }
        for t in tags {
            let (repo, tag) = split_ref(t);
            if let Some(g) = self.globs.iter().find(|g| image_matches(g, repo, tag)) {
                return Some(format!("protected by name ({g})"));
            }
        }
        None
    }

    pub fn volume(&self, name: &str) -> Option<String> {
        if self.volumes.contains(name) {
            return Some("used by a container".into());
        }
        self.globs
            .iter()
            .find(|g| glob_match(g, name))
            .map(|g| format!("protected by name ({g})"))
    }
}

/// `repo:tag` into its two parts (the tag is after the last colon that follows the last slash).
pub fn split_ref(r: &str) -> (&str, &str) {
    let start = r.rfind('/').map(|i| i + 1).unwrap_or(0);
    match r[start..].rfind(':') {
        Some(i) => (&r[..start + i], &r[start + i + 1..]),
        None => (r, "latest"),
    }
}

/// One thing the pass will delete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub class: Class,
    /// What is handed to Docker: an image id, `repo:tag`, a volume name or a description of the cache prune.
    pub reference: String,
    /// The image the reference points at (empty for other classes).
    pub image_id: String,
    /// All `repo:tag` of that image (for the re-check).
    pub tags: Vec<String>,
    /// Estimated bytes freed (an upper bound for images: shared layers stay).
    pub bytes: u64,
    pub reason: String,
    pub created: i64,
    /// For the build cache: how much to leave in place, so a prune cannot free more than was planned
    /// even if the cache grew since. Zero for the other classes.
    pub keep_bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bucket {
    pub count: u64,
    pub bytes: u64,
}

impl Bucket {
    fn add(&mut self, bytes: u64) {
        self.count += 1;
        self.bytes += bytes;
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub images: Bucket,
    pub images_planned: Bucket,
    pub images_in_use: Bucket,
    pub images_protected: Bucket,
    pub images_young: Bucket,
    pub images_newest: Bucket,
    pub volumes: Bucket,
    pub volumes_planned: Bucket,
    pub volumes_in_use: Bucket,
    pub volumes_protected: Bucket,
    pub volumes_young: Bucket,
    /// Unused volumes the cleaner will not touch, largest first (name, bytes, why).
    pub volumes_report_only: Vec<(String, u64, String)>,
    pub build_cache: Bucket,
    pub build_cache_planned: Bucket,
}

#[derive(Debug, Clone, Default)]
pub struct Plan {
    pub items: Vec<Item>,
    pub report: Report,
}

pub fn plan(
    inv: &Inventory,
    policy: &Policy,
    now: i64,
    protected: &Protected,
    scope: Scope,
) -> Plan {
    let mut report = Report::default();
    let mut items = vec![];

    // ---- images: one decision per image id
    let mut by_id: BTreeMap<&str, Vec<&super::docker::ImageRow>> = BTreeMap::new();
    for i in &inv.images {
        by_id.entry(i.id.as_str()).or_default().push(i);
    }
    // rank of each tag inside its repository, newest first
    let mut per_repo: HashMap<&str, Vec<&super::docker::ImageRow>> = HashMap::new();
    for i in inv.images.iter().filter(|i| i.tagged()) {
        per_repo.entry(i.repo.as_str()).or_default().push(i);
    }
    let mut rank: HashMap<(&str, &str), usize> = HashMap::new();
    for (repo, rows) in per_repo.iter_mut() {
        rows.sort_by(|a, b| b.created.cmp(&a.created).then_with(|| b.tag.cmp(&a.tag)));
        for (n, r) in rows.iter().enumerate() {
            rank.insert((repo, r.tag.as_str()), n);
        }
    }
    let min_age = policy.min_age_days as i64 * DAY;
    for (id, rows) in by_id {
        let size = rows.iter().map(|r| r.size).max().unwrap_or(0);
        let created = rows.iter().map(|r| r.created).max().unwrap_or(0);
        let mut tagged: Vec<&super::docker::ImageRow> =
            rows.iter().copied().filter(|r| r.tagged()).collect();
        tagged.sort_by_key(|r| r.reference());
        let tags: Vec<String> = tagged.iter().map(|r| r.reference()).collect();
        report.images.add(size);
        if rows.iter().any(|r| r.in_use) || protected.image_ids.contains(id) {
            report.images_in_use.add(size);
            continue;
        }
        if protected.image(id, &tags).is_some() {
            report.images_protected.add(size);
            continue;
        }
        if now - created < min_age {
            report.images_young.add(size);
            continue;
        }
        let best = tagged
            .iter()
            .filter_map(|r| rank.get(&(r.repo.as_str(), r.tag.as_str())))
            .min()
            .copied();
        if best.is_some_and(|b| b < policy.keep_tags) {
            report.images_newest.add(size);
            continue;
        }
        let reason = match best {
            None => "untagged".to_string(),
            Some(b) => format!(
                "superseded: {} newer tags of {}, keeping the newest {}",
                b, tagged[0].repo, policy.keep_tags
            ),
        };
        report.images_planned.add(size);
        if tagged.len() <= 1 {
            items.push(Item {
                class: Class::Image,
                reference: id.to_string(),
                image_id: id.to_string(),
                tags,
                bytes: size,
                reason,
                created,
                keep_bytes: 0,
            });
        } else {
            // several tags: Docker refuses an id without force, so untag each name; the last one frees the image
            let last = tagged.len() - 1;
            for (n, r) in tagged.iter().enumerate() {
                items.push(Item {
                    class: Class::Image,
                    reference: r.reference(),
                    image_id: id.to_string(),
                    tags: tags.clone(),
                    bytes: if n == last { size } else { 0 },
                    reason: reason.clone(),
                    created,
                    keep_bytes: 0,
                });
            }
        }
    }
    items.sort_by(|a, b| {
        a.created
            .cmp(&b.created)
            .then_with(|| a.reference.cmp(&b.reference))
    });

    // ---- volumes
    let vmin = policy.volume_min_age_days as i64 * DAY;
    let lmin = policy.leftover_volume_hours as i64 * 3600;
    // each item with whether it is a leftover, which a safe pass may take
    let mut volume_items: Vec<(Item, bool)> = vec![];
    let mut leftover_planned = Bucket::default();
    for v in &inv.volumes {
        report.volumes.add(v.size);
        if !v.used_by.is_empty() || protected.volumes.contains(&v.name) {
            report.volumes_in_use.add(v.size);
            continue;
        }
        if protected.volume(&v.name).is_some() {
            report.volumes_protected.add(v.size);
            continue;
        }
        let pattern = policy
            .volume_patterns
            .iter()
            .find(|p| glob_match(p, &v.name));
        let why = if v.anonymous() {
            "anonymous volume, unused".to_string()
        } else if let Some(p) = pattern {
            format!("named volume matching {p}, unused")
        } else {
            report.volumes_report_only.push((
                v.name.clone(),
                v.size,
                "named volume, no pattern matches it (report only)".into(),
            ));
            continue;
        };
        let leftover = policy.leftover_volume_hours > 0 && v.anonymous();
        if now - v.created < if leftover { lmin } else { vmin } {
            report.volumes_young.add(v.size);
            continue;
        }
        report.volumes_planned.add(v.size);
        if leftover {
            leftover_planned.add(v.size);
        }
        volume_items.push((
            Item {
                class: Class::Volume,
                reference: v.name.clone(),
                image_id: String::new(),
                tags: vec![],
                bytes: v.size,
                reason: if leftover {
                    format!(
                        "{why}, a leftover older than {} hours",
                        policy.leftover_volume_hours
                    )
                } else {
                    format!("{why}, older than {} days", policy.volume_min_age_days)
                },
                created: v.created,
                keep_bytes: 0,
            },
            leftover,
        ));
    }
    report
        .volumes_report_only
        .sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    report.volumes_report_only.truncate(10);
    volume_items.sort_by(|(a, _), (b, _)| {
        a.created
            .cmp(&b.created)
            .then_with(|| a.reference.cmp(&b.reference))
    });

    // ---- build cache
    report.build_cache.add(inv.build_cache.total);
    report.build_cache.count = 0;
    let over = inv
        .build_cache
        .total
        .saturating_sub(policy.cache_cap_bytes)
        .min(inv.build_cache.reclaimable);
    let mut cache_items = vec![];
    if over > 0 {
        report.build_cache_planned.add(over);
        cache_items.push(Item {
            class: Class::BuildCache,
            reference: format!(
                "build cache older than {}h, keeping {} bytes",
                policy.cache_until_hours, policy.cache_cap_bytes
            ),
            image_id: String::new(),
            tags: vec![],
            bytes: over,
            reason: format!(
                "cache is {} bytes, cap is {}",
                inv.build_cache.total, policy.cache_cap_bytes
            ),
            created: 0,
            keep_bytes: inv.build_cache.total.saturating_sub(over),
        });
    }

    if scope == Scope::All {
        items.extend(cache_items);
        items.extend(volume_items.into_iter().map(|(item, _)| item));
    } else {
        // a safe pass plans no cache and no volume but the leftovers; the report must not claim more
        report.build_cache_planned = Bucket::default();
        report.volumes_planned = leftover_planned;
        items.extend(
            volume_items
                .into_iter()
                .filter(|(_, leftover)| *leftover)
                .map(|(item, _)| item),
        );
    }
    Plan { items, report }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gc::docker::{BuildCache, ImageRow, VolumeRow};

    const NOW: i64 = 1_800_000_000;

    fn img(id: &str, repo: &str, tag: &str, age_days: i64, size: u64) -> ImageRow {
        ImageRow {
            id: format!("sha256:{id}"),
            repo: repo.into(),
            tag: tag.into(),
            size,
            created: NOW - age_days * DAY,
            in_use: false,
        }
    }
    fn vol(name: &str, age_days: i64, size: u64) -> VolumeRow {
        VolumeRow {
            name: name.into(),
            size,
            created: NOW - age_days * DAY,
            used_by: vec![],
        }
    }
    fn inv(images: Vec<ImageRow>) -> Inventory {
        Inventory {
            images,
            ..Default::default()
        }
    }
    fn run(i: &Inventory, p: &Policy, scope: Scope) -> Plan {
        let prot = Protected::from_containers(&i.containers, &p.protect);
        plan(i, p, NOW, &prot, scope)
    }
    fn refs(p: &Plan) -> Vec<String> {
        p.items.iter().map(|i| i.reference.clone()).collect()
    }

    #[test]
    fn keeps_the_newest_n_tags_of_each_repository() {
        // 8 tags of app (ages 10..17 days), 2 of other: only app's three oldest go with keep 5
        let mut rows: Vec<ImageRow> = (0..8)
            .map(|n| img(&format!("a{n}"), "app", &format!("t{n}"), 10 + n, 100))
            .collect();
        rows.push(img("o1", "other", "x", 30, 7));
        rows.push(img("o2", "other", "y", 31, 7));
        let p = run(&inv(rows), &Policy::default(), Scope::Safe);
        assert_eq!(refs(&p), vec!["sha256:a7", "sha256:a6", "sha256:a5"]);
        assert!(p.items[0].reason.contains("superseded"));
        assert_eq!(
            p.report.images_planned,
            Bucket {
                count: 3,
                bytes: 300
            }
        );
        assert_eq!(p.report.images_newest.count, 7);
    }

    #[test]
    fn never_touches_an_image_younger_than_the_age_floor() {
        // ranks 6 and 7 are only 2 and 3 days old
        let mut rows: Vec<ImageRow> = (0..5)
            .map(|n| img(&format!("n{n}"), "app", &format!("n{n}"), n, 1))
            .collect();
        rows.push(img("y1", "app", "y1", 6, 1));
        rows.push(img("y2", "app", "y2", 8, 1));
        let p = run(&inv(rows), &Policy::default(), Scope::Safe);
        assert_eq!(refs(&p), vec!["sha256:y2"]);
        assert_eq!(
            p.report.images_young.count, 6,
            "the five newest and y1 are all under 7 days"
        );
    }

    #[test]
    fn never_touches_an_image_a_container_uses() {
        let mut rows: Vec<ImageRow> = (0..7)
            .map(|n| img(&format!("a{n}"), "app", &format!("t{n}"), 10 + n, 1))
            .collect();
        rows[6].in_use = true;
        rows.push(img("d1", "<none>", "<none>", 30, 9));
        let mut i = inv(rows);
        i.containers = vec![ContainerRef {
            id: "c".into(),
            name: "w".into(),
            image_id: "sha256:d1".into(),
            image_name: "sha256:d1".into(),
            volumes: vec![],
        }];
        let p = run(&i, &Policy::default(), Scope::Safe);
        // a6 flagged in_use, d1 held by the protected set (a container's image id), a5 is rank 5 so goes
        assert_eq!(refs(&p), vec!["sha256:a5"]);
        assert_eq!(p.report.images_in_use.count, 2);
    }

    #[test]
    fn an_old_untagged_image_goes_and_a_new_one_stays() {
        let rows = vec![
            img("d1", "<none>", "<none>", 30, 10),
            img("d2", "<none>", "<none>", 1, 10),
        ];
        let p = run(&inv(rows), &Policy::default(), Scope::Safe);
        assert_eq!(refs(&p), vec!["sha256:d1"]);
        assert_eq!(p.items[0].reason, "untagged");
    }

    #[test]
    fn protect_globs_name_a_repository_or_a_tag() {
        let rows: Vec<ImageRow> = (0..7)
            .map(|n| {
                img(
                    &format!("a{n}"),
                    "ghcr.io/o/app",
                    &format!("t{n}"),
                    10 + n,
                    1,
                )
            })
            .chain((0..7).map(|n| {
                img(
                    &format!("b{n}"),
                    "ghcr.io/o/lib",
                    &format!("v{n}"),
                    10 + n,
                    1,
                )
            }))
            .collect();
        let pol = Policy {
            protect: vec!["ghcr.io/o/app".into(), "ghcr.io/o/lib:v6".into()],
            ..Policy::default()
        };
        let p = run(&inv(rows), &pol, Scope::Safe);
        // app is protected whole; in lib only v6 (rank 6) is protected, v5 (rank 5) goes
        assert_eq!(refs(&p), vec!["sha256:b5"]);
        assert_eq!(p.report.images_protected.count, 8);
        assert!(glob_match("ghcr.io/*/app", "ghcr.io/o/app"));
        assert!(!image_matches("app", "ghcr.io/o/app", "x"));
    }

    #[test]
    fn an_image_with_two_tags_is_untagged_name_by_name_and_counted_once() {
        let mut rows: Vec<ImageRow> = (0..5)
            .map(|n| img(&format!("k{n}"), "app", &format!("k{n}"), n + 8, 1))
            .collect();
        rows.extend((0..5).map(|n| img(&format!("m{n}"), "other", &format!("m{n}"), n + 8, 1)));
        rows.push(img("old", "app", "t1", 40, 50));
        rows.push(img("old", "other", "t2", 40, 50));
        let p = run(&inv(rows), &Policy::default(), Scope::Safe);
        assert_eq!(refs(&p), vec!["app:t1", "other:t2"]);
        assert_eq!(p.items.iter().map(|i| i.bytes).sum::<u64>(), 50);
        // a tag kept by rank keeps the whole image
        let mut rows: Vec<ImageRow> = (0..2)
            .map(|n| img(&format!("k{n}"), "app", &format!("k{n}"), n + 8, 1))
            .collect();
        rows.push(img("x", "app", "keep", 9, 5));
        rows.push(img("x", "other", "gone", 9, 5));
        let p = run(&inv(rows), &Policy::default(), Scope::Safe);
        assert!(p.items.is_empty());
    }

    #[test]
    fn build_cache_above_the_cap_is_pruned_down_to_it() {
        let mut i = inv(vec![]);
        i.build_cache = BuildCache {
            total: 90_000_000_000,
            reclaimable: 80_000_000_000,
        };
        let p = run(&i, &Policy::default(), Scope::All);
        assert_eq!(p.items.len(), 1);
        assert_eq!(p.items[0].class, Class::BuildCache);
        assert_eq!(p.items[0].bytes, 60_000_000_000);
        // Docker says only 10 GB could go: plan no more than that
        i.build_cache.reclaimable = 10_000_000_000;
        assert_eq!(
            run(&i, &Policy::default(), Scope::All).items[0].bytes,
            10_000_000_000
        );
        // under the cap: nothing
        i.build_cache = BuildCache {
            total: 20_000_000_000,
            reclaimable: 20_000_000_000,
        };
        assert!(run(&i, &Policy::default(), Scope::All).items.is_empty());
    }

    #[test]
    fn the_safe_scope_plans_images_only() {
        let mut i = inv(vec![img("d1", "<none>", "<none>", 30, 10)]);
        i.build_cache = BuildCache {
            total: 90_000_000_000,
            reclaimable: 80_000_000_000,
        };
        i.volumes = vec![vol(&"ab".repeat(32), 30, 5)];
        let safe = run(&i, &Policy::default(), Scope::Safe);
        assert_eq!(safe.items.len(), 1);
        let all = run(&i, &Policy::default(), Scope::All);
        assert_eq!(all.items.len(), 3);
        assert_eq!(all.items[0].class, Class::Image);
    }

    #[test]
    fn volumes_only_anonymous_or_matching_unused_and_old_enough() {
        let anon = "cd".repeat(32);
        let mut i = inv(vec![]);
        i.volumes = vec![
            vol(&anon, 30, 100),
            vol(&"ef".repeat(32), 2, 100), // anonymous but young
            {
                let mut v = vol(&"01".repeat(32), 30, 100);
                v.used_by = vec!["web".into()]; // in use
                v
            },
            vol("lane7_db-data", 30, 5_000), // named, matches the pattern
            vol("lane8_db-data", 1, 5_000),  // matches but young
            vol("app-pgdata", 90, 9_000),    // named, no pattern: report only
            vol("keepme_db-data", 90, 1_000), // matches pattern but protected
        ];
        let mut pol = Policy::default();
        let none = run(&i, &pol, Scope::All);
        assert_eq!(
            refs(&none),
            vec![anon.clone()],
            "no pattern: only the anonymous one"
        );
        assert_eq!(none.report.volumes_report_only.len(), 4);
        assert_eq!(none.report.volumes_report_only[0].0, "app-pgdata");
        pol.volume_patterns = vec!["*_db-data".into()];
        pol.protect = vec!["keepme_*".into()];
        let p = run(&i, &pol, Scope::All);
        let mut got = refs(&p);
        got.sort();
        let mut want = vec![anon, "lane7_db-data".to_string()];
        want.sort();
        assert_eq!(got, want);
        assert_eq!(p.report.volumes_in_use.count, 1);
        assert_eq!(p.report.volumes_protected.count, 1);
        assert_eq!(p.report.volumes_young.count, 2);
        assert!(p
            .report
            .volumes_report_only
            .iter()
            .any(|v| v.0 == "app-pgdata"));
    }

    #[test]
    fn leftovers_are_off_unless_the_owner_switched_them_on() {
        let mut i = inv(vec![]);
        i.volumes = vec![vol(&"ab".repeat(32), 3, 600)];
        // off (the default): an anonymous volume waits the 7 days, and a safe pass takes no volume at all
        assert!(run(&i, &Policy::default(), Scope::Safe).items.is_empty());
        assert!(run(&i, &Policy::default(), Scope::All).items.is_empty());
        assert_eq!(
            run(&i, &Policy::default(), Scope::All)
                .report
                .volumes_young
                .count,
            1
        );
    }

    #[test]
    fn a_safe_pass_takes_the_leftover_volumes_and_no_other_volume() {
        let anon = "ab".repeat(32);
        let mut i = inv(vec![]);
        i.volumes = vec![
            vol(&anon, 2, 600),            // a leftover: anonymous, unused, two days
            vol(&"cd".repeat(32), 0, 700), // anonymous but a few hours: the job may still be running
            {
                let mut v = vol(&"01".repeat(32), 5, 800);
                v.used_by = vec!["ci-db".into()]; // anonymous and a container has it
                v
            },
            vol("lane7_db-data", 30, 5_000), // named, matches the pattern: only a full pass
            vol("app-pgdata", 90, 9_000),    // named, no pattern: report only
        ];
        i.volumes[1].created = NOW - 5 * 3600;
        let pol = Policy {
            leftover_volume_hours: 24,
            volume_patterns: vec!["*_db-data".into()],
            ..Policy::default()
        };
        let safe = run(&i, &pol, Scope::Safe);
        assert_eq!(refs(&safe), vec![anon.clone()]);
        assert!(safe.items[0]
            .reason
            .contains("a leftover older than 24 hours"));
        assert_eq!(
            safe.report.volumes_planned,
            Bucket {
                count: 1,
                bytes: 600
            }
        );
        assert_eq!(safe.report.volumes_young.count, 1);
        assert_eq!(safe.report.volumes_in_use.count, 1);
        // a full pass also takes the named one the owner listed, and still not the one nobody listed
        let all = run(&i, &pol, Scope::All);
        let mut got = refs(&all);
        got.sort();
        let mut want = vec![anon, "lane7_db-data".to_string()];
        want.sort();
        assert_eq!(got, want);
        assert_eq!(all.report.volumes_planned.count, 2);
        assert_eq!(all.report.volumes_report_only[0].0, "app-pgdata");
    }

    #[test]
    fn a_protected_name_is_never_a_leftover() {
        let anon = "ab".repeat(32);
        let mut i = inv(vec![]);
        i.volumes = vec![vol(&anon, 4, 600)];
        let pol = Policy {
            leftover_volume_hours: 1,
            protect: vec![format!("{}*", &anon[..8])],
            ..Policy::default()
        };
        let p = run(&i, &pol, Scope::Safe);
        assert!(p.items.is_empty());
        assert_eq!(p.report.volumes_protected.count, 1);
    }

    #[test]
    fn nothing_outside_docker_and_no_named_volume_is_ever_planned_without_a_pattern() {
        let mut i = inv(vec![]);
        i.volumes = vec![vol("important-data", 400, 1_000_000)];
        let p = run(&i, &Policy::default(), Scope::All);
        assert!(p.items.is_empty());
        assert_eq!(p.report.volumes_report_only[0].0, "important-data");
        assert!(p
            .items
            .iter()
            .all(|x| matches!(x.class, Class::Image | Class::BuildCache | Class::Volume)));
    }

    #[test]
    fn the_same_input_gives_the_same_plan() {
        let rows: Vec<ImageRow> = (0..30)
            .map(|n| img(&format!("a{n}"), "app", &format!("t{n}"), 8 + n, 1))
            .collect();
        let i = inv(rows);
        assert_eq!(
            refs(&run(&i, &Policy::default(), Scope::Safe)),
            refs(&run(&i, &Policy::default(), Scope::Safe))
        );
    }

    #[test]
    fn splits_references() {
        assert_eq!(split_ref("a/b:c"), ("a/b", "c"));
        assert_eq!(split_ref("host:5000/b"), ("host:5000/b", "latest"));
        assert_eq!(split_ref("host:5000/b:1"), ("host:5000/b", "1"));
    }
}
