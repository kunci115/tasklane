//! Tickets: the list, and the page where a person decides.

use std::sync::Arc;

use axum::extract::{Form, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use serde::Deserialize;
use serde_json::Value;
use sqlx::Row;
use tasklane_orchestrator::approval::{decide, resolve_duplicate, retry_or_close, Decision};

use super::repos::like_literal;
use super::ui::{ago, empty, head, icon, level_pill, pager, render, state_pill, url_encode};
use super::{csrf_ok, forbidden, guard, redirect, AppState};
use crate::esc;

/// Who did it, in words.
pub fn who(actor: &str) -> String {
    match actor {
        "sync" | "orchestrator" | "system" => "tasklane".into(),
        "console:admin" => "you".into(),
        a if a.starts_with("telegram:") => {
            format!("Telegram user {}", a.rsplit(':').next().unwrap_or(""))
        }
        a => a.to_string(),
    }
}

fn s<'a>(d: &'a Value, k: &str) -> &'a str {
    d.get(k).and_then(Value::as_str).unwrap_or_default()
}

fn chips_of(a: &Value) -> String {
    a.as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|x| format!("<span class=\"chip\">{}</span>", esc(x)))
                .collect()
        })
        .unwrap_or_default()
}

fn chips(d: &Value, k: &str) -> String {
    d.get(k)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|x| format!("<span class=\"chip\">{}</span>", esc(x)))
                .collect()
        })
        .unwrap_or_default()
}

/// One audit event as (html text, css class, icon name).
pub fn describe_event_full(
    action: &str,
    d: &Value,
) -> (String, &'static str, &'static str, String) {
    let level = d.get("level").and_then(Value::as_u64).unwrap_or(0);
    match action {
        "ticket.created" => ("Picked up the issue".into(), "info", "list", String::new()),
        "ticket.triaged" => {
            let to = s(d, "to");
            if to == "needs_info" {
                (
                    "Asked the reporter a question".into(),
                    "warn",
                    "chat",
                    d.get("questions")
                        .and_then(Value::as_array)
                        .map(|q| {
                            q.iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join("\n")
                        })
                        .unwrap_or_default(),
                )
            } else {
                (
                    format!(
                        "Planned it as level {level}{}",
                        if to == "awaiting_approval" {
                            ", waiting for a person"
                        } else {
                            ""
                        }
                    ),
                    if to == "awaiting_approval" {
                        "warn"
                    } else {
                        "ok"
                    },
                    "check",
                    chips(d, "reasons"),
                )
            }
        }
        "ticket.resumed" => (
            "The reporter answered, planning again".into(),
            "info",
            "refresh",
            String::new(),
        ),
        "ticket.decided" => (
            format!(
                "{} by a person (level {level}, via {})",
                if s(d, "decision") == "approve" {
                    "Approved"
                } else {
                    "Rejected"
                },
                esc(s(d, "via"))
            ),
            if s(d, "decision") == "approve" {
                "ok"
            } else {
                "bad"
            },
            if s(d, "decision") == "approve" {
                "check"
            } else {
                "x"
            },
            String::new(),
        ),
        "ticket.developing" => (
            {
                let n = d.get("attempt").and_then(Value::as_u64).unwrap_or(1);
                let of = d
                    .get("of")
                    .and_then(Value::as_u64)
                    .map(|m| format!(" of {m}"))
                    .unwrap_or_default();
                match d.get("because").and_then(Value::as_str) {
                    Some(why) => format!(
                        "Back to the developer agent (attempt {n}{of}) because {why}. CI runs again on what it changes"
                    ),
                    None => format!("The developer agent started (attempt {n}{of})"),
                }
            },
            "info",
            "zap",
            String::new(),
        ),
        "ticket.text_changed" => (
            "The ticket text changed after approval, asking again".into(),
            "warn",
            "alert",
            chips(d, "reasons"),
        ),
        "ticket.developed" => {
            let files = d
                .get("files")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0);
            let asks = s(d, "to") == "awaiting_approval";
            (
                format!(
                    "Change ready: {files} file{}, {} changed lines{}",
                    if files == 1 { "" } else { "s" },
                    d.get("lines").and_then(Value::as_u64).unwrap_or(0),
                    if asks { ", needs your approval" } else { "" }
                ),
                if asks { "warn" } else { "ok" },
                "file",
                d.get("reasons")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join("; ")
                    })
                    .unwrap_or_default(),
            )
        }
        "ticket.pr_opened" => (
            format!("Pull request #{} opened", esc(s(d, "pr"))),
            "info",
            "merge",
            String::new(),
        ),
        "ticket.ci_green" if d.get("no_ci").and_then(Value::as_bool) == Some(true) => (
            "No CI in this repository: nothing ran the tests".into(),
            "warn",
            "alert",
            String::new(),
        ),
        "ticket.ci_green" => ("CI passed".into(), "ok", "check", String::new()),
        "ticket.ci_red" => (
            format!(
                "CI failed (run {})",
                d.get("run").and_then(Value::as_u64).unwrap_or(1)
            ),
            "bad",
            "x",
            chips(d, "failed"),
        ),
        "ticket.reviewed" => {
            let v = s(d, "verdict");
            (
                format!(
                    "Reviewed: {}",
                    match v {
                        "approve" => "approved",
                        "changes" => "changes requested",
                        "escalate" => "needs a person",
                        _ =>
                            if d.get("notes").is_some() {
                                "looked at"
                            } else {
                                "done"
                            },
                    }
                ),
                if v == "changes" || v == "escalate" {
                    "warn"
                } else {
                    "ok"
                },
                "eye",
                {
                    // what the reviewer says it did not check sits with its notes, so nobody reads "approved" as "verified"
                    let unchecked: Vec<&str> = d
                        .get("not_checked")
                        .and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    let met = d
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
                    let mut text = format!("{}{met}", s(d, "notes"));
                    // two reviewers that did not see each other: what each of them said
                    if let Some(sp) = d.get("split").filter(|v| v.is_object()) {
                        text = format!(
                            "Standards: {}, specification: {}. {text}",
                            s(sp, "standards"),
                            s(sp, "spec")
                        );
                    }
                    if !unchecked.is_empty() {
                        text.push_str(&format!(" Not checked: {}", unchecked.join("; ")));
                    }
                    text.trim().to_string()
                },
            )
        }
        "ticket.rescored_at_review" => (
            "Before review: needs approval of the final change".into(),
            "warn",
            "shield",
            chips(d, "reasons"),
        ),
        "ticket.merge_refused" => (
            format!("Merge refused ({}), checking again", esc(s(d, "reason"))),
            "warn",
            "alert",
            String::new(),
        ),
        "ticket.merged" => ("Merged".into(), "ok", "merge", String::new()),
        "ticket.failed" => (
            "Stopped, needs a person".into(),
            "bad",
            "alert",
            s(d, "reason").to_string(),
        ),
        "ticket.retried_by_person" => (
            "A person put it back to work".into(),
            "info",
            "refresh",
            String::new(),
        ),
        "ticket.closed_by_person" => ("A person closed it".into(), "", "x", String::new()),
        "chat.ask" => (
            "A question was asked in chat".into(),
            "info",
            "chat",
            String::new(),
        ),
        "chat.group_registered" => (
            "A chat group was registered".into(),
            "info",
            "chat",
            String::new(),
        ),
        "service.mode" => (
            format!("Repository mode set to {}", esc(s(d, "mode"))),
            "info",
            "repo",
            String::new(),
        ),
        "service.profile" => (
            "Agent settings changed".into(),
            "info",
            "repo",
            String::new(),
        ),
        "people.added" => ("A person was added".into(), "info", "users", String::new()),
        "people.removed" => (
            "A person was removed".into(),
            "info",
            "users",
            String::new(),
        ),
        "gc.planned" => (
            format!(
                "Disk cleaner planned {} item{} ({})",
                d.get("items").and_then(Value::as_u64).unwrap_or(0),
                if d.get("items").and_then(Value::as_u64) == Some(1) {
                    ""
                } else {
                    "s"
                },
                if d.get("execute").and_then(Value::as_bool) == Some(true) {
                    "to delete"
                } else {
                    "plan only"
                }
            ),
            "info",
            "info",
            String::new(),
        ),
        "gc.deleted" => (
            format!(
                "Disk cleaner deleted {} {}",
                s(d, "class"),
                esc(s(d, "ref"))
            ),
            "ok",
            "info",
            String::new(),
        ),
        "gc.skipped" => (
            format!(
                "Disk cleaner left {} alone: {}",
                esc(s(d, "ref")),
                esc(s(d, "why"))
            ),
            "warn",
            "info",
            String::new(),
        ),
        "system.paused" => ("All work was paused".into(), "warn", "pause", String::new()),
        "system.resumed" => ("Work was resumed".into(), "ok", "play", String::new()),
        "mcp.call" => {
            let by = ai_tool(d);
            let tool = esc(s(d, "tool"));
            if d.get("ok").and_then(Value::as_bool) == Some(false) {
                (
                    format!("{by} tried {tool} and it did not work"),
                    "warn",
                    "info",
                    String::new(),
                )
            } else {
                (format!("{by} used {tool}"), "info", "info", String::new())
            }
        }
        "mcp.ticket_created" => (
            format!("Made through MCP by {}", ai_tool(d)),
            "info",
            "info",
            String::new(),
        ),
        "mcp.token_created" => (
            format!("Made a token for an AI tool{}", quoted_label(d)),
            "info",
            "info",
            String::new(),
        ),
        "mcp.token_revoked" => (
            "Revoked a token of an AI tool".into(),
            "info",
            "info",
            String::new(),
        ),
        "mcp.tokens_revoked" => (
            "Revoked every AI tool token of a person".into(),
            "warn",
            "info",
            String::new(),
        ),
        "mcp.installer_downloaded" => (
            "Downloaded the installer for Claude Desktop".into(),
            "info",
            "info",
            String::new(),
        ),
        other => (esc(other), "", "info", String::new()),
    }
}

/// `“label”` for an AI tool token, or nothing when it has none: html, escaped. Cost: O(len).
fn quoted_label(d: &Value) -> String {
    match s(d, "label") {
        "" => String::new(),
        l => format!(" “{}”", esc(l)),
    }
}

/// How the Activity page names the AI tool of an `mcp.*` event: by the label of its token. Cost: O(len).
fn ai_tool(d: &Value) -> String {
    match quoted_label(d).as_str() {
        "" => "an AI tool".into(),
        q => format!("the AI tool{q}"),
    }
}

pub fn describe_event(action: &str, d: &Value) -> (String, &'static str, &'static str) {
    let (t, c, i, _) = describe_event_full(action, d);
    (t, c, i)
}

