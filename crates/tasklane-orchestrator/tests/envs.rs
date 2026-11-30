//! Repository environments (docs/design/09): built once from the dependency files of the base branch,
//! rebuilt only when they change, used by the developer, and never allowed to block a repository.
//! Docker is a small shell script that records what it was asked and keeps a list of images.

mod common;
use common::*;

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::Duration;

use tasklane_orchestrator::envs::EnvConfig;

struct FakeDocker {
    dir: tempfile::TempDir,
}

impl FakeDocker {
    fn new() -> FakeDocker {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().display().to_string();
        let script = format!(
            r#"#!/bin/sh
echo "$@" >> "{state}/docker.log"
if [ "$1" = image ] && [ "$2" = inspect ]; then
  fmt="$4"; target="$5"
  case "$fmt" in
    "{{{{.Id}}}}") echo "sha256:basebase"; exit 0;;
    "{{{{.Size}}}}") if grep -qx "$target" "{state}/images" 2>/dev/null; then echo 123456789; exit 0; else exit 1; fi;;
    *) printf 'agent\n["docker-entrypoint.sh"]\n["node"]\n'; exit 0;;
  esac
fi
case "$1" in
  run) mount=""; prev=""
       for a in "$@"; do if [ "$prev" = "-v" ]; then mount="${{a%%:*}}"; fi; prev="$a"; done
       if [ -n "$mount" ] && [ -d "$mount" ]; then
         (cd "$mount" && find . -type f | sort) > "{state}/deps.listing"; cp "$mount/build.sh" "{state}/build.sh" 2>/dev/null
         if [ -d "$mount/.tl" ]; then
           cp -r "$mount/.tl" "{state}/tl"; stat -c '%a' "$mount/.tl" "$mount/.tl/gitconfig" > "{state}/tl.modes"
         fi
       fi
       if [ -f "{state}/build_fails" ]; then
         if [ -f "{state}/build_says" ]; then cat "{state}/build_says" >&2; else echo "ERROR: no matching distribution found for fastapi" >&2; fi
         exit 1
       fi
       exit 0;;
  commit) for last; do :; done; echo "$last" >> "{state}/images"; exit 0;;
  *) exit 0;;
esac
"#
        );
        let bin = dir.path().join("docker");
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        FakeDocker { dir }
    }
    fn bin(&self) -> String {
        self.dir.path().join("docker").display().to_string()
    }
    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("docker.log")).unwrap_or_default()
    }
    fn lines(&self, first_word: &str) -> Vec<String> {
        self.log()
            .lines()
            .filter(|l| l.split_whitespace().next() == Some(first_word))
            .map(str::to_string)
            .collect()
    }
    fn set(&self, flag: &str, on: bool) {
        let p: PathBuf = self.dir.path().join(flag);
        if on {
            std::fs::write(p, "").unwrap();
        } else {
            let _ = std::fs::remove_file(p);
        }
    }
    /// The files the builder was given, one path per line (`./frontend/package.json`).
    fn deps_listing(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("deps.listing")).unwrap_or_default()
    }
    /// The script the builder ran.
    fn build_script(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("build.sh")).unwrap_or_default()
    }
    /// The file of tokens the builder was given, and the modes of its folder and of the file.
    fn tokens_given(&self) -> Option<(String, String)> {
        let text = std::fs::read_to_string(self.dir.path().join("tl/gitconfig")).ok()?;
        let modes = std::fs::read_to_string(self.dir.path().join("tl.modes")).unwrap_or_default();
        Some((text, modes.split_whitespace().collect::<Vec<_>>().join(" ")))
    }
    fn forget_images(&self) {
        let _ = std::fs::remove_file(self.dir.path().join("images"));
    }
}

fn config(d: &FakeDocker) -> impl FnOnce(&mut tasklane_orchestrator::Config) + '_ {
    config_with(d, true)
}

/// `private_modules` is the setting that lets a Go module of another repository of the owner be fetched with a token.
fn config_with(
    d: &FakeDocker,
    private_modules: bool,
) -> impl FnOnce(&mut tasklane_orchestrator::Config) + '_ {
    move |c| {
        c.envs = EnvConfig {
            network: "net".into(),
            proxy: "http://p:3128".into(),
            base_image: "tasklane-sandbox".into(),
            docker_bin: d.bin(),
            build_timeout: Duration::from_secs(30),
            private_modules,
            ..EnvConfig::default()
        }
    }
}

/// A new commit on the remote's `main` with a requirements file and a tests folder.
fn push_deps(w: &World, requirements: &str) {
    let dir = w.dir.path();
    let _ = std::fs::remove_dir_all(dir.join("depwork"));
    sh(
        dir,
        &format!(
            "git clone -q {r} depwork && cd depwork && git config user.email a@b.c && git config user.name t && printf '%s\\n' '{req}' > requirements.txt && mkdir -p tests && echo x > tests/test_a.py && git add . && git commit -q -m deps && git push -q origin main",
            r = w.remote().display(),
            req = requirements
        ),
    );
}

