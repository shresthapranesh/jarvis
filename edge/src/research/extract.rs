//! Text out of a fetched page or PDF — in a child process of this binary
//! (`jarvis-edge extract html|pdf`, the body on stdin). The parsers read
//! untrusted bytes from anywhere: in the server, a panic (the release build
//! aborts on one) or a runaway parse would take every conversation down with
//! it, and a big PDF's peak memory (hundreds of MB for some) would stay with
//! the server after. A child dies alone, is killed at its deadline, and
//! hands its memory back when it exits.
//!
//! - **HTML** (`html_text`): the main content, as Python's trafilatura gave
//!   `read()` it (`favor_recall`, tables kept, comments dropped, its
//!   readability/justext fallbacks on) — through `trafilatura`, a Rust port
//!   of go-trafilatura. Its plain-text output loses paragraph breaks (and
//!   some inline-code paragraphs), so its extracted HTML is walked into text
//!   here instead (`render`): a line per block, `- ` list items, `| a | b |`
//!   table rows — trafilatura's own text layout. Chosen against a corpus of
//!   ~50 real pages diffed with Python's output (`PYTHON_EXIT.md`, phase 3).
//! - **PDF** (`pdf_pages`): page by page with `pdf-extract` (lopdf), an
//!   encrypted one tried with the empty password as pypdf's was. Pages are
//!   written as they come, so the parent can stop at its deadline and still
//!   say how far it got.

use std::io::{Read, Write};
use std::time::Duration;

use scraper::{ElementRef, Html, Node};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

/// The wall clock a page's extraction gets.
pub const HTML_DEADLINE: Duration = Duration::from_secs(30);
/// A PDF's: inside one `run` call's 60 s, after the download's 25.
pub const PDF_DEADLINE: Duration = Duration::from_secs(20);

// ── The child ───────────────────────────────────────────────────────────────

/// `jarvis-edge extract html [--url URL]` / `jarvis-edge extract pdf`; never returns.
pub fn child(args: &[String]) -> ! {
    let mut input = Vec::new();
    if let Err(e) = std::io::stdin().lock().read_to_end(&mut input) {
        eprintln!("stdin: {e}");
        std::process::exit(1);
    }
    let mut out = std::io::stdout().lock();
    match args.first().map(String::as_str) {
        Some("html") => {
            let url = args.iter().position(|a| a == "--url").and_then(|i| args.get(i + 1));
            let text = html_text(&String::from_utf8_lossy(&input), url.map(String::as_str));
            let _ = out.write_all(text.as_bytes());
        }
        Some("pdf") => {
            let done = pdf_pages(&input, |line| {
                let _ = writeln!(out, "{line}");
                let _ = out.flush();
            });
            if let Err(e) = done {
                eprintln!("{e}");
                std::process::exit(1);
            }
        }
        _ => {
            eprintln!("usage: jarvis-edge extract html [--url URL] | pdf  (the body on stdin)");
            std::process::exit(2);
        }
    }
    std::process::exit(0)
}

/// A page's main text, or "" when there is none.
pub fn html_text(html: &str, url: Option<&str>) -> String {
    let mut options = trafilatura::Options::default()
        .with_fallback(true)
        .with_focus(trafilatura::ExtractionFocus::FavorRecall)
        .with_exclude_comments(true)
        .with_exclude_tables(false);
    if let Some(url) = url.and_then(|u| reqwest::Url::parse(u).ok()) {
        options = options.with_url(url);
    }
    match trafilatura::extract(html, &options) {
        Ok(result) => render(&result.content_html),
        Err(_) => String::new(),
    }
}

