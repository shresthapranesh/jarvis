# Taking Python out of the agent's path

The server is Rust; what's left of Python is the agent's notebook kernel
(`edge/src/kernels/`) and what it preloads (`tools/`: the `jarvis` SDK, web,
browser). This plan removes the kernel, then moves the SDK, the web tools
and the browser into the Rust binary, until Python is an optional
interpreter the agent uses for data work — like any other program on the box.

Each phase ships on its own and leaves jarvis working. Tick items when they're
on `main`; `ROADMAP.md` points here.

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
turn is the server's alone. (Not yet: only a CLI `run` and a web chat on
Gemini were tried; the board task, the workflow node and the before/after
research comparison are still to do.) Check behaviour on a few real research queries
before and after: the risk is an agent that re-fetches what it used to keep
in variables.

## Phase 2 — the SDK becomes `jarvis` (Rust CLI)

- [ ] `jarvis-edge sdk …` subcommands, with a `jarvis` symlink/launcher on the
  `run` tool's `PATH`. One subcommand per SDK function in `_CATEGORIES`
  (artifacts, conversations, automations, board, workflows, skills, memory,
  mcp, jobs — ~37), `jarvis help [category]`.
- [ ] Each calls the running server's GraphQL with `X-Jarvis-Caller: agent`
  and `X-Jarvis-Conversation`, scope from the env. Reads may stay GraphQL
  too: the CLI has no reason to open the database itself.
- [ ] The tool policy (`_policed`, `tools.policy`) enforced server-side for
  agent callers, not in the client; `help` hides disabled functions as now.
- [ ] A wrong call prints the usage and the docstring's head, as `_usage` does.
- [ ] Output: JSON by default for lists/records (pipe-able to `jq`/Python),
  plain text where the SDK returns text.
- [ ] `jobs`: `start/job/stop/list` as local process management in Rust,
  same `$WORK_DIR/jobs/` files.
- [ ] `gql/sdk_tools.json` generated from the Rust catalogue, not exported
  from `sdk.py`.
- [ ] Tests: port `tests/test_edge_sdk.py`, `test_sdk_*.py` to
  `edge/tests/sdk.rs`.
- [ ] Decision: keep `tools/sdk.py` as a thin Python wrapper over the CLI
  (for scripts that mix data work and platform calls) or delete it.
- [ ] Prompt: "Everything the platform can do" section rewritten around
  `jarvis help`.

## Phase 3 — web in Rust (`jarvis search`, `jarvis read`)

- [ ] `search`: Tavily and Brave over `reqwest`. The `ddgs` fallback is a
  scraper — decide whether to port a DuckDuckGo HTML fallback or require a
  key.
- [ ] `read`: content-type sniffing, the caps (10 MB text, 40 MB PDF, 1 KB
  binary sniff), `max_chars`/`offset` windows over a disk cache, `read many`
  on ≤ 6 tasks.
- [ ] HTML extraction to replace `trafilatura`. **Gate**: a corpus of ~50 real
  URLs (news, docs, forums, JS-heavy, paywalled), trafilatura's text
  recorded, the Rust extractor compared; swap only when it's at least as
  good on what matters (main text kept, boilerplate dropped).
- [ ] PDF text to replace `pypdf` — the same corpus treatment for a handful
  of PDFs.
- [ ] The browser rung in the server on `browser/cdp.rs`: navigate, settle,
  take the HTML, challenge detection and the human hand-off on an
  `Approval` row, the live-view announce as a direct run event.
- [ ] Port `tests/test_research_read.py`, `test_browser_rung.py`.

## Phase 4 — the browser in Rust (`jarvis browser …`)

- [ ] The server holds the CDP session to the persistent tab; the CLI sends
  it commands: `goto`, `snapshot` (page text / accessibility tree with refs),
  `click <ref|selector>`, `type`, `press`, `scroll`, `eval <js>`, `tabs`,
  `screenshot` (written to `$JARVIS_OUT`, so it reaches the model as an
  image).
- [ ] Decision: CLI (no schema cost, code-first) or a bound `browser` tool
  bound only while a browser runs. Leaning CLI: screenshots already reach
  the model through `$JARVIS_OUT`.
- [ ] Playwright stays as the escape hatch for long scripted flows; the
  prompt mentions it only when Python and Playwright are installed.

## Phase 5 — Python optional

- [ ] The server starts, chats, runs sub-agents, workflows and board tasks
  with no Python on the box; the prompt says Python is there only when it is.
- [ ] Code automations (`agent/automation.rs:run_code`) need Python: a clear
  error when there's none.
- [ ] `pyproject.toml`: numpy, pandas, yfinance, optional playwright; `httpx`,
  `ddgs`, `trafilatura`, `pypdf` gone if phases 2–3 removed their users.
- [ ] Docker image: a slim one without Python, a full one with it.
- [ ] `CLAUDE.md` files (root, `edge/`, `tools/`) and `ROADMAP.md` rewritten
  for the new shape.

## Open decisions

1. ~~Sub-agents: shared workspace with the parent, or their own.~~ Shared.
2. ~~The `read()` cache: disk or none.~~ Disk.
3. After phase 2: keep a thin Python `jarvis` wrapper or not.
4. The `ddgs` fallback: port a scraper or require a search key.
5. Browser control: CLI or a bound tool.
