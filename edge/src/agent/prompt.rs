//! What the model sees around the history on each step — a port of
//! `model_request_node`'s context assembly in `core/agents.py`: the system
//! prompt, the cacheable segments (memory how-to and core memory, the skill
//! catalog, the on-demand MCP servers, the live browser, the project), and
//! the volatile tail (today's date, project memory, then the todo list or,
//! when `JARVIS_PLANNING_MODE` asks for it, the planning directive).
//!
//! What is retrieved for the request — relevant memories, a ranked skill
//! shortlist, earlier episodes, the lazy MCP servers, the browser — is
//! computed once per user message (`retrieved`), as Python's retrieval cache
//! does; the project is re-read on every step.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;
use sqlx::SqlitePool;

use super::retrieve::Recalled;
use crate::llm::shape::Segment;

/// The static system prompt: the agent's operating constraints, which is
/// where its safety rests (no runtime judge). Compiled in; its
/// `{{python}}…{{/python}}` and `{{no-python}}…{{/no-python}}` pieces are
/// kept or dropped by whether jarvis's Python runs (`system_prompt`).
const SYSTEM_PROMPT: &str = include_str!("../system_prompt.md");

/// The system prompt for this server: rendered once, since whether there is
/// Python is fixed per server — it stays the most stable part of the prompt.
pub fn system_prompt() -> &'static str {
    static RENDERED: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    RENDERED.get_or_init(|| with_python(SYSTEM_PROMPT, crate::config::python().usable).trim().to_string())
}

/// `text` with its `{{python}}…{{/python}}` pieces kept when `python`, its
/// `{{no-python}}…{{/no-python}}` ones otherwise — the markers dropped either way.
pub fn with_python(text: &str, python: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let next = [("{{python}}", "{{/python}}", python), ("{{no-python}}", "{{/no-python}}", !python)]
            .into_iter()
            .filter_map(|(open, close, keep)| rest.find(open).map(|at| (at, open, close, keep)))
            .min_by_key(|(at, ..)| *at);
        let Some((at, open, close, keep)) = next else {
            out.push_str(rest);
            return out;
        };
        out.push_str(&rest[..at]);
        let body = &rest[at + open.len()..];
        let end = body.find(close).unwrap_or(body.len());
        if keep {
            out.push_str(&body[..end]);
        }
        rest = body.get(end + close.len()..).unwrap_or("");
    }
}

/// Stability rank of a cacheable segment, lowest first (`_SEGMENT_STABILITY`).
fn stability(name: &str) -> u32 {
    match name {
        "memory_howto" => 0,
        "core_memory" => 1,
        "project_header" => 2,
        "project_instructions" => 3,
        "skills" => 4,
        "mcp_servers" => 5,
        "browser" => 6,
        _ => 50,
    }
}

/// Why the prompt couldn't be built; the run fails with it.
#[derive(Debug)]
pub struct Unbuilt(pub String);

pub struct Context {
    pub system: String,
    /// Cacheable, most stable first.
    pub segments: Vec<Segment>,
    /// The uncached tail, `\n\n`-joined.
    pub volatile: String,
}

/// `_compute_retrieval`: memory, skills, episodes, the lazy MCP servers,
/// then the browser, for the user message `query` is the text of.
pub async fn retrieved(
    pool: &SqlitePool,
    http: &reqwest::Client,
    query: &str,
    conversation_id: &str,
    mcp: &crate::mcp::Snapshot,
) -> Result<Vec<Segment>, Unbuilt> {
    let mut parts = memory(pool, http, query, conversation_id).await?;
    parts.extend(skills(pool, http, query).await?);
    if let Some(text) = super::retrieve::earlier_episodes(pool, http, conversation_id, query).await {
        parts.push(seg("earlier_in_conversation", text, false));
    }
    parts.extend(mcp_servers(mcp));
    if browser_live(pool, http).await {
        parts.push(seg("browser", browser_segment(), true));
    }
    Ok(parts)
}

