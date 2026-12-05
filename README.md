<p align="center">
  <img src="crates/tasklane-server/assets/brand/app-icon.svg" alt="tasklane logo" width="112" height="112">
</p>

<h1 align="center">tasklane</h1>

<p align="center"><strong>Open-source AI agent orchestration for GitHub issues.</strong><br>
Open an issue, get a reviewed pull request. You decide, per repository, how much a person has to approve.</p>

<p align="center">
  <a href="https://github.com/kunci115/tasklane/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/kunci115/tasklane/actions/workflows/ci.yml/badge.svg"></a>
  <a href="LICENSE"><img alt="License: Apache-2.0" src="https://img.shields.io/badge/license-Apache--2.0-blue.svg"></a>
  <img alt="Core: Rust" src="https://img.shields.io/badge/core-Rust-orange.svg">
  <a href="https://github.com/kunci115/tasklane/releases"><img alt="Release" src="https://img.shields.io/github/v/release/kunci115/tasklane?include_prereleases&label=release"></a>
  <img alt="Self-hosted" src="https://img.shields.io/badge/self--hosted-yes-brightgreen.svg">
  <a href="https://ko-fi.com/tasklaneproject"><img alt="Support tasklane on Ko-fi" src="https://img.shields.io/badge/support-Ko--fi-FF5E5B?logo=ko-fi&logoColor=white"></a>
</p>

<p align="center">
  <a href="#quickstart">Quickstart</a> ·
  <a href="#how-it-works">How it works</a> ·
  <a href="#autonomy-when-the-agents-act-alone-and-when-they-ask">Autonomy</a> ·
  <a href="#safety-model">Safety model</a> ·
  <a href="docs/operations.md">Operations guide</a> ·
  <a href="docs/design">Design</a> ·
  <a href="https://github.com/kunci115/tasklane/wiki">Wiki</a> ·
  <a href="CONTRIBUTING.md">Contributing</a> ·
  <a href="#support-the-project">Support</a>
</p>

<p align="center">
  <img src="docs/demo.gif" alt="tasklane console: the Overview, a ticket waiting for approval with the exact diff, the live map and the office view of the agents at work" width="860">
</p>

**tasklane** is a self-hosted pipeline that turns GitHub issues into reviewed pull requests with an AI coding agent, and keeps a person in charge of the steps you choose. It watches your repositories, plans the fix, asks a person to approve when you want that (always in `triage` mode, and for risky tickets in `full` mode if you ask it to), lets the agent write the change in an isolated git workspace, runs your CI, has a second agent review the diff, and merges **only the exact commit that was reviewed**. It never touches production.

It is the orchestration layer around an agent, not another agent: a durable job queue, deterministic risk rules, approvals, retries, an audit trail and a console. The agent (Claude today) is one replaceable part.

## Why tasklane

- **You stay in control.** Each repository is `triage` (a person approves every plan) or `full` (hands-off, and it can ask about risky tickets). Risk levels come from fixed rules (migrations, auth, secrets, CI and deploy config, payments, personal data); the model can only raise a level, never lower it. A timer never approves anything.
- **Approvals mean something.** An approval is bound to a hash of the exact plan or diff, and the plan includes its acceptance criteria. Change one line and the approval no longer applies.
- **The review does not take itself on trust.** The reviewer answers for each acceptance criterion, says what it did not check, and can be a different model than the developer (or two reviewers that do not see each other).
- **The agent holds no keys.** The daemon pushes and merges with short-lived, single-repository tokens. The agent runs read-only, or in a locked-down Docker container with no secrets.
- **Work survives crashes.** A Postgres queue with `SKIP LOCKED` claims, leases, heartbeats and fencing tokens means a job never runs twice and a dead worker's job is picked up again.
- **Two installs do not collide.** An install claims a repository on GitHub with an atomic ref; a second install on the same repository stays out of the way.
- **Bring your own agent or tracker.** Ticket sources, agent engines and chat channels are separate programs speaking JSON lines over stdio. Python plug-ins ship today; any language works.
- **One daemon, one database, no build step.** The web console is served by the daemon: setup, approvals, a live 3D map of agents at work (and an office where each agent has a desk), replay, and a conversation with the AI about a repository.

