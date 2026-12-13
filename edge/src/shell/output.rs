//! What a `run` command put out, as the model reads it: its text — stdout
//! and stderr as they came, capped with its head and tail kept — the PNG and
//! JPEG images it wrote under `$JARVIS_OUT` (`Output::seen`, for a model that
//! reads them), and how it ended.

use std::time::Duration;

use super::MAX_TIMEOUT;

/// The most characters of output a result carries; past it the middle goes.
pub const MAX_OUTPUT_CHARS: usize = 30_000;

/// The image types a result can carry to the model.
const SEEN_TYPES: [&str; 2] = ["image/png", "image/jpeg"];
/// The most images one result carries; any after are named, not kept.
pub const MAX_RESULT_IMAGES: usize = 4;
/// The largest image (decoded) a result carries.
pub const MAX_IMAGE_BYTES: usize = 1536 * 1024;
/// The longest side an image may have — Anthropic's and Bedrock's limit.
const MAX_IMAGE_SIDE: u32 = 8000;
/// The most new images a result names; the rest are counted.
pub const MAX_NAMED_IMAGES: usize = 12;

/// An image a command wrote, as its bytes.
pub struct Image {
    /// What the bytes are, read from them: `image/png` or `image/jpeg`.
    pub mime_type: String,
    pub data: Vec<u8>,
}

/// How many more images, and bytes of them, a result may carry.
#[derive(Clone, Copy, Debug)]
pub struct Room {
    pub images: usize,
    pub bytes: usize,
}

/// How a command ended.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Ended {
    /// Its exit code.
    Exited(i32),
    /// Killed by a signal it didn't get from us.
    Signalled(i32),
    /// Past its timeout: its process group killed.
    TimedOut,
}

/// What a command put out: text for any caller (`text`), or the text with
/// the images it wrote for one whose model reads them (`seen`).
pub struct Output {
    /// Its output, already cut to `MAX_OUTPUT_CHARS` (`Capture::text`).
    pub(super) text: String,
    /// The images it wrote under `$JARVIS_OUT`, by their path in the
    /// workspace, in the order written.
    pub(super) images: Vec<(String, Picture)>,
    /// New images past `MAX_NAMED_IMAGES`, counted not named.
    pub(super) more_images: usize,
    pub(super) ended: Ended,
    pub(super) timeout: Duration,
}

/// An image a command wrote: kept, or why it can't go to the model.
pub(super) enum Picture {
    Kept(Image),
    Unshown { mime_type: String, why: String },
}

impl Output {
    /// The result as text, each image a line naming it.
    pub fn text(&self) -> String {
        let lines: Vec<String> = self
            .images
            .iter()
            .map(|(name, picture)| match picture {
                Picture::Kept(image) => format!("[{name}: {} — not shown here]", image.mime_type),
                Picture::Unshown { mime_type, why } => format!("[{name}: {mime_type} — not shown: {why}]"),
            })
            .collect();
        self.closed(lines)
    }

    /// Whether the command wrote an image the model could be sent.
    pub fn has_images(&self) -> bool {
        self.images.iter().any(|(_, p)| matches!(p, Picture::Kept(_)))
    }

    /// The result as text naming each image, and the images that fit in
    /// `room`, in order; one that doesn't fit, or can't be sent at all, is
    /// a line saying why.
    pub fn seen(mut self, mut room: Room) -> (String, Vec<Image>) {
        let mut lines = vec![];
        let mut images = vec![];
        for (name, picture) in std::mem::take(&mut self.images) {
            match picture {
                Picture::Kept(image) if room.images > 0 && image.data.len() <= room.bytes => {
                    lines.push(format!("[{name}: {} — image {}, shown after this text]", image.mime_type, images.len() + 1));
                    room.images -= 1;
                    room.bytes -= image.data.len();
                    images.push(image);
                }
                Picture::Kept(image) => lines.push(format!(
                    "[{name}: {} — not shown: this conversation already carries as many images as the model is sent at once]",
                    image.mime_type
                )),
                Picture::Unshown { mime_type, why } => lines.push(format!("[{name}: {mime_type} — not shown: {why}]")),
            }
        }
        (self.closed(lines), images)
    }

