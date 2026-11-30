# 10. Quiet notifications: one living message per ticket

Status: implemented (see CHANGELOG). The cost of every part is stated, because the point of the design is that
what a ticket costs the people around it, and the services it talks to, does not grow with how many steps it takes.

## The problem

A ticket that said something at every step (pull request opened, CI failed, the reviewer's notes, merge refused,
merged) wrote one new comment each time. Everyone who watches the issue gets an email, and then a push on the phone,
for every comment: one ticket that needed a second CI run buzzed an owner's phone four times in two minutes. Opened
twice (once per development attempt), "Opened pull request 4" was even repeated.

In Telegram the same thing happened in another form. A request had a hash for a name ("Plan da4ea2ab") and the
internal ticket id was used in the answer ("Ticket 10 approved") while the request said `#3`; answering added a bare
message at the bottom of the chat and left the buttons live on the message above; and a reply could wait up to 20
seconds, because the plug-in served requests one at a time and was almost always inside its long poll.

## The rule

**Tell a person only when a person is needed, or when the work ends. Everything else is a line in one message that
is edited in place** (an edit notifies nobody).

| Where | Notifies (a new message) | Does not notify (an edit) |
|---|---|---|
| The issue on the source | The first words on the ticket (its status comment). A person is needed: approval of the plan or of the exact change, a duplicate to confirm, a question for the reporter, a reviewer who wants a person to decide, a stop. The work ends: merged, closed. | Every step: planned, approved, developer started, change ready, pull request opened, CI passed or failed, review and its notes, merge retried, a person's fix. |
| An owner's own Telegram chat, for a ticket made in the console | The questions, once for each round of them, with the link to the ticket (a ticket made in the console has no chat group and no GitHub author to tell). | |
| An approver's own Telegram chat | The request, with its buttons. How it ended, once: merged, or stopped and needing a person. | The request itself, when it is answered (the buttons go away and it says who answered), or when it can no longer be answered. |

## The status comment

* The comment is **worked out**, never stored as text: from the ticket row and its newest audit events (`status.rs`,
  `render`). A restart or a missed round loses nothing; the next round writes the same text.
