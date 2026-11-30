//! Repositories: how far tasklane may go in each, and how the agent should behave there.

use std::sync::Arc;

use axum::extract::{Form, Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;

use super::ui::{ago, empty, head, icon, pager, render, repo_link, url_encode};
use super::{csrf_ok, forbidden, guard, redirect, AppState};
use crate::esc;

#[derive(Deserialize, Default)]
pub struct ListQuery {
    q: Option<String>,
    mode: Option<String>,
    page: Option<u32>,
    per: Option<u32>,
    archived: Option<String>,
    hidden: Option<String>,
    /// A repository whose settings save kept something back, and why (a code from `save_note`).
    fix: Option<i64>,
    why: Option<String>,
}

/// What a settings save says on the Repositories page when it did not apply everything. The address
/// carries only a short code and the words live here, so a link cannot make the console show text
/// of someone else's choosing. Cost: O(1), a match over a fixed set.
fn save_note(code: &str) -> Option<&'static str> {
    match code {
        "browser" => Some("Everything else was saved, but the browser stayed off. It opens only the app the agent starts inside the sandbox: never a website or another service, and it cannot sign in anywhere. So it needs Preview: command and Preview: port first. Fill both, then tick it again."),
        _ => None,
    }
}

/// The names in a `TASKLANE_HIDDEN_REPOS` value: full repository names, comma separated, white space around a name
/// ignored, empty entries dropped. Cost: O(n).
fn parse_hidden(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Repositories kept out of the Repositories list and the live map, by full name: the setting
/// `TASKLANE_HIDDEN_REPOS`, for example `acme/legacy,acme/sandbox`. Their tickets and everything else go on as before;
/// none by default. Unlike the Hide button, a name here is changed in the setting and needs a restart. The setting is
/// read once, the first time it is needed. Cost: O(h) for h names, once; then one copy of the list.
pub(super) fn hidden_repos() -> Vec<String> {
    static NAMES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    NAMES
        .get_or_init(|| parse_hidden(&std::env::var("TASKLANE_HIDDEN_REPOS").unwrap_or_default()))
        .clone()
}

/// `%`, `_` and `\` mean something in a LIKE pattern; the search text is meant literally.
pub(super) fn like_literal(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

pub async fn page(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(lq): Query<ListQuery>,
) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let source = st.orch.config().source_name.clone();
    let q: String =
        lq.q.as_deref()
            .unwrap_or("")
            .trim()
            .chars()
            .take(100)
            .collect();
    let mode_f = lq
        .mode
        .as_deref()
        .filter(|m| matches!(*m, "watch" | "triage" | "full"))
        .unwrap_or("all");
    let per = lq.per.filter(|p| matches!(*p, 12 | 24 | 48)).unwrap_or(12);
    let pattern = format!("%{}%", like_literal(&q));
    // repositories the source no longer lists (account switched, access removed) stay out of sight
    let show_archived = lq.archived.as_deref() == Some("1");
    // repositories a person hid stay out of the list until asked for
    let show_hidden = lq.hidden.as_deref() == Some("1");
    // how many repositories each mode has, for the filter tabs (they follow the search text)
    let mut counts = std::collections::HashMap::new();
    for r in sqlx::query("SELECT mode, count(*) AS n FROM services WHERE external_id ILIKE $1 ESCAPE '\\' AND ($2 OR NOT archived) AND ($3 OR NOT (hidden OR external_id = ANY($4))) GROUP BY mode")
        .bind(&pattern)
        .bind(show_archived)
        .bind(show_hidden)
        .bind(hidden_repos())
        .fetch_all(st.orch.pool())
        .await
        .unwrap_or_default()
    {
        counts.insert(r.get::<String, _>("mode"), r.get::<i64, _>("n"));
    }
    let all_n: i64 = counts.values().sum();
    let total: i64 = if mode_f == "all" {
        all_n
    } else {
        *counts.get(mode_f).unwrap_or(&0)
    };
    let pages = ((total + per as i64 - 1) / per as i64).max(1) as u32;
    let page = lq.page.unwrap_or(1).clamp(1, pages);
    // the prepared environments (docs/design/09), by repository
    let env_on = st.orch.config().envs.enabled();
    let mut env_by: std::collections::HashMap<i64, EnvView> = std::collections::HashMap::new();
    for r in sqlx::query(
        "SELECT service_id, enabled, state, language, test_command, image, size_bytes, error,
                extract(epoch FROM now() - built_at)::bigint AS built_ago
         FROM repo_envs",
    )
    .fetch_all(st.orch.pool())
    .await
    .unwrap_or_default()
    {
        env_by.insert(
            r.get("service_id"),
            EnvView {
                enabled: r.get("enabled"),
                state: r.get("state"),
                language: r.get("language"),
                test_command: r.get("test_command"),
                image: r.get("image"),
                size: r.get("size_bytes"),
                error: r.get("error"),
                built_ago: r.get("built_ago"),
            },
        );
    }
    let rows = sqlx::query(
        "SELECT s.id, s.external_id, s.mode, s.archived, (s.hidden OR s.external_id = ANY($7)) AS hidden, s.hidden AS hidden_by_hand, s.facts, s.agent_profile, s.owner_state, s.owner_name,
                (SELECT count(*) FROM tickets t WHERE t.service_id = s.id AND t.state NOT LIKE 'closed_%' AND t.state <> 'merged') AS open,
                (SELECT count(*) FROM tickets t WHERE t.service_id = s.id AND t.state = 'merged') AS merged,
                (SELECT count(*) FROM tickets t WHERE t.service_id = s.id AND (t.state IN ('awaiting_approval','failed') OR (t.state = 'merged' AND t.remaining IS NOT NULL))) AS attention,
                (SELECT extract(epoch FROM now() - max(t.updated_at))::bigint FROM tickets t WHERE t.service_id = s.id) AS last,
                (SELECT coalesce(sum(coalesce((r.usage->>'tokens_in')::bigint, 0) + coalesce((r.usage->>'tokens_out')::bigint, 0)), 0)::bigint
                   FROM runs r JOIN jobs j ON j.id = r.job_id JOIN tickets t ON t.id = j.ticket_id
                  WHERE t.service_id = s.id AND r.started_at > now() - interval '30 days') AS tokens
         FROM services s
         WHERE s.external_id ILIKE $1 ESCAPE '\\' AND ($2 = 'all' OR s.mode = $2) AND ($5 OR NOT s.archived) AND ($6 OR NOT (s.hidden OR s.external_id = ANY($7)))
         ORDER BY s.archived, s.external_id LIMIT $3 OFFSET $4",
    )
    .bind(&pattern)
    .bind(mode_f)
    .bind(per as i64)
    .bind((page as i64 - 1) * per as i64)
    .bind(show_archived)
    .bind(show_hidden)
    .bind(hidden_repos())
    .fetch_all(st.orch.pool())
    .await
    .unwrap_or_default();
    // the query string without the page number: used by the tabs, the pager and the return link
    let base_qs = |m: &str| {
        let mut v = Vec::new();
        if !q.is_empty() {
            v.push(format!("q={}", url_encode(&q)));
        }
        if m != "all" {
            v.push(format!("mode={m}"));
        }
        if per != 12 {
            v.push(format!("per={per}"));
        }
        if show_archived {
            v.push("archived=1".to_string());
        }
        if show_hidden {
            v.push("hidden=1".to_string());
        }
        v.join("&")
    };
    let here = {
        let b = base_qs(mode_f);
        if page > 1 {
            if b.is_empty() {
                format!("page={page}")
            } else {
                format!("{b}&page={page}")
            }
        } else {
            b
        }
    };

    let mut hidden = String::new();
    if mode_f != "all" {
        hidden.push_str(&format!(
            "<input type=\"hidden\" name=\"mode\" value=\"{mode_f}\">"
        ));
    }
    if per != 12 {
        hidden.push_str(&format!(
            "<input type=\"hidden\" name=\"per\" value=\"{per}\">"
        ));
    }
    if show_archived {
        hidden.push_str("<input type=\"hidden\" name=\"archived\" value=\"1\">");
    }
    if show_hidden {
        hidden.push_str("<input type=\"hidden\" name=\"hidden\" value=\"1\">");
    }
    let mut links = String::new();
    if !q.is_empty() {
        links.push_str("<a class=\"btn ghost\" href=\"/services\">Clear</a>");
    }
    links.push_str(if show_archived {
        "<a class=\"btn ghost\" href=\"/services\">Hide archived</a>"
    } else {
        "<a class=\"btn ghost\" href=\"/services?archived=1\">Show archived</a>"
    });
    links.push_str(if show_hidden {
        "<a class=\"btn ghost\" href=\"/services\">Leave out hidden</a>"
    } else {
        "<a class=\"btn ghost\" href=\"/services?hidden=1\">Show hidden</a>"
    });
    let mut b = head(
        "Repositories",
        "Choose how far tasklane may go in each one. New repositories start in <strong>triage</strong>.",
        &format!(
            "<form method=\"get\" action=\"/services\" class=\"row tight\" role=\"search\"><input type=\"search\" name=\"q\" value=\"{}\" placeholder=\"Search repositories\" style=\"width:16rem\" aria-label=\"Search repositories\" maxlength=\"100\">{hidden}<button class=\"btn\">Search</button>{links}</form>",
            esc(&q),
        ),
    );
    if let (Some(id), Some(note)) = (lq.fix, lq.why.as_deref().and_then(save_note)) {
        let name: Option<String> =
            sqlx::query_scalar("SELECT external_id FROM services WHERE id = $1")
                .bind(id)
                .fetch_optional(st.orch.pool())
                .await
                .ok()
                .flatten();
        if let Some(name) = name {
            b.push_str(&format!(
                "<div class=\"notice warn\"><strong>{}.</strong> {note}</div>",
                esc(&name)
            ));
        }
    }
    b.push_str(
        "<div class=\"card\" style=\"margin-bottom:1rem\"><div class=\"grid g3\">\
<div><span class=\"pill\">watch</span><p class=\"small muted\">Listed only. tasklane does nothing: no reading, no model runs.</p></div>\
<div><span class=\"pill info\">triage</span><p class=\"small muted\">New issues are read and planned, and every plan waits for a person to approve it before anything changes.</p></div>\
<div><span class=\"pill ok\">full</span><p class=\"small muted\">Hands-off: an issue runs from plan to merge on its own, and a person is asked only when something fails. Tick “Ask a person about risky tickets” in a repository's settings to be asked about the risky ones.</p></div></div></div>",
    );
    let tab = |key: &str, label: &str, n: i64| {
        let qs = base_qs(key);
        format!(
            "<a class=\"tab\" href=\"/services{}{}\" aria-current=\"{}\">{label} <span class=\"n\">{n}</span></a>",
            if qs.is_empty() { "" } else { "?" },
            qs,
            if mode_f == key { "true" } else { "false" }
        )
    };
    b.push_str(&format!(
        "<div class=\"tabs\" role=\"navigation\" aria-label=\"Filter by mode\">{}{}{}{}</div>",
        tab("all", "All", all_n),
        tab("full", "Full", *counts.get("full").unwrap_or(&0)),
        tab("triage", "Triage", *counts.get("triage").unwrap_or(&0)),
        tab("watch", "Watch", *counts.get("watch").unwrap_or(&0)),
    ));
    if let Ok(i) = st.orch.instance().await {
        b.push_str(&format!(
            "<p class=\"hint\" style=\"margin:-.4rem 0 1rem\">This install is called <span class=\"mono\">{}</span>. It claims a repository on the ticket source the first time an issue arrives, so a second tasklane on the same repository stays out of its way.</p>",
            esc(&i.tag())
        ));
    }
    if rows.is_empty() {
        b.push_str(&format!(
            "<div class=\"card\">{}</div>",
            if all_n == 0 && q.is_empty() {
                empty("repo", "No repositories yet. Install your GitHub App on a repository; it shows up here within a minute.")
            } else {
                empty("repo", "No repository matches. Clear the search or pick another mode.")
            }
        ));
    }
    b.push_str("<div class=\"grid g2\">");
    let imports = import_notices(&st).await;
    let mut notes_by: std::collections::HashMap<i64, Vec<(i64, String, String)>> =
        Default::default();
    for r in &rows {
        let id: i64 = r.get("id");
        notes_by.insert(
            id,
            tasklane_orchestrator::memory::list(st.orch.pool(), id)
                .await
                .unwrap_or_default(),
        );
    }
    for r in rows {
        let id: i64 = r.get("id");
        let name: String = r.get("external_id");
        let mode: String = r.get("mode");
        let archived: bool = r.get("archived");
        let is_hidden: bool = r.get("hidden");
        let hidden_by_hand: bool = r.get("hidden_by_hand");
        let status_pills = [(archived, "archived"), (is_hidden, "hidden")]
            .iter()
            .filter(|(on, _)| *on)
            .map(|(_, w)| format!("<span class=\"pill\">{w}</span>"))
            .collect::<String>()
            + &env_pill(env_by.get(&id));
        let owner_state: String = r.get("owner_state");
        let owner_name: Option<String> = r.get("owner_name");
        let facts: Value = r.get("facts");
        let profile: Value = r.get("agent_profile");
        let (open, merged, attention): (i64, i64, i64) =
            (r.get("open"), r.get("merged"), r.get("attention"));
        let last: Option<i64> = r.get("last");
        let tokens: i64 = r.get("tokens");
        let link = repo_link(&source, &name);
        let seg = |m: &str| {
            format!(
                "<button name=\"mode\" value=\"{m}\" type=\"submit\" aria-pressed=\"{}\">{m}</button>",
                if mode == m { "true" } else { "false" }
            )
        };
        let lang = facts.get("language").and_then(Value::as_str).unwrap_or("");
        let private = facts
            .get("private")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let protected: String = facts
            .get("protected_paths")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(|p| format!("<span class=\"chip\">{}</span>", esc(p)))
                    .collect()
            })
            .unwrap_or_default();
        let sys = profile.get("system").and_then(Value::as_str).unwrap_or("");
        let testc = profile
            .get("test_command")
            .and_then(Value::as_str)
            .unwrap_or("");
        let pcmd_v = profile
            .get("preview_command")
            .and_then(Value::as_str)
            .unwrap_or("");
        let target_v = profile
            .get("target_branch")
            .and_then(Value::as_str)
            .unwrap_or("");
        let pattern_v = profile
            .get("branch_pattern")
            .and_then(Value::as_str)
            .unwrap_or("");
        let promote_v = profile
            .get("promote_workflow")
            .and_then(Value::as_str)
            .unwrap_or("");
        let browser_v = profile.get("browser").and_then(Value::as_bool) == Some(true);
        let attach_v = profile.get("attachments").and_then(Value::as_bool) != Some(false);
        let careful_v = profile.get("ask_on_risk").and_then(Value::as_bool) == Some(true);
        let nodoubt_v = profile.get("careful").and_then(Value::as_bool) == Some(true);
        let rules_v = profile
            .get("review_rules")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        let skip_v = profile
            .get("review_skip")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let docs_v = tasklane_orchestrator::memory::docs_of(&profile).join("\n");
        let model_v = profile.get("model").and_then(Value::as_str).unwrap_or("");
        let default_v = facts
            .get("default_branch")
            .and_then(Value::as_str)
            .unwrap_or("main");
        let pport_v = profile
            .get("preview_port")
            .and_then(Value::as_i64)
            .map(|p| p.to_string())
            .unwrap_or_default();
        let notice_html: String = format!(
            "{}{}",
            imports.get(&id).map(String::as_str).unwrap_or(""),
            if owner_state == "foreign" {
                format!("<div class=\"notice warn\"><strong>Handled by another tasklane install</strong> ({}). This one leaves the repository alone, so the two do not answer the same issues twice.\
<form method=\"post\" action=\"/services/{id}/takeover\" style=\"margin-top:.5rem\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><input type=\"hidden\" name=\"ret\" value=\"{here}\"><button class=\"btn small danger\" data-confirm=\"Take this repository over? The other install loses it and stops acting on it.\">Take over</button></form></div>", esc(owner_name.as_deref().unwrap_or("unknown")), sess.csrf)
            } else {
                String::new()
            }
        );
        b.push_str(&format!(
            "<div class=\"card repo-card\"><div class=\"row tight\" style=\"align-items:center;gap:.5rem\"><h2 style=\"margin:0\">{}</h2>{}{}{}{}</div>\
<form method=\"post\" action=\"/services/{id}/mode\" style=\"margin:.8rem 0\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><input type=\"hidden\" name=\"ret\" value=\"{here}\"><div class=\"seg\" role=\"group\" aria-label=\"Mode\">{}{}{}</div></form>\
{}<div class=\"row tight muted small\" style=\"gap:1rem;margin-bottom:.6rem\"><span>{open} open</span><span>{merged} merged</span>{}<span title=\"Model tokens used in the last 30 days\">{} tokens (30 d)</span>{}<span>{}</span></div>\
<details style=\"margin-top:.7rem\"><summary class=\"btn small\">Settings and protected paths</summary><h3 style=\"margin-top:.9rem\">Protected paths</h3><div>{}</div><p class=\"hint\">Changes to these always need approval of the exact diff, on top of the built-in list (CI config, Dockerfiles, migrations, keys).</p><form method=\"post\" action=\"/services/{id}/profile\" style=\"margin-top:.8rem\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><input type=\"hidden\" name=\"ret\" value=\"{here}\">\
<div class=\"field\"><label for=\"s{id}\">Instructions for the agent</label><textarea id=\"s{id}\" name=\"system\" maxlength=\"4000\" placeholder=\"For example: follow the existing code style; never change generated files.\">{}</textarea></div>\
<div class=\"field\"><label for=\"t{id}\">Test command the agent may run</label><input id=\"t{id}\" type=\"text\" name=\"test_command\" maxlength=\"200\" value=\"{}\" placeholder=\"pytest -q\"><div class=\"hint\">One command, no parentheses or line breaks.</div></div>\
<div class=\"field\"><label for=\"pc{id}\">Preview: command that starts the app</label><input id=\"pc{id}\" type=\"text\" name=\"preview_command\" maxlength=\"300\" value=\"{}\" placeholder=\"python3 -m http.server 3000\"></div><div class=\"field\"><label for=\"pp{id}\">Preview: port</label><input id=\"pp{id}\" type=\"text\" name=\"preview_port\" maxlength=\"5\" value=\"{}\" placeholder=\"3000\"><div class=\"hint\">Lets the developer agent look at what it builds (a screenshot, with Obscura). Needs the sandbox image built with Obscura; see the operations guide. Leave both empty to turn it off.</div></div>\
<div class=\"field\"><label for=\"br{id}\"><input id=\"br{id}\" type=\"checkbox\" name=\"browser\" value=\"on\"{}> Let the developer use a browser</label><div class=\"hint\">Needs the preview above; without one it stays off. The developer can then open the app, click, type, read the page, the console messages and the network requests, and take screenshots, only on the preview address inside the sandbox: not websites, not other services, and it cannot sign in anywhere. Works with the Docker sandbox built with Obscura and the egress-limited network (see the operations guide).</div></div>\
<div class=\"field\"><label for=\"at{id}\"><input id=\"at{id}\" type=\"checkbox\" name=\"attachments\" value=\"on\"{}> Let the agents look at pictures and PDFs in the issue</label><div class=\"hint\">Screenshots and PDF files (up to 5, 5 MB each) shown in the issue or its comments are downloaded by tasklane and opened by the agent. Files from people with no link to the repository are seen by triage only, never by the developer. Turn this off if issues may hold private pictures.</div></div>\
<div class=\"field\"><label for=\"ar{id}\"><input id=\"ar{id}\" type=\"checkbox\" name=\"ask_on_risk\" value=\"on\"{}> Ask a person about risky tickets, even in full mode</label><div class=\"hint\">Off (the default): full mode runs on its own from issue to merge, and a person is needed only when something fails. On: a risky ticket waits for approval first, meaning a high risk level, an issue from someone who is not a collaborator, a change to a protected path or a very big change, or a reviewer who wants a person to decide.</div></div>
<div class=\"field\"><label for=\"nd{id}\"><input id=\"nd{id}\" type=\"checkbox\" name=\"careful\" value=\"on\"{}> Ask instead of assuming (for repositories that handle money or data)</label><div class=\"hint\">Off (the default): the agents make a reasonable assumption and state it in the plan. On: triage puts anything the work depends on that nobody settled, such as how real data looks when only an example is given, into questions, and the ticket waits for the reporter; the developer changes only what the ticket asks, takes the narrower reading and says what a person must check against real data; the reviewer says what it could not verify.</div></div>
<div class=\"field\"><label for=\"rr{id}\">Review rules for this repository</label><textarea id=\"rr{id}\" name=\"review_rules\" rows=\"3\" placeholder=\"Every new table has a migration&#10;New screens are translated to both languages\">{}</textarea><div class=\"hint\">One rule per line (up to 10). The reviewer checks them besides its fixed list: a change that breaks one is sent back to the developer as a <code>repo_rules</code> finding. The fixed list is <code>ticket_mismatch</code>, <code>bug</code>, <code>security</code>, <code>missing_tests</code>, <code>breaks_existing</code>, <code>repo_rules</code> and <code>performance</code>.</div></div>
<div class=\"field\"><label for=\"rs{id}\">The reviewer may not block on</label><input id=\"rs{id}\" type=\"text\" name=\"review_skip\" maxlength=\"200\" value=\"{}\" placeholder=\"performance, missing_tests\"><div class=\"hint\">Categories, separated by commas, that the reviewer only notes on the issue and never sends back. Empty means all seven can block.</div></div>
<div class=\"field\"><label for=\"tb{id}\">Branch pull requests go to</label><input id=\"tb{id}\" type=\"text\" name=\"target_branch\" maxlength=\"100\" value=\"{}\" placeholder=\"{}\"><div class=\"hint\">Empty means the default branch. With another branch (for example dev), the issue stays open after the merge and tasklane closes it once the change reaches the default branch.</div></div>\
<div class=\"field\"><label for=\"bp{id}\">Branch name pattern</label><input id=\"bp{id}\" type=\"text\" name=\"branch_pattern\" maxlength=\"100\" value=\"{}\" placeholder=\"tasklane/{{id}}\"><div class=\"hint\">How tasklane names the branch it works on. Use it when the repository checks branch names, for example <code>{{type}}/{{issue}}-{{slug}}</code> gives <code>feature/123-short-title</code>. Placeholders: <code>{{id}}</code> ticket number, <code>{{issue}}</code> issue number, <code>{{slug}}</code> the title in short, <code>{{type}}</code> <code>fix</code> for an issue with a bug label and <code>feature</code> otherwise. It needs <code>{{id}}</code> or <code>{{issue}}</code>. Empty means <code>tasklane/{{id}}</code>.</div></div>\
<div class=\"field\"><label for=\"pw{id}\">Promote workflow</label><input id=\"pw{id}\" type=\"text\" name=\"promote_workflow\" maxlength=\"100\" value=\"{}\" placeholder=\"promote-to-production.yml\"><div class=\"hint\">The file name, under <code>.github/workflows</code>, of the workflow that moves the release branch forward and creates the production tag. Set it and the ticket page shows the clicks to run it once a change is merged. Empty means the page gives the steps by hand.</div></div>\
<div class=\"field\"><label for=\"dc{id}\">Documents the agents read first</label><textarea id=\"dc{id}\" name=\"docs\" rows=\"3\" placeholder=\"CONTRIBUTING.md&#10;docs/architecture.md\">{}</textarea><div class=\"hint\">One path inside the repository per line. The agents are told to read them before they start, when they exist.</div></div>\
<div class=\"field\"><label for=\"md{id}\">Model</label><input id=\"md{id}\" type=\"text\" name=\"model\" maxlength=\"100\" value=\"{}\" placeholder=\"account default\"><div class=\"hint\">Empty uses the default of the connected Claude account, which can change. Set a name such as claude-sonnet-5-5 to pin it. The ticket page shows the model each run reported.</div></div>\
<button class=\"btn primary small\">Save</button></form>{}</details></div>",
            if link.is_empty() { esc(&name) } else { format!("<a href=\"{}\" target=\"_blank\" rel=\"noopener\">{} {}</a>", esc(&link), esc(&name), icon("external")) },
            status_pills,
            if private { "<span class=\"pill\">private</span>" } else { "<span class=\"pill warn\" title=\"Anyone can open issues on a public repository\">public</span>" },
            if lang.is_empty() { String::new() } else { format!("<span class=\"pill info\">{}</span>", esc(lang)) },
            if attention > 0 { format!("<span class=\"pill warn\">{attention} need you</span>") } else { String::new() },
            sess.csrf,
            seg("watch"),
            seg("triage"),
            seg("full"),
            notice_html,
            {
                let import = if archived || mode == "watch" {
                    String::new()
                } else {
                    format!("<form method=\"post\" action=\"/services/{id}/import\" style=\"display:inline\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><input type=\"hidden\" name=\"ret\" value=\"{here}\"><button class=\"btn small\" title=\"Issues that were already open before tasklane was connected are not picked up on their own. This turns them into tickets.\" data-confirm=\"Turn the open issues of this repository into tickets? In triage mode the agent will comment on each.\">Import open issues</button></form>", sess.csrf)
                };
                let (to, label, tip) = if is_hidden {
                    ("0", "Show in list", "Bring this repository back into the list.")
                } else {
                    ("1", "Hide from list", "Keep this repository out of the list. It keeps working as before.")
                };
                // a name in TASKLANE_HIDDEN_REPOS is changed in the setting, not with a button
                if is_hidden && !hidden_by_hand {
                    import
                } else {
                    format!("{import}<form method=\"post\" action=\"/services/{id}/hide\" style=\"display:inline\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><input type=\"hidden\" name=\"ret\" value=\"{here}\"><input type=\"hidden\" name=\"hide\" value=\"{to}\"><button class=\"btn small ghost\" title=\"{tip}\">{label}</button></form>", sess.csrf)
                }
            },
            human_tokens(tokens),
            last.map(|s| format!("<span>active {}</span>", ago(s))).unwrap_or_else(|| "<span>no activity yet</span>".into()),
            if mode == "full" { "<span class=\"pill ok\">working on its own</span>" } else if mode == "watch" { "<span class=\"pill\">idle</span>" } else { "<span class=\"pill info\">asks first</span>" },
            if protected.is_empty() { "<span class=\"muted small\">none detected</span>".to_string() } else { protected },
            sess.csrf,
            esc(sys),
            esc(testc),
            esc(pcmd_v),
            esc(&pport_v),
            if browser_v { " checked" } else { "" },
            if attach_v { " checked" } else { "" },
            if careful_v { " checked" } else { "" },
            if nodoubt_v { " checked" } else { "" },
            esc(&rules_v),
            esc(&skip_v),
            esc(target_v),
            esc(default_v),
            esc(pattern_v),
            esc(promote_v),
            esc(&docs_v),
            esc(model_v),
            notes_html(id, notes_by.get(&id).map(Vec::as_slice).unwrap_or(&[]), &sess.csrf, &here)
                + &env_html(id, env_on, env_by.get(&id), &sess.csrf, &here)
        ));
    }
    b.push_str("</div>");
    if total > 0 {
        let qs = base_qs(mode_f);
        b.push_str(&pager(
            &format!("/services{}{}", if qs.is_empty() { "" } else { "?" }, qs),
            page,
            pages,
            total,
            per,
        ));
    }
    render(&st, &sess.csrf, "repos", "Repositories", &b)
        .await
        .into_response()
}

