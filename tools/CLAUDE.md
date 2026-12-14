# tools/ — what the agent's Python imports: web, browser, and `import jarvis`

Python is optional (`edge/CLAUDE.md`, "Python"): this directory is used only when jarvis's Python runs, and nothing in the server imports it. With no Python the agent has the shell and the `jarvis` command, and the prompt says so. `sdk.py`, `jarvis.py`, `research.py` and `browser.py` are standard library only, but for Playwright in `browser.py`'s `page()` (the `browser` dependency group in `pyproject.toml`, installed by default; `uv sync --no-group browser` leaves it out). The rest of `pyproject.toml` is what the agent may import for data work: numpy, pandas, yfinance.

## Bound vs the `jarvis` command
Tool schemas are re-sent on every LLM call, so only tools coupled to the agent **loop** are bound — the server runs them (`edge/src/agent/tools.rs`, schemas in `tools.json`):

| Tool | Why it stays bound |
|---|---|
| `run` | a shell command in the conversation's workspace (`edge/src/shell/`) — the door to the shell, the `jarvis` command, and Python when there is one |
| `write_todos` / `set_todo_status` | write the run's thread state |
| `complete_task` / `block_task` | act on the current board run; bound only on board runs |
| `run_agents` / `check_agents` / `run_workflow` | sub-agents (each a conversation of its own, re-usable by id) and workflows run on the server |
| `write_artifact` | its live event belongs to the run |
| `remember` (only with an embedder) | a memory write the loop makes |

