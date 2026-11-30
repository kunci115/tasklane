//! A cleanup that needs a person starts as an issue (docs/design/08-restart-and-disk.md, part D), against a real
//! Postgres, a fake Docker and the fake source plug-in: the plan opens one issue, the level says who approves,
//! only the approved hash runs, and a plan that changed after the approval is refused.

mod common;

use common::*;
use serde_json::Value;
use sqlx::{PgPool, Row};
use tasklane_orchestrator::approval::{decide, ApprovalError, Decision, Principal};
use tasklane_orchestrator::gc::{
    AnyDocker, FakeDocker, GcMode, ImageRow, Marks, PassOutcome, PassResult, Scope, VolumeRow,
};

const DAY: i64 = 86_400;
const OPS: &str = "org/ops";

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// app:t0 .. app:t7 (t0 newest): under keep 5, t5 to t7 are superseded, 3 x 1000 bytes (level 1).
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

fn anon(c: char) -> String {
    c.to_string().repeat(64)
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
    ops: bool,
    tweak: impl FnOnce(&mut tasklane_orchestrator::Config),
) -> Env {
    let docker = FakeDocker::default();
    images(&docker);
    let d = docker.clone();
    let w = world(pool, move |c| {
        c.gc.mode = GcMode::On;
        c.gc.docker = AnyDocker::Fake(d);
        c.gc.pause = std::time::Duration::ZERO;
        if ops {
            c.gc.ops_repo = Some(OPS.into());
        }
        tweak(c);
    })
    .await;
    sqlx::query("INSERT INTO services (kind, source, external_id, mode) VALUES ('repo', 'test', $1, 'triage')")
        .bind(OPS)
        .execute(&w.pool)
        .await
        .unwrap();
    add_principal(&w.pool, "alice", "team_approver").await;
    add_principal(&w.pool, "mia", "member").await;
    add_principal(&w.pool, "root", "owner").await;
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

fn who(r: &str) -> Principal {
    Principal {
        channel: "console".into(),
        reference: r.into(),
    }
}

async fn ops_tickets(pool: &PgPool) -> Vec<(i64, String, i16, String)> {
    sqlx::query(
        "SELECT t.id, t.state, t.level, coalesce(t.plan_hash, '') AS h FROM tickets t JOIN services s ON s.id = t.service_id
         WHERE s.external_id = $1 ORDER BY t.id",
    )
    .bind(OPS)
    .fetch_all(pool)
    .await
    .unwrap()
    .iter()
    .map(|r| (r.get("id"), r.get("state"), r.get("level"), r.get("h")))
    .collect()
}

fn created(w: &World) -> Vec<Value> {
    serde_json::from_str(&w.read_state("created.json")).unwrap_or_default()
}

fn comments(w: &World) -> Vec<Value> {
    w.read_state("comments.log")
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn closed(w: &World) -> Vec<String> {
    w.read_state("closed.log")
        .lines()
        .map(str::to_string)
        .collect()
}

async fn run_status(pool: &PgPool) -> String {
    sqlx::query_scalar(
        "SELECT status FROM gc_runs WHERE ticket_id IS NOT NULL ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn approve(
    e: &Env,
    ticket: i64,
    hash: &str,
    by: &str,
) -> Result<tasklane_core::State, ApprovalError> {
    decide(
        &e.w.pool,
        ticket,
        &who(by),
        "console",
        Decision::Approve,
        hash,
    )
    .await
}

#[tokio::test]
async fn a_plan_with_a_volume_opens_exactly_one_issue_and_deletes_nothing() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |_| {}).await;
    volume(&e.docker, &anon('a'));
    let r = pass(&e).await;
    assert_eq!(r.status, "awaiting");
    assert_eq!(r.planned, 4, "three superseded images and one volume");
    assert!(
        e.docker.calls().is_empty(),
        "nothing is deleted before an approval"
    );

    let made = created(&e.w);
    assert_eq!(made.len(), 1);
    assert_eq!(made[0]["service"], OPS);
    let title = made[0]["title"].as_str().unwrap();
    assert!(
        title.starts_with("Disk cleanup 20") && title.contains(": 4 items, "),
        "{title}"
    );
    let t = ops_tickets(&e.w.pool).await;
    assert_eq!(t.len(), 1);
    let (id, state, level, hash) = t[0].clone();
    assert_eq!((state.as_str(), level), ("awaiting_approval", 2));
    let run_hash: String = sqlx::query_scalar("SELECT plan_hash FROM gc_runs WHERE ticket_id = $1")
        .bind(id)
        .fetch_one(&e.w.pool)
        .await
        .unwrap();
    assert_eq!(hash, run_hash);
    let body = made[0]["body"].as_str().unwrap();
    assert!(body.contains(&hash), "the body holds the plan hash");
    assert!(
        body.contains("Free space before")
            && body.contains("| Volumes | 1 |")
            && body.contains("Kept, and why")
    );
    assert_eq!(
        count(
            &e.w.pool,
            "SELECT count(*) FROM audit_events WHERE action = 'gc.issue_opened'"
        )
        .await,
        1
    );
    assert_eq!(count(&e.w.pool, "SELECT count(*) FROM jobs WHERE ticket_id IN (SELECT id FROM tickets WHERE service_id = (SELECT id FROM services WHERE external_id = 'org/ops'))").await, 0, "the sync does not triage it");

    // the same plan an hour later: the open issue stays, no second one
    let again = pass(&e).await;
    assert_eq!(again.status, "awaiting");
    assert_eq!(created(&e.w).len(), 1);
    assert_eq!(ops_tickets(&e.w.pool).await.len(), 1);
    assert_eq!(
        count(
            &e.w.pool,
            "SELECT count(*) FROM gc_runs WHERE ticket_id IS NOT NULL"
        )
        .await,
        1
    );
    assert!(e.docker.calls().is_empty());
}

#[tokio::test]
async fn a_changed_plan_replaces_the_open_issue_and_only_one_stays_open() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |_| {}).await;
    volume(&e.docker, &anon('a'));
    pass(&e).await;
    let first = ops_tickets(&e.w.pool).await[0].0;
    volume(&e.docker, &anon('b'));
    pass(&e).await;
    assert_eq!(created(&e.w).len(), 2);
    let t = ops_tickets(&e.w.pool).await;
    assert_eq!(t.len(), 2);
    assert_eq!((t[0].0, t[0].1.as_str()), (first, "closed_stale"));
    assert_eq!(t[1].1, "awaiting_approval");
    assert_eq!(
        count(
            &e.w.pool,
            "SELECT count(*) FROM gc_runs WHERE status = 'superseded'"
        )
        .await,
        1
    );
    // the old issue was told and closed
    assert_eq!(closed(&e.w), vec!["100".to_string()]);
    assert!(comments(&e.w).iter().any(|c| c["ref"] == "100"
        && c["body"]
            .as_str()
            .unwrap()
            .contains("replaced by a newer one")));
    assert_eq!(
        count(
            &e.w.pool,
            "SELECT count(*) FROM audit_events WHERE action = 'gc.superseded'"
        )
        .await,
        1
    );
    assert!(e.docker.calls().is_empty());
}

