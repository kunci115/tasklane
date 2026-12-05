use serde_json::{json, Value};
use tasklane_core::{decide_review, Actor, Finding, Level, ReviewOutcome, State};
use tasklane_queue::ClaimedJob;

use super::{sha256_hex, text_of};
use crate::{Error, Orchestrator, RunResult};

/// A read-only agent looks at the diff of the pull request, before CI is checked. Only the exact
/// head it reviewed, and that CI passed, can be merged afterwards.
pub(crate) async fn run(o: &Orchestrator, job: &ClaimedJob) -> Result<RunResult, Error> {
    let t = o.load_ticket(job.ticket_id).await?;
    if t.state != State::Reviewing {
        return Err(Error::WrongState {
            ticket_id: t.id,
            found: t.state,
            wanted: "reviewing",
        });
    }
    let branch = t
        .branch
        .clone()
        .ok_or_else(|| Error::Fatal("review step without a branch".into()))?;
    let reviewed_head = t
        .head_sha
        .clone()
        .ok_or_else(|| Error::Fatal("review step without a head".into()))?;
    // Bring the mirror up to date so the diff is exactly what is on the pull request.
    let token = o.run_token(&t, &["contents:read"]).await?;
    let url = o.repo_url(&t, Some(&token)).await?;
    o.ws.fetch_branch(&t.service, &url, &branch).await?;
    let head_now = o.ws.head(&t.service, &branch).await?;
    // A person pushed to the branch since (a fix by hand): their commit is the one to review, not a failure.
    // It was neither reviewed nor passed by CI, and the branch now holds work that is not tasklane's.
    let reviewed_head = if head_now != reviewed_head {
        sqlx::query("UPDATE tickets SET head_sha = $2, reviewed_head = NULL, ci_green_head = NULL, person_pushed = true WHERE id = $1")
            .bind(t.id)
            .bind(&head_now)
            .execute(&o.pool)
            .await?;
        eprintln!(
            "ticket {}: the branch moved ({reviewed_head} -> {head_now}); reviewing the new commit",
            t.id
        );
        head_now.clone()
    } else {
        reviewed_head
    };
    // The branch may have fallen behind its base while it waited (another change reached the base). A clean
    // merge of the base brings it up to date, so the developer, CI and the merge all work on the code as it is.
    let reviewed_head = match freshen_branch(o, job.id, &t, &branch, &reviewed_head).await {
        Some(new_head) => {
            sqlx::query("UPDATE tickets SET head_sha = $2, pushed_head = $2, reviewed_head = NULL, ci_green_head = NULL WHERE id = $1")
                .bind(t.id)
                .bind(&new_head)
                .execute(&o.pool)
                .await?;
            sqlx::query("INSERT INTO audit_events (actor, action, ticket_id, detail) VALUES ('review', 'ticket.branch_updated', $1, $2)")
                .bind(t.id)
                .bind(json!({"base": t.base_branch(), "from": reviewed_head, "to": new_head}))
                .execute(&o.pool)
                .await?;
            new_head
        }
        None => reviewed_head,
    };
    let (diff, files) = o.ws.diff(&t.service, &t.base_branch(), &branch).await?;
    // The same deterministic rules as at development time, on the diff of the pull request.
    // A diff that needs a person and was not approved as this exact diff goes back to a person.
    let chk = super::develop::check_diff(o, &t.facts, &diff, &files);
    let diff_hash = sha256_hex(&diff);
    if chk.needs_person && !t.unattended() && t.plan_hash.as_deref() != Some(diff_hash.as_str()) {
        let level = t.level.unwrap_or(Level::L2).max(Level::L2);
        let mut tx = o.begin(job).await?;
        o.set_state(
            &mut tx,
            t.id,
            State::Reviewing,
            State::AwaitingApproval,
            Actor::Orchestrator,
        )
        .await?;
        sqlx::query("UPDATE tickets SET level = $2, plan_hash = $3, diff_text = $4 WHERE id = $1")
            .bind(t.id)
            .bind(i16::from(u8::from(level)))
            .bind(&diff_hash)
            .bind(super::develop::cap(&diff))
            .execute(&mut *tx)
            .await?;
        o.audit(
            &mut tx,
            t.id,
            "ticket.rescored_at_review",
            json!({"reasons": chk.reasons, "head": reviewed_head}),
        )
        .await?;
        o.finish_job(&mut tx, job).await?;
        tx.commit().await?;
        o.say(
            &t,
            &format!(
                "Before review: {}. A person must approve this exact change.",
                chk.reasons.join("; ")
            ),
        )
        .await;
        return Ok(RunResult::Moved {
            ticket_id: t.id,
            to: State::AwaitingApproval,
        });
    }
    o.check_budget(t.id).await?;
    let item = o.item(&t).await?;
    let pending = o.pending_messages(t.id).await;
    // the acceptance criteria the approver saw as part of the plan (none for older tickets or a trivial change)
    let criteria: Vec<String> =
        sqlx::query_scalar::<_, Value>("SELECT criteria FROM tickets WHERE id = $1")
            .bind(t.id)
            .fetch_one(&o.pool)
            .await
            .ok()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
    // how many times the work was sent back already, and what was asked the last time
    let round = review_rounds(o, t.id).await;
    let previous = previous_blockers(o, t.id).await;
    // A read-only checkout of the head under review, so the reviewer can look up what the diff calls or extends
    // (the diff shows only the lines that changed). Without one it judges the diff alone, as it always did.
    let checkout =
        o.ws.prepare_readonly_at(&t.service, &reviewed_head, job.id)
            .await
            .ok();
    let params = json!({
        "role": "reviewer",
        "ticket": {"service": t.service, "ref": t.external_ref, "title": text_of(&item, "title"), "body": text_of(&item, "body"), "comments": []},
        "profile": o.profile_for(&t).await,
        "account_owner": o.account_owner(t.id, &super::text_of(&item, "author")).await,
        "references": o.references_for(&t.service).await,
        "messages": o.all_messages(t.id).await,
        "run_key": format!("t{}", t.id),
        "live_dir": o.cfg.live_dir(),
        "tools": o.tools_for(&t.service, "reviewer").await,
        "diff": diff,
        "workspace": checkout.as_ref().map(|c| c.worktree.clone()),
        "round": round,
        "previous_findings": previous,
        "budget": {"max_secs": o.cfg.call_timeout.as_secs(), "max_tokens": 100000},
        "read_only": true
    });
    let out = reviewer_answer(o, job, params, &criteria).await;
    if let Some(c) = &checkout {
        o.ws.remove_worktree(c).await;
    }
    let out = out?;
    o.mark_messages_delivered(&pending.1).await;
    let mut not_checked = not_checked_of(&out);
    let verdict = out
        .get("verdict")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut notes = text_of(&out, "notes");
    // What the reviewer may hold the change back for is a fixed list, and the rounds are counted:
    // only a blocking finding in that list sends the work back, and the last round cannot, unless
    // it is a bug or a security problem. Nobody is asked in full mode: a reviewer who wants a
    // person to decide is treated like one who asks for changes.
    let mut findings = findings_of(&out, &verdict, &notes);
    // each acceptance criterion is answered for: one that is not met, or that the reviewer cannot tell, holds the
    // change back, even when the reviewer's own verdict was "approve"
    let (answers, unmet) = criteria_answers(&out, &criteria);
    if !criteria.is_empty() && out.get("criteria").is_none() {
        // an engine that does not answer for criteria: nothing is held back, and nobody should think it was checked
        not_checked.get_or_insert_with(Vec::new).push(
            "the acceptance criteria were not checked: this reviewer did not answer for them"
                .into(),
        );
    }
    if out.get("criteria").is_some() {
        // the answers above are the findings for criteria; the reviewer need not say them twice
        findings.retain(|f| f.category != "criteria_unmet");
    }
    findings.extend(unmet);
    // categories this repository does not let the reviewer block on stay as notes
    let skipped: Vec<&str> = t
        .agent_profile
        .get("review_skip")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    for f in findings.iter_mut() {
        if skipped.contains(&f.category.as_str()) {
            f.severity = "note".into();
        }
    }
    let mut verdict = verdict;
    if verdict == "approve"
        && findings
            .iter()
            .any(|f| f.category == "criteria_unmet" && f.blocks())
    {
        verdict = "changes".into();
    }
    let mut left: Vec<Finding> = Vec::new();
    let mut blockers: Vec<Finding> = Vec::new();
    if verdict == "approve" {
        left = findings.clone();
    } else if verdict == "changes" || (verdict == "escalate" && t.unattended()) {
        match decide_review(
            "changes",
            &findings,
            round,
            o.cfg.max_review_rounds,
            &previous,
        ) {
            ReviewOutcome::Approve { notes: n } => {
                verdict = "approve".into();
                left = n;
            }
            ReviewOutcome::Changes {
                blockers: b,
                notes: n,
            } => {
                verdict = "changes".into();
                notes = lines_of(&b);
                blockers = b;
                left = n;
            }
            ReviewOutcome::Stop { blockers: b } => {
                return Err(Error::Fatal(format!(
                    "the reviewer still sees a problem after {round} rounds of changes, so a person must look at it: {}",
                    lines_of(&b)
                )));
            }
        }
    }

    let mut tx = o.begin(job).await?;
    let to = match verdict.as_str() {
        "approve" => {
            o.set_state(
                &mut tx,
                t.id,
                State::Reviewing,
                State::CiRunning,
                Actor::Orchestrator,
            )
            .await?;
            sqlx::query("UPDATE tickets SET reviewed_head = head_sha WHERE id = $1")
                .bind(t.id)
                .execute(&mut *tx)
                .await?;
            o.enqueue(&mut tx, t.id, "ci", 0.0).await?;
            State::CiRunning
        }
        "changes" => {
            sqlx::query("UPDATE tickets SET last_error = $2 WHERE id = $1")
                .bind(t.id)
                .bind(format!("Reviewer asked for changes: {notes}"))
                .execute(&mut *tx)
                .await?;
            o.set_state(
                &mut tx,
                t.id,
                State::Reviewing,
                State::Developing,
                Actor::Orchestrator,
            )
            .await?;
            o.enqueue(&mut tx, t.id, "develop", 0.0).await?;
            State::Developing
        }
        "escalate" => {
            let level = t.level.unwrap_or(Level::L2).max(Level::L2);
            o.set_state(
                &mut tx,
                t.id,
                State::Reviewing,
                State::AwaitingApproval,
                Actor::Orchestrator,
            )
            .await?;
            sqlx::query(
                "UPDATE tickets SET level = $2, plan_hash = $3, diff_text = $4 WHERE id = $1",
            )
            .bind(t.id)
            .bind(i16::from(u8::from(level)))
            .bind(&diff_hash)
            .bind(super::develop::cap(&diff))
            .execute(&mut *tx)
            .await?;
            State::AwaitingApproval
        }
        other => {
            return Err(Error::BadOutput(format!(
                "unknown reviewer verdict {other:?}"
            )))
        }
    };
    o.audit(
        &mut tx,
        t.id,
        "ticket.reviewed",
        json!({"verdict": verdict, "notes": notes, "head": reviewed_head, "round": round, "blockers": blockers, "left": left, "not_checked": not_checked, "criteria": answers, "split": out.get("split")}),
    )
    .await?;
    o.finish_job(&mut tx, job).await?;
    tx.commit().await?;
    // Only a person being needed is a comment of its own. The changes the reviewer asked for, and what it left for
    // people to read, are lines of the status comment (see `status.rs`).
    if to == State::AwaitingApproval {
        o.say(
            &t,
            &format!("The reviewer wants a person to decide: {notes}"),
        )
        .await;
    }
    Ok(RunResult::Moved {
        ticket_id: t.id,
        to,
    })
}

