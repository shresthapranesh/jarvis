//! The web, for the agent: `jarvis search` and `jarvis read` (`sdk/`), served
//! here through `webSearch` / `webRead` / `webReadMany` (`gql/research.rs`) —
//! one cache, one browser lock, and the browser rung's announcements and
//! challenge hand-offs on the caller's conversation. What
//! `tools/research.py` was; it is now a thin wrapper over the command.
//!
//! `read` goes by what came back (`fetch.rs`): an HTML page has its main
//! text extracted (`extract.rs`), escalating to the real browser
//! (`rung.rs`) when that comes back near-empty; a PDF is read page by page;
//! text, JSON, CSV and XML come back as they are; any other binary is one
//! line naming its type and size. None of those go to the browser — it
//! would only fetch the same bytes again. The full text is cached
//! (`cache.rs`), so `max_chars` / `offset` windows re-slice it with no
//! fetch. `read_many` reads up to six at once; pages that need the browser
//! take turns in it.

pub mod cache;
pub mod extract;
pub mod fetch;
pub mod rung;
pub mod search;

use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;

use crate::pyjson::repr_str;
use fetch::{Body, Kind};

/// Below this many extracted characters, assume the fetch was refused or
/// the page renders client-side, and go to the real browser.
const BROWSER_FALLBACK: usize = 400;
/// A failed rung's text, as kept in the message the agent reads.
const ERROR_CAP: usize = 160;
const READ_MANY: usize = 6;

pub struct Research {
    /// For pages: redirects followed, a browser's user agent, 20 s to connect
    /// and between reads (the whole body has `fetch::DOWNLOAD_DEADLINE`).
    http: reqwest::Client,
    pub cache: cache::Cache,
    /// One shared browser: a read takes its tab's lock (`AgentTab::lock`),
    /// which `jarvis browser` actions take too.
    browser: Arc<rung::Browser>,
}

/// A read's full text, or the message that says why there is none.
struct Read {
    text: String,
    /// Worth caching: the whole text, every rung that ran having worked.
    ok: bool,
    via_browser: bool,
}

impl Read {
    fn failed(text: String) -> Self {
        Read { text, ok: false, via_browser: false }
    }
}

