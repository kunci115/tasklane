//! The chat bridge: people in registered groups can ask questions and start
//! tasks; people with an approver role can approve or reject with buttons.
//!
//! * Being in a group is enough to ask a question or start a task (the ticket
//!   still goes through triage and approval like any other).
//! * Approving needs a registered principal; typed text never approves.
//! * Unregistered groups get one hint with their id and nothing else.
//! * Each group has a daily cap on questions.
//! * A private chat with the bot is the person's own inbox: an owner or a team approver gets every approval
//!   request there, for every repository, and presses the buttons there. Nothing else is done in a private chat,
//!   and someone who is not registered is told their Telegram id, which is what the People page needs.
//! * The answer is shown where the question was: pressing a button edits that message (the buttons go away) instead
//!   of sending a new one, and the person who approved is written to once more when the work ends (merged, or
//!   stopped and in need of a person). That is two messages per request, however many steps the work takes.
//!   docs/design/10-quiet-notifications.md.
//! * An owner is told when the agent asks a question about a ticket made in the console (the Ask page): such a ticket
//!   has no chat group and no GitHub author to tell. One message for each round of questions, with the link.
//! * An owner is also sent the numbers of the week that has ended, on Monday morning, and gets the last weeks when
//!   they write `/report`: one message a week, and none for a week without work. docs/design/11-weekly-outcomes.md.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use sqlx::Row;
use tasklane_orchestrator::approval::{decide, ApprovalError, Decision, Principal};
use tasklane_orchestrator::host::PluginClient;
use tasklane_orchestrator::Orchestrator;
use tokio::sync::watch;

use crate::outcomes;
use crate::tickets::{create_ticket, CreateError, Created};

mod card;

use card::{request, Msg};

pub struct ChatBridge {
    pub orch: Arc<Orchestrator>,
    pub chat: PluginClient,
    pub channel: String,
    pub user_daily_limit: i64,
    /// Where the console is reachable by the people in the chat (`TASKLANE_PUBLIC_URL`); without it a request has no link.
    pub public_url: Option<String>,
}

const SHORT: Duration = Duration::from_secs(30);
const MAX_ANSWER_CHARS: usize = 3500;
/// Requests re-sent when an approver writes to the bot.
const RESEND: i64 = 5;
/// Ended tickets told about in one round.
const ENDED: i64 = 50;
/// Weeks `/report` shows, this one included.
const REPORT_WEEKS: i32 = 4;
/// Seconds into the week (Monday 00:00 UTC) after which the week that ended is sent: 01:00 UTC, 08:00 in Jakarta.
const WEEKLY_AFTER_SECS: f64 = 3600.0;
/// A weekly message that reached nobody is tried again after this long, not at every round.
const WEEKLY_RETRY_SECS: f64 = 600.0;
/// The same for the questions of a ticket made in the console.
const QUESTIONS_RETRY_SECS: f64 = 300.0;

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}...", s.chars().take(n).collect::<String>())
    }
}

fn field<'a>(ev: &'a Value, k: &str) -> &'a str {
    ev.get(k).and_then(Value::as_str).unwrap_or_default()
}

/// Whether `c` can be the id of a Telegram chat: digits only, no more than Telegram uses. A People row that is still a
/// `@username` is not, and nothing is sent to it. O(len).
fn chat_id(c: &str) -> bool {
    !c.is_empty() && c.len() <= 15 && c.bytes().all(|b| b.is_ascii_digit())
}

/// Whether an event is the command `/report`. O(1).
fn is_report(ev: &Value) -> bool {
    field(ev, "kind") == "command" && field(ev, "command").trim_start_matches('/') == "report"
}

/// What the weekly round does.
enum Weekly {
    Wait,
    Begin,
    Send,
}

/// What the weekly round does, from what the database says about now: the Monday of this week (a date), the seconds
/// since it began, the week last reported (None before the first round), the seconds since a send was last tried and
/// the hour of the week after which it sends. `Begin` only remembers this week: the first round reads no history, so a
/// deploy on a Wednesday does not send an old week. Pure, O(1).
fn weekly_step(
    this_week: &str,
    into_week: f64,
    sent: Option<&str>,
    since_try: f64,
    after: f64,
) -> Weekly {
    match sent {
        None => Weekly::Begin,
        Some(s) if s == this_week => Weekly::Wait,
        Some(_) if into_week < after || since_try < WEEKLY_RETRY_SECS => Weekly::Wait,
        Some(_) => Weekly::Send,
    }
}

/// What a request for approval is made of.
struct Req {
    service: String,
    ext: String,
    title: Option<String>,
    level: Option<i16>,
    reasons: Vec<String>,
    plan: Option<String>,
    mode: String,
    /// How the ticket was made (`mcp:<who>`, `alert:<source>`, `console:<who>`, `telegram:<id>`; none for a GitHub
    /// issue) and the app's platform when it came from a report: what `card` tells a person it came from.
    reporter: Option<String>,
    platform: Option<String>,
}

impl Req {
    /// From a ticket query that selected `external_id`, `external_ref`, `title`, `level`, `level_reasons`,
    /// `plan_text`, `mode`, `reporter_ref` and `reporter_platform`. Cost: O(number of reasons).
    fn of(r: &sqlx::postgres::PgRow) -> Req {
        let reasons: Value = r.get("level_reasons");
        Req {
            service: r.get("external_id"),
            ext: r.get("external_ref"),
            title: r.get("title"),
            level: r.get("level"),
            reasons: reasons
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            plan: r.get("plan_text"),
            mode: r.get("mode"),
            reporter: r.get("reporter_ref"),
            platform: r.get("reporter_platform"),
        }
    }
}