/// Render a unified diff as collapsible files with line numbers and colours.
pub fn render_diff(diff: &str) -> String {
    struct File {
        name: String,
        lines: String,
        add: usize,
        del: usize,
    }
    let mut files: Vec<File> = vec![];
    let (mut old_no, mut new_no) = (0usize, 0usize);
    let mut shown = 0usize;
    let mut truncated = false;
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            let name = rest.split(" b/").last().unwrap_or(rest).to_string();
            files.push(File {
                name,
                lines: String::new(),
                add: 0,
                del: 0,
            });
            continue;
        }
        let Some(f) = files.last_mut() else { continue };
        if line.starts_with("@@") {
            // @@ -a,b +c,d @@
            let nums: Vec<usize> = line
                .split_whitespace()
                .filter(|p| p.starts_with('-') || p.starts_with('+'))
                .take(2)
                .filter_map(|p| p[1..].split(',').next().and_then(|n| n.parse().ok()))
                .collect();
            // the numbers are counted up before a line is shown, so start one before the hunk
            old_no = nums.first().copied().unwrap_or(1).saturating_sub(1);
            new_no = nums.get(1).copied().unwrap_or(1).saturating_sub(1);
            f.lines.push_str(&format!("<div class=\"dl hunk\"><span class=\"no\"></span><span class=\"no\"></span><span class=\"tx\">{}</span></div>", esc(line)));
            continue;
        }
        if line.starts_with("--- ")
            || line.starts_with("+++ ")
            || line.starts_with("index ")
            || line.starts_with("new file")
            || line.starts_with("deleted file")
            || line.starts_with("similarity")
            || line.starts_with("rename ")
        {
            if line.starts_with("new file") {
                f.lines.push_str("<div class=\"dl hunk\"><span class=\"no\"></span><span class=\"no\"></span><span class=\"tx\">new file</span></div>");
            } else if line.starts_with("deleted file") {
                f.lines.push_str("<div class=\"dl hunk\"><span class=\"no\"></span><span class=\"no\"></span><span class=\"tx\">file deleted</span></div>");
            }
            continue;
        }
        if line.starts_with("Binary files") {
            f.lines.push_str(&format!("<div class=\"dl hunk\"><span class=\"no\"></span><span class=\"no\"></span><span class=\"tx\">{}</span></div>", esc(line)));
            continue;
        }
        shown += 1;
        if shown > 4000 {
            truncated = true;
            break;
        }
        let (class, a, b, text) = if let Some(t) = line.strip_prefix('+') {
            f.add += 1;
            new_no += 1;
            ("add", String::new(), new_no.to_string(), t)
        } else if let Some(t) = line.strip_prefix('-') {
            f.del += 1;
            old_no += 1;
            ("del", old_no.to_string(), String::new(), t)
        } else {
            old_no += 1;
            new_no += 1;
            (
                "",
                old_no.to_string(),
                new_no.to_string(),
                line.strip_prefix(' ').unwrap_or(line),
            )
        };
        f.lines.push_str(&format!("<div class=\"dl {class}\"><span class=\"no\">{a}</span><span class=\"no\">{b}</span><span class=\"tx\">{}</span></div>", esc(text)));
    }
    if files.is_empty() {
        return String::new();
    }
    let open = files.len() <= 6;
    let mut h = format!(
        "<div class=\"row tight\" style=\"margin-bottom:.6rem;align-items:center\"><span class=\"muted small\">{} file{} changed</span><button class=\"btn small\" type=\"button\" data-expand-all=\"#diff\">Expand or collapse all</button></div><div id=\"diff\">",
        files.len(),
        if files.len() == 1 { "" } else { "s" }
    );
    for f in &files {
        h.push_str(&format!(
            "<details class=\"diff-file\"{}><summary>{} <span class=\"mono\">{}</span><span class=\"stats\"><span class=\"add-n\">+{}</span> <span class=\"del-n\">-{}</span></span></summary><div class=\"diff-lines\">{}</div></details>",
            if open { " open" } else { "" },
            icon("file"),
            esc(&f.name),
            f.add,
            f.del,
            f.lines
        ));
    }
    h.push_str("</div>");
    if truncated {
        h.push_str("<p class=\"muted small\">The diff is very long; only the first part is shown here. The branch has the rest.</p>");
    }
    h
}

fn stepper(state: &str, has_branch: bool, has_pr: bool, has_head: bool) -> String {
    let steps = [
        "Plan",
        "Approval",
        "Develop",
        "Pull request",
        "Review",
        "CI",
        "Merged",
    ];
    // (index of the current step, how it stands)
    let (idx, mode) = match state {
        "new" | "needs_info" | "duplicate_proposed" => (0, "now"),
        "triaged" => (0, "now"),
        "awaiting_approval" => (1, "stop"),
        "queued" | "developing" | "rescoring" => (2, "now"),
        "pr_open" => (3, "now"),
        "reviewing" => (4, "now"),
        "ci_running" | "merge_ready" => (5, "now"),
        "merged" => (7, "done"),
        "failed" => (
            if has_pr && has_head {
                5
            } else if has_branch {
                3
            } else {
                2
            },
            "fail",
        ),
        _ => (99, "closed"),
    };
    let mut h = String::from("<div class=\"stepper\" role=\"list\">");
    for (i, name) in steps.iter().enumerate() {
        let class = if mode == "closed" {
            ""
        } else if i < idx {
            "done"
        } else if i == idx {
            mode
        } else {
            ""
        };
        let mark = if class == "done" {
            icon("check")
        } else if class == "fail" {
            icon("x")
        } else if class == "stop" {
            icon("shield")
        } else {
            (i + 1).to_string()
        };
        h.push_str(&format!("<div class=\"step {class}\" role=\"listitem\"><span class=\"b\">{mark}</span>{name}</div>"));
    }
    h.push_str("</div>");
    h
}

async fn timeline(st: &AppState, id: i64, source: &str, service: &str) -> String {
    let rows = sqlx::query("SELECT actor, action, detail, extract(epoch FROM now()-at)::bigint AS secs, at::text AS at FROM audit_events WHERE ticket_id = $1 ORDER BY id DESC")
        .bind(id)
        .fetch_all(st.orch.pool())
        .await
        .unwrap_or_default();
    if rows.is_empty() {
        return empty("clock", "Nothing has happened yet.");
    }
    let mut h = String::from("<ol class=\"timeline\">");
    for r in rows {
        let action: String = r.get("action");
        let d: Value = r.get("detail");
        let (text, class, ico, note) = describe_event_full(&action, &d);
        let mut text = text;
        if action == "ticket.pr_opened" && source == "github" {
            text = format!("Pull request <a href=\"https://github.com/{}/pull/{}\" target=\"_blank\" rel=\"noopener\">#{}</a> opened", esc(service), esc(s(&d, "pr")), esc(s(&d, "pr")));
        }
        let secs: i64 = r.get("secs");
        h.push_str(&format!(
            "<li class=\"tl {class}\"><span class=\"ic\">{}</span><div class=\"body\"><div class=\"what\">{}</div><div class=\"when\" title=\"{}\">{} · {}</div>{}</div></li>",
            icon(ico),
            text,
            esc(&r.get::<String, _>("at")),
            ago(secs),
            esc(&who(&r.get::<String, _>("actor"))),
            if note.is_empty() { String::new() } else if note.starts_with("<span") { format!("<div style=\"margin-top:.3rem\">{note}</div>") } else { format!("<div class=\"note\">{}</div>", esc(&note)) }
        ));
    }
    h.push_str("</ol>");
    h
}

struct Detail {
    state: String,
    level: Option<i16>,
    reasons: Value,
    plan_hash: Option<String>,
    ext: String,
    title: Option<String>,
    branch: Option<String>,
    pr: Option<String>,
    err: Option<String>,
    plan: Option<String>,
    diff: Option<String>,
    head: Option<String>,
    service: String,
    age: i64,
    ci_runs: i16,
    attempts: i16,
    reporter: Option<String>,
    duplicate_of: Option<String>,
    tokens: i64,
    models: Option<String>,
    remaining: Option<String>,
    wait: Option<String>,
}

async fn load(st: &AppState, id: i64) -> Option<Detail> {
    let r = sqlx::query(
        "SELECT t.state, t.level, t.level_reasons, t.plan_hash, t.external_ref, t.title, t.branch, t.pr_ref, t.last_error, t.plan_text, t.diff_text, t.head_sha, t.remaining, t.wait_reason,
                s.external_id, extract(epoch FROM now()-t.created_at)::bigint AS age, t.ci_runs, t.dev_attempts, t.reporter_ref, t.duplicate_of, t.tokens_used,
                (SELECT string_agg(DISTINCT r.usage->>'model', ', ') FROM runs r JOIN jobs j ON j.id = r.job_id WHERE j.ticket_id = t.id AND r.usage ? 'model') AS models
         FROM tickets t JOIN services s ON s.id = t.service_id WHERE t.id = $1",
    )
    .bind(id)
    .fetch_optional(st.orch.pool())
    .await
    .ok()
    .flatten()?;
    Some(Detail {
        state: r.get("state"),
        level: r.get("level"),
        reasons: r.get("level_reasons"),
        plan_hash: r.get("plan_hash"),
        ext: r.get("external_ref"),
        title: r.get("title"),
        branch: r.get("branch"),
        pr: r.get("pr_ref"),
        err: r.get("last_error"),
        remaining: r.get("remaining"),
        wait: r.get("wait_reason"),
        plan: r.get("plan_text"),
        diff: r.get("diff_text"),
        head: r.get("head_sha"),
        service: r.get("external_id"),
        age: r.get("age"),
        ci_runs: r.get("ci_runs"),
        attempts: r.get("dev_attempts"),
        reporter: r.get("reporter_ref"),
        duplicate_of: r.get("duplicate_of"),
        tokens: r.get("tokens_used"),
        models: r.get("models"),
    })
}

async fn steps_part(d: &Detail) -> String {
    format!(
        "<div class=\"card\" style=\"margin-bottom:1rem\">{}</div>",
        stepper(
            &d.state,
            d.branch.is_some(),
            d.pr.is_some(),
            d.head.is_some()
        )
    )
}

async fn timeline_part(st: &AppState, id: i64, d: &Detail) -> String {
    let source = st.orch.config().source_name.clone();
    format!(
        "<div class=\"card\"><h2>What happened</h2>{}</div>",
        timeline(st, id, &source, &d.service).await
    )
}

#[derive(Deserialize)]
pub struct PartQuery {
    part: Option<String>,
}

