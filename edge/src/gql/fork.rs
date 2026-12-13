//! Retrying a reply as a fork — `retryMessage`.
//!
//! A conversation's history is never edited: a model that keeps its thinking
//! needs it append-only, and the reply being retried may be what later turns
//! answered. So a retry makes a new conversation instead — a copy of the
//! original up to the message the reply answered — sends that message again
//! there, and links the copy to the original (`forked_from`).
//!
//! Three things are copied: the messages before that one, each with its steps;
//! the agent's thread as it stood when the retried turn began; and the files
//! sent with that message, so the fork keeps them if the original is deleted.
//! Artifacts, episodes and the plan are not: the fork starts its own.

use std::sync::Arc;

use async_graphql::{Context, Object, Result, SimpleObject};
use serde_json::Value;
use sqlx::{Sqlite, SqlitePool, Transaction};

use super::codec::{new_id, now_stored};
use super::start::enqueue_turn;
use crate::agent::user_message_id;
use crate::catalog;
use crate::runs::Registry;
use crate::uploads::{self, Attachment};

#[derive(SimpleObject)]
pub struct RetryPayload {
    /// The retried turn's run, in the new conversation.
    task_id: String,
    /// The new conversation.
    conversation_id: String,
}

#[derive(Default)]
pub struct ForkMutation;

#[Object]
impl ForkMutation {
    /// Answer the message a chat reply answered again, in a new conversation
    /// holding everything before it. The original is left as it was.
    async fn retry_message(&self, ctx: &Context<'_>, message_id: String) -> Result<RetryPayload> {
        let pool: &SqlitePool = ctx.data()?;
        let registry: &Arc<Registry> = ctx.data()?;
        let (task_id, conversation_id) = retry(pool, registry, &message_id).await?;
        Ok(RetryPayload { task_id, conversation_id })
    }
}

/// The message a reply answered: the newest user message before it that
/// isn't still waiting in the queue.
#[derive(sqlx::FromRow)]
struct Prompt {
    content: String,
    source: Option<String>,
    created_at: String,
    rowid: i64,
}

#[derive(sqlx::FromRow)]
struct Source {
    title: Option<String>,
    model: String,
    surface: String,
    ephemeral: bool,
    project_id: Option<String>,
    effort: Option<String>,
}

/// Fork the reply's conversation before the message it answered, and start
/// that message's turn again there. The new run's id and its conversation.
pub async fn retry(pool: &SqlitePool, registry: &Registry, reply_id: &str) -> Result<(String, String)> {
    let reply: Option<(String, String, String, i64)> =
        sqlx::query_as("SELECT conversation_id, role, created_at, rowid FROM messages WHERE id = ?")
            .bind(reply_id)
            .fetch_optional(pool)
            .await?;
    let Some((source_id, role, reply_at, reply_row)) = reply else {
        return Err(format!("message not found: {reply_id}").into());
    };
    if role != "assistant" {
        return Err("only a reply can be retried".into());
    }
    let source: Source = sqlx::query_as(
        "SELECT title, model, surface, ephemeral, project_id, effort FROM conversations WHERE id = ?",
    )
    .bind(&source_id)
    .fetch_one(pool)
    .await?;
    if source.surface != "web" {
        return Err("only a chat's replies can be retried".into());
    }
    let prompt: Option<Prompt> = sqlx::query_as(
        "SELECT content, source, created_at, rowid FROM messages WHERE conversation_id = ? AND role = 'user' \
         AND status != 'queued' AND (created_at < ? OR (created_at = ? AND rowid < ?)) \
         ORDER BY created_at DESC, rowid DESC LIMIT 1",
    )
    .bind(&source_id)
    .bind(&reply_at)
    .bind(&reply_at)
    .bind(reply_row)
    .fetch_optional(pool)
    .await?;
    let Some(prompt) = prompt else {
        return Err("this reply answers no message to send again".into());
    };

    // The turn as it was sent — the query and files its job carried; the
    // stored message is only what the bubble shows.
    let payload: Option<String> =
        sqlx::query_scalar("SELECT payload FROM jobs WHERE id = ?").bind(reply_id).fetch_optional(pool).await?;
    let payload = payload.and_then(|p| serde_json::from_str::<Value>(&p).ok()).unwrap_or(Value::Null);
    let query = payload.get("query").and_then(Value::as_str).map_or_else(|| prompt.content.clone(), str::to_string);
    let attachments: Vec<Attachment> = match payload.get("attachments") {
        Some(a) => serde_json::from_value(a.clone()).map_err(|e| format!("the turn's files can't be read: {e}"))?,
        None => vec![],
    };
    let model = catalog::resolve_model(pool, Some(&source.model)).await?;

    let fork_id = new_id();
    let attachments = uploads::copy_into(&attachments, &fork_id)?;
    let started = async {
        let mut tx = crate::db::write_tx(pool).await?;
        sqlx::query(
            "INSERT INTO conversations (id, title, model, created_at, surface, pinned, project_id, ephemeral, \
             effort, forked_from) VALUES (?, ?, ?, ?, 'web', 0, ?, ?, ?, ?)",
        )
        .bind(&fork_id)
        .bind(&source.title)
        .bind(&model)
        .bind(now_stored())
        .bind(&source.project_id)
        .bind(source.ephemeral)
        .bind(&source.effort)
        .bind(&source_id)
        .execute(&mut *tx)
        .await?;
        copy_messages(&mut tx, &source_id, &fork_id, &prompt).await?;
        copy_thread(&mut tx, &source_id, &fork_id, &user_message_id(reply_id), &prompt.created_at).await?;
        sqlx::query(
            "INSERT INTO messages (id, conversation_id, role, content, created_at, status, source) \
             VALUES (?, ?, 'user', ?, ?, 'done', ?)",
        )
        .bind(new_id())
        .bind(&fork_id)
        .bind(&prompt.content)
        .bind(now_stored())
        .bind(&prompt.source)
        .execute(&mut *tx)
        .await?;
        enqueue_turn(registry, tx, &fork_id, &query, &model, &attachments, None).await
    };
    match started.await {
        Ok(task_id) => Ok((task_id, fork_id)),
        Err(e) => {
            if !attachments.is_empty() {
                let _ = std::fs::remove_dir_all(crate::config::uploads_dir().join(&fork_id));
            }
            Err(e)
        }
    }
}

