//! Every function's body. Reads and writes alike go through the server's
//! GraphQL (`client.rs`) — writes so their side effects fire (the scheduler
//! reloading an automation, board dispatch, approval gating, validation),
//! reads so the CLI never opens the database. `jobs` is local process
//! management (`jobs.rs`).
//!
//! Records keep the keys `import jarvis` returned (snake_case, raw ids);
//! timestamps are the API's ISO form.

use std::time::Duration;

use serde_json::{Map, Value, json};

use super::Ctx;
use super::args::Bound;
use super::client::{gid, raw_id};
use super::jobs;

/// What a function returns: a record or list (printed as JSON), or text.
pub enum Out {
    Json(Value),
    Text(String),
    /// `{url: text}` pages: under `call` a JSON object, on the command line
    /// each text under a `=== <url> ===` line (JSON would escape every newline).
    Pages(Vec<(String, String)>),
}

type Done = Result<Out, String>;

/// How long an MCP tool may run on the server.
const MCP_CALL_TIMEOUT: f64 = 120.0;
/// Project memory is injected uncached into every call of every conversation
/// in the project; the cap forces a condense.
const PROJECT_MEMORY_CAP: usize = 24_000;
const RUN_PREVIEW: usize = 200;

pub async fn call(name: &str, ctx: &Ctx, b: &Bound) -> Done {
    match name {
        "search" => web_search(ctx, b).await,
        "read" => web_read(ctx, b).await,
        "read_many" => web_read_many(ctx, b).await,
        browser if browser.starts_with("browser_") => browser_act(ctx, &browser["browser_".len()..], b).await,
        "list_artifacts" => list_artifacts(ctx, b).await,
        "read_artifact" => read_artifact(ctx, b).await,
        "list_artifact_versions" => list_artifact_versions(ctx, b).await,
        "search_conversations" => search_conversations(ctx, b).await,
        "read_conversation" => read_conversation(ctx, b).await,
        "list_conversations" => list_conversations(ctx, b).await,
        "send_message" => send_message(ctx, b).await,
        "list_automations" => list_automations(ctx).await,
        "list_automation_runs" => list_automation_runs(ctx, b).await,
        "read_automation_run" => read_automation_run(ctx, b).await,
        "create_automation" => create_automation(ctx, b).await,
        "update_automation" => update_automation(ctx, b).await,
        "delete_automation" => delete(ctx, "deleteAutomation", "Automation", b.str("automation_id")).await,
        "list_tasks" => list_tasks(ctx, b).await,
        "create_task" => create_task(ctx, b).await,
        "list_workflows" => list_by_name(ctx, "workflows", "id name description", &[("id", "id"), ("name", "name"), ("description", "description")]).await,
        "read_workflow" => read_workflow(ctx, b).await,
        "create_workflow" => create_workflow(ctx, b).await,
        "update_workflow" => update(ctx, b, "workflow_id", "updateWorkflow", "Workflow", "WorkflowUpdateInput", "id name").await,
        "delete_workflow" => delete(ctx, "deleteWorkflow", "Workflow", b.str("workflow_id")).await,
        "list_skills" => {
            let keys = [("id", "id"), ("name", "name"), ("description", "description"), ("enabled", "enabled")];
            list_by_name(ctx, "skills", "id name description enabled", &keys).await
        }
        "use_skill" => use_skill(ctx, b).await,
        "create_skill" => create_skill(ctx, b).await,
        "update_skill" => update(ctx, b, "skill_id", "updateSkill", "Skill", "SkillUpdateInput", "id name").await,
        "delete_skill" => delete(ctx, "deleteSkill", "Skill", b.str("skill_id")).await,
        "search_memory" => search_memory(ctx, b).await,
        "update_memory" => update_memory(ctx, b).await,
        "forget_memory" => {
            let data = ctx.api.query("mutation($id: String!) { deleteMemory(id: $id) }", json!({"id": b.value("memory_id")})).await?;
            Ok(Out::Json(json!(crate::pyjson::truthy(&data["deleteMemory"]))))
        }
        "restore_memory" => {
            let q = "mutation($id: String!) { restoreMemory(id: $id) { id kind text } }";
            let data = ctx.api.query(q, json!({"id": b.value("memory_id")})).await?;
            Ok(Out::Json(data["restoreMemory"].clone()))
        }
        "project_memory" => project_memory(ctx, b).await,
        "mcp_servers" => {
            let data = ctx.api.query("{ mcpServers { name transport loadMode toolCount } }", json!({})).await?;
            Ok(Out::Json(data["mcpServers"].clone()))
        }
        "mcp_tools" => {
            let q = "query($s: String) { mcpTools(server: $s) { name server description } }";
            let data = ctx.api.query(q, json!({"s": b.str("server").filter(|s| !s.is_empty())})).await?;
            Ok(Out::Json(data["mcpTools"].clone()))
        }
        "mcp_help" => mcp_help(ctx, b).await,
        "mcp_call" => mcp_call(ctx, b).await,
        "start_job" => jobs::start(&b.str("command").unwrap_or_default(), b.str("name").as_deref(), ctx.conversation.as_deref()).map(Out::Json),
        "job" => jobs::job(&b.str("job_id").unwrap_or_default(), b.int("lines")).map(Out::Json),
        "stop_job" => jobs::stop(&b.str("job_id").unwrap_or_default(), b.float("grace")).map(Out::Json),
        "list_jobs" => jobs::list(b.bool("all_conversations"), ctx.conversation.as_deref()).map(Out::Json),
        other => Err(format!("jarvis.{other} has no body")),
    }
}

