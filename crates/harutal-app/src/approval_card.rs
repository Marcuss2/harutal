//! Host-rendered exact-call approval prompt and keyboard focus behavior.
//!
//! The card is built strictly from host-owned structured values: a typed [`ApprovalPrompt`],
//! the exact [`SessionGrantKey`] a decision would grant, and the host-generated [`ApprovalId`].
//! Model or tool text can never construct or alter the controls, and every argument is shown
//! verbatim without truncation.

use egui::{
    CornerRadius, EventFilter, FocusDirection, Id, Key, Margin, Modifiers, RichText, ScrollArea,
    Stroke, Ui,
};
use harutal_core::ids::ApprovalId;
use harutal_core::policy::{ApprovalDecision, ApprovalPrompt, SessionGrantKey};
use harutal_core::tools::{HostToolCall, ShellExecArgs};
use harutal_store::projection::UiApprovalCard;

use crate::os_theme::{CORNER_RADIUS_PX, HarutalTheme};
use crate::paradox_tooltip::{ParadoxTooltipState, TipId};
use crate::view_model::PendingApproval;

/// Host-owned data for one pending approval card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalCardData {
    /// Host-generated approval identifier sent back with the decision.
    pub approval_id: ApprovalId,
    /// Structured host approval prompt (tool, exact typed call, plain-language reason).
    pub prompt: ApprovalPrompt,
    /// Exact-call session grant key for this call.
    pub grant_key: SessionGrantKey,
}

impl ApprovalCardData {
    /// Builds card data from a projected pending approval card.
    ///
    /// The projection stores an optional reason; when absent, a plain-language host default is
    /// used. The tool name comes from the typed call, never from untrusted text.
    #[must_use]
    pub fn from_ui_card(card: &UiApprovalCard) -> Self {
        let reason = card
            .reason
            .clone()
            .filter(|reason| !reason.trim().is_empty())
            .unwrap_or_else(|| default_reason(&card.call));
        Self {
            approval_id: card.approval_id,
            prompt: ApprovalPrompt {
                tool: card.call.tool_name(),
                call: card.call.clone(),
                reason,
            },
            grant_key: card.grant_key.clone(),
        }
    }

    /// Builds review data from a projected pending approval, when it carries both identifiers.
    ///
    /// Returns `None` for a live prompt-only approval that has not yet been persisted with an
    /// [`ApprovalId`] and [`SessionGrantKey`]; such a prompt is not actionable.
    #[must_use]
    pub fn from_pending(pending: &PendingApproval) -> Option<Self> {
        let approval_id = pending.approval_id?;
        let grant_key = pending.grant_key.clone()?;
        let reason = pending
            .reason
            .clone()
            .filter(|reason| !reason.trim().is_empty())
            .unwrap_or_else(|| default_reason(&pending.call));
        Some(Self {
            approval_id,
            prompt: ApprovalPrompt {
                tool: pending.tool.clone(),
                call: pending.call.clone(),
                reason,
            },
            grant_key,
        })
    }
}

/// One labeled field of the exact arguments shown on the approval card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgumentField {
    /// Short field label.
    pub label: &'static str,
    /// Exact, untruncated value.
    pub value: String,
}

/// Which of the three approval buttons currently holds keyboard focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ApprovalButton {
    /// Allow this one call.
    #[default]
    AllowOnce,
    /// Allow this exact call for the rest of the session.
    AllowForSession,
    /// Deny this call.
    Deny,
}

impl ApprovalButton {
    /// Returns the button's stable index in focus order.
    #[must_use]
    const fn index(self) -> usize {
        match self {
            Self::AllowOnce => 0,
            Self::AllowForSession => 1,
            Self::Deny => 2,
        }
    }

    /// Rebuilds a button from its index.
    #[must_use]
    const fn from_index(index: usize) -> Option<Self> {
        match index {
            0 => Some(Self::AllowOnce),
            1 => Some(Self::AllowForSession),
            2 => Some(Self::Deny),
            _ => None,
        }
    }

    /// Returns the next button in focus order, wrapping around.
    #[must_use]
    const fn next(self) -> Self {
        match self {
            Self::AllowOnce => Self::AllowForSession,
            Self::AllowForSession => Self::Deny,
            Self::Deny => Self::AllowOnce,
        }
    }