/// A repository's prepared environment as the card shows it.
struct EnvView {
    enabled: bool,
    state: String,
    language: Option<String>,
    test_command: Option<String>,
    image: Option<String>,
    size: Option<i64>,
    error: Option<String>,
    built_ago: Option<i64>,
}

fn env_pill(env: Option<&EnvView>) -> String {
    match env {
        Some(e) if e.enabled => {
            let (class, word) = match e.state.as_str() {
                "ready" => ("ok", "environment ready"),
                "failed" => ("bad", "environment failed"),
                "unsupported" => ("warn", "environment not possible"),
                _ => ("info", "environment building"),
            };
            format!("<span class=\"pill {class}\">{word}</span>")
        }
        _ => String::new(),
    }
}

fn env_html(id: i64, configured: bool, env: Option<&EnvView>, csrf: &str, here: &str) -> String {
    let mut h = String::from(
        "<h3 style=\"margin-top:1.1rem\">Environment for the developer</h3><p class=\"hint\">The runtime and the dependencies of this repository, installed in the developer's sandbox so it can run the tests. It is built outside the sandbox from the dependency files of the branch pull requests go to, with no secret and a route to the package index only; the sandbox itself still has no network. A change to the dependency files takes effect once it is merged.</p>",
    );
    if !configured {
        h.push_str("<p class=\"muted small\">Not set up on this server: it needs <code>TASKLANE_ENV_NETWORK</code> and <code>TASKLANE_ENV_PROXY</code> (see the design note 09).</p>");
        return h;
    }
    let form = |action: &str, label: &str, class: &str| {
        format!(
            "<form method=\"post\" action=\"/services/{id}/env\" style=\"display:inline\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><input type=\"hidden\" name=\"ret\" value=\"{}\"><button class=\"btn {class} small\" name=\"action\" value=\"{action}\">{label}</button></form> ",
            esc(csrf),
            esc(here)
        )
    };
    match env {
        Some(e) if e.enabled => {
            let (class, word) = match e.state.as_str() {
                "ready" => ("ok", "ready"),
                "failed" => ("bad", "failed"),
                "unsupported" => ("warn", "not possible"),
                "building" => ("info", "building now"),
                _ => ("info", "waiting to be built"),
            };
            h.push_str(&format!("<p><span class=\"pill {class}\">{word}</span>"));
            if let Some(l) = &e.language {
                h.push_str(&format!(" <span class=\"muted small\">{}</span>", esc(l)));
            }
            if let Some(i) = &e.image {
                let short = i.rsplit(':').next().unwrap_or("");
                h.push_str(&format!(
                    " <span class=\"muted small\">image <code>{}</code>",
                    esc(short)
                ));
                if let Some(b) = e.size {
                    h.push_str(&format!(", {} MB", b / 1_000_000));
                }
                if let Some(a) = e.built_ago {
                    h.push_str(&format!(", built {}", ago(a)));
                }
                h.push_str("</span>");
            }
            h.push_str("</p>");
            if let Some(t) = &e.test_command {
                h.push_str(&format!("<p class=\"muted small\">Test command the developer may run: <code>{}</code> (the one above, if you set one, wins)</p>", esc(t)));
            }
            if let Some(err) = e.error.as_deref().filter(|x| !x.is_empty()) {
                h.push_str(&format!("<p class=\"muted small\">{}</p>", esc(err)));
            }
            h.push_str(&form("rebuild", "Check again", ""));
            h.push_str(&form("disable", "Turn off", "danger"));
        }
        _ => {
            h.push_str("<p class=\"muted small\">Off. The developer runs in the shared sandbox image, which has no Python and cannot run this repository's tests.</p>");
            h.push_str(&form("enable", "Prepare environment", "primary"));
        }
    }
    h
}

