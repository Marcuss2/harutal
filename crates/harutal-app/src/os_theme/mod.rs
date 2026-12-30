//! Native Linux Qt/KDE color palette, OS font sizing, WCAG contrast guard, and brand painter.
//!
//! Resolves the user's desktop color scheme without linking Qt C++ libraries:
//! 1. `$XDG_CONFIG_HOME/kdeglobals` (KDE Plasma Breeze / custom color schemes)
//! 2. `$XDG_CONFIG_HOME/qt6ct/qt6ct.conf` or `qt5ct/qt5ct.conf` (`color_scheme_path` + fonts)
//! 3. XDG Desktop Portal `org.freedesktop.portal.Settings` (`color-scheme` + `accent-color`)
//! 4. Calibrated Breeze Dark / Breeze Light fallback matching `docs/design/ui-blueprint/ui-tokens.toml`
//!
//! After resolving any external palette, a WCAG contrast guard verifies primary and muted text
//! against the window background (`>= 4.5:1`), adjusting only derived ink when a custom theme
//! would otherwise fail legibility.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use ashpd::desktop::settings::{ColorScheme as PortalColorScheme, Settings as PortalSettings};
use egui::epaint::{CornerRadius, Shadow, Shape};
use egui::{
    Color32, Context, CursorIcon, FontData, FontDefinitions, FontFamily, FontId, Margin, Painter,
    Pos2, Rect, Response, RichText, Sense, Stroke, TextStyle, Ui, Vec2, Widget,
};
use futures_util::StreamExt as _;
use tokio::sync::mpsc;

/// Bundled SIL OFL-1.1 sans-serif fallback font (`Noto Sans Regular`).
const BUNDLED_SANS_REGULAR: &[u8] = include_bytes!("../../assets/fonts/NotoSans-Regular.ttf");
/// Bundled SIL OFL-1.1 bold brand wordmark font (`Noto Sans Bold`).
const BUNDLED_BRAND_BOLD: &[u8] = include_bytes!("../../assets/fonts/NotoSans-Bold.ttf");
/// Bundled SIL OFL-1.1 monospace fallback font (`Source Code Pro Regular`).
const BUNDLED_MONO_REGULAR: &[u8] = include_bytes!("../../assets/fonts/SourceCodePro-Regular.otf");
/// Maximum font file size read when loading an OS-configured font from disk (16 MiB).
const MAX_OS_FONT_BYTES: u64 = 16 * 1024 * 1024;
/// Dedicated font family name for Harutal's bundled brand wordmark.
pub const BRAND_FONT_FAMILY: &str = "harutal_brand";
/// Dedicated font family name for Harutal's bundled Phosphor icon font.
///
/// Always bind Phosphor Private Use Area glyphs to this family rather than
/// `FontFamily::Proportional`, because Nerd Fonts and patched Linux OS fonts share the
/// same PUA codepoints and would otherwise replace Phosphor icons with unrelated glyphs.
pub const PHOSPHOR_FONT_FAMILY: &str = "phosphor";

/// Returns the dedicated [`FontFamily`] bound directly to Harutal's bundled Phosphor icon font.
#[must_use]
pub fn phosphor_family() -> FontFamily {
    FontFamily::Name(Arc::from(PHOSPHOR_FONT_FAMILY))
}

/// Custom vector icons painted directly via [`egui::Painter`] so they stay razor-sharp at
/// any DPI and can never collide with OS font glyphs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectorIcon {
    /// Custom geometric twin-wing send dart aligned to Harutal's sharp technical aesthetic.
    Send,
}

/// Default logical corner radius (`2 px`) for Swiss Technical Instrument geometry.
pub const CORNER_RADIUS_PX: u8 = 2;
/// Default left sidebar width in logical pixels (`ui-tokens.toml`).
pub const SIDEBAR_DEFAULT_WIDTH: f32 = 248.0;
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
/// Maximum centered session-stage column width shared by the Context Tape, timeline,
/// approval gate, and composer.
pub const READING_MAX_WIDTH: f32 = 1400.0;
/// Maximum centered column width for hairline-divided Settings rows.
pub const SETTINGS_MAX_WIDTH: f32 = 820.0;
/// Slim top header bar height in logical pixels.
pub const TOP_BAR_HEIGHT: f32 = 40.0;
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
    /// Resolved OS UI font family name (when read from `kdeglobals` / `qt6ct`).
    pub ui_font_family: Option<String>,
    /// Resolved OS monospace font family name (when read from `kdeglobals` / `qt6ct`).
    pub mono_font_family: Option<String>,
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
    /// Neutral button hover fill (hue-harmonized toward foreground).
    pub btn_hover: Color32,
    /// Subtle hue-harmonized hover surface for quiet controls, tabs, and list rows.
    pub hover_surface: Color32,
    /// Recessed hover surface behind a whole timeline message block.
    ///
    /// A visible step *down* from the canvas: hovering a message must read as a calm band, never
    /// as a second user bubble, so it stays darker than the canvas on dark schemes instead of
    /// mixing up toward the foreground. The step is taken from `win_bg` itself (not from
    /// `win_alt`), because Qt schemes routinely place `Window.BackgroundAlternate` a hair below
    /// `Window.BackgroundNormal`, which would make any mix toward it indistinguishable from the
    /// canvas.
    pub block_hover_surface: Color32,
    /// Calm resting surface behind assistant responses — half a step from the canvas toward
    /// `view_bg` so agent prose reads as a quiet panel instead of a bright highlight.
    pub response_surface: Color32,

    /// Primary foreground ink (`Colors:Window.ForegroundNormal`).
    pub fg: Color32,
    /// Secondary foreground ink.
    pub fg_sec: Color32,
    /// Muted metadata ink (`Colors:Window.ForegroundInactive`, contrast-guarded >= 4.5:1).
    pub fg_muted: Color32,

    /// Primary accent fill (`Colors:Selection.BackgroundNormal`, contrast-guarded).
    pub accent: Color32,
    /// Hover lift for filled primary accent buttons.
    pub accent_hover: Color32,
    /// Active/pressed tone for filled primary accent buttons.
    pub accent_active: Color32,
    /// Foreground ink painted on top of `accent` (`Colors:Selection.ForegroundNormal`).
    pub accent_fg: Color32,
    /// Soft translucent accent tint.
    pub accent_soft: Color32,
    /// Link ink (`Colors:Window.ForegroundLink`, contrast-guarded >= 4.5:1).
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
    /// Hover lift for filled danger buttons.
    pub danger_hover: Color32,
    /// Active/pressed tone for filled danger buttons.
    pub danger_active: Color32,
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

