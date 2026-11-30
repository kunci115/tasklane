# GBrain context gateway

A small HTTP gateway between tasklane and [GBrain](https://github.com/garrytan/gbrain). tasklane can only make a plain `GET` with a fixed header (the agents' tool broker) or a small `POST` (the MCP endpoint's optional knowledge tools); GBrain speaks OAuth and MCP. The gateway holds the credentials of one GBrain client, fetches short-lived tokens, and answers on `127.0.0.1`. The agents and the people's tools never see a credential. It reads, and it takes short notes: only when you switched the note route on, and only with its own key.

**Optional.** tasklane does not need GBrain, and nothing here runs unless you set it up. The whole story, with the set-up steps, is the tutorial [`docs/gbrain.md`](../../docs/gbrain.md). Python 3 and its standard library are all the gateway needs.

## What it answers

| Request | Returns | Token scope asked |
|---|---|---|
| `GET /search?q=<text>&limit=<1..10>` | Pages that match, best first | `read` |
| `GET /page?slug=<slug>` | One page | `read` |
| `GET /recall?q=<question>` | Saved facts ranked for the question | `read` |
| `GET /note?text=<one claim>&ref=<id>` | Saves one short note as a GBrain fact, labelled `[agent note, unverified]`; one line of at most 280 characters, passwords and keys replaced by `[redacted]`, 10 an hour and 30 a day. **Off** unless the key file exists; every call must carry that key in `X-Notes-Key` | `read write` |
| `POST /note`, body `{"text","about","ref","by"}` | The same, for a person's AI tool: sent by tasklane's MCP endpoint (tool `knowledge_note`), which says who the person is in `by`. With the settings of the notes unit it is labelled `[tool note, unverified]`, takes the subject in `about` (`(about webapp)`), one line of at most 600 characters, and replaces passwords, keys **and personal numbers** (a 16-digit number, an e-mail address, a mobile number) with `[redacted]`. Same key rule | `read write` |
| `GET /healthz` | `ok` | |

Answers are cut at 20 KB and a query at 200 characters (a question or a slug at 300).

## Up to three instances, three purposes

The same script runs once for the agents, and once or twice more if you also want people's AI tools to read and write through tasklane's MCP endpoint. Each instance has its own client, port and unit:

| Instance | Unit | Port | GBrain client | Reads | Offered to |
|---|---|---|---|---|---|
| The agents' | [`gbrain-context-gateway.service`](gbrain-context-gateway.service) | 18095 | read only, **one source** | that source, and the note route when switched on | agents, through a tool on the Knowledge page |
| The people's (optional) | [`gbrain-context-gateway-people.service`](gbrain-context-gateway-people.service) | 18097 | read only | what you let that client read | people's AI tools, through `TASKLANE_MCP_KNOWLEDGE_URL` (never as an agent tool) |
| The people's notes (optional) | [`gbrain-context-gateway-notes.service`](gbrain-context-gateway-notes.service) | 18098 | may only `remember` | nothing (reads are off) | people's AI tools, through `TASKLANE_MCP_NOTES_URL` and its key file (never as an agent tool) |

The people's instance must have the notes **off**: `GATEWAY_NOTES_KEY` points at a file that does not exist, or the first instance's key file would switch the write route on there too. Never give the people's gateway to an agent: an agent reads ticket text that may be hostile and must not be steered into the rest of the brain. The same goes for the notes instance: a note an agent could write there would sit in the team's knowledge as if a person had left it.

The reading client and the writing client are two clients on purpose: a leaked read credential cannot write, and a leaked write credential cannot read.

## Settings (environment)

| Variable | Default | Meaning |
|---|---|---|
| `GATEWAY_CREDENTIALS` | `~/.config/gbrain-context-gateway/credentials.json` | The client's credentials file (mode 600, never printed) |
| `GBRAIN_LOCAL_URL` | `http://127.0.0.1:3131` | A GBrain address the host can reach |
| `GATEWAY_PORT` | `18095` | The loopback port to listen on |
| `GATEWAY_NOTES_KEY` | `~/.config/gbrain-context-gateway/notes-key` | The note route's key file; no file, no route |
| `GATEWAY_NOTES_STATE` | `~/.local/state/gbrain-context-gateway/notes.json` | Counters and a day's repeats for the note route |
| `GATEWAY_NOTES_ENTITY` | `agent-notes` | The entity a note is stored on |
| `GATEWAY_NOTES_PER_HOUR`, `GATEWAY_NOTES_PER_DAY` | `10`, `30` | Note limits, kept across restarts |
| `GATEWAY_NOTE_MAX` | `280` | The longest note, in characters (the people's notes unit: 600) |
| `GATEWAY_NOTE_LABEL` | `[agent note, unverified]` | What every note begins with, so a reader knows who wrote it and that it is not verified |
| `GATEWAY_NOTE_WHO` | `A tasklane agent through the context gateway` | The start of the note's provenance; with `by` it reads `<who>: <by>, <date>` |
| `GATEWAY_READS` | `on` | `off`: `/search`, `/page` and `/recall` answer 404, so a write-only client is never asked to read |
| `GATEWAY_CENSOR_PERSONAL` | `off` | `on`: personal numbers and addresses are replaced by `[redacted]` as well as passwords and keys. The rules are the `PERSONAL` list in the script: add the number formats of your country |

## Install

Copy `gbrain-context-gateway.py` to `~/.local/bin/`, the unit you need to `~/.config/systemd/user/`, put the credentials file where the unit says (mode 600), then `systemctl --user daemon-reload && systemctl --user enable --now <unit>`. The units are examples: change the paths and ports to yours, and set `GATEWAY_CREDENTIALS` in every unit.

## Tests

`python3 -m unittest discover -s contrib/gbrain-context-gateway` runs the tests against a stand-in GBrain (the reads, the note route in both forms and its rules, the censoring, the limits). CI runs them with the other Python tests.
