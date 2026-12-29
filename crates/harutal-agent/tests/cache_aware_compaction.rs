//! Deterministic matched experiment harness for finding 14 (cache-aware compaction).
//!
//! Compares no compaction, model `remove_block` `SelfCompact`, `drop_tool_results` with recall,
//! and masking before summarizing on equivalent scripted histories. A test-local provider
//! computes exact deterministic token counts and prefix-cache hits from each `GenerateRequest`
//! (a fixed four-characters-per-token model and a bounded recent-prefix cache). The scripted
//! programs and synthetic usage are fixtures, not evidence about real model behavior; live
//! comparisons remain opt-in with explicit approval and a spend limit.

#[expect(
    dead_code,
    reason = "shared Wave 0 harness exposes helpers used by later behavioral suites"
)]
mod common;

use std::collections::VecDeque;
use std::num::NonZeroU64;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Instant;

use common::{HarnessEnvironment, HarnessOptions, HarnessResult};
use harutal_agent::SessionActor;
use harutal_core::content::{AssistantPart, UserContentPart};
use harutal_core::events::{SessionEvent, ToolCallPayload, TurnEndReason};
use harutal_core::ids::CallId;
use harutal_core::llm::{
    DiscoveredModel, EventStream, FinishReason, GenerateRequest, HistoryItem,
    ModelDiscoveryRequest, ProviderError, ProviderErrorKind, StreamEvent, UsageStats, WireToolMode,
};
use harutal_core::tools::{HostToolCall, RunCodeArgs};
use harutal_core::traits::{BlobReader, CancelToken, LlmClient};
use serde::Serialize;

const CHARS_PER_TOKEN: usize = 4;
const RECENT_PREFIXES: usize = 8;
const MARKER: &str = "MARKER-7f3a";
const CONTEXT_WINDOW: u64 = 200_000;
const OUTPUT_LIMIT: u64 = 2_000;
const LARGE_TOOL_CHARS: usize = 39_000;
const LARGE_STEPS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Arm {
    NoCompaction,
    SelfCompact,
    MaskRecall,
    MaskThenSummarize,
}

impl Arm {
    const ALL: [Self; 4] = [
        Self::NoCompaction,
        Self::SelfCompact,
        Self::MaskRecall,
        Self::MaskThenSummarize,
    ];

    const fn label(self) -> &'static str {
        match self {
            Self::NoCompaction => "no_compaction",
            Self::SelfCompact => "selfcompact_summary",
            Self::MaskRecall => "mask_with_recall",
            Self::MaskThenSummarize => "mask_then_summarize",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Scenario {
    NearFinished,
    LongContinuation,
    RepeatedCorrections,
}

impl Scenario {
    const ALL: [Self; 3] = [
        Self::NearFinished,
        Self::LongContinuation,
        Self::RepeatedCorrections,
    ];

    const fn label(self) -> &'static str {
        match self {
            Self::NearFinished => "near_finished",
            Self::LongContinuation => "long_continuation",
            Self::RepeatedCorrections => "repeated_corrections",
        }
    }

    const fn continuation_steps(self) -> usize {
        match self {
            Self::NearFinished => 1,
            Self::LongContinuation => 8,
            Self::RepeatedCorrections => 4,
        }
    }

    const fn assistant_text_chars(self) -> usize {
        match self {
            Self::NearFinished | Self::LongContinuation => 400,
            Self::RepeatedCorrections => 3_000,
        }
    }

    const fn user_prompt(self) -> &'static str {
        match self {
            Self::NearFinished | Self::LongContinuation => {
                "Complete the task and write the required value to result.txt."
            }
            Self::RepeatedCorrections => {
                "Complete the task and write the required value to result.txt. Correction: the required value is MARKER-7f3a, not MARKER-0000."
            }
        }
    }
}

#[derive(Debug, Clone)]
enum ScriptedStep {
    ToolCall {
        code: String,
        assistant_text: String,
    },
    FinalText {
        text: String,
    },
}

