//! The running server's GraphQL, as the agent: `X-Jarvis-Caller: agent` (so
//! the server gates its destructive writes — the same mutation from the web
//! UI *is* the human's say-so) and its conversation in
//! `X-Jarvis-Conversation`. Endpoint: `$JARVIS_API_URL`, else
//! `http://127.0.0.1:8000/graphql` (the server sets it for its commands).

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};

pub const DEFAULT_API_URL: &str = "http://127.0.0.1:8000/graphql";
pub const TIMEOUT: Duration = Duration::from_secs(30);

pub struct Client {
    http: reqwest::Client,
    pub url: String,
    conversation: Option<String>,
}

impl Client {
    pub fn new(conversation: Option<String>) -> Self {
        let url = std::env::var("JARVIS_API_URL").ok().filter(|u| !u.is_empty()).unwrap_or_else(|| DEFAULT_API_URL.into());
        Client { http: reqwest::Client::new(), url, conversation }
    }

    /// `data`, or the server's message.
    pub async fn query(&self, query: &str, variables: Value) -> Result<Value, String> {
        self.query_for(query, variables, TIMEOUT).await
    }

    pub async fn query_for(&self, query: &str, variables: Value, timeout: Duration) -> Result<Value, String> {
        let mut request = self
            .http
            .post(&self.url)
            .timeout(timeout)
            .header("X-Jarvis-Caller", "agent")
            .json(&json!({"query": query, "variables": variables}));
        if let Some(c) = &self.conversation {
            request = request.header("X-Jarvis-Conversation", c);
        }
        let response = request.send().await.map_err(|e| format!("Could not reach the Jarvis API at {}: {e}", self.url))?;
        let status = response.status();
        let body: Option<Value> = response.json().await.ok();
        if let Some(errors) = body.as_ref().and_then(|b| b["errors"].as_array()).filter(|e| !e.is_empty()) {
            let messages: Vec<String> =
                errors.iter().map(|e| e["message"].as_str().map_or_else(|| e.to_string(), String::from)).collect();
            return Err(format!("GraphQL error: {}", messages.join("; ")));
        }
        if !status.is_success() {
            return Err(format!("The Jarvis API at {} answered {status}", self.url));
        }
        Ok(body.map(|mut b| b["data"].take()).filter(|d| !d.is_null()).unwrap_or_else(|| json!({})))
    }
}

/// A Relay global id — base64(`Type:raw id`), what the mutations take.
pub fn gid(type_name: &str, raw: &str) -> String {
    STANDARD.encode(format!("{type_name}:{raw}"))
}

/// A global id's raw id; anything else as it is.
pub fn raw_id(id: &Value) -> Value {
    let Some(s) = id.as_str() else { return id.clone() };
    match crate::gql::codec::decode_global_id(s) {
        Ok((_, raw)) => Value::String(raw),
        Err(_) => id.clone(),
    }
}
