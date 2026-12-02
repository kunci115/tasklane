//! Ask the AI: a conversation per person about any repository, answered read-only from its code and
//! notes, with the earlier messages carried along. A conversation can be turned into an issue that a
//! person edits and creates; the issue carries what the conversation established.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Form, Path, Query, State};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures_util::stream;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;
use tasklane_orchestrator::{End, Frame, Told};

use super::tickets::brief_part;
use super::ui::{empty, head, icon, render};
use super::{csrf_ok, forbidden, guard, redirect, AppState, Session};
use crate::esc;
use crate::tickets::{create_ticket, CreateError, Created};

fn who(sess: &Session) -> String {
    format!("{}:{}", sess.channel, sess.reference)
}

#[derive(Deserialize)]
pub struct Pick {
    c: Option<i64>,
}

pub async fn page(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<Pick>,
) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    match q.c {
        Some(c) => conversation(&st, &sess, c, "", None).await,
        None => start(&st, &sess).await,
    }
}

async fn start(st: &AppState, sess: &Session) -> Response {
    let mut b = head(
        "Ask the AI",
        "Learn how a repository works, think out loud about a feature, then turn the conversation into an issue. The AI only reads; it changes nothing.",
        "",
    );
    let repos = sqlx::query(
        "SELECT id, external_id FROM services
             WHERE NOT archived AND NOT (hidden OR external_id = ANY($1)) ORDER BY external_id",
    )
    .bind(super::repos::hidden_repos())
    .fetch_all(st.orch.pool())
    .await
    .unwrap_or_default();
    if repos.is_empty() {
        b.push_str(&empty(
            "No repositories yet",
            "Connect GitHub and let a repository in first.",
        ));
        return render(st, &sess.csrf, "ask", "Ask the AI", &b)
            .await
            .into_response();
    }
    // the repository of the last conversation is the one to ask about again
    let last: Option<i64> = sqlx::query_scalar(
        "SELECT service_id FROM conversations WHERE owner = $1 ORDER BY updated_at DESC LIMIT 1",
    )
    .bind(who(sess))
    .fetch_optional(st.orch.pool())
    .await
    .ok()
    .flatten();
    let mut opts = String::new();
    for r in &repos {
        let id: i64 = r.get("id");
        let name: String = r.get("external_id");
        opts.push_str(&format!(
            "<option value=\"{id}\"{}>{}</option>",
            if last == Some(id) { " selected" } else { "" },
            esc(&name)
        ));
    }
    b.push_str(&format!(
        "<div class=\"card\"><form method=\"post\" action=\"/ask/new\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><div class=\"row\"><div><label for=\"rp\">Repository</label><select id=\"rp\" name=\"repo\">{opts}</select></div></div><div class=\"field\" style=\"margin-top:.8rem\"><label for=\"fq\">Start with a question <span class=\"muted\" style=\"font-weight:400\">(optional)</span></label><textarea id=\"fq\" name=\"text\" rows=\"2\" maxlength=\"20000\" data-submit-on-enter placeholder=\"For example: how does the export work, and where would a CSV option go?\"></textarea><div class=\"hint\">Enter sends it. Shift and Enter make a new line. Leave it empty to start a blank conversation.</div></div><div class=\"row tight\"><button class=\"btn primary\">{} New conversation</button></div></form></div>",
        sess.csrf,
        icon("chat")
    ));
    let mine = sqlx::query(
        "SELECT c.id, c.title, c.updated_at, s.external_id
         FROM conversations c JOIN services s ON s.id = c.service_id
         WHERE c.owner = $1 AND NOT s.archived ORDER BY c.updated_at DESC LIMIT 30",
    )
    .bind(who(sess))
    .fetch_all(st.orch.pool())
    .await
    .unwrap_or_default();
    if !mine.is_empty() {
        b.push_str("<div class=\"card flush\" style=\"margin-top:1rem\"><div class=\"scroll\"><table><thead><tr><th>Your conversations</th><th>Repository</th></tr></thead><tbody>");
        for r in mine {
            let id: i64 = r.get("id");
            let title: String = r.get("title");
            let repo: String = r.get("external_id");
            b.push_str(&format!(
                "<tr><td><a href=\"/ask?c={id}\">{}</a></td><td>{}</td></tr>",
                esc(if title.is_empty() {
                    "(no question yet)"
                } else {
                    &title
                }),
                esc(&repo)
            ));
        }
        b.push_str("</tbody></table></div></div>");
    }
    render(st, &sess.csrf, "ask", "Ask the AI", &b)
        .await
        .into_response()
}

