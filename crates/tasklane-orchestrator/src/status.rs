//! The live status comment of a ticket (docs/design/10-quiet-notifications.md).
//!
//! Everyone who watches an issue gets an email for every comment tasklane writes, so a ticket that spoke at each
//! step (pull request opened, CI failed, reviewer's notes) buzzed phones a dozen times. Now one comment per ticket is
//! its status: written once, when tasklane takes the ticket on, then **edited in place** as the ticket moves, and an
//! edit notifies nobody. A new comment is written only when a person is needed or when the work ends: those are the
//! only ones that notify.
//!
//! The text is worked out from the ticket row and its audit events and never kept as text of its own, so a restart
//! or a missed round loses nothing: the next round writes the same comment again.

use serde_json::{json, Value};
use tasklane_core::State;

use crate::steps::sha256_hex;
use crate::{Error, Orchestrator};

/// Events read for one render. Only the newest `SHOWN` lines are drawn; the rest are counted.
const WINDOW: i64 = 60;
/// Lines of history in the comment.
const SHOWN: usize = 12;
const PLAN_CHARS: usize = 500;
const NOTE_CHARS: usize = 240;
/// Tickets written in one round of the sweep.
const ROUND: i64 = 20;

/// `status_ref`, `status_hash`, `plan_text` and `updated_at` (as text, to keep its microseconds) of a ticket.
type StatusRow = (Option<String>, Option<String>, Option<String>, String);

/// What a call to `refresh_status` did on the source.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Wrote {
    Nothing,
    Created,
    Edited,
}

/// What the comment is worked out from, besides the events.
pub(crate) struct Facts {
    pub state: State,
    pub level: Option<u8>,
    pub attempt: i16,
    /// The pull request's number, once there is one.
    pub pr: Option<String>,
    pub base: String,
    pub plan: Option<String>,
}

/// `s` on one line, cut to `n` characters (an ellipsis shows the cut), with every `@` followed by a zero-width space
/// so that text taken from an issue or from a model can never mention, and so notify, a person.
/// Cost: O(n): only the first 3n characters are looked at.
fn plain(s: &str, n: usize) -> String {
    let take = n.saturating_mul(3);
    let head: String = s.chars().take(take).collect();
    let more = s.chars().nth(take).is_some();
    let one = head.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = one.chars().take(n).collect();
    if more || one.chars().count() > n {
        out.push('…');
    }
    out.replace('@', "@\u{200b}")
}