impl ChatBridge {
    /// A plain message. Cost: one send.
    async fn say(&self, group: &str, text: &str, buttons: Option<Value>) -> bool {
        self.say_msg(group, &Msg::plain(text), buttons).await
    }

    /// A message with the text every channel can show and, when there is one, the same in Telegram's HTML (the
    /// plug-in sends the HTML, and the text when Telegram will not parse it). Cost: one send.
    async fn say_msg(&self, group: &str, msg: &Msg, buttons: Option<Value>) -> bool {
        let mut p = json!({"group": group, "text": msg.text});
        if let Some(h) = &msg.html {
            p["html"] = json!(h);
        }
        if let Some(b) = buttons {
            p["buttons"] = b;
        }
        match self.chat.call("send", p, SHORT).await {
            Ok(_) => true,
            Err(e) => {
                eprintln!("chat: send to {group}: {e}");
                false
            }
        }
    }

    async fn group(&self, group: &str) -> Result<Option<(i64, String, i32)>, sqlx::Error> {
        let r = sqlx::query("SELECT g.id, s.external_id, g.daily_cap FROM chat_groups g JOIN services s ON s.id = g.service_id WHERE g.channel = $1 AND g.group_ref = $2 AND NOT s.archived")
            .bind(&self.channel)
            .bind(group)
            .fetch_optional(self.orch.pool())
            .await?;
        Ok(r.map(|r| (r.get(0), r.get(1), r.get(2))))
    }

    pub async fn handle_event(&self, ev: &Value) {
        let kind = field(ev, "kind");
        let group = field(ev, "group");
        // Telegram's id of a private chat is the person's own id: that chat is their inbox, not a group. Whatever
        // is written there is meant for the bot, so even a plain message is answered (in a group it is chatter).
        if !group.is_empty()
            && group == field(ev, "user")
            && matches!(kind, "command" | "message" | "button")
        {
            return self.private_chat(ev).await;
        }
        if group.is_empty() || !matches!(kind, "command" | "button" | "joined") {
            return; // plain messages are not for us
        }
        let known = match self.group(group).await {
            Ok(g) => g,
            Err(e) => return eprintln!("chat: {e}"),
        };
        let Some((_, service, cap)) = known else {
            return self.hint_unregistered(group).await;
        };
        match kind {
            "command" => {
                let cmd = field(ev, "command").trim_start_matches('/');
                let args = field(ev, "args").trim();
                match cmd {
                    "ask" => self.ask(group, &service, cap, ev, args).await,
                    "task" => self.task(group, &service, ev, args).await,
                    "help" | "start" => {
                        self.say(group, &format!("I work on {service}. /ask <question> answers from the code. /task <title> opens a ticket. Approvals come as buttons."), None).await;
                    }
                    _ => {}
                }
            }
            "button" => self.button(group, ev).await,
            _ => {}
        }
    }

    /// Whether this chat has not been hinted in the last hour; if so, now it has. Cost: one statement, O(1).
    async fn first_hint(&self, group: &str) -> bool {
        let first: Option<String> = sqlx::query_scalar(
            "INSERT INTO sync_state (key, value) VALUES ($1, 'x')
             ON CONFLICT (key) DO UPDATE SET updated_at = now() WHERE sync_state.updated_at < now() - interval '1 hour'
             RETURNING key",
        )
        .bind(format!("chat_hint:{}:{group}", self.channel))
        .fetch_optional(self.orch.pool())
        .await
        .unwrap_or(None);
        first.is_some()
    }

    /// The console page of a ticket, when the console's address is known.
    fn link(&self, id: i64) -> Option<String> {
        self.public_url
            .as_ref()
            .map(|u| format!("{u}/tickets/{id}"))
    }

    /// What a request for approval says, for a ticket. Cost: one statement.
    async fn row_of(&self, id: i64) -> Option<Req> {
        sqlx::query(
            "SELECT s.external_id, t.external_ref, t.title, t.level, t.level_reasons, t.plan_text, s.mode,
                    t.reporter_ref, t.reporter_platform
             FROM tickets t JOIN services s ON s.id = t.service_id WHERE t.id = $1",
        )
        .bind(id)
        .fetch_optional(self.orch.pool())
        .await
        .ok()
        .flatten()
        .map(|r| Req::of(&r))
    }

    /// The message that asks for approval of a ticket. It is made once and sent to every destination, so a ticket
    /// costs one reading of its plan however many chats it goes to. Cost: O(P), see `card::request`.
    fn request_msg(&self, id: i64, r: &Req) -> Msg {
        request(r, "🔔 Needs your approval", self.link(id).as_deref(), None)
    }

    /// Send one approval request, with its buttons, to a chat. True when it was delivered. Cost: one send.
    async fn send_request(&self, dest: &str, id: i64, hash: &str, msg: &Msg) -> bool {
        let p16 = &hash[..16.min(hash.len())];
        let buttons = json!([{"label": "✅ Approve", "data": format!("a:{id}:{p16}")}, {"label": "❌ Reject", "data": format!("r:{id}:{p16}")}]);
        self.say_msg(dest, msg, Some(buttons)).await
    }

