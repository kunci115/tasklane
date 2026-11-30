//! The Disk card on the Health page and its "Run now (plan only)" button.

use std::sync::Arc;

use axum::extract::{Form, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use tasklane_orchestrator::gc::{DiskState, GcMode, Scope};

use super::ui::ago;
use super::{csrf_ok, forbidden, guard, redirect, AppState};
use crate::esc;

/// Bytes as the card shows them: decimal units, like `df -H` and Docker.
fn human(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "kB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1000.0 && i < UNITS.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    if i == 0 || v >= 100.0 {
        format!("{:.0} {}", v, UNITS[i])
    } else {
        format!("{:.1} {}", v, UNITS[i])
    }
}

/// How the disk is doing, in the words a person uses, and the colour of its pill. Cost: O(1).
fn state_words(state: DiskState) -> (&'static str, &'static str) {
    match state {
        DiskState::Ok => ("ok", "Enough room"),
        DiskState::Soft => ("warn", "Getting low"),
        DiskState::Hard => ("bad", "Low"),
        DiskState::Critical => ("bad", "Almost full"),
    }
}

/// A limit as a whole number of gigabytes: `100 GB`, not `100 GB` here and `50.0 GB` there. Cost: O(1).
fn whole_gb(n: u64) -> String {
    format!("{} GB", n / 1_000_000_000)
}

