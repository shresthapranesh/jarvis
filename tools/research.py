"""Web research from Python — `from tools.research import search, read, read_many`
in the agent's scripts (a `run` command, edge/src/shell/).

A thin wrapper over the `jarvis` command: `search(...)` is `jarvis search`,
`read(...)` is `jarvis read`, `read_many(...)` is `jarvis read URL URL …`. The
work — providers, fetching, extraction, PDFs, the cache, the browser rung — is
the server's (`edge/src/research/`), so a page one script read, the next has,
and the browser is driven one read at a time across all of them. Standard
library only, through `tools.sdk`.
"""

from __future__ import annotations

from tools import sdk

_DEFAULT_MAX_CHARS = 12000


def search(query: str, max_results: int = 8) -> list[dict]:
    """Web search. Returns [{title, url, snippet}, ...] — leads, not answers.

    Uses Tavily or Brave when an API key is configured (TAVILY_API_KEY /
    BRAVE_API_KEY in the server's environment), otherwise DuckDuckGo. Snippets
    are teasers: read the promising results — several at once with
    read_many(urls) — before drawing conclusions. Raises `jarvis.JarvisError`
    with every provider's reason when none answers.
    """
    return sdk.call("search", query=query, max_results=max_results)


def read(
    url: str,
    max_chars: int = _DEFAULT_MAX_CHARS,
    browser: bool = False,
    js: bool = False,
    offset: int = 0,
    fresh: bool = False,
) -> str:
    """Fetch a URL and return its text: a web page's main content (markup/nav/ads
    stripped), a PDF's text page by page, a text/JSON/CSV/XML body as it is.
    Any other file (image, zip, Office…) comes back as one line naming its type
    and size — download those yourself.

    A web page has two rungs: a plain HTTP fetch, then the persistent real
    browser when that comes back empty — which is what gets past sites that
    refuse automation and what renders a client-side page. `browser=True` (or
    the older `js=True`) skips straight to it, worth naming when a site is known
    to block.

    Returns max_chars from `offset`, with an explicit marker saying what is
    left. The full text is kept for 15 minutes, so a larger max_chars or the
    next offset costs no fetch; `fresh=True` fetches again. A page that can't
    be read comes back as the message saying why, not an exception. Several
    URLs at once: read_many(urls) (also `read.many`).
    """
    return sdk.call(
        "read", url=url, max_chars=max_chars, browser=browser or js, offset=offset, fresh=fresh
    )


def read_many(
    urls: list[str],
    max_chars: int = _DEFAULT_MAX_CHARS,
    browser: bool = False,
    offset: int = 0,
    fresh: bool = False,
) -> dict[str, str]:
    """read() several URLs at once → {url: text}, in the order given.

    Each value is what read(url, ...) would return; a URL that fails gets its
    failure message, never an exception, so one bad link costs only its own
    entry. Plain fetches run in parallel; pages that need the real browser
    take turns in it.
    """
    if isinstance(urls, str):
        urls = [urls]
    if not urls:
        return {}
    return sdk.call(
        "read_many", urls=list(urls), max_chars=max_chars, browser=browser, offset=offset, fresh=fresh
    )


# Reachable from a script that imported only `read`.
setattr(read, "many", read_many)  # noqa: B010