/// `a_b_c` → `aBC`'s camelCase, as `_camel` made GraphQL input keys.
fn camel(key: &str) -> String {
    let mut parts = key.split('_');
    let mut out = parts.next().unwrap_or_default().to_string();
    for p in parts {
        let mut chars = p.chars();
        if let Some(first) = chars.next() {
            out.extend(first.to_uppercase());
            out.push_str(&chars.as_str().to_lowercase());
        }
    }
    out
}

/// snake_case fields → a GraphQL input, Nones dropped (`_camel`).
fn input(fields: &Map<String, Value>) -> Value {
    Value::Object(fields.iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (camel(k), v.clone())).collect())
}

/// `{"camelKey": v}` rows → the keys given, in their order; `id` raw.
fn pick(row: &Value, keys: &[(&str, &str)]) -> Value {
    let mut out = Map::new();
    for (snake, field) in keys {
        let v = row.get(*field).cloned().unwrap_or(Value::Null);
        out.insert((*snake).into(), if *field == "id" { raw_id(&v) } else { v });
    }
    Value::Object(out)
}

fn rows(data: &Value) -> Vec<Value> {
    data.as_array().cloned().unwrap_or_default()
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

// ── The web ─────────────────────────────────────────────────────────────────

/// Searches try up to three providers, 20 s each.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(90);

/// A read may download, extract, drive the browser — and wait on a human
/// clearing a challenge there, as long as any approval waits.
fn read_timeout() -> Duration {
    super::gate_timeout() + Duration::from_secs(300)
}

async fn web_search(ctx: &Ctx, b: &Bound) -> Done {
    let q = "query($q: String!, $n: Int!) { webSearch(query: $q, maxResults: $n) { title url snippet } }";
    let data = ctx.api.query_for(q, json!({"q": b.value("query"), "n": b.int("max_results")}), SEARCH_TIMEOUT).await?;
    Ok(Out::Json(data["webSearch"].clone()))
}

fn read_args(b: &Bound) -> Value {
    json!({"m": b.int("max_chars"), "o": b.int("offset"), "b": b.bool("browser"), "f": b.bool("fresh")})
}

async fn web_read(ctx: &Ctx, b: &Bound) -> Done {
    let q = "mutation($u: String!, $m: Int!, $o: Int!, $b: Boolean!, $f: Boolean!) { \
             webRead(url: $u, maxChars: $m, offset: $o, browser: $b, fresh: $f) }";
    let mut vars = read_args(b);
    vars["u"] = b.value("url").clone();
    let data = ctx.api.query_for(q, vars, read_timeout()).await?;
    Ok(Out::Text(text(&data["webRead"]).to_string()))
}

async fn web_read_many(ctx: &Ctx, b: &Bound) -> Done {
    let q = "mutation($u: [String!]!, $m: Int!, $o: Int!, $b: Boolean!, $f: Boolean!) { \
             webReadMany(urls: $u, maxChars: $m, offset: $o, browser: $b, fresh: $f) { url text } }";
    let mut vars = read_args(b);
    vars["u"] = b.value("urls").clone();
    let data = ctx.api.query_for(q, vars, read_timeout()).await?;
    let pages = rows(&data["webReadMany"]).iter().map(|p| (text(&p["url"]).to_string(), text(&p["text"]).to_string())).collect();
    Ok(Out::Pages(pages))
}

// ── The browser ─────────────────────────────────────────────────────────────

/// `jarvis browser <verb>`: the server drives the tab (`browserAct`); a
/// screenshot comes back as bytes, written here under `$JARVIS_OUT` so the
/// `run` tool shows it to the model.
async fn browser_act(ctx: &Ctx, action: &str, b: &Bound) -> Done {
    let q = "mutation($a: String!, $x: JSON) { browserAct(action: $a, args: $x) { text image mimeType } }";
    let vars = json!({"a": action, "x": Value::Object(b.args.clone())});
    // A goto may wait on a human clearing a challenge, or its turn behind a read that does.
    let data = ctx.api.query_for(q, vars, read_timeout()).await.map_err(|e| e.strip_prefix("GraphQL error: ").map(str::to_string).unwrap_or(e))?;
    let acted = &data["browserAct"];
    let said = text(&acted["text"]).to_string();
    let Some(image) = acted["image"].as_str() else { return Ok(Out::Text(said)) };
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD.decode(image).map_err(|e| format!("the screenshot came back garbled: {e}"))?;
    let ext = if text(&acted["mimeType"]) == "image/jpeg" { "jpg" } else { "png" };
    let path = screenshot_path(ext)?;
    std::fs::write(&path, bytes).map_err(|e| format!("could not write {}: {e}", path.display()))?;
    // Relative to where the command runs when it is under it (paths compared as the disk has them: /var is /private/var on macOS).
    let real = |p: &std::path::Path| std::fs::canonicalize(p).ok();
    let shown = std::env::current_dir()
        .ok()
        .and_then(|cwd| Some((real(&cwd)?, real(&path)?)))
        .and_then(|(cwd, at)| at.strip_prefix(cwd).ok().map(|p| p.display().to_string()));
    Ok(Out::Text(format!("Saved {} — {said}", shown.unwrap_or_else(|| path.display().to_string()))))
}

/// `$JARVIS_OUT/browser-<n>.<ext>` (the current directory outside a `run`
/// command), `n` one past the highest there.
fn screenshot_path(ext: &str) -> Result<std::path::PathBuf, String> {
    let dir = std::env::var_os("JARVIS_OUT").filter(|d| !d.is_empty()).map(std::path::PathBuf::from).unwrap_or_else(|| ".".into());
    std::fs::create_dir_all(&dir).map_err(|e| format!("could not make {}: {e}", dir.display()))?;
    let taken = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.strip_prefix("browser-")?.split('.').next()?.parse::<u64>().ok()
        })
        .max()
        .unwrap_or(0);
    Ok(dir.join(format!("browser-{}.{ext}", taken + 1)))
}

