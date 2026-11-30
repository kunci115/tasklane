#!/usr/bin/env python3
"""Tell the owner on Telegram what tasklane cannot tell them itself: the daemon is not ready, the disk is nearly
full, or the database backup has stopped. Run it from outside the daemon (a systemd timer every five minutes):
a daemon that is down cannot report that it is down. Standard library only.

A problem is said once, after it has been seen in WATCHDOG_FAILS runs in a row (a restart is not an alarm), again
every WATCHDOG_REMIND_HOURS while it lasts, and its end is said once. At most one message per problem per
transition, however often the timer runs.

  TELEGRAM_BOT_TOKEN     the bot's token (required; the daemon's environment file has it)
  WATCHDOG_CHATS         comma-separated Telegram chat ids to write to (required; your own id from the People page)
  TASKLANE_URL           where the daemon answers (default http://127.0.0.1:8080); /readyz must give 200
  WATCHDOG_DISK_PATH     directory whose free space is watched (default /)
  WATCHDOG_MIN_FREE_GB   say so below this (default 30)
  WATCHDOG_BACKUP_DIR    directory of database backups; say so when its newest file is older than
                         WATCHDOG_BACKUP_MAX_HOURS (default 13; the timer makes one every 6 hours). Unset: not watched
  WATCHDOG_STATE         file that remembers what was already said (default ~/.cache/tasklane-watchdog.json)
  WATCHDOG_FAILS         runs in a row before the first message (default 2)
  WATCHDOG_REMIND_HOURS  repeat a problem that is still there after this long (default 6)
  TELEGRAM_API           the Bot API address (default https://api.telegram.org; a test points it elsewhere)

Exit 0 when every message that was due was delivered, 1 when one could not be (it is tried again at the next run),
2 when it is not configured.
"""
import json
import os
import re
import shutil
import socket
import sys
import time
import urllib.error
import urllib.request

LABELS = {"daemon": "tasklane daemon", "disk": "disk", "backup": "database backup"}


class ConfigError(Exception):
    pass


def config(env):
    """The settings from `env`, with the defaults above. Raises ConfigError when the bot or the chats are missing or
    a chat id is not a number: a watchdog that cannot speak must not look like one that has nothing to say. O(len)."""
    token = env.get("TELEGRAM_BOT_TOKEN", "").strip()
    chats = [c.strip() for c in env.get("WATCHDOG_CHATS", "").split(",") if c.strip()]
    if not token or not chats or not all(re.fullmatch(r"-?\d{1,15}", c) for c in chats):
        raise ConfigError("TELEGRAM_BOT_TOKEN and WATCHDOG_CHATS (numeric Telegram ids, comma-separated) are required")
    return {
        "token": token,
        "chats": chats,
        "url": env.get("TASKLANE_URL", "http://127.0.0.1:8080").rstrip("/"),
        "disk_path": env.get("WATCHDOG_DISK_PATH", "/"),
        "min_free_gb": float(env.get("WATCHDOG_MIN_FREE_GB", "30")),
        "backup_dir": env.get("WATCHDOG_BACKUP_DIR", ""),
        "backup_max_hours": float(env.get("WATCHDOG_BACKUP_MAX_HOURS", "13")),
        "state": env.get("WATCHDOG_STATE", os.path.expanduser("~/.cache/tasklane-watchdog.json")),
        "fails": int(env.get("WATCHDOG_FAILS", "2")),
        "remind_secs": float(env.get("WATCHDOG_REMIND_HOURS", "6")) * 3600,
        "api": env.get("TELEGRAM_API", "https://api.telegram.org").rstrip("/"),
    }


def check_daemon(url):
    """(ok, why): does GET /readyz answer 200 within 5 seconds. One request, O(1)."""
    try:
        with urllib.request.urlopen(url + "/readyz", timeout=5) as r:
            return (r.status == 200, "answered %d" % r.status)
    except urllib.error.HTTPError as e:
        return (False, "not ready (answered %d)" % e.code)
    except (urllib.error.URLError, OSError) as e:
        return (False, "no answer (%s)" % type(getattr(e, "reason", e)).__name__)


def check_disk(path, min_gb):
    """(ok, why): is there at least `min_gb` free on the file system holding `path`. One call, O(1)."""
    free = shutil.disk_usage(path).free / 2**30
    return (free >= min_gb, "%.1f GB free on %s (the limit is %g GB)" % (free, path, min_gb))


