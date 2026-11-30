# 08. Restart without downtime, and disk under control

Two operating problems of the live daemon, with the measured facts, the target design and the order to build it. Status: Part A built (A1 to A3, see below); Part B built (B1 to B5 in the cleaner, see `docs/operations.md`); Part D: D1 and D2 built, D3 and D4 built (branch `ops-steward`, see below). Labels: **[read]** seen in code, **[measured]** measured on a busy build host on 2026-11-20, **[guess]** not verified.

## Part A. Restart that does not take the console down

### Today
- `kill` makes the daemon finish every in-flight run before it exits. A develop run can last up to `dev_timeout` (default 1800 s) **[read]** `runtime.rs`, `ctx.rs`. The HTTP listener closes at the same moment the signal arrives, so the console is down until the old process is gone and the new one has started (2 minutes seen).
- Workers are spawned before the listener is bound (`main.rs:93` vs `:124`) **[read]**. A second daemon on the same address claims jobs, fails to bind and dies. Its jobs stay `running` until the 60 s lease expires.
- Two daemons on one database are safe for job claims (`FOR UPDATE SKIP LOCKED` plus a fence token, re-checked under lock in `begin()`) and for the reaper. They are **not** safe for `sync_once` settle passes, PR-feedback sync, hourly housekeeping and the chat poller: nothing makes them run once **[read]**. Telegram `getUpdates` from two pollers conflicts.
- Fencing protects database writes only. A worker whose lease was reaped can still push, comment or open a PR **[guess]**.
- `/readyz` knows nothing about draining. `drain` must not reuse the owner's `paused` flag.

### Target
Split what must be always up from what may take its time.

```mermaid
flowchart LR
  U[Browser / webhook] --> W[web role<br/>console, API, webhook]
  W --> PG[(Postgres)]
  K[worker role<br/>claim, run, reaper] --> PG
  L{{advisory lock<br/>leader}} --- K
  K --> S[sync, PR feedback,<br/>housekeeping, chat]
```

1. **Roles.** *(built, A3)* `TASKLANE_ROLE=web|worker|all` (default `all`, nothing changes for existing installs). `web` serves the console, API and webhooks and holds no job. It is stateless and restarts in seconds. `worker` claims and runs jobs. Restarting `web` never waits for a run.
2. **Ordered shutdown.** *(built, A1)* Bind the listener first, then start workers. On `SIGTERM`: (1) stop claiming, (2) drain workers up to `TASKLANE_DRAIN_SECS`, (3) hand a still-running job back with `queue.defer` (no attempt used) instead of waiting for `dev_timeout`, (4) close HTTP last. `readyz` returns 503 while draining and `healthz` stays 200. Compose gets `stop_grace_period`.
3. **Leadership for singleton loops.** *(built, A2)* `pg_try_advisory_lock` on a dedicated connection. Whoever holds it runs sync, PR feedback, housekeeping and the chat poller. The lock is released by Postgres when the connection dies, so a crash never leaves a stale flag. Two workers can then overlap during a handover.
4. **Handover.** The new worker starts and takes the lock only after the old one has released it; the old one drains and exits. Job claims were already safe in parallel.
5. **Instance id.** *(built, A1)* The lease owner is `tasklane-{pid}` today; it becomes `host-pid-random` so two daemons never share it.
6. **Rule for overlap.** During a handover the old binary may meet a database already migrated by the new one. Migrations are expand-only (add, never drop or rename in the same release).
7. **Source side effects.** *(not built: the fence still protects database writes only)* After a lost lease the worker must not push or comment. Each side effect re-checks its fence immediately before acting.

### Build order
Status: **A1, A2 and A3 are built** (branch `restart-without-downtime`); not yet running on the live host. A1 bind first, ordered shutdown, `readyz` draining, instance id. A2 advisory-lock leadership. A3 role split and a `restart.sh` that restarts `web` alone. Each is shippable alone; A1 alone cuts the console outage to the time of the bind.

### Done when
Status: the tests for these are in `crates/tasklane-server/tests/restart.rs`; the first bullet (a restart of `web` during a real develop run) has not been tried on the live host.
- Restarting `web` while a develop run is in flight keeps the console answering `/readyz` 200 within 5 s, and the run is not interrupted.
- A `worker` restart loses no attempt (job deferred, not failed).
- A test starts two daemons on one database and shows sync, PR feedback and chat each run in only one.

## Part B. Disk

### Measured today **[measured]**
Root volume 489 GB, 400 GB used, 64 GB free (87%). The built-in brake holds a new dev run at 20 GB free.

