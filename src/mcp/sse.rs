//! Incremental `text/event-stream` parser (Server-Sent Events).
//!
//! MCP Streamable HTTP servers may answer a POST either with a single
//! `application/json` body or with an SSE stream that carries one or more
//! JSON-RPC messages. This parser is fed raw chunks as they arrive from the
//! socket and yields complete events, so a long-lived stream can be consumed
//! without buffering it all.
//!
//! Reference: <https://html.spec.whatwg.org/multipage/server-sent-events.html>

/// A single dispatched SSE event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SseEvent {
    /// Value of the `event:` field, if any (`message` when absent).
    pub event: Option<String>,
    /// Concatenated `data:` lines joined with `\n`.
    pub data: String,
    /// Value of the `id:` field, if any.
    pub id: Option<String>,
}

/// Stateful SSE parser.
#[derive(Debug, Default)]
pub struct SseParser {
    buffer: String,
    event: Option<String>,
    data: String,
    id: Option<String>,
    has_data: bool,
    seen_any: bool,
}

impl SseParser {
    /// Creates an empty parser.
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds one chunk of the response body and returns the events it completed.
    pub fn push(&mut self, chunk: &str) -> Vec<SseEvent> {
        self.buffer.push_str(chunk);
        self.drain(false)
    }

    /// Flushes a truncated final line and returns any pending event.
    pub fn finish(&mut self) -> Vec<SseEvent> {
        self.drain(true)
    }

    fn drain(&mut self, finished: bool) -> Vec<SseEvent> {
        let mut events = Vec::new();
        if !self.seen_any {
            if let Some(stripped) = self.buffer.strip_prefix('\u{feff}') {
                self.buffer = stripped.to_string();
            }
        }

        while let Some((index, terminator_len, line)) = next_line(&self.buffer, finished) {
            self.buffer.drain(..index + terminator_len);
            self.seen_any = true;
            self.consume_line(&line, &mut events);
        }

        if finished {
            if !self.buffer.is_empty() {
                let rest = std::mem::take(&mut self.buffer);
                self.consume_line(&rest, &mut events);
            }
            if self.has_data {
                events.push(SseEvent {
                    event: self.event.take(),
                    data: std::mem::take(&mut self.data),
                    id: self.id.take(),
                });
                self.has_data = false;
            }
        }
        events
    }

    fn consume_line(&mut self, line: &str, events: &mut Vec<SseEvent>) {
        if line.is_empty() {
            // blank line: dispatch
            if self.has_data {
                events.push(SseEvent {
                    event: self.event.take(),
                    data: std::mem::take(&mut self.data),
                    id: self.id.take(),
                });
                self.has_data = false;
            }
            self.event = None;
            return;
        }
        if line.starts_with(':') {
            // comment / keep-alive
            return;
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        match field {
            "event" => self.event = Some(value.to_string()),
            "id" => self.id = Some(value.to_string()),
            "data" => {
                if self.has_data {
                    self.data.push('\n');
                }
                self.data.push_str(value);
                self.has_data = true;
            }
            // `retry:` and unknown fields are intentionally ignored
            _ => {}
        }
    }
}

/// Finds the next complete line in `buffer`.
///
/// Returns `(start_index, terminator_length, line)`. A trailing `\r` without
/// its `\n` is buffered until the next chunk, because the pair may be split
/// across TCP segments.
fn next_line(buffer: &str, finished: bool) -> Option<(usize, usize, String)> {
    let bytes = buffer.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        match byte {
            b'\n' => return Some((index, 1, buffer[..index].to_string())),
            b'\r' => {
                if index + 1 < bytes.len() {
                    let len = if bytes[index + 1] == b'\n' { 2 } else { 1 };
                    return Some((index, len, buffer[..index].to_string()));
                }
                if finished {
                    return Some((index, 1, buffer[..index].to_string()));
                }
                return None;
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(chunks: &[&str]) -> Vec<SseEvent> {
        let mut parser = SseParser::new();
        let mut events = Vec::new();
        for chunk in chunks {
            events.extend(parser.push(chunk));
        }
        events.extend(parser.finish());
        events
    }

    #[test]
    fn parses_a_simple_event() {
        let events = collect(&["event: message\ndata: {\"jsonrpc\":\"2.0\"}\n\n"]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event.as_deref(), Some("message"));
        assert_eq!(events[0].data, "{\"jsonrpc\":\"2.0\"}");
    }

    #[test]
    fn joins_multiline_data_with_newlines() {
        let events = collect(&["data: line1\ndata: line2\n\n"]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "line1\nline2");
    }

    #[test]
    fn ignores_comments_and_keeps_ids() {
        let events = collect(&[": keep-alive\nid: 42\ndata: x\n\n"]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id.as_deref(), Some("42"));
        assert_eq!(events[0].data, "x");
    }

    #[test]
    fn handles_crlf_and_split_chunks() {
        let events = collect(&["event: message\r\nda", "ta: {\"a\":1}\r", "\n\r\n"]);
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].data, "{\"a\":1}");
    }

    #[test]
    fn multiple_events_in_one_chunk() {
        let events = collect(&["data: a\n\ndata: b\n\n"]);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data, "a");
        assert_eq!(events[1].data, "b");
    }

    #[test]
    fn flushes_unterminated_event_on_finish() {
        let events = collect(&["data: tail"]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "tail");
    }

    #[test]
    fn blank_lines_without_data_do_not_dispatch() {
        let events = collect(&["\n\nevent: ping\n\ndata: x\n\n"]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "x");
    }

    #[test]
    fn strips_a_leading_byte_order_mark() {
        let events = collect(&["\u{feff}data: bom\n\n"]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "bom");
    }
}