    /// Show an answer where the question was: edit the message the button was on, so that its buttons go away and
    /// nothing new buzzes the phone. When the press carried no message, or the message cannot be edited, `fallback`
    /// is sent as a new message instead. Cost: one call, and one more when it falls back.
    async fn update(&self, group: &str, message_id: &str, edited: &Msg, fallback: &str) {
        if !message_id.is_empty() {
            let mut p = json!({"group": group, "message_id": message_id, "text": edited.text});
            if let Some(h) = &edited.html {
                p["html"] = json!(h);
            }
            match self.chat.call("edit", p, SHORT).await {
                Ok(_) => return,
                Err(e) => eprintln!("chat: edit {group}/{message_id}: {e}"),
            }
        }
        self.say(group, fallback, None).await;
    }

    /// A person writing to the bot in a private chat. A registered approver is told where they stand and shown what
    /// waits for them; anyone else is told their Telegram id, once an hour: it is what an administrator needs to put
    /// them on the People page. An owner who writes `/report` is sent the weekly numbers instead (`report`). A button
    /// is handled as anywhere (`button` lets only a registered person's own chat through). Cost: O(1), at most two
    /// statements (see `inbox_status` and `report`).
    async fn private_chat(&self, ev: &Value) {
        let user = field(ev, "user");
        match field(ev, "kind") {
            "button" => self.button(user, ev).await,
            "command" | "message" => {
                let role: Option<String> = sqlx::query_scalar(
                    "SELECT role FROM principals WHERE channel = $1 AND ref = $2",
                )
                .bind(&self.channel)
                .bind(user)
                .fetch_optional(self.orch.pool())
                .await
                .unwrap_or(None);
                match role.as_deref() {
                    Some("owner") if is_report(ev) => self.report(user).await,
                    Some(r @ ("owner" | "team_approver")) => self.inbox_status(user, r).await,
                    Some(_) => {
                        self.say(user, &format!("Your Telegram id is {user}. You are listed as a member, which cannot approve. An owner can change your role on the People page."), None).await;
                    }
                    None if self.first_hint(user).await => {
                        self.say(user, &format!("Your Telegram id is {user}. To approve tickets from here, an administrator adds it on the People page of the console, as an approver or an owner. Then approval requests arrive in this chat."), None).await;
                    }
                    None => {}
                }
            }
            _ => {}
        }
    }

    /// What a registered approver is told when they write to the bot: who they are, what comes to this chat, how many
    /// requests wait for them, and the newest of those again with their buttons (a request they scrolled past is one
    /// tap away). Cost: one statement for the requests (a window count gives the total), then at most `RESEND`
    /// sends: O(RESEND).
    async fn inbox_status(&self, user: &str, role: &str) {
        let pending = tasklane_orchestrator::steward::pending_sql();
        let rows = sqlx::query(&format!(
            "SELECT t.id, t.external_ref, t.title, t.level, t.level_reasons, t.plan_hash, t.plan_text, s.external_id, s.mode,
                    t.reporter_ref, t.reporter_platform,
                    count(*) OVER () AS total
             FROM tickets t JOIN services s ON s.id = t.service_id
             WHERE t.state = 'awaiting_approval' AND t.plan_hash IS NOT NULL AND NOT ({pending})
               AND ($1 = 'owner' OR t.level BETWEEN 1 AND 2)
             ORDER BY t.id DESC LIMIT {RESEND}"
        ))
        .bind(role)
        .fetch_all(self.orch.pool())
        .await
        .unwrap_or_default();
        let total: i64 = rows.first().map(|r| r.get("total")).unwrap_or(0);
        let waiting = match total {
            0 => "Nothing is waiting for you now.".to_string(),
            n if n > rows.len() as i64 => {
                format!(
                    "Waiting for you now: {n}. The {} newest follow.",
                    rows.len()
                )
            }
            n => format!("Waiting for you now: {n}."),
        };
        let more = if role == "owner" {
            " Send /report for the results by week."
        } else {
            ""
        };
        self.say(user, &format!("Your Telegram id is {user}. You are registered as {}. Approval requests for every repository arrive in this chat as buttons: press Approve or Reject. {waiting}{more}", role.replace('_', " ")), None).await;
        for r in rows.iter().rev() {
            // the newest last, so it is the one at the bottom of the chat
            let (id, hash): (i64, String) = (r.get("id"), r.get("plan_hash"));
            let msg = self.request_msg(id, &Req::of(r));
            self.send_request(user, id, &hash, &msg).await;
        }
    }

    /// An unregistered group gets its id once an hour, so an admin can register it. Nothing else.
    async fn hint_unregistered(&self, group: &str) {
        if self.first_hint(group).await {
            self.say(group, &format!("This group is not registered with tasklane. Group id: {group}. An administrator can register it in the console under Chat groups, then add me again. I am leaving now."), None).await;
            if let Err(e) = self
                .chat
                .call("leave", json!({"group": group}), SHORT)
                .await
            {
                eprintln!("chat: leave {group}: {e}");
            }
        }
    }

    async fn ask(&self, group: &str, service: &str, cap: i32, ev: &Value, question: &str) {
        if question.is_empty() {
            self.say(group, "Usage: /ask <your question>", None).await;
            return;
        }
        let actor = format!("{}:{}:{}", self.channel, group, field(ev, "user"));
        let used: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_events WHERE action = 'chat.ask' AND actor LIKE $1 AND at > date_trunc('day', now())")
            .bind(format!("{}:{}:%", self.channel, group))
            .fetch_one(self.orch.pool())
            .await
            .unwrap_or(i64::MAX);
        if used >= i64::from(cap) {
            self.say(group, "This group has used its questions for today.", None)
                .await;
            return;
        }
        let _ = sqlx::query(
            "INSERT INTO audit_events (actor, action, detail) VALUES ($1, 'chat.ask', $2)",
        )
        .bind(&actor)
        .bind(json!({"service": service, "question_chars": question.chars().count()}))
        .execute(self.orch.pool())
        .await;
        match self.orch.ask(service, question, &actor).await {
            Ok(answer) => {
                self.say(group, &clip(&answer, MAX_ANSWER_CHARS), None)
                    .await;
            }
            Err(e) => {
                eprintln!("chat: ask: {e}");
                self.say(group, "I could not answer that right now.", None)
                    .await;
            }
        }
    }

