//! `jarvis browser …`: the agent driving the persistent browser from the
//! shell, executed here over the server's own CDP client (`browserAct`,
//! `gql/browser.rs`). Each action connects, takes the agent's tab
//! (`AgentTab`) under the lock the read rung shares, does one thing as a
//! user would, says what came of it, and lets go — the tab, its page and its
//! login stay.
//!
//! - `goto` loads a URL as the read rung does (DOMContentLoaded, then
//!   `SETTLE`), with its challenge detection and human hand-off.
//! - `snapshot` outlines the page (`snapshot.rs`) and keeps the refs it
//!   handed out (`Refs`, in the lock), valid for that tab and document only.
//! - `click` / `type` / `press` / `select` / `scroll` act through `Input.*`
//!   events — scrolled into view, a mouse click at the element's centre
//!   (`el.click()` only when it has no box), text inserted as typing does —
//!   then watch for what followed: a navigation (waited for), a same-page URL
//!   change, a new tab (which becomes the agent's), a dialog (accepted).
//! - `screenshot` returns the image; the CLI writes it into `$JARVIS_OUT` so
//!   the `run` tool shows it to the model.
//! - `tabs` / `tab` / `new_tab` / `close_tab` move the agent's tab, which
//!   the read rung and the live view follow.
//!
//! Every action is announced on the caller's run (`browser_step`), like a
//! read. No allow/deny lists: the browser's own profile is the boundary.

use std::collections::VecDeque;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::cdp::{Cdp, Event};
use super::snapshot::{self, Refs};
use super::{AgentTab, Page, Tabs};
use crate::research::rung::{self, Browser};

/// Every action, as `browserAct` takes it.
pub const ACTIONS: &[&str] = &[
    "goto", "snapshot", "click", "type", "press", "scroll", "select", "back", "wait", "eval", "screenshot", "tabs", "tab", "new_tab",
    "close_tab",
];

/// Reaching the browser and its tab.
const ATTACH_TIMEOUT: Duration = Duration::from_secs(15);
/// One CDP command.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// A load's limit, as `goto`'s.
const PAGE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long after a click or key a navigation has to start to count as its doing.
const REACTION: Duration = Duration::from_millis(800);
/// A page's beat to update after an input that didn't navigate.
const QUIET: Duration = Duration::from_millis(400);
/// A screenshot the `run` tool still shows (its limit is 1.5 MB).
const MAX_IMAGE: usize = 1_400_000;
/// A full-page screenshot's height (the `run` tool's limit is 8000 px a side).
const MAX_SIDE: f64 = 8000.0;
const MAX_WAIT: u64 = 60;
const SNAPSHOT_CHARS: i64 = 12_000;

/// What an action came to: what the model reads, and a screenshot's bytes.
pub struct Acted {
    pub text: String,
    /// (MIME type, base64).
    pub image: Option<(String, String)>,
}

impl Acted {
    fn text(text: impl Into<String>) -> Self {
        Acted { text: text.into(), image: None }
    }
}

/// Run `action` with `args` (the `jarvis browser` command's, by its
/// parameter names) on the agent's tab; announced on `conversation`'s run.
pub async fn act(browser: &Browser, action: &str, args: &Value, conversation: Option<&str>) -> Result<Acted, String> {
    if !ACTIONS.contains(&action) {
        return Err(format!("Unknown browser action {action:?}. Actions: {}", ACTIONS.join(", ")));
    }
    let mut refs = browser.tab.lock.lock().await;
    let mut d = tokio::time::timeout(ATTACH_TIMEOUT, Driver::open(browser))
        .await
        .map_err(|_| format!("no browser attached within {}s", ATTACH_TIMEOUT.as_secs()))??;
    let announced = match action {
        "goto" | "new_tab" => str_arg(args, "url").map(|u| normalize(&u)).unwrap_or_else(|| d.tabs.page().url.clone()),
        _ => d.tabs.page().url.clone(),
    };
    let announce = |url: &str, phase: &str| crate::gql::browser::announce(&browser.registry, conversation, url, phase);
    announce(&announced, "start");
    let done = d.run(browser, &mut refs, action, args, conversation).await;
    let url = match done {
        Ok(_) => d.location().await.map(|(u, _)| u).unwrap_or(announced),
        Err(_) => announced,
    };
    announce(&url, if done.is_ok() { "done" } else { "error" });
    d.close();
    let mut acted = done?;
    if !d.notes.is_empty() {
        acted.text = format!("{}\n{}", acted.text, d.notes.join("\n"));
    }
    Ok(acted)
}

fn str_arg(args: &Value, name: &str) -> Option<String> {
    args.get(name).and_then(Value::as_str).map(str::to_string)
}

fn required(args: &Value, name: &str) -> Result<String, String> {
    str_arg(args, name).filter(|s| !s.is_empty()).ok_or_else(|| format!("missing a required argument: '{name}'"))
}

/// A URL as typed: `example.com` is `https://example.com`.
fn normalize(url: &str) -> String {
    let url = url.trim();
    if url.contains("://") || ["about:", "data:", "file:", "chrome:", "javascript:"].iter().any(|s| url.starts_with(s)) {
        return url.to_string();
    }
    let host = url.split(['/', '?', '#']).next().unwrap_or_default();
    let host = host.rsplit_once(':').filter(|(_, port)| port.chars().all(|c| c.is_ascii_digit())).map_or(host, |(h, _)| h);
    let local = host == "localhost" || host.ends_with(".localhost") || host.starts_with("127.") || host == "[::1]";
    format!("{}://{url}", if local { "http" } else { "https" })
}

