#!/usr/bin/env python3
"""Tell the owner on Telegram what tasklane cannot tell them itself: the daemon is not ready, the disk is nearly
full, or the database backup has stopped. With WATCHDOG_METRICS=1 it also reads /metrics and says when the work queue
has stopped moving, when the disk cleaner has stopped, and (if a limit is set) when the model tokens of the last 24
hours are over it: things a daemon that answers /readyz cannot see in itself. Run it from outside the daemon (a systemd
timer every five minutes): a daemon that is down cannot report that it is down. Standard library only.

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
  WATCHDOG_METRICS       1 reads /metrics of the daemon (it must serve them: TASKLANE_METRICS_OPEN=1, or a token below)
  WATCHDOG_METRICS_TOKEN the bearer token of /metrics, when the daemon has one and is not open
  WATCHDOG_QUEUE_MINUTES say so when the oldest job a worker could take has waited this long and nothing is running
                         (default 10; not said while work is paused)
  WATCHDOG_GC_HOURS      say so when the disk cleaner has not finished a pass for this long (default 4; it runs
                         every hour; not watched when the cleaner is off)
  WATCHDOG_TOKENS_24H    say so when the model tokens of the last 24 hours are over this (default unset: not watched)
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

LABELS = {
    "daemon": "tasklane daemon",
    "disk": "disk",
    "backup": "database backup",
    "metrics": "metrics",
    "queue": "work queue",
    "cleaner": "disk cleaner",
    "tokens": "model tokens",
}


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
        "metrics": env.get("WATCHDOG_METRICS", "") == "1",
        "metrics_token": env.get("WATCHDOG_METRICS_TOKEN", "").strip(),
        "queue_minutes": float(env.get("WATCHDOG_QUEUE_MINUTES", "10")),
        "gc_hours": float(env.get("WATCHDOG_GC_HOURS", "4")),
        "tokens_24h": float(env.get("WATCHDOG_TOKENS_24H", "0") or 0),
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


_LINE = re.compile(r"([A-Za-z_:][A-Za-z0-9_:]*)(?:\{(.*)\})?[ \t]+(\S+)")
_LABEL = re.compile(r'([A-Za-z_][A-Za-z0-9_]*)="((?:[^"\\]|\\.)*)"')


def parse_metrics(text):
    """Prometheus text as {(name, ((label, value), ...)): number}, labels sorted. Comments and lines that are not a
    series are skipped. One pass over the lines, O(size of the text)."""
    out = {}
    for line in text.splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        m = _LINE.fullmatch(line)
        if not m:
            continue
        try:
            number = float(m.group(3))
        except ValueError:
            continue
        out[(m.group(1), tuple(sorted(_LABEL.findall(m.group(2) or ""))))] = number
    return out


def value(metrics, name, **labels):
    """The number of the series `name` with exactly these labels, or None when the daemon does not say."""
    return metrics.get((name, tuple(sorted(labels.items()))))


def read_metrics(url, token):
    """(metrics, why): GET /metrics, with the bearer token if there is one. One request, within 5 seconds, then
    O(size of the text) to read it. `metrics` is None when it could not be read, and `why` says what happened."""
    req = urllib.request.Request(url + "/metrics")
    if token:
        req.add_header("Authorization", "Bearer " + token)
    try:
        with urllib.request.urlopen(req, timeout=5) as r:
            return (parse_metrics(r.read(2_000_000).decode("utf-8", "replace")), "readable")
    except urllib.error.HTTPError as e:
        return (None, "cannot be read (answered %d)" % e.code)
    except (urllib.error.URLError, OSError) as e:
        return (None, "cannot be read (no answer: %s)" % type(getattr(e, "reason", e)).__name__)


def check_queue(m, max_minutes):
    """(ok, why), or None when the daemon does not say. Wrong when the oldest job a worker could take has waited longer
    than `max_minutes` and nothing is running: workers are idle and not taking it. Not wrong while every worker is busy
    (the job waits its turn) or while work is paused. O(1)."""
    oldest = value(m, "tasklane_queue_oldest_ready_seconds")
    running = value(m, "tasklane_jobs", status="running")
    if oldest is None or running is None:
        return None
    if value(m, "tasklane_paused"):
        return (True, "work is paused")
    stuck = oldest > max_minutes * 60 and running == 0
    return (not stuck, "a job has waited %.0f minutes and nothing is running (the limit is %g)" % (oldest / 60, max_minutes))


def check_cleaner(m, max_hours):
    """(ok, why), or None when the cleaner is off or has not said anything yet. Wrong when it has not finished a pass for
    `max_hours` (it runs every hour). O(series): looks for the one mode that is on."""
    modes = [dict(k[1]).get("mode") for k, v in m.items() if k[0] == "tasklane_gc_mode" and v == 1]
    secs = value(m, "tasklane_gc_last_good_pass_seconds")
    if not modes or modes[0] == "off" or secs is None:
        return None
    return (secs <= max_hours * 3600, "the disk cleaner has not finished a pass for %.1f hours (the limit is %g)" % (secs / 3600, max_hours))


def check_tokens(m, limit):
    """(ok, why), or None when the daemon does not say what the last 24 hours used. O(series)."""
    if value(m, "tasklane_queue_oldest_ready_seconds") is None:
        return None
    total = sum(v for k, v in m.items() if k[0] == "tasklane_role_tokens_24h")

    def say(n):
        return "%.1f M" % (n / 1e6) if n >= 1e6 else "%.0f" % n

    return (total <= limit, "%s model tokens in the last 24 hours (the limit is %s)" % (say(total), say(limit)))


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
    """One run: the checks, the messages that are due, the memory. Returns the exit code. Cost: three checks, and with
    metrics one more request and three checks on its numbers, and at most one message per check, each message a request
    per chat: O(1) plus O(F) for the backup directory and O(size of /metrics) for the numbers."""
    state = load(cfg["state"])
    results = {
        "daemon": check_daemon(cfg["url"]),
        "disk": check_disk(cfg["disk_path"], cfg["min_free_gb"]),
    }
    if cfg["backup_dir"]:
        results["backup"] = check_backup(cfg["backup_dir"], cfg["backup_max_hours"], now)
    if cfg["metrics"] and results["daemon"][0]:
        # a daemon that is down is already said; its numbers are not asked for
        m, why = read_metrics(cfg["url"], cfg["metrics_token"])
        if m is None:
            results["metrics"] = (False, why)
        else:
            results["metrics"] = (True, why)
            more = {
                "queue": check_queue(m, cfg["queue_minutes"]),
                "cleaner": check_cleaner(m, cfg["gc_hours"]),
                "tokens": check_tokens(m, cfg["tokens_24h"]) if cfg["tokens_24h"] > 0 else None,
            }
            # a check the daemon does not answer (an older one, a cleaner that is off) is not a good or a bad run: its
            # memory stays as it was
            results.update({name: r for name, r in more.items() if r is not None})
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
