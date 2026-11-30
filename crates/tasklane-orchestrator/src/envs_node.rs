//! The Node part of a prepared environment (docs/design/09-repository-environments.md): the dependencies of
//! `package-lock.json` installed without running any of their code, and one command that runs the checks the
//! repository defines for them (lint, type check, tests, build), offline.
//!
//! A repository may have this on its own, or next to Python, PHP or Go: a Python API with a React front end in
//! `frontend/` is one environment holding both, and one test command that runs both checks. A repository may have
//! several Node projects (a site in `web/` and an admin panel in `admin/`): each is installed on its own and has its
//! own check, and `env-check` runs them all. A project's `node_modules` is copied into the checkout when a developer
//! run starts (the same `links` as a PHP `vendor`), which is also what lets a preview server such as Vite start inside
//! the sandbox.
//!
//! Nothing a package carries runs during the build: `npm ci --ignore-scripts` only downloads and unpacks what the
//! lock file names. The build can reach the npm registry only through the allowlist proxy, so a lock file that
//! takes a package from anywhere else is refused now, with the package's name, instead of failing halfway.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::envs::{join_path, safe_dir, EnvLink, Part};

/// The files that make a Node project. They are looked for in the root and up to two directories below it.
pub const MANIFESTS: &[&str] = &["package.json", "package-lock.json"];

/// At most this many Node projects go into one environment; a repository with more gets the first ones, in path order.
const MAX_PROJECTS: usize = 4;

/// What a project's dependencies are installed under in the image (`/opt/env/<dir>`) must not be what something else
/// of the image is: the check commands, the Go toolchain and its module cache, the root project's home, and PHP's tools.
const RESERVED_FIRST: &[&str] = &["bin", "go", "gomod", "node"];
const RESERVED_WHOLE: &[&str] = &["tools"];

const MAX_MANIFEST: usize = 200_000;
const MAX_LOCK: usize = 8_000_000;
const REGISTRY: &str = "https://registry.npmjs.org/";

/// The command a repository gets when Node is all it has.
pub const NODE_CHECK: &str = "/opt/env/bin/node-check";
/// Run as root in the builder, in this order. `@FROM@` is where the project's files are, `@HOME@` where its
/// dependencies go, `@AT@` where its checks run in the checkout.
const INSTALL: &str = r#"
mkdir -p /opt/env/bin @HOME@
cp @FROM@/package.json @FROM@/package-lock.json @HOME@/
cd @HOME@
npm_config_cache=/tmp/npm-cache npm ci --ignore-scripts --no-audit --no-fund --no-progress --loglevel=error
cd /
cat > /opt/env/bin/node-check <<'CHECK'
#!/bin/sh
# The checks this repository defines for its Node code, offline, in this checkout: lint, type check, tests and build,
# each only if its package.json has that script. Cost: one npm run per script (at most four) and what they do, then one
# listing of the directory.
cd "@AT@" || exit 2
fail=0
before=$(ls -A)
for s in lint typecheck test build; do
  has=$(S="$s" node -e 'const x = (require("./package.json").scripts || {})[process.env.S]; process.stdout.write(x && !/no test specified/.test(x) ? "1" : "")' 2>/dev/null)
  [ -n "$has" ] || continue
  echo "== npm run $s"
  npm run --silent "$s" || fail=1
done
# what a build leaves behind is not part of the change: take away what was not there before the checks began
for d in dist build out coverage storybook-static; do
  echo "$before" | grep -qx "$d" || rm -rf "./$d"
