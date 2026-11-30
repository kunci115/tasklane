"""The watchdog against a fake daemon and a fake Telegram, on local ports. What matters: it says nothing while all is
well, says a problem once and not at every run, says when it ends, and a message that did not get through is not
forgotten."""
import contextlib
import importlib.util
import io
import json
import os
import pathlib
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

_spec = importlib.util.spec_from_file_location("watchdog", pathlib.Path(__file__).with_name("watchdog.py"))
watchdog = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(watchdog)

TOKEN = "123456:SECRET-TOKEN-FOR-TESTS"


class Daemon(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path.split("?")[0] == "/metrics":
            self.server.metrics_hits = getattr(self.server, "metrics_hits", 0) + 1
            text = getattr(self.server, "metrics", None)
            want = getattr(self.server, "metrics_token", None)
            if text is None:
                self.send_response(404)
            elif want and self.headers.get("Authorization") != "Bearer " + want:
                self.send_response(401)
            else:
                self.send_response(200)
                self.end_headers()
                self.wfile.write(text.encode())
                return
            self.end_headers()
            return
        self.send_response(self.server.status)
        self.end_headers()
        self.wfile.write(b"x")

    def log_message(self, *args):
        pass


class Telegram(BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.server.fail:
            self.send_response(500)
            self.end_headers()
            return
        self.server.received.append(dict(body, path=self.path))
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(b'{"ok": true}')

    def log_message(self, *args):
        pass


class Fake:
    """A server on a free local port, stopped when the test ends."""

    def __init__(self, handler):
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), handler)
        self.server.daemon_threads = True
        self.port = self.server.server_address[1]
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def stop(self):
        self.server.shutdown()
        self.server.server_close()


class Case(unittest.TestCase):
    def setUp(self):
        self.daemon = Fake(Daemon)
        self.daemon.server.status = 200
        self.telegram = Fake(Telegram)
        self.telegram.server.fail = False
        self.telegram.server.received = []
        self.addCleanup(self.daemon.stop)
        self.addCleanup(self.telegram.stop)
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.env = {
            "TELEGRAM_BOT_TOKEN": TOKEN,
            "WATCHDOG_CHATS": "111,222",
            "TASKLANE_URL": "http://127.0.0.1:%d" % self.daemon.port,
            "TELEGRAM_API": "http://127.0.0.1:%d" % self.telegram.port,
            "WATCHDOG_MIN_FREE_GB": "0",
            "WATCHDOG_DISK_PATH": self.tmp.name,
            "WATCHDOG_STATE": os.path.join(self.tmp.name, "state.json"),
        }
        self.t0 = 1_000_000.0

    def run_at(self, minutes, **env):
        out = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
            code = watchdog.main(dict(self.env, **env), now=self.t0 + minutes * 60)
        self.output = out.getvalue()
        return code

    def said(self):
        """What the first chat was told, in order."""
        return [m["text"] for m in self.telegram.server.received if m["chat_id"] == 111]


class Daemon_(Case):
    def test_a_healthy_host_says_nothing(self):
        for minutes in (0, 5, 10, 15):
            self.assertEqual(self.run_at(minutes), 0)
        self.assertEqual(self.telegram.server.received, [])
        self.assertIn("daemon ok", self.output)

    def test_a_daemon_that_is_not_ready_is_said_after_two_runs_and_then_only_as_a_reminder(self):
        self.daemon.server.status = 503
        self.run_at(0)
        self.assertEqual(self.said(), [], "one run is a restart, not an alarm")
        self.run_at(5)
        self.assertEqual(len(self.said()), 1)
        self.assertTrue(self.said()[0].startswith("⚠️ tasklane daemon: not ready (answered 503) ["), self.said())
        self.assertEqual({m["chat_id"] for m in self.telegram.server.received}, {111, 222}, "every chat is told")
        self.assertTrue(all(m["path"] == "/bot%s/sendMessage" % TOKEN for m in self.telegram.server.received))
        self.run_at(10)
        self.run_at(15)
        self.assertEqual(len(self.said()), 1, "not again at every run")
        self.run_at(6 * 60 + 6)
        self.assertEqual(len(self.said()), 2)
        self.assertIn("still: not ready", self.said()[1])

    def test_its_end_is_said_once(self):
        self.daemon.server.status = 503
        self.run_at(0)
        self.run_at(5)
        self.daemon.server.status = 200
        self.run_at(10)
        self.assertEqual(len(self.said()), 2)
        self.assertTrue(self.said()[1].startswith("✅ tasklane daemon: ok again ["), self.said())
        self.run_at(15)
        self.run_at(20)
        self.assertEqual(len(self.said()), 2)

    def test_a_blip_that_is_gone_at_the_next_run_is_never_said(self):
        self.daemon.server.status = 503
        self.run_at(0)
        self.daemon.server.status = 200
        self.run_at(5)
        self.daemon.server.status = 503
        self.run_at(10)
        self.assertEqual(self.said(), [])

    def test_a_daemon_that_does_not_answer_at_all_is_said_too(self):
        self.daemon.stop()
        self.run_at(0)
        self.run_at(5)
        self.assertEqual(len(self.said()), 1)
        self.assertIn("no answer (ConnectionRefusedError)", self.said()[0])


