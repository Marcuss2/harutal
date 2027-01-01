//! Deterministic session transcript export over append-only JSONL logs (segmented and legacy).
//!
//! Loads session history through `JsonlLog::read_full_history_context_prefix`, expands active
//! `context/checkpoint` embedded events only when source events are absent, deduplicates by `Seq`,
//! and renders typed Markdown or JSON without leaking resolved credentials.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use harutal_core::content::{AssistantPart, UserContentPart};
use harutal_core::events::{
    CompactionStatus, EventEnvelope, SessionEvent, ToolCallPayload, ToolOutcome, ToolResultPayload,
};
use harutal_core::export::{
    ExportFormat, ExportSessionRequest, ExportSessionResponse, ExportToolCallPayload,
    ExportTurnSummary, ExportedSession, SESSION_EXPORT_SCHEMA_VERSION, SessionExportDocument,
    SessionExportTotals, TranscriptEntry, TranscriptItem,
};
use harutal_core::ids::{MillisTimestamp, Seq, SessionId, TurnId};
use harutal_core::llm::UsageStats;
use harutal_core::redactor::SecretRedactor;
use harutal_core::subagent::SubagentName;
use jiff::Timestamp;
use serde::Serialize;

use crate::fs::{SessionDir, StoreError};
use crate::jsonl::JsonlLog;

mod redact;

/// Builds a complete deterministic export response for `req` from `sessions_root`.
///
/// Sessions live at `sessions_root/<session-id>/events.jsonl`. The requested session is always
/// `sessions[0]` in the JSON document; when `req.include_children` is `true`, descendant RLM child
/// sessions belonging to the requested root tree follow in deterministic lineage order.
///
/// # Errors
///
/// Returns [`StoreError`] active-log or header read errors for the requested session, or
/// [`StoreError::Serialize`] if JSON serialization fails. Missing or corrupt sealed segments never
/// fail the export: they produce a visible notice and an active-checkpoint fallback.
pub fn export_session(
    sessions_root: &Path,
    req: &ExportSessionRequest,
    redactor: &SecretRedactor,
) -> Result<ExportSessionResponse, StoreError> {
    let root_dir = SessionDir::for_session(sessions_root, &req.session_id);
    if !root_dir.events_path().is_file() {
        return Err(StoreError::Io {
            path: root_dir.events_path(),
            source: std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "session events.jsonl not found",
            ),
        });
    }

    let mut root_candidate = SessionCandidate {
        session_id: req.session_id,
        dir: root_dir,
        created_at: Timestamp::UNIX_EPOCH,
        depth: 0,
        name: None,
        parent_session_id: None,
    };
    let log = JsonlLog::for_session(&root_candidate.dir);
    let root_header = log.read_header()?;
    root_candidate.created_at = root_header.created_at;
    root_candidate.parent_session_id = root_header
        .lineage()
        .map(|lineage| lineage.parent_session_id);

    let mut candidates_to_export = vec![root_candidate];
    let mut child_load_notes = Vec::new();
    if req.include_children {
        let root_tree_id = root_header
            .lineage()
            .map_or(req.session_id, |lineage| lineage.root_session_id);
        let scan = scan_tree_candidates(sessions_root, root_tree_id);
        child_load_notes.extend(scan.unreadable_notes);
        let requested_is_tree_root = root_header.lineage().is_none();
        let mut descendants: Vec<&SessionCandidate> = scan
            .candidates
            .values()
            .filter(|candidate| {
                if candidate.session_id == req.session_id {
                    return false;
                }
                if requested_is_tree_root {
                    true
                } else {
                    is_descendant_of(candidate.session_id, req.session_id, &scan.candidates)
                }
            })
            .collect();
        descendants.sort_by_key(|candidate| {
            (
                candidate.depth,
                candidate.name.clone(),
                candidate.created_at,
                candidate.session_id,
            )
        });
        for candidate in descendants {
            candidates_to_export.push(candidate.clone());
        }
    }

    let mut exported_sessions = Vec::with_capacity(candidates_to_export.len());
    for candidate in &candidates_to_export {
        match build_exported_session(candidate) {
            Ok(exported) => exported_sessions.push(exported),
            Err(error) if candidate.session_id != req.session_id => {
                child_load_notes.push(format!(
                    "Descendant session {} could not be exported: {error}",
                    candidate.session_id
                ));
            }
            Err(error) => return Err(error),
        }
    }

    let multi_session = exported_sessions.len() > 1;
    let mut all_notices: Vec<String> = Vec::new();
    for session in &exported_sessions {
        if let Some(notice) = &session.notice {
            if multi_session {
                all_notices.push(format!("Session {}: {notice}", session.session_id));
            } else {
                all_notices.push(notice.clone());
            }
        }
    }
    all_notices.extend(child_load_notes);
    let combined_notice = if all_notices.is_empty() {
        None
    } else {
        Some(all_notices.join("\n"))
    };

    let mut document = SessionExportDocument {
        version: SESSION_EXPORT_SCHEMA_VERSION,
        session_id: req.session_id,
        include_children: req.include_children,
        notice: combined_notice,
        sessions: exported_sessions,
    };
    redact::redact_document(&mut document, redactor);

    let content = match req.format {
        ExportFormat::Markdown => redactor.redact(&render_markdown(&document)),
        ExportFormat::Json => {
            let mut json =
                serde_json::to_string_pretty(&document).map_err(|error| StoreError::Serialize {
                    reason: format!("failed to serialize export document: {error}"),
                })?;
            json.push('\n');
            json
        }
    };

    Ok(ExportSessionResponse {
        format: req.format,
        content,
        notice: document.notice,
    })
}

