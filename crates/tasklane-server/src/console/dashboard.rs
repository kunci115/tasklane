//! The overview: what needs you (riskiest first), what is moving, and the counts that link to the lists.

use std::sync::Arc;

use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Response};
use sqlx::Row;

use super::system::{checklist, setup_status};
use super::ui::{ago, empty, head, render};
use super::{guard, AppState};
use crate::esc;

/// States in which the ticket waits for a person (the sidebar's badge counts the same ones).
pub(super) const NEEDS_YOU: &str =
    "('awaiting_approval','failed','duplicate_proposed','merged_open','needs_info')";

struct T {
    id: i64,
    state: String,
    level: Option<i16>,
    title: String,
    service: String,
    secs: i64,
    wait: Option<String>,
    has_diff: bool,
}

/// The level of a ticket as a small chip. Only level 3 (the owner decides) is marked.
fn lvl(level: Option<i16>) -> &'static str {
    match level {
        Some(1) => "<span class=\"lvl\" title=\"Level 1: a small change\">L1</span>",
        Some(2) => "<span class=\"lvl\" title=\"Level 2: touches something sensitive; a team approver decides\">L2</span>",
        Some(3) => "<span class=\"lvl hi\" title=\"Level 3: only the owner decides\">L3</span>",
        _ => "",
    }
}

/// One row: a status dot, the title, the repository, the level, a line saying where it stands, the age and one button.
fn row(t: &T, dot: &str, what: &str, cta: &str, primary: bool) -> String {
    format!(
        "<a class=\"nrow\" href=\"/tickets/{}\"><span class=\"dot {dot}\"></span><span class=\"t\">{}</span>\
<span class=\"age\">{}</span><span class=\"go btn small{}\">{}</span>\
<span class=\"m\"><span class=\"mono\">{}</span>{}<span>{}</span></span></a>",
        t.id,
        esc(&t.title),
        ago(t.secs),
        if primary { " primary" } else { "" },
        cta,
        esc(&t.service),
        lvl(t.level),
        esc(what)
    )
}

fn you_row(t: &T) -> String {
    let (what, cta, dot) = match t.state.as_str() {
        "failed" => ("Stopped and needs a person", "See why", "red"),
        "duplicate_proposed" => (
            "Looks like a duplicate of another ticket",
            "Decide",
            "amber",
        ),
        "merged_open" => ("Merged, but work remains", "Finish", "amber"),
        "needs_info" => ("The agent has questions", "Answer", "amber"),
        _ if t.has_diff => ("The change waits for approval", "Review change", "amber"),
        _ => ("The plan waits for approval", "Review plan", "amber"),
    };
    row(t, dot, what, cta, true)
}

fn progress_row(t: &T) -> String {
    let queued_for_room = t.state == "queued" && t.wait.is_some();
    let what = match t.state.as_str() {
        "new" => "The agent is reading the issue".to_string(),
        "triaged" => "Planned, waiting for the developer".to_string(),
        "queued" => match &t.wait {
            Some(why) => format!("Queued: {why}. It starts on its own."),
            None => "Queued".to_string(),
        },
        "developing" => "Developing".to_string(),
        "rescoring" => "Checking the change".to_string(),
        "pr_open" => "Pull request open".to_string(),
        "ci_running" => "CI is running".to_string(),
        "reviewing" => "The reviewer is reading the change".to_string(),
        "merge_ready" => "Ready to merge".to_string(),
        other => other.to_string(),
    };
    row(
        t,
        if queued_for_room { "hollow" } else { "" },
        &what,
        "Open",
        false,
    )
}

async fn load(st: &AppState) -> Vec<T> {
    // a cleanup plan the steward is still reading is not shown yet (see `steward::pending_sql`)
    let pending = tasklane_orchestrator::steward::pending_sql();
    sqlx::query(&format!(
        "SELECT t.id, CASE WHEN t.state = 'merged' AND t.remaining IS NOT NULL THEN 'merged_open' ELSE t.state END AS state, t.level, coalesce(t.title, '#' || t.external_ref) AS title, s.external_id,
                extract(epoch FROM now() - t.updated_at)::bigint AS secs, t.wait_reason, (t.diff_text IS NOT NULL) AS has_diff
         FROM tickets t JOIN services s ON s.id = t.service_id
         WHERE NOT s.archived AND NOT (s.hidden OR s.external_id = ANY($1))
           AND (t.state NOT LIKE 'closed_%' OR t.updated_at > now() - interval '7 days')
           AND NOT ({pending})
         ORDER BY t.updated_at DESC LIMIT 400",
    ))
    .bind(super::repos::hidden_repos())
    .fetch_all(st.orch.pool())
    .await
    .unwrap_or_default()
    .into_iter()
    .map(|r| T {
        id: r.get("id"),
        state: r.get("state"),
        level: r.get("level"),
        title: r.get("title"),
        service: r.get("external_id"),
        secs: r.get("secs"),
        wait: r.get("wait_reason"),
        has_diff: r.get("has_diff"),
    })
    .collect()
}

