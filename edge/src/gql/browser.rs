//! `browserAvailable` — whether a CDP browser answers at the configured
//! endpoint (`queries/browser.py`). The chat page asks on every load, so it is
//! served here rather than by starting Python to make one local request.
//!
//! `browserAct` — `jarvis browser …` (`browser/act.rs`): one mutation for
//! every action, its arguments as the command bound them. The actions share
//! everything else (the tab and its lock, the announce, the answer's shape),
//! and the command's catalogue already types and checks the arguments, so
//! a field per action would only grow the schema the UI never calls.

use async_graphql::{Context, Json, Object, Result, SimpleObject};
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

    /// Drive the agent's tab in the persistent browser: `action` is one of
    /// goto, snapshot, click, type, press, scroll, select, back, wait, eval,
    /// screenshot, tabs, tab, new_tab, close_tab; `args` its arguments by the
    /// `jarvis browser` command's names. Launches the browser when none runs;
    /// waits its turn with `webRead`'s browser rung; announced on the
    /// caller's (`X-Jarvis-Conversation`) run. Fails with what went wrong — a
    /// stale ref, nothing matching, no browser.
    async fn browser_act(&self, ctx: &Context<'_>, action: String, args: Option<Json<serde_json::Value>>) -> Result<BrowserAct> {
        let research = ctx.data::<std::sync::Arc<crate::research::Research>>()?;
        let conversation = ctx.data::<super::RequestFrom>().ok().and_then(|f| f.conversation.clone());
        let args = args.map(|a| a.0).unwrap_or_else(|| serde_json::json!({}));
        let acted = crate::browser::act::act(research.browser(), &action, &args, conversation.as_deref()).await?;
        let (mime_type, image) = acted.image.unzip();
        Ok(BrowserAct { text: acted.text, image, mime_type })
    }
}

/// What a browser action came to.
#[derive(SimpleObject)]
pub struct BrowserAct {
    /// What happened, for the model.
    pub text: String,
    /// A screenshot, base64.
    pub image: Option<String>,
    pub mime_type: Option<String>,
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
