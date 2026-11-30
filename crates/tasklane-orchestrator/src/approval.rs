//! Approvals. A person with the right role says yes or no to one exact plan;
//! nothing else moves a ticket out of `awaiting_approval` (not a timer, not free text).

use serde_json::json;
use sqlx::PgPool;
use tasklane_core::{transition, Actor, Level, State};

#[derive(Debug, Clone)]
pub struct Principal {
    pub channel: String,
    pub reference: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Approve,
    Reject,
}

#[derive(Debug, thiserror::Error)]
pub enum ApprovalError {
    #[error("{0}")]
    NotAllowed(String),
    #[error("no such ticket")]
    UnknownTicket,
    #[error("ticket is {0:?}, not awaiting approval")]
    WrongState(State),
    #[error("the plan changed since this approval was requested; look at the ticket again")]
    StalePlan,
    #[error(transparent)]
    Transition(#[from] tasklane_core::TransitionError),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

/// state, level, plan hash, branch, pull request
type TicketRow = (
    String,
    Option<i16>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn role_allows(role: &str, level: Level) -> bool {
    match (role, level) {
        ("owner", _) => true,
        ("team_approver", l) => l <= Level::L2,
        _ => false,
    }
}

/// Record a decision on a ticket. `plan_hash` is the hash the approver was shown;
/// if the ticket's plan has changed since, the decision is refused.
pub async fn decide(
    pool: &PgPool,
    ticket_id: i64,
    who: &Principal,
    via: &str,
    decision: Decision,
    plan_hash: &str,
) -> Result<State, ApprovalError> {
    let mut tx = pool.begin().await?;
    let role: Option<String> =
        sqlx::query_scalar("SELECT role FROM principals WHERE channel = $1 AND ref = $2")
            .bind(&who.channel)
            .bind(&who.reference)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(role) = role else {
        return Err(ApprovalError::NotAllowed(
            "you are not registered as an approver".into(),
        ));
    };
    let row: Option<TicketRow> = sqlx::query_as(
        "SELECT state, level, plan_hash, branch, pr_ref, head_sha, pushed_head FROM tickets WHERE id = $1 FOR UPDATE",
    )
    .bind(ticket_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((state, level, current_hash, branch, pr_ref, head_sha, pushed_head)) = row else {
        return Err(ApprovalError::UnknownTicket);
    };
    let state = State::parse(&state).unwrap_or(State::Failed);
    if state != State::AwaitingApproval {
        return Err(ApprovalError::WrongState(state));
    }
    let level = level
        .and_then(|l| u8::try_from(l).ok())
        .and_then(|l| Level::try_from(l).ok())
        .unwrap_or(Level::L3);
    if !role_allows(&role, level) {
        return Err(ApprovalError::NotAllowed(format!(
            "level {} needs a higher role than {role}",
            u8::from(level)
        )));
    }
    if current_hash.as_deref() != Some(plan_hash) {
        return Err(ApprovalError::StalePlan);
    }
    // A disk cleanup ticket (docs/design/08, part D) has no branch to develop: its approved work is the `gc` job.
    let is_gc = is_gc_ticket(&mut tx, ticket_id).await?;
    let (to, kind) = match decision {
        Decision::Reject => (State::ClosedRejected, None),
        Decision::Approve => {
            // A person approving the exact diff of a pull request that is already open counts as its
            // review; CI is then looked at (or, if it already passed on this head, the merge goes on).
            let on_the_pull_request =
                pr_ref.is_some() && head_sha.is_some() && head_sha == pushed_head;
            let (reviewed, green): (Option<String>, Option<String>) = if on_the_pull_request {
                sqlx::query_as("SELECT head_sha, ci_green_head FROM tickets WHERE id = $1")
                    .bind(ticket_id)
                    .fetch_one(&mut *tx)
                    .await?
            } else {
                (None, None)
            };
            if reviewed.is_some() {
                sqlx::query("UPDATE tickets SET reviewed_head = head_sha WHERE id = $1")
                    .bind(ticket_id)
                    .execute(&mut *tx)
                    .await?;
            }
            let kind = resume_kind(
                branch.as_deref(),
                pr_ref.as_deref(),
                head_sha.as_deref(),
                pushed_head.as_deref(),
                reviewed.as_deref(),
                green.as_deref(),
            );
            (State::Queued, Some(if is_gc { "gc" } else { kind }))
        }
    };
    transition(State::AwaitingApproval, to, Actor::Approver)?;
    sqlx::query("UPDATE tickets SET state = $2, updated_at = now() WHERE id = $1")
        .bind(ticket_id)
        .bind(to.as_str())
        .execute(&mut *tx)
        .await?;
    if is_gc {
        sqlx::query("UPDATE gc_runs SET status = $2, finished_at = CASE WHEN $2 = 'rejected' THEN now() ELSE finished_at END WHERE ticket_id = $1 AND status = 'awaiting'")
            .bind(ticket_id)
            .bind(if decision == Decision::Approve { "approved" } else { "rejected" })
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("INSERT INTO approvals (ticket_id, level, plan_hash, approver, decision, via) VALUES ($1,$2,$3,$4,$5,$6)")
        .bind(ticket_id)
        .bind(i16::from(u8::from(level)))
        .bind(plan_hash)
        .bind(format!("{}:{}", who.channel, who.reference))
        .bind(if decision == Decision::Approve { "approve" } else { "reject" })
        .bind(via)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO audit_events (actor, action, ticket_id, detail) VALUES ($1, $2, $3, $4)")
        .bind(format!("{}:{}", who.channel, who.reference))
        .bind("ticket.decided")
        .bind(ticket_id)
        .bind(json!({"decision": if decision == Decision::Approve {"approve"} else {"reject"}, "via": via, "level": u8::from(level), "plan_hash": plan_hash}))
        .execute(&mut *tx)
        .await?;
    if let Some(kind) = kind {
        sqlx::query("INSERT INTO jobs (ticket_id, kind) VALUES ($1, $2)")
            .bind(ticket_id)
            .bind(kind)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(to)
}

/// Whether a stored cleanup plan belongs to this ticket (see `gc::ops`).
async fn is_gc_ticket(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    ticket_id: i64,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM gc_runs WHERE ticket_id = $1)")
        .bind(ticket_id)
        .fetch_one(&mut **tx)
        .await
}

/// Which job continues the work after an approval or a retry. Work that exists
/// only locally must be pushed first; only a pushed, unchanged head can be merged.
///
/// A head on the pull request that was approved and passed CI goes on to the merge; one that was
/// approved but not yet passed by CI goes to CI; anything else is pushed or developed again.
pub fn resume_kind(
    branch: Option<&str>,
    pr_ref: Option<&str>,
    head: Option<&str>,
    pushed: Option<&str>,
    reviewed: Option<&str>,
    green: Option<&str>,
) -> &'static str {
    let on_pr = head.is_some() && head == pushed;
    match (branch, pr_ref) {
        (_, Some(_)) if on_pr && head == reviewed && head == green => "merge",
        (_, Some(_)) if on_pr && head == reviewed => "ci",
        (Some(_), _) => "pr",
        _ => "develop",
    }
}

/// A person puts a failed ticket back to work (or closes it). Attempt counters
/// start again; the reason of the failure stays on the ticket until work succeeds.
pub async fn retry_or_close(
    pool: &PgPool,
    ticket_id: i64,
    who: &Principal,
    close: bool,
) -> Result<State, ApprovalError> {
    let mut tx = pool.begin().await?;
    let role: Option<String> =
        sqlx::query_scalar("SELECT role FROM principals WHERE channel = $1 AND ref = $2")
            .bind(&who.channel)
            .bind(&who.reference)
            .fetch_optional(&mut *tx)
            .await?;
    if !matches!(role.as_deref(), Some("owner") | Some("team_approver")) {
        return Err(ApprovalError::NotAllowed(
            "you are not registered as an approver".into(),
        ));
    }
    retry_inner(
        tx,
        ticket_id,
        &format!("{}:{}", who.channel, who.reference),
        close,
    )
    .await
}

/// Put a failed ticket back to work on the word of the ticket source itself (a person fixed its pull
/// request and CI is green), with the same effect as a person pressing "Try again".
pub(crate) async fn resume_failed(
    pool: &PgPool,
    ticket_id: i64,
    actor: &str,
) -> Result<State, ApprovalError> {
    let tx = pool.begin().await?;
    retry_inner(tx, ticket_id, actor, false).await
}

/// The work of `retry_or_close` once the caller is known to be allowed: `actor` is what the audit trail names.
async fn retry_inner(
    mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
    ticket_id: i64,
    actor: &str,
    close: bool,
) -> Result<State, ApprovalError> {
    let row: Option<TicketRow> = sqlx::query_as("SELECT state, level, plan_hash, branch, pr_ref, head_sha, pushed_head FROM tickets WHERE id = $1 FOR UPDATE")
        .bind(ticket_id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some((state, _level, _hash, branch, pr_ref, head, pushed)) = row else {
        return Err(ApprovalError::UnknownTicket);
    };
    let state = State::parse(&state).unwrap_or(State::Failed);
    if state != State::Failed {
        return Err(ApprovalError::WrongState(state));
    }
    let to = if close {
        State::ClosedRejected
    } else {
        State::Queued
    };
    transition(State::Failed, to, Actor::Approver)?;
    sqlx::query("UPDATE tickets SET state = $2, ci_runs = 0, dev_attempts = 0, tokens_base = tokens_used, updated_at = now() WHERE id = $1")
        .bind(ticket_id)
        .bind(to.as_str())
        .execute(&mut *tx)
        .await?;
    let mut detail = json!({});
    if !close {
        // The repository's target branch or branch name pattern changed since this work started:
        // the old branch cannot become right, so the work starts again from the new base. The
        // old pull request is closed once the new one exists (see steps/pr.rs).
        let (base, issue, profile, facts): (Option<String>, String, serde_json::Value, serde_json::Value) = sqlx::query_as(
            "SELECT t.base_branch, t.external_ref, s.agent_profile, s.facts FROM tickets t JOIN services s ON s.id = t.service_id WHERE t.id = $1",
        )
        .bind(ticket_id)
        .fetch_one(&mut *tx)
        .await?;
        let start_over = branch.as_deref().is_some_and(|b| {
            crate::branch::outdated(&profile, &facts, ticket_id, &issue, b, base.as_deref())
        });
        let is_gc = is_gc_ticket(&mut tx, ticket_id).await?;
        let kind = if is_gc {
            "gc"
        } else if start_over {
            sqlx::query(
                "UPDATE tickets SET superseded_pr = COALESCE(pr_ref, superseded_pr), pr_ref = NULL, branch = NULL, base_branch = NULL,
                 head_sha = NULL, pushed_head = NULL, reviewed_head = NULL WHERE id = $1",
            )
            .bind(ticket_id)
            .execute(&mut *tx)
            .await?;
            detail = json!({"started_over": true, "was_branch": branch, "was_base": base, "was_pr": pr_ref});
            "develop"
        } else {
            // A retry never skips the review: only a head a reviewer approved may go straight to merge.
            let (reviewed, green): (Option<String>, Option<String>) =
                sqlx::query_as("SELECT reviewed_head, ci_green_head FROM tickets WHERE id = $1")
                    .bind(ticket_id)
                    .fetch_one(&mut *tx)
                    .await?;
            resume_kind(
                branch.as_deref(),
                pr_ref.as_deref(),
                head.as_deref(),
                pushed.as_deref(),
                reviewed.as_deref(),
                green.as_deref(),
            )
        };
        sqlx::query("INSERT INTO jobs (ticket_id, kind) VALUES ($1, $2)")
            .bind(ticket_id)
            .bind(kind)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query(
        "INSERT INTO audit_events (actor, action, ticket_id, detail) VALUES ($1, $2, $3, $4)",
    )
    .bind(actor)
    .bind(if close {
        "ticket.closed_by_person"
    } else {
        "ticket.retried_by_person"
    })
    .bind(ticket_id)
    .bind(detail)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(to)
}

/// A person answers a duplicate proposal: close the ticket as a duplicate, or send it to triage
/// as an ordinary ticket. Only the roles that may approve can do this.
pub async fn resolve_duplicate(
    pool: &PgPool,
    ticket_id: i64,
    who: &Principal,
    confirm: bool,
) -> Result<State, ApprovalError> {
    let mut tx = pool.begin().await?;
    let role: Option<String> =
        sqlx::query_scalar("SELECT role FROM principals WHERE channel = $1 AND ref = $2")
            .bind(&who.channel)
            .bind(&who.reference)
            .fetch_optional(&mut *tx)
            .await?;
    if !matches!(role.as_deref(), Some("owner") | Some("team_approver")) {
        return Err(ApprovalError::NotAllowed(
            "you are not registered as an approver".into(),
        ));
    }
    let state: Option<String> =
        sqlx::query_scalar("SELECT state FROM tickets WHERE id = $1 FOR UPDATE")
            .bind(ticket_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(state) = state else {
        return Err(ApprovalError::UnknownTicket);
    };
    let state = State::parse(&state).unwrap_or(State::Failed);
    if state != State::DuplicateProposed {
        return Err(ApprovalError::WrongState(state));
    }
    let to = if confirm {
        State::ClosedDuplicate
    } else {
        State::New
    };
    transition(State::DuplicateProposed, to, Actor::Approver)?;
    sqlx::query("UPDATE tickets SET state = $2, updated_at = now() WHERE id = $1")
        .bind(ticket_id)
        .bind(to.as_str())
        .execute(&mut *tx)
        .await?;
    if !confirm {
        sqlx::query("INSERT INTO jobs (ticket_id, kind) VALUES ($1, 'triage')")
            .bind(ticket_id)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query(
        "INSERT INTO audit_events (actor, action, ticket_id, detail) VALUES ($1, $2, $3, '{}')",
    )
    .bind(format!("{}:{}", who.channel, who.reference))
    .bind(if confirm {
        "ticket.duplicate_confirmed"
    } else {
        "ticket.duplicate_rejected"
    })
    .bind(ticket_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(to)
}
