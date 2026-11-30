//! The Disk card on the Health page, its plan-only button and the cleaner's lines in /metrics,
//! against a real Postgres and a fake Docker.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{ConnectOptions, PgPool};
use tasklane_orchestrator::gc::{AnyDocker, FakeDocker, GcMode, ImageRow};
use tasklane_orchestrator::host::{PluginClient, PluginSpec};
use tasklane_orchestrator::{Config, Orchestrator};
use tasklane_queue::Queue;
use tasklane_server::{api, console, AppState};
use tower::ServiceExt;

static COUNTER: AtomicU32 = AtomicU32::new(0);
const FAKE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../tasklane-orchestrator/tests/fixtures/fake_plugin.py"
);
const ADMIN: &str = "an-admin-token-that-is-long-enough";
const METRICS: &str = "metrics-token-for-tests-1234";
const DAY: i64 = 86_400;

struct Env {
    pool: PgPool,
    app: Router,
    orch: Arc<Orchestrator>,
    docker: FakeDocker,
    cookie: String,
    csrf: String,
    _dir: tempfile::TempDir,
}

async fn env(mode: GcMode) -> Option<Env> {
    env_with(mode, false).await
}

/// `ops`: the cleaner opens its plans as issues in `org/ops` (a repository this install knows).
async fn env_with(mode: GcMode, ops: bool) -> Option<Env> {
    env_full(mode, ops, false).await
}

/// `steward`: `TASKLANE_STEWARD=on`.
async fn env_full(mode: GcMode, ops: bool, steward: bool) -> Option<Env> {
    env_cfg(mode, ops, steward, |_| {}).await
}

