#!/usr/bin/env python3
"""Fake source + engine plug-in for tests. Behaviour is chosen by the ticket ref and by files in FAKE_STATE_DIR."""
import json
import os
import subprocess
import sys
import time

STATE = os.environ.get("FAKE_STATE_DIR", "")
REMOTE = os.environ.get("FAKE_REMOTE_ROOT", "")


def flag(name):
    return os.path.exists(os.path.join(STATE, name))


def once(name):
    """True the first time it is called for a marker that the test armed as `arm_<name>`."""
    arm, done = os.path.join(STATE, "arm_" + name), os.path.join(STATE, "done_" + name)
    if os.path.exists(arm) and not os.path.exists(done):
        open(done, "w").close()
        return True
    return False


CURRENT = {"id": None}


def emit(event):
    """Like the real engine: tell the caller something about the request being served, before its answer."""
    sys.stdout.write(json.dumps({"id": CURRENT["id"], "event": event}) + "\n")
    sys.stdout.flush()


class Cancelled(Exception):
    """A person stopped the run (what engine-claude reports after a cancel)."""


class UsedUp(Exception):
    """Every model account is used up (what engine-claude reports when its pool is empty)."""


def remote_head(service, branch):
    out = subprocess.run(["git", f"--git-dir={REMOTE}/{service}.git", "rev-parse", f"refs/heads/{branch}"],
                         capture_output=True, text=True)
    return out.stdout.strip()


def read_json(name, default):
    try:
        return json.load(open(os.path.join(STATE, name)))
    except FileNotFoundError:
        return default


def read_lines(name):
    try:
        return open(os.path.join(STATE, name)).read().splitlines()
    except FileNotFoundError:
        return []


def item(ref):
    comments = read_json("comments_" + ref + ".json", [])
    body = "The button colour is wrong."
    if "risky" in ref:
        body = "Needs a database migration and a password reset flow."
    for n in read_json("depends_" + ref + ".json", []):
        body += f"\nBlocked by #{n}"
    out = {"title": f"Fix {ref}", "body": body, "comments": comments, "state": "open", "is_pull_request": False}
    if "urgent" in ref:
        out["labels"] = ["urgent", "bug"]
    if "credit" in ref:
        out["author"] = "alice"
    if "stranger" in ref:
        out["author_trusted"] = False
    if ref.startswith("pr-"):
        out["is_pull_request"] = True
    if ref.startswith("closed-"):
        out["state"] = "closed"
    return out


def run(params):
    out = _run(params)
    tools = params.get("tools") or []
    if tools and isinstance(out, dict):
        out.setdefault("usage", {})["tool_calls"] = {str(tools[0]["id"]): 2}
    return out


