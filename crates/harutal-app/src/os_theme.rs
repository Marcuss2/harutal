//! Native Linux Qt/KDE color palette, OS font sizing, WCAG contrast guard, and brand painter.
//!
//! Resolves the user's desktop color scheme without linking Qt C++ libraries:
//! 1. `$XDG_CONFIG_HOME/kdeglobals` (KDE Plasma Breeze / custom color schemes)
//! 2. `$XDG_CONFIG_HOME/qt6ct/qt6ct.conf` or `qt5ct/qt5ct.conf` (`color_scheme_path` + fonts)
//! 3. Calibrated Breeze Dark / Breeze Light fallback matching `docs/design/ui-blueprint/ui-tokens.toml`
//!
//! After resolving any external palette, a WCAG contrast guard verifies primary and muted text
//! against the window background (`>= 4.5:1`), adjusting only derived ink when a custom theme
//! would otherwise fail legibility.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use egui::epaint::{CornerRadius, Shadow, Shape};
use egui::{Color32, Context, FontFamily, FontId, Margin, Painter, Pos2, Rect, Stroke, TextStyle};

/// Default logical corner radius (`2 px`) for Swiss Technical Instrument geometry.
pub const CORNER_RADIUS_PX: u8 = 2;
/// Default left sidebar width in logical pixels (`ui-tokens.toml`).
pub const SIDEBAR_DEFAULT_WIDTH: f32 = 236.0;
/// Minimum left sidebar width in logical pixels (`ui-tokens.toml`).
pub const SIDEBAR_MIN_WIDTH: f32 = 200.0;
/// Maximum left sidebar width in logical pixels (`ui-tokens.toml`).
pub const SIDEBAR_MAX_WIDTH: f32 = 340.0;
/// Default right Inspector drawer width in logical pixels (`ui-tokens.toml`).
pub const INSPECTOR_DEFAULT_WIDTH: f32 = 368.0;
/// Minimum right Inspector drawer width in logical pixels (`ui-tokens.toml`).
pub const INSPECTOR_MIN_WIDTH: f32 = 300.0;
/// Maximum right Inspector drawer width in logical pixels (`ui-tokens.toml`).
pub const INSPECTOR_MAX_WIDTH: f32 = 600.0;
/// Maximum centered reading column width for timeline, composer, and approval gate.
pub const READING_MAX_WIDTH: f32 = 800.0;
/// Maximum centered column width for hairline-divided Settings rows.
pub const SETTINGS_MAX_WIDTH: f32 = 820.0;
/// Slim top header bar height in logical pixels.
pub const TOP_BAR_HEIGHT: f32 = 42.0;
/// Window width below which the right Inspector auto-collapses and opens as an overlay drawer.
pub const BREAKPOINT_INSPECTOR_OVERLAY: f32 = 1320.0;
/// Window width below which the left Sidebar collapses behind a top-bar drawer button.
pub const BREAKPOINT_SIDEBAR_DRAWER: f32 = 880.0;
/// Window width below which two-column Settings rows stack vertically.
pub const BREAKPOINT_STACK_SETTINGS: f32 = 680.0;
/// Window width below which the timeline minimap hides and composer footer compacts.
pub const BREAKPOINT_MOBILE_COMPACT: f32 = 560.0;
/// Minimum supported native desktop window width (supports portrait monitors & narrow splits).
pub const MIN_WINDOW_WIDTH: f32 = 480.0;
/// Minimum supported native desktop window height.
pub const MIN_WINDOW_HEIGHT: f32 = 600.0;
/// Default native desktop window width.
pub const DEFAULT_WINDOW_WIDTH: f32 = 1360.0;
/// Default native desktop window height.
pub const DEFAULT_WINDOW_HEIGHT: f32 = 840.0;

const FALLBACK_UI_PT: f32 = 10.0;
const FALLBACK_MONO_PT: f32 = 9.5;
const PT_TO_LOGICAL_PX: f32 = 1.3333;
const META_MIN_PX: f32 = 10.5;
const MIN_TEXT_CONTRAST: f64 = 4.5;

/// Semantic color and typography theme resolved from the user's Linux OS/Qt settings.
#[derive(Debug, Clone, PartialEq)]
pub struct HarutalTheme {
    /// Whether the resolved palette is dark (`egui::Visuals::dark()`).
    pub is_dark: bool,
    /// Human-readable description of where the palette came from (`kdeglobals`, `qt6ct`, etc.).
    pub source_label: String,
    /// Human-readable UI font summary (`family + pt`).
    pub ui_font_label: String,
    /// Human-readable monospace font summary (`family + pt`).
    pub mono_font_label: String,
    /// Resolved UI font size in points.
    pub ui_pt: f32,
    /// Resolved monospace font size in points.
    pub mono_pt: f32,

    /// Main canvas background (`Colors:Window.BackgroundNormal`).
    pub win_bg: Color32,
    /// Recessed sidebar & inspector background (`Colors:Window.BackgroundAlternate`).
    pub win_alt: Color32,
    /// Elevated surface for cards, composer, and selected rows (`Colors:View.BackgroundNormal`).
    pub view_bg: Color32,
    /// Subtle alternate surface for user messages and hover highlights (`Colors:View.BackgroundAlternate`).
    pub view_alt: Color32,
    /// Recessed code/diff/input well background.
    pub code_bg: Color32,
    /// Neutral button fill (`Colors:Button.BackgroundNormal`).
    pub btn_bg: Color32,
    /// Neutral button hover fill.
    pub btn_hover: Color32,

    /// Primary foreground ink (`Colors:Window.ForegroundNormal`).
    pub fg: Color32,
    /// Secondary foreground ink.
    pub fg_sec: Color32,
    /// Muted metadata ink (`Colors:Window.ForegroundInactive`, contrast-guarded >= 4.5:1).
    pub fg_muted: Color32,

