//! A fake DevTools browser for `jarvis browser` and the read rung: tabs,
//! navigation with its lifecycle events, an accessibility tree per page,
//! elements by DOM node id, mouse and key input with what a click leads to
//! (a navigation, a new tab, a dialog that holds the click until answered),
//! and the server's page scripts answered by their `/*jarvis:<name>*/` tag.
//! Every command is recorded. Never a real browser.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use axum::routing::get;
use futures_util::StreamExt;
use serde_json::{Value, json};

/// A 1×1 PNG: every screenshot.
pub const DOT: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

/// What a click on an element leads to.
#[derive(Clone, Debug)]
pub enum Effect {
    Navigate(String),
    NewTab(String),
    /// A `confirm()` with this message, holding the click until answered.
    Dialog(String),
}

/// A page the browser can show.
#[derive(Clone, Default)]
pub struct PageSpec {
    pub title: String,
    /// `document.body.innerText`, as the challenge check reads it.
    pub text: String,
    /// `Accessibility.getFullAXTree`'s nodes.
    pub ax: Vec<Value>,
    /// What clicking an element (by DOM node id) does.
    pub clicks: HashMap<i64, Effect>,
    /// CSS selectors (and `text=…`) that find an element, by DOM node id.
    pub selectors: HashMap<String, i64>,
    /// Selectors / `text=…` a wait finds visible.
    pub visible: HashSet<String>,
    /// Enter in a field submits to this URL.
    pub submit: Option<String>,
    /// `<select>` options by DOM node id: (label, value).
    pub options: HashMap<i64, Vec<(String, String)>>,
}

/// A page with a title and these `(role, name, DOM node id)` children.
pub fn ax_page(title: &str, children: &[(&str, &str, i64)]) -> Vec<Value> {
    let ids: Vec<String> = children.iter().map(|c| c.2.to_string()).collect();
    let mut nodes = vec![json!({"nodeId": "1", "ignored": false, "role": {"type": "internalRole", "value": "RootWebArea"},
        "name": {"type": "computedString", "value": title}, "childIds": ids, "backendDOMNodeId": 1})];
    for (role, name, id) in children {
        nodes.push(json!({"nodeId": id.to_string(), "parentId": "1", "ignored": false, "role": {"type": "role", "value": role},
            "name": {"type": "computedString", "value": name}, "childIds": [], "backendDOMNodeId": id}));
    }
    nodes
}

#[derive(Clone, Debug)]
pub struct Tab {
    pub id: usize,
    pub url: String,
    pub history: Vec<String>,
    pub at: usize,
    pub loads: usize,
}

impl Tab {
    pub fn target(&self) -> String {
        format!("T{}", self.id)
    }
    pub fn session(&self) -> String {
        format!("S{}", self.id)
    }
}

#[derive(Default)]
pub struct Inner {
    pub tabs: Vec<Tab>,
    next: usize,
    pub pages: HashMap<String, PageSpec>,
    /// What `jarvis:info` / `jarvis:content` show for a URL, in turn (the last stays).
    pub shown: HashMap<String, VecDeque<(String, String)>>,
    pub failing: HashMap<String, String>,
    /// Elements gone from their page since.
    pub removed: HashSet<i64>,
    /// A page script's answer to a JavaScript expression that isn't the server's.
    pub evals: HashMap<String, Value>,
    pub calls: Vec<(String, Value)>,
    pub field: String,
    replace: bool,
    pub scroll_y: f64,
    pressed: Option<i64>,
    pub dialogs_answered: Vec<Value>,
}

pub struct BrowserState {
    port: Mutex<u16>,
    pub inner: Mutex<Inner>,
    pub connected: AtomicUsize,
    pub peak: AtomicUsize,
}

#[derive(Clone)]
pub struct FakeBrowser {
    pub url: String,
    pub state: Arc<BrowserState>,
}

impl FakeBrowser {
    /// A browser with one blank tab.
    pub async fn start() -> Self {
        let blank = Tab { id: 1, url: "about:blank".into(), history: vec!["about:blank".into()], at: 0, loads: 0 };
        let inner = Inner { tabs: vec![blank], next: 2, ..Default::default() };
        let state = Arc::new(BrowserState { port: Mutex::new(0), inner: Mutex::new(inner), connected: 0.into(), peak: 0.into() });
        let app = Router::new()
            .route("/json/version", get(version))
            .route("/json/list", get(list))
            .route("/devtools/browser/fake", get(devtools))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        *state.port.lock().unwrap() = port;
        tokio::spawn(async move { axum::serve(listener, app).await });
        FakeBrowser { url: format!("http://127.0.0.1:{port}"), state }
    }

