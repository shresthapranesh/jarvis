//! `jarvis browser …` against the built server and a fake DevTools browser
//! (`support::devtools`): each verb's CDP calls and what it prints, refs and
//! their staleness, tabs (the read rung follows the agent's), a dialog
//! answered while its click waits, a screenshot reaching the model through
//! `run`, one driver at a time with the read rung, the announce events, the
//! challenge hand-off after `goto`, and the command's help and usage.

mod support;

use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use support::devtools::{DOT, Effect, FakeBrowser, PageSpec, ax_page};
use support::{Edge, FakeModel, MODEL, Reply};

const FORM: &str = "http://form.test/";
const THANKS: &str = "http://form.test/thanks";
const ACT: &str = "mutation($a: String!, $x: JSON) { browserAct(action: $a, args: $x) { text image mimeType } }";
const READ: &str = "mutation($u: String!) { webRead(url: $u, browser: true) }";

/// The recorded sign-up form: e4 "Full name" is DOM node 98, e6 the select
/// (100), e9 the checkbox (104), e11 "Sign me up" (136).
fn form() -> PageSpec {
    let tree: Value = serde_json::from_str(include_str!("fixtures/ax_form.json")).unwrap();
    PageSpec {
        title: "Volunteer sign-up".into(),
        text: "Fill in the form below to join the river clean-up. ".repeat(40),
        ax: tree["nodes"].as_array().unwrap().clone(),
        clicks: HashMap::from([(136, Effect::Navigate(THANKS.into())), (111, Effect::NewTab("http://form.test/about".into()))]),
        selectors: HashMap::from([("#name".into(), 98), ("text=Sign me up".into(), 136)]),
        options: HashMap::from([(100, vec![("Morning (8–12)".into(), "am".into()), ("All day".into(), "all".into())])]),
        visible: ["text=river".to_string()].into(),
        submit: Some(THANKS.into()),
    }
}

fn thanks() -> PageSpec {
    PageSpec {
        title: "Thanks!".into(),
        text: "You are signed up. ".repeat(100),
        ax: ax_page("Thanks!", &[("heading", "Thanks!", 7), ("link", "Delete my sign-up", 8)]),
        clicks: HashMap::from([(8, Effect::Dialog("Really delete?".into()))]),
        ..Default::default()
    }
}

async fn browser() -> FakeBrowser {
    let browser = FakeBrowser::start().await;
    browser.page(FORM, form());
    browser.page(THANKS, thanks());
    browser.page("http://form.test/about", PageSpec { title: "About".into(), text: "About us. ".repeat(200), ..Default::default() });
    browser
}

async fn serving(browser: &FakeBrowser, model: &FakeModel) -> Edge {
    let mut edge = Edge::new().await;
    edge.fake_model_listed().await;
    edge.env("JARVIS_BROWSER_CDP_URL", &browser.url);
    edge.start(model).await;
    edge
}

struct Ran {
    code: i32,
    stdout: String,
    stderr: String,
}

/// `jarvis <args>` against `edge`, in `dir` with `$JARVIS_OUT` under it.
fn jarvis_in(edge: &Edge, dir: &Path, env: &[(&str, &str)], args: &[&str]) -> Ran {
    let out = Command::new(env!("CARGO_BIN_EXE_jarvis-edge"))
        .arg("sdk")
        .args(args)
        .env_remove("JARVIS_CONVERSATION_ID")
        .env_remove("JARVIS_PROJECT_ID")
        .env_remove("DATABASE_URL")
        .env("JARVIS_API_URL", format!("{}/graphql", edge.url))
        .env("JARVIS_OUT", dir.join("out"))
        .env("WORK_DIR", edge.work_dir())
        .env("HOME", edge.work_dir())
        .envs(env.iter().copied())
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    Ran {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).trim_end().to_string(),
        stderr: String::from_utf8_lossy(&out.stderr).trim_end().to_string(),
    }
}

fn jarvis(edge: &Edge, args: &[&str]) -> Ran {
    jarvis_in(edge, edge.work_dir(), &[], args)
}

