//! Central host redaction pass over session events and UI events.
//!
//! Every `SessionEvent` appended by the session actor is passed through the shared
//! [`SecretRedactor`] before it reaches the durable sink or the UI event buffer. The pass is
//! structural: identifiers, sequence numbers, digests, and provider origin identity are left
//! untouched so replay and projection semantics stay intact, while all content, diagnostic,
//! path, payload, and opaque JSON string fields are scrubbed.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use harutal_core::compaction::ContextStats;
use harutal_core::content::{AssistantPart, ProgramValue, UserContentPart};
use harutal_core::error::{
    CompactionError, DiagnosticError, DiagnosticWarning, ImageError, SessionDiagnostic, ToolError,
};
use harutal_core::events::{
    CompactionStatus, ProgramOutcome, PruneAction, SessionEvent, ToolCallPayload, ToolOutcome,
    ToolResultPayload,
};
use harutal_core::llm::ProviderErrorSummary;
use harutal_core::memory::{
    MemoryEntry, MemoryKey, MemoryManifest, MemoryOp, MemoryReminder, MemorySessionCommit,
    MemorySessionRejected, MemorySessionSnapshot, total_bytes,
};
use harutal_core::policy::SessionGrantKey;
use harutal_core::redactor::SecretRedactor;
use harutal_core::subagent::{
    DataPayloadRef, DataShape, MAX_SUBAGENT_ROLE_CHARS, SubagentRole, WorktreeDiffSummary,
};
use harutal_core::tools::{HostToolCall, HostToolOutput};

use crate::protocol::UiEvent;

/// Shared, replaceable redactor handle used by the actor sink and turn loop.
pub(crate) type SharedRedactor = Arc<Mutex<SecretRedactor>>;

/// Creates a shared redactor handle.
pub(crate) fn shared_redactor(redactor: SecretRedactor) -> SharedRedactor {
    Arc::new(Mutex::new(redactor))
}

/// Replaces the redactor behind a shared handle after settings rebuild.
pub(crate) fn replace_redactor(shared: &SharedRedactor, redactor: SecretRedactor) {
    let mut guard = shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *guard = redactor;
}

/// Redacts one event through a shared redactor handle.
pub(crate) fn redact_event(shared: &SharedRedactor, event: &SessionEvent) -> SessionEvent {
    let guard = shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut redacted = event.clone();
    redact_event_in_place(&mut redacted, &guard);
    redacted
}

/// Redacts a batch of events through a shared redactor handle.
pub(crate) fn redact_events(shared: &SharedRedactor, events: &[SessionEvent]) -> Vec<SessionEvent> {
    let guard = shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    events
        .iter()
        .map(|event| {
            let mut redacted = event.clone();
            redact_event_in_place(&mut redacted, &guard);
            redacted
        })
        .collect()
}

/// Redacts one UI event through a shared redactor handle.
pub(crate) fn redact_ui_event(shared: &SharedRedactor, event: UiEvent) -> UiEvent {
    let guard = shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    redact_ui_event_in_place(event, &guard)
}

fn redact_ui_event_in_place(mut redacted: UiEvent, redactor: &SecretRedactor) -> UiEvent {
    if redactor.is_empty() {
        return redacted;
    }
    match &mut redacted {
        UiEvent::StreamDelta { text, .. } => redact_str(redactor, text),
        UiEvent::EventAppended(envelope) => redact_event_in_place(&mut envelope.event, redactor),
        UiEvent::Error(message)
        | UiEvent::Warning(message)
        | UiEvent::CommandError { message, .. } => redact_str(redactor, message),
        UiEvent::RetryScheduled { error, .. } => redact_provider_error_summary(redactor, error),
        UiEvent::ApprovalRequired { .. }
        | UiEvent::ApprovalDecided { .. }
        | UiEvent::StatusChanged(_)
        | UiEvent::CompactionProgress { .. } => {}
    }
    redacted
}

