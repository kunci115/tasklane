//! The steward (docs/design/08-restart-and-disk.md, part D, steps D3 and D4), against a real Postgres, a fake
//! Docker, and the fake source and engine plug-in: a cleanup plan that needs a person is read first, a failure
//! or a timeout never blocks the approval, and with `TASKLANE_STEWARD` off nothing changes.

mod common;

use std::time::Duration;

use common::*;
use serde_json::Value;
use sqlx::{PgPool, Row};
use tasklane_orchestrator::approval::{decide, Decision, Principal};
use tasklane_orchestrator::gc::{
    AnyDocker, FakeDocker, GcMode, ImageRow, PassOutcome, PassResult, Scope, VolumeRow,
};
use tasklane_orchestrator::steward::pending_sql;

const DAY: i64 = 86_400;
const OPS: &str = "org/ops";

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// app:t0 .. app:t7: t5 to t7 are superseded, 3 x 1000 bytes.
fn images(docker: &FakeDocker) {
    let n = now();
    docker.with(|s| {
        s.images = (0..8)
            .map(|k| ImageRow {
                id: format!("sha256:a{k}"),
                repo: "app".into(),
                tag: format!("t{k}"),
                size: 1_000,
                created: n - (10 + k) * DAY,
                in_use: false,
            })
            .collect()
    });
}

fn volume(docker: &FakeDocker, name: &str) {
    let n = now();
    docker.with(|s| {
        s.volumes.push(VolumeRow {
            name: name.into(),
            size: 5_000,
            created: n - 30 * DAY,
            used_by: vec![],
        })
    });
}

struct Env {
    w: World,
    docker: FakeDocker,
}

async fn env(
    pool: PgPool,
    steward: bool,
    tweak: impl FnOnce(&mut tasklane_orchestrator::Config),
) -> Env {
    let docker = FakeDocker::default();
    images(&docker);
    let d = docker.clone();
    let w = world(pool, move |c| {
        c.gc.mode = GcMode::On;
        c.gc.docker = AnyDocker::Fake(d);
        c.gc.pause = Duration::ZERO;
        c.gc.ops_repo = Some(OPS.into());
        c.steward.on = steward;
        tweak(c);
    })
    .await;
    sqlx::query("INSERT INTO services (kind, source, external_id, mode) VALUES ('repo', 'test', $1, 'triage')")
        .bind(OPS)
        .execute(&w.pool)
        .await
        .unwrap();
    add_principal(&w.pool, "alice", "team_approver").await;
    Env { w, docker }
}

async fn pass(e: &Env) -> PassResult {
    match e
        .w
        .orch
        .gc_pass(Some(Scope::All), "hourly", "gc", false, None)
        .await
        .unwrap()
    {
        PassOutcome::Ran(r) => r,
        other => panic!("the pass did not run: {other:?}"),
    }
}

