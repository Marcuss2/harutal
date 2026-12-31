//! Finding 09: Responses continuation across models behind one endpoint.
//!
//! One provider endpoint serves several models whose `previous_response_id` behavior differs: one
//! validates and continues a stored chain, another silently ignores the parameter, and a third
//! rejects stateful parameters outright. The loopback server below stores every response it
//! creates together with the user markers that response actually saw, so a test proves whether a
//! marker from the first input survived a later request instead of only checking HTTP success.

#[expect(
    dead_code,
    reason = "shared Wave 0 harness exposes helpers used by later behavioral suites"
)]
mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex};

use common::{ActorHarness, HarnessEnvironment, HarnessOptions, HarnessResult};
use harutal_agent::SessionActor;
use harutal_config::schema::{ConfigV1, ModelConfig, ResponseState};
use harutal_core::events::{ChainResetReason, EventEnvelope, SessionEvent, TurnEndReason};
use harutal_core::ids::{ApiProtocol, BaseUrl, ModelId, ProviderId, ResponseId};
use harutal_core::llm::{RequestProtocol, ResponsesRequestState};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

const PROBE_ID: &str = "resp_harutal_stateful_probe_00000000000000000000000000000000";
const MODEL_A: &str = "route-honors";
const MODEL_B: &str = "route-ignores";
const MODEL_C: &str = "route-rejects";

// ---------------------------------------------------------------------------------------------
// Multi-model loopback endpoint
// ---------------------------------------------------------------------------------------------

/// How one routed model treats `previous_response_id` and `store`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RouteBehavior {
    /// Validates `previous_response_id` and restores the stored chain's content.
    Honors,
    /// Accepts the request and silently ignores `previous_response_id`.
    Ignores,
    /// Rejects stateful Responses parameters outright.
    Rejects,
}

/// One stored response: the model that created it and every marker it saw.
#[derive(Debug, Clone)]
struct StoredResponse {
    model: String,
    seen: Vec<String>,
}

/// One captured request as the routed model actually experienced it.
#[derive(Debug, Clone)]
struct RouteRequest {
    model: String,
    previous_response_id: Option<String>,
    store: bool,
    /// Markers the provider actually fed to the model for this request.
    seen: Vec<String>,
    /// `ok`, `expired`, `unsupported`, `unavailable`, or `unknown_model`.
    outcome: &'static str,
}

#[derive(Default)]
struct RouteState {
    behaviors: BTreeMap<String, RouteBehavior>,
    stored: BTreeMap<String, StoredResponse>,
    requests: Vec<RouteRequest>,
    next_index: u64,
    fail_next: u32,
    expired: BTreeSet<String>,
}

/// Loopback provider that routes by model and emulates continuation, silent ignoring, and
/// explicit rejection of stateful Responses parameters.
struct RouteServer {
    address: SocketAddr,
    state: Arc<Mutex<RouteState>>,
    accept_task: JoinHandle<()>,
}

impl RouteServer {
    async fn start(behaviors: &[(&str, RouteBehavior)]) -> io::Result<Self> {
        let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).await?;
        let address = listener.local_addr()?;
        let state = Arc::new(Mutex::new(RouteState::default()));
        for (model, behavior) in behaviors {
            state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .behaviors
                .insert((*model).to_owned(), *behavior);
        }
        let worker_state = Arc::clone(&state);
        let accept_task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let connection_state = Arc::clone(&worker_state);
                tokio::spawn(async move {
                    drop(serve_route_connection(stream, &connection_state).await);
                });
            }
        });
        Ok(Self {
            address,
            state,
            accept_task,
        })
    }

    fn base_url(&self) -> String {
        format!("http://{}/v1", self.address)
    }

    fn requests(&self) -> Vec<RouteRequest> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .requests
            .clone()
    }

    fn expire(&self, response_id: &str) {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .expired
            .insert(response_id.to_owned());
    }

    fn fail_next(&self, count: u32) {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .fail_next = count;
    }
}

impl Drop for RouteServer {
    fn drop(&mut self) {
        self.accept_task.abort();
    }
}

struct Reply {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
}