    pub fn page(&self, url: &str, spec: PageSpec) {
        self.state.inner.lock().unwrap().pages.insert(url.into(), spec);
    }

    /// What `url` shows to the challenge check and the read rung, in turn.
    pub fn show(&self, url: &str, shown: Vec<(&str, &str)>) {
        let queue = shown.into_iter().map(|(t, b)| (t.to_string(), b.to_string())).collect();
        self.state.inner.lock().unwrap().shown.insert(url.into(), queue);
    }

    pub fn with<T>(&self, f: impl FnOnce(&mut Inner) -> T) -> T {
        f(&mut self.state.inner.lock().unwrap())
    }

    /// The commands so far, by method.
    pub fn calls(&self, method: &str) -> Vec<Value> {
        self.with(|i| i.calls.iter().filter(|(m, _)| m == method).map(|(_, p)| p.clone()).collect())
    }

    pub fn clear_calls(&self) {
        self.with(|i| i.calls.clear());
    }

    pub fn urls(&self) -> Vec<String> {
        self.with(|i| i.tabs.iter().map(|t| t.url.clone()).collect())
    }
}

async fn version(State(state): State<Arc<BrowserState>>) -> axum::Json<Value> {
    let port = *state.port.lock().unwrap();
    axum::Json(json!({"Browser": "Fake/1.0", "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/browser/fake")}))
}

async fn list(State(state): State<Arc<BrowserState>>) -> axum::Json<Value> {
    let inner = state.inner.lock().unwrap();
    axum::Json(Value::Array(inner.tabs.iter().map(|t| json!({"id": t.target(), "type": "page", "url": t.url})).collect()))
}

async fn devtools(State(state): State<Arc<BrowserState>>, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(move |socket| session(state, socket))
}

fn attached(tab: &Tab, inner: &Inner) -> Value {
    let title = inner.pages.get(&tab.url).map(|p| p.title.clone()).unwrap_or_default();
    json!({"method": "Target.attachedToTarget", "params": {"sessionId": tab.session(), "waitingForDebugger": false,
        "targetInfo": {"targetId": tab.target(), "type": "page", "url": tab.url, "title": title, "attached": true}}})
}

fn tab_of<'a>(inner: &'a mut Inner, session: &str) -> Option<&'a mut Tab> {
    inner.tabs.iter_mut().find(|t| t.session() == session)
}

/// Load `url` in the tab: its events, in a browser's order.
fn load(inner: &mut Inner, session: &str, url: &str, requested: bool, out: &mut Vec<Value>) {
    let Some(tab) = tab_of(inner, session) else { return };
    tab.loads += 1;
    tab.history.truncate(tab.at + 1);
    tab.history.push(url.to_string());
    tab.at = tab.history.len() - 1;
    tab.url = url.to_string();
    let (frame, loader) = (format!("F{}", tab.id), format!("L{}", tab.loads));
    if requested {
        out.push(json!({"method": "Page.frameRequestedNavigation", "sessionId": session,
            "params": {"frameId": frame, "reason": "anchorClick", "url": url, "disposition": "currentTab"}}));
    }
    out.push(json!({"method": "Page.lifecycleEvent", "sessionId": session, "params": {"frameId": frame, "loaderId": loader, "name": "init", "timestamp": 1.0}}));
    out.push(json!({"method": "Page.lifecycleEvent", "sessionId": session, "params": {"frameId": frame, "loaderId": loader, "name": "DOMContentLoaded", "timestamp": 1.0}}));
}

