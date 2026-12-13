//! `searchConversations` — the agent's way back into past chats (`jarvis
//! conversations search`, `sdk/`): keyword search (BM25 over `messages_fts`)
//! plus a substring match on titles, a hit per conversation.
//!
//! Incognito (`ephemeral`) conversations are never returned: the point of
//! that flag is that nothing about the run outlives it.

use async_graphql::{Context, Object, Result, SimpleObject};
use indexmap::IndexMap;
use sqlx::SqlitePool;

use crate::agent::retrieve::fts_match_expr;

/// How many matching messages to pull per requested conversation. Search
/// ranks messages but returns conversations, so the top `limit` rows would
/// collapse to far fewer than `limit` results whenever one chat dominates.
const FANOUT: i64 = 20;
const SNIPPET_TOKENS: i64 = 14;

/// One conversation that matched.
#[derive(SimpleObject, Clone)]
pub struct ConversationHit {
    pub conversation_id: String,
    pub title: Option<String>,
    pub surface: String,
    pub project_id: Option<String>,
    /// An excerpt around the match; "" for a title-only match.
    pub snippet: String,
    /// The newest matching message's time, as stored (the conversation's
    /// creation for a title-only match).
    pub last_match_at: Option<String>,
    /// How many of its messages matched.
    pub matches: i64,
    /// `message` or `title`.
    pub matched: String,
}

#[derive(sqlx::FromRow)]
struct Row {
    conversation_id: String,
    title: Option<String>,
    surface: String,
    project_id: Option<String>,
    created_at: Option<String>,
    snippet: Option<String>,
}

#[derive(Default)]
pub struct RecallQuery;

#[Object]
impl RecallQuery {
    /// Past conversations that mention `query`, best match first: BM25 over
    /// message text (a substring scan when nothing indexable survives or
    /// there is no FTS5), then titles that contain it. Scoped to `projectId`
    /// and `surface` when given (null surface: any); `excludeId` (the
    /// caller's own conversation) and incognito conversations are left out.
    async fn search_conversations(
        &self,
        ctx: &Context<'_>,
        query: String,
        project_id: Option<String>,
        #[graphql(default_with = "Some(\"web\".to_string())")] surface: Option<String>,
        #[graphql(default = 8)] limit: i64,
        exclude_id: Option<String>,
    ) -> Result<Vec<ConversationHit>> {
        search(ctx.data()?, &query, project_id.as_deref(), surface.as_deref(), limit, exclude_id.as_deref()).await
    }
}

