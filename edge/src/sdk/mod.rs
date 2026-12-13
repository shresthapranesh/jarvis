//! `jarvis` — the platform's commands for the agent's `run` commands: the
//! binary invoked as `jarvis` (the server links it into `$WORK_DIR/bin`,
//! first on a command's `PATH` — `shell::link_cli`), or `jarvis-edge sdk …`.
//!
//! ```text
//! jarvis help [<category>]                 what there is (disabled functions hidden)
//! jarvis <category> <verb> [args…]         e.g. jarvis memory search "query" --k 3
//! jarvis <function> [args…]                e.g. jarvis search_memory "query"
//! jarvis call <function> ['<json>' …]      JSON kwargs (an object) / positionals (an array)
//! ```
//!
//! Python's `import jarvis` (`tools/sdk.py`) is a thin wrapper over
//! `jarvis call`. The functions, their parameters and docstrings are
//! `catalog.rs`; their bodies `functions.rs` — everything through the server's
//! GraphQL as the agent (`client.rs`), except `jobs` (`jobs.rs`).
//!
//! Output: a record or list is JSON on stdout (indented; `call` prints it on
//! one line), text is printed as it is. A wrong call (a missing, unknown or
//! badly-typed argument) prints the usage and the docstring's head on
//! stderr, exit 2; a refusal or a server/GraphQL error its message, exit 1.
//!
//! The tool policy (`tools.policy`, Settings → Tools) is applied here for
//! `sdk:<function>`: switched off → refused; approval → the request is
//! recorded (`requestToolApproval`) and waited on (`toolApproval`), while the
//! `run` command's timeout is held (`shell::Shell::hold`). No sandboxing
//! beyond that (root `CLAUDE.md`); the server still gates an agent's
//! destructive mutations (`approval::gate_action`).

mod args;
pub mod catalog;
mod client;
mod functions;
mod jobs;

use std::time::Duration;

use serde_json::{Map, Value, json};

use args::Call;
use catalog::{CATEGORIES, FUNCTIONS, Function};
use client::Client;
use functions::Out;

/// How often a gated call looks at its approval.
const GATE_POLL: Duration = Duration::from_millis(1500);
/// How long the policy read may take before the default policy is assumed.
const POLICY_TIMEOUT: Duration = Duration::from_secs(5);

/// What a function runs with: the server, its scope, the policy.
pub struct Ctx {
    api: Client,
    /// The scope the server gave this command; the agent can't choose a project.
    conversation: Option<String>,
    project: Option<String>,
    policies: Map<String, Value>,
}

impl Ctx {
    fn from_env() -> Self {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let conversation = var("JARVIS_CONVERSATION_ID");
        Ctx { api: Client::new(conversation.clone()), conversation, project: var("JARVIS_PROJECT_ID"), policies: Map::new() }
    }

    /// The `tools.policy` setting; unreadable (no server) is the default.
    async fn load_policy(&mut self) {
        let q = "query { setting(key: \"tools.policy\") { value } }";
        if let Ok(data) = self.api.query_for(q, json!({}), POLICY_TIMEOUT).await
            && let Ok(Value::Object(map)) = serde_json::from_str(data["setting"]["value"].as_str().unwrap_or_default())
        {
            self.policies = map;
        }
    }

    /// (enabled, needs approval) for a policy key.
    fn policy(&self, key: &str) -> (bool, bool) {
        match self.policies.get(key) {
            Some(Value::Object(e)) => (
                e.get("enabled").is_none_or(crate::pyjson::truthy),
                e.get("approval").is_some_and(crate::pyjson::truthy),
            ),
            _ => (true, false),
        }
    }

    fn enabled(&self, f: &Function) -> bool {
        self.policy(&format!("sdk:{}", f.name)).0
    }

    /// Refuse unless this call may go ahead now — after a human's yes, when
    /// its policy wants one.
    async fn enforce(&self, f: &Function, shown: Map<String, Value>) -> Result<(), String> {
        let key = format!("sdk:{}", f.name);
        let (enabled, approval) = self.policy(&key);
        let tool = format!("jarvis.{}", f.name);
        if !enabled {
            return Err(format!(
                "{tool} is switched off in Settings → Tools. Do not retry it; use another approach or tell the user what you need."
            ));
        }
        if !approval {
            return Ok(());
        }
        let mut args = crate::pyjson::dumps(&Value::Object(shown));
        if args.chars().count() > 8000 {
            args = crate::pyjson::dumps(&json!({"arguments": crate::pystr::prefix(&args, 8000)}));
        }
        let q = "mutation($k: String!, $t: String!, $a: String!, $c: String) { \
                 requestToolApproval(toolKey: $k, tool: $t, argsJson: $a, conversationId: $c) { id status } }";
        let data = self.api.query(q, json!({"k": key, "t": tool, "a": args, "c": self.conversation})).await?;
        let id = data["requestToolApproval"]["id"].as_str().unwrap_or_default().to_string();
        let (approved, answer) = self.await_gate(&id).await;
        if approved { Ok(()) } else { Err(denial(&tool, &answer)) }
    }