/// How many messages of a conversation the page shows; the rest stay in the database and in the AI's view.
const SHOWN: i64 = 200;

/// Where a person can start in an empty conversation. Shown only where scripts run, because they need them.
const STARTERS: [&str; 4] = [
    "How is this repository organised, and where should I start reading?",
    "Walk me through what happens from a request coming in to the answer going out.",
    "Where would I change something to add a new field, end to end?",
    "What do the team's notes say about this repository that the code does not?",
];

/// One message. The AI's text is plain here; the script turns it into formatted text, and a page without the
/// script still reads it. Cost: O(length), one escape.
fn message_html(role: &str, body: &str) -> String {
    if role == "person" {
        format!(
            "<article class=\"m me\"><div class=\"bubble\">{}</div></article>",
            esc(body)
        )
    } else {
        format!(
            "<article class=\"m ai\"><div class=\"who\" aria-hidden=\"true\">AI</div><div class=\"body\"><div class=\"md\" data-md>{}</div></div></article>",
            esc(body)
        )
    }
}

/// The chat: the messages, the place an answer appears while it is written, and the box to ask in. Cost: O(shown
/// messages), one escape each.
#[allow(clippy::too_many_arguments)]
fn chat_html(
    conv: i64,
    csrf: &str,
    repo: &str,
    msgs: &[(String, String)],
    older: bool,
    live: bool,
    cut_off: Option<&str>,
    tools: &[String],
) -> String {
    let mut h = format!(
        "<section class=\"chat\" id=\"chat\" data-conv=\"{conv}\" data-csrf=\"{csrf}\" data-streaming=\"{}\">",
        if live { "1" } else { "0" }
    );
    if !tools.is_empty() {
        h.push_str(&format!(
            "<div class=\"chat-tools small muted\">Looks things up in {}</div>",
            tools
                .iter()
                .map(|t| format!("<span class=\"pill info\">{}</span>", esc(t)))
                .collect::<Vec<_>>()
                .join(" ")
        ));
    }
    h.push_str("<div class=\"chat-log\" id=\"log\"><div class=\"chat-col\">");
    if older {
        h.push_str(&format!("<p class=\"muted small\" style=\"text-align:center\">Only the last {SHOWN} messages are shown. The AI still sees the earlier ones.</p>"));
    }
    if msgs.is_empty() {
        h.push_str(&format!(
            "<div class=\"chat-empty\" id=\"empty\"><h2>Ask about {}</h2><p class=\"muted\">How a part works, where something lives, what would have to change for a feature.</p><div class=\"chips\" id=\"starters\" hidden>{}</div></div>",
            esc(repo),
            STARTERS
                .iter()
                .map(|q| format!("<button type=\"button\" class=\"chip\" data-ask=\"{}\">{}</button>", esc(q), esc(q)))
                .collect::<String>()
        ));
    }
    for (role, body) in msgs {
        h.push_str(&message_html(role, body));
    }
    if live {
        h.push_str("<article class=\"m ai live\" id=\"live\"><div class=\"who\" aria-hidden=\"true\">AI</div><div class=\"body\"><div class=\"acts\" id=\"acts\"></div><div class=\"md\" id=\"answer\"></div><div class=\"wait\" id=\"wait\"><span class=\"dots\"><i></i><i></i><i></i></span><span id=\"waitmsg\">Waiting for an agent</span></div></div></article>");
    }
    if let Some(why) = cut_off {
        h.push_str(&format!(
            "<div class=\"notice warn\" id=\"cut\">{} <form method=\"post\" action=\"/ask/{conv}/retry\" style=\"display:inline\"><input type=\"hidden\" name=\"csrf\" value=\"{csrf}\"><button class=\"btn small\" id=\"retry\">Ask again</button></form></div>",
            esc(why)
        ));
    }
    h.push_str("</div></div>");
    h.push_str(&format!(
        "<form class=\"composer\" id=\"composer\" method=\"post\" action=\"/ask/{conv}/say\"><input type=\"hidden\" name=\"csrf\" value=\"{csrf}\"><textarea id=\"q\" name=\"text\" rows=\"1\" maxlength=\"20000\" required placeholder=\"Ask about this repository\" aria-label=\"Your question\"></textarea><button class=\"send\" type=\"submit\" aria-label=\"Send\"><svg viewBox=\"0 0 24 24\" width=\"18\" height=\"18\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"2.4\" stroke-linecap=\"round\" stroke-linejoin=\"round\"><path d=\"M12 19V5M5 12l7-7 7 7\"/></svg></button><button class=\"stop\" type=\"button\" id=\"stop\" hidden aria-label=\"Stop\"><svg viewBox=\"0 0 24 24\" width=\"16\" height=\"16\" fill=\"currentColor\"><rect x=\"6\" y=\"6\" width=\"12\" height=\"12\" rx=\"2\"/></svg></button></form><p class=\"composer-hint muted small\">Enter sends, Shift+Enter adds a line. The answer appears as it is written.</p><div class=\"sr\" id=\"status\" role=\"status\" aria-live=\"polite\"></div></section><script src=\"/static/ask.js?v={}\" defer></script>",
        super::ui::asset_key()
    ));
    h
}

