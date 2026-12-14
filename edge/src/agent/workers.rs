//! What an agent delegates to: the one sub-agent prompt and toolset, and
//! `spawn_workers` (a port of `tools/workers.py`) for a workflow's agent node.
//!
//! There are no roles: every sub-agent and worker is the same general
//! worker, and what it is for is whatever its task says.
//!
//! A turn's sub-agents are conversations of their own, run as jobs
//! (`turn.rs`, `Kind::Subagent`). A workflow's agent node has no
//! conversation to hang them on, so its `spawn_workers` still runs each task
//! on a worker in memory, all at once: the node's model (or the
//! `workers.model` setting's), the same prompt and tools, a history of its
//! own and the node's workspace, gone when it answers. A worker's model and tool calls
//! reach the node as `Note`s, which count against the workflow's budget.
//!
//! A worker answers unknown tools, arguments its tool's signature won't take
//! (`tools::Args`) and gated calls itself.

use serde_json::{Map, Value};
use tokio::sync::mpsc::UnboundedSender;

use super::tools::{Args, Policy, Toolset};
use super::{Agent, artifacts, files};
use crate::llm::shape::{self, Layout};
use crate::llm::transcript::{Content, Message, Part, Role, ToolCall, Typed};
use crate::llm::{self, Delta, Endpoints, Request, compact};
use crate::{pyjson, pystr};

/// A worker's `recursion_limit`: generous, but under the main agent's.
const RECURSION_LIMIT: u32 = 50;

/// A sub-agent's system prompt (`turn.rs`), and a workflow node's worker's.
/// There is one kind of either: what it is for, and how it should go about
/// it, is whatever the agent that tasked it says. Its Python lines are there
/// only when jarvis's Python runs, as the main prompt's (`prompt::with_python`).
pub fn subagent_prompt() -> &'static str {
    static RENDERED: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    RENDERED.get_or_init(|| super::prompt::with_python(SUBAGENT_PROMPT, crate::config::python().usable))
}

const SUBAGENT_PROMPT: &str = "You are a sub-agent: another agent has delegated a task to you, and your reply goes back to that agent, not \
     to a person. Do what the task asks, the way it asks — its instructions on approach, sources, scope, format \
     and length are yours to follow. You see only this conversation: everything you were given is in the task and \
     its context — and the project's instructions, when the work is part of one — and later messages here are \
     follow-ups on the same work. Work with run(command) — a shell command, with full network/filesystem access, \
     in the workspace you share with the agent that tasked you: its files are there, and what you write there it \
     can read. Nothing but files is kept between calls, so write a script file and run it, and save what you'll \
     reuse. {{python}}In Python, `from tools.research import search, read` — search(query) returns [{title, url, snippet}] \
     leads and read(url) returns a page's main text.{{/python}}{{no-python}}The web: `jarvis search \"query\"` returns \
     [{title, url, snippet}] leads and `jarvis read <url>` a page's main text. There is no Python here: compute with \
     the shell (awk, sed, sort, jq where installed).{{/no-python}} The platform is the `jarvis` command (`jarvis help`). Use \
     read_file/write_file/list_files for files and the artifact tools for documents worth keeping. \
     Verify before you report: run what you wrote, read what you cite. If you cannot do or find something, say so \
     explicitly — do not guess. When you are done, give your complete answer concisely as your final response.";

/// The tools every sub-agent and worker has; the `always` MCP servers' follow.
pub const SUBAGENT_TOOLS: &[&str] =
    &["run", "read_file", "write_file", "list_files", "write_artifact", "read_artifact", "list_artifacts"];

/// One task, as far as Python reads it before the worker starts.
#[derive(Debug, PartialEq)]
pub struct Task {
    /// `None`: the spec has no `task`, which fails its worker (`KeyError`).
    pub task: Option<String>,
    /// `str()` of a truthy `context`.
    pub context: Option<String>,
}

/// `spawn_workers(tasks: list[dict])`'s argument, if every spec is one
/// Python reads without raising outside a worker; anything odder is
/// Python's to run.
pub fn tasks(raw: &Value) -> Option<Vec<Task>> {
    raw.as_array()?
        .iter()
        .map(|spec| {
            let spec = spec.as_object()?;
            let task = match spec.get("task") {
                None => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => return None,
            };
            let context = spec.get("context").filter(|v| pyjson::truthy(v)).map(pyjson::py_str);
            Some(Task { task, context })
        })
        .collect()
}