/// One audit event as a sentence for the issue, or `None` for an event a reader of the issue does not need. Why a
/// ticket stopped is not repeated here: the issue may be public and the console has the reason.
/// Cost: O(size of the detail it reads), each note cut to `NOTE_CHARS`.
fn line(action: &str, d: &Value, base: &str) -> Option<String> {
    let num = |k: &str| d.get(k).and_then(Value::as_u64);
    let text = |k: &str| d.get(k).and_then(Value::as_str).unwrap_or_default();
    let names = |k: &str| -> String {
        d.get(k)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default()
    };
    Some(match action {
        "ticket.triaged" => {
            let level = num("level").unwrap_or(0);
            let why = names("reasons");
            match text("to") {
                "needs_info" => "Asked a question before starting.".to_string(),
                "awaiting_approval" => format!(
                    "Triaged as level {level}{}. Waiting for a person to approve.",
                    if why.is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", plain(&why, 120))
                    }
                ),
                _ => format!("Triaged as level {level}."),
            }
        }
        "ticket.resumed" => "The reporter answered; planning again.".to_string(),
        "ticket.decided" => format!(
            "{} by a person (level {}, via {}).",
            if text("decision") == "approve" {
                "Approved"
            } else {
                "Rejected"
            },
            num("level").unwrap_or(0),
            plain(text("via"), 20)
        ),
        "ticket.developing" => {
            let n = num("attempt").unwrap_or(1);
            let of = num("of").map(|m| format!(" of {m}")).unwrap_or_default();
            match d.get("because").and_then(Value::as_str) {
                Some(why) => format!(
                    "Back to the developer (attempt {n}{of}) because {}.",
                    plain(why, 120)
                ),
                None => format!("The developer started (attempt {n}{of})."),
            }
        }
        "ticket.text_changed" => {
            "The ticket text changed after approval; asking again.".to_string()
        }
        "ticket.pr_feedback" => {
            "Read the comments on the pull request; working on the changes asked for.".to_string()
        }
        "ticket.developed" => {
            let files = d.get("files").and_then(Value::as_array).map_or(0, Vec::len);
            format!(
                "Change ready: {files} file{}, {} changed lines{}.",
                if files == 1 { "" } else { "s" },
                num("lines").unwrap_or(0),
                if text("to") == "awaiting_approval" {
                    "; a person must approve it"
                } else {
                    ""
                }
            )
        }
        "ticket.pr_opened" => format!("Pull request #{} opened.", plain(text("pr"), 20)),
        "ticket.ci_green" if d.get("no_ci").and_then(Value::as_bool) == Some(true) => {
            "No CI in this repository: nothing ran the tests.".to_string()
        }
        "ticket.ci_green" => "CI passed.".to_string(),
        "ticket.ci_red" => {
            let failed = names("failed");
            format!(
                "CI failed{}, run {}.",
                if failed.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", plain(&failed, 80))
                },
                num("run").unwrap_or(1)
            )
        }
        "ticket.reviewed" => {
            let notes = plain(text("notes"), NOTE_CHARS);
            let left: Vec<String> = d
                .get("left")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .take(3)
                        .map(|f| {
                            let file = f.get("file").and_then(Value::as_str).unwrap_or_default();
                            let issue = f.get("issue").and_then(Value::as_str).unwrap_or_default();
                            if file.is_empty() {
                                issue.to_string()
                            } else {
                                format!("{file}: {issue}")
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();
            // what the reviewer says it did not check: a person should not take these as verified
            let unchecked: Vec<&str> = d
                .get("not_checked")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).take(3).collect())
                .unwrap_or_default();
            let unchecked = if unchecked.is_empty() {
                String::new()
            } else {
                format!(" Not checked: {}", plain(&unchecked.join("; "), NOTE_CHARS))
            };
            // how many of the plan's acceptance criteria the reviewer found met
            let criteria = d
                .get("criteria")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
                .map(|a| {
                    let met = a
                        .iter()
                        .filter(|c| c.get("verdict").and_then(Value::as_str) == Some("met"))
                        .count();
                    format!(" Criteria met: {met} of {}.", a.len())
                })
                .unwrap_or_default();
            let unchecked = format!("{criteria}{unchecked}");
            match text("verdict") {
                "approve" if left.is_empty() => format!("Reviewed: approved.{unchecked}"),
                "approve" => format!(
                    "Reviewed: approved. Not blocking, for people to read: {}{unchecked}",
                    plain(&left.join("; "), NOTE_CHARS)
                ),
                "changes" => format!("Reviewed: changes requested. {notes}{unchecked}"),
                "escalate" => format!("Reviewed: a person must decide. {notes}{unchecked}"),
                _ => "Reviewed.".to_string(),
            }
        }
        "ticket.rescored_at_review" => "The final change needs a person's approval.".to_string(),
        "ticket.merge_refused" => format!(
            "Merge refused ({}); checking again.",
            plain(text("reason"), 80)
        ),
        "ticket.merged" => format!("Merged into `{base}`."),
        "ticket.failed" => {
            "Stopped: a person needs to look at it (details in the console).".to_string()
        }
        "ticket.retried_by_person" => "A person put it back to work.".to_string(),
        "ticket.closed_by_person" | "ticket.closed_done" => "The issue was closed.".to_string(),
        _ => return None,
    })
}

/// What the ticket is doing now, in words. Cost: O(1).
fn now_words(f: &Facts) -> String {
    let pr = f.pr.as_deref().map_or_else(
        || "the pull request".to_string(),
        |p| format!("pull request #{p}"),
    );
    match f.state {
        State::New | State::Triaged => "reading the ticket and planning".to_string(),
        State::NeedsInfo => "waiting for the reporter to answer the question above".to_string(),
        State::DuplicateProposed => {
            "waiting for a person to say whether this is a duplicate".to_string()
        }
        State::AwaitingApproval => format!(
            "waiting for a person to approve{}",
            f.level.map(|l| format!(" (level {l})")).unwrap_or_default()
        ),
        State::Queued => "waiting for a free developer".to_string(),
        State::Developing => format!("the developer is working (attempt {})", f.attempt.max(1)),
        State::Rescoring => "checking the change for risk".to_string(),
        State::PrOpen | State::Reviewing => format!("the reviewer is reading {pr}"),
        State::CiRunning => format!("waiting for CI on {pr}"),
        State::MergeReady => format!("merging {pr}"),
        State::Merged => format!("merged into `{}`", f.base),
        State::Failed => {
            "stopped; a person needs to look at it (details in the console)".to_string()
        }
        State::Stopped => "stopped by a person".to_string(),
        State::ClosedStale => "closed: nobody answered in time".to_string(),
        State::ClosedDuplicate => "closed as a duplicate".to_string(),
        State::ClosedRejected => "rejected by a person".to_string(),
        State::ClosedDone => "done".to_string(),
    }
}