| Where | Size | Reclaimable | What it is |
|---|---|---|---|
| Docker build cache | 90.3 GB | 88.8 GB | 1,674 entries |
| Docker images | 156.7 GB | 111 GB | 750 images, 117 of them staging tags of one application (about 1 GB each, one per commit), plus old CI and test images |
| Docker volumes | 23.6 GB | 22 GB | 60 unused anonymous volumes and many `*_db-data` volumes left by the test lanes of one application (largest 5.1, 3.5, 3.3, 3.2, 2.8, 2.0 GB) |
| `~/Projects/llm-cpu-membw` | 60 GB | partly | 51 GB models, 8.4 GB Kaggle output |
| `~/Projects/tasklane/target` | 28 GB | yes | cargo build output |
| the daemon's own `target` directory | 6.7 GB | yes | cargo build output |
| `/var/log`, `/tmp` | 1.7 GB, 2.2 GB | little | |

About 220 GB looks reclaimable in Docker alone; some images and volumes are shared or hold data, so the real figure is lower and must be proven by a dry run. Nothing was deleted for this analysis.

Causes: (1) every staging build adds an image and nobody removes the old tags; (2) every build lane leaves a database volume behind; (3) build cache grows without a cap; (4) cargo `target` directories are never swept; (5) the brake only reacts at 20 GB, which is too late to plan around.

### Principles
- **Classify by what loss costs**, not by size: *rebuildable* (build cache, dangling and superseded images, cargo target, sandbox workspaces), *recoverable* (images that can be pulled again), *irreplaceable* (volumes that may hold data, models, research outputs). Only the first two classes are ever deleted by the daemon. The third is reported, never removed.
- **A delete is planned, shown, then done.** Every pass first produces a plan (what, how many bytes, why it is allowed), the plan is stored, and only then executed. A dry-run mode is the default for the first release.
- **Protected set wins.** Anything used by a running container, a running or queued ticket, a pinned name, or newer than its minimum age is untouchable.
- **Budgets with watermarks**, not one panic threshold.

### Architecture

```mermaid
flowchart LR
  C[Collectors<br/>docker, workspaces, cargo, logs] --> I[(inventory)]
  P[Policy<br/>class, min age, keep N, protected] --> PL[Planner]
  I --> PL
  PL --> PLAN[(gc_plan + audit)]
  PLAN --> X[Executor<br/>rate limited, one class at a time]
  X --> D[Docker / filesystem]
  W[Watermarks<br/>soft, hard, critical] --> PL
  W --> A[Admission<br/>hold dev runs]
  I --> M[/metrics + Health page/]
  X --> M
```

1. **Collectors** read sizes per owner and class (Docker API: images with tags and age, volumes with `UsedBy`, build cache; filesystem: workspaces, cargo `target`, logs). Read only.
2. **Policy** (a config file, defaults in code):
   - images: keep the newest N tags per repository (default 5), never delete an image in use or younger than 7 days; drop untagged and superseded.
   - build cache: keep a cap (default 30 GB), prune oldest first, `filter until=168h`.
   - volumes: only anonymous volumes unused for more than 7 days and whose name matches a configured throw-away pattern (`*_db-data` from test lanes). Everything else is report-only. (Leftovers, added 2026-11-30: see *Leftover volumes* below.)
   - workspaces: sandbox and worktree directories of closed tickets older than 3 days.
   - cargo `target` of repositories: report-only unless the owner enables it.
3. **Watermarks** on free space, in order: **soft** (below 100 GB: run a plan for the safest class on the next housekeeping tick), **hard** (below 50 GB: run all deletable classes, and hold new dev runs), **critical** (below 20 GB: the existing brake, no new runs, owner alert). Hysteresis so the state does not flap.
4. **Planner and executor.** Plan rows are stored in `gc_runs` and `gc_items` (class, ref, bytes, reason, status). The executor takes one lock (advisory) so only one daemon deletes, works one class at a time, throttles itself, re-checks each item's protection right before deleting it, and records success or failure. A failure never aborts the pass.
5. **Observability.** `/metrics`: free bytes per volume, bytes per class, reclaimed bytes, plan size, deletion errors, time since the last good pass. Console Health page shows a bar per class, the last plan and a button *Run now (dry run)*. Audit events `gc.planned`, `gc.deleted`, `gc.skipped`.
6. **Alerting.** Owner is told once when the state moves to hard or critical, and once when it returns to normal (uses the notification work in Part C).
7. **Safety.** Off by default (`TASKLANE_GC=off|dry|on`). The first release ships in `dry` and writes plans only. `on` is the owner's switch. Size and age rules are checked against the plan, not the live state, so a bug in a collector cannot enlarge what is deleted beyond the plan.