/// `tweak`: a change to the configuration before the daemon is made.
async fn env_cfg(
    mode: GcMode,
    ops: bool,
    steward: bool,
    tweak: impl FnOnce(&mut Config),
) -> Option<Env> {
    let Ok(url) = std::env::var("TASKLANE_TEST_DATABASE_URL") else {
        if std::env::var("TASKLANE_REQUIRE_DB").as_deref() == Ok("1") {
            panic!("TASKLANE_REQUIRE_DB=1 but TASKLANE_TEST_DATABASE_URL is not set");
        }
        eprintln!("skipped: TASKLANE_TEST_DATABASE_URL not set");
        return None;
    };
    let name = format!(
        "tl_gcc_{}_{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    );
    let opts = PgConnectOptions::from_str(&url)
        .unwrap()
        .log_statements(log::LevelFilter::Off);
    let mut admin = opts.connect().await.unwrap();
    // a test database left by a run that was killed
    let old: Vec<String> =
        sqlx::query_scalar("SELECT datname FROM pg_database WHERE datname LIKE 'tl\\_gcc\\_%'")
            .fetch_all(&mut admin)
            .await
            .unwrap();
    for d in old {
        let pid = d
            .split('_')
            .nth(2)
            .and_then(|p| p.parse::<u32>().ok())
            .unwrap_or(0);
        if pid != std::process::id() && !std::path::Path::new(&format!("/proc/{pid}")).exists() {
            let _ = sqlx::query(&format!("DROP DATABASE IF EXISTS \"{d}\" WITH (FORCE)"))
                .execute(&mut admin)
                .await;
        }
    }
    sqlx::query(&format!("CREATE DATABASE \"{name}\""))
        .execute(&mut admin)
        .await
        .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect_with(opts.database(&name))
        .await
        .unwrap();
    tasklane_orchestrator::migrate(&pool).await.unwrap();
    tasklane_server::runtime::ensure_admin(&pool).await.unwrap();

    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("state")).unwrap();
    let spec = || PluginSpec {
        program: "python3".into(),
        args: vec!["-I".into(), FAKE.into()],
        env: vec![
            ("PATH".into(), std::env::var("PATH").unwrap()),
            (
                "FAKE_STATE_DIR".into(),
                dir.path().join("state").display().to_string(),
            ),
            ("FAKE_REMOTE_ROOT".into(), dir.path().display().to_string()),
        ],
    };
    std::fs::create_dir_all(dir.path().join("data")).unwrap();
    let docker = FakeDocker::default();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    docker.with(|s| {
        s.images = (0..8)
            .map(|n| ImageRow {
                id: format!("sha256:a{n}"),
                repo: "app".into(),
                tag: format!("t{n}"),
                size: 2_000_000_000,
                created: now - (10 + n) * DAY,
                in_use: false,
            })
            .collect();
        s.build_cache.total = 90_000_000_000;
        s.build_cache.reclaimable = 50_000_000_000;
    });
    let mut cfg = Config::new("gc-console-test", dir.path().join("data"));
    cfg.source_name = "test".into();
    cfg.call_timeout = Duration::from_secs(10);
    cfg.gc.mode = mode;
    cfg.gc.docker = AnyDocker::Fake(docker.clone());
    cfg.gc.pause = Duration::ZERO;
    cfg.steward.on = steward;
    tweak(&mut cfg);
    if ops {
        cfg.gc.ops_repo = Some("org/ops".into());
        sqlx::query("INSERT INTO services (kind, source, external_id, mode) VALUES ('repo', 'test', 'org/ops', 'triage')")
            .execute(&pool)
            .await
            .unwrap();
    }
    let orch = Arc::new(Orchestrator::new(
        pool.clone(),
        Queue::new(pool.clone(), 2),
        PluginClient::spawn(&spec()).unwrap(),
        PluginClient::spawn(&spec()).unwrap(),
        cfg,
    ));
    let state = Arc::new(AppState {
        orch: orch.clone(),
        admin_token: ADMIN.into(),
        jwt_secrets: HashMap::new(),
        platform_repos: HashMap::new(),
        user_daily_limit: 2,
        platform_daily_limit: 200,
        secure_cookies: false,
        login_throttle: Default::default(),
        secrets: tasklane_server::connections::Secrets::new(dir.path()).unwrap(),
        base_source: spec(),
        base_engine: spec(),
        public_url: None,
        metrics_token: Some(METRICS.into()),
        metrics_open: false,
        alert_secret: None,
        siem_token: None,
        mcp_knowledge_url: None,
        mcp_notes: None,
    });
    let app = api::routes()
        .merge(console::routes(state.clone()))
        .with_state(state);
    let (st, h, _) = send(&app, form("/login", format!("token={ADMIN}"), None)).await;
    assert_eq!(st, StatusCode::SEE_OTHER);
    let cookie = h[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let csrf: String = sqlx::query_scalar("SELECT csrf FROM console_sessions WHERE id = $1")
        .bind(cookie.trim_start_matches("tl="))
        .fetch_one(&pool)
        .await
        .unwrap();
    Some(Env {
        pool,
        app,
        orch,
        docker,
        cookie,
        csrf,
        _dir: dir,
    })
}

async fn send(app: &Router, req: Request<Body>) -> (StatusCode, axum::http::HeaderMap, String) {
    let res = app.clone().oneshot(req).await.unwrap();
    let (status, headers) = (res.status(), res.headers().clone());
    let body =
        String::from_utf8_lossy(&res.into_body().collect().await.unwrap().to_bytes()).into_owned();
    (status, headers, body)
}
fn form(path: &str, body: String, cookie: Option<String>) -> Request<Body> {
    let mut r =
        Request::post(path).header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if let Some(c) = cookie {
        r = r.header(header::COOKIE, c);
    }
    r.body(Body::from(body)).unwrap()
}
fn get(path: &str, cookie: Option<String>) -> Request<Body> {
    let mut r = Request::get(path);
    if let Some(c) = cookie {
        r = r.header(header::COOKIE, c);
    }
    r.body(Body::empty()).unwrap()
}

#[tokio::test]
async fn the_disk_card_says_in_plain_words_how_much_room_there_is_what_the_cleaner_does_and_when_it_starts(
) {
    let Some(on) = env(GcMode::On).await else {
        return;
    };
    let (_, _, page) = send(&on.app, get("/health", Some(on.cookie.clone()))).await;
    assert!(
        ["Enough room", "Getting low", ">Low<", "Almost full"]
            .iter()
            .any(|w| page.contains(w)),
        "{page}"
    );
    assert!(
        page.contains("cleaner: removes old things by itself"),
        "{page}"
    );
    assert!(
        page.contains("Below 100 GB free the cleaner removes old images. Below 50 GB it also trims the build cache and new development work waits. Below 20 GB the disk is critical."),
        "{page}"
    );
    // the words of the machine are gone
    for old in ["state (soft", "planning only", ">deleting<", "50.0 GB"] {
        assert!(!page.contains(old), "{old}: {page}");
    }
    let Some(dry) = env(GcMode::Dry).await else {
        return;
    };
    let (_, _, page) = send(&dry.app, get("/health", Some(dry.cookie.clone()))).await;
    assert!(
        page.contains("Dry run") && page.contains("cleaner: only plans, deletes nothing"),
        "{page}"
    );
}

#[tokio::test]
async fn the_disk_card_says_so_when_leftover_volumes_are_cleaned_and_says_nothing_when_they_are_not(
) {
    let Some(off) = env(GcMode::On).await else {
        return;
    };
    let (_, _, page) = send(&off.app, get("/health", Some(off.cookie.clone()))).await;
    assert!(
        page.contains("<h2>Disk</h2>") && !page.contains("Leftover volumes"),
        "{page}"
    );
    let Some(on) = env_cfg(GcMode::On, false, false, |c| {
        c.gc.policy.leftover_volume_hours = 24
    })
    .await
    else {
        return;
    };
    let (_, _, page) = send(&on.app, get("/health", Some(on.cookie.clone()))).await;
    assert!(
        page.contains(
            "Leftover volumes: an anonymous volume no container has, older than 24 hours"
        ) && page.contains("without an approval"),
        "{page}"
    );
}

#[tokio::test]
async fn the_health_page_shows_the_disk_card_and_the_owner_can_make_a_plan_that_deletes_nothing() {
    let Some(e) = env(GcMode::On).await else {
        return;
    };
    let (st, _, page) = send(&e.app, get("/health", Some(e.cookie.clone()))).await;
    assert_eq!(st, StatusCode::OK);
    assert!(page.contains("<h2>Disk</h2>"), "{page}");
    assert!(page.contains("Run now (plan only)"));
    assert!(page.contains("No pass has run yet"));

    let (st, h, _) = send(
        &e.app,
        form(
            "/health/gc/plan",
            format!("csrf={}", e.csrf),
            Some(e.cookie.clone()),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::SEE_OTHER);
    assert_eq!(h[header::LOCATION], "/health#disk");
    // the plan is made in the background
    let mut runs = 0i64;
    for _ in 0..100 {
        runs = sqlx::query_scalar("SELECT count(*) FROM gc_runs WHERE status = 'planned'")
            .fetch_one(&e.pool)
            .await
            .unwrap();
        if runs > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(runs, 1);
    assert!(
        e.docker.calls().is_empty(),
        "plan only, although TASKLANE_GC is on"
    );
    let (executed, scope, trigger, actor, count): (bool, String, String, String, i32) =
        sqlx::query_as("SELECT executed, scope, trigger, actor, planned_count FROM gc_runs")
            .fetch_one(&e.pool)
            .await
            .unwrap();
    assert_eq!(
        (executed, scope.as_str(), trigger.as_str(), actor.as_str()),
        (false, "all", "manual", "console:admin")
    );
    assert_eq!(count, 4, "three superseded images and one cache prune");

    let (_, _, page) = send(&e.app, get("/health", Some(e.cookie.clone()))).await;
    assert!(page.contains("plan only: 4 items"), "{page}");
    assert!(
        page.contains("app:t7") || page.contains("sha256:a7"),
        "the biggest items are listed"
    );
    assert!(page.contains("Build cache"));
    // the audit trail and the activity page know it
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_events WHERE action = 'gc.planned' AND actor = 'console:admin'",
    )
    .fetch_one(&e.pool)
    .await
    .unwrap();
    assert_eq!(n, 1);
    let (_, _, act) = send(&e.app, get("/activity", Some(e.cookie.clone()))).await;
    assert!(act.contains("Disk cleaner planned 4 items"), "{act}");
}

#[tokio::test]
async fn a_pass_that_is_still_counting_is_shown_as_running_not_as_an_empty_result() {
    let Some(e) = env(GcMode::Dry).await else {
        return;
    };
    // the row is written when the pass starts; its numbers come when it ends
    sqlx::query(
        "INSERT INTO gc_runs (mode, scope, trigger, actor, state, executed, free_before)
         VALUES ('dry', 'all', 'manual', 'console:admin', 'ok', false, 1000)",
    )
    .execute(&e.pool)
    .await
    .unwrap();
    let (_, _, page) = send(&e.app, get("/health", Some(e.cookie.clone()))).await;
    assert!(page.contains("still counting"), "{page}");
    assert!(page.contains("location.reload"), "{page}");
    assert!(!page.contains("plan only: 0 items"), "{page}");

    sqlx::query("UPDATE gc_runs SET finished_at = now(), status = 'planned'")
        .execute(&e.pool)
        .await
        .unwrap();
    let (_, _, page) = send(&e.app, get("/health", Some(e.cookie.clone()))).await;
    assert!(!page.contains("still counting"), "{page}");
    assert!(page.contains("plan only: 0 items"), "{page}");
}

#[tokio::test]
async fn only_an_owner_can_start_a_plan() {
    let Some(e) = env(GcMode::Dry).await else {
        return;
    };
    // a signed-in member
    let pid: i64 = sqlx::query_scalar("INSERT INTO principals (channel, ref, role) VALUES ('github', 'mia', 'member') RETURNING id")
        .fetch_one(&e.pool).await.unwrap();
    let sid = "ab".repeat(32);
    sqlx::query("INSERT INTO console_sessions (id, csrf, principal_id, expires_at) VALUES ($1, 'memcsrf', $2, now() + interval '1 day')")
        .bind(&sid).bind(pid).execute(&e.pool).await.unwrap();
    let cookie = format!("tl={sid}");
    let (st, _, _) = send(
        &e.app,
        form(
            "/health/gc/plan",
            "csrf=memcsrf".into(),
            Some(cookie.clone()),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    // no session at all goes to the sign-in page, a wrong token is refused
    let (st, _, _) = send(&e.app, form("/health/gc/plan", "csrf=x".into(), None)).await;
    assert_eq!(st, StatusCode::SEE_OTHER);
    let (st, _, _) = send(
        &e.app,
        form(
            "/health/gc/plan",
            "csrf=wrong".into(),
            Some(e.cookie.clone()),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM gc_runs")
        .fetch_one(&e.pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn the_cleaner_has_lines_in_the_metrics_and_a_failed_delete_counts() {
    let Some(e) = env(GcMode::On).await else {
        return;
    };
    e.docker
        .with(|s| s.failures = vec![("sha256:a7".into(), "device busy".into())]);
    let out = e
        .orch
        .gc_pass(
            Some(tasklane_orchestrator::gc::Scope::All),
            "hourly",
            "gc",
            false,
            None,
        )
        .await
        .unwrap();
    assert!(matches!(
        out,
        tasklane_orchestrator::gc::PassOutcome::Ran(_)
    ));
    let req = Request::get("/metrics")
        .header(header::AUTHORIZATION, format!("Bearer {METRICS}"))
        .body(Body::empty())
        .unwrap();
    let (st, _, m) = send(&e.app, req).await;
    assert_eq!(st, StatusCode::OK);
    assert!(m.contains("tasklane_gc_mode{mode=\"on\"} 1"), "{m}");
    assert!(m.contains("tasklane_disk_free_bytes "), "{m}");
    assert!(m.contains("tasklane_disk_state "));
    assert!(
        m.contains("tasklane_gc_class_bytes{class=\"image\"} 16000000000"),
        "{m}"
    );
    assert!(m.contains("tasklane_gc_class_bytes{class=\"build_cache\"} 90000000000"));
    assert!(m.contains("tasklane_gc_plan_items 4"), "{m}");
    assert!(m.contains("tasklane_gc_deletion_errors_total 1"), "{m}");
    // two images and the cache were taken: 2 x 2 GB + 50 GB
    assert!(
        m.contains("tasklane_gc_reclaimed_bytes_total 54000000000"),
        "{m}"
    );
    // that pass ended partial, so there is no "good pass" yet; after a clean one there is
    assert!(!m.contains("tasklane_gc_last_good_pass_seconds"), "{m}");
    e.docker.with(|s| s.failures.clear());
    e.orch
        .gc_pass(None, "hourly", "gc", false, None)
        .await
        .unwrap();
    let req = Request::get("/metrics")
        .header(header::AUTHORIZATION, format!("Bearer {METRICS}"))
        .body(Body::empty())
        .unwrap();
    let (_, _, m) = send(&e.app, req).await;
    assert!(m.contains("tasklane_gc_last_good_pass_seconds "), "{m}");
}

#[tokio::test]
async fn with_the_cleaner_off_the_card_says_so_and_metrics_say_only_that() {
    let Some(e) = env(GcMode::Off).await else {
        return;
    };
    let (_, _, page) = send(&e.app, get("/health", Some(e.cookie.clone()))).await;
    assert!(page.contains("disk cleaner is off"), "{page}");
    assert!(!page.contains("Run now (plan only)"));
    let req = Request::get("/metrics")
        .header(header::AUTHORIZATION, format!("Bearer {METRICS}"))
        .body(Body::empty())
        .unwrap();
    let (_, _, m) = send(&e.app, req).await;
    assert!(m.contains("tasklane_gc_mode{mode=\"off\"} 1"));
    assert!(!m.contains("tasklane_disk_free_bytes"));
}

#[tokio::test]
async fn the_disk_card_links_the_open_cleanup_ticket_and_shows_its_state() {
    let Some(e) = env_with(GcMode::On, true).await else {
        return;
    };
    let (_, _, page) = send(&e.app, get("/health", Some(e.cookie.clone()))).await;
    assert!(
        page.contains("go through an issue in <code>org/ops</code>"),
        "{page}"
    );
    assert!(page.contains("No cleanup is waiting"));

    // the pass finds 56 GB to remove, more than may run unattended: an issue and a ticket that waits
    let out = e
        .orch
        .gc_pass(
            Some(tasklane_orchestrator::gc::Scope::All),
            "hourly",
            "gc",
            false,
            None,
        )
        .await
        .unwrap();
    assert!(matches!(
        out,
        tasklane_orchestrator::gc::PassOutcome::Ran(_)
    ));
    assert!(
        e.docker.calls().is_empty(),
        "nothing is deleted before an approval"
    );
    let ticket: i64 =
        sqlx::query_scalar("SELECT ticket_id FROM gc_runs WHERE ticket_id IS NOT NULL")
            .fetch_one(&e.pool)
            .await
            .unwrap();
    let (_, _, page) = send(&e.app, get("/health", Some(e.cookie.clone()))).await;
    assert!(
        page.contains(&format!(
            "<a href=\"/tickets/{ticket}\">ticket #{ticket}</a>"
        )),
        "{page}"
    );
    assert!(
        page.contains("waiting for approval") && page.contains("level 2"),
        "{page}"
    );
    assert!(page.contains("issue org/ops#100"), "{page}");
    assert!(
        page.contains("waiting for approval: 4 items"),
        "the last pass line: {page}"
    );
    // the ticket page offers the approval box bound to the plan hash
    let (st, _, t) = send(
        &e.app,
        get(&format!("/tickets/{ticket}"), Some(e.cookie.clone())),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let hash: String = sqlx::query_scalar("SELECT plan_hash FROM tickets WHERE id = $1")
        .bind(ticket)
        .fetch_one(&e.pool)
        .await
        .unwrap();
    assert!(t.contains(&hash) && t.contains("name=\"decision\""), "{t}");
}

#[tokio::test]
async fn the_ticket_page_shows_the_stewards_advice_and_a_plan_it_still_reads_is_not_listed() {
    let Some(e) = env_full(GcMode::On, true, true).await else {
        return;
    };
    let out = e
        .orch
        .gc_pass(
            Some(tasklane_orchestrator::gc::Scope::All),
            "hourly",
            "gc",
            false,
            None,
        )
        .await
        .unwrap();
    assert!(matches!(
        out,
        tasklane_orchestrator::gc::PassOutcome::Ran(_)
    ));
    let (ticket, title): (i64, String) =
        sqlx::query_as("SELECT t.id, t.title FROM tickets t JOIN gc_runs r ON r.ticket_id = t.id")
            .fetch_one(&e.pool)
            .await
            .unwrap();
    let listed = |path: &'static str| {
        let (app, cookie, title) = (e.app.clone(), e.cookie.clone(), title.clone());
        async move {
            let (st, _, page) = send(&app, get(path, Some(cookie))).await;
            assert_eq!(st, StatusCode::OK);
            page.contains(&title)
        }
    };
    // the steward has answered: the approval is listed and the box shows its advice
    assert!(listed("/tickets?view=you").await);
    assert!(listed("/").await);
    let (_, _, t) = send(
        &e.app,
        get(&format!("/tickets/{ticket}"), Some(e.cookie.clone())),
    )
    .await;
    assert!(t.contains("Steward:") && t.contains(">approve<"), "{t}");
    assert!(
        t.contains("Looks like the usual passes.") && t.contains("advice only, you decide"),
        "{t}"
    );
    assert!(
        t.contains("name=\"decision\""),
        "the buttons are still there"
    );

    // while it reads, the plan is left out of Needs you and the list
    sqlx::query(
        "UPDATE gc_runs SET steward_status = 'pending', steward_at = now() WHERE ticket_id = $1",
    )
    .bind(ticket)
    .execute(&e.pool)
    .await
    .unwrap();
    assert!(!listed("/tickets?view=you").await);
    assert!(!listed("/").await);
    let (_, _, t) = send(
        &e.app,
        get(&format!("/tickets/{ticket}"), Some(e.cookie.clone())),
    )
    .await;
    assert!(t.contains("still reading"), "{t}");
    // a review that never finished does not hide the approval for good
    sqlx::query(
        "UPDATE gc_runs SET steward_at = now() - interval '6 minutes' WHERE ticket_id = $1",
    )
    .bind(ticket)
    .execute(&e.pool)
    .await
    .unwrap();
    assert!(listed("/tickets?view=you").await);

    // no review was available
    sqlx::query("UPDATE gc_runs SET steward_status = 'unavailable', steward_note = 'the model is down' WHERE ticket_id = $1")
        .bind(ticket)
        .execute(&e.pool)
        .await
        .unwrap();
    let (_, _, t) = send(
        &e.app,
        get(&format!("/tickets/{ticket}"), Some(e.cookie.clone())),
    )
    .await;
    assert!(
        t.contains("No steward review was available (the model is down)"),
        "{t}"
    );
}
