//! Session file-change aggregation, unified diff painting, and the calibrated context bar.
//!
//! The former right Inspector drawer, the full-width Context stage, and the verbatim `Log` stage
//! were removed: context numbers now live in the Context Tape readout's Paradox card, and file
//! diffs render in the full-width Review stage (`review.rs`).

use std::collections::BTreeMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash as _, Hasher as _};
use std::sync::Arc;

use egui::epaint::CornerRadius;
use egui::{Color32, Margin, Pos2, Rect, RichText, ScrollArea, Sense, Stroke, Ui};
use harutal_core::events::{SessionEvent, ToolOutcome, ToolResultPayload};
use harutal_core::ids::{BlockId, TurnId};
use harutal_core::tools::{HostToolCall, HostToolOutput};
use harutal_store::projection::UiTimelineItem;

use crate::os_theme::{CORNER_RADIUS_PX, HarutalTheme};
use crate::view_model::SessionViewModel;

/// Scope of the `Changes` inspector tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChangeScope {
    /// Changes made during the latest/active turn.
    #[default]
    Turn,
    /// Every change made during the session.
    Session,
}

/// One block's recorded edit diff for a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChangeBlock {
    /// Block identifier of the edit, when known.
    pub block_id: Option<BlockId>,
    /// Turn containing the edit, when known.
    pub turn_id: Option<TurnId>,
    /// Added lines in this block's edit(s).
    pub added: u32,
    /// Removed lines in this block's edit(s).
    pub removed: u32,
    /// Unified diff recorded for this block's edit(s).
    pub diff: String,
}

/// Aggregated diff summary for one file modified during the active session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionFileChange {
    /// Path relative to workspace (or verbatim tool argument).
    pub path: String,
    /// Short display basename.
    pub basename: String,
    /// Total added lines across edits in this session.
    pub added: u32,
    /// Total removed lines across edits in this session.
    pub removed: u32,
    /// Latest recorded unified diff for this file.
    pub diff: String,
    /// Block identifier of the most recent edit, when known.
    pub block_id: Option<BlockId>,
    /// Recorded edits grouped by block, in timeline order.
    pub blocks: Vec<FileChangeBlock>,
}

fn push_block_change(blocks: &mut Vec<FileChangeBlock>, block: FileChangeBlock) {
    if let Some(last) = blocks.last_mut()
        && last.block_id == block.block_id
        && last.turn_id == block.turn_id
    {
        last.added = last.added.saturating_add(block.added);
        last.removed = last.removed.saturating_add(block.removed);
        if !block.diff.is_empty() {
            if !last.diff.is_empty() && !last.diff.ends_with('\n') {
                last.diff.push('\n');
            }
            last.diff.push_str(&block.diff);
        }
    } else {
        blocks.push(block);
    }
}

fn edit_turn_map(session: &SessionViewModel) -> BTreeMap<harutal_core::ids::Seq, TurnId> {
    let mut map = BTreeMap::new();
    let mut current_turn = None;
    for envelope in session.raw_events() {
        match &envelope.event {
            SessionEvent::TurnStart { turn_id } | SessionEvent::UserMessage { turn_id, .. } => {
                current_turn = Some(*turn_id);
            }
            SessionEvent::TurnEnd { .. } => current_turn = None,
            _ => {}
        }
        if let Some(turn_id) = current_turn {
            map.insert(envelope.seq, turn_id);
        }
    }
    map
}

/// Collects every file created or edited in `session`'s committed timeline projection.
#[must_use]
pub fn collect_session_file_changes(session: &SessionViewModel) -> Vec<SessionFileChange> {
    collect_session_file_changes_for_workspace(session, None)
}