fn summary_text() -> String {
    format!("Compacted earlier work. The required value is {MARKER}. User corrections preserved.")
}

fn build_script(arm: Arm, scenario: Scenario) -> Vec<ScriptedStep> {
    let mut steps = Vec::new();
    let last_compacted_block = LARGE_STEPS - 2;
    let assistant_text = "analysis ".repeat(scenario.assistant_text_chars() / 9 + 1);
    let assistant_text = assistant_text
        .chars()
        .take(scenario.assistant_text_chars())
        .collect::<String>();
    for index in 0..LARGE_STEPS {
        let code = if index == 0 {
            format!(
                "data = (await tools.fs.read(path=\"secret.txt\"))[\"content\"]\nprint(data + \"\\n\" + \"x\"*{LARGE_TOOL_CHARS})\nreturn \"ok\""
            )
        } else {
            let fill = char::from(b'a' + u8::try_from(index).unwrap_or(0));
            format!("print(\"{fill}\" * {LARGE_TOOL_CHARS})\nreturn \"ok\"")
        };
        steps.push(ScriptedStep::ToolCall {
            code,
            assistant_text: assistant_text.clone(),
        });
    }
    let drop_program = format!(
        "res = await tools.context.compact(ranges=[{{\"from\": \"block 0\", \"to\": \"block {last_compacted_block}\", \"drop_tool_results\": True}}])\nprint(res[\"chars_freed\"])\nreturn \"ok\""
    );
    let summary_program = format!(
        "res = await tools.context.compact(ranges=[{{\"from\": \"block 0\", \"to\": \"block {last_compacted_block}\", \"remove_block\": True, \"summary\": \"{}\"}}])\nprint(res[\"chars_freed\"])\nreturn \"ok\"",
        summary_text().replace('"', "'")
    );
    match arm {
        Arm::NoCompaction => {}
        Arm::SelfCompact => steps.push(ScriptedStep::ToolCall {
            code: summary_program,
            assistant_text: "compacting".to_owned(),
        }),
        Arm::MaskRecall => steps.push(ScriptedStep::ToolCall {
            code: drop_program,
            assistant_text: "masking tool results".to_owned(),
        }),
        Arm::MaskThenSummarize => {
            steps.push(ScriptedStep::ToolCall {
                code: drop_program,
                assistant_text: "masking tool results".to_owned(),
            });
            steps.push(ScriptedStep::ToolCall {
                code: summary_program,
                assistant_text: "summarizing masked span".to_owned(),
            });
        }
    }
    let mut wrote_result = false;
    for step_index in 0..scenario.continuation_steps() {
        let code = if arm == Arm::MaskRecall && step_index == 0 {
            wrote_result = true;
            format!(
                "r = await tools.context.recall(block_id=\"block 0\")\ntext = r[\"text\"]\nvalue = \"{MARKER}\" if \"{MARKER}\" in text else \"missing\"\nawait tools.fs.write(path=\"result.txt\", content=value)\nreturn value"
            )
        } else {
            "print(\"step\")\nreturn \"ok\"".to_owned()
        };
        steps.push(ScriptedStep::ToolCall {
            code,
            assistant_text: "continuing".to_owned(),
        });
    }
    if !wrote_result {
        let value = MARKER;
        steps.push(ScriptedStep::ToolCall {
            code: format!(
                "await tools.fs.write(path=\"result.txt\", content=\"{value}\")\nreturn \"ok\""
            ),
            assistant_text: "writing result".to_owned(),
        });
    }
    steps.push(ScriptedStep::FinalText {
        text: "Done.".to_owned(),
    });
    steps
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum RequestKind {
    Main,
    Summarizer,
}

#[derive(Debug, Clone, Serialize)]
struct RequestRecord {
    kind: RequestKind,
    input_tokens: u64,
    cached_input_tokens: Option<u64>,
    output_tokens: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TelemetryMode {
    Reported,
    Zero,
    Missing,
}

struct CacheState {
    recent: VecDeque<Vec<u64>>,
}

impl CacheState {
    fn new() -> Self {
        Self {
            recent: VecDeque::new(),
        }
    }

    fn hit(&mut self, tokens: &[u64]) -> u64 {
        let mut best = 0usize;
        for cached in &self.recent {
            let common = cached
                .iter()
                .zip(tokens.iter())
                .take_while(|(left, right)| left == right)
                .count();
            if common > best {
                best = common;
            }
        }
        self.recent.push_back(tokens.to_vec());
        while self.recent.len() > RECENT_PREFIXES {
            self.recent.pop_front();
        }
        u64::try_from(best).unwrap_or(0)
    }
}

struct FakeState {
    script: VecDeque<ScriptedStep>,
    cache: CacheState,
    records: Vec<RequestRecord>,
}

struct CacheAwareFakeLlm {
    state: Mutex<FakeState>,
    telemetry: TelemetryMode,
    overflow_limit_tokens: Option<u64>,
    next_call: AtomicU64,
    summary: String,
}

impl CacheAwareFakeLlm {
    fn new(script: Vec<ScriptedStep>, telemetry: TelemetryMode) -> Self {
        Self {
            state: Mutex::new(FakeState {
                script: script.into(),
                cache: CacheState::new(),
                records: Vec::new(),
            }),
            telemetry,
            overflow_limit_tokens: None,
            next_call: AtomicU64::new(0),
            summary: summary_text(),
        }
    }

    fn with_overflow_limit(mut self, limit: u64) -> Self {
        self.overflow_limit_tokens = Some(limit);
        self
    }

    fn records(&self) -> Vec<RequestRecord> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .records
            .clone()
    }

    fn respond(&self, request: &GenerateRequest) -> (Vec<StreamEvent>, RequestRecord) {
        let rendered = render_request(request);
        let tokens = tokenize(&rendered, CHARS_PER_TOKEN);
        let is_summarizer = request.tool_mode == WireToolMode::None;
        let input_tokens = u64::try_from(tokens.len()).unwrap_or(u64::MAX);
        let overflow = self
            .overflow_limit_tokens
            .is_some_and(|limit| !is_summarizer && input_tokens > limit);
        let (hit, step) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let hit = state.cache.hit(&tokens);
            let step = if is_summarizer || overflow {
                None
            } else {
                state.script.pop_front()
            };
            (hit, step)
        };
        let cached_input_tokens = match self.telemetry {
            TelemetryMode::Reported => Some(hit.min(input_tokens)),
            TelemetryMode::Zero => Some(0),
            TelemetryMode::Missing => None,
        };
        if overflow {
            let record = RequestRecord {
                kind: RequestKind::Main,
                input_tokens,
                cached_input_tokens,
                output_tokens: 0,
            };
            let events = vec![StreamEvent::Failed(ProviderError::new(
                ProviderErrorKind::ContextOverflow,
                "deterministic provider context overflow",
            ))];
            return (events, record);
        }
        if is_summarizer {
            let output_tokens = token_count(&self.summary);
            let record = RequestRecord {
                kind: RequestKind::Summarizer,
                input_tokens,
                cached_input_tokens,
                output_tokens,
            };
            let events = vec![
                StreamEvent::TextDelta(self.summary.clone()),
                StreamEvent::Usage(UsageStats {
                    input_tokens,
                    output_tokens,
                    reasoning_tokens: None,
                    cached_input_tokens,
                }),
                StreamEvent::Completed {
                    finish_reason: FinishReason::Stop,
                    response_id: None,
                },
            ];
            return (events, record);
        }
        let step = step.unwrap_or_else(|| ScriptedStep::FinalText {
            text: "Done.".to_owned(),
        });
        let call_id = self.next_call.fetch_add(1, Ordering::SeqCst);
        match step {
            ScriptedStep::ToolCall {
                code,
                assistant_text,
            } => {
                let output_tokens = token_count(&assistant_text) + token_count(&code);
                let record = RequestRecord {
                    kind: RequestKind::Main,
                    input_tokens,
                    cached_input_tokens,
                    output_tokens,
                };
                let mut events = Vec::new();
                if !assistant_text.is_empty() {
                    events.push(StreamEvent::TextDelta(assistant_text));
                }
                let args = RunCodeArgs {
                    code,
                    timeout: None,
                };
                let id = make_call_id(call_id);
                events.push(StreamEvent::ToolCallDone { id, args });
                events.push(StreamEvent::Usage(UsageStats {
                    input_tokens,
                    output_tokens: output_tokens.max(1),
                    reasoning_tokens: None,
                    cached_input_tokens,
                }));
                events.push(StreamEvent::Completed {
                    finish_reason: FinishReason::ToolCalls,
                    response_id: None,
                });
                (events, record)
            }
            ScriptedStep::FinalText { text } => {
                let output_tokens = token_count(&text).max(1);
                let record = RequestRecord {
                    kind: RequestKind::Main,
                    input_tokens,
                    cached_input_tokens,
                    output_tokens,
                };
                let events = vec![
                    StreamEvent::TextDelta(text),
                    StreamEvent::Usage(UsageStats {
                        input_tokens,
                        output_tokens,
                        reasoning_tokens: None,
                        cached_input_tokens,
                    }),
                    StreamEvent::Completed {
                        finish_reason: FinishReason::Stop,
                        response_id: None,
                    },
                ];
                (events, record)
            }
        }
    }
}