#[derive(Deserialize)]
pub struct EnvIn {
    csrf: String,
    action: String,
    ret: Option<String>,
}

/// Turn a repository's prepared environment on or off, or have it looked at again. The environment itself
/// is built by the loop in the daemon, never by this request.
pub async fn set_env(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<EnvIn>,
) -> Response {
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    let pool = st.orch.pool();
    let done = match f.action.as_str() {
        "enable" => sqlx::query(
            "INSERT INTO repo_envs (service_id, enabled, state) SELECT id, true, 'queued' FROM services WHERE id = $1
             ON CONFLICT (service_id) DO UPDATE SET enabled = true, state = 'queued', error = NULL, checked_at = NULL, updated_at = now()",
        )
        .bind(id)
        .execute(pool)
        .await,
        "disable" => sqlx::query("UPDATE repo_envs SET enabled = false, updated_at = now() WHERE service_id = $1")
            .bind(id)
            .execute(pool)
            .await,
        "rebuild" => sqlx::query(
            "UPDATE repo_envs SET state = 'queued', error = NULL, checked_at = NULL, updated_at = now()
             WHERE service_id = $1 AND enabled AND state <> 'building'",
        )
        .bind(id)
        .execute(pool)
        .await,
        _ => return (axum::http::StatusCode::UNPROCESSABLE_ENTITY, "unknown action").into_response(),
    };
    if done.is_ok() {
        let _ = sqlx::query("INSERT INTO audit_events (actor, action, detail) VALUES ('console:admin', 'service.env', $1)")
            .bind(json!({"service_id": id, "action": f.action}))
            .execute(pool)
            .await;
    }
    back(f.ret.as_deref())
}

