//! Repository environments: the image a repository's developer runs in, with the runtime and the
//! dependencies its tests need (docs/design/09-repository-environments.md).
//!
//! The image is built outside the sandbox, in a builder container on an internal Docker network whose
//! only way out is an allowlist proxy to the package index, from the dependency files of the base
//! branch only, with no secret in it. The one exception is a Go module that lives in another repository of the same
//! owner: its download needs a read-only token, which the build reads from a file of the folder it is given and which
//! is removed when the build ends and never reaches the image. The image is committed as
//! `tasklane-env/<repo>:<hash>`, where the hash covers the recipe, the base image and the file contents, so the same
//! inputs give the same tag.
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
    /// A Go module of another repository of the same owner on GitHub is fetched with a read-only token of its own
    /// (`TASKLANE_ENV_PRIVATE_MODULES`, on unless it says off).
    pub private_modules: bool,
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
            private_modules: true,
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
        if let Some(v) = get("TASKLANE_ENV_PRIVATE_MODULES") {
            c.private_modules = match v.to_ascii_lowercase().as_str() {
                "1" | "on" | "true" | "yes" => true,
                "0" | "off" | "false" | "no" => false,
                _ => return Err("TASKLANE_ENV_PRIVATE_MODULES is on or off".into()),
            };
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
    /// The repositories (`Owner/name`) the build reads with a read-only token of their own: the private Go modules.
    /// Empty for nearly every repository.
    pub private: Vec<String>,
}

/// The files read by name to work out a recipe: Python's and PHP's, which sit in the root.
pub fn recipe_files() -> Vec<&'static str> {
    let mut v = vec!["requirements.txt"];
    v.extend(crate::envs_php::FILES);
    v
}

/// The files looked for in the root and up to two directories below it: a Go module or a Node project may live in
/// `api/`, `web/` or `tools/extract/` as well as at the root (`Workspaces::read_root`).
pub fn discover_files() -> Vec<&'static str> {
    let mut v = Vec::new();
    v.extend(crate::envs_go::MANIFESTS);
    v.extend(crate::envs_node::MANIFESTS);
    v
}

/// The command that runs every check of an environment that has more than one language: each language's own, one after
/// the other, so one run shows everything that is wrong.
pub const ENV_CHECK: &str = "/opt/env/bin/env-check";

/// What a repository needs besides its first language (Python or PHP): a Go toolchain with its modules, or a Node
/// project's dependencies. Each part brings its own files, links, builder script and the command that checks it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    /// "go" or "node".
    pub kind: &'static str,
    /// Where the project is, relative to the root of the repository ("" for the root, and for a Go part, which holds
    /// every module the repository has).
    pub dir: String,
    /// What the build is made from, with the path each has in the repository (so `frontend/package.json`).
    pub files: Vec<(String, String)>,
    /// What to copy from the image into the checkout when a developer run starts (a Node project's `node_modules`).
    pub links: Vec<EnvLink>,
    /// The shell the builder runs after the first language's own: installs what the part needs and writes its check.
    pub script: String,
    /// The command, made by this code and never taken from a repository, that runs the part's checks in the checkout.
    pub check: String,
    /// The repositories (`Owner/name`) the part's downloads read with a read-only token of their own.
    pub private: Vec<String>,
}

/// `dir` and `name` as a path in the repository: just `name` for the root.
pub(crate) fn join_path(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

/// A directory name this code puts into a shell script and into paths of the image: plain names only, at most three
/// levels, none hidden and none that climbs. A directory that is not like this is not made into a project, whatever it
/// holds: names come from the repository. Cost: O(|dir|).
pub(crate) fn safe_dir(dir: &str) -> bool {
    if dir.is_empty() {
        return true;
    }
    dir.len() <= 100
        && dir.split('/').count() <= 3
        && dir.split('/').all(|c| {
            !c.is_empty()
                && !c.starts_with('.')
                && c.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        })
}

/// The label of a recipe: its first language, then what was added to it.
fn label(first: Option<&str>, parts: &[Part]) -> &'static str {
    let go = parts.iter().any(|p| p.kind == "go");
    let node = parts.iter().any(|p| p.kind == "node");
    match (first, go, node) {
        (Some("python"), false, false) => "python",
        (Some("python"), true, false) => "python+go",
        (Some("python"), false, true) => "python+node",
        (Some("python"), true, true) => "python+go+node",
        (Some("php"), false, false) => "php",
        (Some("php"), true, false) => "php+go",
        (Some("php"), false, true) => "php+node",
        (Some("php"), true, true) => "php+go+node",
        (_, true, false) => "go",
        (_, true, true) => "go+node",
        _ => "node",
    }
}

