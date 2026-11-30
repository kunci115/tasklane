# 09. Repository environments: what a repository needs before an agent can work on it

Status: phase 0 and the Python slice of phase 1 are built (see "Phases"). The security limits below are what the code keeps.

## The problem

The developer agent runs in one Docker image for every repository. That image holds the Claude CLI, `git` and `node`. It has no network except the model API. The agent may run `git status`, `git diff`, `git log` and one test command that a person typed in the repository's settings.

For a repository that is not a Node project this means the agent writes code it can never run. Found on a real run (a Python ETL service): the agent said "Bash is denied" and opened a pull request without having run one test. Setting a test command would not have helped, because `python3` is not in the image, and the agent cannot install anything because there is no network.

The same would happen for a Rust, Go or Java repository.

## What exists today (checked in the code)

| Part | Where | What it does |
|---|---|---|
| Detection | `detect_facts` in `plugins/source-github` | Reads the repository's language and suggests a test command from the files it finds (`pyproject.toml`, `pytest.ini`, `tox.ini`, `setup.py` give `pytest`; `package.json` gives `npm test`; `Cargo.toml` gives `cargo test`; `go.mod` gives a Go command). The result is stored as repository facts. Nothing is installed. It looks only at the names in the repository root, so a Python repository with `requirements.txt` and a `tests/` folder but no `pyproject.toml` or `pytest.ini` gets **no** suggested test command. |
| Sandbox image | `TASKLANE_SANDBOX_IMAGE` | One image for every repository, set by the operator. |
| Network | `TASKLANE_SANDBOX_NETWORK`, `TASKLANE_SANDBOX_PROXY` | An internal network plus an allowlist proxy; by default only `api.anthropic.com`. |
| Commands the developer may run | `DEV_BASH`, `agent_profile.test_command` | `git status/diff/log`, `chmod +x/-x`, and exactly one test command. |
| Disk | the disk cleaner | Keeps the newest five tags of an image repository and never touches an image a container uses or a name in `TASKLANE_GC_PROTECT`. |

So the orchestrator already knows what a repository is. It does not yet give the agent a place where that knowledge can be used.

## Goals

1. The orchestrator works out what a repository needs and prepares it, once, without a person doing it by hand.
2. The agent can run the repository's tests, offline, in the sandbox.
3. Preparing an environment never puts a secret or a ticket's code at risk.
4. A repository whose environment could not be prepared still works as today. Nothing is blocked.

Not goals: running databases or other services next to the agent, giving the agent a network at run time, installing anything from a ticket branch.

## Design

### 1. Detect the recipe

From the files of the default branch at one commit, the plug-in reports a recipe:

| Language | Signals | Environment |
|---|---|---|
| Python | `requirements.txt`, `pyproject.toml`, `uv.lock`, `poetry.lock`; version from `.python-version`, `requires-python` or `runtime.txt`, else a default | Python of that version and the dependencies, in `/opt/venv` |
| Node | `package-lock.json` (pnpm and yarn are refused with their reason), in the root or up to two directories down | dependencies from the lock file, one project at a time |
| Rust | `Cargo.lock` | toolchain and fetched crates |
| Go | `go.mod` and `go.sum`, in the root or up to two directories down | an official toolchain pinned by checksum, and the modules |

The first slice is **Python only**, and it includes the missing rule above: `requirements.txt` plus a `tests/` folder means `python -m pytest -q`. The others follow the same pattern once it has been proved.

The recipe is data (language, version, list of dependency files and their hashes). It is shown on the repository's card, so a person can see what the orchestrator concluded and correct it.

### 2. Build one image per environment, outside the sandbox

The orchestrator builds an image `tasklane-env/<owner>-<repo>:<hash>` that starts `FROM` the sandbox image (so the CLI, `git` and the agent wrapper stay) and adds the runtime and the dependencies in a layer. `<hash>` is the hash of the recipe version, the base image digest and the contents of the dependency files. The same inputs give the same tag, so a build happens only when something changed.

Properties of the image:

- The dependencies live in the image, which is read-only at run time. The agent cannot change them.
- No credential is in the image, in a build argument or in the build context. The build context holds only the dependency files, copied from the default branch, never the repository.
- `PYTHONDONTWRITEBYTECODE=1`; tests write only in the work directory and `/tmp`, which are already the only writable places.
- A size cap (default 3 GB) and a time cap (default 10 minutes). Beyond either, the build fails.

