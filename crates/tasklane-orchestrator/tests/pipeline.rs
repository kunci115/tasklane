//! The whole path from a new ticket to a merge, with a real Postgres, real git
//! (a bare remote on disk) and a fake source/engine plug-in. Includes approvals.

mod common;
use common::*;

use tasklane_orchestrator::approval::{decide, retry_or_close, ApprovalError, Decision, Principal};
use tasklane_orchestrator::RunResult;

fn console(who: &str) -> Principal {
    Principal {
        channel: "console".into(),
        reference: who.into(),
    }
}
async fn plan_hash(w: &World, t: i64) -> String {
    sqlx::query_scalar("SELECT plan_hash FROM tickets WHERE id = $1")
        .bind(t)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}
fn remote_has_branch(w: &World, branch: &str) -> bool {
    !sh(&w.remote(), &format!("git branch --list {branch}"))
        .trim()
        .is_empty()
}

#[tokio::test]
async fn a_level_one_ticket_goes_all_the_way_to_merged_without_a_human() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let t = ticket(&w, "T-plain").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    assert_eq!(
        audit_actions(&w.pool, t).await,
        vec![
            "ticket.triaged",
            "ticket.developing",
            "ticket.developed",
            "ticket.pr_opened",
            "ticket.reviewed",
            "ticket.ci_green",
            "ticket.merged"
        ]
    );
    assert!(
        remote_has_branch(&w, &format!("tasklane/{t}")),
        "the runner pushed the branch"
    );
    // Quiet: a ticket that goes all the way says two things (its status, and that it merged), however many steps it
    // took. The steps are lines of the status comment, which is edited in place.
    let comments = w.read_state("comments.log");
    assert_eq!(comments.lines().count(), 2, "{comments}");
    assert!(
        comments.contains("Merged pull request 7")
            && comments.lines().next().unwrap().contains("**Now:**"),
        "{comments}"
    );
    assert!(!comments.contains("Opened pull request"), "{comments}");
    assert_eq!(
        w.orch.sweep_status().await.unwrap(),
        1,
        "the status moved on: one edit"
    );
    let edits = w.read_state("edits.log");
    assert_eq!(edits.lines().count(), 1, "{edits}");
    let edit: serde_json::Value = serde_json::from_str(edits.lines().next().unwrap()).unwrap();
    assert_eq!(edit["id"], "1", "it edits the comment it made first");
    let body = edit["body"].as_str().unwrap();
    for part in [
        "worked on this ticket",
        "**Now:** merged into `main`.",
        "Triaged as level 1.",
        "Pull request #7 opened.",
        "CI passed.",
        "Merged into `main`.",
    ] {
        assert!(body.contains(part), "{part}: {body}");
    }
    assert_eq!(
        w.orch.sweep_status().await.unwrap(),
        0,
        "nothing changed: nothing is written"
    );
    assert_eq!(w.read_state("edits.log").lines().count(), 1);
    // the merge used a run token with write permissions, not the read token
    assert!(w.read_state("merged").contains("contents:write"));
    assert_eq!(
        count(
            &w.pool,
            "SELECT count(*) FROM jobs WHERE status NOT IN ('done')"
        )
        .await,
        0
    );
    // the working tree was cleaned up
    assert!(
        std::fs::read_dir(w.dir.path().join("data/work"))
            .map(|d| d.count())
            .unwrap_or(0)
            == 0
    );
}

#[tokio::test]
async fn a_change_to_protected_paths_stops_for_approval_of_that_exact_diff_then_merges() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    add_principal(&w.pool, "alice", "team_approver").await;
    add_principal(&w.pool, "boss", "owner").await;
    let t = ticket(&w, "T-protected").await; // triage says level 1; the diff touches .github/workflows
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "awaiting_approval");
    assert_eq!(level(&w.pool, t).await, Some(2));
    assert!(
        !remote_has_branch(&w, &format!("tasklane/{t}")),
        "nothing is pushed before the approval"
    );
    let hash = plan_hash(&w, t).await;

    // the approval is refused for strangers, for stale plans, and for a role that is too low
    assert!(matches!(
        decide(
            &w.pool,
            t,
            &console("mallory"),
            "console",
            Decision::Approve,
            &hash
        )
        .await,
        Err(ApprovalError::NotAllowed(_))
    ));
    assert!(matches!(
        decide(
            &w.pool,
            t,
            &console("alice"),
            "console",
            Decision::Approve,
            "0000"
        )
        .await,
        Err(ApprovalError::StalePlan)
    ));
    assert_eq!(state(&w.pool, t).await, "awaiting_approval");

    assert_eq!(
        decide(
            &w.pool,
            t,
            &console("alice"),
            "console",
            Decision::Approve,
            &hash
        )
        .await
        .unwrap()
        .as_str(),
        "queued"
    );
    assert!(
        matches!(
            decide(
                &w.pool,
                t,
                &console("alice"),
                "console",
                Decision::Approve,
                &hash
            )
            .await,
            Err(ApprovalError::WrongState(_))
        ),
        "no double approval"
    );
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    assert!(remote_has_branch(&w, &format!("tasklane/{t}")));
    assert_eq!(count(&w.pool, "SELECT count(*) FROM approvals").await, 1);
    // the approved diff was developed once: approval resumed at the PR step, not at development
    assert_eq!(w.read_state("dev_calls.log").lines().count(), 1);
}

#[tokio::test]
async fn level_three_needs_the_owner_and_a_rejection_closes_the_ticket() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    add_principal(&w.pool, "alice", "team_approver").await;
    add_principal(&w.pool, "boss", "owner").await;
    let t = ticket(&w, "T-l3").await;
    drive(&w).await;
    let hash = plan_hash(&w, t).await;
    assert!(matches!(
        decide(
            &w.pool,
            t,
            &console("alice"),
            "chat",
            Decision::Approve,
            &hash
        )
        .await,
        Err(ApprovalError::NotAllowed(_))
    ));
    assert_eq!(
        decide(
            &w.pool,
            t,
            &console("boss"),
            "console",
            Decision::Reject,
            &hash
        )
        .await
        .unwrap()
        .as_str(),
        "closed_rejected"
    );
    assert_eq!(
        count(&w.pool, "SELECT count(*) FROM jobs WHERE kind = 'develop'").await,
        0
    );
}

#[tokio::test]
async fn a_large_diff_raises_the_level_even_if_no_protected_path_is_touched() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let t = ticket(&w, "T-big").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "awaiting_approval");
    assert!(w.read_state("comments.log").contains("changed lines"));
}

#[tokio::test]
async fn red_ci_sends_the_ticket_back_once_with_the_failure_and_then_it_merges() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    w.arm("ci_red");
    let t = ticket(&w, "T-plain").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    let calls = w.read_state("dev_calls.log");
    assert_eq!(calls.lines().count(), 2, "{calls}");
    assert!(
        calls.lines().nth(1).unwrap().contains("CI failed: tests"),
        "the second attempt is told what failed: {calls}"
    );
    assert!(
        calls
            .lines()
            .nth(1)
            .unwrap()
            .contains("FAILED test_login: expected 200, got 500"),
        "and what the failed check said: {calls}"
    );
    assert!(audit_actions(&w.pool, t)
        .await
        .contains(&"ticket.ci_red".to_string()));
}

#[tokio::test]
async fn ci_that_keeps_failing_ends_with_a_person_not_an_endless_loop() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    w.set_flag("ci_always_red");
    let t = ticket(&w, "T-plain").await;
    let results = drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "failed");
    assert!(results.contains(&RunResult::GaveUp));
    let err: String = sqlx::query_scalar("SELECT last_error FROM tickets WHERE id = $1")
        .bind(t)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert!(err.contains("CI failed"), "{err}");
    assert!(w.read_state("comments.log").contains("needs a person"));
    assert_eq!(
        count(
            &w.pool,
            "SELECT count(*) FROM jobs WHERE status NOT IN ('done','failed')"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn a_repository_with_no_ci_does_not_wait_and_the_ticket_says_so() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    w.set_flag("no_ci");
    let t = ticket(&w, "T-plain").await;
    let results = drive(&w).await;
    assert!(!results.contains(&RunResult::Waiting), "{results:?}");
    assert_eq!(state(&w.pool, t).await, "merged");
    let n = count(
        &w.pool,
        "SELECT count(*) FROM audit_events WHERE action = 'ticket.ci_green' AND detail->>'no_ci' = 'true'",
    )
    .await;
    assert_eq!(n, 1);
}

#[tokio::test]
async fn no_checks_yet_on_a_repository_that_may_have_ci_still_waits() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    w.set_flag("no_checks_yet");
    let t = ticket(&w, "T-plain").await;
    // drive until the ticket reaches CI, then it must be deferred, not green
    let mut waiting = false;
    for _ in 0..40 {
        match w.orch.run_one().await.unwrap() {
            RunResult::Waiting => {
                waiting = true;
                break;
            }
            RunResult::Idle => break,
            _ => {}
        }
    }
    assert!(waiting, "no checks and no proof of no CI must keep waiting");
    assert_eq!(state(&w.pool, t).await, "ci_running");
}

#[tokio::test]
async fn pending_ci_is_polled_without_using_up_attempts() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    w.arm("ci_pending");
    let t = ticket(&w, "T-plain").await;
    let results = drive(&w).await;
    assert!(results.contains(&RunResult::Waiting));
    assert_eq!(state(&w.pool, t).await, "merged");
}

#[tokio::test]
async fn when_every_model_account_is_used_up_the_job_waits_and_no_attempt_is_spent() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    w.arm("used_up");
    let t = ticket(&w, "T-usedup").await;
    let first = w.orch.run_one().await.unwrap();
    assert_eq!(first, RunResult::Waiting, "deferred, not retried or failed");
    assert_ne!(state(&w.pool, t).await, "failed");
    let (attempts, wait): (i16, f64) = sqlx::query_as(
        "SELECT attempts, extract(epoch FROM run_after - now())::float8 FROM jobs WHERE ticket_id = $1 AND kind = 'triage'",
    )
    .bind(t)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(attempts, 0, "waiting for an account costs no attempt");
    assert!(
        (30.0..=61.0).contains(&wait),
        "waits as long as the plug-in said (60 s): {wait}"
    );
    // the account comes back: the same job runs and the ticket goes on
    sqlx::query("UPDATE jobs SET run_after = now() WHERE ticket_id = $1")
        .bind(t)
        .execute(&w.pool)
        .await
        .unwrap();
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
}