#[derive(Debug, Clone)]
struct SessionCandidate {
    session_id: SessionId,
    dir: SessionDir,
    created_at: Timestamp,
    depth: u32,
    name: Option<SubagentName>,
    parent_session_id: Option<SessionId>,
}

struct TreeScanResult {
    candidates: BTreeMap<SessionId, SessionCandidate>,
    unreadable_notes: Vec<String>,
}

fn scan_tree_candidates(sessions_root: &Path, root_tree_id: SessionId) -> TreeScanResult {
    let mut candidates = BTreeMap::new();
    let mut unreadable_notes = Vec::new();
    let Ok(entries) = fs::read_dir(sessions_root) else {
        return TreeScanResult {
            candidates,
            unreadable_notes,
        };
    };
    for entry in entries.filter_map(Result::ok) {
        if !entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
            continue;
        }
        let Ok(session_id) = entry.file_name().to_string_lossy().parse::<SessionId>() else {
            continue;
        };
        let dir = SessionDir::new(entry.path());
        if !dir.events_path().is_file() {
            continue;
        }
        let log = JsonlLog::for_session(&dir);
        let Ok(header) = log.read_header() else {
            unreadable_notes.push(format!(
                "Session {session_id} header could not be read and could not be checked for descendant lineage"
            ));
            continue;
        };
        if header.session_id != session_id {
            continue;
        }
        let Some(lineage) = header.lineage() else {
            continue;
        };
        if lineage.root_session_id != root_tree_id {
            continue;
        }
        candidates.insert(
            session_id,
            SessionCandidate {
                session_id,
                dir,
                created_at: header.created_at,
                depth: lineage.depth.get(),
                name: Some(lineage.name.clone()),
                parent_session_id: Some(lineage.parent_session_id),
            },
        );
    }
    unreadable_notes.sort();
    TreeScanResult {
        candidates,
        unreadable_notes,
    }
}

fn is_descendant_of(
    candidate_id: SessionId,
    ancestor_id: SessionId,
    candidates: &BTreeMap<SessionId, SessionCandidate>,
) -> bool {
    let mut current = candidate_id;
    let mut visited = BTreeSet::new();
    while visited.insert(current) {
        let Some(parent) = candidates
            .get(&current)
            .and_then(|candidate| candidate.parent_session_id)
        else {
            return false;
        };
        if parent == ancestor_id {
            return true;
        }
        if !candidates.contains_key(&parent) {
            return false;
        }
        current = parent;
    }
    false
}

/// Returns the logical sequence of events to export from a context prefix.
///
/// Non-checkpoint top-level events win at their original sequence numbers; checkpoint-embedded
/// events fill only sequence numbers absent from top-level records, so neither sealed+active
/// chains nor checkpoint embeddings are ever double-counted and order is strictly ascending.
fn deduplicated_source_events(events: &[EventEnvelope]) -> BTreeMap<Seq, EventEnvelope> {
    let mut by_seq = BTreeMap::new();
    for envelope in events {
        if !matches!(envelope.event, SessionEvent::ContextCheckpoint { .. }) {
            by_seq.insert(envelope.seq, envelope.clone().with_checksum(None));
        }
    }
    for envelope in events {
        if let SessionEvent::ContextCheckpoint {
            events: embedded, ..
        } = &envelope.event
        {
            for inner in embedded {
                if inner.seq < envelope.seq {
                    by_seq
                        .entry(inner.seq)
                        .or_insert_with(|| inner.clone().with_checksum(None));
                }
            }
        }
    }
    by_seq
}

