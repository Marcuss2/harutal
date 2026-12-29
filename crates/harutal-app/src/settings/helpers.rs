//! Small formatting helpers shared by Settings rows and rendering.

use super::*;

pub(super) fn provenance_label(provenance: Provenance) -> &'static str {
    match provenance {
        Provenance::Default => "default",
        Provenance::Discovered => "discovered",
        Provenance::User => "user",
    }
}

pub(super) fn format_default(spec: &SettingSpec) -> String {
    match spec.default {
        SettingDefault::Required => "required".to_owned(),
        SettingDefault::Optional => "not set".to_owned(),
        SettingDefault::Bool(value) => value.to_string(),
        SettingDefault::Integer(value) => value.to_string(),
        SettingDefault::Float(value) if spec.value_type == SettingType::Threshold => {
            CompactionThreshold::ratio(value).map_or_else(
                |_| format!("{value:.2}"),
                CompactionThreshold::display_label,
            )
        }
        SettingDefault::Float(value) => format!("{value:.2}"),
        SettingDefault::String(value) | SettingDefault::Enum(value) => value.to_owned(),
        SettingDefault::Version(value) => value.to_string(),
        SettingDefault::Computed(value) => format!("{value} (computed)"),
    }
}

pub(super) fn integer_row(
    value: u64,
    min: Option<u64>,
) -> (RowControl, String, bool, Option<String>, Option<String>) {
    (
        RowControl::Integer {
            value,
            min,
            max: None,
        },
        value.to_string(),
        true,
        None,
        None,
    )
}

pub(super) fn float_row(value: f64) -> (RowControl, String, bool, Option<String>, Option<String>) {
    (
        RowControl::Float { value },
        format!("{value:.2}"),
        true,
        None,
        None,
    )
}

pub(super) fn threshold_row(
    value: CompactionThreshold,
) -> (RowControl, String, bool, Option<String>, Option<String>) {
    (
        RowControl::Threshold { value },
        value.display_label(),
        true,
        None,
        None,
    )
}

/// Returns whether a row's current value actually differs from its schema default.
///
/// `can_reset` only reflects user provenance; this check keeps the Settings UI quiet by
/// hiding bright reset buttons on rows whose effective value already equals the default.
pub(super) fn row_differs_from_default(row: &SettingRow) -> bool {
    match &row.control {
        RowControl::Bool { value } => value.to_string() != row.default_text,
        RowControl::Integer { value, .. } => value.to_string() != row.default_text,
        RowControl::Float { value } => format!("{value:.2}") != row.default_text,
        RowControl::Threshold { value } => value.display_label() != row.default_text,
        RowControl::Enum { selected, .. } | RowControl::Choice { selected, .. } => {
            selected != &row.default_text
        }
        RowControl::ReasoningLevel { selected, .. } => selected != &row.default_text,
        RowControl::Text { value, .. } | RowControl::Url { value } => value != &row.default_text,
        RowControl::StringList { values } => values.join(", ") != row.default_text,
        RowControl::Group | RowControl::ReadOnly | RowControl::CredentialReference { .. } => {
            row.effective != row.default_text
        }
    }
}

pub(super) fn render_effective_default_meta(
    ui: &mut egui::Ui,
    theme: &HarutalTheme,
    effective: &str,
    default_text: &str,
) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 12.0;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.label(RichText::new("Effective:").small().color(theme.fg_muted));
            ui.label(
                RichText::new(effective)
                    .monospace()
                    .small()
                    .color(theme.fg_sec),
            );
        });
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.label(RichText::new("Default:").small().color(theme.fg_muted));
            ui.label(
                RichText::new(default_text)
                    .monospace()
                    .small()
                    .color(theme.fg_muted),
            );
        });
    });
}

pub(super) fn describe_reasoning(capability: &ReasoningCapability) -> String {
    match capability {
        ReasoningCapability::Unsupported => "unsupported".to_owned(),
        ReasoningCapability::Supported { levels, default } => {
            let levels: Vec<String> = levels.iter().map(ToString::to_string).collect();
            let default = default
                .as_ref()
                .map_or_else(|| "(none)".to_owned(), ToString::to_string);
            format!("supported: {} (default: {default})", levels.join(", "))
        }
    }
}

pub(super) fn masked_preview(preview: &CredentialPreview) -> String {
    if !preview.configured {
        return "not configured".to_owned();
    }
    match &preview.last_4 {
        Some(last_4) => format!("••••{last_4} ({} chars)", preview.len),
        None => format!("•••• ({} chars)", preview.len),
    }
}

pub(super) fn source_label(source: CredentialSource) -> &'static str {
    match source {
        CredentialSource::Keychain => "keychain",
        CredentialSource::File => "file",
        CredentialSource::Env => "env",
    }
}

pub(super) fn credential_effective(display: &CredentialDisplay) -> String {
    if let Some(error) = &display.preview_error {
        return format!("{} (preview error: {error})", display.reference);
    }
    match display.source {
        Some(source) => format!(
            "{} ({}, {})",
            display.reference,
            source_label(source),
            display.masked
        ),
        None => format!("{} (not configured)", display.reference),
    }
}

pub(super) fn credential_warning_text(warning: &CredentialWarning) -> String {
    match warning {
        CredentialWarning::FallbackFileUnencrypted { path } => format!(
            "Warning: fallback credentials file {} is unencrypted and protected only by user-only permissions.",
            path.display()
        ),
        CredentialWarning::KeychainUnavailable => {
            "Warning: the OS keychain is unavailable; the fallback credentials file is used."
                .to_owned()
        }
    }
}

pub(super) fn compaction_warning_text(warning: &CompactionWarning) -> String {
    match warning {
        CompactionWarning::ContextWindowBelowBaseline { context_window, .. } => format!(
            "Context window {} is below the 1,000,000-token baseline; thresholds were recomputed from the configured window.",
            context_window.get()
        ),
        CompactionWarning::OutputLimitExceedsInputBudget {
            context_window,
            output_limit,
            safety_margin_tokens,
        } => format!(
            "Output limit {} is at least W - B ({} - {} = {}); the effective input budget is zero. Lower agent.output_limit_tokens or raise the model's context_window / max_output_tokens in Settings before sending.",
            output_limit.get(),
            context_window.get(),
            safety_margin_tokens,
            context_window.get().saturating_sub(*safety_margin_tokens)
        ),
    }
}
