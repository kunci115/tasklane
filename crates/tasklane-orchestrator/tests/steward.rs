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
        for _ in 0..1200 {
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

// ---- D4: the daily report --------------------------------------------------------------------------------

use tasklane_orchestrator::steward::report::ReportOutcome;

fn created(w: &World) -> Vec<Value> {
    serde_json::from_str(&w.read_state("created.json")).unwrap_or_default()
}

fn closed(w: &World) -> Vec<String> {
    w.read_state("closed.log")
        .lines()
        .map(str::to_string)
        .collect()
}

/// What the (fake) steward answers to the report.
fn report_answer(w: &World, keys: &[&str]) {
    let anomalies: Vec<Value> = keys
        .iter()
        .map(|k| serde_json::json!({"key": k, "text": format!("evidence for {k}")}))
        .collect();
    let a = serde_json::json!({"recommendation": "approve", "summary": "Disk is fine. Jobs are moving.",
        "risks": ["Tickets are failed."], "anomalies": anomalies, "questions": []});
    std::fs::write(
        w.state_dir().join("steward_answer_report.json"),
        a.to_string(),
    )
    .unwrap();
}

async fn failed_ticket(w: &World, svc: &str, reference: &str) -> i64 {
    let sid: i64 = sqlx::query_scalar("SELECT id FROM services WHERE external_id = $1")
        .bind(svc)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    sqlx::query_scalar(
        "INSERT INTO tickets (service_id, external_ref, title, state, last_error) VALUES ($1, $2, 'x', 'failed', 'the developer gave up') RETURNING id",
    )
    .bind(sid)
    .bind(reference)
    .fetch_one(&w.pool)
    .await
    .unwrap()
}

async fn add_service(w: &World, name: &str, hidden: bool) {
    sqlx::query("INSERT INTO services (kind, source, external_id, mode, hidden) VALUES ('repo', 'test', $1, 'triage', $2)")
        .bind(name)
        .bind(hidden)
        .execute(&w.pool)
        .await
        .unwrap();
}

fn last_report_facts(w: &World) -> Value {
    steward_calls(w)
        .into_iter()
        .rev()
        .find(|c| c["mode"] == "report")
        .expect("the steward was asked for a report")["facts"]
        .clone()
}

#[tokio::test]
async fn the_report_opens_one_issue_a_day_and_closes_yesterdays() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |_| {}).await;
    let o = &e.w.orch;
    report_answer(&e.w, &[]);
    assert_eq!(
        o.report_tick_at("2026-11-20", 6).await,
        ReportOutcome::NotYet,
        "before 07:00"
    );
    assert!(created(&e.w).is_empty());

    assert_eq!(
        o.report_tick_at("2026-11-20", 7).await,
        ReportOutcome::Opened("100".into())
    );
    assert_eq!(
        o.report_tick_at("2026-11-20", 7).await,
        ReportOutcome::Waiting
    );
    assert_eq!(
        o.report_tick_at("2026-11-20", 23).await,
        ReportOutcome::Waiting,
        "one a day"
    );
    let made = created(&e.w);
    assert_eq!(made.len(), 1);
    assert_eq!(
        (made[0]["service"].as_str(), made[0]["title"].as_str()),
        (Some(OPS), Some("Operations report 2026-11-20"))
    );
    let body = made[0]["body"].as_str().unwrap();
    assert!(
        body.contains("What is fine.") && body.contains("Disk is fine."),
        "{body}"
    );
    assert!(
        body.contains("The facts") && body.contains("Jobs waiting: 0"),
        "{body}"
    );
    assert!(closed(&e.w).is_empty());
    // the issue is a closed record: the sync must not triage it
    let (state, jobs): (String, i64) = (
        sqlx::query_scalar("SELECT t.state FROM tickets t JOIN services s ON s.id = t.service_id WHERE s.external_id = $1 AND t.external_ref = '100'")
            .bind(OPS).fetch_one(&e.w.pool).await.unwrap(),
        count(&e.w.pool, "SELECT count(*) FROM jobs").await,
    );
    assert_eq!((state.as_str(), jobs), ("closed_done", 0));
    assert_eq!(
        count(
            &e.w.pool,
            "SELECT count(*) FROM runs WHERE actor = 'steward' AND job_id IS NULL"
        )
        .await,
        1
    );

    // the next day: a new issue, and yesterday's is closed
    assert_eq!(
        o.report_tick_at("2026-11-21", 8).await,
        ReportOutcome::Opened("101".into())
    );
    assert_eq!(closed(&e.w), vec!["100".to_string()]);
    assert_eq!(created(&e.w).len(), 2);
    assert_eq!(
        o.report_tick_at("2026-11-21", 9).await,
        ReportOutcome::Waiting
    );
    assert_eq!(closed(&e.w), vec!["100".to_string()], "closed once");
    assert_eq!(
        count(&e.w.pool, "SELECT count(*) FROM ops_reports WHERE closed").await,
        1
    );
}

