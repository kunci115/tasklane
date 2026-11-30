//! My account: who I am signed in as, and my own model account. Each person can have an account of
//! their own; work done for them uses it, so accounts do not get mixed.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Form, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{json, Value};

use super::ui::{head, icon, render};
use super::{csrf_ok, forbidden, guard, redirect, AppState, Session};
use crate::esc;

const CALL: Duration = Duration::from_secs(10);

pub async fn page(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let me = format!("{}:{}", sess.channel, sess.reference);
    let mut b = head(
        "My account",
        "Who you are signed in as, and the model account that does your work.",
        "",
    );
    b.push_str(&format!(
        "<div class=\"card\"><p>Signed in as <strong>{}</strong> <span class=\"pill\">{}</span></p>{}</div>",
        esc(&me),
        esc(&sess.role.replace('_', " ")),
        if sess.channel == "console" {
            "<p class=\"hint\">You used the admin token, which acts for the whole installation and has no model account of its own: its work uses the shared accounts under Model accounts. People get their own sign-in under People.</p>"
        } else {
            ""
        }
    ));
    if sess.channel == "console" {
        b.push_str(&format!(
            "<div class=\"card\" style=\"margin-top:1rem\"><h2>Admin token</h2><form method=\"post\" action=\"/me/admin-token\" autocomplete=\"off\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><div class=\"row\">\
<div><label for=\"nt\">New token</label><input id=\"nt\" type=\"password\" name=\"token\" required minlength=\"5\" maxlength=\"200\" autocomplete=\"new-password\" style=\"width:20rem\"></div>\
<div><label for=\"nt2\">Again</label><input id=\"nt2\" type=\"password\" name=\"again\" required minlength=\"5\" maxlength=\"200\" autocomplete=\"new-password\" style=\"width:20rem\"></div>\
<div class=\"row tight\"><button class=\"btn primary\" data-confirm=\"Change the admin token? Other admin sessions end.\">Change</button></div></div>\
<p class=\"hint\">At least 5 characters (a short token is easy to guess: five wrong tries from one address shut it out for five minutes, and that is all that protects it). After the change only the new token signs in as admin (the one in the server's environment stops working). Only a hash is kept. If you lose it, delete the row <code>admin_token_hash</code> from <code>sync_state</code> in the database and the environment token works again.</p></form></div>",
            sess.csrf
        ));
    }
    if sess.channel != "console" {
        let rows = st
            .orch
            .engine_call_with("accounts", json!({"owner": me}), CALL)
            .await
            .ok()
            .and_then(|v| v.get("rows").and_then(Value::as_array).cloned())
            .unwrap_or_default();
        b.push_str("<div class=\"card\" style=\"margin-top:1rem\"><h2>Your model account</h2>");
        if rows.is_empty() {
            b.push_str("<p class=\"muted\">You have none yet. Work for you uses the shared accounts until you add one.</p>");
        }
        for r in &rows {
            let label = r.get("label").and_then(Value::as_str).unwrap_or("");
            let sleep = r.get("cooldown_secs").and_then(Value::as_u64).unwrap_or(0);
            b.push_str(&format!(
                "<form method=\"post\" action=\"/me/account/remove\" class=\"row tight\" style=\"align-items:center;gap:.6rem;margin:.3rem 0\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><input type=\"hidden\" name=\"label\" value=\"{}\"><span>{} <code>{}</code></span>{}<button class=\"btn small danger\" data-confirm=\"Remove your account?\">{} Remove</button></form>",
                sess.csrf,
                esc(label),
                esc(label),
                esc(r.get("token").and_then(Value::as_str).unwrap_or("")),
                if sleep > 0 { "<span class=\"pill warn\">used up, waking later</span>" } else { "<span class=\"pill ok\">ready</span>" },
                icon("trash")
            ));
        }
        b.push_str(&format!(
            "<form method=\"post\" action=\"/me/account\" autocomplete=\"off\" style=\"margin-top:.8rem\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><div class=\"row\">\
<div><label for=\"ak\">Kind</label><select id=\"ak\" name=\"kind\"><option value=\"oauth\">Claude subscription token</option><option value=\"api_key\">Anthropic API key</option></select></div>\
<div><label for=\"at\">Token</label><input id=\"at\" type=\"password\" name=\"token\" required maxlength=\"400\" autocomplete=\"off\" style=\"width:22rem\"></div>\
<div class=\"row tight\"><button class=\"btn primary\">{} Add</button></div></div>\
<p class=\"hint\">Run <code>claude setup-token</code> on a computer where your own account is signed in and paste the token. It is stored where only tasklane can read it and never shown again. Work that you approve (or that is opened for you) runs on your account first, then on the shared ones if yours is used up. Nobody else's work ever uses yours.</p></form></div>",
            sess.csrf,
            icon("plus")
        ));
    }
    b.push_str(&mcp_card(&st, &sess, &headers).await);
    render(&st, &sess.csrf, "me", "My account", &b)
        .await
        .into_response()
}

