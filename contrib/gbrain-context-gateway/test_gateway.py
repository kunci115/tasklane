"""The gateway against a stand-in for GBrain: the reads are as they were, and the one write is guarded, for an agent's
note (GET) and for a person's (POST, sent by the orchestrator)."""
import importlib.util
import json
import os
import tempfile
import threading
import unittest
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

HERE = os.path.dirname(os.path.abspath(__file__))
KEY = "k" * 48


class FakeGBrain(BaseHTTPRequestHandler):
    """/token and /mcp, enough of them. Everything it is asked is kept in `log`."""

    log = []
    fail_remember = False
    fail_get_page = False
    notice_after = False
    answer_status = "inserted"

    def log_message(self, *a):
        pass

    def reply(self, obj, extra=None):
        b = json.dumps(obj).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(b)))
        for k, v in (extra or {}).items():
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(b)

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0)).decode()
        if self.path == "/token":
            form = urllib.parse.parse_qs(body)
            scope = form["scope"][0]
            FakeGBrain.log.append(("token", scope))
            return self.reply({"access_token": "tok-" + scope, "expires_in": 3600})
        msg = json.loads(body)
        if msg["method"] == "initialize":
            return self.reply({"jsonrpc": "2.0", "id": 1, "result": {}}, {"Mcp-Session-Id": "s1"})
        name, args = msg["params"]["name"], msg["params"]["arguments"]
        FakeGBrain.log.append(("call", name, args, self.headers.get("Authorization")))
        if name == "remember":
            if FakeGBrain.fail_remember:
                result = {"content": [{"type": "text", "text": "not allowed for this client"}], "isError": True}
            else:
                text = json.dumps({"id": "61", "status": FakeGBrain.answer_status})
                if FakeGBrain.notice_after:  # as GBrain does when a model's thresholds were never measured
                    text += "\n[gbrain notice facts_calibration_unmeasured kind=info]\nwhy: a short list is weaker evidence\nnext: run"
                result = {"content": [{"type": "text", "text": text}]}
        elif name == "get_page" and FakeGBrain.fail_get_page:
            result = {"content": [{"type": "text", "text": "Error: page not found"}], "isError": True}
        else:
            result = {"content": [{"type": "text", "text": "result of " + name}]}
        self.reply({"jsonrpc": "2.0", "id": 2, "result": result})