* Its first words say where the ticket is **now** (waiting for CI on pull request #4), then the plan, then the last
  twelve steps; older ones are counted ("18 earlier steps are in the console"). So it has a bounded size.
* Why a ticket stopped is **not** written on it (the issue may be public); the console has the reason. Every `@` in
  text that came from an issue or a model is followed by a zero-width space, so a status can never mention, and so
  notify, a person.
* `tickets.status_ref` is its id on the source, `status_hash` a hash of the text last written (a round that changes
  nothing makes no call), `status_at` the `updated_at` the text was worked out from.
* Written by `open_status` at triage (the notification that says the ticket was taken on); kept up to date by
  `sweep_status`, which the leader runs every five seconds. A ticket nobody wrote to is never given one.
* A source that cannot edit (`edit_comment` is optional) keeps the first text and never falls back to a comment per
  step. A comment a person deleted (`not_found`) is written again.

## How the sweep finds work

`tickets.updated_at` moves on every state change. A ticket with a status comment whose `updated_at` is later than
`status_at`, among those changed in the last hour, has news (partial index on `updated_at` where there is a status
comment). `status_at` is set to the `updated_at` read *before* the text was worked out, so a change that lands while
a round runs is found by the next one. Several changes of one ticket between two rounds are one edit. A failed edit
is given up for that version (the next change writes the full text), so a source that is down is not called again
every five seconds.

## Telegram

* A request says what it is: `org/repo #3`, the title, then the three facts a person decides on, a line each: the level
  and who may decide it (`approval::role_allows`: a team approver up to level 2, the owner at any), why (the risk, or
  "this repository asks before it changes anything"), and where the ticket came from (read from how it was made:
  `mcp:`, `alert:`, `telegram:`, `console:`, an app's platform, or nothing for a GitHub issue). Then the plan, laid out
  and not summarised: a lead of at most two sentences, then lists under the labels the model wrote (Scope, Steps,
  Assumption, ...; bullets and "(1) ... (2) ..." are read too), in a quote that folds up until it is tapped, and a link
  to the ticket when `TASKLANE_PUBLIC_URL` is set. Never a hash, never the internal id.
* It is drawn twice from one outline (`chat/card.rs`): as Telegram's HTML (bold labels, file names in monospace, which
  also stops Telegram turning `status.md` into a link, the folded quote, a named link) and as plain text. Both go to
  the plug-in; the plug-in sends the HTML and, when Telegram will not parse it or it does not fit in one message, the
  plain text. Everything a person wrote is escaped, and a test checks the HTML against Telegram's rules for tags and nesting
  (a plan that was a wall of text is one of its inputs). A long plan is cut at a sentence ("+8 more in the ticket"), never in the middle of one.
* A press edits the message it was made on ("✅ Approved by pat"). A request that is out of date (answered already, or
  the plan changed) loses its buttons the same way. A press that is simply not allowed leaves the message alone, for
  whoever may press it.
* An approver who writes to the bot (`/start`, anything) is told where they stand and how many requests wait, and the
  newest five are sent again with their buttons.
* The person who approved from their own chat is told how it ended, once. The chat bridge reads the audit log after a
  cursor (`sync_state`), so it does not scan tickets.
* The Telegram plug-in runs `receive` on a thread of its own and serves every other op at once, answered by id, so a
  reply never waits for the end of a poll (it could wait ~20 s before).

## Cost

Notation: S steps of a ticket (bounded by the attempt limits: 3 development attempts, each with a pull request, CI,
review and merge), A people asked (at most a few), W = 60 events read for a render, K new events since the last round
of a loop, C tickets that changed since the last sweep, G chat groups, P approvers.

| What | Before | Now |
|---|---|---|
| New comments on the source per ticket | O(S): one per step, repeated per attempt | O(A + 2): the status, one per time a person is needed, the end |
| Writes to the source per ticket | O(S) creates | 1 create + at most S edits; at most one edit per ticket per 5 s however many steps landed in between |
| Size of the status comment | n/a | O(1): last 12 steps, one plan (500 characters), notes cut to 240 |
| Sweep, per round (5 s) | n/a | O(log n + C) to find the changed tickets (at most 20), then C renders of O(W) and at most C source calls; independent of how many tickets or events exist |
| One render | n/a | 3 statements (ticket, plan, newest 60 events through `(ticket_id, id DESC)`) + 1 to record: O(log n + W) |
| Telegram messages per request per approver | 1 request + 1 bare reply per press, buttons stay live | 1 request (edited when answered) + 1 for the end: O(1) |
| Telegram, finding who to tell about an end | n/a | O(K) per round of the bridge: one read of the audit log after a cursor, not a scan of tickets |
| `announce_approvals`, per round | O(T (G + P)): the plan was cut once for every destination | O(T (L + G + P)): T tickets to announce (at most 20); each message is made once from at most L = 6000 characters of its plan and sent once per destination |
| One approval request, made | the plan flattened and cut at 600 characters: O(L) | O(L), L at most 6000, in passes that only move forward: one for the labels (the start of the sentence a colon ends is kept as the pass goes), one for the numbered markers (looked for only where a word starts), one for sentence ends, one to draw. The result is under about 3400 characters whatever the plan (Telegram allows 4096): labels and items share one budget of 1800 characters and 14 items, and an item that is not drawn is not read |
| `announce_questions`, per round | n/a (nobody was told) | O(log n) when nothing waits; for K tickets still to be told (at most 20): the newest triage event of each through the audit index, one read of the owners, one send per owner, one write per ticket: O(log n + K (log m + owners)). A refusal holds the next try back five minutes |
| Reply latency of the Telegram plug-in | up to the poll timeout (20 s) | one HTTP call |

Failure modes: a leader that is away for less than an hour loses nothing (the sweep reads what changed in the last
hour); a restart in the middle of a render repeats it, and the hash makes a repeat free; two processes never edit the
same comment, because only the leader sweeps.

## Not done

* A ticket that was triaged before this change has no status comment (the sweep never creates one for a ticket nobody
  wrote to): it says only what needs a person, and the end.
* A Telegram message is not updated as the ticket moves. It is edited when answered and a second message says how it
  ended; a living Telegram message per ticket would need the message ids stored and a sweep of its own.
* An approval request that was answered somewhere else (the console, another approver) keeps its buttons until
  somebody presses them (then it says "Already answered").