### Service levels (what "done" means)
- Free space stays above 50 GB on 99.9% of days; the hard watermark triggers at most once a week once the backlog is cleared.
- A plan is produced within 60 s and executes at a bounded rate (no more than one I/O heavy delete at a time).
- Zero deletions of anything in the protected set, proven by a test with a fake Docker.

### Build order
B1 collectors and the inventory page (read only, no delete). B2 policy plus planner and the `dry` mode, with `/metrics`. B3 executor for rebuildable classes only. B4 watermark admission (hold dev runs at hard). B5 owner alert. The first one-time cleanup of the existing backlog is done through the planner in `dry`, reviewed by the owner, then executed.

## Part C. Telling the owner (shared)
Both parts need to reach a person without the console open. The existing Telegram bridge announces approvals but sends nothing for a failed ticket on a GitHub-origin ticket, uses a column compare instead of an outbox, retries without backoff, and is untested against the real API **[read]** `chat.rs`. A notification outbox (per event and destination, claimed with `SKIP LOCKED`, attempts, backoff, dead letter) is the shared piece; it is specified separately before it is built.

## Part D. A destructive action starts as an issue, and one agent answers for operations

Added 2026-11-20 at the owner's request: deleting things should not just happen. It is opened as an issue first, a person approves it by the same rules as code, and one agent is responsible for what runs.