/// A new commit on the remote's `main`: Python with tests, and a React front end in `frontend/` with its lock file
/// (`lock` is the text of the lock file).
fn push_python_with_frontend(w: &World, lock: &str) {
    let dir = w.dir.path();
    let _ = std::fs::remove_dir_all(dir.join("frontwork"));
    std::fs::write(dir.join("front.lock"), lock).unwrap();
    sh(
        dir,
        &format!(
            "git clone -q {r} frontwork && cd frontwork && git config user.email a@b.c && git config user.name t && \
             printf 'fastapi\\n' > requirements.txt && mkdir -p tests frontend && echo x > tests/test_a.py && \
             echo '{{\"name\":\"frontend\",\"scripts\":{{\"build\":\"vite build\",\"lint\":\"oxlint\"}}}}' > frontend/package.json && \
             cp ../front.lock frontend/package-lock.json && git add . && git commit -q -m front && git push -q origin main",
            r = w.remote().display()
        ),
    );
}

const GOOD_LOCK: &str = r#"{"lockfileVersion":3,"packages":{"":{"name":"frontend"},"node_modules/react":{"resolved":"https://registry.npmjs.org/react/-/react-19.0.0.tgz"}}}"#;

/// A new commit on the remote's `main` that makes it a monorepo: a Go API in `api/`, a Go tool two
/// directories down, an Astro site in `web/` and a React admin in `admin/`, each with its lock file, and, to be left
/// alone, a committed `node_modules` and `vendor` that hold manifests of their own.
fn push_go_with_front_ends(w: &World) {
    let dir = w.dir.path();
    let _ = std::fs::remove_dir_all(dir.join("gowork"));
    std::fs::write(dir.join("front.lock"), GOOD_LOCK).unwrap();
    sh(
        dir,
        &format!(
            "git clone -q {r} gowork && cd gowork && git config user.email a@b.c && git config user.name t && \
             mkdir -p api tools/extract web admin node_modules/dep vendor/x && \
             printf 'module example/api\\n\\ngo 1.22\\n\\nrequire github.com/lib/pq v1.10.9\\n' > api/go.mod && \
             printf 'github.com/lib/pq v1.10.9 h1:abc=\\ngithub.com/lib/pq v1.10.9/go.mod h1:def=\\n' > api/go.sum && \
             printf 'module example/tools/extract\\n\\ngo 1.26\\n' > tools/extract/go.mod && \
             echo '{{\"name\":\"web\",\"scripts\":{{\"build\":\"astro build\",\"test\":\"node --test\"}}}}' > web/package.json && \
             cp ../front.lock web/package-lock.json && \
             echo '{{\"name\":\"admin\",\"scripts\":{{\"build\":\"vite build\"}}}}' > admin/package.json && \
             cp ../front.lock admin/package-lock.json && \
             echo '{{\"name\":\"dep\"}}' > node_modules/dep/package.json && \
             printf 'module x\\n' > vendor/x/go.mod && \
             git add -f . && git commit -q -m go && git push -q origin main",
            r = w.remote().display()
        ),
    );
}

/// A new commit on the remote's `main`: a Go module at the root that requires a public library, a module of another
/// repository of the owner (`org/shared`) and one of somebody else's (`other/lib`).
fn push_go_with_a_private_module(w: &World) {
    let dir = w.dir.path();
    let _ = std::fs::remove_dir_all(dir.join("privwork"));
    sh(
        dir,
        &format!(
            "git clone -q {r} privwork && cd privwork && git config user.email a@b.c && git config user.name t && \
             printf 'module example/api\\n\\ngo 1.22\\n\\nrequire (\\n\\tgithub.com/lib/pq v1.10.9\\n\\tgithub.com/org/shared v1.2.3\\n\\tgithub.com/other/lib v1.0.0\\n)\\n' > go.mod && \
             printf 'github.com/lib/pq v1.10.9 h1:abc=\\ngithub.com/org/shared v1.2.3 h1:def=\\ngithub.com/other/lib v1.0.0 h1:ghi=\\n' > go.sum && \
             git add . && git commit -q -m priv && git push -q origin main",
            r = w.remote().display()
        ),
    );
}

/// A new commit on the remote's `main` that makes it a PHP project: a manifest, a lock file that needs the gd
/// extension, a PHPStan configuration, and a CI definition that pins the PHPStan version.
fn push_php(w: &World) {
    let dir = w.dir.path();
    let _ = std::fs::remove_dir_all(dir.join("phpwork"));
    sh(
        dir,
        &format!(
            "git clone -q {r} phpwork && cd phpwork && git config user.email a@b.c && git config user.name t && \
             echo '{{\"require\":{{\"php\":\"^8.2\"}}}}' > composer.json && \
             echo '{{\"packages\":[{{\"name\":\"a/b\",\"require\":{{\"ext-gd\":\"*\",\"ext-mbstring\":\"*\"}}}}]}}' > composer.lock && \
             echo 'parameters: {{level: 1}}' > phpstan.neon && \
             printf 'env:\\n  PHPSTAN_VERSION: 1.12.32\\n' > .github/workflows/ci.yml && \
             git add -A && git commit -q -m php && git push -q origin main",
            r = w.remote().display()
        ),
    );
}

