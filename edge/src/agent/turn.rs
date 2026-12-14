//! One chat turn — `server/chat_runtime.py:_run_agent_task` and the loop in
//! `core/agent_loop.py`, for the turns the edge serves.
//!
//! The prompt goes into the thread and the plan is reset; then model step,
//! tool batch, repeat, until the model answers without calling a tool. Every
//! message is written as it arrives — the reply before any of its tools run,
//! each result once it and the calls before it are done — so a turn
//! re-claimed after a crash goes on from the rows.
//!
//! What goes wrong short of an answer goes back to the model rather than
//! ending the run: a tool that fails on the server's side is an error result
//! (`tool_failed`), a reply cut off at the output limit is asked for again
//! in smaller pieces (`cut_off`), and a run out of budget — told it was
//! running low at 80% — gets one closing reply (`last_word`). The first two
//! give up after a few in a row. Tested in `edge/tests/limits.rs`.
//!
//! The budget (`budget.rs`) is a run's only ceiling: there is no step limit
//! beside it. Its clock stops while the run waits on a person or on its
//! sub-agents, and a run claimed again after a restart starts from what its
//! thread says it had already spent (`spent`).
//!
//! A history that outgrows the model's threshold is summarized before the
//! call (`summarize.rs`). `run_agents` gives tasks to sub-agents — each a
//! conversation of its own, its turns queued jobs (`Kind::Subagent`) — and
//! waits for them or not; `run_workflow` runs its workflow here (`workflow/`).

use std::sync::Arc;

use serde_json::{Value, json};
use sha2::Digest;
use sqlx::SqlitePool;
use uuid::Uuid;

use super::automation::{self, Spec};
use super::board;
use super::events::Emitter;
use super::queue::Job;
use super::summarize::{self, Summarizer};
use super::thread::Thread;
use super::tools::{self, Native, Policy, Step};
use super::{Agent, Outcome, prompt, workers};
use crate::budget::{Budget, Limits};
use crate::gql::codec::now_stored;
use crate::llm::perf::PerfTracker;
use crate::llm::shape::{self, Layout};
use crate::llm::transcript::{Content, Media, Message, Part, Role, ToolCall, Typed};
use crate::llm::{self, Delta, Endpoints, Request};
use crate::pyjson;
use crate::runs::Run;

/// Tool calls in a row that may fail on the server's side — a workspace that
/// can't be made, an MCP server that dropped — before the run fails with the
/// last one. Until then the model reads the failure and goes another way.
const MAX_TOOL_FAILURES: u32 = 3;

/// Replies in a row that may hit the model's output limit before the run fails.
const MAX_CUT_OFFS: u32 = 2;

/// Tool batches in a row with the same calls and the same results before
/// the model is told so. Nothing judges the run: the note is appended to the
/// result it has just read again.
const REPEATS_NOTED: u32 = 3;

/// How far into its budget a run is told it is running low.
const LOW_AT: f64 = 0.8;

/// How long a run past its limit has to say where it got to.
const CLOSING_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

const LOW_NOTE: &str = "## Running low\n\nThis run has used most of the budget it is allowed and will be \
stopped soon. Finish what matters most, put anything half-done where it can be found again, then write your answer: \
what is done and what is left.";

/// What a reply cut off at the output limit is answered with: its calls…
const CUT_CALLS: &str = "Not run: your reply reached the output limit before this call was complete. Do it in smaller \
pieces — several shorter commands, or a file or document written a part at a time.";
/// …or, when it was text, the message after it.
const CUT_TEXT: &str = "[Your reply was cut off at the output limit. Go on from exactly where it stopped, without \
repeating what you already wrote.]";

/// On a message the loop wrote into the thread itself (`CUT_TEXT`): not what
/// the user asked, so not what memory is retrieved for.
const NOTICE_KEY: &str = "notice";

/// `user_message_id`: the prompt's thread id, derived from the task so a
/// re-claimed turn replaces its prompt rather than adding a second.
pub fn user_message_id(task_id: &str) -> String {
    Uuid::new_v5(&Uuid::NAMESPACE_URL, format!("jarvis-turn:{task_id}").as_bytes()).to_string()
}

/// How a turn stopped short of an answer.
enum Stop {
    /// Stopped by a human, or by its budget.
    Cancelled,
    /// The model call or a tool failed.
    Failed(String),
}

/// What a turn is for: where its prompt comes from and where its end goes.
pub enum Kind {
    /// A chat turn: the user's message, answered on its Message row.
    Chat,
    /// A prompt or monitor automation's run (`automation.rs`).
    Automation(Spec),
    /// A board task's run (`board.rs`), with the board tools bound.
    Board(board::Spec),
    /// A sub-agent's turn on its own conversation: a chat turn with the
    /// sub-agent prompt and tools in place of the main agent's.
    Subagent,
}

impl Kind {
    fn name(&self) -> &'static str {
        match self {
            Kind::Chat => "chat",
            Kind::Automation(_) => "automation",
            Kind::Board(_) => "board_task",
            Kind::Subagent => "subagent",
        }
    }

    /// A turn on a conversation someone reads: answered on its Message row,
    /// taking in what is sent to it meanwhile.
    fn conversational(&self) -> bool {
        matches!(self, Kind::Chat | Kind::Subagent)
    }
}

pub struct Turn<'a> {
    agent: &'a Agent,
    run: Arc<Run>,
    kind: Kind,
    task_id: String,
    /// The agent thread — and, for chat, the conversation.
    thread_id: String,
    /// The conversation `run`'s SDK is scoped to: `ToolContext.conversation_id`,
    /// which only chat sets.
    conversation: Option<String>,
    /// Where `run` commands work (`Turn::workspace`), once asked.
    workspace: Option<std::path::PathBuf>,
    model: String,
    query: String,
    /// The files sent with a chat turn (`uploads.rs`).
    attachments: Vec<crate::uploads::Attachment>,
    project_id: Option<String>,
    ephemeral: bool,
    /// This user message's retrieved context, by the message's id — the
    /// steps of one request reuse it, as Python's retrieval cache does.
    retrieved: Option<(Option<String>, Vec<crate::llm::shape::Segment>)>,
    cancel_requested: bool,
    started: chrono::DateTime<chrono::Utc>,
    events: Emitter,
    budget: Budget,
    perf: PerfTracker,
    /// The turn's streamed text: the message it finishes with.
    text: String,
    input_tokens: i64,
    output_tokens: i64,
    has_usage: bool,
    /// Claimed before: a restart interrupted it.
    resumed: bool,
    /// A sub-agent's parent conversation.
    parent: Option<String>,
    /// A sub-agent's turn whose answer goes to its parent as a message,
    /// unless someone is waiting for it.
    deliver: bool,
    /// The sub-agent turns whose usage this run has counted.
    collected: std::collections::HashSet<String>,
    /// Tool calls that failed on the server's side, in a row.
    tool_failures: u32,
    /// The last tool batch — its calls and their results, hashed — and how
    /// many in a row have been just that.
    repeated: (String, u32),
    /// Replies that hit the output limit, in a row.
    cut_offs: u32,
    /// The next reply goes on from one that was cut off mid-text.
    continuing: bool,
    /// The run is past its limit and this is its last call: what it is told.
    closing: Option<String>,
}

/// A sub-agent one of `run_agents`' tasks went to.
struct Tasked {
    agent_id: String,
    task_id: String,
    label: String,
}

impl<'a> Turn<'a> {
    pub fn chat(agent: &'a Agent, job: &Job, run: Arc<Run>) -> Option<Self> {
        let payload = &job.payload;
        let conversation_id = payload["conv_id"].as_str()?.to_string();
        let mut turn = Self::new(agent, job, run, Kind::Chat, conversation_id.clone(), payload["model"].as_str()?, payload["query"].as_str()?);
        turn.conversation = Some(conversation_id);
        turn.attachments = serde_json::from_value(payload["attachments"].clone()).unwrap_or_default();
        Some(turn)
    }

    /// A sub-agent's turn: a chat turn's payload. None for a payload
    /// without it.
    pub fn subagent(agent: &'a Agent, job: &Job, run: Arc<Run>) -> Option<Self> {
        let mut turn = Self::chat(agent, job, run)?;
        turn.budget = Budget::new(Limits::for_kind("subagent"));
        turn.kind = Kind::Subagent;
        turn.deliver = job.payload["deliver"].as_bool().unwrap_or(false);
        Some(turn)
    }

    /// An automation's run, on its conversation — the run's own, or the
    /// automation's when it is stateful — which `run`'s SDK is scoped to
    /// too. Its steps are rows of the reply it writes into
    /// (`automation::begin_conversation`).
    pub fn automation(agent: &'a Agent, job: &Job, run: Arc<Run>, spec: Spec) -> Self {
        let (thread, model, prompt) = (spec.thread_id(), spec.model.clone(), spec.prompt());
        let mut turn = Self::new(agent, job, run, Kind::Automation(spec), thread.clone(), &model, &prompt);
        turn.conversation = Some(thread);
        turn
    }

    /// A board task's run: its conversation's thread, which `run`'s SDK
    /// is scoped to too; steps announced, not written.
    pub fn board(agent: &'a Agent, job: &Job, run: Arc<Run>, spec: board::Spec) -> Self {
        let (thread, model, prompt) = (board::conversation_id(&spec.task_id), spec.model.clone(), spec.prompt.clone());
        let mut turn = Self::new(agent, job, run, Kind::Board(spec), thread.clone(), &model, &prompt);
        turn.conversation = Some(thread);
        turn.events = turn.events.without_rows();
        turn
    }

    fn new(agent: &'a Agent, job: &Job, run: Arc<Run>, kind: Kind, thread_id: String, model: &str, query: &str) -> Self {
        Turn {
            agent,
            events: Emitter::new(run.clone(), agent.pool.clone(), &job.id, &thread_id),
            run,
            budget: Budget::new(Limits::for_kind(kind.name())),
            kind,
            task_id: job.id.clone(),
            model: model.to_string(),
            query: query.to_string(),
            attachments: vec![],
            thread_id,
            conversation: None,
            workspace: None,
            project_id: None,
            ephemeral: false,
            retrieved: None,
            cancel_requested: job.cancel_requested,
            started: parse_stamp(&job.created_at),
            perf: PerfTracker::default(),
            text: String::new(),
            input_tokens: 0,
            output_tokens: 0,
            has_usage: false,
            resumed: job.attempts > 1,
            parent: None,
            deliver: false,
            collected: Default::default(),
            tool_failures: 0,
            repeated: Default::default(),
            cut_offs: 0,
            continuing: false,
            closing: None,
        }
    }

    fn pool(&self) -> &SqlitePool {
        &self.agent.pool
    }

    pub async fn run(mut self) -> Outcome {
        if self.kind.conversational() {
            let (project_id, ephemeral, parent) = self.scope().await;
            self.project_id = project_id;
            self.ephemeral = ephemeral;
            self.parent = parent;
        }
        if self.cancel_requested {
            self.run.update(|st| st.fields.cancelled = true);
        }
        let result = match Thread::load(self.pool(), &self.thread_id).await {
            Ok(mut thread) => self.start(&mut thread).await,
            Err(e) => Err(Stop::Failed(format!("reading the thread: {e}"))),
        };
        // A stopped run's sub-agents stop with it.
        if !matches!(self.kind, Kind::Subagent) && (matches!(result, Err(Stop::Cancelled)) || self.cancelled()) {
            self.cancel_agents().await;
        }
        // A run with no conversation leaves nowhere to find its sub-agents
        // again: their answers are in its reply, and they go with it.
        if self.conversation.is_none() {
            self.discard_agents().await;
        }
        match self.kind {
            Kind::Automation(_) => return self.finish_automation(result).await,
            Kind::Board(_) => return self.finish_board(result).await,
            Kind::Chat | Kind::Subagent => {}
        }
        match result {
            Ok(()) => self.finish_done().await,
            Err(Stop::Cancelled) => self.finish_stopped().await,
            Err(Stop::Failed(e)) => self.finish_failed(e).await,
        }
    }