### The flow
1. **Plan becomes an issue.** When a pass finds anything to delete, it opens an issue in the operations repository (`TASKLANE_OPS_REPO`, default none = today's behaviour) titled "Disk cleanup <date>: N items, X GB". The body is the plan: free space before, counts and bytes per class, the largest items, what was kept and why (in use, young, newest five, protected), and the plan hash. The same plan is stored in `gc_runs` and linked to the ticket.
2. **Level from risk, approval bound to the plan.** The ticket enters `awaiting_approval` at a level derived from what is in the plan: **L1** (automatic, issue is a record) for rebuildable classes under the pass budget (default 20 GB) — superseded staging images, build cache; **L2** (team approver) for any volume, or a plan over the budget; **L3** (owner) for a plan over 100 GB, any item outside policy, or critical disk state with a protected item in the way. The approval is the existing one: bound to the plan hash, so a changed plan needs a new approval.
3. **Execution only of what was approved.** The executor runs the items of the approved hash, re-checks protection before each one, and skips what became protected. It never adds items.
4. **Result on the issue.** The pass comments the result (deleted, skipped, failed, free space before and after) and closes the issue. A failure fails the ticket, so it shows under Needs you.
5. **Emergency.** At the critical watermark the executor may run the L1 class without waiting, and says so on the issue afterwards. Nothing above L1 ever runs unapproved.

### The steward
One standing, read-only agent role (`steward`) answers for everything that runs on the host, with no write access of its own.
- **Reviews every plan before a person sees it**: checks the protected set against live Docker state, compares the size with the last passes, flags what is odd (a volume that is not empty, an image used by a ticket in the last days, a plan three times the usual) and comments a recommendation (approve, hold, change) in plain language. A person still decides.
- **Daily operations report** as one issue: disk and the cleaner's last passes, restarts and their drain results, leader status, jobs waiting and the oldest one, failed or given-up runs, and anything stuck. Each problem it finds that has no ticket gets one, with the evidence.
- **Does not act.** It opens issues and comments; execution stays with the executor and the approval path.

### Build order
D1 ops repository setting, plan-to-issue and result-to-issue with the L1/L2/L3 rule and plan-hash approval. **Built**: `TASKLANE_OPS_REPO`, `TASKLANE_GC_AUTO_GB`, `gc/level.rs` (the level rule and the plan hash, unit tested), `gc/ops.rs` (issue, ticket, one open issue at a time, result and close), migration 0036. The L1 ticket is created `queued` (nothing waits) and ends `closed_done` through one new edge `queued -> closed_done` for the orchestrator. D2 executor runs only an approved hash. **Built**: the approval enqueues a `gc` job instead of `develop`; the job recomputes the hash from `gc_items`, needs an `approvals` row for exactly that hash when the recomputed level is above L1, re-checks protection before each item and fails the ticket on a failed item. Not built: the L3 reason "critical disk state with a protected item in the way" (a protected item is simply skipped), and no public link to the console in the issue body. D3 steward role. **Built** (branch `ops-steward`): the `steward` role of engine-claude (read-only, same tool rules as triage and reviewer, JSON schema `recommendation`, `summary`, `risks`, `anomalies`, `questions`), six cases in `evals/cases/steward.jsonl`, `steward/plan.rs` (facts, run, comment, two fixed rules that can only raise the answer), migration 0037 (columns on `gc_runs`), the approval hidden from Needs you, the ticket list and the chat announcement while the review runs, the advice on the ticket page, `TASKLANE_STEWARD` (default off) and `TASKLANE_STEWARD_SECS`. A failure or a timeout never blocks the approval. Not built: a steward comment on level 1 plans (they run at once, so a comment would come after the deletion and add a model run to every hourly pass), and no run against a real model has been made. D4 daily report. **Built**: `steward/report.rs` and the leader loop `spawn_report` (`TASKLANE_REPORT_HOUR`, one issue a day, the previous one closed, a retry after 15 minutes, follow-up issues by stable key, at most 3 a day, `ops_reports` and `ops_followups` in migration 0037). Not built: audit events for restarts, drains, leader changes and plug-in errors (the report says "none recorded" until something writes them), and no run against a real model or a real GitHub. Until D1 and D2 ship, `TASKLANE_GC=on` (switched on by the owner on 2026-11-20 after reading the first plan) deletes by policy on its own, every hour and when free space drops under a watermark, and records each pass in `gc_runs`; D1 and D2 put the approval in front of it.

### Leftover volumes (added 2026-11-30)

**Why.** The rule above is right for a volume somebody may have wanted, and wrong for the one rubbish the host makes every hour: each CI job of the orchestrator runs a Postgres service container, and the runner removes the container without its anonymous volume. 203 of them, 63 GB, built up in a week; the pass that runs every hour plans no volume at all (a safe pass is images only) and a volume was always level 2, so nothing took them unless the disk fell below the hard mark and a person approved. A systemd timer that ran `docker volume prune` was the first answer; the owner asked for it to be part of the Health page's cleaner instead, so that one place decides what may be deleted and shows what was.

**What.** `TASKLANE_GC_LEFTOVER_VOLUME_HOURS` (default 0 = off). With a number above 0 a volume that is **anonymous** (a 64-hex name, so nobody chose to keep it), that **no container has** (running or stopped) and that is older than that many hours (instead of `TASKLANE_GC_VOLUME_MIN_AGE_DAYS`) is a *leftover*:

- the planner puts it in every pass, safe ones included, so the hourly pass takes it at any free space; every other volume is as it was (a full pass, a pattern, level 2);
- it is **level 1** (`level_for`): no approval, inside the `TASKLANE_GC_AUTO_GB` budget (a first pass over a backlog bigger than that is level 2 and waits, once);
- the executor is unchanged: it asks Docker again before each delete and skips what a container has meanwhile, and Docker itself refuses a volume in use;
- the Disk card says that leftovers are cleaned, and its Volumes row counts them like any other plan.

**What it does not do.** A named volume is never a leftover, whatever its age: a database volume, say, and the volumes of a build lane keep their old rules. A protected name (`TASKLANE_GC_PROTECT`) is never planned, and one that became protected after a plan was made makes the plan level 3.

| What | Cost |
|---|---|
| Planning leftovers | nothing beyond the volume list the pass already reads: O(V) for V volumes, one comparison each |
| The level | O(L) for the L lines of the plan, one name check each |
| Deleting one | one `docker volume rm`, as for every volume |

Tests: `gc/planner.rs` (off by default; a safe pass takes the leftovers and no other volume; young, in use and protected are kept), `gc/level.rs` (level 1 when on and anonymous, level 2 for a named volume or over the budget, level 3 for a protected name), `tests/gc.rs` (a safe pass removes the one leftover through the fake Docker, the next hour has nothing to do) and `tests/gc_ops.rs` (the issue says level 1 and the plan runs at once; a named volume on the owner's list still waits).

### Done when
- A plan with a volume cannot execute until a person with the right role approves that exact plan; a test changes the plan after approval and sees it refused.
- Every deletion on the host can be traced from an issue to `gc_items` rows to an audit event.
- The steward's comment appears on the issue before the approval prompt reaches anyone. Tested against fake plug-ins (`tests/steward.rs`, `tests/chat.rs`, `tests/gc_console.rs`); the real model is not yet in the loop.
