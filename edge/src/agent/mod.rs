//! The agent runtime: every chat turn, automation run, board task and
//! workflow run.
//!
//! This loop claims jobs (`queue.rs`) under a one-turn-per-conversation
//! lease, renews their locks, and runs them. The turn itself (`turn.rs`)
//! runs the model and the bound tools (`tools.rs`) against the transcript
//! tables (`thread.rs`), with the prompt built by `prompt.rs` and its events
//! and step rows by `events.rs`. Workflow runs go to the workflow engine
//! (`workflow/`).

mod artifacts;
mod automation;
pub use automation::run_conversation_id;
pub use turn::user_message_id;
mod board;
pub mod embed;
mod events;
mod files;
mod prompt;
mod queue;
pub mod retrieve;
mod summarize;
mod sweep;
pub(crate) mod thread;
pub(crate) mod tools;
mod turn;
mod workers;
pub mod workflow;


use std::sync::Arc;
use std::time::Duration;

use sqlx::SqlitePool;
use tokio::sync::Semaphore;

use crate::gql::codec::{iso_from_db, now_stored};
use crate::shell::Shell;
use crate::runs::{Meta, Registry, Run};
use queue::Job;

/// How often the job table is looked at, besides the wakes.
const POLL: Duration = Duration::from_secs(5);
/// `CANCEL_POLL_INTERVAL_SECONDS`.
const CANCEL_POLL: Duration = Duration::from_secs(5);
/// Turns running here at once.
const MAX_RUNNING: usize = 8;
/// Sub-agents' turns running at once, counted apart: a turn waiting on its
/// sub-agents holds its own slot, and must not be what keeps them queued.
const MAX_SUBAGENTS: usize = 8;
/// What the turns' slots are for, and what the sub-agents' are.
const TURNS: &[&str] = &["chat", "automation", "board_task", "workflow"];
const SUBAGENTS: &[&str] = &["subagent"];

/// The effort a run's calls to `model` ask for: the conversation's own pick
/// (`chosen`, from the composer), else the operator's default
/// (`default.effort`, from Settings → Models), else `JARVIS_EFFORT`, else by
/// the run's kind — unattended work (automations, board tasks, workflows)
/// thinks harder than a chat or a worker. Then the nearest of the levels the
/// model takes (`catalog::effort_for`), as the composer shows it. None for a
/// model that takes none, which is sent nothing.
async fn effort(pool: &SqlitePool, model: &str, kind: &str, chosen: Option<&str>) -> Option<&'static str> {
    let levels = match crate::catalog::model_efforts(pool, model).await {
        Ok(levels) => levels,
        Err(e) => {
            tracing::warn!("models.model_efforts unreadable: {e}");
            crate::llm::default_efforts(model).to_vec()
        }
    };
    if levels.is_empty() {
        return None;
    }
    let want = match chosen.and_then(crate::catalog::effort_level) {
        Some(level) => level,
        None => match crate::catalog::default_effort(pool).await {
            Ok(Some(level)) => level,
            Ok(None) => fallback_effort(kind)?,
            Err(e) => {
                tracing::warn!("default.effort unreadable: {e}");
                fallback_effort(kind)?
            }
        },
    };
    crate::catalog::effort_for(want, &levels)
}

/// With no pick and no default: `JARVIS_EFFORT`, else by the run's kind.
fn fallback_effort(kind: &str) -> Option<&'static str> {
    static SET: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    let set = SET.get_or_init(|| {
        let v = std::env::var("JARVIS_EFFORT").ok()?.trim().to_lowercase();
        match v.as_str() {
            "" => None,
            "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "default" => Some(v),
            _ => {
                tracing::warn!("JARVIS_EFFORT={v:?} isn't none, minimal, low, medium, high, xhigh, max or default — ignored");
                None
            }
        }
    });
    match set.as_deref() {
        Some("default") => None,
        Some(level) => crate::catalog::effort_level(level),
        None => Some(match kind {
            "automation" | "board_task" | "workflow" => "high",
            _ => "medium",
        }),
    }
}

pub struct Agent {
    pool: SqlitePool,
    runs: Arc<Registry>,
    /// The `run` tool's commands (`shell/`).
    shell: Arc<Shell>,
    /// The MCP servers whose tools a turn binds.
    mcp: Arc<crate::mcp::Mcp>,
    http: reqwest::Client,
    /// `locked_by` on the jobs this process claims.
    worker: String,
    slots: Arc<Semaphore>,
    subagent_slots: Arc<Semaphore>,
    /// The sub-agent turns a turn here is waiting on: their answers go to
    /// the waiter, not to the parent's conversation as a message.
    waited: std::sync::Mutex<std::collections::HashSet<String>>,
    /// The board dispatcher, for the pass a finished task may unblock.
    scheduler: Option<Arc<crate::schedule::Scheduler>>,
    /// Where `write_artifact` puts files (`AppConfig.artifacts_dir`).
    artifacts_dir: std::path::PathBuf,
}