impl Reply {
    fn json(status: u16, body: &Value) -> Self {
        Self {
            status,
            content_type: "application/json",
            body: serde_json::to_vec(body).unwrap_or_else(|_| b"null".to_vec()),
        }
    }

    fn sse(body: &str) -> Self {
        Self {
            status: 200,
            content_type: "text/event-stream",
            body: body.as_bytes().to_vec(),
        }
    }
}

async fn serve_route_connection(
    mut stream: TcpStream,
    state: &Arc<Mutex<RouteState>>,
) -> io::Result<()> {
    let body = read_request_body(&mut stream).await?;
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let reply = {
        let mut state = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        route_reply(&mut state, &parsed)
    };
    write_reply(&mut stream, reply).await
}

async fn read_request_body(stream: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let header_end = loop {
        if let Some(position) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
        let mut chunk = [0; 2048];
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated"));
        }
        bytes.extend_from_slice(&chunk[..read]);
    };
    let header_text = String::from_utf8_lossy(&bytes[..header_end]).to_ascii_lowercase();
    let content_length = header_text
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = bytes[header_end..].to_vec();
    while body.len() < content_length {
        let mut chunk = vec![0; (content_length - body.len()).min(8192)];
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated"));
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);
    Ok(body)
}

async fn write_reply(stream: &mut TcpStream, reply: Reply) -> io::Result<()> {
    let reason = match reply.status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "Scripted",
    };
    let headers = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nConnection: close\r\n\r\n",
        reply.status, reason, reply.content_type
    );
    stream.write_all(headers.as_bytes()).await?;
    stream.write_all(&reply.body).await?;
    stream.flush().await?;
    stream.shutdown().await
}

fn route_reply(state: &mut RouteState, body: &Value) -> Reply {
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let previous = body
        .get("previous_response_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let store = body.get("store").and_then(Value::as_bool).unwrap_or(false);
    let delta = user_markers(body.get("input").unwrap_or(&Value::Null));
    let behavior = state.behaviors.get(&model).copied();

    if state.fail_next > 0 {
        state.fail_next -= 1;
        state.requests.push(RouteRequest {
            model,
            previous_response_id: previous,
            store,
            seen: Vec::new(),
            outcome: "unavailable",
        });
        return Reply::json(500, &json!({"error": {"message": "backend failure"}}));
    }

    let Some(behavior) = behavior else {
        state.requests.push(RouteRequest {
            model: model.clone(),
            previous_response_id: previous,
            store,
            seen: Vec::new(),
            outcome: "unknown_model",
        });
        let message = format!("unknown model `{model}`");
        return Reply::json(
            400,
            &json!({"error": {"type": "invalid_request_error", "message": message}}),
        );
    };

    let seen = match behavior {
        RouteBehavior::Honors => match previous.as_deref() {
            Some(previous_id) => match state.stored.get(previous_id) {
                Some(stored) if stored.model == model && !state.expired.contains(previous_id) => {
                    let mut seen = stored.seen.clone();
                    seen.extend(delta.iter().cloned());
                    seen
                }
                _ => {
                    state.requests.push(RouteRequest {
                        model,
                        previous_response_id: previous,
                        store,
                        seen: Vec::new(),
                        outcome: "expired",
                    });
                    return Reply::json(
                        404,
                        &json!({"error": {"type": "invalid_request_error", "code": "previous_response_not_found", "param": "previous_response_id", "message": "Previous response not found"}}),
                    );
                }
            },
            None => delta.clone(),
        },
        RouteBehavior::Ignores => delta.clone(),
        RouteBehavior::Rejects => {
            if previous.is_some() || store {
                state.requests.push(RouteRequest {
                    model,
                    previous_response_id: previous,
                    store,
                    seen: Vec::new(),
                    outcome: "unsupported",
                });
                return Reply::json(
                    400,
                    &json!({"error": {"message": "this route does not support 'previous_response_id' or 'store'.", "type": "invalid_request_error", "code": 400}}),
                );
            }
            delta.clone()
        }
    };

    state.next_index += 1;
    let response_id = format!("resp_{model}_{}", state.next_index);
    if store {
        state.stored.insert(
            response_id.clone(),
            StoredResponse {
                model: model.clone(),
                seen: seen.clone(),
            },
        );
    }
    state.requests.push(RouteRequest {
        model,
        previous_response_id: previous,
        store,
        seen: seen.clone(),
        outcome: "ok",
    });
    let text = format!("saw[{}]", seen.join(","));
    let input_tokens = 100 * (seen.len() as u64 + 1);
    Reply::sse(&final_text_sse(&response_id, &text, input_tokens))
}

/// Collects the user-message text markers of one wire `input` array.
fn user_markers(input: &Value) -> Vec<String> {
    let mut markers = Vec::new();
    let Some(items) = input.as_array() else {
        return markers;
    };
    for item in items {
        if item.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let content = item.get("content").unwrap_or(item);
        collect_text(content, &mut markers);
    }
    markers
}

fn collect_text(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                if key == "text" {
                    if let Some(text) = value.as_str() {
                        if text.contains("<harutal-runtime>") {
                            // Ephemeral tail notices (ADR 0055) ride in `<harutal-runtime>`
                            // tags and are not user route markers; strip them before matching.
                            let mut cleaned = text.to_owned();
                            while let Some(start) = cleaned.find("<harutal-runtime>") {
                                let Some(rel_end) = cleaned[start..].find("</harutal-runtime>")
                                else {
                                    break;
                                };
                                let end = start + rel_end + "</harutal-runtime>".len();
                                cleaned.replace_range(start..end, "");
                            }
                            let cleaned = cleaned.trim();
                            if !cleaned.is_empty() {
                                out.push(cleaned.to_owned());
                            }
                        } else {
                            out.push(text.to_owned());
                        }
                    }
                } else {
                    collect_text(value, out);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_text(item, out);
            }
        }
        _ => {}
    }
}