pub async fn live_fragment(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Query(q): Query<PartQuery>,
) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    match load(&st, id).await {
        Some(d) if q.part.as_deref() == Some("steps") => Html(steps_part(&d).await).into_response(),
        Some(d) if q.part.as_deref() == Some("ask") => {
            Html(ask_part(&st, id, &d.state, &sess.csrf).await).into_response()
        }
        Some(d) if q.part.as_deref() == Some("brief") => {
            Html(brief_part(&st, id, &d.state, &sess.csrf).await).into_response()
        }
        Some(d) if q.part.as_deref() == Some("wait") => Html(wait_part(&d)).into_response(),
        Some(d) if q.part.as_deref() == Some("stamp") => Html(stamp(&d)).into_response(),
        Some(d) => Html(timeline_part(&st, id, &d).await).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// What the parts of the ticket page that are drawn once (the decision, the plan, the change, the buttons) depend on.
/// The page asks for it and loads itself again when it differs. Cost: O(1) beyond loading the ticket.
fn stamp(d: &Detail) -> String {
    esc(&format!(
        "{}|{}|{}",
        d.state,
        d.plan_hash.as_deref().unwrap_or(""),
        d.pr.as_deref().unwrap_or("")
    ))
}

/// Why development has not started, when the host has no room for it. Empty otherwise.
fn wait_part(d: &Detail) -> String {
    match &d.wait {
        Some(why) if matches!(d.state.as_str(), "queued" | "developing") => format!(
            "<div class=\"card\" style=\"margin-bottom:1rem\"><h2>Waiting for room on this machine</h2>\
<p>Development has not started: {}.</p><p class=\"hint\">It starts on its own when there is room. The limits are \
<span class=\"mono\">TASKLANE_MIN_FREE_MEM_MB</span>, <span class=\"mono\">TASKLANE_MIN_FREE_DISK_GB</span> and \
<span class=\"mono\">TASKLANE_GC_HARD_GB</span>; see the operations guide.</p></div>",
            esc(why)
        ),
        _ => String::new(),
    }
}

/// The questions the agent asked at its last triage, in the order it asked them. Cost: one statement through the
/// audit index, O(log n).
async fn latest_questions(st: &AppState, id: i64) -> Vec<String> {
    let found: Option<Value> = sqlx::query_scalar::<_, Option<Value>>(
        "SELECT detail -> 'questions' FROM audit_events WHERE ticket_id = $1 AND action = 'ticket.triaged' ORDER BY id DESC LIMIT 1",
    )
    .bind(id)
    .fetch_optional(st.orch.pool())
    .await
    .ok()
    .flatten()
    .flatten();
    found
        .as_ref()
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// The card for a ticket that waits for an answer: the questions, one box, one button. The answer goes through the
/// ticket's message form, which takes it as the answer while the ticket is in `needs_info`. Pure; O(questions).
fn needs_info_card(id: i64, questions: &[String], csrf: &str) -> String {
    let list = if questions.is_empty() {
        "<p class=\"muted\" style=\"margin:.3rem 0\">The questions are in the comment the agent left on the issue.</p>".to_string()
    } else {
        format!(
            "<ol style=\"margin:.4rem 0 .8rem 1.2rem\">{}</ol>",
            questions
                .iter()
                .map(|q| format!("<li style=\"margin:.25rem 0\">{}</li>", esc(q)))
                .collect::<String>()
        )
    };
    format!(
        "<div class=\"decide\" id=\"answer-{id}\"><h2 style=\"margin:0 0 .3rem\">{} Answer the agent's question</h2>\
<p style=\"margin:.2rem 0\">The agent stopped before planning: it needs these answers first, and has not started on the change.</p>{list}\
<form method=\"post\" action=\"/tickets/{id}/message\"><input type=\"hidden\" name=\"csrf\" value=\"{}\">\
<div class=\"field\"><textarea name=\"body\" rows=\"4\" maxlength=\"10000\" required placeholder=\"Your answers, in one message\"></textarea></div>\
<div class=\"btns\"><button class=\"btn primary\" name=\"now\" value=\"0\">{} Send the answers</button></div>\
<p class=\"hint\" style=\"margin-bottom:0\">Send puts your answer on the issue and the agent plans again at once. You can also answer on GitHub.</p></form></div>",
        icon("chat"),
        esc(csrf),
        icon("check")
    )
}

/// The live part of a ticket's page that asks something of the person: the card above while the ticket waits for an
/// answer, nothing otherwise. It is polled (`data-keep`, so what is being typed is not replaced), which is how the
/// card appears the moment the agent asks, without a reload. Cost: O(1) statements.
async fn ask_part(st: &AppState, id: i64, state: &str, csrf: &str) -> String {
    if state == "needs_info" {
        needs_info_card(id, &latest_questions(st, id).await, csrf)
    } else {
        String::new()
    }
}

/// One line on where a ticket stands, for the Ask page that made it, and the answer card when it waits for one.
/// Cost: O(1) statements.
pub(super) async fn brief_part(st: &AppState, id: i64, state: &str, csrf: &str) -> String {
    let words = match state {
        "new" => "The agent is reading the issue and the code.",
        "needs_info" => "The agent has questions for you.",
        "duplicate_proposed" => "It looks like a duplicate of another ticket; a person decides.",
        "awaiting_approval" => "It has a plan and waits for a person to approve it.",
        "queued" | "developing" | "rescoring" => "The agent is working on it.",
        "failed" => "It stopped and needs a person.",
        _ => "It is moving along; the ticket's page has the details.",
    };
    format!(
        "<p class=\"small\" style=\"margin:.2rem 0 .5rem\">{} {} <a href=\"/tickets/{id}\">Open the ticket</a></p>{}",
        state_pill(state),
        esc(words),
        ask_part(st, id, state, csrf).await
    )
}

/// How much of the end of a live log is read, and how many events of it are shown.
const LIVE_TAIL_BYTES: u64 = 256 * 1024;
const LIVE_EVENTS: usize = 80;
/// A log untouched for this long is not a run in progress, whatever its last line says.
const LIVE_FRESH_SECS: u64 = 90;

/// Where the engine writes the live log of a ticket's run. Built from the numeric id only.
fn live_log_path(st: &AppState, id: i64) -> std::path::PathBuf {
    st.orch
        .config()
        .data_dir
        .join("live")
        .join(format!("t{id}.jsonl"))
}

pub async fn agent_log(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    if let Err(r) = guard(&st, &headers).await {
        return r;
    }
    let path = live_log_path(&st, id);
    let active: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM jobs WHERE ticket_id = $1 AND status = 'running')",
    )
    .bind(id)
    .fetch_one(st.orch.pool())
    .await
    .unwrap_or(false);
    let html = tokio::task::spawn_blocking(move || live_log_html(&path, active))
        .await
        .unwrap_or_default();
    Html(html).into_response()
}

fn live_log_empty() -> String {
    "<div class=\"muted small\">No agent run recorded for this ticket yet.</div>".into()
}

/// The last events of a live log as an HTML fragment. Only the end of the file is read; lines that
/// are not JSON (the cut one at the start of the window, a half-written one at the end) are skipped.
fn live_log_html(path: &std::path::Path, active: bool) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return live_log_empty();
    };
    let Ok(meta) = f.metadata() else {
        return live_log_empty();
    };
    let cut = meta.len() > LIVE_TAIL_BYTES;
    let mut raw = Vec::new();
    let read = if cut {
        f.seek(SeekFrom::Start(meta.len() - LIVE_TAIL_BYTES))
            .and_then(|_| f.take(LIVE_TAIL_BYTES).read_to_end(&mut raw))
    } else {
        f.read_to_end(&mut raw)
    };
    if read.is_err() {
        return live_log_empty();
    }
    let text = String::from_utf8_lossy(&raw);
    let mut events: Vec<Value> = text
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v.is_object())
        .collect();
    if events.len() > LIVE_EVENTS {
        events.drain(..events.len() - LIVE_EVENTS);
    }
    let idle = meta
        .modified()
        .ok()
        .and_then(|m| m.elapsed().ok())
        .map_or(u64::MAX, |d| d.as_secs());
    let last_kind = events
        .last()
        .and_then(|e| e["kind"].as_str())
        .unwrap_or("end");
    // a run is going when the orchestrator holds a running job for the ticket, or the file moved a moment ago
    let head = if last_kind != "end" && (active || idle < LIVE_FRESH_SECS) {
        "<div class=\"livehead\"><span class=\"pill ok\">running</span></div>".to_string()
    } else {
        format!(
            "<div class=\"livehead\"><span class=\"pill\">last run</span> <span class=\"muted small\">{}</span></div>",
            ago(idle.min(i64::MAX as u64) as i64)
        )
    };
    if events.is_empty() {
        return format!("{head}{}", live_log_empty());
    }
    let mut out = head;
    for e in &events {
        let kind = ["start", "say", "tool", "out", "end", "note"]
            .into_iter()
            .find(|k| e["kind"].as_str() == Some(k))
            .unwrap_or("note");
        let body: String = e["text"]
            .as_str()
            .unwrap_or("")
            .chars()
            .take(1500)
            .collect();
        let label = match kind {
            "tool" => format!(
                "<span class=\"lk\">{}</span> ",
                esc(e["tool"].as_str().unwrap_or("tool"))
            ),
            "start" => format!(
                "<span class=\"lk\">start {}</span> ",
                esc(e["role"].as_str().unwrap_or(""))
            ),
            "end" => "<span class=\"lk\">end</span> ".to_string(),
            _ => String::new(),
        };
        let bad = kind == "end" && body != "ok";
        out.push_str(&format!(
            "<div class=\"ev {kind}{}\">{label}{}</div>",
            if bad { " bad" } else { "" },
            esc(&body)
        ));
    }
    out
}

/// What the steward said about a cleanup plan, for the box next to the approval buttons. Empty for any
/// other ticket, and for a plan nobody asked the steward about.
async fn steward_box(st: &AppState, ticket_id: i64) -> String {
    let row = sqlx::query(
        "SELECT steward_status, steward_recommendation, steward_result, steward_note FROM gc_runs
         WHERE ticket_id = $1 AND steward_status IS NOT NULL ORDER BY id DESC LIMIT 1",
    )
    .bind(ticket_id)
    .fetch_optional(st.orch.pool())
    .await
    .ok()
    .flatten();
    let Some(row) = row else {
        return String::new();
    };
    let status: Option<String> = row.get("steward_status");
    let rec: Option<String> = row.get("steward_recommendation");
    let result: Option<Value> = row.get("steward_result");
    let note: Option<String> = row.get("steward_note");
    let list = |v: Option<&Value>| -> String {
        let items: Vec<String> = v
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|t| format!("<li>{}</li>", esc(t))))
                    .collect()
            })
            .unwrap_or_default();
        if items.is_empty() {
            String::new()
        } else {
            format!(
                "<ul style=\"margin:.2rem 0 .2rem 1.1rem\">{}</ul>",
                items.concat()
            )
        }
    };
    match (status.as_deref(), rec.as_deref()) {
        (Some("done"), Some(r)) => {
            let pill = match r {
                "approve" => "ok",
                "hold" => "bad",
                _ => "warn",
            };
            let a = result.as_ref().and_then(|x| x.get("answer"));
            let said = a.and_then(|x| x.get("summary")).and_then(Value::as_str).unwrap_or("");
            let raised = result
                .as_ref()
                .and_then(|x| x.get("raised_by_rule"))
                .and_then(Value::as_str)
                .map(|w| format!("<p class=\"small muted\" style=\"margin:.2rem 0\">Raised by a fixed rule: {}.</p>", esc(w)))
                .unwrap_or_default();
            format!(
                "<div class=\"steward\" style=\"margin:.5rem 0\"><p style=\"margin:.2rem 0\"><strong>Steward:</strong> <span class=\"pill {pill}\">{}</span> <span class=\"small muted\">advice only, you decide</span></p><p style=\"margin:.2rem 0\">{}</p>{raised}{}{}</div>",
                esc(r),
                esc(said),
                list(a.and_then(|x| x.get("risks"))),
                list(a.and_then(|x| x.get("questions")))
            )
        }
        (Some("pending"), _) => "<p class=\"small muted\">The steward is still reading this plan.</p>".into(),
        (Some("unavailable"), _) => format!(
            "<p class=\"small muted\" style=\"margin:.5rem 0\">No steward review was available{}.</p>",
            note.map(|n| format!(" ({})", esc(&n))).unwrap_or_default()
        ),
        _ => String::new(),
    }
}

/// What a diff touches: files, added lines, removed lines. The `+++` and `---` lines of a file header are not counted
/// (a removed line that starts with `--` is). Cost: one pass over the text, O(n).
fn diff_stats(diff: &str) -> (usize, usize, usize) {
    let (mut files, mut add, mut del, mut header) = (0, 0, 0, false);
    for l in diff.lines() {
        if l.starts_with("diff --git ") {
            files += 1;
            header = true;
        } else if l.starts_with("@@") {
            header = false;
        } else if header {
            continue;
        } else if l.starts_with('+') {
            add += 1;
        } else if l.starts_with('-') {
            del += 1;
        }
    }
    (files, add, del)
}

/// The line of a plan that names its risk, if the planner wrote one ("Risk: ..."). Cost: O(n).
fn risk_line(plan: &str) -> Option<&str> {
    plan.lines()
        .map(str::trim)
        .find(|l| l.len() > 5 && l[..5].eq_ignore_ascii_case("risk:"))
}

/// A card made by one of the functions below, as a section that is closed until opened (or open when `open`). A card
/// that does not have the expected shape, or is empty, is returned as it was. Cost: O(len).
fn fold(card: String, open: bool) -> String {
    const HEAD: &str = "<div class=\"card\" style=\"margin:1rem 0\"><h2>";
    let Some(rest) = card.strip_prefix(HEAD) else {
        return card;
    };
    let Some((title, body)) = rest.split_once("</h2>") else {
        return card;
    };
    let Some(body) = body.trim_end().strip_suffix("</div>") else {
        return card;
    };
    format!(
        "<details class=\"fold\"{}><summary>{title}</summary><div class=\"in\">{body}</div></details>",
        if open { " open" } else { "" }
    )
}

