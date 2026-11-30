# Watchdog: a message when tasklane cannot tell you itself

A daemon that is down cannot report that it is down, and a disk that fills up stops the work before anyone looks at
the console. `watchdog.py` runs outside the daemon, from a systemd timer every five minutes, and writes to your
Telegram chat when one of three things is wrong:

| Check | Wrong when |
|---|---|
| daemon | `GET /readyz` does not answer 200 within 5 seconds |
| disk | less than `WATCHDOG_MIN_FREE_GB` (30) is free on `WATCHDOG_DISK_PATH` (`/`) |
| database backup | the newest file in `WATCHDOG_BACKUP_DIR` is older than 13 hours (not watched when unset) |

A problem is said once, after it has been seen in two runs in a row (a restart is not an alarm), again every six hours
while it lasts, and its end is said once ("ok again"). However often the timer runs, that is at most one message per
problem per change. A message that could not be delivered is tried again at the next run, and the run exits 1 so
`systemctl --user --failed` shows it. It refuses to start without a bot token and a numeric chat id (exit 2).

## Install

```
mkdir -p ~/.local/bin ~/.config/systemd/user
cp watchdog.py ~/.local/bin/tasklane-watchdog.py
cp tasklane-watchdog.service tasklane-watchdog.timer ~/.config/systemd/user/
printf 'WATCHDOG_CHATS=123456789\nWATCHDOG_BACKUP_DIR=%s/backups/tasklane\n' "$HOME" > ~/.config/tasklane/watchdog.env
systemctl --user daemon-reload
systemctl --user enable --now tasklane-watchdog.timer
systemctl --user start tasklane-watchdog.service && journalctl --user -u tasklane-watchdog -n 3
```

`123456789` is your own Telegram id (the number the People page holds for you; the bot tells you yours when you write
to it). The settings are listed at the top of `watchdog.py`. It reads `TELEGRAM_BOT_TOKEN` from the daemon's
environment file and uses nothing else from it.

## Cost

One request to the daemon, one `statvfs`, one pass over the backup directory (a few files a day), and a request per chat
for each message that is due: O(1) per run plus O(F) for the F backups kept. Messages: at most one per problem when it
starts, one every six hours while it lasts, one when it ends.

## Not covered

It watches this host. If the host itself is off, nothing is said: for that you need a second place that looks at this
one. It does not look at the CI runner, the Docker proxies or GitHub.
