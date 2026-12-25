//! Strict scripted loopback HTTP provider used by deterministic tests.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::{Error, ErrorKind};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

const MAX_HEADERS: usize = 64 * 1024;
const MAX_BODY: usize = 8 * 1024 * 1024;

/// One captured HTTP request with credentials removed from recorded headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedRequest {
    /// Request target such as `/v1/chat/completions`.
    pub path: String,
    /// Lowercase HTTP headers, with authorization and API keys replaced by `[REDACTED]`.
    pub headers: BTreeMap<String, String>,
    /// Raw request body.
    pub body: Vec<u8>,
}

impl CapturedRequest {
    /// Parses the request body as JSON.
    ///
    /// # Errors
    /// Returns the JSON parser error for a non-JSON or malformed body.
    pub fn json(&self) -> Result<Value, serde_json::Error> {
        serde_json::from_slice(&self.body)
    }
}

/// A scripted HTTP response with deterministic raw body chunks.
#[derive(Debug, Clone)]
pub struct MockResponse {
    /// HTTP status code.
    pub status: u16,
    /// Additional response headers.
    pub headers: Vec<(String, String)>,
    /// Content type supplied in the response.
    pub content_type: String,
    /// Raw chunks written sequentially before closing the connection.
    pub chunks: Vec<Vec<u8>>,
    /// Optional delay before each chunk, useful for cancellation tests.
    pub chunk_delay: Duration,
}

impl MockResponse {
    /// Constructs a JSON response.
    #[must_use]
    pub fn json<T: serde::Serialize>(status: u16, body: T) -> Self {
        Self {
            status,
            headers: Vec::new(),
            content_type: "application/json".to_owned(),
            chunks: vec![serde_json::to_vec(&body).unwrap_or_else(|_| b"null".to_vec())],
            chunk_delay: Duration::ZERO,
        }
    }

    /// Constructs an SSE response, keeping event delimiters in their original chunks.
    #[must_use]
    pub fn sse(body: &str) -> Self {
        let chunks = body
            .split_inclusive("\n\n")
            .map(|part| part.as_bytes().to_vec())
            .collect();
        Self {
            status: 200,
            headers: Vec::new(),
            content_type: "text/event-stream".to_owned(),
            chunks,
            chunk_delay: Duration::ZERO,
        }
    }
}

#[derive(Default)]
struct ServerState {
    scripts: HashMap<String, VecDeque<MockResponse>>,
    captured: Vec<CapturedRequest>,
}

/// A minimal loopback-only provider with request recording and strict wire validation.
pub struct MockOpenAiServer {
    address: SocketAddr,
    state: Arc<Mutex<ServerState>>,
    strict: bool,
    accept_task: JoinHandle<()>,
}

impl MockOpenAiServer {
    /// Starts a server bound exclusively to an ephemeral IPv4 loopback port.
    ///
    /// # Errors
    /// Returns an I/O error if the loopback listener cannot be created.
    pub async fn start(strict: bool) -> std::io::Result<Self> {
        let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).await?;
        let address = listener.local_addr()?;
        let state = Arc::new(Mutex::new(ServerState::default()));
        let worker_state = Arc::clone(&state);
        let accept_task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let connection_state = Arc::clone(&worker_state);
                tokio::spawn(async move {
                    if let Err(status) = serve_connection(stream, &connection_state, strict).await {
                        let _ = status;
                    }
                });
            }
        });
        Ok(Self {
            address,
            state,
            strict,
            accept_task,
        })
    }

    /// Returns the base URL ending in `/v1`, suitable for canonical `BaseUrl` parsing.
    #[must_use]
    pub fn base_url(&self) -> String {
        format!("http://{}/v1", self.address)
    }

    /// Queues one response for an exact request path.
    pub fn push(&self, path: impl Into<String>, response: MockResponse) {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .scripts
            .entry(path.into())
            .or_default()
            .push_back(response);
    }

    /// Returns a snapshot of every request received so far.
    #[must_use]
    pub fn captured_requests(&self) -> Vec<CapturedRequest> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .captured
            .clone()
    }

    /// Returns whether strict validation is enabled.
    #[must_use]
    pub const fn strict(&self) -> bool {
        self.strict
    }
}

impl Drop for MockOpenAiServer {
    fn drop(&mut self) {
        self.accept_task.abort();
    }
}