/// What the words of a decision mean, for a person who has not met them. Static text.
const GLOSSARY: &str = "<details class=\"gloss\"><summary>What do these terms mean?</summary><dl>\
<dt>Level 2 and 3</dt><dd>The change touches something sensitive, so a person approves it. Level 3 is for the owner only.</dd>\
<dt>Database migration</dt><dd>The change alters the structure of a database. It is hard to undo once it has run in production.</dd>\
<dt>Protected path</dt><dd>A folder or file the agent may not change without your approval.</dd>\
<dt>The exact change</dt><dd>You approve this diff. If the agent changes it, you are asked again.</dd></dl></details>";

pub async fn detail(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Some(d) = load(&st, id).await else {
        let b = format!(
            "{}<div class=\"card\">{}</div>",
            head(
                "Not found",
                "",
                "<a class=\"btn\" href=\"/tickets\">Open tickets</a>"
            ),
            empty("search", "There is no such ticket.")
        );
        return (
            StatusCode::NOT_FOUND,
            render(&st, &sess.csrf, "tickets", "Not found", &b).await,
        )
            .into_response();
    };
    let source = st.orch.config().source_name.clone();
    let issue_link = if source == "github" {
        format!("https://github.com/{}/issues/{}", d.service, d.ext)
    } else {
        String::new()
    };
    let pr_link = match (&d.pr, source.as_str()) {
        (Some(p), "github") => format!("https://github.com/{}/pull/{}", d.service, p),
        _ => String::new(),
    };
    let title = d
        .title
        .clone()
        .unwrap_or_else(|| format!("Issue #{}", d.ext));
    let mut actions = String::new();
    if !issue_link.is_empty() {
        actions.push_str(&format!(
            "<a class=\"btn\" href=\"{}\" target=\"_blank\" rel=\"noopener\">{} Issue</a>",
            esc(&issue_link),
            icon("external")
        ));
    }
    actions.push_str(&format!(
        "<a class=\"btn\" href=\"/map?ticket={id}\">{} Show on map</a>",
        icon("network")
    ));
    if !pr_link.is_empty() {
        actions.push_str(&format!(
            "<a class=\"btn\" href=\"{}\" target=\"_blank\" rel=\"noopener\">{} Pull request</a>",
            esc(&pr_link),
            icon("merge")
        ));
    }
    let mut b = format!(
        "<div class=\"crumbs\"><a href=\"/tickets\">Tickets</a> / {} #{}</div>",
        esc(&d.service),
        esc(&d.ext)
    );
    b.push_str(&head(
        &title,
        &format!("{} {}", state_pill(&d.state), level_pill(d.level)),
        &actions,
    ));

    b.push_str(&format!(
        "<div data-watch=\"/fragments/ticket/{id}?part=stamp\" data-stamp=\"{}\" hidden></div>",
        stamp(&d)
    ));
    b.push_str(&format!(
        "<div data-live=\"/fragments/ticket/{id}?part=steps\" data-every=\"4000\">{}</div>",
        steps_part(&d).await
    ));
    b.push_str(&format!(
        "<div data-live=\"/fragments/ticket/{id}?part=wait\" data-every=\"4000\">{}</div>",
        wait_part(&d)
    ));
    // what the agent asks of the person: the card appears the moment it asks, without a reload
    b.push_str(&format!(
        "<div data-live=\"/fragments/ticket/{id}?part=ask\" data-every=\"4000\" data-keep>{}</div>",
        ask_part(&st, id, &d.state, &sess.csrf).await
    ));
    // decision
    let mut gated = false;
    let mut decide_again = String::new();
    if d.state == "awaiting_approval" {
        if let Some(h) = &d.plan_hash {
            let is_diff = d.diff.is_some();
            let what = if is_diff {
                "the exact change shown below"
            } else {
                "this plan"
            };
            let no_reasons = d.reasons.as_array().map(|a| a.is_empty()).unwrap_or(true);
            // A change that needs care is read before it is approved: the button turns on once the end of the change has
            // been on screen. The script does that; without it the button works at once.
            gated = is_diff && (d.level.is_some_and(|l| l >= 2) || !no_reasons);
            let summary = match &d.diff {
                Some(df) => {
                    let (files, add, del) = diff_stats(df);
                    format!(
                        "<p class=\"sum\">{files} file{}, <span class=\"add-n\">+{add}</span> <span class=\"del-n\">\u{2212}{del}</span></p>",
                        if files == 1 { "" } else { "s" }
                    )
                }
                None => "<p class=\"sum\">A plan. No code has been written yet.</p>".to_string(),
            };
            let risk = d
                .plan
                .as_deref()
                .and_then(risk_line)
                .map(|r| format!("<p class=\"risk\">{}</p>", esc(r)))
                .unwrap_or_default();
            let steward = steward_box(&st, id).await;
            let form = |first: bool| {
                format!(
                    "<form method=\"post\" action=\"/tickets/{id}/decide\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><input type=\"hidden\" name=\"plan_hash\" value=\"{}\">\
<div class=\"btns\"><button class=\"btn ok\" name=\"decision\" value=\"approve\"{}>{} Approve</button><button class=\"btn danger\" name=\"decision\" value=\"reject\" data-confirm=\"Reject this ticket? It will be closed.\">{} Reject</button>{}</div></form>",
                    sess.csrf,
                    esc(h),
                    if first && gated { " data-gate=\"change-end\"" } else { "" },
                    icon("check"),
                    icon("x"),
                    if first && gated { "<span class=\"gate\" data-gate-hint hidden>Read the change below to turn Approve on.</span>" } else { "" }
                )
            };
            b.push_str(&format!(
                "<div class=\"decide\"><h2 style=\"margin:0 0 .3rem\">{} Approve {}?</h2>{summary}{risk}\
<p style=\"margin:.2rem 0\">Approving applies to <strong>{what}</strong>{}. If it changes, you will be asked again.</p>{}{steward}{}\
<p class=\"hint\" style=\"margin-bottom:0\">Reference <span class=\"mono\">{}</span></p>{GLOSSARY}</div>",
                icon("shield"),
                if is_diff { "this change" } else { "this plan" },
                if d.level == Some(3) { " (level 3: owner only)" } else { "" },
                if no_reasons { String::new() } else { format!("<p style=\"margin:.3rem 0\">Why a person is needed: {}</p>", chips_of(&d.reasons)) },
                form(true),
                esc(&h[..12.min(h.len())])
            ));
            if gated {
                decide_again = format!(
                    "<div class=\"decide slim\"><p class=\"small\" style=\"margin:0 0 .4rem\"><strong>You have read the change.</strong> Approve it?</p>{}</div>",
                    form(false)
                );
            }
        }
    }
    if d.state == "duplicate_proposed" {
        b.push_str(&format!(
            "<div class=\"decide\"><h2 style=\"margin:0 0 .3rem\">{} Is this a duplicate?</h2><p style=\"margin:.2rem 0\">It looks like ticket <strong>#{}</strong> in the same repository. Nothing happens until a person answers.</p>\
<form method=\"post\" action=\"/tickets/{id}/duplicate\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><div class=\"btns\"><button class=\"btn ok\" name=\"action\" value=\"confirm\">{} Yes, close it as a duplicate</button><button class=\"btn\" name=\"action\" value=\"reject\">No, handle it as a new ticket</button></div></form></div>",
            icon("shield"),
            esc(d.duplicate_of.as_deref().unwrap_or("?")),
            sess.csrf,
            icon("check")
        ));
    }
    if d.state == "failed"
        && d.err
            .as_deref()
            .is_some_and(|e| e.starts_with(tasklane_orchestrator::NOTHING_TO_CHANGE))
    {
        b.push_str(&format!(
            "<div class=\"decide\"><h2 style=\"margin:0 0 .3rem\">{} Nothing needed changing</h2><p style=\"margin:.2rem 0\">{}</p>\
<form method=\"post\" action=\"/tickets/{id}/retry\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><div class=\"btns\"><button class=\"btn primary\" name=\"action\" value=\"done\" data-confirm=\"Close the issue as done?\">{} It is done: close the issue</button><button class=\"btn\" name=\"action\" value=\"retry\">Try again</button><button class=\"btn danger\" name=\"action\" value=\"close\" data-confirm=\"Close this ticket for good?\">Close the ticket only</button></div></form></div>",
            icon("check"),
            esc(d.err.as_deref().unwrap_or("")),
            sess.csrf,
            icon("check")
        ));
    } else if d.state == "failed" {
        b.push_str(&format!(
            "<div class=\"decide bad\"><h2 style=\"margin:0 0 .3rem\">{} This ticket stopped</h2><p style=\"margin:.2rem 0\">{}</p>\
<form method=\"post\" action=\"/tickets/{id}/retry\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><div class=\"btns\"><button class=\"btn primary\" name=\"action\" value=\"retry\">{} Try again</button><button class=\"btn danger\" name=\"action\" value=\"close\" data-confirm=\"Close this ticket for good?\">Close it</button></div></form></div>",
            icon("alert"),
            esc(d.err.as_deref().unwrap_or("No reason was recorded.")),
            sess.csrf,
            icon("refresh")
        ));
    }
    if d.state == "merged" {
        if let Some(left) = d.remaining.as_deref() {
            b.push_str(&format!(
                "<div class=\"decide\"><h2 style=\"margin:0 0 .3rem\">{} Merged, but not finished</h2><p class=\"muted\" style=\"margin:.2rem 0 .6rem\">The change is in the repository. The developer says something is left for a person, so the issue stays open. When it is done, press the button: the issue is closed and the ticket moves to Done. (Closing the issue on the ticket source does the same.)</p><div class=\"muted\" style=\"white-space:pre-wrap;margin-bottom:.8rem\">{}</div>\
<form method=\"post\" action=\"/tickets/{id}/retry\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><div class=\"btns\"><button class=\"btn primary\" name=\"action\" value=\"done\" data-confirm=\"Close the issue as done?\">{} It is done: close the issue</button></div></form></div>",
                icon("alert"),
                esc(left),
                sess.csrf,
                icon("check")
            ));
        }
    }
    let closed = matches!(
        d.state.as_str(),
        "merged" | "closed_done" | "closed_rejected" | "closed_stale" | "closed_duplicate"
    );
    // The secondary controls come after the plan and the change, each folded. The log is open while a run goes on and
    // the delivery card is open once there is something to release.
    let mut folds = String::new();
    if !closed
        || tokio::fs::try_exists(live_log_path(&st, id))
            .await
            .unwrap_or(false)
    {
        let open = matches!(d.state.as_str(), "developing" | "rescoring" | "reviewing");
        folds.push_str(&format!(
            "<details class=\"fold\"{}><summary>Live agent log</summary><div class=\"in\"><div class=\"livelog\" data-live=\"/tickets/{id}/live\" data-every=\"2000\" data-now></div></div></details>",
            if open { " open" } else { "" }
        ));
    }
    if !closed {
        folds.push_str(&fold(
            order_card(&st, id, &sess.csrf, &sess.role).await,
            false,
        ));
        folds.push_str(&fold(
            message_card(&st, id, &d.state, &sess.csrf).await,
            false,
        ));
    }
    folds.push_str(&fold(
        delivery_card(&st, id, &d.state, &d.service, &source, &sess.csrf).await,
        matches!(d.state.as_str(), "merged" | "merge_ready"),
    ));
    // layout
    b.push_str("<div class=\"grid g21\"><div>");
    if let Some(plan) = &d.plan {
        b.push_str(&format!("<div class=\"card\" style=\"margin-bottom:1rem\"><h2>Plan</h2><div class=\"prewrap\">{}</div></div>", esc(plan)));
    }
    if let Some(diff) = &d.diff {
        let shown = render_diff(diff);
        let shown = if shown.is_empty() {
            format!("<div class=\"prewrap\">{}</div>", esc(diff))
        } else {
            shown
        };
        b.push_str(&format!(
            "<div class=\"card\" style=\"margin-bottom:1rem\"><h2>The change</h2>{shown}</div>"
        ));
    }
    if d.plan.is_none() && d.diff.is_none() {
        b.push_str(&format!(
            "<div class=\"card\" style=\"margin-bottom:1rem\">{}</div>",
            empty(
                "file",
                "No plan yet. It appears once the ticket is planned."
            )
        ));
    }
    if gated {
        b.push_str("<div id=\"change-end\" aria-hidden=\"true\"></div>");
        b.push_str(&decide_again);
    }
    b.push_str(&folds);
    b.push_str(&format!("</div><div><div data-live=\"/fragments/ticket/{id}?part=timeline\" data-every=\"4000\">{}</div>", timeline_part(&st, id, &d).await));
    b.push_str(&format!(
        "<div class=\"card\" style=\"margin-top:1rem\"><h2>Details</h2><dl class=\"kv\"><dt>Repository</dt><dd>{}</dd><dt>Issue</dt><dd>#{}</dd><dt>Opened</dt><dd>{}</dd><dt>Reported by</dt><dd>{}</dd><dt>Branch</dt><dd class=\"mono\">{}</dd><dt>Attempts</dt><dd>{} development, {} CI</dd><dt>Model tokens</dt><dd>{}</dd><dt>Model</dt><dd>{}</dd></dl></div>",
        esc(&d.service),
        esc(&d.ext),
        ago(d.age),
        esc(d.reporter.as_deref().unwrap_or("on the ticket source")),
        esc(d.branch.as_deref().unwrap_or("-")),
        d.attempts,
        d.ci_runs,
        d.tokens,
        esc(d.models.as_deref().unwrap_or("not reported yet"))
    ));
    b.push_str("</div></div>");
    render(&st, &sess.csrf, "tickets", &title, &b)
        .await
        .into_response()
}

