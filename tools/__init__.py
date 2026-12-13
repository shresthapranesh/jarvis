"""What the agent's Python imports in its `run` commands. Import the module you
need — this package imports nothing, because every script imports from it.

* `jarvis.py` — `import jarvis` (`sdk.py` under that name; `tools/` is on the
  commands' `PYTHONPATH` for it).
* `sdk.py` — a thin wrapper over the `jarvis` command (the server binary's,
  `edge/src/sdk/`), for scripts that mix data work and platform calls.
* `research.py` — the **web**: `search()` for leads, `read()` / `read_many()`
  for a page's text. A thin wrapper over `jarvis search` / `jarvis read` (the
  server reads, extracts and caches — `edge/src/research/`).
* `browser.py` — the **browser**: `page()`, the persistent, logged-in Chromium
  reached over CDP for a script to drive (Playwright's sync API). Owns finding/
  launching it and the dedicated profile.

The two are independent: reading *content* is the server's, driving a
*session* is a script's.
"""