fn build_exported_session(candidate: &SessionCandidate) -> Result<ExportedSession, StoreError> {
    let log = JsonlLog::for_session(&candidate.dir);
    let context = log.read_full_history_context_prefix()?;
    let by_seq = deduplicated_source_events(&context.prefix.events);
    let first_seq = by_seq.keys().next().copied();
    let last_seq = by_seq.keys().next_back().copied();
    let source_events = u64::try_from(by_seq.len()).unwrap_or(u64::MAX);

    let notice = context.sealed_history_error.map(|error| {
        format!(
            "Sealed session history is missing or corrupt; exported live context from the active \
             checkpoint and active-segment events only. Earlier sealed or shadowed transcript \
             entries may be omitted. Integrity detail: {error}"
        )
    });

    let header = context.prefix.header;
    let lineage = header.lineage().cloned();
    let parent_session_id = lineage
        .as_ref()
        .map(|lineage| lineage.parent_session_id)
        .or(candidate.parent_session_id);

    let mut totals = SessionExportTotals {
        source_events,
        entries: 0,
        turns: 0,
        user_messages: 0,
        assistant_messages: 0,
        tool_calls: 0,
        tool_results: 0,
        compaction_summaries: 0,
        runtime_resets: 0,
        usage: UsageStats::default(),
    };
    let mut items = Vec::new();
    let mut turns: Vec<ExportTurnSummary> = Vec::new();
    let mut turn_indices: BTreeMap<TurnId, usize> = BTreeMap::new();
    let mut active_turn: Option<TurnId> = None;
    let mut title_from_events: Option<Option<String>> = None;

    for envelope in by_seq.values() {
        match &envelope.event {
            SessionEvent::TurnStart { turn_id } => {
                active_turn = Some(*turn_id);
                if let Some(index) = turn_indices.get(turn_id).copied() {
                    turns[index].start_seq = envelope.seq;
                } else {
                    let index = turns.len();
                    turns.push(ExportTurnSummary {
                        turn_id: *turn_id,
                        start_seq: envelope.seq,
                        end_seq: None,
                        reason: None,
                        usage: UsageStats::default(),
                    });
                    turn_indices.insert(*turn_id, index);
                }
            }
            SessionEvent::TurnEnd { turn_id, reason } => {
                if let Some(index) = turn_indices.get(turn_id).copied() {
                    turns[index].end_seq = Some(envelope.seq);
                    turns[index].reason = Some(*reason);
                } else {
                    let index = turns.len();
                    turns.push(ExportTurnSummary {
                        turn_id: *turn_id,
                        start_seq: envelope.seq,
                        end_seq: Some(envelope.seq),
                        reason: Some(*reason),
                        usage: UsageStats::default(),
                    });
                    turn_indices.insert(*turn_id, index);
                }
                if active_turn == Some(*turn_id) {
                    active_turn = None;
                }
            }
            SessionEvent::Usage {
                input_tokens,
                output_tokens,
                reasoning_tokens,
                cached_input_tokens,
                ..
            } => {
                let usage = UsageStats {
                    input_tokens: *input_tokens,
                    output_tokens: *output_tokens,
                    reasoning_tokens: *reasoning_tokens,
                    cached_input_tokens: *cached_input_tokens,
                };
                totals.usage = totals.usage.saturating_add(usage);
                if let Some(turn_id) = active_turn
                    && let Some(index) = turn_indices.get(&turn_id).copied()
                {
                    turns[index].usage = turns[index].usage.saturating_add(usage);
                }
            }
            SessionEvent::SessionRenamed { title } => {
                title_from_events = Some(if title.is_empty() {
                    None
                } else {
                    Some(title.clone())
                });
            }
            _ => {}
        }

        if let Some(item) = map_transcript_item(&envelope.event) {
            match &item {
                TranscriptItem::UserMessage { .. } => {
                    totals.user_messages = totals.user_messages.saturating_add(1);
                }
                TranscriptItem::AssistantMessage { .. } => {
                    totals.assistant_messages = totals.assistant_messages.saturating_add(1);
                }
                TranscriptItem::ToolCall { .. } => {
                    totals.tool_calls = totals.tool_calls.saturating_add(1);
                }
                TranscriptItem::ToolResult { .. } => {
                    totals.tool_results = totals.tool_results.saturating_add(1);
                }
                TranscriptItem::CompactionSummary { .. } => {
                    totals.compaction_summaries = totals.compaction_summaries.saturating_add(1);
                }
                TranscriptItem::RuntimeReset { .. } => {
                    totals.runtime_resets = totals.runtime_resets.saturating_add(1);
                }
                _ => {}
            }
            items.push(TranscriptEntry {
                seq: envelope.seq,
                timestamp: MillisTimestamp::new(envelope.ts),
                item,
            });
        }
    }

    turns.sort_by_key(|turn| turn.start_seq);
    totals.turns = u32::try_from(turns.len()).unwrap_or(u32::MAX);
    totals.entries = u32::try_from(items.len()).unwrap_or(u32::MAX);

    let title = match title_from_events {
        Some(title) => title,
        None => candidate.dir.read_title().ok().flatten(),
    };

    Ok(ExportedSession {
        session_id: header.session_id,
        parent_session_id,
        lineage,
        title,
        created_at: MillisTimestamp::new(header.created_at),
        workspace: header.workspace,
        app_version: header.app_version,
        notice,
        first_seq,
        last_seq,
        totals,
        turns,
        items,
    })
}

