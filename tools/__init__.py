"""What the agent's Python imports in its `run` commands. Import the module you
need — this package imports nothing, because every script imports from it.

* `jarvis.py` — `import jarvis` (`sdk.py` under that name; `tools/` is on the
  commands' `PYTHONPATH` for it).
* `sdk.py` — a thin wrapper over the `jarvis` command (the server binary's,
  `edge/src/sdk/`), for scripts that mix data work and platform calls.
* `research.py` — the **web**: `search()` for leads, `read()` for a page's
  text. Owns the fetch-and-extract ladder (httpx → headless Chromium →
  the real browser below) and knows nothing about driving a session.
* `browser.py` — the **browser**: one persistent, logged-in Chromium reached
  over CDP. Owns finding/launching it, the dedicated profile, the tab, and the
  challenge→human handoff. Knows nothing about extracting text.

`research.py` depends on `browser.py`; never the reverse. Anything that reads
*content* belongs in the first, anything that drives a *session* in the second.
"""