#[tokio::test]
async fn a_level_one_plan_runs_at_once_and_is_recorded_on_its_issue() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |_| {}).await;
    let r = pass(&e).await;
    assert_eq!((r.status.as_str(), r.planned, r.deleted), ("done", 3, 3));
    assert_eq!(
        e.docker.calls(),
        vec!["rmi sha256:a7", "rmi sha256:a6", "rmi sha256:a5"]
    );
    let t = ops_tickets(&e.w.pool).await;
    assert_eq!(t.len(), 1, "an issue is opened even for level 1");
    assert_eq!((t[0].1.as_str(), t[0].2), ("closed_done", 1));
    assert!(!t[0].3.is_empty(), "the ticket carries the plan hash");
    assert_eq!(created(&e.w).len(), 1);
    let said = comments(&e.w);
    assert_eq!(said.len(), 1);
    let text = said[0]["body"].as_str().unwrap();
    assert!(
        text.contains("Disk cleanup finished")
            && text.contains("Deleted: 3 item(s)")
            && text.contains("Free space:"),
        "{text}"
    );
    assert_eq!(closed(&e.w), vec!["100".to_string()]);
    assert_eq!(run_status(&e.w.pool).await, "done");
    let acts = audit_actions(&e.w.pool, t[0].0).await;
    assert!(
        acts.contains(&"gc.issue_opened".to_string()) && acts.contains(&"gc.executed".to_string()),
        "{acts:?}"
    );
    assert_eq!(
        count(
            &e.w.pool,
            "SELECT count(*) FROM gc_items WHERE status = 'deleted'"
        )
        .await,
        3
    );
    // nothing more to do the next hour: no new issue
    let again = pass(&e).await;
    assert_eq!(again.planned, 0);
    assert_eq!(created(&e.w).len(), 1);
}

