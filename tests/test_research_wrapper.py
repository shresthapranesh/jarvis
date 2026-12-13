"""`from tools.research import search, read, read_many`: a thin wrapper over
`jarvis search` / `jarvis read` (the server's `edge/src/research/`, tested in
`edge/tests/web.rs`). These pin the wrapper alone, against a stand-in
`jarvis` that records what it was asked and answers from a script."""

from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parent.parent


@pytest.fixture
def log(tmp_path: Path) -> Path:
    return tmp_path / "calls.jsonl"


def _calls(log: Path) -> list[list[str]]:
    return [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []


@pytest.fixture
def research(log: Path, tmp_path: Path, monkeypatch: pytest.MonkeyPatch):
    """The wrapper, its `jarvis` a script that logs its argv (to `log`) and
    prints `$ANSWER` (exit `$CODE`)."""
    from tools import research

    command = tmp_path / "jarvis"
    command.write_text(
        f"#!{sys.executable}\n"
        "import json, os, sys\n"
        f"open({str(log)!r}, 'a').write(json.dumps(sys.argv[1:]) + '\\n')\n"
        "sys.stdout.write(os.environ.get('ANSWER', 'null'))\n"
        "sys.stderr.write(os.environ.get('FAILURE', ''))\n"
        "sys.exit(int(os.environ.get('CODE', '0')))\n"
    )
    command.chmod(0o755)
    monkeypatch.setenv("JARVIS_CLI", str(command))
    return research


def _called(argv: list[str]) -> tuple[str, str, dict]:
    verb, function, kwargs = argv
    return verb, function, json.loads(kwargs)


def test_read_is_jarvis_read(research, log, monkeypatch):
    monkeypatch.setenv("ANSWER", json.dumps("the page's text"))
    assert research.read("https://example.com/a") == "the page's text"
    assert research.read("https://example.com/a", max_chars=500, offset=500, js=True, fresh=True) == "the page's text"
    first, second = (_called(c) for c in _calls(log))
    assert first == ("call", "read", {"url": "https://example.com/a", "max_chars": 12000, "browser": False, "offset": 0, "fresh": False})
    # The older js=True is browser=True.
    assert second[2] == {"url": "https://example.com/a", "max_chars": 500, "browser": True, "offset": 500, "fresh": True}


def test_read_many_is_jarvis_read_many(research, log, monkeypatch):
    pages = {"https://b.example/": "b", "https://a.example/": "a"}
    monkeypatch.setenv("ANSWER", json.dumps(pages))
    out = research.read_many(["https://b.example/", "https://a.example/"], max_chars=10)
    assert out == pages and list(out) == list(pages)
    research.read_many("https://b.example/")
    assert [_called(c)[2]["urls"] for c in _calls(log)] == [["https://b.example/", "https://a.example/"], ["https://b.example/"]]
    assert research.read_many([]) == {}
    assert len(_calls(log)) == 2
    assert research.read.many is research.read_many


def test_search_is_jarvis_search(research, log, monkeypatch):
    hits = [{"title": "T", "url": "https://t.example/", "snippet": "s"}]
    monkeypatch.setenv("ANSWER", json.dumps(hits))
    assert research.search("tides", max_results=3) == hits
    assert _called(_calls(log)[0]) == ("call", "search", {"query": "tides", "max_results": 3})


def test_a_search_that_fails_raises_with_why(research, monkeypatch):
    from tools.sdk import JarvisError

    monkeypatch.setenv("CODE", "1")
    monkeypatch.setenv("FAILURE", "GraphQL error: all search providers failed — duckduckgo: no results")
    with pytest.raises(JarvisError, match="all search providers failed"):
        research.search("tides")


def test_importing_research_stays_cheap():
    code = "import sys, tools.research; print(sorted(m for m in ('httpx', 'playwright') if m in sys.modules))"
    out = subprocess.run([sys.executable, "-c", code], cwd=ROOT, capture_output=True, text=True, check=True)
    assert out.stdout.strip() == "[]"