/// The findings of a reviewer's answer. An engine that reports none (an older one) gets its notes
/// read as one blocking finding, so that it still works and the rounds still count.
fn findings_of(out: &Value, verdict: &str, notes: &str) -> Vec<Finding> {
    let cut = |v: &Value, key: &str, max: usize| -> String {
        v.get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .chars()
            .take(max)
            .collect()
    };
    match out.get("findings").and_then(Value::as_array) {
        Some(list) => list
            .iter()
            .take(20)
            .map(|f| Finding {
                category: cut(f, "category", 40),
                severity: cut(f, "severity", 10),
                file: cut(f, "file", 200),
                issue: cut(f, "issue", 600),
            })
            .filter(|f| !f.issue.is_empty())
            .collect(),
        None if verdict != "approve" && !notes.trim().is_empty() => vec![Finding {
            category: "ticket_mismatch".into(),
            severity: "blocker".into(),
            file: String::new(),
            issue: notes.chars().take(600).collect(),
        }],
        None => vec![],
    }
}

/// The categories each of the two split reviewers answers for. A finding outside its reviewer's set is dropped:
/// the other one is the judge of it.
const STANDARDS: [&str; 5] = [
    "bug",
    "security",
    "missing_tests",
    "repo_rules",
    "performance",
];
const SPEC: [&str; 3] = ["ticket_mismatch", "breaks_existing", "criteria_unmet"];

