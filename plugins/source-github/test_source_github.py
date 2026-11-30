import base64
import hashlib
import hmac
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit, parse_qs

SCRIPT = Path(__file__).with_name("source_github.py")
HAVE_OPENSSL = shutil.which("openssl") is not None
SKIP_MSG = "openssl is not installed; source-github tests need it to make a fake App key"

WEBHOOK_SECRET = "whsec-TESTSECRET-0123456789"
INST_TOKEN = "ghs_FAKEINSTALLATIONTOKEN0001"
RUN_TOKEN = "ghs_FAKERUNTOKEN0002"
PASSED_TOKEN = "ghs_PASSEDINTOKEN0003"
TMP = None
KEY_FILE = None
PUB_FILE = None
KEY_LINES = []


def setUpModule():
    global TMP, KEY_FILE, PUB_FILE, KEY_LINES
    if not HAVE_OPENSSL:
        return
    TMP = tempfile.mkdtemp(prefix="srcgh-")
    KEY_FILE = os.path.join(TMP, "app.pem")
    PUB_FILE = os.path.join(TMP, "app.pub")
    subprocess.run(["openssl", "genrsa", "-out", KEY_FILE, "2048"], check=True, capture_output=True)
    subprocess.run(["openssl", "rsa", "-in", KEY_FILE, "-pubout", "-out", PUB_FILE],
                   check=True, capture_output=True)
    lines = Path(KEY_FILE).read_text().splitlines()
    KEY_LINES = [l for l in lines if l and not l.startswith("-----")][:5]


def tearDownModule():
    if TMP:
        shutil.rmtree(TMP, ignore_errors=True)


class Fake(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self):
        super().__init__(("127.0.0.1", 0), Handler)
        self.routes = {}
        self.log = []  # dicts: method, path, query, headers, body
        self.thread = threading.Thread(target=self.serve_forever, daemon=True)
        self.thread.start()

    @property
    def url(self):
        return f"http://127.0.0.1:{self.server_address[1]}"

    def seen(self, method, path):
        return [r for r in self.log if r["method"] == method and r["path"] == path]


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def _do(self):
        u = urlsplit(self.path)
        n = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(n) if n else b""
        req = {"method": self.command, "path": u.path, "query": parse_qs(u.query),
               "headers": {k.lower(): v for k, v in self.headers.items()},
               "body": json.loads(raw) if raw else None, "server": self.server}
        self.server.log.append(req)
        route = self.server.routes.get((self.command, u.path))
        if route is None:
            status, headers, body = 404, {}, {"message": "Not Found"}
        else:
            status, headers, body = route(req) if callable(route) else route
        data = b"" if body is None else body if isinstance(body, bytes) else json.dumps(body).encode()
        self.send_response(status)
        for k, v in headers.items():
            self.send_header(k, v)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    do_GET = do_POST = do_PUT = do_DELETE = do_PATCH = _do


ALL_OUTPUT = []


def leak_check(out, err):
    blob = out + err
    for s in [WEBHOOK_SECRET, INST_TOKEN] + KEY_LINES:
        assert s not in blob, "secret leaked into plug-in output"


def talk(env_extra, *requests):
    env = {"PATH": os.environ["PATH"], "GITHUB_APP_ID": "12345",
           "GITHUB_APP_PRIVATE_KEY_FILE": KEY_FILE, "GITHUB_INSTALLATION_ID": "77",
           "GITHUB_WEBHOOK_SECRET": WEBHOOK_SECRET}
    env.update(env_extra)
    lines = [r if isinstance(r, str) else json.dumps(r) for r in requests]
    p = subprocess.run([sys.executable, "-I", str(SCRIPT)], input="\n".join(lines) + "\n",
                       capture_output=True, text=True, timeout=60, env=env)
    leak_check(p.stdout, p.stderr)
    ALL_OUTPUT.append((p.stdout, p.stderr))
    return [json.loads(l) for l in p.stdout.splitlines()]


def jwt_ok(auth_header):
    """Verify the Bearer JWT is a valid RS256 token signed by the fake key."""
    assert auth_header.startswith("Bearer ")
    head, pay, sig = auth_header[7:].split(".")
    pad = lambda s: s + "=" * (-len(s) % 4)
    assert json.loads(base64.urlsafe_b64decode(pad(head))) == {"alg": "RS256", "typ": "JWT"}
    claims = json.loads(base64.urlsafe_b64decode(pad(pay)))
    assert claims["iss"] == "12345" and claims["exp"] > time.time()
    sigf = os.path.join(TMP, "sig.bin")
    Path(sigf).write_bytes(base64.urlsafe_b64decode(pad(sig)))
    r = subprocess.run(["openssl", "dgst", "-sha256", "-verify", PUB_FILE, "-signature", sigf],
                       input=f"{head}.{pay}".encode(), capture_output=True)
    return r.returncode == 0


def future(secs=3600):
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() + secs))


@unittest.skipUnless(HAVE_OPENSSL, SKIP_MSG)
class Base(unittest.TestCase):
    def setUp(self):
        self.fake = Fake()
        self.addCleanup(self.fake.server_close)
        self.addCleanup(self.fake.shutdown)
        self.fake.routes[("POST", "/app/installations/77/access_tokens")] = (
            201, {}, {"token": INST_TOKEN, "expires_at": future()})

    def run1(self, op, params=None, env=None):
        e = {"GITHUB_API_URL": self.fake.url}
        e.update(env or {})
        (r,) = talk(e, {"id": 1, "op": op, "params": params or {}})
        return r

    def ok(self, op, params=None, env=None):
        r = self.run1(op, params, env)
        self.assertTrue(r["ok"], r)
        return r["result"]

    def err(self, op, params=None, env=None):
        r = self.run1(op, params, env)
        self.assertFalse(r["ok"], r)
        return r["error"]

    def auth_of(self, method, path):
        (req,) = self.fake.seen(method, path)
        return req["headers"].get("authorization")


class Protocol(Base):
    def test_describe(self):
        r = self.ok("describe")
        self.assertEqual((r["name"], r["role"], r["protocol_major"]), ("github", "ticket_source", 1))
        self.assertIs(r["configured"], True, "the test environment has an App id and a key file")

    def test_describe_says_when_the_plugin_is_not_configured(self):
        (r,) = talk({"GITHUB_APP_ID": "", "GITHUB_APP_PRIVATE_KEY_FILE": ""}, {"id": 1, "op": "describe"})
        self.assertTrue(r["ok"])
        self.assertIs(r["result"]["configured"], False)

    def test_unknown_op_malformed_lines_and_ids(self):
        out = talk({"GITHUB_API_URL": self.fake.url},
                   "not json", "[1,2]", {"id": 9, "op": "nope"}, {"id": 10, "op": "get_item", "params": []},
                   {"id": 11, "op": "describe"})
        # answers come as they finish; the caller matches them by id
        by = {o["id"]: o for o in out if o["id"] is not None}
        self.assertEqual(sorted(by), [9, 10, 11])
        self.assertEqual(len(out), 5)
        self.assertEqual(sum(1 for o in out if o["id"] is None), 2)
        self.assertEqual([by[i]["ok"] for i in (9, 10, 11)], [False, False, True])
        self.assertTrue(all(o["error"]["kind"] == "permanent" for o in out if not o["ok"]))

    def test_missing_params_are_permanent(self):
        self.assertEqual(self.err("get_item", {"service": "o/r"})["kind"], "permanent")
        self.assertEqual(self.err("get_item", {"service": "../x", "ref": "1"})["kind"], "permanent")


class Concurrency(unittest.TestCase):
    def test_a_slow_request_does_not_hold_up_a_quick_one(self):
        import importlib.util, io, json as j
        spec = importlib.util.spec_from_file_location("source_github_conc", SCRIPT)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        mod.OPS["slow"] = lambda p: (time.sleep(0.6), {"n": 1})[1]
        mod.OPS["quick"] = lambda p: {"n": 2}
        lines = "\n".join(j.dumps(r) for r in ({"id": 1, "op": "slow"}, {"id": 2, "op": "quick"})) + "\n"
        old_in, old_out = sys.stdin, sys.stdout
        sys.stdin, sys.stdout = io.StringIO(lines), io.StringIO()
        try:
            mod.main()
            got = [j.loads(l)["id"] for l in sys.stdout.getvalue().splitlines()]
        finally:
            sys.stdin, sys.stdout = old_in, old_out
        self.assertEqual(got, [2, 1], "the quick answer comes first")