#[tokio::test]
async fn with_leftovers_switched_on_an_anonymous_volume_is_level_one_and_a_named_one_still_waits() {
    let Some(pool) = test_pool().await else {
        return;
    };
    // on: the volume is a leftover (30 days old, nobody named it), so the plan needs no approval
    let e = env(pool.clone(), true, |c| {
        c.gc.policy.leftover_volume_hours = 24
    })
    .await;
    volume(&e.docker, &anon('a'));
    let r = pass(&e).await;
    assert_eq!((r.status.as_str(), r.planned, r.deleted), ("done", 4, 4));
    assert!(
        e.docker
            .calls()
            .contains(&format!("volume rm {}", anon('a'))),
        "{:?}",
        e.docker.calls()
    );
    let t = ops_tickets(&e.w.pool).await;
    assert_eq!(t.len(), 1);
    assert_eq!((t[0].1.as_str(), t[0].2), ("closed_done", 1));
    let made = created(&e.w);
    let body = made[0]["body"].as_str().unwrap();
    assert!(
        body.contains("**Level 1**") && body.contains("| Volumes | 1 |"),
        "{body}"
    );
}

#[tokio::test]
async fn with_leftovers_switched_on_a_named_volume_on_the_owners_list_still_needs_an_approval() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |c| {
        c.gc.policy.leftover_volume_hours = 24;
        c.gc.policy.volume_patterns = vec!["*_db-data".into()];
    })
    .await;
    volume(&e.docker, "lane7_db-data");
    let r = pass(&e).await;
    assert_eq!(r.status, "awaiting");
    assert!(
        !e.docker.calls().iter().any(|c| c.starts_with("volume rm")),
        "nothing is deleted before an approval"
    );
    let t = ops_tickets(&e.w.pool).await;
    assert_eq!((t[0].1.as_str(), t[0].2), ("awaiting_approval", 2));
}

#[tokio::test]
async fn a_plan_over_the_budget_is_level_two_and_waits_even_with_images_only() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |c| c.gc.auto_bytes = 2_000).await;
    let r = pass(&e).await;
    assert_eq!(r.status, "awaiting");
    assert!(e.docker.calls().is_empty());
    let t = ops_tickets(&e.w.pool).await;
    assert_eq!((t[0].1.as_str(), t[0].2), ("awaiting_approval", 2));
}