/// Ask the reviewer, once, or (with `review_split`) twice: a reviewer for the standards of the code, then one for
/// whether the change delivers the ticket and its criteria. They run one after the other, each with the whole
/// timeout, because an engine takes one run at a time unless it was told otherwise. They do not see each other's
/// answer. The result looks like one reviewer's answer, so the rest of the step does not change.
async fn reviewer_answer(
    o: &Orchestrator,
    job: &ClaimedJob,
    params: Value,
    criteria: &[String],
) -> Result<Value, Error> {
    if !o.cfg.review_split {
        let mut p = params;
        p["criteria"] = json!(criteria);
        let out = o.review_engine().call("run", p, o.cfg.call_timeout).await?;
        o.record_run(job, "reviewer", &out).await?;
        return Ok(out);
    }
    let mut p = params.clone();
    p["focus"] = json!("standards");
    let standards = o.review_engine().call("run", p, o.cfg.call_timeout).await?;
    o.record_run(job, "reviewer", &standards).await?;
    let mut p = params;
    p["focus"] = json!("spec");
    p["criteria"] = json!(criteria);
    let spec = o.review_engine().call("run", p, o.cfg.call_timeout).await?;
    o.record_run(job, "reviewer", &spec).await?;
    Ok(merge_split(&standards, &spec))
}

