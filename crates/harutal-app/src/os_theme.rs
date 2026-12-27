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
const BUNDLED_SANS_REGULAR: &[u8] = include_bytes!("../assets/fonts/NotoSans-Regular.ttf");
/// Bundled SIL OFL-1.1 bold brand wordmark font (`Noto Sans Bold`).
const BUNDLED_BRAND_BOLD: &[u8] = include_bytes!("../assets/fonts/NotoSans-Bold.ttf");
/// Bundled SIL OFL-1.1 monospace fallback font (`Source Code Pro Regular`).
const BUNDLED_MONO_REGULAR: &[u8] = include_bytes!("../assets/fonts/SourceCodePro-Regular.otf");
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
pub const TOP_BAR_HEIGHT: f32 = 44.0;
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
            "Noto Sans 10 pt (fallback)".to_owned(),
            "Source Code Pro 9.5 pt (fallback)".to_owned(),
            None,
            None,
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
    /// appearance snapshot (`kdeglobals` → `qt6ct` → `qt5ct` → XDG Portal → Breeze fallback).
    #[must_use]
    pub fn detect_from_env_with_portal(
        prefer_light: bool,
        portal: Option<PortalAppearance>,
    ) -> Self {
        let config_home = xdg_config_home();
        if let Some(dir) = config_home.as_deref() {
            return Self::detect_from_config_dir_with_portal(dir, prefer_light, portal);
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
        Self::fallback_with_portal(prefer_light, portal)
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
        let (ui_font_family, ui_font_label, ui_pt) = ini_str(&ini, "Fonts", "general")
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
        let (mono_font_family, mono_font_label, mono_pt) = ini_str(&ini, "Fonts", "fixed")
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
            if delta > 0.08 {
                elevate_color(win_bg, is_dark, 0.05)
            } else {
                roles.view_bg
            }
        };
        let view_lum = relative_luminance(view_bg);
        let view_alt = {
            let delta = (relative_luminance(roles.view_alt) - view_lum).abs();
            if delta > 0.035 || delta < 0.002 {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ButtonTone {
    Primary,
    DisabledPrimary,
    Secondary,
    Danger,
    DangerOutline,
    WarnOutline,
    Quiet,
    QuietActive,
}

/// Interactive themed button preserving distinct rest, hover, pressed, active, and disabled visuals.
///
/// Unlike `egui::Button::fill(...)` (which overrides hover/active colors to one static fill),
/// `ThemedButton` scopes `Visuals::widgets.{inactive,hovered,active}` around a native `egui::Button`
/// so hover highlights, press feedback, keyboard focus rings, and AccessKit metadata all work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IconPlacement {
    Leading,
    Trailing,
    Only,
}

/// Interactive themed button preserving distinct rest, hover, pressed, active, and disabled visuals.
///
/// Unlike `egui::Button::fill(...)` (which overrides hover/active colors to one static fill),
/// `ThemedButton` scopes `Visuals::widgets.{inactive,hovered,active}` around a native `egui::Button`
/// so hover highlights, press feedback, keyboard focus rings, and AccessKit metadata all work.
#[derive(Debug, Clone)]
pub struct ThemedButton {
    label: String,
    accessible_label: Option<String>,
    icon: Option<&'static str>,
    vector_icon: Option<VectorIcon>,
    icon_placement: IconPlacement,
    tone: ButtonTone,
    min_size: Vec2,
    strong: bool,
    rest_bg: Color32,
    rest_stroke: Stroke,
    rest_fg: Color32,
    hover_bg: Color32,
    hover_stroke: Stroke,
    hover_fg: Color32,
    active_bg: Color32,
    active_stroke: Stroke,
    active_fg: Color32,
    disabled_bg: Color32,
    disabled_stroke: Stroke,
    disabled_fg: Color32,
}

impl ThemedButton {
    fn new(label: String, tone: ButtonTone, theme: &HarutalTheme) -> Self {
        let (
            strong,
            rest_bg,
            rest_stroke,
            rest_fg,
            hover_bg,
            hover_stroke,
            hover_fg,
            active_bg,
            active_stroke,
            active_fg,
        ) = match tone {
            ButtonTone::Primary => (
                true,
                theme.accent,
                Stroke::new(1.0, theme.accent),
                theme.accent_fg,
                theme.accent_hover,
                Stroke::new(1.0, theme.accent_hover),
                theme.accent_fg,
                theme.accent_active,
                Stroke::new(1.0, theme.accent_active),
                theme.accent_fg,
            ),
            ButtonTone::DisabledPrimary => (
                false,
                theme.btn_bg,
                Stroke::new(1.0, theme.border),
                theme.fg_muted,
                theme.btn_bg,
                Stroke::new(1.0, theme.border),
                theme.fg_muted,
                theme.btn_bg,
                Stroke::new(1.0, theme.border),
                theme.fg_muted,
            ),
            ButtonTone::Secondary => (
                false,
                theme.btn_bg,
                Stroke::new(1.0, theme.border),
                theme.fg,
                theme.btn_hover,
                Stroke::new(1.0, theme.border_strong),
                theme.fg,
                theme.accent_soft,
                Stroke::new(1.0, theme.accent),
                theme.fg,
            ),
            ButtonTone::Danger => (
                true,
                theme.danger,
                Stroke::new(1.0, theme.danger),
                Color32::WHITE,
                theme.danger_hover,
                Stroke::new(1.0, theme.danger_hover),
                Color32::WHITE,
                theme.danger_active,
                Stroke::new(1.0, theme.danger_active),
                Color32::WHITE,
            ),
            ButtonTone::DangerOutline => (
                false,
                Color32::TRANSPARENT,
                Stroke::new(1.0, theme.danger_border),
                theme.danger,
                theme.danger_soft,
                Stroke::new(1.0, theme.danger),
                theme.danger,
                alpha_tint(theme.danger, if theme.is_dark { 72 } else { 52 }),
                Stroke::new(1.0, theme.danger),
                theme.danger,
            ),
            ButtonTone::WarnOutline => (
                false,
                theme.warn_soft,
                Stroke::new(1.0, theme.warn_border),
                theme.warn,
                alpha_tint(theme.warn, if theme.is_dark { 64 } else { 44 }),
                Stroke::new(1.0, theme.warn),
                theme.warn,
                alpha_tint(theme.warn, if theme.is_dark { 84 } else { 62 }),
                Stroke::new(1.0, theme.warn),
                theme.warn,
            ),
            ButtonTone::Quiet => (
                false,
                Color32::TRANSPARENT,
                Stroke::NONE,
                theme.fg_sec,
                theme.hover_surface,
                Stroke::new(1.0, theme.border),
                theme.fg,
                theme.accent_soft,
                Stroke::new(1.0, theme.accent),
                theme.fg,
            ),
            ButtonTone::QuietActive => (
                false,
                theme.view_bg,
                Stroke::new(1.0, theme.border),
                theme.fg,
                theme.hover_surface,
                Stroke::new(1.0, theme.border_strong),
                theme.fg,
                theme.accent_soft,
                Stroke::new(1.0, theme.accent),
                theme.fg,
            ),
        };
        Self {
            label,
            accessible_label: None,
            icon: None,
            vector_icon: None,
            icon_placement: IconPlacement::Leading,
            tone,
            min_size: Vec2::ZERO,
            strong,
            rest_bg,
            rest_stroke,
            rest_fg,
            hover_bg,
            hover_stroke,
            hover_fg,
            active_bg,
            active_stroke,
            active_fg,
            disabled_bg: if matches!(tone, ButtonTone::Quiet | ButtonTone::DangerOutline) {
                Color32::TRANSPARENT
            } else {
                theme.btn_bg
            },
            disabled_stroke: if matches!(tone, ButtonTone::Quiet) {
                Stroke::NONE
            } else {
                Stroke::new(1.0, theme.hairline)
            },
            disabled_fg: theme.fg_muted,
        }
    }

    /// Sets the minimum button size in logical pixels.
    #[must_use]
    pub fn min_size(mut self, min_size: Vec2) -> Self {
        self.min_size = min_size;
        self
    }

    /// Prepends a crisp Phosphor icon glyph visually while preserving a clean accessible label.
    #[must_use]
    pub fn with_icon(mut self, icon: &'static str) -> Self {
        self.icon = Some(icon);
        self.vector_icon = None;
        self.icon_placement = IconPlacement::Leading;
        self
    }

    /// Prepends a custom vector icon painted directly via `egui::Painter`.
    #[must_use]
    pub fn with_vector_icon(mut self, icon: VectorIcon) -> Self {
        self.vector_icon = Some(icon);
        self.icon = None;
        self.icon_placement = IconPlacement::Leading;
        self
    }

    /// Appends a trailing Phosphor icon glyph visually while preserving a clean accessible label.
    #[must_use]
    pub fn with_trailing_icon(mut self, icon: &'static str) -> Self {
        self.icon = Some(icon);
        self.vector_icon = None;
        self.icon_placement = IconPlacement::Trailing;
        self
    }

    /// Renders only the Phosphor icon glyph visually while keeping the text string as the
    /// screen-reader / AccessKit accessible label.
    #[must_use]
    pub fn icon_only(mut self, icon: &'static str) -> Self {
        self.icon = Some(icon);
        self.vector_icon = None;
        self.icon_placement = IconPlacement::Only;
        self
    }

    /// Overrides the AccessKit / screen-reader label without changing the visible button text.
    #[must_use]
    pub fn with_accessible_label(mut self, accessible_label: impl Into<String>) -> Self {
        self.accessible_label = Some(accessible_label.into());
        self
    }
}

impl Widget for ThemedButton {
    fn ui(self, ui: &mut Ui) -> Response {
        let enabled = ui.is_enabled() && self.tone != ButtonTone::DisabledPrimary;
        let radius = CornerRadius::same(CORNER_RADIUS_PX);
        if let Some(vicon) = self.vector_icon {
            let font_id = TextStyle::Button.resolve(ui.style());
            let icon_size = (font_id.size * 0.96).clamp(11.5, 18.0);
            let icon_gap = 6.0_f32;
            let pad = ui.spacing().button_padding;
            let label_probe = ui.painter().layout_no_wrap(
                self.label.clone(),
                font_id.clone(),
                if enabled {
                    self.rest_fg
                } else {
                    self.disabled_fg
                },
            );
            let content_w = icon_size + icon_gap + label_probe.size().x;
            let content_h = icon_size.max(label_probe.size().y);
            let desired = Vec2::new(
                (content_w + pad.x * 2.0).max(self.min_size.x),
                (content_h + pad.y * 2.0).max(self.min_size.y),
            );
            let sense = if enabled {
                Sense::click()
            } else {
                Sense::hover()
            };
            let (rect, resp) = ui.allocate_exact_size(desired, sense);
            let a11y_label = self.accessible_label.unwrap_or_else(|| self.label.clone());
            resp.widget_info(move || {
                egui::WidgetInfo::labeled(egui::Role::Button, enabled, a11y_label.clone())
            });
            if ui.is_rect_visible(rect) {
                let (bg, stroke, fg) = if !enabled {
                    (self.disabled_bg, self.disabled_stroke, self.disabled_fg)
                } else if resp.is_pointer_button_down_on() {
                    (self.active_bg, self.active_stroke, self.active_fg)
                } else if resp.hovered() || resp.has_focus() {
                    (self.hover_bg, self.hover_stroke, self.hover_fg)
                } else {
                    (self.rest_bg, self.rest_stroke, self.rest_fg)
                };
                let painter = ui.painter();
                if bg != Color32::TRANSPARENT {
                    painter.rect_filled(rect, radius, bg);
                }
                if stroke != Stroke::NONE {
                    painter.rect_stroke(rect, radius, stroke, egui::StrokeKind::Inside);
                }
                let galley = painter.layout_no_wrap(self.label, font_id, fg);
                let total_w = icon_size + icon_gap + galley.size().x;
                let start_x = rect.center().x - total_w * 0.5;
                let icon_rect = Rect::from_min_size(
                    Pos2::new(start_x, rect.center().y - icon_size * 0.5),
                    Vec2::splat(icon_size),
                );
                paint_vector_icon(painter, icon_rect, vicon, fg);
                let text_pos = Pos2::new(
                    icon_rect.right() + icon_gap,
                    rect.center().y - galley.size().y * 0.5,
                );
                painter.galley(text_pos, galley, fg);
            }
            return if enabled {
                resp.on_hover_cursor(CursorIcon::PointingHand)
            } else {
                resp
            };
        }

        // Temporarily apply tone visuals directly on `ui` (without a nested `ui.scope`) so
        // `ui.horizontal_wrapped` can accurately measure and wrap buttons onto the next line.
        let saved_widgets = ui.visuals().widgets.clone();
        {
            let widgets = &mut ui.visuals_mut().widgets;
            widgets.noninteractive.bg_fill = self.disabled_bg;
            widgets.noninteractive.weak_bg_fill = self.disabled_bg;
            widgets.noninteractive.bg_stroke = self.disabled_stroke;
            widgets.noninteractive.fg_stroke = Stroke::new(1.0, self.disabled_fg);
            widgets.noninteractive.corner_radius = radius;

            widgets.inactive.bg_fill = self.rest_bg;
            widgets.inactive.weak_bg_fill = self.rest_bg;
            widgets.inactive.bg_stroke = self.rest_stroke;
            widgets.inactive.fg_stroke = Stroke::new(1.0, self.rest_fg);
            widgets.inactive.corner_radius = radius;

            widgets.hovered.bg_fill = self.hover_bg;
            widgets.hovered.weak_bg_fill = self.hover_bg;
            widgets.hovered.bg_stroke = self.hover_stroke;
            widgets.hovered.fg_stroke = Stroke::new(1.0, self.hover_fg);
            widgets.hovered.corner_radius = radius;
            widgets.hovered.expansion = 0.0;

            widgets.active.bg_fill = self.active_bg;
            widgets.active.weak_bg_fill = self.active_bg;
            widgets.active.bg_stroke = self.active_stroke;
            widgets.active.fg_stroke = Stroke::new(1.0, self.active_fg);
            widgets.active.corner_radius = radius;
            widgets.active.expansion = 0.0;
        }

        let button_font = TextStyle::Button.resolve(ui.style());
        let icon_font = FontId::new(button_font.size, phosphor_family());
        let fg_override = if enabled {
            Color32::PLACEHOLDER
        } else {
            self.disabled_fg
        };
        let widget_text: egui::WidgetText = match (self.icon, self.icon_placement) {
            (Some(icon), IconPlacement::Only) => {
                let mut job = egui::text::LayoutJob::default();
                job.append(
                    icon,
                    0.0,
                    egui::TextFormat {
                        font_id: icon_font,
                        color: fg_override,
                        ..Default::default()
                    },
                );
                job.into()
            }
            (Some(icon), IconPlacement::Leading) => {
                let mut job = egui::text::LayoutJob::default();
                job.append(
                    icon,
                    0.0,
                    egui::TextFormat {
                        font_id: icon_font,
                        color: fg_override,
                        ..Default::default()
                    },
                );
                job.append(
                    &self.label,
                    5.0,
                    egui::TextFormat {
                        font_id: button_font,
                        color: fg_override,
                        ..Default::default()
                    },
                );
                job.into()
            }
            (Some(icon), IconPlacement::Trailing) => {
                let mut job = egui::text::LayoutJob::default();
                job.append(
                    &self.label,
                    0.0,
                    egui::TextFormat {
                        font_id: button_font,
                        color: fg_override,
                        ..Default::default()
                    },
                );
                job.append(
                    icon,
                    5.0,
                    egui::TextFormat {
                        font_id: icon_font,
                        color: fg_override,
                        ..Default::default()
                    },
                );
                job.into()
            }
            (None, _) => {
                let mut text = RichText::new(self.label.clone());
                if self.strong {
                    text = text.strong();
                }
                if !enabled {
                    text = text.color(self.disabled_fg);
                }
                text.into()
            }
        };
        let mut button = egui::Button::new(widget_text)
            .wrap_mode(egui::TextWrapMode::Extend)
            .corner_radius(radius);
        if self.min_size != Vec2::ZERO {
            button = button.min_size(self.min_size);
        }
        let resp = ui.add(button);
        ui.visuals_mut().widgets = saved_widgets;
        if self.icon.is_some() || self.accessible_label.is_some() {
            let a11y_label = self.accessible_label.unwrap_or(self.label);
            resp.widget_info(move || {
                egui::WidgetInfo::labeled(egui::Role::Button, enabled, a11y_label.clone())
            });
        }
        if enabled {
            resp.on_hover_cursor(CursorIcon::PointingHand)
        } else {
            resp
        }
    }
}

/// Paints a custom Harutal vector icon scaled to `rect`.
pub fn paint_vector_icon(painter: &Painter, rect: Rect, icon: VectorIcon, color: Color32) {
    let pt = |nx: f32, ny: f32| {
        Pos2::new(
            rect.left() + nx * rect.width(),
            rect.top() + ny * rect.height(),
        )
    };
    match icon {
        VectorIcon::Send => {
            // Crisp twin-wing geometric send dart with a central fuselage channel,
            // mirroring Harutal's sharp pinched-H silhouette.
            let upper_wing = vec![
                pt(0.06, 0.10),
                pt(0.96, 0.50),
                pt(0.56, 0.47),
                pt(0.24, 0.42),
            ];
            let lower_wing = vec![
                pt(0.24, 0.58),
                pt(0.56, 0.53),
                pt(0.96, 0.50),
                pt(0.06, 0.90),
            ];
            painter.add(egui::epaint::Shape::convex_polygon(
                upper_wing,
                color,
                Stroke::NONE,
            ));
            painter.add(egui::epaint::Shape::convex_polygon(
                lower_wing,
                color,
                Stroke::NONE,
            ));
        }
    }
}

/// Returns a memoized syntax-highlighted [`egui::text::LayoutJob`] for `code` in `language`,
/// powered by `egui_extras::syntax_highlighting` (`syntect`) and synced to `theme`.
#[must_use]
pub fn highlight_code_job(
    ui: &Ui,
    theme: &HarutalTheme,
    code: &str,
    language: &str,
) -> egui::text::LayoutJob {
    let font_size = theme.meta_px().max(11.0);
    let code_theme = if theme.is_dark {
        egui_extras::syntax_highlighting::CodeTheme::dark(font_size)
    } else {
        egui_extras::syntax_highlighting::CodeTheme::light(font_size)
    };
    egui_extras::syntax_highlighting::highlight(ui.ctx(), ui.style(), &code_theme, code, language)
}

/// Paints Harutal's brand wordmark (`HARUTAL`) using the bundled bold brand font with subtle tracking.
pub fn paint_brand_wordmark(ui: &mut Ui, size_px: f32, color: Color32) -> Response {
    let mut job = egui::text::LayoutJob::default();
    job.append(
        "HARUTAL",
        0.0,
        egui::TextFormat {
            font_id: FontId::new(size_px, FontFamily::Name(Arc::from(BRAND_FONT_FAMILY))),
            color,
            extra_letter_spacing: 1.5,
            ..Default::default()
        },
    );
    let resp = ui.add(egui::Label::new(job).selectable(false));
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, "Harutal"));
    resp
}

