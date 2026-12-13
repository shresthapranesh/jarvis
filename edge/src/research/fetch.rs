//! A GET that reads only as much of the body as its kind is worth: a
//! sniffing head for a binary, up to a ceiling for text and PDFs — and what
//! kind it is: by the declared type, else the URL's extension, else the
//! first bytes.

use std::time::{Duration, Instant};

/// A page or text body past this is read up to it (the head of a huge file
/// is still text).
pub const TEXT_CAP: usize = 10 * 1024 * 1024;
/// A PDF past this is refused: a cut-off PDF has no cross-reference table
/// to parse.
pub const PDF_CAP: usize = 40 * 1024 * 1024;
/// A binary is never read past this head.
pub const SNIFF: usize = 1024;
/// The whole body download's wall clock, inside a `run` call's 60 s.
pub const DOWNLOAD_DEADLINE: Duration = Duration::from_secs(25);
/// A Chrome on a Mac: some sites answer anything else with a refusal.
pub const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 \
                      (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Html,
    Pdf,
    Text,
    Binary,
}

const HTML_TYPES: &[&str] = &["text/html", "application/xhtml+xml"];
const TEXT_TYPES: &[&str] = &[
    "application/json",
    "application/ld+json",
    "application/x-ndjson",
    "application/xml",
    "application/rss+xml",
    "application/atom+xml",
    "application/csv",
    "application/yaml",
    "application/x-yaml",
    "application/javascript",
];
/// Types that say nothing, so the URL and the first bytes decide.
const UNTYPED: &[&str] = &["", "application/octet-stream", "binary/octet-stream", "application/unknown"];
const HTML_EXTS: &[&str] = &["html", "htm", "xhtml"];
const TEXT_EXTS: &[&str] =
    &["txt", "csv", "tsv", "md", "markdown", "rst", "log", "json", "jsonl", "ndjson", "xml", "rss", "atom", "yaml", "yml"];

/// The media type alone, lowercased: `text/html; charset=…` → `text/html`.
pub fn media_type(content_type: &str) -> String {
    content_type.split(';').next().unwrap_or_default().trim().to_lowercase()
}

/// What a body is. Anything that still looks like markup is HTML.
pub fn kind(content_type: &str, url: &str, head: &[u8]) -> Kind {
    let ct = media_type(content_type);
    if ct == "application/pdf" || head.windows(5).any(|w| w == b"%PDF-") {
        return Kind::Pdf;
    }
    if HTML_TYPES.contains(&ct.as_str()) {
        return Kind::Html;
    }
    if ct.starts_with("text/") || TEXT_TYPES.contains(&ct.as_str()) || ct.ends_with("+json") || ct.ends_with("+xml") {
        return Kind::Text;
    }
    if !UNTYPED.contains(&ct.as_str()) {
        return Kind::Binary;
    }
    let path = reqwest::Url::parse(url).map(|u| u.path().to_string()).unwrap_or_default();
    let name = path.rsplit('/').next().unwrap_or_default();
    // `os.path.splitext`: a leading dot is no extension.
    let ext = name.trim_start_matches('.').rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default();
    if ext == "pdf" {
        return Kind::Pdf;
    }
    if HTML_EXTS.contains(&ext.as_str()) {
        return Kind::Html;
    }
    if TEXT_EXTS.contains(&ext.as_str()) {
        return Kind::Text;
    }
    if head.contains(&0) {
        return Kind::Binary;
    }
    let sample = String::from_utf8_lossy(head);
    // A multi-byte character cut at the end of the head is fine.
    if sample.matches('\u{FFFD}').count() > 2 {
        return Kind::Binary;
    }
    if sample.trim_start().starts_with('<') { Kind::Html } else { Kind::Text }
}

/// What `get` read.
pub struct Body {
    pub kind: Kind,
    pub content_type: String,
    pub data: Vec<u8>,
    /// The declared charset, if any.
    pub charset: Option<String>,
    /// `Content-Length` when declared, else what was read (None for a
    /// binary whose end wasn't reached).
    pub size: Option<u64>,
    /// The whole body was read.
    pub complete: bool,
}

impl Body {
    /// The text, by its declared charset, else UTF-8; undecodable bytes replaced.
    pub fn text(&self) -> String {
        let encoding = self
            .charset
            .as_deref()
            .and_then(|c| encoding_rs::Encoding::for_label(c.trim().trim_matches('"').as_bytes()))
            .unwrap_or(encoding_rs::UTF_8);
        encoding.decode_without_bom_handling(&self.data).0.into_owned()
    }
}

fn charset(content_type: &str) -> Option<String> {
    content_type.split(';').skip(1).find_map(|p| {
        let (k, v) = p.split_once('=')?;
        (k.trim().eq_ignore_ascii_case("charset")).then(|| v.trim().to_string())
    })
}