fn sse_frame(event: &str, data: &Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

fn final_text_sse(response_id: &str, text: &str, input_tokens: u64) -> String {
    let mut sse = String::new();
    sse.push_str(&sse_frame(
        "response.output_text.delta",
        &json!({
            "type": "response.output_text.delta",
            "item_id": "msg_final",
            "output_index": 0,
            "delta": text,
        }),
    ));
    sse.push_str(&sse_frame(
        "response.output_item.done",
        &json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": "msg_final",
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "content": [{"type": "output_text", "text": text}],
            },
        }),
    ));
    sse.push_str(&sse_frame(
        "response.completed",
        &json!({
            "type": "response.completed",
            "response": {
                "id": response_id,
                "status": "completed",
                "usage": {
                    "input_tokens": input_tokens,
                    "output_tokens": 20,
                    "total_tokens": input_tokens + 20,
                },
            },
        }),
    ));
    sse
}

// ---------------------------------------------------------------------------------------------
// Harness glue
// ---------------------------------------------------------------------------------------------

/// Session under test plus the routed loopback endpoint it talks to.
struct RouteSession {
    harness: ActorHarness<SessionActor>,
    config: ConfigV1,
    provider: ProviderId,
    route: RouteServer,
}

impl RouteSession {
    async fn start(response_state: ResponseState, route: RouteServer) -> HarnessResult<Self> {
        let mut environment = HarnessEnvironment::new(HarnessOptions {
            protocol: ApiProtocol::Responses,
            response_state,
            ..HarnessOptions::default()
        })
        .await?;
        let provider = environment.config.agent.provider.clone();
        let model = ModelConfig {
            image_input: Some(true),
            reasoning_replay: Some(harutal_core::llm::ReasoningReplayRequirement::None),
            ..ModelConfig::default()
        };
        let entry = environment
            .config
            .providers
            .get_mut(&provider)
            .ok_or("provider entry")?;
        entry.base_url = BaseUrl::parse(&route.base_url())?;
        for id in [MODEL_A, MODEL_B, MODEL_C] {
            entry
                .models
                .insert(ModelId::try_new(id.to_owned())?, model.clone());
        }
        // The shared harness pre-seeds a positive stateful detection for explicit-stateful
        // fixtures; remove it so every route test starts from a deliberately cold cache.
        match std::fs::remove_file(environment.xdg.response_state_cache_file()) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let config = environment.config.clone();
        let actor = SessionActor::new(environment.actor_config())?;
        let harness = environment.into_actor_harness(actor);
        Ok(Self {
            harness,
            config,
            provider,
            route,
        })
    }

