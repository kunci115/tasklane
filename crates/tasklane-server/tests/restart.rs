//! Shutdown and restart behaviour against a real Postgres and the fake plug-in:
//! draining, handing a job back at the deadline (docs/design/08-restart-and-disk.md).

use std::str::FromStr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{ConnectOptions, PgPool};
use tasklane_orchestrator::host::{PluginClient, PluginSpec};
use tasklane_orchestrator::{Config, Orchestrator, RunResult};
use tasklane_queue::Queue;
use tasklane_server::config::Role;
use tasklane_server::leader::{Leadership, Timing, LEADER_KEY};
use tasklane_server::runtime;
use tokio::sync::watch;

static COUNTER: AtomicU32 = AtomicU32::new(0);
const FAKE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../tasklane-orchestrator/tests/fixtures/fake_plugin.py"
);

struct Db {
    pool: PgPool,
    /// Connection URL of this test's own database.
    url: String,
    dir: tempfile::TempDir,
}

async fn db() -> Option<Db> {
    let Ok(url) = std::env::var("TASKLANE_TEST_DATABASE_URL") else {
        if std::env::var("TASKLANE_REQUIRE_DB").as_deref() == Ok("1") {
            panic!("TASKLANE_REQUIRE_DB=1 but TASKLANE_TEST_DATABASE_URL is not set");
        }
        eprintln!("skipped: TASKLANE_TEST_DATABASE_URL not set");
        return None;
    };
    // the name carries the pid so a later run can drop the databases of dead runs
    let name = format!(
        "tl_restart_{}_{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    );
    let opts = PgConnectOptions::from_str(&url)
        .unwrap()
        .log_statements(log::LevelFilter::Off);
    let mut admin = opts.connect().await.unwrap();
    drop_dead_test_databases(&mut admin).await;
    sqlx::query(&format!("CREATE DATABASE \"{name}\""))
        .execute(&mut admin)
        .await
        .unwrap();
    let opts = opts.database(&name);
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect_with(opts.clone())
        .await
        .unwrap();
    tasklane_orchestrator::migrate(&pool).await.unwrap();
    sqlx::query("INSERT INTO services (kind, source, external_id, mode, facts) VALUES ('repo','test','org/repo','triage','{}')")
        .execute(&pool)
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("state")).unwrap();
    std::fs::create_dir_all(dir.path().join("data")).unwrap();
    Some(Db {
        pool,
        url: format!(
            "{}/{name}",
            url.rsplit_once('/').map(|(a, _)| a).unwrap_or(&url)
        ),
        dir,
    })
}

async fn drop_dead_test_databases(admin: &mut sqlx::PgConnection) {
    let names: Vec<String> =
        sqlx::query_scalar("SELECT datname FROM pg_database WHERE datname LIKE 'tl\\_%'")
            .fetch_all(&mut *admin)
            .await
            .unwrap_or_default();
    for n in names {
        let pid = n.split('_').nth(2).and_then(|p| p.parse::<u32>().ok());
        if let Some(pid) = pid {
            if !std::path::Path::new(&format!("/proc/{pid}")).exists() {
                let _ = sqlx::query(&format!("DROP DATABASE IF EXISTS \"{n}\" WITH (FORCE)"))
                    .execute(&mut *admin)
                    .await;
            }
        }
    }
}

impl Db {
    fn spec(&self) -> PluginSpec {
        self.spec_in("state", &[])
    }

    /// The fake plug-in with its own state directory (so two daemons' calls can be told apart).
    fn spec_in(&self, state: &str, extra: &[(&str, &str)]) -> PluginSpec {
        let state_dir = self.dir.path().join(state);
        std::fs::create_dir_all(&state_dir).unwrap();
        let mut env = vec![
            ("PATH".to_string(), std::env::var("PATH").unwrap()),
            ("FAKE_STATE_DIR".into(), state_dir.display().to_string()),
            (
                "FAKE_REMOTE_ROOT".into(),
                self.dir.path().display().to_string(),
            ),
        ];
        env.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        PluginSpec {
            program: "python3".into(),
            args: vec!["-I".into(), FAKE.into()],
            env,
        }
    }

