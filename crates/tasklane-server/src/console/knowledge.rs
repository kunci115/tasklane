//! Knowledge: what the team tells every agent, in one place. Notes for every repository, an overview
//! of each repository's notes and documents to read first, and editing of any note.

use std::sync::Arc;

use axum::extract::{Form, Path, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use sqlx::Row;

use super::ui::{empty, head, icon, render};
use super::{csrf_ok, forbidden, guard, redirect, AppState};
use crate::esc;

/// The Accurate modules an agent may read unless the owner names others (what a finance import touches).
const ACCURATE_DEFAULT_MODULES: [&str; 10] = [
    "other-payment",
    "purchase-payment",
    "purchase-invoice",
    "journal-voucher",
    "sales-invoice",
    "sales-receipt",
    "glaccount",
    "vendor",
    "customer",
    "item",
];

pub async fn page(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let global = tasklane_orchestrator::memory::list_global(st.orch.pool())
        .await
        .unwrap_or_default();
    let mut b = head(
        "Knowledge",
        "What you tell every agent. Only people write these; nothing a model or a ticket says is saved here.",
        "",
    );
    b.push_str("<div class=\"card\" style=\"margin-bottom:1rem\"><h2>For every repository</h2><p class=\"hint\">Short facts that hold everywhere, for example &ldquo;answer in Indonesian&rdquo; or &ldquo;never add a new dependency without a ticket&rdquo;. Do not put secrets here: the agents can repeat what they are told.</p>");
    if global.is_empty() {
        b.push_str(&empty("file", "No notes for every repository yet"));
    }
    for (nid, fact, who) in &global {
        b.push_str(&note_row(*nid, fact, who, &sess.csrf, "/knowledge", true));
    }
    b.push_str(&format!(
        "<form method=\"post\" action=\"/knowledge/notes\" style=\"margin-top:.8rem\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><div class=\"field\"><label for=\"gn\">New note</label><input id=\"gn\" type=\"text\" name=\"fact\" maxlength=\"1000\" required></div><button class=\"btn small primary\">{} Add note</button></form></div>",
        sess.csrf,
        icon("plus")
    ));

    b.push_str(&sources_html(&st, &sess.csrf).await);
    b.push_str(&tools_html(&st, &sess.csrf).await);
    let rows = sqlx::query(
        "SELECT s.id, s.external_id, s.agent_profile,
                (SELECT count(*) FROM memory_notes m WHERE m.service_id = s.id) AS notes
         FROM services s WHERE NOT s.archived AND NOT (s.hidden OR s.external_id = ANY($1))
         ORDER BY s.external_id",
    )
    .bind(super::repos::hidden_repos())
    .fetch_all(st.orch.pool())
    .await
    .unwrap_or_default();
    b.push_str("<div class=\"card flush\"><div class=\"scroll\"><table><thead><tr><th>Repository</th><th>Notes</th><th>Documents to read first</th><th>Instructions</th><th></th></tr></thead><tbody>");
    for r in rows {
        let id: i64 = r.get("id");
        let name: String = r.get("external_id");
        let profile: serde_json::Value = r.get("agent_profile");
        let notes: i64 = r.get("notes");
        let docs = tasklane_orchestrator::memory::docs_of(&profile);
        let has_sys = profile
            .get("system")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|s| !s.is_empty());
        b.push_str(&format!(
            "<tr><td>{}</td><td>{notes}</td><td>{}</td><td>{}</td><td style=\"text-align:right\"><a class=\"btn small\" href=\"/services?q={}\">Edit</a></td></tr>",
            esc(&name),
            if docs.is_empty() {
                "<span class=\"muted small\">none</span>".to_string()
            } else {
                docs.iter()
                    .map(|d| format!("<span class=\"chip\">{}</span>", esc(d)))
                    .collect()
            },
            if has_sys { "yes" } else { "<span class=\"muted small\">none</span>" },
            super::ui::url_encode(&name),
        ));
        let _ = id;
    }
    b.push_str("</tbody></table></div></div>");
    b.push_str("<p class=\"hint\">Notes, documents and instructions for one repository are edited on its card under Repositories. What is listed here is exactly what the agents are given, together with the repository's own <code>.tasklane.yml</code>.</p>");
    render(&st, &sess.csrf, "knowledge", "Knowledge", &b)
        .await
        .into_response()
}

/// One note with an edit form (collapsed) and a remove button.
pub(super) fn note_row(
    nid: i64,
    fact: &str,
    who: &str,
    csrf: &str,
    ret: &str,
    global: bool,
) -> String {
    let delete = if global {
        format!("<form method=\"post\" action=\"/knowledge/notes/{nid}/delete\" style=\"margin-top:.3rem\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><button class=\"btn small ghost\" data-confirm=\"Remove this note?\">Remove</button></form>", esc(csrf))
    } else {
        String::new()
    };
    format!(
        "<div style=\"margin:.4rem 0\"><details><summary style=\"cursor:pointer\">{}<br><span class=\"muted small\">{}</span></summary>\
<form method=\"post\" action=\"/knowledge/notes/{nid}/edit\" class=\"row tight\" style=\"gap:.5rem;margin-top:.4rem\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><input type=\"hidden\" name=\"ret\" value=\"{}\"><input type=\"text\" name=\"fact\" value=\"{}\" maxlength=\"1000\" style=\"flex:1\" aria-label=\"Note\"><button class=\"btn small\">Save</button></form>{delete}</details></div>",
        esc(fact),
        esc(who),
        esc(csrf),
        esc(ret),
        esc(fact)
    )
}

#[derive(Deserialize)]
pub struct NoteIn {
    csrf: String,
    fact: String,
    ret: Option<String>,
}

#[derive(Deserialize)]
pub struct CsrfIn {
    csrf: String,
}