    fn cache_file(&self) -> std::path::PathBuf {
        self.harness.environment().xdg.response_state_cache_file()
    }

    async fn switch_model(&mut self, model: &str) -> HarnessResult<()> {
        self.config.agent.model = Some(ModelId::try_new(model.to_owned())?);
        self.harness.update_settings(self.config.clone()).await?;
        Ok(())
    }

    async fn send(&self, text: &str) -> HarnessResult<()> {
        self.harness.send_message(text, Vec::new()).await?;
        Ok(())
    }

    fn events(&self) -> HarnessResult<Vec<EventEnvelope>> {
        self.harness.events()
    }

    /// Reopens the session over the same log and cache, then restores the routed model.
    async fn reopen(&mut self, model: &str) -> HarnessResult<()> {
        self.harness.reopen().await?;
        self.switch_model(model).await
    }

    async fn close(&self) -> HarnessResult<()> {
        self.harness.close().await?;
        Ok(())
    }
}

fn turn_ends(events: &[EventEnvelope]) -> Vec<TurnEndReason> {
    events
        .iter()
        .filter_map(|envelope| match &envelope.event {
            SessionEvent::TurnEnd { reason, .. } => Some(*reason),
            _ => None,
        })
        .collect()
}

fn chain_resets(events: &[EventEnvelope]) -> Vec<(ChainResetReason, Option<ResponseId>)> {
    events
        .iter()
        .filter_map(|envelope| match &envelope.event {
            SessionEvent::ResponseChainReset {
                reason,
                previous_response_id,
            } => Some((*reason, previous_response_id.clone())),
            _ => None,
        })
        .collect()
}

fn stateful_previous_ids(events: &[EventEnvelope]) -> Vec<Option<String>> {
    events
        .iter()
        .filter_map(|envelope| match &envelope.event {
            SessionEvent::RequestHeader {
                protocol:
                    RequestProtocol::Responses {
                        state:
                            ResponsesRequestState::Stateful {
                                previous_response_id,
                            },
                    },
                ..
            } => Some(
                previous_response_id
                    .as_ref()
                    .map(ResponseId::as_ref)
                    .map(str::to_owned),
            ),
            _ => None,
        })
        .collect()
}

/// Reads the resolution recorded in the cache document for one provider model.
fn cached(cache: &str, provider: &ProviderId, model: &str) -> Option<String> {
    let value: Value = serde_json::from_str(cache).ok()?;
    value
        .get("providers")?
        .get(provider.as_ref())?
        .get("models")?
        .get(model)?
        .get("resolved_response_state")?
        .as_str()
        .map(str::to_owned)
}