    /// The prompt into the thread, then the loop.
    async fn start(&mut self, thread: &mut Thread) -> Result<(), Stop> {
        // The prompt — and for chat, the plan reset, live subscribers first,
        // as Python. An automation's thread keeps its plan between runs.
        // The prompt's id is derived from the run, so a re-claimed run
        // replaces it (Python gives an automation's a fresh one).
        let content = if self.attachments.is_empty() {
            Content::Text(self.query.clone())
        } else {
            crate::uploads::prompt(self.pool(), &self.agent.http, &self.query, &self.attachments, &mut thread.blobs)
                .await
                .map_err(|e| Stop::Failed(format!("reading the attachments: {e}")))?
        };
        let prompt = Message { id: Some(user_message_id(&self.task_id)), ..Message::new(Role::User, content) };
        let wrote = match &self.kind {
            Kind::Chat | Kind::Subagent => {
                self.events.emit("todos_updated", &json!({"todos": [], "source": "main"}));
                let wrote = async {
                    thread.set_todos(self.pool(), vec![]).await?;
                    thread.apply(self.pool(), vec![prompt]).await
                };
                wrote.await
            }
            Kind::Automation(spec) => {
                let wrote = async {
                    automation::begin_conversation(self.pool(), spec).await.map_err(|e| e.to_string())?;
                    thread.apply(self.pool(), vec![prompt]).await
                };
                wrote.await
            }
            Kind::Board(spec) => {
                let wrote = async {
                    board::begin_conversation(self.pool(), spec).await.map_err(|e| e.to_string())?;
                    thread.apply(self.pool(), vec![prompt]).await
                };
                wrote.await
            }
        };
        match wrote {
            Ok(()) => {
                if self.resumed {
                    self.spent(thread);
                }
                self.turn(thread).await
            }
            Err(e) => Err(Stop::Failed(e)),
        }
    }

    /// A run claimed again after a restart has spent what its thread shows
    /// since its prompt: the replies and their usage, the tool results. Its
    /// budget goes on from there rather than from nothing — a run that keeps
    /// being interrupted still ends. (Replies a compaction summarized away
    /// since aren't counted, nor the time it had run.)
    fn spent(&mut self, thread: &Thread) {
        let prompt = user_message_id(&self.task_id);
        let Some(at) = thread.messages.iter().position(|m| m.id.as_deref() == Some(prompt.as_str())) else { return };
        let (mut input, mut output, mut replies, mut results) = (0, 0, 0, 0);
        for m in &thread.messages[at + 1..] {
            match m.role {
                Role::Assistant => {
                    replies += 1;
                    if let Some(usage) = &m.usage {
                        self.has_usage |= usage.input.is_some() || usage.output.is_some();
                        input += usage.input.unwrap_or(0);
                        output += usage.output.unwrap_or(0);
                    }
                }
                Role::Tool => results += 1,
                _ => {}
            }
        }
        if replies == 0 {
            return;
        }
        tracing::info!("run {}: resumed with {replies} model call(s) and {} tokens already spent", self.task_id, input + output);
        self.input_tokens += input;
        self.output_tokens += output;
        self.budget.seed(input, output, replies, results);
        self.sync_fields();
    }

    // ── the loop ────────────────────────────────────────────────────────────

    async fn turn(&mut self, thread: &mut Thread) -> Result<(), Stop> {
        // What is bound is fixed for the run, as Python's built agent is.
        let mcp = self.agent.mcp.snapshot().await;
        let policy = Policy::load(self.pool(), &mcp).await;
        let mut bound = match &self.kind {
            // The main agent's policy: a tool a human switched off doesn't
            // come back through a sub-agent, and a gated one still asks.
            Kind::Subagent => tools::bound_named(&policy, workers::SUBAGENT_TOOLS, Some(&mcp)),
            kind => tools::bound_for(&policy, matches!(kind, Kind::Board(_)), true, &mcp),
        };
        if self.answerable().await {
            tools::bind_ask_user(&mut bound, &policy);
        }
        self.resume_agents(thread).await?;
        let ended = self.steps(thread, &bound, &policy, &mcp).await;
        // Out of budget: one more reply, to say where it got to.
        if let (Err(Stop::Cancelled), Some(reason)) = (&ended, self.budget.exceeded()) {
            let limit = format!("its budget ({reason})");
            self.last_word(thread, &bound.schemas, &mcp, &limit).await;
        }
        ended
    }

    async fn steps(
        &mut self,
        thread: &mut Thread,
        bound: &tools::Toolset,
        policy: &Policy,
        mcp: &crate::mcp::Snapshot,
    ) -> Result<(), Stop> {
        loop {
            self.check_stop()?;
            let reply = self.model_step(thread, &bound.schemas, mcp).await?;
            // What it said stays in the thread; calls it may have been cut
            // off in the middle of don't run.
            if llm::hit_output_limit(&reply) {
                self.cut_off(thread, &reply).await?;
                continue;
            }
            self.cut_offs = 0;
            if let Some(why) = llm::cut_short(&reply) {
                return Err(Stop::Failed(why));
            }
            if reply.tool_calls.is_empty() {
                return Ok(());
            }
            let steps = tools::plan(&reply.tool_calls, bound, policy);
            self.check_stop()?;
            self.tool_step(thread, &reply.tool_calls, steps, policy).await?;
        }
    }

    /// A reply that hit the output limit — usually one huge command or document
    /// written in a single call. The model is told, and tries again smaller:
    /// its calls are answered as not run, or a reply that was text is gone on
    /// with. A second in a row fails the run.
    async fn cut_off(&mut self, thread: &mut Thread, reply: &Message) -> Result<(), Stop> {
        self.cut_offs += 1;
        if self.cut_offs >= MAX_CUT_OFFS {
            return Err(Stop::Failed(format!("the reply hit the model's output limit {MAX_CUT_OFFS} times in a row")));
        }
        tracing::warn!("run {}: the reply hit the output limit; asking for it in smaller pieces", self.task_id);
        if !reply.tool_calls.is_empty() {
            return self.answer_open_calls(thread, CUT_CALLS).await.map_err(Stop::Failed);
        }
        let mut notice = Message { id: Some(Uuid::new_v4().to_string()), ..Message::new(Role::User, Content::Text(CUT_TEXT.into())) };
        notice.extras.insert(NOTICE_KEY.into(), Value::Bool(true));
        self.continuing = true;
        thread.apply(self.pool(), vec![notice]).await.map_err(Stop::Failed)
    }

    /// Every call of the thread's last reply that has no result is given
    /// `answer` as one, an error: the call didn't run and won't.
    async fn answer_open_calls(&mut self, thread: &mut Thread, answer: &str) -> Result<(), String> {
        let Some(at) = thread.messages.iter().rposition(|m| m.role == Role::Assistant) else { return Ok(()) };
        let after = &thread.messages[at + 1..];
        let unrun: Vec<Message> = thread.messages[at]
            .tool_calls
            .iter()
            .filter(|call| !after.iter().any(|m| m.role == Role::Tool && m.tool_call_id == call.id))
            .map(|call| Message {
                name: Some(call.name.clone()),
                tool_call_id: call.id.clone(),
                status: Some("error".into()),
                ..Message::new(Role::Tool, Content::Text(answer.into()))
            })
            .collect();
        if unrun.is_empty() {
            return Ok(());
        }
        thread.apply(self.pool(), unrun).await
    }

    /// A run out of budget gets one more reply, to say what is done,
    /// what isn't and where its work is — rather than ending on whatever it
    /// had streamed. Nothing it calls runs. Not for a run a person stopped,
    /// nor one whose last reply was already its answer. Whatever comes of
    /// it, the run ends as its limit ends it.
    async fn last_word(&mut self, thread: &mut Thread, bound: &[llm::Tool], mcp: &crate::mcp::Snapshot, limit: &str) {
        if super::queue::cancel_requested(self.pool(), &self.task_id).await.unwrap_or(true) {
            return;
        }
        if thread.messages.last().is_some_and(|m| m.role == Role::Assistant && m.tool_calls.is_empty()) {
            return;
        }
        let unrun = format!("Not run: this run reached {limit}.");
        if let Err(e) = self.answer_open_calls(thread, &unrun).await {
            return tracing::warn!("run {}: closing its open calls: {e}", self.task_id);
        }
        self.closing = Some(format!(
            "## Wrap up now\n\nThis run reached {limit}. This is its last reply, and no tool call in it will run. \
             Write your final answer from what you have: what is done, what is not, and where anything half-finished \
             is (files, artifacts) so the work can be picked up from there."
        ));
        match self.model_step(thread, bound, mcp).await {
            Ok(reply) if !reply.tool_calls.is_empty() => {
                if let Err(e) = self.answer_open_calls(thread, &unrun).await {
                    tracing::warn!("run {}: closing its open calls: {e}", self.task_id);
                }
            }
            Ok(_) | Err(Stop::Cancelled) => {}
            Err(Stop::Failed(e)) => tracing::warn!("run {}: its closing reply failed: {e}", self.task_id),
        }
        self.closing = None;
    }

    /// Most of the run's budget is spent.
    fn low(&self) -> bool {
        self.budget.nearing(LOW_AT)
    }

    fn check_stop(&self) -> Result<(), Stop> {
        if self.cancelled() { Err(Stop::Cancelled) } else { Ok(()) }
    }

    fn cancelled(&self) -> bool {
        self.run.fields().cancelled
    }

    /// Whether someone can answer `ask_user` here: a chat in the web app,
    /// which shows the question as a card. The bots can't show one yet.
    async fn answerable(&self) -> bool {
        if !matches!(self.kind, Kind::Chat) {
            return false;
        }
        let surface: Option<String> = sqlx::query_scalar("SELECT surface FROM conversations WHERE id = ?")
            .bind(&self.thread_id)
            .fetch_optional(self.pool())
            .await
            .ok()
            .flatten();
        surface.as_deref() == Some("web")
    }

    /// `ask_user`: the question recorded and shown in the chat, then its row
    /// polled until the user answers, as a gate waits. A stop while waiting
    /// stops the run (the caller races it); the row is closed at the end.
    async fn ask_user(&mut self, question: &str, options: &[tools::Choice], multi_select: bool) -> Result<String, String> {
        if !matches!(self.kind, Kind::Chat) {
            return Ok(tools::ASK_NOWHERE.into());
        }
        let request = crate::approvals::ask(
            self.pool(),
            question,
            options,
            multi_select,
            self.conversation.as_deref(),
            &self.task_id,
        )
        .await
        .map_err(|e| e.to_string())?;
        self.events.emit("question_request", &request.event);
        tracing::info!("ask_user: waiting on {}", request.id);
        let since = std::time::Instant::now();
        let outcome = crate::approvals::wait(self.pool(), &request.id, crate::approvals::gate_timeout()).await;
        // The person's time, not the run's.
        self.budget.waited(since.elapsed());
        let outcome = outcome.map_err(|e| e.to_string())?;
        if matches!(outcome, crate::approvals::Outcome::TimedOut) {
            self.events.emit("question_resolved", &crate::approvals::answered_event(&request.id, ""));
        }
        Ok(crate::approvals::answer_message(&outcome))
    }