def _run(params):
    role = params.get("role", "triage")
    with open(os.path.join(STATE, "profile.log"), "a") as f:
        f.write(json.dumps({"role": role, "system": (params.get("profile") or {}).get("system", ""),
                            "env_image": params.get("env_image"), "env_links": params.get("env_links"), "test_command": (params.get("profile") or {}).get("test_command"),
                            "owner": params.get("account_owner"), "messages": params.get("messages"), "run_key": params.get("run_key"),
                            "references": [r["name"] for r in params.get("references") or []], "attachments": params.get("attachments"),
                            "tools": [{"name": t["name"], "header": t.get("header_value"), "kind": t.get("auth_kind"),
                                       "secret_keys": sorted((t.get("secret") or {}).keys()), "allow": t.get("allow_paths"),
                                       "config": t.get("auth_config")} for t in params.get("tools") or []]}) + "\n")
    ref = params["ticket"]["ref"]
    if os.environ.get("FAKE_REVIEWER_ONLY"):
        # a second engine that only reviews: any other role reaching it is a bug of the caller
        if role != "reviewer":
            raise ValueError("this engine only reviews, not " + role)
        with open(os.path.join(STATE, "second_engine.log"), "a") as f:
            f.write(ref + "\n")
    if role == "planner":
        t = params["ticket"]
        with open(os.path.join(STATE, "planner.log"), "a") as f:
            f.write(json.dumps({"title": t["title"], "body": t["body"], "comments": t.get("comments")}) + "\n")
        if "askfirst" in t["body"] and not t.get("comments"):
            return {"summary": "need detail", "questions": ["Which stack?"], "tickets": []}
        return {"summary": "A small app", "questions": [], "tickets": [
            {"title": "Project skeleton", "body": "Set up the layout and the test command."},
            {"title": "First feature", "body": "Add the main page."}]}
    if role == "duplicate":
        with open(os.path.join(STATE, "dup_calls.log"), "a") as f:
            f.write(ref + "\n")
        if "modeldup" in ref:
            return {"duplicate_of": params["candidates"][0]["ref"], "reason": "same"}
        if "hallucinate" in ref:
            return {"duplicate_of": "999", "reason": "invented"}
        return {"duplicate_of": None, "reason": ""}
    if role == "steward":
        with open(os.path.join(STATE, "steward.log"), "a") as f:
            f.write(json.dumps({"mode": params.get("mode"), "ref": ref, "facts": params.get("facts"), "read_only": params.get("read_only"),
                                "tools": params.get("tools"), "workspace": params.get("workspace")}) + "\n")
        if flag("steward_fail"):
            raise ValueError("model down")
        if flag("steward_slow"):
            # holds the answer back until the test releases it (or gives up after 8 s)
            for _ in range(160):
                if flag("steward_release"):
                    break
                time.sleep(0.05)
        if flag("steward_sleep"):
            time.sleep(3)
        out = read_json("steward_answer_" + str(params.get("mode")) + ".json", None) or read_json("steward_answer.json", {
            "recommendation": "approve", "summary": "Looks like the usual passes.", "risks": [], "anomalies": [], "questions": []})
        out = dict(out, usage={"tokens_in": 300, "tokens_out": 100})
        return out
    if role == "triage":
        ws = params.get("workspace")
        with open(os.path.join(STATE, "triage_ws.log"), "a") as f:
            f.write(json.dumps({"ref": ref, "ws": ws, "readme": bool(ws) and os.path.exists(os.path.join(ws, "README"))}) + "\n")
        if "slow" in ref:
            time.sleep(2.5)
        if "usedup" in ref and once("used_up"):
            raise UsedUp()
        if "cancelme" in ref and once("cancelled"):
            raise Cancelled()
        if "crash" in ref:
            os._exit(1)
        if "badjson" in ref:
            return {"nonsense": True}
        level = 3 if "l3" in ref else 1
        questions = ["Which page?"] if "ask" in ref else []
        out = {"level": level, "plan": f"plan for {ref}", "questions": questions}
        if "criteria" in ref or "nokey" in ref:
            out["criteria"] = ["an empty list gives no error", "the old name still answers"]
        if "costly" in ref:
            out["usage"] = {"tokens_in": 900, "tokens_out": 200}
        return out
    if role == "dev":
        ws = params["workspace"]
        if flag("feedback_log") is False:
            pass
        with open(os.path.join(STATE, "dev_calls.log"), "a") as f:
            f.write(json.dumps({"ref": ref, "feedback": params.get("feedback"),
                                "branch": params.get("branch"), "base": params.get("base")}) + "\n")
        if "nochange" in ref:
            return {"summary": "did nothing"}
        if flag("dev_idle_second_time") and params.get("feedback"):
            return {"summary": "could not see what to fix"}
        if "protected" in ref:
            os.makedirs(os.path.join(ws, ".github", "workflows"), exist_ok=True)
            open(os.path.join(ws, ".github", "workflows", "ci.yml"), "w").write(f"changed {time.time()}\n")
        if "unicode" in ref:
            os.makedirs(os.path.join(ws, ".github", "workflows"), exist_ok=True)
            open(os.path.join(ws, ".github", "workflows", "\u00e9.yml"), "w").write("on: push\n")
        if "moveaway" in ref:
            os.rename(os.path.join(ws, ".github", "workflows", "ci.yml"), os.path.join(ws, "docs-ci.txt"))
        if "nested" in ref:
            os.makedirs(os.path.join(ws, "apps", "x", "migrations"), exist_ok=True)
            open(os.path.join(ws, "apps", "x", "migrations", "0001.sql"), "w").write("select 1;\n")
        if "big" in ref:
            open(os.path.join(ws, "big.txt"), "w").write("".join(f"line {i}\n" for i in range(900)))
        open(os.path.join(ws, "fix.txt"), "w").write(f"fix for {ref} at {time.time()}\n")
        if "partial" in ref:
            return {"summary": f"fixed part of {ref}", "remaining": "run the script on an old phone"}
        return {"summary": f"fixed {ref}"}
    if role == "ask":
        if flag("ask_fails"):
            raise ValueError("model down")
        with open(os.path.join(STATE, "ask_calls.log"), "a") as f:
            f.write(json.dumps({"q": params.get("question"), "ws": params.get("workspace")}) + "\n")
        if "Write an issue for the development team" in (params.get("question") or ""):
            return {"answer": "Add CSV export\n\nWanted: a CSV export of the report.\n\n- [ ] export button"}
        if params.get("stream"):
            # an answer written in pieces: ask_script.json may say which (pieces, delay) and what the whole answer is
            script = read_json("ask_script.json", {"pieces": [{"text": "The answer "}, {"text": "is 42."}]})
            emit({"kind": "start"})
            if flag("ask_hang"):
                while not flag("cancel_ask"):
                    time.sleep(0.05)
                raise Cancelled()
            for piece in script["pieces"]:
                time.sleep(script.get("delay", 0))
                if "tool" in piece:
                    emit({"kind": "tool", "name": piece["tool"], "text": piece.get("text", "")})
                else:
                    emit({"kind": "text", "t": piece["text"]})
            return {"answer": script.get("answer") or "".join(p.get("text", "") for p in script["pieces"] if "tool" not in p)}
        return {"answer": "The answer is 42."}
    if role == "reviewer" and params.get("focus"):
        with open(os.path.join(STATE, "focus_calls.log"), "a") as f:
            f.write(json.dumps({"focus": params["focus"], "criteria": params.get("criteria") or []}) + "\n")
        if params["focus"] == "standards":
            # the standards reviewer also (wrongly) raises a ticket mismatch: the merge drops what it may not judge
            findings = [{"category": "ticket_mismatch", "severity": "blocker", "file": "", "issue": "not what the ticket says"}]
            if "split-bug" in ref:
                findings.append({"category": "bug", "severity": "blocker", "file": "app.py", "issue": "the loop skips the last row"})
            return {"verdict": "changes" if "split-bug" in ref else "approve", "notes": "standards look at the code",
                    "findings": findings, "complexity": "O(n)", "not_checked": ["the code was not run"]}
        return {"verdict": "approve", "notes": "does what the ticket says", "findings": [],
                "criteria": [{"n": i + 1, "verdict": "met", "evidence": "test"} for i in range(len(params.get("criteria") or []))],
                "not_checked": ["the code was not run", "the migration was not tried"]}
    if role == "reviewer":
        with open(os.path.join(STATE, "review_diffs.log"), "a") as f:
            f.write(params.get("diff", "") + "\n")
        with open(os.path.join(STATE, "review_calls.log"), "a") as f:
            ws = params.get("workspace")
            f.write(json.dumps({"round": params.get("round"), "previous": params.get("previous_findings"),
                                "workspace": bool(ws), "sees_the_change": bool(ws) and os.path.exists(os.path.join(ws, "fix.txt"))}) + "\n")
        blocker = lambda cat, issue: {"verdict": "changes", "notes": issue, "findings": [{"category": cat, "severity": "blocker", "file": "app.py", "issue": issue}]}
        if "always-test" in ref:
            return blocker("missing_tests", "add a test for the new branch")
        if "always-bug" in ref:
            return blocker("bug", "the loop skips the last row")
        if "style-only" in ref:
            return blocker("naming", "call it something else")
        if "changes" in ref and once("changes"):
            return {"verdict": "changes", "notes": "please add a test"}
        if "escalate" in ref and once("escalate"):
            return {"verdict": "escalate", "notes": "touches billing"}
        if "criteria" in ref and params.get("criteria"):
            # the second criterion is met only after the developer was sent back once
            seen = os.path.join(STATE, "criteria_seen")
            second = "met" if os.path.exists(seen) else "unmet"
            open(seen, "w").close()
            if "silent" in ref:
                return {"verdict": "approve", "notes": "fine", "criteria": [{"n": 1, "verdict": "met", "evidence": "a.py"}]}
            return {"verdict": "approve", "notes": "fine", "criteria": [
                {"n": 1, "verdict": "met", "evidence": "test_a.py"}, {"n": 2, "verdict": second, "evidence": "no test shows it"}]}
        if "nokey" in ref:
            return {"verdict": "approve", "notes": "fine"}
        if "unchecked" in ref:
            return {"verdict": "approve", "notes": "looks fine", "not_checked": ["the code was not run"]}
        return {"verdict": "approve", "notes": "looks fine", "complexity": "O(n) in the changed lines"}
    raise ValueError(role)


