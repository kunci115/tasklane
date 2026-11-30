//! People who may approve, and what each role can approve.

use std::sync::Arc;

use axum::extract::{Form, Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;
use sqlx::Row;

use super::ui::{empty, head, icon, render};
use super::{csrf_ok, forbidden, guard, redirect, AppState};
use crate::esc;

#[derive(Deserialize)]
pub struct NoteQuery {
    why: Option<String>,
}

/// What a refused "Add a person" says on the page. The address carries only a short code and the words
/// live here, so a link cannot make the console show text of someone else's choosing. Cost: O(1).
fn add_note(code: &str) -> Option<&'static str> {
    match code {
        "telegram_id" => Some("Nobody was added. A Telegram id is a number such as 123456789, not a username. The person can see theirs by writing to @userinfobot in Telegram."),
        "github_login" => Some("Nobody was added. That is not a GitHub login: letters, digits and single hyphens, up to 39 characters."),
        _ => None,
    }
}

/// A Telegram user id: digits only. Approval buttons are matched against it, so a username never matches.
/// Cost: O(len), at most 15 bytes.
fn telegram_id(s: &str) -> bool {
    (1..=15).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

pub async fn page(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(nq): Query<NoteQuery>,
) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let rows = sqlx::query("SELECT id, channel, ref, role, github_login, credit_coauthor, console_token_hint, (SELECT count(*) FROM api_tokens k WHERE k.principal_id = principals.id) AS mcp_tokens FROM principals ORDER BY (channel = 'console') DESC, channel, ref").fetch_all(st.orch.pool()).await.unwrap_or_default();
    let mut b = head(
        "People",
        "Who can approve changes. Being in a chat group never gives that right.",
        "",
    );
    if let Some(note) = nq.why.as_deref().and_then(add_note) {
        b.push_str(&format!("<div class=\"notice warn\">{note}</div>"));
    }
    b.push_str(
        "<div class=\"card\" style=\"margin-bottom:1rem\"><div class=\"grid g3\">\
<div><span class=\"pill ok\">owner</span><p class=\"small muted\">Approves anything, including level 3 (secrets, payments, personal data).</p></div>\
<div><span class=\"pill warn\">team approver</span><p class=\"small muted\">Approves up to level 2 (migrations, login and permissions, deploy, CI).</p></div>\
<div><span class=\"pill\">member</span><p class=\"small muted\">Listed for reference. Cannot approve.</p></div></div></div>",
    );
    b.push_str("<div class=\"card flush\"><div class=\"scroll\"><table><thead><tr><th>Where</th><th>Identity</th><th>Role</th><th>Credit in GitHub history</th><th>Console sign-in</th><th>AI tools</th><th></th></tr></thead><tbody>");
    if rows.is_empty() {
        b.push_str(&format!(
            "<tr><td colspan=\"7\">{}</td></tr>",
            empty("users", "Nobody yet")
        ));
    }
    // what each person's AI tools did in the last week, from the audit log (one statement through the index on the kind of event)
    let calls: std::collections::HashMap<String, i64> = sqlx::query_as::<_, (String, i64)>(
        "SELECT actor, count(*) FROM audit_events WHERE action = 'mcp.call' AND at > now() - interval '7 days' GROUP BY actor",
    )
    .fetch_all(st.orch.pool())
    .await
    .unwrap_or_default()
    .into_iter()
    .collect();
    for r in rows {
        let id: i64 = r.get("id");
        let (channel, reference, role): (String, String, String) =
            (r.get("channel"), r.get("ref"), r.get("role"));
        let builtin = channel == "console" && reference == "admin";
        let login: String = r
            .get::<Option<String>, _>("github_login")
            .unwrap_or_default();
        let credit: bool = r.get("credit_coauthor");
        let pill = match role.as_str() {
            "owner" => "ok",
            "team_approver" => "warn",
            _ => "",
        };
        let credit_form = format!(
            "<form method=\"post\" action=\"/people/{id}/credit\" class=\"row tight\" style=\"gap:.4rem;align-items:center\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><input type=\"text\" name=\"github_login\" value=\"{}\" placeholder=\"{}\" maxlength=\"39\" style=\"width:9rem\" aria-label=\"GitHub login\"><label class=\"small\" style=\"white-space:nowrap\"><input type=\"checkbox\" name=\"credit\" value=\"on\"{}> credit me</label><button class=\"btn small\">Save</button></form>",
            sess.csrf,
            esc(&login),
            if channel == "github" { esc(&reference) } else { "GitHub login".to_string() },
            if credit { " checked" } else { "" },
        );
        let hint: Option<String> = r.get("console_token_hint");
        let signin = if builtin {
            "<span class=\"muted small\">admin token</span>".to_string()
        } else if let Some(h) = hint {
            format!(
                "<span class=\"pill ok\">on</span> <span class=\"muted small\">…{}</span> <form method=\"post\" action=\"/people/{id}/token/remove\" style=\"display:inline\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><button class=\"btn small\" data-confirm=\"Turn off this person's console sign-in?\">Turn off</button></form>",
                esc(&h),
                sess.csrf
            )
        } else {
            format!(
                "<form method=\"post\" action=\"/people/{id}/token\" style=\"display:inline\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><button class=\"btn small\">Create a sign-in</button></form>",
                sess.csrf
            )
        };
        let mcp: i64 = r.get("mcp_tokens");
        let mcp_cell = if mcp == 0 {
            "<span class=\"muted small\">none</span>".to_string()
        } else {
            let week = match calls.get(&format!("{channel}:{reference}")) {
                Some(n) if *n > 0 => format!(
                    " <span class=\"muted small\">{n} call{} this week</span>",
                    if *n == 1 { "" } else { "s" }
                ),
                _ => String::new(),
            };
            format!(
                "<span class=\"small\">{mcp} token{}</span>{week} <form method=\"post\" action=\"/people/{id}/mcp-tokens/remove\" style=\"display:inline\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><button class=\"btn small\" data-confirm=\"Revoke every AI tool token of this person?\">Revoke all</button></form>",
                if mcp == 1 { "" } else { "s" },
                sess.csrf
            )
        };
        b.push_str(&format!(
            "<tr><td>{}</td><td>{}{}</td><td><span class=\"pill {pill}\">{}</span></td><td>{credit_form}</td><td>{signin}</td><td>{mcp_cell}</td><td style=\"text-align:right\">{}</td></tr>",
            esc(&channel),
            esc(&reference),
            if builtin {
                " <span class=\"muted small\">(you, signed in with the admin token)</span>"
            } else if channel == "telegram" && !telegram_id(&reference) {
                " <span class=\"pill warn\" title=\"Buttons are matched against the number, so this person can never approve. Remove the row and add their Telegram id.\">not a Telegram id</span>"
            } else {
                ""
            },
            esc(&role.replace('_', " ")),
            if builtin {
                String::new()
            } else {
                format!(
                    "<form method=\"post\" action=\"/people/{id}/delete\" style=\"display:inline\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><button class=\"btn small danger\" data-confirm=\"Remove this person?\" title=\"Remove\">{}</button></form>",
                    sess.csrf,
                    icon("trash")
                )
            }
        ));
    }
    b.push_str("</tbody></table></div></div>");
    b.push_str("<p class=\"hint\">The agent works on behalf of the person it answers to. When you turn on <strong>credit me</strong>, changes you approved (or asked for, when nobody had to approve) are written in the GitHub history with you as the author and tasklane as the committer, so they count in your contribution graph. Changes always say who requested and who approved them. Off by default, and only you or an owner should turn it on for you.</p>");
    b.push_str(&format!(
        "<div class=\"card\" style=\"margin-top:1rem\"><h2>Add a person</h2><form method=\"post\" action=\"/people\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><div class=\"row\">\
<div><label for=\"ch\">Where they approve</label><select id=\"ch\" name=\"channel\"><option value=\"telegram\">Telegram (buttons in a chat group)</option><option value=\"github\">GitHub</option></select></div>\
<div><label for=\"rf\">Their id there</label><input id=\"rf\" type=\"text\" name=\"reference\" required maxlength=\"64\" placeholder=\"Telegram user id, for example 123456789\"></div>\
<div><label for=\"ro\">Role</label><select id=\"ro\" name=\"role\"><option value=\"team_approver\">Team approver (up to level 2)</option><option value=\"owner\">Owner (everything)</option><option value=\"member\">Member (cannot approve)</option></select></div>\
<div class=\"row tight\"><button class=\"btn primary\">{} Add</button></div></div><p class=\"hint\">A Telegram user id is a number, not a username. A person finds theirs by writing /start to the bot in a private chat: it answers with the number. Once they are on this list as an owner or an approver, approval requests for every repository arrive in that private chat.</p></form></div>",
        sess.csrf,
        icon("plus")
    ));
    render(&st, &sess.csrf, "people", "People", &b)
        .await
        .into_response()
}

