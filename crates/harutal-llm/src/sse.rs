//! Incremental Server-Sent Events decoding shared by both OpenAI-compatible protocols.

use harutal_core::llm::{ProviderError, ProviderErrorKind};

/// Maximum bytes in one SSE line before its line terminator (1 MiB).
pub const MAX_SSE_LINE_BYTES: usize = 1024 * 1024;

/// Maximum bytes in one SSE event's joined `data` payload, including the
/// newline separators added between data lines (16 MiB).
pub const MAX_SSE_EVENT_BYTES: usize = 16 * 1024 * 1024;

/// Maximum cumulative bytes accumulated for one response's text, reasoning, and
/// tool-call name/argument buffers (64 MiB).
pub const MAX_STREAM_ACCUMULATED_BYTES: usize = 64 * 1024 * 1024;

/// The SSE dialect a decoder is parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SseProtocol {
    /// Chat Completions stream, terminated by `data: [DONE]`.
    ChatCompletions,
    /// Responses stream, terminated by a terminal typed event.
    Responses,
}

/// One decoded SSE event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    /// The SSE `event:` field, when present.
    pub name: Option<String>,
    /// The joined `data:` payload with the trailing delimiter removed.
    pub data: String,
}

/// Incremental byte-chunk decoder for OpenAI-compatible SSE streams.
#[derive(Debug)]
pub struct SseDecoder {
    protocol: SseProtocol,
    buffer: Vec<u8>,
    skip_line_feed: bool,
    first_line: bool,
    event_name: Option<String>,
    data: String,
    json: JsonCompleteness,
    terminal_seen: bool,
}

impl SseDecoder {
    /// Creates a decoder for `protocol`.
    #[must_use]
    pub fn new(protocol: SseProtocol) -> Self {
        Self {
            protocol,
            buffer: Vec::new(),
            skip_line_feed: false,
            first_line: true,
            event_name: None,
            data: String::new(),
            json: JsonCompleteness::default(),
            terminal_seen: false,
        }
    }

