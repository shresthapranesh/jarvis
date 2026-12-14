//! What the `jarvis` CLI can do: every function, its category and verb, its
//! parameters (Python's names, types and defaults — `import jarvis` calls the
//! same table) and its docstring, the only documentation `jarvis help` shows.
//! The Tools settings page lists this table too (`gql/tools.rs`).
//!
//! A new function: an entry here (in its category's place — `help` lists in
//! this order), its body in `functions.rs`.

/// A parameter's type, as Python wrote it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Ty {
    Str,
    OptStr,
    Int,
    OptInt,
    Float,
    Bool,
    /// `str | dict`: a dict goes on as its JSON.
    StrOrDict,
    /// `list[str] | None`.
    OptList,
    /// `list[str]`, required: on the command line, every positional
    /// argument (`jarvis read-many URL URL …`).
    List,
    /// `str | list[str]`: a list is a command's arguments, quoted for the shell.
    StrOrList,
    /// `dict | None`.
    OptDict,
}

impl Ty {
    /// Python's annotation.
    pub fn python(self) -> &'static str {
        match self {
            Ty::Str => "str",
            Ty::OptStr => "str | None",
            Ty::Int => "int",
            Ty::OptInt => "int | None",
            Ty::Float => "float",
            Ty::Bool => "bool",
            Ty::StrOrDict => "str | dict",
            Ty::OptList => "list[str] | None",
            Ty::List => "list[str]",
            Ty::StrOrList => "str | list[str]",
            Ty::OptDict => "dict | None",
        }
    }

    /// Whether `None` is one of its values.
    pub fn nullable(self) -> bool {
        matches!(self, Ty::OptStr | Ty::OptInt | Ty::OptList | Ty::OptDict)
    }
}

/// A parameter's default.
#[derive(Clone, Copy, Debug)]
pub enum Def {
    Required,
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(&'static str),
}

impl Def {
    /// Python's `repr` of it.
    fn python(self) -> String {
        match self {
            Def::Required => String::new(),
            Def::Null => "None".into(),
            Def::Bool(true) => "True".into(),
            Def::Bool(false) => "False".into(),
            Def::Int(n) => n.to_string(),
            Def::Float(x) => crate::pyjson::float_repr(x),
            Def::Str(s) => crate::pyjson::repr_str(s),
        }
    }

    pub fn value(self) -> serde_json::Value {
        match self {
            Def::Required | Def::Null => serde_json::Value::Null,
            Def::Bool(b) => b.into(),
            Def::Int(n) => n.into(),
            Def::Float(x) => x.into(),
            Def::Str(s) => s.into(),
        }
    }
}

pub struct Param {
    pub name: &'static str,
    pub ty: Ty,
    pub default: Def,
}

pub struct Function {
    /// The SDK's name: `jarvis.<name>(…)`, `jarvis call <name>`.
    pub name: &'static str,
    pub category: &'static str,
    /// `jarvis <category> <verb>`.
    pub verb: &'static str,
    pub params: &'static [Param],
    /// `**fields` / `**kwargs`: keyword arguments past the named ones.
    pub rest: Option<&'static str>,
    pub returns: &'static str,
    pub doc: &'static str,
}

impl Function {
    /// `jarvis.read_artifact(artifact_id: str, version: int | None = None) -> str`.
    pub fn signature(&self) -> String {
        let mut parts: Vec<String> = self
            .params
            .iter()
            .map(|p| match p.default {
                Def::Required => format!("{}: {}", p.name, p.ty.python()),
                d => format!("{}: {} = {}", p.name, p.ty.python(), d.python()),
            })
            .collect();
        if let Some(rest) = self.rest {
            parts.push(format!("**{rest}"));
        }
        format!("jarvis.{}({}) -> {}", self.name, parts.join(", "), self.returns)
    }

    /// `jarvis artifacts read ARTIFACT_ID [--version VERSION]`.
    pub fn command(&self) -> String {
        let mut out = format!("jarvis {} {}", self.category, self.verb);
        for p in self.params {
            let flag = p.name.replace('_', "-");
            let arg = match p.default {
                Def::Required if p.ty == Ty::List => format!("{} …", p.name.trim_end_matches('s').to_uppercase()),
                Def::Required => p.name.to_uppercase(),
                Def::Bool(false) => format!("[--{flag}]"),
                Def::Bool(true) => format!("[--no-{flag}]"),
                _ => format!("[--{flag} {}]", p.name.to_uppercase()),
            };
            out.push(' ');
            out.push_str(&arg);
        }
        if let Some(rest) = self.rest {
            out.push_str(&format!(" [--{} VALUE …]", if rest == "fields" { "FIELD" } else { "KEY" }));
        }
        out
    }