def check_backup(directory, max_hours, now):
    """(ok, why): is the newest file in `directory` younger than `max_hours`. One pass over the directory, O(F) for
    the F files in it (a few a day, kept for as long as you keep them)."""
    try:
        newest = max((e.stat().st_mtime for e in os.scandir(directory) if e.is_file()), default=None)
    except OSError:
        return (False, "the backup directory cannot be read")
    if newest is None:
        return (False, "there is no backup in it")
    age = (now - newest) / 3600
    return (age <= max_hours, "the newest backup is %.1f hours old (the limit is %g)" % (age, max_hours))


def step(prev, ok, why, now, fails, remind_secs):
    """What one check says this run and what it remembers afterwards: (message or None, new memory). `prev` is what
    it remembered, {"fails": runs in a row it was bad, "said": when it last spoke or None}. Pure, O(1)."""
    prev = prev or {"fails": 0, "said": None}
    if ok:
        return ("ok again" if prev["said"] is not None else None, {"fails": 0, "said": None})
    n = prev["fails"] + 1
    if prev["said"] is None:
        if n >= fails:
            return (why, {"fails": n, "said": now})
        return (None, {"fails": n, "said": None})
    if now - prev["said"] >= remind_secs:
        return ("still: " + why, {"fails": n, "said": now})
    return (None, {"fails": n, "said": prev["said"]})


def send(cfg, text):
    """Write `text` to every chat; True if at least one got it. One request per chat, O(chats). The bot token is in the
    URL, so nothing about the request is ever printed, only what kind of failure it was."""
    told = False
    for chat in cfg["chats"]:
        body = json.dumps({"chat_id": int(chat), "text": text}).encode()
        req = urllib.request.Request(
            "%s/bot%s/sendMessage" % (cfg["api"], cfg["token"]), body, {"Content-Type": "application/json"}
        )
        try:
            with urllib.request.urlopen(req, timeout=15) as r:
                told = told or json.load(r).get("ok") is True
        except (urllib.error.URLError, OSError, ValueError) as e:
            print("watchdog: could not write to %s: %s" % (chat, type(e).__name__), file=sys.stderr)
    return told


def load(path):
    """What was remembered, {} when nothing readable. O(size of the file): a few lines."""
    try:
        with open(path, encoding="utf-8") as f:
            data = json.load(f)
        return data if isinstance(data, dict) else {}
    except (OSError, ValueError):
        return {}


def save(path, state):
    """Remember, atomically. O(size of the file)."""
    os.makedirs(os.path.dirname(os.path.abspath(path)), exist_ok=True)
    tmp = path + ".tmp"
    with open(tmp, "w", encoding="utf-8") as f:
        json.dump(state, f)
    os.replace(tmp, path)


def run(cfg, now):
    """One run: the checks, the messages that are due, the memory. Returns the exit code. Cost: three checks and at
    most one message per check, each message a request per chat: O(1) plus O(F) for the backup directory."""
    state = load(cfg["state"])
    results = {
        "daemon": check_daemon(cfg["url"]),
        "disk": check_disk(cfg["disk_path"], cfg["min_free_gb"]),
    }
    if cfg["backup_dir"]:
        results["backup"] = check_backup(cfg["backup_dir"], cfg["backup_max_hours"], now)
    host = socket.gethostname()
    code = 0
    for name, (ok, why) in results.items():
        text, memory = step(state.get(name), ok, why, now, cfg["fails"], cfg["remind_secs"])
        if text is None:
            state[name] = memory
        elif send(cfg, "%s %s: %s [%s]" % ("✅" if ok else "⚠️", LABELS[name], text, host)):
            state[name] = memory
        else:
            code = 1  # not remembered as said: it is tried again at the next run
    save(cfg["state"], state)
    print("watchdog: " + ", ".join("%s %s" % (n, "ok" if ok else "BAD") for n, (ok, _) in results.items()))
    return code


def main(env=None, now=None):
    """The command. `env` and `now` are for tests. O(1) beyond `run`."""
    try:
        cfg = config(os.environ if env is None else env)
    except (ConfigError, ValueError) as e:
        print("watchdog: %s" % e, file=sys.stderr)
        return 2
    return run(cfg, time.time() if now is None else now)


if __name__ == "__main__":
    sys.exit(main())
