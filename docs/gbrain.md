# GBrain with tasklane (optional)

[GBrain](https://github.com/garrytan/gbrain) is a separate memory service: pages, facts and search over Postgres, reached by MCP. tasklane does **not** need it, and a fresh install never calls it. This page is for a team that already runs GBrain, or wants to, and would like its agents to look things up there. **You set GBrain up yourself**; this page says how to connect it to tasklane, what the connection can and cannot do, and what happens when it is down. If you do not set it up, nothing changes: that is the default.

## Short answers

| Question | Answer |
|---|---|
| Is GBrain required? | **No.** tasklane has no GBrain setting that must be set and calls nothing of it until you run the gateway below and register a tool for it. |
| What does tasklane keep in its own Postgres? | The queue, tickets, approvals, audit log, notes, documents and tools. None of it moves to GBrain. |
| If GBrain is down, does work stop? | **No.** Tickets, approvals, CI, review and merge go on. Only a lookup of GBrain context fails, and only that call. |
| Does GBrain decide anything? | **No.** Risk levels, approvals and merges come from fixed rules and people, never from what a GBrain page says. |
| Can an agent write to GBrain? | **Only a short note, and only if you switch it on.** The gateway has one write route for one short, censored note an agent may leave (*Letting agents leave a note*); everything else is read-only. |

## The ways GBrain can be used around tasklane

1. **Your own sessions** use GBrain as long-term memory (decisions, how things work, what went wrong). That is outside tasklane: it is how a person or a coding session remembers.
2. **Context for agents, optional.** Some knowledge does not belong in a repository: a decision and its reason, vocabulary, the habits of one team. You can let the agents of one repository look it up while they work. This is the part this page sets up.
3. **Nothing else.** tasklane never stores its state, audit or approvals in GBrain.

## What you need

- A GBrain you run, with its HTTP endpoint reachable from the machine that runs tasklane (the gateway asks for `GBRAIN_LOCAL_URL`, `http://127.0.0.1:3131` by default), and the `gbrain` command to create clients. The commands below are the ones used with GBrain 0.60; if your version differs, GBrain's own documentation wins.
- Python 3: the gateway is one file that uses only its standard library.
- **The gateway and tasklane on the same machine.** The gateway listens on `127.0.0.1` only, and tasklane's broker sends a credential header over plain HTTP only to a loopback address. So run tasklane as a service on the host, as the examples do. If tasklane runs in Docker, the gateway has to be reachable at `127.0.0.1` from inside it (with Docker Compose one way is to run the gateway as another service with `network_mode: "service:tasklane"`, and the same for `worker` when you use the split file); that route has **not** been tried here.

## Letting agents read GBrain (optional)

The agents run in a Docker sandbox that can reach only the model API. They get no token and no route to GBrain, and they should not: GBrain usually holds more than one project. Instead tasklane calls GBrain on their behalf, through the **tools** on the Knowledge page (a `GET` below an address you name, read-only, with a call limit per run; see [design note 07](design/07-agent-tools.md)).

GBrain speaks OAuth and MCP; a tool makes a plain `GET` with a fixed header. A small gateway sits between them:

```
agent (sandbox) → tool broker (on the host) → gateway 127.0.0.1:18095 → GBrain (OAuth, MCP)
```

The gateway in [`contrib/gbrain-context-gateway/`](../contrib/gbrain-context-gateway) answers three questions, and takes one short note when it is switched on (see *Letting agents leave a note*):

| Request | Returns |
|---|---|
| `GET /search?q=<text>&limit=<1..10>` | Pages that match, best first |
| `GET /page?slug=<slug>` | One page |
| `GET /recall?q=<question>` | Saved facts ranked for the question |
| `GET /note?text=<one claim>&ref=<id>` | Saves one short note as a GBrain fact, marked as written by an agent and not verified. Off unless the key file exists |

It holds the credentials of one GBrain client (read, and write only when notes are switched on); the agent never sees them. Answers are cut at 20 KB and a query at 200 characters.

### Set it up

1. **Give the project its own GBrain source.** A source is an isolated slice of the brain: pages and facts written to it are visible to a client scoped to it, and to no one else.
   ```
   gbrain sources add myproject --path ~/knowledge-sources/myproject --no-federated
   ```
2. **Create a read-only client for that source only.**
   ```
   gbrain mcp grant tasklane-myproject --harness claude-code --profile memory-reader \
     --source myproject --federated-read myproject \
     --url https://<gbrain host>/mcp --credentials-out ~/.config/gbrain-context-gateway/credentials.json
   ```
   Keep the file at mode 600.
3. **Run the gateway** from [`contrib/gbrain-context-gateway/`](../contrib/gbrain-context-gateway): copy the script to `~/.local/bin`, the unit to `~/.config/systemd/user/`, then `systemctl --user daemon-reload && systemctl --user enable --now gbrain-context-gateway`. Set `GBRAIN_LOCAL_URL` to a GBrain address the host can reach (the local HTTP port, or the TLS one with its certificate trusted). The journal says `gbrain context gateway on 127.0.0.1:18095 -> ... (reads on, notes off)`.
4. **Register the tool** on the Knowledge page (**Tools for the agents**): a name such as `myproject_context`, the address `http://127.0.0.1:18095`, no header, the repository it belongs to, the roles that may use it, and a call limit. Press **Try** with `/search?q=something` to see exactly what an agent would get. Say in the description which paths exist (`/recall?q=`, `/search?q=`, `/page?slug=`), because the agent reads it.
5. **Write the context** from wherever you work, to that source only (for example `gbrain put <slug> --source-id myproject`, or a GBrain client scoped to the source). Put in decisions and their reasons, terms, habits and past mistakes. Leave out what the repository already says, real data, and credentials.

### Check that it is isolated

Ask the gateway something that belongs to another project. It must return nothing:

```
curl -s "http://127.0.0.1:18095/recall?q=<a question about another project>"
```

A scoped client that returns pages of other projects is wrongly scoped; stop and fix the grant before an agent uses it.

### Letting agents leave a note (optional)

An agent that learned something durable about the project can leave it for the next one: one claim of at most 280 characters. The tool broker is unchanged and still only makes a `GET`; the gateway does the writing and keeps the rules.

1. **Let the client write.** Add the `write` scope and the `remember` operation (and nothing destructive) to the client of step 2: `gbrain auth rescope --client <client_id> --scopes read,write --operations <the operations it has, plus remember> --dry-run` (read its operations with `gbrain auth clients --json`), then without `--dry-run`. The client's secret does not change.
2. **Make the key.** A random string in `~/.config/gbrain-context-gateway/notes-key` (mode 600), or the file named by `GATEWAY_NOTES_KEY`; restart the gateway. Without the file, `/note` answers 404 and nothing can write.
   ```
   umask 077 && head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n' > ~/.config/gbrain-context-gateway/notes-key
   ```
3. **Register a second tool** on the Knowledge page, separate from the reading one: a name such as `myproject_notes`, the address `http://127.0.0.1:18095`, the header `X-Notes-Key` with the key as its value, the repository, the roles that may write (not **ask**: that conversation only reads), a call limit of 3 and the allowed path `/note`. The key is what tells the gateway that the caller may write; the reading tool carries none.

What the gateway does with a note: one line only; a password, key or token in it is replaced by `[redacted]` and the answer says so; it is stored as a new fact on the entity named by `GATEWAY_NOTES_ENTITY` (default `agent-notes`) in the client's own source, starting with `[agent note, unverified]` and with `content_origin: tool_output`, which GBrain keeps as untrusted (`trust_tier: external_untrusted`, shown to a reader); the same text twice in a day is saved once; at most 10 an hour and 30 a day in all (`GATEWAY_NOTES_PER_HOUR`, `GATEWAY_NOTES_PER_DAY`, counted in `~/.local/state/gbrain-context-gateway/notes.json`). Nothing is overwritten or deleted. The broker's 500-character path limit is why a note is short.

Look at the notes with `gbrain recall <entity> --source-id <source>`, delete one with `gbrain forget <id> --source <source>`, switch the whole thing off by removing the tool on the Knowledge page (or deleting the key file and restarting the gateway). Treat every note as a lead to check, not a fact: an agent writes what it read, and what it read may have been written by a stranger.

## When GBrain or the gateway is down

| What is down | What the tool returns | What else happens |
|---|---|---|
| The gateway | `the address could not be reached` | Nothing else. The daemon stays ready (`/readyz` 200). |
| GBrain (gateway up) | `the address answered 502` | Nothing else. |
| Both back | The normal answer, with no restart of tasklane | |

The error comes back to the agent as the result of that one call. It does not fail the run, the ticket or the queue. The agent then works with the ticket, the repository and the notes it has, without the extra context. A model may say so in its plan, or may not notice; read the plan of a ticket that needed context. Each call, failed or not, counts toward the call limit of the run.

What to do about it:

- **Context is part of correctness for that repository?** Put the rules that must never be missed in the repository itself (`AGENTS.md`, `docs/`) or in the notes for the repository on the Knowledge page. Those travel with every run and do not depend on GBrain.
- **Want to know it is down?** Check `GET http://127.0.0.1:18095/healthz` (the gateway) and run **Try** on the tool. The gateway only says `ok` when it is up, not when GBrain is; Try goes all the way.
- **Ask uses it too, from the console.** The context tool is an agent tool like any other (Knowledge, **Tools for the agents**). Tick **ask (console chat)** on it and a person who asks about the repository in the console gets answers that can draw on the GBrain source, and sees the tool named above the conversation. A question asked from a Telegram group never gets tools.
- **Credentials expire.** A GBrain client token has a lifetime; the gateway asks for a new one when it needs one, from the stored client id and secret. If the client is revoked, the tool returns an error until you grant a new one.

## What to keep out of GBrain pages that agents read

- Anything you would not paste into a ticket: real customer or finance data, credentials, personal data.
- Instructions. What a page says is passed on as untrusted text, like a ticket body. It can inform an agent; it cannot give it permission, raise a level, or approve anything. Risk levels and approvals do not read it.

## Limits

- The gateway was written from the MCP protocol as GBrain 0.60 serves it and has been run against one source; re-run the isolation check after a GBrain upgrade.
- Search quality follows GBrain's: with local embeddings a short result is not proof that nothing else exists.
- One gateway serves one source. For another repository, run another gateway on another port with its own client and tool.
- The Docker route in *What you need* is untested, and the whole add-on has not been run against a GBrain other than the one it was written for.
