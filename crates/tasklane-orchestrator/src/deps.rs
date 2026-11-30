//! Tickets that wait for other tickets.
//!
//! A ticket whose text says "blocked by #12" does not start development until ticket #12 of the
//! same repository is finished. The numbers come from what a person wrote (see
//! `tasklane_core::depends_on`); the model is never asked. A ticket nobody has a ticket for is not
//! waited for, and neither is one that was closed without being done, so nothing waits for ever
//! on something that will not come.

use serde_json::{json, Value};
use tasklane_queue::ClaimedJob;

use crate::ctx::Ticket;
use crate::{Error, Orchestrator, RunResult};

/// How long a blocked ticket waits before looking again.
const RECHECK_SECS: f64 = 120.0;

/// States in which a ticket no longer holds anyone up: it is done, or it will not be done.
const RELEASED: [&str; 5] = [
    "merged",
    "closed_done",
    "closed_duplicate",
    "closed_rejected",
    "closed_stale",
];

fn describe(state: &str) -> &'static str {
    match state {
        "failed" | "stopped" => "stopped and needs a person",
        "awaiting_approval" | "needs_info" | "duplicate_proposed" => "waiting for a person",
        "new" | "triaged" | "queued" => "waiting its turn",
        "merged_open" => "merged, and still open for a person",
        _ => "in progress",
    }
}

impl Orchestrator {
    /// The tickets this one still waits for, as `(issue number, how it stands)`.
    pub(crate) async fn unfinished_dependencies(
        &self,
        t: &Ticket,
    ) -> Result<Vec<(String, &'static str)>, Error> {
        let rows: Vec<(String, String, Value)> = sqlx::query_as(
            "SELECT d.external_ref, CASE WHEN d.state = 'merged' AND d.remaining IS NOT NULL THEN 'merged_open' ELSE d.state END, d.depends_on
               FROM tickets d, tickets me
              WHERE me.id = $1 AND d.service_id = me.service_id AND d.id <> me.id
                AND me.depends_on ? d.external_ref",
        )
        .bind(t.id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .filter(|(_, state, _)| !RELEASED.contains(&state.as_str()))
            // two tickets that wait for each other would wait for ever: neither holds the other up
            .filter(|(_, _, theirs)| {
                !theirs.as_array().is_some_and(|a| {
                    a.iter()
                        .any(|v| v.as_str() == Some(t.external_ref.as_str()))
                })
            })
            .map(|(r, state, _)| (r, describe(&state)))
            .collect())
    }

    /// Hold the job while the ticket waits, and say so once; or clear the note when it no longer waits.
    /// Returns `Some` when the job was put back for later.
    pub(crate) async fn hold_while_blocked(
        &self,
        job: &ClaimedJob,
        t: &Ticket,
    ) -> Result<Option<RunResult>, Error> {
        let waiting = self.unfinished_dependencies(t).await?;
        let before: Value = sqlx::query_scalar("SELECT blocked_by FROM tickets WHERE id = $1")
            .bind(t.id)
            .fetch_one(&self.pool)
            .await?;
        let was_blocked = before.as_array().is_some_and(|a| !a.is_empty());
        if waiting.is_empty() {
            if was_blocked {
                sqlx::query("UPDATE tickets SET blocked_by = '[]' WHERE id = $1")
                    .bind(t.id)
                    .execute(&self.pool)
                    .await?;
                self.audit_now(t.id, "ticket.unblocked", json!({})).await;
            }
            return Ok(None);
        }
        let now: Vec<Value> = waiting
            .iter()
            .map(|(r, how)| json!({"ref": r, "how": how}))
            .collect();
        sqlx::query("UPDATE tickets SET blocked_by = $2 WHERE id = $1")
            .bind(t.id)
            .bind(Value::Array(now.clone()))
            .execute(&self.pool)
            .await?;
        if !was_blocked {
            self.audit_now(t.id, "ticket.blocked", json!({"waiting_for": now}))
                .await;
            let list = waiting
                .iter()
                .map(|(r, how)| format!("#{r} ({how})"))
                .collect::<Vec<_>>()
                .join(", ");
            self.say(
                t,
                &format!(
                    "This waits for {list} before I start. I will start when they are merged."
                ),
            )
            .await;
        }
        self.queue.defer(job, RECHECK_SECS).await?;
        Ok(Some(RunResult::Waiting))
    }

    async fn audit_now(&self, ticket_id: i64, action: &str, detail: Value) {
        let _ = sqlx::query(
            "INSERT INTO audit_events (actor, action, ticket_id, detail) VALUES ('orchestrator', $1, $2, $3)",
        )
        .bind(action)
        .bind(ticket_id)
        .bind(detail)
        .execute(&self.pool)
        .await;
    }
}