#[tokio::test]
async fn nothing_is_reported_with_the_steward_off_or_without_an_operations_repository() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, false, |_| {}).await;
    assert_eq!(
        e.w.orch.report_tick_at("2026-11-20", 12).await,
        ReportOutcome::Off
    );
    assert!(created(&e.w).is_empty());
    assert_eq!(
        count(&e.w.pool, "SELECT count(*) FROM ops_reports").await,
        0
    );

    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |c| c.gc.ops_repo = None).await;
    assert_eq!(
        e.w.orch.report_tick_at("2026-11-20", 12).await,
        ReportOutcome::Off
    );
    assert!(created(&e.w).is_empty());
}

#[tokio::test]
async fn an_issue_that_cannot_be_opened_is_recorded_and_tried_again_after_fifteen_minutes() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |_| {}).await;
    let o = &e.w.orch;
    e.w.set_flag("create_fail");
    assert!(matches!(
        o.report_tick_at("2026-11-20", 7).await,
        ReportOutcome::Failed(_)
    ));
    let (attempts, err): (i32, Option<String>) =
        sqlx::query_as("SELECT attempts, last_error FROM ops_reports")
            .fetch_one(&e.w.pool)
            .await
            .unwrap();
    assert_eq!(attempts, 1);
    assert!(err.unwrap().contains("could not open the report issue"));
    std::fs::remove_file(e.w.state_dir().join("create_fail")).unwrap();
    // the next minute's tick does nothing; the daily tick plus the 15 minute retry is all there is
    assert_eq!(
        o.report_tick_at("2026-11-20", 7).await,
        ReportOutcome::Waiting
    );
    assert!(created(&e.w).is_empty());
    sqlx::query("UPDATE ops_reports SET last_attempt_at = now() - interval '16 minutes'")
        .execute(&e.w.pool)
        .await
        .unwrap();
    assert_eq!(
        o.report_tick_at("2026-11-20", 7).await,
        ReportOutcome::Opened("100".into())
    );
    let attempts: i32 = sqlx::query_scalar("SELECT attempts FROM ops_reports")
        .fetch_one(&e.w.pool)
        .await
        .unwrap();
    assert_eq!(attempts, 2);
}

#[tokio::test]
async fn no_steward_answer_still_gives_a_report_of_the_facts_without_follow_ups() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |_| {}).await;
    failed_ticket(&e.w, "org/repo", "f1").await;
    e.w.set_flag("steward_fail");
    assert_eq!(
        e.w.orch.report_tick_at("2026-11-20", 7).await,
        ReportOutcome::Opened("100".into())
    );
    let made = created(&e.w);
    assert_eq!(made.len(), 1, "no follow-up without an answer");
    let body = made[0]["body"].as_str().unwrap();
    assert!(
        body.contains("No steward review was available") && body.contains("Failed tickets: 1"),
        "{body}"
    );
}