fn map_transcript_item(event: &SessionEvent) -> Option<TranscriptItem> {
    match event {
        SessionEvent::TurnStart { turn_id } => {
            Some(TranscriptItem::TurnStart { turn_id: *turn_id })
        }
        SessionEvent::TurnEnd { turn_id, reason } => Some(TranscriptItem::TurnEnd {
            turn_id: *turn_id,
            reason: *reason,
        }),
        SessionEvent::SessionRenamed { title } => Some(TranscriptItem::SessionRenamed {
            title: title.clone(),
        }),
        SessionEvent::UserMessage { turn_id, content } => Some(TranscriptItem::UserMessage {
            turn_id: *turn_id,
            content: content.clone(),
        }),
        SessionEvent::AssistantMessage {
            turn_id,
            step_id,
            content,
            ..
        } => Some(TranscriptItem::AssistantMessage {
            turn_id: *turn_id,
            step_id: *step_id,
            content: content.clone(),
        }),
        SessionEvent::ToolCall {
            call_id,
            turn_id,
            step_id,
            payload,
        } => {
            let payload = match payload {
                ToolCallPayload::RunCode(args) => ExportToolCallPayload::RunCode(args.clone()),
                ToolCallPayload::HostTool {
                    parent_call_id,
                    call,
                } => ExportToolCallPayload::HostTool {
                    parent_call_id: parent_call_id.clone(),
                    call: Box::new(call.clone()),
                },
            };
            Some(TranscriptItem::ToolCall {
                call_id: call_id.clone(),
                turn_id: *turn_id,
                step_id: *step_id,
                payload,
            })
        }
        SessionEvent::ToolResult {
            call_id,
            outcome,
            duration,
        } => Some(TranscriptItem::ToolResult {
            call_id: call_id.clone(),
            outcome: Box::new(outcome.clone()),
            duration: *duration,
        }),
        SessionEvent::ProgramOutput {
            call_id,
            stream,
            text,
        } => Some(TranscriptItem::ProgramOutput {
            call_id: call_id.clone(),
            stream: *stream,
            text: text.clone(),
        }),
        SessionEvent::ProgramEnd {
            call_id,
            outcome,
            duration,
        } => Some(TranscriptItem::ProgramEnd {
            call_id: call_id.clone(),
            outcome: outcome.clone(),
            duration: *duration,
        }),
        SessionEvent::RuntimeReset { reason } => {
            Some(TranscriptItem::RuntimeReset { reason: *reason })
        }
        SessionEvent::RuntimeNotice { text } => {
            Some(TranscriptItem::RuntimeNotice { text: text.clone() })
        }
        SessionEvent::CompactionStart {
            compaction_id,
            trigger,
        } => Some(TranscriptItem::CompactionStart {
            compaction_id: *compaction_id,
            trigger: *trigger,
        }),
        SessionEvent::CompactionSummary {
            compaction_id,
            block_range,
            anchor_seq,
            shadowed_seqs,
            text,
            chars,
            chars_freed,
            model,
        } => Some(TranscriptItem::CompactionSummary {
            compaction_id: *compaction_id,
            block_range: *block_range,
            anchor_seq: *anchor_seq,
            shadowed_seqs: shadowed_seqs.clone(),
            text: text.clone(),
            chars: *chars,
            chars_freed: *chars_freed,
            model: model.clone(),
        }),
        SessionEvent::CompactionEnd {
            compaction_id,
            status,
        } => Some(TranscriptItem::CompactionEnd {
            compaction_id: *compaction_id,
            status: status.clone(),
        }),
        SessionEvent::ApprovalRequested {
            approval_id,
            call_id,
            call,
            reason,
            ..
        } => Some(TranscriptItem::ApprovalRequested {
            approval_id: *approval_id,
            call_id: call_id.clone(),
            call: Box::new(call.clone()),
            reason: reason.clone(),
        }),
        SessionEvent::ApprovalDecided {
            approval_id,
            decision,
            decided_by,
        } => Some(TranscriptItem::ApprovalDecided {
            approval_id: *approval_id,
            decision: *decision,
            decided_by: *decided_by,
        }),
        SessionEvent::SubagentSpawned {
            child_session_id,
            lineage,
            provider,
            model,
            reasoning,
            seed,
            permission_mode,
            ..
        } => Some(TranscriptItem::SubagentSpawned {
            child_session_id: *child_session_id,
            lineage: lineage.clone(),
            provider: provider.clone(),
            model: model.clone(),
            reasoning: reasoning.clone(),
            seed: *seed,
            permission_mode: *permission_mode,
        }),
        SessionEvent::SubagentSettled {
            child_session_id,
            name,
            status,
            usage,
            duration,
            diff_summary,
            ..
        } => Some(TranscriptItem::SubagentSettled {
            child_session_id: *child_session_id,
            name: name.clone(),
            status: *status,
            usage: *usage,
            duration: *duration,
            diff_summary: diff_summary.clone(),
        }),
        SessionEvent::Usage {
            request_id,
            attempt,
            input_tokens,
            output_tokens,
            reasoning_tokens,
            cached_input_tokens,
        } => Some(TranscriptItem::Usage {
            request_id: *request_id,
            attempt: *attempt,
            usage: UsageStats {
                input_tokens: *input_tokens,
                output_tokens: *output_tokens,
                reasoning_tokens: *reasoning_tokens,
                cached_input_tokens: *cached_input_tokens,
            },
        }),
        SessionEvent::SessionRoute {
            provider,
            model,
            reasoning,
            permission_mode,
        } => Some(TranscriptItem::SessionRoute {
            provider: provider.clone(),
            model: model.clone(),
            reasoning: reasoning.clone(),
            permission_mode: *permission_mode,
        }),
        SessionEvent::SkillSuggested {
            suggestion_id,
            source_session_id,
            snapshot_seq,
            name,
            description,
            blocks,
            collision_note,
        } => Some(TranscriptItem::SkillSuggested {
            suggestion_id: *suggestion_id,
            source_session_id: *source_session_id,
            snapshot_seq: *snapshot_seq,
            name: name.clone(),
            description: description.clone(),
            blocks: blocks.clone(),
            collision_note: collision_note.clone(),
        }),
        SessionEvent::Diagnostic(diagnostic) => Some(TranscriptItem::Diagnostic {
            diagnostic: diagnostic.clone(),
        }),
        _ => None,
    }
}

