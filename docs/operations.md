# Running tasklane

tasklane is a single daemon plus Postgres. It reads tickets from a ticket source (GitHub in stage 1), has an AI agent triage and fix them, opens pull requests, and merges to a development branch after CI and review. **People approve anything risky; the system never touches production.**

## What you need

- Docker with Compose (or a Linux host with Postgres 14+, git, python3, openssl, node and the Claude Code CLI).
- A GitHub App installed on your organization or account.
- An Anthropic API key (or a Claude Code OAuth token) for the agent.
- A TLS reverse proxy in front of port 8080 if the console or the webhook is reachable from outside.

## Using GitLab instead of GitHub (experimental)

`plugins/source-gitlab` is a ticket source for GitLab (gitlab.com or your own server): issues are tickets, merge requests are pull requests, checks come from the merge request's pipeline, and an author is trusted when they have the Developer role or higher. It supports everything the GitHub source does (webhooks, the repository rules file, feedback from people on the merge request, and the two-installs ownership claim, done with a branch named `tasklane-owner-<time>-<install>`).

```bash
export TASKLANE_SOURCE_CMD="python3 -I /opt/tasklane/plugins/source-gitlab/source_gitlab.py"
export TASKLANE_SOURCE_ENV=GITLAB_URL,GITLAB_TOKEN,GITLAB_WEBHOOK_SECRET,GITLAB_GROUP
export TASKLANE_SOURCE_NAME=gitlab
export GITLAB_URL=https://gitlab.com                  # or your server
export GITLAB_TOKEN=...                                # a dedicated bot's access token: scope api, role Developer
export GITLAB_WEBHOOK_SECRET=...                       # the secret token you set on the webhook
export GITLAB_GROUP=your-group                         # optional: only projects under this group
```

Add a webhook on the group or project that points to `https://<your host>/api/v1/webhook/source`, with that secret token and the triggers Issues events, Comments, Merge request events and Pipeline events. Run `tasklane doctor` to check the plug-in answers.

Differences you should know about: **GitLab cannot mint a token that lives only minutes**, so the per-run token tasklane hands to git is the bot's own token. Keep that bot's reach small (one group, Developer role) and rotate its token. The GitHub-App one-click connection in the console does not apply; the settings above are the setup. Links from the console to issues and merge requests are not shown for GitLab yet. **Verified here:** the plug-in against a fake GitLab (every operation, trust, webhooks, ownership, error handling). **Not verified here:** a real GitLab, so do a supervised dry run on a throwaway project first.

## Who gets the credit in the GitHub history

The agent works on behalf of a person, so the person it answers to gets the credit. On the **People** page each person has a GitHub login and a **credit me** box (off by default; it is a claim on their public contribution graph, so they choose). For a change:

- the **author** of the commit is the last person who approved it and turned credit on; if nobody had to approve, the person who opened the issue (if they turned it on). `tasklane` stays the **committer**, so the history shows both. GitHub counts the commit in the author's contribution graph through their `ID+login@users.noreply.github.com` address, which tasklane looks up once and remembers.
- other people who turned credit on and took part (the requester, an earlier approver) are `Co-authored-by`.
- trailers `Requested-by` and `Approved-by` name who asked and who approved, whatever anyone chose, and the pull request says the same in one line (as plain names, no `@mention`).

Notes: GitHub counts commits only on a repository's default branch, so a repository that merges into `dev` shows the squares once `dev` reaches the default branch. The author is fixed when the agent commits, so a person who approves only the final diff (after the commit) is named in the pull request line and trailers of later commits, not as author of that commit. Only logins that fit GitHub's rules ever reach a commit message. `TASKLANE_ATTRIBUTION=off` turns all of it off.

## Several model accounts (when one runs out of usage)

The **Model accounts** page in the console keeps a list of accounts for the Claude engine: a subscription token (from `claude setup-token`) or an Anthropic API key each. The first account that is ready does the work. When it reports that its usage limit is reached it sleeps for 30 minutes (`TASKLANE_CLAUDE_COOLDOWN_SECS`), a refused credential sleeps a day, and the same run goes on with the next account. If every account sleeps, tickets wait for the first to wake up; waiting costs no attempt, so a limit that lasts hours does not fail tickets.

What carries over is the ticket, its feedback and the working copy, and the developer is told that part of the work may already be there. A conversation cannot move between accounts, so the new run reads the code again. Tokens are stored in the data directory (`secrets/claude-accounts.json`, readable only by tasklane), shown only by their last four characters, and never written to the audit log. A subscription token is for one person's own use; for a team, use API keys. Without the Docker image, set `TASKLANE_CLAUDE_POOL_FILE` yourself. Details: [plugins/engine-claude/README.md](../plugins/engine-claude/README.md).

## Using another coding agent (Codex, Gemini CLI, Aider, ...)