/// The row of the person a session is: the admin token is the built-in `console:admin`. Cost: one statement through
/// the unique key, O(log P).
async fn principal_id(st: &AppState, sess: &Session) -> Option<i64> {
    sqlx::query_scalar("SELECT id FROM principals WHERE channel = $1 AND ref = $2")
        .bind(&sess.channel)
        .bind(&sess.reference)
        .fetch_optional(st.orch.pool())
        .await
        .ok()
        .flatten()
}

/// The card for the AI tool tokens of the person signed in: what a token can do, the tokens they hold, a form for
/// a new one, and the address to put in the tool. Cost: two statements, O(log P + t) for t tokens.
async fn mcp_card(st: &AppState, sess: &Session, headers: &HeaderMap) -> String {
    let Some(pid) = principal_id(st, sess).await else {
        return String::new();
    };
    let base = crate::mcp::base_url(st, headers);
    let mut rows = String::new();
    let calls = crate::mcp::token::calls_by_token(
        st.orch.pool(),
        &format!("{}:{}", sess.channel, sess.reference),
    )
    .await;
    for t in crate::mcp::token::list(st.orch.pool(), pid).await {
        rows.push_str(&format!(
            "<tr><td>{}</td><td><code>…{}</code></td><td>{}</td><td>{}</td><td>{}</td><td style=\"text-align:right\"><form method=\"post\" action=\"/me/mcp-token/{}/remove\" style=\"display:inline\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><button class=\"btn small danger\" data-confirm=\"Revoke this token? The AI tool that uses it stops working.\">{} Revoke</button></form></td></tr>",
            if t.label.is_empty() { "<span class=\"muted\">no label</span>".to_string() } else { esc(&t.label) },
            esc(&t.hint),
            esc(&t.created),
            t.last_used.as_deref().map(esc).unwrap_or_else(|| "<span class=\"muted\">never</span>".to_string()),
            calls.get(&t.id).copied().unwrap_or(0),
            t.id,
            esc(&sess.csrf),
            icon("trash")
        ));
    }
    let table = if rows.is_empty() {
        "<p class=\"muted\">You have no token yet.</p>".to_string()
    } else {
        format!("<div class=\"scroll\"><table><thead><tr><th>Label</th><th>Token</th><th>Made (UTC)</th><th>Last used (UTC)</th><th>Calls, 7 days</th><th></th></tr></thead><tbody>{rows}</tbody></table></div>")
    };
    let may_answer = if matches!(sess.role.as_str(), "owner" | "team_approver") {
        "answer the agent on any ticket"
    } else {
        "answer the agent on the tickets you made"
    };
    format!(
        "<div class=\"card\" style=\"margin-top:1rem\"><h2>AI tools (MCP)</h2>\
<p>Let your own AI tool (Claude Code, Cursor, Codex, Gemini CLI) check where tickets stand and hand work to the orchestrator. A token acts as you, <strong>{}</strong> ({}): through it a tool can read the tickets, make tickets whose plan always waits for a person to approve it, and {}. It cannot approve, merge, release or change a setting.</p>{table}\
<form method=\"post\" action=\"/me/mcp-token\" autocomplete=\"off\" style=\"margin-top:.8rem\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><div class=\"row\">\
<div><label for=\"ml\">Label (which machine or tool)</label><input id=\"ml\" type=\"text\" name=\"label\" maxlength=\"40\" placeholder=\"for example: work laptop, Claude Code\" style=\"width:20rem\"></div>\
<div class=\"row tight\"><button class=\"btn primary\">{} Create a token</button></div></div>\
<p class=\"hint\">The token is shown once; only a hash is kept, so a lost one is replaced, not recovered. Up to {} tokens each. The address of the server is <code>{}/mcp</code>. Revoke a token the moment a machine is lost or changes hands.</p></form></div>",
        esc(&format!("{}:{}", sess.channel, sess.reference)),
        esc(&sess.role.replace('_', " ")),
        may_answer,
        esc(&sess.csrf),
        icon("plus"),
        crate::mcp::token::MAX_PER_PERSON,
        esc(&base)
    )
}

#[derive(Deserialize)]
pub struct McpIn {
    csrf: String,
    #[serde(default)]
    label: String,
}