#[tokio::test]
async fn a_level_two_plan_waits_a_member_is_refused_and_a_team_approver_lets_it_run() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |_| {}).await;
    let v = anon('a');
    volume(&e.docker, &v);
    pass(&e).await;
    let (id, _, _, hash) = ops_tickets(&e.w.pool).await.remove(0);

    // nothing runs while nobody decided
    assert!(drive(&e.w).await.is_empty());
    assert!(e.docker.calls().is_empty());
    // a member, and a stranger, may not approve
    match approve(&e, id, &hash, "mia").await {
        Err(ApprovalError::NotAllowed(m)) => assert!(m.contains("level 2"), "{m}"),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        approve(&e, id, &hash, "nobody").await,
        Err(ApprovalError::NotAllowed(_))
    ));
    assert_eq!(state(&e.w.pool, id).await, "awaiting_approval");
    assert!(drive(&e.w).await.is_empty());
    assert!(e.docker.calls().is_empty());

    // a team approver may
    assert_eq!(
        approve(&e, id, &hash, "alice").await.unwrap(),
        tasklane_core::State::Queued
    );
    assert_eq!(run_status(&e.w.pool).await, "approved");
    let ran = drive(&e.w).await;
    assert_eq!(ran.len(), 1, "{ran:?}");
    assert_eq!(state(&e.w.pool, id).await, "closed_done");
    let calls = e.docker.calls();
    assert_eq!(calls.len(), 4, "{calls:?}");
    assert!(calls.contains(&format!("volume rm {v}")));
    assert_eq!(run_status(&e.w.pool).await, "done");
    let acts = audit_actions(&e.w.pool, id).await;
    assert!(
        acts.contains(&"ticket.decided".to_string()) && acts.contains(&"gc.executed".to_string()),
        "{acts:?}"
    );
    let said = comments(&e.w);
    assert!(said.last().unwrap()["body"]
        .as_str()
        .unwrap()
        .contains("Deleted: 4 item(s)"));
    assert_eq!(closed(&e.w), vec!["100".to_string()]);
    assert_eq!(
        count(
            &e.w.pool,
            "SELECT count(*) FROM gc_items WHERE status = 'deleted'"
        )
        .await,
        4
    );
}

#[tokio::test]
async fn a_level_three_plan_needs_the_owner() {
    let Some(pool) = test_pool().await else {
        return;
    };
    // a volume the owner protected after it was planned would be outside policy: here a plan over 100 GB
    let e = env(pool, true, |_| {}).await;
    e.docker.with(|s| {
        s.build_cache.total = 150_000_000_000;
        s.build_cache.reclaimable = 150_000_000_000;
    });
    pass(&e).await;
    let (id, st, level, hash) = ops_tickets(&e.w.pool).await.remove(0);
    assert_eq!((st.as_str(), level), ("awaiting_approval", 3));
    assert!(matches!(
        approve(&e, id, &hash, "alice").await,
        Err(ApprovalError::NotAllowed(_))
    ));
    approve(&e, id, &hash, "root").await.unwrap();
    drive(&e.w).await;
    assert_eq!(state(&e.w.pool, id).await, "closed_done");
    assert!(e.docker.calls().iter().any(|c| c.starts_with("prune")));
}

#[tokio::test]
async fn a_stale_hash_is_refused() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |_| {}).await;
    volume(&e.docker, &anon('a'));
    pass(&e).await;
    let (id, ..) = ops_tickets(&e.w.pool).await.remove(0);
    let r = approve(&e, id, "0000-an-older-plan", "alice").await;
    assert!(matches!(r, Err(ApprovalError::StalePlan)), "{r:?}");
    assert_eq!(state(&e.w.pool, id).await, "awaiting_approval");
    assert!(drive(&e.w).await.is_empty());
    assert!(e.docker.calls().is_empty());
}