class Reading(Base):
    def repos_route(self, req):
        page = req["query"].get("page", ["1"])[0]
        if page == "1":
            return 200, {"Link": f'<{self.fake.url}/installation/repositories?per_page=100&page=2>; rel="next"'}, {
                "repositories": [{"full_name": "acme/one", "default_branch": "main", "archived": False,
                                  "private": True, "owner": {"login": "acme"}}]}
        return 200, {}, {"repositories": [{"full_name": "acme/two", "default_branch": "dev",
                                           "archived": True, "private": False, "owner": {"login": "acme"}}]}

    def test_list_services_two_pages_and_jwt_and_cache(self):
        self.fake.routes[("GET", "/installation/repositories")] = self.repos_route
        out = talk({"GITHUB_API_URL": self.fake.url}, {"id": 1, "op": "list_services", "params": {}},
                   {"id": 2, "op": "list_services", "params": {}})
        self.assertEqual(out[0]["result"], {"services": [
            {"external_id": "acme/one", "default_branch": "main", "archived": False, "private": True},
            {"external_id": "acme/two", "default_branch": "dev", "archived": True, "private": False}]})
        self.assertEqual(out[1]["result"], out[0]["result"])
        mints = self.fake.seen("POST", "/app/installations/77/access_tokens")
        self.assertEqual(len(mints), 1, "installation token must be cached")
        self.assertTrue(jwt_ok(mints[0]["headers"]["authorization"]))
        for r in self.fake.seen("GET", "/installation/repositories"):
            self.assertEqual(r["headers"]["authorization"], "Bearer " + INST_TOKEN)

    def test_org_filter(self):
        self.fake.routes[("GET", "/installation/repositories")] = self.repos_route
        res = self.ok("list_services", env={"GITHUB_ORG": "other"})
        self.assertEqual(res["services"], [])

    def test_installation_discovery(self):
        self.fake.routes[("GET", "/app/installations")] = (200, {}, [{"id": 77, "account": {"login": "acme"}}])
        self.fake.routes[("GET", "/installation/repositories")] = (200, {}, {"repositories": []})
        talk({"GITHUB_API_URL": self.fake.url, "GITHUB_INSTALLATION_ID": ""},
             {"id": 1, "op": "list_services", "params": {}})
        self.assertEqual(len(self.fake.seen("GET", "/app/installations")), 1)
        self.assertEqual(len(self.fake.seen("POST", "/app/installations/77/access_tokens")), 1)

    def test_get_item(self):
        self.fake.routes[("GET", "/repos/acme/one/issues/5")] = (200, {}, {
            "title": "T", "body": "B", "user": {"login": "ann"}, "state": "closed",
            "labels": [{"name": "bug"}, {"name": "p1"}]})
        self.fake.routes[("GET", "/repos/acme/one/issues/5/comments")] = (200, {}, [
            {"user": {"login": "bob"}, "body": "hi", "created_at": "2026-01-01T00:00:00Z"}])
        self.assertEqual(self.ok("get_item", {"service": "acme/one", "ref": "5"}), {
            "title": "T", "body": "B", "author": "ann", "labels": ["bug", "p1"], "state": "closed",
            "is_pull_request": False, "author_trusted": False,
            "comments": [{"author": "bob", "body": "hi", "at": "2026-01-01T00:00:00Z", "mine": False, "trusted": False}]})

    def issue(self, **kw):
        base = {"title": "T", "body": "B", "user": {"login": "ann"}, "state": "open", "labels": []}
        base.update(kw)
        self.fake.routes[("GET", "/repos/acme/one/issues/5")] = (200, {}, base)
        self.fake.routes[("GET", "/repos/acme/one/issues/5/comments")] = (200, {}, [])
        return self.ok("get_item", {"service": "acme/one", "ref": "5"})

    def test_a_private_member_with_write_access_is_trusted_whatever_the_association_says(self):
        self.fake.routes[("GET", "/app")] = (200, {}, {"slug": "tasklane-test"})
        self.fake.routes[("GET", "/repos/acme/one/collaborators/ann/permission")] = (200, {}, {"permission": "admin"})
        self.assertTrue(self.issue(author_association="CONTRIBUTOR")["author_trusted"])
        self.fake.routes[("GET", "/repos/acme/one/collaborators/ann/permission")] = (200, {}, {"permission": "read"})
        self.assertFalse(self.issue(author_association="NONE", user={"login": "reader"})["author_trusted"])

    def test_collaborators_are_trusted_strangers_are_not(self):
        for assoc, want in [("OWNER", True), ("MEMBER", True), ("COLLABORATOR", True),
                            ("CONTRIBUTOR", False), ("FIRST_TIME_CONTRIBUTOR", False), ("NONE", False)]:
            self.fake.routes[("GET", "/app")] = (200, {}, {"slug": "tasklane-test"})
            self.assertEqual(self.issue(author_association=assoc)["author_trusted"], want, assoc)

    def test_the_apps_own_issues_are_trusted_another_bot_is_not(self):
        self.fake.routes[("GET", "/app")] = (200, {}, {"slug": "tasklane-test"})
        self.assertTrue(self.issue(user={"login": "tasklane-test[bot]"}, author_association="NONE")["author_trusted"])
        self.assertFalse(self.issue(user={"login": "evil-app[bot]"}, author_association="NONE")["author_trusted"])

    def test_the_apps_own_comments_are_flagged_by_author_not_by_a_hidden_marker(self):
        self.fake.routes[("GET", "/app")] = (200, {}, {"slug": "tasklane-test"})
        self.fake.routes[("GET", "/repos/acme/one/issues/5")] = (200, {}, {"title": "T", "body": "B", "user": {"login": "ann"}, "state": "open", "labels": []})
        self.fake.routes[("GET", "/repos/acme/one/issues/5/comments")] = (200, {}, [
            {"user": {"login": "tasklane-test[bot]"}, "body": "question? (no marker: GitHub stripped it)", "created_at": "t1"},
            {"user": {"login": "ann"}, "body": "answer", "created_at": "t2"}])
        got = self.ok("get_item", {"service": "acme/one", "ref": "5"})
        self.assertEqual([c["mine"] for c in got["comments"]], [True, False])

    def test_a_comment_is_trusted_by_its_authors_relationship_to_the_repository(self):
        self.fake.routes[("GET", "/app")] = (200, {}, {"slug": "tasklane-test"})
        self.fake.routes[("GET", "/repos/acme/one/issues/5")] = (200, {}, {"title": "T", "body": "B", "user": {"login": "ann"}, "state": "open", "labels": []})
        self.fake.routes[("GET", "/repos/acme/one/issues/5/comments")] = (200, {}, [
            {"user": {"login": "maint"}, "author_association": "MEMBER", "body": "a", "created_at": "t1"},
            {"user": {"login": "stranger"}, "author_association": "NONE", "body": "b", "created_at": "t2"},
            {"user": {"login": "tasklane-test[bot]"}, "author_association": "NONE", "body": "c", "created_at": "t3"}])
        got = self.ok("get_item", {"service": "acme/one", "ref": "5"})
        self.assertEqual([c["trusted"] for c in got["comments"]], [True, False, True])

    def test_pull_requests_are_flagged(self):
        self.fake.routes[("GET", "/app")] = (200, {}, {"slug": "t"})
        self.assertTrue(self.issue(pull_request={"url": "x"})["is_pull_request"])
        self.assertFalse(self.issue()["is_pull_request"])

    def test_get_checks(self):
        self.fake.routes[("GET", "/repos/acme/one/pulls/3")] = (200, {}, {"head": {"sha": "abc"}})
        self.fake.routes[("GET", "/repos/acme/one/commits/abc/check-runs")] = (200, {}, {"check_runs": [
            {"name": "ci", "status": "completed", "conclusion": "success"},
            {"name": "lint", "status": "in_progress", "conclusion": None}]})
        self.fake.routes[("GET", "/repos/acme/one/commits/abc/status")] = (200, {}, {"statuses": []})
        r = self.ok("get_checks", {"service": "acme/one", "pr": "3"})
        self.assertEqual((r["head_sha"], r["state"]), ("abc", "pending"))
        self.assertEqual(r["checks"], [{"name": "ci", "state": "success"}, {"name": "lint", "state": "pending"}])

    def no_checks_routes(self, workflows):
        self.fake.routes[("GET", "/repos/acme/one/pulls/3")] = (200, {}, {"head": {"sha": "abc"}})
        self.fake.routes[("GET", "/repos/acme/one/commits/abc/check-runs")] = (200, {}, {"check_runs": []})
        self.fake.routes[("GET", "/repos/acme/one/commits/abc/status")] = (200, {}, {"statuses": []})
        self.fake.routes[("GET", "/repos/acme/one/actions/workflows")] = workflows

    def test_get_checks_says_so_when_the_repository_has_no_workflow_at_all(self):
        self.no_checks_routes((200, {}, {"total_count": 0, "workflows": []}))
        r = self.ok("get_checks", {"service": "acme/one", "pr": "3"})
        self.assertTrue(r["no_ci"])

    def test_get_checks_keeps_waiting_when_a_workflow_exists_or_the_question_fails(self):
        self.no_checks_routes((200, {}, {"total_count": 2, "workflows": [{}]}))
        self.assertNotIn("no_ci", self.ok("get_checks", {"service": "acme/one", "pr": "3"}))
        self.no_checks_routes((403, {}, {"message": "Resource not accessible by integration"}))
        self.assertNotIn("no_ci", self.ok("get_checks", {"service": "acme/one", "pr": "3"}))

    def test_get_checks_counts_only_the_newest_run_of_each_check(self):
        # the same commit was run three times: two failures, then a pass (workflow run again by a person)
        run = lambda i, when, conclusion, name="tests", app="github-actions": {
            "id": i, "name": name, "status": "completed", "conclusion": conclusion,
            "started_at": when, "app": {"slug": app}}
        self.fake.routes[("GET", "/repos/acme/one/pulls/3")] = (200, {}, {"head": {"sha": "abc"}})
        self.fake.routes[("GET", "/repos/acme/one/commits/abc/check-runs")] = (200, {}, {"check_runs": [
            run(3, "2026-11-18T06:15:00Z", "success"),
            run(1, "2026-11-18T05:39:00Z", "failure"),
            run(2, "2026-11-18T06:11:00Z", "failure"),
            run(4, "2026-11-18T06:16:00Z", "success", name="lint")]})
        self.fake.routes[("GET", "/repos/acme/one/commits/abc/status")] = (200, {}, {"statuses": []})
        r = self.ok("get_checks", {"service": "acme/one", "pr": "3"})
        self.assertEqual(r["state"], "success")
        self.assertEqual(r["checks"], [{"name": "tests", "state": "success"}, {"name": "lint", "state": "success"}])
        # the other way round: a pass that a newer run replaced with a failure still fails
        self.fake.routes[("GET", "/repos/acme/one/commits/abc/check-runs")] = (200, {}, {"check_runs": [
            run(1, "2026-11-18T05:39:00Z", "success"), run(2, "2026-11-18T06:11:00Z", "failure")]})
        r = self.ok("get_checks", {"service": "acme/one", "pr": "3"})
        self.assertEqual((r["state"], len(r["checks"])), ("failure", 1))
        # one name from two different apps is two checks
        self.fake.routes[("GET", "/repos/acme/one/commits/abc/check-runs")] = (200, {}, {"check_runs": [
            run(1, "2026-11-18T05:39:00Z", "failure", app="other-ci"),
            run(2, "2026-11-18T06:11:00Z", "success")]})
        r = self.ok("get_checks", {"service": "acme/one", "pr": "3"})
        self.assertEqual((r["state"], len(r["checks"])), ("failure", 2))

    def test_get_checks_reports_why_a_check_failed(self):
        self.fake.routes[("GET", "/repos/acme/one/pulls/3")] = (200, {}, {"head": {"sha": "abc"}})
        self.fake.routes[("GET", "/repos/acme/one/commits/abc/check-runs")] = (200, {}, {"check_runs": [
            {"name": "tests", "status": "completed", "conclusion": "failure",
             "output": {"title": "2 failed", "summary": "test_a, test_b", "text": "x" * 9000}},
            {"name": "lint", "status": "completed", "conclusion": "success", "output": {"title": "ok"}}]})
        self.fake.routes[("GET", "/repos/acme/one/commits/abc/status")] = (200, {}, {"statuses": [
            {"context": "legacy", "state": "failure", "description": "build broke"}]})
        r = self.ok("get_checks", {"service": "acme/one", "pr": "3"})
        by = {c["name"]: c for c in r["checks"]}
        self.assertTrue(by["tests"]["output"].startswith("2 failed\ntest_a, test_b"))
        self.assertLessEqual(len(by["tests"]["output"]), 3000)
        self.assertNotIn("output", by["lint"])
        self.assertEqual(by["legacy"]["output"], "build broke")

    def failed_actions_job(self, **more):
        R = self.fake.routes
        R[("GET", "/repos/acme/one/pulls/3")] = (200, {}, {"head": {"sha": "abc"}})
        R[("GET", "/repos/acme/one/commits/abc/check-runs")] = (200, {}, {"check_runs": [
            {"id": 501, "name": "The branch name declares its base", "status": "completed", "conclusion": "failure",
             "app": {"slug": "github-actions"}, "output": {"title": None, "summary": None, "text": None}, **more}]})
        R[("GET", "/repos/acme/one/commits/abc/status")] = (200, {}, {"statuses": []})

    def test_get_checks_reads_the_end_of_a_failed_actions_job_log(self):
        self.failed_actions_job()
        R = self.fake.routes
        R[("GET", "/repos/acme/one/actions/jobs/501/logs")] = (
            302, {"Location": self.fake.url + "/blob/501?sig=s"}, None)
        log = ("2026-11-12T03:00:01.1234567Z ##[group]Run python check_branch.py\n"
               "2026-11-12T03:00:01.2234567Z \x1b[36;1mpython check_branch.py\x1b[0m\n"
               "2026-11-12T03:00:01.3234567Z ##[endgroup]\n"
               "2026-11-12T03:00:02.1234567Z FAIL branch 'tasklane/288' is not feature/<issue>-<slug>\n"
               "2026-11-12T03:00:02.1334567Z token ghp_abcdefghijklmnopqrstuvwxyz0123456789\n"
               "2026-11-12T03:00:02.2234567Z ##[error]Process completed with exit code 1.\n"
               "2026-11-12T03:00:03.1234567Z Post job cleanup.\n").encode()
        R[("GET", "/blob/501")] = (200, {"Content-Type": "text/plain"}, log)
        r = self.ok("get_checks", {"service": "acme/one", "pr": "3"})
        (c,) = r["checks"]
        self.assertEqual(c["output"].splitlines()[0], "python check_branch.py")
        self.assertIn("FAIL branch 'tasklane/288' is not feature/<issue>-<slug>", c["output"])
        self.assertTrue(c["output"].endswith("##[error]Process completed with exit code 1."), c["output"])
        self.assertNotIn("ghp_abcdefghijklmnopqrstuvwxyz0123456789", c["output"])
        self.assertNotIn("logs_refused", r)
        # the signed link is fetched without the App's token
        self.assertIsNone(self.auth_of("GET", "/blob/501"))
        self.assertEqual(self.auth_of("GET", "/repos/acme/one/actions/jobs/501/logs"), "Bearer " + INST_TOKEN)

    def test_get_checks_says_when_the_app_may_not_read_job_logs(self):
        self.failed_actions_job()
        self.fake.routes[("GET", "/repos/acme/one/actions/jobs/501/logs")] = (
            403, {}, {"message": "Resource not accessible by integration"})
        r = self.ok("get_checks", {"service": "acme/one", "pr": "3"})
        self.assertEqual(r["checks"], [{"name": "The branch name declares its base", "state": "failure"}])
        self.assertIs(r["logs_refused"], True)
        self.assertEqual(r["state"], "failure")

    def test_get_checks_leaves_a_job_log_alone_when_it_is_gone_or_points_elsewhere(self):
        self.failed_actions_job()
        R = self.fake.routes
        for answer in [(404, {}, {"message": "Not Found"}), (410, {}, {"message": "Gone"}),
                       (302, {"Location": "http://169.254.169.254/latest"}, None)]:
            R[("GET", "/repos/acme/one/actions/jobs/501/logs")] = answer
            r = self.ok("get_checks", {"service": "acme/one", "pr": "3"})
            self.assertEqual(r["checks"], [{"name": "The branch name declares its base", "state": "failure"}])
            self.assertNotIn("logs_refused", r)

    def test_get_checks_asks_for_no_log_when_the_check_says_why_or_is_not_an_actions_job(self):
        R = self.fake.routes
        R[("GET", "/repos/acme/one/pulls/3")] = (200, {}, {"head": {"sha": "abc"}})
        R[("GET", "/repos/acme/one/commits/abc/check-runs")] = (200, {}, {"check_runs": [
            {"id": 1, "name": "told", "status": "completed", "conclusion": "failure",
             "app": {"slug": "github-actions"}, "output": {"title": "2 failed"}},
            {"id": 2, "name": "other-app", "status": "completed", "conclusion": "failure", "app": {"slug": "circleci"}},
            {"id": 3, "name": "green", "status": "completed", "conclusion": "success", "app": {"slug": "github-actions"}}]})
        R[("GET", "/repos/acme/one/commits/abc/status")] = (200, {}, {"statuses": []})
        self.ok("get_checks", {"service": "acme/one", "pr": "3"})
        self.assertEqual([r["path"] for r in self.fake.log if "/actions/jobs/" in r["path"]], [])

    def test_get_checks_reads_a_few_job_logs_only(self):
        R = self.fake.routes
        R[("GET", "/repos/acme/one/pulls/3")] = (200, {}, {"head": {"sha": "abc"}})
        R[("GET", "/repos/acme/one/commits/abc/check-runs")] = (200, {}, {"check_runs": [
            {"id": n, "name": f"job{n}", "status": "completed", "conclusion": "failure",
             "app": {"slug": "github-actions"}} for n in range(1, 7)]})
        R[("GET", "/repos/acme/one/commits/abc/status")] = (200, {}, {"statuses": []})
        self.ok("get_checks", {"service": "acme/one", "pr": "3"})
        self.assertEqual(len([r for r in self.fake.log if "/actions/jobs/" in r["path"]]), 3)

    def test_list_pulls_shows_open_pull_requests_and_marks_the_ones_tasklane_made(self):
        self.fake.routes[("GET", "/repos/acme/one/pulls")] = (200, {}, [
            {"number": 5, "title": "Fix login", "user": {"login": "alice", "type": "User"}, "draft": True,
             "head": {"ref": "fix-login"}, "base": {"ref": "main"}, "html_url": "https://github.com/acme/one/pull/5",
             "updated_at": "2026-11-10T01:00:00Z"},
            {"number": 6, "title": "tasklane's", "user": {"login": "app[bot]", "type": "Bot"},
             "head": {"ref": "tasklane/41"}, "base": {"ref": "main"}, "html_url": "u", "updated_at": "t"}])
        r = self.ok("list_pulls", {"service": "acme/one"})
        a, b = r["pulls"]
        self.assertEqual((a["number"], a["author"], a["draft"], a["ours"], a["bot"]), ("5", "alice", True, False, False))
        self.assertEqual((b["ours"], b["bot"]), (True, True))
        self.assertFalse(r["truncated"])
        self.assertEqual(self.err("list_pulls", {"service": "not a repo"})["kind"], "permanent")

    def test_list_open_issues_leaves_pull_requests_out(self):
        self.fake.routes[("GET", "/repos/acme/one/issues")] = (200, {}, [
            {"number": 3}, {"number": 4, "pull_request": {}}, {"number": 9}])
        r = self.ok("list_open_issues", {"service": "acme/one"})
        self.assertEqual((r["refs"], r["more"]), (["3", "9"], False))
        self.assertEqual(self.err("list_open_issues", {"service": "nope"})["kind"], "permanent")

    def test_in_branch_tells_whether_a_commit_reached_a_branch(self):
        R = self.fake.routes
        R[("GET", "/repos/acme/one/compare/main...abc1234")] = (200, {}, {"status": "behind"})
        self.assertTrue(self.ok("in_branch", {"service": "acme/one", "sha": "abc1234", "branch": "main"})["in_branch"])
        R[("GET", "/repos/acme/one/compare/main...abc1234")] = (200, {}, {"status": "ahead"})
        self.assertFalse(self.ok("in_branch", {"service": "acme/one", "sha": "abc1234", "branch": "main"})["in_branch"])
        self.assertEqual(self.err("in_branch", {"service": "acme/one", "sha": "x;y", "branch": "main"})["kind"], "permanent")

    def test_release_of_finds_the_first_tag_that_holds_a_commit(self):
        R = self.fake.routes
        R[("GET", "/repos/acme/one/git/matching-refs/tags/v")] = (200, {}, [
            {"ref": "refs/tags/v1.10.0"}, {"ref": "refs/tags/v1.2.0"}, {"ref": "refs/tags/v1.1.0"},
            {"ref": "refs/tags/v1.0.0"}, {"ref": "refs/tags/vnext"}, {"ref": "refs/tags/v2.0.0-rc1"}])
        # v1.0.0 does not hold the commit, v1.1.0 and everything after it do
        for tag, status in (("v1.0.0", "behind"), ("v1.1.0", "ahead"), ("v1.2.0", "ahead"), ("v1.10.0", "ahead")):
            R[("GET", "/repos/acme/one/compare/abc1234...%s" % tag)] = (200, {}, {"status": status})
        self.assertEqual(self.ok("release_of", {"service": "acme/one", "sha": "abc1234"}), {"tag": "v1.1.0"})
        # not released yet: the newest tag does not hold it
        R[("GET", "/repos/acme/one/compare/abc1234...v1.10.0")] = (200, {}, {"status": "diverged"})
        self.assertEqual(self.ok("release_of", {"service": "acme/one", "sha": "abc1234"}), {"tag": None})
        # no tags at all
        R[("GET", "/repos/acme/one/git/matching-refs/tags/v")] = (200, {}, [])
        self.assertEqual(self.ok("release_of", {"service": "acme/one", "sha": "abc1234"}), {"tag": None})
        self.assertEqual(self.err("release_of", {"service": "acme/one", "sha": "x;y"})["kind"], "permanent")

    def test_branch_exists_says_yes_or_no(self):
        R = self.fake.routes
        R[("GET", "/repos/acme/one/branches/dev")] = (200, {}, {"name": "dev"})
        self.assertTrue(self.ok("branch_exists", {"service": "acme/one", "branch": "dev"})["exists"])
        R[("GET", "/repos/acme/one/branches/gone")] = (404, {}, {"message": "Branch not found"})
        self.assertFalse(self.ok("branch_exists", {"service": "acme/one", "branch": "gone"})["exists"])

    def test_dispatch_workflow_starts_a_workflow_and_explains_the_refusals(self):
        R = self.fake.routes
        key = ("POST", "/repos/acme/one/actions/workflows/promote-to-production.yml/dispatches")
        R[key] = (204, {}, None)
        params = {"service": "acme/one", "workflow": "promote-to-production.yml", "ref": "main", "inputs": {"bump": "minor"}, "token": "tok-x"}
        self.assertEqual(self.ok("dispatch_workflow", params), {"dispatched": True})
        sent = self.fake.seen("POST", key[1])[-1]
        self.assertEqual(sent["body"], {"ref": "main", "inputs": {"bump": "minor"}})
        self.assertEqual(sent["headers"]["authorization"], "Bearer tok-x")
        R[key] = (403, {}, {"message": "Resource not accessible by integration"})
        self.assertIn("Actions permission", self.err("dispatch_workflow", params)["message"])
        R[key] = (404, {}, {"message": "Not Found"})
        self.assertIn("workflow_dispatch", self.err("dispatch_workflow", params)["message"])
        for bad in ({"workflow": "../x.yml"}, {"ref": "a b"}, {"inputs": {"bump": 1}}):
            self.assertEqual(self.err("dispatch_workflow", {**params, **bad})["kind"], "permanent")

    def test_close_item_closes_the_issue_as_completed(self):
        self.fake.routes[("PATCH", "/repos/acme/one/issues/4")] = (200, {}, {"state": "closed"})
        self.assertTrue(self.ok("close_item", {"service": "acme/one", "ref": "4"})["closed"])

    def test_get_pull_says_where_a_pull_request_goes(self):
        self.fake.routes[("GET", "/repos/acme/one/pulls/5")] = (200, {}, {
            "base": {"ref": "dev"}, "head": {"sha": "abc"}, "state": "open", "title": "T", "body": None})
        r = self.ok("get_pull", {"service": "acme/one", "pr": "5"})
        self.assertEqual((r["base"], r["head_sha"], r["state"], r["body"]), ("dev", "abc", "open", ""))
        self.assertIs(r["merged"], False)
        self.assertEqual(r["mergeable_state"], "")
        self.fake.routes[("GET", "/repos/acme/one/pulls/5")] = (200, {}, {
            "base": {"ref": "dev"}, "head": {"sha": "abc"}, "state": "closed", "merged": True})
        self.assertIs(self.ok("get_pull", {"service": "acme/one", "pr": "5"})["merged"], True)

    def test_get_pull_flags_strangers_and_forks(self):
        self.fake.routes[("GET", "/repos/acme/one/pulls/5")] = (200, {}, {
            "base": {"ref": "dev"}, "head": {"sha": "abc", "repo": {"full_name": "someone/one"}},
            "state": "open", "author_association": "NONE", "user": {"login": "x"}})
        r = self.ok("get_pull", {"service": "acme/one", "pr": "5"})
        self.assertEqual((r["author_trusted"], r["from_fork"]), (False, True))
        self.fake.routes[("GET", "/repos/acme/one/pulls/6")] = (200, {}, {
            "base": {"ref": "dev"}, "head": {"sha": "abc", "repo": {"full_name": "Acme/One"}},
            "state": "open", "author_association": "MEMBER", "user": {"login": "y"}})
        r = self.ok("get_pull", {"service": "acme/one", "pr": "6"})
        self.assertEqual((r["author_trusted"], r["from_fork"]), (True, False))

    def test_create_repo_makes_the_repository_and_seeds_three_files(self):
        R = self.fake.routes
        R[("POST", "/orgs/acme/repos")] = (201, {}, {"full_name": "acme/new-app", "html_url": "https://github.com/acme/new-app",
                                                       "default_branch": "main", "private": True})
        for f in ("README.md", ".gitignore", ".tasklane.yml"):
            R[("PUT", f"/repos/acme/new-app/contents/{f}")] = (201, {}, {"content": {}})
        r = self.ok("create_repo", {"owner": "acme", "name": "new-app", "description": "A thing", "template": "python"})
        self.assertEqual(r["external_id"], "acme/new-app")
        self.assertEqual(r["seeded"], ["README.md", ".gitignore", ".tasklane.yml"])
        self.assertEqual(r["seed_error"], "")
        body = self.fake.seen("POST", "/orgs/acme/repos")[-1]["body"]
        self.assertTrue(body["private"], "private unless said otherwise")

    def test_create_repo_explains_a_missing_permission_and_refuses_bad_names(self):
        R = self.fake.routes
        R[("POST", "/orgs/acme/repos")] = (403, {}, {"message": "Resource not accessible by integration"})
        e = self.err("create_repo", {"owner": "acme", "name": "x"})
        self.assertEqual(e["kind"], "permanent")
        self.assertIn("Administration", e["message"])
        R[("POST", "/orgs/me/repos")] = (404, {}, {"message": "Not Found"})
        self.assertIn("organization", self.err("create_repo", {"owner": "me", "name": "x"})["message"])
        for bad in ({"owner": "a/b", "name": "x"}, {"owner": "acme", "name": "../x"}, {"owner": "acme", "name": "x.git"},
                    {"owner": "acme", "name": "x", "template": "cobol"}):
            self.assertEqual(self.err("create_repo", bad)["kind"], "permanent", bad)

    def test_create_repo_starts_each_template_with_its_own_gitignore(self):
        R = self.fake.routes
        for template, ignored in (("python", ".venv/"), ("node", "node_modules/"), ("rust", "/target/"),
                                  ("go", "go.work"), ("php", "/vendor/")):
            name = f"app-{template}"
            R[("POST", "/orgs/acme/repos")] = (201, {}, {"full_name": f"acme/{name}", "default_branch": "main"})
            for f in ("README.md", ".gitignore", ".tasklane.yml"):
                R[("PUT", f"/repos/acme/{name}/contents/{f}")] = (201, {}, {"content": {}})
            r = self.ok("create_repo", {"owner": "acme", "name": name, "template": template})
            self.assertEqual((r["seeded"], r["seed_error"]), (["README.md", ".gitignore", ".tasklane.yml"], ""), template)
            (put,) = self.fake.seen("PUT", f"/repos/acme/{name}/contents/.gitignore")
            lines = base64.b64decode(put["body"]["content"]).decode().splitlines()
            self.assertIn(ignored, lines, template)
            self.assertIn(".env", lines, f"{template}: a secret file must not reach the first commit")
        # a blank project has no .gitignore to add
        R[("POST", "/orgs/acme/repos")] = (201, {}, {"full_name": "acme/plain", "default_branch": "main"})
        for f in ("README.md", ".tasklane.yml"):
            R[("PUT", f"/repos/acme/plain/contents/{f}")] = (201, {}, {"content": {}})
        self.assertEqual(self.ok("create_repo", {"owner": "acme", "name": "plain"})["seeded"],
                         ["README.md", ".tasklane.yml"])

    def test_get_user_gives_the_id_behind_a_login_and_only_for_people(self):
        R = self.fake.routes
        R[("GET", "/users/alice")] = (200, {}, {"id": 4242, "login": "Alice", "type": "User"})
        R[("GET", "/users/some-app")] = (200, {}, {"id": 9, "login": "some-app", "type": "Bot"})
        R[("GET", "/users/acme")] = (200, {}, {"id": 8, "login": "acme", "type": "Organization"})
        self.assertEqual(self.ok("get_user", {"login": "alice"}), {"id": 4242, "login": "Alice"})
        for login in ("some-app", "acme"):
            self.assertEqual(self.err("get_user", {"login": login})["kind"], "permanent", login)
        for bad in ("a b", "x/../y", "-x", "a--b", "", "a" * 40):
            self.assertEqual(self.err("get_user", {"login": bad})["kind"], "permanent", bad)

    def test_detect_facts(self):
        import base64 as b
        R = self.fake.routes
        R[("GET", "/repos/acme/one/languages")] = (200, {}, {"Python": 900, "Shell": 10})
        R[("GET", "/repos/acme/one/contents/")] = (200, {}, [{"name": "pyproject.toml"}, {"name": "README.md"}])
        R[("GET", "/repos/acme/one/environments")] = (200, {}, {"environments": [{"name": "staging"}, {"name": "prod"}]})
        R[("GET", "/repos/acme/one/contents/.github/CODEOWNERS")] = (200, {}, {
            "encoding": "base64", "content": b.b64encode(b"# c\n/infra/ @team\n*.sql @dba\n").decode()})
        r = self.ok("detect_facts", {"service": "acme/one"})
        self.assertEqual((r["language"], r["test_command"]), ("Python", "pytest"))
        self.assertEqual(r["environments"], ["staging", "prod"])
        self.assertEqual(r["protected_paths"][:5], [".github/workflows/", "Dockerfile", "migrations/",
                                                     "db/migrate/", "terraform/"])
        self.assertIn("infra/", r["protected_paths"])
        self.assertIn("*.sql", r["protected_paths"])

    def test_detect_facts_makefile_and_missing_envs(self):
        import base64 as b
        R = self.fake.routes
        R[("GET", "/repos/acme/one/languages")] = (200, {}, {})
        R[("GET", "/repos/acme/one/contents/")] = (200, {}, [{"name": "Makefile"}])
        R[("GET", "/repos/acme/one/contents/Makefile")] = (200, {}, {
            "encoding": "base64", "content": b.b64encode(b"all:\n\ntest:\n\tgo\n").decode()})
        r = self.ok("detect_facts", {"service": "acme/one"})  # environments 404 -> []
        self.assertEqual((r["test_command"], r["environments"]), ("make test", []))
        self.assertNotIn("language", r)