/// Installs OS/Qt fonts (when resolved) with Harutal's bundled OFL-1.1 brand & fallback fonts,
/// the Phosphor icon font, and `egui_system_font_provider` for CJK, emoji, and extended Unicode.
pub fn install_fonts_for_theme(ctx: &Context, theme: &HarutalTheme) {
    let mut defs = FontDefinitions::default();
    defs.font_data.insert(
        "harutal_sans_fallback".to_owned(),
        Arc::new(FontData::from_static(BUNDLED_SANS_REGULAR)),
    );
    defs.font_data.insert(
        "harutal_brand_bold".to_owned(),
        Arc::new(FontData::from_static(BUNDLED_BRAND_BOLD)),
    );
    defs.font_data.insert(
        "harutal_mono_fallback".to_owned(),
        Arc::new(FontData::from_static(BUNDLED_MONO_REGULAR)),
    );
    // Phosphor regular icons with baseline vertical centering (`y_offset_factor: 0.1`), placed
    // AFTER both OS and bundled text fonts so Phosphor's ligature stubs never shadow Latin text.
    defs.font_data.insert(
        "harutal_phosphor".to_owned(),
        Arc::new(
            FontData::from_static(egui_phosphor::Variant::Regular.font_bytes()).tweak(
                egui::FontTweak {
                    y_offset_factor: 0.1,
                    ..Default::default()
                },
            ),
        ),
    );

    let mut prop_chain = Vec::new();
    if let Some(family) = theme.ui_font_family.as_deref()
        && let Some(bytes) = resolve_os_font_bytes(family)
    {
        defs.font_data.insert(
            "harutal_os_ui".to_owned(),
            Arc::new(FontData::from_owned(bytes)),
        );
        prop_chain.push("harutal_os_ui".to_owned());
    }
    prop_chain.push("harutal_sans_fallback".to_owned());
    prop_chain.push("harutal_phosphor".to_owned());
    defs.families.insert(FontFamily::Proportional, prop_chain);

    let mut mono_chain = Vec::new();
    if let Some(family) = theme.mono_font_family.as_deref()
        && let Some(bytes) = resolve_os_font_bytes(family)
    {
        defs.font_data.insert(
            "harutal_os_mono".to_owned(),
            Arc::new(FontData::from_owned(bytes)),
        );
        mono_chain.push("harutal_os_mono".to_owned());
    }
    mono_chain.push("harutal_mono_fallback".to_owned());
    mono_chain.push("harutal_phosphor".to_owned());
    defs.families.insert(FontFamily::Monospace, mono_chain);

    defs.families.insert(
        FontFamily::Name(Arc::from(BRAND_FONT_FAMILY)),
        vec![
            "harutal_brand_bold".to_owned(),
            "harutal_sans_fallback".to_owned(),
        ],
    );
    defs.families.insert(
        phosphor_family(),
        vec![
            "harutal_phosphor".to_owned(),
            "harutal_sans_fallback".to_owned(),
        ],
    );

    ctx.set_fonts(defs);
    ctx.add_font_provider(Arc::new(
        egui_system_font_provider::SystemFontProvider::new(),
    ));
}

