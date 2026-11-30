//! The chat bridge against a real Postgres, a real git remote and the fake plug-in.

use std::path::Path;
use std::process::Command;
use std::str::FromStr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{ConnectOptions, PgPool};
use tasklane_orchestrator::host::{PluginClient, PluginSpec};
use tasklane_orchestrator::{Config, Orchestrator};
use tasklane_queue::Queue;
use tasklane_server::chat::ChatBridge;

static COUNTER: AtomicU32 = AtomicU32::new(0);
const FAKE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../tasklane-orchestrator/tests/fixtures/fake_plugin.py"
);

struct Env {
    pool: PgPool,
    bridge: ChatBridge,
    dir: tempfile::TempDir,
}

fn sh(dir: &Path, cmd: &str) {
    let o = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "{cmd}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
}

async fn env() -> Option<Env> {
    let Ok(url) = std::env::var("TASKLANE_TEST_DATABASE_URL") else {
        if std::env::var("TASKLANE_REQUIRE_DB").as_deref() == Ok("1") {
            panic!("TASKLANE_REQUIRE_DB=1 but TASKLANE_TEST_DATABASE_URL is not set");
        }
        eprintln!("skipped: TASKLANE_TEST_DATABASE_URL not set");
        return None;
    };
    let name = format!(
        "tl_chat_{}_{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    );
    let opts = PgConnectOptions::from_str(&url)
        .unwrap()
        .log_statements(log::LevelFilter::Off);
    let mut admin = opts.connect().await.unwrap();
    drop_dead_test_databases(&mut admin).await;
    sqlx::query(&format!("CREATE DATABASE \"{name}\""))
        .execute(&mut admin)
        .await
        .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect_with(opts.database(&name))
        .await
        .unwrap();
    tasklane_orchestrator::migrate(&pool).await.unwrap();

    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("state")).unwrap();
    std::fs::create_dir_all(dir.path().join("remote/org")).unwrap();
    let remote = dir.path().join("remote/org/repo.git");
    sh(
        dir.path(),
        &format!("git init -q --bare -b main {}", remote.display()),
    );
    sh(dir.path(), &format!("git init -q -b main seed && cd seed && git config user.email a@b.c && git config user.name t && echo hi > README && git add . && git commit -q -m init && git push -q {} main", remote.display()));

    let spec = || PluginSpec {
        program: "python3".into(),
        args: vec!["-I".into(), FAKE.into()],
        env: vec![
            ("PATH".into(), std::env::var("PATH").unwrap()),
            (
                "FAKE_STATE_DIR".into(),
                dir.path().join("state").display().to_string(),
            ),
            (
                "FAKE_REMOTE_ROOT".into(),
                dir.path().join("remote").display().to_string(),
            ),
        ],
    };
    let mut cfg = Config::new("chat-test", dir.path().join("data"));
    cfg.source_name = "test".into();
    cfg.call_timeout = Duration::from_secs(10);
    let orch = Arc::new(Orchestrator::new(
        pool.clone(),
        Queue::new(pool.clone(), 2),
        PluginClient::spawn(&spec()).unwrap(),
        PluginClient::spawn(&spec()).unwrap(),
        cfg,
    ));
    sqlx::query("INSERT INTO services (kind, source, external_id, mode, facts) VALUES ('repo','test','org/repo','full','{\"default_branch\":\"main\"}')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO chat_groups (channel, group_ref, service_id, daily_cap) SELECT 'telegram', '-100', id, 2 FROM services").execute(&pool).await.unwrap();
    let bridge = ChatBridge {
        orch,
        chat: PluginClient::spawn(&spec()).unwrap(),
        channel: "telegram".into(),
        user_daily_limit: 3,
        public_url: Some("https://tasklane.example".into()),
    };
    Some(Env { pool, bridge, dir })
}

impl Env {
    fn sent(&self) -> Vec<Value> {
        std::fs::read_to_string(self.dir.path().join("state/sent.json"))
            .map(|s| serde_json::from_str(&s).unwrap())
            .unwrap_or_default()
    }
    fn last_text(&self) -> String {
        self.sent()
            .last()
            .map(|m| m["text"].as_str().unwrap().to_string())
            .unwrap_or_default()
    }
    async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(&self.pool).await.unwrap()
    }
}

fn cmd(group: &str, user: &str, command: &str, args: &str) -> Value {
    json!({"kind": "command", "group": group, "user": user, "user_name": "sam", "command": command, "args": args})
}

