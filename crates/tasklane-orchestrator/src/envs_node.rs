//! The Node part of a prepared environment (docs/design/09-repository-environments.md): the dependencies of
//! `package-lock.json` installed without running any of their code, and one command that runs the checks the
//! repository defines for them (lint, type check, tests, build), offline.
//!
//! A repository may have this on its own, or next to Python or PHP: a Python API with a React front end in
//! `frontend/` is one environment holding both, and one test command that runs both checks. The front end's
//! `node_modules` is copied into the checkout when a developer run starts (the same `links` as a PHP `vendor`),
//! which is also what lets a preview server such as Vite start inside the sandbox.
//!
//! Nothing a package carries runs during the build: `npm ci --ignore-scripts` only downloads and unpacks what the
//! lock file names. The build can reach the npm registry only through the allowlist proxy, so a lock file that
//! takes a package from anywhere else is refused now, with the package's name, instead of failing halfway.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::envs::{EnvLink, Recipe};

/// The files read to work out this part: a project at the root, or the one directory a front end usually lives in.
pub const FILES: &[&str] = &[
    "package.json",
    "package-lock.json",
    "frontend/package.json",
    "frontend/package-lock.json",
];

/// Where a project may be, relative to the root of the repository: the root itself, or `frontend`.
const DIRS: &[&str] = &["", "frontend"];

const MAX_MANIFEST: usize = 200_000;
const MAX_LOCK: usize = 8_000_000;
const REGISTRY: &str = "https://registry.npmjs.org/";

/// The command a repository gets when Node is all it has.
pub const NODE_CHECK: &str = "/opt/env/bin/node-check";
/// The command a repository gets when Node is one of two things it has: the first check, then this one.
pub const ENV_CHECK: &str = "/opt/env/bin/env-check";

/// The part of a recipe that Node adds. `dir` is "" for a project at the root, else its directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    pub dir: String,
    /// What the build is made from, with the path each has in the repository (so `frontend/package.json`).
    pub files: Vec<(String, String)>,
    /// `node_modules` of the image, to copy into the checkout.
    pub links: Vec<EnvLink>,
    /// The shell the builder runs after the language's own: installs the dependencies and writes `node-check`.
    pub script: String,
}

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

/// The script that runs the first language's check and then this one's, so one run shows everything that is wrong.
/// `previous` is a command this code made (`python -m pytest -q`, the PHP check), never text from a repository.
fn env_check_script(previous: &str) -> String {
    format!(
        r#"cat > {ENV_CHECK} <<'CHECK'
#!/bin/sh
# Every check of this repository, one after the other. Cost: the sum of the checks.
fail=0
cd /work || exit 2
echo "== {previous}"
{previous} || fail=1
echo "== {NODE_CHECK}"
{NODE_CHECK} || fail=1
exit $fail
CHECK
chmod a+rx {ENV_CHECK}
"#
    )
}

/// The proxy and the registry, for a recipe that has no other language before it.
const HEADER: &str = r#"set -eu
proxy="$1"
export HTTPS_PROXY="$proxy" https_proxy="$proxy"
"#;

const FOOTER: &str = r#"chmod -R a+rX /opt/env
rm -rf /tmp/npm-cache /root/.npm
node --version
"#;

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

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

/// The Node project of a repository, if it has one: None when there is no `package.json` where one may be, else the
/// part to build or the plain reason it cannot be. Cost: O(n) in the manifest and the lock file (one parse each,
/// bounded at 200 KB and 8 MB) and O(P) in the packages (`unreachable_package`).
pub fn detect(names: &[String], files: &BTreeMap<String, String>) -> Option<Result<Part, String>> {
    for dir in DIRS {
        let manifest_path = join(dir, "package.json");
        let Some(manifest_text) = files.get(&manifest_path) else {
            continue;
        };
        return Some(part(dir, names, manifest_text, files));
    }
    None
}

fn part(
    dir: &str,
    names: &[String],
    manifest_text: &str,
    files: &BTreeMap<String, String>,
) -> Result<Part, String> {
    let lock_path = join(dir, "package-lock.json");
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
        .map_err(|_| format!("{} is not valid JSON", join(dir, "package.json")))?;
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
        dir: dir.to_string(),
        files: vec![
            (join(dir, "package.json"), manifest_text.to_string()),
            (lock_path, lock_text.clone()),
        ],
        links: vec![EnvLink {
            src: format!("{home}/node_modules"),
            dst: join(dir, "node_modules"),
        }],
        script,
    })
}

/// The recipe when Node is all there is. Cost: O(size of the script and the files).
pub fn node_only(p: Part) -> Recipe {
    Recipe {
        language: "node",
        files: p.files,
        test_command: NODE_CHECK.into(),
        script: format!("{HEADER}{}{FOOTER}", p.script),
        env: vec![],
        links: p.links,
    }
}

/// `r` with Node added: its files and links, the install after its own script, and one command that runs both checks.
/// Cost: O(size of the script and the files).
pub fn with_node(mut r: Recipe, p: Part) -> Recipe {
    let previous = r.test_command.clone();
    r.language = match r.language {
        "python" => "python+node",
        "php" => "php+node",
        _ => "node",
    };
    r.files.extend(p.files);
    r.links.extend(p.links);
    r.script = format!(
        "{}{}{}{FOOTER}",
        r.script,
        p.script,
        env_check_script(&previous)
    );
    r.test_command = ENV_CHECK.into();
    r
}

