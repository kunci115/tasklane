//! Repository environments: the image a repository's developer runs in, with the runtime and the
//! dependencies its tests need (docs/design/09-repository-environments.md).
//!
//! The image is built outside the sandbox, in a builder container on an internal Docker network whose
//! only way out is an allowlist proxy to the package index, from the dependency files of the base
//! branch only, with no secret in it. It is committed as `tasklane-env/<repo>:<hash>`, where the hash
//! covers the recipe, the base image and the file contents, so the same inputs give the same tag.
//! Off unless `TASKLANE_ENV_NETWORK` and `TASKLANE_ENV_PROXY` are set and a person turns a repository on.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::process::Command;
use tokio::sync::watch;

use crate::{Error, Orchestrator};

/// Bumped when what a build does changes, so every environment is rebuilt.
pub const RECIPE_VERSION: u32 = 1;

/// Run inside the builder container as root: Debian's Python, a virtual environment with the
/// dependencies and the test runner. `$1` is the proxy; it is exported for this script only and the
/// apt setting that names it is removed again, so neither ends up in the image.
const BUILD_SCRIPT: &str = r#"set -eu
proxy="$1"
export HTTPS_PROXY="$proxy" https_proxy="$proxy"
sed -i 's|http://|https://|g' /etc/apt/sources.list.d/debian.sources 2>/dev/null || sed -i 's|http://|https://|g' /etc/apt/sources.list
printf 'Acquire::https::Proxy "%s";\n' "$proxy" > /etc/apt/apt.conf.d/99proxy
apt-get update -q
apt-get install -y -q --no-install-recommends python3 python3-venv python3-pip
python3 -m venv /opt/venv
/opt/venv/bin/pip install -q --no-cache-dir -r /deps/requirements.txt pytest
rm -f /etc/apt/apt.conf.d/99proxy
rm -rf /var/lib/apt/lists/* /root/.cache
/opt/venv/bin/python --version
"#;

const PATH_WITH_ENV: &str =
    "/opt/venv/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

#[derive(Debug, Clone)]
pub struct EnvConfig {
    /// The internal Docker network builds run on (`TASKLANE_ENV_NETWORK`).
    pub network: String,
    /// The allowlist proxy on that network, `http://host:port` (`TASKLANE_ENV_PROXY`).
    pub proxy: String,
    /// The sandbox image environments are built on top of.
    pub base_image: String,
    pub docker_bin: String,
    pub build_timeout: Duration,
    /// An image larger than this is removed and the build fails.
    pub max_bytes: u64,
    /// How often the loop looks for work.
    pub check_every: Duration,
    /// A ready environment is compared with the base branch this often.
    pub recheck_secs: i64,
    /// A failed build is tried again after this long (a person can ask sooner).
    pub retry_failed_secs: i64,
}

impl Default for EnvConfig {
    fn default() -> Self {
        EnvConfig {
            network: String::new(),
            proxy: String::new(),
            base_image: String::new(),
            docker_bin: "docker".into(),
            build_timeout: Duration::from_secs(600),
            max_bytes: 3_000_000_000,
            check_every: Duration::from_secs(20),
            recheck_secs: 600,
            retry_failed_secs: 1800,
        }
    }
}

impl EnvConfig {
    pub fn from_vars(vars: &HashMap<String, String>) -> Result<EnvConfig, String> {
        let get = |k: &str| {
            vars.get(k)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let mut c = EnvConfig {
            network: get("TASKLANE_ENV_NETWORK").unwrap_or_default(),
            proxy: get("TASKLANE_ENV_PROXY").unwrap_or_default(),
            base_image: get("TASKLANE_SANDBOX_IMAGE").unwrap_or_default(),
            ..EnvConfig::default()
        };
        if let Some(b) = get("TASKLANE_DOCKER_BIN") {
            c.docker_bin = b;
        }
        if !c.proxy.is_empty() && !proxy_ok(&c.proxy) {
            return Err("TASKLANE_ENV_PROXY must look like http://host:port".into());
        }
        if let Some(v) = get("TASKLANE_ENV_BUILD_SECS") {
            c.build_timeout = Duration::from_secs(
                v.parse::<u64>()
                    .ok()
                    .filter(|n| (30..=7200).contains(n))
                    .ok_or("TASKLANE_ENV_BUILD_SECS is a number of seconds from 30 to 7200")?,
            );
        }
        if let Some(v) = get("TASKLANE_ENV_MAX_GB") {
            let gb = v
                .parse::<u64>()
                .ok()
                .filter(|n| (1..=50).contains(n))
                .ok_or("TASKLANE_ENV_MAX_GB is a whole number of gigabytes from 1 to 50")?;
            c.max_bytes = gb * 1_000_000_000;
        }
        Ok(c)
    }

    /// Builds are possible: a network, a proxy and a base image are known.
    pub fn enabled(&self) -> bool {
        !self.network.is_empty() && !self.proxy.is_empty() && !self.base_image.is_empty()
    }
}

fn proxy_ok(p: &str) -> bool {
    let Some(rest) = p.strip_prefix("http://") else {
        return false;
    };
    let Some((host, port)) = rest.rsplit_once(':') else {
        return false;
    };
    !host.is_empty()
        && host.len() <= 100
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        && (2..=5).contains(&port.len())
        && port.bytes().all(|b| b.is_ascii_digit())
}

/// Something the sandbox must find inside the checkout that lives in the image: a PHP project's `vendor`, which its
/// own code requires by a path under its root. Copied in when a developer run starts.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EnvLink {
    /// Where it is in the image: always under `/opt/env/`.
    pub src: String,
    /// Where it goes in the checkout, relative to the repository root.
    pub dst: String,
}

/// What a repository needs, worked out from the files of its base branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recipe {
    pub language: &'static str,
    /// The dependency files as the base branch has them: (name, text). They are what the build is made from.
    pub files: Vec<(String, String)>,
    pub test_command: String,
    /// The script the builder runs as root (`$1` is the proxy).
    pub script: String,
    /// `KEY=VALUE` lines the committed image gets as `ENV`.
    pub env: Vec<String>,
    pub links: Vec<EnvLink>,
}

/// The files read to work out a recipe, by language.
pub fn recipe_files() -> Vec<&'static str> {
    let mut v = vec!["requirements.txt"];
    v.extend(crate::envs_php::FILES);
    v.extend(crate::envs_node::FILES);
    v
}

/// The recipe for a repository, or the plain reason there is none. `names` are the entries at the root. Python or PHP
/// decide the first part; a Node project (at the root or in `frontend/`) is added to it, or stands alone.
/// Cost: O(n) in the dependency files (one pass each, see `check_requirements`, `envs_php::detect` and
/// `envs_node::detect`) plus O(F) membership tests over the F root entries, a constant number of them.
pub fn detect(names: &[String], files: &BTreeMap<String, String>) -> Result<Recipe, String> {
    crate::envs_node::combine(
        detect_main(names, files),
        crate::envs_node::detect(names, files),
    )
}

fn detect_main(names: &[String], files: &BTreeMap<String, String>) -> Result<Recipe, String> {
    let has = |n: &str| names.iter().any(|x| x == n);
    if let Some(req) = files.get("requirements.txt") {
        check_requirements(req)?;
        if !(has("tests") || has("test") || has("pytest.ini") || has("tox.ini")) {
            return Err(
                "no tests found (a tests folder or a pytest.ini): there is nothing to run in an environment"
                    .into(),
            );
        }
        return Ok(Recipe {
            language: "python",
            files: vec![("requirements.txt".into(), req.clone())],
            test_command: "python -m pytest -q".into(),
            script: BUILD_SCRIPT.to_string(),
            env: vec![
                format!("PATH={PATH_WITH_ENV}"),
                "PYTHONDONTWRITEBYTECODE=1".into(),
            ],
            links: vec![],
        });
    }
    if files.contains_key("composer.json") {
        return crate::envs_php::detect(names, files);
    }
    for (file, what) in [
        ("pyproject.toml", "a pyproject.toml project"),
        ("Pipfile", "a Pipfile project"),
        ("Cargo.toml", "a Rust project"),
        ("go.mod", "a Go project"),
    ] {
        if has(file) {
            return Err(format!(
                "this is {what}; only Python with a requirements.txt, PHP with a composer.json and Node with a package-lock.json are supported so far"
            ));
        }
    }
    Err("no dependency file found; only Python with a requirements.txt, PHP with a composer.json and Node with a package-lock.json are supported so far".into())
}

/// A requirements file the build can use: only names from the package index. Cost: O(n) in its size, one pass over
/// the lines, bounded at 200 000 bytes before it is read. Anything that points at an
/// address, a path, another file or another index cannot work behind the allowlist proxy, so it is
/// refused now with a clear reason instead of failing in the middle of a build.
pub fn check_requirements(text: &str) -> Result<(), String> {
    if text.len() > 200_000 {
        return Err("requirements.txt is too large".into());
    }
    for (i, raw) in text.lines().enumerate() {
        let line = match raw.find(" #") {
            Some(p) => &raw[..p],
            None => raw,
        }
        .trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let n = i + 1;
        let lower = line.to_ascii_lowercase();
        if line.contains("://") || lower.contains(" @ ") || lower.starts_with("git+") {
            return Err(format!(
                "requirements.txt line {n} names an address; the build can reach only the package index"
            ));
        }
        if line.starts_with('-') && !lower.starts_with("--hash") {
            let word = line.split_whitespace().next().unwrap_or("-");
            let word: String = word.chars().take(24).collect();
            return Err(format!(
                "requirements.txt line {n} is an option ({word}); options are not supported in an environment"
            ));
        }
    }
    Ok(())
}

/// The tag suffix: the same recipe, base image and files always give the same one. Cost: O(total bytes of the files
/// and the script), one SHA-256 pass.
pub fn dep_hash(recipe: &Recipe, base_id: &str) -> String {
    let mut h = Sha256::new();
    h.update(format!(
        "tasklane-env {RECIPE_VERSION}\n{}\n{base_id}\n",
        recipe.language
    ));
    h.update(recipe.script.as_bytes());
    for e in &recipe.env {
        h.update(format!("\nenv {e}"));
    }
    for l in &recipe.links {
        h.update(format!("\nlink {} {}", l.src, l.dst));
    }
    for (n, t) in &recipe.files {
        h.update(format!("\n{n}\n{}\n", t.len()));
        h.update(t.as_bytes());
    }
    format!("{:x}", h.finalize())[..16].to_string()
}

/// `tasklane-env/<owner>-<repo>:<hash>`; the engine accepts only names of this shape. Cost: O(|service|), at most 80
/// characters kept.
pub fn image_name(service: &str, hash: &str) -> String {
    let slug: String = service
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let slug = slug.trim_start_matches(|c: char| !c.is_ascii_alphanumeric());
    let slug: String = slug.chars().take(80).collect();
    format!("tasklane-env/{slug}:{hash}")
}

fn tail(s: &str, n: usize) -> String {
    let t = s.trim();
    let skip = t.chars().count().saturating_sub(n);
    t.chars().skip(skip).collect()
}

async fn docker(bin: &str, args: &[&str], limit: Duration) -> Result<String, String> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    match tokio::time::timeout(limit, cmd.output()).await {
        Err(_) => Err(format!(
            "docker {} timed out",
            args.first().copied().unwrap_or("")
        )),
        Ok(Err(e)) => Err(format!("cannot run {bin}: {e}")),
        Ok(Ok(o)) if o.status.success() => Ok(String::from_utf8_lossy(&o.stdout).into_owned()),
        Ok(Ok(o)) => Err(tail(
            &format!(
                "{}\n{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            ),
            1500,
        )),
    }
}

const QUICK: Duration = Duration::from_secs(60);

/// The size of an image if it exists on this host.
async fn image_size(bin: &str, tag: &str) -> Option<u64> {
    docker(
        bin,
        &["image", "inspect", "--format", "{{.Size}}", tag],
        QUICK,
    )
    .await
    .ok()
    .and_then(|s| s.trim().parse().ok())
}

async fn build_in(
    cfg: &EnvConfig,
    dir: &Path,
    name: &str,
    tag: &str,
    recipe: &Recipe,
) -> Result<u64, String> {
    let bin = cfg.docker_bin.as_str();
    let inspect = docker(
        bin,
        &[
            "image",
            "inspect",
            "--format",
            "{{.Config.User}}\n{{json .Config.Entrypoint}}\n{{json .Config.Cmd}}",
            &cfg.base_image,
        ],
        QUICK,
    )
    .await
    .map_err(|e| format!("the base image {} cannot be read: {e}", cfg.base_image))?;
    let mut lines = inspect.lines();
    let user = lines.next().unwrap_or("").trim().to_string();
    let json_or_empty = |l: Option<&str>| match l.map(str::trim) {
        Some(v) if v.starts_with('[') => v.to_string(),
        _ => "[]".to_string(),
    };
    let entrypoint = json_or_empty(lines.next());
    let cmd = json_or_empty(lines.next());

    let mount = format!("{}:/deps:ro", dir.display());
    docker(
        bin,
        &[
            "run",
            "--name",
            name,
            "--network",
            &cfg.network,
            "--user",
            "0",
            "--cap-drop",
            "ALL",
            "--cap-add",
            "CHOWN",
            "--cap-add",
            "DAC_OVERRIDE",
            "--cap-add",
            "FOWNER",
            "--cap-add",
            "SETGID",
            "--cap-add",
            "SETUID",
            "--security-opt",
            "no-new-privileges",
            "--memory",
            "2g",
            "--cpus",
            "2",
            "--pids-limit",
            "512",
            "-v",
            &mount,
            "--entrypoint",
            "sh",
            &cfg.base_image,
            "/deps/build.sh",
            &cfg.proxy,
        ],
        cfg.build_timeout,
    )
    .await?;

    let mut commit: Vec<String> = vec!["commit".into()];
    let mut change = |c: String| {
        commit.push("--change".into());
        commit.push(c);
    };
    for e in &recipe.env {
        change(format!("ENV {e}"));
    }
    if !user.is_empty() {
        change(format!("USER {user}"));
    }
    change(format!("ENTRYPOINT {entrypoint}"));
    change(format!("CMD {cmd}"));
    commit.push(name.to_string());
    commit.push(tag.to_string());
    let args: Vec<&str> = commit.iter().map(String::as_str).collect();
    docker(bin, &args, Duration::from_secs(300)).await?;

    let size = image_size(bin, tag)
        .await
        .ok_or_else(|| "the image was committed but cannot be read".to_string())?;
    if size > cfg.max_bytes {
        let _ = docker(bin, &["rmi", tag], QUICK).await;
        return Err(format!(
            "the image is {} MB, more than the limit of {} MB",
            size / 1_000_000,
            cfg.max_bytes / 1_000_000
        ));
    }
    Ok(size)
}

/// Build the image for `recipe` as `tag`. Always removes the builder container and its files.
async fn build(
    cfg: &EnvConfig,
    data_dir: &Path,
    tag: &str,
    recipe: &Recipe,
) -> Result<u64, String> {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = data_dir.join("envs").join(format!("build-{nonce}"));
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755));
    }
    let name = format!("tasklane-envbuild-{nonce}");
    let written = (|| -> std::io::Result<()> {
        for (n, t) in &recipe.files {
            if let Some(parent) = Path::new(n).parent() {
                std::fs::create_dir_all(dir.join(parent))?; // `frontend/package.json` goes in `frontend/`
            }
            std::fs::write(dir.join(n), t)?;
        }
        std::fs::write(dir.join("build.sh"), &recipe.script)
    })();
    let result = match written {
        Ok(()) => build_in(cfg, &dir, &name, tag, recipe).await,
        Err(e) => Err(format!("cannot write the build files: {e}")),
    };
    let _ = docker(&cfg.docker_bin, &["rm", "-f", &name], QUICK).await;
    let _ = std::fs::remove_dir_all(&dir);
    result
}

/// What a developer run uses for a repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvRun {
    pub image: String,
    pub test_command: String,
    /// What the sandbox copies from the image into the checkout before the agent starts.
    pub links: Vec<EnvLink>,
}

impl Orchestrator {
    /// The ready environment of a repository, if there is one and its image is still on this host.
    /// Cost: one indexed query and one `docker image inspect`: O(1) per developer run.
    /// An image that was removed (by the cleaner or a person) sends the repository back to the queue and
    /// this run goes on in the global image.
    pub async fn env_for_run(&self, service: &str) -> Option<EnvRun> {
        if !self.cfg.envs.enabled() {
            return None;
        }
        let row: Option<(i64, String, String, serde_json::Value)> = sqlx::query_as(
            "SELECT e.service_id, e.image, e.test_command, e.links FROM repo_envs e JOIN services s ON s.id = e.service_id
             WHERE s.source = $1 AND s.external_id = $2 AND e.enabled AND e.state = 'ready'
               AND e.image IS NOT NULL AND e.test_command IS NOT NULL",
        )
        .bind(&self.cfg.source_name)
        .bind(service)
        .fetch_optional(&self.pool)
        .await
        .ok()
        .flatten();
        let (id, image, test_command, links) = row?;
        if image_size(&self.cfg.envs.docker_bin, &image)
            .await
            .is_none()
        {
            let _ = sqlx::query(
                "UPDATE repo_envs SET state = 'queued', updated_at = now() WHERE service_id = $1 AND state = 'ready'",
            )
            .bind(id)
            .execute(&self.pool)
            .await;
            return None;
        }
        Some(EnvRun {
            image,
            test_command,
            links: serde_json::from_value(links).unwrap_or_default(),
        })
    }

    /// Cost per tick: one UPDATE and one SELECT over the R repositories that have an environment (R is the number of
    /// repositories someone turned it on for, a handful), then at most one build; O(R) when quiet.
    /// One look at the repositories that need an environment: builds one at a time, so a quiet loop costs
    /// nothing and several daemons cannot build the same one twice (a row is claimed with an update).
    pub async fn envs_tick(&self) {
        let cfg = &self.cfg.envs;
        if !cfg.enabled() {
            return;
        }
        // a build that stopped without saying so (the daemon was killed) goes back to the queue
        let _ = sqlx::query(
            "UPDATE repo_envs SET state = 'queued', updated_at = now()
             WHERE state = 'building' AND updated_at < now() - interval '30 minutes'",
        )
        .execute(&self.pool)
        .await;
        let row: Option<(i64, String, Value, Value, String)> = sqlx::query_as(
            "SELECT e.service_id, s.external_id, s.facts, s.agent_profile, e.state
             FROM repo_envs e JOIN services s ON s.id = e.service_id
             WHERE e.enabled AND NOT s.archived AND s.source = $1 AND (
                   e.state = 'queued'
                OR (e.state IN ('ready', 'unsupported')
                    AND (e.checked_at IS NULL OR e.checked_at < now() - make_interval(secs => $2)))
                OR (e.state = 'failed'
                    AND (e.checked_at IS NULL OR e.checked_at < now() - make_interval(secs => $3))))
             ORDER BY e.updated_at LIMIT 1",
        )
        .bind(&self.cfg.source_name)
        .bind(cfg.recheck_secs as f64)
        .bind(cfg.retry_failed_secs as f64)
        .fetch_optional(&self.pool)
        .await
        .ok()
        .flatten();
        let Some((id, service, facts, profile, was)) = row else {
            return;
        };
        let claimed = sqlx::query(
            "UPDATE repo_envs SET state = 'building', updated_at = now() WHERE service_id = $1 AND state = $2",
        )
        .bind(id)
        .bind(&was)
        .execute(&self.pool)
        .await
        .map(|r| r.rows_affected())
        .unwrap_or(0);
        if claimed == 0 {
            return;
        }
        if let Err(e) = self.env_refresh(id, &service, &facts, &profile, &was).await {
            eprintln!("env {service}: {e}");
            let _ = sqlx::query(
                "UPDATE repo_envs SET state = CASE WHEN $2 = 'ready' THEN 'ready' ELSE 'failed' END,
                        error = left($3, 1500), checked_at = now(), updated_at = now() WHERE service_id = $1",
            )
            .bind(id)
            .bind(&was)
            .bind(e.to_string())
            .execute(&self.pool)
            .await;
        }
    }

    async fn env_refresh(
        &self,
        id: i64,
        service: &str,
        facts: &Value,
        profile: &Value,
        was: &str,
    ) -> Result<(), Error> {
        let cfg = &self.cfg.envs;
        let token = self
            .source
            .call(
                "mint_run_token",
                json!({"service": service, "permissions": ["contents:read"], "ttl_secs": self.cfg.token_ttl_secs}),
                self.cfg.call_timeout,
            )
            .await?;
        let token = token
            .get("token")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::BadOutput("mint_run_token without token".into()))?
            .to_string();
        let url = self
            .source
            .call(
                "repo_url",
                json!({"service": service, "token": token}),
                self.cfg.call_timeout,
            )
            .await?;
        let url = url
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::BadOutput("repo_url without url".into()))?
            .to_string();
        let base = crate::branch::wanted_base(profile, facts);
        let (sha, names, files) = self
            .ws
            .read_root(service, &url, &base, &recipe_files())
            .await?;

        let recipe = match detect(&names, &files) {
            Ok(r) => r,
            Err(why) => {
                self.env_set(id, "unsupported", None, Some(&why), &sha, None)
                    .await?;
                return Ok(());
            }
        };
        let base_id = docker(
            &cfg.docker_bin,
            &["image", "inspect", "--format", "{{.Id}}", &cfg.base_image],
            QUICK,
        )
        .await
        .map_err(|e| {
            Error::Git(format!(
                "the base image {} cannot be read: {e}",
                cfg.base_image
            ))
        })?;
        let hash = dep_hash(&recipe, base_id.trim());
        let tag = image_name(service, &hash);

        if let Some(size) = image_size(&cfg.docker_bin, &tag).await {
            self.env_set(
                id,
                "ready",
                Some((&recipe, &hash, &tag, size)),
                None,
                &sha,
                None,
            )
            .await?;
            return Ok(());
        }
        let started = std::time::Instant::now();
        match build(cfg, &self.cfg.data_dir, &tag, &recipe).await {
            Ok(size) => {
                self.env_set(
                    id,
                    "ready",
                    Some((&recipe, &hash, &tag, size)),
                    None,
                    &sha,
                    Some(true),
                )
                .await?;
                let _ = sqlx::query(
                    "INSERT INTO audit_events (actor, action, detail) VALUES ('orchestrator', 'env.built', $1)",
                )
                .bind(json!({"service": service, "image": tag, "bytes": size, "secs": started.elapsed().as_secs()}))
                .execute(&self.pool)
                .await;
            }
            Err(why) => {
                // a repository that had an environment keeps it; a first build that failed says why
                let keep = if was == "ready" { "ready" } else { "failed" };
                self.env_set(id, keep, None, Some(&why), &sha, None).await?;
                let _ = sqlx::query(
                    "INSERT INTO audit_events (actor, action, detail) VALUES ('orchestrator', 'env.failed', $1)",
                )
                .bind(json!({"service": service, "reason": tail(&why, 400)}))
                .execute(&self.pool)
                .await;
            }
        }
        Ok(())
    }

    async fn env_set(
        &self,
        id: i64,
        state: &str,
        built: Option<(&Recipe, &str, &str, u64)>,
        error: Option<&str>,
        sha: &str,
        just_built: Option<bool>,
    ) -> Result<(), Error> {
        let (language, test_command, hash, image, size, links) = match built {
            Some((r, h, t, s)) => (
                Some(r.language),
                Some(r.test_command.as_str()),
                Some(h),
                Some(t),
                Some(s as i64),
                Some(serde_json::to_value(&r.links).unwrap_or_default()),
            ),
            None => (None, None, None, None, None, None),
        };
        sqlx::query(
            "UPDATE repo_envs SET state = $2,
                    language = coalesce($3, language), test_command = coalesce($4, test_command),
                    dep_hash = coalesce($5, dep_hash), image = coalesce($6, image),
                    size_bytes = coalesce($7, size_bytes), base_sha = $8, error = left($9, 1500),
                    built_at = CASE WHEN $10 THEN now() ELSE built_at END, links = coalesce($11, links),
                    checked_at = now(), updated_at = now()
             WHERE service_id = $1",
        )
        .bind(id)
        .bind(state)
        .bind(language)
        .bind(test_command)
        .bind(hash)
        .bind(image)
        .bind(size)
        .bind(sha)
        .bind(error)
        .bind(just_built.unwrap_or(false))
        .bind(links)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The loop that keeps environments up to date. Does nothing unless builds are configured.
    pub fn spawn_envs(
        self: &Arc<Self>,
        stop: watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        let o = self.clone();
        let mut stop = stop;
        tokio::spawn(async move {
            if !o.cfg.envs.enabled() {
                return;
            }
            loop {
                o.envs_tick().await;
                if *stop.borrow() {
                    return;
                }
                tokio::select! {
                    _ = tokio::time::sleep(o.cfg.envs.check_every) => {},
                    _ = stop.changed() => return,
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn files(req: &str) -> BTreeMap<String, String> {
        BTreeMap::from([("requirements.txt".to_string(), req.to_string())])
    }

    #[test]
    fn python_with_requirements_and_tests_has_a_recipe() {
        let r = detect(
            &names(&["README.md", "requirements.txt", "tests"]),
            &files("fastapi>=0.1\n"),
        )
        .unwrap();
        assert_eq!(r.language, "python");
        assert_eq!(r.test_command, "python -m pytest -q");
        assert_eq!(
            r.files,
            vec![("requirements.txt".to_string(), "fastapi>=0.1\n".to_string())]
        );
    }

    #[test]
    fn without_tests_there_is_nothing_to_prepare() {
        let e = detect(&names(&["requirements.txt"]), &files("a\n")).unwrap_err();
        assert!(e.contains("no tests found"), "{e}");
    }

    #[test]
    fn other_kinds_of_repository_say_what_they_are() {
        let none = BTreeMap::new();
        for (file, word) in [
            ("Cargo.toml", "Rust"),
            ("go.mod", "Go"),
            ("pyproject.toml", "pyproject"),
        ] {
            let e = detect(&names(&[file, "tests"]), &none).unwrap_err();
            assert!(e.contains(word), "{file}: {e}");
        }
        assert!(detect(&names(&["README.md"]), &none)
            .unwrap_err()
            .contains("no dependency file"));
    }

    #[test]
    fn composer_routes_to_the_php_recipe_and_python_wins_when_both_exist() {
        let php = BTreeMap::from([
            ("composer.json".to_string(), r#"{"require":{}}"#.to_string()),
            (
                "composer.lock".to_string(),
                r#"{"packages":[]}"#.to_string(),
            ),
        ]);
        let r = detect(&names(&["composer.json", "composer.lock"]), &php).unwrap();
        assert_eq!(
            (r.language, r.test_command.as_str()),
            ("php", "/opt/env/bin/php-check")
        );
        let mut both = php.clone();
        both.insert("requirements.txt".into(), "a\n".into());
        let r = detect(
            &names(&[
                "composer.json",
                "composer.lock",
                "requirements.txt",
                "tests",
            ]),
            &both,
        )
        .unwrap();
        assert_eq!(r.language, "python");
        // the files read include the PHP ones
        let wanted = recipe_files();
        assert!(
            wanted.contains(&"requirements.txt")
                && wanted.contains(&"composer.lock")
                && wanted.contains(&".github/workflows/ci.yml")
        );
        // a different language, script or link is a different environment
        let p = detect(&names(&["composer.json", "composer.lock"]), &php).unwrap();
        assert_ne!(
            dep_hash(&p, "base"),
            dep_hash(
                &Recipe {
                    links: vec![],
                    ..p.clone()
                },
                "base"
            )
        );
        assert_ne!(
            dep_hash(&p, "base"),
            dep_hash(
                &Recipe {
                    script: format!("{}\n# x", p.script),
                    ..p.clone()
                },
                "base"
            )
        );
    }

    #[test]
    fn a_requirements_file_may_name_only_the_package_index() {
        assert!(check_requirements("fastapi>=0.115\nuvicorn[standard]>=0.30  # server\n# a comment\n\nrequests==2.0 \\\n    --hash=sha256:abc\n").is_ok());
        for (bad, why) in [
            ("git+https://github.com/x/y.git\n", "address"),
            ("pkg @ https://example.com/p.whl\n", "address"),
            ("--extra-index-url https://x.example/simple\n", "address"),
            ("-r other.txt\n", "option"),
            ("-e .\n", "option"),
            ("-c constraints.txt\n", "option"),
            ("--pre\n", "option"),
            ("ok==1\nbad==2 --index-url https://x\n", "address"),
        ] {
            let e = check_requirements(bad).unwrap_err();
            assert!(e.contains(why), "{bad:?}: {e}");
        }
        let e = check_requirements("fine==1\n-e .\n").unwrap_err();
        assert!(e.contains("line 2"), "{e}");
        assert!(
            !check_requirements("x==1\n--index-url https://user:pw@host/simple\n")
                .unwrap_err()
                .contains("pw")
        );
    }

    #[test]
    fn the_tag_follows_the_inputs_and_nothing_else() {
        let r = detect(&names(&["requirements.txt", "tests"]), &files("a==1\n")).unwrap();
        let h1 = dep_hash(&r, "sha256:base1");
        assert_eq!(h1, dep_hash(&r, "sha256:base1"));
        assert_eq!(h1.len(), 16);
        assert_ne!(
            h1,
            dep_hash(&r, "sha256:base2"),
            "a new base image is a new environment"
        );
        let r2 = detect(&names(&["requirements.txt", "tests"]), &files("a==2\n")).unwrap();
        assert_ne!(
            h1,
            dep_hash(&r2, "sha256:base1"),
            "a new dependency is a new environment"
        );
    }

    #[test]
    fn the_image_name_is_one_the_engine_accepts() {
        let n = image_name("acme/etl-service", "0123456789abcdef");
        assert_eq!(n, "tasklane-env/acme-etl-service:0123456789abcdef");
        let odd = image_name("Org/we ird_name!", "0123456789abcdef");
        assert!(odd.starts_with("tasklane-env/org-we-ird_name-:"), "{odd}");
        let long = image_name(&format!("o/{}", "x".repeat(300)), "0123456789abcdef");
        assert!(long.len() < 120, "{long}");
    }

    #[test]
    fn the_settings_are_checked() {
        let v = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<HashMap<_, _>>()
        };
        assert!(!EnvConfig::from_vars(&v(&[])).unwrap().enabled());
        let c = EnvConfig::from_vars(&v(&[
            ("TASKLANE_ENV_NETWORK", "tasklane-build"),
            ("TASKLANE_ENV_PROXY", "http://tasklane-build-egress:3128"),
            ("TASKLANE_SANDBOX_IMAGE", "tasklane-sandbox"),
        ]))
        .unwrap();
        assert!(c.enabled());
        for bad in [
            "https://x:1",
            "http://x",
            "http://x:3128/p",
            "x:3128",
            "http://a b:1",
        ] {
            assert!(
                EnvConfig::from_vars(&v(&[("TASKLANE_ENV_PROXY", bad)])).is_err(),
                "{bad}"
            );
        }
        assert!(EnvConfig::from_vars(&v(&[("TASKLANE_ENV_MAX_GB", "0")])).is_err());
        assert!(EnvConfig::from_vars(&v(&[("TASKLANE_ENV_BUILD_SECS", "5")])).is_err());
    }
}