class Disk(Case):
    def test_a_disk_below_the_limit_is_said(self):
        self.run_at(0, WATCHDOG_MIN_FREE_GB="100000000")
        self.run_at(5, WATCHDOG_MIN_FREE_GB="100000000")
        self.assertEqual(len(self.said()), 1)
        self.assertRegex(self.said()[0], r"disk: [\d.]+ GB free on .* \(the limit is 1e\+08 GB\)")


class Backup(Case):
    def backup(self, hours_old):
        d = os.path.join(self.tmp.name, "backups")
        os.makedirs(d, exist_ok=True)
        f = os.path.join(d, "tasklane-1.sql.gz")
        open(f, "w").close()
        mtime = self.t0 - hours_old * 3600
        os.utime(f, (mtime, mtime))
        return d

    def test_a_backup_that_is_too_old_is_said_and_a_fresh_one_is_not(self):
        d = self.backup(hours_old=20)
        self.run_at(0, WATCHDOG_BACKUP_DIR=d)
        self.run_at(5, WATCHDOG_BACKUP_DIR=d)
        self.assertEqual(len(self.said()), 1)
        self.assertIn("database backup: the newest backup is 20.1 hours old (the limit is 13)", self.said()[0])
        fresh = self.backup(hours_old=1)
        self.assertEqual(fresh, d)
        self.run_at(10, WATCHDOG_BACKUP_DIR=d)
        self.assertTrue(self.said()[-1].startswith("✅ database backup: ok again"), self.said())

    def test_a_missing_or_empty_backup_directory_is_said_and_an_unset_one_is_not_watched(self):
        empty = os.path.join(self.tmp.name, "empty")
        os.makedirs(empty)
        for d, why in ((empty, "there is no backup in it"), (os.path.join(self.tmp.name, "gone"), "cannot be read")):
            self.telegram.server.received.clear()
            os.path.exists(self.env["WATCHDOG_STATE"]) and os.remove(self.env["WATCHDOG_STATE"])
            self.run_at(0, WATCHDOG_BACKUP_DIR=d)
            self.run_at(5, WATCHDOG_BACKUP_DIR=d)
            self.assertIn(why, " ".join(self.said()))
        os.remove(self.env["WATCHDOG_STATE"])
        self.telegram.server.received.clear()
        self.run_at(0)
        self.run_at(5)
        self.assertEqual(self.said(), [])


def metrics_text(oldest=0, running=0, paused=0, gc="on", gc_secs=100, tokens=None):
    """What the daemon's /metrics says, with only the series the watchdog reads."""
    lines = [
        "tasklane_up 1",
        "tasklane_queue_oldest_ready_seconds %d" % oldest,
        "tasklane_paused %d" % paused,
        'tasklane_jobs{status="running"} %d' % running,
        'tasklane_gc_mode{mode="%s"} 1' % gc,
    ]
    if gc != "off" and gc_secs is not None:
        lines.append("tasklane_gc_last_good_pass_seconds %d" % gc_secs)
    for role, n in (tokens or {}).items():
        lines.append('tasklane_role_tokens_24h{role="%s"} %d' % (role, n))
    return "\n".join(lines) + "\n"


