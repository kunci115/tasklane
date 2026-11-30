#!/usr/bin/env python3
"""Gateway from tasklane to one GBrain client: three reads and one short, append-only note.

tasklane's agent tools can only make a GET with a fixed header; GBrain speaks OAuth and MCP. This
service holds the scoped client credentials (one source), fetches short-lived tokens, and answers
four questions. The agents never see the credentials: tasklane calls this on 127.0.0.1 on
their behalf. How it connects to GBrain is the same as it always was (the same client, the same
secret, `client_credentials`); only the scope it asks for differs between a read and a note.

  GET /search?q=<text>&limit=<1..10>   ->  text, best matches first                    (token scope: read)
  GET /page?slug=<slug>                ->  text of one page                            (read)
  GET /recall?q=<question>             ->  saved facts ranked for the question         (read)
  GET /note?text=<one claim>&ref=<id>  ->  saves one short note as a GBrain fact       (read write; needs X-Notes-Key)
  POST /note  {"text","about","ref","by"} -> the same, for a person's AI tool, sent by tasklane's MCP endpoint (read write; needs X-Notes-Key)
  GET /healthz

A note is how an agent leaves something for the next one, and it is the only thing here that writes:

  * it is off unless the key file exists (GATEWAY_NOTES_KEY), and every call must carry that key in `X-Notes-Key`;
    the key is the fixed header value of the tool the owner granted for it, so a tool that only reads (and the
    Ask page's AI) cannot write;
  * one line of at most NOTE_MAX characters (the broker's 500-character path limit allows little more);
  * what looks like a password, key or token is replaced by `[redacted]` before it is stored, and it is said so;
  * it is a new fact on one fixed entity in the client's own source, labelled as written by an agent and not
    verified, stored by GBrain as untrusted (`content_origin: tool_output`); nothing is ever overwritten or deleted;
  * at most NOTES_PER_HOUR and NOTES_PER_DAY in all, and the same text twice within a day is saved once.

A third instance, with a client that may only `remember`, takes the notes of people's AI tools (`POST /note`, sent by
tasklane's MCP endpoint, which says who the person is). It is the same code with other settings: a longer note, its own
label and entity, reads switched off (GATEWAY_READS=off), and personal numbers censored as well (GATEWAY_CENSOR_PERSONAL=on).
"""
import hashlib
import hmac
import json
import os
import re
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

CRED = os.environ.get("GATEWAY_CREDENTIALS", os.path.expanduser("~/.config/gbrain-context-gateway/credentials.json"))
BASE = os.environ.get("GBRAIN_LOCAL_URL", "http://127.0.0.1:3131").rstrip("/")
PORT = int(os.environ.get("GATEWAY_PORT", "18095"))
NOTES_KEY_FILE = os.environ.get("GATEWAY_NOTES_KEY", os.path.expanduser("~/.config/gbrain-context-gateway/notes-key"))
NOTES_STATE = os.environ.get("GATEWAY_NOTES_STATE", os.path.expanduser("~/.local/state/gbrain-context-gateway/notes.json"))
NOTES_ENTITY = os.environ.get("GATEWAY_NOTES_ENTITY", "agent-notes")
MAX_BYTES = 20_000
NOTE_MAX = int(os.environ.get("GATEWAY_NOTE_MAX", "280"))
NOTES_PER_HOUR = int(os.environ.get("GATEWAY_NOTES_PER_HOUR", "10"))
NOTES_PER_DAY = int(os.environ.get("GATEWAY_NOTES_PER_DAY", "30"))
NOTE_LABEL = os.environ.get("GATEWAY_NOTE_LABEL", "[agent note, unverified]").strip() + " "
NOTE_WHO = os.environ.get("GATEWAY_NOTE_WHO", "A tasklane agent through the context gateway")
READS_ON = os.environ.get("GATEWAY_READS", "on") != "off"
CENSOR_PERSONAL = os.environ.get("GATEWAY_CENSOR_PERSONAL", "off") == "on"
BODY_MAX = 16_000  # the most a POST may carry
SHORT_MAX = 100  # the most of `about` and `by`

_tok = {}  # scope -> {"value", "until"}
with open(CRED) as _f:
    _cred = json.load(_f)
_lock = threading.Lock()


def _read_key():
    try:
        with open(NOTES_KEY_FILE) as f:
            return f.read().strip()
    except OSError:
        return ""


_notes_key = _read_key()