/// `LIKE` text with its wildcards escaped (`ESCAPE '\'`).
fn like_needle(query: &str) -> String {
    crate::pystr::strip(query).replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

async fn has_fts(pool: &SqlitePool, name: &str) -> Result<bool> {
    Ok(sqlx::query_scalar::<_, i64>("SELECT 1 FROM sqlite_master WHERE type='table' AND name = ?")
        .bind(name)
        .fetch_optional(pool)
        .await?
        .is_some())
}

pub async fn search(
    pool: &SqlitePool,
    query: &str,
    project_id: Option<&str>,
    surface: Option<&str>,
    limit: i64,
    exclude_id: Option<&str>,
) -> Result<Vec<ConversationHit>> {
    let limit = limit.max(1);
    let mut clauses = vec!["COALESCE(c.ephemeral, 0) = 0".to_string()];
    let mut params: Vec<String> = vec![];
    for (clause, value) in [("c.surface = ?", surface), ("c.project_id = ?", project_id)] {
        if let Some(v) = value.filter(|v| !v.is_empty()) {
            clauses.push(clause.into());
            params.push(v.into());
        }
    }
    if let Some(c) = exclude_id.filter(|c| !c.is_empty()) {
        clauses.push("c.id != ?".into());
        params.push(c.into());
    }
    let scope = clauses.join(" AND ");
    let cols = "c.id AS conversation_id, c.title, c.surface, c.project_id";

    let rows: Vec<Row> = match fts_match_expr(query) {
        Some(expr) if has_fts(pool, "messages_fts").await? => {
            let sql = format!(
                "SELECT {cols}, m.created_at, snippet(messages_fts, 0, '', '', '…', ?) AS snippet \
                 FROM messages_fts JOIN messages m ON m.rowid = messages_fts.rowid \
                 JOIN conversations c ON c.id = m.conversation_id \
                 WHERE messages_fts MATCH ? AND {scope} ORDER BY bm25(messages_fts) LIMIT ?"
            );
            let mut q = sqlx::query_as(&sql).bind(SNIPPET_TOKENS).bind(expr);
            for p in &params {
                q = q.bind(p);
            }
            q.bind(limit * FANOUT).fetch_all(pool).await?
        }
        // No FTS5, or nothing indexable survived (all stopwords): a
        // substring scan, so search still answers — unranked, newest first.
        _ => {
            let sql = format!(
                "SELECT {cols}, m.created_at, m.content AS snippet \
                 FROM messages m JOIN conversations c ON c.id = m.conversation_id \
                 WHERE m.content LIKE ? ESCAPE '\\' AND {scope} ORDER BY m.created_at DESC LIMIT ?"
            );
            let mut q = sqlx::query_as(&sql).bind(format!("%{}%", like_needle(query)));
            for p in &params {
                q = q.bind(p);
            }
            q.bind(limit * FANOUT).fetch_all(pool).await?
        }
    };

    let mut hits: IndexMap<String, ConversationHit> = IndexMap::new();
    for row in rows {
        let hit = hits.entry(row.conversation_id.clone()).or_insert_with(|| ConversationHit {
            conversation_id: row.conversation_id.clone(),
            title: row.title.clone(),
            surface: row.surface.clone(),
            project_id: row.project_id.clone(),
            snippet: excerpt(row.snippet.as_deref().unwrap_or(""), query),
            last_match_at: row.created_at.clone(),
            matches: 0,
            matched: "message".into(),
        });
        hit.matches += 1;
        if let Some(at) = row.created_at.filter(|at| !at.is_empty())
            && hit.last_match_at.as_deref().is_none_or(|last| at.as_str() > last)
        {
            hit.last_match_at = Some(at);
        }
    }

    // A title can be the only trace of a topic (a chat *about* the Q3 budget
    // may never spell it out), so titles are matched independently.
    let sql = format!(
        "SELECT {cols}, c.created_at, NULL AS snippet FROM conversations c \
         WHERE {scope} AND c.title LIKE ? ESCAPE '\\' ORDER BY c.created_at DESC LIMIT ?"
    );
    let mut q = sqlx::query_as::<_, Row>(&sql);
    for p in &params {
        q = q.bind(p);
    }
    for row in q.bind(format!("%{}%", like_needle(query))).bind(limit).fetch_all(pool).await? {
        if hits.contains_key(&row.conversation_id) {
            continue;
        }
        hits.insert(
            row.conversation_id.clone(),
            ConversationHit {
                conversation_id: row.conversation_id,
                title: row.title,
                surface: row.surface,
                project_id: row.project_id,
                snippet: String::new(),
                last_match_at: row.created_at,
                matches: 0,
                matched: "title".into(),
            },
        );
    }
    Ok(hits.into_values().take(limit as usize).collect())
}

/// A short window of `text`, centred on the query when it appears verbatim.
/// FTS5's `snippet()` already returns a window; this only has real work on
/// the substring path, where the whole message comes back.
fn excerpt(text: &str, query: &str) -> String {
    let text = crate::pystr::strip(text);
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= 240 {
        return text.to_string();
    }
    let lower: Vec<char> = chars.iter().map(|c| c.to_lowercase().next().unwrap_or(*c)).collect();
    let needle: Vec<char> =
        crate::pystr::strip(query).chars().map(|c| c.to_lowercase().next().unwrap_or(c)).collect();
    let at = if needle.is_empty() { Some(0) } else { lower.windows(needle.len()).position(|w| w == needle.as_slice()) };
    let Some(at) = at else {
        return format!("{}…", chars[..240].iter().collect::<String>());
    };
    let start = at.saturating_sub(100);
    let end = (start + 240).min(chars.len());
    let window: String = chars[start..end].iter().collect();
    format!("{}{}…", if start > 0 { "…" } else { "" }, crate::pystr::strip(&window))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_excerpt_centres_on_the_match() {
        assert_eq!(excerpt("  short  ", "x"), "short");
        let long = format!("{}needle{}", "a".repeat(300), "b".repeat(300));
        let out = excerpt(&long, "NEEDLE");
        assert!(out.starts_with('…') && out.ends_with('…'), "{out}");
        assert!(out.contains("needle"));
        assert_eq!(excerpt(&"z".repeat(300), "nope").chars().count(), 241);
    }
}
