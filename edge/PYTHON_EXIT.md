# Taking Python out of the agent's path

**Done** — all five phases. Kept as the record of what was done and decided.

The server is Rust; what's left of Python is the agent's notebook kernel
(`edge/src/kernels/`) and what it preloads (`tools/`: the `jarvis` SDK, web,
browser). This plan removes the kernel, then moves the SDK, the web tools
and the browser into the Rust binary, until Python is an optional
interpreter the agent uses for data work — like any other program on the box.

Each phase ships on its own and leaves jarvis working. Ticked when built
(phases 1–5 on the `python-exit` branch); `ROADMAP.md` points here.

## Why

Measured on the checkout's `.venv` (Apple Silicon, warm cache):

| | start | RSS |
|---|---|---|
| `python -c pass` | 0.02 s | 18 MB |
| `from tools.preload import *` | 0.39 s | 43 MB |
| ipykernel + IPython + preload (one kernel) | 1.33 s | 74 MB |
| `import playwright.async_api` | 0.45 s | 54 MB |
| `import trafilatura` | 1.09 s | 63 MB |

A kernel is held per conversation and per sub-agent for up to 30 minutes
idle, up to 12 at once — close to 1 GB in the worst case, on hardware this
project targets for being small. Behind it sit ~1.5k lines of Rust
(`kernels/`: the Jupyter wire protocol over zeromq, HMAC signing, LRU
eviction, the reaper, restart notes) and kernel-only quirks (`apage()` vs
`page()`, `%reset -f` restore lines, the preload's lazy-binding trap).

## The end state

- **One execution tool, `run`**: a shell command in the conversation's
  workspace, stateless, killed (process group) on timeout or stop. State
  lives in files, as in Claude Code.
- **The SDK is a CLI**: `jarvis <category> <verb> …` is a subcommand of the
  server binary, talking to the running server's GraphQL. `jarvis help` is
  `jarvis.help()`.
- **Web and browser in Rust**: `jarvis search`, `jarvis read`, and
  `jarvis browser …` driving the persistent Chromium over the server's own
  CDP client (`browser/cdp.rs`).
- **Python is optional**: present for pandas/numpy work and code
  automations; the server, the agent and every platform feature run without
  it.

## Phase 1 — `run` replaces the kernel (largest RAM win)

The SDK, web and browser stay Python for now, imported by scripts the agent
runs. Nothing is held between calls.

**The tool**
- [x] `run(command, timeout?)` in `tools.json`, replacing `run_cell`. `sh -c`
  in its own process group; timeout default 60 s, 1–600 (`Args::cell_timeout`
  renamed `run_timeout`); a stop kills the group. Output stdout+stderr interleaved, capped
  with head and tail as now (`MAX_OUTPUT_CHARS`), plus the exit code.
- [x] Workspace: `$WORK_DIR/workspaces/<conversation id>/`, the command's
  cwd. Deleted with its conversation (`gql/conversation.rs:finish`), the
  incognito and orphan sweeps (`agent/sweep.rs`), and at start when nothing
  owns it. Decided: a sub-agent shares its top-level conversation's (hand-off
  by file); a run with no conversation gets a `tmp-` one, removed after.
- [x] Environment per call: `JARVIS_CONVERSATION_ID`, `JARVIS_PROJECT_ID`,
  `JARVIS_API_URL`, `PYTHONPATH=<app dir>`, `JARVIS_OUT=<workspace>/out`.
  The SDK reads its scope from these instead of `set_conversation` /
  `set_project`; `import jarvis` works through a one-line shim
  (`tools/jarvis.py` → `from tools.sdk import *`). As built: `tools/` is on
  `PYTHONPATH` too (for the shim, which makes `jarvis` *be* `tools.sdk`), and
  `WORK_DIR`/`DATABASE_URL`/`ARTIFACTS_DIR` are passed absolute.
