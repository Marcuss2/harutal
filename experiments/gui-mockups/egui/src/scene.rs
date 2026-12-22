//! Scene + theme data, loaded from the shared common/scene.json at compile time.
//!
//! The shared JSON is the single source of truth for every string and color token
//! shown by the mockup; this module only models the subset it renders.

use std::collections::BTreeMap;

use egui::Color32;
use serde::Deserialize;

pub const CANVAS_W: f32 = 1600.0;
pub const CANVAS_H: f32 = 1000.0;
pub const SIDEBAR_W: f32 = 255.0;
pub const INSPECTOR_W: f32 = 390.0;
pub const CENTER_W: f32 = CANVAS_W - SIDEBAR_W - INSPECTOR_W;

#[derive(Debug, Clone, Deserialize)]
pub struct Scene {
    pub brand: String,
    pub session_title: String,
    pub topbar: Topbar,
    pub sidebar: Sidebar,
    pub user: UserMessage,
    pub assistant: Assistant,
    pub composer: Composer,
    pub inspector: Inspector,
    pub themes: BTreeMap<String, ThemeDef>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Topbar {
    pub workspace: String,
    pub mode: String,
    pub badges: Vec<String>,
    pub subagents: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Sidebar {
    pub new_session: String,
    pub primary_nav: Vec<NavItem>,
    pub secondary_nav: Vec<NavItem>,
    pub workspaces_heading: String,
    pub workspaces: Vec<Workspace>,
    pub more_sessions: String,
    pub bottom_workspaces: Vec<Workspace>,
    pub bottom_nav: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct NavItem {
    pub label: String,
    pub icon: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Workspace {
    pub name: String,
    #[serde(default)]
    pub open: bool,
    #[serde(default)]
    pub sessions: Vec<SessionRow>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SessionRow {
    pub title: String,
    #[serde(default)]
    pub age: String,
    #[serde(default)]
    pub active: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UserMessage {
    pub text: String,
    pub time: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Assistant {
    pub elapsed: String,
    pub markdown: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Composer {
    pub placeholder: String,
    pub permission: String,
    pub meter: String,
    pub speed: String,
    pub model: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Inspector {
    pub tabs: Vec<TabDef>,
    pub title: String,
    pub meta: String,
    pub subagents: String,
    pub filters: Vec<String>,
    pub empty: String,
    pub new_task: String,
    pub main_agent: MainAgent,
    pub waiting: Waiting,
    pub expand: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TabDef {
    pub label: String,
    #[serde(default)]
    pub active: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MainAgent {
    pub role: String,
    pub title: String,
    pub subtitle: String,
    pub state: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Waiting {
    pub count: String,
    pub title: String,
}

/// A theme token set from themes.<id> in the shared scene.
#[derive(Debug, Clone, Deserialize)]
pub struct ThemeDef {
    pub id: String,
    pub label: String,
    pub mode: String,
    pub font_sans: String,
    pub font_brand: String,
    #[serde(default)]
    pub font_label: Option<String>,
    pub font_mono: String,
    pub border_width: u8,
    pub hard_shadow: bool,
    pub radii: Radii,
    pub palette: Palette,
}

#[derive(Debug, Clone, Copy, Deserialize)]
pub struct Radii {
    pub xs: u16,
    pub sm: u16,
    pub md: u16,
    pub lg: u16,
    pub xl: u16,
    pub pill: u16,
}

/// Palette tokens. The shared JSON uses camelCase keys; 8-digit hex is RGBA.
#[derive(Debug, Clone)]
pub struct Palette {
    pub bg: Color32,
    pub bg_sidebar: Color32,
    pub bg_surface: Color32,
    pub bg_surface2: Color32,
    pub bg_surface3: Color32,
    pub bg_composer: Color32,
    pub bg_user_bubble: Color32,
    pub bg_code: Color32,
    pub bg_code_header: Color32,
    pub bg_active: Color32,
    pub bg_hover: Color32,
    pub border_subtle: Color32,
    pub border: Color32,
    pub border_strong: Color32,
    pub text: Color32,
    pub text_secondary: Color32,
    pub text_muted: Color32,
    pub text_faint: Color32,
    pub accent: Color32,
    pub accent_hover: Color32,
    pub accent_soft: Color32,
    pub on_accent: Color32,
    pub success: Color32,
    pub warning: Color32,
    pub danger: Color32,
    pub done: Color32,
    pub shadow: Color32,
    pub focus: Color32,
}

/// Raw palette as written in scene.json (snake_case keys, all colors are hex strings).
#[derive(Deserialize)]
struct RawPalette {
    bg: String,
    bg_sidebar: String,
    bg_surface: String,
    bg_surface2: String,
    bg_surface3: String,
    bg_composer: String,
    bg_user_bubble: String,
    bg_code: String,
    bg_code_header: String,
    bg_active: String,
    bg_hover: String,
    border_subtle: String,
    border: String,
    border_strong: String,
    text: String,
    text_secondary: String,
    text_muted: String,
    text_faint: String,
    accent: String,
    accent_hover: String,
    accent_soft: String,
    on_accent: String,
    success: String,
    warning: String,
    danger: String,
    done: String,
    shadow: String,
    focus: String,
}

/// Parse #rrggbb or #rrggbbaa into a straight-alpha Color32.
pub fn parse_hex(s: &str) -> Result<Color32, String> {
    let h = s
        .trim()
        .strip_prefix('#')
        .ok_or_else(|| format!("color must start with #: {s}"))?;
    let byte = |i: usize| -> Result<u8, String> {
        u8::from_str_radix(&h[i..i + 2], 16).map_err(|_| format!("bad hex color: {s}"))
    };
    match h.len() {
        6 => Ok(Color32::from_rgb(byte(0)?, byte(2)?, byte(4)?)),
        8 => Ok(Color32::from_rgba_unmultiplied(
            byte(0)?,
            byte(2)?,
            byte(4)?,
            byte(6)?,
        )),
        _ => Err(format!("color must be #rrggbb or #rrggbbaa: {s}")),
    }
}

impl<'de> Deserialize<'de> for Palette {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let r = RawPalette::deserialize(deserializer)?;
        let c = |s: &str| parse_hex(s).map_err(serde::de::Error::custom);
        Ok(Self {
            bg: c(&r.bg)?,
            bg_sidebar: c(&r.bg_sidebar)?,
            bg_surface: c(&r.bg_surface)?,
            bg_surface2: c(&r.bg_surface2)?,
            bg_surface3: c(&r.bg_surface3)?,
            bg_composer: c(&r.bg_composer)?,
            bg_user_bubble: c(&r.bg_user_bubble)?,
            bg_code: c(&r.bg_code)?,
            bg_code_header: c(&r.bg_code_header)?,
            bg_active: c(&r.bg_active)?,
            bg_hover: c(&r.bg_hover)?,
            border_subtle: c(&r.border_subtle)?,
            border: c(&r.border)?,
            border_strong: c(&r.border_strong)?,
            text: c(&r.text)?,
            text_secondary: c(&r.text_secondary)?,
            text_muted: c(&r.text_muted)?,
            text_faint: c(&r.text_faint)?,
            accent: c(&r.accent)?,
            accent_hover: c(&r.accent_hover)?,
            accent_soft: c(&r.accent_soft)?,
            on_accent: c(&r.on_accent)?,
            success: c(&r.success)?,
            warning: c(&r.warning)?,
            danger: c(&r.danger)?,
            done: c(&r.done)?,
            shadow: c(&r.shadow)?,
            focus: c(&r.focus)?,
        })
    }
}

impl ThemeDef {
    /// True for the WAGECAGE.WTF themes (dark and light), which share the editorial
    /// brutalist design language but not the DSH colors.
    pub fn is_wagecage(&self) -> bool {
        self.id != "dsh"
    }

    pub fn is_light(&self) -> bool {
        self.mode == "light"
    }

    /// 4/4/0 hard offset shadow used by the WAGECAGE language.
    pub fn hard_shadow_offset(&self) -> (f32, f32) {
        (4.0, 4.0)
    }
}

impl Scene {
    /// Load the embedded copy of common/scene.json.
    pub fn load() -> Self {
        let raw = include_str!("../../common/scene.json");
        serde_json::from_str(raw).expect("common/scene.json must be valid for the mockup")
    }

    /// Resolve a CLI/--theme key (or a label prefix) to a theme id.
    pub fn resolve_theme_id(&self, key: &str) -> Option<String> {
        let key = key.trim().to_ascii_lowercase();
        if self.themes.contains_key(&key) {
            return Some(key);
        }
        // Friendly aliases.
        let alias = match key.as_str() {
            "dark" | "dsh" | "dsh-dark" | "deepseek" | "deepseek-harness" => "dsh",
            "wagecage" | "wc" | "wagecage-dark" | "wc-dark" => "wagecage-dark",
            "wagecage-light" | "wc-light" | "light" => "wagecage-light",
            _ => return None,
        };
        self.themes.contains_key(alias).then(|| alias.to_owned())
    }

    /// Theme cycle order required by SPEC.md: DSH Dark -> WAGECAGE Dark -> WAGECAGE Light.
    pub const THEME_CYCLE: [&'static str; 3] = ["dsh", "wagecage-dark", "wagecage-light"];

    pub fn next_theme_id(&self, current: &str) -> String {
        let idx = Self::THEME_CYCLE
            .iter()
            .position(|id| *id == current)
            .unwrap_or(0);
        Self::THEME_CYCLE[(idx + 1) % Self::THEME_CYCLE.len()].to_owned()
    }

    pub fn theme(&self, id: &str) -> &ThemeDef {
        self.themes
            .get(id)
            .or_else(|| self.themes.get("dsh"))
            .expect("scene.json must define the dsh theme")
    }

    pub fn theme_or(&self, id: &str) -> ThemeDef {
        self.theme(id).clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scene_loads_all_three_themes_and_tokens() {
        let scene = Scene::load();
        for id in Scene::THEME_CYCLE {
            assert!(scene.themes.contains_key(id), "missing theme {id}");
        }
        assert_eq!(
            scene.themes["dsh"].palette.bg,
            Color32::from_rgb(0x15, 0x15, 0x17)
        );
        assert_eq!(scene.themes["dsh"].palette.border_subtle.a(), 0x0f);
        assert!(scene.themes["dsh"].palette.border_subtle.a() > 0);
        assert!(scene.themes["wagecage-dark"].hard_shadow);
        assert!(scene.themes["wagecage-light"].is_light());
        assert_eq!(scene.themes["dsh"].radii.md, 12);
        assert_eq!(scene.themes["wagecage-dark"].radii.md, 0);
        assert_eq!(scene.session_title, "Rust AI harness architecture");
        assert_eq!(scene.user.time, "16:54");
        assert!(scene.assistant.markdown.contains("## 1. Primary framework"));
        assert!(scene
            .assistant
            .markdown
            .contains("| Option | Upside | Downside | Fit |"));
        assert!(!scene.sidebar.workspaces.is_empty());
        assert!(scene.inspector.filters.len() >= 10);
    }

    #[test]
    fn theme_cycle_and_aliases() {
        let scene = Scene::load();
        assert_eq!(scene.next_theme_id("dsh"), "wagecage-dark");
        assert_eq!(scene.next_theme_id("wagecage-dark"), "wagecage-light");
        assert_eq!(scene.next_theme_id("wagecage-light"), "dsh");
        assert_eq!(scene.resolve_theme_id("dsh").as_deref(), Some("dsh"));
        assert!(scene.resolve_theme_id("WAGECAGE-WTF").is_none());
        assert_eq!(
            scene.resolve_theme_id("wagecage-light").as_deref(),
            Some("wagecage-light")
        );
    }

    #[test]
    fn parses_rgba_hex() {
        let c = parse_hex("#ffffff0f").unwrap();
        assert_eq!(c, Color32::from_rgba_unmultiplied(255, 255, 255, 0x0f));
        assert_eq!(
            parse_hex("#151517").unwrap(),
            Color32::from_rgb(0x15, 0x15, 0x17)
        );
        assert!(parse_hex("nope").is_err());
    }
}
