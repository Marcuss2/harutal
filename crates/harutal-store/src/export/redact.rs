//! Structural in-place secret redaction for typed session export documents.
//!
//! Mutates only free-form text, path, diagnostic, and arbitrary payload fields (including
//! `ProgramValue::Map` keys and JSON object keys inside `DataPayloadRef::Inline`), leaving
//! validated identifiers and enum discriminants untouched so JSON serialization and
//! round-trip deserialization can never fail due to a secret matching a schema keyword.

use std::collections::BTreeMap;
use std::path::PathBuf;

use harutal_core::content::{AssistantPart, ProgramValue, UserContentPart};
use harutal_core::error::{
    CompactionError, DiagnosticError, DiagnosticWarning, ImageError, SessionDiagnostic, ToolError,
};
use harutal_core::events::{CompactionStatus, ProgramOutcome, ToolOutcome, ToolResultPayload};
use harutal_core::export::{
    ExportToolCallPayload, ExportedSession, SessionExportDocument, TranscriptItem,
};
use harutal_core::redactor::SecretRedactor;
use harutal_core::subagent::{
    DataPayloadRef, DataShape, MAX_SUBAGENT_ROLE_CHARS, SubagentRole, WorktreeDiffSummary,
};
use harutal_core::tools::{HostToolCall, HostToolOutput};

pub(super) fn redact_document(document: &mut SessionExportDocument, redactor: &SecretRedactor) {
    if redactor.is_empty() {
        return;
    }
    redact_opt(redactor, &mut document.notice);
    for session in &mut document.sessions {
        redact_session(redactor, session);
    }
}

fn redact_session(redactor: &SecretRedactor, session: &mut ExportedSession) {
    redact_opt(redactor, &mut session.title);
    redact_path(redactor, &mut session.workspace);
    redact_opt(redactor, &mut session.notice);
    if let Some(lineage) = &mut session.lineage
        && let Some(role) = &mut lineage.role
    {
        redact_subagent_role(redactor, role);
    }
    for entry in &mut session.items {
        redact_item(redactor, &mut entry.item);
    }
}

fn redact_item(redactor: &SecretRedactor, item: &mut TranscriptItem) {
    match item {
        TranscriptItem::TurnStart { .. }
        | TranscriptItem::TurnEnd { .. }
        | TranscriptItem::RuntimeReset { .. }
        | TranscriptItem::CompactionStart { .. }
        | TranscriptItem::ApprovalDecided { .. }
        | TranscriptItem::Usage { .. }
        | TranscriptItem::SessionRoute { .. } => {}
        TranscriptItem::SessionRenamed { title } => redact_str(redactor, title),
        TranscriptItem::UserMessage { content, .. } => {
            for part in content {
                match part {
                    UserContentPart::Text { text } => redact_str(redactor, text),
                    UserContentPart::Image(image) => redact_opt(redactor, &mut image.name),
                }
            }
        }
        TranscriptItem::AssistantMessage { content, .. } => {
            for part in content {
                match part {
                    AssistantPart::Text { text } | AssistantPart::Reasoning { text } => {
                        redact_str(redactor, text);
                    }
                }
            }
        }
        TranscriptItem::ToolCall { payload, .. } => match payload {
            ExportToolCallPayload::RunCode(args) => redact_str(redactor, &mut args.code),
            ExportToolCallPayload::HostTool { call, .. } => redact_host_tool_call(redactor, call),
        },
        TranscriptItem::ToolResult { outcome, .. } => match outcome.as_mut() {
            ToolOutcome::Ok(payload) => match payload {
                ToolResultPayload::RunCode { text } => redact_str(redactor, text),
                ToolResultPayload::HostTool(output) => redact_host_tool_output(redactor, output),
            },
            ToolOutcome::Err(error) => redact_tool_error(redactor, error),
        },
        TranscriptItem::ProgramOutput { text, .. }
        | TranscriptItem::RuntimeNotice { text }
        | TranscriptItem::CompactionSummary { text, .. } => redact_str(redactor, text),
        TranscriptItem::ProgramEnd { outcome, .. } => redact_program_outcome(redactor, outcome),
        TranscriptItem::CompactionEnd { status, .. } => {
            if let CompactionStatus::Failed { error } = status {
                redact_str(redactor, error);
            }
        }
        TranscriptItem::ApprovalRequested { call, reason, .. } => {
            redact_host_tool_call(redactor, call);
            redact_opt(redactor, reason);
        }
        TranscriptItem::SubagentSpawned { lineage, .. } => {
            if let Some(role) = &mut lineage.role {
                redact_subagent_role(redactor, role);
            }
        }
        TranscriptItem::SubagentSettled { diff_summary, .. } => {
            if let Some(summary) = diff_summary {
                redact_worktree_diff_summary(redactor, summary);
            }
        }
        TranscriptItem::SkillSuggested {
            description,
            collision_note,
            ..
        } => {
            let mut text = description.to_string();
            redact_str(redactor, &mut text);
            if let Ok(redacted) = harutal_core::skills::SkillDescription::try_new(text) {
                *description = redacted;
            }
            if let Some(note) = collision_note {
                redact_str(redactor, note);
            }
        }
        TranscriptItem::Diagnostic { diagnostic } => redact_diagnostic(redactor, diagnostic),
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

fn redact_path(redactor: &SecretRedactor, path: &mut PathBuf) {
    let original = path.to_string_lossy();
    let redacted = redactor.redact(original.as_ref());
    if redacted != original {
        *path = PathBuf::from(redacted);
    }
}

fn redact_subagent_role(redactor: &SecretRedactor, role: &mut SubagentRole) {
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
            let mut redacted_map = BTreeMap::new();
            for (mut key, mut item) in entries {
                redact_str(redactor, &mut key);
                redact_program_value(redactor, &mut item);
                redacted_map.insert(key, item);
            }
            *map = redacted_map;
        }
        ProgramValue::Null
        | ProgramValue::Bool(_)
        | ProgramValue::Int(_)
        | ProgramValue::Float(_) => {}
    }
}