#[tokio::test]
async fn a_reviewer_who_asks_for_changes_sends_the_ticket_back_with_the_notes() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    w.arm("changes");
    let t = ticket(&w, "T-changes").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    assert!(w.read_state("dev_calls.log").contains("please add a test"));
    // the reviewer looks before CI: the first review comes before any CI result, and the commit
    // the reviewer sent back never waits for CI
    let actions = audit_actions(&w.pool, t).await;
    let first_review = actions.iter().position(|a| a == "ticket.reviewed").unwrap();
    let first_ci = actions.iter().position(|a| a == "ticket.ci_green").unwrap();
    assert!(first_review < first_ci, "{actions:?}");
    assert_eq!(
        actions.iter().filter(|a| *a == "ticket.ci_green").count(),
        1,
        "CI was only looked at for the commit the reviewer approved: {actions:?}"
    );
}

#[tokio::test]
async fn a_commit_is_merged_only_when_it_was_approved_and_passed_ci() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let t = ticket(&w, "T-plain").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    // the same ticket put back to the point of the merge with only one of the two proofs
    for (reviewed, green) in [("h1", "NULL"), ("NULL", "'h1'"), ("'other'", "'h1'")] {
        let reviewed = if reviewed == "NULL" {
            "NULL".to_string()
        } else {
            format!("'{}'", reviewed.trim_matches('\''))
        };
        sqlx::query(&format!(
            "UPDATE tickets SET state = 'merge_ready', head_sha = 'h1', reviewed_head = {reviewed}, ci_green_head = {green} WHERE id = $1"
        ))
        .bind(t)
        .execute(&w.pool)
        .await
        .unwrap();
        w.queue.enqueue(t, "merge", 0, 0.0).await.unwrap();
        drive(&w).await;
        assert_eq!(
            state(&w.pool, t).await,
            "failed",
            "reviewed {reviewed}, CI green {green}: not merged"
        );
    }
}

#[tokio::test]
async fn a_reviewer_escalation_needs_approval_and_then_resumes_at_the_merge() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    add_principal(&w.pool, "alice", "team_approver").await;
    w.arm("escalate");
    let t = ticket(&w, "T-escalate").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "awaiting_approval");
    let hash = plan_hash(&w, t).await;
    decide(
        &w.pool,
        t,
        &console("alice"),
        "console",
        Decision::Approve,
        &hash,
    )
    .await
    .unwrap();
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    assert_eq!(
        w.read_state("dev_calls.log").lines().count(),
        1,
        "no second development run"
    );
}

#[tokio::test]
async fn a_merged_ticket_closes_its_issue_only_once_the_change_is_in_the_default_branch() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    sqlx::query("UPDATE services SET agent_profile = '{\"target_branch\":\"dev\"}'")
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(std::process::Command::new("git")
        .args(["branch", "dev", "main"])
        .current_dir(w.remote())
        .status()
        .unwrap()
        .success());
    let t = ticket(&w, "T-plain").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    let stored: Option<String> =
        sqlx::query_scalar("SELECT base_branch FROM tickets WHERE id = $1")
            .bind(t)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        stored.as_deref(),
        Some("dev"),
        "the base is fixed when development starts"
    );
    let said = w.read_state("comments.log");
    assert!(
        said.contains("stays open until the change reaches `main`"),
        "{said}"
    );
    std::fs::write(
        w.state_dir().join("services.json"),
        r#"[{"external_id":"org/repo","default_branch":"main","archived":false,"private":true}]"#,
    )
    .unwrap();
    w.orch.sync_once().await.unwrap();
    assert_eq!(state(&w.pool, t).await, "merged", "not in main yet");
    assert!(w.read_state("closed.log").is_empty());
    w.set_flag("in_branch");
    w.orch.sync_once().await.unwrap();
    assert_eq!(state(&w.pool, t).await, "closed_done");
    assert_eq!(w.read_state("closed.log").trim(), "T-plain");
    assert!(w.read_state("comments.log").contains("Closed: the change"));
    w.orch.sync_once().await.unwrap();
    assert_eq!(w.read_state("closed.log").lines().count(), 1, "closed once");
}

#[tokio::test]
async fn a_head_that_moved_before_the_merge_is_not_merged_until_it_is_checked_and_reviewed_again() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    w.arm("head_moves");
    let t = ticket(&w, "T-plain").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    let actions = audit_actions(&w.pool, t).await;
    assert!(
        actions.contains(&"ticket.merge_refused".to_string()),
        "{actions:?}"
    );
    assert_eq!(
        actions.iter().filter(|a| *a == "ticket.reviewed").count(),
        2,
        "reviewed again after the refusal"
    );
}

#[tokio::test]
async fn an_agent_that_changes_nothing_does_not_produce_a_pull_request() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let t = ticket(&w, "T-nochange").await;
    for _ in 0..3 {
        // retries wait out their backoff; skip the wait
        sqlx::query("UPDATE jobs SET run_after = now() WHERE status = 'queued'")
            .execute(&w.pool)
            .await
            .unwrap();
        drive(&w).await;
    }
    assert_eq!(
        state(&w.pool, t).await,
        "failed",
        "after the attempts ran out"
    );
    assert!(!audit_actions(&w.pool, t)
        .await
        .contains(&"ticket.pr_opened".to_string()));
}

#[tokio::test]
async fn only_so_many_development_runs_start_at_once() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let a = ticket(&w, "T-plain").await;
    w.orch.run_one().await.unwrap(); // triage -> queued, develop job
                                     // pretend another worker is already developing something else
    let (other,): (i64,) = sqlx::query_as("INSERT INTO tickets (service_id, external_ref) SELECT id, 'T-other' FROM services LIMIT 1 RETURNING id")
        .fetch_one(&w.pool).await.unwrap();
    sqlx::query("INSERT INTO jobs (ticket_id, kind, status, lease_owner, lease_until, fence) VALUES ($1,'develop','running','someone', now() + interval '1 hour', 1)")
        .bind(other).execute(&w.pool).await.unwrap();
    assert_eq!(w.orch.run_one().await.unwrap(), RunResult::Waiting);
    assert_eq!(state(&w.pool, a).await, "queued", "not started");
    assert_eq!(count(&w.pool, "SELECT count(*) FROM jobs WHERE ticket_id = (SELECT id FROM tickets WHERE external_ref = 'T-plain') AND kind = 'develop' AND attempts = 0").await, 1, "waiting did not use an attempt");
}

// ---- who gets the credit in the history

async fn credit_person(pool: &sqlx::PgPool, channel: &str, who: &str, login: &str, credit: bool) {
    sqlx::query("INSERT INTO principals (channel, ref, role, github_login, credit_coauthor) VALUES ($1, $2, 'owner', $3, $4) ON CONFLICT (channel, ref) DO UPDATE SET github_login = $3, credit_coauthor = $4")
        .bind(channel)
        .bind(who)
        .bind(login)
        .bind(credit)
        .execute(pool)
        .await
        .unwrap();
}

/// author name | author email | committer name | message, of the pushed branch
fn pushed_commit(w: &World, t: i64) -> (String, String, String, String) {
    let out = sh(
        &w.remote(),
        &format!("git log -1 --format='%an|%ae|%cn|%B' tasklane/{t}"),
    );
    let mut parts = out.splitn(4, '|');
    let mut next = || parts.next().unwrap().trim().to_string();
    (next(), next(), next(), next())
}

#[tokio::test]
async fn the_person_who_approved_is_the_author_and_the_requester_is_a_co_author() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    credit_person(&w.pool, "console", "boss", "erin", true).await;
    credit_person(&w.pool, "github", "alice", "", true).await;
    let t = ticket(&w, "T-l3-credit").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "awaiting_approval");
    let hash = plan_hash(&w, t).await;
    decide(
        &w.pool,
        t,
        &console("boss"),
        "console",
        Decision::Approve,
        &hash,
    )
    .await
    .unwrap();
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    let (an, ae, cn, msg) = pushed_commit(&w, t);
    assert_eq!(
        (an.as_str(), ae.as_str()),
        ("erin", "777+erin@users.noreply.github.com")
    );
    assert_eq!(cn, "tasklane", "tasklane stays the committer");
    for line in [
        "Requested-by: alice",
        "Approved-by: erin",
        "Co-authored-by: alice <4242+alice@users.noreply.github.com>",
    ] {
        assert!(msg.contains(line), "{line} missing in {msg}");
    }
    let id: Option<i64> =
        sqlx::query_scalar("SELECT github_id FROM principals WHERE github_login = 'erin'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(id, Some(777), "the id is looked up once and remembered");
    let body = w.read_state("pr_body");
    assert!(
        body.contains("Requested by alice. Approved by erin. Credited to erin"),
        "{body}"
    );
}

#[tokio::test]
async fn nobody_is_credited_as_an_author_unless_they_turned_it_on() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    credit_person(&w.pool, "github", "alice", "", false).await;
    let t = ticket(&w, "T-credit").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    let (an, _, _, msg) = pushed_commit(&w, t);
    assert_eq!(an, "tasklane");
    assert!(msg.contains("Requested-by: alice"), "{msg}");
    assert!(!msg.contains("Co-authored-by"), "{msg}");
    assert!(!w.read_state("pr_body").contains("Credited to"));
}

#[tokio::test]
async fn a_requester_who_opted_in_is_the_author_when_nobody_had_to_approve() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    credit_person(&w.pool, "github", "alice", "", true).await;
    let t = ticket(&w, "T-credit").await;
    drive(&w).await;
    let (an, ae, cn, msg) = pushed_commit(&w, t);
    assert_eq!(
        (an.as_str(), ae.as_str(), cn.as_str()),
        ("alice", "4242+alice@users.noreply.github.com", "tasklane")
    );
    assert!(
        !msg.contains("Co-authored-by"),
        "no duplicate credit: {msg}"
    );
}

#[tokio::test]
async fn attribution_can_be_switched_off_and_a_missing_id_only_costs_the_credit() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |c| c.attribution = false).await;
    credit_person(&w.pool, "github", "alice", "", true).await;
    let t = ticket(&w, "T-credit").await;
    drive(&w).await;
    let (an, _, _, msg) = pushed_commit(&w, t);
    assert_eq!(an, "tasklane");
    assert_eq!(msg, "tasklane: Fix T-credit (T-credit)");

    // the source cannot look the person up: the ticket still goes through, without credit
    let w = world(test_pool().await.unwrap(), |_| {}).await;
    w.set_flag("no_user_lookup");
    credit_person(&w.pool, "github", "alice", "", true).await;
    let t = ticket(&w, "T-credit").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    let (an, _, _, msg) = pushed_commit(&w, t);
    assert_eq!(an, "tasklane");
    assert!(msg.contains("Requested-by: alice"), "{msg}");
}

