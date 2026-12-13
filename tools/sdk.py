"""`import jarvis` in the agent's Python: the `jarvis` command, called from Python.

The platform's functions live in the server's binary (`edge/src/sdk/`), run as
`jarvis` from a `run` command's shell. This wrapper is for scripts that mix
data work with platform calls: `jarvis.<function>(*args, **kwargs)` runs
`jarvis call <function> '<json>'` and returns its parsed JSON (a record, a
list, a string, a bool); `jarvis.help()` / `jarvis.help("<category>")` is
`jarvis help`. The names, signatures and docstrings are the command's
(`jarvis help <category>`).

A wrong call (missing, unknown or badly-typed argument) raises `TypeError`
with the usage the command printed; anything else that fails raises
`JarvisError` with its message. Standard library only.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
from typing import Any


class JarvisError(RuntimeError):
    """A `jarvis` call that failed: the command's message."""


def _command() -> str:
    """The `jarvis` command: `$JARVIS_CLI`, else the one on `PATH` (the server
    links it there for its commands)."""
    found = os.environ.get("JARVIS_CLI") or shutil.which("jarvis")
    if not found:
        raise JarvisError("The `jarvis` command is not on PATH — the server puts it there for its `run` commands.")
    return found


def _run(args: list[str]) -> str:
    proc = subprocess.run(
        [_command(), *args], stdin=subprocess.DEVNULL, capture_output=True, text=True, encoding="utf-8"
    )
    if proc.returncode == 0:
        return proc.stdout
    message = proc.stderr.strip() or proc.stdout.strip() or f"`jarvis {' '.join(args[:2])}` exited {proc.returncode}"
    if proc.returncode == 2:
        raise TypeError(message)
    raise JarvisError(message)


def call(function: str, *args: Any, **kwargs: Any) -> Any:
    """Call one platform function by name — what `jarvis.<function>(…)` does."""
    argv = ["call", function]
    if kwargs:
        argv.append(json.dumps(kwargs, default=str))
    if args:
        argv.append(json.dumps(list(args), default=str))
    return json.loads(_run(argv))


def help(category: str | None = None) -> str:  # noqa: A001 — deliberate `jarvis.help`
    """List what the platform can do. Call with a category name for signatures."""
    return _run(["help", *([category] if category else [])]).rstrip("\n")


def __getattr__(name: str) -> Any:
    """`jarvis.<function>` — every name the command knows (`jarvis help`)."""
    if name.startswith("_"):
        raise AttributeError(name)

    def function(*args: Any, **kwargs: Any) -> Any:
        return call(name, *args, **kwargs)

    function.__name__ = function.__qualname__ = name
    function.__doc__ = f"`jarvis call {name}` — see jarvis.help() for its signature."
    return function