# What must never be stored, whoever wrote it.
CENSOR = [
    r"tlm_[0-9a-fA-F]{16,}",
    r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}",
    r"\bsk-(?:ant-)?[A-Za-z0-9_-]{20,}",
    r"\bAKIA[0-9A-Z]{16}\b",
    r"\bxox[baprs]-[A-Za-z0-9-]{10,}",
    r"\baat\.[A-Za-z0-9._-]{16,}",
    r"-----BEGIN [A-Z ]*PRIVATE KEY-----",
    r"(?i)\bbearer\s+[A-Za-z0-9._~+/=-]{16,}",
    r"\b\d{8,10}:[A-Za-z0-9_-]{30,}\b",
    r"\bgbrain_(?:sk|secret|tk)_[A-Za-z0-9]{16,}",
    r"(?i)\b(?:pass(?:word|wd)?|kata\s*sandi|secret|token|api[_-]?key|private[_-]?key)\b\s*(?:[:=]|adalah|is)\s*[\"']?[^\s\"',;<>`]{6,}",
    r"://[^/\s:@]+:[^/\s@]+@",
    r"\b[0-9a-fA-F]{40,}\b",
]
_CENSOR = [re.compile(p) for p in CENSOR]
# What a person's note must not carry either (GATEWAY_CENSOR_PERSONAL=on): the numbers and addresses of people. The notes of
# agents are about one project and keep the secret rules only. Add the formats of your own country to this list.
PERSONAL = [
    r"(?<!\d)\d{4}(?:[ -]?\d{4}){3}(?!\d)",  # a 16-digit number: a payment card or a national ID number
    r"[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)+",  # an e-mail address
    r"(?<![\w+])(?:\+62|62|0)[ -]?8\d{1,3}[ -]?\d{3,4}[ -]?\d{2,5}(?!\d)",  # a mobile number in the Indonesian format (an example of a local format)
]
_PERSONAL = [re.compile(p) for p in PERSONAL]
REF_OK = re.compile(r"^[A-Za-z0-9#/._:-]{1,40}$")


def censor(text):
    """The text with every secret-looking part replaced by [redacted], and how many parts that was; with
    GATEWAY_CENSOR_PERSONAL on, a personal number or address too. Cost: O(|text| x number of rules)."""
    n = 0
    for rule in _CENSOR + (_PERSONAL if CENSOR_PERSONAL else []):
        text, k = rule.subn("[redacted]", text)
        n += k
    return text, n


def post(url, data, headers, form=False):
    body = urllib.parse.urlencode(data).encode() if form else json.dumps(data).encode()
    req = urllib.request.Request(url, data=body, headers=headers, method="POST")
    with urllib.request.urlopen(req, timeout=30) as r:
        return r.read().decode(), dict(r.headers)


def token(scope="read"):
    """A short-lived token with this scope, fetched once and kept until a minute before it ends. A read asks for `read`,
    a note for `read write`: the write scope is never held for a read. Cost: O(1), one request when it has run out."""
    t = _tok.get(scope)
    if t and time.time() < t["until"] - 60:
        return t["value"]
    raw, _ = post(BASE + "/token", {
        "grant_type": "client_credentials", "client_id": _cred["client_id"],
        "client_secret": _cred["client_secret"], "scope": scope},
        {"Content-Type": "application/x-www-form-urlencoded"}, form=True)
    d = json.loads(raw)
    _tok[scope] = {"value": d["access_token"], "until": time.time() + int(d.get("expires_in", 3600))}
    return _tok[scope]["value"]


def rpc(method, params, rid, session=None, scope="read"):
    h = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream",
         "Authorization": "Bearer " + token(scope)}
    if session:
        h["Mcp-Session-Id"] = session
    raw, hdr = post(BASE + "/mcp", {"jsonrpc": "2.0", "id": rid, "method": method, "params": params}, h)
    for line in raw.splitlines():  # the answer may come as one server-sent event
        if line.startswith("data:"):
            raw = line[5:].strip()
            break
    return json.loads(raw), {k.lower(): v for k, v in hdr.items()}


def call(tool, args, scope="read", strict=False):
    """One GBrain tool call over MCP: the handshake and the call. A read passes on what GBrain said, an error message
    included, as it always did; a write (`strict`) turns a tool error into an exception, so it is never counted as saved.
    Cost: O(1) requests, 2 plus a token when needed."""
    first, hdr = rpc("initialize", {"protocolVersion": "2025-03-26", "capabilities": {},
                                    "clientInfo": {"name": "tasklane-context-gateway", "version": "1"}}, 1, scope=scope)
    sid = hdr.get("mcp-session-id")
    out, _ = rpc("tools/call", {"name": tool, "arguments": args}, 2, sid, scope)
    if "error" in out:
        raise RuntimeError(str(out["error"])[:300])
    result = out.get("result") or {}
    text = "\n".join(p.get("text", "") for p in (result.get("content") or []) if p.get("type") == "text")
    if strict and result.get("isError"):
        raise RuntimeError(text[:300] or "the tool failed")
    return text