pub async fn add_global(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(f): Form<NoteIn>,
) -> Response {
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    match tasklane_orchestrator::memory::add_global(st.orch.pool(), &f.fact, "console:admin").await
    {
        Ok(_) => redirect("/knowledge"),
        Err(_) => bad_note(),
    }
}

pub async fn edit(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(nid): Path<i64>,
    Form(f): Form<NoteIn>,
) -> Response {
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    match tasklane_orchestrator::memory::update(st.orch.pool(), nid, &f.fact).await {
        Ok(()) => redirect(match f.ret.as_deref() {
            Some(r) if r.starts_with("/knowledge") => "/knowledge",
            Some(r)
                if r.len() <= 300
                    && r.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"=&%+-_.~".contains(&b)) =>
            {
                return redirect(&format!("/services?{r}"))
            }
            _ => "/services",
        }),
        Err(_) => bad_note(),
    }
}

pub async fn delete_global(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(nid): Path<i64>,
    Form(f): Form<CsrfIn>,
) -> Response {
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    let _ = tasklane_orchestrator::memory::delete_global(st.orch.pool(), nid).await;
    redirect("/knowledge")
}

fn bad_note() -> Response {
    (
        axum::http::StatusCode::UNPROCESSABLE_ENTITY,
        "a note needs 1 to 1000 characters",
    )
        .into_response()
}

async fn sources_html(st: &AppState, csrf: &str) -> String {
    let rows = sqlx::query(
        "SELECT r.id, r.name, r.url, r.header_name, r.has_secret, r.enabled, r.last_status,
                extract(epoch FROM now() - r.last_fetched)::bigint AS age, length(r.last_text) AS size, s.external_id
         FROM reference_sources r LEFT JOIN services s ON s.id = r.service_id ORDER BY r.id",
    )
    .fetch_all(st.orch.pool())
    .await
    .unwrap_or_default();
    let repos: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, external_id FROM services
         WHERE NOT archived AND NOT (hidden OR external_id = ANY($1)) ORDER BY external_id",
    )
    .bind(super::repos::hidden_repos())
    .fetch_all(st.orch.pool())
    .await
    .unwrap_or_default();
    let mut h = String::from("<div class=\"card\" style=\"margin:1rem 0\"><h2>Documents the agents can read</h2><p class=\"hint\">Point the agents at a page that describes your systems: an internal wiki page, an API description, a runbook. tasklane fetches the page itself (the agent has no network and never sees the credential) and gives the text to the agent as background data, not as instructions. Only text pages are read, up to the size limit, without following redirects. Put a secret in the header, not in the address.</p>");
    if rows.is_empty() {
        h.push_str("<p class=\"muted\">None yet.</p>");
    } else {
        h.push_str("<div class=\"scroll\"><table><thead><tr><th>Name</th><th>Address</th><th>For</th><th>State</th><th></th></tr></thead><tbody>");
    }
    for r in &rows {
        let id: i64 = r.get("id");
        let enabled: bool = r.get("enabled");
        let status: String = r.get("last_status");
        let age: Option<i64> = r.get("age");
        let size: Option<i32> = r.get("size");
        let scope: Option<String> = r.get("external_id");
        let state = if !enabled {
            "<span class=\"pill\">off</span>".to_string()
        } else if status.starts_with("failed") {
            format!("<span class=\"pill bad\">{}</span>", esc(&status))
        } else if age.is_some() {
            format!("<span class=\"pill ok\">read</span> <span class=\"muted small\">{} characters, {} s ago</span>", size.unwrap_or(0), age.unwrap_or(0))
        } else {
            "<span class=\"muted small\">not read yet</span>".to_string()
        };
        let btn = |action: &str, text: &str, extra: &str| {
            format!(
                "<form method=\"post\" action=\"/knowledge/sources/{id}/{action}\" style=\"display:inline\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><button class=\"btn small {extra}\">{text}</button></form> ",
                esc(csrf)
            )
        };
        h.push_str(&format!(
            "<tr><td>{}</td><td class=\"mono small\" style=\"word-break:break-all\">{}{}</td><td>{}</td><td>{state}</td><td style=\"text-align:right;white-space:nowrap\">{}{}{}</td></tr>",
            esc(&r.get::<String, _>("name")),
            esc(&r.get::<String, _>("url")),
            if r.get::<bool, _>("has_secret") {
                format!(" <span class=\"muted small\">+ header {}</span>", esc(&r.get::<Option<String>, _>("header_name").unwrap_or_default()))
            } else {
                String::new()
            },
            scope.map(|s| esc(&s)).unwrap_or_else(|| "every repository".into()),
            btn("test", "Read now", ""),
            btn("toggle", if enabled { "Turn off" } else { "Turn on" }, ""),
            btn("delete", "Remove", "danger"),
        ));
    }
    if !rows.is_empty() {
        h.push_str("</tbody></table></div>");
    }
    let options: String = repos
        .iter()
        .map(|(id, n)| format!("<option value=\"{id}\">{}</option>", esc(n)))
        .collect();
    h.push_str(&format!(
        "<form method=\"post\" action=\"/knowledge/sources\" autocomplete=\"off\" style=\"margin-top:.8rem\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><div class=\"row\">\
<div><label for=\"rn\">Name</label><input id=\"rn\" type=\"text\" name=\"name\" required maxlength=\"40\" placeholder=\"Deploy guide\"></div>\
<div><label for=\"ru\">Address</label><input id=\"ru\" type=\"url\" name=\"url\" required maxlength=\"500\" placeholder=\"https://wiki.example.com/deploy.md\" style=\"width:22rem\"></div>\
<div><label for=\"rf\">For</label><select id=\"rf\" name=\"service_id\"><option value=\"\">Every repository</option>{options}</select></div></div>\
<div class=\"row\"><div><label for=\"rh\">Header name (optional)</label><input id=\"rh\" type=\"text\" name=\"header_name\" maxlength=\"40\" placeholder=\"Authorization\"></div>\
<div><label for=\"rv\">Header value (optional)</label><input id=\"rv\" type=\"password\" name=\"header_value\" maxlength=\"2000\" autocomplete=\"off\" style=\"width:18rem\" placeholder=\"Bearer ...\"></div>\
<div class=\"row tight\"><button class=\"btn primary\">{} Add</button></div></div></form></div>",
        esc(csrf),
        icon("plus")
    ));
    h
}

