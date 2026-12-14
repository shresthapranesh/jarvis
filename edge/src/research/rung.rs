//! `read`'s second rung for a web page: the persistent real browser
//! (`browser/`), reached over the server's own CDP client. Climbed when the
//! plain fetch came back near-empty — a refused request and a client-side
//! rendered page look the same from there — or straight away for
//! `--browser`. A headed browser with a profile that keeps its cookies
//! answers both; there is deliberately no headless rung (its blank profile
//! is what sites refuse).
//!
//! On the agent's tab (the one the live view shows): navigate, wait for the
//! DOM, give client-side rendering a beat (`SETTLE`), take the HTML. A short
//! page that reads as a challenge ("verify you are human", …) is handed to a
//! human: an `Approval` row on the conversation, the same gate a `jarvis`
//! function needing approval waits on (the `run` command's timeout holds
//! meanwhile); once it's approved the page is read again. No conversation
//! (the CLI, tests): nobody to ask, the page is read as it is. The browse is
//! announced on the conversation's live run (`browser_step`), from when the
//! browser is in hand — a read that never reached one lights nothing.
//!
//! `jarvis browser goto` (`browser/act.rs`) loads pages the same way and
//! shares the challenge check and hand-off; the caller holds
//! `AgentTab::lock` around either.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use sqlx::SqlitePool;
use tokio::sync::mpsc;

use crate::browser::cdp::{Cdp, Event};
use crate::runs::Registry;

/// Client-side rendering's beat before the DOM is read.
pub const SETTLE: Duration = Duration::from_millis(1500);
/// One navigation's limit, as Playwright's `goto` had it.
const PAGE_TIMEOUT: Duration = Duration::from_secs(30);
/// Reaching the browser and its tab.
const ATTACH_TIMEOUT: Duration = Duration::from_secs(15);
/// A real page has more text on it than an interstitial.
const MAX_CHALLENGE_BODY: usize = 1500;

/// Substrings that mean "a human has to look at this", matched lowercased
/// against the title and body. Deliberately short: a false negative costs
/// the agent concluding a site is empty, which is the worse error.
const CHALLENGE_MARKERS: &[&str] = &[
    "verify you are human",
    "checking your browser",
    "are you a robot",
    "unusual traffic",
    "captcha",
    "cf-challenge",
    "just a moment",
    "access denied",
    "please enable javascript and cookies",
];

/// What the rung needs from the server.
pub struct Browser {
    pub pool: SqlitePool,
    pub http: reqwest::Client,
    pub work_dir: PathBuf,
    pub registry: Arc<Registry>,
    /// The agent's tab and the lock over driving it, shared with
    /// `jarvis browser` (`browser/act.rs`) and the live view.
    pub tab: Arc<crate::browser::AgentTab>,
}

/// The marker that fired, or "". Gated on the body being short first,
/// which is what separates a challenge from an article about challenges.
pub fn challenge_marker(title: &str, body: &str) -> &'static str {
    let body = body.trim();
    if body.chars().count() > MAX_CHALLENGE_BODY {
        return "";
    }
    let haystack = format!("{title}\n{body}").to_lowercase();
    CHALLENGE_MARKERS.iter().find(|m| haystack.contains(**m)).copied().unwrap_or("")
}

impl Browser {
    /// Navigate the agent's tab to `url` and return the settled HTML.
    pub async fn html(&self, url: &str, conversation: Option<&str>) -> Result<String, String> {
        let attach = async {
            let endpoint = crate::browser::ensure_running(&self.pool, &self.http, &self.work_dir).await?;
            let (cdp, mut events) = Cdp::connect(&self.http, &endpoint).await?;
            let session = crate::browser::agent_tab(&cdp, &mut events, &self.tab).await?.page().session.clone();
            Ok::<_, String>((cdp, events, session))
        };
        let (cdp, mut events, session) = tokio::time::timeout(ATTACH_TIMEOUT, attach)
            .await
            .map_err(|_| format!("no browser attached within {}s", ATTACH_TIMEOUT.as_secs()))??;
        let announce = |phase: &str| crate::gql::browser::announce(&self.registry, conversation, url, phase);
        announce("start");
        let read = self.read(&cdp, &mut events, &session, url, conversation).await;
        announce(if read.is_ok() { "done" } else { "error" });
        // The tab stays — it is the session; only this connection goes.
        cdp.send(None, "Target.detachFromTarget", json!({"sessionId": session}));
        cdp.close();
        read
    }

