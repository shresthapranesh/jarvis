//! The `jarvis` command (`src/sdk/`), driven as the agent's `run` commands
//! drive it — the built binary (`jarvis-edge sdk …`, or a link named
//! `jarvis`) against a running server: help and the tool policy, a wrong
//! call's usage, the scope the environment gives, reads and writes through
//! GraphQL, background jobs, and the link on a `run` command's `PATH`.

mod support;

use std::io::BufRead;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
use support::{Edge, FakeModel, MODEL, Reply};

const NOW: &str = "2026-10-04 00:00:00.000000";

struct Ran {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Ran {
    fn json(&self) -> Value {
        assert_eq!(self.code, 0, "stdout: {}\nstderr: {}", self.stdout, self.stderr);
        serde_json::from_str(&self.stdout).unwrap_or_else(|e| panic!("{e}: {}", self.stdout))
    }
}

/// `jarvis <args>` in `edge`'s `WORK_DIR`, talking to `api`, scoped by `env`.
fn jarvis_at(work_dir: &Path, api: &str, env: &[(&str, &str)], args: &[&str]) -> Ran {
    let mut command = Command::new(env!("CARGO_BIN_EXE_jarvis-edge"));
    command
        .arg("sdk")
        .args(args)
        .env_remove("JARVIS_CONVERSATION_ID")
        .env_remove("JARVIS_PROJECT_ID")
        .env_remove("DATABASE_URL")
        .env("JARVIS_API_URL", api)
        .env("WORK_DIR", work_dir)
        .env("HOME", work_dir)
        .current_dir(work_dir)
        .envs(env.iter().copied())
        .stdin(Stdio::null());
    let out = command.output().unwrap();
    Ran {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).trim_end().to_string(),
        stderr: String::from_utf8_lossy(&out.stderr).trim_end().to_string(),
    }
}

fn jarvis(edge: &Edge, env: &[(&str, &str)], args: &[&str]) -> Ran {
    jarvis_at(edge.work_dir(), &format!("{}/graphql", edge.url), env, args)
}

/// A server on a new database, with nothing for the model to say.
async fn serving() -> Edge {
    let mut edge = Edge::new().await;
    edge.fake_model_listed().await;
    edge.start(&FakeModel::start(vec![]).await).await;
    edge
}