#[tokio::test]
async fn a_pull_request_somebody_opened_gets_a_read_only_review_posted_as_a_comment() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    // a pull request as GitHub exposes it: the head lives under refs/pull/<n>/head, not a branch
    let seed = w.dir.path().join("seed");
    sh(
        &seed,
        &format!(
            "git checkout -q -b feature && echo more >> README && git commit -qam change && git push -q {0} feature:refs/pull/7/head && git checkout -q main",
            w.remote().display()
        ),
    );
    let r = w.orch.review_pull("org/repo", "7", "tester").await.unwrap();
    assert_eq!(
        (r.verdict.as_str(), r.notes.as_str()),
        ("approve", "looks fine")
    );
    let comments = w.read_state("comments.log");
    assert_eq!(r.complexity, "O(n) in the changed lines");
    assert!(
        read_state_contains(&w, "comments.log", "Complexity (Big-O)"),
        "the comment carries the Big-O analysis"
    );
    assert!(
        comments.contains("\"ref\": \"7\"")
            && comments.contains("looks fine")
            && comments.contains("tasklane"),
        "{comments}"
    );
    let n: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_events WHERE action = 'pull.reviewed'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(n, 1);
    // watch mode means nothing happens, and a bad number never reaches git
    sqlx::query("UPDATE services SET mode = 'watch'")
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(w.orch.review_pull("org/repo", "7", "tester").await.is_err());
    sqlx::query("UPDATE services SET mode = 'triage'")
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(w
        .orch
        .review_pull("org/repo", "7; rm", "tester")
        .await
        .is_err());
}

#[tokio::test]
async fn a_pull_request_is_reviewed_against_the_branch_it_goes_into_not_the_default_branch() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let seed = w.dir.path().join("seed");
    // `dev` is ahead of `main` with work from other tickets; the pull request is built on `dev`
    sh(
        &seed,
        &format!(
            "git checkout -q -b dev && echo other-ticket > OTHER && git add . && git commit -qm other && git push -q {0} dev && git checkout -q -b feature && echo mine >> README && git commit -qam mine && git push -q {0} feature:refs/pull/8/head && git checkout -q main",
            w.remote().display()
        ),
    );
    std::fs::write(
        w.state_dir().join("pull_8.json"),
        r#"{"base":"dev","state":"open"}"#,
    )
    .unwrap();
    w.orch.review_pull("org/repo", "8", "tester").await.unwrap();
    let seen = w.read_state("review_diffs.log");
    assert!(
        seen.contains("mine") && !seen.contains("other-ticket"),
        "{seen}"
    );
    std::fs::write(
        w.state_dir().join("pull_9.json"),
        r#"{"base":"-x","state":"open"}"#,
    )
    .unwrap();
    assert!(w.orch.review_pull("org/repo", "9", "tester").await.is_err());
    std::fs::write(
        w.state_dir().join("pull_10.json"),
        r#"{"base":"dev","state":"closed"}"#,
    )
    .unwrap();
    assert!(w
        .orch
        .review_pull("org/repo", "10", "tester")
        .await
        .is_err());
}

#[tokio::test]
async fn an_approved_pull_request_is_merged_from_the_console_only_under_every_condition() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let seed = w.dir.path().join("seed");
    sh(
        &seed,
        &format!(
            "git checkout -q -b dev && git push -q {0} dev && git checkout -q -b feature && echo mine >> README && git commit -qam mine && git push -q {0} feature:refs/pull/8/head && git checkout -q main",
            w.remote().display()
        ),
    );
    let pull = |base: &str, head: &str| {
        std::fs::write(
            w.state_dir().join("pull_8.json"),
            format!(r#"{{"base":"{base}","state":"open","head_sha":"{head}"}}"#),
        )
        .unwrap();
    };
    pull("dev", "aaa");
    // no review yet, and the switch is off: both refuse
    assert!(w.orch.merge_pull("org/repo", "8", "tester").await.is_err());
    w.orch.review_pull("org/repo", "8", "tester").await.unwrap();
    let off = w
        .orch
        .merge_pull("org/repo", "8", "tester")
        .await
        .unwrap_err();
    assert!(off.to_string().contains("off for this repository"), "{off}");
    sqlx::query("UPDATE services SET agent_profile = agent_profile || '{\"console_merge\": true}'")
        .execute(&w.pool)
        .await
        .unwrap();
    // the head moved after the review
    pull("dev", "bbb");
    let moved = w
        .orch
        .merge_pull("org/repo", "8", "tester")
        .await
        .unwrap_err();
    assert!(moved.to_string().contains("exact commit"), "{moved}");
    // into the default branch: a person's job
    pull("main", "aaa");
    let prod = w
        .orch
        .merge_pull("org/repo", "8", "tester")
        .await
        .unwrap_err();
    assert!(prod.to_string().contains("default branch"), "{prod}");
    // GitHub refusing (checks failing) is reported, not hidden
    pull("dev", "aaa");
    w.set_flag("merge_refuse");
    let refused = w
        .orch
        .merge_pull("org/repo", "8", "tester")
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("checks_failing"), "{refused}");
    std::fs::remove_file(w.state_dir().join("merge_refuse")).unwrap();
    // a stranger's or a fork's pull request is for a person, however the AI voted
    for extra in [r#""author_trusted":false"#, r#""from_fork":true"#] {
        std::fs::write(
            w.state_dir().join("pull_8.json"),
            format!(r#"{{"base":"dev","state":"open","head_sha":"aaa",{extra}}}"#),
        )
        .unwrap();
        let e = w
            .orch
            .merge_pull("org/repo", "8", "tester")
            .await
            .unwrap_err();
        assert!(e.to_string().contains("a person merges it"), "{e}");
    }
    pull("dev", "aaa");
    w.orch.merge_pull("org/repo", "8", "tester").await.unwrap();
    assert!(w.read_state("merged").contains("contents:write"));
    let acts: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM audit_events WHERE action LIKE 'pull.merge%' ORDER BY id",
    )
    .fetch_all(&w.pool)
    .await
    .unwrap();
    assert_eq!(acts, vec!["pull.merge_refused", "pull.merged"]);
    // watch or triage mode never merges
    sqlx::query("UPDATE services SET mode = 'triage'")
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(w.orch.merge_pull("org/repo", "8", "tester").await.is_err());
}

#[tokio::test]
async fn a_pull_request_that_touches_protected_paths_is_not_merged_from_the_console() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let seed = w.dir.path().join("seed");
    sh(
        &seed,
        &format!(
            "git checkout -q -b dev && git push -q {0} dev && git checkout -q -b feature && mkdir -p .github/workflows && echo x > .github/workflows/ci.yml && git add . && git commit -qm ci && git push -q {0} feature:refs/pull/11/head && git checkout -q main",
            w.remote().display()
        ),
    );
    std::fs::write(
        w.state_dir().join("pull_11.json"),
        r#"{"base":"dev","state":"open","head_sha":"ccc"}"#,
    )
    .unwrap();
    sqlx::query("UPDATE services SET agent_profile = agent_profile || '{\"console_merge\": true}'")
        .execute(&w.pool)
        .await
        .unwrap();
    w.orch
        .review_pull("org/repo", "11", "tester")
        .await
        .unwrap();
    let e = w
        .orch
        .merge_pull("org/repo", "11", "tester")
        .await
        .unwrap_err();
    assert!(
        e.to_string().contains("a person must merge this one"),
        "{e}"
    );
    assert!(!w.state_dir().join("merged").exists());
}

#[tokio::test]
async fn merged_tickets_waiting_for_the_default_branch_do_not_starve_the_newer_ones() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    for n in 1..=25 {
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO tickets (service_id, external_ref, state) SELECT id, $1, 'merged' FROM services RETURNING id",
        )
        .bind(format!("m{n}"))
        .fetch_one(&w.pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO audit_events (actor, action, ticket_id, detail) VALUES ('t', 'ticket.merged', $1, $2)")
            .bind(id)
            .bind(serde_json::json!({"merge_sha": format!("sha{n}"), "closes_on": "main"}))
            .execute(&w.pool)
            .await
            .unwrap();
    }
    std::fs::write(
        w.state_dir().join("services.json"),
        r#"[{"external_id":"org/repo","default_branch":"main","archived":false,"private":true}]"#,
    )
    .unwrap();
    // only the five newest reached main
    std::fs::write(
        w.state_dir().join("in_main.json"),
        r#"["sha21","sha22","sha23","sha24","sha25"]"#,
    )
    .unwrap();
    w.orch.sync_once().await.unwrap();
    w.orch.sync_once().await.unwrap();
    let closed: i64 =
        sqlx::query_scalar("SELECT count(*) FROM tickets WHERE state = 'closed_done'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        closed, 5,
        "the second pass reaches the tickets the first one left"
    );
}

#[tokio::test]
async fn an_issue_that_cannot_be_closed_stays_merged_and_gets_no_closing_note() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO tickets (service_id, external_ref, state) SELECT id, 'x1', 'merged' FROM services RETURNING id",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO audit_events (actor, action, ticket_id, detail) VALUES ('t', 'ticket.merged', $1, $2)")
        .bind(id)
        .bind(serde_json::json!({"merge_sha": "sha1", "closes_on": "main"}))
        .execute(&w.pool)
        .await
        .unwrap();
    std::fs::write(
        w.state_dir().join("services.json"),
        r#"[{"external_id":"org/repo","default_branch":"main","archived":false,"private":true}]"#,
    )
    .unwrap();
    w.set_flag("in_branch");
    w.set_flag("close_fail");
    w.orch.sync_once().await.unwrap();
    assert_eq!(state(&w.pool, id).await, "merged");
    assert!(!w.read_state("comments.log").contains("Closed:"));
}

#[tokio::test]
async fn work_runs_on_the_account_of_the_person_who_approved_it_and_never_on_anothers() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    credit_person(&w.pool, "console", "boss", "erin", true).await;
    let t = ticket(&w, "T-l3-owner").await;
    drive(&w).await;
    let hash = plan_hash(&w, t).await;
    decide(
        &w.pool,
        t,
        &console("boss"),
        "console",
        Decision::Approve,
        &hash,
    )
    .await
    .unwrap();
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    let owners: Vec<serde_json::Value> = w
        .read_state("profile.log")
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .collect();
    let dev = owners.iter().find(|o| o["role"] == "dev").unwrap();
    assert_eq!(
        dev["owner"], "console:boss",
        "the developer works on the approver's account"
    );
    let triage = owners.iter().find(|o| o["role"] == "triage").unwrap();
    assert!(
        triage["owner"].is_null(),
        "before anyone approved, only shared accounts"
    );
}