    /// Returns the previous button in focus order, wrapping around.
    #[must_use]
    const fn previous(self) -> Self {
        match self {
            Self::AllowOnce => Self::Deny,
            Self::AllowForSession => Self::AllowOnce,
            Self::Deny => Self::AllowForSession,
        }
    }

    /// Returns the button's exact label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::AllowOnce => "Allow once",
            Self::AllowForSession => "Allow for session",
            Self::Deny => "Deny",
        }
    }

    /// Returns the decision this button records.
    #[must_use]
    const fn decision(self) -> ApprovalDecision {
        match self {
            Self::AllowOnce => ApprovalDecision::Once,
            Self::AllowForSession => ApprovalDecision::Session,
            Self::Deny => ApprovalDecision::Deny,
        }
    }
}

/// The user's answer to the approval card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApprovalCardAction {
    /// Approval being answered.
    pub approval_id: ApprovalId,
    /// Decision to send to the session actor.
    pub decision: ApprovalDecision,
    /// Whether this action came from a consumed Enter key press.
    pub consumed_enter: bool,
    /// Whether this action came from a consumed Escape key press.
    pub consumed_escape: bool,
}

/// Persistent focus state for one approval card.
#[derive(Debug, Default)]
pub struct ApprovalCardState {
    active_approval: Option<ApprovalId>,
    focused_button: ApprovalButton,
    previous_focus: Option<Id>,
    button_ids: [Option<Id>; 3],
}

impl ApprovalCardState {
    /// Returns whether a card is currently tracked as shown.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.active_approval.is_some()
    }

    /// Returns the card button that currently owns (or should own) focus.
    #[must_use]
    pub fn focused_button(&self) -> ApprovalButton {
        self.focused_button
    }

    /// Returns whether one of the card buttons currently has keyboard focus.
    #[must_use]
    pub fn has_focus(&self, ctx: &egui::Context) -> bool {
        let focused = ctx.memory(|memory| memory.focused());
        focused.is_some_and(|id| {
            self.button_ids
                .iter()
                .flatten()
                .any(|button_id| *button_id == id)
        })
    }

    /// Restores the previously focused widget when the card disappears without a decision.
    ///
    /// The app shell calls this when a pending approval is cancelled (for example by Stop)
    /// instead of answered through the card.
    pub fn release(&mut self, ctx: &egui::Context) {
        if self.active_approval.is_none() {
            return;
        }
        let current = ctx.memory(|memory| memory.focused());
        let previous_is_card_button = self.previous_focus.is_some_and(|id| {
            self.button_ids
                .iter()
                .flatten()
                .any(|button_id| *button_id == id)
        });
        match self.previous_focus {
            Some(previous) if !previous_is_card_button => {
                ctx.memory_mut(|memory| memory.request_focus(previous));
            }
            _ => {
                if let Some(current_id) = current {
                    ctx.memory_mut(|memory| memory.surrender_focus(current_id));
                }
            }
        }
        self.reset();
    }

    fn reset(&mut self) {
        self.active_approval = None;
        self.focused_button = ApprovalButton::AllowOnce;
        self.previous_focus = None;
        self.button_ids = [None; 3];
    }
}

/// Returns the plain-language reason shown on the card.
#[must_use]
pub fn reason_text(data: &ApprovalCardData) -> String {
    if data.prompt.reason.trim().is_empty() {
        default_reason(&data.prompt.call)
    } else {
        data.prompt.reason.clone()
    }
}

/// Returns the exact, untruncated argument fields shown on the card.
#[must_use]
pub fn argument_fields(data: &ApprovalCardData) -> Vec<ArgumentField> {
    match (&data.prompt.call, &data.grant_key) {
        (HostToolCall::ShellExec(args), SessionGrantKey::ShellExec { resolved_cwd, .. }) => {
            shell_fields(args, resolved_cwd.display().to_string())
        }
        (HostToolCall::ShellExec(args), _) => {
            let cwd = args
                .cwd
                .clone()
                .unwrap_or_else(|| "(workspace default)".to_owned());
            shell_fields(args, cwd)
        }
        (call, _) => vec![ArgumentField {
            label: "Arguments",
            value: pretty_arguments(call),
        }],
    }
}