fn verdict_rank(v: &str) -> u8 {
    match v {
        "escalate" => 2,
        "changes" => 1,
        _ => 0,
    }
}

/// One answer from the two split reviewers: the stricter verdict, the findings each may judge, the criteria and the
/// notes of the specification reviewer, the Big-O analysis of the standards reviewer, and everything either one
/// did not check.
fn merge_split(standards: &Value, spec: &Value) -> Value {
    let said = |v: &Value| {
        v.get("verdict")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let (vs, vp) = (said(standards), said(spec));
    let verdict = if verdict_rank(&vs) >= verdict_rank(&vp) {
        &vs
    } else {
        &vp
    };
    let mut findings: Vec<Finding> = Vec::new();
    for (sub, verdict, mine) in [(standards, &vs, &STANDARDS[..]), (spec, &vp, &SPEC[..])] {
        findings.extend(
            findings_of(sub, verdict, &text_of(sub, "notes"))
                .into_iter()
                .filter(|f| mine.contains(&f.category.as_str())),
        );
    }
    let notes: Vec<String> = [("standards", standards), ("specification", spec)]
        .iter()
        .map(|(name, v)| (name, text_of(v, "notes")))
        .filter(|(_, n)| !n.trim().is_empty())
        .map(|(name, n)| format!("{name}: {n}"))
        .collect();
    let mut out = json!({
        "verdict": verdict,
        "notes": notes.join(" / "),
        "findings": findings,
        "split": {"standards": vs, "spec": vp},
    });
    if let Some(c) = standards.get("complexity") {
        out["complexity"] = c.clone();
    }
    if let Some(c) = spec.get("criteria") {
        out["criteria"] = c.clone();
    }
    let (a, b) = (not_checked_of(standards), not_checked_of(spec));
    if a.is_some() || b.is_some() {
        let mut all = a.unwrap_or_default();
        for x in b.unwrap_or_default() {
            if !all.contains(&x) {
                all.push(x);
            }
        }
        all.truncate(8);
        out["not_checked"] = json!(all);
    }
    out
}

/// What the reviewer says it did not check. `null` when the engine did not answer the question (an older
/// one): that is not the same as an empty list, which says everything was checked.
fn not_checked_of(out: &Value) -> Option<Vec<String>> {
    out.get("not_checked")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().chars().take(300).collect::<String>())
                .filter(|s| !s.is_empty())
                .take(8)
                .collect()
        })
}