fn redact_json_value(redactor: &SecretRedactor, value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(text) => redact_str(redactor, text),
        serde_json::Value::Array(items) => {
            for item in items {
                redact_json_value(redactor, item);
            }
        }
        serde_json::Value::Object(map) => {
            let entries = std::mem::take(map);
            for (mut key, mut item) in entries {
                redact_str(redactor, &mut key);
                redact_json_value(redactor, &mut item);
                map.insert(key, item);
            }
        }
        _ => {}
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
            if let Some(range) = &mut stats.range {
                for block in &mut range.blocks {
                    redact_str(redactor, &mut block.preview);
                }
            }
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
        HostToolOutput::AgentsCancel(_) | HostToolOutput::SwarmPost(_) => {}
        HostToolOutput::SwarmRead(output) => {
            for post in &mut output.posts {
                redact_str(redactor, &mut post.body);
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
        HostToolOutput::AgentsListAgents(output) => {
            for agent in &mut output.agents {
                redact_opt(redactor, &mut agent.model);
                if let Some(role) = &mut agent.role {
                    redact_subagent_role(redactor, role);
                }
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
    }
}

fn redact_data_payload_ref(redactor: &SecretRedactor, payload: &mut DataPayloadRef) {
    match payload {
        DataPayloadRef::Inline(inline) => {
            inline.map_value(|value| redact_json_value(redactor, value));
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

fn redact_worktree_diff_summary(redactor: &SecretRedactor, summary: &mut WorktreeDiffSummary) {
    for path in &mut summary.paths {
        redact_path(redactor, path);
    }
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
        ToolError::Compaction(error) => match error {
            CompactionError::Noop { reason } | CompactionError::InvalidRange { reason } => {
                redact_str(redactor, reason);
            }
            CompactionError::UnknownBlock { block_id } => redact_str(redactor, block_id),
            CompactionError::PartialSummaryOverlap { .. }
            | CompactionError::ProtectedBoundary { .. }
            | CompactionError::SummaryNotSmaller { .. }
            | CompactionError::SummaryTooLarge { .. } => {}
        },
    }
}

fn redact_diagnostic(redactor: &SecretRedactor, diagnostic: &mut SessionDiagnostic) {
    match diagnostic {
        SessionDiagnostic::Warning(warning) => match warning {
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
        },
        SessionDiagnostic::Error(error) => match error {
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
        },
    }
}