#[tokio::test]
async fn follow_ups_are_capped_at_three_a_day_and_one_per_key_while_it_is_open() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |_| {}).await;
    let o = &e.w.orch;
    let mut ids = vec![];
    for n in 0..4 {
        ids.push(failed_ticket(&e.w, "org/repo", &format!("f{n}")).await);
    }
    let keys: Vec<String> = ids.iter().map(|i| format!("failed:{i}")).collect();
    // the steward flags all four, one twice, and one key nobody offered
    let mut flagged: Vec<&str> = keys.iter().map(String::as_str).collect();
    flagged.insert(1, &keys[0]);
    flagged.push("made-up-key");
    report_answer(&e.w, &flagged);

    assert_eq!(
        o.report_tick_at("2026-11-20", 7).await,
        ReportOutcome::Opened("100".into())
    );
    let made = created(&e.w);
    assert_eq!(
        made.len(),
        1 + 3,
        "the report and at most three follow-ups: {made:?}"
    );
    for m in &made[1..] {
        let body = m["body"].as_str().unwrap();
        assert!(
            body.contains("Evidence:") && body.contains("the developer gave up"),
            "{body}"
        );
        assert_eq!(m["service"], OPS);
    }
    assert_eq!(
        count(&e.w.pool, "SELECT count(*) FROM ops_followups").await,
        3
    );
    assert!(comments(&e.w).iter().any(|c| c["ref"] == "100"
        && c["body"]
            .as_str()
            .unwrap()
            .contains("Follow-up issues opened")));
    assert!(
        !made[1..]
            .iter()
            .any(|m| m["body"].as_str().unwrap().contains("made-up-key")),
        "no issue for a key nobody offered"
    );

    // day two: the three open ones are not repeated; the fourth key gets its issue now
    assert_eq!(
        o.report_tick_at("2026-11-21", 7).await,
        ReportOutcome::Opened("104".into())
    );
    let made = created(&e.w);
    assert_eq!(made.len(), 4 + 1 + 1, "{} issues", made.len());
    assert_eq!(
        count(&e.w.pool, "SELECT count(*) FROM ops_followups").await,
        4
    );
    // day three: all four are still open
    o.report_tick_at("2026-11-22", 7).await;
    assert_eq!(created(&e.w).len(), 6 + 1, "only the report itself");

    // when the follow-up of one key is closed (its ticket ended) and the problem is still there, it gets a new one
    let (key, issue): (String, String) =
        sqlx::query_as("SELECT key, issue_ref FROM ops_followups ORDER BY key LIMIT 1")
            .fetch_one(&e.w.pool)
            .await
            .unwrap();
    let ops_id: i64 = sqlx::query_scalar("SELECT id FROM services WHERE external_id = $1")
        .bind(OPS)
        .fetch_one(&e.w.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO tickets (service_id, external_ref, title, state) VALUES ($1, $2, 'x', 'closed_done')")
        .bind(ops_id)
        .bind(&issue)
        .execute(&e.w.pool)
        .await
        .unwrap();
    let before = created(&e.w).len();
    o.report_tick_at("2026-11-23", 7).await;
    let made = created(&e.w);
    assert_eq!(
        made.len(),
        before + 2,
        "the report and one new follow-up for {key}"
    );
    assert!(made.last().unwrap()["body"]
        .as_str()
        .unwrap()
        .contains(&key));
}

#[tokio::test]
async fn hidden_repositories_are_not_counted_and_get_no_follow_ups() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |c| {
        c.hidden_repos = vec!["org/listed-hidden".into()]
    })
    .await;
    add_service(&e.w, "org/flagged-hidden", true).await;
    add_service(&e.w, "org/listed-hidden", false).await;
    let visible = failed_ticket(&e.w, "org/repo", "v1").await;
    let h1 = failed_ticket(&e.w, "org/flagged-hidden", "h1").await;
    let h2 = failed_ticket(&e.w, "org/listed-hidden", "h2").await;
    // old and stuck, and a job that waits, in the hidden ones too
    let stuck_visible: i64 = sqlx::query_scalar("INSERT INTO tickets (service_id, external_ref, state, updated_at) SELECT id, 's1', 'queued', now() - interval '5 days' FROM services WHERE external_id = 'org/repo' RETURNING id")
        .fetch_one(&e.w.pool).await.unwrap();
    for t in [visible, h1, h2] {
        sqlx::query("UPDATE tickets SET updated_at = now() - interval '5 days' WHERE id = $1")
            .bind(t)
            .execute(&e.w.pool)
            .await
            .unwrap();
    }
    for r in ["h3", "h4"] {
        for svc in ["org/flagged-hidden", "org/listed-hidden"] {
            let sid: i64 = sqlx::query_scalar("SELECT id FROM services WHERE external_id = $1")
                .bind(svc)
                .fetch_one(&e.w.pool)
                .await
                .unwrap();
            let t: i64 = sqlx::query_scalar("INSERT INTO tickets (service_id, external_ref, state, updated_at) VALUES ($1, $2, 'queued', now() - interval '6 days') RETURNING id")
                .bind(sid).bind(format!("{svc}{r}")).fetch_one(&e.w.pool).await.unwrap();
            sqlx::query("INSERT INTO jobs (ticket_id, kind, run_after) VALUES ($1, 'develop', now() - interval '9 hours')").bind(t).execute(&e.w.pool).await.unwrap();
        }
    }
    sqlx::query("INSERT INTO audit_events (actor, action, ticket_id, detail) SELECT 'worker', 'ticket.failed', id, '{\"reason\": \"gave up\"}' FROM tickets WHERE state = 'failed'")
        .execute(&e.w.pool).await.unwrap();
    let all: Vec<String> = [visible, h1, h2]
        .iter()
        .map(|i| format!("failed:{i}"))
        .collect();
    report_answer(&e.w, &all.iter().map(String::as_str).collect::<Vec<_>>());

    e.w.orch.report_tick_at("2026-11-20", 7).await;
    let f = last_report_facts(&e.w);
    assert_eq!(f["failed_tickets"]["count"], 1, "{f}");
    assert_eq!(f["gave_up_last_24h"]["count"], 1);
    assert_eq!(f["stuck_tickets"]["count"], 1, "{f}");
    assert_eq!(f["stuck_tickets"]["tickets"][0]["ticket"], stuck_visible);
    assert_eq!(
        f["jobs_waiting"]["count"], 0,
        "no job of a hidden repository is counted: {f}"
    );
    let by = f["open_tickets_by_state"].as_object().unwrap();
    assert_eq!(
        by.get("queued"),
        Some(&serde_json::json!(1)),
        "only the visible queued ticket counts: {by:?}"
    );
    assert_eq!(by.get("failed"), Some(&serde_json::json!(1)), "{by:?}");
    let cands: Vec<String> = f["anomaly_candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["key"].as_str().unwrap().to_string())
        .collect();
    assert!(
        cands.contains(&format!("failed:{visible}"))
            && !cands.contains(&format!("failed:{h1}"))
            && !cands.contains(&format!("failed:{h2}")),
        "{cands:?}"
    );
    let made = created(&e.w);
    assert_eq!(
        made.len(),
        2,
        "the report and one follow-up, for the visible failed ticket only: {made:?}"
    );
    assert!(!serde_json::to_string(&made).unwrap().contains("hidden"));
}

