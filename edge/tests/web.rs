//! `jarvis search` and `jarvis read` (`src/research/`, `gql/research.rs`),
//! against a local site (`Site`: HTML, PDFs written by hand, text, binaries,
//! long and slow bodies), fake search providers on the same site, and a fake
//! DevTools browser (`FakeBrowser`) for the browser rung: a page read by what
//! it is, windows over one fetch, the cache's rules, `read_many`, the
//! providers in order, a challenge handed to a human, the browse announced
//! on the conversation's run. Nothing leaves the machine.

mod support;

use std::collections::{HashMap, VecDeque};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use support::{Edge, FakeModel, MODEL, Reply};

const READ: &str = "mutation($u: String!, $m: Int!, $o: Int!, $b: Boolean!, $f: Boolean!) { \
                    webRead(url: $u, maxChars: $m, offset: $o, browser: $b, fresh: $f) }";
const READ_MANY: &str = "mutation($u: [String!]!) { webReadMany(urls: $u) { url text } }";
const SEARCH: &str = "query($q: String!, $n: Int) { webSearch(query: $q, maxResults: $n) { title url snippet } }";

// ── The site ────────────────────────────────────────────────────────────────

/// One answer: status, content type, body.
type Answer = (u16, Option<&'static str>, Vec<u8>);

enum Route {
    /// The same answer every time.
    Fixed(Answer),
    /// The next answer each time; the last one repeats.
    Seq(Mutex<VecDeque<Answer>>),
    /// `count` chunks, each counted as it is sent; `length` declared.
    Stream { content_type: &'static str, chunk: Bytes, count: usize, length: Option<u64>, sent: Arc<AtomicUsize> },
    /// Answered only once `n` requests are in flight together (`Barrier`).
    Together(Arc<tokio::sync::Barrier>),
}

/// A request the site got: its path, query, body and search-key header.
#[derive(Clone, Debug)]
struct Hit {
    path: String,
    query: String,
    body: String,
    token: String,
}

#[derive(Default)]
struct SiteState {
    routes: Mutex<HashMap<String, Arc<Route>>>,
    hits: Mutex<Vec<Hit>>,
}

#[derive(Clone)]
struct Site {
    url: String,
    state: Arc<SiteState>,
}

impl Site {
    async fn start() -> Self {
        let state = Arc::new(SiteState::default());
        let app = Router::new().fallback(answer).with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        Site { url, state }
    }

    fn route(&self, path: &str, route: Route) -> String {
        self.state.routes.lock().unwrap().insert(path.to_string(), Arc::new(route));
        format!("{}{path}", self.url)
    }

    fn serve(&self, path: &str, body: impl Into<Vec<u8>>, content_type: Option<&'static str>) -> String {
        self.route(path, Route::Fixed((200, content_type, body.into())))
    }

    fn hits(&self) -> Vec<String> {
        self.state.hits.lock().unwrap().iter().map(|h| h.path.clone()).collect()
    }

    fn requests(&self) -> Vec<Hit> {
        self.state.hits.lock().unwrap().clone()
    }
}

async fn answer(State(site): State<Arc<SiteState>>, uri: Uri, RawQuery(query): RawQuery, headers: HeaderMap, body: Bytes) -> Response {
    let path = uri.path().to_string();
    let token = headers.get("x-subscription-token").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
    site.hits.lock().unwrap().push(Hit {
        path: path.clone(),
        query: query.unwrap_or_default(),
        body: String::from_utf8_lossy(&body).into_owned(),
        token,
    });
    let Some(route) = site.routes.lock().unwrap().get(&path).cloned() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let fixed = |(status, content_type, body): Answer| {
        let mut response = Response::builder().status(status);
        if let Some(ct) = content_type {
            response = response.header("content-type", ct);
        }
        response.body(Body::from(body)).unwrap()
    };
    match &*route {
        Route::Fixed(a) => fixed(a.clone()),
        Route::Seq(answers) => {
            let mut answers = answers.lock().unwrap();
            let next = if answers.len() > 1 { answers.pop_front().unwrap() } else { answers[0].clone() };
            fixed(next)
        }
        Route::Stream { content_type, chunk, count, length, sent } => {
            let (chunk, count, sent) = (chunk.clone(), *count, sent.clone());
            let stream = futures_util::stream::iter(0..count).map(move |_| {
                sent.fetch_add(1, Ordering::SeqCst);
                Ok::<_, std::io::Error>(chunk.clone())
            });
            let mut response = Response::builder().header("content-type", *content_type);
            if let Some(n) = length {
                response = response.header("content-length", n.to_string());
            }
            response.body(Body::from_stream(stream)).unwrap()
        }
        Route::Together(barrier) => match tokio::time::timeout(Duration::from_secs(5), barrier.wait()).await {
            Ok(_) => fixed((200, Some("text/plain"), path.into_bytes())),
            Err(_) => StatusCode::GATEWAY_TIMEOUT.into_response(),
        },
    }
}

/// A minimal PDF with one line of Helvetica text per page.
fn pdf(pages: &[&str]) -> Vec<u8> {
    let n = pages.len();
    let kids: Vec<String> = (0..n).map(|i| format!("{} 0 R", 4 + 2 * i)).collect();
    let mut objs: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        format!("<< /Type /Pages /Kids [{}] /Count {n} >>", kids.join(" ")).into_bytes(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
    ];
    for (i, text) in pages.iter().enumerate() {
        let content = format!("BT /F1 12 Tf 72 720 Td ({text}) Tj ET");
        objs.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>",
                5 + 2 * i
            )
            .into_bytes(),
        );
        objs.push(format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()).into_bytes());
    }
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (num, body) in objs.iter().enumerate() {
        offsets.push(out.len());
        out.extend(format!("{} 0 obj\n", num + 1).as_bytes());
        out.extend(body);
        out.extend(b"\nendobj\n");
    }
    let xref = out.len();
    out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
    for off in offsets {
        out.extend(format!("{off:010} 00000 n \n").as_bytes());
    }
    out.extend(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objs.len() + 1).as_bytes());
    out
}