/// What a worker tells the node that spawned it, for its budget.
pub enum Note {
    /// A finished model call.
    Llm { input: Option<i64>, output: Option<i64> },
    /// A tool call starting.
    Tool,
}

/// The model a run's workers use: `workers.model` when it names one in the
/// catalog, else the run's own.
pub async fn model_for(pool: &sqlx::SqlitePool, run_model: &str) -> String {
    let set = crate::catalog::setting(pool, "workers.model").await.ok().flatten();
    let Some(model) = set.map(|m| m.trim().to_string()).filter(|m| !m.is_empty()) else {
        return run_model.to_string();
    };
    match crate::catalog::is_valid_model(pool, &model).await {
        Ok(true) => model,
        _ => {
            tracing::warn!("workers.model {model:?} is not in the catalog — workers run on {run_model}");
            run_model.to_string()
        }
    }
}

/// What the workers share with the node that spawned them: its model and
/// tool policy.
pub struct Ctx<'a> {
    pub agent: &'a Agent,
    pub policy: &'a Policy,
    pub mcp: &'a crate::mcp::Snapshot,
    pub model: String,
    pub ends: Endpoints,
    /// `should_use_cache(model)`.
    pub cache: bool,
    pub notes: UnboundedSender<Note>,
    /// The node's workspace, which its workers share.
    pub workspace: &'a std::path::Path,
}

impl Ctx<'_> {
    fn note(&self, note: Note) {
        // The receiver lives as long as the call; a send after it is gone
        // has no one left to tell.
        let _ = self.notes.send(note);
    }
}

/// Run every task at once; the answers in task order.
pub async fn spawn(ctx: &Ctx<'_>, tasks: Vec<Task>) -> String {
    let runs = tasks.into_iter().enumerate().map(|(i, task)| one(ctx, task, i + 1));
    futures_util::future::join_all(runs).await.join("\n\n---\n\n")
}

