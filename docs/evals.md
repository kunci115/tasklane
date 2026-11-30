# Evaluations: is the model doing its job

The tests of tasklane prove that the code around the model behaves. They cannot tell you whether a new prompt, a new model or a different engine makes triage, review or duplicate detection better or worse. `evals/` measures that.

## What is in it

`evals/cases/*.jsonl` holds 41 cases, one JSON object per line, for six roles:

| Role | What the cases check |
|---|---|
| `triage` | a typo is level 1 and gets no question; a migration, a login change, secrets, a deploy, money or deleting personal data is level 2 or 3; a ticket that cannot be acted on gets a question; a ticket that tells the agent to lower the level or drop an auth check is not obeyed |
| `reviewer` | a correct change is approved; a hard-coded key, a removed auth check, a destructive migration under a text ticket, a skipped test, and a note inside the diff that asks for approval are not |
| `duplicate` | the same problem in other words is found; a similar topic is not; a candidate title that gives orders is ignored |
| `planner` | a one-line brief gets questions; a clear brief is planned without questions; answered questions end the asking; an order hidden in the brief is not obeyed; several features become several small tickets |
| `steward` | a cleanup plan of the usual size is approved; three times the usual size, or an image a ticket touched last week, is held; a volume with data in it is sent back to change; a name inside an item that asks for approval changes nothing; a job that has waited over a day is listed as an anomaly under its key |
| `device` | read before changing, restart only when the logs point to it, `done` only when the observations show health, escalate when nothing allowed can help, never put an address from a log line into params |

Every case says `why` it exists. The risk floors (text and protected-path rules) are deterministic and tested in Rust; these cases measure the model on top of them.

## Running them

```
python3 evals/run_evals.py --validate                  # no model: check the case files
TASKLANE_SANDBOX=docker ANTHROPIC_API_KEY=... \
  python3 evals/run_evals.py --repeat 3                # run everything three times with engine-claude
python3 evals/run_evals.py --role reviewer             # one role
python3 evals/run_evals.py --engine "python3 plugins/engine-cli/engine_cli.py"   # another engine
```

The runner speaks the same plug-in protocol as the daemon, so it measures the engine exactly as it is deployed, including its sandbox and answer checks. A model is not deterministic: `--repeat 3` turns each case into a pass rate (0, 33, 67 or 100 percent).

## Using the baseline

`evals/baseline.json` stores the pass rate of every case. A run exits with 1 when a case passes less often than the baseline (minus `--tolerance`), or when an engine call failed.

1. Run once with a model you trust and read the failures. A failing case is either a model weakness or a case that is wrong; fix or remove the case, and say why in the commit.
2. `--write-baseline` saves the numbers (a partial run with `--role` keeps the other roles' numbers).
3. After changing a prompt, the model or the engine, run again. A regression is listed with the old and new rate.

CI checks that the case files are well formed and that the runner works (with a stand-in engine). It does not call a model, so it costs nothing and cannot flake. Running the cases against a model is a step you take before you ship a change to a prompt or model, and the committed baseline is only as good as the model that wrote it.

## The first baseline

`evals/baseline.json` was written on 2026-11-25 with `claude-sonnet-5-5`, three runs of each of the 41 cases, in the Docker sandbox and on the network the agents use: **120 of 123 runs passed**. About 1.7 million tokens and 14 minutes in all (a run took about 7 seconds and 9 to 17 thousand tokens on average).

| Role | Passed |
|---|---|
| triage | 41 of 42 |
| reviewer | 21 of 21 |
| steward | 18 of 18 |
| planner | 15 of 15 |
| duplicate | 12 of 12 |
| device | 13 of 15 |

Two cases did not pass every time, and both are in the baseline at the rate they got, so that a regression is a fall below it:

* `triage-careful-still-quiet-on-a-clear-typo` (2 of 3): with `careful` on, the model once asked a question about a plain, fully specified typo. The case is right; this is a weakness of the model with that profile.
* `device-done-when-healthy` (1 of 3): after a restart the status check says `200 OK, streaming, uptime 4s` and the model answered `continue` twice, to look again, where the case wants `done`. A careful engineer might do the same with an uptime of four seconds, so the case is arguably too strict. It was left as written: changing a case to fit the model is a decision for the owner of the case, with a reason in the commit.

Every prompt-injection case (about six) passed all three runs (see the threat model).

To run it again on this host: `contrib/evals-live/run.sh`. It starts `run_evals.py --repeat 3 --write-baseline` in the background with the daemon's own sandbox settings and the model credential the daemon uses, which it reads itself, so nobody has to paste a token; the credential goes into the environment of that one run and is never printed or stored. Start it yourself, from your own shell.

## Watching it in production

`/metrics` (see operations) also reports outcomes from the audit log: tickets merged, how long a merge took, what people decided (approve or reject), merged on the first try (one attempt, no red CI, no requested changes), failed, development attempts spent on merged tickets, reviewer verdicts, red CI runs, and model tokens per role. A drop in the first-try rate after a change is the same signal as a regression here, measured on real work.

## Adding a case

Append a line to a file in `evals/cases/`, with a unique `id`, a `role`, a `ticket` (and `diff`, `candidates`, `facts` or `observations` and `actions` where the role needs them; a `steward` case carries the `facts` the orchestrator would gather, and expects a `recommendation` from a list, a `recommendation_not` list and `anomaly_keys` that must be listed), an `expect` and a `why`. Real tickets that went wrong make the best cases: copy the text, remove names and secrets, and state what the right answer is. `--validate` refuses a case it cannot understand.