async fn turn_on(w: &World) {
    sqlx::query("INSERT INTO repo_envs (service_id, enabled, state) SELECT id, true, 'queued' FROM services WHERE external_id = 'org/repo'")
        .execute(&w.pool)
        .await
        .unwrap();
}

async fn look_again(w: &World) {
    sqlx::query("UPDATE repo_envs SET checked_at = now() - interval '2 hours'")
        .execute(&w.pool)
        .await
        .unwrap();
}

async fn row(w: &World) -> (String, Option<String>, Option<String>, Option<String>) {
    sqlx::query_as("SELECT state, image, test_command, error FROM repo_envs")
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn an_environment_is_built_once_and_again_only_when_its_inputs_change() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let d = FakeDocker::new();
    let w = world(pool, config(&d)).await;
    push_deps(&w, "fastapi>=0.1");
    turn_on(&w).await;

    w.orch.envs_tick().await;
    let (state, image, test_command, error) = row(&w).await;
    assert_eq!(state, "ready", "{error:?}");
    let first = image.unwrap();
    assert!(first.starts_with("tasklane-env/org-repo:"), "{first}");
    assert_eq!(test_command.as_deref(), Some("python -m pytest -q"));

    // the builder: its own network, no capability it does not need, only the dependency files mounted,
    // no secret and no proxy variable (the proxy is an argument of the script and stays out of the image)
    let runs = d.lines("run");
    assert_eq!(runs.len(), 1, "{}", d.log());
    for needle in [
        "--network net",
        "--cap-drop ALL",
        "--user 0",
        "--security-opt no-new-privileges",
        ":/deps:ro",
        "/deps/build.sh http://p:3128",
    ] {
        assert!(runs[0].contains(needle), "{needle}: {}", runs[0]);
    }
    assert!(!runs[0].contains(" -e "), "{}", runs[0]);
    let commits = d.lines("commit");
    assert_eq!(commits.len(), 1);
    assert!(
        commits[0].contains("--change ENV PATH=/opt/venv/bin"),
        "{}",
        commits[0]
    );
    assert!(commits[0].contains("--change USER agent"), "{}", commits[0]);
    assert!(
        commits[0].contains("--change ENTRYPOINT [\"docker-entrypoint.sh\"]"),
        "{}",
        commits[0]
    );
    assert!(commits[0].ends_with(&first), "{}", commits[0]);
    // the builder container and its files are gone
    assert!(d.log().contains("rm -f tasklane-envbuild-"), "{}", d.log());
    assert!(!w
        .dir
        .path()
        .join("data/envs")
        .read_dir()
        .map(|mut r| r.next().is_some())
        .unwrap_or(false));

    // nothing changed: looked at again, not built again
    look_again(&w).await;
    w.orch.envs_tick().await;
    assert_eq!(d.lines("run").len(), 1);
    assert_eq!(row(&w).await.1.as_deref(), Some(first.as_str()));

    // a new dependency on the base branch is a new environment; the old one stays for runs in progress
    push_deps(&w, "fastapi>=0.2");
    look_again(&w).await;
    w.orch.envs_tick().await;
    assert_eq!(d.lines("run").len(), 2);
    let second = row(&w).await.1.unwrap();
    assert_ne!(first, second);
}

#[tokio::test]
async fn a_failed_build_says_why_waits_before_trying_again_and_never_blocks_the_repository() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let d = FakeDocker::new();
    let w = world(pool, config(&d)).await;
    push_deps(&w, "fastapi>=0.1");
    turn_on(&w).await;
    d.set("build_fails", true);

    w.orch.envs_tick().await;
    let (state, image, _, error) = row(&w).await;
    assert_eq!(state, "failed");
    assert!(image.is_none());
    assert!(error.unwrap().contains("no matching distribution"));
    assert!(
        w.orch.env_for_run("org/repo").await.is_none(),
        "a repository without an environment runs as before"
    );
    assert!(
        d.log().contains("rm -f tasklane-envbuild-"),
        "the builder is removed after a failure too"
    );

    // not hammered: the next look is for later
    w.orch.envs_tick().await;
    assert_eq!(d.lines("run").len(), 1);
    // a person asks again once the cause is gone
    d.set("build_fails", false);
    sqlx::query("UPDATE repo_envs SET state = 'queued', checked_at = NULL")
        .execute(&w.pool)
        .await
        .unwrap();
    w.orch.envs_tick().await;
    assert_eq!(row(&w).await.0, "ready");
    assert!(w.orch.env_for_run("org/repo").await.is_some());
}

