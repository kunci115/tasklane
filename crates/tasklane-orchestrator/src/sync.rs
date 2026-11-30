//! The sync job: keeps the service registry and the ticket table in step with
//! the ticket source. Webhooks are the fast path; this polling is the backstop.

use std::sync::Arc;

use serde_json::{json, Value};
use tasklane_core::{transition, Actor, State};

use crate::ctx::MARKER;
use crate::{Error, Orchestrator};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub services_seen: usize,
    pub tickets_created: usize,
    pub tickets_resumed: usize,
}

impl Orchestrator {
    /// One pass: refresh the registry, then pick up new and updated tickets.
    pub async fn sync_once(&self) -> Result<SyncReport, Error> {
        let mut report = SyncReport::default();
        let r = self
            .source
            .call("list_services", json!({}), self.cfg.call_timeout)
            .await?;
        let services = r
            .get("services")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for s in &services {
            let Some(id) = s.get("external_id").and_then(Value::as_str) else {
                continue;
            };
            let archived = s.get("archived").and_then(Value::as_bool).unwrap_or(false);
            let facts = json!({
                "default_branch": s.get("default_branch").cloned().unwrap_or(json!("main")),
                "private": s.get("private").cloned().unwrap_or(json!(true)),
            });
            // New repos start in `triage` (read and plan, never change) unless archived.
            let inserted: Option<(i64,)> = sqlx::query_as(
                "INSERT INTO services (kind, source, external_id, mode, facts, archived)
                 VALUES ('repo', $1, $2, $3, $4, $5)
                 ON CONFLICT (source, external_id) DO NOTHING RETURNING id",
            )
            .bind(&self.cfg.source_name)
            .bind(id)
            .bind(if archived { "watch" } else { "triage" })
            .bind(&facts)
            .bind(archived)
            .fetch_optional(&self.pool)
            .await?;
            if inserted.is_some() && !archived {
                // Facts that need a look at the repo: best effort, never blocks the sync.
                match self
                    .source
                    .call(
                        "detect_facts",
                        json!({"service": id}),
                        self.cfg.call_timeout,
                    )
                    .await
                {
                    Ok(f) => {
                        sqlx::query("UPDATE services SET facts = facts || $2 WHERE source = $1 AND external_id = $3")
                            .bind(&self.cfg.source_name)
                            .bind(&f)
                            .bind(id)
                            .execute(&self.pool)
                            .await?;
                    }
                    Err(e) => eprintln!("sync: detect_facts for {id}: {e}"),
                }
            } else {
                sqlx::query("UPDATE services SET archived = $3, facts = facts || $4 WHERE source = $1 AND external_id = $2")
                    .bind(&self.cfg.source_name)
                    .bind(id)
                    .bind(archived)
                    .bind(&facts)
                    .execute(&self.pool)
                    .await?;
            }
            report.services_seen += 1;
        }
        // A repository the source no longer lists (the account or App was switched, access
        // was removed) must not stay on the board. Archived, not deleted: history stays.
        let listed: Vec<&str> = services
            .iter()
            .filter_map(|s| s.get("external_id").and_then(Value::as_str))
            .collect();
        sqlx::query(
            "UPDATE services SET archived = true
             WHERE source = $1 AND NOT archived AND NOT (external_id = ANY($2))",
        )
        .bind(&self.cfg.source_name)
        .bind(&listed)
        .execute(&self.pool)
        .await?;

        let cursor: Option<String> =
            sqlx::query_scalar("SELECT value FROM sync_state WHERE key = 'changes_cursor'")
                .fetch_optional(&self.pool)
                .await?;
        let r = self
            .source
            .call(
                "list_changes",
                json!({"cursor": cursor}),
                self.cfg.call_timeout,
            )
            .await?;
        let items = r
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut deferred = false;
        for it in &items {
            if it.get("kind").and_then(Value::as_str) != Some("issue") {
                continue;
            }
            let (Some(service), Some(reference)) = (
                it.get("service").and_then(Value::as_str),
                it.get("ref").and_then(Value::as_str),
            ) else {
                continue;
            };
            match self.note_issue(service, reference).await? {
                Noted::Created => report.tickets_created += 1,
                Noted::Resumed => report.tickets_resumed += 1,
                Noted::Deferred => deferred = true,
                Noted::Nothing => {}
            }
        }
        self.fill_missing_titles().await;
        self.settle_closed_issues().await;
        self.settle_leftovers().await;
        self.settle_failed().await;
        self.settle_merged().await;
        self.settle_release().await;
        // Advance the cursor only after every item was handled (not while some were held back).
        if deferred {
            return Ok(report);
        }
        if let Some(c) = r.get("cursor").and_then(Value::as_str) {
            sqlx::query("INSERT INTO sync_state (key, value) VALUES ('changes_cursor', $1) ON CONFLICT (key) DO UPDATE SET value = $1, updated_at = now()")
                .bind(c)
                .execute(&self.pool)
                .await?;
        }
        Ok(report)
    }

