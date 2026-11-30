# 13. Operating numbers: is it stuck, is it slow, is it expensive

Status: implemented (see CHANGELOG). The cost of every part is stated, as in notes 10 and 11.

## The problem

`/metrics` was switched on and nothing read it: no page, no rule, no message. What it held was also a record of what
had happened (tickets by state, tokens by role since the beginning), not of what is happening, so three questions
could not be answered from it:

* **Is the work stuck?** `/readyz` says the daemon answers and its plug-ins answer. It cannot say that every worker is
  idle while a job that could run has waited an hour, which is what a wedged claim loop or a lost leader looks like.
* **Is it slow?** The only time in the numbers was ticket creation to merge. How long a developer run takes, and
  whether that moved after a change of model or prompt, was nowhere.
* **Is it expensive?** Tokens were a total since the first ticket and by role since the first run, so a runaway loop
  today was a small step on a large number.

## What it does

* **Three more series, always there** (`ops::collect`, one set of queries for `/metrics` and the Health page, so the two
  cannot disagree):
  `tasklane_queue_oldest_ready_seconds` (the oldest job a worker could take now: queued, due, and its repository not in
  watch mode, because a watched repository's jobs are left alone on purpose), `tasklane_paused`, and by role over the
  last 24 hours `tasklane_runs_24h`, `tasklane_run_seconds_median`, `_p95`, `_max` and `tasklane_role_tokens_24h`.
  `tasklane_jobs{status}` now has every status, 0 included: a rule that asks "is anything running" needs the series to
  exist while nothing does.
* **The Health page** has a "Last 24 hours" card (runs, median, slowest 1 in 20, longest, tokens, by role), and its Work
  queue card uses the same "oldest job a worker could take" instead of counting jobs of watched repositories as waiting.
* **The watchdog** (`contrib/watchdog`, outside the daemon, every five minutes) reads `/metrics` when `WATCHDOG_METRICS=1`
  and says, on Telegram, with the rules of the other checks (two runs in a row before the first message, a reminder every
  six hours, the end said once):

  | Check | Wrong when |
  |---|---|
  | work queue | the oldest job a worker could take has waited more than 10 minutes **and nothing is running** (not while every worker is busy, not while paused) |
  | disk cleaner | it has not finished a pass for 4 hours (it runs every hour); not watched when it is off |
  | model tokens | the last 24 hours used more than `WATCHDOG_TOKENS_24H` (not watched unless set) |
  | metrics | the daemon is ready but `/metrics` cannot be read, so a rule does not go quiet because the numbers went away |

  A series the daemon does not give (an older daemon, a cleaner that is off) is neither good nor bad: the check keeps its
  memory and says nothing.

Why "and nothing is running" for the queue: a ticket waits for a free worker, for CI, for a repository's turn, and a
developer run can take 25 minutes, so a long wait alone is normal. Workers that are idle while something could be taken
is not. It is also why the series is the age of the oldest job *a worker could take*: the claim query leaves a watched
repository's jobs alone, and counting them would make a repository the owner paused look like a stuck daemon for days.

## A defect found on the way

`runs.job_id` referenced `jobs(id)` with no `ON DELETE` action, and housekeeping deletes finished jobs after 30 days.
The first job older than that which had a run would make that statement fail, and the two after it (old console
sessions, chat hints) were never reached: from about a month after the first run, every hour. Migration 0043 keeps the
run and drops the link (`ON DELETE SET NULL`), which also keeps the tokens-by-role total whole. A test inserts an old
job with a run and a session that ran out and checks both are handled.

## Cost

Notation: Q jobs queued, W jobs running, R rows in `runs`, N runs in the last 24 hours, r roles.

| What | Cost |
|---|---|
| `/metrics` scrape, Health page | 3 more statements. Running count O(W) (`jobs_lease_idx`); oldest ready job O(Q) (`jobs_claim_idx`, a handful of rows); runs of the day O(log R + N) through `runs_started_idx` (migration 0043) and O(N log N) for the percentiles. Nothing grows with the age of the system |
| The extra lines | 2 + 5r series |
| Watchdog, every five minutes | 1 more request (`/metrics`, 5 s limit, at most 2 MB read) and O(size of the text) to read it; messages as for the other checks |

## Not done

* **No history.** The numbers are the state now and the last 24 hours. A graph over weeks needs something that scrapes
  and keeps them (Prometheus, Zabbix); `/metrics` is in the format they read. Nothing here installs one.
* **A run that failed leaves no row** (`runs` is written when a run ends well), so failures are counted only where a job
  gives up (`tasklane_jobs{status="failed"}`). A rule on retries needs the failure recorded first.
* **No latency by ticket kind or by repository**, and no tracing.
* **The token limit has no default**: a good number depends on the plan the account is on.