fn quoted(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

/// A ref as typed: `e12`, `[e12]`.
fn as_ref(target: &str) -> Option<usize> {
    let t = target.trim().trim_start_matches('[').trim_end_matches(']');
    let n = t.strip_prefix('e')?;
    (!n.is_empty() && n.chars().all(|c| c.is_ascii_digit())).then(|| n.parse().ok()).flatten()
}

/// An element, resolved: its remote object and how to name it to the model.
struct Element {
    object: String,
    shown: String,
    role: String,
}

/// JavaScript helpers, each tagged `/*jarvis:<name>*/` (what a fake browser
/// in the tests answers by).
const DESCRIBE: &str = "const describe = e => { if (!e || !e.tagName) return ''; let s = e.tagName.toLowerCase(); \
     if (e.id) s += '#' + e.id; else if (e.name) s += '[name=' + e.name + ']'; const v = typeof e.value === 'string' && !['password', 'checkbox', 'radio', 'hidden'].includes(e.type) ? e.value : ''; \
     const t = (e.getAttribute('aria-label') || v || e.innerText || e.alt || e.title || '').trim().replace(/\\s+/g, ' ').slice(0, 60); \
     return t ? s + ' ' + JSON.stringify(t) : s; };";

fn js_describe() -> String {
    format!("function() {{ /*jarvis:describe*/ {DESCRIBE} return describe(this); }}")
}

fn js_covered() -> String {
    format!(
        "function(x, y) {{ /*jarvis:covered*/ {DESCRIBE} const hit = document.elementFromPoint(x, y); if (!hit) return null; \
         for (let n = hit; n; n = n.parentNode || n.host) if (n === this) return null; \
         for (let n = this; n; n = n.parentNode || n.host) if (n === hit) return null; return describe(hit); }}"
    )
}

const JS_CONNECTED: &str = "function() { /*jarvis:connected*/ return this.isConnected; }";
const JS_CLICK: &str = "function() { /*jarvis:click*/ this.click(); }";
const JS_CHECKED: &str = "function() { /*jarvis:checked*/ return this.tagName === 'INPUT' && ['checkbox', 'radio'].includes(this.type) ? this.checked : null; }";
const JS_FIELD: &str = "function(append) { /*jarvis:field*/ \
    const skip = ['checkbox', 'radio', 'submit', 'button', 'reset', 'file', 'image', 'hidden', 'range', 'color']; \
    const isField = e => e && (e.tagName === 'TEXTAREA' || (e.tagName === 'INPUT' && !skip.includes((e.type || '').toLowerCase())) || e.isContentEditable); \
    const e = isField(this) ? this : this.querySelector('input, textarea, [contenteditable=\"\"], [contenteditable=\"true\"]'); \
    if (!isField(e)) return 'none'; \
    e.focus(); \
    if (e.isContentEditable) { const r = document.createRange(); r.selectNodeContents(e); if (append) r.collapse(false); \
      const s = getSelection(); s.removeAllRanges(); s.addRange(r); return 'editable'; } \
    if (append) { try { const n = e.value.length; e.setSelectionRange(n, n); } catch (_) {} } else { try { e.select(); } catch (_) {} } \
    return 'field'; }";
const JS_VALUE: &str = "/*jarvis:value*/ (() => { const e = document.activeElement; if (!e) return null; \
    if (e.isContentEditable) return {value: e.innerText, password: false}; \
    return typeof e.value === 'string' ? {value: e.value, password: e.type === 'password'} : null; })()";
const JS_SET: &str = "function(text) { /*jarvis:set*/ const e = document.activeElement; if (!e || typeof e.value !== 'string') return; \
    const set = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(e), 'value'); \
    if (set && set.set) set.set.call(e, text); else e.value = text; \
    e.dispatchEvent(new Event('input', {bubbles: true})); e.dispatchEvent(new Event('change', {bubbles: true})); }";
const JS_SELECT: &str = "function(want) { /*jarvis:select*/ \
    if (this.tagName !== 'SELECT') return {error: 'not-select'}; \
    const n = s => (s || '').trim().replace(/\\s+/g, ' ').toLowerCase(); const opts = [...this.options]; \
    const text = o => (o.label || o.text || '').trim(); \
    const o = opts.find(o => o.value === want) || opts.find(o => n(text(o)) === n(want)) || opts.find(o => n(text(o)).includes(n(want))); \
    if (!o) return {error: 'no-option', options: opts.map(o => text(o) + (o.value !== text(o) ? ' (' + o.value + ')' : ''))}; \
    o.selected = true; \
    this.dispatchEvent(new Event('input', {bubbles: true})); this.dispatchEvent(new Event('change', {bubbles: true})); \
    return {label: text(o), value: o.value}; }";
const JS_LOCATION: &str = "/*jarvis:location*/ [location.href, document.title]";
const JS_INFO: &str = "/*jarvis:info*/ [document.title || '', document.body ? document.body.innerText.slice(0, 3000) : '']";
const JS_SCROLLED: &str = "/*jarvis:scrolled*/ [Math.round(scrollY), Math.round(innerHeight), \
    Math.round((document.scrollingElement || document.documentElement).scrollHeight)]";

fn js_focused() -> String {
    format!("/*jarvis:focused*/ (() => {{ {DESCRIBE} const e = document.activeElement; return e && e !== document.body ? describe(e) : ''; }})()")
}

fn js_find(selector: &str) -> String {
    match selector.strip_prefix("text=") {
        // The smallest visible element saying it, a control first.
        Some(text) => format!(
            "/*jarvis:find-text*/ (() => {{ const want = {t}.trim().toLowerCase(); \
             const say = e => (e.innerText || e.value || e.getAttribute('aria-label') || '').trim().replace(/\\s+/g, ' ').toLowerCase(); \
             const seen = e => {{ const r = e.getBoundingClientRect(); return r.width > 0 && r.height > 0; }}; \
             const controls = [...document.querySelectorAll('a, button, input[type=submit], input[type=button], [role=button], [role=link], [role=tab], [role=menuitem], [role=option], label, summary')]; \
             for (const exact of [true, false]) {{ \
               const hit = controls.find(e => seen(e) && (exact ? say(e) === want : say(e).includes(want))); if (hit) return hit; }} \
             let best = null; for (const e of document.body.querySelectorAll('*')) \
               if (seen(e) && say(e).includes(want) && (!best || best.contains(e))) best = e; \
             return best; }})()",
            t = quoted(text)
        ),
        None => format!("/*jarvis:find*/ document.querySelector({})", quoted(selector)),
    }
}

fn js_visible(selector: &str) -> String {
    match selector.strip_prefix("text=") {
        Some(text) => format!("/*jarvis:visible-text*/ !!document.body && document.body.innerText.includes({})", quoted(text)),
        None => format!(
            "/*jarvis:visible*/ (() => {{ const e = document.querySelector({}); if (!e) return false; \
             const r = e.getBoundingClientRect(); return r.width > 0 && r.height > 0 && getComputedStyle(e).visibility !== 'hidden'; }})()",
            quoted(selector)
        ),
    }
}

/// One connection to the browser for one action.
struct Driver {
    cdp: Cdp,
    events: mpsc::UnboundedReceiver<Event>,
    closed: bool,
    /// Events that came while a command was answered, for whoever watches next.
    pending: VecDeque<Event>,
    tabs: Tabs,
    tab: std::sync::Arc<AgentTab>,
    session: String,
    target: String,
    main_frame: String,
    loader: String,
    /// What else happened (dialogs), said after the action's own text.
    notes: Vec<String>,
}

/// A dialog that opened: accepted, and said.
fn handle_dialog(cdp: &Cdp, notes: &mut Vec<String>, ev: &Event) -> bool {
    if ev.method != "Page.javascriptDialogOpening" {
        return false;
    }
    let p = &ev.params;
    let mut answer = json!({"accept": true});
    if let Some(text) = p["defaultPrompt"].as_str() {
        answer["promptText"] = json!(text);
    }
    cdp.send(Some(&ev.session), "Page.handleJavaScriptDialog", answer);
    let message = crate::pystr::prefix(p["message"].as_str().unwrap_or_default(), 300).to_string();
    notes.push(format!("A {} dialog said {} — accepted.", p["type"].as_str().unwrap_or("javascript"), quoted(&message)));
    true
}

impl Driver {
    async fn open(browser: &Browser) -> Result<Self, String> {
        let endpoint = super::ensure_running(&browser.pool, &browser.http, &browser.work_dir).await?;
        let (cdp, mut events) = Cdp::connect(&browser.http, &endpoint).await?;
        let tabs = super::agent_tab(&cdp, &mut events, &browser.tab).await?;
        let Page { session, target, .. } = tabs.page().clone();
        let mut d = Driver {
            cdp,
            events,
            closed: false,
            pending: VecDeque::new(),
            tabs,
            tab: browser.tab.clone(),
            session,
            target,
            main_frame: String::new(),
            loader: String::new(),
            notes: Vec::new(),
        };
        d.enter().await?;
        Ok(d)
    }

    /// The connection goes; the tab stays — it is the session.
    fn close(&self) {
        self.cdp.send(None, "Target.detachFromTarget", json!({"sessionId": self.session}));
        self.cdp.close();
    }

    /// Page events on for the current page, and where its main frame is.
    async fn enter(&mut self) -> Result<(), String> {
        self.call("Page.enable", json!({})).await?;
        self.call("Page.setLifecycleEventsEnabled", json!({"enabled": true})).await?;
        self.frame().await
    }

    async fn frame(&mut self) -> Result<(), String> {
        let tree = self.call("Page.getFrameTree", json!({})).await?;
        let frame = &tree["frameTree"]["frame"];
        self.main_frame = frame["id"].as_str().unwrap_or_default().to_string();
        self.loader = frame["loaderId"].as_str().unwrap_or_default().to_string();
        Ok(())
    }

    /// Drive `page` from now on (the live view follows).
    async fn switch(&mut self, index: usize) -> Result<(), String> {
        self.tabs.current = index;
        let page = self.tabs.page().clone();
        // To the front first: the live view follows the choice, and a hidden tab doesn't paint.
        let _ = self.browser_call("Target.activateTarget", json!({"targetId": page.target})).await;
        self.tab.choose(&page.target);
        self.tab.remember(&self.tabs.pages);
        self.session = page.session;
        self.target = page.target;
        self.enter().await
    }

    /// A command on the current page.
    async fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let session = self.session.clone();
        self.call_in(Some(&session), method, params).await
    }

    async fn browser_call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.call_in(None, method, params).await
    }

    /// A command, with the events that come meanwhile taken in — a dialog
    /// answered at once, since the page (and this command) waits on it.
    async fn call_in(&mut self, session: Option<&str>, method: &str, params: Value) -> Result<Value, String> {
        let Driver { cdp, events, closed, pending, notes, .. } = self;
        let reply = cdp.call(session, method, params);
        tokio::pin!(reply);
        let deadline = tokio::time::sleep(CALL_TIMEOUT);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                result = &mut reply => return result,
                ev = events.recv(), if !*closed => match ev {
                    Some(ev) => {
                        if !handle_dialog(cdp, notes, &ev) {
                            pending.push_back(ev);
                        }
                    }
                    None => *closed = true,
                },
                _ = &mut deadline => return Err(format!("{method}: the browser didn't answer within {} s", CALL_TIMEOUT.as_secs())),
            }
        }
    }

    /// The next event before `until` (dialogs answered on the way).
    async fn next_event(&mut self, until: Instant) -> Option<Event> {
        if let Some(ev) = self.pending.pop_front() {
            return Some(ev);
        }
        loop {
            if self.closed {
                return None;
            }
            match tokio::time::timeout_at(until, self.events.recv()).await {
                Ok(Some(ev)) => {
                    if !handle_dialog(&self.cdp, &mut self.notes, &ev) {
                        return Some(ev);
                    }
                }
                Ok(None) => {
                    self.closed = true;
                    return None;
                }
                Err(_) => return None,
            }
        }
    }

    /// Let `d` pass, answering dialogs.
    async fn pause(&mut self, d: Duration) {
        let until = Instant::now() + d;
        while self.next_event(until).await.is_some() {}
        tokio::time::sleep_until(until).await;
    }

    /// An expression's value (awaited); a thrown error is the error.
    async fn eval(&mut self, expression: &str) -> Result<Value, String> {
        let result = self
            .call("Runtime.evaluate", json!({"expression": expression, "returnByValue": true, "awaitPromise": true, "userGesture": true}))
            .await?;
        thrown(&result)?;
        Ok(result["result"]["value"].clone())
    }

    async fn call_on(&mut self, object: &str, function: &str, args: &[Value]) -> Result<Value, String> {
        let arguments: Vec<Value> = args.iter().map(|v| json!({"value": v})).collect();
        let result = self
            .call(
                "Runtime.callFunctionOn",
                json!({"objectId": object, "functionDeclaration": function, "arguments": arguments,
                       "returnByValue": true, "awaitPromise": true, "userGesture": true}),
            )
            .await?;
        thrown(&result)?;
        Ok(result["result"]["value"].clone())
    }

    /// The page's URL and title.
    async fn location(&mut self) -> Result<(String, String), String> {
        let v = self.eval(JS_LOCATION).await?;
        Ok((v[0].as_str().unwrap_or_default().to_string(), v[1].as_str().unwrap_or_default().to_string()))
    }

    async fn here(&mut self) -> String {
        match self.location().await {
            Ok((url, title)) if title.is_empty() => url,
            Ok((url, title)) => format!("{url} — {}", quoted(&title)),
            Err(e) => format!("(the page didn't say where it is: {e})"),
        }
    }

    // ── Elements ────────────────────────────────────────────────────────────

    /// A ref from the last snapshot of this document, or a selector.
    async fn element(&mut self, refs: &Refs, target: &str) -> Result<Element, String> {
        let target = target.trim();
        if target.is_empty() {
            return Err("missing a required argument: 'target'".into());
        }
        if let Some(n) = as_ref(target) {
            let name = format!("e{n}");
            if !refs.taken {
                return Err(format!(
                    "There is no snapshot yet, so no {name}: `jarvis browser snapshot` lists the refs (or give a CSS selector)."
                ));
            }
            if refs.target != self.target {
                return Err(format!("{name} is from a snapshot of another tab — take a new snapshot (`jarvis browser snapshot`)."));
            }
            if refs.loader != self.loader {
                return Err(format!("{name} is stale: the page has navigated since the snapshot — take a new one (`jarvis browser snapshot`)."));
            }
            let Some(node) = n.checked_sub(1).and_then(|i| refs.nodes.get(i)) else {
                return Err(match refs.nodes.len() {
                    0 => format!("There is no {name}: the last snapshot had no refs."),
                    k => format!("There is no {name} in the last snapshot (e1–e{k})."),
                });
            };
            let stale = || format!("{name} is stale: that element is gone from the page since the snapshot — take a new one (`jarvis browser snapshot`).");
            let resolved = self.call("DOM.resolveNode", json!({"backendNodeId": node.backend})).await.map_err(|_| stale())?;
            let object = resolved["object"]["objectId"].as_str().ok_or_else(stale)?.to_string();
            if self.call_on(&object, JS_CONNECTED, &[]).await? != json!(true) {
                return Err(stale());
            }
            let shown = match node.name.as_str() {
                "" => format!("[{name}] {}", node.role),
                n => format!("[{name}] {} {}", node.role, quoted(n)),
            };
            return Ok(Element { object, shown, role: node.role.clone() });
        }
        let result = self.call("Runtime.evaluate", json!({"expression": js_find(target), "returnByValue": false})).await?;
        if let Err(e) = thrown(&result) {
            return Err(format!("{} isn't a selector the page takes: {e}", quoted(target)));
        }
        let Some(object) = result["result"]["objectId"].as_str().filter(|_| result["result"]["subtype"] != "null").map(str::to_string) else {
            return Err(format!("Nothing on the page matches {}.", quoted(target)));
        };
        let described = self.call_on(&object, &js_describe(), &[]).await.ok();
        let described = described.as_ref().and_then(Value::as_str).unwrap_or_default();
        Ok(Element { object, shown: format!("{} ({described})", quoted(target)), role: String::new() })
    }

    /// The element's centre on screen, scrolled into view; None without a box.
    async fn centre(&mut self, el: &Element) -> Option<(f64, f64)> {
        let _ = self.call("DOM.scrollIntoViewIfNeeded", json!({"objectId": el.object})).await;
        let quads = self.call("DOM.getContentQuads", json!({"objectId": el.object})).await.ok()?;
        quads["quads"].as_array()?.iter().find_map(|q| {
            let p: Vec<f64> = q.as_array()?.iter().filter_map(Value::as_f64).collect();
            if p.len() != 8 {
                return None;
            }
            let area = ((p[0] - p[4]) * (p[3] - p[7]) - (p[2] - p[6]) * (p[1] - p[5])).abs() / 2.0;
            (area > 1.0).then(|| ((p[0] + p[2] + p[4] + p[6]) / 4.0, (p[1] + p[3] + p[5] + p[7]) / 4.0))
        })
    }

    async fn mouse(&mut self, kind: &str, x: f64, y: f64, extra: Value) -> Result<(), String> {
        let mut params = json!({"type": kind, "x": x, "y": y, "modifiers": 0});
        for (k, v) in extra.as_object().into_iter().flatten() {
            params[k] = v.clone();
        }
        self.call("Input.dispatchMouseEvent", params).await.map(drop)
    }

    // ── What followed ───────────────────────────────────────────────────────

    /// What a click or key led to, waited for: a navigation, a same-page URL
    /// change, a new tab (now the agent's), or nothing.
    async fn observe(&mut self) -> Result<String, String> {
        let window = Instant::now() + REACTION;
        let (mut navigating, mut same_page, mut opened) = (false, None::<String>, None::<Page>);
        while let Some(ev) = self.next_event(window).await {
            let main = ev.params["frameId"] == self.main_frame.as_str();
            if ev.session == self.session {
                match ev.method.as_str() {
                    "Page.frameRequestedNavigation" if main && ev.params["disposition"].as_str().is_none_or(|d| d == "currentTab") => navigating = true,
                    "Page.frameStartedNavigating" | "Page.frameStartedLoading" if main => navigating = true,
                    "Page.lifecycleEvent" if main && ev.params["name"] == "init" => navigating = true,
                    "Page.frameNavigated" if ev.params["frame"]["parentId"].is_null() => navigating = true,
                    "Page.navigatedWithinDocument" if main => same_page = ev.params["url"].as_str().map(str::to_string),
                    _ => {}
                }
            } else if let Some(page) = super::attached(&ev).filter(|p| p.target != self.target) {
                opened = Some(page);
            }
            if navigating {
                break;
            }
        }
        if let Some(page) = opened {
            self.pause(rung::SETTLE).await;
            let info = self.browser_call("Target.getTargetInfo", json!({"targetId": page.target})).await.unwrap_or_default();
            self.tabs.pages.push(page);
            let index = self.tabs.pages.len() - 1;
            self.switch(index).await?;
            let url = info["targetInfo"]["url"].as_str().unwrap_or_default().to_string();
            return Ok(format!("opened a new tab [{index}] — now driving it: {}", self.here().await.replace("about:blank", &url)));
        }
        if navigating {
            let loaded = self.loaded(None, Instant::now() + PAGE_TIMEOUT).await;
            self.pause(rung::SETTLE).await;
            let _ = self.frame().await;
            let still = if loaded { "" } else { " (still loading after 30 s)" };
            return Ok(format!("navigated to {}{still}", self.here().await));
        }
        self.pause(QUIET).await;
        Ok(match same_page {
            Some(url) => format!("the URL changed to {url} (same page)"),
            None => "no navigation".to_string(),
        })
    }

    /// Until the main frame's DOM is loaded (by `loader` when given), or a
    /// same-document or cache-restored navigation is done.
    async fn loaded(&mut self, loader: Option<&str>, until: Instant) -> bool {
        while let Some(ev) = self.next_event(until).await {
            if ev.session != self.session {
                continue;
            }
            let main = ev.params["frameId"] == self.main_frame.as_str();
            match ev.method.as_str() {
                "Page.lifecycleEvent"
                    if ev.params["name"] == "DOMContentLoaded" && (main || loader.is_some()) && loader.is_none_or(|l| ev.params["loaderId"] == l) =>
                {
                    return true;
                }
                "Page.domContentEventFired" | "Page.loadEventFired" if loader.is_none() => return true,
                "Page.navigatedWithinDocument" if main && loader.is_none() => return true,
                _ => {}
            }
        }
        false
    }

    // ── Actions ─────────────────────────────────────────────────────────────

    async fn run(
        &mut self,
        browser: &Browser,
        refs: &mut Refs,
        action: &str,
        args: &Value,
        conversation: Option<&str>,
    ) -> Result<Acted, String> {
        match action {
            "goto" => self.goto(browser, &required(args, "url")?, conversation).await.map(Acted::text),
            "snapshot" => self.snapshot(refs, args).await.map(Acted::text),
            "click" => {
                let el = self.element(refs, &required(args, "target")?).await?;
                self.click(&el).await.map(Acted::text)
            }
            "type" => {
                let el = self.element(refs, &required(args, "target")?).await?;
                let text = str_arg(args, "text").ok_or("missing a required argument: 'text'")?;
                let flag = |k: &str| args.get(k).and_then(Value::as_bool).unwrap_or(false);
                self.type_into(&el, &text, flag("append"), flag("submit")).await.map(Acted::text)
            }
            "press" => self.press(&required(args, "key")?).await.map(Acted::text),
            "scroll" => self.scroll(refs, str_arg(args, "target").as_deref().unwrap_or("down")).await.map(Acted::text),
            "select" => {
                let el = self.element(refs, &required(args, "target")?).await?;
                self.select(&el, &str_arg(args, "value").ok_or("missing a required argument: 'value'")?).await.map(Acted::text)
            }
            "back" => self.back().await.map(Acted::text),
            "wait" => {
                let timeout = args.get("timeout").and_then(Value::as_f64).unwrap_or(10.0);
                self.wait(&required(args, "target")?, timeout).await.map(Acted::text)
            }
            "eval" => self.evaluate(&required(args, "js")?).await.map(Acted::text),
            "screenshot" => self.screenshot(args.get("full").and_then(Value::as_bool).unwrap_or(false)).await,
            "tabs" => Ok(Acted::text(self.list_tabs())),
            "tab" => {
                let index = index_arg(args, "index")?.ok_or("missing a required argument: 'index'")?;
                self.tab_to(index).await.map(Acted::text)
            }
            "new_tab" => self.new_tab(browser, str_arg(args, "url").filter(|u| !u.is_empty()), conversation).await.map(Acted::text),
            "close_tab" => self.close_tab(index_arg(args, "index")?).await.map(Acted::text),
            _ => unreachable!("checked in act"),
        }
    }

    async fn navigate(&mut self, url: &str) -> Result<bool, String> {
        let nav = self.call("Page.navigate", json!({"url": url})).await?;
        if let Some(error) = nav["errorText"].as_str().filter(|e| !e.is_empty()) {
            return Err(format!("{error} at {url}"));
        }
        // No loader: a same-document navigation, already done.
        let loaded = match nav["loaderId"].as_str().filter(|l| !l.is_empty()).map(str::to_string) {
            Some(loader) => self.loaded(Some(&loader), Instant::now() + PAGE_TIMEOUT).await,
            None => true,
        };
        if !loaded && self.closed {
            return Err("the browser connection closed".into());
        }
        self.pause(rung::SETTLE).await;
        self.frame().await?;
        Ok(loaded)
    }

    async fn goto(&mut self, browser: &Browser, url: &str, conversation: Option<&str>) -> Result<String, String> {
        let url = normalize(url);
        let loaded = self.navigate(&url).await?;
        let still = if loaded { "" } else { " (still loading after 30 s)" };
        let mut out = format!("Navigated to {}{still}", self.here().await);
        let info = self.eval(JS_INFO).await.unwrap_or_default();
        let marker = rung::challenge_marker(info[0].as_str().unwrap_or_default(), info[1].as_str().unwrap_or_default());
        if marker.is_empty() {
            return Ok(out);
        }
        tracing::info!("browser: challenge on {url} ({marker:?}) — asking for a human");
        let has_conversation = conversation.is_some_and(|c| !c.is_empty());
        if browser.ask_human(&url, marker, conversation).await {
            self.pause(rung::SETTLE).await;
            let _ = self.frame().await;
            out = format!(
                "{out}\nIt was a challenge page ({}); a human cleared it in the browser window. Now on {}",
                quoted(marker),
                self.here().await
            );
        } else if has_conversation {
            out.push_str(&format!(
                "\nThis is a challenge page ({}) and a human did not clear it: the site is refusing automation for now.",
                quoted(marker)
            ));
        } else {
            out.push_str(&format!(
                "\nThis looks like a challenge page ({}): a human has to clear it in the browser window — there is no conversation to ask in.",
                quoted(marker)
            ));
        }
        Ok(out)
    }

    async fn snapshot(&mut self, refs: &mut Refs, args: &Value) -> Result<String, String> {
        let max = args.get("max_chars").and_then(Value::as_i64).unwrap_or(SNAPSHOT_CHARS).max(200) as usize;
        let offset = args.get("offset").and_then(Value::as_i64).unwrap_or(0).max(0) as usize;
        let root = match str_arg(args, "selector").filter(|s| !s.trim().is_empty()) {
            Some(selector) => {
                let el = self.element(refs, &selector).await?;
                let node = self.call("DOM.describeNode", json!({"objectId": el.object})).await?;
                Some(node["node"]["backendNodeId"].as_i64().ok_or("that element has no DOM node")?)
            }
            None => None,
        };
        let tree = self.call("Accessibility.getFullAXTree", json!({})).await?;
        let nodes = tree["nodes"].as_array().cloned().unwrap_or_default();
        let (url, title) = self.location().await?;
        let shot = snapshot::outline(&nodes, root, &url)?;
        *refs = Refs { target: self.target.clone(), loader: self.loader.clone(), nodes: shot.refs, taken: true };
        let title = if title.is_empty() { shot.title } else { title };
        let body = if shot.text.is_empty() { "(nothing on the page to outline)".to_string() } else { snapshot::window(&shot.text, max, offset) };
        Ok(format!("Page: {title}\nURL: {url}\n\n{body}"))
    }

    async fn click(&mut self, el: &Element) -> Result<String, String> {
        let mut out = format!("Clicked {}", el.shown);
        match self.centre(el).await {
            Some((x, y)) => {
                if let Ok(Value::String(over)) = self.call_on(&el.object, &js_covered(), &[json!(x), json!(y)]).await {
                    out.push_str(&format!(" (its centre was covered by {over}, which got the click)"));
                }
                self.mouse("mouseMoved", x, y, json!({"button": "none"})).await?;
                self.mouse("mousePressed", x, y, json!({"button": "left", "buttons": 1, "clickCount": 1})).await?;
                self.mouse("mouseReleased", x, y, json!({"button": "left", "buttons": 0, "clickCount": 1})).await?;
            }
            None => {
                self.call_on(&el.object, JS_CLICK, &[]).await?;
                out.push_str(" (it has no box on the page, so by script)");
            }
        }
        let checked = self.call_on(&el.object, JS_CHECKED, &[]).await.unwrap_or_default();
        let effect = self.observe().await?;
        let state = match checked {
            Value::Bool(true) => " — now checked",
            Value::Bool(false) => " — now unchecked",
            _ => "",
        };
        Ok(format!("{out}{state} — {effect}"))
    }

    async fn type_into(&mut self, el: &Element, text: &str, append: bool, submit: bool) -> Result<String, String> {
        let _ = self.call("DOM.scrollIntoViewIfNeeded", json!({"objectId": el.object})).await;
        let kind = self.call_on(&el.object, JS_FIELD, &[json!(append)]).await?;
        if kind == "none" {
            let what = if el.role.is_empty() { "a text field".to_string() } else { format!("a text field (it is a {})", el.role) };
            return Err(format!("{} is not {what} — `type` needs an input, a textarea or an editable element.", el.shown));
        }
        if text.is_empty() {
            if !append {
                self.key("Backspace").await?;
            }
        } else {
            self.call("Input.insertText", json!({"text": text})).await?;
        }
        let mut value = self.eval(JS_VALUE).await.unwrap_or_default();
        // A field that kept its old text (or took none): set it as a framework expects.
        if kind == "field" && !append && value["value"].as_str().is_some_and(|v| v != text) {
            self.eval(&format!("({JS_SET})({})", quoted(text))).await?;
            value = self.eval(JS_VALUE).await.unwrap_or_default();
        }
        let shown_value = match (value["value"].as_str(), value["password"].as_bool()) {
            (Some(v), Some(true)) => format!("{} characters (a password)", v.chars().count()),
            (Some(v), _) => quoted(crate::pystr::prefix(v, 200)),
            _ => "unreadable".to_string(),
        };
        let mut out = format!("Typed {} characters into {} — its value is now {shown_value}", text.chars().count(), el.shown);
        if submit {
            self.key("Enter").await?;
            out.push_str(&format!("\nPressed Enter — {}", self.observe().await?));
        }
        Ok(out)
    }

    /// A key (or a combination) pressed and released.
    async fn key(&mut self, spec: &str) -> Result<(), String> {
        let (key, modifiers) = parse_key(spec)?;
        let typing = key.text.is_some() && modifiers & (1 | 2 | 4) == 0;
        let mut down = json!({
            "type": if typing { "keyDown" } else { "rawKeyDown" },
            "key": key.key, "code": key.code, "modifiers": modifiers,
            "windowsVirtualKeyCode": key.key_code, "nativeVirtualKeyCode": key.key_code,
        });
        if let Some(text) = key.text.as_ref().filter(|_| typing) {
            down["text"] = json!(text);
            down["unmodifiedText"] = json!(text);
        }
        // macOS edits by command, not by key.
        if cfg!(target_os = "macos") && modifiers & 4 != 0 {
            let command = match key.key.to_lowercase().as_str() {
                "a" => Some("selectAll"),
                "c" => Some("copy"),
                "v" => Some("paste"),
                "x" => Some("cut"),
                "z" => Some("undo"),
                _ => None,
            };
            if let Some(command) = command {
                down["commands"] = json!([command]);
            }
        }
        self.call("Input.dispatchKeyEvent", down).await?;
        let up = json!({"type": "keyUp", "key": key.key, "code": key.code, "modifiers": modifiers,
                        "windowsVirtualKeyCode": key.key_code, "nativeVirtualKeyCode": key.key_code});
        self.call("Input.dispatchKeyEvent", up).await.map(drop)
    }

    async fn press(&mut self, spec: &str) -> Result<String, String> {
        self.key(spec).await?;
        let effect = self.observe().await?;
        let focused = self.eval(&js_focused()).await.unwrap_or_default();
        let focused = focused.as_str().filter(|f| !f.is_empty()).map(|f| format!(" (focus on {f})")).unwrap_or_default();
        Ok(format!("Pressed {spec} — {effect}{focused}"))
    }

    async fn scroll(&mut self, refs: &Refs, target: &str) -> Result<String, String> {
        let before = self.eval(JS_SCROLLED).await?;
        match target.trim().to_lowercase().as_str() {
            way @ ("down" | "up") => {
                let height = before[1].as_f64().unwrap_or(800.0);
                let width = self.eval("/*jarvis:width*/ innerWidth").await?.as_f64().unwrap_or(1000.0);
                let delta = if way == "down" { height * 0.8 } else { -height * 0.8 };
                self.mouse("mouseWheel", width / 2.0, height / 2.0, json!({"deltaX": 0, "deltaY": delta})).await?;
                self.pause(Duration::from_millis(500)).await;
            }
            way @ ("top" | "bottom") => {
                let to = if way == "top" { "0" } else { "(document.scrollingElement || document.documentElement).scrollHeight" };
                self.eval(&format!("/*jarvis:scroll-to*/ window.scrollTo(0, {to})")).await?;
                self.pause(Duration::from_millis(300)).await;
            }
            _ => {
                let el = self.element(refs, target).await?;
                self.call("DOM.scrollIntoViewIfNeeded", json!({"objectId": el.object})).await?;
                self.pause(Duration::from_millis(300)).await;
                let at = self.eval(JS_SCROLLED).await?;
                return Ok(format!("Scrolled {} into view — {}", el.shown, position(&at)));
            }
        }
        let after = self.eval(JS_SCROLLED).await?;
        if after[0] == before[0] {
            return Ok(format!(
                "Scrolled {target} — the page didn't move ({}; or what scrolled was a panel under the pointer)",
                position(&after)
            ));
        }
        Ok(format!("Scrolled {target} — {}", position(&after)))
    }

    async fn select(&mut self, el: &Element, value: &str) -> Result<String, String> {
        let chosen = self.call_on(&el.object, JS_SELECT, &[json!(value)]).await?;
        match chosen["error"].as_str() {
            Some("not-select") => Err(format!(
                "{} is not a <select> — for a custom dropdown, click it, then click the option (snapshot to see them).",
                el.shown
            )),
            Some(_) => {
                let options: Vec<String> = chosen["options"].as_array().into_iter().flatten().filter_map(|o| o.as_str().map(str::to_string)).collect();
                let more = options.len().saturating_sub(40);
                let mut list = options.into_iter().take(40).collect::<Vec<_>>().join(" | ");
                if more > 0 {
                    list.push_str(&format!(" | …(+{more})"));
                }
                Err(format!("{} has no option {}. Its options: {list}", el.shown, quoted(value)))
            }
            None => {
                let label = chosen["label"].as_str().unwrap_or_default();
                let effect = self.observe().await?;
                Ok(format!("Selected {} (value {}) in {} — {effect}", quoted(label), quoted(chosen["value"].as_str().unwrap_or_default()), el.shown))
            }
        }
    }

    async fn back(&mut self) -> Result<String, String> {
        let history = self.call("Page.getNavigationHistory", json!({})).await?;
        let at = history["currentIndex"].as_i64().unwrap_or(0);
        if at <= 0 {
            return Err("Nothing to go back to: this is the first page in the tab's history.".into());
        }
        let entry = history["entries"][(at - 1) as usize]["id"].clone();
        self.call("Page.navigateToHistoryEntry", json!({"entryId": entry})).await?;
        let loaded = self.loaded(None, Instant::now() + PAGE_TIMEOUT).await;
        self.pause(rung::SETTLE).await;
        self.frame().await?;
        let still = if loaded { "" } else { " (still loading after 30 s)" };
        Ok(format!("Went back to {}{still}", self.here().await))
    }

    async fn wait(&mut self, target: &str, timeout: f64) -> Result<String, String> {
        if let Some(ms) = duration_ms(target) {
            let ms = ms.min(MAX_WAIT * 1000);
            self.pause(Duration::from_millis(ms)).await;
            return Ok(format!("Waited {ms} ms — on {}", self.here().await));
        }
        let limit = Duration::from_secs_f64(timeout.clamp(0.0, MAX_WAIT as f64));
        let started = Instant::now();
        let probe = js_visible(target);
        loop {
            match self.eval(&probe).await {
                Ok(Value::Bool(true)) => {
                    return Ok(format!("{} is there (after {:.1} s)", quoted(target), started.elapsed().as_secs_f64()));
                }
                Ok(_) => {}
                Err(e) if e.contains("SyntaxError") || e.contains("not a valid selector") => {
                    return Err(format!("{} isn't a selector the page takes: {e}", quoted(target)));
                }
                // A page between documents has no context to evaluate in yet.
                Err(_) => {}
            }
            if started.elapsed() >= limit {
                return Err(format!("{} did not appear within {} s — on {}", quoted(target), limit.as_secs_f64(), self.here().await));
            }
            self.pause(Duration::from_millis(250)).await;
        }
    }

    async fn evaluate(&mut self, js: &str) -> Result<String, String> {
        // replMode: `await` and `let` at the top, as in the console — but a
        // promise value comes back unawaited, so it is awaited here.
        let result = self
            .call("Runtime.evaluate", json!({"expression": js, "returnByValue": false, "awaitPromise": true, "replMode": true, "userGesture": true}))
            .await?;
        thrown(&result)?;
        let mut r = result["result"].clone();
        if let Some(object) = r["objectId"].as_str().map(str::to_string) {
            let by_value = if r["subtype"] == "promise" {
                self.call("Runtime.awaitPromise", json!({"promiseObjectId": object, "returnByValue": true})).await?
            } else if r["subtype"] == "node" {
                return Ok(r["description"].as_str().unwrap_or("a DOM node").to_string());
            } else {
                self.call("Runtime.callFunctionOn", json!({"objectId": object, "functionDeclaration": "function() { return this; }", "returnByValue": true}))
                    .await?
            };
            thrown(&by_value)?;
            r = by_value["result"].clone();
        }
        if let Some(raw) = r["unserializableValue"].as_str() {
            return Ok(raw.to_string());
        }
        Ok(match &r["value"] {
            _ if r["type"] == "undefined" => "undefined".into(),
            Value::String(s) => s.clone(),
            v @ (Value::Array(_) | Value::Object(_)) => serde_json::to_string_pretty(v).unwrap_or_default(),
            v => v.to_string(),
        })
    }

    async fn screenshot(&mut self, full: bool) -> Result<Acted, String> {
        // A background tab doesn't paint.
        let _ = self.call("Page.bringToFront", json!({})).await;
        let metrics = self.call("Page.getLayoutMetrics", json!({})).await?;
        let ratio = self.eval("/*jarvis:ratio*/ window.devicePixelRatio").await.ok().and_then(|v| v.as_f64()).filter(|r| *r > 0.0).unwrap_or(1.0);
        let view = &metrics["cssVisualViewport"];
        let content = &metrics["cssContentSize"];
        let num = |v: &Value| v.as_f64().unwrap_or(0.0);
        let (clip, what) = if full {
            let (w, h) = (num(&content["width"]).min(MAX_SIDE), num(&content["height"]));
            let cut = if h > MAX_SIDE { format!(", cut at {MAX_SIDE} of {h} px") } else { String::new() };
            (json!({"x": 0, "y": 0, "width": w, "height": h.min(MAX_SIDE), "scale": 1.0 / ratio}), format!("the full page{cut}"))
        } else {
            let clip = json!({"x": num(&view["pageX"]), "y": num(&view["pageY"]), "width": num(&view["clientWidth"]),
                              "height": num(&view["clientHeight"]), "scale": 1.0 / ratio});
            (clip, "the viewport".to_string())
        };
        let (w, h) = (num(&clip["width"]).round(), num(&clip["height"]).round());
        let mut shot = None;
        for (format, quality) in [("png", None), ("jpeg", Some(75)), ("jpeg", Some(45))] {
            let mut params = json!({"format": format, "clip": clip, "captureBeyondViewport": full, "fromSurface": true});
            if let Some(q) = quality {
                params["quality"] = json!(q);
            }
            let data = self.call("Page.captureScreenshot", params).await?["data"].as_str().unwrap_or_default().to_string();
            let fits = data.len() / 4 * 3 <= MAX_IMAGE;
            shot = Some((format!("image/{format}"), data));
            if fits {
                break;
            }
        }
        let (url, _) = self.location().await.unwrap_or_default();
        Ok(Acted { text: format!("{w}×{h} px, {what} of {url}"), image: shot })
    }

    fn list_tabs(&self) -> String {
        self.tabs
            .pages
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let mark = if i == self.tabs.current { '*' } else { ' ' };
                let title = if p.title.is_empty() || p.title == p.url { String::new() } else { format!(" — {}", quoted(&p.title)) };
                format!("{mark} [{i}] {}{title}", p.url)
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn check_index(&self, index: usize) -> Result<(), String> {
        let n = self.tabs.pages.len();
        if index >= n {
            return Err(format!("There is no tab [{index}]: the browser has {n} (0–{}) — `jarvis browser tabs` lists them.", n - 1));
        }
        Ok(())
    }

    async fn tab_to(&mut self, index: usize) -> Result<String, String> {
        self.check_index(index)?;
        self.switch(index).await?;
        Ok(format!("Now on tab [{index}]: {}", self.here().await))
    }

    async fn new_tab(&mut self, browser: &Browser, url: Option<String>, conversation: Option<&str>) -> Result<String, String> {
        let created = self.browser_call("Target.createTarget", json!({"url": "about:blank"})).await?;
        let target = created["targetId"].as_str().unwrap_or_default().to_string();
        let until = Instant::now() + ATTACH_TIMEOUT;
        let page = loop {
            let ev = self.next_event(until).await.ok_or("the new tab never attached")?;
            if let Some(page) = super::attached(&ev).filter(|p| p.target == target) {
                break page;
            }
        };
        self.tabs.pages.push(page);
        let index = self.tabs.pages.len() - 1;
        self.switch(index).await?;
        match url {
            Some(url) => Ok(format!("Opened tab [{index}]\n{}", self.goto(browser, &url, conversation).await?)),
            None => Ok(format!("Opened tab [{index}] (blank) — now driving it")),
        }
    }

    async fn close_tab(&mut self, index: Option<usize>) -> Result<String, String> {
        let index = index.unwrap_or(self.tabs.current);
        self.check_index(index)?;
        if self.tabs.pages.len() == 1 {
            return Err("That is the only tab, and the browser keeps one: `jarvis browser goto about:blank` empties it.".into());
        }
        let closing = self.tabs.pages[index].clone();
        let mut current = self.tabs.current;
        if index == current {
            // The live view moves before the tab goes, so it follows rather than ends.
            current = if index > 0 { index - 1 } else { 1 };
            self.switch(current).await?;
        }
        self.browser_call("Target.closeTarget", json!({"targetId": closing.target})).await?;
        self.tabs.pages.remove(index);
        self.tab.remember(&self.tabs.pages);
        if current > index {
            current -= 1;
        }
        self.tabs.current = current;
        Ok(format!("Closed tab [{index}] ({}); now on tab [{current}]: {}", closing.url, self.here().await))
    }
}

