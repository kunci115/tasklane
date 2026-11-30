//! The numbers behind "is it slow, is it expensive, is it stuck": how long the oldest job a worker could take has
//! waited, and how long the runs of the last 24 hours took and what they cost, by role. One set of queries serves
//! `/metrics` and the Health page, so the two cannot disagree (docs/design/13-operations-numbers.md).
//!
//! A run is recorded only when it finished well (`runs.outcome` is always `ok`), so the table says how long the work
//! that was done took, not how often it failed. A retried failure leaves no row; the jobs that gave up are counted in
//! `tasklane_jobs{status="failed"}`.

use sqlx::PgPool;

use crate::esc;
use crate::outcomes::{dur, tokens};

/// What the runs of one role did in the last 24 hours.
#[derive(Debug, Clone, PartialEq)]
pub struct RoleDay {
    pub role: String,
    pub runs: i64,
    pub median_secs: f64,
    pub p95_secs: f64,
    pub longest_secs: f64,
    /// Model tokens, cached input counted at its price: what a ticket's budget counts.
    pub tokens: i64,
}

/// The state of the work right now and what the last 24 hours of runs say.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Ops {
    pub paused: bool,
    /// Jobs a worker is running now.
    pub running: i64,
    /// Seconds the oldest job a worker could take now has waited: queued, due, and its repository not in watch mode
    /// (a job of a watched repository is left alone on purpose). 0 when there is none.
    pub oldest_ready_secs: i64,
    pub roles: Vec<RoleDay>,
}

/// Read the numbers. `paused` is what `Orchestrator::is_paused` said. A statement that fails leaves its part empty:
/// a page and a scrape must answer even when the database is slow.
/// Cost: three statements. The running count is O(W) for the W running jobs (`jobs_lease_idx`); the oldest ready job
/// is O(Q) for the Q queued ones (`jobs_claim_idx`), a handful; the runs of the last 24 hours are O(log R + N) for N
/// runs in the window out of R (`runs_started_idx`), sorted once for the percentiles: O(N log N).
pub async fn collect(pool: &PgPool, paused: bool) -> Ops {
    let running: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE status = 'running'")
        .fetch_one(pool)
        .await
        .unwrap_or(0);
    let oldest_ready_secs: i64 = sqlx::query_scalar(
        "SELECT coalesce(extract(epoch FROM now() - min(run_after)), 0)::bigint FROM jobs
          WHERE status = 'queued' AND run_after <= now()
            AND NOT EXISTS (SELECT 1 FROM tickets t JOIN services s ON s.id = t.service_id
                             WHERE t.id = jobs.ticket_id
                               AND (s.mode = 'watch' OR s.overrides->>'mode_cap' = 'watch'))",
    )
    .fetch_one(pool)
    .await
    .unwrap_or(0);
    let rows: Vec<(String, i64, f64, f64, f64, i64)> = sqlx::query_as(
        "SELECT actor, count(*),
                percentile_cont(0.5) WITHIN GROUP (ORDER BY secs)::float8,
                percentile_cont(0.95) WITHIN GROUP (ORDER BY secs)::float8,
                max(secs)::float8,
                coalesce(sum(tok), 0)::bigint
           FROM (SELECT actor,
                        extract(epoch FROM ended_at - started_at)::float8 AS secs,
                        CASE WHEN coalesce((usage->>'tokens_weighted')::numeric, 0) > 0
                             THEN (usage->>'tokens_weighted')::numeric
                             ELSE coalesce((usage->>'tokens_in')::numeric, 0) + coalesce((usage->>'tokens_out')::numeric, 0)
                        END AS tok
                   FROM runs
                  WHERE started_at > now() - interval '24 hours' AND ended_at IS NOT NULL) r
          GROUP BY actor ORDER BY actor",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    Ops {
        paused,
        running,
        oldest_ready_secs,
        roles: rows
            .into_iter()
            .map(
                |(role, runs, median_secs, p95_secs, longest_secs, tokens)| RoleDay {
                    role,
                    runs,
                    median_secs,
                    p95_secs,
                    longest_secs,
                    tokens,
                },
            )
            .collect(),
    }
}

/// A role as a Prometheus label value: letters, digits and `_` only. O(|role|).
fn label(role: &str) -> String {
    role.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect()
}

impl Ops {
    /// The lines `/metrics` adds. Cost: O(roles), a handful of lines for each.
    pub fn prometheus(&self) -> String {
        let mut out = format!(
            "# HELP tasklane_queue_oldest_ready_seconds Seconds the oldest job a worker could take now has waited (0 when none).\n# TYPE tasklane_queue_oldest_ready_seconds gauge\ntasklane_queue_oldest_ready_seconds {}\n\
# HELP tasklane_paused 1 while work is paused.\n# TYPE tasklane_paused gauge\ntasklane_paused {}\n",
            self.oldest_ready_secs,
            u8::from(self.paused)
        );
        for (name, help, value) in [
            (
                "tasklane_runs_24h",
                "Model runs that finished in the last 24 hours, by role.",
                (|r: &RoleDay| r.runs.to_string()) as fn(&RoleDay) -> String,
            ),
            (
                "tasklane_run_seconds_median",
                "Median seconds a run took, over the last 24 hours, by role.",
                |r| format!("{:.0}", r.median_secs),
            ),
            (
                "tasklane_run_seconds_p95",
                "95th percentile of the seconds a run took, over the last 24 hours, by role.",
                |r| format!("{:.0}", r.p95_secs),
            ),
            (
                "tasklane_run_seconds_max",
                "The longest run in the last 24 hours, in seconds, by role.",
                |r| format!("{:.0}", r.longest_secs),
            ),
            (
                "tasklane_role_tokens_24h",
                "Model tokens (cached input at its price) used by runs in the last 24 hours, by role.",
                |r| r.tokens.to_string(),
            ),
        ] {
            out.push_str(&format!("# HELP {name} {help}\n# TYPE {name} gauge\n"));
            for r in &self.roles {
                out.push_str(&format!(
                    "{name}{{role=\"{}\"}} {}\n",
                    label(&r.role),
                    value(r)
                ));
            }
        }
        out
    }