class Metrics(Case):
    def setUp(self):
        super().setUp()
        self.env["WATCHDOG_METRICS"] = "1"

    def serve(self, **kw):
        self.daemon.server.metrics = metrics_text(**kw)

    def twice(self, **env):
        self.run_at(0, **env)
        self.run_at(5, **env)

    def test_the_numbers_are_not_read_unless_the_watchdog_is_asked_to(self):
        self.serve(oldest=100_000)
        self.twice(WATCHDOG_METRICS="")
        self.assertEqual(self.said(), [])
        self.assertEqual(getattr(self.daemon.server, "metrics_hits", 0), 0)

    def test_a_queue_that_stopped_is_said_after_two_runs_and_its_end_once(self):
        self.serve(oldest=25 * 60, running=0)
        self.twice()
        self.assertEqual(len(self.said()), 1)
        self.assertTrue(
            self.said()[0].startswith("⚠️ work queue: a job has waited 25 minutes and nothing is running (the limit is 10) ["),
            self.said(),
        )
        self.serve(oldest=3, running=1)
        self.run_at(10)
        self.assertTrue(self.said()[-1].startswith("✅ work queue: ok again ["), self.said())
        self.run_at(15)
        self.assertEqual(len(self.said()), 2)

    def test_a_queue_that_waits_its_turn_or_is_paused_or_is_young_is_not_stopped(self):
        for kw in (
            dict(oldest=40 * 60, running=2),  # every worker is busy: the job waits its turn
            dict(oldest=40 * 60, running=0, paused=1),  # paused on purpose
            dict(oldest=9 * 60, running=0),  # not long enough yet
            dict(oldest=0, running=0),
        ):
            self.serve(**kw)
            self.twice()
        self.assertEqual(self.said(), [])
        self.serve(oldest=40 * 60, running=0)
        self.twice(WATCHDOG_QUEUE_MINUTES="60")
        self.assertEqual(self.said(), [], "the limit is a setting")

    def test_a_disk_cleaner_that_stopped_is_said_and_one_that_is_off_or_has_not_spoken_is_not(self):
        self.serve(gc="on", gc_secs=5 * 3600)
        self.twice()
        self.assertEqual(len(self.said()), 1)
        self.assertIn("disk cleaner: the disk cleaner has not finished a pass for 5.0 hours (the limit is 4)", self.said()[0])
        os.remove(self.env["WATCHDOG_STATE"])
        self.telegram.server.received.clear()
        for kw in (dict(gc="off"), dict(gc="on", gc_secs=None), dict(gc="dry", gc_secs=3600)):
            self.serve(**kw)
            self.twice()
        self.assertEqual(self.said(), [])

    def test_the_tokens_of_the_day_are_watched_only_when_a_limit_is_set(self):
        self.serve(tokens={"dev": 6_000_000, "triage": 1_000_000})
        self.twice()
        self.assertEqual(self.said(), [])
        self.twice(WATCHDOG_TOKENS_24H="5000000")
        self.assertEqual(len(self.said()), 1)
        self.assertIn("model tokens: 7.0 M model tokens in the last 24 hours (the limit is 5.0 M)", self.said()[0])
        self.serve(tokens={"dev": 100})
        self.run_at(10, WATCHDOG_TOKENS_24H="5000000")
        self.assertTrue(self.said()[-1].startswith("✅ model tokens: ok again"), self.said())

    def test_numbers_that_cannot_be_read_are_said_and_a_daemon_that_does_not_know_them_is_not(self):
        self.daemon.server.metrics = None
        self.twice()
        self.assertEqual(len(self.said()), 1)
        self.assertIn("metrics: cannot be read (answered 404)", self.said()[0])
        # a bearer token the daemon wants
        os.remove(self.env["WATCHDOG_STATE"])
        self.telegram.server.received.clear()
        self.serve()
        self.daemon.server.metrics_token = "secret-metrics-token"
        self.twice()
        self.assertIn("cannot be read (answered 401)", " ".join(self.said()))
        self.telegram.server.received.clear()
        os.remove(self.env["WATCHDOG_STATE"])
        self.twice(WATCHDOG_METRICS_TOKEN="secret-metrics-token")
        self.assertEqual(self.said(), [])
        # an older daemon that serves /metrics without the new series: nothing to judge, nothing to say
        self.daemon.server.metrics_token = None
        self.daemon.server.metrics = "tasklane_up 1\n"
        self.twice(WATCHDOG_TOKENS_24H="1")
        self.assertEqual(self.said(), [])

    def test_a_daemon_that_is_down_is_said_by_the_daemon_check_alone(self):
        self.serve(oldest=100_000)
        self.daemon.server.status = 503
        self.twice()
        self.assertEqual(len(self.said()), 1)
        self.assertIn("tasklane daemon: not ready", self.said()[0])
        self.assertEqual(getattr(self.daemon.server, "metrics_hits", 0), 0, "its numbers are not asked for")

    def test_what_is_read_is_only_numbers_in_the_prometheus_text(self):
        m = watchdog.parse_metrics(
            '# HELP a b\n# TYPE a gauge\na 1\nb{role="dev",x="y z"} 2.5\nnot a series\nc NaN\nd{} 3\n'
        )
        self.assertEqual(watchdog.value(m, "a"), 1.0)
        self.assertEqual(watchdog.value(m, "b", role="dev", x="y z"), 2.5)
        self.assertIsNone(watchdog.value(m, "b", role="dev"), "labels must match exactly")
        self.assertEqual(watchdog.value(m, "d"), 3.0)
        self.assertNotIn("not", {k[0] for k in m})


