//! The Go part of a prepared environment (docs/design/09-repository-environments.md): an official Go toolchain,
//! pinned by version and checksum, the modules of every `go.mod` the repository has, downloaded without running any of
//! their code, the standard library compiled once, and one command that runs what a Go module's CI usually runs
//! (build, vet and test), offline.
//!
//! The modules are fetched from `go.sum`: Go checks every download against the hashes the repository committed, so the
//! checksum database is not consulted (`GOSUMDB=off`) and the build reaches three hosts only: `go.dev` (which sends the
//! toolchain on to `dl.google.com`) and `proxy.golang.org`. A module that is replaced by a directory of the checkout is
//! refused now, in words, instead of failing halfway. The toolchain is never downloaded by Go itself
//! (`GOTOOLCHAIN=local`): a `go.mod` that asks for a newer one than this build knows is refused with the version it
//! needs.
//!
//! A module that lives in another repository of the same owner (`github.com/Owner/shared`) is private as far as the
//! public proxy is concerned. Those are fetched from GitHub itself with a read-only token of their own, one for each
//! repository, that the build reads from a file it is given and that never reaches the image (docs/design/09, section 9).
//! `go.sum` still decides what is accepted: a download whose hash is not the one the repository committed is refused.
//!
//! The developer's sandbox cannot run a program from `/tmp` or from its home directory (both are mounted `noexec`), and
//! `go test` runs the test binaries it builds, so the check keeps Go's temporary files and build cache in `/work/.tl-go`,
//! which holds a `.gitignore` of its own and never reaches a commit. A package that embeds a directory the build makes
//! (`//go:embed all:dist`) does not compile in a checkout that has not built it, so the check gives such a directory a
//! placeholder for the length of the run, as CI does by hand.

use std::collections::{BTreeMap, BTreeSet};

use crate::envs::{join_path, safe_dir, Part};

/// The files that make a Go module. They are looked for in the root and up to two directories below it.
pub const MANIFESTS: &[&str] = &["go.mod", "go.sum"];

/// The command a repository gets when Go is all it has.
pub const GO_CHECK: &str = "/opt/env/bin/go-check";

/// At most this many modules go into one environment; a repository with more is said to have too many.
const MAX_MODULES: usize = 6;

/// At most this many repositories of the owner may be fetched with a token of their own for one environment.
const MAX_PRIVATE: usize = 8;

/// Where the git configuration that holds the tokens is, relative to the folder the builder is given (`/deps`). It starts
/// with a dot, which `safe_dir` never lets a repository's own directory do, so no file of a repository can be this one.
pub const GIT_AUTH_FILE: &str = ".tl/gitconfig";

const MAX_MOD: usize = 200_000;
const MAX_SUM: usize = 4_000_000;

/// An official Go release, the way go.dev publishes it: the checksums are those of `linux-amd64` and `linux-arm64`
/// archives (https://go.dev/dl/?mode=json). The newest patch release of each minor version this build keeps up with.
#[derive(Debug)]
struct Toolchain {
    version: &'static str,
    at: (u32, u32, u32),
    amd64: &'static str,
    arm64: &'static str,
}

const TOOLCHAINS: &[Toolchain] = &[
    Toolchain {
        version: "1.26.11",
        at: (1, 26, 11),
        amd64: "9849f4e04ee35303714e34fbc3ac8ab44ea3e448a95aa182f91e3b9b79c710ec",
        arm64: "6c2f29b458b5add0835f18b776f69c8881a6d88428f1484a6da55755e620757e",
    },
    Toolchain {
        version: "1.27.4",
        at: (1, 27, 4),
        amd64: "7226736c2339719cda28fbf3a54d71aa63bcefe376e98cef00034268dab24840",
        arm64: "3392582988a273a87ab5043ee1b2c9c17a2c3c00580bf9326c47a2e0aaaeac92",
    },
];

/// The oldest toolchain this build has that is at least `needs`, so that a module is built with what its CI most
/// likely uses and not with something newer than it asked for. Cost: O(T) for the T toolchains, a handful.
fn pick(needs: (u32, u32, u32)) -> Result<&'static Toolchain, String> {
    TOOLCHAINS.iter().find(|t| t.at >= needs).ok_or_else(|| {
        let have: Vec<&str> = TOOLCHAINS.iter().map(|t| t.version).collect();
        format!(
            "go.mod needs Go {}.{}.{}; this build has Go {}",
            needs.0,
            needs.1,
            needs.2,
            have.join(" and ")
        )
    })
}

/// `1.22`, `1.26.1`, `go1.26.3` or `1.21rc1` as (major, minor, patch); what is missing is 0. Cost: O(|text|).
fn version(text: &str) -> Option<(u32, u32, u32)> {
    let mut parts = text.trim().trim_start_matches("go").split('.');
    let number = |p: Option<&str>| -> Option<u32> {
        let digits: String = p?.chars().take_while(char::is_ascii_digit).collect();
        digits.parse().ok()
    };
    let major = number(parts.next())?;
    let minor = number(parts.next()).unwrap_or(0);
    let patch = number(parts.next()).unwrap_or(0);
    Some((major, minor, patch))
}