#[tokio::test]
async fn a_repository_that_cannot_have_one_says_so_and_nothing_is_built() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let d = FakeDocker::new();
    let w = world(pool, config(&d)).await;
    turn_on(&w).await;
    w.orch.envs_tick().await;
    let (state, _, _, error) = row(&w).await;
    assert_eq!(state, "unsupported");
    assert!(error.unwrap().contains("no dependency file"));
    assert!(d.lines("run").is_empty());

    // a requirements file that points at an address cannot work behind the proxy: refused with the line
    push_deps(&w, "git+https://github.com/x/y.git");
    look_again(&w).await;
    w.orch.envs_tick().await;
    let (state, _, _, error) = row(&w).await;
    assert_eq!(state, "unsupported");
    assert!(error.unwrap().contains("line 1 names an address"));
    assert!(d.lines("run").is_empty());
}

#[tokio::test]
async fn an_image_that_was_removed_sends_the_repository_back_to_the_queue_and_the_run_uses_the_global_image(
) {
    let Some(pool) = test_pool().await else {
        return;
    };
    let d = FakeDocker::new();
    let w = world(pool, config(&d)).await;
    push_deps(&w, "fastapi>=0.1");
    turn_on(&w).await;
    w.orch.envs_tick().await;
    assert!(w.orch.env_for_run("org/repo").await.is_some());

    d.forget_images(); // the cleaner, or a person, removed it
    assert!(w.orch.env_for_run("org/repo").await.is_none());
    assert_eq!(row(&w).await.0, "queued");
    w.orch.envs_tick().await;
    assert_eq!(d.lines("run").len(), 2);
    assert!(w.orch.env_for_run("org/repo").await.is_some());
}

#[tokio::test]
async fn nothing_is_built_unless_a_person_turned_the_repository_on_or_the_server_is_set_up() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let d = FakeDocker::new();
    let w = world(pool, config(&d)).await;
    push_deps(&w, "fastapi>=0.1");
    w.orch.envs_tick().await; // no row at all
    assert!(d.log().is_empty());
    turn_on(&w).await;
    sqlx::query("UPDATE repo_envs SET enabled = false")
        .execute(&w.pool)
        .await
        .unwrap();
    w.orch.envs_tick().await;
    assert!(d.log().is_empty());
    assert!(w.orch.env_for_run("org/repo").await.is_none());

    // a server without the network and proxy settings never builds
    let Some(pool) = test_pool().await else {
        return;
    };
    let w2 = world(pool, |_| {}).await;
    push_deps(&w2, "fastapi>=0.1");
    turn_on(&w2).await;
    w2.orch.envs_tick().await;
    assert_eq!(row(&w2).await.0, "queued");
}

#[tokio::test]
async fn the_developer_runs_in_the_environment_and_with_its_test_command_unless_the_repository_sets_its_own(
) {
    let Some(pool) = test_pool().await else {
        return;
    };
    let d = FakeDocker::new();
    let w = world(pool, config(&d)).await;
    push_deps(&w, "fastapi>=0.1");
    turn_on(&w).await;
    w.orch.envs_tick().await;
    let image = row(&w).await.1.unwrap();

    let t = ticket(&w, "T-plain").await;
    let _ = drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    let dev: Vec<serde_json::Value> = w
        .read_state("profile.log")
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .filter(|v: &serde_json::Value| v["role"] == "dev")
        .collect();
    assert!(!dev.is_empty());
    assert_eq!(dev[0]["env_image"], image);
    assert_eq!(dev[0]["test_command"], "python -m pytest -q");
    // the reviewer and triage never get an environment image
    let others: Vec<serde_json::Value> = w
        .read_state("profile.log")
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .filter(|v: &serde_json::Value| v["role"] != "dev")
        .collect();
    assert!(others
        .iter()
        .all(|v| v["env_image"].is_null() || v["role"] == "dev"));
}