#[tokio::test]
async fn a_job_that_has_waited_for_hours_is_in_the_facts_as_an_anomaly_candidate() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |_| {}).await;
    let t = ticket(&e.w, "slow-1").await;
    sqlx::query("UPDATE jobs SET run_after = now() - interval '26 hours', kind = 'develop' WHERE ticket_id = $1")
        .bind(t)
        .execute(&e.w.pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE tickets SET state = 'queued', updated_at = now() - interval '4 days' WHERE id = $1",
    )
    .bind(t)
    .execute(&e.w.pool)
    .await
    .unwrap();
    report_answer(&e.w, &["oldest-job-waiting", &format!("stuck:{t}")]);
    e.w.orch.report_tick_at("2026-11-20", 7).await;
    let f = last_report_facts(&e.w);
    assert_eq!(f["jobs_waiting"]["count"], 1);
    assert!(f["jobs_waiting"]["oldest_age_secs"].as_i64().unwrap() >= 26 * 3600);
    assert_eq!(f["jobs_waiting"]["oldest_kind"], "develop");
    assert_eq!(f["stuck_tickets"]["tickets"][0]["ticket"], t);
    assert!(f["restarts_and_leader_changes"]
        .as_str()
        .unwrap()
        .starts_with("none recorded"));
    let made = created(&e.w);
    assert_eq!(
        made.len(),
        3,
        "the report, the waiting job and the stuck ticket"
    );
    assert!(
        made[1]["title"]
            .as_str()
            .unwrap()
            .contains("waiting for hours"),
        "{made:?}"
    );
    assert!(made[1]["body"]
        .as_str()
        .unwrap()
        .contains("has waited 1.1 days"));
}

#[tokio::test]
async fn closing_yesterdays_issue_is_retried_after_fifteen_minutes_not_every_tick() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |_| {}).await;
    let o = &e.w.orch;
    o.report_tick_at("2026-11-20", 7).await;
    e.w.set_flag("close_fail");
    assert_eq!(
        o.report_tick_at("2026-11-21", 7).await,
        ReportOutcome::Opened("101".into())
    );
    assert!(closed(&e.w).is_empty(), "the source refused");
    std::fs::remove_file(e.w.state_dir().join("close_fail")).unwrap();
    assert_eq!(
        o.report_tick_at("2026-11-21", 8).await,
        ReportOutcome::Waiting
    );
    assert!(closed(&e.w).is_empty(), "not retried on the next tick");
    sqlx::query("UPDATE ops_reports SET close_attempt_at = now() - interval '16 minutes'")
        .execute(&e.w.pool)
        .await
        .unwrap();
    o.report_tick_at("2026-11-21", 8).await;
    assert_eq!(closed(&e.w), vec!["100".to_string()]);
    assert_eq!(created(&e.w).len(), 2, "no third issue");
}