/// Returns the no-OS-sandbox caveat for this call.
#[must_use]
pub fn no_sandbox_caveat(call: &HostToolCall) -> String {
    match call {
        HostToolCall::ShellExec(_) => "No OS sandbox: this command runs as /bin/bash --noprofile --norc -c <command> with your user privileges. It can read or change anything you can, and network access is not filtered."
            .to_owned(),
        _ => "No OS sandbox: this tool runs with your user privileges on this machine.".to_owned(),
    }
}

/// Explains the exact-call-only scope of **Allow for session**.
#[must_use]
pub fn session_grant_explanation(data: &ApprovalCardData) -> String {
    match &data.grant_key {
        SessionGrantKey::ShellExec { .. } => "Allow for session applies only to this exact call: the identical command + cwd shown above (never a prefix, wildcard, or all shell commands). Resolved secrets are redacted in this display, but the grant still binds the exact raw command and cwd. A different command or cwd asks again. Cleared when the permission mode changes or the session ends. Never bypasses hard denials."
            .to_owned(),
        SessionGrantKey::OutsideWorkspaceRead { tool, .. } => format!(
            "Allow for session applies only to this exact call: {} on the identical canonical path shown above. A different tool or path asks again. Cleared when the permission mode changes or the session ends. Never bypasses hard denials.",
            tool.as_ref()
        ),
        SessionGrantKey::OutsideWorkspaceWrite { tool, .. } => format!(
            "Allow for session applies only to this exact call: {} writing the identical canonical path shown above. A different tool or path asks again. Cleared when the permission mode changes or the session ends. Never bypasses hard denials.",
            tool.as_ref()
        ),
    }
}

/// Renders the host-owned approval header, plain-language reason, and exact argument well.
///
/// Shared by the pinned approval card and Mission Control's full approval review so both
/// surfaces show the same redacted command, resolved working directory, and reason.
pub(crate) fn show_approval_header_and_arguments(
    ui: &mut Ui,
    theme: &HarutalTheme,
    data: &ApprovalCardData,
    args_max_height: f32,
    args_salt: &'static str,
) {
    let fields = argument_fields(data);
    let reason = format!("Reason: {}", reason_text(data));
    let tool_line = format!("Tool: {}", data.prompt.tool.as_ref());

    // Header row: amber pill + mono tool name + right-aligned redaction indicator.
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        theme.paint_pill(
            ui,
            "Approval required",
            theme.warn,
            theme.warn_soft,
            theme.warn_border,
        );
        ui.label(
            RichText::new(&tool_line)
                .monospace()
                .strong()
                .color(theme.fg),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                RichText::new("Secrets redacted")
                    .small()
                    .color(theme.fg_muted),
            );
        });
    });

    ui.add(egui::Label::new(RichText::new(&reason).small().color(theme.fg_sec)).wrap());

    // Recessed code well with horizontal scrolling for exact, untruncated arguments.
    egui::Frame::new()
        .fill(theme.code_bg)
        .stroke(Stroke::new(1.0, theme.hairline))
        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
        .inner_margin(Margin::symmetric(10, 7))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ScrollArea::both()
                .id_salt((args_salt, data.approval_id))
                .max_height(args_max_height)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    for field in &fields {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!("{}:", field.label))
                                    .small()
                                    .color(theme.fg_muted),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&field.value)
                                        .monospace()
                                        .small()
                                        .color(theme.fg),
                                )
                                .selectable(true)
                                .extend(),
                            );
                        });
                    }
                });
        });
}

/// Renders the host-rendered approval card into `ui`.
///
/// The caller pins this card at the bottom of the timeline. The card traps keyboard focus while
/// it is shown: `Enter` records [`ApprovalDecision::Once`], `Escape` records
/// [`ApprovalDecision::Deny`], and `Tab`/`Shift+Tab` cycle among the three buttons. When a
/// decision is made the card restores the widget that had focus before it appeared.
///
/// The app shell should render this card before any global Escape-as-Stop shortcut handler, or
/// gate that shortcut on [`ApprovalCardState::is_active`], because the focused card consumes
/// `Escape` to deny.
pub fn show_approval_card(
    ui: &mut Ui,
    state: &mut ApprovalCardState,
    data: &ApprovalCardData,
) -> Option<ApprovalCardAction> {
    show_approval_card_with_tooltips(ui, state, data, None)
}

