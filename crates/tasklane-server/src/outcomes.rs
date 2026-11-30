//! The numbers by week: how many tickets the agents merged, how many of those were right the first time, how long
//! it took, what it cost in tokens and what people decided. They are read from the audit log, so a change of
//! prompt, model or setting can be judged week against week instead of by feel. The Results card on the Health page
//! shows them (`console/results.rs`); an owner's Telegram chat gets the last full week on Monday morning and the
//! last four on `/report` (`chat.rs`). docs/design/11-weekly-outcomes.md.
//!
//! A week runs from Monday 00:00 to Sunday 24:00 UTC. A merged ticket counts in the week of its merge and a failure
//! in the week it happened: a ticket that took two days is one merge, not two half tickets.

use sqlx::{PgPool, Row};

/// Weeks the Health page shows.
pub(crate) const SHOWN: i32 = 8;

/// One week of the audit log. In a list, the first is the week that is still going on.
pub(crate) struct Week {
    /// Its Monday and its Sunday, as "23 Nov".
    pub from: String,
    pub to: String,
    pub created: i64,
    pub merged: i64,
    /// Merged with one development attempt, no red CI and no change requested by the reviewer.
    pub first_try: i64,
    /// Seconds from the ticket reaching tasklane to its merge: the middle one of the week's merges.
    pub median_secs: Option<f64>,
    /// Model tokens a merged ticket cost over all its attempts: the middle one.
    pub median_tokens: Option<f64>,
    /// Tickets that stopped and needed a person.
    pub failed: i64,
    pub ci_red: i64,
    pub approved: i64,
    pub rejected: i64,
}

impl Week {
    /// Nothing the report counts happened in this week. O(1).
    pub(crate) fn quiet(&self) -> bool {
        self.created + self.merged + self.failed + self.ci_red + self.approved + self.rejected == 0
    }
}

/// The calendar (`{weeks}` weeks ending with this one), the events counted per week, and the tickets merged in the
/// window with what they cost. The window starts at the Monday of the oldest week, so nothing older is touched.
///
/// Two things keep it O(log N + the window) instead of O(N). The start of the window is written out where it is used,
/// with `now()` and the number of weeks as constants, so that the planner can see how few events fall in it (taken from
/// a CTE whose value it cannot see, it guessed a third of the log and read all of it). And the events and the row of
/// each merged ticket are fetched by `LATERAL` lookups through `audit_ticket_idx` and the primary key, so the join
/// cannot become a scan of `audit_events` or `tickets` (`LIMIT 1` keeps the row lookup from being flattened back into a
/// join). Measured on a scratch database: 22 ms with 1.1 million events in the log and 21 ms with 14 thousand, the same
/// weeks in both; the first form of this query went from 21 ms to 540-680 ms.
const WEEKS_SQL: &str = "
WITH wk AS (
  SELECT g AS w FROM generate_series(
    date_trunc('week', now() AT TIME ZONE 'UTC') - ({weeks} - 1) * interval '1 week',
    date_trunc('week', now() AT TIME ZONE 'UTC'),
    interval '1 week') g),
ev AS (
  SELECT date_trunc('week', a.at AT TIME ZONE 'UTC') AS w,
         count(*) FILTER (WHERE a.action = 'ticket.created') AS created,
         count(DISTINCT a.ticket_id) FILTER (WHERE a.action = 'ticket.failed') AS failed,
         count(*) FILTER (WHERE a.action = 'ticket.ci_red') AS ci_red,
         count(*) FILTER (WHERE a.action = 'ticket.decided' AND a.detail->>'decision' = 'approve') AS approved,
         count(*) FILTER (WHERE a.action = 'ticket.decided' AND a.detail->>'decision' = 'reject') AS rejected
  FROM audit_events a
  WHERE a.at >= (date_trunc('week', now() AT TIME ZONE 'UTC') - ({weeks} - 1) * interval '1 week') AT TIME ZONE 'UTC'
    AND a.action IN ('ticket.created', 'ticket.failed', 'ticket.ci_red', 'ticket.decided')
  GROUP BY 1),