def now():
    return time.time()


def first_json(text):
    """The JSON object GBrain's answer starts with, `{}` when it does not start with one. GBrain may put a notice after its
    answer (`[gbrain notice ... kind=info]` and a few lines), so the whole text is not JSON even when the note was taken;
    reading it as a whole once turned a saved note into a 502 and invited a second copy. Cost: O(|text|)."""
    try:
        value, _ = json.JSONDecoder().raw_decode(text.lstrip())
    except ValueError:
        return {}
    return value if isinstance(value, dict) else {}


def _load_state():
    try:
        with open(NOTES_STATE) as f:
            return json.load(f).get("notes", [])
    except (OSError, ValueError, AttributeError):
        return []


def _save_state(notes):
    os.makedirs(os.path.dirname(NOTES_STATE), exist_ok=True)
    fd, tmp = tempfile.mkstemp(dir=os.path.dirname(NOTES_STATE))
    with os.fdopen(fd, "w") as f:
        json.dump({"notes": notes}, f)
    os.replace(tmp, NOTES_STATE)


def clean_note(raw):
    """One line of plain text, or None when there is none: control characters and runs of white space become one
    space. Cost: O(n)."""
    text = " ".join("".join(" " if (c.isspace() or ord(c) < 32) else c for c in raw).split())
    return text or None


def clean_short(raw, limit):
    """`raw` as one line cut at `limit` characters, censored: what a short label (the subject of a note, who left it) may
    be. Returns (text, parts hidden); the text is empty when there is none. Cost: O(n)."""
    text = clean_note(raw or "") or ""
    return censor(text[:limit])


def save_note(raw_text, ref, by="", about=""):
    """Check and save one note. Returns (status, message). Statuses: 200 saved or already saved, 400 nothing to save,
    422 too long, 429 the limit, 502 GBrain did not take it. Nothing is counted unless GBrain took it.
    `about` is the subject (an app, a repository), `by` who left it: both short, one line, censored, and only for the
    note's label and provenance.
    Cost: O(|text|) for the checks, O(k) for the k <= NOTES_PER_DAY notes of the last day, and one MCP call to GBrain."""
    text = clean_note(raw_text)
    if text is None:
        return 400, "text is required: one claim in one line"
    if len(text) > NOTE_MAX:
        return 422, "the note is %d characters and the most is %d: say it shorter" % (len(text), NOTE_MAX)
    text, hidden = censor(text)
    about, h_about = clean_short(about, SHORT_MAX)
    by, h_by = clean_short(by, SHORT_MAX)
    hidden += h_about + h_by
    digest = hashlib.sha256((about + "|" + text if about else text).lower().encode()).hexdigest()[:16]
    with _lock:
        t = now()
        notes = [n for n in _load_state() if t - n[0] < 86400]
        if any(n[1] == digest for n in notes):
            return 200, "already noted"
        if len(notes) >= NOTES_PER_DAY or sum(1 for n in notes if t - n[0] < 3600) >= NOTES_PER_HOUR:
            return 429, "enough notes for now (%d an hour, %d a day): leave it for the next run" % (NOTES_PER_HOUR, NOTES_PER_DAY)
        when = time.strftime("%Y-%m-%d %H:%M UTC", time.gmtime(t))
        provenance = "%s%s, %s%s" % (NOTE_WHO, ": " + by if by else "", when, " (%s)" % ref if ref else "")
        try:
            raw = call("remember", {"fact": NOTE_LABEL + ("(about %s) " % about if about else "") + text,
                                    "entity": NOTES_ENTITY, "kind": "fact",
                                    "provenance": provenance, "content_origin": "tool_output"}, scope="read write", strict=True)
            out = first_json(raw)
            if out.get("status") == "duplicate":
                # GBrain already holds this claim on this entity ("already knew this"): nothing new was stored, so it is
                # no failure and nothing is counted
                return 200, "already noted (fact %s)" % out.get("id", "?")
            if out.get("status") not in ("inserted", "write_pending", "committed"):
                return 502, "GBrain did not take the note: %s" % (raw[:160] or "no answer")
        except (urllib.error.URLError, RuntimeError, ValueError, KeyError) as e:
            return 502, "GBrain did not take the note: %s" % str(e)[:160]
        notes.append([t, digest])
        _save_state(notes)
    said = "noted (fact %s)" % out.get("id", "?")
    if hidden:
        said += "; %d part(s) looked like a password, a key or a personal number and were replaced by [redacted]" % hidden
    return 200, said


