use serde::Deserialize;
use serde_json::{json, Value};
use tasklane_core::{floor_from_text, transition, Actor, Level, State};
use tasklane_queue::ClaimedJob;

use super::{sha256_hex, text_of};
use crate::{Error, Orchestrator, RunResult};

/// What the engine returns for the `triage` role.
#[derive(Debug, Deserialize)]
struct TriageOutput {
    level: u8,
    plan: String,
    #[serde(default)]
    questions: Vec<String>,
    /// Checkable statements the reviewer later answers for. They join the plan text, so the approver sees them
    /// and the plan hash covers them.
    #[serde(default)]
    criteria: Vec<String>,
}

/// The plan as the approver reads it and the hash covers it: the plan, then the numbered criteria.
fn plan_with_criteria(plan: &str, criteria: &[String]) -> String {
    if criteria.is_empty() {
        return plan.to_string();
    }
    let list: Vec<String> = criteria
        .iter()
        .enumerate()
        .map(|(i, c)| format!("{}. {c}", i + 1))
        .collect();
    format!("{plan}\n\nAcceptance criteria:\n{}", list.join("\n"))
}

pub(crate) async fn run(o: &Orchestrator, job: &ClaimedJob) -> Result<RunResult, Error> {
    let t = o.load_ticket_fresh(job.ticket_id).await?;
    if t.mode == "watch" {
        // the repository's own file may have just capped it at watch: hold the work
        o.queue.defer(job, 120.0).await?;
        return Ok(RunResult::Waiting);
    }
    if t.state != State::New {
        return Err(Error::WrongState {
            ticket_id: t.id,
            found: t.state,
            wanted: "new",
        });
    }
    o.check_budget(t.id).await?;
    let item = o.item(&t).await?;
    let (title, body) = (text_of(&item, "title"), text_of(&item, "body"));
    if let Some(r) = propose_duplicate(o, job, &t, &title).await? {
        return Ok(r);
    }
    o.queue
        .checkpoint(job, &json!({"stage": "fetched"}))
        .await?;

    // The agent reads the code of the repository (a detached, read-only checkout of the base branch).
    // If the checkout cannot be made (an empty repository, a network problem) it still triages from the text.
    let workspace = match triage_checkout(o, &t, job).await {
        Ok(p) => Some(p),
        Err(e) => {
            eprintln!("triage: no checkout for ticket {}: {e}", t.id);
            None
        }
    };
    let pending = o.pending_messages(t.id).await;
    let attached = o.attachments_for(&t, "triage").await;
    let out = o
        .engine
        .call(
            "run",
            json!({
                "role": "triage",
                "ticket": {"service": t.service, "ref": t.external_ref, "title": title, "body": body,
                           "comments": item.get("comments").cloned().unwrap_or(Value::Array(vec![]))},
                "profile": o.profile_for(&t).await,
                "account_owner": o.account_owner(t.id, &super::text_of(&item, "author")).await,
                "references": o.references_for(&t.service).await,
                "messages": pending.0,
                "attachments": attached.json(),
                "run_key": format!("t{}", t.id),
                "live_dir": o.cfg.live_dir(),
                "tools": o.tools_for(&t.service, "triage").await,
                "workspace": workspace.as_ref().map(|p| p.worktree.clone()),
                "budget": {"max_secs": o.cfg.call_timeout.as_secs(), "max_tokens": 100000},
                "read_only": true
            }),
            o.cfg.dev_timeout,
        )
        .await;
    o.drop_attachments(&attached);
    if let Some(p) = &workspace {
        o.ws.remove_worktree(p).await;
    }
    let out = out?;
    o.record_run(job, "triage", &out).await?;
    o.mark_messages_delivered(&pending.1).await;
    let out: TriageOutput =
        serde_json::from_value(out).map_err(|e| Error::BadOutput(e.to_string()))?;
    let suggestion = Level::try_from(out.level).map_err(Error::BadOutput)?;
    let criteria: Vec<String> = out
        .criteria
        .iter()
        .map(|c| c.trim().chars().take(240).collect::<String>())
        .filter(|c| !c.is_empty())
        .take(6)
        .collect();
    let plan = plan_with_criteria(&out.plan, &criteria);
    o.queue
        .checkpoint(job, &json!({"stage": "triaged", "level": out.level}))
        .await?;

    let (floor, mut why) = floor_from_text(&format!("{title}\n{body}"));
    // Strangers can open issues on a public repository. Their tickets always need a person,
    // whatever the level, so an outsider cannot start an unattended change.
    let untrusted = item.get("author_trusted").and_then(Value::as_bool) == Some(false);
    if untrusted {
        why.push("author is not a collaborator");
    }
    let always_ask = t.overrides.get("always_ask").and_then(Value::as_bool) == Some(true);
    if always_ask {
        why.push("this repository asks for approval on every ticket");
    }
    // A ticket made from a security alert (its severity is a floor), from a report an app's user wrote, or through a
    // person's AI tool (MCP): a person always decides, and the reason says which of the three it was, because the
    // approver needs to tell them apart (the reporter of an MCP ticket is `mcp:<who>`).
    let (alert_floor, alert_asks, from_app, reporter): (i16, bool, Option<String>, Option<String>) =
        sqlx::query_as(
            "SELECT min_level, require_approval, reporter_platform, reporter_ref FROM tickets WHERE id = $1",
        )
        .bind(t.id)
        .fetch_one(&o.pool)
        .await
        .unwrap_or((1, false, None, None));
    let floor = Level::try_from(u8::try_from(alert_floor).unwrap_or(1))
        .map(|f| f.max(floor))
        .unwrap_or(floor);
    if alert_asks {
        why.push(if from_app.is_some() {
            "a report from an app's user: a person decides"
        } else if reporter.as_deref().is_some_and(|r| r.starts_with("mcp:")) {
            "made through an AI tool (MCP): a person decides"
        } else {
            "made from a security alert: a person decides"
        });
    }
    let level = Level::with_model_suggestion(floor, suggestion);
    let to = if !out.questions.is_empty() {
        State::NeedsInfo
    } else if t.mode != "full"
        || always_ask
        || alert_asks
        || (t.asks_on_risk() && (level.needs_human() || untrusted))
    {
        State::AwaitingApproval
    } else {
        State::Queued
    };

    let mut tx = o.begin(job).await?;
    if to == State::NeedsInfo {
        transition(State::New, State::NeedsInfo, Actor::Orchestrator)?;
    } else {
        transition(State::New, State::Triaged, Actor::Orchestrator)?;
        transition(State::Triaged, to, Actor::Orchestrator)?;
    }
    let plan_hash = sha256_hex(&plan);
    let moved = sqlx::query(
        "UPDATE tickets SET state = $2, level = $3, level_reasons = $4, plan_hash = $5, plan_text = $6, criteria = $7, updated_at = now()
         WHERE id = $1 AND state = 'new'",
    )
    .bind(t.id)
    .bind(to.as_str())
    .bind(i16::from(u8::from(level)))
    .bind(json!(why))
    .bind(&plan_hash)
    .bind(super::develop::cap(&plan))
    .bind(json!(criteria))
    .execute(&mut *tx)
    .await?;
    {
        // how urgent it looks, and what it waits for: plain rules on the labels and the text
        let labels: Vec<String> = item
            .get("labels")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|l| l.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let (priority, why_priority) = tasklane_core::priority_score(&labels, &title, alert_floor);
        let waits: Vec<String> = tasklane_core::depends_on(&format!("{title}\n{body}"))
            .into_iter()
            .filter(|n| *n != t.external_ref)
            .collect();
        sqlx::query(
            "UPDATE tickets SET priority = $2, priority_reasons = $3, depends_on = $4 WHERE id = $1",
        )
        .bind(t.id)
        .bind(priority)
        .bind(json!(why_priority))
        .bind(json!(waits))
        .execute(&mut *tx)
        .await?;
    }
    if moved.rows_affected() != 1 {
        return Err(Error::WrongState {
            ticket_id: t.id,
            found: State::New,
            wanted: "new",
        });
    }
    o.audit(
        &mut tx,
        t.id,
        "ticket.triaged",
        json!({"from": "new", "to": to.as_str(), "level": u8::from(level), "reasons": why, "plan_hash": plan_hash, "questions": out.questions}),
    )
    .await?;
    if to == State::Queued {
        o.enqueue(&mut tx, t.id, "develop", 0.0).await?;
    }
    o.finish_job(&mut tx, job).await?;
    tx.commit().await?;

    // The first word on a ticket is its status comment, which is then edited as the ticket moves; a question for the
    // reporter is a comment of its own, because the reporter has to be told.
    match to {
        State::Queued | State::AwaitingApproval => o.open_status(t.id).await,
        _ => {
            let note = format!(
                "I need more information before I can start:\n- {}",
                out.questions.join("\n- ")
            );
            o.say(&t, &note).await;
        }
    }
    Ok(RunResult::Moved {
        ticket_id: t.id,
        to,
    })
}

