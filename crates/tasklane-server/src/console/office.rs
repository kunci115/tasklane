//! The office view of the live map: who is working on what right now, and where the tickets wait.
//! The page only draws; this module serves the data it draws from, in one small document.
//!
//! Read-only. What an agent is doing comes from the live log the engine already keeps for the ticket
//! page (`<data dir>/live/t<id>.jsonl`, scrubbed of secrets by the engine). Only the jobs running now
//! are looked at, and only the two ends of each log are read, so nothing here grows with the history
//! of the system.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Json, Response};
use serde_json::{json, Value};
use sqlx::Row;

use super::map::agent_for_job;
use super::{guard, AppState};

/// Longest text kept for one thing an agent did; the page cuts it again to fit its card.
const DOING_CHARS: usize = 110;
/// How much of the start of a log is read (to find when the run began) and of its end (to find what
/// it is doing now).
const HEAD_BYTES: usize = 1024;
const TAIL_BYTES: u64 = 8 * 1024;
/// Events of the log sent for each running job.
const LINES: usize = 4;
/// A log untouched for this long is not a run in progress, whatever its last line says (the rule of
/// the ticket page).
const FRESH_SECS: u64 = 90;
/// Tickets in these states are somewhere in the pipeline.
const ACTIVE: [&str; 14] = [
    "new",
    "needs_info",
    "duplicate_proposed",
    "triaged",
    "awaiting_approval",
    "queued",
    "developing",
    "rescoring",
    "pr_open",
    "ci_running",
    "reviewing",
    "merge_ready",
    "failed",
    "stopped",
];
/// At most this many pipeline tickets are sent.
const ACTIVE_LIMIT: i64 = 120;
/// A merge is announced for this many seconds after it happened.
const MERGED_SHOWN_SECS: f64 = 180.0;
/// Developer desks the page can draw.
const MAX_DESKS: i64 = 2;

/// A piece of log text as one short line: runs of blanks and control characters become one space and
/// it ends, with an ellipsis, on a character boundary.
/// Cost: O(n) in the length of the input, and the output never exceeds `max` characters.
pub(crate) fn tidy(text: &str, max: usize) -> String {
    let mut out = String::new();
    let mut chars = 0usize;
    let mut gap = false;
    for c in text.chars() {
        if c.is_whitespace() || c.is_control() {
            gap = chars > 0;
            continue;
        }
        if chars >= max {
            out.push('…');
            break;
        }
        if gap {
            out.push(' ');
            chars += 1;
            gap = false;
            if chars >= max {
                out.push('…');
                break;
            }
        }
        out.push(c);
        chars += 1;
    }
    out
}

/// What one live log says: when the run began and what the agent did last.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Peek {
    /// Seconds since the epoch of the first event of the log.
    pub started: Option<f64>,
    /// The last things the agent said or did, oldest first.
    pub lines: Vec<Value>,
    /// True while the log is being written: it has not ended and it moved a moment ago.
    pub live: bool,
}

/// Reads the two ends of a live log and nothing between them. A missing or unreadable file is an
/// empty answer, never an error; a line cut by the window or half written is skipped.
/// Cost: O(HEAD_BYTES + TAIL_BYTES), that is O(1), however long the log grows.
pub(crate) fn peek(path: &Path) -> Peek {
    let Ok(mut f) = std::fs::File::open(path) else {
        return Peek::default();
    };
    let Ok(meta) = f.metadata() else {
        return Peek::default();
    };
    let age = meta
        .modified()
        .ok()
        .and_then(|m| m.elapsed().ok())
        .map_or(u64::MAX, |d| d.as_secs());
    // the first line says when the run began
    let mut head = vec![0u8; HEAD_BYTES];
    let n = f.read(&mut head).unwrap_or(0);
    head.truncate(n);
    let started = head
        .split(|b| *b == b'\n')
        .next()
        .and_then(|l| serde_json::from_slice::<Value>(l).ok())
        .and_then(|v| v["at"].as_f64());
    // the end says what it does now
    let cut = meta.len() > TAIL_BYTES;
    let mut raw = Vec::new();
    let read = if cut {
        f.seek(SeekFrom::Start(meta.len() - TAIL_BYTES))
            .and_then(|_| f.take(TAIL_BYTES).read_to_end(&mut raw))
    } else {
        f.seek(SeekFrom::Start(0))
            .and_then(|_| f.read_to_end(&mut raw))
    };
    if read.is_err() {
        return Peek {
            started,
            ..Peek::default()
        };
    }
    let text = String::from_utf8_lossy(&raw);
    let mut rows = text.lines();
    if cut {
        rows.next(); // the window starts in the middle of a line
    }
    let events: Vec<Value> = rows
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(Value::is_object)
        .collect();
    let last_kind = events
        .last()
        .and_then(|e| e["kind"].as_str())
        .unwrap_or("end");
    let said: Vec<&Value> = events
        .iter()
        .filter(|e| matches!(e["kind"].as_str(), Some("tool" | "say")))
        .collect();
    let lines: Vec<Value> = said[said.len().saturating_sub(LINES)..]
        .iter()
        .map(|e| {
            json!({
                "kind": e["kind"],
                "tool": tidy(e["tool"].as_str().unwrap_or(""), 40),
                "text": tidy(e["text"].as_str().unwrap_or(""), DOING_CHARS),
            })
        })
        .collect();
    Peek {
        started,
        lines,
        live: last_kind != "end" && age < FRESH_SECS,
    }
}