def load_gateway(tmp, url):
    creds = os.path.join(tmp, "credentials.json")
    with open(creds, "w") as f:
        json.dump({"client_id": "c", "client_secret": "s"}, f)
    key = os.path.join(tmp, "notes-key")
    with open(key, "w") as f:
        f.write(KEY + "\n")
    os.environ.update({
        "GATEWAY_CREDENTIALS": creds, "GBRAIN_LOCAL_URL": url, "GATEWAY_NOTES_KEY": key,
        "GATEWAY_NOTES_STATE": os.path.join(tmp, "state", "notes.json"),
    })
    spec = importlib.util.spec_from_file_location("gateway", os.path.join(HERE, "gbrain-context-gateway.py"))
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class GatewayTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.TemporaryDirectory()
        cls.fake = ThreadingHTTPServer(("127.0.0.1", 0), FakeGBrain)
        threading.Thread(target=cls.fake.serve_forever, daemon=True).start()
        cls.gw = load_gateway(cls.tmp.name, "http://127.0.0.1:%d" % cls.fake.server_address[1])
        cls.srv = ThreadingHTTPServer(("127.0.0.1", 0), cls.gw.H)
        threading.Thread(target=cls.srv.serve_forever, daemon=True).start()
        cls.url = "http://127.0.0.1:%d" % cls.srv.server_address[1]

    @classmethod
    def tearDownClass(cls):
        cls.srv.shutdown()
        cls.fake.shutdown()
        cls.srv.server_close()
        cls.fake.server_close()
        cls.tmp.cleanup()

    def setUp(self):
        FakeGBrain.log = []
        FakeGBrain.fail_remember = False
        FakeGBrain.fail_get_page = False
        FakeGBrain.notice_after = False
        FakeGBrain.answer_status = "inserted"
        self.gw._tok.clear()
        self.gw._notes_key = KEY
        self.gw.NOTES_PER_HOUR, self.gw.NOTES_PER_DAY = 10, 30
        # the settings of the agents' instance; a test for the people's one changes them and the next test starts here again
        self.gw.NOTE_MAX, self.gw.READS_ON, self.gw.CENSOR_PERSONAL = 280, True, False
        self.gw.NOTE_LABEL = "[agent note, unverified] "
        self.gw.NOTE_WHO = "A tasklane agent through the context gateway"
        self.gw.NOTES_ENTITY = "agent-notes"
        if os.path.exists(self.gw.NOTES_STATE):
            os.remove(self.gw.NOTES_STATE)

    def get(self, path, key=None):
        req = urllib.request.Request(self.url + path)
        if key is not None:
            req.add_header("X-Notes-Key", key)
        try:
            with urllib.request.urlopen(req, timeout=10) as r:
                return r.status, r.read().decode()
        except urllib.error.HTTPError as e:
            return e.code, e.read().decode()

    def note(self, text, key=KEY, ref=None):
        q = {"text": text}
        if ref:
            q["ref"] = ref
        return self.get("/note?" + urllib.parse.urlencode(q), key)

    def as_people_instance(self):
        """The settings of the instance that takes the notes of people's AI tools (its unit file)."""
        self.gw.NOTE_MAX, self.gw.READS_ON, self.gw.CENSOR_PERSONAL = 600, False, True
        self.gw.NOTE_LABEL = "[tool note, unverified] "
        self.gw.NOTE_WHO = "A person's AI tool through tasklane"
        self.gw.NOTES_ENTITY = "team-notes"

    def post(self, body, key=KEY, raw=None):
        data = raw if raw is not None else json.dumps(body).encode()
        req = urllib.request.Request(self.url + "/note", data=data, method="POST")
        req.add_header("Content-Type", "application/json")
        if key is not None:
            req.add_header("X-Notes-Key", key)
        try:
            with urllib.request.urlopen(req, timeout=10) as r:
                return r.status, r.read().decode()
        except urllib.error.HTTPError as e:
            return e.code, e.read().decode()

    def remembered(self):
        return [c for c in FakeGBrain.log if c[0] == "call" and c[1] == "remember"]

    def test_the_reads_are_as_they_were_and_ask_only_for_the_read_scope(self):
        self.assertEqual(self.get("/search?q=accurate"), (200, "result of search"))
        self.assertEqual(self.get("/page?slug=a/b"), (200, "result of get_page"))
        self.assertEqual(self.get("/recall?q=what"), (200, "result of recall"))
        self.assertEqual(self.get("/healthz"), (200, "ok"))
        self.assertEqual(self.get("/search")[0], 400)
        self.assertEqual(self.get("/nothing")[0], 404)
        self.assertEqual([c for c in FakeGBrain.log if c[0] == "token"], [("token", "read")])
        self.assertTrue(all(c[3] == "Bearer tok-read" for c in FakeGBrain.log if c[0] == "call"))

    def test_an_error_text_from_gbrain_is_still_passed_on_to_a_reader(self):
        FakeGBrain.fail_get_page = True
        self.assertEqual(self.get("/page?slug=gone"), (200, "Error: page not found"))

    def test_notes_are_off_without_a_key_file(self):
        self.gw._notes_key = ""
        self.assertEqual(self.note("x"), (404, "notes are off"))
        self.assertEqual(self.remembered(), [])

    def test_a_note_needs_the_key_and_a_wrong_one_writes_nothing(self):
        self.assertEqual(self.note("a fact", key=None)[0], 401)
        self.assertEqual(self.note("a fact", key="wrong")[0], 401)
        self.assertEqual(self.note("a fact", key=KEY[:-1])[0], 401)
        self.assertEqual(self.remembered(), [])
        self.assertEqual(self.note("a fact")[0], 200)
        self.assertEqual(len(self.remembered()), 1)

    def test_a_note_is_one_labelled_untrusted_fact_on_the_fixed_entity(self):
        status, text = self.note("Sales Receipt amount is in the field chequeAmount", ref="t174")
        self.assertEqual((status, text), (200, "noted (fact 61)"))
        (_, _, args, auth), = self.remembered()
        self.assertEqual(args["fact"], "[agent note, unverified] Sales Receipt amount is in the field chequeAmount")
        self.assertEqual((args["entity"], args["kind"], args["content_origin"]), ("agent-notes", "fact", "tool_output"))
        self.assertIn("A tasklane agent through the context gateway", args["provenance"])
        self.assertTrue(args["provenance"].endswith("(t174)"), args["provenance"])
        # the write scope is asked for the note only, and a read afterwards does not hold it
        self.assertEqual(auth, "Bearer tok-read write")
        self.get("/search?q=x")
        searches = [c for c in FakeGBrain.log if c[0] == "call" and c[1] == "search"]
        self.assertEqual(searches[0][3], "Bearer tok-read")

    def test_what_looks_like_a_password_or_a_key_is_censored_before_it_is_stored_and_said(self):
        text = "login uses password: Rahasia123 and tlm_%s" % ("ab12" * 16)
        status, said = self.note(text)
        self.assertEqual(status, 200)
        self.assertIn("2 part(s)", said)
        (_, _, args, _), = self.remembered()
        self.assertNotIn("Rahasia123", args["fact"])
        self.assertNotIn("tlm_", args["fact"])
        self.assertIn("[redacted]", args["fact"])

    def test_a_note_is_one_short_line_or_nothing(self):
        self.assertEqual(self.get("/note", KEY)[0], 400)
        self.assertEqual(self.note("   \n\t ")[0], 400)
        status, said = self.note("x" * 281)
        self.assertEqual(status, 422)
        self.assertIn("281", said)
        self.assertEqual(self.note("x" * 280)[0], 200)
        self.assertEqual(self.note("two\nlines\tand   gaps", ref="bad ref!")[0], 400)
        self.assertEqual(self.note("two\nlines\tand   gaps")[0], 200)
        stored = [c[2]["fact"] for c in self.remembered()]
        self.assertTrue(stored[-1].endswith("two lines and gaps"), stored[-1])

    def test_the_same_note_twice_is_saved_once(self):
        self.assertEqual(self.note("Same thing")[1], "noted (fact 61)")
        self.assertEqual(self.note("same   THING"), (200, "already noted"))
        self.assertEqual(len(self.remembered()), 1)

    def test_there_is_a_limit_an_hour_and_it_survives_a_restart(self):
        self.gw.NOTES_PER_HOUR = 2
        self.assertEqual(self.note("one")[0], 200)
        self.assertEqual(self.note("two")[0], 200)
        status, said = self.note("three")
        self.assertEqual(status, 429)
        self.assertIn("2 an hour", said)
        # a new process reads what the last one saved
        self.assertEqual(len(self.gw._load_state()), 2)
        self.assertEqual(self.note("four")[0], 429)
        self.assertEqual(len(self.remembered()), 2)

    def test_there_is_a_limit_a_day_and_old_notes_stop_counting(self):
        self.gw.NOTES_PER_DAY = 1
        self.assertEqual(self.note("first")[0], 200)
        self.assertEqual(self.note("second")[0], 429)
        real = self.gw.now
        try:
            self.gw.now = lambda: real() + 86400 + 5
            self.assertEqual(self.note("second")[0], 200)
        finally:
            self.gw.now = real

    def test_a_note_gbrain_took_is_saved_and_counted_when_its_answer_ends_with_a_notice(self):
        FakeGBrain.notice_after = True
        self.assertEqual(self.note("Taken with a notice"), (200, "noted (fact 61)"))
        self.assertEqual(len(self.gw._load_state()), 1)
        # it was counted, so the same text is not saved a second time
        self.assertEqual(self.note("taken with a notice"), (200, "already noted"))
        self.assertEqual(len(self.remembered()), 1)
        self.as_people_instance()
        self.assertEqual(self.post({"text": "Another, same notice", "about": "x"}), (200, "noted (fact 61)"))

    def test_a_claim_gbrain_already_holds_is_noted_not_failed_and_not_counted(self):
        FakeGBrain.answer_status = "duplicate"
        self.assertEqual(self.note("Held already"), (200, "already noted (fact 61)"))
        self.assertEqual(self.gw._load_state(), [], "nothing new was stored, so nothing is counted")
        FakeGBrain.notice_after = True
        self.as_people_instance()
        self.assertEqual(self.post({"text": "Held already", "about": "x"}), (200, "already noted (fact 61)"))
        self.assertEqual(self.gw._load_state(), [])

    def test_a_status_that_is_not_a_saved_note_is_still_a_failure(self):
        for status in ("rejected", "held", "skipped", "unchanged", ""):
            FakeGBrain.answer_status = status
            code, said = self.note("Not taken " + status)
            self.assertEqual(code, 502, status)
            self.assertIn("did not take", said)
        self.assertEqual(self.gw._load_state(), [])

    def test_the_start_of_an_answer_is_read_and_what_is_not_an_object_is_not_taken(self):
        for raw, expect in [('{"status": "inserted", "id": "1"}', "inserted"),
                            ('  {"status": "inserted"}\n[gbrain notice x]\nwhy: y', "inserted"),
                            ('{"status": "committed"} {"status": "other"}', "committed"),
                            ('[gbrain notice x]\n{"status": "inserted"}', None),
                            ('["inserted"]', None), ('"inserted"', None), ("saved", None), ("", None)]:
            self.assertEqual(self.gw.first_json(raw).get("status"), expect, raw)

    def test_a_note_gbrain_did_not_take_is_not_counted_and_can_be_tried_again(self):
        FakeGBrain.fail_remember = True
        status, said = self.note("a fact")
        self.assertEqual(status, 502)
        self.assertIn("not allowed for this client", said)
        self.assertEqual(self.gw._load_state(), [])
        FakeGBrain.fail_remember = False
        self.assertEqual(self.note("a fact")[0], 200)

    def test_a_persons_note_carries_the_subject_and_who_left_it_on_its_own_entity_and_label(self):
        self.as_people_instance()
        status, said = self.post({"text": "The leave form sends the wrong month", "about": "webapp",
                                  "by": 'github:alice, tool "laptop"'})
        self.assertEqual((status, said), (200, "noted (fact 61)"))
        (_, _, args, auth), = self.remembered()
        self.assertEqual(args["fact"], "[tool note, unverified] (about webapp) The leave form sends the wrong month")
        self.assertEqual((args["entity"], args["kind"], args["content_origin"]), ("team-notes", "fact", "tool_output"))
        self.assertTrue(args["provenance"].startswith('A person\'s AI tool through tasklane: github:alice, tool "laptop", '), args["provenance"])
        self.assertTrue(args["provenance"].endswith("UTC"), args["provenance"])
        self.assertEqual(auth, "Bearer tok-read write")
        # without a subject the label stands alone
        self.post({"text": "Another thing", "by": "github:alice"})
        self.assertEqual(self.remembered()[-1][2]["fact"], "[tool note, unverified] Another thing")

    def test_a_persons_note_needs_the_key_and_a_wrong_one_writes_nothing(self):
        self.as_people_instance()
        self.assertEqual(self.post({"text": "x"}, key=None)[0], 401)
        self.assertEqual(self.post({"text": "x"}, key="wrong")[0], 401)
        self.gw._notes_key = ""
        self.assertEqual(self.post({"text": "x"}), (404, "notes are off"))
        self.assertEqual(self.remembered(), [])

    def test_a_persons_note_is_a_json_object_of_strings_and_not_too_big(self):
        self.as_people_instance()
        self.assertEqual(self.post(None, raw=b"not json")[0], 400)
        self.assertEqual(self.post(["text"])[0], 400)
        self.assertEqual(self.post({"text": 5})[0], 400)
        self.assertEqual(self.post({"text": "x", "about": ["a"]})[0], 400)
        self.assertEqual(self.post({"text": "x", "ref": "bad ref!"})[0], 400)
        self.assertEqual(self.post({"text": "   \n "})[0], 400)
        self.assertEqual(self.post({"text": "x" * (self.gw.BODY_MAX + 1)})[0], 413)
        self.assertEqual(self.remembered(), [])
        # the other paths take no POST
        req = urllib.request.Request(self.url + "/search", data=b"{}", method="POST")
        with self.assertRaises(urllib.error.HTTPError) as caught:
            urllib.request.urlopen(req, timeout=10)
        self.assertEqual(caught.exception.code, 404)

    def test_a_persons_note_may_be_longer_and_the_limit_is_the_instances(self):
        self.as_people_instance()
        self.assertEqual(self.post({"text": "x" * 600})[0], 200)
        status, said = self.post({"text": "y" * 601})
        self.assertEqual(status, 422)
        self.assertIn("601", said)
        self.assertIn("600", said)
        # the agents' instance keeps its 280
        self.setUp()
        self.assertEqual(self.note("z" * 281)[0], 422)

    def test_a_persons_note_has_its_personal_numbers_censored_and_an_agents_note_is_left_as_it_was(self):
        text = "Sam (0812-3456-7890, sam@example.com) has ID 3201 1234 5678 9012 and the form fails"
        self.as_people_instance()
        status, said = self.post({"text": text, "about": "webapp", "by": "github:alice"})
        self.assertEqual(status, 200)
        self.assertIn("3 part(s)", said)
        self.assertIn("a personal number", said)
        fact = self.remembered()[-1][2]["fact"]
        for gone in ("0812", "budi@contoh.id", "3201", "9012"):
            self.assertNotIn(gone, fact)
        self.assertEqual(fact.count("[redacted]"), 3)
        self.assertIn("has ID [redacted] and the form fails", fact)
        # a secret is censored here as everywhere, and a subject is not a way round it
        self.post({"text": "ok", "about": "password: Rahasia123"})
        self.assertNotIn("Rahasia123", self.remembered()[-1][2]["fact"])
        # the agents' instance does not change what it keeps: numbers and addresses are not its business
        self.setUp()
        self.note("Contact budi@contoh.id about 3201 1234 5678 9012")
        self.assertIn("budi@contoh.id", self.remembered()[-1][2]["fact"])

    def test_ordinary_numbers_and_words_are_not_taken_for_personal_ones(self):
        self.as_people_instance()
        text = "Ticket 174 on 2026-11-30 03:40 UTC, port 8080, version 0.60.613, 08:30, 0.85 and 1234 5678"
        self.post({"text": text})
        self.assertEqual(self.remembered()[-1][2]["fact"], "[tool note, unverified] " + text)

    def test_the_same_note_is_saved_once_per_subject_and_a_subject_makes_a_new_one(self):
        self.as_people_instance()
        self.assertEqual(self.post({"text": "Same", "about": "webapp"})[1], "noted (fact 61)")
        self.assertEqual(self.post({"text": "same ", "about": "WEBAPP"}), (200, "already noted"))
        self.assertEqual(self.post({"text": "Same", "about": "shop"})[1], "noted (fact 61)")
        self.assertEqual(len(self.remembered()), 2)

    def test_the_people_instance_answers_no_reads_and_still_answers_health(self):
        self.as_people_instance()
        for path in ("/search?q=x", "/page?slug=a", "/recall?q=x"):
            self.assertEqual(self.get(path), (404, "reads are off on this gateway"))
        self.assertEqual(self.get("/healthz"), (200, "ok"))
        self.assertEqual([c for c in FakeGBrain.log if c[0] == "call"], [])


if __name__ == "__main__":
    unittest.main()