/// Appearance preference read from the XDG Desktop Portal (`org.freedesktop.portal.Settings`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PortalAppearance {
    /// Preferred color scheme (`Some(true)` = dark, `Some(false)` = light, `None` = no preference).
    pub prefer_dark: Option<bool>,
    /// System accent color reported by `org.freedesktop.appearance.accent-color`, when present.
    pub accent: Option<Color32>,
}

impl HarutalTheme {
    /// Returns Harutal's calibrated Breeze Dark fallback palette.
    #[must_use]
    pub fn breeze_dark() -> Self {
        let mut theme = Self::from_core_roles(
            CoreRoles {
                win_bg: Color32::from_rgb(0x18, 0x1a, 0x1c),
                win_alt: Color32::from_rgb(0x13, 0x15, 0x17),
                view_bg: Color32::from_rgb(0x1f, 0x22, 0x26),
                view_alt: Color32::from_rgb(0x25, 0x29, 0x2e),
                btn_bg: Color32::from_rgb(0x26, 0x2a, 0x2f),
                fg: Color32::from_rgb(0xec, 0xee, 0xef),
                fg_muted: Color32::from_rgb(0x84, 0x8d, 0x97),
                accent: Color32::from_rgb(0x3d, 0xae, 0xe9),
                accent_fg: Color32::from_rgb(0x08, 0x13, 0x19),
                link: Color32::from_rgb(0x5b, 0xc0, 0xf3),
                pos: Color32::from_rgb(0x2e, 0xcc, 0x71),
                warn: Color32::from_rgb(0xf6, 0x74, 0x00),
                danger: Color32::from_rgb(0xda, 0x44, 0x53),
                tip_bg: Color32::from_rgb(0x1f, 0x22, 0x26),
                tip_fg: Color32::from_rgb(0xec, 0xee, 0xef),
            },
            "Breeze Dark (fallback)".to_owned(),
            "Noto Sans 10 pt (fallback)".to_owned(),
            "Source Code Pro 9.5 pt (fallback)".to_owned(),
            None,
            None,
            FALLBACK_UI_PT,
            FALLBACK_MONO_PT,
        );
        theme.code_bg = Color32::from_rgb(0x11, 0x13, 0x15);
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
            "Noto Sans 10 pt (fallback)".to_owned(),
            "Source Code Pro 9.5 pt (fallback)".to_owned(),
            None,
            None,
            FALLBACK_UI_PT,
            FALLBACK_MONO_PT,
        );
        theme.code_bg = Color32::from_rgb(0xee, 0xf0, 0xf2);
        theme
    }

    /// Resolves the theme from the live Linux environment (`kdeglobals` → `qt6ct` → `qt5ct` → fallback).
    #[must_use]
    pub fn detect_from_env(prefer_light: bool) -> Self {
        Self::detect_from_env_with_portal(prefer_light, None)
    }

    /// Resolves the theme from the live Linux environment with an optional XDG Desktop Portal
    /// appearance snapshot. Honors `QT_QPA_PLATFORMTHEME` (`qt6ct` / `qt5ct`) before `kdeglobals`.
    #[must_use]
    pub fn detect_from_env_with_portal(
        prefer_light: bool,
        portal: Option<PortalAppearance>,
    ) -> Self {
        let config_home = xdg_config_home();
        let platform_theme = std::env::var("QT_QPA_PLATFORMTHEME").ok();
        if let Some(dir) = config_home.as_deref() {
            return Self::detect_from_config_dir_with_platform_theme(
                dir,
                prefer_light,
                portal,
                platform_theme.as_deref(),
            );
        }
        Self::fallback_with_portal(prefer_light, portal)
    }

    /// Resolves the theme from an explicit XDG config root (used by tests and `detect_from_env`).
    #[must_use]
    pub fn detect_from_config_dir(config_dir: &Path, prefer_light: bool) -> Self {
        Self::detect_from_config_dir_with_portal(config_dir, prefer_light, None)
    }

    /// Resolves the theme from an explicit XDG config root plus an optional XDG Portal snapshot.
    #[must_use]
    pub fn detect_from_config_dir_with_portal(
        config_dir: &Path,
        prefer_light: bool,
        portal: Option<PortalAppearance>,
    ) -> Self {
        Self::detect_from_config_dir_with_platform_theme(config_dir, prefer_light, portal, None)
    }

    /// Resolves the theme honoring an explicit `QT_QPA_PLATFORMTHEME` value (`qt6ct` / `qt5ct`).
    #[must_use]
    pub fn detect_from_config_dir_with_platform_theme(
        config_dir: &Path,
        prefer_light: bool,
        portal: Option<PortalAppearance>,
        platform_theme: Option<&str>,
    ) -> Self {
        let qt_order: &[&str] = match platform_theme.map(str::trim) {
            Some("qt6ct") => &["qt6ct", "kdeglobals", "qt5ct"],
            Some("qt5ct") => &["qt5ct", "kdeglobals", "qt6ct"],
            _ => &["kdeglobals", "qt6ct", "qt5ct"],
        };
        let mut fallback_fonts: Option<QtFonts> = None;
        for source in qt_order {
            if *source == "kdeglobals" {
                let kdeglobals = config_dir.join("kdeglobals");
                if let Ok(content) = fs::read_to_string(&kdeglobals)
                    && let Some(mut theme) = Self::parse_kdeglobals(&content)
                {
                    if let Some(fonts) = &fallback_fonts {
                        if theme.ui_font_family.is_none() && fonts.ui_family.is_some() {
                            theme.ui_font_family.clone_from(&fonts.ui_family);
                            theme.ui_font_label.clone_from(&fonts.ui_label);
                            theme.ui_pt = fonts.ui_pt.clamp(8.5, 16.0);
                        }
                        if theme.mono_font_family.is_none() && fonts.mono_family.is_some() {
                            theme.mono_font_family.clone_from(&fonts.mono_family);
                            theme.mono_font_label.clone_from(&fonts.mono_label);
                            theme.mono_pt = fonts.mono_pt.clamp(8.0, 15.0);
                        }
                    }
                    return theme;
                }
            } else {
                let conf_path = config_dir.join(source).join(format!("{source}.conf"));
                if let Ok(content) = fs::read_to_string(&conf_path) {
                    if let Some(theme) = Self::parse_qtct_conf(&content, config_dir, source) {
                        return theme;
                    }
                    if fallback_fonts.is_none() {
                        fallback_fonts = Some(parse_qtct_fonts(&content));
                    }
                }
            }
        }
        let mut theme = Self::fallback_with_portal(prefer_light, portal);
        if let Some(fonts) = fallback_fonts {
            if fonts.ui_family.is_some() {
                theme.ui_font_family = fonts.ui_family;
                theme.ui_font_label = fonts.ui_label;
                theme.ui_pt = fonts.ui_pt.clamp(8.5, 16.0);
            }
            if fonts.mono_family.is_some() {
                theme.mono_font_family = fonts.mono_family;
                theme.mono_font_label = fonts.mono_label;
                theme.mono_pt = fonts.mono_pt.clamp(8.0, 15.0);
            }
        }
        theme
    }

    /// Builds a contrast-guarded theme from an XDG Desktop Portal appearance snapshot.
    #[must_use]
    pub fn from_portal(appearance: PortalAppearance, fallback_prefer_light: bool) -> Self {
        let is_dark = match appearance.prefer_dark {
            Some(dark) => dark,
            None => !fallback_prefer_light,
        };
        let base = if is_dark {
            Self::breeze_dark()
        } else {
            Self::breeze_light()
        };
        let label = if is_dark {
            "XDG Desktop Portal (dark)"
        } else {
            "XDG Desktop Portal (light)"
        };
        let accent = appearance.accent.unwrap_or(base.accent);
        let mut theme = Self::from_core_roles(
            CoreRoles {
                win_bg: base.win_bg,
                win_alt: base.win_alt,
                view_bg: base.view_bg,
                view_alt: base.view_alt,
                btn_bg: base.btn_bg,
                fg: base.fg,
                fg_muted: base.fg_muted,
                accent,
                accent_fg: base.accent_fg,
                link: appearance.accent.unwrap_or(base.link),
                pos: base.pos,
                warn: base.warn,
                danger: base.danger,
                tip_bg: base.tip_bg,
                tip_fg: base.tip_fg,
            },
            label.to_owned(),
            base.ui_font_label,
            base.mono_font_label,
            base.ui_font_family,
            base.mono_font_family,
            base.ui_pt,
            base.mono_pt,
        );
        theme.code_bg = base.code_bg;
        theme
    }

    fn fallback_with_portal(prefer_light: bool, portal: Option<PortalAppearance>) -> Self {
        if let Some(appearance) = portal
            && (appearance.prefer_dark.is_some() || appearance.accent.is_some())
        {
            return Self::from_portal(appearance, prefer_light);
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
        let (ui_font_family, ui_font_label, ui_pt) = ini_str(&ini, "General", "font")
            .and_then(parse_qt_font)
            .map_or_else(
                || {
                    (
                        None,
                        "Noto Sans 10 pt (fallback)".to_owned(),
                        FALLBACK_UI_PT,
                    )
                },
                |(fam, label, pt)| (Some(fam), label, pt),
            );
        let (mono_font_family, mono_font_label, mono_pt) = ini_str(&ini, "General", "fixed")
            .and_then(parse_qt_font)
            .map_or_else(
                || {
                    (
                        None,
                        "Source Code Pro 9.5 pt (fallback)".to_owned(),
                        FALLBACK_MONO_PT,
                    )
                },
                |(fam, label, pt)| (Some(fam), label, pt),
            );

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
            ui_font_family,
            mono_font_family,
            ui_pt,
            mono_pt,
        ))
    }

    /// Parses `qt6ct.conf` / `qt5ct.conf` and its referenced `color_scheme_path` INI file.
    #[must_use]
    pub fn parse_qtct_conf(content: &str, config_dir: &Path, source_tag: &str) -> Option<Self> {
        let ini = parse_ini(content);
        if ini_str(&ini, "Appearance", "custom_palette")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("false"))
        {
            return None;
        }
        let fonts = parse_qtct_fonts(content);
        let (ui_font_family, ui_font_label, ui_pt) = (fonts.ui_family, fonts.ui_label, fonts.ui_pt);
        let (mono_font_family, mono_font_label, mono_pt) =
            (fonts.mono_family, fonts.mono_label, fonts.mono_pt);
        let scheme_raw = ini_str(&ini, "Appearance", "color_scheme_path")?.trim();
        if scheme_raw.is_empty() {
            return None;
        }
        let scheme_path = resolve_qtct_scheme_path(scheme_raw, config_dir, source_tag)?;
        let scheme_content = fs::read_to_string(&scheme_path).ok()?;
        let scheme_ini = parse_ini(&scheme_content);
        let active_list = ini_str(&scheme_ini, "ColorScheme", "active_colors")?;
        let colors: Vec<Color32> = active_list
            .split(',')
            .filter_map(|token| parse_hex_argb(token.trim()))
            .collect();
        // QPalette::ColorRole order (Qt 6.6+):
        // 0 WindowText, 1 Button, 9 Base, 10 Window, 12 Highlight, 13 HighlightedText,
        // 14 Link, 16 AlternateBase, 18 ToolTipBase, 19 ToolTipText, 20 PlaceholderText, 21 Accent.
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
        let accent = colors
            .get(21)
            .or_else(|| colors.get(12))
            .copied()
            .unwrap_or(base.accent);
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
        let disabled_first = disabled_list
            .and_then(|list| list.split(',').next())
            .and_then(|token| parse_hex_argb(token.trim()));
        let fg_muted = colors
            .get(20)
            .copied()
            .or(disabled_first)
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
            ui_font_family,
            mono_font_family,
            ui_pt,
            mono_pt,
        ))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Normalizes parsed Qt/KDE color roles and font metadata into one contrast-guarded HarutalTheme."
    )]
    fn from_core_roles(
        roles: CoreRoles,
        source_label: String,
        ui_font_label: String,
        mono_font_label: String,
        ui_font_family: Option<String>,
        mono_font_family: Option<String>,
        ui_pt: f32,
        mono_pt: f32,
    ) -> Self {
        let win_bg = roles.win_bg;
        let is_dark = relative_luminance(win_bg) < 0.25;
        let win_lum = relative_luminance(win_bg);

        // Normalize surface ladder so quirky KDE/Qt schemes never invert sidebar/composer/footer
        // contrast or produce glaring light-grey composer bars on dark themes.
        let win_alt = if is_dark {
            if relative_luminance(roles.win_alt) < win_lum {
                roles.win_alt
            } else {
                recess_color(win_bg, true, 0.16)
            }
        } else if relative_luminance(roles.win_alt) < win_lum {
            roles.win_alt
        } else {
            recess_color(win_bg, false, 0.04)
        };
        let view_bg = {
            let delta = (relative_luminance(roles.view_bg) - win_lum).abs();
            if delta > 0.14 {
                elevate_color(win_bg, is_dark, 0.05)
            } else {
                roles.view_bg
            }
        };
        let view_lum = relative_luminance(view_bg);
        let view_alt = {
            let delta = (relative_luminance(roles.view_alt) - view_lum).abs();
            if delta > 0.06 || delta < 0.002 {
                if is_dark {
                    mix_color(view_bg, Color32::WHITE, 0.04)
                } else {
                    mix_color(view_bg, Color32::BLACK, 0.04)
                }
            } else {
                roles.view_alt
            }
        };
        let fg = ensure_contrast(roles.fg, win_bg, MIN_TEXT_CONTRAST, is_dark);
        let fg_sec = mix_color(fg, win_bg, 0.20);
        let fg_muted = ensure_contrast(roles.fg_muted, win_bg, MIN_TEXT_CONTRAST, is_dark);

        let btn_bg = {
            let delta = (relative_luminance(roles.btn_bg) - win_lum).abs();
            if delta > 0.10 {
                elevate_color(view_bg, is_dark, 0.04)
            } else {
                roles.btn_bg
            }
        };
        let btn_hover = mix_color(btn_bg, fg, if is_dark { 0.12 } else { 0.08 });
        let hover_surface = mix_color(win_bg, fg, if is_dark { 0.09 } else { 0.06 });
        // Whole-block message hover: a fixed recess below the canvas instead of a lift toward
        // the foreground, so it never competes with a user message bubble and never depends on
        // how far the palette's alternate window surface happens to sit below `win_bg`.
        let block_hover_surface =
            mix_color(win_bg, Color32::BLACK, if is_dark { 0.45 } else { 0.06 });
        let response_surface = mix_color(win_bg, view_bg, 0.5);
        let code_bg = {
            let darker_surface = if win_lum <= view_lum { win_bg } else { view_bg };
            if is_dark {
                mix_color(darker_surface, Color32::BLACK, 0.26)
            } else {
                mix_color(win_bg, Color32::from_rgb(0xd8, 0xde, 0xe4), 0.45)
            }
        };

        // Contrast-guard every semantic accent & status ink against dark and light surfaces so
        // tab underlines, `Stateful`, `Danger: Full Access`, and diff numbers stay legible even
        // under dark-accent KDE schemes.
        let accent = ensure_contrast_both(roles.accent, win_bg, win_alt, 4.2, is_dark);
        let accent_is_dark = relative_luminance(accent) < 0.28;
        let accent_fg = ensure_contrast(roles.accent_fg, accent, MIN_TEXT_CONTRAST, accent_is_dark);
        let accent_hover = if is_dark {
            mix_color(accent, Color32::WHITE, 0.16)
        } else {
            mix_color(accent, Color32::BLACK, 0.14)
        };
        let accent_active = if is_dark {
            mix_color(accent, Color32::BLACK, 0.16)
        } else {
            mix_color(accent, Color32::BLACK, 0.24)
        };
        let link =
            ensure_contrast_both(roles.link, win_bg, roles.tip_bg, MIN_TEXT_CONTRAST, is_dark);
        let pos = ensure_contrast_both(roles.pos, win_bg, code_bg, MIN_TEXT_CONTRAST, is_dark);
        let warn = ensure_contrast_both(roles.warn, win_bg, view_bg, MIN_TEXT_CONTRAST, is_dark);
        let danger =
            ensure_contrast_both(roles.danger, win_bg, code_bg, MIN_TEXT_CONTRAST, is_dark);
        let danger_hover = if is_dark {
            mix_color(danger, Color32::WHITE, 0.16)
        } else {
            mix_color(danger, Color32::BLACK, 0.14)
        };
        let danger_active = if is_dark {
            mix_color(danger, Color32::BLACK, 0.16)
        } else {
            mix_color(danger, Color32::BLACK, 0.24)
        };

        let hairline = mix_color(win_bg, fg, 0.10);
        let border = mix_color(win_bg, fg, 0.18);
        let border_strong = mix_color(win_bg, fg, 0.30);
        let tip_bg = if (relative_luminance(roles.tip_bg) - win_lum).abs() > 0.15 {
            elevate_color(view_bg, is_dark, 0.04)
        } else {
            roles.tip_bg
        };

        Self {
            is_dark,
            source_label,
            ui_font_label,
            mono_font_label,
            ui_font_family,
            mono_font_family,
            ui_pt: ui_pt.clamp(8.5, 16.0),
            mono_pt: mono_pt.clamp(8.0, 15.0),
            win_bg,
            win_alt,
            view_bg,
            view_alt,
            code_bg,
            btn_bg,
            btn_hover,
            hover_surface,
            block_hover_surface,
            response_surface,
            fg,
            fg_sec,
            fg_muted,
            accent,
            accent_hover,
            accent_active,
            accent_fg,
            accent_soft: alpha_tint(accent, if is_dark { 40 } else { 28 }),
            link,
            pos,
            pos_soft: alpha_tint(pos, if is_dark { 34 } else { 24 }),
            warn,
            warn_soft: alpha_tint(warn, if is_dark { 38 } else { 26 }),
            warn_border: alpha_tint(warn, if is_dark { 132 } else { 112 }),
            danger,
            danger_hover,
            danger_active,
            danger_soft: alpha_tint(danger, if is_dark { 42 } else { 28 }),
            danger_border: alpha_tint(danger, if is_dark { 150 } else { 136 }),
            tip_bg,
            tip_fg: ensure_contrast(
                roles.tip_fg,
                tip_bg,
                MIN_TEXT_CONTRAST,
                relative_luminance(tip_bg) < 0.25,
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

        visuals.widgets.hovered.bg_fill = self.hover_surface;
        visuals.widgets.hovered.weak_bg_fill = self.hover_surface;
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, self.border);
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
        ctx.data_mut(|data| data.insert_temp(id, Arc::new(self.clone())));
    }

    /// Reads the active [`HarutalTheme`] from `ctx` without heap-cloning its strings.
    #[must_use]
    pub fn from_ctx_arc(ctx: &Context) -> Arc<Self> {
        ctx.data(|data| data.get_temp::<Arc<Self>>(theme_storage_id()))
            .unwrap_or_else(|| Arc::new(Self::breeze_dark()))
    }

    /// Reads the active [`HarutalTheme`] from `ctx`, falling back to Breeze Dark if not installed.
    #[must_use]
    pub fn from_ctx(ctx: &Context) -> Self {
        (*Self::from_ctx_arc(ctx)).clone()
    }

    /// Standard filled primary action button with distinct rest, hover, and pressed states.
    #[must_use]
    pub fn primary_button(&self, label: impl Into<String>) -> ThemedButton {
        ThemedButton::new(label.into(), ButtonTone::Primary, self)
    }

    /// Legible neutral disabled primary action button (avoids washed-out dark text on blue).
    #[must_use]
    pub fn disabled_primary_button(&self, label: impl Into<String>) -> ThemedButton {
        ThemedButton::new(label.into(), ButtonTone::DisabledPrimary, self)
    }

    /// Secondary neutral action button (`+ New session`, `Allow for session`, etc.) with crisp hover highlight.
    #[must_use]
    pub fn secondary_button(&self, label: impl Into<String>) -> ThemedButton {
        ThemedButton::new(label.into(), ButtonTone::Secondary, self)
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

    /// Solid danger breaker button (`Stop`) with distinct hover and press feedback.
    #[must_use]
    pub fn danger_button(&self, label: impl Into<String>) -> ThemedButton {
        ThemedButton::new(label.into(), ButtonTone::Danger, self)
    }

    /// Subtle danger outline button (`Deny` — distinct from solid `Stop`) with tinted hover fill.
    #[must_use]
    pub fn danger_outline_button(&self, label: impl Into<String>) -> ThemedButton {
        ThemedButton::new(label.into(), ButtonTone::DangerOutline, self)
    }

    /// Subtle warning outline button (`Configure provider`) with tinted hover and press states.
    #[must_use]
    pub fn warn_outline_button(&self, label: impl Into<String>) -> ThemedButton {
        ThemedButton::new(label.into(), ButtonTone::WarnOutline, self)
    }

    /// Quiet borderless button that cleanly reveals hover surface + border and active state.
    #[must_use]
    pub fn quiet_button(&self, label: impl Into<String>, active: bool) -> ThemedButton {
        ThemedButton::new(
            label.into(),
            if active {
                ButtonTone::QuietActive
            } else {
                ButtonTone::Quiet
            },
            self,
        )
    }

    /// Renders a full-height interactive underline tab button (`Changes | Context | Log` and Settings).
    ///
    /// Zero font-weight shift on selection; hover reveals a crisp tonal surface and active tabs
    /// paint a contrast-guaranteed `2.5 px` accent underline flush at the bottom of the tab strip.
    pub fn tab_button(&self, ui: &mut egui::Ui, label: &str, active: bool) -> egui::Response {
        let tab_h = ui.available_height().clamp(32.0, TOP_BAR_HEIGHT);
        let font = FontId::new((self.body_px() - 0.3).max(12.0), FontFamily::Proportional);
        let probe_galley = ui
            .painter()
            .layout_no_wrap(label.to_owned(), font.clone(), self.fg);
        let size = Vec2::new((probe_galley.size().x + 20.0).max(52.0), tab_h);
        let (rect, response) = ui.allocate_exact_size(size, Sense::click());
        response
            .widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, active, label));
        let response = response.on_hover_cursor(CursorIcon::PointingHand);

        let hovered = response.hovered();
        let pressed = response.is_pointer_button_down_on();
        let bg = if pressed {
            self.accent_soft
        } else if active && hovered {
            alpha_tint(self.accent, if self.is_dark { 38 } else { 28 })
        } else if active {
            alpha_tint(self.accent, if self.is_dark { 22 } else { 16 })
        } else if hovered {
            self.hover_surface
        } else {
            Color32::TRANSPARENT
        };
        let text_color = if active || hovered || pressed {
            self.fg
        } else {
            self.fg_muted
        };

        let painter = ui.painter();
        if bg != Color32::TRANSPARENT {
            painter.rect_filled(rect, CornerRadius::ZERO, bg);
        }
        let galley = painter.layout_no_wrap(label.to_owned(), font, text_color);
        let text_pos = Pos2::new(
            rect.left() + (rect.width() - galley.size().x) * 0.5,
            rect.top() + (rect.height() - galley.size().y) * 0.5,
        );
        painter.galley(text_pos, galley, text_color);

        if active {
            painter.rect_filled(
                Rect::from_min_max(
                    Pos2::new(rect.left() + 2.0, rect.bottom() - 2.5),
                    Pos2::new(rect.right() - 2.0, rect.bottom()),
                ),
                0.0,
                self.accent,
            );
        } else if hovered {
            painter.rect_filled(
                Rect::from_min_max(
                    Pos2::new(rect.left() + 6.0, rect.bottom() - 1.5),
                    Pos2::new(rect.right() - 6.0, rect.bottom()),
                ),
                0.0,
                self.border,
            );
        }
        response
    }

    /// Renders a compact semantic status badge (exception-only).
    pub fn badge(&self, ui: &mut egui::Ui, label: &str, bg: Color32, fg: Color32) {
        let _ = self.paint_pill(ui, label, fg, bg, Color32::TRANSPARENT);
    }
}