/// The reviewer's answer for each acceptance criterion, as (the answers to keep in the audit trail, the findings for
/// criteria not met). A criterion the reviewer left out counts as unclear. With no `criteria` key at all (an engine
/// that does not know them) nothing is held back: the caller notes that they were not checked.
fn criteria_answers(out: &Value, criteria: &[String]) -> (Value, Vec<Finding>) {
    let Some(list) = out.get("criteria").and_then(Value::as_array) else {
        return (Value::Null, vec![]);
    };
    let mut answers = Vec::new();
    let mut unmet = Vec::new();
    for (i, text) in criteria.iter().enumerate() {
        let n = i as u64 + 1;
        let said = list
            .iter()
            .find(|a| a.get("n").and_then(Value::as_u64) == Some(n));
        let verdict = said
            .and_then(|a| a.get("verdict"))
            .and_then(Value::as_str)
            .filter(|v| ["met", "unmet", "unclear"].contains(v))
            .unwrap_or("unclear");
        let evidence: String = said
            .and_then(|a| a.get("evidence"))
            .and_then(Value::as_str)
            .unwrap_or("the reviewer did not answer for this criterion")
            .chars()
            .take(300)
            .collect();
        if verdict != "met" {
            unmet.push(Finding {
                category: "criteria_unmet".into(),
                severity: "blocker".into(),
                file: String::new(),
                issue: format!(
                    "Criterion {n} is {}: {text} ({evidence})",
                    if verdict == "unmet" {
                        "not met"
                    } else {
                        "not shown to be met"
                    }
                )
                .chars()
                .take(600)
                .collect(),
            });
        }
        answers.push(json!({"n": n, "verdict": verdict, "evidence": evidence}));
    }
    (json!(answers), unmet)
}