    /// A daemon whose source plug-in logs every call it gets into `<state>/ops.log`.
    fn orch_logging(&self, owner: &str, state: &str) -> Arc<Orchestrator> {
        let spec = self.spec_in(state, &[("FAKE_LOG_OPS", "1"), ("GITHUB_APP_ID", "1")]);
        let mut cfg = Config::new(owner, self.dir.path().join("data"));
        cfg.source_name = "test".into();
        cfg.call_timeout = Duration::from_secs(10);
        Arc::new(Orchestrator::new(
            self.pool.clone(),
            Queue::new(self.pool.clone(), 3),
            PluginClient::spawn(&spec).unwrap(),
            PluginClient::spawn(&self.spec()).unwrap(),
            cfg,
        ))
    }

    /// A daemon that makes the daily report (steward on, an operations repository, any hour will do); its source
    /// plug-in logs every call into `<state>/ops.log`.
    fn orch_reporting(&self, owner: &str, state: &str) -> Arc<Orchestrator> {
        let spec = self.spec_in(state, &[("FAKE_LOG_OPS", "1")]);
        let mut cfg = Config::new(owner, self.dir.path().join("data"));
        cfg.source_name = "test".into();
        cfg.call_timeout = Duration::from_secs(10);
        cfg.gc.ops_repo = Some("org/ops".into());
        cfg.steward.on = true;
        cfg.steward.report_hour = 0;
        Arc::new(Orchestrator::new(
            self.pool.clone(),
            Queue::new(self.pool.clone(), 3),
            PluginClient::spawn(&spec).unwrap(),
            PluginClient::spawn(&self.spec()).unwrap(),
            cfg,
        ))
    }

    /// How many times the source plug-in of the daemon with this state directory was asked for `op`.
    fn calls(&self, state: &str, op: &str) -> usize {
        std::fs::read_to_string(self.dir.path().join(state).join("ops.log"))
            .unwrap_or_default()
            .lines()
            .filter(|l| *l == op)
            .count()
    }

    /// One daemon's orchestrator on this database, under the lease owner `owner`.
    fn orch(&self, owner: &str) -> Arc<Orchestrator> {
        let mut cfg = Config::new(owner, self.dir.path().join("data"));
        cfg.source_name = "test".into();
        cfg.call_timeout = Duration::from_secs(10);
        Arc::new(Orchestrator::new(
            self.pool.clone(),
            Queue::new(self.pool.clone(), 3),
            PluginClient::spawn(&self.spec()).unwrap(),
            PluginClient::spawn(&self.spec()).unwrap(),
            cfg,
        ))
    }

    async fn ticket(&self, reference: &str) -> (i64, i64) {
        let t: i64 = sqlx::query_scalar("INSERT INTO tickets (service_id, external_ref) SELECT id, $1 FROM services LIMIT 1 RETURNING id")
            .bind(reference)
            .fetch_one(&self.pool)
            .await
            .unwrap();
        let j = Queue::new(self.pool.clone(), 3)
            .enqueue(t, "triage", 0, 0.0)
            .await
            .unwrap();
        (t, j)
    }