/// It worked: its output.
fn ok(ran: Ran) -> String {
    assert_eq!(ran.code, 0, "stdout: {}\nstderr: {}", ran.stdout, ran.stderr);
    ran.stdout
}

/// It failed: its message.
fn failed(ran: Ran, code: i32) -> String {
    assert_eq!(ran.code, code, "stdout: {}\nstderr: {}", ran.stdout, ran.stderr);
    ran.stderr
}

#[tokio::test(flavor = "multi_thread")]
async fn a_form_is_filled_in_and_sent_by_ref() {
    let browser = browser().await;
    let edge = serving(&browser, &FakeModel::start(vec![]).await).await;

    assert_eq!(ok(jarvis(&edge, &["browser", "goto", FORM])), "Navigated to http://form.test/ — \"Volunteer sign-up\"");
    let navigated = browser.calls("Page.navigate");
    assert_eq!(navigated, [json!({"session": "S1", "params": {"url": FORM}})]);

    let shot = ok(jarvis(&edge, &["browser", "snapshot"]));
    assert!(shot.starts_with("Page: Volunteer sign-up\nURL: http://form.test/\n\n- banner > navigation:\n"), "{shot}");
    assert!(shot.contains("    - textbox \"Full name\" [e4] required\n"), "{shot}");
    assert!(shot.contains("    - button \"Sign me up\" [e11]\n"), "{shot}");

    // Typing: focused and selected in the page, then inserted as typing does.
    browser.clear_calls();
    assert_eq!(
        ok(jarvis(&edge, &["browser", "type", "e4", "Ada Lovelace"])),
        "Typed 12 characters into [e4] textbox \"Full name\" — its value is now \"Ada Lovelace\""
    );
    assert_eq!(browser.calls("DOM.resolveNode")[0]["params"], json!({"backendNodeId": 98}));
    assert_eq!(browser.calls("Input.insertText")[0]["params"], json!({"text": "Ada Lovelace"}));
    let appended = ok(jarvis(&edge, &["browser", "type", "#name", ", Countess", "--append"]));
    assert!(appended.ends_with("its value is now \"Ada Lovelace, Countess\""), "{appended}");

    let selected = ok(jarvis(&edge, &["browser", "select", "e6", "all day"]));
    assert_eq!(selected, "Selected \"All day\" (value \"all\") in [e6] combobox \"Shift\" — no navigation");
    let wrong = failed(jarvis(&edge, &["browser", "select", "e6", "evening"]), 1);
    assert_eq!(wrong, "[e6] combobox \"Shift\" has no option \"evening\". Its options: Morning (8–12) | All day");
    let not_one = failed(jarvis(&edge, &["browser", "select", "e4", "x"]), 1);
    assert!(not_one.starts_with("[e4] textbox \"Full name\" is not a <select>"), "{not_one}");
    let not_a_field = failed(jarvis(&edge, &["browser", "type", "e6", "x"]), 1);
    assert!(not_a_field.starts_with("[e6] combobox \"Shift\" is not a text field (it is a combobox)"), "{not_a_field}");

    // A click is a mouse's: moved, pressed, released at the element's centre.
    browser.clear_calls();
    let clicked = ok(jarvis(&edge, &["browser", "click", "e11"]));
    assert_eq!(clicked, "Clicked [e11] button \"Sign me up\" — navigated to http://form.test/thanks — \"Thanks!\"");
    let mouse: Vec<(String, f64, f64)> = browser
        .calls("Input.dispatchMouseEvent")
        .iter()
        .map(|c| (c["params"]["type"].as_str().unwrap().to_string(), c["params"]["x"].as_f64().unwrap(), c["params"]["y"].as_f64().unwrap()))
        .collect();
    assert_eq!(
        mouse,
        [("mouseMoved".into(), 60.0, 40.0), ("mousePressed".into(), 60.0, 40.0), ("mouseReleased".into(), 60.0, 40.0)]
    );
    assert!(browser.calls("DOM.scrollIntoViewIfNeeded").len() == 1);

    // The page changed: the old refs are refused, not guessed at.
    let stale = failed(jarvis(&edge, &["browser", "click", "e4"]), 1);
    assert_eq!(stale, "e4 is stale: the page has navigated since the snapshot — take a new one (`jarvis browser snapshot`).");
    assert_eq!(ok(jarvis(&edge, &["browser", "back"])), "Went back to http://form.test/ — \"Volunteer sign-up\"");

    // Enter on a field submits.
    ok(jarvis(&edge, &["browser", "snapshot"]));
    let submitted = ok(jarvis(&edge, &["browser", "type", "e5", "ada@example.com", "--submit"]));
    assert!(submitted.ends_with("\nPressed Enter — navigated to http://form.test/thanks — \"Thanks!\""), "{submitted}");
}

