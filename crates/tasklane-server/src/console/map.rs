//! The live map: repositories, tickets and agents as a graph, live or replayed.
//! The page only draws; this module serves the data it draws from.

use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;

use super::ui::{head, icon, render};
use super::{guard, AppState};

/// The skeleton of the office view; `office.js` fills it. It stays hidden until that view is chosen.
const OFFICE_SHELL: &str = "<div class=\"officewrap\" id=\"officewrap\" hidden>\
<div class=\"ostrip\" id=\"ostrip\"></div>\
<div class=\"ostage\" id=\"ostage\"><canvas id=\"office\" role=\"img\" aria-label=\"The office: the AI agents at their desks and the tickets waiting between them\"></canvas>\
<div class=\"ozones\" id=\"ozones\"></div><div class=\"ocards\" id=\"ocards\"></div><div class=\"otip\" id=\"otip\" hidden></div></div>\
<ul class=\"sr-only\" id=\"osr\" aria-live=\"polite\"></ul></div>\
<p class=\"hint\" id=\"hint-office\" hidden>Every AI agent has a desk. An agent sits down when it is given a task and gets up when the task is done; the others wait in the break room. A lit desk is a task in progress and its card says what the agent is doing right now. Folders on a tray are tickets waiting for their next step, and your desk is where a person is needed. Click an agent to open its ticket.</p>";

/// Which agent a running job belongs to.
pub fn agent_for_job(kind: &str) -> Option<&'static str> {
    match kind {
        "triage" => Some("triage"),
        "develop" => Some("develop"),
        "review" => Some("review"),
        "ci" => Some("ci"),
        "pr" | "merge" => Some("runner"),
        _ => None,
    }
}

pub async fn page(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let mut b = head(
        "Live map",
        "Repositories, tickets and the agents working on them. Blue means a run is going on, amber waits for a person, red failed, green merged.",
        "<div class=\"seg\" role=\"group\" aria-label=\"View\"><button type=\"button\" data-map-view=\"galaxy\" aria-pressed=\"true\">Galaxy</button><button type=\"button\" data-map-view=\"office\" aria-pressed=\"false\">Office</button></div> <label class=\"small muted\">Look <select id=\"maplook\" aria-label=\"Look\"><option value=\"calm\">Calm</option><option value=\"galaxy\">Galaxy</option><option value=\"blueprint\">Blueprint</option><option value=\"sunset\">Sunset</option></select></label> <label class=\"small muted\" id=\"mapshape-l\">Shape <select id=\"mapshape\" aria-label=\"Shape\"><option value=\"rings\">Rings</option><option value=\"spiral\">Spiral</option></select></label> <div class=\"seg\" id=\"mapmodes\" role=\"group\" aria-label=\"Mode\"><button type=\"button\" data-map-mode=\"live\" aria-pressed=\"true\">Live</button><button type=\"button\" data-map-mode=\"replay\" aria-pressed=\"false\">Replay</button></div>",
    );
    b.push_str(&format!(
        "<div class=\"mapwrap\"><canvas id=\"map\" aria-label=\"Map of repositories, tickets and agents\" role=\"img\"></canvas>\
<div class=\"maplegend\" id=\"maplegend\"></div>\
<div class=\"mapctl\" role=\"group\" aria-label=\"View\"><button type=\"button\" data-map-cam=\"in\" aria-label=\"Zoom in\" title=\"Zoom in\">+</button><button type=\"button\" data-map-cam=\"out\" aria-label=\"Zoom out\" title=\"Zoom out\">&minus;</button><button type=\"button\" data-map-cam=\"left\" aria-label=\"Turn left\" title=\"Turn left\">&#8630;</button><button type=\"button\" data-map-cam=\"right\" aria-label=\"Turn right\" title=\"Turn right\">&#8631;</button><button type=\"button\" data-map-cam=\"top\" aria-label=\"Top or tilted view\" title=\"Top / tilted\">&#9783;</button><button type=\"button\" data-map-cam=\"reset\" aria-label=\"Reset the view\" title=\"Reset view\">&#8634;</button></div><div class=\"maptip\" id=\"maptip\" hidden></div>\
<div class=\"mapnow\" id=\"mapnow\"><h3>Working now</h3><div id=\"mapnow-list\" class=\"small\">Nothing running.</div></div>\
<div class=\"mapbar\" id=\"mapbar\" hidden><button class=\"btn small\" id=\"mp-play\" type=\"button\">{} <span>Play</span></button>\
<input id=\"mp-slider\" type=\"range\" min=\"0\" max=\"1000\" value=\"0\" aria-label=\"Time\"><span id=\"mp-clock\" class=\"small muted mono\">--</span>\
<select id=\"mp-speed\" aria-label=\"Speed\"><option value=\"1\">1x</option><option value=\"10\">10x</option><option value=\"60\" selected>60x</option><option value=\"300\">300x</option><option value=\"1200\">1200x</option></select>\
<select id=\"mp-range\" aria-label=\"Range\"><option value=\"1\">last hour</option><option value=\"6\">last 6 hours</option><option value=\"24\" selected>last 24 hours</option><option value=\"168\">last 7 days</option></select></div></div>\
<details class=\"fold\" id=\"maplist\"><summary>Open tickets as a list</summary><div class=\"in\"><ul id=\"maplist-ul\"></ul></div></details>\
<p class=\"hint\" id=\"hint-galaxy\">Drag to turn the map, scroll or pinch to zoom, right-drag or Shift-drag to move it, double-click to reset. Click a ticket to open it, a diamond to open the pull request on GitHub. Dots are tickets coloured by state; diamonds are open pull requests, tied to their repository and, when tasklane opened them, to their ticket. A line from a dot or a diamond to an agent means that agent has it. Agents sit on the upper tier, repositories on the lower one, grouped by kind.</p>{office}<script src=\"/static/map.js?v={key}\" defer></script><script src=\"/static/office.js?v={key}\" defer></script>",
        icon("play"),
        office = OFFICE_SHELL,
        key = super::ui::asset_key()
    ));
    render(&st, &sess.csrf, "map", "Live map", &b)
        .await
        .into_response()
}