// ── Artifacts ───────────────────────────────────────────────────────────────

async fn list_artifacts(ctx: &Ctx, b: &Bound) -> Done {
    let all = b.bool("all_conversations");
    if !all && ctx.conversation.is_none() {
        return Ok(Out::Json(json!([])));
    }
    let q = "query($c: String) { artifacts(conversationId: $c) { id title conversationId updatedAt versions { version } } }";
    let data = ctx.api.query(q, json!({"c": if all { None } else { ctx.conversation.clone() }})).await?;
    let out: Vec<Value> = rows(&data["artifacts"])
        .iter()
        .map(|a| {
            let versions = rows(&a["versions"]).iter().filter_map(|v| v["version"].as_i64()).max().unwrap_or(0);
            let mut row = pick(a, &[("id", "id"), ("title", "title"), ("conversation_id", "conversationId"), ("updated_at", "updatedAt")]);
            row["versions"] = json!(versions);
            row
        })
        .collect();
    Ok(Out::Json(Value::Array(out)))
}

async fn read_artifact(ctx: &Ctx, b: &Bound) -> Done {
    let id = b.str("artifact_id").unwrap_or_default();
    let missing = |filename: &Value| !std::path::Path::new(text(filename)).exists();
    match b.value("version").as_i64() {
        None => {
            let q = "query($id: ID!) { artifact(id: $id) { filename content } }";
            let data = ctx.api.query(q, json!({"id": gid("Artifact", &id)})).await?;
            let art = &data["artifact"];
            if art.is_null() {
                return Err(format!("Artifact not found: {id}"));
            }
            if text(&art["content"]).is_empty() && missing(&art["filename"]) {
                return Err(format!("Artifact file missing on disk: {id}"));
            }
            Ok(Out::Text(text(&art["content"]).into()))
        }
        Some(version) => {
            let q = "query($id: ID!, $a: String!) { artifact(id: $id) { id } artifactVersions(artifactId: $a) { version filename content } }";
            let data = ctx.api.query(q, json!({"id": gid("Artifact", &id), "a": id})).await?;
            if data["artifact"].is_null() {
                return Err(format!("Artifact not found: {id}"));
            }
            let versions = rows(&data["artifactVersions"]);
            let Some(v) = versions.iter().find(|v| v["version"].as_i64() == Some(version)) else {
                return Err(format!("Artifact version {version} not found for {id}"));
            };
            if text(&v["content"]).is_empty() && missing(&v["filename"]) {
                return Err(format!("Artifact version file missing: {id} v{version}"));
            }
            Ok(Out::Text(text(&v["content"]).into()))
        }
    }
}