def owner_call(op, params):
    """The repository-ownership guard: a test arms `owner.json` with {"mine": false, "owner": "other_1234abcd"}."""
    with open(os.path.join(STATE, "owner_calls.log"), "a") as f:
        f.write(op + " " + params.get("service", "") + "\n")
    if op == "release_repo":
        return {}
    o = read_json("owner.json", {"mine": True, "owner": params.get("instance", "")})
    if op == "takeover_repo":
        o = {"mine": True, "owner": params.get("instance", "")}
        json.dump(o, open(os.path.join(STATE, "owner.json"), "w"))
    return {"owner": o.get("owner", ""), "mine": o.get("mine", True), "others": [], "since": 0, "guard": "on"}


def accounts_file():
    return os.path.join(STATE, "accounts.json")


def accounts_op(op, params):
    """A list of model accounts like engine-claude keeps (without any real secret handling)."""
    rows = json.load(open(accounts_file())) if os.path.exists(accounts_file()) else []
    if op == "accounts":
        owner = params.get("owner")
        return {"configured": True, "rows": [dict(r, token="\u2026" + r["token"][-4:]) for r in rows
                                             if owner is None or r.get("owner") == owner]}
    act, label = params.get("action"), params.get("label")
    scope = params.get("scope")
    i = next((n for n, r in enumerate(rows) if r["label"] == label and (scope is None or r.get("owner") == scope)), None)
    if act == "add":
        if i is not None:
            raise ValueError(f"an account called {label!r} already exists")
        if len(params.get("token") or "") < 20:
            raise ValueError("that does not look like a token")
        rows.append({"label": label, "kind": params["kind"], "token": params["token"], "enabled": True,
                     "cooldown_secs": 0, "last_error": "", "removable": True, "owner": params.get("owner") or ""})
    elif i is None:
        raise ValueError(f"no account called {label!r}")
    elif act == "remove":
        rows.pop(i)
    elif act in ("enable", "disable"):
        rows[i]["enabled"] = act == "enable"
    elif act in ("up", "down"):
        j = i + (-1 if act == "up" else 1)
        if 0 <= j < len(rows):
            rows[i], rows[j] = rows[j], rows[i]
    json.dump(rows, open(accounts_file(), "w"))
    return {"ok": True}