/// The conversation page; `notice` is shown above it, `draft` (title, body) opens the issue form.
async fn conversation(
    st: &AppState,
    sess: &Session,
    conv: i64,
    notice: &str,
    draft: Option<(String, String)>,
) -> Response {
    let row = sqlx::query(
        "SELECT s.external_id FROM conversations c JOIN services s ON s.id = c.service_id
         WHERE c.id = $1 AND c.owner = $2 AND NOT s.archived",
    )
    .bind(conv)
    .bind(who(sess))
    .fetch_optional(st.orch.pool())
    .await
    .ok()
    .flatten();
    let Some(row) = row else {
        return redirect("/ask");
    };
    let repo: String = row.get("external_id");
    let can_tell = matches!(sess.role.as_str(), "owner" | "team_approver");
    let open: Vec<sqlx::postgres::PgRow> = if can_tell {
        sqlx::query(
            "SELECT t.id, t.external_ref, t.title, t.state, t.reporter_ref FROM tickets t JOIN services s ON s.id = t.service_id
             WHERE s.external_id = $1 AND s.source = $2 AND t.state NOT LIKE 'closed\\_%' AND t.state <> 'merged'
             ORDER BY t.id DESC LIMIT 30",
        )
        .bind(&repo)
        .bind(&st.orch.config().source_name)
        .fetch_all(st.orch.pool())
        .await
        .unwrap_or_default()
    } else {
        Vec::new()
    };
    // The last SHOWN messages, oldest first; a longer conversation says so. Cost: O(SHOWN) rows by the
    // (conversation, id) index, however long the conversation is.
    let mut msgs = sqlx::query(
        "SELECT role, body FROM conversation_messages WHERE conversation_id = $1 ORDER BY id DESC LIMIT $2",
    )
    .bind(conv)
    .bind(SHOWN + 1)
    .fetch_all(st.orch.pool())
    .await
    .unwrap_or_default();
    let older = msgs.len() as i64 > SHOWN;
    msgs.truncate(SHOWN as usize);
    msgs.reverse();
    // The tools this repository's AI may look things up in when asked from here.
    let tools: Vec<String> = sqlx::query_scalar(
        "SELECT t.name FROM agent_tools t LEFT JOIN services s ON s.id = t.service_id
         WHERE t.enabled AND 'ask' = ANY(t.roles) AND (t.service_id IS NULL OR (s.source = $2 AND s.external_id = $1))
         ORDER BY t.name LIMIT 12",
    )
    .bind(&repo)
    .bind(&st.orch.config().source_name)
    .fetch_all(st.orch.pool())
    .await
    .unwrap_or_default();
    // An answer being written has the person's question as the last message; a question with no answer
    // and nothing being written was cut off (a restart) or failed.
    let asked_last = msgs
        .last()
        .is_some_and(|m| m.get::<String, _>("role") == "person");
    let inflight = st.orch.conv_inflight(conv);
    let live = asked_last && inflight.as_ref().is_some_and(|i| !i.is_ended());
    let cut_off: Option<String> =
        (asked_last && !live).then(|| match inflight.as_ref().and_then(|i| i.end()) {
            Some(End::Failed(why)) => why,
            Some(End::Stopped) => "You stopped it.".to_string(),
            _ => "The answer was cut off, for example by a restart while it was being written."
                .to_string(),
        });
    let mut b = head(
        &format!("Ask the AI about {repo}"),
        "It reads the code and the team's notes, and looks things up in the tools shown below. It changes nothing.",
        "<a class=\"btn small\" href=\"/ask\">All conversations</a>",
    );
    if !notice.is_empty() {
        b.push_str(&format!("<div class=\"card\"><p>{}</p></div>", esc(notice)));
    }
    let pairs: Vec<(String, String)> = msgs
        .iter()
        .map(|m| (m.get("role"), m.get("body")))
        .collect();
    b.push_str(&chat_html(
        conv,
        &sess.csrf,
        &repo,
        &pairs,
        older,
        live,
        cut_off.as_deref(),
        &tools,
    ));
    if !open.is_empty() {
        let last_ai = msgs
            .iter()
            .rev()
            .find(|m| m.get::<String, _>("role") == "ai")
            .map(|m| m.get::<String, _>("body"))
            .unwrap_or_default();
        let mut opts = String::new();
        for t in &open {
            let id: i64 = t.get("id");
            let r: String = t.get("external_ref");
            let title: String = t.get("title");
            let state: String = t.get("state");
            opts.push_str(&format!(
                "<option value=\"{id}\">#{} {} ({})</option>",
                esc(&r),
                esc(&title.chars().take(70).collect::<String>()),
                esc(&state.replace('_', " "))
            ));
        }
        // Where the tickets this person made stand, live: a ticket that was just made reads "being triaged" and turns
        // into the questions and the box to answer them the moment the agent asks, without a reload. Without it the
        // page said nothing after "Created issue", and the person never learned that the agent was waiting.
        let me = who(sess);
        for t in open
            .iter()
            .filter(|t| t.get::<Option<String>, _>("reporter_ref").as_deref() == Some(me.as_str()))
            .take(3)
        {
            let id: i64 = t.get("id");
            let r: String = t.get("external_ref");
            let title: String = t.get("title");
            let state: String = t.get("state");
            b.push_str(&format!(
                "<div class=\"card\" style=\"margin-top:1rem\"><h2>Your ticket #{} {}</h2><div data-live=\"/fragments/ticket/{id}?part=brief\" data-every=\"4000\" data-keep>{}</div></div>",
                esc(&r),
                esc(&title.chars().take(80).collect::<String>()),
                brief_part(st, id, &state, &sess.csrf).await
            ));
        }
        // Closed until opened: the message is filled in with the latest answer, which right after "Create the issue"
        // is the draft itself, and an open form with that text looked like the next step.
        b.push_str(&format!(
            "<details class=\"card\" style=\"margin-top:1rem\"><summary><strong>Tell the agent working on a ticket</strong></summary><p class=\"hint\">Sends this message to the agent as a team message: the next run on the ticket reads it. A ticket that is waiting for an answer takes it as the answer. Tick the box to stop the run that is going on now and start it again with the message.</p><form method=\"post\" action=\"/ask/{conv}/tell\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><div class=\"field\"><label for=\"tk\">Ticket</label><select id=\"tk\" name=\"ticket\">{opts}</select></div><div class=\"field\"><label for=\"tm\">Message (the latest answer is filled in; edit it)</label><textarea id=\"tm\" name=\"body\" rows=\"6\" maxlength=\"10000\" required>{}</textarea></div><div class=\"field\"><label><input type=\"checkbox\" name=\"restart\" value=\"1\"> Stop the run now and restart it with this message</label></div><button class=\"btn\" data-confirm=\"Send this to the agent?\">{} Send to the agent</button></form></details>",
            sess.csrf,
            esc(&last_ai.chars().take(10_000).collect::<String>()),
            icon("chat")
        ));
    }
    if !msgs.is_empty() && draft.is_none() {
        b.push_str(&format!(
            "<div class=\"card\" style=\"margin-top:1rem\"><h2>Turn this into an issue</h2><p class=\"hint\">The AI writes a title, what is wanted, what the conversation found and acceptance criteria. You read and edit it before anything is created.</p><form method=\"post\" action=\"/ask/{conv}/draft\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><button class=\"btn\">{} Draft the issue</button></form></div>",
            sess.csrf,
            icon("plus")
        ));
    }
    if let Some((title, body)) = draft {
        b.push_str(&format!(
            "<div class=\"card\" style=\"margin-top:1rem\"><h2>Draft issue in {}</h2><form method=\"post\" action=\"/ask/{conv}/issue\"><input type=\"hidden\" name=\"csrf\" value=\"{}\"><div class=\"field\"><label for=\"it\">Title</label><input id=\"it\" type=\"text\" name=\"title\" maxlength=\"200\" required value=\"{}\"></div><div class=\"field\"><label for=\"ib\">Description</label><textarea id=\"ib\" name=\"body\" rows=\"16\" maxlength=\"20000\">{}</textarea></div><button class=\"btn primary\" data-confirm=\"Create this issue? It is triaged as soon as it is created.\">{} Create the issue</button></form></div>",
            esc(&repo),
            sess.csrf,
            esc(&title),
            esc(&body),
            icon("plus")
        ));
    }
    render(st, &sess.csrf, "ask", "Ask the AI", &b)
        .await
        .into_response()
}