    /// Primary accent fill (`Colors:Selection.BackgroundNormal`).
    pub accent: Color32,
    /// Foreground ink painted on top of `accent` (`Colors:Selection.ForegroundNormal`).
    pub accent_fg: Color32,
    /// Soft translucent accent tint.
    pub accent_soft: Color32,
    /// Link ink (`Colors:Window.ForegroundLink`).
    pub link: Color32,

    /// Positive signal ink (`Colors:Window.ForegroundPositive` — additions, cache hit, ok).
    pub pos: Color32,
    /// Soft positive tint.
    pub pos_soft: Color32,
    /// Warning signal ink (`Colors:Window.ForegroundNeutral` — approval gate, truncated log).
    pub warn: Color32,
    /// Soft warning tint.
    pub warn_soft: Color32,
    /// Subtle warning border for attention rows.
    pub warn_border: Color32,
    /// Danger signal ink (`Colors:Window.ForegroundNegative` — Stop breaker, errors, deletions).
    pub danger: Color32,
    /// Soft danger tint.
    pub danger_soft: Color32,
    /// Subtle danger border for outline danger buttons (`Deny`).
    pub danger_border: Color32,

    /// Tooltip surface background (`Colors:Tooltip.BackgroundNormal`).
    pub tip_bg: Color32,
    /// Tooltip foreground ink (`Colors:Tooltip.ForegroundNormal`).
    pub tip_fg: Color32,

    /// Hairline divider color.
    pub hairline: Color32,
    /// Standard 1 px structural border.
    pub border: Color32,
    /// Emphasized border (composer, modals, overlays).
    pub border_strong: Color32,
}

impl Default for HarutalTheme {
    fn default() -> Self {
        Self::breeze_dark()
    }
}

impl HarutalTheme {
    /// Returns Harutal's calibrated Breeze Dark fallback palette.
    #[must_use]
    pub fn breeze_dark() -> Self {
        let mut theme = Self::from_core_roles(
            CoreRoles {
                win_bg: Color32::from_rgb(0x1b, 0x1e, 0x20),
                win_alt: Color32::from_rgb(0x16, 0x19, 0x1b),
                view_bg: Color32::from_rgb(0x20, 0x24, 0x27),
                view_alt: Color32::from_rgb(0x25, 0x29, 0x2d),
                btn_bg: Color32::from_rgb(0x26, 0x2a, 0x2e),
                fg: Color32::from_rgb(0xef, 0xf0, 0xf1),
                fg_muted: Color32::from_rgb(0x8a, 0x94, 0x9e),
                accent: Color32::from_rgb(0x3d, 0xae, 0xe9),
                accent_fg: Color32::from_rgb(0x09, 0x13, 0x18),
                link: Color32::from_rgb(0x5b, 0xc0, 0xf3),
                pos: Color32::from_rgb(0x2e, 0xcc, 0x71),
                warn: Color32::from_rgb(0xf6, 0x74, 0x00),
                danger: Color32::from_rgb(0xda, 0x44, 0x53),
                tip_bg: Color32::from_rgb(0x24, 0x28, 0x2c),
                tip_fg: Color32::from_rgb(0xef, 0xf0, 0xf1),
            },
            "Breeze Dark (fallback)".to_owned(),
            "system-ui 10 pt".to_owned(),
            "monospace 9.5 pt".to_owned(),
            FALLBACK_UI_PT,
            FALLBACK_MONO_PT,
        );
        theme.code_bg = Color32::from_rgb(0x13, 0x16, 0x18);
        theme
    }

    /// Returns Harutal's calibrated Breeze Light fallback palette.
    #[must_use]
    pub fn breeze_light() -> Self {
        let mut theme = Self::from_core_roles(
            CoreRoles {
                win_bg: Color32::from_rgb(0xf6, 0xf7, 0xf8),
                win_alt: Color32::from_rgb(0xec, 0xee, 0xf0),
                view_bg: Color32::from_rgb(0xff, 0xff, 0xff),
                view_alt: Color32::from_rgb(0xef, 0xf1, 0xf3),
                btn_bg: Color32::from_rgb(0xff, 0xff, 0xff),
                fg: Color32::from_rgb(0x20, 0x23, 0x26),
                fg_muted: Color32::from_rgb(0x5c, 0x64, 0x6d),
                accent: Color32::from_rgb(0x1d, 0x99, 0xf3),
                accent_fg: Color32::from_rgb(0xff, 0xff, 0xff),
                link: Color32::from_rgb(0x12, 0x77, 0xc4),
                pos: Color32::from_rgb(0x1a, 0x7f, 0x45),
                warn: Color32::from_rgb(0xb8, 0x56, 0x00),
                danger: Color32::from_rgb(0xc6, 0x28, 0x39),
                tip_bg: Color32::from_rgb(0xff, 0xff, 0xff),
                tip_fg: Color32::from_rgb(0x20, 0x23, 0x26),
            },
            "Breeze Light (fallback)".to_owned(),
            "system-ui 10 pt".to_owned(),
            "monospace 9.5 pt".to_owned(),
            FALLBACK_UI_PT,
            FALLBACK_MONO_PT,
        );
        theme.code_bg = Color32::from_rgb(0xee, 0xf0, 0xf2);
        theme
    }

    /// Resolves the theme from the live Linux environment (`kdeglobals` → `qt6ct` → `qt5ct` → fallback).
    #[must_use]
    pub fn detect_from_env(prefer_light: bool) -> Self {
        let config_home = xdg_config_home();
        if let Some(dir) = config_home.as_deref() {
            return Self::detect_from_config_dir(dir, prefer_light);
        }
        if prefer_light {
            Self::breeze_light()
        } else {
            Self::breeze_dark()
        }
    }