/// The comment: a headline, what is happening now, the plan, and the last `SHOWN` steps (older ones are counted).
/// `events` are `(action, detail)`, oldest first, at most `WINDOW` of them.
/// Cost: O(E) for E events, and the text it makes is bounded by `SHOWN` lines, one plan and a few notes: O(1) in size.
pub(crate) fn render(f: &Facts, events: &[(String, Value)]) -> String {
    let steps: Vec<String> = events
        .iter()
        .filter_map(|(action, d)| line(action, d, &f.base))
        .collect();
    let hidden = steps.len().saturating_sub(SHOWN);
    let active = !matches!(f.state, State::Merged | State::Failed | State::Stopped)
        && !f.state.is_terminal();
    let mut out = format!(
        "**tasklane** {} this ticket{}.\n\n**Now:** {}.\n",
        if active { "is working on" } else { "worked on" },
        f.level.map(|l| format!(" (level {l})")).unwrap_or_default(),
        now_words(f)
    );
    if let Some(plan) = f.plan.as_deref().filter(|p| !p.trim().is_empty()) {
        out.push_str(&format!("\n> Plan: {}\n", plain(plan, PLAN_CHARS)));
    }
    if !steps.is_empty() {
        out.push('\n');
        if hidden > 0 {
            out.push_str(&format!(
                "- _{hidden} earlier step{} are in the console._\n",
                if hidden == 1 { "" } else { "s" }
            ));
        }
        for s in &steps[hidden..] {
            out.push_str(&format!("- {s}\n"));
        }
    }
    out.push_str("\n<sub>This comment is updated as the ticket moves, so it does not notify again. tasklane writes a new comment only when a person is needed or the work ends. Details are in the console.</sub>");
    out
}