/// A length of time in words, for "the oldest has waited ...". Cost: O(1).
fn span(secs: i64) -> String {
    match secs {
        s if s < 60 => "under a minute".into(),
        s if s < 3600 => format!("{} min", s / 60),
        s if s < 86_400 => format!("{} h", s / 3600),
        s => format!("{} d", s / 86_400),
    }
}

/// How many jobs are due and not yet taken, how long the oldest has been due, and how long ago a ticket was last merged.
/// Three small statements, each answered from an index or a short table.
async fn pulse(st: &AppState) -> (i64, i64, Option<i64>) {
    let (waiting, oldest): (i64, Option<i64>) = sqlx::query_as(
        "SELECT count(*), extract(epoch FROM now() - min(run_after))::bigint FROM jobs WHERE status = 'queued' AND run_after <= now()",
    )
    .fetch_one(st.orch.pool())
    .await
    .unwrap_or((0, None));
    let merged: Option<i64> = sqlx::query_scalar(
        "SELECT extract(epoch FROM now() - max(updated_at))::bigint FROM tickets WHERE state = 'merged'",
    )
    .fetch_one(st.orch.pool())
    .await
    .unwrap_or(None);
    (waiting, oldest.unwrap_or(0).max(0), merged)
}

/// The part of the page that refreshes by itself. `owner` decides whether the notices link to the settings pages.
pub async fn live(st: &AppState, owner: bool) -> String {
    let tickets = load(st).await;
    let mut you: Vec<&T> = tickets
        .iter()
        .filter(|t| {
            matches!(
                t.state.as_str(),
                "awaiting_approval"
                    | "failed"
                    | "duplicate_proposed"
                    | "merged_open"
                    | "needs_info"
            )
        })
        .collect();
    // the riskiest first, then the one that has waited longest
    you.sort_by_key(|t| {
        (
            std::cmp::Reverse(t.level.unwrap_or(0)),
            std::cmp::Reverse(t.secs),
        )
    });
    let progress: Vec<&T> = tickets
        .iter()
        .filter(|t| {
            matches!(
                t.state.as_str(),
                "new"
                    | "triaged"
                    | "queued"
                    | "developing"
                    | "rescoring"
                    | "pr_open"
                    | "ci_running"
                    | "reviewing"
                    | "merge_ready"
            )
        })
        .collect();
    let merged7 = tickets.iter().filter(|t| t.state == "merged").count();
    let failed = tickets.iter().filter(|t| t.state == "failed").count();
    let waiting = tickets
        .iter()
        .filter(|t| t.state == "awaiting_approval")
        .count();

    let mut h = String::new();
    let paused = st.orch.is_paused().await.unwrap_or(false);
    let (jobs_waiting, oldest_secs, merged_ago) = pulse(st).await;
    let link = |href: &str, label: &str| {
        if owner {
            format!("<a class=\"btn small\" href=\"{href}\">{label}</a>")
        } else {
            String::new()
        }
    };
    // Why nothing seems to happen, said at the top of the page.
    if paused {
        h.push_str("<div class=\"banner\" role=\"status\"><span><b>Work is paused.</b> Nothing new starts; steps that are running finish.</span></div>");
    }
    let for_room: Vec<&T> = tickets
        .iter()
        .filter(|t| t.state == "queued" && t.wait.is_some())
        .collect();
    if let Some(first) = for_room.first() {
        h.push_str(&format!(
            "<div class=\"banner\" role=\"status\"><span><b>Development waits for room on this machine:</b> {}. {}</span>{}</div>",
            esc(first.wait.as_deref().unwrap_or("")),
            if for_room.len() == 1 {
                "1 ticket is queued and starts on its own.".to_string()
            } else {
                format!("{} tickets are queued and start on their own.", for_room.len())
            },
            link("/health", "Health & setup")
        ));
    }
    // the first-run checklist says the same thing until the first ticket exists
    if !tickets.is_empty() {
        let (repos, chosen): (i64, i64) = sqlx::query_as(
            "SELECT count(*), count(*) FILTER (WHERE mode IN ('triage','full')) FROM services WHERE NOT archived",
        )
        .fetch_one(st.orch.pool())
        .await
        .unwrap_or((0, 0));
        if repos > 0 && chosen == 0 {
            h.push_str(&format!(
                "<div class=\"banner\" role=\"status\"><span><b>No repository is chosen yet,</b> so new issues are ignored. A repository starts in triage: every plan waits for you.</span>{}</div>",
                link("/services", "Choose repositories")
            ));
        }
    }
    h.push_str(&format!(
        "<div class=\"tiles\">\
<a class=\"{}\" href=\"/tickets?view=you\"><b>{waiting}</b><span>waiting for your decision</span></a>\
<a href=\"/tickets?view=working\"><b>{}</b><span>in progress</span></a>\
<a href=\"/tickets?view=done\"><b>{merged7}</b><span>merged in the last 7 days</span></a>\
<a class=\"{}\" href=\"/tickets?view=failed\"><b>{failed}</b><span>stopped, need a person</span></a></div>",
        if waiting > 0 { "need" } else { "" },
        progress.len(),
        if failed > 0 { "bad" } else { "" }
    ));
    // how the machinery is doing: is it running, is anything stuck in the queue, when did something last finish
    h.push_str(&format!(
        "<div class=\"health\" aria-label=\"System health\"><span class=\"i\"><span class=\"dot{}\"></span>{}</span><span class=\"i\">{}</span><span class=\"i\">{}</span>{}</div>",
        if paused { " paused" } else { "" },
        if paused { "Paused" } else { "Running" },
        if jobs_waiting == 0 {
            "Queue empty".to_string()
        } else {
            format!(
                "{jobs_waiting} job{} waiting, the oldest for {}",
                if jobs_waiting == 1 { "" } else { "s" },
                span(oldest_secs)
            )
        },
        match merged_ago {
            Some(s) => format!("Last merge {}", ago(s)),
            None => "No merge yet".to_string(),
        },
        if owner { "<a href=\"/map\">Live map</a><a href=\"/health\">Health &amp; setup</a>" } else { "<a href=\"/map\">Live map</a>" }
    ));
    // needs you
    h.push_str(&format!(
        "<section class=\"sec\"><h2>Needs you <span class=\"c\">{}</span><span class=\"note\">riskiest first, then the longest waiting</span></h2>",
        you.len()
    ));
    if you.is_empty() {
        h.push_str(&format!(
            "<div class=\"card\">{}</div>",
            empty(
                "check",
                &format!(
                    "Nothing needs you. {} in progress.{}",
                    progress.len(),
                    merged_ago
                        .map(|s| format!(" Last merge {}.", ago(s)))
                        .unwrap_or_default()
                )
            )
        ));
    } else {
        h.push_str("<div class=\"card flush\">");
        for t in you.iter().take(8) {
            h.push_str(&you_row(t));
        }
        if you.len() > 8 {
            h.push_str(&format!(
                "<div class=\"more\">and {} more \u{b7} <a href=\"/tickets?view=you\">See all</a></div>",
                you.len() - 8
            ));
        }
        h.push_str("</div>");
    }
    h.push_str("</section>");
    // in progress
    h.push_str(&format!(
        "<section class=\"sec\"><h2>In progress <span class=\"c\">{}</span></h2>",
        progress.len()
    ));
    if progress.is_empty() {
        h.push_str(&format!(
            "<div class=\"card\">{}</div>",
            empty("list", "Nothing is being worked on right now.")
        ));
    } else {
        h.push_str("<div class=\"card flush\">");
        for t in progress.iter().take(12) {
            h.push_str(&progress_row(t));
        }
        if progress.len() > 12 {
            h.push_str(&format!(
                "<div class=\"more\">and {} more \u{b7} <a href=\"/tickets?view=working\">See all</a></div>",
                progress.len() - 12
            ));
        }
        h.push_str("</div>");
    }
    h.push_str("</section>");
    h
}

pub async fn home(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let setup = setup_status(&st).await;
    let mut b = head(
        "Overview",
        "<span class=\"live-dot\"></span>Live. This page updates by itself.",
        "<a class=\"btn\" href=\"/tickets\">Open tickets</a>",
    );
    if !setup.complete() {
        b.push_str(&format!(
            "<div class=\"card\" style=\"margin-bottom:1rem\"><h2>Getting started <span class=\"muted\" style=\"font-weight:400\">({} of {} done)</span></h2>{}</div>",
            setup.done(),
            setup.steps.len(),
            checklist(&setup)
        ));
    }
    b.push_str(&format!(
        "<div id=\"live\" data-live=\"/fragments/overview\" data-every=\"5000\">{}</div>",
        live(&st, sess.role == "owner").await
    ));
    render(&st, &sess.csrf, "home", "Overview", &b)
        .await
        .into_response()
}

pub async fn overview_fragment(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    Html(live(&st, sess.role == "owner").await).into_response()
}