/// GET `url` (redirects followed), its status checked.
pub async fn get(http: &reqwest::Client, url: &str) -> Result<Body, String> {
    let mut response = http.get(url).send().await.map_err(|e| describe(&e))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!(
            "{} error '{}' for url '{}'",
            if status.is_client_error() { "Client" } else { "Server" },
            status,
            response.url()
        ));
    }
    let content_type =
        response.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
    let declared = response.content_length();
    let final_url = response.url().to_string();
    let deadline = Instant::now() + DOWNLOAD_DEADLINE;
    let mut data = Vec::new();
    let mut complete = false;
    // The head first: enough to tell a binary from a page.
    while data.len() < SNIFF {
        match next_chunk(&mut response, deadline).await? {
            Chunk::Data(chunk) => data.extend_from_slice(&chunk),
            Chunk::End => {
                complete = true;
                break;
            }
            Chunk::Late => break,
        }
    }
    let kind = kind(&content_type, &final_url, &data[..data.len().min(SNIFF)]);
    let charset = charset(&content_type);
    if kind == Kind::Binary {
        let size = declared.or(complete.then_some(data.len() as u64));
        return Ok(Body { kind, content_type, data: Vec::new(), charset, size, complete });
    }
    let cap = if kind == Kind::Pdf { PDF_CAP } else { TEXT_CAP };
    if kind == Kind::Pdf && declared.is_some_and(|n| n > cap as u64) {
        return Ok(Body { kind, content_type, data: Vec::new(), charset, size: declared, complete: false });
    }
    while !complete && data.len() < cap {
        match next_chunk(&mut response, deadline).await? {
            Chunk::Data(chunk) => data.extend_from_slice(&chunk),
            Chunk::End => complete = true,
            Chunk::Late => break,
        }
    }
    data.truncate(cap);
    let size = declared.unwrap_or(data.len() as u64);
    Ok(Body { kind, content_type, data, charset, size: Some(size), complete })
}

enum Chunk {
    Data(bytes::Bytes),
    End,
    /// The deadline came first: the body stays incomplete.
    Late,
}

async fn next_chunk(response: &mut reqwest::Response, deadline: Instant) -> Result<Chunk, String> {
    let left = deadline.saturating_duration_since(Instant::now());
    match tokio::time::timeout(left, response.chunk()).await {
        Ok(Ok(Some(chunk))) => Ok(Chunk::Data(chunk)),
        Ok(Ok(None)) => Ok(Chunk::End),
        Ok(Err(e)) => Err(describe(&e)),
        Err(_) => Ok(Chunk::Late),
    }
}

/// A transport error, with its cause — reqwest's own text is just "error
/// sending request".
pub fn describe(e: &reqwest::Error) -> String {
    let mut text = e.to_string();
    let mut source = std::error::Error::source(e);
    while let Some(cause) = source {
        let more = cause.to_string();
        if !text.contains(&more) {
            text = format!("{text}: {more}");
        }
        source = cause.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kind_is_the_type_then_the_extension_then_the_bytes() {
        assert_eq!(kind("text/html; charset=utf-8", "https://x.test/", b""), Kind::Html);
        assert_eq!(kind("application/pdf", "https://x.test/", b""), Kind::Pdf);
        assert_eq!(kind("application/octet-stream", "https://x.test/a.pdf", b""), Kind::Pdf);
        assert_eq!(kind("", "https://x.test/download?id=3", b"%PDF-1.4\n"), Kind::Pdf);
        assert_eq!(kind("application/rss+xml", "https://x.test/", b"<?xml"), Kind::Text);
        assert_eq!(kind("application/vnd.api+json", "https://x.test/", b"{"), Kind::Text);
        assert_eq!(kind("text/csv", "https://x.test/", b"a,b"), Kind::Text);
        assert_eq!(kind("image/png", "https://x.test/a.html", b"\x89PNG"), Kind::Binary);
        assert_eq!(kind("", "https://x.test/readme.md", b"# Title"), Kind::Text);
        assert_eq!(kind("", "https://x.test/page.HTM", b"hello"), Kind::Html);
        assert_eq!(kind("", "https://x.test/.htm", b"hello"), Kind::Text);
        assert_eq!(kind("", "https://x.test/blob", b"ab\x00cd"), Kind::Binary);
        assert_eq!(kind("", "https://x.test/blob", b"\xff\xfe\xfa\xfb"), Kind::Binary);
        assert_eq!(kind("", "https://x.test/blob", b"  <html>"), Kind::Html);
        assert_eq!(kind("", "https://x.test/blob", b"plain words"), Kind::Text);
    }

    #[test]
    fn the_declared_charset_decodes() {
        let body = |charset: Option<&str>, data: &[u8]| Body {
            kind: Kind::Text,
            content_type: String::new(),
            data: data.to_vec(),
            charset: charset.map(String::from),
            size: None,
            complete: true,
        };
        assert_eq!(body(Some("iso-8859-1"), b"caf\xe9").text(), "café");
        assert_eq!(body(None, "café".as_bytes()).text(), "café");
        assert_eq!(body(Some("no-such-charset"), b"ok").text(), "ok");
        assert_eq!(charset("text/html; Charset=\"UTF-8\"").as_deref(), Some("\"UTF-8\""));
    }
}
