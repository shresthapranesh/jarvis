"""`tools/browser.py`: the persistent browser a script drives with `page()`.

Nothing here launches a browser. What is worth pinning is which binary gets
picked, where the profile lives, how a failure to reach one is worded, and
that driving the page announces itself. Reading pages in it (`jarvis read`'s
browser rung, challenge hand-off included) is the server's — `edge/tests/web.rs`.
"""

from __future__ import annotations

from pathlib import Path

import pytest

from tools import browser


# ── Executable resolution ────────────────────────────────────────────────────

def test_configured_executable_wins_over_probe(monkeypatch, tmp_path):
    exe = tmp_path / "brave"
    exe.write_text("")
    monkeypatch.setattr(browser, "_setting", lambda key: str(exe) if key == "browser.executable" else "")
    assert browser.executable() == str(exe)


def test_configured_executable_that_does_not_exist_is_not_used(monkeypatch):
    monkeypatch.setattr(browser, "_setting", lambda key: "/nope/brave" if key == "browser.executable" else "")
    monkeypatch.setattr(browser.shutil, "which", lambda _: None)
    assert browser.executable() == ""


def test_probe_takes_the_first_installed_candidate(monkeypatch):
    monkeypatch.setattr(browser, "_setting", lambda key: "")
    monkeypatch.delenv("JARVIS_BROWSER_EXECUTABLE", raising=False)
    monkeypatch.setattr(browser.sys, "platform", "linux")
    # Chrome absent, Brave present — any Chromium is acceptable, not just Chrome.
    monkeypatch.setattr(
        browser.shutil, "which", lambda name: "/usr/bin/brave-browser" if name == "brave-browser" else None
    )
    assert browser.executable() == "/usr/bin/brave-browser"


def test_linux_without_a_display_does_not_launch(monkeypatch):
    monkeypatch.setattr(browser.sys, "platform", "linux")
    monkeypatch.delenv("DISPLAY", raising=False)
    monkeypatch.delenv("WAYLAND_DISPLAY", raising=False)
    assert browser._has_display() is False
    monkeypatch.setattr(browser, "executable", lambda: "/usr/bin/chromium")
    called: list[object] = []
    monkeypatch.setattr(browser.subprocess, "Popen", lambda *a, **k: called.append(a))
    assert browser.launch() is False
    assert called == []  # never even tried


def test_profile_dir_defaults_under_work_dir(monkeypatch, work_dir: Path):
    monkeypatch.setattr(browser, "_setting", lambda key: "")
    monkeypatch.delenv("JARVIS_BROWSER_PROFILE", raising=False)
    assert browser.profile_dir() == work_dir / "browser-profile"


def test_ensure_running_says_which_way_it_failed(monkeypatch):
    monkeypatch.setattr(browser, "_endpoint_live", lambda _: False)
    monkeypatch.setattr(browser, "executable", lambda: "")
    monkeypatch.setattr(browser, "launch", lambda: False)
    with pytest.raises(browser.BrowserUnavailable, match="no Chromium-based browser found"):
        browser.ensure_running()


# ── The environment the browser actually runs in ─────────────────────────────
#
# The agent's scripts are plain processes with no event loop (a `run` command,
# not a kernel), so the sync Playwright API is the one: `page()`. The async
# `apage()` and the event-loop guard went with the kernel; `fetch()` went to
# the server with `read()`.


class _Tab:
    url = "https://example.com/"

    def goto(self, *a, **k): ...


def _tab_of(tab):
    import contextlib

    @contextlib.contextmanager
    def _tab():
        yield tab

    return _tab


def test_there_is_one_browser_api_and_it_is_sync():
    assert not hasattr(browser, "apage")
    assert not hasattr(browser, "_loop_running")
    assert not hasattr(browser, "fetch")


def test_nothing_is_announced_when_no_browser_can_be_reached(monkeypatch):
    """Announcing before the attempt is what lit the chip for a failed read."""
    calls: list[str] = []
    monkeypatch.setattr(browser, "_announce", lambda url, phase: calls.append(phase))

    def _no_browser():
        raise browser.BrowserUnavailable("nothing listening")

    monkeypatch.setattr(browser, "ensure_running", _no_browser)
    with pytest.raises(browser.BrowserUnavailable):
        with browser.page():
            pass
    assert calls == []


def test_driving_the_page_announces_start_and_done(monkeypatch):
    """A script driving the browser lights the same live-view chip a read does."""
    calls: list[tuple[str, str]] = []
    monkeypatch.setattr(browser, "_announce", lambda url, phase: calls.append((url, phase)))
    monkeypatch.setattr(browser, "_tab", _tab_of(_Tab()))
    with browser.page() as tab:
        tab.goto("https://example.com/")
    assert calls == [("https://example.com/", "start"), ("https://example.com/", "done")]


def test_a_script_that_fails_in_the_page_announces_error(monkeypatch):
    calls: list[str] = []
    monkeypatch.setattr(browser, "_announce", lambda url, phase: calls.append(phase))
    monkeypatch.setattr(browser, "_tab", _tab_of(_Tab()))
    with pytest.raises(ValueError):
        with browser.page():
            raise ValueError("selector not found")
    assert calls == ["start", "error"]
