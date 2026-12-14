"""A real, persistent Chromium the agent's scripts can drive — `page()`.

The agent drives this browser mainly with `jarvis browser goto|snapshot|click|…`
and `jarvis read` reads pages in it — both in the server (`edge/src/browser/`,
`edge/src/research/`) over its own CDP client. This module is the escape hatch
for long scripted flows: `with page() as tab:`, Playwright's sync API attached
over CDP, on the first tab (`jarvis browser tab` moves the server's, not this). The browser is started the way a person starts
one: headed, with a profile that keeps its cookies between runs. Playwright
needs no downloaded browsers: `connect_over_cdp` speaks to one you already have.

**The browser is owned by neither process.** The server reads pages in it and
streams it to the live view; a script (a `run` command, `edge/src/shell/`)
drives it for a moment. Attaching over CDP sidesteps the split: the browser is
a third process both sides can dial, its profile outlives every script, and a
login done once is still there next week.

**Any Chromium, not just Chrome.** Attaching is browser-agnostic by
construction — CDP is a protocol, and `connect_over_cdp` cannot tell what is
listening on the other end. Only *launching* needs a binary path, so that is
the only place a preference exists: `browser.executable` when set, otherwise
the first entry in `_CANDIDATES` that exists on this platform.

**The profile is a dedicated one, and that is not a style choice.** Recent
Chromium builds refuse to open a remote-debugging port on the default
user-data-dir at all — any local process could otherwise read the cookie jar —
so aiming at a real profile yields no listener and a mystifying timeout. It is
also the containment boundary: this thing reads untrusted web pages for a
living, and it should reach only the sites someone deliberately signed into in
*this* window, never every session in the human's daily browser.
"""

from __future__ import annotations

import json
import logging
import os
import shutil
import sqlite3
import subprocess
import sys
import time
import urllib.error
import urllib.request
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path
from typing import Any
from urllib.parse import urlparse

logger = logging.getLogger(__name__)

DEFAULT_CDP_URL = "http://127.0.0.1:9222"

_PROBE_TIMEOUT = 1.0        # per liveness poll against /json/version
_LAUNCH_TIMEOUT = 25.0      # how long a cold browser gets to open its port

# Preference order for the launch path only. Chrome leads because it is the
# most common, not because anything depends on it — set `browser.executable`
# and none of this runs.
_CANDIDATES: dict[str, tuple[str, ...]] = {
    "darwin": (
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
        "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        "/Applications/Vivaldi.app/Contents/MacOS/Vivaldi",
    ),
    "linux": (
        "google-chrome",
        "google-chrome-stable",
        "brave-browser",
        "chromium",
        "chromium-browser",
        "microsoft-edge",
        "microsoft-edge-stable",
    ),
}

class BrowserUnavailable(RuntimeError):
    """No CDP browser could be reached, and none could be started here."""


# ── Configuration ────────────────────────────────────────────────────────────

def _work_dir() -> Path:
    """`$WORK_DIR`, else `~/.jarvis` — as the server resolves it."""
    return Path(os.environ.get("WORK_DIR") or Path.home() / ".jarvis")


@contextmanager
def _connect() -> Iterator[sqlite3.Connection]:
    """A read-only connection to the server's database (`DATABASE_URL`, else
    `$WORK_DIR/database.db` — the server gives a command both), closed on exit."""
    url = os.environ.get("DATABASE_URL")
    if url and "sqlite" not in url:
        raise RuntimeError(f"jarvis requires a sqlite DATABASE_URL, got: {url}")
    path = url.rsplit(":///", 1)[-1] if url else str(_work_dir() / "database.db")
    conn = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
    conn.row_factory = sqlite3.Row
    try:
        yield conn
    finally:
        conn.close()


def _conversation_id() -> str | None:
    """The conversation the server ran this command for, if any."""
    return os.environ.get("JARVIS_CONVERSATION_ID") or None


