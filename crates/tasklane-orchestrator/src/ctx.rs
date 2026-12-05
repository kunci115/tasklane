use std::future::Future;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{json, Value};
use sqlx::{PgPool, Postgres, Transaction};
use tasklane_core::{transition, Actor, Level, State};
use tasklane_queue::{ClaimedJob, Outcome, Queue};

use crate::host::PluginClient;
use crate::steps;
use crate::workspace::Workspaces;
use crate::Error;

pub struct Config {
    /// Worker name written into the lease.
    pub owner: String,
    pub lease_secs: f64,
    /// Timeout for quick plug-in calls (source API, triage, review).
    pub call_timeout: Duration,
    /// Timeout for the development agent run.
    pub dev_timeout: Duration,
    /// Name of the ticket source in the registry (`services.source`), for example `github`.
    pub source_name: String,
    /// Where mirrors and worktrees live.
    pub data_dir: PathBuf,
    /// At most this many development runs at once (admission control).
    pub max_dev_parallel: i64,
    /// Start no new development while this many pull requests are waiting for CI.
    pub max_in_ci: i64,
    /// Start no new development run while the host has less memory than this available (MB; 0 = no check).
    pub min_free_mem_mb: u64,
    /// ... or less free disk than this where mirrors and worktrees live (GB; 0 = no check).
    pub min_free_disk_gb: u64,
    /// Take away the pull request and branch an ended ticket left behind (off: `TASKLANE_CLEANUP=off`).
    pub cleanup_ended: bool,
    /// Watch failed tickets for a fix a person pushed, and put them back to work (off: `TASKLANE_AUTO_RESUME=off`).
    pub watch_failed: bool,
    /// Also ask the model whether a new ticket duplicates a recent one (a person still decides).
    pub duplicate_model: bool,
    /// Seconds between CI checks.
    pub ci_poll_secs: f64,
    /// Give up on CI that stays pending this long.
    pub ci_timeout_secs: i64,
    /// CI failures allowed per ticket before a human takes over.
    pub max_ci_runs: i16,
    /// Development attempts per ticket.
    pub max_dev_attempts: i16,
    /// How many times a reviewer may send one ticket's work back before it can no longer hold it
    /// back for anything but a bug or a security problem.
    pub max_review_rounds: u32,
    /// A diff with more changed lines than this raises the level to at least 2.
    pub max_diff_lines: usize,
    /// A diff larger than this many bytes counts as big too (long lines cannot hide in few lines).
    pub max_diff_bytes: usize,
    /// Treat a pull request with no checks at all as green. Off by default: a PR
    /// whose checks have not registered yet must not be merged on an empty list.
    pub allow_no_checks: bool,
    /// Review twice, with two reviewers that do not see each other: one for the standards of the code, one for
    /// whether the change delivers the ticket and its acceptance criteria.
    pub review_split: bool,
    /// Name who requested and approved a change in its commit trailers and pull request (off: `TASKLANE_ATTRIBUTION=off`).
    pub attribution: bool,
    /// Stop creating tickets from the source while this many triage jobs are already waiting
    /// (a flood of issues cannot queue unlimited model runs). The skipped issues are picked up
    /// again later because the sync cursor does not move past them.
    pub max_pending_triage: i64,
    /// Lifetime of the per-run source tokens.
    pub token_ttl_secs: u64,
    /// Model tokens (in and out) one ticket may use in all its runs before a person must step in.
    pub max_tokens_per_ticket: i64,
    /// Days a ticket may wait for the reporter's answer before it is closed as stale.
    pub stale_needs_info_days: i64,
    /// Days a ticket may wait for an approval before it is closed as stale (never approved by time).
    pub stale_approval_days: i64,
    /// The disk cleaner (docs/design/08-restart-and-disk.md): off unless the daemon turns it on.
    pub gc: crate::gc::GcConfig,
    /// Prepared environments for repositories (`TASKLANE_ENV_NETWORK`, off unless set; docs/design/09).
    pub envs: crate::envs::EnvConfig,
    /// The steward role and the daily operations report (`TASKLANE_STEWARD`, off unless the owner turns it on).
    pub steward: crate::steward::StewardConfig,
    /// Repositories the console leaves out of every count (its `HIDDEN_REPOS`); the daily report leaves them out too.
    pub hidden_repos: Vec<String>,
}

impl Config {
    pub fn new(owner: impl Into<String>, data_dir: PathBuf) -> Self {
        Config {
            owner: owner.into(),
            lease_secs: 60.0,
            call_timeout: Duration::from_secs(120),
            dev_timeout: Duration::from_secs(1800),
            source_name: "github".into(),
            data_dir,
            max_dev_parallel: 1,
            max_in_ci: 5,
            min_free_mem_mb: 0,
            min_free_disk_gb: 0,
            cleanup_ended: true,
            watch_failed: true,
            duplicate_model: false,
            ci_poll_secs: 30.0,
            ci_timeout_secs: 3600,
            max_ci_runs: 2,
            max_dev_attempts: 3,
            max_review_rounds: 2,
            max_diff_lines: 800,
            max_diff_bytes: 200_000,
            allow_no_checks: false,
            review_split: false,
            attribution: true,
            max_pending_triage: 25,
            token_ttl_secs: 3600,
            max_tokens_per_ticket: 3_000_000,
            stale_needs_info_days: 14,
            stale_approval_days: 30,
            gc: crate::gc::GcConfig::default(),
            envs: crate::envs::EnvConfig::default(),
            steward: crate::steward::StewardConfig::default(),
            hidden_repos: vec![],
        }
    }
}