impl Research {
    pub fn new(browser: rung::Browser) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .user_agent(fetch::UA)
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(20))
            .build()
            .expect("an HTTP client");
        Arc::new(Research { http, cache: Default::default(), browser: Arc::new(browser) })
    }

    /// The browser the reads use, for `browserAct`.
    pub fn browser(&self) -> &Arc<rung::Browser> {
        &self.browser
    }

    pub async fn search(&self, query: &str, max_results: usize) -> Result<Vec<search::Hit>, String> {
        search::search(&self.http, query, max_results).await
    }

    /// `max_chars` of `url`'s text from `offset`, or the message that says
    /// why there is none. Never fails: a failure is the text the agent reads.
    pub async fn read(&self, url: &str, max_chars: i64, offset: i64, browser: bool, fresh: bool, conversation: Option<&str>) -> String {
        if !fresh && let Some(hit) = self.cache.get(url, browser) {
            return window(&hit, max_chars, offset);
        }
        let got = self.read_full(url, browser, conversation).await;
        if !got.ok {
            return got.text;
        }
        self.cache.put(url, &got.text, got.via_browser);
        window(&got.text, max_chars, offset)
    }

    /// `read` for each URL (repeats dropped), up to six at a time, in the
    /// order given.
    pub async fn read_many(
        &self,
        urls: &[String],
        max_chars: i64,
        offset: i64,
        browser: bool,
        fresh: bool,
        conversation: Option<&str>,
    ) -> Vec<(String, String)> {
        let mut order: Vec<String> = Vec::new();
        for url in urls {
            if !order.contains(url) {
                order.push(url.clone());
            }
        }
        futures_util::stream::iter(order)
            .map(|url| async move {
                let text = self.read(&url, max_chars, offset, browser, fresh, conversation).await;
                (url, text)
            })
            .buffered(READ_MANY)
            .collect()
            .await
    }

    /// The whole text of `url`, climbing the rungs an HTML page needs.
    async fn read_full(&self, url: &str, browser: bool, conversation: Option<&str>) -> Read {
        let mut text = String::new();
        let mut errors = Vec::new();
        if !browser {
            match fetch::get(&self.http, url).await {
                // Fall through to the browser.
                Err(e) => errors.push(rung_error("http", &e)),
                Ok(body) if body.kind != Kind::Html => return self.not_html(url, body).await,
                Ok(body) => text = extract::html(body.text(), url).await,
            }
        }
        let mut via_browser = false;
        if text.chars().count() < BROWSER_FALLBACK {
            // An explicit `browser` reports its own failure, since the caller
            // asked for it; an escalation stays quiet and keeps what the
            // plain fetch managed.
            let rendered = {
                let _turn = self.browser.tab.lock.lock().await;
                match self.browser.html(url, conversation).await {
                    Ok(html) => Ok(extract::html(html, url).await),
                    Err(e) => Err(e),
                }
            };
            let rendered = match rendered {
                Ok(t) => t,
                Err(e) if browser && text.is_empty() => {
                    return Read::failed(format!("Failed to read {} in the browser: {e}", repr_str(url)));
                }
                Err(e) => {
                    tracing::info!("read({url}): browser rung unavailable: {e}");
                    errors.push(rung_error("browser", &e));
                    String::new()
                }
            };
            if rendered.chars().count() > text.chars().count() {
                text = rendered;
                via_browser = true;
            }
        }
        if text.is_empty() {
            let detail = if errors.is_empty() { String::new() } else { format!(" ({})", errors.join("; ")) };
            // The next move, taught where it is needed — the "Live browser"
            // prompt segment is absent when none runs, so this is the only
            // mention then, and both suggestions start one.
            let hint = if browser {
                ""
            } else {
                " If the site blocks automation, retry with `jarvis read <url> --browser` (read(url, browser=True) in \
                 Python) to go through a real logged-in browser, or drive the page yourself: `jarvis browser goto <url>`, \
                 then `jarvis browser snapshot` (`jarvis help browser`)."
            };
            return Read::failed(format!("No readable text extracted from {}.{detail}{hint}", repr_str(url)));
        }
        // A rung that failed on the way may have cost text: don't keep it.
        Read { ok: errors.is_empty(), text, via_browser }
    }

    /// A PDF, text or binary body.
    async fn not_html(&self, url: &str, body: Body) -> Read {
        let ct = match fetch::media_type(&body.content_type) {
            t if t.is_empty() => "no declared type".to_string(),
            _ => body.content_type.split(';').next().unwrap_or_default().trim().to_string(),
        };
        let shown = repr_str(url);
        match body.kind {
            Kind::Binary => Read::failed(format!(
                "Not a text page: {shown} is {ct}, {}. read returns text only — download it with `curl -L -o <file> <url>`.",
                size(body.size)
            )),
            Kind::Pdf => self.pdf(url, body).await,
            _ => {
                let mut text = body.text();
                if text.trim().is_empty() {
                    return Read::failed(format!("{shown} returned an empty {ct} body."));
                }
                if !body.complete && body.data.len() >= fetch::TEXT_CAP {
                    text.push_str(&format!(
                        "\n... [download stopped at {}; the file is larger]",
                        size(Some(fetch::TEXT_CAP as u64))
                    ));
                }
                Read { text, ok: true, via_browser: false }
            }
        }
    }

    async fn pdf(&self, url: &str, body: Body) -> Read {
        let shown = repr_str(url);
        if !body.complete {
            let why = if body.size.is_some_and(|n| n >= fetch::PDF_CAP as u64) || body.data.len() >= fetch::PDF_CAP {
                format!("is {}, over read's {} limit", size(body.size), size(Some(fetch::PDF_CAP as u64)))
            } else {
                format!("did not finish downloading in {} s", fetch::DOWNLOAD_DEADLINE.as_secs())
            };
            return Read::failed(format!(
                "The PDF at {shown} {why}. Download it to a file (`curl -L -o file.pdf <url>`) and extract the pages you need."
            ));
        }
        let pdf = match extract::pdf(body.data, extract::PDF_DEADLINE).await {
            Ok(p) => p,
            Err(e) => return Read::failed(format!("Could not extract text from the PDF at {shown}: {}", rung_error("pdf", &e))),
        };
        let total = pdf.total;
        let found = pdf.pages.iter().any(|p| !p.is_empty());
        let mut parts: Vec<String> =
            pdf.pages.iter().enumerate().map(|(i, text)| format!("[page {} of {total}]\n{text}", i + 1)).collect();
        if pdf.pages.len() < total {
            parts.push(format!(
                "[stopped after page {} of {total}: extraction ran past {} s — for the rest, download the file and extract it yourself]",
                pdf.pages.len(),
                extract::PDF_DEADLINE.as_secs()
            ));
        }
        if !found {
            if pdf.pages.len() < total {
                return Read::failed(format!(
                    "Could not extract text from the PDF at {shown}: no text in its first {} of {total} page(s) before the {} s limit.",
                    pdf.pages.len(),
                    extract::PDF_DEADLINE.as_secs()
                ));
            }
            return Read::failed(format!(
                "The PDF at {shown} has {total} page(s) but no extractable text — probably scanned images, which need OCR."
            ));
        }
        Read { text: parts.join("\n\n"), ok: true, via_browser: false }
    }
}