/// Renders `document` deterministically as Markdown (without applying secret redaction itself).
///
/// [`export_session`] already applies the host redactor before rendering; this pure renderer is
/// exposed for callers that construct or transform a typed `SessionExportDocument`.
#[must_use]
pub fn render_markdown(document: &SessionExportDocument) -> String {
    let mut out = String::new();
    out.push_str("# Harutal session transcript\n\n");
    out.push_str(&format!(
        "- Requested session: `{}`\n- Include children: `{}`\n- Sessions included: {}\n\n",
        document.session_id,
        document.include_children,
        document.sessions.len()
    ));
    if let Some(notice) = &document.notice {
        push_blockquote(&mut out, "Warning", notice);
        out.push('\n');
    }

    if document.sessions.len() > 1 {
        out.push_str("## Session tree\n\n");
        let root_id = document.sessions[0].session_id;
        let by_id: BTreeMap<SessionId, &ExportedSession> = document
            .sessions
            .iter()
            .map(|session| (session.session_id, session))
            .collect();
        let mut children_by_parent: BTreeMap<SessionId, Vec<&ExportedSession>> = BTreeMap::new();
        for session in &document.sessions[1..] {
            let parent_id = session
                .parent_session_id
                .filter(|parent| *parent != session.session_id && by_id.contains_key(parent))
                .unwrap_or(root_id);
            children_by_parent
                .entry(parent_id)
                .or_default()
                .push(session);
        }
        for siblings in children_by_parent.values_mut() {
            siblings.sort_by_key(|session| {
                let name = session.lineage.as_ref().map(|lineage| lineage.name.clone());
                (name, session.created_at, session.session_id)
            });
        }
        let mut visited = BTreeSet::new();
        render_session_tree_dfs(
            &mut out,
            &document.sessions[0],
            0,
            &children_by_parent,
            &mut visited,
        );
        out.push('\n');
    }

    for session in &document.sessions {
        render_session_markdown(&mut out, session);
    }
    out
}

fn render_session_tree_dfs(
    out: &mut String,
    session: &ExportedSession,
    indent_depth: usize,
    children_by_parent: &BTreeMap<SessionId, Vec<&ExportedSession>>,
    visited: &mut BTreeSet<SessionId>,
) {
    if !visited.insert(session.session_id) {
        return;
    }
    let indent = "  ".repeat(indent_depth);
    let label = session.lineage.as_ref().map_or_else(
        || session.session_id.to_string(),
        |lineage| format!("{} (`{}`)", lineage.name, session.session_id),
    );
    out.push_str(&format!("{indent}- {label}\n"));
    if let Some(children) = children_by_parent.get(&session.session_id) {
        for child in children {
            render_session_tree_dfs(out, child, indent_depth + 1, children_by_parent, visited);
        }
    }
}