    /// The text with the image lines, how it ended, and what to do about a
    /// timeout.
    fn closed(&self, mut lines: Vec<String>) -> String {
        if self.more_images > 0 {
            lines.push(format!("[and {} more new image(s) under $JARVIS_OUT, not shown]", self.more_images));
        }
        let mut out = self.text.trim().to_string();
        for line in lines {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&line);
        }
        let end = match self.ended {
            Ended::Exited(0) => None,
            Ended::Exited(code) => Some(format!("[exit code {code}]")),
            Ended::Signalled(signal) => Some(format!("[killed by signal {signal}]")),
            Ended::TimedOut => Some(format!(
                "[timed out after {}s — the command and everything it started were killed]",
                self.timeout.as_secs_f64() as i64
            )),
        };
        if let Some(end) = end {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&end);
        }
        if out.is_empty() {
            out = "(no output)".into();
        }
        if self.ended == Ended::TimedOut {
            out.push_str(&if self.timeout < MAX_TIMEOUT {
                format!(
                    "\n[Give longer work a larger `timeout` (at most {}s), or run it in the background with \
                     `jarvis jobs start \"<command>\"`.]",
                    MAX_TIMEOUT.as_secs()
                )
            } else {
                "\n[Run work this long in the background with `jarvis jobs start \"<command>\"`.]".to_string()
            });
        }
        out
    }
}

/// A command's output as it streams in, its memory bounded: the first and
/// last `KEEP` bytes, and how many characters went between them.
pub(super) struct Capture {
    head: Vec<u8>,
    tail: std::collections::VecDeque<u8>,
    /// Characters dropped from between head and tail.
    dropped: usize,
}

/// Bytes kept at each end — well over the characters a result keeps.
const KEEP: usize = 256 * 1024;

impl Capture {
    pub(super) fn new() -> Self {
        Capture { head: vec![], tail: Default::default(), dropped: 0 }
    }

    pub(super) fn push(&mut self, mut bytes: &[u8]) {
        if self.head.len() < KEEP {
            let n = (KEEP - self.head.len()).min(bytes.len());
            self.head.extend_from_slice(&bytes[..n]);
            bytes = &bytes[n..];
        }
        self.tail.extend(bytes);
        while self.tail.len() > KEEP {
            let over = self.tail.len() - KEEP;
            // A UTF-8 character starts on every byte that isn't a continuation.
            self.dropped += self.tail.drain(..over).filter(|b| b & 0xC0 != 0x80).count();
        }
    }

    /// The output as text, colours off, cut to `MAX_OUTPUT_CHARS` with its
    /// head and tail kept.
    pub(super) fn text(&self) -> String {
        let head = strip_ansi(&String::from_utf8_lossy(&self.head));
        let (front, back) = self.tail.as_slices();
        let tail = strip_ansi(&String::from_utf8_lossy(&[front, back].concat()));
        if self.dropped == 0 {
            return cut(&format!("{head}{tail}"), "", 0);
        }
        cut(&head, &tail, self.dropped)
    }
}

/// `head` + `dropped` characters + `tail`, cut to `MAX_OUTPUT_CHARS` with
/// the middle left out: the head says what ran, the tail holds a traceback
/// or the final result.
fn cut(head: &str, tail: &str, dropped: usize) -> String {
    let (head, tail) = (head.trim_start(), tail.trim_end());
    let (head_len, tail_len) = (head.chars().count(), tail.chars().count());
    let len = head_len + dropped + tail_len;
    if len <= MAX_OUTPUT_CHARS {
        return format!("{head}{tail}");
    }
    let marker = |n: usize| format!("\n\n... [{n} chars truncated from the middle] ...\n\n");
    // Room for the widest count the marker could name, so the whole fits.
    let room = MAX_OUTPUT_CHARS - marker(len).chars().count();
    let (keep_head, keep_tail) = (room / 2, room - room / 2);
    // What the head and tail strings hold of the whole.
    let whole: String;
    let (h, t) = if dropped == 0 {
        whole = format!("{head}{tail}");
        let at = |n: usize| whole.char_indices().nth(n).map_or(whole.len(), |(i, _)| i);
        (&whole[..at(keep_head)], &whole[at(len - keep_tail)..])
    } else {
        let at = |s: &str, n: usize| s.char_indices().nth(n).map_or(s.len(), |(i, _)| i);
        (&head[..at(head, keep_head.min(head_len))], &tail[at(tail, tail_len.saturating_sub(keep_tail))..])
    };
    let left = len - h.chars().count() - t.chars().count();
    format!("{h}{}{t}", marker(left))
}

