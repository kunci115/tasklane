//! D4: the daily operations report.
//!
//! Once a day, on the first tick of the leader after `TASKLANE_REPORT_HOUR` (server time) and only with
//! `TASKLANE_OPS_REPO` set and `TASKLANE_STEWARD=on`, the orchestrator gathers facts with plain queries, lets the
//! steward turn them into text (what is fine, what needs a person, what looks odd), opens ONE issue
//! "Operations report <date>" in the operations repository and closes the earlier ones.
//!
//! For each anomaly the steward flags under one of the keys the orchestrator offered (it cannot invent a key),
//! and for which no follow-up issue is still open, one follow-up issue is opened with the evidence; at most three a day.
//! The key is stored in `ops_followups`, so the same problem on the next day does not get a second issue.
//! Tickets of hidden repositories (the console's `HIDDEN_REPOS`, `services.hidden`) are left out of every count.
//!
//! If the issue cannot be opened the failure is recorded and the next try is 15 minutes later at the earliest.

use serde_json::{json, Value};
use sqlx::Row;

use super::{bullets, marked, plain, Answer, Ask};
use crate::gc::disk::free_bytes;
use crate::gc::level::{date_of, gb};
use crate::Orchestrator;

/// At most this many follow-up issues a day.
pub const MAX_FOLLOWUPS: i64 = 3;
/// A retry after a failed attempt waits at least this long.
const RETRY_MINUTES: i64 = 15;
/// A job that has waited this long is worth a follow-up.
const OLDEST_JOB_SECS: i64 = 2 * 3600;
/// A ticket in one state longer than this is "stuck".
const STUCK_DAYS: i64 = 3;
/// How many tickets of each kind the facts name.
const LISTED: i64 = 10;

/// What happened on a tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportOutcome {
    /// The steward or the operations repository is not set up.
    Off,
    /// Before the report hour.
    NotYet,
    /// Today's report exists already, or a failed attempt is not yet 15 minutes old.
    Waiting,
    /// The issue was opened: its reference.
    Opened(String),
    /// The attempt failed; the reason is recorded and the next try is later.
    Failed(String),
}

/// A problem the facts show, that the steward may flag by its key and that then gets an issue of its own.
#[derive(Debug, Clone)]
pub(crate) struct Candidate {
    pub key: String,
    pub title: String,
    pub evidence: String,
}

fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn hours(secs: i64) -> String {
    if secs >= 86_400 {
        format!("{:.1} days", secs as f64 / 86_400.0)
    } else if secs >= 3600 {
        format!("{:.1} hours", secs as f64 / 3600.0)
    } else {
        format!("{} min", secs / 60)
    }
}

/// The day and hour on the server's clock (`date`, so the host's time zone counts); UTC if `date` is not there.
pub async fn server_now() -> (String, u32) {
    if let Ok(out) = tokio::process::Command::new("date")
        .arg("+%F %H")
        .output()
        .await
    {
        let s = String::from_utf8_lossy(&out.stdout);
        if let Some((d, h)) = s.trim().split_once(' ') {
            if let (true, Ok(h)) = (d.len() == 10, h.parse::<u32>()) {
                return (d.to_string(), h);
            }
        }
    }
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    (date_of(secs), ((secs % 86_400) / 3600) as u32)
}

impl Orchestrator {
    /// One tick of the leader's report loop, on the server's clock.
    pub async fn report_tick(&self) -> ReportOutcome {
        if !self.steward_on() || self.cfg.gc.ops_repo.is_none() {
            return ReportOutcome::Off;
        }
        let (day, hour) = server_now().await;
        self.report_tick_at(&day, hour).await
    }