/// 1234 -> "1.2k", 3500000 -> "3.5M".
fn human_tokens(n: i64) -> String {
    match n {
        n if n >= 1_000_000 => format!("{:.1}M", n as f64 / 1e6),
        n if n >= 1_000 => format!("{:.1}k", n as f64 / 1e3),
        n => n.to_string(),
    }
}

/// The notes the agents are given for one repository, with a form to add one.
fn notes_html(id: i64, notes: &[(i64, String, String)], csrf: &str, here: &str) -> String {
    let mut h = String::from("<h3 style=\"margin-top:1.1rem\">Notes for the agents</h3><p class=\"hint\">Short facts every agent is told about this repository, for example &ldquo;the staging branch is develop&rdquo;. Only you write these. Do not put secrets here: the agents can repeat what they are told.</p>");
    for (nid, fact, who) in notes {
        h.push_str(&format!(
            "<form method=\"post\" action=\"/services/{id}/notes/{nid}/delete\" class=\"row tight\" style=\"align-items:flex-start;gap:.5rem;margin:.3rem 0\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><input type=\"hidden\" name=\"ret\" value=\"{}\"><span style=\"flex:1\">{}<br><span class=\"muted small\">{}</span></span><button class=\"btn small ghost\" data-confirm=\"Remove this note?\">Remove</button></form>",
            esc(csrf),
            esc(here),
            esc(fact),
            esc(who)
        ));
        h.push_str(&format!(
            "<details style=\"margin:-.1rem 0 .4rem\"><summary class=\"muted small\" style=\"cursor:pointer\">Edit</summary><form method=\"post\" action=\"/knowledge/notes/{nid}/edit\" class=\"row tight\" style=\"gap:.5rem;margin-top:.3rem\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><input type=\"hidden\" name=\"ret\" value=\"{}\"><input type=\"text\" name=\"fact\" value=\"{}\" maxlength=\"1000\" style=\"flex:1\" aria-label=\"Note\"><button class=\"btn small\">Save</button></form></details>",
            esc(csrf),
            esc(here),
            esc(fact)
        ));
    }
    h.push_str(&format!(
        "<form method=\"post\" action=\"/services/{id}/notes\" style=\"margin-top:.5rem\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><input type=\"hidden\" name=\"ret\" value=\"{}\"><div class=\"field\"><label for=\"n{id}\">New note</label><input id=\"n{id}\" type=\"text\" name=\"fact\" maxlength=\"1000\" placeholder=\"The staging branch is develop\"></div><button class=\"btn small\">Add note</button></form>",
        esc(csrf),
        esc(here)
    ));
    h
}