#[derive(Deserialize)]
pub struct SourceIn {
    csrf: String,
    name: String,
    url: String,
    service_id: Option<String>,
    header_name: Option<String>,
    header_value: Option<String>,
}

pub async fn add_source(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(f): Form<SourceIn>,
) -> Response {
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    let unprocessable =
        |m: &'static str| (axum::http::StatusCode::UNPROCESSABLE_ENTITY, m).into_response();
    let name = f.name.trim();
    let url = f.url.trim();
    let name_ok = !name.is_empty()
        && name.len() <= 40
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" ._-".contains(&b));
    if !name_ok {
        return unprocessable("The name is letters, digits, spaces, dots, dashes and underscores.");
    }
    let url_ok = url.len() <= 500
        && (url.starts_with("http://") || url.starts_with("https://"))
        && !url.chars().any(|c| c.is_control() || c.is_whitespace())
        && !url.split('/').nth(2).is_some_and(|auth| auth.contains('@'));
    if !url_ok {
        return unprocessable(
            "The address must be an http(s) address without a user name or password.",
        );
    }
    let hname = f
        .header_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let hvalue = f
        .header_value
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if hname.is_some() != hvalue.is_some() {
        return unprocessable("Give the header name and its value, or neither.");
    }
    if let Some(n) = hname {
        let ok = n.len() <= 40
            && n.starts_with(|c: char| c.is_ascii_alphabetic())
            && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        if !ok {
            return unprocessable("The header name is letters, digits and dashes.");
        }
    }
    if hvalue.is_some_and(|v| v.len() > 2000 || v.contains(['\r', '\n', '\0'])) {
        return unprocessable("The header value is one line of at most 2000 characters.");
    }
    let service: Option<i64> = match f.service_id.as_deref().filter(|s| !s.is_empty()) {
        Some(s) => match s.parse() {
            Ok(v) => Some(v),
            Err(_) => return unprocessable("Unknown repository."),
        },
        None => None,
    };
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM reference_sources")
        .fetch_one(st.orch.pool())
        .await
        .unwrap_or(0);
    if count >= 50 {
        return unprocessable("That is enough documents; remove one first.");
    }
    let id: Result<i64, _> = sqlx::query_scalar(
        "INSERT INTO reference_sources (name, url, header_name, has_secret, service_id) VALUES ($1, $2, $3, $4, $5) RETURNING id",
    )
    .bind(name)
    .bind(url)
    .bind(hname)
    .bind(hvalue.is_some())
    .bind(service)
    .fetch_one(st.orch.pool())
    .await;
    let Ok(id) = id else {
        return unprocessable("Could not save that (is the repository still there?).");
    };
    if let Some(v) = hvalue {
        if st.secrets.write(&format!("ref_{id}"), v).is_err() {
            let _ = sqlx::query("DELETE FROM reference_sources WHERE id = $1")
                .bind(id)
                .execute(st.orch.pool())
                .await;
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "Could not store the header value.",
            )
                .into_response();
        }
    }
    let _ = sqlx::query("INSERT INTO audit_events (actor, action, detail) VALUES ('console:admin', 'reference.added', $1)")
        .bind(serde_json::json!({"source_id": id, "name": name, "url": url}))
        .execute(st.orch.pool())
        .await;
    redirect("/knowledge")
}

pub async fn source_action(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((id, action)): Path<(i64, String)>,
    Form(f): Form<CsrfIn>,
) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    match action.as_str() {
        "delete" => {
            let _ = sqlx::query("DELETE FROM reference_sources WHERE id = $1")
                .bind(id)
                .execute(st.orch.pool())
                .await;
            st.secrets.delete(&format!("ref_{id}"));
            redirect("/knowledge")
        }
        "toggle" => {
            let _ = sqlx::query("UPDATE reference_sources SET enabled = NOT enabled WHERE id = $1")
                .bind(id)
                .execute(st.orch.pool())
                .await;
            redirect("/knowledge")
        }
        "test" => {
            let result = st.orch.fetch_reference(id).await;
            let mut b = head(
                "Document read",
                "",
                "<a class=\"btn\" href=\"/knowledge\">Back</a>",
            );
            match result {
                Ok(text) => {
                    let shown: String = text.chars().take(1500).collect();
                    b.push_str(&format!(
                        "<div class=\"card\"><p><span class=\"pill ok\">read</span> {} characters. This is what the agents get (the start of it):</p><pre class=\"prewrap\">{}</pre></div>",
                        text.chars().count(),
                        esc(&shown)
                    ));
                }
                Err(e) => b.push_str(&format!(
                    "<div class=\"card\"><p><span class=\"pill bad\">failed</span> {}</p></div>",
                    esc(&e)
                )),
            }
            render(&st, &sess.csrf, "knowledge", "Document read", &b)
                .await
                .into_response()
        }
        _ => (axum::http::StatusCode::NOT_FOUND, "unknown action").into_response(),
    }
}