#[derive(Deserialize)]
pub struct ListQuery {
    view: Option<String>,
    q: Option<String>,
    page: Option<u32>,
    /// One repository's tickets only: the id of the service. Anything that is not a number means all.
    repo: Option<String>,
}

const PER_PAGE: u32 = 25;

/// A ticket's state as the list shows it: a merged ticket that still leaves work for a person is `merged_open`.
const STATE_EXPR: &str = "(CASE WHEN t.state = 'merged' AND t.remaining IS NOT NULL THEN 'merged_open' ELSE t.state END)";

/// The states a view of the list shows; none means every state.
fn view_states(view: &str) -> &'static [&'static str] {
    match view {
        "open" => &[
            "new",
            "needs_info",
            "duplicate_proposed",
            "triaged",
            "awaiting_approval",
            "queued",
            "developing",
            "rescoring",
            "pr_open",
            "ci_running",
            "reviewing",
            "merge_ready",
            "failed",
            "stopped",
            "merged_open",
        ],
        "you" => &[
            "awaiting_approval",
            "failed",
            "duplicate_proposed",
            "merged_open",
        ],
        "working" => &[
            "new",
            "needs_info",
            "duplicate_proposed",
            "triaged",
            "queued",
            "developing",
            "rescoring",
            "pr_open",
            "ci_running",
            "reviewing",
            "merge_ready",
        ],
        "done" => &[
            "merged",
            "closed_done",
            "closed_stale",
            "closed_duplicate",
            "closed_rejected",
        ],
        "failed" => &["failed"],
        _ => &[],
    }
}

/// The repositories that have tickets, each with its number of tickets in the chosen view.
async fn repos_with_tickets(st: &AppState, states: &[String]) -> Vec<(i64, String, i64)> {
    sqlx::query_as(&format!(
        "SELECT s.id, s.external_id, count(*) FILTER (WHERE cardinality($1::text[]) = 0 OR {STATE_EXPR} = ANY($1))
         FROM services s JOIN tickets t ON t.service_id = s.id
         WHERE NOT s.archived AND NOT (s.hidden OR s.external_id = ANY($2))
         GROUP BY s.id, s.external_id ORDER BY lower(s.external_id)"
    ))
    .bind(states)
    .bind(super::repos::hidden_repos())
    .fetch_all(st.orch.pool())
    .await
    .unwrap_or_default()
}

/// A repository's short name (`repo` of `owner/repo`), or the whole name when two share the short one.
fn short_repo<'a>(name: &'a str, all: &[(i64, String, i64)]) -> &'a str {
    let short = |n: &'a str| n.rsplit('/').next().unwrap_or(n);
    let mine = short(name);
    if all
        .iter()
        .filter(|(_, n, _)| n.rsplit('/').next() == Some(mine))
        .count()
        > 1
    {
        name
    } else {
        mine
    }
}

pub async fn list(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<ListQuery>,
) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    // Without a choice the list shows what is still open: a ticket that is merged or closed has left it.
    let view = q
        .view
        .as_deref()
        .filter(|v| matches!(*v, "all" | "you" | "working" | "done" | "failed"))
        .unwrap_or("open");
    let states = view_states(view);
    let needle =
        q.q.as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!("%{}%", like_literal(s)));
    let states_v = states.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let repos = repos_with_tickets(&st, &states_v).await;
    // a repository that has no tickets (or does not exist) is the same as no choice
    let repo = q
        .repo
        .as_deref()
        .and_then(|r| r.parse::<i64>().ok())
        .filter(|id| repos.iter().any(|(r, _, _)| r == id));
    // a cleanup plan the steward is still reading is not shown yet (see `steward::pending_sql`)
    let pending = tasklane_orchestrator::steward::pending_sql();
    let total: i64 = sqlx::query_scalar(&format!(
        "SELECT count(*) FROM tickets t JOIN services s ON s.id = t.service_id
         WHERE NOT s.archived AND (cardinality($1::text[]) = 0 OR {STATE_EXPR} = ANY($1))
           AND ($2::text IS NULL OR t.title ILIKE $2 OR t.external_ref ILIKE $2 OR s.external_id ILIKE $2)
           AND ($3::bigint IS NULL OR s.id = $3)
           AND NOT (s.hidden OR s.external_id = ANY($4)) AND NOT ({pending})"
    ))
    .bind(&states_v)
    .bind(needle.as_deref())
    .bind(repo)
    .bind(super::repos::hidden_repos())
    .fetch_one(st.orch.pool())
    .await
    .unwrap_or(0);
    let pages = ((total + i64::from(PER_PAGE) - 1) / i64::from(PER_PAGE)).max(1) as u32;
    let page = q.page.filter(|p| *p >= 1).unwrap_or(1).min(pages);
    let rows = sqlx::query(&format!(
        "SELECT t.id, {STATE_EXPR} AS state, t.level, t.external_ref, coalesce(t.title,'') AS title, s.external_id, extract(epoch FROM now()-t.updated_at)::bigint AS secs
         FROM tickets t JOIN services s ON s.id = t.service_id
         WHERE NOT s.archived AND (cardinality($1::text[]) = 0 OR {STATE_EXPR} = ANY($1))
           AND ($2::text IS NULL OR t.title ILIKE $2 OR t.external_ref ILIKE $2 OR s.external_id ILIKE $2)
           AND ($5::bigint IS NULL OR s.id = $5)
           AND NOT (s.hidden OR s.external_id = ANY($6)) AND NOT ({pending})
         ORDER BY t.updated_at DESC, t.id DESC LIMIT $3 OFFSET $4"
    ))
    .bind(&states_v)
    .bind(needle.as_deref())
    .bind(i64::from(PER_PAGE))
    .bind(i64::from(page - 1) * i64::from(PER_PAGE))
    .bind(repo)
    .bind(super::repos::hidden_repos())
    .fetch_all(st.orch.pool())
    .await
    .unwrap_or_default();
    // the chosen repository stays chosen across the tabs and the pages
    let repo_arg = repo.map(|id| format!("&repo={id}")).unwrap_or_default();
    // each tab says how many tickets it holds, so an empty one need not be opened to find out
    let by_state: Vec<(String, i64)> = sqlx::query_as(&format!(
        "SELECT {STATE_EXPR}, count(*) FROM tickets t JOIN services s ON s.id = t.service_id
         WHERE NOT s.archived AND ($1::bigint IS NULL OR s.id = $1)
           AND NOT (s.hidden OR s.external_id = ANY($2)) AND NOT ({pending}) GROUP BY {STATE_EXPR}"
    ))
    .bind(repo)
    .bind(super::repos::hidden_repos())
    .fetch_all(st.orch.pool())
    .await
    .unwrap_or_default();
    let held = |key: &str| -> i64 {
        let states = view_states(key);
        by_state
            .iter()
            .filter(|(s, _)| states.is_empty() || states.contains(&s.as_str()))
            .map(|(_, n)| n)
            .sum()
    };
    let tab = |key: &str, label: &str| {
        format!(
            "<a class=\"btn small{}\" href=\"/tickets?view={key}{repo_arg}\">{label} ({})</a>",
            if key == view { " primary" } else { "" },
            held(key)
        )
    };
    let chosen = repo.and_then(|id| repos.iter().find(|(r, _, _)| *r == id));
    let mut b = head(
        "Tickets",
        &format!(
            "{} {}",
            match chosen {
                Some((_, name, _)) => format!("The issues of {}.", esc(name)),
                None => "Every issue tasklane picked up.".to_string(),
            },
            match view {
                "open" => "Open: still in work or waiting for a person. A ticket that is merged or closed moves to Done.",
                "you" => "Needs you: these wait for a person's decision.",
                "working" => "In progress: tasklane is working on these.",
                "done" => "Done: merged or closed. Nothing more happens to these.",
                "failed" => "Failed: these stopped and wait for Try again or Close it.",
                _ => "All: open and finished together.",
            }
        ),
        &format!(
            "{}{}{}{}{}{}",
            tab("open", "Open"),
            tab("you", "Needs you"),
            tab("working", "In progress"),
            tab("failed", "Failed"),
            tab("done", "Done"),
            tab("all", "All")
        ),
    );
    // The choice of repository is offered once there is more than one to choose from. It applies as
    // soon as it is made; without the script, the Search button applies it.
    let mut pick = String::new();
    if repos.len() > 1 {
        pick.push_str(&format!(
            "<select name=\"repo\" aria-label=\"Repository\" data-submit-on-change><option value=\"\">All repositories ({})</option>",
            repos.iter().map(|(_, _, n)| n).sum::<i64>()
        ));
        for (id, name, n) in &repos {
            pick.push_str(&format!(
                "<option value=\"{id}\"{}>{} ({n})</option>",
                if repo == Some(*id) { " selected" } else { "" },
                esc(short_repo(name, &repos))
            ));
        }
        pick.push_str("</select>");
    }
    b.push_str(&format!(
        "<form method=\"get\" action=\"/tickets\" class=\"row\" style=\"margin-bottom:1rem\"><input type=\"hidden\" name=\"view\" value=\"{}\">{pick}<input type=\"text\" name=\"q\" value=\"{}\" placeholder=\"{}\" aria-label=\"Search\"><div class=\"row tight\"><button class=\"btn\">{} Search</button></div></form>",
        esc(view),
        esc(q.q.as_deref().unwrap_or("")),
        if chosen.is_some() { "Search by title or number" } else { "Search by title, number or repository" },
        icon("search")
    ));
    if rows.is_empty() {
        let search = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let text = match (search, view) {
            (Some(s), v) if v != "all" => {
                // a search of one tab says so when the ticket is in another
                let elsewhere: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM tickets t JOIN services s ON s.id = t.service_id
                     WHERE NOT s.archived AND ($1::bigint IS NULL OR s.id = $1)
                       AND (t.title ILIKE $2 OR t.external_ref ILIKE $2 OR s.external_id ILIKE $2)
                       AND NOT (s.hidden OR s.external_id = ANY($3))",
                )
                .bind(repo)
                .bind(needle.as_deref())
                .bind(super::repos::hidden_repos())
                .fetch_one(st.orch.pool())
                .await
                .unwrap_or(0);
                if elsewhere > 0 {
                    format!(
                        "No tickets match in this list. <a href=\"/tickets?view=all{repo_arg}&q={}\">{elsewhere} in All</a>.",
                        url_encode(s)
                    )
                } else {
                    "No tickets match.".to_string()
                }
            }
            (Some(_), _) => "No tickets match.".to_string(),
            (None, "open") if held("done") > 0 => format!(
                "Nothing is open. The tickets that are merged or closed are under <a href=\"/tickets?view=done{repo_arg}\">Done</a>."
            ),
            (None, "open") => "Nothing is open.".to_string(),
            (None, _) => "No tickets in this list.".to_string(),
        };
        b.push_str(&format!(
            "<div class=\"card\">{}</div>",
            empty("list", &text)
        ));
    } else {
        // with one repository chosen, its name on every row says nothing
        b.push_str(&format!(
            "<div class=\"card flush\"><div class=\"scroll\"><table class=\"stack\"><thead><tr><th>Ticket</th>{}<th>State</th><th>Level</th><th>Updated</th></tr></thead><tbody>",
            if chosen.is_some() { "" } else { "<th>Repository</th>" }
        ));
        for r in rows {
            let id: i64 = r.get("id");
            let title: String = r.get("title");
            let ext: String = r.get("external_ref");
            let state: String = r.get("state");
            // on a finished ticket nobody decides anything any more, so its level is left out
            let level = if view_states("done").contains(&state.as_str()) {
                String::new()
            } else {
                level_pill(r.get("level"))
            };
            let repo_cell = if chosen.is_some() {
                String::new()
            } else {
                let name: String = r.get("external_id");
                format!("<td class=\"nw\">{}</td>", esc(short_repo(&name, &repos)))
            };
            b.push_str(&format!(
                "<tr><td><a href=\"/tickets/{id}\"><strong>{}</strong></a> <span class=\"muted\">#{}</span></td>{repo_cell}<td>{}</td><td>{}</td><td class=\"muted nw\">{}</td></tr>",
                if title.is_empty() { "(no title)".to_string() } else { esc(&title) },
                esc(&ext),
                state_pill(&state),
                level,
                ago(r.get("secs"))
            ));
        }
        b.push_str("</tbody></table></div></div>");
        let search = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty());
        b.push_str(&pager(
            &format!(
                "/tickets?view={}{repo_arg}{}",
                url_encode(view),
                search
                    .map(|s| format!("&q={}", url_encode(s)))
                    .unwrap_or_default()
            ),
            page,
            pages,
            total,
            PER_PAGE,
        ));
    }
    render(&st, &sess.csrf, "tickets", "Tickets", &b)
        .await
        .into_response()
}