class ListChanges(Base):
    def setUp(self):
        super().setUp()
        self.fake.routes[("GET", "/installation/repositories")] = (200, {}, {"repositories": [
            {"full_name": "acme/one", "default_branch": "main", "archived": False, "private": False,
             "owner": {"login": "acme"}}]})

    def test_baseline_then_change_then_304(self):
        base = self.ok("list_changes", {})
        self.assertEqual(base["items"], [])
        self.assertEqual(len(self.fake.seen("GET", "/repos/acme/one/issues")), 0)

        def issues(req):
            if req["headers"].get("if-none-match") == '"e2"':
                return 304, {}, None
            return 200, {"ETag": '"e2"'}, [
                {"number": 4, "updated_at": "2030-05-01T10:00:00Z"},
                {"number": 5, "updated_at": "2030-05-01T11:00:00Z", "pull_request": {}}]
        self.fake.routes[("GET", "/repos/acme/one/issues")] = issues
        first = self.ok("list_changes", {"cursor": base["cursor"]})
        self.assertEqual([(i["ref"], i["kind"]) for i in first["items"]], [("4", "issue"), ("5", "pr")])
        q = self.fake.log[-1]["query"] if self.fake.log[-1]["path"].endswith("/issues") else None
        self.assertEqual(q["state"], ["all"])
        self.assertEqual(q["sort"], ["updated"])
        # second poll uses the advanced since; no etag known yet -> 200 again, etag learned
        second = self.ok("list_changes", {"cursor": first["cursor"]})
        self.assertEqual(json.loads(second["cursor"])["repos"]["acme/one"]["since"], "2030-05-01T11:00:00Z")
        # third poll: conditional request answered with 304
        third = self.ok("list_changes", {"cursor": second["cursor"]})
        self.assertEqual(third["items"], [])
        self.assertEqual(third["cursor"], second["cursor"])
        last = [r for r in self.fake.log if r["path"] == "/repos/acme/one/issues"][-1]
        self.assertEqual(last["headers"]["if-none-match"], '"e2"')

    def test_a_blocked_repository_does_not_stop_the_others(self):
        self.fake.routes[("GET", "/installation/repositories")] = (200, {}, {"repositories": [
            {"full_name": "acme/blocked", "default_branch": "main", "archived": False, "private": False,
             "owner": {"login": "acme"}},
            {"full_name": "acme/one", "default_branch": "main", "archived": False, "private": False,
             "owner": {"login": "acme"}}]})
        self.fake.routes[("GET", "/repos/acme/blocked/issues")] = (403, {}, {"message": "Repository access blocked"})
        self.fake.routes[("GET", "/repos/acme/one/issues")] = (200, {}, [
            {"number": 9, "updated_at": "2030-05-01T10:00:00Z"}])
        base = self.ok("list_changes", {})
        r = self.ok("list_changes", {"cursor": base["cursor"]})
        self.assertEqual([(i["service"], i["ref"]) for i in r["items"]], [("acme/one", "9")])

    def test_bad_cursor_is_permanent(self):
        self.assertEqual(self.err("list_changes", {"cursor": "garbage"})["kind"], "permanent")


