//! The steward: one read-only agent role that answers for what runs on the host
//! (docs/design/08-restart-and-disk.md, part D, steps D3 and D4).
//!
//! What it may do: read facts the orchestrator gathered by plain queries and say, in a fixed JSON shape, what a
//! person should know (`recommendation`, `summary`, `risks`, `anomalies`, `questions`).
//! What it may not do: approve, execute or write anything. It has no tools that change anything, no Bash and no
//! secrets; the orchestrator writes every comment and issue itself, from the structured answer. A failure or a
//! timeout never blocks anything: the comment then says no review was available.
//!
//! * `plan.rs`: a cleanup plan that needs a person is reviewed after its issue and ticket exist and before the
//!   approval is announced anywhere.
//! * `report.rs`: the daily operations report and the follow-up issues for what looks wrong.
//!
//! Off unless `TASKLANE_STEWARD=on`.

pub mod plan;
pub mod report;

use std::collections::HashMap;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::{Orchestrator, MARKER};

/// A review that has been pending longer than this no longer hides its approval (a daemon that died halfway
/// must not hide an approval for good).
pub const PENDING_MINUTES: i64 = 5;

/// A SQL condition (for a query that names the ticket table `t`) that is true while the steward is still
/// reading the cleanup plan of that ticket. The console's Needs-you list and the chat bridge leave such a
/// ticket out, so the comment is on the issue before anyone is asked.
pub fn pending_sql() -> String {
    format!(
        "EXISTS (SELECT 1 FROM gc_runs sr WHERE sr.ticket_id = t.id AND sr.steward_status = 'pending' \
         AND sr.steward_at > now() - interval '{PENDING_MINUTES} minutes')"
    )
}

/// `TASKLANE_STEWARD`, `TASKLANE_STEWARD_SECS`, `TASKLANE_REPORT_HOUR`.
#[derive(Debug, Clone)]
pub struct StewardConfig {
    /// Off by default: existing installs behave as before.
    pub on: bool,
    /// How long one steward run may take before the review is given up.
    pub secs: Duration,
    /// The hour (server time, 0 to 23) after which the daily report is made.
    pub report_hour: u32,
}

impl Default for StewardConfig {
    fn default() -> Self {
        StewardConfig {
            on: false,
            secs: Duration::from_secs(120),
            report_hour: 7,
        }
    }
}

impl StewardConfig {
    pub fn from_vars(vars: &HashMap<String, String>) -> Result<StewardConfig, String> {
        let d = StewardConfig::default();
        let get = |k: &str| {
            vars.get(k)
                .map(|v| v.trim())
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        };
        let on = match get("TASKLANE_STEWARD")
            .map(|v| v.to_ascii_lowercase())
            .as_deref()
        {
            None | Some("off") => false,
            Some("on") => true,
            Some(other) => return Err(format!("TASKLANE_STEWARD: {other:?} is not on or off")),
        };
        let secs = match get("TASKLANE_STEWARD_SECS") {
            None => d.secs,
            Some(v) => Duration::from_secs(
                v.parse::<u64>()
                    .map_err(|_| format!("TASKLANE_STEWARD_SECS: {v:?} is not a whole number"))?
                    .clamp(5, 1800),
            ),
        };
        let report_hour = match get("TASKLANE_REPORT_HOUR") {
            None => d.report_hour,
            Some(v) => v.parse::<u32>().ok().filter(|h| *h <= 23).ok_or_else(|| {
                format!("TASKLANE_REPORT_HOUR: {v:?} is not an hour from 0 to 23")
            })?,
        };
        Ok(StewardConfig {
            on,
            secs,
            report_hour,
        })
    }
}

/// What the steward recommends. The order is the order of caution: a fixed rule can only move it up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rec {
    Approve,
    Change,
    Hold,
}

