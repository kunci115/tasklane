# 12. The office view: the agents at their desks

Status: implemented (see CHANGELOG). The cost of every part is stated, as in notes 10 and 11: the page polls, so what a
poll costs must not grow with the history of the system.

## The problem

The live map draws the whole system as a galaxy: repositories in a ring, tickets as dots, the agents as nodes that glow
while they work. It shows the shape of the work well, and it is what an owner opens to see where tickets pile up. It
does not answer the question asked first, every time: who is working right now, on which ticket, for how long, and
what are they doing at this moment? A glowing node names no ticket, has no clock and no action, and means nothing to a
person who did not build it.

## What it does

A second view on the same page, chosen with the **Galaxy / Office** switch at the top (the choice is remembered, and
`/map?view=office` opens it directly). It is a small office seen from above:

* Every kind of agent has its desks and an employee for each desk: two triage, one or two developer (as many as
  `TASKLANE_MAX_DEV` allows, at most two), two reviewer, two for pull requests and merges. An employee sits down at a
  desk when a job starts, with the lamp on and the screen lit, and gets up when it ends and walks to the break room.
  Nobody sits at a desk that has no task.
* **A card over each desk in use** says who, how long the task has run, the ticket (`web-app#275`) and what the agent
  is doing this moment ("Editing app/Modules/…"). Hovering shows the ticket's title, its state and level and the last
  four things the agent did; clicking opens the ticket.
* **What waits lies on trays**, in the part of the office where it waits: new tickets in the inbox, planned ones at the
  triage desks, queued ones at the developers', reviews and pull requests at theirs. The tab of each folder has the
  colour of the level of the most serious ticket on the tray (blue, amber, red).
* **What needs a person lies on the amber desk** of the glass office ("You"): approvals, failed tickets, possible
  duplicates, stopped ones. A bell shakes while something waits there.
* **Tickets in CI light the lamps of the CI lab**, one lamp each.
* **A ticket that changes place is carried there**: a folder flies from the inbox to the triage desk, from CI to the
  reviewer, from the failed pile back to the developers. A new ticket comes in through the door.
* **A merge is stamped**: the folder goes to the pallet, MERGED appears with confetti, and the pallet holds a box for
  every merge of the last 24 hours (twelve at most). A red CI run lets off a puff of smoke.
* **The strip above the room** counts the agents at work, the tickets that need you, the tickets waiting and the merges
  of the day. When the work is paused the lights go down, the strip says so and everybody is asleep.
* **A *Full screen* button** in the strip draws the room as large as the screen allows, for a screen on the wall.
* **Day and night follow the browser's clock** (windows and lighting), because an office that is always midnight looks
  closed.

What is real and what is decoration: everything that means something (who sits where, what lies on a tray, the cards,
the flights, the stamp, the boxes) comes from the data. The blinking cursor, the steam of the coffee machine, the
clock hands, the people at the table talking and the names are decoration. The names are fixed per desk and say
nothing about a model or a run. With `prefers-reduced-motion` nobody walks (they are simply where they should be), no
particles are drawn and the picture is redrawn twice a second.

## The data

`GET /map/office`, behind the same session as `/map/data`, one small document:

| Field | Content |
|---|---|
| `busy` | one entry per job running now (triage, develop, review, pr, merge) and per console review of a pull request: agent, ticket, repository, number, title, state, level, seconds since the run began, the last thing it did (`doing`) and the last four (`lines`) |
| `tickets` | the tickets in the pipeline (14 states, newest 120) with repository, number, title, state and level |
| `merged` | merges of the last three minutes, so the page can stamp them once |
| `merged_24h` | how many merged in the last day |
| `desks.develop` | developer desks to draw |
| `paused`, `now` | the pause switch and the server clock |

What an agent is doing comes from the live log the engine already writes for the ticket page (`live/t<id>.jsonl`, scrubbed
of secrets by the engine). A log is believed only while the run lasts: the same rule as the ticket page (it has not
ended and it moved in the last 90 seconds), and only for the three kinds of job that write one; a pull request or a merge
shows the state of the ticket instead.

## Cost

Notation: R jobs running now (at most the workers, 3 here), A tickets in the pipeline (at most 120), M merges of the last
three minutes (at most 10), N all rows of the table concerned, P people and D desks (8), V nodes of the lanes (about 45),
F folders in the air and K particles (both bounded, they live for two seconds).

| What | Cost |
|---|---|
| `/map/office`, database | 6 statements: the pause switch, the hidden repositories, the running jobs O(R) through `jobs_lease_idx`, the pipeline O(A log N) through `tickets_state_idx`, the merges O(log N + M) and their count of the day O(log N + k) through `audit_action_idx (action, at)` |
| `/map/office`, files | R reads of at most 1 KiB at the start and 8 KiB at the end of a log: O(R) however long a log is |
| Response | 2 to 8 KiB, never more than a few tens of KiB |
| When nobody has the Office view open | 0: nothing polls. The galaxy stops drawing and asking while the office is the view on show, so one page costs the server one poll loop, not two |
| Page, per poll (every 2 s while the view is on screen and the tab is visible) | O(A + P): compare the tickets with the last look, give the tasks their desks in O(R · D), walk in O(V + E) only the people who change place, and rewrite the list for screen readers only when its words changed |
| Page, per picture (about 15 a second) | O(P + D + F + K) rectangle fills, roughly 1,500, one light layer and one cached picture of the room. The room is drawn again only when the page changes size |
| Memory | three canvases the size of the picture and a few hundred small objects |

Failure modes: when the server cannot be reached the picture greys and says so, and the page asks again in 5 seconds;
an expired session sends the page to the sign-in; a log that is missing, finished or old shows the state of the ticket on
the card instead of an action; a failed query leaves the field empty, as on the galaxy; more tasks than desks (a third
developer when `TASKLANE_MAX_DEV` is above two) leave the extra task without a chair: it is in the count and on the tray.

## Security and privacy

* The same session as the rest of the console; no new write.
* A repository hidden with the button or on the list in the code is left out of the jobs, the tickets, the merges and
  their count (a test hides one of each).
* The text of a log is what the engine had scrubbed, cut to one line of 110 characters. The page writes every word with
  `textContent`; the only address it builds is `/tickets/<number>`.

## Not done

* Live only. The replay of the galaxy has no counterpart here; it would need who-sat-where to be derived from the audit
  events, which hold the state a ticket went to but not which agent held it.
* At most two developer desks. The parts of the office stand in the order the work flows (Inbox, Triage, Developers, CI lab,
  Review, You, Release, Break room), reading left to right and top to bottom. A wide page shows two rows of four; a page
  narrower than 560 px shows four rows of two, so a phone shows the whole room without scrolling sideways. `layoutFor(n, mode)`
  builds either; each part keeps the size it was designed in and its furniture is moved down or up to its row (`dy`).
* The people do not remember a walk across a reload (they are placed where they should be), and nothing is heard.
* The names and faces are fixed. Showing the model behind a desk waits for the engine to report which model ran.

## Testing

* `node --test assets/office.test.js`, run by CI: states to places, lanes (every desk and corner of the break room
  reachable from every other, by straight steps), seats, flights and trays.
* Rust: the reading of a log (missing, running, ended, quiet, very long, half written) and the endpoint (who works, what
  waits, a finished log is not work in progress, hidden repositories).
* The picture itself was checked by eye on a scratch instance with a seeded database, by day, at night, with a merge, with
  nobody at work, paused and on a phone width.