    /// Resolves the theme from an explicit XDG config root (used by tests and `detect_from_env`).
    #[must_use]
    pub fn detect_from_config_dir(config_dir: &Path, prefer_light: bool) -> Self {
        let kdeglobals = config_dir.join("kdeglobals");
        if let Ok(content) = fs::read_to_string(&kdeglobals)
            && let Some(theme) = Self::parse_kdeglobals(&content)
        {
            return theme;
        }
        for qt_dir in ["qt6ct", "qt5ct"] {
            let conf_path = config_dir.join(qt_dir).join(format!("{qt_dir}.conf"));
            if let Ok(content) = fs::read_to_string(&conf_path)
                && let Some(theme) = Self::parse_qtct_conf(&content, config_dir, qt_dir)
            {
                return theme;
            }
        }
        if prefer_light {
            Self::breeze_light()
        } else {
            Self::breeze_dark()
        }
    }

    /// Parses a KDE `kdeglobals` INI payload into a contrast-guarded [`HarutalTheme`].
    #[must_use]
    pub fn parse_kdeglobals(content: &str) -> Option<Self> {
        let ini = parse_ini(content);
        let win_bg = ini_rgb(&ini, "Colors:Window", "BackgroundNormal")?;
        let is_dark = relative_luminance(win_bg) < 0.25;
        let base = if is_dark {
            Self::breeze_dark()
        } else {
            Self::breeze_light()
        };
        let win_alt = ini_rgb(&ini, "Colors:Window", "BackgroundAlternate")
            .unwrap_or_else(|| recess_color(win_bg, is_dark, 0.04));
        let view_bg = ini_rgb(&ini, "Colors:View", "BackgroundNormal")
            .unwrap_or_else(|| elevate_color(win_bg, is_dark, 0.04));
        let view_alt = ini_rgb(&ini, "Colors:View", "BackgroundAlternate")
            .unwrap_or_else(|| elevate_color(view_bg, is_dark, 0.04));
        let btn_bg = ini_rgb(&ini, "Colors:Button", "BackgroundNormal").unwrap_or(view_bg);
        let fg = ini_rgb(&ini, "Colors:Window", "ForegroundNormal").unwrap_or(base.fg);
        let fg_muted =
            ini_rgb(&ini, "Colors:Window", "ForegroundInactive").unwrap_or(base.fg_muted);
        let accent = ini_rgb(&ini, "Colors:Selection", "BackgroundNormal").unwrap_or(base.accent);
        let accent_fg =
            ini_rgb(&ini, "Colors:Selection", "ForegroundNormal").unwrap_or(base.accent_fg);
        let link = ini_rgb(&ini, "Colors:Window", "ForegroundLink").unwrap_or(accent);
        let pos = ini_rgb(&ini, "Colors:Window", "ForegroundPositive").unwrap_or(base.pos);
        let warn = ini_rgb(&ini, "Colors:Window", "ForegroundNeutral").unwrap_or(base.warn);
        let danger = ini_rgb(&ini, "Colors:Window", "ForegroundNegative").unwrap_or(base.danger);
        let tip_bg = ini_rgb(&ini, "Colors:Tooltip", "BackgroundNormal").unwrap_or(view_bg);
        let tip_fg = ini_rgb(&ini, "Colors:Tooltip", "ForegroundNormal").unwrap_or(fg);

        let scheme_name = ini_str(&ini, "General", "ColorScheme")
            .map(|name| format!("{name} (kdeglobals)"))
            .unwrap_or_else(|| "kdeglobals".to_owned());
        let (ui_font_label, ui_pt) = ini_str(&ini, "General", "font")
            .and_then(parse_qt_font)
            .unwrap_or_else(|| ("system-ui 10 pt".to_owned(), FALLBACK_UI_PT));
        let (mono_font_label, mono_pt) = ini_str(&ini, "General", "fixed")
            .and_then(parse_qt_font)
            .unwrap_or_else(|| ("monospace 9.5 pt".to_owned(), FALLBACK_MONO_PT));

        Some(Self::from_core_roles(
            CoreRoles {
                win_bg,
                win_alt,
                view_bg,
                view_alt,
                btn_bg,
                fg,
                fg_muted,
                accent,
                accent_fg,
                link,
                pos,
                warn,
                danger,
                tip_bg,
                tip_fg,
            },
            scheme_name,
            ui_font_label,
            mono_font_label,
            ui_pt,
            mono_pt,
        ))
    }