    async fn model_step(&mut self, thread: &mut Thread, bound: &[llm::Tool], mcp: &crate::mcp::Snapshot) -> Result<Message, Stop> {
        // Mid-run messages are a conversation's; nothing queues behind other runs.
        // A closing reply takes none in: they start the next turn.
        let mut queued = if self.kind.conversational() && self.closing.is_none() {
            self.drain_queued().await.map_err(Stop::Failed)?
        } else {
            vec![]
        };
        let mut history = thread.messages.clone();
        history.extend(queued.iter().cloned());
        let query = latest_user_text(&history);
        let message_id = history.iter().rev().find(|m| asked(m)).and_then(|m| m.id.clone());

        let context = if matches!(self.kind, Kind::Subagent) {
            // A sub-agent is told what it needs in its task, and retrieves
            // nothing: its prompt, its project's instructions — the parent
            // works under them and can't be relied on to repeat them — and
            // the date.
            prompt::for_subagent(self.pool(), workers::subagent_prompt(), self.project_id.as_deref()).await
        } else {
            let retrieved = match &self.retrieved {
                Some((id, parts)) if *id == message_id => Ok(parts.clone()),
                _ => prompt::retrieved(self.pool(), &self.agent.http, &retrieval_query(&history), &self.thread_id, mcp).await,
            };
            match retrieved {
                Ok(parts) => {
                    self.retrieved = Some((message_id, parts.clone()));
                    prompt::build(self.pool(), &query, self.project_id.as_deref(), &thread.todos, &parts).await
                }
                Err(e) => Err(e),
            }
        };
        let mut context = match context {
            Ok(c) => c,
            Err(prompt::Unbuilt(why)) => {
                // Delivered already: they go into the thread, not lost.
                thread.apply(self.pool(), queued).await.map_err(Stop::Failed)?;
                return Err(Stop::Failed(format!("the prompt couldn't be built: {why}")));
            }
        };
        // Where the run stands against its limits, last in the volatile tail.
        if let Some(note) = self.closing.as_deref().or_else(|| self.low().then_some(LOW_NOTE)) {
            if !context.volatile.is_empty() {
                context.volatile.push_str("\n\n");
            }
            context.volatile.push_str(note);
        }

        let provider = self.model.split_once(':').map_or("", |(p, _)| p);
        let layout = Layout {
            system: &context.system,
            segments: &context.segments,
            volatile: &context.volatile,
            cache: honors_cache_control(&self.model),
            provider,
            append_only: llm::preserves_thinking(&self.model),
        };
        // An append-only history keeps each turn context where it was sent:
        // stored on the newest message — a thread message now, a queued one
        // with the reply.
        if layout.append_only
            && let Some(at) = shape::carry_turn_context(&mut history, shape::turn_context(&layout))
        {
            match at.checked_sub(thread.messages.len()) {
                Some(i) => queued[i] = history[at].clone(),
                None => thread.apply(self.pool(), vec![history[at].clone()]).await.map_err(Stop::Failed)?,
            }
        }
        let ends = Endpoints {
            compatible: crate::catalog::endpoints(self.pool()).await.unwrap_or_default(),
            ..Endpoints::from_env()
        };
        // The history counted from the last call's usage, less this estimate
        // of the rest of the request — except on Ollama, whose input count
        // leaves out a KV-cached prefix.
        let overhead = (provider != "ollama").then(|| {
            let chars = context.system.chars().count()
                + context.segments.iter().map(|s| s.content.chars().count()).sum::<usize>()
                + context.volatile.chars().count();
            summarize::schema_tokens(bound) + (chars / 4) as i64
        });
        let threshold = compact_threshold(self.pool(), &self.model).await;
        let summarizer = Summarizer { http: &self.agent.http, ends: &ends, model: &self.model, blobs: &thread.blobs };
        let compaction = tokio::select! {
            c = summarize::maybe_compact(&summarizer, &history, threshold, overhead) => c,
            () = self.stopped() => return Err(Stop::Cancelled),
        };
        if let Some((text, evicted)) = &compaction.episode {
            // Awaited, so it can't race the next turn's retrieval. Losing one
            // only loses detail the running summary still outlines.
            if let Err(e) = summarize::record_episode(self.pool(), &self.agent.http, &self.thread_id, text, evicted).await {
                tracing::warn!("episode recording failed: {e}");
            }
        }

        let mut seen = compaction.messages;
        // A command's images, kept for a model that read them, as lines for one that can't.
        if shape::has_tool_images(&seen) && !llm::sees_tool_images(&self.agent.http, &ends, &self.model).await {
            seen = shape::unseen_tool_images(seen);
        }
        let shaped = shape::repair_orphan_tool_calls(shape::strip_thinking_for(&self.model, seen));
        let prompt = shape::build(&layout, shaped);
        // Read each step, so a pick changed mid-run applies from the next call.
        let chosen: Option<String> = sqlx::query_scalar("SELECT effort FROM conversations WHERE id = ?")
            .bind(&self.thread_id)
            .fetch_optional(self.pool())
            .await
            .ok()
            .flatten()
            .flatten();
        let req = Request {
            model: &self.model,
            prompt: &prompt,
            tools: bound,
            blobs: &thread.blobs,
            effort: super::effort(self.pool(), &self.model, self.kind.name(), chosen.as_deref()).await,
            cache_key: Some(&self.thread_id),
        };

        let stopped = self.stopped();
        let continuing = std::mem::take(&mut self.continuing);
        let mut first = true;
        let events = &mut self.events;
        let text = &mut self.text;
        let mut on_delta = |d: Delta| match d {
            Delta::Text(t) => {
                // A call's text after an earlier call's ("Searching
                // Eventbrite…" → tools → "Found 12 events…") is set apart.
                if first && !t.is_empty() {
                    first = false;
                    // One going on from a reply cut off mid-text carries on its line.
                    let joint = match continuing {
                        true if text.is_empty() || text.ends_with(char::is_whitespace) || t.starts_with(char::is_whitespace) => "",
                        true => " ",
                        false => joint(text, t),
                    };
                    text.push_str(joint);
                    events.token(joint);
                }
                text.push_str(t);
                events.token(t);
            }
            Delta::Thinking(t) => events.thinking(t),
            Delta::ToolCall | Delta::Timings(_) => {}
        };
        let call = llm::complete(&self.agent.http, &ends, &req, &mut on_delta);
        let reply = tokio::select! {
            r = call => r,
            () = stopped => return Err(Stop::Cancelled),
        };
        let reply = reply.map_err(|e| Stop::Failed(e.message))?;

        let usage = reply.message.usage.clone().unwrap_or_default();
        self.count_call(usage.input, usage.output, reply.perf);

        let message = reply.message;
        // The compaction lands with the reply, as Python's step returns it.
        let (removed, mut update) = compaction.update.unwrap_or_default();
        update.extend(queued);
        update.push(message.clone());
        thread.update(self.pool(), &removed, update).await.map_err(Stop::Failed)?;
        // A closing reply is made on a run its budget has already stopped.
        if self.closing.is_none() && self.cancelled() {
            return Err(Stop::Cancelled);
        }
        self.events.step("model_request", model_step_data(&message)).await.map_err(Stop::Failed)?;
        Ok(message)
    }

    /// Resolves when the model call under way should be dropped: the run was
    /// stopped. A closing reply's run is stopped already — by its own budget
    /// — so it is dropped when a person stops it (the job says so), or when
    /// it has taken too long.
    fn stopped(&self) -> impl Future<Output = ()> + Send + 'static {
        let (run, pool, id, closing) = (self.run.clone(), self.pool().clone(), self.task_id.clone(), self.closing.is_some());
        async move {
            if !closing {
                return until_stopped(run).await;
            }
            let asked = async {
                while !super::queue::cancel_requested(&pool, &id).await.unwrap_or(false) {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
            };
            let _ = tokio::time::timeout(CLOSING_TIMEOUT, asked).await;
        }
    }

    /// A tool batch's hash, counted against the one before it: how many in
    /// a row have made these calls and got these results, once that is
    /// `REPEATS_NOTED` — a model going round in a circle.
    fn repeats(&mut self, batch: String) -> Option<u32> {
        if self.repeated.0 == batch {
            self.repeated.1 += 1;
        } else {
            self.repeated = (batch, 1);
        }
        (self.repeated.1 >= REPEATS_NOTED).then_some(self.repeated.1)
    }

    /// A tool that failed on the server's side: the model reads why, as it
    /// reads a tool's own error — until it has happened too often in a row.
    fn tool_failed(&mut self, name: &str, error: String) -> Result<Answered, Stop> {
        self.tool_failures += 1;
        tracing::warn!("run {}: {name} failed ({} in a row): {error}", self.task_id, self.tool_failures);
        if self.tool_failures >= MAX_TOOL_FAILURES {
            return Err(Stop::Failed(format!("{name} failed, the last of {MAX_TOOL_FAILURES} tool failures in a row: {error}")));
        }
        Ok((Content::Text(format!("Error: {name} failed: {error}")), "error", None))
    }

    /// A model call's usage and throughput — the turn's own, or a worker's,
    /// which the run's callbacks counted too in Python.
    fn count_call(&mut self, input: Option<i64>, output: Option<i64>, perf: crate::llm::perf::CallPerf) {
        if input.is_some() || output.is_some() {
            self.has_usage = true;
            self.input_tokens += input.unwrap_or(0);
            self.output_tokens += output.unwrap_or(0);
        }
        let mut emitted = self.budget.record_llm(input, output);
        // Only a conversation's run tracks throughput (`start_run_callbacks(with_perf=…)`).
        if self.kind.conversational() {
            emitted.push(("perf_update", self.perf.record(perf)));
        }
        emitted.extend(self.budget.check());
        for (event, data) in emitted {
            self.events.emit(event, &data);
        }
        self.sync_fields();
    }

    fn count_tool(&mut self) {
        self.budget.record_tool(1).into_iter().for_each(|(e, d)| self.events.emit(e, &d));
        self.sync_fields();
    }