fn article() -> String {
    let paragraphs: String = (0..8)
        .map(|i| {
            format!(
                "<p>Paragraph {i}: the moon's pull raises a bulge of water on the near side of the earth, and inertia \
                 raises another on the far side, so most coasts see two tides a day.</p>"
            )
        })
        .collect();
    format!(
        "<html><head><title>Tides</title></head><body><nav>Home | About</nav><article><h1>How tides work</h1>{paragraphs}\
         </article></body></html>"
    )
}

// ── The fake browser ────────────────────────────────────────────────────────

/// A page as the browser shows it: its HTML, title and body text.
type Shown = (String, String, String);

#[derive(Default)]
struct BrowserState {
    port: Mutex<u16>,
    /// What each URL shows, in turn; the last one stays.
    pages: Mutex<HashMap<String, VecDeque<Shown>>>,
    /// URLs whose navigation fails, with the error.
    failing: Mutex<HashMap<String, String>>,
    navigated: Mutex<Vec<String>>,
    connected: AtomicUsize,
    peak: AtomicUsize,
}

#[derive(Clone)]
struct FakeBrowser {
    url: String,
    state: Arc<BrowserState>,
}

impl FakeBrowser {
    async fn start() -> Self {
        let state = Arc::new(BrowserState::default());
        let app = Router::new()
            .route("/json/version", get(version))
            .route("/json/list", get(|| async { axum::Json(json!([{"id": "T1", "type": "page", "url": "about:blank"}])) }))
            .route("/devtools/browser/fake", get(devtools))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        *state.port.lock().unwrap() = port;
        tokio::spawn(async move { axum::serve(listener, app).await });
        FakeBrowser { url: format!("http://127.0.0.1:{port}"), state }
    }

    fn show(&self, url: &str, pages: Vec<Shown>) {
        self.state.pages.lock().unwrap().insert(url.to_string(), pages.into());
    }

    fn navigated(&self) -> Vec<String> {
        self.state.navigated.lock().unwrap().clone()
    }
}

fn rendered(text: &str) -> Shown {
    let body: String = (0..6).map(|i| format!("<p>{text} — paragraph {i} of what the browser rendered for the reader.</p>")).collect();
    (format!("<html><head><title>Rendered</title></head><body><article>{body}</article></body></html>"), "Rendered".into(), text.into())
}

async fn version(State(state): State<Arc<BrowserState>>) -> axum::Json<Value> {
    let port = *state.port.lock().unwrap();
    axum::Json(json!({"Browser": "Fake/1.0", "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/browser/fake")}))
}

async fn devtools(State(state): State<Arc<BrowserState>>, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(move |socket| devtools_session(state, socket))
}

async fn devtools_session(state: Arc<BrowserState>, mut socket: WebSocket) {
    let now = state.connected.fetch_add(1, Ordering::SeqCst) + 1;
    state.peak.fetch_max(now, Ordering::SeqCst);
    let mut current = String::from("about:blank");
    let mut loads = 0;
    while let Some(Ok(message)) = socket.next().await {
        let Message::Text(text) = message else { continue };
        let call: Value = serde_json::from_str(&text).unwrap();
        let id = call["id"].clone();
        let mut out = Vec::new();
        let result = match call["method"].as_str().unwrap_or_default() {
            "Target.setAutoAttach" => {
                out.push(json!({"method": "Target.attachedToTarget", "params": {
                    "sessionId": "S1", "waitingForDebugger": false,
                    "targetInfo": {"targetId": "T1", "type": "page", "url": current}}}));
                json!({})
            }
            "Page.navigate" => {
                let url = call["params"]["url"].as_str().unwrap_or_default().to_string();
                state.navigated.lock().unwrap().push(url.clone());
                if let Some(error) = state.failing.lock().unwrap().get(&url) {
                    json!({"frameId": "F1", "loaderId": "L0", "errorText": error})
                } else {
                    loads += 1;
                    current = url;
                    let loader = format!("L{loads}");
                    let event = json!({"method": "Page.lifecycleEvent", "sessionId": "S1",
                        "params": {"frameId": "F1", "loaderId": loader, "name": "DOMContentLoaded", "timestamp": 1.0}});
                    // The reply first, then the event, as a browser sends them.
                    let reply = json!({"id": id, "sessionId": "S1", "result": {"frameId": "F1", "loaderId": loader}});
                    let _ = socket.send(Message::Text(reply.to_string().into())).await;
                    let _ = socket.send(Message::Text(event.to_string().into())).await;
                    continue;
                }
            }
            "Runtime.evaluate" => {
                let mut pages = state.pages.lock().unwrap();
                let shown = match pages.get_mut(&current) {
                    Some(queue) if queue.len() > 1 => queue.pop_front().unwrap(),
                    Some(queue) => queue[0].clone(),
                    None => ("<html><body></body></html>".into(), String::new(), String::new()),
                };
                json!({"result": {"type": "object", "value": [shown.0, shown.1, shown.2]}})
            }
            _ => json!({}),
        };
        for event in out {
            let _ = socket.send(Message::Text(event.to_string().into())).await;
        }
        let mut reply = json!({"id": id, "result": result});
        if let Some(session) = call.get("sessionId") {
            reply["sessionId"] = session.clone();
        }
        let _ = socket.send(Message::Text(reply.to_string().into())).await;
    }
    state.connected.fetch_sub(1, Ordering::SeqCst);
}