/// A thrown exception's text, as the console shows it.
fn thrown(result: &Value) -> Result<(), String> {
    let Some(details) = result.get("exceptionDetails") else { return Ok(()) };
    let text = details["exception"]["description"]
        .as_str()
        .or_else(|| details["text"].as_str())
        .unwrap_or("an exception")
        .lines()
        .next()
        .unwrap_or_default();
    Err(text.to_string())
}

fn position(at: &Value) -> String {
    let (y, view, height) = (at[0].as_i64().unwrap_or(0), at[1].as_i64().unwrap_or(0), at[2].as_i64().unwrap_or(0));
    format!("showing {y}–{} of {height} px", (y + view).min(height.max(y + view)))
}

/// `2000`, `2000ms`, `2s`, `1.5s`: milliseconds.
fn duration_ms(spec: &str) -> Option<u64> {
    let s = spec.trim().to_lowercase();
    if let Some(ms) = s.strip_suffix("ms") {
        return ms.trim().parse::<f64>().ok().filter(|v| *v >= 0.0).map(|v| v as u64);
    }
    if let Some(secs) = s.strip_suffix('s') {
        return secs.trim().parse::<f64>().ok().filter(|v| *v >= 0.0).map(|v| (v * 1000.0) as u64);
    }
    s.parse::<f64>().ok().filter(|v| *v >= 0.0).map(|v| v as u64)
}