#[tokio::test]
async fn the_executor_refuses_a_plan_that_changed_after_it_was_approved() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |_| {}).await;
    volume(&e.docker, &anon('a'));
    pass(&e).await;
    let (id, _, _, hash) = ops_tickets(&e.w.pool).await.remove(0);
    approve(&e, id, &hash, "alice").await.unwrap();
    // somebody edits the stored plan after the approval: the volume's name is swapped
    sqlx::query("UPDATE gc_items SET ref = 'customer-data' WHERE class = 'volume'")
        .execute(&e.w.pool)
        .await
        .unwrap();
    drive(&e.w).await;
    assert!(e.docker.calls().is_empty(), "calls: {:?}", e.docker.calls());
    assert_eq!(state(&e.w.pool, id).await, "failed");
    assert_eq!(run_status(&e.w.pool).await, "refused");
    let why: String = sqlx::query_scalar("SELECT last_error FROM tickets WHERE id = $1")
        .bind(id)
        .fetch_one(&e.w.pool)
        .await
        .unwrap();
    assert!(
        why.contains("not deleting anything") && why.contains("changed after it was made"),
        "{why}"
    );
    assert_eq!(
        count(
            &e.w.pool,
            "SELECT count(*) FROM audit_events WHERE action = 'gc.refused'"
        )
        .await,
        1
    );
    assert!(closed(&e.w).is_empty(), "the issue stays open for a person");
}

#[tokio::test]
async fn an_item_added_after_the_approval_is_refused_too() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |_| {}).await;
    volume(&e.docker, &anon('a'));
    pass(&e).await;
    let (id, _, _, hash) = ops_tickets(&e.w.pool).await.remove(0);
    approve(&e, id, &hash, "alice").await.unwrap();
    sqlx::query(
        "INSERT INTO gc_items (run_id, ord, class, ref, bytes, reason) SELECT id, 99, 'volume', 'prod-db', 1, 'added' FROM gc_runs WHERE ticket_id = $1",
    )
    .bind(id)
    .execute(&e.w.pool)
    .await
    .unwrap();
    drive(&e.w).await;
    assert!(e.docker.calls().is_empty());
    assert_eq!(state(&e.w.pool, id).await, "failed");
}

#[tokio::test]
async fn a_plan_whose_ticket_hash_was_changed_is_refused() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |_| {}).await;
    volume(&e.docker, &anon('a'));
    pass(&e).await;
    let (id, _, _, hash) = ops_tickets(&e.w.pool).await.remove(0);
    approve(&e, id, &hash, "alice").await.unwrap();
    // the approval row is for another hash than the stored plan
    sqlx::query("UPDATE approvals SET plan_hash = 'something-else' WHERE ticket_id = $1")
        .bind(id)
        .execute(&e.w.pool)
        .await
        .unwrap();
    drive(&e.w).await;
    assert!(e.docker.calls().is_empty());
    assert_eq!(state(&e.w.pool, id).await, "failed");
    let why: String = sqlx::query_scalar("SELECT last_error FROM tickets WHERE id = $1")
        .bind(id)
        .fetch_one(&e.w.pool)
        .await
        .unwrap();
    assert!(why.contains("nobody approved this exact plan"), "{why}");
}

#[tokio::test]
async fn an_item_that_became_protected_after_the_approval_is_skipped() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |_| {}).await;
    let v = anon('a');
    volume(&e.docker, &v);
    pass(&e).await;
    let (id, _, _, hash) = ops_tickets(&e.w.pool).await.remove(0);
    approve(&e, id, &hash, "alice").await.unwrap();
    // a container starts using the volume while the plan waited
    e.docker.with(|s| {
        s.containers.push(tasklane_orchestrator::gc::ContainerRef {
            id: "c1".into(),
            name: "late".into(),
            image_id: "sha256:zz".into(),
            image_name: "x".into(),
            volumes: vec![v.clone()],
        })
    });
    drive(&e.w).await;
    assert!(
        !e.docker.calls().iter().any(|c| c.contains(&v)),
        "{:?}",
        e.docker.calls()
    );
    assert_eq!(state(&e.w.pool, id).await, "closed_done");
    let text = comments(&e.w).last().unwrap()["body"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        text.contains("Skipped: 1") && text.contains("used by a container"),
        "{text}"
    );
}