async fn triage_checkout(
    o: &Orchestrator,
    t: &crate::ctx::Ticket,
    job: &ClaimedJob,
) -> Result<crate::workspace::Prepared, Error> {
    let token = o.run_token(t, &["contents:read"]).await?;
    let url = o.repo_url(t, Some(&token)).await?;
    o.ws.prepare_readonly(&t.service, &url, &t.base_branch(), job.id)
        .await
}

/// Before spending a model run: does this ticket look like an earlier one? If so a person is asked.
/// A rejected proposal is never made again (`duplicate_checked`).
async fn propose_duplicate(
    o: &Orchestrator,
    job: &ClaimedJob,
    t: &crate::ctx::Ticket,
    title: &str,
) -> Result<Option<RunResult>, Error> {
    let checked: bool = sqlx::query_scalar("SELECT duplicate_checked FROM tickets WHERE id = $1")
        .bind(t.id)
        .fetch_one(o.pool())
        .await?;
    if checked || title.is_empty() {
        return Ok(None);
    }
    let found = match crate::duplicates::find(o.pool(), t.id, title).await? {
        Some(c) => Some((c.reference, c.score)),
        None => model_duplicate(o, job, t, title).await,
    };
    let Some((reference, score)) = found else {
        sqlx::query("UPDATE tickets SET duplicate_checked = true WHERE id = $1")
            .bind(t.id)
            .execute(o.pool())
            .await?;
        return Ok(None);
    };
    let c = crate::duplicates::Candidate { reference, score };
    let mut tx = o.begin(job).await?;
    o.set_state(
        &mut tx,
        t.id,
        State::New,
        State::DuplicateProposed,
        Actor::Orchestrator,
    )
    .await?;
    sqlx::query("UPDATE tickets SET duplicate_of = $2, duplicate_checked = true WHERE id = $1")
        .bind(t.id)
        .bind(&c.reference)
        .execute(&mut *tx)
        .await?;
    o.audit(
        &mut tx,
        t.id,
        "ticket.duplicate_proposed",
        json!({"of": c.reference, "similarity": (c.score * 100.0).round() / 100.0}),
    )
    .await?;
    o.finish_job(&mut tx, job).await?;
    tx.commit().await?;
    o.say(
        t,
        &format!(
            "This looks like a duplicate of #{}. A person will confirm or reject that; nothing else happens until then.",
            c.reference
        ),
    )
    .await;
    Ok(Some(RunResult::Moved {
        ticket_id: t.id,
        to: State::DuplicateProposed,
    }))
}