m AS (
  SELECT a.ticket_id, min(a.at) AS merged_at
  FROM audit_events a
  WHERE a.action = 'ticket.merged'
    AND a.at >= (date_trunc('week', now() AT TIME ZONE 'UTC') - ({weeks} - 1) * interval '1 week') AT TIME ZONE 'UTC'
  GROUP BY a.ticket_id),
mt AS (
  SELECT m.merged_at, t.created_at, t.tokens_used, p.attempts, p.redone
  FROM m
  CROSS JOIN LATERAL (SELECT created_at, tokens_used FROM tickets WHERE id = m.ticket_id LIMIT 1) t
  CROSS JOIN LATERAL (
    SELECT count(*) FILTER (WHERE a.action = 'ticket.developing') AS attempts,
           coalesce(bool_or(a.action = 'ticket.ci_red' OR (a.action = 'ticket.reviewed' AND a.detail->>'verdict' = 'changes')), false) AS redone
    FROM audit_events a
    WHERE a.ticket_id = m.ticket_id AND a.action IN ('ticket.developing', 'ticket.ci_red', 'ticket.reviewed')) p),
mw AS (
  SELECT date_trunc('week', merged_at AT TIME ZONE 'UTC') AS w,
         count(*) AS merged,
         count(*) FILTER (WHERE attempts <= 1 AND NOT redone) AS first_try,
         percentile_cont(0.5) WITHIN GROUP (ORDER BY extract(epoch FROM (merged_at - created_at))) AS median_secs,
         percentile_cont(0.5) WITHIN GROUP (ORDER BY tokens_used) AS median_tokens
  FROM mt
  GROUP BY 1)
SELECT to_char(wk.w, 'FMDD Mon') AS from_day, to_char(wk.w + interval '6 days', 'FMDD Mon') AS to_day,
       coalesce(ev.created, 0) AS created, coalesce(mw.merged, 0) AS merged, coalesce(mw.first_try, 0) AS first_try,
       mw.median_secs::float8 AS median_secs, mw.median_tokens::float8 AS median_tokens,
       coalesce(ev.failed, 0) AS failed, coalesce(ev.ci_red, 0) AS ci_red,
       coalesce(ev.approved, 0) AS approved, coalesce(ev.rejected, 0) AS rejected
FROM wk LEFT JOIN ev ON ev.w = wk.w LEFT JOIN mw ON mw.w = wk.w
ORDER BY wk.w DESC";

/// The last `n` weeks (1 to 26), newest first, a week with nothing in it included so that none is missing. The number
/// goes into the text of the statement, not into a parameter: a clamped integer, never text from outside, and a
/// constant is what lets the planner see the window (a parameter in a plan that is reused is not one). Cost: O(log N +
/// E) for the E audit events of the four kinds counted that fall in those weeks (index `audit_action_idx` on (action,
/// at)), plus O(M log N) to read the few events of each of the M tickets that merged in them (`audit_ticket_idx`) and
/// their rows in `tickets`, plus `n` rows of calendar; the percentiles sort the M rows, O(M log M). Nothing older than
/// the window is read, however long the log is. Four round trips (begin, `SET LOCAL jit = off`, the query, commit): a
/// report this short is not worth compiling, and the planner's cost for it grows with the window until it passes the
/// threshold that turns JIT on, when compiling takes longer than the query.
pub(crate) async fn weeks(pool: &PgPool, n: i32) -> Result<Vec<Week>, sqlx::Error> {
    let sql = WEEKS_SQL.replace("{weeks}", &n.clamp(1, 26).to_string());
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL jit = off").execute(&mut *tx).await?;
    let rows = sqlx::query(&sql).fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(rows
        .iter()
        .map(|r| Week {
            from: r.get("from_day"),
            to: r.get("to_day"),
            created: r.get("created"),
            merged: r.get("merged"),
            first_try: r.get("first_try"),
            median_secs: r.get("median_secs"),
            median_tokens: r.get("median_tokens"),
            failed: r.get("failed"),
            ci_red: r.get("ci_red"),
            approved: r.get("approved"),
            rejected: r.get("rejected"),
        })
        .collect())
}