### 3. How the build reaches the package index

The build runs in a **builder container**, not in `docker build`. The container starts from the sandbox image, on a Docker network created with `--internal` (no route out), next to a second instance of the egress proxy that already exists (`docker/egress-proxy`), allowing only the package hosts (for Python on Debian: `pypi.org`, `files.pythonhosted.org`, `deb.debian.org`, `security.debian.org`). The proxy is the only thing the builder can reach. The builder installs the runtime and the dependencies, then the orchestrator commits the container as the environment image.

`docker build` was not used because its build steps cannot join a custom internal network under BuildKit; an `HTTP_PROXY` build argument would be advisory only, and a build script could ignore it and connect directly.

Because the proxy accepts only `CONNECT host:443`, apt is switched to `https` mirrors.

**Verified (phase 0, on the live host, 24 Nov 2026), for a Python ETL service:**

| Check | Result |
|---|---|
| Build, Debian Python 3.11 plus `requirements.txt` plus `pytest` | 33 seconds |
| Image size | 514 MB, 47 MB more than the 467 MB sandbox image |
| Direct connection from the builder network to `1.1.1.1:443` and `93.184.216.34:443` | `ENETUNREACH` |
| Name lookup from the builder network without the proxy | `EAI_AGAIN` |
| Proxy `CONNECT` to `pypi.org` | allowed (200) |
| Proxy `CONNECT` to `example.com` and `github.com` | refused (403) |
| The repository's tests in the new image, with the sandbox's own flags (read-only root, internal network, all capabilities dropped, non-root user) | `tests/`: 301 passed, 5 skipped, in 7 seconds, offline |

The five skipped tests need a real worksheet file that is not in the repository.

Consequence for the recipe: the Python version is the one the Debian base provides (3.11). Another version needs another source (a standalone Python build, with another host on the allowlist); that is an open question below.

### 4. When an environment is built

| Trigger | Build? |
|---|---|
| A person turns on **Prepare environment** for a repository | Yes, once |
| The dependency files of the default branch change | Yes, queued, one at a time, outside the development concurrency limit |
| A ticket's branch or pull request changes the dependency files | **No.** The ticket runs with the environment of the default branch. The new dependencies take effect only after the change is merged and the environment is rebuilt. The agent is told this. |

The last row is the important one: what a ticket writes can never change the environment the ticket's own tests run in, and no code from an unreviewed branch is run during a build.

Preparing is **opt-in per repository**. Installing dependencies runs code from the package ecosystem (an `sdist` can run a build script), the same trust a repository already gives its own CI. A repository nobody turned it on for is never built.

The repository card shows the state: not prepared, building, ready (hash, age, size) or failed (the reason).

### 5. Using it

When a developer run starts, the orchestrator passes the repository's ready image to the engine. The engine accepts only the global sandbox image or an image whose name starts with `tasklane-env/`, so a repository setting cannot name an arbitrary image.

The test command defaults from detection (for Python, `python -m pytest -q`, only if there are tests) and a person can change it. The allowlist stays as it is: the agent may run that one command, `git status`, `git diff` and `git log`. It cannot run `pip`, a shell or other programs. The system prompt says what is installed and that there is no network.

If the environment is missing or failed, the run uses the global image exactly as today, and the plan can say that nothing was run.

### 6. Disk

Environment images are large. They are tagged by repository, so the cleaner's existing rule (newest five tags per image repository, never one in use) applies. The newest ready image of each repository is protected by a pattern (`tasklane-env/*`) so a quiet week does not remove the environment a repository is about to use.

### 7. Data

One new table:

| Column | Meaning |
|---|---|
| `service_id` | the repository |
| `recipe` | detected recipe (language, version, dependency files and hashes) |
| `dep_hash` | the tag suffix |
| `image` | full image name once built |
| `state` | `off`, `queued`, `building`, `ready`, `failed` |
| `base_sha` | default-branch commit the files were read from |
| `size_bytes`, `built_at`, `error` | for the card and the cleaner |

A new job kind, `env_build`, runs one build with a lease and a heartbeat like any other job.

### 8. Go, and projects in directories

