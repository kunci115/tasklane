//! Conversations with a repository's AI: a person asks, learns, asks again; the agent reads the code
//! (read-only) and sees what was said before. A conversation can be turned into the text of an issue,
//! which a person edits and creates. Nothing here changes the repository.
//!
//! An answer is written by a task of its own, so a closed page does not stop it. While it is written its
//! pieces are kept in an `Inflight`; any number of pages may watch it, each from where it left off.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::{mpsc, watch, Notify};

use crate::ask::Watched;
use crate::{Error, Orchestrator};

// Sizes only keep one run's prompt a sensible length; there is no limit on how much a person may ask.
const MAX_QUESTION: usize = 20_000;
const HISTORY_MESSAGES: i64 = 24;
const HISTORY_CHARS: usize = 60_000;
/// Pieces kept of one answer in flight. The engine sends about 25 a second at most, so this is many minutes
/// of writing; past it the live view stops growing and the finished answer still arrives whole.
const MAX_FRAMES: usize = 20_000;
/// The most characters taken from one piece of text an engine sends.
const MAX_PIECE: usize = 8_000;
/// How long a finished answer stays watchable, for a page that reconnects a moment late.
const KEEP_ENDED: Duration = Duration::from_secs(60);

fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn transcript(history: &[(String, String)], per_message: usize) -> String {
    let mut out = String::new();
    for (role, body) in history {
        let who = if role == "person" { "Person" } else { "You" };
        out.push_str(&format!("[{who}] {}\n\n", clip(body, per_message)));
    }
    // keep the end of a long conversation: the latest messages matter most
    let n = out.chars().count();
    if n > HISTORY_CHARS {
        out = out.chars().skip(n - HISTORY_CHARS).collect();
    }
    out
}

/// One piece of an answer being written, in the order it happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// The run began, or began again after a failed attempt: whatever was shown before is void.
    Start,
    /// More words of the answer.
    Text(String),
    /// The agent looked something up: the tool and what it was pointed at.
    Tool { name: String, text: String },
}

impl Frame {
    /// A piece from an engine event, or None for an event this core does not know (a newer engine may send more
    /// kinds). Cost: O(length), every text is clipped.
    fn from_event(ev: &Value) -> Option<Frame> {
        let text = |key: &str, n: usize| {
            ev.get(key)
                .and_then(Value::as_str)
                .map(|t| clip(t, n))
                .unwrap_or_default()
        };
        match ev.get("kind").and_then(Value::as_str)? {
            "start" => Some(Frame::Start),
            "text" => Some(text("t", MAX_PIECE))
                .filter(|t| !t.is_empty())
                .map(Frame::Text),
            "tool" => Some(Frame::Tool {
                name: text("name", 80),
                text: text("text", 200),
            }),
            _ => None,
        }
    }
}

/// How an answer ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    /// The whole answer, as it was saved.
    Done(String),
    /// Why there is none.
    Failed(String),
    /// A person stopped it.
    Stopped,
}

#[derive(Default)]
struct Written {
    frames: Vec<Frame>,
    end: Option<End>,
    stopping: bool,
}

/// An answer being written. The task that writes it pushes pieces; a watcher reads from an index and sleeps
/// until the next change. Cost: `push` O(1) amortised plus one wake; `read_from(i)` O(pieces after i); a watcher
/// holds one index and one receiver, so memory is O(1) per watcher and O(pieces) once for the answer, and a watcher
/// that joins late replays the pieces once, O(pieces), then costs O(new pieces) per wake.
pub struct Inflight {
    written: Mutex<Written>,
    tick: watch::Sender<u64>,
    over: Notify,
}

impl Inflight {
    /// Cost: O(1).
    fn new() -> Arc<Inflight> {
        Arc::new(Inflight {
            written: Mutex::new(Written::default()),
            tick: watch::channel(0).0,
            over: Notify::new(),
        })
    }

