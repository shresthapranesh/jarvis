# jarvis-edge

The jarvis server and command line, in Rust: the GraphQL API and its live
streams, the agent loop that runs every chat turn, automation, board task and
workflow, the scheduler, the Telegram and Discord bots, MCP, the live browser
view and the REST routes — and the `jarvis` command the agent's `run`
commands call for platform work (`src/sdk/`, this binary under that name).
Python is optional — an interpreter the agent may use for data work, and
what code automations run on; nothing else needs it ("Python" below).

```
browser / `jarvis` / bots ──▶ jarvis-edge :8000 ──▶ SQLite (database.db)
                                │
                                ├──▶ model providers, MCP servers, the browser (CDP)
                                └──▶ the agent's `run` commands (sh, `jarvis`; python if there is one)
```

It began as an edge in front of the Python server, taking over one operation
at a time; the name stayed. Python's server and runtime are gone (see
`ROADMAP.md`); the module docs that name a Python file say what was ported.

## Running it

```bash
# The server on :8000 (what vite and the `jarvis` command target):
cd edge && JARVIS_APP_DIR=.. cargo run
```

| env | default | |
|---|---|---|
| `JARVIS_EDGE_BIND` | `127.0.0.1:8000` | listen address |
| `JARVIS_EDGE_LOG` | `info` | `error`…`trace` |
| `DATABASE_URL` / `WORK_DIR` | `$WORK_DIR/database.db`, `WORK_DIR` `~/.jarvis` | the database file — a `run` command is given it absolute |
| `ARTIFACTS_DIR` | `$WORK_DIR/artifacts` | artifact files |
| `JARVIS_APP_DIR` | the current directory | the jarvis checkout: what the agent's Python imports (`tools/`, `.venv`) when there is one, and `static/dist`, the SPA served here |
| `JARVIS_PYTHON` (or `JARVIS_KERNEL_PYTHON`) | `$JARVIS_APP_DIR/.venv/bin/python`, else `python3` on `PATH` | jarvis's Python (optional): `python` in the agent's commands, what code automations run on. Set to a path that isn't there to run without it |
| `JARVIS_RUN_JOBS` | on | `0` queues runs without running them — for tests that look at what a write queued |

The built-in model list (`src/builtin_models.json`) and the system prompt
(`src/system_prompt.md`) are compiled in, so rebuild after editing them.

The same binary is the command line (`src/cli/`, see below): `jarvis-edge`
with no command serves, `jarvis-edge start [--host] [--port] [--debug]` too.

What isn't an API route is the SPA: the build's files under
`$JARVIS_APP_DIR/static/dist`, else its `index.html` for the client-side
router (`web.rs`). `/health` answers `{"status":"ok"}`.

## GraphQL (`src/graphql.rs`, `src/gql/`)

`POST /graphql` executes queries and mutations; `GET /graphql` is the
subscription WebSocket (graphql-ws and graphql-transport-ws). The schema is
what the Python (Strawberry) schema was, field for field —
`tests/test_edge_parity.py` checks every type, field and argument it had —
and `frontend/schema.graphql` is exported from it (`pnpm schema`, which runs
`--print-schema`). Introspection is on.

- **A request Strawberry refused before executing** gets its 400 and its
  words: a body that isn't JSON or isn't sent as `application/json`
  (multipart included: uploads aren't enabled), a batch ("Batching is not
  enabled"), a `query`, `variables` or `extensions` of the wrong type, no
  query, an `operationName` naming no operation. A parse or validation error
  is executing's, as in Python.
- **Who is asking**: the `jarvis` command sends `X-Jarvis-Caller: agent` and names
  its conversation in `X-Jarvis-Conversation`; everything else is a human. An
  agent's delete of a workflow, skill or automation, and its `callMcpTool`,
  may need a human's approval first (see "Approvals").
- **Wire formats are Python's** (`src/gql/codec.rs`): global ids are
  `base64("Type:id")`, `DateTime` is `isoformat()` (which drops a zero
  fraction), message cursors are urlsafe `base64("{iso}|{id}")`. A write
  leaves a row exactly as SQLAlchemy did: `uuid4()` ids, its stored
  timestamp text, `updated_at` bumped by hand where `onupdate=_now` would
  have, ORM cascades spelled out as explicit DELETEs — including the ones
  that *don't* happen (a memory's access log outlives it; foreign keys are
  off).

## Runs (`src/runs.rs`, `src/gql/start.rs`, `src/gql/runs.rs`)

A run is a `jobs` row the agent loop claims and the run in the registry its
subscribers watch.

- **Starting one** — `startTask`, `runWorkflow`, `triggerAutomation`, a
  schedule firing, a board dispatch, a bot's message — writes the
  conversation, the user message, the row the run reports into and the job
  in one transaction. The run is registered *before* the commit, so a
  subscriber that gets its id back can't miss it, then the loop is woken.
  The run's model is resolved here (`src/catalog.rs`): the built-ins plus
  the `models.custom` and `default.model` settings, a removed model falling
  back to the default.
- **A message for a busy conversation** joins the run already going: a
  `queued` row and a `queued_message` event, taken in before the run's next
  model call. `unqueueMessage` withdraws it until then.
- **Subscriptions** (`taskEvents`, `automationRunEvents`, `boardTaskEvents`,
  `workflowRunEvents`) replay a run's events from the first and follow it to
  its end. Each coerces the raw `{"event", "data"}` records as Python's did
  (`src/gql/events.rs`), with `data.get` / truthiness / `str()` semantics and
  `json.dumps` byte for byte for fields that embed JSON text
  (`src/pyjson.rs`). A run that isn't live answers from its row; a row still
  marked in progress waits up to 2 s for its run first. A finished run
  lingers 5 s for a late subscriber.
- **Stops** set the run's flag, which the turn checks between steps, and the
  job's `cancel_requested`, which the loop polls — so a run stopped before
  it was claimed starts cancelled and finishes as stopped, its rows written.
- `runningTasks` lists the registry.

## The scheduler (`src/schedule.rs`, `src/cron.rs`)

Every timer the Python server ran, ported:

| timer | when | does |
|---|---|---|
| each enabled automation | its cron schedule | enqueues an `automation` job |
| board dispatch | every 15 s, and after a board write that readies a card | `dispatch_board_tasks` |
| memory consolidation | every 30 min, first 2 min after start | the sweep (`src/consolidate/`), once the user has been quiet 15 min (or the oldest new message waited 6 h) |
| project memory | every 30 min, first 2 min after start | the sweep (`src/consolidate/`), if due |
| memory housekeeping | once a day, checked every 30 min, first 2 min after start | archives unused facts (`src/consolidate/stale.rs`), then deletes access-log rows older than 90 days |
| memory topics | every 30 min, first 2 min after start | gives each memory without a topic one, tidying "The user …" into a fragment (`src/consolidate/topics.rs`), while any is unsorted |

- **Cron is APScheduler's, not a library's.** `cron.rs` ports
  `CronTrigger.from_crontab` (after `normalize_crontab`) with Python's
  `zoneinfo` arithmetic: day-of-month AND day-of-week, a fire time in a
  spring-forward gap keeping its wall clock with the pre-transition offset,
  `fold` in an overlap. `tests/test_edge_schedule.py` holds it to
  APScheduler's recorded answers on 13,200 cases — 14 zones, every 2026 DST transition, 50
  expression shapes — and `Automation.nextRunAt` against Python's.
- **Firing follows APScheduler's job options**: missed runs coalesce, a run
  later than its grace period (60 s for automations) is skipped, and nothing
  missed while the edge was down is caught up.
- **A schedule is re-checked at fire time** against the row, so one disabled
  or deleted a moment ago doesn't fire from a stale copy. Schedules reload
  300 ms after an automation write and every 60 s regardless.
- **The zone** is the `scheduler.timezone` setting, else `JARVIS_TIMEZONE`,
  else `TZ`, else the system zone, else UTC — read at startup, as Python reads
  it.
- **Maintenance waits for work** (`Scheduler::maintenance_due`), because a
  pass calls a model. Each sweep's own first checks, read from the same rows: a message
  past the memory watermark whose first isn't a reply still being written; a
  project with new messages that has been quiet 15 minutes (or waited a day)
  and holds 600+ characters. The watermarks are `kv_store` rows in
  `database.db`. Where unsure (an unreadable watermark, a
  failed read) the answer is yes, and the sweep decides.
  `tests/test_edge_serving.py` holds every gate to the recorded verdict of
  the Python sweep it guards, through `jarvis-edge --maintenance-due`.

## The bots (`src/bots/`)

Ports of Python's `telegram_bot.py` and `discord_bot.py`. Each starts when
its token is set (`TELEGRAM_BOT_TOKEN`, `DISCORD_BOT_TOKEN`).

- **A message is a `startTask`.** It goes through the same `start_chat`
  (`src/gql/start.rs`), with the bot's surface and its conversation id
  (`telegram_<chat>`, `discord_<channel>`): a run already going on that chat
  takes it as a queued message (and the bot says so), otherwise a new run
  starts. The rows are compared with Python's own handlers', recorded
  (`tests/test_edge_bots.py`).
- **The reply follows the run**: `token` events from the main agent, edited
  into the chat at most once a second, created on the first text — never a
  placeholder — and finished when the run is done (or leaves the registry).
- **Telegram** is the Bot API, long-polled; pending updates are dropped at
  start. `TELEGRAM_PROXY_URL` (or `HTTPS_PROXY` / `ALL_PROXY`) proxies it.
- **Discord** is the v10 gateway (heartbeat, zombie detection, resume, and a
  stop on a close no retry fixes, such as 4014 — Message Content Intent off)
  plus REST, retried on 429. Replies never ping anyone.
- **A voice note** is answered "Voice notes aren't supported — send text
  instead." (as Python's bots answer it); nothing transcribes audio.
- **Notifications** (automation and workflow results, `src/notify.rs`) are
  plain Bot API / REST calls with the same tokens — no connected bot needed.
- `TELEGRAM_API_URL`, `DISCORD_API_URL` and `DISCORD_GATEWAY_URL` point the
  bots at another server; the tests' fake uses them.

## The `run` tool (`src/shell/`)

The agent's one execution tool: a shell command per call, nothing held
between calls — state lives in files. It replaced the per-conversation
`ipykernel` (`PYTHON_EXIT.md`, phase 1).

- **The command** is `/bin/sh -c <command>` in a process group of its own,
  stdin closed, stdout and stderr one pipe, so they interleave as written.
  `timeout` is 1–600 s (default 60). Past it the group is killed — with it
  anything the command started — and so it is when the command exits (what it
  left in the background) and when its call is dropped (a stopped run).
  `jarvis jobs start` starts work that outlives the call, in a session of its
  own. A timed-out result says how to give work more room.
- **The approval hold**: past its timeout, a command keeps going while a tool
  approval for its conversation is open (the `approvals` row, polled every
  5 s, up to 30 minutes) — the `jarvis` command blocks on one inside it.