#[derive(Deserialize)]
pub struct NoteIn {
    csrf: String,
    fact: String,
    ret: Option<String>,
}

#[derive(Deserialize)]
pub struct NoteDeleteIn {
    csrf: String,
    ret: Option<String>,
}

pub async fn add_note(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<NoteIn>,
) -> Response {
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    match tasklane_orchestrator::memory::add(st.orch.pool(), id, &f.fact, "console:admin").await {
        Ok(_) => back(f.ret.as_deref()),
        Err(_) => (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "a note needs 1 to 1000 characters",
        )
            .into_response(),
    }
}

pub async fn delete_note(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((id, nid)): Path<(i64, i64)>,
    Form(f): Form<NoteDeleteIn>,
) -> Response {
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    let _ = tasklane_orchestrator::memory::delete(st.orch.pool(), id, nid).await;
    back(f.ret.as_deref())
}

#[derive(Deserialize)]
pub struct ModeIn {
    csrf: String,
    mode: String,
    ret: Option<String>,
}

/// The page query a form wants to return to, if it is a plain query string. Cost: O(len), at most 300 bytes.
fn plain_query(ret: Option<&str>) -> Option<&str> {
    ret.filter(|r| {
        r.len() <= 300
            && r.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"=&%+-_.~".contains(&b))
    })
    .filter(|r| !r.is_empty())
}