/// What a start does before claiming anything: the jobs a previous process
/// was running are pending again, and what a crash left behind is swept up
/// (`sweep.rs`) — before the first claim, so a run claimed now is no zombie.
pub async fn recover(pool: &SqlitePool, artifacts_dir: &std::path::Path) {
    match queue::recover(pool).await {
        Ok(0) => {}
        Ok(n) => tracing::info!("agent: {n} job(s) a previous process was running are pending again"),
        Err(e) => tracing::warn!("agent: recovering jobs: {e}"),
    }
    sweep::run(pool, artifacts_dir).await;
}

/// A wait on sub-agent turns (`Agent::wait_on`), for as long as it is held.
struct Waiting<'a> {
    agent: &'a Agent,
    turns: Vec<String>,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut waited = self.agent.waited.lock().expect("waited lock");
        for turn in &self.turns {
            waited.remove(turn);
        }
    }
}

impl Agent {
    fn wait_on(&self, turns: &[String]) -> Waiting<'_> {
        self.waited.lock().expect("waited lock").extend(turns.iter().cloned());
        Waiting { agent: self, turns: turns.to_vec() }
    }

    fn waited(&self, turn: &str) -> bool {
        self.waited.lock().expect("waited lock").contains(turn)
    }
}

/// What a turn came to, for the job.
enum Outcome {
    /// Finished here — answered, stopped or failed; the run's rows say which.
    Finished,
    /// Couldn't begin (`fail_start`): the job fails with this.
    Failed(String),
}

impl Agent {
    pub fn new(
        pool: SqlitePool,
        runs: Arc<Registry>,
        shell: Arc<Shell>,
        mcp: Arc<crate::mcp::Mcp>,
        scheduler: Option<Arc<crate::schedule::Scheduler>>,
        artifacts_dir: std::path::PathBuf,
    ) -> Arc<Self> {
        Arc::new(Self {
            scheduler,
            artifacts_dir,
            pool,
            runs,
            shell,
            mcp,
            // Model calls stream for as long as the reply takes; no overall timeout.
            http: reqwest::Client::new(),
            worker: format!("edge-{}", std::process::id()),
            slots: Arc::new(Semaphore::new(MAX_RUNNING)),
            subagent_slots: Arc::new(Semaphore::new(MAX_SUBAGENTS)),
            waited: Default::default(),
        })
    }

    /// Recover the jobs a previous process left running and sweep up what a
    /// crash left behind (`sweep.rs`), then claim and run jobs until the
    /// process ends.
    pub async fn run(self: Arc<Self>) {
        recover(&self.pool, &self.artifacts_dir).await;
        // `JARVIS_RUN_JOBS=0` queues runs without running them — for tests
        // that look at what a write queued.
        if std::env::var("JARVIS_RUN_JOBS").is_ok_and(|v| v.trim() == "0") {
            tracing::info!("agent: JARVIS_RUN_JOBS=0 — jobs are queued, not run");
            return;
        }
        loop {
            let mut claimed = false;
            for (kinds, slots) in [(TURNS, &self.slots), (SUBAGENTS, &self.subagent_slots)] {
                claimed |= self.clone().claim_one(kinds, slots).await;
            }
            if claimed {
                continue;
            }
            // A finished job wakes the loop too (`process`), so a slot that
            // was taken above is tried again once it is free.
            tokio::select! {
                () = self.runs.agent_work.notified() => {}
                () = tokio::time::sleep(POLL) => {}
            }
        }
    }

    /// Claim and start one job of `kinds`, if a slot is free and one is due.
    async fn claim_one(self: Arc<Self>, kinds: &[&str], slots: &Arc<Semaphore>) -> bool {
        // A slot before the claim: a claimed job's lock is ticking.
        let Ok(slot) = slots.clone().try_acquire_owned() else { return false };
        match queue::claim(&self.pool, kinds, &self.worker).await {
            Ok(Some(job)) => {
                tokio::spawn(async move {
                    self.process(job).await;
                    drop(slot);
                });
                true
            }
            Ok(None) => false,
            Err(e) => {
                tracing::warn!("agent: claiming: {e}");
                false
            }
        }
    }