async fn serve_connection(
    mut stream: TcpStream,
    state: &Arc<Mutex<ServerState>>,
    strict: bool,
) -> Result<(), u16> {
    let Ok(request) = read_request(&mut stream).await else {
        return Err(400);
    };
    let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
    let response = if strict && let Some(reason) = strict_violation(&request.path, &body) {
        MockResponse::json(
            400,
            json!({"error": {"type": "invalid_request_error", "message": reason}}),
        )
    } else {
        let scripted = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .scripts
            .get_mut(&request.path)
            .and_then(VecDeque::pop_front);
        scripted.unwrap_or_else(|| MockResponse::json(404, json!({"error": {"type": "not_found"}})))
    };
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .captured
        .push(request);
    match write_response(&mut stream, response).await {
        Ok(()) => Ok(()),
        Err(_) => Err(500),
    }
}

async fn read_request(stream: &mut TcpStream) -> std::io::Result<CapturedRequest> {
    let mut bytes = Vec::new();
    let header_end = loop {
        if let Some(position) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
        if bytes.len() >= MAX_HEADERS {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "request headers too large",
            ));
        }
        let mut chunk = [0; 2048];
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(Error::new(
                ErrorKind::UnexpectedEof,
                "truncated HTTP headers",
            ));
        }
        bytes.extend_from_slice(&chunk[..read]);
    };

    let header_text = std::str::from_utf8(&bytes[..header_end]).map_err(|error| {
        Error::new(
            ErrorKind::InvalidData,
            format!("headers must be UTF-8: {error}"),
        )
    })?;
    let mut lines = header_text.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| Error::new(ErrorKind::InvalidData, "missing request line"))?;
    let path = request_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| Error::new(ErrorKind::InvalidData, "missing request path"))?
        .to_owned();
    let mut headers = BTreeMap::new();
    for line in lines.filter(|line| !line.is_empty()) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = if matches!(name.as_str(), "authorization" | "x-api-key" | "api-key") {
            "[REDACTED]".to_owned()
        } else {
            value.trim().to_owned()
        };
        headers.insert(name, value);
    }
    let content_length = headers
        .get("content-length")
        .map(|value| value.parse::<usize>())
        .transpose()
        .map_err(|error| {
            Error::new(
                ErrorKind::InvalidData,
                format!("invalid content length: {error}"),
            )
        })?
        .unwrap_or(0);
    if content_length > MAX_BODY {
        return Err(Error::new(ErrorKind::InvalidData, "request body too large"));
    }
    let mut body = bytes[header_end..].to_vec();
    while body.len() < content_length {
        let mut chunk = vec![0; (content_length - body.len()).min(8192)];
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(Error::new(ErrorKind::UnexpectedEof, "truncated HTTP body"));
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);
    Ok(CapturedRequest {
        path,
        headers,
        body,
    })
}

async fn write_response(stream: &mut TcpStream, response: MockResponse) -> std::io::Result<()> {
    let reason = match response.status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        408 => "Request Timeout",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Scripted",
    };
    let headers = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nConnection: close\r\n",
        response.status, reason, response.content_type
    );
    stream.write_all(headers.as_bytes()).await?;
    for (name, value) in response.headers {
        stream
            .write_all(format!("{name}: {value}\r\n").as_bytes())
            .await?;
    }
    stream.write_all(b"\r\n").await?;
    stream.flush().await?;
    for chunk in response.chunks {
        if !response.chunk_delay.is_zero() {
            tokio::time::sleep(response.chunk_delay).await;
        }
        stream.write_all(&chunk).await?;
        stream.flush().await?;
    }
    stream.shutdown().await
}

