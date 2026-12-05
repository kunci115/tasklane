# 16. Verify, do not trust: criteria, a reviewer that says what it did not check, and a second pair of eyes

Status: built (0.1.0-alpha.11). Everything here is opt-in or leaves a ticket without criteria exactly as it was.

## The problem

tasklane approves a plan by its hash and merges the exact head that was reviewed and passed CI. Two things were still taken on trust:

1. **"Reviewed" meant "one model looked".** The reviewer was the same kind of model as the developer, read the diff once for everything, and its approval said nothing about what it had not looked at.
2. **The plan was prose.** An approver agreed to a paragraph, and the reviewer judged the diff against the ticket as it understood it. Nothing said, in a form that could be checked, what "done" is.

## What was built

| Part | What it does | Where |
|---|---|---|
| **Not checked** | The reviewer always lists what a person should not assume it verified (code not run, data it cannot see, a file it did not open). The list is kept in the review's audit event and shown in the status comment ("Not checked: …") and the ticket timeline. An empty list (everything checked) is told apart from no answer (an engine that does not say). | `steps/review.rs`, `status.rs`, `console/tickets.rs`, `engine_claude.py` |
| **Acceptance criteria** | Triage writes 2 to 6 checkable statements. They are appended to the plan text, so the approver reads them with the plan and `plan_hash` covers them: changing a criterion is changing the plan. They are also kept as a list in `tickets.criteria` (migration `0047`). | `steps/triage.rs` |
| **Criteria answered** | The reviewer answers `met`, `unmet` or `unclear` for each, with evidence. `unmet` and `unclear` become `criteria_unmet` findings, a new category in the fixed list and one of the hard ones: it holds back a change the reviewer called "approve", and in the last round it stops the ticket for a person like a bug does. A criterion the reviewer leaves out is `unclear`. | `steps/review.rs`, `tasklane-core/src/review.rs` |
| **A reviewer on its own engine** | `TASKLANE_REVIEWER_ENGINE_CMD` starts a second engine plug-in used only for the reviewer role, so the code can be judged by a different model than the one that wrote it. Cancel, sweep and the readiness check cover both. `doctor` warns when it is the same command as the developer's. | `ctx.rs`, `messages.rs`, `doctor.rs`, `config.rs` |
| **Review split in two** | `TASKLANE_REVIEW_SPLIT=1`: a standards reviewer (`bug`, `security`, `missing_tests`, `repo_rules`, `performance`) and a specification reviewer (`ticket_mismatch`, `breaks_existing`, `criteria_unmet`, given the criteria). They do not see each other's answer and each is heard only on its own categories. The stricter verdict wins; the not-checked lists join. | `steps/review.rs` |

## Decisions and why

- **Criteria live in the plan text, not next to it.** The hash already covers the plan text, so nothing about approval changes: no new thing to forget to lock.
- **The orchestrator, not the model, turns an answer into a decision.** The reviewer says `met`/`unmet`/`unclear`; the code makes the finding, overrides an "approve" that sits beside an unmet criterion, and counts rounds with the same rules as every other finding.
- **An engine that does not know criteria blocks nothing.** With no `criteria` key at all (a third-party engine written before this) the criteria are not checked and the review says so under "Not checked". Failing every ticket because an old engine cannot answer would be worse than saying it did not look.
- **The split reviewers run one after the other.** An engine runs one agent at a time unless `TASKLANE_ENGINE_CONCURRENCY` says otherwise, and the call timeout would then also count the wait. Each run gets the whole timeout and both are recorded in `runs`, so the token budget counts both. The price is latency.
- **Off by default where it costs.** The split doubles reviewer tokens; it is a switch. The second engine needs a second set of credentials; it is a setting. Not-checked and criteria cost a few lines in a prompt that already runs.
- **The second engine gets only the variables it names.** The main engine's keys are not handed to another vendor's process.

## Cost

| Part | Extra cost |
|---|---|
| Not checked | a few output tokens per review |
| Criteria | a few output tokens in triage and in review; one column |
| Reviewer engine | a second plug-in process; one more `describe` in the readiness check; O(1) |
| Split | one more reviewer run per review (about double the reviewer's tokens) |

## What is not done, and not claimed

- **Nobody has measured whether the criteria are good.** A vague criterion makes a vague check. The `evals` cases for "criterion not met" belong to the next pass; until then this is machinery, not a result.
- **No claim that two models miss different things.** It is the usual reasoning for a second opinion, not something measured on tasklane.
- **The cross-vendor path is tested with a fake second engine.** A real run of `engine-cli` with another vendor's command has not been done. `engine-cli` cannot restrict the agent's tool list (the read-only roles rest on the read-only mount of the Docker sandbox) and **does not report token use, so a reviewer that runs on it is outside the per-ticket token budget** (see [operations](../operations.md)). The split on such an engine doubles that unmetered use.
- **No soft warning before the token budget** and no per-repository budget; the hard stop (`TASKLANE_MAX_TOKENS_PER_TICKET`) is as it was.
- **The split runs the specification reviewer even when the standards reviewer already asked for changes**, so the developer gets both answers in one round. That costs tokens a cleverer scheduler could save.
