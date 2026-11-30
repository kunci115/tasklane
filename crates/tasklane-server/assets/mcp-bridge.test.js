"use strict";
// The bridge against a stand-in for the orchestrator's MCP endpoint: what it sends, what it passes on, what it says
// when the token is refused or the server is away, and that the token never reaches a line it writes.
const test = require("node:test");
const assert = require("node:assert");
const http = require("node:http");
const path = require("node:path");
const { spawn } = require("node:child_process");

const TOKEN = "tlm_" + "ab".repeat(32);
const BRIDGE = path.join(__dirname, "mcp-bridge.js");

function serve(handler) {
  return new Promise((resolve) => {
    const seen = [];
    const server = http.createServer((req, res) => {
      let body = "";
      req.on("data", (c) => (body += c));
      req.on("end", () => {
        const record = { headers: req.headers, body: body ? JSON.parse(body) : null };
        seen.push(record);
        handler(record, res);
      });
    });
    server.listen(0, "127.0.0.1", () => resolve({ server, seen, url: "http://127.0.0.1:" + server.address().port + "/mcp" }));
  });
}

function json(res, status, obj, headers = {}) {
  const b = JSON.stringify(obj);
  res.writeHead(status, { "Content-Type": "application/json", ...headers });
  res.end(b);
}

const children = new Set();
test.afterEach(() => {
  for (const c of children) c.kill();
  children.clear();
});

function start(url, auth = "Bearer " + TOKEN) {
  const child = spawn(process.execPath, [BRIDGE], { env: { ...process.env, MCP_URL: url, MCP_AUTH: auth } });
  children.add(child);
  const lines = [];
  const waiting = [];
  let buf = "";
  let err = "";
  child.stdout.setEncoding("utf8");
  child.stdout.on("data", (c) => {
    buf += c;
    let nl;
    while ((nl = buf.indexOf("\n")) >= 0) {
      const line = buf.slice(0, nl);
      buf = buf.slice(nl + 1);
      const w = waiting.shift();
      if (w) w(JSON.parse(line));
      else lines.push(JSON.parse(line));
    }
  });
  child.stderr.on("data", (c) => (err += c));
  return {
    send: (m) => child.stdin.write(JSON.stringify(m) + "\n"),
    raw: (line) => child.stdin.write(line + "\n"),
    next: () => new Promise((r) => (lines.length ? r(lines.shift()) : waiting.push(r))),
    end: () => new Promise((r) => { child.on("exit", () => r({ err, lines })); child.stdin.end(); }),
    stderr: () => err,
  };
}

test("a request goes to the orchestrator with the token and its answer comes back, and later calls carry the session and the version", async () => {
  const s = await serve((rec, res) => {
    if (rec.body.method === "initialize") json(res, 200, { jsonrpc: "2.0", id: rec.body.id, result: { protocolVersion: "2025-06-18", capabilities: {} } }, { "Mcp-Session-Id": "sess-1" });
    else json(res, 200, { jsonrpc: "2.0", id: rec.body.id, result: { tools: [] } });
  });
  const b = start(s.url);
  b.send({ jsonrpc: "2.0", id: 1, method: "initialize", params: {} });
  assert.strictEqual((await b.next()).result.protocolVersion, "2025-06-18");
  b.send({ jsonrpc: "2.0", id: 2, method: "tools/list" });
  assert.deepStrictEqual((await b.next()).result, { tools: [] });
  const { err } = await b.end();
  s.server.close();
  assert.strictEqual(s.seen[0].headers.authorization, "Bearer " + TOKEN);
  assert.match(s.seen[0].headers.accept, /text\/event-stream/);
  assert.strictEqual(s.seen[0].headers["mcp-session-id"], undefined);
  assert.strictEqual(s.seen[1].headers["mcp-session-id"], "sess-1");
  assert.strictEqual(s.seen[1].headers["mcp-protocol-version"], "2025-06-18");
  assert.ok(!err.includes(TOKEN), "the token is not logged");
});