    /// The same for a given day (`YYYY-MM-DD`) and hour; the tests use it.
    pub async fn report_tick_at(&self, day: &str, hour: u32) -> ReportOutcome {
        let Some(repo) = self.cfg.gc.ops_repo.clone().filter(|_| self.steward_on()) else {
            return ReportOutcome::Off;
        };
        if hour < self.cfg.steward.report_hour {
            return ReportOutcome::NotYet;
        }
        // earlier reports that are still open are closed (their own retry spacing applies)
        self.report_close_old(day).await;
        let claimed = async {
            sqlx::query("INSERT INTO ops_reports (day) VALUES ($1::text::date) ON CONFLICT (day) DO NOTHING")
                .bind(day)
                .execute(&self.pool)
                .await?;
            // one daemon at a time: whoever sets the attempt time wins; a failed attempt waits 15 minutes
            sqlx::query_scalar::<_, i32>(
                "UPDATE ops_reports SET attempts = attempts + 1, last_attempt_at = now()
                 WHERE day = $1::text::date AND issue_ref IS NULL
                   AND (last_attempt_at IS NULL OR last_attempt_at < now() - make_interval(mins => $2))
                 RETURNING attempts",
            )
            .bind(day)
            .bind(RETRY_MINUTES as i32)
            .fetch_optional(&self.pool)
            .await
        }
        .await;
        match claimed {
            Ok(Some(_)) => {}
            Ok(None) => return ReportOutcome::Waiting,
            Err(e) => return ReportOutcome::Failed(e.to_string()),
        }
        match self.report_make(day, &repo).await {
            Ok(issue) => {
                self.report_close_old(day).await;
                ReportOutcome::Opened(issue)
            }
            Err(why) => {
                let why = clip(&why, 500);
                eprintln!("ops report {day}: {why}");
                let _ = sqlx::query(
                    "UPDATE ops_reports SET last_error = $2 WHERE day = $1::text::date",
                )
                .bind(day)
                .bind(&why)
                .execute(&self.pool)
                .await;
                ReportOutcome::Failed(why)
            }
        }
    }