/// Renders the host-rendered approval card into `ui`, optionally wiring Paradox tooltips.
pub fn show_approval_card_with_tooltips(
    ui: &mut Ui,
    state: &mut ApprovalCardState,
    data: &ApprovalCardData,
    tooltips: Option<&mut ParadoxTooltipState>,
) -> Option<ApprovalCardAction> {
    let theme = HarutalTheme::from_ctx_arc(ui.ctx());
    let is_new = state.active_approval != Some(data.approval_id);
    if is_new {
        let focused = ui.memory(|memory| memory.focused());
        let focused_old_button = focused.is_some_and(|id| {
            state
                .button_ids
                .iter()
                .flatten()
                .any(|button_id| *button_id == id)
        });
        if !focused_old_button {
            state.previous_focus = focused;
        }
        state.active_approval = Some(data.approval_id);
        state.focused_button = ApprovalButton::AllowOnce;
        state.button_ids = [None; 3];
    }

    let focused_before = ui.memory(|memory| memory.focused());
    let card_has_focus = focused_before.is_some_and(|id| {
        state
            .button_ids
            .iter()
            .flatten()
            .any(|button_id| *button_id == id)
    });
    if let Some(index) = state.button_ids.iter().position(|id| *id == focused_before)
        && let Some(button) = ApprovalButton::from_index(index)
    {
        state.focused_button = button;
    }

    let mut keyboard_decision: Option<(ApprovalDecision, bool, bool)> = None;
    let mut focus_move: Option<ApprovalButton> = None;
    if card_has_focus {
        let escape = ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape));
        let enter = ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter));
        let shift_tab = ui.input_mut(|input| input.consume_key(Modifiers::SHIFT, Key::Tab));
        let tab = !shift_tab && ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Tab));
        if escape {
            keyboard_decision = Some((ApprovalDecision::Deny, false, true));
        } else if enter {
            keyboard_decision = Some((ApprovalDecision::Once, true, false));
        } else if shift_tab {
            focus_move = Some(state.focused_button.previous());
        } else if tab {
            focus_move = Some(state.focused_button.next());
        }
        if escape || enter || shift_tab || tab {
            // Cancel egui's own Tab/arrow traversal for this frame; the card owns focus.
            ui.memory_mut(|memory| memory.move_focus(FocusDirection::None));
        }
    }
    if let Some(button) = focus_move {
        state.focused_button = button;
    }

    let caveat = no_sandbox_caveat(&data.prompt.call);
    let explanation = session_grant_explanation(data);
    let mut clicked: Option<ApprovalDecision> = None;
    let mut button_ids: [Option<Id>; 3] = [None; 3];

    // Blueprint approval gate: crisp 2 px warning perimeter on `view_bg` (zero colored left bar, zero offset shadow).
    egui::Frame::new()
        .fill(theme.view_bg)
        .stroke(Stroke::new(2.0, theme.warn))
        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
        .inner_margin(Margin::symmetric(14, 11))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 6.0;

            show_approval_header_and_arguments(ui, &theme, data, 96.0, "harutal_approval_args");

            ui.add(egui::Label::new(RichText::new(&caveat).small().color(theme.warn)).wrap());
            ui.add(
                egui::Label::new(RichText::new(&explanation).small().color(theme.fg_muted)).wrap(),
            );

            // Action row: ONE filled primary button (`Allow once`), neutral `Allow for session`,
            // subtle danger-outline `Deny` (distinct from solid red `Stop`).
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let allow_once = ui.add(theme.primary_button(ApprovalButton::AllowOnce.label()));
                if allow_once.clicked() {
                    clicked = Some(ApprovalButton::AllowOnce.decision());
                }
                let allow_session =
                    ui.add(theme.secondary_button(ApprovalButton::AllowForSession.label()));
                if let Some(tips) = tooltips {
                    tips.register_trigger(&allow_session, TipId::ExactGrant);
                }
                if allow_session.clicked() {
                    clicked = Some(ApprovalButton::AllowForSession.decision());
                }
                let deny = ui.add(theme.danger_outline_button(ApprovalButton::Deny.label()));
                if deny.clicked() {
                    clicked = Some(ApprovalButton::Deny.decision());
                }
                button_ids = [Some(allow_once.id), Some(allow_session.id), Some(deny.id)];

                if ui.available_width() > 240.0 {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        for (key, action) in
                            [("Tab", "cycle"), ("Esc", "Deny"), ("Enter", "Allow once")]
                        {
                            paint_kbd_hint(ui, &theme, key, action);
                        }
                    });
                }
            });
        });
    state.button_ids = button_ids;

    let outcome = keyboard_decision.or_else(|| clicked.map(|decision| (decision, false, false)));
    if let Some((decision, consumed_enter, consumed_escape)) = outcome {
        restore_focus(ui, state);
        return Some(ApprovalCardAction {
            approval_id: data.approval_id,
            decision,
            consumed_enter,
            consumed_escape,
        });
    }

    let focused_after = ui.memory(|memory| memory.focused());
    let focused_index = state.button_ids.iter().position(|id| *id == focused_after);
    if focus_move.is_none()
        && let Some(index) = focused_index
        && let Some(button) = ApprovalButton::from_index(index)
    {
        state.focused_button = button;
    }
    let target_index = state.focused_button.index();
    if let Some(target_id) = state.button_ids.get(target_index).copied().flatten() {
        if is_new || focus_move.is_some() || focused_index.is_none() {
            ui.memory_mut(|memory| memory.request_focus(target_id));
        }
        ui.memory_mut(|memory| {
            memory.set_focus_lock_filter(
                target_id,
                EventFilter {
                    tab: true,
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: true,
                },
            );
        });
    }
    None
}