mod icons_fonts;
mod palette;
mod widgets;

pub use icons_fonts::*;
pub use palette::*;
pub use widgets::*;

struct QtFonts {
    ui_family: Option<String>,
    ui_label: String,
    ui_pt: f32,
    mono_family: Option<String>,
    mono_label: String,
    mono_pt: f32,
}

fn parse_qtct_fonts(content: &str) -> QtFonts {
    let ini = parse_ini(content);
    let (ui_family, ui_label, ui_pt) = ini_str(&ini, "Fonts", "general")
        .and_then(parse_qt_font)
        .map_or_else(
            || {
                (
                    None,
                    "Noto Sans 10 pt (fallback)".to_owned(),
                    FALLBACK_UI_PT,
                )
            },
            |(fam, label, pt)| (Some(fam), label, pt),
        );
    let (mono_family, mono_label, mono_pt) = ini_str(&ini, "Fonts", "fixed")
        .and_then(parse_qt_font)
        .map_or_else(
            || {
                (
                    None,
                    "Source Code Pro 9.5 pt (fallback)".to_owned(),
                    FALLBACK_MONO_PT,
                )
            },
            |(fam, label, pt)| (Some(fam), label, pt),
        );
    QtFonts {
        ui_family,
        ui_label,
        ui_pt,
        mono_family,
        mono_label,
        mono_pt,
    }
}