impl Config {
    /// Where the engine writes each run's live log, as an absolute path (the engine ignores a relative one,
    /// and its working directory is not the server's).
    pub fn live_dir(&self) -> String {
        let dir = self.data_dir.join("live");
        std::path::absolute(&dir)
            .unwrap_or(dir)
            .to_string_lossy()
            .into_owned()
    }
}

const MODES: [&str; 3] = ["watch", "triage", "full"];

/// The mode, lowered (never raised) by the repository's `mode_cap`.
fn capped_mode(mode: &str, overrides: &Value) -> String {
    let rank = |m: &str| MODES.iter().position(|x| *x == m);
    match (
        rank(mode),
        overrides
            .get("mode_cap")
            .and_then(Value::as_str)
            .and_then(rank),
    ) {
        (Some(a), Some(b)) if b < a => MODES[b].to_string(),
        _ => mode.to_string(),
    }
}

/// The facts with the repository's own extra protected paths and smaller diff limit added.
fn tighten_facts(facts: Value, overrides: &Value) -> Value {
    let mut f = facts;
    let extra: Vec<Value> = overrides
        .get("protected_paths")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !extra.is_empty() {
        let mut all: Vec<Value> = f
            .get("protected_paths")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        all.extend(extra);
        f["protected_paths"] = Value::Array(all);
    }
    if let Some(n) = overrides.get("max_diff_lines").and_then(Value::as_i64) {
        f["max_diff_lines"] = Value::from(n);
    }
    f
}

pub struct Orchestrator {
    pub(crate) pool: PgPool,
    pub(crate) queue: Queue,
    pub(crate) source: PluginClient,
    pub(crate) engine: PluginClient,
    /// An engine for the reviewer role only. Without one the reviewer uses `engine`.
    pub(crate) reviewer_engine: Option<PluginClient>,
    pub(crate) cfg: Config,
    pub(crate) ws: Workspaces,
    pub(crate) instance: tokio::sync::OnceCell<crate::ownership::Instance>,
    /// The answers of console conversations that are being written (see `converse`).
    pub(crate) asks: crate::converse::Asks,
    /// Shutdown state of this process only (not the owner's `paused` switch, which is in the database).
    drain: Drain,
}

/// What this process is doing about a shutdown: `draining` stops it from claiming jobs and makes
/// `/readyz` answer 503; `interrupt` makes a job still running cancel itself and go back to the queue.
struct Drain {
    draining: std::sync::atomic::AtomicBool,
    interrupt: tokio::sync::watch::Sender<bool>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RunResult {
    /// No runnable job.
    Idle,
    /// The ticket moved to this state and the job is done.
    Moved { ticket_id: i64, to: State },
    /// The job is waiting (for CI or for a free development slot).
    Waiting,
    /// The job was not for a ticket in the expected state; it was closed without changes.
    Skipped,
    /// The plug-in failed; the job went back to the queue.
    Retried,
    /// Attempts are used up; the ticket went to `failed`.
    GaveUp,
    /// Another worker owns the job now; this worker changed nothing.
    LeaseLost,
}

pub(crate) struct Ticket {
    pub id: i64,
    pub state: State,
    pub external_ref: String,
    pub service: String,
    pub level: Option<Level>,
    #[allow(dead_code)]
    pub plan_hash: Option<String>,
    pub ci_runs: i16,
    pub dev_attempts: i16,
    pub head_sha: Option<String>,
    pub branch: Option<String>,
    pub pr_ref: Option<String>,
    pub last_error: Option<String>,
    pub facts: Value,
    pub agent_profile: Value,
    /// `watch`, `triage` or `full` (how far the system may go in this repo), already lowered by
    /// the repository's own `mode_cap`.
    pub mode: String,
    /// From `.tasklane.yml` in the repository; it can only tighten (see the source plug-in).
    pub overrides: Value,
    /// Fixed when development starts (see `base_branch`).
    pub stored_base: Option<String>,
}

impl Ticket {
    /// Whether this ticket runs with no person asked: the repository is in `full` mode, does not
    /// say `always_ask` and has not chosen to be asked about risk. Then the risk level, the author, protected paths, the size of the diff and
    /// the reviewer's doubts are recorded but never hold the ticket back; only a failure does.
    pub fn unattended(&self) -> bool {
        self.mode == "full"
            && self.overrides.get("always_ask").and_then(Value::as_bool) != Some(true)
            && !self.asks_on_risk()
    }

