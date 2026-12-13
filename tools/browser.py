"""A real, persistent Chromium the agent can borrow — the only browser rung.

`tools/research.py:read()` climbs two rungs: a plain httpx fetch, then this.
There used to be a headless Chromium in between; it was removed because it
answered the same question worse. A page that a plain fetch cannot read is
either client-side rendered or refusing automation, and headless handles the
first while being the *cause* of the second — a blank profile with no history
and a fingerprint that says bot. This rung is a browser started the way a
person starts one: headed, with a profile that keeps its cookies between runs,
which answers both cases at once. Dropping it also means Playwright needs no
downloaded browsers at all: `connect_over_cdp` speaks to one you already have.

**The browser is owned by neither process.** `read()` runs in the agent's
script (a `run` command, `edge/src/shell/`), while the approval gate and the
event stream live in the server; scripts are short-lived, one per call. A
browser owned by either side would be wrong — one Chrome per script, or a new
transport so the other side can reach it. Attaching over CDP sidesteps the
split entirely: the browser is a third process both sides can dial, its
profile outlives every script, and a login done once is still there next week.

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
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path
from typing import Any
from urllib.parse import urlparse

logger = logging.getLogger(__name__)

DEFAULT_CDP_URL = "http://127.0.0.1:9222"

_PROBE_TIMEOUT = 1.0        # per liveness poll against /json/version
_LAUNCH_TIMEOUT = 25.0      # how long a cold browser gets to open its port
_PAGE_TIMEOUT = 30_000      # ms, per navigation
_SETTLE_MS = 1_500          # give client-side rendering a beat before reading the DOM
_MAX_CHALLENGE_BODY = 1_500  # a real page has more text on it than an interstitial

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

# Substrings that mean "a human has to look at this", matched lowercased
# against the title and body. Deliberately short: a false negative costs the
# agent concluding a site is empty, which is the worse error.
_CHALLENGE_MARKERS = (
    "verify you are human",
    "checking your browser",
    "are you a robot",
    "unusual traffic",
    "captcha",
    "cf-challenge",
    "just a moment",
    "access denied",
    "please enable javascript and cookies",
)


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


def _api(query: str, variables: dict, timeout: float = 30.0) -> dict:
    """POST to the server's GraphQL as the agent (`$JARVIS_API_URL`) and
    return `data`; a GraphQL error raises with the server's message."""
    import httpx

    url = os.environ.get("JARVIS_API_URL") or "http://127.0.0.1:8000/graphql"
    headers = {"X-Jarvis-Caller": "agent"}
    if conversation := _conversation_id():
        headers["X-Jarvis-Conversation"] = conversation
    resp = httpx.post(url, json={"query": query, "variables": variables}, headers=headers, timeout=timeout)
    payload = resp.json()
    if payload.get("errors"):
        raise RuntimeError("GraphQL error: " + "; ".join(e.get("message", str(e)) for e in payload["errors"]))
    resp.raise_for_status()
    return payload.get("data") or {}


def _gate_timeout() -> float:
    """How long a challenge waits for a human: `JARVIS_TOOL_GATE_TIMEOUT` (at
    least 10 s), else 30 minutes — as the server's own gate waits."""
    try:
        return max(10.0, float(os.environ["JARVIS_TOOL_GATE_TIMEOUT"]))
    except (KeyError, ValueError):
        return 1800.0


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
    import httpx

    try:
        r = httpx.get(f"{url.rstrip('/')}/json/version", timeout=_PROBE_TIMEOUT)
        return r.status_code == 200
    except httpx.HTTPError:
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
    import httpx

    base = url.rstrip("/")
    try:
        targets = httpx.get(f"{base}/json/list", timeout=_PROBE_TIMEOUT).json()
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
        httpx.put(f"{base}/json/new?about:blank", timeout=_PROBE_TIMEOUT)
        logger.info("browser: no page target, opened a blank tab")
    except (httpx.HTTPError, ValueError, TypeError) as exc:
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
    lights the same live-view chip a `read(url, browser=True)` does. Without
    that, the only instrumented path was `fetch()`, and an agent doing anything
    interactive was invisible to the UI.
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