#[derive(Deserialize)]
pub struct NewIn {
    csrf: String,
    repo: i64,
    /// A first question, so a conversation starts with the asking.
    #[serde(default)]
    text: String,
}

pub async fn new(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(f): Form<NewIn>,
) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    match st.orch.conv_start(f.repo, &who(&sess)).await {
        Ok(id) => {
            // The answer is written while the conversation page loads and streams into it. If it cannot start
            // (a question that is too long, say) the person lands in an empty conversation and can ask again.
            if !f.text.trim().is_empty() {
                if let Err(e) = st.orch.conv_begin(id, &who(&sess), Some(&f.text)).await {
                    eprintln!("ask: the first question did not start: {e}");
                }
            }
            redirect(&format!("/ask?c={id}"))
        }
        Err(_) => redirect("/ask"),
    }
}

#[derive(Deserialize)]
pub struct SayIn {
    csrf: String,
    #[serde(default)]
    text: String,
}

pub async fn say(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(conv): Path<i64>,
    Form(f): Form<SayIn>,
) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    if wants_json(&headers) {
        return match st.orch.conv_begin(conv, &who(&sess), Some(&f.text)).await {
            Ok(_) => json_reply(StatusCode::ACCEPTED, json!({"ok": true})),
            Err(e) => json_failure(&e),
        };
    }
    match st.orch.conv_say(conv, &who(&sess), &f.text).await {
        Ok(_) => redirect(&format!("/ask?c={conv}")),
        Err(e) => {
            eprintln!("ask: {e}");
            let msg = match e {
                tasklane_orchestrator::Error::Fatal(m) => m,
                _ => "The AI could not answer right now. Try again in a moment.".to_string(),
            };
            conversation(&st, &sess, conv, &msg, None).await
        }
    }
}