#[derive(Deserialize)]
pub struct AddIn {
    csrf: String,
    channel: String,
    reference: String,
    role: String,
}

pub async fn add(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(f): Form<AddIn>,
) -> Response {
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    let reference = f.reference.trim();
    if !matches!(f.channel.as_str(), "telegram" | "github")
        || !matches!(f.role.as_str(), "owner" | "team_approver" | "member")
        || reference.is_empty()
        || reference.len() > 64
    {
        return (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "check the fields",
        )
            .into_response();
    }
    if f.channel == "telegram" && !telegram_id(reference) {
        return redirect("/people?why=telegram_id");
    }
    if f.channel == "github" && !tasklane_orchestrator::valid_login(reference) {
        return redirect("/people?why=github_login");
    }
    let _ = sqlx::query("INSERT INTO principals (channel, ref, role) VALUES ($1, $2, $3) ON CONFLICT (channel, ref) DO UPDATE SET role = $3")
        .bind(&f.channel)
        .bind(reference)
        .bind(&f.role)
        .execute(st.orch.pool())
        .await;
    let _ = sqlx::query("INSERT INTO audit_events (actor, action, detail) VALUES ('console:admin', 'people.added', $1)")
        .bind(json!({"channel": f.channel, "role": f.role}))
        .execute(st.orch.pool())
        .await;
    redirect("/people")
}