/// Make an AI tool token for the person signed in. It is shown once, with the commands that put it in a tool, and
/// only its hash is kept.
/// Cost: O(1) statements (the person, the insert, one audit row).
pub async fn make_mcp_token(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(f): Form<McpIn>,
) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    let Some(pid) = principal_id(&st, &sess).await else {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            "You are not on the People list.",
        )
            .into_response();
    };
    let token = match crate::mcp::token::create(st.orch.pool(), pid, &f.label).await {
        Ok(Some(t)) => t,
        Ok(None) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                format!(
                    "You already hold {} tokens. Revoke one you do not use first.",
                    crate::mcp::token::MAX_PER_PERSON
                ),
            )
                .into_response()
        }
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "The token could not be made.",
            )
                .into_response()
        }
    };
    let me = format!("{}:{}", sess.channel, sess.reference);
    let _ = sqlx::query(
        "INSERT INTO audit_events (actor, action, detail) VALUES ($1, 'mcp.token_created', $2)",
    )
    .bind(&me)
    .bind(json!({"label": crate::mcp::token::clean_label(&f.label)}))
    .execute(st.orch.pool())
    .await;
    let base = crate::mcp::base_url(&st, &headers);
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let file_id = crate::mcp::installer::hold(
        pid,
        crate::mcp::installer::bundle(&base, &token, &me, &sess.role, unix),
    );
    let mut b = head(
        "AI tool token",
        "",
        "<a class=\"btn\" href=\"/me\">Back to My account</a>",
    );
    b.push_str(&format!(
        "<div class=\"card\"><p>Copy it now. It is shown <strong>once</strong>; if it is lost, make a new one.</p><p><code style=\"word-break:break-all;font-size:1.05rem\">{token}</code></p>\
<h2>Claude Desktop (Mac or Windows)</h2><p>For anybody who does not use a terminal: no command, nothing to install first.</p>\
<p><a class=\"btn primary\" href=\"/me/mcp-token/installer/{installer}\">Download the installer</a></p>\
<ol><li>Open the file that was downloaded, <code>tasklane.mcpb</code>: double-click it (or drag it onto the Claude Desktop window, or use Settings, Extensions, Advanced settings, Install Extension).</li>\
<li>Claude Desktop shows what it is and who it acts as. Press <strong>Install</strong>.</li>\
<li>Start a new chat and write: <em>List the repositories of the orchestrator.</em> Claude may ask to allow the tool the first time.</li></ol>\
<p class=\"hint\">The file holds your token: do not send it to anybody and delete it once it is installed. This download works for 15 minutes; after that, make another token. It reaches tasklane at the address you are using now.</p>\
<h2>Claude Code</h2><pre style=\"white-space:pre-wrap;word-break:break-all\">claude mcp add --transport http orchestrator {url}/mcp --header \"Authorization: Bearer {token}\"</pre>\
<h2>Other tools</h2><p>Any tool that speaks MCP over HTTP takes the same address and the same header. As JSON, the way Cursor and Gemini CLI read it (the key for the address is <code>url</code>, or <code>httpUrl</code> in Gemini CLI):</p>\
<pre style=\"white-space:pre-wrap;word-break:break-all\">{{\"mcpServers\": {{\"orchestrator\": {{\"url\": \"{url}/mcp\", \"headers\": {{\"Authorization\": \"Bearer {token}\"}}}}}}}}</pre>\
<p class=\"hint\">The token sits in that tool's own settings file, so keep the file private. It works only on this network. Revoke it here under AI tools if the machine is lost.</p></div>",
        token = esc(&token),
        url = esc(&base),
        installer = file_id,
    ));
    render(&st, &sess.csrf, "me", "AI tool token", &b)
        .await
        .into_response()
}