/// One line per failed rung, capped: these land in the agent's context.
fn rung_error(rung: &str, error: &str) -> String {
    let text = error.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut = crate::pystr::prefix(&text, ERROR_CAP);
    format!("{rung}: {cut}{}", if cut.len() < text.len() { "…" } else { "" })
}

/// A byte count for people: `512 bytes`, `6.2 MB`.
fn size(n: Option<u64>) -> String {
    let Some(n) = n else { return "size unknown".into() };
    if n < 1024 {
        return format!("{n} bytes");
    }
    let mut x = n as f64 / 1024.0;
    for unit in ["KB", "MB"] {
        if x < 1024.0 {
            return format!("{x:.1} {unit}");
        }
        x /= 1024.0;
    }
    format!("{x:.1} GB")
}

/// `max_chars` of `text` from `offset`, saying where it sits and how to get
/// the rest.
pub fn window(text: &str, max_chars: i64, offset: i64) -> String {
    let total = text.chars().count();
    let offset = offset.max(0) as usize;
    if offset > 0 && offset >= total {
        return format!("[offset {offset} is past the end — the text is {total} chars]");
    }
    let end = offset.saturating_add(max_chars.max(0) as usize);
    let part: String = text.chars().skip(offset).take(end - offset).collect();
    let mut out = if offset > 0 { format!("[chars {offset}–{} of {total}]\n{part}", end.min(total)) } else { part };
    if end < total {
        out.push_str(&format!(
            "\n... [truncated {} chars — offset={end} (`--offset {end}`) for the next part, or a larger max_chars; no re-fetch]",
            total - end
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_says_where_it_sits() {
        let text = "0123456789".repeat(3);
        let first = window(&text, 10, 0);
        assert!(first.starts_with("0123456789\n... [truncated 20 chars — offset=10 (`--offset 10`)"), "{first}");
        let second = window(&text, 10, 10);
        assert!(second.starts_with("[chars 10–20 of 30]\n0123456789\n") && second.contains("offset=20"), "{second}");
        assert!(!window(&text, 10, 20).contains("truncated"));
        assert_eq!(window(&text, 12_000, 30), "[offset 30 is past the end — the text is 30 chars]");
        assert_eq!(window(&text, 100, 0), text);
        assert_eq!(window(&text, -5, -3), "\n... [truncated 30 chars — offset=0 (`--offset 0`) for the next part, or a larger max_chars; no re-fetch]");
        assert_eq!(window("héllo wörld", 3, 1), "[chars 1–4 of 11]\néll\n... [truncated 7 chars — offset=4 (`--offset 4`) for the next part, or a larger max_chars; no re-fetch]");
    }

    #[test]
    fn sizes_and_rung_errors_read_as_python_wrote_them() {
        assert_eq!(size(Some(65_536 * 100)), "6.2 MB");
        assert_eq!(size(Some(512)), "512 bytes");
        assert_eq!(size(Some(40 * 1024 * 1024)), "40.0 MB");
        assert_eq!(size(None), "size unknown");
        let long = rung_error("http", &"x".repeat(4000));
        assert!(long.ends_with('…') && long.chars().count() == "http: ".len() + ERROR_CAP + 1);
        assert_eq!(rung_error("browser", "line one\n  line two"), "browser: line one line two");
    }
}