#[derive(Deserialize)]
pub struct CreditIn {
    csrf: String,
    github_login: String,
    credit: Option<String>,
}

/// Set the GitHub login of a person and whether the history credits them for work done on their behalf.
pub async fn set_credit(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<CreditIn>,
) -> Response {
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    let login = f.github_login.trim();
    let credit = f.credit.as_deref() == Some("on");
    if !login.is_empty() && !tasklane_orchestrator::valid_login(login) {
        return (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "that is not a GitHub login",
        )
            .into_response();
    }
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT channel, ref FROM principals WHERE id = $1")
            .bind(id)
            .fetch_optional(st.orch.pool())
            .await
            .unwrap_or(None);
    let Some((channel, reference)) = row else {
        return (axum::http::StatusCode::NOT_FOUND, "no such person").into_response();
    };
    if credit && login.is_empty() && channel != "github" {
        return (
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "to be credited, give your GitHub login",
        )
            .into_response();
    }
    // a different login is a different person: the id GitHub gave for the old one no longer applies
    let _ = sqlx::query(
        "UPDATE principals SET github_login = NULLIF($2, ''), credit_coauthor = $3,
         github_id = CASE WHEN lower(coalesce(github_login, '')) = lower($2) THEN github_id ELSE NULL END
         WHERE id = $1",
    )
    .bind(id)
    .bind(login)
    .bind(credit)
    .execute(st.orch.pool())
    .await;
    let _ = sqlx::query("INSERT INTO audit_events (actor, action, detail) VALUES ('console:admin', 'people.credit', $1)")
        .bind(json!({"channel": channel, "ref": reference, "credit": credit}))
        .execute(st.orch.pool())
        .await;
    redirect("/people")
}