    /// Parses `qt6ct.conf` / `qt5ct.conf` and its referenced `color_scheme_path` INI file.
    #[must_use]
    pub fn parse_qtct_conf(content: &str, config_dir: &Path, source_tag: &str) -> Option<Self> {
        let ini = parse_ini(content);
        let (ui_font_label, ui_pt) = ini_str(&ini, "Fonts", "general")
            .and_then(parse_qt_font)
            .unwrap_or_else(|| ("system-ui 10 pt".to_owned(), FALLBACK_UI_PT));
        let (mono_font_label, mono_pt) = ini_str(&ini, "Fonts", "fixed")
            .and_then(parse_qt_font)
            .unwrap_or_else(|| ("monospace 9.5 pt".to_owned(), FALLBACK_MONO_PT));
        let scheme_raw = ini_str(&ini, "Appearance", "color_scheme_path")?;
        let scheme_path = expand_qt_path(scheme_raw, config_dir);
        let scheme_content = fs::read_to_string(&scheme_path).ok()?;
        let scheme_ini = parse_ini(&scheme_content);
        let active_list = ini_str(&scheme_ini, "ColorScheme", "active_colors")?;
        let colors: Vec<Color32> = active_list
            .split(',')
            .filter_map(|token| parse_hex_argb(token.trim()))
            .collect();
        // QPalette::ColorRole order:
        // 0 WindowText, 1 Button, 9 Base, 10 Window, 12 Highlight, 13 HighlightedText,
        // 14 Link, 16 AlternateBase, 18 ToolTipBase, 19 ToolTipText.
        let win_bg = *colors.get(10)?;
        let is_dark = relative_luminance(win_bg) < 0.25;
        let base = if is_dark {
            Self::breeze_dark()
        } else {
            Self::breeze_light()
        };
        let fg = colors.first().copied().unwrap_or(base.fg);
        let btn_bg = colors.get(1).copied().unwrap_or(base.btn_bg);
        let view_bg = colors.get(9).copied().unwrap_or(base.view_bg);
        let accent = colors.get(12).copied().unwrap_or(base.accent);
        let accent_fg = colors.get(13).copied().unwrap_or(base.accent_fg);
        let link = colors.get(14).copied().unwrap_or(accent);
        let view_alt = colors
            .get(16)
            .copied()
            .unwrap_or_else(|| elevate_color(view_bg, is_dark, 0.04));
        let tip_bg = colors.get(18).copied().unwrap_or(view_bg);
        let tip_fg = colors.get(19).copied().unwrap_or(fg);
        let win_alt = recess_color(win_bg, is_dark, 0.04);
        let disabled_list = ini_str(&scheme_ini, "ColorScheme", "disabled_colors");
        let fg_muted = disabled_list
            .and_then(|list| list.split(',').next())
            .and_then(|token| parse_hex_argb(token.trim()))
            .unwrap_or(base.fg_muted);
        let name = scheme_path
            .file_stem()
            .map(|stem| format!("{} ({source_tag})", stem.to_string_lossy()))
            .unwrap_or_else(|| source_tag.to_owned());

        Some(Self::from_core_roles(
            CoreRoles {
                win_bg,
                win_alt,
                view_bg,
                view_alt,
                btn_bg,
                fg,
                fg_muted,
                accent,
                accent_fg,
                link,
                pos: base.pos,
                warn: base.warn,
                danger: base.danger,
                tip_bg,
                tip_fg,
            },
            name,
            ui_font_label,
            mono_font_label,
            ui_pt,
            mono_pt,
        ))
    }

    fn from_core_roles(
        roles: CoreRoles,
        source_label: String,
        ui_font_label: String,
        mono_font_label: String,
        ui_pt: f32,
        mono_pt: f32,
    ) -> Self {
        let is_dark = relative_luminance(roles.win_bg) < 0.25;
        let fg = ensure_contrast(roles.fg, roles.win_bg, MIN_TEXT_CONTRAST, is_dark);
        let fg_sec = mix_color(fg, roles.win_bg, 0.22);
        let fg_muted = ensure_contrast(roles.fg_muted, roles.win_bg, MIN_TEXT_CONTRAST, is_dark);
        let accent_fg = ensure_contrast(
            roles.accent_fg,
            roles.accent,
            MIN_TEXT_CONTRAST,
            relative_luminance(roles.accent) < 0.25,
        );
        let code_bg = recess_color(roles.view_bg, is_dark, 0.08);
        let btn_hover = elevate_color(roles.btn_bg, is_dark, 0.06);
        let hairline = mix_color(roles.win_bg, fg, 0.09);
        let border = mix_color(roles.win_bg, fg, 0.16);
        let border_strong = mix_color(roles.win_bg, fg, 0.26);

        Self {
            is_dark,
            source_label,
            ui_font_label,
            mono_font_label,
            ui_pt: ui_pt.clamp(8.5, 16.0),
            mono_pt: mono_pt.clamp(8.0, 15.0),
            win_bg: roles.win_bg,
            win_alt: roles.win_alt,
            view_bg: roles.view_bg,
            view_alt: roles.view_alt,
            code_bg,
            btn_bg: roles.btn_bg,
            btn_hover,
            fg,
            fg_sec,
            fg_muted,
            accent: roles.accent,
            accent_fg,
            accent_soft: alpha_tint(roles.accent, if is_dark { 33 } else { 26 }),
            link: roles.link,
            pos: roles.pos,
            pos_soft: alpha_tint(roles.pos, if is_dark { 28 } else { 23 }),
            warn: roles.warn,
            warn_soft: alpha_tint(roles.warn, if is_dark { 33 } else { 26 }),
            warn_border: alpha_tint(roles.warn, if is_dark { 108 } else { 97 }),
            danger: roles.danger,
            danger_soft: alpha_tint(roles.danger, if is_dark { 36 } else { 26 }),
            danger_border: alpha_tint(roles.danger, if is_dark { 140 } else { 128 }),
            tip_bg: roles.tip_bg,
            tip_fg: ensure_contrast(
                roles.tip_fg,
                roles.tip_bg,
                MIN_TEXT_CONTRAST,
                relative_luminance(roles.tip_bg) < 0.25,
            ),
            hairline,
            border,
            border_strong,
        }
    }

    /// Logical body font size derived from resolved OS points (`96 DPI` baseline).
    #[must_use]
    pub fn body_px(&self) -> f32 {
        (self.ui_pt * PT_TO_LOGICAL_PX).clamp(12.0, 18.0)
    }

    /// Logical monospace font size derived from resolved OS points.
    #[must_use]
    pub fn mono_px(&self) -> f32 {
        (self.mono_pt * PT_TO_LOGICAL_PX).clamp(11.0, 17.0)
    }

    /// Logical metadata font size (enforces `>= 10.5 px` floor).
    #[must_use]
    pub fn meta_px(&self) -> f32 {
        (self.body_px() - 1.5).max(META_MIN_PX)
    }