/// The script that runs every check one after the other. Each `commands` entry is a command this code made
/// (`python -m pytest -q`, the PHP check, a part's check), never text from a repository. Cost: O(commands).
fn env_check_script(commands: &[String]) -> String {
    let mut run = String::new();
    for c in commands {
        run.push_str(&format!("echo \"== {c}\"\n{c} || fail=1\n"));
    }
    format!(
        r#"cat > {ENV_CHECK} <<'CHECK'
#!/bin/sh
# Every check of this repository, one after the other. Cost: the sum of the checks.
fail=0
cd /work || exit 2
{run}exit $fail
CHECK
chmod a+rx {ENV_CHECK}
"#
    )
}

/// Run as root in the builder when no first language came before: the proxy for the package hosts.
const PARTS_HEADER: &str = r#"set -eu
proxy="$1"
export HTTPS_PROXY="$proxy" https_proxy="$proxy"
"#;

/// Run last, after every part: the image is readable by the user the sandbox runs as, and the npm cache is gone.
const PARTS_FOOTER: &str = r#"chmod -R a+rX /opt/env
rm -rf /tmp/npm-cache /root/.npm
node --version
"#;

/// `r` with the parts added: their files and links, their scripts after its own, and one command that runs every
/// check. Cost: O(size of the scripts and the files).
fn add_parts(mut r: Recipe, parts: Vec<Part>) -> Recipe {
    let mut checks = vec![r.test_command.clone()];
    r.language = label(Some(r.language), &parts);
    for p in parts {
        r.files.extend(p.files);
        r.links.extend(p.links);
        r.private.extend(p.private);
        r.script.push_str(&p.script);
        checks.push(p.check);
    }
    r.script = format!("{}{}{PARTS_FOOTER}", r.script, env_check_script(&checks));
    r.test_command = ENV_CHECK.into();
    r
}

/// The recipe when the parts are all there is: one command that is the part's own check, or `env-check` for several.
/// Cost: O(size of the scripts and the files).
fn parts_only(parts: Vec<Part>) -> Recipe {
    let language = label(None, &parts);
    let checks: Vec<String> = parts.iter().map(|p| p.check.clone()).collect();
    let mut r = Recipe {
        language,
        files: vec![],
        test_command: String::new(),
        script: PARTS_HEADER.to_string(),
        env: vec![],
        links: vec![],
        private: vec![],
    };
    for p in parts {
        r.files.extend(p.files);
        r.links.extend(p.links);
        r.private.extend(p.private);
        r.script.push_str(&p.script);
    }
    if checks.len() == 1 {
        r.test_command = checks.into_iter().next().unwrap_or_default();
        r.script.push_str(PARTS_FOOTER);
    } else {
        r.script.push_str(&env_check_script(&checks));
        r.script.push_str(PARTS_FOOTER);
        r.test_command = ENV_CHECK.into();
    }
    r
}

/// What a repository gets from its first language and the parts found next to it. A part is added to what already
/// works, never a reason to lose it: parts that cannot be built leave the rest as it was. Cost: O(parts) beyond the
/// parts themselves.
pub fn assemble(
    first: Result<Recipe, String>,
    parts: Vec<Result<Part, String>>,
) -> Result<Recipe, String> {
    if parts.is_empty() {
        return first;
    }
    let mut built = Vec::new();
    let mut why: Option<String> = None;
    for p in parts {
        match p {
            Ok(p) => built.push(p),
            Err(e) => {
                why.get_or_insert(e);
            }
        }
    }
    match (first, built.is_empty()) {
        (Ok(r), true) => Ok(r),
        (Ok(r), false) => Ok(add_parts(r, built)),
        (Err(_), false) => Ok(parts_only(built)),
        (Err(m), true) => Err(match why {
            Some(w) if m.starts_with("no dependency file") => w,
            _ => m,
        }),
    }
}

/// The recipe for a repository, or the plain reason there is none. `names` are the entries at the root. Python or PHP
/// decide the first part; a Go toolchain with the repository's modules and the Node projects (at the root, or in a
/// directory up to two levels down) are added to it, or stand alone. No Go module is fetched with a token (`detect_for`).
/// Cost: see `detect_for`.
pub fn detect(names: &[String], files: &BTreeMap<String, String>) -> Result<Recipe, String> {
    detect_for("", names, files)
}