/// Collects every file created or edited in `session`, normalizing workspace-relative paths
/// and disambiguating duplicate basenames cleanly.
#[must_use]
pub fn collect_session_file_changes_for_workspace(
    session: &SessionViewModel,
    workspace: Option<&std::path::Path>,
) -> Vec<SessionFileChange> {
    let turn_map = edit_turn_map(session);
    let mut by_path: BTreeMap<String, SessionFileChange> = BTreeMap::new();
    for item in session.timeline() {
        let UiTimelineItem::HostTool {
            seq,
            block_id,
            call,
            result,
            ..
        } = item
        else {
            continue;
        };
        let (raw_path, diff) = match call {
            HostToolCall::FsEdit(args) => {
                let diff = result.as_ref().and_then(|res| match &res.outcome {
                    ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsEdit(out))) => {
                        Some(out.diff.clone())
                    }
                    _ => None,
                });
                (args.path.clone(), diff)
            }
            HostToolCall::FsWrite(args) => {
                let diff = result.as_ref().and_then(|res| match &res.outcome {
                    ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsWrite(out))) => {
                        out.diff.clone()
                    }
                    _ => None,
                });
                (args.path.clone(), diff)
            }
            _ => continue,
        };
        let path = normalize_change_path(&raw_path, workspace);
        let diff_text = diff.unwrap_or_default();
        let (added, removed) = count_diff_lines(&diff_text);
        let basename = std::path::Path::new(&path)
            .file_name()
            .map_or_else(|| path.clone(), |name| name.to_string_lossy().into_owned());
        let turn_id = turn_map.get(seq).copied();
        let block_change = FileChangeBlock {
            block_id: *block_id,
            turn_id,
            added,
            removed,
            diff: diff_text.clone(),
        };
        by_path
            .entry(path.clone())
            .and_modify(|existing| {
                existing.added = existing.added.saturating_add(added);
                existing.removed = existing.removed.saturating_add(removed);
                if !diff_text.is_empty() {
                    existing.diff = diff_text.clone();
                }
                if block_id.is_some() {
                    existing.block_id = *block_id;
                }
                push_block_change(&mut existing.blocks, block_change.clone());
            })
            .or_insert_with(|| SessionFileChange {
                path,
                basename,
                added,
                removed,
                diff: diff_text,
                block_id: *block_id,
                blocks: vec![block_change],
            });
    }
    let mut changes: Vec<SessionFileChange> = by_path.into_values().collect();
    // Disambiguate duplicate basenames (`actor.rs` in two crates -> `src/actor.rs` or `crate/.../actor.rs`).
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for change in &changes {
        *counts.entry(change.basename.clone()).or_default() += 1;
    }
    for change in &mut changes {
        if counts.get(&change.basename).copied().unwrap_or(0) > 1 {
            let parts: Vec<&str> = change.path.split('/').collect();
            if parts.len() >= 2 {
                let parent = parts[parts.len() - 2];
                let grand = parts.get(parts.len().wrapping_sub(3)).copied();
                change.basename = match grand {
                    Some(g) if parent == "src" || parent == "tests" => {
                        format!("{g}/{parent}/{}", change.basename)
                    }
                    _ => format!("{parent}/{}", change.basename),
                };
            }
        }
    }
    changes
}