fn resolve_qtct_scheme_path(raw: &str, config_dir: &Path, source_tag: &str) -> Option<PathBuf> {
    let direct = expand_qt_path(raw, config_dir);
    if direct.is_file() {
        return Some(direct);
    }
    let user_colors = config_dir.join(source_tag).join("colors").join(raw);
    if user_colors.is_file() {
        return Some(user_colors);
    }
    let sys_colors = Path::new("/usr/share")
        .join(source_tag)
        .join("colors")
        .join(raw);
    if sys_colors.is_file() {
        return Some(sys_colors);
    }
    None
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
    fn detected_qt_scheme_block_hover_stays_visible_against_the_canvas() {
        // Qt colour schemes routinely place `Window.BackgroundAlternate` a hair below
        // `Window.BackgroundNormal` (here #202326 vs #1f2224). A whole-block hover mixed toward that
        // alternate surface then lands *on* the canvas and the highlight disappears, so the block
        // hover must step down from `win_bg` itself and stay visibly distinct from both the canvas
        // and the resting assistant response surface.
        let dir = tempfile::tempdir().expect("tempdir");
        let qt_dir = dir.path().join("qt6ct");
        let colors_dir = qt_dir.join("colors");
        fs::create_dir_all(&colors_dir).expect("mkdir");
        let scheme = colors_dir.join("BreezeDark.conf");
        fs::write(
        &scheme,
        "[ColorScheme]\nactive_colors=#fffcfcfc, #ff292c30, #ff393e43, #ff2e3337, #ff131516, #ff1c1f21, #fffcfcfc, #ffffffff, #fffcfcfc, #ff141618, #ff202326, #ff0e0f10, #ff3daee9, #fffcfcfc, #ff1d99f3, #ff9b59b6, #ff1d1f22, #ff000000, #ff292c30, #fffcfcfc, #ffa1a9b1, #ff3daee9\n",
    )
    .expect("write scheme");
        fs::write(
            qt_dir.join("qt6ct.conf"),
            format!(
                "[Appearance]\ncustom_palette=true\ncolor_scheme_path={}\n",
                scheme.display()
            ),
        )
        .expect("write qt6ct");

        let theme = HarutalTheme::detect_from_config_dir(dir.path(), false);
        assert_eq!(theme.win_bg, Color32::from_rgb(0x20, 0x23, 0x26));
        let channel_distance = |a: Color32, b: Color32| {
            u32::from(a.r().abs_diff(b.r()))
                + u32::from(a.g().abs_diff(b.g()))
                + u32::from(a.b().abs_diff(b.b()))
        };
        assert!(
            channel_distance(theme.win_alt, theme.win_bg) <= 12,
            "this palette is the trap the guard exists for: win_alt sits a hair below win_bg"
        );
        assert!(
            channel_distance(theme.block_hover_surface, theme.win_bg) >= 24,
            "block hover must be visibly distinct from the canvas: hover={:?} canvas={:?}",
            theme.block_hover_surface,
            theme.win_bg
        );
        assert!(
            channel_distance(theme.block_hover_surface, theme.response_surface) >= 24,
            "block hover must be visibly distinct from the resting response surface: hover={:?} response={:?}",
            theme.block_hover_surface,
            theme.response_surface
        );
        assert!(
            relative_luminance(theme.block_hover_surface) < relative_luminance(theme.win_bg),
            "block hover recesses below the canvas on dark schemes"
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

    #[test]
    fn portal_appearance_applies_when_qt_config_is_absent_and_yields_to_kdeglobals() {
        let dir = tempfile::tempdir().expect("tempdir");
        let portal = PortalAppearance {
            prefer_dark: Some(false),
            accent: Some(Color32::from_rgb(0x22, 0x88, 0xdd)),
        };
        let from_portal =
            HarutalTheme::detect_from_config_dir_with_portal(dir.path(), false, Some(portal));
        assert!(
            !from_portal.is_dark,
            "portal PreferLight overrides dark fallback"
        );
        assert!(
            from_portal.source_label.contains("XDG Desktop Portal"),
            "source label should note XDG Desktop Portal: {}",
            from_portal.source_label
        );
        assert!(
            contrast_ratio(from_portal.accent, from_portal.win_bg) >= 4.0,
            "portal accent must stay contrast-guarded"
        );

        fs::write(dir.path().join("kdeglobals"), BREEZE_DARK_INI).expect("write kdeglobals");
        let from_kde =
            HarutalTheme::detect_from_config_dir_with_portal(dir.path(), true, Some(portal));
        assert!(
            from_kde.is_dark,
            "kdeglobals takes precedence over portal fallback"
        );
        assert!(
            from_kde.source_label.contains("BreezeDark"),
            "kdeglobals scheme name preserved: {}",
            from_kde.source_label
        );
    }

    #[test]
    fn qt_platform_theme_prioritizes_qt6ct_and_preserves_fonts_when_palette_disabled() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("kdeglobals"), BREEZE_LIGHT_INI).expect("write kdeglobals");
        let qt_dir = dir.path().join("qt6ct");
        let colors_dir = qt_dir.join("colors");
        fs::create_dir_all(&colors_dir).expect("mkdir");
        fs::write(
            colors_dir.join("custom.conf"),
            "[ColorScheme]\nactive_colors=#ffcdd6f4,#ff2a2b3d,#ff34354b,#ff313244,#ff181825,#ff232336,#ffcdd6f4,#ffffffff,#ffcdd6f4,#ff232336,#ff1e1e2e,#ff11111b,#ff445566,#ff11111b,#ff89dceb,#fff5c2e7,#ff28283d,#ff1e1e2e,#ff26273a,#ffcdd6f4,#ff7f849c,#ff89b4fa\n",
        )
        .expect("write scheme");
        fs::write(
            qt_dir.join("qt6ct.conf"),
            "[Appearance]\ncustom_palette=true\ncolor_scheme_path=custom.conf\n[Fonts]\ngeneral=\"Inter,11,-1,5,400\"\nfixed=\"JetBrains Mono,10,-1,5,400\"\n",
        )
        .expect("write qt6ct");

        // When QT_QPA_PLATFORMTHEME=qt6ct, qt6ct wins over kdeglobals and uses Qt 6.6 Accent [21].
        let theme = HarutalTheme::detect_from_config_dir_with_platform_theme(
            dir.path(),
            false,
            None,
            Some("qt6ct"),
        );
        assert!(theme.is_dark, "qt6ct dark theme wins over light kdeglobals");
        assert_eq!(theme.accent, Color32::from_rgb(0x89, 0xb4, 0xfa));
        assert_eq!(theme.ui_font_label, "Inter 11 pt");

        // When custom_palette=false, fonts are still preserved onto the fallback theme.
        fs::write(
            qt_dir.join("qt6ct.conf"),
            "[Appearance]\ncustom_palette=false\ncolor_scheme_path=custom.conf\n[Fonts]\ngeneral=\"Inter,11,-1,5,400\"\nfixed=\"JetBrains Mono,10,-1,5,400\"\n",
        )
        .expect("rewrite qt6ct");
        fs::remove_file(dir.path().join("kdeglobals")).expect("remove kdeglobals");
        let fonts_only = HarutalTheme::detect_from_config_dir_with_platform_theme(
            dir.path(),
            false,
            None,
            Some("qt6ct"),
        );
        assert_eq!(fonts_only.ui_font_label, "Inter 11 pt");
        assert_eq!(fonts_only.mono_font_label, "JetBrains Mono 10 pt");
    }

    #[test]
    fn themed_button_phosphor_icon_is_vertically_centered_with_label() {
        let theme = HarutalTheme::breeze_dark();
        let setup_theme = theme.clone();
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(240.0, 80.0))
            .with_context_setup(move |ctx| {
                install_fonts_for_theme(ctx, &setup_theme);
                setup_theme.apply_to_ctx(ctx);
            })
            .build_ui(|ui| {
                let _ = ui.add(
                    theme
                        .danger_outline_button("Deny")
                        .with_icon(egui_phosphor::regular::X)
                        .min_size(egui::vec2(0.0, 26.0)),
                );
            });
        harness.step();
        harness.step();

        let mut btn_rect = None;
        let mut icon_center_y = None;
        let mut text_center_y = None;
        for clipped in &harness.output().shapes {
            match &clipped.shape {
                egui::epaint::Shape::Rect(r)
                    if r.rect.width() > 40.0 && r.rect.height() >= 24.0 =>
                {
                    btn_rect = Some(r.rect);
                }
                egui::epaint::Shape::Text(text) => {
                    if let Some(row) = text.galley.rows.first() {
                        for glyph in &row.glyphs {
                            let y_center = text.pos.y
                                + glyph.pos.y
                                + glyph.uv_rect.offset.y
                                + glyph.uv_rect.size.y * 0.5;
                            if glyph.chr == egui_phosphor::regular::X.chars().next().unwrap_or('x')
                            {
                                icon_center_y = Some(y_center);
                            } else if glyph.chr == 'D' {
                                text_center_y = Some(y_center);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        let btn_rect = btn_rect.expect("rendered button rect");
        let icon_y = icon_center_y.expect("rendered phosphor X glyph");
        let text_y = text_center_y.expect("rendered label glyph D");
        assert!(
            (icon_y - text_y).abs() <= 1.5,
            "button icon center_y ({icon_y:.2}) must align optically with label cap center_y ({text_y:.2})"
        );
        assert!(
            (icon_y - btn_rect.center().y).abs() <= 1.5,
            "button icon center_y ({icon_y:.2}) must be vertically centered in button ({:.2})",
            btn_rect.center().y
        );
    }
}
