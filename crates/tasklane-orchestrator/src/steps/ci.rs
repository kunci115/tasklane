use serde_json::{json, Value};
use tasklane_core::{Actor, State};
use tasklane_queue::ClaimedJob;

use crate::{Error, Orchestrator, RunResult};

/// Looks at the pull request's checks, after the reviewer approved it. Pending: look again later.
/// Green: on to the merge (or back to review if the head is not the one that was reviewed). Red:
/// back to development once, then a person takes over.
pub(crate) async fn run(o: &Orchestrator, job: &ClaimedJob) -> Result<RunResult, Error> {
    let mut t = o.load_ticket(job.ticket_id).await?;
    if t.state == State::Queued {
        // a person approved the change after the review stage: CI is checked before the merge
        let mut tx = o.begin(job).await?;
        o.set_state(
            &mut tx,
            t.id,
            State::Queued,
            State::CiRunning,
            Actor::Orchestrator,
        )
        .await?;
        tx.commit().await?;
        t.state = State::CiRunning;
    }
    if t.state != State::CiRunning {
        return Err(Error::WrongState {
            ticket_id: t.id,
            found: t.state,
            wanted: "ci_running",
        });
    }
    let pr = t
        .pr_ref
        .clone()
        .ok_or_else(|| Error::Fatal("ci step without a pull request".into()))?;
    let r = o
        .source
        .call(
            "get_checks",
            json!({"service": t.service, "pr": pr}),
            o.cfg.call_timeout,
        )
        .await?;
    let mut state = r.get("state").and_then(Value::as_str).unwrap_or("pending");
    let no_checks = r
        .get("checks")
        .and_then(Value::as_array)
        .is_none_or(|a| a.is_empty());
    // The source says the repository has no CI at all: nothing will ever report, so waiting would only
    // end in a timeout. Anything less certain (a workflow exists, the question failed) keeps waiting.
    let no_ci = r.get("no_ci").and_then(Value::as_bool) == Some(true);
    if state == "success" && no_checks && !o.cfg.allow_no_checks && !no_ci {
        state = "pending";
    }
    let head = r
        .get("head_sha")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();

    match state {
        "pending" => {
            let (age,): (i64,) = sqlx::query_as(
                "SELECT extract(epoch FROM now() - created_at)::bigint FROM jobs WHERE id = $1",
            )
            .bind(job.id)
            .fetch_one(&o.pool)
            .await?;
            // The job row is re-used between polls, so age counts from the first poll.
            if age > o.cfg.ci_timeout_secs {
                return Err(Error::Fatal(format!(
                    "CI stayed pending for more than {} seconds",
                    o.cfg.ci_timeout_secs
                )));
            }
            o.queue.defer(job, o.cfg.ci_poll_secs).await?;
            Ok(RunResult::Waiting)
        }
        "success" => {
            if head.is_empty() {
                return Err(Error::BadOutput("get_checks without head_sha".into()));
            }
            // The reviewer looked at the pull request before CI. If the head CI passed is that one it
            // can be merged; if it moved, the new head is reviewed first.
            let reviewed: Option<String> =
                sqlx::query_scalar("SELECT reviewed_head FROM tickets WHERE id = $1")
                    .bind(t.id)
                    .fetch_one(&o.pool)
                    .await?;
            let (to, next) = if reviewed.as_deref() == Some(head.as_str()) {
                (State::MergeReady, "merge")
            } else {
                (State::Reviewing, "review")
            };
            let mut tx = o.begin(job).await?;
            o.set_state(&mut tx, t.id, State::CiRunning, to, Actor::Orchestrator)
                .await?;
            // a green run clears the count of red ones: a return from review gets its own tries
            sqlx::query(
                "UPDATE tickets SET head_sha = $2, ci_green_head = $2, ci_runs = 0 WHERE id = $1",
            )
            .bind(t.id)
            .bind(&head)
            .execute(&mut *tx)
            .await?;
            o.audit(
                &mut tx,
                t.id,
                "ticket.ci_green",
                json!({"head": head, "reviewed": to == State::MergeReady, "no_ci": no_ci && no_checks}),
            )
            .await?;
            o.enqueue(&mut tx, t.id, next, 0.0).await?;
            o.finish_job(&mut tx, job).await?;
            tx.commit().await?;
            Ok(RunResult::Moved {
                ticket_id: t.id,
                to,
            })
        }
        _ => {
            let failed: Vec<String> = r
                .get("checks")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter(|c| c.get("state").and_then(Value::as_str) == Some("failure"))
                        .filter_map(|c| c.get("name").and_then(Value::as_str).map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let reason = format!(
                "CI failed: {}",
                if failed.is_empty() {
                    "unknown check".to_string()
                } else {
                    failed.join(", ")
                }
            );
            let runs = t.ci_runs + 1;
            // What each failed check said about itself goes to the developer (it is the difference
            // between "tests failed" and knowing which test). It never goes to chat or the reason line.
            let said = failure_report(&r);
            let last_error = if said.is_empty() {
                reason.clone()
            } else {
                format!("{reason}\n\n{said}")
            };
            // The ticket source could not read the CI logs: the developer worked from check names only.
            let blind = r.get("logs_refused").and_then(Value::as_bool) == Some(true);
            let mut tx = o.begin(job).await?;
            sqlx::query("UPDATE tickets SET ci_runs = $2, last_error = $3 WHERE id = $1")
                .bind(t.id)
                .bind(runs)
                .bind(&last_error)
                .execute(&mut *tx)
                .await?;
            if runs >= o.cfg.max_ci_runs {
                // Out of CI runs: a person takes over. The job's end state is handled by the caller.
                tx.commit().await?;
                let hint = if blind {
                    ". The ticket source may not read the CI logs, so the developer saw only the names of the failed checks: give it that permission (GitHub App: Actions, read-only) and retry"
                } else {
                    ""
                };
                return Err(Error::Fatal(format!("{reason} ({runs} runs){hint}")));
            }
            o.set_state(
                &mut tx,
                t.id,
                State::CiRunning,
                State::Developing,
                Actor::Orchestrator,
            )
            .await?;
            o.audit(
                &mut tx,
                t.id,
                "ticket.ci_red",
                json!({"failed": failed, "run": runs}),
            )
            .await?;
            o.enqueue(&mut tx, t.id, "develop", 0.0).await?;
            o.finish_job(&mut tx, job).await?;
            tx.commit().await?;
            o.say(&t, &format!("{reason}. Trying once more.")).await;
            Ok(RunResult::Moved {
                ticket_id: t.id,
                to: State::Developing,
            })
        }
    }
}

/// What the developer reads for a failed check that said nothing about itself: the name is all there
/// is, and the repository's own CI configuration says what a check of that name runs.
const NO_TEXT: &str = "(this check gave no text. Find the job with this name in the repository's CI configuration, read what it runs and what it requires, and make the change pass it.)";

/// The text failed checks reported, one block per check, cut to a size a prompt can hold.
fn failure_report(r: &Value) -> String {
    const CAP: usize = 6000;
    let mut out = String::new();
    for c in r
        .get("checks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|c| c.get("state").and_then(Value::as_str) == Some("failure"))
    {
        let text = c.get("output").and_then(Value::as_str).unwrap_or("").trim();
        let name = c.get("name").and_then(Value::as_str).unwrap_or("check");
        let text = if text.is_empty() { NO_TEXT } else { text };
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(&format!("[{name}]\n{text}"));
        if out.len() >= CAP {
            break;
        }
    }
    out.chars().take(CAP).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_report_names_each_failed_check_and_skips_the_rest() {
        let r = json!({"checks": [
            {"name": "tests", "state": "failure", "output": "2 failed: test_a"},
            {"name": "lint", "state": "success", "output": "fine"},
            {"name": "build", "state": "failure"},
            {"name": "docs", "state": "failure", "output": "  broken link  "}]});
        assert_eq!(
            failure_report(&r),
            format!("[tests]\n2 failed: test_a\n\n[build]\n{NO_TEXT}\n\n[docs]\nbroken link")
        );
    }

    #[test]
    fn failure_report_is_capped() {
        let big = "é".repeat(20_000);
        let r = json!({"checks": [{"name": "t", "state": "failure", "output": big}]});
        assert_eq!(failure_report(&r).chars().count(), 6000);
    }
}
