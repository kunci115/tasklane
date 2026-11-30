//! The sync job against a real database and the fake source.

mod common;
use common::*;

use tasklane_orchestrator::sync::{Noted, SyncReport};
use tasklane_orchestrator::MARKER;

fn write(w: &World, name: &str, v: serde_json::Value) {
    std::fs::write(w.state_dir().join(name), v.to_string()).unwrap();
}

#[tokio::test]
async fn new_repos_start_read_only_and_new_issues_become_tickets_once() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    write(
        &w,
        "services.json",
        serde_json::json!([
            {"external_id": "org/new", "default_branch": "trunk", "archived": false, "private": true},
            {"external_id": "org/old", "default_branch": "main", "archived": true, "private": true},
            {"external_id": "org/repo", "default_branch": "main", "archived": false, "private": true}
        ]),
    );
    write(
        &w,
        "changes.json",
        serde_json::json!([
            {"service": "org/new", "ref": "1", "kind": "issue", "updated_at": "t"},
            {"service": "org/old", "ref": "2", "kind": "issue", "updated_at": "t"},
            {"service": "org/new", "ref": "3", "kind": "pr", "updated_at": "t"},
            {"service": "org/repo", "ref": "9", "kind": "issue", "updated_at": "t"}
        ]),
    );
    let r = w.orch.sync_once().await.unwrap();
    assert_eq!(
        r,
        SyncReport {
            services_seen: 3,
            tickets_created: 2,
            tickets_resumed: 0
        }
    );

    let modes: Vec<(String, String)> =
        sqlx::query_as("SELECT external_id, mode FROM services ORDER BY external_id")
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        modes,
        vec![
            ("org/new".into(), "triage".into()),
            ("org/old".into(), "watch".into()),
            ("org/repo".into(), "full".into())
        ]
    );
    let facts: serde_json::Value =
        sqlx::query_scalar("SELECT facts FROM services WHERE external_id = 'org/new'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(facts["default_branch"], "trunk");
    assert_eq!(
        facts["test_command"], "pytest",
        "facts were detected for the new repo"
    );
    assert_eq!(
        count(&w.pool, "SELECT count(*) FROM jobs WHERE kind = 'triage'").await,
        2
    );
    // the cursor moved
    let cursor: String =
        sqlx::query_scalar("SELECT value FROM sync_state WHERE key = 'changes_cursor'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(cursor, "c4");

    // the same issues again create nothing
    let r = w.orch.sync_once().await.unwrap();
    assert_eq!((r.tickets_created, r.tickets_resumed), (0, 0));
    assert_eq!(count(&w.pool, "SELECT count(*) FROM tickets").await, 2);
}

#[tokio::test]
async fn in_a_triage_repo_every_ticket_waits_for_a_person_and_an_approval_does_not_change_the_mode()
{
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    add_principal(&w.pool, "alice", "team_approver").await;
    sqlx::query("UPDATE services SET mode = 'triage'")
        .execute(&w.pool)
        .await
        .unwrap();
    let t = ticket(&w, "T-plain").await;
    drive(&w).await;
    assert_eq!(
        state(&w.pool, t).await,
        "awaiting_approval",
        "a read-only repo does not start work by itself"
    );

    let hash: String = sqlx::query_scalar("SELECT plan_hash FROM tickets WHERE id = $1")
        .bind(t)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    let who = tasklane_orchestrator::approval::Principal {
        channel: "console".into(),
        reference: "alice".into(),
    };
    tasklane_orchestrator::approval::decide(
        &w.pool,
        t,
        &who,
        "console",
        tasklane_orchestrator::approval::Decision::Approve,
        &hash,
    )
    .await
    .unwrap();
    let mode: String = sqlx::query_scalar("SELECT mode FROM services")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        mode, "triage",
        "an approval never raises the mode by itself"
    );
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    // the next ticket of the same repository asks again
    let next = ticket(&w, "T-plain-2").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, next).await, "awaiting_approval");
}