/// A PDF's pages as JSON lines: `{"pages": n}`, then `{"text": …}` for each.
pub fn pdf_pages(data: &[u8], mut emit: impl FnMut(Value)) -> Result<(), String> {
    let mut doc = pdf_extract::Document::load_mem(data).map_err(|e| e.to_string())?;
    if doc.is_encrypted() {
        // Most "encrypted" PDFs only restrict printing.
        doc.decrypt("").map_err(|e| format!("encrypted: {e}"))?;
    }
    let pages: Vec<u32> = doc.get_pages().keys().copied().collect();
    emit(json!({"pages": pages.len()}));
    for page in pages {
        let mut text = String::new();
        {
            let mut output = pdf_extract::PlainTextOutput::new(&mut text);
            // A page that can't be read is a page with no text, not a failed PDF.
            let _ = pdf_extract::output_doc_page(&doc, &mut output, page);
        }
        emit(json!({"text": text.trim()}));
    }
    Ok(())
}

// ── Extracted HTML → text ───────────────────────────────────────────────────

const BLOCKS: &[&str] = &[
    "p", "div", "h1", "h2", "h3", "h4", "h5", "h6", "ul", "ol", "dl", "dt", "dd", "blockquote", "table", "thead",
    "tbody", "tfoot", "section", "article", "figure", "figcaption", "details", "summary", "main", "header", "footer",
    "aside", "nav", "form", "fieldset", "address", "hr", "caption",
];

/// trafilatura's extracted HTML as text: a line per block.
pub fn render(html: &str) -> String {
    let doc = Html::parse_fragment(html);
    let mut text = Text::default();
    text.walk(doc.root_element());
    text.flush();
    text.lines.join("\n")
}

#[derive(Default)]
struct Text {
    lines: Vec<String>,
    line: String,
    pre: usize,
}

fn words(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl Text {
    fn flush(&mut self) {
        let line = if self.pre > 0 { self.line.trim_start_matches('\n').trim_end().to_string() } else { words(&self.line) };
        if !line.trim().is_empty() {
            self.lines.push(line);
        }
        self.line.clear();
    }

    fn walk(&mut self, element: ElementRef) {
        for child in element.children() {
            match child.value() {
                Node::Text(t) => self.line.push_str(t),
                Node::Element(e) => {
                    let Some(el) = ElementRef::wrap(child) else { continue };
                    match e.name() {
                        "script" | "style" | "noscript" | "template" => {}
                        "br" if self.pre > 0 => self.line.push('\n'),
                        "br" => self.flush(),
                        "tr" => {
                            self.flush();
                            let cells: Vec<String> = el
                                .children()
                                .filter_map(ElementRef::wrap)
                                .filter(|c| matches!(c.value().name(), "td" | "th"))
                                .map(|c| words(&c.text().collect::<String>()))
                                .collect();
                            if !cells.is_empty() {
                                self.lines.push(format!("| {} |", cells.join(" | ")));
                            }
                        }
                        "li" => {
                            self.flush();
                            self.line.push_str("- ");
                            self.walk(el);
                            self.flush();
                        }
                        "pre" => {
                            self.flush();
                            self.pre += 1;
                            self.walk(el);
                            self.flush();
                            self.pre -= 1;
                        }
                        name if BLOCKS.contains(&name) => {
                            self.flush();
                            self.walk(el);
                            self.flush();
                        }
                        _ => self.walk(el),
                    }
                }
                _ => {}
            }
        }
    }
}

// ── The parent ──────────────────────────────────────────────────────────────

fn spawn(args: &[&str]) -> Result<tokio::process::Child, String> {
    let exe = std::env::current_exe().map_err(|e| format!("can't find this program: {e}"))?;
    tokio::process::Command::new(exe)
        .arg("extract")
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("can't start the extractor: {e}"))
}

fn feed(child: &mut tokio::process::Child, input: Vec<u8>) {
    if let Some(mut stdin) = child.stdin.take() {
        tokio::spawn(async move {
            let _ = stdin.write_all(&input).await;
        });
    }
}

async fn stderr_of(child: &mut tokio::process::Child) -> String {
    let mut err = String::new();
    if let Some(mut stderr) = child.stderr.take() {
        let _ = stderr.read_to_string(&mut err).await;
    }
    err.trim().to_string()
}