    /// The docstring's first paragraph, at most two lines — what a wrong call shows.
    pub fn head(&self) -> Vec<&'static str> {
        let first = self.doc.split("\n\n").next().unwrap_or("").trim();
        first.lines().take(2).collect()
    }

    /// The docstring's first line: the Tools page's description.
    pub fn summary(&self) -> &'static str {
        self.doc.lines().next().unwrap_or("")
    }
}

/// A function by its SDK name.
pub fn by_name(name: &str) -> Option<&'static Function> {
    FUNCTIONS.iter().find(|f| f.name == name)
}

/// A function by `<category> <verb>` — its verb, or its SDK name as the verb.
pub fn by_verb(category: &str, verb: &str) -> Option<&'static Function> {
    let verb = verb.replace('-', "_");
    FUNCTIONS.iter().find(|f| f.category == category && (f.verb.replace('-', "_") == verb || f.name == verb))
}

/// The keyword arguments `update_<x>(id, **fields)` takes, typed as the
/// matching `create_<x>` types them, so `--enabled false` is a bool.
pub fn field_type(function: &str, field: &str) -> Option<Ty> {
    let create = match function {
        "update_automation" => "create_automation",
        "update_workflow" => "create_workflow",
        "update_skill" => "create_skill",
        _ => return None,
    };
    by_name(create)?.params.iter().find(|p| p.name == field).map(|p| match p.ty {
        // Updating, every field is optional.
        Ty::Str => Ty::OptStr,
        ty => ty,
    })
}

pub const CATEGORIES: &[(&str, &str)] = &[
    ("web", "search the web; read pages, PDFs and text files (`jarvis search`, `jarvis read`)"),
    ("browser", "drive the persistent logged-in browser: goto, snapshot, click/type by ref, screenshot"),
    ("artifacts", "read/list saved deliverables (write_artifact stays a tool)"),
    ("conversations", "search and re-read past chats (in a project, its other conversations), message another one"),
    ("automations", "scheduled or on-demand tasks (cron, code, webhook, monitor)"),
    ("board", "durable background tasks that run on their own agent"),
    ("workflows", "multi-step node graphs (run_workflow stays a tool)"),
    ("skills", "saved reusable procedures you can author and reload"),
    ("memory", "long-term facts and per-project shared memory"),
    ("mcp", "external MCP tool servers loaded on demand"),
    ("jobs", "shell commands too long for one `run` call, run in the background with a log"),
];