#[tokio::test]
async fn a_reply_from_a_person_resumes_a_ticket_that_asked_a_question_but_our_own_comment_does_not()
{
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let t = ticket(&w, "T-ask").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "needs_info");

    // our own question is the last comment: nothing happens
    write(
        &w,
        "comments_T-ask.json",
        serde_json::json!([{"author": "bot", "body": format!("Which page?\n\n{MARKER}"), "at": "t"}]),
    );
    assert_eq!(
        w.orch.note_issue("org/repo", "T-ask").await.unwrap(),
        Noted::Nothing
    );
    assert_eq!(state(&w.pool, t).await, "needs_info");

    // a person answers
    write(
        &w,
        "comments_T-ask.json",
        serde_json::json!([
            {"author": "bot", "body": format!("Which page?\n\n{MARKER}"), "at": "t"},
            {"author": "sam", "body": "The report page", "at": "t2"}
        ]),
    );
    assert_eq!(
        w.orch.note_issue("org/repo", "T-ask").await.unwrap(),
        Noted::Resumed
    );
    assert_eq!(state(&w.pool, t).await, "new");
    assert_eq!(
        count(
            &w.pool,
            "SELECT count(*) FROM jobs WHERE kind = 'triage' AND status = 'queued'"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn a_repository_owned_by_another_install_is_left_alone_until_a_person_takes_it_over() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    write(
        &w,
        "services.json",
        serde_json::json!([{"external_id": "org/shared", "default_branch": "main", "archived": false, "private": true}]),
    );
    write(
        &w,
        "owner.json",
        serde_json::json!({"mine": false, "owner": "office_bbbb2222"}),
    );
    write(
        &w,
        "changes.json",
        serde_json::json!([{"service": "org/shared", "ref": "1", "kind": "issue", "updated_at": "t"}]),
    );
    let r = w.orch.sync_once().await.unwrap();
    assert_eq!(
        r.tickets_created, 0,
        "no ticket for a repository somebody else owns"
    );
    let (state, name): (String, Option<String>) = sqlx::query_as(
        "SELECT owner_state, owner_name FROM services WHERE external_id = 'org/shared'",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        (state.as_str(), name.as_deref()),
        ("foreign", Some("office_bbbb2222"))
    );
    assert_eq!(
        count(
            &w.pool,
            "SELECT count(*) FROM audit_events WHERE action = 'service.owned_elsewhere'"
        )
        .await,
        1
    );

    // a result is trusted for a while: asking again does not call the source again
    let calls = w.read_state("owner_calls.log").lines().count();
    w.orch.sync_once().await.unwrap();
    assert_eq!(w.read_state("owner_calls.log").lines().count(), calls);

    // a person takes the repository over: its issues become tickets
    let id: i64 = sqlx::query_scalar("SELECT id FROM services WHERE external_id = 'org/shared'")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        w.orch.take_over(id).await.unwrap(),
        tasklane_orchestrator::Owner::Mine
    );
    let r = w.orch.sync_once().await.unwrap();
    assert_eq!(r.tickets_created, 1);
    assert_eq!(
        count(
            &w.pool,
            "SELECT count(*) FROM audit_events WHERE action = 'service.takeover'"
        )
        .await,
        1
    );

    // switching it to watch gives the claim back
    w.orch.release_owner(id).await;
    let state: String = sqlx::query_scalar("SELECT owner_state FROM services WHERE id = $1")
        .bind(id)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(state, "unknown");
    assert!(w.read_state("owner_calls.log").contains("release_repo"));
}

#[tokio::test]
async fn work_already_queued_for_a_repository_owned_elsewhere_waits() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let t = ticket(&w, "7").await;
    sqlx::query("UPDATE services SET owner_state = 'foreign', owner_name = 'office_bbbb2222', owner_checked_at = now()")
        .execute(&w.pool)
        .await
        .unwrap();
    let results = drive(&w).await;
    assert!(
        results.iter().all(|r| matches!(
            r,
            tasklane_orchestrator::RunResult::Waiting | tasklane_orchestrator::RunResult::Idle
        )),
        "{results:?}"
    );
    assert_eq!(state(&w.pool, t).await, "new", "nothing was done for it");
}