The repository this phase was built for has a Go API in `api/`, a Go tool in `tools/extract/`, an Astro site in `web/` and a React admin in `admin/`. Before this phase an environment could hold one Node project, at the root or in `frontend/`, and no Go, so nothing of that repository could be run.

**Finding the projects.** `Workspaces::read_root` reads the root's entries, then looks for `go.mod`, `go.sum`, `package.json` and `package-lock.json` in the root and at most two directories below it, with three `git ls-tree` calls (the root, then every directory one level down in one call, then every directory two levels down in one call) and one `git show` per file it keeps. Directories that hold dependencies, build output or assets (`node_modules`, `vendor`, `dist`, `public`, `docs`, `data`, ...) and hidden ones are not entered, names with anything but letters, digits, `.`, `_` and `-` are not used (they are written into shell scripts and into paths of the image), and at most 200 directories per step and 40 files are read. A Node project is a directory with a `package.json`; at most four are prepared, each installed under `/opt/env/<directory>` with its own check `node-check-<directory>`; a Go repository is one part whatever the number of its modules (at most six), because there is one toolchain and one module cache.

**The toolchain.** Debian's Go is too old for any `go.mod` written this year, so the build downloads the official release from `go.dev` (it redirects to `dl.google.com`) and checks its SHA-256 against the value pinned in the code before unpacking it; the pinned values are those go.dev publishes for the newest patch release of each minor version this build keeps up with, and a table entry is added when a new minor version comes out. The one used is the oldest that is at least what the `go` and `toolchain` lines ask for, so a module is built with what its CI most likely uses. Go itself never downloads a toolchain (`GOTOOLCHAIN=local`). The download is done by the image's Node (`NODE_USE_ENV_PROXY=1`, so it goes through the proxy like everything else) because the image has no `curl` and installing one would need `apt` for a single download.

**The modules.** `go mod download` in a directory that holds only that module's `go.mod` and `go.sum`, from `proxy.golang.org`. Go checks each download against `go.sum`, which the repository committed, so the checksum database is not consulted (`GOSUMDB=off`) and one host less is allowed. Module code is not run: there is no `go generate`, `go install` or `go run`, cgo is off, and a `replace` that points at a directory of the checkout is refused because the build has no checkout.

**Running the check in the sandbox.** Two facts of the sandbox decided the shape of `go-check`, and both were found by running it, not by reading: `/tmp` and `/home/agent` are tmpfs mounts and Docker mounts a tmpfs `noexec` unless told otherwise, so `go test` failed with `fork/exec ... permission denied`; and compiling the standard library takes 43 of the 60 seconds of a first run on two CPUs, which is half of the two-minute default limit of the agent's shell tool, and more on a busy host. So Go's temporary files and build cache live in `/work/.tl-go`, which is on the host's disk (programs can run there) and holds a `.gitignore` containing `*`, so it never reaches a commit even if the run is cut short; and the standard library is compiled once at build time into `/opt/env/gocache` and copied to the checkout on the first run (a first check went from about a minute to 22 seconds, a second takes 4). The sandbox itself is unchanged: its mounts, limits and the single allowed test command stay as they are.

A package that embeds a directory only a build makes (`//go:embed all:dist` in a repository whose CI runs `mkdir -p api/adminui/dist && touch ...` first) does not compile in a fresh checkout. `go-check` asks `go list` for the embed patterns, and for a pattern that is a plain directory name that does not exist it makes the directory with one placeholder file for the length of the run, then removes it.

**Cost** (M modules, P Node projects, D directories listed, F files kept, n bytes of manifests):

| What | Cost |
|---|---|
| Finding the projects, every ten minutes per repository with an environment | 3 `git ls-tree` calls over at most 2 x 200 directories and the root, plus F <= 40 `git show`: O(D + F), not the size of the repository |
| Detecting the recipe | O(n): one pass over each `go.mod` (<= 200 KB), one parse of each `package.json` and lock file (<= 8 MB), at most 6 + 4 projects |
| One build, only when the inputs change | the toolchain (67 MB, once), `go build std` (43 s on two CPUs), one `go mod download` per module with requirements, `npm ci` per Node project. Measured on a Go monorepo with two Node projects: 128 s; 740 MB as Docker counts it |
| The check | copying the compiled standard library once per checkout (170 MB), then per module one build, one vet and one test run, and what they do. Measured: 22 s for the three Go modules the first time, 4 s the second |
| Disk | about 450 MB per environment for Go (270 toolchain, 170 standard library, 9 modules) on top of the Node projects; the cleaner's keep-five rule applies as before |