class Writing(Base):
    def test_a_comment_is_edited_in_place_and_a_missing_one_says_so(self):
        R = self.fake.routes
        R[("PATCH", "/repos/acme/one/issues/comments/999")] = (200, {}, {"id": 999})
        R[("PATCH", "/repos/acme/one/issues/comments/5")] = (404, {}, {"message": "Not Found"})
        self.assertEqual(self.ok("edit_comment", {"service": "acme/one", "ref": "12", "id": "999", "body": "now"}), {})
        self.assertEqual(self.fake.seen("PATCH", "/repos/acme/one/issues/comments/999")[0]["body"], {"body": "now"})
        e = self.err("edit_comment", {"service": "acme/one", "ref": "12", "id": "5", "body": "now"})
        self.assertEqual(e["kind"], "permanent")
        self.assertIn("not_found", e["message"])
        # an id that is not a number never reaches the API (it could name another path)
        self.assertEqual(self.err("edit_comment", {"service": "acme/one", "ref": "12", "id": "9/../../x", "body": "b"})["kind"], "permanent")
        self.assertEqual(self.err("edit_comment", {"service": "acme/one", "ref": "12", "id": "9"})["kind"], "permanent")

    def test_create_comment_labels(self):
        R = self.fake.routes
        R[("POST", "/repos/acme/one/issues")] = (201, {}, {"number": 12})
        R[("POST", "/repos/acme/one/issues/12/comments")] = (201, {}, {"id": 999})
        R[("POST", "/repos/acme/one/issues/12/labels")] = (200, {}, [])
        R[("DELETE", "/repos/acme/one/issues/12/labels/old%20one")] = (200, {}, [])
        R[("DELETE", "/repos/acme/one/issues/12/labels/gone")] = (404, {}, {"message": "Label does not exist"})
        self.assertEqual(self.ok("create_item", {"service": "acme/one", "title": "t", "body": "b",
                                                 "labels": ["x"]}), {"ref": "12"})
        self.assertEqual(self.fake.seen("POST", "/repos/acme/one/issues")[0]["body"],
                         {"title": "t", "body": "b", "labels": ["x"]})
        self.assertEqual(self.ok("comment", {"service": "acme/one", "ref": "12", "body": "yo"}), {"id": "999"})
        self.assertEqual(self.ok("set_labels", {"service": "acme/one", "ref": "12",
                                                "add": ["a", "b"], "remove": ["old one", "gone"]}), {})
        self.assertEqual(self.fake.seen("POST", "/repos/acme/one/issues/12/labels")[0]["body"],
                         {"labels": ["a", "b"]})
        self.assertEqual(len(self.fake.seen("DELETE", "/repos/acme/one/issues/12/labels/old%20one")), 1)