#[tokio::test]
async fn before_anyone_approves_the_work_of_a_known_issue_author_uses_their_account() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    // the fake source says "alice" opened any issue whose ref contains "credit"
    sqlx::query("INSERT INTO principals (channel, ref, role) VALUES ('github', 'alice', 'member')")
        .execute(&w.pool)
        .await
        .unwrap();
    let t = ticket(&w, "T-credit-own").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    let first_triage = w
        .read_state("profile.log")
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|o| o["role"] == "triage")
        .unwrap();
    assert_eq!(first_triage["owner"], "github:alice");
}

#[tokio::test]
async fn reference_documents_reach_the_agents_are_cached_and_survive_a_failing_address() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    sqlx::query("INSERT INTO reference_sources (name, url) VALUES ('Everywhere', 'https://wiki.example.com/all')")
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO reference_sources (name, url, service_id) SELECT 'Only here', 'https://wiki.example.com/repo', id FROM services")
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO reference_sources (name, url, enabled) VALUES ('Off', 'https://wiki.example.com/off', false)")
        .execute(&w.pool)
        .await
        .unwrap();
    let t = ticket(&w, "T-plain").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    let runs: Vec<serde_json::Value> = w
        .read_state("profile.log")
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    for role in ["triage", "dev", "reviewer"] {
        let r = runs.iter().find(|o| o["role"] == role).unwrap();
        assert_eq!(
            r["references"],
            serde_json::json!(["Everywhere", "Only here"]),
            "{role}"
        );
    }
    // each address was fetched once: the text is kept for its lifetime
    let fetched = w.read_state("references.log");
    assert_eq!(fetched.matches("/all").count(), 1, "{fetched}");
    assert_eq!(
        fetched.matches("/off").count(),
        0,
        "a source that is off is never read"
    );
    // an address that fails later falls back to the last text it gave
    sqlx::query("UPDATE reference_sources SET url = url || '-fail', last_fetched = now() - interval '1 day' WHERE name = 'Everywhere'")
        .execute(&w.pool)
        .await
        .unwrap();
    let refs = w.orch.references_for("org/repo").await;
    let every = refs.iter().find(|r| r["name"] == "Everywhere").unwrap();
    assert!(every["text"]
        .as_str()
        .unwrap()
        .contains("Doc from https://wiki.example.com/all"));
    let status: String =
        sqlx::query_scalar("SELECT last_status FROM reference_sources WHERE name = 'Everywhere'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert!(status.starts_with("failed"), "{status}");
}

#[tokio::test]
async fn a_tool_with_a_signed_credential_reaches_the_engine_as_secrets_and_allowed_paths_not_as_a_header_and_each_repository_has_its_own(
) {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    std::fs::create_dir_all(w.dir.path().join("data/secrets")).unwrap();
    // two repositories, each with an Accurate tool of the same name and a different token (a different .env)
    let other: i64 = sqlx::query_scalar("INSERT INTO services (kind, source, external_id, mode) VALUES ('repo','test','org/other','full') RETURNING id")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    let mine: i64 = sqlx::query_scalar("SELECT id FROM services WHERE external_id = 'org/repo'")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    for (service, token) in [(mine, "aat.mine"), (other, "aat.other")] {
        let id: i64 = sqlx::query_scalar("INSERT INTO agent_tools (name, base_url, roles, has_secret, service_id, auth_kind, auth_config, allow_paths) VALUES ('accurate_read', 'https://zeus.example.accurate.id/accurate/api', '{triage}', true, $1, 'accurate', '{\"max_page_size\": 20}', '{/vendor/list.do,/vendor/detail.do}') RETURNING id")
            .bind(service)
            .fetch_one(&w.pool)
            .await
            .unwrap();
        std::fs::write(
            w.dir.path().join(format!("data/secrets/tool_{id}")),
            format!("{{\"token\": \"{token}\", \"secret\": \"sig-{token}\"}}\n"),
        )
        .unwrap();
    }
    let t = ticket(&w, "T-plain").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    let runs: Vec<serde_json::Value> = w
        .read_state("profile.log")
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let triage = runs.iter().find(|o| o["role"] == "triage").unwrap();
    let tools = triage["tools"].as_array().unwrap();
    assert_eq!(
        tools.len(),
        1,
        "only this repository's tool, not the other repository's: {tools:?}"
    );
    let tool = &tools[0];
    assert_eq!(tool["name"], "accurate_read");
    assert_eq!(tool["kind"], "accurate");
    assert_eq!(tool["secret_keys"], serde_json::json!(["secret", "token"]));
    assert!(tool["header"].is_null(), "no fixed header for this kind");
    assert_eq!(
        tool["allow"],
        serde_json::json!(["/vendor/list.do", "/vendor/detail.do"])
    );
    assert_eq!(tool["config"], serde_json::json!({"max_page_size": 20}));
    // a secret file that is not the JSON this kind needs gives the engine no secret, so its grant is dropped there
    let id: i64 = sqlx::query_scalar("SELECT id FROM agent_tools WHERE service_id = $1")
        .bind(mine)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    std::fs::write(
        w.dir.path().join(format!("data/secrets/tool_{id}")),
        "not json\n",
    )
    .unwrap();
    let grants = w.orch.tools_for("org/repo", "triage").await;
    assert_eq!(grants.len(), 1);
    assert!(grants[0]["secret"].is_null(), "{grants:?}");
}

#[tokio::test]
async fn tools_reach_only_the_roles_and_repositories_they_were_granted_for_and_their_use_is_counted(
) {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    std::fs::create_dir_all(w.dir.path().join("data/secrets")).unwrap();
    // global for triage; this repository's own for reviewer (with a credential); one that is off;
    // and one for another repository
    sqlx::query("INSERT INTO agent_tools (name, base_url, roles) VALUES ('wiki', 'https://wiki.example.com', '{triage}')")
        .execute(&w.pool)
        .await
        .unwrap();
    let id: i64 = sqlx::query_scalar("INSERT INTO agent_tools (name, base_url, roles, header_name, has_secret, service_id) SELECT 'db_schema', 'https://api.example.com/v1', '{reviewer}', 'Authorization', true, id FROM services RETURNING id")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    std::fs::write(
        w.dir.path().join(format!("data/secrets/tool_{id}")),
        "Bearer s3\n",
    )
    .unwrap();
    sqlx::query("INSERT INTO agent_tools (name, base_url, roles, enabled) VALUES ('off_one', 'https://x.example.com', '{triage,dev,reviewer}', false)")
        .execute(&w.pool)
        .await
        .unwrap();
    let other: i64 = sqlx::query_scalar("INSERT INTO services (kind, source, external_id, mode) VALUES ('repo','test','org/other','full') RETURNING id")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO agent_tools (name, base_url, roles, service_id) VALUES ('elsewhere', 'https://z.example.com', '{triage,dev,reviewer}', $1)")
        .bind(other)
        .execute(&w.pool)
        .await
        .unwrap();
    let t = ticket(&w, "T-plain").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    let runs: Vec<serde_json::Value> = w
        .read_state("profile.log")
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let names = |role: &str| -> Vec<String> {
        runs.iter().find(|o| o["role"] == role).unwrap()["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(names("triage"), vec!["wiki"]);
    assert_eq!(names("reviewer"), vec!["db_schema"]);
    assert!(names("dev").is_empty(), "the developer was granted nothing");
    let reviewer = runs.iter().find(|o| o["role"] == "reviewer").unwrap();
    assert_eq!(
        reviewer["tools"][0]["header"], "Bearer s3",
        "the engine's broker gets the credential"
    );
    let calls: i64 =
        sqlx::query_scalar("SELECT calls_total FROM agent_tools WHERE name = 'db_schema'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(calls, 2, "the engine's report of calls is counted");
    // a repository's own tool of the same name replaces the global one
    sqlx::query("INSERT INTO agent_tools (name, base_url, roles, service_id) SELECT 'wiki', 'https://own.example.com', '{triage}', id FROM services WHERE external_id = 'org/repo'")
        .execute(&w.pool)
        .await
        .unwrap();
    let granted = w.orch.tools_for("org/repo", "triage").await;
    assert_eq!(granted.len(), 1);
    assert_eq!(granted[0]["base_url"], "https://own.example.com");
}

#[tokio::test]
async fn pictures_from_the_issue_reach_triage_and_the_developer_and_are_removed_afterwards() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let t = ticket(&w, "T-pictures").await;
    w.arm("attachments");
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    let runs: Vec<serde_json::Value> = w
        .read_state("profile.log")
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    for role in ["triage", "dev"] {
        let r = runs.iter().find(|o| o["role"] == role).unwrap();
        assert_eq!(r["attachments"][0]["type"], "png", "{role}: {r}");
    }
    let asked: Vec<serde_json::Value> = w
        .read_state("attachments.log")
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    assert_eq!(asked.len(), 2);
    assert_eq!(
        asked[0]["trusted_only"], false,
        "triage may look at a stranger's picture"
    );
    assert_eq!(
        asked[1]["trusted_only"], true,
        "the developer only at a trusted person's"
    );
    for a in &asked {
        assert!(
            !std::path::Path::new(a["dest"].as_str().unwrap()).exists(),
            "the files are removed after the run"
        );
    }
}

#[tokio::test]
async fn a_ticket_made_from_a_security_alert_waits_for_a_person_at_the_alert_s_level() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let t = ticket(&w, "T-alert").await;
    sqlx::query("UPDATE tickets SET require_approval = true, min_level = 3 WHERE id = $1")
        .bind(t)
        .execute(&w.pool)
        .await
        .unwrap();
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "awaiting_approval");
    let (level, why): (i16, serde_json::Value) =
        sqlx::query_as("SELECT level, level_reasons FROM tickets WHERE id = $1")
            .bind(t)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(level, 3);
    assert!(why.to_string().contains("security alert"), "{why}");
}

#[tokio::test]
async fn a_ticket_made_from_an_apps_report_waits_for_a_person_at_any_level_and_says_it_is_one() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let t = ticket(&w, "T-report").await;
    sqlx::query(
        "UPDATE tickets SET require_approval = true, reporter_platform = 'webapp' WHERE id = $1",
    )
    .bind(t)
    .execute(&w.pool)
    .await
    .unwrap();
    drive(&w).await;
    assert_eq!(
        state(&w.pool, t).await,
        "awaiting_approval",
        "the repository is in full mode and the text is plain: only the report decides"
    );
    let (level, why): (i16, serde_json::Value) =
        sqlx::query_as("SELECT level, level_reasons FROM tickets WHERE id = $1")
            .bind(t)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(level, 1);
    let why = why.to_string();
    assert!(why.contains("a report from an app's user"), "{why}");
    assert!(!why.contains("security alert"), "{why}");
}