fn redact_event_in_place(event: &mut SessionEvent, redactor: &SecretRedactor) {
    if redactor.is_empty() {
        return;
    }
    match event {
        SessionEvent::SystemMessage { text, .. }
        | SessionEvent::SessionRenamed { title: text }
        | SessionEvent::ProgramStart { code: text, .. }
        | SessionEvent::ProgramOutput { text, .. }
        | SessionEvent::BlockCompleted { preview: text, .. }
        | SessionEvent::CompactionReminder { message: text, .. }
        | SessionEvent::RuntimeNotice { text } => redact_str(redactor, text),
        SessionEvent::InstructionsSnapshot { files, text, .. } => {
            for file in files {
                redact_path(redactor, file);
            }
            redact_str(redactor, text);
        }
        SessionEvent::TurnStart { .. }
        | SessionEvent::TurnEnd { .. }
        | SessionEvent::RequestHeader { .. }
        | SessionEvent::ModelSwitch { .. }
        | SessionEvent::RequestAttempt { .. }
        | SessionEvent::Usage { .. }
        | SessionEvent::ResponseChain { .. }
        | SessionEvent::ResponseChainReset { .. }
        | SessionEvent::RuntimeReset { .. }
        | SessionEvent::ApprovalDecided { .. }
        | SessionEvent::CompactionStart { .. }
        | SessionEvent::CompactionSummarizer { .. }
        | SessionEvent::CompactionViolation { .. }
        | SessionEvent::SourceReattach { .. }
        | SessionEvent::SessionRoute { .. } => {}
        SessionEvent::UserMessage { content, .. } => {
            for part in content {
                redact_user_part(redactor, part);
            }
        }
        SessionEvent::AssistantMessage {
            content,
            provider_items,
            ..
        } => {
            for part in content {
                redact_assistant_part(redactor, part);
            }
            for item in provider_items {
                redact_json(redactor, &mut item.payload.0);
            }
        }
        SessionEvent::RequestRetry { error, .. } | SessionEvent::RequestFailed { error, .. } => {
            redact_provider_error_summary(redactor, error);
        }
        SessionEvent::ToolCall { payload, .. } => redact_tool_call_payload(redactor, payload),
        SessionEvent::ToolResult { outcome, .. } => redact_tool_outcome(redactor, outcome),
        SessionEvent::ProgramEnd { outcome, .. } => redact_program_outcome(redactor, outcome),
        SessionEvent::ApprovalRequested {
            call,
            grant_key,
            reason,
            ..
        } => {
            redact_host_tool_call(redactor, call);
            redact_grant_key(redactor, grant_key);
            if let Some(reason) = reason {
                redact_str(redactor, reason);
            }
        }
        SessionEvent::CompactionPrune { action, .. } => redact_prune_action(redactor, action),
        SessionEvent::MemorySessionCommit(commit) => redact_memory_commit(redactor, commit),
        SessionEvent::MemorySessionSnapshot(snapshot) => {
            redact_memory_snapshot(redactor, snapshot);
        }
        SessionEvent::MemorySessionRejected(rejected) => {
            redact_memory_rejected(redactor, rejected);
        }
        SessionEvent::MemoryReminder(reminder) => redact_memory_reminder(redactor, reminder),
        SessionEvent::CompactionSummary {
            text,
            chars,
            chars_freed,
            ..
        } => {
            let before = u64::try_from(text.chars().count()).unwrap_or(u64::MAX);
            redact_str(redactor, text);
            let after = u64::try_from(text.chars().count()).unwrap_or(u64::MAX);
            if before != after {
                *chars = after;
                if let Some(freed) = chars_freed {
                    *freed = freed.saturating_add(before).saturating_sub(after);
                }
            }
        }
        SessionEvent::CompactionEnd { status, .. } => {
            if let CompactionStatus::Failed { error } = status {
                redact_str(redactor, error);
            }
        }
        SessionEvent::ContextCheckpoint { events, memory, .. } => {
            for event in events {
                redact_event_in_place(&mut event.event, redactor);
            }
            if let Some(snapshot) = memory {
                redact_memory_snapshot(redactor, snapshot);
            }
        }
        SessionEvent::SubagentSpawned {
            lineage,
            context_ref,
            ..
        } => {
            if let Some(role) = &mut lineage.role {
                redact_subagent_role(redactor, role);
            }
            if let Some(payload) = context_ref {
                redact_data_payload_ref(redactor, payload);
            }
        }
        SessionEvent::SwarmPost { body, .. } => redact_str(redactor, body),
        SessionEvent::SkillSuggested {
            description,
            collision_note,
            ..
        } => {
            let mut text = description.to_string();
            redact_str(redactor, &mut text);
            if let Ok(redacted) = harutal_core::skills::SkillDescription::try_new(text) {
                *description = redacted;
            } else {
                #[expect(
                    clippy::expect_used,
                    reason = "the static redacted placeholder is a valid non-empty skill description"
                )]
                {
                    *description =
                        harutal_core::skills::SkillDescription::try_new("[REDACTED]".to_owned())
                            .expect("static redacted description is valid");
                }
            }
            if let Some(note) = collision_note {
                redact_str(redactor, note);
            }
        }
        SessionEvent::SubagentSettled {
            diff_summary,
            data_ref,
            ..
        } => {
            if let Some(summary) = diff_summary {
                redact_worktree_diff_summary(redactor, summary);
            }
            if let Some(payload) = data_ref {
                redact_data_payload_ref(redactor, payload);
            }
        }
        SessionEvent::Diagnostic(diagnostic) => redact_diagnostic(redactor, diagnostic),
        SessionEvent::Unknown { data, .. } => redact_json(redactor, data),
    }
}