    /// One claimed job, start to finish, its lock renewed meanwhile.
    async fn process(self: &Arc<Self>, job: Job) {
        let meta = self.meta(&job).await;
        let run = self.runs.take(&job.id, || meta);
        let outcome = tokio::select! {
            outcome = self.serve(&job, &run) => outcome,
            () = self.keep_lock(&job.id) => {
                tracing::warn!("agent: lost the lock on job {}; abandoning it", job.id);
                return;
            }
            () = self.watch_cancel(&job.id, &run) => unreachable!("watching never ends"),
        };
        match outcome {
            Outcome::Finished => match queue::complete(&self.pool, &job.id, &self.worker).await {
                // The conversation's next turn may be waiting on its lease.
                Ok(_) => self.runs.wake(),
                Err(e) => tracing::error!("agent: completing job {}: {e}", job.id),
            },
            Outcome::Failed(error) => match queue::fail(&self.pool, &job.id, &self.worker, &error).await {
                Ok(_) => self.runs.wake(),
                Err(e) => tracing::error!("agent: failing job {}: {e}", job.id),
            },
        }
    }

    async fn serve(&self, job: &Job, run: &Arc<Run>) -> Outcome {
        tracing::info!("agent: {} run {} claimed", job.kind, job.id);
        // Each claim after the first follows a restart that interrupted the
        // run. One that has been through `max_attempts` of them may be what
        // brings the server down; it isn't run again.
        if job.attempts > job.max_attempts {
            let error = format!("the server restarted {} times while this was running; it was not started again", job.max_attempts);
            return self.fail_start(job, run, error).await;
        }
        match job.kind.as_str() {
            "automation" => return self.serve_automation(job, run).await,
            "board_task" => return self.serve_board(job, run).await,
            "workflow" => return self.serve_workflow(job, run).await,
            "subagent" => {
                return match turn::Turn::subagent(self, job, run.clone()) {
                    Some(turn) => turn.run().await,
                    None => self.fail_start(job, run, "the sub-agent job has no query, model or conversation".into()).await,
                };
            }
            _ => {}
        }
        match turn::Turn::chat(self, job, run.clone()) {
            Some(turn) => turn.run().await,
            None => self.fail_start(job, run, "the chat job has no query, model or conversation".into()).await,
        }
    }

    /// `automation_job_handler` up to the agent: the run's row, then a
    /// stateful run that would overlap a sibling is skipped.
    async fn serve_automation(&self, job: &Job, run: &Arc<Run>) -> Outcome {
        let spec = match automation::prepare(&self.pool, job).await {
            Ok(automation::Prepared::Ready(spec)) => spec,
            Ok(automation::Prepared::Gone) => {
                tracing::warn!("agent: automation run {} has no automation; dropping it", job.id);
                self.end(run, "error");
                return Outcome::Finished;
            }
            Err(e) => return self.fail_start(job, run, format!("preparing the run: {e}")).await,
        };
        if spec.input_type != "prompt" && spec.input_type != "monitor" {
            let end = match spec.input_type.as_str() {
                "code" => automation::run_code(&spec, run, &self.shell).await,
                "webhook" => automation::run_webhook(&spec, run).await,
                other => automation::End::Failed(format!("Unknown input_type: {other}")),
            };
            let status = automation::finish(&self.pool, run, &spec, end).await;
            self.end(run, status);
            return Outcome::Finished;
        }
        if spec.stateful && automation::sibling_running(&self.pool, &spec).await.unwrap_or(false) {
            let skip = "skipped: a previous run of this stateful automation is still in flight";
            automation::finish_run(&self.pool, &spec.run_id, "skipped", None, Some(skip)).await;
            run.emit_local("error", &serde_json::json!({"error": skip, "run_id": spec.run_id}));
            self.end(run, "skipped");
            return Outcome::Finished;
        }
        turn::Turn::automation(self, job, run.clone(), spec).run().await
    }

    /// `board_task_job_handler`: a task that is gone, done or archived has
    /// nothing to run; otherwise the claim is re-asserted and the task runs.
    async fn serve_board(&self, job: &Job, run: &Arc<Run>) -> Outcome {
        let spec = match board::load(&self.pool, job).await {
            Ok(Some(spec)) => spec,
            Ok(None) => {
                self.end(run, "done");
                return Outcome::Finished;
            }
            Err(e) => return self.fail_start(job, run, format!("preparing the run: {e}")).await,
        };
        if let Err(e) = board::claim(&self.pool, &spec).await {
            return self.fail_start(job, run, format!("claiming the task: {e}")).await;
        }
        turn::Turn::board(self, job, run.clone(), spec).run().await
    }

    /// A board dispatch pass, in the background.
    fn dispatch(&self) {
        if let Some(scheduler) = self.scheduler.clone() {
            tokio::spawn(async move {
                if let Err(e) = scheduler.dispatch().await {
                    tracing::error!("board dispatch failed: {e}");
                }
            });
        }
    }

    /// `watch_queue_cancel`: a stop that reached only the job (one written
    /// before the run was taken, say) still stops the run. Never returns.
    async fn watch_cancel(&self, id: &str, run: &Arc<Run>) {
        loop {
            tokio::time::sleep(CANCEL_POLL).await;
            if !run.fields().cancelled && queue::cancel_requested(&self.pool, id).await.unwrap_or(false) {
                run.update(|st| st.fields.cancelled = true);
            }
        }
    }

