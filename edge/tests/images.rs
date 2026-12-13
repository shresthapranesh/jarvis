//! The images a `run` command writes under `$JARVIS_OUT`, as the model is
//! sent them: after the command's text in its result for a model that reads
//! images — a few, of a size, their bytes kept as blobs — and as a line of
//! the text for one that doesn't, including one the conversation moved to.

mod support;

use serde_json::{Value, json};
use support::{Edge, FakeModel, MODEL, Reply};

const START: &str = "mutation($input: StartTaskInput!) { startTask(input: $input) { taskId conversationId queued } }";

/// A 1×1 PNG.
const DOT: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

/// A command that writes the dot `times` times under `$JARVIS_OUT`
/// (`d1.png`…), after `before`, then prints.
fn dots(before: &str, times: usize) -> Reply {
    let command = format!(
        "{before}for i in $(seq 1 {times}); do printf %s {DOT} | base64 -d > \"$JARVIS_OUT/d$i.png\"; done; echo drawn"
    );
    Reply::call("run", json!({"command": command}))
}

async fn edge() -> Edge {
    let edge = Edge::new().await;
    edge.fake_model_listed().await;
    edge.conversation("c", "Charts", false).await;
    edge
}

/// A chat turn on conversation `c`, run to its end.
async fn turn(edge: &Edge) {
    let input = json!({"input": {"query": "draw it", "model": MODEL, "conversationId": "c"}});
    let started = edge.graphql(START, input, &[]).await;
    assert!(started["data"]["startTask"]["taskId"].is_string(), "{started}");
    edge.idle().await;
}

/// The tool message of a request to the model.
fn result(request: &Value) -> Value {
    let messages = request["messages"].as_array().unwrap();
    let tools: Vec<&Value> = messages.iter().filter(|m| m["role"] == "tool").collect();
    assert_eq!(tools.len(), 1, "{messages:?}");
    tools[0].clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_that_reads_images_is_sent_the_command_s() {
    let fake = FakeModel::seeing(vec![dots("", 1), Reply::text("A dot.")]).await;
    let mut edge = edge().await;
    edge.start(&fake).await;
    turn(&edge).await;

    let sent = result(&fake.requests()[1]);
    assert_eq!(sent["content"], "drawn\n[out/d1.png: image/png — image 1, shown after this text]");
    assert_eq!(sent["images"], json!([DOT]));
    // The bytes are a blob the thread names, not base64 in its rows.
    let blobs = edge.rows("SELECT hash, mime_type, size FROM transcript_blobs").await;
    assert_eq!(blobs.len(), 1, "{blobs:?}");
    assert_eq!(blobs[0]["mime_type"], "image/png");
    let stored = edge.rows("SELECT data FROM thread_messages WHERE thread_id = 'c' AND role = 'tool'").await;
    let stored = stored[0]["data"].as_str().unwrap();
    assert!(stored.contains(blobs[0]["hash"].as_str().unwrap()) && !stored.contains(DOT), "{stored}");
    // The step the UI shows is the text.
    let step = edge.rows("SELECT data FROM steps WHERE node = 'tools'").await;
    let step: Value = serde_json::from_str(step[0]["data"].as_str().unwrap()).unwrap();
    assert_eq!(step, json!({"tool": "run", "output": sent["content"]}));
    let reply = edge.rows("SELECT content FROM messages WHERE conversation_id = 'c' AND role = 'assistant'").await;
    assert_eq!(reply[0]["content"], "A dot.");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_that_does_not_is_told_in_text() {
    let fake = FakeModel::start(vec![dots("", 1), Reply::text("Something was drawn.")]).await;
    let mut edge = edge().await;
    edge.start(&fake).await;
    turn(&edge).await;

    let sent = result(&fake.requests()[1]);
    assert_eq!(sent["content"], "drawn\n[out/d1.png: image/png — not shown here]");
    assert!(sent.get("images").is_none(), "{sent}");
    assert!(edge.rows("SELECT hash FROM transcript_blobs").await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_sends_a_few_images_of_a_size() {
    // Written first, too large; then five dots, one more than a result carries.
    let big = "head -c 2200000 /dev/zero > \"$JARVIS_OUT/a_big.png\"; ";
    let fake = FakeModel::seeing(vec![dots(big, 5), Reply::text("Five dots.")]).await;
    let mut edge = edge().await;
    edge.start(&fake).await;
    turn(&edge).await;

    let sent = result(&fake.requests()[1]);
    let text = sent["content"].as_str().unwrap();
    assert!(text.starts_with("drawn\n[out/a_big.png: image/png — not shown: too large (2.1 MB; the limit is 1.5 MB)]"), "{text}");
    for n in 1..=4 {
        assert!(text.contains(&format!("[out/d{n}.png: image/png — image {n}, shown after this text]")), "{text}");
    }
    assert!(text.ends_with("[out/d5.png: image/png — not shown: a result shows at most 4 images]"), "{text}");
    assert_eq!(sent["images"], json!([DOT, DOT, DOT, DOT]));
    // One picture, one blob.
    assert_eq!(edge.rows("SELECT hash FROM transcript_blobs").await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_what_a_command_wrote_is_sent() {
    let fake = FakeModel::seeing(vec![
        dots("", 1),
        Reply::call("run", json!({"command": "ls out; echo not-an-image > \"$JARVIS_OUT/notes.txt\""})),
        Reply::text("Done."),
    ])
    .await;
    let mut edge = edge().await;
    edge.start(&fake).await;
    turn(&edge).await;

    // The dot from the first call isn't sent again with the second.
    let second = fake.requests()[2]["messages"].as_array().unwrap().iter().rfind(|m| m["role"] == "tool").unwrap().clone();
    assert_eq!(second["content"], "d1.png");
    assert!(second.get("images").is_none(), "{second}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_moved_to_a_model_that_does_not_read_them_is_told_in_text() {
    let seeing = FakeModel::seeing(vec![dots("", 1), Reply::text("A dot.")]).await;
    let mut edge = edge().await;
    edge.start(&seeing).await;
    turn(&edge).await;
    assert_eq!(result(&seeing.requests()[1])["images"], json!([DOT]));

    // The same model id, served by one that no longer reads images.
    edge.stop();
    let blind = FakeModel::start(vec![Reply::text("Still a dot.")]).await;
    edge.start(&blind).await;
    turn(&edge).await;
    let sent = result(&blind.requests()[0]);
    assert_eq!(
        sent["content"],
        "drawn\n[out/d1.png: image/png — image 1, shown after this text]\n\
         [image/png output — not shown: this model isn't sent images in tool results]"
    );
    assert!(sent.get("images").is_none(), "{sent}");
}