    async fn tool_step(
        &mut self,
        thread: &mut Thread,
        calls: &[ToolCall],
        steps: Vec<Step>,
        policy: &Policy,
    ) -> Result<(), Stop> {
        // Every gate is answered, in call order, before anything runs.
        let mut ready = Vec::with_capacity(steps.len());
        for (call, step) in calls.iter().zip(steps) {
            ready.push(match step {
                Step::Gated(native) => self.gate(call, native, &policy.key_for(&call.name)).await?,
                other => other,
            });
        }
        // The calls that touch nothing the turn holds start now, all at
        // once; the rest run in order, each of these awaited in its place,
        // so results are written in call order as before.
        let mut beside: Vec<Option<Beside>> = ready.iter().map(|step| self.start_beside(step)).collect();
        let mut results = Vec::with_capacity(calls.len());
        let mut batch = sha2::Sha256::new();
        for (i, ((call, step), beside)) in calls.iter().zip(ready).zip(beside.iter_mut()).enumerate() {
            if self.cancelled() {
                return Err(Stop::Cancelled);
            }
            let (mut content, status, artifact) = match (step, beside.take()) {
                (_, Some(mut task)) => {
                    self.count_tool();
                    let run = self.run.clone();
                    let ran = tokio::select! {
                        r = &mut task.0 => r,
                        () = until_stopped(run) => return Err(Stop::Cancelled),
                    };
                    match ran {
                        Ok(Ok(answered)) => {
                            self.tool_failures = 0;
                            answered
                        }
                        Ok(Err(e)) => self.tool_failed(&call.name, e)?,
                        Err(e) => self.tool_failed(&call.name, e.to_string())?,
                    }
                }
                (step, None) => match step {
                    Step::Refused(error) | Step::Denied(error) => (Content::Text(error), "error", None),
                    Step::Gated(_) => unreachable!("gates are answered first"),
                    Step::Run(Native::RunAgents { tasks, wait }) => {
                        self.count_tool();
                        (Content::Text(self.run_agents(tasks, wait).await?), "success", None)
                    }
                    Step::Run(Native::CheckAgents { agent_ids, wait }) => {
                        self.count_tool();
                        (Content::Text(self.check_agents(agent_ids, wait).await?), "success", None)
                    }
                    Step::Run(Native::RunWorkflow { workflow_id, inputs_json }) => {
                        self.count_tool();
                        (Content::Text(self.run_workflow(&workflow_id, inputs_json.as_deref()).await?), "success", None)
                    }
                    Step::Run(native) => {
                        self.count_tool();
                        let run = self.run.clone();
                        let ran = tokio::select! {
                            r = self.run_native(thread, native) => r,
                            () = until_stopped(run) => return Err(Stop::Cancelled),
                        };
                        match ran {
                            Ok(answer) => {
                                self.tool_failures = 0;
                                (answer, "success", None)
                            }
                            Err(e) => self.tool_failed(&call.name, e)?,
                        }
                    }
                },
            };
            batch.update(pyjson::dumps(&json!([call.name, call.args, content])));
            if i + 1 == calls.len()
                && let Some(times) = self.repeats(hex::encode(std::mem::take(&mut batch).finalize()))
            {
                content = noted(content, &repeat_note(times));
            }
            let result = Message {
                name: Some(call.name.clone()),
                tool_call_id: call.id.clone(),
                status: Some(status.into()),
                artifact,
                ..Message::new(Role::Tool, content)
            };
            thread.apply(self.pool(), vec![result.clone()]).await.map_err(Stop::Failed)?;
            results.push(result);
        }
        if self.cancelled() {
            return Err(Stop::Cancelled);
        }
        self.events.step("tools", tools_step_data(&results)).await.map_err(Stop::Failed)?;
        Ok(())
    }

    /// A call that can run beside the rest of its batch, started: a bound
    /// MCP tool (each call opens its own session; no timeout, as Python's
    /// bound MCP tools had none) or `remember`. Anything else stays in
    /// `step` to run in order.
    fn start_beside(&self, step: &Step) -> Option<Beside> {
        let task = match step {
            Step::Run(Native::Mcp { server, tool, args }) => {
                let (mcp, server, tool, args) = (self.agent.mcp.clone(), server.clone(), tool.clone(), args.clone());
                tokio::spawn(async move {
                    let r = mcp.call(&server, &tool, &args, None).await?;
                    Ok((mcp_content(&r.blocks), if r.is_error { "error" } else { "success" }, r.artifact))
                })
            }
            Step::Run(Native::Remember { text, kind, topic }) => {
                let (pool, http, ephemeral) = (self.agent.pool.clone(), self.agent.http.clone(), self.ephemeral);
                let (conversation, text, kind, topic) = (self.thread_id.clone(), text.clone(), kind.clone(), topic.clone());
                tokio::spawn(async move {
                    let answer = remember(&pool, &http, ephemeral, &conversation, &text, &kind, topic.as_deref()).await;
                    Ok((Content::Text(answer), "success", None))
                })
            }
            _ => return None,
        };
        Some(Beside(task))
    }

    // ── sub-agents ──────────────────────────────────────────────────────────

    /// `run_agents`: each task to a sub-agent — a new one, or an earlier one
    /// named by its id — as a turn on the sub-agent's own conversation. With
    /// `wait`, their answers once all have finished; without, their ids, and
    /// each answer comes to this conversation as a message when it is ready.
    async fn run_agents(&mut self, tasks: Vec<tools::AgentTask>, wait: bool) -> Result<String, Stop> {
        // Only a chat in the web app can be told later: any other run ends
        // with its reply, and a bot follows only the turns its own messages
        // start, so a turn an answer started there would never be posted.
        let later = !wait && self.answerable().await;
        let model = workers::model_for(self.pool(), &self.model).await;
        let mut parts: Vec<Result<Tasked, String>> = Vec::with_capacity(tasks.len());
        for task in &tasks {
            let label = crate::pystr::prefix(&task.task, 80).to_string();
            match self.task_agent(task, &label, &model, later).await {
                Ok((agent_id, task_id)) => {
                    let tasked = Tasked { agent_id, task_id, label };
                    self.announce_agent(&tasked, "running");
                    parts.push(Ok(tasked));
                }
                Err(e) => parts.push(Err(format!("Task: {label}\nERROR: {e}"))),
            }
        }
        if later {
            let lines: Vec<String> = parts
                .into_iter()
                .map(|part| match part {
                    Ok(t) => format!("Agent {} started: {}", t.agent_id, t.label),
                    Err(e) => e,
                })
                .collect();
            return Ok(format!(
                "{}\n\nTheir answers will reach you as messages when they finish; check_agents shows where they stand.",
                lines.join("\n")
            ));
        }
        let turns: Vec<String> = parts.iter().flatten().map(|t| t.task_id.clone()).collect();
        self.await_agents(&turns).await?;
        let mut answers = Vec::with_capacity(parts.len());
        for part in parts {
            let t = match part {
                Ok(t) => t,
                Err(e) => {
                    answers.push(e);
                    continue;
                }
            };
            let (status, answer) = self.collect(&t.agent_id, &t.task_id).await.map_err(Stop::Failed)?;
            self.announce_agent(&t, &status);
            answers.push(format!("Agent {} — {status}: {}\n{answer}", t.agent_id, t.label));
        }
        Ok(answers.join("\n\n---\n\n"))
    }

    /// The run's subscribers are told a sub-agent changed (`SubagentEvent`).
    fn announce_agent(&mut self, t: &Tasked, status: &str) {
        self.events.emit("subagent", &json!({"agent_id": t.agent_id, "task_id": t.task_id, "status": status}));
    }

    /// One task on its way: the sub-agent's id and its turn's.
    /// An `Err` is the model's to read.
    async fn task_agent(
        &self,
        task: &tools::AgentTask,
        label: &str,
        model: &str,
        deliver: bool,
    ) -> Result<(String, String), String> {
        use crate::gql::start;
        let query = match &task.context {
            Some(context) => format!("Context: {context}\n\nTask: {}", task.task),
            None => task.task.clone(),
        };
        let from = start::FromAgent { deliver };
        let (pool, runs) = (self.pool(), &self.agent.runs);
        if let Some(id) = &task.agent_id {
            let model = self.owned(id).await?;
            if runs.in_flight_chat(id).is_some() {
                return Err(format!("agent {id} is still on its last task \u{2014} check_agents(wait=true) first"));
            }
            // Its stored model may have left the catalog since.
            let model = crate::catalog::resolve_model(pool, Some(&model)).await.map_err(|e| e.to_string())?;
            let turn = start::task_subagent(pool, runs, id, &query, &model, from).await.map_err(|e| e.message)?;
            return Ok((id.clone(), turn));
        }
        let spawn = start::Spawn {
            parent_id: self.conversation.as_deref(),
            spawned_by: &self.task_id,
            model,
            title: label,
            query: &query,
            project_id: self.project_id.as_deref(),
            ephemeral: self.ephemeral,
            from,
        };
        let (turn, id) = start::spawn_subagent(pool, runs, spawn).await.map_err(|e| e.message)?;
        Ok((id, turn))
    }

    /// A sub-agent of this run's — spawned by it, or by its conversation
    /// before: its model.
    async fn owned(&self, id: &str) -> Result<String, String> {
        let row: Option<(String, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT model, parent_id, spawned_by FROM conversations WHERE id = ? AND surface = 'subagent'",
        )
        .bind(id)
        .fetch_optional(self.pool())
        .await
        .map_err(|e| e.to_string())?;
        match row {
            Some((model, parent, spawned_by))
                if (parent.is_some() && parent == self.conversation) || spawned_by.as_deref() == Some(&self.task_id) =>
            {
                Ok(model)
            }
            _ => Err(format!("no sub-agent of yours has the id {id}")),
        }
    }

    /// Until every one of these sub-agent turns has ended. Meanwhile their
    /// answers are this run's to read, not messages for its conversation. A
    /// stop stops the wait (and, as the run ends, the sub-agents).
    async fn await_agents(&mut self, turns: &[String]) -> Result<(), Stop> {
        let agent = self.agent;
        let _waiting = agent.wait_on(turns);
        let all = futures_util::future::join_all(turns.iter().map(|turn| until_answered(agent, turn)));
        let since = std::time::Instant::now();
        let ended = tokio::select! {
            biased;
            () = until_stopped(self.run.clone()) => Err(Stop::Cancelled),
            _ = all => Ok(()),
        };
        // Their time is on their own budgets, not this run's.
        self.budget.waited(since.elapsed());
        ended
    }

    /// A sub-agent turn's end and answer, read here: its usage counts
    /// against this run once, and the message that brought the answer, if it
    /// is still waiting to be read, is read.
    async fn collect(&mut self, agent_id: &str, turn: &str) -> Result<(String, String), String> {
        let row: Option<(String, String, Option<i64>, Option<i64>)> =
            sqlx::query_as("SELECT status, content, input_tokens, output_tokens FROM messages WHERE id = ?")
                .bind(turn)
                .fetch_optional(self.pool())
                .await
                .map_err(|e| e.to_string())?;
        let Some((status, said, input, output)) = row else {
            return Ok(("error".into(), "the sub-agent's turn is gone".into()));
        };
        let answer = if status == "done" { last_reply(self.pool(), agent_id).await.unwrap_or(said) } else { said };
        if status != "running" && self.collected.insert(turn.to_string()) && (input.is_some() || output.is_some()) {
            self.has_usage = true;
            self.input_tokens += input.unwrap_or(0);
            self.output_tokens += output.unwrap_or(0);
            let mut emitted = self.budget.record_llm(input, output);
            emitted.extend(self.budget.check());
            for (event, data) in emitted {
                self.events.emit(event, &data);
            }
            self.sync_fields();
        }
        if let Some(conversation) = &self.conversation {
            let read: Vec<String> = sqlx::query_scalar(
                "UPDATE messages SET status = 'delivered' WHERE conversation_id = ? AND status = 'queued' AND source = ? \
                 RETURNING id",
            )
            .bind(conversation)
            .bind(crate::gql::start::from_subagent(agent_id))
            .fetch_all(self.pool())
            .await
            .map_err(|e| e.to_string())?;
            if !read.is_empty() {
                self.events.emit("queued_consumed", &json!({"message_ids": read}));
            }
        }
        Ok((status, answer))
    }