fn comments(w: &World) -> Vec<Value> {
    w.read_state("comments.log")
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn steward_calls(w: &World) -> Vec<Value> {
    w.read_state("steward.log")
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn steward_comment(w: &World) -> Option<String> {
    comments(w)
        .iter()
        .filter_map(|c| c["body"].as_str())
        .find(|b| b.contains("Steward review") || b.contains("No steward review"))
        .map(str::to_string)
}

async fn ops_ticket(pool: &PgPool) -> (i64, String, String) {
    let r = sqlx::query(
        "SELECT t.id, t.state, coalesce(t.plan_hash, '') AS h FROM tickets t JOIN services s ON s.id = t.service_id
         WHERE s.external_id = $1 ORDER BY t.id DESC LIMIT 1",
    )
    .bind(OPS)
    .fetch_one(pool)
    .await
    .unwrap();
    (r.get("id"), r.get("state"), r.get("h"))
}

/// What the console's Needs-you list and the chat announcement see: awaiting tickets the steward is not still reading.
async fn announceable(pool: &PgPool) -> i64 {
    count(
        pool,
        &format!(
            "SELECT count(*) FROM tickets t WHERE t.state = 'awaiting_approval' AND NOT ({})",
            pending_sql()
        ),
    )
    .await
}

async fn run_row(
    pool: &PgPool,
) -> (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<Value>,
) {
    let r = sqlx::query(
        "SELECT steward_status, steward_recommendation, steward_note, steward_result FROM gc_runs
         WHERE ticket_id IS NOT NULL ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    (
        r.get("steward_status"),
        r.get("steward_recommendation"),
        r.get("steward_note"),
        r.get("steward_result"),
    )
}

fn alice() -> Principal {
    Principal {
        channel: "console".into(),
        reference: "alice".into(),
    }
}

#[tokio::test]
async fn the_steward_comment_is_on_the_issue_before_the_approval_can_be_announced() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |_| {}).await;
    volume(&e.docker, &"a".repeat(64));
    e.w.set_flag("steward_slow");
    let observe = async {
        // wait until the steward was asked, then look while it is still thinking
        for _ in 0..200 {
            if !steward_calls(&e.w).is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let (_, state, _) = ops_ticket(&e.w.pool).await;
        let mid = (
            state,
            run_row(&e.w.pool).await.0,
            announceable(&e.w.pool).await,
            steward_comment(&e.w),
        );
        e.w.set_flag("steward_release");
        mid
    };
    let (r, mid) = tokio::join!(pass(&e), observe);
    assert_eq!(r.status, "awaiting");
    assert_eq!(
        mid.0, "awaiting_approval",
        "the ticket exists while the steward reads"
    );
    assert_eq!(mid.1.as_deref(), Some("pending"));
    assert_eq!(mid.2, 0, "nobody is told about the approval yet");
    assert_eq!(mid.3, None, "and there is no comment yet");

    let said = steward_comment(&e.w).expect("the steward comment is on the issue");
    assert!(said.contains("Recommendation: **approve**"), "{said}");
    assert!(
        said.contains("cannot approve, run or change anything"),
        "{said}"
    );
    let (status, rec, note, result) = run_row(&e.w.pool).await;
    assert_eq!(
        (status.as_deref(), rec.as_deref(), note),
        (Some("done"), Some("approve"), None)
    );
    assert_eq!(
        announceable(&e.w.pool).await,
        1,
        "now the approval can be announced"
    );
    let result = result.unwrap();
    assert_eq!(result["answer"]["recommendation"], "approve");
    assert!(
        result["facts"]["volumes_with_data"]
            .as_array()
            .unwrap()
            .len()
            == 1
    );

    // the steward was asked read-only, with no tools and no checkout, about the facts and nothing else
    let calls = steward_calls(&e.w);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["mode"], "plan");
    assert_eq!(calls[0]["read_only"], true);
    assert!(calls[0]["tools"].is_null() && calls[0]["workspace"].is_null());
    assert_eq!(calls[0]["facts"]["plan"]["items"], 4);
    assert_eq!(calls[0]["facts"]["volumes_with_data"][0]["bytes"], 5000);
    assert_eq!(calls[0]["facts"]["plan"]["level"], 2);

    // the run is recorded like the other roles, and its tokens are charged to the ticket
    let (tid, ..) = ops_ticket(&e.w.pool).await;
    assert_eq!(
        count(&e.w.pool, "SELECT count(*) FROM runs WHERE actor = 'steward' AND job_id IS NULL AND outcome = 'ok'").await,
        1
    );
    assert_eq!(
        count(
            &e.w.pool,
            &format!("SELECT tokens_used FROM tickets WHERE id = {tid}")
        )
        .await,
        400
    );
    assert!(audit_actions(&e.w.pool, tid)
        .await
        .contains(&"steward.reviewed".to_string()));
    assert!(e.docker.calls().is_empty(), "the steward deleted nothing");
}

async fn approval_still_works(e: &Env) {
    let (id, was, hash) = ops_ticket(&e.w.pool).await;
    assert_eq!(was, "awaiting_approval");
    assert_eq!(
        announceable(&e.w.pool).await,
        1,
        "the approval is not hidden"
    );
    assert_eq!(
        decide(&e.w.pool, id, &alice(), "console", Decision::Approve, &hash)
            .await
            .unwrap(),
        tasklane_core::State::Queued
    );
    drive(&e.w).await;
    assert_eq!(state(&e.w.pool, id).await, "closed_done");
    assert_eq!(e.docker.calls().len(), 4);
}

#[tokio::test]
async fn a_steward_failure_says_so_and_the_approval_goes_on() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |_| {}).await;
    volume(&e.docker, &"a".repeat(64));
    e.w.set_flag("steward_fail");
    let r = pass(&e).await;
    assert_eq!(r.status, "awaiting", "the pass is not failed by it");
    let said = steward_comment(&e.w).expect("a comment");
    assert!(
        said.starts_with("No steward review was available"),
        "{said}"
    );
    assert!(said.contains("model down"), "{said}");
    let (status, rec, note, _) = run_row(&e.w.pool).await;
    assert_eq!((status.as_deref(), rec), (Some("unavailable"), None));
    assert!(note.unwrap().contains("model down"));
    assert_eq!(
        count(
            &e.w.pool,
            "SELECT count(*) FROM runs WHERE actor = 'steward' AND outcome = 'error'"
        )
        .await,
        1
    );
    approval_still_works(&e).await;
}

