//! The live status comment (docs/design/10-quiet-notifications.md): one comment per ticket, edited in place, with a
//! new comment only when a person is needed or the work ends. Real Postgres, fake source plug-in.

mod common;
use common::*;

use tasklane_orchestrator::approval::{decide, Decision, Principal};

async fn status_ref(w: &World, t: i64) -> Option<String> {
    sqlx::query_scalar("SELECT status_ref FROM tickets WHERE id = $1")
        .bind(t)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

/// A ticket moved on by something that is not a job step (a person approving, say): the way a real change shows.
async fn bump(w: &World, t: i64) {
    sqlx::query("UPDATE tickets SET updated_at = now() + interval '1 second' WHERE id = $1")
        .bind(t)
        .execute(&w.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn triage_writes_the_status_comment_once_and_the_sweep_edits_it_when_the_ticket_moves() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let t = ticket(&w, "T-plain").await;
    w.orch.run_one().await.unwrap(); // triage
    let said = w.read_state("comments.log");
    assert_eq!(said.lines().count(), 1, "{said}");
    assert!(
        said.contains("**Now:** waiting for a free developer."),
        "{said}"
    );
    assert!(said.contains("Triaged as level 1."), "{said}");
    assert_eq!(status_ref(&w, t).await.as_deref(), Some("1"));
    // nothing has changed since: the sweep has nothing to do
    assert_eq!(w.orch.sweep_status().await.unwrap(), 0);
    // the ticket moves (the sweep is what writes it, not the step)
    drive(&w).await;
    assert_eq!(w.orch.sweep_status().await.unwrap(), 1);
    assert_eq!(w.read_state("edits.log").lines().count(), 1);
    assert_eq!(
        w.read_state("comments.log").lines().count(),
        2,
        "the status, and the merge: no comment per step"
    );
    // a second sweep finds the same text: no call
    bump(&w, t).await;
    assert_eq!(w.orch.sweep_status().await.unwrap(), 0);
    assert_eq!(w.read_state("edits.log").lines().count(), 1);
}

#[tokio::test]
async fn a_ticket_that_waits_for_a_person_says_so_in_its_one_comment_and_is_not_told_again_when_approved(
) {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let t = ticket(&w, "T-risky").await; // the rules say a person must approve it
    w.orch.run_one().await.unwrap();
    assert_eq!(state(&w.pool, t).await, "awaiting_approval");
    let said = w.read_state("comments.log");
    assert_eq!(said.lines().count(), 1, "{said}");
    assert!(said.contains("waiting for a person to approve"), "{said}");
    add_principal(&w.pool, "alice", "owner").await;
    let hash: String = sqlx::query_scalar("SELECT plan_hash FROM tickets WHERE id = $1")
        .bind(t)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    decide(
        &w.pool,
        t,
        &Principal {
            channel: "console".into(),
            reference: "alice".into(),
        },
        "console",
        Decision::Approve,
        &hash,
    )
    .await
    .unwrap();
    assert_eq!(w.orch.sweep_status().await.unwrap(), 1);
    let edits = w.read_state("edits.log");
    assert!(
        edits.contains("Approved by a person (level")
            && edits.contains("**Now:** waiting for a free developer"),
        "{edits}"
    );
    assert_eq!(
        w.read_state("comments.log").lines().count(),
        1,
        "an approval is a line, not a comment"
    );
}

#[tokio::test]
async fn a_comment_a_person_deleted_is_written_again_instead_of_leaving_the_ticket_without_a_status(
) {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let t = ticket(&w, "T-plain").await;
    w.orch.run_one().await.unwrap();
    assert_eq!(status_ref(&w, t).await.as_deref(), Some("1"));
    w.set_flag("comment_gone");
    drive(&w).await;
    assert_eq!(w.orch.sweep_status().await.unwrap(), 1);
    assert_eq!(
        status_ref(&w, t).await.as_deref(),
        Some("3"),
        "the new comment is the status now"
    );
    assert!(w
        .read_state("comments.log")
        .lines()
        .nth(2)
        .unwrap()
        .contains("**Now:**"));
}

#[tokio::test]
async fn a_source_that_cannot_edit_never_gets_a_comment_per_step_instead() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let t = ticket(&w, "T-plain").await;
    w.orch.run_one().await.unwrap();
    w.set_flag("no_edit_comment");
    drive(&w).await;
    assert_eq!(
        w.orch.sweep_status().await.unwrap(),
        0,
        "the edit failed: it is not counted"
    );
    let said = w.read_state("comments.log");
    assert_eq!(
        said.lines().count(),
        2,
        "only the status and the merge: {said}"
    );
    // a failed edit is given up for this version, not repeated at every round
    let failures_before = w.read_state("edits.log").lines().count();
    assert_eq!(w.orch.sweep_status().await.unwrap(), 0);
    assert_eq!(w.read_state("edits.log").lines().count(), failures_before);
    let _ = t;
}

#[tokio::test]
async fn a_ticket_nobody_wrote_to_gets_no_status_comment_from_the_sweep() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    let t = ticket(&w, "T-plain").await;
    assert_eq!(status_ref(&w, t).await, None);
    bump(&w, t).await;
    assert_eq!(w.orch.sweep_status().await.unwrap(), 0);
    assert!(w.read_state("comments.log").is_empty());
}

#[tokio::test]
async fn a_ticket_that_stopped_keeps_its_reason_out_of_the_comment_and_asks_once() {
    let Some(pool) = test_pool().await else {
        return;
    };
    let w = world(pool, |_| {}).await;
    w.set_flag("ci_always_red"); // CI never passes: the runs are used up
    let t = ticket(&w, "T-plain").await;
    drive(&w).await;
    assert_eq!(state(&w.pool, t).await, "failed");
    w.orch.sweep_status().await.unwrap();
    let said = w.read_state("comments.log");
    assert_eq!(
        said.lines()
            .filter(|l| l.contains("stopped on this ticket and needs a person"))
            .count(),
        1,
        "a person is asked once, by a comment of its own: {said}"
    );
    assert_eq!(said.lines().count(), 2, "the status, and that one: {said}");
    let edits = w.read_state("edits.log");
    assert!(
        edits.contains("**Now:** stopped; a person needs to look at it"),
        "{edits}"
    );
    assert!(
        !said.contains("CI failed: ") && !edits.contains("runs)"),
        "the reason stays in the console"
    );
}