    async fn task(&self, group: &str, service: &str, ev: &Value, args: &str) {
        let (title, rest) = args.split_once('\n').unwrap_or((args, ""));
        let who = field(ev, "user_name");
        let reporter = format!("{}:{}", self.channel, field(ev, "user"));
        let via = format!(
            "{} chat by {}",
            self.channel,
            if who.is_empty() {
                field(ev, "user")
            } else {
                who
            }
        );
        let msg = match create_ticket(
            &self.orch,
            service,
            &reporter,
            title,
            rest,
            &via,
            self.user_daily_limit,
        )
        .await
        {
            Ok(Created::New(r)) => {
                let _ = sqlx::query(
                    "UPDATE tickets SET notify_ref = $3 WHERE external_ref = $2
                       AND service_id = (SELECT id FROM services WHERE source = $4 AND external_id = $1)",
                )
                .bind(service)
                .bind(&r)
                .bind(format!("{}:{group}", self.channel))
                .bind(&self.orch.config().source_name)
                .execute(self.orch.pool())
                .await;
                format!("Created ticket #{r} in {service}. It will be triaged now.")
            }
            Ok(Created::Duplicate(r)) => format!("You already reported this: #{r}."),
            Err(CreateError::BadTitle) => {
                "Usage: /task <title> (up to 200 characters, details on the following lines)"
                    .to_string()
            }
            Err(CreateError::LimitReached) => {
                "You have reached your daily limit for new tickets.".to_string()
            }
            Err(CreateError::ReadOnlyService) => {
                "This repository is not accepting tickets.".to_string()
            }
            Err(_) => "I could not create the ticket right now.".to_string(),
        };
        self.say(group, &msg, None).await;
    }

    /// `a:<ticket>:<first 16 of the plan hash>` approves, `r:...` rejects. The answer is shown on the message the button
    /// was on (see `update`); a request that can no longer be answered, because it was answered already or the plan
    /// changed, loses its buttons the same way. A press that is simply not allowed leaves the message alone, for the
    /// person who may press it. Cost: O(1): four statements and one call.
    async fn button(&self, group: &str, ev: &Value) {
        let data = field(ev, "data");
        let parts: Vec<&str> = data.split(':').collect();
        let [verb @ ("a" | "r"), id, prefix] = parts[..] else {
            return;
        };
        let Ok(ticket_id) = id.parse::<i64>() else {
            return;
        };
        let message_id = field(ev, "message_id");
        // The button must belong to a ticket of this group's service, or be pressed in the registered person's own
        // chat (their inbox, which holds the approvals of every repository). What the person may approve is
        // decided by `decide`, from their role and the level, either way.
        let hash: Option<String> = sqlx::query_scalar(
            "SELECT t.plan_hash FROM tickets t
             WHERE t.id = $1 AND (
                   EXISTS (SELECT 1 FROM chat_groups g WHERE g.service_id = t.service_id AND g.channel = $2 AND g.group_ref = $3)
                OR ($3 = $4 AND EXISTS (SELECT 1 FROM principals p WHERE p.channel = $2 AND p.ref = $4)))",
        )
        .bind(ticket_id)
        .bind(&self.channel)
        .bind(group)
        .bind(field(ev, "user"))
        .fetch_optional(self.orch.pool())
        .await
        .unwrap_or(None);
        let Some(hash) = hash.filter(|h| h.starts_with(prefix) && prefix.len() >= 8) else {
            self.update(
                group,
                message_id,
                &Msg::plain("This request is out of date. If the ticket still needs a person, a new request is sent."),
                "That button is out of date.",
            )
            .await;
            return;
        };
        let who = Principal {
            channel: self.channel.clone(),
            reference: field(ev, "user").to_string(),
        };
        let approve = verb == "a";
        let decision = if approve {
            Decision::Approve
        } else {
            Decision::Reject
        };
        let name = field(ev, "user_name");
        let shown = if name.is_empty() {
            who.reference.as_str()
        } else {
            name
        };
        let row = self.row_of(ticket_id).await;
        let link = self.link(ticket_id);
        let label = row
            .as_ref()
            .map(|r| format!("{} #{}", r.service, r.ext))
            .unwrap_or_else(|| format!("Ticket {ticket_id}"));
        let show = |head: &str, foot: Option<&str>| {
            row.as_ref()
                .map(|r| request(r, head, link.as_deref(), foot))
                .unwrap_or_else(|| Msg::plain(format!("{head}\n{label}")))
        };
        let private = group == field(ev, "user");
        match decide(self.orch.pool(), ticket_id, &who, "chat", decision, &hash).await {
            Ok(_) => {
                let head = format!(
                    "{} by {shown}",
                    if approve {
                        "✅ Approved"
                    } else {
                        "❌ Rejected"
                    }
                );
                let foot = (private && approve)
                    .then_some("I will write here again when it is merged or when it needs you.");
                self.update(
                    group,
                    message_id,
                    &show(&head, foot),
                    &format!(
                        "{label} {} by {shown}.",
                        if approve { "approved" } else { "rejected" }
                    ),
                )
                .await;
            }
            Err(ApprovalError::WrongState(_) | ApprovalError::StalePlan) => {
                self.update(
                    group,
                    message_id,
                    &show("Already answered", Some("This ticket is no longer waiting for approval, or its plan changed since this was sent.")),
                    &format!("Not done: {label} is no longer waiting for approval."),
                )
                .await;
            }
            Err(e) => {
                self.say(group, &format!("Not done: {e}"), None).await;
            }
        }
    }

