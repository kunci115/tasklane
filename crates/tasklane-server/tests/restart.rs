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
use tasklane_server::runtime;
use tokio::sync::watch;

static COUNTER: AtomicU32 = AtomicU32::new(0);
const FAKE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../tasklane-orchestrator/tests/fixtures/fake_plugin.py"
);

struct Db {
    pool: PgPool,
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
    Some(Db { pool, dir })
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
        PluginSpec {
            program: "python3".into(),
            args: vec!["-I".into(), FAKE.into()],
            env: vec![
                ("PATH".into(), std::env::var("PATH").unwrap()),
                (
                    "FAKE_STATE_DIR".into(),
                    self.dir.path().join("state").display().to_string(),
                ),
                (
                    "FAKE_REMOTE_ROOT".into(),
                    self.dir.path().display().to_string(),
                ),
            ],
        }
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
    for _ in 0..100 {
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
    let (_t, j) = d.ticket("T-plain").await;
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
