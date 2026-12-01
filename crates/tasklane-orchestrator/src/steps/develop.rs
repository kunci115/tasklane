use serde_json::{json, Value};
use tasklane_core::{floor_from_text, protected_hits, Actor, Level, State};
use tasklane_queue::ClaimedJob;

use super::{sha256_hex, text_of};
use crate::{Error, Orchestrator, RunResult};

/// What a diff needs from a person, by deterministic rules.
pub(crate) struct DiffCheck {
    pub lines: usize,
    pub needs_person: bool,
    pub reasons: Vec<String>,
}

pub(crate) fn check_diff(
    o: &Orchestrator,
    facts: &Value,
    diff: &str,
    files: &[String],
) -> DiffCheck {
    let extra: Vec<String> = facts
        .get("protected_paths")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let hits = protected_hits(files, &extra);
    let lines = diff
        .lines()
        .filter(|l| {
            (l.starts_with('+') || l.starts_with('-'))
                && !l.starts_with("+++")
                && !l.starts_with("---")
        })
        .count();
    let mut reasons = Vec::new();
    if !hits.is_empty() {
        reasons.push(format!("touches protected paths: {}", hits.join(", ")));
    }
    let max_lines = facts
        .get("max_diff_lines")
        .and_then(Value::as_u64)
        .map_or(o.cfg.max_diff_lines, |n| {
            (n as usize).min(o.cfg.max_diff_lines)
        });
    if lines > max_lines {
        reasons.push(format!(
            "diff has {lines} changed lines (limit {max_lines})"
        ));
    }
    if diff.len() > o.cfg.max_diff_bytes {
        reasons.push(format!(
            "diff is {} bytes (limit {})",
            diff.len(),
            o.cfg.max_diff_bytes
        ));
    }
    DiffCheck {
        lines,
        needs_person: !reasons.is_empty(),
        reasons,
    }
}

/// Why the developer is started again on a ticket that already had a run, for the timeline.
fn why_again(last_error: Option<&str>) -> Option<&'static str> {
    let e = last_error?;
    if e.starts_with("Reviewer asked for changes") {
        Some("the reviewer asked for changes")
    } else if e.starts_with("CI failed") || e.starts_with("The checks failed") {
        Some("CI failed")
    } else if e.starts_with("People asked for changes on the pull request") {
        Some("people asked for changes on the pull request")
    } else {
        None
    }
}

/// What a failure reason starts with when the pull request no longer merges into its base branch.
pub(crate) const MERGE_CONFLICT: &str = "MERGE CONFLICT";

pub(crate) fn cap(s: &str) -> String {
    s.chars().take(200_000).collect()
}

/// Keep what the ticket page says about why development has not started. Cost: one statement.
async fn set_wait_reason(o: &Orchestrator, ticket_id: i64, why: Option<&str>) -> Result<(), Error> {
    sqlx::query(
        "UPDATE tickets SET wait_reason = $2 WHERE id = $1 AND wait_reason IS DISTINCT FROM $2",
    )
    .bind(ticket_id)
    .bind(why)
    .execute(&o.pool)
    .await?;
    Ok(())
}