/// What a `go.mod` says that matters here: the newest Go it asks for (the `go` and the `toolchain` lines), how many
/// modules it requires and which (the modules it requires and the ones it is replaced by: what a download fetches).
/// Refuses a module that is replaced by a directory, which the build cannot have.
#[derive(Debug, PartialEq, Eq)]
struct GoMod {
    needs: (u32, u32, u32),
    requires: usize,
    modules: Vec<String>,
}

/// Cost: O(|text|), one pass over the lines, bounded at 200 KB.
fn parse_go_mod(path: &str, text: &str) -> Result<GoMod, String> {
    if text.len() > MAX_MOD {
        return Err(format!("{path} is too large"));
    }
    // a go.mod without a go line is read as the oldest language Go still builds
    let mut go = (1, 16, 0);
    let mut toolchain: Option<(u32, u32, u32)> = None;
    let mut requires = 0usize;
    let mut modules: Vec<String> = Vec::new();
    let mut block: Option<&'static str> = None;
    for raw in text.lines() {
        let line = raw.split("//").next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let (kind, rest): (&str, &str) = match block {
            Some(_) if line == ")" => {
                block = None;
                continue;
            }
            Some(b) => (b, line),
            None => {
                let (word, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
                let rest = rest.trim();
                if rest == "(" {
                    block = Some(match word {
                        "require" => "require",
                        "replace" => "replace",
                        _ => "other",
                    });
                    continue;
                }
                (word, rest)
            }
        };
        match kind {
            "go" => {
                go = version(rest)
                    .ok_or_else(|| format!("{path} has a go line this build cannot read"))?;
            }
            "toolchain" => toolchain = version(rest).or(toolchain),
            "require" => {
                requires += 1;
                if let Some(m) = rest.split_whitespace().next() {
                    modules.push(m.trim_matches('"').to_string());
                }
            }
            "replace" => {
                let target = rest
                    .split_once("=>")
                    .map(|(_, t)| t.trim().trim_matches('"'))
                    .and_then(|t| t.split_whitespace().next())
                    .unwrap_or("");
                if target.starts_with("./")
                    || target.starts_with("../")
                    || target.starts_with('/')
                    || target == "."
                    || target == ".."
                {
                    return Err(format!(
                        "{path} replaces a module with a directory of the checkout; that is not supported yet"
                    ));
                }
                if !target.is_empty() {
                    modules.push(target.to_string());
                }
            }
            _ => {}
        }
    }
    Ok(GoMod {
        needs: go.max(toolchain.unwrap_or(go)),
        requires,
        modules,
    })
}

/// A repository name GitHub allows, and one that is safe to write into a script, a path and a configuration file: letters,
/// digits, dots, underscores and hyphens, not `.` or `..`, and not ending in `.git`. Cost: O(|name|).
fn repo_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 100
        && name != "."
        && name != ".."
        && !name.ends_with(".git")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// An owner GitHub allows: letters, digits and hyphens. Cost: O(|owner|).
fn owner_ok(owner: &str) -> bool {
    !owner.is_empty()
        && owner.len() <= 39
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Whether `repo` is `Owner/name` the way `private_repo` makes it. Cost: O(|repo|).
pub(crate) fn plain_repo(repo: &str) -> bool {
    matches!(repo.split_once('/'), Some((o, n)) if owner_ok(o) && repo_name_ok(n))
}

/// `Owner/name` when `module` lives in a repository of `owner` on GitHub: `github.com/Owner/name`, with or without a major
/// version or a directory after it. The owner is compared without regard to case and kept as the module path spells it
/// (Go matches paths exactly); an owner or a name GitHub would not have is not one. Cost: O(|module|).
fn private_repo(owner: &str, module: &str) -> Option<String> {
    let mut parts = module.split('/');
    let (host, o, name) = (parts.next()?, parts.next()?, parts.next()?);
    if host != "github.com"
        || !owner_ok(owner)
        || !o.eq_ignore_ascii_case(owner)
        || !repo_name_ok(name)
    {
        return None;
    }
    Some(format!("{o}/{name}"))
}

/// Run in the builder, as root, in a shell of its own so that what it exports goes no further. `@SHA_AMD64@`,
/// `@SHA_ARM64@` and `@VERSION@` come from the table above, `@DOWNLOADS@` is one `go mod download` per module that
/// requires anything, and `@MODULES@` the directories the check goes through: names that `safe_dir` accepted, which
/// is what makes them safe to write into a script. `@PRIVATE_ENV@` and `@VCS_CLEAN@` are empty unless a module is
/// fetched from GitHub with a token: then the first names those repositories (`GOPRIVATE`, so Go does not ask the public
/// proxy about them and goes to GitHub) and the file of tokens (`GIT_CONFIG_GLOBAL`, which only the downloads see), and
/// the second removes Go's clones of them, history included, so that only the modules themselves stay in the image.
const INSTALL: &str = r##"# Go: the toolchain of the version and checksum this build pins, then the modules of every go.sum
(
export NODE_USE_ENV_PROXY=1
mkdir -p /opt/env/bin /tmp/gotool
case "$(uname -m)" in
  x86_64) ga=amd64; want=@SHA_AMD64@;;
  aarch64) ga=arm64; want=@SHA_ARM64@;;
  *) echo "no Go toolchain is pinned for $(uname -m)" >&2; exit 1;;