fn redact_skill_description(
    redactor: &SecretRedactor,
    description: &mut harutal_core::skills::SkillDescription,
) {
    let mut text = description.to_string();
    redact_str(redactor, &mut text);
    if let Ok(redacted) = harutal_core::skills::SkillDescription::try_new(text) {
        *description = redacted;
    } else {
        #[expect(
            clippy::expect_used,
            reason = "the static redacted placeholder is a valid non-empty skill description"
        )]
        {
            *description = harutal_core::skills::SkillDescription::try_new("[REDACTED]".to_owned())
                .expect("static redacted description is valid");
        }
    }
}

fn redact_str(redactor: &SecretRedactor, text: &mut String) {
    redactor.redact_in_place(text);
}

fn redact_opt(redactor: &SecretRedactor, text: &mut Option<String>) {
    if let Some(text) = text {
        redact_str(redactor, text);
    }
}

fn redact_subagent_name(
    redactor: &SecretRedactor,
    name: &mut harutal_core::subagent::SubagentName,
) {
    let redacted = redactor.redact(name.as_ref());
    if redacted != name.as_ref()
        && let Ok(replacement) = harutal_core::subagent::SubagentName::try_new(redacted)
    {
        *name = replacement;
    }
}

pub(crate) fn redact_subagent_role(redactor: &SecretRedactor, role: &mut SubagentRole) {
    let redacted = redactor.redact(role.as_ref());
    if redacted == role.as_ref() {
        return;
    }
    let sanitized: String = redacted
        .chars()
        .filter(|ch| !ch.is_control() && !matches!(ch, '\u{2028}' | '\u{2029}'))
        .take(MAX_SUBAGENT_ROLE_CHARS)
        .collect();
    #[expect(
        clippy::expect_used,
        reason = "literal `[REDACTED]` satisfies SubagentRole validation invariants"
    )]
    let replacement = SubagentRole::try_new(sanitized)
        .unwrap_or_else(|_err| SubagentRole::try_new("[REDACTED]").expect("valid redacted role"));
    *role = replacement;
}

fn redact_path(redactor: &SecretRedactor, path: &mut PathBuf) {
    let redacted = redactor.redact(path.to_string_lossy().as_ref());
    if redacted != path.to_string_lossy() {
        *path = PathBuf::from(redacted);
    }
}

fn redact_json(redactor: &SecretRedactor, value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(text) => redact_str(redactor, text),
        serde_json::Value::Array(items) => {
            for item in items {
                redact_json(redactor, item);
            }
        }
        serde_json::Value::Object(map) => {
            for item in map.values_mut() {
                redact_json(redactor, item);
            }
        }
        _ => {}
    }
}

fn redact_user_part(redactor: &SecretRedactor, part: &mut UserContentPart) {
    match part {
        UserContentPart::Text { text } => redact_str(redactor, text),
        UserContentPart::Image(image) => redact_opt(redactor, &mut image.name),
    }
}