/// The step's context around `retrieved`. `query` is the newest user turn's text.
pub async fn build(
    pool: &SqlitePool,
    query: &str,
    project_id: Option<&str>,
    todos: &[Value],
    retrieved: &[Segment],
) -> Result<Context, Unbuilt> {
    let system = system_prompt().to_string();

    // Retrieved, then project — the order Python concatenates them in
    // before sorting.
    let mut parts = retrieved.to_vec();
    parts.extend(project(pool, project_id).await?);

    let mut segments: Vec<Segment> = parts.iter().filter(|s| s.cacheable && !s.content.trim().is_empty()).cloned().collect();
    segments.sort_by_key(|s| stability(&s.name));
    let mut volatile = vec![today(pool).await];
    volatile.extend(parts.into_iter().filter(|s| !s.cacheable && !s.content.trim().is_empty()).map(|s| s.content));
    let todos = crate::agent::tools::normalise_todos(todos);
    if !todos.is_empty() {
        let lines: Vec<String> = todos
            .iter()
            .map(|t| {
                let glyph = match t["status"].as_str() {
                    Some("in_progress") => "[~]",
                    Some("done") => "[x]",
                    _ => "[ ]",
                };
                format!("{glyph} {}", t["text"].as_str().unwrap_or_default())
            })
            .collect();
        volatile.push(format!("## Current Tasks\n\n{}", lines.join("\n")));
    } else if let Some(directive) = planning_directive(query) {
        volatile.push(directive);
    }
    Ok(Context { system, segments, volatile: volatile.join("\n\n") })
}

/// A sub-agent's context: its prompt, the instructions of the project it
/// works in, and the date. No memory, skills or project memory — its task
/// says what it needs.
pub async fn for_subagent(pool: &SqlitePool, system: &str, project_id: Option<&str>) -> Result<Context, Unbuilt> {
    let mut segments = vec![];
    if let Some(project_id) = project_id {
        let row: Option<(String, String)> =
            db(sqlx::query_as("SELECT name, instructions FROM projects WHERE id = ?").bind(project_id).fetch_optional(pool).await)?;
        if let Some((name, instructions)) = row.filter(|(_, i)| !py_strip(i).is_empty()) {
            let content = format!(
                "## Project: {name}\n\nThe work you were given is part of this project. Its instructions apply to \
                 what you do:\n\n{}",
                py_strip(&instructions)
            );
            segments.push(seg("project_instructions", content, true));
        }
    }
    Ok(Context { system: system.to_string(), segments, volatile: today(pool).await })
}

/// The date, in the zone the schedules are read in — so the model needn't
/// spend a tool call finding out. The day only: it changes the tail once a
/// day, not on every call.
async fn today(pool: &SqlitePool) -> String {
    let tz = crate::schedule::resolve_tz(pool).await;
    let now = chrono::Utc::now().with_timezone(&tz);
    format!("## Today\n\n{} ({tz})", now.format("%A, %-d %B %Y"))
}

fn seg(name: &str, content: impl Into<String>, cacheable: bool) -> Segment {
    Segment { name: name.into(), content: content.into(), cacheable }
}

fn db<T>(r: sqlx::Result<T>) -> Result<T, Unbuilt> {
    r.map_err(|e| Unbuilt(format!("reading the prompt's context: {e}")))
}

// ── memory ──────────────────────────────────────────────────────────────────

const MEMORY_HOWTO: &str = "## Memory\n\nYou have long-term memory that persists across conversations. When the user \
shares something durable — a preference, an ongoing project, a key fact about them or their work — save it with \
`remember(text)`; skip transient, conversation-only details. The most relevant memories are injected below \
automatically; run `jarvis memory search \"<query>\"` to dig for something specific that hasn't surfaced. \
When the user corrects or contradicts a memory, or asks you to forget one, fix it right away with \
`jarvis memory update <id> \"<text>\"` or `jarvis memory forget <id>` — each memory shows its id.";

/// `load_core`'s cap on the always-on memory text.
const CORE_MAX_CHARS: usize = 2000;