#[derive(Deserialize)]
pub struct DecideIn {
    csrf: String,
    plan_hash: String,
    decision: String,
}

async fn message(
    st: &AppState,
    csrf: &str,
    status: StatusCode,
    title: &str,
    text: &str,
    back: &str,
) -> Response {
    let b = format!(
        "{}<div class=\"card\"><p>{}</p><a class=\"btn ghost\" href=\"{}\">Back</a></div>",
        head(title, "", ""),
        esc(text),
        esc(back)
    );
    (status, render(st, csrf, "tickets", title, &b).await).into_response()
}

pub async fn decide_form(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<DecideIn>,
) -> Response {
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    let decision = if f.decision == "approve" {
        Decision::Approve
    } else {
        Decision::Reject
    };
    let who = match guard(&st, &headers).await {
        Ok(s) => s.principal(),
        Err(r) => return r,
    };
    match decide(st.orch.pool(), id, &who, "console", decision, &f.plan_hash).await {
        Ok(_) => redirect(&format!("/tickets/{id}")),
        Err(e) => {
            message(
                &st,
                &f.csrf,
                StatusCode::CONFLICT,
                "That did not go through",
                &e.to_string(),
                &format!("/tickets/{id}"),
            )
            .await
        }
    }
}

#[derive(Deserialize)]
pub struct RetryIn {
    csrf: String,
    action: String,
}

#[derive(Deserialize)]
pub struct PromoteIn {
    csrf: String,
    bump: String,
}

/// Start the repository's promote workflow for a merged ticket: the same press as "Run workflow" on
/// the source. Only an owner or an approver may do it, because it ends in a production release.
pub async fn promote_form(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<PromoteIn>,
) -> Response {
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let back = format!("/tickets/{id}");
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT s.external_id, t.state FROM tickets t JOIN services s ON s.id = t.service_id WHERE t.id = $1",
    )
    .bind(id)
    .fetch_optional(st.orch.pool())
    .await
    .ok()
    .flatten();
    let outcome = match row {
        _ if !matches!(sess.role.as_str(), "owner" | "team_approver") => {
            Err("you are not registered as an approver".to_string())
        }
        None => Err("this ticket was not found".to_string()),
        Some((_, state)) if state != "merged" => {
            Err("only a merged change can be released from here".to_string())
        }
        Some((service, _)) => st
            .orch
            .promote_release(
                &service,
                &f.bump,
                &format!("{}:{}", sess.channel, sess.reference),
            )
            .await
            .map_err(|e| e.to_string()),
    };
    match outcome {
        Ok(()) => {
            message(
                &st,
                &f.csrf,
                StatusCode::OK,
                "The release has started",
                "The promote workflow is running on GitHub. It checks the branch, makes the version tag and starts the production deploy. Watch it under Actions on the repository.",
                &back,
            )
            .await
        }
        Err(e) => {
            message(
                &st,
                &f.csrf,
                StatusCode::CONFLICT,
                "The release did not start",
                &e,
                &back,
            )
            .await
        }
    }
}

pub async fn duplicate_form(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<RetryIn>,
) -> Response {
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    let who = match guard(&st, &headers).await {
        Ok(s) => s.principal(),
        Err(r) => return r,
    };
    let confirm = f.action == "confirm";
    match resolve_duplicate(st.orch.pool(), id, &who, confirm).await {
        Ok(_) => {
            st.orch
                .say_on(
                    id,
                    if confirm {
                        "A person confirmed that this is a duplicate; it is closed here."
                    } else {
                        "A person said this is not a duplicate; it goes on as a new ticket."
                    },
                )
                .await;
            redirect(&format!("/tickets/{id}"))
        }
        Err(e) => {
            message(
                &st,
                &f.csrf,
                StatusCode::CONFLICT,
                "That did not go through",
                &e.to_string(),
                &format!("/tickets/{id}"),
            )
            .await
        }
    }
}