/// A page's main text, extracted in a child; "" when there's none — or
/// when the extractor failed, which the read reports as nothing extracted.
pub async fn html(html: String, url: &str) -> String {
    let run = async {
        let mut child = spawn(&["html", "--url", url])?;
        feed(&mut child, html.into_bytes());
        let mut text = String::new();
        if let Some(mut stdout) = child.stdout.take() {
            stdout.read_to_string(&mut text).await.map_err(|e| e.to_string())?;
        }
        let status = child.wait().await.map_err(|e| e.to_string())?;
        if status.success() { Ok(text) } else { Err(format!("{status}: {}", stderr_of(&mut child).await)) }
    };
    match tokio::time::timeout(HTML_DEADLINE, run).await {
        Ok(Ok(text)) => text,
        Ok(Err(e)) => {
            tracing::warn!("read: extracting {url} failed: {e}");
            String::new()
        }
        Err(_) => {
            tracing::warn!("read: extracting {url} ran past {}s", HTML_DEADLINE.as_secs());
            String::new()
        }
    }
}

/// A PDF's pages, as far as the deadline let it get.
pub struct Pdf {
    pub pages: Vec<String>,
    pub total: usize,
}

/// A PDF's text, page by page, extracted in a child killed at `deadline`.
pub async fn pdf(data: Vec<u8>, deadline: Duration) -> Result<Pdf, String> {
    let mut child = spawn(&["pdf"])?;
    feed(&mut child, data);
    let stdout = child.stdout.take().ok_or("the extractor has no output")?;
    let mut lines = tokio::io::BufReader::new(stdout).lines();
    let mut got = Pdf { pages: Vec::new(), total: 0 };
    let read = async {
        while let Some(line) = lines.next_line().await.map_err(|e| e.to_string())? {
            // Anything else a library printed isn't ours.
            let Ok(value) = serde_json::from_str::<Value>(&line) else { continue };
            if let Some(n) = value["pages"].as_u64() {
                got.total = n as usize;
            } else if value.get("text").is_some() {
                got.pages.push(value["text"].as_str().unwrap_or_default().to_string());
            }
        }
        Ok::<_, String>(())
    };
    match tokio::time::timeout(deadline, read).await {
        // Out of time: what it got so far.
        Err(_) => {
            let _ = child.kill().await;
            Ok(got)
        }
        Ok(Err(e)) => Err(e),
        Ok(Ok(())) => {
            let status = child.wait().await.map_err(|e| e.to_string())?;
            if status.success() {
                Ok(got)
            } else {
                let err = stderr_of(&mut child).await;
                Err(if err.is_empty() { format!("the extractor {status}") } else { err })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracted_html_becomes_a_line_per_block() {
        let html = "<h1>Title</h1><p>One <b>bold</b>\n word.</p><ul><li>a</li><li>b <i>c</i></li></ul>\
                    <table><tr><th>k</th><th>v</th></tr><tr><td>x</td><td>1</td></tr></table>\
                    <pre>let x = 1;\n  y</pre><p>line<br>break</p>";
        assert_eq!(render(html), "Title\nOne bold word.\n- a\n- b c\n| k | v |\n| x | 1 |\nlet x = 1;\n  y\nline\nbreak");
    }

    #[test]
    fn an_article_keeps_its_text_and_drops_the_chrome() {
        let body: String = (0..8)
            .map(|i| format!("<p>Paragraph {i}: the moon's pull raises a bulge of water on the near side of the earth, and inertia raises another on the far side, so most coasts see two tides a day.</p>"))
            .collect();
        let page = format!(
            "<html><head><title>Tides</title></head><body><nav>Home | About</nav><article><h1>How tides work</h1>{body}</article><footer>Copyright</footer></body></html>"
        );
        let text = html_text(&page, Some("https://example.test/tides"));
        assert!(text.contains("How tides work") && text.contains("Paragraph 7"), "{text}");
        assert!(!text.contains("Home | About") && !text.contains("<p>"), "{text}");
        assert_eq!(text.lines().filter(|l| l.starts_with("Paragraph")).count(), 8);
    }
}