/// Renders the captured request matrix for assertions and reports.
fn route_matrix(requests: &[RouteRequest]) -> Vec<String> {
    requests
        .iter()
        .map(|request| {
            format!(
                "{} prev={} store={} seen=[{}] {}",
                request.model,
                request.previous_response_id.as_deref().unwrap_or("-"),
                request.store,
                request.seen.join(","),
                request.outcome
            )
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Matrix
// ---------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mixed_route_a_then_b_then_a_cold_cache() -> HarnessResult<()> {
    let route = RouteServer::start(&[
        (MODEL_A, RouteBehavior::Honors),
        (MODEL_B, RouteBehavior::Ignores),
    ])
    .await?;
    let mut session = RouteSession::start(ResponseState::Autodetect, route).await?;
    session.switch_model(MODEL_A).await?;
    session.send("marker-a1").await?;
    session.send("marker-a2").await?;
    session.switch_model(MODEL_B).await?;
    session.send("marker-b1").await?;
    session.send("marker-b2").await?;
    session.switch_model(MODEL_A).await?;
    session.send("marker-a3").await?;
    session.harness.assert_gap_free()?;
    let events = session.events()?;
    assert_eq!(
        turn_ends(&events),
        vec![TurnEndReason::Complete; 5],
        "every turn completes"
    );
    let requests = session.route.requests();
    assert_no_cross_origin_continuation(&requests);
    assert_eq!(
        route_matrix(&requests),
        vec![
            // The cold honoring route probes once, validates, and continues statefully.
            format!("{MODEL_A} prev={PROBE_ID} store=true seen=[] expired"),
            format!("{MODEL_A} prev=- store=true seen=[marker-a1] ok"),
            format!("{MODEL_A} prev=resp_{MODEL_A}_1 store=true seen=[marker-a1,marker-a2] ok"),
            // Switching to the ignoring route probes it on its own: the positive resolution for
            // the first model does not speak for the second.
            format!("{MODEL_B} prev={PROBE_ID} store=true seen=[ping] ok"),
            format!("{MODEL_B} prev=- store=false seen=[marker-a1,marker-a2,marker-b1] ok"),
            format!(
                "{MODEL_B} prev=- store=false seen=[marker-a1,marker-a2,marker-b1,marker-b2] ok"
            ),
            format!(
                "{MODEL_A} prev=- store=true seen=[marker-a1,marker-a2,marker-b1,marker-b2,marker-a3] ok"
            ),
        ],
        "every route keeps the whole conversation"
    );
    assert!(
        stateful_previous_ids(&events).contains(&Some(format!("resp_{MODEL_A}_1"))),
        "the honoring route keeps stateful continuation"
    );
    assert!(
        chain_resets(&events)
            .iter()
            .any(|(reason, _)| { *reason == ChainResetReason::StatefulProbeIgnored }),
        "the ignored probe resets the existing chain"
    );
    let cache = std::fs::read_to_string(session.cache_file())?;
    assert_eq!(
        cached(&cache, &session.provider, MODEL_A).as_deref(),
        Some("stateful"),
        "the honoring route is cached as stateful"
    );
    assert_eq!(
        cached(&cache, &session.provider, MODEL_B).as_deref(),
        Some("stateless"),
        "the ignoring route is cached as stateless"
    );
    session.close().await?;
    Ok(())
}

/// Asserts that no routed model ever continued a response created by another model.
fn assert_no_cross_origin_continuation(requests: &[RouteRequest]) {
    for request in requests {
        let Some(previous) = request.previous_response_id.as_deref() else {
            continue;
        };
        if previous.starts_with("resp_harutal_stateful_probe") {
            continue;
        }
        assert!(
            previous.starts_with(&format!("resp_{}_", request.model)),
            "`{}` continued a response from another origin: {previous}",
            request.model
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mixed_route_b_then_a_cold_cache() -> HarnessResult<()> {
    let route = RouteServer::start(&[
        (MODEL_A, RouteBehavior::Honors),
        (MODEL_B, RouteBehavior::Ignores),
    ])
    .await?;
    let mut session = RouteSession::start(ResponseState::Autodetect, route).await?;
    session.switch_model(MODEL_B).await?;
    session.send("marker-b1").await?;
    session.switch_model(MODEL_A).await?;
    session.send("marker-a1").await?;
    session.send("marker-a2").await?;
    session.harness.assert_gap_free()?;
    let requests = session.route.requests();
    assert_eq!(
        route_matrix(&requests),
        vec![
            // The ignoring route is detected stateless for itself only.
            format!("{MODEL_B} prev={PROBE_ID} store=true seen=[ping] ok"),
            format!("{MODEL_B} prev=- store=false seen=[marker-b1] ok"),
            // The honoring route behind the same endpoint still probes and stays stateful.
            format!("{MODEL_A} prev={PROBE_ID} store=true seen=[] expired"),
            format!("{MODEL_A} prev=- store=true seen=[marker-b1,marker-a1] ok"),
            format!(
                "{MODEL_A} prev=resp_{MODEL_A}_3 store=true seen=[marker-b1,marker-a1,marker-a2] ok"
            ),
        ],
        "one route's stateless fallback never downgrades another route"
    );
    assert_no_cross_origin_continuation(&requests);
    session.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mixed_route_reopened_session_reuses_the_cached_detection() -> HarnessResult<()> {
    let route = RouteServer::start(&[
        (MODEL_A, RouteBehavior::Honors),
        (MODEL_B, RouteBehavior::Ignores),
    ])
    .await?;
    let mut session = RouteSession::start(ResponseState::Autodetect, route).await?;
    session.switch_model(MODEL_A).await?;
    session.send("marker-a1").await?;
    session.switch_model(MODEL_B).await?;
    session.send("marker-b1").await?;
    assert_eq!(
        probes_for(&session.route.requests(), MODEL_A),
        1,
        "the cold honoring route probes once in the first session"
    );
    assert_eq!(
        probes_for(&session.route.requests(), MODEL_B),
        1,
        "the cold ignoring route probes once in the first session"
    );
    session.reopen(MODEL_B).await?;
    session.send("marker-b2").await?;
    session.switch_model(MODEL_A).await?;
    session.send("marker-a2").await?;
    let requests = session.route.requests();
    assert_eq!(
        probes_for(&requests, MODEL_A),
        1,
        "a reopened session reuses the cached stateful resolution for that model"
    );
    assert_eq!(
        probes_for(&requests, MODEL_B),
        1,
        "a reopened session reuses the cached stateless resolution for that model"
    );
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.model == MODEL_B)
            .map(|request| request.store)
            .collect::<Vec<_>>(),
        vec![true, false, false],
        "the ignoring route stays stateless after the reopen"
    );
    assert!(
        requests
            .iter()
            .rev()
            .find(|request| request.model == MODEL_A && request.outcome == "ok")
            .is_some_and(|request| request.seen.contains(&"marker-a1".to_owned())
                && request.seen.contains(&"marker-b2".to_owned())),
        "the honoring route still sees the whole conversation after the reopen"
    );
    assert_no_cross_origin_continuation(&requests);
    session.close().await?;
    Ok(())
}

/// Counts the preflight probes one routed model received.
fn probes_for(requests: &[RouteRequest], model: &str) -> usize {
    requests
        .iter()
        .filter(|request| {
            request.model == model && request.previous_response_id.as_deref() == Some(PROBE_ID)
        })
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_valid_continuation_keeps_the_first_marker() -> HarnessResult<()> {
    let route = RouteServer::start(&[(MODEL_A, RouteBehavior::Honors)]).await?;
    let mut session = RouteSession::start(ResponseState::Autodetect, route).await?;
    session.switch_model(MODEL_A).await?;
    session.send("marker-a1").await?;
    session.send("marker-a2").await?;
    let requests = session.route.requests();
    assert_eq!(requests.len(), 3, "one probe and two real requests");
    assert_eq!(requests[0].outcome, "expired", "the probe is validated");
    assert_eq!(requests[1].previous_response_id, None);
    assert_eq!(requests[1].seen, vec!["marker-a1".to_owned()]);
    assert_eq!(
        requests[2].previous_response_id.as_deref(),
        Some("resp_route-honors_1")
    );
    assert_eq!(
        requests[2].seen,
        vec!["marker-a1".to_owned(), "marker-a2".to_owned()],
        "the marker from the first input survives a continued request"
    );
    assert_no_cross_origin_continuation(&requests);
    session.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_expiry_recovers_with_the_full_history() -> HarnessResult<()> {
    let route = RouteServer::start(&[(MODEL_A, RouteBehavior::Honors)]).await?;
    let mut session = RouteSession::start(ResponseState::Autodetect, route).await?;
    session.switch_model(MODEL_A).await?;
    session.send("marker-a1").await?;
    session.route.expire("resp_route-honors_1");
    session.send("marker-a2").await?;
    let requests = session.route.requests();
    let expired = requests
        .iter()
        .find(|request| {
            request.outcome == "expired"
                && request.previous_response_id.as_deref() == Some("resp_route-honors_1")
        })
        .ok_or("expired continuation")?;
    assert!(expired.store, "the aged-out continuation was stateful");
    let recovery = requests
        .iter()
        .find(|request| request.previous_response_id.is_none() && request.seen.len() == 2)
        .ok_or("full-history recovery")?;
    assert!(
        recovery.seen.contains(&"marker-a1".to_owned()),
        "the recovery resends the first marker"
    );
    let events = session.events()?;
    assert!(
        chain_resets(&events)
            .iter()
            .any(|(reason, _)| *reason == ChainResetReason::ExpiryRecovery),
        "the expiry is logged as a chain reset"
    );
    session.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_inconclusive_probe_keeps_stateful_without_cache() -> HarnessResult<()> {
    let route = RouteServer::start(&[(MODEL_A, RouteBehavior::Honors)]).await?;
    route.fail_next(1);
    let mut session = RouteSession::start(ResponseState::Autodetect, route).await?;
    session.switch_model(MODEL_A).await?;
    session.send("marker-a1").await?;
    let requests = session.route.requests();
    assert_eq!(
        requests.len(),
        2,
        "one inconclusive probe and one real request"
    );
    assert_eq!(requests[0].outcome, "unavailable");
    assert!(requests[1].store, "the real request stays stateful");
    assert_eq!(requests[1].previous_response_id, None);
    assert!(
        !session.cache_file().exists(),
        "an inconclusive probe writes no cache entry"
    );
    session.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_explicit_stateless_never_probes_or_stores() -> HarnessResult<()> {
    let route = RouteServer::start(&[(MODEL_A, RouteBehavior::Honors)]).await?;
    let mut session = RouteSession::start(ResponseState::Stateless, route).await?;
    session.switch_model(MODEL_A).await?;
    session.send("marker-a1").await?;
    session.send("marker-a2").await?;
    let requests = session.route.requests();
    assert_eq!(
        requests.len(),
        2,
        "no probe is sent in explicit stateless mode"
    );
    for request in &requests {
        assert!(!request.store);
        assert_eq!(request.previous_response_id, None);
    }
    assert_eq!(
        requests[1].seen,
        vec!["marker-a1".to_owned(), "marker-a2".to_owned()],
        "stateless resends the full history"
    );
    assert!(!session.cache_file().exists());
    session.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_explicit_stateful_honors_after_a_validating_probe() -> HarnessResult<()> {
    let route = RouteServer::start(&[(MODEL_A, RouteBehavior::Honors)]).await?;
    let mut session = RouteSession::start(ResponseState::Stateful, route).await?;
    session.switch_model(MODEL_A).await?;
    session.send("marker-a1").await?;
    session.send("marker-a2").await?;
    let requests = session.route.requests();
    assert_eq!(
        requests.len(),
        3,
        "one validating probe and two stateful requests"
    );
    assert_eq!(requests[0].outcome, "expired");
    assert_eq!(
        requests[2].previous_response_id.as_deref(),
        Some("resp_route-honors_1")
    );
    assert_eq!(
        requests[2].seen,
        vec!["marker-a1".to_owned(), "marker-a2".to_owned()]
    );
    session.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_explicit_stateful_ignored_probe_fails_the_turn() -> HarnessResult<()> {
    let route = RouteServer::start(&[(MODEL_B, RouteBehavior::Ignores)]).await?;
    let mut session = RouteSession::start(ResponseState::Stateful, route).await?;
    session.switch_model(MODEL_B).await?;
    session.send("marker-b1").await?;
    let requests = session.route.requests();
    assert_eq!(
        requests.len(),
        1,
        "no real request follows the ignored probe"
    );
    assert!(requests[0].store);
    assert!(
        requests[0]
            .previous_response_id
            .as_deref()
            .is_some_and(|id| id.starts_with("resp_harutal_stateful_probe")),
        "the probe is the only request sent"
    );
    let events = session.events()?;
    assert_eq!(turn_ends(&events), vec![TurnEndReason::Error]);
    assert!(
        !session.cache_file().exists(),
        "a failed explicit probe writes no cache entry"
    );
    session.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_explicit_stateful_unsupported_probe_fails_the_turn() -> HarnessResult<()> {
    let route = RouteServer::start(&[(MODEL_C, RouteBehavior::Rejects)]).await?;
    let mut session = RouteSession::start(ResponseState::Stateful, route).await?;
    session.switch_model(MODEL_C).await?;
    session.send("marker-c1").await?;
    let requests = session.route.requests();
    assert_eq!(
        requests.len(),
        1,
        "no real request follows the rejected probe"
    );
    assert_eq!(requests[0].outcome, "unsupported");
    let events = session.events()?;
    assert_eq!(turn_ends(&events), vec![TurnEndReason::Error]);
    assert!(!session.cache_file().exists());
    session.close().await?;
    Ok(())
}