    /// Tell every group of a service, and every owner or team approver in their own chat, when a ticket needs approval
    /// (once per plan). An owner gets every request; a team approver those up to level 2, which is what they may
    /// approve. A request that reached nobody is tried again, but not more often than every five minutes: a person who
    /// never started the bot cannot be written to, and that must not be retried at every round of the loop.
    /// Cost: one query for the approvers and one for the tickets (at most 20), then each ticket's message is made
    /// once, O(P), and sent once per destination: O(T * (P + G + A)) for T tickets with plans of P characters (at most
    /// 6000 are read), G groups and A approvers, a handful of each.
    pub async fn announce_approvals(&self) {
        // a cleanup plan the steward is still reading is announced after its comment is on the issue
        let pending = tasklane_orchestrator::steward::pending_sql();
        let rows = sqlx::query(&format!(
            "SELECT t.id, t.external_ref, t.title, t.level, t.level_reasons, t.plan_hash, t.plan_text, s.external_id, s.mode,
                    t.reporter_ref, t.reporter_platform,
                    coalesce((SELECT array_agg(g.group_ref) FROM chat_groups g WHERE g.service_id = s.id AND g.channel = $1), '{{}}') AS groups
             FROM tickets t JOIN services s ON s.id = t.service_id
             WHERE t.state = 'awaiting_approval' AND t.plan_hash IS NOT NULL AND t.approval_notified_hash IS DISTINCT FROM t.plan_hash
               AND NOT ({pending})
               AND NOT EXISTS (SELECT 1 FROM sync_state k
                               WHERE k.key = 'chat_inbox:' || $1 || ':' || t.id || ':' || left(t.plan_hash, 16)
                                 AND k.updated_at > now() - interval '5 minutes')
             ORDER BY t.id LIMIT 20",
        ))
        .bind(&self.channel)
        .fetch_all(self.orch.pool())
        .await
        .unwrap_or_default();
        if rows.is_empty() {
            return;
        }
        // the people whose own chat is an inbox: a Telegram user id is a number, which is also the id of their chat
        let inbox: Vec<(String, String)> = sqlx::query_as(
            "SELECT ref, role FROM principals
             WHERE channel = $1 AND role IN ('owner', 'team_approver') AND ref ~ '^[0-9]{1,15}$' ORDER BY id",
        )
        .bind(&self.channel)
        .fetch_all(self.orch.pool())
        .await
        .unwrap_or_default();
        let mut done: Vec<(i64, String)> = vec![];
        for r in rows {
            let id: i64 = r.get("id");
            let level: Option<i16> = r.get("level");
            let (hash, groups): (String, Vec<String>) = (r.get("plan_hash"), r.get("groups"));
            let row = Req::of(&r);
            let mut to: Vec<String> = groups;
            to.extend(
                inbox
                    .iter()
                    .filter(|(_, role)| role == "owner" || matches!(level, Some(1..=2)))
                    .map(|(user, _)| user.clone()),
            );
            let mut reached = false;
            if !to.is_empty() {
                // made once, however many chats it goes to, and not at all when it goes to none
                let msg = self.request_msg(id, &row);
                for dest in &to {
                    reached |= self.send_request(dest, id, &hash, &msg).await;
                }
            }
            if reached {
                done.push((id, hash));
            } else if !to.is_empty() {
                let p16 = &hash[..16.min(hash.len())];
                let _ = sqlx::query(
                    "INSERT INTO sync_state (key, value) VALUES ($1, 'x')
                     ON CONFLICT (key) DO UPDATE SET updated_at = now()",
                )
                .bind(format!("chat_inbox:{}:{id}:{p16}", self.channel))
                .execute(self.orch.pool())
                .await;
            }
        }
        for (id, hash) in done {
            let _ = sqlx::query("UPDATE tickets SET approval_notified_hash = $2 WHERE id = $1")
                .bind(id)
                .bind(hash)
                .execute(self.orch.pool())
                .await;
        }
    }