#[tokio::test(flavor = "multi_thread")]
async fn refs_are_checked_before_they_are_used() {
    let browser = browser().await;
    let edge = serving(&browser, &FakeModel::start(vec![]).await).await;
    ok(jarvis(&edge, &["browser", "goto", FORM]));

    let none = failed(jarvis(&edge, &["browser", "click", "e3"]), 1);
    assert_eq!(none, "There is no snapshot yet, so no e3: `jarvis browser snapshot` lists the refs (or give a CSS selector).");
    ok(jarvis(&edge, &["browser", "snapshot"]));
    assert_eq!(failed(jarvis(&edge, &["browser", "click", "e99"]), 1), "There is no e99 in the last snapshot (e1–e14).");
    // Gone from the page since (a script re-rendered it).
    browser.with(|b| b.removed.insert(136));
    let gone = failed(jarvis(&edge, &["browser", "click", "[e11]"]), 1);
    assert_eq!(gone, "e11 is stale: that element is gone from the page since the snapshot — take a new one (`jarvis browser snapshot`).");
    // Selectors and text.
    assert_eq!(failed(jarvis(&edge, &["browser", "click", "#nothing"]), 1), "Nothing on the page matches \"#nothing\".");
    let bad = failed(jarvis(&edge, &["browser", "click", "!!"]), 1);
    assert_eq!(bad, "\"!!\" isn't a selector the page takes: SyntaxError: '!!' is not a valid selector.");
    browser.with(|b| b.removed.clear());
    let by_text = ok(jarvis(&edge, &["browser", "click", "text=Sign me up"]));
    assert!(by_text.starts_with("Clicked \"text=Sign me up\" (button#n136) — navigated to http://form.test/thanks"), "{by_text}");
    // A snapshot of one part numbers its own refs.
    browser.with(|b| b.pages.get_mut(THANKS).unwrap().selectors.insert("main".into(), 7));
    let part = ok(jarvis(&edge, &["browser", "snapshot", "--selector", "main"]));
    assert_eq!(part, "Page: Thanks!\nURL: http://form.test/thanks\n\n- heading \"Thanks!\"");
    // Another tab's refs aren't this one's.
    ok(jarvis(&edge, &["browser", "snapshot"]));
    ok(jarvis(&edge, &["browser", "new-tab"]));
    assert_eq!(failed(jarvis(&edge, &["browser", "click", "e1"]), 1), "e1 is from a snapshot of another tab — take a new snapshot (`jarvis browser snapshot`).");
}