- [x] Images: PNG/JPEG files created or changed under `$JARVIS_OUT` during the
  call go to the model as the cell's images did (`Output`, `Picture`,
  `Room`, `image_room` — reused, not rewritten). Moved out of `kernels/` into
  the new module.
- [x] The approval hold: a call's timeout stops counting while an approval
  for its conversation is open (today's `HOLD_POLL` / `MAX_HOLD`), since an
  SDK call blocks on one.
- [x] Callers: `agent/turn.rs` (`run_cell`), `agent/workers.rs`,
  `agent/workflow/agent.rs`, `cli/run.rs`, `main.rs` (`--kernel-cells`
  dropped, no hook needed: `edge/tests/run.rs` drives `run` through the
  fake model), `uploads.rs` (the attachment note),
  `approvals.rs` (its example), `gql/tools.rs` (tool policy names).

**History**
- [x] Old threads hold `run_cell` calls and an append-only history can't
  rewrite them (`llm::preserves_thinking`). Check each client sends a thread
  whose earlier calls name a tool no longer bound — Bedrock requires a
  `toolConfig` when history has tool blocks but not the tool itself;
  Anthropic and Gemini to confirm. If any refuses, keep `run_cell` declared
  as a stub that tells the model to use `run`. Checked: no client filters
  calls by the bound tools; Gemini answers live with an unbound
  `run_cell` call in history (an earlier turn's and the current one's);
  Anthropic and Bedrock want `tools`/`toolConfig` declared, not the called
  tool, and a chat turn always binds `run`. No stub.
- [x] Compaction stubs and summaries just name tools; nothing to change
  beyond tests.

**Prompt** (`system_prompt.md`, `agent/prompt.rs`, `workers::SUBAGENT_PROMPT`)
- [x] Rewrite "Working in run_cell()" for a stateless tool: work in the
  workspace, keep what you'll reuse in files (`data.json`, `notes.md`), write
  a script file and run it rather than long `python -c`. Keep the
  code-first stance.
- [x] Preload lines become: `python` with `import jarvis`, `from tools.research
  import search, read, read_many`; `jarvis.start_job` stays for long work.
- [x] Browser segment: plain sync Playwright via `tools.browser.page()`;
  delete `apage()`, `_loop_running` and the event-loop guard.

**Web**
- [x] `read()`'s per-kernel cache (`_cache`) moves to disk
  (`$WORK_DIR/cache/read/`, same TTL and caps) or is dropped — decided: disk,
  a file per URL written by rename, so the next script's window is free.

**Delete**
- [x] `edge/src/kernels/` (`kernel.rs`, `wire.rs`, the manager),
  the `zeromq` crate, `ipykernel` from `pyproject.toml`, `tools/preload.py`'s
  `%reset` story, `JARVIS_MAX_KERNELS` / `JARVIS_KERNEL_IDLE_TIMEOUT` /
  `JARVIS_SUBAGENT_KERNEL_IDLE_TIMEOUT`.
- [x] Tests: `edge/tests/cells.rs` and `images.rs` rewritten for `run`
  (`run.rs`); `edge/tests/limits.rs` checked. `tests/test_edge_kernels.py`
  compares against Python's kernel recording — deleted with the kernel.

**Frontend**
- [x] `lib/steps.ts` labels a `run` step by its command's first line (keep
  the `run_cell` label for old threads); `WorkerPanel.tsx` likewise.