    /// A person closed the issue on the ticket source, so its ticket must not stay open here: it ends as
    /// "closed by a person" (or as done, when its change was already merged), its waiting jobs are dropped
    /// and whatever it blocked is released. Looked at a few tickets per pass, each at most every five
    /// minutes; a ticket with a job running is left until that job ends. Best effort: a source that
    /// cannot answer is skipped and asked again later.
    async fn settle_closed_issues(&self) {
        let rows: Vec<(i64, String, String)> = sqlx::query_as(
            "SELECT t.id, s.external_id, t.external_ref
             FROM tickets t JOIN services s ON s.id = t.service_id
             WHERE s.source = $1 AND NOT s.archived
               AND t.state NOT IN ('stopped', 'closed_stale', 'closed_duplicate', 'closed_rejected', 'closed_done')
               AND (t.issue_checked_at IS NULL OR t.issue_checked_at < now() - interval '5 minutes')
               AND NOT EXISTS (SELECT 1 FROM jobs j WHERE j.ticket_id = t.id AND j.status = 'running')
             ORDER BY t.issue_checked_at NULLS FIRST, t.id LIMIT 20",
        )
        .bind(&self.cfg.source_name)
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default();
        for (id, service, reference) in rows {
            let _ = sqlx::query("UPDATE tickets SET issue_checked_at = now() WHERE id = $1")
                .bind(id)
                .execute(&self.pool)
                .await;
            let item = match self
                .source
                .call(
                    "get_item",
                    json!({"service": service, "ref": reference}),
                    self.cfg.call_timeout,
                )
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("settle: {service}#{reference}: {e}");
                    continue;
                }
            };
            if item.get("is_pull_request").and_then(Value::as_bool) == Some(true)
                || item.get("state").and_then(Value::as_str) != Some("closed")
            {
                continue;
            }
            if let Err(e) = self.close_with_issue(id).await {
                eprintln!("settle: closing ticket {service}#{reference}: {e}");
            }
        }
    }

    /// A ticket that ended leaves its pull request and branch on the ticket source. Ten minutes after it ended
    /// (time to change one's mind) they are taken away, once: the pull request is closed when it is still open,
    /// the branch removed. Only what tasklane made, and only while nobody pushed to it since: the source
    /// refuses anything else, and a ticket with no recorded head is left alone. A few per pass; a failure
    /// is tried again in a quarter of an hour, three times at most.
    async fn settle_leftovers(&self) {
        if !self.cfg.cleanup_ended {
            return;
        }
        let rows: Vec<Leftover> = sqlx::query_as(
            "SELECT t.id, t.pr_ref, t.pushed_head, t.cleanup_tries, t.person_pushed
             FROM tickets t JOIN services s ON s.id = t.service_id
             WHERE s.source = $1 AND NOT s.archived
               AND t.state IN ('closed_done', 'closed_rejected', 'closed_stale', 'closed_duplicate')
               AND t.cleaned_at IS NULL
               AND t.updated_at < now() - interval '10 minutes'
               AND (t.cleanup_tried_at IS NULL OR t.cleanup_tried_at < now() - interval '15 minutes')
             ORDER BY t.cleanup_tried_at NULLS FIRST, t.id LIMIT 10",
        )
        .bind(&self.cfg.source_name)
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default();
        for Leftover {
            id,
            pr_ref: pr,
            pushed_head: head,
            cleanup_tries: tries,
            person_pushed,
        } in rows
        {
            let _ = sqlx::query(
                "UPDATE tickets SET cleanup_tried_at = now(), cleanup_tries = cleanup_tries + 1 WHERE id = $1",
            )
            .bind(id)
            .execute(&self.pool)
            .await;
            let detail = match (pr, head) {
                (None, _) => Ok(json!({"left": "no pull request"})),
                (Some(_), _) if person_pushed => {
                    Ok(json!({"left": "a person pushed to the branch, so their work stays"}))
                }
                (Some(_), None) => Ok(
                    json!({"left": "no recorded head, so nothing is known about who changed it"}),
                ),
                (Some(pr), Some(head)) => self.finish_pr(id, &pr, &head).await,
            };
            let detail = match detail {
                Ok(d) => d,
                Err(e) if tries + 1 >= 3 => json!({"gave_up": e.to_string()}),
                Err(e) => {
                    eprintln!("cleanup: ticket {id}: {e}");
                    continue;
                }
            };
            let _ = sqlx::query("UPDATE tickets SET cleaned_at = now() WHERE id = $1")
                .bind(id)
                .execute(&self.pool)
                .await;
            let _ = sqlx::query("INSERT INTO audit_events (actor, action, ticket_id, detail) VALUES ('sync', 'ticket.cleaned', $1, $2)")
                .bind(id)
                .bind(detail)
                .execute(&self.pool)
                .await;
        }
    }

    async fn finish_pr(&self, id: i64, pr: &str, head: &str) -> Result<Value, Error> {
        let t = self.load_ticket(id).await?;
        let token = self
            .run_token(&t, &["contents:write", "pull_requests:write"])
            .await?;
        let note = format!(
            "Closed: the issue #{} ended, so this pull request is no longer needed.\n\n{}",
            t.external_ref,
            crate::MARKER
        );
        self.source
            .call(
                "finish_pr",
                json!({"service": t.service, "pr": pr, "expect_head": head, "comment": note, "token": token}),
                self.cfg.call_timeout,
            )
            .await
            .map_err(Error::from)
    }

    /// A failed ticket waits for a person, but the person may already have acted on its pull request. Looked
    /// at a few at a time, each at most every five minutes:
    /// * the pull request was merged by hand: the ticket is done;
    /// * a person pushed a fix (the head is no longer the one tasklane pushed), the checks of that head are
    ///   all green, and the ticket failed on CI or on the developer's attempt to fix it: the ticket goes back
    ///   to work as if "Try again" had been pressed. The reviewer still looks at the new commit and CI still
    ///   has to pass before anything is merged. Failures of any other kind (a refused merge, a reviewer who
    ///   will not budge, a spent budget) wait for a person as before.
    async fn settle_failed(&self) {
        if !self.cfg.watch_failed {
            return;
        }
        let rows: Vec<FailedTicket> = sqlx::query_as(
            "SELECT t.id, s.external_id AS service, t.pr_ref, t.pushed_head, t.last_error
             FROM tickets t JOIN services s ON s.id = t.service_id
             WHERE s.source = $1 AND NOT s.archived AND t.state = 'failed' AND t.pr_ref IS NOT NULL
               AND (t.watch_checked_at IS NULL OR t.watch_checked_at < now() - interval '5 minutes')
             ORDER BY t.watch_checked_at NULLS FIRST, t.id LIMIT 10",
        )
        .bind(&self.cfg.source_name)
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default();
        for FailedTicket {
            id,
            service,
            pr_ref: pr,
            pushed_head: pushed,
            last_error,
        } in rows
        {
            let _ = sqlx::query("UPDATE tickets SET watch_checked_at = now() WHERE id = $1")
                .bind(id)
                .execute(&self.pool)
                .await;
            let call = self.cfg.call_timeout;
            let Ok(pull) = self
                .source
                .call("get_pull", json!({"service": service, "pr": pr}), call)
                .await
            else {
                continue;
            };
            if pull.get("merged").and_then(Value::as_bool) == Some(true) {
                self.close_merged_by_hand(id).await;
                continue;
            }
            let head = pull.get("head_sha").and_then(Value::as_str).unwrap_or("");
            if pull.get("state").and_then(Value::as_str) != Some("open")
                || head.is_empty()
                || pushed.as_deref() == Some(head)
                || !is_ci_failure(last_error.as_deref().unwrap_or(""))
            {
                continue;
            }
            let Ok(checks) = self
                .source
                .call("get_checks", json!({"service": service, "pr": pr}), call)
                .await
            else {
                continue;
            };
            let no_checks = checks
                .get("checks")
                .and_then(Value::as_array)
                .is_none_or(|a| a.is_empty());
            if checks.get("state").and_then(Value::as_str) != Some("success")
                || checks.get("head_sha").and_then(Value::as_str) != Some(head)
                || (no_checks && !self.cfg.allow_no_checks)
            {
                continue;
            }
            let _ = sqlx::query("UPDATE tickets SET person_pushed = true WHERE id = $1")
                .bind(id)
                .execute(&self.pool)
                .await;
            match crate::approval::resume_failed(&self.pool, id, "sync:fix-pushed").await {
                Ok(_) => {
                    eprintln!("watch: ticket {id}: a person's fix on {pr} is green; back to work");
                    if let Ok(t) = self.load_ticket(id).await {
                        self.say(&t, "A person fixed the pull request and its checks are green. Back to work: the reviewer looks at the new commit first, then CI is checked again.").await;
                    }
                }
                Err(e) => eprintln!("watch: ticket {id}: {e}"),
            }
        }
    }

    /// A failed ticket whose pull request a person merged: the work is done.
    async fn close_merged_by_hand(&self, id: i64) {
        let Ok(mut tx) = self.pool.begin().await else {
            return;
        };
        let moved = sqlx::query(
            "UPDATE tickets SET state = 'closed_done', updated_at = now() WHERE id = $1 AND state = 'failed'",
        )
        .bind(id)
        .execute(&mut *tx)
        .await;
        if !matches!(moved, Ok(r) if r.rows_affected() == 1) {
            return;
        }
        let _ = sqlx::query("UPDATE jobs SET status = 'done', lease_owner = NULL, lease_until = NULL WHERE ticket_id = $1 AND status = 'queued'")
            .bind(id)
            .execute(&mut *tx)
            .await;
        let _ = sqlx::query("INSERT INTO audit_events (actor, action, ticket_id, detail) VALUES ('sync', 'ticket.closed_done', $1, $2)")
            .bind(id)
            .bind(json!({"why": "its pull request was merged by a person"}))
            .execute(&mut *tx)
            .await;
        let _ = tx.commit().await;
    }

    /// End one live ticket because its issue was closed on the ticket source.
    async fn close_with_issue(&self, id: i64) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        let row: Option<(String,)> = sqlx::query_as(
            "SELECT state FROM tickets t WHERE id = $1
               AND NOT EXISTS (SELECT 1 FROM jobs j WHERE j.ticket_id = t.id AND j.status = 'running')
             FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((state,)) = row else {
            return Ok(());
        };
        let from = State::parse(&state).unwrap_or(State::Failed);
        let (to, action) = if from == State::Merged {
            (State::ClosedDone, "ticket.closed_done")
        } else {
            (State::ClosedRejected, "ticket.closed_by_person")
        };
        if transition(from, to, Actor::Approver).is_err() {
            return Ok(());
        }
        sqlx::query("UPDATE tickets SET state = $2, updated_at = now() WHERE id = $1")
            .bind(id)
            .bind(to.as_str())
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE jobs SET status = 'done', lease_owner = NULL, lease_until = NULL WHERE ticket_id = $1 AND status = 'queued'")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO audit_events (actor, action, ticket_id, detail) VALUES ('sync', $2, $1, $3)")
            .bind(id)
            .bind(action)
            .bind(json!({"why": "the issue was closed on the ticket source", "was": from.as_str()}))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// A ticket whose pull request was merged is done when the change is in the default branch:
    /// then its issue is closed with a note. A change merged into another branch (dev) waits there
    /// until a person promotes it. Best effort, a few per pass; a source that cannot answer is skipped.
    async fn settle_merged(&self) {
        let rows: Vec<(i64, String, String, Option<String>, String, String)> = sqlx::query_as(
            "SELECT t.id, s.external_id, t.external_ref, t.pr_ref,
                    a.detail->>'merge_sha', a.detail->>'closes_on'
             FROM tickets t JOIN services s ON s.id = t.service_id
             JOIN LATERAL (SELECT detail FROM audit_events WHERE ticket_id = t.id AND action = 'ticket.merged'
                           ORDER BY id DESC LIMIT 1) a ON true
             WHERE t.state = 'merged' AND s.source = $1 AND NOT s.archived AND t.remaining IS NULL
               AND coalesce(a.detail->>'merge_sha', '') <> '' AND coalesce(a.detail->>'closes_on', '') <> ''
             ORDER BY t.settle_checked_at NULLS FIRST, t.updated_at LIMIT 20",
        )
        .bind(&self.cfg.source_name)
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default();
        for (id, service, reference, pr, sha, branch) in rows {
            let call = self.cfg.call_timeout;
            // whatever the answer, the others get their turn before this one is asked again
            let _ = sqlx::query("UPDATE tickets SET settle_checked_at = now() WHERE id = $1")
                .bind(id)
                .execute(&self.pool)
                .await;
            let there = match self
                .source
                .call(
                    "in_branch",
                    json!({"service": service, "sha": sha, "branch": branch}),
                    call,
                )
                .await
            {
                Ok(v) => v.get("in_branch").and_then(Value::as_bool) == Some(true),
                Err(e) => {
                    eprintln!("settle: {service}#{reference}: {e}");
                    continue;
                }
            };
            if !there {
                continue;
            }
            let said = format!(
                "Closed: the change{} is now in `{branch}`.",
                pr.map(|p| format!(" (pull request {p})"))
                    .unwrap_or_default()
            );
            if let Err(e) = self
                .source
                .call(
                    "close_item",
                    json!({"service": service, "ref": reference}),
                    call,
                )
                .await
            {
                eprintln!("settle: closing {service}#{reference}: {e}");
                continue;
            }
            let _ = self
                .source
                .call(
                    "comment",
                    json!({"service": service, "ref": reference, "body": said}),
                    call,
                )
                .await;
            if transition(State::Merged, State::ClosedDone, Actor::Runner).is_ok() {
                let _ = sqlx::query("UPDATE tickets SET state = 'closed_done', updated_at = now() WHERE id = $1 AND state = 'merged'")
                    .bind(id)
                    .execute(&self.pool)
                    .await;
                let _ = sqlx::query("INSERT INTO audit_events (actor, action, ticket_id, detail) VALUES ('sync', 'ticket.closed_done', $1, $2)")
                    .bind(id)
                    .bind(json!({"in": branch}))
                    .execute(&self.pool)
                    .await;
            }
        }
    }

    /// Look for the release tag (v1.2.3) that holds a merged change, so the ticket can say whether it
    /// was released. A few per pass, each at most every ten minutes, for changes merged in the last
    /// 90 days; a source without the `release_of` operation is simply not asked again.
    async fn settle_release(&self) {
        let rows: Vec<(i64, String, String)> = sqlx::query_as(
            "SELECT t.id, s.external_id, a.detail->>'merge_sha'
             FROM tickets t JOIN services s ON s.id = t.service_id
             JOIN LATERAL (SELECT detail FROM audit_events WHERE ticket_id = t.id AND action = 'ticket.merged'
                           ORDER BY id DESC LIMIT 1) a ON true
             WHERE t.state IN ('merged', 'closed_done') AND s.source = $1 AND NOT s.archived
               AND t.released_in IS NULL AND coalesce(a.detail->>'merge_sha', '') <> ''
               AND t.updated_at > now() - interval '90 days'
               AND (t.release_checked_at IS NULL OR t.release_checked_at < now() - interval '10 minutes')
             ORDER BY t.release_checked_at NULLS FIRST LIMIT 10",
        )
        .bind(&self.cfg.source_name)
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default();
        for (id, service, sha) in rows {
            let answer = self
                .source
                .call(
                    "release_of",
                    json!({"service": service, "sha": sha}),
                    self.cfg.call_timeout,
                )
                .await;
            let tag = answer
                .ok()
                .and_then(|v| v.get("tag").and_then(Value::as_str).map(str::to_string));
            let _ = sqlx::query(
                "UPDATE tickets SET release_checked_at = now(), released_in = $2 WHERE id = $1",
            )
            .bind(id)
            .bind(tag)
            .execute(&self.pool)
            .await;
        }
    }

    /// A person says a ticket that stopped with "nothing to change" is done: close its issue and the ticket.
    pub async fn close_issue_done(&self, ticket_id: i64) -> Result<(), Error> {
        let t = self.load_ticket(ticket_id).await?;
        if t.state == State::Merged {
            return self.finish_merged(&t).await;
        }
        let nothing = t
            .last_error
            .as_deref()
            .is_some_and(|e| e.starts_with(crate::NOTHING_TO_CHANGE));
        if t.state != State::Failed || !nothing {
            return Err(Error::Fatal(
                "only a ticket that stopped with nothing to change can be closed as done".into(),
            ));
        }
        transition(State::Failed, State::ClosedDone, Actor::Approver)?;
        let call = self.cfg.call_timeout;
        self.source
            .call(
                "close_item",
                json!({"service": t.service, "ref": t.external_ref}),
                call,
            )
            .await?;
        sqlx::query("UPDATE tickets SET state = 'closed_done', updated_at = now() WHERE id = $1 AND state = 'failed'")
            .bind(ticket_id)
            .execute(&self.pool)
            .await?;
        let _ = sqlx::query("INSERT INTO audit_events (actor, action, ticket_id, detail) VALUES ('console:admin', 'ticket.closed_done', $1, $2)")
            .bind(ticket_id)
            .bind(json!({"why": "nothing to change"}))
            .execute(&self.pool)
            .await;
        self.say(
            &t,
            "Closed by a person: the repository already has this work.",
        )
        .await;
        Ok(())
    }

    /// A merged ticket whose developer left something for a person: the person says it is done, so the issue
    /// is closed and the ticket is finished. (Closing the issue on the ticket source has the same effect.)
    async fn finish_merged(&self, t: &crate::ctx::Ticket) -> Result<(), Error> {
        let left: Option<String> =
            sqlx::query_scalar("SELECT remaining FROM tickets WHERE id = $1")
                .bind(t.id)
                .fetch_one(&self.pool)
                .await?;
        if left.is_none() {
            return Err(Error::Fatal(
                "this ticket left nothing for a person; it closes by itself once its change is in the default branch".into(),
            ));
        }
        transition(State::Merged, State::ClosedDone, Actor::Approver)?;
        self.source
            .call(
                "close_item",
                json!({"service": t.service, "ref": t.external_ref}),
                self.cfg.call_timeout,
            )
            .await?;
        sqlx::query("UPDATE tickets SET state = 'closed_done', updated_at = now() WHERE id = $1 AND state = 'merged'")
            .bind(t.id)
            .execute(&self.pool)
            .await?;
        let _ = sqlx::query("INSERT INTO audit_events (actor, action, ticket_id, detail) VALUES ('console:admin', 'ticket.closed_done', $1, $2)")
            .bind(t.id)
            .bind(json!({"why": "what the developer left for a person was done"}))
            .execute(&self.pool)
            .await;
        self.say(t, "Closed by a person: what was left for a person is done.")
            .await;
        Ok(())
    }

    /// Tickets made before titles were kept (or imported without one) get theirs from the source,
    /// a few per pass.
    async fn fill_missing_titles(&self) {
        let rows: Vec<(i64, String, String)> = sqlx::query_as(
            "SELECT t.id, s.external_id, t.external_ref FROM tickets t JOIN services s ON s.id = t.service_id
             WHERE coalesce(t.title, '') = '' AND s.source = $1 AND NOT s.archived ORDER BY t.id DESC LIMIT 10",
        )
        .bind(&self.cfg.source_name)
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default();
        for (id, service, reference) in rows {
            let Ok(item) = self
                .source
                .call(
                    "get_item",
                    json!({"service": service, "ref": reference}),
                    self.cfg.call_timeout,
                )
                .await
            else {
                continue;
            };
            if let Some(title) = item.get("title").and_then(Value::as_str) {
                let _ = sqlx::query("UPDATE tickets SET title = left($2, 300) WHERE id = $1 AND coalesce(title, '') = ''")
                    .bind(id)
                    .bind(title)
                    .execute(&self.pool)
                    .await;
            }
        }
    }

    /// Run the import in the background (a big repository takes minutes); progress and the result
    /// are kept in `sync_state` under `import_<service id>` for the Repositories page.
    pub async fn start_import(self: &Arc<Self>, service_id: i64) -> Result<(), Error> {
        let key = format!("import_{service_id}");
        let running: Option<String> =
            sqlx::query_scalar("SELECT value FROM sync_state WHERE key = $1")
                .bind(&key)
                .fetch_optional(&self.pool)
                .await?;
        if running
            .and_then(|v| serde_json::from_str::<Value>(&v).ok())
            .is_some_and(|v| {
                v.get("state").and_then(Value::as_str) == Some("running")
                    && v.get("at").and_then(Value::as_i64).unwrap_or(0) > chrono_now() - 1800
            })
        {
            return Ok(());
        }
        self.write_import(&key, json!({"state": "running", "at": chrono_now()}))
            .await;
        let me = self.clone();
        tokio::spawn(async move {
            let result = match me.import_open_issues(service_id).await {
                Ok((created, held, more)) => {
                    json!({"state": "done", "created": created, "held": held, "more": more, "at": chrono_now()})
                }
                Err(e) => {
                    eprintln!("import {service_id}: {e}");
                    json!({"state": "failed", "at": chrono_now()})
                }
            };
            me.write_import(&key, result).await;
        });
        Ok(())
    }

    async fn write_import(&self, key: &str, v: Value) {
        let _ = sqlx::query("INSERT INTO sync_state (key, value) VALUES ($1, $2) ON CONFLICT (key) DO UPDATE SET value = $2, updated_at = now()")
            .bind(key)
            .bind(v.to_string())
            .execute(&self.pool)
            .await;
    }

    /// A person asked for the issues that were already open to become tickets (the first poll
    /// only sets a baseline, so they were never imported). Returns (created, held back, more on the source).
    pub async fn import_open_issues(&self, service_id: i64) -> Result<(usize, usize, bool), Error> {
        let ext = self.external_id(service_id).await?;
        let r = self
            .source
            .call(
                "list_open_issues",
                json!({"service": ext}),
                self.cfg.call_timeout,
            )
            .await?;
        let refs: Vec<String> = r
            .get("refs")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let more = r.get("more").and_then(Value::as_bool) == Some(true);
        let (mut created, mut held) = (0, 0);
        for reference in &refs {
            match self.note_issue(&ext, reference).await? {
                Noted::Created => created += 1,
                Noted::Deferred => held += 1,
                _ => {}
            }
        }
        let _ = sqlx::query("INSERT INTO audit_events (actor, action, detail) VALUES ('console:admin', 'service.import', $1)")
            .bind(json!({"service_id": service_id, "created": created, "held_back": held}))
            .execute(&self.pool)
            .await;
        Ok((created, held, more))
    }

    /// An issue exists or changed on the source. Create its ticket the first
    /// time; resume it if it was waiting for the reporter and a person answered.
    pub async fn note_issue(&self, service: &str, reference: &str) -> Result<Noted, Error> {
        let svc: Option<(i64, String, bool)> = sqlx::query_as(
            "SELECT id, CASE WHEN overrides->>'mode_cap' = 'watch' THEN 'watch' ELSE mode END, archived FROM services WHERE source = $1 AND external_id = $2",
        )
        .bind(&self.cfg.source_name)
        .bind(service)
        .fetch_optional(&self.pool)
        .await?;
        let Some((service_id, mode, archived)) = svc else {
            return Ok(Noted::Nothing);
        };
        if archived || mode == "watch" {
            return Ok(Noted::Nothing);
        }
        // Another install owns this repository: leave its issues alone.
        if let crate::Owner::Foreign(who) = self.ensure_owner(service_id, service).await? {
            eprintln!("sync: {service} is handled by {who}; skipping issue {reference}");
            return Ok(Noted::Nothing);
        }
        let known: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM tickets WHERE service_id = $1 AND external_ref = $2",
        )
        .bind(service_id)
        .bind(reference)
        .fetch_optional(&self.pool)
        .await?;
        let mut title: Option<String> = None;
        if known.is_none() {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM jobs WHERE kind = 'triage' AND status = 'queued'",
            )
            .fetch_one(&self.pool)
            .await?;
            if waiting >= self.cfg.max_pending_triage {
                return Ok(Noted::Deferred);
            }
            // Only open issues become tickets: not pull requests (events for them look like issues), not closed ones.
            let item = self
                .source
                .call(
                    "get_item",
                    json!({"service": service, "ref": reference}),
                    self.cfg.call_timeout,
                )
                .await?;
            if item.get("is_pull_request").and_then(Value::as_bool) == Some(true)
                || item.get("state").and_then(Value::as_str) == Some("closed")
            {
                return Ok(Noted::Nothing);
            }
            title = item
                .get("title")
                .and_then(Value::as_str)
                .map(|t| t.chars().take(300).collect());
        }
        let mut tx = self.pool.begin().await?;
        let created: Option<(i64,)> = sqlx::query_as(
            "INSERT INTO tickets (service_id, external_ref, title) VALUES ($1, $2, $3)
             ON CONFLICT (service_id, external_ref) DO NOTHING RETURNING id",
        )
        .bind(service_id)
        .bind(reference)
        .bind(title)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((id,)) = created {
            sqlx::query("INSERT INTO jobs (ticket_id, kind) VALUES ($1, 'triage')")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("INSERT INTO audit_events (actor, action, ticket_id, detail) VALUES ('sync', 'ticket.created', $1, $2)")
                .bind(id)
                .bind(json!({"service": service, "ref": reference}))
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            return Ok(Noted::Created);
        }
        // Existing ticket: only one case matters here.
        let row: Option<(i64, String)> = sqlx::query_as(
            "SELECT id, state FROM tickets WHERE service_id = $1 AND external_ref = $2 FOR UPDATE",
        )
        .bind(service_id)
        .bind(reference)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((id, state)) = row else {
            return Ok(Noted::Nothing);
        };
        if State::parse(&state) != Some(State::NeedsInfo) {
            return Ok(Noted::Nothing);
        }
        drop(tx); // do the slow source call without holding the row lock
        let item = self
            .source
            .call(
                "get_item",
                json!({"service": service, "ref": reference}),
                self.cfg.call_timeout,
            )
            .await?;
        let last = item
            .get("comments")
            .and_then(Value::as_array)
            .and_then(|c| c.last());
        let ours = |c: &Value| {
            c.get("mine").and_then(Value::as_bool) == Some(true)
                || c.get("body")
                    .and_then(Value::as_str)
                    .is_some_and(|b| b.contains(MARKER))
        };
        match last {
            Some(c) if !ours(c) => {}
            _ => return Ok(Noted::Nothing), // our own question is still the last word
        }
        let mut tx = self.pool.begin().await?;
        transition(State::NeedsInfo, State::New, Actor::Reporter)?;
        let r = sqlx::query("UPDATE tickets SET state = 'new', updated_at = now() WHERE id = $1 AND state = 'needs_info'")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        if r.rows_affected() != 1 {
            return Ok(Noted::Nothing);
        }
        sqlx::query("INSERT INTO jobs (ticket_id, kind) VALUES ($1, 'triage')")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO audit_events (actor, action, ticket_id, detail) VALUES ('sync', 'ticket.resumed', $1, '{}')").bind(id).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(Noted::Resumed)
    }
}

/// A failed ticket whose pull request may have been acted on by a person.
#[derive(sqlx::FromRow)]
struct FailedTicket {
    id: i64,
    service: String,
    pr_ref: String,
    pushed_head: Option<String>,
    last_error: Option<String>,
}

/// An ended ticket that may still have something left on the ticket source.
#[derive(sqlx::FromRow)]
struct Leftover {
    id: i64,
    pr_ref: Option<String>,
    pushed_head: Option<String>,
    cleanup_tries: i16,
    person_pushed: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Noted {
    /// Held back because too many triage jobs are waiting; looked at again on a later pass.
    Deferred,
    Created,
    Resumed,
    Nothing,
}

/// A failure a person's fix to the pull request can cure: CI was red, or the developer could not mend it.
fn is_ci_failure(reason: &str) -> bool {
    reason.starts_with("CI failed") || reason.contains("sent back to fix the pull request")
}

fn chrono_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