fn lines_of(findings: &[Finding]) -> String {
    findings
        .iter()
        .map(|f| {
            if f.file.is_empty() {
                format!("- [{}] {}", f.category, f.issue)
            } else {
                format!("- [{}] {}: {}", f.category, f.file, f.issue)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// How many times the reviewer sent this ticket's work back since a person last retried it.
async fn review_rounds(o: &Orchestrator, ticket_id: i64) -> u32 {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM audit_events
          WHERE ticket_id = $1 AND action = 'ticket.reviewed' AND detail->>'verdict' = 'changes'
            AND id > COALESCE((SELECT max(id) FROM audit_events WHERE ticket_id = $1 AND action = 'ticket.retried_by_person'), 0)",
    )
    .bind(ticket_id)
    .fetch_one(&o.pool)
    .await
    .map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX))
}

/// What the reviewer asked for the last time it sent the work back.
async fn previous_blockers(o: &Orchestrator, ticket_id: i64) -> Vec<Finding> {
    let last: Option<Value> = sqlx::query_scalar(
        "SELECT detail->'blockers' FROM audit_events
          WHERE ticket_id = $1 AND action = 'ticket.reviewed' AND detail->>'verdict' = 'changes'
          ORDER BY id DESC LIMIT 1",
    )
    .bind(ticket_id)
    .fetch_optional(&o.pool)
    .await
    .ok()
    .flatten();
    last.and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}

/// Merge the base branch into the ticket's branch when that goes in without a conflict, and push it. Returns the new
/// head, or nothing when there was nothing to do, a conflict (left to the merge step, which brings the developer in),
/// work of a person on the branch (left as it is), or any trouble: this is only ever a convenience.
async fn freshen_branch(
    o: &Orchestrator,
    job_id: i64,
    t: &crate::ctx::Ticket,
    branch: &str,
    head: &str,
) -> Option<String> {
    use crate::workspace::MergeOutcome;
    let person: bool = sqlx::query_scalar("SELECT person_pushed FROM tickets WHERE id = $1")
        .bind(t.id)
        .fetch_one(&o.pool)
        .await
        .unwrap_or(true);
    if person {
        return None;
    }
    let base = t.base_branch();
    let token = o.run_token(t, &["contents:write"]).await.ok()?;
    let url = o.repo_url(t, Some(&token)).await.ok()?;
    let prepared =
        o.ws.prepare(&t.service, &url, &base, branch, job_id)
            .await
            .ok()?;
    if prepared.adopted {
        o.ws.remove_worktree(&prepared).await;
        return None;
    }
    let committed = match o.ws.merge_base(&prepared, &base).await {
        Ok(MergeOutcome::Clean) => {
            let done =
                o.ws.commit_all(&prepared, &format!("Merge `{base}` into {branch}"), None)
                    .await;
            matches!(done, Ok(true))
        }
        _ => false,
    };
    o.ws.remove_worktree(&prepared).await;
    if !committed {
        return None;
    }
    let new_head = o.ws.head(&t.service, branch).await.ok()?;
    if o.ws.push(&t.service, &url, branch).await.is_err() {
        // not pushed: tasklane's copy goes back to what the source has, or it would look like somebody else's push
        o.ws.reset_branch(&t.service, branch, head).await;
        return None;
    }
    Some(new_head)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_split_answers_join_into_one_the_rest_of_the_step_can_read() {
        let standards = json!({"verdict": "approve", "notes": "clean", "complexity": "O(n)",
            "findings": [{"category": "ticket_mismatch", "severity": "blocker", "issue": "not mine"},
                         {"category": "performance", "severity": "note", "issue": "slow", "file": "a.py"}],
            "not_checked": ["not run"]});
        let spec = json!({"verdict": "changes", "notes": "misses one criterion",
            "findings": [{"category": "bug", "severity": "blocker", "issue": "not mine either"}],
            "criteria": [{"n": 1, "verdict": "unmet", "evidence": "x"}], "not_checked": ["not run", "no data"]});
        let m = merge_split(&standards, &spec);
        assert_eq!(m["verdict"], "changes", "the stricter of the two");
        assert_eq!(
            m["notes"],
            "standards: clean / specification: misses one criterion"
        );
        let cats: Vec<&str> = m["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["category"].as_str().unwrap())
            .collect();
        assert_eq!(cats, ["performance"], "each judges only its own categories");
        assert_eq!(m["complexity"], "O(n)");
        assert_eq!(m["criteria"][0]["verdict"], "unmet");
        assert_eq!(m["not_checked"], json!(["not run", "no data"]));
        // an escalation beats a request for changes; two engines that do not say what they did not check say nothing
        let e = merge_split(
            &json!({"verdict": "escalate"}),
            &json!({"verdict": "changes"}),
        );
        assert_eq!(e["verdict"], "escalate");
        assert!(e.get("not_checked").is_none());
    }

    #[test]
    fn an_old_engine_that_gives_only_notes_is_read_as_a_ticket_mismatch_of_the_specification_reviewer(
    ) {
        let m = merge_split(
            &json!({"verdict": "approve"}),
            &json!({"verdict": "changes", "notes": "wrong thing"}),
        );
        assert_eq!(m["findings"][0]["category"], "ticket_mismatch");
    }
}
