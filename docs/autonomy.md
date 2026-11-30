# Autonomy: when the agents act alone and when they ask

tasklane can run fully on its own, always ask a person, or anything in between. You choose per repository, and a few rules decide per ticket. The model never decides how much freedom it gets: **fixed rules set the risk, and the model can only raise it.**

## The dial: three modes per repository

Set on the **Repositories** page, one repository at a time. New repositories start in `triage`.

| Mode | What tasklane does | When a person is needed |
|---|---|---|
| `watch` | Nothing. Issues are ignored. | Never (it is off). |
| `triage` | Reads the issue and the code and posts a plan, then **waits**. Once a person approves that plan, the agent writes the change and it goes on through review, CI and merge. An approval never changes the mode, so the next ticket asks again. | Always: every ticket waits for approval of its plan. |
| `full` | Plans, writes the change, opens the pull request, has a second agent review it, checks CI, and **merges to your development branch by itself**. | Only when something fails, or when the repository chose to be asked about risk (below). |

## When a ticket runs on its own (the autonomous path)

In a `full` repository a ticket goes from issue to merge with nobody pressing anything. The risk level, who wrote the issue, the paths the change touches and the size of the change are still worked out and written down on the ticket (so you can see them), but **they do not hold the ticket back**. What does stop it is a failure:

1. CI is red on the exact commit after the allowed number of tries.
2. The reviewer agent keeps asking for changes. A reviewer who is merely unsure and would like a person to decide is treated the same way: the work goes back to the developer with that note, and nobody is asked.
3. The developer fails, changes nothing when sent back, or the ticket runs out of its token budget.
4. The repository's branch rules refuse the merge on the server.

Then the ticket is `failed` and a person can retry or close it. tasklane merges **only the reviewed commit** into the development branch. Production is never touched; promoting it is yours.

## When a person is needed

| Situation | What happens | Who can approve |
|---|---|---|
| The repository is in `triage` mode | Every ticket waits for approval of its plan, and a change that touches a protected path or is very big waits again for that exact diff | team approver or owner |
| `.tasklane.yml` in the repository says `always_ask: true` | Every ticket waits, in any mode | team approver or owner |
| The ticket was made from a security alert | A person always decides | team approver or owner |
| **Ask a person about risky tickets** is ticked in the repository's Settings (careful setting, off by default) | In `full` mode: a ticket whose text matches a risk rule (L2: database migration, login or permissions, deploy or infrastructure, message templates, security or an outage; L3, owner only: secrets, payments, deleting or altering data, personal data), whose author is not a collaborator, whose change touches a protected path (CI and deploy config, Dockerfiles and compose files, `migrations/`, `.env`, key files, `CODEOWNERS` and the paths you add), is bigger than 800 changed lines or 200 KB, or on which the reviewer answers "escalate" waits for a person, for that exact plan or diff | L2 team approver or owner, L3 owner |

An approval is bound to a **hash of the exact plan or diff** it was given for. If anything changes, the approval no longer applies and a person is asked again. Only a person pressing a button counts: **a timer, a comment, or typing "ok" never approves anything.**

## When tasklane stops and hands over

| Situation | Result |
|---|---|
| CI fails twice | The ticket moves to `failed` for a person (they can retry or close it) |
| The developer agent fails three times, or the reviewer keeps asking for changes | `failed` |
| The ticket uses more model tokens than its budget (`TASKLANE_MAX_TOKENS_PER_TICKET`) | `failed` before another model run |
| The agent changes nothing, or CI never reports | `failed` with the reason |
| Nobody answers the reporter for 14 days, or nobody approves for 30 days | Closed as stale. The timer only closes; it never approves. |

A retry never skips review: only a commit a reviewer approved can go straight to merge.

## Turning the dial

| You want | Do this |
|---|---|
| Everything on its own, a person only when something fails | Mode `full` (the default behaviour of `full`) |
| Mostly on its own, but ask about risky tickets | Mode `full` and tick **Ask a person about risky tickets** in the repository's Settings |
| Always ask a person | Mode `triage`, or `always_ask: true` in `.tasklane.yml` |
| More protected areas (matter in `triage` mode, or in `full` with the careful setting) | Add `protected_paths` in `.tasklane.yml` (the console lists them, read-only) |
| Smaller changes only (same) | `max_diff_lines` in `.tasklane.yml` |
| A hard stop | Mode `watch`, or **Pause all work** in the console |
| Limit cost | `TASKLANE_MAX_TOKENS_PER_TICKET`, and `TASKLANE_MAX_DEV` for parallel runs |

A repository's own `.tasklane.yml` can only tighten these settings; it can never loosen them (see the [operations guide](operations.md)).

## Why it is built this way

An autonomous coding agent is useful only if you can say exactly when it may act alone. Here that is a short list of fixed rules on the real text and the real diff, with every escalation, approval and merge written to an audit trail. The agent never holds your credentials, never pushes and never merges: tasklane does, and only the commit that was reviewed.