fn redact_assistant_part(redactor: &SecretRedactor, part: &mut AssistantPart) {
    match part {
        AssistantPart::Text { text } | AssistantPart::Reasoning { text } => {
            redact_str(redactor, text);
        }
    }
}

fn redact_program_value(redactor: &SecretRedactor, value: &mut ProgramValue) {
    match value {
        ProgramValue::Str(text) => redact_str(redactor, text),
        ProgramValue::List(items) => {
            for item in items {
                redact_program_value(redactor, item);
            }
        }
        ProgramValue::Map(map) => {
            let entries = std::mem::take(map);
            for (mut key, mut item) in entries {
                redact_str(redactor, &mut key);
                redact_program_value(redactor, &mut item);
                map.insert(key, item);
            }
        }
        ProgramValue::Null
        | ProgramValue::Bool(_)
        | ProgramValue::Int(_)
        | ProgramValue::Float(_) => {}
    }
}

fn redact_program_outcome(redactor: &SecretRedactor, outcome: &mut ProgramOutcome) {
    match outcome {
        ProgramOutcome::Ok { value } => {
            if let Some(value) = value {
                redact_program_value(redactor, value);
            }
        }
        ProgramOutcome::Error { message } => redact_str(redactor, message),
        ProgramOutcome::Timeout
        | ProgramOutcome::Abort
        | ProgramOutcome::OutputLimit
        | ProgramOutcome::WorkerExit { .. } => {}
    }
}

fn redact_tool_call_payload(redactor: &SecretRedactor, payload: &mut ToolCallPayload) {
    match payload {
        ToolCallPayload::RunCode(args) => redact_str(redactor, &mut args.code),
        ToolCallPayload::HostTool { call, .. } => redact_host_tool_call(redactor, call),
    }
}

fn redact_host_tool_call(redactor: &SecretRedactor, call: &mut HostToolCall) {
    match call {
        HostToolCall::FsRead(args) => redact_str(redactor, &mut args.path),
        HostToolCall::FsList(args) => redact_opt(redactor, &mut args.path),
        HostToolCall::FsGlob(args) => {
            redact_str(redactor, &mut args.pattern);
            redact_opt(redactor, &mut args.path);
        }
        HostToolCall::FsGrep(args) => {
            redact_str(redactor, &mut args.pattern);
            redact_opt(redactor, &mut args.path);
            if let Some(paths) = &mut args.paths {
                for path in paths {
                    redact_str(redactor, path);
                }
            }
            redact_opt(redactor, &mut args.glob);
        }
        HostToolCall::FsWrite(args) => {
            redact_str(redactor, &mut args.path);
            redact_str(redactor, &mut args.content);
        }
        HostToolCall::FsEdit(args) => {
            redact_str(redactor, &mut args.path);
            redact_opt(redactor, &mut args.old_string);
            redact_opt(redactor, &mut args.new_string);
            if let Some(edits) = &mut args.edits {
                for edit in edits {
                    redact_str(redactor, &mut edit.old_string);
                    redact_str(redactor, &mut edit.new_string);
                }
            }
        }
        HostToolCall::ShellExec(args) => {
            redact_str(redactor, &mut args.command);
            redact_opt(redactor, &mut args.cwd);
        }
        HostToolCall::GitDiff(args) => {
            redact_opt(redactor, &mut args.base);
            redact_opt(redactor, &mut args.target);
            if let Some(paths) = &mut args.paths {
                for path in paths {
                    redact_str(redactor, path);
                }
            }
        }
        HostToolCall::GitLog(args) => {
            redact_opt(redactor, &mut args.rev);
            redact_opt(redactor, &mut args.path);
        }
        HostToolCall::GitShow(args) => {
            redact_opt(redactor, &mut args.rev);
            redact_opt(redactor, &mut args.path);
        }
        HostToolCall::ContextStats(_)
        | HostToolCall::ContextRecall(_)
        | HostToolCall::ContextSource(_)
        | HostToolCall::AgentsGetResult(_)
        | HostToolCall::AgentsCancel(_)
        | HostToolCall::AgentsListModels(_)
        | HostToolCall::AgentsListAgents(_)
        | HostToolCall::SwarmRead(_)
        | HostToolCall::SkillsLoad(_)
        | HostToolCall::GitStatus(_) => {}
        HostToolCall::SwarmPost(args) => redact_str(redactor, &mut args.body),
        HostToolCall::ContextCompact(args) => {
            if let Some(ranges) = &mut args.ranges {
                for range in ranges {
                    redact_opt(redactor, &mut range.summary);
                }
            }
        }
        HostToolCall::AgentsSpawnRlm(args) => {
            redact_str(redactor, &mut args.prompt);
            if let Some(role) = &mut args.role {
                redact_subagent_role(redactor, role);
            }
            if let Some(context) = &mut args.context {
                redact_data_payload_ref(redactor, context);
            }
        }
        HostToolCall::AgentsSetResult(args) => {
            redact_data_payload_ref(redactor, &mut args.value);
        }
        HostToolCall::SkillsSuggest(args) => {
            redact_skill_description(redactor, &mut args.description);
        }
        HostToolCall::AstSearch(args) => {
            redact_str(redactor, &mut args.pattern);
            redact_opt(redactor, &mut args.path);
            if let Some(paths) = &mut args.paths {
                for path in paths {
                    redact_str(redactor, path);
                }
            }
        }
        HostToolCall::AstReplace(args) => {
            redact_str(redactor, &mut args.pattern);
            redact_str(redactor, &mut args.rewrite);
            redact_opt(redactor, &mut args.path);
            if let Some(paths) = &mut args.paths {
                for path in paths {
                    redact_str(redactor, path);
                }
            }
        }
    }
}