class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def reply(self, code, text):
        b = text.encode()[:MAX_BYTES]
        self.send_response(code)
        self.send_header("Content-Type", "text/plain; charset=utf-8")
        self.send_header("Content-Length", str(len(b)))
        self.end_headers()
        self.wfile.write(b)

    def do_GET(self):
        u = urllib.parse.urlparse(self.path)
        q = urllib.parse.parse_qs(u.query)
        try:
            if u.path == "/healthz":
                return self.reply(200, "ok")
            if u.path in ("/search", "/page", "/recall") and not READS_ON:
                return self.reply(404, "reads are off on this gateway")
            if u.path == "/search":
                text = (q.get("q") or [""])[0].strip()[:200]
                if not text:
                    return self.reply(400, "q is required")
                limit = max(1, min(int((q.get("limit") or ["5"])[0]), 10))
                return self.reply(200, call("search", {"query": text, "limit": limit}))
            if u.path == "/page":
                slug = (q.get("slug") or [""])[0].strip()[:300]
                if not slug:
                    return self.reply(400, "slug is required")
                return self.reply(200, call("get_page", {"slug": slug}))
            if u.path == "/recall":
                text = (q.get("q") or [""])[0].strip()[:300]
                if not text:
                    return self.reply(400, "q is required")
                return self.reply(200, call("recall", {"question": text}))
            if u.path == "/note":
                if not _notes_key:
                    return self.reply(404, "notes are off")
                if not hmac.compare_digest((self.headers.get("X-Notes-Key") or "").encode(), _notes_key.encode()):
                    return self.reply(401, "this tool may not write notes")
                ref = (q.get("ref") or [""])[0].strip()
                if ref and not REF_OK.match(ref):
                    return self.reply(400, "ref is at most 40 letters, digits and # / . _ : -")
                code, text = save_note((q.get("text") or [""])[0], ref)
                return self.reply(code, text)
            return self.reply(404, "not found")
        except (urllib.error.URLError, RuntimeError, ValueError, KeyError) as e:
            return self.reply(502, "context source unavailable: %s" % str(e)[:200])

    def do_POST(self):
        """`POST /note` with a JSON object {text, about, ref, by}: a person's note, sent by the orchestrator. The body is
        read first (it is small), then the key is checked, so a refused call still ends cleanly. Cost: O(|body|) and that of
        `save_note`."""
        try:
            if urllib.parse.urlparse(self.path).path != "/note":
                return self.reply(404, "not found")
            size = int(self.headers.get("Content-Length") or 0)
            if size > BODY_MAX:
                return self.reply(413, "the body is at most %d bytes" % BODY_MAX)
            raw = self.rfile.read(size) if size > 0 else b""
            if not _notes_key:
                return self.reply(404, "notes are off")
            if not hmac.compare_digest((self.headers.get("X-Notes-Key") or "").encode(), _notes_key.encode()):
                return self.reply(401, "this tool may not write notes")
            try:
                body = json.loads(raw)
            except ValueError:
                return self.reply(400, "the body is a JSON object")
            if not isinstance(body, dict):
                return self.reply(400, "the body is a JSON object")
            fields = {k: body.get(k, "") for k in ("text", "about", "ref", "by")}
            if not all(isinstance(v, str) for v in fields.values()):
                return self.reply(400, "text, about, ref and by are strings")
            ref = fields["ref"].strip()
            if ref and not REF_OK.match(ref):
                return self.reply(400, "ref is at most 40 letters, digits and # / . _ : -")
            code, text = save_note(fields["text"], ref, fields["by"], fields["about"])
            return self.reply(code, text)
        except (urllib.error.URLError, RuntimeError, ValueError, KeyError) as e:
            return self.reply(502, "context source unavailable: %s" % str(e)[:200])


if __name__ == "__main__":
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), H)
    print("gbrain context gateway on 127.0.0.1:%d -> %s (reads %s, notes %s)"
          % (PORT, BASE, "on" if READS_ON else "off", "on" if _notes_key else "off"), file=sys.stderr, flush=True)
    srv.serve_forever()
