//! Theme tokens for the three mockup themes.
//!
//! Every colour, radius and font comes from `common/scene.json`; the UI reads a
//! tokens struct and the `gpui-component` widgets read a synced global `Theme`.

#![allow(dead_code)]

use gpui::*;
use gpui_component::theme::{Theme, ThemeColor, ThemeMode};

use crate::scene::Scene;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ThemeKind {
    Dsh,
    WagecageDark,
    WagecageLight,
}

impl ThemeKind {
    pub const ALL: [ThemeKind; 3] = [
        ThemeKind::Dsh,
        ThemeKind::WagecageDark,
        ThemeKind::WagecageLight,
    ];

    pub fn key(self) -> &'static str {
        match self {
            ThemeKind::Dsh => "dsh",
            ThemeKind::WagecageDark => "wagecage-dark",
            ThemeKind::WagecageLight => "wagecage-light",
        }
    }

    /// Compact label used by the visible theme control in the top bar.
    pub fn short_label(self) -> &'static str {
        match self {
            ThemeKind::Dsh => "DSH Dark",
            ThemeKind::WagecageDark => "WAGECAGE Dark",
            ThemeKind::WagecageLight => "WAGECAGE Light",
        }
    }

    pub fn next(self) -> Self {
        match self {
            ThemeKind::Dsh => ThemeKind::WagecageDark,
            ThemeKind::WagecageDark => ThemeKind::WagecageLight,
            ThemeKind::WagecageLight => ThemeKind::Dsh,
        }
    }

    pub fn from_arg(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "dsh" | "dsh-dark" | "deepseek" => Some(ThemeKind::Dsh),
            "wagecage-dark" | "wagecage_dark" | "wagecage" | "wc-dark" => {
                Some(ThemeKind::WagecageDark)
            }
            "wagecage-light" | "wagecage_light" | "wc-light" => Some(ThemeKind::WagecageLight),
            _ => None,
        }
    }

    pub fn is_wagecage(self) -> bool {
        !matches!(self, ThemeKind::Dsh)
    }
}

/// Resolved design tokens for one theme. All colour fields are sRGB hex values
/// parsed from the shared scene file.
#[derive(Clone)]
pub struct Palette {
    pub kind: ThemeKind,
    pub dark: bool,
    pub wagecage: bool,
    pub hard_shadow: bool,
    pub border_width: f32,
    pub radii: Radii,
    pub sans: SharedString,
    pub brand_font: SharedString,
    pub label_font: SharedString,
    pub mono: SharedString,

    pub bg: Hsla,
    pub bg_sidebar: Hsla,
    pub bg_surface: Hsla,
    pub bg_surface2: Hsla,
    pub bg_surface3: Hsla,
    pub bg_composer: Hsla,
    pub bg_user_bubble: Hsla,
    pub bg_code: Hsla,
    pub bg_code_header: Hsla,
    pub bg_active: Hsla,
    pub bg_hover: Hsla,
    pub border_subtle: Hsla,
    pub border: Hsla,
    pub border_strong: Hsla,
    pub text: Hsla,
    pub text_secondary: Hsla,
    pub text_muted: Hsla,
    pub text_faint: Hsla,
    pub accent: Hsla,
    pub accent_hover: Hsla,
    pub accent_soft: Hsla,
    pub on_accent: Hsla,
    pub success: Hsla,
    pub warning: Hsla,
    pub danger: Hsla,
    pub done: Hsla,
    pub shadow: Hsla,
    pub focus: Hsla,
}

#[derive(Clone, Copy)]
pub struct Radii {
    pub xs: f32,
    pub sm: f32,
    pub md: f32,
    pub lg: f32,
    pub xl: f32,
    pub pill: f32,
}