async fn list_artifact_versions(ctx: &Ctx, b: &Bound) -> Done {
    let q = "query($a: String!) { artifactVersions(artifactId: $a) { version title createdAt } }";
    let data = ctx.api.query(q, json!({"a": b.value("artifact_id")})).await?;
    let keys = [("version", "version"), ("title", "title"), ("created_at", "createdAt")];
    Ok(Out::Json(Value::Array(rows(&data["artifactVersions"]).iter().map(|r| pick(r, &keys)).collect())))
}

// ── Conversations ───────────────────────────────────────────────────────────

async fn search_conversations(ctx: &Ctx, b: &Bound) -> Done {
    let q = "query($q: String!, $p: String, $s: String, $n: Int!, $x: String) { \
             searchConversations(query: $q, projectId: $p, surface: $s, limit: $n, excludeId: $x) \
             { conversationId title surface projectId snippet lastMatchAt matches matched } }";
    let project = if b.bool("project_only") { ctx.project.clone() } else { None };
    let vars = json!({"q": b.value("query"), "p": project, "s": b.value("surface"), "n": b.int("limit"), "x": ctx.conversation});
    let data = ctx.api.query(q, vars).await?;
    let keys = [
        ("conversation_id", "conversationId"),
        ("title", "title"),
        ("surface", "surface"),
        ("project_id", "projectId"),
        ("snippet", "snippet"),
        ("last_match_at", "lastMatchAt"),
        ("matches", "matches"),
        ("matched", "matched"),
    ];
    Ok(Out::Json(Value::Array(rows(&data["searchConversations"]).iter().map(|r| pick(r, &keys)).collect())))
}

async fn read_conversation(ctx: &Ctx, b: &Bound) -> Done {
    let target = b.str("conversation_id").filter(|c| !c.is_empty()).or_else(|| ctx.conversation.clone());
    let Some(target) = target else { return Err("No conversation scope — pass a conversation_id.".into()) };
    let q = "query($id: ID!, $n: Int!) { conversation(id: $id) { title surface projectId createdAt messageCount \
             messages(last: $n) { edges { node { role content status createdAt } } } } }";
    let data = ctx.api.query(q, json!({"id": gid("Conversation", &target), "n": b.int("limit").max(1)})).await?;
    let conv = &data["conversation"];
    if conv.is_null() {
        return Err(format!("Conversation not found: {target}"));
    }
    let max_chars = b.int("max_chars").max(0) as usize;
    let messages: Vec<Value> = rows(&conv["messages"]["edges"])
        .iter()
        .map(|e| {
            let m = &e["node"];
            let content = text(&m["content"]);
            let cut = crate::pystr::prefix(content, max_chars);
            let truncated = cut.len() < content.len();
            json!({
                "role": m["role"],
                "content": format!("{cut}{}", if truncated { "… [truncated]" } else { "" }),
                "status": m["status"],
                "created_at": m["createdAt"],
            })
        })
        .collect();
    Ok(Out::Json(json!({
        "conversation_id": target,
        "title": conv["title"],
        "surface": conv["surface"],
        "project_id": conv["projectId"],
        "created_at": conv["createdAt"],
        "total_messages": conv["messageCount"],
        "messages": messages,
    })))
}

async fn list_conversations(ctx: &Ctx, b: &Bound) -> Done {
    let Some(project) = &ctx.project else {
        return Err("list_conversations only works inside a project. \
                    Use search_conversations(query) to find a past chat by what it says."
            .into());
    };
    let q = "query($id: ID!) { project(id: $id) { conversations { id title surface ephemeral projectId createdAt messageCount lastActiveAt } } }";
    let data = ctx.api.query(q, json!({"id": gid("Project", project)})).await?;
    // Project members are web conversations; incognito ones are never listed.
    let mut members: Vec<Value> =
        rows(&data["project"]["conversations"]).into_iter().filter(|c| c["surface"] == "web" && c["ephemeral"] != true).collect();
    members.sort_by(|a, b| text(&b["lastActiveAt"]).cmp(text(&a["lastActiveAt"])));
    let out: Vec<Value> = members
        .iter()
        .take(b.int("limit").max(1) as usize)
        .map(|c| {
            let messages = c["messageCount"].as_i64().unwrap_or(0);
            json!({
                "conversation_id": raw_id(&c["id"]),
                "title": c["title"],
                "surface": c["surface"],
                "project_id": c["projectId"],
                "created_at": c["createdAt"],
                "messages": messages,
                "last_message_at": if messages > 0 { c["lastActiveAt"].clone() } else { Value::Null },
            })
        })
        .collect();
    Ok(Out::Json(Value::Array(out)))
}

async fn send_message(ctx: &Ctx, b: &Bound) -> Done {
    let q = "mutation($c: String!, $m: String!) { sendToConversation(conversationId: $c, message: $m) { taskId conversationId queued } }";
    let data = ctx.api.query(q, json!({"c": b.value("conversation_id"), "m": b.value("message")})).await?;
    let sent = &data["sendToConversation"];
    Ok(Out::Json(json!({"conversation_id": sent["conversationId"], "task_id": sent["taskId"], "queued": sent["queued"]})))
}