/// The page's script answer for `expression`, by its tag.
fn evaluate(inner: &mut Inner, session: &str, expression: &str) -> Value {
    let tab = tab_of(inner, session).cloned().unwrap();
    let spec = inner.pages.get(&tab.url).cloned().unwrap_or_default();
    let tag = expression.split("/*jarvis:").nth(1).and_then(|t| t.split("*/").next()).unwrap_or_default();
    // The first string literal after the tag: the script's argument.
    let quoted_arg = || -> String {
        let after = expression.find("*/").map_or(0, |i| i + 2);
        let start = expression[after..].find('"').map_or(expression.len(), |i| after + i);
        serde_json::Deserializer::from_str(&expression[start..]).into_iter::<String>().next().and_then(Result::ok).unwrap_or_default()
    };
    let value = |v: Value| json!({"result": {"type": "object", "value": v}});
    match tag {
        "location" => value(json!([tab.url, spec.title])),
        "info" | "content" => {
            let shown = match inner.shown.get_mut(&tab.url) {
                Some(q) if q.len() > 1 => q.pop_front(),
                Some(q) => q.front().cloned(),
                None => None,
            };
            let (title, text) = shown.unwrap_or((spec.title.clone(), spec.text.clone()));
            if tag == "info" {
                value(json!([title, text]))
            } else {
                let html = format!("<html><head><title>{title}</title></head><body><article><p>{text}</p></article></body></html>");
                value(json!([html, title, text]))
            }
        }
        "value" => value(json!({"value": inner.field, "password": false})),
        "focused" => value(json!("input#q")),
        "scrolled" => value(json!([inner.scroll_y.round() as i64, 600, 2400])),
        "width" => value(json!(800)),
        "ratio" => value(json!(2)),
        "scroll-to" => {
            inner.scroll_y = if expression.contains("scrollHeight") { 1800.0 } else { 0.0 };
            json!({"result": {"type": "undefined"}})
        }
        "find" | "find-text" => {
            let selector = if tag == "find" { quoted_arg() } else { format!("text={}", quoted_arg()) };
            if selector == "!!" {
                return json!({"result": {"type": "object", "subtype": "error"}, "exceptionDetails": {"text": "Uncaught",
                    "exception": {"description": "SyntaxError: '!!' is not a valid selector."}}});
            }
            match spec.selectors.get(&selector) {
                Some(id) => json!({"result": {"type": "object", "subtype": "node", "objectId": format!("O{id}")}}),
                None => json!({"result": {"type": "object", "subtype": "null", "value": null}}),
            }
        }
        "visible" | "visible-text" => {
            let selector = if tag == "visible" { quoted_arg() } else { format!("text={}", quoted_arg()) };
            value(json!(spec.visible.contains(&selector)))
        }
        "set" => {
            inner.field = quoted_arg();
            json!({"result": {"type": "undefined"}})
        }
        _ => match inner.evals.get(expression) {
            Some(v) => json!({"result": v}),
            None => json!({"result": {"type": "object", "subtype": "error"}, "exceptionDetails": {"text": "Uncaught",
                "exception": {"description": format!("ReferenceError: {expression} is not defined")}}}),
        },
    }
}

/// A click on DOM node `id` in the tab: what it leads to. True if it holds
/// the reply (a dialog).
fn clicked(inner: &mut Inner, session: &str, id: i64, out: &mut Vec<Value>) -> bool {
    let url = tab_of(inner, session).map(|t| t.url.clone()).unwrap_or_default();
    let effect = inner.pages.get(&url).and_then(|p| p.clicks.get(&id)).cloned();
    match effect {
        Some(Effect::Navigate(to)) => load(inner, session, &to, true, out),
        Some(Effect::NewTab(to)) => {
            let id = inner.next;
            inner.next += 1;
            let tab = Tab { id, url: to.clone(), history: vec![to], at: 0, loads: 1 };
            out.push(attached(&tab, inner));
            inner.tabs.push(tab);
        }
        Some(Effect::Dialog(message)) => {
            out.push(json!({"method": "Page.javascriptDialogOpening", "sessionId": session,
                "params": {"url": url, "message": message, "type": "confirm", "hasBrowserHandler": false, "defaultPrompt": ""}}));
            return true;
        }
        None => {}
    }
    false
}

fn object_id(params: &Value) -> i64 {
    params["objectId"].as_str().and_then(|o| o.strip_prefix('O')).and_then(|n| n.parse().ok()).unwrap_or(0)
}