/// Parse `#rrggbb` or `#rrggbbaa` into GPUI's `Hsla`.
pub fn hex(value: &str) -> Hsla {
    let s = value.trim().trim_start_matches('#');
    let byte = |range: std::ops::Range<usize>| -> u8 {
        u8::from_str_radix(&s[range], 16)
            .unwrap_or_else(|_| panic!("invalid hex colour `{value}`"))
    };
    let (r, g, b, a) = match s.len() {
        6 => (byte(0..2), byte(2..4), byte(4..6), 255),
        8 => (byte(0..2), byte(2..4), byte(4..6), byte(6..8)),
        _ => panic!("invalid hex colour `{value}`"),
    };
    Rgba {
        r: r as f32 / 255.0,
        g: g as f32 / 255.0,
        b: b as f32 / 255.0,
        a: a as f32 / 255.0,
    }
    .into()
}

/// Multiply a colour's alpha channel by `factor`.
pub fn alpha(color: Hsla, factor: f32) -> Hsla {
    Hsla {
        a: (color.a * factor).clamp(0.0, 1.0),
        ..color
    }
}

impl Palette {
    pub fn from_scene(scene: &Scene, kind: ThemeKind) -> Self {
        let spec = scene.theme(kind.key());
        let c = |key: &str| -> Hsla {
            let raw = spec
                .palette
                .get(key)
                .unwrap_or_else(|| panic!("palette key `{key}` missing for `{kind:?}`"));
            hex(raw)
        };
        let r = |key: &str, fallback: f32| -> f32 { spec.radii.get(key).copied().unwrap_or(fallback) };
        let label_font = spec
            .font_label
            .clone()
            .unwrap_or_else(|| spec.font_sans.clone());

        Self {
            kind,
            dark: spec.mode == "dark",
            wagecage: kind.is_wagecage(),
            hard_shadow: spec.hard_shadow,
            border_width: spec.border_width,
            radii: Radii {
                xs: r("xs", 4.0),
                sm: r("sm", 8.0),
                md: r("md", 12.0),
                lg: r("lg", 16.0),
                xl: r("xl", 20.0),
                pill: r("pill", 999.0),
            },
            sans: spec.font_sans.clone().into(),
            brand_font: spec.font_brand.clone().into(),
            label_font: label_font.into(),
            mono: spec.font_mono.clone().into(),

            bg: c("bg"),
            bg_sidebar: c("bg_sidebar"),
            bg_surface: c("bg_surface"),
            bg_surface2: c("bg_surface2"),
            bg_surface3: c("bg_surface3"),
            bg_composer: c("bg_composer"),
            bg_user_bubble: c("bg_user_bubble"),
            bg_code: c("bg_code"),
            bg_code_header: c("bg_code_header"),
            bg_active: c("bg_active"),
            bg_hover: c("bg_hover"),
            border_subtle: c("border_subtle"),
            border: c("border"),
            border_strong: c("border_strong"),
            text: c("text"),
            text_secondary: c("text_secondary"),
            text_muted: c("text_muted"),
            text_faint: c("text_faint"),
            accent: c("accent"),
            accent_hover: c("accent_hover"),
            accent_soft: c("accent_soft"),
            on_accent: c("on_accent"),
            success: c("success"),
            warning: c("warning"),
            danger: c("danger"),
            done: c("done"),
            shadow: c("shadow"),
            focus: c("focus"),
        }
    }

    /// Corner radius that collapses to 0 for the WAGECAGE.WTF themes.
    pub fn r(&self, value: f32) -> Pixels {
        if self.wagecage {
            px(0.0)
        } else {
            px(value)
        }
    }

    /// The 4px 4px 0 hard shadow used by WAGECAGE.WTF, or nothing for DSH.
    pub fn hard_shadow(&self) -> Vec<BoxShadow> {
        if self.hard_shadow {
            vec![BoxShadow {
                color: self.shadow,
                offset: point(px(4.0), px(4.0)),
                blur_radius: px(0.0),
                spread_radius: px(0.0),
                inset: false,
            }]
        } else {
            Vec::new()
        }
    }