    async fn job(&self, id: i64) -> (String, i16, Option<String>) {
        sqlx::query_as("SELECT status, attempts, lease_owner FROM jobs WHERE id = $1")
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn ticket_state(&self, id: i64) -> String {
        sqlx::query_scalar("SELECT state FROM tickets WHERE id = $1")
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

async fn wait_running(d: &Db, job: i64) {
    for _ in 0..600 {
        if d.job(job).await.0 == "running" {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the job never started");
}

#[tokio::test]
async fn a_run_still_going_at_the_drain_deadline_is_given_back_with_no_attempt_used() {
    let Some(d) = db().await else { return };
    let orch = d.orch("host-1-aaaaaaaa");
    let (t, j) = d.ticket("T-slow").await; // the fake engine takes 2.5 s on this one
    let (stop_tx, stop_rx) = watch::channel(false);
    let tasks = runtime::spawn_workers(&orch, 1, &stop_rx);
    wait_running(&d, j).await;
    assert_eq!(d.job(j).await.1, 1, "claimed once");

    let report = runtime::drain(&orch, &stop_tx, tasks, Duration::from_millis(300)).await;
    assert!(report.interrupted, "{report:?}");
    assert_eq!(report.aborted, 0);

    let (status, attempts, owner) = d.job(j).await;
    assert_eq!(
        (status.as_str(), attempts, owner),
        ("queued", 0, None),
        "deferred: back in the queue, the attempt not counted, nobody holds it"
    );
    assert_eq!(d.ticket_state(t).await, "new", "the ticket was not failed");
    assert_eq!(
        orch.run_one().await.unwrap(),
        RunResult::Idle,
        "a draining daemon claims nothing"
    );
    // another daemon can take it at once
    let other = d.orch("host-2-bbbbbbbb");
    let again = other
        .queue()
        .claim("host-2-bbbbbbbb", 60.0, &[])
        .await
        .unwrap()
        .expect("claimable");
    assert_eq!((again.id, again.attempts), (j, 1));
}

#[tokio::test]
async fn a_run_that_ends_within_the_drain_time_is_not_interrupted() {
    let Some(d) = db().await else { return };
    let orch = d.orch("host-1-aaaaaaaa");
    // The fake engine holds a ref with "slow" in it for 2.5 s. A run that took a few milliseconds could end between
    // two looks of `wait_running` (50 ms apart) and the test would say that the job never started.
    let (_t, j) = d.ticket("T-slow-ends").await;
    let (stop_tx, stop_rx) = watch::channel(false);
    let tasks = runtime::spawn_workers(&orch, 1, &stop_rx);
    wait_running(&d, j).await;
    let report = runtime::drain(&orch, &stop_tx, tasks, Duration::from_secs(20)).await;
    assert!(!report.interrupted, "{report:?}");
    assert_eq!(d.job(j).await.0, "done");
}

#[test]
fn the_lease_owner_names_host_pid_and_a_random_part() {
    let a = runtime::instance_id();
    let b = runtime::instance_id();
    assert_ne!(a, b, "two daemons never share a name");
    let parts: Vec<&str> = a.rsplitn(3, '-').collect();
    assert_eq!(parts[0].len(), 8, "{a}");
    assert_eq!(parts[1], std::process::id().to_string(), "{a}");
    assert!(!parts[2].is_empty(), "{a}");
}

const FAST: Timing = Timing {
    retry: Duration::from_millis(100),
    ping: Duration::from_millis(200),
};

/// A key of its own per test database is not needed (advisory locks are per database), but a fixed
/// one keeps the tests readable.
const KEY: i64 = LEADER_KEY;

async fn until(what: &str, mut ok: impl FnMut() -> bool) {
    for _ in 0..300 {
        if ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("gave up waiting for: {what}");
}

struct Contender {
    leader: Leadership,
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

fn contender(d: &Db) -> Contender {
    let (stop, rx) = watch::channel(false);
    let (leader, task) = Leadership::spawn(d.url.clone(), KEY, FAST, rx);
    Contender { leader, stop, task }
}

#[tokio::test]
async fn one_process_leads_and_the_standby_takes_over_when_it_stops() {
    let Some(d) = db().await else { return };
    let (a, b) = (contender(&d), contender(&d));
    until("one leader", || {
        a.leader.is_leader() || b.leader.is_leader()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_ne!(
        a.leader.is_leader(),
        b.leader.is_leader(),
        "exactly one of the two leads"
    );
    let (first, second) = if a.leader.is_leader() { (a, b) } else { (b, a) };
    first.stop.send(true).unwrap();
    first.task.await.unwrap();
    assert!(!first.leader.is_leader());
    until("the standby leads", || second.leader.is_leader()).await;
    second.stop.send(true).unwrap();
    second.task.await.unwrap();
}

#[tokio::test]
async fn the_standby_takes_over_when_the_leaders_connection_dies() {
    let Some(d) = db().await else { return };
    let (a, b) = (contender(&d), contender(&d));
    until("one leader", || {
        a.leader.is_leader() || b.leader.is_leader()
    })
    .await;
    let (first, second) = if a.leader.is_leader() { (a, b) } else { (b, a) };
    // kill the backend that holds the lock, as a crash or a network drop would
    let killed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM (SELECT pg_terminate_backend(pid) FROM pg_locks WHERE locktype = 'advisory' AND granted AND database = (SELECT oid FROM pg_database WHERE datname = current_database())) t",
    )
    .fetch_one(&d.pool)
    .await
    .unwrap();
    assert_eq!(killed, 1, "one session holds the lock");
    until("the old leader notices", || !first.leader.is_leader()).await;
    until("the standby leads", || second.leader.is_leader()).await;
    // the old leader comes back as a standby, not as a second leader
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(second.leader.is_leader() && !first.leader.is_leader());
    for c in [first, second] {
        c.stop.send(true).unwrap();
        c.task.await.unwrap();
    }
}

#[tokio::test]
async fn the_source_sync_runs_only_in_the_leader_and_moves_when_it_stops() {
    let Some(d) = db().await else { return };
    let (oa, ob) = (
        d.orch_logging("host-1-aaaaaaaa", "state-a"),
        d.orch_logging("host-2-bbbbbbbb", "state-b"),
    );
    let (a, b) = (contender(&d), contender(&d));
    let (sa, sb) = (
        runtime::spawn_sync(
            &oa,
            Duration::from_millis(150),
            &a.leader,
            &a.stop.subscribe(),
        ),
        runtime::spawn_sync(
            &ob,
            Duration::from_millis(150),
            &b.leader,
            &b.stop.subscribe(),
        ),
    );
    until("one leader", || {
        a.leader.is_leader() || b.leader.is_leader()
    })
    .await;
    let a_leads = a.leader.is_leader();
    let (lead, stand) = if a_leads {
        ("state-a", "state-b")
    } else {
        ("state-b", "state-a")
    };
    until("the leader syncs", || d.calls(lead, "list_services") >= 2).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        d.calls(stand, "list_services"),
        0,
        "the standby never syncs"
    );
    assert!(
        d.calls(stand, "describe") == 0,
        "the standby does not even ask the source"
    );

    // the leader stops: the other process takes over the sync
    let (old, new) = if a_leads { (a, b) } else { (b, a) };
    old.stop.send(true).unwrap();
    old.task.await.unwrap();
    let before = d.calls(lead, "list_services");
    until("the standby syncs", || d.calls(stand, "list_services") >= 1).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        d.calls(lead, "list_services"),
        before,
        "the old leader's sync stopped"
    );
    new.stop.send(true).unwrap();
    new.task.await.unwrap();
    let _ = tokio::join!(sa, sb);
}

fn background(role: Role, d: &Db) -> runtime::Background {
    runtime::Background {
        role,
        workers: 1,
        retention_days: 365,
        sync_every: Duration::from_secs(60),
        database_url: d.url.clone(),
        leader_timing: FAST,
        chat: None,
    }
}

#[tokio::test]
async fn the_web_role_claims_no_job_and_takes_no_lock() {
    let Some(d) = db().await else { return };
    let orch = d.orch("host-1-aaaaaaaa");
    let (t, j) = d.ticket("T-plain").await;
    let (stop_tx, stop_rx) = watch::channel(false);
    let tasks = runtime::spawn_background(background(Role::Web, &d), &orch, &stop_rx);
    assert!(tasks.is_empty(), "the web role starts nothing");
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(d.job(j).await, ("queued".to_string(), 0, None));
    assert_eq!(d.ticket_state(t).await, "new");
    let locks: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND database = (SELECT oid FROM pg_database WHERE datname = current_database())")
        .fetch_one(&d.pool)
        .await
        .unwrap();
    assert_eq!(locks, 0, "no leader lock");
    let _ = stop_tx.send(true);
}

#[tokio::test]
async fn the_worker_and_all_roles_claim_jobs_and_one_of_them_leads() {
    let Some(d) = db().await else { return };
    // two processes on one database: a worker and a daemon that does everything
    let (w, a) = (d.orch("host-1-aaaaaaaa"), d.orch("host-2-bbbbbbbb"));
    let (t, j) = d.ticket("T-plain").await;
    let (stop_tx, stop_rx) = watch::channel(false);
    let mut tasks = runtime::spawn_background(background(Role::Worker, &d), &w, &stop_rx);
    tasks.extend(runtime::spawn_background(
        background(Role::All, &d),
        &a,
        &stop_rx,
    ));
    for _ in 0..300 {
        if d.job(j).await.0 == "done" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(d.job(j).await.0, "done");
    assert_ne!(d.ticket_state(t).await, "new");
    let locks: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND granted AND database = (SELECT oid FROM pg_database WHERE datname = current_database())")
        .fetch_one(&d.pool)
        .await
        .unwrap();
    assert_eq!(locks, 1, "exactly one process holds the leader lock");
    let report = runtime::drain(&w, &stop_tx, tasks, Duration::from_secs(20)).await;
    assert!(!report.interrupted, "{report:?}");
}

#[tokio::test]
async fn the_daily_report_is_made_only_by_the_leader_and_only_once() {
    let Some(d) = db().await else { return };
    sqlx::query("INSERT INTO services (kind, source, external_id, mode) VALUES ('repo','test','org/ops','triage')")
        .execute(&d.pool)
        .await
        .unwrap();
    let (oa, ob) = (
        d.orch_reporting("host-1-aaaaaaaa", "state-a"),
        d.orch_reporting("host-2-bbbbbbbb", "state-b"),
    );
    let (a, b) = (contender(&d), contender(&d));
    // a ticks every 100 ms, so the loop would make a report every tick if nothing held it back
    let (ra, rb) = (
        runtime::spawn_report(
            &oa,
            Duration::from_millis(100),
            &a.leader,
            &a.stop.subscribe(),
        ),
        runtime::spawn_report(
            &ob,
            Duration::from_millis(100),
            &b.leader,
            &b.stop.subscribe(),
        ),
    );
    until("one leader", || {
        a.leader.is_leader() || b.leader.is_leader()
    })
    .await;
    let (lead, stand) = if a.leader.is_leader() {
        ("state-a", "state-b")
    } else {
        ("state-b", "state-a")
    };
    until("the leader opens the report", || {
        d.calls(lead, "create_item") >= 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(
        d.calls(lead, "create_item"),
        1,
        "one report, however often the loop ticks"
    );
    assert_eq!(
        d.calls(stand, "create_item"),
        0,
        "the standby never makes it"
    );
    assert_eq!(
        d.calls(stand, "describe") + d.calls(stand, "get_item"),
        0,
        "and does not touch the source"
    );
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM ops_reports WHERE issue_ref IS NOT NULL")
        .fetch_one(&d.pool)
        .await
        .unwrap();
    assert_eq!(n, 1);
    for c in [a, b] {
        c.stop.send(true).unwrap();
        c.task.await.unwrap();
    }
    let _ = tokio::join!(ra, rb);
}

#[tokio::test]
async fn a_process_that_is_not_the_leader_makes_no_report_and_does_not_even_look() {
    use sqlx::Connection;
    let Some(d) = db().await else { return };
    sqlx::query("INSERT INTO services (kind, source, external_id, mode) VALUES ('repo','test','org/ops','triage')")
        .execute(&d.pool)
        .await
        .unwrap();
    // somebody else holds the leader lock
    let mut other = sqlx::PgConnection::connect(&d.url).await.unwrap();
    let got: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(KEY)
        .fetch_one(&mut other)
        .await
        .unwrap();
    assert!(got);
    let o = d.orch_reporting("host-3-cccccccc", "state-c");
    let c = contender(&d);
    let r = runtime::spawn_report(
        &o,
        Duration::from_millis(100),
        &c.leader,
        &c.stop.subscribe(),
    );
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(!c.leader.is_leader());
    assert_eq!(d.calls("state-c", "create_item"), 0);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM ops_reports")
        .fetch_one(&d.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0, "a standby does not even claim the day");
    // when the lock is free it takes over and makes the report
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(KEY)
        .execute(&mut other)
        .await
        .unwrap();
    until("the standby leads and reports", || {
        d.calls("state-c", "create_item") >= 1
    })
    .await;
    c.stop.send(true).unwrap();
    c.task.await.unwrap();
    let _ = r.await;
}