    /// Poll the request until it leaves `pending`: (approved, answer).
    async fn await_gate(&self, id: &str) -> (bool, String) {
        let deadline = tokio::time::Instant::now() + gate_timeout();
        let q = "query($id: String!) { toolApproval(id: $id) { status answer } }";
        while tokio::time::Instant::now() < deadline {
            if let Ok(data) = self.api.query(q, json!({"id": id})).await {
                let row = &data["toolApproval"];
                if row.is_null() {
                    return (false, "the approval request no longer exists".into());
                }
                if row["status"] != "pending" {
                    return (row["status"] == "approved", row["answer"].as_str().unwrap_or_default().into());
                }
            }
            tokio::time::sleep(GATE_POLL).await;
        }
        (false, "timed out waiting for approval".into())
    }
}

/// How long a gated call waits for a human before denying itself:
/// `JARVIS_TOOL_GATE_TIMEOUT` (at least 10 s), else 30 minutes — as the
/// server's own gate waits.
fn gate_timeout() -> Duration {
    let secs = std::env::var("JARVIS_TOOL_GATE_TIMEOUT").ok().and_then(|v| v.trim().parse::<f64>().ok()).map_or(1800.0, |s| s.max(10.0));
    Duration::from_secs_f64(secs)
}

/// What the agent reads when a human says no (`approvals::denial_message`).
fn denial(tool: &str, answer: &str) -> String {
    let reason = if !answer.is_empty() && !["no", "deny", "denied"].contains(&answer.to_lowercase().as_str()) {
        format!(" ({answer})")
    } else {
        String::new()
    };
    format!("Denied by a human{reason}: `{tool}` was not run. Do not retry it — continue without it, or say what you need and why.")
}

/// Why a command failed: a wrong call (exit 2) or anything else (exit 1).
enum Fail {
    Usage(String),
    Error(String),
}

/// Run the command line `args` (after `jarvis`); never returns.
pub fn main(args: Vec<String>) -> ! {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a tokio runtime");
    let code = runtime.block_on(run(args));
    std::process::exit(code)
}

async fn run(args: Vec<String>) -> i32 {
    use std::io::Write;
    let mut ctx = Ctx::from_env();
    let first = args.first().map(String::as_str);
    let result = match first {
        None | Some("help" | "--help" | "-h") => {
            ctx.load_policy().await;
            Ok(Out::Text(help(&ctx, args.get(1).map(String::as_str))))
        }
        Some("call") => match args.get(1).and_then(|n| catalog::by_name(n)) {
            Some(f) => match args::parse_json(&args[2..]) {
                Ok(call) => execute(&mut ctx, f, call).await.map(|out| match out {
                    // One JSON value on one line, whatever it is: what the Python wrapper parses.
                    Out::Text(t) => Out::Text(Value::String(t).to_string()),
                    Out::Json(v) => Out::Text(v.to_string()),
                    Out::Pages(pages) => {
                        let object: Map<String, Value> = pages.into_iter().map(|(u, t)| (u, Value::String(t))).collect();
                        Out::Text(Value::Object(object).to_string())
                    }
                }),
                Err(problem) => Err(Fail::Usage(args::usage(f, &problem))),
            },
            None => Err(Fail::Usage(format!(
                "jarvis call: no function {}. `jarvis help` lists them.",
                crate::pyjson::repr_str(args.get(1).map_or("", String::as_str))
            ))),
        },
        Some(word) => match (catalog::by_name(word), CATEGORIES.iter().any(|(c, _)| *c == word)) {
            (Some(f), _) => command_line(&mut ctx, f, &args[1..]).await,
            (None, true) => match args.get(1).map(String::as_str) {
                None | Some("help" | "--help" | "-h") => {
                    ctx.load_policy().await;
                    Ok(Out::Text(help(&ctx, Some(word))))
                }
                Some(verb) => match catalog::by_verb(word, verb) {
                    Some(f) => command_line(&mut ctx, f, &args[2..]).await,
                    None => {
                        let verbs: Vec<&str> = FUNCTIONS.iter().filter(|f| f.category == word).map(|f| f.verb).collect();
                        Err(Fail::Usage(format!("jarvis {word}: no command {verb:?}. Available: {}", verbs.join(", "))))
                    }
                },
            },
            (None, false) => {
                let names: Vec<&str> = CATEGORIES.iter().map(|(c, _)| *c).collect();
                Err(Fail::Usage(format!("Unknown command {word:?}. Categories: {} — see `jarvis help`.", names.join(", "))))
            }
        },
    };
    let mut stdout = std::io::stdout();
    match result {
        Ok(Out::Text(text)) => {
            let _ = writeln!(stdout, "{text}");
            0
        }
        Ok(Out::Json(value)) => {
            let _ = writeln!(stdout, "{}", serde_json::to_string_pretty(&value).unwrap_or_default());
            0
        }
        Ok(Out::Pages(pages)) => {
            let shown: Vec<String> = pages.iter().map(|(url, text)| format!("=== {url} ===\n{text}")).collect();
            let _ = writeln!(stdout, "{}", shown.join("\n\n"));
            0
        }
        Err(Fail::Usage(message)) => {
            eprintln!("{message}");
            2
        }
        Err(Fail::Error(message)) => {
            eprintln!("{message}");
            1
        }
    }
}