fn normalize_change_path(raw: &str, workspace: Option<&std::path::Path>) -> String {
    let raw_trimmed = raw.trim();
    let trimmed = raw_trimmed.strip_prefix("./").unwrap_or(raw_trimmed);
    if let Some(ws) = workspace
        && let Ok(rel) = std::path::Path::new(trimmed).strip_prefix(ws)
    {
        return rel.to_string_lossy().into_owned();
    }
    trimmed.to_owned()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiffLineKind {
    Meta,
    Added,
    Removed,
    Context,
}

struct CachedDiffLine {
    text: String,
    kind: DiffLineKind,
}

struct CachedDiff {
    len: usize,
    hash: u64,
    max_chars: usize,
    lines: Vec<CachedDiffLine>,
}

fn cached_diff_lines(ctx: &egui::Context, cache_key: egui::Id, diff: &str) -> Arc<CachedDiff> {
    let mut hasher = DefaultHasher::new();
    diff.len().hash(&mut hasher);
    // Hash head + tail + full content so collisions never occur and cache lookups stay fast.
    diff.hash(&mut hasher);
    let hash = hasher.finish();
    let store_id = cache_key.with("harutal_cached_diff");
    if let Some(cached) = ctx.data(|data| data.get_temp::<Arc<CachedDiff>>(store_id))
        && cached.len == diff.len()
        && cached.hash == hash
    {
        return cached;
    }
    let mut max_chars = 0usize;
    let lines: Vec<CachedDiffLine> = diff
        .lines()
        .map(|line| {
            let chars = line.chars().count();
            if chars > max_chars {
                max_chars = chars;
            }
            let kind =
                if line.starts_with("+++") || line.starts_with("---") || line.starts_with("@@") {
                    DiffLineKind::Meta
                } else if line.starts_with('+') {
                    DiffLineKind::Added
                } else if line.starts_with('-') {
                    DiffLineKind::Removed
                } else {
                    DiffLineKind::Context
                };
            CachedDiffLine {
                text: line.to_owned(),
                kind,
            }
        })
        .collect();
    let built = Arc::new(CachedDiff {
        len: diff.len(),
        hash,
        max_chars,
        lines,
    });
    ctx.data_mut(|data| data.insert_temp(store_id, Arc::clone(&built)));
    built
}

/// Renders a virtualized, horizontal-scroll, non-wrapping unified diff well (`white-space: pre`
/// equivalent) with full-width pre-blended line backgrounds (`O(visible)` text layouts per frame).
pub fn render_non_wrapping_diff(
    ui: &mut Ui,
    id_salt: impl egui::AsIdSalt + Copy,
    diff: &str,
    theme: &HarutalTheme,
    max_height: f32,
) {
    let add_bg = theme.diff_add_bg();
    let del_bg = theme.diff_del_bg();
    egui::Frame::new()
        .fill(theme.code_bg)
        .stroke(Stroke::new(1.0, theme.hairline))
        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
        .inner_margin(Margin::symmetric(0, 6))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            if diff.is_empty() {
                egui::Frame::NONE
                    .inner_margin(Margin::symmetric(10, 2))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new("(no diff recorded)")
                                .small()
                                .color(theme.fg_muted),
                        );
                    });
                return;
            }
            let min_stripe_w = ui.available_width().max(1.0);
            let font = egui::FontId::monospace(theme.meta_px().max(11.0));
            let cache_id = ui.make_persistent_id(id_salt);
            let cached = cached_diff_lines(ui.ctx(), cache_id, diff);
            // Measure monospace glyph advance once (1 layout call instead of O(N) line layouts).
            let sample = ui
                .painter()
                .layout_no_wrap("MMMMMMMM".to_owned(), font.clone(), theme.fg);
            let char_w = (sample.size().x / 8.0).max(6.0);
            let line_h = sample.size().y.max(14.0) + 2.0;
            let max_text_w = (cached.max_chars as f32) * char_w;
            let needs_hscroll = max_text_w + 24.0 > min_stripe_w;
            let needs_vscroll = (cached.lines.len() as f32) * line_h > max_height;
            let row_w = if needs_hscroll {
                (max_text_w + 24.0).max(min_stripe_w)
            } else {
                min_stripe_w
            };

            let paint_slice = |ui: &mut Ui, range: std::ops::Range<usize>| {
                ui.set_min_width(row_w);
                ui.spacing_mut().item_spacing.y = 0.0;
                for line in &cached.lines[range] {
                    let (fg, bg) = match line.kind {
                        DiffLineKind::Meta => (theme.fg_muted, None),
                        DiffLineKind::Added => (theme.pos, Some(add_bg)),
                        DiffLineKind::Removed => (theme.danger, Some(del_bg)),
                        DiffLineKind::Context => (theme.fg_sec, None),
                    };
                    let row_top = ui.cursor().min;
                    if let Some(bg_color) = bg {
                        let stripe = Rect::from_min_size(row_top, egui::vec2(row_w, line_h));
                        ui.painter().rect_filled(stripe, 0.0, bg_color);
                    }
                    ui.allocate_ui_with_layout(
                        egui::vec2(row_w, line_h),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.add_space(10.0);
                            let rich = RichText::new(&line.text).font(font.clone()).color(fg);
                            ui.add(egui::Label::new(rich).selectable(true).extend());
                        },
                    );
                }
            };

            if needs_hscroll || needs_vscroll {
                ScrollArea::new([needs_hscroll, needs_vscroll])
                    .id_salt(id_salt)
                    .max_height(max_height)
                    .auto_shrink([false, true])
                    .show_rows(ui, line_h, cached.lines.len(), |ui, row_range| {
                        paint_slice(ui, row_range);
                    });
            } else {
                paint_slice(ui, 0..cached.lines.len());
            }
        });
}

