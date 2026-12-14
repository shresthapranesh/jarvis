# Jarvis — Claude Setup

Multi-agent research assistant. Users submit queries via the web UI, CLI, or Telegram/Discord bots; agents run them and stream results live. Also: automations (scheduled/manual), a kanban task board, visual workflow graphs, projects, skills, persistent memory, notification channels.

Deeper notes live next to the code and load when you work there:
`edge/CLAUDE.md` (+ `edge/README.md` — the server) · `tools/CLAUDE.md` (the `jarvis` command, web/browser) ·
`frontend/CLAUDE.md`.

## Architecture

- **The server is Rust** (`edge/`, axum) — moved off Python so jarvis runs on old, low-RAM hardware. One process on :8000: GraphQL (queries/mutations over HTTP POST `/graphql`, live streams over `graphql-ws` subscriptions on the same path), REST only for what GraphQL can't carry (binary download, `/ws/browser`, log tailing, health), the agent loop, the scheduler, the bots, MCP, and the SPA. Frontend is React 19 + Relay.
- **The agent works through `run`** — one stateless shell command per call in the conversation's workspace (`$WORK_DIR/workspaces/<id>/`, files are its state). Platform work and the web are the `jarvis` command (`edge/src/sdk/`: the server binary invoked as `jarvis`, linked onto the command's `PATH`), which goes through the server's GraphQL — `jarvis search` / `jarvis read` run in the server (`edge/src/research/`), and so does `jarvis browser goto|snapshot|click|type|screenshot …` (`edge/src/browser/act.rs`, the persistent logged-in browser by ref).
- **Python is optional** — an interpreter the agent may use for data work, nothing the server needs. The server, chats, sub-agents, workflows, board tasks, prompt/webhook/monitor automations, search/read and the browser all run with none on the box. jarvis's Python is found once at start (`config::python()`: `JARVIS_PYTHON`, else the checkout's `.venv`, else `python3` on `PATH`); the prompt's Python lines (`{{python}}…{{/python}}` in `system_prompt.md`, the sub-agent prompt, `run`'s description, the Playwright lines) are there only when it runs. When present it has numpy/pandas/yfinance and Playwright (`pyproject.toml`), `tools/` (`import jarvis` / `tools.research` — stdlib wrappers that run the command; `from tools.browser import page`), and runs code automations — which, with no Python, fail saying so.
- **Long-running work goes through a durable SQLite job queue**, never a bare spawned task: a trigger writes the `jobs` row, the agent loop (`edge/src/agent/queue.rs`) claims it. `job.id == task_id` is the single cancellation key.

```
edge/            the server and CLI (Rust) — see edge/README.md
tools/           optional Python: sdk.py (`import jarvis`), research.py — wrappers over the `jarvis` command; browser.py (`page()`)
frontend/        React + TanStack Router + Relay + StyleX + Vite
tests/           pytest; tests/test_edge_*.py drive the binary against Python's recorded answers
```

## Commands

```bash
cd edge && JARVIS_APP_DIR=.. cargo run       # the server on :8000
edge/target/debug/jarvis-edge run|config|model|mcp …   # the CLI
cd edge && cargo test                        # unit tests + integration tests (edge/tests/*.rs — new server tests go here)

uv add <package>                             # Python dependency (pyproject.toml + uv.lock) — for the agent's optional Python
uv run pytest                                # tests; `-m llm` for real-model tests (need GOOGLE_API_KEY)
uvx pyrefly check --summarize-errors         # Python type check (no linter configured)

cd frontend && pnpm dev                      # vite + relay-compiler --watch on :5173 (always pnpm, never npm)
pnpm schema && pnpm relay                    # after changing the server's GraphQL schema
pnpm typecheck / pnpm build
```

Tests run against a throwaway `WORK_DIR`, never `~/.jarvis`. `tests/test_edge_*.py` build the binary once per session and compare it against Python's answers, recorded before Python's server and runtime were deleted (`tests/python_golden.py`); a deliberate change to an answer is an edit to the recording. Seed test databases with `tests/seed.py` (rows as the ORM wrote them), never by hand-rolled defaults.

## Rules that are easy to break

**Agent / LLM calls** (`edge/src/agent/`, `edge/src/llm/`)
- Every model call shapes its history through `llm/shape.rs` (`strip_thinking_for`, `repair_orphan_tool_calls`, the cache layout) and `compact::per_call_for`, or Bedrock/Anthropic reject it. Thinking types include `thinking`, `redacted_thinking` **and** `reasoning` — threads are shared across models.
- A model that preserves thinking (`llm::preserves_thinking`: Anthropic's 5-generation Claude) keeps an **append-only** history: Claude's own thinking goes back, old tool output is cleared server-side, the turn context is stored on the message it followed (`shape::carry_turn_context`). Never edit, reorder or drop an earlier message for it — that drops every later thinking block (`tests/test_edge_preserved_thinking.py`).
- A new prompt segment needs its place in the stability order (`agent/prompt.rs`); per-turn or live-edited content stays out of the cached region.
- Pick a run's model with `catalog::resolve_model` — stored model ids can outlive the catalog.

**Runs and streaming**
- A trigger registers the run **before** committing its job (`gql/start.rs:commit_run`), so a subscriber can't race the agent loop.
- Every run event is appended through the run (`Run::emit_local` / `agent/events.rs`), in the raw `{"event", "data"}` shape the subscriptions coerce.

**GraphQL**
- A new query/mutation object goes into `Query` / `Mutation` in `edge/src/gql/mod.rs`; then `pnpm schema && pnpm relay`.
- An agent's (`X-Jarvis-Caller: agent`) destructive write passes `approval::gate_action` when it is one of the deferred actions.

**Database**
- The schema is `edge/src/schema.sql` (a new database) plus `schema.rs:migrate` (an existing one): a change goes in both — `tests/test_edge_schema.py` checks a migrated database has the fresh shape.
- A write leaves a row exactly as SQLAlchemy did: `uuid4()` ids, its timestamp text, `updated_at` bumped where `onupdate` fired, cascades as explicit DELETEs.

**Scheduling**
- Cron is `edge/src/cron.rs`, a port of APScheduler's `CronTrigger` (timezone + Unix day-of-week), held to its recorded answers (`tests/test_edge_schedule.py`).
- Every automation write tells the scheduler (`Scheduler::schedules_changed`).

**Agent tools**
- The main agent is code-first: only loop-coupled tools are bound (`run`, `write_artifact`, `write_todos`/`set_todo_status`, `run_agents`/`check_agents`, `run_workflow`, `remember`, `ask_user` in web chats, `complete_task`/`block_task` on board runs; schemas in `edge/src/agent/tools.json`). Everything else goes in the `jarvis` command (`edge/src/sdk/`). See `tools/CLAUDE.md`.
- Nothing the server does may need Python. Prompt text that assumes it goes in a `{{python}}…{{/python}}` piece (`prompt::with_python`, keyed on `config::python()`), with a shell way in `{{no-python}}` where one is needed.
- The `jarvis` command goes through GraphQL (reads too), never the database, so server-side side effects fire; it applies the tool policy itself.

**Frontend**
- After changing a `graphql` literal run `pnpm relay`; after changing the server's schema, `pnpm schema` first. Never edit `src/__generated__/` or `routeTree.gen.ts`.
- `pnpm fmt` rewrites files you didn't touch — format only what you changed.

## Security posture
No runtime LLM safety gates. Safety rests on the operating constraints in `edge/src/system_prompt.md` (compiled into the server) and on deployment isolation (container / isolated box). Don't add in-process sandboxing or LLM judges.
