//! Strips the CLIXML envelope PowerShell writes to a redirected stderr.
//!
//! `pwsh -EncodedCommand` (the only way this crate starts a shell) cannot render its
//! non-success streams to a console, so it serialises them instead: a `#< CLIXML` line
//! followed by one `<Objs>` document per write. The bytes then reach the client as command
//! output and the terminal renders raw XML (`<Obj S="progress">…`) instead of text.
//!
//! The filter keeps what a user needs and drops the rest:
//!
//! - `progress` records are noise and are dropped (the shell also starts with
//!   `$ProgressPreference = 'SilentlyContinue'`, so these rarely appear at all);
//! - `information` records duplicate what `Write-Host`/`Write-Information` already put on
//!   stdout, so they are dropped too;
//! - everything else (`<S S="Error">`, `<S S="warning">`, …) is rendered back to plain text,
//!   with the CLIXML `_xHHHH_` escapes decoded and the ANSI colours removed.
//!
//! The filter is byte-oriented and stateful because the marker and the document can be split
//! across arbitrary `read()` boundaries.

/// Written by PowerShell right before each serialised document.
const MARKER: &[u8] = b"#< CLIXML";
/// Start of a serialised document (after the marker's line break).
const DOC_HEAD: &[u8] = b"<Objs";
/// End of a serialised document.
const DOC_TAIL: &[u8] = b"</Objs>";
/// A `progress` document carries a few KB; anything this large is not a document we can trust,
/// and buffering it without bound would let a malformed stream grow forever.
const MAX_DOCUMENT_BYTES: usize = 4 << 20;

/// Stands in for the document when the marker arrived but its bytes never did: the shell
/// exited before flushing its error stream, so a bare `#< CLIXML` would be all a reader gets.
const MISSING_DOCUMENT: &str = "[pwsh exited before flushing its error output]";

/// Filters a stderr byte stream for CLIXML documents.
pub(crate) struct ClixmlFilter {
    state: State,
}

enum State {
    /// Passing bytes through. `matched` counts the bytes of [`MARKER`] already consumed at the
    /// start of a line; those bytes are held back until the marker is confirmed or refuted.
    Pass { matched: usize, line_start: bool },
    /// Inside a document: the marker was consumed, everything after it belongs to the document
    /// until [`DOC_TAIL`] (or a malformed document ends).
    Document(Document),
}

struct Document {
    bytes: Vec<u8>,
    phase: Phase,
}

enum Phase {
    /// Still deciding whether the bytes after the marker really start a `<Objs>` document.
    Head,
    /// Accumulating the document body.
    Body,
    /// Document consumed; swallow the trailing line break so no blank line leaks out.
    Eol,
}

impl ClixmlFilter {
    pub(crate) fn new() -> Self {
        Self {
            state: State::Pass {
                matched: 0,
                line_start: true,
            },
        }
    }

