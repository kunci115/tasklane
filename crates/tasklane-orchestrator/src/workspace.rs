//! Git work for the development step: a bare mirror per service, and one
//! worktree per run.
//!
//! Safety rules, because the development agent controls the worktree's files:
//! * Git is never run "inside" the agent's directory in the usual way. Commands
//!   that touch the worktree name its git directory and work tree explicitly
//!   (taken from the mirror before the agent starts), and switch off every config
//!   key that can run a program (`core.fsmonitor`, `core.hooksPath`, ...), so a
//!   planted `.git` directory or file cannot execute anything.
//! * Credentials never appear on a command line: a URL carrying a token is split,
//!   and the token goes in as an HTTP header through git's environment config.
//! * Every git call has a time limit and is killed with its process group on drop.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use sha2::{Digest, Sha256};
use tokio::process::Command;

use crate::Error;

const GIT_TIMEOUT: Duration = Duration::from_secs(600);

/// Settings that stop git from running programs named in repository config.
const HARDEN: [&str; 12] = [
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.untrackedCache=false",
    "-c",
    "protocol.ext.allow=never",
    "-c",
    "core.sshCommand=false",
    "-c",
    "diff.external=",
];

#[derive(Clone)]
pub struct Workspaces {
    root: PathBuf,
}

/// What bringing the base branch into a ticket's branch did (see `Workspaces::merge_base`).
#[derive(Debug, PartialEq, Eq)]
pub enum MergeOutcome {
    UpToDate,
    Clean,
    Conflicts(Vec<String>),
}

pub struct Prepared {
    pub mirror: PathBuf,
    pub worktree: PathBuf,
    /// The worktree's administrative directory inside the mirror (trusted; the agent cannot change it).
    pub gitdir: PathBuf,
    pub branch: String,
    /// The branch on the ticket source was ahead of tasklane's own copy: a person pushed to it, and this
    /// checkout starts from their commit.
    pub adopted: bool,
}

/// Split `https://user:token@host/path` into the clean URL and the `user:token` pair.
fn split_credentials(url: &str) -> (String, Option<String>) {
    if let (Some(i), Some(j)) = (url.find("://"), url.rfind('@')) {
        let after_scheme = &url[i + 3..];
        let host_part_end = after_scheme
            .find('/')
            .map(|p| p + i + 3)
            .unwrap_or(url.len());
        if j > i && j < host_part_end {
            return (
                format!("{}{}", &url[..i + 3], &url[j + 1..]),
                Some(url[i + 3..j].to_string()),
            );
        }
    }
    (url.to_string(), None)
}

/// Remove the credential from a URL before it can reach a log line.
pub fn scrub_url(url: &str) -> String {
    match split_credentials(url) {
        (clean, Some(_)) => {
            let i = clean.find("://").map(|i| i + 3).unwrap_or(0);
            format!("{}***@{}", &clean[..i], &clean[i..])
        }
        (clean, None) => clean,
    }
}

struct Run<'a> {
    dir: &'a Path,
    /// (git dir, work tree) to use instead of discovering them from `dir`.
    explicit: Option<(&'a Path, &'a Path)>,
    credentials: Option<String>,
}

