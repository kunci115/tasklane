use serde_json::{json, Value};
use tasklane_core::{Actor, State};
use tasklane_queue::ClaimedJob;

use crate::{Error, Orchestrator, RunResult};

/// Merges the pull request, but only if its head is still the one that was
/// reviewed. Production is never touched; a person promotes from the dev branch.
pub(crate) async fn run(o: &Orchestrator, job: &ClaimedJob) -> Result<RunResult, Error> {
    let t = o.load_ticket(job.ticket_id).await?;
    if !matches!(t.state, State::MergeReady | State::Queued) {
        return Err(Error::WrongState {
            ticket_id: t.id,
            found: t.state,
            wanted: "merge_ready or queued",
        });
    }
    let pr = t
        .pr_ref
        .clone()
        .ok_or_else(|| Error::Fatal("merge step without a pull request".into()))?;
    let head = t
        .head_sha
        .clone()
        .ok_or_else(|| Error::Fatal("merge step without a reviewed head".into()))?;
    // Only a commit that a reviewer (or a person) approved and that CI passed is merged.
    let (reviewed, green): (Option<String>, Option<String>) =
        sqlx::query_as("SELECT reviewed_head, ci_green_head FROM tickets WHERE id = $1")
            .bind(t.id)
            .fetch_one(&o.pool)
            .await?;
    if reviewed.as_deref() != Some(head.as_str()) || green.as_deref() != Some(head.as_str()) {
        return Err(Error::Fatal(format!(
            "commit {head} is not both approved by a reviewer and passed by CI, so it is not merged"
        )));
    }
    let token = o
        .run_token(&t, &["contents:write", "pull_requests:write"])
        .await?;
    let r = o
        .source
        .call(
            "merge_pr",
            json!({"service": t.service, "pr": pr, "expected_head_sha": head, "token": token}),
            o.cfg.call_timeout,
        )
        .await?;
    let merged = r.get("merged").and_then(Value::as_bool).unwrap_or(false);
    let reason = r
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();

    // Closing the issue later needs the merge commit; ask for it when the merge answer lacked it.
    let merge_sha = match r
        .get("sha")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        Some(sha) => Some(sha.to_string()),
        None if merged => o
            .source
            .call(
                "get_pull",
                json!({"service": t.service, "pr": pr}),
                o.cfg.call_timeout,
            )
            .await
            .ok()
            .and_then(|v| {
                v.get("merge_sha")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            }),
        None => None,
    };
    // GitHub does not always call it a conflict: a pull request it cannot merge may be "dirty" for that reason
    let is_conflict = !merged
        && (reason == "conflict"
            || (reason == "not_mergeable"
                && o.source
                    .call(
                        "get_pull",
                        json!({"service": t.service, "pr": pr}),
                        o.cfg.call_timeout,
                    )
                    .await
                    .ok()
                    .and_then(|v| {
                        v.get("mergeable_state")
                            .and_then(Value::as_str)
                            .map(|s| s == "dirty")
                    })
                    .unwrap_or(false)));
    let mut tx = o.begin(job).await?;
    if t.state == State::Queued {
        o.set_state(
            &mut tx,
            t.id,
            State::Queued,
            State::MergeReady,
            Actor::Orchestrator,
        )
        .await?;
    }
    let to = if merged {
        o.set_state(
            &mut tx,
            t.id,
            State::MergeReady,
            State::Merged,
            Actor::Runner,
        )
        .await?;
        o.audit(
            &mut tx,
            t.id,
            "ticket.merged",
            json!({"pr": pr, "head": head, "merge_sha": merge_sha, "into": t.base_branch(), "closes_on": t.default_branch()}),
        )
        .await?;
        State::Merged
    } else if is_conflict
        && {
            // two tries: a branch that keeps conflicting after that needs a person
            let rounds: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events WHERE ticket_id = $1 AND action = 'ticket.merge_conflict'",
        )
        .bind(t.id)
        .fetch_one(&mut *tx)
        .await?;
            rounds < 2
        }
    {
        // Another change reached the base first: the developer brings the base into the branch and resolves
        // what conflicts; review and CI look at the result before it is merged.
        o.set_state(
            &mut tx,
            t.id,
            State::MergeReady,
            State::Developing,
            Actor::Orchestrator,
        )
        .await?;
        sqlx::query("UPDATE tickets SET last_error = $2 WHERE id = $1")
            .bind(t.id)
            .bind(format!(
                "{}: the pull request no longer merges cleanly into `{}`, because another change reached it first. The base branch is merged into this branch; resolve every conflict so that both changes keep working, remove all conflict markers, and change nothing else.",
                super::develop::MERGE_CONFLICT,
                t.base_branch()
            ))
            .execute(&mut *tx)
            .await?;
        o.audit(
            &mut tx,
            t.id,
            "ticket.merge_conflict",
            json!({"pr": pr, "base": t.base_branch()}),
        )
        .await?;
        o.enqueue(&mut tx, t.id, "develop", 0.0).await?;
        State::Developing
    } else if (reason == "head_moved" || reason == "checks_failing")
        && {
            // a required check tasklane cannot see (or a head that keeps moving) would loop for ever
            let refused: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events WHERE ticket_id = $1 AND action = 'ticket.merge_refused'",
        )
        .bind(t.id)
        .fetch_one(&mut *tx)
        .await?;
            refused >= 3
        }
    {
        tx.rollback().await?;
        return Err(Error::Fatal(format!(
            "the merge was refused three times ({reason}); a check that tasklane cannot see may be required, or the branch keeps changing"
        )));
    } else if reason == "head_moved" || reason == "checks_failing" {
        // Something changed under us: look at CI again; a new head is reviewed again before it is merged.
        o.set_state(
            &mut tx,
            t.id,
            State::MergeReady,
            State::CiRunning,
            Actor::Runner,
        )
        .await?;
        o.audit(
            &mut tx,
            t.id,
            "ticket.merge_refused",
            json!({"reason": reason, "pr": pr}),
        )
        .await?;
        o.enqueue(&mut tx, t.id, "ci", o.cfg.ci_poll_secs).await?;
        State::CiRunning
    } else {
        tx.rollback().await?;
        return Err(Error::Fatal(if reason == "merge_queue" {
            "this repository merges through GitHub's merge queue, which tasklane does not drive yet: add the reviewed pull request to the queue yourself".to_string()
        } else {
            format!("the pull request cannot be merged: {reason}")
        }));
    };
    o.finish_job(&mut tx, job).await?;
    tx.commit().await?;
    let remaining: Option<String> =
        sqlx::query_scalar("SELECT remaining FROM tickets WHERE id = $1")
            .bind(t.id)
            .fetch_one(&o.pool)
            .await?;
    match to {
        State::Merged if remaining.is_some() => {
            o.say(&t, &format!("Merged pull request {pr} into `{}`. This issue stays open: the developer could not do all of it, and what is left is for a person:\n\n{}", t.base_branch(), remaining.unwrap_or_default())).await
        }
        State::Merged if t.base_branch() == t.default_branch() => {
            o.say(&t, &format!("Merged pull request {pr} into `{}`. This issue is closed once the merge is confirmed.", t.base_branch())).await
        }
        State::Merged => {
            o.say(&t, &format!("Merged pull request {pr} into `{}`. This issue stays open until the change reaches `{}`; tasklane closes it then.", t.base_branch(), t.default_branch())).await
        }
        State::Developing => {
            o.say(&t, &format!("Pull request {pr} no longer merges into `{}` (another change reached it first). Bringing the branch up to date; the reviewer and CI look at the result again.", t.base_branch())).await
        }
        _ => o.say(&t, &format!("Merge was refused ({reason}); checking again.")).await,
    }
    Ok(RunResult::Moved {
        ticket_id: t.id,
        to,
    })
}
