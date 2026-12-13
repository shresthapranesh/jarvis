//! The `run` tool on real shells: what a command's result says, the
//! conversation's workspace (its working directory, kept across calls and
//! turns, shared with its sub-agents, deleted with it), the environment a
//! command gets, a timeout and a stop that take what it started with it, and
//! an open approval holding its timeout.

mod support;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{Value, json};
use support::{Edge, FakeModel, MODEL, Reply};

const START: &str = "mutation($input: StartTaskInput!) { startTask(input: $input) { taskId conversationId queued } }";

async fn edge() -> Edge {
    let edge = Edge::new().await;
    edge.fake_model_listed().await;
    edge.conversation("c", "Things", false).await;
    edge
}

/// Start a chat turn on `c`: its task id.
async fn begin(edge: &Edge, query: &str) -> String {
    let input = json!({"input": {"query": query, "model": MODEL, "conversationId": "c"}});
    let started = edge.graphql(START, input, &[]).await;
    started["data"]["startTask"]["taskId"].as_str().unwrap_or_else(|| panic!("{started}")).to_string()
}

/// Every tool result the model was sent, in the order it first saw them.
fn results(fake: &FakeModel) -> Vec<String> {
    let mut seen: Vec<String> = vec![];
    for request in fake.requests() {
        for m in request["messages"].as_array().unwrap() {
            let text = m["content"].as_str().unwrap_or_default().to_string();
            if m["role"] == "tool" && !seen.contains(&text) {
                seen.push(text);
            }
        }
    }
    seen
}

fn run(command: &str) -> Reply {
    Reply::call("run", json!({"command": command}))
}

fn run_for(command: &str, timeout: i64) -> Reply {
    Reply::call("run", json!({"command": command, "timeout": timeout}))
}

/// Conversation `id`'s workspace.
fn workspace(edge: &Edge, id: &str) -> PathBuf {
    std::fs::canonicalize(edge.work_dir()).unwrap().join("workspaces").join(id)
}