    /// `check_agents`: where each sub-agent's latest turn stands, with its
    /// answer if it has ended — after waiting for the running ones, with `wait`.
    async fn check_agents(&mut self, agent_ids: Vec<String>, wait: bool) -> Result<String, Stop> {
        let mut found: Vec<Result<(String, Option<String>), String>> = Vec::with_capacity(agent_ids.len());
        for id in agent_ids {
            if let Err(e) = self.owned(&id).await {
                found.push(Err(e));
                continue;
            }
            let turn: Option<String> = sqlx::query_scalar(
                "SELECT id FROM messages WHERE conversation_id = ? AND role = 'assistant' ORDER BY created_at DESC, rowid DESC LIMIT 1",
            )
            .bind(&id)
            .fetch_optional(self.pool())
            .await
            .map_err(|e| Stop::Failed(e.to_string()))?;
            found.push(Ok((id, turn)));
        }
        if wait {
            let turns: Vec<String> = found.iter().flatten().filter_map(|(_, turn)| turn.clone()).collect();
            self.await_agents(&turns).await?;
        }
        let mut lines = Vec::with_capacity(found.len());
        for each in found {
            lines.push(match each {
                Err(e) => e,
                Ok((id, None)) => format!("Agent {id} — has no turn yet"),
                Ok((id, Some(turn))) => match self.collect(&id, &turn).await.map_err(Stop::Failed)? {
                    (status, _) if status == "running" => format!("Agent {id} — running"),
                    (status, answer) => format!("Agent {id} — {status}\n{answer}"),
                },
            });
        }
        Ok(lines.join("\n\n---\n\n"))
    }

    /// A turn claimed again after a restart, whose last reply called
    /// `run_agents` and never got the answer: the sub-agents it had started
    /// went on (their turns are jobs of their own), so the call is answered
    /// with what they said rather than made again, which would start them
    /// all twice. A call that had started none is left for the model to
    /// repeat (`shape::repair_orphan_tool_calls`).
    async fn resume_agents(&mut self, thread: &mut Thread) -> Result<(), Stop> {
        let Some(at) = thread.messages.iter().rposition(|m| m.role == Role::Assistant) else { return Ok(()) };
        let (reply, after) = (&thread.messages[at], &thread.messages[at + 1..]);
        // A new turn's prompt comes after the last reply; a resumed one's
        // reply has only its tools' results after it.
        if after.iter().any(|m| m.role != Role::Tool) {
            return Ok(());
        }
        let open = reply
            .tool_calls
            .iter()
            .find(|call| call.name == "run_agents" && !after.iter().any(|m| m.tool_call_id == call.id));
        let (Some(call), Some(reply_id)) = (open.cloned(), reply.id.clone()) else { return Ok(()) };
        let since: Option<String> =
            sqlx::query_scalar("SELECT created_at FROM thread_messages WHERE thread_id = ? AND message_id = ?")
                .bind(&self.thread_id)
                .bind(&reply_id)
                .fetch_optional(self.pool())
                .await
                .map_err(|e| Stop::Failed(e.to_string()))?;
        let Some(since) = since else { return Ok(()) };
        let started: Vec<(String, String, Option<String>)> = sqlx::query_as(
            "SELECT j.id, c.id, c.title FROM jobs j JOIN conversations c ON c.id = j.thread_id \
             WHERE j.kind = 'subagent' AND json_extract(j.payload, '$.by') = 'agent' AND j.created_at >= ? \
             AND (c.spawned_by = ? OR (? IS NOT NULL AND c.parent_id = ?)) ORDER BY j.created_at, j.rowid",
        )
        .bind(&since)
        .bind(&self.task_id)
        .bind(&self.conversation)
        .bind(&self.conversation)
        .fetch_all(self.pool())
        .await
        .map_err(|e| Stop::Failed(e.to_string()))?;
        if started.is_empty() {
            return Ok(());
        }
        tracing::info!("run {}: waiting again on {} sub-agent turn(s) from before a restart", self.task_id, started.len());
        let turns: Vec<String> = started.iter().map(|(turn, ..)| turn.clone()).collect();
        self.await_agents(&turns).await?;
        let mut answers = vec![
            "(The server restarted while this call was waiting. These are the sub-agents it had started; a task not \
             listed here was never started.)"
                .to_string(),
        ];
        for (turn, agent_id, title) in started {
            let (status, answer) = self.collect(&agent_id, &turn).await.map_err(Stop::Failed)?;
            answers.push(format!("Agent {agent_id} — {status}: {}\n{answer}", title.unwrap_or_default()));
        }
        let result = Message {
            name: Some(call.name.clone()),
            tool_call_id: call.id.clone(),
            status: Some("success".into()),
            ..Message::new(Role::Tool, Content::Text(answers.join("\n\n---\n\n")))
        };
        thread.apply(self.pool(), vec![result]).await.map_err(Stop::Failed)
    }

    /// The sub-agents of a run that has no conversation, deleted as it ends
    /// (`discard_agents` in `run`): their conversations, threads and files.
    async fn discard_agents(&self) {
        let discarded = async {
            let ids: Vec<String> = sqlx::query_scalar(
                "SELECT id FROM conversations WHERE surface = 'subagent' AND parent_id IS NULL AND spawned_by = ?",
            )
            .bind(&self.task_id)
            .fetch_all(self.pool())
            .await?;
            for id in ids {
                let mut tx = crate::db::write_tx(self.pool()).await?;
                let teardown = crate::gql::conversation::delete_conversation(&mut tx, &id, &self.agent.artifacts_dir).await?;
                tx.commit().await?;
                if let Some(teardown) = teardown {
                    teardown.finish().await;
                }
            }
            Ok::<_, sqlx::Error>(())
        };
        if let Err(e) = discarded.await {
            tracing::warn!("deleting run {}'s sub-agents: {e}", self.task_id);
        }
    }

    /// Stop the sub-agent turns this run's agent started that are still
    /// queued or running — not one the user is talking to themself.
    async fn cancel_agents(&self) {
        let turns: sqlx::Result<Vec<String>> = sqlx::query_scalar(
            "SELECT j.id FROM jobs j JOIN conversations c ON c.id = j.thread_id \
             WHERE j.kind = 'subagent' AND j.status IN ('pending', 'running') AND json_extract(j.payload, '$.by') = 'agent' \
             AND (c.spawned_by = ? OR (? IS NOT NULL AND c.parent_id = ?))",
        )
        .bind(&self.task_id)
        .bind(&self.conversation)
        .bind(&self.conversation)
        .fetch_all(self.pool())
        .await;
        let turns = match turns {
            Ok(turns) => turns,
            Err(e) => return tracing::warn!("stopping run {}'s sub-agents: {e}", self.task_id),
        };
        for turn in turns {
            let asked = sqlx::query("UPDATE jobs SET cancel_requested = 1, updated_at = ? WHERE id = ? AND status IN ('pending', 'running')")
                .bind(now_stored())
                .bind(&turn)
                .execute(self.pool())
                .await;
            if let Err(e) = asked {
                tracing::warn!("stopping sub-agent turn {turn}: {e}");
            }
            if let Some(run) = self.agent.runs.get(&turn) {
                run.update(|st| st.fields.cancelled = true);
            }
        }
    }

    /// A sub-agent's answer to its parent's conversation, when its parent
    /// asked not to wait for it — unless something is waiting after all.
    async fn deliver(&self, status: &str, answer: &str) {
        let (Kind::Subagent, Some(parent)) = (&self.kind, &self.parent) else { return };
        if !self.deliver || self.agent.waited(&self.task_id) {
            return;
        }
        let reply = if status == "done" { last_reply(self.pool(), &self.thread_id).await } else { None };
        let answer = reply.as_deref().unwrap_or(answer);
        let text = format!("[Sub-agent {} finished: {status}]\n{answer}", self.thread_id);
        let changed = json!({"agent_id": self.thread_id, "task_id": self.task_id, "status": status});
        crate::gql::start::deliver_to_parent(self.pool(), &self.agent.runs, parent, &self.thread_id, &text, &changed).await;
    }

    /// `run_workflow`: the workflow runs inside the call, shown on the run as
    /// a worker starting and finishing; a stop drops it.
    async fn run_workflow(&mut self, workflow_id: &str, inputs_json: Option<&str>) -> Result<String, Stop> {
        let call = match super::workflow::Call::prepare(self.pool(), 0, workflow_id, inputs_json).await {
            Ok(call) => call,
            Err(answer) => return Ok(answer),
        };
        self.events.worker("worker_start", &call.start()).await.map_err(Stop::Failed)?;
        let run = self.run.clone();
        let ran = tokio::select! {
            r = call.run(self.agent, 1) => r,
            () = until_stopped(run) => return Err(Stop::Cancelled),
        };
        self.events.worker("worker_done", &call.done(&ran)).await.map_err(Stop::Failed)?;
        Ok(call.answer(ran))
    }

    /// `make_tool_gate`'s wait for one call: the request recorded (and shown
    /// in a chat), then the row polled until a human answers or it times
    /// out. A stop while waiting stops the run.
    async fn gate(&mut self, call: &ToolCall, native: Native, key: &str) -> Result<Step, Stop> {
        // `live_task_id(conversation_id)`: only a chat's or a sub-agent's run
        // is its conversation's, so only its request names its run and is shown.
        // A sub-agent whose parent's run is up asks there: that is the chat
        // someone is watching.
        let parent_run = match (&self.kind, &self.parent) {
            (Kind::Subagent, Some(parent)) => self.agent.runs.in_flight_chat(parent),
            _ => None,
        };
        let (conversation, task_id) = match &parent_run {
            Some(run) => (self.parent.clone(), Some(run.id.clone())),
            None => (self.conversation.clone(), self.kind.conversational().then(|| self.task_id.clone())),
        };
        let request =
            crate::approvals::create(self.pool(), key, &call.name, &call.args, conversation.as_deref(), task_id.as_deref())
                .await
                .map_err(|e| Stop::Failed(e.to_string()))?;
        match &parent_run {
            Some(run) => run.emit_local("approval_request", &request.event),
            None if task_id.is_some() => self.events.emit("approval_request", &request.event),
            None => {}
        }
        tracing::info!("tool gate: waiting on approval {} for {}", request.id, call.name);
        let run = self.run.clone();
        let since = std::time::Instant::now();
        let outcome = tokio::select! {
            o = crate::approvals::wait(self.pool(), &request.id, crate::approvals::gate_timeout()) => o,
            () = until_stopped(run) => return Err(Stop::Cancelled),
        };
        // The person's time, not the run's.
        self.budget.waited(since.elapsed());
        let (approved, answer) = match outcome.map_err(|e| Stop::Failed(e.to_string()))? {
            crate::approvals::Outcome::Answered { approved, answer } => (approved, answer),
            crate::approvals::Outcome::TimedOut => {
                let resolved = crate::approvals::resolved_event(&call.name, false, "timed out");
                match &parent_run {
                    Some(run) => run.emit_local("approval_resolved", &resolved),
                    None if task_id.is_some() => self.events.emit("approval_resolved", &resolved),
                    None => {}
                }
                (false, "timed out".to_string())
            }
        };
        tracing::info!("tool gate: {} {} ({})", call.name, if approved { "approved" } else { "denied" }, request.id);
        Ok(if approved { Step::Run(native) } else { Step::Denied(crate::approvals::denial_message(&call.name, &answer)) })
    }

    /// One of the edge's tools; an `Err` is a failure of the server's, which
    /// the model is told of (`tool_failed`).
    async fn run_native(&mut self, thread: &mut Thread, native: Native) -> Result<Content, String> {
        match native {
            Native::Run { command, timeout } => self.run_command(thread, &command, timeout).await,
            other => self.run_text_tool(thread, other).await.map(Content::Text),
        }
    }