/// Seconds as a person says them: "4 min", "2 h 10 min", "3 d". O(1).
pub(crate) fn dur(secs: f64) -> String {
    let s = secs.max(0.0) as i64;
    match s {
        0..=89 => format!("{s} s"),
        90..=5399 => format!("{} min", (s + 30) / 60),
        5400..=172_799 => format!("{} h {} min", s / 3600, (s % 3600) / 60),
        _ => format!("{} d", s / 86_400),
    }
}

/// Tokens as a person says them: "950", "363k", "1.3 M". O(1).
pub(crate) fn tokens(n: f64) -> String {
    let n = n.max(0.0);
    if n < 1_000.0 {
        format!("{}", n.round() as i64)
    } else if n < 1_000_000.0 {
        format!("{}k", (n / 1_000.0).round() as i64)
    } else {
        format!("{:.1} M", n / 1_000_000.0)
    }
}

/// One week as a few short sentences, for a phone. A part that is zero is left out, except what was merged. O(1).
pub(crate) fn line(w: &Week) -> String {
    if w.quiet() {
        return "Nothing happened.".into();
    }
    let mut s = if w.merged == 0 {
        "Nothing merged.".to_string()
    } else {
        format!(
            "Merged {} ({} on the first try), median {} to merge, {} tokens a ticket.",
            w.merged,
            w.first_try,
            w.median_secs.map_or("-".into(), dur),
            w.median_tokens.map_or("-".into(), tokens)
        )
    };
    if w.failed > 0 {
        s += &format!(" {} needed a person after failing.", w.failed);
    }
    if w.ci_red > 0 {
        let times = if w.ci_red == 1 { "time" } else { "times" };
        s += &format!(" CI came back red {} {times}.", w.ci_red);
    }
    if w.approved + w.rejected > 0 {
        s += &format!(
            " People approved {} and rejected {}.",
            w.approved, w.rejected
        );
    }
    s
}

/// What an owner is sent on Monday morning: the week that has just ended, and the one before it to compare with.
/// `rows` is what `weeks` gave (this week first). None when the week that ended was quiet: a week without work is not
/// reported. O(1).
pub(crate) fn digest(rows: &[Week]) -> Option<String> {
    let last = rows.get(1).filter(|w| !w.quiet())?;
    let mut t = format!("📊 Last week, {} to {}\n{}", last.from, last.to, line(last));
    if let Some(before) = rows.get(2).filter(|w| !w.quiet()) {
        t += &format!(
            "\n\nThe week before, {} to {}\n{}",
            before.from,
            before.to,
            line(before)
        );
    }
    Some(t)
}

/// What `/report` answers: the weeks given, newest first, the first marked as still going. O(n) in the weeks.
pub(crate) fn report(rows: &[Week]) -> String {
    let mut t = String::from("Results by week, Monday to Sunday (UTC)");
    for (i, w) in rows.iter().enumerate() {
        let going = if i == 0 { " (so far)" } else { "" };
        t += &format!("\n\n{} to {}{going}\n{}", w.from, w.to, line(w));
    }
    t
}

