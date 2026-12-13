"""`import jarvis` in the agent's Python (`tools/sdk.py`): a thin wrapper that
runs the `jarvis` command (`edge/src/sdk/`, tested in `edge/tests/sdk.rs`).
These pin the wrapper alone — a call goes through and comes back parsed, a
wrong call is a `TypeError`, a failure a `JarvisError`. `jobs` needs no
server, so no server runs here."""

from __future__ import annotations

import os
import subprocess
import sys
import time
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parent.parent


@pytest.fixture
def jarvis(work_dir: Path, edge_binary: Path, monkeypatch: pytest.MonkeyPatch):
    """The wrapper, its command a `jarvis` link to the built binary (as the
    server links it), no server to reach."""
    from tools import sdk

    link = work_dir / "bin" / "jarvis"
    link.parent.mkdir()
    link.symlink_to(edge_binary.resolve())
    monkeypatch.setenv("JARVIS_CLI", str(link))
    monkeypatch.setenv("JARVIS_API_URL", "http://127.0.0.1:9/graphql")
    monkeypatch.setenv("JARVIS_CONVERSATION_ID", "conv-a")
    return sdk


def test_a_call_goes_through_the_command_and_comes_back_parsed(jarvis, work_dir: Path):
    job_id = jarvis.start_job(["sh", "-c", "echo hello"], name="greet")
    assert isinstance(job_id, str) and len(job_id) == 8
    for _ in range(100):
        state = jarvis.job(job_id, lines=5)
        if state["status"] == "exited":
            break
        time.sleep(0.05)
    assert (state["name"], state["exit_code"], state["tail"]) == ("greet", 0, "hello")
    assert Path(state["log"]).parent == work_dir / "jobs"
    assert [j["id"] for j in jarvis.list_jobs()] == [job_id]
    assert jarvis.call("list_jobs", all_conversations=True)[0]["id"] == job_id
    assert jarvis.help().startswith("jarvis — the platform's commands.")
    assert "jarvis.start_job(command: str | list[str], name: str | None = None) -> str" in jarvis.help("jobs")


def test_a_wrong_call_raises_a_type_error_with_its_usage(jarvis):
    with pytest.raises(TypeError) as err:
        jarvis.read_artifact(artifact="a1")
    message = str(err.value)
    assert message.startswith("jarvis.read_artifact(): got an unexpected keyword argument 'artifact'")
    assert "Usage: jarvis.read_artifact(artifact_id: str" in message
    assert "Markdown content of an artifact" in message
    with pytest.raises(TypeError, match="too many positional arguments"):
        jarvis.list_artifact_versions("a1", "extra")
    with pytest.raises(TypeError, match="no function 'no_such_thing'"):
        jarvis.no_such_thing()


def test_a_failure_raises_with_the_commands_message(jarvis):
    with pytest.raises(jarvis.JarvisError, match="No job 'nope'"):
        jarvis.job("nope")
    with pytest.raises(jarvis.JarvisError, match="Could not reach the Jarvis API"):
        jarvis.list_tasks()
    with pytest.raises(AttributeError):
        jarvis._private  # noqa: B018 — private names aren't functions


def test_import_jarvis_is_the_wrapper(tmp_path: Path):
    """A `run` command's `import jarvis` (`tools/jarvis.py`) is this module."""
    env = {k: v for k, v in os.environ.items() if not k.startswith("JARVIS_")}
    env["PYTHONPATH"] = f"{ROOT}:{ROOT / 'tools'}"
    out = subprocess.run(
        [sys.executable, "-c", "import jarvis, tools.sdk; print(jarvis is tools.sdk, callable(jarvis.search_memory))"],
        cwd=tmp_path, env=env, capture_output=True, text=True, check=True,
    )
    assert out.stdout.split() == ["True", "True"]