/// Runs the development agent in a fresh worktree, commits what it did, scores
/// the real diff, and either asks for approval of that exact diff or hands over to the PR step.
pub(crate) async fn run(o: &Orchestrator, job: &ClaimedJob) -> Result<RunResult, Error> {
    let t = o.load_ticket_fresh(job.ticket_id).await?;
    if t.mode == "watch" {
        // the repository's own file may have just capped it at watch: hold the work
        o.queue.defer(job, 120.0).await?;
        return Ok(RunResult::Waiting);
    }
    if !matches!(t.state, State::Queued | State::Developing) {
        return Err(Error::WrongState {
            ticket_id: t.id,
            found: t.state,
            wanted: "queued or developing",
        });
    }
    // A ticket that waits for other tickets does not start before they are done.
    if let Some(r) = o.hold_while_blocked(job, &t).await? {
        set_wait_reason(o, t.id, None).await?;
        return Ok(r);
    }
    // Admission control: only so many development runs at once.
    let (running,): (i64,) = sqlx::query_as(
        "SELECT count(*) FROM jobs WHERE kind = 'develop' AND status = 'running' AND id <> $1",
    )
    .bind(job.id)
    .fetch_one(&o.pool)
    .await?;
    if running >= o.cfg.max_dev_parallel {
        set_wait_reason(o, t.id, None).await?;
        o.queue.defer(job, 20.0 + (job.id % 20) as f64).await?;
        return Ok(RunResult::Waiting);
    }
    // ... and not while the host is short of memory or disk: wait and look again, nothing fails.
    let short = crate::capacity::shortfall(&o.cfg);
    set_wait_reason(o, t.id, short.as_deref()).await?;
    if let Some(why) = short {
        eprintln!("develop: ticket {} waits, {why}", t.id);
        o.queue.defer(job, 60.0 + (job.id % 20) as f64).await?;
        return Ok(RunResult::Waiting);
    }
    // ... and not while too many pull requests already wait for CI (a flood of new changes would
    // only lengthen the queue every check waits in).
    let (in_ci,): (i64,) = sqlx::query_as(
        "SELECT count(*) FROM tickets WHERE state IN ('pr_open', 'ci_running') AND id <> $1",
    )
    .bind(t.id)
    .fetch_one(&o.pool)
    .await?;
    if in_ci >= o.cfg.max_in_ci {
        o.queue.defer(job, 30.0 + (job.id % 20) as f64).await?;
        return Ok(RunResult::Waiting);
    }
    if t.dev_attempts >= o.cfg.max_dev_attempts {
        return Err(Error::Fatal(format!(
            "development was tried {} times without a mergeable result",
            t.dev_attempts
        )));
    }

    // Start: Queued -> Developing (a retry after a crash is already Developing).
    {
        let mut tx = o.begin(job).await?;
        if t.state == State::Queued {
            o.set_state(
                &mut tx,
                t.id,
                State::Queued,
                State::Developing,
                Actor::Orchestrator,
            )
            .await?;
        }
        sqlx::query("UPDATE tickets SET dev_attempts = dev_attempts + 1 WHERE id = $1")
            .bind(t.id)
            .execute(&mut *tx)
            .await?;
        o.audit(
            &mut tx,
            t.id,
            "ticket.developing",
            json!({
                "attempt": t.dev_attempts + 1,
                "of": o.cfg.max_dev_attempts,
                "because": why_again(t.last_error.as_deref()),
            }),
        )
        .await?;
        tx.commit().await?;
    }

    o.check_budget(t.id).await?;
    // The ticket may have been edited, or commented on, since it was triaged and approved.
    // Run the text rules again on what the agent is about to read.
    let item = o.item(&t).await?;
    let (title, body) = (text_of(&item, "title"), text_of(&item, "body"));
    let comments = item
        .get("comments")
        .cloned()
        .unwrap_or(Value::Array(vec![]));
    // tasklane's own comments (its plan, its status lines) are not part of what a person asked for,
    // and they often contain words like "secrets" ("needs no secrets") that would trip the rules.
    let comment_text: String = comments
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|c| c.get("mine").and_then(Value::as_bool) != Some(true))
                .filter_map(|c| c.get("body").and_then(Value::as_str))
                .filter(|b| !b.contains(crate::MARKER))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    // what people asked for on the pull request counts too: it can raise the level above what was approved
    let pr_words = t
        .last_error
        .as_deref()
        .filter(|e| e.starts_with("People asked for changes on the pull request"))
        .unwrap_or("");
    let (text_floor, text_why) =
        floor_from_text(&format!("{title}\n{body}\n{comment_text}\n{pr_words}"));
    if !t.unattended() && text_floor.needs_human() && t.level.is_none_or(|l| text_floor > l) {
        let level = text_floor.max(t.level.unwrap_or(Level::L1));
        let mut tx = o.begin(job).await?;
        o.set_state(
            &mut tx,
            t.id,
            State::Developing,
            State::Rescoring,
            Actor::Orchestrator,
        )
        .await?;
        o.set_state(
            &mut tx,
            t.id,
            State::Rescoring,
            State::AwaitingApproval,
            Actor::Runner,
        )
        .await?;
        let text = format!("{title}\n{body}\n{comment_text}");
        sqlx::query("UPDATE tickets SET level = $2, level_reasons = $3, plan_hash = $4, plan_text = $5 WHERE id = $1")
            .bind(t.id)
            .bind(i16::from(u8::from(level)))
            .bind(json!(text_why))
            .bind(sha256_hex(&text))
            .bind(cap(&format!("The ticket text changed after triage and now matches: {}.\n\n{text}", text_why.join(", "))))
            .execute(&mut *tx)
            .await?;
        o.audit(
            &mut tx,
            t.id,
            "ticket.text_changed",
            json!({"level": u8::from(level), "reasons": text_why}),
        )
        .await?;
        o.finish_job(&mut tx, job).await?;
        tx.commit().await?;
        o.say(&t, &format!("The ticket text changed since it was approved and now matches: {}. It needs approval again before I change anything.", text_why.join(", "))).await;
        return Ok(RunResult::Moved {
            ticket_id: t.id,
            to: State::AwaitingApproval,
        });
    }

    let base = t.base_branch();
    // from here on this ticket's pull request goes to this branch, whatever the setting becomes
    sqlx::query("UPDATE tickets SET base_branch = $2 WHERE id = $1 AND base_branch IS NULL")
        .bind(t.id)
        .bind(&base)
        .execute(&o.pool)
        .await?;
    // The name is chosen when work first starts (the repository's pattern, see branch.rs) and stays.
    let branch = match t.branch.clone() {
        Some(b) => b,
        None => {
            let labels: Vec<String> = item
                .get("labels")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|l| l.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let name = crate::branch::build(
                crate::branch::pattern_of(&t.agent_profile),
                t.id,
                &t.external_ref,
                &title,
                &labels,
            );
            let name = if name == base || name == t.default_branch() {
                crate::branch::build(crate::branch::DEFAULT_PATTERN, t.id, "", "", &[])
            } else {
                name
            };
            // nothing of this ticket is recorded on that name: an older local copy is work that was started over
            o.ws.drop_branch(&t.service, &name).await;
            name
        }
    };
    let read_token = o.run_token(&t, &["contents:read"]).await?;
    let url = o.repo_url(&t, Some(&read_token)).await?;
    let prepared =
        o.ws.prepare(&t.service, &url, &base, &branch, job.id)
            .await?;
    o.queue
        .checkpoint(job, &json!({"stage": "workspace"}))
        .await?;

    // The pull request no longer merges cleanly (another change reached the base first): bring the base into the
    // branch here. A clean merge needs no agent; conflicts are left in the files for the developer to resolve.
    let conflict_mode = t
        .last_error
        .as_deref()
        .is_some_and(|e| e.starts_with(MERGE_CONFLICT));
    let (mut conflict_files, mut clean_merge) = (Vec::<String>::new(), false);
    if conflict_mode && !prepared.adopted {
        match o.ws.merge_base(&prepared, &base).await {
            Ok(crate::workspace::MergeOutcome::Conflicts(files)) => {
                // Only a conflict written into a text file can be resolved by editing it. A file deleted on one side,
                // a binary file or a name git cannot show would be committed as our own version, silently dropping
                // the other side's change, so a person decides those.
                let unresolvable = files.iter().find(|f| {
                    std::fs::read_to_string(prepared.worktree.join(f))
                        .map_or(true, |t| !t.lines().any(|l| l.starts_with("<<<<<<< ")))
                });
                if let Some(file) = unresolvable {
                    let file = file.clone();
                    o.ws.remove_worktree(&prepared).await;
                    return Err(Error::Fatal(format!(
                        "the pull request conflicts with `{base}` in {file}, which is not a conflict that can be resolved by editing text (a deleted or binary file). A person has to resolve it"
                    )));
                }
                conflict_files = files
            }
            Ok(crate::workspace::MergeOutcome::Clean) => clean_merge = true,
            // an earlier try already merged the base into this branch and was cut off before it pushed
            Ok(crate::workspace::MergeOutcome::UpToDate)
                if o.ws.ahead_of_source(&prepared).await =>
            {
                clean_merge = true
            }
            Ok(crate::workspace::MergeOutcome::UpToDate) => {
                o.ws.remove_worktree(&prepared).await;
                return Err(Error::Fatal(format!(
                    "the pull request reports a conflict with `{base}`, but the branch already holds everything in it. A person has to look at the pull request"
                )));
            }
            Err(e) => {
                o.ws.remove_worktree(&prepared).await;
                return Err(e);
            }
        }
    }
    let feedback = if conflict_files.is_empty() {
        t.last_error.clone()
    } else {
        Some(format!(
            "{}\n\nFiles with conflicts: {}",
            t.last_error.as_deref().unwrap_or_default(),
            conflict_files.join(", ")
        ))
    };

    // A person pushed to this branch since we did (they fixed what CI complained about, say): their commit is
    // the work now. The agent is not sent back to fix it again; review and CI look at their commit.
    let (summary, committed) = if prepared.adopted {
        eprintln!(
            "ticket {}: the branch `{branch}` has a person's commits; the work goes on from them",
            t.id
        );
        o.ws.remove_worktree(&prepared).await;
        sqlx::query("UPDATE tickets SET person_pushed = true WHERE id = $1")
            .bind(t.id)
            .execute(&o.pool)
            .await?;
        (
            "A person pushed to this branch; the work goes on from their commit.".to_string(),
            false,
        )
    } else if clean_merge {
        let credit = o.credit_for(t.id, &text_of(&item, "author")).await;
        let committed =
            o.ws.commit_all(
                &prepared,
                &crate::attribution::commit_message(&title, &t.external_ref, &credit),
                credit.author_arg().as_deref(),
            )
            .await;
        o.ws.remove_worktree(&prepared).await;
        (
            format!("`{base}` was merged into the branch without a conflict."),
            committed?,
        )
    } else {
        let pending = o.pending_messages(t.id).await;
        let attached = o.attachments_for(&t, "dev").await;
        // the repository's prepared environment (its runtime and dependencies), if a person turned one on
        let env_run = o.env_for_run(&t.service).await;
        if let Some(e) = &env_run {
            // what the environment copies into the checkout is never part of the change
            for l in &e.links {
                let _ = o.ws.exclude(&prepared, &format!("/{}/", l.dst)).await;
            }
        }
        let mut profile = o.profile_for(&t).await;
        if let Some(e) = &env_run {
            let own = profile.get("test_command").and_then(Value::as_str);
            if own.is_none_or(|c| c.trim().is_empty()) {
                profile["test_command"] = json!(e.test_command);
            }
        }
        let out = o
            .engine
            .call(
                "run",
                json!({
                    "role": "dev",
                    "ticket": {"service": t.service, "ref": t.external_ref, "title": title, "body": body, "comments": comments},
                    "profile": profile,
                    "env_image": env_run.as_ref().map(|e| e.image.clone()),
                    "env_links": env_run.as_ref().map(|e| e.links.clone()).unwrap_or_default(),
                    "account_owner": o.account_owner(t.id, &super::text_of(&item, "author")).await,
                    "references": o.references_for(&t.service).await,
                    "messages": pending.0,
                    "attachments": attached.json(),
                    "run_key": format!("t{}", t.id),
                    "live_dir": o.cfg.live_dir(),
                    "tools": o.tools_for(&t.service, "dev").await,
                    "workspace": prepared.worktree,
                    "branch": branch,
                    "base": base,
                    "feedback": feedback,
                    "budget": {"max_secs": o.cfg.dev_timeout.as_secs(), "max_tokens": 500000},
                    "read_only": false
                }),
                o.cfg.dev_timeout,
            )
            .await;
        o.drop_attachments(&attached);
        let out = match out {
            Ok(v) => v,
            Err(e) => {
                o.ws.remove_worktree(&prepared).await;
                return Err(e.into());
            }
        };
        o.record_run(job, "dev", &out).await?;
        // Something that cannot be done by editing files (a person, a device, a decision) keeps the issue open
        // after the merge. A later run that says nothing leaves what an earlier one said.
        if let Some(left) = out
            .get("remaining")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            sqlx::query("UPDATE tickets SET remaining = $2 WHERE id = $1")
                .bind(t.id)
                .bind(cap(left))
                .execute(&o.pool)
                .await?;
        }
        o.mark_messages_delivered(&pending.1).await;
        // a conflict is resolved when no marker is left: committing the markers would only move the failure
        for file in &conflict_files {
            // a file that cannot be read counts as unresolved, never as clean
            let unresolved =
                std::fs::read_to_string(prepared.worktree.join(file)).map_or(true, |t| {
                    t.lines()
                        .any(|l| l.starts_with("<<<<<<< ") || l.starts_with(">>>>>>> "))
                });
            if unresolved {
                o.ws.remove_worktree(&prepared).await;
                return Err(Error::Fatal(format!(
                    "the conflict in {file} was not resolved: conflict markers are still in the file. Resolve it by hand or say more in the issue, then retry"
                )));
            }
        }
        let summary = out
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or("(no summary)")
            .to_string();

        // the person this work is done for gets the credit in the history (see attribution.rs)
        let credit = o.credit_for(t.id, &text_of(&item, "author")).await;
        let committed =
            o.ws.commit_all(
                &prepared,
                &crate::attribution::commit_message(&title, &t.external_ref, &credit),
                credit.author_arg().as_deref(),
            )
            .await;
        o.ws.remove_worktree(&prepared).await;
        let committed = committed?;
        (summary, committed)
    };
    if !committed && o.ws.diff(&t.service, &base, &branch).await?.0.is_empty() {
        let mut said: String = summary.chars().take(900).collect();
        if summary.chars().count() > 900 {
            said = said.trim_end().to_string() + " …";
        }
        // The developer may have made no edit because the ticket needs a person (a device, a decision): then
        // what is left for them is the answer, not "the work may already be done".
        let left: Option<String> =
            sqlx::query_scalar("SELECT remaining FROM tickets WHERE id = $1")
                .bind(t.id)
                .fetch_one(&o.pool)
                .await?;
        // retrying would only repeat the answer, so this ends the ticket at once
        return Err(Error::Fatal(match left {
            Some(left) => format!(
                "{}: the development agent made no edit, because what the ticket asks needs a person. What is left: {left}\n\nThe agent said: {said}",
                crate::NOTHING_TO_CHANGE
            ),
            None => format!(
                "{}: the development agent looked at the repository and made no edit. \
If the work is already done, close the issue; if something is missing, say what in the issue and retry. \
The agent said: {said}",
                crate::NOTHING_TO_CHANGE
            ),
        }));
    }
    let (diff, files) = o.ws.diff(&t.service, &base, &branch).await?;
    let head = o.ws.head(&t.service, &branch).await?;
    if !committed && t.pr_ref.is_some() && t.head_sha.as_deref() == Some(head.as_str()) {
        let mut said: String = summary.chars().take(900).collect();
        if summary.chars().count() > 900 {
            said = said.trim_end().to_string() + " …";
        }
        // the pull request would be the same commit again: CI and review would only repeat their answer
        return Err(Error::Fatal(format!(
            "the development agent was sent back to fix the pull request and changed nothing, so the pull request is as it was. \
Look at what was asked (on the ticket in the console), fix it by hand or say more in the issue, then retry. \
The agent said: {said}"
        )));
    }
    o.queue
        .checkpoint(job, &json!({"stage": "committed", "head": head}))
        .await?;

    // Re-score the real diff with deterministic rules. A diff that needs a person
    // is approved as that exact diff, whatever was approved before.
    let chk = check_diff(o, &t.facts, &diff, &files);
    let diff_hash = sha256_hex(&diff);
    let ask =
        chk.needs_person && !t.unattended() && t.plan_hash.as_deref() != Some(diff_hash.as_str());
    let level = if chk.needs_person {
        t.level.unwrap_or(Level::L2).max(Level::L2)
    } else {
        t.level.unwrap_or(Level::L1)
    };

    let mut tx = o.begin(job).await?;
    o.set_state(
        &mut tx,
        t.id,
        State::Developing,
        State::Rescoring,
        Actor::Orchestrator,
    )
    .await?;
    sqlx::query("UPDATE tickets SET branch = $2, head_sha = $3, last_error = NULL, diff_text = $4 WHERE id = $1")
        .bind(t.id)
        .bind(&branch)
        .bind(&head)
        .bind(cap(&diff))
        .execute(&mut *tx)
        .await?;
    let to = if ask {
        o.set_state(
            &mut tx,
            t.id,
            State::Rescoring,
            State::AwaitingApproval,
            Actor::Runner,
        )
        .await?;
        sqlx::query("UPDATE tickets SET level = $2, plan_hash = $3 WHERE id = $1")
            .bind(t.id)
            .bind(i16::from(u8::from(level)))
            .bind(&diff_hash)
            .execute(&mut *tx)
            .await?;
        State::AwaitingApproval
    } else {
        o.enqueue(&mut tx, t.id, "pr", 0.0).await?;
        State::Rescoring
    };
    o.audit(&mut tx, t.id, "ticket.developed", json!({"files": files, "lines": chk.lines, "level": u8::from(level), "reasons": chk.reasons, "to": to.as_str()})).await?;
    o.finish_job(&mut tx, job).await?;
    tx.commit().await?;

    if ask {
        o.say(&t, &format!("The change is ready but {}. A person with the right role must approve this exact change (see the console) before I open a pull request.\n\nSummary: {summary}", chk.reasons.join("; "))).await;
    }
    Ok(RunResult::Moved {
        ticket_id: t.id,
        to,
    })
}