    /// Tell the person who approved a ticket from their own chat how it ended, once: merged, or stopped and in need of
    /// a person. It is the second and last message about that request (the first was the request itself, edited when
    /// they answered); the steps in between are not sent. It reads the audit log after a cursor kept in `sync_state`,
    /// so a round costs O(K) for the K events written since the last one, however many tickets exist; the first round
    /// starts from now and reads no history.
    /// Cost per round: one statement for the horizon, one for the cursor, one for the ended tickets (at most `ENDED`,
    /// so a burst of more than that in one round is not told), one send for each, one to move the cursor: O(K).
    pub async fn announce_decided(&self) {
        let key = format!("chat_outcome_cursor:{}", self.channel);
        let Ok(horizon) =
            sqlx::query_scalar::<_, i64>("SELECT coalesce(max(id), 0) FROM audit_events")
                .fetch_one(self.orch.pool())
                .await
        else {
            return;
        };
        let cursor: Option<i64> =
            sqlx::query_scalar::<_, String>("SELECT value FROM sync_state WHERE key = $1")
                .bind(&key)
                .fetch_optional(self.orch.pool())
                .await
                .unwrap_or(None)
                .and_then(|v| v.parse().ok());
        let store = |to: i64| {
            sqlx::query(
                "INSERT INTO sync_state (key, value) VALUES ($1, $2)
                 ON CONFLICT (key) DO UPDATE SET value = $2, updated_at = now()",
            )
            .bind(key.clone())
            .bind(to.to_string())
            .execute(self.orch.pool())
        };
        let Some(cursor) = cursor else {
            let _ = store(horizon).await;
            return;
        };
        if horizon <= cursor {
            return;
        }
        let rows = sqlx::query(
            "SELECT a.action, t.id, t.external_ref, t.title, s.external_id,
                    (SELECT p.approver FROM approvals p
                      WHERE p.ticket_id = a.ticket_id AND p.via = 'chat' AND p.decision = 'approve'
                      ORDER BY p.id DESC LIMIT 1) AS approver
             FROM audit_events a JOIN tickets t ON t.id = a.ticket_id JOIN services s ON s.id = t.service_id
             WHERE a.id > $1 AND a.id <= $2 AND a.action IN ('ticket.merged', 'ticket.failed')
             ORDER BY a.id LIMIT $3",
        )
        .bind(cursor)
        .bind(horizon)
        .bind(ENDED)
        .fetch_all(self.orch.pool())
        .await
        .unwrap_or_default();
        for r in rows {
            let approver: Option<String> = r.get("approver");
            // `telegram:<id>`: the id of a person is also the id of their own chat
            let Some(chat) = approver
                .as_deref()
                .and_then(|a| a.strip_prefix(&format!("{}:", self.channel)))
                .filter(|c| chat_id(c))
            else {
                continue;
            };
            let (service, ext, id): (String, String, i64) =
                (r.get("external_id"), r.get("external_ref"), r.get("id"));
            let title: Option<String> = r.get("title");
            let what = if r.get::<String, _>("action") == "ticket.merged" {
                "✅ Merged"
            } else {
                "⚠️ Stopped, and it needs a person"
            };
            let mut text = format!("{what}\n{service} #{ext}");
            if let Some(t) = title.filter(|t| !t.is_empty()) {
                text += &format!("\n{}", clip(&t, 120));
            }
            if let Some(l) = self.link(id) {
                text += &format!("\n\nDetails: {l}");
            }
            self.say(chat, &text, None).await;
        }
        let _ = store(horizon).await;
    }

    /// What an owner is told when they write `/report`: the last `REPORT_WEEKS` weeks, this one marked as still going.
    /// Cost: one statement (`outcomes::weeks`: O(log n + E) for the events of those weeks) and one send.
    async fn report(&self, user: &str) {
        let text = match outcomes::weeks(self.orch.pool(), REPORT_WEEKS).await {
            Ok(rows) => outcomes::report(&rows),
            Err(e) => {
                eprintln!("chat: report: {e}");
                "The numbers could not be read just now. Try again in a minute.".to_string()
            }
        };
        self.say(user, &text, None).await;
    }

    /// Send the owners the numbers of the week that has ended, once a week, on Monday morning (`WEEKLY_AFTER_SECS`).
    /// See `announce_weekly_after` for the cost.
    pub async fn announce_weekly(&self) {
        self.announce_weekly_after(WEEKLY_AFTER_SECS).await;
    }

    /// `announce_weekly` with the hour of the week after which it sends given, so that a test does not depend on when
    /// it runs. The week last reported is kept in `sync_state`; the first round only remembers this week. A week with
    /// nothing in it is not sent and not looked at again; a send that reached nobody is tried again after
    /// `WEEKLY_RETRY_SECS`, not at every round. Owners are the principals with the role owner and a numeric Telegram id.
    /// Cost per round: one statement for the clock and the two keys, O(1). Once a week, when it is due:
    /// `outcomes::weeks` for three weeks (O(log n + E)), one statement for the owners, one send each and at most two
    /// writes of `sync_state`: O(owners) beyond the numbers.
    pub async fn announce_weekly_after(&self, after: f64) {
        let key = format!("chat_weekly:{}", self.channel);
        let tried = format!("chat_weekly_try:{}", self.channel);
        let pool = self.orch.pool();
        let Ok(now) = sqlx::query(
            "SELECT date_trunc('week', now() AT TIME ZONE 'UTC')::date::text AS this_week,
                    extract(epoch FROM (now() AT TIME ZONE 'UTC') - date_trunc('week', now() AT TIME ZONE 'UTC'))::float8 AS into_week,
                    (SELECT value FROM sync_state WHERE key = $1) AS sent,
                    coalesce((SELECT extract(epoch FROM now() - updated_at)::float8 FROM sync_state WHERE key = $2), 1e9::float8) AS since_try",
        )
        .bind(&key)
        .bind(&tried)
        .fetch_one(pool)
        .await
        else {
            return;
        };
        let this_week: String = now.get("this_week");
        let sent: Option<String> = now.get("sent");
        let store = |k: &str| {
            sqlx::query(
                "INSERT INTO sync_state (key, value) VALUES ($1, $2)
                 ON CONFLICT (key) DO UPDATE SET value = $2, updated_at = now()",
            )
            .bind(k.to_string())
            .bind(this_week.clone())
            .execute(pool)
        };
        match weekly_step(
            &this_week,
            now.get("into_week"),
            sent.as_deref(),
            now.get("since_try"),
            after,
        ) {
            Weekly::Wait => {}
            Weekly::Begin => {
                let _ = store(&key).await;
            }
            Weekly::Send => {
                let _ = store(&tried).await;
                let rows = match outcomes::weeks(pool, 3).await {
                    Ok(r) => r,
                    Err(e) => return eprintln!("chat: weekly: {e}"),
                };
                let Some(text) = outcomes::digest(&rows) else {
                    let _ = store(&key).await;
                    return;
                };
                let owners = self.owner_chats().await;
                // nobody to tell is as good as told: there is nothing to try again
                let mut told = owners.is_empty();
                for o in &owners {
                    told |= self.say(o, &text, None).await;
                }
                if told {
                    let _ = store(&key).await;
                }
            }
        }
    }