pub(crate) fn paint_kbd_hint(ui: &mut Ui, theme: &HarutalTheme, key: &str, action: &str) {
    let key_font = egui::FontId::monospace(theme.meta_px());
    let action_font = egui::FontId::proportional(theme.meta_px());
    let key_galley = ui
        .painter()
        .layout_no_wrap(key.to_owned(), key_font, theme.fg_sec);
    let action_galley = ui
        .painter()
        .layout_no_wrap(action.to_owned(), action_font, theme.fg_muted);
    let pad = egui::vec2(5.0, 1.5);
    let cap_size = egui::vec2(
        key_galley.size().x + pad.x * 2.0,
        (key_galley.size().y + pad.y * 2.0).max(17.0),
    );
    let gap = 5.0_f32;
    let total_size = egui::vec2(
        cap_size.x + gap + action_galley.size().x,
        cap_size.y.max(action_galley.size().y),
    );
    let (rect, _resp) = ui.allocate_exact_size(total_size, egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let cap_rect = egui::Rect::from_min_size(
            egui::pos2(rect.left(), rect.center().y - cap_size.y * 0.5),
            cap_size,
        );
        painter.rect_filled(cap_rect, CornerRadius::same(3), theme.code_bg);
        painter.rect_stroke(
            cap_rect,
            CornerRadius::same(3),
            Stroke::new(1.0, theme.border),
            egui::StrokeKind::Inside,
        );
        painter.galley(
            egui::pos2(
                cap_rect.center().x - key_galley.size().x * 0.5,
                cap_rect.center().y - key_galley.size().y * 0.5,
            ),
            key_galley,
            theme.fg_sec,
        );
        painter.galley(
            egui::pos2(
                cap_rect.right() + gap,
                rect.center().y - action_galley.size().y * 0.5,
            ),
            action_galley,
            theme.fg_muted,
        );
    }
}

fn restore_focus(ui: &Ui, state: &mut ApprovalCardState) {
    let current = ui.memory(|memory| memory.focused());
    let previous_is_card_button = state.previous_focus.is_some_and(|id| {
        state
            .button_ids
            .iter()
            .flatten()
            .any(|button_id| *button_id == id)
    });
    match state.previous_focus {
        Some(previous) if !previous_is_card_button => {
            ui.memory_mut(|memory| memory.request_focus(previous));
        }
        _ => {
            if let Some(current_id) = current {
                ui.memory_mut(|memory| memory.surrender_focus(current_id));
            }
        }
    }
    state.reset();
}