    async fn read(
        &self,
        cdp: &Cdp,
        events: &mut mpsc::UnboundedReceiver<Event>,
        session: &str,
        url: &str,
        conversation: Option<&str>,
    ) -> Result<String, String> {
        navigate(cdp, events, session, url).await?;
        tokio::time::sleep(SETTLE).await;
        let (html, title, body) = content(cdp, session).await?;
        let marker = challenge_marker(&title, &body);
        if marker.is_empty() {
            return Ok(html);
        }
        tracing::info!("browser: challenge on {url} ({marker:?}) — asking for a human");
        if !self.ask_human(url, marker, conversation).await {
            return Ok(html);
        }
        // The human cleared it in this tab; the clearance cookie is now in
        // the profile, so this and every later read get the real page.
        tokio::time::sleep(SETTLE).await;
        Ok(content(cdp, session).await?.0)
    }

    /// Park until a human clears the challenge in the open window: an
    /// `Approval` row, polled until answered. False when there is nobody to
    /// ask, or the gate couldn't be raised.
    pub(crate) async fn ask_human(&self, url: &str, marker: &str, conversation: Option<&str>) -> bool {
        let Some(conversation) = conversation.filter(|c| !c.is_empty()) else { return false };
        let args = json!({
            "url": url,
            "detected": marker,
            "action": "Solve the challenge in the open browser window, then approve.",
        });
        let run = crate::gql::approval::live_run(&self.registry, Some(conversation));
        let request = crate::approvals::create(
            &self.pool,
            "sdk:browser_challenge",
            "browser challenge",
            &args,
            Some(conversation),
            run.as_ref().map(|r| r.id.as_str()),
        )
        .await;
        let request = match request {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("browser: challenge handoff failed: {e}");
                return false;
            }
        };
        if let Some(run) = run.filter(|r| !r.fields().done) {
            run.emit_local("approval_request", &request.event);
        }
        match crate::approvals::wait(&self.pool, &request.id, crate::approvals::gate_timeout()).await {
            Ok(crate::approvals::Outcome::Answered { approved, .. }) => approved,
            Ok(_) => false,
            Err(e) => {
                tracing::warn!("browser: challenge handoff failed: {e}");
                false
            }
        }
    }
}

/// `goto(url, wait_until="domcontentloaded")`.
async fn navigate(cdp: &Cdp, events: &mut mpsc::UnboundedReceiver<Event>, session: &str, url: &str) -> Result<(), String> {
    let page = Some(session);
    let go = async {
        cdp.call(page, "Page.enable", json!({})).await?;
        cdp.call(page, "Page.setLifecycleEventsEnabled", json!({"enabled": true})).await?;
        let nav = cdp.call(page, "Page.navigate", json!({"url": url})).await?;
        if let Some(error) = nav["errorText"].as_str().filter(|e| !e.is_empty()) {
            return Err(format!("{error} at {url}"));
        }
        // No loader: a same-document navigation, already done.
        let Some(loader) = nav["loaderId"].as_str().filter(|l| !l.is_empty()) else { return Ok(()) };
        while let Some(ev) = events.recv().await {
            if ev.session == session
                && ev.method == "Page.lifecycleEvent"
                && ev.params["name"] == "DOMContentLoaded"
                && ev.params["loaderId"] == loader
            {
                return Ok(());
            }
        }
        Err("the browser connection closed".to_string())
    };
    tokio::time::timeout(PAGE_TIMEOUT, go)
        .await
        .map_err(|_| format!("Timeout {}ms exceeded navigating to {url}", PAGE_TIMEOUT.as_millis()))?
}

/// The page's HTML, title and body text.
async fn content(cdp: &Cdp, session: &str) -> Result<(String, String, String), String> {
    let expression = "/*jarvis:content*/ [document.documentElement ? document.documentElement.outerHTML : '', document.title || '', \
                      document.body ? document.body.innerText : '']";
    let call = cdp.call(Some(session), "Runtime.evaluate", json!({"expression": expression, "returnByValue": true}));
    let result = tokio::time::timeout(PAGE_TIMEOUT, call).await.map_err(|_| "reading the page timed out".to_string())??;
    if let Some(e) = result.get("exceptionDetails") {
        return Err(format!("reading the page failed: {}", e["text"].as_str().unwrap_or("an exception")));
    }
    let value = &result["result"]["value"];
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    Ok((text(&value[0]), text(&value[1]), text(&value[2])))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_challenge_is_a_short_page_saying_so() {
        assert!(!challenge_marker("Just a moment...", "Checking your browser before accessing.").is_empty());
        assert!(!challenge_marker("", "Verify you are human to continue.").is_empty());
        assert!(!challenge_marker("", "Access Denied. You do not have permission.").is_empty());
        // An article *about* captchas is the page the agent asked for.
        assert!(challenge_marker("A history of CAPTCHAs", &"Long piece on captcha design. ".repeat(80)).is_empty());
        assert!(challenge_marker("Cats", "A short ordinary page about cats.").is_empty());
    }
}