/// Spawns a non-blocking XDG Desktop Portal settings watcher on `runtime`.
///
/// Reads initial `org.freedesktop.appearance` (`color-scheme` and `accent-color`) values and
/// streams live updates whenever the desktop theme changes. Exits quietly when the portal is
/// unavailable (for example in headless environments or containers without a session D-Bus).
#[must_use]
pub fn spawn_portal_theme_watcher(
    runtime: &tokio::runtime::Handle,
    ctx: Context,
) -> mpsc::UnboundedReceiver<PortalAppearance> {
    let (sender, receiver) = mpsc::unbounded_channel();
    runtime.spawn(async move {
        let Ok(settings) = PortalSettings::new().await else {
            return;
        };
        if let Some(initial) = read_portal_appearance(&settings).await {
            if sender.send(initial).is_err() {
                return;
            }
            ctx.request_repaint();
        }
        let Ok(stream) = settings.receive_setting_changed().await else {
            return;
        };
        futures_util::pin_mut!(stream);
        while let Some(setting) = stream.next().await {
            let relevant = matches!(
                (setting.namespace(), setting.key()),
                (
                    "org.freedesktop.appearance",
                    "color-scheme" | "accent-color"
                ) | ("org.kde.kdeglobals.General", "ColorScheme")
            );
            if !relevant {
                continue;
            }
            if let Some(updated) = read_portal_appearance(&settings).await {
                if sender.send(updated).is_err() {
                    break;
                }
                ctx.request_repaint();
            }
        }
    });
    receiver
}