pub async fn retry_form(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<RetryIn>,
) -> Response {
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let who = sess.principal();
    let outcome = if f.action == "done" && !matches!(sess.role.as_str(), "owner" | "team_approver")
    {
        Err("you are not registered as an approver".to_string())
    } else if f.action == "done" {
        st.orch
            .close_issue_done(id)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    } else {
        retry_or_close(st.orch.pool(), id, &who, f.action == "close")
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    };
    match outcome {
        Ok(_) => redirect(&format!("/tickets/{id}")),
        Err(e) => {
            message(
                &st,
                &f.csrf,
                StatusCode::CONFLICT,
                "That did not go through",
                &e,
                &format!("/tickets/{id}"),
            )
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_review_shows_what_was_not_checked_next_to_its_notes() {
        let note = |d: Value| describe_event_full("ticket.reviewed", &d).3;
        assert_eq!(
            note(
                serde_json::json!({"verdict": "approve", "notes": "fine", "not_checked": ["not run", "no data"]})
            ),
            "fine Not checked: not run; no data"
        );
        assert_eq!(
            note(serde_json::json!({"verdict": "approve", "notes": "fine", "not_checked": []})),
            "fine"
        );
        assert_eq!(note(serde_json::json!({"verdict": "approve"})), "");
        assert_eq!(
            note(
                serde_json::json!({"verdict": "changes", "notes": "x", "split": {"standards": "approve", "spec": "changes"}})
            ),
            "Standards: approve, specification: changes. x"
        );
    }

    #[test]
    fn an_ai_tool_is_named_by_the_label_of_its_token_and_the_label_is_escaped() {
        let said = |action: &str, d: Value| describe_event(action, &d).0;
        assert_eq!(
            said(
                "mcp.call",
                serde_json::json!({"tool": "create_ticket", "ok": true, "token": 4, "label": "manager laptop"})
            ),
            "the AI tool “manager laptop” used create_ticket"
        );
        assert_eq!(
            said(
                "mcp.call",
                serde_json::json!({"tool": "get_ticket", "ok": false, "label": ""})
            ),
            "an AI tool tried get_ticket and it did not work"
        );
        assert_eq!(
            said("mcp.call", serde_json::json!({"tool": "x", "ok": true})),
            "an AI tool used x"
        );
        assert_eq!(
            said(
                "mcp.call",
                serde_json::json!({"tool": "x", "ok": true, "label": "<b>&</b>"})
            ),
            "the AI tool “&lt;b&gt;&amp;&lt;/b&gt;” used x"
        );
        assert_eq!(
            said(
                "mcp.token_created",
                serde_json::json!({"label": "work laptop"})
            ),
            "Made a token for an AI tool “work laptop”"
        );
        assert_eq!(
            said(
                "mcp.ticket_created",
                serde_json::json!({"label": "manager laptop"})
            ),
            "Made through MCP by the AI tool “manager laptop”"
        );
    }

    fn live_file(lines: &[String]) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t1.jsonl");
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        (dir, path)
    }

    fn ev(kind: &str, text: &str) -> String {
        serde_json::json!({"at": 1.0, "kind": kind, "text": text}).to_string()
    }

    #[test]
    fn the_live_log_escapes_what_the_agent_wrote() {
        let (_d, p) = live_file(&[
            ev("say", "<script>alert(1)</script>"),
            serde_json::json!({"at": 1.0, "kind": "tool", "tool": "<b>Bash</b>", "text": "ls & \"x\""})
                .to_string(),
        ]);
        let h = live_log_html(&p, false);
        assert!(!h.contains("<script>") && !h.contains("<b>Bash"), "{h}");
        assert!(h.contains("&lt;script&gt;alert(1)&lt;/script&gt;"), "{h}");
        assert!(h.contains("&lt;b&gt;Bash&lt;/b&gt;") && h.contains("ls &amp; &quot;x&quot;"));
        assert!(h.contains("class=\"ev say\"") && h.contains("class=\"ev tool\""));
    }

    #[test]
    fn the_live_log_shows_the_last_80_events_and_skips_bad_lines() {
        let mut lines: Vec<String> = (0..120)
            .map(|i| ev("say", &format!("event-{i}.")))
            .collect();
        lines.insert(100, "not json at all".into());
        lines.push("{\"kind\":\"say\",\"text\":\"half writ".into());
        let (_d, p) = live_file(&lines);
        let h = live_log_html(&p, false);
        assert_eq!(h.matches("class=\"ev say\"").count(), 80, "{h}");
        assert!(h.contains("event-119.") && h.contains("event-40.") && !h.contains("event-39."));
        assert!(!h.contains("not json") && !h.contains("half writ"));
    }

    #[test]
    fn the_live_log_reads_only_the_end_of_a_big_file() {
        let big = "x".repeat(1000);
        let lines: Vec<String> = (0..1000)
            .map(|i| ev("out", &format!("{big}{i}.")))
            .collect();
        let (_d, p) = live_file(&lines);
        assert!(std::fs::metadata(&p).unwrap().len() > LIVE_TAIL_BYTES);
        let h = live_log_html(&p, false);
        assert_eq!(h.matches("class=\"ev out\"").count(), 80);
        assert!(h.contains("999."));
    }

    #[test]
    fn the_live_log_says_running_only_while_the_run_is_open_and_fresh() {
        let (_d, p) = live_file(&[ev("start", "go"), ev("say", "working")]);
        let h = live_log_html(&p, false);
        assert!(h.contains("pill ok\">running"), "{h}");
        assert!(!h.contains("last run"));

        let (_d, p) = live_file(&[ev("say", "done"), ev("end", "ok")]);
        let h = live_log_html(&p, false);
        assert!(h.contains("last run") && !h.contains("running"), "{h}");
        assert!(h.contains("class=\"ev end\""));

        let (_d, p) = live_file(&[ev("end", "timeout")]);
        assert!(live_log_html(&p, false).contains("class=\"ev end bad\""));

        // an open run nobody has written to for a while is not running
        let (_d, p) = live_file(&[ev("say", "stuck")]);
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
        std::fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let h = live_log_html(&p, false);
        assert!(h.contains("last run") && h.contains("10 min ago"), "{h}");
        // ... unless the orchestrator holds a running job for the ticket (a long silent stretch)
        let h = live_log_html(&p, true);
        assert!(h.contains("pill ok\">running"), "{h}");
    }

    #[test]
    fn the_live_log_of_a_ticket_without_one_is_a_quiet_note() {
        let dir = tempfile::tempdir().unwrap();
        let h = live_log_html(&dir.path().join("t9.jsonl"), false);
        assert!(
            h.contains("No agent run recorded for this ticket yet."),
            "{h}"
        );
    }

    const DIFF: &str = "diff --git a/src/a.py b/src/a.py\nindex 1..2 100644\n--- a/src/a.py\n+++ b/src/a.py\n@@ -1,3 +1,4 @@\n keep\n-old <b>\n+new <b>\n+added\n keep2\ndiff --git a/n.txt b/n.txt\nnew file mode 100644\n--- /dev/null\n+++ b/n.txt\n@@ -0,0 +1 @@\n+hello\n";

    #[test]
    fn the_release_button_is_offered_only_when_a_promote_workflow_is_set() {
        let with = deploy_steps(
            "o/r",
            "dev",
            "main",
            Some("promote.yml"),
            false,
            (7, "tok<1>"),
        );
        assert!(with.contains("action=\"/tickets/7/promote\""), "{with}");
        assert!(
            with.contains("Release to production") && with.contains("value=\"minor\" selected")
        );
        assert!(
            with.contains("value=\"tok&lt;1&gt;\""),
            "the token is escaped"
        );
        let without = deploy_steps("o/r", "dev", "main", None, false, (7, "tok"));
        assert!(!without.contains("/promote\""), "{without}");
        // a name that is not a file name is no workflow, so no button either
        let odd = deploy_steps("o/r", "dev", "main", Some("../x"), false, (7, "tok"));
        assert!(!odd.contains("/promote\""), "{odd}");
    }

    #[test]
    fn a_diff_becomes_collapsible_files_with_counts_and_escaped_text() {
        let h = render_diff(DIFF);
        assert!(h.contains("2 files changed"));
        assert!(h.contains("src/a.py") && h.contains("n.txt"));
        assert!(
            h.contains("<span class=\"add-n\">+2</span> <span class=\"del-n\">-1</span>"),
            "{h}"
        );
        assert!(
            h.contains("old &lt;b&gt;") && !h.contains("old <b>"),
            "text is escaped"
        );
        assert!(h.contains("dl add") && h.contains("dl del") && h.contains("dl hunk"));
        assert!(h.contains("new file"));
    }

    #[test]
    fn line_numbers_follow_the_hunk_header() {
        let h = render_diff(DIFF);
        assert!(h.contains("<span class=\"no\">1</span><span class=\"no\">1</span><span class=\"tx\">keep</span>"), "{h}");
        assert!(h.contains("<span class=\"no\"></span><span class=\"no\">3</span><span class=\"tx\">added</span>"), "{h}");
    }

    #[test]
    fn something_that_is_not_a_diff_renders_to_nothing_so_the_page_can_fall_back() {
        assert_eq!(render_diff("+ new line"), "");
    }

    #[test]
    fn a_diff_is_counted_without_its_headers() {
        let diff = "diff --git a/x.sql b/x.sql\nnew file mode 100644\n--- /dev/null\n+++ b/x.sql\n@@ -0,0 +1,2 @@\n+one\n+two\ndiff --git a/y.py b/y.py\n--- a/y.py\n+++ b/y.py\n@@ -1,2 +1,2 @@\n--- a comment line that was removed\n+new\n context\n";
        assert_eq!(diff_stats(diff), (2, 3, 1));
        assert_eq!(diff_stats("not a diff"), (0, 0, 0));
    }

    #[test]
    fn the_risk_of_a_plan_is_the_line_that_says_so() {
        assert_eq!(
            risk_line("Steps:\n1. a\n\n  Risk: a lock on 4 M rows.\nmore"),
            Some("Risk: a lock on 4 M rows.")
        );
        assert_eq!(risk_line("risk: lower case"), Some("risk: lower case"));
        assert_eq!(risk_line("No such line. Risky business."), None);
        assert_eq!(risk_line("risk:"), None);
    }

    #[test]
    fn a_card_is_folded_by_its_heading_and_anything_else_is_left_alone() {
        let card =
            "<div class=\"card\" style=\"margin:1rem 0\"><h2>Where it goes</h2><p>x</p></div>"
                .to_string();
        assert_eq!(
            fold(card.clone(), false),
            "<details class=\"fold\"><summary>Where it goes</summary><div class=\"in\"><p>x</p></div></details>"
        );
        assert!(fold(card, true).contains("<details class=\"fold\" open>"));
        assert_eq!(fold(String::new(), false), "");
        assert_eq!(fold("<p>other</p>".into(), false), "<p>other</p>");
    }

    #[test]
    fn the_stepper_marks_where_a_ticket_stands() {
        let h = stepper("awaiting_approval", false, false, false);
        assert!(h.contains("step done") && h.contains("step stop"));
        let h = stepper("failed", true, true, true);
        assert!(h.contains("step fail"));
        assert!(!stepper("closed_rejected", false, false, false).contains("step done"));
    }

    #[test]
    fn events_read_as_sentences() {
        let d = serde_json::json!({"level": 2, "to": "awaiting_approval", "reasons": ["database migration"]});
        let (text, class, _, note) = describe_event_full("ticket.triaged", &d);
        assert!(text.contains("level 2") && text.contains("waiting for a person"));
        assert_eq!(class, "warn");
        assert!(note.contains("database migration"));
        assert_eq!(who("console:admin"), "you");
        assert_eq!(who("orchestrator"), "tasklane");
    }

    #[test]
    fn the_card_for_a_waiting_ticket_lists_the_questions_escaped_and_posts_to_the_message_form() {
        let qs = vec![
            "Delete for good or move to `_backup`?".to_string(),
            "What about <ignored> documents?".to_string(),
        ];
        let h = needs_info_card(158, &qs, "tok\"en");
        assert!(h.contains("Answer the agent's question"));
        assert!(
            h.contains("<li style=\"margin:.25rem 0\">Delete for good or move to `_backup`?</li>")
        );
        assert!(h.contains("What about &lt;ignored&gt; documents?") && !h.contains("<ignored>"));
        assert!(h.contains("action=\"/tickets/158/message\""));
        assert!(
            h.contains("value=\"tok&quot;en\""),
            "the token is escaped: {h}"
        );
        assert!(h.contains("<textarea name=\"body\"") && h.contains("required"));
    }

    #[test]
    fn a_card_without_questions_points_to_the_issue_and_still_has_the_box() {
        let h = needs_info_card(7, &[], "t");
        assert!(h.contains("comment the agent left on the issue") && !h.contains("<ol"));
        assert!(h.contains("<textarea"));
    }
}

/// Send the agent a message (given to its next run), or stop the run that is going on and start it again
/// with the message. Only for people who can approve.
async fn message_card(st: &AppState, id: i64, state: &str, csrf: &str) -> String {
    // a ticket that waits for an answer has its own card, at the top (`ask_part`)
    if state == "needs_info" {
        return String::new();
    }
    let rows: Vec<(String, String, bool)> = sqlx::query_as(
        "SELECT author, body, delivered_at IS NOT NULL FROM ticket_messages WHERE ticket_id = $1 ORDER BY id DESC LIMIT 5",
    )
    .bind(id)
    .fetch_all(st.orch.pool())
    .await
    .unwrap_or_default();
    // states in which a model run may be going on right now
    let running = matches!(state, "new" | "developing" | "reviewing");
    let mut h =
        String::from("<div class=\"card\" style=\"margin:1rem 0\"><h2>Message to the agent</h2>");
    h.push_str(if running {
        "<p class=\"hint\">The agent is working or about to. <strong>Send</strong> gives it your message at its next step. <strong>Stop and restart now</strong> ends the run that is going on and starts it again at once with your message (what it had written so far is dropped; no attempt is used up).</p>"
    } else {
        "<p class=\"hint\">Your message is given to the next run on this ticket (after approval, or when you try again). It comes with your name; the agent follows it in addition to the issue, but it never overrides the safety rules.</p>"
    });
    for (body, delivered) in rows.iter().map(|r| (format!("{}: {}", r.0, r.1), r.2)) {
        h.push_str(&format!(
            "<p class=\"small\">{} <span class=\"pill {}\">{}</span></p>",
            esc(&body),
            if delivered { "ok" } else { "warn" },
            if delivered {
                "given"
            } else {
                "waiting for the next run"
            }
        ));
    }
    h.push_str(&format!(
        "<form method=\"post\" action=\"/tickets/{id}/message\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><div class=\"field\"><textarea name=\"body\" rows=\"3\" maxlength=\"10000\" required placeholder=\"For example: use the existing date helper in utils/, and do not touch the schema.\"></textarea></div><div class=\"btns\"><button class=\"btn primary\" name=\"now\" value=\"0\">Send</button>{}</div></form></div>",
        esc(csrf),
        if running {
            "<button class=\"btn danger\" name=\"now\" value=\"1\" data-confirm=\"Stop the run that is going on and start it again with this message?\">Stop and restart now</button>"
        } else {
            ""
        }
    ));
    h
}

/// The branch stored on the ticket, its release tag, the repository's target branch and its default branch.
type DeliveryRow = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// Where the change goes and how far it has come: the branch it merges into, whether it reached
/// the default branch (the repository's release line), and the release tag that holds it.
async fn delivery_card(
    st: &AppState,
    id: i64,
    state: &str,
    repo: &str,
    source: &str,
    csrf: &str,
) -> String {
    let row: Option<DeliveryRow> =
        sqlx::query_as(
            "SELECT t.base_branch, t.released_in, s.agent_profile->>'target_branch', s.facts->>'default_branch', s.agent_profile->>'promote_workflow'
               FROM tickets t JOIN services s ON s.id = t.service_id WHERE t.id = $1",
        )
        .bind(id)
        .fetch_optional(st.orch.pool())
        .await
        .ok()
        .flatten();
    let Some((stored, released, target, default, promote)) = row else {
        return String::new();
    };
    let default = default
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| "main".into());
    let base = stored
        .filter(|b| !b.is_empty())
        .or(target.filter(|b| !b.is_empty()))
        .unwrap_or_else(|| default.clone());
    let merged_sha: Option<String> = sqlx::query_scalar(
        "SELECT left(detail->>'merge_sha', 8) FROM audit_events WHERE ticket_id = $1 AND action = 'ticket.merged' ORDER BY id DESC LIMIT 1",
    )
    .bind(id)
    .fetch_optional(st.orch.pool())
    .await
    .ok()
    .flatten()
    .flatten();
    let step = |done: bool, text: String| {
        format!(
            "<li class=\"{}\">{} {}</li>",
            if done { "ok" } else { "muted" },
            if done {
                icon("check")
            } else {
                "&#9675;".to_string()
            },
            text
        )
    };
    let merged = matches!(state, "merged" | "closed_done");
    let reached_default = state == "closed_done" || (merged && base == default);
    let mut h = String::from("<div class=\"card\" style=\"margin:1rem 0\"><h2>Where it goes</h2><ul class=\"plain\" style=\"list-style:none;padding:0;margin:.4rem 0\">");
    h.push_str(&step(
        merged,
        if merged {
            format!(
                "Merged into <code>{}</code>{}",
                esc(&base),
                merged_sha
                    .map(|s| format!(" (commit <code>{}</code>)", esc(&s)))
                    .unwrap_or_default()
            )
        } else {
            format!("Will be merged into <code>{}</code>", esc(&base))
        },
    ));
    if base != default {
        h.push_str(&step(
            reached_default,
            if reached_default {
                format!("Reached <code>{}</code>", esc(&default))
            } else {
                format!(
                    "Not in <code>{}</code> yet: a person promotes it from <code>{}</code>",
                    esc(&default),
                    esc(&base)
                )
            },
        ));
    }
    h.push_str(&step(
        released.is_some(),
        match &released {
            Some(tag) => format!("Released in <code>{}</code>", esc(tag)),
            None if merged => {
                "No release tag holds it yet (tasklane never makes tags; the owner does)"
                    .to_string()
            }
            None => "No release tag yet".to_string(),
        },
    ));
    h.push_str("</ul>");
    if merged && !reached_default && source == "github" {
        h.push_str(&deploy_steps(
            repo,
            &base,
            &default,
            promote.as_deref(),
            released.is_some(),
            (id, csrf),
        ));
    }
    h.push_str("</div>");
    h
}