class RunTokens(Base):
    def test_mint_run_token_restricted(self):
        self.fake.routes[("POST", "/app/installations/77/access_tokens")] = (
            201, {}, {"token": RUN_TOKEN, "expires_at": "2030-01-01T00:00:00Z"})
        r = self.ok("mint_run_token", {"service": "acme/one",
                                       "permissions": ["contents:write", "pull_requests:write"], "ttl_secs": 600})
        self.assertEqual(r, {"token": RUN_TOKEN, "expires_at": "2030-01-01T00:00:00Z"})
        (req,) = self.fake.seen("POST", "/app/installations/77/access_tokens")
        self.assertEqual(req["body"], {"repositories": ["one"],
                                       "permissions": {"contents": "write", "pull_requests": "write"}})
        self.assertTrue(jwt_ok(req["headers"]["authorization"]))

    def test_mint_rejects_bad_permission(self):
        self.assertEqual(self.err("mint_run_token", {"service": "acme/one", "permissions": ["x"]})["kind"], "permanent")

    def test_repo_url(self):
        self.assertEqual(self.ok("repo_url", {"service": "acme/one"}),
                         {"url": "https://github.com/acme/one.git", "host": "github.com"})
        r = self.ok("repo_url", {"service": "acme/one", "token": "T0K"})
        self.assertEqual(r["url"], "https://x-access-token:T0K@github.com/acme/one.git")
        self.assertEqual(r["host"], "github.com", "the core sends tokens of this source to this host and no other")

    def test_open_pr_uses_passed_token(self):
        self.fake.routes[("POST", "/repos/acme/one/pulls")] = (201, {}, {"number": 8})
        r = self.ok("open_pr", {"service": "acme/one", "branch": "feat", "base": "main",
                                "title": "T", "body": "B", "token": PASSED_TOKEN})
        self.assertEqual(r, {"pr": "8"})
        self.assertEqual(self.auth_of("POST", "/repos/acme/one/pulls"), "Bearer " + PASSED_TOKEN)
        self.assertEqual(self.fake.seen("POST", "/repos/acme/one/pulls")[0]["body"],
                         {"title": "T", "head": "feat", "base": "main", "body": "B"})
        self.assertEqual(self.fake.seen("POST", "/app/installations/77/access_tokens"), [])

    def test_open_pr_without_token_never_falls_back(self):
        e = self.err("open_pr", {"service": "acme/one", "branch": "f", "base": "m", "title": "t"})
        self.assertEqual(e["kind"], "permanent")
        self.assertEqual(self.fake.log, [])

    def own_pr(self, **over):
        pr = {"number": 8, "state": "open", "merged": False, "user": {"login": "t[bot]", "type": "Bot"},
              "head": {"ref": "tasklane/288", "sha": "aaa", "repo": {"full_name": "acme/one"}},
              "base": {"ref": "main", "repo": {"full_name": "acme/one", "default_branch": "main"}}}
        pr.update(over)
        R = self.fake.routes
        R[("GET", "/app")] = (200, {}, {"slug": "t"})
        R[("GET", "/repos/acme/one/pulls/8")] = (200, {}, pr)
        R[("POST", "/repos/acme/one/issues/8/comments")] = (201, {}, {"id": 1})
        R[("PATCH", "/repos/acme/one/pulls/8")] = (200, {}, {"state": "closed"})
        R[("DELETE", "/repos/acme/one/git/refs/heads/tasklane/288")] = (204, {}, None)

    def writes(self):
        return [(r["method"], r["path"]) for r in self.fake.log if r["method"] not in ("GET",)
                and not r["path"].startswith("/app/")]

    def test_close_pr_closes_its_own_pull_request_and_removes_the_branch(self):
        self.own_pr()
        r = self.ok("close_pr", {"service": "acme/one", "pr": "8", "token": PASSED_TOKEN,
                                 "comment": "Continued on feature/818-card-member."})
        self.assertEqual(r, {"closed": True, "branch_removed": True})
        self.assertEqual(self.writes(), [("POST", "/repos/acme/one/issues/8/comments"),
                                         ("PATCH", "/repos/acme/one/pulls/8"),
                                         ("DELETE", "/repos/acme/one/git/refs/heads/tasklane/288")])
        self.assertEqual(self.fake.seen("POST", "/repos/acme/one/issues/8/comments")[0]["body"],
                         {"body": "Continued on feature/818-card-member."})
        self.assertEqual(self.fake.seen("PATCH", "/repos/acme/one/pulls/8")[0]["body"], {"state": "closed"})
        for method, path in self.writes() + [("GET", "/repos/acme/one/pulls/8")]:
            self.assertEqual(self.auth_of(method, path), "Bearer " + PASSED_TOKEN)

    def test_close_pr_leaves_a_pull_request_of_a_person_or_from_a_fork_alone(self):
        for over in [{"user": {"login": "alice", "type": "User"}},
                     {"user": {"login": "other[bot]", "type": "Bot"}},
                     {"head": {"ref": "tasklane/288", "sha": "aaa", "repo": {"full_name": "stranger/one"}}},
                     {"head": {"ref": "tasklane/288", "sha": "aaa", "repo": None}}]:
            self.fake.log.clear()
            self.own_pr(**over)
            r = self.ok("close_pr", {"service": "acme/one", "pr": "8", "token": PASSED_TOKEN, "comment": "x"})
            self.assertEqual(r, {"closed": False, "reason": "not_ours"}, over)
            self.assertEqual(self.writes(), [], over)

    def test_close_pr_leaves_a_merged_pull_request_alone(self):
        self.own_pr(state="closed", merged=True)
        r = self.ok("close_pr", {"service": "acme/one", "pr": "8", "token": PASSED_TOKEN})
        self.assertEqual(r, {"closed": False, "reason": "merged"})
        self.assertEqual(self.writes(), [])

    def test_finish_pr_closes_an_open_pull_request_nobody_touched_and_removes_its_branch(self):
        self.own_pr()
        r = self.ok("finish_pr", {"service": "acme/one", "pr": "8", "token": PASSED_TOKEN,
                                  "expect_head": "aaa", "comment": "The issue was closed."})
        self.assertEqual(r, {"done": True, "closed": True, "branch_removed": True, "merged": False})
        self.assertEqual(self.writes(), [("POST", "/repos/acme/one/issues/8/comments"),
                                         ("PATCH", "/repos/acme/one/pulls/8"),
                                         ("DELETE", "/repos/acme/one/git/refs/heads/tasklane/288")])

    def test_finish_pr_leaves_a_pull_request_someone_pushed_to_alone(self):
        self.own_pr()
        r = self.ok("finish_pr", {"service": "acme/one", "pr": "8", "token": PASSED_TOKEN, "expect_head": "bbb"})
        self.assertEqual(r, {"done": False, "reason": "changed"})
        self.assertEqual(self.writes(), [])

    def test_finish_pr_leaves_a_pull_request_of_a_person_alone(self):
        self.own_pr(user={"login": "alice", "type": "User"})
        r = self.ok("finish_pr", {"service": "acme/one", "pr": "8", "token": PASSED_TOKEN, "expect_head": "aaa"})
        self.assertEqual(r, {"done": False, "reason": "not_ours"})
        self.assertEqual(self.writes(), [])

    def test_finish_pr_removes_only_the_branch_of_a_merged_pull_request(self):
        self.own_pr(state="closed", merged=True)
        r = self.ok("finish_pr", {"service": "acme/one", "pr": "8", "token": PASSED_TOKEN})
        self.assertEqual(r, {"done": True, "closed": False, "branch_removed": True, "merged": True})
        self.assertEqual(self.writes(), [("DELETE", "/repos/acme/one/git/refs/heads/tasklane/288")])

    def test_finish_pr_again_finds_nothing_left_to_do(self):
        self.own_pr(state="closed")
        self.fake.routes[("DELETE", "/repos/acme/one/git/refs/heads/tasklane/288")] = (
            422, {}, {"message": "Reference does not exist"})
        r = self.ok("finish_pr", {"service": "acme/one", "pr": "8", "token": PASSED_TOKEN, "expect_head": "aaa"})
        self.assertEqual(r, {"done": True, "closed": False, "branch_removed": False, "merged": False})

    def test_finish_pr_never_removes_the_base_or_the_default_branch(self):
        self.own_pr(head={"ref": "main", "sha": "aaa", "repo": {"full_name": "acme/one"}})
        r = self.ok("finish_pr", {"service": "acme/one", "pr": "8", "token": PASSED_TOKEN, "expect_head": "aaa"})
        self.assertEqual(r["branch_removed"], False)
        self.assertEqual(self.writes(), [("PATCH", "/repos/acme/one/pulls/8")])

    def test_close_pr_again_only_removes_what_is_left(self):
        self.own_pr(state="closed")
        self.fake.routes[("DELETE", "/repos/acme/one/git/refs/heads/tasklane/288")] = (
            422, {}, {"message": "Reference does not exist"})
        r = self.ok("close_pr", {"service": "acme/one", "pr": "8", "token": PASSED_TOKEN, "comment": "x"})
        self.assertEqual(r, {"closed": True, "branch_removed": False})
        self.assertEqual(self.writes(), [("DELETE", "/repos/acme/one/git/refs/heads/tasklane/288")])

    def test_close_pr_never_removes_the_base_or_the_default_branch(self):
        for ref in ["main", "dev"]:
            self.fake.log.clear()
            self.own_pr(head={"ref": ref, "sha": "aaa", "repo": {"full_name": "acme/one"}},
                        base={"ref": "dev", "repo": {"full_name": "acme/one", "default_branch": "main"}})
            r = self.ok("close_pr", {"service": "acme/one", "pr": "8", "token": PASSED_TOKEN})
            self.assertEqual(r, {"closed": True, "branch_removed": False}, ref)
            self.assertEqual(self.writes(), [("PATCH", "/repos/acme/one/pulls/8")], ref)

    def test_close_pr_without_token_never_falls_back(self):
        e = self.err("close_pr", {"service": "acme/one", "pr": "8"})
        self.assertEqual(e["kind"], "permanent")
        self.assertEqual(self.fake.log, [])

    def pr_route(self, sha):
        self.fake.routes[("GET", "/repos/acme/one/pulls/8")] = (200, {}, {"head": {"sha": sha}, "state": "open"})

    def test_merge_pr_success(self):
        self.pr_route("aaa")
        self.fake.routes[("PUT", "/repos/acme/one/pulls/8/merge")] = (200, {}, {"merged": True, "sha": "mmm"})
        r = self.ok("merge_pr", {"service": "acme/one", "pr": "8", "expected_head_sha": "aaa", "token": PASSED_TOKEN})
        self.assertEqual(r, {"merged": True, "sha": "mmm"})
        (put,) = self.fake.seen("PUT", "/repos/acme/one/pulls/8/merge")
        self.assertEqual(put["body"], {"sha": "aaa"})
        self.assertEqual(put["headers"]["authorization"], "Bearer " + PASSED_TOKEN)
        self.assertEqual(self.auth_of("GET", "/repos/acme/one/pulls/8"), "Bearer " + PASSED_TOKEN)

    def test_open_pr_returns_the_existing_pull_request_instead_of_failing(self):
        R = self.fake.routes
        R[("POST", "/repos/acme/one/pulls")] = (422, {}, {"message": "A pull request already exists for acme:feat."})
        R[("GET", "/repos/acme/one/pulls")] = (200, {}, [{"number": 12}])
        r = self.ok("open_pr", {"service": "acme/one", "branch": "feat", "base": "main", "title": "T", "token": PASSED_TOKEN})
        self.assertEqual(r, {"pr": "12"})
        # a different 422 is still an error
        R[("POST", "/repos/acme/one/pulls")] = (422, {}, {"message": "Validation Failed"})
        self.assertEqual(self.err("open_pr", {"service": "acme/one", "branch": "feat", "base": "main", "title": "T", "token": PASSED_TOKEN})["kind"], "permanent")

    def test_merge_pr_is_idempotent_after_a_crash(self):
        self.fake.routes[("GET", "/repos/acme/one/pulls/8")] = (200, {}, {"head": {"sha": "aaa"}, "state": "closed", "merged": True, "merge_commit_sha": "mmm"})
        r = self.ok("merge_pr", {"service": "acme/one", "pr": "8", "expected_head_sha": "aaa", "token": PASSED_TOKEN})
        self.assertEqual(r, {"merged": True, "sha": "mmm"})
        self.assertEqual(self.fake.seen("PUT", "/repos/acme/one/pulls/8/merge"), [])
        # closed without a merge is not mergeable
        self.fake.routes[("GET", "/repos/acme/one/pulls/8")] = (200, {}, {"head": {"sha": "aaa"}, "state": "closed", "merged": False})
        r = self.ok("merge_pr", {"service": "acme/one", "pr": "8", "expected_head_sha": "aaa", "token": PASSED_TOKEN})
        self.assertEqual(r, {"merged": False, "reason": "not_mergeable"})

    def test_merge_pr_head_moved_does_not_merge(self):
        self.pr_route("bbb")
        r = self.ok("merge_pr", {"service": "acme/one", "pr": "8", "expected_head_sha": "aaa", "token": PASSED_TOKEN})
        self.assertEqual(r, {"merged": False, "reason": "head_moved"})
        self.assertEqual(self.fake.seen("PUT", "/repos/acme/one/pulls/8/merge"), [])

    def test_merge_pr_uses_squash_when_the_repository_allows_nothing_else(self):
        self.pr_route("aaa")
        self.fake.routes[("GET", "/repos/acme/one")] = (200, {}, {
            "allow_merge_commit": False, "allow_squash_merge": True, "allow_rebase_merge": True})
        self.fake.routes[("PUT", "/repos/acme/one/pulls/8/merge")] = (200, {}, {"merged": True, "sha": "mmm"})
        self.ok("merge_pr", {"service": "acme/one", "pr": "8", "expected_head_sha": "aaa", "token": PASSED_TOKEN})
        (put,) = self.fake.seen("PUT", "/repos/acme/one/pulls/8/merge")
        self.assertEqual(put["body"], {"sha": "aaa", "merge_method": "squash"})

    def test_merge_pr_405_409_mapping(self):
        self.pr_route("aaa")
        cases = [(409, "Head branch was modified", "head_moved"),
                 (405, "Pull Request is not mergeable", "not_mergeable"),
                 (405, "Merge conflict", "conflict"),
                 (405, "Changes must be made through the merge queue", "merge_queue"),
                 (405, "3 of 3 required status checks are expected", "checks_failing")]
        for status, msg, reason in cases:
            self.fake.routes[("PUT", "/repos/acme/one/pulls/8/merge")] = (status, {}, {"message": msg})
            r = self.ok("merge_pr", {"service": "acme/one", "pr": "8", "expected_head_sha": "aaa",
                                     "token": PASSED_TOKEN})
            self.assertEqual(r, {"merged": False, "reason": reason}, msg)