pub(super) async fn card(st: &AppState, owner: bool, csrf: &str) -> String {
    let s = st.orch.gc_status().await;
    let mut h = String::from("<div class=\"card\" id=\"disk\"><h2>Disk</h2>");
    if s.mode == GcMode::Off {
        h.push_str(
            "<p class=\"muted small\">The disk cleaner is off (<code>TASKLANE_GC=off</code>).",
        );
        if let Some(f) = s.free {
            h.push_str(&format!(" {} free.", human(f)));
        }
        h.push_str("</p></div>");
        return h;
    }
    let (pill, room) = state_words(s.state);
    let (cleaner, cleaner_does) = if s.mode == GcMode::On {
        ("On", "removes old things by itself")
    } else {
        ("Dry run", "only plans, deletes nothing")
    };
    h.push_str(&format!(
        "<div class=\"grid g3\"><div class=\"stat\"><span class=\"n\">{}</span><span class=\"l\">free</span></div>\
<div class=\"stat\"><span class=\"n\"><span class=\"pill {pill}\">{room}</span></span><span class=\"l\">disk</span></div>\
<div class=\"stat\"><span class=\"n\">{cleaner}</span><span class=\"l\">cleaner: {cleaner_does}</span></div></div>\
<p class=\"muted small\" style=\"margin-top:.8rem\">Below {} free the cleaner removes old images. Below {} it also trims the build cache and new development work waits. Below {} the disk is critical.</p>",
        s.free.map(human).unwrap_or_else(|| "?".into()),
        whole_gb(s.marks.soft),
        whole_gb(s.marks.hard),
        whole_gb(s.marks.critical),
    ));
    if s.leftover_volume_hours > 0 {
        h.push_str(&format!(
            "<p class=\"muted small\" style=\"margin-top:.8rem\">Leftover volumes: an anonymous volume no container has, older than {} hours (the test database a CI job leaves behind), is cleaned in every pass without an approval. Other volumes still wait for one.</p>",
            s.leftover_volume_hours
        ));
    }
    if let Some(repo) = &s.ops_repo {
        h.push_str(&format!(
            "<p class=\"muted small\" style=\"margin-top:.8rem\">Deletions go through an issue in <code>{}</code> first; what needs a person waits for the approval of that exact plan.</p>",
            esc(repo)
        ));
        if let Some(o) = &s.open {
            let (words, pill) = match o.state.as_str() {
                "awaiting_approval" => ("waiting for approval", "warn"),
                "queued" => ("approved, runs next", "ok"),
                "failed" => ("failed, needs a person", "bad"),
                _ => ("open", "ok"),
            };
            h.push_str(&format!(
                "<p style=\"margin-top:.6rem\">Open cleanup: <a href=\"/tickets/{}\">ticket #{}</a> <span class=\"pill {pill}\">{words}</span> level {}, {} items, up to {}{}.</p>",
                o.ticket_id,
                o.ticket_id,
                o.level.map(|l| l.to_string()).unwrap_or_else(|| "?".into()),
                o.planned,
                human(o.planned_bytes),
                o.issue.as_ref().map(|i| format!(", issue {}", esc(i))).unwrap_or_default(),
            ));
        } else {
            h.push_str("<p class=\"muted small\">No cleanup is waiting.</p>");
        }
    }
    match &s.last {
        None => h.push_str("<p class=\"muted small\" style=\"margin-top:.8rem\">No pass has run yet. The first one starts a minute after the daemon.</p>"),
        Some(l) if l.running => {
            h.push_str(&format!(
                "<p style=\"margin-top:.8rem\"><span class=\"pill ok\">running</span> A {} pass started {} and is still counting. This card reloads by itself when it is done.</p>\
<script>setTimeout(function(){{location.reload()}},4000)</script>",
                esc(&l.trigger),
                ago(l.secs_ago),
            ));
        }
        Some(l) => {
            let r = &l.report;
            h.push_str(&format!(
                "<table style=\"margin-top:.8rem\"><thead><tr><th>Class</th><th>Holds</th><th>Planned to remove</th></tr></thead><tbody>\
<tr><td>Images</td><td>{} ({})</td><td>{} ({})</td></tr>\
<tr><td>Build cache</td><td>{}</td><td>{}</td></tr>\
<tr><td>Volumes</td><td>{} ({})</td><td>{} ({})</td></tr></tbody></table>",
                human(r.images.bytes), r.images.count,
                human(r.images_planned.bytes), r.images_planned.count,
                human(r.build_cache.bytes), human(r.build_cache_planned.bytes),
                human(r.volumes.bytes), r.volumes.count,
                human(r.volumes_planned.bytes), r.volumes_planned.count,
            ));
            let result = if l.status == "failed" {
                format!("failed: {}", esc(l.error.as_deref().unwrap_or("unknown")))
            } else if l.status == "awaiting" {
                format!("waiting for approval: {} items, up to {}", l.planned, human(l.planned_bytes))
            } else if l.executed {
                format!(
                    "{}: {} planned, {} deleted ({}), {} skipped, {} failed",
                    esc(&l.status), l.planned, l.deleted, human(l.deleted_bytes), l.skipped, l.failed
                )
            } else {
                format!("plan only: {} items, up to {}", l.planned, human(l.planned_bytes))
            };
            h.push_str(&format!(
                "<p class=\"muted small\" style=\"margin-top:.8rem\">Last pass {} ({}, {} scope, disk {}): {}.{}</p>",
                ago(l.secs_ago),
                esc(&l.trigger),
                esc(&l.scope),
                esc(&l.state),
                result,
                match (l.free_before, l.free_after) {
                    (Some(a), Some(b)) if l.executed => format!(" Free space {} to {}.", human(a), human(b)),
                    _ => String::new(),
                }
            ));
            if !s.items.is_empty() {
                h.push_str("<div class=\"scroll\"><table><thead><tr><th>Class</th><th>What</th><th>Size</th><th>Status</th></tr></thead><tbody>");
                for i in &s.items {
                    h.push_str(&format!(
                        "<tr><td>{}</td><td title=\"{}\">{}</td><td>{}</td><td>{}</td></tr>",
                        esc(&i.class),
                        esc(&i.reason),
                        esc(&i.reference.chars().take(70).collect::<String>()),
                        human(i.bytes),
                        esc(i.error.as_deref().filter(|_| i.status != "planned").map(|e| format!("{}: {e}", i.status)).as_deref().unwrap_or(&i.status)),
                    ));
                }
                h.push_str("</tbody></table></div>");
            }
            if !r.volumes_report_only.is_empty() {
                h.push_str("<p class=\"muted small\" style=\"margin-top:.6rem\">Never deleted, only reported: ");
                h.push_str(
                    &r.volumes_report_only
                        .iter()
                        .take(5)
                        .map(|(n, b, _)| format!("{} ({})", esc(n), human(*b)))
                        .collect::<Vec<_>>()
                        .join(", "),
                );
                h.push_str(".</p>");
            }
        }
    }
    if owner {
        h.push_str(&format!(
            "<form method=\"post\" action=\"/health/gc/plan\" style=\"margin-top:.8rem\"><input type=\"hidden\" name=\"csrf\" value=\"{}\">\
<button class=\"btn small\" type=\"submit\">Run now (plan only)</button> <span class=\"muted small\">Makes a plan of everything that could go. Deletes nothing. It takes about half a minute; the card shows when it is running and fills in by itself.</span></form>",
            esc(csrf)
        ));
    }
    h.push_str("</div>");
    h
}

#[derive(Deserialize)]
pub(super) struct PlanForm {
    csrf: String,
}

pub(super) async fn plan_now(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(f): Form<PlanForm>,
) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if sess.role != "owner" || !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    let orch = st.orch.clone();
    let actor = format!("console:{}", sess.reference);
    tokio::spawn(async move {
        if let Err(e) = orch
            .gc_pass(Some(Scope::All), "manual", &actor, true, None)
            .await
        {
            eprintln!("gc: {e}");
        }
    });
    redirect("/health#disk").into_response()
}