fn redact_tool_outcome(redactor: &SecretRedactor, outcome: &mut ToolOutcome) {
    match outcome {
        ToolOutcome::Ok(payload) => redact_tool_result_payload(redactor, payload),
        ToolOutcome::Err(error) => redact_tool_error(redactor, error),
    }
}

fn redact_tool_result_payload(redactor: &SecretRedactor, payload: &mut ToolResultPayload) {
    match payload {
        ToolResultPayload::RunCode { text } => redact_str(redactor, text),
        ToolResultPayload::HostTool(output) => redact_host_tool_output(redactor, output),
    }
}

fn redact_host_tool_output(redactor: &SecretRedactor, output: &mut HostToolOutput) {
    match output {
        HostToolOutput::FsRead(output) => redact_str(redactor, &mut output.content),
        HostToolOutput::FsList(output) => {
            for entry in &mut output.entries {
                redact_str(redactor, &mut entry.name);
            }
        }
        HostToolOutput::FsGlob(output) => {
            for path in &mut output.paths {
                redact_str(redactor, path);
            }
        }
        HostToolOutput::FsGrep(output) => {
            for matched in &mut output.matches {
                redact_str(redactor, &mut matched.path);
                redact_str(redactor, &mut matched.text);
                if let Some(lines) = &mut matched.before {
                    for line in lines {
                        redact_str(redactor, line);
                    }
                }
                if let Some(lines) = &mut matched.after {
                    for line in lines {
                        redact_str(redactor, line);
                    }
                }
            }
        }
        HostToolOutput::GitStatus(output) => {
            redact_opt(redactor, &mut output.branch);
            for entry in &mut output.staged {
                redact_str(redactor, &mut entry.path);
            }
            for entry in &mut output.unstaged {
                redact_str(redactor, &mut entry.path);
            }
            for path in &mut output.untracked {
                redact_str(redactor, path);
            }
        }
        HostToolOutput::GitDiff(output) => {
            for file in &mut output.files {
                redact_str(redactor, &mut file.path);
            }
            redact_opt(redactor, &mut output.patch);
        }
        HostToolOutput::AstSearch(output) => {
            for m in &mut output.matches {
                redact_str(redactor, &mut m.path);
                redact_str(redactor, &mut m.text);
                for value in m.metavars.values_mut() {
                    redact_str(redactor, value);
                }
            }
        }
        HostToolOutput::AstReplace(output) => {
            for change in &mut output.changes {
                redact_str(redactor, &mut change.path);
                redact_str(redactor, &mut change.before);
                redact_str(redactor, &mut change.after);
            }
        }
        HostToolOutput::GitLog(output) => {
            for commit in &mut output.commits {
                redact_str(redactor, &mut commit.author);
                redact_str(redactor, &mut commit.subject);
            }
        }
        HostToolOutput::GitShow(output) => {
            redact_str(redactor, &mut output.author);
            redact_str(redactor, &mut output.subject);
            redact_str(redactor, &mut output.body);
            for file in &mut output.files {
                redact_str(redactor, &mut file.path);
            }
            redact_opt(redactor, &mut output.patch);
        }
        HostToolOutput::FsWrite(output) => redact_opt(redactor, &mut output.diff),
        HostToolOutput::FsEdit(output) => redact_str(redactor, &mut output.diff),
        HostToolOutput::ShellExec(output) => {
            redact_str(redactor, &mut output.stdout);
            redact_str(redactor, &mut output.stderr);
        }
        HostToolOutput::ContextStats(stats) | HostToolOutput::ContextCompact(stats) => {
            redact_context_stats(redactor, stats);
        }
        HostToolOutput::ContextRecall(output) => redact_str(redactor, &mut output.text),
        HostToolOutput::ContextSource(output) => redact_str(redactor, &mut output.text),
        HostToolOutput::AgentsSpawnRlm(output) => {
            redact_str(redactor, &mut output.model);
            if let Some(role) = &mut output.role {
                redact_subagent_role(redactor, role);
            }
        }
        HostToolOutput::AgentsGetResult(output) => {
            redact_opt(redactor, &mut output.text);
            if let Some(data) = &mut output.data {
                redact_data_payload_ref(redactor, data);
            }
            if let Some(summary) = &mut output.diff_summary {
                redact_worktree_diff_summary(redactor, summary);
            }
        }
        HostToolOutput::AgentsCancel(_) => {}
        HostToolOutput::SwarmPost(output) => {
            for mention in &mut output.mentions {
                if let harutal_core::subagent::SwarmMention::Agent { name } = mention {
                    redact_subagent_name(redactor, name);
                }
            }
        }
        HostToolOutput::SwarmRead(output) => {
            for post in &mut output.posts {
                redact_str(redactor, &mut post.body);
                if let harutal_core::subagent::SwarmAuthor::Agent { name } = &mut post.author {
                    redact_subagent_name(redactor, name);
                }
                for mention in &mut post.mentions {
                    if let harutal_core::subagent::SwarmMention::Agent { name } = mention {
                        redact_subagent_name(redactor, name);
                    }
                }
            }
        }
        HostToolOutput::AgentsSetResult(output) => {
            redact_data_payload_ref(redactor, &mut output.stored);
        }
        HostToolOutput::AgentsListModels(output) => {
            for model in &mut output.models {
                redact_str(redactor, &mut model.provider);
            }
        }
        HostToolOutput::SkillsLoad(output) => {
            redact_str(redactor, &mut output.detail.body);
            redact_opt(redactor, &mut output.detail.license);
            redact_opt(redactor, &mut output.detail.compatibility);
            redact_opt(redactor, &mut output.detail.allowed_tools);
            redact_skill_description(redactor, &mut output.detail.summary.description);
            for value in output.detail.metadata.values_mut() {
                redact_str(redactor, value);
            }
        }
        HostToolOutput::SkillsSuggest(output) => {
            redact_skill_description(redactor, &mut output.description);
            redact_opt(redactor, &mut output.collision_note);
        }
        HostToolOutput::AgentsListAgents(output) => {
            for agent in &mut output.agents {
                redact_opt(redactor, &mut agent.model);
                if let Some(role) = &mut agent.role {
                    redact_subagent_role(redactor, role);
                }
            }
        }
    }
}