// ── Board ───────────────────────────────────────────────────────────────────

async fn list_tasks(ctx: &Ctx, b: &Bound) -> Done {
    let status = b.str("status").filter(|s| !s.is_empty());
    let q = "query($a: Boolean!) { boardTasks(includeArchived: $a) { id title status priority blockedReason blockedKind summary createdAt updatedAt } }";
    let data = ctx.api.query(q, json!({"a": status.is_some()})).await?;
    let keys = [
        ("id", "id"),
        ("title", "title"),
        ("status", "status"),
        ("priority", "priority"),
        ("blocked_reason", "blockedReason"),
        ("blocked_kind", "blockedKind"),
        ("summary", "summary"),
        ("created_at", "createdAt"),
        ("updated_at", "updatedAt"),
    ];
    let out = rows(&data["boardTasks"])
        .iter()
        .filter(|t| status.as_deref().is_none_or(|s| t["status"] == s))
        .map(|t| pick(t, &keys))
        .collect();
    Ok(Out::Json(Value::Array(out)))
}

async fn create_task(ctx: &Ctx, b: &Bound) -> Done {
    let depends: Vec<String> =
        b.value("depends_on").as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
    let decompose = b.bool("decompose");
    if decompose && !depends.is_empty() {
        return Err("decompose cannot be combined with depends_on".into());
    }
    let parents: Vec<String> = depends.iter().map(|p| gid("BoardTask", p)).collect();
    let mut fields = Map::new();
    fields.insert("title".into(), b.value("title").clone());
    fields.insert("body".into(), b.value("body").clone());
    fields.insert("priority".into(), b.value("priority").clone());
    fields.insert("parent_ids".into(), if parents.is_empty() { Value::Null } else { json!(parents) });
    fields.insert("model".into(), b.value("model").clone());
    fields.insert("skill".into(), b.value("skill").clone());
    fields.insert("start".into(), json!(!decompose && b.bool("start")));
    let q = "mutation($input: BoardTaskInput!) { createBoardTask(input: $input) { id title status } }";
    let data = ctx.api.query(q, json!({"input": input(&fields)})).await?;
    let task = data["createBoardTask"].clone();
    if decompose {
        let q = "mutation($id: ID!) { decomposeBoardTask(id: $id) { id title } }";
        ctx.api.query(q, json!({"id": task["id"]})).await?;
    }
    Ok(Out::Json(task))
}

// ── Automations ─────────────────────────────────────────────────────────────

async fn list_automations(ctx: &Ctx) -> Done {
    let keys = [
        ("id", "id"),
        ("name", "name"),
        ("description", "description"),
        ("input_type", "inputType"),
        ("schedule", "schedule"),
        ("enabled", "enabled"),
        ("stateful", "stateful"),
    ];
    list_by_name(ctx, "automations", "id name description inputType schedule enabled stateful", &keys).await
}

/// Every row of a list query, sorted by name (`ORDER BY name`).
async fn list_by_name(ctx: &Ctx, field: &str, selection: &str, keys: &[(&str, &str)]) -> Done {
    let data = ctx.api.query(&format!("{{ {field} {{ {selection} }} }}"), json!({})).await?;
    let mut out: Vec<Value> = rows(&data[field]).iter().map(|r| pick(r, keys)).collect();
    out.sort_by(|a, b| text(&a["name"]).cmp(text(&b["name"])));
    Ok(Out::Json(Value::Array(out)))
}

const RUN_FIELDS: &str = "id automationId status triggeredBy startedAt finishedAt output error";

/// A run as the SDK gave it, its automation's name beside its id.
fn run_row(run: &Value, automation: &Value) -> Map<String, Value> {
    let Value::Object(mut row) = pick(
        run,
        &[
            ("id", "id"),
            ("automation_id", "automationId"),
            ("automation", "-"),
            ("status", "status"),
            ("triggered_by", "triggeredBy"),
            ("started_at", "startedAt"),
            ("finished_at", "finishedAt"),
            ("output", "output"),
            ("error", "error"),
        ],
    ) else {
        unreachable!()
    };
    row.insert("automation".into(), automation.clone());
    row
}