done
for f in ./*.tsbuildinfo; do
  [ -e "$f" ] && ! echo "$before" | grep -qx "${f#./}" && rm -f "$f"
done
exit $fail
CHECK
chmod a+rx /opt/env/bin/node-check
"#;

/// The first thing in the lock file that the build cannot fetch, said in words: a package taken from somewhere other
/// than the npm registry, or a link to a directory of the checkout. Cost: O(P) in the packages of the lock file, one
/// pass, no recursion (a lock file of the old format is walked with a stack).
fn unreachable_package(lock: &Value) -> Option<String> {
    let check = |name: &str, entry: &Value| -> Option<String> {
        if entry.get("link").and_then(Value::as_bool) == Some(true) {
            let shown: String = name.chars().take(60).collect();
            return Some(format!("package-lock.json links {shown} to a local directory (a workspace or a file: dependency); that is not supported yet"));
        }
        let resolved = entry.get("resolved").and_then(Value::as_str)?;
        if resolved.starts_with(REGISTRY) {
            return None;
        }
        let shown: String = name.chars().take(60).collect();
        let host: String = resolved
            .split("//")
            .nth(1)
            .unwrap_or(resolved)
            .split('/')
            .next()
            .unwrap_or("")
            .chars()
            .take(60)
            .collect();
        Some(format!("package-lock.json takes {shown} from {host}; the build can reach only registry.npmjs.org"))
    };
    if let Some(packages) = lock.get("packages").and_then(Value::as_object) {
        for (path, entry) in packages {
            if path.is_empty() {
                continue; // the project itself
            }
            let name = path.rsplit("node_modules/").next().unwrap_or(path);
            if let Some(why) = check(name, entry) {
                return Some(why);
            }
        }
        return None;
    }
    let mut stack: Vec<&serde_json::Map<String, Value>> = lock
        .get("dependencies")
        .and_then(Value::as_object)
        .into_iter()
        .collect();
    while let Some(deps) = stack.pop() {
        for (name, entry) in deps {
            if let Some(why) = check(name, entry) {
                return Some(why);
            }
            if let Some(inner) = entry.get("dependencies").and_then(Value::as_object) {
                stack.push(inner);
            }
        }
    }
    None
}

/// Where each Node project is: the directory of every `package.json` that was read, the root first and then by depth
/// and name. Cost: O(F log F) for F files read.
fn project_dirs(files: &BTreeMap<String, String>) -> Vec<String> {
    let depth = |d: &str| {
        if d.is_empty() {
            0
        } else {
            d.matches('/').count() + 1
        }
    };
    let mut dirs: Vec<String> = files
        .keys()
        .filter_map(|k| match k.strip_suffix("package.json") {
            Some("") => Some(String::new()),
            Some(d) if d.ends_with('/') => Some(d.trim_end_matches('/').to_string()),
            _ => None,
        })
        .collect();
    dirs.sort_by(|a, b| depth(a).cmp(&depth(b)).then(a.cmp(b)));
    dirs
}

/// The directory name as a word of the check scripts: `web`, `tools-ui`, and `root` for the root project.
fn slug(dir: &str) -> String {
    if dir.is_empty() {
        "root".into()
    } else {
        dir.replace('/', "-")
    }
}

/// The Node projects of a repository: one entry per `package.json` that was read, each the part to build or the plain
/// reason it cannot be; empty when the repository has none. With more than one, each part's check command gets its
/// directory in its name, so that they do not write over each other. Cost: O(n) in the manifests and the lock files
/// (one parse each, bounded at 200 KB and 8 MB) and O(P) in the packages (`unreachable_package`), for at most
/// `MAX_PROJECTS` projects.
pub fn detect(names: &[String], files: &BTreeMap<String, String>) -> Vec<Result<Part, String>> {
    let dirs = project_dirs(files);
    let mut out: Vec<Result<Part, String>> = Vec::new();
    for (i, dir) in dirs.iter().enumerate() {
        if i == MAX_PROJECTS {
            out.push(Err(format!(
                "more than {MAX_PROJECTS} Node projects; only the first {MAX_PROJECTS} are prepared"
            )));
            break;
        }
        let first = dir.split('/').next().unwrap_or("");
        if !safe_dir(dir)
            || RESERVED_FIRST.contains(&first)
            || RESERVED_WHOLE.contains(&dir.as_str())
        {
            let shown: String = dir.chars().take(40).collect();
            out.push(Err(format!(
                "the Node project in {shown} is in a directory this build cannot use"
            )));
            continue;
        }
        let manifest_path = join_path(dir, "package.json");
        let Some(manifest_text) = files.get(&manifest_path) else {
            continue;
        };
        out.push(part(dir, names, manifest_text, files));
    }
    let built = out.iter().filter(|p| p.is_ok()).count();
    if built > 1 {
        for p in out.iter_mut().flatten() {
            let check = format!("{NODE_CHECK}-{}", slug(&p.dir));
            p.script = p.script.replace(NODE_CHECK, &check);
            p.check = check;
        }
    }
    out
}

fn part(
    dir: &str,
    names: &[String],
    manifest_text: &str,
    files: &BTreeMap<String, String>,
) -> Result<Part, String> {
    let lock_path = join_path(dir, "package-lock.json");
    let has = |n: &str| names.iter().any(|x| x == n);
    if dir.is_empty()
        && (has("pnpm-lock.yaml") || has("yarn.lock"))
        && !files.contains_key(&lock_path)
    {
        return Err(
            "this project uses pnpm or yarn; only npm with a package-lock.json is supported so far"
                .into(),
        );
    }
    let Some(lock_text) = files.get(&lock_path) else {
        return Err(format!(
            "there is no {lock_path}: commit it, so that the build can be repeated and installs the same versions"
        ));
    };
    if manifest_text.len() > MAX_MANIFEST || lock_text.len() > MAX_LOCK {
        return Err("package.json or package-lock.json is too large".into());
    }
    let manifest: Value = serde_json::from_str(manifest_text)
        .map_err(|_| format!("{} is not valid JSON", join_path(dir, "package.json")))?;
    let lock: Value =
        serde_json::from_str(lock_text).map_err(|_| format!("{lock_path} is not valid JSON"))?;
    if manifest.get("workspaces").is_some() {
        return Err("npm workspaces are not supported yet".into());
    }
    match lock.get("lockfileVersion").and_then(Value::as_u64) {
        Some(1..=3) => {}
        _ => return Err(format!("{lock_path} has a format this build does not know")),
    }
    if let Some(why) = unreachable_package(&lock) {
        return Err(why);
    }
    let (from, home, at) = if dir.is_empty() {
        (
            "/deps".to_string(),
            "/opt/env/node".to_string(),
            "/work".to_string(),
        )
    } else {
        (
            format!("/deps/{dir}"),
            format!("/opt/env/{dir}"),
            format!("/work/{dir}"),
        )
    };
    let script = INSTALL
        .replace("@FROM@", &from)
        .replace("@HOME@", &home)
        .replace("@AT@", &at);
    Ok(Part {
        kind: "node",
        dir: dir.to_string(),
        files: vec![
            (join_path(dir, "package.json"), manifest_text.to_string()),
            (lock_path, lock_text.clone()),
        ],
        links: vec![EnvLink {
            src: format!("{home}/node_modules"),
            dst: join_path(dir, "node_modules"),
        }],
        script,
        check: NODE_CHECK.into(),
        private: vec![],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    const MANIFEST: &str =
        r#"{"name":"web","scripts":{"build":"tsc && vite build","lint":"oxlint","dev":"vite"}}"#;
    const LOCK: &str = r#"{"lockfileVersion":3,"packages":{"":{"name":"web"},"node_modules/react":{"version":"19.0.0","resolved":"https://registry.npmjs.org/react/-/react-19.0.0.tgz"},"node_modules/@scope/pkg":{"resolved":"https://registry.npmjs.org/@scope/pkg/-/pkg-1.0.0.tgz"}}}"#;

    fn files(dir: &str, manifest: &str, lock: Option<&str>) -> BTreeMap<String, String> {
        let mut m = BTreeMap::from([(join_path(dir, "package.json"), manifest.to_string())]);
        if let Some(l) = lock {
            m.insert(join_path(dir, "package-lock.json"), l.to_string());
        }
        m
    }

    /// The files of several projects at once, each with the same manifest and lock file.
    fn projects(dirs: &[&str]) -> BTreeMap<String, String> {
        let mut m = BTreeMap::new();
        for d in dirs {
            m.extend(files(d, MANIFEST, Some(LOCK)));
        }
        m
    }

    /// The one part a repository with one project has.
    fn one(names: &[String], files: &BTreeMap<String, String>) -> Result<Part, String> {
        let mut all = detect(names, files);
        assert_eq!(all.len(), 1, "{all:?}");
        all.remove(0)
    }

    #[test]
    fn a_project_at_the_root_or_in_a_directory_is_found() {
        let root = one(&names(&["package.json"]), &files("", MANIFEST, Some(LOCK))).unwrap();
        assert_eq!((root.kind, root.dir.as_str()), ("node", ""));
        assert_eq!(root.check, NODE_CHECK);
        assert_eq!(
            root.links,
            vec![EnvLink {
                src: "/opt/env/node/node_modules".into(),
                dst: "node_modules".into()
            }]
        );
        assert!(
            root.script.contains("cd \"/work\" || exit 2"),
            "{}",
            root.script
        );
        let front = one(
            &names(&["frontend"]),
            &files("frontend", MANIFEST, Some(LOCK)),
        )
        .unwrap();
        assert_eq!(front.dir, "frontend");
        assert_eq!(
            front
                .files
                .iter()
                .map(|(n, _)| n.as_str())
                .collect::<Vec<_>>(),
            vec!["frontend/package.json", "frontend/package-lock.json"]
        );
        assert_eq!(
            front.links,
            vec![EnvLink {
                src: "/opt/env/frontend/node_modules".into(),
                dst: "frontend/node_modules".into()
            }]
        );
        assert!(front.script.contains(
            "cp /deps/frontend/package.json /deps/frontend/package-lock.json /opt/env/frontend/"
        ));
        assert!(front.script.contains("cd \"/work/frontend\" || exit 2"));
        assert!(
            !front.script.contains('@'),
            "every placeholder was filled: {}",
            front.script
        );
        // a project two directories down is found as well
        let deep = one(&names(&[]), &files("tools/ui", MANIFEST, Some(LOCK))).unwrap();
        assert_eq!(deep.dir, "tools/ui");
        assert!(deep.script.contains("cd \"/work/tools/ui\" || exit 2"));
        assert!(detect(&names(&["README.md"]), &BTreeMap::new()).is_empty());
    }

    #[test]
    fn several_projects_are_each_installed_and_checked_on_their_own() {
        let all = detect(&names(&[]), &projects(&["web", "admin"]));
        let parts: Vec<Part> = all.into_iter().map(Result::unwrap).collect();
        assert_eq!(
            parts.iter().map(|p| p.dir.as_str()).collect::<Vec<_>>(),
            vec!["admin", "web"],
            "by depth, then by name"
        );
        assert_eq!(
            parts.iter().map(|p| p.check.as_str()).collect::<Vec<_>>(),
            vec![
                "/opt/env/bin/node-check-admin",
                "/opt/env/bin/node-check-web"
            ]
        );
        for p in &parts {
            assert!(
                p.script.contains(&format!("cat > {} <<'CHECK'", p.check)),
                "{}",
                p.script
            );
            assert!(
                !p.script.contains("cat > /opt/env/bin/node-check <<"),
                "no project writes the shared name: {}",
                p.script
            );
            assert!(p.script.contains(&format!("chmod a+rx {}", p.check)));
        }
        assert_eq!(
            parts[1].links,
            vec![EnvLink {
                src: "/opt/env/web/node_modules".into(),
                dst: "web/node_modules".into()
            }]
        );
        // the root project comes first, and a project beside it is not lost
        let both = detect(&names(&[]), &projects(&["", "frontend"]));
        let both: Vec<Part> = both.into_iter().map(Result::unwrap).collect();
        assert_eq!(
            both.iter().map(|p| p.check.as_str()).collect::<Vec<_>>(),
            vec![
                "/opt/env/bin/node-check-root",
                "/opt/env/bin/node-check-frontend"
            ]
        );
    }

    #[test]
    fn a_directory_the_build_cannot_name_or_the_image_already_uses_is_refused_in_words() {
        for bad in [
            "go", "bin/x", "tools", "node", "gomod/a", "a b", "a$b", "x/.y",
        ] {
            let all = detect(&names(&[]), &projects(&[bad, "web"]));
            assert_eq!(all.len(), 2, "{bad}: {all:?}");
            let e = all
                .iter()
                .find_map(|r| r.as_ref().err())
                .unwrap_or_else(|| panic!("{bad} was accepted"));
            assert!(e.contains("cannot use"), "{bad}: {e}");
            assert!(
                all.iter().any(|r| r.as_ref().is_ok_and(|p| p.dir == "web")),
                "{bad}: the good project is still built"
            );
        }
        // an ordinary name that only looks like one of those is fine
        assert!(
            detect(&names(&[]), &projects(&["tools/ui", "golang", "binary"]))
                .iter()
                .all(Result::is_ok)
        );
    }

    #[test]
    fn the_first_four_projects_are_prepared_and_the_rest_is_said() {
        let all = detect(&names(&[]), &projects(&["a", "b", "c", "d", "e", "f"]));
        assert_eq!(all.iter().filter(|r| r.is_ok()).count(), 4);
        let e = all.iter().find_map(|r| r.as_ref().err()).unwrap();
        assert!(e.contains("more than 4 Node projects"), "{e}");
    }

    #[test]
    fn the_install_runs_no_package_code_and_keeps_nothing_it_does_not_need() {
        let p = one(&names(&[]), &files("", MANIFEST, Some(LOCK))).unwrap();
        assert!(
            p.script
                .contains("npm ci --ignore-scripts --no-audit --no-fund"),
            "{}",
            p.script
        );
        assert!(!p.script.contains("npm install"));
        let r = crate::envs::assemble(Err("no dependency file found".into()), vec![Ok(p)]).unwrap();
        assert!(r.script.starts_with("set -eu\nproxy=\"$1\""));
        assert!(r.script.contains("rm -rf /tmp/npm-cache /root/.npm"));
        assert_eq!((r.language, r.test_command.as_str()), ("node", NODE_CHECK));
    }

    #[test]
    fn what_cannot_be_built_is_said_in_words_before_a_build_starts() {
        let one = |manifest: &str, lock: Option<&str>, extra: &[&str]| {
            one(&names(extra), &files("", manifest, lock)).unwrap_err()
        };
        assert!(one(MANIFEST, None, &[]).contains("no package-lock.json"));
        assert!(one(MANIFEST, None, &["yarn.lock"]).contains("pnpm or yarn"));
        assert!(one(MANIFEST, None, &["pnpm-lock.yaml"]).contains("pnpm or yarn"));
        assert!(one("{", Some(LOCK), &[]).contains("package.json is not valid JSON"));
        assert!(one(MANIFEST, Some("{"), &[]).contains("package-lock.json is not valid JSON"));
        assert!(one(r#"{"workspaces":["a"]}"#, Some(LOCK), &[]).contains("workspaces"));
        assert!(one(
            MANIFEST,
            Some(r#"{"lockfileVersion":9,"packages":{}}"#),
            &[]
        )
        .contains("format"));
        let git = r#"{"lockfileVersion":3,"packages":{"":{},"node_modules/evil":{"resolved":"git+ssh://git@github.com/x/evil.git"},"node_modules/a/node_modules/b":{"resolved":"https://codeload.github.com/x/b/tar.gz/abc"}}}"#;
        let e = one(MANIFEST, Some(git), &[]);
        assert!(
            e.contains("takes") && e.contains("only registry.npmjs.org"),
            "{e}"
        );
        let link = r#"{"lockfileVersion":3,"packages":{"":{},"node_modules/local":{"resolved":"../local","link":true}}}"#;
        assert!(one(MANIFEST, Some(link), &[]).contains("local directory"));
        let old = r#"{"lockfileVersion":1,"dependencies":{"a":{"resolved":"https://registry.npmjs.org/a/-/a-1.tgz","dependencies":{"b":{"resolved":"https://example.com/b.tgz"}}}}}"#;
        let e = one(MANIFEST, Some(old), &[]);
        assert!(e.contains("b from example.com"), "{e}");
        let big = "x".repeat(MAX_LOCK + 1);
        assert!(one(MANIFEST, Some(&big), &[]).contains("too large"));
    }

    #[test]
    fn a_lock_with_many_packages_is_checked_in_one_pass() {
        let mut packages = String::from(r#"{"lockfileVersion":3,"packages":{"":{}"#);
        for i in 0..20_000 {
            packages.push_str(&format!(
                r#","node_modules/p{i}":{{"resolved":"https://registry.npmjs.org/p{i}/-/p{i}-1.0.0.tgz"}}"#
            ));
        }
        packages.push_str("}}");
        let started = std::time::Instant::now();
        let p = one(&names(&[]), &files("", MANIFEST, Some(&packages)));
        assert!(p.is_ok());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
    }
}