/// Where the engine writes the live log of a ticket's run (the numeric id only, as the ticket page does).
fn live_path(data_dir: &Path, ticket: i64) -> PathBuf {
    data_dir.join("live").join(format!("t{ticket}.jsonl"))
}

/// How many developer desks to draw: the number of developers that may run at once, within what the page can show.
/// Cost: O(1).
pub(crate) fn dev_desks(max_dev: i64) -> i64 {
    max_dev.clamp(1, MAX_DESKS)
}

/// `GET /map/office`: everything the office view needs, in one small document: who is working on what
/// (with the last few things each agent did), the tickets in the pipeline, the merges of the last
/// minutes and how many merged in a day. Hidden repositories are left out, as on the other map.
/// Cost per request: O(R + A + M) database rows and O(R · (HEAD_BYTES + TAIL_BYTES)) file bytes, where
/// R is the number of jobs running now (at most the workers), A the tickets in the pipeline (at most
/// `ACTIVE_LIMIT`) and M the merges of the last minutes. All of it reads through an index, and none of it
/// grows with the history of the system.
pub async fn snapshot(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(r) = guard(&st, &headers).await {
        return r;
    }
    let pool = st.orch.pool();
    let paused = st.orch.is_paused().await.unwrap_or(false);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64());
    // the repositories kept off the map: the list in the code and the ones hidden with the button
    let mut hidden = super::repos::hidden_repos();
    hidden.extend(
        sqlx::query_scalar::<_, String>("SELECT external_id FROM services WHERE hidden")
            .fetch_all(pool)
            .await
            .unwrap_or_default(),
    );

    let running = sqlx::query(
        "SELECT j.kind, t.id, t.external_ref, t.state, t.level, coalesce(t.title, '#' || t.external_ref) AS title, s.external_id AS repo
         FROM jobs j JOIN tickets t ON t.id = j.ticket_id JOIN services s ON s.id = t.service_id
         WHERE j.status = 'running' AND NOT (s.hidden OR s.external_id = ANY($1)) ORDER BY j.id",
    )
    .bind(&hidden)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    // only the agents that think write a log; the others (CI, pull request and merge) have none
    let mut paths: Vec<Option<PathBuf>> = vec![];
    let mut jobs = vec![];
    for r in &running {
        let kind: String = r.get("kind");
        let Some(agent) = agent_for_job(&kind) else {
            continue;
        };
        let id: i64 = r.get("id");
        paths.push(
            matches!(agent, "triage" | "develop" | "review")
                .then(|| live_path(&st.orch.config().data_dir, id)),
        );
        jobs.push((agent, kind, r));
    }
    let peeks: Vec<Peek> = tokio::task::spawn_blocking(move || {
        paths
            .iter()
            .map(|p| p.as_deref().map(peek).unwrap_or_default())
            .collect()
    })
    .await
    .unwrap_or_default();
    let mut busy: Vec<Value> = jobs
        .iter()
        .zip(peeks.iter())
        .map(|((agent, kind, r), pk)| {
            json!({
                "agent": agent, "kind": kind,
                "ticket": r.get::<i64, _>("id"), "repo": r.get::<String, _>("repo"),
                "ref": r.get::<String, _>("external_ref"), "title": r.get::<String, _>("title"),
                "state": r.get::<String, _>("state"), "level": r.get::<Option<i16>, _>("level"),
                "secs": if pk.live { pk.started.map(|s| (now - s).max(0.0) as i64) } else { None },
                "doing": if pk.live { pk.lines.last().cloned() } else { None },
                "lines": if pk.live { pk.lines.clone() } else { vec![] },
            })
        })
        .collect();
    // reviews of pull requests run from the console have no ticket
    busy.extend(super::pulls::busy_reviews(&st).into_iter().filter(|b| {
        let repo = b["pull"]
            .as_str()
            .and_then(|p| p.split('#').next())
            .unwrap_or("");
        !hidden.iter().any(|h| h == repo)
    }));

    let active: Vec<String> = ACTIVE.iter().map(|s| (*s).to_string()).collect();
    let tickets = sqlx::query(
        "SELECT t.id, s.external_id AS repo, t.external_ref, coalesce(t.title, '#' || t.external_ref) AS title, t.state, t.level
         FROM tickets t JOIN services s ON s.id = t.service_id
         WHERE t.state = ANY($1) AND NOT s.archived AND NOT (s.hidden OR s.external_id = ANY($2))
         ORDER BY t.id DESC LIMIT $3",
    )
    .bind(&active)
    .bind(&hidden)
    .bind(ACTIVE_LIMIT)
    .fetch_all(pool)
    .await
    .unwrap_or_default()
    .into_iter()
    .map(|r| {
        json!({
            "id": r.get::<i64, _>("id"), "repo": r.get::<String, _>("repo"),
            "ref": r.get::<String, _>("external_ref"), "title": r.get::<String, _>("title"),
            "state": r.get::<String, _>("state"), "level": r.get::<Option<i16>, _>("level"),
        })
    })
    .collect::<Vec<_>>();

    let merged = sqlx::query(
        "SELECT t.id, s.external_id AS repo, t.external_ref, coalesce(t.title, '#' || t.external_ref) AS title, t.level,
                extract(epoch FROM now() - a.at)::bigint AS secs
         FROM audit_events a JOIN tickets t ON t.id = a.ticket_id JOIN services s ON s.id = t.service_id
         WHERE a.action = 'ticket.merged' AND a.at > now() - make_interval(secs => $1)
           AND NOT (s.hidden OR s.external_id = ANY($2))
         ORDER BY a.id DESC LIMIT 10",
    )
    .bind(MERGED_SHOWN_SECS)
    .bind(&hidden)
    .fetch_all(pool)
    .await
    .unwrap_or_default()
    .into_iter()
    .map(|r| {
        json!({
            "id": r.get::<i64, _>("id"), "repo": r.get::<String, _>("repo"),
            "ref": r.get::<String, _>("external_ref"), "title": r.get::<String, _>("title"),
            "level": r.get::<Option<i16>, _>("level"), "secs": r.get::<i64, _>("secs"),
        })
    })
    .collect::<Vec<_>>();
    let merged_24h: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_events a JOIN tickets t ON t.id = a.ticket_id JOIN services s ON s.id = t.service_id
         WHERE a.action = 'ticket.merged' AND a.at > now() - interval '24 hours' AND NOT (s.hidden OR s.external_id = ANY($1))",
    )
    .bind(&hidden)
    .fetch_one(pool)
    .await
    .unwrap_or(0);

    Json(json!({
        "now": now as i64,
        "paused": paused,
        "desks": {"develop": dev_desks(st.orch.config().max_dev_parallel)},
        "busy": busy,
        "tickets": tickets,
        "merged": merged,
        "merged_24h": merged_24h,
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;
    use std::time::Duration;

    fn log(dir: &Path, lines: &[&str]) -> PathBuf {
        let p = dir.join("t1.jsonl");
        let mut body = String::new();
        for l in lines {
            let _ = writeln!(body, "{l}");
        }
        std::fs::write(&p, body).unwrap();
        p
    }

    #[test]
    fn text_becomes_one_short_line_cut_on_a_character_boundary() {
        assert_eq!(tidy("a \n\t  b", 10), "a b");
        assert_eq!(tidy("  leading and trailing  ", 40), "leading and trailing");
        assert_eq!(tidy(&"x".repeat(200), 5), "xxxxx…");
        assert_eq!(tidy("日本語日本語", 3), "日本語…");
        assert_eq!(tidy("\u{7}\u{1b}[31mred", 40), "[31mred");
        assert_eq!(tidy("", 5), "");
    }

    #[test]
    fn a_log_that_is_not_there_is_an_empty_answer() {
        assert_eq!(peek(Path::new("/nonexistent/t1.jsonl")), Peek::default());
    }

    #[test]
    fn a_running_log_gives_the_start_the_last_lines_and_says_it_is_live() {
        let d = tempfile::tempdir().unwrap();
        let p = log(
            d.path(),
            &[
                r#"{"at": 1000.5, "kind": "start", "text": "", "role": "dev"}"#,
                r#"{"at": 1001.0, "kind": "say", "text": "I will look at   the footer"}"#,
                r#"{"at": 1002.0, "kind": "tool", "text": "src/footer.php", "tool": "Read"}"#,
                r#"{"at": 1003.0, "kind": "out", "text": "<?php echo 1;"}"#,
                r#"{"at": 1004.0, "kind": "tool", "text": "src/footer.php", "tool": "Edit"}"#,
                r#"{"at": 1005.0, "kind": "tool", "text": "npm test", "tool": "Bash"}"#,
                r#"{"at": 1006.0, "kind": "tool", "text": "php -l a.php", "tool": "Bash"}"#,
            ],
        );
        let pk = peek(&p);
        assert!(pk.live);
        assert_eq!(pk.started, Some(1000.5));
        assert_eq!(
            pk.lines.len(),
            LINES,
            "only the last few, tool output left out"
        );
        assert_eq!(pk.lines.last().unwrap()["tool"], "Bash");
        assert_eq!(pk.lines.last().unwrap()["text"], "php -l a.php");
        assert_eq!(pk.lines[0]["tool"], "Read");
    }

    #[test]
    fn a_log_that_ended_or_went_quiet_is_not_a_run_in_progress() {
        let d = tempfile::tempdir().unwrap();
        let p = log(
            d.path(),
            &[
                r#"{"at": 1.0, "kind": "start", "text": ""}"#,
                r#"{"at": 2.0, "kind": "tool", "text": "x", "tool": "Read"}"#,
                r#"{"at": 3.0, "kind": "end", "text": "ok"}"#,
            ],
        );
        assert!(!peek(&p).live, "it has ended");
        let p = log(
            d.path(),
            &[
                r#"{"at": 1.0, "kind": "start", "text": ""}"#,
                r#"{"at": 2.0, "kind": "tool", "text": "x", "tool": "Read"}"#,
            ],
        );
        assert!(peek(&p).live);
        std::fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(FRESH_SECS + 60))
            .unwrap();
        assert!(!peek(&p).live, "nothing was written for a while");
    }

    #[test]
    fn a_long_log_is_read_at_its_two_ends_only() {
        let d = tempfile::tempdir().unwrap();
        let mut lines = vec![r#"{"at": 50.0, "kind": "start", "text": ""}"#.to_string()];
        for i in 0..400 {
            lines.push(format!(
                r#"{{"at": {}.0, "kind": "tool", "text": "file {i} {}", "tool": "Read"}}"#,
                100 + i,
                "pad ".repeat(10)
            ));
        }
        lines.push(r#"{"at": 999.0, "kind": "tool", "text": "last one", "tool": "Edit"}"#.into());
        // and a line still being written
        let mut body = lines.join("\n");
        body.push_str("\n{\"at\": 1000.0, \"kind\": \"tool\", \"text\": \"half wri");
        let p = d.path().join("t1.jsonl");
        std::fs::write(&p, &body).unwrap();
        assert!(body.len() as u64 > TAIL_BYTES * 2, "the test log is long");
        let pk = peek(&p);
        assert_eq!(pk.started, Some(50.0));
        assert!(pk.live);
        assert_eq!(pk.lines.last().unwrap()["text"], "last one");
        assert_eq!(pk.lines.len(), LINES);
    }

    #[test]
    fn developer_desks_follow_how_many_may_run_but_stay_within_what_the_page_draws() {
        assert_eq!(dev_desks(0), 1);
        assert_eq!(dev_desks(2), 2);
        assert_eq!(dev_desks(40), MAX_DESKS);
    }
}