impl Orchestrator {
    /// Write the ticket's status comment, or bring it up to date. With `create` and no comment yet, it is written (that
    /// one is the notification that says tasklane has taken the ticket on). Without `create` a ticket that has no
    /// comment is left alone. A text equal to the one already written costs no call. Never makes a second comment
    /// for a ticket, except to replace one that a person deleted.
    ///
    /// `status_at` is set to the `updated_at` read *before* the text was worked out, so a change that lands while this
    /// runs is still found by the next round.
    ///
    /// Cost: three statements to read (ticket, plan, at most `WINDOW` events through an index), one to record, and at
    /// most one call to the source: O(log n + WINDOW).
    pub(crate) async fn refresh_status(
        &self,
        ticket_id: i64,
        create: bool,
    ) -> Result<Wrote, Error> {
        let row: Option<StatusRow> = sqlx::query_as(
            "SELECT status_ref, status_hash, plan_text, updated_at::text FROM tickets WHERE id = $1",
        )
        .bind(ticket_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some((status_ref, old_hash, plan, seen)) = row else {
            return Ok(Wrote::Nothing);
        };
        if status_ref.is_none() && !create {
            return Ok(Wrote::Nothing);
        }
        let t = self.load_ticket(ticket_id).await?;
        let mut events: Vec<(String, Value)> = sqlx::query_as(
            "SELECT action, detail FROM audit_events WHERE ticket_id = $1 AND action LIKE 'ticket.%' ORDER BY id DESC LIMIT $2",
        )
        .bind(ticket_id)
        .bind(WINDOW)
        .fetch_all(&self.pool)
        .await?;
        events.reverse();
        let facts = Facts {
            state: t.state,
            level: t.level.map(u8::from),
            attempt: t.dev_attempts,
            pr: t.pr_ref.clone(),
            base: t.base_branch(),
            plan,
        };
        let body = render(&facts, &events);
        let hash = sha256_hex(&body);
        let record = |wrote: Wrote, id: Option<String>| {
            let pool = self.pool.clone();
            let (hash, seen) = (hash.clone(), seen.clone());
            async move {
                sqlx::query(
                    "UPDATE tickets SET status_ref = coalesce($2, status_ref), status_hash = $3, status_at = $4::timestamptz WHERE id = $1",
                )
                .bind(ticket_id)
                .bind(id)
                .bind(hash)
                .bind(seen)
                .execute(&pool)
                .await?;
                Ok::<Wrote, Error>(wrote)
            }
        };
        let create_new = || async {
            let r = self
                .source
                .call(
                    "comment",
                    json!({"service": t.service, "ref": t.external_ref, "body": body}),
                    self.cfg.call_timeout,
                )
                .await?;
            r.get("id")
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| Error::BadOutput("comment without id".into()))
        };
        match status_ref {
            None => {
                let id = create_new().await?;
                record(Wrote::Created, Some(id)).await
            }
            Some(_) if old_hash.as_deref() == Some(hash.as_str()) => {
                // nothing to say that is new; remember that this version was looked at
                sqlx::query("UPDATE tickets SET status_at = $2::timestamptz WHERE id = $1")
                    .bind(ticket_id)
                    .bind(&seen)
                    .execute(&self.pool)
                    .await?;
                Ok(Wrote::Nothing)
            }
            Some(id) => {
                let edited = self
                    .source
                    .call(
                        "edit_comment",
                        json!({"service": t.service, "ref": t.external_ref, "id": id, "body": body}),
                        self.cfg.call_timeout,
                    )
                    .await;
                match edited {
                    Ok(_) => record(Wrote::Edited, None).await,
                    // a person deleted the comment: write a new one rather than leave the ticket without a status
                    Err(crate::host::CallError::Plugin(e)) if e.message.contains("not_found") => {
                        let id = create_new().await?;
                        record(Wrote::Created, Some(id)).await
                    }
                    Err(e) => {
                        // this version is given up (the next change is written in full); the ticket goes on
                        sqlx::query("UPDATE tickets SET status_at = $2::timestamptz WHERE id = $1")
                            .bind(ticket_id)
                            .bind(&seen)
                            .execute(&self.pool)
                            .await?;
                        Err(e.into())
                    }
                }
            }
        }
    }

    /// First word on a ticket: writes its status comment (once), or brings the one it has up to date. Never fails the
    /// step. Cost: that of `refresh_status`.
    pub(crate) async fn open_status(&self, ticket_id: i64) {
        if let Err(e) = self.refresh_status(ticket_id, true).await {
            eprintln!("ticket {ticket_id}: could not write its status: {e}");
        }
    }

    /// Edit the status comments of the tickets that have had news: those with a comment whose `updated_at` is later than
    /// what the comment was written from, among the tickets changed in the last hour (a leader that was away for less
    /// finds them). Several changes of one ticket between two rounds are one edit. Returns how many comments were
    /// written.
    ///
    /// Cost per round: O(log n + C) to find the C tickets that changed (at most `ROUND`), C renders of O(WINDOW) and at
    /// most C calls to the source. It does not depend on how many tickets or events exist, only on how many changed
    /// since the last round.
    pub async fn sweep_status(&self) -> Result<usize, Error> {
        let ids: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM tickets
             WHERE status_ref IS NOT NULL AND updated_at > now() - interval '1 hour'
               AND updated_at > coalesce(status_at, '-infinity'::timestamptz)
             ORDER BY updated_at LIMIT $1",
        )
        .bind(ROUND)
        .fetch_all(&self.pool)
        .await?;
        let mut wrote = 0;
        for id in ids {
            match self.refresh_status(id, false).await {
                Ok(Wrote::Nothing) => {}
                Ok(_) => wrote += 1,
                Err(e) => eprintln!("ticket {id}: could not update its status: {e}"),
            }
        }
        Ok(wrote)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(state: State) -> Facts {
        Facts {
            state,
            level: Some(1),
            attempt: 1,
            pr: Some("4".into()),
            base: "dev".into(),
            plan: Some("Add a file.".into()),
        }
    }

    fn ev(action: &str, d: Value) -> (String, Value) {
        (action.to_string(), d)
    }