#[tokio::test]
async fn a_ticket_made_through_an_ai_tool_waits_for_a_person_and_says_it_was_not_a_security_alert()
{
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let t = ticket(&w, "T-mcp").await;
    sqlx::query(
        "UPDATE tickets SET require_approval = true, reporter_ref = 'mcp:console:admin' WHERE id = $1",
    )
    .bind(t)
    .execute(&w.pool)
    .await
    .unwrap();
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "awaiting_approval");
    let why: serde_json::Value =
        sqlx::query_scalar("SELECT level_reasons FROM tickets WHERE id = $1")
            .bind(t)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    let why = why.to_string();
    assert!(why.contains("made through an AI tool (MCP)"), "{why}");
    assert!(!why.contains("security alert"), "{why}");
    // a ticket whose reporter is a person in the console is not one that always asks: only the level and the mode decide
    let t2 = ticket(&w, "T-console").await;
    sqlx::query("UPDATE tickets SET reporter_ref = 'console:admin' WHERE id = $1")
        .bind(t2)
        .execute(&w.pool)
        .await
        .unwrap();
    drive(&w).await;
    let why: serde_json::Value =
        sqlx::query_scalar("SELECT level_reasons FROM tickets WHERE id = $1")
            .bind(t2)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert!(!why.to_string().contains("AI tool"), "{why}");
}

#[tokio::test]
async fn a_message_reaches_the_next_run_once_and_a_stopped_run_starts_again_without_using_an_attempt(
) {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let t = ticket(&w, "T-cancelme").await;
    w.orch
        .add_message(t, "github:alice", "Use the existing helper")
        .await
        .unwrap();
    assert!(w.orch.add_message(t, "github:alice", "   ").await.is_err());
    w.arm("cancelled");
    drive(&w).await;
    assert_eq!(
        state(&w.pool, t).await,
        "merged",
        "after the stop the work goes on"
    );
    let runs: Vec<serde_json::Value> = w
        .read_state("profile.log")
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let triage: Vec<&serde_json::Value> = runs.iter().filter(|o| o["role"] == "triage").collect();
    assert_eq!(triage.len(), 2, "the stopped run and its restart");
    for r in &triage {
        assert_eq!(r["messages"][0]["from"], "github:alice");
        assert_eq!(r["messages"][0]["body"], "Use the existing helper");
        assert_eq!(r["run_key"], format!("t{t}"));
    }
    // delivered once the restart succeeded: later runs do not get it again
    let dev = runs.iter().find(|o| o["role"] == "dev").unwrap();
    assert!(dev["messages"].as_array().unwrap().is_empty(), "{dev}");
    let pending: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ticket_messages WHERE delivered_at IS NULL")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(pending, 0);
    let attempts: i16 = sqlx::query_scalar("SELECT dev_attempts FROM tickets WHERE id = $1")
        .bind(t)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(attempts, 1, "stopping a run did not use up an attempt");
}

fn read_state_contains(w: &World, name: &str, needle: &str) -> bool {
    w.read_state(name).contains(needle)
}

#[tokio::test]
async fn a_repository_s_branch_pattern_names_the_branch_and_the_developer_is_told() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    sqlx::query(
        "UPDATE services SET agent_profile = '{\"branch_pattern\":\"{type}/{issue}-{slug}\"}'",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    let t = ticket(&w, "T-plain").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    let name = "feature/Tplain-fix-t-plain";
    assert!(remote_has_branch(&w, name), "the pattern names the branch");
    assert!(!remote_has_branch(&w, &format!("tasklane/{t}")));
    let calls = w.read_state("dev_calls.log");
    assert!(
        calls.contains(&format!("\"branch\": \"{name}\", \"base\": \"main\"")),
        "the developer is told which branch it is on: {calls}"
    );
}

#[tokio::test]
async fn a_retry_after_the_target_branch_and_the_name_pattern_changed_starts_the_work_again() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    add_principal(&w.pool, "boss", "owner").await;
    w.set_flag("ci_always_red");
    let t = ticket(&w, "T-plain").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "failed");
    let old = format!("tasklane/{t}");
    assert!(remote_has_branch(&w, &old));

    // The person sees why CI refused it, sets what the repository asks for, and retries.
    std::fs::remove_file(w.state_dir().join("ci_always_red")).unwrap();
    sh(&w.remote(), "git branch dev main");
    sqlx::query("UPDATE services SET agent_profile = '{\"target_branch\":\"dev\",\"branch_pattern\":\"{type}/{issue}-{slug}\"}'")
        .execute(&w.pool)
        .await
        .unwrap();
    retry_or_close(&w.pool, t, &console("boss"), false)
        .await
        .unwrap();
    let (branch, pr, waiting): (Option<String>, Option<String>, Option<String>) =
        sqlx::query_as("SELECT branch, pr_ref, superseded_pr FROM tickets WHERE id = $1")
            .bind(t)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        (branch, pr, waiting.as_deref()),
        (None, None, Some("7")),
        "the old branch and pull request are let go"
    );
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");

    let name = "feature/Tplain-fix-t-plain";
    let (branch, base, pr, waiting): (String, String, String, Option<String>) = sqlx::query_as(
        "SELECT branch, base_branch, pr_ref, superseded_pr FROM tickets WHERE id = $1",
    )
    .bind(t)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        (branch.as_str(), base.as_str(), pr.as_str(), waiting),
        (name, "dev", "8", None)
    );
    assert!(remote_has_branch(&w, name));
    assert!(!remote_has_branch(&w, &old), "the old branch is removed");
    assert_eq!(w.read_state("pr_base"), "dev");
    let closed = w.read_state("closed_prs.json");
    assert!(
        closed.contains("\"pr\": \"7\"") && closed.contains(&old),
        "{closed}"
    );
    assert!(
        closed.contains(name),
        "the closing note says where the work went: {closed}"
    );
    let detail: serde_json::Value = sqlx::query_scalar(
        "SELECT detail FROM audit_events WHERE ticket_id = $1 AND action = 'ticket.retried_by_person'",
    )
    .bind(t)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(detail["started_over"], true, "{detail}");
    assert_eq!(detail["was_pr"], "7");
}

#[tokio::test]
async fn a_retry_with_nothing_changed_keeps_the_branch_and_the_pull_request() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    add_principal(&w.pool, "boss", "owner").await;
    w.set_flag("ci_always_red");
    let t = ticket(&w, "T-plain").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "failed");
    std::fs::remove_file(w.state_dir().join("ci_always_red")).unwrap();
    retry_or_close(&w.pool, t, &console("boss"), false)
        .await
        .unwrap();
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    let (branch, pr): (String, String) =
        sqlx::query_as("SELECT branch, pr_ref FROM tickets WHERE id = $1")
            .bind(t)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!((branch, pr.as_str()), (format!("tasklane/{t}"), "7"));
    assert!(w.read_state("closed_prs.json").is_empty());
}

#[tokio::test]
async fn a_replaced_pull_request_that_cannot_be_closed_is_named_for_a_person() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    add_principal(&w.pool, "boss", "owner").await;
    w.set_flag("ci_always_red");
    let t = ticket(&w, "T-plain").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "failed");
    std::fs::remove_file(w.state_dir().join("ci_always_red")).unwrap();
    // a ticket source without the optional close_pr; the fake refuses a second pull request
    // while the first is open, so let that one go by hand as GitHub would not need
    w.set_flag("no_close_pr");
    std::fs::remove_file(w.state_dir().join("pr_branch")).unwrap();
    sqlx::query("UPDATE services SET agent_profile = '{\"branch_pattern\":\"bot/{id}\"}'")
        .execute(&w.pool)
        .await
        .unwrap();
    retry_or_close(&w.pool, t, &console("boss"), false)
        .await
        .unwrap();
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    assert!(remote_has_branch(&w, &format!("bot/{t}")));
    let said = w.read_state("comments.log");
    assert!(
        said.contains("replaces pull request 7, which I could not close"),
        "{said}"
    );
}

#[tokio::test]
async fn a_developer_sent_back_who_changes_nothing_stops_instead_of_waiting_for_the_same_red_ci() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    w.arm("ci_red");
    w.set_flag("dev_idle_second_time");
    let t = ticket(&w, "T-plain").await;
    for _ in 0..3 {
        sqlx::query("UPDATE jobs SET run_after = now() WHERE status = 'queued'")
            .execute(&w.pool)
            .await
            .unwrap();
        drive(&w).await;
    }
    assert_eq!(state(&w.pool, t).await, "failed");
    let (err, ci_runs): (String, i16) =
        sqlx::query_as("SELECT last_error, ci_runs FROM tickets WHERE id = $1")
            .bind(t)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert!(err.contains("changed nothing"), "{err}");
    assert_eq!(ci_runs, 1, "the same commit's red CI is not counted twice");
}

#[tokio::test]
async fn a_failed_check_that_says_nothing_still_reaches_the_developer_and_the_person_by_name() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    w.set_flag("ci_logs_refused");
    let t = ticket(&w, "T-plain").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "failed");
    let calls = w.read_state("dev_calls.log");
    assert!(
        calls.contains("[The branch name declares its base]")
            && calls.contains("Find the job with this name"),
        "the developer is told which check failed and where to look: {calls}"
    );
    let err: String = sqlx::query_scalar("SELECT last_error FROM tickets WHERE id = $1")
        .bind(t)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert!(
        err.contains("The branch name declares its base") && err.contains("Actions, read-only"),
        "the person is told what to grant: {err}"
    );
}

// ---- full mode with nobody asked ----

/// The repository as a person sets it up for a hands-off run: full mode, no careful setting.
async fn hands_off(w: &World) {
    sqlx::query("UPDATE services SET agent_profile = '{}'")
        .execute(&w.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn full_mode_runs_a_risky_ticket_to_the_merge_with_no_person_asked() {
    for (reference, what) in [
        ("T-l3", "a text that matches a level three rule"),
        (
            "T-stranger",
            "an issue from someone who is not a collaborator",
        ),
        ("T-protected", "a change to a protected path"),
        ("T-big", "a very big change"),
    ] {
        let Some(pool) = test_pool().await else {
            return;
        };
        let w = world(pool, |_| {}).await;
        hands_off(&w).await;
        let t = ticket(&w, reference).await;
        drive(&w).await;
        assert_eq!(state(&w.pool, t).await, "merged", "{what}");
        assert_eq!(
            count(&w.pool, "SELECT count(*) FROM approvals").await,
            0,
            "{what}: nobody approved anything"
        );
    }
}

#[tokio::test]
async fn full_mode_sends_a_doubtful_reviewer_back_to_the_developer_instead_of_asking() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    hands_off(&w).await;
    w.arm("escalate");
    let t = ticket(&w, "T-escalate").await;
    drive(&w).await;
    assert_ne!(
        state(&w.pool, t).await,
        "awaiting_approval",
        "no person is asked in a hands-off repository"
    );
    assert_eq!(count(&w.pool, "SELECT count(*) FROM approvals").await, 0);
}

#[tokio::test]
async fn a_repository_that_asks_about_risk_or_always_asks_still_waits_in_full_mode() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    hands_off(&w).await;
    std::fs::write(
        w.state_dir().join("overrides.json"),
        r#"{"always_ask": true}"#,
    )
    .unwrap();
    let t = ticket(&w, "T-plain").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "awaiting_approval");

    let w = world(test_pool().await.unwrap(), |_| {}).await;
    sqlx::query("UPDATE services SET agent_profile = '{\"ask_on_risk\": true}'")
        .execute(&w.pool)
        .await
        .unwrap();
    let t = ticket(&w, "T-protected").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "awaiting_approval");
}