async fn run(r: Run<'_>, args: &[&str]) -> Result<String, Error> {
    let mut cmd = Command::new("git");
    cmd.args(HARDEN).args(args).current_dir(r.dir);
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", r.dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "tasklane")
        .env("GIT_AUTHOR_EMAIL", "tasklane@users.noreply.invalid")
        .env("GIT_COMMITTER_NAME", "tasklane")
        .env("GIT_COMMITTER_EMAIL", "tasklane@users.noreply.invalid");
    if let Some((gitdir, tree)) = r.explicit {
        cmd.env("GIT_DIR", gitdir).env("GIT_WORK_TREE", tree);
    }
    // Slow or stalled transfers fail instead of hanging forever.
    let mut config: Vec<(&str, String)> = vec![
        ("http.lowSpeedLimit", "1000".into()),
        ("http.lowSpeedTime", "60".into()),
    ];
    if let Some(c) = &r.credentials {
        config.push((
            "http.extraHeader",
            format!("Authorization: Basic {}", STANDARD.encode(c)),
        ));
    }
    cmd.env("GIT_CONFIG_COUNT", config.len().to_string());
    for (i, (k, v)) in config.iter().enumerate() {
        cmd.env(format!("GIT_CONFIG_KEY_{i}"), k)
            .env(format!("GIT_CONFIG_VALUE_{i}"), v);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let out = match tokio::time::timeout(GIT_TIMEOUT, cmd.output()).await {
        Err(_) => {
            return Err(Error::Git(format!(
                "git {} timed out",
                args.first().copied().unwrap_or("")
            )))
        }
        Ok(Err(e)) => return Err(Error::Git(e.to_string())),
        Ok(Ok(o)) => o,
    };
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let mut msg = format!(
            "git {} failed: {}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&out.stderr)
        );
        if let Some(c) = r.credentials.as_deref() {
            for part in c.split(':') {
                if part.len() > 3 {
                    msg = msg.replace(part, "***");
                }
            }
        }
        Err(Error::Git(msg.trim().to_string()))
    }
}

async fn git(dir: &Path, args: &[&str]) -> Result<String, Error> {
    run(
        Run {
            dir,
            explicit: None,
            credentials: None,
        },
        args,
    )
    .await
}

async fn git_net(dir: &Path, args: &[&str], credentials: Option<String>) -> Result<String, Error> {
    run(
        Run {
            dir,
            explicit: None,
            credentials,
        },
        args,
    )
    .await
}

/// Directories that never hold a project of their own: dependencies, build output, assets and documents. They are
/// not entered while looking for project files, so a vendored copy or a build folder is never taken for a project.
const NOT_PROJECTS: &[&str] = &[
    "node_modules",
    "vendor",
    "dist",
    "build",
    "out",
    "target",
    "public",
    "static",
    "assets",
    "images",
    "img",
    "fonts",
    "docs",
    "doc",
    "data",
    "coverage",
];

/// At most this many directories are listed in one step of the search for project files, and at most this many
/// project files are read; a repository with more is read up to the limit, in path order.
const MAX_DIRS: usize = 200;
pub const MAX_PROJECT_FILES: usize = 40;