    /// Where this turn's `run` commands work: its conversation's workspace
    /// — a sub-agent's, its top-level conversation's.
    async fn workspace(&mut self) -> std::path::PathBuf {
        if let Some(workspace) = &self.workspace {
            return workspace.clone();
        }
        let owner = self.conversation.clone().unwrap_or_else(|| self.thread_id.clone());
        let workspace = self.agent.shell.workspace(&owner).await;
        self.workspace = Some(workspace.clone());
        workspace
    }

    /// `run`: what the command put out. The images it wrote under
    /// `$JARVIS_OUT` ride after the text as image parts, their bytes
    /// `transcript_blobs` rows, when the model reads images in a tool result
    /// and the call has room for them (`image_room`); otherwise each is a
    /// line of the text.
    async fn run_command(&mut self, thread: &mut Thread, command: &str, timeout: std::time::Duration) -> Result<Content, String> {
        let workspace = self.workspace().await;
        let cmd = crate::shell::Command {
            command,
            timeout,
            workspace: &workspace,
            conversation_id: self.conversation.as_deref(),
            project_id: self.project_id.as_deref(),
        };
        let output = self.agent.shell.run(&cmd).await?;
        if !output.has_images() || !llm::sees_tool_images(&self.agent.http, &Endpoints::from_env(), &self.model).await {
            return Ok(Content::Text(output.text()));
        }
        let (text, images) = output.seen(image_room(&self.model, &thread.messages, &thread.blobs));
        if images.is_empty() {
            return Ok(Content::Text(text));
        }
        let mut parts = vec![Part::Typed(Typed::Text { text, signature: None, extras: Default::default() })];
        for image in images {
            let blob = super::thread::store_blob(self.pool(), &mut thread.blobs, &image.mime_type, &image.data).await?;
            parts.push(Part::Typed(Typed::Image(Media {
                mime_type: Some(image.mime_type),
                blob: Some(blob),
                data: None,
                url: None,
                extras: Default::default(),
            })));
        }
        Ok(Content::Parts(parts))
    }

    /// The edge's tools whose answer is text.
    async fn run_text_tool(&mut self, thread: &mut Thread, native: Native) -> Result<String, String> {
        match native {
            Native::WriteTodos { todos } => {
                let items: Vec<Value> = todos.iter().map(|t| json!({"text": t, "status": "pending"})).collect();
                self.events.emit("todos_updated", &json!({"todos": items, "source": "main"}));
                let merged = tools::reduce_todos(&thread.todos, &items);
                thread.set_todos(self.pool(), merged).await?;
                Ok(tools::todos_written(items.len()))
            }
            Native::WriteArtifact { title, content, file_path, artifact_id } => {
                let cwd = self.workspace().await;
                let scope = super::artifacts::Scope {
                    pool: self.pool(),
                    dir: &self.agent.artifacts_dir,
                    cwd: &cwd,
                    conversation_id: self.conversation.as_deref(),
                    // `message_id == task_id`: the chat reply the card sits under.
                    message_id: self.kind.conversational().then_some(self.task_id.as_str()),
                };
                let written = super::artifacts::write(
                    &scope,
                    &title,
                    content.as_deref(),
                    file_path.as_deref(),
                    artifact_id.as_deref(),
                )
                .await?;
                if let Some(event) = written.event {
                    self.events.emit("artifact", &event);
                }
                Ok(written.answer)
            }
            Native::CompleteTask { summary, metadata } => match &self.kind {
                Kind::Board(spec) => board::complete(self.pool(), spec, &summary, metadata.as_deref()).await,
                _ => Ok("Error: complete_task is only available while executing a board task.".into()),
            },
            Native::BlockTask { reason, needs_input } => match &self.kind {
                Kind::Board(spec) => board::block(self.pool(), spec, &reason, needs_input).await,
                _ => Ok("Error: block_task is only available while executing a board task.".into()),
            },
            Native::SetTodoStatus { index, status } => match tools::set_status(&thread.todos, index, &status) {
                Ok((todos, answer)) => {
                    self.events.emit("todos_updated", &json!({"todos": todos, "source": "main"}));
                    let merged = tools::reduce_todos(&thread.todos, &todos);
                    thread.set_todos(self.pool(), merged).await?;
                    Ok(answer)
                }
                Err(answer) => Ok(answer),
            },
            Native::AskUser { question, options, multi_select } => self.ask_user(&question, &options, multi_select).await,
            Native::ReadFile { filepath } => super::files::read_file(&self.workspace().await, &filepath),
            Native::WriteFile { filepath, content } => super::files::write_file(&self.workspace().await, &filepath, &content),
            Native::ListFiles { directory } => super::files::list_files(&self.workspace().await, &directory),
            Native::ReadArtifact { artifact_id, version } => {
                let cwd = crate::config::app_dir();
                super::artifacts::read(self.pool(), &self.agent.artifacts_dir, &cwd, &artifact_id, version).await
            }
            Native::ListArtifacts { all_conversations } => {
                super::artifacts::list(self.pool(), self.conversation.as_deref(), all_conversations).await
            }
            Native::Run { .. } => unreachable!("runs in run_native"),
            Native::Mcp { .. }
            | Native::Remember { .. }
            | Native::RunAgents { .. }
            | Native::CheckAgents { .. }
            | Native::RunWorkflow { .. } => {
                unreachable!("runs in tool_step")
            }
            Native::SpawnWorkers { .. } => unreachable!("a workflow agent node's tool, never bound here"),
        }
    }

    /// The mid-run queue: messages the user sent while this run was going,
    /// delivered before the next model call (`_drain_queued_input`).
    async fn drain_queued(&mut self) -> Result<Vec<Message>, String> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT id, content FROM messages WHERE conversation_id = ? AND role = 'user' AND status = 'queued' \
             ORDER BY created_at ASC",
        )
        .bind(&self.thread_id)
        .fetch_all(self.pool())
        .await
        .map_err(|e| e.to_string())?;
        if rows.is_empty() {
            return Ok(vec![]);
        }
        for (id, _) in &rows {
            if let Err(e) = sqlx::query("UPDATE messages SET status = 'delivered' WHERE id = ?").bind(id).execute(self.pool()).await {
                // The message is going to the model regardless; left queued,
                // the next run would deliver it again — recoverable.
                tracing::warn!("queued message status flip failed: {e}");
            }
        }
        let ids: Vec<&str> = rows.iter().map(|(id, _)| id.as_str()).collect();
        self.events.emit("queued_consumed", &json!({"message_ids": ids}));
        tracing::info!("delivered {} queued message(s) to run {}", rows.len(), self.task_id);
        Ok(rows
            .into_iter()
            .map(|(id, text)| Message { id: Some(id), ..Message::new(Role::User, Content::Text(text)) })
            .collect())
    }

    fn sync_fields(&self) {
        let b = &self.budget;
        let (input, output, llm_calls, tool_calls) = (b.input_tokens, b.output_tokens, b.llm_calls, b.tool_calls);
        let exceeded = b.exceeded().map(str::to_string);
        self.run.update(|st| {
            let f = &mut st.fields;
            f.input_tokens = input;
            f.output_tokens = output;
            f.total_tokens = input + output;
            f.llm_calls = llm_calls;
            f.tool_calls = tool_calls;
            if let Some(reason) = exceeded {
                f.budget_exceeded = true;
                f.budget_reason = Some(reason);
                f.cancelled = true;
            }
        });
    }

    // ── context ─────────────────────────────────────────────────────────────

    /// `_resolve_conv_scope`: the project and incognito flag, read at the start.
    /// And a sub-agent's parent conversation.
    async fn scope(&self) -> (Option<String>, bool, Option<String>) {
        let row: Option<(Option<String>, Option<bool>, Option<String>)> =
            sqlx::query_as("SELECT project_id, ephemeral, parent_id FROM conversations WHERE id = ?")
                .bind(&self.thread_id)
                .fetch_optional(self.pool())
                .await
                .ok()
                .flatten();
        row.map_or((None, false, None), |(p, e, parent)| (p, e.unwrap_or(false), parent))
    }

    // ── the end ─────────────────────────────────────────────────────────────

    async fn finish_done(mut self) -> Outcome {
        self.events.flush();
        let message = self.text.clone();
        if self.budget.exceeded().is_some() {
            return self.finish_stopped().await;
        }
        self.finalize(&message, "done").await;
        self.events.emit("done", &json!({"message": message, "conversation_id": self.thread_id}));
        crate::gql::start::redispatch_queued(self.pool(), &self.agent.runs, &self.thread_id, &self.model).await;
        self.finished("done");
        Outcome::Finished
    }

    async fn finish_stopped(mut self) -> Outcome {
        self.events.flush();
        let mut message = self.text.clone();
        if let Some(reason) = self.budget.exceeded().map(str::to_string) {
            message = if message.trim().is_empty() {
                format!("Stopped: budget exceeded ({reason})")
            } else {
                format!("{message}\n\n[Stopped: budget exceeded ({reason})]")
            };
            self.finalize(&message, "stopped").await;
            self.events.emit(
                "budget_exceeded",
                &json!({"reason": reason, "message": message, "conversation_id": self.thread_id}),
            );
        } else {
            self.finalize(&message, "stopped").await;
        }
        self.events.emit("stopped", &json!({"message": message, "conversation_id": self.thread_id}));
        self.finished("stopped");
        Outcome::Finished
    }

    async fn finish_failed(mut self, error: String) -> Outcome {
        self.events.flush();
        tracing::warn!("agent: run {} failed: {error}", self.task_id);
        let message =
            if self.text.is_empty() { format!("The run failed before completing: {error}") } else { self.text.clone() };
        self.events.emit("error", &json!({"error": error}));
        self.finalize(&message, "error").await;
        self.finished("error");
        Outcome::Finished
    }

    /// `_run_automation_inner` after the agent: the run's row, its reply in a
    /// stateful conversation, notifications, and the closing event. A failed
    /// run records the error; a
    /// spent budget is an error too; a stop keeps what was said; a monitor
    /// that saw nothing new finishes `no_change`, silently.
    async fn finish_automation(mut self, result: Result<(), Stop>) -> Outcome {
        self.events.flush();
        let Kind::Automation(spec) = &self.kind else { unreachable!("an automation's turn") };
        let output = self.text.clone();
        let end = match result {
            Err(Stop::Failed(e)) => automation::End::Failed(e),
            _ => match self.budget.exceeded() {
                Some(reason) => automation::End::Budget { output, reason: reason.to_string() },
                None if self.cancelled() => automation::End::Stopped(Some(output)),
                None => automation::End::Done(output),
            },
        };
        if let automation::End::Failed(e) = &end {
            tracing::warn!("agent: run {} failed: {e}", self.task_id);
        }
        let status = automation::finish(&self.agent.pool, &self.run, spec, end).await;
        self.finished(status);
        Outcome::Finished
    }

    /// `_run_board_task_inner` after the agent, then the dispatch pass a
    /// finished task may unblock children for.
    async fn finish_board(mut self, result: Result<(), Stop>) -> Outcome {
        self.events.flush();
        let Kind::Board(spec) = &self.kind else { unreachable!("a board task's turn") };
        let output = self.text.clone();
        let end = match result {
            Err(Stop::Failed(e)) => automation::End::Failed(e),
            _ => match self.budget.exceeded() {
                Some(reason) => automation::End::Budget { output, reason: reason.to_string() },
                None if self.cancelled() => automation::End::Stopped(Some(output)),
                None => automation::End::Done(output),
            },
        };
        if let automation::End::Failed(e) = &end {
            tracing::warn!("agent: run {} failed: {e}", self.task_id);
        }
        let (status, done) = board::finish(&self.agent.pool, &self.run, spec, end).await;
        self.finished(&status);
        if done {
            self.agent.dispatch();
        }
        Outcome::Finished
    }

    /// `_finalize_message`: the assistant row's content, status and usage,
    /// and any approval still open on the run closed as unanswerable.
    async fn finalize(&self, content: &str, status: &str) {
        let elapsed_ms = (chrono::Utc::now() - self.started).num_microseconds().unwrap_or(0) as f64 / 1000.0;
        let duration_ms = (elapsed_ms * 10.0).round() / 10.0;
        let perf = self.perf.message_perf().unwrap_or(Value::Null);
        let (input, output) = if self.has_usage { (Some(self.input_tokens), Some(self.output_tokens)) } else { (None, None) };
        let now = now_stored();
        // Before the row says the turn ended: a waiter leaves once it does.
        let waited = self.agent.waited(&self.task_id);
        let written = async {
            let mut tx = crate::db::write_tx(self.pool()).await?;
            sqlx::query(
                "UPDATE messages SET content = ?, status = ?, input_tokens = ?, output_tokens = ?, duration_ms = ?, \
                 ttft_ms = COALESCE(?, ttft_ms), llm_ms = COALESCE(?, llm_ms), prefill_tps = COALESCE(?, prefill_tps), \
                 eval_tps = COALESCE(?, eval_tps) WHERE id = ?",
            )
            .bind(content)
            .bind(status)
            .bind(input)
            .bind(output)
            .bind(duration_ms)
            .bind(perf["ttft_ms"].as_f64())
            .bind(perf["llm_ms"].as_f64())
            .bind(perf["prefill_tps"].as_f64())
            .bind(perf["eval_tps"].as_f64())
            .bind(&self.task_id)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE approvals SET status = 'expired', resolved_at = ?, result = ?, updated_at = ? \
                 WHERE status = 'pending' AND task_id = ?",
            )
            .bind(&now)
            .bind(format!("The run finished ({status}) before this was answered."))
            .bind(&now)
            .bind(&self.task_id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await
        };
        if let Err(e) = written.await {
            tracing::error!("agent: finalizing run {}: {e}", self.task_id);
        }
        if !waited {
            self.deliver(status, content).await;
        }
    }

    /// `finish_task_state`: done in the mirror; it leaves a little later.
    fn finished(&self, status: &str) {
        tracing::info!(
            "task complete: kind={} task={} parent={} status={status} duration_ms={}",
            self.kind.name(),
            self.task_id,
            self.thread_id,
            (chrono::Utc::now() - self.started).num_milliseconds()
        );
        self.run.update(|st| st.fields.done = true);
        self.agent.runs.retire(&self.task_id);
    }
}