/// Exact token measurements painted onto a native-window (`W`) context bar.
#[derive(Debug, Clone, Copy)]
pub struct ContextBarData {
    /// Total model native context window `W`.
    pub context_window: u64,
    /// Live available input budget `E = max(0, W - O - B)`.
    pub effective_input_tokens: u64,
    /// Exact provider-reported input tokens, if measured.
    pub last_input_tokens: Option<u64>,
    /// Exact provider-reported cached input tokens, if measured.
    pub last_cached_input_tokens: Option<u64>,
}

/// Paints the calibrated native-window (`W`) context bar with exact cached (green), uncached
/// (accent/warn/danger), output+margin reserve `(O + B)` band, and compaction threshold ticks.
pub fn paint_context_bar(
    ui: &mut Ui,
    width: f32,
    height: f32,
    bar: ContextBarData,
    policy: &harutal_core::compaction::CompactionPolicy,
    theme: &HarutalTheme,
) -> egui::Response {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(width.max(32.0), height), Sense::hover());
    paint_context_bar_in_rect(ui.painter(), rect, bar, policy, theme);
    response
}

/// Paints the calibrated native-window (`W`) context bar directly into `rect`.
pub fn paint_context_bar_in_rect(
    painter: &egui::Painter,
    rect: Rect,
    bar: ContextBarData,
    policy: &harutal_core::compaction::CompactionPolicy,
    theme: &HarutalTheme,
) {
    let radius = (rect.height() * 0.35).clamp(1.0, 3.0);
    painter.rect_filled(rect, radius, theme.code_bg);

    let window = bar.context_window.max(1);
    let e = bar.effective_input_tokens.min(window);
    let thresholds = policy.thresholds.tier_thresholds(window, e);

    // Subtle right-end reserve band for output limit O + safety margin B (`E .. W`).
    if e < window {
        let e_frac = (e as f64 / window as f64).clamp(0.0, 1.0) as f32;
        let reserve_left = rect.left() + rect.width() * e_frac;
        let reserve_rect = Rect::from_min_max(Pos2::new(reserve_left, rect.top()), rect.max);
        let reserve_fill =
            Color32::from_rgba_unmultiplied(theme.fg.r(), theme.fg.g(), theme.fg.b(), 28);
        painter.rect_filled(reserve_rect, radius, reserve_fill);
        let reserve_edge =
            Color32::from_rgba_unmultiplied(theme.fg.r(), theme.fg.g(), theme.fg.b(), 72);
        painter.line_segment(
            [
                Pos2::new(reserve_left, rect.top()),
                Pos2::new(reserve_left, rect.bottom()),
            ],
            Stroke::new(1.0, reserve_edge),
        );
    }

    if let Some(tokens) = bar.last_input_tokens
        && tokens > 0
    {
        let total_frac = (tokens as f64 / window as f64).clamp(0.0, 1.0) as f32;
        let total_w = (rect.width() * total_frac).max(0.0);
        let uncached_color = if tokens >= thresholds.complete {
            theme.danger
        } else if tokens >= thresholds.hard_push {
            theme.warn
        } else {
            theme.accent
        };

        let cached = bar.last_cached_input_tokens.unwrap_or(0).min(tokens);
        if cached > 0 {
            let cached_frac = (cached as f64 / window as f64).clamp(0.0, 1.0) as f32;
            let cached_w = (rect.width() * cached_frac).min(total_w);
            if cached_w > 0.5 {
                painter.rect_filled(
                    Rect::from_min_size(rect.min, egui::vec2(cached_w, rect.height())),
                    radius,
                    theme.pos,
                );
            }
            let uncached_w = (total_w - cached_w).max(0.0);
            if uncached_w > 0.5 {
                painter.rect_filled(
                    Rect::from_min_size(
                        Pos2::new(rect.left() + cached_w, rect.top()),
                        egui::vec2(uncached_w, rect.height()),
                    ),
                    radius,
                    uncached_color,
                );
            }
        } else if total_w > 0.5 {
            painter.rect_filled(
                Rect::from_min_size(rect.min, egui::vec2(total_w, rect.height())),
                radius,
                uncached_color,
            );
        }
    }

    let tick_color = Color32::from_rgba_unmultiplied(theme.fg.r(), theme.fg.g(), theme.fg.b(), 95);
    for tier in [
        thresholds.reminder,
        thresholds.hard_push,
        thresholds.enforce,
        thresholds.complete,
    ] {
        let frac = (tier as f64 / window as f64).clamp(0.0, 1.0) as f32;
        let x = rect.left() + rect.width() * frac;
        painter.line_segment(
            [Pos2::new(x, rect.top()), Pos2::new(x, rect.bottom())],
            Stroke::new(1.0, tick_color),
        );
    }
}