async fn read_portal_appearance(settings: &PortalSettings<'_>) -> Option<PortalAppearance> {
    let prefer_dark = match settings.color_scheme().await {
        Ok(PortalColorScheme::PreferDark) => Some(true),
        Ok(PortalColorScheme::PreferLight) => Some(false),
        Ok(PortalColorScheme::NoPreference) | Err(_) => None,
    };
    let accent = settings.accent_color().await.ok().and_then(|color| {
        let r = color.red();
        let g = color.green();
        let b = color.blue();
        if (0.0..=1.0).contains(&r) && (0.0..=1.0).contains(&g) && (0.0..=1.0).contains(&b) {
            Some(Color32::from_rgb(
                (r * 255.0).round() as u8,
                (g * 255.0).round() as u8,
                (b * 255.0).round() as u8,
            ))
        } else {
            None
        }
    });
    if prefer_dark.is_none() && accent.is_none() {
        return None;
    }
    Some(PortalAppearance {
        prefer_dark,
        accent,
    })
}

fn system_font_db() -> &'static fontdb::Database {
    static DB: OnceLock<fontdb::Database> = OnceLock::new();
    DB.get_or_init(|| {
        let mut db = fontdb::Database::new();
        db.load_system_fonts();
        db
    })
}

fn resolve_os_font_bytes(family: &str) -> Option<Vec<u8>> {
    let trimmed = family.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("system-ui")
        || trimmed.eq_ignore_ascii_case("monospace")
    {
        return None;
    }
    let db = system_font_db();
    let id = db.query(&fontdb::Query {
        families: &[fontdb::Family::Name(trimmed)],
        weight: fontdb::Weight::NORMAL,
        stretch: fontdb::Stretch::Normal,
        style: fontdb::Style::Normal,
    })?;
    let face = db.face(id)?;
    match &face.source {
        fontdb::Source::File(path) => {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase);
            if !matches!(ext.as_deref(), Some("ttf" | "otf")) {
                return None;
            }
            let meta = fs::metadata(path).ok()?;
            if meta.len() == 0 || meta.len() > MAX_OS_FONT_BYTES {
                return None;
            }
            fs::read(path).ok()
        }
        fontdb::Source::Binary(data) => {
            let bytes = data.as_ref().as_ref();
            if bytes.is_empty() || (bytes.len() as u64) > MAX_OS_FONT_BYTES {
                return None;
            }
            Some(bytes.to_vec())
        }
    }
}