fn render_session_markdown(out: &mut String, session: &ExportedSession) {
    out.push_str(&format!("## Session `{}`\n\n", session.session_id));
    out.push_str(&format!("- Session ID: `{}`\n", session.session_id));
    match session.parent_session_id {
        Some(parent) => out.push_str(&format!("- Parent session: `{parent}`\n")),
        None => out.push_str("- Parent session: none (root)\n"),
    }
    if let Some(lineage) = &session.lineage {
        out.push_str(&format!(
            "- Subagent name: `{}`\n- Lineage depth: `{}`\n- Root session: `{}`\n",
            lineage.name,
            lineage.depth.get(),
            lineage.root_session_id
        ));
        if let Some(role) = &lineage.role {
            let role_text: &str = role.as_ref();
            out.push_str(&format!("- Subagent role: {role_text}\n"));
        }
    }
    if let Some(title) = &session.title {
        out.push_str(&format!("- Title: {title}\n"));
    }
    let workspace_display = session.workspace.display();
    out.push_str(&format!(
        "- Created at: `{created_at}`\n- Workspace: `{workspace_display}`\n- App version: `{app_version}`\n",
        created_at = session.created_at,
        app_version = session.app_version,
    ));
    match (session.first_seq, session.last_seq) {
        (Some(first), Some(last)) => {
            out.push_str(&format!("- Sequence range: `{first}`–`{last}`\n"));
        }
        _ => out.push_str("- Sequence range: empty\n"),
    }
    out.push('\n');

    if let Some(notice) = &session.notice {
        push_blockquote(out, "Session warning", notice);
        out.push('\n');
    }

    out.push_str("### Session totals\n\n");
    let t = &session.totals;
    out.push_str(&format!(
        "- Source events: {}\n\
         - Transcript items: {}\n\
         - Turns: {}\n\
         - User messages: {}\n\
         - Assistant messages: {}\n\
         - Tool calls: {}\n\
         - Tool results: {}\n\
         - Compaction summaries: {}\n\
         - Runtime resets: {}\n",
        t.source_events,
        t.entries,
        t.turns,
        t.user_messages,
        t.assistant_messages,
        t.tool_calls,
        t.tool_results,
        t.compaction_summaries,
        t.runtime_resets
    ));
    out.push_str(&format!("- Token usage: {}\n\n", format_usage(&t.usage)));

    out.push_str("### Turn totals\n\n");
    if session.turns.is_empty() {
        out.push_str("No turns recorded.\n\n");
    } else {
        for turn in &session.turns {
            let span = match turn.end_seq {
                Some(end) => format!("seq {}–{end}", turn.start_seq),
                None => format!("seq {}", turn.start_seq),
            };
            let reason = turn
                .reason
                .map_or_else(|| "unfinished".to_owned(), |reason| enum_label(&reason));
            out.push_str(&format!(
                "- Turn `{}` ({span}): reason `{reason}`; {}\n",
                turn.turn_id,
                format_usage(&turn.usage)
            ));
        }
        out.push('\n');
    }

    out.push_str("### Transcript\n\n");
    if session.items.is_empty() {
        out.push_str("No transcript items recorded.\n\n");
        return;
    }
    for entry in &session.items {
        render_item_markdown(out, entry);
    }
}