async fn tools_html(st: &AppState, csrf: &str) -> String {
    let rows = sqlx::query(
        "SELECT t.id, t.name, t.description, t.base_url, t.header_name, t.has_secret, t.roles, t.enabled, t.max_calls, t.calls_total, s.external_id,
                t.auth_kind, t.allow_paths
         FROM agent_tools t LEFT JOIN services s ON s.id = t.service_id ORDER BY t.id",
    )
    .fetch_all(st.orch.pool())
    .await
    .unwrap_or_default();
    let repos: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, external_id FROM services
         WHERE NOT archived AND NOT (hidden OR external_id = ANY($1)) ORDER BY external_id",
    )
    .bind(super::repos::hidden_repos())
    .fetch_all(st.orch.pool())
    .await
    .unwrap_or_default();
    let mut h = String::from("<div class=\"card\" style=\"margin:1rem 0\"><h2>Tools the agents may use</h2><p class=\"hint\">A tool lets an agent look something up while it works, for example a database schema or an internal API. It can only <strong>read</strong> (a GET below the address you give), only the tools you list for that repository and role, with a limit on calls per run. tasklane does the reading with the credential; the agent has no network and never sees it. Answers reach the agent as data, not instructions. Give the development agent a tool only when it needs one: it writes code on the strength of issue text from other people.</p>");
    if rows.is_empty() {
        h.push_str("<p class=\"muted\">None yet.</p>");
    } else {
        h.push_str("<div class=\"scroll\"><table><thead><tr><th>Tool</th><th>Address</th><th>For</th><th>Roles</th><th>Used</th><th></th></tr></thead><tbody>");
    }
    for r in &rows {
        let id: i64 = r.get("id");
        let enabled: bool = r.get("enabled");
        let roles: Vec<String> = r.get("roles");
        let scope: Option<String> = r.get("external_id");
        let kind: String = r.get("auth_kind");
        let allow: Vec<String> = r.get("allow_paths");
        let btn = |action: &str, text: &str, extra: &str| {
            format!(
                "<form method=\"post\" action=\"/knowledge/tools/{id}/{action}\" style=\"display:inline\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><button class=\"btn small {extra}\">{text}</button></form> ",
                esc(csrf)
            )
        };
        h.push_str(&format!(
            "<tr><td><code>{}</code>{}{}</td><td class=\"mono small\" style=\"word-break:break-all;min-width:14rem\">{}{}</td><td>{}</td><td>{}</td><td>{} calls</td><td style=\"text-align:right;white-space:nowrap\"><form method=\"post\" action=\"/knowledge/tools/{id}/test\" style=\"display:inline\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><input type=\"text\" name=\"path\" value=\"{}\" maxlength=\"300\" style=\"width:9rem\" aria-label=\"Path to try\"><button class=\"btn small\">Try</button></form> {}{}</td></tr>",
            esc(&r.get::<String, _>("name")),
            if enabled { "" } else { " <span class=\"pill\">off</span>" },
            {
                let d: String = r.get("description");
                if d.is_empty() { String::new() } else { format!("<br><span class=\"muted small\">{}</span>", esc(&d)) }
            },
            esc(&r.get::<String, _>("base_url")),
            {
                let proof = match kind.as_str() {
                    "accurate" => " <span class=\"muted small\">+ Accurate token, read only</span>".to_string(),
                    "basic" => " <span class=\"muted small\">+ user and password</span>".to_string(),
                    _ if r.get::<bool, _>("has_secret") => format!(" <span class=\"muted small\">+ header {}</span>", esc(&r.get::<Option<String>, _>("header_name").unwrap_or_default())),
                    _ => String::new(),
                };
                if allow.is_empty() {
                    proof
                } else {
                    format!("{proof}<br><span class=\"muted small\" title=\"{}\">reads only {} path pattern(s)</span>", esc(&allow.join("\n")), allow.len())
                }
            },
            scope.map(|s| esc(&s)).unwrap_or_else(|| "every repository".into()),
            esc(&roles.join(", ")),
            r.get::<i64, _>("calls_total"),
            esc(csrf),
            if kind == "accurate" { "/other-payment/list.do?fields=id,number&sp.pageSize=3" } else { "/" },
            btn("toggle", if enabled { "Turn off" } else { "Turn on" }, ""),
            btn("delete", "Remove", "danger"),
        ));
    }
    if !rows.is_empty() {
        h.push_str("</tbody></table></div>");
    }
    let options: String = repos
        .iter()
        .map(|(id, n)| format!("<option value=\"{id}\">{}</option>", esc(n)))
        .collect();
    h.push_str(&format!(
        "<details style=\"margin-top:.8rem\" open><summary class=\"btn small\">Add a tool: a plain address, or one fixed header</summary><form method=\"post\" action=\"/knowledge/tools\" autocomplete=\"off\" style=\"margin-top:.8rem\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><input type=\"hidden\" name=\"auth_kind\" value=\"header\"><div class=\"row\">\
<div><label for=\"tn\">Tool name</label><input id=\"tn\" type=\"text\" name=\"name\" required maxlength=\"31\" pattern=\"[a-z][a-z0-9_]*\" placeholder=\"db_schema\"></div>\
<div><label for=\"tu\">Base address</label><input id=\"tu\" type=\"url\" name=\"url\" required maxlength=\"500\" placeholder=\"https://internal.example.com/api\" style=\"width:22rem\"></div>\
<div><label for=\"tf\">For</label><select id=\"tf\" name=\"service_id\"><option value=\"\">Every repository</option>{options}</select></div></div>\
<div class=\"row\"><div><label for=\"td\">What it is (the agent reads this)</label><input id=\"td\" type=\"text\" name=\"description\" maxlength=\"200\" placeholder=\"Tables and columns of the orders database\" style=\"width:26rem\"></div>\
<div><label for=\"th\">Header name (optional)</label><input id=\"th\" type=\"text\" name=\"header_name\" maxlength=\"40\" placeholder=\"Authorization\"></div>\
<div><label for=\"tv\">Header value (optional)</label><input id=\"tv\" type=\"password\" name=\"header_value\" maxlength=\"2000\" autocomplete=\"off\" style=\"width:16rem\"></div></div>\
<div class=\"row\"><div><label for=\"tp\">Only these paths (optional, one per line; * is one segment)</label><textarea id=\"tp\" name=\"paths\" rows=\"2\" maxlength=\"2000\" placeholder=\"/v1/orders/*&#10;/v1/schema\" style=\"width:26rem\"></textarea></div></div>\
<div class=\"row\"><fieldset style=\"border:0;padding:0\"><legend class=\"small muted\">Agents that may use it</legend>\
<label class=\"small\"><input type=\"checkbox\" name=\"role_triage\" value=\"on\" checked> triage</label> \
<label class=\"small\"><input type=\"checkbox\" name=\"role_reviewer\" value=\"on\" checked> reviewer</label> \
<label class=\"small\"><input type=\"checkbox\" name=\"role_dev\" value=\"on\"> developer</label> <label class=\"small\" title=\"Only for a signed-in person asking in the console. Never for a question from a chat group.\"><input type=\"checkbox\" name=\"role_ask\" value=\"on\"> ask (console chat)</label></fieldset>\
<div><label for=\"tm\">Calls per run</label><input id=\"tm\" type=\"number\" name=\"max_calls\" min=\"1\" max=\"100\" value=\"20\" style=\"width:5rem\"></div>\
<div class=\"row tight\"><button class=\"btn primary\">{} Add</button></div></div></form></details>\
<details style=\"margin-top:.8rem\"><summary class=\"btn small\">Add a tool that needs a user and a password</summary><form method=\"post\" action=\"/knowledge/tools\" autocomplete=\"off\" style=\"margin-top:.8rem\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><input type=\"hidden\" name=\"auth_kind\" value=\"basic\"><p class=\"hint\">For an internal service that asks for HTTP basic authentication. It belongs to one repository, because the credential belongs to it. The user and password are kept on the server, shown to nobody, and never reach the agent.</p><div class=\"row\">\
<div><label for=\"bn\">Tool name</label><input id=\"bn\" type=\"text\" name=\"name\" required maxlength=\"31\" pattern=\"[a-z][a-z0-9_]*\" placeholder=\"tracker\"></div>\
<div><label for=\"bu\">Base address (https)</label><input id=\"bu\" type=\"url\" name=\"url\" required maxlength=\"500\" placeholder=\"https://tracker.example.com/api\" style=\"width:22rem\"></div>\
<div><label for=\"bf\">Repository</label><select id=\"bf\" name=\"service_id\" required><option value=\"\">Choose</option>{options}</select></div></div>\
<div class=\"row\"><div><label for=\"bx\">User</label><input id=\"bx\" type=\"text\" name=\"basic_user\" required maxlength=\"200\" autocomplete=\"off\"></div>\
<div><label for=\"bp\">Password</label><input id=\"bp\" type=\"password\" name=\"basic_password\" required maxlength=\"500\" autocomplete=\"off\" style=\"width:16rem\"></div>\
<div><label for=\"bd\">What it is (the agent reads this)</label><input id=\"bd\" type=\"text\" name=\"description\" maxlength=\"200\" style=\"width:20rem\"></div></div>\
<div class=\"row\"><div><label for=\"bq\">Only these paths (optional, one per line)</label><textarea id=\"bq\" name=\"paths\" rows=\"2\" maxlength=\"2000\" style=\"width:26rem\"></textarea></div></div>\
<div class=\"row\"><fieldset style=\"border:0;padding:0\"><legend class=\"small muted\">Agents that may use it</legend>\
<label class=\"small\"><input type=\"checkbox\" name=\"role_triage\" value=\"on\" checked> triage</label> \
<label class=\"small\"><input type=\"checkbox\" name=\"role_reviewer\" value=\"on\" checked> reviewer</label> \
<label class=\"small\"><input type=\"checkbox\" name=\"role_dev\" value=\"on\"> developer</label> <label class=\"small\" title=\"Only for a signed-in person asking in the console. Never for a question from a chat group.\"><input type=\"checkbox\" name=\"role_ask\" value=\"on\"> ask (console chat)</label></fieldset>\
<div><label for=\"bm\">Calls per run</label><input id=\"bm\" type=\"number\" name=\"max_calls\" min=\"1\" max=\"100\" value=\"20\" style=\"width:5rem\"></div>\
<div class=\"row tight\"><button class=\"btn primary\">{} Add</button></div></div></form></details>\
<details style=\"margin-top:.8rem\"><summary class=\"btn small\">Add Accurate Online, read only</summary><form method=\"post\" action=\"/knowledge/tools\" autocomplete=\"off\" style=\"margin-top:.8rem\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><input type=\"hidden\" name=\"auth_kind\" value=\"accurate\"><p class=\"hint\">Lets the agents of one repository look at documents in one Accurate database, for example to see how a document that was imported really looks. tasklane signs every request with the API token and the signature secret; both are kept on the server, shown to nobody, and never reach the agent. Only <code>list.do</code> and <code>detail.do</code> of the modules below can be read: nothing can be saved, changed or deleted, whatever the token is allowed to do. <strong>Use a token made for a user who may only view, and a clone of the database before the real one.</strong> The documents that are read become part of what the model sees. One tool is one database: add another for another database or another repository.</p><div class=\"row\">\
<div><label for=\"an\">Tool name</label><input id=\"an\" type=\"text\" name=\"name\" required maxlength=\"31\" pattern=\"[a-z][a-z0-9_]*\" value=\"accurate_read\"></div>\
<div><label for=\"af\">Repository</label><select id=\"af\" name=\"service_id\" required><option value=\"\">Choose</option>{options}</select></div>\
<div><label for=\"ax\">Calls per run</label><input id=\"ax\" type=\"number\" name=\"max_calls\" min=\"1\" max=\"100\" value=\"30\" style=\"width:5rem\"></div>\
<div><label for=\"ap\">Largest page</label><input id=\"ap\" type=\"number\" name=\"max_page\" min=\"1\" max=\"100\" value=\"50\" style=\"width:5rem\"></div></div>\
<div class=\"row\"><div><label for=\"at\">API token</label><input id=\"at\" type=\"password\" name=\"acc_token\" required maxlength=\"500\" autocomplete=\"off\" placeholder=\"aat.&hellip;\" style=\"width:20rem\"></div>\
<div><label for=\"as\">Signature secret</label><input id=\"as\" type=\"password\" name=\"acc_secret\" required maxlength=\"500\" autocomplete=\"off\" style=\"width:20rem\"></div></div>\
<div class=\"row\"><div><label for=\"am\">Modules the agents may read (one per line)</label><textarea id=\"am\" name=\"modules\" rows=\"5\" maxlength=\"1000\" style=\"width:20rem\">{modules}</textarea></div>\
<div><label for=\"au\">Address of the database (leave empty: found from the token)</label><input id=\"au\" type=\"url\" name=\"url\" maxlength=\"500\" placeholder=\"https://zeus.accurate.id/accurate/api\" style=\"width:22rem\"></div></div>\
<div class=\"row\"><fieldset style=\"border:0;padding:0\"><legend class=\"small muted\">Agents that may use it</legend>\
<label class=\"small\"><input type=\"checkbox\" name=\"role_triage\" value=\"on\" checked> triage</label> \
<label class=\"small\"><input type=\"checkbox\" name=\"role_reviewer\" value=\"on\" checked> reviewer</label> \
<label class=\"small\"><input type=\"checkbox\" name=\"role_dev\" value=\"on\" checked> developer</label> <label class=\"small\" title=\"Only for a signed-in person asking in the console. Never for a question from a chat group.\"><input type=\"checkbox\" name=\"role_ask\" value=\"on\"> ask (console chat)</label></fieldset>\
<div class=\"row tight\"><button class=\"btn primary\">{} Add and check the token</button></div></div></form></details></div>",
        esc(csrf),
        icon("plus"),
        esc(csrf),
        icon("plus"),
        esc(csrf),
        icon("plus"),
        modules = ACCURATE_DEFAULT_MODULES.join("&#10;"),
    ));
    h
}