**Done when** a real research chat, a board task with sub-agents and a
workflow agent node all run with no `ipykernel` process, and idle RSS after a
turn is the server's alone. Done (phase 5, `gemini-3.1-flash-lite`, a debug
build, a throwaway `WORK_DIR`): with no Python at all (`JARVIS_PYTHON=/nonexistent`,
a `PATH` of links to shell tools only) a web chat computed two numbers with
`sh`/`awk`/`bc` and saved them; a board task ran `run_agents` with two
sub-agents (`seq`/`awk`, files in the shared workspace) and finished
`complete_task`; a workflow agent node wrote and ran a shell script; a prompt
automation ran `printf | wc`; a code automation failed with the "needs Python"
error. A process tracer on the server's tree saw `sh`/`bash`/`seq`/
`jarvis-edge extract` and no `python`; idle RSS after the runs ~50 MB with no
child process. With Python back, a research chat ran `jarvis search` (DuckDuckGo
answered), one `jarvis read` of two URLs saved to a file, and a pandas script
(`python3 get_radii.py`); idle RSS ~60 MB, no child. Seen: the weak model's
first no-Python try reached for `python3` despite the prompt (it then
switched; the "no Python" line was moved up into "Working with run()" and the
second run went straight to shell); and with Python it wrote the radii from
what it knew after reading only the head of the saved page — not a re-fetch,
the risk named here, but a read it didn't use. No kernel, no re-fetching seen.

## Phase 2 — the SDK becomes `jarvis` (Rust CLI)

- [x] `jarvis-edge sdk …` and the binary invoked as `jarvis` (argv[0];
  `edge/src/sdk/`). The server links `$WORK_DIR/bin/jarvis` to its own
  executable at start (`shell::link_cli`, refreshed by rename) and puts it
  first on the `run` tool's `PATH`. All 38 functions in the nine
  categories: `jarvis <category> <verb> [args…]` (the SDK name works too),
  `jarvis help [category]`, `jarvis call <fn> '<json>'`.
- [x] Each calls the running server's GraphQL with `X-Jarvis-Caller: agent`
  and `X-Jarvis-Conversation`, scope from the env. Reads too — the CLI never
  opens the database; new for it: `searchConversations` (`gql/recall.rs`)
  and `toolApproval(id)` (+ `ToolApprovalRequest.answer`).
- [x] The tool policy enforced **in the CLI**, not server-side as planned:
  one place that sees every call before its arguments are bound, with the
  SDK's wording; off is refused and hidden from `help`, approval waits on
  `requestToolApproval` + `toolApproval`. The agent can't bypass it short of
  calling GraphQL by hand — the same trust as before (no in-process
  sandboxing); the server's own `gate_action` gates stay.
- [x] A wrong call prints `Signature.bind`'s wording, the usage and the
  docstring's head (exit 2); any other failure its message (exit 1).
- [x] Output: JSON by default for lists/records, plain text where the SDK
  returns text; `call` prints one JSON value. Timestamps are now the API's
  ISO form and `enabled`/`stateful` booleans (the SDK gave raw DB text and
  0/1); `read_conversation` is capped at the API's 100 messages.
- [x] `jobs`: `start/job/stop/list` as local process management in Rust,
  same `$WORK_DIR/jobs/` files, each job in a session of its own.
- [x] `gql/sdk_tools.json` gone: the `tools` query lists the Rust catalogue
  (`sdk/catalog.rs`).