    /// Stores this theme in `ctx` and applies its `egui::Visuals` and `egui::Style`.
    pub fn apply_to_ctx(&self, ctx: &Context) {
        let radius = CornerRadius::same(CORNER_RADIUS_PX);
        let mut visuals = if self.is_dark {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        };
        visuals.panel_fill = self.win_bg;
        visuals.window_fill = self.view_bg;
        visuals.window_stroke = Stroke::new(1.0, self.border_strong);
        visuals.window_corner_radius = radius;
        visuals.window_shadow = Shadow {
            offset: [0, 6],
            blur: 16,
            spread: 0,
            color: Color32::from_black_alpha(if self.is_dark { 110 } else { 42 }),
        };
        visuals.popup_shadow = visuals.window_shadow;
        visuals.faint_bg_color = self.view_alt;
        visuals.extreme_bg_color = self.code_bg;
        visuals.override_text_color = Some(self.fg);
        visuals.weak_text_color = Some(self.fg_muted);
        visuals.hyperlink_color = self.link;
        visuals.warn_fg_color = self.warn;
        visuals.error_fg_color = self.danger;
        visuals.selection.bg_fill = self.accent_soft;
        visuals.selection.stroke = Stroke::new(1.0, self.accent);
        visuals.text_cursor.stroke = Stroke::new(1.5, self.accent);

        visuals.widgets.noninteractive.bg_fill = self.win_bg;
        visuals.widgets.noninteractive.weak_bg_fill = self.view_alt;
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, self.hairline);
        visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, self.fg);
        visuals.widgets.noninteractive.corner_radius = radius;

        visuals.widgets.inactive.bg_fill = self.btn_bg;
        visuals.widgets.inactive.weak_bg_fill = self.btn_bg;
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, self.border);
        visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, self.fg);
        visuals.widgets.inactive.corner_radius = radius;

        visuals.widgets.hovered.bg_fill = self.btn_hover;
        visuals.widgets.hovered.weak_bg_fill = self.btn_hover;
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, self.border_strong);
        visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, self.fg);
        visuals.widgets.hovered.corner_radius = radius;
        visuals.widgets.hovered.expansion = 0.0;

        visuals.widgets.active.bg_fill = self.accent_soft;
        visuals.widgets.active.weak_bg_fill = self.accent_soft;
        visuals.widgets.active.bg_stroke = Stroke::new(1.0, self.accent);
        visuals.widgets.active.fg_stroke = Stroke::new(1.0, self.fg);
        visuals.widgets.active.corner_radius = radius;
        visuals.widgets.active.expansion = 0.0;

        visuals.widgets.open.bg_fill = self.view_bg;
        visuals.widgets.open.weak_bg_fill = self.view_bg;
        visuals.widgets.open.bg_stroke = Stroke::new(1.0, self.accent);
        visuals.widgets.open.fg_stroke = Stroke::new(1.0, self.fg);
        visuals.widgets.open.corner_radius = radius;

        let body = self.body_px();
        let mono = self.mono_px();
        let meta = self.meta_px();
        let heading = body + 3.0;
        let button = (body - 0.8).max(11.5);

        ctx.global_style_mut(|style| {
            style.visuals = visuals;
            style.spacing.item_spacing = egui::vec2(8.0, 6.0);
            style.spacing.button_padding = egui::vec2(10.0, 5.0);
            style.spacing.window_margin = Margin::same(14);
            style.spacing.indent = 16.0;
            style.spacing.interact_size.y = 26.0;
            style.interaction.selectable_labels = true;
            style.text_styles.insert(
                TextStyle::Heading,
                FontId::new(heading, FontFamily::Proportional),
            );
            style
                .text_styles
                .insert(TextStyle::Body, FontId::new(body, FontFamily::Proportional));
            style.text_styles.insert(
                TextStyle::Button,
                FontId::new(button, FontFamily::Proportional),
            );
            style.text_styles.insert(
                TextStyle::Monospace,
                FontId::new(mono, FontFamily::Monospace),
            );
            style.text_styles.insert(
                TextStyle::Small,
                FontId::new(meta, FontFamily::Proportional),
            );
        });

        let id = theme_storage_id();
        ctx.data_mut(|data| data.insert_temp(id, self.clone()));
    }

    /// Reads the active [`HarutalTheme`] from `ctx`, falling back to Breeze Dark if not installed.
    #[must_use]
    pub fn from_ctx(ctx: &Context) -> Self {
        ctx.data(|data| data.get_temp::<Self>(theme_storage_id()))
            .unwrap_or_else(Self::breeze_dark)
    }

    /// Standard filled primary action button (accent fill, `accent_fg` text).
    pub fn primary_button(&self, label: impl Into<String>) -> egui::Button<'static> {
        egui::Button::new(
            egui::RichText::new(label.into())
                .color(self.accent_fg)
                .strong(),
        )
        .fill(self.accent)
        .stroke(Stroke::new(1.0, self.accent))
        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
    }

    /// Legible neutral disabled primary action button (avoids washed-out dark text on blue).
    pub fn disabled_primary_button(&self, label: impl Into<String>) -> egui::Button<'static> {
        egui::Button::new(egui::RichText::new(label.into()).color(self.fg_muted))
            .fill(self.btn_bg)
            .stroke(Stroke::new(1.0, self.border))
            .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
    }

    /// Opaque pre-blended background tint for added unified-diff rows.
    #[must_use]
    pub fn diff_add_bg(&self) -> Color32 {
        mix_color(
            self.code_bg,
            self.pos,
            if self.is_dark { 0.14 } else { 0.12 },
        )
    }

    /// Opaque pre-blended background tint for removed unified-diff rows.
    #[must_use]
    pub fn diff_del_bg(&self) -> Color32 {
        mix_color(
            self.code_bg,
            self.danger,
            if self.is_dark { 0.14 } else { 0.12 },
        )
    }

    /// Paints a fixed-height semantic pill directly without expanding to fill parent containers.
    pub fn paint_pill(
        &self,
        ui: &mut egui::Ui,
        text: &str,
        fg: Color32,
        bg: Color32,
        border: Color32,
    ) -> egui::Response {
        let font = FontId::new(self.meta_px(), FontFamily::Proportional);
        let galley = ui.painter().layout_no_wrap(text.to_owned(), font, fg);
        let pad = egui::vec2(6.0, 2.0);
        let size = egui::vec2(
            galley.size().x + pad.x * 2.0,
            (galley.size().y + pad.y * 2.0).max(18.0),
        );
        let (rect, response) = ui.allocate_exact_size(size, egui::Sense::hover());
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, text));
        let painter = ui.painter();
        painter.rect_filled(rect, CornerRadius::same(CORNER_RADIUS_PX), bg);
        if border != Color32::TRANSPARENT {
            painter.rect_stroke(
                rect,
                CornerRadius::same(CORNER_RADIUS_PX),
                Stroke::new(1.0, border),
                egui::StrokeKind::Inside,
            );
        }
        let text_pos = Pos2::new(
            rect.left() + (rect.width() - galley.size().x) * 0.5,
            rect.top() + (rect.height() - galley.size().y) * 0.5,
        );
        painter.galley(text_pos, galley, fg);
        response
    }

    /// Solid danger breaker button (`■ Stop`).
    pub fn danger_button(&self, label: impl Into<String>) -> egui::Button<'static> {
        egui::Button::new(
            egui::RichText::new(label.into())
                .color(Color32::WHITE)
                .strong(),
        )
        .fill(self.danger)
        .stroke(Stroke::new(1.0, self.danger))
        .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
    }

    /// Subtle danger outline button (`Deny` — distinct from solid `■ Stop`).
    pub fn danger_outline_button(&self, label: impl Into<String>) -> egui::Button<'static> {
        egui::Button::new(egui::RichText::new(label.into()).color(self.danger))
            .fill(Color32::TRANSPARENT)
            .stroke(Stroke::new(1.0, self.danger_border))
            .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
    }

    /// Quiet borderless button (reveals surface on hover).
    pub fn quiet_button(&self, label: impl Into<String>, active: bool) -> egui::Button<'static> {
        let fill = if active {
            self.view_bg
        } else {
            Color32::TRANSPARENT
        };
        let stroke = if active {
            Stroke::new(1.0, self.border)
        } else {
            Stroke::NONE
        };
        let color = if active { self.fg } else { self.fg_sec };
        egui::Button::new(egui::RichText::new(label.into()).color(color))
            .fill(fill)
            .stroke(stroke)
            .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
    }

    /// Renders a uniform underline tab button (zero font-weight shift on selection).
    pub fn tab_button(&self, ui: &mut egui::Ui, label: &str, active: bool) -> egui::Response {
        let color = if active { self.fg } else { self.fg_muted };
        let response = ui.add(
            egui::Button::new(egui::RichText::new(label).color(color))
                .fill(Color32::TRANSPARENT)
                .stroke(Stroke::NONE)
                .corner_radius(CornerRadius::ZERO),
        );
        if active {
            let rect = response.rect;
            ui.painter().line_segment(
                [
                    Pos2::new(rect.left() + 4.0, rect.bottom() - 1.0),
                    Pos2::new(rect.right() - 4.0, rect.bottom() - 1.0),
                ],
                Stroke::new(2.0, self.accent),
            );
        }
        response
    }

    /// Renders a compact semantic status badge (exception-only).
    pub fn badge(&self, ui: &mut egui::Ui, label: &str, bg: Color32, fg: Color32) {
        egui::Frame::new()
            .fill(bg)
            .corner_radius(CornerRadius::same(CORNER_RADIUS_PX))
            .inner_margin(Margin::symmetric(7, 2))
            .show(ui, |ui| {
                ui.label(egui::RichText::new(label).small().strong().color(fg));
            });
    }
}