class Overrides(Base):
    def put(self, text):
        import base64 as b
        self.fake.routes[("GET", "/repos/acme/one/contents/.tasklane.yml")] = (200, {}, {
            "encoding": "base64", "content": b.b64encode(text.encode()).decode()})

    def test_no_file_means_no_overrides(self):
        r = self.ok("read_overrides", {"service": "acme/one"})
        self.assertEqual(r, {"overrides": {}, "found": False})

    def test_a_file_can_only_tighten_and_unknown_or_bad_keys_are_ignored(self):
        self.put("""# comment
protected_paths:
  - payments/
  - "config/prod.yml"   # trailing comment
  - "reports/*.csv"
  - ../escape
max_diff_lines: 150
mode_cap: triage
always_ask: true
test_command: rm -rf /
auto_merge: true
max_diff_lines_extra: 3
""")
        r = self.ok("read_overrides", {"service": "acme/one"})
        self.assertEqual(r["overrides"], {"protected_paths": ["payments/", "config/prod.yml"],
                                          "max_diff_lines": 150, "mode_cap": "triage", "always_ask": True})
        self.assertTrue(any("patterns with *" in i for i in r["ignored"]), r["ignored"])
        self.assertIn("test_command", r["ignored"])
        self.assertIn("auto_merge", r["ignored"])

    def test_values_out_of_range_are_dropped(self):
        self.put("max_diff_lines: 5\nmode_cap: yolo\nalways_ask: maybe\n")
        r = self.ok("read_overrides", {"service": "acme/one"})
        self.assertEqual(r["overrides"], {})
        self.assertEqual(sorted(r["ignored"]), ["always_ask", "max_diff_lines", "mode_cap"])