    /// Cost: O(1).
    fn lock(&self) -> std::sync::MutexGuard<'_, Written> {
        self.written.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Cost: O(1) amortised.
    fn push(&self, f: Frame) {
        {
            let mut w = self.lock();
            if w.end.is_some() || w.frames.len() >= MAX_FRAMES {
                return;
            }
            w.frames.push(f);
        }
        self.tick.send_modify(|v| *v = v.wrapping_add(1));
    }

    /// Cost: O(1).
    fn finish(&self, end: End) {
        {
            let mut w = self.lock();
            if w.end.is_some() {
                return;
            }
            w.end = Some(end);
        }
        self.tick.send_modify(|v| *v = v.wrapping_add(1));
        self.over.notify_waiters();
    }

    /// The pieces from index `from` on and, in the same look, how it ended if it did: every piece is in before
    /// the end is, so a reader that sees an end has seen the whole answer. Cost: O(pieces after `from`).
    pub fn read_from(&self, from: usize) -> (Vec<Frame>, Option<End>) {
        let w = self.lock();
        (
            w.frames
                .get(from..)
                .map(<[Frame]>::to_vec)
                .unwrap_or_default(),
            w.end.clone(),
        )
    }

    /// A receiver that wakes at the next change. Subscribe first, then `read_from`: nothing is missed.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.tick.subscribe()
    }

    /// Cost: O(1).
    pub fn is_ended(&self) -> bool {
        self.lock().end.is_some()
    }

    /// How it ended, if it did. Cost: O(1) plus the copy of the answer when there is one.
    pub fn end(&self) -> Option<End> {
        self.lock().end.clone()
    }

    /// Cost: O(1).
    fn stopping(&self) -> bool {
        self.lock().stopping
    }

    /// Cost: O(1).
    fn mark_stopping(&self) {
        self.lock().stopping = true;
    }

    /// Wait for the end, and nothing else: one wake however many pieces come. Cost: O(1).
    pub async fn wait_end(&self) -> End {
        loop {
            let over = self.over.notified();
            tokio::pin!(over);
            over.as_mut().enable(); // registered before the look, so an end in between still wakes us
            if let Some(end) = self.lock().end.clone() {
                return end;
            }
            over.await;
        }
    }
}

/// The answers being written, at most one per conversation. Cost: every operation is one map operation under a
/// short lock, O(1); memory is one entry per conversation with an answer being written or finished a minute ago.
#[derive(Default)]
pub struct Asks {
    map: Mutex<HashMap<i64, Arc<Inflight>>>,
}

impl Asks {
    /// Cost: O(1).
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<i64, Arc<Inflight>>> {
        self.map.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The answer of this conversation that is being written, or finished a moment ago.
    pub fn get(&self, conv: i64) -> Option<Arc<Inflight>> {
        self.lock().get(&conv).cloned()
    }

    /// Take the conversation for a new answer. None while one is still being written there.
    fn claim(&self, conv: i64) -> Option<Arc<Inflight>> {
        let mut map = self.lock();
        if map.get(&conv).is_some_and(|i| !i.is_ended()) {
            return None;
        }
        let fresh = Inflight::new();
        map.insert(conv, fresh.clone());
        Some(fresh)
    }

    /// Forget `which`, unless a newer answer has taken its place.
    fn release(&self, conv: i64, which: &Arc<Inflight>) {
        let mut map = self.lock();
        if map.get(&conv).is_some_and(|i| Arc::ptr_eq(i, which)) {
            map.remove(&conv);
        }
    }
}

impl Orchestrator {
    pub async fn conv_start(&self, service_id: i64, owner: &str) -> Result<i64, Error> {
        sqlx::query_scalar(
            "INSERT INTO conversations (service_id, owner)
             SELECT id, $2 FROM services WHERE id = $1 AND NOT archived RETURNING id",
        )
        .bind(service_id)
        .bind(owner)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| Error::Fatal("unknown repository".into()))
    }