/// Back to the same filtered page after a change. Only a plain query string is accepted.
fn back(ret: Option<&str>) -> Response {
    match plain_query(ret) {
        Some(r) => redirect(&format!("/services?{r}")),
        None => redirect("/services"),
    }
}

/// Back to the same page with a note (`save_note`) about repository `id`, scrolled to its browser switch
/// (the card's settings open by themselves when the address points inside them).
fn back_noted(ret: Option<&str>, id: i64, code: &str) -> Response {
    let keep = plain_query(ret)
        .map(|r| format!("{r}&"))
        .unwrap_or_default();
    redirect(&format!("/services?{keep}fix={id}&why={code}#br{id}"))
}

pub async fn set_mode(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<ModeIn>,
) -> Response {
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    if !matches!(f.mode.as_str(), "watch" | "triage" | "full") {
        return (axum::http::StatusCode::UNPROCESSABLE_ENTITY, "unknown mode").into_response();
    }
    let _ = sqlx::query("UPDATE services SET mode = $2 WHERE id = $1")
        .bind(id)
        .bind(&f.mode)
        .execute(st.orch.pool())
        .await;
    let _ = sqlx::query("INSERT INTO audit_events (actor, action, detail) VALUES ('console:admin', 'service.mode', $1)")
        .bind(json!({"service_id": id, "mode": f.mode}))
        .execute(st.orch.pool())
        .await;
    if f.mode == "watch" {
        // a repository nobody acts on gives its claim back, so another install may take it
        let orch = st.orch.clone();
        tokio::spawn(async move { orch.release_owner(id).await });
    }
    back(f.ret.as_deref())
}