    /// The repository chose to be asked about risky tickets even in `full` mode (the careful setting
    /// in its Settings): a high level, a stranger as the author, a protected path, a big diff or a
    /// doubtful reviewer then wait for a person.
    pub fn asks_on_risk(&self) -> bool {
        self.agent_profile
            .get("ask_on_risk")
            .and_then(Value::as_bool)
            == Some(true)
    }

    /// Where pull requests go: the branch set for this repository in the console, else its default branch.
    pub fn base_branch(&self) -> String {
        if let Some(b) = self.stored_base.as_deref().filter(|b| !b.is_empty()) {
            return b.to_string();
        }
        self.wanted_base()
    }
    pub fn default_branch(&self) -> String {
        self.facts
            .get("default_branch")
            .and_then(Value::as_str)
            .unwrap_or("main")
            .to_string()
    }
    /// The branch this repository wants pull requests on now, whatever this ticket started with.
    pub fn wanted_base(&self) -> String {
        crate::branch::wanted_base(&self.agent_profile, &self.facts)
    }
}

/// Hidden marker on every comment tasklane posts, so its own comments are never mistaken for a person's reply.
pub const MARKER: &str = "<!-- tasklane -->";

pub(crate) type Tx = Transaction<'static, Postgres>;

pub(crate) const KINDS: [&str; 7] = ["triage", "develop", "pr", "ci", "review", "merge", "gc"];

impl Orchestrator {
    pub fn new(
        pool: PgPool,
        queue: Queue,
        source: PluginClient,
        engine: PluginClient,
        cfg: Config,
    ) -> Self {
        let ws = Workspaces::new(cfg.data_dir.clone());
        Orchestrator {
            pool,
            queue,
            source,
            engine,
            reviewer_engine: None,
            cfg,
            ws,
            instance: tokio::sync::OnceCell::new(),
            asks: crate::converse::Asks::default(),
            drain: Drain {
                draining: std::sync::atomic::AtomicBool::new(false),
                interrupt: tokio::sync::watch::channel(false).0,
            },
        }
    }

    /// Let another agent engine do the reviewing. The reviewer then answers from a different model than the
    /// developer, which rarely misses the same things. Every other role stays on the main engine.
    pub fn set_reviewer_engine(&mut self, engine: Option<PluginClient>) {
        self.reviewer_engine = engine;
    }

    /// The engine the reviewer role runs on.
    pub(crate) fn review_engine(&self) -> &PluginClient {
        self.reviewer_engine.as_ref().unwrap_or(&self.engine)
    }