    /// Tell the chat group a ticket was reported from how it ended or what it needs, once per state.
    pub async fn announce_outcomes(&self) {
        let rows = sqlx::query(
            "SELECT t.id, t.external_ref, t.title, t.state, t.last_error, s.external_id, t.notify_ref
             FROM tickets t JOIN services s ON s.id = t.service_id
             WHERE t.notify_ref LIKE $1 AND t.notified_state IS DISTINCT FROM t.state
               AND t.state IN ('needs_info', 'duplicate_proposed', 'merged', 'failed', 'closed_duplicate', 'closed_rejected', 'closed_stale', 'closed_done')
             ORDER BY t.id LIMIT 20",
        )
        .bind(format!("{}:%", self.channel))
        .fetch_all(self.orch.pool())
        .await
        .unwrap_or_default();
        for r in rows {
            let (id, ext, state, service): (i64, String, String, String) = (
                r.get("id"),
                r.get("external_ref"),
                r.get("state"),
                r.get("external_id"),
            );
            let title: Option<String> = r.get("title");
            let notify: String = r.get("notify_ref");
            let group = notify
                .split_once(':')
                .map(|x| x.1)
                .unwrap_or("")
                .to_string();
            let what = match state.as_str() {
                "needs_info" => {
                    "needs more information from you; the question is on the issue".to_string()
                }
                "duplicate_proposed" => "looks like a duplicate; a person will decide".to_string(),
                "merged" => "was merged into the development branch".to_string(),
                "failed" => "stopped and needs a person; the reason is in the console".to_string(),
                "closed_duplicate" => "was closed as a duplicate".to_string(),
                "closed_rejected" => "was rejected".to_string(),
                "closed_stale" => "was closed because nobody answered in time".to_string(),
                _ => "is done".to_string(),
            };
            let text = format!(
                "{service} #{ext}{} {what}.",
                title
                    .map(|t| format!(" ({})", clip(&t, 80)))
                    .unwrap_or_default()
            );
            if self.say(&group, &text, None).await {
                let _ = sqlx::query("UPDATE tickets SET notified_state = $2 WHERE id = $1")
                    .bind(id)
                    .bind(&state)
                    .execute(self.orch.pool())
                    .await;
            }
        }
    }