class Delivery(Case):
    def test_a_message_that_did_not_get_through_is_tried_again_and_the_exit_code_says_so(self):
        self.daemon.server.status = 503
        self.telegram.server.fail = True
        self.assertEqual(self.run_at(0), 0)
        self.assertEqual(self.run_at(5), 1)
        self.assertEqual(self.said(), [])
        self.assertNotIn(TOKEN, self.output, "the token is in the address and must never be printed")
        self.assertIn("could not write to 111: HTTPError", self.output)
        self.telegram.server.fail = False
        self.assertEqual(self.run_at(10), 0)
        self.assertEqual(len(self.said()), 1, "it was not forgotten")
        self.assertEqual(self.run_at(15), 0)
        self.assertEqual(len(self.said()), 1)

    def test_it_will_not_run_without_a_bot_and_a_numeric_chat(self):
        for env in ({"TELEGRAM_BOT_TOKEN": ""}, {"WATCHDOG_CHATS": ""}, {"WATCHDOG_CHATS": "@someone"}, {"WATCHDOG_CHATS": "12,x"}):
            self.assertEqual(self.run_at(0, **env), 2, env)
            self.assertIn("required", self.output)
        self.assertEqual(self.telegram.server.received, [])

    def test_a_group_id_with_a_minus_is_accepted(self):
        self.daemon.server.status = 503
        self.run_at(0, WATCHDOG_CHATS="-1001234567890")
        self.run_at(5, WATCHDOG_CHATS="-1001234567890")
        self.assertEqual([m["chat_id"] for m in self.telegram.server.received], [-1001234567890])


class Step(unittest.TestCase):
    def test_the_memory_of_a_check_follows_its_story(self):
        s = watchdog.step
        self.assertEqual(s(None, True, "", 100, 2, 3600), (None, {"fails": 0, "said": None}))
        self.assertEqual(s(None, False, "bad", 100, 2, 3600), (None, {"fails": 1, "said": None}))
        self.assertEqual(s({"fails": 1, "said": None}, False, "bad", 200, 2, 3600), ("bad", {"fails": 2, "said": 200}))
        self.assertEqual(s({"fails": 2, "said": 200}, False, "bad", 300, 2, 3600), (None, {"fails": 3, "said": 200}))
        self.assertEqual(s({"fails": 3, "said": 200}, False, "bad", 3800, 2, 3600), ("still: bad", {"fails": 4, "said": 3800}))
        self.assertEqual(s({"fails": 4, "said": 3800}, True, "", 4000, 2, 3600), ("ok again", {"fails": 0, "said": None}))


if __name__ == "__main__":
    unittest.main()
