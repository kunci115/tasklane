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

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use sqlx::Row;
use tasklane_orchestrator::approval::{decide, Decision, Principal};
use tasklane_orchestrator::host::PluginClient;
use tasklane_orchestrator::Orchestrator;
use tokio::sync::watch;

use crate::tickets::{create_ticket, CreateError, Created};

pub struct ChatBridge {
    pub orch: Arc<Orchestrator>,
    pub chat: PluginClient,
    pub channel: String,
    pub user_daily_limit: i64,
}

const SHORT: Duration = Duration::from_secs(30);
const MAX_ANSWER_CHARS: usize = 3500;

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

impl ChatBridge {
    async fn say(&self, group: &str, text: &str, buttons: Option<Value>) -> bool {
        let mut p = json!({"group": group, "text": text});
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

    /// A person writing to the bot in a private chat. A registered person is told where they stand; anyone else is
    /// told their Telegram id, once an hour: it is what an administrator needs to put them on the People page. A button
    /// is handled as anywhere (`button` lets only a registered person's own chat through). Cost: O(1), at most two
    /// statements.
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
                    Some(r @ ("owner" | "team_approver")) => {
                        self.say(user, &format!("Your Telegram id is {user}. You are registered as {}. Approval requests for every repository arrive in this chat as buttons: press Approve or Reject. /ask and /task work in a group registered for a repository, not here.", r.replace('_', " ")), None).await;
                    }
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

    /// `a:<ticket>:<first 16 of the plan hash>` approves, `r:...` rejects.
    async fn button(&self, group: &str, ev: &Value) {
        let data = field(ev, "data");
        let parts: Vec<&str> = data.split(':').collect();
        let [verb @ ("a" | "r"), id, prefix] = parts[..] else {
            return;
        };
        let Ok(ticket_id) = id.parse::<i64>() else {
            return;
        };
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
            self.say(
                group,
                &format!("That button is out of date for ticket {ticket_id}."),
                None,
            )
            .await;
            return;
        };
        let who = Principal {
            channel: self.channel.clone(),
            reference: field(ev, "user").to_string(),
        };
        let decision = if verb == "a" {
            Decision::Approve
        } else {
            Decision::Reject
        };
        let name = field(ev, "user_name");
        let msg = match decide(self.orch.pool(), ticket_id, &who, "chat", decision, &hash).await {
            Ok(_) => format!(
                "Ticket {ticket_id} {} by {}.",
                if verb == "a" { "approved" } else { "rejected" },
                if name.is_empty() {
                    &who.reference
                } else {
                    name
                }
            ),
            Err(e) => format!("Not done: {e}"),
        };
        self.say(group, &msg, None).await;
    }

    /// Tell every group of a service, and every owner or team approver in their own chat, when a ticket needs approval
    /// (once per plan). An owner gets every request; a team approver those up to level 2, which is what they may
    /// approve. A request that reached nobody is tried again, but not more often than every five minutes: a person who
    /// never started the bot cannot be written to, and that must not be retried at every round of the loop.
    /// Cost: one query for the approvers and one for the tickets (at most 20), then one send per ticket and
    /// destination: O(T * (G + A)) for T tickets, G groups and A approvers, a handful of each.
    pub async fn announce_approvals(&self) {
        // a cleanup plan the steward is still reading is announced after its comment is on the issue
        let pending = tasklane_orchestrator::steward::pending_sql();
        let rows = sqlx::query(&format!(
            "SELECT t.id, t.external_ref, t.title, t.level, t.plan_hash, s.external_id,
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
            let (id, ext, level): (i64, String, Option<i16>) =
                (r.get("id"), r.get("external_ref"), r.get("level"));
            let (title, hash, service, groups): (Option<String>, String, String, Vec<String>) = (
                r.get("title"),
                r.get("plan_hash"),
                r.get("external_id"),
                r.get("groups"),
            );
            let p16 = &hash[..16.min(hash.len())];
            let text = format!(
                "{service} #{ext}{} needs approval (level {}). Plan {}. Only registered approvers can press the buttons.",
                title.map(|t| format!(": {}", clip(&t, 100))).unwrap_or_default(),
                level.unwrap_or(0),
                &hash[..8.min(hash.len())]
            );
            let buttons = json!([{"label": "Approve", "data": format!("a:{id}:{p16}")}, {"label": "Reject", "data": format!("r:{id}:{p16}")}]);
            let mut to: Vec<String> = groups;
            to.extend(
                inbox
                    .iter()
                    .filter(|(_, role)| role == "owner" || matches!(level, Some(1..=2)))
                    .map(|(user, _)| user.clone()),
            );
            let mut reached = false;
            for dest in &to {
                reached |= self.say(dest, &text, Some(buttons.clone())).await;
            }
            if reached {
                done.push((id, hash));
            } else if !to.is_empty() {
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

    pub async fn run(self: Arc<Self>, mut stop: watch::Receiver<bool>) {
        let asks = Arc::new(tokio::sync::Semaphore::new(2));
        let quick = Arc::new(tokio::sync::Semaphore::new(8));
        loop {
            if *stop.borrow() {
                return;
            }
            self.announce_approvals().await;
            self.announce_outcomes().await;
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