fn make_call_id(index: u64) -> CallId {
    #[expect(clippy::expect_used, reason = "generated call ids are non-empty")]
    CallId::try_new(format!("call_{index}")).expect("generated call ids are non-empty")
}

struct VecStream {
    events: VecDeque<StreamEvent>,
}

impl EventStream for VecStream {
    fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<StreamEvent>> {
        Poll::Ready(self.events.pop_front())
    }
}

impl LlmClient for CacheAwareFakeLlm {
    fn discover_models(
        &self,
        _request: &ModelDiscoveryRequest,
        _cancel: CancelToken,
    ) -> Pin<
        Box<dyn std::future::Future<Output = Result<Vec<DiscoveredModel>, ProviderError>> + Send>,
    > {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn stream<'a>(
        &'a self,
        request: GenerateRequest,
        _blobs: &'a dyn BlobReader,
        _cancel: CancelToken,
    ) -> Pin<Box<dyn EventStream + 'a>> {
        let (events, record) = self.respond(&request);
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .records
            .push(record);
        Box::pin(VecStream {
            events: events.into(),
        })
    }
}

fn render_request(request: &GenerateRequest) -> String {
    let mut out = String::new();
    out.push_str(&request.system);
    out.push('\n');
    for item in &request.history {
        match item {
            HistoryItem::ProjectInstructions { text } => {
                out.push_str("[project]\n");
                out.push_str(text);
            }
            HistoryItem::User { content } => {
                out.push_str("[user]\n");
                for part in content {
                    match part {
                        UserContentPart::Text { text } => out.push_str(text),
                        UserContentPart::Image(image) => {
                            out.push_str(&format!("[image {}]", image.sha256));
                        }
                    }
                }
            }
            HistoryItem::Assistant {
                content,
                tool_calls,
                ..
            } => {
                out.push_str("[assistant]\n");
                for part in content {
                    match part {
                        AssistantPart::Text { text } => out.push_str(text),
                        AssistantPart::Reasoning { text } => {
                            out.push_str("[reasoning]");
                            out.push_str(text);
                        }
                    }
                }
                for call in tool_calls {
                    out.push_str("[run_code]\n");
                    out.push_str(&call.args.code);
                }
            }
            HistoryItem::ToolResult {
                call_id,
                content,
                suffix_notices,
            } => {
                out.push_str("[tool_result ");
                out.push_str(call_id.as_ref());
                out.push_str("]\n");
                out.push_str(content);
                for notice in suffix_notices {
                    out.push_str(notice);
                }
            }
            HistoryItem::CompactedSummary { tag, text, .. } => {
                out.push_str("[summary]\n");
                out.push_str(tag);
                out.push('\n');
                out.push_str(text);
            }
            HistoryItem::RuntimeNotice { text } => {
                out.push_str("[notice]\n");
                out.push_str(text);
            }
        }
        out.push('\n');
    }
    out
}