#[derive(Deserialize)]
pub struct HideIn {
    csrf: String,
    hide: String,
    ret: Option<String>,
}

/// Keep a repository out of the list, or bring it back. Nothing else about it changes.
pub async fn set_hidden(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<HideIn>,
) -> Response {
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    let hide = f.hide == "1";
    let _ = sqlx::query("UPDATE services SET hidden = $2 WHERE id = $1")
        .bind(id)
        .bind(hide)
        .execute(st.orch.pool())
        .await;
    let _ = sqlx::query("INSERT INTO audit_events (actor, action, detail) VALUES ('console:admin', 'service.hidden', $1)")
        .bind(json!({"service_id": id, "hidden": hide}))
        .execute(st.orch.pool())
        .await;
    back(f.ret.as_deref())
}

#[derive(Deserialize)]
pub struct TakeoverIn {
    csrf: String,
    ret: Option<String>,
}

pub async fn take_over(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<TakeoverIn>,
) -> Response {
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    match st.orch.take_over(id).await {
        Ok(_) => back(f.ret.as_deref()),
        Err(e) => {
            eprintln!("take over {id}: {e}");
            (
                axum::http::StatusCode::BAD_GATEWAY,
                "The take-over did not work. The ticket source refused or could not be reached; try again in a minute.",
            )
                .into_response()
        }
    }
}

/// Turn the issues that were already open into tickets (the first poll only sets a baseline).
pub async fn import_open(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<TakeoverIn>,
) -> Response {
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    match st.orch.start_import(id).await {
        Ok(()) => back(f.ret.as_deref()),
        Err(e) => {
            eprintln!("import open issues {id}: {e}");
            (
                axum::http::StatusCode::BAD_GATEWAY,
                "The import did not start. Try again in a minute.",
            )
                .into_response()
        }
    }
}

/// What the last import of each repository did, as a line for its card (kept for a day).
async fn import_notices(st: &AppState) -> std::collections::HashMap<i64, String> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT key, value FROM sync_state WHERE key LIKE 'import\\_%' AND updated_at > now() - interval '1 day'",
    )
    .fetch_all(st.orch.pool())
    .await
    .unwrap_or_default();
    rows.into_iter()
        .filter_map(|(k, v)| {
            let id: i64 = k.strip_prefix("import_")?.parse().ok()?;
            let v: Value = serde_json::from_str(&v).ok()?;
            let n = |k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
            let text = match v.get("state").and_then(Value::as_str)? {
                "running" => "Importing the open issues… reload in a minute.".to_string(),
                "failed" => "The last import did not finish. Press Import open issues again.".to_string(),
                _ => format!(
                    "Import finished: {} new ticket(s){}{}.",
                    n("created"),
                    if n("held") > 0 {
                        format!(", {} held back because many tickets wait for triage (press Import again later)", n("held"))
                    } else {
                        String::new()
                    },
                    if v.get("more").and_then(Value::as_bool) == Some(true) {
                        "; the repository has more open issues than the 2000 that were looked at"
                    } else {
                        ""
                    }
                ),
            };
            Some((id, format!("<div class=\"notice\">{}</div>", esc(&text))))
        })
        .collect()
}