pub(crate) fn redact_data_payload_ref(redactor: &SecretRedactor, payload: &mut DataPayloadRef) {
    match payload {
        DataPayloadRef::Inline(inline) => {
            inline.map_value(|value| redact_memory_value(redactor, value));
        }
        DataPayloadRef::Blob { shape, .. } => {
            if let DataShape::Dict { sample_keys, .. } = shape {
                for key in sample_keys {
                    redact_str(redactor, key);
                }
            }
        }
    }
}

pub(crate) fn redact_worktree_diff_summary(
    redactor: &SecretRedactor,
    summary: &mut WorktreeDiffSummary,
) {
    for path in &mut summary.paths {
        redact_path(redactor, path);
    }
}

fn redact_context_stats(redactor: &SecretRedactor, stats: &mut ContextStats) {
    if let Some(range) = &mut stats.range {
        for block in &mut range.blocks {
            redact_str(redactor, &mut block.preview);
        }
    }
    if let Some(manifest) = &mut stats.memory {
        redact_memory_manifest(redactor, manifest);
    }
}

fn redact_memory_key(redactor: &SecretRedactor, key: &mut MemoryKey) {
    let redacted = redactor.redact(key.as_str());
    if redacted != key.as_str()
        && let Ok(replacement) = MemoryKey::try_new(redacted)
    {
        *key = replacement;
    }
}