#[tokio::test]
async fn a_php_repository_gets_an_environment_whose_vendor_is_copied_into_the_checkout_and_never_committed(
) {
    let Some(pool) = test_pool().await else {
        return;
    };
    let d = FakeDocker::new();
    let w = world(pool, config(&d)).await;
    push_php(&w);
    turn_on(&w).await;
    w.orch.envs_tick().await;
    let (env_state, image, test_command, error) = row(&w).await;
    assert_eq!(env_state, "ready", "{error:?}");
    let image = image.unwrap();
    assert_eq!(test_command.as_deref(), Some("/opt/env/bin/php-check"));
    let (language, links): (String, serde_json::Value) =
        sqlx::query_as("SELECT language, links FROM repo_envs")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(language, "php");
    assert_eq!(
        links,
        serde_json::json!([{"src": "/opt/env/vendor", "dst": "vendor"}])
    );
    // the builder got the manifest and the lock, the same flags as for Python, and the PHP image has no ENV changes
    let runs = d.lines("run");
    assert_eq!(runs.len(), 1, "{}", d.log());
    for needle in [
        "--network net",
        "--cap-drop ALL",
        ":/deps:ro",
        "/deps/build.sh http://p:3128",
    ] {
        assert!(runs[0].contains(needle), "{needle}: {}", runs[0]);
    }
    let commit = &d.lines("commit")[0];
    assert!(!commit.contains("--change ENV"), "{commit}");
    assert!(
        commit.contains("--change USER agent") && commit.ends_with(&image),
        "{commit}"
    );

    // a developer run is told to copy the vendor in, and what is copied is kept out of the change
    let t = ticket(&w, "T-plain").await;
    let _ = drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    let dev: Vec<serde_json::Value> = w
        .read_state("profile.log")
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .filter(|v: &serde_json::Value| v["role"] == "dev")
        .collect();
    assert!(!dev.is_empty());
    assert_eq!(dev[0]["env_image"], image);
    assert_eq!(
        dev[0]["env_links"],
        serde_json::json!([{"src": "/opt/env/vendor", "dst": "vendor"}])
    );
    assert_eq!(dev[0]["test_command"], "/opt/env/bin/php-check");
    let mirrors = w.dir.path().join("data/mirrors");
    let excluded = std::fs::read_dir(&mirrors)
        .unwrap()
        .filter_map(|e| std::fs::read_to_string(e.unwrap().path().join("info/exclude")).ok())
        .any(|t| t.lines().any(|l| l == "/vendor/"));
    assert!(excluded, "the checkout never stages the copied vendor");
    // the other roles are not given links
    assert!(w
        .read_state("profile.log")
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["role"] != "dev")
        .all(|v| v["env_links"].is_null() || v["env_links"] == serde_json::json!([])));
}

#[tokio::test]
async fn a_python_repository_with_a_front_end_gets_one_environment_whose_node_modules_is_copied_in_and_never_committed(
) {
    let Some(pool) = test_pool().await else {
        return;
    };
    let d = FakeDocker::new();
    let w = world(pool, config(&d)).await;
    push_python_with_frontend(&w, GOOD_LOCK);
    turn_on(&w).await;
    w.orch.envs_tick().await;
    let (env_state, image, test_command, error) = row(&w).await;
    assert_eq!(env_state, "ready", "{error:?}");
    let image = image.unwrap();
    assert_eq!(
        test_command.as_deref(),
        Some("/opt/env/bin/env-check"),
        "one command for both checks"
    );
    let (language, links): (String, serde_json::Value) =
        sqlx::query_as("SELECT language, links FROM repo_envs")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(language, "python+node");
    assert_eq!(
        links,
        serde_json::json!([{"src": "/opt/env/frontend/node_modules", "dst": "frontend/node_modules"}])
    );
    // the builder got the Python file and the front end's files in their own directory, and one script for both
    let listing = d.deps_listing();
    for f in [
        "./requirements.txt",
        "./frontend/package.json",
        "./frontend/package-lock.json",
        "./build.sh",
    ] {
        assert!(listing.lines().any(|l| l == f), "{f} in {listing}");
    }
    let script = d.build_script();
    assert!(
        script.contains("python3 -m venv /opt/venv"),
        "the Python part comes first"
    );
    assert!(
        script.contains("npm ci --ignore-scripts"),
        "no package code runs during the build"
    );
    assert!(
        script.contains("/opt/env/bin/env-check")
            && script.contains("python -m pytest -q || fail=1")
    );
    assert!(script.find("python3 -m venv").unwrap() < script.find("npm ci").unwrap());
    let commit = &d.lines("commit")[0];
    assert!(
        commit.contains("--change ENV PATH=/opt/venv/bin"),
        "the Python environment is kept: {commit}"
    );
    assert!(
        commit.contains("--change USER agent") && commit.ends_with(&image),
        "{commit}"
    );

    // a developer run is told to copy node_modules in, and what is copied is kept out of the change
    let t = ticket(&w, "T-plain").await;
    let _ = drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    let dev: Vec<serde_json::Value> = w
        .read_state("profile.log")
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .filter(|v: &serde_json::Value| v["role"] == "dev")
        .collect();
    assert!(!dev.is_empty());
    assert_eq!(dev[0]["env_image"], image);
    assert_eq!(
        dev[0]["env_links"],
        serde_json::json!([{"src": "/opt/env/frontend/node_modules", "dst": "frontend/node_modules"}])
    );
    assert_eq!(dev[0]["test_command"], "/opt/env/bin/env-check");
    let mirrors = w.dir.path().join("data/mirrors");
    let excluded = std::fs::read_dir(&mirrors)
        .unwrap()
        .filter_map(|e| std::fs::read_to_string(e.unwrap().path().join("info/exclude")).ok())
        .any(|t| t.lines().any(|l| l == "/frontend/node_modules/"));
    assert!(
        excluded,
        "the checkout never stages the copied node_modules"
    );
}

