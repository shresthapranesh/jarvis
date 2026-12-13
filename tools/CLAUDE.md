# tools/ — what the agent's Python imports: web, browser, and `import jarvis`

## Bound vs the `jarvis` command
Tool schemas are re-sent on every LLM call, so only tools coupled to the agent **loop** are bound — the server runs them (`edge/src/agent/tools.rs`, schemas in `tools.json`):

| Tool | Why it stays bound |
|---|---|
| `run` | a shell command in the conversation's workspace (`edge/src/shell/`) — the door to Python and everything below |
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
- `research.py` is the **web**: `search()` (Tavily/Brave, ddgs fallback), `read(url)` and `read_many(urls)`. `browser.py` is the **browser**: one persistent headed Chromium reached over CDP. research may import browser, never the reverse.
- `read()` goes by the response's content type (else the URL's extension, else the first bytes). HTML has two rungs: httpx + trafilatura, then the real browser (`browser=True` goes straight there). There is deliberately no headless rung, and `read()` must not import Playwright (a test pins this). No `playwright install` needed.
- A PDF is text page by page via pypdf, imported inside the function (as trafilatura is) so importing `tools.research` stays cheap — a test pins that too. Text/JSON/CSV/XML come back as they are; any other binary is one line (type, size). None of these escalate to the browser. Downloads are streamed and capped: 10 MB for text/HTML (read up to it), 40 MB for PDFs (refused past it), a 1 KB sniff for binaries.
- Extracted full text is cached on disk by URL (`$WORK_DIR/cache/read/`, a file per URL: 15 min, 32 entries, 16 M chars; failures and binary notes aren't cached; `browser=True` uses only browser-made text; `fresh=True` bypasses), so `max_chars`/`offset` windows re-slice it without a fetch — in the same script or the next. Written to a temporary name and renamed, so concurrent processes see an entry whole or not at all; tests point `_cache_root` at their own directory.
- `read_many` runs `read` on ≤ 6 threads, failures as their message. The browser rung is behind `_BROWSER_LOCK` — one shared browser, one tab driven at a time within a process. `read.many` is the same function.
- The browser is its own process both the server and the agent's scripts attach to; its dedicated profile is required (Chromium refuses remote debugging on the default profile) and is the containment boundary.
- Scripts drive it with `with page() as tab:` — Playwright's sync API (a `run` command has no event loop); `page()` announces start/done/error for the live-view chip as `fetch()` does. The tab outlives the script.
- Challenge pages park on an `Approval` row for the human to clear in the visible window; skipped when there's no conversation.
- Config: `browser.cdp_url`, `browser.executable`, `browser.profile_dir` (or `JARVIS_BROWSER_*`). Never `chromium.launch()`.
- `browser.close()` on a CDP-attached browser disconnects, it doesn't quit — the persistent profile relies on that.

### Live browser view (`/ws/browser`)
The server's (`edge/src/browser/`), attached to the same browser the agent's scripts drive.
- Frames come from CDP `Page.startScreencast` on the server's own CDP client; sent as binary WebSocket messages, not GraphQL.
- Screencast runs only while someone watches (ref-counted). Per-subscriber queues are depth 1, drop-oldest. A tab is opened (`PUT /json/new`) when none exist; one screenshot is sent on attach, since screencast only emits on paint.
- The UI's Browser button follows the `browserAvailable` query, not run events. The agent's prompt mentions the browser only when one is running.

## Package imports
`tools/__init__.py` imports nothing — every script that reads the web imports `tools.research`, and a `run` call pays the import each time. Don't add a registry there.

`jarvis.py` is the `import jarvis` shim: it replaces itself with `tools.sdk`, so `jarvis` and `tools.sdk` are one module. `sdk.py` holds no logic of its own — scope, policy and every function are the command's. There is no preload — pandas, numpy and yfinance are installed for the agent to import; the prompt's lines on what to import (`edge/src/system_prompt.md`) change with what's here.