/// Paints Harutal's canonical **Pinch H** brand logo (`docs/design/branding/harutal-logo.svg`).
///
/// Both outer rails use `fg` (`Window.ForegroundNormal`) and the center core bar uses `accent`
/// (`Selection.BackgroundNormal`). Both chamfer polygons wind clockwise in screen coordinates
/// (+Y down) so `egui`'s convex tessellator renders both rails identically and symmetrically.
pub fn paint_pinch_h_logo(painter: &Painter, rect: Rect, fg: Color32, accent: Color32) {
    let side = rect.width().min(rect.height());
    let origin = Pos2::new(rect.center().x - side * 0.5, rect.center().y - side * 0.5);
    let scale = side / 64.0;
    let pt = |x: f32, y: f32| Pos2::new(origin.x + x * scale, origin.y + y * scale);

    // Left pinched rail: M8 8 H16 V16 L24 24 V40 L16 48 V56 H8 Z
    // Overlap the inner seam by 0.5 units into the vertical shaft to avoid AA hairlines.
    painter.rect_filled(Rect::from_min_max(pt(8.0, 8.0), pt(16.0, 56.0)), 0.0, fg);
    painter.add(Shape::convex_polygon(
        vec![
            pt(15.5, 15.5),
            pt(24.0, 24.0),
            pt(24.0, 40.0),
            pt(15.5, 48.5),
        ],
        fg,
        Stroke::NONE,
    ));

    // Right pinched rail: M56 8 H48 V16 L40 24 V40 L48 48 V56 H56 Z
    // Strictly clockwise winding in screen coordinates (+Y down) mirroring the left rail.
    painter.rect_filled(Rect::from_min_max(pt(48.0, 8.0), pt(56.0, 56.0)), 0.0, fg);
    painter.add(Shape::convex_polygon(
        vec![
            pt(48.5, 15.5),
            pt(48.5, 48.5),
            pt(40.0, 40.0),
            pt(40.0, 24.0),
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

fn parse_qt_font(raw: &str) -> Option<(String, String, f32)> {
    let clean = raw.trim().trim_matches('"');
    let mut parts = clean.split(',');
    let family = parts.next()?.trim();
    let size = parts.next()?.trim().parse::<f32>().ok()?;
    if family.is_empty() || !size.is_finite() || size <= 0.0 {
        return None;
    }
    let label = format!("{family} {size:.1} pt").replace(".0 pt", " pt");
    Some((family.to_owned(), label, size))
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

fn ensure_contrast_both(
    fg: Color32,
    bg_a: Color32,
    bg_b: Color32,
    min_ratio: f64,
    is_dark_bg: bool,
) -> Color32 {
    if contrast_ratio(fg, bg_a) >= min_ratio && contrast_ratio(fg, bg_b) >= min_ratio {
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
        if contrast_ratio(candidate, bg_a) >= min_ratio
            && contrast_ratio(candidate, bg_b) >= min_ratio
        {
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
}