- [x] Tests: `edge/tests/sdk.rs` (policy, usage, scope, conversation recall,
  automation runs, writes, jobs — one surviving a killed `run` — and
  `jarvis` on a `run` command's `PATH`). `test_edge_sdk.py`,
  `test_sdk_*.py` and `test_project_memory_dedupe.py` deleted (dedupe's
  cases moved to `consolidate/dedupe.rs`); `tests/test_sdk_wrapper.py`
  covers the wrapper.
- [x] Decision: `tools/sdk.py` kept as a thin wrapper (`import jarvis`;
  `jarvis.<fn>(…)` runs `jarvis call`), for scripts that mix data work and
  platform calls. `tools/text_dedupe.py` removed; `browser.py` no longer
  imports the SDK.
- [x] Prompt: "The `jarvis` command — platform work" rewritten around
  `jarvis help`; the memory, skills, MCP and project segments and the
  sub-agent prompt name the commands.

## Phase 3 — web in Rust (`jarvis search`, `jarvis read`)

Server-side (`src/research/`, GraphQL `webSearch` / `webRead` /
`webReadMany` in `gql/research.rs`); the CLI (`jarvis search`, `jarvis read
URL…`, `jarvis web read-many`, `jarvis call search|read|read_many`) reaches it
as the agent — one cache, one browser lock, the caller's conversation for
announcements and hand-offs. `tools/research.py` is a wrapper over the
command.

- [x] `search`: Tavily, then Brave, over `reqwest`, then a DuckDuckGo HTML
  fallback (`html.duckduckgo.com/html/`, results parsed with `scraper`, ads
  skipped, its bot-check page reported as a refusal). Decision: ported, kept
  best-effort — from the dev machine DuckDuckGo answers automated requests
  with a bot check, so a key is the reliable path; tested on fixtures only.
- [x] `read`: sniffing, the caps (10 MB text read up to it, 40 MB PDF refused,
  1 KB binary sniff), windows over the cached full text. The cache is now
  in the server's memory (15 min, 32 entries, 16 M chars), not on disk — the
  server outlives every script, so the next script still has it. `read many`
  ≤ 6 at once; the browser rung one read at a time.
- [x] HTML extraction: the `trafilatura` crate (a port of go-trafilatura)
  with its HTML output walked into text by our own renderer
  (`extract.rs`). Gate on 59 URLs (54 answered, 47 where Python's
  trafilatura got ≥ 400 chars): word recall vs Python mean 0.951 / median
  1.000, extra words mean 0.054 / median 0.001; below the 400-char browser
  threshold only on one page where Python also had only nav (HN). Swapped.
  `dom_smoothie` (readability) failed the gate (recall mean 0.84, 8 pages
  < 0.8). +~5 MB binary.
- [x] PDF: `pdf-extract` (on `lopdf`), page by page. 9 PDFs (papers, a form,
  an RFC, a datasheet, a book, a scanned one): recall vs pypdf 0.993, page
  counts 9/9, faster than pypdf on every one. +~0.85 MB. Extraction (HTML
  and PDF) runs in a child process (`jarvis-edge extract`): the release
  build aborts on panic, a parser can take 200 MB on a big PDF, and the
  deadline kills it.
- [x] The browser rung in the server on `browser/cdp.rs` (`research/rung.rs`):
  the agent's tab (`browser::agent_tab`, shared with the live view),
  navigate, settle 1.5 s, take the HTML, challenge detection, the hand-off on
  an `Approval` row (`sdk:browser_challenge`; none without a conversation),
  `browser_step` start/done/error on the conversation's run.
- [x] Tests: `edge/tests/web.rs` (a local site, PDFs written by hand, fake
  providers, DuckDuckGo fixtures, a fake DevTools browser).
  `tests/test_research_read.py` deleted; `test_browser_rung.py` keeps
  `page()` and the browser's resolution; `tests/test_research_wrapper.py`
  covers the wrapper. `ddgs`, `trafilatura`, `pypdf` removed from
  `pyproject.toml`.

## Phase 4 — the browser in Rust (`jarvis browser …`)

- [x] The server drives the persistent tab over its own CDP client
  (`browser/act.rs`, one `browserAct` mutation); the CLI sends it commands:
  `goto`, `snapshot` (the accessibility tree as an outline with refs,
  `browser/snapshot.rs`), `click <ref|selector>`, `type`, `press`, `scroll`,
  `select`, `back`, `wait`, `eval <js>`, `tabs`/`tab`/`new-tab`/`close-tab`,
  `screenshot` (written to `$JARVIS_OUT`, so it reaches the model as an
  image). The agent's tab is shared with the read rung (one lock) and the
  live view (it follows the tab). Challenge hand-off after `goto`.
- [x] Decision: CLI (`jarvis browser …`, policy `sdk:browser_<verb>`) — no
  schema cost, code-first; screenshots reach the model through `$JARVIS_OUT`.
- [x] Playwright stays as the escape hatch for long scripted flows; the
  prompt mentions it only when jarvis's Python imports Playwright.
- [x] Tests: `edge/tests/browser_act.rs` on a fake DevTools browser
  (`tests/support/devtools.rs`), the outline on a recorded tree.

## Phase 5 — Python optional

- [x] Detection in one place: `config::python()` — `JARVIS_PYTHON` (or
  `JARVIS_KERNEL_PYTHON`; set to a path that isn't there, it switches Python
  off), else the checkout's `.venv`, else `python3` on `PATH` — probed once
  (`-c`: runs? finds `playwright`?), cached, one info line at start, no
  failure when absent. The Playwright check from phase 4 folded into it.
- [x] The server starts, chats, runs sub-agents, workflows and board tasks
  with no Python on the box. `run`: `PYTHONPATH` only when the checkout has
  `tools/`, the venv's `bin`/`VIRTUAL_ENV` only when there is a venv, `jarvis`
  first on `PATH` either way (`Shell::script_env`); nothing else in `shell/`
  assumed the venv.
- [x] The prompt says Python is there only when it is: `{{python}}…{{/python}}`
  and `{{no-python}}…{{/no-python}}` pieces in `system_prompt.md`, rendered
  once per server (`prompt::system_prompt` / `with_python`) — fixed per
  server, so it stays the most stable, cached part. With none: a shell way
  (`sh step.sh`, `awk`, `jq`, `date`) and "There is no Python on this
  machine". The sub-agent prompt (`workers::subagent_prompt`), `run`'s
  description and the browser segment's Playwright lines likewise; with
  Python the sub-agent prompt and `run`'s description are as before.
- [x] Code automations (`agent/automation.rs:run_code`) need Python: with
  none the run fails at once — "code automations need Python: set
  JARVIS_PYTHON or install python3 (<path> doesn't run)". They get a `run`
  command's environment, unscoped (`PYTHONPATH`, `jarvis` on `PATH`,
  `JARVIS_API_URL`, the absolute paths), so `import jarvis` works there.
  Decided: creating or updating one without Python is allowed — the error at
  run time says what to do, and a server given Python later runs it.
- [x] `pyproject.toml`: numpy, pandas, yfinance; Playwright as the `browser`
  dependency group (default; `--no-group browser` drops it); `httpx` out of
  the runtime (`tools/browser.py` uses `urllib` now) into dev, where the tests
  use it. `tools/` is standard library but for Playwright.
- [x] Docker: one `Dockerfile`, `--target slim` (the binary + SPA on
  `debian:bookworm-slim`, `curl`/`jq`, no Python) and `--target full` (the
  default: + the uv Python 3.13 image, the `.venv`, `tools/`, Playwright's
  Chromium unless `INSTALL_BROWSERS=false`); healthchecks by `curl`; compose
  picks with `JARVIS_TARGET`. Not built here: no Docker daemon was available.
- [x] Tests: `edge/tests/python.rs` (no Python: a chat's `run`, `jarvis` on
  `PATH`, no Python lines in the prompt or `run`'s description, the code
  automation's error; with Python: the lines, `import jarvis` in a code
  automation), unit tests for the renderer, the description and the env.
- [x] `CLAUDE.md` files (root, `edge/`, `tools/`), `edge/README.md`,
  `README.md`, `docs/DEPLOY.md` and `ROADMAP.md` rewritten for the new shape.

## Open decisions

1. ~~Sub-agents: shared workspace with the parent, or their own.~~ Shared.
2. ~~The `read()` cache: disk or none.~~ Disk; since phase 3 the server's memory.
3. ~~After phase 2: keep a thin Python `jarvis` wrapper or not.~~ Kept.
4. ~~The `ddgs` fallback: port a scraper or require a search key.~~ Ported (best-effort; a key is the reliable path).
5. ~~Browser control: CLI or a bound tool.~~ CLI (`jarvis browser …`).
