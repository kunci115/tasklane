import http.server
import json
import os
import subprocess
import shutil
import sys
import threading
import unittest
from pathlib import Path

HERE = Path(__file__).parent
sys.path.insert(0, str(HERE))
import tool_broker as tb  # noqa: E402

SHIM = HERE / "tl_mcp_shim.js"


class Docs(http.server.BaseHTTPRequestHandler):
    seen = []

    def log_message(self, *a):
        pass

    def do_GET(self):
        Docs.seen.append({"path": self.path, "auth": self.headers.get("Authorization")})
        if self.path.startswith("/api/redirect"):
            self.send_response(302)
            self.send_header("Location", "/api/x")
            self.end_headers()
            return
        if self.path.startswith("/api/bin"):
            body, ctype = b"\x00\x01", "application/octet-stream"
        elif self.path.startswith("/api/big"):
            body, ctype = b"y" * 300_000, "text/plain"
        elif self.path.startswith("/api/echo"):
            body, ctype = ("key=" + (self.headers.get("Authorization") or "")).encode(), "text/plain"
        else:
            body, ctype = json.dumps({"path": self.path, "tables": ["orders", "users"]}).encode(), "application/json"
        self.send_response(200)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class FakeAccurate(http.server.BaseHTTPRequestHandler):
    """Checks the way Accurate does: the bearer token, a timestamp, and the signature of that timestamp."""
    seen = []
    token = "aat.testtoken123"
    secret = "sigsecret456"
    busy = 0  # answer 429 this many times first

    def log_message(self, *a):
        pass

    def _send(self, code, obj):
        body = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        FakeAccurate.seen.append({"method": "POST", "path": self.path})
        if not self._signed():
            return self._send(401, {"s": False, "d": ["bad signature"]})
        self._send(200, {"s": True, "d": {"database": {"id": 55, "alias": "Clone Test", "host": "https://zeus.accurate.id"}}})

    def _signed(self):
        import base64, hashlib, hmac, re
        ts = self.headers.get("X-Api-Timestamp") or ""
        want = base64.b64encode(hmac.new(FakeAccurate.secret.encode(), ts.encode(), hashlib.sha256).digest()).decode()
        return (self.headers.get("Authorization") == "Bearer " + FakeAccurate.token
                and re.fullmatch(r"\d\d/\d\d/\d{4} \d\d:\d\d:\d\d", ts) is not None
                and self.headers.get("X-Api-Signature") == want)

    def do_GET(self):
        FakeAccurate.seen.append({"method": "GET", "path": self.path})
        if FakeAccurate.busy > 0:
            FakeAccurate.busy -= 1
            return self._send(429, {"s": False, "d": ["too many requests"]})
        if not self._signed():
            return self._send(401, {"s": False, "d": ["bad signature"]})
        # a careless system that echoes the credentials back
        self._send(200, {"s": True, "d": [{"id": 1, "number": "OP.1"}], "echo": FakeAccurate.token + " " + FakeAccurate.secret})


