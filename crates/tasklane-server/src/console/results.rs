//! The Results card on the Health page: what the agents did in the last 30 days and week by week, read from the
//! audit log, so a change of prompt, model or setting can be judged on real work.

use sqlx::PgPool;

use crate::outcomes::{self, dur};

/// The card's numbers. Cost: a handful of queries over the audit events of the last 30 days and of the tickets
/// merged in it, O(E) in those events (indexed by time and by ticket); no work per ticket beyond the one pass. The
/// table by week is one more statement (`outcomes::weeks`: O(log n + E) for the events of the last eight weeks).
pub(super) async fn card(pool: &PgPool) -> String {
    let (merged, first_try, failed, ci_red): (i64, i64, i64, i64) = sqlx::query_as(
        // One pass over the events of the tickets merged in the window: O(E) for E such events (a per-ticket
        // lookup read the whole log once for each ticket before the audit log had an index on tickets).
        "WITH m AS (SELECT DISTINCT ticket_id FROM audit_events
                     WHERE action = 'ticket.merged' AND at > now() - interval '30 days'),
              per AS (
                SELECT a.ticket_id,
                  count(*) FILTER (WHERE a.action = 'ticket.developing') AS attempts,
                  bool_or(a.action = 'ticket.ci_red' OR (a.action = 'ticket.reviewed' AND a.detail->>'verdict' = 'changes')) AS redone
                FROM audit_events a JOIN m ON m.ticket_id = a.ticket_id
                GROUP BY a.ticket_id)
         SELECT (SELECT count(*) FROM m),
                (SELECT count(*) FROM per WHERE attempts <= 1 AND NOT redone),
                (SELECT count(DISTINCT ticket_id) FROM audit_events
                  WHERE action = 'ticket.failed' AND at > now() - interval '30 days'),
                (SELECT count(*) FROM audit_events
                  WHERE action = 'ticket.ci_red' AND at > now() - interval '30 days')",
    )
    .fetch_one(pool)
    .await
    .unwrap_or((0, 0, 0, 0));
    let median: Option<f64> = sqlx::query_scalar(
        "SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY s)::float8 FROM (
           SELECT extract(epoch FROM (min(a.at) - t.created_at)) AS s
           FROM audit_events a JOIN tickets t ON t.id = a.ticket_id
           WHERE a.action = 'ticket.merged' AND a.at > now() - interval '30 days'
           GROUP BY t.id, t.created_at) x",
    )
    .fetch_one(pool)
    .await
    .unwrap_or(None);
    let decisions: Vec<(String, i64)> = sqlx::query_as(
        "SELECT coalesce(detail->>'decision', 'unknown'), count(*) FROM audit_events
         WHERE action = 'ticket.decided' AND at > now() - interval '30 days' GROUP BY 1",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let n = |k: &str| {
        decisions
            .iter()
            .find(|(d, _)| d == k)
            .map_or(0, |(_, c)| *c)
    };

    let mut h = String::from("<div class=\"card\" id=\"results\"><h2>Results, last 30 days</h2>");
    if merged == 0 && failed == 0 && decisions.is_empty() {
        h.push_str("<p class=\"muted small\">Nothing has been merged or decided yet. The numbers appear after the first tickets finish.</p></div>");
        return h;
    }
    let first_pct = if merged > 0 {
        format!("{}%", first_try * 100 / merged)
    } else {
        "-".into()
    };
    h.push_str(&format!(
        "<div class=\"grid g3\"><div class=\"stat\"><span class=\"n\">{merged}</span><span class=\"l\">merged</span></div>\
<div class=\"stat\"><span class=\"n\">{first_pct}</span><span class=\"l\">merged on the first try</span></div>\
<div class=\"stat\"><span class=\"n\">{}</span><span class=\"l\">median time to merge</span></div></div>\
<div class=\"grid g3\" style=\"margin-top:.8rem\"><div class=\"stat {}\"><span class=\"n\">{failed}</span><span class=\"l\">needed a person after failing</span></div>\
<div class=\"stat\"><span class=\"n\">{ci_red}</span><span class=\"l\">times CI came back red</span></div>\
<div class=\"stat\"><span class=\"n\">{} / {}</span><span class=\"l\">approved / rejected by people</span></div></div>\
<p class=\"muted small\" style=\"margin-top:.8rem\">First try means one development attempt, no red CI and no change requested by the reviewer.</p>",
        median.map(dur).unwrap_or_else(|| "-".into()),
        if failed > 0 { "bad" } else { "" },
        n("approve"),
        n("reject"),
    ));
    if let Ok(rows) = outcomes::weeks(pool, outcomes::SHOWN).await {
        h.push_str("<p style=\"margin-top:1.2rem\"><strong>By week</strong> <span class=\"muted small\">Monday to Sunday, UTC. The first row is still going.</span></p>");
        h.push_str(&outcomes::table(&rows));
    }
    h.push_str("</div>");
    h
}