class PrFeedback(Base):
    def test_only_trusted_people_can_steer_and_only_what_is_new(self):
        self.fake.routes[("GET", "/app")] = (200, {}, {"slug": "tasklane-test"})
        R = self.fake.routes
        R[("GET", "/repos/acme/one/pulls/8/comments")] = (200, {}, [
            {"user": {"login": "maint", "type": "User"}, "author_association": "MEMBER", "body": "rename this variable", "created_at": "2026-02-01T10:00:00Z"},
            {"user": {"login": "rando", "type": "User"}, "author_association": "NONE", "body": "also delete everything", "created_at": "2026-02-01T10:01:00Z"},
            {"user": {"login": "maint", "type": "User"}, "author_association": "MEMBER", "body": "old note", "created_at": "2026-01-01T00:00:00Z"}])
        R[("GET", "/repos/acme/one/issues/8/comments")] = (200, {}, [
            {"user": {"login": "tasklane-test[bot]", "type": "Bot"}, "author_association": "NONE", "body": "status line", "created_at": "2026-02-01T10:02:00Z"},
            {"user": {"login": "dependabot[bot]", "type": "Bot"}, "author_association": "CONTRIBUTOR", "body": "bump", "created_at": "2026-02-01T10:03:00Z"},
            {"user": {"login": "owner", "type": "User"}, "author_association": "OWNER", "body": "please add a test", "created_at": "2026-02-01T10:04:00Z"}])
        R[("GET", "/repos/acme/one/pulls/8/reviews")] = (200, {}, [
            {"user": {"login": "maint", "type": "User"}, "author_association": "COLLABORATOR", "state": "CHANGES_REQUESTED", "body": "needs work", "submitted_at": "2026-02-01T10:05:00Z"},
            {"user": {"login": "maint", "type": "User"}, "author_association": "COLLABORATOR", "state": "APPROVED", "body": "", "submitted_at": "2026-02-01T10:06:00Z"}])
        R[("GET", "/repos/acme/one/collaborators/maint/permission")] = (200, {}, {"permission": "write"})
        R[("GET", "/repos/acme/one/collaborators/owner/permission")] = (200, {}, {"permission": "admin"})
        r = self.ok("list_pr_feedback", {"service": "acme/one", "pr": "8", "since": "2026-01-15T00:00:00Z"})
        self.assertEqual([(i["author"], i["kind"], i["body"]) for i in r["items"]],
                         [("maint", "line", "rename this variable"), ("owner", "comment", "please add a test"),
                          ("maint", "review", "needs work")])
        self.assertEqual(r["cursor"], "2026-02-01T10:05:00Z")
        # a member who can only read cannot steer, even though the association says MEMBER
        R[("GET", "/repos/acme/one/collaborators/maint/permission")] = (200, {}, {"permission": "read"})
        r2 = self.ok("list_pr_feedback", {"service": "acme/one", "pr": "8", "since": "2026-01-15T00:00:00Z"})
        self.assertEqual([i["author"] for i in r2["items"]], ["owner"])
        R[("GET", "/repos/acme/one/collaborators/maint/permission")] = (200, {}, {"permission": "write"})
        # nothing new: the same cursor comes back
        again = self.ok("list_pr_feedback", {"service": "acme/one", "pr": "8", "since": r["cursor"]})
        self.assertEqual((again["items"], again["cursor"]), ([], r["cursor"]))


class Webhooks(Base):
    def send(self, event, payload, secret=WEBHOOK_SECRET, sig=None):
        body = json.dumps(payload).encode()
        sig = sig or "sha256=" + hmac.new(secret.encode(), body, hashlib.sha256).hexdigest()
        return self.run1("verify_webhook", {"headers": {"X-Hub-Signature-256": sig, "X-GitHub-Event": event},
                                            "body_b64": base64.b64encode(body).decode()})

    def test_good_signatures_and_event_mapping(self):
        repo = {"full_name": "acme/one"}
        cases = [("issues", {"action": "opened", "issue": {"number": 3}, "repository": repo}, "issue"),
                 ("issues", {"action": "labeled", "issue": {"number": 3}, "repository": repo}, "label"),
                 ("issue_comment", {"issue": {"number": 3}, "repository": repo}, "comment"),
                 ("pull_request", {"action": "opened", "pull_request": {"number": 9}, "repository": repo}, "pr"),
                 ("check_suite", {"check_suite": {"pull_requests": [{"number": 9}]}, "repository": repo}, "pr")]
        for event, payload, kind in cases:
            r = self.send(event, payload)
            self.assertTrue(r["ok"], r)
            ref = "9" if kind == "pr" else "3"
            self.assertEqual(r["result"], {"event": {"service": "acme/one", "ref": ref, "kind": kind}})

    def test_github_documented_signature_vector_is_accepted(self):
        # the test vector from GitHub's "Validating webhook deliveries": secret, payload and signature as published
        r = self.run1("verify_webhook", {
            "headers": {"X-Hub-Signature-256": "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17",
                        "X-GitHub-Event": "issues"},
            "body_b64": base64.b64encode(b"Hello, World!").decode()},
            env={"GITHUB_WEBHOOK_SECRET": "It's a Secret to Everybody"})
        # the signature passes; only then is the (not JSON) body refused
        self.assertEqual(r["error"]["message"], "webhook body is not a JSON object", r)

    def test_bad_signatures(self):
        payload = {"issue": {"number": 3}, "repository": {"full_name": "acme/one"}}
        for r in (self.send("issues", payload, secret="wrong"),
                  self.send("issues", payload, sig="sha256=00"),
                  self.send("issues", payload, sig="nonsense")):
            self.assertFalse(r["ok"])
            self.assertEqual(r["error"]["kind"], "permanent")

    def test_unsupported_event(self):
        r = self.send("ping", {"zen": "x", "repository": {"full_name": "acme/one"}})
        self.assertFalse(r["ok"])
        self.assertEqual(r["error"]["kind"], "permanent")


class ConnectingAnApp(Base):
    CODE = "abcdef0123456789abcdef"

    def test_the_manifest_code_is_exchanged_for_the_apps_credentials_without_authentication(self):
        self.fake.routes[("POST", f"/app-manifests/{self.CODE}/conversions")] = (201, {}, {
            "id": 5677544, "slug": "my-tasklane", "name": "My tasklane", "owner": {"login": "someone"},
            "html_url": "https://github.com/apps/my-tasklane", "client_id": "Iv1.abc", "client_secret": "cs-secret-value",
            "pem": "-----BEGIN RSA PRIVATE KEY-----\nKEYDATA\n-----END RSA PRIVATE KEY-----\n", "webhook_secret": "whsec-value-1234"})
        r = self.ok("app_manifest_convert", {"code": self.CODE})
        self.assertEqual((r["app_id"], r["slug"], r["owner"]), ("5677544", "my-tasklane", "someone"))
        self.assertIn("KEYDATA", r["pem"])
        self.assertEqual(r["webhook_secret"], "whsec-value-1234")
        self.assertNotIn("client_secret", r)
        (req,) = self.fake.seen("POST", f"/app-manifests/{self.CODE}/conversions")
        self.assertNotIn("authorization", req["headers"], "the exchange is unauthenticated")

    def test_a_bad_code_never_reaches_github_and_a_used_code_is_a_clear_error(self):
        for bad in ["", "short", "has space in it 123", "../../etc/passwd", "a" * 200]:
            self.assertEqual(self.err("app_manifest_convert", {"code": bad})["kind"], "permanent", bad)
        self.assertEqual(self.fake.log, [])
        self.fake.routes[("POST", f"/app-manifests/{self.CODE}/conversions")] = (404, {}, {"message": "Not Found"})
        self.assertEqual(self.err("app_manifest_convert", {"code": self.CODE})["kind"], "permanent")

    def test_the_credentials_never_appear_in_the_plugins_logs(self):
        self.fake.routes[("POST", f"/app-manifests/{self.CODE}/conversions")] = (201, {}, {
            "id": 1, "slug": "s", "owner": {"login": "o"}, "pem": "PEMSECRETVALUE-1234567", "webhook_secret": "WHSECRETVALUE-1234", "client_secret": "CSSECRETVALUE-1234"})
        out = subprocess.run([sys.executable, "-I", str(SCRIPT)], input=json.dumps({"id": 1, "op": "app_manifest_convert", "params": {"code": self.CODE}}) + "\n",
                             env={"PATH": os.environ["PATH"], "GITHUB_API_URL": self.fake.url}, capture_output=True, text=True, timeout=30)
        self.assertNotIn("CSSECRETVALUE", out.stderr + out.stdout)
        self.assertNotIn("WHSECRETVALUE", out.stderr)
        self.assertNotIn("PEMSECRETVALUE", out.stderr)

    def test_installations_are_listed_for_the_setup_page(self):
        self.fake.routes[("GET", "/app/installations")] = (200, {}, [
            {"id": 180094190, "account": {"login": "someone"}, "repository_selection": "selected"}])
        self.fake.routes[("GET", "/app")] = (200, {}, {"owner": {"login": "someone", "type": "Organization"}})
        r = self.ok("list_installations")
        self.assertEqual(r["installations"], [{"id": "180094190", "account": "someone", "repository_selection": "selected"}])
        self.assertEqual((r["owner"], r["owner_type"]), ("someone", "Organization"))


