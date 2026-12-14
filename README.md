# Jarvis

A multi-agent AI research assistant with a web UI. Submit queries and specialized agents collaborate in real-time to produce research, analysis, and reports. Results stream live. Also supports scheduled automations and visual workflow graphs.

## Prerequisites

- [Rust](https://rustup.rs) (the server)
- Optional: [Python 3.13+](https://python.org) with [uv](https://docs.astral.sh/uv/getting-started/installation/) — for the agent's data work (pandas, numpy, yfinance), Playwright scripts, and code automations. Without it, everything else works: the agent uses the shell and the `jarvis` command, and the prompt says there is no Python
- [Node.js](https://nodejs.org) with [pnpm](https://pnpm.io/installation) (to build the web UI)
- At least one AI provider API key (see below)

## Quick Start

### 1. Clone and install

```bash
git clone <repo-url>
cd jarvis
uv sync                      # optional: jarvis's Python (.venv)
(cd frontend && pnpm install && pnpm build)
(cd edge && cargo build --release)
```

### 2. Set up environment variables

Create a `.env` file in the project root:

```env
# Pick at least one provider
GOOGLE_API_KEY=your_google_api_key

# AWS Bedrock (optional)
AWS_ACCESS_KEY_ID=your_access_key
AWS_SECRET_ACCESS_KEY=your_secret_key
AWS_DEFAULT_REGION=us-east-1
```

> **Google API key**: Get one at [aistudio.google.com](https://aistudio.google.com). The default model is Gemma 4 31B which is free.

### 3. Start the server

```bash
JARVIS_APP_DIR=. edge/target/release/jarvis-edge
```

Open [http://localhost:8000](http://localhost:8000) in your browser.

Or in Docker — `jarvis:slim` (no Python) or `jarvis:full`: see [docs/DEPLOY.md](docs/DEPLOY.md).

---

## AI Providers

| Provider | Models | Setup |
|----------|--------|-------|
| **Google AI** (default) | Gemma 4 31B/26B, Gemini 2.5 Pro, Gemini 2.0 Flash | `GOOGLE_API_KEY` |
| **Ollama** | Gemma4, Llama 3.3, Qwen3 | [Install Ollama](https://ollama.com) + `ollama pull <model>` |
| **AWS Bedrock** | Claude Sonnet 4.6 | `AWS_ACCESS_KEY_ID` + `AWS_SECRET_ACCESS_KEY` + `AWS_DEFAULT_REGION` |

---

## Features

### Chat
Send messages in the web UI. Agents can search the web, read pages and PDFs, drive a real browser, run shell commands, and — when Python is installed — run Python (pandas, yfinance) for data work. Responses stream in real-time.

### Automations
Schedule recurring tasks with a cron expression (e.g. `0 9 * * 1-5` for weekday mornings). Three input types:
- **Prompt** — runs the agent on a fixed query
- **Code** — executes a Python script (needs jarvis's Python; with none the run fails saying so)
- **Webhook** — fires an HTTP request

### Workflows
Build visual multi-step pipelines in the Workflows tab. Supports agent nodes, conditional branches, and parallel map nodes.

---

## CLI Usage

The server binary is the command line too (no command serves):

```bash
edge/target/release/jarvis-edge run "What is the current state of AI chip manufacturing?"
edge/target/release/jarvis-edge model list
edge/target/release/jarvis-edge config set <key> <value>
edge/target/release/jarvis-edge start --host 0.0.0.0 --port 8080
```

---

## Configuration

All settings can be set via environment variables or a `.env` file:

| Variable | Default | Description |
|----------|---------|-------------|
| `WORK_DIR` | `~/.jarvis` | Directory for databases and memory files |
| `DATABASE_URL` | `sqlite:///$WORK_DIR/database.db` | SQLite database path |
| `JARVIS_PYTHON` | `.venv/bin/python`, else `python3` | jarvis's (optional) Python; a path that isn't there runs without it |

---

## Development

### Backend

```bash
cd edge && JARVIS_APP_DIR=.. cargo run   # the server on :8000 — see edge/README.md
```

### Frontend

```bash
cd frontend
pnpm install
pnpm dev        # dev server on :5173, proxies API to :8000
pnpm build      # build to ../static/dist/ for production
```

### Add a new AI model

Settings → Models in the UI, or `jarvis-edge model add`. A built-in one goes in `edge/src/builtin_models.json` (compiled into the server — rebuild it).

### Add a new tool

Add a function to the `jarvis` command (`edge/src/sdk/`), which the agent runs from its shell commands (or calls from Python via `import jarvis`). See `tools/CLAUDE.md`.

---

## Optional: Browser Automation

The agent drives a real Chromium with `jarvis browser …` (in the server, over CDP — no Python). For long scripted flows it can also use Playwright from Python (`from tools.browser import page`), installed by `uv sync` (the `browser` group; `uv sync --no-group browser` leaves it out). It attaches to the same browser, so no Playwright-downloaded browser is needed.