/// Everything the live view needs, in one small document.
pub async fn snapshot(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(r) = guard(&st, &headers).await {
        return r;
    }
    let pool = st.orch.pool();
    let paused = st.orch.is_paused().await.unwrap_or(false);
    let repos = sqlx::query(
        "SELECT s.id, s.external_id, s.mode,
                (SELECT count(*) FROM tickets t WHERE t.service_id = s.id AND t.state NOT LIKE 'closed_%' AND t.state <> 'merged') AS open
         FROM services s WHERE NOT s.archived AND NOT (s.hidden OR s.external_id = ANY($1)) ORDER BY s.external_id",
    )
    .bind(super::repos::hidden_repos())
    .fetch_all(pool)
    .await
    .unwrap_or_default()
    .into_iter()
    .map(|r| json!({"id": r.get::<i64, _>("id"), "name": r.get::<String, _>("external_id"), "mode": r.get::<String, _>("mode"), "open": r.get::<i64, _>("open")}))
    .collect::<Vec<_>>();
    let tickets = sqlx::query(
        "SELECT t.id, t.service_id, coalesce(t.title, '#' || t.external_ref) AS title, t.state, t.level, extract(epoch FROM now() - t.updated_at)::bigint AS age
         FROM tickets t JOIN services s ON s.id = t.service_id
         WHERE NOT s.archived AND NOT (s.hidden OR s.external_id = ANY($1)) AND (t.state NOT LIKE 'closed_%' AND t.state <> 'merged' OR t.updated_at > now() - interval '6 hours')
         ORDER BY t.updated_at DESC LIMIT 300",
    )
    .bind(super::repos::hidden_repos())
    .fetch_all(pool)
    .await
    .unwrap_or_default()
    .into_iter()
    .map(|r| json!({"id": r.get::<i64, _>("id"), "repo": r.get::<i64, _>("service_id"), "title": r.get::<String, _>("title"), "state": r.get::<String, _>("state"), "level": r.get::<Option<i16>, _>("level"), "age": r.get::<i64, _>("age")}))
    .collect::<Vec<_>>();
    let running = sqlx::query("SELECT j.kind, j.ticket_id, extract(epoch FROM now() - j.lease_until)::bigint * -1 AS left_secs, coalesce(t.title, '#' || t.external_ref) AS title FROM jobs j JOIN tickets t ON t.id = j.ticket_id JOIN services s ON s.id = t.service_id WHERE j.status = 'running' AND NOT (s.hidden OR s.external_id = ANY($1))")
        .bind(super::repos::hidden_repos())
        .fetch_all(pool)
        .await
        .unwrap_or_default();
    let mut busy: Vec<Value> = vec![];
    for r in running {
        let kind: String = r.get("kind");
        if let Some(a) = agent_for_job(&kind) {
            busy.push(json!({"agent": a, "kind": kind, "ticket": r.get::<i64, _>("ticket_id"), "title": r.get::<String, _>("title")}));
        }
    }
    busy.extend(super::pulls::busy_reviews(&st));
    let repo_ids: std::collections::HashMap<String, i64> = repos
        .iter()
        .filter_map(|r| Some((r["name"].as_str()?.to_string(), r["id"].as_i64()?)))
        .collect();
    let pulls = super::pulls::map_state(&st, &repo_ids).await;
    let pull_events = sqlx::query("SELECT action, detail, extract(epoch FROM now() - at)::bigint AS secs FROM audit_events WHERE action IN ('pull.reviewed', 'pull.merged') AND at > now() - interval '90 seconds' ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|r| {
            let d: Value = r.get("detail");
            let s = |k: &str| d.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            json!({"key": format!("{}#{}", s("service"), s("pr")), "action": r.get::<String, _>("action"), "verdict": s("verdict"), "secs": r.get::<i64, _>("secs")})
        })
        .collect::<Vec<_>>();
    let recent = sqlx::query("SELECT ticket_id, action, extract(epoch FROM now() - at)::bigint AS secs FROM audit_events WHERE ticket_id IS NOT NULL AND at > now() - interval '90 seconds' ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|r| json!({"ticket": r.get::<i64, _>("ticket_id"), "action": r.get::<String, _>("action"), "secs": r.get::<i64, _>("secs")}))
        .collect::<Vec<_>>();
    Json(json!({"paused": paused, "repos": repos, "tickets": tickets, "busy": busy, "recent": recent, "pulls": pulls, "pull_events": pull_events})).into_response()
}