    #[test]
    fn a_mention_in_text_from_an_issue_never_notifies_anyone() {
        assert_eq!(
            plain("ask @maria and @bob", 100),
            "ask @\u{200b}maria and @\u{200b}bob"
        );
        assert_eq!(plain("a   b\n c", 100), "a b c");
        assert_eq!(plain(&"x".repeat(50), 10), format!("{}…", "x".repeat(10)));
    }

    #[test]
    fn the_comment_says_where_the_ticket_is_and_what_happened() {
        let events = vec![
            ev("ticket.triaged", json!({"to": "queued", "level": 1})),
            ev(
                "ticket.developed",
                json!({"files": ["a"], "lines": 3, "to": "rescoring"}),
            ),
            ev("ticket.pr_opened", json!({"pr": "4"})),
            ev("ticket.ci_red", json!({"run": 1, "failed": ["build"]})),
            ev("ticket.created", json!({})),
        ];
        let text = render(&facts(State::CiRunning), &events);
        assert!(
            text.contains("is working on this ticket (level 1)"),
            "{text}"
        );
        assert!(
            text.contains("**Now:** waiting for CI on pull request #4."),
            "{text}"
        );
        assert!(text.contains("Triaged as level 1."), "{text}");
        assert!(
            text.contains("Change ready: 1 file, 3 changed lines."),
            "{text}"
        );
        assert!(text.contains("CI failed (build), run 1."), "{text}");
        assert!(text.contains("> Plan: Add a file."), "{text}");
        assert!(
            !text.contains("created"),
            "bookkeeping events are not shown"
        );
    }

    #[test]
    fn why_a_ticket_stopped_is_not_written_on_a_public_issue() {
        let text = render(
            &facts(State::Failed),
            &[ev(
                "ticket.failed",
                json!({"reason": "git said: token ghs_secret rejected"}),
            )],
        );
        assert!(!text.contains("ghs_secret"), "{text}");
        assert!(
            text.contains("worked on this ticket") && text.contains("Stopped"),
            "{text}"
        );
    }

    #[test]
    fn a_long_history_keeps_the_last_steps_and_counts_the_rest() {
        let events: Vec<_> = (0..30)
            .map(|i| ev("ticket.ci_red", json!({"run": i})))
            .collect();
        let text = render(&facts(State::Developing), &events);
        assert_eq!(text.matches("\n- CI failed").count(), SHOWN, "{text}");
        assert!(
            text.contains("18 earlier steps are in the console"),
            "{text}"
        );
        assert!(text.contains("run 29."), "the newest is kept");
        assert!(text.len() < 4000, "the comment stays small: {}", text.len());
    }

    #[test]
    fn the_reviewers_notes_are_cut_and_cannot_mention_anyone() {
        let long = "note @x ".repeat(100);
        let text = render(
            &facts(State::CiRunning),
            &[ev(
                "ticket.reviewed",
                json!({"verdict": "changes", "notes": long}),
            )],
        );
        let step = text
            .lines()
            .find(|l| l.contains("changes requested"))
            .unwrap();
        let visible = step.chars().filter(|c| *c != '\u{200b}').count();
        assert!(visible < NOTE_CHARS + 60, "{visible}: {step}");
        assert!(!step.contains("@x"), "{step}");
    }

    #[test]
    fn what_the_reviewer_did_not_check_is_in_the_comment_and_cannot_mention_anyone() {
        let text = render(
            &facts(State::CiRunning),
            &[ev(
                "ticket.reviewed",
                json!({"verdict": "approve", "notes": "fine", "not_checked": ["the migration was not run", "ask @boss"]}),
            )],
        );
        let step = text.lines().find(|l| l.contains("Reviewed")).unwrap();
        assert!(
            step.contains("Not checked: the migration was not run"),
            "{step}"
        );
        assert!(!step.contains("@boss"), "{step}");
        // an engine that does not say, and one that says nothing was left unchecked, add nothing
        for d in [
            json!({"verdict": "approve"}),
            json!({"verdict": "approve", "not_checked": []}),
        ] {
            let text = render(&facts(State::CiRunning), &[ev("ticket.reviewed", d)]);
            assert!(!text.contains("Not checked"), "{text}");
        }
    }

    #[test]
    fn the_same_events_make_the_same_text() {
        let events = vec![ev("ticket.pr_opened", json!({"pr": "4"}))];
        assert_eq!(
            render(&facts(State::Reviewing), &events),
            render(&facts(State::Reviewing), &events)
        );
    }
}