/// Every message before `prompt`, in order, each with its steps — new ids,
/// the same times, so the fork reads as the original did.
async fn copy_messages(tx: &mut Transaction<'_, Sqlite>, from: &str, to: &str, prompt: &Prompt) -> sqlx::Result<()> {
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM messages WHERE conversation_id = ? AND status != 'queued' \
         AND (created_at < ? OR (created_at = ? AND rowid < ?)) ORDER BY created_at, rowid",
    )
    .bind(from)
    .bind(&prompt.created_at)
    .bind(&prompt.created_at)
    .bind(prompt.rowid)
    .fetch_all(&mut **tx)
    .await?;
    for old in ids {
        let new = new_id();
        sqlx::query(
            "INSERT INTO messages (id, conversation_id, role, content, model, status, input_tokens, output_tokens, \
             ttft_ms, llm_ms, prefill_tps, eval_tps, duration_ms, created_at, source) \
             SELECT ?, ?, role, content, model, status, input_tokens, output_tokens, ttft_ms, llm_ms, prefill_tps, \
             eval_tps, duration_ms, created_at, source FROM messages WHERE id = ?",
        )
        .bind(&new)
        .bind(to)
        .bind(&old)
        .execute(&mut **tx)
        .await?;
        let steps: Vec<String> = sqlx::query_scalar("SELECT id FROM steps WHERE message_id = ? ORDER BY seq, rowid")
            .bind(&old)
            .fetch_all(&mut **tx)
            .await?;
        for step in steps {
            sqlx::query(
                "INSERT INTO steps (id, message_id, conversation_id, node, source, subagent, data, seq, created_at) \
                 SELECT ?, ?, ?, node, source, subagent, data, seq, created_at FROM steps WHERE id = ?",
            )
            .bind(new_id())
            .bind(&new)
            .bind(to)
            .bind(&step)
            .execute(&mut **tx)
            .await?;
        }
    }
    Ok(())
}

/// The thread as it stood when the retried turn wrote its prompt (`prompt_id`):
/// the rows before that one that were live then. A row a later compaction
/// evicted is still copied; that compaction's summary, written after, is not.
/// A turn that never wrote its prompt is cut at the time its message was sent.
/// Copied as is — never edited — so a history that keeps its thinking stays
/// append-only.
async fn copy_thread(
    tx: &mut Transaction<'_, Sqlite>,
    from: &str,
    to: &str,
    prompt_id: &str,
    sent_at: &str,
) -> sqlx::Result<()> {
    let at: Option<(i64, String)> = sqlx::query_as(
        "SELECT seq, created_at FROM thread_messages WHERE thread_id = ? AND message_id = ? ORDER BY seq LIMIT 1",
    )
    .bind(from)
    .bind(prompt_id)
    .fetch_optional(&mut **tx)
    .await?;
    let (cut, at) = match at {
        Some(found) => found,
        None => {
            let first: Option<i64> =
                sqlx::query_scalar("SELECT MIN(seq) FROM thread_messages WHERE thread_id = ? AND created_at >= ?")
                    .bind(from)
                    .bind(sent_at)
                    .fetch_one(&mut **tx)
                    .await?;
            (first.unwrap_or(i64::MAX), sent_at.to_string())
        }
    };
    let rows: Vec<(Option<String>, String, String, String)> = sqlx::query_as(
        "SELECT message_id, role, data, created_at FROM thread_messages WHERE thread_id = ? AND seq < ? \
         AND (evicted_at IS NULL OR evicted_at >= ?) ORDER BY seq",
    )
    .bind(from)
    .bind(cut)
    .bind(&at)
    .fetch_all(&mut **tx)
    .await?;
    for (seq, (message_id, role, data, created_at)) in rows.into_iter().enumerate() {
        sqlx::query(
            "INSERT INTO thread_messages (id, thread_id, seq, message_id, role, data, evicted_at, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, NULL, ?)",
        )
        .bind(new_id())
        .bind(to)
        .bind(seq as i64)
        .bind(message_id)
        .bind(role)
        .bind(data)
        .bind(created_at)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}