#[tokio::test(flavor = "multi_thread")]
async fn keys_scrolling_waiting_and_scripts() {
    let browser = browser().await;
    let edge = serving(&browser, &FakeModel::start(vec![]).await).await;
    ok(jarvis(&edge, &["browser", "goto", FORM]));

    browser.clear_calls();
    assert_eq!(ok(jarvis(&edge, &["browser", "press", "Shift+Tab"])), "Pressed Shift+Tab — no navigation (focus on input#q)");
    let keys: Vec<Value> = browser.calls("Input.dispatchKeyEvent").into_iter().map(|c| c["params"].clone()).collect();
    assert_eq!(keys[0], json!({"type": "rawKeyDown", "key": "Tab", "code": "Tab", "modifiers": 8, "windowsVirtualKeyCode": 9, "nativeVirtualKeyCode": 9}));
    assert_eq!(keys[1]["type"], "keyUp");
    let enter = ok(jarvis(&edge, &["browser", "press", "Enter"]));
    assert_eq!(enter, "Pressed Enter — navigated to http://form.test/thanks — \"Thanks!\" (focus on input#q)");
    assert!(failed(jarvis(&edge, &["browser", "press", "Hyper+x"]), 1).starts_with("Unknown modifier"));

    browser.clear_calls();
    assert_eq!(ok(jarvis(&edge, &["browser", "scroll"])), "Scrolled down — showing 480–1080 of 2400 px");
    let wheel = &browser.calls("Input.dispatchMouseEvent")[0]["params"];
    assert_eq!((wheel["type"].as_str(), wheel["x"].as_f64(), wheel["y"].as_f64(), wheel["deltaY"].as_f64()), (Some("mouseWheel"), Some(400.0), Some(300.0), Some(480.0)));
    assert_eq!(ok(jarvis(&edge, &["browser", "scroll", "bottom"])), "Scrolled bottom — showing 1800–2400 of 2400 px");
    assert_eq!(ok(jarvis(&edge, &["browser", "scroll", "up"])), "Scrolled up — showing 1320–1920 of 2400 px");

    ok(jarvis(&edge, &["browser", "back"]));
    assert_eq!(ok(jarvis(&edge, &["browser", "wait", "150"])), "Waited 150 ms — on http://form.test/ — \"Volunteer sign-up\"");
    assert!(ok(jarvis(&edge, &["browser", "wait", "text=river"])).starts_with("\"text=river\" is there (after 0."));
    let never = failed(jarvis(&edge, &["browser", "wait", "#later", "--timeout", "1"]), 1);
    assert_eq!(never, "\"#later\" did not appear within 1 s — on http://form.test/ — \"Volunteer sign-up\"");

    browser.with(|b| {
        b.evals.insert("6 * 7".into(), json!({"type": "number", "value": 42}));
        b.evals.insert("document.title".into(), json!({"type": "string", "value": "Volunteer sign-up"}));
    });
    assert_eq!(ok(jarvis(&edge, &["browser", "eval", "6 * 7"])), "42");
    assert_eq!(ok(jarvis(&edge, &["browser", "eval", "document.title"])), "Volunteer sign-up");
    assert_eq!(failed(jarvis(&edge, &["browser", "eval", "nope.x"]), 1), "ReferenceError: nope.x is not defined");
    let eval = browser.calls("Runtime.evaluate").into_iter().find(|c| c["params"]["expression"] == "6 * 7").unwrap();
    assert_eq!(eval["params"]["replMode"], true);
    assert_eq!(eval["params"]["awaitPromise"], true);
}