class Base(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.srv = http.server.HTTPServer(("127.0.0.1", 0), Docs)
        cls.base = "http://127.0.0.1:%d/api" % cls.srv.server_port
        threading.Thread(target=cls.srv.serve_forever, daemon=True).start()

    @classmethod
    def tearDownClass(cls):
        cls.srv.shutdown()

    def grants(self, **kw):
        g = {"id": 7, "name": "schema", "description": "Database schema", "base_url": self.base,
             "header_name": "Authorization", "header_value": "Bearer s3cret-token", "max_calls": 3}
        g.update(kw)
        return [g]

    def call(self, broker, tool, path, token=None):
        import socket
        s = socket.socket(socket.AF_UNIX)
        s.connect(broker.path)
        s.sendall((json.dumps({"token": token or broker.token, "op": "call", "tool": tool, "args": {"path": path}}) + "\n").encode())
        data = s.makefile().readline()
        s.close()
        return json.loads(data)


class Proofs(Base):
    """Tools that prove themselves to the system they read: a user and password, or Accurate's signed token."""

    @classmethod
    def setUpClass(cls):
        super().setUpClass()
        cls.acc = http.server.HTTPServer(("127.0.0.1", 0), FakeAccurate)
        cls.acc_base = "http://127.0.0.1:%d/accurate/api" % cls.acc.server_port
        threading.Thread(target=cls.acc.serve_forever, daemon=True).start()

    @classmethod
    def tearDownClass(cls):
        cls.acc.shutdown()
        super().tearDownClass()

    def accurate(self, **kw):
        g = {"id": 9, "name": "accurate_read", "description": "", "base_url": self.acc_base, "auth_kind": "accurate",
             "secret": {"token": FakeAccurate.token, "secret": FakeAccurate.secret}, "allow_paths": [], "max_calls": 30}
        g.update(kw)
        return [g]

    def setUp(self):
        FakeAccurate.seen.clear()
        FakeAccurate.busy = 0
        self._interval = tb.ACCURATE_INTERVAL
        tb.ACCURATE_INTERVAL = 0.0  # the pacing has its own test

    def tearDown(self):
        tb.ACCURATE_INTERVAL = self._interval

    def test_allowed_paths_limit_what_any_tool_may_read(self):
        with tb.Broker(self.grants(allow_paths=["/tables", "/orders/*"], max_calls=20)) as b:
            for ok in ("/tables?x=1", "/orders/12", "/orders/12?full=1"):
                self.assertTrue(self.call(b, "schema", ok)["ok"], ok)
            for bad in ("/orders/12/items", "/other", "/tablesx", "/orders"):
                r = self.call(b, "schema", bad)
                self.assertFalse(r["ok"], bad)
                self.assertIn("not one this tool may read", r["error"])

    def test_the_path_matcher_is_correct_and_cannot_be_made_slow_by_many_stars(self):
        import time
        cases = [("/a/*", "/a/b", True), ("/a/*", "/a/b/c", False), ("/a/*", "/a/", True), ("/*/list.do", "/vendor/list.do", True),
                 ("/*/list.do", "/vendor/detail.do", False), ("/a*c", "/abc", True), ("/a*c", "/ac", True), ("/a*c", "/abd", False),
                 ("/a*b*c", "/aXXbYYc", True), ("/a*b*c", "/aXXbYY", False), ("/x", "/x?y=1", True), ("/x", "/xy", False),
                 ("/*", "/", True), ("/*/*", "/a/b", True), ("/*/*", "/a", False), ("/docs/*", "/docs/a?q=/b", True),
                 ("/a**b", "/aXb", True), ("/ab*", "/ab", True), ("/*b", "/aab", True), ("/*b", "/aba", False)]
        for pat, path, want in cases:
            self.assertEqual(tb.glob_match(pat, path), want, (pat, path))
        # many stars against a long path that almost matches: a backtracking regex would take minutes
        started = time.monotonic()
        self.assertFalse(tb.glob_match("/" + "a*" * 60 + "b", "/" + "a" * 480))
        self.assertTrue(tb.glob_match("/" + "*a" * 60, "/" + "a" * 480))
        self.assertLess(time.monotonic() - started, 1.0)

    def test_accurate_is_signed_on_every_request_and_the_secrets_never_come_back(self):
        with tb.Broker(self.accurate()) as b:
            r = self.call(b, "accurate_read", "/other-payment/list.do?fields=id,number&sp.pageSize=20")
            self.assertTrue(r["ok"], r)
            self.assertIn("OP.1", r["text"])
            self.assertEqual(FakeAccurate.seen[-1]["path"], "/accurate/api/other-payment/list.do?fields=id,number&sp.pageSize=20")
            out = json.dumps(r)
            self.assertNotIn(FakeAccurate.token, out)
            self.assertNotIn(FakeAccurate.secret, out)
            self.assertIn("[redacted]", r["text"])
            self.assertTrue(self.call(b, "accurate_read", "/journal-voucher/detail.do?id=5")["ok"])
            self.assertEqual(len(FakeAccurate.seen), 2)
            # the page of a date filter: slashes and brackets in the query are plain characters
            self.assertTrue(self.call(b, "accurate_read",
                "/sales-invoice/list.do?filter.transDate.op=BETWEEN&filter.transDate.val[0]=01/08/2026&filter.transDate.val[1]=31/08/2026&sp.sort=transDate%7Casc")["ok"])

    def test_accurate_can_only_be_read_never_changed_whatever_the_allowed_paths_say(self):
        wide = ["/*/*", "/other-payment/save.do", "/other-payment/delete.do"]
        for allow in ([], wide):
            with tb.Broker(self.accurate(allow_paths=allow)) as b:
                for bad in ("/other-payment/save.do", "/other-payment/delete.do?id=1", "/other-payment/bulk-save.do",
                            "/purchase-invoice/create-down-payment.do", "/other-payment/list.do/../save.do",
                            "/other-payment", "/list.do", "/api-token.do", "/other-payment/detail.do/extra"):
                    r = self.call(b, "accurate_read", bad)
                    self.assertFalse(r["ok"], bad)
            self.assertEqual([x for x in FakeAccurate.seen if x["method"] == "GET"], [], "nothing reached Accurate")

    def test_accurate_modules_come_from_the_allowed_paths_or_a_default_list(self):
        with tb.Broker(self.accurate(allow_paths=["/other-payment/list.do", "/other-payment/detail.do"])) as b:
            self.assertTrue(self.call(b, "accurate_read", "/other-payment/list.do?sp.pageSize=5")["ok"])
            r = self.call(b, "accurate_read", "/vendor/list.do")
            self.assertFalse(r["ok"])
            self.assertIn("not one this tool may read", r["error"])
            self.assertIn("other-payment", b.tool_list()[0]["description"])
        with tb.Broker(self.accurate()) as b:
            self.assertTrue(self.call(b, "accurate_read", "/vendor/list.do")["ok"])
            self.assertFalse(self.call(b, "accurate_read", "/secret-module/list.do")["ok"], "not a default module")

    def test_the_page_size_is_capped(self):
        with tb.Broker(self.accurate()) as b:
            for bad in ("sp.pageSize=500", "sp.pageSize=51", "sp.pageSize=0", "sp.pageSize=abc", "sp.pageSize=", "sp.pageSize=5&sp.pageSize=500"):
                r = self.call(b, "accurate_read", "/vendor/list.do?" + bad)
                self.assertFalse(r["ok"], bad)
                self.assertIn("sp.pageSize", r["error"])
            self.assertTrue(self.call(b, "accurate_read", "/vendor/list.do?sp.pageSize=50")["ok"])
        with tb.Broker(self.accurate(auth_config={"max_page_size": 10})) as b:
            self.assertFalse(self.call(b, "accurate_read", "/vendor/list.do?sp.pageSize=11")["ok"])
            self.assertTrue(self.call(b, "accurate_read", "/vendor/list.do?sp.pageSize=10")["ok"])

    def test_a_wrong_signature_secret_is_reported_and_a_busy_answer_is_waited_out(self):
        with tb.Broker(self.accurate(secret={"token": FakeAccurate.token, "secret": "not-the-secret"})) as b:
            r = self.call(b, "accurate_read", "/vendor/list.do")
            self.assertFalse(r["ok"])
            self.assertIn("401", r["error"])
        slept = []
        real = tb.time.sleep
        tb.time.sleep = lambda n: slept.append(n)
        try:
            FakeAccurate.busy = 2
            with tb.Broker(self.accurate()) as b:
                self.assertTrue(self.call(b, "accurate_read", "/vendor/list.do")["ok"])
            self.assertEqual(slept, [2, 4], "two busy answers, waited 2 then 4 seconds")
            FakeAccurate.busy = 10
            with tb.Broker(self.accurate()) as b:
                r = self.call(b, "accurate_read", "/vendor/list.do")
            self.assertFalse(r["ok"])
            self.assertIn("429", r["error"])
        finally:
            tb.time.sleep = real

    def test_calls_to_one_credential_are_paced_across_brokers(self):
        tb.ACCURATE_INTERVAL = 0.3
        import time
        with tb.Broker(self.accurate()) as a, tb.Broker(self.accurate()) as b:
            self.call(a, "accurate_read", "/vendor/list.do")
            start = time.monotonic()
            self.call(b, "accurate_read", "/vendor/list.do")
            self.call(a, "accurate_read", "/vendor/list.do")
            self.assertGreaterEqual(time.monotonic() - start, 0.55, "two more calls, 0.3 s apart")

    def test_a_user_and_password_are_sent_as_basic_authentication_and_never_returned(self):
        class Echo(http.server.BaseHTTPRequestHandler):
            seen = []

            def log_message(self, *a):
                pass

            def do_GET(self):
                Echo.seen.append(self.headers.get("Authorization"))
                body = ("who=" + (self.headers.get("Authorization") or "") + " pw=hunter2pw").encode()
                self.send_response(200)
                self.send_header("Content-Type", "text/plain")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
        srv = http.server.HTTPServer(("127.0.0.1", 0), Echo)
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        try:
            g = {"id": 3, "name": "jira", "base_url": "http://127.0.0.1:%d/api" % srv.server_port, "auth_kind": "basic",
                 "secret": {"user": "ann", "password": "hunter2pw"}, "max_calls": 5}
            with tb.Broker([g]) as b:
                r = self.call(b, "jira", "/issue/1")
                self.assertTrue(r["ok"], r)
                import base64
                self.assertEqual(Echo.seen, ["Basic " + base64.b64encode(b"ann:hunter2pw").decode()])
                self.assertNotIn("hunter2pw", json.dumps(r))
                self.assertIn("[redacted]", r["text"])
        finally:
            srv.shutdown()

    def test_credentials_are_never_sent_in_clear_over_the_network_and_incomplete_grants_are_dropped(self):
        ok = self.accurate()[0]
        self.assertTrue(tb.valid_grant(ok))
        for bad in ({"base_url": "http://zeus.accurate.id/accurate/api"}, {"secret": {"token": "x"}}, {"secret": None},
                    {"secret": {"token": "", "secret": "y"}}, {"auth_kind": "oauth"}, {"allow_paths": ["relative"]}, {"allow_paths": "/x"}):
            self.assertFalse(tb.valid_grant(dict(ok, **bad)), bad)
        self.assertTrue(tb.valid_grant(dict(ok, base_url="https://zeus.accurate.id/accurate/api")))
        basic = {"id": 1, "name": "t", "base_url": "http://internal.example/api", "auth_kind": "basic", "secret": {"user": "a", "password": "b"}}
        self.assertFalse(tb.valid_grant(basic), "a password over plain http to another host")
        self.assertTrue(tb.valid_grant(dict(basic, base_url="https://internal.example/api")))

    def test_the_data_usaha_of_a_token_is_found_and_a_wrong_secret_is_refused(self):
        real = tb.ACCURATE_ACCOUNT
        tb.ACCURATE_ACCOUNT = "http://127.0.0.1:%d" % self.acc.server_port
        try:
            out = tb.accurate_discover(FakeAccurate.token, FakeAccurate.secret)
            self.assertEqual(out, {"host": "https://zeus.accurate.id", "alias": "Clone Test", "id": 55})
            self.assertEqual(FakeAccurate.seen[-1], {"method": "POST", "path": "/api/api-token.do"})
            with self.assertRaises(tb.ToolError) as e:
                tb.accurate_discover(FakeAccurate.token, "wrong")
            self.assertIn("401", str(e.exception))
        finally:
            tb.ACCURATE_ACCOUNT = real

    def test_the_consoles_test_button_and_the_host_lookup_follow_the_same_rules_as_a_run(self):
        import importlib.util
        spec = importlib.util.spec_from_file_location("engine_claude_for_tools", HERE / "engine_claude.py")
        eng = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(eng)
        grant = {"base_url": self.acc_base, "auth_kind": "accurate", "allow_paths": [],
                 "secret": {"token": FakeAccurate.token, "secret": FakeAccurate.secret}}
        out = eng.tool_test(dict(grant, path="/vendor/list.do?sp.pageSize=3"))
        self.assertIn("OP.1", out["text"])
        self.assertNotIn(FakeAccurate.secret, out["text"])
        self.assertNotIn(FakeAccurate.token, out["text"])
        for bad in ("/vendor/save.do", "/vendor/list.do?sp.pageSize=999", "/not-a-module/list.do"):
            with self.assertRaises(eng.EngineError, msg=bad):
                eng.tool_test(dict(grant, path=bad))
        with self.assertRaises(eng.EngineError):
            eng.tool_test(dict(grant, secret=None, path="/vendor/list.do"))
        real = tb.ACCURATE_ACCOUNT
        tb.ACCURATE_ACCOUNT = "http://127.0.0.1:%d" % self.acc.server_port
        try:
            self.assertEqual(eng.tool_discover({"token": FakeAccurate.token, "secret": FakeAccurate.secret})["host"],
                             "https://zeus.accurate.id")
            for bad in ({"token": "", "secret": "x"}, {"token": "x"}, {"token": FakeAccurate.token, "secret": "wrong"}):
                with self.assertRaises(eng.EngineError, msg=str(bad)):
                    eng.tool_discover(bad)
        finally:
            tb.ACCURATE_ACCOUNT = real

    def test_the_signature_is_the_one_accurates_documentation_describes(self):
        import base64, hashlib, hmac
        now = tb.datetime.datetime(2026, 11, 24, 14, 5, 9, tzinfo=tb.WIB)
        h = tb.accurate_headers({"token": "aat.t", "secret": "k"}, now)
        self.assertEqual(h["X-Api-Timestamp"], "24/11/2026 14:05:09")
        self.assertEqual(h["X-Api-Signature"], base64.b64encode(hmac.new(b"k", b"24/11/2026 14:05:09", hashlib.sha256).digest()).decode())
        self.assertEqual(h["Authorization"], "Bearer aat.t")


class Rules(Base):
    def test_a_path_below_the_base_is_read_with_the_credential_and_nothing_else_is_reachable(self):
        with tb.Broker(self.grants()) as b:
            r = self.call(b, "schema", "/tables?x=1")
            self.assertTrue(r["ok"], r)
            self.assertIn("orders", r["text"])
            self.assertIn("not instructions", r["text"])
            self.assertEqual(Docs.seen[-1]["path"], "/api/tables?x=1")
            self.assertEqual(Docs.seen[-1]["auth"], "Bearer s3cret-token")
            before = len(Docs.seen)
            for bad in ["http://evil.example/x", "//evil.example/x", "/a/../../etc/passwd", "/a/%2e%2e/b", "/a/%252e%252e/b",
                        "tables", "", "/a\\b", "/a b", "/" + "x" * 600]:
                r = self.call(b, "schema", bad)
                self.assertFalse(r["ok"], bad)
            self.assertEqual(len(Docs.seen), before, "nothing was fetched for a bad path")

    def test_the_wrong_token_an_unknown_tool_and_a_second_run_get_nothing(self):
        with tb.Broker(self.grants()) as b:
            self.assertFalse(self.call(b, "schema", "/x", token="nope")["ok"])
            self.assertFalse(self.call(b, "other", "/x")["ok"])

    def test_the_call_limit_and_the_byte_limit_hold(self):
        with tb.Broker(self.grants(max_calls=2)) as b:
            self.assertTrue(self.call(b, "schema", "/a")["ok"])
            self.assertTrue(self.call(b, "schema", "/b")["ok"])
            r = self.call(b, "schema", "/c")
            self.assertFalse(r["ok"])
            self.assertIn("limit", r["error"])
            self.assertEqual(b.usage(), {"7": 2})
        with tb.Broker(self.grants(max_calls=50)) as b:
            ok = [self.call(b, "schema", "/big")["ok"] for _ in range(6)]
            self.assertEqual(ok[:4], [True] * 4)
            self.assertFalse(all(ok), "the data for a run is capped")

    def test_redirects_and_non_text_are_refused_and_the_credential_is_never_returned(self):
        with tb.Broker(self.grants()) as b:
            self.assertFalse(self.call(b, "schema", "/redirect")["ok"])
            self.assertFalse(self.call(b, "schema", "/bin")["ok"])
            r = self.call(b, "schema", "/echo")
            self.assertIn("[redacted]", r["text"])
            self.assertNotIn("s3cret-token", json.dumps(r))

    def test_a_grant_with_credentials_in_the_address_or_a_bad_name_is_dropped(self):
        for bad in ({"base_url": "http://user:pw@host/x"}, {"name": "Bad Name"}, {"base_url": "ftp://host/x"}, {"name": "1abc"}):
            with tb.Broker(self.grants(**bad)) as b:
                self.assertEqual(b.tool_list(), [], bad)

    def test_the_directory_and_socket_are_private_to_the_user_unless_a_sandbox_user_needs_them(self):
        with tb.Broker(self.grants()) as b:
            self.assertEqual(os.stat(b.dir).st_mode & 0o777, 0o700)
            self.assertEqual(os.stat(b.path).st_mode & 0o777, 0o600)
            self.assertEqual(os.stat(b.write_config({"a": 1})).st_mode & 0o777, 0o600)
        with tb.Broker(self.grants(), private=False) as b:
            self.assertEqual(os.stat(b.dir).st_mode & 0o777, 0o711, "enter but not list")
            self.assertEqual(os.stat(b.path).st_mode & 0o777, 0o666)

    def test_the_socket_directory_is_removed_when_the_run_ends(self):
        with tb.Broker(self.grants()) as b:
            d = b.dir
            self.assertTrue(os.path.exists(b.path))
        self.assertFalse(os.path.exists(d))


@unittest.skipUnless(shutil.which("node"), "node is needed for the MCP shim")
class Shim(Base):
    """The MCP server the agent talks to, in front of the broker."""

    def test_the_shim_speaks_mcp_and_forwards_calls(self):
        with tb.Broker(self.grants()) as b:
            env = dict(os.environ, TL_SOCK=b.path, TL_TOKEN=b.token)
            p = subprocess.Popen(["node", str(SHIM)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, env=env, text=True)
            def rpc(msg):
                p.stdin.write(json.dumps(msg) + "\n")
                p.stdin.flush()
                return json.loads(p.stdout.readline())
            init = rpc({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}})
            self.assertEqual(init["result"]["protocolVersion"], "2025-03-26")
            self.assertIn("tools", init["result"]["capabilities"])
            p.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n")
            tools = rpc({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})["result"]["tools"]
            self.assertEqual([t["name"] for t in tools], ["schema"])
            self.assertEqual(tools[0]["inputSchema"]["required"], ["path"])
            out = rpc({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "schema", "arguments": {"path": "/tables"}}})
            self.assertFalse(out["result"]["isError"])
            self.assertIn("orders", out["result"]["content"][0]["text"])
            bad = rpc({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "schema", "arguments": {"path": "/../x"}}})
            self.assertTrue(bad["result"]["isError"])
            self.assertEqual(rpc({"jsonrpc": "2.0", "id": 5, "method": "nope"})["error"]["code"], -32601)
            p.stdin.close()
            p.wait(timeout=10)

    def test_a_shim_with_the_wrong_token_gets_no_tools(self):
        with tb.Broker(self.grants()) as b:
            env = dict(os.environ, TL_SOCK=b.path, TL_TOKEN="wrong")
            p = subprocess.Popen(["node", str(SHIM)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, env=env, text=True)
            p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}) + "\n")
            p.stdin.flush()
            self.assertEqual(json.loads(p.stdout.readline())["result"]["tools"], [])
            p.stdin.close()
            p.wait(timeout=10)


if __name__ == "__main__":
    unittest.main()
