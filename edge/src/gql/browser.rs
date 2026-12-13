//! `browserAvailable` — whether a CDP browser answers at the configured
//! endpoint (`queries/browser.py`). The chat page asks on every load, so it is
//! served here rather than by starting Python to make one local request.

use async_graphql::{Context, Object, Result};
use sqlx::SqlitePool;

use super::EdgeData;
use crate::browser::cdp_url;

#[derive(Default)]
pub struct BrowserQuery;

#[Object]
impl BrowserQuery {
    /// Never fails, and never launches a browser: a page load must not open
    /// a window.
    async fn browser_available(&self, ctx: &Context<'_>) -> Result<bool> {
        Ok(reachable(ctx.data::<SqlitePool>()?, &ctx.data::<EdgeData>()?.http).await)
    }
}

/// `_endpoint_live(cdp_url())`.
pub async fn reachable(pool: &SqlitePool, http: &reqwest::Client) -> bool {
    crate::browser::endpoint_live(http, &cdp_url(pool).await).await
}

/// `browserActivity`: a `run` command's "I am in the browser right now"
/// (`tools/browser.py:page()`), as a `browser_step` on the conversation's
/// live run.
#[derive(Default)]
pub struct BrowserMutation;

#[Object]
impl BrowserMutation {
    /// Whether it reached a run; false (no live run) is normal, not an error.
    async fn browser_activity(
        &self,
        ctx: &Context<'_>,
        url: String,
        #[graphql(default_with = "\"start\".to_string()")] phase: String,
        conversation_id: Option<String>,
    ) -> Result<bool> {
        let from = ctx.data::<super::RequestFrom>()?;
        if from.caller != super::router::Caller::Agent {
            return Err("browserActivity is only for agent-initiated calls".into());
        }
        if !["start", "done", "error"].contains(&phase.as_str()) {
            return Err("phase must be one of: start, done, error".into());
        }
        let conversation = conversation_id.filter(|c| !c.is_empty()).or_else(|| from.conversation.clone());
        Ok(announce(ctx.data::<std::sync::Arc<crate::runs::Registry>>()?, conversation.as_deref(), &url, &phase))
    }
}

/// A `browser_step` on the conversation's live run — the live-view chip —
/// for a browse by `page()` (through `browserActivity`) or by `jarvis read`
/// (`research/rung.rs`). False when no run is live: normal, not an error.
pub fn announce(registry: &crate::runs::Registry, conversation: Option<&str>, url: &str, phase: &str) -> bool {
    let Some(run) = super::approval::live_run(registry, conversation) else { return false };
    let url = crate::pystr::prefix(url, 500);
    run.emit_local("browser_step", &serde_json::json!({"url": url, "phase": phase, "source": "main"}));
    true
}