    /// Feeds a chunk and returns the bytes that may be forwarded.
    pub(crate) fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(chunk.len());
        for &byte in chunk {
            self.feed(byte, &mut out);
        }
        out
    }

    /// Flushes whatever is still held back (a partial marker is not CLIXML and must not be lost).
    pub(crate) fn finish(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        match std::mem::replace(
            &mut self.state,
            State::Pass {
                matched: 0,
                line_start: true,
            },
        ) {
            State::Pass { matched, .. } => out.extend_from_slice(&MARKER[..matched]),
            State::Document(document) => match document.phase {
                // The marker arrived but no document bytes followed: nothing to render, so
                // name the loss instead of leaving the marker to speak for itself.
                Phase::Head => out.extend_from_slice(MISSING_DOCUMENT.as_bytes()),
                // A document that never ended is still rendered: dropping it would lose the
                // error text it may already hold.
                Phase::Body => out.extend_from_slice(render_document(&document.bytes).as_bytes()),
                // A finished document was already rendered; only its line break was pending.
                Phase::Eol => {}
            },
        }
        out
    }

    fn feed(&mut self, byte: u8, out: &mut Vec<u8>) {
        loop {
            match &mut self.state {
                State::Pass {
                    matched,
                    line_start,
                } => {
                    let consumed = *matched;
                    if consumed == 0 {
                        if *line_start && byte == MARKER[0] {
                            *matched = 1;
                        } else {
                            *line_start = byte == b'\n';
                            out.push(byte);
                        }
                        return;
                    }
                    if byte == MARKER[consumed] {
                        *matched = consumed + 1;
                        if *matched == MARKER.len() {
                            self.state = State::Document(Document {
                                bytes: Vec::new(),
                                phase: Phase::Head,
                            });
                        }
                        return;
                    }
                    // Not the marker after all: it was ordinary text (a comment, a heading).
                    out.extend_from_slice(&MARKER[..consumed]);
                    *matched = 0;
                    *line_start = false;
                    continue;
                }
                State::Document(document) => match document.phase {
                    Phase::Head => {
                        document.bytes.push(byte);
                        match head_state(&document.bytes) {
                            HeadState::Document => document.phase = Phase::Body,
                            HeadState::Pending => return,
                            HeadState::NotDocument => {
                                // `#< CLIXML` was literal output, not an envelope.
                                out.extend_from_slice(MARKER);
                                out.extend_from_slice(&document.bytes);
                                self.state = State::Pass {
                                    matched: 0,
                                    line_start: false,
                                };
                                return;
                            }
                        }
                    }
                    Phase::Body => {
                        document.bytes.push(byte);
                        if document.bytes.ends_with(DOC_TAIL) {
                            out.extend_from_slice(render_document(&document.bytes).as_bytes());
                            document.bytes = Vec::new();
                            document.phase = Phase::Eol;
                        } else if document.bytes.len() > MAX_DOCUMENT_BYTES {
                            document.bytes = Vec::new();
                            document.phase = Phase::Eol;
                        }
                        return;
                    }
                    Phase::Eol => {
                        if byte == b'\r' || byte == b'\n' {
                            return;
                        }
                        self.state = State::Pass {
                            matched: 0,
                            line_start: false,
                        };
                        // Re-examine the byte as ordinary output.
                        continue;
                    }
                },
            }
        }
    }
}

enum HeadState {
    /// Not enough bytes to tell.
    Pending,
    Document,
    NotDocument,
}

/// Classifies the bytes between the marker and the first document byte.
fn head_state(bytes: &[u8]) -> HeadState {
    let start = bytes
        .iter()
        .position(|&byte| byte != b'\r' && byte != b'\n' && byte != b' ')
        .unwrap_or(bytes.len());
    let candidate = &bytes[start..];
    let compared = candidate.len().min(DOC_HEAD.len());
    if candidate[..compared] != DOC_HEAD[..compared] {
        return HeadState::NotDocument;
    }
    if candidate.len() >= DOC_HEAD.len() {
        HeadState::Document
    } else {
        HeadState::Pending
    }
}

/// Turns one `<Objs>` document into the text its records stand for.
fn render_document(document: &[u8]) -> String {
    let text = String::from_utf8_lossy(document);
    let mut rendered = String::new();
    let mut rest = text.as_ref();
    while let Some(start) = rest.find("<S S=\"") {
        let after_tag = &rest[start + 6..];
        let Some(quote) = after_tag.find('"') else {
            break;
        };
        let Some(close) = after_tag[quote..].find('>') else {
            break;
        };
        let body = &after_tag[quote + close + 1..];
        let Some(end) = body.find("</S>") else {
            break;
        };
        rendered.push_str(&strip_ansi(&unescape(&body[..end])));
        rest = &body[end + 4..];
    }
    rendered
}