#[derive(Deserialize)]
pub struct ToolIn {
    csrf: String,
    name: String,
    #[serde(default)]
    url: String,
    description: Option<String>,
    service_id: Option<String>,
    header_name: Option<String>,
    header_value: Option<String>,
    role_triage: Option<String>,
    role_reviewer: Option<String>,
    role_dev: Option<String>,
    role_ask: Option<String>,
    max_calls: Option<i32>,
    /// `header` (the default), `basic` or `accurate`.
    auth_kind: Option<String>,
    basic_user: Option<String>,
    basic_password: Option<String>,
    acc_token: Option<String>,
    acc_secret: Option<String>,
    /// Accurate: the modules that may be read, one per line.
    modules: Option<String>,
    /// The other kinds: the paths that may be read, one per line (`*` is one segment).
    paths: Option<String>,
    max_page: Option<i32>,
}

/// A credential value: one line, no spaces, no control characters. Cost: O(|v|), one pass.
fn credential_ok(v: &str, max: usize) -> bool {
    !v.is_empty() && v.len() <= max && !v.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// The paths an agent may read, from a textarea: one per line, each starting with `/`.
/// Cost: O(n) in the text, one pass over its lines. The text is bounded first (8000 bytes) and the list stops at 40
/// distinct patterns, and a repeated line is found through a set in O(1) instead of a scan of the list (which
/// would make a long list of repeats O(n * P)).
fn parse_paths(text: &str) -> Result<Vec<String>, &'static str> {
    if text.len() > 8000 {
        return Err("That is too much text for path patterns.");
    }
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut out: Vec<String> = vec![];
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let ok = line.starts_with('/')
            && !line.starts_with("//")
            && line.len() <= 200
            && !line.split('/').any(|seg| seg == "..")
            && line
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._~!$&'()*+,;=:@%/-".contains(&b));
        if !ok {
            return Err(
                "A path pattern starts with / and uses plain URL characters and * (one segment).",
            );
        }
        if seen.insert(line) {
            if out.len() >= 40 {
                return Err("That is too many path patterns (40 at most).");
            }
            out.push(line.to_string());
        }
    }
    Ok(out)
}