/// Whether the request comes from the page's script, which wants JSON back and not a page. Cost: O(1).
fn wants_json(h: &HeaderMap) -> bool {
    h.get("x-requested-with").and_then(|v| v.to_str().ok()) == Some("fetch")
}

/// Cost: O(size of the value).
fn json_reply(status: StatusCode, v: Value) -> Response {
    (status, [(CONTENT_TYPE, "application/json")], v.to_string()).into_response()
}

/// What a script is told when an answer could not be started. Only the core's own sentences are passed on.
/// Cost: O(size of the message).
fn json_failure(e: &tasklane_orchestrator::Error) -> Response {
    match e {
        tasklane_orchestrator::Error::Fatal(m) => {
            json_reply(StatusCode::UNPROCESSABLE_ENTITY, json!({"error": m}))
        }
        other => {
            eprintln!("ask: {other}");
            json_reply(
                StatusCode::BAD_GATEWAY,
                json!({"error": "The AI could not answer right now. Try again in a moment."}),
            )
        }
    }
}

/// Cost: O(size of the piece).
fn frame_json(f: &Frame) -> Value {
    match f {
        Frame::Start => json!({"k": "start"}),
        Frame::Text(t) => json!({"k": "text", "t": t}),
        Frame::Tool { name, text } => json!({"k": "tool", "n": name, "t": text}),
    }
}