fn render_item_markdown(out: &mut String, entry: &TranscriptEntry) {
    let label = item_label(&entry.item);
    out.push_str(&format!(
        "#### {label} (seq {}, {})\n\n",
        entry.seq, entry.timestamp
    ));
    match &entry.item {
        TranscriptItem::TurnStart { turn_id } => {
            out.push_str(&format!("Turn `{turn_id}` started.\n\n"));
        }
        TranscriptItem::TurnEnd { turn_id, reason } => {
            out.push_str(&format!(
                "Turn `{turn_id}` ended with reason `{}`.\n\n",
                enum_label(reason)
            ));
        }
        TranscriptItem::SessionRenamed { title } => {
            if title.is_empty() {
                out.push_str("Session title cleared (restored derived title).\n\n");
            } else {
                out.push_str(&format!("Session renamed to: {title}\n\n"));
            }
        }
        TranscriptItem::UserMessage { turn_id, content } => {
            out.push_str(&format!("Turn `{turn_id}`.\n\n"));
            push_user_parts(out, content);
        }
        TranscriptItem::AssistantMessage {
            turn_id,
            step_id,
            content,
        } => {
            out.push_str(&format!("Turn `{turn_id}`, step `{step_id}`.\n\n"));
            push_assistant_parts(out, content);
        }
        TranscriptItem::ToolCall {
            call_id, payload, ..
        } => match payload {
            ExportToolCallPayload::RunCode(args) => {
                out.push_str(&format!("Outer `run_code` call `{call_id}`:\n\n"));
                push_fenced(out, "python", &args.code);
            }
            ExportToolCallPayload::HostTool {
                parent_call_id,
                call,
            } => {
                out.push_str(&format!(
                    "Host tool `{}` (`{call_id}`, parent `{parent_call_id}`):\n\n",
                    call.tool_name()
                ));
                push_fenced(out, "json", &pretty_json(call));
            }
        },
        TranscriptItem::ToolResult {
            call_id,
            outcome,
            duration,
        } => {
            out.push_str(&format!(
                "Result for `{call_id}` ({} ms):\n\n",
                duration.as_millis()
            ));
            match outcome.as_ref() {
                ToolOutcome::Ok(ToolResultPayload::RunCode { text }) => {
                    push_fenced(out, "text", text);
                }
                ToolOutcome::Ok(ToolResultPayload::HostTool(output)) => {
                    push_fenced(out, "json", &pretty_json(output));
                }
                ToolOutcome::Err(error) => {
                    out.push_str(&format!("Tool error: {error}\n\n"));
                    push_fenced(out, "json", &pretty_json(error));
                }
            }
        }
        TranscriptItem::ProgramOutput {
            call_id,
            stream,
            text,
        } => {
            out.push_str(&format!(
                "Output for `{call_id}` on `{}`:\n\n",
                enum_label(stream)
            ));
            push_fenced(out, "text", text);
        }
        TranscriptItem::ProgramEnd {
            call_id,
            outcome,
            duration,
        } => {
            out.push_str(&format!(
                "Program `{call_id}` ended ({} ms):\n\n",
                duration.as_millis()
            ));
            push_fenced(out, "json", &pretty_json(outcome));
        }
        TranscriptItem::RuntimeReset { reason } => {
            out.push_str(&format!(
                "Python worker state was reset: reason `{}`.\n\n",
                enum_label(reason)
            ));
        }
        TranscriptItem::RuntimeNotice { text } => {
            out.push_str(text);
            out.push_str("\n\n");
        }
        TranscriptItem::CompactionStart {
            compaction_id,
            trigger,
        } => {
            out.push_str(&format!(
                "Compaction `{compaction_id}` started (trigger `{}`).\n\n",
                enum_label(trigger)
            ));
        }
        TranscriptItem::CompactionSummary {
            compaction_id,
            block_range,
            anchor_seq,
            shadowed_seqs,
            text,
            chars,
            chars_freed,
            model,
        } => {
            out.push_str(&format!(
                "- Compaction: `{compaction_id}`\n\
                 - Block range: `{}`–`{}`\n\
                 - Anchor seq: `{anchor_seq}`\n\
                 - Shadowed sequences: {}\n\
                 - Characters: `{chars}`\n",
                block_range.from,
                block_range.to,
                shadowed_seqs.len(),
            ));
            if let Some(chars_freed) = chars_freed {
                out.push_str(&format!("- Characters freed: `{chars_freed}`\n"));
            }
            if let Some(model) = model {
                out.push_str(&format!("- Model: `{model}`\n"));
            }
            out.push('\n');
            push_fenced(out, "markdown", text);
        }
        TranscriptItem::CompactionEnd {
            compaction_id,
            status,
        } => {
            out.push_str(&format!("Compaction `{compaction_id}` finished: "));
            match status {
                CompactionStatus::Ok => out.push_str("`ok`.\n\n"),
                CompactionStatus::Cancelled => out.push_str("`cancelled`.\n\n"),
                CompactionStatus::Failed { error } => {
                    out.push_str(&format!("`failed` ({error}).\n\n"));
                }
            }
        }
        TranscriptItem::ApprovalRequested {
            approval_id,
            call_id,
            call,
            reason,
        } => {
            out.push_str(&format!(
                "Approval `{approval_id}` requested for host call `{call_id}`.\n\n"
            ));
            if let Some(reason) = reason {
                out.push_str(&format!("Reason: {reason}\n\n"));
            }
            push_fenced(out, "json", &pretty_json(call));
        }
        TranscriptItem::ApprovalDecided {
            approval_id,
            decision,
            decided_by,
        } => {
            out.push_str(&format!(
                "Approval `{approval_id}` decided as `{}` by `{}`.\n\n",
                enum_label(decision),
                enum_label(decided_by)
            ));
        }
        TranscriptItem::SubagentSpawned {
            child_session_id,
            lineage,
            provider,
            model,
            ..
        } => {
            out.push_str(&format!(
                "Subagent `{}` (`{child_session_id}`, parent `{}`, depth `{}`, root `{}`) spawned on `{provider}/{model}`.\n\n",
                lineage.name, lineage.parent_session_id, lineage.depth.get(), lineage.root_session_id
            ));
        }
        TranscriptItem::SubagentSettled {
            child_session_id,
            name,
            status,
            usage,
            duration,
            ..
        } => {
            out.push_str(&format!(
                "Subagent `{name}` (`{child_session_id}`) settled with status `{}` in {} ms; {}.\n\n",
                enum_label(status),
                duration.as_millis(),
                format_usage(usage)
            ));
        }
        TranscriptItem::Usage {
            request_id,
            attempt,
            usage,
        } => {
            out.push_str(&format!(
                "Request `{request_id}` (attempt {attempt}): {}.\n\n",
                format_usage(usage)
            ));
        }
        TranscriptItem::SessionRoute {
            provider,
            model,
            reasoning,
            permission_mode,
        } => {
            let reasoning = reasoning
                .as_ref()
                .map_or_else(|| "default".to_owned(), |level| level.as_ref().to_owned());
            out.push_str(&format!(
                "Active route: provider `{provider}`, model `{model}`, reasoning `{reasoning}`, permission mode `{}`.\n\n",
                permission_mode.as_str()
            ));
        }
        TranscriptItem::SkillSuggested {
            name,
            description,
            blocks,
            ..
        } => {
            let ranges: Vec<String> = blocks
                .iter()
                .map(|range| format!("{}..={}", range.from, range.to))
                .collect();
            out.push_str(&format!(
                "Skill suggestion `{name}`: {description} (cited blocks: {}).\n\n",
                ranges.join(", ")
            ));
        }
        TranscriptItem::Diagnostic { diagnostic } => {
            push_fenced(out, "json", &pretty_json(diagnostic));
        }
    }
}