/// `run_one`: its part of the answer.
async fn one(ctx: &Ctx<'_>, spec: Task, idx: usize) -> String {
    let label = pystr::prefix(spec.task.as_deref().unwrap_or(""), 80).to_string();
    let prefix = format!("Task: {label}");
    // Its own key, so its model calls are cached together.
    let key = format!("worker::w{idx}::{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
    let outcome = match spec.task {
        None => Err("'task'".to_string()),
        Some(task) => {
            let query = match &spec.context {
                Some(c) => format!("Context: {c}\n\nTask: {task}"),
                None => task,
            };
            Worker::new(ctx, idx, key).run(query).await
        }
    };
    match outcome {
        Ok(answer) => {
            tracing::info!("worker {idx} done ({} chars): {label}", pystr::len(&answer));
            format!("{prefix}\n{answer}")
        }
        Err(e) => {
            tracing::warn!("worker {idx} failed: {label} — {e}");
            format!("{prefix}\nERROR: {e}")
        }
    }
}

/// A worker's tool call, its arguments checked.
#[derive(Debug, PartialEq)]
enum Call {
    Run { command: String, timeout: std::time::Duration },
    ReadFile { filepath: String },
    WriteFile { filepath: String, content: String },
    ListFiles { directory: String },
    WriteArtifact { title: String, content: Option<String>, file_path: Option<String>, artifact_id: Option<String> },
    ReadArtifact { artifact_id: String, version: Option<i64> },
    ListArtifacts { all_conversations: bool },
    Mcp { server: String, tool: String, args: Value },
}

/// How one call of a batch goes.
enum Planned {
    /// ToolNode's answer for a tool the worker isn't bound to.
    Unknown(String),
    /// A bound tool: whether a human approves it first, and the call —
    /// or `invoke_tool`'s answer to its arguments.
    Bound { gated: bool, call: Result<Call, String> },
}

struct Worker<'c, 'a> {
    ctx: &'c Ctx<'a>,
    idx: usize,
    /// Its own, for the model's cache.
    key: String,
    tools: Toolset,
    steps: u32,
}

impl<'c, 'a> Worker<'c, 'a> {
    fn new(ctx: &'c Ctx<'a>, idx: usize, key: String) -> Self {
        // The main agent's policy: a tool a human switched off doesn't come
        // back through a worker, and a gated one still asks.
        let tools = super::tools::bound_named(ctx.policy, SUBAGENT_TOOLS, Some(ctx.mcp));
        Worker { ctx, idx, key, tools, steps: 0 }
    }

    async fn run(&mut self, query: String) -> Result<String, String> {
        let mut history = vec![Message::new(Role::User, Content::Text(query))];
        loop {
            self.take_step()?;
            let reply = self.model_step(&history).await?;
            history.push(reply.clone());
            if let Some(why) = llm::cut_short(&reply) {
                return Err(why);
            }
            if reply.tool_calls.is_empty() {
                return Ok(answer(&reply));
            }
            self.take_step()?;
            let results = self.tool_step(&reply.tool_calls).await?;
            history.extend(results);
        }
    }

    fn take_step(&mut self) -> Result<(), String> {
        if self.steps >= RECURSION_LIMIT {
            return Err(format!("worker {} reached its limit of {RECURSION_LIMIT} steps", self.idx));
        }
        self.steps += 1;
        Ok(())
    }

    /// The worker prompt, and the history trimmed and repaired
    /// as every model call's is.
    async fn model_step(&mut self, history: &[Message]) -> Result<Message, String> {
        let ctx = self.ctx;
        let provider = ctx.model.split_once(':').map_or("", |(p, _)| p);
        let history = compact::per_call_for(&ctx.model, history.to_vec());
        let shaped = shape::repair_orphan_tool_calls(shape::strip_thinking_for(&ctx.model, history));
        let append_only = llm::preserves_thinking(&ctx.model);
        let layout = Layout { system: subagent_prompt(), segments: &[], volatile: "", cache: ctx.cache, provider, append_only };
        let prompt = shape::build(&layout, shaped);
        let blobs = Default::default();
        let req = Request {
            model: &ctx.model,
            prompt: &prompt,
            tools: &self.tools.schemas,
            blobs: &blobs,
            effort: super::effort(&ctx.agent.pool, &ctx.model, "worker", None).await,
            // The worker's own, so its calls stay together.
            cache_key: Some(&self.key),
        };
        // Nothing of a worker is shown as it comes.
        let mut on_delta = |_: Delta| {};
        let reply = llm::complete(&ctx.agent.http, &ctx.ends, &req, &mut on_delta).await.map_err(|e| e.message)?;
        let usage = reply.message.usage.clone().unwrap_or_default();
        ctx.note(Note::Llm { input: usage.input, output: usage.output });
        Ok(reply.message)
    }

    /// One batch: every gate answered in call order, then the calls, each
    /// result in order.
    async fn tool_step(&mut self, calls: &[ToolCall]) -> Result<Vec<Message>, String> {
        let mut planned: Vec<Planned> = calls.iter().map(|c| self.plan(c)).collect();
        for (call, plan) in calls.iter().zip(planned.iter_mut()) {
            if let Planned::Bound { gated: true, .. } = plan {
                *plan = match self.gate(call).await? {
                    None => match std::mem::replace(plan, Planned::Unknown(String::new())) {
                        Planned::Bound { call, .. } => Planned::Bound { gated: false, call },
                        unknown => unknown,
                    },
                    Some(denied) => Planned::Unknown(denied),
                };
            }
        }
        let mut results = Vec::with_capacity(calls.len());
        for (call, plan) in calls.iter().zip(planned) {
            let (content, status, artifact) = match plan {
                Planned::Unknown(answer) => (Content::Text(answer), "error", None),
                Planned::Bound { call: Err(answer), .. } => {
                    self.ctx.note(Note::Tool);
                    (Content::Text(answer), "error", None)
                }
                Planned::Bound { call: Ok(Call::Mcp { server, tool, args }), .. } => {
                    self.ctx.note(Note::Tool);
                    let r = self.ctx.agent.mcp.call(&server, &tool, &args, None).await?;
                    (super::turn::mcp_content(&r.blocks), if r.is_error { "error" } else { "success" }, r.artifact)
                }
                Planned::Bound { call: Ok(native), .. } => {
                    self.ctx.note(Note::Tool);
                    (Content::Text(self.run_call(native).await?), "success", None)
                }
            };
            results.push(Message {
                name: Some(call.name.clone()),
                tool_call_id: call.id.clone(),
                status: Some(status.into()),
                artifact,
                ..Message::new(Role::Tool, content)
            });
        }
        Ok(results)
    }

    fn plan(&self, call: &ToolCall) -> Planned {
        if !self.tools.schemas.iter().any(|t| t.name == call.name) {
            return Planned::Unknown(super::tools::unknown_tool(&call.name, &self.tools.schemas));
        }
        let gated = self.ctx.policy.needs_approval(&call.name);
        let call = match self.tools.mcp_server(&call.name) {
            Some(server) => Ok(Call::Mcp { server: server.to_string(), tool: call.name.clone(), args: call.args.clone() }),
            None => check(&call.name, &call.args),
        };
        Planned::Bound { gated, call }
    }

    /// `make_tool_gate` for one call: `None` once approved, else the answer
    /// the model gets.
    async fn gate(&self, call: &ToolCall) -> Result<Option<String>, String> {
        let ctx = self.ctx;
        let pool = &ctx.agent.pool;
        let key = ctx.policy.key_for(&call.name);
        // Shown in the approvals inbox: a workflow's node has no chat to ask in.
        let request =
            crate::approvals::create(pool, &key, &call.name, &call.args, None, None).await.map_err(|e| e.to_string())?;
        tracing::info!("tool gate: waiting on approval {} for {} (worker {})", request.id, call.name, self.idx);
        let outcome = crate::approvals::wait(pool, &request.id, crate::approvals::gate_timeout()).await.map_err(|e| e.to_string())?;
        let (approved, answer) = match outcome {
            crate::approvals::Outcome::Answered { approved, answer } => (approved, answer),
            crate::approvals::Outcome::TimedOut => (false, "timed out".to_string()),
        };
        tracing::info!("tool gate: {} {} ({})", call.name, if approved { "approved" } else { "denied" }, request.id);
        Ok((!approved).then(|| crate::approvals::denial_message(&call.name, &answer)))
    }

    /// One of the worker's tools; an `Err` is what Python raises, which
    /// fails the worker.
    async fn run_call(&mut self, call: Call) -> Result<String, String> {
        let ctx = self.ctx;
        let pool = &ctx.agent.pool;
        // Files are the workspace's; a stored artifact's relative name the
        // checkout's, as the Python server's working directory had it.
        let (cwd, app) = (ctx.workspace, crate::config::app_dir());
        match call {
            Call::Run { command, timeout } => {
                let cmd = crate::shell::Command {
                    command: &command,
                    timeout,
                    workspace: ctx.workspace,
                    conversation_id: None,
                    project_id: None,
                };
                ctx.agent.shell.run(&cmd).await.map(|out| out.text())
            }
            Call::ReadFile { filepath } => files::read_file(cwd, &filepath),
            Call::WriteFile { filepath, content } => files::write_file(cwd, &filepath, &content),
            Call::ListFiles { directory } => files::list_files(cwd, &directory),
            Call::WriteArtifact { title, content, file_path, artifact_id } => {
                let scope = artifacts::Scope {
                    pool,
                    dir: &ctx.agent.artifacts_dir,
                    cwd,
                    conversation_id: None,
                    message_id: None,
                };
                let written =
                    artifacts::write(&scope, &title, content.as_deref(), file_path.as_deref(), artifact_id.as_deref()).await?;
                Ok(written.answer)
            }
            Call::ReadArtifact { artifact_id, version } => {
                artifacts::read(pool, &ctx.agent.artifacts_dir, &app, &artifact_id, version).await
            }
            Call::ListArtifacts { all_conversations } => artifacts::list(pool, None, all_conversations).await,
            Call::Mcp { .. } => unreachable!("an MCP call runs in tool_step"),
        }
    }
}

/// The worker's answer: its last reply's text — the text blocks of a
/// reply in parts, or the parts themselves if none has text.
pub(super) fn answer(reply: &Message) -> String {
    match &reply.content {
        Content::Text(s) => s.clone(),
        Content::Parts(parts) => {
            let texts: Vec<&str> = parts
                .iter()
                .filter_map(|p| match p {
                    Part::Typed(Typed::Text { text, .. }) => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            let joined = pystr::strip(&texts.join(" ")).to_string();
            if joined.is_empty() { pyjson::py_repr(&super::turn::lc_blocks(parts)) } else { joined }
        }
    }
}

// ── arguments ───────────────────────────────────────────────────────────────

/// The call as its tool's signature takes it, or `invoke_tool`'s answer.
/// Pydantic's lax mode: extra keys ignored, an integer from a whole float
/// or a numeric string, a boolean from 0/1 or a word.
fn check(name: &str, args: &Value) -> Result<Call, String> {
    let empty = Map::new();
    let mut a = Args::new(args.as_object().unwrap_or(&empty));
    let call = match name {
        "run" => Call::Run { command: a.str("command"), timeout: a.run_timeout() },
        "read_file" => Call::ReadFile { filepath: a.str("filepath") },
        "write_file" => Call::WriteFile { filepath: a.str("filepath"), content: a.str("content") },
        "list_files" => Call::ListFiles { directory: a.str("directory") },
        "write_artifact" => Call::WriteArtifact {
            title: a.str("title"),
            content: a.opt_str("content"),
            file_path: a.opt_str("file_path"),
            artifact_id: a.opt_str("artifact_id"),
        },
        "read_artifact" => Call::ReadArtifact { artifact_id: a.str("artifact_id"), version: a.opt_int("version") },
        "list_artifacts" => Call::ListArtifacts { all_conversations: a.bool("all_conversations", false) },
        other => unreachable!("{other} is no worker tool"),
    };
    a.finish(name, args, call)
}


#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn specs_python_reads_without_raising() {
        let got = tasks(&json!([
            {"task": "a"},
            {"task": "b", "context": 0},
            // A `role` from when workers had them is ignored.
            {"task": "c", "role": "coder", "context": {"k": 1}},
            {"context": "x"},
        ]))
        .unwrap();
        assert_eq!(got[0], Task { task: Some("a".into()), context: None });
        assert_eq!(got[1].context, None);
        assert_eq!(got[2].context.as_deref(), Some("{'k': 1}"));
        assert_eq!(got[3].task, None);
        for odd in [json!([{"task": 5}]), json!(["x"]), json!({"task": "x"})] {
            assert_eq!(tasks(&odd), None, "{odd}");
        }
    }

    #[test]
    fn bad_arguments_are_worded_as_python_words_them() {
        let err = |name: &str, args: Value| check(name, &args).unwrap_err();
        assert_eq!(
            err("read_file", json!({})),
            "Error invoking tool 'read_file' with kwargs {} with error:\n filepath: Field required\n Please fix the error \
             and try again."
        );
        assert!(err("read_file", json!({"filepath": null})).contains("filepath: Input should be a valid string"));
        assert!(
            err("read_artifact", json!({"artifact_id": "a", "version": "two"}))
                .contains("version: Input should be a valid integer, unable to parse string as an integer")
        );
        assert!(
            err("read_artifact", json!({"artifact_id": "a", "version": 1.5}))
                .contains("version: Input should be a valid integer, got a number with a fractional part")
        );
        assert!(err("read_artifact", json!({"artifact_id": "a", "version": [1]})).contains("version: Input should be a valid integer\n"));
        assert!(
            err("list_artifacts", json!({"all_conversations": 2}))
                .contains("all_conversations: Input should be a valid boolean, unable to interpret input")
        );
        assert!(err("list_artifacts", json!({"all_conversations": null})).contains("all_conversations: Input should be a valid boolean\n"));
        assert_eq!(
            err("write_file", json!({"filepath": "x"})),
            "Error invoking tool 'write_file' with kwargs {'filepath': 'x'} with error:\n content: Field required\n Please \
             fix the error and try again."
        );
        assert_eq!(check("read_file", &json!({"filepath": "x", "extra": 1})).unwrap(), Call::ReadFile { filepath: "x".into() });
        assert_eq!(
            check("read_artifact", &json!({"artifact_id": "a", "version": true})).unwrap(),
            Call::ReadArtifact { artifact_id: "a".into(), version: Some(1) }
        );
    }

    #[test]
    fn an_answer_is_the_last_replys_text() {
        let parts: Message = serde_json::from_value(json!({"v": 1, "role": "assistant", "content": [
            {"type": "thinking", "thinking": "hm"}, {"type": "text", "text": " a"}, {"type": "text", "text": "b "}]}))
        .unwrap();
        assert_eq!(answer(&parts), "a b");
        assert_eq!(answer(&Message::new(Role::Assistant, Content::Text("x".into()))), "x");
    }
}