# ── Challenge handoff ────────────────────────────────────────────────────────

def _challenge_marker(title: str, body: str) -> str:
    """The marker that fired, or "".

    Gated on the body being *short* first, which is what separates a challenge
    from an article about challenges: an interstitial is a sentence and a
    widget, while a page with real content that merely says "captcha" in it is
    the page the agent asked for. Matching on the words alone made an essay
    about CAPTCHAs read as a CAPTCHA.
    """
    stripped = body.strip()
    if len(stripped) > _MAX_CHALLENGE_BODY:
        return ""
    haystack = f"{title}\n{stripped}".lower()
    for marker in _CHALLENGE_MARKERS:
        if marker in haystack:
            return marker
    return ""


def _ask_human(url: str, marker: str) -> bool:
    """Park until a human clears the challenge in the open window.

    The same gate the `jarvis` commands use for a tool that needs approval:
    a durable `Approval` row (`requestToolApproval`), the same inbox and chat
    prompt, polled until answered (`toolApproval`); the server
    (`edge/src/shell/mod.rs:hold`) suspends the `run` command's timeout while
    one is open — so this can wait the full gate timeout without the command
    being killed out from under it.

    Returns False when there is nobody to ask (CLI, a bot surface, tests), so
    the caller reports what it saw instead of blocking on an answer that will
    never come.
    """
    conversation = _conversation_id()
    if not conversation:
        return False
    args = {
        "url": url,
        "detected": marker,
        "action": "Solve the challenge in the open browser window, then approve.",
    }
    try:
        data = _api(
            "mutation($k: String!, $t: String!, $a: String!, $c: String) {"
            " requestToolApproval(toolKey: $k, tool: $t, argsJson: $a, conversationId: $c) { id } }",
            {"k": "sdk:browser_challenge", "t": "browser challenge", "a": json.dumps(args), "c": conversation},
        )
        approval_id = data["requestToolApproval"]["id"]
        deadline = time.time() + _gate_timeout()
        while time.time() < deadline:
            row = _api("query($id: String!) { toolApproval(id: $id) { status } }", {"id": approval_id})["toolApproval"]
            if row is None:
                return False
            if row["status"] != "pending":
                return row["status"] == "approved"
            time.sleep(1.5)
        return False
    except Exception as exc:  # the run must survive a gate that cannot be raised
        logger.warning("browser: challenge handoff failed: %s", exc)
        return False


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


# ── The one thing research.py calls ──────────────────────────────────────────

def fetch(url: str, *, settle_ms: int = _SETTLE_MS, allow_handoff: bool = True) -> str:
    """Navigate the persistent browser to `url` and return the settled HTML.

    On a challenge interstitial, asks a human to clear it and re-reads the page
    once they have. Raises BrowserUnavailable if this rung isn't usable here.
    """
    # Announced from *inside*, once the browser is actually in hand. Announcing
    # before the attempt lit the "browsing" chip for reads that never reached a
    # browser at all — which is how this looked fixed while being broken.
    with _tab() as tab:
        _announce(url, "start")
        try:
            html = _fetch_page(tab, url, settle_ms=settle_ms, allow_handoff=allow_handoff)
        except Exception:
            _announce(url, "error")
            raise
        _announce(url, "done")
        return html


def _fetch_page(tab: Any, url: str, *, settle_ms: int, allow_handoff: bool) -> str:
    """Navigate an already-open tab and return its settled HTML."""
    tab.goto(url, wait_until="domcontentloaded", timeout=_PAGE_TIMEOUT)
    tab.wait_for_timeout(settle_ms)
    html = tab.content()

    if not allow_handoff:
        return html
    marker = _challenge_marker(tab.title() or "", tab.inner_text("body") or "")
    if not marker:
        return html

    logger.info("browser: challenge on %s (%r) — asking for a human", url, marker)
    if not _ask_human(url, marker):
        return html
    # The human cleared it in the same tab; the clearance cookie is now in the
    # profile, so this and every later read get the real page.
    tab.wait_for_timeout(settle_ms)
    return tab.content()