// ---- order: dependencies and priority ----

async fn plain_ticket(w: &World, reference: &str, state: &str, depends_on: &str) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO tickets (service_id, external_ref, state, depends_on) SELECT id, $1, $2, $3::jsonb FROM services LIMIT 1 RETURNING id",
    )
    .bind(reference)
    .bind(state)
    .bind(depends_on)
    .fetch_one(&w.pool)
    .await
    .unwrap()
}

fn waits_for(w: &World, reference: &str, numbers: &str) {
    std::fs::write(
        w.state_dir().join(format!("depends_{reference}.json")),
        numbers,
    )
    .unwrap();
}

#[tokio::test]
async fn a_ticket_waits_for_the_ticket_its_text_names_and_starts_when_that_is_merged() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    hands_off(&w).await;
    let blocker = plain_ticket(&w, "41", "awaiting_approval", "[]").await;
    waits_for(&w, "T-waits", "[41]");
    let t = ticket(&w, "T-waits").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "queued");
    assert!(
        !w.state_dir().join("dev_calls.log").exists(),
        "no development before the other ticket is done"
    );
    let waiting: serde_json::Value =
        sqlx::query_scalar("SELECT blocked_by FROM tickets WHERE id = $1")
            .bind(t)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(waiting[0]["ref"], "41");
    assert!(w.read_state("comments.log").contains("#41"));
    assert!(audit_actions(&w.pool, t)
        .await
        .contains(&"ticket.blocked".to_string()));

    // the other ticket is merged: the job is looked at again and the work goes on to the merge
    sqlx::query("UPDATE tickets SET state = 'merged' WHERE id = $1")
        .bind(blocker)
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE jobs SET run_after = now() WHERE ticket_id = $1 AND status = 'queued'")
        .bind(t)
        .execute(&w.pool)
        .await
        .unwrap();
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    let waiting: serde_json::Value =
        sqlx::query_scalar("SELECT blocked_by FROM tickets WHERE id = $1")
            .bind(t)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(waiting, serde_json::json!([]));
    assert!(audit_actions(&w.pool, t)
        .await
        .contains(&"ticket.unblocked".to_string()));
}

#[tokio::test]
async fn nothing_waits_for_a_ticket_that_will_not_come_or_that_waits_back() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    hands_off(&w).await;
    // closed without being done, never made a ticket, and one that waits for this very ticket
    plain_ticket(&w, "42", "closed_rejected", "[]").await;
    plain_ticket(&w, "44", "awaiting_approval", r#"["T-loose"]"#).await;
    waits_for(&w, "T-loose", "[42, 43, 44]");
    let t = ticket(&w, "T-loose").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    assert!(!audit_actions(&w.pool, t)
        .await
        .contains(&"ticket.blocked".to_string()));
}

#[tokio::test]
async fn a_ticket_that_failed_still_holds_up_the_ones_waiting_for_it() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    hands_off(&w).await;
    plain_ticket(&w, "45", "failed", "[]").await;
    waits_for(&w, "T-after-failed", "[45]");
    let t = ticket(&w, "T-after-failed").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "queued");
    let waiting: serde_json::Value =
        sqlx::query_scalar("SELECT blocked_by FROM tickets WHERE id = $1")
            .bind(t)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert!(waiting[0]["how"]
        .as_str()
        .unwrap()
        .contains("needs a person"));
}

#[tokio::test]
async fn urgent_labels_raise_the_priority_and_a_person_can_set_it() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    // careful repository: the tickets stop at approval, so the waiting jobs can be looked at
    let plain = ticket(&w, "T-plain").await;
    let urgent = ticket(&w, "T-urgent").await;
    drive(&w).await;
    let p = |t: i64| {
        let pool = w.pool.clone();
        async move {
            sqlx::query_scalar::<_, i16>("SELECT priority FROM tickets WHERE id = $1")
                .bind(t)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(p(plain).await, 50);
    assert_eq!(p(urgent).await, 100, "urgent (+40) and bug (+10)");

    // a job made for a ticket takes its priority, and a person's override moves the waiting ones
    let job: i64 = w.queue.enqueue(plain, "develop", 0, 0.0).await.unwrap();
    let job_priority = || async {
        sqlx::query_scalar::<_, i16>("SELECT priority FROM jobs WHERE id = $1")
            .bind(job)
            .fetch_one(&w.pool)
            .await
            .unwrap()
    };
    assert_eq!(job_priority().await, 50);
    sqlx::query("UPDATE tickets SET priority_override = 95 WHERE id = $1")
        .bind(plain)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(job_priority().await, 95);
    sqlx::query("UPDATE tickets SET priority_override = NULL WHERE id = $1")
        .bind(plain)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(job_priority().await, 50);
}

#[tokio::test]
async fn the_queue_hands_out_the_higher_priority_first_and_an_old_job_catches_up() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let a = ticket(&w, "T-a").await;
    let b = ticket(&w, "T-b").await;
    sqlx::query("DELETE FROM jobs")
        .execute(&w.pool)
        .await
        .unwrap();
    let first = w.queue.enqueue(a, "develop", 50, 0.0).await.unwrap();
    let second = w.queue.enqueue(b, "develop", 90, 0.0).await.unwrap();
    let got = w
        .queue
        .claim("w", 60.0, &["develop"])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.id, second, "the urgent one jumps the queue");

    // two days of waiting is worth +4: it does not beat 90, but a day-old job beats a fresh one of one point more
    sqlx::query("UPDATE jobs SET created_at = now() - interval '10 days' WHERE id = $1")
        .bind(first)
        .execute(&w.pool)
        .await
        .unwrap();
    let third = w.queue.enqueue(b, "develop", 60, 0.0).await.unwrap();
    let got = w
        .queue
        .claim("w", 60.0, &["develop"])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.id, first, "10 days old: 50 + 20 beats a fresh 60");
    let got = w
        .queue
        .claim("w", 60.0, &["develop"])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.id, third);
}

#[tokio::test]
async fn the_reviewer_is_told_what_people_decided_even_after_the_developer_was_given_it() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    hands_off(&w).await;
    let t = ticket(&w, "T-plain").await;
    w.orch
        .add_message(t, "console:admin", "Decision: keep the card number random")
        .await
        .unwrap();
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    let log = w.read_state("profile.log");
    let reviewer = log
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .find(|l| l["role"] == "reviewer")
        .expect("the reviewer ran");
    assert!(
        reviewer["messages"]
            .to_string()
            .contains("keep the card number random"),
        "the reviewer saw the decision: {reviewer}"
    );
}

// ---- the reviewer's checklist and the end of the review loop ----

async fn reviews(w: &World, t: i64) -> Vec<(String, i64)> {
    sqlx::query_as::<_, (String, serde_json::Value)>(
        "SELECT detail->>'verdict', detail->'round' FROM audit_events WHERE ticket_id = $1 AND action = 'ticket.reviewed' ORDER BY id",
    )
    .bind(t)
    .fetch_all(&w.pool)
    .await
    .unwrap()
    .into_iter()
    .map(|(v, r)| (v, r.as_i64().unwrap_or(-1)))
    .collect()
}

#[tokio::test]
async fn a_reviewer_who_always_asks_for_the_same_thing_is_heard_twice_and_then_the_change_goes_on()
{
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    hands_off(&w).await;
    let t = ticket(&w, "T-always-test").await;
    drive(&w).await;
    assert_eq!(
        state(&w.pool, t).await,
        "merged",
        "the loop ended in a merge"
    );
    assert_eq!(
        reviews(&w, t).await,
        vec![
            ("changes".to_string(), 0),
            ("changes".to_string(), 1),
            ("approve".to_string(), 2)
        ],
        "sent back twice, then approved with the wish kept as a note"
    );
    w.orch.sweep_status().await.unwrap();
    assert!(
        w.read_state("edits.log")
            .contains("Not blocking, for people to read"),
        "the note it could no longer block on is left for people, in the status comment"
    );
    assert!(
        !w.read_state("comments.log").contains("for people to read"),
        "and it does not make a comment of its own"
    );
    // the second review was told what was asked the first time
    let calls = w.read_state("review_calls.log");
    let second: serde_json::Value = serde_json::from_str(calls.lines().nth(1).unwrap()).unwrap();
    assert_eq!(second["round"], 1);
    assert_eq!(second["previous"][0]["category"], "missing_tests");
}

#[tokio::test]
async fn the_criteria_join_the_plan_the_approver_sees_and_the_hash_covers() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let t = ticket(&w, "T-criteria-plan").await;
    w.orch.run_one().await.unwrap();
    let (plan, hash, crit): (String, String, serde_json::Value) =
        sqlx::query_as("SELECT plan_text, plan_hash, criteria FROM tickets WHERE id = $1")
            .bind(t)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert!(
        plan.contains(
            "Acceptance criteria:\n1. an empty list gives no error\n2. the old name still answers"
        ),
        "{plan}"
    );
    assert_eq!(crit.as_array().unwrap().len(), 2);
    use sha2::{Digest, Sha256};
    assert_eq!(
        hash,
        format!("{:x}", Sha256::digest(plan.as_bytes())),
        "the approver approves the criteria with the plan: they are in the hash"
    );
}

#[tokio::test]
async fn a_criterion_not_met_sends_an_approving_reviewer_back_and_then_it_is_met() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    hands_off(&w).await;
    let t = ticket(&w, "T-criteria-fix").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    let verdicts = reviews(&w, t).await;
    assert_eq!(
        verdicts,
        vec![("changes".to_string(), 0), ("approve".to_string(), 1)],
        "approve with an unmet criterion is changes; once it is met, approve"
    );
    let first: serde_json::Value = sqlx::query_scalar(
        "SELECT detail FROM audit_events WHERE ticket_id = $1 AND action = 'ticket.reviewed' ORDER BY id LIMIT 1",
    )
    .bind(t)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(first["blockers"][0]["category"], "criteria_unmet");
    assert!(
        first["blockers"][0]["issue"]
            .as_str()
            .unwrap()
            .contains("Criterion 2 is not met"),
        "{first}"
    );
    w.orch.sweep_status().await.unwrap();
    assert!(
        w.read_state("edits.log").contains("Criteria met: 2 of 2."),
        "the status comment says how many were met"
    );
}