// ── helpers ─────────────────────────────────────────────────────────────────

/// A call running beside its batch (`Turn::start_beside`): what it answers
/// the model with, or why it failed. Dropped — the run stopped or
/// failed — it is aborted.
struct Beside(tokio::task::JoinHandle<Result<Answered, String>>);

/// A tool's answer: its content, `success` or `error`, and its artifact.
type Answered = (Content, &'static str, Option<Value>);

impl Drop for Beside {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// What a result says after itself when its batch has been made `times` in
/// a row with nothing changing.
fn repeat_note(times: u32) -> String {
    format!(
        "[Note from the application: this is the same call with the same result, {times} times in a row. Making it \
         again will not change anything. Try something different — or, if you are waiting on something, wait longer \
         between checks — or say what is in your way and stop.]"
    )
}

/// `content` with `note` after it.
fn noted(content: Content, note: &str) -> Content {
    match content {
        Content::Text(text) => Content::Text(format!("{text}\n\n{note}")),
        Content::Parts(mut parts) => {
            parts.push(Part::Typed(Typed::Text { text: note.into(), signature: None, extras: Default::default() }));
            Content::Parts(parts)
        }
    }
}

/// `remember`: a durable fact, replacing a restatement of it. Its answer
/// is the model's, failures included. A topic not in `TOPICS` is left for
/// the topics sweep.
async fn remember(
    pool: &SqlitePool,
    http: &reqwest::Client,
    ephemeral: bool,
    conversation_id: &str,
    text: &str,
    kind: &str,
    topic: Option<&str>,
) -> String {
    if text.trim().is_empty() {
        return "Nothing to remember (empty text).".into();
    }
    if ephemeral {
        return "Skipped: this is an incognito chat, nothing is saved to long-term memory.".into();
    }
    let kind = if kind == "core" || kind == "fact" { kind } else { "fact" };
    let origin = super::retrieve::Origin { source: "remember", conversation_id: Some(conversation_id) };
    let topic = topic.and_then(super::retrieve::topic_of);
    match super::retrieve::upsert_memory(pool, http, text, kind, topic, origin).await {
        Ok(_) => format!("Remembered ({kind})."),
        Err(e) => {
            tracing::warn!("remember failed: {e}");
            format!("Could not save memory: {e}")
        }
    }
}

/// What a sub-agent answered with: its thread's last reply, without what it
/// said on the way there (its Message row has all of it, for its page).
async fn last_reply(pool: &SqlitePool, thread_id: &str) -> Option<String> {
    let thread = Thread::load(pool, thread_id).await.ok()?;
    let reply = thread.messages.iter().rev().find(|m| m.role == Role::Assistant)?;
    Some(workers::answer(reply)).filter(|text| !text.trim().is_empty())
}

/// Resolves once the sub-agent turn `turn` has ended: its run is done, and
/// its Message row says how. A turn whose run this process doesn't have (it
/// restarted since) is followed by its row alone.
async fn until_answered(agent: &Agent, turn: &str) {
    loop {
        let status: Option<String> = sqlx::query_scalar("SELECT status FROM messages WHERE id = ?")
            .bind(turn)
            .fetch_optional(&agent.pool)
            .await
            .ok()
            .flatten();
        if status.as_deref() != Some("running") {
            return;
        }
        match agent.runs.get(turn).filter(|run| !run.fields().done) {
            Some(run) => {
                let mut watch = run.subscribe();
                while !run.fields().done && watch.changed().await.is_ok() {}
            }
            None => tokio::time::sleep(std::time::Duration::from_millis(500)).await,
        }
    }
}

/// Resolves once the run is stopped — by a human, or by its budget.
pub(super) async fn until_stopped(run: Arc<Run>) {
    let mut watch = run.subscribe();
    while !run.fields().cancelled {
        if watch.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// A stored timestamp (`YYYY-MM-DD HH:MM:SS[.ffffff]`, UTC) — now if odd.
fn parse_stamp(stored: &str) -> chrono::DateTime<chrono::Utc> {
    chrono::NaiveDateTime::parse_from_str(stored, "%Y-%m-%d %H:%M:%S%.f")
        .map(|t| t.and_utc())
        .unwrap_or_else(|_| chrono::Utc::now())
}

/// `_latest_user_text`: the newest user message's text, stripped.
fn latest_user_text(history: &[Message]) -> String {
    history.iter().rev().find(|m| asked(m)).map(user_text).unwrap_or_default()
}

/// A user message someone sent — not one the loop wrote (`NOTICE_KEY`).
fn asked(m: &Message) -> bool {
    m.role == Role::User && !m.extras.contains_key(NOTICE_KEY)
}

fn user_text(m: &Message) -> String {
    let text = match &m.content {
        Content::Text(s) => s.clone(),
        Content::Parts(parts) => parts
            .iter()
            .filter_map(|p| match p {
                Part::Typed(Typed::Text { text, .. }) => Some(text.as_str()),
                Part::Typed(Typed::Thinking { thinking, .. }) => Some(thinking.as_str()),
                _ => None,
            })
            .collect(),
    };
    text.trim().to_string()
}

/// How much of the previous user message a follow-up's retrieval borrows.
const FOLLOW_UP_CONTEXT_CHARS: usize = 500;

/// What memory, skills and episodes are retrieved for: the newest user
/// message — and, when it is a follow-up that leans on what came before
/// ("do the same for the other one"), the user message before it too.
/// The newest comes first: the lexical arm keeps the first terms.
fn retrieval_query(history: &[Message]) -> String {
    let current = latest_user_text(history);
    if prompt::trivial(&current) || !leans_on_context(&current) {
        return current;
    }
    let previous = history
        .iter()
        .rev()
        .filter(|m| asked(m))
        .skip(1)
        .map(user_text)
        .find(|t| !t.is_empty());
    match previous {
        Some(prev) => format!("{current}\n{}", crate::pystr::prefix(&prev, FOLLOW_UP_CONTEXT_CHARS)),
        None => current,
    }
}

/// A message too short to stand on its own, or a short one that points back
/// ("it", "that one", "the same", "again"). Not "this" or "there": "this
/// week", "over there" stand on their own.
fn leans_on_context(text: &str) -> bool {
    const POINTERS: &[&str] = &[
        "it", "its", "that", "those", "these", "them", "they", "same", "other", "another", "again", "above", "previous",
        "earlier",
    ];
    let words: Vec<String> = text
        .split(|c: char| !(c.is_alphanumeric() || c == '\''))
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    words.len() <= 6 || (words.len() <= 12 && words.iter().any(|w| POINTERS.contains(&w.as_str())))
}

/// `honors_cache_control` with the default providers (`anthropic`, `bedrock`,
/// `openrouter`): Anthropic itself, Claude on Bedrock, and an OpenRouter
/// route to Anthropic.
pub(super) fn honors_cache_control(model: &str) -> bool {
    match model.split_once(':') {
        Some(("anthropic", _)) => true,
        Some(("bedrock", name)) => name.to_lowercase().contains("anthropic."),
        Some(("openrouter", name)) => name.to_lowercase().trim_start_matches('~').starts_with("anthropic/"),
        _ => false,
    }
}

/// `compact_threshold`: `JARVIS_COMPACT_TOKEN_THRESHOLD`, else 40% of the
/// model's window clamped to [12k, 200k], else 80k.
async fn compact_threshold(pool: &SqlitePool, model: &str) -> i64 {
    for var in ["JARVIS_COMPACT_TOKEN_THRESHOLD", "JARVIS_SUMMARIZE_TOKEN_THRESHOLD"] {
        if let Some(n) = std::env::var(var).ok().filter(|v| !v.is_empty()) {
            if let Ok(n) = n.trim().parse() {
                return n;
            }
            break;
        }
    }
    let window = match crate::catalog::catalog(pool).await {
        Ok(Ok((_, specs))) => specs.into_iter().find(|s| s.id == model).and_then(|s| s.context_window),
        _ => None,
    };
    // Every model that preserves thinking has a million-token window; the
    // Models API listing doesn't say so, and 80k would summarize ahead of
    // the server-side clearing of old tool output.
    let window = window.or_else(|| llm::preserves_thinking(model).then_some(1_000_000));
    match window {
        Some(w) if w > 0 => ((w as f64 * 0.4) as i64).clamp(12_000, 200_000),
        _ => 80_000,
    }
}

/// What goes between the turn's text so far and the next model call's: a
/// paragraph break after a finished thought, a space (or nothing) when the
/// new text carries on the sentence — starts lowercase or with punctuation.
fn joint(before: &str, next: &str) -> &'static str {
    let Some(last) = before.trim_end().chars().last() else { return "" };
    let lead = next.chars().next().unwrap_or(' ');
    let carries_on = (last.is_alphanumeric() || matches!(last, ',' | ';' | '-' | '('))
        && (lead.is_lowercase() || matches!(lead, ',' | '.' | ';' | ':' | ')' | '!' | '?'));
    if carries_on {
        let spaced = before.ends_with(char::is_whitespace) || lead.is_whitespace() || !lead.is_alphanumeric();
        return if spaced { "" } else { " " };
    }
    let lead_breaks = next.chars().take_while(|c| c.is_whitespace()).filter(|&c| c == '\n').count();
    let tail_breaks = before.chars().rev().take_while(|c| c.is_whitespace()).filter(|&c| c == '\n').count();
    ["\n\n", "\n", ""][(lead_breaks + tail_breaks).min(2)]
}

/// `_extract_step_data` for a model step: its calls, else its text.
pub(super) fn model_step_data(m: &Message) -> String {
    if !m.tool_calls.is_empty() {
        let calls: Vec<Value> = m.tool_calls.iter().map(|c| json!({"name": c.name, "args": c.args})).collect();
        return pyjson::dumps(&json!({"tool_calls": calls}));
    }
    let text = match &m.content {
        Content::Text(s) => s.clone(),
        // Text blocks only: a bare string in a list isn't a block.
        Content::Parts(parts) => parts
            .iter()
            .filter_map(|p| match p {
                Part::Typed(Typed::Text { text, .. }) => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(" ")
            .trim()
            .to_string(),
    };
    if text.is_empty() {
        // Python's is the `repr` of the step's messages, metadata and all;
        // this is its shape for a reply that carried none.
        let raw = "{'messages': [AIMessage(content='', additional_kwargs={}, response_metadata={}, tool_calls=[], \
                   invalid_tool_calls=[])]}";
        return pyjson::dumps(&json!({"raw": raw}));
    }
    pyjson::dumps(&json!({"text": text.chars().take(400).collect::<String>()}))
}

/// `_extract_step_data` for a tool batch: one result, or the list.
/// An MCP result's LangChain blocks as the transcript records them
/// (`core/transcript.py:_encode_part`): a text block's id rides in its
/// extras; an image or file block is kept whole.
pub(super) fn mcp_content(blocks: &[Value]) -> Content {
    Content::Parts(
        blocks
            .iter()
            .map(|b| match (b.get("type").and_then(Value::as_str), b.get("text")) {
                (Some("text"), Some(Value::String(text))) => {
                    let extras = b.as_object().into_iter().flatten().filter(|(k, _)| *k != "type" && *k != "text");
                    Part::Typed(Typed::Text {
                        text: text.clone(),
                        signature: None,
                        extras: extras.map(|(k, v)| (k.clone(), v.clone())).collect(),
                    })
                }
                _ => Part::Typed(Typed::Opaque { data: b.clone(), extras: Default::default() }),
            })
            .collect(),
    )
}

/// Parts back as the LangChain blocks a `ToolMessage` held them as.
pub(super) fn lc_blocks(parts: &[Part]) -> Value {
    Value::Array(
        parts
            .iter()
            .map(|p| match p {
                Part::Str(s) => Value::String(s.clone()),
                Part::Typed(Typed::Text { text, extras, .. }) => {
                    let mut m = serde_json::Map::new();
                    m.insert("type".into(), "text".into());
                    m.insert("text".into(), text.clone().into());
                    m.extend(extras.clone());
                    Value::Object(m)
                }
                Part::Typed(Typed::Opaque { data, .. }) => data.clone(),
                other => serde_json::to_value(other).unwrap_or_default(),
            })
            .collect(),
    )
}

/// The most images, and decoded bytes of them, one model call carries:
/// Bedrock's 20, and well under Anthropic's 32 MB request once base64.
const MAX_CALL_IMAGES: usize = 20;
const MAX_CALL_IMAGE_BYTES: usize = 10 * 1024 * 1024;

/// What room the next call to `model` has for a command's images: the caps,
/// less the images the history already sends it — those in the view
/// `per_call_for` leaves (every one, for a model that preserves thinking,
/// whose history only grows; a collapsed tool group takes its images with it).
fn image_room(model: &str, messages: &[Message], blobs: &llm::Blobs) -> crate::shell::Room {
    let (mut images, mut bytes) = (0, 0);
    for m in llm::compact::per_call_for(model, messages.to_vec()) {
        let Content::Parts(parts) = &m.content else { continue };
        for p in parts {
            if let Part::Typed(Typed::Image(media)) = p {
                images += 1;
                let encoded = media.data.as_ref().or_else(|| media.blob.as_ref().and_then(|b| blobs.get(b)));
                bytes += encoded.map_or(0, |e| e.len() / 4 * 3);
            }
        }
    }
    crate::shell::Room {
        images: MAX_CALL_IMAGES.saturating_sub(images),
        bytes: MAX_CALL_IMAGE_BYTES.saturating_sub(bytes),
    }
}

pub(super) fn tools_step_data(results: &[Message]) -> String {
    let entries: Vec<Value> = results
        .iter()
        .map(|m| {
            // `str(msg.content)[:400]`; a result with images (`run`'s)
            // is its text, which names them — not a repr of the parts.
            let output = match &m.content {
                Content::Text(s) => s.chars().take(400).collect::<String>(),
                Content::Parts(parts) if parts.iter().any(|p| matches!(p, Part::Typed(Typed::Image(_)))) => parts
                    .iter()
                    .filter_map(|p| match p {
                        Part::Str(s) | Part::Typed(Typed::Text { text: s, .. }) => Some(s.as_str()),
                        _ => None,
                    })
                    .collect::<String>()
                    .chars()
                    .take(400)
                    .collect(),
                Content::Parts(parts) => pyjson::py_repr(&lc_blocks(parts)).chars().take(400).collect(),
            };
            json!({"tool": m.name.clone().unwrap_or_default(), "output": output})
        })
        .collect();
    pyjson::dumps(&if entries.len() == 1 { entries[0].clone() } else { Value::Array(entries) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_follow_up_retrieves_with_the_message_before_it() {
        let say = |role: &str, text: &str| -> Message {
            serde_json::from_value(json!({"v": 1, "role": role, "content": text})).unwrap()
        };
        let history = vec![
            say("user", "Compare the Waymo and Anthropic job descriptions"),
            say("assistant", "Here is the comparison."),
            say("user", "do the same for the other one"),
        ];
        assert_eq!(
            retrieval_query(&history),
            "do the same for the other one\nCompare the Waymo and Anthropic job descriptions"
        );
        // A message that stands on its own is its own query.
        let alone = "What changed in the rust edge's memory consolidation sweep this week and why did we move off the cron";
        let mut standalone = history.clone();
        standalone.push(say("user", alone));
        assert_eq!(retrieval_query(&standalone), alone);
        // Greetings retrieve nothing either way; a first message has nothing before it.
        assert_eq!(retrieval_query(&[history[0].clone(), say("user", "thanks")]), "thanks");
        assert_eq!(retrieval_query(&[say("user", "and that one?")]), "and that one?");
        assert!(leans_on_context("what about it, in two sentences"));
        assert!(!leans_on_context("summarize the quarterly revenue numbers for the three largest cloud providers"));
    }

    #[test]
    fn a_later_call_s_text_is_set_apart_unless_it_carries_on() {
        assert_eq!(joint("", "Searching Eventbrite."), "");
        assert_eq!(joint("Searching Eventbrite for Bay Area events.", "Found 12 events:"), "\n\n");
        assert_eq!(joint("Let me check Meetup", "Here is what I found"), "\n\n");
        assert_eq!(joint("Checking:\n", "Found"), "\n");
        assert_eq!(joint("Checking.\n\n", "Found"), "");
        assert_eq!(joint("Done.", "\n\nFound"), "");
        assert_eq!(joint("- [SF Jazz](https://sfjazz.org)", "Those are"), "\n\n");
        // A capital reads as a new sentence, even after an unfinished one.
        assert_eq!(joint("The top events are on", "Eventbrite and Meetup"), "\n\n");
        // Mid-sentence: no break.
        assert_eq!(joint("I found events on", "eventbrite and meetup."), " ");
        assert_eq!(joint("I found events on ", "meetup."), "");
        assert_eq!(joint("Twelve events", ", mostly free."), "");
    }

    #[test]
    fn the_images_a_call_already_carries_leave_less_room() {
        let mut history: Vec<Message> = vec![serde_json::from_value(json!({"v": 1, "role": "user", "content": "draw"})).unwrap()];
        for i in 0..9 {
            history.extend(serde_json::from_value::<Vec<Message>>(json!([
                {"v": 1, "role": "assistant", "content": "", "tool_calls": [{"id": format!("c{i}"), "name": "run_cell", "args": {}}]},
                {"v": 1, "role": "tool", "name": "run_cell", "tool_call_id": format!("c{i}"), "content": [
                    {"type": "text", "text": "drawn"}, {"type": "image", "mime_type": "image/png", "blob": "sha256:ab"}]},
            ]))
            .unwrap());
        }
        // 3 KB decoded.
        let blobs = llm::Blobs::from([("sha256:ab".to_string(), "A".repeat(4096))]);
        // Four of the nine groups are collapsed to stubs, their images with them…
        let room = image_room("ollama:fake", &history, &blobs);
        assert_eq!((room.images, room.bytes), (MAX_CALL_IMAGES - 5, MAX_CALL_IMAGE_BYTES - 5 * 3072));
        // …but a history that only grows sends every one.
        let room = image_room("anthropic:claude-opus-5-5", &history, &blobs);
        assert_eq!((room.images, room.bytes), (MAX_CALL_IMAGES - 9, MAX_CALL_IMAGE_BYTES - 9 * 3072));
        // The step shows the result's text.
        assert_eq!(tools_step_data(&history[2..3]), r#"{"tool": "run_cell", "output": "drawn"}"#);
    }

    #[test]
    fn user_message_id_is_python_uuid5() {
        // str(uuid5(NAMESPACE_URL, "jarvis-turn:t1"))
        assert_eq!(user_message_id("t1"), "d9b23af6-71ae-5e66-bbe9-1a74999cd142");
    }

    #[test]
    fn step_data_matches_extract_step_data() {
        let reply: Message = serde_json::from_value(json!({"v": 1, "role": "assistant", "content": [
            {"type": "thinking", "thinking": "hm"}, {"type": "text", "text": "Hé "}, {"type": "text", "text": "there"}]}))
        .unwrap();
        assert_eq!(model_step_data(&reply), "{\"text\": \"H\\u00e9  there\"}");
        let calls: Message = serde_json::from_value(json!({"v": 1, "role": "assistant", "content": "",
            "tool_calls": [{"id": "c", "name": "run_cell", "args": {"code": "1"}}]}))
        .unwrap();
        assert_eq!(model_step_data(&calls), r#"{"tool_calls": [{"name": "run_cell", "args": {"code": "1"}}]}"#);
        let result = |t: &str| Message { name: Some(t.into()), ..Message::new(Role::Tool, Content::Text("ok".into())) };
        assert_eq!(tools_step_data(&[result("a")]), r#"{"tool": "a", "output": "ok"}"#);
        assert_eq!(tools_step_data(&[result("a"), result("b")]), r#"[{"tool": "a", "output": "ok"}, {"tool": "b", "output": "ok"}]"#);
    }
}