/// The installer for Claude Desktop that was made with a token: to the person it was made for, three times in a quarter of
/// an hour, and then it is gone (`mcp/installer.rs`). A person who is not signed in is sent to sign in, and anybody else, or
/// a file that is gone, is told so. Cost: O(1) statements and the size of the file, a few kilobytes.
pub async fn installer(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    use axum::http::header::{
        CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS,
    };
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let file = match principal_id(&st, &sess).await {
        Some(pid) => crate::mcp::installer::take(&id, pid),
        None => None,
    };
    let Some(bytes) = file else {
        return (
            StatusCode::NOT_FOUND,
            "This download has expired, or was already used. Make a new token to get a new installer.",
        )
            .into_response();
    };
    let _ = sqlx::query(
        "INSERT INTO audit_events (actor, action, detail) VALUES ($1, 'mcp.installer_downloaded', '{}')",
    )
    .bind(format!("{}:{}", sess.channel, sess.reference))
    .execute(st.orch.pool())
    .await;
    (
        StatusCode::OK,
        [
            (CONTENT_TYPE, "application/octet-stream"),
            (
                CONTENT_DISPOSITION,
                "attachment; filename=\"tasklane.mcpb\"",
            ),
            (CACHE_CONTROL, "no-store"),
            (X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        bytes.as_ref().clone(),
    )
        .into_response()
}

#[derive(Deserialize)]
pub struct CsrfIn {
    csrf: String,
}

/// Revoke one of the person's own tokens. Cost: O(log T) statements, two.
pub async fn remove_mcp_token(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<i64>,
    Form(f): Form<CsrfIn>,
) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    if let Some(pid) = principal_id(&st, &sess).await {
        if crate::mcp::token::revoke(st.orch.pool(), pid, id).await {
            let _ = sqlx::query("INSERT INTO audit_events (actor, action, detail) VALUES ($1, 'mcp.token_revoked', '{}')")
                .bind(format!("{}:{}", sess.channel, sess.reference))
                .execute(st.orch.pool())
                .await;
        }
    }
    redirect("/me")
}

#[derive(Deserialize)]
pub struct AddIn {
    csrf: String,
    kind: String,
    token: String,
}

fn label_for(reference: &str, existing: &[String]) -> String {
    let base: String = reference
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(30)
        .collect();
    let mut label = base.clone();
    let mut n = 2;
    while existing.contains(&label) {
        label = format!("{base}-{n}");
        n += 1;
    }
    label
}

pub async fn add_account(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(f): Form<AddIn>,
) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    if sess.channel == "console" {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            "The admin token has no account of its own; add shared accounts under Model accounts.",
        )
            .into_response();
    }
    let me = format!("{}:{}", sess.channel, sess.reference);
    let all: Vec<String> = st
        .orch
        .engine_call_with("accounts", json!({}), CALL)
        .await
        .ok()
        .and_then(|v| v.get("rows").and_then(Value::as_array).cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|r| r.get("label").and_then(Value::as_str).map(str::to_string))
        .collect();
    let label = label_for(&sess.reference, &all);
    let r = st
        .orch
        .engine_call_with(
            "account",
            json!({"action": "add", "label": label, "kind": f.kind, "token": f.token.trim(), "owner": me, "scope": me}),
            CALL,
        )
        .await;
    match r {
        Ok(_) => {
            let _ = sqlx::query("INSERT INTO audit_events (actor, action, detail) VALUES ($1, 'accounts.added', $2)")
                .bind(&me)
                .bind(json!({"account": label, "owner": me}))
                .execute(st.orch.pool())
                .await;
            redirect("/me")
        }
        Err(e) => {
            let text = e.to_string();
            let text = text.split_once("): ").map(|(_, m)| m).unwrap_or(&text);
            (StatusCode::UNPROCESSABLE_ENTITY, text.to_string()).into_response()
        }
    }
}

#[derive(Deserialize)]
pub struct RemoveIn {
    csrf: String,
    label: String,
}

pub async fn remove_account(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(f): Form<RemoveIn>,
) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    let me = format!("{}:{}", sess.channel, sess.reference);
    let r = st
        .orch
        .engine_call_with(
            "account",
            json!({"action": "remove", "label": f.label, "scope": me}),
            CALL,
        )
        .await;
    match r {
        Ok(_) => redirect("/me"),
        Err(_) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "That is not one of your accounts.",
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
pub struct TokenIn {
    csrf: String,
    token: String,
    again: String,
}

/// Change the admin token. Only the admin session may; every other admin session ends.
pub async fn change_admin_token(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(f): Form<TokenIn>,
) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    if sess.channel != "console" {
        return forbidden();
    }
    if f.token != f.again {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            "The two tokens are not the same.",
        )
            .into_response();
    }
    if f.token.chars().count() < 5 || f.token.chars().count() > 200 {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            "The token needs at least 5 characters (and at most 200).",
        )
            .into_response();
    }
    let hash = tasklane_orchestrator::sha256_hex(&f.token);
    let _ = sqlx::query("INSERT INTO sync_state (key, value) VALUES ('admin_token_hash', $1) ON CONFLICT (key) DO UPDATE SET value = $1, updated_at = now()")
        .bind(&hash)
        .execute(st.orch.pool())
        .await;
    let _ = sqlx::query("DELETE FROM console_sessions WHERE principal_id IS NULL AND csrf <> $1")
        .bind(&sess.csrf)
        .execute(st.orch.pool())
        .await;
    let _ = sqlx::query("INSERT INTO audit_events (actor, action, detail) VALUES ('console:admin', 'admin.token_changed', '{}')")
        .execute(st.orch.pool())
        .await;
    redirect("/me")
}