/// Decodes the `_xHHHH_` escapes CLIXML uses for characters XML cannot carry verbatim.
fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find("_x") {
        out.push_str(&rest[..index]);
        rest = &rest[index..];
        match decode_escape(rest) {
            Some((decoded, used)) => {
                out.push(decoded);
                rest = &rest[used..];
            }
            None => {
                out.push_str("_x");
                rest = &rest[2..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Decodes one `_xHHHH_` escape at the start of `text`.
fn decode_escape(text: &str) -> Option<(char, usize)> {
    let bytes = text.as_bytes();
    if bytes.len() < 7 || bytes[0] != b'_' || bytes[1] != b'x' || bytes[6] != b'_' {
        return None;
    }
    let hex = text.get(2..6)?;
    if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let value = u32::from_str_radix(hex, 16).ok()?;
    char::from_u32(value).map(|decoded| (decoded, 7))
}

/// Removes ANSI escape sequences from a record's text.
///
/// The records carry the colours PowerShell would have rendered
/// (`_x001B_[31;1mWrite-Error: …`); a plain-text client would show them as junk.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            out.push(ch);
            continue;
        }
        if chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&next) {
                    break;
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOCUMENT: &[&str] = &[
        "#< CLIXML\r\n",
        "<Objs Version=\"1.1.0.1\" xmlns=\"http://schemas.microsoft.com/powershell/2004/04\">",
        "<Obj S=\"progress\" RefId=\"0\"><TN RefId=\"0\"><T>System.Object</T></TN>",
        "<MS><I64 N=\"SourceId\">0</I64><PR N=\"Record\"><AV>Web 请求状态</AV><PI>-1</PI>",
        "<PC>40</PC><T>Processing</T></PR></MS></Obj>",
        "<Obj S=\"information\" RefId=\"1\"><ToString>host-h</ToString></Obj>",
        "<S S=\"warning\">warn-w</S>",
        "<S S=\"Error\">_x001B_[31;1mWrite-Error: _x001B_[31;1merr-e_x001B_[0m_x000D__x000A_</S>",
        "</Objs>\r\n",
    ];

    fn run(chunks: &[&[u8]]) -> String {
        let mut filter = ClixmlFilter::new();
        let mut out = Vec::new();
        for chunk in chunks {
            out.extend(filter.push(chunk));
        }
        out.extend(filter.finish());
        String::from_utf8_lossy(&out).into_owned()
    }

    fn whole_document() -> Vec<u8> {
        DOCUMENT.concat().into_bytes()
    }

    /// The progress record vanishes, the warning and the error survive as plain text.
    #[test]
    fn a_document_keeps_its_readable_records_and_drops_progress() {
        let output = run(&[&whole_document()]);
        assert_eq!(output, "warn-wWrite-Error: err-e\r\n");
    }

    /// The marker, the records and the tail may all straddle `read()` boundaries.
    #[test]
    fn a_document_split_byte_by_byte_is_still_filtered() {
        let bytes = whole_document();
        let chunks: Vec<&[u8]> = bytes.chunks(1).collect();
        assert_eq!(run(&chunks), "warn-wWrite-Error: err-e\r\n");
    }

    /// Ordinary output passes through unchanged, including lines that start with `#`.
    #[test]
    fn ordinary_output_is_left_alone() {
        let input = b"# heading\n## sub\nplain text\n";
        assert_eq!(run(&[input]), "# heading\n## sub\nplain text\n");
    }

    /// `#< CLIXML` that is not followed by a document is literal output.
    #[test]
    fn a_marker_without_a_document_is_literal() {
        let input = b"#< CLIXML\nnot xml at all\n";
        assert_eq!(run(&[input]), "#< CLIXML\nnot xml at all\n");
    }

    /// The marker announcing a document that never arrived must not survive alone: the shell
    /// shut down before flushing its error stream, so name what was lost.
    #[test]
    fn a_marker_whose_document_never_arrives_is_reported() {
        assert_eq!(
            run(&[b"#< CLIXML\r\n"]),
            "[pwsh exited before flushing its error output]"
        );
    }

    /// A marker cut off at end of stream must not swallow the bytes that were held back.
    #[test]
    fn a_partial_marker_is_flushed_at_eof() {
        assert_eq!(run(&[b"#< CLIX"]), "#< CLIX");
    }

    /// The document's trailing line break is consumed, so no blank line appears between the
    /// rendered record and whatever the command prints next.
    #[test]
    fn the_documents_line_break_does_not_leak() {
        let input = b"#< CLIXML\r\n<Objs><S S=\"warning\">w</S></Objs>\r\nafter\n";
        assert_eq!(run(&[input]), "wafter\n");
    }

    /// A document that never closes still renders what it carried.
    #[test]
    fn an_unterminated_document_renders_its_records_at_eof() {
        let input = b"#< CLIXML\r\n<Objs><S S=\"Error\">boom</S>";
        assert_eq!(run(&[input]), "boom");
    }

    #[test]
    fn escapes_and_ansi_colours_are_decoded() {
        assert_eq!(unescape("a_x000D__x000A_b"), "a\r\nb");
        assert_eq!(
            unescape("literal _x not an escape"),
            "literal _x not an escape"
        );
        assert_eq!(strip_ansi("\u{1b}[31;1mred\u{1b}[0m"), "red");
    }
}