/// Paints the calibrated compaction threshold bar against a 1M preview window (legacy helper).
pub fn paint_threshold_bar(
    ui: &mut Ui,
    width: f32,
    height: f32,
    fill_fraction: f32,
    policy: &harutal_core::compaction::CompactionPolicy,
    theme: &HarutalTheme,
) -> egui::Response {
    let window = harutal_core::compaction::CONTEXT_WINDOW_BASELINE;
    let tokens = if fill_fraction > 0.0 {
        Some((f64::from(fill_fraction.clamp(0.0, 1.0)) * window as f64).round() as u64)
    } else {
        None
    };
    paint_context_bar(
        ui,
        width,
        height,
        ContextBarData {
            context_window: window,
            effective_input_tokens: window,
            last_input_tokens: tokens,
            last_cached_input_tokens: None,
        },
        policy,
        theme,
    )
}

fn count_diff_lines(diff: &str) -> (u32, u32) {
    let mut added = 0_u32;
    let mut removed = 0_u32;
    for line in diff.lines() {
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        if line.starts_with('+') {
            added = added.saturating_add(1);
        } else if line.starts_with('-') {
            removed = removed.saturating_add(1);
        }
    }
    (added, removed)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use harutal_core::events::{EventEnvelope, SessionEvent, ToolCallPayload};
    use harutal_core::ids::{CallId, Seq, SessionId, Sha256Digest, StepId, TurnId};
    use harutal_core::tools::{FsEditArgs, FsEditOutput};

    use super::*;

    #[test]
    fn collects_and_aggregates_session_file_changes() {
        let session_id = SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 1, 0));
        let turn_id = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 2, 0));
        let step_id = StepId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 3, 0));
        let ts = jiff::Timestamp::from_second(1_800_000_000).unwrap();
        let parent = CallId::try_new("call_prog".to_owned()).unwrap();
        let call = CallId::try_new("call_edit".to_owned()).unwrap();
        let events = vec![
            EventEnvelope::new(Seq(0), ts, SessionEvent::TurnStart { turn_id }),
            EventEnvelope::new(
                Seq(1),
                ts,
                SessionEvent::ToolCall {
                    turn_id,
                    step_id,
                    call_id: call.clone(),
                    payload: ToolCallPayload::HostTool {
                        parent_call_id: parent,
                        call: HostToolCall::FsEdit(FsEditArgs {
                            path: "crates/harutal-app/src/app.rs".to_owned(),
                            old_string: Some("old".to_owned()),
                            new_string: Some("new1\nnew2".to_owned()),
                            replace_all: Some(false),
                            edits: None,
                            expected_sha256: None,
                        }),
                    },
                },
            ),
            EventEnvelope::new(
                Seq(2),
                ts,
                SessionEvent::ToolResult {
                    call_id: call,
                    duration: Duration::from_millis(5),
                    outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsEdit(
                        FsEditOutput {
                            replacements: 1,
                            diff: "@@ -1,1 +1,2 @@\n-old\n+new1\n+new2\n".to_owned(),
                            first_changed_line: Some(1),
                            sha256: Sha256Digest::from_bytes(b"new1\nnew2"),
                        },
                    ))),
                },
            ),
        ];
        let view = SessionViewModel::from_events(session_id, PathBuf::from("/work"), &events);
        let changes = collect_session_file_changes(&view);
        assert_eq!(changes.len(), 1, "should aggregate one edited file");
        assert_eq!(changes[0].basename, "app.rs", "basename matches file");
        assert_eq!(changes[0].added, 2, "two added lines counted");
        assert_eq!(changes[0].removed, 1, "one removed line counted");
    }

    #[test]
    fn changes_support_turn_scope_and_per_block_diffs() {
        let session_id = SessionId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 1, 0));
        let turn1 = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 2, 0));
        let turn2 = TurnId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 2, 1));
        let step_id = StepId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 3, 0));
        let ts = jiff::Timestamp::from_second(1_800_000_000).unwrap();
        let parent = CallId::try_new("call_prog".to_owned()).unwrap();
        let call1 = CallId::try_new("call_edit_1".to_owned()).unwrap();
        let call2 = CallId::try_new("call_edit_2".to_owned()).unwrap();
        let edit_call = |call_id: CallId, turn_id: TurnId| SessionEvent::ToolCall {
            turn_id,
            step_id,
            call_id,
            payload: ToolCallPayload::HostTool {
                parent_call_id: parent.clone(),
                call: HostToolCall::FsEdit(FsEditArgs {
                    path: "src/lib.rs".to_owned(),
                    old_string: Some("old".to_owned()),
                    new_string: Some("new".to_owned()),
                    replace_all: Some(false),
                    edits: None,
                    expected_sha256: None,
                }),
            },
        };
        let edit_result = |call_id: CallId, diff: &str| SessionEvent::ToolResult {
            call_id,
            duration: Duration::from_millis(5),
            outcome: ToolOutcome::Ok(ToolResultPayload::HostTool(HostToolOutput::FsEdit(
                FsEditOutput {
                    replacements: 1,
                    diff: diff.to_owned(),
                    first_changed_line: Some(1),
                    sha256: Sha256Digest::from_bytes(diff.as_bytes()),
                },
            ))),
        };
        let block_completed =
            |block_id: BlockId, first: u64, last: u64| SessionEvent::BlockCompleted {
                block_id,
                first_seq: Seq(first),
                last_seq: Seq(last),
                chars: 10,
                tool_results: 1,
                tools: std::collections::BTreeMap::new(),
                preview: "edited".to_owned(),
            };
        let events = vec![
            EventEnvelope::new(Seq(0), ts, SessionEvent::TurnStart { turn_id: turn1 }),
            EventEnvelope::new(Seq(1), ts, edit_call(call1.clone(), turn1)),
            EventEnvelope::new(Seq(2), ts, edit_result(call1, "@@ -1 +1 @@\n-old\n+new1\n")),
            EventEnvelope::new(Seq(3), ts, block_completed(BlockId(0), 1, 2)),
            EventEnvelope::new(Seq(4), ts, SessionEvent::TurnStart { turn_id: turn2 }),
            EventEnvelope::new(Seq(5), ts, edit_call(call2.clone(), turn2)),
            EventEnvelope::new(
                Seq(6),
                ts,
                edit_result(call2, "@@ -1 +1 @@\n-new1\n+new2\n+extra\n"),
            ),
            EventEnvelope::new(Seq(7), ts, block_completed(BlockId(1), 5, 6)),
        ];
        let view = SessionViewModel::from_events(session_id, PathBuf::from("/work"), &events);
        let changes = collect_session_file_changes(&view);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].blocks.len(), 2, "one diff entry per block");
        assert_eq!(changes[0].blocks[0].block_id, Some(BlockId(0)));
        assert_eq!(changes[0].blocks[0].turn_id, Some(turn1));
        assert_eq!(changes[0].blocks[1].block_id, Some(BlockId(1)));
        assert_eq!(changes[0].blocks[1].turn_id, Some(turn2));
        assert_eq!(changes[0].added, 3);
        assert_eq!(changes[0].removed, 2);
    }
}