fn strict_violation(path: &str, body: &Value) -> Option<String> {
    if !path.ends_with("/chat/completions") && !path.ends_with("/responses") {
        return None;
    }
    if body.get("parallel_tool_calls") != Some(&Value::Bool(false)) {
        return Some("parallel_tool_calls must be false".to_owned());
    }
    if body.get("stream") != Some(&Value::Bool(true)) {
        return Some("stream must be true".to_owned());
    }
    if let Some(forbidden) = forbidden_json(body) {
        return Some(forbidden);
    }
    if path.ends_with("/chat/completions") {
        if body.get("store") != Some(&Value::Bool(false)) {
            return Some("Chat Completions must be stateless with store: false".to_owned());
        }
        if body
            .get("stream_options")
            .and_then(|options| options.get("include_usage"))
            != Some(&Value::Bool(true))
        {
            return Some("stream_options.include_usage must be true".to_owned());
        }
        let Some(messages) = body.get("messages").and_then(Value::as_array) else {
            return Some("messages must be an array".to_owned());
        };
        validate_chat_history(messages)
    } else if path.ends_with("/responses") {
        if !matches!(body.get("store"), Some(Value::Bool(_))) {
            return Some("Responses requires an explicit store boolean".to_owned());
        }
        let continuing = body.get("previous_response_id").is_some();
        if continuing && body.get("store") != Some(&Value::Bool(true)) {
            return Some("stateful Responses continuation requires store: true".to_owned());
        }
        let Some(items) = body.get("input").and_then(Value::as_array) else {
            return Some("input must be an array".to_owned());
        };
        validate_responses_history(items, continuing)
    } else {
        None
    }
}

fn forbidden_json(value: &Value) -> Option<String> {
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                if key == "file_id" {
                    return Some("remote file_id images are forbidden".to_owned());
                }
                if key == "role"
                    && !matches!(
                        value.as_str(),
                        Some("system" | "user" | "assistant" | "tool")
                    )
                {
                    return Some("unknown or custom wire role".to_owned());
                }
                if matches!(key.as_str(), "url" | "image_url")
                    && value
                        .as_str()
                        .is_some_and(|url| !url.starts_with("data:image/"))
                {
                    return Some("only inline data:image URLs are allowed".to_owned());
                }
                if let Some(error) = forbidden_json(value) {
                    return Some(error);
                }
            }
            None
        }
        Value::Array(items) => items.iter().find_map(forbidden_json),
        _ => None,
    }
}

fn validate_chat_history(messages: &[Value]) -> Option<String> {
    let mut pending = VecDeque::<String>::new();
    let mut seen = BTreeSet::new();
    for message in messages {
        let Some(role) = message.get("role").and_then(Value::as_str) else {
            return Some("every message requires a native role".to_owned());
        };
        if role == "assistant" {
            if !pending.is_empty() {
                return Some("tool results must precede the next assistant message".to_owned());
            }
            for call in message
                .get("tool_calls")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let Some(id) = call.get("id").and_then(Value::as_str) else {
                    return Some("tool call requires an id".to_owned());
                };
                if !seen.insert(id.to_owned()) {
                    return Some("duplicate tool-call id".to_owned());
                }
                pending.push_back(id.to_owned());
            }
        } else if role == "tool" {
            let id = message.get("tool_call_id")?.as_str()?;
            if pending.pop_front().as_deref() != Some(id) {
                return Some("out-of-order, duplicate, or unmatched tool result".to_owned());
            }
        } else if !pending.is_empty() {
            return Some("a message was inserted between tool calls and tool results".to_owned());
        }
    }
    if pending.is_empty() {
        None
    } else {
        Some("missing tool results".to_owned())
    }
}

