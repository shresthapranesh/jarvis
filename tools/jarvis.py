"""`import jarvis` in the agent's Python: the SDK wrapper (`tools/sdk.py`) itself.

The server puts `tools/` on a `run` command's `PYTHONPATH` (`edge/src/shell/`)
for this one name. The module replaces itself with `tools.sdk`, so `jarvis` is
the same module object as `from tools import sdk` — `jarvis.<function>(…)` runs
the `jarvis` command (`edge/src/sdk/`).
"""

import sys

from tools import sdk

sys.modules[__name__] = sdk