#[tokio::test]
async fn a_go_service_with_two_front_ends_gets_one_environment_with_a_toolchain_and_every_check() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let d = FakeDocker::new();
    let w = world(pool, config(&d)).await;
    push_go_with_front_ends(&w);
    turn_on(&w).await;
    w.orch.envs_tick().await;
    let (env_state, image, test_command, error) = row(&w).await;
    assert_eq!(env_state, "ready", "{error:?}");
    let image = image.unwrap();
    assert_eq!(
        test_command.as_deref(),
        Some("/opt/env/bin/env-check"),
        "one command for every check"
    );
    let (language, links): (String, serde_json::Value) =
        sqlx::query_as("SELECT language, links FROM repo_envs")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(language, "go+node");
    assert_eq!(
        links,
        serde_json::json!([
            {"src": "/opt/env/admin/node_modules", "dst": "admin/node_modules"},
            {"src": "/opt/env/web/node_modules", "dst": "web/node_modules"}
        ])
    );
    // the builder got the dependency files of every project, in their own directories, and nothing else: not the
    // manifests that sit in a committed node_modules or vendor directory
    let listing = d.deps_listing();
    let got: Vec<&str> = listing.lines().collect();
    assert_eq!(
        got,
        vec![
            "./admin/package-lock.json",
            "./admin/package.json",
            "./api/go.mod",
            "./api/go.sum",
            "./build.sh",
            "./tools/extract/go.mod",
            "./web/package-lock.json",
            "./web/package.json"
        ],
        "{listing}"
    );
    let script = d.build_script();
    assert_eq!(
        script.matches("go.dev/dl/go1.26.11.linux-").count(),
        1,
        "one toolchain, the oldest that is new enough for go 1.26: {script}"
    );
    assert!(script.contains("(cd \"/deps/api\" && go mod download)"));
    assert!(
        !script.contains("tools/extract\" && go mod download"),
        "a module that requires nothing downloads nothing"
    );
    assert!(script.contains("for m in api tools/extract; do"));
    assert!(script.contains("npm ci --ignore-scripts"));
    assert!(
        script.find("go.dev/dl").unwrap() < script.find("npm ci").unwrap(),
        "Go first, then Node"
    );
    for check in [
        "/opt/env/bin/go-check || fail=1",
        "/opt/env/bin/node-check-admin || fail=1",
        "/opt/env/bin/node-check-web || fail=1",
    ] {
        assert!(script.contains(check), "{check}");
    }

    // a developer run in it is given both node_modules to copy in, and what is copied is kept out of the change
    let t = ticket(&w, "T-plain").await;
    let _ = drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    let dev: Vec<serde_json::Value> = w
        .read_state("profile.log")
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .filter(|v: &serde_json::Value| v["role"] == "dev")
        .collect();
    assert!(!dev.is_empty());
    assert_eq!(dev[0]["env_image"], image);
    assert_eq!(dev[0]["env_links"].as_array().map(Vec::len), Some(2));
    assert_eq!(dev[0]["test_command"], "/opt/env/bin/env-check");
    let mirrors = w.dir.path().join("data/mirrors");
    let excluded: Vec<String> = std::fs::read_dir(&mirrors)
        .unwrap()
        .filter_map(|e| std::fs::read_to_string(e.unwrap().path().join("info/exclude")).ok())
        .flat_map(|t| t.lines().map(str::to_string).collect::<Vec<_>>())
        .collect();
    for pattern in ["/web/node_modules/", "/admin/node_modules/"] {
        assert!(
            excluded.iter().any(|l| l == pattern),
            "{pattern} in {excluded:?}"
        );
    }
}

#[tokio::test]
async fn a_node_project_that_takes_a_package_from_somewhere_the_build_cannot_reach_says_so_and_python_still_gets_its_environment(
) {
    let Some(pool) = test_pool().await else {
        return;
    };
    let d = FakeDocker::new();
    let w = world(pool, config(&d)).await;
    let git_lock = r#"{"lockfileVersion":3,"packages":{"":{},"node_modules/evil":{"resolved":"git+ssh://git@github.com/x/evil.git"}}}"#;
    push_python_with_frontend(&w, git_lock);
    turn_on(&w).await;
    w.orch.envs_tick().await;
    // the part that cannot be built is left out; what can be built is not lost
    let (env_state, _, test_command, error) = row(&w).await;
    assert_eq!(env_state, "ready", "{error:?}");
    assert_eq!(test_command.as_deref(), Some("python -m pytest -q"));
    assert!(!d.build_script().contains("npm ci"), "{}", d.build_script());
    let language: String = sqlx::query_scalar("SELECT language FROM repo_envs")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(language, "python");
}