    /// The private chats of the owners: the principals with the role owner and a numeric Telegram id. Cost: one
    /// statement, O(owners).
    async fn owner_chats(&self) -> Vec<String> {
        sqlx::query_scalar::<_, String>(
            "SELECT ref FROM principals WHERE channel = $1 AND role = 'owner' ORDER BY ref",
        )
        .bind(&self.channel)
        .fetch_all(self.orch.pool())
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|o| chat_id(o))
        .collect()
    }

    /// Tell the owners that a ticket made in the console, or through a developer's AI tool (`mcp:`), is waiting for an
    /// answer, once each time the agent asks. A ticket reported from a chat group is told to that group
    /// (`announce_outcomes`) and one made on GitHub has its author's own notifications, but nobody heard about one
    /// made in the console (the Ask page, New ticket) or through MCP, where the person's tool may not be open:
    /// the questions sat in the timeline and in a comment on the issue until the ticket was closed as stale. The
    /// message carries the questions and the link to the ticket. The round is the id of the triage event that
    /// asked, kept in `notified_state`, so a second round of questions is told again and the same one never twice.
    /// With no owner to tell the ticket counts as told, as in the weekly message; a send that reached nobody (the
    /// owner never started the bot) is tried again after `QUESTIONS_RETRY_SECS`, not at every round.
    /// Cost per round: one statement for at most 20 waiting tickets (the newest triage event of each through the
    /// audit index), and when there is one, one for the hold-back, one for the owners, one send per owner and one
    /// write per ticket told: O(log n + k (log m + owners)) for k tickets still to be told, O(log n) when none.
    pub async fn announce_questions(&self) {
        let rows = sqlx::query(
            "SELECT t.id, t.external_ref, t.title, s.external_id, e.id AS round, e.detail -> 'questions' AS questions
             FROM tickets t
             JOIN services s ON s.id = t.service_id
             JOIN LATERAL (SELECT id, detail FROM audit_events
                            WHERE ticket_id = t.id AND action = 'ticket.triaged'
                            ORDER BY id DESC LIMIT 1) e ON true
             WHERE t.state = 'needs_info' AND t.notify_ref IS NULL
               AND (t.reporter_ref LIKE 'console:%' OR t.reporter_ref LIKE 'mcp:%')
               AND t.notified_state IS DISTINCT FROM 'needs_info:' || e.id::text
             ORDER BY t.id LIMIT 20",
        )
        .fetch_all(self.orch.pool())
        .await
        .unwrap_or_default();
        if rows.is_empty() {
            return;
        }
        let pool = self.orch.pool();
        let tried = format!("chat_questions_try:{}", self.channel);
        let held: Option<bool> = sqlx::query_scalar(
            "SELECT updated_at > now() - make_interval(secs => $2::float8) FROM sync_state WHERE key = $1",
        )
        .bind(&tried)
        .bind(QUESTIONS_RETRY_SECS)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
        if held == Some(true) {
            return;
        }
        let owners = self.owner_chats().await;
        let mut refused = false;
        for r in rows {
            let (id, ext, service, round): (i64, String, String, i64) = (
                r.get("id"),
                r.get("external_ref"),
                r.get("external_id"),
                r.get("round"),
            );
            let title: Option<String> = r.get("title");
            let questions: Option<Value> = r.get("questions");
            let list = questions
                .as_ref()
                .and_then(Value::as_array)
                .map(|q| {
                    q.iter()
                        .filter_map(Value::as_str)
                        .take(6)
                        .enumerate()
                        .map(|(i, q)| format!("{}. {}", i + 1, clip(q, 240)))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            let text = format!(
                "{service} #{ext}{} has questions for you and waits for your answer.\n{list}\n{}",
                title
                    .map(|t| format!(" ({})", clip(&t, 80)))
                    .unwrap_or_default(),
                self.link(id)
                    .map(|u| format!("Answer here: {u}"))
                    .unwrap_or_else(|| {
                        "Answer on the ticket's page in the console, or on the issue.".to_string()
                    })
            );
            // nobody to tell is as good as told: there is nothing to try again
            let mut told = owners.is_empty();
            for o in &owners {
                told |= self.say(o, &text, None).await;
            }
            if told {
                let _ = sqlx::query("UPDATE tickets SET notified_state = $2 WHERE id = $1")
                    .bind(id)
                    .bind(format!("needs_info:{round}"))
                    .execute(pool)
                    .await;
            } else {
                refused = true;
            }
        }
        if refused {
            let _ = sqlx::query(
                "INSERT INTO sync_state (key, value) VALUES ($1, 'x') ON CONFLICT (key) DO UPDATE SET updated_at = now()",
            )
            .bind(&tried)
            .execute(pool)
            .await;
        }
    }

    pub async fn run(self: Arc<Self>, mut stop: watch::Receiver<bool>) {
        let asks = Arc::new(tokio::sync::Semaphore::new(2));
        let quick = Arc::new(tokio::sync::Semaphore::new(8));
        loop {
            if *stop.borrow() {
                return;
            }
            self.announce_approvals().await;
            self.announce_outcomes().await;
            self.announce_questions().await;
            self.announce_decided().await;
            self.announce_weekly().await;
            let got = tokio::select! {
                r = self.chat.call("receive", json!({"timeout_secs": 20}), Duration::from_secs(40)) => r,
                _ = stop.changed() => return,
            };
            match got {
                Ok(v) => {
                    for ev in v
                        .get("events")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default()
                    {
                        // Questions are slow; they run on their own small pool so that
                        // approval buttons and the like are never stuck behind them.
                        let slow = field(&ev, "kind") == "command"
                            && field(&ev, "command").trim_start_matches('/') == "ask";
                        let sem = if slow { asks.clone() } else { quick.clone() };
                        let Ok(permit) = sem.acquire_owned().await else {
                            continue;
                        };
                        let me = self.clone();
                        tokio::spawn(async move {
                            me.handle_event(&ev).await;
                            drop(permit);
                        });
                    }
                }
                Err(e) => {
                    eprintln!("chat: receive: {e}");
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                        _ = stop.changed() => return,
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_weekly_round_begins_without_history_waits_for_monday_morning_and_tells_once_a_week() {
        let step = |sent: Option<&str>, into: f64, since_try: f64| {
            weekly_step("2026-11-23", into, sent, since_try, 3600.0)
        };
        // the first round only remembers the week
        assert!(matches!(step(None, 500_000.0, 1e9), Weekly::Begin));
        // already told this week, whatever the hour
        assert!(matches!(
            step(Some("2026-11-23"), 500_000.0, 1e9),
            Weekly::Wait
        ));
        // a new week, but not yet 01:00 on Monday
        assert!(matches!(
            step(Some("2026-11-16"), 1_800.0, 1e9),
            Weekly::Wait
        ));
        // a new week, after that hour: send
        assert!(matches!(
            step(Some("2026-11-16"), 3_600.0, 1e9),
            Weekly::Send
        ));
        // a send tried a minute ago is not repeated at every round, one tried ten minutes ago is
        assert!(matches!(
            step(Some("2026-11-16"), 90_000.0, 60.0),
            Weekly::Wait
        ));
        assert!(matches!(
            step(Some("2026-11-16"), 90_000.0, 601.0),
            Weekly::Send
        ));
    }

    #[test]
    fn only_digits_are_a_chat_id_and_only_the_command_report_is_a_report() {
        assert!(chat_id("123456789"));
        assert!(!chat_id(""));
        assert!(!chat_id("@borntocontrol"));
        assert!(!chat_id("1234567890123456"));
        assert!(is_report(&json!({"kind": "command", "command": "report"})));
        assert!(is_report(&json!({"kind": "command", "command": "/report"})));
        assert!(!is_report(&json!({"kind": "message", "command": "report"})));
        assert!(!is_report(&json!({"kind": "command", "command": "start"})));
    }
}