#[tokio::test]
async fn a_steward_timeout_says_so_and_the_approval_goes_on() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |c| c.steward.secs = Duration::from_millis(500)).await;
    volume(&e.docker, &"a".repeat(64));
    e.w.set_flag("steward_sleep"); // the fake answers after 3 s
    let t0 = std::time::Instant::now();
    let r = pass(&e).await;
    assert!(
        t0.elapsed() < Duration::from_secs(3),
        "the pass did not wait for the answer"
    );
    assert_eq!(r.status, "awaiting");
    let said = steward_comment(&e.w).expect("a comment");
    assert!(
        said.starts_with("No steward review was available"),
        "{said}"
    );
    assert!(said.contains("did not answer in time"), "{said}");
    assert_eq!(run_row(&e.w.pool).await.0.as_deref(), Some("unavailable"));
    assert_eq!(
        count(
            &e.w.pool,
            "SELECT count(*) FROM runs WHERE actor = 'steward' AND outcome = 'timeout'"
        )
        .await,
        1
    );
    tokio::time::sleep(Duration::from_millis(3000)).await; // the fake is done with its sleep
    approval_still_works(&e).await;
}

#[tokio::test]
async fn with_the_steward_off_nothing_changes() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, false, |_| {}).await;
    volume(&e.docker, &"a".repeat(64));
    pass(&e).await;
    assert!(
        steward_calls(&e.w).is_empty(),
        "the steward was never asked"
    );
    assert_eq!(steward_comment(&e.w), None);
    let (status, rec, note, result) = run_row(&e.w.pool).await;
    assert_eq!((status, rec, note, result), (None, None, None, None));
    assert_eq!(announceable(&e.w.pool).await, 1);
    assert_eq!(count(&e.w.pool, "SELECT count(*) FROM runs").await, 0);
    approval_still_works(&e).await;
}

#[tokio::test]
async fn a_plan_that_runs_at_once_is_not_sent_to_the_steward() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |_| {}).await;
    let r = pass(&e).await;
    assert_eq!((r.status.as_str(), r.deleted), ("done", 3));
    assert!(
        steward_calls(&e.w).is_empty(),
        "level 1 runs at once; no steward comment (not built for level 1)"
    );
    assert_eq!(run_row(&e.w.pool).await.0, None);
}

#[tokio::test]
async fn a_fixed_rule_raises_what_the_steward_said_when_a_ticket_uses_a_planned_image() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |_| {}).await;
    // a ticket touched two days ago names a planned image; the (fake) steward still says approve
    let t = ticket(&e.w, "recent-1").await;
    sqlx::query("UPDATE tickets SET title = 'Roll back to app:T6 after the failed deploy', updated_at = now() - interval '2 days' WHERE id = $1")
        .bind(t)
        .execute(&e.w.pool)
        .await
        .unwrap();
    volume(&e.docker, &"a".repeat(64));
    pass(&e).await;
    let facts = &steward_calls(&e.w)[0]["facts"];
    let used = facts["recent_ticket_use"].as_array().unwrap();
    assert_eq!(used.len(), 1, "{used:?}");
    assert_eq!(used[0]["name"], "app:t6");
    assert_eq!(used[0]["ticket"], "org/repo#recent-1");
    let said = steward_comment(&e.w).unwrap();
    assert!(said.contains("Recommendation: **hold**"), "{said}");
    assert!(
        said.contains("The steward said approve; a fixed rule raised it to hold"),
        "{said}"
    );
    let (_, rec, _, result) = run_row(&e.w.pool).await;
    assert_eq!(rec.as_deref(), Some("hold"));
    assert_eq!(
        result.unwrap()["answer"]["recommendation"],
        "approve",
        "what the model said is kept"
    );
}

#[tokio::test]
async fn a_plan_three_times_the_usual_size_is_held_and_the_last_five_passes_are_shown() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |_| {}).await;
    for k in 0..6 {
        sqlx::query("INSERT INTO gc_runs (mode, scope, trigger, status, planned_count, planned_bytes) VALUES ('on', 'all', 'hourly', 'done', 3, $1)")
            .bind(1_000i64 + k)
            .execute(&e.w.pool)
            .await
            .unwrap();
    }
    volume(&e.docker, &"a".repeat(64)); // 8000 bytes against about 1000
    pass(&e).await;
    let facts = &steward_calls(&e.w)[0]["facts"];
    assert_eq!(facts["last_passes"].as_array().unwrap().len(), 5);
    assert!(facts["size_ratio"].as_f64().unwrap() >= 3.0, "{facts}");
    assert_eq!(run_row(&e.w.pool).await.1.as_deref(), Some("hold"));
    assert!(steward_comment(&e.w)
        .unwrap()
        .contains("times the usual size"));
}