    /// Stop claiming new jobs. Jobs already running go on. `/readyz` reports "draining".
    pub fn begin_drain(&self) {
        self.drain
            .draining
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn is_draining(&self) -> bool {
        self.drain
            .draining
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Cancel every job still running in this process: each is handed back to the queue with
    /// `defer` (the claim is not counted as an attempt) and its engine run is stopped.
    pub fn interrupt_running(&self) {
        self.drain.interrupt.send_replace(true);
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub fn queue(&self) -> &Queue {
        &self.queue
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// Start the ticket-source plug-in again with new settings.
    pub async fn reconfigure_source(&self, spec: crate::host::PluginSpec) -> Result<(), Error> {
        Ok(self.source.reconfigure(spec).await?)
    }

    /// Start the agent-engine plug-in again with new settings.
    pub async fn reconfigure_engine(&self, spec: crate::host::PluginSpec) -> Result<(), Error> {
        Ok(self.engine.reconfigure(spec).await?)
    }

    /// Call an operation on the ticket-source plug-in.
    pub async fn source_call(&self, op: &str, params: Value) -> Result<Value, Error> {
        Ok(self.source.call(op, params, self.cfg.call_timeout).await?)
    }

    /// A short call to the engine (for the setup page's checks).
    pub async fn engine_call_with(
        &self,
        op: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, Error> {
        Ok(self.engine.call(op, params, timeout).await?)
    }

    /// A call to the source with its own timeout.
    pub async fn source_call_with(
        &self,
        op: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, Error> {
        Ok(self.source.call(op, params, timeout).await?)
    }

    /// Call an operation on the agent-engine plug-in with the long (development) timeout.
    pub async fn engine_call(&self, op: &str, params: Value) -> Result<Value, Error> {
        Ok(self.engine.call(op, params, self.cfg.dev_timeout).await?)
    }

    /// The global kill switch: while paused, no job is claimed.
    pub async fn is_paused(&self) -> Result<bool, Error> {
        let v: Option<String> =
            sqlx::query_scalar("SELECT value FROM sync_state WHERE key = 'paused'")
                .fetch_optional(&self.pool)
                .await?;
        Ok(v.as_deref() == Some("1"))
    }

    pub async fn set_paused(&self, paused: bool) -> Result<(), Error> {
        sqlx::query("INSERT INTO sync_state (key, value) VALUES ('paused', $1) ON CONFLICT (key) DO UPDATE SET value = $1, updated_at = now()")
            .bind(if paused { "1" } else { "0" })
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Claim and run at most one job.
    pub async fn run_one(&self) -> Result<RunResult, Error> {
        if self.is_draining() || self.is_paused().await? {
            return Ok(RunResult::Idle);
        }
        let Some(job) = self
            .queue
            .claim(&self.cfg.owner, self.cfg.lease_secs, &KINDS)
            .await?
        else {
            return Ok(RunResult::Idle);
        };
        // A repository switched to `watch` stops all activity, including tickets already in flight.
        let mode: Option<String> = sqlx::query_scalar(
            "SELECT CASE WHEN s.overrides->>'mode_cap' = 'watch' THEN 'watch' ELSE s.mode END FROM tickets t JOIN services s ON s.id = t.service_id WHERE t.id = $1",
        )
        .bind(job.ticket_id)
        .fetch_optional(&self.pool)
        .await?;
        if mode.as_deref() == Some("watch") {
            self.queue.defer(&job, 120.0).await?;
            return Ok(RunResult::Waiting);
        }
        // Another install owns this repository: hold the work, do not touch the repository.
        let theirs: Option<String> = sqlx::query_scalar(
            "SELECT s.owner_state FROM tickets t JOIN services s ON s.id = t.service_id WHERE t.id = $1 AND s.owner_state = 'foreign'",
        )
        .bind(job.ticket_id)
        .fetch_optional(&self.pool)
        .await?;
        if theirs.is_some() {
            self.queue.defer(&job, 300.0).await?;
            return Ok(RunResult::Waiting);
        }
        let work = async {
            match job.kind.as_str() {
                "triage" => steps::triage::run(self, &job).await,
                "develop" => steps::develop::run(self, &job).await,
                "pr" => steps::pr::run(self, &job).await,
                "ci" => steps::ci::run(self, &job).await,
                "review" => steps::review::run(self, &job).await,
                "merge" => steps::merge::run(self, &job).await,
                "gc" => self.gc_job(&job).await,
                other => Err(Error::Fatal(format!("unknown job kind {other}"))),
            }
        };
        match self.hold_lease(&job, work).await {
            Err(Error::Queue(tasklane_queue::Error::LeaseLost)) => Ok(RunResult::LeaseLost),
            Err(Error::WrongState { .. }) => {
                self.finish_job_quietly(&job).await?;
                Ok(RunResult::Skipped)
            }
            Err(Error::Fatal(msg)) => self.fail_ticket(&job, &msg, true).await,
            // Every model account is used up: wait for the first one to come back. This costs no attempt
            // (a limit that lasts hours must not fail the ticket), and the plug-in's own estimate decides how long.
            Err(Error::Plugin(crate::host::CallError::Plugin(e)))
                if e.kind == tasklane_plugin::ErrorKind::RateLimited =>
            {
                let wait = e.retry_after_secs.unwrap_or(900).clamp(60, 3600);
                eprintln!(
                    "job {} ({}): model accounts used up, waiting {wait}s",
                    job.id, job.kind
                );
                match self.queue.defer(&job, wait as f64).await {
                    Ok(()) => Ok(RunResult::Waiting),
                    Err(tasklane_queue::Error::LeaseLost) => Ok(RunResult::LeaseLost),
                    Err(e) => Err(e.into()),
                }
            }
            // The drain time ran out: stop the engine run and give the job back. The fence and the
            // owner are checked by `defer`, so a job whose lease was lost meanwhile is left alone.
            Err(Error::Interrupted) => {
                let _ =
                    tokio::time::timeout(Duration::from_secs(10), self.stop_running(job.ticket_id))
                        .await;
                eprintln!(
                    "job {} ({}): given back to the queue, the daemon is shutting down",
                    job.id, job.kind
                );
                match self.queue.defer(&job, 0.0).await {
                    Ok(()) => Ok(RunResult::Waiting),
                    Err(tasklane_queue::Error::LeaseLost) => Ok(RunResult::LeaseLost),
                    Err(e) => Err(e.into()),
                }
            }
            // A person stopped the run to start it again with a message: back to the queue at once,
            // and the attempt does not count.
            Err(Error::Plugin(crate::host::CallError::Plugin(e)))
                if e.message == "cancelled by a person" =>
            {
                match self.queue.defer(&job, 0.0).await {
                    Ok(()) => Ok(RunResult::Waiting),
                    Err(tasklane_queue::Error::LeaseLost) => Ok(RunResult::LeaseLost),
                    Err(e) => Err(e.into()),
                }
            }
            Err(e @ (Error::Plugin(_) | Error::BadOutput(_) | Error::Git(_))) => {
                eprintln!("job {} ({}): {e}", job.id, job.kind);
                match self.queue.fail(&job).await {
                    Ok(Outcome::Requeued) => Ok(RunResult::Retried),
                    Ok(Outcome::Failed) => self.fail_ticket(&job, &e.to_string(), false).await,
                    Err(tasklane_queue::Error::LeaseLost) => Ok(RunResult::LeaseLost),
                    Err(e) => Err(e.into()),
                }
            }
            other => other,
        }
    }

    /// Keep the lease alive while `work` runs; give up if it is lost.
    async fn hold_lease<T>(
        &self,
        job: &ClaimedJob,
        work: impl Future<Output = Result<T, Error>>,
    ) -> Result<T, Error> {
        let mut tick = tokio::time::interval(Duration::from_secs_f64(self.cfg.lease_secs / 3.0));
        tick.tick().await; // the first tick is immediate
        tokio::pin!(work);
        let mut interrupt = self.drain.interrupt.subscribe();
        loop {
            tokio::select! {
                r = &mut work => return r,
                _ = tick.tick() => self.queue.heartbeat(job, self.cfg.lease_secs).await?,
                _ = async { let _ = interrupt.wait_for(|stop| *stop).await; } => return Err(Error::Interrupted),
            }
        }
    }

    /// Refuse another model run on a ticket that used up its token budget.
    pub async fn check_budget(&self, ticket_id: i64) -> Result<(), Error> {
        let used: i64 =
            sqlx::query_scalar("SELECT tokens_used - tokens_base FROM tickets WHERE id = $1")
                .bind(ticket_id)
                .fetch_one(&self.pool)
                .await?;
        if used >= self.cfg.max_tokens_per_ticket {
            return Err(Error::Fatal(format!(
                "the ticket used {used} model tokens (cached input counted at its price), over its budget of {}. Trying it again gives it a fresh budget",
                self.cfg.max_tokens_per_ticket
            )));
        }
        Ok(())
    }

    /// Record one finished engine run (`runs` table) and add its tokens to the ticket's total.
    pub(crate) async fn record_run(
        &self,
        job: &ClaimedJob,
        actor: &str,
        out: &Value,
    ) -> Result<(), Error> {
        let usage = out.get("usage").cloned().unwrap_or_else(|| json!({}));
        let secs = usage
            .get("secs")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            .max(0.0);
        sqlx::query(
            "INSERT INTO runs (job_id, actor, engine, started_at, ended_at, outcome, usage)
             VALUES ($1, $2, 'engine', now() - make_interval(secs => $3), now(), 'ok', $4)",
        )
        .bind(job.id)
        .bind(actor)
        .bind(secs)
        .bind(usage)
        .execute(&self.pool)
        .await?;
        self.count_tool_calls(out).await;
        self.charge(job.ticket_id, out).await
    }

    /// Add the tokens an engine run reported to the ticket's total.
    pub async fn charge(&self, ticket_id: i64, out: &Value) -> Result<(), Error> {
        let n = |k: &str| {
            out.pointer(&format!("/usage/{k}"))
                .and_then(Value::as_i64)
                .unwrap_or(0)
        };
        // the cost-weighted count when the engine gives one (cached input is cheap), else the raw tokens
        let used = match n("tokens_weighted") {
            w if w > 0 => w,
            _ => n("tokens_in").saturating_add(n("tokens_out")),
        };
        if used > 0 {
            sqlx::query("UPDATE tickets SET tokens_used = tokens_used + $2 WHERE id = $1")
                .bind(ticket_id)
                .bind(used)
                .execute(&self.pool)
                .await?;
        }
        Ok(())
    }

    /// Read the repository's `.tasklane.yml` (once per triage and per development run) and keep
    /// what it says. Only known keys within their limits are kept, whatever the plug-in returned,
    /// and a failure leaves the last known overrides in place.
    pub(crate) async fn refresh_overrides(&self, service: &str) {
        let Ok(r) = self
            .source
            .call(
                "read_overrides",
                json!({"service": service}),
                self.cfg.call_timeout,
            )
            .await
        else {
            return;
        };
        let got = r.get("overrides").cloned().unwrap_or(Value::Null);
        let mut keep = serde_json::Map::new();
        if let Some(a) = got.get("protected_paths").and_then(Value::as_array) {
            let paths: Vec<Value> = a
                .iter()
                .filter_map(Value::as_str)
                .filter(|p| !p.is_empty() && p.len() <= 200 && !p.contains('\0'))
                .take(50)
                .map(|p| Value::String(p.trim_start_matches('/').to_string()))
                .collect();
            if !paths.is_empty() {
                keep.insert("protected_paths".into(), Value::Array(paths));
            }
        }
        if let Some(n) = got.get("max_diff_lines").and_then(Value::as_i64) {
            if (10..=100_000).contains(&n) {
                keep.insert("max_diff_lines".into(), Value::from(n));
            }
        }
        if let Some(m) = got.get("mode_cap").and_then(Value::as_str) {
            if MODES.contains(&m) {
                keep.insert("mode_cap".into(), Value::String(m.to_string()));
            }
        }
        if got.get("always_ask").and_then(Value::as_bool) == Some(true) {
            keep.insert("always_ask".into(), Value::Bool(true));
        }
        let _ = sqlx::query(
            "UPDATE services SET overrides = $3 WHERE source = $1 AND external_id = $2",
        )
        .bind(&self.cfg.source_name)
        .bind(service)
        .bind(Value::Object(keep))
        .execute(&self.pool)
        .await;
    }

    /// `load_ticket` after refreshing the repository's overrides.
    pub(crate) async fn load_ticket_fresh(&self, ticket_id: i64) -> Result<Ticket, Error> {
        let t = self.load_ticket(ticket_id).await?;
        self.refresh_overrides(&t.service).await;
        self.load_ticket(ticket_id).await
    }

    pub(crate) async fn load_ticket(&self, ticket_id: i64) -> Result<Ticket, Error> {
        #[allow(clippy::type_complexity)]
        let r: (String, String, String, Option<i16>, Option<String>, i16, i16, Option<String>, Option<String>, Option<String>, Option<String>, Value, Value, String, Value, Option<String>) =
            sqlx::query_as(
                "SELECT t.state, t.external_ref, s.external_id, t.level, t.plan_hash, t.ci_runs, t.dev_attempts,
                        t.head_sha, t.branch, t.pr_ref, t.last_error, s.facts, s.agent_profile, s.mode, s.overrides, t.base_branch
                 FROM tickets t JOIN services s ON s.id = t.service_id WHERE t.id = $1",
            )
            .bind(ticket_id)
            .fetch_one(&self.pool)
            .await?;
        let state = State::parse(&r.0).ok_or_else(|| Error::UnknownState(r.0.clone()))?;
        let level =
            r.3.and_then(|l| u8::try_from(l).ok())
                .and_then(|l| Level::try_from(l).ok());
        Ok(Ticket {
            id: ticket_id,
            state,
            external_ref: r.1,
            service: r.2,
            level,
            plan_hash: r.4,
            ci_runs: r.5,
            dev_attempts: r.6,
            head_sha: r.7,
            branch: r.8,
            pr_ref: r.9,
            last_error: r.10,
            facts: tighten_facts(r.11, &r.14),
            agent_profile: r.12,
            mode: capped_mode(&r.13, &r.14),
            overrides: r.14,
            stored_base: r.15,
        })
    }

    /// Begin a transaction that holds the job row; fails with `LeaseLost` if
    /// the lease or fence no longer matches.
    pub(crate) async fn begin(&self, job: &ClaimedJob) -> Result<Tx, Error> {
        let mut tx = self.pool.begin().await?;
        let held: Option<(i64,)> = sqlx::query_as(
            "SELECT id FROM jobs WHERE id = $1 AND fence = $2 AND lease_owner = $3 AND status = 'running' FOR UPDATE",
        )
        .bind(job.id)
        .bind(job.fence)
        .bind(job.owner())
        .fetch_optional(&mut *tx)
        .await?;
        if held.is_none() {
            return Err(tasklane_queue::Error::LeaseLost.into());
        }
        Ok(tx)
    }

    /// Move a ticket if (and only if) the state machine allows it.
    pub(crate) async fn set_state(
        &self,
        tx: &mut Tx,
        ticket_id: i64,
        from: State,
        to: State,
        actor: Actor,
    ) -> Result<(), Error> {
        transition(from, to, actor)?;
        let r = sqlx::query(
            "UPDATE tickets SET state = $3, updated_at = now() WHERE id = $1 AND state = $2",
        )
        .bind(ticket_id)
        .bind(from.as_str())
        .bind(to.as_str())
        .execute(&mut **tx)
        .await?;
        if r.rows_affected() != 1 {
            return Err(Error::WrongState {
                ticket_id,
                found: from,
                wanted: "the state this step started from",
            });
        }
        Ok(())
    }

    /// Close tickets that waited too long for a person. A timer may only close a ticket as
    /// *not done*; it never approves anything. Returns how many were closed.
    pub async fn close_stale(&self) -> Result<usize, Error> {
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT id, state FROM tickets
             WHERE (state = 'needs_info' AND updated_at < now() - make_interval(days => $1::int))
                OR (state = 'awaiting_approval' AND updated_at < now() - make_interval(days => $2::int))",
        )
        .bind(self.cfg.stale_needs_info_days as i32)
        .bind(self.cfg.stale_approval_days as i32)
        .fetch_all(&self.pool)
        .await?;
        let mut closed = 0;
        for (id, state) in rows {
            let Some(from) = State::parse(&state) else {
                continue;
            };
            let mut tx = self.pool.begin().await?;
            match self
                .set_state(&mut tx, id, from, State::ClosedStale, Actor::Timer)
                .await
            {
                Ok(()) => {}
                Err(Error::WrongState { .. }) => continue,
                Err(e) => return Err(e),
            }
            self.audit(&mut tx, id, "ticket.closed_stale", json!({"from": state}))
                .await?;
            tx.commit().await?;
            closed += 1;
            if let Ok(t) = self.load_ticket(id).await {
                self.say(
                    &t,
                    "tasklane closed this ticket because nobody answered in time. Nothing was changed. Reopen the issue or comment to start again.",
                )
                .await;
            }
        }
        Ok(closed)
    }

    pub(crate) async fn audit(
        &self,
        tx: &mut Tx,
        ticket_id: i64,
        action: &str,
        detail: Value,
    ) -> Result<(), Error> {
        sqlx::query("INSERT INTO audit_events (actor, action, ticket_id, detail) VALUES ('orchestrator', $1, $2, $3)")
            .bind(action)
            .bind(ticket_id)
            .bind(detail)
            .execute(&mut **tx)
            .await?;
        Ok(())
    }

    pub(crate) async fn enqueue(
        &self,
        tx: &mut Tx,
        ticket_id: i64,
        kind: &str,
        delay_secs: f64,
    ) -> Result<(), Error> {
        sqlx::query("INSERT INTO jobs (ticket_id, kind, run_after) VALUES ($1, $2, now() + make_interval(secs => $3))")
            .bind(ticket_id)
            .bind(kind)
            .bind(delay_secs)
            .execute(&mut **tx)
            .await?;
        Ok(())
    }

    pub(crate) async fn finish_job(&self, tx: &mut Tx, job: &ClaimedJob) -> Result<(), Error> {
        sqlx::query(
            "UPDATE jobs SET status = 'done', lease_owner = NULL, lease_until = NULL WHERE id = $1",
        )
        .bind(job.id)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    async fn finish_job_quietly(&self, job: &ClaimedJob) -> Result<(), Error> {
        match self.queue.complete(job).await {
            Ok(()) | Err(tasklane_queue::Error::LeaseLost) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// The job ran out of attempts or hit a dead end: the ticket goes to `failed`
    /// with the reason, and a person is told on the ticket.
    /// `job_held` is true when the job is still running under this worker's lease
    /// (a dead end); false when the queue already marked it failed (attempts used up).
    async fn fail_ticket(
        &self,
        job: &ClaimedJob,
        reason: &str,
        job_held: bool,
    ) -> Result<RunResult, Error> {
        let mut tx = if job_held {
            match self.begin(job).await {
                Ok(tx) => tx,
                Err(Error::Queue(tasklane_queue::Error::LeaseLost)) => {
                    return Ok(RunResult::LeaseLost)
                }
                Err(e) => return Err(e),
            }
        } else {
            self.pool.begin().await?
        };
        let t = self.load_ticket(job.ticket_id).await?;
        if t.state.is_terminal() || t.state == State::Failed {
            if job_held {
                self.finish_job(&mut tx, job).await?;
            }
            tx.commit().await?;
            return Ok(RunResult::Skipped);
        }
        match self
            .set_state(&mut tx, t.id, t.state, State::Failed, Actor::Orchestrator)
            .await
        {
            Ok(()) => {}
            Err(Error::WrongState { .. }) => {
                if job_held {
                    self.finish_job(&mut tx, job).await?;
                }
                tx.commit().await?;
                return Ok(RunResult::Skipped);
            }
            Err(e) => return Err(e),
        }
        sqlx::query("UPDATE tickets SET last_error = $2 WHERE id = $1")
            .bind(t.id)
            .bind(reason)
            .execute(&mut *tx)
            .await?;
        self.audit(
            &mut tx,
            t.id,
            "ticket.failed",
            json!({"from": t.state.as_str(), "job": job.kind, "reason": reason}),
        )
        .await?;
        if job_held {
            // mark the job failed (not done) so the console can show it
            sqlx::query("UPDATE jobs SET status = 'failed', lease_owner = NULL, lease_until = NULL WHERE id = $1")
                .bind(job.id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        // The issue may be public: the reason (git output, agent text, paths) stays in the console.
        self.say(
            &t,
            if reason.starts_with(crate::NOTHING_TO_CHANGE) {
                "tasklane looked at the repository and found nothing to change here; the work may already be done. A person decides whether to close this issue or ask again."
            } else {
                "tasklane stopped on this ticket and needs a person. The details are in the console."
            },
        )
        .await;
        Ok(RunResult::GaveUp)
    }

    /// Fail a ticket whose last job was given up by the reaper (the worker kept dying).
    pub async fn fail_orphaned(
        &self,
        job_id: i64,
        ticket_id: i64,
        reason: &str,
    ) -> Result<(), Error> {
        let t = self.load_ticket(ticket_id).await?;
        if t.state.is_terminal() || t.state == State::Failed {
            return Ok(());
        }
        let mut tx = self.pool.begin().await?;
        if self
            .set_state(&mut tx, t.id, t.state, State::Failed, Actor::Orchestrator)
            .await
            .is_err()
        {
            return Ok(());
        }
        sqlx::query("UPDATE tickets SET last_error = $2 WHERE id = $1")
            .bind(t.id)
            .bind(reason)
            .execute(&mut *tx)
            .await?;
        self.audit(
            &mut tx,
            t.id,
            "ticket.failed",
            json!({"from": t.state.as_str(), "job": job_id, "reason": reason}),
        )
        .await?;
        tx.commit().await?;
        self.say(
            &t,
            "tasklane stopped on this ticket and needs a person. The details are in the console.",
        )
        .await;
        Ok(())
    }

    /// What the two plug-ins say about themselves (`None` if one does not answer in time).
    pub async fn describe_plugins(&self) -> (Option<Value>, Option<Value>) {
        let t = Duration::from_secs(5);
        let src = self.source.call("describe", json!({}), t).await.ok();
        let eng = self.engine.call("describe", json!({}), t).await.ok();
        (src, eng)
    }

    /// Is the ticket source set up? (Plug-ins that do not say are assumed to be.)
    pub async fn source_configured(&self) -> bool {
        match self
            .source
            .call("describe", json!({}), Duration::from_secs(5))
            .await
        {
            Ok(v) => v.get("configured").and_then(Value::as_bool).unwrap_or(true),
            Err(_) => false,
        }
    }

    /// Both plug-ins answer? Any reply counts (even "unknown operation"); silence or a dead process does not.
    pub async fn plugins_ready(&self) -> bool {
        use crate::host::CallError;
        let t = Duration::from_secs(5);
        let alive = |r: Result<Value, CallError>| {
            !matches!(
                r,
                Err(CallError::Timeout) | Err(CallError::Closed) | Err(CallError::Io(_))
            )
        };
        let reviewer_alive = match &self.reviewer_engine {
            Some(r) => alive(r.call("describe", json!({}), t).await),
            None => true,
        };
        alive(self.source.call("describe", json!({}), t).await)
            && alive(self.engine.call("describe", json!({}), t).await)
            && reviewer_alive
    }

    /// Remove checkouts left behind by crashed runs.
    pub async fn sweep_workspaces(&self) {
        self.ws.sweep(Duration::from_secs(3600)).await;
        // sandbox containers a crashed daemon left running (the engine only touches its own names)
        let longest = self.cfg.dev_timeout.as_secs() + 600;
        let _ = self
            .engine
            .call(
                "sweep",
                json!({"older_than_secs": longest}),
                Duration::from_secs(60),
            )
            .await;
        if let Some(r) = &self.reviewer_engine {
            let _ = r
                .call(
                    "sweep",
                    json!({"older_than_secs": longest}),
                    Duration::from_secs(60),
                )
                .await;
        }
    }

    /// Old bookkeeping rows: finished jobs, audit events, console sessions, chat hints.
    pub async fn prune_old_rows(&self, retention_days: i64) -> Result<(), Error> {
        sqlx::query("DELETE FROM audit_events WHERE at < now() - make_interval(days => $1::int)")
            .bind(retention_days)
            .execute(&self.pool)
            .await?;
        sqlx::query("DELETE FROM jobs WHERE status IN ('done','failed') AND created_at < now() - interval '30 days'").execute(&self.pool).await?;
        sqlx::query("DELETE FROM console_sessions WHERE expires_at < now()")
            .execute(&self.pool)
            .await?;
        sqlx::query("DELETE FROM sync_state WHERE key LIKE 'chat_hint:%' AND updated_at < now() - interval '7 days'").execute(&self.pool).await?;
        Ok(())
    }

    /// Post a short status on the ticket. Never fails the step.
    /// Write a status line on a ticket, by its id (used by the console after a person decides).
    pub async fn say_on(&self, ticket_id: i64, text: &str) {
        if let Ok(t) = self.load_ticket(ticket_id).await {
            self.say(&t, text).await;
        }
    }

    /// The repository's agent profile with its recorded notes added to the instructions.
    pub(crate) async fn profile_for(&self, t: &Ticket) -> Value {
        crate::memory::with_notes(
            &self.pool,
            &self.cfg.source_name,
            &t.service,
            &t.agent_profile,
        )
        .await
        .unwrap_or_else(|_| t.agent_profile.clone())
    }

    pub(crate) async fn say(&self, t: &Ticket, text: &str) {
        let r = self
            .source
            .call(
                "comment",
                json!({"service": t.service, "ref": t.external_ref, "body": text}),
                self.cfg.call_timeout,
            )
            .await;
        if let Err(e) = r {
            eprintln!("ticket {}: could not post status: {e}", t.id);
        }
    }

    pub(crate) async fn run_token(
        &self,
        t: &Ticket,
        permissions: &[&str],
    ) -> Result<String, Error> {
        let r = self
            .source
            .call(
                "mint_run_token",
                json!({"service": t.service, "permissions": permissions, "ttl_secs": self.cfg.token_ttl_secs}),
                self.cfg.call_timeout,
            )
            .await?;
        r.get("token")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| Error::BadOutput("mint_run_token without token".into()))
    }

    pub(crate) async fn repo_url(&self, t: &Ticket, token: Option<&str>) -> Result<String, Error> {
        let r = self
            .source
            .call(
                "repo_url",
                json!({"service": t.service, "token": token}),
                self.cfg.call_timeout,
            )
            .await?;
        r.get("url")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| Error::BadOutput("repo_url without url".into()))
    }

    pub(crate) async fn item(&self, t: &Ticket) -> Result<Value, Error> {
        let item = self
            .source
            .call(
                "get_item",
                json!({"service": t.service, "ref": t.external_ref}),
                self.cfg.call_timeout,
            )
            .await?;
        // tickets made by the sync start without a title; the source has it
        if let Some(title) = item.get("title").and_then(Value::as_str) {
            let _ = sqlx::query(
                "UPDATE tickets SET title = left($2, 300) WHERE id = $1 AND coalesce(title, '') = ''",
            )
            .bind(t.id)
            .bind(title)
            .execute(&self.pool)
            .await;
        }
        Ok(item)
    }
}