/// `detect` for a repository of `owner` on GitHub (an empty `owner`: for none): a Go module that lives in another
/// repository of `owner` is fetched with a read-only token of its own, and the recipe lists those repositories.
/// Cost: O(n) in the dependency files (one pass each, see `check_requirements`, `envs_php::detect`, `envs_go::detect_for`
/// and `envs_node::detect`) plus O(F) membership tests over the F root entries, a constant number of them.
pub fn detect_for(
    owner: &str,
    names: &[String],
    files: &BTreeMap<String, String>,
) -> Result<Recipe, String> {
    let mut parts = Vec::new();
    parts.extend(crate::envs_go::detect_for(owner, names, files));
    parts.extend(crate::envs_node::detect(names, files));
    assemble(detect_main(names, files), parts)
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
            private: vec![],
        });
    }
    if files.contains_key("composer.json") {
        return crate::envs_php::detect(names, files);
    }
    for (file, what) in [
        ("pyproject.toml", "a pyproject.toml project"),
        ("Pipfile", "a Pipfile project"),
        ("Cargo.toml", "a Rust project"),
    ] {
        if has(file) {
            return Err(format!("this is {what}; {SUPPORTED}"));
        }
    }
    Err(format!("no dependency file found; {SUPPORTED}"))
}

/// What the cards say when a repository is none of the kinds an environment can be made for.
const SUPPORTED: &str = "only Python with a requirements.txt, PHP with a composer.json, Go with a go.mod and go.sum and Node with a package-lock.json are supported so far";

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

/// The value of the `Authorization` header that proves, to GitHub, who a token belongs to: HTTP basic with the user name
/// GitHub documents for an App's installation token. Cost: O(|token|).
fn basic_auth(token: &str) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(format!("x-access-token:{token}"))
}

/// The git configuration the downloads of private modules read (`GIT_CONFIG_GLOBAL`): for each repository, the header
/// that proves who is asking, set for that repository's URL and for no other, so that a token reaches the repository it
/// was made for and nothing else. The names are the ones `private_repo` made (letters, digits and `._-`), which is why
/// they can be written as they are. Cost: O(P) for P repositories.
fn gitconfig_text(tokens: &[(String, String)]) -> String {
    let mut s = String::new();
    for (repo, token) in tokens {
        s.push_str(&format!(
            "[http \"https://github.com/{repo}\"]\n\textraheader = \"AUTHORIZATION: basic {}\"\n",
            basic_auth(token)
        ));
    }
    s
}

/// `text` without any of the tokens, or the header made from one: what a failed build says goes to the card, to the audit
/// log and to the logs, and a token must not. Cost: O(|text| * P) for P tokens.
fn scrub(text: &str, tokens: &[(String, String)]) -> String {
    let mut out = text.to_string();
    for (_, token) in tokens {
        for secret in [token.clone(), basic_auth(token)] {
            if !secret.is_empty() {
                out = out.replace(&secret, "***");
            }
        }
    }
    out
}

/// The host of a URL like `https://x-access-token:secret@github.com/owner/repo.git`, in lower case: after any user and
/// before any port. None for a URL that is not http or https. Cost: O(|url|).
fn host_of(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or("");
    let host = host.rsplit_once(':').map_or(host, |(h, _)| h);
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

/// Write the file of tokens into the folder the builder is given, readable by its owner only, in a folder of its own.
/// Cost: O(P) for P repositories.
fn write_tokens(dir: &Path, tokens: &[(String, String)]) -> std::io::Result<()> {
    use std::io::Write;
    if tokens.is_empty() {
        return Ok(());
    }
    if let Some(bad) = tokens.iter().find(|(r, _)| !crate::envs_go::plain_repo(r)) {
        return Err(std::io::Error::other(format!(
            "{} is not a repository name",
            bad.0
        )));
    }
    let file = dir.join(crate::envs_go::GIT_AUTH_FILE);
    let folder = file.parent().unwrap_or(dir);
    std::fs::create_dir_all(folder)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700))?;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&file)?;
        f.write_all(gitconfig_text(tokens).as_bytes())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&file, gitconfig_text(tokens))
    }
}