def handle(op, params):
    if os.environ.get("FAKE_LOG_OPS") == "1" and STATE:
        with open(os.path.join(STATE, "ops.log"), "a") as f:
            f.write(op + "\n")
    if op in ("accounts", "account"):
        return accounts_op(op, params)
    if op in ("claim_repo", "takeover_repo", "release_repo"):
        return owner_call(op, params)
    if op == "describe":
        # like the real plug-ins: report what the environment they were started with says
        out = {"name": "fake", "version": "0.0.0", "role": "test",
                "sandbox": os.environ.get("TASKLANE_SANDBOX", "none"),
                "unsandboxed_allowed": os.environ.get("TASKLANE_ALLOW_UNSANDBOXED") == "1",
                "credential": bool(os.environ.get("ANTHROPIC_API_KEY")),
                "configured": bool(os.environ.get("GITHUB_APP_ID"))}
        if os.environ.get("FAKE_PROTOCOL_MAJOR"):
            out["protocol_major"] = int(os.environ["FAKE_PROTOCOL_MAJOR"])
        return out
    if op == "app_manifest_convert":
        if params["code"].startswith("bad"):
            raise ValueError("code refused")
        return {"app_id": "4242", "slug": "tasklane-test", "name": "tasklane-test", "owner": "someone", "owner_type": "User",
                "html_url": "https://github.com/apps/tasklane-test", "client_id": "Iv1.fake",
                "pem": "-----BEGIN RSA PRIVATE KEY-----\nFAKEPEMDATA\n-----END RSA PRIVATE KEY-----\n", "webhook_secret": "fake-webhook-secret-value"}
    if op == "list_installations":
        return {"installations": read_json("installations.json", []), "owner": "someone", "owner_type": "User"}
    if op == "check":
        return read_json("check.json", {"ok": True, "answer": "ok", "secs": 1.2, "sandbox": "none"})
    if op == "list_pr_feedback":
        fb = read_json("feedback.json", {"items": []})
        since = params.get("since") or ""
        items = [i for i in fb.get("items", []) if i["at"] > since]
        return {"items": items, "cursor": items[-1]["at"] if items else since}
    if op == "read_overrides":
        return {"overrides": read_json("overrides.json", {}), "found": True}
    if op == "get_item":
        return item(params["ref"])
    if op == "get_user":
        ids = {"alice": 4242, "erin": 777}
        if params["login"] not in ids or flag("no_user_lookup"):
            raise ValueError("not a user account")
        return {"id": ids[params["login"]], "login": params["login"]}
    if op == "run":
        return run(params)
    if op == "receive":
        events = read_json("events.json", [])
        if events:
            os.rename(os.path.join(STATE, "events.json"), os.path.join(STATE, "events_done.json"))
        return {"events": events}
    if op == "send":
        if flag("send_fails_" + str(params.get("group"))):
            raise ValueError("Forbidden: the bot cannot start a conversation with a user")
        sent = read_json("sent.json", []) + [params]
        json.dump(sent, open(os.path.join(STATE, "sent.json"), "w"))
        return {"message_id": str(len(sent))}
    if op == "edit":
        if flag("edit_fails"):
            raise ValueError("Bad Request: message to edit not found")
        edited = read_json("edited.json", []) + [params]
        json.dump(edited, open(os.path.join(STATE, "edited.json"), "w"))
        return {}
    if op == "leave":
        left = read_json("left.json", []) + [params["group"]]
        json.dump(left, open(os.path.join(STATE, "left.json"), "w"))
        return {}
    if op == "create_item":
        if flag("create_fail"):
            raise ValueError("Resource not accessible by integration")
        n = len(read_json("created.json", [])) + 100
        made = read_json("created.json", []) + [{"service": params.get("service"), "title": params["title"], "body": params["body"], "labels": params.get("labels")}]
        json.dump(made, open(os.path.join(STATE, "created.json"), "w"))
        return {"ref": str(n)}
    if op == "verify_webhook":
        if params["headers"].get("x-sig") != "good":
            raise KeyError("bad signature")
        import base64
        return {"event": json.loads(base64.b64decode(params["body_b64"]))}
    if op == "list_services":
        return {"services": read_json("services.json", [])}
    if op == "create_repo":
        if flag("create_denied"):
            raise ValueError("the GitHub App may not create repositories: give it the Administration permission")
        full = params["owner"] + "/" + params["name"]
        with open(os.path.join(STATE, "created_repo.json"), "w") as f:
            f.write(json.dumps(params))
        return {"external_id": full, "html_url": "https://github.com/" + full, "default_branch": "main",
                "private": params.get("private", True), "seeded": ["README.md", ".tasklane.yml"], "seed_error": ""}
    if op == "get_pull":
        return read_json("pull_" + str(params["pr"]) + ".json", {"base": "main", "state": "open"})
    if op == "list_open_issues":
        return {"refs": read_json("open_issues_" + params.get("service", "").replace("/", "_") + ".json", []), "more": False}
    if op == "fetch_attachments":
        if not flag("arm_attachments"):
            raise ValueError("unknown operation")
        with open(os.path.join(STATE, "attachments.log"), "a") as f:
            f.write(json.dumps(params) + "\n")
        os.makedirs(params["dest"], exist_ok=True)
        path = os.path.join(params["dest"], "1.png")
        open(path, "wb").write(b"\x89PNG\r\n\x1a\n")
        return {"files": [{"path": path, "type": "png", "bytes": 8, "from": "issue", "author": "ann"}], "skipped": []}
    if op == "reference":
        with open(os.path.join(STATE, "references.log"), "a") as f:
            f.write(json.dumps({"url": params["url"], "header": params.get("header_name"), "value": params.get("header_value")}) + "\n")
        if "fail" in params["url"]:
            raise ValueError("the address answered 500")
        return {"text": "Doc from " + params["url"], "bytes": 10, "cut": False}
    if op == "tool_discover":
        with open(os.path.join(STATE, "tool_discover.log"), "a") as f:
            f.write(json.dumps({"token": params.get("token"), "secret": params.get("secret")}) + "\n")
        if params.get("token") == "aat.bad":
            raise ValueError("Accurate answered 401: check the API token and the signature secret")
        return {"host": "https://zeus.example.accurate.id", "alias": "Clone Test", "id": 7}
    if op == "tool_test":
        with open(os.path.join(STATE, "tool_test.log"), "a") as f:
            f.write(json.dumps({"base": params["base_url"], "path": params["path"], "value": params.get("header_value"),
                                "kind": params.get("auth_kind"), "secret_keys": sorted((params.get("secret") or {}).keys()),
                                "allow": params.get("allow_paths")}) + "\n")
        if "bad" in params["path"]:
            raise ValueError("the address answered 500")
        return {"text": "Tool answer for " + params["path"], "cut": False}
    if op == "branch_exists":
        return {"exists": params["branch"] not in read_json("missing_branches.json", [])}
    if op == "in_branch":
        listed = read_json("in_main.json", None)
        return {"in_branch": flag("in_branch") if listed is None else params["sha"] in listed}
    if op == "dispatch_workflow":
        if flag("dispatch_fail"):
            raise ValueError("the GitHub App may not run workflows")
        with open(os.path.join(STATE, "dispatch.log"), "a") as f:
            f.write(json.dumps({"workflow": params["workflow"], "ref": params["ref"], "inputs": params["inputs"], "token": params["token"]}) + "\n")
        return {"dispatched": True}
    if op == "release_of":
        with open(os.path.join(STATE, "release_calls.log"), "a") as f:
            f.write(params["sha"] + "\n")
        return {"tag": read_json("release_tag.json", None)}
    if op == "close_item":
        if flag("close_fail"):
            raise ValueError("Resource not accessible by integration")
        with open(os.path.join(STATE, "closed.log"), "a") as f:
            f.write(params["ref"] + "\n")
        return {"closed": True}
    if op == "list_pulls":
        return {"pulls": read_json("pulls_" + params.get("service", "").replace("/", "_") + ".json", []), "truncated": False}
    if op == "list_changes":
        items = read_json("changes.json", [])
        return {"items": items, "cursor": "c" + str(len(items))}
    if op == "detect_facts":
        return {"language": "python", "test_command": "pytest", "environments": [], "protected_paths": [".github/workflows/"]}
    if op == "echo":
        time.sleep(params.get("delay", 0))
        return params
    if op == "mint_run_token":
        with open(os.path.join(STATE, "mint.log"), "a") as f:
            f.write(params["service"] + "\n")
        if params["service"] in read_lines("mint_refused"):
            raise ValueError("Resource not accessible by integration")
        token = "tok-" + "-".join(params["permissions"])
        if flag("token_per_service"):
            token += "@" + params["service"]
        return {"token": token, "expires_at": "later"}
    if op == "repo_url":
        out = {"url": f"file://{REMOTE}/{params['service']}.git"}
        if flag("module_host"):
            out["host"] = "github.com"
        return out
    if op == "comment":
        with open(os.path.join(STATE, "comments.log"), "a") as f:
            f.write(json.dumps({"ref": params["ref"], "body": params["body"]}) + "\n")
        return {"id": str(len(read_lines("comments.log")))}
    if op == "edit_comment":
        if flag("no_edit_comment"):
            raise KeyError(op)
        if flag("comment_gone"):
            raise ValueError("not_found: comment " + params["id"] + " does not exist")
        with open(os.path.join(STATE, "edits.log"), "a") as f:
            f.write(json.dumps({"ref": params["ref"], "id": params["id"], "body": params["body"]}) + "\n")
        return {}
    if op == "open_pr":
        # like GitHub: a second pull request for the same branch is refused
        if flag("pr_branch"):
            raise ValueError("A pull request already exists")
        open(os.path.join(STATE, "pr_branch"), "w").write(params["branch"])
        open(os.path.join(STATE, "pr_body"), "w").write(params.get("body") or "")
        open(os.path.join(STATE, "pr_base"), "w").write(params.get("base") or "")
        return {"pr": str(7 + len(read_json("closed_prs.json", [])))}
    if op == "finish_pr":
        with open(os.path.join(STATE, "finish.log"), "a") as fh:
            fh.write(json.dumps({k: v for k, v in params.items() if k != "token"}) + "\n")
        return {"done": True, "closed": True, "branch_removed": True, "merged": False}
    if op == "close_pr":
        if flag("no_close_pr"):
            raise KeyError(op)
        # like source-github: the pull request is closed and its branch removed
        branch = open(os.path.join(STATE, "pr_branch")).read()
        os.remove(os.path.join(STATE, "pr_branch"))
        subprocess.run(["git", f"--git-dir={REMOTE}/{params['service']}.git", "branch", "-q", "-D", branch],
                       capture_output=True)
        closed = read_json("closed_prs.json", []) + [{"pr": params["pr"], "branch": branch, "comment": params.get("comment")}]
        json.dump(closed, open(os.path.join(STATE, "closed_prs.json"), "w"))
        return {"closed": True, "branch_removed": True}
    if op == "get_checks":
        if os.path.exists(os.path.join(STATE, "checks_" + str(params["pr"]) + ".json")):
            return read_json("checks_" + str(params["pr"]) + ".json", {})
        branch = open(os.path.join(STATE, "pr_branch")).read()
        head = remote_head(params["service"], branch)
        if once("ci_pending"):
            return {"head_sha": head, "state": "pending", "checks": []}
        if flag("ci_logs_refused"):
            # GitHub Actions: a failed job says nothing on its check, and the App may not read the log
            return {"head_sha": head, "state": "failure", "logs_refused": True,
                    "checks": [{"name": "The branch name declares its base", "state": "failure"}]}
        if once("ci_red") or flag("ci_always_red"):
            return {"head_sha": head, "state": "failure", "checks": [{"name": "tests", "state": "failure", "output": "FAILED test_login: expected 200, got 500"}]}
        if flag("no_ci"):
            return {"head_sha": head, "state": "success", "checks": [], "no_ci": True}
        if flag("no_checks_yet"):
            return {"head_sha": head, "state": "success", "checks": []}
        return {"head_sha": head, "state": "success", "checks": [{"name": "tests", "state": "success"}]}
    if op == "merge_pr":
        if not os.path.exists(os.path.join(STATE, "pr_branch")):
            # a person's pull request merged from the console: no ticket branch to compare
            if flag("merge_refuse"):
                return {"merged": False, "reason": "checks_failing"}
            open(os.path.join(STATE, "merged"), "w").write(params["token"])
            return {"merged": True, "sha": "abc"}
        branch = open(os.path.join(STATE, "pr_branch")).read()
        if once("merge_conflict"):
            return {"merged": False, "reason": "conflict"}
        if once("head_moves"):
            # somebody pushes to the branch: the head really moves, to a commit with the same files
            git = ["git", f"--git-dir={REMOTE}/{params['service']}.git"]
            head = remote_head(params["service"], branch)
            env = dict(os.environ, GIT_AUTHOR_NAME="x", GIT_AUTHOR_EMAIL="x@x", GIT_COMMITTER_NAME="x", GIT_COMMITTER_EMAIL="x@x")
            new = subprocess.run(git + ["commit-tree", head + "^{tree}", "-p", head, "-m", "moved"], capture_output=True, text=True, env=env).stdout.strip()
            subprocess.run(git + ["update-ref", f"refs/heads/{branch}", new], capture_output=True)
            return {"merged": False, "reason": "head_moved"}
        if remote_head(params["service"], branch) != params["expected_head_sha"]:
            return {"merged": False, "reason": "head_moved"}
        open(os.path.join(STATE, "merged"), "w").write(params["token"])
        return {"merged": True, "sha": "abc"}
    raise KeyError(op)


for line in sys.stdin:
    req = json.loads(line)
    CURRENT["id"] = req["id"]
    try:
        resp = {"id": req["id"], "ok": True, "result": handle(req["op"], req.get("params") or {})}
    except KeyError as e:
        resp = {"id": req["id"], "ok": False, "error": {"kind": "permanent", "message": f"unknown op {e}"}}
    except Cancelled:
        resp = {"id": req["id"], "ok": False, "error": {"kind": "transient", "message": "cancelled by a person"}}
    except UsedUp:
        resp = {"id": req["id"], "ok": False, "error": {"kind": "rate_limited", "message": "every model account is used up", "retry_after_secs": 60}}
    except ValueError as e:
        resp = {"id": req["id"], "ok": False, "error": {"kind": "permanent", "message": str(e)}}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