fn index_arg(args: &Value, name: &str) -> Result<Option<usize>, String> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_u64().map(|n| Some(n as usize)).ok_or_else(|| format!("{name} must be a tab number (0, 1, …), not {v}")),
    }
}

/// A key as `Input.dispatchKeyEvent` wants it.
#[derive(Debug, PartialEq)]
struct Key {
    key: String,
    code: String,
    key_code: i64,
    text: Option<String>,
}

/// `Enter`, `Shift+Tab`, `Control+a`, `a`: the key and the modifier bits
/// (Alt 1, Control 2, Meta 4, Shift 8).
fn parse_key(spec: &str) -> Result<(Key, i64), String> {
    let parts: Vec<&str> = spec.split('+').map(str::trim).collect();
    let (name, mods) = match parts.as_slice() {
        [.., ""] if spec.ends_with('+') && spec.len() > 1 => ("+", &parts[..parts.len() - 2]),
        [mods @ .., name] => (*name, mods),
        [] => ("", &[][..]),
    };
    let mut modifiers = 0;
    for m in mods {
        modifiers |= match m.to_lowercase().as_str() {
            "alt" | "option" => 1,
            "control" | "ctrl" => 2,
            "meta" | "cmd" | "command" => 4,
            "shift" => 8,
            other => return Err(format!("Unknown modifier {other:?} in {spec:?}: Alt, Control, Meta, Shift.")),
        };
    }
    let named = |key: &str, code: &str, kc: i64, text: Option<&str>| Key { key: key.into(), code: code.into(), key_code: kc, text: text.map(String::from) };
    let key = match name.to_lowercase().as_str() {
        "enter" | "return" => named("Enter", "Enter", 13, Some("\r")),
        "tab" => named("Tab", "Tab", 9, None),
        "escape" | "esc" => named("Escape", "Escape", 27, None),
        "backspace" => named("Backspace", "Backspace", 8, None),
        "delete" | "del" => named("Delete", "Delete", 46, None),
        "space" | " " => named(" ", "Space", 32, Some(" ")),
        "arrowup" | "up" => named("ArrowUp", "ArrowUp", 38, None),
        "arrowdown" | "down" => named("ArrowDown", "ArrowDown", 40, None),
        "arrowleft" | "left" => named("ArrowLeft", "ArrowLeft", 37, None),
        "arrowright" | "right" => named("ArrowRight", "ArrowRight", 39, None),
        "pageup" => named("PageUp", "PageUp", 33, None),
        "pagedown" => named("PageDown", "PageDown", 34, None),
        "home" => named("Home", "Home", 36, None),
        "end" => named("End", "End", 35, None),
        "insert" => named("Insert", "Insert", 45, None),
        f if f.len() >= 2 && f.starts_with('f') && f[1..].parse::<i64>().is_ok_and(|n| (1..=12).contains(&n)) => {
            let n: i64 = f[1..].parse().unwrap_or(1);
            Key { key: format!("F{n}"), code: format!("F{n}"), key_code: 111 + n, text: None }
        }
        _ if name.chars().count() == 1 => {
            let c = name.chars().next().unwrap_or(' ');
            let shifted = modifiers & 8 != 0;
            let text = if shifted { c.to_uppercase().to_string() } else { c.to_string() };
            let (code, kc) = match c {
                'a'..='z' | 'A'..='Z' => (format!("Key{}", c.to_ascii_uppercase()), c.to_ascii_uppercase() as i64),
                '0'..='9' => (format!("Digit{c}"), c as i64),
                _ => (String::new(), 0),
            };
            Key { key: text.clone(), code, key_code: kc, text: Some(text) }
        }
        _ => {
            return Err(format!(
                "Unknown key {spec:?}. Keys: Enter, Tab, Escape, Backspace, Delete, Space, ArrowUp/Down/Left/Right, PageUp, PageDown, Home, \
                 End, F1–F12 or one character, with modifiers like Shift+Tab or Control+a."
            ));
        }
    };
    Ok((key, modifiers))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_named_as_a_keyboard_sends_them() {
        let (enter, m) = parse_key("Enter").unwrap();
        assert_eq!((enter.key.as_str(), enter.key_code, enter.text.as_deref(), m), ("Enter", 13, Some("\r"), 0));
        let (tab, m) = parse_key("Shift+Tab").unwrap();
        assert_eq!((tab.code.as_str(), m), ("Tab", 8));
        let (a, m) = parse_key("ctrl+a").unwrap();
        assert_eq!((a.code.as_str(), a.key_code, m), ("KeyA", 65, 2));
        assert_eq!(parse_key("PageDown").unwrap().0.key_code, 34);
        assert_eq!(parse_key("down").unwrap().0.key, "ArrowDown");
        assert_eq!(parse_key("F5").unwrap().0.key_code, 116);
        assert_eq!(parse_key("Control++").unwrap(), (Key { key: "+".into(), code: String::new(), key_code: 0, text: Some("+".into()) }, 2));
        assert!(parse_key("Hyper+x").unwrap_err().contains("Unknown modifier"));
        assert!(parse_key("Banana").unwrap_err().starts_with("Unknown key \"Banana\""));
    }

    #[test]
    fn refs_urls_and_waits_read_as_typed() {
        assert_eq!(as_ref("e12"), Some(12));
        assert_eq!(as_ref("[e3]"), Some(3));
        assert_eq!(as_ref("#e3"), None);
        assert_eq!(as_ref("e"), None);
        assert_eq!(normalize("example.com/x"), "https://example.com/x");
        assert_eq!(normalize("http://a.test"), "http://a.test");
        assert_eq!(normalize("about:blank"), "about:blank");
        assert_eq!(normalize("127.0.0.1:8000/x"), "http://127.0.0.1:8000/x");
        assert_eq!(normalize("localhost"), "http://localhost");
        assert_eq!(duration_ms("2000"), Some(2000));
        assert_eq!(duration_ms("1.5s"), Some(1500));
        assert_eq!(duration_ms("250ms"), Some(250));
        assert_eq!(duration_ms("#results"), None);
    }
}