async fn list_automation_runs(ctx: &Ctx, b: &Bound) -> Done {
    let mut runs: Vec<Map<String, Value>> = vec![];
    if let Some(id) = b.str("automation_id") {
        let q = format!("query($id: ID!) {{ automation(id: $id) {{ name }} automationRuns(automationId: $id) {{ {RUN_FIELDS} }} }}");
        let data = ctx.api.query(&q, json!({"id": gid("Automation", &id)})).await?;
        if data["automation"].is_null() {
            return Err(format!("Automation not found: {id}"));
        }
        runs.extend(rows(&data["automationRuns"]).iter().map(|r| run_row(r, &data["automation"]["name"])));
    } else {
        let data = ctx.api.query("{ automations { id name } }", json!({})).await?;
        let automations = rows(&data["automations"]);
        if !automations.is_empty() {
            // One request: each automation's runs under an alias.
            let fields: Vec<String> = automations
                .iter()
                .enumerate()
                .map(|(i, a)| format!("a{i}: automationRuns(automationId: {}) {{ {RUN_FIELDS} }}", a["id"]))
                .collect();
            let data = ctx.api.query(&format!("{{ {} }}", fields.join(" ")), json!({})).await?;
            for (i, a) in automations.iter().enumerate() {
                runs.extend(rows(&data[format!("a{i}")]).iter().map(|r| run_row(r, &a["name"])));
            }
            runs.sort_by(|x, y| text(&y["started_at"]).cmp(text(&x["started_at"])));
        }
    }
    let out: Vec<Value> = runs
        .into_iter()
        .take(b.int("limit").max(1) as usize)
        .map(|mut run| {
            let (output, error) = (run.shift_remove("output").unwrap_or_default(), run.shift_remove("error").unwrap_or_default());
            let body = [text(&output), text(&error)].into_iter().find(|t| !t.is_empty()).unwrap_or("");
            let body = crate::pystr::strip(body);
            let cut = crate::pystr::prefix(body, RUN_PREVIEW);
            run.insert("preview".into(), json!(format!("{cut}{}", if cut.len() < body.len() { "…" } else { "" })));
            Value::Object(run)
        })
        .collect();
    Ok(Out::Json(Value::Array(out)))
}

async fn read_automation_run(ctx: &Ctx, b: &Bound) -> Done {
    let id = b.str("run_id").unwrap_or_default();
    let q = format!("query($id: ID!) {{ node(id: $id) {{ ... on AutomationRun {{ {RUN_FIELDS} }} }} }}");
    let not_found = || format!("Automation run not found: {id}");
    let data = ctx.api.query(&q, json!({"id": gid("AutomationRun", &id)})).await.map_err(|_| not_found())?;
    let run = &data["node"];
    if run.is_null() || run.get("status").is_none() {
        return Err(not_found());
    }
    let q = "query($id: ID!) { automation(id: $id) { name } }";
    let automation = ctx.api.query(q, json!({"id": gid("Automation", text(&run["automationId"]))})).await?;
    Ok(Out::Json(Value::Object(run_row(run, &automation["automation"]["name"]))))
}

const AUTOMATION_FIELDS: [&str; 13] = [
    "name",
    "input_type",
    "prompt_text",
    "schedule",
    "model",
    "code_text",
    "webhook_url",
    "webhook_method",
    "webhook_headers",
    "webhook_body",
    "description",
    "enabled",
    "stateful",
];

async fn create_automation(ctx: &Ctx, b: &Bound) -> Done {
    let fields: Map<String, Value> = AUTOMATION_FIELDS.iter().map(|k| (k.to_string(), b.value(k).clone())).collect();
    let q = "mutation($input: AutomationInput!) { createAutomation(input: $input) { id name inputType schedule enabled } }";
    let data = ctx.api.query(q, json!({"input": input(&fields)})).await?;
    Ok(Out::Json(data["createAutomation"].clone()))
}

async fn update_automation(ctx: &Ctx, b: &Bound) -> Done {
    // The mutation takes a whole AutomationInput: the current values, merged
    // with what changes.
    let id = b.str("automation_id").unwrap_or_default();
    let selection: Vec<String> = AUTOMATION_FIELDS.iter().map(|k| camel(k)).collect();
    let q = format!("query($id: ID!) {{ automation(id: $id) {{ {} }} }}", selection.join(" "));
    let data = ctx.api.query(&q, json!({"id": gid("Automation", &id)})).await?;
    let current = &data["automation"];
    if current.is_null() {
        return Err(format!("Automation not found: {id}"));
    }
    let mut merged: Map<String, Value> = AUTOMATION_FIELDS.iter().map(|k| (k.to_string(), current[camel(k)].clone())).collect();
    for (k, v) in &b.rest {
        merged.insert(k.clone(), v.clone());
    }
    for flag in ["enabled", "stateful"] {
        let on = crate::pyjson::truthy(&merged[flag]);
        merged.insert(flag.into(), json!(on));
    }
    let q = "mutation($id: ID!, $input: AutomationInput!) { updateAutomation(id: $id, input: $input) { id name schedule enabled } }";
    let data = ctx.api.query(q, json!({"id": gid("Automation", &id), "input": input(&merged)})).await?;
    Ok(Out::Json(data["updateAutomation"].clone()))
}