fn tokenize(text: &str, chars_per_token: usize) -> Vec<u64> {
    let chars: Vec<char> = text.chars().collect();
    chars
        .chunks(chars_per_token.max(1))
        .map(|chunk| {
            let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
            for character in chunk {
                hash ^= u64::from(*character as u32);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
            hash
        })
        .collect()
}

fn token_count(text: &str) -> u64 {
    let chars = u64::try_from(text.chars().count()).unwrap_or(u64::MAX);
    chars
        .div_ceil(u64::try_from(CHARS_PER_TOKEN).unwrap_or(1))
        .max(1)
}

#[derive(Debug, Clone, Serialize)]
struct RunReport {
    scenario: String,
    arm: String,
    turn_end_reason: Option<String>,
    passed: bool,
    hidden_result: Option<String>,
    main_requests: u32,
    summarizer_requests: u32,
    main_input_tokens: u64,
    summarizer_input_tokens: u64,
    summarizer_cached_input_tokens: Option<u64>,
    summarizer_output_tokens: u64,
    summarizer_event_count: u32,
    summarizer_event_input_tokens: u64,
    summarizer_event_output_tokens: u64,
    summarizer_event_cached_input_tokens: Option<u64>,
    summarizer_event_duration_ms: u64,
    input_tokens: u64,
    cached_input_tokens: Option<u64>,
    output_tokens: u64,
    logged_usage_requests: u32,
    logged_input_tokens: u64,
    logged_cached_input_tokens: Option<u64>,
    compaction_events: u32,
    summary_events: u32,
    prune_events: u32,
    chars_freed: u64,
    recall_calls: u32,
    chain_resets: u32,
    runtime_resets: u32,
    retries: u32,
    request_failures: u32,
    latency_ms: u64,
    cost_uncached_equivalents: CostTable,
}

#[derive(Debug, Clone, Copy, Serialize)]
struct CostTable {
    r001_out3: f64,
    r010_out3: f64,
    r050_out3: f64,
}

fn cost(records: &[RequestRecord], r: f64, output_multiplier: f64) -> f64 {
    records
        .iter()
        .map(|record| {
            let cached = record.cached_input_tokens.unwrap_or(0);
            let uncached = record.input_tokens.saturating_sub(cached);
            uncached as f64 + cached as f64 * r + record.output_tokens as f64 * output_multiplier
        })
        .sum()
}

#[expect(
    clippy::print_stdout,
    reason = "prints the deterministic experiment report"
)]
async fn run_case(
    arm: Arm,
    scenario: Scenario,
    overflow_limit: Option<u64>,
    telemetry: TelemetryMode,
) -> HarnessResult<RunReport> {
    let options = HarnessOptions {
        context_window: NonZeroU64::new(CONTEXT_WINDOW).unwrap_or(NonZeroU64::MIN),
        ..HarnessOptions::default()
    };
    let mut environment = HarnessEnvironment::new(options).await?;
    environment.config.agent.output_limit_tokens =
        NonZeroU64::new(OUTPUT_LIMIT).unwrap_or(NonZeroU64::MIN);
    environment.config.validate()?;
    std::fs::write(environment.workspace.join("secret.txt"), MARKER)?;
    let fake = Arc::new({
        let fake = CacheAwareFakeLlm::new(build_script(arm, scenario), telemetry);
        match overflow_limit {
            Some(limit) => fake.with_overflow_limit(limit),
            None => fake,
        }
    });
    let mut actor_config = environment.actor_config();
    actor_config.llm = Arc::clone(&fake) as Arc<dyn LlmClient>;
    let actor = SessionActor::new(actor_config)?;
    let harness = environment.into_actor_harness(actor);
    let start = Instant::now();
    let _ = harness
        .send_message(scenario.user_prompt(), Vec::new())
        .await?;
    let latency_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    harness.assert_gap_free()?;
    let events = harness.events()?;
    let hidden_result = std::fs::read_to_string(harness.environment().workspace.join("result.txt"))
        .ok()
        .map(|text| text.trim().to_owned());
    harness.close().await?;
    let records = fake.records();
    let main_records: Vec<&RequestRecord> = records
        .iter()
        .filter(|record| record.kind == RequestKind::Main)
        .collect();
    let summarizer_records: Vec<&RequestRecord> = records
        .iter()
        .filter(|record| record.kind == RequestKind::Summarizer)
        .collect();
    let main_input_tokens = main_records.iter().map(|record| record.input_tokens).sum();
    let summarizer_input_tokens = summarizer_records
        .iter()
        .map(|record| record.input_tokens)
        .sum();
    let summarizer_cached_input_tokens = if summarizer_records
        .iter()
        .all(|record| record.cached_input_tokens.is_some())
    {
        Some(
            summarizer_records
                .iter()
                .filter_map(|record| record.cached_input_tokens)
                .sum(),
        )
    } else {
        None
    };
    let summarizer_output_tokens = summarizer_records
        .iter()
        .map(|record| record.output_tokens)
        .sum();
    let input_tokens = records.iter().map(|record| record.input_tokens).sum();
    let output_tokens = records.iter().map(|record| record.output_tokens).sum();
    let cached_input_tokens = if records
        .iter()
        .all(|record| record.cached_input_tokens.is_some())
    {
        Some(
            records
                .iter()
                .filter_map(|record| record.cached_input_tokens)
                .sum(),
        )
    } else {
        None
    };
    let mut logged_usage_requests = 0u32;
    let mut logged_input_tokens = 0u64;
    let mut logged_cached_input_tokens = 0u64;
    let mut logged_cache_complete = true;
    let mut compaction_events = 0u32;
    let mut summarizer_event_count = 0u32;
    let mut summarizer_event_input_tokens = 0u64;
    let mut summarizer_event_output_tokens = 0u64;
    let mut summarizer_event_cached_input_tokens = 0u64;
    let mut summarizer_event_cache_complete = true;
    let mut summarizer_event_duration_ms = 0u64;
    let mut summary_events = 0u32;
    let mut prune_events = 0u32;
    let mut chars_freed = 0u64;
    let mut recall_calls = 0u32;
    let mut chain_resets = 0u32;
    let mut runtime_resets = 0u32;
    let mut retries = 0u32;
    let mut request_failures = 0u32;
    let mut turn_end_reason = None;
    for envelope in &events {
        match &envelope.event {
            SessionEvent::Usage {
                input_tokens,
                cached_input_tokens,
                ..
            } => {
                logged_usage_requests += 1;
                logged_input_tokens += input_tokens;
                match cached_input_tokens {
                    Some(cached) => logged_cached_input_tokens += cached,
                    None => logged_cache_complete = false,
                }
            }
            SessionEvent::CompactionStart { .. } => {
                compaction_events += 1;
            }
            SessionEvent::CompactionSummary {
                chars_freed: freed, ..
            } => {
                summary_events += 1;
                chars_freed += freed.unwrap_or(0);
            }
            SessionEvent::CompactionSummarizer {
                usage, duration, ..
            } => {
                summarizer_event_count += 1;
                summarizer_event_duration_ms +=
                    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
                if let Some(usage) = usage {
                    summarizer_event_input_tokens += usage.input_tokens;
                    summarizer_event_output_tokens += usage.output_tokens;
                    match usage.cached_input_tokens {
                        Some(cached) => summarizer_event_cached_input_tokens += cached,
                        None => summarizer_event_cache_complete = false,
                    }
                } else {
                    summarizer_event_cache_complete = false;
                }
            }
            SessionEvent::CompactionPrune { .. } => prune_events += 1,
            SessionEvent::ToolCall {
                payload: ToolCallPayload::HostTool { call, .. },
                ..
            } => {
                if matches!(call, HostToolCall::ContextRecall(_)) {
                    recall_calls += 1;
                }
            }
            SessionEvent::ResponseChainReset { .. } => chain_resets += 1,
            SessionEvent::RuntimeReset { .. } => runtime_resets += 1,
            SessionEvent::RequestRetry { .. } => retries += 1,
            SessionEvent::RequestFailed { .. } => request_failures += 1,
            SessionEvent::TurnEnd { reason, .. } => turn_end_reason = Some(*reason),
            _ => {}
        }
    }
    let turn_end_reason = turn_end_reason.map(|reason| format!("{reason:?}"));
    let passed = hidden_result.as_deref() == Some(MARKER)
        && matches!(
            events
                .iter()
                .rev()
                .find_map(|envelope| match &envelope.event {
                    SessionEvent::TurnEnd { reason, .. } => Some(*reason),
                    _ => None,
                }),
            Some(TurnEndReason::Complete)
        );
    let report = RunReport {
        scenario: scenario.label().to_owned(),
        arm: arm.label().to_owned(),
        turn_end_reason,
        passed,
        hidden_result,
        main_requests: u32::try_from(main_records.len()).unwrap_or(u32::MAX),
        summarizer_requests: u32::try_from(summarizer_records.len()).unwrap_or(u32::MAX),
        main_input_tokens,
        summarizer_input_tokens,
        summarizer_cached_input_tokens,
        summarizer_output_tokens,
        summarizer_event_count,
        summarizer_event_input_tokens,
        summarizer_event_output_tokens,
        summarizer_event_cached_input_tokens: summarizer_event_cache_complete
            .then_some(summarizer_event_cached_input_tokens),
        summarizer_event_duration_ms,
        input_tokens,
        cached_input_tokens,
        output_tokens,
        logged_usage_requests,
        logged_input_tokens,
        logged_cached_input_tokens: logged_cache_complete.then_some(logged_cached_input_tokens),
        compaction_events,
        summary_events,
        prune_events,
        chars_freed,
        recall_calls,
        chain_resets,
        runtime_resets,
        retries,
        request_failures,
        latency_ms,
        cost_uncached_equivalents: CostTable {
            r001_out3: cost(&records, 0.01, 3.0),
            r010_out3: cost(&records, 0.10, 3.0),
            r050_out3: cost(&records, 0.50, 3.0),
        },
    };
    println!(
        "REPORT {}",
        serde_json::to_string(&report).unwrap_or_default()
    );
    Ok(report)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matched_compaction_arms_report_cost_and_cache_behavior() -> HarnessResult<()> {
    let mut reports = Vec::new();
    for scenario in Scenario::ALL {
        for arm in Arm::ALL {
            reports.push(run_case(arm, scenario, None, TelemetryMode::Reported).await?);
        }
    }
    let find = |scenario: Scenario, arm: Arm| -> &RunReport {
        reports
            .iter()
            .find(|report| report.scenario == scenario.label() && report.arm == arm.label())
            .unwrap()
    };
    for report in &reports {
        assert!(report.passed, "hidden result check failed: {report:?}");
    }
    for scenario in Scenario::ALL {
        let baseline = find(scenario, Arm::NoCompaction);
        let selfcompact = find(scenario, Arm::SelfCompact);
        let mask = find(scenario, Arm::MaskRecall);
        let cascade = find(scenario, Arm::MaskThenSummarize);
        assert_eq!(baseline.summary_events, 0);
        assert_eq!(baseline.prune_events, 0);
        assert_eq!(selfcompact.summary_events, 1);
        assert_eq!(selfcompact.prune_events, 0);
        assert_eq!(mask.summary_events, 0);
        assert!(mask.prune_events >= 1);
        assert_eq!(mask.recall_calls, 1);
        assert_eq!(cascade.summary_events, 1);
        assert_eq!(cascade.prune_events, mask.prune_events);
        assert_eq!(
            selfcompact.logged_usage_requests, selfcompact.main_requests,
            "main request usage must be logged"
        );
        assert_eq!(selfcompact.logged_input_tokens, selfcompact.input_tokens);
        assert_eq!(selfcompact.summarizer_requests, 0);
        assert_eq!(selfcompact.summarizer_event_count, 0);
        assert_eq!(selfcompact.main_input_tokens, selfcompact.input_tokens);
        assert_eq!(
            selfcompact.logged_cached_input_tokens,
            selfcompact.cached_input_tokens
        );
        assert!(
            selfcompact.cached_input_tokens.unwrap_or(0) < selfcompact.input_tokens,
            "cache telemetry must be reported"
        );
        match scenario {
            Scenario::NearFinished => {
                assert!(
                    selfcompact.cost_uncached_equivalents.r010_out3
                        > baseline.cost_uncached_equivalents.r010_out3,
                    "near-finished compaction should cost more at r=0.10: {selfcompact:?} vs {baseline:?}"
                );
            }
            Scenario::LongContinuation => {
                assert!(
                    selfcompact.cost_uncached_equivalents.r010_out3
                        < baseline.cost_uncached_equivalents.r010_out3,
                    "long continuation compaction should save at r=0.10: {selfcompact:?} vs {baseline:?}"
                );
            }
            Scenario::RepeatedCorrections => {
                assert!(
                    selfcompact.summary_events == 1 && mask.recall_calls == 1,
                    "correction scenario must exercise both summary and recall paths"
                );
            }
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overflow_complete_compaction_usage_is_recorded() -> HarnessResult<()> {
    let report = run_case(
        Arm::NoCompaction,
        Scenario::LongContinuation,
        Some(30_000),
        TelemetryMode::Reported,
    )
    .await?;
    assert!(report.passed, "overflow recovery must finish the task");
    assert!(
        report.request_failures >= 1,
        "the deterministic provider must have produced a context overflow"
    );
    assert!(
        report.summarizer_requests >= 1,
        "overflow recovery must call the complete-compaction summarizer"
    );
    assert_eq!(
        report.logged_usage_requests + report.request_failures,
        report.main_requests,
        "only completed main-loop attempts have logged usage events"
    );
    assert!(report.summarizer_input_tokens > 0);
    assert_eq!(report.summarizer_event_count, report.summarizer_requests);
    assert_eq!(
        report.summarizer_event_input_tokens, report.summarizer_input_tokens,
        "compaction/summarizer must record the summarizer input tokens"
    );
    assert_eq!(
        report.summarizer_event_output_tokens, report.summarizer_output_tokens,
        "compaction/summarizer must record the summarizer output tokens"
    );
    assert_eq!(
        report.summarizer_event_cached_input_tokens,
        report.summarizer_cached_input_tokens
    );
    assert!(
        report.logged_input_tokens + report.summarizer_event_input_tokens <= report.input_tokens,
        "provider total input includes failed-attempt input in addition to logged usage"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_and_zero_cache_telemetry_are_distinguished() -> HarnessResult<()> {
    let zero = run_case(
        Arm::NoCompaction,
        Scenario::NearFinished,
        None,
        TelemetryMode::Zero,
    )
    .await?;
    assert_eq!(zero.cached_input_tokens, Some(0));
    assert_eq!(zero.logged_cached_input_tokens, Some(0));
    let missing = run_case(
        Arm::NoCompaction,
        Scenario::NearFinished,
        None,
        TelemetryMode::Missing,
    )
    .await?;
    assert_eq!(missing.cached_input_tokens, None);
    assert_eq!(missing.logged_cached_input_tokens, None);
    Ok(())
}