    /// The facts and the problems they show. Plain queries; nothing here asks a model.
    pub(crate) async fn report_facts(
        &self,
        day: &str,
    ) -> Result<(Value, Vec<Candidate>), sqlx::Error> {
        let pool = &self.pool;
        let hidden = &self.cfg.hidden_repos;
        let mut cands: Vec<Candidate> = vec![];

        // disk and the watermark state
        let gc = &self.cfg.gc;
        let free = free_bytes(&self.gc_df_path()).await;
        let state = free
            .map(|f| gc.live.observe(f, &gc.marks))
            .unwrap_or_else(|| gc.live.state());
        let disk = json!({"free_bytes": free, "state": state.as_str(),
            "marks": {"soft": gc.marks.soft, "hard": gc.marks.hard, "critical": gc.marks.critical}});
        if state.as_str() != "ok" {
            cands.push(Candidate {
                key: "disk-low".into(),
                title: format!("Free disk space is at the {} mark", state.as_str()),
                evidence: format!(
                    "Free space is {} and the disk state is {}.",
                    free.map(gb).unwrap_or_else(|| "unknown".into()),
                    state.as_str()
                ),
            });
        }

        // the last cleanup passes
        let passes = sqlx::query(
            "SELECT to_char(started_at, 'YYYY-MM-DD HH24:MI') AS at, status, trigger, level, planned_count::bigint AS items,
                    planned_bytes, deleted_bytes, failed_count::bigint AS failed, (started_at > now() - interval '24 hours') AS recent
             FROM gc_runs ORDER BY id DESC LIMIT 5",
        )
        .fetch_all(pool)
        .await?;
        let mut bad_pass = None;
        let last: Vec<Value> = passes
            .iter()
            .map(|r| {
                let status: String = r.get("status");
                if bad_pass.is_none()
                    && r.get::<bool, _>("recent")
                    && matches!(status.as_str(), "failed" | "partial" | "refused")
                {
                    bad_pass = Some(format!(
                        "The cleanup pass of {} ended as {status}.",
                        r.get::<String, _>("at")
                    ));
                }
                json!({"at": r.get::<String, _>("at"), "status": status, "trigger": r.get::<String, _>("trigger"),
                       "level": r.get::<Option<i16>, _>("level"), "planned_items": r.get::<i64, _>("items"),
                       "planned_bytes": r.get::<i64, _>("planned_bytes"), "deleted_bytes": r.get::<i64, _>("deleted_bytes"),
                       "failed_items": r.get::<i64, _>("failed")})
            })
            .collect();
        if let Some(evidence) = bad_pass {
            cands.push(Candidate {
                key: "cleanup-failed".into(),
                title: "A disk cleanup pass did not finish".into(),
                evidence,
            });
        }

        // restarts, drains and leader changes, if anything recorded them
        let events: Vec<Value> = sqlx::query(
            "SELECT action, to_char(at, 'YYYY-MM-DD HH24:MI') AS at, detail FROM audit_events
             WHERE at > now() - interval '24 hours'
               AND (action LIKE 'drain%' OR action LIKE 'shutdown%' OR action LIKE 'leader%' OR action LIKE 'daemon.%')
             ORDER BY id DESC LIMIT 10",
        )
        .fetch_all(pool)
        .await?
        .iter()
        .map(|r| json!({"action": r.get::<String, _>("action"), "at": r.get::<String, _>("at"), "detail": r.get::<Value, _>("detail")}))
        .collect();
        let plugin_errors: Vec<Value> = sqlx::query(
            "SELECT action, count(*)::bigint AS n FROM audit_events
             WHERE at > now() - interval '24 hours' AND (action LIKE 'plugin.%' OR action LIKE '%.plugin_error')
             GROUP BY action ORDER BY n DESC LIMIT 10",
        )
        .fetch_all(pool)
        .await?
        .iter()
        .map(|r| json!({"action": r.get::<String, _>("action"), "count": r.get::<i64, _>("n")}))
        .collect();
        if !plugin_errors.is_empty() {
            cands.push(Candidate {
                key: "plugin-errors".into(),
                title: "Plug-in errors in the last 24 hours".into(),
                evidence: format!("Recorded in the audit log: {}.", json!(plugin_errors)),
            });
        }

        // jobs waiting, and how long the oldest has (hidden repositories are not counted)
        let jobs = sqlx::query(
            "SELECT count(*)::bigint AS n,
                    coalesce(max(extract(epoch FROM now() - j.run_after)), 0)::bigint AS oldest,
                    (array_agg(j.kind ORDER BY j.run_after))[1] AS kind,
                    (array_agg(t.id ORDER BY j.run_after))[1] AS ticket
             FROM jobs j JOIN tickets t ON t.id = j.ticket_id JOIN services s ON s.id = t.service_id
             WHERE j.status = 'queued' AND j.run_after <= now()
               AND NOT (s.hidden OR s.external_id = ANY($1))",
        )
        .bind(hidden)
        .fetch_one(pool)
        .await?;
        let (waiting, oldest): (i64, i64) = (jobs.get("n"), jobs.get("oldest"));
        let oldest_kind: Option<String> = jobs.get("kind");
        if waiting > 0 && oldest >= OLDEST_JOB_SECS {
            cands.push(Candidate {
                key: "oldest-job-waiting".into(),
                title: "A job has been waiting for hours".into(),
                evidence: format!(
                    "{waiting} job(s) wait; the oldest, a {} job (ticket {}), has waited {}.",
                    oldest_kind.clone().unwrap_or_default(),
                    jobs.get::<Option<i64>, _>("ticket").unwrap_or(0),
                    hours(oldest)
                ),
            });
        }

        // runs that gave up in the last 24 hours (the ticket failed), and tickets that are failed now
        let gave_up = sqlx::query(
            "SELECT t.id, s.external_id, t.external_ref, coalesce(a.detail->>'reason', '') AS reason
             FROM audit_events a JOIN tickets t ON t.id = a.ticket_id JOIN services s ON s.id = t.service_id
             WHERE a.action = 'ticket.failed' AND a.at > now() - interval '24 hours'
               AND NOT (s.hidden OR s.external_id = ANY($1))
             ORDER BY a.id DESC LIMIT $2",
        )
        .bind(hidden)
        .bind(LISTED)
        .fetch_all(pool)
        .await?;
        let gave_up_n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events a JOIN tickets t ON t.id = a.ticket_id JOIN services s ON s.id = t.service_id
             WHERE a.action = 'ticket.failed' AND a.at > now() - interval '24 hours'
               AND NOT (s.hidden OR s.external_id = ANY($1))",
        )
        .bind(hidden)
        .fetch_one(pool)
        .await?;
        let failed = sqlx::query(
            "SELECT t.id, s.external_id, t.external_ref, coalesce(t.last_error, '') AS err,
                    (extract(epoch FROM now() - t.updated_at) / 86400)::float8 AS days
             FROM tickets t JOIN services s ON s.id = t.service_id
             WHERE t.state = 'failed' AND NOT s.archived AND NOT (s.hidden OR s.external_id = ANY($1))
             ORDER BY t.updated_at DESC LIMIT $2",
        )
        .bind(hidden)
        .bind(LISTED)
        .fetch_all(pool)
        .await?;
        let failed_n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM tickets t JOIN services s ON s.id = t.service_id
             WHERE t.state = 'failed' AND NOT s.archived AND NOT (s.hidden OR s.external_id = ANY($1))",
        )
        .bind(hidden)
        .fetch_one(pool)
        .await?;
        for r in &failed {
            let (id, svc, rf): (i64, String, String) =
                (r.get("id"), r.get("external_id"), r.get("external_ref"));
            cands.push(Candidate {
                key: format!("failed:{id}"),
                title: format!("{svc}#{rf} is stopped and needs a person"),
                evidence: format!(
                    "Ticket {id} ({svc}#{rf}) is failed since {:.1} days. Last error: {}",
                    r.get::<f64, _>("days"),
                    clip(&r.get::<String, _>("err"), 300)
                ),
            });
        }
        let stuck = sqlx::query(
            "SELECT t.id, s.external_id, t.external_ref, t.state,
                    (extract(epoch FROM now() - t.updated_at) / 86400)::float8 AS days
             FROM tickets t JOIN services s ON s.id = t.service_id
             WHERE t.state NOT IN ('merged', 'failed', 'closed_done', 'closed_rejected', 'closed_stale', 'closed_duplicate')
               AND t.updated_at < now() - make_interval(days => $2) AND NOT s.archived
               AND NOT (s.hidden OR s.external_id = ANY($1))
             ORDER BY t.updated_at LIMIT $3",
        )
        .bind(hidden)
        .bind(STUCK_DAYS as i32)
        .bind(LISTED)
        .fetch_all(pool)
        .await?;
        let stuck_n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM tickets t JOIN services s ON s.id = t.service_id
             WHERE t.state NOT IN ('merged', 'failed', 'closed_done', 'closed_rejected', 'closed_stale', 'closed_duplicate')
               AND t.updated_at < now() - make_interval(days => $2) AND NOT s.archived
               AND NOT (s.hidden OR s.external_id = ANY($1))",
        )
        .bind(hidden)
        .bind(STUCK_DAYS as i32)
        .fetch_one(pool)
        .await?;
        for r in &stuck {
            let (id, svc, rf, st): (i64, String, String, String) = (
                r.get("id"),
                r.get("external_id"),
                r.get("external_ref"),
                r.get("state"),
            );
            cands.push(Candidate {
                key: format!("stuck:{id}"),
                title: format!("{svc}#{rf} has been {st} for days"),
                evidence: format!(
                    "Ticket {id} ({svc}#{rf}) has been in the state {st} for {:.1} days.",
                    r.get::<f64, _>("days")
                ),
            });
        }
        let by_state: Vec<(String, i64)> = sqlx::query_as(
            "SELECT t.state, count(*)::bigint FROM tickets t JOIN services s ON s.id = t.service_id
             WHERE NOT s.archived AND NOT (s.hidden OR s.external_id = ANY($1))
               AND (t.state NOT LIKE 'closed_%' AND t.state <> 'merged')
             GROUP BY t.state ORDER BY t.state",
        )
        .bind(hidden)
        .fetch_all(pool)
        .await?;

        let facts = json!({
            "mode": "report",
            "day": day,
            "disk": disk,
            "last_cleanup_passes": last,
            "restarts_and_leader_changes": if events.is_empty() {
                json!("none recorded (this version keeps no audit event for a restart or a change of leader)")
            } else { json!(events) },
            "jobs_waiting": {"count": waiting, "oldest_age_secs": oldest, "oldest_kind": oldest_kind},
            "gave_up_last_24h": {"count": gave_up_n, "tickets": gave_up.iter().map(|r| json!({
                "ticket": r.get::<i64, _>("id"), "ref": format!("{}#{}", r.get::<String, _>("external_id"), r.get::<String, _>("external_ref")),
                "reason": clip(&r.get::<String, _>("reason"), 200)})).collect::<Vec<_>>()},
            "failed_tickets": {"count": failed_n, "tickets": failed.iter().map(|r| json!({
                "ticket": r.get::<i64, _>("id"), "ref": format!("{}#{}", r.get::<String, _>("external_id"), r.get::<String, _>("external_ref")),
                "days": (r.get::<f64, _>("days") * 10.0).round() / 10.0, "error": clip(&r.get::<String, _>("err"), 200)})).collect::<Vec<_>>()},
            "stuck_tickets": {"count": stuck_n, "more_than_days": STUCK_DAYS, "tickets": stuck.iter().map(|r| json!({
                "ticket": r.get::<i64, _>("id"), "ref": format!("{}#{}", r.get::<String, _>("external_id"), r.get::<String, _>("external_ref")),
                "state": r.get::<String, _>("state"), "days": (r.get::<f64, _>("days") * 10.0).round() / 10.0})).collect::<Vec<_>>()},
            "open_tickets_by_state": by_state.iter().map(|(s, n)| (s.clone(), json!(n))).collect::<serde_json::Map<_, _>>(),
            "plugin_errors": if plugin_errors.is_empty() { json!("none recorded") } else { json!(plugin_errors) },
            "anomaly_candidates": cands.iter().map(|c| json!({"key": c.key, "what": c.title})).collect::<Vec<_>>(),
        });
        Ok((facts, cands))
    }

    /// Everything for one day's report. `Ok` is the issue's reference.
    async fn report_make(&self, day: &str, repo: &str) -> Result<String, String> {
        let db = |e: sqlx::Error| e.to_string();
        let (facts, cands) = self.report_facts(day).await.map_err(db)?;
        let service_id = self.gc_ops_service(repo).await?;

        let title = format!("Operations report {day}");
        let asked = self
            .steward_ask(Ask {
                mode: "report",
                key: format!("steward-r{}", day.replace('-', "")),
                service: repo,
                reference: day,
                title: &title,
                facts: &facts,
                profile: json!({}),
                ticket_id: None,
            })
            .await;
        let body = report_body(day, &facts, asked.as_ref().map_err(|e| e.as_str()), &[]);
        let made = self
            .source
            .call(
                "create_item",
                json!({"service": repo, "title": title, "body": body, "labels": []}),
                self.cfg.call_timeout,
            )
            .await
            .map_err(|e| format!("could not open the report issue in {repo}: {e}"))?;
        let issue = made
            .get("ref")
            .and_then(Value::as_str)
            .filter(|r| !r.is_empty())
            .ok_or("the source answered create_item without a ref")?
            .to_string();
        let stored = match &asked {
            Ok(a) => {
                json!({"recommendation": a.rec.as_str(), "summary": a.summary, "risks": a.risks,
                            "anomalies": a.anomalies.iter().map(|x| json!({"key": x.key, "text": x.text})).collect::<Vec<_>>(),
                            "questions": a.questions})
            }
            Err(why) => json!({"unavailable": why}),
        };
        // remembered at once, so a failure further on never opens a second report for the day
        sqlx::query("UPDATE ops_reports SET repo = $2, issue_ref = $3, facts = $4, result = $5, last_error = NULL WHERE day = $1::text::date")
            .bind(day)
            .bind(repo)
            .bind(&issue)
            .bind(&facts)
            .bind(&stored)
            .execute(&self.pool)
            .await
            .map_err(db)?;
        // a record of it as a closed ticket, so the sync does not triage the report as if it were work
        let tid: Result<Option<i64>, sqlx::Error> = sqlx::query_scalar(
            "INSERT INTO tickets (service_id, external_ref, title, state, duplicate_checked)
             VALUES ($1, $2, $3, 'closed_done', true)
             ON CONFLICT (service_id, external_ref) DO UPDATE SET state = 'closed_done', title = EXCLUDED.title,
               duplicate_checked = true, updated_at = now() WHERE tickets.state = 'new'
             RETURNING id",
        )
        .bind(service_id)
        .bind(&issue)
        .bind(&title)
        .fetch_optional(&self.pool)
        .await;
        match tid {
            Ok(Some(id)) => {
                let _ = sqlx::query("UPDATE jobs SET status = 'done' WHERE ticket_id = $1 AND kind = 'triage' AND status = 'queued'")
                    .bind(id)
                    .execute(&self.pool)
                    .await;
                let _ = sqlx::query("INSERT INTO audit_events (actor, action, ticket_id, detail) VALUES ('steward', 'steward.report', $1, $2)")
                    .bind(id)
                    .bind(json!({"day": day, "repo": repo, "issue": issue, "steward": asked.is_ok()}))
                    .execute(&self.pool)
                    .await;
            }
            Ok(None) => {
                eprintln!("ops report {day}: issue {issue} already is a ticket in another state")
            }
            Err(e) => eprintln!("ops report {day}: no ticket row for issue {issue}: {e}"),
        }

        // follow-ups for what the steward flagged under a key it was offered
        if let Ok(a) = &asked {
            let opened = self.report_followups(day, repo, &issue, &cands, a).await;
            if !opened.is_empty() {
                let text = marked(format!(
                    "Follow-up issues opened from this report:\n{}",
                    opened
                        .iter()
                        .map(|(k, r)| format!("- {repo}#{r} ({k})\n"))
                        .collect::<String>()
                ));
                if let Err(e) = self.gc_comment(repo, &issue, &text).await {
                    eprintln!("ops report {day}: {e}");
                }
            }
        }
        Ok(issue)
    }

    /// Whether an earlier follow-up for this key is still open: its ticket is not closed (or, while the sync has
    /// not made a ticket yet, it is younger than three days).
    async fn followup_open(&self, key: &str) -> Result<bool, sqlx::Error> {
        let r = sqlx::query(
            "SELECT t.state, (f.opened_at > now() - interval '3 days') AS young
             FROM ops_followups f
             LEFT JOIN services s ON s.source = $2 AND s.external_id = f.repo
             LEFT JOIN tickets t ON t.service_id = s.id AND t.external_ref = f.issue_ref
             WHERE f.key = $1",
        )
        .bind(key)
        .bind(&self.cfg.source_name)
        .fetch_optional(&self.pool)
        .await?;
        Ok(match r {
            None => false,
            Some(r) => match r.get::<Option<String>, _>("state") {
                Some(st) => !matches!(
                    st.as_str(),
                    "merged"
                        | "closed_done"
                        | "closed_rejected"
                        | "closed_stale"
                        | "closed_duplicate"
                ),
                None => r.get::<bool, _>("young"),
            },
        })
    }

    /// Open the follow-up issues; returns `(key, issue)` for each. Never more than three a day, never twice for
    /// one key while its issue is open, never for a key the facts did not offer.
    async fn report_followups(
        &self,
        day: &str,
        repo: &str,
        report_issue: &str,
        cands: &[Candidate],
        a: &Answer,
    ) -> Vec<(String, String)> {
        let mut opened: Vec<(String, String)> = vec![];
        let mut today: i64 =
            sqlx::query_scalar("SELECT count(*) FROM ops_followups WHERE day = $1::text::date")
                .bind(day)
                .fetch_one(&self.pool)
                .await
                .unwrap_or(MAX_FOLLOWUPS);
        let mut seen = std::collections::HashSet::new();
        for an in &a.anomalies {
            if today >= MAX_FOLLOWUPS {
                break;
            }
            let Some(c) = cands.iter().find(|c| c.key == an.key) else {
                continue; // no key, or one the orchestrator never offered
            };
            if !seen.insert(c.key.clone()) {
                continue;
            }
            match self.followup_open(&c.key).await {
                Ok(false) => {}
                Ok(true) => continue,
                Err(e) => {
                    eprintln!("ops report {day}: {e}");
                    continue;
                }
            }
            let body = marked(format!(
                "Found by the steward in the operations report of {day} ({repo}#{report_issue}).\n\nEvidence:\n{}\n\nThe steward says: {}\n\nKey: `{}`. While this issue is open the steward does not open another for it.\n",
                c.evidence,
                plain(&an.text),
                c.key
            ));
            let made = self
                .source
                .call(
                    "create_item",
                    json!({"service": repo, "title": clip(&c.title, 200), "body": body, "labels": []}),
                    self.cfg.call_timeout,
                )
                .await;
            let issue = match made {
                Ok(v) => v.get("ref").and_then(Value::as_str).map(str::to_string),
                Err(e) => {
                    eprintln!(
                        "ops report {day}: could not open the issue for {}: {e}",
                        c.key
                    );
                    None
                }
            };
            let Some(issue) = issue else { continue };
            let stored = sqlx::query(
                "INSERT INTO ops_followups (key, repo, issue_ref, day) VALUES ($1, $2, $3, $4::text::date)
                 ON CONFLICT (key) DO UPDATE SET repo = EXCLUDED.repo, issue_ref = EXCLUDED.issue_ref,
                   day = EXCLUDED.day, opened_at = now()",
            )
            .bind(&c.key)
            .bind(repo)
            .bind(&issue)
            .bind(day)
            .execute(&self.pool)
            .await;
            if let Err(e) = stored {
                eprintln!("ops report {day}: the key {} was not stored: {e}", c.key);
            }
            today += 1;
            opened.push((c.key.clone(), issue));
        }
        opened
    }

    /// Close the report issues of earlier days. A step that fails is tried again at least 15 minutes later.
    async fn report_close_old(&self, day: &str) {
        let rows = sqlx::query(
            "SELECT to_char(day, 'YYYY-MM-DD') AS day, repo, issue_ref FROM ops_reports
             WHERE NOT closed AND issue_ref IS NOT NULL AND repo IS NOT NULL AND day < $1::text::date
               AND (close_attempt_at IS NULL OR close_attempt_at < now() - make_interval(mins => $2))
             ORDER BY day LIMIT 5",
        )
        .bind(day)
        .bind(RETRY_MINUTES as i32)
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default();
        for r in rows {
            let (d, repo, issue): (String, String, String) =
                (r.get("day"), r.get("repo"), r.get("issue_ref"));
            let _ = sqlx::query(
                "UPDATE ops_reports SET close_attempt_at = now() WHERE day = $1::text::date",
            )
            .bind(&d)
            .execute(&self.pool)
            .await;
            match self
                .source
                .call(
                    "close_item",
                    json!({"service": repo, "ref": issue}),
                    self.cfg.call_timeout,
                )
                .await
            {
                Ok(_) => {
                    let _ = sqlx::query(
                        "UPDATE ops_reports SET closed = true WHERE day = $1::text::date",
                    )
                    .bind(&d)
                    .execute(&self.pool)
                    .await;
                }
                Err(e) => eprintln!("ops report: could not close {repo}#{issue}: {e}"),
            }
        }
    }
}