/// Cost: O(size of the answer).
fn end_json(e: &End) -> Value {
    match e {
        End::Done(answer) => json!({"k": "done", "answer": answer}),
        End::Failed(message) => json!({"k": "failed", "message": message}),
        End::Stopped => json!({"k": "stopped"}),
    }
}

#[derive(Deserialize)]
pub struct StreamQ {
    from: Option<usize>,
}

/// The answer being written, as server-sent events: an `f` event holds the pieces since the last one (a JSON
/// array) and an `end` event closes the stream. Each event's id is the index of the next piece, so a browser that
/// reconnects (it does, by itself, with `Last-Event-ID`) resumes where it stopped. Nothing is written while the
/// answer is idle, except a comment every 15 seconds that keeps proxies from closing the line.
/// Cost: O(new pieces) per wake; the connection keeps an index and a receiver, O(1) memory, and a late joiner
/// replays the pieces once.
pub async fn stream(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(conv): Path<i64>,
    Query(q): Query<StreamQ>,
) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Ok(watched) = st.orch.conv_watch(conv, &who(&sess)).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let from = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok())
        .or(q.from)
        .unwrap_or(0);
    let keep = KeepAlive::new()
        .interval(Duration::from_secs(15))
        .text("ping");
    let mut res = match watched {
        None => {
            // nothing is being written (it finished a while ago, or the server restarted): the page reloads
            let gone = Event::default()
                .event("end")
                .data(json!({"k": "gone"}).to_string());
            Sse::new(stream::once(async move { Ok::<Event, Infallible>(gone) }))
                .keep_alive(keep)
                .into_response()
        }
        Some(inflight) => {
            let rx = inflight.subscribe(); // before the first look, so no change is missed
            let state = (inflight, rx, from, None::<End>, false);
            let events = stream::unfold(
                state,
                |(inflight, mut rx, mut at, pending, over)| async move {
                    if over {
                        return None;
                    }
                    if let Some(end) = pending {
                        let ev = Event::default()
                            .id(at.to_string())
                            .event("end")
                            .data(end_json(&end).to_string());
                        return Some((Ok::<Event, Infallible>(ev), (inflight, rx, at, None, true)));
                    }
                    loop {
                        let (frames, end) = inflight.read_from(at);
                        if !frames.is_empty() {
                            at += frames.len();
                            let data =
                                Value::Array(frames.iter().map(frame_json).collect()).to_string();
                            let ev = Event::default().id(at.to_string()).event("f").data(data);
                            return Some((Ok(ev), (inflight, rx, at, end, false)));
                        }
                        if let Some(end) = end {
                            let ev = Event::default()
                                .id(at.to_string())
                                .event("end")
                                .data(end_json(&end).to_string());
                            return Some((Ok(ev), (inflight, rx, at, None, true)));
                        }
                        if rx.changed().await.is_err() {
                            return None;
                        }
                    }
                },
            );
            Sse::new(events).keep_alive(keep).into_response()
        }
    };
    res.headers_mut()
        .insert("x-accel-buffering", "no".parse().expect("a header value"));
    res
}

/// Stop the answer being written. Cost: O(1).
pub async fn stop(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(conv): Path<i64>,
    Form(f): Form<Csrf>,
) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    let stopped = st.orch.conv_stop(conv, &who(&sess)).await.unwrap_or(false);
    if wants_json(&headers) {
        return json_reply(StatusCode::OK, json!({"stopped": stopped}));
    }
    redirect(&format!("/ask?c={conv}"))
}

/// Ask again the last question, when its answer never came. Cost: as `conv_begin`; a page without scripts also
/// waits for the end of the answer.
pub async fn retry(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(conv): Path<i64>,
    Form(f): Form<Csrf>,
) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    match st.orch.conv_begin(conv, &who(&sess), None).await {
        Ok(_) if wants_json(&headers) => json_reply(StatusCode::ACCEPTED, json!({"ok": true})),
        Ok(inflight) => {
            // a page without scripts waits for the answer, as it does when asking
            inflight.wait_end().await;
            redirect(&format!("/ask?c={conv}"))
        }
        Err(e) if wants_json(&headers) => json_failure(&e),
        Err(e) => {
            eprintln!("ask: {e}");
            let msg = match e {
                tasklane_orchestrator::Error::Fatal(m) => m,
                _ => "The AI could not answer right now. Try again in a moment.".to_string(),
            };
            conversation(&st, &sess, conv, &msg, None).await
        }
    }
}