## How it works

![How tasklane handles an issue: triage, risk level, approval when needed, development, re-check, pull request, CI, review, merge](docs/img/how-it-works.svg)

1. **Triage.** A read-only agent reads the issue and the code and writes a plan with a few checkable acceptance criteria. In `triage` mode the plan waits for a person; in `full` mode the ticket goes on by itself, unless the repository asks about risky tickets. A ticket made from a security alert, an app's report or an AI tool always waits for a person.
2. **Develop.** After approval (or at once in a `full` repository), the developer agent edits files in a throwaway git worktree. It cannot push.
3. **Re-check.** tasklane scores the real diff with the same fixed rules. In `triage` mode (and in `full` with the risky-ticket setting) a protected path or a much bigger change than planned sends it back for approval of that exact diff.
4. **Pull request, review, CI.** tasklane opens the PR and a second agent reviews the diff at once (it answers for each acceptance criterion and lists what it did not check; it can run on another model's engine, or be split in two reviewers), so a change the reviewer sends back does not wait for a slow CI run on code that is about to change. Then it waits for your CI. Requested changes, and a red CI, go back to the developer, within a retry budget. Only a commit that was both approved and passed CI is merged.
5. **Merge.** Only the reviewed head commit is merged, into the repository's target branch (its default branch unless you set another, for example `dev`), and only if branch rules pass on the server. Promotion to production is outside the system.

## Quickstart

You need Docker with Compose, a GitHub account (or organization) and either an Anthropic API key or a Claude subscription.

Writing code starts only when there is room: by default **8 GB of free memory and 50 GB of free disk**. Docker Desktop often gives its virtual machine less than that. Give it more, or lower the limits in `.env`, for example `TASKLANE_MIN_FREE_MEM_MB=2048` and `TASKLANE_GC_HARD_GB=30`. A ticket that waits says why on its page.

```bash
git clone https://github.com/kunci115/tasklane && cd tasklane
export POSTGRES_PASSWORD=$(openssl rand -hex 16)
docker compose -f docker-compose.prod.yml up -d --build
docker compose -f docker-compose.prod.yml logs tasklane     # the admin token is printed once
```

Open <http://localhost:8080>, sign in with that token, and follow the **Getting started** card:

1. **Connect GitHub.** One click opens GitHub with the App already filled in; press Create, then Install and pick the repositories. No key files, no config file.
2. **Connect the agent.** Paste an API key, or a Claude subscription token from `claude setup-token`. Choose how the agent is isolated and press **Run the test**. The **Docker sandbox** (recommended) needs more than the command above; start with these files first (Docker Engine 26 or later):

   ```bash
   export DOCKER_GID=$(stat -c %g /var/run/docker.sock)   # macOS Docker Desktop: export DOCKER_GID=0
   docker compose -f docker-compose.prod.yml -f docker-compose.sandbox.yml up -d --build
   ```

   This gives tasklane the Docker socket, which is as powerful as root on that machine, so use a machine you dedicate to it. To also limit the agent to the model API, see the [operations guide](docs/operations.md).
3. **Choose repositories.** New ones start in *triage*: every ticket's plan waits for your approval before any code is written. Switch one to *full* when you trust it.
4. Open an issue. It appears on the Overview within a minute.

Run `docker compose -f docker-compose.prod.yml exec tasklane tasklane doctor` to check an installation (database, plug-ins, git, Docker). Put a TLS reverse proxy in front of port 8080 if the console is reachable from outside. Full setup, environment variables, backups and upgrade notes: [docs/operations.md](docs/operations.md).

| | | |
|---|---|---|
| ![Getting started](docs/screenshots/getting-started.png) | ![Connect GitHub](docs/screenshots/connect-github.png) | ![Connect the agent](docs/screenshots/connect-agent.png) |
| First start: a checklist says what to do next. | One click creates the GitHub App. | A key or subscription token, an isolation choice, and a test. |

## The console

Served by the daemon itself, responsive (laptop, tablet, phone), light and dark, installable as an app from Chrome or Safari.

| | |
|---|---|
| ![Overview: what needs a person, what is in progress, and how the machinery is doing](docs/screenshots/overview.png) | ![Approve a change](docs/screenshots/approve-a-change.png) |
| **Overview:** what needs a person (the riskiest first), what is in progress, and counts that link to the lists. | **A decision:** the plan, the exact diff, why a person is needed, approve or reject. |
| ![tasklane live 3D map of AI agents working on GitHub issues](docs/screenshots/live-map.png) | ![Office view: every AI agent at a desk, with a card saying what it is doing](docs/screenshots/office.png) |
| **Live map, galaxy:** a 3D map you can turn and zoom. Agents on one tier, repositories on another; blue marks a run in progress, amber what waits for a person. **Look** (Calm, Galaxy, Blueprint, Sunset) and **Shape** (rings or spiral) change its colours and form. | **Live map, office:** the parts stand in the order the work flows (Inbox, Triage, Developers, CI lab, Review, You, Release, Break room). Every agent has a desk and sits down when it is given a task; its card says what it is doing this moment. The same **Look** colours the room; on a phone it becomes four rows of two. |
| ![tasklane replay of agent activity](docs/screenshots/replay.png) | ![Ask the AI about a repository](docs/screenshots/ask.png) |
| **Replay:** play back the last hours at up to 1200x. Idle time is skipped. | **Ask the AI:** a conversation per repository that streams its answer, can use the repository's tools, and can turn into an issue. |
| ![Repositories](docs/screenshots/repositories.png) | ![Knowledge: notes, documents and tools for the agents, with an optional GBrain tool](docs/screenshots/knowledge.png) |
| **Repositories:** choose how far tasklane may go in each, with search and paging. | **Knowledge:** notes, documents and read-only tools for the agents (here a tool that reads an optional [GBrain](docs/gbrain.md)). |
| ![Health and setup: the checklist, the connections, the work queue and the results of the last 30 days](docs/screenshots/health-and-setup.png) | ![Health: the last 24 hours of agent runs and the disk cleaner](docs/screenshots/health-disk.png) |
| **Health & setup:** is everything connected, is anything stuck, and what the last 30 days produced. | **Health:** the last 24 hours of agent runs, and a disk cleaner that says in plain words where the disk stands. |
| ![My account: a token for a developer's own AI tool, with a one-click installer for Claude Desktop](docs/screenshots/my-account.png) | ![Activity: what a developer's AI tool did through MCP, with the token's label](docs/screenshots/ai-tools.png) |
| **AI tools (MCP):** a developer makes a token of their own for Claude Code, Cursor or another tool. | **Activity, AI tools:** every call such a tool made, under the person's name and the label of its token. |

On a phone:

<p align="center"><img src="docs/screenshots/phone.png" alt="The Overview on a phone" width="300"> <img src="docs/screenshots/phone-office.png" alt="The office view on a phone: four rows of two parts, in the order the work flows" width="300"></p>

Also: a ticket list with search and paging, a plain-sentence timeline per ticket, people and roles, chat groups, pull requests with an AI review, New project, model accounts, a health checklist and a pause-all switch. The demo data in the screenshots is invented.

## Autonomy: when the agents act alone and when they ask

You decide per repository. A new repository starts in `triage`: **every plan waits for a person**. In `full` mode a ticket goes from issue to **merged pull request with nobody pressing anything**, as long as CI is green on the exact commit and the reviewer agent approves it; a person is needed only when something fails. The risk level, the author, the protected paths and the size of the change are still worked out and written on the ticket, and the model can raise the level but never lower it. If you want `full` to stop at risky tickets, tick **Ask a person about risky tickets** on that repository.

| Situation | What happens |
|---|---|
| The repository is in `triage` mode | Every plan waits for a person; a change that touches a protected path or is very big waits again for that exact diff |
| `.tasklane.yml` says `always_ask: true` | Every ticket waits, in any mode |
| A ticket made from a security alert, from an app's report button or through an AI tool (MCP) | A person always decides |
| `full` mode with **Ask a person about risky tickets** | A ticket that matches a risk rule (migrations, login/permissions, deploy: L2; secrets, payments, deleting data, personal data: L3, owner only), comes from a stranger, touches a protected path, is very big, or that the reviewer sends up, waits for that exact plan or diff |
| `full` mode, nothing ticked | Nobody is asked |

When something goes wrong (CI fails twice, three failed attempts, token budget used up) it stops and hands the ticket to a person. A timer never approves anything. Full rules, who may approve what, and every setting that turns the dial: **[docs/autonomy.md](docs/autonomy.md)**.

## Safety model

| Risk | Control |
|---|---|
| The agent does something you did not intend | Fixed risk rules on the real diff; in `triage` mode, and in `full` with the risky-ticket setting, protected paths need a person; approvals bound to a diff hash |
| Prompt injection in an issue or comment | Untrusted text stays inside delimited blocks; the agent has no secrets, no network beyond the model API, and a fixed tool list; in `triage` mode strangers' issues wait for approval, and tickets from alerts, apps and AI tools always do |
| Leaked credentials | The agent never sees tokens; the daemon uses short-lived per-run tokens scoped to one repository |
| Runaway cost | Per-ticket token budget, attempt limits, a bounded queue, a pause-all switch |
| A merge nobody reviewed | The merge step takes the exact reviewed commit; a retry never skips review |
| A web page on another site reaching a local console (DNS rebinding) | A console bound to a loopback address answers only to `localhost`, `127.0.0.1`, `[::1]`, the host of `TASKLANE_PUBLIC_URL` and the names in `TASKLANE_ALLOWED_HOSTS`; any other `Host` gets `421` |
| Two installs acting on one repository | Atomic ownership claim on GitHub; the loser skips the repository |
| Stale tickets | Tickets nobody answers are closed as stale, never approved by time |

The agent can run **unsandboxed** only if you explicitly opt in; the default is refusal. Read the [threat model](docs/design/04-threat-model.md) and [SECURITY.md](SECURITY.md) for the residual risks, including what a model can still get wrong in a diff.

## Features

| | |
|---|---|
| Ticket source | GitHub Issues through a GitHub App; GitLab issues and merge requests (experimental) |
| Agent engine | Claude through the Claude Code CLI (API key or subscription token), or **any command-line coding agent** (Codex, Gemini CLI, Aider, ...) through the generic engine plug-in |
| Isolation | Read-only agents for triage and review; developer in a git worktree, optionally inside a locked-down Docker container whose only way out is an allowlist proxy to the model API |
| Roles | Owner and team approver, with different levels they may approve |
| Review | A fixed list of eight reasons to hold a change back, one answer per acceptance criterion, a "not checked" list in the status comment and on the ticket page, an optional engine of its own for the reviewer (`TASKLANE_REVIEWER_ENGINE_CMD`) and an optional split in two reviewers (`TASKLANE_REVIEW_SPLIT=1`) |
| Review loop | Collaborators' comments and change requests on the pull request are given back to the developer agent; the new change is re-scored, tested and reviewed again |
| Chat | Telegram bot for questions and `/task`, approvals by button on a card laid out for a phone (who may decide, where the ticket came from), and the outcome of each ticket reported back to the group that raised it |
| Console | Setup, approvals, tickets (search and paging), repositories, people, activity, live map (galaxy and office, with a choice of look), replay, Ask the AI, health |
| Pull requests | A page of the open pull requests in your repositories: an **AI review** (verdict, notes, Big-O analysis) against the branch each one goes into, and a **Merge** button that appears only for a pull request the AI approved at its latest commit, in a repository you switched on, never into the default branch and never from a fork or a stranger |
| Starting projects | **New project**: tasklane creates the repository, or plans it with you first (the AI asks what it needs and proposes small tickets you edit), then opens the tickets; **Import open issues** brings in issues that existed before GitHub was connected |
| Branches and closing | Pull requests go to the branch you set per repository (for example `dev`); the issue stays open and tasklane closes it only once the merged change is in the default branch |
| People | Each person can sign in with a token of their own, approve as themselves within their role, and keep **their own Claude account**: work runs on the account of the person who approved it, never on somebody else's |
| Knowledge | Notes for every repository or one, documents the agents read first, **documents tasklane fetches for them** (an internal wiki page, an API description) and **read-only tools** they can call while they work through a broker on the host, with no network or secret added to the sandbox |
| Visibility | Which model ran each ticket; pin a model per repository; every console action in the audit log |
| Per-repository control | Mode (`watch`, `triage`, `full`), protected paths, agent instructions, notes for the agents, and a `.tasklane.yml` that can only tighten the rules |
| Prepared environments | A repository gets a prepared environment (Python, PHP, Node with several projects, Go with private modules) built from its lock files, with no package script run, so the developer can run the same checks CI runs ([design](docs/design/09-repository-environments.md)) |
| Reports from your apps | A **report button** in your own app: its server signs a call, the report becomes an issue (label `from-app`) that always waits for a person, and each app may report only to the repositories it was given ([design](docs/design/14-app-reports.md)) |
| Duplicates | A new ticket that repeats an earlier one is held for a person to confirm (optional model suggestion) |
| Cost and limits | Model tokens counted per ticket with a budget, attempt and wall-time limits, a cap on parallel development and on pull requests waiting for CI |
| Security pipeline | Signed SIEM or scanner alerts become tickets that always wait for a person; the audit log can be polled by a SIEM as JSON lines, CEF or syslog, hash-chained ([guide](docs/security-pipeline.md)) |
| Ask the AI | A conversation per repository to learn how it works and shape a feature, then turn it into an issue the team triages |
| MCP for developers | A developer's own AI tool (Claude Code, Cursor, Codex, Gemini CLI) connects to `POST /mcp` with a personal token and can **check where tickets stand, hand work over and answer the agent's questions**; it cannot approve, merge or release, and a ticket it makes always waits for a person. A person without a terminal gets **a one-click installer for Claude Desktop** with the token, and every call is counted ([design](docs/design/15-mcp-for-developers.md)) |
| Optional: GBrain as a memory | Agents (and, with a setting each, a developer's own AI tool over MCP) can look up what your team has written down in [GBrain](https://github.com/garrytan/gbrain), read-only, and leave one short note that stays marked as unverified. **Off unless you set it up yourself**; nothing else needs GBrain ([tutorial](docs/gbrain.md)) |
| Looking at attachments | Screenshots and PDFs in an issue are downloaded by tasklane and opened by the agent (triage and developer; strangers' files only by triage) |
| Seeing the result | Optional screenshots of the app the agent is building, with Obscura, inside the sandbox; optionally a **browser** for the developer (open, click, type, console messages, network requests) limited to the app's own address |
| Talking to the agent | A **message** on any unfinished ticket, given to the next run with your name, or **stop and restart now** to start the run again at once with the message |
| Operations | `tasklane doctor`; Prometheus `/metrics` that says whether work is stuck, slow or expensive (opt-in); the **Last 24 hours** card and weekly results on the Health page; a disk cleaner that says in plain words where the disk stands and clears what CI jobs leave behind; a watchdog script that writes to Telegram when the daemon, the disk or the backup is in trouble (`contrib/watchdog`); `/healthz` and `/readyz`; automatic cleanup of stale tickets and orphaned containers |
| Queue | Postgres, `SKIP LOCKED`, leases, heartbeats, fencing tokens, reaper |
| Extension points | Plug-ins for ticket source, agent engine and chat channel, with a [guide](docs/plugins.md) and a tested template |

## FAQ

**Is this an agent framework or a product?** A product you run: one daemon, one Postgres, a console. The plug-in protocol is the extension point if you want to add a ticket source or an engine.

**How is it different from running a coding agent in CI?** tasklane is the layer around the agent: the queue, the risk rules, the approvals, the review step, retries, an audit trail and a console. You can swap the agent without changing how work is controlled.

**Can it merge to production?** It never deploys. It merges the reviewed commit into the branch you set per repository (the default branch unless you choose another, for example `dev`) after review and CI, and releasing from there is yours.

**Does every developer need a Claude account?** No. One install can use shared accounts for everything. If your company gives each person an account, people can sign in to the console and add their own: work then runs on the account of whoever approved it, and shared accounts are the fallback. Use API keys for shared accounts; a subscription token is one person's plan.

**Which models and trackers work today?** Claude and GitHub Issues. Both sit behind plug-in interfaces so others can be added without touching the core.

**What does it cost?** The software is free (Apache-2.0). You pay your model provider directly for tokens. If tasklane is useful to you, you can [support its development on Ko-fi](https://ko-fi.com/tasklaneproject).

## Project status

tasklane is **pre-release (0.1.0-alpha.11)**. Expect rough edges, and read the next two points before you rely on it.

- **Verified:** the whole pipeline from issue to merge runs in tests against a real Postgres and git. Two supervised runs against live GitHub and live Claude (one-click App creation, subscription token, Docker sandbox) took issues to merged pull requests, two installs on one repository were run side by side, and the developer was shown to act on reported feedback inside the sandbox. They found and fixed seven bugs, listed in the [CHANGELOG](CHANGELOG.md).
- **Run live with stand-ins:** a real daemon on a scratch database, with the test plug-in as ticket source and engine and a pretend `docker`, was driven through every console page, the pipeline (hands-off `full`, `triage` with approval and rejection from the console, `full` with the risky-ticket setting), MCP with its tools and the installer for Claude Desktop (the program from the downloaded file run by Node), the report and alert APIs, `/metrics`, the audit export, Ask the AI streaming, the disk cleaner, pause and resume, and the watchdog: 106 checks passed. The optional GBrain gateway and the MCP tools that use it were also run against a real GBrain 0.60 (reads, one-source isolation, notes with their censoring), not with a model.
- **Not yet run for real:** Telegram (fake API only), more than one approver, and the newest features, which are tested against a stand-in ticket source and model only: the acceptance criteria and the answers to them (so whether a model writes good ones is not known), the reviewer on a second engine, the split review, the Pull requests page (AI review and Merge), New project (and planning it with the AI), the branch pull requests go to, closing an issue once its change reaches the default branch, people with their own sign-in and model account, the developer's browser, messages to a running agent, pictures and PDFs in issues, the SIEM endpoints, Cursor, Codex and the other AI tools over MCP (only the Claude Code CLI was tried), the installer for Claude Desktop in the app itself, the GBrain tools with a model and the Docker route of the GBrain tutorial, and the Knowledge page's tool broker with the Claude CLI in Docker (it was exercised with a fake agent and a real local HTTP server). The checklist for running them once on a throwaway organization is in [docs/real-run-checklist.md](docs/real-run-checklist.md). GitHub webhooks have run for real (issue and comment events through a tunnel).
- **Please do your own supervised dry run** on a throwaway repository before you point it at real work. [docs/operations.md](docs/operations.md) lists the limits honestly.

## Built with

| Part | What |
|---|---|
| Core | Rust (2021 edition): [tokio](https://tokio.rs) (async runtime), [axum](https://github.com/tokio-rs/axum) 0.8 (HTTP), [sqlx](https://github.com/launchbadge/sqlx) 0.8 (PostgreSQL, embedded migrations), serde and serde_json, thiserror, sha2, hmac, subtle (constant-time comparison), base64, getrandom |
| Database | PostgreSQL 14+ (the queue, state and audit trail live here; no Redis, no broker) |
| Plug-ins | Python 3 standard library only (no pip dependencies): `source-github`, `source-gitlab`, `engine-claude`, `engine-cli`, `chat-telegram` |
| Agent | [Claude Code](https://docs.claude.com/en/docs/claude-code) CLI, driven by the `engine-claude` plug-in |
| Console | Server-rendered HTML from the daemon, plain CSS and JavaScript, a canvas-drawn 3D map; no frontend framework and no build step. Fonts bundled: Inter, JetBrains Mono, Chakra Petch ([docs/THIRD_PARTY.md](docs/THIRD_PARTY.md)) |
| Packaging | One Docker image (Debian bookworm, Node 22 for the CLI) and Docker Compose files |

## Documentation

| | |
|---|---|
| [Wiki](https://github.com/kunci115/tasklane/wiki) | Guides for installing, using, running and extending tasklane, page by page |
| [Writing a plug-in](docs/plugins.md) | The protocol in one page, a tested template, how to register a plug-in |
| [Evaluations](docs/evals.md) | Fixed cases for six agent roles, with a baseline to compare against; outcome metrics |
| [Roadmap and status](docs/roadmap.md) | Each part of the design: built, next, and what has run for real |
| [Autonomy and escalation](docs/autonomy.md) | When agents act alone, when a person is needed, and every setting that turns the dial |
| [GBrain with tasklane](docs/gbrain.md) | Optional: connect a GBrain you run as a memory for the agents and, over MCP, for developers' AI tools; off unless you set it up |
| [Operations guide](docs/operations.md) | Install, configuration, backups, upgrades, sandbox, two installs on one repository |
| [Design documents](docs/design) | State machine, schema, plug-in interfaces and protocol, threat model |
| [C4 architecture](docs/architecture) | Context, containers and components as diagram sources |
| [CHANGELOG](CHANGELOG.md) | What changed and what each real run found |

## Repository layout

| Path | What |
|---|---|
| `crates/tasklane-core` | Pure domain rules: ticket states, who may move them, risk levels, protected paths |
| `crates/tasklane-queue` | Postgres job queue |
| `crates/tasklane-orchestrator` | Worker that runs triage, develop, PR, CI, review and merge by calling plug-ins |
| `crates/tasklane-plugin` | Plug-in wire protocol (JSON lines over stdio) |
| `crates/tasklane-server` | The daemon: HTTP API, web console, chat bridge |
| `plugins/` | `source-github`, `source-gitlab`, `engine-claude`, `engine-cli`, `chat-telegram` (Python) |
| `contrib/` | Optional pieces: `watchdog` (a message when tasklane is in trouble), `gbrain-context-gateway` (the optional GBrain connection), `evals-live` |
| `docker/` | The sandbox's preview tool and the egress proxy, with their tests |
| `evals/` | Fixed model cases for triage, review, duplicates and the other roles, and their baseline |
| `migrations/` | Postgres schema |

## Support the project

tasklane is free and open source (Apache-2.0). If it is useful to you or your team, you can support its development on Ko-fi:

[![Support tasklane on Ko-fi](https://img.shields.io/badge/Support%20tasklane-on%20Ko--fi-FF5E5B?style=for-the-badge&logo=ko-fi&logoColor=white)](https://ko-fi.com/tasklaneproject)

Bug reports, test runs on real repositories and pull requests help just as much; see Contributing below.

## Contributing

Contributions are welcome, especially new ticket-source and agent-engine plug-ins (start from [docs/plugins.md](docs/plugins.md) and the tested template in `plugins/_template`) and real-world test reports. See also [CONTRIBUTING.md](CONTRIBUTING.md).

```bash
TASKLANE_TEST_DATABASE_URL=postgres://tasklane:tasklane@127.0.0.1:5432/postgres \
  cargo test --workspace                        # Rust; database tests need Postgres
python3 -m unittest discover -s plugins/engine-claude
docker compose up -d db                         # Postgres with the schema loaded
TASKLANE_BIND=127.0.0.1:8080 cargo run -p tasklane-server
```

Found a security problem? Do not open a public issue; follow [SECURITY.md](SECURITY.md).

## License

Apache-2.0. See [LICENSE](LICENSE). Third-party fonts are listed in [docs/THIRD_PARTY.md](docs/THIRD_PARTY.md).