#[tokio::test]
async fn a_criterion_the_reviewer_leaves_out_counts_as_unclear() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    hands_off(&w).await;
    let t = ticket(&w, "T-criteria-silent").await;
    drive(&w).await;
    let first: serde_json::Value = sqlx::query_scalar(
        "SELECT detail FROM audit_events WHERE ticket_id = $1 AND action = 'ticket.reviewed' ORDER BY id LIMIT 1",
    )
    .bind(t)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(first["verdict"], "changes");
    assert_eq!(first["criteria"][1]["verdict"], "unclear");
    assert!(first["blockers"][0]["issue"]
        .as_str()
        .unwrap()
        .contains("not shown to be met"));
}

#[tokio::test]
async fn a_reviewer_that_does_not_know_criteria_holds_nothing_back_and_says_they_were_not_checked()
{
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    hands_off(&w).await;
    let t = ticket(&w, "T-nokey").await;
    drive(&w).await;
    assert_eq!(
        state(&w.pool, t).await,
        "merged",
        "an engine that cannot answer is not a blocker"
    );
    let nc: serde_json::Value = sqlx::query_scalar(
        "SELECT detail->'not_checked' FROM audit_events WHERE ticket_id = $1 AND action = 'ticket.reviewed'",
    )
    .bind(t)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert!(
        nc[0]
            .as_str()
            .unwrap()
            .contains("acceptance criteria were not checked"),
        "{nc}"
    );
}

#[tokio::test]
async fn the_reviewer_runs_on_its_own_engine_and_no_other_role_does() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let mut w = world(pool, |_| {}).await;
    hands_off(&w).await;
    let env = [
        ("FAKE_STATE_DIR", w.state_dir().display().to_string()),
        (
            "FAKE_REMOTE_ROOT",
            w.dir.path().join("remote").display().to_string(),
        ),
        ("FAKE_REVIEWER_ONLY", "1".to_string()),
    ];
    w.orch.set_reviewer_engine(Some(
        tasklane_orchestrator::host::PluginClient::spawn(&spec(&env)).unwrap(),
    ));
    let t = ticket(&w, "T-two-engines").await;
    drive(&w).await;
    assert_eq!(
        state(&w.pool, t).await,
        "merged",
        "triage and development ran on the main engine, which the second one would have refused"
    );
    assert_eq!(
        w.read_state("second_engine.log").trim(),
        "T-two-engines",
        "the review, and only the review, ran on the second engine"
    );
    assert!(w.orch.plugins_ready().await, "both engines answer");
}

#[tokio::test]
async fn two_split_reviewers_each_judge_only_their_own_categories_and_the_answers_join() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |c| c.review_split = true).await;
    hands_off(&w).await;
    let t = ticket(&w, "T-criteria-split").await;
    drive(&w).await;
    assert_eq!(
        state(&w.pool, t).await,
        "merged",
        "the standards reviewer's ticket_mismatch is not its to judge, so it is dropped"
    );
    let calls: Vec<serde_json::Value> = w
        .read_state("focus_calls.log")
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(
        calls
            .iter()
            .map(|c| c["focus"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["standards", "spec"]
    );
    assert_eq!(
        calls[0]["criteria"].as_array().unwrap().len(),
        0,
        "the standards reviewer is not given the criteria"
    );
    assert_eq!(
        calls[1]["criteria"].as_array().unwrap().len(),
        2,
        "the specification reviewer is"
    );
    let d: serde_json::Value = sqlx::query_scalar(
        "SELECT detail FROM audit_events WHERE ticket_id = $1 AND action = 'ticket.reviewed'",
    )
    .bind(t)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        d["split"],
        serde_json::json!({"standards": "approve", "spec": "approve"})
    );
    assert_eq!(d["criteria"].as_array().unwrap().len(), 2);
    assert_eq!(
        d["not_checked"],
        serde_json::json!(["the code was not run", "the migration was not tried"]),
        "what either one did not check, once"
    );
    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM runs WHERE actor = 'reviewer'")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        runs, 2,
        "both runs are recorded, so the token budget counts both"
    );
}

#[tokio::test]
async fn a_bug_the_standards_reviewer_finds_sends_the_work_back_even_if_the_other_approves() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |c| c.review_split = true).await;
    hands_off(&w).await;
    let t = ticket(&w, "T-split-bug").await;
    drive(&w).await;
    let first: serde_json::Value = sqlx::query_scalar(
        "SELECT detail FROM audit_events WHERE ticket_id = $1 AND action = 'ticket.reviewed' ORDER BY id LIMIT 1",
    )
    .bind(t)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(first["verdict"], "changes");
    assert_eq!(
        first["split"],
        serde_json::json!({"standards": "changes", "spec": "approve"})
    );
    let cats: Vec<&str> = first["blockers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["category"].as_str().unwrap())
        .collect();
    assert_eq!(
        cats,
        ["bug"],
        "the standards reviewer's ticket_mismatch was dropped"
    );
}

#[tokio::test]
async fn without_the_switch_the_reviewer_is_asked_once_and_with_no_focus() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    hands_off(&w).await;
    ticket(&w, "T-one-reviewer").await;
    drive(&w).await;
    assert_eq!(w.read_state("focus_calls.log"), "");
    assert!(w
        .read_state("review_diffs.log")
        .lines()
        .any(|l| !l.is_empty()));
}

#[tokio::test]
async fn what_the_reviewer_did_not_check_is_kept_and_shown_in_the_status_comment() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    hands_off(&w).await;
    let t = ticket(&w, "T-unchecked").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    let kept: serde_json::Value = sqlx::query_scalar(
        "SELECT detail->'not_checked' FROM audit_events WHERE ticket_id = $1 AND action = 'ticket.reviewed'",
    )
    .bind(t)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(kept, serde_json::json!(["the code was not run"]));
    w.orch.sweep_status().await.unwrap();
    assert!(
        w.read_state("edits.log")
            .contains("Not checked: the code was not run"),
        "a person reads it where they read the verdict"
    );
}

#[tokio::test]
async fn a_category_the_repository_does_not_let_the_reviewer_block_on_is_only_a_note() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    hands_off(&w).await;
    sqlx::query("UPDATE services SET agent_profile = '{\"review_skip\": [\"missing_tests\"]}'")
        .execute(&w.pool)
        .await
        .unwrap();
    let t = ticket(&w, "T-always-test").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    assert_eq!(reviews(&w, t).await, vec![("approve".to_string(), 0)]);
    assert_eq!(w.read_state("dev_calls.log").lines().count(), 1);
    // a bug can still block: that category was not skipped
    let w = world(test_pool().await.unwrap(), |_| {}).await;
    hands_off(&w).await;
    sqlx::query("UPDATE services SET agent_profile = '{\"review_skip\": [\"missing_tests\"]}'")
        .execute(&w.pool)
        .await
        .unwrap();
    let b = ticket(&w, "T-always-bug").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, b).await, "failed");
}

#[tokio::test]
async fn a_bug_the_reviewer_keeps_seeing_after_the_last_round_stops_the_ticket_for_a_person() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    hands_off(&w).await;
    let t = ticket(&w, "T-always-bug").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "failed");
    let err: String = sqlx::query_scalar("SELECT last_error FROM tickets WHERE id = $1")
        .bind(t)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert!(
        err.contains("a person must look at it") && err.contains("[bug]"),
        "{err}"
    );
    assert!(!audit_actions(&w.pool, t)
        .await
        .contains(&"ticket.merged".to_string()));
}

#[tokio::test]
async fn something_outside_the_list_never_holds_a_change_back() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    hands_off(&w).await;
    let t = ticket(&w, "T-style-only").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    assert_eq!(
        reviews(&w, t).await,
        vec![("approve".to_string(), 0)],
        "no round was spent"
    );
    assert_eq!(
        w.read_state("dev_calls.log").lines().count(),
        1,
        "the developer was not sent back"
    );
}

#[tokio::test]
async fn what_a_reviewer_asked_for_reaches_the_developer_as_a_short_list() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    hands_off(&w).await;
    ticket(&w, "T-always-test").await;
    drive(&w).await;
    let log = w.read_state("dev_calls.log");
    let second: serde_json::Value = serde_json::from_str(log.lines().nth(1).unwrap()).unwrap();
    let feedback = second["feedback"].as_str().unwrap();
    assert!(
        feedback.contains("- [missing_tests] app.py: add a test for the new branch"),
        "{feedback}"
    );
}

#[tokio::test]
async fn the_jobs_of_a_repository_in_watch_mode_wait_without_being_picked_up_and_put_back() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let t = ticket(&w, "T-plain").await;
    sqlx::query("UPDATE services SET mode = 'watch'")
        .execute(&w.pool)
        .await
        .unwrap();
    for _ in 0..3 {
        assert_eq!(w.orch.run_one().await.unwrap(), RunResult::Idle);
    }
    let (status, attempts): (String, i16) =
        sqlx::query_as("SELECT status, attempts FROM jobs WHERE ticket_id = $1")
            .bind(t)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!((status.as_str(), attempts), ("queued", 0), "never claimed");
    // a repository whose own file caps it at watch is held the same way
    sqlx::query("UPDATE services SET mode = 'full', overrides = '{\"mode_cap\": \"watch\"}'")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(w.orch.run_one().await.unwrap(), RunResult::Idle);
    // and it goes on when the repository is switched back on
    sqlx::query("UPDATE services SET mode = 'triage', overrides = '{}'")
        .execute(&w.pool)
        .await
        .unwrap();
    drive(&w).await;
    assert_ne!(state(&w.pool, t).await, "new");
}