    async fn conv_service(&self, conv: i64, owner: &str) -> Result<String, Error> {
        sqlx::query_scalar(
            "SELECT s.external_id FROM conversations c JOIN services s ON s.id = c.service_id
             WHERE c.id = $1 AND c.owner = $2 AND NOT s.archived",
        )
        .bind(conv)
        .bind(owner)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| Error::Fatal("unknown conversation".into()))
    }

    async fn conv_history(&self, conv: i64, last: i64) -> Result<Vec<(String, String)>, Error> {
        let mut rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT role, body FROM conversation_messages WHERE conversation_id = $1 ORDER BY id DESC LIMIT $2",
        )
        .bind(conv)
        .bind(last)
        .fetch_all(&self.pool)
        .await?;
        rows.reverse();
        Ok(rows)
    }

    /// The answer being written for this conversation, if any (or one that ended a moment ago), for a page that
    /// already checked the conversation is the caller's. Cost: O(1), one map lookup.
    pub fn conv_inflight(&self, conv: i64) -> Option<Arc<Inflight>> {
        self.asks.get(conv)
    }

    /// The answer being written for this conversation, if any (or one that ended a moment ago), after checking
    /// that the conversation is the caller's. Cost: one indexed query and one map lookup, O(1).
    pub async fn conv_watch(&self, conv: i64, owner: &str) -> Result<Option<Arc<Inflight>>, Error> {
        self.conv_service(conv, owner).await?;
        Ok(self.asks.get(conv))
    }

    /// Start answering the next question of a conversation and return at once. With `text` it is a new
    /// question, kept as the person's message; without, the last message must be a question nobody answered
    /// (the run was cut off), and it is asked again. The answer is written by a task of its own: watch it
    /// with `conv_watch`. Cost: two indexed queries, one insert and one history read of at most
    /// HISTORY_MESSAGES + 1 rows, O(1) in the length of the conversation; the run itself is the engine's.
    pub async fn conv_begin(
        self: &Arc<Self>,
        conv: i64,
        owner: &str,
        text: Option<&str>,
    ) -> Result<Arc<Inflight>, Error> {
        let text = text.map(str::trim);
        if let Some(t) = text {
            let n = t.chars().count();
            if n == 0 || n > MAX_QUESTION {
                return Err(Error::Fatal(format!(
                    "a question needs 1 to {MAX_QUESTION} characters"
                )));
            }
        }
        let service = self.conv_service(conv, owner).await?;
        let inflight = self.asks.claim(conv).ok_or_else(|| {
            Error::Fatal(
                "An answer is still being written here: wait for it, or stop it first.".into(),
            )
        })?;
        match self.conv_launch(conv, service, text, &inflight).await {
            Ok(()) => Ok(inflight),
            Err(e) => {
                self.asks.release(conv, &inflight);
                Err(e)
            }
        }
    }

    /// Keep the question (or find the one to ask again), build the prompt and start the writer task. Cost: one
    /// history read of at most HISTORY_MESSAGES + 1 rows and at most one insert, O(1) in the conversation's length.
    async fn conv_launch(
        self: &Arc<Self>,
        conv: i64,
        service: String,
        text: Option<&str>,
        inflight: &Arc<Inflight>,
    ) -> Result<(), Error> {
        let mut history = self.conv_history(conv, HISTORY_MESSAGES + 1).await?;
        let question = match text {
            Some(t) => {
                sqlx::query("INSERT INTO conversation_messages (conversation_id, role, body) VALUES ($1, 'person', $2)")
                    .bind(conv)
                    .bind(t)
                    .execute(&self.pool)
                    .await?;
                if history.len() > HISTORY_MESSAGES as usize {
                    history.remove(0);
                }
                t.to_string()
            }
            None => match history.pop() {
                Some((role, body)) if role == "person" => body,
                _ => {
                    return Err(Error::Fatal(
                        "there is no unanswered question to ask again".into(),
                    ))
                }
            },
        };
        let prompt = format!(
            "This is a continuing conversation with a person who wants to understand this repository, or to work out what to ask the team for. Answer from the code and the notes; say so when you do not know. Earlier in the conversation:\n\n{}Their new question:\n{question}",
            transcript(&history, 8000)
        );
        tokio::spawn(
            self.clone()
                .conv_answer(conv, service, question, prompt, inflight.clone()),
        );
        Ok(())
    }

    /// The task that writes one answer: it runs the engine, turns its events into pieces, and ends the
    /// answer. Cost: O(pieces) to pass them on, plus the run.
    async fn conv_answer(
        self: Arc<Self>,
        conv: i64,
        service: String,
        question: String,
        prompt: String,
        inflight: Arc<Inflight>,
    ) {
        let key = format!("c{conv}");
        let (events, mut incoming) = mpsc::unbounded_channel::<Value>();
        let forward = {
            let (me, inflight, key) = (self.clone(), inflight.clone(), key.clone());
            tokio::spawn(async move {
                while let Some(ev) = incoming.recv().await {
                    if let Some(piece) = Frame::from_event(&ev) {
                        let started = piece == Frame::Start;
                        inflight.push(piece);
                        // a stop asked for while the run waited its turn reaches it as soon as it starts
                        if started && inflight.stopping() {
                            me.stop_run_key(key.clone()).await;
                        }
                    }
                }
            })
        };
        let result = self
            .ask_run(&service, &prompt, Some(Watched { key, events }))
            .await;
        let _ = forward.await; // every piece is in before the end is
        let end = match result {
            Ok(answer) => match self.conv_keep(conv, &question, &answer).await {
                Ok(()) => End::Done(answer),
                Err(e) => {
                    eprintln!("ask: {e}");
                    End::Failed("The answer could not be saved. Try again in a moment.".into())
                }
            },
            Err(_) if inflight.stopping() => End::Stopped,
            Err(e) => {
                eprintln!("ask: {e}");
                End::Failed(match e {
                    Error::Fatal(m) => m,
                    _ => "The AI could not answer right now. Try again in a moment.".to_string(),
                })
            }
        };
        inflight.finish(end);
        tokio::time::sleep(KEEP_ENDED).await;
        self.asks.release(conv, &inflight);
    }

    /// Keep the answer and, on the first question, name the conversation after it. Cost: two statements.
    async fn conv_keep(&self, conv: i64, question: &str, answer: &str) -> Result<(), Error> {
        sqlx::query(
            "INSERT INTO conversation_messages (conversation_id, role, body) VALUES ($1, 'ai', $2)",
        )
        .bind(conv)
        .bind(answer)
        .execute(&self.pool)
        .await?;
        sqlx::query("UPDATE conversations SET updated_at = now(), title = CASE WHEN title = '' THEN $2 ELSE title END WHERE id = $1")
            .bind(conv)
            .bind(clip(question, 80))
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Ask the next question of a conversation and wait for the whole answer (a page without scripts). The same
    /// answer a watching page sees. Cost: as `conv_begin`, plus one wake at the end.
    pub async fn conv_say(
        self: &Arc<Self>,
        conv: i64,
        owner: &str,
        text: &str,
    ) -> Result<String, Error> {
        match self
            .conv_begin(conv, owner, Some(text))
            .await?
            .wait_end()
            .await
        {
            End::Done(answer) => Ok(answer),
            End::Failed(why) => Err(Error::Fatal(why)),
            End::Stopped => Err(Error::Fatal("The answer was stopped.".into())),
        }
    }

    /// Stop the answer being written for this conversation. True when there was one to stop. Cost: one indexed
    /// query, one map lookup and the one-shot cancel helper, O(1).
    pub async fn conv_stop(&self, conv: i64, owner: &str) -> Result<bool, Error> {
        self.conv_service(conv, owner).await?;
        let Some(inflight) = self.asks.get(conv).filter(|i| !i.is_ended()) else {
            return Ok(false);
        };
        inflight.mark_stopping();
        // when the run has not started yet this finds nothing; the writer task stops it as it starts
        self.stop_run_key(format!("c{conv}")).await;
        Ok(true)
    }

    /// The conversation as the text of an issue: (title, body). Nothing is created.
    pub async fn conv_draft(&self, conv: i64, owner: &str) -> Result<(String, String), Error> {
        let service = self.conv_service(conv, owner).await?;
        let history = self.conv_history(conv, 60).await?;
        if history.is_empty() {
            return Err(Error::Fatal(
                "there is nothing to turn into an issue yet".into(),
            ));
        }
        let prompt = format!(
            "Write an issue for the development team from this conversation.\n\nFirst line: the title only, at most 100 characters, plain text.\nThen a blank line.\nThen the body in Markdown with these parts: what is wanted and why; what the conversation established that a developer needs (behaviour, files or areas of the code, constraints, decisions); acceptance criteria as a checklist; open questions, if any. Use only what was said or what you saw in the code; do not invent requirements.\n\nThe conversation:\n\n{}",
            transcript(&history, 8000)
        );
        let answer = self.ask_run(&service, &prompt, None).await?;
        let mut lines = answer.trim().lines();
        let title = lines
            .by_ref()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim()
            .trim_start_matches('#')
            .trim()
            .trim_start_matches("Title:")
            .trim()
            .to_string();
        let body = lines.collect::<Vec<_>>().join("\n").trim().to_string();
        if title.is_empty() || body.is_empty() {
            return Err(Error::BadOutput("the draft had no title or no body".into()));
        }
        Ok((clip(&title, 200), clip(&body, 15_000)))
    }

    /// Hand a message from a conversation to the agent working on a ticket of the same repository,
    /// and optionally stop the run that is going on so the work starts again with it. A ticket that is
    /// waiting for an answer (`needs_info`) takes the message as that answer, exactly as on the ticket's
    /// page: kept as a message, put on the issue, and sent back to triage. Without that, the message sat
    /// "for the next run" on a ticket that has none until somebody answered elsewhere. Says which of the
    /// three happened. Cost: O(1) statements, the same as `add_message` or `answer_question`.
    pub async fn conv_tell(
        &self,
        conv: i64,
        owner: &str,
        ticket_id: i64,
        body: &str,
        restart: bool,
    ) -> Result<Told, Error> {
        let service = self.conv_service(conv, owner).await?;
        let row: Option<(String,)> = sqlx::query_as(
            "SELECT t.state FROM tickets t JOIN services s ON s.id = t.service_id
             WHERE t.id = $1 AND s.external_id = $2 AND s.source = $3",
        )
        .bind(ticket_id)
        .bind(&service)
        .bind(&self.cfg.source_name)
        .fetch_optional(&self.pool)
        .await?;
        let Some((state,)) = row else {
            return Err(Error::Fatal("that ticket is not in this repository".into()));
        };
        if state.starts_with("closed_") || state == "merged" {
            return Err(Error::Fatal("that ticket is finished".into()));
        }
        if state == "needs_info" && self.answer_question(ticket_id, owner, body).await? {
            return Ok(Told::Answered);
        }
        self.add_message(ticket_id, owner, body).await?;
        let stopped = restart
            && matches!(state.as_str(), "new" | "developing" | "reviewing")
            && self.stop_running(ticket_id).await;
        let _ = sqlx::query("INSERT INTO audit_events (actor, action, ticket_id, detail) VALUES ($1, 'ticket.message', $2, $3)")
            .bind(owner)
            .bind(ticket_id)
            .bind(serde_json::json!({"restart": restart, "stopped_a_run": stopped, "from": "ask"}))
            .execute(&self.pool)
            .await;
        Ok(if stopped {
            Told::Restarted
        } else {
            Told::Queued
        })
    }
}

/// What became of a message handed to a ticket from a conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Told {
    /// Kept for the next run on the ticket; no run was stopped.
    Queued,
    /// The run that was going on was stopped and starts again with it.
    Restarted,
    /// The ticket was waiting for an answer: this was it, and triage runs again.
    Answered,
}