esac
node --no-warnings -e '
const fs = require("fs"), crypto = require("crypto");
const { pipeline } = require("stream/promises");
const { Readable } = require("stream");
const [url, want, dest] = process.argv.slice(1);
(async () => {
  const r = await fetch(url);
  if (!r.ok) throw new Error("GET " + url + " answered " + r.status);
  const h = crypto.createHash("sha256");
  const src = Readable.fromWeb(r.body);
  src.on("data", (c) => h.update(c));
  await pipeline(src, fs.createWriteStream(dest));
  const got = h.digest("hex");
  if (got !== want) throw new Error("the Go toolchain has sha256 " + got + ", expected " + want);
})().catch((e) => { console.error(e.message); process.exit(1); });
' "https://go.dev/dl/go@VERSION@.linux-$ga.tar.gz" "$want" /tmp/gotool/go.tgz
tar -C /opt/env -xzf /tmp/gotool/go.tgz
rm -rf /tmp/gotool
export PATH=/opt/env/go/bin:$PATH GOROOT=/opt/env/go GOMODCACHE=/opt/env/gomod GOPATH=/tmp/gopath GOFLAGS=-mod=readonly GOSUMDB=off GOTOOLCHAIN=local GOWORK=off CGO_ENABLED=0
GOCACHE=/opt/env/gocache GOPROXY=off go build std
export GOCACHE=/tmp/gocache GOPROXY=https://proxy.golang.org
@PRIVATE_ENV@@DOWNLOADS@@VCS_CLEAN@rm -rf /tmp/gopath /tmp/gocache
)
cat > /opt/env/bin/go-check <<'CHECK'
#!/bin/sh
# What a Go module's CI usually runs, offline, in this checkout: build, vet and test, for every module the repository has.
# The sandbox's temporary directories cannot run programs and `go test` runs the test binaries it builds, so Go's
# temporary files and build cache live in /work/.tl-go, which has a .gitignore of its own and never reaches a commit. A
# package that embeds a directory the build makes (go:embed all:dist) does not compile without it: the directory gets a
# placeholder for the length of the run. Cost: one build, one vet and one test run per module, and what they do; the
# standard library is compiled already, in the image, and is copied in once.
state=/work/.tl-go
export PATH=/opt/env/go/bin:$PATH GOROOT=/opt/env/go GOMODCACHE=/opt/env/gomod GOFLAGS="-mod=readonly -buildvcs=false" \
  GOPROXY=off GOSUMDB=off GOTOOLCHAIN=local GOWORK=off CGO_ENABLED=0 \
  GOPATH=$state/path GOCACHE=$state/cache GOTMPDIR=$state/tmp
