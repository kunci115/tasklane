//! The PHP recipe of a prepared environment (docs/design/09-repository-environments.md): Debian's PHP 8.2, the
//! dependencies of `composer.lock` installed without running any of their code, and the static checks the
//! repository's CI runs, offline.
//!
//! A PHP repository's tests usually need a database, which the sandbox does not have, so the environment's test
//! command is `php-check`: the syntax of every PHP file, then PHPStan with the repository's own configuration and the
//! version its CI pins. That is what CI would say after a pull request, found before it is opened.
//!
//! Nothing a package carries runs during the build: `composer install --no-scripts --no-plugins` only downloads and
//! unpacks what the lock file names. The build can reach Packagist and GitHub only through the allowlist proxy.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::envs::{EnvLink, Recipe};

/// The PHP of the base image (Debian 12). A package that needs more is refused with its own words.
const PHP: (u32, u32) = (8, 2);

/// PHP extensions a package may name: the Debian package that provides it, or "" when `php8.2-cli` has it.
/// An extension that is not here makes the repository "not possible" instead of a build that fails halfway.
const EXTENSIONS: &[(&str, &str)] = &[
    ("calendar", ""),
    ("ctype", ""),
    ("date", ""),
    ("exif", ""),
    ("fileinfo", ""),
    ("filter", ""),
    ("ftp", ""),
    ("gettext", ""),
    ("hash", ""),
    ("iconv", ""),
    ("json", ""),
    ("openssl", ""),
    ("pcntl", ""),
    ("pcre", ""),
    ("pdo", ""),
    ("phar", ""),
    ("posix", ""),
    ("random", ""),
    ("readline", ""),
    ("reflection", ""),
    ("session", ""),
    ("sockets", ""),
    ("sodium", ""),
    ("spl", ""),
    ("standard", ""),
    ("tokenizer", ""),
    ("zlib", ""),
    ("bcmath", "php8.2-bcmath"),
    ("curl", "php8.2-curl"),
    ("dom", "php8.2-xml"),
    ("gd", "php8.2-gd"),
    ("gmp", "php8.2-gmp"),
    ("imap", "php8.2-imap"),
    ("intl", "php8.2-intl"),
    ("ldap", "php8.2-ldap"),
    ("libxml", "php8.2-xml"),
    ("mbstring", "php8.2-mbstring"),
    ("mysqli", "php8.2-mysql"),
    ("mysqlnd", "php8.2-mysql"),
    ("opcache", "php8.2-opcache"),
    ("pdo_mysql", "php8.2-mysql"),
    ("pdo_pgsql", "php8.2-pgsql"),
    ("pdo_sqlite", "php8.2-sqlite3"),
    ("pgsql", "php8.2-pgsql"),
    ("simplexml", "php8.2-xml"),
    ("soap", "php8.2-soap"),
    ("sqlite3", "php8.2-sqlite3"),
    ("xml", "php8.2-xml"),
    ("xmlreader", "php8.2-xml"),
    ("xmlwriter", "php8.2-xml"),
    ("xsl", "php8.2-xml"),
    ("zip", "php8.2-zip"),
];

/// Always installed: what Composer and PHPStan themselves want.
const BASE_PACKAGES: &[&str] = &[
    "php8.2-cli",
    "php8.2-mbstring",
    "php8.2-xml",
    "php8.2-curl",
    "php8.2-zip",
];

/// The files the PHP recipe reads (beside the root names): the manifest, the lock file and the CI definition that
/// pins the PHPStan version.
pub const FILES: &[&str] = &["composer.json", "composer.lock", ".github/workflows/ci.yml"];

const MAX_MANIFEST: usize = 200_000;
const MAX_LOCK: usize = 3_000_000;

/// The lowest PHP a version constraint allows, as (major, minor): the first number pair in it, which is the lower
/// bound of `^8.2`, `>=8.1`, `~8.2.1`, `8.2.*` and `8.2`. None when there is no number (`*`). With alternatives
/// (`^7.4 || ^8.0`) the lowest of them. Cost: O(|constraint|).
fn lowest_php(constraint: &str) -> Option<(u32, u32)> {
    let mut lowest: Option<(u32, u32)> = None;
    for alt in constraint.split("||").flat_map(|a| a.split('|')) {
        let mut found = None;
        for tok in alt.split([' ', ',']).filter(|t| !t.is_empty()) {
            let digits = tok.trim_start_matches(|c: char| !c.is_ascii_digit());
            let mut parts = digits.split(['.', '-']);
            let major = parts.next().and_then(|p| p.parse::<u32>().ok());
            let minor = parts
                .next()
                .and_then(|p| p.parse::<u32>().ok())
                .unwrap_or(0);
            if let Some(major) = major {
                // an upper bound (`<8.4`) is not the lowest version
                if tok.starts_with('<') {
                    continue;
                }
                found = Some((major, minor));
                break;
            }
        }
        if let Some(f) = found {
            lowest = Some(lowest.map_or(f, |l| l.min(f)));
        }
    }
    lowest
}

