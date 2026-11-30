use serde_json::{json, Value};
use tasklane_core::{Actor, State};
use tasklane_queue::ClaimedJob;

use super::text_of;
use crate::{Error, Orchestrator, RunResult};

/// Pushes the branch and opens the pull request, with a token that lives for this run only.
pub(crate) async fn run(o: &Orchestrator, job: &ClaimedJob) -> Result<RunResult, Error> {
    let t = o.load_ticket(job.ticket_id).await?;
    if !matches!(t.state, State::Rescoring | State::Queued) {
        return Err(Error::WrongState {
            ticket_id: t.id,
            found: t.state,
            wanted: "rescoring or queued",
        });
    }
    let branch = t
        .branch
        .clone()
        .ok_or_else(|| Error::Fatal("no branch recorded for this ticket".into()))?;
    let token = o
        .run_token(&t, &["contents:write", "pull_requests:write"])
        .await?;
    let url = o.repo_url(&t, Some(&token)).await?;
    // A person may have fixed the branch by hand since: their commit is the head now, and the push of an
    // older copy would be refused.
    if let Some(head) = o.ws.adopt_remote_tip(&t.service, &url, &branch).await? {
        sqlx::query("UPDATE tickets SET head_sha = $2, person_pushed = true WHERE id = $1")
            .bind(t.id)
            .bind(&head)
            .execute(&o.pool)
            .await?;
    }
    // Work that was started over (see approval::retry_or_close): the pull request it replaces is
    // closed and its branch removed first, so the new branch may even carry the same name.
    let superseded: Option<String> =
        sqlx::query_scalar("SELECT superseded_pr FROM tickets WHERE id = $1")
            .bind(t.id)
            .fetch_one(&o.pool)
            .await?;
    let mut left_open = None;
    if let Some(old) = superseded
        .as_deref()
        .filter(|p| t.pr_ref.as_deref() != Some(p))
    {
        let note = format!(
            "Closed: the work on #{} starts again on the branch `{branch}`, going to `{}`. A new pull request follows.\n\n{}",
            t.external_ref,
            t.base_branch(),
            crate::MARKER
        );
        let closed = o
            .source
            .call(
                "close_pr",
                json!({"service": t.service, "pr": old, "comment": note, "token": token}),
                o.cfg.call_timeout,
            )
            .await;
        // Closed now, closed before (a retry of this step), or merged meanwhile: nothing is left open.
        let done = matches!(&closed, Ok(v) if v.get("closed").and_then(Value::as_bool) == Some(true)
            || v.get("reason").and_then(Value::as_str) == Some("merged"));
        if !done {
            eprintln!(
                "ticket {}: could not close the replaced pull request {old}: {closed:?}",
                t.id
            );
            left_open = Some(old.to_string());
        }
    }
    if let Err(e) = o.ws.push(&t.service, &url, &branch).await {
        let msg = e.to_string();
        if msg.to_lowercase().contains("workflow") && msg.to_lowercase().contains("permission") {
            return Err(Error::Fatal(
                "the ticket source refuses a push that changes CI workflow files without the Workflows permission. \
                 tasklane does not ask for it by default. Make this change by hand, or grant the App the Workflows permission on purpose."
                    .into(),
            ));
        }
        return Err(e);
    }
    o.queue.checkpoint(job, &json!({"stage": "pushed"})).await?;

    let pr_ref = match &t.pr_ref {
        // A re-developed branch updates the pull request that already exists.
        Some(existing) => existing.clone(),
        None => {
            let item = o.item(&t).await?;
            let title = format!("{} (#{})", text_of(&item, "title"), t.external_ref);
            let credit = o.credit_for(t.id, &text_of(&item, "author")).await;
            let who = if credit.is_empty() {
                String::new()
            } else {
                format!("\n\n{}", credit.pr_line())
            };
            let body = format!("Automated change for #{}.\n\nThis pull request was produced by tasklane and is reviewed and merged by it only after CI passes.{who}", t.external_ref);
            let pr = o
                .source
                .call(
                    "open_pr",
                    json!({"service": t.service, "branch": branch, "base": t.base_branch(), "title": title, "body": body, "token": token}),
                    o.cfg.call_timeout,
                )
                .await?;
            pr.get("pr")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::BadOutput("open_pr without pr".into()))?
                .to_string()
        }
    };

    let mut tx = o.begin(job).await?;
    if t.state == State::Queued {
        o.set_state(
            &mut tx,
            t.id,
            State::Queued,
            State::Rescoring,
            Actor::Orchestrator,
        )
        .await?;
    }
    o.set_state(
        &mut tx,
        t.id,
        State::Rescoring,
        State::PrOpen,
        Actor::Runner,
    )
    .await?;
    o.set_state(
        &mut tx,
        t.id,
        State::PrOpen,
        State::Reviewing,
        Actor::Runner,
    )
    .await?;
    // a new head has been neither reviewed nor passed by CI yet
    sqlx::query("UPDATE tickets SET pr_ref = $2, pushed_head = head_sha, reviewed_head = NULL, ci_green_head = NULL, superseded_pr = NULL WHERE id = $1")
        .bind(t.id)
        .bind(&pr_ref)
        .execute(&mut *tx)
        .await?;
    o.audit(
        &mut tx,
        t.id,
        "ticket.pr_opened",
        json!({"pr": pr_ref, "branch": branch, "base": t.base_branch(), "replaces": superseded}),
    )
    .await?;
    o.enqueue(&mut tx, t.id, "review", 0.0).await?;
    o.finish_job(&mut tx, job).await?;
    tx.commit().await?;
    o.say(
        &t,
        &match left_open {
            None => format!("Opened pull request {pr_ref}. The reviewer looks at it first, then CI is checked."),
            Some(old) => format!("Opened pull request {pr_ref}. The reviewer looks at it first, then CI is checked. It replaces pull request {old}, which I could not close: please close that one by hand."),
        },
    )
    .await;
    Ok(RunResult::Moved {
        ticket_id: t.id,
        to: State::CiRunning,
    })
}