mkdir -p "$GOTMPDIR" "$GOPATH" || exit 2
printf '*\n' > "$state/.gitignore"
[ -d "$GOCACHE" ] || cp -a /opt/env/gocache "$GOCACHE" 2>/dev/null || mkdir -p "$GOCACHE"
fail=0
tab=$(printf '\t')
for m in @MODULES@; do
  cd "/work/$m" 2>/dev/null || { echo "== $m is not in this checkout"; continue; }
  placeholders="$state/placeholders"
  : > "$placeholders"
  go list -e -f '{{$d := .Dir}}{{range .EmbedPatterns}}{{$d}}{{"\t"}}{{.}}{{"\n"}}{{end}}' ./... 2>/dev/null |
  while IFS="$tab" read -r dir pat; do
    pat=${pat#all:}
    case "$pat" in ''|*[\*\?\[\"]*|/*|*..*) continue;; esac
    case "${pat##*/}" in *.*) continue;; esac
    target="$dir/$pat"
    [ -e "$target" ] && continue
    top="$target"
    while [ ! -e "$(dirname "$top")" ]; do top=$(dirname "$top"); done
    mkdir -p "$target" && : > "$target/placeholder" && echo "$top" >> "$placeholders"
  done
  echo "== go build ./... ($m)"
  go build -o /dev/null ./... || fail=1
  echo "== go vet ./..."
  go vet ./... || fail=1
  echo "== go test ./..."
  go test ./... || fail=1
  while read -r p; do rm -rf "$p"; done < "$placeholders"
done
exit $fail
CHECK
chmod a+rx /opt/env/bin/go-check
"##;

/// The Go part of a repository, if it has a `go.mod`: None when it has none, else the part to build or the plain reason
/// it cannot be. All the repository's modules (the root, `api/`, `tools/extract/`) are one part: one toolchain, one
/// module cache, one check. A module that lives in another repository of `owner` on GitHub is fetched from GitHub with a
/// read-only token of its own, which the part records in `private` (an empty `owner` means there are none).
/// Cost: O(M log M + n + P log P) for M modules, n bytes of `go.mod` and `go.sum` files (one pass each, bounded at 200 KB
/// and 4 MB) and P private repositories, for at most `MAX_MODULES` modules and `MAX_PRIVATE` repositories.
pub fn detect_for(
    owner: &str,
    _names: &[String],
    files: &BTreeMap<String, String>,
) -> Option<Result<Part, String>> {
    let depth = |d: &str| {
        if d.is_empty() {
            0
        } else {
            d.matches('/').count() + 1
        }
    };
    let mut dirs: Vec<&str> = files
        .keys()
        .filter_map(|k| match k.strip_suffix("go.mod") {
            Some("") => Some(""),
            Some(d) if d.ends_with('/') => Some(d.trim_end_matches('/')),
            _ => None,
        })
        .collect();
    if dirs.is_empty() {
        return None;
    }
    dirs.sort_by(|a, b| depth(a).cmp(&depth(b)).then(a.cmp(b)));
    Some(plan(owner, &dirs, files))
}

fn plan(owner: &str, dirs: &[&str], files: &BTreeMap<String, String>) -> Result<Part, String> {
    if dirs.len() > MAX_MODULES {
        return Err(format!(
            "the repository has {} Go modules; at most {MAX_MODULES} are prepared",
            dirs.len()
        ));
    }
    let mut needs = (1, 0, 0);
    let mut kept: Vec<(String, String)> = Vec::new();
    let mut downloads = String::new();
    let mut modules: Vec<&str> = Vec::new();
    let mut private: BTreeSet<String> = BTreeSet::new();
    for dir in dirs {
        if !safe_dir(dir) {
            let shown: String = dir.chars().take(40).collect();
            return Err(format!(
                "a Go module is in {shown}, a directory this build cannot use"
            ));
        }
        let mod_path = join_path(dir, "go.mod");
        let Some(text) = files.get(&mod_path) else {
            continue;
        };
        let m = parse_go_mod(&mod_path, text)?;
        needs = needs.max(m.needs);
        private.extend(m.modules.iter().filter_map(|x| private_repo(owner, x)));
        kept.push((mod_path, text.clone()));
        if m.requires > 0 {
            let sum_path = join_path(dir, "go.sum");
            let Some(sum) = files.get(&sum_path) else {
                return Err(format!(
                    "there is no {sum_path}: commit it, so that the build can be repeated and checks the modules against it"
                ));
            };
            if sum.len() > MAX_SUM {
                return Err(format!("{sum_path} is too large"));
            }
            kept.push((sum_path, sum.clone()));
            let from = if dir.is_empty() {
                "/deps".to_string()
            } else {
                format!("/deps/{dir}")
            };
            downloads.push_str(&format!("(cd \"{from}\" && go mod download)\n"));
        }
        modules.push(if dir.is_empty() { "." } else { dir });
    }
    if private.len() > MAX_PRIVATE {
        return Err(format!(
            "the go.mod files require modules of {} repositories of {owner}; at most {MAX_PRIVATE} are prepared",
            private.len()
        ));
    }
    let tc = pick(needs)?;
    let (private_env, vcs_clean) = if private.is_empty() {
        (String::new(), String::new())
    } else {
        let patterns: Vec<String> = private.iter().map(|r| format!("github.com/{r}")).collect();
        (
            format!(
                "export GOPRIVATE={} GIT_CONFIG_GLOBAL=/deps/{GIT_AUTH_FILE} GIT_TERMINAL_PROMPT=0\n",
                patterns.join(",")
            ),
            "rm -rf /opt/env/gomod/cache/vcs\n".to_string(),
        )
    };
    let script = INSTALL
        .replace("@VERSION@", tc.version)
        .replace("@SHA_AMD64@", tc.amd64)
        .replace("@SHA_ARM64@", tc.arm64)
        .replace("@PRIVATE_ENV@", &private_env)
        .replace("@DOWNLOADS@", &downloads)
        .replace("@VCS_CLEAN@", &vcs_clean)
        .replace("@MODULES@", &modules.join(" "));
    Ok(Part {
        kind: "go",
        dir: String::new(),
        files: kept,
        links: vec![],
        script,
        check: GO_CHECK.into(),
        private: private.into_iter().collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// No module is fetched with a token.
    fn detect(names: &[String], files: &BTreeMap<String, String>) -> Option<Result<Part, String>> {
        detect_for("", names, files)
    }

    const API_MOD: &str = "module example/api\n\ngo 1.22\n\nrequire (\n\tgithub.com/golang-jwt/jwt/v5 v5.2.2\n\tgithub.com/lib/pq v1.10.9\n\tgolang.org/x/crypto v0.24.0\n)\n";
    const EXTRACT_MOD: &str = "module example/tools/extract\n\ngo 1.26\n\nrequire github.com/go-sql-driver/mysql v1.9.2\n\nrequire filippo.io/edwards25519 v1.1.0 // indirect\n";
    const FETCH_MOD: &str = "module example/tools/fetchmedia\n\ngo 1.22\n";
    const SUM: &str = "github.com/x/y v1.0.0 h1:abc=\ngithub.com/x/y v1.0.0/go.mod h1:def=\n";

    fn files(list: &[(&str, &str)]) -> BTreeMap<String, String> {
        list.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// The three modules of a monorepo, as the repository has them.
    fn monorepo() -> BTreeMap<String, String> {
        files(&[
            ("api/go.mod", API_MOD),
            ("api/go.sum", SUM),
            ("tools/extract/go.mod", EXTRACT_MOD),
            ("tools/extract/go.sum", SUM),
            ("tools/fetchmedia/go.mod", FETCH_MOD),
        ])
    }

    #[test]
    fn versions_are_read_the_way_go_writes_them() {
        assert_eq!(version("1.22"), Some((1, 22, 0)));
        assert_eq!(version("1.26.1"), Some((1, 26, 1)));
        assert_eq!(version("go1.26.3"), Some((1, 26, 3)));
        assert_eq!(version(" 1.21rc1 "), Some((1, 21, 0)));
        assert_eq!(version("default"), None);
        assert_eq!(version(""), None);
    }

    #[test]
    fn a_go_mod_says_which_go_it_needs_and_whether_it_requires_anything() {
        let m = parse_go_mod("go.mod", API_MOD).unwrap();
        assert_eq!(
            m,
            GoMod {
                needs: (1, 22, 0),
                requires: 3,
                modules: vec![
                    "github.com/golang-jwt/jwt/v5".into(),
                    "github.com/lib/pq".into(),
                    "golang.org/x/crypto".into()
                ]
            }
        );
        // the toolchain line can ask for more than the go line, a require on one line counts, comments are ignored
        let m = parse_go_mod(
            "go.mod",
            "module x // the module\ngo 1.22\ntoolchain go1.24.2\nrequire a/b v1.0.0 // indirect\nrequire (\n\t// c/d v1.0.0\n)\n",
        )
        .unwrap();
        assert_eq!(
            m,
            GoMod {
                needs: (1, 24, 2),
                requires: 1,
                modules: vec!["a/b".into()]
            }
        );
        // a module with no go line, and one with nothing to download
        assert_eq!(parse_go_mod("go.mod", "module x\n").unwrap().requires, 0);
        assert_eq!(parse_go_mod("go.mod", FETCH_MOD).unwrap().requires, 0);
        assert!(parse_go_mod("go.mod", "module x\ngo banana\n")
            .unwrap_err()
            .contains("go line"));
        assert!(parse_go_mod("go.mod", &"x".repeat(MAX_MOD + 1))
            .unwrap_err()
            .contains("too large"));
    }

    #[test]
    fn a_module_replaced_by_a_directory_is_refused_and_one_replaced_by_another_module_is_not() {
        for local in ["../shared", "./vendor/x", "/abs/x", "..", "."] {
            let one = format!("module x\ngo 1.22\nrequire a/b v1.0.0\nreplace a/b => {local}\n");
            let block = format!("module x\ngo 1.22\nreplace (\n\ta/b v1.0.0 => {local}\n)\n");
            for text in [one, block] {
                let e = parse_go_mod("api/go.mod", &text).unwrap_err();
                assert!(
                    e.contains("api/go.mod") && e.contains("directory"),
                    "{text}: {e}"
                );
            }
        }
        let ok = "module x\ngo 1.22\nrequire a/b v1.0.0\nreplace a/b => github.com/fork/b v1.0.1\n";
        assert!(parse_go_mod("go.mod", ok).is_ok());
    }

    #[test]
    fn the_oldest_toolchain_that_is_new_enough_is_chosen_and_a_newer_ask_is_said() {
        assert_eq!(pick((1, 22, 0)).unwrap().version, "1.26.11");
        assert_eq!(pick((1, 26, 0)).unwrap().version, "1.26.11");
        assert_eq!(pick((1, 26, 11)).unwrap().version, "1.26.11");
        assert_eq!(pick((1, 26, 12)).unwrap().version, "1.27.4");
        assert_eq!(pick((1, 27, 4)).unwrap().version, "1.27.4");
        let e = pick((1, 28, 0)).unwrap_err();
        assert!(
            e.contains("needs Go 1.28.0") && e.contains("1.26.11 and 1.27.4"),
            "{e}"
        );
        // every pinned checksum is a SHA-256 in hex, and the version and the tuple say the same
        for t in TOOLCHAINS {
            for sum in [t.amd64, t.arm64] {
                assert!(sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_hexdigit()));
            }
            assert_eq!(version(t.version), Some(t.at));
        }
    }

    #[test]
    fn a_repository_without_go_has_no_go_part() {
        assert!(detect(&names(&["README.md"]), &BTreeMap::new()).is_none());
        assert!(detect(&names(&[]), &files(&[("package.json", "{}")])).is_none());
    }

    #[test]
    fn every_module_of_the_repository_is_one_part_with_one_toolchain() {
        let p = detect(&names(&["api", "tools"]), &monorepo())
            .unwrap()
            .unwrap();
        assert_eq!((p.kind, p.check.as_str()), ("go", GO_CHECK));
        assert!(p.links.is_empty());
        assert_eq!(
            p.files.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
            vec![
                "api/go.mod",
                "api/go.sum",
                "tools/extract/go.mod",
                "tools/extract/go.sum",
                "tools/fetchmedia/go.mod"
            ],
            "by depth, then by name; a module with nothing to download has no go.sum to keep"
        );
        // go 1.26 in one of them: the 1.26 toolchain, not the newest
        assert!(p.script.contains("go1.26.11.linux-"), "{}", p.script);
        assert!(p.script.contains(TOOLCHAINS[0].amd64) && p.script.contains(TOOLCHAINS[0].arm64));
        // one download for each module that requires something, none for the one that requires nothing
        assert!(p.script.contains("(cd \"/deps/api\" && go mod download)"));
        assert!(p
            .script
            .contains("(cd \"/deps/tools/extract\" && go mod download)"));
        assert!(!p.script.contains("fetchmedia\" && go mod download"));
        // the check goes through every module
        assert!(
            p.script
                .contains("for m in api tools/extract tools/fetchmedia; do"),
            "{}",
            p.script
        );
        for token in [
            "@VERSION@",
            "@SHA_AMD64@",
            "@SHA_ARM64@",
            "@DOWNLOADS@",
            "@MODULES@",
        ] {
            assert!(!p.script.contains(token), "{token} was not filled");
        }
    }

    #[test]
    fn a_module_at_the_root_is_checked_from_the_root() {
        let f = files(&[("go.mod", API_MOD), ("go.sum", SUM)]);
        let p = detect(&names(&["go.mod"]), &f).unwrap().unwrap();
        assert!(p.script.contains("(cd \"/deps\" && go mod download)"));
        assert!(p.script.contains("for m in .; do"));
        assert!(
            p.script.contains("go1.26.11.linux-"),
            "go 1.22 gets the oldest toolchain there is"
        );
    }

    #[test]
    fn what_the_build_cannot_have_is_said_in_words_before_a_build_starts() {
        let one = |list: &[(&str, &str)]| detect(&names(&[]), &files(list)).unwrap().unwrap_err();
        let e = one(&[("api/go.mod", API_MOD)]);
        assert!(e.contains("there is no api/go.sum"), "{e}");
        let e = one(&[("go.mod", "module x\ngo 1.31\n")]);
        assert!(e.contains("needs Go 1.31.0"), "{e}");
        let e = one(&[
            (
                "go.mod",
                "module x\ngo 1.22\nrequire a/b v1.0.0\nreplace a/b => ../b\n",
            ),
            ("go.sum", SUM),
        ]);
        assert!(e.contains("directory of the checkout"), "{e}");
        let e = one(&[("a b/go.mod", FETCH_MOD)]);
        assert!(e.contains("cannot use"), "{e}");
        let e = one(&[("x/.hidden/go.mod", FETCH_MOD)]);
        assert!(e.contains("cannot use"), "{e}");
        let mut many = BTreeMap::new();
        for i in 0..=MAX_MODULES {
            many.insert(format!("m{i}/go.mod"), FETCH_MOD.to_string());
        }
        let e = detect(&names(&[]), &many).unwrap().unwrap_err();
        assert!(e.contains(&format!("at most {MAX_MODULES}")), "{e}");
        let big = "x".repeat(MAX_SUM + 1);
        let e = one(&[("api/go.mod", API_MOD), ("api/go.sum", &big)]);
        assert!(e.contains("too large"), "{e}");
    }

    #[test]
    fn the_build_runs_no_module_code_and_reaches_only_the_toolchain_and_the_proxy() {
        let p = detect(&names(&[]), &monorepo()).unwrap().unwrap();
        // the toolchain is checked against the pinned hash before it is unpacked, and Go never fetches another one
        let sum = p.script.find("sha256 \" + got").unwrap();
        let unpack = p.script.find("tar -C /opt/env -xzf").unwrap();
        assert!(sum < unpack);
        for setting in [
            "GOTOOLCHAIN=local",
            "GOSUMDB=off",
            "GOFLAGS=-mod=readonly",
            "CGO_ENABLED=0",
        ] {
            assert!(p.script.contains(setting), "{setting}");
        }
        // nothing in the build runs what a module carries: no generate, no install, no get, no run, no cgo
        for word in [
            "go generate",
            "go install",
            "go get",
            "go run",
            "go work",
            "go env -w",
        ] {
            assert!(!p.script.contains(word), "{word}");
        }
        // the hosts the script names are the three the proxy has to allow, and the proxy for modules
        let mut hosts: Vec<&str> = p
            .script
            .match_indices("https://")
            .map(|(i, _)| {
                p.script[i + 8..]
                    .split(['/', '"', ' ', '\n'])
                    .next()
                    .unwrap_or("")
            })
            .collect();
        hosts.sort();
        hosts.dedup();
        assert_eq!(hosts, vec!["go.dev", "proxy.golang.org"]);
        // the standard library is compiled once in the image, and the check copies it in rather than compiling it
        assert!(p
            .script
            .contains("GOCACHE=/opt/env/gocache GOPROXY=off go build std"));
        assert!(p.script.contains("cp -a /opt/env/gocache \"$GOCACHE\""));
    }

    #[test]
    fn the_check_keeps_go_s_files_where_the_sandbox_lets_it_run_programs_and_out_of_every_commit() {
        let p = detect(&names(&[]), &monorepo()).unwrap().unwrap();
        assert!(p.script.contains("GOTMPDIR=$state/tmp"));
        assert!(p.script.contains("state=/work/.tl-go"));
        assert!(p.script.contains("printf '*\\n' > \"$state/.gitignore\""));
        // a program the build leaves behind is not part of the change
        assert!(p.script.contains("go build -o /dev/null ./..."));
        assert!(p.script.contains("go vet ./..."));
        assert!(p.script.contains("go test ./..."));
        // the placeholders of a directory that is embedded and not in the checkout are removed again
        assert!(p.script.contains("rm -rf \"$p\""));
    }

    const SHARED_MOD: &str = "module example/api\n\ngo 1.22\n\nrequire (\n\tgithub.com/lib/pq v1.10.9\n\tgithub.com/org/shared v1.2.3\n\tgithub.com/org/other/v2 v2.0.1 // indirect\n\tgithub.com/stranger/lib v1.0.0\n)\n\nreplace github.com/x/y => github.com/org/fork v1.0.0\n";

    #[test]
    fn a_module_of_another_repository_of_the_owner_is_the_only_kind_that_gets_a_token() {
        let some = |m: &str| private_repo("org", m);
        assert_eq!(some("github.com/org/shared").as_deref(), Some("org/shared"));
        // a major version, a directory, a package: the repository is the same
        assert_eq!(
            some("github.com/org/shared/v2").as_deref(),
            Some("org/shared")
        );
        assert_eq!(
            some("github.com/org/shared/sub/pkg").as_deref(),
            Some("org/shared")
        );
        // the owner is compared without regard to case and kept the way the module path spells it, because Go matches exactly
        assert_eq!(
            private_repo("Org", "github.com/org/shared").as_deref(),
            Some("org/shared")
        );
        assert_eq!(
            private_repo("org", "github.com/ORG/Shared").as_deref(),
            Some("ORG/Shared")
        );
        for not in [
            "github.com/stranger/shared", // somebody else's
            "github.com/orgs/shared",
            "gitlab.com/org/shared", // another host
            "github.com.evil.example/org/shared",
            "GitHub.com/org/shared",
            "github.com/org",
            "github.com",
            "golang.org/x/crypto",
            "github.com/org/..",
            "github.com/org/.",
            "github.com/org/x.git",
            "github.com/org/a;b",
            "github.com/org/a b",
            "github.com/org/$(id)",
            "github.com/org/a,b",
            "github.com/org/*",
        ] {
            assert_eq!(some(not), None, "{not}");
        }
        // nobody's repositories when there is no owner, or an owner GitHub would not have
        for owner in ["", "o rg", "org/x", "o*", "-x\n"] {
            assert_eq!(
                private_repo(owner, "github.com/org/shared"),
                None,
                "{owner}"
            );
        }
        assert_eq!(
            private_repo("org", &format!("github.com/org/{}", "a".repeat(101))),
            None
        );
        assert!(plain_repo("org/shared") && plain_repo("Org-1/a.b_c"));
        for bad in [
            "",
            "org",
            "org/",
            "/shared",
            "org/shared/x",
            "org/..",
            "o rg/x",
            "org/a;b",
            "org/x\n",
        ] {
            assert!(!plain_repo(bad), "{bad}");
        }
    }

    #[test]
    fn a_go_mod_lists_the_modules_it_requires_and_the_ones_it_is_replaced_by() {
        let m = parse_go_mod("go.mod", SHARED_MOD).unwrap();
        assert_eq!(
            m.modules,
            vec![
                "github.com/lib/pq",
                "github.com/org/shared",
                "github.com/org/other/v2",
                "github.com/stranger/lib",
                "github.com/org/fork"
            ]
        );
        // a require on one line, a quoted path, a replace in a block with versions on both sides
        let m = parse_go_mod(
            "go.mod",
            "module x\ngo 1.22\nrequire \"a.example/b\" v1.0.0\nreplace (\n\ta.example/c v1.0.0 => b.example/d v1.1.0\n)\n",
        )
        .unwrap();
        assert_eq!(m.modules, vec!["a.example/b", "b.example/d"]);
    }

    #[test]
    fn the_repositories_that_need_a_token_are_named_to_the_build_and_to_nothing_else() {
        let f = files(&[("go.mod", SHARED_MOD), ("go.sum", SUM)]);
        let p = detect_for("org", &names(&[]), &f).unwrap().unwrap();
        assert_eq!(
            p.private,
            vec!["org/fork", "org/other", "org/shared"],
            "sorted, once each"
        );
        let s = &p.script;
        assert!(
            s.contains("export GOPRIVATE=github.com/org/fork,github.com/org/other,github.com/org/shared GIT_CONFIG_GLOBAL=/deps/.tl/gitconfig GIT_TERMINAL_PROMPT=0\n"),
            "{s}"
        );
        // after the toolchain is in, before the downloads that need it, and gone with the shell that ran them
        let export = s.find("export GOPRIVATE").unwrap();
        assert!(s.find("tar -C /opt/env -xzf").unwrap() < export);
        assert!(export < s.find("go mod download").unwrap());
        assert!(
            s.find("go mod download").unwrap() < s.find("rm -rf /opt/env/gomod/cache/vcs").unwrap()
        );
        assert!(s.contains("rm -rf /opt/env/gomod/cache/vcs\nrm -rf /tmp/gopath /tmp/gocache\n)"));
        // no placeholder is left, and the script names no token and no host but the two it always named
        for token in ["@PRIVATE_ENV@", "@VCS_CLEAN@", "@DOWNLOADS@", "@MODULES@"] {
            assert!(!s.contains(token), "{token}");
        }
        assert!(!s.contains("https://github.com"), "{s}");
        // nobody's repositories when there is no owner, or an owner this go.mod has no module of, get none; another owner's
        // are those of that owner and nobody else's
        for owner in ["", "nobody"] {
            let q = detect_for(owner, &names(&[]), &f).unwrap().unwrap();
            assert!(
                !q.script.contains("GOPRIVATE") && !q.script.contains("GIT_CONFIG"),
                "{owner}"
            );
            assert!(!q.script.contains("cache/vcs"));
        }
        assert_eq!(
            detect_for("stranger", &names(&[]), &f)
                .unwrap()
                .unwrap()
                .private,
            vec!["stranger/lib"]
        );
    }

    #[test]
    fn a_build_without_private_modules_is_the_script_it_always_was() {
        let p = detect(&names(&["api", "tools"]), &monorepo())
            .unwrap()
            .unwrap();
        assert!(p.private.is_empty());
        assert!(
            p.script.contains("GOPROXY=https://proxy.golang.org\n(cd \"/deps/api\" && go mod download)\n(cd \"/deps/tools/extract\" && go mod download)\nrm -rf /tmp/gopath /tmp/gocache\n)\n"),
            "{}",
            p.script
        );
        assert!(!p.script.contains("GOPRIVATE") && !p.script.contains("GIT_"));
    }

    #[test]
    fn more_repositories_than_the_build_prepares_are_said() {
        let mut m = String::from("module x\ngo 1.22\n");
        for i in 0..=MAX_PRIVATE {
            m.push_str(&format!("require github.com/org/lib{i} v1.0.0\n"));
        }
        let f = files(&[("go.mod", &m), ("go.sum", SUM)]);
        let e = detect_for("org", &names(&[]), &f).unwrap().unwrap_err();
        assert!(
            e.contains("9 repositories of org") && e.contains("at most 8"),
            "{e}"
        );
        // the same file for nobody's repositories is an ordinary module
        assert!(detect_for("", &names(&[]), &f).unwrap().is_ok());
        // the limit counts repositories, not modules: many modules of one repository are one
        let mut one = String::from("module x\ngo 1.22\n");
        for i in 0..20 {
            one.push_str(&format!("require github.com/org/lib/m{i} v1.0.0\n"));
        }
        let f = files(&[("go.mod", &one), ("go.sum", SUM)]);
        assert_eq!(
            detect_for("org", &names(&[]), &f).unwrap().unwrap().private,
            vec!["org/lib"]
        );
    }
}
