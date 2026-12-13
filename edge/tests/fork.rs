//! `retryMessage`: a chat reply answered again in a new conversation that
//! holds everything before the message it answered. The original is untouched.

mod support;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use support::{Edge, FakeModel, MODEL, Reply};

const START: &str = "mutation($input: StartTaskInput!) { startTask(input: $input) { taskId conversationId } }";
const RETRY: &str = "mutation($m: String!) { retryMessage(messageId: $m) { taskId conversationId } }";

/// One turn in `conversation`, run to its end; its reply's id.
async fn ask(edge: &Edge, conversation: &str, query: &str) -> String {
    let input = json!({"input": {"query": query, "model": MODEL, "conversationId": conversation}});
    let body = edge.graphql(START, input, &[]).await;
    let task = body["data"]["startTask"]["taskId"].as_str().unwrap_or_else(|| panic!("{body}")).to_string();
    edge.idle().await;
    task
}

async fn retry(edge: &Edge, message: &str) -> Value {
    edge.graphql(RETRY, json!({"m": message}), &[]).await
}

/// The user and assistant texts a model request carried, in order.
fn said(request: &Value) -> Vec<(String, String)> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "user" || m["role"] == "assistant")
        .map(|m| (m["role"].as_str().unwrap().to_string(), m["content"].as_str().unwrap_or_default().to_string()))
        .collect()
}

fn turn(role: &str, content: &str) -> (String, String) {
    (role.to_string(), content.to_string())
}

async fn messages(edge: &Edge, conversation: &str) -> Vec<Value> {
    edge.rows(&format!(
        "SELECT role, content, status FROM messages WHERE conversation_id = '{conversation}' ORDER BY created_at, rowid"
    ))
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retried_reply_is_answered_again_in_a_fork() {
    let fake = FakeModel::start(vec![Reply::text("Paris."), Reply::text("About 2 million."), Reply::text("2.1 million.")]).await;
    let mut edge = Edge::new().await;
    edge.fake_model_listed().await;
    edge.conversation("a", "Capitals", false).await;
    edge.start(&fake).await;

    ask(&edge, "a", "capital of France?").await;
    let second = ask(&edge, "a", "its population?").await;
    let original = messages(&edge, "a").await;

    let body = retry(&edge, &second).await;
    assert!(body.get("errors").is_none(), "{body}");
    let fork = body["data"]["retryMessage"]["conversationId"].as_str().unwrap().to_string();
    assert_ne!(fork, "a");
    edge.idle().await;

    // The fork: the first exchange, the question again, and its new answer.
    assert_eq!(
        messages(&edge, &fork).await,
        [
            json!({"role": "user", "content": "capital of France?", "status": "done"}),
            json!({"role": "assistant", "content": "Paris.", "status": "done"}),
            json!({"role": "user", "content": "its population?", "status": "done"}),
            json!({"role": "assistant", "content": "2.1 million.", "status": "done"}),
        ]
    );
    let row = edge.rows(&format!("SELECT title, surface, forked_from FROM conversations WHERE id = '{fork}'")).await;
    assert_eq!(row, [json!({"title": "Capitals", "surface": "web", "forked_from": "a"})]);
    // Its reply's run is the one the mutation named, on the fork's thread.
    let job = edge.rows(&format!("SELECT id, thread_id FROM jobs WHERE thread_id = '{fork}'")).await;
    assert_eq!(job, [json!({"id": body["data"]["retryMessage"]["taskId"], "thread_id": fork})]);

    // The model saw the first exchange and the question — not the answer retried.
    let asked = fake.requests();
    assert_eq!(
        said(&asked[2]),
        [turn("user", "capital of France?"), turn("assistant", "Paris."), turn("user", "its population?")]
    );

    // The original is as it was.
    assert_eq!(messages(&edge, "a").await, original);

    // And the fork says where it came from.
    let query = "query($id: ID!) { conversation(id: $id) { forkedFrom { title } } }";
    let id = STANDARD.encode(format!("Conversation:{fork}"));
    let body = edge.graphql(query, json!({"id": id}), &[]).await;
    assert_eq!(body["data"]["conversation"]["forkedFrom"], json!({"title": "Capitals"}), "{body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn retrying_the_first_reply_carries_nothing_before_it() {
    let fake = FakeModel::start(vec![Reply::text("Hello."), Reply::text("Anything else?"), Reply::text("Hi there.")]).await;
    let mut edge = Edge::new().await;
    edge.fake_model_listed().await;
    edge.conversation("a", "Greeting", false).await;
    edge.start(&fake).await;

    let first = ask(&edge, "a", "hi").await;
    ask(&edge, "a", "and?").await;

    let body = retry(&edge, &first).await;
    let fork = body["data"]["retryMessage"]["conversationId"].as_str().unwrap_or_else(|| panic!("{body}")).to_string();
    edge.idle().await;

    assert_eq!(
        messages(&edge, &fork).await,
        [
            json!({"role": "user", "content": "hi", "status": "done"}),
            json!({"role": "assistant", "content": "Hi there.", "status": "done"}),
        ]
    );
    assert_eq!(said(&fake.requests()[2]), [turn("user", "hi")]);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_cannot_be_retried() {
    let fake = FakeModel::start(vec![Reply::text("Done.")]).await;
    let mut edge = Edge::new().await;
    edge.fake_model_listed().await;
    edge.conversation("a", "Chat", false).await;
    edge.start(&fake).await;

    let reply = ask(&edge, "a", "go").await;
    let question = edge.rows("SELECT id FROM messages WHERE role = 'user'").await[0]["id"].as_str().unwrap().to_string();
    edge.execute("UPDATE conversations SET surface = 'subagent' WHERE id = 'a'", &[]).await;
    let before = edge.rows("SELECT id FROM conversations").await;

    for (message, why) in [
        ("nope", "message not found: nope".to_string()),
        (question.as_str(), "only a reply can be retried".to_string()),
        (reply.as_str(), "only a chat's replies can be retried".to_string()),
    ] {
        let body = retry(&edge, message).await;
        let errors: Vec<&Value> = body["errors"].as_array().unwrap_or_else(|| panic!("{body}")).iter().map(|e| &e["message"]).collect();
        assert_eq!(errors, [&json!(why)], "{message}");
    }
    assert_eq!(edge.rows("SELECT id FROM conversations").await, before);
}