/// The text of the report issue: the steward's words on top, the facts below. `follow_ups` is empty when the
/// issue is made (the follow-ups are listed in a comment after they exist).
pub(crate) fn report_body(
    day: &str,
    facts: &Value,
    answer: Result<&Answer, &str>,
    follow_ups: &[(String, String)],
) -> String {
    let mut b = format!(
        "Operations report {day}, from the steward. The steward only reads: the orchestrator gathered the facts below with plain queries and wrote this issue. It does not act on anything.\n\n"
    );
    match answer {
        Ok(a) => {
            b.push_str(&format!("**What is fine.** {}\n", plain(&a.summary)));
            if a.risks.is_empty() {
                b.push_str("\n**Needs a person.** Nothing the steward flagged.\n");
            } else {
                bullets("**Needs a person.**", &a.risks, &mut b);
            }
            if a.anomalies.is_empty() {
                b.push_str("\n**Looks odd.** Nothing the steward flagged.\n");
            } else {
                let lines: Vec<String> = a
                    .anomalies
                    .iter()
                    .map(|x| {
                        if x.key.is_empty() {
                            x.text.clone()
                        } else {
                            format!("{} (`{}`)", x.text, x.key)
                        }
                    })
                    .collect();
                bullets("**Looks odd.**", &lines, &mut b);
            }
            bullets("**Questions.**", &a.questions, &mut b);
        }
        Err(why) => b.push_str(&format!(
            "**No steward review was available** ({}). The facts below are not reviewed.\n",
            plain(&clip(why, 200))
        )),
    }
    let f = |p: &str| facts.pointer(p).cloned().unwrap_or(Value::Null);
    let n = |p: &str| f(p).as_i64().unwrap_or(0);
    b.push_str("\n**The facts**\n");
    b.push_str(&format!(
        "- Disk: {} free, state {}.\n",
        f("/disk/free_bytes")
            .as_u64()
            .map(gb)
            .unwrap_or_else(|| "unknown".into()),
        f("/disk/state").as_str().unwrap_or("unknown")
    ));
    let passes = f("/last_cleanup_passes");
    match passes.as_array().filter(|a| !a.is_empty()) {
        None => b.push_str("- Cleanup passes: none yet.\n"),
        Some(a) => {
            b.push_str("- Last cleanup passes:\n");
            for p in a {
                b.push_str(&format!(
                    "  - {}: {}, {} item(s), {} planned, {} deleted\n",
                    p["at"].as_str().unwrap_or(""),
                    p["status"].as_str().unwrap_or(""),
                    p["planned_items"],
                    gb(p["planned_bytes"].as_u64().unwrap_or(0)),
                    gb(p["deleted_bytes"].as_u64().unwrap_or(0))
                ));
            }
        }
    }
    b.push_str(&format!(
        "- Restarts and leader changes: {}.\n",
        match f("/restarts_and_leader_changes") {
            Value::String(s) => s,
            v => format!(
                "{} event(s) in the audit log",
                v.as_array().map(Vec::len).unwrap_or(0)
            ),
        }
    ));
    b.push_str(&format!(
        "- Jobs waiting: {}{}.\n",
        n("/jobs_waiting/count"),
        if n("/jobs_waiting/count") > 0 {
            format!(
                ", the oldest for {}",
                hours(n("/jobs_waiting/oldest_age_secs"))
            )
        } else {
            String::new()
        }
    ));
    b.push_str(&format!(
        "- Runs that gave up in the last 24 hours: {}.\n",
        n("/gave_up_last_24h/count")
    ));
    b.push_str(&format!(
        "- Failed tickets: {}.\n",
        n("/failed_tickets/count")
    ));
    b.push_str(&format!(
        "- Tickets in one state for more than {STUCK_DAYS} days: {}.\n",
        n("/stuck_tickets/count")
    ));
    let by = f("/open_tickets_by_state");
    if let Some(m) = by.as_object().filter(|m| !m.is_empty()) {
        b.push_str(&format!(
            "- Open tickets by state: {}. Hidden repositories are not counted.\n",
            m.iter()
                .map(|(k, v)| format!("{k} {v}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    b.push_str(&format!(
        "- Plug-in errors: {}.\n",
        match f("/plugin_errors") {
            Value::String(s) => s,
            v => v.to_string(),
        }
    ));
    if !follow_ups.is_empty() {
        b.push_str("\nFollow-ups:\n");
        for (k, r) in follow_ups {
            b.push_str(&format!("- #{r} ({k})\n"));
        }
    }
    marked(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::steward::{Anomaly, Rec};

    #[test]
    fn the_body_puts_the_stewards_words_first_and_the_facts_after() {
        let facts = json!({
            "disk": {"free_bytes": 88_000_000_000u64, "state": "ok"},
            "last_cleanup_passes": [{"at": "2026-11-19 10:00", "status": "done", "planned_items": 8, "planned_bytes": 24_000_000_000u64, "deleted_bytes": 24_000_000_000u64}],
            "restarts_and_leader_changes": "none recorded",
            "jobs_waiting": {"count": 4, "oldest_age_secs": 93_600},
            "gave_up_last_24h": {"count": 1}, "failed_tickets": {"count": 2}, "stuck_tickets": {"count": 0},
            "open_tickets_by_state": {"queued": 3}, "plugin_errors": "none recorded"
        });
        let a = Answer {
            rec: Rec::Approve,
            summary: "Disk is fine.".into(),
            risks: vec!["Two tickets failed.".into()],
            anomalies: vec![Anomaly {
                key: "oldest-job-waiting".into(),
                text: "A job waited 26 hours.".into(),
            }],
            questions: vec![],
        };
        let b = report_body("2026-11-20", &facts, Ok(&a), &[]);
        assert!(b.starts_with("Operations report 2026-11-20"), "{b}");
        let (fine, facts_at) = (
            b.find("What is fine").unwrap(),
            b.find("The facts").unwrap(),
        );
        assert!(fine < facts_at);
        assert!(
            b.contains("Needs a person.**\n- Two tickets failed."),
            "{b}"
        );
        assert!(
            b.contains("A job waited 26 hours. (`oldest-job-waiting`)"),
            "{b}"
        );
        assert!(b.contains("Disk: 88.0 GB free, state ok."), "{b}");
        assert!(
            b.contains("Jobs waiting: 4, the oldest for 1.1 days."),
            "{b}"
        );
        assert!(
            b.contains("Open tickets by state: queued 3. Hidden repositories are not counted."),
            "{b}"
        );
        assert!(b.contains(crate::MARKER));
        let b = report_body("2026-11-20", &facts, Err("model down"), &[]);
        assert!(
            b.contains("No steward review was available** (model down)"),
            "{b}"
        );
    }

    #[test]
    fn time_is_said_in_the_largest_fitting_unit() {
        assert_eq!(hours(90), "1 min");
        assert_eq!(hours(7200), "2.0 hours");
        assert_eq!(hours(172_800), "2.0 days");
    }
}