fn shell_fields(args: &ShellExecArgs, resolved_cwd: String) -> Vec<ArgumentField> {
    let mut fields = vec![
        ArgumentField {
            label: "Command",
            value: args.command.clone(),
        },
        ArgumentField {
            label: "Working directory",
            value: resolved_cwd,
        },
    ];
    if let Some(timeout_ms) = args.timeout_ms {
        fields.push(ArgumentField {
            label: "Timeout",
            value: format!("{timeout_ms} ms"),
        });
    }
    fields
}

fn pretty_arguments(call: &HostToolCall) -> String {
    let value = serde_json::to_value(call)
        .unwrap_or_else(|_| serde_json::Value::String(format!("{call:?}")));
    let args = value.get("args").cloned();
    let args = args.unwrap_or(value);
    serde_json::to_string_pretty(&args).unwrap_or_else(|_| format!("{call:?}"))
}

fn default_reason(call: &HostToolCall) -> String {
    match call {
        HostToolCall::ShellExec(_) => "Run a shell command".to_owned(),
        _ => "This tool call requires your approval".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use egui_kittest::{Harness, kittest::Queryable as _};
    use harutal_core::ids::{CallId, ToolName};
    use harutal_core::tools::FsReadArgs;

    use super::*;

    fn approval_id() -> ApprovalId {
        ApprovalId::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 1, 0))
    }

    fn shell_data(command: &str, cwd: &str) -> ApprovalCardData {
        ApprovalCardData {
            approval_id: approval_id(),
            prompt: ApprovalPrompt {
                tool: ToolName::try_new("shell.exec").unwrap(),
                call: HostToolCall::ShellExec(ShellExecArgs {
                    command: command.to_owned(),
                    cwd: Some(cwd.to_owned()),
                    timeout_ms: Some(5_000),
                }),
                reason: "run a shell command in the workspace".to_owned(),
            },
            grant_key: SessionGrantKey::shell_exec(command, cwd),
        }
    }

    fn fs_read_data() -> ApprovalCardData {
        let call = HostToolCall::FsRead(FsReadArgs {
            end_line: None,
            force: None,
            path: "/outside/file.txt".to_owned(),
            offset: Some(10),
            limit: Some(20),
        });
        ApprovalCardData {
            approval_id: approval_id(),
            prompt: ApprovalPrompt {
                tool: call.tool_name(),
                call,
                reason: "read outside the workspace".to_owned(),
            },
            grant_key: SessionGrantKey::outside_workspace_read(
                ToolName::try_new("fs.read").unwrap(),
                PathBuf::from("/outside/file.txt"),
            ),
        }
    }

    #[derive(Default)]
    struct CardHarnessState {
        card_state: ApprovalCardState,
        data: Option<ApprovalCardData>,
        show_card: bool,
        action: Option<ApprovalCardAction>,
        outside_id: Option<Id>,
        outside_clicks: usize,
    }

    fn card_harness(data: ApprovalCardData) -> Harness<'static, CardHarnessState> {
        Harness::builder()
            .with_size(egui::Vec2::new(900.0, 700.0))
            .with_context_setup(crate::app::install_system_fonts)
            .allow_missing_glyphs()
            .build_ui_state(
                |ui, state| {
                    let outside = ui.button("Outside");
                    state.outside_id = Some(outside.id);
                    if outside.clicked() {
                        state.outside_clicks += 1;
                    }
                    if state.show_card {
                        let action = state
                            .data
                            .as_ref()
                            .and_then(|data| show_approval_card(ui, &mut state.card_state, data));
                        if let Some(action) = action {
                            state.action = Some(action);
                            state.show_card = false;
                        }
                    }
                },
                CardHarnessState {
                    data: Some(data),
                    ..CardHarnessState::default()
                },
            )
    }

    fn open_card(harness: &mut Harness<'_, CardHarnessState>) {
        harness.state_mut().show_card = true;
        harness.run();
    }

    #[test]
    fn shell_arguments_include_full_command_and_resolved_cwd_untruncated() {
        let long_command = format!("echo start\n{}\necho end", "x".repeat(2_000));
        let data = shell_data(&long_command, "/tmp/workspace/sub");
        let fields = argument_fields(&data);
        assert_eq!(fields[0].label, "Command");
        assert_eq!(fields[0].value, long_command, "command is not truncated");
        assert_eq!(fields[1].label, "Working directory");
        assert_eq!(fields[1].value, "/tmp/workspace/sub");
        assert_eq!(fields[2].label, "Timeout");
        assert_eq!(fields[2].value, "5000 ms");

        let explanation = session_grant_explanation(&data);
        assert!(explanation.contains("identical command + cwd"));
        assert!(
            explanation.contains("Cleared when the permission mode changes or the session ends")
        );
        assert!(explanation.contains("Never bypasses hard denials"));
        let caveat = no_sandbox_caveat(&data.prompt.call);
        assert!(caveat.contains("No OS sandbox"));
        assert!(caveat.contains("user privileges"));
    }

    #[test]
    fn non_shell_arguments_are_full_pretty_json_and_grant_is_exact_path() {
        let data = fs_read_data();
        let fields = argument_fields(&data);
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].label, "Arguments");
        assert!(fields[0].value.contains("\"/outside/file.txt\""));
        assert!(fields[0].value.contains("\"offset\": 10"));
        assert!(fields[0].value.contains("\"limit\": 20"));

        let explanation = session_grant_explanation(&data);
        assert!(explanation.contains("fs.read"));
        assert!(explanation.contains("identical canonical path"));
        assert!(
            explanation.contains("Cleared when the permission mode changes or the session ends")
        );
        assert!(explanation.contains("Never bypasses hard denials"));
        assert!(no_sandbox_caveat(&data.prompt.call).contains("No OS sandbox"));
    }

    #[test]
    fn ui_card_conversion_uses_typed_tool_and_defaults_missing_reason() {
        let call = HostToolCall::FsRead(FsReadArgs {
            end_line: None,
            force: None,
            path: "/outside/x".to_owned(),
            offset: None,
            limit: None,
        });
        let card = UiApprovalCard {
            approval_id: approval_id(),
            call_id: CallId::try_new("call_1".to_owned()).unwrap(),
            call: call.clone(),
            grant_key: SessionGrantKey::outside_workspace_read(
                ToolName::try_new("fs.read").unwrap(),
                PathBuf::from("/outside/x"),
            ),
            reason: None,
            requested_seq: harutal_core::ids::Seq(1),
        };
        let data = ApprovalCardData::from_ui_card(&card);
        assert_eq!(data.prompt.tool, call.tool_name());
        assert_eq!(data.prompt.call, call);
        assert_eq!(data.approval_id, card.approval_id);
        assert!(!reason_text(&data).is_empty());
    }

    #[test]
    fn rendered_card_shows_full_command_caveat_and_exact_call_explanation() {
        let long_command = format!("echo start\n{}\necho end", "y".repeat(2_000));
        let mut harness = card_harness(shell_data(&long_command, "/tmp/workspace/sub"));
        open_card(&mut harness);

        assert!(harness.query_by_label("Tool: shell.exec").is_some());
        assert!(
            harness
                .query_by_label("Reason: run a shell command in the workspace")
                .is_some()
        );
        assert!(harness.query_by_label(long_command.as_str()).is_some());
        assert!(harness.query_by_label("/tmp/workspace/sub").is_some());
        assert!(
            harness
                .query_by_label_contains(
                    "No OS sandbox: this command runs as /bin/bash --noprofile --norc -c <command>"
                )
                .is_some()
        );
        assert!(
            harness
                .query_by_label_contains("identical command + cwd")
                .is_some()
        );
        assert!(
            harness
                .query_by_label_contains("Never bypasses hard denials")
                .is_some()
        );
    }

    #[test]
    fn button_clicks_return_each_decision() {
        for (label, expected) in [
            ("Allow once", ApprovalDecision::Once),
            ("Allow for session", ApprovalDecision::Session),
            ("Deny", ApprovalDecision::Deny),
        ] {
            let data = shell_data("cargo test", "/work");
            let expected_id = data.approval_id;
            let mut harness = card_harness(data);
            open_card(&mut harness);
            harness.get_by_label(label).click();
            harness.run();
            let action = harness.state().action.expect("card action");
            assert_eq!(action.decision, expected);
            assert!(!action.consumed_enter);
            assert!(!action.consumed_escape);
            assert_eq!(action.approval_id, expected_id);
        }
    }

    #[test]
    fn enter_allows_once_and_escape_denies_when_card_has_focus() {
        let mut harness = card_harness(shell_data("cargo test", "/work"));
        open_card(&mut harness);
        assert!(harness.state().card_state.has_focus(&harness.ctx));

        harness.key_press(Key::Enter);
        harness.run();
        let action = harness.state().action.expect("enter action");
        assert_eq!(action.decision, ApprovalDecision::Once);
        assert!(action.consumed_enter);
        assert!(!action.consumed_escape);

        let mut harness = card_harness(shell_data("cargo test", "/work"));
        open_card(&mut harness);
        harness.key_press(Key::Escape);
        harness.run();
        let action = harness.state().action.expect("escape action");
        assert_eq!(action.decision, ApprovalDecision::Deny);
        assert!(action.consumed_escape);
        assert!(!action.consumed_enter);
    }

    #[test]
    fn focus_traps_within_card_and_tab_cycles_buttons() {
        let mut harness = card_harness(shell_data("cargo test", "/work"));
        open_card(&mut harness);
        assert_eq!(
            harness.state().card_state.focused_button(),
            ApprovalButton::AllowOnce
        );
        assert!(harness.state().card_state.has_focus(&harness.ctx));

        // Another widget cannot keep focus while the card is shown.
        harness.get_by_label("Outside").focus();
        harness.run();
        assert!(harness.state().card_state.has_focus(&harness.ctx));
        assert!(!harness.get_by_label("Outside").is_focused());

        // Pointer interaction outside still works, so Stop remains clickable.
        harness.get_by_label("Outside").click();
        harness.run();
        assert_eq!(harness.state().outside_clicks, 1);
        assert!(harness.state().card_state.has_focus(&harness.ctx));

        harness.key_press(Key::Tab);
        harness.run();
        assert_eq!(
            harness.state().card_state.focused_button(),
            ApprovalButton::AllowForSession
        );
        assert!(harness.state().card_state.has_focus(&harness.ctx));
        assert!(!harness.get_by_label("Outside").is_focused());

        harness.key_press(Key::Tab);
        harness.run();
        assert_eq!(
            harness.state().card_state.focused_button(),
            ApprovalButton::Deny
        );
        harness.key_press(Key::Tab);
        harness.run();
        assert_eq!(
            harness.state().card_state.focused_button(),
            ApprovalButton::AllowOnce
        );

        harness.key_press_modifiers(Modifiers::SHIFT, Key::Tab);
        harness.run();
        assert_eq!(
            harness.state().card_state.focused_button(),
            ApprovalButton::Deny
        );
        assert!(harness.state().card_state.has_focus(&harness.ctx));
    }

    #[test]
    fn decision_restores_previous_focus() {
        let mut harness = card_harness(shell_data("cargo test", "/work"));
        harness.run();
        harness.get_by_label("Outside").focus();
        harness.run();
        let outside_id = harness.state().outside_id.expect("outside id");
        assert_eq!(
            harness.ctx.memory(|memory| memory.focused()),
            Some(outside_id)
        );

        open_card(&mut harness);
        assert!(harness.state().card_state.has_focus(&harness.ctx));
        harness.key_press(Key::Escape);
        harness.run();
        assert_eq!(
            harness.ctx.memory(|memory| memory.focused()),
            Some(outside_id)
        );
    }

    #[test]
    fn release_restores_previous_focus_when_card_is_cancelled() {
        let mut harness = card_harness(shell_data("cargo test", "/work"));
        harness.run();
        harness.get_by_label("Outside").focus();
        harness.run();
        let outside_id = harness.state().outside_id.expect("outside id");
        open_card(&mut harness);
        assert!(harness.state().card_state.has_focus(&harness.ctx));

        let ctx = harness.ctx.clone();
        harness.state_mut().show_card = false;
        harness.state_mut().card_state.release(&ctx);
        harness.run();
        assert!(!harness.state().card_state.is_active());
        assert_eq!(
            harness.ctx.memory(|memory| memory.focused()),
            Some(outside_id)
        );
    }
}