#[tokio::test]
async fn a_failed_delete_fails_the_ticket_and_leaves_the_issue_open() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |_| {}).await;
    let v = anon('a');
    volume(&e.docker, &v);
    pass(&e).await;
    let (id, _, _, hash) = ops_tickets(&e.w.pool).await.remove(0);
    approve(&e, id, &hash, "alice").await.unwrap();
    e.docker
        .with(|s| s.failures = vec![(v.clone(), "volume is in use".into())]);
    drive(&e.w).await;
    assert_eq!(
        state(&e.w.pool, id).await,
        "failed",
        "it shows under Needs you"
    );
    assert_eq!(run_status(&e.w.pool).await, "partial");
    assert!(closed(&e.w).is_empty());
    let text = comments(&e.w)
        .iter()
        .filter_map(|c| c["body"].as_str())
        .find(|b| b.contains("stopped before the end"))
        .map(str::to_string)
        .unwrap();
    assert!(
        text.contains("Failed: 1") && text.contains("Deleted: 3"),
        "{text}"
    );
    // a person presses Try again once the cause is gone: only what is left runs
    e.docker.with(|s| s.failures.clear());
    tasklane_orchestrator::approval::retry_or_close(&e.w.pool, id, &who("alice"), false)
        .await
        .unwrap();
    drive(&e.w).await;
    assert_eq!(state(&e.w.pool, id).await, "closed_done");
    assert_eq!(
        e.docker.calls().len(),
        5,
        "three images, the volume twice: {:?}",
        e.docker.calls()
    );
    assert_eq!(closed(&e.w), vec!["100".to_string()]);
}

#[tokio::test]
async fn if_the_issue_cannot_be_opened_nothing_is_deleted_and_the_next_tick_tries_again() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |_| {}).await;
    e.w.set_flag("create_fail");
    let r = pass(&e).await;
    assert_eq!(r.status, "failed");
    assert!(
        e.docker.calls().is_empty(),
        "no issue, no deletion, even at level 1"
    );
    let (status, error): (String, Option<String>) =
        sqlx::query_as("SELECT status, error FROM gc_runs ORDER BY id DESC LIMIT 1")
            .fetch_one(&e.w.pool)
            .await
            .unwrap();
    assert_eq!(status, "failed");
    assert!(error
        .unwrap()
        .contains("could not open the cleanup issue in org/ops"));
    assert!(ops_tickets(&e.w.pool).await.is_empty());
    // the plug-in works again: the next pass opens the issue and runs the level 1 plan
    std::fs::remove_file(e.w.state_dir().join("create_fail")).unwrap();
    let r = pass(&e).await;
    assert_eq!((r.status.as_str(), r.deleted), ("done", 3));
    assert_eq!(created(&e.w).len(), 1);
}

#[tokio::test]
async fn an_ops_repository_the_install_does_not_know_fails_the_pass() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |c| c.gc.ops_repo = Some("org/unknown".into())).await;
    let r = pass(&e).await;
    assert_eq!(r.status, "failed");
    assert!(e.docker.calls().is_empty());
    let error: String = sqlx::query_scalar("SELECT error FROM gc_runs ORDER BY id DESC LIMIT 1")
        .fetch_one(&e.w.pool)
        .await
        .unwrap();
    assert!(
        error.contains("not a repository this install knows"),
        "{error}"
    );
}