    /// The card on the Health page. Every cell is a number or a word written here; a role is escaped. O(roles).
    pub fn card(&self) -> String {
        let mut h = String::from("<div class=\"card\" id=\"last-day\"><h2>Last 24 hours</h2>");
        if self.roles.is_empty() {
            h.push_str("<p class=\"muted small\">No model run has finished in the last 24 hours.</p></div>");
            return h;
        }
        h.push_str("<div class=\"scroll\"><table><thead><tr><th>Role</th><th>Runs</th><th>Median</th><th>Slowest 1 in 20</th><th>Longest</th><th>Tokens</th></tr></thead><tbody>");
        let (mut runs, mut tok) = (0, 0);
        for r in &self.roles {
            runs += r.runs;
            tok += r.tokens;
            h.push_str(&format!(
                "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                esc(&r.role),
                r.runs,
                dur(r.median_secs),
                dur(r.p95_secs),
                dur(r.longest_secs),
                tokens(r.tokens as f64)
            ));
        }
        h.push_str(&format!(
            "<tr><td><strong>all</strong></td><td><strong>{runs}</strong></td><td></td><td></td><td></td><td><strong>{}</strong></td></tr></tbody></table></div>\
<p class=\"muted small\" style=\"margin-top:.8rem\">Runs that finished well; one that failed leaves no row, and a job that gave up is counted under \"gave up\" above. \"Slowest 1 in 20\" is the time that one run in twenty took longer than. Tokens count cached input at its price, as a ticket's budget does.</p></div>",
            tokens(tok as f64)
        ));
        h
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day() -> Ops {
        Ops {
            paused: false,
            running: 1,
            oldest_ready_secs: 7,
            roles: vec![
                RoleDay {
                    role: "dev".into(),
                    runs: 3,
                    median_secs: 612.4,
                    p95_secs: 1480.0,
                    longest_secs: 1502.0,
                    tokens: 1_340_000,
                },
                RoleDay {
                    role: "triage".into(),
                    runs: 5,
                    median_secs: 41.0,
                    p95_secs: 77.0,
                    longest_secs: 80.0,
                    tokens: 95_000,
                },
            ],
        }
    }

    #[test]
    fn the_metrics_say_how_long_the_oldest_ready_job_waited_and_what_each_role_did() {
        let m = day().prometheus();
        for line in [
            "tasklane_queue_oldest_ready_seconds 7",
            "tasklane_paused 0",
            "tasklane_runs_24h{role=\"dev\"} 3",
            "tasklane_run_seconds_median{role=\"dev\"} 612",
            "tasklane_run_seconds_p95{role=\"triage\"} 77",
            "tasklane_run_seconds_max{role=\"dev\"} 1502",
            "tasklane_role_tokens_24h{role=\"dev\"} 1340000",
        ] {
            assert!(m.lines().any(|l| l == line), "{line} in\n{m}");
        }
        // every series has its help and type line, once
        for name in [
            "tasklane_queue_oldest_ready_seconds",
            "tasklane_paused",
            "tasklane_runs_24h",
            "tasklane_run_seconds_median",
            "tasklane_run_seconds_p95",
            "tasklane_run_seconds_max",
            "tasklane_role_tokens_24h",
        ] {
            assert_eq!(m.matches(&format!("# HELP {name} ")).count(), 1, "{name}");
            assert_eq!(
                m.matches(&format!("# TYPE {name} gauge\n")).count(),
                1,
                "{name}"
            );
        }
        let paused = Ops {
            paused: true,
            ..Ops::default()
        }
        .prometheus();
        assert!(paused.contains("tasklane_paused 1\n"));
        assert!(
            !paused.contains("{role="),
            "no run in the window: no series by role, only the two plain ones"
        );
    }

    #[test]
    fn a_role_that_is_not_plain_cannot_break_a_label() {
        let mut o = day();
        o.roles[0].role = "dev\"} 1\n#x".into();
        let m = o.prometheus();
        assert!(m.contains("tasklane_runs_24h{role=\"dev1x\"} 3"), "{m}");
        assert!(!m.contains("\"}\n#"), "{m}");
    }

    #[test]
    fn the_card_shows_each_role_and_the_total_and_says_when_nothing_ran() {
        let h = day().card();
        assert!(h.contains("Last 24 hours"));
        assert!(h.contains("<td>dev</td>"), "{h}");
        assert!(h.contains("10 min"), "the median of a dev run: {h}");
        assert!(h.contains("25 min"), "its slowest 1 in 20: {h}");
        assert!(h.contains("1340k") || h.contains("1.3 M"), "{h}");
        assert!(h.contains("<strong>8</strong>"), "3 + 5 runs: {h}");
        let empty = Ops::default().card();
        assert!(empty.contains("No model run has finished in the last 24 hours."));
        assert!(!empty.contains("<table"));
        // a role is escaped, never written as it came
        let mut o = day();
        o.roles[0].role = "<script>x</script>".into();
        let h = o.card();
        assert!(!h.contains("<script>"), "{h}");
        assert!(h.contains("&lt;script&gt;"), "{h}");
    }
}