pub const FUNCTIONS: &[Function] = &[
    Function {
        name: "search",
        category: "web",
        verb: "search",
        params: &[
            Param { name: "query", ty: Ty::Str, default: Def::Required },
            Param { name: "max_results", ty: Ty::Int, default: Def::Int(8) }
        ],
        rest: None,
        returns: "list[dict]",
        doc: r#"Web search. Returns [{title, url, snippet}, ...] — leads, not answers.

Uses Tavily or Brave when an API key is configured (TAVILY_API_KEY /
BRAVE_API_KEY in the server's environment), otherwise DuckDuckGo. Snippets
are teasers: read the promising results — several at once with
`jarvis read URL URL …` — before drawing conclusions."#,
    },
    Function {
        name: "read",
        category: "web",
        verb: "read",
        params: &[
            Param { name: "url", ty: Ty::Str, default: Def::Required },
            Param { name: "max_chars", ty: Ty::Int, default: Def::Int(12000) },
            Param { name: "browser", ty: Ty::Bool, default: Def::Bool(false) },
            Param { name: "offset", ty: Ty::Int, default: Def::Int(0) },
            Param { name: "fresh", ty: Ty::Bool, default: Def::Bool(false) }
        ],
        rest: None,
        returns: "str",
        doc: r#"Fetch a URL and return its text: a web page's main content (markup/nav/ads
stripped), a PDF's text page by page, a text/JSON/CSV/XML body as it is.
Any other file (image, zip, Office…) comes back as one line naming its type
and size — download those yourself (`curl -L -o <file> <url>`).

A web page has two rungs: a plain HTTP fetch, then the persistent real
browser when that comes back empty — which is what gets past sites that
refuse automation and what renders a client-side page. `--browser` skips
straight to it, worth naming when a site is known to block.

Returns max_chars from `offset`, with an explicit marker saying what is
left. The full text is kept for 15 minutes, so a larger max_chars or the
next offset costs no fetch; `--fresh` fetches again. Several URLs at once:
`jarvis read URL URL …` (read_many)."#,
    },
    Function {
        name: "read_many",
        category: "web",
        verb: "read-many",
        params: &[
            Param { name: "urls", ty: Ty::List, default: Def::Required },
            Param { name: "max_chars", ty: Ty::Int, default: Def::Int(12000) },
            Param { name: "browser", ty: Ty::Bool, default: Def::Bool(false) },
            Param { name: "offset", ty: Ty::Int, default: Def::Int(0) },
            Param { name: "fresh", ty: Ty::Bool, default: Def::Bool(false) }
        ],
        rest: None,
        returns: "dict[str, str]",
        doc: r#"read several URLs at once → {url: text}, in the order given.

Also `jarvis read URL URL …`. Each value is what read(url, ...) would
return; a URL that fails gets its failure message, never an error, so one
bad link costs only its own entry. Plain fetches run in parallel (six at a
time); pages that need the real browser take turns in it. On the command
line each page is printed under a `=== <url> ===` line."#,
    },
    Function {
        name: "browser_goto",
        category: "browser",
        verb: "goto",
        params: &[Param { name: "url", ty: Ty::Str, default: Def::Required }],
        rest: None,
        returns: "str",
        doc: r#"Open a URL in the browser's tab — the persistent, logged-in one the live view shows.

Waits for the page to load and settle, then prints the final URL and title.
A challenge page ("verify you are human") is handed to a human to clear in
the window, and the command waits for them. Next: `jarvis browser snapshot`."#,
    },
    Function {
        name: "browser_snapshot",
        category: "browser",
        verb: "snapshot",
        params: &[
            Param { name: "selector", ty: Ty::OptStr, default: Def::Null },
            Param { name: "max_chars", ty: Ty::Int, default: Def::Int(12000) },
            Param { name: "offset", ty: Ty::Int, default: Def::Int(0) }
        ],
        rest: None,
        returns: "str",
        doc: r#"The page as text: title, URL, then an outline — headings, text, lists, tables — with every control tagged by a ref like [e7].

Each control shows its role, name, value or state (checked, disabled…), a
link where it goes, a select its options. click/type/select take the refs;
they stay valid until the next snapshot or navigation. `--selector CSS`
outlines one part of the page; a long outline is cut at max_chars with a
note (`--offset N` for the rest). Frames' content isn't outlined — use eval
or a screenshot."#,
    },
    Function {
        name: "browser_click",
        category: "browser",
        verb: "click",
        params: &[Param { name: "target", ty: Ty::Str, default: Def::Required }],
        rest: None,
        returns: "str",
        doc: r#"Click an element as a user would: scrolled into view, a real mouse click at its centre.

target: a ref from the last snapshot (e12), a CSS selector, or text=Label.
Prints what followed — navigated (to where), a new tab (now driven), a
dialog (accepted), or no navigation — so no snapshot is needed just to know."#,
    },
    Function {
        name: "browser_type",
        category: "browser",
        verb: "type",
        params: &[
            Param { name: "target", ty: Ty::Str, default: Def::Required },
            Param { name: "text", ty: Ty::Str, default: Def::Required },
            Param { name: "submit", ty: Ty::Bool, default: Def::Bool(false) },
            Param { name: "append", ty: Ty::Bool, default: Def::Bool(false) }
        ],
        rest: None,
        returns: "str",
        doc: r#"Type into a text field (a ref, a CSS selector or text=Label): its contents replaced, or kept with --append.

--submit presses Enter afterwards and says what followed. Prints the
field's value after (a password's length only)."#,
    },
    Function {
        name: "browser_press",
        category: "browser",
        verb: "press",
        params: &[Param { name: "key", ty: Ty::Str, default: Def::Required }],
        rest: None,
        returns: "str",
        doc: r#"Press a key on whatever has focus, and say what followed.

Enter, Tab, Escape, Backspace, Delete, Space, ArrowUp/Down/Left/Right,
PageUp, PageDown, Home, End, F1–F12, one character, or a combination:
Shift+Tab, Control+a."#,
    },
    Function {
        name: "browser_scroll",
        category: "browser",
        verb: "scroll",
        params: &[Param { name: "target", ty: Ty::Str, default: Def::Str("down") }],
        rest: None,
        returns: "str",
        doc: r#"Scroll: down / up (most of a screen, with the wheel at the viewport's centre), top / bottom, or a ref or selector into view.

Prints which part of the page is showing."#,
    },
    Function {
        name: "browser_select",
        category: "browser",
        verb: "select",
        params: &[
            Param { name: "target", ty: Ty::Str, default: Def::Required },
            Param { name: "value", ty: Ty::Str, default: Def::Required }
        ],
        rest: None,
        returns: "str",
        doc: r#"Choose an option of a <select> (a combobox in the snapshot) by its value or its text.

A custom dropdown isn't a <select>: click it, snapshot, click the option."#,
    },
    Function {
        name: "browser_back",
        category: "browser",
        verb: "back",
        params: &[],
        rest: None,
        returns: "str",
        doc: r#"Go back one page in the tab's history; prints where it landed."#,
    },
    Function {
        name: "browser_wait",
        category: "browser",
        verb: "wait",
        params: &[
            Param { name: "target", ty: Ty::Str, default: Def::Required },
            Param { name: "timeout", ty: Ty::Float, default: Def::Float(10.0) }
        ],
        rest: None,
        returns: "str",
        doc: r#"Wait a time (2000, 2s) or until a CSS selector shows a visible element or text=… is on the page, up to timeout seconds (at most 60)."#,
    },
    Function {
        name: "browser_eval",
        category: "browser",
        verb: "eval",
        params: &[Param { name: "js", ty: Ty::Str, default: Def::Required }],
        rest: None,
        returns: "str",
        doc: r#"Run JavaScript in the page and print its value — the last expression's, promises awaited; JSON, a string as it is.

For what the outline doesn't show (an attribute, a table as data) or the
page's own functions. A thrown error is the command's error."#,
    },
    Function {
        name: "browser_screenshot",
        category: "browser",
        verb: "screenshot",
        params: &[Param { name: "full", ty: Ty::Bool, default: Def::Bool(false) }],
        rest: None,
        returns: "str",
        doc: r#"Screenshot the tab — the viewport, or the whole page with --full (up to 8000 px tall).

Saved as $JARVIS_OUT/browser-<n>.png (a JPEG when a PNG would be too big
to show), so the run tool shows it to you after the output; prints the path."#,
    },
    Function {
        name: "browser_tabs",
        category: "browser",
        verb: "tabs",
        params: &[],
        rest: None,
        returns: "str",
        doc: r#"The browser's tabs, numbered; * marks the one these commands drive and the live view shows."#,
    },
    Function {
        name: "browser_tab",
        category: "browser",
        verb: "tab",
        params: &[Param { name: "index", ty: Ty::Int, default: Def::Required }],
        rest: None,
        returns: "str",
        doc: r#"Drive tab <index> (from `jarvis browser tabs`) and bring it to the front."#,
    },
    Function {
        name: "browser_new_tab",
        category: "browser",
        verb: "new-tab",
        params: &[Param { name: "url", ty: Ty::OptStr, default: Def::Null }],
        rest: None,
        returns: "str",
        doc: r#"Open a new tab and drive it — at url, loaded as goto loads one."#,
    },
    Function {
        name: "browser_close_tab",
        category: "browser",
        verb: "close-tab",
        params: &[Param { name: "index", ty: Ty::OptInt, default: Def::Null }],
        rest: None,
        returns: "str",
        doc: r#"Close a tab (the driven one by default) and drive its neighbour. The last tab stays."#,
    },
    Function {
        name: "list_artifacts",
        category: "artifacts",
        verb: "list",
        params: &[
            Param { name: "all_conversations", ty: Ty::Bool, default: Def::Bool(false) }
        ],
        rest: None,
        returns: "list[dict]",
        doc: r#"Saved artifacts, newest first — current conversation unless all_conversations."#,
    },
    Function {
        name: "read_artifact",
        category: "artifacts",
        verb: "read",
        params: &[
            Param { name: "artifact_id", ty: Ty::Str, default: Def::Required },
            Param { name: "version", ty: Ty::OptInt, default: Def::Null }
        ],
        rest: None,
        returns: "str",
        doc: r#"Markdown content of an artifact — latest, or a specific version."#,
    },
    Function {
        name: "list_artifact_versions",
        category: "artifacts",
        verb: "versions",
        params: &[
            Param { name: "artifact_id", ty: Ty::Str, default: Def::Required }
        ],
        rest: None,
        returns: "list[dict]",
        doc: r#"Version history for an artifact, oldest first."#,
    },
    Function {
        name: "search_conversations",
        category: "conversations",
        verb: "search",
        params: &[
            Param { name: "query", ty: Ty::Str, default: Def::Required },
            Param { name: "project_only", ty: Ty::Bool, default: Def::Bool(true) },
            Param { name: "surface", ty: Ty::OptStr, default: Def::Str("web") },
            Param { name: "limit", ty: Ty::Int, default: Def::Int(8) }
        ],
        rest: None,
        returns: "list[dict]",
        doc: r#"Past conversations that mention `query`, best match first.

Keyword search (BM25) over message text plus a substring match on titles —
there is no embedding here, so unlike search_memory it rewards the exact
tokens you expect on the page (names, ids, filenames, error strings) rather
than a paraphrase of the idea. In a project this searches that project's
other chats; pass project_only=False to search every conversation instead.

The current conversation is excluded — you are already in it. Each hit
carries a `snippet` and a `conversation_id` to pass to read_conversation."#,
    },
    Function {
        name: "read_conversation",
        category: "conversations",
        verb: "read",
        params: &[
            Param { name: "conversation_id", ty: Ty::OptStr, default: Def::Null },
            Param { name: "limit", ty: Ty::Int, default: Def::Int(40) },
            Param { name: "max_chars", ty: Ty::Int, default: Def::Int(2000) }
        ],
        rest: None,
        returns: "dict",
        doc: r#"The last `limit` messages of a conversation, oldest first.

Defaults to the current conversation, which is how you re-read turns that
have dropped out of context after compaction. Message bodies over
`max_chars` are truncated; tool steps are not included, only what the user
and the assistant said."#,
    },
    Function {
        name: "list_conversations",
        category: "conversations",
        verb: "list",
        params: &[
            Param { name: "limit", ty: Ty::Int, default: Def::Int(20) }
        ],
        rest: None,
        returns: "list[dict]",
        doc: r#"The other conversations in this project, most recently active first.

Only meaningful inside a project, where the set is bounded and every
member is about the same thing — it answers "what else has been worked on
here". Outside a project there is no such set, only the user's entire
history, so this raises; use search_conversations, which needs a question.

Incognito conversations are never listed. Project members are always web
conversations, so there is no surface to choose."#,
    },
    Function {
        name: "send_message",
        category: "conversations",
        verb: "send",
        params: &[
            Param { name: "conversation_id", ty: Ty::Str, default: Def::Required },
            Param { name: "message", ty: Ty::Str, default: Def::Required }
        ],
        rest: None,
        returns: "dict",
        doc: r#"Send a message to another conversation; the agent there answers it in that conversation.

It arrives as a turn of its own, marked as coming from this conversation
(or joins the run already going there — `queued`). One-way: nothing comes
back here, so say everything the other agent needs, and what you want done
with it. Find the id with search_conversations / list_conversations. A
message you received this way names its sender's id; write back only when
there is something the sender needs to know."#,
    },
    Function {
        name: "list_automations",
        category: "automations",
        verb: "list",
        params: &[
            
        ],
        rest: None,
        returns: "list[dict]",
        doc: r#"All automations with id, name, input_type, schedule, enabled."#,
    },
    Function {
        name: "list_automation_runs",
        category: "automations",
        verb: "runs",
        params: &[
            Param { name: "automation_id", ty: Ty::OptStr, default: Def::Null },
            Param { name: "limit", ty: Ty::Int, default: Def::Int(20) }
        ],
        rest: None,
        returns: "list[dict]",
        doc: r#"Automation runs, newest first, with status and a preview of the output.

One automation's runs, or every automation's when automation_id is None.
status: "pending" | "running" | "done" | "no_change" (a monitor saw nothing
new) | "error" | "stopped" | "skipped". `preview` is the start of the output,
or of the error when there is none; read_automation_run has the whole text."#,
    },
    Function {
        name: "read_automation_run",
        category: "automations",
        verb: "run",
        params: &[
            Param { name: "run_id", ty: Ty::Str, default: Def::Required }
        ],
        rest: None,
        returns: "dict",
        doc: r#"One automation run in full: status, times, its whole output and error."#,
    },
    Function {
        name: "create_automation",
        category: "automations",
        verb: "create",
        params: &[
            Param { name: "name", ty: Ty::Str, default: Def::Required },
            Param { name: "input_type", ty: Ty::Str, default: Def::Required },
            Param { name: "prompt_text", ty: Ty::OptStr, default: Def::Null },
            Param { name: "schedule", ty: Ty::OptStr, default: Def::Null },
            Param { name: "model", ty: Ty::OptStr, default: Def::Null },
            Param { name: "code_text", ty: Ty::OptStr, default: Def::Null },
            Param { name: "webhook_url", ty: Ty::OptStr, default: Def::Null },
            Param { name: "webhook_method", ty: Ty::OptStr, default: Def::Null },
            Param { name: "webhook_headers", ty: Ty::OptStr, default: Def::Null },
            Param { name: "webhook_body", ty: Ty::OptStr, default: Def::Null },
            Param { name: "description", ty: Ty::OptStr, default: Def::Null },
            Param { name: "enabled", ty: Ty::Bool, default: Def::Bool(true) },
            Param { name: "stateful", ty: Ty::Bool, default: Def::Bool(false) }
        ],
        rest: None,
        returns: "dict",
        doc: r#"Create an automation — a task that runs on a cron schedule or on demand.

input_type:
  "prompt"  — an agent run; set prompt_text (+ optional model, stateful=True
              to share one conversation across runs).
  "code"    — set code_text; runs as a Python subprocess.
  "webhook" — set webhook_url (+ method / headers-JSON / body).
  "monitor" — always-stateful prompt run that watches prompt_text's target
              (e.g. "NVDA close; alert below 150") and notifies only on change.
schedule is a cron expression ("0 9 * * *" = daily 9am), interpreted in the
server's local timezone, not UTC; None = manual only."#,
    },
    Function {
        name: "update_automation",
        category: "automations",
        verb: "update",
        params: &[
            Param { name: "automation_id", ty: Ty::Str, default: Def::Required }
        ],
        rest: Some("fields"),
        returns: "dict",
        doc: r#"Update an automation. Pass only the fields to change.

The mutation takes a whole AutomationInput, so current values are read
first and merged with `fields`. Keys are the create_automation arg names."#,
    },
    Function {
        name: "delete_automation",
        category: "automations",
        verb: "delete",
        params: &[
            Param { name: "automation_id", ty: Ty::Str, default: Def::Required }
        ],
        rest: None,
        returns: "bool",
        doc: r#"Delete an automation by id."#,
    },
    Function {
        name: "list_tasks",
        category: "board",
        verb: "list",
        params: &[
            Param { name: "status", ty: Ty::OptStr, default: Def::Null }
        ],
        rest: None,
        returns: "list[dict]",
        doc: r#"Board tasks (durable background work items), highest priority first.

status: "todo" | "ready" | "running" | "blocked" | "done" | "archived";
None lists everything except archived."#,
    },
    Function {
        name: "create_task",
        category: "board",
        verb: "create",
        params: &[
            Param { name: "title", ty: Ty::Str, default: Def::Required },
            Param { name: "body", ty: Ty::Str, default: Def::Required },
            Param { name: "priority", ty: Ty::Int, default: Def::Int(0) },
            Param { name: "depends_on", ty: Ty::OptList, default: Def::Null },
            Param { name: "model", ty: Ty::OptStr, default: Def::Null },
            Param { name: "skill", ty: Ty::OptStr, default: Def::Null },
            Param { name: "start", ty: Ty::Bool, default: Def::Bool(true) },
            Param { name: "decompose", ty: Ty::Bool, default: Def::Bool(false) }
        ],
        rest: None,
        returns: "dict",
        doc: r#"Create a durable board task that runs in the background on its own agent.

depends_on: ids of tasks that must finish first; their completion summaries
are handed to this task as context. start=False parks it in todo.
decompose=True has a planner split it into parallel subtasks, with this
task running last as the synthesis step (cannot combine with depends_on).
For an in-conversation checklist use the write_todos tool instead."#,
    },
    Function {
        name: "list_workflows",
        category: "workflows",
        verb: "list",
        params: &[
            
        ],
        rest: None,
        returns: "list[dict]",
        doc: r#"All saved workflows with id, name, description."#,
    },
    Function {
        name: "read_workflow",
        category: "workflows",
        verb: "read",
        params: &[
            Param { name: "workflow_id", ty: Ty::Str, default: Def::Required }
        ],
        rest: None,
        returns: "dict",
        doc: r#"A workflow including its full `definition` JSON (nodes + edges)."#,
    },
    Function {
        name: "create_workflow",
        category: "workflows",
        verb: "create",
        params: &[
            Param { name: "name", ty: Ty::Str, default: Def::Required },
            Param { name: "definition", ty: Ty::StrOrDict, default: Def::Required },
            Param { name: "description", ty: Ty::OptStr, default: Def::Null }
        ],
        rest: None,
        returns: "dict",
        doc: r#"Create a workflow — a graph of nodes for multi-step pipelines.

definition is JSON (dict or string) with `nodes` + `edges` lists. Node
types include agent / conditional / map / start / router / sequential /
parallel / loop / approval / planner."#,
    },
    Function {
        name: "update_workflow",
        category: "workflows",
        verb: "update",
        params: &[
            Param { name: "workflow_id", ty: Ty::Str, default: Def::Required }
        ],
        rest: Some("fields"),
        returns: "dict",
        doc: r#"Update a workflow. Pass only what changes: name, description, definition."#,
    },
    Function {
        name: "delete_workflow",
        category: "workflows",
        verb: "delete",
        params: &[
            Param { name: "workflow_id", ty: Ty::Str, default: Def::Required }
        ],
        rest: None,
        returns: "bool",
        doc: r#"Delete a workflow by id."#,
    },
    Function {
        name: "list_skills",
        category: "skills",
        verb: "list",
        params: &[
            
        ],
        rest: None,
        returns: "list[dict]",
        doc: r#"All skills with id, name, description, enabled (bodies not included)."#,
    },
    Function {
        name: "use_skill",
        category: "skills",
        verb: "use",
        params: &[
            Param { name: "name", ty: Ty::Str, default: Def::Required }
        ],
        rest: None,
        returns: "str",
        doc: r#"Load a saved skill's full body — the procedure to follow."#,
    },
    Function {
        name: "create_skill",
        category: "skills",
        verb: "create",
        params: &[
            Param { name: "name", ty: Ty::Str, default: Def::Required },
            Param { name: "description", ty: Ty::Str, default: Def::Required },
            Param { name: "body", ty: Ty::Str, default: Def::Required },
            Param { name: "enabled", ty: Ty::Bool, default: Def::Bool(true) }
        ],
        rest: None,
        returns: "dict",
        doc: r#"Save a reusable procedure you can reload later with use_skill(name).

name: unique kebab-case handle. description: one line on WHEN to use it —
the routing key matched against future intent, so make it trigger-oriented.
body: the full markdown procedure; only loaded on use, so be detailed."#,
    },
    Function {
        name: "update_skill",
        category: "skills",
        verb: "update",
        params: &[
            Param { name: "skill_id", ty: Ty::Str, default: Def::Required }
        ],
        rest: Some("fields"),
        returns: "dict",
        doc: r#"Update a skill. Pass only what changes: name, description, body, enabled.

Changing the description re-embeds it for intent retrieval."#,
    },
    Function {
        name: "delete_skill",
        category: "skills",
        verb: "delete",
        params: &[
            Param { name: "skill_id", ty: Ty::Str, default: Def::Required }
        ],
        rest: None,
        returns: "bool",
        doc: r#"Delete a skill by id."#,
    },
    Function {
        name: "search_memory",
        category: "memory",
        verb: "search",
        params: &[
            Param { name: "query", ty: Ty::Str, default: Def::Required },
            Param { name: "k", ty: Ty::Int, default: Def::Int(5) },
            Param { name: "include_archived", ty: Ty::Bool, default: Def::Bool(false) }
        ],
        rest: None,
        returns: "list[dict]",
        doc: r#"Top-k long-term memory facts for `query` by cosine similarity.

Facts unused for months are archived out of your context;
`include_archived=True` searches them too (restore one with
restore_memory)."#,
    },
    Function {
        name: "update_memory",
        category: "memory",
        verb: "update",
        params: &[
            Param { name: "memory_id", ty: Ty::Str, default: Def::Required },
            Param { name: "text", ty: Ty::Str, default: Def::Required },
            Param { name: "kind", ty: Ty::OptStr, default: Def::Null },
            Param { name: "topic", ty: Ty::OptStr, default: Def::Null }
        ],
        rest: None,
        returns: "dict",
        doc: r#"Correct a long-term memory in place — e.g. when the user contradicts it.

`memory_id` is the id shown next to the memory in your context, or from
search_memory. `text` is a short fragment ("Lives in Austin", not "The
user lives in Austin"). `kind`: "core" | "fact" to move it; `topic`:
profile | work | projects | preferences | people | interests | other to
refile it; omit either to keep it."#,
    },
    Function {
        name: "forget_memory",
        category: "memory",
        verb: "forget",
        params: &[
            Param { name: "memory_id", ty: Ty::Str, default: Def::Required }
        ],
        rest: None,
        returns: "bool",
        doc: r#"Delete a long-term memory — when the user asks to forget it, or it's wrong.

False when there was no memory with that id."#,
    },
    Function {
        name: "restore_memory",
        category: "memory",
        verb: "restore",
        params: &[
            Param { name: "memory_id", ty: Ty::Str, default: Def::Required }
        ],
        rest: None,
        returns: "dict",
        doc: r#"Bring back a memory archived for going unused, so it is recalled again."#,
    },
    Function {
        name: "project_memory",
        category: "memory",
        verb: "project",
        params: &[
            Param { name: "action", ty: Ty::Str, default: Def::Str("read") },
            Param { name: "content", ty: Ty::OptStr, default: Def::Null }
        ],
        rest: None,
        returns: "str",
        doc: r#"Read or update the shared memory of this conversation's project.

A short shared summary — NOT a log — injected into the context of every
conversation in the project on every turn. Append only what would make a
future conversation act differently: stack, architecture decisions,
project-specific conventions, key paths, goals/status. If in doubt, don't
write. Global facts (user info, general prefs) belong in `remember`;
current-task progress belongs in todos.

`append` silently drops lines already present (near-matches included) and
refuses to push memory past 24k chars — condense with `write` instead.

action: "read" | "append" (add a note) | "write" (replace the whole memory)."#,
    },
    Function {
        name: "mcp_servers",
        category: "mcp",
        verb: "servers",
        params: &[
            
        ],
        rest: None,
        returns: "list[dict]",
        doc: r#"List connected MCP servers: name, load mode, and tool count.

load_mode "always" means that server's tools are already bound as normal
tools — call them directly instead of going through mcp_call."#,
    },
    Function {
        name: "mcp_tools",
        category: "mcp",
        verb: "tools",
        params: &[
            Param { name: "server", ty: Ty::OptStr, default: Def::Null }
        ],
        rest: None,
        returns: "list[dict]",
        doc: r#"Tool names + descriptions for one MCP server (or all of them).

Descriptions only — call mcp_help(server, tool) for the argument schema."#,
    },
    Function {
        name: "mcp_help",
        category: "mcp",
        verb: "help",
        params: &[
            Param { name: "server", ty: Ty::Str, default: Def::Required },
            Param { name: "tool", ty: Ty::Str, default: Def::Required }
        ],
        rest: None,
        returns: "str",
        doc: r#"Full description + JSON argument schema for one MCP tool.

Read this before the first call to a tool — argument names are the server's,
not something to guess."#,
    },
    Function {
        name: "mcp_call",
        category: "mcp",
        verb: "call",
        params: &[
            Param { name: "server", ty: Ty::Str, default: Def::Required },
            Param { name: "tool", ty: Ty::Str, default: Def::Required },
            Param { name: "args", ty: Ty::OptDict, default: Def::Null }
        ],
        rest: Some("kwargs"),
        returns: "str",
        doc: r#"Call one MCP tool and return its output as text.

Arguments go in `args` (or as keywords). A failure *inside* the tool comes
back as text prefixed with "MCP tool error:" rather than raising, so you can
read the server's own message and retry with corrected arguments. An unknown
server or tool name raises — check mcp_tools(server) for the real names."#,
    },
    Function {
        name: "start_job",
        category: "jobs",
        verb: "start",
        params: &[
            Param { name: "command", ty: Ty::StrOrList, default: Def::Required },
            Param { name: "name", ty: Ty::OptStr, default: Def::Null }
        ],
        rest: None,
        returns: "str",
        doc: r#"Start a shell command in the background and return its job id at once.

For work longer than a `run` call's timeout — a big download, a build, a
training run. It runs in the current working directory (the workspace), in
a session of its own (the call ending or timing out doesn't stop it),
stdout and stderr going to a log file. Check on it with job(id); stop it
with stop_job(id).

Args:
    command: A shell command line, or a list of arguments (quoted for you).
    name: A short label to tell it by in list_jobs()."#,
    },
    Function {
        name: "job",
        category: "jobs",
        verb: "show",
        params: &[
            Param { name: "job_id", ty: Ty::Str, default: Def::Required },
            Param { name: "lines", ty: Ty::Int, default: Def::Int(20) }
        ],
        rest: None,
        returns: "dict",
        doc: r#"Where a job stands, and the last `lines` lines of its log.

Returns {id, name, command, pid, status, exit_code, elapsed, log, tail}:
status is "running", "exited" (exit_code says how), "stopped" (by
stop_job) or "gone" (ended without an exit code — killed, or the machine
restarted). elapsed is seconds since it started, until it ended. The full
log is the file at `log`."#,
    },
    Function {
        name: "stop_job",
        category: "jobs",
        verb: "stop",
        params: &[
            Param { name: "job_id", ty: Ty::Str, default: Def::Required },
            Param { name: "grace", ty: Ty::Float, default: Def::Float(5.0) }
        ],
        rest: None,
        returns: "dict",
        doc: r#"Stop a running job and everything it started.

SIGTERM, then SIGKILL after `grace` seconds. Returns job(job_id)."#,
    },
    Function {
        name: "list_jobs",
        category: "jobs",
        verb: "list",
        params: &[
            Param { name: "all_conversations", ty: Ty::Bool, default: Def::Bool(false) }
        ],
        rest: None,
        returns: "list[dict]",
        doc: r#"Jobs started with start_job, newest first.

This conversation's, or every conversation's with all_conversations=True;
each as job() gives it, without the log's tail."#,
    },
];
