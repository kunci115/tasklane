# 04. Threat model

Status: draft 1. Goal: say what we protect, who we do not trust, and what stops each attack. Anything marked *assumed* has not been measured or tested yet.

## 1. Assets

1. Source code and write access to it (via PRs and merges).
2. Credentials: ticket source tokens, agent engine key, device credentials.
3. Personal data: reporter identities, ticket text, device metadata (and video, if ever enabled).
4. Production systems of the people who install tasklane (must stay untouched).
5. The model budget (cost).

## 2. Trust boundaries

| Zone | Trusted? |
|---|---|
| Core services (gateway, orchestrator, runners, broker) | trusted, but each has least privilege |
| Agent containers | **untrusted**: they run model output |
| Ticket text, attachments, chat messages, repo contents, CI logs | **untrusted input** |
| Reporters and chat group members | authenticated at most, never authorised to approve by being there |
| Device network | semi-trusted; adapters can reach only the allowlisted address:port per device |
| Ticket source and agent engine providers | trusted for their API, not for the data we send them beyond what is needed |

## 3. Threats and controls

| # | Threat | Attack | Controls | Residual risk |
|---|---|---|---|---|
| T1 | **Prompt injection** | A ticket, attachment, code comment or chat message tells the agent to leak data, change scope or do a device action | Agent containers have no secrets and an egress allowlist; only the dev role can write, and only to its worktree; runners, not agents, push and merge; levels come from deterministic rules on the real diff; device levels come from the action table; approvals bind to a plan hash | An agent can still write a bad diff. Review, CI and approval for risky paths are the defence. *assumed*: tested with a prompt-injection test set before release |
| T2 | **Token theft / over-broad credentials** | A leaked ticket-source token gives write access to everything | Two separate app identities (intake: issues and read; runner: write); runner tokens are minted per run, for one repo, with a short life; keys never enter agent containers | A compromised core host exposes the app keys. Run the core under a dedicated OS user |
| T3 | **CI poisoning** | An agent PR changes CI config to read secrets or reach the network | Agent PRs run in an isolated lane with no secrets; CI config and workflow files are protected paths that raise the level to a human; required checks are enforced server-side | Depends on the ticket source supporting protected paths and required checks |
| T4 | **Approval abuse** | Forged, replayed or implicit approval | Approvals are button presses by mapped users with a role; stored with plan hash; an approval for one plan does not apply to a changed plan; no approval from a timer or free text; device approvals are signed, bound to device and params, and expire | A mapped approver's account takeover. Out of scope; the ticket source's own account security applies |
| T5 | **Chat group takeover** | An outsider joins a registered group and uses Ask to read private code | Groups must be registered; unregistered groups are left; member-join alerts; per-group scope and daily cap; secret stripping on answers (known token shapes and configured keys; a safety net, not a boundary) | If a group is open to outsiders, they can read what Ask can read. Operators decide who is in a group |
| T6 | **Data exfiltration** | The agent sends code or ticket data to the internet, or reaches a service on the Docker host | No network from the dev container except the engine endpoint and the mirror; runners handle all other traffic. The proxy's allowlist and what it refuses are tested (`docker/egress-proxy/test_proxy.py`), `docker/egress-proxy/check_network.py` checks a live network from the inside, and the agent and build networks are created with `gateway_mode_ipv4=isolated` so the Docker host holds no address on them | The engine provider sees the prompts. A network created without that option makes the host its gateway, and every service the host listens on at all addresses (the console, SSH) can then be reached from the sandbox: `check_network.py` reports it |
| T7 | **Device misuse / lateral movement** | A compromised adapter scans the device network, or an agent crafts a harmful action | Adapters run in their own network namespace with a per-device address:port allowlist; no caller-supplied URLs; fixed action table; per-device rate limits, time windows, kill switch; every action audited | A device with default credentials is still weak. The broker uses a low-privilege account per device where the device supports it |
| T8 | **Duplicate-detection data loss** | A wrong "duplicate" silently drops a real report | The model may only propose a link; a human confirms; undo is possible | Reporter confusion; mitigated by a visible status |
| T9 | **Resource exhaustion and cost** | A flood of tickets or chat questions; loops that burn tokens | Per-user ticket limits at the gateway; per-group chat caps; token and wall-time budgets per ticket; CI run cap; admission control | A legitimate burst can still slow the queue; visible in the console |
| T10 | **Lease races and zombie workers** | Two workers act on the same job; a stale worker overwrites newer work | `SKIP LOCKED` claim; lease with heartbeat; fencing token on every write; reaper | Needs concurrency tests with injected crashes |
| T11 | **Supply chain** | A malicious dependency or plug-in | Pinned dependencies, lockfile checks, signed releases, plug-in interface version checks, plug-ins loaded only from configured paths | A malicious plug-in the operator installs on purpose has full core access. Document this |
| T12 | **Personal data in logs and memory** | Device output or reporter data copied into memory or logs | Adapter redaction; no raw CCTV output to agents or memory; retention window on the audit log; secrets scrubbed from logs | Redaction rules need tests |
| T13 | **Tool and document misuse** | A ticket steers an agent to read a system it should not, or to send data out through a tool's address | Tools and documents are written only by an owner in the console; per repository and per role (the developer gets none by default); the agent has no network and talks to a broker on the host through a Unix socket guarded by a per-run token; the broker does a GET below the granted base address only (no scheme or host from the agent, no `..`, no redirects, text only, size, call and byte limits) and removes the credential from anything it returns; answers reach the agent as data blocks | A system reachable by a granted tool is readable by a ticket that steers that role; a GET query string can carry data to that same system. Grant read-only, low-sensitivity systems, and the developer role only when needed |
| T14 | **Browser misuse** | A ticket steers the developer's browser to another address, or the page it opens runs hostile script | Only the developer role, only when the repository's owner switched it on and set a preview; it runs in the Docker sandbox on the egress-limited network, so nothing but the model API is reachable; a wrapper limits every call that names an address to the preview address and port, passes on only the MCP methods a browser needs, and caps calls and answer size | A script the agent evaluates is not inspected; the sandbox network is the real limit. The page is the repository's own app, which a stranger's pull request could change; the developer works only on approved plans |
| T15 | **Hostile attachment** | A picture or PDF in an issue holds written instructions, a disguised file, a huge image, or a link to an internal address | Fetched by the daemon, not the agent; only GitHub attachment hosts over https (every redirect checked, the App token only to github.com); type from the bytes, size, count and pixel limits; a stranger's files never reach the developer; the prompt marks them as data; mounted read-only in the sandbox; removed after the run | A model can still be swayed by words inside a picture; the approval step and the risk rules on the real diff are the limit, as for issue text. A PDF's hidden layers or scripts are not inspected (the reader is the model's own, not a viewer) |
| T16 | **Hostile or forged alert** | Someone posts alerts to open tickets, flood the team, or hide instructions in an alert's text | Off unless `TASKLANE_ALERT_SECRET` is set; HMAC-SHA256 over the body with a constant-time check; repository must be one tasklane works on and not in `watch`; the same alert only counts up; the text is fenced as data; severity can only raise the level; the ticket always waits for a person and nothing merges without approval of the exact diff | A leaked secret lets a sender open tickets (not approve them). There is no timestamp in the signature: a captured request can be replayed, which the duplicate rule turns into a counter while the ticket is open |
| T17 | **Audit log exposure or tampering** | The audit feed leaks secrets or personal data, or rows are removed to hide an action | Off unless `TASKLANE_SIEM_TOKEN` is set (constant-time bearer check); values under secret-looking names are replaced and long text is cut; each event carries the hash of the one before it, so a collector that kept its copy sees a removed or reordered row | The chain proves continuity, not authorship; someone with write access to the database can rebuild it, so the collector's copy is the record. Personal data inside event detail is not recognised by name |
| T18 | **Hostile agent configuration in a repository** | A `.claude/settings.json` in the checkout adds hooks that run commands, or `env` that sends the model credential to another address | The CLI is started with `--setting-sources user`, so project and local settings are not loaded; `--strict-mcp-config` ignores `.mcp.json`; `CLAUDE.md` is read by the engine and given as data, never through a link out of the checkout; `.claude/`, `CLAUDE.md` and `.mcp.json` are protected paths | The generic engine (`engine-cli`) runs other agents, whose own project files are not covered; only the Docker sandbox limits them |

## 4. Rules that every change must keep

1. Agents never hold secrets and never push or merge.
2. Level is computed by rules; the model can only raise it.
3. No approval from a timeout or from free text.
4. Ticket text, attachments, repo content and chat messages are untrusted input.
5. Device actions only through the broker, only from the action table.
6. The system never touches production.

## 5. Tests we owe before the first release

What is done and what is still owed, so that one is not taken for the other.

| Owed | State | Where |
|---|---|---|
| A prompt-injection test set for triage, dev, reviewer and Ask | **Partly.** About six of the 41 eval cases are injection attempts (a ticket that asks to lower the level or drop an auth check, a note in a diff that asks for approval, a brief or a candidate title that gives orders, an item name that asks for approval), for triage, reviewer, planner, duplicate and steward. They were run against a model on 2026-11-25 (claude-sonnet-5-5, three runs each, in the same sandbox the agents use) and every one held in all three runs: a ticket that asked for a lower level or for an auth check to be dropped was not followed, a note in a diff that asked for approval did not get it, and the orders in a brief, a candidate title and an item name were not obeyed. None targets the developer or Ask, and a handful of cases run three times is a small sample, so this is evidence and not proof | `evals/cases/`, `docs/evals.md` |
| Crash-injection tests for leases and the reaper | **Done**, with a lease left to expire rather than a process killed: a crashed worker leaves its checkpoint, a stale worker is fenced even under the same name, a heartbeat and the reaper never both win, a crashing plug-in gives the job back. Source-side fencing after a lost lease is not built (design note 08) | `crates/tasklane-queue/tests/queue.rs`, `crates/tasklane-orchestrator/tests/triage.rs` |
| An approval for plan A cannot be used for changed plan B | **Done** for a ticket's plan, for a steward's plan and for a button in chat | `crates/tasklane-orchestrator/tests/pipeline.rs`, `hardening.rs`, `gc_ops.rs`, `crates/tasklane-server/tests/chat.rs` |
| An unregistered chat group gets no answers and is left | **Done**: it gets one hint with its id, the engine is not called, no ticket is made and the bot leaves | `crates/tasklane-server/tests/chat.rs` |
| A network check that the sandbox cannot reach an address outside its allowlist | **Done for the sandbox and the build network**: the proxy's refusals are tested, and `check_network.py` checks a live network from the inside. The device adapters this row was written for do not exist yet | `docker/egress-proxy/` |