Everything else is the `jarvis` command (`edge/src/sdk/`, the server binary under that name; the server links it into `$WORK_DIR/bin`, first on a command's `PATH`), discovered with `jarvis help` / `jarvis help <category>`. From Python, `import jarvis` (`tools/jarvis.py` → `sdk.py`) makes each function callable: `jarvis.search_memory("q")` runs `jarvis call search_memory '{"query": "q"}'` and returns its parsed JSON — a wrong call raises `TypeError`, a failure `jarvis.JarvisError`. Nothing is held between `run` calls. Workers also get `read_file`/`write_file`/`list_files` and the artifact reads (`edge/src/agent/files.rs`, `artifacts.rs`).

## Adding a `jarvis` function
- In Rust: an entry in `edge/src/sdk/catalog.rs` (`FUNCTIONS`: name, category, verb, parameters with Python's types and defaults, return type, docstring) and its body in `functions.rs`. The docstring is the only documentation `help` shows, and its first lines are what a wrong call shows (`args.rs:usage`); binding errors are worded as `Signature.bind`'s. The Tools page lists the catalogue (`sdk:<name>`) — nothing to export.
- Everything goes through the server's GraphQL as the agent (`client.rs`; `$JARVIS_API_URL`, default `http://127.0.0.1:8000/graphql`), reads included — need a read or side effect with no field? Add the field; the command never opens the database. Mutations take Relay GlobalIDs (`client::gid`). Records keep the SDK's snake_case keys and raw ids.
- The tool policy (`tools.policy`, `sdk:<name>`) is applied by the command before binding: switched off is refused (and hidden from `help`), approval waits on `requestToolApproval` / `toolApproval`. The server still gates an agent's destructive mutations.
- Scope is `JARVIS_CONVERSATION_ID` / `JARVIS_PROJECT_ID`, set by the server per command (`edge/src/shell/`) — no flag for either, so the agent can't choose a project. `list_conversations` refuses outside a project; conversation reads drop incognito (`ephemeral`) ones.
- `jobs` (`jobs.rs`) is local process management, not a server write: `sh -c` in a session of its own (the `run` call's end or timeout, which kill its process group, don't stop it), state in `$WORK_DIR/jobs/<id>.json|.log|.exit`. Policed like any function; no sandboxing (root `CLAUDE.md`).
- Tests: `edge/tests/sdk.rs`; `sdk.py` needs nothing per function.

## Web vs browser
- The **web** is the `jarvis` command's: `jarvis search "q"`, `jarvis read URL [--max-chars N] [--offset N] [--browser] [--fresh]`, `jarvis read URL URL …` (read_many) — run in the server (`edge/src/research/`; README "The web"): Tavily/Brave/DuckDuckGo, fetch by content type, the `trafilatura` crate and `pdf-extract` in a child process, an in-memory cache (15 min) the windows re-slice, the browser rung with the challenge hand-off. Tested in `edge/tests/web.rs`.
- `research.py` is a thin wrapper over it (`search`, `read`, `read_many` → `jarvis call …`, via `sdk.py`; `read.many`, `js=` kept) — standard library only, so importing it is cheap (`tests/test_research_wrapper.py`). No `trafilatura`, `pypdf` or `ddgs` in Python any more.
- The **browser** is driven mainly with `jarvis browser goto|snapshot|click|type|select|press|scroll|back|wait|eval|screenshot|tabs|tab|new-tab|close-tab` — in the server (`edge/src/browser/act.rs`, README "The browser"): a snapshot is the page's accessibility tree as an outline whose controls carry refs (`[e7]`), good until the next snapshot or navigation; `screenshot` lands in `$JARVIS_OUT`, so the model sees it. Policy keys are per verb, `sdk:browser_<verb>`. Tested in `edge/tests/browser_act.rs`.
- `browser.py` is the escape hatch for long scripted flows: `page()`, Playwright on the same persistent headed Chromium over CDP (the first tab — `jarvis browser tab` moves the server's agent tab, not this). It knows nothing about reading pages; the two don't import each other. The prompt mentions it only when jarvis's Python has Playwright.
- The browser is its own process both the server and the agent's scripts attach to; its dedicated profile is required (Chromium refuses remote debugging on the default profile) and is the containment boundary.
- Scripts drive it with `with page() as tab:` — Playwright's sync API (a `run` command has no event loop); `page()` announces start/done/error for the live-view chip (`browserActivity`), as the server's browser rung does. The tab outlives the script.
- A `jarvis read` that meets a challenge page parks on an `Approval` row for the human to clear in the visible window; skipped when there's no conversation.
- Config: `browser.cdp_url`, `browser.executable`, `browser.profile_dir` (or `JARVIS_BROWSER_*`). Never `chromium.launch()`.
- `browser.close()` on a CDP-attached browser disconnects, it doesn't quit — the persistent profile relies on that.

### Live browser view (`/ws/browser`)
The server's (`edge/src/browser/`), attached to the same browser the agent's scripts drive.
- Frames come from CDP `Page.startScreencast` on the server's own CDP client; sent as binary WebSocket messages, not GraphQL.
- Screencast runs only while someone watches (ref-counted). Per-subscriber queues are depth 1, drop-oldest. A tab is opened (`PUT /json/new`) when none exist; one screenshot is sent on attach, since screencast only emits on paint.
- It follows the agent's tab: `jarvis browser tab|new-tab|close-tab` (or a click that opens a tab) moves the cast with it.
- The UI's Browser button follows the `browserAvailable` query, not run events. The agent's prompt mentions the browser only when one is running.

## Package imports
`tools/__init__.py` imports nothing — every script that reads the web imports `tools.research`, and a `run` call pays the import each time. Don't add a registry there.

`jarvis.py` is the `import jarvis` shim: it replaces itself with `tools.sdk`, so `jarvis` and `tools.sdk` are one module. `sdk.py` holds no logic of its own — scope, policy and every function are the command's. There is no preload — pandas, numpy and yfinance are installed for the agent to import; the prompt's lines on what to import (`edge/src/system_prompt.md`, its `{{python}}` pieces) change with what's here. Keep these modules stdlib-only (HTTP is `urllib`): a dependency they need is one the slim image and a bare `python3` don't have.