/// Build the image for `recipe` as `tag`. Always removes the builder container and its files, the tokens among them; what
/// a failure says is cleaned of them.
async fn build(
    cfg: &EnvConfig,
    data_dir: &Path,
    tag: &str,
    recipe: &Recipe,
    tokens: &[(String, String)],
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
        std::fs::write(dir.join("build.sh"), &recipe.script)?;
        write_tokens(&dir, tokens)
    })();
    let result = match written {
        Ok(()) => build_in(cfg, &dir, &name, tag, recipe).await,
        Err(e) => Err(format!("cannot write the build files: {e}")),
    };
    let _ = docker(&cfg.docker_bin, &["rm", "-f", &name], QUICK).await;
    let _ = std::fs::remove_dir_all(&dir);
    result.map_err(|why| scrub(&why, tokens))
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
        let host = url
            .get("host")
            .and_then(Value::as_str)
            .map(str::to_ascii_lowercase);
        let url = url
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::BadOutput("repo_url without url".into()))?
            .to_string();
        // the owner whose other repositories a Go module may live in: only for a repository on GitHub, because a token
        // of this source is sent to github.com and to no other host
        let owner = if cfg.private_modules
            && host.or_else(|| host_of(&url)).as_deref() == Some("github.com")
        {
            service.split('/').next().unwrap_or("")
        } else {
            ""
        };
        let base = crate::branch::wanted_base(profile, facts);
        let (sha, names, files) = self
            .ws
            .read_root(service, &url, &base, &recipe_files(), &discover_files())
            .await?;

        let recipe = match detect_for(owner, &names, &files) {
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
        let built = match self.module_tokens(&recipe.private).await {
            Ok(tokens) => build(cfg, &self.cfg.data_dir, &tag, &recipe, &tokens).await,
            Err(why) => Err(why),
        };
        match built {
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

    /// A read-only token for each of `repos` (`Owner/name`), one each, so that no token reaches another repository than
    /// the one it was made for. Asked for only when an image has to be built, which is rare, and only when a Go module of
    /// the repository lives in another repository of its owner. Cost: P calls to the plug-in for P repositories, at most
    /// `MAX_PRIVATE`, each one signature and one request; none for nearly every repository.
    async fn module_tokens(&self, repos: &[String]) -> Result<Vec<(String, String)>, String> {
        let mut out = Vec::with_capacity(repos.len());
        for repo in repos {
            let made = self
                .source
                .call(
                    "mint_run_token",
                    json!({"service": repo, "permissions": ["contents:read"], "ttl_secs": self.cfg.token_ttl_secs}),
                    self.cfg.call_timeout,
                )
                .await
                .map_err(|e| format!("the GitHub App cannot read {repo}, which a go.mod requires: {e}"))?;
            let token = made
                .get("token")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
                .ok_or_else(|| format!("no token came back for {repo}"))?;
            out.push((repo.clone(), token.to_string()));
        }
        Ok(out)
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
    /// What the three kinds of environment that already exist hash to. A change to how recipes are put together must
    /// not make a repository whose environment works build it again, so these stay as they are unless a recipe's own
    /// text is meant to change (then RECIPE_VERSION goes up and these are written again on purpose).
    #[test]
    fn environments_that_already_exist_keep_their_hash() {
        let manifest = r#"{"name":"web","scripts":{"build":"vite build","lint":"oxlint","test":"vitest run"}}"#;
        let lock = r#"{"lockfileVersion":3,"packages":{"":{"name":"web"},"node_modules/react":{"resolved":"https://registry.npmjs.org/react/-/react-19.0.0.tgz"}}}"#;
        let python_files = |dir: &str| {
            let mut m = BTreeMap::from([("requirements.txt".to_string(), "fastapi\n".to_string())]);
            if !dir.is_empty() {
                m.insert(format!("{dir}/package.json"), manifest.to_string());
                m.insert(format!("{dir}/package-lock.json"), lock.to_string());
            } else {
                m.insert("package.json".into(), manifest.to_string());
                m.insert("package-lock.json".into(), lock.to_string());
            }
            m
        };
        let python_front = detect(
            &names(&["requirements.txt", "tests", "frontend"]),
            &python_files("frontend"),
        )
        .unwrap();
        let node_root = detect(
            &names(&["package.json", "package-lock.json"]),
            &BTreeMap::from([
                ("package.json".to_string(), manifest.to_string()),
                ("package-lock.json".to_string(), lock.to_string()),
            ]),
        )
        .unwrap();
        let php = detect(
            &names(&["composer.json", "composer.lock"]),
            &BTreeMap::from([
                (
                    "composer.json".to_string(),
                    r#"{"require":{"php":"^8.2","ext-json":"*"}}"#.to_string(),
                ),
                (
                    "composer.lock".to_string(),
                    r#"{"packages":[],"packages-dev":[]}"#.to_string(),
                ),
            ]),
        )
        .unwrap();
        let python = detect(
            &names(&["requirements.txt", "tests"]),
            &BTreeMap::from([("requirements.txt".to_string(), "fastapi\n".to_string())]),
        )
        .unwrap();
        let go_module = detect(
            &names(&["api"]),
            &BTreeMap::from([
                (
                    "api/go.mod".to_string(),
                    "module example/api\n\ngo 1.22\n\nrequire github.com/lib/pq v1.10.9\n"
                        .to_string(),
                ),
                (
                    "api/go.sum".to_string(),
                    "github.com/lib/pq v1.10.9 h1:abc=\ngithub.com/lib/pq v1.10.9/go.mod h1:def=\n"
                        .to_string(),
                ),
            ]),
        )
        .unwrap();
        let got = [
            ("python", dep_hash(&python, "sha256:base")),
            ("python+node", dep_hash(&python_front, "sha256:base")),
            ("node", dep_hash(&node_root, "sha256:base")),
            ("php", dep_hash(&php, "sha256:base")),
            ("go", dep_hash(&go_module, "sha256:base")),
        ];
        let want = [
            ("python", "eacfd6e8b6cb4adf"),
            ("python+node", "795a5b8afec45bb6"),
            ("node", "aefb3ad1cf16ea76"),
            ("php", "e8f28c2503bbe973"),
            ("go", "495a4404cf3e8ed4"),
        ];
        for ((lang, hash), (wlang, whash)) in got.iter().zip(want.iter()) {
            assert_eq!(lang, wlang);
            assert_eq!(hash, whash, "the {lang} environment would be built again");
        }
    }

    const MANIFEST: &str =
        r#"{"name":"web","scripts":{"build":"tsc && vite build","lint":"oxlint","dev":"vite"}}"#;
    const LOCK: &str = r#"{"lockfileVersion":3,"packages":{"":{"name":"web"},"node_modules/react":{"version":"19.0.0","resolved":"https://registry.npmjs.org/react/-/react-19.0.0.tgz"}}}"#;
    const GO_MOD: &str = "module example/api\n\ngo 1.22\n\nrequire github.com/lib/pq v1.10.9\n";
    const GO_SUM: &str =
        "github.com/lib/pq v1.10.9 h1:abc=\ngithub.com/lib/pq v1.10.9/go.mod h1:def=\n";

    fn first() -> Recipe {
        Recipe {
            language: "python",
            files: vec![("requirements.txt".into(), "fastapi\n".into())],
            test_command: "python -m pytest -q".into(),
            script: "set -eu\necho python\n".into(),
            env: vec!["PYTHONDONTWRITEBYTECODE=1".into()],
            links: vec![],
            private: vec![],
        }
    }

    fn node_files(dirs: &[&str]) -> BTreeMap<String, String> {
        let mut m = BTreeMap::new();
        for d in dirs {
            m.insert(
                crate::envs::join_path(d, "package.json"),
                MANIFEST.to_string(),
            );
            m.insert(
                crate::envs::join_path(d, "package-lock.json"),
                LOCK.to_string(),
            );
        }
        m
    }

    fn node_parts(dirs: &[&str]) -> Vec<Result<Part, String>> {
        crate::envs_node::detect(&names(&[]), &node_files(dirs))
    }

    #[test]
    fn python_with_a_front_end_is_one_environment_with_one_command_that_runs_both_checks() {
        let r = assemble(Ok(first()), node_parts(&["frontend"])).unwrap();
        assert_eq!(r.language, "python+node");
        assert_eq!(r.test_command, ENV_CHECK);
        assert_eq!(r.files.len(), 3);
        assert_eq!(r.links.len(), 1);
        assert_eq!(
            r.env,
            vec!["PYTHONDONTWRITEBYTECODE=1"],
            "the first language's environment is kept"
        );
        assert!(
            r.script.starts_with("set -eu\necho python\n"),
            "its own script comes first"
        );
        assert!(
            r.script.contains("python -m pytest -q || fail=1"),
            "{}",
            r.script
        );
        assert!(r.script.contains("/opt/env/bin/node-check || fail=1"));
        assert!(r.script.contains("npm ci --ignore-scripts"));
        assert!(r.script.trim_end().ends_with("node --version"));
    }

    #[test]
    fn parts_are_added_to_what_works_and_never_take_it_away() {
        let php = Recipe {
            language: "php",
            test_command: "/opt/env/bin/php-check".into(),
            ..first()
        };
        assert_eq!(
            assemble(Ok(php), node_parts(&["frontend"]))
                .unwrap()
                .language,
            "php+node"
        );
        // parts that cannot be built leave the first language as it was
        let kept = assemble(Ok(first()), vec![Err("no package-lock.json".into())]).unwrap();
        assert_eq!(
            (kept.language, kept.test_command.as_str()),
            ("python", "python -m pytest -q")
        );
        // one part that cannot be built does not take the other away
        let mixed = assemble(
            Ok(first()),
            vec![Err("no go.sum".into()), node_parts(&["web"]).remove(0)],
        )
        .unwrap();
        assert_eq!(mixed.language, "python+node");
        // nothing else to build: the parts alone, or their own reason
        assert_eq!(
            assemble(
                Err("no dependency file found; only x".into()),
                node_parts(&["web"])
            )
            .unwrap()
            .language,
            "node"
        );
        assert_eq!(
            assemble(
                Err("no dependency file found; only x".into()),
                vec![Err("no package-lock.json".into())]
            )
            .unwrap_err(),
            "no package-lock.json"
        );
        // the first language's own reason is kept when it has one
        assert_eq!(
            assemble(
                Err("no tests found".into()),
                vec![Err("no package-lock.json".into())]
            )
            .unwrap_err(),
            "no tests found"
        );
        assert_eq!(assemble(Err("x".into()), vec![]).unwrap_err(), "x");
        assert_eq!(assemble(Ok(first()), vec![]).unwrap().language, "python");
    }

    /// A monorepo: a Go API in `api/`, a Go tool, an Astro site in `web/` and a React admin in `admin/`.
    fn monorepo() -> (Vec<String>, BTreeMap<String, String>) {
        let mut files = node_files(&["web", "admin"]);
        for (k, v) in [
            ("api/go.mod", GO_MOD),
            ("api/go.sum", GO_SUM),
            (
                "tools/extract/go.mod",
                "module example/tools/extract\ngo 1.26\n",
            ),
        ] {
            files.insert(k.into(), v.into());
        }
        (names(&["api", "web", "admin", "tools", "README.md"]), files)
    }

    #[test]
    fn go_and_node_projects_are_one_environment_with_one_command_that_runs_every_check() {
        let (n, f) = monorepo();
        let r = detect(&n, &f).unwrap();
        assert_eq!(r.language, "go+node");
        assert_eq!(r.test_command, ENV_CHECK);
        assert_eq!(
            r.files.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>(),
            vec![
                "api/go.mod",
                "api/go.sum",
                "tools/extract/go.mod",
                "admin/package.json",
                "admin/package-lock.json",
                "web/package.json",
                "web/package-lock.json"
            ]
        );
        assert_eq!(
            r.links.iter().map(|l| l.dst.as_str()).collect::<Vec<_>>(),
            vec!["admin/node_modules", "web/node_modules"]
        );
        // the check commands run in the order the parts were built, each once
        let order: Vec<usize> = [
            "/opt/env/bin/go-check || fail=1",
            "/opt/env/bin/node-check-admin || fail=1",
            "/opt/env/bin/node-check-web || fail=1",
        ]
        .iter()
        .map(|c| r.script.find(c).unwrap_or_else(|| panic!("{c} is not run")))
        .collect();
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}");
        // the toolchain is installed before the Node projects, and the footer is last
        assert!(r.script.find("go.dev/dl").unwrap() < r.script.find("npm ci").unwrap());
        assert!(r.script.trim_end().ends_with("node --version"));
        assert_eq!(r.script.matches("go.dev/dl/go").count(), 1);
        // a repository with Python as well keeps Python first
        let mut with_python = f.clone();
        with_python.insert("requirements.txt".into(), "fastapi\n".into());
        let mut n2 = n.clone();
        n2.extend(names(&["requirements.txt", "tests"]));
        let r = detect(&n2, &with_python).unwrap();
        assert_eq!(r.language, "python+go+node");
        assert!(r
            .script
            .starts_with("set -eu\nproxy=\"$1\"\nexport HTTPS_PROXY"));
        assert!(r.script.find("pip install").unwrap() < r.script.find("go.dev/dl").unwrap());
    }

    #[test]
    fn go_on_its_own_gets_the_go_check_and_a_go_module_is_no_longer_unsupported() {
        let f = BTreeMap::from([
            ("go.mod".to_string(), GO_MOD.to_string()),
            ("go.sum".to_string(), GO_SUM.to_string()),
        ]);
        let r = detect(&names(&["go.mod", "go.sum", "main.go"]), &f).unwrap();
        assert_eq!(
            (r.language, r.test_command.as_str()),
            ("go", "/opt/env/bin/go-check")
        );
        assert!(r.script.starts_with("set -eu\nproxy=\"$1\""));
        assert!(r.links.is_empty());
        // the way it was said before: Go is one of the kinds that have an environment
        for text in [
            detect(&names(&["Cargo.toml"]), &BTreeMap::new()).unwrap_err(),
            detect(&names(&["README.md"]), &BTreeMap::new()).unwrap_err(),
        ] {
            assert!(text.contains("Go with a go.mod and go.sum"), "{text}");
        }
        // a go.mod whose go.sum is missing says so, and a Node project next to it is still built
        let mut broken = node_files(&["web"]);
        broken.insert("go.mod".into(), GO_MOD.into());
        let r = detect(&names(&["go.mod"]), &broken).unwrap();
        assert_eq!(r.language, "node");
        let only = BTreeMap::from([("go.mod".to_string(), GO_MOD.to_string())]);
        let e = detect(&names(&["go.mod"]), &only).unwrap_err();
        assert!(e.contains("there is no go.sum"), "{e}");
    }

    #[test]
    fn the_files_looked_for_in_directories_are_the_manifests_of_go_and_node() {
        let mut d = discover_files();
        d.sort();
        assert_eq!(
            d,
            vec!["go.mod", "go.sum", "package-lock.json", "package.json"]
        );
        assert!(
            safe_dir("") && safe_dir("api") && safe_dir("tools/extract") && safe_dir("a_b-c.d")
        );
        for bad in [
            "a b", "../x", ".git", "a/.b", "a//b", "a/b/c/d", "x;y", "a$b", "é",
        ] {
            assert!(!safe_dir(bad), "{bad}");
        }
        assert!(!safe_dir(&"a".repeat(101)));
    }

    fn tokens() -> Vec<(String, String)> {
        vec![
            ("org/shared".to_string(), "ghs_abc".to_string()),
            ("org/other".to_string(), "ghs_def".to_string()),
        ]
    }

    #[test]
    fn each_repository_gets_the_header_of_its_own_token_for_its_own_address() {
        assert_eq!(basic_auth("ghs_abc"), "eC1hY2Nlc3MtdG9rZW46Z2hzX2FiYw==");
        let text = gitconfig_text(&tokens());
        assert_eq!(
            text,
            "[http \"https://github.com/org/shared\"]\n\textraheader = \"AUTHORIZATION: basic eC1hY2Nlc3MtdG9rZW46Z2hzX2FiYw==\"\n[http \"https://github.com/org/other\"]\n\textraheader = \"AUTHORIZATION: basic eC1hY2Nlc3MtdG9rZW46Z2hzX2RlZg==\"\n"
        );
        assert!(gitconfig_text(&[]).is_empty());
    }

    /// What git itself makes of the file: a request to a repository gets that repository's header, and a request to
    /// another repository, to a repository whose name only starts the same way, or to another host gets none.
    #[test]
    fn git_sends_a_header_to_the_repository_it_was_made_for_and_to_no_other_address() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("gitconfig");
        std::fs::write(&file, gitconfig_text(&tokens())).unwrap();
        let sent = |url: &str| -> String {
            let o = std::process::Command::new("git")
                .arg("config")
                .arg("--file")
                .arg(&file)
                .args(["--get-urlmatch", "http.extraheader", url])
                .output()
                .unwrap();
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        let shared = "AUTHORIZATION: basic eC1hY2Nlc3MtdG9rZW46Z2hzX2FiYw==";
        let other = "AUTHORIZATION: basic eC1hY2Nlc3MtdG9rZW46Z2hzX2RlZg==";
        // the requests git makes to a repository (smart HTTP), and the address Go gives it
        for url in [
            "https://github.com/org/shared",
            "https://github.com/org/shared/info/refs?service=git-upload-pack",
            "https://github.com/org/shared/git-upload-pack",
        ] {
            assert_eq!(sent(url), shared, "{url}");
        }
        assert_eq!(sent("https://github.com/org/other/info/refs"), other);
        for url in [
            "https://github.com/org/shared2/info/refs",
            "https://github.com/org/sharedx",
            "https://github.com/org/third/info/refs",
            "https://github.com/other/shared/info/refs",
            "https://github.com/org",
            "https://gitlab.com/org/shared/info/refs",
            "https://evil.example/org/shared/info/refs",
            "http://github.com/org/shared/info/refs",
        ] {
            assert_eq!(sent(url), "", "{url}");
        }
    }

    #[test]
    fn what_a_failed_build_says_has_no_token_in_it() {
        let t = tokens();
        let said = format!(
            "fatal: unable to access: Authorization: basic {} was refused for ghs_abc; ghs_def too",
            basic_auth("ghs_abc")
        );
        let clean = scrub(&said, &t);
        assert_eq!(
            clean,
            "fatal: unable to access: Authorization: basic *** was refused for ***; *** too"
        );
        assert_eq!(scrub("nothing to hide", &t), "nothing to hide");
        assert_eq!(scrub("anything", &[]), "anything");
        // an empty token does not turn every gap into a mask
        assert_eq!(scrub("abc", &[("o/r".into(), String::new())]), "abc");
    }

    #[test]
    fn the_host_of_a_repository_is_read_from_its_address() {
        for (url, host) in [
            (
                "https://x-access-token:ghs_abc@github.com/org/repo.git",
                Some("github.com"),
            ),
            ("https://github.com/org/repo.git", Some("github.com")),
            ("https://GitHub.com:443/org/repo.git", Some("github.com")),
            (
                "http://user@gitlab.example.com:8080/g/p.git",
                Some("gitlab.example.com"),
            ),
            (
                "https://github.com.evil.example/org/repo.git",
                Some("github.com.evil.example"),
            ),
            (
                "https://evil.example/@github.com/org/repo.git",
                Some("evil.example"),
            ),
            ("file:///srv/remote/org/repo.git", None),
            ("git@github.com:org/repo.git", None),
            ("https:///org/repo.git", None),
            ("", None),
        ] {
            assert_eq!(host_of(url).as_deref(), host, "{url}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_file_of_tokens_can_be_read_by_its_owner_only_and_only_when_there_are_tokens() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        write_tokens(dir.path(), &[]).unwrap();
        assert!(!dir.path().join(".tl").exists());
        write_tokens(dir.path(), &tokens()).unwrap();
        let file = dir.path().join(crate::envs_go::GIT_AUTH_FILE);
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&file), 0o600);
        assert_eq!(mode(file.parent().unwrap()), 0o700);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            gitconfig_text(&tokens())
        );
        // never over a file that is there, and never for a name that is not a repository
        assert!(write_tokens(dir.path(), &tokens()).is_err());
        let other = tempfile::tempdir().unwrap();
        for bad in ["org/x\"]\n[core]\n\tpager = id", "../x", "org", "o rg/x"] {
            let e = write_tokens(other.path(), &[(bad.to_string(), "t".to_string())]).unwrap_err();
            assert!(e.to_string().contains("not a repository name"), "{bad}");
        }
        assert!(!other.path().join(".tl").exists());
    }

    #[test]
    fn private_modules_are_on_unless_they_are_turned_off() {
        let on = |v: Option<&str>| {
            let mut m = HashMap::new();
            if let Some(v) = v {
                m.insert("TASKLANE_ENV_PRIVATE_MODULES".to_string(), v.to_string());
            }
            EnvConfig::from_vars(&m).map(|c| c.private_modules)
        };
        assert_eq!(on(None), Ok(true));
        for v in ["1", "on", "TRUE", "Yes"] {
            assert_eq!(on(Some(v)), Ok(true), "{v}");
        }
        for v in ["0", "off", "False", "no"] {
            assert_eq!(on(Some(v)), Ok(false), "{v}");
        }
        assert!(on(Some("maybe")).unwrap_err().contains("on or off"));
        assert!(EnvConfig::default().private_modules);
    }

    #[test]
    fn a_go_repository_with_private_modules_is_a_recipe_that_says_which_and_one_without_is_as_before(
    ) {
        let f = BTreeMap::from([
            (
                "go.mod".to_string(),
                "module x\ngo 1.22\nrequire github.com/org/shared v1.2.3\n".to_string(),
            ),
            (
                "go.sum".to_string(),
                "github.com/org/shared v1.2.3 h1:a=\n".to_string(),
            ),
        ]);
        let n = names(&["go.mod", "go.sum"]);
        let r = detect_for("org", &n, &f).unwrap();
        assert_eq!(
            (r.language, r.private.clone()),
            ("go", vec!["org/shared".to_string()])
        );
        // what a recipe says is part of the tag: the same files for another owner, or with the setting off, are another build
        let plain = detect_for("", &n, &f).unwrap();
        assert!(plain.private.is_empty());
        assert_ne!(dep_hash(&r, "base"), dep_hash(&plain, "base"));
        assert_eq!(detect(&n, &f).unwrap(), plain);
        // with Node next to it, and with Python first, the repositories come along
        let mut g = f.clone();
        g.insert("web/package.json".into(), MANIFEST.into());
        g.insert("web/package-lock.json".into(), LOCK.into());
        assert_eq!(
            detect_for("org", &n, &g).unwrap().private,
            vec!["org/shared".to_string()]
        );
        g.insert("requirements.txt".into(), "fastapi\n".into());
        let both = detect_for("org", &names(&["go.mod", "tests", "requirements.txt"]), &g).unwrap();
        assert_eq!(
            (both.language, both.private),
            ("python+go+node", vec!["org/shared".to_string()])
        );
    }
}