    /// Compact hard shadow for small controls.
    pub fn small_shadow(&self) -> Vec<BoxShadow> {
        if self.hard_shadow {
            vec![BoxShadow {
                color: self.shadow,
                offset: point(px(3.0), px(3.0)),
                blur_radius: px(0.0),
                spread_radius: px(0.0),
                inset: false,
            }]
        } else {
            Vec::new()
        }
    }

    /// Soft, flat elevation used sparingly by DSH surfaces.
    pub fn soft_shadow(&self) -> Vec<BoxShadow> {
        if self.wagecage {
            return Vec::new();
        }
        vec![BoxShadow {
            color: Hsla {
                h: 0.0,
                s: 0.0,
                l: 0.0,
                a: 0.28,
            },
            offset: point(px(0.0), px(8.0)),
            blur_radius: px(24.0),
            spread_radius: px(0.0),
            inset: false,
        }]
    }

    /// Primary button background/label pair for the theme.
    pub fn primary_pair(&self) -> (Hsla, Hsla) {
        (self.accent, self.on_accent)
    }

    /// Fill of an active filter chip.
    pub fn chip_active_bg(&self) -> Hsla {
        if self.wagecage {
            self.accent
        } else {
            alpha(self.accent, 0.18)
        }
    }

    pub fn chip_active_fg(&self) -> Hsla {
        if self.wagecage {
            self.on_accent
        } else {
            self.accent_hover
        }
    }

    pub fn chip_active_border(&self) -> Hsla {
        if self.wagecage {
            self.border_strong
        } else {
            alpha(self.accent, 0.75)
        }
    }
}