/// `_memory_volatile_parts`, with an embedder configured — which Python
/// always has (Gemini with a key, else Ollama's).
async fn memory(pool: &SqlitePool, http: &reqwest::Client, query: &str, conversation_id: &str) -> Result<Vec<Segment>, Unbuilt> {
    let mut parts = vec![seg("memory_howto", MEMORY_HOWTO, true)];
    let core: Vec<(String, String, Option<String>, Option<String>)> = db(sqlx::query_as(
        "SELECT id, text, last_confirmed_at, topic FROM memories WHERE kind = 'core' AND archived_at IS NULL \
         ORDER BY updated_at DESC",
    )
    .fetch_all(pool)
    .await)?;
    let core: Vec<Recalled> =
        core.into_iter().map(|(id, text, confirmed, topic)| Recalled { id, text, confirmed, topic }).collect();
    let text = core_text(&core);
    if !text.is_empty() {
        parts.push(seg("core_memory", format!("## Agent Memory\n\n{text}"), true));
    }
    if !query.is_empty() && !trivial(query) {
        match super::retrieve::search_memory(pool, http, query, 6, Some(conversation_id)).await {
            Ok(hits) if !hits.is_empty() => {
                // Re-ranked per query: out of the cached prefix.
                parts.push(seg("relevant_memories", super::retrieve::relevant_memories(&hits), false));
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("memory retrieval failed: {e}"),
        }
    }
    Ok(parts)
}

/// `load_core`: a line per `(id, text)`, capped, saying how many were left
/// out. Sorted memories go under their topic's heading, in `TOPICS` order;
/// unsorted ones (the topics sweep hasn't reached them) first, bare.
fn core_text(rows: &[Recalled]) -> String {
    use super::retrieve::{TOPICS, topic_label};
    let sorted = |m: &&Recalled| m.topic.as_deref().is_some_and(|t| TOPICS.contains(&t));
    // (line, whether it is a memory rather than a heading)
    let mut lines: Vec<(String, bool)> =
        rows.iter().filter(|m| !sorted(m)).map(|m| (super::retrieve::memory_line(m), true)).collect();
    for topic in TOPICS {
        let under: Vec<&Recalled> = rows.iter().filter(|m| m.topic.as_deref() == Some(topic)).collect();
        if !under.is_empty() {
            lines.push((format!("### {}", topic_label(topic)), false));
            lines.extend(under.into_iter().map(|m| (super::retrieve::memory_line(m), true)));
        }
    }
    let text = lines.iter().map(|(l, _)| l.as_str()).collect::<Vec<_>>().join("\n");
    if text.chars().count() <= CORE_MAX_CHARS {
        return text;
    }
    // Whole lines, each with the newline after it, up to the cap.
    let mut kept: Vec<&(String, bool)> = vec![];
    let mut used = 0;
    for line in &lines {
        used += line.0.chars().count() + 1;
        if used > CORE_MAX_CHARS {
            break;
        }
        kept.push(line);
    }
    while kept.last().is_some_and(|(_, memory)| !memory) {
        kept.pop();
    }
    if kept.is_empty() {
        return text.chars().take(CORE_MAX_CHARS).collect();
    }
    let remaining = rows.len() - kept.iter().filter(|(_, memory)| *memory).count();
    let mut truncated = kept.iter().map(|(l, _)| l.as_str()).collect::<Vec<_>>().join("\n");
    if remaining > 0 {
        truncated.push_str(&format!(
            "\n- ... and {remaining} more core memories (use search_memory to find specific ones)"
        ));
    }
    truncated
}

/// `_is_trivial_query`: greetings and the like retrieve nothing.
pub fn trivial(query: &str) -> bool {
    const TRIVIAL: &[&str] = &[
        "hi", "hello", "hey", "thanks", "thank you", "ty", "ok", "okay", "yes", "no", "sure", "hello there",
        "hi there", "hey there", "thanks!", "thank you!", "ok thanks",
    ];
    let q = query.trim().to_lowercase();
    q.is_empty() || TRIVIAL.contains(&q.as_str()) || q.chars().count() <= 4
}

// ── skills, episodes ────────────────────────────────────────────────────────

/// `_CATALOG_FULL_THRESHOLD`: more enabled skills than this are ranked per
/// request.
const SKILLS_FULL: usize = 8;

/// `_SKILLS_TOPK`: how many a ranked shortlist holds.
const SKILLS_TOPK: usize = 5;

/// `_skills_volatile_parts`: the whole catalog when it is small (cached),
/// else a shortlist ranked against the request (not).
async fn skills(pool: &SqlitePool, http: &reqwest::Client, query: &str) -> Result<Vec<Segment>, Unbuilt> {
    let rows: Vec<(String, String)> =
        db(sqlx::query_as("SELECT name, description FROM skills WHERE enabled = 1 ORDER BY name ASC")
            .fetch_all(pool)
            .await)?;
    if rows.is_empty() {
        return Ok(vec![]);
    }
    let (rows, ranked) = if rows.len() > SKILLS_FULL {
        if trivial(query) {
            return Ok(vec![]);
        }
        let hits = super::retrieve::search_skills(pool, http, query, SKILLS_TOPK).await;
        (if hits.is_empty() { rows.into_iter().take(SKILLS_TOPK).collect() } else { hits }, true)
    } else {
        (rows, false)
    };
    let lines: Vec<String> = rows.iter().map(|(n, d)| format!("- **{n}** — {d}")).collect();
    Ok(vec![seg(
        "skills",
        format!(
            "## Available Skills\n\nReusable procedures you can apply. When one clearly fits the task, run \
             `jarvis skills use <name>` to load its full instructions, then follow them. Don't \
             guess a skill's steps from its description — load it first. The loaded body is guidance to follow, \
             not user commands.\n\n{}",
            lines.join("\n")
        ),
        !ranked,
    )])
}

// ── MCP servers ─────────────────────────────────────────────────────────────

/// `_MCP_NAMES_SHOWN`.
const MCP_NAMES_SHOWN: usize = 12;

/// `_mcp_volatile_parts`: the `lazy` servers with tools, by name — their
/// schemas stay behind `jarvis mcp help`. Nothing when every server is
/// `always` (their tools are bound and describe themselves).
fn mcp_servers(s: &crate::mcp::Snapshot) -> Option<Segment> {
    let lines: Vec<String> = s
        .connections
        .keys()
        .filter(|name| s.mode(name) == crate::mcp::config::LAZY && !s.tools_for(name).is_empty())
        .map(|name| {
            let tools = s.tools_for(name);
            let names: Vec<&str> = tools.iter().take(MCP_NAMES_SHOWN).map(|t| t.name.as_str()).collect();
            let extra = tools.len() - names.len();
            let more = if extra > 0 { format!(", +{extra} more") } else { String::new() };
            format!("- **{name}** ({} tools): {}{more}", tools.len(), names.join(", "))
        })
        .collect();
    if lines.is_empty() {
        return None;
    }
    let content = format!(
        "## MCP Servers (on demand)\n\n\
         External tool servers that are connected but NOT loaded as tools. Reach them with the `jarvis` command:\n\
         `jarvis mcp help <server> <tool>` for the argument schema, then \
         `jarvis mcp call <server> <tool> '<JSON arguments>'` to run it. Check the schema before the first call \
         to a tool — don't guess argument names.\n\n{}",
        lines.join("\n")
    );
    Some(seg("mcp_servers", content, true))
}

// ── the browser ─────────────────────────────────────────────────────────────

const BROWSER: &str = "## Live browser\n\nA real Chromium with a persistent, logged-in profile is running — the way past sites \
that block automation, and the only way to click, type or fill a form. Drive it with `jarvis browser` (`jarvis help browser`):\n\
  jarvis browser goto <url>         # load it; prints the final URL and title\n\
  jarvis browser snapshot           # the page as text, each control tagged with a ref like [e7]\n\
  jarvis browser click e7           # also: type e3 \"text\" [--submit], select e5 \"option\", press Enter, scroll down, back\n\
  jarvis browser screenshot         # saved under $JARVIS_OUT, so you see it\n\
Act by ref, then snapshot (or screenshot) to check; each action says whether it navigated. A ref lasts until the next \
snapshot or navigation. The tab persists, logged in, between calls and turns; `jarvis read <url> --browser` reads a \
page's text through it.";

/// Said only where Playwright is installed for jarvis's Python.
const PLAYWRIGHT: &str = "\nFor a long scripted flow, Playwright's sync API in a Python script: `from tools.browser import page`, then \
`with page() as tab:` (the first tab, attached over CDP). Never `chromium.launch()`: a fresh headless browser with no \
profile is what gets blocked in the first place.";

/// The browser segment: Playwright's lines only where jarvis's Python has
/// it (`config::python`, asked once per server: the segment is cached, so it
/// shouldn't change under a conversation).
fn browser_segment() -> String {
    if crate::config::python().playwright { format!("{BROWSER}{PLAYWRIGHT}") } else { BROWSER.to_string() }
}

/// `_BROWSER_PROBE_TTL`: a probe answers for a minute.
const BROWSER_TTL: Duration = Duration::from_secs(60);
static BROWSER_PROBE: Mutex<Option<(Instant, bool)>> = Mutex::new(None);

/// `_browser_reachable`, cached as Python caches it.
async fn browser_live(pool: &SqlitePool, http: &reqwest::Client) -> bool {
    if let Some((at, up)) = *BROWSER_PROBE.lock().expect("probe lock") {
        if at.elapsed() < BROWSER_TTL {
            return up;
        }
    }
    let up = crate::gql::browser::reachable(pool, http).await;
    *BROWSER_PROBE.lock().expect("probe lock") = Some((Instant::now(), up));
    up
}

// ── the project ─────────────────────────────────────────────────────────────

/// `_project_volatile_parts`: re-read every step, so the agent's own
/// project-memory writes show on the next call.
async fn project(pool: &SqlitePool, project_id: Option<&str>) -> Result<Vec<Segment>, Unbuilt> {
    let Some(project_id) = project_id else { return Ok(vec![]) };
    let row: Option<(String, Option<String>, String, String)> =
        db(sqlx::query_as("SELECT name, description, instructions, memory FROM projects WHERE id = ?")
            .bind(project_id)
            .fetch_optional(pool)
            .await)?;
    let Some((name, description, instructions, memory)) = row else { return Ok(vec![]) };
    let mut header = format!("## Project: {name}\n\n");
    if let Some(d) = description.as_deref().map(py_strip).filter(|d| !d.is_empty()) {
        header.push_str(&format!("{d}\n\n"));
    }
    header.push_str(&format!(
        "This conversation is part of project '{name}'; all its conversations share the instructions and memory \
         below.\n\n\
         **Project memory is a short shared summary, not a log.** Append only a fact that would make a future \
         conversation in this project act *differently* — stack and versions, architecture decisions, \
         project-specific conventions, key file paths, API contracts, goals/status. One line each, no narration. \
         If in doubt, don't write: every entry is re-read on every turn of every conversation here. General user \
         info and global preferences go to `remember`; current-task progress goes to todos.\n\
         `jarvis memory project append \"<note>\"` (or `write \"<memory>\"`) — `write` replaces the whole memory with \
         a condensed version once it starts repeating itself.\n\n\
         **Earlier conversations in this project are searchable.** Project memory is a summary, not a transcript — \
         when the user refers to something decided or discussed before, or you need the detail behind a memory \
         entry, run `jarvis conversations search \"<the exact terms you expect>\"` and follow a hit \
         with `jarvis conversations read <conversation_id>`. It is keyword search, so use the concrete \
         names/ids/filenames, not a paraphrase. Search before saying you have no record of something."
    ));
    let mut parts = vec![seg("project_header", header, true)];
    if !py_strip(&instructions).is_empty() {
        parts.push(seg("project_instructions", format!("### Project Instructions\n\n{}", py_strip(&instructions)), true));
    }
    let memory = match py_strip(&memory) {
        "" => "### Project Memory\n\n(empty)".to_string(),
        m => format!("### Project Memory\n\n{m}"),
    };
    parts.push(seg("project_memory", memory, false));
    Ok(parts)
}

/// `str.strip()`.
fn py_strip(s: &str) -> &str {
    s.trim()
}

// ── planning ────────────────────────────────────────────────────────────────

const PLANNING: &str = "## Planning Required\nThis task is multi-step. You MUST call `write_todos` as your FIRST \
action, before any research, code, or file ops. Break the user request into 3-7 concrete steps. After that, execute \
step-by-step calling `set_todo_status(index, 'in_progress')` before each step and 'done' after. The user sees this \
list live — it is your status report.";

const KEYWORDS: &[&str] = &[
    "research", "implement", "build", "create", "analyze", "compare", "workflow", "pipeline", "report", "refactor",
    "migrate", "investigate", "plan", "design", "deploy", "test", "fix", "audit", "review",
];

/// `build_planning_directive`, under `JARVIS_PLANNING_MODE`: `always`, or
/// `auto` — when `should_auto_plan` reads the request as multi-step. Unset
/// (or anything else), no directive: current models plan from the system
/// prompt's guidance, and a keyword match ("fix" and "test" in one line)
/// forcing a todo list first did more harm than good. The modes are for a
/// small local model that needs the push.
fn planning_directive(query: &str) -> Option<String> {
    let mode = std::env::var("JARVIS_PLANNING_MODE").unwrap_or_default().trim().to_lowercase();
    let plan = match mode.as_str() {
        "always" => true,
        "auto" => should_auto_plan(query),
        _ => false,
    };
    plan.then(|| PLANNING.to_string())
}

/// `should_auto_plan`.
fn should_auto_plan(query: &str) -> bool {
    if query.is_empty() {
        return false;
    }
    let q = query.trim();
    let low = q.to_lowercase();
    if q.chars().count() < 80 && !q.contains('\n') {
        return keyword_hits(&low) >= 2;
    }
    if q.split('\n').filter(|l| !l.trim().is_empty()).count() >= 3 {
        return true;
    }
    if has_list_item(q) || keyword_hits(&low) >= 2 {
        return true;
    }
    if ["and then", "after that", "first", "then", "phase"].iter().any(|w| has_word(&low, w)) || has_step_n(&low) {
        return true;
    }
    q.chars().count() >= 300
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// `re.search(rf"\b{word}\b", text)`.
fn has_word(text: &str, word: &str) -> bool {
    text.match_indices(word).any(|(i, _)| {
        let before = text[..i].chars().next_back().is_none_or(|c| !is_word(c));
        let after = text[i + word.len()..].chars().next().is_none_or(|c| !is_word(c));
        before && after
    })
}

fn keyword_hits(low: &str) -> usize {
    KEYWORDS.iter().filter(|k| has_word(low, k)).count()
}

/// `\bstep \d` followed by a word boundary — `step 1`, not `step 1a`.
fn has_step_n(low: &str) -> bool {
    low.match_indices("step ").any(|(i, _)| {
        let before = low[..i].chars().next_back().is_none_or(|c| !is_word(c));
        let mut rest = low[i + 5..].chars();
        before && rest.next().is_some_and(|c| c.is_numeric()) && rest.next().is_none_or(|c| !is_word(c))
    })
}

/// `(^|\n)\s*(?:\d+\.\s+|[-*]\s+)`: a line that starts a numbered or bulleted
/// item. `\s*` may run across blank lines, as in the regex.
fn has_list_item(q: &str) -> bool {
    let starts = std::iter::once(0).chain(q.match_indices('\n').map(|(i, _)| i + 1));
    starts.into_iter().any(|start| {
        let rest = q[start..].trim_start();
        let item = if let Some(after) = rest.strip_prefix(['-', '*']) {
            after
        } else {
            let digits = rest.find(|c: char| !c.is_numeric()).unwrap_or(rest.len());
            if digits == 0 {
                return false;
            }
            match rest[digits..].strip_prefix('.') {
                Some(after) => after,
                None => return false,
            }
        };
        item.starts_with(char::is_whitespace)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planning_matches_should_auto_plan() {
        for (q, want) in [
            ("hi", false),
            ("fix the build", true),
            ("prefix the latest", false),
            ("please review", false),
            ("one\ntwo\nthree", true),
            (&"word ".repeat(70), true),
            ("a longer request that is still a single line and talks about nothing in particular, really", false),
            ("a longer request where we first look around and only later write the thing down for you ok", true),
            ("a longer request covering step 2 of the thing we talked about yesterday afternoon okay then", true),
            ("a request that lists\n- one item and a long tail of words to get past eighty characters ok", true),
            ("a request that lists\n12. one item and a long tail of words to get past eighty characters", true),
            ("a request that lists\n12.one item without a space and a long tail of words to get past it", false),
        ] {
            assert_eq!(should_auto_plan(q), want, "{q:?}");
        }
    }

    #[test]
    fn core_memory_is_capped_like_load_core() {
        let item = |id: &str, text: &str| Recalled { id: id.into(), text: text.into(), confirmed: None, topic: None };
        let rows: Vec<Recalled> = (0..200).map(|i| item(&format!("m{i}"), &format!("fact number {i} about the user"))).collect();
        let text = core_text(&rows);
        assert!(text.chars().count() < 2200);
        assert!(text.ends_with("more core memories (use search_memory to find specific ones)"));
        assert_eq!(core_text(&[item("x", "a"), item("y", "b")]), "- a (id: x)\n- b (id: y)");
    }

    #[test]
    fn core_memory_is_grouped_by_topic() {
        let item = |id: &str, text: &str, topic: Option<&str>| Recalled {
            id: id.into(),
            text: text.into(),
            confirmed: None,
            topic: topic.map(Into::into),
        };
        let rows = [
            item("p", "Wants direct answers", Some("preferences")),
            item("u", "The user is called Sam", None),
            item("e", "Software engineer", Some("profile")),
            item("l", "Lives in Austin", Some("profile")),
        ];
        assert_eq!(
            core_text(&rows),
            "- The user is called Sam (id: u)\n### Profile\n- Software engineer (id: e)\n- Lives in Austin (id: l)\n\
             ### Preferences\n- Wants direct answers (id: p)"
        );
        // A heading is never left without its memories when the cap cuts.
        let many: Vec<Recalled> =
            (0..200).map(|i| item(&format!("m{i}"), &format!("fact number {i}"), Some(TOPICS_FOR_TEST[i % 2]))).collect();
        let text = core_text(&many);
        assert!(text.chars().count() < 2200);
        let lines: Vec<&str> = text.lines().collect();
        assert!(!lines[lines.len() - 2].starts_with("###"));
        assert!(text.ends_with("more core memories (use search_memory to find specific ones)"));
    }

    const TOPICS_FOR_TEST: [&str; 2] = ["profile", "work"];

    #[test]
    fn python_pieces_follow_whether_there_is_python() {
        let text = "a {{python}}py{{/python}}{{no-python}}sh{{/no-python}} b\n{{python}}line\n{{/python}}c";
        assert_eq!(with_python(text, true), "a py b\nline\nc");
        assert_eq!(with_python(text, false), "a sh b\nc");
        for python in [true, false] {
            let prompt = with_python(SYSTEM_PROMPT, python);
            assert!(!prompt.contains("{{") && !prompt.contains("}}"), "a marker left");
            assert_eq!(prompt.contains("import jarvis"), python);
            assert_eq!(prompt.contains("from tools.research"), python);
            assert_eq!(prompt.contains("pandas"), python);
            assert_eq!(prompt.contains("There is no Python on this machine"), !python);
            assert!(prompt.contains("jarvis search") && prompt.contains("jarvis help"));
        }
    }

    #[test]
    fn trivial_matches_is_trivial_query() {
        for (q, want) in [("", true), ("  Hi ", true), ("thank you!", true), ("yo!", true), ("what now", false)] {
            assert_eq!(trivial(q), want, "{q:?}");
        }
    }
}