async fn session(state: Arc<BrowserState>, mut socket: WebSocket) {
    let now = state.connected.fetch_add(1, Ordering::SeqCst) + 1;
    state.peak.fetch_max(now, Ordering::SeqCst);
    let mut held: Option<Value> = None;
    while let Some(Ok(message)) = socket.next().await {
        let Message::Text(text) = message else { continue };
        let call: Value = serde_json::from_str(&text).unwrap();
        let (id, method, params) = (call["id"].clone(), call["method"].as_str().unwrap_or_default().to_string(), call["params"].clone());
        let session = call["sessionId"].as_str().unwrap_or_default().to_string();
        let mut out: Vec<Value> = Vec::new();
        let mut hold = false;
        let mut after: Vec<Value> = Vec::new();
        let result: Result<Value, String> = {
            let mut inner = state.inner.lock().unwrap();
            inner.calls.push((method.clone(), json!({"session": session, "params": params})));
            let inner = &mut *inner;
            match method.as_str() {
                "Target.setAutoAttach" => {
                    for tab in &inner.tabs {
                        out.push(attached(tab, inner));
                    }
                    Ok(json!({}))
                }
                "Target.createTarget" => {
                    let id = inner.next;
                    inner.next += 1;
                    let url = params["url"].as_str().unwrap_or("about:blank").to_string();
                    let tab = Tab { id, url: url.clone(), history: vec![url], at: 0, loads: 0 };
                    after.push(attached(&tab, inner));
                    inner.tabs.push(tab);
                    Ok(json!({"targetId": format!("T{id}")}))
                }
                "Target.closeTarget" => {
                    let target = params["targetId"].as_str().unwrap_or_default();
                    if let Some(at) = inner.tabs.iter().position(|t| t.target() == target) {
                        let tab = inner.tabs.remove(at);
                        after.push(json!({"method": "Target.detachedFromTarget", "params": {"sessionId": tab.session(), "targetId": tab.target()}}));
                    }
                    Ok(json!({"success": true}))
                }
                "Target.getTargetInfo" => {
                    let target = params["targetId"].as_str().unwrap_or_default();
                    let tab = inner.tabs.iter().find(|t| t.target() == target).cloned();
                    Ok(json!({"targetInfo": {"targetId": target, "type": "page", "url": tab.map(|t| t.url).unwrap_or_default()}}))
                }
                "Target.attachToTarget" => Ok(json!({"sessionId": format!("S{}", params["targetId"].as_str().unwrap_or("T0").trim_start_matches('T'))})),
                "Page.getFrameTree" => {
                    let tab = tab_of(inner, &session).cloned().unwrap();
                    Ok(json!({"frameTree": {"frame": {"id": format!("F{}", tab.id), "loaderId": format!("L{}", tab.loads), "url": tab.url}}}))
                }
                "Page.navigate" => {
                    let url = params["url"].as_str().unwrap_or_default().to_string();
                    if let Some(error) = inner.failing.get(&url) {
                        Ok(json!({"frameId": "F", "loaderId": "L0", "errorText": error}))
                    } else {
                        load(inner, &session, &url, false, &mut after);
                        let tab = tab_of(inner, &session).cloned().unwrap();
                        Ok(json!({"frameId": format!("F{}", tab.id), "loaderId": format!("L{}", tab.loads)}))
                    }
                }
                "Page.getNavigationHistory" => {
                    let tab = tab_of(inner, &session).cloned().unwrap();
                    let entries: Vec<Value> = tab.history.iter().enumerate().map(|(i, u)| json!({"id": i, "url": u, "title": ""})).collect();
                    Ok(json!({"currentIndex": tab.at, "entries": entries}))
                }
                "Page.navigateToHistoryEntry" => {
                    let entry = params["entryId"].as_u64().unwrap_or(0) as usize;
                    let tab = tab_of(inner, &session).unwrap();
                    tab.at = entry;
                    tab.url = tab.history[entry].clone();
                    tab.loads += 1;
                    after.push(json!({"method": "Page.lifecycleEvent", "sessionId": session,
                        "params": {"frameId": format!("F{}", tab.id), "loaderId": format!("L{}", tab.loads), "name": "DOMContentLoaded"}}));
                    Ok(json!({}))
                }
                "Page.getLayoutMetrics" => Ok(json!({"cssVisualViewport": {"clientWidth": 800, "clientHeight": 600, "pageX": 0, "pageY": 0},
                    "cssContentSize": {"width": 800, "height": 2400}})),
                "Page.captureScreenshot" => Ok(json!({"data": DOT})),
                "Page.handleJavaScriptDialog" => {
                    inner.dialogs_answered.push(params.clone());
                    Ok(json!({}))
                }
                "Accessibility.getFullAXTree" => {
                    let url = tab_of(inner, &session).map(|t| t.url.clone()).unwrap_or_default();
                    Ok(json!({"nodes": inner.pages.get(&url).map(|p| p.ax.clone()).unwrap_or_default()}))
                }
                "DOM.resolveNode" => {
                    let node = params["backendNodeId"].as_i64().unwrap_or(0);
                    let url = tab_of(inner, &session).map(|t| t.url.clone()).unwrap_or_default();
                    let there = inner.pages.get(&url).is_some_and(|p| p.ax.iter().any(|n| n["backendDOMNodeId"] == node));
                    if there && !inner.removed.contains(&node) {
                        Ok(json!({"object": {"type": "object", "subtype": "node", "objectId": format!("O{node}")}}))
                    } else {
                        Err("No node with given id found".into())
                    }
                }
                "DOM.describeNode" => Ok(json!({"node": {"backendNodeId": object_id(&params), "nodeName": "FORM"}})),
                "DOM.getContentQuads" => Ok(json!({"quads": [[10.0, 20.0, 110.0, 20.0, 110.0, 60.0, 10.0, 60.0]]})),
                "Input.dispatchMouseEvent" => {
                    match params["type"].as_str() {
                        Some("mousePressed") => inner.pressed = inner.calls.iter().rev().find(|(m, _)| m == "DOM.getContentQuads").map(|(_, p)| object_id(&p["params"])),
                        Some("mouseReleased") => {
                            if let Some(id) = inner.pressed.take() {
                                hold = clicked(inner, &session, id, &mut after);
                            }
                        }
                        Some("mouseWheel") => inner.scroll_y += params["deltaY"].as_f64().unwrap_or(0.0),
                        _ => {}
                    }
                    Ok(json!({}))
                }
                "Input.insertText" => {
                    let text = params["text"].as_str().unwrap_or_default();
                    if inner.replace {
                        inner.field = text.to_string();
                        inner.replace = false;
                    } else {
                        inner.field.push_str(text);
                    }
                    Ok(json!({}))
                }
                "Input.dispatchKeyEvent" => {
                    if params["type"] == "rawKeyDown" && params["key"] == "Backspace" && inner.replace {
                        inner.field.clear();
                        inner.replace = false;
                    }
                    if params["type"] == "keyDown" && params["key"] == "Enter" {
                        let url = tab_of(inner, &session).map(|t| t.url.clone()).unwrap_or_default();
                        if let Some(to) = inner.pages.get(&url).and_then(|p| p.submit.clone()) {
                            load(inner, &session, &to, true, &mut after);
                        }
                    }
                    Ok(json!({}))
                }
                "Runtime.evaluate" => Ok(evaluate(inner, &session, params["expression"].as_str().unwrap_or_default())),
                "Runtime.callFunctionOn" => {
                    let function = params["functionDeclaration"].as_str().unwrap_or_default();
                    let node = object_id(&params);
                    let arg = &params["arguments"][0]["value"];
                    let tag = function.split("/*jarvis:").nth(1).and_then(|t| t.split("*/").next()).unwrap_or_default();
                    let value = |v: Value| Ok(json!({"result": {"type": "object", "value": v}}));
                    match tag {
                        "connected" => value(json!(!inner.removed.contains(&node))),
                        "describe" => value(json!(format!("button#n{node}"))),
                        "covered" | "checked" => value(Value::Null),
                        "click" => {
                            hold = clicked(inner, &session, node, &mut after);
                            value(Value::Null)
                        }
                        "field" => {
                            inner.replace = arg != &json!(true);
                            let url = tab_of(inner, &session).map(|t| t.url.clone()).unwrap_or_default();
                            let select = inner.pages.get(&url).is_some_and(|p| p.options.contains_key(&node));
                            value(json!(if select { "none" } else { "field" }))
                        }
                        "select" => {
                            let url = tab_of(inner, &session).map(|t| t.url.clone()).unwrap_or_default();
                            let want = arg.as_str().unwrap_or_default().to_lowercase();
                            match inner.pages.get(&url).and_then(|p| p.options.get(&node)) {
                                None => value(json!({"error": "not-select"})),
                                Some(options) => match options.iter().find(|(l, v)| v.to_lowercase() == want || l.to_lowercase().contains(&want)) {
                                    Some((l, v)) => value(json!({"label": l, "value": v})),
                                    None => value(json!({"error": "no-option", "options": options.iter().map(|(l, _)| l.clone()).collect::<Vec<_>>()})),
                                },
                            }
                        }
                        // `function() { return this; }` and the like.
                        _ => value(Value::Null),
                    }
                }
                _ => Ok(json!({})),
            }
        };
        for event in out {
            let _ = socket.send(Message::Text(event.to_string().into())).await;
        }
        let mut reply = match result {
            Ok(result) => json!({"id": id, "result": result}),
            Err(message) => json!({"id": id, "error": {"code": -32000, "message": message}}),
        };
        if !session.is_empty() {
            reply["sessionId"] = json!(session);
        }
        if hold {
            // The page waits on the dialog; so does the input that opened it.
            held = Some(reply);
        } else {
            let _ = socket.send(Message::Text(reply.to_string().into())).await;
            if method == "Page.handleJavaScriptDialog"
                && let Some(held) = held.take()
            {
                let _ = socket.send(Message::Text(held.to_string().into())).await;
            }
        }
        for event in after {
            let _ = socket.send(Message::Text(event.to_string().into())).await;
        }
    }
    state.connected.fetch_sub(1, Ordering::SeqCst);
}