#[tokio::test]
async fn at_the_critical_mark_only_the_rebuildable_items_run_and_the_issue_says_so() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |_| {}).await;
    let v = anon('a');
    volume(&e.docker, &v);
    e.w.orch
        .config()
        .gc
        .live
        .observe(1, &Marks::from_gb(100, 50, 20, 10));
    let r = pass(&e).await;
    assert_eq!(r.status, "awaiting", "the volume still waits");
    let calls = e.docker.calls();
    assert_eq!(
        calls,
        vec!["rmi sha256:a7", "rmi sha256:a6", "rmi sha256:a5"],
        "no volume: {calls:?}"
    );
    assert_eq!(e.docker.with(|s| s.volumes.len()), 1);
    let (id, state_, level, hash) = ops_tickets(&e.w.pool).await.remove(0);
    assert_eq!((state_.as_str(), level), ("awaiting_approval", 2));
    let said = comments(&e.w);
    assert_eq!(said.len(), 1);
    let text = said[0]["body"].as_str().unwrap();
    assert!(
        text.contains("The disk is critical")
            && text.contains("3 deleted")
            && text.contains("1 item(s) wait for approval"),
        "{text}"
    );
    let rows: Vec<(String, String)> =
        sqlx::query("SELECT class, status FROM gc_items ORDER BY ord")
            .fetch_all(&e.w.pool)
            .await
            .unwrap()
            .iter()
            .map(|r| (r.get("class"), r.get("status")))
            .collect();
    assert_eq!(rows.iter().filter(|(_, s)| s == "deleted").count(), 3);
    assert!(rows.contains(&("volume".to_string(), "planned".to_string())));
    // a person approves the rest; the hash still matches although three items are done
    approve(&e, id, &hash, "alice").await.unwrap();
    drive(&e.w).await;
    assert_eq!(state(&e.w.pool, id).await, "closed_done");
    assert_eq!(e.docker.calls().len(), 4);
    let last = comments(&e.w).last().unwrap()["body"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        last.contains("ran without waiting for approval"),
        "the result says so: {last}"
    );
}

#[tokio::test]
async fn at_the_critical_mark_a_plan_of_rebuildable_items_over_the_budget_runs_without_waiting() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |c| c.gc.auto_bytes = 2_000).await;
    e.w.orch
        .config()
        .gc
        .live
        .observe(1, &Marks::from_gb(100, 50, 20, 10));
    let r = pass(&e).await;
    assert_eq!((r.status.as_str(), r.deleted), ("done", 3));
    let t = ops_tickets(&e.w.pool).await;
    assert_eq!(
        (t[0].1.as_str(), t[0].2),
        ("closed_done", 2),
        "level 2, but nothing was left to approve"
    );
    let text = comments(&e.w).last().unwrap()["body"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(text.contains("ran without waiting for approval"), "{text}");
    assert_eq!(closed(&e.w).len(), 1);
}

#[tokio::test]
async fn a_rejected_plan_closes_its_issue_and_deletes_nothing() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |_| {}).await;
    volume(&e.docker, &anon('a'));
    pass(&e).await;
    let (id, _, _, hash) = ops_tickets(&e.w.pool).await.remove(0);
    decide(
        &e.w.pool,
        id,
        &who("alice"),
        "console",
        Decision::Reject,
        &hash,
    )
    .await
    .unwrap();
    assert_eq!(state(&e.w.pool, id).await, "closed_rejected");
    e.w.orch.gc_settle_issues().await;
    assert_eq!(run_status(&e.w.pool).await, "rejected");
    assert_eq!(closed(&e.w), vec!["100".to_string()]);
    assert!(comments(&e.w).last().unwrap()["body"]
        .as_str()
        .unwrap()
        .contains("Nothing was deleted"));
    assert!(drive(&e.w).await.is_empty());
    assert!(e.docker.calls().is_empty());
}

#[tokio::test]
async fn with_the_setting_unset_the_pass_deletes_by_policy_and_opens_no_issue() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, false, |_| {}).await;
    volume(&e.docker, &anon('a'));
    let r = pass(&e).await;
    assert_eq!((r.status.as_str(), r.planned, r.deleted), ("done", 4, 4));
    assert_eq!(e.docker.calls().len(), 4);
    assert!(created(&e.w).is_empty());
    assert!(ops_tickets(&e.w.pool).await.is_empty());
    assert_eq!(
        count(
            &e.w.pool,
            "SELECT count(*) FROM gc_runs WHERE ticket_id IS NOT NULL"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn a_plan_only_pass_never_opens_an_issue() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let e = env(pool, true, |_| {}).await;
    volume(&e.docker, &anon('a'));
    let out =
        e.w.orch
            .gc_pass(Some(Scope::All), "manual", "console:admin", true, None)
            .await
            .unwrap();
    assert!(matches!(out, PassOutcome::Ran(_)));
    assert!(created(&e.w).is_empty());
    assert!(e.docker.calls().is_empty());
}