async fn command_line(ctx: &mut Ctx, f: &'static Function, argv: &[String]) -> Result<Out, Fail> {
    if argv.iter().any(|a| a == "--help" || a == "-h") {
        return Ok(Out::Text(entry(f)));
    }
    // `jarvis read URL URL …` is read_many.
    let f = match args::parse_command_line(f, argv) {
        Ok(call) if f.name == "read" && call.positional.len() > 1 => catalog::by_name("read_many").expect("read_many"),
        _ => f,
    };
    match args::parse_command_line(f, argv) {
        Ok(call) => execute(ctx, f, call).await,
        Err(problem) => Err(Fail::Usage(args::usage(f, &problem))),
    }
}

/// The policy gate first (a switched-off function says so, right arguments
/// or not), then the arguments, then the body.
async fn execute(ctx: &mut Ctx, f: &'static Function, call: Call) -> Result<Out, Fail> {
    ctx.load_policy().await;
    ctx.enforce(f, args::shown(f, &call)).await.map_err(Fail::Error)?;
    let bound = args::bind(f, &call).map_err(|problem| Fail::Usage(args::usage(f, &problem)))?;
    functions::call(f.name, ctx, &bound).await.map_err(Fail::Error)
}

/// One function as `help` shows it: the command line, the Python call, the
/// whole docstring.
fn entry(f: &Function) -> String {
    let mut out = vec![f.command(), f.signature()];
    out.extend(f.doc.lines().map(|l| if l.is_empty() { String::new() } else { format!("    {l}") }));
    out.join("\n")
}

/// What there is to do — a category's functions in full, or the
/// categories. A switched-off function isn't listed: the catalogue is what
/// you can do, and advertising a locked door only invites a call that fails.
fn help(ctx: &Ctx, category: Option<&str>) -> String {
    let Some(category) = category else {
        let mut lines = vec![
            "jarvis — the platform's commands. `jarvis help <category>` shows each one's arguments.".to_string(),
            "Run them in the shell, or from Python: `import jarvis`, then jarvis.<function>(…).".to_string(),
            String::new(),
        ];
        for (name, blurb) in CATEGORIES {
            if FUNCTIONS.iter().any(|f| f.category == *name && ctx.enabled(f)) {
                lines.push(format!("  {name:<14}{blurb}"));
            }
        }
        return lines.join("\n");
    };
    let key = category.trim().to_lowercase();
    let Some((name, blurb)) = CATEGORIES.iter().find(|(c, _)| *c == key) else {
        let names: Vec<&str> = CATEGORIES.iter().map(|(c, _)| *c).collect();
        return format!("Unknown category {}. Available: {}", crate::pyjson::repr_str(category), names.join(", "));
    };
    let funcs: Vec<&Function> = FUNCTIONS.iter().filter(|f| f.category == *name && ctx.enabled(f)).collect();
    if funcs.is_empty() {
        return format!("jarvis {name} — every tool in this category is switched off.");
    }
    let mut out = vec![format!("jarvis {name} — {blurb}"), String::new()];
    for f in funcs {
        out.push(entry(f));
        out.push(String::new());
    }
    out.join("\n").trim_end().to_string()
}