/// A command's colours; the model reads plain text.
pub(super) fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find("\x1b[") {
        out.push_str(&rest[..at]);
        let after = &rest[at + 2..];
        let end = after.find(|c: char| !(c.is_ascii_digit() || c == ';'));
        match end {
            Some(e) if after[e..].starts_with('m') => rest = &after[e + 1..],
            _ => {
                out.push_str("\x1b[");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// The image in a file of `size` bytes: kept, or why it can't go to the
/// model. `kept` is how many the result has kept already; `read` reads the
/// file, called only when it may be kept.
pub(super) fn picture(
    size: u64,
    kept: usize,
    read: impl FnOnce() -> std::io::Result<Vec<u8>>,
    guessed: &str,
) -> Picture {
    let unshown = |why: String| Picture::Unshown { mime_type: guessed.to_string(), why };
    if kept >= MAX_RESULT_IMAGES {
        return unshown(format!("a result shows at most {MAX_RESULT_IMAGES} images"));
    }
    if size as usize > MAX_IMAGE_BYTES {
        return unshown(format!("too large ({}; the limit is {})", megabytes(size as usize), megabytes(MAX_IMAGE_BYTES)));
    }
    let unreadable = || unshown("not a PNG or JPEG image the model can read".into());
    let Ok(bytes) = read() else { return unreadable() };
    let (Some(kind), Some((w, h))) = (image_type(&bytes), dimensions(&bytes)) else { return unreadable() };
    if w == 0 || h == 0 {
        return unreadable();
    }
    if w.max(h) > MAX_IMAGE_SIDE {
        return unshown(format!("too large ({w}×{h} px; the limit is {MAX_IMAGE_SIDE} px a side)"));
    }
    debug_assert!(SEEN_TYPES.contains(&kind));
    Picture::Kept(Image { mime_type: kind.into(), data: bytes })
}

fn megabytes(bytes: usize) -> String {
    format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
}

/// What the bytes are — a provider refuses an image whose type is misnamed.
fn image_type(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else {
        None
    }
}

/// A PNG's or JPEG's width and height, from its header.
fn dimensions(data: &[u8]) -> Option<(u32, u32)> {
    let be16 = |i: usize| -> Option<u32> { Some(u16::from_be_bytes([*data.get(i)?, *data.get(i + 1)?]).into()) };
    let be32 = |i: usize| -> Option<u32> { Some(u32::from_be_bytes(data.get(i..i + 4)?.try_into().ok()?)) };
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        if data.get(12..16)? != b"IHDR" {
            return None;
        }
        return Some((be32(16)?, be32(20)?));
    }
    // JPEG: the segments after the start, to the first frame header.
    let mut i = 2;
    while i + 1 < data.len() {
        if data[i] != 0xFF {
            return None;
        }
        match data[i + 1] {
            0xFF => i += 1,
            0x01 | 0xD0..=0xD9 => i += 2,
            m @ 0xC0..=0xCF if !matches!(m, 0xC4 | 0xC8 | 0xCC) => return Some((be16(i + 7)?, be16(i + 5)?)),
            _ => i += 2 + be16(i + 2)? as usize,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;

    /// A 1×1 PNG.
    const DOT: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

    fn output(text: &str, images: Vec<(String, Picture)>, ended: Ended) -> Output {
        Output { text: text.into(), images, more_images: 0, ended, timeout: Duration::from_secs(60) }
    }

    fn dot(kept: usize) -> Picture {
        let png = STANDARD.decode(DOT).unwrap();
        picture(png.len() as u64, kept, || Ok(png), "image/png")
    }

    #[test]
    fn results_are_trimmed_and_say_how_they_ended() {
        assert_eq!(output("  \n", vec![], Ended::Exited(0)).text(), "(no output)");
        assert_eq!(output(" 2\n", vec![], Ended::Exited(0)).text(), "2");
        assert_eq!(output("", vec![], Ended::Exited(2)).text(), "[exit code 2]");
        assert_eq!(output("boom\n", vec![], Ended::Exited(1)).text(), "boom\n[exit code 1]");
        assert_eq!(output("", vec![], Ended::Signalled(9)).text(), "[killed by signal 9]");
        let timed = output("partial\n", vec![], Ended::TimedOut).text();
        assert!(timed.starts_with("partial\n[timed out after 60s — the command and everything it started were killed]"), "{timed}");
        assert!(timed.ends_with("(at most 600s), or run it in the background with `jarvis jobs start \"<command>\"`.]"), "{timed}");
        let mut longest = output("", vec![], Ended::TimedOut);
        longest.timeout = MAX_TIMEOUT;
        assert!(longest.text().ends_with("\n[Run work this long in the background with `jarvis jobs start \"<command>\"`.]"));
    }

    #[test]
    fn a_long_output_keeps_its_head_and_its_tail() {
        let long = format!("start{}Traceback: boom", "é".repeat(MAX_OUTPUT_CHARS + 7));
        let len = long.chars().count();
        let mut capture = Capture::new();
        capture.push(long.as_bytes());
        let cut = capture.text();
        assert!(cut.chars().count() <= MAX_OUTPUT_CHARS);
        assert!(cut.starts_with("startéé") && cut.ends_with("ééTraceback: boom"), "{cut}");
        let marker = cut.split("\n\n... [").nth(1).unwrap();
        let dropped: usize = marker.split(' ').next().unwrap().parse().unwrap();
        let said = format!("\n\n... [{dropped} chars truncated from the middle] ...\n\n").chars().count();
        assert_eq!(cut.chars().count() - said + dropped, len);
        // Exactly at the cap: whole.
        let exact = "é".repeat(MAX_OUTPUT_CHARS);
        let mut capture = Capture::new();
        capture.push(exact.as_bytes());
        assert_eq!(capture.text(), exact);
    }

    #[test]
    fn a_huge_output_is_held_by_its_ends_and_counted() {
        let mut capture = Capture::new();
        capture.push(b"first line\n");
        for _ in 0..2000 {
            capture.push(&[b'x'; 1000]);
        }
        capture.push("last é line".as_bytes());
        assert!(capture.head.len() + capture.tail.len() <= 2 * KEEP);
        let text = capture.text();
        assert!(text.starts_with("first line\nxx") && text.ends_with("xxlast é line"), "{}", &text[..40]);
        let marker = text.split("\n\n... [").nth(1).unwrap();
        let dropped: usize = marker.split(' ').next().unwrap().parse().unwrap();
        let said = format!("\n\n... [{dropped} chars truncated from the middle] ...\n\n").chars().count();
        assert_eq!(text.chars().count() - said + dropped, 11 + 2_000_000 + 11);
    }

    #[test]
    fn ansi_colours_come_off() {
        assert_eq!(strip_ansi("\x1b[0;31mNameError\x1b[0m: x\x1b[1;32m"), "NameError: x");
        assert_eq!(strip_ansi("a\x1b[2Jb\x1b["), "a\x1b[2Jb\x1b[");
    }

    #[test]
    fn images_are_read_from_their_bytes() {
        let png = STANDARD.decode(DOT).unwrap();
        assert_eq!((image_type(&png), dimensions(&png)), (Some("image/png"), Some((1, 1))));
        // A baseline JPEG's frame header: 640 wide, 480 high.
        let jpeg = [
            &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00][..],
            &[0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x01, 0xE0, 0x02, 0x80, 0x01, 0x01, 0x11, 0x00],
        ]
        .concat();
        assert_eq!((image_type(&jpeg), dimensions(&jpeg)), (Some("image/jpeg"), Some((640, 480))));
        assert_eq!(dimensions(b"GIF89a"), None);
        // A PNG named a JPEG goes as what it is.
        let Picture::Kept(image) = picture(png.len() as u64, 0, || Ok(png.clone()), "image/jpeg") else { panic!("kept") };
        assert_eq!(image.mime_type, "image/png");
        let Picture::Unshown { why, .. } = picture(5, 0, || Ok(b"hello".to_vec()), "image/png") else { panic!() };
        assert_eq!(why, "not a PNG or JPEG image the model can read");
    }

    #[test]
    fn a_result_keeps_a_few_images_of_a_size() {
        let Picture::Unshown { why, .. } = picture(1_700_000, 0, || unreachable!("not read"), "image/png") else { panic!() };
        assert_eq!(why, "too large (1.6 MB; the limit is 1.5 MB)");
        let Picture::Unshown { why, .. } = dot(MAX_RESULT_IMAGES) else { panic!() };
        assert_eq!(why, "a result shows at most 4 images");
    }

    #[test]
    fn images_are_named_in_the_text_or_said_as_before() {
        let images = || vec![("out/a.png".to_string(), dot(0)), ("out/b.png".to_string(), dot(1))];
        let out = output("drew it\n", images(), Ended::Exited(0));
        assert!(out.has_images());
        assert_eq!(out.text(), "drew it\n[out/a.png: image/png — not shown here]\n[out/b.png: image/png — not shown here]");

        let (text, seen) = output("drew it\n", images(), Ended::Exited(0)).seen(Room { images: 10, bytes: 1 << 20 });
        assert_eq!(
            text,
            "drew it\n[out/a.png: image/png — image 1, shown after this text]\n[out/b.png: image/png — image 2, shown after this text]"
        );
        assert_eq!(seen.len(), 2);

        // Room for one: the other is said.
        let (text, seen) = output("", images(), Ended::Exited(0)).seen(Room { images: 1, bytes: 1 << 20 });
        assert_eq!(seen.len(), 1);
        assert!(text.ends_with(
            "[out/b.png: image/png — not shown: this conversation already carries as many images as the model is sent at once]"
        ));
        let (_, seen) = output("", images(), Ended::Exited(0)).seen(Room { images: 10, bytes: 10 });
        assert!(seen.is_empty());

        let plain = output("1", vec![], Ended::Exited(0));
        assert!(!plain.has_images());
        assert_eq!(plain.seen(Room { images: 4, bytes: 1 << 20 }).0, "1");
    }
}