impl Palette {
    /// Mirror the tokens into `gpui-component`'s global `Theme` so its widgets
    /// (Button, Input, Tag, TabBar, TextView) follow the active theme.
    pub fn apply(&self, cx: &mut App) {
        let mode = if self.dark {
            ThemeMode::Dark
        } else {
            ThemeMode::Light
        };
        if Theme::global(cx).mode != mode {
            Theme::change(mode, None, cx);
        }

        let mut colors = ThemeColor::default();
        colors.background = self.bg;
        colors.foreground = self.text;
        colors.border = self.border;
        colors.muted = self.bg_surface3;
        colors.muted_foreground = self.text_muted;
        colors.accent = if self.wagecage {
            self.bg_surface3
        } else {
            self.bg_surface3
        };
        colors.accent_foreground = self.text;
        colors.primary = self.accent;
        colors.primary_hover = self.accent_hover;
        colors.primary_active = self.accent_hover;
        colors.primary_foreground = self.on_accent;
        colors.secondary = self.bg_surface2;
        colors.secondary_hover = self.bg_surface3;
        colors.secondary_active = self.bg_surface3;
        colors.secondary_foreground = self.text;
        colors.danger = self.danger;
        colors.danger_hover = self.danger;
        colors.danger_active = self.danger;
        colors.danger_foreground = self.on_accent;
        colors.success = self.success;
        colors.success_hover = self.success;
        colors.success_active = self.success;
        colors.success_foreground = self.on_accent;
        colors.warning = self.warning;
        colors.warning_hover = self.warning;
        colors.warning_active = self.warning;
        colors.warning_foreground = self.on_accent;
        colors.info = self.accent;
        colors.info_hover = self.accent_hover;
        colors.info_active = self.accent_hover;
        colors.info_foreground = self.on_accent;
        colors.ring = self.focus;
        colors.link = self.accent_hover;
        colors.link_hover = self.accent_hover;
        colors.link_active = self.accent;
        colors.input = self.border;
        colors.selection = alpha(self.accent, 0.3);
        colors.caret = self.text;
        colors.sidebar = self.bg_sidebar;
        colors.sidebar_foreground = self.text;
        colors.sidebar_border = self.border_subtle;
        colors.sidebar_accent = self.bg_active;
        colors.sidebar_accent_foreground = self.text;
        colors.sidebar_primary = self.accent;
        colors.sidebar_primary_foreground = self.on_accent;
        colors.tab = self.bg;
        colors.tab_active = self.bg_active;
        colors.tab_active_foreground = self.text;
        colors.tab_foreground = self.text_muted;
        colors.tab_bar = self.bg_sidebar;
        colors.tab_bar_segmented = self.bg_surface2;
        colors.table = self.bg;
        colors.table_head = self.bg_surface2;
        colors.table_head_foreground = self.text_muted;
        colors.table_row_border = self.border_subtle;
        colors.table_hover = self.bg_hover;
        colors.table_even = self.bg;
        colors.table_active = self.bg_active;
        colors.table_active_border = self.accent;
        colors.list = self.bg;
        colors.list_active = self.bg_active;
        colors.list_active_border = self.accent;
        colors.list_hover = self.bg_hover;
        colors.list_even = self.bg;
        colors.list_head = self.bg_surface2;
        colors.list_highlight_foreground = self.accent_hover;
        colors.title_bar = self.bg_sidebar;
        colors.title_bar_border = self.border_subtle;
        colors.status_bar = self.bg_sidebar;
        colors.status_bar_border = self.border_subtle;
        colors.popover = self.bg_surface;
        colors.popover_foreground = self.text;
        colors.overlay = hsla(0.0, 0.0, 0.0, 0.55);
        colors.window_border = self.border;
        colors.scrollbar = Hsla {
            a: 0.0,
            ..self.border_strong
        };
        colors.scrollbar_thumb = self.border_strong;
        colors.scrollbar_thumb_hover = self.text_faint;
        colors.progress_bar = self.bg_surface3;
        colors.skeleton = self.bg_surface2;
        colors.switch = self.bg_surface3;
        colors.switch_thumb = self.text;
        colors.group_box = self.bg_surface2;
        colors.group_box_foreground = self.text;
        colors.accordion = self.bg_surface2;
        colors.description_list_label = self.bg_surface2;
        colors.description_list_label_foreground = self.text_muted;
        colors.drop_target = alpha(self.accent, 0.2);
        colors.drag_border = self.accent;
        colors.slider_bar = self.bg_surface3;
        colors.slider_thumb = self.accent;
        colors.button = self.bg_surface2;
        colors.button_hover = self.bg_surface3;
        colors.button_active = self.bg_surface3;
        colors.button_foreground = self.text;
        colors.button_primary = self.accent;
        colors.button_primary_hover = self.accent_hover;
        colors.button_primary_active = self.accent_hover;
        colors.button_primary_foreground = self.on_accent;
        colors.button_secondary = self.bg_surface2;
        colors.button_secondary_hover = self.bg_surface3;
        colors.button_secondary_active = self.bg_surface3;
        colors.button_secondary_foreground = self.text;
        colors.button_danger = self.danger;
        colors.button_danger_hover = self.danger;
        colors.button_danger_active = self.danger;
        colors.button_danger_foreground = self.on_accent;
        colors.button_success = self.success;
        colors.button_success_hover = self.success;
        colors.button_success_active = self.success;
        colors.button_success_foreground = self.on_accent;
        colors.button_warning = self.warning;
        colors.button_warning_hover = self.warning;
        colors.button_warning_active = self.warning;
        colors.button_warning_foreground = self.on_accent;
        colors.button_info = self.accent;
        colors.button_info_hover = self.accent_hover;
        colors.button_info_active = self.accent_hover;
        colors.button_info_foreground = self.on_accent;

        let radius = px(self.radii.md);
        let radius_lg = px(self.radii.lg);
        let sans = self.sans.clone();
        let mono = self.mono.clone();
        let shadow = self.hard_shadow;

        Theme::update(cx, move |theme| {
            theme.colors = colors;
            theme.radius = radius;
            theme.radius_lg = radius_lg;
            theme.window_radius = px(0.0);
            theme.shadow = shadow;
            theme.font_family = sans;
            theme.mono_font_family = mono;
            theme.font_size = px(13.0);
            theme.mono_font_size = px(12.0);
            theme.focus_ring = false;
        });
    }
}