/// The weeks as the table under the Results card on the Health page. Every cell is a number or a date written here,
/// nothing a person typed. O(n) in the weeks.
pub(crate) fn table(rows: &[Week]) -> String {
    let mut h = String::from("<div class=\"scroll\"><table style=\"margin-top:.8rem\"><thead><tr><th>Week</th><th>Merged</th><th>First try</th><th>Median time to merge</th><th>Tokens a ticket</th><th>Needed a person</th><th>CI red</th><th>Approved / rejected</th></tr></thead><tbody>");
    for (i, w) in rows.iter().enumerate() {
        let going = if i == 0 { " (so far)" } else { "" };
        let first = if w.merged > 0 {
            format!("{} / {}", w.first_try, w.merged)
        } else {
            "-".into()
        };
        h += &format!(
            "<tr><td>{} to {}{going}</td><td>{}</td><td>{first}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{} / {}</td></tr>",
            w.from,
            w.to,
            w.merged,
            w.median_secs.map_or("-".into(), dur),
            w.median_tokens.map_or("-".into(), tokens),
            w.failed,
            w.ci_red,
            w.approved,
            w.rejected
        );
    }
    h.push_str("</tbody></table></div>");
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    fn week(from: &str, to: &str) -> Week {
        Week {
            from: from.into(),
            to: to.into(),
            created: 0,
            merged: 0,
            first_try: 0,
            median_secs: None,
            median_tokens: None,
            failed: 0,
            ci_red: 0,
            approved: 0,
            rejected: 0,
        }
    }

    fn busy() -> Week {
        Week {
            created: 9,
            merged: 4,
            first_try: 1,
            median_secs: Some(1203.0),
            median_tokens: Some(362_804.0),
            failed: 3,
            ci_red: 3,
            approved: 11,
            rejected: 1,
            ..week("23 Nov", "29 Nov")
        }
    }

    #[test]
    fn durations_and_token_counts_are_written_the_way_a_person_says_them() {
        assert_eq!(dur(12.0), "12 s");
        assert_eq!(dur(1203.0), "20 min");
        assert_eq!(dur(4_536.0), "76 min");
        assert_eq!(dur(7_800.0), "2 h 10 min");
        assert_eq!(dur(400_000.0), "4 d");
        assert_eq!(dur(-5.0), "0 s");
        assert_eq!(tokens(950.0), "950");
        assert_eq!(tokens(362_804.0), "363k");
        assert_eq!(tokens(1_300_000.0), "1.3 M");
    }

    #[test]
    fn a_week_is_told_in_a_few_sentences_and_leaves_out_what_is_zero() {
        assert_eq!(
            line(&busy()),
            "Merged 4 (1 on the first try), median 20 min to merge, 363k tokens a ticket. 3 needed a person after failing. CI came back red 3 times. People approved 11 and rejected 1."
        );
        let mut w = week("16 Nov", "22 Nov");
        assert_eq!(line(&w), "Nothing happened.");
        w.ci_red = 1;
        assert_eq!(line(&w), "Nothing merged. CI came back red 1 time.");
    }

    #[test]
    fn nothing_is_sent_for_a_quiet_week_and_the_week_before_is_added_only_when_it_had_work() {
        let this = busy();
        let quiet = week("16 Nov", "22 Nov");
        assert!(digest(&[busy(), quiet]).is_none());
        let t = digest(&[week("30 Nov", "6 Dec"), busy()]).unwrap();
        assert!(
            t.starts_with("📊 Last week, 23 Nov to 29 Nov\nMerged 4"),
            "{t}"
        );
        assert!(!t.contains("The week before"), "{t}");
        let mut before = week("16 Nov", "22 Nov");
        before.merged = 2;
        before.first_try = 2;
        let t = digest(&[week("30 Nov", "6 Dec"), this, before]).unwrap();
        assert!(
            t.contains("\n\nThe week before, 16 Nov to 22 Nov\nMerged 2"),
            "{t}"
        );
    }

    #[test]
    fn the_report_marks_the_week_that_is_still_going_and_the_table_shows_a_dash_for_what_is_missing(
    ) {
        let rows = [busy(), week("16 Nov", "22 Nov")];
        let t = report(&rows);
        assert!(t.contains("23 Nov to 29 Nov (so far)\nMerged 4"), "{t}");
        assert!(t.contains("16 Nov to 22 Nov\nNothing happened."), "{t}");
        let h = table(&rows);
        assert!(
            h.contains("<tr><td>23 Nov to 29 Nov (so far)</td><td>4</td><td>1 / 4</td><td>20 min</td><td>363k</td><td>3</td><td>3</td><td>11 / 1</td></tr>"),
            "{h}"
        );
        assert!(
            h.contains("<tr><td>16 Nov to 22 Nov</td><td>0</td><td>-</td><td>-</td><td>-</td><td>0</td><td>0</td><td>0 / 0</td></tr>"),
            "{h}"
        );
    }
}