/// Paints Harutal's canonical **Pinch H** brand logo (`docs/design/branding/harutal-logo.svg`).
///
/// Both outer rails use `fg` (`Window.ForegroundNormal`) and the center core bar uses `accent`
/// (`Selection.BackgroundNormal`).
pub fn paint_pinch_h_logo(painter: &Painter, rect: Rect, fg: Color32, accent: Color32) {
    let sx = rect.width() / 64.0;
    let sy = rect.height() / 64.0;
    let pt = |x: f32, y: f32| Pos2::new(rect.left() + x * sx, rect.top() + y * sy);

    // Left pinched rail: M8 8 H16 V16 L24 24 V40 L16 48 V56 H8 Z
    // Split into 3 convex pieces (top shaft + middle waist + bottom shaft) so egui convex_polygon renders crisply.
    painter.rect_filled(Rect::from_min_max(pt(8.0, 8.0), pt(16.0, 56.0)), 0.0, fg);
    painter.add(Shape::convex_polygon(
        vec![
            pt(16.0, 16.0),
            pt(24.0, 24.0),
            pt(24.0, 40.0),
            pt(16.0, 48.0),
        ],
        fg,
        Stroke::NONE,
    ));

    // Right pinched rail: M56 8 H48 V16 L40 24 V40 L48 48 V56 H56 Z
    painter.rect_filled(Rect::from_min_max(pt(48.0, 8.0), pt(56.0, 56.0)), 0.0, fg);
    painter.add(Shape::convex_polygon(
        vec![
            pt(48.0, 16.0),
            pt(40.0, 24.0),
            pt(40.0, 40.0),
            pt(48.0, 48.0),
        ],
        fg,
        Stroke::NONE,
    ));

    // Center accent core: x=28 y=24 width=8 height=16
    painter.rect_filled(
        Rect::from_min_max(pt(28.0, 24.0), pt(36.0, 40.0)),
        0.0,
        accent,
    );
}

/// Computes the WCAG 2.1 contrast ratio between two opaque RGB colors (`1.0..=21.0`).
#[must_use]
pub fn contrast_ratio(a: Color32, b: Color32) -> f64 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

#[derive(Debug, Clone, Copy)]
struct CoreRoles {
    win_bg: Color32,
    win_alt: Color32,
    view_bg: Color32,
    view_alt: Color32,
    btn_bg: Color32,
    fg: Color32,
    fg_muted: Color32,
    accent: Color32,
    accent_fg: Color32,
    link: Color32,
    pos: Color32,
    warn: Color32,
    danger: Color32,
    tip_bg: Color32,
    tip_fg: Color32,
}

