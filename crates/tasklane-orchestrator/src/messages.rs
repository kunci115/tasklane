//! Messages to the agent on a ticket. A person with approval rights writes one; the next run on the
//! ticket is given it as a team message. A run that is going on can be stopped so that the work starts
//! again at once with the message (the plug-in ends the run; the job goes back to the queue and no
//! attempt is used up).

use serde_json::{json, Value};

use crate::{Error, Orchestrator, MARKER};

pub const MAX_CHARS: usize = 10_000;

impl Orchestrator {
    /// Record a message. `author` is `channel:ref`.
    pub async fn add_message(
        &self,
        ticket_id: i64,
        author: &str,
        body: &str,
    ) -> Result<i64, Error> {
        let body = body.trim();
        let n = body.chars().count();
        if n == 0 || n > MAX_CHARS {
            return Err(Error::Fatal(format!(
                "a message needs 1 to {MAX_CHARS} characters"
            )));
        }
        Ok(sqlx::query_scalar(
            "INSERT INTO ticket_messages (ticket_id, author, body) VALUES ($1, $2, $3) RETURNING id",
        )
        .bind(ticket_id)
        .bind(author)
        .bind(body)
        .fetch_one(&self.pool)
        .await?)
    }

    /// The messages not yet given to a run, oldest first: the engine's `messages` and their ids.
    pub(crate) async fn pending_messages(&self, ticket_id: i64) -> (Vec<Value>, Vec<i64>) {
        let rows: Vec<(i64, String, String)> = sqlx::query_as(
            "SELECT id, author, body FROM ticket_messages WHERE ticket_id = $1 AND delivered_at IS NULL ORDER BY id LIMIT 10",
        )
        .bind(ticket_id)
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default();
        let ids = rows.iter().map(|r| r.0).collect();
        let msgs = rows
            .into_iter()
            .map(|(_, from, body)| json!({"from": from, "body": body}))
            .collect();
        (msgs, ids)
    }

    /// Everything people told the agent on this ticket, given or not, oldest first. The reviewer
    /// reads these: a decision made after the issue was written (and already given to the developer)
    /// must not be judged against the original text.
    pub(crate) async fn all_messages(&self, ticket_id: i64) -> Vec<Value> {
        let mut rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT author, body FROM ticket_messages WHERE ticket_id = $1 ORDER BY id DESC LIMIT 20",
        )
        .bind(ticket_id)
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default();
        rows.reverse();
        rows.into_iter()
            .map(|(from, body)| json!({"from": from, "body": body}))
            .collect()
    }

    pub(crate) async fn mark_messages_delivered(&self, ids: &[i64]) {
        if ids.is_empty() {
            return;
        }
        let _ = sqlx::query("UPDATE ticket_messages SET delivered_at = now() WHERE id = ANY($1)")
            .bind(ids)
            .execute(&self.pool)
            .await;
    }

    /// Stop the run going on for this ticket, if any. The plug-in is asked by a one-shot helper of the
    /// same program (the engine itself is busy with the run). Returns whether a run was found.
    pub async fn stop_running(&self, ticket_id: i64) -> bool {
        self.stop_run_key(format!("t{ticket_id}")).await
    }

    /// Stop the run registered under `key` (`t<ticket>` for a ticket, `c<conversation>` for an answer in the
    /// console). Cost: one short-lived helper process, O(1) in the work of the run.
    pub(crate) async fn stop_run_key(&self, key: String) -> bool {
        if cancel_on(self.engine.spec(), key.clone()).await {
            return true;
        }
        // the run may be a review on the reviewer's own engine
        match &self.reviewer_engine {
            Some(r) => cancel_on(r.spec(), key).await,
            None => false,
        }
    }

    /// Answer the question a ticket is waiting on from the console: the answer is kept as a message to
    /// the agent, shown on the issue, and the ticket goes back to triage. Returns false when the ticket
    /// was not waiting for the reporter any more.
    pub async fn answer_question(
        &self,
        ticket_id: i64,
        author: &str,
        answer: &str,
    ) -> Result<bool, Error> {
        use tasklane_core::state::{transition, Actor, State};
        let waiting: Option<(String, String)> = sqlx::query_as(
            "SELECT s.external_id, t.external_ref FROM tickets t JOIN services s ON s.id = t.service_id WHERE t.id = $1 AND t.state = 'needs_info'",
        )
        .bind(ticket_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some((service, reference)) = waiting else {
            return Ok(false);
        };
        self.add_message(ticket_id, author, answer).await?;
        transition(State::NeedsInfo, State::New, Actor::Approver)
            .map_err(|e| Error::Fatal(e.to_string()))?;
        let mut tx = self.pool.begin().await?;
        let r = sqlx::query("UPDATE tickets SET state = 'new', updated_at = now() WHERE id = $1 AND state = 'needs_info'")
            .bind(ticket_id)
            .execute(&mut *tx)
            .await?;
        if r.rows_affected() != 1 {
            return Ok(false);
        }
        sqlx::query("INSERT INTO jobs (ticket_id, kind) VALUES ($1, 'triage')")
            .bind(ticket_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO audit_events (actor, action, ticket_id, detail) VALUES ($1, 'ticket.answered', $2, '{}')")
            .bind(author)
            .bind(ticket_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        let body = format!(
            "{MARKER}\nAnswer from the team console:\n\n{}",
            answer.trim()
        );
        let _ = self
            .source
            .call(
                "comment",
                json!({"service": service, "ref": reference, "body": body}),
                self.cfg.call_timeout,
            )
            .await;
        Ok(true)
    }
}

/// Ask one engine's helper process to stop the run registered under `key`.
async fn cancel_on(spec: crate::host::PluginSpec, key: String) -> bool {
    let out = tokio::task::spawn_blocking(move || {
        std::process::Command::new(&spec.program)
            .args(&spec.args)
            .arg("--cancel")
            .arg(&key)
            .env_clear()
            .envs(spec.env.iter().map(|(k, v)| (k, v)))
            .output()
    })
    .await;
    match out {
        Ok(Ok(o)) => String::from_utf8_lossy(&o.stdout).contains("\"cancelled\": true"),
        _ => false,
    }
}