/// What a repository gets from its first language and its Node project. Node is added to what already works, never
/// a reason to lose it: a Node part that cannot be built leaves the rest as it was. Cost: O(1) beyond the two parts.
pub fn combine(
    main: Result<Recipe, String>,
    node: Option<Result<Part, String>>,
) -> Result<Recipe, String> {
    match (main, node) {
        (main, None) => main,
        (Ok(r), Some(Ok(p))) => Ok(with_node(r, p)),
        (Err(_), Some(Ok(p))) => Ok(node_only(p)),
        (Ok(r), Some(Err(_))) => Ok(r),
        (Err(m), Some(Err(n))) => Err(if m.starts_with("no dependency file") {
            n
        } else {
            m
        }),
    }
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
        let mut m = BTreeMap::from([(join(dir, "package.json"), manifest.to_string())]);
        if let Some(l) = lock {
            m.insert(join(dir, "package-lock.json"), l.to_string());
        }
        m
    }

    #[test]
    fn a_project_at_the_root_or_in_frontend_is_found_and_the_root_wins() {
        let root = detect(&names(&["package.json"]), &files("", MANIFEST, Some(LOCK)))
            .unwrap()
            .unwrap();
        assert_eq!(root.dir, "");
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
        let front = detect(
            &names(&["frontend"]),
            &files("frontend", MANIFEST, Some(LOCK)),
        )
        .unwrap()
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
        let mut both = files("", MANIFEST, Some(LOCK));
        both.extend(files("frontend", MANIFEST, Some(LOCK)));
        assert_eq!(detect(&names(&[]), &both).unwrap().unwrap().dir, "");
        assert!(detect(&names(&["README.md"]), &BTreeMap::new()).is_none());
    }

    #[test]
    fn the_install_runs_no_package_code_and_keeps_nothing_it_does_not_need() {
        let p = detect(&names(&[]), &files("", MANIFEST, Some(LOCK)))
            .unwrap()
            .unwrap();
        assert!(
            p.script
                .contains("npm ci --ignore-scripts --no-audit --no-fund"),
            "{}",
            p.script
        );
        assert!(!p.script.contains("npm install"));
        let r = node_only(p);
        assert!(r.script.starts_with("set -eu\nproxy=\"$1\""));
        assert!(r.script.contains("rm -rf /tmp/npm-cache /root/.npm"));
        assert_eq!((r.language, r.test_command.as_str()), ("node", NODE_CHECK));
    }

    #[test]
    fn what_cannot_be_built_is_said_in_words_before_a_build_starts() {
        let one = |manifest: &str, lock: Option<&str>, extra: &[&str]| {
            detect(&names(extra), &files("", manifest, lock))
                .unwrap()
                .unwrap_err()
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
        let p = detect(&names(&[]), &files("", MANIFEST, Some(&packages)));
        assert!(p.unwrap().is_ok());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
    }

    fn python() -> Recipe {
        Recipe {
            language: "python",
            files: vec![("requirements.txt".into(), "fastapi\n".into())],
            test_command: "python -m pytest -q".into(),
            script: "set -eu\necho python\n".into(),
            env: vec!["PYTHONDONTWRITEBYTECODE=1".into()],
            links: vec![],
        }
    }

    #[test]
    fn python_with_a_front_end_is_one_environment_with_one_command_that_runs_both_checks() {
        let p = detect(
            &names(&["frontend"]),
            &files("frontend", MANIFEST, Some(LOCK)),
        )
        .unwrap()
        .unwrap();
        let r = combine(Ok(python()), Some(Ok(p))).unwrap();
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
    fn node_is_added_to_what_works_and_never_takes_it_away() {
        let p = detect(&names(&[]), &files("", MANIFEST, Some(LOCK)))
            .unwrap()
            .unwrap();
        let php = Recipe {
            language: "php",
            test_command: "/opt/env/bin/php-check".into(),
            ..python()
        };
        assert_eq!(
            combine(Ok(php), Some(Ok(p.clone()))).unwrap().language,
            "php+node"
        );
        // a Node part that cannot be built leaves the first language as it was
        let kept = combine(Ok(python()), Some(Err("no package-lock.json".into()))).unwrap();
        assert_eq!(
            (kept.language, kept.test_command.as_str()),
            ("python", "python -m pytest -q")
        );
        // nothing else to build: Node alone, or its own reason
        assert_eq!(
            combine(Err("no dependency file found".into()), Some(Ok(p)))
                .unwrap()
                .language,
            "node"
        );
        assert_eq!(
            combine(
                Err("no dependency file found".into()),
                Some(Err("no package-lock.json".into()))
            )
            .unwrap_err(),
            "no package-lock.json"
        );
        // the first language's own reason is kept when it has one
        assert_eq!(
            combine(
                Err("no tests found".into()),
                Some(Err("no package-lock.json".into()))
            )
            .unwrap_err(),
            "no tests found"
        );
        assert_eq!(combine(Err("x".into()), None).unwrap_err(), "x");
    }
}