Claude is built in, but `plugins/engine-cli` runs **any command-line coding agent** as the agent engine. It keeps the same rules as the Claude engine (the Docker sandbox is required, the read-only roles get a read-only mount, the egress allowlist applies, secrets are passed by name and scrubbed from output, and the agent's answers are checked before tasklane uses them). You supply the command and an image that contains the agent:

```bash
# 1. an image with your agent (the sandbox image is the base)
cat > Dockerfile.myagent <<'EOD'
FROM tasklane-sandbox
USER root
RUN npm install -g @openai/codex        # or the agent you use
USER agent
EOD
docker build -f Dockerfile.myagent -t tasklane-codex .

# 2. start tasklane with the generic engine
export TASKLANE_ENGINE_CMD="python3 -I /opt/tasklane/plugins/engine-cli/engine_cli.py"
export TASKLANE_ENGINE_ENV=TASKLANE_CLI_COMMAND,TASKLANE_CLI_COMMAND_READONLY,TASKLANE_CLI_NAME,TASKLANE_CLI_CREDENTIALS,OPENAI_API_KEY,TASKLANE_SANDBOX,TASKLANE_SANDBOX_IMAGE,TASKLANE_SANDBOX_NETWORK,TASKLANE_SANDBOX_PROXY
export TASKLANE_CLI_NAME="Codex"
export TASKLANE_CLI_COMMAND="codex exec --full-auto -"          # the prompt arrives on stdin
export TASKLANE_CLI_CREDENTIALS=OPENAI_API_KEY                   # passed to the container by name
export TASKLANE_SANDBOX=docker TASKLANE_SANDBOX_IMAGE=tasklane-codex TASKLANE_SANDBOX_NETWORK=tasklane-agent
export EGRESS_ALLOW=api.openai.com                               # the model API this agent talks to
```

- `{prompt}` as one whole argument passes the prompt as an argument instead of on stdin (for agents that take it that way).
- `TASKLANE_CLI_COMMAND_READONLY` is an optional command for triage, review and questions, for example with the agent's own read-only flag.
- Run `tasklane doctor`, then the console's agent test, before real work.

What you give up compared with the Claude engine: tasklane cannot restrict the agent's own tool list (the read-only roles are protected by the read-only mount in the Docker sandbox, which is enforced), and the agent's token use is not reported, so the per-ticket token budget does not apply. The example commands above are the agents' documented non-interactive modes; flags change between versions, so check your agent's documentation. **Verified here:** the plug-in's behaviour with a stand-in agent (prompt on stdin and as an argument, JSON and edit roles, credentials by name, scrubbing, timeouts, the Docker command). **Not verified here:** a real Codex, Gemini or Aider run.

## Letting the agent see what it builds (Obscura)

The developer agent can look at the app it is changing, using [Obscura](https://github.com/h4ckf0r0day/obscura), a small headless browser written in Rust (Apache-2.0). It is **off by default** and works only in the Docker sandbox:

1. **Build the sandbox image with Obscura.** Download the release archive yourself, check it, and give the build its SHA-256 (the build fails without it, so nothing unreviewed is installed):

   ```bash
   curl -LO https://github.com/h4ckf0r0day/obscura/releases/latest/download/obscura-x86_64-linux.tar.gz
   sha256sum obscura-x86_64-linux.tar.gz
   docker build -f Dockerfile.sandbox -t tasklane-sandbox \
     --build-arg INSTALL_OBSCURA=1 --build-arg OBSCURA_SHA256=<that checksum> .
   ```
2. **Tell tasklane how to start the app.** On **Repositories**, open a repository's settings and fill **Preview: command** (for example `python3 -m http.server 3000`) and **Preview: port**. You set these, never the repository, because the command runs inside the sandbox.
3. The preview only starts in a sandbox on the egress-limited network (`docker-compose.egress.yml`, which sets `TASKLANE_SANDBOX_PROXY`); without it the developer run is refused, because a page the agent builds could otherwise fetch other addresses. The sandbox starts that command in the background before the agent, waits for the port, and lets the agent run exactly one extra command, `tl-shot http://127.0.0.1:<port>/<path> <name>`. It writes a PNG that the agent opens with its Read tool. `tl-shot` accepts only `http://127.0.0.1`, `http://localhost` and `http://[::1]` addresses, so it cannot be used to reach anything else, and the sandbox has no route to the internet anyway.

Limits to know about: the app must start inside the sandbox, which has no internet (unless you widened `EGRESS_ALLOW`), so it works for apps that are static or already carry their dependencies; Obscura draws pages with its own engine, and its documentation warns that some CSS, media and font rendering can differ from Chrome; the prebuilt Obscura release must include the rendering feature for screenshots. **Verified here:** the settings, the argument handling, the address checks and the start-up order, all tested with a stand-in for Obscura. **Also verified here, on a real installation:** Obscura 0.2.7 (`obscura-x86_64-linux.tar.gz` of release `v0.2.7`, pinned by the SHA-256 that GitHub publishes for it, `11b53d27cd743e00e196e216920e7f3f794cf378e3f1792b8d25d3beabaf9cad`, built with `--build-arg OBSCURA_URL=https://github.com/h4ckf0r0day/obscura/releases/download/v0.2.7/obscura-x86_64-linux.tar.gz`): `tl-shot` drew a local page, and a real React front end, inside the sandbox with all its restrictions (read-only root, no network, no capabilities). Use the **plain** variant: not `stealth` (made to get past bot detection) and not `no-render` (cannot take screenshots). The earlier check still works: `docker run --rm --entrypoint sh tasklane-sandbox -c 'command -v obscura'` prints nothing when the browser is missing.


### A real browser for the developer

With the preview set up (above), tick **Let the developer use a browser** in the repository's settings. The developer then gets Obscura's browser tools (`obscura mcp`): open the app, click, type, read the page text, the **console messages** and the **network requests**, and take screenshots, so it can check its own frontend work and debug it. A small wrapper in the sandbox image (`tl-browser-mcp`) keeps every call that names an address to `http://127.0.0.1:<preview port>`, passes on only the MCP calls a browser needs, and caps the number of calls (300 per run) and the size of answers. It works only in the Docker sandbox on the egress-limited network (the same conditions as the preview); the image must be rebuilt (`docker build -f Dockerfile.sandbox ...`) to contain the wrapper and, with `INSTALL_OBSCURA=1`, Obscura.

If you tick the box with no preview set, the rest of the form is still saved, the browser stays off and the page says why (it needs the preview command and port, because it opens only that app). Obscura is **not** part of the sandbox image until you build it with `INSTALL_OBSCURA=1`; check with `docker run --rm --entrypoint sh tasklane-sandbox -c 'command -v obscura'` (no output means it is missing and the browser cannot work yet).

Limits to know about: the wrapper cannot read a script that the agent evaluates in the page, so what a page can reach is decided by the sandbox network (nothing but the model API); Obscura draws with its own engine, so some CSS and fonts differ from Chrome. **Verified here:** the wrapper (address filtering, method filtering, caps) and how the engine configures the run, with a stand-in for Obscura. **Verified here:** the wrapper (address filtering, method filtering, caps) and how the engine configures the run, with a stand-in for Obscura, and the real Obscura 0.2.7 MCP server behind `tl-browser-mcp`: it initialises and offers 36 `browser_*` tools (navigate, snapshot, click, fill, type, console messages, network requests, screenshot, PDF, cookies and others), all of which the engine's `mcp__browser` allowance covers.

## Checking an installation

`tasklane doctor` checks an installation without starting it: the database and migrations, `git`, the data directory, that the ticket source and agent engine plug-ins start and answer, Docker when the Docker sandbox is chosen, and the public address. Each line says what is wrong and what to do; it exits with an error if something that stops tasklane from working fails. With Docker Compose: `docker compose -f docker-compose.prod.yml run --rm tasklane doctor` (the image's entry point is already `tasklane`), or `docker compose -f docker-compose.prod.yml exec tasklane tasklane doctor` in a running stack.

## Rules a repository can set for itself

A repository may carry a `.tasklane.yml` on its default branch. It can only make tasklane **stricter** in that repository, so a contributor cannot loosen anything by editing it:

```yaml
protected_paths:        # extra paths that always need approval of the exact diff
  - payments/
  - config/prod.yml
max_diff_lines: 200     # a smaller diff limit than the install's (never a larger one)
mode_cap: triage        # the most this repository may be set to: watch, triage or full
always_ask: true        # every ticket waits for a person's approval
```

A path is a directory (`payments/`, matched anywhere in the tree), a file name or a name prefix; `*` patterns are not supported and are ignored. Other keys (a test command, auto-merge, instructions for the agent) are ignored on purpose: they would let repository content steer or loosen the pipeline. The file is read before each triage and each development run; if it cannot be read, the last known rules stay. Instructions for the agent and recorded notes are set in the console (**Repositories**), not in the repository.

## Notes for the agents

On **Repositories**, open a repository's settings to record short notes ("the staging branch is develop", "never touch `generated/`"). Every agent working on that repository is given them with its instructions. Only people write notes: nothing a model or a ticket says is ever stored there. Up to 20 notes of 1000 characters are used, newest first.

## Asking instead of assuming

By default the triage agent is told to make a reasonable assumption when the ticket leaves something open, and to state it in the plan. That is right for most repositories and it keeps tickets moving. It is wrong where the answer depends on **data the agents cannot see**: a repository that turns a finance export into documents, where one example in the issue stands for hundreds of rows. The plan can say "needs confirmation" and the ticket still goes ahead, because only the `questions` field stops a ticket.

Tick **Ask instead of assuming** in a repository's Settings (owner only) and the three agents are told otherwise:

- **Triage** puts anything the work depends on that the ticket, the repository and the team's tools do not settle into `questions`, even when a reasonable assumption exists: how real data looks when only an example is given, which of two fields or files is meant, whether a rule also changes cases the ticket does not mention. The ticket then waits for the reporter (it shows as waiting for an answer, and the question is posted on the issue). The plan states only what was checked.
- **The developer** changes only what the ticket asks, takes the narrower reading when there are two, and ends with a `REMAINING:` line naming what a person must check against real data. The issue then stays open after the merge, and the ticket page has the button to finish it.
- **The reviewer** says in its notes what it could not verify.

Every agent in a repository that has a tool on the Knowledge page is also told to use it on the key terms of the ticket before it plans, and to say what it looked up and what it looked for and did not find.

The setting changes what the agents are told. It does not add a check: the model can still assume. Two evaluation cases (`triage-careful-*`) measure it; run them after changing the wording.

## Which ticket goes first, and tickets that wait for others

**Priority.** Every ticket has a priority from 0 to 100 (normal is 50), worked out at triage by plain rules, never by the model: words like `urgent`, `critical`, `p0`, `blocker`, `outage` or `hotfix` in a label or the title add 40; `high`, `p1`, `important` or `security` add 20; `bug`, `defect` or `regression` add 10; `low`, `p3`, `minor` or `nice to have` take 20 off; a ticket made from a security alert adds 30. Words that push equally hard count once. The ticket page shows the number and where it came from, in **Order in the queue**, where an owner or team approver can set another number or go back to the rules. The job queue always hands out the highest priority first, so an urgent issue that arrives later goes ahead of older ones; a run that has already started is never interrupted. Every 12 hours of waiting counts as one extra point (up to 20), so a low-priority ticket is never left for ever. A change of priority applies to the jobs of that ticket that are still waiting.

**Waiting for other tickets.** If the title or body of an issue says `blocked by #12`, `depends on #12`, `waiting for #12`, `requires #12`, `needs #12`, `after #12` (or `menunggu`, `setelah`, `bergantung pada`), several numbers may follow (`#12, #13 and #14`), the ticket does not start development until ticket #12 of the same repository is merged. The ticket page says what it is waiting for, and tasklane comments once on the issue. Only a plain `#12` counts (not `org/other#12`), only the title and body count (not comments, which anyone can write), and at most 10 numbers are read. Nothing waits for something that will not come: an issue that was never a ticket, or a ticket that was closed as a duplicate, rejected or stale, is not waited for; two tickets that wait for each other do not hold each other up. A ticket that **failed** or was stopped does hold up the ones waiting for it, because a person may retry it: the page says "stopped and needs a person". The check is repeated every two minutes.

## What the reviewer checks, and when it has to stop

The reviewer agent may hold a change back for eight things only, and only in the lines the change adds or edits: `ticket_mismatch` (it does something other than the ticket and the team's messages say; a decision in a team message wins over the ticket text), `bug`, `security`, `missing_tests`, `breaks_existing`, `repo_rules` (a written rule of the repository) `performance` (a new path worse than linear on data that grows) and `criteria_unmet` (an acceptance criterion of the approved plan is not met, or cannot be told from the diff). Style, names, another design, extra scope, future work and "ask the author first" are **not** reasons: they are kept as notes that people can read on the issue and never stop the change. The reviewer reports each point as a finding with a category, a file and one sentence; the orchestrator, not the model, decides what a finding does.

Each repository can change this under **Repositories > Settings**: **Review rules for this repository** (one rule per line, up to 10, for example "Every new table has a migration"; the reviewer checks them besides its fixed list and a broken rule is a `repo_rules` finding) and **The reviewer may not block on** (categories, separated by commas, that are only noted on the issue and never sent back, for example `performance, missing_tests`). The categories themselves cannot be extended: the fixed list is what keeps the review from asking for anything.

**Acceptance criteria.** Triage writes 2 to 6 checkable statements into the plan ("an empty search returns an empty list and no error"). The approver reads them with the plan, and the plan's hash covers them, so changing one is changing the plan. The reviewer answers `met`, `unmet` or `unclear` for each, with the file or test that shows it. A criterion that is not met, or that the reviewer cannot tell, holds the change back even if the reviewer called it "approve", and in the last round it stops the ticket for a person, as a bug does. A ticket without criteria (an older one, or a trivial change) is reviewed as before. The status comment says "Criteria met: 2 of 3."

**What was not checked.** The reviewer always lists what a person should not assume it verified. The list is in the status comment ("Not checked: …") and on the ticket page next to the verdict. It is the reviewer's own account, not a proof.

**Another model for the review.** `TASKLANE_REVIEWER_ENGINE_CMD` (with `TASKLANE_REVIEWER_ENGINE_ENV`, the variables that engine may see, and nothing else is passed) starts a second engine plug-in used only for the reviewer, for example `python3 -I /opt/tasklane/plugins/engine-cli/engine_cli.py` with that engine's own command and key. Triage, development and the other roles stay on `TASKLANE_ENGINE_CMD`. `tasklane doctor` checks it and warns when it is the same command as the developer's.

**Two reviewers.** With `TASKLANE_REVIEW_SPLIT=1` the review is asked twice, one after the other: a reviewer for the standards of the code (`bug`, `security`, `missing_tests`, `repo_rules`, `performance`) and one for whether the change delivers the ticket and its criteria (`ticket_mismatch`, `breaks_existing`, `criteria_unmet`). They do not see each other's answer, each is heard only on its own categories, and the stricter verdict wins. It takes about twice the reviewer's tokens and time. Both can use the reviewer's own engine. **Mind the budget:** the per-ticket token budget counts only what an engine reports; `engine-cli` reports nothing (see above), so a reviewer on it, split or not, is not metered.

The review cannot go round for ever:

- Only a *blocking* finding in the list sends the work back to the developer, and the developer is told that short list and nothing else.
- The work can be sent back **twice** (`max_review_rounds`, counted again after a person presses Try again). In the second round the reviewer first checks what it asked for before, and a new wish is only a note; only a bug, a security problem or a ticket mismatch is still raised.
- The third review cannot send the work back for anything except a bug or a security problem. Anything else it still sees is approved as a note. If a bug or a security problem is still there, the ticket stops as `failed` for a person, with the finding as the reason.
- The development attempts (3) and the CI runs (2) end a ticket too, as before.

## What tasklane writes on an issue, and when your phone buzzes

Everyone who watches an issue is emailed (and pushed) for every comment tasklane writes, so tasklane writes few. Each ticket has **one status comment**, written when tasklane takes the ticket on and then **edited in place** as it moves: where it is now ("waiting for CI on pull request #4"), the plan, and the last twelve steps (planned, approved, change ready, pull request opened, CI failed, reviewer's notes, merged). An edit notifies nobody.

A **new** comment is written only when a person is needed or the work ends: approval of the plan or of the exact change, a duplicate to confirm, a question for the reporter, a reviewer who wants a person to decide, a stop ("needs a person", with the reason left in the console because the issue may be public), and the merge. So a ticket that goes all the way says two things on the issue, however many steps and retries it took; one that needs a person says one more. A ticket made in the console (the Ask page, New ticket) has no chat group to tell and no GitHub author to email, so when the agent asks its questions **the owners on Telegram get one message for each round**, with the questions and the link; the ticket's page shows the questions and the box to answer them at the top, and the Ask page shows where the tickets you made there stand, both by themselves, without a reload. The status comment is updated within about five seconds of a change. A comment you delete is written again; a ticket source whose plug-in cannot edit (`edit_comment`) keeps the first text and never falls back to a comment per step. The cost of each part is in `docs/design/10-quiet-notifications.md`.

## Duplicates

When a new ticket's title closely matches an earlier ticket of the same repository (the same significant words, not a similar topic), it is held as **Possible duplicate** before any model run. A person answers on the ticket page: close it as a duplicate, or handle it as a new ticket (it is then never proposed again). The model never decides this. With `TASKLANE_DUPLICATE_MODEL=1` the model may also *suggest* a duplicate among the 30 most recent tickets; it can only name one of those, and a person still answers.

## Two installs on one repository

Two tasklane installs on the same repository would both triage every issue, comment twice and open duplicate pull requests. tasklane prevents this without any extra server:

- Each install has an identity (a short name from the machine's host name, set `TASKLANE_INSTANCE_NAME` to choose one, and a random id). It is shown on the **Repositories** page.
- The first time an issue arrives in a repository that is in `triage` or `full`, the install **claims** the repository on GitHub by creating the ref `refs/tasklane/owner/<time>-<name>_<id>`. Creating a ref is atomic, the **oldest claim wins**, and every install computes the same winner, so two installs that start at the same moment settle without talking to each other.
- An install that does not own a repository skips its issues, holds any queued work for it and shows **Handled by another tasklane install** on the repository card. Nothing is commented or pushed.
- A result is trusted for a few minutes (ten when you own the repository, five when you do not), so a quiet repository costs no API calls and an active one costs about one call every few minutes.
- Putting a repository in `watch` gives the claim back. If the other install is gone for good, press **Take over** on the card: it removes the other claim and takes the repository. That is a decision for a person, never automatic, because GitHub gives no safe way to know whether the other install is only slow.
- A source plug-in without this guard is not blocked; an empty repository (no commit to point a ref at) cannot be guarded yet.

One install per organisation is the supported setup. Several people use the same console with their own roles, and more throughput comes from more workers on the same database, which the queue already handles (leases and fencing tokens).

## Quick start (Docker)

```bash
git clone https://github.com/kunci115/tasklane && cd tasklane
export POSTGRES_PASSWORD=$(openssl rand -hex 16)
docker compose -f docker-compose.prod.yml up -d --build
docker compose -f docker-compose.prod.yml logs tasklane      # prints the admin token once
```

Open `http://localhost:8080`, sign in with that token, and follow the **Getting started** card:

1. **Connect GitHub.** Press the button. GitHub opens with the App already filled in; press **Create GitHub App**, then **Install** and choose only the repositories tasklane should work on. tasklane stores the App's credentials itself. You never create a key or edit a config file.
2. **Connect the agent.** Choose how it signs in: an API key, or your Claude subscription (run `claude setup-token` on a computer where you are signed in to Claude Code and paste the token; the work counts against your plan limits). Then choose how the agent is isolated and press **Run the test**.
3. **Choose repositories.** New ones start in triage: tasklane plans, and every ticket waits for your approval before any code is written.
4. Open an issue on one of them. It shows up on the Overview within a minute.

Where it listens: `127.0.0.1:8080`. For anything but a local try, put a TLS reverse proxy in front and set `TASKLANE_PUBLIC_URL` to its address; with an `https://` address GitHub can also send webhooks, so tickets are picked up at once. Without that, tasklane checks for new issues every minute.

The secrets you save in the console (the GitHub App's key, the model key) are files in the `workdata` volume, readable only by tasklane. The admin token is in the same place. Back that volume up like any other secret.

## The console at a glance

Sign in with `TASKLANE_ADMIN_TOKEN`. The left menu has four groups, **Work**, **Projects**, **Monitor** and **Admin**, and:

- **Overview**: counts that link to the lists; a line about what changed since you last looked; a strip with the state of the machinery (running or paused, the queue, the last merge, the free disk); a notice when work is paused or waits for room on the machine; **Needs you**, with the riskiest first and a button on each row that names the next step (Review plan, Review change, Answer, Decide, See why); and **In progress**, which says why a queued ticket waits. A "Getting started" card guides a new install through connecting a source, making the agent safe, choosing repositories and getting a first ticket.
- **Live map**: repositories in a ring around tasklane, tickets as dots (blue for a run going on, amber for what waits for a person, red for failed, green for merged, grey for what waits for the system), and the agents (triage, developer, reviewer, CI, PR and merge, and you) as nodes that turn blue while they work, with a line from each ticket to the agent that has it. Tickets waiting for you gather at the "You" node, so a pile-up is visible at a glance. **Replay** plays back the last hour to 7 days at up to 1200x with a time slider and skips idle time. The **Look** menu (Calm, Galaxy, Blueprint, Sunset) recolours the map and the office, and the **Shape** menu turns the rings of the galaxy into a spiral; the choice is kept in the browser. It is for seeing what the system is doing now, finding where tickets pile up, and understanding what happened afterwards. Replay data holds only the event type and a few state fields, never ticket text. The **Office** view (the Galaxy / Office switch at the top of the page, or `/map?view=office`) shows the same work as a small office: each agent sits at a desk while it has a task, with a card that says the ticket, the time on it and what it is doing now (from the live log of the run), and waits in the break room when it has none. Tickets waiting for a step lie on trays where they wait, the ones that need a person on the amber desk of "You", tickets in CI light the lamps of the CI lab, and a merge is stamped and adds a box to the pallet of the day. It is live only and reads `/map/office`, which costs the server nothing while nobody has the view open; see [design note 12](design/12-office-view.md).
- **Tickets**: a searchable list that opens on what is still **open** (in work or waiting for a person); a ticket that is merged or closed moves to **Done**, and **All** shows both. Each view (open, needs you, in progress, failed, done, all) says how many tickets it holds, a closed ticket says how it closed (done, by a person, duplicate, nobody answered), and, once more than one repository has tickets, a box to show one repository only. Opening one shows a progress stepper, a timeline in plain sentences, the plan, and the full colour diff of the change. **A decision box appears when a person is needed**: it says whether you are approving a plan or an exact change, why a person is needed, and offers Approve and Reject. A stopped ticket offers Try again and Close.
- **Repositories**: a mode switch per repository (watch, triage, full), its protected paths, and **Agent settings** (instructions for the agent and a test command it may run).
- **People**: who may approve and at which level.
- **Chat groups** (from **Connections**): register Telegram groups.
- **Activity**: everything tasklane and people did.
- **Health & setup**: whether each part is connected, whether the agent is sandboxed, the queue, and recent failures. The Results card shows the last 30 days and, under it, one row for each of the last eight weeks (Monday to Sunday, UTC): merged, merged on the first try, the median time to merge, the median tokens a merged ticket cost, tickets that needed a person, red CI, approved and rejected. Compare a week with the one before it after you change a prompt, a model or a setting.
- **Pause all work** (bottom left) stops all new work at once. Light or dark and sign out are next to it.

Pages refresh by themselves every few seconds while the tab is open. Without JavaScript the pages still work; they just do not refresh on their own. To use it as an app, open it in Chrome or Safari and choose "Install" or "Add to Dock".

## 1. Create the GitHub App by hand (alternative to the one-click setup)

GitHub: Settings, Developer settings, GitHub Apps, New. Then:

- Webhook URL: `https://<your host>/api/v1/webhook/source`, with a random webhook secret (`GITHUB_WEBHOOK_SECRET`).
- Repository permissions: Issues (read and write), Pull requests (read and write), Contents (read and write), Metadata (read), Checks (read), Commit statuses (read), Actions (read). Environments/Administration (read) is optional. Actions (read) is what lets the developer agent see why a GitHub Actions job failed: the text is in the job log, not on the check. The **Release to production** button on a merged ticket's page starts the repository's promote workflow for you and needs Actions set to **Read and write** instead (read is not enough to start a workflow); without it the button is refused with that reason and the by-hand steps below it still work. An App made before this permission was added does not have it: add it under the App's settings (Permissions & events → Repository permissions → Actions: Read-only) and accept the new permission on the installation. Until then a ticket whose CI stays red says so in its failure text.
- Subscribe to: Issues, Issue comment, Pull request, Check suite.
- Generate a private key (PEM) and note the App id; install the App on your organization or account and note the installation id (the number in the installation URL).

**Workflows permission is left out on purpose.** GitHub refuses any push that creates or changes files under `.github/workflows/` unless the App has the Workflows permission. With it left out, a ticket that needs a CI change stops with a clear reason and a person makes that change by hand. Grant Workflows (read and write) only if you want tasklane to edit CI configuration, and then keep an approval on those paths (they are protected paths, so every such change already needs approval of its exact diff).

The App never holds write access in the agent's hands: the daemon asks GitHub for a separate token limited to one repository and valid for about an hour each time it pushes or merges.

## 2. Configuration by environment variables (advanced)

The console covers everything a normal install needs. Environment variables are for automated setups, and they win over what the console saved. The daemon refuses to start with a clear message when a required value is missing or weak.

| Variable | Required | Meaning |
|---|---|---|
| `TASKLANE_DATABASE_URL` | yes | Postgres URL. Migrations run on start. |
| `TASKLANE_ADMIN_TOKEN` | no | At least 24 characters. Signs in to the console. If unset, one is generated on first start and kept in the data volume. |
| `TASKLANE_SOURCE_CMD` | no | Command that starts the ticket-source plug-in. Defaults to the shipped GitHub plug-in. |
| `TASKLANE_REVIEWER_ENGINE_CMD` | no | Command that starts a second agent-engine plug-in used only for the reviewer (see "What the reviewer checks"). Without it the reviewer uses `TASKLANE_ENGINE_CMD`. |
| `TASKLANE_REVIEWER_ENGINE_ENV` | no | Comma-separated names of the environment variables the reviewer's engine may see. The main engine's keys are not passed to it. |
| `TASKLANE_REVIEW_SPLIT` | no | `1` asks two reviewers one after the other, standards and specification, instead of one. About twice the reviewer's tokens. |
| `TASKLANE_ENGINE_CMD` | no | Command that starts the agent-engine plug-in. Defaults to the shipped Claude plug-in. |
| `TASKLANE_SOURCE_ENV` / `TASKLANE_ENGINE_ENV` | no | Comma-separated names of variables to pass to that plug-in. **Nothing else is inherited**, apart from `PATH`. |
| `TASKLANE_CHAT_CMD`, `TASKLANE_CHAT_ENV` | no | Chat plug-in (see "Chat"). |
| `TASKLANE_BIND` | no | Listen address, default `127.0.0.1:8080` (`0.0.0.0:8080` in the image). A `worker` process listens only if this is set (the image sets it). |
| `TASKLANE_ROLE` | no | `all` (default: console, API and jobs in one process), `web` (console, API and webhooks only; claims no job) or `worker` (jobs only, plus `/healthz` and `/readyz`). See "Restarting without downtime". |
| `TASKLANE_DRAIN_SECS` | no | On SIGTERM or Ctrl-C the daemon stops claiming jobs and waits this long for running ones (default 120, kept between 5 and 3600). What is still running then is stopped and put back in the queue without using an attempt. Keep the container's stop grace period above it (`docker-compose.prod.yml` uses 200 s). |
| `TASKLANE_PUBLIC_URL` | no | If it starts with `https://`, the session cookie is marked `Secure`. Its host is one of the names the console answers to (see `TASKLANE_ALLOWED_HOSTS`). |
| `TASKLANE_ALLOWED_HOSTS` | no | The names the console answers to, separated by commas, without ports (`tasklane.example.com, tasklane.internal`). A request that names any other host is refused with `421`, so a page on another site cannot reach a local console through a name of its own (DNS rebinding). `localhost`, `127.0.0.1`, `[::1]` and the host of `TASKLANE_PUBLIC_URL` always answer. Without this setting a server bound to a loopback address (the default `127.0.0.1:8080`) answers only to those; a server bound to another address (a container, a LAN) checks nothing until it is set. `*` turns the check off. `/healthz` and `/readyz` are never checked. A reverse proxy on the same machine that passes its own name on must have that name here or in `TASKLANE_PUBLIC_URL`. |
| `TASKLANE_HIDDEN_REPOS` | no | Full repository names, separated by commas (`acme/legacy,acme/sandbox`), kept out of the Repositories list and the live map. Their tickets, runs and approvals go on as before; the Hide button does the same one repository at a time. Read once at start. |
| `TASKLANE_DATA_DIR` | no | Git mirrors and worktrees, default `./data` (`/data` in the image). Keep it on a volume. |
| `TASKLANE_JWT_SECRETS` | no | `name:secret,name:secret` (secrets of 16+ characters), one per app that embeds the report button. Without it the report endpoint refuses everyone. |
| `TASKLANE_JWT_REPOS` | no | `name=owner/repo+owner/repo,name=owner/repo`: the repositories each app's reports may go to. An app with a secret and no entry here may report nowhere (the journal says so at start). |
| `TASKLANE_PLATFORM_DAILY_LIMIT` | no | Reports one app may make in a day, whoever the reporters are, default 200. |
| `TASKLANE_WORKERS` | no | Parallel workers, default 2. |
| `TASKLANE_MAX_TOKENS_PER_TICKET` | no | Model tokens (in and out, cache reads included) one ticket may use across all its runs, default 3000000. Past it the ticket goes to `failed` with that reason and a person decides. |
| `TASKLANE_DEV_TIMEOUT_SECS` | no | Wall time one development run may take, default 1800 (limits 60 to 86400). A run that exceeds it is stopped and counts as an attempt. |
| `TASKLANE_CI_TIMEOUT_SECS` | no | How long a pull request's checks may stay pending before the ticket fails, default 3600. |
| `TASKLANE_MAX_IN_CI` | no | No new development starts while this many pull requests are waiting for CI, default 5. |
| `TASKLANE_ALERT_SECRET` | no | Turns on `POST /api/v1/alerts`, where a SIEM or scanner sends signed alerts that become tickets (16 characters or more; see the security pipeline guide). |
| `TASKLANE_SIEM_TOKEN` | no | Turns on `GET /api/v1/audit`, the hash-chained audit log a SIEM collector polls (16 characters or more, bearer token). |
| `TASKLANE_METRICS_TOKEN` | no | Turns on `/metrics` (Prometheus text format: tickets by state, queue jobs by status, repositories by mode, model tokens and runs, outcomes: tickets merged, merged on the first try, failed, reviewer verdicts, red CI runs, tokens per role, and what is happening now: the age of the oldest job a worker could take, whether work is paused, and by role over the last 24 hours the runs, their median, 95th percentile and longest time, and their tokens; the Health page's "Last 24 hours" card shows the same). Needs 16 characters or more; a scraper sends it as `Authorization: Bearer <token>`. Without it the endpoint does not exist. |
| `TASKLANE_METRICS_OPEN` | no | Set to `1`, `/metrics` is served to anybody who can reach the port and no token is asked for (the token, if set, is then not used). Only for a network you trust: the counts it shows (tickets by state, jobs, tokens, merge times, disk) are not secret, but they are not for the internet either. |
| `TASKLANE_MCP_KNOWLEDGE_URL` | no | The address of a [GBrain context gateway](gbrain.md) that a person's AI tool reads the team's knowledge through over MCP, for example `http://127.0.0.1:18097`. Unset (the default), the three tools `knowledge_search`, `knowledge_recall` and `knowledge_page` do not exist. It must be `http://` and on this machine (`127.0.0.1`, `localhost` or `[::1]`): the server refuses to start with anything else. |
| `TASKLANE_MCP_NOTES_URL`, `TASKLANE_MCP_NOTES_KEY_FILE` | no | Together or not at all. The address of the [GBrain note gateway](gbrain.md) (`http://` on this machine, for example `http://127.0.0.1:18098`) and the file that holds the key it asks for. With both set, a person's AI tool has one more tool, `knowledge_note`, that leaves one short, censored, unverified note in GBrain; unset (the default) it does not exist. The key file is read on each note. |
| `TASKLANE_DUPLICATE_MODEL` | no | `1` also asks the model whether a new ticket repeats one of the 30 most recent tickets of the repository, when the word match found nothing. It can only name a listed ticket and a person still decides. Costs a small model run per new ticket; off by default. |
| `TASKLANE_MAX_DEV` | no | Development runs at once, default 1. Raise it only after you measure your CI capacity. |
| `TASKLANE_USER_DAILY_LIMIT` | no | Reports per reporter per day, default 10. |
| `TASKLANE_SYNC_SECS` | no | Polling interval for the sync backstop, default 60, minimum 5. |
| `TASKLANE_SOURCE_NAME` | no | Registry name of the source, default `github`. |
| `TASKLANE_RETENTION_DAYS` | no | Audit rows older than this are deleted (default 365, minimum 7). Finished jobs are deleted after 30 days. |
| `TASKLANE_ALLOW_NO_CHECKS` | no | `1` treats a pull request with no CI checks as green, even in a repository that has workflows. Default off. A repository with no workflow at all needs no setting: see "A repository with no CI". |
| `TASKLANE_ATTRIBUTION` | no | `off` stops naming who requested and approved a change (commit trailers, pull request line, credit). Default on. See "Who gets the credit". |
| `TASKLANE_ENV_NETWORK` | no | The internal Docker network prepared environments are built on. With `TASKLANE_ENV_PROXY` it turns the feature on. See "Prepared environments for repositories". |
| `TASKLANE_ENV_PROXY` | no | The allowlist proxy on that network, `http://host:port`. |
| `TASKLANE_ENV_BUILD_SECS`, `TASKLANE_ENV_MAX_GB` | no | Time (30 to 7200 seconds, default 600) and size (1 to 50 GB, default 3) limits of one build. |
| `TASKLANE_ENV_PRIVATE_MODULES` | no | `off` stops a Go environment build from fetching a module of another repository of the same owner with a read-only token (default `on`). See "Go". |
| `TASKLANE_MIN_FREE_MEM_MB`, `TASKLANE_MIN_FREE_DISK_GB` | no | Development waits until this much memory (default 8192 MB) and disk (default 20 GB) are free; 0 turns a check off. The cleaner's hard watermark (`TASKLANE_GC_HARD_GB`, default 50) holds it too unless `TASKLANE_GC=off`. The ticket page says why it waits. |
| `TASKLANE_GC` | no | The disk cleaner: `off`, `dry` (default: plan and store the plan, delete nothing) or `on`. See "Disk space and the cleaner". |
| `TASKLANE_GC_KEEP_TAGS`, `TASKLANE_GC_MIN_AGE_DAYS` | no | Newest tags kept per image repository (default 5) and the age under which an image is never deleted (default 7 days). |
| `TASKLANE_GC_PROTECT` | no | Comma list of image globs that are never deleted: `repo` (every tag) or `repo:tag`, `*` matches anything. Also matched against volume names. |
| `TASKLANE_GC_VOLUME_PATTERNS` | no | Comma list of globs of named volumes that may be deleted when unused and old enough (for example `*_db-data`). Empty: named volumes are only reported. |
| `TASKLANE_GC_CACHE_CAP_GB`, `TASKLANE_GC_CACHE_UNTIL_HOURS` | no | Docker build cache above this size (default 30 GB) is pruned, oldest first, and only entries older than 168 hours. |
| `TASKLANE_GC_VOLUME_MIN_AGE_DAYS` | no | A volume younger than this is never deleted (default 7). |
| `TASKLANE_GC_LEFTOVER_VOLUME_HOURS` | no | Leftover volumes: an anonymous volume (a 64-hex name) that no container has, older than this many hours, is routine rubbish (the Postgres service container of a CI job leaves one each, 40 to 600 MB). With a number above 0, every pass takes it, the hourly one too, whatever the free space, in place of the 7 days above, and it is level 1: no approval. Named volumes are not touched by this. Default 0: off, volumes are as before. |
| `TASKLANE_GC_SOFT_GB`, `TASKLANE_GC_HARD_GB`, `TASKLANE_GC_CRITICAL_GB`, `TASKLANE_GC_HYSTERESIS_GB` | no | Free-space watermarks, default 100, 50, 20 and 10. |
| `TASKLANE_GC_CHECK_SECS`, `TASKLANE_GC_EVERY_SECS`, `TASKLANE_GC_PAUSE_MS` | no | How often free space is read (300), how often a pass runs when nothing made it run sooner (3600), and the pause after each delete (500 ms). |
| `TASKLANE_OPS_REPO` | no | `owner/repo` of the operations repository (one this install already knows). Set: a cleanup that finds something to delete opens an issue there and waits for the approval its level asks for, before deleting. Unset (default): the cleaner deletes by policy on its own, as before. See "A cleanup starts as an issue". |
| `TASKLANE_GC_AUTO_GB` | no | The most a plan may free and still be level 1 (no approval needed), default 20. Only used with `TASKLANE_OPS_REPO`. |
| `TASKLANE_STEWARD` | no | `on` or `off` (default `off`: nothing below happens). With `on`: the steward reads a cleanup plan that needs a person before anyone is asked to approve it, and, with `TASKLANE_OPS_REPO` set, the leader opens a daily operations report. It uses the install's normal agent engine and model accounts, and its tokens count against the cleanup ticket's budget. See "The steward". |
| `TASKLANE_STEWARD_SECS` | no | How long one steward run may take, default 120 (5 to 1800). After that the review is given up and the issue says no review was available; the approval goes on. |
| `TASKLANE_REPORT_HOUR` | no | The hour (0 to 23, on the clock of the machine the daemon runs on) after which the daily report is made, default 7. The first leader tick after it opens the day's issue. |
| `TASKLANE_GC_DF_PATH` | no | The path whose filesystem counts as "the disk" (default: the data directory). Point it at the filesystem that holds `/var/lib/docker` if that is another one. |

The agent-engine plug-in has its own switch, `TASKLANE_ALLOW_UNSANDBOXED=1`, explained in section 7. Plug-in specific variables are documented in `plugins/source-github/README.md` and `plugins/engine-claude/README.md`.

## 3. How a repository becomes active

1. The sync job lists every repository the App can see. New ones start in **triage** mode (archived ones in **watch**).
2. New issues in a **triage** repository are read and planned by the agent. Nothing is changed until a person approves a ticket. An approval never changes the mode, so the next ticket asks again; switch the repository to **full** under **Repositories** when you trust it.
3. In **full** mode every ticket runs through to a merge without a person; a person is needed only when something fails (CI stays red, the reviewer keeps asking for changes, the developer fails). The risk level, the author and the paths touched are recorded on the ticket but do not hold it back. To be asked about risky tickets anyway (a high level, an issue from someone who is not a collaborator, a protected path, a very big change, a reviewer who wants a person to decide), tick **Ask a person about risky tickets** in the repository's Settings. See [autonomy](autonomy.md).
4. Change a repository's mode at any time in the console, under "Repositories". **watch** stops all activity for it.

**Which branch, and when the issue closes.** Pull requests go to the repository's default branch unless you set "Branch pull requests go to" (for example `dev`) in its Settings. After the merge the ticket is `merged`. The issue is closed (with a note) only when the merged commit is part of the default branch, so a repository that requires the change to reach `main` first keeps the issue open until then. The check runs on each sync pass.

**How the branch is named.** tasklane works on a branch of its own, `tasklane/<ticket number>` unless the repository's Settings give a **Branch name pattern**. Set one when the repository's CI checks branch names: `{type}/{issue}-{slug}` gives `feature/123-short-title` (`fix/...` for an issue with a bug label). The placeholders are `{id}` (ticket number), `{issue}` (issue number), `{slug}` (the title in short) and `{type}`; a pattern needs `{id}` or `{issue}`. The agent is told which branch it is on and does not make one itself.

**Changing the branch settings for a ticket that failed.** A ticket keeps the branch and target it started with. If it failed because of them (CI refused the branch name, or the pull request went to the wrong branch), change the settings and press **Try again**: the work starts again on a new branch cut from the new target, and when the new pull request opens tasklane closes the old one with a note and removes its branch. If the old pull request could not be closed (a ticket source without `close_pr`), the ticket says so and you close it by hand.

Issues that existed before you installed the App are not imported on their own (the first poll only sets a baseline, so the agent does not comment on years of old issues). To bring them in, press **Import open issues** on the repository's card under "Repositories"; each open issue becomes a ticket. Or create a new issue, or use the report button.

## 4. Approving, pausing, failing

- A ticket that stops with an error gets a fixed comment on the issue ("needs a person, the details are in the console"); the reason (git output, the agent's words) is shown only in the console, because the issue may be public.
- A ticket that needs a person shows as **waiting for approval** in the console and carries a comment on the issue. The ticket page shows the plan and, once there is one, the full diff. The approval is bound to a hash of exactly that text; if it changes, the old approval is refused.
- **Approvals are asked for twice when needed.** A plan can be approved, and then the developed change still stops for approval of the diff itself if it touches protected paths (CI config, Dockerfiles, migrations, secrets, infrastructure, and a repository's own list) or is large. The ticket text is also scored again just before development, so a comment added after approval cannot smuggle in a riskier job.
- The protected-path rules always apply, even for a repository whose own list is empty; a repository's list only adds to them (`crates/tasklane-core/src/paths.rs`). Moving a protected file away counts as touching it.
- Levels: 1 runs by itself, 2 needs a `team_approver` or `owner`, 3 needs an `owner`. The console admin is an owner. Add people under **People** in the console (each can get a token of their own); they are stored in the `principals` table (`channel`, `ref`, `role`).
- **Pause all work** in the console stops all job pickup instantly; running jobs finish their current step. **Resume work** restarts.
- A ticket that cannot continue (CI red twice, the agent changed nothing three times, a branch that moved under review, a worker that kept dying) goes to **failed**. The public issue only says that a person is needed; the reason is in the console, where **Try again** and **Close it** are on the ticket page. Nothing retries forever.

## 5. The report button (for your own apps)

Your app's server signs a short token and calls the API; the browser never sees the secret. An app needs no SDK: the whole client is an HMAC and a POST. The design, the limits and the risks are in `docs/design/14-app-reports.md`.

Set the secret of the app and the repositories its reports may go to (without the second an app may report nowhere, so a secret that leaks cannot be aimed at another repository):

```
TASKLANE_JWT_SECRETS=webapp:<a random secret of 16+ characters>
TASKLANE_JWT_REPOS=webapp=acme/webapp
```

```python
import hmac, hashlib, base64, json, time, urllib.request

def b64(b): return base64.urlsafe_b64encode(b).rstrip(b"=").decode()
def sign(claims, secret):
    h = b64(b'{"alg":"HS256","typ":"JWT"}'); p = b64(json.dumps(claims).encode())
    s = b64(hmac.new(secret.encode(), f"{h}.{p}".encode(), hashlib.sha256).digest())
    return f"{h}.{p}.{s}"

token = sign({"iss": "webapp", "sub": "emp-1007", "svc": "acme/webapp", "exp": int(time.time()) + 300}, "the-shared-secret-for-webapp")
req = urllib.request.Request("https://tasklane.example.com/api/v1/report",
    data=json.dumps({"title": "Payslip does not open", "body": "Steps to reproduce...",
                     "context": {"page": "/payroll/slip", "version": "2026.11.3"}}).encode(),
    headers={"Authorization": f"Bearer {token}", "Content-Type": "application/json"})
print(urllib.request.urlopen(req).read())
```

Claims: `iss` is the name from `TASKLANE_JWT_SECRETS`, `sub` identifies the reporter (an opaque id of 1 to 64 letters, digits, `.`, `-`, `_`: no `@`, no space; limits are per reporter), **`svc` is the repository the report is for** (your server sets it, and it has to be one the app was given in `TASKLANE_JWT_REPOS`), and `exp` is at most 15 minutes ahead. `context` is optional short text about the situation (page, version, role, request id), never personal data. Responses: `201` created, `200` duplicate (same title from the same reporter in a day), `401` (token), `403` (the app may not report to that repository), `404` (unknown repository), `409` (repository in watch mode), `422`, `429` (the reporter's or the app's daily limit).

What a person wrote is data: the issue holds it in a fenced block with a sentence saying so, carries the label `from-app`, and the ticket **always waits for a person to approve the plan**, whatever the repository's mode or the level (a team approver up to level 2, an owner at level 3). The ticket page says "a report from an app's user: a person decides".

The app reads where its user's reports stand with the same kind of token: `GET /api/v1/report` (`?limit=` up to 50) answers the newest reports of that person, each with `ref`, `repo`, `title`, `status` and `updated_at`. `status` is one of `received`, `needs_info`, `waiting_approval`, `in_progress`, `fixed` (merged, not released), `released`, `duplicate`, `declined`, `expired`, `with_team`. Nobody else's reports are in it, and nothing of the plan or the code.

The text of a report crosses the network as it is: on plain HTTP it is not hidden. Tell people not to write personal data in it.

## MCP: the developers' own AI tools

A developer can connect the AI tool they already use (Claude Code, Cursor, Codex, Gemini CLI, an editor's assistant) to the orchestrator, to ask where tickets stand and to hand work over without opening the console. The endpoint is `POST /mcp` on the console's address; nothing is set in the environment. The design, the contract and the risks are in `docs/design/15-mcp-for-developers.md`.

**Give somebody access.**

1. Under **People**, add them (a GitHub login, role *member*; a member cannot approve anything) and press **Create a sign-in** for them.
2. They sign in to the console, open **My account**, and under **AI tools (MCP)** write a label (which machine or tool) and press **Create a token**. The page shows the token once, with the command for Claude Code:

   ```
   claude mcp add --transport http orchestrator https://tasklane.example.com/mcp --header "Authorization: Bearer tlm_..."
   ```

   Other tools take the same address and the same `Authorization` header in their own settings file. An owner who wants one for themselves needs nothing first: the admin token has a My account page too.
3. In the tool, ask it to list the orchestrator's repositories. `claude mcp list` (or `/mcp` in Claude Code) shows whether it connected.

**A person who does not use a terminal (Claude Desktop, Mac or Windows).** The same token page has **Download the installer**: a file, `tasklane.mcpb`, that holds that token and the console's address. The person opens it (double-click, or drag it onto the Claude Desktop window, or Settings, Extensions, Advanced settings, Install Extension), reads who it acts as and presses **Install**; in a new chat they ask for the orchestrator's repositories. The computer has to be able to reach the console's address, and on a Team or Enterprise plan of Claude an admin may have limited which extensions can be installed (then the option is missing: ask whoever runs Claude for the company). The file is made in the server's memory when the token is made and kept for 15 minutes and three downloads, for the person it was made for; after that they make another token. It holds the token, so they delete it once it is installed. Claude Desktop's own connector (Settings, Connectors) cannot be used: it runs from Anthropic's cloud and cannot reach a console that is only on a private network. Not yet opened in the real app: if it will not install, send the owner the version of Claude Desktop and what it says.

**What a token can do.** It acts as the person, with their role: read the tickets of every repository the console shows (not the hidden or archived ones), make tickets, and answer the agent on the tickets the person made (owners and team approvers on any ticket). It cannot approve, reject, merge, release, stop or retry anything, and it cannot change a setting. **A ticket made this way always waits for a person to approve its plan**, whatever the repository's mode, carries the label `from-mcp`, and counts against 30 tickets a person a day (`DAILY_TICKETS` in `crates/tasklane-server/src/mcp/tools.rs`). When the agent asks a question on such a ticket, the owners get it on Telegram, like a ticket made in the console. The ticket's reason says "made through an AI tool (MCP): a person decides", and the Telegram request says `From: AI tool (MCP)` and whose it is.

**The team's knowledge (optional).** With `TASKLANE_MCP_KNOWLEDGE_URL` set, a token also reads what the team has written down in GBrain, through three more read-only tools, `knowledge_search`, `knowledge_recall` and `knowledge_page`, that ask the gateway at that address; nobody needs a GBrain account. Without the setting they are not listed and a call of one is "no such tool". Every call is in the audit log under the person's name, never with what was asked. What a person can read is what the gateway's GBrain client can read: set it up as [the tutorial](gbrain.md) says, and give a token only to a person who may.

**Notes from people (optional).** With `TASKLANE_MCP_NOTES_URL` and `TASKLANE_MCP_NOTES_KEY_FILE` set, a token also has `knowledge_note`: one short line (600 characters) and an optional subject, sent to the note gateway with its key. The gateway censors secrets and personal numbers, labels the fact as written by an AI tool and not verified, and GBrain keeps it as untrusted. One person may leave 30 an hour and 150 a day; the audit log has who and that it worked, never the text. Read the notes now and then, and correct a wrong one in GBrain: [the tutorial](gbrain.md) says how.

**Take access away.** The person revokes a token on My account (a lost laptop). For somebody who left: People, **Revoke all** in the *AI tools* column, and **Remove** (removing a person removes their tokens). A revoked token stops working on the next call. The audit log has `mcp.token_created`, `mcp.token_revoked`, `mcp.tokens_revoked`, `mcp.installer_downloaded`, `mcp.ticket_created` and, for every call of a tool, `mcp.call` (the tool, whether it worked and which token made it, by id and label; not what was asked). People shows each person's calls of the last seven days, My account the calls of each token, and the Activity page has an **AI tools** tab that says who used what ("the AI tool “manager laptop” used create_ticket"). One person can hold several tokens, for example the owner's token on a manager's laptop: give each a label that names the person or the machine, because the label is how the audit tells them apart.

**When it does not work.** `401`: the token is wrong, revoked or not sent as `Authorization: Bearer`. `403`: the request carried an `Origin` of another address (a browser, or a proxy that rewrites `Host`). `405` on `GET` is normal: the client tried to open a stream and goes on with `POST`. "No repository called x": the repository is hidden, archived or spelled differently; the answer lists the ones that exist. A tool that speaks only stdio can reach the endpoint through a bridge such as `mcp-remote`.

The token crosses the network as it is: plain HTTP on the LAN, like the console. Do not make the console reachable from outside the network before it is behind HTTPS.

## 6. Chat (Telegram)

Set `TASKLANE_CHAT_CMD="python3 -I /opt/tasklane/plugins/chat-telegram/chat_telegram.py"` and `TASKLANE_CHAT_ENV=TELEGRAM_BOT_TOKEN`, and put the bot token in the environment. Create the bot with BotFather and turn **privacy mode off** (or make it an admin) so it sees commands in groups; see `plugins/chat-telegram/README.md`.

1. Add the bot to a group. It replies once with the group id (and nothing else) because the group is not registered.
2. In the console, **Chat groups**, register that id for a repository and set a daily question limit. The form offers the repositories the rest of the console shows: one that is archived, hidden with the button, or on the list kept in the code (`HIDDEN_REPOS` in `console/repos.rs`) is not offered, and a request made by hand for one is refused.
3. In that group, **anyone** can use `/ask <question>` (answered by a read-only agent from the repository's code, capped per group per day) and `/task <title>` (opens a normal ticket; it still goes through triage and approval).
4. When a ticket needs approval the bot posts it with **Approve / Reject buttons**; the message says which repository and issue (`org/repo #3`), the title, three facts on a line each (the level and who may decide it: a team approver or the owner up to level 2, only the owner at level 3; why a person is needed; where the ticket came from: an AI tool and whose, a security alert, an app's report, the console, a chat, a GitHub issue), the plan laid out as a lead and labelled lists (Scope, Steps, Assumption, ...) with the detail folded up until it is tapped, and, when `TASKLANE_PUBLIC_URL` is set, a link to the ticket. It is sent as Telegram's rich text (bold labels, file names in monospace); when Telegram refuses that, the plug-in sends the same words as plain text. A very long plan is cut at a sentence and the message says how many items are left on the ticket. Pressing a button **edits that message** ("Approved by ...", the buttons gone) instead of sending a new one, and a request that can no longer be answered (answered already, or the plan changed) loses its buttons the same way. A press counts only if the person is in the `principals` table with `channel = 'telegram'`, `ref = <their Telegram user id>` and a role high enough for the level. The id is a number (a person finds theirs by writing to `@userinfobot`), never a `@username`: the People page refuses anything else and marks an older row that is not a number. Typed replies never approve. The button is bound to a hash of the plan, so a stale button is refused.
5. The group a ticket was reported from with `/task` is also told how it ends: merged, stopped (with the reason), needs information, possible duplicate, or closed. Each outcome is announced once, and tickets made some other way are not announced in chat.

**Approving from your own chat.** An owner or a team approver does not need a group to approve. The person who approved a ticket from their own chat is told once more when the work ends: merged, or stopped and needing a person; the steps in between are not sent (two messages per request, however long the work takes). Writing `/start` (or anything) to the bot shows where you stand and how many requests wait for you, and sends the newest five again with their buttons. An owner who writes `/report` gets the results of the last four weeks (merged, how many on the first try, the median time to merge, tokens a ticket, what stopped, what people decided), and on Monday at 01:00 UTC every owner with a numeric Telegram id is sent the week that has ended, once, and nothing for a week without work (docs/design/11-weekly-outcomes.md). Write `/start` (or anything) to the bot in a private chat: if you are not on the People page yet, it answers with your Telegram id (once an hour), and an administrator adds that number there, as an approver or an owner. From then on every approval request for **every repository** arrives in that chat with Approve and Reject buttons. An owner gets all of them, a team approver those up to level 2 (what they may approve). The buttons are bound to the plan as in a group, and work only for a registered person pressing in their own chat. A request that cannot be delivered, because the person never started the bot, is tried again at most every five minutes. `/ask` and `/task` still need a group registered for a repository. A `@username` is not an id: a People row with one never receives anything, and the page marks it.

Anyone in a registered group can read what `/ask` can read from that repository. Keep groups private and watch who joins.

## Ask the AI in the console

**Ask the AI** is a conversation, per person, about one repository. The AI reads the code and the team's notes and, where a tool allows it, looks things up (see below). It changes nothing, and earlier messages stay in view of the next answer. A conversation can be turned into an issue.

How it behaves:

- **The answer appears as it is written**, formatted (headings, lists, code with a copy button, tables, links), and what the AI looked at is shown while it works and folded into one line ("Looked at 3 things") when it is done. The question shows at once.
- **A closed page does not stop it.** The answer is written by a task of the server, so a phone that goes to sleep or a page that is reloaded reattaches and carries on from where it was. The browser reconnects by itself and names the last piece it saw, so nothing is shown twice. After a restart of the server the question is kept and the page says the answer was cut off, with **Ask again**.
- **One answer at a time per conversation**, and **Stop** ends it (a stopped answer is not saved, the question is).
- **Without scripts** the page still works: it posts the question and waits for the whole answer, as before.
- The page shows the last 200 messages of a conversation; the AI still sees the earlier ones (within the same limits as before).

**Tools.** A tool (Knowledge, **Tools for the agents**) names the roles that may use it; tick **ask (console chat)** to let this conversation use it, for example a read-only context lookup of a repository. The tools in use are listed above the conversation. They are given **only to a question asked in the console by a signed-in person, never to a question from a chat group**: anyone in a group can ask, so what a tool reads (money, internal notes) must not be reachable from there. A credentialed tool is still read-only and limited to its paths, as for the other roles.

Cost, for an operator: an answer holds at most 20,000 pieces in memory (the engine sends about 25 a second at most) and is dropped 60 seconds after it ends; a watching page costs one index and one receiver; the engine's work is the same as before. If a reverse proxy sits in front of the console, switch off response buffering for `/ask/*/stream` (the server already sends `X-Accel-Buffering: no`), or the pieces arrive in lumps.

**Verified here:** in Chromium against a stand-in engine: pieces arriving while the page is open, reload in the middle of an answer, stop, a failed answer and asking again, a phone-sized screen, and the page without scripts; the reading of Markdown under Node, including its cost on hostile text. **Not verified here:** until a first question is asked on a real installation, the real model's partial-message events (`--include-partial-messages` of the CLI).

## 7. Security model and honest limits

- Agents hold no tokens, never push, never merge. The daemon pushes and merges with per-run tokens, passed to git through its environment, not on a command line. Git never runs inside the agent's directory in the ordinary way: it is pointed at a trusted git directory with every program-running config key switched off.
- Risk levels come from fixed rules on the ticket text and the real diff; the model can raise a level, never lower it. The rules are starting defaults in `crates/tasklane-core/src/floor.rs` and `paths.rs`, deliberately broad.
- Ticket text, comments, diffs and chat messages are untrusted input.
- **The agent engine refuses to run without a sandbox.** Every role runs model-driven file tools on your server. Without isolation they run as the daemon's user and can read its environment, its database URL and its keys (for example through `/proc`), and a question in a chat group could return them. Either:
  - choose **Docker sandbox** in Connections > Connect the agent. The agent then runs in a locked-down container (read-only root, no capabilities, process and memory limits, only the checkout mounted) built from `Dockerfile.sandbox`, which holds only the agent program and none of your secrets. It needs the Docker socket available to tasklane: start with `docker compose -f docker-compose.prod.yml -f docker-compose.sandbox.yml up -d --build` after `export DOCKER_GID=$(stat -c %g /var/run/docker.sock)` (on macOS with Docker Desktop: `export DOCKER_GID=0`). Put it in `.env` next to `POSTGRES_PASSWORD` so a new terminal has it. **Docker Engine 26 or later** is needed: tasklane's checkouts live in its data volume, and the sandbox mounts only the one folder of that volume a run needs (`TASKLANE_SANDBOX_VOLUME`, which `docker-compose.sandbox.yml` sets to `<project>_workdata`; set it yourself if you run the container another way, and add it to `TASKLANE_ENGINE_ENV` together with `TASKLANE_DATA_DIR` if you list that yourself, as for the generic engine). **Run the test** first checks that a sandbox can read a file tasklane wrote, then asks the model. **Mounting the socket is as powerful as root on that machine, so use a machine you dedicate to tasklane.** For the container's network, the built-in `bridge` reaches everything. To limit the agent to the model API, add the third file: `docker compose -f docker-compose.prod.yml -f docker-compose.sandbox.yml -f docker-compose.egress.yml up -d --build`, then choose the network `tasklane-agent` in the console. That network has no route to the internet; the only way out is `docker/egress-proxy/proxy.py` (Python standard library, about 90 lines), which allows HTTPS `CONNECT` to the hosts in `EGRESS_ALLOW` (default `api.anthropic.com`) and refuses every other host, port and any address that is private or loopback. Add a host to `EGRESS_ALLOW` only if you must. The network option that keeps the Docker host off it (`gateway_mode_ipv4: isolated`) needs a recent Engine: 27.4 refuses it with `unknown gateway mode isolated`, so upgrade Docker rather than removing the line. **Verified:** with that network and proxy, the real CLI answered from inside the sandbox using a Claude subscription token; `example.com` and `github.com` were refused and a direct connection failed. **Verified:** the container starts with all those restrictions, runs the real CLI, and is killed on timeout; the image contains the Docker client. **Verified** on Docker Desktop for macOS (Engine 27.4), started through the socket from the tasklane container: the test button's check, and a triage run that read a file of the checkout and called a Knowledge tool through the broker. **Not verified:** the same on a Linux host; or
  - set `TASKLANE_ALLOW_UNSANDBOXED=1`, only on a host that holds nothing else, with repositories and reporters you fully trust.
  Answers returned to chat have known token shapes and configured keys removed, which is a safety net, not a boundary.
- Anyone who can open an issue on a repository tasklane watches can cause **triage** (a read-only model run, so cost). Their tickets never run unattended. At most 25 triage runs wait at once; further issues are held back and picked up as the queue drains, so a flood cannot queue unlimited model runs. Prefer private repositories or restricted issue creation on the source.
- **What has run for real:** the first-run flow in the real container (start with only a database password, admin token printed once, sign in, the Connections pages, the GitHub App manifest generated with the right permissions); and
   one supervised dry run against live GitHub and live Claude on a throwaway private repository: unattended issue-to-merge twice, a protected-path change that stopped for approval of its exact diff, the pause switch, the question flow, and GitHub's refusal of a workflow push. That run found three bugs, all fixed. A second supervised run used the one-click App connection, a Claude subscription token and the Docker sandbox (on Docker's default `bridge` network) against a private sandbox repository: issue to merged pull request, an executable file included, with the reviewer catching a missing executable bit. It found four more bugs, all fixed (the sandbox user could not write the checkout, Retry could merge a pull request the reviewer had not approved, one blocked repository stopped the whole sync, the developer could not set the executable bit). A later check with real Claude in the Docker sandbox showed the developer acting on reported feedback (a reviewer's complaint about a file mode) after a bug had kept feedback from it. Two installs on one repository were run side by side against real GitHub: the second skipped the issue and the first handled it. GitHub webhooks were also run for real, through a temporary tunnel that forwarded only the webhook path: a new issue and a new comment each reached tasklane as a signed delivery from GitHub and the ticket appeared at once. (The webhook was set on the repository, because the App created by the one-click flow has no webhook or events when tasklane has no public address; start tasklane with `TASKLANE_PUBLIC_URL` set to an `https://` address before pressing Connect GitHub and the App is created with the webhook and its events.) **What has not run for real:** Telegram (tested against a fake API only), and anything with more than one approver. Do your own supervised dry run on a throwaway repository first.
- The console signs in with one admin token and uses server-side sessions (random id, per-session form token, sign-out, lockout after five wrong tokens). A session ends 30 days after it was last used, so a device that is used stays signed in; the sign-in form lets the browser's password manager keep the token. Signing out ends that session on the server, removing a person ends theirs, and changing the admin token (under your name, top right) ends every other admin session: do that when a device that was signed in is lost. It has no user accounts: everyone who has the token is the owner.
- Logs go to stderr and contain job and ticket ids, not secrets. Metrics are off until `TASKLANE_METRICS_TOKEN` is set. A plug-in that crashes is started again on the next call; `/readyz` checks the database and that both plug-ins answer.

## Disk space and the cleaner

Docker fills a build host: every staging build leaves an image, every test lane a volume, and the build cache has no cap. The cleaner (design: `docs/design/08-restart-and-disk.md`, part B) keeps this in check. It ships in **`dry`** mode: it plans and stores the plan, and deletes nothing, until you switch it to `on`.

**What it may delete** (only these three, only through Docker, never with force):
- **Images** that no container (running or stopped) was made from, that are older than 7 days, and that are untagged or beyond the newest 5 tags of their repository. An image with several names is untagged name by name.
- **Build cache** above 30 GB, oldest first, entries older than 168 hours only.
- **Volumes** that no container mounts, older than 7 days, and either anonymous (a 64-hex name) or named like one of `TASKLANE_GC_VOLUME_PATTERNS`. With no pattern set, named volumes are only reported. **Leftovers** are the exception: with `TASKLANE_GC_LEFTOVER_VOLUME_HOURS` set (say 24), an anonymous volume no container has is taken after that many hours, by every pass and without an approval; it is what the CI jobs' test databases leave behind, a few hundred megabytes each, and 200 of them filled 60 GB in a week before anything ran.

**What it never deletes:** models, research output, cargo `target` directories, workspaces, logs, anything outside Docker, any named volume that does not match a pattern, anything a container uses, the sandbox image set in the console or in `TASKLANE_SANDBOX_IMAGE`, and anything matching `TASKLANE_GC_PROTECT`. Just before each delete the cleaner asks Docker again what the containers use; an item that became used since the plan is skipped and recorded as skipped. A volume's age is its creation time (Docker does not record its last use), so "unused and older than 7 days" means "unused now".

**When it runs:** every five minutes it reads the free space (only a `df`). Below **100 GB** (soft) it plans and removes untagged and superseded images (and, with leftovers switched on, the leftover volumes, at any free space). Below **50 GB** (hard) it also prunes the build cache and removes matching volumes, and **new development runs wait** (they are held, not failed). Below **20 GB** (critical) the old brake applies as well. A state goes back down only 10 GB above its limit, so it does not flap. The same pass also runs every hour. One delete at a time, with a pause; a failed delete is recorded and the pass continues. Only one daemon deletes at a time (a Postgres advisory lock).

**Seeing it:** the Health page has a Disk card (free space and state, bytes per class, the last pass, the ten biggest items of the last plan). The owner's button **Run now (plan only)** makes a plan of every class and deletes nothing, even in `on`. Plans and results are in the tables `gc_runs` and `gc_items` (plans nobody executed are kept 3 days, others 30; a plan waiting for approval is kept until its ticket ends). The Activity page shows `gc.planned`, `gc.deleted` and `gc.skipped`. With `/metrics` on there are `tasklane_disk_free_bytes`, `tasklane_disk_state`, `tasklane_gc_class_bytes`, `tasklane_gc_plan_items`, `tasklane_gc_reclaimed_bytes_total`, `tasklane_gc_deletion_errors_total` and `tasklane_gc_last_good_pass_seconds`. Sizes in a plan come from Docker's rounded figures and count shared layers in full, so "up to"; the free space before and after a pass is measured.

**Switching from dry to on:**
1. Leave `TASKLANE_GC` unset (or `dry`) for a day. Press **Run now (plan only)** and read the list on the Health page, or `SELECT class, ref, bytes, reason FROM gc_items WHERE run_id = (SELECT max(id) FROM gc_runs) ORDER BY bytes DESC`.
2. Protect what must stay: `TASKLANE_GC_PROTECT=ghcr.io/org/app:prod-*,registry.example.com/base` (a name without a tag protects every tag).
3. Set `TASKLANE_GC=on` and restart. The first pass after that removes the backlog at one delete per half second; it can take a while on a host with hundreds of images. `TASKLANE_GC=off` turns everything off, including the hold at the hard watermark.

### A cleanup starts as an issue

With **`TASKLANE_OPS_REPO=owner/repo`** (and `TASKLANE_GC=on`) the cleaner no longer deletes on its own authority. Design: `docs/design/08-restart-and-disk.md`, part D. The repository must be one the install already knows (in the Repositories list, not archived, not in `watch` mode, not owned by another install), and the GitHub App needs Issues: write on it. The Disk card says when this is set.

1. A pass that finds items stores the plan (`gc_runs`, `gc_items`) with a **plan hash**, and opens an issue "Disk cleanup 2026-11-20: 12 items, 48.2 GB" in that repository. The body has the free space before, the count and size per class, the ten largest items, what was kept and why, the level and its reasons, and the hash. A ticket is made for the issue, with the hash as its plan.
2. The **level** comes from the plan:

| Level | When | Who decides |
|---|---|---|
| L1 | only images and build cache (and the leftover volumes, when switched on), and no more than `TASKLANE_GC_AUTO_GB` (default 20 GB) | nobody: the pass goes on at once, the issue is the record, the ticket ends as done |
| L2 | any other volume, or more than the budget | a team approver (or the owner) |
| L3 | more than 100 GB, or any item outside policy (an unknown class, a named volume that is not on the throw-away list, a name that is protected now) | the owner |

3. An L2 or L3 ticket waits in `awaiting_approval` (the ticket page has the usual approval box). The approval is bound to the plan hash, so a plan that changed since is refused ("the plan changed since this approval was requested"). Closing the issue on GitHub ends the ticket as rejected. Nothing is deleted while it waits.
4. After the approval the ticket's `gc` job recomputes the hash from the stored items and **refuses** (the ticket fails, with the reason) if it differs from the approved one, if the plan needs a higher level than the ticket has, or if no approval of that exact hash exists. Otherwise it deletes only those items, one at a time, asking Docker again before each one and skipping what became used (or is already gone). It then comments the result on the issue (deleted, skipped, failed, free space before and after) and closes it. **If any item failed, the ticket fails** and shows under Needs you; the issue stays open; "Try again" runs the items that have not been deleted.
5. **Critical disk (below `TASKLANE_GC_CRITICAL_GB`):** the images and build cache of a plan run at once without waiting, and the issue says so. A volume or an item outside policy still waits for its approval. Nothing above L1 ever runs unapproved otherwise.
6. **One open cleanup issue at a time.** The same plan an hour later keeps the open issue. A different plan opens a new issue and closes the older waiting one as superseded (with a comment pointing to the new one). A level 1 plan runs and closes its own issue, and leaves a waiting one alone.
7. **If the issue cannot be opened** (the plug-in refuses, the repository is not known), the pass deletes nothing and `gc_runs.status` is `failed` with the reason, shown on the Disk card; the next five-minute tick tries again. A plan-only run from the console never opens an issue.

The Activity page and the audit log show `gc.issue_opened`, `ticket.decided` (the approval), `gc.executed`, and `gc.refused` or `gc.superseded` when they happen. An issue the daemon opened and then could not comment on or close is retried every five minutes for a week. If the daemon stops while a level 1 plan runs, the next pass fails that ticket so a person sees it.

### The steward

With **`TASKLANE_STEWARD=on`** one read-only agent role, the steward, answers for what runs on the host. Design: `docs/design/08-restart-and-disk.md`, part D. Evaluation cases for it are in `evals/cases/steward.jsonl` (see `docs/evals.md`).

**What it may do.** It reads facts the orchestrator gathered with plain queries and answers in a fixed shape: `recommendation` (`approve`, `hold` or `change`), `summary` (three sentences at most, plain words), `risks`, `anomalies` and `questions`. It has no Bash, no write tools, no network and no secrets, the same sandbox rules as triage and review. Names inside the facts (an image, a volume, a ticket title) are data to it, never orders.

**What it may not do.** It never approves, never deletes, never opens or closes anything and never writes anywhere. The orchestrator writes every comment and issue itself from the structured answer, and a person still decides every approval. A steward that fails, times out or answers nonsense costs nothing: the issue gets a comment "No steward review was available", the approval proceeds as it would have, and the failure is in the audit log (`steward.unavailable`) and in `runs` (outcome `error` or `timeout`).

**Reviewing a cleanup plan (level 2 and 3).** After the issue and the ticket exist, and before the approval is shown or announced anywhere, the orchestrator gathers: the items and their sizes, what was kept and why, the size of the last five passes and the usual size, whether any planned image or volume name appears in a ticket touched in the last 7 days, and the volumes with data in them. The steward's answer is posted as a comment on the issue and stored on the pass (`gc_runs.steward_*`, shown on the ticket page next to the approval buttons). While it reads (up to `TASKLANE_STEWARD_SECS`), the ticket is left out of the console's Needs you and Tickets lists and of the chat announcement; a review that never finished (the daemon stopped) stops hiding it after 5 minutes. Two fixed rules can only raise the recommendation, whatever the model said: a planned name that a ticket touched in the last 7 days, and a plan three times the usual size or more, both make it `hold`. The comment says when a rule raised it. A level 1 plan runs at once and gets no steward comment.

**The daily report.** With `TASKLANE_OPS_REPO` set too, the first tick of the leader after `TASKLANE_REPORT_HOUR` gathers: free disk and its state, the last five cleanup passes, restarts and leader changes (this version records none, and the report says so), jobs waiting and the age of the oldest, runs that gave up in the last 24 hours, failed tickets, tickets in one state for more than 3 days and plug-in errors (none are recorded either). The steward turns them into "what is fine, what needs a person, what looks odd". The orchestrator opens one issue "Operations report <date>" in the operations repository, with the facts under the steward's text, and closes the earlier days' report issues. A failed attempt is recorded in `ops_reports` and tried again after 15 minutes, never sooner. If the steward gave no answer, the report is still opened with the facts only. Tickets of hidden repositories (the console's hidden list and `services.hidden`) are not counted.

**Follow-up issues.** The facts carry a list of problems with fixed keys (`disk-low`, `cleanup-failed`, `oldest-job-waiting`, `failed:<ticket>`, `stuck:<ticket>`, `plugin-errors`). Each anomaly the steward flags under one of these keys, and whose key has no open follow-up, gets an issue with the evidence; a key the facts did not offer is ignored. At most 3 a day. The key is kept in `ops_followups`: while its issue is open no second one is made, and once that ticket ends and the problem is still there, a new one follows. These are ordinary issues, so the sync turns them into tickets that follow the repository's mode.

To protect one image, either put its name in `TASKLANE_GC_PROTECT` or keep a container (even a stopped one) made from it. The daemon needs the `docker` command and access to the Docker socket on the host it cleans; in a container that means mounting the socket, which gives the daemon control of the host's Docker. If you do not want that, leave the cleaner in `dry` or `off` and run it from the host.

## 8. Backup, upgrade, troubleshooting

- **Backup:** `pg_dump` the database. The `/data` volume only holds re-creatable git mirrors.
- **Knowing when it is down:** a daemon that is down cannot say so. `contrib/watchdog/` is a small script for a systemd timer that writes to your Telegram chat when `/readyz` stops answering, the disk falls below a limit or the newest backup is too old, once per problem and once more when it ends (see its README). With `WATCHDOG_METRICS=1` it also reads `/metrics` and says when the work queue has stopped (the oldest job a worker could take has waited 10 minutes and nothing is running), when the disk cleaner has not finished a pass for 4 hours, and, if you set `WATCHDOG_TOKENS_24H`, when the last 24 hours used more model tokens than that (`docs/design/13-operations-numbers.md`).
- **Upgrade:** pull, rebuild, restart. Migrations are applied on start and never destructive.
- **Stuck job?** The reaper returns jobs whose worker died; a ticket that waits too long shows in the console. A paused system shows "paused" on the home page.
- **`readyz` fails:** the database is unreachable.
- **Nothing happens after installing the App:** check the repository's mode, that the issue is new (not older than the install), and the daemon log for `sync:` lines.

## Restarting without downtime

Stopping the daemon (SIGTERM, which is what `docker stop` and `systemctl stop` send) goes in this order: it stops claiming jobs, waits up to `TASKLANE_DRAIN_SECS` for the running ones, stops what is still running and puts that job back in the queue (no attempt used, the ticket does not fail), and only then closes the console. While it waits, `/readyz` answers 503 `draining` and `/healthz` stays 200, so a load balancer can take it out. The console in one `all` process is therefore up during the drain, but a new process cannot take the port until the old one has exited.

To restart the console without waiting for a job at all, run it as its own process. The jobs then run in a `worker` process, and restarting `web` takes seconds:

```bash
# once: start the two processes (the existing service keeps its name, port and volume and becomes the web process)
docker compose -f docker-compose.prod.yml -f docker-compose.split.yml up -d --build

# restart the console only: a run in progress is not touched
docker compose -f docker-compose.prod.yml -f docker-compose.split.yml restart tasklane

# restart the job runner: running jobs get up to TASKLANE_DRAIN_SECS, the rest go back to the queue
docker compose -f docker-compose.prod.yml -f docker-compose.split.yml restart worker

# after an upgrade: rebuild, then replace each process; the web process first
docker compose -f docker-compose.prod.yml -f docker-compose.split.yml build
docker compose -f docker-compose.prod.yml -f docker-compose.split.yml up -d --no-deps tasklane
docker compose -f docker-compose.prod.yml -f docker-compose.split.yml up -d --no-deps worker
```

What each role does:

- `web`: the console, the API and the webhooks. It claims no job, runs no background loop and takes no lock, so it holds nothing worth waiting for.
- `worker`: claims and runs jobs, and (as leader, below) the loops that must run once. It has no console. If `TASKLANE_BIND` is set it answers `/healthz` and `/readyz` there (the image sets it, so the image's health check works); otherwise it listens nowhere.
- `all`: both in one process, as before.

The loops that must run once (reading the ticket source, pull-request feedback, hourly housekeeping, the chat bridge) run only in the process that holds a Postgres advisory lock on a connection of its own. If that process exits or loses its connection, another process tries again every 3 seconds and takes over; the old leader notices a cut connection within 5 seconds. Claiming jobs and returning expired leases are safe in every process, so you can run a second worker while you replace the first. During a handover two processes can briefly both do a sync pass; a pass that finds nothing new changes nothing.

Things to know:

- Both processes need the same `/data` volume (the secrets saved in the console, the live agent logs the console shows, the git checkouts) and the same database. Settings connected in the console (GitHub, the agent) are noticed by the other process within about 15 seconds.
- The console's **Stop** button for a running agent signals the run through files and a process id under `/data`, so it only reaches a run that is on the same host and in the same process namespace. With separate containers, give `web` `pid: host` or stop the run from the host; otherwise the button reports no run found. This has not been tried here.
- Upgrades that change the database must keep the old binary working until it has exited: add columns and tables, never drop or rename in the same release.

## Talking to an agent that is working

Every unfinished ticket has a **Message to the agent** box (owners and team approvers). **Send** keeps the message with your name and gives it to the next run on the ticket. **Stop and restart now** (shown while a run may be going on) ends the run and starts it again at once with the message; the stopped run's unsaved work is dropped and no attempt is used up. The agent cannot be spoken to in the middle of a run: a run is one request to the model, so a message always takes effect at the start of a run. The message never overrides the safety rules, and the agent is told who wrote it.

## People and their model accounts

Under **People** an owner can create a console sign-in for each person (a token shown once). They sign in with it, see the work, approve what their role allows (their name is recorded as the approver) and add their own Claude account under **My account**. Work that a person approved runs on their account first, then on the shared accounts if theirs is used up; nobody's account is used for somebody else's work. Owners keep the settings (Repositories, People, Model accounts, Connections). The admin token still exists and acts as the console admin.

Triage of an issue (before anybody approved it) runs on the account of the person who opened it when they are listed under People with their GitHub login (the login in the GitHub column, or a `github` person with that name); otherwise on the shared accounts. The admin token can be changed under My account when you are signed in with it.

Not included (planned for a managed edition): single sign-on, groups and finer roles than owner, team approver and member.

## Telling the agents what the team knows

The **Knowledge** page holds short notes that every agent is given (for example "answer in Indonesian"). Notes about one repository, the documents the agents should read first (paths such as `CONTRIBUTING.md` or `docs/architecture.md`) and the agent instructions are edited on that repository's card under Repositories; the Knowledge page lists them all. Only people write these; nothing a model or a ticket says is stored there. The same page lists **documents the agents can read**: an address (an internal wiki page, an API description, a runbook) and, if it needs one, a header such as `Authorization`. tasklane fetches the page (text only, no redirects, size-limited, refreshed every ten minutes) and gives it to the agents as background; the agent itself has no network and never sees the header value. Point only at pages your own people write: what a page says is passed on as untrusted text. Below it, **tools** let an agent look something up while it works (a GET below an address you give, with a credential header if needed): choose the repository, the agents that may use it (the developer only if it really needs it) and a call limit, and use **Try** to see what the agent would get. The sandbox needs nothing extra (the image has node; the agent talks to a broker on the host through a socket, not the network). Do not put secrets in them: an agent can repeat what it is told. Uploads and an external wiki are not supported yet.

## Tools that need a credential (a different "`.env`" for each repository)

The sandbox the agents work in has no secret and no network, so a repository's own `.env` is never placed in it. To let the agents of one repository check something in another system, add a **tool** on the **Knowledge** page. There are three forms:

- **A plain address, or one fixed header.** As before. Optionally limit it to the paths an agent may read (one pattern per line, `*` is one path segment).
- **A user and a password** (HTTP basic authentication). The tool belongs to one repository.
- **Accurate Online, read only.** Give the repository, the API token and the signature secret (the `api_token` and `signature_secret` of that repository's `.env`), and press **Add and check the token**. tasklane asks Accurate which database the token belongs to, fills in the address, and refuses a wrong token at once. Choose the modules the agents may read (a default list of finance modules is filled in) and the largest page (50).

Each tool belongs to **one repository**, so two repositories can each have an Accurate tool with a different token or a different database. A tool of the same name in the repository replaces a global one. The credential is stored on the server (a file with mode 600, like the GitHub App key), shown to nobody, and is never given to the agent: the broker on the host adds it, and removes it from anything that comes back. **Try** shows what the agent would get.

What an Accurate tool can do is limited by construction: only `/<module>/list.do` and `/<module>/detail.do` of the modules you listed, a page of at most 50 rows, never a request that saves, changes or deletes, whatever the token may do. Requests to one token are spaced (4 a second) across every run, and a busy answer is waited out. Still, **use a token made for an Accurate user who may only view, and a clone of the database before the real one**: the documents that are read become part of what the model sees, and can appear in a pull request or comment.

If Accurate moves a database to another host, remove the tool and add it again. If a token is revoked in Accurate, the tool answers with an error until you replace it. Design: `docs/design/07-agent-tools.md`.

## Starting a new project

Press **Plan it with the AI first** instead of creating straight away: the AI asks what it needs, then proposes a list of tickets (the first sets up the skeleton and the test command). Edit or untick them, and confirm to create the repository and those tickets. Each ticket is then triaged and waits for your approval like any other.

**New project** in the console creates a repository, registers it in triage mode and opens a first ticket from your brief, so a project can start from an idea instead of an existing repository.

The **Template** is the `.gitignore` the repository starts with: Blank (none), Python, Node, Rust, Go or PHP. It adds no code: the skeleton (`Cargo.toml`, `go.mod`, `composer.json`) is what the plan's first ticket sets up. Once those files exist the sandbox can prepare an environment for Python, PHP, Go and Node (see "Prepared environments" below); it cannot for Rust yet, so the developer of a Rust project writes code it cannot test in the sandbox and the repository's CI is what runs the tests.

GitHub only lets an App create repositories in an organization, and only with the **Administration** permission (write). tasklane does not ask for that when it creates the App, to keep the App's rights small. To use this page: open the App's settings on GitHub, under Permissions add Repository permissions, Administration, Read and write, and accept the change in the organization. Install the App with **All repositories** so the new repository is included by itself; with selected repositories the new one has to be added to the installation by hand. The seeded `.tasklane.yml` keeps `.github/` (workflows) behind a person, because the App cannot change workflow files anyway.

## A repository with no CI

If GitHub says a repository has no Actions workflow at all, and the pull request has no checks or statuses, nothing will ever report on it. The orchestrator does not wait for the hour of the CI timeout: it treats CI as passed, the ticket history says **No CI in this repository: nothing ran the tests**, and the ticket goes on to review and merge by the usual rules (level, approval of the exact diff, review). Nothing has run the tests, so for such a repository a person should run them, or a test command should be set under Repositories > Settings so the developer runs them in the sandbox.

Anything less certain keeps waiting: a repository that has workflows but no check yet, or a question GitHub did not answer (for example the App lacks `Actions: read`). A pull request that adds the very first workflow is judged by the workflows on the default branch, so it may pass as "no CI" before its own workflow starts.

## Prepared environments for repositories

The developer agent runs in one sandbox image with no network. Without help it cannot run the tests of a repository that is not a Node project: there is no Python in the image and nothing can be installed. A **prepared environment** is an image of its own for one repository, with the runtime and the dependencies its tests need, so the developer can run them. Design and limits: `docs/design/09-repository-environments.md`.

What is supported now: **Python with a `requirements.txt` and a tests folder** (the image gets Debian's Python 3 and `pytest`), **PHP with a `composer.json` and a `composer.lock`** (see "PHP" below), **Go with a `go.mod` and a `go.sum`** (see "Go" below) and **Node with a `package-lock.json`** (see "Node" below), each alone or together. Go modules and Node projects may be at the root or in a directory up to two levels down (`api/`, `web/`, `tools/extract/`). Other kinds of repository say so on their card and keep working as before.

### Set it up once

The build runs in a container on an internal network, next to a second instance of the egress proxy that allows only the package hosts. Create them on the Docker host:

```
docker network create --internal -o com.docker.network.bridge.gateway_mode_ipv4=isolated tasklane-build
docker run -d --name tasklane-build-egress --network bridge --restart unless-stopped \
  --read-only --cap-drop ALL --security-opt no-new-privileges --memory 256m --pids-limit 128 \
  -e ALLOW=pypi.org,files.pythonhosted.org,deb.debian.org,security.debian.org,repo.packagist.org,packagist.org,api.github.com,codeload.github.com,github.com,registry.npmjs.org,go.dev,dl.google.com,proxy.golang.org \
  -v $PWD/docker/egress-proxy/proxy.py:/proxy.py:ro python:3.12-slim python3 /proxy.py
docker network connect tasklane-build tasklane-build-egress
```

The option gives the Docker host no address on the network. Without it the host is the network's gateway, and every service it listens on at all addresses (the tasklane console, SSH) can be reached from the build, and from the agent sandbox on `tasklane-agent` in the same way. `python3 docker/egress-proxy/check_network.py` checks a network from the inside: that nothing outside is reachable directly, that the host holds no address on it, that the proxy refuses what is not on its list (another host, a loopback address, another port, plain HTTP) and tunnels the one host that is (add `--network tasklane-build --proxy tasklane-build-egress:3128 --allowed registry.npmjs.org` for the build network). It needs a recent Docker (it was run on 29.7); on an older one the same effect takes a firewall rule on the host that drops traffic arriving from the bridge.

Then add to the daemon's environment and restart it:

```
TASKLANE_ENV_NETWORK=tasklane-build
TASKLANE_ENV_PROXY=http://tasklane-build-egress:3128
```

The sandbox image (`TASKLANE_SANDBOX_IMAGE`, or the one set in the console) must be Debian-based, because the build uses `apt`. The proxy accepts only HTTPS to the hosts above, so apt is switched to `https` mirrors. Add hosts to `ALLOW` only for what the build needs: the five after `security.debian.org` are for PHP (Packagist, and GitHub where Composer fetches the packages' archives), `registry.npmjs.org` is for Node, and the last three are for Go (`go.dev` sends the toolchain on to `dl.google.com`; `proxy.golang.org` serves the modules); leave out what no repository uses. A build proxy made before Go was supported needs the three Go hosts added: create it again with the command above.

### Turn it on for a repository

Nothing is built until a person opens **Repositories > Settings** and presses **Prepare environment** (owners only). The card shows the state: waiting, building, ready (image, size, age), failed (the reason) or not possible (the reason, for example "no tests found" or "this is a Node project"). **Check again** compares the environment with the branch pull requests go to; **Turn off** makes the developer use the shared image again.

### What happens

- The orchestrator reads the dependency files from the branch pull requests go to, never from a ticket's branch, and builds `tasklane-env/<owner>-<repo>:<hash>`. The hash covers the recipe, the base image and the files, so the same inputs reuse the same image and a build happens only when something changed. The loop looks every 20 seconds and compares a ready environment with the branch every 10 minutes; a failed build is tried again after 30 minutes, or at once with **Check again**.
- The builder container has no secret (the one exception is a Go module of another repository of the same owner: see "Go"), only the dependency files mounted read-only, all capabilities dropped but those `apt` needs, 2 GB of memory, 2 CPUs and 512 processes. It is removed afterwards, and so is its directory. A build over the time or size limit fails.
- A `requirements.txt` that names an address (`git+https://...`, `pkg @ https://...`), another file (`-r`, `-c`, `-e`) or another index (`--index-url`) cannot work behind the proxy and is refused with the line number.
- A developer run in a repository with a ready environment starts in that image and may run `python -m pytest -q` (or the test command set for the repository, which wins). The prompt says what is installed and that there is no network. The sandbox itself is unchanged: no network, read-only root, no capabilities. Triage and review never use the image.
- A change to `requirements.txt` in a ticket does not change the environment of that ticket. It takes effect after the change is merged and the environment is rebuilt.
- If the image is gone (the disk cleaner or a person removed it) the repository goes back to the queue and the run uses the shared image. If a build fails the repository keeps its last good environment or the shared image; nothing is blocked.

### PHP

A PHP repository's tests usually need a database, which the sandbox does not have, so its environment's test command is **`/opt/env/bin/php-check`**: the syntax of every PHP file (`php -l`, four at a time), then PHPStan with the repository's own `phpstan.neon` and, if its CI pins one (`PHPSTAN_VERSION: 1.12.32` in `.github/workflows/ci.yml`), that version. It is what CI says after a pull request, found before the pull request is opened, so a red CI is one round shorter. A test that needs a database or a running server (for example an end-to-end suite) still cannot run in the sandbox.

What the build does: Debian's PHP 8.2 with the extensions the packages in `composer.lock` ask for (a fixed list; an extension that is not on it makes the repository "not possible" with its name), then `composer install --no-scripts --no-plugins` from the lock file, so **nothing a package carries runs during the build**; then PHPStan from Packagist. Composer is removed again afterwards. It refuses a repository with no `composer.lock` or one that needs a PHP newer than 8.2.

The `vendor` directory lives in the image. Because the project's own code requires it by a path under its root, a developer run **copies it into the checkout** when it starts (once; 12 MB for the PHP application it was measured on) and the copy is kept out of every commit through the mirror's `info/exclude`, even in a repository that does not ignore `vendor`. The reviewer and triage do not get it.

Limits: Composer fetches the packages' archives through GitHub's API, which allows 60 requests an hour to an anonymous address, so a project with a very large dependency set can fail to build until the hour has passed (the card says why, and **Check again** retries). **Verified here** on a PHP application: the build (78 seconds, 44 MB more than the sandbox image), `php -l` over 288 files, and PHPStan level 1 with its baseline, all offline in the sandbox with the same result as CI ("No errors"), and failures reported for syntax errors. **Not verified here:** a project with `require-dev` tools that must run, a custom `vendor-dir`, or a PHP version other than 8.2.

### Node

A Node project (`package.json` and `package-lock.json` at the root or in a directory up to two levels down, such as `frontend/`, `web/` or `admin/`) gets its dependencies in the image: `npm ci --ignore-scripts` from the lock file, with the npm the sandbox image has, so **nothing a package carries runs during the build**. A lock file that takes a package from anywhere but `registry.npmjs.org` (a git or tarball address, a workspace, a `file:` link) is refused with the package's name, because the build reaches only the registry, through the proxy. pnpm and yarn projects and npm workspaces are refused with that reason for now.

The test command is `/opt/env/bin/node-check`. It runs the scripts the project defines, only those that exist and in this order: `lint`, `typecheck`, `test` (the placeholder "no test specified" is skipped), `build`; and it takes away what a build leaves behind (`dist`, `build`, `out`, `coverage`, `*.tsbuildinfo`) when it was not there before, so a check never adds files to the change. A repository with Python or PHP **and** a front end is one environment with both and the command `/opt/env/bin/env-check`, which runs the first check and then Node's, so one run shows everything that is wrong. A repository with several Node projects (a site in `web/` and an admin panel in `admin/`) gets all of them, up to four, each installed on its own with its own check (`node-check-web`, `node-check-admin`), and `env-check` runs them all. Directories that hold dependencies, build output or assets are never searched for projects: `node_modules`, `vendor`, `dist`, `build`, `out`, `target`, `public`, `static`, `assets`, `images`, `img`, `fonts`, `docs`, `doc`, `data`, `coverage` and any name that starts with a dot. If a Node part cannot be built, the rest is built as before.

`node_modules` lives in the image (`/opt/env/<directory>/node_modules`, or `/opt/env/node/node_modules` for a project at the root) and is **copied into the checkout** when a developer run starts, like a PHP `vendor` (the same `links`), and kept out of every commit. It is also what lets a preview server start in the sandbox. For a Vite front end, set **Preview: command** to start the app and **Preview: port**, and tick **Let the developer use a browser** (see "Letting the agent see what it builds"). For a repository with an API (FastAPI) and a React front end, the command that starts both is `(python -m uvicorn api.main:app --host 127.0.0.1 --port 8765 >/tmp/preview/api.log 2>&1 &); cd frontend && exec ./node_modules/.bin/vite --host 127.0.0.1 --port 3000` with port `3000` (Vite proxies `/api` to the API).

Limits: a package that needs its install script (one that downloads a binary, for example) does not work, because scripts are not run; front-end tests that need a real browser need one in the image; a large dependency set takes longer to copy at the start of each run (133 MB for the front end it was measured on). **Verified here** on a Python API with a React and Vite front end in `frontend/`: the build behind the allowlist proxy (47 seconds, 27 npm packages, `node_modules` 133 MB, an image of 605 MB), `env-check` in the sandbox with its flags and no network (22 seconds: 386 Python tests passed, lint with no errors, `tsc` clean, and a production `vite build` whose `dist` was removed afterwards, with nothing left for git to stage), and the preview: the API and the Vite dev server started by the sandbox's `tl-agent` and a screenshot of the real login page taken by Obscura (4 seconds). **Not verified here:** pnpm, yarn, npm workspaces, packages that need an install script, and a Node version other than the image's (22).

### Go

A Go repository (a `go.mod`, and a `go.sum` when it requires anything, at the root or in a directory up to two levels down, such as `api/` or `tools/extract/`) gets the Go toolchain and its modules in the image. Every module the repository has, up to six, goes into one environment.

What the build does: it downloads the official Go release from `go.dev` (which sends it on to `dl.google.com`) and checks it against a SHA-256 pinned in the code before it unpacks it, so a changed archive stops the build. The release is the oldest one this build has that is at least what the `go` and `toolchain` lines of the `go.mod` files ask for (today 1.26.11 and 1.27.4, for linux amd64 and arm64); a `go.mod` that needs more is refused with the version it needs. Then `go mod download` fetches the modules from `proxy.golang.org`, one `go.mod` and `go.sum` at a time. Go checks every download against the hashes in `go.sum`, so the checksum database is not asked (`GOSUMDB=off`) and `sum.golang.org` need not be allowed. Go never fetches a toolchain by itself (`GOTOOLCHAIN=local`), and **nothing a module carries runs during the build**: no `go generate`, no `go install`, no cgo. Last, the standard library is compiled once (`go build std`) and kept in the image, which is what makes the first check take about 20 seconds and not a minute.

The test command is **`/opt/env/bin/go-check`**: for every module `go build ./...`, `go vet ./...` and `go test ./...`, offline, as the CI of such a repository usually does. Worth knowing:

- Go's temporary files and its build cache live in `/work/.tl-go`, inside the checkout, with a `.gitignore` of its own so that they never reach a commit. The sandbox's `/tmp` and home directory cannot run programs (they are mounted `noexec`), and `go test` runs the test binaries it builds. The first run copies the compiled standard library there (170 MB); later runs reuse it.
- A package that embeds a directory that only a build makes (`//go:embed all:dist`) does not compile in a checkout that has not made it. For the length of the run such a directory gets a placeholder, as the CI of the repository does by hand, and it is removed afterwards.
- cgo is off (`CGO_ENABLED=0`): a package that needs a C compiler, and `go test -race`, do not work.
- A test that needs an environment variable that CI sets needs it in the repository's **test command** (set in Repositories > Settings), which takes variables before the command. For a Go API that refuses to start without a secret, that is `JWT_SECRET=ci-only-secret-ci-only-secret-ci-only-secret /opt/env/bin/env-check`. Use only values that are not secrets: the command is shown to the agent.
- A module of another repository of the same owner on GitHub (`github.com/acme/shared`, in a `require` or as the target of a `replace`) is **private**: see below. A module of any other owner that is not on the public proxy fails to download and the card says what Go said. A module replaced by a directory of the checkout (`replace x => ../y`) and a `go.mod` with no `go.sum` are refused with the reason before a build starts. `go.work` is not used (`GOWORK=off`): every module is built on its own.

**Private modules.** A repository whose `go.mod` requires a module that lives in another repository of the same owner on GitHub gets it too, without any setting. For each such repository (at most eight) the daemon asks the GitHub App for a token that can **read only that repository** (`contents: read`; the App must be installed on it, and a repository it cannot read fails the build with its name, tried again every 30 minutes or at once with **Check again**), writes the tokens into a file that only the builder can read, and the build gives them to `git` for the downloads and for nothing else: one header per repository address, so a token cannot reach another repository. Nothing about it is stored in the image: not the token, not the header, and not Go's clone of the repository with its history. `go.sum` still decides: a module whose hash is not the committed one is refused and no image is made. The developer's sandbox never has a token. The source of the modules is in the image, as it is in any checkout that builds the repository. Needs nothing from the build proxy (`github.com` is on its list for Composer already). `TASKLANE_ENV_PRIVATE_MODULES=off` turns it off; it is also off when the source is not GitHub. A `replace` to a directory of the checkout is still refused.

**Verified here** on a monorepo with a Go API in `api/` and two tools, an Astro site in `web/` and a React admin in `admin/`: the build through the daemon's own code, behind the allowlist proxy (128 seconds; an image of 740 MB as Docker counts it: the toolchain 270 MB, the compiled standard library 170 MB, 9 MB of modules, and 286 and 138 MB of `node_modules`); the toolchain's checksum matched the one go.dev publishes; `env-check` in the sandbox with its flags and no network (69 seconds: the API's tests, `go vet`, the admin's 24 tests and build, the site's tests, `astro check`, the build, the link and SEO checks) and `git status` clean afterwards; `go-check` alone took 22 seconds the first time in a checkout and 4 seconds the second. Private modules were verified with real Docker through the same code, behind an allowlist proxy, against a stand-in for `github.com` that answers only to the token's header (the build 85 seconds, the header seen on every request, the image with the module and with no clone, token or header, `go-check` offline in 6 seconds, a wrong hash in `go.sum` refused with no image). **Not verified here:** a real private repository on GitHub (the repository it was tried on does not require another one), cgo, `go.work`, and the arm64 toolchain (its checksum is pinned from go.dev but never run).

### Disk and trust

Each environment is about 50 MB more than the sandbox image for a small project. They are tagged by repository, so the cleaner's rule (newest five tags of an image repository, never an image a container uses) applies to them.

Installing dependencies runs code from the package ecosystem during the build (an `sdist` can run a build script). The builder has no secret (but for the read-only token of a private Go module, see "Go") and can reach only the package hosts, which is the same trust a repository already gives its own CI. That is why it is off until a person turns it on for a repository.

**Verified here:** the build, the network limits (direct connections fail, the proxy allows `pypi.org` and refuses `example.com` and `github.com`) and a full test run of a real repository in the image with the sandbox's flags. **Not verified here:** Debian versions other than bookworm, repositories whose dependencies need system libraries, and Rust.