// ── Helpers ─────────────────────────────────────────────────────────────────

/// A server with nothing for the model to say, its search providers and
/// browser where `setup` puts them.
async fn serving(setup: &[(&str, &str)]) -> Edge {
    let mut edge = Edge::new().await;
    edge.fake_model_listed().await;
    for (name, value) in setup {
        edge.env(name, value);
    }
    edge.start(&FakeModel::start(vec![]).await).await;
    edge
}

/// `webRead`, its arguments `vars` over the defaults.
async fn read(edge: &Edge, url: &str, vars: Value) -> String {
    let mut all = json!({"u": url, "m": 12_000, "o": 0, "b": false, "f": false});
    for (k, v) in vars.as_object().unwrap() {
        all[k] = v.clone();
    }
    let vars = all;
    let body = edge.graphql(READ, vars, &[]).await;
    body["data"]["webRead"].as_str().unwrap_or_else(|| panic!("{body}")).to_string()
}

struct Ran {
    code: i32,
    stdout: String,
    stderr: String,
}

/// `jarvis <args>` against `edge`.
fn jarvis(edge: &Edge, args: &[&str]) -> Ran {
    let out = Command::new(env!("CARGO_BIN_EXE_jarvis-edge"))
        .arg("sdk")
        .args(args)
        .env_remove("JARVIS_CONVERSATION_ID")
        .env_remove("JARVIS_PROJECT_ID")
        .env_remove("DATABASE_URL")
        .env("JARVIS_API_URL", format!("{}/graphql", edge.url))
        .env("WORK_DIR", edge.work_dir())
        .env("HOME", edge.work_dir())
        .current_dir(edge.work_dir())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    Ran {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).trim_end().to_string(),
        stderr: String::from_utf8_lossy(&out.stderr).trim_end().to_string(),
    }
}