fn theme_storage_id() -> egui::Id {
    egui::Id::unique("harutal_os_theme")
}

fn xdg_config_home() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME")
        && !dir.is_empty()
    {
        return Some(PathBuf::from(dir));
    }
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config"))
}

fn parse_ini(content: &str) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut map: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut section = String::new();
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(inner) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            section = inner.trim().to_owned();
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            map.entry(section.clone())
                .or_default()
                .insert(key.trim().to_owned(), value.trim().to_owned());
        }
    }
    map
}

fn ini_str<'a>(
    ini: &'a BTreeMap<String, BTreeMap<String, String>>,
    section: &str,
    key: &str,
) -> Option<&'a str> {
    ini.get(section)?.get(key).map(String::as_str)
}

fn ini_rgb(
    ini: &BTreeMap<String, BTreeMap<String, String>>,
    section: &str,
    key: &str,
) -> Option<Color32> {
    let raw = ini_str(ini, section, key)?;
    let mut parts = raw.split(',').map(|part| part.trim().parse::<u8>().ok());
    let r = parts.next()??;
    let g = parts.next()??;
    let b = parts.next()??;
    Some(Color32::from_rgb(r, g, b))
}

fn parse_hex_argb(token: &str) -> Option<Color32> {
    let hex = token.strip_prefix('#')?;
    match hex.len() {
        6 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            Some(Color32::from_rgb(r, g, b))
        }
        8 => {
            // Qt color schemes store #AARRGGBB.
            let r = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let g = u8::from_str_radix(&hex[4..6], 16).ok()?;
            let b = u8::from_str_radix(&hex[6..8], 16).ok()?;
            Some(Color32::from_rgb(r, g, b))
        }
        _ => None,
    }
}

fn parse_qt_font(raw: &str) -> Option<(String, f32)> {
    let clean = raw.trim().trim_matches('"');
    let mut parts = clean.split(',');
    let family = parts.next()?.trim();
    let size = parts.next()?.trim().parse::<f32>().ok()?;
    if family.is_empty() || !size.is_finite() || size <= 0.0 {
        return None;
    }
    Some((
        format!("{family} {size:.1} pt").replace(".0 pt", " pt"),
        size,
    ))
}

fn expand_qt_path(raw: &str, config_dir: &Path) -> PathBuf {
    let trimmed = raw.trim().trim_matches('"');
    if let Some(rest) = trimmed.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    let path = PathBuf::from(trimmed);
    if path.is_absolute() {
        path
    } else {
        config_dir.join(path)
    }
}

fn srgb_channel(byte: u8) -> f64 {
    let c = f64::from(byte) / 255.0;
    if c <= 0.03928 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn relative_luminance(color: Color32) -> f64 {
    0.2126 * srgb_channel(color.r())
        + 0.7152 * srgb_channel(color.g())
        + 0.0722 * srgb_channel(color.b())
}

/// Centers a bounded reading column inside `ui` using exact `f32` padding.
///
/// Unlike `Margin::symmetric(pad as i8, 0)` (which overflows `i8::MAX = 127` on wide viewports)
/// and bare `ui.set_max_width(max_width)` (which widens narrow viewports), this helper always
/// clamps content width to `<= available_width` so portrait viewports (`480 px`) never clip.
pub fn centered_column<R>(
    ui: &mut egui::Ui,
    max_width: f32,
    min_pad: f32,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let avail = ui.available_width().max(1.0);
    let content_w = (avail - min_pad * 2.0).min(max_width).max(120.0).min(avail);
    let left_pad = ((avail - content_w) * 0.5).max(0.0).floor();
    let orig_spacing_x = ui.spacing().item_spacing.x;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        if left_pad > 0.0 {
            ui.add_space(left_pad);
        }
        ui.allocate_ui_with_layout(
            egui::vec2(content_w, 0.0),
            egui::Layout::top_down(egui::Align::LEFT),
            |ui| {
                ui.spacing_mut().item_spacing.x = orig_spacing_x;
                ui.set_width(content_w);
                ui.set_max_width(content_w);
                add_contents(ui)
            },
        )
        .inner
    })
    .inner
}

/// Blends `a` toward `b` by `t` in `0.0..=1.0` in sRGB space.
#[must_use]
pub fn mix_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let inv = 1.0 - t;
    let blend = |x: u8, y: u8| -> u8 { (f32::from(x) * inv + f32::from(y) * t).round() as u8 };
    Color32::from_rgb(
        blend(a.r(), b.r()),
        blend(a.g(), b.g()),
        blend(a.b(), b.b()),
    )
}

fn recess_color(base: Color32, is_dark: bool, amount: f32) -> Color32 {
    let target = if is_dark {
        Color32::BLACK
    } else {
        Color32::from_rgb(0xd8, 0xdc, 0xe0)
    };
    mix_color(base, target, amount)
}

fn elevate_color(base: Color32, is_dark: bool, amount: f32) -> Color32 {
    let target = if is_dark {
        Color32::WHITE
    } else {
        Color32::from_rgb(0xc8, 0xd2, 0xdc)
    };
    mix_color(base, target, amount)
}

fn alpha_tint(color: Color32, alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
}

fn ensure_contrast(fg: Color32, bg: Color32, min_ratio: f64, is_dark_bg: bool) -> Color32 {
    if contrast_ratio(fg, bg) >= min_ratio {
        return fg;
    }
    let target = if is_dark_bg {
        Color32::WHITE
    } else {
        Color32::BLACK
    };
    let mut step = 0.05_f32;
    while step <= 1.0 {
        let candidate = mix_color(fg, target, step);
        if contrast_ratio(candidate, bg) >= min_ratio {
            return candidate;
        }
        step += 0.05;
    }
    target
}

#[cfg(test)]
mod tests {
    use super::*;