impl Rec {
    pub fn as_str(self) -> &'static str {
        match self {
            Rec::Approve => "approve",
            Rec::Change => "change",
            Rec::Hold => "hold",
        }
    }

    pub fn parse(s: &str) -> Option<Rec> {
        match s {
            "approve" => Some(Rec::Approve),
            "change" => Some(Rec::Change),
            "hold" => Some(Rec::Hold),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Anomaly {
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub text: String,
}

#[derive(Debug, Deserialize)]
struct RawAnswer {
    recommendation: String,
    summary: String,
    #[serde(default)]
    risks: Vec<String>,
    #[serde(default)]
    anomalies: Vec<Anomaly>,
    #[serde(default)]
    questions: Vec<String>,
}

/// The steward's answer, checked.
#[derive(Debug, Clone)]
pub(crate) struct Answer {
    pub rec: Rec,
    pub summary: String,
    pub risks: Vec<String>,
    pub anomalies: Vec<Anomaly>,
    pub questions: Vec<String>,
}

/// Text from a model goes onto an issue: a mention in it would notify a stranger, and a name inside the
/// facts is not trusted, so it cannot make one.
pub(crate) fn plain(s: &str) -> String {
    s.replace('@', "@\u{200b}")
}

pub(crate) fn bullets(title: &str, items: &[String], out: &mut String) {
    if items.is_empty() {
        return;
    }
    out.push_str(&format!("\n{title}\n"));
    for i in items {
        out.push_str(&format!("- {}\n", plain(i)));
    }
}

/// What a ticket, or nothing, is charged for a steward run.
pub(crate) struct Ask<'a> {
    pub mode: &'a str,
    /// The pass or the day, for the live log's name.
    pub key: String,
    pub service: &'a str,
    pub reference: &'a str,
    pub title: &'a str,
    pub facts: &'a Value,
    pub profile: Value,
    /// The ticket whose token budget pays for the run (a plan review); `None` for the daily report.
    pub ticket_id: Option<i64>,
}

impl Orchestrator {
    pub(crate) fn steward_on(&self) -> bool {
        self.cfg.steward.on
    }

    /// One steward run. `Err` says in a few words why there is no answer (an error or a timeout); the caller
    /// goes on without one.
    pub(crate) async fn steward_ask(&self, a: Ask<'_>) -> Result<Answer, String> {
        if let Some(t) = a.ticket_id {
            self.check_budget(t).await.map_err(|e| e.to_string())?;
        }
        let secs = self.cfg.steward.secs;
        let t0 = std::time::Instant::now();
        let out = self
            .engine
            .call(
                "run",
                json!({
                    "role": "steward",
                    "mode": a.mode,
                    "ticket": {"service": a.service, "ref": a.reference, "title": a.title, "body": "", "comments": []},
                    "facts": a.facts,
                    "profile": a.profile,
                    "run_key": a.key,
                    "live_dir": self.cfg.live_dir(),
                    "budget": {"max_secs": secs.as_secs(), "max_tokens": 60000},
                    "read_only": true
                }),
                secs,
            )
            .await;
        let outcome = match &out {
            Ok(_) => "ok",
            Err(crate::host::CallError::Timeout) => "timeout",
            Err(_) => "error",
        };
        let usage = out
            .as_ref()
            .ok()
            .and_then(|o| o.get("usage").cloned())
            .unwrap_or_else(|| json!({}));
        let _ = sqlx::query(
            "INSERT INTO runs (job_id, actor, engine, started_at, ended_at, outcome, usage)
             VALUES (NULL, 'steward', 'engine', now() - make_interval(secs => $1), now(), $2, $3)",
        )
        .bind(t0.elapsed().as_secs_f64())
        .bind(outcome)
        .bind(&usage)
        .execute(&self.pool)
        .await;
        let out = out.map_err(|e| e.to_string())?;
        if let Some(t) = a.ticket_id {
            let _ = self.charge(t, &out).await;
        }
        parse_answer(out)
    }
}

fn parse_answer(out: Value) -> Result<Answer, String> {
    let raw: RawAnswer = serde_json::from_value(out)
        .map_err(|e| format!("the steward's answer could not be read: {e}"))?;
    let rec = Rec::parse(&raw.recommendation)
        .ok_or_else(|| format!("the steward recommended {:?}", raw.recommendation))?;
    Ok(Answer {
        rec,
        summary: raw.summary.chars().take(1200).collect(),
        risks: raw.risks.into_iter().take(10).collect(),
        anomalies: raw.anomalies.into_iter().take(20).collect(),
        questions: raw.questions.into_iter().take(10).collect(),
    })
}

pub(crate) fn marked(mut text: String) -> String {
    text.push_str(&format!("\n{MARKER}"));
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(kv: &[(&str, &str)]) -> HashMap<String, String> {
        kv.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn it_is_off_with_the_documented_defaults() {
        let c = StewardConfig::from_vars(&vars(&[])).unwrap();
        assert!(!c.on);
        assert_eq!(c.secs, Duration::from_secs(120));
        assert_eq!(c.report_hour, 7);
        assert!(!StewardConfig::default().on);
    }

    #[test]
    fn it_reads_the_settings_and_refuses_nonsense() {
        let c = StewardConfig::from_vars(&vars(&[
            ("TASKLANE_STEWARD", " ON "),
            ("TASKLANE_STEWARD_SECS", "30"),
            ("TASKLANE_REPORT_HOUR", "0"),
        ]))
        .unwrap();
        assert!(c.on);
        assert_eq!(c.secs, Duration::from_secs(30));
        assert_eq!(c.report_hour, 0);
        for (k, v) in [
            ("TASKLANE_STEWARD", "maybe"),
            ("TASKLANE_STEWARD_SECS", "soon"),
            ("TASKLANE_REPORT_HOUR", "24"),
            ("TASKLANE_REPORT_HOUR", "-1"),
        ] {
            assert!(
                StewardConfig::from_vars(&vars(&[(k, v)])).is_err(),
                "{k}={v}"
            );
        }
        let c = StewardConfig::from_vars(&vars(&[("TASKLANE_STEWARD_SECS", "1")])).unwrap();
        assert_eq!(
            c.secs,
            Duration::from_secs(5),
            "never so short that no run can finish"
        );
    }

    #[test]
    fn a_fixed_rule_can_only_raise_the_recommendation() {
        assert!(Rec::Hold > Rec::Change && Rec::Change > Rec::Approve);
        assert_eq!(Rec::Approve.max(Rec::Hold), Rec::Hold);
        assert_eq!(Rec::parse("hold"), Some(Rec::Hold));
        assert_eq!(Rec::parse("yes"), None);
    }

    #[test]
    fn a_mention_in_model_text_does_not_notify_anyone() {
        assert!(!plain("ping @someone now").contains("@s"));
        let a = parse_answer(json!({"recommendation": "change", "summary": "s", "anomalies": [{"key": "k", "text": "t"}]})).unwrap();
        assert_eq!((a.rec, a.anomalies.len()), (Rec::Change, 1));
        assert!(parse_answer(json!({"recommendation": "go", "summary": "s"})).is_err());
        assert!(parse_answer(json!({"nonsense": true})).is_err());
    }
}
