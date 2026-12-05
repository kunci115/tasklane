# Design documents

Status: draft 1. Stage 1 = GitHub as ticket source, Claude as agent engine, one organization per install.

| Document | Content |
|---|---|
| [01-flow-and-state-machine.md](01-flow-and-state-machine.md) | Ticket flow, every state, retries and budgets, claim table and leases, admission control, chat and device flows |
| [02-schema.md](02-schema.md) | Postgres tables |
| [03-plugin-interfaces.md](03-plugin-interfaces.md) | Contracts for ticket source, agent engine, notifier, chat channel, device adapter, memory |
| [04-threat-model.md](04-threat-model.md) | Assets, trust boundaries, 12 threats with controls and residual risk, tests owed |
| [16-verify-not-trust.md](16-verify-not-trust.md) | Acceptance criteria locked to the plan hash, a reviewer that says what it did not check, a reviewer on its own engine, and a review split in two; what each costs and what is not claimed |
| [15-mcp-for-developers.md](15-mcp-for-developers.md) | The orchestrator for a developer's own AI tool (Claude Code, Cursor, Codex, Gemini CLI) over MCP: a personal token, six tools to check where tickets stand, hand work over and answer the agent, no way to approve or merge, and the risks of giving a model that much |
| [14-app-reports.md](14-app-reports.md) | Reports from your own apps: the API an app's server calls (signed token, repositories a platform may write to, limits), what a person wrote fenced as data, the ticket always waits for a person, and where a report stands read back in ten plain words |
| [13-operations-numbers.md](13-operations-numbers.md) | The numbers behind "is it stuck, slow or expensive": the age of the oldest job a worker could take, runs by role over the last 24 hours (time and tokens), on `/metrics` and the Health page, and the watchdog's rules on them |
| [12-office-view.md](12-office-view.md) | The live map's Office view: each agent at its desk while it has a task, what it is doing now, what waits on trays, what needs a person, a merge stamped; what a poll costs and what is not done |
| [11-weekly-outcomes.md](11-weekly-outcomes.md) | The Results by week: merged, first try, median time to merge, tokens a ticket, what stopped and what people decided, on the Health page, on `/report` and to the owner on Monday morning; with the cost of each part |
| [10-quiet-notifications.md](10-quiet-notifications.md) | One living status comment per ticket on the source, and an approver's Telegram request answered in place: a person is told when they are needed and when the work ends, not at every step; with the cost of each part |
| [09-repository-environments.md](09-repository-environments.md) | Proposal: detect what a repository needs and prepare an offline environment for the agent, with the security limits to agree first |

Diagrams: [`../architecture`](../architecture).

## Measurement plan (before we promise any numbers)

1. Run 1, 2 and 4 CI runs at once and read the real wall time.
2. Time worktree creation plus dependency setup for a typical repo.
3. Count source API calls for one discovery sweep over N repos.
4. Run triage, dev and review on 5 old issues and count tokens.
5. Test duplicate detection on about 50 old issues: keywords only, trigram, and model compare.
6. Measure how often CI is red on a clean main branch (flake rate).

## Open questions

1. Implementation language and queue/workflow library (a custom Postgres queue is assumed in these documents).
2. Whether the state machine uses a workflow library or plain code with the checkpoint table.
3. Exact set of protected paths shipped as defaults.
4. How the setup wizard stores the ticket source and engine credentials.
5. Whether video is ever in scope for device adapters.