    const BREEZE_DARK_INI: &str = r#"
[General]
ColorScheme=BreezeDark
font=Noto Sans,10,-1,5,400,0,0,0,0,0
fixed=JetBrains Mono,9.5,-1,5,400,0,0,0,0,0

[Colors:Window]
BackgroundNormal=27,30,32
BackgroundAlternate=22,25,27
ForegroundNormal=239,240,241
ForegroundInactive=127,137,147
ForegroundLink=91,192,243
ForegroundPositive=46,204,113
ForegroundNeutral=246,116,0
ForegroundNegative=218,68,83

[Colors:View]
BackgroundNormal=32,36,39
BackgroundAlternate=37,41,45

[Colors:Button]
BackgroundNormal=38,42,46

[Colors:Selection]
BackgroundNormal=61,174,233
ForegroundNormal=9,19,24

[Colors:Tooltip]
BackgroundNormal=36,40,44
ForegroundNormal=239,240,241
"#;

    const BREEZE_LIGHT_INI: &str = r#"
[General]
ColorScheme=BreezeLight
font=Noto Sans,10,-1,5,400,0,0,0,0,0
fixed=Hack,9.5,-1,5,400,0,0,0,0,0

[Colors:Window]
BackgroundNormal=246,247,248
BackgroundAlternate=236,238,240
ForegroundNormal=32,35,38
ForegroundInactive=140,145,150
ForegroundLink=18,119,196
ForegroundPositive=26,127,69
ForegroundNeutral=184,86,0
ForegroundNegative=198,40,57

[Colors:View]
BackgroundNormal=255,255,255
BackgroundAlternate=239,241,243

[Colors:Selection]
BackgroundNormal=29,153,243
ForegroundNormal=255,255,255
"#;

    const GRUVBOX_DARK_INI: &str = r#"
[General]
ColorScheme=GruvboxDark

[Colors:Window]
BackgroundNormal=40,40,40
BackgroundAlternate=31,32,32
ForegroundNormal=235,219,178
ForegroundInactive=146,131,116
ForegroundPositive=184,187,38
ForegroundNeutral=250,189,47
ForegroundNegative=251,73,52

[Colors:Selection]
BackgroundNormal=131,165,152
ForegroundNormal=29,32,33
"#;

    #[test]
    fn parses_kdeglobals_breeze_dark_light_and_gruvbox_with_aa_contrast() {
        for (name, ini, expected_dark) in [
            ("BreezeDark", BREEZE_DARK_INI, true),
            ("BreezeLight", BREEZE_LIGHT_INI, false),
            ("GruvboxDark", GRUVBOX_DARK_INI, true),
        ] {
            let theme = HarutalTheme::parse_kdeglobals(ini).expect("valid kdeglobals");
            assert_eq!(theme.is_dark, expected_dark, "{name} dark mode mismatch");
            assert!(
                contrast_ratio(theme.fg, theme.win_bg) >= MIN_TEXT_CONTRAST,
                "{name} primary contrast below 4.5"
            );
            assert!(
                contrast_ratio(theme.fg_muted, theme.win_bg) >= MIN_TEXT_CONTRAST,
                "{name} muted contrast below 4.5 (guard failed)"
            );
            assert!(
                theme.source_label.contains(name),
                "source label should include scheme name: {}",
                theme.source_label
            );
        }
    }

    #[test]
    fn parses_qt6ct_color_scheme_and_fonts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let qt_dir = dir.path().join("qt6ct");
        let colors_dir = qt_dir.join("colors");
        fs::create_dir_all(&colors_dir).expect("mkdir");
        let scheme = colors_dir.join("catppuccin.conf");
        fs::write(
            &scheme,
            "[ColorScheme]\nactive_colors=#ffcdd6f4, #ff2a2b3d, #ff34354b, #ff313244, #ff181825, #ff232336, #ffcdd6f4, #ffffffff, #ffcdd6f4, #ff232336, #ff1e1e2e, #ff11111b, #ff89b4fa, #ff11111b, #ff89dceb, #fff5c2e7, #ff28283d, #ff1e1e2e, #ff26273a, #ffcdd6f4\ndisabled_colors=#ff7f849c\n",
        )
        .expect("write scheme");
        fs::write(
            qt_dir.join("qt6ct.conf"),
            format!(
                "[Appearance]\ncolor_scheme_path={}\n[Fonts]\ngeneral=\"Inter,11,-1,5,400\"\nfixed=\"JetBrains Mono,10,-1,5,400\"\n",
                scheme.display()
            ),
        )
        .expect("write qt6ct");

        let theme = HarutalTheme::detect_from_config_dir(dir.path(), false);
        assert!(theme.is_dark, "catppuccin mocha is dark");
        assert_eq!(theme.win_bg, Color32::from_rgb(0x1e, 0x1e, 0x2e));
        assert_eq!(theme.accent, Color32::from_rgb(0x89, 0xb4, 0xfa));
        assert_eq!(theme.ui_font_label, "Inter 11 pt");
        assert_eq!(theme.mono_font_label, "JetBrains Mono 10 pt");
        assert!(
            contrast_ratio(theme.fg_muted, theme.win_bg) >= MIN_TEXT_CONTRAST,
            "muted ink contrast guarded"
        );
    }

    #[test]
    fn fallback_palettes_meet_aa_contrast_and_apply_to_egui_ctx() {
        let ctx = Context::default();
        for theme in [HarutalTheme::breeze_dark(), HarutalTheme::breeze_light()] {
            assert!(
                contrast_ratio(theme.fg, theme.win_bg) >= MIN_TEXT_CONTRAST,
                "fallback primary contrast"
            );
            assert!(
                contrast_ratio(theme.fg_muted, theme.win_bg) >= MIN_TEXT_CONTRAST,
                "fallback muted contrast"
            );
            theme.apply_to_ctx(&ctx);
            assert_eq!(ctx.global_style().visuals.dark_mode, theme.is_dark);
            assert_eq!(HarutalTheme::from_ctx(&ctx), theme);
        }
    }
}
