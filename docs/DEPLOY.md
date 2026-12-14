# Deploying jarvis (Docker)

jarvis runs an autonomous agent that **executes arbitrary shell commands**
(and Python, in the full image) (`run`), with file I/O and your API tokens. The security model is
**deployment isolation**: the container is the boundary. Run it where a full
compromise is survivable.

## Threat model — read this first

- **The container can be fully owned by prompt injection.** Run it on isolated /
  non-personal hardware (or at least a dedicated VM/container), not on a machine
  holding data you can't afford to lose. Treat the box as compromisable.
- **Everything in the container is reachable by the agent's code** — including
  the secrets in `.env` and the conversation database. The container protects
  your *host*; it does **not** protect the app's own secrets from the code it
  runs. Inject only the secrets this deployment needs, and prefer
  least-privilege, rotatable tokens.
- **The web/GraphQL surface has NO authentication.** `startTask` → `run`
  is effectively unauthenticated RCE for anyone who can reach the port. The
  compose file publishes to `127.0.0.1` only. **Do not** bind `0.0.0.0` or put
  it on a public interface without adding auth (or a trusted authenticating
  reverse proxy) in front.

## Two images

One `Dockerfile`, two targets:

| target | what's in it | for |
|---|---|---|
| `slim` | the server binary, the built UI, `curl`, `jq`, `ca-certificates` on `debian:bookworm-slim` — **no Python** | chat, sub-agents, workflows, board tasks, prompt/monitor/webhook automations, `jarvis search`/`read`/`browser`. The agent works with the shell; its prompt says there is no Python. **Code automations fail** with "code automations need Python: set JARVIS_PYTHON or install python3" (they can still be created). |
| `full` (default) | the same on the uv Python 3.13 image + jarvis's `.venv` (numpy, pandas, yfinance, Playwright) and `tools/`, + Playwright's Chromium unless `INSTALL_BROWSERS=false` | everything, including the agent's data work in Python and code automations |

```bash
docker build --target slim -t jarvis:slim .
docker build --target full -t jarvis:full .                                   # or just `docker build .`
docker build --target full --build-arg INSTALL_BROWSERS=false -t jarvis:full .  # no Playwright/Chromium
```

## Quick start

```bash
cp .env.example .env          # fill in GOOGLE_API_KEY (default model) + any others
docker compose up -d --build                     # full
JARVIS_TARGET=slim docker compose up -d --build  # slim (or JARVIS_TARGET=slim in .env)
# open http://127.0.0.1:8000
docker compose logs -f jarvis
```

Data (SQLite DBs, artifacts, documents, model cache) persists in the
`jarvis-data` volume across restarts.

## Without compose

```bash
docker build --target full -t jarvis:full .      # or --target slim -t jarvis:slim
docker run -d --name jarvis \
  -p 127.0.0.1:8000:8000 \
  --env-file .env \
  -v jarvis-data:/data \
  --cap-drop ALL --security-opt no-new-privileges:true \
  --memory 4g --cpus 2 \
  jarvis:full
```

## Post-boot configuration

The config/model CLIs run inside the container and persist to `/data`:

```bash
docker compose exec jarvis jarvis-edge model set-default anthropic:claude-...
docker compose exec jarvis jarvis-edge model list
# Bot allowlists (bots reject everyone until set):
docker compose exec jarvis jarvis-edge config set telegram.allowed_users "123,456"
```

## Configuration notes

- **Default model** is `google_genai:gemma-4-31b-it` → needs `GOOGLE_API_KEY`.
  Override per-conversation in the UI, or change the default with the CLI above.
- **Bots** are enabled by setting `TELEGRAM_BOT_TOKEN` / `DISCORD_BOT_TOKEN` and
  start with the app. They reject all users until you set the allowlists.
- **Ollama on the host** is reachable from the container at
  `host.docker.internal:11434` (the compose `extra_hosts` wires this on Linux
  too). Set `OLLAMA_HOST` accordingly.

## Hardening (already in the compose)

`cap_drop: ALL`, `no-new-privileges`, non-root user (uid 10001), memory/CPU/pids
limits, loopback-only publish. For stricter isolation, uncomment the
`read_only` + `tmpfs` + `shm_size` block in `docker-compose.yml`.

For real egress control (the agent has full outbound network by default), put
the container on a Docker network with an egress allowlist / filtering proxy —
that's where egress is actually enforceable, not inside the agent's commands.

## Image notes & caveats

- **Browser:** the server drives a Chromium over CDP (`jarvis browser`,
  `jarvis read --browser`, the live view) but launches one only where there is
  a display — a container has none. Point `browser.cdp_url`
  (`JARVIS_BROWSER_CDP_URL`) at a browser running elsewhere (a headed Chromium
  started with `--remote-debugging-port`, reachable from the container); this
  works from either image. The full image's Playwright Chromium
  (`INSTALL_BROWSERS=true`, ~500MB) is not launched by the server; under
  `cap_drop: ALL` its sandbox is unavailable anyway (`--no-sandbox` or relaxed
  seccomp). Build with `INSTALL_BROWSERS=false` if you don't need it.
- **Python:** jarvis's Python is optional (`JARVIS_PYTHON`, else
  `/app/.venv`, else `python3`); the server logs at start which it found. In
  the slim image there is none; installing one later (and setting
  `JARVIS_PYTHON`) needs a restart — it is looked up once.
- Healthchecks use `curl` (both images have it).
- The build needs network (pnpm + cargo; uv + Playwright for `full`). First
  build is slow; layers cache afterward.