async fn policy(edge: &Edge, value: Value) {
    edge.execute(
        "INSERT INTO config_settings (key, value, updated_at) VALUES ('tools.policy', ?, ?) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        &[&value.to_string(), NOW],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn help_lists_what_is_switched_on() {
    let edge = serving().await;
    let all = jarvis(&edge, &[], &["help"]);
    assert_eq!(all.code, 0, "{}", all.stderr);
    for category in ["web", "artifacts", "conversations", "automations", "board", "workflows", "skills", "memory", "mcp", "jobs"] {
        assert!(all.stdout.contains(&format!("\n  {category:<14}")), "{category}: {}", all.stdout);
    }
    let jobs = jarvis(&edge, &[], &["help", "jobs"]).stdout;
    assert!(jobs.starts_with("jarvis jobs — shell commands too long"), "{jobs}");
    assert!(jobs.contains("jarvis jobs start COMMAND [--name NAME]\njarvis.start_job(command: str | list[str], name: str | None = None) -> str"));
    assert!(jobs.contains("    Start a shell command in the background"), "the whole docstring: {jobs}");
    assert_eq!(jarvis(&edge, &[], &["jobs"]).stdout, jobs, "a bare category is its help");

    let memory = ["search_memory", "update_memory", "forget_memory", "restore_memory", "project_memory"];
    let mut off: serde_json::Map<String, Value> = memory.iter().map(|f| (format!("sdk:{f}"), json!({"enabled": false}))).collect();
    off.insert("sdk:list_jobs".into(), json!({"enabled": false, "approval": false}));
    policy(&edge, Value::Object(off)).await;
    assert!(!jarvis(&edge, &[], &["help"]).stdout.contains("  memory"));
    assert_eq!(jarvis(&edge, &[], &["help", "memory"]).stdout, "jarvis memory — every tool in this category is switched off.");
    let jobs = jarvis(&edge, &[], &["help", "jobs"]).stdout;
    assert!(jobs.contains("jarvis.stop_job(") && !jobs.contains("jarvis.list_jobs("), "{jobs}");
    assert_eq!(
        jarvis(&edge, &[], &["help", "nope"]).stdout,
        "Unknown category 'nope'. Available: web, browser, artifacts, conversations, automations, board, workflows, skills, memory, mcp, jobs"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_call_prints_its_usage_and_the_docstrings_head() {
    let edge = serving().await;
    let wrong = jarvis(&edge, &[], &["artifacts", "read", "--artifact", "a1"]);
    assert_eq!(wrong.code, 2);
    assert_eq!(
        wrong.stderr,
        "jarvis.read_artifact(): got an unexpected keyword argument 'artifact'\n\
         Usage: jarvis.read_artifact(artifact_id: str, version: int | None = None) -> str\n       \
         jarvis artifacts read ARTIFACT_ID [--version VERSION]\n    \
         Markdown content of an artifact — latest, or a specific version."
    );
    let missing = jarvis(&edge, &[], &["call", "read_artifact"]);
    assert_eq!(missing.code, 2);
    assert!(missing.stderr.starts_with("jarvis.read_artifact(): missing a required argument: 'artifact_id'"));
    let extra = jarvis(&edge, &[], &["call", "list_artifact_versions", r#"["a1", "extra"]"#]);
    assert!(extra.stderr.starts_with("jarvis.list_artifact_versions(): too many positional arguments"), "{}", extra.stderr);
    let typed = jarvis(&edge, &[], &["memory", "search", "q", "--k", "three"]);
    assert_eq!((typed.code, typed.stderr.lines().next().unwrap()), (2, "jarvis.search_memory(): argument 'k' must be an integer, got 'three'"));
    // Only the docstring's head: two lines of its first paragraph.
    let head = jarvis(&edge, &[], &["call", "create_automation"]).stderr;
    assert_eq!(head.lines().count(), 4, "{head}");
    assert_eq!(jarvis(&edge, &[], &["call", "no_such_thing"]).code, 2);
    assert_eq!(jarvis(&edge, &[], &["nope"]).code, 2);

    // A server's refusal is the server's message, exit 1.
    let missing = jarvis(&edge, &[], &["automations", "runs", "nope"]);
    assert_eq!((missing.code, missing.stderr.as_str()), (1, "Automation not found: nope"));
    let away = jarvis_at(edge.work_dir(), "http://127.0.0.1:9/graphql", &[], &["board", "list"]);
    assert_eq!(away.code, 1);
    assert!(away.stderr.starts_with("Could not reach the Jarvis API at http://127.0.0.1:9/graphql"), "{}", away.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_switched_off_function_is_refused_before_its_arguments_are_looked_at() {
    let edge = serving().await;
    policy(&edge, json!({"sdk:read_artifact": {"enabled": false, "approval": false}})).await;
    let off = jarvis(&edge, &[], &["artifacts", "read", "--artifact", "a1"]);
    assert_eq!(off.code, 1);
    assert_eq!(
        off.stderr,
        "jarvis.read_artifact is switched off in Settings → Tools. Do not retry it; use another approach or tell the user what you need."
    );
    assert_eq!(jarvis(&edge, &[], &["call", "read_artifact", r#"{"artifact_id": "a1"}"#]).code, 1);
}

/// Answer the one open tool approval with `answer`, once it is there; what
/// the request recorded.
async fn answer(edge: &Edge, answer: &str) -> Value {
    let row = edge.until("SELECT id, tool, args_json, parent_id FROM approvals WHERE source = 'tool' AND status = 'pending'").await;
    let resolve = "mutation($id: String!, $a: String!) { resolveApproval(id: $id, answer: $a) { status } }";
    let done = edge.graphql(resolve, json!({"id": row[0]["id"], "a": answer}), &[]).await;
    assert!(done["errors"].is_null(), "{done}");
    row[0].clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_approval_policy_waits_for_a_human() {
    let edge = serving().await;
    edge.conversation("c", "Chat", false).await;
    policy(&edge, json!({"sdk:list_tasks": {"enabled": true, "approval": true}})).await;
    let (work_dir, api) = (edge.work_dir().to_path_buf(), format!("{}/graphql", edge.url));
    let call = |status: &'static str| {
        let (work_dir, api) = (work_dir.clone(), api.clone());
        tokio::task::spawn_blocking(move || {
            jarvis_at(&work_dir, &api, &[("JARVIS_CONVERSATION_ID", "c")], &["board", "list", "--status", status])
        })
    };

    let waiting = call("done");
    let asked = answer(&edge, "yes").await;
    assert_eq!((asked["tool"].as_str(), asked["parent_id"].as_str()), (Some("jarvis.list_tasks"), Some("c")));
    assert_eq!(serde_json::from_str::<Value>(asked["args_json"].as_str().unwrap()).unwrap(), json!({"status": "done"}));
    assert_eq!(waiting.await.unwrap().json(), json!([]));

    let waiting = call("todo");
    answer(&edge, "not now").await;
    let denied = waiting.await.unwrap();
    assert_eq!(denied.code, 1);
    assert_eq!(
        denied.stderr,
        "Denied by a human (not now): `jarvis.list_tasks` was not run. Do not retry it — continue without it, or say what you need and why."
    );
}

/// A memory fact with its vector, as the server embeds them.
async fn fact(edge: &Edge, id: &str, kind: &str, text: &str, vector: Option<&[f32]>) {
    let blob: Option<Vec<u8>> = vector.map(|v| v.iter().flat_map(|x| x.to_le_bytes()).collect());
    sqlx::query("INSERT INTO memories (id, kind, text, embedding, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)")
        .bind(id)
        .bind(kind)
        .bind(text)
        .bind(blob)
        .bind(NOW)
        .bind(NOW)
        .execute(&edge.pool)
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn memory_is_searched_through_the_servers_embedder() {
    let edge = serving().await;
    // The fake embeds every query as [0.1, 0.2, 0.3].
    fact(&edge, "same", "fact", "green tea at noon", Some(&[0.1, 0.2, 0.3])).await;
    fact(&edge, "near", "fact", "lunch at noon", Some(&[0.1, 0.2, 0.25])).await;
    fact(&edge, "far", "fact", "the rust edge", Some(&[0.3, 0.0, -0.1])).await;
    // Not a fact, not embedded, another model's size: never a hit.
    fact(&edge, "core", "core", "green green", Some(&[0.1, 0.2, 0.3])).await;
    fact(&edge, "bare", "fact", "green, unembedded", None).await;
    fact(&edge, "odd", "fact", "green", Some(&[1.0, 1.0])).await;

    let hits = jarvis(&edge, &[], &["memory", "search", "green tea at noon", "--k", "2"]).json();
    let ids: Vec<&str> = hits.as_array().unwrap().iter().map(|h| h["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["same", "near"]);
    assert_eq!(hits[0], json!({"id": "same", "text": "green tea at noon", "topic": null, "score": 1.0}));
    let all = jarvis(&edge, &[], &["call", "search_memory", r#"{"query": "x", "k": 10}"#]).json();
    assert_eq!(all.as_array().unwrap().len(), 3);

    assert_eq!(jarvis(&edge, &[], &["memory", "forget", "far"]).json(), json!(true));
    assert_eq!(jarvis(&edge, &[], &["memory", "forget", "far"]).json(), json!(false));
}

/// Two project siblings, one unrelated chat, one incognito, one bot thread.
async fn seed_conversations(edge: &Edge) {
    edge.execute("INSERT INTO projects (id, name, instructions, memory, created_at, updated_at) VALUES ('p1', 'Ledger', '', '', ?, ?)", &[NOW, NOW])
        .await;
    let chats = [
        ("inv", "Invoice reconciliation", Some("p1"), "web", false, "we settled on idempotency keys for the invoice retry path"),
        ("schema", "Ledger schema", Some("p1"), "web", false, "the postings table needs a composite index on (account_id, posted_at)"),
        ("other", "Unrelated", None, "web", false, "idempotency keys came up here too"),
        ("ghost", "Incognito", Some("p1"), "web", true, "idempotency keys, but off the record"),
        ("bot", "Telegram", None, "telegram", false, "idempotency keys over telegram"),
    ];
    for (i, (id, title, project, surface, ephemeral, body)) in chats.into_iter().enumerate() {
        edge.conversation(id, title, ephemeral).await;
        edge.execute("UPDATE conversations SET surface = ? WHERE id = ?", &[surface, id]).await;
        if let Some(project) = project {
            edge.execute("UPDATE conversations SET project_id = ? WHERE id = ?", &[project, id]).await;
        }
        let replies: &[(&str, String)] = &[("user", body.to_string()), ("assistant", format!("noted: {body}"))];
        let n = if ["inv", "schema"].contains(&id) { 2 } else { 1 };
        for (j, (role, content)) in replies.iter().take(n).enumerate() {
            let at = format!("2026-10-04 00:0{i}:0{j}.000000");
            edge.execute(
                "INSERT INTO messages (id, conversation_id, role, content, status, created_at) VALUES (?, ?, ?, ?, 'done', ?)",
                &[&format!("{id}-m{j}"), id, role, content, &at],
            )
            .await;
        }
    }
}

fn ids(hits: &Value, key: &str) -> Vec<String> {
    let mut out: Vec<String> = hits.as_array().unwrap().iter().map(|h| h[key].as_str().unwrap().to_string()).collect();
    out.sort();
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn conversations_are_searched_listed_and_read_in_the_commands_scope() {
    let edge = serving().await;
    seed_conversations(&edge).await;
    let in_schema = [("JARVIS_CONVERSATION_ID", "schema"), ("JARVIS_PROJECT_ID", "p1")];

    // In a project: the sibling that discussed it, and nothing else — the
    // current conversation, incognito, out-of-project and bot threads are out.
    let hits = jarvis(&edge, &in_schema, &["conversations", "search", "idempotency keys"]).json();
    assert_eq!(ids(&hits, "conversation_id"), ["inv"]);
    assert_eq!((hits[0]["matches"].as_i64(), hits[0]["matched"].as_str()), (Some(2), Some("message")));
    assert!(hits[0]["snippet"].as_str().unwrap().contains("idempotency"));
    let keys: Vec<&String> = hits[0].as_object().unwrap().keys().collect();
    assert_eq!(keys, ["conversation_id", "title", "surface", "project_id", "snippet", "last_match_at", "matches", "matched"]);
    // Porter stemming: "posted" matches "postings" — the FTS index answers.
    assert!(ids(&jarvis(&edge, &[], &["conversations", "search", "posted"]).json(), "conversation_id").contains(&"schema".into()));
    // Unscoped: every web conversation but the incognito one, each with an excerpt.
    let hits = jarvis(&edge, &[], &["conversations", "search", "idempotency"]).json();
    assert_eq!(ids(&hits, "conversation_id"), ["inv", "other"]);
    // `--no-project-only` from inside a project; `--surface ""` is any surface.
    let hits = jarvis(&edge, &in_schema, &["conversations", "search", "idempotency", "--no-project-only", "--surface", ""]).json();
    assert_eq!(ids(&hits, "conversation_id"), ["bot", "inv", "other"]);
    // A title can be the only trace.
    let hits = jarvis(&edge, &[], &["conversations", "search", "Ledger schema"]).json();
    assert!(hits.as_array().unwrap().iter().any(|h| h["conversation_id"] == "schema"));
    // User text never reaches MATCH raw.
    for query in ["\"unterminated", "index*", "a OR NOT b", "path/to:thing", "-x", "50%"] {
        assert_eq!(jarvis(&edge, &[], &["call", "search_conversations", &json!({"query": query}).to_string()]).code, 0, "{query}");
    }

    // The project's roster: its members only, most recently active first.
    let rows = jarvis(&edge, &in_schema, &["conversations", "list"]).json();
    assert_eq!(rows.as_array().unwrap().iter().map(|r| r["conversation_id"].as_str().unwrap()).collect::<Vec<_>>(), ["schema", "inv"]);
    assert!(rows.as_array().unwrap().iter().all(|r| r["messages"] == 2 && r["last_message_at"].is_string()));
    // Outside a project there is no bounded set to list — that is a search.
    let refused = jarvis(&edge, &[("JARVIS_CONVERSATION_ID", "schema")], &["conversations", "list"]);
    assert_eq!(refused.code, 1);
    assert!(refused.stderr.contains("only works inside a project") && refused.stderr.contains("search_conversations"));

    // Reading defaults to the current conversation, oldest first, truncated.
    let read = jarvis(&edge, &in_schema, &["conversations", "read", "--max-chars", "10"]).json();
    assert_eq!((read["conversation_id"].as_str(), read["title"].as_str(), read["total_messages"].as_i64()), (Some("schema"), Some("Ledger schema"), Some(2)));
    assert_eq!(read["messages"][0]["role"], "user");
    assert_eq!(read["messages"][0]["content"], "the postin… [truncated]");
    let unscoped = jarvis(&edge, &[], &["conversations", "read"]);
    assert_eq!((unscoped.code, unscoped.stderr.as_str()), (1, "No conversation scope — pass a conversation_id."));
    assert_eq!(jarvis(&edge, &[], &["conversations", "read", "nope"]).stderr, "Conversation not found: nope");

    // Without FTS5 the search is a substring scan, scoped the same.
    for sql in ["DROP TRIGGER messages_fts_ai", "DROP TRIGGER messages_fts_ad", "DROP TRIGGER messages_fts_au", "DROP TABLE messages_fts"] {
        edge.execute(sql, &[]).await;
    }
    let hits = jarvis(&edge, &[], &["conversations", "search", "idempotency"]).json();
    assert_eq!(ids(&hits, "conversation_id"), ["inv", "other"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn automation_runs_are_listed_with_a_preview_and_read_in_full() {
    let edge = serving().await;
    for (id, name, kind) in [("a1", "NVDA watch", "monitor"), ("a2", "Digest", "prompt")] {
        edge.execute(
            "INSERT INTO automations (id, name, input_type, enabled, stateful, created_at, updated_at) VALUES (?, ?, ?, 1, 0, ?, ?)",
            &[id, name, kind, NOW, NOW],
        )
        .await;
    }
    let long = format!("baseline: {}", "x".repeat(300));
    for (id, automation, status, by, output, error, at) in [
        ("r1", "a1", "done", "schedule", Some(long.as_str()), None, "2026-01-01 09:00:00.000000"),
        ("r2", "a1", "error", "manual", None, Some("boom"), "2026-01-02 09:00:00.000000"),
        ("r3", "a2", "no_change", "schedule", Some("NO_CHANGE"), None, "2026-01-03 09:00:00.000000"),
    ] {
        sqlx::query("INSERT INTO automation_runs (id, automation_id, status, triggered_by, output, error, started_at) VALUES (?, ?, ?, ?, ?, ?, ?)")
            .bind(id)
            .bind(automation)
            .bind(status)
            .bind(by)
            .bind(output)
            .bind(error)
            .bind(at)
            .execute(&edge.pool)
            .await
            .unwrap();
    }
    let runs = jarvis(&edge, &[], &["automations", "runs", "a1"]).json();
    assert_eq!(runs.as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap()).collect::<Vec<_>>(), ["r2", "r1"]);
    assert_eq!((runs[0]["automation"].as_str(), runs[0]["preview"].as_str()), (Some("NVDA watch"), Some("boom")));
    let preview = runs[1]["preview"].as_str().unwrap();
    assert!(preview.ends_with('…') && preview.chars().count() == 201);
    assert!(runs[1].get("output").is_none() && runs[1].get("error").is_none());
    let every = jarvis(&edge, &[], &["automations", "runs"]).json();
    assert_eq!(every.as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap()).collect::<Vec<_>>(), ["r3", "r2", "r1"]);
    assert_eq!(jarvis(&edge, &[], &["automations", "runs", "--limit", "1"]).json()[0]["id"], "r3");

    let run = jarvis(&edge, &[], &["automations", "run", "r1"]).json();
    assert_eq!(run["output"], long.as_str());
    assert!(run["error"].is_null());
    assert_eq!((run["automation"].as_str(), run["status"].as_str(), run["triggered_by"].as_str()), (Some("NVDA watch"), Some("done"), Some("schedule")));
    assert_eq!(jarvis(&edge, &[], &["automations", "run", "nope"]).stderr, "Automation run not found: nope");
}

#[tokio::test(flavor = "multi_thread")]
async fn writes_go_through_the_servers_mutations() {
    let edge = serving().await;
    edge.execute("INSERT INTO projects (id, name, instructions, memory, created_at, updated_at) VALUES ('p1', 'P', '', '## Stack\n- Uses Rust', ?, ?)", &[NOW, NOW])
        .await;
    let scoped = [("JARVIS_PROJECT_ID", "p1")];

    let task = jarvis(&edge, &[], &["board", "create", "Phase 2", "Port the SDK", "--priority", "3", "--no-start"]).json();
    assert_eq!((task["title"].as_str(), task["status"].as_str()), (Some("Phase 2"), Some("todo")));
    let listed = jarvis(&edge, &[], &["board", "list", "--status", "todo"]).json();
    assert_eq!((listed[0]["title"].as_str(), listed[0]["priority"].as_i64()), (Some("Phase 2"), Some(3)));
    assert!(listed[0]["id"].as_str().unwrap().len() == 36, "a raw id: {listed}");
    let both = jarvis(&edge, &[], &["board", "create", "x", "y", "--depends-on", "a", "--decompose"]);
    assert_eq!((both.code, both.stderr.as_str()), (1, "decompose cannot be combined with depends_on"));

    let made = jarvis(&edge, &[], &["automations", "create", "Daily", "prompt", "--prompt-text", "hi", "--schedule", "0 9 * * *"]).json();
    let id = made["id"].as_str().unwrap();
    let raw = edge.rows("SELECT id FROM automations").await[0]["id"].as_str().unwrap().to_string();
    let changed = jarvis(&edge, &[], &["automations", "update", &raw, "--enabled", "false"]).json();
    assert_eq!((changed["id"].as_str(), changed["enabled"].as_bool(), changed["schedule"].as_str()), (Some(id), Some(false), Some("0 9 * * *")));
    let listed = jarvis(&edge, &[], &["automations", "list"]).json();
    assert_eq!(listed[0], json!({"id": raw, "name": "Daily", "description": null, "input_type": "prompt", "schedule": "0 9 * * *", "enabled": false, "stateful": false}));
    let bad = jarvis(&edge, &[], &["automations", "create", "Bad", "prompt", "--prompt-text", "hi", "--schedule", "not cron"]);
    assert_eq!(bad.code, 1);
    assert!(bad.stderr.starts_with("GraphQL error:"), "{}", bad.stderr);

    jarvis(&edge, &[], &["skills", "create", "deploy-edge", "When deploying the edge", "1. cargo build"]).json();
    assert_eq!(jarvis(&edge, &[], &["skills", "use", "deploy-edge"]).stdout, "1. cargo build");
    assert_eq!(jarvis(&edge, &[], &["skills", "list"]).json()[0]["name"], "deploy-edge");
    assert_eq!(jarvis(&edge, &[], &["skills", "use", "nope"]).stderr, "Skill not found: nope. Use `jarvis skills list` to see them.");

    let definition = json!({"nodes": [{"id": "start", "type": "start"}], "edges": []});
    let wf = jarvis(&edge, &[], &["call", "create_workflow", &json!({"name": "Flow", "definition": definition}).to_string()]).json();
    let wf_raw = edge.rows("SELECT id FROM workflows").await[0]["id"].as_str().unwrap().to_string();
    assert_eq!(wf["name"], "Flow");
    let read = jarvis(&edge, &[], &["workflows", "read", &wf_raw]).json();
    assert_eq!(serde_json::from_str::<Value>(read["definition"].as_str().unwrap()).unwrap(), definition);

    // Project memory: the scope's, deduplicated on append.
    assert_eq!(
        jarvis(&edge, &[], &["memory", "project"]).stdout,
        "This conversation does not belong to a project — project memory is unavailable."
    );
    assert_eq!(jarvis(&edge, &scoped, &["memory", "project"]).stdout, "## Stack\n- Uses Rust");
    let again = jarvis(&edge, &scoped, &["memory", "project", "append", "- uses rust"]).stdout;
    assert_eq!(again, "Nothing appended — all 1 line(s) are already in project memory. Read it before writing.");
    let added = jarvis(&edge, &scoped, &["memory", "project", "--action", "append", "--content", "- Tests in edge/tests\n- Uses Rust"]).stdout;
    assert_eq!(added, "Project memory updated (43 chars; 1 duplicate line(s) dropped).");
    assert_eq!(edge.rows("SELECT memory FROM projects").await[0]["memory"], "## Stack\n- Uses Rust\n\n- Tests in edge/tests");
    let over = jarvis(&edge, &scoped, &["memory", "project", "write", &"x".repeat(24_001)]);
    assert_eq!(over.code, 1);
}

fn until_status(work_dir: &Path, job: &str, status: &str) -> Value {
    for _ in 0..100 {
        let state = jarvis_at(work_dir, "http://127.0.0.1:9/graphql", &[], &["jobs", "show", job]).json();
        if state["status"] == status {
            return state;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("job {job} never {status}");
}

#[tokio::test(flavor = "multi_thread")]
async fn jobs_run_in_the_background_and_are_found_again() {
    // Local process management: no server needed.
    let edge = Edge::new().await;
    let dir = edge.work_dir();
    let off = "http://127.0.0.1:9/graphql";
    let as_a = [("JARVIS_CONVERSATION_ID", "conv-a")];
    let started = jarvis_at(dir, off, &as_a, &["jobs", "start", "echo one; echo two >&2; sleep 0.3; echo three; exit 3", "--name", "count"]);
    let job = started.json();
    let job = job.as_str().unwrap();
    assert_eq!(jarvis_at(dir, off, &[], &["jobs", "show", job]).json()["status"], "running");
    let done = until_status(dir, job, "exited");
    assert_eq!((done["exit_code"].as_i64(), done["name"].as_str()), (Some(3), Some("count")));
    assert_eq!(done["tail"], "one\ntwo\nthree");
    assert_eq!(jarvis_at(dir, off, &[], &["jobs", "show", job, "--lines", "1"]).json()["tail"], "three");
    let elapsed = done["elapsed"].as_f64().unwrap();
    assert!((0.3..10.0).contains(&elapsed), "{elapsed}");
    assert_eq!(Path::new(done["log"].as_str().unwrap()).parent().unwrap(), dir.join("jobs"));
    let keys: Vec<&String> = done.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["id", "name", "command", "pid", "started_at", "log", "status", "exit_code", "elapsed", "tail"]);

    // A list is quoted for the shell.
    let listed = jarvis_at(dir, off, &as_a, &["call", "start_job", r#"{"command": ["sh", "-c", "sleep 0.3; echo 'done here'"]}"#]).json();
    let quoted = until_status(dir, listed.as_str().unwrap(), "exited");
    assert_eq!((quoted["tail"].as_str(), quoted["command"].as_str()), (Some("done here"), Some(r#"sh -c 'sleep 0.3; echo '"'"'done here'"'"''"#)));

    // Stopping stops what it started.
    let pid_file = dir.join("child.pid");
    let cmd = format!("sleep 60 & echo $! > {}; wait", pid_file.display());
    let long = jarvis_at(dir, off, &[("JARVIS_CONVERSATION_ID", "conv-b")], &["jobs", "start", &cmd]).json();
    let long = long.as_str().unwrap();
    for _ in 0..100 {
        if std::fs::read_to_string(&pid_file).is_ok_and(|p| !p.trim().is_empty()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let child: i32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
    let stopped = jarvis_at(dir, off, &[], &["jobs", "stop", long, "--grace", "2"]).json();
    assert_eq!((stopped["status"].as_str(), stopped["exit_code"].is_null()), (Some("stopped"), true));
    std::thread::sleep(Duration::from_millis(100));
    // SAFETY: signal 0 only checks.
    assert_ne!(unsafe { libc::kill(child, 0) }, 0, "the job's child outlived its stop");
    assert_eq!(jarvis_at(dir, off, &[], &["jobs", "stop", long]).json()["status"], "stopped");

    // This conversation's, or everyone's; newest first, no tail.
    let mine = jarvis_at(dir, off, &[("JARVIS_CONVERSATION_ID", "conv-b")], &["jobs", "list"]).json();
    assert_eq!(mine.as_array().unwrap().len(), 1);
    assert!(mine[0].get("tail").is_none());
    let all = jarvis_at(dir, off, &[("JARVIS_CONVERSATION_ID", "conv-b")], &["jobs", "list", "--all-conversations"]).json();
    let order: Vec<&str> = all.as_array().unwrap().iter().map(|j| j["id"].as_str().unwrap()).collect();
    assert_eq!(order, [long, listed.as_str().unwrap(), job]);
    let none = jarvis_at(dir, off, &[], &["jobs", "show", "nope"]);
    assert_eq!((none.code, none.stderr.as_str()), (1, "No job 'nope' — see `jarvis jobs list`."));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_survives_its_run_commands_process_group_being_killed() {
    let edge = Edge::new().await;
    let dir = edge.work_dir();
    // As `run` starts a command: a process group of its own, killed when the
    // call ends or times out.
    let script = format!("'{}' sdk jobs start 'sleep 1; echo survived'; sleep 60", env!("CARGO_BIN_EXE_jarvis-edge"));
    let mut caller = Command::new("/bin/sh")
        .arg("-c")
        .arg(script)
        .env("WORK_DIR", dir)
        .env("JARVIS_API_URL", "http://127.0.0.1:9/graphql")
        .stdout(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let mut line = String::new();
    std::io::BufReader::new(caller.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let job: String = serde_json::from_str(line.trim()).unwrap();
    // SAFETY: the caller's own process group.
    unsafe { libc::killpg(caller.id() as i32, libc::SIGKILL) };
    caller.wait().unwrap();
    assert_eq!(jarvis_at(dir, "http://127.0.0.1:9/graphql", &[], &["jobs", "show", &job]).json()["status"], "running");
    let done = until_status(dir, &job, "exited");
    assert_eq!((done["exit_code"].as_i64(), done["tail"].as_str()), (Some(0), Some("survived")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_command_finds_jarvis_on_its_path() {
    let script = "command -v jarvis; jarvis help | head -n 1; jarvis memory project; \
                  python -c 'import jarvis; print(jarvis.list_jobs()); print(jarvis.help(\"jobs\").splitlines()[0])'";
    let fake = FakeModel::start(vec![Reply::call("run", json!({"command": script})), Reply::text("Done.")]).await;
    let mut edge = Edge::new().await;
    edge.fake_model_listed().await;
    edge.conversation("c", "Things", false).await;
    edge.start(&fake).await;
    let start = "mutation($input: StartTaskInput!) { startTask(input: $input) { taskId } }";
    edge.graphql(start, json!({"input": {"query": "what can you do?", "model": MODEL, "conversationId": "c"}}), &[]).await;
    edge.idle().await;

    let request = fake.requests().into_iter().nth(1).expect("the model saw the run's result");
    let result = request["messages"].as_array().unwrap().iter().find(|m| m["role"] == "tool").unwrap()["content"].as_str().unwrap().to_string();
    let lines: Vec<&str> = result.lines().collect();
    let link = std::fs::canonicalize(edge.work_dir()).unwrap().join("bin").join("jarvis");
    assert_eq!(lines[0], link.display().to_string(), "{result}");
    assert_eq!(std::fs::read_link(&link).unwrap(), std::fs::canonicalize(env!("CARGO_BIN_EXE_jarvis-edge")).unwrap());
    assert_eq!(lines[1], "jarvis — the platform's commands. `jarvis help <category>` shows each one's arguments.");
    assert_eq!(lines[2], "This conversation does not belong to a project — project memory is unavailable.");
    assert_eq!(lines[3], "[]", "{result}");
    assert!(lines[4].starts_with("jarvis jobs — "), "{result}");
}

#[test]
fn the_server_links_jarvis_at_start_and_follows_a_moved_binary() {
    let dir = std::env::temp_dir().join(format!("jarvis-link-test-{}", uuid::Uuid::new_v4()));
    let link = dir.join("bin").join("jarvis");
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    // A stale link, as a binary that has moved since would leave it.
    std::os::unix::fs::symlink("/nonexistent/jarvis-edge", &link).unwrap();
    let exe = std::fs::canonicalize(env!("CARGO_BIN_EXE_jarvis-edge")).unwrap();
    let mut server = Command::new(&exe)
        .env("WORK_DIR", &dir)
        .env("HOME", &dir)
        .env_remove("DATABASE_URL")
        .env("JARVIS_EDGE_BIND", "127.0.0.1:0")
        .env("JARVIS_EDGE_LOG", "error")
        .current_dir(&dir)
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    for _ in 0..200 {
        if std::fs::read_link(&link).is_ok_and(|to| to == exe) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = server.kill();
    let _ = server.wait();
    assert_eq!(std::fs::read_link(&link).unwrap(), exe);
    let out = Command::new(&link).arg("help").env("JARVIS_API_URL", "http://127.0.0.1:9/graphql").output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("jarvis — the platform's commands."), "{out:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
