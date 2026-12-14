//! Python is optional (`config::python`): a server with none chats and runs
//! commands — `jarvis` still first on `PATH` — its prompt promises no
//! Python, and a code automation fails at once saying what it needs. With
//! Python, the prompt has its lines and a code automation gets a `run`
//! command's environment, so `import jarvis` works there.

mod support;

use std::path::{Path, PathBuf};

use base64::Engine;
use serde_json::{Value, json};
use support::{Edge, FakeModel, MODEL, Reply};

const NOW: &str = "2026-10-04 00:00:00.000000";
const START: &str = "mutation($input: StartTaskInput!) { startTask(input: $input) { taskId conversationId queued } }";

fn gid(kind: &str, raw: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(format!("{kind}:{raw}"))
}

/// A `PATH` with no Python on it: a directory of links to the few programs
/// the commands below use.
fn no_python_path(edge: &Edge) -> PathBuf {
    let dir = edge.work_dir().join("no-python-bin");
    std::fs::create_dir_all(&dir).unwrap();
    for tool in ["cat", "ls", "awk", "env"] {
        for at in ["/bin", "/usr/bin"] {
            let real = Path::new(at).join(tool);
            if real.exists() {
                std::os::unix::fs::symlink(&real, dir.join(tool)).unwrap();
                break;
            }
        }
    }
    dir
}

/// A server with no Python: `JARVIS_PYTHON` pointing nowhere, none on `PATH`.
async fn without_python(fake: &FakeModel) -> Edge {
    let mut edge = Edge::new().await;
    edge.fake_model_listed().await;
    edge.conversation("c", "Sums", false).await;
    let path = no_python_path(&edge);
    edge.env("JARVIS_PYTHON", "/nonexistent/jarvis-test-python");
    edge.env("PATH", &path.display().to_string());
    edge.start(fake).await;
    edge
}

/// Whether this machine has jarvis's Python as the server would find it.
fn python_here() -> bool {
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    checkout.join(".venv/bin/python").is_file()
        || std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("python3").is_file()))
}

async fn chat(edge: &Edge, query: &str) {
    let input = json!({"input": {"query": query, "model": MODEL, "conversationId": "c"}});
    let started = edge.graphql(START, input, &[]).await;
    assert!(started["data"]["startTask"]["taskId"].is_string(), "{started}");
    edge.idle().await;
}

fn system(request: &Value) -> String {
    request["messages"][0]["content"].as_str().unwrap_or_default().to_string()
}

fn run_description(request: &Value) -> String {
    let tools = request["tools"].as_array().unwrap();
    let run = tools.iter().find(|t| t["function"]["name"] == "run").unwrap();
    run["function"]["description"].as_str().unwrap().to_string()
}

fn tool_results(fake: &FakeModel) -> Vec<String> {
    let last = fake.requests().pop().unwrap();
    let messages = last["messages"].as_array().unwrap().clone();
    messages.into_iter().filter(|m| m["role"] == "tool").map(|m| m["content"].as_str().unwrap_or_default().to_string()).collect()
}

/// A code automation `code`, run once by hand and finished: its run's row.
async fn run_code(edge: &Edge, code: &str) -> Value {
    edge.execute(
        "INSERT INTO automations (id, name, input_type, code_text, enabled, stateful, created_at, updated_at) \
         VALUES ('code', 'Script', 'code', ?, 1, 0, ?, ?)",
        &[code, NOW, NOW],
    )
    .await;
    let body = edge.graphql("mutation($id: ID!) { triggerAutomation(id: $id) }", json!({"id": gid("Automation", "code")}), &[]).await;
    let run = body["data"]["triggerAutomation"].as_str().unwrap_or_else(|| panic!("{body}")).to_string();
    edge.until(&format!("SELECT id FROM automation_runs WHERE id = '{run}' AND status NOT IN ('running', 'pending')")).await;
    edge.idle().await;
    edge.rows(&format!("SELECT status, output, error FROM automation_runs WHERE id = '{run}'")).await.remove(0)
}

#[tokio::test(flavor = "multi_thread")]
async fn without_python_a_chat_runs_commands_and_is_promised_no_python() {
    let command = "command -v python3; command -v python; echo \"no python: $?\"; command -v jarvis; \
                   echo 3 4 | awk '{print $1 * $2}' > product.txt; cat product.txt";
    let fake = FakeModel::start(vec![Reply::call("run", json!({"command": command})), Reply::text("It is 12.")]).await;
    let mut edge = without_python(&fake).await;
    chat(&edge, "multiply 3 by 4 and keep it in a file").await;

    let bin = std::fs::canonicalize(edge.work_dir()).unwrap().join("bin").join("jarvis");
    assert_eq!(tool_results(&fake), [format!("no python: 1\n{}\n12", bin.display())]);
    let reply = edge.rows("SELECT content FROM messages WHERE conversation_id = 'c' AND role = 'assistant'").await;
    assert_eq!(reply[0]["content"], "It is 12.");

    let request = &fake.requests()[0];
    let prompt = system(request);
    assert!(prompt.contains("There is no Python on this machine"), "{prompt}");
    for line in ["import jarvis", "from tools.research", "pandas", "python fetch.py", "import datetime", "from tools.browser"] {
        assert!(!prompt.contains(line), "the prompt says {line:?} with no Python");
    }
    assert!(prompt.contains("jarvis search \"query\"") && prompt.contains("`sh step.sh`"), "{prompt}");
    let run = run_description(request);
    assert!(!run.contains("python"), "{run}");
    edge.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn without_python_a_code_automation_fails_saying_so() {
    let fake = FakeModel::start(vec![]).await;
    let mut edge = without_python(&fake).await;
    let run = run_code(&edge, "print('never')").await;
    assert_eq!(run["status"], "error");
    let error = run["error"].as_str().unwrap();
    assert!(
        error.starts_with("code automations need Python: set JARVIS_PYTHON or install python3 (/nonexistent/jarvis-test-python"),
        "{error}"
    );
    edge.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn with_python_the_prompt_has_its_lines() {
    if !python_here() {
        eprintln!("no Python on this machine: skipped");
        return;
    }
    let fake = FakeModel::start(vec![Reply::text("Hi.")]).await;
    let mut edge = Edge::new().await;
    edge.fake_model_listed().await;
    edge.conversation("c", "Hello", false).await;
    edge.start(&fake).await;
    chat(&edge, "say hello to me").await;

    let request = &fake.requests()[0];
    let prompt = system(request);
    for line in ["import jarvis", "from tools.research import search, read, read_many", "pandas", "python fetch.py"] {
        assert!(prompt.contains(line), "no {line:?} in the prompt");
    }
    assert!(!prompt.contains("There is no Python on this machine") && !prompt.contains("{{"), "{prompt}");
    assert!(run_description(request).contains("from tools.research import search, read"));
    edge.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn with_python_a_code_automation_imports_jarvis() {
    if !python_here() {
        eprintln!("no Python on this machine: skipped");
        return;
    }
    let fake = FakeModel::start(vec![]).await;
    let mut edge = Edge::new().await;
    edge.fake_model_listed().await;
    edge.start(&fake).await;
    // Through the `jarvis` command on PATH and the server's GraphQL.
    let code = "import os, jarvis\nprint(os.environ.get('JARVIS_CONVERSATION_ID', 'unscoped'))\n\
                print([a['name'] for a in jarvis.list_automations()])\n";
    let run = run_code(&edge, code).await;
    assert_eq!(run["status"], "done", "{run}");
    assert_eq!(run["output"], "unscoped\n['Script']", "{run}");
    edge.stop();
}
