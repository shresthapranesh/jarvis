//! `jarvis search`: Tavily (`TAVILY_API_KEY`) or Brave Search
//! (`BRAVE_API_KEY`) when a key is set, in that order, then DuckDuckGo's
//! keyless HTML page — the first that answers with results. Keys are read
//! from the server's environment when the search runs, as the agent's
//! scripts read theirs.
//!
//! The DuckDuckGo rung replaces the `ddgs` package: one POST to
//! `html.duckduckgo.com/html/`, its result blocks parsed. Best-effort —
//! DuckDuckGo answers automated clients from some addresses with a bot
//! check, which is said as such; a key is the reliable path.
//!
//! The endpoints can be moved for tests: `JARVIS_TAVILY_URL`,
//! `JARVIS_BRAVE_URL`, `JARVIS_DDG_URL`.

use std::time::Duration;

use scraper::{Html, Selector};
use serde::Serialize;
use serde_json::{Value, json};

use super::fetch::{UA, describe};

const TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Serialize, Debug, Clone, PartialEq, async_graphql::SimpleObject)]
#[graphql(name = "WebSearchResult")]
pub struct Hit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

fn endpoint(var: &str, default: &str) -> String {
    std::env::var(var).ok().filter(|v| !v.trim().is_empty()).unwrap_or_else(|| default.to_string())
}

fn key(var: &str) -> String {
    std::env::var(var).unwrap_or_default().trim().to_string()
}

/// The first provider's non-empty results, or every provider's failure.
pub async fn search(http: &reqwest::Client, query: &str, max_results: usize) -> Result<Vec<Hit>, String> {
    let (tavily, brave) = (key("TAVILY_API_KEY"), key("BRAVE_API_KEY"));
    let mut errors = Vec::new();
    for name in ["tavily", "brave", "duckduckgo"] {
        let got = match name {
            "tavily" if !tavily.is_empty() => self::tavily(http, query, max_results, &tavily).await,
            "brave" if !brave.is_empty() => self::brave(http, query, max_results, &brave).await,
            "duckduckgo" => duckduckgo(http, query, max_results).await,
            _ => continue,
        };
        match got {
            Ok(hits) if !hits.is_empty() => return Ok(hits),
            Ok(_) => errors.push(format!("{name}: no results")),
            Err(e) => errors.push(format!("{name}: {e}")),
        }
    }
    Err(format!("all search providers failed — {}", errors.join("; ")))
}

async fn checked(response: Result<reqwest::Response, reqwest::Error>) -> Result<reqwest::Response, String> {
    let response = response.map_err(|e| describe(&e))?;
    let status = response.status();
    if status.is_client_error() || status.is_server_error() {
        let kind = if status.is_client_error() { "Client" } else { "Server" };
        return Err(format!("{kind} error '{status}' for url '{}'", response.url()));
    }
    Ok(response)
}

fn text(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

async fn tavily(http: &reqwest::Client, query: &str, max_results: usize, key: &str) -> Result<Vec<Hit>, String> {
    let url = endpoint("JARVIS_TAVILY_URL", "https://api.tavily.com/search");
    let body = json!({"api_key": key, "query": query, "max_results": max_results});
    let response = checked(http.post(url).timeout(TIMEOUT).json(&body).send().await).await?;
    let data: Value = response.json().await.map_err(|e| describe(&e))?;
    Ok(data["results"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| Hit { title: text(&r["title"]), url: text(&r["url"]), snippet: text(&r["content"]) })
        .collect())
}

async fn brave(http: &reqwest::Client, query: &str, max_results: usize, key: &str) -> Result<Vec<Hit>, String> {
    let url = endpoint("JARVIS_BRAVE_URL", "https://api.search.brave.com/res/v1/web/search");
    let request = http
        .get(url)
        .timeout(TIMEOUT)
        .query(&[("q", query), ("count", &max_results.to_string())])
        .header("X-Subscription-Token", key)
        .header("Accept", "application/json");
    let data: Value = checked(request.send().await).await?.json().await.map_err(|e| describe(&e))?;
    Ok(data["web"]["results"]
        .as_array()
        .into_iter()
        .flatten()
        .take(max_results)
        .map(|r| Hit { title: text(&r["title"]), url: text(&r["url"]), snippet: text(&r["description"]) })
        .collect())
}

async fn duckduckgo(http: &reqwest::Client, query: &str, max_results: usize) -> Result<Vec<Hit>, String> {
    let url = endpoint("JARVIS_DDG_URL", "https://html.duckduckgo.com/html/");
    let request = http.post(url).timeout(TIMEOUT).header("User-Agent", UA).form(&[("q", query), ("b", "")]);
    let response = checked(request.send().await).await?;
    let status = response.status();
    let page = response.text().await.map_err(|e| describe(&e))?;
    if status == reqwest::StatusCode::ACCEPTED || is_bot_check(&page) {
        return Err("refused with a bot check (set TAVILY_API_KEY or BRAVE_API_KEY for a search that answers)".into());
    }
    Ok(parse_duckduckgo(&page, max_results))
}

/// DuckDuckGo's "Unfortunately, bots use DuckDuckGo too" page.
fn is_bot_check(page: &str) -> bool {
    page.contains("anomaly.js") || page.contains("bots use DuckDuckGo too")
}

/// The organic results of an `html.duckduckgo.com` page; ads skipped.
pub fn parse_duckduckgo(page: &str, max_results: usize) -> Vec<Hit> {
    let doc = Html::parse_document(page);
    let result = Selector::parse("div.result").expect("selector");
    let link = Selector::parse("a.result__a").expect("selector");
    let snippet = Selector::parse(".result__snippet").expect("selector");
    let words = |s: String| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut hits = Vec::new();
    for block in doc.select(&result) {
        if block.value().classes().any(|c| c == "result--ad") {
            continue;
        }
        let Some(a) = block.select(&link).next() else { continue };
        let Some(url) = a.value().attr("href").and_then(target) else { continue };
        let title = words(a.text().collect());
        let snippet = block.select(&snippet).next().map(|s| words(s.text().collect())).unwrap_or_default();
        hits.push(Hit { title, url, snippet });
        if hits.len() >= max_results {
            break;
        }
    }
    hits
}

/// Where a result link goes: DuckDuckGo's redirect (`//duckduckgo.com/l/?uddg=…`)
/// unwrapped; its ad links (`/y.js`) dropped.
fn target(href: &str) -> Option<String> {
    let base = reqwest::Url::parse("https://duckduckgo.com/").expect("base");
    let url = base.join(href).ok()?;
    if url.host_str().is_some_and(|h| h.ends_with("duckduckgo.com")) {
        if url.path() == "/y.js" {
            return None;
        }
        return url.query_pairs().find(|(k, _)| k == "uddg").map(|(_, v)| v.into_owned());
    }
    Some(url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_redirect_link_is_unwrapped() {
        assert_eq!(
            target("//duckduckgo.com/l/?uddg=https%3A%2F%2Fwww.rust%2Dlang.org%2F&rut=abc").as_deref(),
            Some("https://www.rust-lang.org/")
        );
        assert_eq!(target("https://example.com/a?b=1").as_deref(), Some("https://example.com/a?b=1"));
        assert_eq!(target("//duckduckgo.com/y.js?ad_domain=x"), None);
    }
}