    /// Feeds one raw byte chunk and returns every event completed by it.
    ///
    /// Terminal events are emitted as soon as their final `data:` line is complete, so a
    /// terminal event at end of stream does not need a trailing blank line. Bytes after a
    /// terminal event are ignored.
    ///
    /// # Errors
    ///
    /// Returns a `Parse` provider error when a line exceeds [`MAX_SSE_LINE_BYTES`], a
    /// completed line is not valid UTF-8, or one event's data payload exceeds
    /// [`MAX_SSE_EVENT_BYTES`].
    pub fn push_chunk(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>, ProviderError> {
        if self.terminal_seen || chunk.is_empty() {
            return Ok(Vec::new());
        }
        let mut events = Vec::new();
        let mut index = 0usize;
        while index < chunk.len() {
            if self.skip_line_feed {
                self.skip_line_feed = false;
                if chunk[index] == b'\n' {
                    index += 1;
                    continue;
                }
            }
            let run_start = index;
            while index < chunk.len() && chunk[index] != b'\r' && chunk[index] != b'\n' {
                index += 1;
            }
            if index > run_start {
                let run = &chunk[run_start..index];
                if self.buffer.len().saturating_add(run.len()) > MAX_SSE_LINE_BYTES {
                    return Err(sse_line_too_long_error());
                }
                self.buffer.extend_from_slice(run);
            }
            if index >= chunk.len() {
                break;
            }
            let terminator = chunk[index];
            let line = decode_line(&self.buffer)?;
            self.buffer.clear();
            self.handle_line(line, &mut events)?;
            index += 1;
            if terminator == b'\r' {
                self.skip_line_feed = true;
            }
            if self.terminal_seen {
                self.buffer.clear();
                return Ok(events);
            }
        }
        Ok(events)
    }

    /// Finishes the stream, rejecting a stream that ended without a terminal event.
    ///
    /// # Errors
    ///
    /// Returns `ProviderErrorKind::StreamInterrupted` when no terminal event was seen.
    pub fn finish(self) -> Result<(), ProviderError> {
        if self.terminal_seen {
            Ok(())
        } else {
            Err(ProviderError::new(
                ProviderErrorKind::StreamInterrupted,
                "stream ended without a terminal event",
            ))
        }
    }

    fn handle_line(
        &mut self,
        line: String,
        events: &mut Vec<SseEvent>,
    ) -> Result<(), ProviderError> {
        let line = if self.first_line {
            self.first_line = false;
            if let Some(stripped) = line.strip_prefix('\u{feff}') {
                stripped.to_owned()
            } else {
                line
            }
        } else {
            line
        };
        if line.is_empty() {
            self.dispatch(events);
            return Ok(());
        }
        if line.starts_with(':') {
            return Ok(());
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line.as_str(), ""),
        };
        match field {
            "event" => self.event_name = Some(value.to_owned()),
            "data" => {
                let new_len = self
                    .data
                    .len()
                    .saturating_add(value.len())
                    .saturating_add(1);
                if new_len > MAX_SSE_EVENT_BYTES {
                    return Err(sse_event_too_large_error());
                }
                self.data.push_str(value);
                self.data.push('\n');
                if self.protocol == SseProtocol::Responses {
                    self.json.feed_line(value);
                }
                if self.pending_is_terminal() {
                    self.dispatch(events);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn pending_is_terminal(&mut self) -> bool {
        let data = self.data.strip_suffix('\n').unwrap_or(&self.data);
        match self.protocol {
            SseProtocol::ChatCompletions => is_chat_done(data),
            SseProtocol::Responses => {
                self.json.try_parse(data);
                self.json.type_is_terminal()
                    || (self
                        .event_name
                        .as_deref()
                        .is_some_and(is_responses_terminal_name)
                        && self.json.is_valid())
            }
        }
    }

    fn dispatch(&mut self, events: &mut Vec<SseEvent>) {
        let name = self.event_name.take();
        let mut data = std::mem::take(&mut self.data);
        let json_type_terminal = self.json.type_is_terminal();
        self.json.reset();
        if data.is_empty() {
            return;
        }
        if data.ends_with('\n') {
            data.pop();
        }
        let terminal = match self.protocol {
            SseProtocol::ChatCompletions => is_chat_done(&data),
            SseProtocol::Responses => {
                name.as_deref().is_some_and(is_responses_terminal_name) || json_type_terminal
            }
        };
        if terminal {
            self.terminal_seen = true;
        }
        events.push(SseEvent { name, data });
    }
}

/// Incrementally tracks whether accumulated Responses `data` payloads form one
/// complete JSON value, so terminal JSON is parsed at most once per event.
#[derive(Debug, Default)]
struct JsonCompleteness {
    depth: usize,
    in_string: bool,
    escape: bool,
    scalar: bool,
    complete: bool,
    invalid: bool,
    parse_attempted: bool,
    parsed_valid: bool,
    parsed_type_terminal: bool,
    #[cfg(test)]
    parse_calls: usize,
}

impl JsonCompleteness {
    fn reset(&mut self) {
        self.depth = 0;
        self.in_string = false;
        self.escape = false;
        self.scalar = false;
        self.complete = false;
        self.invalid = false;
        self.parse_attempted = false;
        self.parsed_valid = false;
        self.parsed_type_terminal = false;
    }

    /// Feeds one complete SSE `data` line value plus its joining newline.
    fn feed_line(&mut self, value: &str) {
        for &byte in value.as_bytes() {
            self.feed_byte(byte);
        }
        self.feed_byte(b'\n');
    }

    fn feed_byte(&mut self, byte: u8) {
        if self.invalid || self.parse_attempted {
            if !byte.is_ascii_whitespace() {
                self.invalid = true;
            }
            return;
        }
        if self.in_string {
            if self.escape {
                self.escape = false;
            } else if byte == b'\\' {
                self.escape = true;
            } else if byte == b'"' {
                self.in_string = false;
                if self.depth == 0 {
                    self.complete = true;
                }
            }
            return;
        }
        if byte.is_ascii_whitespace() {
            if self.scalar && self.depth == 0 {
                self.scalar = false;
                self.complete = true;
            }
            return;
        }
        if self.complete {
            self.invalid = true;
            return;
        }
        match byte {
            b'"' => {
                if self.scalar {
                    self.invalid = true;
                } else {
                    self.in_string = true;
                }
            }
            b'{' | b'[' => {
                if self.scalar {
                    self.invalid = true;
                } else {
                    self.depth += 1;
                }
            }
            b'}' | b']' => {
                if self.scalar || self.depth == 0 {
                    self.invalid = true;
                } else {
                    self.depth -= 1;
                    if self.depth == 0 {
                        self.complete = true;
                    }
                }
            }
            _ => {
                if self.depth == 0 {
                    self.scalar = true;
                }
            }
        }
    }

    fn try_parse(&mut self, data: &str) {
        if self.invalid || self.parse_attempted || !self.complete {
            return;
        }
        self.parse_attempted = true;
        #[cfg(test)]
        {
            self.parse_calls += 1;
        }
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(data) {
            self.parsed_valid = true;
            self.parsed_type_terminal = value
                .get("type")
                .and_then(serde_json::Value::as_str)
                .is_some_and(is_responses_terminal_name);
        }
    }

    fn is_valid(&self) -> bool {
        self.parse_attempted && self.parsed_valid && !self.invalid
    }

    fn type_is_terminal(&self) -> bool {
        self.is_valid() && self.parsed_type_terminal
    }

    #[cfg(test)]
    fn parse_calls(&self) -> usize {
        self.parse_calls
    }
}

fn decode_line(bytes: &[u8]) -> Result<String, ProviderError> {
    std::str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|error| {
            ProviderError::new(
                ProviderErrorKind::Parse,
                format!("SSE stream contained invalid UTF-8: {error}"),
            )
        })
}

fn sse_line_too_long_error() -> ProviderError {
    ProviderError::new(
        ProviderErrorKind::Parse,
        format!("SSE line exceeds the {MAX_SSE_LINE_BYTES} byte limit"),
    )
}

fn sse_event_too_large_error() -> ProviderError {
    ProviderError::new(
        ProviderErrorKind::Parse,
        format!("SSE event data exceeds the {MAX_SSE_EVENT_BYTES} byte limit"),
    )
}

fn is_chat_done(data: &str) -> bool {
    data.trim() == "[DONE]"
}

fn is_responses_terminal_name(name: &str) -> bool {
    matches!(
        name,
        "response.completed" | "response.incomplete" | "response.failed" | "error"
    )
}

#[cfg(test)]
mod tests {
    use super::{MAX_SSE_EVENT_BYTES, MAX_SSE_LINE_BYTES, SseDecoder, SseEvent, SseProtocol};
    use harutal_core::llm::ProviderErrorKind;

    const CHAT_TEXT: &str = include_str!("../tests/fixtures/chat_text.sse");
    const CHAT_MULTI_TOOL: &str = include_str!("../tests/fixtures/chat_multi_tool.sse");
    const RESPONSES_TOOL: &str = include_str!("../tests/fixtures/responses_reasoning_tool.sse");

    fn decode_chunks(
        protocol: SseProtocol,
        input: &[u8],
        chunk_size: usize,
    ) -> (Vec<SseEvent>, Result<(), harutal_core::llm::ProviderError>) {
        let mut decoder = SseDecoder::new(protocol);
        let mut events = Vec::new();
        for chunk in input.chunks(chunk_size.max(1)) {
            match decoder.push_chunk(chunk) {
                Ok(batch) => events.extend(batch),
                Err(error) => return (events, Err(error)),
            }
        }
        let finish = decoder.finish();
        (events, finish)
    }

    fn decode_ok(protocol: SseProtocol, input: &str) -> Vec<SseEvent> {
        let mut decoder = SseDecoder::new(protocol);
        let events = decoder
            .push_chunk(input.as_bytes())
            .expect("valid SSE input decodes");
        decoder.finish().expect("stream has a terminal event");
        events
    }

    #[test]
    fn chat_fixture_chunk_matrix_is_identical() {
        for fixture in [CHAT_TEXT, CHAT_MULTI_TOOL] {
            let whole = decode_chunks(
                SseProtocol::ChatCompletions,
                fixture.as_bytes(),
                fixture.len(),
            );
            assert!(whole.1.is_ok(), "fixture must finish with a terminal event");
            assert!(
                !whole.0.is_empty(),
                "fixture must emit at least one SSE event"
            );
            let last = whole.0.last().expect("events are non-empty");
            assert_eq!(last.data, "[DONE]", "chat stream ends with [DONE]");
            assert_eq!(last.name, None, "chat events carry no event name");
            for chunk_size in [1, 2, 3, 5, 7, 13] {
                let chunked =
                    decode_chunks(SseProtocol::ChatCompletions, fixture.as_bytes(), chunk_size);
                assert_eq!(
                    chunked.0, whole.0,
                    "chunk size {chunk_size} must not change decoded chat events"
                );
                assert!(chunked.1.is_ok(), "chunk size {chunk_size} must finish ok");
            }
        }
    }

    #[test]
    fn responses_fixture_chunk_matrix_is_identical() {
        let whole = decode_chunks(
            SseProtocol::Responses,
            RESPONSES_TOOL.as_bytes(),
            RESPONSES_TOOL.len(),
        );
        assert!(whole.1.is_ok(), "fixture must finish with a terminal event");
        assert_eq!(whole.0.len(), 6, "fixture has six typed events");
        let last = whole.0.last().expect("events are non-empty");
        assert_eq!(
            last.name.as_deref(),
            Some("response.completed"),
            "responses stream ends with response.completed"
        );
        for chunk_size in [1, 2, 3, 5, 7, 13] {
            let chunked = decode_chunks(
                SseProtocol::Responses,
                RESPONSES_TOOL.as_bytes(),
                chunk_size,
            );
            assert_eq!(
                chunked.0, whole.0,
                "chunk size {chunk_size} must not change decoded responses events"
            );
            assert!(chunked.1.is_ok(), "chunk size {chunk_size} must finish ok");
        }
    }

    #[test]
    fn crlf_comments_multiline_data_and_split_utf8_survive_one_byte_chunks() {
        let stream = concat!(
            ": keepalive\r\n\r\n",
            "event: response.output_text.delta\r\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"h\u{e9}llo \u{1f680}\"}\r\n\r\n",
            "data: line one\r\ndata: line two\r\n\r\n",
            "event: response.completed\r\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\"}}\r\n"
        );
        let whole = decode_chunks(SseProtocol::Responses, stream.as_bytes(), stream.len());
        assert!(whole.1.is_ok(), "stream must finish with a terminal event");
        assert_eq!(
            whole.0.len(),
            3,
            "comment is skipped and three events decode"
        );
        assert_eq!(
            whole.0[0].name.as_deref(),
            Some("response.output_text.delta"),
            "first event keeps its event name"
        );
        assert_eq!(
            whole.0[0].data,
            "{\"type\":\"response.output_text.delta\",\"delta\":\"h\u{e9}llo \u{1f680}\"}",
            "split UTF-8 and JSON data survive CRLF framing"
        );
        assert_eq!(whole.0[1].name, None, "second event has no event name");
        assert_eq!(
            whole.0[1].data, "line one\nline two",
            "multiple data lines join with newline"
        );
        assert_eq!(
            whole.0[2].name.as_deref(),
            Some("response.completed"),
            "terminal event keeps its name"
        );
        for chunk_size in 1..=17 {
            let chunked = decode_chunks(SseProtocol::Responses, stream.as_bytes(), chunk_size);
            assert_eq!(
                chunked.0, whole.0,
                "chunk size {chunk_size} must match the whole-buffer decode"
            );
            assert!(chunked.1.is_ok(), "chunk size {chunk_size} must finish ok");
        }
    }

    #[test]
    fn keepalive_comments_are_ignored() {
        let events = decode_ok(
            SseProtocol::ChatCompletions,
            ": ping\n\n: ping\n\ndata: {\"ok\":true}\n\ndata: [DONE]\n\n",
        );
        assert_eq!(events.len(), 2, "comments must not emit events");
        assert_eq!(events[0].data, "{\"ok\":true}", "first event is data");
        assert_eq!(events[1].data, "[DONE]", "second event is terminal");
    }

    #[test]
    fn chat_done_is_terminal_and_trailing_bytes_are_ignored() {
        let mut decoder = SseDecoder::new(SseProtocol::ChatCompletions);
        let events = decoder
            .push_chunk(b"data: {\"a\":1}\n\ndata: [DONE]\n\ndata: {\"b\":2}\n\n")
            .expect("valid stream decodes");
        assert_eq!(events.len(), 2, "bytes after [DONE] are ignored");
        assert_eq!(events[1].data, "[DONE]", "[DONE] is emitted as an event");
        assert!(
            decoder
                .push_chunk(b"data: [DONE]\n")
                .expect("ignored after terminal")
                .is_empty(),
            "no events are produced after a terminal event"
        );
        assert!(decoder.finish().is_ok(), "terminal event makes finish ok");
    }

    #[test]
    fn missing_chat_terminal_is_stream_interrupted() {
        let (events, finish) =
            decode_chunks(SseProtocol::ChatCompletions, b"data: {\"a\":1}\n\n", 4);
        assert_eq!(events.len(), 1, "non-terminal event is still emitted");
        let error = finish.expect_err("missing [DONE] must fail finish");
        assert_eq!(
            error.kind,
            ProviderErrorKind::StreamInterrupted,
            "missing terminal must be StreamInterrupted"
        );
    }

    #[test]
    fn missing_responses_terminal_is_stream_interrupted() {
        let input = concat!(
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n"
        );
        let (events, finish) = decode_chunks(SseProtocol::Responses, input.as_bytes(), 3);
        assert_eq!(events.len(), 1, "non-terminal event is emitted");
        let error = finish.expect_err("missing terminal event must fail finish");
        assert_eq!(
            error.kind,
            ProviderErrorKind::StreamInterrupted,
            "missing terminal must be StreamInterrupted"
        );
    }

    #[test]
    fn unknown_responses_events_are_nonfatal_and_returned() {
        let input = concat!(
            "event: response.future_event\n",
            "data: {\"type\":\"response.future_event\",\"value\":1}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_2\"}}\n"
        );
        let (events, finish) = decode_chunks(SseProtocol::Responses, input.as_bytes(), 1);
        assert!(
            finish.is_ok(),
            "unknown event must not prevent terminal success"
        );
        assert_eq!(events.len(), 2, "unknown event is returned to the caller");
        assert_eq!(
            events[0].name.as_deref(),
            Some("response.future_event"),
            "unknown event keeps its name"
        );
        assert_eq!(
            events[1].name, None,
            "terminal detected from JSON type alone"
        );
    }

    #[test]
    fn responses_terminal_names_are_detected_with_and_without_event_lines() {
        for name in [
            "response.completed",
            "response.incomplete",
            "response.failed",
            "error",
        ] {
            let with_name = format!("event: {name}\ndata: {{\"type\":\"{name}\"}}\n");
            let without_name = format!("data: {{\"type\":\"{name}\"}}\n");
            for input in [with_name, without_name] {
                let (events, finish) = decode_chunks(SseProtocol::Responses, input.as_bytes(), 1);
                assert_eq!(events.len(), 1, "terminal {name} emits one event");
                assert!(finish.is_ok(), "terminal {name} makes finish ok");
            }
        }
    }

    #[test]
    fn multiline_terminal_json_is_parsed_once_when_complete() {
        let field_count = 512usize;
        let mut lines = vec!["{".to_owned()];
        for field in 0..field_count {
            lines.push(format!("\"field_{field}\": {field},"));
        }
        lines.push("\"type\": \"response.completed\"".to_owned());
        lines.push("}".to_owned());
        let expected = lines.join("\n");
        let mut input = String::from("event: response.completed\n");
        for line in &lines {
            input.push_str("data: ");
            input.push_str(line);
            input.push('\n');
        }

        for chunk_size in [input.len(), 7, 1] {
            let mut decoder = SseDecoder::new(SseProtocol::Responses);
            let mut events = Vec::new();
            for chunk in input.as_bytes().chunks(chunk_size.max(1)) {
                events.extend(
                    decoder
                        .push_chunk(chunk)
                        .expect("multi-line terminal event decodes"),
                );
            }
            let parse_calls = decoder.json.parse_calls();
            assert_eq!(
                parse_calls, 1,
                "chunk size {chunk_size} parses the completed terminal JSON once"
            );
            assert_eq!(
                events.len(),
                1,
                "chunk size {chunk_size} emits the multi-line terminal event once"
            );
            assert_eq!(
                events[0].name.as_deref(),
                Some("response.completed"),
                "terminal event keeps its name"
            );
            assert_eq!(
                events[0].data, expected,
                "multi-line data joins with newlines"
            );
            decoder
                .finish()
                .expect("terminal event detected without a trailing blank line");
        }
    }

    #[test]
    fn cr_only_line_endings_are_supported() {
        let input = b"data: {\"a\":1}\r\rdata: [DONE]\r";
        let (events, finish) = decode_chunks(SseProtocol::ChatCompletions, input, 1);
        assert_eq!(events.len(), 2, "CR-only framing emits both events");
        assert!(finish.is_ok(), "CR-only stream reaches terminal");
    }

    #[test]
    fn non_terminal_event_without_blank_line_is_discarded_and_fails_finish() {
        let (events, finish) = decode_chunks(SseProtocol::ChatCompletions, b"data: {\"a\":1}\n", 1);
        assert!(events.is_empty(), "incomplete event is not dispatched");
        assert_eq!(
            finish.expect_err("missing terminal fails").kind,
            ProviderErrorKind::StreamInterrupted,
            "unterminated event yields StreamInterrupted"
        );
    }

    #[test]
    fn invalid_utf8_line_returns_parse_error() {
        let mut decoder = SseDecoder::new(SseProtocol::ChatCompletions);
        let error = decoder
            .push_chunk(b"data: \xff\n")
            .expect_err("invalid UTF-8 must fail");
        assert_eq!(
            error.kind,
            ProviderErrorKind::Parse,
            "invalid UTF-8 is a parse error"
        );
    }

    #[test]
    fn event_name_resets_after_dispatch_and_bom_is_ignored() {
        let input = "\u{feff}event: custom\ndata: x\n\ndata: y\n\ndata: [DONE]\n";
        let events = decode_ok(SseProtocol::ChatCompletions, input);
        assert_eq!(events.len(), 3, "three events decode");
        assert_eq!(
            events[0].name.as_deref(),
            Some("custom"),
            "first event keeps its name"
        );
        assert_eq!(events[1].name, None, "event name resets after dispatch");
        assert_eq!(events[1].data, "y", "second event data decodes");
    }

    #[test]
    fn line_at_limit_is_accepted_and_over_limit_is_parse_error() {
        let payload = "x".repeat(MAX_SSE_LINE_BYTES - "data: ".len());
        let input = format!("data: {payload}\n\ndata: [DONE]\n");
        for chunk_size in [input.len(), 8191] {
            let (events, finish) =
                decode_chunks(SseProtocol::ChatCompletions, input.as_bytes(), chunk_size);
            assert!(finish.is_ok(), "line at the 1 MiB cap must finish ok");
            assert_eq!(events.len(), 2, "line at the cap still decodes its event");
            assert_eq!(
                events[0].data.len(),
                MAX_SSE_LINE_BYTES - "data: ".len(),
                "line at the cap keeps its full data payload"
            );
        }

        let mut decoder = SseDecoder::new(SseProtocol::ChatCompletions);
        let at_limit = vec![b'x'; MAX_SSE_LINE_BYTES];
        assert!(
            decoder
                .push_chunk(&at_limit)
                .expect("unterminated line at the cap is accepted")
                .is_empty(),
            "an unterminated line emits no event yet"
        );
        let error = decoder
            .push_chunk(b"y")
            .expect_err("one byte past the line cap must fail");
        assert_eq!(
            error.kind,
            ProviderErrorKind::Parse,
            "oversized SSE line is a parse error"
        );
        assert!(
            error.message.contains("line"),
            "oversized line error names the line bound: {}",
            error.message
        );

        let mut single_chunk = vec![b'x'; MAX_SSE_LINE_BYTES + 1];
        single_chunk.push(b'\n');
        let mut decoder = SseDecoder::new(SseProtocol::ChatCompletions);
        let error = decoder
            .push_chunk(&single_chunk)
            .expect_err("complete line past the cap must fail before allocation");
        assert_eq!(error.kind, ProviderErrorKind::Parse);
    }

    #[test]
    fn event_payload_at_limit_is_accepted_and_over_limit_is_parse_error() {
        let value = "a".repeat(MAX_SSE_LINE_BYTES - "data: ".len());
        let mut base = String::with_capacity(MAX_SSE_EVENT_BYTES);
        for _ in 0..16 {
            base.push_str("data: ");
            base.push_str(&value);
            base.push('\n');
        }
        // Sixteen maximum-size data lines contribute 16 MiB - 80 bytes; 80 more bytes
        // reach the 16 MiB event cap exactly.
        let exact_tail = format!("data: {}\n", "b".repeat(79));
        let over_tail = format!("data: {}\n", "b".repeat(80));

        let mut decoder = SseDecoder::new(SseProtocol::ChatCompletions);
        assert!(
            decoder
                .push_chunk(base.as_bytes())
                .expect("base data lines stay within the event cap")
                .is_empty()
        );
        assert!(
            decoder
                .push_chunk(exact_tail.as_bytes())
                .expect("event data at the cap is accepted")
                .is_empty()
        );
        let events = decoder
            .push_chunk(b"\n")
            .expect("blank line dispatches the capped event");
        assert_eq!(events.len(), 1, "one capped event is dispatched");
        assert_eq!(
            events[0].data.len(),
            MAX_SSE_EVENT_BYTES - 1,
            "joined event data is bounded by the event cap"
        );
        assert!(
            decoder
                .push_chunk(b"data: [DONE]\n")
                .expect("terminal event decodes after the capped event")
                .len()
                == 1
        );
        assert!(
            decoder.finish().is_ok(),
            "stream reaches its terminal event"
        );

        let mut decoder = SseDecoder::new(SseProtocol::ChatCompletions);
        assert!(
            decoder
                .push_chunk(base.as_bytes())
                .expect("base data lines stay within the event cap")
                .is_empty()
        );
        let error = decoder
            .push_chunk(over_tail.as_bytes())
            .expect_err("event data one byte past the cap must fail");
        assert_eq!(
            error.kind,
            ProviderErrorKind::Parse,
            "oversized SSE event is a parse error"
        );
        assert!(
            error.message.contains("event"),
            "oversized event error names the event bound: {}",
            error.message
        );
    }
}