    /// A run that couldn't begin — what Python's handler raising came to,
    /// without its row left `running`: the row records the error, the run
    /// ends `error`, and the job fails.
    async fn fail_start(&self, job: &Job, run: &Arc<Run>, error: String) -> Outcome {
        tracing::warn!("agent: {} run {} couldn't start: {error}", job.kind, job.id);
        let now = now_stored();
        let written = match job.kind.as_str() {
            "chat" | "subagent" => {
                sqlx::query("UPDATE messages SET content = ?, status = 'error' WHERE id = ? AND status = 'running'")
                    .bind(format!("The run failed before completing: {error}"))
                    .bind(&job.id)
                    .execute(&self.pool)
                    .await
            }
            "automation" | "workflow" => {
                let table = if job.kind == "workflow" { "workflow_runs" } else { "automation_runs" };
                sqlx::query(&format!(
                    "UPDATE {table} SET status = 'error', error = ?, finished_at = ? WHERE id = ? \
                     AND status IN ('pending', 'running')"
                ))
                .bind(&error)
                .bind(&now)
                .bind(&job.id)
                .execute(&self.pool)
                .await
            }
            // As a failed run of it leaves it: blocked on the error.
            _ => {
                sqlx::query(
                    "UPDATE board_tasks SET status = 'blocked', blocked_reason = ?, blocked_kind = 'error', \
                     failure_count = failure_count + 1, finished_at = ?, updated_at = ? WHERE job_id = ? AND status = 'running'",
                )
                .bind(format!("error: {error}"))
                .bind(&now)
                .bind(&now)
                .bind(&job.id)
                .execute(&self.pool)
                .await
            }
        };
        if let Err(e) = written {
            tracing::error!("agent: recording run {}'s failure: {e}", job.id);
        }
        if job.kind == "workflow" {
            run.emit_local("workflow_error", &serde_json::json!({"error": error, "run_id": job.id}));
        } else {
            run.emit_local("error", &serde_json::json!({"error": error}));
        }
        self.end(run, "error");
        Outcome::Failed(error)
    }

    /// `finish_task_state` for a run that ended before its turn began.
    fn end(&self, run: &Arc<Run>, status: &str) {
        tracing::info!("task complete: kind={} task={} status={status}", run.meta.kind, run.id);
        run.update(|st| st.fields.done = true);
        self.runs.retire(&run.id);
    }

    /// Renew the job's lock at a third of its TTL. Returns only when the
    /// lock is lost.
    async fn keep_lock(&self, id: &str) {
        let every = queue::LOCK_TTL / 3;
        loop {
            tokio::time::sleep(every).await;
            match queue::extend_lock(&self.pool, id, &self.worker).await {
                Ok(true) => {}
                Ok(false) => return,
                // A busy database isn't a lost lock; the next beat retries.
                Err(e) => tracing::warn!("agent: renewing the lock on {id}: {e}"),
            }
        }
    }

    /// The run as its trigger registered it, for one the registry lost: the
    /// server restarted between the trigger and this claim. A scheduled
    /// automation's run is first registered here: the schedule enqueues it
    /// without one.
    async fn meta(&self, job: &Job) -> Meta {
        let (label, parent_id) = if job.kind == "board_task" {
            let id = job.payload["task_id"].as_str().unwrap_or_default().to_string();
            let title: Option<String> = sqlx::query_scalar("SELECT title FROM board_tasks WHERE id = ?")
                .bind(&id)
                .fetch_optional(&self.pool)
                .await
                .ok()
                .flatten();
            (title.unwrap_or_default(), Some(id))
        } else if job.kind == "workflow" {
            let id = job.payload["workflow_id"].as_str().unwrap_or_default().to_string();
            let name: Option<String> = sqlx::query_scalar("SELECT name FROM workflows WHERE id = ?")
                .bind(&id)
                .fetch_optional(&self.pool)
                .await
                .ok()
                .flatten();
            (name.unwrap_or_default(), Some(id))
        } else if job.kind == "automation" {
            let id = job.payload["automation_id"].as_str().unwrap_or_default().to_string();
            let name: Option<String> = sqlx::query_scalar("SELECT name FROM automations WHERE id = ?")
                .bind(&id)
                .fetch_optional(&self.pool)
                .await
                .ok()
                .flatten();
            (name.unwrap_or_default(), Some(id))
        } else {
            let query = job.payload["query"].as_str().unwrap_or_default();
            (query.chars().take(60).collect(), job.payload["conv_id"].as_str().map(str::to_string))
        };
        Meta { kind: job.kind.clone(), label, parent_id, started_at: iso_from_db(&job.created_at).utc().0 }
    }
}