#[derive(Deserialize)]
pub struct ReplayQuery {
    hours: Option<i64>,
}

/// The audit events of the last N hours with just enough about each ticket, in time order.
pub async fn replay(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<ReplayQuery>,
) -> Response {
    if let Err(r) = guard(&st, &headers).await {
        return r;
    }
    let hours = q.hours.unwrap_or(24).clamp(1, 24 * 14);
    let pool = st.orch.pool();
    let events = sqlx::query(
        "SELECT extract(epoch FROM a.at)::bigint AS t, a.ticket_id, a.action, a.detail
         FROM audit_events a WHERE a.ticket_id IS NOT NULL AND a.at > now() - make_interval(hours => $1::int)
         ORDER BY a.id LIMIT 4000",
    )
    .bind(hours as i32)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let ev: Vec<Value> = events
        .iter()
        .map(|r| {
            let d: Value = r.get("detail");
            // only the few fields the replay needs, never free text
            let small = json!({"to": d.get("to"), "decision": d.get("decision"), "verdict": d.get("verdict"), "run": d.get("run")});
            json!({"t": r.get::<i64, _>("t"), "ticket": r.get::<i64, _>("ticket_id"), "action": r.get::<String, _>("action"), "d": small})
        })
        .collect();
    let ids: Vec<i64> = events
        .iter()
        .filter_map(|r| r.get::<Option<i64>, _>("ticket_id"))
        .collect();
    let tickets = sqlx::query("SELECT t.id, t.service_id, coalesce(t.title, '#' || t.external_ref) AS title, t.level FROM tickets t JOIN services s ON s.id = t.service_id WHERE t.id = ANY($1) AND NOT (s.hidden OR s.external_id = ANY($2))")
        .bind(&ids)
        .bind(super::repos::hidden_repos())
        .fetch_all(pool)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|r| json!({"id": r.get::<i64, _>("id"), "repo": r.get::<i64, _>("service_id"), "title": r.get::<String, _>("title"), "level": r.get::<Option<i16>, _>("level")}))
        .collect::<Vec<_>>();
    let repos = sqlx::query("SELECT id, external_id, mode FROM services WHERE NOT archived AND NOT (hidden OR external_id = ANY($1)) ORDER BY external_id")
        .bind(super::repos::hidden_repos())
        .fetch_all(pool)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|r| json!({"id": r.get::<i64, _>("id"), "name": r.get::<String, _>("external_id"), "mode": r.get::<String, _>("mode"), "open": 0}))
        .collect::<Vec<_>>();
    let now: i64 = sqlx::query_scalar("SELECT extract(epoch FROM now())::bigint")
        .fetch_one(pool)
        .await
        .unwrap_or(0);
    Json(json!({"now": now, "hours": hours, "events": ev, "tickets": tickets, "repos": repos}))
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_job_kind_belongs_to_one_agent() {
        assert_eq!(agent_for_job("triage"), Some("triage"));
        assert_eq!(agent_for_job("develop"), Some("develop"));
        assert_eq!(agent_for_job("pr"), Some("runner"));
        assert_eq!(agent_for_job("merge"), Some("runner"));
        assert_eq!(agent_for_job("ci"), Some("ci"));
        assert_eq!(agent_for_job("review"), Some("review"));
        assert_eq!(agent_for_job("unknown"), None);
    }
}