#[tokio::test]
async fn a_repository_the_source_stops_listing_is_archived_and_returns_when_listed_again() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let repo = |n: &str| serde_json::json!({"external_id": n, "default_branch": "main", "archived": false, "private": true});
    write(
        &w,
        "services.json",
        serde_json::json!([repo("org/a"), repo("org/b")]),
    );
    w.orch.sync_once().await.unwrap();
    write(&w, "services.json", serde_json::json!([repo("org/a")]));
    w.orch.sync_once().await.unwrap();
    let live = |name: &'static str| {
        let pool = w.pool.clone();
        async move {
            sqlx::query_scalar::<_, bool>(
                "SELECT NOT archived FROM services WHERE external_id = $1",
            )
            .bind(name)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert!(live("org/a").await);
    assert!(!live("org/b").await, "no longer listed, so off the board");
    write(
        &w,
        "services.json",
        serde_json::json!([repo("org/a"), repo("org/b")]),
    );
    w.orch.sync_once().await.unwrap();
    assert!(live("org/b").await);
}

#[tokio::test]
async fn a_ticket_whose_issue_was_closed_on_the_source_is_closed_and_its_waiting_job_dropped() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    write(
        &w,
        "services.json",
        serde_json::json!([
            {"external_id": "org/repo", "default_branch": "main", "archived": false, "private": true}
        ]),
    );
    let shut = ticket(&w, "closed-1").await;
    let open = ticket(&w, "still-open").await;

    w.orch.sync_once().await.unwrap();

    assert_eq!(state(&w.pool, shut).await, "closed_rejected");
    assert_eq!(state(&w.pool, open).await, "new");
    assert_eq!(
        count(
            &w.pool,
            &format!("SELECT count(*) FROM jobs WHERE ticket_id = {shut} AND status = 'queued'")
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &w.pool,
            &format!("SELECT count(*) FROM jobs WHERE ticket_id = {open} AND status = 'queued'")
        )
        .await,
        1
    );
    assert!(audit_actions(&w.pool, shut)
        .await
        .contains(&"ticket.closed_by_person".to_string()));

    // a ticket whose change was merged ends as done, not as rejected
    let merged = ticket(&w, "closed-2").await;
    sqlx::query("UPDATE tickets SET state = 'merged' WHERE id = $1")
        .bind(merged)
        .execute(&w.pool)
        .await
        .unwrap();
    w.orch.sync_once().await.unwrap();
    assert_eq!(state(&w.pool, merged).await, "closed_done");
}

#[tokio::test]
async fn an_ended_ticket_gets_its_pull_request_and_branch_taken_away_once_and_only_after_a_while() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    write(
        &w,
        "services.json",
        serde_json::json!([
            {"external_id": "org/repo", "default_branch": "main", "archived": false, "private": true}
        ]),
    );
    let with_pr = ticket(&w, "T-pr").await;
    let without_pr = ticket(&w, "T-none").await;
    let fresh = ticket(&w, "T-fresh").await;
    let unknown_head = ticket(&w, "T-nohead").await;
    let by_hand = ticket(&w, "T-hand").await;
    sqlx::query("UPDATE tickets SET person_pushed = true WHERE id = $1")
        .bind(by_hand)
        .execute(&w.pool)
        .await
        .unwrap();
    for (id, pr, head, ago) in [
        (with_pr, Some("7"), Some("abc123"), "1 hour"),
        (without_pr, None, None, "1 hour"),
        (fresh, Some("8"), Some("def456"), "1 minute"),
        (unknown_head, Some("9"), None, "1 hour"),
        (by_hand, Some("10"), Some("fed789"), "1 hour"),
    ] {
        sqlx::query(&format!(
            "UPDATE tickets SET state = 'closed_rejected', pr_ref = $2, pushed_head = $3, updated_at = now() - interval '{ago}' WHERE id = $1"
        ))
        .bind(id)
        .bind(pr)
        .bind(head)
        .execute(&w.pool)
        .await
        .unwrap();
    }

    w.orch.sync_once().await.unwrap();

    let log = std::fs::read_to_string(w.state_dir().join("finish.log")).unwrap();
    let calls: Vec<serde_json::Value> = log
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(calls.len(), 1, "{log}");
    assert_eq!(calls[0]["pr"], "7");
    assert_eq!(calls[0]["expect_head"], "abc123");
    let cleaned = |id: i64| {
        let pool = w.pool.clone();
        async move {
            count(
                &pool,
                &format!("SELECT count(*) FROM tickets WHERE id = {id} AND cleaned_at IS NOT NULL"),
            )
            .await
        }
    };
    assert_eq!(cleaned(with_pr).await, 1);
    assert_eq!(cleaned(without_pr).await, 1);
    assert_eq!(cleaned(unknown_head).await, 1);
    assert_eq!(
        cleaned(by_hand).await,
        1,
        "marked done, but nothing was removed"
    );
    assert_eq!(cleaned(fresh).await, 0, "ten minutes have not passed");
    assert!(audit_actions(&w.pool, with_pr)
        .await
        .contains(&"ticket.cleaned".to_string()));

    // a second pass does not touch it again
    w.orch.sync_once().await.unwrap();
    let log = std::fs::read_to_string(w.state_dir().join("finish.log")).unwrap();
    assert_eq!(log.lines().count(), 1);
}