test("a notification the server accepts with no body writes nothing, and the next answer is the next request's", async () => {
  const s = await serve((rec, res) => {
    if (rec.body.id === undefined) {
      res.writeHead(202);
      res.end();
    } else json(res, 200, { jsonrpc: "2.0", id: rec.body.id, result: { ok: true } });
  });
  const b = start(s.url);
  b.send({ jsonrpc: "2.0", method: "notifications/initialized" });
  b.send({ jsonrpc: "2.0", id: 7, method: "ping" });
  const answer = await b.next();
  assert.strictEqual(answer.id, 7);
  const { lines } = await b.end();
  s.server.close();
  assert.deepStrictEqual(lines, []);
});

test("an answer sent as a server-sent event is unwrapped, and an array of answers is passed on one by one", async () => {
  const s = await serve((rec, res) => {
    if (rec.body.id === 1) {
      res.writeHead(200, { "Content-Type": "text/event-stream" });
      res.end('event: message\ndata: {"jsonrpc":"2.0","id":1,"result":{"a":1}}\n\n');
    } else {
      json(res, 200, [{ jsonrpc: "2.0", id: 2, result: { b: 2 } }, { jsonrpc: "2.0", id: 3, result: { c: 3 } }]);
    }
  });
  const b = start(s.url);
  b.send({ jsonrpc: "2.0", id: 1, method: "x" });
  assert.deepStrictEqual((await b.next()).result, { a: 1 });
  b.send([{ jsonrpc: "2.0", id: 2, method: "x" }, { jsonrpc: "2.0", id: 3, method: "y" }]);
  assert.deepStrictEqual([(await b.next()).result, (await b.next()).result], [{ b: 2 }, { c: 3 }]);
  await b.end();
  s.server.close();
});

test("a refused token says what to do, in an error for the request, and never prints the token", async () => {
  const s = await serve((rec, res) => json(res, 401, { error: "this token is not valid, or was revoked" }));
  const b = start(s.url);
  b.send({ jsonrpc: "2.0", id: 5, method: "tools/list" });
  const answer = await b.next();
  assert.strictEqual(answer.id, 5);
  assert.match(answer.error.message, /wrong or was revoked: make a new one/);
  const { err } = await b.end();
  s.server.close();
  assert.ok(!JSON.stringify(answer).includes(TOKEN) && !err.includes(TOKEN));
});

test("another error status is passed on briefly, and a server that is away is said to be away", async () => {
  const s = await serve((rec, res) => {
    res.writeHead(500, { "Content-Type": "text/plain" });
    res.end("boom");
  });
  const b = start(s.url);
  b.send({ jsonrpc: "2.0", id: 1, method: "x" });
  assert.match((await b.next()).error.message, /answered 500: boom/);
  await b.end();
  s.server.close();

  const closed = http.createServer();
  await new Promise((r) => closed.listen(0, "127.0.0.1", r));
  const url = "http://127.0.0.1:" + closed.address().port + "/mcp";
  await new Promise((r) => closed.close(r));
  const c = start(url);
  c.send({ jsonrpc: "2.0", id: 2, method: "x" });
  const gone = await c.next();
  assert.match(gone.error.message, /cannot reach 127\.0\.0\.1:\d+ .*office network/);
  await c.end();
});

test("a line that is not JSON is ignored, and a missing address stops the program", async () => {
  const s = await serve((rec, res) => json(res, 200, { jsonrpc: "2.0", id: rec.body.id, result: {} }));
  const b = start(s.url);
  b.raw("not json at all");
  b.send({ jsonrpc: "2.0", id: 9, method: "ping" });
  assert.strictEqual((await b.next()).id, 9);
  const { err } = await b.end();
  s.server.close();
  assert.match(err, /not JSON/);
  const bare = spawn(process.execPath, [BRIDGE], { env: { ...process.env, MCP_URL: "" } });
  const code = await new Promise((r) => bare.on("exit", r));
  assert.strictEqual(code, 2);
});