#[derive(Deserialize)]
pub struct Csrf {
    csrf: String,
}

pub async fn draft(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(conv): Path<i64>,
    Form(f): Form<Csrf>,
) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    match st.orch.conv_draft(conv, &who(&sess)).await {
        Ok(d) => conversation(&st, &sess, conv, "", Some(d)).await,
        Err(e) => {
            eprintln!("ask: draft: {e}");
            conversation(
                &st,
                &sess,
                conv,
                "The draft could not be written right now. Try again in a moment.",
                None,
            )
            .await
        }
    }
}

#[derive(Deserialize)]
pub struct IssueIn {
    csrf: String,
    title: String,
    #[serde(default)]
    body: String,
}

pub async fn issue(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(conv): Path<i64>,
    Form(f): Form<IssueIn>,
) -> Response {
    let sess = match guard(&st, &headers).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if !csrf_ok(&st, &headers, &f.csrf).await {
        return forbidden();
    }
    let me = who(&sess);
    let repo: Option<String> = sqlx::query_scalar(
        "SELECT s.external_id FROM conversations c JOIN services s ON s.id = c.service_id
         WHERE c.id = $1 AND c.owner = $2 AND NOT s.archived",
    )
    .bind(conv)
    .bind(&me)
    .fetch_optional(st.orch.pool())
    .await
    .ok()
    .flatten();
    let Some(repo) = repo else {
        return (StatusCode::NOT_FOUND, "unknown conversation").into_response();
    };
    let via = format!("the console, after a conversation with the AI, by {me}");
    match create_ticket(
        &st.orch,
        &repo,
        &me,
        &f.title,
        &f.body,
        &via,
        st.user_daily_limit,
    )
    .await
    {
        Ok(Created::New(r)) => {
            let n = format!(
                "Created issue #{r} in {repo}. It is being triaged. Its status is just below and updates by itself: if the agent has questions they appear there, and an owner gets a message on Telegram."
            );
            conversation(&st, &sess, conv, &n, None).await
        }
        Ok(Created::Duplicate(r)) => {
            conversation(
                &st,
                &sess,
                conv,
                &format!("You already created this: #{r}."),
                None,
            )
            .await
        }
        Err(e) => {
            let msg = match e {
                CreateError::BadTitle => "The title needs 1 to 200 characters.",
                CreateError::BodyTooLong => "The description is too long.",
                CreateError::ReadOnlyService => {
                    "This repository is only being watched, so it takes no new issues."
                }
                _ => "The issue could not be created right now.",
            };
            conversation(&st, &sess, conv, msg, None).await
        }
    }
}

#[derive(Deserialize)]
pub struct TellIn {
    csrf: String,
    ticket: i64,
    #[serde(default)]
    body: String,
    #[serde(default)]
    restart: Option<String>,
}

pub async fn tell(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(conv): Path<i64>,
    Form(f): Form<TellIn>,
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
    let restart = f.restart.as_deref() == Some("1");
    let notice = match st
        .orch
        .conv_tell(conv, &who(&sess), f.ticket, &f.body, restart)
        .await
    {
        Ok(Told::Answered) => {
            "Sent as the answer to the agent's questions, and put on the issue. It plans again now."
                .to_string()
        }
        Ok(Told::Restarted) => {
            "Sent. The run that was going on was stopped and starts again with your message."
                .to_string()
        }
        Ok(Told::Queued) if restart => {
            "Sent. No run was going on, so the next run reads it.".to_string()
        }
        Ok(Told::Queued) => "Sent. The next run on the ticket reads it.".to_string(),
        Err(tasklane_orchestrator::Error::Fatal(m)) => m,
        Err(_) => "The message could not be sent right now.".to_string(),
    };
    conversation(&st, &sess, conv, &notice, None).await
}