pub(crate) fn redact_memory_value(redactor: &SecretRedactor, value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(text) => redact_str(redactor, text),
        serde_json::Value::Array(items) => {
            for item in items {
                redact_memory_value(redactor, item);
            }
        }
        serde_json::Value::Object(map) => {
            let entries = std::mem::take(map);
            for (mut key, mut item) in entries {
                redact_str(redactor, &mut key);
                redact_memory_value(redactor, &mut item);
                map.insert(key, item);
            }
        }
        _ => {}
    }
}

fn redact_memory_entry(redactor: &SecretRedactor, entry: &mut MemoryEntry) {
    redact_memory_key(redactor, &mut entry.key);
    redact_memory_value(redactor, &mut entry.value);
}

fn redact_memory_op(redactor: &SecretRedactor, op: &mut MemoryOp) {
    match op {
        MemoryOp::Set { key, value } => {
            redact_memory_key(redactor, key);
            redact_memory_value(redactor, value);
        }
        MemoryOp::Delete { key } => redact_memory_key(redactor, key),
    }
}

fn redact_memory_commit(redactor: &SecretRedactor, commit: &mut MemorySessionCommit) {
    for op in &mut commit.ops {
        redact_memory_op(redactor, op);
    }
}

fn redact_memory_snapshot(redactor: &SecretRedactor, snapshot: &mut MemorySessionSnapshot) {
    let mut entries: Vec<MemoryEntry> = Vec::with_capacity(snapshot.entries.len());
    for mut entry in std::mem::take(&mut snapshot.entries) {
        redact_memory_entry(redactor, &mut entry);
        if let Some(existing) = entries.iter_mut().find(|item| item.key == entry.key) {
            existing.value = entry.value;
        } else {
            entries.push(entry);
        }
    }
    snapshot.entries = entries;
    let mut updated = std::collections::BTreeMap::new();
    for (mut key, stamp) in std::mem::take(&mut snapshot.updated) {
        redact_memory_key(redactor, &mut key);
        updated.insert(key, stamp);
    }
    snapshot.updated = updated;
    snapshot.keys = u32::try_from(snapshot.entries.len()).unwrap_or(u32::MAX);
    snapshot.bytes = total_bytes(&snapshot.entries);
}

fn redact_memory_rejected(redactor: &SecretRedactor, rejected: &mut MemorySessionRejected) {
    match &mut rejected.reason {
        harutal_core::memory::MemoryRejectReason::NotADict => {}
        harutal_core::memory::MemoryRejectReason::InvalidKey { label, .. } => {
            redact_opt(redactor, label);
        }
        harutal_core::memory::MemoryRejectReason::InvalidValue { key, .. } => {
            redact_memory_key(redactor, key);
        }
        harutal_core::memory::MemoryRejectReason::LimitExceeded { key, .. } => {
            if let Some(key) = key {
                redact_memory_key(redactor, key);
            }
        }
    }
}

fn redact_memory_manifest(redactor: &SecretRedactor, manifest: &mut MemoryManifest) {
    for row in &mut manifest.rows {
        redact_memory_key(redactor, &mut row.key);
    }
}

fn redact_memory_reminder(redactor: &SecretRedactor, reminder: &mut MemoryReminder) {
    for key in &mut reminder.largest {
        redact_memory_key(redactor, key);
    }
    for key in &mut reminder.oldest {
        redact_memory_key(redactor, key);
    }
    redact_str(redactor, &mut reminder.message);
}

