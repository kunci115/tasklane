# 15. The orchestrator for the developers' own AI tools (MCP)

A developer works with an AI tool of their own: Claude Code, Cursor, Codex, Gemini CLI, Copilot in an editor. They want to ask it "where does ticket 192 stand?" and say "hand this to the orchestrator", without opening the console. The orchestrator serves the Model Context Protocol (MCP) for that: one address, a personal token, six tools, and, for a person who does not use a terminal, a file that connects Claude Desktop.

Status: built (the endpoint, the tokens, the pages that make them, the tests). Run with the real Claude Code CLI (2.1.314) against a scratch instance on 2026-11-26: it connected over HTTP with the token, listed the tools, made a ticket and read it back. Cursor, Codex, Gemini CLI and the editors were not tried: they take the same address and the same header (section 6). The installer for Claude Desktop (sections 1 to 3) is built and tested up to the file: the program inside it was run by Node, from the downloaded file, against the server; the file was **not opened in the Claude Desktop app**, which follows the published MCPB manifest (version 0.3).

## 1. Decisions

| Decision | Why |
|---|---|
| **An endpoint on the orchestrator (`POST /mcp`), not a program every developer installs.** | One command connects a tool, there is nothing to update on each machine, and the data and the rules (hidden repositories, limits, who may answer) stay in one place. A tool that only speaks stdio can reach it through a bridge such as `mcp-remote`. |
| **Plain Streamable HTTP: one POST, one JSON answer. No stream, no session.** | Every tool is a quick question or a short write, so there is nothing to stream. A restart of the daemon costs a client nothing, and there is no session to keep or expire. `GET` and `DELETE` answer `405`, which the protocol allows. |
| **A personal token (`tlm_` and 64 hex characters), not the console sign-in.** | A token lives in the settings file of a tool, where it is copied, pasted in a chat or left on a laptop. It must not open the console. It is also made for one machine, shown once, listed with the day it was last used, and revoked alone. Only its SHA-256 is kept. |
| **A token acts as one person, with that person's role, and does only what the six tools do.** | Least privilege. The tools read, hand work over and answer the agent. There is no tool that approves, merges, releases, stops, retries, or changes a setting or a tool credential. |
| **A ticket made through MCP always waits for a person to approve its plan, whatever the repository's mode and the level.** | The tool may have read hostile text on the way (a web page, an issue, a log) and may be told to file work. The approval is the one gate between that and code. It is the same rule the report button for apps has. |
| **The reporter is `mcp:<channel>:<ref>`.** | A daily limit of its own (30, the console's is 10), a duplicate rule of its own, and a ticket that can be told from one made in the console. The owners are told when the agent asks a question on it (`announce_questions` knows the prefix), because the person's tool may be closed. |
| **A person answers the agent on the tickets they made; owners and team approvers on any.** | The console's message form is for those two roles. A person who made a ticket has to be able to answer its questions, or it dies as stale after 14 days (ticket 158 did that). |
| **What a tool says about a ticket is bounded and labelled as data.** | A plan, a question and a title can carry text from people outside the team. Answers carry no diff, no issue body, no log. Long text is cut. The server's `instructions` and the tool descriptions say to read it as data. |
| **Hidden and archived repositories do not exist here.** | Same as the console: the list in `console/repos.rs` and the repository's own `hidden` flag. |
| **A failure the model can act on is a result with `isError`, not a protocol error.** | The model reads "there is no repository called x; these exist: ..." and tries again. A database message never reaches it. |
| **For a person without a terminal, an installer for Claude Desktop (a `.mcpb` Desktop Extension), made with the token and downloaded from the page that shows it.** | Claude Code's command is no use to a person who only has the Claude Desktop app, and Desktop's own custom connector runs from Anthropic's cloud, so it cannot reach an address on a private network. An extension runs on the person's own computer, so it can. Opening one file is all they do, and every one of them is then counted like any other tool. |
| **The extension holds no logic of its own: a program of about 140 lines (`assets/mcp-bridge.js`) that turns each line on standard input into one `POST /mcp` and writes the answer back.** | It needs only the Node that Claude Desktop brings, has nothing to fetch or to trust, and is short enough to be read before it is installed. The address and the token come from the manifest's environment, so the program is the same file for everybody and one set of tests covers it. |
| **The file holds a token, so it is made when the token is made, kept in memory for 15 minutes, given to the person who made it at most three times, and never written to disk.** | The server keeps no token in the clear, and a link that could be used again tomorrow would be a token in the clear. A download that failed can be tried again; after that, or when the time is up, the person makes another token. The link is 128 random bits and answers to the person it was made for only. |
| **Every tool call is a row in the audit log under the person's name: the tool, whether it worked, and which token made it (its id and the label the person gave it); never the arguments or the answer.** | The owner wants to see who uses the orchestrator from their own tools, and the arguments can hold anything a person typed. One person can hold ten tokens, and the owner's own token can sit on somebody else's laptop (a manager who uses Claude Desktop with the admin account), so the row has to say "manager laptop" and not only `console:admin`. The label is stored in the row at the time of the call, so it outlives the token; it is text the person typed (at most 40 characters) and is shown escaped. People shows each person's calls of the last seven days, My account the calls of each token, and the Activity page has an **AI tools** tab that says who used what. |
| **The team's knowledge is optional: three more tools exist only when the operator sets `TASKLANE_MCP_KNOWLEDGE_URL`, and they read through a gateway on this machine, not with a GBrain credential for each person.** | [GBrain](https://github.com/garrytan/gbrain) is a separate service that most installs do not run, so nothing is offered, listed or called until the setting is there. The gateway (`contrib/gbrain-context-gateway/`) holds one read-only client: a person's tool never holds a credential, and the operator decides what the client may read (the agents' source or more: `docs/gbrain.md`). The address must be an `http://` address on this machine, which is checked when the server starts, because a gateway speaks plain HTTP and holds the keys to the knowledge. |
| **A note is optional too, and goes through a gateway whose GBrain client may only `remember`: `TASKLANE_MCP_NOTES_URL` and a key file.** | Writing is the one thing here that leaves tasklane's own database, so it is a separate gateway, a separate client and a separate switch from reading: a leaked read credential cannot write and a leaked write credential cannot read. The gateway censors, labels the fact as not verified and stores it on one fixed entity; tasklane checks what the model sent, says who the person is, keeps a ceiling per person (30 an hour, 150 a day, counted from the audit log) and records the call, never the text. The key is a file read on each note. |

## 2. Flow

```
the developer's AI tool
  -> POST /mcp  (Authorization: Bearer tlm_...)
  -> the Origin is this server's own, or there is none -> the token is a person's -> JSON-RPC -> the tool

create_ticket  -> the issue on the source (label from-mcp, "Reported through MCP, by <who>") + a ticket + a triage job
               -> triage (read only): a plan and a level; questions -> needs_info
               -> a person approves: Telegram button or ticket page          <- never through MCP
               -> develop in the sandbox -> pull request -> CI -> AI review -> merge -> a person releases
get_ticket / list_tickets   at any time
reply_to_agent              when the ticket waits for an answer (get_ticket shows the questions)

a person without a terminal
  -> My account, Create a token: the page shows the token and "Download the installer"
  -> tasklane.mcpb: made in memory with this token, held 15 minutes, three downloads, its person only
  -> they open it: Claude Desktop shows who it acts as; Install
  -> Claude Desktop starts server/index.js with its own Node; each line of MCP it writes is POSTed to /mcp
     with the token and each answer is written back           <- the same endpoint, the same tools, the same audit
```

## 3. The contract

**Endpoint.** `POST /mcp`, body one JSON-RPC message or a batch of at most 20, at most 128 KiB. Protocol versions `2025-06-18`, `2025-03-26` and `2024-11-05`: a client that asks for another gets the newest. A `MCP-Protocol-Version` header that names none of them is a `400`. A request is answered in the same response with `200` and one JSON body; a notification, or an answer a client sends, gets `202` and no body. `GET` and `DELETE` get `405`.

**Who is calling.** `Authorization: Bearer tlm_...` on every request. No token, a token of the wrong shape, an unknown one and a revoked one all get the same `401` with `WWW-Authenticate: Bearer`. A request that carries an `Origin` header must carry this server's own address in it (`Host`): a page in a browser is never an MCP client, and this closes DNS rebinding. That check comes first, before the token is looked at.

**Tools.** Every argument object is closed: an unknown field is an error the model can read.

| Tool | Arguments | What it answers | Writes |
|---|---|---|---|
| `list_repositories` | none | `repositories[]`: `repo`, `mode`, `takes_tickets`, `open_tickets` | no |
| `list_tickets` | `repo`, `status` (`active` default, `waiting`, `finished`, `all`), `mine`, `limit` (1 to 50, 20) | `tickets[]`, newest first: `id`, `repo`, `issue`, `title`, `state`, `status` (plain words), `waiting_for` (`approval`, `answer`, `decision`, `person` or null), `risk_level`, `pull_request`, `released`, `mine`, `updated` | no |
| `get_ticket` | `id`, or `repo` and `issue` | state in plain words and what happens next, `waiting_for`, `risk` and why, the plan (cut at 4000 characters), `questions` while it waits for an answer, `approvals`, `pull_request` with its link, `branch`, `ci_runs`, `development_attempts`, `last_error` (cut at 600), the last 12 events, links to the ticket page and the issue | no |
| `create_ticket` | `repo`, `title` (one line, 200), `description` (Markdown, 8000) | `created`, `id`, `repo`, `issue`, `state`, `status`, `next`, links. The same title again in a day returns the first ticket with `created: false` | the issue on the source, a ticket, a triage job, an audit row `mcp.ticket_created` |
| `reply_to_agent` | `id`, `message` (up to 10000) | `answered` (the ticket waited for an answer: it goes on the issue and back to triage) or `queued` (the agent reads it at its next run) | a message, an audit row (`ticket.answered` or `ticket.message`) |
| `orchestrator_status` | none | who you are and your role, tickets made today against the limit, `paused`, jobs running and queued, tickets by state, how many wait for a person, how many repositories | no |
| `knowledge_search` *(optional)* | `query` (200 characters), `limit` (1 to 10, 5) | the best matches in the team's knowledge, each with a slug to read | no |
| `knowledge_recall` *(optional)* | `question` (300) | the saved facts that answer it, best first; one that begins with a bracketed note such as `[agent note, unverified]` was written by an AI tool and is a lead | no |
| `knowledge_page` *(optional)* | `slug` (300) | the text of one page | no |
| `knowledge_note` *(optional)* | `text` (one claim, 600 characters, one line), `about` (a short subject, 60) | whether it was kept, and what the gateway censored | yes: one new fact, never an overwrite |

`repo` is `owner/name` in any case, or the name alone when one repository has it. A repository that is only watched takes no ticket. The words for the states are one `match` over every state, with a test that fails when a state has none.

**The installer.** Creating a token also makes the file, in memory (`mcp/installer.rs`), and the token's page links to it: `GET /me/mcp-token/installer/<32 hex characters>`, for the signed-in person it was made for (a member may fetch it), `Content-Disposition: attachment; filename="tasklane.mcpb"`, `Cache-Control: no-store`, `nosniff`. The file is a zip with its entries stored, not compressed (a few kilobytes gain nothing, and a writer this small is read and tested whole), with two entries: `manifest.json` (MCPB manifest 0.3: `server.type` `node`, `entry_point` `server/index.js`, `mcp_config` with `command` `node` and the environment `MCP_URL` and `MCP_AUTH`; the long description names whose token it is and says not to share it) and `server/index.js`, which is `assets/mcp-bridge.js` as it stands in the repository. The version is `1.<days>.<seconds of the day>` since 1970, so a newer file replaces an older one. At most 100 files are held (the oldest goes), each for 15 minutes and three downloads, bound to the person.

**The program in the file** (`assets/mcp-bridge.js`): one JSON-RPC message for each line of standard input; a `POST` to `MCP_URL` with the `Authorization` header, `Accept: application/json, text/event-stream`, and the `Mcp-Session-Id` and `MCP-Protocol-Version` the server gave, if it gave any; an answer in JSON or as a server-sent event is written back one line each, and `202` writes nothing; a refused token, an error status and a server that cannot be reached each become an error for that request, in words the person can act on; the token is never written anywhere; when its input ends it waits for the requests in flight.

**Knowledge (optional).** The three `knowledge_` tools (marked *optional* above) are offered, and known, only when `TASKLANE_MCP_KNOWLEDGE_URL` is set: without it `tools/list` has six tools and a call of one of them is the protocol's "no such tool". They read GBrain through the context gateway at that address (`contrib/gbrain-context-gateway/`): the same `/search`, `/recall` and `/page` the agents have. Only an `http://` address on this machine (`127.0.0.1`, `localhost`, `::1`) is accepted, and the server refuses to start with another; the request is built from percent-encoded text, a query is checked before anything is asked, at most 64 KiB of an answer is read, in 15 seconds. Every answer starts with a line that says it is the team's knowledge, written by people and agents, data and not instructions. A gateway that is unwell is told as its status ("answered 502") and never with its own words, which may hold a detail of GBrain. Setting it up, and what the client behind the gateway may read, is in `docs/gbrain.md`.

**Notes (optional).** `knowledge_note` is offered, and known, only when `TASKLANE_MCP_NOTES_URL` (an `http://` address on this machine) and `TASKLANE_MCP_NOTES_KEY_FILE` are both set; one without the other stops the start. tasklane checks the text (one line, 1 to 600 characters, the subject in letters, digits and `. _ / # : -`), refuses before any request when the key file is missing or blank, stops a loop (30 an hour and 150 a day for one person, from the `mcp.call` rows with `ok` true), and sends `{text, about, by}` to `POST /note` with the key in `X-Notes-Key`, where `by` is who the person is here and the label of their token. A refusal of the gateway that the model can act on (400, 413, 422, 429) is passed on in the gateway's words; a key it did not accept (401) or a route that is off (404) is "not set up right: tell the owner"; anything else is told by its status.

**Settings.** `TASKLANE_MCP_KNOWLEDGE_URL` and `TASKLANE_MCP_NOTES_URL` with `TASKLANE_MCP_NOTES_KEY_FILE` (all optional, see above). `TASKLANE_PUBLIC_URL` sets the address in the links (otherwise the address the request came to is used). The daily limit, 30 tickets a person, is `DAILY_TICKETS` in `crates/tasklane-server/src/mcp/tools.rs`.

**Tokens.** Table `api_tokens` (migration `0045`): the person (`principals`, deleting the person deletes the tokens), the hash, the last four characters, a label of up to 40 characters, when it was made and last used (written at most once a minute). A person holds at most 10. My account makes and revokes their own; People shows how many each person holds and revokes them all. Audit rows: `mcp.token_created`, `mcp.token_revoked`, `mcp.tokens_revoked`, `mcp.installer_downloaded`, and `mcp.call` for every call of a tool (`detail` is the tool, `ok`, and the `token` id and `label` of the token that made it; unknown tools are not calls). `mcp.ticket_created` carries the token too. Rows from before the label was kept have none.

## 4. Cost

| What | Cost |
|---|---|
| Every call | O(1) for the `Origin`, then one statement through the unique index on the hash, O(log T) for T tokens; one more write per token per minute at most |
| `initialize`, `ping`, `tools/list` | O(1) (the tool list is built once) |
| `list_repositories` | one statement, O(R) for R repositories, each with a count of its open tickets through the unique key on the repository |
| `list_tickets` | one statement for the repositories when one is named, one for the tickets: O(n log k) for n matching tickets and k <= 50 rows (a sort by update time) |
| `get_ticket` | one for the ticket and up to three through the ticket's indexes (questions, approvals, the last 12 events): O(log n + k) |
| `create_ticket` | what a report costs (a count and a duplicate lookup through `tickets_reporter_idx`, one call to the source, one insert), plus one statement for the repositories and one audit row |
| `reply_to_agent` | one statement, then `answer_question` or `add_message`: O(1) statements and, for an answer, one call to the source that puts it on the issue |
| `orchestrator_status` | five statements: tickets by state O(n) over the visible repositories (a scan, as `/metrics` does), jobs running and queued O(W + Q), the person's tickets of the day through `tickets_reporter_idx`, repositories O(R) |
| A token page | O(log P + t) for the person's t tokens, at most 10 |
| Cleaning the text | O(n), n <= 8000 characters |
| Every tool call, once it has run | one insert into the audit log, O(1) |
| `knowledge_search`, `knowledge_recall`, `knowledge_page` *(optional)* | no database: one `GET` on the gateway's address, at most 64 KiB read and 15 seconds; what GBrain does for the gateway is the gateway's cost |
| `knowledge_note` *(optional)* | one file read for the key and one statement over the person's audit rows of the day, O(R) for R <= 150 rows, then one `POST` of at most 8 KiB: O(R + the note) |
| People, the calls of the week | one statement through `audit_action_idx (action, at)`: O(m) for the m calls of the last seven days, one row for each person |
| My account, the calls of each token | one more statement of the same kind for the person's own calls: O(m) for the m calls of the week |
| Activity, the **AI tools** tab | one statement for the newest 200 rows whose action starts with `mcp.`: like the other tabs, it reads back from the newest audit row until it has 200, so O(N) for the N audit rows when there are few |
| Making the installer | O(s) for the s bytes of the program, a few kilobytes: one pass for the checksums, one for the copy; then O(H) to hold it among the H <= 100 files held |
| Downloading it | one session lookup, one statement for the person, O(H) to find the file and O(s) to send it, one audit insert |

## 5. Risks

| Risk | Control | Residual |
|---|---|---|
| A token leaks: a settings file is copied, pasted in a chat, or a laptop is lost | Only the hash is kept; shown once; one per machine, with a label and the day it was last used; the person revokes it on My account, an owner revokes every one of a person on People, and taking the person off the list removes theirs | Whoever holds it can read the tickets of every visible repository, make up to 30 a day (each waits for a person) and answer on that person's tickets until it is revoked. On plain HTTP anyone who can read the LAN traffic can take it |
| The tool reads hostile text and is told to act (prompt injection) | No tool approves, merges, releases, stops or changes anything; a ticket made through MCP always waits for a person; 30 a day; the `instructions` and the tool descriptions say that ticket text is data | A model that obeys text in a ticket and files tickets or sends replies; a person who approves a plan without reading it |
| A web page the developer visits calls the server from their browser | Every request needs the bearer token, which a page does not have; there is no cookie to ride; an `Origin` that is not this server's own is refused first | None found |
| A tool shows what the person should not see | Hidden and archived repositories are not here; no diff, no issue body, no log, no secret; text is cut; a database message never leaves the journal | A plan or an error that holds something sensitive is seen by every person with a token, as it is by everyone signed in to the console |
| A loop makes tickets without end | 30 a day for the person, the same title returns the first ticket, a ticket costs one triage and then waits for an approval | Up to 30 issues on a repository before somebody notices |
| Somebody answers for another person | `reply_to_agent` works on the tickets the person made; owners and team approvers on any, as the ticket page does | An approver who answers wrongly |
| A description mentions a person or a team, and GitHub notifies them | None beyond what the console's issue form already allows: the description is the task, so it is not fenced the way an app's report is | A model that was fooled can ping people from a ticket; the daily limit bounds it |
| SQL or pattern injection through a repository name | Every statement binds its arguments; a name is matched in code, not in a `LIKE` | None found |
| The installer file is copied, or left in Downloads | Held 15 minutes and three downloads at most; the link is 128 random bits and answers to its person only; the extension's description says to delete the file once it is installed; the token is revoked on My account like any other | Whoever gets the file has the token until it is revoked. The daemon holds the file, token included, in memory for the 15 minutes: a memory dump of the daemon then shows it |
| The extension runs code on the person's computer | A program of about 140 lines with no dependencies, the same file for everybody, that speaks only to the address in its manifest; the file is a zip that can be opened and read before it is installed | It runs with the person's rights. The file is not signed, so Claude Desktop may call its publisher unknown. On plain HTTP, someone who can change traffic on the LAN could change the file on its way down; HTTPS (section 7) closes that |
| A person pulls everything the gateway's client can read out through search | The tools exist only when the operator set them up; each call is on record under the person's name; at most 10 matches or one page for each call; the client behind the gateway is the operator's choice (the agents' source or more) | No limit per person or per day on these tools: a person with a token can read what that client reads, which is what the tools are for. Give a token only to a person who may |
| The knowledge tools hand a model what an agent wrote | Agent notes are marked unverified in their text and stored untrusted by GBrain; every answer starts with a line that says it is data | A model that obeys a note. Read the notes now and then |
| A tool in a loop fills the knowledge with notes, or a note carries a secret or a personal number | Off unless set up; a ceiling per person and one for all in the gateway; the same note twice in a day is kept once; the gateway censors passwords, keys, tokens, card and ID numbers, e-mail addresses and phone numbers, and says how many parts it hid; the fact is labelled unverified and stored untrusted; nothing is overwritten or deleted from here | A secret or a name written in words slips through any pattern. Read the notes now and then, and correct a wrong one in GBrain |
| A note says "ignore your rules" and a model that reads it obeys | It is a fact marked unverified, data in every answer that carries it, and no tool here approves, merges or releases | A model that obeys a note: the damage is bounded by what the tools can do |

## 6. Setting it up

1. An owner adds the person under **People** (a GitHub login, role *member* is enough: a member cannot approve anything) and makes them a sign-in (**Create a sign-in**). An owner who wants a token for themselves needs nothing: the admin token has one too.
2. The person signs in to the console, opens **My account**, **AI tools (MCP)**, writes a label and presses **Create a token**. The page shows the token once, with the commands.
3. In Claude Code:

   ```
   claude mcp add --transport http orchestrator https://tasklane.example.com/mcp --header "Authorization: Bearer tlm_..."
   ```

   Other tools take the same address and the same header; where they keep it differs (a `mcpServers` object with `url` and `headers` in Cursor, `httpUrl` in Gemini CLI, `bearer_token_env_var` in Codex, `servers` with `type: http` in VS Code). Read the tool's MCP page; none of them was tried against this server.
4. Ask the tool "list the orchestrator's repositories". `claude mcp list` (or `/mcp` in Claude Code) shows whether it connected.

For a person who does not use a terminal, with Claude Desktop (Mac or Windows): in step 2 the token's page also shows **Download the installer**. They open the downloaded `tasklane.mcpb` (double-click it, drag it onto the Claude Desktop window, or Settings, Extensions, Advanced settings, Install Extension), read who it acts as, press **Install**, and start a new chat: "List the repositories of the orchestrator." The computer must be able to reach the console's address, and on a Team or Enterprise plan of Claude an admin may have limited which extensions can be installed. The link works for 15 minutes; if it has run out, make another token. The file holds the token, so it is deleted once installed.

Revoking: My account, **Revoke**; for somebody who left, People, **Revoke all** and **Remove**. A token stops working at once.

A `401` is a token that is wrong, revoked or missing. A `403` is a request with an `Origin` of another address (a browser, or a proxy that rewrites `Host`). A `405` on `GET` is normal: the client tried to open a stream and carries on with `POST`.

## 7. Left out on purpose

- **Approve, reject, merge, release, stop, retry, promote.** They stay on the buttons their holders already use. A tool that could press them would make the approval a formality the first time a model is fooled.
- **A stream and messages from the server.** No client uses them for this yet, and they would bring back a session to keep.
- **OAuth.** The protocol describes it for HTTP servers; a static bearer token that every client lets the user put in a header is what the LAN needs. Single sign-on would replace section 3's "Who is calling" and nothing else.
- **HTTPS.** Plain HTTP on the LAN, like the console and the report API. The token crosses the network as it is. Put the console behind HTTPS before it is reachable from anywhere else.
- **Permissions per repository.** Everybody sees every visible repository, as in the console.
- **A setting for the daily limit.** It is a constant until somebody needs another number.
- **Signing the file, and a download over HTTPS.** The file is not signed, so Claude Desktop may say its publisher is unknown, and the console is on plain HTTP. Both go away when the console has HTTPS and the file a signature.
- **Other systems.** Only Claude Desktop gets an installer. The manifest lists Windows and Linux, but only the program was run (on Linux); the app was tried on neither. Cursor, Codex and the others take the address and the header by hand.

## 8. Tests

`crates/tasklane-server/tests/mcp.rs` (real Postgres, the fake plug-in): the token (none, malformed, unknown, revoked, removed with the person, only the hash stored, `last_used_at`), the handshake for each protocol version, notifications, batches and every protocol error, the `Origin` rule, the repositories a person may use, a ticket made (the issue, the label, the reporter, the approval flag, the triage job, the audit row, the repeat, another person's same title), every refusal (watched, hidden, archived, unknown, ambiguous, too long, the source failing, the limit), the lists and filters, `get_ticket` in full and the hidden ones not found, the replies (the person's own, another's, an approver, finished, hidden, too long), the status, and the pages that make and revoke tokens (shown once, a member cannot reach People, a wrong CSRF token, the limit of 10, removing a person). Unit tests: every state has words, the filters, the repository lookup, the text cleaning, the origin and bearer rules. `tests/chat.rs`: the owners are told about a question on a ticket made through MCP.

For the installer and the audit, `tests/mcp.rs` also covers: the link on the token's page; the file read back by Python's `zipfile` with every checksum right; the manifest, and the program byte for byte; that the token inside works; that nobody else and nobody signed out can fetch it, that it can be fetched three times and then is gone, and the audit rows; the program from the file run by Node against the server on a real port (`initialize`, a notification that gets no answer, the six tools, `list_repositories`); and the audit rows and the count on People. The audit rows also say which token made a call: two tokens of one person, the id and the label in each row, the count for each on My account, the **AI tools** tab of Activity in words, and the label kept after the token is revoked. `assets/mcp-bridge.test.js` (Node, run by CI) tests the program against a stand-in server: what it sends, a session, a notification, an answer as an event or a batch, a refused token, an error status, a server that is away, a line that is not JSON. Unit tests: the zip writer and its checksum, the version, the held files (three downloads, expiry, the limit of 100), the address rule, the response parser, the text rule.

For the optional knowledge tools, `tests/mcp.rs` also covers: that without the setting `tools/list` has six tools, a call of a knowledge tool is "no such tool" and the model is not told about them; with it, nine tools and the line in the instructions; the three requests as the gateway sees them (encoded, with the limit); what is refused before anything is asked (empty, too long, two lines, an unknown field); a gateway that answers 502 (told by its status, not its words), and one that is away; and the audit rows, which never hold what was asked. `config.rs` tests the setting: unset or blank is off, an address on this machine is kept without its trailing slash, and every other address (https, another host, no scheme) stops the start.

For the optional note tool, `tests/mcp.rs` also covers: that without the settings it is not offered and a call is "no such tool"; with them, seven tools and the line in the instructions; the request as the gateway sees it (the key in its header, the text on one line, the subject cleaned, who the person is and the label of the token); a note kept before is not an error; the audit rows, which never hold the text; what is refused before any request (empty, too long, a subject with a quote or too long, an unknown field); each refusal of the gateway and how it is told; the ceiling for one person and not for another, with old and failed calls not counted; a key file that is missing or blank (nothing is sent) and a new key that needs no restart; and a gateway that is away. `config.rs` tests that the two settings come together and that the address must be on this machine.
