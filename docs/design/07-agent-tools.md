# Agent access to other services

Status: **built in two steps**: reference documents (the daemon hands the text over once) and read-only tools (the agent asks while it works, through a broker). Servers that speak MCP themselves, writing tools and database drivers are still not supported.

## Built: reference documents

The owner lists documents on the Knowledge page (an internal wiki page, an API description, a runbook), for every repository or one. The daemon fetches each through the engine plug-in (the only part with network access): http(s) only, no redirects, text-like content only, a size limit, a lifetime (default 10 minutes) after which it is fetched again, and the last good text is used if the address fails. A credential goes in a header and is kept as a file `ref_<id>` in the secrets directory; the agent never sees it, and the fetcher removes it from anything it returns. The text reaches triage, development and review as a `<reference>` block that the system rules call data. Nothing the agent does can change the list. It needs no network for the agent and no new egress rule.

Limits: up to 8 documents (300 000 characters) per run; the agent reads them as background and cannot query a service. What a document says is untrusted: point only at pages your own people write.

## Built: read-only tools through a broker

On the Knowledge page an owner grants a tool: a name, a base address, an optional credential header, the agents allowed to use it (triage and reviewer by default, the developer only if ticked), a repository or all, and a call limit. For each run the engine plug-in (on the host) starts a broker listening on a Unix socket in a private directory and writes an MCP configuration that points the agent's CLI at `tl_mcp_shim.js`, a small MCP server that runs next to the agent (in the sandbox, the script and the socket directory are mounted read-only; no network is added) and forwards each call to the broker. The broker checks the per-run token, then does a GET below the base address with the credential, and returns text. The shim has no credential and no network. The per-run token sits in a file in the broker's private directory (never on a command line); the directory and socket are private to the daemon's user when the sandbox runs as that user (the normal case), and otherwise can be entered but not listed. Use is counted per tool and shown on the page.

What the agent can do: call the tools granted for this run, with a `path`; nothing else. The rules in the list above hold: only the owner writes grants; per repository and role; read only; no secret in the agent; counted; answers are data.

Unsupported: tools that write, drivers (a database is reached through an HTTP service that you put in front of it), MCP servers started by the repository, and anything that needs a network inside the sandbox.

## Built: kinds of proof, and paths an agent may read

A tool belongs to a repository or to all of them, and **a tool with a credential belongs to exactly one repository**: that is how each repository has its own "`.env`". The credential is entered in the console, kept in a file on the host (mode 600, never in the database, never shown again, never sent to the agent) and handed only to the engine's broker, which proves itself to the system on the agent's behalf. A tool has a **kind**:

| Kind | The broker sends | Secrets |
|---|---|---|
| `header` (the first kind) | one fixed header | the header value |
| `basic` | `Authorization: Basic` | user and password |
| `accurate` | Accurate Online's API token, a timestamp and its HMAC-SHA256 signature with the application's signature secret, on every request | the API token and the signature secret |

Rules the broker keeps for every kind: secrets are removed from anything returned; a user, password or token is never sent over plain http (only to a loopback address, for tests); no redirect is followed; only text is returned; a call limit and a byte limit hold per run.

Any tool may carry **allowed paths** (patterns, `*` is one path segment). The agent's path must match one of them, or nothing is read.

**Accurate is read-only by construction.** The broker accepts only `/<module>/list.do` and `/<module>/detail.do`. Nothing that saves, changes or deletes can be requested, whatever the allowed paths or the token's own rights say; the console also offers only the modules an owner lists (a default list of finance modules), and the page size is capped (50 unless lowered). Calls to one token are paced across every run on the host (4 a second; Accurate allows 8 per token), and a busy answer (429) is waited out a few times. The timestamp is Jakarta time in the format Accurate's API expects. When an Accurate tool is added with no address, the console asks Accurate which Data Usaha the token belongs to (`api-token.do`), which also proves the token and the secret before anything is stored.

Why a broker and not the repository's `.env` in the sandbox: the sandbox has no secret and no network, so the agent cannot be made to leak what it cannot read, and the same grant works for any system without opening a route. A standalone MCP server holding a `.env` would have to run outside the sandbox and be reached through this same broker; typed tools (`get_other_payment(number)`) and third-party MCP servers can be added behind it later, as new kinds.

**Residual risk, said plainly.** Whatever is read becomes part of what the model sees and can appear in a pull request or a comment. The controls are the ones above (a token that may only view, a clone of the database first, a module list, a page cap, a call limit per run) and a person's review. A token made for a user with write rights is still refused writes by the broker, but it is the wrong token to give.

## Original proposal (kept for the reasoning)

Status of what follows: superseded by the broker above. Today the Claude engine runs with `--strict-mcp-config` and no MCP configuration, a fixed tool list (Read, Grep, Glob; for the developer Edit, Write and a few git commands plus the repository's test command) and an egress proxy that allows only the model API. That is deliberate: an agent that reads untrusted ticket text must not be able to reach anything else.

## The need

Teams want an agent that can look at their other systems while it works: a database schema, an internal API's documentation, a monitoring page, a design system. Each of those is a tool the agent would call.

## Rules any design must keep

1. **Only the owner grants a tool**, in the console, per repository. A ticket, a comment, a pull request or `.tasklane.yml` in the repository can never add or widen one (the file may only tighten, as today).
2. **Read only first.** A server is offered to the triage and reviewer roles and to the developer only when the owner marks it so; no tool that writes outside the working directory in the first version.
3. **Least reach.** Each grant names the server, the tools of it that are allowed, and the network hosts it needs. The egress proxy adds exactly those hosts for that repository and no others.
4. **No secrets in the agent.** The credential for a server stays in the daemon (the same rule as for git): the agent talks to a local proxy that adds it. A server that needs the secret inside the agent process is not supported.
5. **Everything is audited**: which grant a run used and how many calls it made.
6. **Untrusted output is data.** What a tool returns is wrapped in a block the system rules call data, like ticket text.

## Shape

- Table `agent_tools (service_id, name, kind, config jsonb, allowed_tools text[], hosts text[], roles text[])`, written only by console handlers behind the admin session and CSRF check.
- The engine receives the repository's grants in `profile.tools`, writes an MCP config file into the run's private directory, and passes `--mcp-config` with `--strict-mcp-config`; `--allowedTools` lists only the granted tool names.
- A Repositories card section "Tools the agents may use" with an add form, a test button (lists the server's tools) and the audit count.

## Open questions

- Which MCP servers to support first (stdio servers started inside the sandbox, or HTTP servers behind the daemon's proxy). Starting a stdio server inside the sandbox puts its code next to the agent; the proxy route is safer and is the proposal.
- How to show a server's tool descriptions to the owner without trusting them (a malicious server can describe a tool misleadingly).
- A per-run call budget.

Do not implement this before the threat model in `04-threat-model.md` has a section for it and the egress proxy supports per-repository host lists.