def _http(method: str, url: str, timeout: float, body: bytes | None = None,
          headers: dict[str, str] | None = None) -> tuple[int, bytes]:
    """One request, standard library only: its status and body. An HTTP
    error status is returned, not raised; a connection failure raises
    `OSError` (`urllib.error.URLError` is one)."""
    req = urllib.request.Request(url, data=body, headers=headers or {}, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return resp.status, resp.read()
    except urllib.error.HTTPError as exc:
        return exc.code, exc.read()


def _api(query: str, variables: dict, timeout: float = 30.0) -> dict:
    """POST to the server's GraphQL as the agent (`$JARVIS_API_URL`) and
    return `data`; a GraphQL error raises with the server's message."""
    url = os.environ.get("JARVIS_API_URL") or "http://127.0.0.1:8000/graphql"
    headers = {"X-Jarvis-Caller": "agent", "Content-Type": "application/json"}
    if conversation := _conversation_id():
        headers["X-Jarvis-Conversation"] = conversation
    body = json.dumps({"query": query, "variables": variables}).encode()
    status, raw = _http("POST", url, timeout, body, headers)
    payload = json.loads(raw)
    if payload.get("errors"):
        raise RuntimeError("GraphQL error: " + "; ".join(e.get("message", str(e)) for e in payload["errors"]))
    if status >= 400:
        raise RuntimeError(f"GraphQL request failed: HTTP {status}")
    return payload.get("data") or {}


def _setting(key: str) -> str:
    """One `config_settings` value, read-only.

    This runs in the agent's script, which must never take a write lock
    against the server. Missing table, missing row and missing database all
    mean the same thing here: fall back to the default.
    """
    try:
        with _connect() as conn:
            row = conn.execute(
                "SELECT value FROM config_settings WHERE key = ?", (key,)
            ).fetchone()
    except (sqlite3.Error, RuntimeError):
        return ""
    if row is None:
        return ""
    value = row["value"]
    try:  # values are written as plain text, but tolerate a JSON-quoted one
        decoded = json.loads(value)
        if isinstance(decoded, str):
            value = decoded
    except (ValueError, TypeError):
        pass
    return (value or "").strip()


def cdp_url() -> str:
    """Where to find the browser. Setting → env → localhost:9222."""
    return (
        _setting("browser.cdp_url")
        or os.environ.get("JARVIS_BROWSER_CDP_URL", "").strip()
        or DEFAULT_CDP_URL
    )


def profile_dir() -> Path:
    """The dedicated user-data-dir. Never the human's daily profile."""
    configured = _setting("browser.profile_dir") or os.environ.get(
        "JARVIS_BROWSER_PROFILE", ""
    ).strip()
    if configured:
        return Path(configured).expanduser()
    return _work_dir() / "browser-profile"


def executable() -> str:
    """Resolved browser binary for the launch path, or "" if none is installed."""
    configured = _setting("browser.executable") or os.environ.get(
        "JARVIS_BROWSER_EXECUTABLE", ""
    ).strip()
    if configured:
        return configured if Path(configured).exists() or shutil.which(configured) else ""
    for candidate in _CANDIDATES.get(sys.platform, ()):
        if candidate.startswith("/"):
            if Path(candidate).exists():
                return candidate
        else:
            found = shutil.which(candidate)
            if found:
                return found
    return ""


def _has_display() -> bool:
    """Whether a headed browser can open a window here.

    macOS always can. On Linux a missing DISPLAY/WAYLAND_DISPLAY means a server
    with no session attached. Since this is now the only browser rung, that
    machine cannot render a page locally at all — point `browser.cdp_url` at a
    browser on a machine that has a display, which is the supported remote
    deployment.
    """
    if sys.platform == "darwin":
        return True
    return bool(os.environ.get("DISPLAY") or os.environ.get("WAYLAND_DISPLAY"))


# ── Reaching the browser ─────────────────────────────────────────────────────
# Ported by the edge (`edge/src/browser/mod.rs`) for the live view, along with
# `cdp_url`, `profile_dir` and `executable` above: a change is made in both.

def _endpoint_live(url: str) -> bool:
    try:
        status, _ = _http("GET", f"{url.rstrip('/')}/json/version", _PROBE_TIMEOUT)
        return status == 200
    except (OSError, ValueError):
        return False


def _ensure_page(url: str) -> None:
    """Make sure the browser has at least one page target.

    Closing the last window does not quit Chromium on macOS — the process
    stays up with the debugging port open and *no* page targets, and
    `connect_over_cdp` then fails with a mystifying "Browser context
    management is not supported" rather than anything about missing pages.
    Opening a blank tab over the HTTP endpoint costs one request and turns a
    hard failure into a browser that simply has a window again.
    """
    base = url.rstrip("/")
    try:
        targets = json.loads(_http("GET", f"{base}/json/list", _PROBE_TIMEOUT)[1])
        # Shape-checked, not trusted: `browser.cdp_url` can point at anything —
        # a proxy, a different tool, an error page that happens to serve JSON —
        # and an unchecked `t.get` there raises AttributeError from inside the
        # path that is supposed to be degrading gracefully.
        if not isinstance(targets, list):
            logger.debug("browser: /json/list returned %s, not a list", type(targets).__name__)
            return
        if any(isinstance(t, dict) and t.get("type") == "page" for t in targets):
            return
        # PUT, not GET: Chromium made /json/new PUT-only to stop a stray page
        # navigation from opening tabs in someone's browser.
        _http("PUT", f"{base}/json/new?about:blank", _PROBE_TIMEOUT)
        logger.info("browser: no page target, opened a blank tab")
    except (OSError, ValueError, TypeError) as exc:
        logger.debug("browser: could not ensure a page target: %s", exc)


def launch() -> bool:
    """Start a headed browser on the configured port. True if it came up.

    Detached (`start_new_session`) on purpose: the browser must outlive the
    script that happened to want it first, so the next conversation attaches to
    a warm profile instead of paying the cold start and the logins again.
    """
    url = cdp_url()
    exe = executable()
    if not exe:
        return False
    if not _has_display():
        logger.info("browser: no display; set browser.cdp_url to a remote browser")
        return False

    port = urlparse(url).port or 9222
    profile = profile_dir()
    profile.mkdir(parents=True, exist_ok=True)
    cmd = [
        exe,
        f"--remote-debugging-port={port}",
        f"--user-data-dir={profile}",
        # Brave and Edge both open an import/welcome wizard on a fresh profile,
        # and it sits in front of every page forever if it is not suppressed.
        "--no-first-run",
        "--no-default-browser-check",
    ]
    try:
        subprocess.Popen(
            cmd,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
    except OSError as exc:
        logger.warning("browser: launch failed (%s): %s", exe, exc)
        return False

    deadline = time.monotonic() + _LAUNCH_TIMEOUT
    while time.monotonic() < deadline:
        if _endpoint_live(url):
            logger.info("browser: launched %s on %s", Path(exe).name, url)
            return True
        time.sleep(0.4)
    logger.warning("browser: %s did not open %s within %ss", exe, url, _LAUNCH_TIMEOUT)
    return False


def ensure_running() -> str:
    """The CDP endpoint of a live browser, launching one if needed.

    Raises BrowserUnavailable rather than returning a sentinel: every caller
    has an older rung to fall back to, and the message says which of the three
    ways this can be unavailable actually happened.
    """
    url = cdp_url()
    if _endpoint_live(url):
        _ensure_page(url)
        return url
    if launch():
        _ensure_page(url)
        return url
    if not executable():
        raise BrowserUnavailable(
            "no Chromium-based browser found — install one, or set the "
            "`browser.executable` config key to its path"
        )
    if not _has_display():
        raise BrowserUnavailable(
            "no display available for a headed browser; point `browser.cdp_url` "
            "at a browser running on a machine that has one"
        )
    raise BrowserUnavailable(f"could not reach or start a browser at {url}")


@contextmanager
def _tab() -> Iterator[Any]:
    """A Playwright page on the persistent browser (sync API), unannounced.

    The tab is deliberately not closed on exit — it *is* the session, and
    reusing it keeps one window rather than accumulating one per read. Only the
    local Playwright connection is torn down; the browser was started outside
    this process and outlives it.
    """
    from playwright.sync_api import sync_playwright

    endpoint = ensure_running()
    with sync_playwright() as p:
        browser = p.chromium.connect_over_cdp(endpoint)
        ctx = browser.contexts[0] if browser.contexts else browser.new_context()
        tab = ctx.pages[0] if ctx.pages else ctx.new_page()
        yield tab


@contextmanager
def page() -> Iterator[Any]:
    """The persistent browser's tab, for the agent's scripts: Playwright's sync API.

        from tools.browser import page
        with page() as tab:
            tab.goto(url)
            tab.click(sel)

    The tab outlives the script — open `page()` again in the next one and it is
    where you left it, logged in.

    Announces the browse on the way in and out, so driving the browser directly
    lights the same live-view chip a `jarvis read --browser` does.
    """
    with _tab() as tab:
        _announce(tab.url or "", "start")
        try:
            yield tab
        except BaseException:
            _announce(tab.url or "", "error")
            raise
        else:
            _announce(tab.url or "", "done")


def _announce(url: str, phase: str) -> None:
    """Tell the live run a browse is happening, so the UI can offer the video.

    Best-effort and deliberately silent on failure: this is a notification, and
    a read must not fail because nobody was listening. Outside a conversation
    (CLI, bots, tests) there is no run to announce onto and the mutation says
    so by returning false — not an error.
    """
    conversation = _conversation_id()
    if not conversation:
        return
    try:
        _api(
            "mutation($u: String!, $p: String!, $c: String) {"
            " browserActivity(url: $u, phase: $p, conversationId: $c) }",
            {"u": url, "p": phase, "c": conversation},
            timeout=5,
        )
    except Exception:
        logger.debug("browser: activity announce failed", exc_info=True)