#[tokio::test]
async fn a_node_repository_on_its_own_gets_the_node_check_and_a_missing_lock_file_is_said_in_words()
{
    let Some(pool) = test_pool().await else {
        return;
    };
    let d = FakeDocker::new();
    let w = world(pool, config(&d)).await;
    let dir = w.dir.path();
    let push = |manifest: &str, lock: Option<&str>| {
        let _ = std::fs::remove_dir_all(dir.join("nodework"));
        let lock_step = lock
            .map(|l| {
                std::fs::write(dir.join("node.lock"), l).unwrap();
                "cp ../node.lock package-lock.json && ".to_string()
            })
            .unwrap_or_default();
        sh(
            dir,
            &format!(
                "git clone -q {r} nodework && cd nodework && git config user.email a@b.c && git config user.name t && \
                 echo '{m}' > package.json && {lock_step}git add . && git commit -q -m node && git push -q origin main",
                r = w.remote().display(),
                m = manifest
            ),
        );
    };
    push(r#"{"name":"web","scripts":{"test":"vitest run"}}"#, None);
    turn_on(&w).await;
    w.orch.envs_tick().await;
    let (env_state, _, _, error) = row(&w).await;
    assert_eq!(env_state, "unsupported");
    assert!(error.unwrap().contains("no package-lock.json"));
    assert!(d.lines("run").is_empty());
    push(
        r#"{"name":"web","scripts":{"test":"vitest run"}}"#,
        Some(GOOD_LOCK),
    );
    look_again(&w).await;
    w.orch.envs_tick().await;
    let (env_state, _, test_command, error) = row(&w).await;
    assert_eq!(env_state, "ready", "{error:?}");
    assert_eq!(test_command.as_deref(), Some("/opt/env/bin/node-check"));
    let (language, links): (String, serde_json::Value) =
        sqlx::query_as("SELECT language, links FROM repo_envs")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(language, "node");
    assert_eq!(
        links,
        serde_json::json!([{"src": "/opt/env/node/node_modules", "dst": "node_modules"}])
    );
    let script = d.build_script();
    assert!(script.starts_with("set -eu\nproxy=\"$1\""), "{script}");
    assert!(
        !script.contains("python3"),
        "nothing of Python is installed for a Node repository"
    );
}

#[tokio::test]
async fn a_php_repository_that_needs_something_the_environment_cannot_have_says_so_and_nothing_is_built(
) {
    let Some(pool) = test_pool().await else {
        return;
    };
    let d = FakeDocker::new();
    let w = world(pool, config(&d)).await;
    push_php(&w);
    // a package needs an extension this environment cannot install
    sh(
        &w.dir.path().join("phpwork"),
        r#"echo '{"packages":[{"name":"a/b","require":{"ext-swoole":"*"}}]}' > composer.lock && git add -A && git commit -q -m x && git push -q origin main"#,
    );
    turn_on(&w).await;
    w.orch.envs_tick().await;
    let (state, _, _, error) = row(&w).await;
    assert_eq!(state, "unsupported");
    assert!(error.unwrap().contains("swoole"));
    assert!(d.lines("run").is_empty());
}

#[tokio::test]
async fn a_go_module_in_another_repository_of_the_owner_is_fetched_with_a_token_that_lives_for_the_build_only(
) {
    let Some(pool) = test_pool().await else {
        return;
    };
    let d = FakeDocker::new();
    let w = world(pool, config(&d)).await;
    w.set_flag("module_host");
    w.set_flag("token_per_service");
    push_go_with_a_private_module(&w);
    turn_on(&w).await;
    w.orch.envs_tick().await;
    let (env_state, _, _, error) = row(&w).await;
    assert_eq!(env_state, "ready", "{error:?}");

    // a token to read the base branch, and one for the one repository of the owner that go.mod names (not for somebody
    // else's, and not for a public library)
    assert_eq!(
        w.read_state("mint.log").lines().collect::<Vec<_>>(),
        vec!["org/repo", "org/shared"]
    );
    // the builder was given the header for that repository's address in a folder and a file only its owner can read
    let (text, modes) = d.tokens_given().expect("the builder was given the tokens");
    assert_eq!(modes, "700 600");
    assert_eq!(
        text,
        "[http \"https://github.com/org/shared\"]\n\textraheader = \"AUTHORIZATION: basic eC1hY2Nlc3MtdG9rZW46dG9rLWNvbnRlbnRzOnJlYWRAb3JnL3NoYXJlZA==\"\n"
    );
    assert!(
        d.deps_listing().contains("./.tl/gitconfig"),
        "{}",
        d.deps_listing()
    );
    // the script names the repository and the file and carries no secret; nor does anything docker was asked to do
    let script = d.build_script();
    assert!(
        script.contains("export GOPRIVATE=github.com/org/shared GIT_CONFIG_GLOBAL=/deps/.tl/gitconfig GIT_TERMINAL_PROMPT=0\n"),
        "{script}"
    );
    assert!(script.contains("rm -rf /opt/env/gomod/cache/vcs"));
    for (what, said) in [("script", &script), ("docker", &d.log())] {
        for secret in ["tok-contents", "eC1hY2Nl"] {
            assert!(!said.contains(secret), "{what} has {secret}");
        }
    }
    let runs = d.lines("run");
    assert_eq!(runs.len(), 1);
    assert!(!runs[0].contains(" -e "), "{}", runs[0]);
    // nothing of it is left: not the folder of the build, and not the file
    assert!(!w
        .dir
        .path()
        .join("data/envs")
        .read_dir()
        .map(|mut r| r.next().is_some())
        .unwrap_or(false));

    // looked at again: the image is there, so no new token for the module's repository
    look_again(&w).await;
    w.orch.envs_tick().await;
    assert_eq!(d.lines("run").len(), 1);
    assert_eq!(w.read_state("mint.log").matches("org/shared").count(), 1);
}

#[tokio::test]
async fn a_module_the_app_cannot_read_fails_the_build_with_its_name_before_anything_runs_and_the_next_try_works(
) {
    let Some(pool) = test_pool().await else {
        return;
    };
    let d = FakeDocker::new();
    let w = world(pool, config(&d)).await;
    w.set_flag("module_host");
    push_go_with_a_private_module(&w);
    std::fs::write(w.state_dir().join("mint_refused"), "org/shared\n").unwrap();
    turn_on(&w).await;
    w.orch.envs_tick().await;
    let (env_state, image, _, error) = row(&w).await;
    assert_eq!(env_state, "failed");
    assert!(image.is_none());
    let error = error.unwrap();
    assert!(
        error.contains("cannot read org/shared") && error.contains("go.mod"),
        "{error}"
    );
    assert!(
        d.lines("run").is_empty(),
        "no builder for a build that cannot have its modules"
    );
    assert!(d.tokens_given().is_none());

    // the person who runs the App gives it the repository; the next try builds
    std::fs::remove_file(w.state_dir().join("mint_refused")).unwrap();
    sqlx::query("UPDATE repo_envs SET state = 'queued', checked_at = NULL")
        .execute(&w.pool)
        .await
        .unwrap();
    w.orch.envs_tick().await;
    let (env_state, _, _, error) = row(&w).await;
    assert_eq!(env_state, "ready", "{error:?}");
    assert_eq!(d.lines("run").len(), 1);
}

#[tokio::test]
async fn a_failed_build_never_says_a_token() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let d = FakeDocker::new();
    let w = world(pool, config(&d)).await;
    w.set_flag("module_host");
    w.set_flag("token_per_service");
    push_go_with_a_private_module(&w);
    turn_on(&w).await;
    // docker says what failed, and what it says holds the token and the header made from it
    let leak = "fatal: Authorization: basic eC1hY2Nlc3MtdG9rZW46dG9rLWNvbnRlbnRzOnJlYWRAb3JnL3NoYXJlZA== for tok-contents:read@org/shared";
    std::fs::write(d.dir.path().join("build_says"), leak).unwrap();
    d.set("build_fails", true);
    w.orch.envs_tick().await;
    let (env_state, _, _, error) = row(&w).await;
    assert_eq!(env_state, "failed");
    let error = error.unwrap();
    assert!(
        error.contains("fatal: Authorization: basic *** for ***"),
        "{error}"
    );
    let (audit,): (String,) = sqlx::query_as(
        "SELECT detail::text FROM audit_events WHERE action = 'env.failed' ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert!(
        !audit.contains("tok-contents") && !audit.contains("eC1hY2Nl"),
        "{audit}"
    );
}

#[tokio::test]
async fn nothing_is_fetched_with_a_token_when_the_source_is_not_github_or_the_setting_is_off() {
    for (flag, private_modules) in [(false, true), (true, false)] {
        let Some(pool) = test_pool().await else {
            return;
        };
        let d = FakeDocker::new();
        let w = world(pool, config_with(&d, private_modules)).await;
        if flag {
            w.set_flag("module_host");
        }
        push_go_with_a_private_module(&w);
        turn_on(&w).await;
        w.orch.envs_tick().await;
        let (env_state, _, _, error) = row(&w).await;
        assert_eq!(env_state, "ready", "{error:?}");
        // the modules are public to the build as far as it knows: the script is the one every Go repository gets
        let script = d.build_script();
        assert!(
            !script.contains("GOPRIVATE") && !script.contains("GIT_CONFIG"),
            "{script}"
        );
        assert_eq!(
            w.read_state("mint.log").lines().collect::<Vec<_>>(),
            vec!["org/repo"],
            "no token but the one that reads the base branch"
        );
        assert!(d.tokens_given().is_none());
    }
}
