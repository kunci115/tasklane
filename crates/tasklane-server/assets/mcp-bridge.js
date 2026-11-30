#!/usr/bin/env node
// The bridge inside the installer for Claude Desktop (docs/design/15-mcp-for-developers.md).
//
// Claude Desktop starts a local MCP server and talks to it over standard input and output, but the orchestrator
// speaks MCP over HTTP. This program is the local server: it reads a message from Claude, sends it to the
// orchestrator with this person's token, and writes the answer back. It keeps no state except the session id the
// server may give, it has no dependencies, and it needs Node 18 or later, which Claude Desktop brings with it.
//
// MCP_URL is the endpoint, MCP_AUTH the whole Authorization header. The token is never written to a log.
//
// Cost: O(size of a message) for each message, and one HTTP request for each.
"use strict";

const URL_ = process.env.MCP_URL;
const AUTH = process.env.MCP_AUTH || "";
const TIMEOUT_MS = 120000;

if (!URL_) {
  process.stderr.write("MCP_URL is not set\n");
  process.exit(2);
}

let session = null;
let version = null;
const pending = new Set();

function out(message) {
  process.stdout.write(JSON.stringify(message) + "\n");
}

function failure(id, text) {
  return { jsonrpc: "2.0", id, error: { code: -32000, message: text } };
}

/** The messages in the body of a JSON answer: an object, or an array of them. O(n). */
function jsonMessages(text) {
  const v = JSON.parse(text);
  return Array.isArray(v) ? v : [v];
}

/** The messages in a server-sent event stream: the data lines of each event, as JSON. O(n). */
function sseMessages(text) {
  const found = [];
  for (const event of text.split(/\r?\n\r?\n/)) {
    const data = event
      .split(/\r?\n/)
      .filter((l) => l.startsWith("data:"))
      .map((l) => l.slice(5).replace(/^ /, ""))
      .join("\n");
    if (!data) continue;
    try {
      found.push(JSON.parse(data));
    } catch (e) {
      // not JSON: not ours to pass on
    }
  }
  return found;
}

function requestIds(message) {
  const all = Array.isArray(message) ? message : [message];
  return all.filter((m) => m && m.method !== undefined && m.id !== undefined && m.id !== null).map((m) => m.id);
}

/** Send one message (or a batch) to the orchestrator and write whatever it answers. */
async function forward(message) {
  const headers = { "Content-Type": "application/json", Accept: "application/json, text/event-stream" };
  if (AUTH) headers.Authorization = AUTH;
  if (session) headers["Mcp-Session-Id"] = session;
  if (version) headers["MCP-Protocol-Version"] = version;
  const ids = requestIds(message);
  const fail = (text) => {
    for (const id of ids) out(failure(id, text));
  };
  let res;
  try {
    res = await fetch(URL_, {
      method: "POST",
      headers,
      body: JSON.stringify(message),
      signal: AbortSignal.timeout(TIMEOUT_MS),
    });
  } catch (e) {
    const code = (e && e.cause && e.cause.code) || (e && e.name) || "error";
    fail("cannot reach " + new URL(URL_).host + " (" + code + "): is the computer on the office network?");
    return;
  }
  const sid = res.headers.get("mcp-session-id");
  if (sid) session = sid;
  const text = await res.text().catch(() => "");
  if (res.status === 202 || res.status === 204) return;
  if (!res.ok) {
    fail(
      res.status === 401
        ? "the token in this extension is wrong or was revoked: make a new one in the orchestrator (My account) and install the new file"
        : "the server answered " + res.status + ": " + text.slice(0, 200)
    );
    return;
  }
  let answers;
  try {
    answers = (res.headers.get("content-type") || "").includes("text/event-stream") ? sseMessages(text) : jsonMessages(text);
  } catch (e) {
    fail("the server's answer was not JSON");
    return;
  }
  for (const m of answers) {
    if (m && m.result && typeof m.result.protocolVersion === "string") version = m.result.protocolVersion;
    out(m);
  }
}

let buffer = "";
process.stdin.setEncoding("utf8");
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let nl;
  while ((nl = buffer.indexOf("\n")) >= 0) {
    const line = buffer.slice(0, nl).trim();
    buffer = buffer.slice(nl + 1);
    if (!line) continue;
    let message;
    try {
      message = JSON.parse(line);
    } catch (e) {
      process.stderr.write("ignored a line that is not JSON\n");
      continue;
    }
    const p = forward(message).catch((e) => process.stderr.write("bridge error: " + (e && e.message) + "\n"));
    pending.add(p);
    p.finally(() => pending.delete(p));
  }
});
process.stdin.on("end", async () => {
  await Promise.all([...pending]);
  process.exit(0);
});