fn redact_tool_error(redactor: &SecretRedactor, error: &mut ToolError) {
    match error {
        ToolError::NotText { path, .. } | ToolError::PathEscape { path } => {
            redact_path(redactor, path);
        }
        ToolError::PermissionDenied { reason, .. } | ToolError::SourceUnavailable { reason } => {
            redact_str(redactor, reason);
        }
        ToolError::ApprovalDenied { .. }
        | ToolError::ToolCallLimit { .. }
        | ToolError::BudgetExceeded { .. }
        | ToolError::Cancelled
        | ToolError::Interrupted
        | ToolError::UnknownSource { .. }
        | ToolError::SourceKindMismatch { .. } => {}
        ToolError::Validation { message } | ToolError::Io { message } => {
            redact_str(redactor, message);
        }
        ToolError::Compaction(error) => redact_compaction_error(redactor, error),
    }
}

fn redact_compaction_error(redactor: &SecretRedactor, error: &mut CompactionError) {
    match error {
        CompactionError::Noop { reason } | CompactionError::InvalidRange { reason } => {
            redact_str(redactor, reason);
        }
        CompactionError::UnknownBlock { block_id } => redact_str(redactor, block_id),
        CompactionError::PartialSummaryOverlap { .. }
        | CompactionError::ProtectedBoundary { .. }
        | CompactionError::SummaryNotSmaller { .. }
        | CompactionError::SummaryTooLarge { .. } => {}
    }
}

fn redact_prune_action(redactor: &SecretRedactor, action: &mut PruneAction) {
    match action {
        PruneAction::ToolResultsDropped {
            replacement_text, ..
        } => redact_str(redactor, replacement_text),
        PruneAction::ImagesDropped { replacement } => {
            for part in replacement {
                redact_user_part(redactor, part);
            }
        }
    }
}

fn redact_grant_key(redactor: &SecretRedactor, key: &mut SessionGrantKey) {
    match key {
        SessionGrantKey::ShellExec {
            command,
            resolved_cwd,
        } => {
            redact_str(redactor, command);
            redact_path(redactor, resolved_cwd);
        }
        SessionGrantKey::OutsideWorkspaceRead { canonical_path, .. }
        | SessionGrantKey::OutsideWorkspaceWrite { canonical_path, .. } => {
            redact_path(redactor, canonical_path);
        }
    }
}

fn redact_provider_error_summary(redactor: &SecretRedactor, summary: &mut ProviderErrorSummary) {
    redact_str(redactor, &mut summary.message);
    redact_opt(redactor, &mut summary.provider_request_id);
}

fn redact_diagnostic(redactor: &SecretRedactor, diagnostic: &mut SessionDiagnostic) {
    match diagnostic {
        SessionDiagnostic::Warning(warning) => redact_warning(redactor, warning),
        SessionDiagnostic::Error(error) => redact_diagnostic_error(redactor, error),
    }
}

fn redact_warning(redactor: &SecretRedactor, warning: &mut DiagnosticWarning) {
    match warning {
        DiagnosticWarning::ContextWindowBelowBaseline { .. }
        | DiagnosticWarning::OutputLimitExceedsBudget { .. }
        | DiagnosticWarning::CrashRecoveredBlock { .. } => {}
        DiagnosticWarning::AgentsMdTruncated { file, .. }
        | DiagnosticWarning::AgentsMdInvalidUtf8 { file } => redact_path(redactor, file),
        DiagnosticWarning::ProviderItemsDropped { reason, .. } => redact_str(redactor, reason),
        DiagnosticWarning::CredentialFallback { name, message }
        | DiagnosticWarning::CredentialCleanupFailed { name, message } => {
            redact_str(redactor, name);
            redact_str(redactor, message);
        }
        DiagnosticWarning::RuntimeNotice { message } => redact_str(redactor, message),
    }
}

fn redact_diagnostic_error(redactor: &SecretRedactor, error: &mut DiagnosticError) {
    match error {
        DiagnosticError::Image { error } => {
            if let ImageError::Invalid { reason } = error {
                redact_str(redactor, reason);
            }
        }
        DiagnosticError::Provider { error } => {
            redact_str(redactor, &mut error.message);
            redact_opt(redactor, &mut error.provider_request_id);
        }
        DiagnosticError::Store { message }
        | DiagnosticError::Config { message }
        | DiagnosticError::Runtime { message } => redact_str(redactor, message),
    }
}