#[derive(Deserialize)]
pub struct ProfileIn {
    csrf: String,
    system: String,
    test_command: String,
    #[serde(default)]
    preview_command: String,
    #[serde(default)]
    preview_port: String,
    #[serde(default)]
    target_branch: String,
    #[serde(default)]
    branch_pattern: String,
    #[serde(default)]
    promote_workflow: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    docs: String,
    #[serde(default)]
    browser: Option<String>,
    #[serde(default)]
    attachments: Option<String>,
    #[serde(default)]
    ask_on_risk: Option<String>,
    #[serde(default)]
    careful: Option<String>,
    #[serde(default)]
    review_rules: String,
    #[serde(default)]
    review_skip: String,
    ret: Option<String>,
}

pub async fn set_profile(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<ProfileIn>,
) -> Response {
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    let system = f.system.trim();
    let cmd = f.test_command.trim();
    if system.chars().count() > 4000
        || cmd.chars().count() > 200
        || cmd.contains('\n')
        || cmd.contains('\r')
        || cmd.contains('(')
        || cmd.contains(')')
    {
        return (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "invalid agent settings",
        )
            .into_response();
    }
    // The preview (an app the agent can look at) is both a command and a port, or neither.
    let pcmd = f.preview_command.trim();
    let pport = f.preview_port.trim();
    let port: Option<u16> = pport.parse().ok().filter(|p| *p >= 1024);
    if pcmd.chars().count() > 300
        || pcmd.contains('\n')
        || pcmd.contains('\r')
        || pcmd.contains('\0')
        || (pcmd.is_empty() != pport.is_empty())
        || (!pport.is_empty() && port.is_none())
    {
        return (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "the preview needs a one-line command and a port from 1024 to 65535, or both left empty",
        )
            .into_response();
    }
    let docs: Vec<String> = f
        .docs
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    if docs.len() > 20
        || docs
            .iter()
            .any(|d| !tasklane_orchestrator::memory::valid_doc_path(d))
    {
        return (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "documents: up to 20 paths inside the repository, one per line, letters digits and . _ / - only, no ..",
        )
            .into_response();
    }
    // The browser looks only at the preview, so it needs one. The rest of the form is still saved and
    // the page says why the browser stayed off, instead of throwing everything away.
    let browser_asked = f.browser.as_deref() == Some("on");
    let browser = browser_asked && !pcmd.is_empty() && port.is_some();
    let model = f.model.trim();
    if model.len() > 100
        || !model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:[]/-".contains(&b))
        || model.starts_with('-')
    {
        return (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "the model name may use letters, digits and . _ : [ ] / - only",
        )
            .into_response();
    }
    let target = f.target_branch.trim();
    if target.len() > 100
        || !target
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._/-".contains(&b))
        || target.starts_with('-')
        || target.contains("..")
    {
        return (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "the branch name may use letters, digits and . _ / - only",
        )
            .into_response();
    }
    if !target.is_empty() && st.orch.branch_exists(id, target).await == Some(false) {
        return (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "that branch does not exist in the repository: create it first, or leave the field empty",
        )
            .into_response();
    }
    let pattern = f.branch_pattern.trim();
    if !pattern.is_empty() {
        if let Err(why) = tasklane_orchestrator::branch::valid_pattern(pattern) {
            return (axum::http::StatusCode::UNPROCESSABLE_ENTITY, why).into_response();
        }
    }
    let promote = f.promote_workflow.trim();
    if promote.len() > 100
        || !promote
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        || promote.starts_with(['-', '.'])
    {
        return (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "the workflow is a file name: letters, digits and . _ - only",
        )
            .into_response();
    }
    let rules: Vec<String> = f
        .review_rules
        .lines()
        .map(|l| l.trim().chars().take(200).collect::<String>())
        .filter(|l| !l.is_empty())
        .take(10)
        .collect();
    let mut skip: Vec<String> = Vec::new();
    for word in f
        .review_skip
        .split([',', ' ', '\n'])
        .map(str::trim)
        .filter(|w| !w.is_empty())
    {
        if !tasklane_core::REVIEW_CATEGORIES.contains(&word) {
            return (
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                format!(
                    "\"{word}\" is not a category the reviewer can block on: use {}",
                    tasklane_core::REVIEW_CATEGORIES.join(", ")
                ),
            )
                .into_response();
        }
        if !skip.iter().any(|s| s == word) {
            skip.push(word.to_string());
        }
    }
    let _ = sqlx::query("UPDATE services SET agent_profile = agent_profile || $2 WHERE id = $1")
        .bind(id)
        .bind(json!({"system": system, "test_command": cmd, "preview_command": pcmd, "preview_port": port, "target_branch": target, "branch_pattern": pattern, "promote_workflow": promote, "model": model, "docs": docs, "browser": browser, "attachments": f.attachments.as_deref() == Some("on"), "ask_on_risk": f.ask_on_risk.as_deref() == Some("on"), "careful": f.careful.as_deref() == Some("on"), "review_rules": rules, "review_skip": skip}))
        .execute(st.orch.pool())
        .await;
    let _ = sqlx::query("INSERT INTO audit_events (actor, action, detail) VALUES ('console:admin', 'service.profile', $1)")
        .bind(json!({"service_id": id}))
        .execute(st.orch.pool())
        .await;
    if browser_asked && !browser {
        return back_noted(f.ret.as_deref(), id, "browser");
    }
    back(f.ret.as_deref())
}

#[cfg(test)]
mod tests {
    use super::parse_hidden;

    #[test]
    fn the_hidden_setting_is_full_names_separated_by_commas() {
        assert_eq!(parse_hidden(""), Vec::<String>::new());
        assert_eq!(parse_hidden(" , ,"), Vec::<String>::new());
        assert_eq!(
            parse_hidden("acme/legacy, acme/sandbox ,,acme/old"),
            vec!["acme/legacy", "acme/sandbox", "acme/old"]
        );
    }
}