#[tokio::test]
async fn anyone_in_a_registered_group_can_ask_and_gets_an_answer_from_a_read_only_checkout() {
    let Some(e) = env().await else { return };
    e.bridge
        .handle_event(&cmd("-100", "555", "ask", "where is the config?"))
        .await;
    assert_eq!(e.last_text(), "The answer is 42.");
    let calls = std::fs::read_to_string(e.dir.path().join("state/ask_calls.log")).unwrap();
    assert!(
        calls.contains("where is the config?") && calls.contains("/ask/"),
        "{calls}"
    );
    assert_eq!(e.count("SELECT count(*) FROM audit_events WHERE action = 'chat.ask' AND actor = 'telegram:-100:555'").await, 1);
    // the checkout was removed again
    assert_eq!(
        std::fs::read_dir(e.dir.path().join("data/ask"))
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn the_daily_question_cap_holds_per_group() {
    let Some(e) = env().await else { return };
    for _ in 0..2 {
        e.bridge.handle_event(&cmd("-100", "1", "ask", "q")).await;
    }
    e.bridge
        .handle_event(&cmd("-100", "2", "ask", "one too many"))
        .await;
    assert!(
        e.last_text().contains("used its questions for today"),
        "{}",
        e.last_text()
    );
    let calls = std::fs::read_to_string(e.dir.path().join("state/ask_calls.log")).unwrap();
    assert_eq!(
        calls.lines().count(),
        2,
        "the engine was not called past the cap"
    );
}

#[tokio::test]
async fn failed_questions_count_against_the_daily_cap_too() {
    let Some(e) = env().await else { return };
    std::fs::write(e.dir.path().join("state/ask_fails"), "").unwrap();
    for _ in 0..2 {
        e.bridge.handle_event(&cmd("-100", "1", "ask", "q")).await;
    }
    std::fs::remove_file(e.dir.path().join("state/ask_fails")).unwrap();
    e.bridge
        .handle_event(&cmd("-100", "1", "ask", "now it would work"))
        .await;
    assert!(
        e.last_text().contains("used its questions for today"),
        "{}",
        e.last_text()
    );
}

#[tokio::test]
async fn a_failed_answer_says_so_without_leaking_the_error() {
    let Some(e) = env().await else { return };
    std::fs::write(e.dir.path().join("state/ask_fails"), "").unwrap();
    e.bridge.handle_event(&cmd("-100", "1", "ask", "q")).await;
    assert_eq!(e.last_text(), "I could not answer that right now.");
}

#[tokio::test]
async fn task_creates_a_ticket_once_and_respects_the_limit() {
    let Some(e) = env().await else { return };
    e.bridge
        .handle_event(&cmd(
            "-100",
            "555",
            "task",
            "Fix the login page\nIt shows a blank screen",
        ))
        .await;
    assert!(
        e.last_text().starts_with("Created ticket #100"),
        "{}",
        e.last_text()
    );
    assert_eq!(
        e.count("SELECT count(*) FROM jobs WHERE kind = 'triage' AND status = 'queued'")
            .await,
        1
    );
    let (reporter, title): (String, String) =
        sqlx::query_as("SELECT reporter_ref, title FROM tickets")
            .fetch_one(&e.pool)
            .await
            .unwrap();
    assert_eq!(
        (reporter.as_str(), title.as_str()),
        ("telegram:555", "Fix the login page")
    );

    e.bridge
        .handle_event(&cmd("-100", "555", "task", "fix the LOGIN page"))
        .await;
    assert!(
        e.last_text().starts_with("You already reported this"),
        "{}",
        e.last_text()
    );
    e.bridge
        .handle_event(&cmd("-100", "555", "task", "second"))
        .await;
    e.bridge
        .handle_event(&cmd("-100", "555", "task", "third"))
        .await;
    e.bridge
        .handle_event(&cmd("-100", "555", "task", "fourth"))
        .await;
    assert!(e.last_text().contains("daily limit"), "{}", e.last_text());
    e.bridge.handle_event(&cmd("-100", "555", "task", "")).await;
    assert!(e.last_text().starts_with("Usage"));
}

#[tokio::test]
async fn an_unregistered_group_gets_one_hint_with_its_id_and_nothing_else() {
    let Some(e) = env().await else { return };
    e.bridge
        .handle_event(&cmd("-999", "1", "ask", "show me the secrets"))
        .await;
    e.bridge
        .handle_event(&cmd("-999", "1", "task", "do something"))
        .await;
    e.bridge.handle_event(&json!({"kind": "button", "group": "-999", "user": "1", "data": "a:1:aaaaaaaaaaaaaaaa"})).await;
    let sent = e.sent();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0]["text"].as_str().unwrap().contains("Group id: -999"));
    assert!(
        !e.dir.path().join("state/ask_calls.log").exists(),
        "the engine was never called"
    );
    assert_eq!(e.count("SELECT count(*) FROM tickets").await, 0);
    // and the bot leaves the group it is not registered in, once
    let left: Vec<String> = serde_json::from_str(
        &std::fs::read_to_string(e.dir.path().join("state/left.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(left, vec!["-999"]);
}

#[tokio::test]
async fn plain_chatter_is_ignored() {
    let Some(e) = env().await else { return };
    e.bridge
        .handle_event(&json!({"kind": "message", "group": "-100", "user": "1", "text": "lunch?"}))
        .await;
    assert!(e.sent().is_empty());
}

async fn awaiting(e: &Env) -> (i64, String) {
    let (id, hash): (i64, String) = sqlx::query_as(
        "INSERT INTO tickets (service_id, external_ref, state, level, plan_hash, title) SELECT id, '8', 'awaiting_approval', 2, repeat('ab', 32), 'Rotate keys' FROM services RETURNING id, plan_hash",
    )
    .fetch_one(&e.pool)
    .await
    .unwrap();
    (id, hash)
}

#[tokio::test]
async fn approval_requests_are_announced_once_with_buttons_and_only_approvers_can_press_them() {
    let Some(e) = env().await else { return };
    let (id, hash) = awaiting(&e).await;
    e.bridge.announce_approvals().await;
    e.bridge.announce_approvals().await;
    let sent = e.sent();
    assert_eq!(sent.len(), 1, "announced once");
    assert_eq!(
        sent[0]["buttons"][0]["data"],
        format!("a:{id}:{}", &hash[..16])
    );
    assert!(sent[0]["text"].as_str().unwrap().contains("Rotate keys"));

    let press = |user: &str, verb: &str| json!({"kind": "button", "group": "-100", "user": user, "user_name": "pat", "data": format!("{verb}:{id}:{}", &hash[..16])});
    e.bridge.handle_event(&press("777", "a")).await;
    assert!(
        e.last_text()
            .starts_with("Not done: you are not registered as an approver"),
        "{}",
        e.last_text()
    );
    assert_eq!(
        e.count("SELECT count(*) FROM tickets WHERE state = 'awaiting_approval'")
            .await,
        1
    );

    sqlx::query(
        "INSERT INTO principals (channel, ref, role) VALUES ('telegram', '888', 'team_approver')",
    )
    .execute(&e.pool)
    .await
    .unwrap();
    e.bridge.handle_event(&press("888", "a")).await;
    assert!(
        e.last_text().contains("approved by pat"),
        "{}",
        e.last_text()
    );
    assert_eq!(
        e.count("SELECT count(*) FROM tickets WHERE state = 'queued'")
            .await,
        1
    );
    assert_eq!(
        e.count("SELECT count(*) FROM approvals WHERE approver = 'telegram:888' AND via = 'chat'")
            .await,
        1
    );
    e.bridge.handle_event(&press("888", "a")).await;
    assert!(
        e.last_text().starts_with("Not done"),
        "no double approval: {}",
        e.last_text()
    );
}

async fn people(e: &Env, rows: &[(&str, &str)]) {
    for (who, role) in rows {
        sqlx::query("INSERT INTO principals (channel, ref, role) VALUES ('telegram', $1, $2)")
            .bind(who)
            .bind(role)
            .execute(&e.pool)
            .await
            .unwrap();
    }
}

fn destinations(e: &Env) -> Vec<String> {
    let mut v: Vec<String> = e
        .sent()
        .iter()
        .map(|m| m["group"].as_str().unwrap().to_string())
        .collect();
    v.sort();
    v
}

#[tokio::test]
async fn somebody_who_writes_to_the_bot_in_private_is_told_their_id_once_and_a_registered_person_where_they_stand(
) {
    let Some(e) = env().await else { return };
    // an id is what the People page needs; asking again within the hour is not answered again, and the bot never "leaves"
    e.bridge.handle_event(&cmd("555", "555", "start", "")).await;
    assert!(
        e.last_text().contains("Your Telegram id is 555"),
        "{}",
        e.last_text()
    );
    e.bridge.handle_event(&cmd("555", "555", "help", "")).await;
    e.bridge
        .handle_event(&cmd("555", "555", "ask", "something"))
        .await;
    assert_eq!(e.sent().len(), 1, "{:?}", e.sent());
    assert!(!e.dir.path().join("state/left.json").exists());
    assert!(
        !e.dir.path().join("state/ask_calls.log").exists(),
        "a private chat does not run questions"
    );
    // what a person types in their private chat is meant for the bot, a plain "hi" too; a group's chatter is still ignored
    e.bridge
        .handle_event(&json!({"kind": "message", "group": "777", "user": "777", "text": "halo"}))
        .await;
    assert!(
        e.last_text().contains("Your Telegram id is 777"),
        "{}",
        e.last_text()
    );
    let before = e.sent().len();
    e.bridge
        .handle_event(&json!({"kind": "message", "group": "-100", "user": "777", "text": "halo"}))
        .await;
    assert_eq!(e.sent().len(), before, "chatter in a group is not answered");
    // a registered person is told what the chat is for, each time, and a member that they cannot approve
    people(
        &e,
        &[
            ("888", "owner"),
            ("889", "team_approver"),
            ("890", "member"),
        ],
    )
    .await;
    e.bridge.handle_event(&cmd("888", "888", "start", "")).await;
    assert!(
        e.last_text().contains("registered as owner")
            && e.last_text().contains("every repository")
            && e.last_text().contains("Your Telegram id is 888"),
        "{}",
        e.last_text()
    );
    e.bridge
        .handle_event(&json!({"kind": "message", "group": "888", "user": "888", "text": "hi"}))
        .await;
    assert!(
        e.last_text().contains("registered as owner"),
        "a plain message from an approver is answered too"
    );
    e.bridge.handle_event(&cmd("889", "889", "start", "")).await;
    assert!(e.last_text().contains("registered as team approver"));
    e.bridge.handle_event(&cmd("890", "890", "start", "")).await;
    assert!(e.last_text().contains("member, which cannot approve"));
    // a group is still a group: the id of a group is not a user's id
    e.bridge.handle_event(&cmd("-999", "1", "start", "")).await;
    assert!(e.last_text().contains("Group id: -999"));
}

#[tokio::test]
async fn approvers_get_every_approval_in_their_own_chat_by_the_level_they_may_approve_and_press_the_buttons_there(
) {
    let Some(e) = env().await else { return };
    people(
        &e,
        &[
            ("888", "team_approver"),
            ("889", "owner"),
            ("890", "member"),
            ("borntocontrol", "owner"), // a username is not an id: nothing can be sent to it
        ],
    )
    .await;
    let (id, hash) = awaiting(&e).await; // level 2
    e.bridge.announce_approvals().await;
    e.bridge.announce_approvals().await;
    assert_eq!(
        destinations(&e),
        vec!["-100", "888", "889"],
        "the group and the approvers, once, never a member or a username"
    );
    let p16 = &hash[..16];
    assert!(e
        .sent()
        .iter()
        .all(|m| m["buttons"][0]["data"] == format!("a:{id}:{p16}")));
    // pressed in the approver's own chat
    let press = |chat: &str, user: &str, verb: &str| json!({"kind": "button", "group": chat, "user": user, "user_name": "pat", "data": format!("{verb}:{id}:{p16}")});
    e.bridge.handle_event(&press("890", "890", "a")).await;
    assert!(
        e.last_text().starts_with("Not done"),
        "a member cannot approve: {}",
        e.last_text()
    );
    e.bridge.handle_event(&press("999", "999", "a")).await;
    assert!(
        e.last_text().contains("out of date"),
        "somebody who is not registered has no inbox: {}",
        e.last_text()
    );
    e.bridge.handle_event(&press("888", "889", "a")).await; // cannot happen on Telegram; must never approve
    assert_eq!(e.count("SELECT count(*) FROM approvals").await, 0);
    e.bridge.handle_event(&press("888", "888", "a")).await;
    assert!(
        e.last_text().contains("approved by pat"),
        "{}",
        e.last_text()
    );
    assert_eq!(
        e.count("SELECT count(*) FROM approvals WHERE approver = 'telegram:888' AND via = 'chat'")
            .await,
        1
    );
    // level 3 is the owner's alone
    sqlx::query("UPDATE tickets SET state = 'awaiting_approval', level = 3, plan_hash = repeat('cd', 32), approval_notified_hash = NULL")
        .execute(&e.pool)
        .await
        .unwrap();
    std::fs::remove_file(e.dir.path().join("state/sent.json")).unwrap();
    e.bridge.announce_approvals().await;
    assert_eq!(destinations(&e), vec!["-100", "889"], "{:?}", e.sent());
}

#[tokio::test]
async fn an_approval_that_reached_nobody_is_tried_again_but_not_at_every_round() {
    let Some(e) = env().await else { return };
    sqlx::query("DELETE FROM chat_groups")
        .execute(&e.pool)
        .await
        .unwrap();
    people(&e, &[("888", "owner")]).await;
    awaiting(&e).await;
    // the person never started the bot: Telegram refuses
    std::fs::write(e.dir.path().join("state/send_fails_888"), "").unwrap();
    e.bridge.announce_approvals().await;
    assert!(e.sent().is_empty());
    // they start it: the next round is held back for a while, so a refusal is not hammered
    std::fs::remove_file(e.dir.path().join("state/send_fails_888")).unwrap();
    e.bridge.announce_approvals().await;
    assert!(e.sent().is_empty(), "held back for five minutes");
    sqlx::query("UPDATE sync_state SET updated_at = now() - interval '10 minutes' WHERE key LIKE 'chat_inbox:%'")
        .execute(&e.pool)
        .await
        .unwrap();
    e.bridge.announce_approvals().await;
    assert_eq!(destinations(&e), vec!["888"]);
    e.bridge.announce_approvals().await;
    assert_eq!(e.sent().len(), 1, "and then it is done");
}

#[tokio::test]
async fn buttons_with_a_wrong_hash_a_wrong_ticket_or_from_another_groups_service_do_nothing() {
    let Some(e) = env().await else { return };
    let (id, hash) = awaiting(&e).await;
    sqlx::query("INSERT INTO principals (channel, ref, role) VALUES ('telegram', '888', 'owner')")
        .execute(&e.pool)
        .await
        .unwrap();
    let ev = |data: String| json!({"kind": "button", "group": "-100", "user": "888", "data": data});
    e.bridge
        .handle_event(&ev(format!("a:{id}:0000000000000000")))
        .await;
    assert!(e.last_text().contains("out of date"), "{}", e.last_text());
    e.bridge
        .handle_event(&ev(format!("a:{}:{}", id + 50, &hash[..16])))
        .await;
    assert!(e.last_text().contains("out of date"));
    e.bridge.handle_event(&ev("garbage".into())).await;
    e.bridge.handle_event(&ev(format!("a:{id}:ab"))).await; // prefix too short to bind to a plan
    assert_eq!(
        e.count("SELECT count(*) FROM tickets WHERE state = 'awaiting_approval'")
            .await,
        1
    );
}

#[tokio::test]
async fn the_group_that_reported_a_ticket_is_told_how_it_ended_once_per_outcome() {
    let Some(e) = env().await else { return };
    e.bridge
        .handle_event(&cmd("-100", "555", "task", "Fix the login page"))
        .await;
    let sent_before = e.sent().len();
    // nothing to announce while it is being worked on
    e.bridge.announce_outcomes().await;
    assert_eq!(e.sent().len(), sent_before);
    sqlx::query("UPDATE tickets SET state = 'merged'")
        .execute(&e.pool)
        .await
        .unwrap();
    e.bridge.announce_outcomes().await;
    e.bridge.announce_outcomes().await;
    assert_eq!(e.sent().len(), sent_before + 1, "announced once");
    assert!(
        e.last_text().contains("#100")
            && e.last_text().contains("merged into the development branch"),
        "{}",
        e.last_text()
    );
    sqlx::query("UPDATE tickets SET state = 'failed', last_error = 'CI failed twice'")
        .execute(&e.pool)
        .await
        .unwrap();
    e.bridge.announce_outcomes().await;
    assert!(
        e.last_text().contains("needs a person") && !e.last_text().contains("CI failed twice"),
        "{}",
        e.last_text()
    );
    // a ticket made some other way (no chat group) is never announced here
    sqlx::query("UPDATE tickets SET notify_ref = NULL, state = 'closed_done'")
        .execute(&e.pool)
        .await
        .unwrap();
    let n = e.sent().len();
    e.bridge.announce_outcomes().await;
    assert_eq!(e.sent().len(), n);
}

/// A ticket in the state `needs_info` with the reporter given, and the triage event that asked `questions`.
async fn asked(
    e: &Env,
    ext: &str,
    reporter: &str,
    notify: Option<&str>,
    questions: &[&str],
) -> i64 {
    let id: i64 = sqlx::query_scalar("INSERT INTO tickets (service_id, external_ref, state, title, reporter_ref, notify_ref) SELECT id, $1, 'needs_info', 'Delete a batch', $2, $3 FROM services RETURNING id")
        .bind(ext)
        .bind(reporter)
        .bind(notify)
        .fetch_one(&e.pool)
        .await
        .unwrap();
    ask_again(e, id, questions).await;
    id
}

async fn ask_again(e: &Env, id: i64, questions: &[&str]) {
    sqlx::query("INSERT INTO audit_events (actor, action, ticket_id, detail) VALUES ('orchestrator', 'ticket.triaged', $1, $2)")
        .bind(id)
        .bind(json!({"to": "needs_info", "level": 3, "questions": questions}))
        .execute(&e.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn the_owners_are_told_once_for_each_round_of_questions_about_a_ticket_made_in_the_console() {
    let Some(e) = env().await else { return };
    people(&e, &[("101", "owner"), ("202", "team_approver")]).await;
    let id = asked(
        &e,
        "9",
        "console:admin",
        None,
        &[
            "Delete for good or move to _backup?",
            "What about ignored documents?",
        ],
    )
    .await;
    // a ticket from a chat group, one made on GitHub and one answered already are not this message's business
    asked(
        &e,
        "10",
        "console:admin",
        Some("telegram:-100"),
        &["a chat group is told by the outcomes"],
    )
    .await;
    asked(&e, "11", "github:someone", None, &["its author has GitHub"]).await;
    let other: i64 = sqlx::query_scalar("INSERT INTO tickets (service_id, external_ref, state, reporter_ref) SELECT id, '12', 'developing', 'console:admin' FROM services RETURNING id")
        .fetch_one(&e.pool)
        .await
        .unwrap();
    assert!(other > 0);
    assert!(e.sent().is_empty());
    e.bridge.announce_questions().await;
    assert_eq!(
        destinations(&e),
        vec!["101"],
        "the owner only, not the team approver"
    );
    let text = e.last_text();
    assert!(
        text.contains("#9")
            && text.contains("Delete a batch")
            && text.contains("1. Delete for good or move to _backup?")
            && text.contains("2. What about ignored documents?")
            && text.contains(&format!("https://tasklane.example/tickets/{id}")),
        "{text}"
    );
    e.bridge.announce_questions().await;
    assert_eq!(e.sent().len(), 1, "told once");
    // answered, and the agent asks again: a new round is told, the old one is not told again
    sqlx::query("UPDATE tickets SET state = 'new' WHERE id = $1")
        .bind(id)
        .execute(&e.pool)
        .await
        .unwrap();
    e.bridge.announce_questions().await;
    assert_eq!(
        e.sent().len(),
        1,
        "nothing is asked while it is being planned"
    );
    sqlx::query("UPDATE tickets SET state = 'needs_info' WHERE id = $1")
        .bind(id)
        .execute(&e.pool)
        .await
        .unwrap();
    ask_again(&e, id, &["And what about the batches in progress?"]).await;
    e.bridge.announce_questions().await;
    assert_eq!(e.sent().len(), 2, "the second round is told");
    assert!(e
        .last_text()
        .contains("1. And what about the batches in progress?"));
    e.bridge.announce_questions().await;
    assert_eq!(e.sent().len(), 2);
}

#[tokio::test]
async fn a_question_on_a_ticket_made_through_a_developers_ai_tool_is_told_to_the_owners_too() {
    let Some(e) = env().await else { return };
    people(&e, &[("101", "owner")]).await;
    let id = asked(&e, "20", "mcp:github:alice", None, &["Which environment?"]).await;
    // a ticket its own author made on GitHub, with the same person's name, is not this message's business
    asked(&e, "21", "github:alice", None, &["its author has GitHub"]).await;
    e.bridge.announce_questions().await;
    assert_eq!(destinations(&e), vec!["101"]);
    let text = e.last_text();
    assert!(
        text.contains("#20")
            && text.contains("1. Which environment?")
            && text.contains(&format!("https://tasklane.example/tickets/{id}")),
        "{text}"
    );
    e.bridge.announce_questions().await;
    assert_eq!(e.sent().len(), 1, "told once");
}

#[tokio::test]
async fn with_no_owner_to_tell_the_ticket_counts_as_told() {
    let Some(e) = env().await else { return };
    let id = asked(&e, "9", "console:admin", None, &["Delete for good?"]).await;
    e.bridge.announce_questions().await;
    assert!(e.sent().is_empty(), "no owner is registered");
    let told: Option<String> =
        sqlx::query_scalar("SELECT notified_state FROM tickets WHERE id = $1")
            .bind(id)
            .fetch_one(&e.pool)
            .await
            .unwrap();
    assert!(
        told.is_some_and(|s| s.starts_with("needs_info:")),
        "there is nobody to try again for"
    );
    // an owner with no numeric Telegram id is nobody to write to either
    people(&e, &[("@someone", "owner")]).await;
    asked(&e, "10", "console:admin", None, &["And this?"]).await;
    e.bridge.announce_questions().await;
    assert!(e.sent().is_empty());
}

#[tokio::test]
async fn questions_that_reached_nobody_are_tried_again_but_not_at_every_round() {
    let Some(e) = env().await else { return };
    people(&e, &[("888", "owner")]).await;
    asked(&e, "9", "console:admin", None, &["Delete for good?"]).await;
    // the owner never started the bot: Telegram refuses
    std::fs::write(e.dir.path().join("state/send_fails_888"), "").unwrap();
    e.bridge.announce_questions().await;
    assert!(e.sent().is_empty());
    // they start it: the next round is held back for a while, so a refusal is not hammered
    std::fs::remove_file(e.dir.path().join("state/send_fails_888")).unwrap();
    e.bridge.announce_questions().await;
    assert!(e.sent().is_empty(), "held back for five minutes");
    sqlx::query("UPDATE sync_state SET updated_at = now() - interval '10 minutes' WHERE key LIKE 'chat_questions_try:%'")
        .execute(&e.pool)
        .await
        .unwrap();
    e.bridge.announce_questions().await;
    assert_eq!(destinations(&e), vec!["888"]);
    e.bridge.announce_questions().await;
    assert_eq!(e.sent().len(), 1, "and then it is done");
}

/// Drop the databases earlier test runs left behind (`tl_<kind>_<pid>_<n>`) whose test process is
/// gone, so a long-lived test Postgres does not fill up with thousands of them.
async fn drop_dead_test_databases(admin: &mut sqlx::PgConnection) {
    let names: Vec<String> =
        sqlx::query_scalar("SELECT datname FROM pg_database WHERE datname LIKE 'tl\\_%'")
            .fetch_all(&mut *admin)
            .await
            .unwrap_or_default();
    for n in names {
        let pid = n.split('_').nth(2).and_then(|p| p.parse::<u32>().ok());
        if let Some(pid) = pid {
            if !std::path::Path::new(&format!("/proc/{pid}")).exists() {
                let _ = sqlx::query(&format!("DROP DATABASE IF EXISTS \"{n}\" WITH (FORCE)"))
                    .execute(&mut *admin)
                    .await;
            }
        }
    }
}

#[tokio::test]
async fn an_approval_the_steward_is_still_reading_is_announced_after_it_has_answered() {
    let Some(e) = env().await else { return };
    let (id, _) = awaiting(&e).await;
    sqlx::query("INSERT INTO gc_runs (mode, scope, trigger, ticket_id, steward_status, steward_at) VALUES ('on', 'all', 'hourly', $1, 'pending', now())")
        .bind(id)
        .execute(&e.pool)
        .await
        .unwrap();
    e.bridge.announce_approvals().await;
    assert!(
        e.sent().is_empty(),
        "not while the steward reads: {:?}",
        e.sent()
    );
    sqlx::query("UPDATE gc_runs SET steward_status = 'done' WHERE ticket_id = $1")
        .bind(id)
        .execute(&e.pool)
        .await
        .unwrap();
    e.bridge.announce_approvals().await;
    assert_eq!(
        e.sent().len(),
        1,
        "announced once the comment is on the issue"
    );
}

#[tokio::test]
async fn a_review_that_never_finished_does_not_hide_the_approval_for_good() {
    let Some(e) = env().await else { return };
    let (id, _) = awaiting(&e).await;
    sqlx::query("INSERT INTO gc_runs (mode, scope, trigger, ticket_id, steward_status, steward_at) VALUES ('on', 'all', 'hourly', $1, 'pending', now() - interval '6 minutes')")
        .bind(id)
        .execute(&e.pool)
        .await
        .unwrap();
    e.bridge.announce_approvals().await;
    assert_eq!(e.sent().len(), 1);
}

fn edited(e: &Env) -> Vec<Value> {
    std::fs::read_to_string(e.dir.path().join("state/edited.json"))
        .map(|s| serde_json::from_str(&s).unwrap())
        .unwrap_or_default()
}

fn pressed(chat: &str, user: &str, verb: &str, id: i64, hash: &str, message: &str) -> Value {
    json!({"kind": "button", "group": chat, "user": user, "user_name": "pat", "message_id": message,
           "data": format!("{verb}:{id}:{}", &hash[..16])})
}

#[tokio::test]
async fn a_request_says_what_it_is_where_it_is_and_why_a_person_is_needed() {
    let Some(e) = env().await else { return };
    let (id, hash) = awaiting(&e).await;
    sqlx::query("UPDATE tickets SET plan_text = 'Rotate  the keys\nand  restart the worker', level_reasons = '[\"touches secrets\"]'")
        .execute(&e.pool)
        .await
        .unwrap();
    e.bridge.announce_approvals().await;
    let text = e.last_text();
    assert!(
        text.starts_with("🔔 Needs your approval\n\norg/repo #8\nRotate keys"),
        "{text}"
    );
    assert!(
        text.contains(
            "\n\n🟡 Level 2 · team approver or owner\nWhy: touches secrets\nFrom: GitHub issue\n\n"
        ),
        "the level, who may decide it, why and where from: {text}"
    );
    assert!(
        text.contains("\n\nRotate the keys and restart the worker"),
        "the plan is one tidy sentence: {text}"
    );
    assert!(
        text.contains(&format!("Details: https://tasklane.example/tickets/{id}")),
        "{text}"
    );
    assert!(
        !text.contains(&hash[..8]) && !text.contains(&format!("Ticket {id}")),
        "no hash or internal id: {text}"
    );
    // the same message in Telegram's HTML, with buttons a person can tell apart
    let sent = e.sent();
    let html = sent.last().unwrap()["html"].as_str().unwrap();
    assert!(
        html.starts_with("<b>🔔 Needs your approval</b>\n\n<b>org/repo #8</b>\nRotate keys"),
        "{html}"
    );
    assert!(
        html.contains(&format!(
            "<a href=\"https://tasklane.example/tickets/{id}\">Open the ticket</a>"
        )),
        "{html}"
    );
    assert!(!html.contains(&hash[..8]), "{html}");
    let labels: Vec<&str> = sent.last().unwrap()["buttons"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["label"].as_str().unwrap())
        .collect();
    assert_eq!(labels, ["✅ Approve", "❌ Reject"]);
    // a repository that asks before changing anything says that, instead of a risk
    sqlx::query("UPDATE tickets SET level_reasons = '[]', approval_notified_hash = NULL")
        .execute(&e.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE services SET mode = 'triage'")
        .execute(&e.pool)
        .await
        .unwrap();
    e.bridge.announce_approvals().await;
    assert!(
        e.last_text()
            .contains("Why: this repository asks before it changes anything\n"),
        "{}",
        e.last_text()
    );
}

#[tokio::test]
async fn a_request_tells_where_the_ticket_came_from() {
    let Some(e) = env().await else { return };
    awaiting(&e).await;
    for (reporter, platform, says) in [
        (
            Some("mcp:console:admin"),
            None,
            "From: AI tool (MCP) · admin",
        ),
        (Some("alert:wazuh"), None, "From: security alert · wazuh"),
        (Some("telegram:555"), None, "From: Telegram chat"),
        (Some("console:admin"), None, "From: console · admin"),
        (
            Some("webapp:42"),
            Some("webapp"),
            "From: app report · webapp",
        ),
        (None, None, "From: GitHub issue"),
    ] {
        sqlx::query("UPDATE tickets SET reporter_ref = $1, reporter_platform = $2, approval_notified_hash = NULL")
            .bind(reporter)
            .bind(platform)
            .execute(&e.pool)
            .await
            .unwrap();
        e.bridge.announce_approvals().await;
        assert!(e.last_text().contains(says), "{says}: {}", e.last_text());
    }
}

#[tokio::test]
async fn every_chat_gets_the_html_and_the_plain_text_and_what_a_person_wrote_cannot_become_markup()
{
    let Some(e) = env().await else { return };
    people(&e, &[("888", "owner"), ("889", "team_approver")]).await;
    awaiting(&e).await;
    sqlx::query("UPDATE tickets SET title = 'Fix <b>x</b> & y', plan_text = 'Read docs/status.md. Steps: (1) Run `<script>` and <i>wait</i> (2) Stop'")
        .execute(&e.pool)
        .await
        .unwrap();
    e.bridge.announce_approvals().await;
    let sent = e.sent();
    assert_eq!(destinations(&e), ["-100", "888", "889"], "{sent:?}");
    for m in &sent {
        let (text, html) = (m["text"].as_str().unwrap(), m["html"].as_str().unwrap());
        assert!(
            text.contains("Fix <b>x</b> & y"),
            "the plain text is as written: {text}"
        );
        assert!(
            html.contains("Fix &lt;b&gt;x&lt;/b&gt; &amp; y")
                && html.contains("<code>&lt;script&gt;</code>")
                && html.contains("and &lt;i&gt;wait&lt;/i&gt;"),
            "{html}"
        );
        assert!(html.contains("<code>docs/status.md</code>"), "{html}");
        assert!(
            !html.contains("<script>") && !html.contains("<b>x</b>") && !html.contains("<i>wait"),
            "{html}"
        );
        assert_eq!(m["buttons"].as_array().unwrap().len(), 2);
    }
    assert!(
        sent.windows(2)
            .all(|w| w[0]["html"] == w[1]["html"] && w[0]["text"] == w[1]["text"]),
        "one message, made once, goes to everyone"
    );
}

#[tokio::test]
async fn a_button_is_answered_on_the_message_it_was_pressed_on_and_nothing_new_is_sent() {
    let Some(e) = env().await else { return };
    people(&e, &[("888", "owner")]).await;
    let (id, hash) = awaiting(&e).await;
    e.bridge.announce_approvals().await;
    let before = e.sent().len();
    e.bridge
        .handle_event(&pressed("888", "888", "a", id, &hash, "55"))
        .await;
    assert_eq!(e.sent().len(), before, "no new message");
    let edits = edited(&e);
    assert_eq!(edits.len(), 1, "{edits:?}");
    assert_eq!(edits[0]["group"], "888");
    assert_eq!(edits[0]["message_id"], "55");
    let text = edits[0]["text"].as_str().unwrap();
    assert!(
        text.starts_with("✅ Approved by pat\n\norg/repo #8\nRotate keys"),
        "{text}"
    );
    assert!(
        text.ends_with("I will write here again when it is merged or when it needs you."),
        "{text}"
    );
    // the edit carries the HTML too, so the message keeps its looks when it is answered
    let html = edits[0]["html"].as_str().unwrap();
    assert!(
        html.starts_with("<b>✅ Approved by pat</b>\n\n<b>org/repo #8</b>")
            && html.ends_with(
                "<i>I will write here again when it is merged or when it needs you.</i>"
            ),
        "{html}"
    );
    assert!(edits[0].get("buttons").is_none(), "the buttons are gone");
    assert_eq!(
        e.count("SELECT count(*) FROM approvals WHERE approver = 'telegram:888' AND via = 'chat'")
            .await,
        1
    );
    // pressing it again (an old message, a second tap): the message says it was answered; nothing is approved twice
    e.bridge
        .handle_event(&pressed("888", "888", "a", id, &hash, "55"))
        .await;
    assert_eq!(e.count("SELECT count(*) FROM approvals").await, 1);
    assert!(
        edited(&e)[1]["text"]
            .as_str()
            .unwrap()
            .starts_with("Already answered\n\norg/repo #8"),
        "{:?}",
        edited(&e)
    );
    assert_eq!(e.sent().len(), before);
}

#[tokio::test]
async fn a_rejection_and_an_approval_in_a_group_do_not_promise_a_message_later() {
    let Some(e) = env().await else { return };
    people(&e, &[("888", "owner")]).await;
    let (id, hash) = awaiting(&e).await;
    e.bridge
        .handle_event(&pressed("-100", "888", "r", id, &hash, "7"))
        .await;
    let text = edited(&e)[0]["text"].as_str().unwrap().to_string();
    assert!(
        text.starts_with("❌ Rejected by pat\n\norg/repo #8"),
        "{text}"
    );
    assert!(!text.contains("write here again"), "{text}");
}

#[tokio::test]
async fn a_press_that_is_not_allowed_leaves_the_message_and_its_buttons_for_whoever_may_press() {
    let Some(e) = env().await else { return };
    let (id, hash) = awaiting(&e).await;
    people(&e, &[("890", "member")]).await;
    // in the group, a member presses: refused, and the message is not touched
    e.bridge
        .handle_event(&pressed("-100", "890", "a", id, &hash, "7"))
        .await;
    assert!(edited(&e).is_empty());
    assert!(e.last_text().starts_with("Not done"), "{}", e.last_text());
    // a button that does not match the plan any more loses its buttons
    e.bridge
        .handle_event(
            &json!({"kind": "button", "group": "-100", "user": "890", "message_id": "7",
                              "data": format!("a:{id}:0000000000000000")}),
        )
        .await;
    assert!(
        edited(&e)[0]["text"]
            .as_str()
            .unwrap()
            .contains("out of date"),
        "{:?}",
        edited(&e)
    );
}

#[tokio::test]
async fn when_a_message_cannot_be_edited_the_answer_is_sent_as_a_new_one() {
    let Some(e) = env().await else { return };
    people(&e, &[("888", "owner")]).await;
    let (id, hash) = awaiting(&e).await;
    std::fs::write(e.dir.path().join("state/edit_fails"), "").unwrap();
    e.bridge
        .handle_event(&pressed("888", "888", "a", id, &hash, "55"))
        .await;
    assert!(
        e.last_text().contains("org/repo #8 approved by pat"),
        "{}",
        e.last_text()
    );
}

#[tokio::test]
async fn an_approver_who_writes_to_the_bot_sees_what_waits_for_them_with_its_buttons() {
    let Some(e) = env().await else { return };
    people(&e, &[("888", "owner"), ("889", "team_approver")]).await;
    e.bridge.handle_event(&cmd("888", "888", "start", "")).await;
    assert!(
        e.last_text().contains("Nothing is waiting for you now."),
        "{}",
        e.last_text()
    );
    assert_eq!(e.sent().len(), 1);
    awaiting(&e).await; // level 2
    sqlx::query("INSERT INTO tickets (service_id, external_ref, state, level, plan_hash, title) SELECT id, '9', 'awaiting_approval', 3, repeat('cd', 32), 'Drop a table' FROM services")
        .execute(&e.pool)
        .await
        .unwrap();
    std::fs::remove_file(e.dir.path().join("state/sent.json")).unwrap();
    e.bridge.handle_event(&cmd("888", "888", "start", "")).await;
    let sent = e.sent();
    assert_eq!(sent.len(), 3, "the status, then the two requests: {sent:?}");
    assert!(
        sent[0]["text"]
            .as_str()
            .unwrap()
            .contains("Waiting for you now: 2."),
        "{}",
        sent[0]["text"]
    );
    assert!(sent[1]["text"].as_str().unwrap().contains("org/repo #8"));
    assert!(
        sent[2]["text"].as_str().unwrap().contains("org/repo #9")
            && sent[2]["buttons"][0]["data"].is_string(),
        "the newest is at the bottom, with its buttons: {sent:?}"
    );
    // a team approver is shown only what they may approve (up to level 2)
    std::fs::remove_file(e.dir.path().join("state/sent.json")).unwrap();
    e.bridge.handle_event(&cmd("889", "889", "start", "")).await;
    let sent = e.sent();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert!(sent[0]["text"]
        .as_str()
        .unwrap()
        .contains("Waiting for you now: 1."));
    assert!(sent[1]["text"].as_str().unwrap().contains("org/repo #8"));
}

#[tokio::test]
async fn the_person_who_approved_is_told_once_how_it_ended_and_nobody_else() {
    let Some(e) = env().await else { return };
    people(&e, &[("888", "owner"), ("889", "owner")]).await;
    let (id, hash) = awaiting(&e).await;
    e.bridge.announce_decided().await; // the first round only remembers where it is: it reads no history
    e.bridge
        .handle_event(&pressed("888", "888", "a", id, &hash, "55"))
        .await;
    let ended = |action: &'static str| {
        let pool = e.pool.clone();
        async move {
            sqlx::query("INSERT INTO audit_events (actor, action, ticket_id, detail) VALUES ('orchestrator', $1, $2, '{}')")
                .bind(action)
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }
    };
    let to_888 = |e: &Env| {
        e.sent()
            .iter()
            .filter(|m| m["group"] == "888" && m["text"].as_str().unwrap().starts_with("✅ Merged"))
            .count()
    };
    e.bridge.announce_decided().await;
    assert_eq!(
        to_888(&e),
        0,
        "nothing ended yet; the steps in between are not told"
    );
    ended("ticket.merged").await;
    e.bridge.announce_decided().await;
    e.bridge.announce_decided().await;
    assert_eq!(to_888(&e), 1, "once");
    let text = e.last_text();
    assert!(
        text.starts_with("✅ Merged\norg/repo #8\nRotate keys"),
        "{text}"
    );
    assert!(
        text.contains(&format!("https://tasklane.example/tickets/{id}")),
        "{text}"
    );
    assert!(
        e.sent().iter().all(|m| m["group"] != "889"),
        "somebody who did not approve it is not told: {:?}",
        e.sent()
    );
    ended("ticket.failed").await;
    e.bridge.announce_decided().await;
    assert!(
        e.last_text()
            .starts_with("⚠️ Stopped, and it needs a person\norg/repo #8"),
        "{}",
        e.last_text()
    );
    // an approval made in the console is not a Telegram chat to write to
    sqlx::query("UPDATE approvals SET approver = 'console:admin', via = 'console'")
        .execute(&e.pool)
        .await
        .unwrap();
    let before = e.sent().len();
    ended("ticket.merged").await;
    e.bridge.announce_decided().await;
    assert_eq!(e.sent().len(), before);
}

/// A ticket merged in the week that has ended, with what it cost: last Friday at midnight (UTC) is inside that week
/// whatever day the test runs.
async fn last_week(e: &Env) {
    let friday =
        "(date_trunc('week', now() AT TIME ZONE 'UTC') - interval '3 days') AT TIME ZONE 'UTC'";
    let t: i64 = sqlx::query_scalar(&format!("INSERT INTO tickets (service_id, external_ref, state, level, title, created_at, tokens_used) SELECT id, '21', 'merged', 1, 'Fix the footer', {friday} - interval '1 hour', 120000 FROM services RETURNING id"))
        .fetch_one(&e.pool)
        .await
        .unwrap();
    for (action, detail, before) in [
        ("ticket.created", "{}", "1 hour"),
        ("ticket.developing", "{}", "30 minutes"),
        (
            "ticket.decided",
            "{\"decision\": \"approve\"}",
            "50 minutes",
        ),
        ("ticket.merged", "{}", "0 seconds"),
    ] {
        sqlx::query(&format!("INSERT INTO audit_events (actor, action, ticket_id, detail, at) VALUES ('orchestrator', $1, $2, $3::jsonb, {friday} - $4::interval)"))
            .bind(action)
            .bind(t)
            .bind(detail)
            .bind(before)
            .execute(&e.pool)
            .await
            .unwrap();
    }
}

/// The week the weekly round has last reported, "" before the first round.
async fn weekly_cursor(e: &Env) -> String {
    sqlx::query_scalar("SELECT value FROM sync_state WHERE key = 'chat_weekly:telegram'")
        .fetch_optional(&e.pool)
        .await
        .unwrap()
        .unwrap_or_default()
}

/// Make the weekly round think the last report was long ago and no send was tried lately.
async fn rewind(e: &Env) {
    sqlx::query("UPDATE sync_state SET value = '2000-01-03' WHERE key = 'chat_weekly:telegram'")
        .execute(&e.pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM sync_state WHERE key = 'chat_weekly_try:telegram'")
        .execute(&e.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn an_owner_who_writes_report_is_sent_the_weeks_and_nobody_else_is() {
    let Some(e) = env().await else { return };
    people(&e, &[("888", "owner"), ("889", "team_approver")]).await;
    last_week(&e).await;
    e.bridge
        .handle_event(&cmd("888", "888", "report", ""))
        .await;
    let text = e.last_text();
    assert!(text.starts_with("Results by week"), "{text}");
    assert!(
        text.contains("(so far)\nNothing happened."),
        "this week has nothing yet: {text}"
    );
    assert!(
        text.contains("Merged 1 (1 on the first try), median 60 min to merge, 120k tokens a ticket. People approved 1 and rejected 0."),
        "{text}"
    );
    assert_eq!(e.sent().len(), 1);
    // a team approver and somebody who is not registered get what they always got, not the numbers
    e.bridge
        .handle_event(&cmd("889", "889", "report", ""))
        .await;
    assert!(
        e.last_text()
            .contains("You are registered as team approver"),
        "{}",
        e.last_text()
    );
    e.bridge
        .handle_event(&cmd("777", "777", "report", ""))
        .await;
    assert!(
        e.last_text().contains("Your Telegram id is 777"),
        "{}",
        e.last_text()
    );
    assert!(
        e.sent()
            .iter()
            .skip(1)
            .all(|m| !m["text"].as_str().unwrap().contains("Results by week")),
        "{:?}",
        e.sent()
    );
    // the owner is told where to find it, the team approver is not
    std::fs::remove_file(e.dir.path().join("state/sent.json")).unwrap();
    e.bridge.handle_event(&cmd("888", "888", "start", "")).await;
    assert!(e.last_text().contains("Send /report"), "{}", e.last_text());
    e.bridge.handle_event(&cmd("889", "889", "start", "")).await;
    assert!(!e.last_text().contains("/report"), "{}", e.last_text());
}

#[tokio::test]
async fn the_owners_are_sent_the_week_that_ended_once_and_only_when_it_had_work() {
    let Some(e) = env().await else { return };
    // an owner whose row is still a username, and a member, are not written to
    people(
        &e,
        &[
            ("888", "owner"),
            ("890", "owner"),
            ("@someone", "owner"),
            ("891", "member"),
        ],
    )
    .await;
    // the first round only remembers the week: a deploy on a Wednesday sends nothing old
    e.bridge.announce_weekly_after(0.0).await;
    assert!(e.sent().is_empty(), "{:?}", e.sent());
    let this_week = weekly_cursor(&e).await;
    assert!(!this_week.is_empty());
    // a new week begins and the last one had nothing in it: nothing is sent, and it is not looked at again
    rewind(&e).await;
    e.bridge.announce_weekly_after(0.0).await;
    assert!(e.sent().is_empty(), "a quiet week is not reported");
    assert_eq!(weekly_cursor(&e).await, this_week);
    // a week with work: both owners, once
    last_week(&e).await;
    rewind(&e).await;
    e.bridge.announce_weekly_after(0.0).await;
    assert_eq!(destinations(&e), vec!["888", "890"], "{:?}", e.sent());
    let text = e.last_text();
    assert!(
        text.starts_with("📊 Last week, ") && text.contains("Merged 1 (1 on the first try)"),
        "{text}"
    );
    e.bridge.announce_weekly_after(0.0).await;
    assert_eq!(e.sent().len(), 2, "once a week");
    assert_eq!(weekly_cursor(&e).await, this_week);
    // nobody reachable: tried again, but not at every round
    rewind(&e).await;
    for who in ["888", "890"] {
        std::fs::write(e.dir.path().join(format!("state/send_fails_{who}")), "").unwrap();
    }
    e.bridge.announce_weekly_after(0.0).await;
    assert_eq!(
        weekly_cursor(&e).await,
        "2000-01-03",
        "not told, so not done"
    );
    for who in ["888", "890"] {
        std::fs::remove_file(e.dir.path().join(format!("state/send_fails_{who}"))).unwrap();
    }
    e.bridge.announce_weekly_after(0.0).await;
    assert_eq!(e.sent().len(), 2, "held back for ten minutes");
    sqlx::query("UPDATE sync_state SET updated_at = now() - interval '11 minutes' WHERE key = 'chat_weekly_try:telegram'")
        .execute(&e.pool)
        .await
        .unwrap();
    e.bridge.announce_weekly_after(0.0).await;
    assert_eq!(e.sent().len(), 4);
    assert_eq!(weekly_cursor(&e).await, this_week);
}
