//! Configuration from environment variables only (twelve-factor). Every value
//! has one documented name; a missing required value is a clear startup error.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use tasklane_orchestrator::host::PluginSpec;

/// What this process does (`TASKLANE_ROLE`). `All` is the single-daemon setup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Console, API and webhooks only. Claims no job, runs no background loop.
    Web,
    /// Claims and runs jobs and (as leader) the singleton loops. Serves only /healthz and /readyz,
    /// and only when `TASKLANE_BIND` is set.
    Worker,
    All,
}

impl Role {
    pub fn runs_jobs(self) -> bool {
        self != Role::Web
    }
    pub fn serves_console(self) -> bool {
        self != Role::Worker
    }
}

pub struct Settings {
    pub database_url: String,
    pub role: Role,
    pub bind: String,
    /// `TASKLANE_BIND` was set, so the operator wants a listener (a worker has none otherwise).
    pub bind_set: bool,
    pub data_dir: PathBuf,
    /// From the environment, if set. Otherwise one is generated on first start and stored in the data directory.
    pub admin_token: Option<String>,
    /// platform name -> shared secret for report-button tokens
    pub jwt_secrets: HashMap<String, String>,
    /// platform name -> the repositories its reports may go to (`TASKLANE_JWT_REPOS`). A platform that is not here may
    /// not report anywhere: a secret that leaks reaches only the repositories its app was given.
    pub jwt_repos: HashMap<String, Vec<String>>,
    /// Reports one platform may make in a day, whoever the reporters are (`TASKLANE_PLATFORM_DAILY_LIMIT`).
    pub platform_daily_limit: i64,
    pub workers: usize,
    pub sync_every: Duration,
    pub user_daily_limit: i64,
    pub source: PluginSpec,
    pub engine: PluginSpec,
    /// A second agent engine for the reviewer role only (`TASKLANE_REVIEWER_ENGINE_CMD`), so the code is
    /// reviewed by a different model than the one that wrote it. Without it the reviewer uses `engine`.
    pub reviewer_engine: Option<PluginSpec>,
    pub chat: Option<PluginSpec>,
    pub source_name: String,
    pub secure_cookies: bool,
    pub max_dev_parallel: i64,
    pub max_tokens_per_ticket: i64,
    pub metrics_token: Option<String>,
    /// `/metrics` is served to anybody who can reach the port, with no token, when this is on.
    pub metrics_open: bool,
    pub alert_secret: Option<String>,
    pub siem_token: Option<String>,
    /// The context gateway a person's AI tool reads the team's knowledge through (`TASKLANE_MCP_KNOWLEDGE_URL`): an
    /// `http://` address on this machine. Unset, the knowledge tools of the MCP endpoint are not offered (`docs/gbrain.md`).
    pub mcp_knowledge_url: Option<String>,
    /// Where a person's AI tool may leave a short note in GBrain, and the file with the key (`TASKLANE_MCP_NOTES_URL`,
    /// `TASKLANE_MCP_NOTES_KEY_FILE`). Both or neither: unset, the tool `knowledge_note` is not offered (`docs/gbrain.md`).
    pub mcp_notes: Option<crate::NotesGateway>,
    pub max_in_ci: i64,
    pub min_free_mem_mb: u64,
    pub min_free_disk_gb: u64,
    pub duplicate_model: bool,
    pub dev_timeout_secs: u64,
    pub ci_timeout_secs: i64,
    pub allow_no_checks: bool,
    /// Two read-only reviews that do not see each other, one for the standards of the code and one for whether it
    /// delivers the ticket (`TASKLANE_REVIEW_SPLIT=1`).
    pub review_split: bool,
    pub attribution: bool,
    pub cleanup_ended: bool,
    pub watch_failed: bool,
    pub retention_days: i64,
    /// How long a shutdown waits for running jobs before it hands them back to the queue.
    pub drain_secs: u64,
    pub public_url: Option<String>,
    /// `TASKLANE_ALLOWED_HOSTS`: the names the console answers to (see `host_guard`).
    pub allowed_hosts: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{0} is required")]
    Missing(&'static str),
    #[error("{0}: {1}")]
    Invalid(&'static str, String),
}

fn get(vars: &HashMap<String, String>, k: &'static str) -> Option<String> {
    vars.get(k)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn num<T: std::str::FromStr>(
    vars: &HashMap<String, String>,
    k: &'static str,
    default: T,
) -> Result<T, ConfigError> {
    match get(vars, k) {
        None => Ok(default),
        Some(v) => v
            .parse()
            .map_err(|_| ConfigError::Invalid(k, format!("{v:?} is not a valid number"))),
    }
}

/// `TASKLANE_<ROLE>_CMD` is the command line (split on spaces); `TASKLANE_<ROLE>_ENV`
/// lists the names of variables to pass through to it. Nothing else is inherited,
/// except PATH.
fn plugin(
    vars: &HashMap<String, String>,
    cmd: &'static str,
    env: &'static str,
) -> Result<Option<PluginSpec>, ConfigError> {
    let Some(line) = get(vars, cmd) else {
        return Ok(None);
    };
    let mut words = line.split_whitespace().map(str::to_string);
    let program = words.next().ok_or(ConfigError::Missing(cmd))?;
    let mut e: Vec<(String, String)> = vec![];
    if let Some(p) = vars.get("PATH") {
        e.push(("PATH".into(), p.clone()));
    }
    for name in get(vars, env)
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|n| !n.is_empty())
    {
        if let Some(v) = vars.get(name) {
            e.push((name.to_string(), v.clone()));
        }
    }
    Ok(Some(PluginSpec {
        program,
        args: words.collect(),
        env: e,
    }))
}

/// The plug-ins that ship with tasklane, and the environment variables they may be given. These
/// defaults mean a plain install needs no plug-in settings; everything else is set in the console.
const SOURCE_ENV: &str = "GITHUB_APP_ID,GITHUB_APP_PRIVATE_KEY_FILE,GITHUB_INSTALLATION_ID,GITHUB_WEBHOOK_SECRET,GITHUB_ORG,GITHUB_API_URL";
const ENGINE_ENV: &str = "ANTHROPIC_API_KEY,CLAUDE_CODE_OAUTH_TOKEN,TASKLANE_ALLOW_UNSANDBOXED,TASKLANE_SANDBOX,TASKLANE_SANDBOX_IMAGE,TASKLANE_SANDBOX_NETWORK,TASKLANE_SANDBOX_PROXY,TASKLANE_SANDBOX_VOLUME,TASKLANE_DATA_DIR,TASKLANE_SANDBOX_CLAUDE_BIN,TASKLANE_CLAUDE_BIN,TASKLANE_CLAUDE_POOL_FILE,TASKLANE_CLAUDE_COOLDOWN_SECS";

fn with_defaults(vars: &HashMap<String, String>) -> HashMap<String, String> {
    let mut v = vars.clone();
    let dir = get(vars, "TASKLANE_PLUGIN_DIR").unwrap_or_else(|| "/opt/tasklane/plugins".into());
    v.entry("TASKLANE_SOURCE_CMD".into())
        .or_insert_with(|| format!("python3 -I {dir}/source-github/source_github.py"));
    v.entry("TASKLANE_ENGINE_CMD".into())
        .or_insert_with(|| format!("python3 -I {dir}/engine-claude/engine_claude.py"));
    v.entry("TASKLANE_SOURCE_ENV".into())
        .or_insert_with(|| SOURCE_ENV.into());
    v.entry("TASKLANE_ENGINE_ENV".into())
        .or_insert_with(|| ENGINE_ENV.into());
    v
}

/// A platform name: what the signed token calls the app (`iss`). Plain characters only, because it becomes part of the
/// reporter's id (`platform:person`) and of text written in an issue. Cost: O(|name|).
pub fn platform_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// A repository as GitHub spells it, `owner/name`: letters, digits, `.`, `_`, `-`. Cost: O(|repo|).
fn repo_ok(repo: &str) -> bool {
    let plain = |s: &str| {
        !s.is_empty()
            && s.len() <= 100
            && s != "."
            && s != ".."
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    matches!(repo.split_once('/'), Some((o, n)) if plain(o) && plain(n))
}

/// The address of a context gateway: `http://` and on this machine, because a gateway speaks plain HTTP and holds the keys
/// to the knowledge, so nothing a person types may travel further. Trailing slashes are dropped. Cost: O(len).
fn gateway_url(name: &'static str, value: Option<String>) -> Result<Option<String>, ConfigError> {
    let Some(url) = value else { return Ok(None) };
    if crate::mcp::knowledge::loopback(&url).is_none() {
        return Err(ConfigError::Invalid(
            name,
            "must be an http:// address on this machine (127.0.0.1, localhost or [::1]), for example http://127.0.0.1:18097"
                .into(),
        ));
    }
    Ok(Some(url.trim_end_matches('/').to_string()))
}

/// `webapp=acme/webapp,shop=acme/shop+acme/shop-api`: platform name, then the
/// repositories its reports may go to, joined by `+`. A platform needs a secret to be named here, and a repository
/// has to look like one. Cost: O(n) in the text.
fn parse_platform_repos(
    text: &str,
    secrets: &HashMap<String, String>,
) -> Result<HashMap<String, Vec<String>>, ConfigError> {
    let bad = |m: String| ConfigError::Invalid("TASKLANE_JWT_REPOS", m);
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for pair in text.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (name, repos) = pair
            .split_once('=')
            .ok_or_else(|| bad("expected name=owner/repo+owner/repo,name=owner/repo".into()))?;
        if !secrets.contains_key(name) {
            return Err(bad(format!(
                "the platform {name:?} has repositories here but no secret in TASKLANE_JWT_SECRETS"
            )));
        }
        let list = out.entry(name.to_string()).or_default();
        for repo in repos.split('+').map(str::trim).filter(|r| !r.is_empty()) {
            if !repo_ok(repo) {
                return Err(bad(format!("{repo:?} is not a repository like owner/name")));
            }
            if !list.iter().any(|r| r == repo) {
                list.push(repo.to_string());
            }
        }
        if list.is_empty() {
            return Err(bad(format!("the platform {name:?} has no repository")));
        }
    }
    Ok(out)
}

impl Settings {
    pub fn from_env() -> Result<Settings, ConfigError> {
        Settings::from_map(&std::env::vars().collect())
    }

    pub fn from_map(vars: &HashMap<String, String>) -> Result<Settings, ConfigError> {
        let admin_token = get(vars, "TASKLANE_ADMIN_TOKEN");
        if let Some(t) = &admin_token {
            if t.len() < 24 {
                return Err(ConfigError::Invalid(
                    "TASKLANE_ADMIN_TOKEN",
                    "must be at least 24 characters".into(),
                ));
            }
            if t.chars().collect::<std::collections::HashSet<_>>().len() < 8 {
                return Err(ConfigError::Invalid(
                    "TASKLANE_ADMIN_TOKEN",
                    "looks too repetitive; use a long random string".into(),
                ));
            }
        }
        let mut jwt_secrets = HashMap::new();
        for pair in get(vars, "TASKLANE_JWT_SECRETS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            let (name, secret) = pair.split_once(':').ok_or_else(|| {
                ConfigError::Invalid(
                    "TASKLANE_JWT_SECRETS",
                    "expected name:secret,name:secret".into(),
                )
            })?;
            if !platform_name_ok(name) {
                return Err(ConfigError::Invalid(
                    "TASKLANE_JWT_SECRETS",
                    format!("the platform name {name:?} must be 1 to 32 letters, digits, dashes or underscores"),
                ));
            }
            if secret.len() < 16 {
                return Err(ConfigError::Invalid(
                    "TASKLANE_JWT_SECRETS",
                    format!("secret for {name} must be at least 16 characters"),
                ));
            }
            jwt_secrets.insert(name.to_string(), secret.to_string());
        }
        let jwt_repos = parse_platform_repos(
            get(vars, "TASKLANE_JWT_REPOS").as_deref().unwrap_or(""),
            &jwt_secrets,
        )?;
        let mcp_knowledge_url = gateway_url(
            "TASKLANE_MCP_KNOWLEDGE_URL",
            get(vars, "TASKLANE_MCP_KNOWLEDGE_URL"),
        )?;
        let mcp_notes = match (
            gateway_url("TASKLANE_MCP_NOTES_URL", get(vars, "TASKLANE_MCP_NOTES_URL"))?,
            get(vars, "TASKLANE_MCP_NOTES_KEY_FILE"),
        ) {
            (None, None) => None,
            (Some(url), Some(key_file)) => Some(crate::NotesGateway {
                url,
                key_file: PathBuf::from(key_file),
            }),
            (Some(_), None) => {
                return Err(ConfigError::Invalid(
                    "TASKLANE_MCP_NOTES_KEY_FILE",
                    "is required when TASKLANE_MCP_NOTES_URL is set: the gateway takes no note without its key".into(),
                ))
            }
            (None, Some(_)) => {
                return Err(ConfigError::Invalid(
                    "TASKLANE_MCP_NOTES_URL",
                    "is required when TASKLANE_MCP_NOTES_KEY_FILE is set".into(),
                ))
            }
        };
        let public = get(vars, "TASKLANE_PUBLIC_URL").unwrap_or_default();
        Ok(Settings {
            database_url: get(vars, "TASKLANE_DATABASE_URL")
                .ok_or(ConfigError::Missing("TASKLANE_DATABASE_URL"))?,
            role: match get(vars, "TASKLANE_ROLE").as_deref() {
                None | Some("all") => Role::All,
                Some("web") => Role::Web,
                Some("worker") => Role::Worker,
                Some(other) => {
                    return Err(ConfigError::Invalid(
                        "TASKLANE_ROLE",
                        format!("{other:?} is not one of web, worker, all"),
                    ))
                }
            },
            bind_set: get(vars, "TASKLANE_BIND").is_some(),
            bind: get(vars, "TASKLANE_BIND").unwrap_or_else(|| "127.0.0.1:8080".into()),
            data_dir: get(vars, "TASKLANE_DATA_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("./data")),
            admin_token,
            jwt_secrets,
            jwt_repos,
            platform_daily_limit: num(vars, "TASKLANE_PLATFORM_DAILY_LIMIT", 200i64)?
                .clamp(1, 100_000),
            workers: num(vars, "TASKLANE_WORKERS", 2usize)?.max(1),
            sync_every: Duration::from_secs(num(vars, "TASKLANE_SYNC_SECS", 60u64)?.max(5)),
            user_daily_limit: num(vars, "TASKLANE_USER_DAILY_LIMIT", 10i64)?,
            source: plugin(
                &with_defaults(vars),
                "TASKLANE_SOURCE_CMD",
                "TASKLANE_SOURCE_ENV",
            )?
            .ok_or(ConfigError::Missing("TASKLANE_SOURCE_CMD"))?,
            engine: plugin(
                &with_defaults(vars),
                "TASKLANE_ENGINE_CMD",
                "TASKLANE_ENGINE_ENV",
            )?
            .ok_or(ConfigError::Missing("TASKLANE_ENGINE_CMD"))?,
            reviewer_engine: plugin(
                vars,
                "TASKLANE_REVIEWER_ENGINE_CMD",
                "TASKLANE_REVIEWER_ENGINE_ENV",
            )?,
            chat: plugin(vars, "TASKLANE_CHAT_CMD", "TASKLANE_CHAT_ENV")?,
            source_name: get(vars, "TASKLANE_SOURCE_NAME").unwrap_or_else(|| "github".into()),
            secure_cookies: public.starts_with("https://"),
            max_dev_parallel: num(vars, "TASKLANE_MAX_DEV", 1i64)?.max(1),
            min_free_mem_mb: num(vars, "TASKLANE_MIN_FREE_MEM_MB", 8192u64)?,
            min_free_disk_gb: num(vars, "TASKLANE_MIN_FREE_DISK_GB", 20u64)?,
            max_tokens_per_ticket: num(vars, "TASKLANE_MAX_TOKENS_PER_TICKET", 3_000_000i64)?
                .max(10_000),
            metrics_token: get(vars, "TASKLANE_METRICS_TOKEN").filter(|t| t.len() >= 16),
            metrics_open: get(vars, "TASKLANE_METRICS_OPEN").as_deref() == Some("1"),
            alert_secret: get(vars, "TASKLANE_ALERT_SECRET").filter(|t| t.len() >= 16),
            siem_token: get(vars, "TASKLANE_SIEM_TOKEN").filter(|t| t.len() >= 16),
            mcp_knowledge_url,
            mcp_notes,
            duplicate_model: get(vars, "TASKLANE_DUPLICATE_MODEL").as_deref() == Some("1"),
            max_in_ci: num(vars, "TASKLANE_MAX_IN_CI", 5i64)?.max(1),
            dev_timeout_secs: num(vars, "TASKLANE_DEV_TIMEOUT_SECS", 1800u64)?.clamp(60, 86_400),
            ci_timeout_secs: num(vars, "TASKLANE_CI_TIMEOUT_SECS", 3600i64)?.clamp(60, 172_800),
            allow_no_checks: get(vars, "TASKLANE_ALLOW_NO_CHECKS").as_deref() == Some("1"),
            review_split: get(vars, "TASKLANE_REVIEW_SPLIT").as_deref() == Some("1"),
            attribution: get(vars, "TASKLANE_ATTRIBUTION").as_deref() != Some("off"),
            cleanup_ended: get(vars, "TASKLANE_CLEANUP").as_deref() != Some("off"),
            watch_failed: get(vars, "TASKLANE_AUTO_RESUME").as_deref() != Some("off"),
            retention_days: num(vars, "TASKLANE_RETENTION_DAYS", 365i64)?.max(7),
            drain_secs: num(vars, "TASKLANE_DRAIN_SECS", 120u64)?.clamp(5, 3600),
            allowed_hosts: get(vars, "TASKLANE_ALLOWED_HOSTS"),
            public_url: get(vars, "TASKLANE_PUBLIC_URL")
                .map(|u| u.trim_end_matches('/').to_string()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> HashMap<String, String> {
        [
            ("TASKLANE_DATABASE_URL", "postgres://x"),
            ("TASKLANE_ADMIN_TOKEN", "a-long-enough-admin-token-123"),
            ("TASKLANE_SOURCE_CMD", "python3 /p/source.py --x"),
            ("TASKLANE_ENGINE_CMD", "python3 /p/engine.py"),
            ("TASKLANE_SOURCE_ENV", "GITHUB_APP_ID, GITHUB_MISSING"),
            ("GITHUB_APP_ID", "42"),
            ("OTHER_SECRET", "nope"),
            ("PATH", "/usr/bin"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    }

    #[test]
    fn defaults_and_plugin_environment_are_explicit() {
        let s = Settings::from_map(&base()).unwrap();
        assert_eq!(
            (s.workers, s.bind.as_str(), s.max_dev_parallel),
            (2, "127.0.0.1:8080", 1)
        );
        assert_eq!(s.source.program, "python3");
        assert_eq!(s.source.args, vec!["/p/source.py", "--x"]);
        let names: Vec<&str> = s.source.env.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            names,
            vec!["PATH", "GITHUB_APP_ID"],
            "only PATH and the listed variables that exist"
        );
        assert!(s.chat.is_none());
    }

    #[test]
    fn a_plain_install_needs_only_the_database_and_gets_the_shipped_plugins() {
        let vars: HashMap<String, String> = [
            ("TASKLANE_DATABASE_URL", "postgres://x"),
            ("PATH", "/usr/bin"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let s = Settings::from_map(&vars).unwrap();
        assert!(s.admin_token.is_none(), "generated on first start instead");
        assert_eq!(s.source.program, "python3");
        assert_eq!(
            s.source.args,
            vec!["-I", "/opt/tasklane/plugins/source-github/source_github.py"]
        );
        assert_eq!(
            s.engine.args,
            vec!["-I", "/opt/tasklane/plugins/engine-claude/engine_claude.py"]
        );
        assert!(s.public_url.is_none());
    }

    #[test]
    fn the_plugin_directory_and_public_url_can_be_set() {
        let vars: HashMap<String, String> = [
            ("TASKLANE_DATABASE_URL", "postgres://x"),
            ("TASKLANE_PLUGIN_DIR", "/p"),
            ("TASKLANE_PUBLIC_URL", "https://t.example.com/"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let s = Settings::from_map(&vars).unwrap();
        assert_eq!(s.source.args[1], "/p/source-github/source_github.py");
        assert_eq!(s.public_url.as_deref(), Some("https://t.example.com"));
    }

    #[test]
    fn the_reviewer_can_have_its_own_engine_with_only_the_variables_it_names() {
        let mut v = base();
        assert!(Settings::from_map(&v).unwrap().reviewer_engine.is_none());
        v.insert(
            "TASKLANE_REVIEWER_ENGINE_CMD".into(),
            "python3 -I /p/engine-cli/engine_cli.py".into(),
        );
        v.insert("TASKLANE_REVIEWER_ENGINE_ENV".into(), "OTHER_KEY".into());
        v.insert("OTHER_KEY".into(), "k".into());
        v.insert("ANTHROPIC_API_KEY".into(), "must-not-pass".into());
        let r = Settings::from_map(&v).unwrap().reviewer_engine.unwrap();
        assert_eq!(r.args, vec!["-I", "/p/engine-cli/engine_cli.py"]);
        assert!(r.env.iter().any(|(k, _)| k == "OTHER_KEY"));
        assert!(
            !r.env.iter().any(|(k, _)| k == "ANTHROPIC_API_KEY"),
            "the main engine's key is not handed to another vendor's engine"
        );
    }

    #[test]
    fn the_names_the_console_answers_to_can_be_listed() {
        let mut v = base();
        assert!(Settings::from_map(&v).unwrap().allowed_hosts.is_none());
        v.insert(
            "TASKLANE_ALLOWED_HOSTS".into(),
            " a.example, b.example ".into(),
        );
        assert_eq!(
            Settings::from_map(&v).unwrap().allowed_hosts.as_deref(),
            Some("a.example, b.example")
        );
    }

    #[test]
    fn missing_and_weak_values_are_clear_errors() {
        let mut v = base();
        v.remove("TASKLANE_DATABASE_URL");
        assert_eq!(
            Settings::from_map(&v).err().unwrap().to_string(),
            "TASKLANE_DATABASE_URL is required"
        );
        let mut v = base();
        v.insert("TASKLANE_ADMIN_TOKEN".into(), "short".into());
        assert!(Settings::from_map(&v)
            .err()
            .unwrap()
            .to_string()
            .contains("at least 24"));
        let mut v = base();
        v.insert("TASKLANE_JWT_SECRETS".into(), "shop:tiny".into());
        assert!(Settings::from_map(&v)
            .err()
            .unwrap()
            .to_string()
            .contains("at least 16"));
        let mut v = base();
        v.insert("TASKLANE_WORKERS".into(), "many".into());
        assert!(Settings::from_map(&v)
            .err()
            .unwrap()
            .to_string()
            .contains("not a valid number"));
    }

    #[test]
    fn the_drain_time_has_a_default_and_is_kept_in_range() {
        let mut v = base();
        assert_eq!(Settings::from_map(&v).unwrap().drain_secs, 120);
        v.insert("TASKLANE_DRAIN_SECS".into(), "1".into());
        assert_eq!(Settings::from_map(&v).unwrap().drain_secs, 5);
        v.insert("TASKLANE_DRAIN_SECS".into(), "999999".into());
        assert_eq!(Settings::from_map(&v).unwrap().drain_secs, 3600);
        v.insert("TASKLANE_DRAIN_SECS".into(), "300".into());
        assert_eq!(Settings::from_map(&v).unwrap().drain_secs, 300);
    }

    #[test]
    fn the_role_defaults_to_all_and_rejects_unknown_names() {
        let mut v = base();
        let s = Settings::from_map(&v).unwrap();
        assert_eq!(s.role, Role::All);
        assert!(!s.bind_set);
        for (name, role) in [
            ("web", Role::Web),
            ("worker", Role::Worker),
            ("all", Role::All),
        ] {
            v.insert("TASKLANE_ROLE".into(), name.into());
            assert_eq!(Settings::from_map(&v).unwrap().role, role);
        }
        assert!(Role::All.runs_jobs() && Role::All.serves_console());
        assert!(!Role::Web.runs_jobs() && Role::Web.serves_console());
        assert!(Role::Worker.runs_jobs() && !Role::Worker.serves_console());
        v.insert("TASKLANE_ROLE".into(), "webb".into());
        assert!(Settings::from_map(&v)
            .err()
            .unwrap()
            .to_string()
            .contains("not one of web, worker, all"));
        v.insert("TASKLANE_ROLE".into(), "worker".into());
        v.insert("TASKLANE_BIND".into(), "0.0.0.0:9000".into());
        assert!(Settings::from_map(&v).unwrap().bind_set);
    }

    #[test]
    fn the_knowledge_gateway_is_off_unless_it_is_set_and_it_must_be_on_this_machine() {
        let mut v = base();
        assert_eq!(Settings::from_map(&v).unwrap().mcp_knowledge_url, None);
        v.insert("TASKLANE_MCP_KNOWLEDGE_URL".into(), "  ".into());
        assert_eq!(Settings::from_map(&v).unwrap().mcp_knowledge_url, None);
        v.insert(
            "TASKLANE_MCP_KNOWLEDGE_URL".into(),
            "http://127.0.0.1:18097/".into(),
        );
        assert_eq!(
            Settings::from_map(&v).unwrap().mcp_knowledge_url.as_deref(),
            Some("http://127.0.0.1:18097")
        );
        for bad in [
            "https://127.0.0.1:18097",
            "http://192.0.2.17:18097",
            "http://gateway.example",
            "127.0.0.1:18097",
        ] {
            v.insert("TASKLANE_MCP_KNOWLEDGE_URL".into(), bad.into());
            let e = Settings::from_map(&v).err().unwrap().to_string();
            assert!(
                e.contains("TASKLANE_MCP_KNOWLEDGE_URL") && e.contains("on this machine"),
                "{bad}: {e}"
            );
        }
    }

    #[test]
    fn the_note_gateway_needs_its_address_and_its_key_file_together() {
        let mut v = base();
        assert!(Settings::from_map(&v).unwrap().mcp_notes.is_none());
        v.insert(
            "TASKLANE_MCP_NOTES_URL".into(),
            "http://127.0.0.1:18098/".into(),
        );
        let e = Settings::from_map(&v).err().unwrap().to_string();
        assert!(
            e.contains("TASKLANE_MCP_NOTES_KEY_FILE") && e.contains("required"),
            "{e}"
        );
        v.insert(
            "TASKLANE_MCP_NOTES_KEY_FILE".into(),
            "/run/secrets/notes-key".into(),
        );
        let n = Settings::from_map(&v).unwrap().mcp_notes.unwrap();
        assert_eq!(n.url, "http://127.0.0.1:18098");
        assert_eq!(
            n.key_file,
            std::path::PathBuf::from("/run/secrets/notes-key")
        );
        v.insert(
            "TASKLANE_MCP_NOTES_URL".into(),
            "http://192.0.2.17:18098".into(),
        );
        let e = Settings::from_map(&v).err().unwrap().to_string();
        assert!(
            e.contains("TASKLANE_MCP_NOTES_URL") && e.contains("on this machine"),
            "{e}"
        );
        v.remove("TASKLANE_MCP_NOTES_URL");
        let e = Settings::from_map(&v).err().unwrap().to_string();
        assert!(
            e.contains("TASKLANE_MCP_NOTES_URL") && e.contains("required"),
            "{e}"
        );
    }

    #[test]
    fn platforms_are_given_the_repositories_their_reports_may_go_to_and_no_others() {
        let mut v = base();
        v.insert(
            "TASKLANE_JWT_SECRETS".into(),
            "webapp:0123456789abcdef, shop:fedcba9876543210, idle:abcdef0123456789".into(),
        );
        // nothing set: no platform may report anywhere
        let s = Settings::from_map(&v).unwrap();
        assert!(s.jwt_repos.is_empty());
        assert_eq!(s.platform_daily_limit, 200);
        v.insert(
            "TASKLANE_JWT_REPOS".into(),
            "webapp=acme/webapp, shop=acme/shop+acme/shop-api+acme/shop".into(),
        );
        let s = Settings::from_map(&v).unwrap();
        assert_eq!(s.jwt_repos["webapp"], vec!["acme/webapp"]);
        assert_eq!(
            s.jwt_repos["shop"],
            vec!["acme/shop", "acme/shop-api"],
            "once each, in the order written"
        );
        assert!(
            !s.jwt_repos.contains_key("idle"),
            "a platform with a secret and no repositories may report nowhere"
        );
        for (text, why) in [
            ("webapp", "expected name="),
            ("ghost=o/r", "no secret"),
            ("webapp=o/r+not a repo", "not a repository"),
            ("webapp=o/../x", "not a repository"),
            ("webapp=o", "not a repository"),
            ("webapp=", "no repository"),
            ("webapp=o/r/extra", "not a repository"),
        ] {
            v.insert("TASKLANE_JWT_REPOS".into(), text.into());
            let e = Settings::from_map(&v).err().unwrap().to_string();
            assert!(e.contains(why), "{text}: {e}");
        }
        v.insert("TASKLANE_JWT_REPOS".into(), "webapp=o/r".into());
        v.insert("TASKLANE_PLATFORM_DAILY_LIMIT".into(), "50".into());
        assert_eq!(Settings::from_map(&v).unwrap().platform_daily_limit, 50);
        v.insert("TASKLANE_PLATFORM_DAILY_LIMIT".into(), "0".into());
        assert_eq!(Settings::from_map(&v).unwrap().platform_daily_limit, 1);
    }

    #[test]
    fn a_platform_name_is_plain_because_it_becomes_part_of_the_reporters_id() {
        for ok in ["webapp", "shop-2", "shop_x", "A"] {
            assert!(platform_name_ok(ok), "{ok}");
        }
        for bad in ["", "a:b", "a b", "a/b", "a@b", "x\n", &"a".repeat(33)] {
            assert!(!platform_name_ok(bad), "{bad:?}");
        }
        let mut v = base();
        v.insert(
            "TASKLANE_JWT_SECRETS".into(),
            "bad name:0123456789abcdef".into(),
        );
        let e = Settings::from_map(&v).err().unwrap().to_string();
        assert!(e.contains("must be 1 to 32"), "{e}");
    }

    #[test]
    fn jwt_secrets_parse_per_platform() {
        let mut v = base();
        v.insert(
            "TASKLANE_JWT_SECRETS".into(),
            "shop:0123456789abcdef, hr:fedcba9876543210".into(),
        );
        let s = Settings::from_map(&v).unwrap();
        assert_eq!(s.jwt_secrets.len(), 2);
        assert_eq!(s.jwt_secrets["hr"], "fedcba9876543210");
    }
}