/// The PHPStan version the repository's CI pins (`PHPSTAN_VERSION: 1.12.32`), if it does.
/// Cost: O(n) in the workflow file, one pass.
fn pinned_phpstan(ci: &str) -> Option<String> {
    for line in ci.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("PHPSTAN_VERSION:") {
            let v = rest.trim().trim_matches(['"', '\'']);
            let ok = v.split('.').count() == 3
                && v.split('.').all(|p| {
                    !p.is_empty() && p.len() <= 4 && p.bytes().all(|b| b.is_ascii_digit())
                });
            if ok {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// The `ext-*` names a manifest or a lock file's packages require.
/// Cost: O(P * R) for P packages with R requirements each, into a sorted set (E distinct extensions).
fn required_extensions(manifest: &Value, lock: &Value) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut take = |req: Option<&Value>| {
        if let Some(map) = req.and_then(Value::as_object) {
            for k in map.keys() {
                if let Some(e) = k.strip_prefix("ext-") {
                    out.insert(e.to_ascii_lowercase());
                }
            }
        }
    };
    take(manifest.get("require"));
    take(manifest.get("require-dev"));
    for section in ["packages", "packages-dev"] {
        for p in lock
            .get(section)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            take(p.get("require"));
        }
    }
    out
}

/// The script run as root in the builder (`$1` is the proxy). `apt` are the Debian packages, `phpstan` the version
/// (or constraint) of PHPStan to install, `lint_only` when the repository has no PHPStan configuration.
fn script(apt: &[String], phpstan: Option<&str>) -> String {
    let phpstan_install = match phpstan {
        Some(v) => format!(
            "mkdir -p /opt/env/tools\ncd /opt/env/tools\ncomposer require --no-interaction --no-progress --no-scripts --no-plugins 'phpstan/phpstan:{v}'\nln -s /opt/env/tools/vendor/phpstan/phpstan/phpstan.phar /opt/env/phpstan.phar\ncd /"
        ),
        None => String::new(),
    };
    format!(
        r#"set -eu
proxy="$1"
export HTTPS_PROXY="$proxy" https_proxy="$proxy"
sed -i 's|http://|https://|g' /etc/apt/sources.list.d/debian.sources 2>/dev/null || sed -i 's|http://|https://|g' /etc/apt/sources.list
printf 'Acquire::https::Proxy "%s";\n' "$proxy" > /etc/apt/apt.conf.d/99proxy
apt-get update -q
apt-get install -y -q --no-install-recommends {apt} composer unzip ca-certificates
export COMPOSER_HOME=/tmp/composer COMPOSER_CACHE_DIR=/tmp/composer-cache COMPOSER_ALLOW_SUPERUSER=1
mkdir -p /opt/env/bin
cd /deps
COMPOSER_VENDOR_DIR=/opt/env/vendor composer install --no-interaction --no-progress --no-scripts --no-plugins --prefer-dist
{phpstan_install}
cat > /opt/env/bin/php-check <<'CHECK'
#!/bin/sh
# What the repository's CI checks, offline, in this checkout: the syntax of every PHP file, then PHPStan with the
# repository's own configuration. Cost: one php process per file (four at a time), O(F) for F files, then one PHPStan run.
cd /work || exit 2
fail=0
find . -name '*.php' -not -path './vendor/*' -not -path './node_modules/*' -not -path './.git/*' -print0 \
  | xargs -0 -n1 -P4 sh -c 'php -l "$0" 2>&1 || true' > /tmp/php-lint.out
bad=$(grep -c '^Errors parsing' /tmp/php-lint.out)
if [ "$bad" -ne 0 ]; then
  fail=1
  grep -E '^(PHP )?(Parse|Fatal) error|^Errors parsing' /tmp/php-lint.out | head -50
  echo "php -l: $bad file(s) with syntax errors"
else
  echo "php -l: no syntax errors in $(grep -c '^No syntax errors' /tmp/php-lint.out) files"
fi
if [ -f /opt/env/phpstan.phar ] && {{ [ -f phpstan.neon ] || [ -f phpstan.neon.dist ]; }}; then
  php -d memory_limit=1G /opt/env/phpstan.phar analyse --no-progress --memory-limit=1G || fail=1
else
  echo "no PHPStan configuration here: syntax check only"
fi
exit $fail
CHECK
chmod a+rx /opt/env/bin/php-check
chmod -R a+rX /opt/env
apt-get purge -y -q composer
apt-get autoremove -y -q
rm -f /etc/apt/apt.conf.d/99proxy
rm -rf /var/lib/apt/lists/* /tmp/composer /tmp/composer-cache /root/.cache
php --version | head -1
"#,
        apt = apt.join(" "),
        phpstan_install = phpstan_install,
    )
}

/// The recipe of a PHP repository, or the plain reason there is none.
/// Cost: O(n) in the manifest and the lock file (one parse each, bounded at 200 KB and 3 MB), then O(P * R) to
/// collect the extensions into a sorted set (O(E log E) for E distinct ones) and O(E * X) to map them against the
/// table, X = 52 entries (a constant).
pub fn detect(names: &[String], files: &BTreeMap<String, String>) -> Result<Recipe, String> {
    let manifest_text = files.get("composer.json").ok_or("no composer.json")?;
    let Some(lock_text) = files.get("composer.lock") else {
        return Err("there is no composer.lock: commit it, so that the build can be repeated and installs the same versions".into());
    };
    if manifest_text.len() > MAX_MANIFEST || lock_text.len() > MAX_LOCK {
        return Err("composer.json or composer.lock is too large".into());
    }
    let manifest: Value =
        serde_json::from_str(manifest_text).map_err(|_| "composer.json is not valid JSON")?;
    let lock: Value =
        serde_json::from_str(lock_text).map_err(|_| "composer.lock is not valid JSON")?;
    if let Some(req) = manifest.pointer("/require/php").and_then(Value::as_str) {
        if let Some(low) = lowest_php(req) {
            if low > PHP {
                return Err(format!(
                    "composer.json needs PHP {req}; the base image has PHP {}.{}",
                    PHP.0, PHP.1
                ));
            }
        }
    }
    let mut apt: BTreeSet<String> = BASE_PACKAGES.iter().map(|p| p.to_string()).collect();
    for ext in required_extensions(&manifest, &lock) {
        match EXTENSIONS.iter().find(|(e, _)| *e == ext) {
            Some((_, "")) => {}
            Some((_, pkg)) => {
                apt.insert(pkg.to_string());
            }
            None => {
                let shown: String = ext.chars().take(30).collect();
                return Err(format!("a package needs the PHP extension {shown}, which this environment cannot install yet"));
            }
        }
    }
    let has = |n: &str| names.iter().any(|x| x == n);
    let phpstan = if has("phpstan.neon") || has("phpstan.neon.dist") {
        Some(
            files
                .get(".github/workflows/ci.yml")
                .and_then(|ci| pinned_phpstan(ci))
                .unwrap_or_else(|| "^1".to_string()),
        )
    } else {
        None
    };
    let vendor_dir = manifest
        .pointer("/config/vendor-dir")
        .and_then(Value::as_str)
        .unwrap_or("vendor");
    let valid_dir = !vendor_dir.is_empty()
        && vendor_dir.len() <= 100
        && !vendor_dir.starts_with('/')
        && !vendor_dir.split('/').any(|s| s == ".." || s.is_empty())
        && vendor_dir
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b));
    if !valid_dir {
        return Err("composer.json puts vendor somewhere this environment cannot use".into());
    }
    let apt: Vec<String> = apt.into_iter().collect();
    Ok(Recipe {
        language: "php",
        files: vec![
            ("composer.json".into(), manifest_text.clone()),
            ("composer.lock".into(), lock_text.clone()),
        ],
        test_command: "/opt/env/bin/php-check".into(),
        script: script(&apt, phpstan.as_deref()),
        env: vec![],
        links: vec![EnvLink {
            src: "/opt/env/vendor".into(),
            dst: vendor_dir.to_string(),
        }],
        private: vec![],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn files(manifest: &str, lock: &str, ci: Option<&str>) -> BTreeMap<String, String> {
        let mut m = BTreeMap::from([
            ("composer.json".to_string(), manifest.to_string()),
            ("composer.lock".to_string(), lock.to_string()),
        ]);
        if let Some(c) = ci {
            m.insert(".github/workflows/ci.yml".into(), c.to_string());
        }
        m
    }

    const LOCK: &str = r#"{"packages":[{"name":"a/b","require":{"php":">=8.1","ext-dom":"*","ext-gd":"*","ext-mbstring":"*"}},{"name":"c/d","require":{"ext-zip":"*"}}],"packages-dev":[]}"#;

    #[test]
    fn a_php_repository_gets_the_extensions_its_packages_need_and_the_checks_its_ci_runs() {
        let ci = "env:\n  PHPSTAN_VERSION: 1.12.32\n";
        let r = detect(
            &names(&["composer.json", "composer.lock", "phpstan.neon", "app"]),
            &files(
                r#"{"require":{"php":"^8.2","ext-json":"*"}}"#,
                LOCK,
                Some(ci),
            ),
        )
        .unwrap();
        assert_eq!(r.language, "php");
        assert_eq!(r.test_command, "/opt/env/bin/php-check");
        assert_eq!(
            r.links,
            vec![EnvLink {
                src: "/opt/env/vendor".into(),
                dst: "vendor".into()
            }]
        );
        // gd is the one package beyond the base set; dom, mbstring and zip are already there, json is built in
        assert!(r.script.contains("php8.2-gd"), "{}", r.script);
        assert!(r.script.contains("php8.2-xml") && r.script.contains("php8.2-zip"));
        assert!(!r.script.contains("php8.2-pgsql"));
        assert!(
            r.script.contains("'phpstan/phpstan:1.12.32'"),
            "the version the CI pins"
        );
        // nothing a package carries runs during the build
        assert!(r.script.contains("--no-scripts --no-plugins --prefer-dist"));
        assert_eq!(r.files.len(), 2);
    }

    #[test]
    fn phpstan_is_installed_only_when_the_repository_configures_it_and_defaults_to_the_first_major()
    {
        let f = files(r#"{"require":{}}"#, r#"{"packages":[]}"#, None);
        let none = detect(&names(&["composer.json", "composer.lock"]), &f).unwrap();
        assert!(!none.script.contains("phpstan/phpstan"));
        let default = detect(
            &names(&["composer.json", "composer.lock", "phpstan.neon.dist"]),
            &f,
        )
        .unwrap();
        assert!(default.script.contains("'phpstan/phpstan:^1'"));
        let bad = files(
            r#"{"require":{}}"#,
            r#"{"packages":[]}"#,
            Some("PHPSTAN_VERSION: 1.2.x; rm -rf /\n"),
        );
        let r = detect(
            &names(&["composer.json", "composer.lock", "phpstan.neon"]),
            &bad,
        )
        .unwrap();
        assert!(
            r.script.contains("'phpstan/phpstan:^1'") && !r.script.contains("1.2.x"),
            "a pin that is not a version is ignored"
        );
    }

    #[test]
    fn what_cannot_be_installed_is_refused_with_the_reason() {
        let n = names(&["composer.json", "composer.lock"]);
        let e = detect(
            &n,
            &files(
                r#"{"require":{}}"#,
                r#"{"packages":[{"require":{"ext-swoole":"*"}}]}"#,
                None,
            ),
        )
        .unwrap_err();
        assert!(e.contains("ext") || e.contains("extension swoole"), "{e}");
        let e = detect(
            &n,
            &files(r#"{"require":{"php":"^8.3"}}"#, r#"{"packages":[]}"#, None),
        )
        .unwrap_err();
        assert!(e.contains("^8.3") && e.contains("8.2"), "{e}");
        assert!(detect(
            &n,
            &files(
                r#"{"require":{"php":"^7.4 || ^8.0"}}"#,
                r#"{"packages":[]}"#,
                None
            )
        )
        .is_ok());
        assert!(detect(
            &n,
            &files(
                r#"{"require":{"php":">=8.1 <8.4"}}"#,
                r#"{"packages":[]}"#,
                None
            )
        )
        .is_ok());
        let e = detect(
            &n,
            &BTreeMap::from([("composer.json".to_string(), "{}".to_string())]),
        )
        .unwrap_err();
        assert!(e.contains("composer.lock"), "{e}");
        assert!(detect(&n, &files("not json", "{}", None)).is_err());
        assert!(detect(
            &n,
            &files(r#"{"config":{"vendor-dir":"../x"}}"#, "{}", None)
        )
        .is_err());
        assert!(detect(
            &n,
            &files(r#"{"config":{"vendor-dir":"/abs"}}"#, "{}", None)
        )
        .is_err());
        let r = detect(
            &n,
            &files(r#"{"config":{"vendor-dir":"lib/vendor"}}"#, "{}", None),
        )
        .unwrap();
        assert_eq!(r.links[0].dst, "lib/vendor");
    }

    #[test]
    fn the_lowest_php_of_a_constraint_is_found_from_its_first_bound() {
        for (c, want) in [
            ("^8.2", Some((8, 2))),
            (">=8.1", Some((8, 1))),
            ("~8.2.1", Some((8, 2))),
            ("8.2.*", Some((8, 2))),
            ("^7.4 || ^8.0", Some((7, 4))),
            ("^7.4|^8.0", Some((7, 4))),
            ("*", None),
            (">=7.2 <8.4", Some((7, 2))),
            ("<8.4", None),
            ("^8", Some((8, 0))),
        ] {
            assert_eq!(lowest_php(c), want, "{c}");
        }
    }
}
