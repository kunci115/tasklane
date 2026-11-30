# 11. Weekly outcomes: the numbers that say whether the agents help

Status: implemented (see CHANGELOG). The cost of every part is stated, as in note 10: the numbers are read from the audit
log, and reading them must not get slower as the log grows.

## The problem

The Health page had a Results card for the last 30 days, and `/metrics` had totals for the whole log. Neither answers
the question an owner asks every week: is it better or worse than last week, and what does a ticket cost? A 30-day
window moves a little every day, so a change of prompt, model or setting shows up weeks late; a total never shows it.
Nothing reached the owner without opening the console. Token cost was not in the card at all.

## What it does

* **One row per week** (Monday 00:00 to Sunday 24:00 UTC, the last eight weeks, empty weeks included so the rows are in
  order): tickets created, tickets merged, how many of those were merged on the first try, the median time from the
  issue reaching tasklane to the merge, the median tokens a merged ticket cost over all its attempts, tickets that
  stopped and needed a person, how often CI came back red, what people approved and rejected.
* **First try** keeps the meaning of the Results card: one development attempt, no red CI and no change requested by
  the reviewer.
* **A ticket counts in the week of its merge**, a failure in the week it happened. A ticket that took two days is one
  merge, not two half tickets, and a week is never changed by what happens to a ticket later.
* **The Health page** shows the table under the Results card. The first row is the week still going.
* **Telegram, owners only.** On Monday morning (01:00 UTC, 08:00 in Jakarta) each owner with a numeric Telegram id is
  sent the week that has ended and the one before it to compare with. A week with nothing in it is not sent. Writing
  `/report` to the bot gives the last four weeks at any time, so a change can be checked the same day. Team approvers
  and strangers get what they always got.

The median is used for time and tokens because one ticket that sat in a queue for two days, or one that used ten times
the tokens, would move a mean of a handful of tickets more than it says anything about the agents.

## Cost

Notation: n weeks shown (8 on the page, 4 on `/report`, 3 for the Monday message), E audit events of the four kinds
counted that fall in those weeks, M tickets merged in them, N all events in the log, O owners with a Telegram id.

| What | Cost |
|---|---|
| The numbers, one call of `outcomes::weeks` | 4 round trips (begin, `SET LOCAL jit = off`, the query, commit). The query: O(log N + E) through `audit_action_idx (action, at)`, plus O(M log N) to read the few events of each merged ticket through `audit_ticket_idx` and its row in `tickets` by primary key, plus n calendar rows; the medians sort M rows, O(M log M). Nothing older than the window is read, however long the log is. **Measured** on a scratch database with the same eight weeks: 21 ms with 14 thousand events in the log, 22 ms with 1.1 million (the first form of the query, with the window start taken from a CTE and plain joins, took 540-680 ms at 1.1 million: the planner could not see how few events the window held and scanned the log and `tickets`) |
| Health page | 1 more statement than before, at most one per page view |
| `/report` | 1 statement + 1 send |
| Monday message, every round of the chat bridge (about every 20 s) | 1 statement (the clock and two keys of `sync_state`), O(1) |
| Monday message, once a week | the numbers for 3 weeks, 1 statement for the owners, 1 send each, at most 2 writes: O(O) beyond the numbers. Messages per owner per week: at most 1 |
| Messages in a quiet week | 0 |

The number of weeks is written into the text of the statement, not passed as a parameter, and the start of the window is written out where it is used: a constant is what lets the planner see the window, and a parameter in a plan that is reused is not one. The events and the row of each merged ticket are fetched by `LATERAL` lookups so that the join cannot turn into a scan, and JIT is switched off for the statement because compiling would take longer than the query.

Failure modes: the first round after a deploy only remembers the week, so a deploy on a Wednesday does not send an old
one; a restart on Monday morning repeats nothing, because the week last reported is in `sync_state`; a send that
reached nobody is tried again after ten minutes (`chat_weekly_try:telegram`), not at every round, and the week is
marked done only when somebody was told or there was nobody to tell; a failed read of the numbers sends nothing and
tries again after the same ten minutes. If one of two owners is unreachable the other still gets the message and the
week is done: the retry is for a message that reached nobody.

## Not done

* Weeks are UTC. For an owner at UTC+7 a week starts on Monday at 07:00; a ticket merged early on Monday morning counts in
  the week before. A configurable time zone would move the week boundary and the Monday hour together.
* Tokens are the ticket's own counter (`tickets.tokens_used`), what the engine reported, not money. The price of a token
  depends on the plan the account is on.
* No comparison with the time a person took before the agents did the work, and no cost per ticket in money: both need
  facts the audit log does not hold.
* `/metrics` is unchanged (totals for Prometheus, which keeps its own history); the weeks are not exported there.
* A team approver does not get the report.