#[tokio::test]
async fn a_failed_ticket_whose_pull_request_a_person_fixed_goes_back_to_work_and_the_rest_stay_failed(
) {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    write(
        &w,
        "services.json",
        serde_json::json!([
            {"external_id": "org/repo", "default_branch": "main", "archived": false, "private": true}
        ]),
    );
    const CI: &str = "CI failed: tests (2 runs)";
    let fixed = ticket(&w, "T-fixed").await;
    let untouched = ticket(&w, "T-untouched").await;
    let still_red = ticket(&w, "T-red").await;
    let other_reason = ticket(&w, "T-other").await;
    let merged = ticket(&w, "T-merged").await;
    // (ticket, pull request, reason, head pushed by tasklane)
    for (id, pr, reason) in [
        (fixed, "21", CI),
        (untouched, "22", CI),
        (still_red, "23", CI),
        (
            other_reason,
            "24",
            "the merge was refused three times (checks_failing)",
        ),
        (merged, "25", CI),
    ] {
        sqlx::query("DELETE FROM jobs WHERE ticket_id = $1")
            .bind(id)
            .execute(&w.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE tickets SET state = 'failed', branch = $4, pr_ref = $2, pushed_head = 'old', head_sha = 'old', last_error = $3 WHERE id = $1")
            .bind(id)
            .bind(pr)
            .bind(reason)
            .bind(format!("tasklane/{id}"))
            .execute(&w.pool)
            .await
            .unwrap();
    }
    for (pr, head, merged_flag) in [
        ("21", "new", false),
        ("22", "old", false),
        ("23", "new", false),
        ("24", "new", false),
        ("25", "new", true),
    ] {
        write(
            &w,
            &format!("pull_{pr}.json"),
            serde_json::json!({"base": "main", "state": if merged_flag { "closed" } else { "open" }, "head_sha": head, "merged": merged_flag}),
        );
    }
    let checks = |state: &str, head: &str| {
        serde_json::json!({"head_sha": head, "state": state,
            "checks": [{"name": "tests", "state": if state == "success" { "success" } else { "failure" }}]})
    };
    write(&w, "checks_21.json", checks("success", "new"));
    write(&w, "checks_22.json", checks("success", "old"));
    write(&w, "checks_23.json", checks("failure", "new"));
    write(&w, "checks_24.json", checks("success", "new"));

    w.orch.sync_once().await.unwrap();

    assert_eq!(state(&w.pool, fixed).await, "queued");
    assert_eq!(state(&w.pool, untouched).await, "failed", "nobody pushed");
    assert_eq!(state(&w.pool, still_red).await, "failed", "CI is still red");
    assert_eq!(
        state(&w.pool, other_reason).await,
        "failed",
        "a failure a fix cannot cure"
    );
    assert_eq!(state(&w.pool, merged).await, "closed_done");
    assert_eq!(
        count(
            &w.pool,
            &format!("SELECT count(*) FROM jobs WHERE ticket_id = {fixed} AND status = 'queued'")
        )
        .await,
        1
    );
    let touched: bool = sqlx::query_scalar("SELECT person_pushed FROM tickets WHERE id = $1")
        .bind(fixed)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert!(touched);
    assert!(audit_actions(&w.pool, fixed)
        .await
        .contains(&"ticket.retried_by_person".to_string()));

    // looked at again only after five minutes: a second pass does nothing new
    let before = count(&w.pool, "SELECT count(*) FROM audit_events").await;
    w.orch.sync_once().await.unwrap();
    assert_eq!(
        count(&w.pool, "SELECT count(*) FROM audit_events").await,
        before
    );
}
