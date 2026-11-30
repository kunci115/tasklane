# 14. Reports from the apps

A person who uses one of an organisation's own apps (an HR system, a document system, the websites) finds a bug and wants it fixed. They have no GitHub account and should not need one. The app's own button sends the report to the orchestrator, which makes it a ticket on the app's repository, where the usual flow takes over: triage, a person approves the plan, the agent works, CI, review, merge, a person releases.

Status: step 1 is built (this note, section 3). The form page, the "my reports" page and the link an app makes are step 2 and 3 (section 6). The flow was drawn for the owner on 2026-11-25.

## 1. Decisions

| Decision | Why |
|---|---|
| **An API, not an SDK in every language.** An app's server signs a short token and sends one JSON request. | The app side is about 10 lines (HMAC-SHA256 and a POST) in any language. An SDK for PHP, Python and JS is three programs to test, version and update in every app, for that much code. Everything that can change lives here, in one place, behind an `/api/v1` that is only ever added to. |
| **Plain HTTP on the LAN.** | The apps and this host are on one network, on different subnets that can reach each other. The token proves who sent a report; it does not hide its text, so a report must not hold personal data (the form says so). |
| **The app decides the repository, and tasklane checks it.** | A platform may write only to the repositories it was given (`TASKLANE_JWT_REPOS`). A secret that leaks reaches those and nothing else. |
| **What a person wrote is data.** | It is fenced in the issue and the ticket always waits for a person, whatever the repository's mode: an end user's free text must not start an unattended change. |
| **The reporter never needs GitHub.** | The app reads where its user's reports stand through the same API (`GET /api/v1/report`), in ten plain words. |

## 2. Flow

```
user clicks "report a problem" in the app
  -> the app's server signs a token (platform, person, repository, 15 minutes) and calls POST /api/v1/report
  -> tasklane checks the signature, the life of the token, the person's id, the repository against the platform's list,
     the limits (per person, per platform) and the duplicate rule
  -> the issue is made on GitHub by the App: the text fenced as data, label from-app; the ticket waits for a person
  -> triage (read only): a plan and a level; the floor rules read Indonesian as well as English
  -> a person approves (a team approver up to level 2, the owner at level 3), by the Telegram button or on the ticket
  -> develop in the sandbox -> pull request -> CI -> AI review -> merge to the development branch -> the owner releases
  -> the app asks GET /api/v1/report and shows its user: received / waiting for approval / in progress / fixed / released
```

## 3. The contract

**Token.** HS256 JWT, `Authorization: Bearer <token>`, signed with the secret of the platform (`TASKLANE_JWT_SECRETS=name:secret`). Claims: `iss` the platform name (1 to 32 letters, digits, `-`, `_`), `sub` the reporter (an opaque id of 1 to 64 letters, digits, `.`, `-`, `_`: **no `@`, no space**, so it can name nobody in an issue), `svc` the repository `owner/name`, `exp` at most 15 minutes ahead. The app signs a new one for each request.

**`POST /api/v1/report`**, body `{"title": "...", "body": "...", "context": {"page": "/leave/apply", "version": "2026.11.3"}}`.

- `title` 1 to 200 characters, one line (control characters become spaces). `body` up to 8000 characters. `context` is optional: at most 20 entries, keys of 1 to 40 letters, digits, `.`, `-`, `_`, values short text (cut at 300 characters, one line). Put what the app knows (page, version, role, request id) there, never personal data.
- `201 {"ref": "123", "duplicate": false, "status": "received"}`; `200 {"ref", "duplicate": true}` for the same title from the same person in a day; `401` (token: unknown platform, bad signature, expired, lives too long, `sub` not plain); `403` (the platform may not report to that repository); `404` (unknown repository); `409` (the repository is only watched); `422` (title, body or context not acceptable); `429` (the person's daily limit, or the platform's); `502` (the source could not make the issue).

**`GET /api/v1/report`** (the same token; `?limit=` 1 to 50, default 20) answers `{"reports": [{"ref", "repo", "title", "status", "updated_at"}]}`: the newest reports of the person in the token, on the repositories of the platform. Nobody else's are in it, and nothing of the plan, the code or an error.

| `status` | Where the report stands |
|---|---|
| `received` | seen; being read, or waiting its turn |
| `needs_info` | the team has a question (answered on GitHub for now) |
| `waiting_approval` | the plan waits for a person to approve it |
| `in_progress` | being worked on: written, checked, reviewed |
| `fixed` | merged on the development branch; not released yet |
| `released` | a release holds the change |
| `duplicate` | the same as another report |
| `declined` | the team decided not to do it |
| `expired` | closed because nobody answered |
| `with_team` | stopped; a person is looking |

The match that makes these words names every ticket state, so a state added later cannot go out without a decision about what the reporter is told.

**Settings.** `TASKLANE_JWT_SECRETS` (as before, platform names are checked now), `TASKLANE_JWT_REPOS=webapp=acme/webapp,shop=acme/shop+acme/shop-api` (a platform without an entry here may report nowhere; the journal says so at start), `TASKLANE_PLATFORM_DAILY_LIMIT` (default 200), `TASKLANE_USER_DAILY_LIMIT` (default 10, per person).

## 4. Cost

| What | Cost |
|---|---|
| Checking a token | O(length of the token) and O(R) over the R repositories of the platform, a handful |
| A report | one count through `tickets_platform_idx` (the platform's reports of the last day, at most the limit), one for the person through `tickets_reporter_idx`, one for the duplicate rule, one insert; one call to the source plug-in |
| Reading the reports | O(log n + k) for k <= 50, through the index on the reporter |
| Cleaning the text | O(n), n <= 8000 characters plus 20 context entries |

## 5. Risks

| Risk | Control | Residual |
|---|---|---|
| A platform's secret leaks | It reaches only the repositories that platform was given; a token lives 15 minutes; the platform has a daily limit; every report is in the audit log (`report.received`, without its text); every ticket waits for a person | Anyone holding the secret can write tickets to those repositories, up to the limits, until it is changed |
| A user writes instructions for the agent | The text is fenced as data and says so; the ticket always waits for a person; the agent works in a sandbox with no secret; the diff is scored again before a pull request | A person who approves a plan without reading it |
| A user mentions people or teams, or breaks out of the fence | `sub` cannot hold `@`; the text sits in a fenced block where GitHub does not make mentions, `~~~` is broken up, control characters are dropped; the title is one line | None found |
| A flood of reports | Per person (10 a day), per platform (200 a day), and a person must approve before the agent works | The triage of each report costs tokens; the platform limit bounds it |
| An Indonesian report is not scored as risky | The floor rules know Indonesian words (pay, salary, access rights, personal data, passwords); the diff is scored by path as before | A risk the words do not name: the person who approves decides |
| The report holds personal data | The form says not to; `context` takes short text only; the token does not hide the text on plain HTTP | A user who writes it anyway: the issue is on a private repository |

## 6. Next steps

1. **Done (this note).** The repositories each platform may write to, the fence, the approval, `GET`, the limits, the Indonesian floor rules.
2. A form page and a "my reports" page that the orchestrator serves itself (an app only makes a link that holds a token), screenshots kept on this host behind that link, and a `dry_run` that checks a token and a repository without making a ticket.
3. The app: a ticket on its repository to add the menu and the code that makes the link; the agent writes it, a team approver approves.
