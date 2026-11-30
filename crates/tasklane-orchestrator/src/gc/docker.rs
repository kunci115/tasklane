//! What the cleaner needs from Docker, behind a trait so tests never touch a real host.
//! `CliDocker` talks to the `docker` command with `--format json`; `FakeDocker` keeps everything in memory.

use std::collections::HashSet;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

/// Something Docker said no to, or could not be asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockerError(pub String);

impl std::fmt::Display for DockerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for DockerError {}

/// One row of `docker images`: one repository and tag of an image. An image with two tags has two rows.
/// A dangling image has repository and tag `<none>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageRow {
    pub id: String,
    pub repo: String,
    pub tag: String,
    /// Bytes, as Docker prints them (rounded to three digits); layers shared with other images are counted in full.
    pub size: u64,
    /// Seconds since the epoch.
    pub created: i64,
    /// Some container, running or stopped, was made from this image.
    pub in_use: bool,
}

impl ImageRow {
    pub fn tagged(&self) -> bool {
        self.repo != "<none>" && self.tag != "<none>"
    }
    /// `repo:tag`, or the id for a dangling image.
    pub fn reference(&self) -> String {
        if self.tagged() {
            format!("{}:{}", self.repo, self.tag)
        } else {
            self.id.clone()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeRow {
    pub name: String,
    pub size: u64,
    pub created: i64,
    /// Names of the containers (running or stopped) that mount it.
    pub used_by: Vec<String>,
}

impl VolumeRow {
    /// The 64-hex name Docker gives a volume nobody named.
    pub fn anonymous(&self) -> bool {
        self.name.len() == 64 && self.name.bytes().all(|b| b.is_ascii_hexdigit())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BuildCache {
    pub total: u64,
    /// What Docker says a prune could free now (entries in use are left out).
    pub reclaimable: u64,
}

/// A container, running or not, and what it holds on to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerRef {
    pub id: String,
    pub name: String,
    pub image_id: String,
    /// The image name the container was created with (`postgres:16`), which can now point at a newer image.
    pub image_name: String,
    pub volumes: Vec<String>,
}

pub trait DockerApi: Send + Sync {
    /// Every image row. `in_use` is not filled in here; `Inventory::collect` does it from `containers`.
    fn list_images(&self) -> impl Future<Output = Result<Vec<ImageRow>, DockerError>> + Send;
    /// Every volume with its size. `used_by` is filled in by `Inventory::collect`.
    fn list_volumes(&self) -> impl Future<Output = Result<Vec<VolumeRow>, DockerError>> + Send;
    fn build_cache(&self) -> impl Future<Output = Result<BuildCache, DockerError>> + Send;
    /// All containers, running or stopped.
    fn containers(&self) -> impl Future<Output = Result<Vec<ContainerRef>, DockerError>> + Send;
    /// `docker rmi <reference>` without force. The reference is an id or `repo:tag`.
    fn remove_image(&self, reference: &str)
        -> impl Future<Output = Result<(), DockerError>> + Send;
    /// `docker volume rm <name>` (Docker refuses a volume a container still has).
    fn remove_volume(&self, name: &str) -> impl Future<Output = Result<(), DockerError>> + Send;
    /// Prune build cache older than `until_hours`, keeping up to `keep_bytes` of the newest. Returns the bytes freed.
    fn prune_build_cache(
        &self,
        until_hours: u64,
        keep_bytes: u64,
    ) -> impl Future<Output = Result<u64, DockerError>> + Send;
}

/// Everything one pass looks at, read once.
#[derive(Debug, Clone, Default)]
pub struct Inventory {
    pub images: Vec<ImageRow>,
    pub volumes: Vec<VolumeRow>,
    pub build_cache: BuildCache,
    pub containers: Vec<ContainerRef>,
}

impl Inventory {
    pub async fn collect<D: DockerApi>(d: &D) -> Result<Inventory, DockerError> {
        let containers = d.containers().await?;
        let mut images = d.list_images().await?;
        let mut volumes = d.list_volumes().await?;
        let build_cache = d.build_cache().await?;
        let used: HashSet<&str> = containers.iter().map(|c| c.image_id.as_str()).collect();
        for i in &mut images {
            i.in_use = used.contains(i.id.as_str());
        }
        for v in &mut volumes {
            v.used_by = containers
                .iter()
                .filter(|c| c.volumes.contains(&v.name))
                .map(|c| c.name.clone())
                .collect();
        }
        Ok(Inventory {
            images,
            volumes,
            build_cache,
            containers,
        })
    }
}

// ---------------------------------------------------------------- parsing what the CLI prints

/// "1.03GB", "572.6MB", "20.5kB", "0B", "111GB (70%)": Docker's decimal units. `None` for "N/A".
pub fn parse_size(s: &str) -> Option<u64> {
    let t = s.split_whitespace().next()?;
    let cut = t.find(|c: char| !(c.is_ascii_digit() || c == '.'))?;
    let (num, unit) = t.split_at(cut);
    let n: f64 = num.parse().ok()?;
    let mult: f64 = match unit.to_ascii_lowercase().as_str() {
        "b" => 1.0,
        "kb" => 1e3,
        "mb" => 1e6,
        "gb" => 1e9,
        "tb" => 1e12,
        "pb" => 1e15,
        "kib" => 1024.0,
        "mib" => 1024.0 * 1024.0,
        "gib" => 1024.0 * 1024.0 * 1024.0,
        "tib" => 1024.0_f64.powi(4),
        _ => return None,
    };
    Some((n * mult).round() as u64)
}

/// "2026-11-20 02:30:48 +0000 UTC", "2026-10-05T07:43:02Z", "2026-11-06 01:44:01.839177459 +0100 CET",
/// "2026-11-06T01:44:01+07:00" into seconds since the epoch.
pub fn parse_time(s: &str) -> Option<i64> {
    let b = s.trim().as_bytes();
    let num = |from: usize, len: usize| -> Option<i64> {
        std::str::from_utf8(b.get(from..from + len)?)
            .ok()?
            .parse()
            .ok()
    };
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || !(b[10] == b' ' || b[10] == b'T') {
        return None;
    }
    let (y, m, d) = (num(0, 4)?, num(5, 2)?, num(8, 2)?);
    let (hh, mm, ss) = (num(11, 2)?, num(14, 2)?, num(17, 2)?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    let mut i = 19;
    if b.get(i) == Some(&b'.') {
        i += 1;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
    }
    while b.get(i) == Some(&b' ') {
        i += 1;
    }
    let mut off = 0i64;
    if let Some(&sign) = b.get(i) {
        if sign == b'+' || sign == b'-' {
            let digits: Vec<u8> = b[i + 1..]
                .iter()
                .copied()
                .filter(u8::is_ascii_digit)
                .take(4)
                .collect();
            if digits.len() == 4 {
                let v =
                    |k: usize| i64::from(digits[k] - b'0') * 10 + i64::from(digits[k + 1] - b'0');
                off = v(0) * 3600 + v(2) * 60;
                if sign == b'-' {
                    off = -off;
                }
            }
        }
    }
    // days from civil date (proleptic Gregorian)
    let (y2, m2) = if m <= 2 { (y - 1, m + 9) } else { (y, m - 3) };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * m2 + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hh * 3600 + mm * 60 + ss - off)
}

fn json_lines(out: &str) -> Vec<Value> {
    out.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
        .collect()
}

fn text(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

pub(crate) fn parse_images(out: &str) -> Vec<ImageRow> {
    json_lines(out)
        .iter()
        .filter_map(|v| {
            let id = text(v, "ID");
            if id.is_empty() {
                return None;
            }
            Some(ImageRow {
                id,
                repo: text(v, "Repository"),
                tag: text(v, "Tag"),
                size: parse_size(&text(v, "Size")).unwrap_or(0),
                created: parse_time(&text(v, "CreatedAt")).unwrap_or(0),
                in_use: false,
            })
        })
        .collect()
}

pub(crate) fn parse_containers(inspect_json: &str) -> Vec<ContainerRef> {
    let Ok(Value::Array(list)) = serde_json::from_str::<Value>(inspect_json) else {
        return vec![];
    };
    list.iter()
        .map(|c| ContainerRef {
            id: text(c, "Id"),
            name: text(c, "Name").trim_start_matches('/').to_string(),
            image_id: text(c, "Image"),
            image_name: c
                .pointer("/Config/Image")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            volumes: c
                .get("Mounts")
                .and_then(Value::as_array)
                .map(|m| {
                    m.iter()
                        .filter(|x| x.get("Type").and_then(Value::as_str) == Some("volume"))
                        .filter_map(|x| x.get("Name").and_then(Value::as_str))
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default(),
        })
        .collect()
}

// ---------------------------------------------------------------- the real thing

/// The `docker` command line client.
#[derive(Debug, Clone)]
pub struct CliDocker {
    pub bin: String,
}

impl Default for CliDocker {
    fn default() -> Self {
        CliDocker {
            bin: "docker".into(),
        }
    }
}

impl CliDocker {
    async fn run(&self, args: &[&str], limit: Duration) -> Result<String, DockerError> {
        let mut cmd = tokio::process::Command::new(&self.bin);
        cmd.args(args).kill_on_drop(true);
        let out = tokio::time::timeout(limit, cmd.output())
            .await
            .map_err(|_| DockerError(format!("docker {} timed out", args.first().unwrap_or(&""))))?
            .map_err(|e| DockerError(format!("cannot run {}: {e}", self.bin)))?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            let err = String::from_utf8_lossy(&out.stderr);
            Err(DockerError(err.trim().chars().take(500).collect()))
        }
    }
}

const QUICK: Duration = Duration::from_secs(60);
const SLOW: Duration = Duration::from_secs(300);

impl DockerApi for CliDocker {
    async fn list_images(&self) -> Result<Vec<ImageRow>, DockerError> {
        let out = self
            .run(&["images", "--no-trunc", "--format", "json"], QUICK)
            .await?;
        Ok(parse_images(&out))
    }

    async fn list_volumes(&self) -> Result<Vec<VolumeRow>, DockerError> {
        let out = self
            .run(&["volume", "ls", "--format", "json"], QUICK)
            .await?;
        let names: Vec<String> = json_lines(&out).iter().map(|v| text(v, "Name")).collect();
        if names.is_empty() {
            return Ok(vec![]);
        }
        // creation time: one inspect for all names (in chunks, to keep the command line short)
        let mut created = std::collections::HashMap::new();
        for chunk in names.chunks(100) {
            let mut args = vec!["volume", "inspect"];
            args.extend(chunk.iter().map(String::as_str));
            let j = self.run(&args, QUICK).await?;
            if let Ok(Value::Array(list)) = serde_json::from_str::<Value>(&j) {
                for v in list {
                    created.insert(
                        text(&v, "Name"),
                        parse_time(&text(&v, "CreatedAt")).unwrap_or(0),
                    );
                }
            }
        }
        // sizes: only `system df -v` knows them, and it takes a while on a big host
        let df = self
            .run(&["system", "df", "-v", "--format", "json"], SLOW)
            .await?;
        let mut sizes = std::collections::HashMap::new();
        if let Ok(v) = serde_json::from_str::<Value>(&df) {
            for x in v
                .get("Volumes")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                sizes.insert(text(x, "Name"), parse_size(&text(x, "Size")).unwrap_or(0));
            }
        }
        Ok(names
            .into_iter()
            .map(|n| VolumeRow {
                size: sizes.get(&n).copied().unwrap_or(0),
                created: created.get(&n).copied().unwrap_or(0),
                name: n,
                used_by: vec![],
            })
            .collect())
    }

    async fn build_cache(&self) -> Result<BuildCache, DockerError> {
        let out = self
            .run(&["system", "df", "--format", "json"], QUICK)
            .await?;
        Ok(json_lines(&out)
            .iter()
            .find(|v| text(v, "Type") == "Build Cache")
            .map(|v| BuildCache {
                total: parse_size(&text(v, "Size")).unwrap_or(0),
                reclaimable: parse_size(&text(v, "Reclaimable")).unwrap_or(0),
            })
            .unwrap_or_default())
    }

    async fn containers(&self) -> Result<Vec<ContainerRef>, DockerError> {
        let ids = self
            .run(&["ps", "-a", "--no-trunc", "--quiet"], QUICK)
            .await?;
        let ids: Vec<&str> = ids.split_whitespace().collect();
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let mut args = vec!["inspect", "--type", "container"];
        args.extend(ids);
        Ok(parse_containers(&self.run(&args, QUICK).await?))
    }

    async fn remove_image(&self, reference: &str) -> Result<(), DockerError> {
        self.run(&["rmi", reference], SLOW).await.map(|_| ())
    }

    async fn remove_volume(&self, name: &str) -> Result<(), DockerError> {
        self.run(&["volume", "rm", name], SLOW).await.map(|_| ())
    }

    async fn prune_build_cache(
        &self,
        until_hours: u64,
        keep_bytes: u64,
    ) -> Result<u64, DockerError> {
        let until = format!("until={until_hours}h");
        let keep = keep_bytes.to_string();
        let first = ["builder", "prune", "--force", "--filter", &until];
        let mut args: Vec<&str> = first.to_vec();
        args.extend(["--reserved-space", &keep]);
        let out = match self.run(&args, SLOW).await {
            // older Docker: the flag had another name
            Err(e) if e.0.contains("unknown flag") => {
                let mut old: Vec<&str> = first.to_vec();
                old.extend(["--keep-storage", &keep]);
                self.run(&old, SLOW).await?
            }
            r => r?,
        };
        Ok(out
            .lines()
            .find_map(|l| l.strip_prefix("Total:"))
            .and_then(parse_size)
            .unwrap_or(0))
    }
}

// ---------------------------------------------------------------- the fake

/// What the fake has been asked to do, in order: `rmi <ref>`, `volume rm <name>`, `prune <hours>h keep <bytes>`.
#[derive(Debug, Default)]
pub struct FakeState {
    pub images: Vec<ImageRow>,
    pub volumes: Vec<VolumeRow>,
    pub build_cache: BuildCache,
    pub containers: Vec<ContainerRef>,
    pub calls: Vec<String>,
    /// References or names whose removal fails with this message.
    pub failures: Vec<(String, String)>,
    /// Make the fake refuse what real Docker would refuse (an image a container uses). Off by default so a
    /// test can prove the cleaner's own checks, not Docker's.
    pub refuse_in_use: bool,
    /// A new container appears at this call number (counting removals), to test the re-check.
    pub spawn_at: Option<(usize, ContainerRef)>,
}

#[derive(Debug, Clone, Default)]
pub struct FakeDocker(pub Arc<Mutex<FakeState>>);

impl FakeDocker {
    pub fn with<R>(&self, f: impl FnOnce(&mut FakeState) -> R) -> R {
        f(&mut self.0.lock().unwrap())
    }
    /// The `rmi`, `volume rm` and `prune` calls made so far.
    pub fn calls(&self) -> Vec<String> {
        self.with(|s| s.calls.clone())
    }
}

impl DockerApi for FakeDocker {
    async fn list_images(&self) -> Result<Vec<ImageRow>, DockerError> {
        Ok(self.with(|s| s.images.clone()))
    }
    async fn list_volumes(&self) -> Result<Vec<VolumeRow>, DockerError> {
        Ok(self.with(|s| s.volumes.clone()))
    }
    async fn build_cache(&self) -> Result<BuildCache, DockerError> {
        Ok(self.with(|s| s.build_cache))
    }
    async fn containers(&self) -> Result<Vec<ContainerRef>, DockerError> {
        Ok(self.with(|s| s.containers.clone()))
    }
    async fn remove_image(&self, reference: &str) -> Result<(), DockerError> {
        self.with(|s| {
            s.calls.push(format!("rmi {reference}"));
            if let Some((n, c)) = s.spawn_at.clone() {
                if s.calls.len() > n {
                    s.containers.push(c);
                    s.spawn_at = None;
                }
            }
            if let Some((_, msg)) = s.failures.iter().find(|(r, _)| r == reference) {
                return Err(DockerError(msg.clone()));
            }
            let by_id = reference.starts_with("sha256:");
            let hit: Vec<usize> = s
                .images
                .iter()
                .enumerate()
                .filter(|(_, i)| {
                    if by_id {
                        i.id == reference
                    } else {
                        i.reference() == reference
                    }
                })
                .map(|(n, _)| n)
                .collect();
            if hit.is_empty() {
                return Err(DockerError(format!("No such image: {reference}")));
            }
            let id = s.images[hit[0]].id.clone();
            if s.refuse_in_use && s.containers.iter().any(|c| c.image_id == id) {
                return Err(DockerError(format!(
                    "conflict: unable to remove repository reference (must force) - container uses {id}"
                )));
            }
            let tagged = s.images.iter().filter(|i| i.id == id && i.tagged()).count();
            if by_id && tagged > 1 {
                return Err(DockerError(format!(
                    "conflict: unable to delete {id} (must be forced) - image is referenced in multiple repositories"
                )));
            }
            let first = hit[0];
            s.images.remove(first);
            Ok(())
        })
    }
    async fn remove_volume(&self, name: &str) -> Result<(), DockerError> {
        self.with(|s| {
            s.calls.push(format!("volume rm {name}"));
            if let Some((_, msg)) = s.failures.iter().find(|(r, _)| r == name) {
                return Err(DockerError(msg.clone()));
            }
            if s.refuse_in_use
                && s.containers
                    .iter()
                    .any(|c| c.volumes.iter().any(|v| v == name))
            {
                return Err(DockerError(format!("volume is in use - [{name}]")));
            }
            let before = s.volumes.len();
            s.volumes.retain(|v| v.name != name);
            if s.volumes.len() == before {
                return Err(DockerError(format!("No such volume: {name}")));
            }
            Ok(())
        })
    }
    async fn prune_build_cache(
        &self,
        until_hours: u64,
        keep_bytes: u64,
    ) -> Result<u64, DockerError> {
        self.with(|s| {
            s.calls
                .push(format!("prune {until_hours}h keep {keep_bytes}"));
            let freed = s
                .build_cache
                .total
                .saturating_sub(keep_bytes)
                .min(s.build_cache.reclaimable);
            s.build_cache.total -= freed;
            s.build_cache.reclaimable -= freed;
            Ok(freed)
        })
    }
}

/// Either client, so the daemon's settings can hold one without a trait object.
#[derive(Debug, Clone)]
pub enum AnyDocker {
    Cli(CliDocker),
    Fake(FakeDocker),
}

impl Default for AnyDocker {
    fn default() -> Self {
        AnyDocker::Cli(CliDocker::default())
    }
}

macro_rules! either {
    ($self:ident, $d:ident => $call:expr) => {
        match $self {
            AnyDocker::Cli($d) => $call,
            AnyDocker::Fake($d) => $call,
        }
    };
}

impl DockerApi for AnyDocker {
    async fn list_images(&self) -> Result<Vec<ImageRow>, DockerError> {
        either!(self, d => d.list_images().await)
    }
    async fn list_volumes(&self) -> Result<Vec<VolumeRow>, DockerError> {
        either!(self, d => d.list_volumes().await)
    }
    async fn build_cache(&self) -> Result<BuildCache, DockerError> {
        either!(self, d => d.build_cache().await)
    }
    async fn containers(&self) -> Result<Vec<ContainerRef>, DockerError> {
        either!(self, d => d.containers().await)
    }
    async fn remove_image(&self, reference: &str) -> Result<(), DockerError> {
        either!(self, d => d.remove_image(reference).await)
    }
    async fn remove_volume(&self, name: &str) -> Result<(), DockerError> {
        either!(self, d => d.remove_volume(name).await)
    }
    async fn prune_build_cache(&self, h: u64, k: u64) -> Result<u64, DockerError> {
        either!(self, d => d.prune_build_cache(h, k).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_sizes_docker_prints() {
        assert_eq!(parse_size("1.03GB"), Some(1_030_000_000));
        assert_eq!(parse_size("572.6MB"), Some(572_600_000));
        assert_eq!(parse_size("20.5kB"), Some(20_500));
        assert_eq!(parse_size("0B"), Some(0));
        assert_eq!(parse_size("111GB (70%)"), Some(111_000_000_000));
        assert_eq!(parse_size("N/A"), None);
        assert_eq!(parse_size(""), None);
    }

    #[test]
    fn reads_the_times_docker_prints() {
        // 2026-11-20 00:00:00 UTC is day 20_777 since the epoch
        let midnight = 20_777 * 86_400;
        assert_eq!(parse_time("2026-11-20 00:00:00 +0000 UTC"), Some(midnight));
        assert_eq!(parse_time("2026-11-20T00:00:00Z"), Some(midnight));
        assert_eq!(
            parse_time("2026-11-20 02:30:48 +0000 UTC"),
            Some(midnight + 9048)
        );
        assert_eq!(
            parse_time("2026-11-20 01:00:00.839177459 +0100 CET"),
            Some(midnight)
        );
        assert_eq!(parse_time("2026-11-20T07:00:00+07:00"), Some(midnight));
        assert_eq!(parse_time("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_time("garbage"), None);
        assert_eq!(parse_time("2026-13-20 00:00:00 +0000 UTC"), None);
    }

    #[test]
    fn reads_image_rows_and_containers() {
        let rows = parse_images(
            "{\"ID\":\"sha256:aa\",\"Repository\":\"ghcr.io/x/webapp\",\"Tag\":\"staging-1\",\"Size\":\"1.03GB\",\"CreatedAt\":\"2026-11-20 02:30:48 +0000 UTC\"}\n\
             {\"ID\":\"sha256:bb\",\"Repository\":\"<none>\",\"Tag\":\"<none>\",\"Size\":\"20MB\",\"CreatedAt\":\"2026-10-01 00:00:00 +0000 UTC\"}\n\
             not json\n",
        );
        assert_eq!(rows.len(), 2);
        assert!(rows[0].tagged() && !rows[1].tagged());
        assert_eq!(rows[0].reference(), "ghcr.io/x/webapp:staging-1");
        assert_eq!(rows[1].reference(), "sha256:bb");
        let c = parse_containers(
            r#"[{"Id":"c1","Name":"/web","Image":"sha256:aa","Config":{"Image":"webapp:x"},
                 "Mounts":[{"Type":"volume","Name":"data"},{"Type":"bind","Name":""}]}]"#,
        );
        assert_eq!(c[0].name, "web");
        assert_eq!(c[0].volumes, vec!["data"]);
        assert_eq!(c[0].image_name, "webapp:x");
    }

    #[test]
    fn a_volume_is_anonymous_only_with_a_64_hex_name() {
        let v = |n: &str| VolumeRow {
            name: n.into(),
            size: 0,
            created: 0,
            used_by: vec![],
        };
        assert!(v(&"ab12".repeat(16)).anonymous());
        assert!(!v("project_db-data").anonymous());
        assert!(!v(&"zz".repeat(32)).anonymous());
    }

    #[tokio::test]
    async fn the_inventory_marks_what_containers_hold() {
        let f = FakeDocker::default();
        f.with(|s| {
            s.images = vec![
                ImageRow {
                    id: "sha256:a".into(),
                    repo: "r".into(),
                    tag: "1".into(),
                    size: 5,
                    created: 1,
                    in_use: false,
                },
                ImageRow {
                    id: "sha256:b".into(),
                    repo: "r".into(),
                    tag: "2".into(),
                    size: 5,
                    created: 2,
                    in_use: false,
                },
            ];
            s.volumes = vec![VolumeRow {
                name: "v".into(),
                size: 1,
                created: 1,
                used_by: vec![],
            }];
            s.containers = vec![ContainerRef {
                id: "c".into(),
                name: "web".into(),
                image_id: "sha256:a".into(),
                image_name: "r:1".into(),
                volumes: vec!["v".into()],
            }];
        });
        let inv = Inventory::collect(&f).await.unwrap();
        assert!(inv.images[0].in_use && !inv.images[1].in_use);
        assert_eq!(inv.volumes[0].used_by, vec!["web"]);
    }

    #[tokio::test]
    async fn the_fake_refuses_what_docker_refuses() {
        let f = FakeDocker::default();
        f.with(|s| {
            s.images = vec![
                ImageRow {
                    id: "sha256:a".into(),
                    repo: "r".into(),
                    tag: "1".into(),
                    size: 5,
                    created: 1,
                    in_use: false,
                },
                ImageRow {
                    id: "sha256:a".into(),
                    repo: "r".into(),
                    tag: "2".into(),
                    size: 5,
                    created: 1,
                    in_use: false,
                },
            ];
        });
        // two tags: removing by id needs force, removing by tag works
        assert!(f.remove_image("sha256:a").await.is_err());
        assert!(f.remove_image("r:1").await.is_ok());
        assert!(f.remove_image("sha256:a").await.is_ok());
        assert_eq!(f.calls().len(), 3);
    }
}
