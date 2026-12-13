//! The agent's workspaces: `$WORK_DIR/workspaces/<conversation id>/`, the
//! working directory of every `run` command in that conversation, kept
//! across calls and turns and deleted with the conversation
//! (`gql/conversation.rs:Teardown`). A sub-agent works in its top-level
//! conversation's workspace, so work is handed over by file. A run with no
//! conversation (a workflow agent node outside a workflow's run, the CLI's
//! `run`) works in a `tmp-<uuid>` one, removed when it ends (`Scratch`); one
//! a crash left is swept at the next start (`sweep`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use sqlx::SqlitePool;

/// A scratch workspace left this long is a crash's: swept.
const STALE_SCRATCH: Duration = Duration::from_secs(24 * 60 * 60);
/// How far up `parent_id` is followed.
const MAX_DEPTH: i64 = 16;

/// `key`'s directory under `root`, its name kept to one path segment.
pub fn dir(root: &Path, key: &str) -> PathBuf {
    let name: String = key.chars().map(|c| if c == '/' || c == '\\' || c == '\0' { '_' } else { c }).collect();
    let name = if name.is_empty() || name.chars().all(|c| c == '.') { format!("_{name}") } else { name };
    root.join(name)
}

/// The conversation whose workspace `conversation_id` works in: the
/// top-level one its `parent_id`s lead to — itself, if it has none.
pub async fn owner(pool: &SqlitePool, conversation_id: &str) -> String {
    let top: Option<String> = sqlx::query_scalar(
        "WITH RECURSIVE up(id, parent_id, depth) AS ( \
           SELECT id, parent_id, 0 FROM conversations WHERE id = ? \
           UNION ALL SELECT c.id, c.parent_id, up.depth + 1 FROM conversations c JOIN up ON c.id = up.parent_id \
           WHERE up.depth < ?) \
         SELECT id FROM up ORDER BY depth DESC LIMIT 1",
    )
    .bind(conversation_id)
    .bind(MAX_DEPTH)
    .fetch_optional(pool)
    .await
    .unwrap_or_else(|e| {
        tracing::warn!("workspace of {conversation_id}: {e}");
        None
    });
    top.unwrap_or_else(|| conversation_id.to_string())
}

/// Delete `conversation_id`'s workspace, if it has one.
pub fn remove(root: &Path, conversation_id: &str) {
    let path = dir(root, conversation_id);
    if let Err(e) = std::fs::remove_dir_all(&path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!("failed to remove {}: {e}", path.display());
    }
}

/// A workspace for a run with no conversation, removed when dropped.
pub struct Scratch {
    path: PathBuf,
}

impl Scratch {
    pub fn new(root: &Path) -> Self {
        Scratch { path: root.join(format!("tmp-{}", uuid::Uuid::new_v4().simple())) }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("failed to remove {}: {e}", self.path.display());
        }
    }
}

/// Workspaces nothing owns any more: a conversation's that was deleted
/// while the server was down, and a scratch one a crash left (untouched
/// for a day — one may be in use by another process, the CLI's `run`).
pub async fn sweep(pool: &SqlitePool, root: &Path) -> sqlx::Result<u64> {
    let Ok(entries) = std::fs::read_dir(root) else { return Ok(0) };
    let mut swept = 0;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let gone = if name.starts_with("tmp-") {
            let modified = entry.metadata().and_then(|m| m.modified()).ok();
            modified.and_then(|m| m.elapsed().ok()).is_some_and(|age| age > STALE_SCRATCH)
        } else {
            sqlx::query_scalar::<_, i64>("SELECT 1 FROM conversations WHERE id = ?")
                .bind(&name)
                .fetch_optional(pool)
                .await?
                .is_none()
        };
        if gone && std::fs::remove_dir_all(entry.path()).is_ok() {
            swept += 1;
        }
    }
    Ok(swept)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_one_path_segment() {
        let root = Path::new("/w");
        assert_eq!(dir(root, "c1"), Path::new("/w/c1"));
        assert_eq!(dir(root, "../x"), Path::new("/w/.._x"));
        assert_eq!(dir(root, ".."), Path::new("/w/_.."));
        assert_eq!(dir(root, ""), Path::new("/w/_"));
    }

    #[tokio::test]
    async fn a_sub_agent_works_in_its_top_level_conversation_s_workspace() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE conversations (id VARCHAR PRIMARY KEY, parent_id VARCHAR)").execute(&pool).await.unwrap();
        for (id, parent) in [("top", None), ("sub", Some("top")), ("subsub", Some("sub")), ("loop", Some("loop"))] {
            sqlx::query("INSERT INTO conversations VALUES (?, ?)").bind(id).bind(parent).execute(&pool).await.unwrap();
        }
        assert_eq!(owner(&pool, "top").await, "top");
        assert_eq!(owner(&pool, "sub").await, "top");
        assert_eq!(owner(&pool, "subsub").await, "top");
        assert_eq!(owner(&pool, "unknown").await, "unknown");
        // A cycle ends somewhere rather than looping.
        assert_eq!(owner(&pool, "loop").await, "loop");
    }

    #[tokio::test]
    async fn the_sweep_takes_only_what_nothing_owns() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE conversations (id VARCHAR PRIMARY KEY, parent_id VARCHAR)").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO conversations VALUES ('kept', NULL)").execute(&pool).await.unwrap();
        let root = std::env::temp_dir().join(format!("jarvis-ws-test-{}", uuid::Uuid::new_v4()));
        for name in ["kept", "deleted", "tmp-fresh"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
        }
        assert_eq!(sweep(&pool, &root).await.unwrap(), 1);
        assert!(root.join("kept").is_dir() && root.join("tmp-fresh").is_dir() && !root.join("deleted").exists());
        // Scratch goes when dropped.
        let scratch = Scratch::new(&root);
        std::fs::create_dir_all(scratch.path().join("out")).unwrap();
        let path = scratch.path().to_path_buf();
        drop(scratch);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