#[tokio::test(flavor = "multi_thread")]
async fn tabs_are_listed_switched_opened_and_closed_and_reads_follow() {
    let browser = browser().await;
    let edge = serving(&browser, &FakeModel::start(vec![]).await).await;
    ok(jarvis(&edge, &["browser", "goto", FORM]));
    ok(jarvis(&edge, &["browser", "snapshot"]));

    // A link that opens a tab: it is the agent's now.
    let opened = ok(jarvis(&edge, &["browser", "click", "e2"]));
    assert_eq!(opened, "Clicked [e2] link \"About us\" — opened a new tab [1] — now driving it: http://form.test/about — \"About\"");
    assert_eq!(ok(jarvis(&edge, &["browser", "tabs"])), "  [0] http://form.test/ — \"Volunteer sign-up\"\n* [1] http://form.test/about — \"About\"");

    let new = ok(jarvis(&edge, &["browser", "new-tab", THANKS]));
    assert_eq!(new, "Opened tab [2]\nNavigated to http://form.test/thanks — \"Thanks!\"");
    assert_eq!(ok(jarvis(&edge, &["browser", "tab", "0"])), "Now on tab [0]: http://form.test/ — \"Volunteer sign-up\"");
    assert!(browser.calls("Target.activateTarget").iter().any(|c| c["params"]["targetId"] == "T1"));
    assert_eq!(failed(jarvis(&edge, &["browser", "tab", "7"]), 1), "There is no tab [7]: the browser has 3 (0–2) — `jarvis browser tabs` lists them.");

    // A read goes to the agent's tab, whichever it is.
    ok(jarvis(&edge, &["browser", "tab", "2"]));
    browser.clear_calls();
    let read = edge.graphql(READ, json!({"u": "http://form.test/about"}), &[]).await;
    assert!(read["data"]["webRead"].as_str().unwrap().contains("About us."), "{read}");
    assert_eq!(browser.calls("Page.navigate")[0]["session"], "S3");

    let closed = ok(jarvis(&edge, &["browser", "close-tab"]));
    assert_eq!(closed, "Closed tab [2] (http://form.test/about); now on tab [1]: http://form.test/about — \"About\"");
    ok(jarvis(&edge, &["browser", "close-tab", "0"]));
    assert_eq!(ok(jarvis(&edge, &["browser", "tabs"])), "* [0] http://form.test/about — \"About\"");
    let last = failed(jarvis(&edge, &["browser", "close-tab"]), 1);
    assert_eq!(last, "That is the only tab, and the browser keeps one: `jarvis browser goto about:blank` empties it.");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dialog_is_answered_while_its_click_waits() {
    let browser = browser().await;
    let edge = serving(&browser, &FakeModel::start(vec![]).await).await;
    ok(jarvis(&edge, &["browser", "goto", THANKS]));
    ok(jarvis(&edge, &["browser", "snapshot"]));
    let clicked = ok(jarvis(&edge, &["browser", "click", "e1"]));
    assert_eq!(clicked, "Clicked [e1] link \"Delete my sign-up\" — no navigation\nA confirm dialog said \"Really delete?\" — accepted.");
    assert_eq!(browser.with(|b| b.dialogs_answered.clone()), [json!({"accept": true, "promptText": ""})]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_screenshot_reaches_the_model_through_run() {
    let browser = browser().await;
    let model = FakeModel::seeing(vec![
        Reply::call("run", json!({"command": "jarvis browser goto http://form.test/ && jarvis browser screenshot --full"})),
        Reply::text("It is a sign-up form."),
    ])
    .await;
    let edge = serving(&browser, &model).await;
    edge.conversation("c", "Look", false).await;
    let start = "mutation($input: StartTaskInput!) { startTask(input: $input) { taskId } }";
    let started = edge.graphql(start, json!({"input": {"query": "what is on the form page?", "model": MODEL, "conversationId": "c"}}), &[]).await;
    assert!(started["data"]["startTask"]["taskId"].is_string(), "{started}");
    edge.idle().await;

    let sent = model.requests()[1]["messages"].as_array().unwrap().iter().rfind(|m| m["role"] == "tool").unwrap().clone();
    assert_eq!(
        sent["content"],
        "Navigated to http://form.test/ — \"Volunteer sign-up\"\n\
         Saved out/browser-1.png — 800×2400 px, the full page of http://form.test/\n\
         [out/browser-1.png: image/png — image 1, shown after this text]"
    );
    assert_eq!(sent["images"], json!([DOT]));
    let shot = &browser.calls("Page.captureScreenshot")[0]["params"];
    assert_eq!(shot["captureBeyondViewport"], true);
    assert_eq!(shot["clip"], json!({"x": 0, "y": 0, "width": 800.0, "height": 2400.0, "scale": 0.5}));
    assert!(edge.work_dir().join("workspaces/c/out/browser-1.png").is_file());

    // Outside a `run` command: the current directory, numbered on.
    let dir = edge.work_dir().join("elsewhere");
    std::fs::create_dir_all(dir.join("out")).unwrap();
    std::fs::write(dir.join("out/browser-4.png"), b"x").unwrap();
    let saved = ok(jarvis_in(&edge, &dir, &[], &["browser", "screenshot"]));
    assert_eq!(saved, "Saved out/browser-5.png — 800×600 px, the viewport of http://form.test/");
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
                 ... on BrowserStepEvent { url phase } ... on ApprovalRequestEvent { tool } } }";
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

/// `browserAct` as the agent in `conversation`, in the background.
fn act_as(edge: &Edge, conversation: &str, action: &str, args: Value) -> tokio::task::JoinHandle<Value> {
    let (url, conversation, action) = (edge.url.clone(), conversation.to_string(), action.to_string());
    tokio::spawn(async move {
        reqwest::Client::new()
            .post(format!("{url}/graphql"))
            .header("X-Jarvis-Caller", "agent")
            .header("X-Jarvis-Conversation", conversation)
            .json(&json!({"query": ACT, "variables": {"a": action, "x": args}}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_challenge_after_goto_waits_for_a_human_and_holds_the_browser() {
    let browser = browser().await;
    let model = FakeModel::holding(vec![Reply::text("Done.")], 0).await;
    let edge = serving(&browser, &model).await;
    let start = "mutation($input: StartTaskInput!) { startTask(input: $input) { taskId conversationId } }";
    let started = edge.graphql(start, json!({"input": {"query": "sign me up", "model": MODEL}}), &[]).await;
    let task = started["data"]["startTask"]["taskId"].as_str().unwrap_or_else(|| panic!("{started}")).to_string();
    let conversation = started["data"]["startTask"]["conversationId"].as_str().unwrap().to_string();
    model.held().await;

    browser.show(FORM, vec![("Just a moment...", "Checking your browser."), ("Volunteer sign-up", "The form.")]);
    let going = act_as(&edge, &conversation, "goto", json!({"url": FORM}));
    let asked = edge.until("SELECT id, tool, parent_id FROM approvals WHERE status = 'pending'").await;
    assert_eq!((asked[0]["tool"].as_str(), asked[0]["parent_id"].as_str()), (Some("browser challenge"), Some(conversation.as_str())));

    // Meanwhile the browser is the challenge's: a read and an action wait their turn.
    let snapshot = act_as(&edge, &conversation, "snapshot", json!({}));
    let reading = {
        let url = edge.url.clone();
        tokio::spawn(async move {
            reqwest::Client::new().post(format!("{url}/graphql")).json(&json!({"query": READ, "variables": {"u": THANKS}})).send().await.unwrap().json::<Value>().await.unwrap()
        })
    };
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(!going.is_finished() && !snapshot.is_finished() && !reading.is_finished());
    let resolve = "mutation($id: String!) { resolveApproval(id: $id, answer: \"yes\") { __typename } }";
    edge.graphql(resolve, json!({"id": asked[0]["id"]}), &[]).await;

    let went = tokio::time::timeout(Duration::from_secs(20), going).await.unwrap().unwrap();
    let text = went["data"]["browserAct"]["text"].as_str().unwrap_or_else(|| panic!("{went}"));
    assert_eq!(
        text,
        "Navigated to http://form.test/ — \"Volunteer sign-up\"\n\
         It was a challenge page (\"checking your browser\"); a human cleared it in the browser window. Now on http://form.test/ — \"Volunteer sign-up\""
    );
    let shot = tokio::time::timeout(Duration::from_secs(20), snapshot).await.unwrap().unwrap();
    assert!(shot["data"]["browserAct"]["text"].as_str().is_some(), "{shot}");
    let read = tokio::time::timeout(Duration::from_secs(20), reading).await.unwrap().unwrap();
    assert!(read["data"]["webRead"].as_str().is_some(), "{read}");
    assert_eq!(browser.state.peak.load(Ordering::SeqCst), 1, "one driver at a time");

    model.release();
    let events = run_events(&edge, &task).await;
    let browsing: Vec<Value> =
        events.into_iter().filter(|e| e["__typename"] == "BrowserStepEvent" || e["__typename"] == "ApprovalRequestEvent").collect();
    assert_eq!(
        browsing[..3],
        [
            json!({"__typename": "BrowserStepEvent", "url": FORM, "phase": "start"}),
            json!({"__typename": "ApprovalRequestEvent", "tool": "browser challenge"}),
            json!({"__typename": "BrowserStepEvent", "url": FORM, "phase": "done"}),
        ]
    );
    // Then the snapshot it held up, on whichever page the read (which has no run to announce on) left.
    let phases: Vec<&str> = browsing[3..].iter().map(|e| e["phase"].as_str().unwrap()).collect();
    assert_eq!(phases, ["start", "done"], "{browsing:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn with_nobody_to_ask_a_challenge_is_said() {
    let browser = browser().await;
    let edge = serving(&browser, &FakeModel::start(vec![]).await).await;
    browser.show(FORM, vec![("Just a moment...", "Checking your browser.")]);
    let out = ok(jarvis(&edge, &["browser", "goto", "http://form.test/"]));
    assert_eq!(
        out,
        "Navigated to http://form.test/ — \"Volunteer sign-up\"\nThis looks like a challenge page (\"checking your browser\"): \
         a human has to clear it in the browser window — there is no conversation to ask in."
    );
    assert!(edge.rows("SELECT id FROM approvals").await.is_empty());
    browser.with(|b| b.failing.insert("http://gone.test/".into(), "net::ERR_NAME_NOT_RESOLVED".into()));
    assert_eq!(failed(jarvis(&edge, &["browser", "goto", "http://gone.test/"]), 1), "net::ERR_NAME_NOT_RESOLVED at http://gone.test/");
    let unknown = edge.graphql(ACT, json!({"a": "dance", "x": {}}), &[]).await;
    assert!(unknown["errors"][0]["message"].as_str().unwrap().starts_with("Unknown browser action \"dance\". Actions: goto, snapshot"), "{unknown}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_command_has_help_and_says_how_it_is_called() {
    let browser = browser().await;
    let edge = serving(&browser, &FakeModel::start(vec![]).await).await;
    let all = ok(jarvis(&edge, &["help"]));
    assert!(all.contains("\n  browser       drive the persistent logged-in browser"), "{all}");
    let help = ok(jarvis(&edge, &["help", "browser"]));
    assert!(help.starts_with("jarvis browser — drive the persistent logged-in browser"), "{help}");
    for usage in [
        "jarvis browser goto URL",
        "jarvis browser snapshot [--selector SELECTOR] [--max-chars MAX_CHARS] [--offset OFFSET]",
        "jarvis browser type TARGET TEXT [--submit] [--append]",
        "jarvis browser new-tab [--url URL]",
        "jarvis browser close-tab [--index INDEX]",
    ] {
        assert!(help.contains(usage), "{usage} in {help}");
    }
    assert_eq!(ok(jarvis(&edge, &["browser"])), help);
    let missing = failed(jarvis(&edge, &["browser", "click"]), 2);
    assert!(
        missing.starts_with("jarvis.browser_click(): missing a required argument: 'target'\nUsage: jarvis.browser_click(target: str) -> str\n       jarvis browser click TARGET"),
        "{missing}"
    );
    let unknown = failed(jarvis(&edge, &["browser", "dance"]), 2);
    assert!(unknown.starts_with("jarvis browser: no command \"dance\". Available: goto, snapshot, click, type"), "{unknown}");
    assert!(ok(jarvis(&edge, &["browser", "new-tab", "--help"])).starts_with("jarvis browser new-tab [--url URL]"));
    // Python names it browser_<verb>; `call` gives one JSON value.
    let called = ok(jarvis(&edge, &["call", "browser_tabs"]));
    assert_eq!(called, "\"* [0] about:blank\"");

    // Switched off: refused, and gone from help.
    let policy = json!({"sdk:browser_click": {"enabled": false}}).to_string();
    edge.execute("INSERT INTO config_settings (key, value, updated_at) VALUES ('tools.policy', ?, '2026-10-04 00:00:00.000000')", &[&policy]).await;
    assert!(!ok(jarvis(&edge, &["help", "browser"])).contains("browser click"));
    assert!(failed(jarvis(&edge, &["browser", "click", "e1"]), 1).starts_with("jarvis.browser_click is switched off in Settings → Tools."));
}
