# syntax=docker/dockerfile:1.7
#
# Whole-app container for jarvis. The container IS the security boundary: the
# agent runs arbitrary shell commands via `run`, so run this on isolated / non-personal
# hardware and treat the box as compromisable. See docs/DEPLOY.md.
#
# Two images from this file:
#   docker build --target slim -t jarvis:slim .   the server alone — no Python.
#                                                 Chat, sub-agents, workflows, board
#                                                 tasks, prompt/webhook automations,
#                                                 `jarvis search|read|browser`.
#   docker build --target full -t jarvis:full .   (the default, the last stage) the
#                                                 same + Python 3.13 with numpy, pandas,
#                                                 yfinance and Playwright (+ Chromium
#                                                 unless INSTALL_BROWSERS=false), for the
#                                                 agent's data work and code automations.

############################
# Stage 1 — build frontend #
############################
FROM node:22-bookworm-slim AS frontend
WORKDIR /app/frontend

# Install JS deps first so this layer caches unless the lockfile changes.
COPY frontend/package.json frontend/pnpm-lock.yaml ./
RUN npm install -g pnpm@10 && pnpm install --frozen-lockfile

# Build the Relay/Vite SPA. vite's outDir is ../static/dist → /app/static/dist.
COPY frontend/ ./
RUN pnpm build


##############################
# Stage 2 — build the server #
##############################
# The Rust server (edge/): the API, the agent loop, the scheduler, the bots,
# and the `jarvis` command the agent's `run` commands call. See edge/README.md.
FROM rust:1.88-slim-bookworm AS edge
WORKDIR /app/edge
COPY edge/Cargo.toml edge/Cargo.lock ./
# The built-in model catalog and the system prompt are compiled in from src/.
COPY edge/src ./src
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/app/edge/target \
    cargo build --release --locked \
 && cp target/release/jarvis-edge /usr/local/bin/jarvis-edge


###########################################
# Target `slim` — the server, no Python    #
###########################################
FROM debian:bookworm-slim AS slim

# The agent's `run` commands get a POSIX shell, coreutils, awk, sed, grep —
# and curl and jq, small and much used. The server needs only the CA roots.
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl jq \
 && rm -rf /var/lib/apt/lists/*

WORKDIR /app
COPY --from=frontend /app/static/dist /app/static/dist
COPY --from=edge /usr/local/bin/jarvis-edge /usr/local/bin/jarvis-edge

# Run unprivileged. /data holds the SQLite DB + artifacts — mount a volume
# there to persist them across container restarts.
RUN useradd --create-home --uid 10001 appuser \
 && mkdir -p /data \
 && chown -R appuser:appuser /app /data
USER appuser

EXPOSE 8000

HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
  CMD curl -fsS -o /dev/null http://localhost:8000/health || exit 1

# The server binds 0.0.0.0 INSIDE the container; publish to 127.0.0.1 on the
# host (compose). No Python here: the prompt says so, and code automations
# fail with "code automations need Python".
ENV WORK_DIR=/data \
    JARVIS_EDGE_BIND=0.0.0.0:8000 \
    JARVIS_APP_DIR=/app
CMD ["jarvis-edge"]


###########################################################
# Target `full` — the server + the Python the agent uses  #
###########################################################
FROM ghcr.io/astral-sh/uv:python3.13-bookworm-slim AS full

ENV UV_COMPILE_BYTECODE=1 \
    UV_LINK_MODE=copy \
    PYTHONUNBUFFERED=1 \
    PYTHONDONTWRITEBYTECODE=1 \
    PATH="/app/.venv/bin:$PATH" \
    PLAYWRIGHT_BROWSERS_PATH=/ms-playwright

# Playwright pulls its own system libs below via `--with-deps`.
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl jq \
 && rm -rf /var/lib/apt/lists/*

WORKDIR /app

# Playwright (the `browser` dependency group) and Chromium for the agent's
# scripts (tools/browser.py). Slim the image by ~500MB with:
# --build-arg INSTALL_BROWSERS=false
ARG INSTALL_BROWSERS=true

# Dependencies only (cached unless pyproject/uv.lock change).
COPY pyproject.toml uv.lock ./
RUN --mount=type=cache,target=/root/.cache/uv \
    if [ "$INSTALL_BROWSERS" = "true" ]; then \
      uv sync --frozen --no-dev --no-install-project; \
    else \
      uv sync --frozen --no-dev --no-group browser --no-install-project; \
    fi

RUN if [ "$INSTALL_BROWSERS" = "true" ]; then \
      playwright install --with-deps chromium \
      && chmod -R a+rx /ms-playwright \
      && rm -rf /var/lib/apt/lists/*; \
    fi

# What the agent's Python imports (`import jarvis`, tools.research,
# tools.browser), the prebuilt SPA, the server.
COPY tools/ /app/tools/
COPY --from=frontend /app/static/dist /app/static/dist
COPY --from=edge /usr/local/bin/jarvis-edge /usr/local/bin/jarvis-edge

RUN useradd --create-home --uid 10001 appuser \
 && mkdir -p /data \
 && chown -R appuser:appuser /app /data
USER appuser

EXPOSE 8000

HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
  CMD curl -fsS -o /dev/null http://localhost:8000/health || exit 1

# jarvis's Python is /app/.venv (found through JARVIS_APP_DIR), first on the
# agent's commands' PATH.
ENV WORK_DIR=/data \
    JARVIS_EDGE_BIND=0.0.0.0:8000 \
    JARVIS_APP_DIR=/app
CMD ["jarvis-edge"]