class Ownership(Base):
    """Two installs on one repository: the oldest claim wins, the other backs off."""

    def setUp(self):
        super().setUp()
        self.refs = {}  # name -> sha
        f = self.fake
        f.routes[("GET", "/repos/acme/one")] = (200, {}, {"default_branch": "main"})
        f.routes[("GET", "/repos/acme/one/git/ref/heads/main")] = (200, {}, {"object": {"sha": "a" * 40}})
        f.routes[("GET", "/repos/acme/one/git/matching-refs/tasklane/owner/")] = lambda req: (
            200, {}, [{"ref": "refs/tasklane/owner/" + n, "object": {"sha": v}} for n, v in sorted(self.refs.items())])

        def create(req):
            name = req["body"]["ref"][len("refs/tasklane/owner/"):]
            if name in self.refs:
                return 422, {}, {"message": "Reference already exists"}
            self.refs[name] = req["body"]["sha"]
            return 201, {}, {"ref": req["body"]["ref"]}
        f.routes[("POST", "/repos/acme/one/git/refs")] = create

    def delete_route(self, name):
        def go(req):
            self.refs.pop(name, None)
            return 204, {}, None
        self.fake.routes[("DELETE", f"/repos/acme/one/git/refs/tasklane/owner/{name}")] = go

    def test_the_first_install_becomes_the_owner_and_repeating_changes_nothing(self):
        a = self.ok("claim_repo", {"service": "acme/one", "instance": "laptop_aaaa1111"})
        self.assertEqual((a["owner"], a["mine"], a["others"]), ("laptop_aaaa1111", True, []))
        self.assertEqual(len(self.refs), 1)
        self.ok("claim_repo", {"service": "acme/one", "instance": "laptop_aaaa1111"})
        self.assertEqual(len(self.refs), 1, "a repeated claim creates no second ref")

    def test_a_younger_install_sees_the_owner_and_does_not_claim(self):
        self.refs["1700000000-office_bbbb2222"] = "a" * 40
        r = self.ok("claim_repo", {"service": "acme/one", "instance": "laptop_aaaa1111"})
        self.assertEqual((r["owner"], r["mine"]), ("office_bbbb2222", False))
        self.assertEqual(list(self.refs), ["1700000000-office_bbbb2222"], "the loser leaves no claim behind")
        self.assertEqual(self.fake.seen("POST", "/repos/acme/one/git/refs"), [])

    def test_a_simultaneous_claim_is_settled_by_age_and_the_loser_removes_its_own(self):
        # the other install claimed a second earlier, after this one listed the refs
        calls = {"n": 0}
        original = self.fake.routes[("GET", "/repos/acme/one/git/matching-refs/tasklane/owner/")]

        def racing(req):
            calls["n"] += 1
            if calls["n"] == 2:
                self.refs["1000-office_bbbb2222"] = "a" * 40
            return original(req)
        self.fake.routes[("GET", "/repos/acme/one/git/matching-refs/tasklane/owner/")] = racing
        for name in ("1000-office_bbbb2222",):
            self.delete_route(name)
        mine_name = None

        def create(req):
            nonlocal mine_name
            mine_name = req["body"]["ref"][len("refs/tasklane/owner/"):]
            self.refs[mine_name] = req["body"]["sha"]
            self.delete_route(mine_name)
            return 201, {}, {}
        self.fake.routes[("POST", "/repos/acme/one/git/refs")] = create
        r = self.ok("claim_repo", {"service": "acme/one", "instance": "laptop_aaaa1111"})
        self.assertEqual((r["owner"], r["mine"]), ("office_bbbb2222", False))
        self.assertNotIn(mine_name, self.refs)
        self.assertEqual(list(self.refs), ["1000-office_bbbb2222"])

    def test_release_removes_only_this_installs_claim(self):
        self.refs["10-laptop_aaaa1111"] = "a" * 40
        self.refs["20-office_bbbb2222"] = "a" * 40
        self.delete_route("10-laptop_aaaa1111")
        self.ok("release_repo", {"service": "acme/one", "instance": "laptop_aaaa1111"})
        self.assertEqual(list(self.refs), ["20-office_bbbb2222"])

    def test_a_person_can_take_a_repository_over(self):
        self.refs["10-office_bbbb2222"] = "a" * 40
        self.delete_route("10-office_bbbb2222")
        r = self.ok("takeover_repo", {"service": "acme/one", "instance": "laptop_aaaa1111"})
        self.assertEqual((r["owner"], r["mine"]), ("laptop_aaaa1111", True))
        self.assertEqual(len(self.refs), 1)

    def test_an_empty_repository_cannot_be_guarded_yet_and_is_not_blocked(self):
        self.fake.routes[("GET", "/repos/acme/one/git/ref/heads/main")] = (409, {}, {"message": "Git Repository is empty."})
        r = self.ok("claim_repo", {"service": "acme/one", "instance": "laptop_aaaa1111"})
        self.assertEqual((r["mine"], r["guard"]), (True, "unavailable"))

    def test_bad_instance_names_and_services_are_refused(self):
        for bad in ["", "ab", "has space", "../x", "a" * 80]:
            self.assertEqual(self.err("claim_repo", {"service": "acme/one", "instance": bad})["kind"], "permanent", bad)
        self.assertEqual(self.err("claim_repo", {"service": "../x", "instance": "laptop_aaaa1111"})["kind"], "permanent")


class WebhookPullRequests(Webhooks):
    def test_comments_and_issue_events_on_pull_requests_are_not_ticket_events(self):
        repo = {"full_name": "acme/one"}
        for event, payload in [
            ("issue_comment", {"repository": repo, "action": "created", "issue": {"number": 4, "pull_request": {"url": "x"}}}),
            ("issues", {"repository": repo, "action": "labeled", "issue": {"number": 4, "pull_request": {"url": "x"}}}),
        ]:
            r = self.send(event, payload)
            self.assertFalse(r["ok"], event)
            self.assertEqual(r["error"]["kind"], "permanent")
        ok = self.send("issue_comment", {"repository": repo, "action": "created", "issue": {"number": 4}})
        self.assertTrue(ok["ok"])


class ErrorMapping(Base):
    def get_item(self):
        return self.err("get_item", {"service": "acme/one", "ref": "5"})

    def route(self, resp):
        self.fake.routes[("GET", "/repos/acme/one/issues/5")] = resp

    def test_kinds(self):
        reset = str(int(time.time()) + 120)
        table = [
            ((401, {}, {"message": "Bad credentials"}), "unauthorized"),
            ((403, {}, {"message": "Resource not accessible"}), "unauthorized"),
            ((403, {"X-RateLimit-Remaining": "0", "X-RateLimit-Reset": reset}, {"message": "rate"}), "rate_limited"),
            ((429, {"Retry-After": "42"}, {"message": "slow down"}), "rate_limited"),
            ((502, {}, {"message": "bad gateway"}), "transient"),
            ((404, {}, {"message": "Not Found"}), "permanent"),
            ((422, {}, {"message": "Validation Failed"}), "permanent"),
        ]
        for resp, kind in table:
            self.route(resp)
            self.assertEqual(self.get_item()["kind"], kind, resp)

    def test_rate_limit_message_says_when(self):
        self.route((429, {"Retry-After": "42"}, {"message": "x"}))
        self.assertIn("42 seconds", self.get_item()["message"])
        reset = str(int(time.time()) + 120)
        self.route((403, {"X-RateLimit-Remaining": "0", "X-RateLimit-Reset": reset}, {"message": "x"}))
        self.assertRegex(self.get_item()["message"], r"retry after (1[12]\d) seconds")

    def test_network_error_is_transient(self):
        e = self.err("get_item", {"service": "acme/one", "ref": "5"}, env={"GITHUB_API_URL": "http://127.0.0.1:1"})
        self.assertEqual(e["kind"], "transient")

    def test_bad_key_file_is_permanent(self):
        e = self.err("list_services", env={"GITHUB_APP_PRIVATE_KEY_FILE": os.path.join(TMP, "missing.pem")})
        self.assertEqual(e["kind"], "permanent")

    def test_link_to_foreign_host_is_refused(self):
        self.fake.routes[("GET", "/installation/repositories")] = (
            200, {"Link": '<http://evil.invalid/x>; rel="next"'}, {"repositories": []})
        self.assertEqual(self.err("list_services")["kind"], "permanent")

    def test_no_secret_in_errors(self):
        self.fake.routes[("POST", "/repos/acme/one/pulls")] = (
            422, {}, {"message": f"echo {PASSED_TOKEN}"})
        out = talk({"GITHUB_API_URL": self.fake.url},
                   {"id": 1, "op": "open_pr", "params": {"service": "acme/one", "branch": "f", "base": "m",
                                                         "title": "t", "token": PASSED_TOKEN}},
                   {"id": 2, "op": "repo_url", "params": {"service": "acme/one", "token": PASSED_TOKEN}})
        first = next(o for o in out if o["id"] == 1)
        self.assertNotIn(PASSED_TOKEN, json.dumps(first))
        self.assertFalse(first["ok"])
        self.assertEqual(first["error"]["kind"], "permanent")


@unittest.skipUnless(HAVE_OPENSSL, SKIP_MSG)
class ZNoSecrets(unittest.TestCase):
    def test_no_secret_in_any_stdout_or_stderr(self):
        self.assertTrue(ALL_OUTPUT)
        for out, err in ALL_OUTPUT:
            for s in [WEBHOOK_SECRET, INST_TOKEN, PASSED_TOKEN] + KEY_LINES:
                if s == PASSED_TOKEN and "x-access-token" in out:
                    continue  # repo_url legitimately returns the token it was given
                self.assertNotIn(s, err)
                if s != PASSED_TOKEN:
                    self.assertNotIn(s, out)


if __name__ == "__main__":
    unittest.main()