/// Opt-in (`TASKLANE_DUPLICATE_MODEL=1`): ask the model whether the ticket repeats one of the most
/// recent tickets. It can only name one of the listed tickets, and a person still decides.
async fn model_duplicate(
    o: &Orchestrator,
    job: &ClaimedJob,
    t: &crate::ctx::Ticket,
    title: &str,
) -> Option<(String, f64)> {
    if !o.cfg.duplicate_model || o.check_budget(t.id).await.is_err() {
        return None;
    }
    let recent = crate::duplicates::recent(o.pool(), t.id).await.ok()?;
    if recent.is_empty() {
        return None;
    }
    let candidates: Vec<Value> = recent
        .iter()
        .map(|(r, ti)| json!({"ref": r, "title": ti}))
        .collect();
    let out = o
        .engine
        .call(
            "run",
            json!({
                "role": "duplicate",
                "ticket": {"service": t.service, "ref": t.external_ref, "title": title, "body": "", "comments": []},
                "candidates": candidates,
                "profile": {},
                "budget": {"max_secs": o.cfg.call_timeout.as_secs(), "max_tokens": 20000},
                "read_only": true
            }),
            o.cfg.call_timeout,
        )
        .await
        .ok()?;
    let _ = o.record_run(job, "duplicate", &out).await;
    let named = out.get("duplicate_of").and_then(Value::as_str)?;
    recent
        .iter()
        .any(|(r, _)| r == named)
        .then(|| (named.to_string(), 0.0))
}