**Risks.**

| Risk | Control | Residual |
|---|---|---|
| The toolchain archive is replaced on the way | SHA-256 pinned in the code, checked before unpacking; only `go.dev` and `dl.google.com` are reachable for it | None short of a break in SHA-256 |
| A module is replaced on the way or in the proxy | Go checks it against the committed `go.sum` | A `go.sum` that was wrong when it was committed |
| A module runs code during the build | The build only downloads and unpacks; no generate, install, run or cgo | The same trust as the repository's own CI when the checks run, in the sandbox, without a network |
| A directory name from the repository reaches a shell script | Names are limited to plain characters, at most three levels, none hidden, and none that the image already uses (`bin`, `go`, `gomod`, `node`, `tools`) | None found |
| The placeholder logic deletes something | It removes only the paths it created in that run, recorded in a file in the checkout; the sandbox could already delete anything it can write | None beyond the sandbox's own limits |

Not done: private modules (the proxy cannot serve them and the build has no credentials), `go.work`, cgo, `-race`, Rust, and a way to give a repository's checks environment variables other than in the test command.

## Risks and controls

| Risk | Control | Residual |
|---|---|---|
| A malicious or compromised dependency runs code during the build | Opt-in per repository; only default-branch files; no secrets, no repository, no host mounts in the build; allowlist proxy to the index only; size and time caps | The build can run that code. It cannot see a secret or reach another host. The same trust as the repository's own CI. |
| A poisoned environment makes tests pass wrongly | Tests are one input; the reviewer and CI (when there is one) still decide; the image tag is a hash of its inputs and is listed on the card | The agent's view of "tests pass" depends on the environment |
| A ticket changes `requirements.txt` to widen its own environment | The environment comes only from the default branch | None for that ticket |
| The registry or proxy is down | The build fails, the repository keeps its last good image or the global one, nothing blocks | Tests are not run until the next successful build |
| Images fill the disk | Size cap; the cleaner's keep-five rule; one protected newest image per repository | Needs the disk card to be watched |

## Phases

0. **Spike. Done**, see the table above. The 3 GB and 10 minute caps are far above what this repository needs; they stay as ceilings.
1. **Python slice. Done.** Recipe detection, table `repo_envs` (migration 0038), a loop in the daemon instead of a queue job (builds are per repository, not per ticket, and a row is claimed with an update so two daemons cannot build the same one), per-run image selection with the name check in the engine, the repository card with the opt-in switch and state, the default test command, documentation and tests (detection, requirements checks, a build with a recording fake Docker, the engine's name check, the fallback to the shared image, the card). Not done: a protected pattern for the cleaner (its keep-five rule was enough so far).
2. **PHP (composer). Done**, see "PHP" in the operations guide: the same builder, with `composer install --no-scripts --no-plugins` (no package code runs), a `php-check` command (syntax and PHPStan, offline) as the test command, and `links` (migration 0041) to copy the image's `vendor` into the checkout when a run starts.
3. **Node. Done**, see "Node" in the operations guide: `npm ci --ignore-scripts` from `package-lock.json`, alone or added to Python or PHP as one environment with one command (`env-check`) that runs every check; `node_modules` is copied into the checkout through the same `links`. Since phase 4 a repository may have several Node projects (`web/`, `admin/`), each with its own check.
4. **Go, and projects in directories. Done**, see "Go" in the operations guide and section 8 below.
5. **Rust.** Not done.

## Open questions

1. **One exact test command or a prefix.** Today the allowlist holds the command exactly as typed. Running a single test file (`python -m pytest tests/test_x.py`) needs a prefix rule. A prefix is more useful and a little wider: the agent could pass any arguments to the test runner.
2. **System packages.** Some repositories need an operating-system library (for example an XML library). The first slice does not install any. A recipe override in the repository (a small file next to `.ai-ticket.yml`) is one way; it widens what a build runs and should be decided on its own.
3. **Other Python versions.** The Debian base gives one version. A repository that needs another one needs a standalone build and one more allowed host.
4. **Base image updates.** A pinned base digest is reproducible but ages. How often is it moved, and by whom?
5. **Who may turn it on.** Owner only, or team approvers too.