#[derive(Deserialize)]
pub struct CsrfIn {
    csrf: String,
}

pub async fn delete(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<CsrfIn>,
) -> Response {
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    // the console admin cannot be removed here
    let _ = sqlx::query(
        "DELETE FROM principals WHERE id = $1 AND NOT (channel = 'console' AND ref = 'admin')",
    )
    .bind(id)
    .execute(st.orch.pool())
    .await;
    let _ = sqlx::query("INSERT INTO audit_events (actor, action, detail) VALUES ('console:admin', 'people.removed', '{}')").execute(st.orch.pool()).await;
    redirect("/people")
}

#[derive(Deserialize)]
pub struct CsrfOnly {
    csrf: String,
}

/// Make a sign-in token for a person. It is shown once; only its hash is kept.
pub async fn make_token(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<CsrfOnly>,
) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    let token = super::random_hex();
    let done = sqlx::query(
        "UPDATE principals SET console_token_hash = $2, console_token_hint = $3
         WHERE id = $1 AND NOT (channel = 'console' AND ref = 'admin')",
    )
    .bind(id)
    .bind(tasklane_orchestrator::sha256_hex(&token))
    .bind(&token[token.len() - 4..])
    .execute(st.orch.pool())
    .await;
    if done.map(|r| r.rows_affected()).unwrap_or(0) != 1 {
        return redirect("/people");
    }
    let _ = sqlx::query("INSERT INTO audit_events (actor, action, detail) VALUES ('console:admin', 'people.signin_created', $1)")
        .bind(json!({"principal_id": id}))
        .execute(st.orch.pool())
        .await;
    let mut b = head(
        "Sign-in token",
        "",
        "<a class=\"btn\" href=\"/people\">Back to People</a>",
    );
    b.push_str(&format!(
        "<div class=\"card\"><p>Give this token to the person. It is shown <strong>once</strong>; if it is lost, make a new one (that turns the old one off).</p><p><code style=\"word-break:break-all;font-size:1.05rem\">{}</code></p><p class=\"hint\">They sign in at the console with it. They see the work and can approve what their role allows, and they add their own model account under My account. Owners keep the settings.</p></div>",
        esc(&token)
    ));
    render(&st, &sess.csrf, "people", "Sign-in token", &b)
        .await
        .into_response()
}

/// Revoke every AI tool token of a person, as when they leave. Their console sign-in is a different thing and stays
/// until it is turned off. Cost: O(log T + t) for the t tokens, and one audit row.
pub async fn remove_mcp_tokens(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<CsrfIn>,
) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    let n = crate::mcp::token::revoke_all(st.orch.pool(), id).await;
    if n > 0 {
        let _ = sqlx::query("INSERT INTO audit_events (actor, action, detail) VALUES ($1, 'mcp.tokens_revoked', $2)")
            .bind(format!("{}:{}", sess.channel, sess.reference))
            .bind(json!({"principal_id": id, "tokens": n}))
            .execute(st.orch.pool())
            .await;
    }
    redirect("/people")
}

pub async fn remove_token(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<CsrfOnly>,
) -> Response {
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    let _ = sqlx::query(
        "UPDATE principals SET console_token_hash = NULL, console_token_hint = NULL WHERE id = $1",
    )
    .bind(id)
    .execute(st.orch.pool())
    .await;
    // sessions of that person end now
    let _ = sqlx::query("DELETE FROM console_sessions WHERE principal_id = $1")
        .bind(id)
        .execute(st.orch.pool())
        .await;
    redirect("/people")
}