/// `delete<Type>(id)`: true when it was deleted.
async fn delete(ctx: &Ctx, mutation: &str, type_name: &str, id: Option<String>) -> Done {
    let q = format!("mutation($id: ID!) {{ {mutation}(id: $id) }}");
    let data = ctx.api.query(&q, json!({"id": gid(type_name, &id.unwrap_or_default())})).await?;
    Ok(Out::Json(json!(crate::pyjson::truthy(&data[mutation]))))
}

/// `update<Type>(id, input)` with only the fields given.
async fn update(ctx: &Ctx, b: &Bound, id_arg: &str, mutation: &str, type_name: &str, input_type: &str, selection: &str) -> Done {
    let id = b.str(id_arg).unwrap_or_default();
    let q = format!("mutation($id: ID!, $input: {input_type}!) {{ {mutation}(id: $id, input: $input) {{ {selection} }} }}");
    let data = ctx.api.query(&q, json!({"id": gid(type_name, &id), "input": input(&b.rest)})).await?;
    Ok(Out::Json(data[mutation].clone()))
}

// ── Workflows ───────────────────────────────────────────────────────────────

async fn read_workflow(ctx: &Ctx, b: &Bound) -> Done {
    let id = b.str("workflow_id").unwrap_or_default();
    let q = "query($id: ID!) { workflow(id: $id) { id name description definition } }";
    let data = ctx.api.query(q, json!({"id": gid("Workflow", &id)})).await?;
    if data["workflow"].is_null() {
        return Err(format!("Workflow not found: {id}"));
    }
    Ok(Out::Json(pick(&data["workflow"], &[("id", "id"), ("name", "name"), ("description", "description"), ("definition", "definition")])))
}

async fn create_workflow(ctx: &Ctx, b: &Bound) -> Done {
    let fields: Map<String, Value> =
        ["name", "definition", "description"].iter().map(|k| (k.to_string(), b.value(k).clone())).collect();
    let q = "mutation($input: WorkflowCreateInput!) { createWorkflow(input: $input) { id name } }";
    let data = ctx.api.query(q, json!({"input": input(&fields)})).await?;
    Ok(Out::Json(data["createWorkflow"].clone()))
}

// ── Skills ──────────────────────────────────────────────────────────────────

async fn use_skill(ctx: &Ctx, b: &Bound) -> Done {
    let name = b.str("name").unwrap_or_default();
    let data = ctx.api.query("{ skills { name body } }", json!({})).await?;
    match rows(&data["skills"]).iter().find(|s| s["name"] == name.as_str()) {
        Some(skill) => Ok(Out::Text(text(&skill["body"]).into())),
        None => Err(format!("Skill not found: {name}. Use `jarvis skills list` to see them.")),
    }
}

async fn create_skill(ctx: &Ctx, b: &Bound) -> Done {
    let fields: Map<String, Value> =
        ["name", "description", "body", "enabled"].iter().map(|k| (k.to_string(), b.value(k).clone())).collect();
    let q = "mutation($input: SkillCreateInput!) { createSkill(input: $input) { id name } }";
    let data = ctx.api.query(q, json!({"input": input(&fields)})).await?;
    Ok(Out::Json(data["createSkill"].clone()))
}

// ── Memory ──────────────────────────────────────────────────────────────────

async fn search_memory(ctx: &Ctx, b: &Bound) -> Done {
    let q = "query($q: String!, $k: Int!, $a: Boolean!) { searchMemory(query: $q, k: $k, includeArchived: $a) { id text topic score } }";
    let data = ctx.api.query(q, json!({"q": b.value("query"), "k": b.int("k"), "a": b.bool("include_archived")})).await?;
    Ok(Out::Json(data["searchMemory"].clone()))
}

async fn update_memory(ctx: &Ctx, b: &Bound) -> Done {
    let q = "mutation($id: String!, $text: String!, $kind: String, $topic: String) { \
             updateMemoryItem(id: $id, text: $text, kind: $kind, topic: $topic) { id kind topic text } }";
    let vars = json!({"id": b.value("memory_id"), "text": b.value("text"), "kind": b.value("kind"), "topic": b.value("topic")});
    let data = ctx.api.query(q, vars).await?;
    Ok(Out::Json(data["updateMemoryItem"].clone()))
}