/// Accurate modules, one per line (or separated by commas), as the paths that may be read.
/// Cost: O(n log M) for n bytes of text and at most M = 40 modules kept in a sorted set that is bounded as it grows
/// (the text is bounded first, 4000 bytes), so a long list of repeats costs O(n), not a sort of everything.
fn accurate_paths(text: &str) -> Result<Vec<String>, &'static str> {
    if text.len() > 4000 {
        return Err("That is too much text for a list of modules.");
    }
    let mut mods: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for m in text
        .split(['\n', ','])
        .map(|m| m.trim().to_ascii_lowercase())
        .filter(|m| !m.is_empty())
    {
        if m.len() > 40
            || !m
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(
                "A module is lower-case letters, digits and dashes, for example other-payment.",
            );
        }
        mods.insert(m);
        if mods.len() > 40 {
            return Err("That is too many modules (40 at most).");
        }
    }
    if mods.is_empty() {
        mods.extend(ACCURATE_DEFAULT_MODULES.iter().map(|m| m.to_string()));
    }
    Ok(mods
        .iter()
        .flat_map(|m| [format!("/{m}/list.do"), format!("/{m}/detail.do")])
        .collect())
}

pub async fn add_tool(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(f): Form<ToolIn>,
) -> Response {
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    let no = |m: &'static str| (axum::http::StatusCode::UNPROCESSABLE_ENTITY, m).into_response();
    let name = f.name.trim();
    if !(!name.is_empty()
        && name.len() <= 31
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'))
    {
        return no(
            "The tool name is lower-case letters, digits and underscores, starting with a letter.",
        );
    }
    let kind = f.auth_kind.as_deref().unwrap_or("header");
    if !matches!(kind, "header" | "basic" | "accurate") {
        return no("Unknown kind of tool.");
    }
    let credentialed = kind != "header";
    let service: Option<i64> = match f.service_id.as_deref().filter(|s| !s.is_empty()) {
        Some(s) => match s.parse() {
            Ok(v) => Some(v),
            Err(_) => return no("Unknown repository."),
        },
        None => None,
    };
    if credentialed && service.is_none() {
        return no(
            "A tool with a user, a password or a token belongs to one repository: choose it.",
        );
    }
    // what is kept in the secret file: the header value as it is, or JSON for the kinds with more than one value
    let (secret_text, hname): (Option<String>, Option<String>) = match kind {
        "basic" => {
            let user = f.basic_user.as_deref().map(str::trim).unwrap_or("");
            let password = f.basic_password.as_deref().unwrap_or("");
            if !credential_ok(user, 200) || user.contains(':') || !credential_ok(password, 500) {
                return no("Give the user (no colon, no spaces) and the password (no spaces).");
            }
            (
                Some(serde_json::json!({"user": user, "password": password}).to_string()),
                None,
            )
        }
        "accurate" => {
            let token = f.acc_token.as_deref().map(str::trim).unwrap_or("");
            let secret = f.acc_secret.as_deref().map(str::trim).unwrap_or("");
            if !credential_ok(token, 500) || !credential_ok(secret, 500) {
                return no("Give the API token and the signature secret (no spaces).");
            }
            (
                Some(serde_json::json!({"token": token, "secret": secret}).to_string()),
                None,
            )
        }
        _ => {
            let hname = f
                .header_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let hvalue = f
                .header_value
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if hname.is_some() != hvalue.is_some() {
                return no("Give the header name and its value, or neither.");
            }
            if hname.is_some_and(|n| {
                !(n.len() <= 40
                    && n.starts_with(|c: char| c.is_ascii_alphabetic())
                    && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
            }) {
                return no("The header name is letters, digits and dashes.");
            }
            if hvalue.is_some_and(|v| v.len() > 2000 || v.contains(['\r', '\n', '\0'])) {
                return no("The header value is one line of at most 2000 characters.");
            }
            (hvalue.map(str::to_string), hname.map(str::to_string))
        }
    };
    let mut url = f.url.trim().to_string();
    let mut found_alias = String::new();
    if kind == "accurate" && url.is_empty() {
        // the database that holds this token's data, asked of Accurate: it also proves the token and the secret
        let parsed: serde_json::Value =
            serde_json::from_str(secret_text.as_deref().unwrap_or("{}")).unwrap_or_default();
        let token = parsed["token"].as_str().unwrap_or("");
        let secret = parsed["secret"].as_str().unwrap_or("");
        match st.orch.discover_accurate(token, secret).await {
            Ok((host, alias)) => {
                url = format!("{host}/accurate/api");
                found_alias = alias;
            }
            Err(e) => {
                return (
                    axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                    format!("Accurate did not accept that token: {e}"),
                )
                    .into_response()
            }
        }
    }
    let url_ok = url.len() <= 500
        && (url.starts_with("https://") || (!credentialed && url.starts_with("http://")))
        && !url.chars().any(|c| c.is_control() || c.is_whitespace())
        && !url
            .split('/')
            .nth(2)
            .is_some_and(|a| a.is_empty() || a.contains('@'));
    if !url_ok {
        return no(if credentialed {
            "The address must be an https address without a user name or password."
        } else {
            "The address must be an http(s) address without a user name or password."
        });
    }
    let mut description: String = f
        .description
        .as_deref()
        .unwrap_or("")
        .trim()
        .chars()
        .take(200)
        .collect();
    if description.chars().any(|c| c.is_control()) {
        return no("The description is one line.");
    }
    if kind == "accurate" && description.is_empty() && !found_alias.is_empty() {
        description = format!(
            "Accurate: {} (read only)",
            found_alias.chars().take(80).collect::<String>()
        );
    }
    let allowed = if kind == "accurate" {
        accurate_paths(f.modules.as_deref().unwrap_or(""))
    } else {
        parse_paths(f.paths.as_deref().unwrap_or(""))
    };
    let allow: Vec<String> = match allowed {
        Ok(v) => v,
        Err(m) => return no(m),
    };
    let config = if kind == "accurate" {
        serde_json::json!({"max_page_size": f.max_page.unwrap_or(50).clamp(1, 100)})
    } else {
        serde_json::json!({})
    };
    let mut roles: Vec<&str> = vec![];
    if f.role_triage.is_some() {
        roles.push("triage");
    }
    if f.role_reviewer.is_some() {
        roles.push("reviewer");
    }
    if f.role_dev.is_some() {
        roles.push("dev");
    }
    if f.role_ask.is_some() {
        roles.push("ask");
    }
    if roles.is_empty() {
        return no("Choose at least one agent that may use it.");
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM agent_tools")
        .fetch_one(st.orch.pool())
        .await
        .unwrap_or(0);
    if count >= 50 {
        return no("That is enough tools; remove one first.");
    }
    let id: Result<i64, _> = sqlx::query_scalar(
        "INSERT INTO agent_tools (name, description, base_url, header_name, has_secret, service_id, roles, max_calls, auth_kind, auth_config, allow_paths)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) RETURNING id",
    )
    .bind(name)
    .bind(&description)
    .bind(&url)
    .bind(hname.as_deref())
    .bind(secret_text.is_some())
    .bind(service)
    .bind(&roles)
    .bind(f.max_calls.unwrap_or(20).clamp(1, 100))
    .bind(kind)
    .bind(&config)
    .bind(&allow)
    .fetch_one(st.orch.pool())
    .await;
    let Ok(id) = id else {
        return no(
            "A tool with that name already exists for that repository (or the repository is gone).",
        );
    };
    if let Some(v) = &secret_text {
        if st.secrets.write(&format!("tool_{id}"), v).is_err() {
            let _ = sqlx::query("DELETE FROM agent_tools WHERE id = $1")
                .bind(id)
                .execute(st.orch.pool())
                .await;
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "Could not store the credential.",
            )
                .into_response();
        }
    }
    let _ = sqlx::query("INSERT INTO audit_events (actor, action, detail) VALUES ('console:admin', 'tool.added', $1)")
        .bind(serde_json::json!({"tool_id": id, "name": name, "url": url, "roles": roles, "kind": kind, "service_id": service}))
        .execute(st.orch.pool())
        .await;
    redirect("/knowledge")
}

#[derive(Deserialize)]
pub struct ToolActionIn {
    csrf: String,
    path: Option<String>,
}

pub async fn tool_action(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((id, action)): Path<(i64, String)>,
    Form(f): Form<ToolActionIn>,
) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    match action.as_str() {
        "delete" => {
            let _ = sqlx::query("DELETE FROM agent_tools WHERE id = $1")
                .bind(id)
                .execute(st.orch.pool())
                .await;
            st.secrets.delete(&format!("tool_{id}"));
            redirect("/knowledge")
        }
        "toggle" => {
            let _ = sqlx::query("UPDATE agent_tools SET enabled = NOT enabled WHERE id = $1")
                .bind(id)
                .execute(st.orch.pool())
                .await;
            redirect("/knowledge")
        }
        "test" => {
            let path = f.path.as_deref().unwrap_or("/").trim().to_string();
            let result = st.orch.test_tool(id, &path).await;
            let mut b = head(
                "Tool tried",
                "",
                "<a class=\"btn\" href=\"/knowledge\">Back</a>",
            );
            match result {
                Ok(text) => {
                    let shown: String = text.chars().take(1500).collect();
                    b.push_str(&format!(
                        "<div class=\"card\"><p><span class=\"pill ok\">answered</span> The agent would get this for <code>{}</code> (the start of it):</p><pre class=\"prewrap\">{}</pre></div>",
                        esc(&path),
                        esc(&shown)
                    ));
                }
                Err(e) => b.push_str(&format!(
                    "<div class=\"card\"><p><span class=\"pill bad\">failed</span> {}</p></div>",
                    esc(&e)
                )),
            }
            render(&st, &sess.csrf, "knowledge", "Tool tried", &b)
                .await
                .into_response()
        }
        _ => (axum::http::StatusCode::NOT_FOUND, "unknown action").into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_patterns_are_checked_deduplicated_and_bounded() {
        assert_eq!(
            parse_paths("/a/*\n  /b \n/a/*\n\n").unwrap(),
            vec!["/a/*", "/b"]
        );
        assert!(parse_paths("").unwrap().is_empty());
        for bad in [
            "a",
            "//a",
            "/a/../b",
            "/a b",
            "/a\\b",
            &format!("/{}", "x".repeat(200)),
        ] {
            assert!(parse_paths(bad).is_err(), "{bad}");
        }
        let many: String = (0..41).map(|i| format!("/p{i}\n")).collect();
        assert!(parse_paths(&many).is_err(), "41 distinct patterns");
        let forty: String = (0..40).map(|i| format!("/p{i}\n")).collect();
        assert_eq!(parse_paths(&forty).unwrap().len(), 40);
        // a long list of the same line costs one pass, not a scan of the list per line
        let repeats = "/same\n".repeat(1000);
        assert_eq!(parse_paths(&repeats).unwrap(), vec!["/same"]);
        assert!(
            parse_paths(&"/x\n".repeat(5000)).is_err(),
            "text over the bound is refused before it is read"
        );
    }

    #[test]
    fn accurate_modules_become_list_and_detail_paths_once_each_and_in_order() {
        assert_eq!(
            accurate_paths("Vendor, other-payment\nvendor\n").unwrap(),
            vec![
                "/other-payment/list.do",
                "/other-payment/detail.do",
                "/vendor/list.do",
                "/vendor/detail.do"
            ]
        );
        assert_eq!(
            accurate_paths("").unwrap().len(),
            2 * ACCURATE_DEFAULT_MODULES.len()
        );
        for bad in ["other_payment", "a/b", "x y", &"m".repeat(41)] {
            assert!(accurate_paths(bad).is_err(), "{bad}");
        }
        let many: String = (0..41).map(|i| format!("m{i}\n")).collect();
        assert!(accurate_paths(&many).is_err());
        assert_eq!(accurate_paths(&"vendor\n".repeat(500)).unwrap().len(), 2);
    }

    #[test]
    fn credentials_are_one_line_without_spaces() {
        assert!(credential_ok("aat.x_1-2", 20));
        for bad in ["", "a b", "a\nb", "a\tb", &"x".repeat(21)] {
            assert!(!credential_ok(bad, 20), "{bad:?}");
        }
    }
}