fn validate_responses_history(items: &[Value], stateful_continuation: bool) -> Option<String> {
    let mut pending = VecDeque::<String>::new();
    let mut seen = BTreeSet::new();
    let mut seen_outputs = BTreeSet::new();
    for item in items {
        match item.get("type").and_then(Value::as_str) {
            Some("function_call") => {
                let Some(id) = item.get("call_id").and_then(Value::as_str) else {
                    return Some("function_call requires call_id".to_owned());
                };
                if !seen.insert(id.to_owned()) {
                    return Some("duplicate function-call id".to_owned());
                }
                pending.push_back(id.to_owned());
            }
            Some("function_call_output") => {
                let Some(id) = item.get("call_id").and_then(Value::as_str) else {
                    return Some("function_call_output requires call_id".to_owned());
                };
                if !seen_outputs.insert(id.to_owned()) {
                    return Some("duplicate function-call output id".to_owned());
                }
                if pending.is_empty() && stateful_continuation {
                    continue;
                }
                if pending.pop_front().as_deref() != Some(id) {
                    return Some(
                        "out-of-order, duplicate, or unmatched function-call output".to_owned(),
                    );
                }
            }
            Some(_) if !pending.is_empty() => {
                return Some("an item was inserted between calls and outputs".to_owned());
            }
            _ => {}
        }
    }
    if pending.is_empty() {
        None
    } else {
        Some("missing function-call outputs".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn strict_server_accepts_valid_chat_and_redacts_captured_secrets() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        server.push(
            "/v1/chat/completions",
            MockResponse::json(200, json!({"ok": true})),
        );
        let response = reqwest::Client::new()
            .post(format!("{}/chat/completions", server.base_url()))
            .header("authorization", "Bearer deterministic-canary")
            .json(&json!({"parallel_tool_calls": false, "stream": true, "store": false, "stream_options": {"include_usage": true}, "messages": [{"role": "user", "content": "hello"}]}))
            .send().await.unwrap();
        assert_eq!(response.status(), 200);
        let captured = server.captured_requests();
        assert_eq!(captured.len(), 1);
        assert_eq!(
            captured[0].headers.get("authorization").map(String::as_str),
            Some("[REDACTED]")
        );
        assert!(!String::from_utf8_lossy(&captured[0].body).contains("deterministic-canary"));
    }

    #[tokio::test]
    async fn strict_server_allows_bodyless_model_discovery() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        server.push(
            "/v1/models",
            MockResponse::json(200, json!({"object": "list", "data": []})),
        );
        let response = reqwest::Client::new()
            .get(format!("{}/models", server.base_url()))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(server.captured_requests()[0].body, Vec::<u8>::new());
    }

    #[tokio::test]
    async fn strict_server_rejects_custom_roles_and_interleaved_tool_history() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        for body in [
            json!({"parallel_tool_calls": false, "messages": [{"role": "summary", "content": "bad"}]}),
            json!({"parallel_tool_calls": false, "messages": [
                {"role": "assistant", "tool_calls": [{"id": "call1"}]},
                {"role": "user", "content": "interleaved"},
                {"role": "tool", "tool_call_id": "call1", "content": "result"}
            ]}),
        ] {
            let response = reqwest::Client::new()
                .post(format!("{}/chat/completions", server.base_url()))
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 400);
        }
    }

    #[tokio::test]
    async fn strict_server_rejects_missing_fields_duplicate_calls_and_non_data_images() {
        let server = MockOpenAiServer::start(true).await.unwrap();
        let valid_chat = json!({
            "parallel_tool_calls": false,
            "stream": true,
            "store": false,
            "stream_options": {"include_usage": true},
            "messages": [{"role": "user", "content": "hello"}]
        });
        let mut missing_messages = valid_chat.clone();
        missing_messages.as_object_mut().unwrap().remove("messages");
        let mut missing_usage = valid_chat.clone();
        missing_usage
            .as_object_mut()
            .unwrap()
            .remove("stream_options");
        let duplicate_calls = json!({
            "parallel_tool_calls": false,
            "stream": true,
            "store": false,
            "stream_options": {"include_usage": true},
            "messages": [{
                "role": "assistant",
                "tool_calls": [{"id": "same"}, {"id": "same"}]
            }]
        });
        let remote_image = json!({
            "parallel_tool_calls": false,
            "stream": true,
            "store": false,
            "stream_options": {"include_usage": true},
            "messages": [{"role": "user", "content": [{
                "type": "image_url", "image_url": {"url": "ftp://example.invalid/image.png"}
            }]}]
        });
        let stateful_without_store = json!({
            "parallel_tool_calls": false,
            "stream": true,
            "store": false,
            "previous_response_id": "resp_previous",
            "input": []
        });
        let duplicate_stateful_outputs = json!({
            "parallel_tool_calls": false,
            "stream": true,
            "store": true,
            "previous_response_id": "resp_previous",
            "input": [
                {"type": "function_call_output", "call_id": "same", "output": "one"},
                {"type": "function_call_output", "call_id": "same", "output": "two"}
            ]
        });
        for (path, body) in [
            ("/v1/chat/completions", missing_messages),
            ("/v1/chat/completions", missing_usage),
            ("/v1/chat/completions", duplicate_calls),
            ("/v1/chat/completions", remote_image),
            ("/v1/responses", stateful_without_store),
            ("/v1/responses", duplicate_stateful_outputs),
        ] {
            let response = reqwest::Client::new()
                .post(format!(
                    "{}{}",
                    server.base_url(),
                    path.trim_start_matches("/v1")
                ))
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 400, "body must be rejected: {body}");
        }
    }
}