/// A directory name worth entering: a plain name that is not on the `NOT_PROJECTS` list and is not hidden.
fn enterable(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !NOT_PROJECTS.contains(&name)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// The entries directly inside each of `dirs` ("" is the root) at commit `sha`: (is a directory, full path). One
/// `git ls-tree` call whatever the number of directories. Cost: O(entries listed).
async fn ls_entries(
    mirror: &Path,
    sha: &str,
    dirs: &[String],
) -> Result<Vec<(bool, String)>, Error> {
    let mut args: Vec<String> = vec!["ls-tree".into(), "-z".into(), sha.to_string()];
    if !dirs.is_empty() {
        args.push("--".into());
        args.extend(dirs.iter().map(|d| format!("{d}/")));
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = git(mirror, &args).await?;
    Ok(out
        .split('\0')
        .filter_map(|entry| {
            let (meta, path) = entry.split_once('\t')?;
            let kind = meta.split_whitespace().nth(1)?;
            Some((kind == "tree", path.to_string()))
        })
        .collect())
}

/// Paths of the files named in `wanted` (`go.mod`, `package.json`) that sit in the root of commit `sha` or at most two
/// directories below it, sorted, at most `MAX_PROJECT_FILES`. A project is usually at the root, or one level down
/// (`api/`, `web/`), or two (`tools/extract/`); further down it is not looked for.
/// Cost: three `git ls-tree` calls (the root, the directories one level down, the ones two levels down), each over at
/// most `MAX_DIRS` directories: O(D + entries listed) for D directories, and not the size of the repository.
async fn project_files(mirror: &Path, sha: &str, wanted: &[&str]) -> Result<Vec<String>, Error> {
    if wanted.is_empty() {
        return Ok(vec![]);
    }
    let wanted_name = |path: &str| wanted.contains(&path.rsplit('/').next().unwrap_or(""));
    let mut found = Vec::new();
    let mut level: Vec<String> = Vec::new();
    let mut dirs: Vec<String> = vec![];
    for step in 0..3 {
        let entries = ls_entries(mirror, sha, &dirs).await?;
        level.clear();
        for (is_dir, path) in entries {
            let name = path.rsplit('/').next().unwrap_or("");
            if is_dir {
                if step < 2 && enterable(name) {
                    level.push(path);
                }
            } else if wanted_name(&path) {
                found.push(path);
            }
        }
        if level.is_empty() {
            break;
        }
        level.sort();
        level.truncate(MAX_DIRS);
        dirs = std::mem::take(&mut level);
    }
    found.sort();
    found.dedup();
    found.truncate(MAX_PROJECT_FILES);
    Ok(found)
}

impl Workspaces {
    pub fn new(root: PathBuf) -> Self {
        Workspaces { root }
    }

    fn mirror_path(&self, service: &str) -> PathBuf {
        let h = format!("{:x}", Sha256::digest(service.as_bytes()));
        self.root.join("mirrors").join(format!("{}.git", &h[..16]))
    }

    async fn ensure_mirror(&self, service: &str) -> Result<PathBuf, Error> {
        let mirror = self.mirror_path(service);
        tokio::fs::create_dir_all(&mirror)
            .await
            .map_err(|e| Error::Git(e.to_string()))?;
        if !mirror.join("HEAD").exists() {
            git(&mirror, &["init", "--bare", "-q", "."]).await?;
        }
        Ok(mirror)
    }

    /// Remove any worktree (registered or leftover on disk) that holds `branch`,
    /// so a crashed earlier run cannot block this one.
    async fn clear_branch(&self, mirror: &Path, branch: &str) {
        if let Ok(list) = git(mirror, &["worktree", "list", "--porcelain"]).await {
            let mut path: Option<String> = None;
            for line in list.lines() {
                if let Some(p) = line.strip_prefix("worktree ") {
                    path = Some(p.to_string());
                } else if line == format!("branch refs/heads/{branch}") {
                    if let Some(p) = &path {
                        if Path::new(p) != mirror {
                            let _ = git(mirror, &["worktree", "remove", "--force", p]).await;
                            let _ = tokio::fs::remove_dir_all(p).await;
                        }
                    }
                }
            }
        }
        let _ = git(mirror, &["worktree", "prune"]).await;
    }

    /// Forget the local copy of `branch`: work on it starts again from the base. Nothing happens
    /// if there is none.
    pub async fn drop_branch(&self, service: &str, branch: &str) {
        if let Ok(mirror) = self.ensure_mirror(service).await {
            self.clear_branch(&mirror, branch).await;
            let _ = git(&mirror, &["branch", "-q", "-D", "--", branch]).await;
        }
    }

    /// Update the mirror from `url` and make a worktree on `branch`, starting
    /// from the branch itself if it exists in the mirror, else from `base`.
    pub async fn prepare(
        &self,
        service: &str,
        url: &str,
        base: &str,
        branch: &str,
        run_id: i64,
    ) -> Result<Prepared, Error> {
        let mirror = self.ensure_mirror(service).await?;
        let (clean, creds) = split_credentials(url);
        // Branches we made ourselves (refs/heads/*) stay; refs/remotes/origin/* mirrors the source.
        git_net(
            &mirror,
            &[
                "fetch",
                "--prune",
                "-q",
                &clean,
                "+refs/heads/*:refs/remotes/origin/*",
            ],
            creds,
        )
        .await?;
        self.clear_branch(&mirror, branch).await;
        let worktree = self.root.join("work").join(format!("{run_id}"));
        if worktree.exists() {
            let _ = git(
                &mirror,
                &["worktree", "remove", "--force", worktree.to_str().unwrap()],
            )
            .await;
            let _ = tokio::fs::remove_dir_all(&worktree).await;
        }
        // Where work on this branch goes on from. Our own copy, unless a person pushed to the branch on the
        // source since: then their commit is the truth (starting from the older copy would send the work
        // back to what they already fixed, and a push of it would be refused). Never the other way round.
        let local = git(
            &mirror,
            &[
                "rev-parse",
                "--verify",
                "-q",
                &format!("refs/heads/{branch}"),
            ],
        )
        .await
        .ok()
        .map(|o| o.trim().to_string());
        let remote = git(
            &mirror,
            &[
                "rev-parse",
                "--verify",
                "-q",
                &format!("refs/remotes/origin/{branch}"),
            ],
        )
        .await
        .ok()
        .map(|o| o.trim().to_string());
        let (start, adopted) = match (&local, &remote) {
            (Some(l), Some(r)) if l != r => {
                let ahead_of_source = git(&mirror, &["merge-base", "--is-ancestor", r, l])
                    .await
                    .is_ok();
                if ahead_of_source {
                    (format!("refs/heads/{branch}"), false)
                } else {
                    (format!("refs/remotes/origin/{branch}"), true)
                }
            }
            (Some(_), _) => (format!("refs/heads/{branch}"), false),
            (None, _) => (format!("refs/remotes/origin/{base}"), false),
        };
        tokio::fs::create_dir_all(worktree.parent().unwrap())
            .await
            .map_err(|e| Error::Git(e.to_string()))?;
        git(
            &mirror,
            &[
                "worktree",
                "add",
                "-q",
                "-B",
                branch,
                worktree.to_str().unwrap(),
                &start,
            ],
        )
        .await?;
        let gitdir = self.worktree_gitdir(&worktree).await?;
        Ok(Prepared {
            mirror,
            worktree,
            gitdir,
            branch: branch.to_string(),
            adopted,
        })
    }

    /// Read where git put the worktree's admin directory, before the agent can touch the file.
    async fn worktree_gitdir(&self, worktree: &Path) -> Result<PathBuf, Error> {
        let text = tokio::fs::read_to_string(worktree.join(".git"))
            .await
            .map_err(|e| Error::Git(e.to_string()))?;
        let dir = text
            .trim()
            .strip_prefix("gitdir:")
            .map(str::trim)
            .ok_or_else(|| Error::Git("worktree has no gitdir file".into()))?;
        Ok(PathBuf::from(dir))
    }

    /// A read-only checkout of the base branch, for questions. Detached, so it
    /// cannot move any branch.
    pub async fn prepare_readonly(
        &self,
        service: &str,
        url: &str,
        base: &str,
        run_id: i64,
    ) -> Result<Prepared, Error> {
        let mirror = self.ensure_mirror(service).await?;
        let (clean, creds) = split_credentials(url);
        git_net(
            &mirror,
            &[
                "fetch",
                "--prune",
                "-q",
                &clean,
                "+refs/heads/*:refs/remotes/origin/*",
            ],
            creds,
        )
        .await?;
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let worktree = self.root.join("ask").join(format!("{run_id}-{nonce}"));
        tokio::fs::create_dir_all(worktree.parent().unwrap())
            .await
            .map_err(|e| Error::Git(e.to_string()))?;
        git(
            &mirror,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                worktree.to_str().unwrap(),
                &format!("refs/remotes/origin/{base}"),
            ],
        )
        .await?;
        let gitdir = self.worktree_gitdir(&worktree).await?;
        Ok(Prepared {
            mirror,
            worktree,
            gitdir,
            branch: String::new(),
            adopted: false,
        })
    }

    /// What the base branch holds, read from the source as it is now without a checkout: the commit, the names of the
    /// root entries, and the text of the files wanted: those of `paths` that exist, and every file named in
    /// `discover` (`go.mod`, `package.json`) in the root or at most two directories below it, so a project that lives
    /// in `api/` or `tools/extract/` is found too (see `project_files`).
    /// Cost: one fetch (network, proportional to the objects that are new), `ls-tree` O(E) for E root entries, three
    /// more `ls-tree` calls over at most `MAX_DIRS` directories, and one `git show` per file read (the paths asked
    /// for and at most `MAX_PROJECT_FILES` found): nothing is checked out and nothing is copied.
    pub async fn read_root(
        &self,
        service: &str,
        url: &str,
        base: &str,
        paths: &[&str],
        discover: &[&str],
    ) -> Result<
        (
            String,
            Vec<String>,
            std::collections::BTreeMap<String, String>,
        ),
        Error,
    > {
        let mirror = self.ensure_mirror(service).await?;
        let (clean, creds) = split_credentials(url);
        git_net(
            &mirror,
            &[
                "fetch",
                "--prune",
                "-q",
                &clean,
                "+refs/heads/*:refs/remotes/origin/*",
            ],
            creds,
        )
        .await?;
        let sha = git(
            &mirror,
            &[
                "rev-parse",
                "--verify",
                "-q",
                &format!("refs/remotes/origin/{base}^{{commit}}"),
            ],
        )
        .await?
        .trim()
        .to_string();
        let names = git(&mirror, &["ls-tree", "--name-only", &sha])
            .await?
            .lines()
            .map(str::to_string)
            .collect();
        let mut files = std::collections::BTreeMap::new();
        for p in paths {
            if let Ok(text) = git(&mirror, &["show", &format!("{sha}:{p}")]).await {
                files.insert((*p).to_string(), text);
            }
        }
        for p in project_files(&mirror, &sha, discover).await? {
            if files.contains_key(&p) {
                continue;
            }
            if let Ok(text) = git(&mirror, &["show", &format!("{sha}:{p}")]).await {
                files.insert(p, text);
            }
        }
        Ok((sha, names, files))
    }

    /// Keep `pattern` (one line of gitignore syntax) out of what `git add -A` stages in this repository's checkouts,
    /// without touching the repository's own `.gitignore`: what the environment copies in (a PHP `vendor`) must never
    /// become part of a pull request, even in a repository that does not ignore it. The line goes in the mirror's
    /// `info/exclude`, which every checkout of the mirror reads.
    /// Cost: O(size of the exclude file), a few lines; an existing line is not added again.
    pub async fn exclude(&self, p: &Prepared, pattern: &str) -> Result<(), Error> {
        if pattern.is_empty() || pattern.contains(['\n', '\r', '\0']) {
            return Err(Error::Git("not a pattern".into()));
        }
        let dir = p.mirror.join("info");
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| Error::Git(e.to_string()))?;
        let file = dir.join("exclude");
        let have = tokio::fs::read_to_string(&file).await.unwrap_or_default();
        if have.lines().any(|l| l == pattern) {
            return Ok(());
        }
        use tokio::io::AsyncWriteExt;
        let mut f = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&file)
            .await
            .map_err(|e| Error::Git(e.to_string()))?;
        let lead = if have.is_empty() || have.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        f.write_all(format!("{lead}{pattern}\n").as_bytes())
            .await
            .map_err(|e| Error::Git(e.to_string()))
    }

    /// A read-only checkout of one exact commit already in the mirror (the head a reviewer looks at), detached so it
    /// cannot move any branch. Nothing is fetched.
    pub async fn prepare_readonly_at(
        &self,
        service: &str,
        commit: &str,
        run_id: i64,
    ) -> Result<Prepared, Error> {
        if commit.len() < 7 || commit.len() > 64 || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Error::Git("not a commit id".into()));
        }
        let mirror = self.ensure_mirror(service).await?;
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let worktree = self.root.join("ask").join(format!("{run_id}-{nonce}"));
        tokio::fs::create_dir_all(worktree.parent().unwrap())
            .await
            .map_err(|e| Error::Git(e.to_string()))?;
        git(
            &mirror,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                worktree.to_str().unwrap(),
                commit,
            ],
        )
        .await?;
        let gitdir = self.worktree_gitdir(&worktree).await?;
        Ok(Prepared {
            mirror,
            worktree,
            gitdir,
            branch: String::new(),
            adopted: false,
        })
    }

    /// Commit everything the agent changed. Returns false if nothing changed.
    /// Runs with an explicit, trusted git directory; see the module notes.
    /// Commit everything. `author` ("Name <email>") is whom the commit is credited to; the committer is always tasklane.
    pub async fn commit_all(
        &self,
        p: &Prepared,
        message: &str,
        author: Option<&str>,
    ) -> Result<bool, Error> {
        let r = || Run {
            dir: &p.mirror,
            explicit: Some((&p.gitdir, &p.worktree)),
            credentials: None,
        };
        run(r(), &["add", "-A"]).await?;
        // a merge in progress is committed even when it leaves the tree as it was: the base must become an ancestor
        let merging = run(r(), &["rev-parse", "-q", "--verify", "MERGE_HEAD"])
            .await
            .is_ok();
        if !merging && run(r(), &["diff", "--cached", "--quiet"]).await.is_ok() {
            return Ok(false);
        }
        let mut args = vec!["commit", "-q", "--no-verify"];
        if merging {
            args.push("--allow-empty");
        }
        if let Some(a) = author {
            args.extend(["--author", a]);
        }
        args.extend(["-m", message]);
        run(r(), &args).await?;
        Ok(true)
    }

    /// Bring `base` into the branch of this checkout without committing: the answer says whether there was
    /// nothing to bring, it went in cleanly (staged, to be committed), or these files conflict (their markers are
    /// in the checkout, for the developer to resolve). Runs with an explicit, trusted git directory.
    pub async fn merge_base(&self, p: &Prepared, base: &str) -> Result<MergeOutcome, Error> {
        let r = || Run {
            dir: &p.mirror,
            explicit: Some((&p.gitdir, &p.worktree)),
            credentials: None,
        };
        let said = run(
            r(),
            &[
                "merge",
                "--no-commit",
                "--no-ff",
                &format!("refs/remotes/origin/{base}"),
            ],
        )
        .await;
        // NUL separated, so a name with spaces, quotes or non-ASCII letters comes out as it is on disk
        let files = run(r(), &["diff", "--name-only", "-z", "--diff-filter=U"])
            .await
            .unwrap_or_default();
        let files: Vec<String> = files
            .split('\0')
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect();
        if !files.is_empty() {
            return Ok(MergeOutcome::Conflicts(files));
        }
        match said {
            Ok(out) if out.contains("Already up to date") => Ok(MergeOutcome::UpToDate),
            Ok(_) => Ok(MergeOutcome::Clean),
            Err(e) => Err(e),
        }
    }

    /// Put tasklane's own copy of `branch` back on `to` (a push of a newer commit did not go through).
    pub async fn reset_branch(&self, service: &str, branch: &str, to: &str) {
        let mirror = self.mirror_path(service);
        self.clear_branch(&mirror, branch).await;
        let _ = git(&mirror, &["branch", "-q", "-f", branch, to]).await;
    }

    /// Does this checkout's branch hold commits the source does not have yet (a merge made in an earlier try
    /// that was not pushed)?
    pub async fn ahead_of_source(&self, p: &Prepared) -> bool {
        let rev = |r: String| {
            let mirror = p.mirror.clone();
            async move {
                git(&mirror, &["rev-parse", "--verify", "-q", &r])
                    .await
                    .ok()
                    .map(|o| o.trim().to_string())
            }
        };
        let (Some(local), Some(remote)) = (
            rev(format!("refs/heads/{}", p.branch)).await,
            rev(format!("refs/remotes/origin/{}", p.branch)).await,
        ) else {
            return false;
        };
        local != remote
            && git(&p.mirror, &["merge-base", "--is-ancestor", &remote, &local])
                .await
                .is_ok()
    }

    pub async fn remove_worktree(&self, p: &Prepared) {
        let _ = git(
            &p.mirror,
            &[
                "worktree",
                "remove",
                "--force",
                p.worktree.to_str().unwrap(),
            ],
        )
        .await;
        let _ = tokio::fs::remove_dir_all(&p.worktree).await;
    }

    /// Delete leftover worktree directories older than `max_age` (from crashed runs).
    pub async fn sweep(&self, max_age: Duration) {
        for sub in ["work", "ask"] {
            let Ok(mut rd) = tokio::fs::read_dir(self.root.join(sub)).await else {
                continue;
            };
            while let Ok(Some(e)) = rd.next_entry().await {
                let old = e
                    .metadata()
                    .await
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.elapsed().ok())
                    .map(|a| a > max_age)
                    .unwrap_or(false);
                if old {
                    let _ = tokio::fs::remove_dir_all(e.path()).await;
                }
            }
        }
        // the agent's live logs: a week is long enough to read what a finished run did
        if let Ok(mut rd) = tokio::fs::read_dir(self.root.join("live")).await {
            while let Ok(Some(e)) = rd.next_entry().await {
                let old = e
                    .metadata()
                    .await
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.elapsed().ok())
                    .map(|a| a > Duration::from_secs(7 * 24 * 3600))
                    .unwrap_or(false);
                if old && e.path().extension().is_some_and(|x| x == "jsonl") {
                    let _ = tokio::fs::remove_file(e.path()).await;
                }
            }
        }
        if let Ok(mut rd) = tokio::fs::read_dir(self.root.join("mirrors")).await {
            while let Ok(Some(e)) = rd.next_entry().await {
                let _ = git(&e.path(), &["worktree", "prune"]).await;
            }
        }
    }

    /// Unified diff and changed paths of `branch` against `origin/<base>` in the
    /// mirror. Paths come from `-z --no-renames`: no quoting, and a rename lists
    /// both the old and the new name, so moving a protected file away is visible.
    pub async fn diff(
        &self,
        service: &str,
        base: &str,
        branch: &str,
    ) -> Result<(String, Vec<String>), Error> {
        let mirror = self.mirror_path(service);
        let range = format!("refs/remotes/origin/{base}...refs/heads/{branch}");
        let diff = git(&mirror, &["diff", "--no-renames", "--no-ext-diff", &range]).await?;
        let names = git(
            &mirror,
            &["diff", "--name-only", "-z", "--no-renames", &range],
        )
        .await?;
        Ok((
            diff,
            names
                .split('\0')
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
        ))
    }

    pub async fn head(&self, service: &str, branch: &str) -> Result<String, Error> {
        let mirror = self.mirror_path(service);
        Ok(
            git(&mirror, &["rev-parse", &format!("refs/heads/{branch}")])
                .await?
                .trim()
                .to_string(),
        )
    }

    /// Fetch one branch of the source into the mirror's local branches.
    pub async fn fetch_branch(&self, service: &str, url: &str, branch: &str) -> Result<(), Error> {
        let mirror = self.mirror_path(service);
        let (clean, creds) = split_credentials(url);
        git_net(
            &mirror,
            &[
                "fetch",
                "-q",
                &clean,
                &format!("+refs/heads/{branch}:refs/heads/{branch}"),
            ],
            creds,
        )
        .await?;
        Ok(())
    }

    /// The change a pull request proposes: the base branch and the pull request's head (also for a
    /// fork, through GitHub's `refs/pull/<n>/head`), compared in the mirror. Nothing is checked out.
    pub async fn pull_diff(
        &self,
        service: &str,
        url: &str,
        base: &str,
        pr: &str,
    ) -> Result<(String, Vec<String>), Error> {
        if pr.is_empty() || !pr.bytes().all(|b| b.is_ascii_digit()) {
            return Err(Error::Fatal("a pull request number is digits only".into()));
        }
        let mirror = self.ensure_mirror(service).await?;
        let (clean, creds) = split_credentials(url);
        git_net(
            &mirror,
            &[
                "fetch",
                "-q",
                &clean,
                &format!("+refs/heads/{base}:refs/remotes/origin/{base}"),
                &format!("+refs/pull/{pr}/head:refs/heads/pull-{pr}"),
            ],
            creds,
        )
        .await?;
        self.diff(service, base, &format!("pull-{pr}")).await
    }

    /// A person may have pushed to `branch` on the source since tasklane's own copy was made. When the
    /// source is ahead (or the two have parted), our copy moves to the source's commit, which is returned;
    /// otherwise nothing changes. Used before a push, which would be refused for an older copy.
    pub async fn adopt_remote_tip(
        &self,
        service: &str,
        url: &str,
        branch: &str,
    ) -> Result<Option<String>, Error> {
        let mirror = self.ensure_mirror(service).await?;
        let (clean, creds) = split_credentials(url);
        git_net(
            &mirror,
            &[
                "fetch",
                "--prune",
                "-q",
                &clean,
                "+refs/heads/*:refs/remotes/origin/*",
            ],
            creds,
        )
        .await?;
        let rev = |r: String| {
            let mirror = mirror.clone();
            async move {
                git(&mirror, &["rev-parse", "--verify", "-q", &r])
                    .await
                    .ok()
                    .map(|o| o.trim().to_string())
            }
        };
        let (Some(local), Some(remote)) = (
            rev(format!("refs/heads/{branch}")).await,
            rev(format!("refs/remotes/origin/{branch}")).await,
        ) else {
            return Ok(None);
        };
        if local == remote
            || git(&mirror, &["merge-base", "--is-ancestor", &remote, &local])
                .await
                .is_ok()
        {
            return Ok(None);
        }
        self.clear_branch(&mirror, branch).await;
        git(
            &mirror,
            &[
                "branch",
                "-q",
                "-f",
                branch,
                &format!("refs/remotes/origin/{branch}"),
            ],
        )
        .await?;
        Ok(Some(remote))
    }

    pub async fn push(&self, service: &str, url: &str, branch: &str) -> Result<(), Error> {
        let mirror = self.mirror_path(service);
        let (clean, creds) = split_credentials(url);
        git_net(
            &mirror,
            &[
                "push",
                "-q",
                &clean,
                &format!("refs/heads/{branch}:refs/heads/{branch}"),
            ],
            creds,
        )
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_directories_that_can_hold_a_project_are_entered() {
        for ok in ["api", "web", "tools", "a.b", "x_y", "x-y", "Admin2"] {
            assert!(enterable(ok), "{ok}");
        }
        for bad in [
            "",
            ".github",
            ".git",
            "node_modules",
            "vendor",
            "dist",
            "public",
            "docs",
            "data",
            "a b",
            "a$b",
            "a;b",
            "é",
        ] {
            assert!(!enterable(bad), "{bad}");
        }
    }

    #[test]
    fn urls_lose_their_credentials() {
        assert_eq!(
            scrub_url("https://x-access-token:abc123@github.com/o/r.git"),
            "https://***@github.com/o/r.git"
        );
        assert_eq!(
            scrub_url("https://github.com/o/r.git"),
            "https://github.com/o/r.git"
        );
        assert_eq!(scrub_url("file:///tmp/x.git"), "file:///tmp/x.git");
    }

    #[test]
    fn credentials_are_split_off_the_url() {
        assert_eq!(
            split_credentials("https://x-access-token:tok@github.com/o/r.git"),
            (
                "https://github.com/o/r.git".to_string(),
                Some("x-access-token:tok".to_string())
            )
        );
        assert_eq!(
            split_credentials("https://github.com/o/r.git"),
            ("https://github.com/o/r.git".to_string(), None)
        );
        // an @ in the path is not a credential
        assert_eq!(
            split_credentials("https://github.com/o/r@v1.git"),
            ("https://github.com/o/r@v1.git".to_string(), None)
        );
    }
}