fn item_label(item: &TranscriptItem) -> &'static str {
    match item {
        TranscriptItem::TurnStart { .. } => "Turn start",
        TranscriptItem::TurnEnd { .. } => "Turn end",
        TranscriptItem::SessionRenamed { .. } => "Session renamed",
        TranscriptItem::UserMessage { .. } => "User message",
        TranscriptItem::AssistantMessage { .. } => "Assistant message",
        TranscriptItem::ToolCall { payload, .. } => match payload {
            ExportToolCallPayload::RunCode(_) => "run_code call",
            ExportToolCallPayload::HostTool { .. } => "Host tool call",
        },
        TranscriptItem::ToolResult { .. } => "Tool result",
        TranscriptItem::ProgramOutput { .. } => "Program output",
        TranscriptItem::ProgramEnd { .. } => "Program end",
        TranscriptItem::RuntimeReset { .. } => "Runtime reset",
        TranscriptItem::RuntimeNotice { .. } => "Runtime notice",
        TranscriptItem::CompactionStart { .. } => "Compaction start",
        TranscriptItem::CompactionSummary { .. } => "Compaction summary",
        TranscriptItem::CompactionEnd { .. } => "Compaction end",
        TranscriptItem::ApprovalRequested { .. } => "Approval requested",
        TranscriptItem::ApprovalDecided { .. } => "Approval decided",
        TranscriptItem::SubagentSpawned { .. } => "Subagent spawned",
        TranscriptItem::SubagentSettled { .. } => "Subagent settled",
        TranscriptItem::Usage { .. } => "Usage",
        TranscriptItem::SessionRoute { .. } => "Session route",
        TranscriptItem::SkillSuggested { .. } => "Skill suggested",
        TranscriptItem::Diagnostic { .. } => "Diagnostic",
    }
}

fn push_user_parts(out: &mut String, content: &[UserContentPart]) {
    for part in content {
        match part {
            UserContentPart::Text { text } => {
                out.push_str(text);
                out.push_str("\n\n");
            }
            UserContentPart::Image(image) => {
                out.push_str(&format!(
                    "- Image attachment: format `{}`, {}x{} px, {} bytes, sha256 `{}`",
                    image.media_type.as_str(),
                    image.width.get(),
                    image.height.get(),
                    image.bytes.get(),
                    image.sha256
                ));
                if let Some(name) = &image.name {
                    out.push_str(&format!(", name `{name}`"));
                }
                out.push('\n');
            }
        }
    }
}

fn push_assistant_parts(out: &mut String, content: &[AssistantPart]) {
    for part in content {
        match part {
            AssistantPart::Text { text } => {
                out.push_str("**Text**\n\n");
                out.push_str(text);
                out.push_str("\n\n");
            }
            AssistantPart::Reasoning { text } => {
                out.push_str("**Reasoning**\n\n");
                out.push_str(text);
                out.push_str("\n\n");
            }
        }
    }
}

fn push_blockquote(out: &mut String, label: &str, text: &str) {
    if text.is_empty() {
        out.push_str(&format!("> **{label}:** (empty)\n"));
        return;
    }
    for (index, line) in text.lines().enumerate() {
        if index == 0 {
            out.push_str(&format!("> **{label}:** {line}\n"));
        } else {
            out.push_str(&format!("> {line}\n"));
        }
    }
}

fn push_fenced(out: &mut String, language: &str, body: &str) {
    let mut max_run = 0usize;
    let mut current_run = 0usize;
    for ch in body.chars() {
        if ch == '`' {
            current_run += 1;
            max_run = max_run.max(current_run);
        } else {
            current_run = 0;
        }
    }
    let fence = "`".repeat(max_run.saturating_add(1).max(3));
    out.push_str(&fence);
    out.push_str(language);
    out.push('\n');
    out.push_str(body);
    if !body.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&fence);
    out.push_str("\n\n");
}

fn format_usage(usage: &UsageStats) -> String {
    let reasoning = usage
        .reasoning_tokens
        .map_or_else(|| "n/a".to_owned(), |value| value.to_string());
    let cached = usage
        .cached_input_tokens
        .map_or_else(|| "n/a".to_owned(), |value| value.to_string());
    format!(
        "input={} tokens, output={} tokens, reasoning={reasoning} tokens, cached input={cached} tokens, total={} tokens",
        usage.input_tokens,
        usage.output_tokens,
        usage.total_tokens()
    )
}

fn enum_label<T: Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_owned())
}

fn pretty_json<T: Serialize + std::fmt::Debug>(value: &T) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| format!("{value:?}"))
}

#[cfg(test)]
mod tests;