- **The workspace** (`workspace.rs`) is the working directory:
  `$WORK_DIR/workspaces/<conversation id>/`, kept across calls and turns.
  A sub-agent works in its top-level conversation's (its `parent_id`s
  followed up), so work is handed over by file. A run with no conversation (a
  workflow agent node outside a workflow's run, `jarvis-edge run`) works in a
  `tmp-<uuid>` one removed when it ends; a workflow node's workers share the
  node's. A workspace goes with its conversation (`Teardown::finish`); at
  start the sweep removes one whose conversation is gone, and a `tmp-` one
  untouched for a day. `read_file` / `write_file` / `list_files` and
  `write_artifact`'s relative `file_path` resolve against it too.
- **The environment**: the server's, plus `JARVIS_CONVERSATION_ID` /
  `JARVIS_PROJECT_ID` (the `jarvis` command's scope, unset when there is none),
  `JARVIS_API_URL` (this server unless already set), `JARVIS_OUT`
  (`<workspace>/out`, made), `WORK_DIR` / `DATABASE_URL` / `ARTIFACTS_DIR`
  made absolute (`Config::command_env` — the command doesn't run where the
  server started), `PYTHONPATH` = the checkout and its `tools/` when it has
  one (so `from tools.browser import page`, `from tools.research import …`
  and `import jarvis`, `tools/jarvis.py`),
  `PYTHONUNBUFFERED=1`, `MPLBACKEND=Agg`, and on `PATH` first
  `$WORK_DIR/bin` (the `jarvis` link, `link_cli`), then the venv's `bin` when
  the interpreter (`config::python_path`) is a venv's. Each only if it
  exists: with no Python a command is a plain shell command, `jarvis` first
  on its `PATH` (`Shell::script_env`, which code automations get too).
- **Output** (`output.rs`): ANSI colours stripped, past 30,000 characters
  its head and tail around a note of how many were cut (held as the first
  and last 256 KB as it streams), `[exit code N]` / `[killed by signal N]`
  after it, `(no output)` for none.
- **Images**: the PNG/JPEG files the command created or changed under
  `$JARVIS_OUT` (newest last, 12 named at most) are kept beside the text — at
  most 4 a call, each ≤ 1.5 MB and ≤ 8000 px a side, its type read from its
  bytes — and `seen` names each by its path in the workspace. Only a chat,
  automation, board or sub-agent turn asks for them (`turn.rs:run_command`);
  the workflow agent node and workers give a `[out/x.png: image/png — not
  shown here]` line.
- **Old threads** keep their `run_cell` calls and results (an append-only
  history can't be rewritten); no stub is declared — a provider takes a call
  to a tool that isn't bound, and a model that calls `run_cell` now is told
  it isn't a valid tool and which are.

## MCP (`src/mcp/`)

A port of `core/mcp.py` and of what `langchain_mcp_adapters` does for it;

- **Config** (`config.rs`): `JARVIS_MCP_SERVERS` < the first `mcp.json` that
  names a server (`~/.jarvis/`, then the checkout) < the `mcp.servers`
  setting, then the `mcp.load_modes` overrides; the default mode is the
  `mcp.default_load_mode` setting, else `JARVIS_MCP_DEFAULT_LOAD`, else
  `always`. The shapes and the `transport` guess are `_normalize_servers`'.
- **The client** (`session.rs`, `stdio.rs`, `http.rs`, `ws.rs`) is our own —
  `rmcp` would bring a second `reqwest` and has dropped the HTTP+SSE
  transport. One session per listing and per call, as the adapter opens them:
  `initialize`, `tools/list` (every page) or `tools/call`, close — so a stdio
  server only runs while it is being asked something. stdio runs the server
  in its own process group with `get_default_environment()` plus the config's
  `env` (`${VAR}` expanded), closes stdin, then SIGTERMs the group after 2 s
  and SIGKILLs after 2 more; a session dropped mid-call (a stopped run) kills
  the group. Streamable HTTP POSTs each message and reads a JSON or
  event-stream answer, carries the session id and protocol version, resumes a
  stream that broke off from its last event id, and DELETEs the session on
  close; it opens no standalone GET stream. HTTP+SSE and websocket (the `mcp`
  subprotocol) as Python's SDK speaks them. A key the transport doesn't take
  fails the server, as the `TypeError` does in Python.
- **The manager** (`mod.rs`) lists every server at start (in the background)
  and on each reload, concurrently, a failed one with no tools, five minutes
  at most each (Python waits forever); readers see the old listing until the
  new one is complete. A result becomes the adapter's LangChain blocks
  (`lc_` ids, image/file blocks, `{"structured_content": …}` as the artifact,
  an `isError` as a failed result); `llm_tool` converts a schema as
  `convert_to_openai_tool` does (refs inlined, `$defs` and titles dropped).
- **Bound** (`agent/tools.rs`): an `always` server's tools follow the edge's
  own, keyed for policy as `tool_key_for` keys them (`mcp:<server>/<tool>`),
  gated like any bound tool, run with no timeout; a `lazy` server is named in
  the `mcp_servers` prompt segment (`agent/prompt.rs`).
- **Departures**, named in `tests/test_edge_mcp.py`: a deleted
  `mcp.default_load_mode` falls back at once (Python kept the last one it
  synced until a restart); a tool's structured output isn't validated against
  its output schema (Python's SDK lists the tools again on every call to do
  it).

## The agent loop (`src/agent/`)

Every chat turn, automation run, board task and workflow run.

- **The turn** (`turn.rs`) is `_run_agent_task` and `core/agent_loop.py`:
  the prompt into the thread and the plan reset, then model step, tool
  batch, repeat. Each message is written as it arrives, so a re-claim after
  a crash goes on from the rows (`thread.rs`, the transcript tables). Stops,
  the budget, the step limit, messages queued mid-run, and the leftover
  queue starting the next turn all behave as Python's.
- **The prompt** (`prompt.rs`) is `model_request_node`'s: the system prompt
  (read from the checkout), memory how-to, core memories (under their
  topic's heading) and relevant ones (each naming its topic), the
  skill catalog (ranked against the request past 8), earlier episodes, the
  live browser, the project, then the todo list or the planning directive.
  Retrieval runs once per user message, as Python's cache does.
- **Retrieval** (`retrieve.rs`, `embed.rs`) ports `core/retrieval.py`
  (FTS5 + cosine, rank fusion, `select_hybrid`'s cutoffs), `search_memory`
  (with its access log), `search_skills`, `search_episodes` and
  `upsert_memory`. The embedder is the one Python picks — Gemini's
  `batchEmbedContents` with `GOOGLE_API_KEY`, else Ollama's `/api/embed`,
  model from `embedding.model` — with Python's query cache.
- **Summarizing** (`summarize.rs`, the pure half in `llm/compact.rs`) ports
  `maybe_compact` and `record_episode`: past the model's threshold, the older
  groups are summarized by the turn's own model (merged into the running
  summary when there is one), the summary replaces them in the thread with
  the step's reply, and the evicted stretch's own summary is stored as an
  episode. History is counted from the last call's usage less the rest of the
  request, except on Ollama; otherwise by chars/4, which is what Python's
  fallback comes to for every provider here but Google (its countTokens API —
  a named departure).
- **Automations** (`automation.rs`) port `automation_job_handler` around the
  same turn: the `AutomationRun` row (created at claim for a scheduled run),
  the thread (`automation_{id}` for a stateful run or a monitor, else
  `automation_{run_id}`), a stateful run's conversation messages, the
  monitor's wrapper and its `NO_CHANGE` gate, the skip for an overlapping
  stateful run, and the end — run status, `automationRunEvents`, and
  notifications (`src/notify.rs`, Telegram and Discord as Python sends them).
  Steps are announced but not written as rows, no plan reset, no throughput,
  the automation budget. The prompt's id is derived from the run, so a
  re-claimed run replaces it (Python gives it a fresh one). Code runs are
  the script on jarvis's Python (`config::python()`) in a `run` command's
  environment, unscoped (`import jarvis` and the `jarvis` command work),
  with output streamed by line, 60 s then killed, a stop terminating it;
  with no Python the run fails at once: "code automations need Python: set
  JARVIS_PYTHON or install python3 (<path> doesn't run)". Creating or
  updating one is not refused — the server it runs on may have Python by
  then, and the error says what to do; webhook runs are one request, 30 s, no redirects.
- **Board tasks** (`board.rs`) port `board_task_job_handler` and
  `tools/board.py` around the same turn, with `complete_task`/`block_task`
  bound (`tools::bound_for(…, board)`): the claim re-asserted and a waiting
  answer consumed (only once the edge is sure to run it), the task's prompt
  — skill, finished parents' handoffs — or the answer's resume prompt, the
  `boardtask_{id}` conversation, the tools' writes (a `needs_input` block
  asks in the inbox; any other move closes its question), and
  `_finish_task`, which never overwrites a task the run no longer owns. A
  task that finishes done starts a dispatch pass (which otherwise runs every
  15 s; `JARVIS_BOARD_DISPATCH_EVERY` shortens it, as the tests do). Steps are announced, not
  written; the board budget applies.
- **Stops through the job**: a running job's `cancel_requested` is polled
  every 5 s (`watch_queue_cancel`), so a stop that only reached the job (one
  written before the run was taken, or by another process) still stops the
  run. `stopBoardTask` stops it at once.
- **Tools** (`tools.rs`): the schemas are `tools.json` — first exported from
  Python's own tools, now the source. An unknown tool gets ToolNode's
  error; arguments a tool's signature won't take get `invoke_tool`'s, read
  as Pydantic's lax mode reads them (`tools::Args`: extra keys ignored, an
  integer from a whole float or a numeric string, a boolean from 0/1 or a
  word), so the model can fix its call.
- **Artifacts** (`artifacts.rs`) port `write_artifact`: a markdown body or a
  file the agent wrote (a relative path from the checkout, as Python's
  working directory), the live file plus one copy per version, the rows, and
  the `artifact` event; an artifact from before versioning gets its file
  saved as v1 first. A file's type is `mimetypes.guess_type`'s
  (`src/mimetypes.rs`: Python's built-in table in `mimetypes.json`, then the
  system's `mime.types` files Python reads).
- **Events and steps** (`events.rs`): tokens batched as `TokenCoalescer`
  does, each step's row written before its event.

- **A model the server can't call** (Bedrock with credentials only boto3
  read, a provider nobody configured) fails the run with the reason.
- **A run that can't start** — a chat job without its payload, an
  unreadable thread, an automation of an unknown input type (failed as
  Python's handler fails it), a row or task the database won't give up —
  fails: its row records the error, the run ends `error`, and so does its job
  (`Agent::fail_start`, `queue::fail`). So does a prompt that can't be built
  (`prompt::Unbuilt`: `system_prompt.md` unreadable, a context read failing).
- **Claiming** (`queue.rs`) is `SqliteJobQueue._claim`, under the same
  thread lease, so a conversation's turns run one at a time. The lock is
  renewed at a third of its 300 s TTL; a lost lock abandons the turn. Jobs
  the Python worker queued before it went (`runtime` unset) are claimed like
  any other.
- **Sub-agents** (`turn.rs`, `gql/start.rs`): `run_agents` gives each task
  to a sub-agent — a conversation of its own (`surface = 'subagent'`,
  `parent_id`, `spawned_by`) whose turns are `subagent` jobs, claimed under
  their own slots and run as a chat turn with the sub-agent prompt and tools
  (`Kind::Subagent`; `workers::SUBAGENT_PROMPT` / `SUBAGENT_TOOLS`, the file
  and artifact tools `files.rs`, `artifacts.rs`). Sub-agents have no roles:
  each is the same general worker, steered by its task (the
  `conversations.agent_role` column is left from when they had, and unused). A task naming an `agent_id`
  goes to that sub-agent's thread. With `wait` the turn waits on the runs and
  reads each one's last reply; without it (a web chat only) the answer comes
  back as a `source = 'subagent:<id>'` message that joins the parent's run or
  starts its next turn. `check_agents` reads where they stand. A collected
  turn's tokens count against the parent's budget; a stop stops the turns the
  agent started; a gate asks in the parent's chat while the parent waits. The
  parent's run is told of each change with a `subagent` event, and the
  conversation lists them (`Conversation.subagents`). After a restart the
  turn answers its open `run_agents` call from the turns it had started. The
  user can write to a sub-agent's conversation like any other.
- **Workers** (`src/agent/workers.rs`, a port of `tools/workers.py`): a
  workflow's agent node has no conversation to hang sub-agents on, so its
  `spawn_workers` runs its tasks at once in memory, each on the node's model
  with the sub-agent prompt and tools (no roles here either), a
  history of its own and the node's workspace. It answers unknown tools, bad arguments
  (`tools::Args`) and gates itself; its model and tool calls count against
  the workflow's budget; a batch's calls run in order (Python ran them at
  once).
- **Approvals** (`src/approvals.rs`, a port of `core/tool_gate.py` and
  `core/approval.py`): a call whose policy needs a human's yes
  records an `approvals` row, is shown in the chat (`approval_request`), and
  waits on the row, polled every 1.5 s, for `JARVIS_TOOL_GATE_TIMEOUT` (30
  minutes) before it expires as denied. Every gate in a batch is answered, in
  order, before anything runs; a denied call is answered with the denial.
  The answer comes through `resolveApproval` (`src/gql/approval.rs`): for a
  gate, a board task's question, a paused workflow node, or a deferred
  action. A request no live run is waiting on is closed `expired` with
  Python's "no longer waiting". `requestToolApproval` is the `jarvis`
  command's request from a `run` command, on the same terms, polled with
  `toolApproval(id)`.
- **Questions** (`ask_user`, bound only in a web chat — the bots can't show
  one): the agent's question and 2–6 options become an `approvals` row
  (`source = 'ask'`, `kind = 'input'`, the options in `args_json`), shown in
  the chat as `question_request` and waited on as a gate is. The answer —
  an option's label, several joined with ", ", or the user's own words —
  comes through `resolveApproval` (status `answered`, `question_resolved`
  emitted) and reaches the model as "The user answered: …". A timeout or a
  stop ends the wait as a gate's does.
- **Deferred actions** (`approval::gate_action`, a port of
  `core/approvals.py:gate_action` and `ACTIONS`): an agent's (`X-Jarvis-Caller:
  agent`) `deleteWorkflow`, `deleteSkill`, `deleteAutomation` or `callMcpTool`,
  when `approval.required_actions` names it (`all`, or a comma list), is
  recorded instead of performed — an `approvals` row with the action and its
  payload, announced on the conversation's live run — and the mutation fails
  with "Approval required: …". An open request for the same action and
  payload is reused, so an agent retrying doesn't fill the inbox. Approving
  runs the action before the row closes, so a failure leaves it answerable;
  denying closes it. Off by default. An agent's `callMcpTool` passes its
  per-tool policy (Settings → Tools) first.
- **Workflows** (`src/agent/workflow/`, ports of `workflow/engine.py`,
  `workflow/nodes.py`, `core/workflow_template.py`,
  `server/workflow_runtime.py` and `tools/workflows.py:run_workflow` — change
  both): `runWorkflow` queues its job. The engine
  runs the graph in
  frontiers, prunes a conditional's or router's unchosen branches, and gives
  each node its retries, timeout and `on_error`; templates are Jinja
  (minijinja, printing values as Python's `str()` does, with Python's
  `tojson`/`fromjson`), Python's regex renderer when Jinja refuses. An agent
  node is the main agent (`agent.rs`): its prompt, retrieval, tools and
  policy, on a history of its own and its conversation's workspace (a
  scratch one without), its text streamed as
  `node_token`, its calls counted against the workflow's budget. An approval
  or input node files its `approvals` row (under the run, so the inbox shows
  it) and polls it; `resumeWorkflowRun`, `resolveWorkflowApproval` and
  `resolveApproval` close it with the answer (`workflow::answer`). The
  chat's `run_workflow` runs its workflow inside the call, shown as a worker
  starting and finishing. Named departures: a stop ends the nodes at once
  (Python lets an in-flight model call finish); `output_schema` is not
  checked with `jsonschema` (no `_schema_error`); an agent node's bad tool
  arguments get a plainer error than Pydantic's, and its history is only
  trimmed per call, never summarized; a map item's paused node is filed
  under the run (Python's is nobody's, so unanswerable); a timed-out or
  orphaned request is expired, not left pending; an edge naming no node
  fails the run at once. Tested in `tests/test_edge_workflow.py` (edge only,
  not diffed).
- **Recovery**: at start the jobs a previous process left running are
  pending again, then what a crash left behind is swept up (`sweep.rs`,
  ports of Python's startup sweeps): a message, automation run or workflow
  run still `running` with no live job is an error, a board task `running`
  with none is `ready` again (`cleanup_zombie_running_rows`); a pending tool
  gate or paused node is `expired` — its waiter died, and a re-claimed run
  asks again (`reconcile_startup`); and incognito conversations no live chat
  job belongs to are deleted (`sweep_ephemeral_conversations`).
  `--startup-sweep` does just this and exits, for the tests.

Tested in `tests/test_edge_agent.py` (the queue, recovery, runs that can't
start) and `tests/test_edge_loop.py`, which runs scripted turns against a
fake Ollama and compares the events a subscriber gets, the step rows, the
message, the thread and every model request against Python's runs of the
same turns, recorded. Departures are named there.

## The LLM layer (`src/llm/`)

Model calls, which the agent loop (`src/agent/`) makes.
`--llm-shape` and `--llm-call` drive it alone, reading one request as JSON
on stdin.

- `transcript.rs` — the v1 record (`edge/transcript_format.md`). A row Python
  wrote reads and writes back equal, `null`s included.
- `shape.rs` — a port of `core/messages.py` (`strip_historical_thinking`,
  `repair_orphan_tool_calls`, `build_llm_messages`) and the cache layout in
  `core/context_cache.py`. The
  result is a `Prompt` with breakpoints as flags; each provider spells them.
  A model that preserves thinking (`llm::preserves_thinking`) gets an
  append-only history instead: Claude's own thinking kept
  (`strip_thinking_for`), no client-side trimming (`compact::per_call_for`;
  the Anthropic request clears old tool output server-side), the turn
  context stored on the message it followed (`carry_turn_context`), and a
  compaction strips the kept turns' thinking once, in the thread too.
- One module per wire format, hand-written. No client library sits above
  our request builder, so the request is ours byte for byte. Each renders a
  `Prompt`, streams the reply (text and thinking deltas) and builds the
  assistant record:
  - `anthropic.rs`: the Messages API, for `anthropic`, as `ChatAnthropic`
    (langchain-anthropic) sends it: user and tool turns merged into one user
    message, a tool result as a `tool_result` block (its breakpoint hoisted
    onto it), blank text left out, another provider's tool-call ids hashed
    to `toolu_…` as LangChain does, `max_tokens` from langchain-anthropic's
    model profiles (4096 for a model they don't list), `"ttl": "1h"` on the
    breakpoints with `JARVIS_CACHE_TTL=1h`. Departures: a stored PDF goes as
    a `document` block (LangChain sent a block Anthropic
    refuses), and the stop reason is kept as the finish reason.
  - `bedrock.rs`: ConverseStream, for `bedrock`, as `ChatBedrockConverse`
    (langchain-aws) sends it through boto3, signed by `src/aws.rs` (service
    `bedrock`, the endpoint from `AWS_ENDPOINT_URL_BEDROCK_RUNTIME` /
    `AWS_ENDPOINT_URL`, else the region's). Consecutive user or assistant
    messages merged as `merge_message_runs` merges them, a tool result as a
    `toolResult` in the user turn, a blank text as `"."`, signed thinking as
    `reasoningContent`, breakpoints as `cachePoint` blocks, tool schemas
    with their null branches stripped. The reply is AWS event-stream frames,
    CRC-checked. Departures: the reasoning is recorded as thinking (LangChain
    kept it opaque), the provider as `bedrock`, the stop reason as the finish
    reason. A turn whose AWS credentials come from a source only boto3 read
    (assume-role, SSO, web identity, `credential_process`, a container role)
    fails with the reason.
  - `google.rs`: Gemini's `streamGenerateContent`.
  - `ollama.rs`: Ollama's `/api/chat`. Tool schemas as the `ollama`
    client's `Tool` model keeps them (an optional argument is `{}`).
  - `openai_chat.rs`: Chat Completions, for `openrouter`. It writes tool-call
    arguments the way Python's `json.dumps(ensure_ascii=False)` does, so a
    cached prefix stays the same bytes when a thread moves between runtimes.
  - `openai_responses.rs`: the Responses API, for `meta`, which is what
    `ChatMetaModel` uses. An assistant's text goes back with its server item
    id and `phase`.
- `complete()` retries a transient failure (429, 5xx, a dropped connection)
  once, and only if nothing had streamed yet.

Endpoints and keys come from the environment:

- Anthropic: `ANTHROPIC_API_KEY`, with `ANTHROPIC_API_URL` (else
  `ANTHROPIC_BASE_URL`) as the base URL, as langchain-anthropic reads them.
- Bedrock: boto3's chain as `src/aws.rs` reads it (environment keys, the
  shared files' static keys, the instance role), the region from
  `AWS_REGION` / `AWS_DEFAULT_REGION` (else `us-east-1`).
- Google: `GOOGLE_API_KEY` (or `GEMINI_API_KEY`).
- Ollama: `OLLAMA_HOST`, read the way the `ollama` client reads it.
- OpenRouter: `OPENROUTER_API_KEY`.
- Meta: `META_API_KEY`, with `MODEL_API_BASE` as the base URL.
- `JARVIS_GOOGLE_BASE_URL` and `JARVIS_OPENROUTER_BASE_URL` exist for the
  tests.

`tests/test_edge_llm.py` compares the edge with what the Python path
(LangChain) did through one fake provider server, recorded: the shaped
prompt, the request body, and the record built from the same reply. Where the edge differs on purpose, the test undoes
the difference by name. Examples: LangChain dropped an assistant's text when it
sat next to tool calls or was stored as a bare string, its tool-schema
conversion was lossy, and it threw away reasoning. Add
to it when adding a provider.

## The command line (`src/cli/`)

A port of `main.py`: `run "<query>" [--model] [--no-save]
[--debug]`, `config set|get|list|delete`, `model list|add|remove|set-default|sync`,
`start`, and a global `--work-dir`. Arguments are
clap's; the test hooks (`--print-schema`, `--cron-next`, `--llm-call`, …) keep
their raw flags and skip it.

- **The same code as the server.** `config` writes `config_settings` raw, as
  `db/ops.py` does (no validation; a running server reads the row when it next
  needs it). `model` goes through `catalog.rs` and `gql/models.rs`'s
  custom-model helpers; `model sync` through `discovery.rs`, every listing and
  probe gathered before anything prints. `run` is the chat agent in
  memory (`agent::workflow::run_once`, the workflow agent node's loop, last
  reply returned): no conversation, a scratch workspace, removed after; the
  prompt is read from `JARVIS_APP_DIR`.
- **Failures say why** where Python would have answered something: a
  `models.custom` row that won't load; `run` on a model it can't call fails the call. Every command first
  creates or migrates the database (`schema.rs`), as `main.py`'s `init_db`
  does.
- **Output.** The same words as `main.py`, plain: tables are aligned columns,
  a panel is its title and text, `run` prints the reply's Markdown as is.
  Colour only on a terminal without `NO_COLOR`.
- **Departures.** Rich wraps at the console width and swallows `[text]` it reads as
  markup; the edge does neither. Not ported: `reports`/`view` (nothing writes
  `reports/` any more), and `memory show|set|reset` was removed with the
  free-text `AGENTS.md` memory it edited. `download-voice` and `maintenance *` are gone from
  both: voice was removed, and the maintenance commands converted
  `checkpoints.db`.
- Compared with `main.py`'s recorded output, exit codes and rows in
  `tests/test_edge_cli.py`, with `run` on the fake Ollama of
  `test_edge_loop.py` and `model sync` on the fake providers of
  `test_edge_model_sync.py`.

## The database, files and routes

- **The schema** (`src/schema.rs`). At start, and before a command-line
  command, it creates every table missing from `schema.sql` (first captured
  from Python's `create_all`), then runs `migrate` (columns, indexes, the
  artifact backfill, the FTS5 mirrors — a port of `db/engine.py:_migrate`)
  and the one-time LangGraph store import. A schema change goes in
  `schema.sql` and `migrate`; `tests/test_edge_schema.py` checks a migrated
  database has the fresh shape. The browser rung in the agent's commands
  reads its settings from the same file (read-only, plain `sqlite3`). The file is opened with Python's pragmas,
  plus `foreign_keys = OFF`, which sqlx would otherwise turn on.
- **The `jarvis` commands** the `tools` query lists (`sdk:<function>`) are
  `src/sdk/catalog.rs` — each by its SDK name, its docstring's first line,
  its category.
- **REST** (`src/rest.rs`, `src/logs.rs` — ports of `routes_artifacts.py` and
  `routes_logs.py`). Downloads answer as Starlette's `FileResponse` did: its
  headers (ETag = md5 of `"{st_mtime}-{size}"`), one byte range, `HEAD` a
  405; several ranges, or a range number only `int()` reads, get the whole
  file, and a path that isn't a file is missing. The log viewer is the
  server's `tracing` events as Python's handler shaped records, refused to a
  cross-origin page and to anything but a loopback peer. Compared in
  `tests/test_edge_rest.py`.
- **`/ws/browser`** (`src/browser/` — ports of `routes_browser.py`,
  `core/browser_stream.py` and `tools/browser.py`'s `ensure_running`; change
  both). The server finds the browser (or launches one, as a script would),
  attaches its own CDP client to the tab Playwright calls `pages[0]` (the
  first page `Target.setAutoAttach` reports), and fans the screencast out —
  one cast while anyone watches, newest frame only, the last frame for a late
  joiner. The messages are Python's, byte for byte. Departures: a closed tab
  or browser ends the stream with `unavailable`/`"the browser went away"`
  (Python kept sending `idle`), and the next viewer attaches afresh; an attach
  that runs out its 15 s says so (Python sent an empty reason); a page in a
  non-default browser context isn't skipped. It follows the agent's tab
  (`browser::AgentTab`'s chosen target): when `jarvis browser` switches,
  opens or closes a tab, the cast moves to it. Tested against a fake DevTools
  browser in `tests/test_edge_browser.py`.

## Tests

`tests/test_edge_*.py` drive the binary. Most diff it against what the Python
server answered for the same scenario, recorded while it existed
(`tests/python_golden.py`, `tests/golden/python/`): an operation's answer,
every table and artifact file after a mutation, a run's events, rows and
model requests. A deliberate change to an answer is a change to the
recording, made by hand and said in the commit. Some still diff against
Python code that remains — the LLM request shaping (`test_edge_llm.py`), the
CLI (`test_edge_cli.py`), the cron
engine (`test_edge_schedule.py`), the schema (`test_edge_schema.py`) — and
`cargo test` runs the unit tests.

Test hooks keep raw flags and skip the CLI: `--print-schema`,
`--cron-next`, `--guess-type`, `--llm-shape`, `--llm-call`,
`--maintenance-due`, `--maintenance-run`, `--init-db`, `--startup-sweep`,
`--replay-events`.

## The `jarvis` command (`src/sdk/`)

The platform's functions for the agent's `run` commands — what the Python
SDK was (`PYTHON_EXIT.md`, phase 2). The binary is it when invoked as
`jarvis` (`main.rs` reads argv[0]) or as `jarvis-edge sdk …`; at start the
server links `$WORK_DIR/bin/jarvis` to its own executable (`shell::link_cli`,
replaced by a rename, refreshed each start so a moved binary is followed) and
puts that directory first on a command's `PATH`.

- **Shape**: `jarvis help [<category>]`; `jarvis <category> <verb> [args…]`
  (`jarvis memory search "q" --k 3`; the SDK name is a verb too, and a
  top-level command); `jarvis call <function> ['<json>' …]` — objects are
  keyword arguments, arrays positional ones; what `import jarvis` sends.
  Command-line values are converted by the parameter's type: `--flag` /
  `--no-flag` / `--flag false` for a bool, a list flag repeated or
  comma-separated (or a JSON array), a dict as JSON, `--` ends the flags.
- **The catalogue** (`catalog.rs`): each function's category, verb,
  parameters (Python's names, types, defaults), return type and docstring —
  the only documentation `help` shows. Bodies in `functions.rs`.
- **Binding** (`args.rs`) words a wrong call as `Signature.bind` did
  (unknown keyword named first, then too many positionals, a value given
  twice, a missing argument), plus a badly-typed value; the usage printed is
  the Python signature, the command line and the docstring's first two lines
  — stderr, exit 2. Any other failure is its message on stderr, exit 1.
- **Output**: a record or list is indented JSON, text as it is; `call`
  prints one JSON value on one line. Records keep the SDK's snake_case keys
  and raw ids; timestamps are the API's ISO form.
- **Transport** (`client.rs`): this server's GraphQL at `$JARVIS_API_URL`
  (default `http://127.0.0.1:8000/graphql`) with `X-Jarvis-Caller: agent`
  and `X-Jarvis-Conversation` — reads too; the command never opens the
  database. Scope is `JARVIS_CONVERSATION_ID` / `JARVIS_PROJECT_ID` (no flag
  for either): conversation reads drop incognito ones, `list_conversations`
  refuses outside a project. For it the server has `searchConversations`
  (`gql/recall.rs`) and `toolApproval` (`gql/approval.rs`).
- **The tool policy** (`tools.policy`, `sdk:<function>`) is applied here,
  read once per call (unreadable is the default): switched off is refused
  before the arguments are looked at, and hidden from `help`; approval
  records `requestToolApproval` and polls `toolApproval` every 1.5 s for
  `JARVIS_TOOL_GATE_TIMEOUT` (30 minutes). The server still gates an agent's
  destructive mutations (`approval::gate_action`).
- **jobs** (`jobs.rs`): local process management — `sh -c` under `setsid`,
  `$WORK_DIR/jobs/<id>.json|.log|.exit`; nothing goes through the API.
- **browser** (`browser_goto` … `browser_close_tab`, verbs `goto` …
  `close-tab`): one `browserAct` call each (below, "The browser"); a
  screenshot's bytes written by the command under `$JARVIS_OUT`.
- **web** (`search`, `read`, `read_many`): bodies are the server's
  (below); `jarvis read URL URL …` is `read_many`, printed as `=== <url> ===`
  sections (JSON under `call`). These calls wait as long as a browser
  challenge may (the gate timeout + 5 minutes), not the client's usual 30 s.
- Tested in `edge/tests/sdk.rs` (the wrapper in `tests/test_sdk_wrapper.py`).

## The web (`src/research/`)

What `tools/research.py` was (`PYTHON_EXIT.md`, phase 3), in the server so
every script shares one cache and one browser: `webSearch`, `webRead`,
`webReadMany` (`gql/research.rs`), for `jarvis search` / `jarvis read`.

- **search** (`search.rs`): Tavily (`TAVILY_API_KEY`), Brave
  (`BRAVE_API_KEY`) — read from the server's environment per call — then
  DuckDuckGo's HTML page (`scraper`; best-effort, its bot check reported as a
  refusal). The first with results wins; else every provider's reason.
  `JARVIS_TAVILY_URL` / `JARVIS_BRAVE_URL` / `JARVIS_DDG_URL` move them
  (tests).
- **read** (`mod.rs`, `fetch.rs`): goes by the content type, else the URL's
  extension, else the first bytes. HTML → main text (`extract.rs`), and the
  browser rung below 400 characters; PDF → `[page n of N]` sections; text,
  JSON, CSV, XML as they are (decoded by their charset); any other binary one
  line. Streamed and capped: 10 MB text (read up to it, said), 40 MB PDF
  (refused), a 1 KB sniff for binaries, 25 s for a body. A read never fails:
  a failure is the text, each rung's error one line of ≤ 160 chars, plus how
  to get past a block.
- **Extraction** (`extract.rs`) runs in a child, `jarvis-edge extract html
  [--url U]` / `extract pdf` (stdin → stdout): the release build aborts on a
  panic, a big PDF can take 200 MB, and a deadline (30 s HTML, 20 s PDF —
  the pages so far are kept) kills it. HTML: the `trafilatura` crate's
  extraction (recall-favouring, with fallbacks), its HTML walked into lines
  (`render`). PDF: `pdf-extract`, page by page, one bad page left empty.
- **The cache** (`cache.rs`): full texts in memory by URL — 15 minutes, 32
  entries, 16 M chars, least recently used first; failures and binary notes
  aren't kept; a `browser` read takes only browser-made text; `fresh` skips
  it. `max_chars` / `offset` windows re-slice it (`window`).
- **The browser rung** (`rung.rs`): `browser::ensure_running`, a CDP
  connection per read on the agent's tab (`browser::agent_tab`, the live
  view's too), navigate (DOMContentLoaded, 30 s), settle 1.5 s, the HTML. A
  short page that reads as a challenge goes to a human: an `Approval` row
  (`sdk:browser_challenge`) on the caller's conversation, `approval_request`
  on its run, waited on for the gate timeout, then the page read again;
  nothing to ask without a conversation. `browser_step` start/done/error on
  the conversation's run once the browser is in hand. One read drives the
  browser at a time (`read_many` runs six fetches at once, not six tabs).
- Tested in `edge/tests/web.rs` (a local site, fake providers, DuckDuckGo
  fixtures, a fake DevTools browser).

## The browser (`src/browser/act.rs`, `snapshot.rs`)

`jarvis browser <verb>` drives the persistent, logged-in browser
(`PYTHON_EXIT.md`, phase 4). One mutation, `browserAct(action, args: JSON)
→ {text, image, mimeType}` (`gql/browser.rs`): the verbs share one driver
and one output shape, and each is a catalogue function of its own
(`browser_goto`, …; policy `sdk:browser_<verb>`) so help, binding and policy
stay the command's. No caller restriction: the dedicated profile is the
boundary.

- **The agent's tab** (`browser::AgentTab`): a lock + the chosen target.
  Each action takes the lock (the read rung takes the same one — one driver
  at a time, a challenge hand-off holding it), connects (`ensure_running`,
  15 s to attach), runs, disconnects. Tabs are numbered in the order first
  seen; the chosen one (else the first) is driven, and the live view follows
  it.
- **snapshot**: `Accessibility.getFullAXTree` (or one element's subtree,
  `--selector`) as an indented outline — `role "name" [eN] attrs`, links
  `→ href` (same-origin as a path), a select's value and options, a row of
  cells on one line; wrappers lifted, text the name already says dropped.
  Refs are backend node ids, kept with the tab and the main frame's loader:
  another tab's, a navigated page's, or a removed element's is refused as
  stale. Windowed like `read` (`--max-chars` 12000, `--offset`).
- **click**: scrolled into view, the centre of its box, mouse
  moved/pressed/released (`el.click()` only with no box; a covering element
  is said); then 800 ms to see what followed — a navigation (waited to
  DOMContentLoaded + 1.5 s), a same-page URL change, a new tab (switched to),
  or nothing. **type** focuses and selects (`--append`: caret at the end),
  `Input.insertText`, reads the value back (falls back to the native setter);
  `--submit` presses Enter. **press** takes `Enter`, `Shift+Tab`,
  `Control+a`…; **select** a `<select>`'s option by value or text; **scroll**
  `down|up|top|bottom|<ref>`; **back**; **wait** `<ms>|<selector>|text=…`.
  A ref, a CSS selector or `text=…` names an element.
- **eval**: `Runtime.evaluate` in REPL mode (top-level `await`, redeclared
  `let`), a promise awaited, the value as JSON (a string as it is).
- **screenshot** (`--full`: up to 8000 px): PNG, JPEG when over 1.4 MB; the
  command writes `$JARVIS_OUT/browser-<n>.png` (the current directory outside
  `run`), so the model sees it.
- **goto** (`https://` added, `http://` for a local host): the challenge
  check and hand-off as the rung's, said in the output.
- A JavaScript dialog is accepted and said. `browser_step` start/done/error
  on the caller's run (`X-Jarvis-Conversation`).
- Tested in `edge/tests/browser_act.rs` (a fake DevTools browser,
  `tests/support/devtools.rs`) and the outline on a recorded tree
  (`tests/fixtures/ax_form.json`).

## Python (optional)

Nothing in the server needs Python. jarvis's Python is found once, at
start (`config::python()`): `JARVIS_PYTHON` (or `JARVIS_KERNEL_PYTHON`) when
set — a path that isn't there switches it off — else
`$JARVIS_APP_DIR/.venv/bin/python`, else `python3` on `PATH`; probed with
one `-c` (does it run, does it find `playwright`), logged on one line, cached.

- **The prompt** follows it: `system_prompt.md`'s `{{python}}…{{/python}}`
  pieces (`import jarvis`, `tools.research`, pandas/numpy/yfinance, `python
  fetch.py`) are kept and its `{{no-python}}…{{/no-python}}` ones (no
  Python: shell scripts, `awk`, `jq`, `date`) dropped, or the other way
  round — rendered once (`prompt::system_prompt`), so it stays the cached
  prefix. So do the sub-agent prompt (`workers::subagent_prompt`), `run`'s
  description (`agent/tools.rs`) and the browser segment's Playwright lines.
- **Code automations** need it (above); every other automation type, chat,
  sub-agent, workflow, board task, `jarvis search|read|browser` doesn't.
- **What it imports** (`tools/`, standard library but for Playwright):
  `import jarvis` (`tools/sdk.py`, through `tools/jarvis.py`) —
  `jarvis.<function>(…)` runs `jarvis call` and returns its parsed JSON, a
  wrong call raising `TypeError`, a failure `JarvisError`;
  `tools/research.py` (`search`, `read`, `read_many` → `jarvis call
  search|read|read_many`); `tools/browser.py` (`page()`, Playwright's sync
  API on the persistent browser — the escape hatch for long scripted flows;
  `jarvis browser` is the main way). `pyproject.toml` adds numpy, pandas,
  yfinance, and Playwright as the `browser` group.
- Tested in `tests/python.rs`: a server with `JARVIS_PYTHON` pointing nowhere
  and no Python on `PATH` (a chat's `run`, `jarvis` on `PATH`, a prompt with
  no Python lines, a code automation's error) and one with it (the lines,
  `import jarvis` in a code automation).