#[tokio::test]
async fn a_merged_ticket_learns_which_release_tag_holds_its_change() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    sqlx::query("UPDATE services SET agent_profile = '{\"target_branch\":\"dev\"}'")
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(std::process::Command::new("git")
        .args(["branch", "dev", "main"])
        .current_dir(w.remote())
        .status()
        .unwrap()
        .success());
    let t = ticket(&w, "T-plain").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    let released = || async {
        sqlx::query_scalar::<_, Option<String>>("SELECT released_in FROM tickets WHERE id = $1")
            .bind(t)
            .fetch_one(&w.pool)
            .await
            .unwrap()
    };
    std::fs::write(
        w.state_dir().join("services.json"),
        r#"[{"external_id":"org/repo","default_branch":"main","archived":false,"private":true}]"#,
    )
    .unwrap();
    // no tag holds it yet
    w.orch.sync_once().await.unwrap();
    assert_eq!(released().await, None);
    assert_eq!(w.read_state("release_calls.log").lines().count(), 1);
    // asked again at most every ten minutes
    w.orch.sync_once().await.unwrap();
    assert_eq!(
        w.read_state("release_calls.log").lines().count(),
        1,
        "not asked again at once"
    );
    // the owner tags a release
    std::fs::write(w.state_dir().join("release_tag.json"), r#""v1.8.0""#).unwrap();
    sqlx::query(
        "UPDATE tickets SET release_checked_at = now() - interval '11 minutes' WHERE id = $1",
    )
    .bind(t)
    .execute(&w.pool)
    .await
    .unwrap();
    w.orch.sync_once().await.unwrap();
    assert_eq!(released().await.as_deref(), Some("v1.8.0"));
    // known now: not asked any more
    sqlx::query(
        "UPDATE tickets SET release_checked_at = now() - interval '11 minutes' WHERE id = $1",
    )
    .bind(t)
    .execute(&w.pool)
    .await
    .unwrap();
    w.orch.sync_once().await.unwrap();
    assert_eq!(w.read_state("release_calls.log").lines().count(), 2);
}

#[tokio::test]
async fn a_person_who_pushes_during_the_review_gets_their_commit_reviewed_instead_of_a_failure() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let t = ticket(&w, "T-plain").await;
    for _ in 0..60 {
        w.orch.run_one().await.unwrap();
        if state(&w.pool, t).await == "reviewing" {
            break;
        }
    }
    assert_eq!(state(&w.pool, t).await, "reviewing");

    // a person fixes the branch by hand before the reviewer looks at it
    let clone = w.dir.path().join("person");
    let git = |dir: &std::path::Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=p", "-c", "user.email=p@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    git(
        w.dir.path(),
        &["clone", "-q", w.remote().to_str().unwrap(), "person"],
    );
    let branch = format!("tasklane/{t}");
    git(
        &clone,
        &["checkout", "-q", "-B", &branch, &format!("origin/{branch}")],
    );
    std::fs::write(clone.join("hand-fix.txt"), "fixed by a person\n").unwrap();
    git(&clone, &["add", "-A"]);
    git(&clone, &["commit", "-q", "-m", "fix by hand"]);
    git(&clone, &["push", "-q", "origin", &branch]);
    let theirs = git(&clone, &["rev-parse", "HEAD"]);

    drive(&w).await;
    assert_eq!(
        state(&w.pool, t).await,
        "merged",
        "{:?}",
        audit_actions(&w.pool, t).await
    );
    let head: String = sqlx::query_scalar("SELECT head_sha FROM tickets WHERE id = $1")
        .bind(t)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(head, theirs);
    let touched: bool = sqlx::query_scalar("SELECT person_pushed FROM tickets WHERE id = $1")
        .bind(t)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert!(touched);
}

#[tokio::test]
async fn a_person_can_finish_a_merged_ticket_that_left_work_and_its_issue_is_closed() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let t = ticket(&w, "T-partial").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    assert!(w.read_state("closed.log").is_empty());

    w.orch.close_issue_done(t).await.unwrap();
    assert_eq!(state(&w.pool, t).await, "closed_done");
    assert!(
        !w.read_state("closed.log").trim().is_empty(),
        "the issue is closed on the source"
    );
    assert!(w
        .read_state("comments.log")
        .contains("what was left for a person is done"));
    assert!(audit_actions(&w.pool, t)
        .await
        .contains(&"ticket.closed_done".to_string()));
    // pressing it again is refused
    assert!(w.orch.close_issue_done(t).await.is_err());
}

#[tokio::test]
async fn work_the_developer_could_not_finish_is_merged_but_its_issue_stays_open_and_holds_up_the_tickets_that_wait_for_it(
) {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let t = ticket(&w, "T-partial").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    let remaining: Option<String> =
        sqlx::query_scalar("SELECT remaining FROM tickets WHERE id = $1")
            .bind(t)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(remaining.as_deref(), Some("run the script on an old phone"));
    let said = w.read_state("comments.log");
    assert!(
        said.contains("This issue stays open") && said.contains("old phone"),
        "{said}"
    );

    // the change is in the default branch, and still nothing closes the issue
    std::fs::write(
        w.state_dir().join("services.json"),
        r#"[{"external_id":"org/repo","default_branch":"main","archived":false,"private":true}]"#,
    )
    .unwrap();
    w.set_flag("in_branch");
    w.orch.sync_once().await.unwrap();
    w.orch.sync_once().await.unwrap();
    assert_eq!(state(&w.pool, t).await, "merged");
    assert!(
        w.read_state("closed.log").is_empty(),
        "the issue must stay open"
    );

    // a ticket that waits for it keeps waiting
    sqlx::query("UPDATE tickets SET external_ref = '77' WHERE id = $1")
        .bind(t)
        .execute(&w.pool)
        .await
        .unwrap();
    waits_for(&w, "T-waits", "[77]");
    let waiting = ticket(&w, "T-waits").await;
    drive(&w).await;
    assert_eq!(
        state(&w.pool, waiting).await,
        "queued",
        "the work it needs is not finished"
    );

    // a person closes the issue: the ticket ends, and what waited for it goes on
    // (the ticket source reports the issue closed from now on)
    sqlx::query("UPDATE tickets SET external_ref = 'closed-77' WHERE id = $1")
        .bind(t)
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE tickets SET issue_checked_at = NULL WHERE id = $1")
        .bind(t)
        .execute(&w.pool)
        .await
        .unwrap();
    w.orch.sync_once().await.unwrap();
    assert_eq!(state(&w.pool, t).await, "closed_done");
}

#[tokio::test]
async fn a_pull_request_that_conflicts_with_its_base_gets_the_base_merged_in_and_goes_through_review_and_ci_again(
) {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    w.arm("merge_conflict");
    let t = ticket(&w, "T-plain").await;
    for _ in 0..60 {
        w.orch.run_one().await.unwrap();
        if state(&w.pool, t).await == "merge_ready" {
            break;
        }
    }
    assert_eq!(state(&w.pool, t).await, "merge_ready");

    // another change reaches main first, on the very file the ticket added
    let git = |dir: &std::path::Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=p", "-c", "user.email=p@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    git(
        w.dir.path(),
        &["clone", "-q", w.remote().to_str().unwrap(), "person"],
    );
    let clone = w.dir.path().join("person");
    std::fs::write(clone.join("fix.txt"), "somebody else's change\n").unwrap();
    git(&clone, &["add", "-A"]);
    git(&clone, &["commit", "-q", "-m", "main moved"]);
    git(&clone, &["push", "-q", "origin", "HEAD:main"]);
    let main_head = git(&clone, &["rev-parse", "HEAD"]);

    drive(&w).await;
    assert_eq!(
        state(&w.pool, t).await,
        "merged",
        "{:?}",
        audit_actions(&w.pool, t).await
    );
    let actions = audit_actions(&w.pool, t).await;
    assert!(
        actions.contains(&"ticket.merge_conflict".to_string()),
        "{actions:?}"
    );
    assert_eq!(
        actions.iter().filter(|a| *a == "ticket.reviewed").count(),
        2,
        "the merged result is reviewed again"
    );
    // the ticket's branch now holds what main had
    let branch = format!("tasklane/{t}");
    let ancestor = std::process::Command::new("git")
        .current_dir(w.remote())
        .args(["merge-base", "--is-ancestor", &main_head, &branch])
        .status()
        .unwrap();
    assert!(ancestor.success(), "main was not merged into the branch");
    let calls = w.read_state("dev_calls.log");
    assert!(
        calls.lines().last().unwrap().contains("MERGE CONFLICT"),
        "{calls}"
    );
}

#[tokio::test]
async fn a_branch_that_fell_behind_its_base_is_brought_up_to_date_cleanly_before_it_is_reviewed() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let t = ticket(&w, "T-plain").await;
    for _ in 0..60 {
        w.orch.run_one().await.unwrap();
        if state(&w.pool, t).await == "reviewing" {
            break;
        }
    }
    assert_eq!(state(&w.pool, t).await, "reviewing");

    // another change reaches main, on a file the ticket did not touch
    let git = |dir: &std::path::Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=p", "-c", "user.email=p@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    git(
        w.dir.path(),
        &["clone", "-q", w.remote().to_str().unwrap(), "person"],
    );
    let clone = w.dir.path().join("person");
    std::fs::write(clone.join("elsewhere.txt"), "another ticket's change\n").unwrap();
    git(&clone, &["add", "-A"]);
    git(&clone, &["commit", "-q", "-m", "main moved"]);
    git(&clone, &["push", "-q", "origin", "HEAD:main"]);
    let main_head = git(&clone, &["rev-parse", "HEAD"]);

    drive(&w).await;
    assert_eq!(
        state(&w.pool, t).await,
        "merged",
        "{:?}",
        audit_actions(&w.pool, t).await
    );
    let actions = audit_actions(&w.pool, t).await;
    assert!(
        actions.contains(&"ticket.branch_updated".to_string()),
        "{actions:?}"
    );
    let branch = format!("tasklane/{t}");
    let ancestor = std::process::Command::new("git")
        .current_dir(w.remote())
        .args(["merge-base", "--is-ancestor", &main_head, &branch])
        .status()
        .unwrap();
    assert!(ancestor.success(), "main was not merged into the branch");
    // no person worked on the branch, and the developer ran once
    let touched: bool = sqlx::query_scalar("SELECT person_pushed FROM tickets WHERE id = $1")
        .bind(t)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert!(!touched);
    assert_eq!(w.read_state("dev_calls.log").lines().count(), 1);
}

#[tokio::test]
async fn the_reviewer_gets_a_read_only_checkout_of_the_head_it_reviews_and_it_is_removed_afterwards(
) {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let t = ticket(&w, "T-plain").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "merged");
    let calls = w.read_state("review_calls.log");
    let first: serde_json::Value = serde_json::from_str(calls.lines().next().unwrap()).unwrap();
    assert_eq!(first["workspace"], true, "{calls}");
    assert_eq!(
        first["sees_the_change"], true,
        "the checkout holds the change under review: {calls}"
    );
    // nothing is left behind in the checkouts directory
    let left: Vec<_> = std::fs::read_dir(w.dir.path().join("data").join("ask"))
        .map(|d| d.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    assert!(left.is_empty(), "leftover checkouts: {left:?}");
}