async fn project_memory(ctx: &Ctx, b: &Bound) -> Done {
    let Some(project) = &ctx.project else {
        return Ok(Out::Text("This conversation does not belong to a project — project memory is unavailable.".into()));
    };
    let data = ctx.api.query("query($id: ID!) { project(id: $id) { memory } }", json!({"id": gid("Project", project)})).await?;
    let current = text(&data["project"]["memory"]).to_string();
    let action = b.str("action").unwrap_or_default();
    if action == "read" {
        return Ok(Out::Text(if current.is_empty() { "(project memory is empty)".into() } else { current }));
    }
    if action != "append" && action != "write" {
        return Err(format!("unknown action {}; use read, append, or write", crate::pyjson::repr_str(&action)));
    }
    let content = b.str("content").unwrap_or_default();
    if content.is_empty() {
        return Err(format!("{action} requires content"));
    }
    let mut note = String::new();
    let new = if action == "append" {
        // Already-said lines (near-matches too) are dropped, as the server's
        // consolidation merge drops them (`consolidate/dedupe.rs`).
        let (addition, dropped) = crate::consolidate::dedupe::dedupe_against(&current, &content);
        if addition.is_empty() {
            return Ok(Out::Text(format!(
                "Nothing appended — all {dropped} line(s) are already in project memory. Read it before writing."
            )));
        }
        if dropped > 0 {
            note = format!("; {dropped} duplicate line(s) dropped");
        }
        crate::pystr::strip(&format!("{}\n\n{addition}", current.trim_end_matches(crate::pystr::is_space))).to_string()
    } else {
        crate::pystr::strip(&content).to_string()
    };
    let size = crate::pystr::len(&new);
    if size > PROJECT_MEMORY_CAP {
        return Err(format!(
            "project memory would be {size} chars, over the {PROJECT_MEMORY_CAP} cap. Read it, condense it, and call \
             project_memory(action=\"write\", content=<condensed>) instead."
        ));
    }
    let q = "mutation($id: ID!, $input: ProjectUpdateInput!) { updateProject(id: $id, input: $input) { id } }";
    ctx.api.query(q, json!({"id": gid("Project", project), "input": {"memory": new}})).await?;
    Ok(Out::Text(format!("Project memory updated ({size} chars{note}).")))
}

// ── MCP ─────────────────────────────────────────────────────────────────────

async fn mcp_help(ctx: &Ctx, b: &Bound) -> Done {
    let (server, tool) = (b.str("server").unwrap_or_default(), b.str("tool").unwrap_or_default());
    let q = "query($s: String) { mcpTools(server: $s) { name description inputSchema } }";
    let data = ctx.api.query(q, json!({"s": server})).await?;
    let tools = rows(&data["mcpTools"]);
    if let Some(entry) = tools.iter().find(|t| t["name"] == tool.as_str()) {
        let raw = text(&entry["inputSchema"]);
        let schema = serde_json::from_str::<Value>(raw).map_or_else(|_| raw.to_string(), |v| crate::pyjson::dumps_indent(&v, 2));
        return Ok(Out::Text(format!("{server}.{tool}\n\n{}\n\nArguments (JSON Schema):\n{schema}", text(&entry["description"]))));
    }
    let names: Vec<&str> = tools.iter().map(|t| text(&t["name"])).collect();
    let available = if names.is_empty() { "(none)".to_string() } else { names.join(", ") };
    Ok(Out::Text(format!(
        "No tool {} on MCP server {}. Available: {available}",
        crate::pyjson::repr_str(&tool),
        crate::pyjson::repr_str(&server)
    )))
}

async fn mcp_call(ctx: &Ctx, b: &Bound) -> Done {
    let (server, tool) = (b.str("server").unwrap_or_default(), b.str("tool").unwrap_or_default());
    let mut payload = b.value("args").as_object().cloned().unwrap_or_default();
    payload.extend(b.rest.clone());
    // A gated MCP tool blocks inside the resolver until a human answers, so
    // the client waits that long — only then: an ungated call that hangs
    // should still fail in seconds, not in half an hour.
    let mut wait = MCP_CALL_TIMEOUT + 15.0;
    if ctx.policy(&format!("mcp:{server}/{tool}")).1 {
        wait += super::gate_timeout().as_secs_f64();
    }
    let q = "mutation($server: String!, $tool: String!, $args: String!, $t: Float!) { \
             callMcpTool(server: $server, tool: $tool, argsJson: $args, timeoutSeconds: $t) { content isError } }";
    let vars = json!({"server": server, "tool": tool, "args": crate::pyjson::dumps(&Value::Object(payload)), "t": MCP_CALL_TIMEOUT});
    let data = ctx.api.query_for(q, vars, Duration::from_secs_f64(wait)).await?;
    let result = &data["callMcpTool"];
    let content = text(&result["content"]).to_string();
    Ok(Out::Text(if result["isError"] == true { format!("MCP tool error: {content}") } else { content }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inputs_are_camel_cased_without_nones() {
        let fields: Map<String, Value> =
            serde_json::from_value(json!({"input_type": "prompt", "prompt_text": null, "webhook_url": "u", "name": "n"})).unwrap();
        assert_eq!(input(&fields), json!({"inputType": "prompt", "webhookUrl": "u", "name": "n"}));
    }
}
