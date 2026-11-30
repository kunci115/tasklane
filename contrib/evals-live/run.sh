#!/bin/bash
# Runs the model evals the way the agents run: in the daemon's own Docker sandbox, on its network and proxy,
# with the model credential the daemon uses. Start it yourself (`! contrib/evals-live/run.sh`): the credential
# goes into the environment of this one run and is never printed or written anywhere.
# usage: contrib/evals-live/run.sh [options of evals/run_evals.py]   (default: --repeat 3 --write-baseline)
# Environment: TASKLANE_ENV_FILE (default ~/.config/tasklane/env) and TASKLANE_DATA_DIR (default ./data of this checkout):
# set both to the ones the daemon uses.
set -u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
ENVF="${TASKLANE_ENV_FILE:-$HOME/.config/tasklane/env}"
KF="${TASKLANE_DATA_DIR:-$ROOT/data}/secrets/anthropic_key"
[ -r "$KF" ] || { echo "no readable key file at $KF" >&2; exit 1; }
# the four sandbox settings of the daemon, and nothing else of its environment (it holds other secrets)
for k in TASKLANE_SANDBOX TASKLANE_SANDBOX_IMAGE TASKLANE_SANDBOX_NETWORK TASKLANE_SANDBOX_PROXY; do
  v=$(grep -E "^$k=" "$ENVF" 2>/dev/null | tail -1 | cut -d= -f2- | tr -d "'\"")
  [ -n "$v" ] && export "$k=$v"
done
# a subscription token (from `claude setup-token`) and an API key go in different variables
case "$(head -c 10 "$KF")" in sk-ant-oat*) V=CLAUDE_CODE_OAUTH_TOKEN ;; *) V=ANTHROPIC_API_KEY ;; esac
export "$V=$(cat "$KF")"
cd "$ROOT" || exit 1
LOG="${TMPDIR:-/tmp}/tasklane-evals-$(date +%Y%m%d-%H%M%S).log"
[ $# -eq 0 ] && set -- --repeat 3 --write-baseline --json "$LOG.json"
nohup python3 evals/run_evals.py "$@" > "$LOG" 2>&1 &
echo "started (pid $!). The results are in $LOG when it ends (about 15 minutes for all cases, three times each)."