/// Whether process `pid` is alive.
fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn pid_in(path: &Path) -> i32 {
    std::fs::read_to_string(path).unwrap().trim().parse().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_s_output_and_exit_code_reach_the_model() {
    let fake = FakeModel::start(vec![run("echo out; echo err >&2; echo more; exit 4"), run("true"), Reply::text("Done.")]).await;
    let mut edge = edge().await;
    edge.start(&fake).await;
    begin(&edge, "run it").await;
    edge.idle().await;

    assert_eq!(results(&fake), ["out\nerr\nmore\n[exit code 4]", "(no output)"]);
    let step = edge.rows("SELECT data FROM steps WHERE node = 'tools' ORDER BY rowid LIMIT 1").await;
    let step: Value = serde_json::from_str(step[0]["data"].as_str().unwrap()).unwrap();
    assert_eq!(step, json!({"tool": "run", "output": "out\nerr\nmore\n[exit code 4]"}));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_workspace_is_the_working_directory_and_keeps_its_files_across_turns() {
    let fake = FakeModel::start(vec![
        run("pwd -P; echo kept > notes.txt"),
        Reply::text("Saved."),
        run("cat notes.txt; ls"),
        Reply::text("Still there."),
    ])
    .await;
    let mut edge = edge().await;
    edge.start(&fake).await;
    begin(&edge, "save it").await;
    edge.idle().await;
    begin(&edge, "is it there?").await;
    edge.idle().await;

    let ws = workspace(&edge, "c");
    assert_eq!(results(&fake), [ws.display().to_string(), "kept\nnotes.txt\nout".into()]);
    assert_eq!(std::fs::read_to_string(ws.join("notes.txt")).unwrap(), "kept\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_gets_its_scope_and_jarvis_s_python() {
    let script = "echo \"$JARVIS_CONVERSATION_ID|$JARVIS_PROJECT_ID|$JARVIS_API_URL|$JARVIS_OUT\"; \
                  test -d \"$JARVIS_OUT\" && echo out-exists; \
                  python -c 'import sys, jarvis; from tools.research import read; \
                  print(jarvis._conversation_id, jarvis._project_id, sys.prefix == sys.base_prefix)'";
    let fake = FakeModel::start(vec![run(script), Reply::text("Scoped.")]).await;
    let mut edge = edge().await;
    edge.execute(
        "INSERT INTO projects (id, name, instructions, memory, created_at, updated_at) VALUES ('p1', 'P', '', '', ?, ?)",
        &["2026-10-04 00:00:00.000000", "2026-10-04 00:00:00.000000"],
    )
    .await;
    edge.execute("UPDATE conversations SET project_id = 'p1' WHERE id = 'c'", &[]).await;
    edge.start(&fake).await;
    begin(&edge, "who am I?").await;
    edge.idle().await;

    let out = &results(&fake)[0];
    let lines: Vec<&str> = out.lines().collect();
    let fields: Vec<&str> = lines[0].split('|').collect();
    assert_eq!(fields[0], "c", "{out}");
    assert_eq!(fields[1], "p1", "{out}");
    assert!(fields[2].starts_with("http://127.0.0.1:") && fields[2].ends_with("/graphql"), "{out}");
    assert_eq!(fields[3], workspace(&edge, "c").join("out").display().to_string());
    assert_eq!(lines[1], "out-exists");
    // `import jarvis` is the SDK, scoped from the environment; `python` the checkout's venv.
    assert_eq!(lines[2], "c p1 False", "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_timeout_kills_the_command_and_what_it_started_and_says_how_to_get_more_time() {
    let fake = FakeModel::start(vec![
        run_for("sleep 1; echo slept", 10),
        run_for("sleep 300 & echo $! > child.pid; echo started; wait", 1),
        Reply::text("Done."),
    ])
    .await;
    let mut edge = edge().await;
    edge.start(&fake).await;
    let at = Instant::now();
    begin(&edge, "sleep").await;
    edge.idle().await;
    assert!(at.elapsed() < Duration::from_secs(20), "{:?}", at.elapsed());

    let results = results(&fake);
    assert_eq!(results[0], "slept");
    assert!(
        results[1].starts_with("started\n[timed out after 1s — the command and everything it started were killed]"),
        "{results:?}"
    );
    assert!(
        results[1].ends_with("[Give longer work a larger `timeout` (at most 600s), or run it in the background with `jarvis.start_job(command)`.]"),
        "{results:?}"
    );
    let child = pid_in(&workspace(&edge, "c").join("child.pid"));
    assert!(!alive(child), "the command's child {child} outlived its timeout");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_kills_a_long_command_and_what_it_started_at_once() {
    let long = "sleep 500 & echo $! > child.pid; wait";
    let fake = FakeModel::start(vec![run_for(long, 600), run("echo after"), Reply::text("Back.")]).await;
    let mut edge = edge().await;
    edge.start(&fake).await;
    let task = begin(&edge, "wait a long time").await;
    let pid_file = workspace(&edge, "c").join("child.pid");
    for _ in 0..600 {
        if std::fs::read_to_string(&pid_file).is_ok_and(|s| s.ends_with('\n')) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let child = pid_in(&pid_file);
    assert!(alive(child));

    let at = Instant::now();
    let stopped = edge.graphql("mutation($id: String!) { stopTask(taskId: $id) }", json!({"id": task}), &[]).await;
    assert_eq!(stopped["data"]["stopTask"], true, "{stopped}");
    edge.idle().await;
    assert!(at.elapsed() < Duration::from_secs(10), "the stop took {:?}", at.elapsed());
    let reply = edge.rows("SELECT status FROM messages WHERE conversation_id = 'c' AND role = 'assistant'").await;
    assert_eq!(reply, [json!({"status": "stopped"})]);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!alive(child), "the command's child {child} outlived the stop");

    // Nothing is left running in the conversation's name: the next command runs now.
    begin(&edge, "and now?").await;
    edge.idle().await;
    assert!(results(&fake).iter().any(|r| r == "after"), "{:?}", results(&fake));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sub_agent_works_in_its_parent_s_workspace() {
    let fake = FakeModel::start(vec![
        // The chat leaves a file, and gives its sub-agent a task…
        run("echo from-parent > handoff.txt"),
        Reply::call("run_agents", json!({"tasks": [{"task": "Answer handoff.txt in back.txt.", "agent_id": "sub"}]})),
        // …which reads it and answers in a file of its own…
        run("pwd -P; cat handoff.txt; echo from-sub > back.txt"),
        Reply::text("Answered in back.txt."),
        // …which the chat reads.
        run("cat back.txt"),
        Reply::text("Done."),
    ])
    .await;
    let mut edge = edge().await;
    edge.execute(
        "INSERT INTO conversations (id, title, model, created_at, surface, pinned, ephemeral, parent_id) \
         VALUES ('sub', 'Helper', ?, '2026-10-04 00:00:00.000000', 'subagent', 0, 0, 'c')",
        &[MODEL],
    )
    .await;
    edge.start(&fake).await;
    begin(&edge, "hand it over").await;
    edge.idle().await;

    let ws = workspace(&edge, "c");
    let results = results(&fake);
    assert!(results.contains(&format!("{}\nfrom-parent", ws.display())), "{results:?}");
    assert!(results.contains(&"from-sub".to_string()), "{results:?}");
    assert!(!workspace(&edge, "sub").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_workspace_goes_with_its_conversation_and_one_nothing_owns_at_the_next_start() {
    let fake = FakeModel::start(vec![run("echo data > data.json"), Reply::text("Saved.")]).await;
    let mut edge = edge().await;
    // A workspace whose conversation was deleted while the server was down.
    let orphan = workspace(&edge, "gone");
    std::fs::create_dir_all(&orphan).unwrap();
    edge.start(&fake).await;
    begin(&edge, "save it").await;
    edge.idle().await;
    assert!(!orphan.exists(), "the start's sweep left {}", orphan.display());

    let ws = workspace(&edge, "c");
    assert!(ws.join("data.json").is_file());
    let id = base64::engine::general_purpose::STANDARD.encode("Conversation:c");
    let deleted = edge.graphql("mutation($id: ID!) { deleteConversation(id: $id) }", json!({"id": id}), &[]).await;
    assert_eq!(deleted["data"]["deleteConversation"], true, "{deleted}");
    assert!(!ws.exists(), "{} outlived its conversation", ws.display());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_open_approval_holds_the_timeout() {
    // As the SDK does inside a command: record a tool approval for the
    // conversation, then wait on it — past the command's own timeout.
    let ask = "python - <<'EOF'\n\
               import os, sqlite3\n\
               db = sqlite3.connect(os.environ['DATABASE_URL'].rsplit(':///', 1)[-1])\n\
               now = '2026-10-04 00:00:00.000000'\n\
               db.execute(\"INSERT INTO approvals (id, source, kind, status, question, label, parent_id, requested_at, updated_at) \
               VALUES ('a1', 'tool', 'tool', 'pending', 'May I?', 'x', 'c', ?, ?)\", (now, now))\n\
               db.commit()\n\
               EOF\n\
               sleep 7\n\
               python -c \"import os, sqlite3; db = sqlite3.connect(os.environ['DATABASE_URL'].rsplit(':///', 1)[-1]); \
               db.execute(\\\"UPDATE approvals SET status = 'approved' WHERE id = 'a1'\\\"); db.commit()\"\n\
               echo answered";
    let fake = FakeModel::start(vec![run_for(ask, 1), run_for("sleep 3; echo never", 1), Reply::text("Done.")]).await;
    let mut edge = edge().await;
    edge.start(&fake).await;
    begin(&edge, "ask first").await;
    edge.idle().await;

    let results = results(&fake);
    assert_eq!(results[0], "answered");
    // Once it is answered, nothing holds: the next command's timeout counts.
    assert!(results[1].starts_with("[timed out after 1s"), "{results:?}");
}