// ── By what comes back ──────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn a_page_is_read_by_what_it_is() {
    let site = Site::start().await;
    let edge = serving(&[]).await;

    let html = site.serve("/tides", article(), Some("text/html; charset=utf-8"));
    let out = read(&edge, &html, json!({})).await;
    assert!(out.contains("How tides work") && out.contains("two tides a day"), "{out}");
    assert!(!out.contains("<p>") && !out.contains("Home | About"), "{out}");

    let report = site.serve("/report", pdf(&["Revenue grew nine percent", "Costs fell two percent"]), Some("application/pdf"));
    let out = read(&edge, &report, json!({})).await;
    assert!(out.starts_with("[page 1 of 2]\n") && out.contains("Revenue grew nine percent"), "{out}");
    assert!(out.contains("[page 2 of 2]") && out.find("Revenue") < out.find("Costs"), "{out}");

    // A PDF by its extension, then by its first bytes.
    let by_name = site.serve("/paper.pdf", pdf(&["Recognised by name"]), Some("application/octet-stream"));
    assert!(read(&edge, &by_name, json!({})).await.contains("Recognised by name"));
    site.serve("/download", pdf(&["Recognised by its bytes"]), None);
    assert!(read(&edge, &format!("{}/download?id=3", site.url), json!({})).await.contains("Recognised by its bytes"));

    let long = site.serve("/long", pdf(&["Page text number 0 Page text number 0 Page text number 0"; 6]), Some("application/pdf"));
    let out = read(&edge, &long, json!({"m": 100})).await;
    assert!(out.contains("[page 1 of 6]") && !out.contains("[page 6 of 6]"), "{out}");
    assert!(out.contains("truncated") && out.contains("offset=100"), "{out}");

    let scan = site.serve("/scan", pdf(&[""]), Some("application/pdf"));
    assert_eq!(
        read(&edge, &scan, json!({})).await,
        format!("The PDF at '{scan}' has 1 page(s) but no extractable text — probably scanned images, which need OCR.")
    );
    let broken = site.serve("/broken", "%PDF-1.4\nthis is not really a pdf", Some("application/pdf"));
    let out = read(&edge, &broken, json!({})).await;
    assert!(out.starts_with(&format!("Could not extract text from the PDF at '{broken}': pdf: ")), "{out}");

    // Text comes back as it is — each under the browser's 400 characters,
    // where an HTML page would go to the browser.
    for (path, body, content_type) in [
        ("/data.json", r#"{"rate": 4.25, "unit": "percent"}"#, Some("application/json")),
        ("/notes", "plain notes, short ones", Some("text/plain; charset=utf-8")),
        ("/table", "year,rate\n2025,4.25\n", Some("text/csv")),
        ("/feed", "<?xml version='1.0'?><rss><channel><title>t</title></channel></rss>", Some("application/rss+xml")),
        ("/readme.md", "# Title\n\nbody", None),
    ] {
        let url = site.serve(path, body, content_type);
        assert_eq!(read(&edge, &url, json!({})).await, body, "{path}");
    }
    let latin = site.serve("/latin", b"caf\xe9 cr\xe8me".to_vec(), Some("text/plain; charset=iso-8859-1"));
    assert_eq!(read(&edge, &latin, json!({})).await, "café crème");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_binary_is_named_not_downloaded() {
    let site = Site::start().await;
    let edge = serving(&[]).await;
    let sent = Arc::new(AtomicUsize::new(0));
    let mut head = b"\x89PNG\r\n\x1a\n".to_vec();
    head.resize(65_536, 0);
    let photo = site.route(
        "/photo",
        Route::Stream { content_type: "image/png", chunk: head.into(), count: 100, length: Some(65_536 * 100), sent: sent.clone() },
    );
    let out = read(&edge, &photo, json!({})).await;
    assert_eq!(
        out,
        format!("Not a text page: '{photo}' is image/png, 6.2 MB. read returns text only — download it with `curl -L -o <file> <url>`.")
    );
    // The sniffing head, and what the sockets held — not 6 MB.
    assert!(sent.load(Ordering::SeqCst) < 40, "{} chunks sent", sent.load(Ordering::SeqCst));

    // Over the PDF ceiling by its declared length: refused before downloading.
    let sent = Arc::new(AtomicUsize::new(0));
    let mut chunk = pdf(&["too big to fetch"]);
    chunk.resize(1 << 20, b' ');
    let huge = site.route(
        "/huge.pdf",
        Route::Stream { content_type: "application/pdf", chunk: chunk.into(), count: 50, length: Some(50 << 20), sent: sent.clone() },
    );
    let out = read(&edge, &huge, json!({})).await;
    assert_eq!(
        out,
        format!(
            "The PDF at '{huge}' is 50.0 MB, over read's 40.0 MB limit. Download it to a file (`curl -L -o file.pdf <url>`) and \
             extract the pages you need."
        )
    );
    assert!(sent.load(Ordering::SeqCst) < 10, "{} chunks sent", sent.load(Ordering::SeqCst));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_text_download_stops_at_the_ceiling() {
    let site = Site::start().await;
    let edge = serving(&[]).await;
    let sent = Arc::new(AtomicUsize::new(0));
    // 64 MB of text, past the 10 MB ceiling.
    let log = site.route(
        "/log",
        Route::Stream { content_type: "text/plain", chunk: vec![b'a'; 1 << 16].into(), count: 1024, length: None, sent: sent.clone() },
    );
    let out = read(&edge, &log, json!({"m": 11_000_000})).await;
    assert!(out.starts_with(&"a".repeat(10 << 20)), "{} chars", out.len());
    assert!(out.ends_with("\n... [download stopped at 10.0 MB; the file is larger]"), "{}", &out[out.len() - 80..]);
    // The ceiling, and what the sockets held.
    assert!(sent.load(Ordering::SeqCst) < 400, "{} chunks pulled", sent.load(Ordering::SeqCst));
}

// ── Windows and the cache ───────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn windows_come_from_one_fetch() {
    let site = Site::start().await;
    let edge = serving(&[]).await;
    let url = site.serve("/digits", "0123456789".repeat(3), Some("text/plain"));

    let first = read(&edge, &url, json!({"m": 10})).await;
    assert!(first.starts_with("0123456789\n... [truncated 20 chars — offset=10 (`--offset 10`)"), "{first}");
    let second = read(&edge, &url, json!({"m": 10, "o": 10})).await;
    assert!(second.starts_with("[chars 10–20 of 30]\n0123456789\n") && second.contains("offset=20"), "{second}");
    assert!(!read(&edge, &url, json!({"m": 10, "o": 20})).await.contains("truncated"));
    assert_eq!(read(&edge, &url, json!({"o": 30})).await, "[offset 30 is past the end — the text is 30 chars]");
    assert_eq!(read(&edge, &url, json!({"m": 100})).await, "0123456789".repeat(3));
    assert_eq!(site.hits(), ["/digits"]);

    read(&edge, &url, json!({"f": true})).await;
    assert_eq!(site.hits(), ["/digits", "/digits"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_whole_text_is_kept() {
    let site = Site::start().await;
    let edge = serving(&[]).await;

    // A failure is not kept: the next read fetches again.
    let flaky = site.route(
        "/flaky",
        Route::Seq(Mutex::new(VecDeque::from([(503, None, Vec::new()), (200, Some("text/plain"), b"ok now".to_vec())]))),
    );
    let out = read(&edge, &flaky, json!({})).await;
    assert!(out.starts_with(&format!("No readable text extracted from '{flaky}'. (http: Server error '503 Service Unavailable'")), "{out}");
    assert!(out.contains("browser: no Chromium-based browser found"), "{out}");
    assert_eq!(read(&edge, &flaky, json!({})).await, "ok now");

    // Nor is a note about a binary.
    site.serve("/zip", b"PK\x03\x04".to_vec(), Some("application/zip"));
    let zip = format!("{}/zip", site.url);
    read(&edge, &zip, json!({})).await;
    read(&edge, &zip, json!({})).await;
    assert_eq!(site.hits().iter().filter(|p| *p == "/zip").count(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_read_names_the_way_past_a_block() {
    let site = Site::start().await;
    let edge = serving(&[]).await;
    let blocked = site.route("/blocked", Route::Fixed((403, Some("text/html"), b"<html>Forbidden</html>".to_vec())));
    let out = read(&edge, &blocked, json!({})).await;
    assert!(out.contains("http: Client error '403 Forbidden'"), "{out}");
    assert!(out.contains("retry with `jarvis read <url> --browser`") && out.contains("from tools.browser import page"), "{out}");
    // Asked for the browser and none there: said once, nothing suggested.
    let out = read(&edge, &blocked, json!({"b": true})).await;
    assert!(out.starts_with(&format!("Failed to read '{blocked}' in the browser: no Chromium-based browser found")), "{out}");
    assert!(!out.contains("--browser"), "{out}");
    // A rung's error is one line, capped.
    let long = site.route("/long-error", Route::Fixed((500, Some("text/html"), Vec::new())));
    let out = read(&edge, &format!("{long}?{}", "x".repeat(400)), json!({})).await;
    let http = out.split("(http: ").nth(1).unwrap().split("; browser:").next().unwrap();
    assert!(http.ends_with('…') && http.chars().count() == 161, "{http}");
}

// ── read_many ───────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn read_many_reads_together_in_order() {
    let site = Site::start().await;
    let edge = serving(&[]).await;
    let barrier = Arc::new(tokio::sync::Barrier::new(3));
    let urls: Vec<String> = ["/x", "/y", "/z"].iter().map(|p| site.route(p, Route::Together(barrier.clone()))).collect();
    let bad = format!("{}/nowhere", site.url);
    let mut asked = urls.clone();
    asked.push(urls[0].clone());
    asked.push(bad.clone());
    let body = edge.graphql(READ_MANY, json!({"u": asked}), &[]).await;
    let pages = body["data"]["webReadMany"].as_array().unwrap_or_else(|| panic!("{body}"));
    let got: Vec<(&str, &str)> = pages.iter().map(|p| (p["url"].as_str().unwrap(), p["text"].as_str().unwrap())).collect();
    assert_eq!(got.len(), 4, "{got:?}");
    for (i, path) in ["/x", "/y", "/z"].iter().enumerate() {
        assert_eq!(got[i], (urls[i].as_str(), *path));
    }
    // A bad link costs only its own entry.
    assert_eq!(got[3].0, bad);
    assert!(got[3].1.starts_with(&format!("No readable text extracted from '{bad}'. (http: Client error '404 Not Found'")), "{}", got[3].1);
}

// ── The command ─────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn the_command_reads_one_page_or_several() {
    let site = Site::start().await;
    let edge = serving(&[]).await;
    let one = site.serve("/one", "the first page", Some("text/plain"));
    let two = site.serve("/two", "0123456789".repeat(3), Some("text/plain"));

    let ran = jarvis(&edge, &["read", &one]);
    assert_eq!((ran.code, ran.stdout.as_str()), (0, "the first page"), "{}", ran.stderr);
    let ran = jarvis(&edge, &["web", "read", &two, "--max-chars", "5", "--offset", "10"]);
    assert!(ran.stdout.starts_with("[chars 10–15 of 30]\n01234\n... [truncated 15 chars — offset=15"), "{}", ran.stdout);

    let ran = jarvis(&edge, &["read", &one, &two, "--max-chars", "10"]);
    assert_eq!(
        ran.stdout,
        format!(
            "=== {one} ===\nthe first \n... [truncated 4 chars — offset=10 (`--offset 10`) for the next part, or a larger max_chars; \
             no re-fetch]\n\n=== {two} ===\n0123456789\n... [truncated 20 chars — offset=10 (`--offset 10`) for the next part, \
             or a larger max_chars; no re-fetch]"
        )
    );
    let ran = jarvis(&edge, &["call", "read_many", &json!({"urls": [one, two], "max_chars": 100}).to_string()]);
    let pages: Value = serde_json::from_str(&ran.stdout).unwrap();
    assert_eq!(pages, json!({one.as_str(): "the first page", two.as_str(): "0123456789".repeat(3)}));
    // One URL is a list of one; the order is the caller's.
    let ran = jarvis(&edge, &["call", "read_many", &json!([two]).to_string()]);
    assert_eq!(ran.stdout, json!({two.as_str(): "0123456789".repeat(3)}).to_string());
    let ran = jarvis(&edge, &["call", "read", &json!({"url": one}).to_string()]);
    assert_eq!(ran.stdout, json!("the first page").to_string());

    let ran = jarvis(&edge, &["help", "web"]);
    for line in ["jarvis web search QUERY", "jarvis web read URL", "jarvis web read-many URL …"] {
        assert!(ran.stdout.contains(line), "{}", ran.stdout);
    }
    let ran = jarvis(&edge, &["read"]);
    assert_eq!(ran.code, 2, "{}", ran.stdout);
}

// ── Search ──────────────────────────────────────────────────────────────────

const DDG_RESULTS: &str = include_str!("fixtures/duckduckgo_results.html");
const DDG_BOT_CHECK: &str = include_str!("fixtures/duckduckgo_bot_check.html");

async fn search_site() -> (Site, Vec<(&'static str, String)>) {
    let site = Site::start().await;
    let env = vec![
        ("JARVIS_TAVILY_URL", format!("{}/tavily", site.url)),
        ("JARVIS_BRAVE_URL", format!("{}/brave", site.url)),
        ("JARVIS_DDG_URL", format!("{}/ddg", site.url)),
    ];
    site.serve("/ddg", DDG_RESULTS, Some("text/html; charset=utf-8"));
    (site, env)
}

async fn search_edge(env: &[(&'static str, String)], keys: &[(&'static str, &'static str)]) -> Edge {
    let mut setup: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    setup.extend_from_slice(keys);
    serving(&setup).await
}

async fn search(edge: &Edge, query: &str, n: i64) -> Value {
    edge.graphql(SEARCH, json!({"q": query, "n": n}), &[]).await
}

#[tokio::test(flavor = "multi_thread")]
async fn search_takes_the_first_provider_that_answers() {
    let (site, env) = search_site().await;
    let tavily = json!({"results": [{"title": "T", "url": "https://t.example/", "content": "from tavily", "score": 0.9}]});
    site.serve("/tavily", tavily.to_string(), Some("application/json"));
    let brave = json!({"web": {"results": [{"title": "B", "url": "https://b.example/", "description": "from brave"}]}});
    site.serve("/brave", brave.to_string(), Some("application/json"));
    let edge = search_edge(&env, &[("TAVILY_API_KEY", " tv-key\n"), ("BRAVE_API_KEY", "br-key")]).await;

    let body = search(&edge, "tides", 3).await;
    assert_eq!(body["data"]["webSearch"], json!([{"title": "T", "url": "https://t.example/", "snippet": "from tavily"}]));
    let asked = site.requests();
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_eq!(serde_json::from_str::<Value>(&asked[0].body).unwrap(), json!({"api_key": "tv-key", "query": "tides", "max_results": 3}));

    // Tavily down: Brave, with its key in its header.
    site.route("/tavily", Route::Fixed((500, None, Vec::new())));
    let body = search(&edge, "tides", 2).await;
    assert_eq!(body["data"]["webSearch"], json!([{"title": "B", "url": "https://b.example/", "snippet": "from brave"}]));
    let brave = site.requests().into_iter().find(|h| h.path == "/brave").unwrap();
    assert_eq!((brave.token.as_str(), brave.query.as_str()), ("br-key", "q=tides&count=2"));
}

#[tokio::test(flavor = "multi_thread")]
async fn search_without_a_key_asks_duckduckgo() {
    let (site, env) = search_site().await;
    let edge = search_edge(&env, &[]).await;
    let body = search(&edge, "rust readability crate", 8).await;
    assert_eq!(
        body["data"]["webSearch"],
        json!([
            {"title": "dom_smoothie - crates.io: Rust Package Registry", "url": "https://crates.io/crates/dom_smoothie",
             "snippet": "A Rust crate for extracting readable content from web pages."},
            {"title": "GitHub - niklak/dom_smoothie", "url": "https://github.com/niklak/dom_smoothie?tab=readme,ov",
             "snippet": "Extracts the relevant content of a web page, like Mozilla's Readability."},
            {"title": "readability - Rust", "url": "https://docs.rs/readability/latest/readability/", "snippet": ""},
        ])
    );
    assert_eq!(site.hits(), ["/ddg"]);
    assert_eq!(site.requests()[0].body, "q=rust+readability+crate&b=");
    assert_eq!(search(&edge, "rust readability crate", 1).await["data"]["webSearch"].as_array().unwrap().len(), 1);

    // DuckDuckGo's bot check is a refusal, said as one.
    site.route("/ddg", Route::Fixed((202, Some("text/html"), DDG_BOT_CHECK.into())));
    let body = search(&edge, "anything", 8).await;
    assert_eq!(
        body["errors"][0]["message"],
        "all search providers failed — duckduckgo: refused with a bot check (set TAVILY_API_KEY or BRAVE_API_KEY for a search \
         that answers)"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn every_provider_failing_says_why() {
    let (site, env) = search_site().await;
    site.serve("/tavily", json!({"results": []}).to_string(), Some("application/json"));
    site.route("/brave", Route::Fixed((401, None, Vec::new())));
    site.serve("/ddg", "<html><body>no results here</body></html>", Some("text/html"));
    let edge = search_edge(&env, &[("TAVILY_API_KEY", "k"), ("BRAVE_API_KEY", "k")]).await;
    let body = search(&edge, "tides", 8).await;
    let brave = format!("{}/brave?q=tides&count=8", site.url);
    assert_eq!(
        body["errors"][0]["message"],
        format!("all search providers failed — tavily: no results; brave: Client error '401 Unauthorized' for url '{brave}'; duckduckgo: no results")
    );
    let ran = jarvis(&edge, &["search", "tides"]);
    assert_eq!(ran.code, 1);
    assert!(ran.stderr.contains("all search providers failed — tavily: no results"), "{}", ran.stderr);
}

// ── The browser rung ────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn the_browser_reads_what_the_plain_fetch_could_not() {
    let site = Site::start().await;
    let browser = FakeBrowser::start().await;
    let edge = serving(&[("JARVIS_BROWSER_CDP_URL", &browser.url)]).await;

    // The plain fetch worked: the browser is never reached.
    let tides = site.serve("/tides", article(), Some("text/html"));
    assert!(read(&edge, &tides, json!({})).await.contains("two tides a day"));
    assert!(browser.navigated().is_empty());

    // Near-empty (a shell a script fills in): the browser's text instead.
    let shell = site.serve("/app", "<html><body><div id=root></div></body></html>", Some("text/html"));
    browser.show(&shell, vec![rendered("Rendered by the page's own script")]);
    let out = read(&edge, &shell, json!({})).await;
    assert!(out.contains("Rendered by the page's own script — paragraph 5"), "{out}");
    assert_eq!(browser.navigated(), std::slice::from_ref(&shell));

    // Refused outright: the browser, and nothing of the failure is kept.
    let refused = site.route("/refused", Route::Fixed((403, Some("text/html"), Vec::new())));
    browser.show(&refused, vec![rendered("Past the refusal")]);
    let out = read(&edge, &refused, json!({})).await;
    assert!(out.contains("Past the refusal") && !out.contains("403"), "{out}");

    // `browser`: straight there, and the text it made is kept for the next
    // such read — text the plain fetch made is not.
    browser.show(&tides, vec![rendered("The tides, as the browser shows them")]);
    let out = read(&edge, &tides, json!({"b": true})).await;
    assert!(out.contains("as the browser shows them"), "{out}");
    read(&edge, &tides, json!({"b": true})).await;
    assert_eq!(browser.navigated().iter().filter(|u| **u == tides).count(), 1);
    assert_eq!(site.hits().iter().filter(|p| *p == "/tides").count(), 1);

    // A navigation the browser can't make.
    let gone = "http://gone.invalid/".to_string();
    browser.state.failing.lock().unwrap().insert(gone.clone(), "net::ERR_NAME_NOT_RESOLVED".into());
    let out = read(&edge, &gone, json!({"b": true})).await;
    assert_eq!(out, format!("Failed to read '{gone}' in the browser: net::ERR_NAME_NOT_RESOLVED at {gone}"));
}

#[tokio::test(flavor = "multi_thread")]
async fn read_many_takes_turns_in_the_browser() {
    let site = Site::start().await;
    let browser = FakeBrowser::start().await;
    let edge = serving(&[("JARVIS_BROWSER_CDP_URL", &browser.url)]).await;
    let urls: Vec<String> = (0..4).map(|i| site.route(&format!("/{i}"), Route::Fixed((403, None, Vec::new())))).collect();
    for url in &urls {
        browser.show(url, vec![rendered(&format!("rendered {url}"))]);
    }
    let body = edge.graphql(READ_MANY, json!({"u": urls}), &[]).await;
    let pages = body["data"]["webReadMany"].as_array().unwrap_or_else(|| panic!("{body}"));
    for (page, url) in pages.iter().zip(&urls) {
        assert!(page["text"].as_str().unwrap().contains(&format!("rendered {url}")), "{page}");
    }
    assert_eq!(browser.state.peak.load(Ordering::SeqCst), 1);
}

/// A subscriber's view of a chat run: each event's type and fields.
async fn run_events(edge: &Edge, task: &str) -> Vec<Value> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::{Message as WsMessage, http::HeaderValue};
    let mut request = format!("{}/graphql", edge.url.replace("http://", "ws://")).into_client_request().unwrap();
    request.headers_mut().insert("Sec-WebSocket-Protocol", HeaderValue::from_static("graphql-transport-ws"));
    let (mut ws, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    let send = |v: Value| WsMessage::Text(v.to_string().into());
    ws.send(send(json!({"type": "connection_init", "payload": {}}))).await.unwrap();
    let query = "subscription($id: String!) { taskEvents(taskId: $id) { __typename \
                 ... on BrowserStepEvent { url phase source } ... on ApprovalRequestEvent { tool args approvalId } } }";
    ws.send(send(json!({"id": "1", "type": "subscribe", "payload": {"query": query, "variables": {"id": task}}}))).await.unwrap();
    let mut out = Vec::new();
    while let Ok(Some(Ok(message))) = tokio::time::timeout(Duration::from_secs(20), ws.next()).await {
        let WsMessage::Text(text) = message else { continue };
        let msg: Value = serde_json::from_str(&text).unwrap();
        match msg["type"].as_str() {
            Some("next") => out.push(msg["payload"]["data"]["taskEvents"].clone()),
            Some("complete") | Some("error") => break,
            _ => {}
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn a_challenge_waits_for_a_human_and_the_browse_is_announced() {
    let site = Site::start().await;
    let browser = FakeBrowser::start().await;
    let fake = FakeModel::holding(vec![Reply::text("Read it.")], 0).await;
    let mut edge = Edge::new().await;
    edge.fake_model_listed().await;
    edge.env("JARVIS_BROWSER_CDP_URL", &browser.url);
    edge.start(&fake).await;

    let start = "mutation($input: StartTaskInput!) { startTask(input: $input) { taskId conversationId } }";
    let started = edge.graphql(start, json!({"input": {"query": "read the guarded page", "model": MODEL}}), &[]).await;
    let task = started["data"]["startTask"]["taskId"].as_str().unwrap_or_else(|| panic!("{started}")).to_string();
    let conversation = started["data"]["startTask"]["conversationId"].as_str().unwrap().to_string();
    fake.held().await;

    let guarded = site.route("/guarded", Route::Fixed((403, Some("text/html"), Vec::new())));
    let challenge: Shown = ("<html><body>Just a moment...</body></html>".into(), "Just a moment...".into(), "Checking your browser.".into());
    browser.show(&guarded, vec![challenge, rendered("The page behind the check")]);

    // The read waits on the human; the agent's caller is the conversation.
    let reading = {
        let (url, conversation, guarded) = (edge.url.clone(), conversation.clone(), guarded.clone());
        tokio::spawn(async move {
            let body: Value = reqwest::Client::new()
                .post(format!("{url}/graphql"))
                .header("X-Jarvis-Caller", "agent")
                .header("X-Jarvis-Conversation", conversation)
                .json(&json!({"query": READ, "variables": {"u": guarded, "m": 12_000, "o": 0, "b": false, "f": false}}))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            body["data"]["webRead"].as_str().unwrap_or_default().to_string()
        })
    };
    let asked = edge.until("SELECT id, tool, parent_id, task_id, args_json FROM approvals WHERE status = 'pending'").await;
    assert_eq!((asked[0]["tool"].as_str(), asked[0]["parent_id"].as_str()), (Some("browser challenge"), Some(conversation.as_str())));
    assert_eq!(asked[0]["task_id"].as_str(), Some(task.as_str()));
    let args: Value = serde_json::from_str(asked[0]["args_json"].as_str().unwrap()).unwrap();
    assert_eq!(
        args,
        json!({"url": guarded, "detected": "checking your browser",
               "action": "Solve the challenge in the open browser window, then approve."})
    );
    assert!(!reading.is_finished());
    let id = asked[0]["id"].as_str().unwrap();
    let resolve = "mutation($id: String!) { resolveApproval(id: $id, answer: \"yes\") { __typename } }";
    let answered = edge.graphql(resolve, json!({"id": id}), &[]).await;
    assert!(answered["errors"].is_null(), "{answered}");

    let out = tokio::time::timeout(Duration::from_secs(20), reading).await.unwrap().unwrap();
    assert!(out.contains("The page behind the check"), "{out}");

    fake.release();
    let events = run_events(&edge, &task).await;
    let mut ours: Vec<Value> =
        events.into_iter().filter(|e| e["__typename"] == "BrowserStepEvent" || e["__typename"] == "ApprovalRequestEvent").collect();
    assert_eq!(ours.len(), 3, "{ours:?}");
    let shown = ours[1]["args"].take();
    assert_eq!(serde_json::from_str::<Value>(shown.as_str().unwrap()).unwrap(), args);
    assert_eq!(
        ours,
        [
            json!({"__typename": "BrowserStepEvent", "url": guarded, "phase": "start", "source": "main"}),
            json!({"__typename": "ApprovalRequestEvent", "tool": "browser challenge", "args": null, "approvalId": id}),
            json!({"__typename": "BrowserStepEvent", "url": guarded, "phase": "done", "source": "main"}),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn with_nobody_to_ask_a_challenge_is_read_as_it_is() {
    let site = Site::start().await;
    let browser = FakeBrowser::start().await;
    let edge = serving(&[("JARVIS_BROWSER_CDP_URL", &browser.url)]).await;
    let guarded = site.route("/guarded", Route::Fixed((403, Some("text/html"), Vec::new())));
    let body = "Verify you are human by completing the action below. ".repeat(10);
    browser.show(&guarded, vec![(format!("<html><body><p>{body}</p></body></html>"), "Attention".into(), body.clone())]);
    let out = read(&edge, &guarded, json!({})).await;
    assert!(out.contains("Verify you are human"), "{out}");
    assert!(edge.rows("SELECT id FROM approvals").await.is_empty());
}