/// Click-by-click steps for the part tasklane leaves to a person: moving the merged work from the
/// target branch to the release branch and tagging it. The link to the repository's own promote
/// workflow comes from the `promote_workflow` setting (a file name under `.github/workflows`).
fn deploy_steps(
    repo: &str,
    base: &str,
    default: &str,
    workflow: Option<&str>,
    tagged: bool,
    (id, csrf): (i64, &str),
) -> String {
    let repo = esc(repo);
    let link = |path: &str, text: &str| {
        format!("<a href=\"https://github.com/{repo}/{path}\" target=\"_blank\" rel=\"noopener\">{text}</a>")
    };
    let (base, default) = (esc(base), esc(default));
    let mut h = String::from(
        "<h3 style=\"margin:.8rem 0 .3rem\">To put it live</h3><p class=\"small muted\">Tasklane stops at the merge. Putting it live is your decision.</p>"
    );
    let wf = workflow
        .filter(|w| {
            !w.is_empty()
                && w.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        })
        .map(|w| format!("actions/workflows/{}", esc(w)));
    if wf.is_some() {
        h.push_str(&format!(
            "<form method=\"post\" action=\"/tickets/{id}/promote\" class=\"row tight\" style=\"align-items:center;gap:.6rem;margin:.4rem 0\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><label for=\"bump{id}\">Version bump</label><select id=\"bump{id}\" name=\"bump\"><option value=\"minor\" selected>minor (a feature)</option><option value=\"patch\">patch (a fix)</option><option value=\"major\">major</option></select><button class=\"btn primary\" data-confirm=\"Start the production release? The workflow refuses by itself if the branch is not green or staging is not current.\">Release to production</button></form><p class=\"small muted\">This presses <em>Run workflow</em> for you. It needs the GitHub App to have the Actions permission <em>Read and write</em>; if it is refused, do the same by hand:</p>",
            esc(csrf)
        ));
    }
    h.push_str("<ol style=\"margin:.3rem 0;padding-left:1.3rem\">");
    match wf {
        Some(path) => {
            h.push_str(&format!(
                "<li>Wait until the checks on <code>{base}</code> are green and staging shows the change: {}.</li>",
                link(&format!("commits/{base}"), &format!("commits on <code>{base}</code>"))
            ));
            h.push_str(&format!(
                "<li>Open {}, press <strong>Run workflow</strong> (top right of the list of runs).</li>",
                link(&path, "the promote workflow")
            ));
            h.push_str(&format!(
                "<li>Leave <em>Use workflow from</em> on <code>{default}</code>. Leave <strong>version</strong> empty and pick <strong>bump</strong> (<code>patch</code> for a fix, <code>minor</code> for a feature), then press the green <strong>Run workflow</strong>.</li>"
            ));
            h.push_str(&format!(
                "<li>Open the new run and watch it: it refuses when <code>{base}</code> is not releasable, then fast-forwards <code>{default}</code>, pushes the <code>v*</code> tag and starts the release.</li>"
            ));
            h.push_str(&format!(
                "<li>Open {} and wait for the production deploy to finish. This card shows the tag within about 10 minutes.</li>",
                link("actions/workflows/release.yml", "the Release workflow")
            ));
        }
        None => {
            h.push_str(&format!(
                "<li>Open {} and check the checks on <code>{base}</code> are green.</li>",
                link(
                    &format!("commits/{base}"),
                    &format!("the commits on <code>{base}</code>")
                )
            ));
            h.push_str(&format!(
                "<li>Bring <code>{base}</code> into <code>{default}</code> the way your repository does it (a pull request from <code>{base}</code> to <code>{default}</code>: {}).</li>",
                link(&format!("compare/{default}...{base}?expand=1"), "open it here")
            ));
            h.push_str(&format!(
                "<li>Make the release tag: {}, <strong>Choose a tag</strong>, type a new version such as <code>v1.2.3</code>, target <code>{default}</code>, then <strong>Publish release</strong>.</li>",
                link("releases/new", "Releases, Draft a new release")
            ));
        }
    }
    if tagged {
        h.push_str("<li>Done: the tag above holds this change.</li>");
    }
    h.push_str("</ol>");
    h
}

/// Where the ticket stands in the queue: its priority and why, what it waits for, and the override.
async fn order_card(st: &AppState, id: i64, csrf: &str, role: &str) -> String {
    let row: Option<(i16, Option<i16>, Value, Value, Value)> = sqlx::query_as(
        "SELECT priority, priority_override, priority_reasons, depends_on, blocked_by FROM tickets WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(st.orch.pool())
    .await
    .ok()
    .flatten();
    let Some((auto, set, why, deps, blocked)) = row else {
        return String::new();
    };
    let names = |v: &Value, key: Option<&str>| -> String {
        v.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| match key {
                        Some(k) => {
                            let r = x.get("ref").and_then(Value::as_str)?;
                            let how = x.get(k).and_then(Value::as_str).unwrap_or("");
                            Some(format!("#{} ({})", esc(r), esc(how)))
                        }
                        None => x.as_str().map(|r| format!("#{}", esc(r))),
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default()
    };
    let shown = set.unwrap_or(auto);
    let mut h = format!(
        "<div class=\"card\" style=\"margin:1rem 0\"><h2>Order in the queue</h2><p>Priority <strong>{shown}</strong> of 100{}. Higher goes first; a ticket that has waited long moves up by itself.</p>",
        if set.is_some() {
            format!(" (set by a person; the rules said {auto})")
        } else {
            String::new()
        }
    );
    let reasons: Vec<String> = why
        .as_array()
        .map(|a| a.iter().filter_map(|x| x.as_str().map(esc)).collect())
        .unwrap_or_default();
    if !reasons.is_empty() {
        h.push_str(&format!(
            "<p class=\"small muted\">From: {}</p>",
            reasons.join(", ")
        ));
    }
    let waits = names(&deps, None);
    if !waits.is_empty() {
        h.push_str(&format!(
            "<p>Waits for {waits}, written in the issue. It starts when they are merged.</p>"
        ));
    }
    let now = names(&blocked, Some("how"));
    if !now.is_empty() {
        h.push_str(&format!(
            "<p><span class=\"pill warn\">Blocked</span> Still waiting for {now}.</p>"
        ));
    }
    if matches!(role, "owner" | "team_approver") {
        h.push_str(&format!(
            "<form method=\"post\" action=\"/tickets/{id}/priority\" class=\"row tight\" style=\"align-items:end;gap:.5rem\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><div class=\"field\" style=\"margin:0\"><label for=\"pr{id}\">Set the priority (0 to 100)</label><input id=\"pr{id}\" type=\"number\" name=\"priority\" min=\"0\" max=\"100\" value=\"{}\"></div><button class=\"btn small\">Set</button><button class=\"btn small\" name=\"reset\" value=\"1\" formnovalidate>Back to the rules</button></form>",
            esc(csrf),
            shown
        ));
    }
    h.push_str("</div>");
    h
}

#[derive(Deserialize)]
pub struct PriorityIn {
    csrf: String,
    #[serde(default)]
    priority: String,
    reset: Option<String>,
}

pub async fn set_priority(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<PriorityIn>,
) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    if !matches!(sess.role.as_str(), "owner" | "team_approver") {
        return forbidden();
    }
    let value: Option<i16> = if f.reset.as_deref() == Some("1") {
        None
    } else {
        match f.priority.trim().parse::<i16>() {
            Ok(n) if (0..=100).contains(&n) => Some(n),
            _ => {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "the priority is a whole number from 0 to 100",
                )
                    .into_response()
            }
        }
    };
    let moved = sqlx::query("UPDATE tickets SET priority_override = $2 WHERE id = $1")
        .bind(id)
        .bind(value)
        .execute(st.orch.pool())
        .await;
    if !matches!(moved, Ok(ref r) if r.rows_affected() == 1) {
        return (StatusCode::NOT_FOUND, "no such ticket").into_response();
    }
    let _ = sqlx::query("INSERT INTO audit_events (actor, action, ticket_id, detail) VALUES ($1, 'ticket.priority_set', $2, $3)")
        .bind(format!("{}:{}", sess.channel, sess.reference))
        .bind(id)
        .bind(serde_json::json!({"priority": value}))
        .execute(st.orch.pool())
        .await;
    redirect(&format!("/tickets/{id}"))
}

#[derive(Deserialize)]
pub struct MessageIn {
    csrf: String,
    body: String,
    now: Option<String>,
}

pub async fn send_message(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<MessageIn>,
) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    if !matches!(sess.role.as_str(), "owner" | "team_approver") {
        return forbidden();
    }
    let state: Option<String> = sqlx::query_scalar("SELECT state FROM tickets WHERE id = $1")
        .bind(id)
        .fetch_optional(st.orch.pool())
        .await
        .ok()
        .flatten();
    let Some(state) = state else {
        return (StatusCode::NOT_FOUND, "no such ticket").into_response();
    };
    if state.starts_with("closed_") || state == "merged" {
        return (StatusCode::CONFLICT, "That ticket is finished.").into_response();
    }
    let author = format!("{}:{}", sess.channel, sess.reference);
    if state == "needs_info" {
        return match st.orch.answer_question(id, &author, &f.body).await {
            Ok(_) => redirect(&format!("/tickets/{id}")),
            Err(e) => (StatusCode::UNPROCESSABLE_ENTITY, e.to_string()).into_response(),
        };
    }
    if let Err(e) = st.orch.add_message(id, &author, &f.body).await {
        return (StatusCode::UNPROCESSABLE_ENTITY, e.to_string()).into_response();
    }
    let mut stopped = false;
    if f.now.as_deref() == Some("1") && matches!(state.as_str(), "new" | "developing" | "reviewing")
    {
        stopped = st.orch.stop_running(id).await;
    }
    let _ = sqlx::query("INSERT INTO audit_events (actor, action, ticket_id, detail) VALUES ($1, 'ticket.message', $2, $3)")
        .bind(&author)
        .bind(id)
        .bind(serde_json::json!({"restart": f.now.as_deref() == Some("1"), "stopped_a_run": stopped}))
        .execute(st.orch.pool())
        .await;
    redirect(&format!("/tickets/{id}"))
}
