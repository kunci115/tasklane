# 05. Plug-in protocol

Status: draft 1. Plug-ins are separate programs, in any language. The core starts each plug-in as a child process and talks to it over **JSON lines**: one JSON object per line on stdin (requests) and stdout (responses). stderr is for logs and is never parsed.

```
-> {"id": 1, "op": "describe"}
<- {"id": 1, "ok": true, "result": {"name": "claude", "role": "agent_engine", "protocol_major": 1, "version": "0.0.1"}}
-> {"id": 2, "op": "run", "params": {...}}
<- {"id": 2, "ok": false, "error": {"kind": "permanent", "message": "..."}}
```

Rules:

1. Every request has a unique `id`; the response echoes it. Responses may arrive out of order.
2. `describe` is always supported and returns `name`, `role` (`ticket_source`, `agent_engine`, `notifier`, `chat_channel`, `device_adapter`, `memory`), `protocol_major` and `version`. The core refuses a plug-in whose `protocol_major` it does not know.
3. Errors have a `kind` of `transient`, `permanent`, `unauthorized` or `rate_limited`; the core decides about retries.
4. The operations for each role are listed in `03-plugin-interfaces.md`.
5. The core passes a plug-in only the environment variables and secrets that role needs. Plug-ins do not get network access they do not need (enforced by the container or namespace the core starts them in).
6. A call that gets no answer within its timeout fails with a timeout error. A plug-in whose process has exited is started again on the next call; a process that is still running is not killed.
7. **Events.** While a request is in flight the plug-in may send lines of the form `{"id": 2, "event": {...}}` for it: progress, or pieces of an answer being written. They ask for no reply and may come any number of times before the response with that `id`. A core that does not ask for them, or does not know them, ignores them (a line that is not a response is ignored), so a plug-in that sends events still works with an older core. The core hands them, in order, to a caller that asked (`call_events`); an event of a call that already ended, or of an unknown id, is dropped. The Claude engine sends them for an `ask` run that has `"stream": true`: `{"kind": "start"}` (the run began, so whatever was shown before is void), `{"kind": "text", "t": "..."}` (more words, gathered for up to 40 ms and at most 4000 characters), and `{"kind": "tool", "name": "Read", "text": "src/a.py"}` (the agent looked something up, so the words before it were not the answer). The answer of such a run is Markdown text, not a JSON object.

Reference implementations: the Rust types in `crates/tasklane-plugin`, and `plugins/engine-claude` (Python, skeleton).
