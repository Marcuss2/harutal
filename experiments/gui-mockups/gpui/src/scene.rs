//! Scene data model loaded from the shared `common/scene.json`.
//!
//! The JSON is embedded at compile time so the release binary is standalone.

#![allow(dead_code)]

use serde::Deserialize;
use std::collections::HashMap;

#[derive(Debug, Clone, Deserialize)]
pub struct Scene {
    pub canvas: Canvas,
    pub brand: String,
    pub session_title: String,
    pub topbar: Topbar,
    pub sidebar: Sidebar,
    pub user: UserMessage,
    pub assistant: Assistant,
    pub composer: Composer,
    pub inspector: Inspector,
    pub themes: HashMap<String, ThemeSpec>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Canvas {
    pub width: u32,
    pub height: u32,
    #[serde(default = "one")]
    pub scale: f32,
}

fn one() -> f32 {
    1.0
}

#[derive(Debug, Clone, Deserialize)]
pub struct Topbar {
    pub workspace: String,
    pub mode: String,
    #[serde(default)]
    pub badges: Vec<String>,
    pub subagents: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Sidebar {
    pub new_session: String,
    #[serde(default)]
    pub primary_nav: Vec<NavItem>,
    #[serde(default)]
    pub secondary_nav: Vec<NavItem>,
    pub workspaces_heading: String,
    #[serde(default)]
    pub workspaces: Vec<Workspace>,
    pub more_sessions: String,
    #[serde(default)]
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
    pub sessions: Vec<Session>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Session {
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
    #[serde(default)]
    pub tabs: Vec<InspectorTab>,
    pub title: String,
    pub meta: String,
    pub subagents: String,
    #[serde(default)]
    pub filters: Vec<String>,
    pub empty: String,
    pub new_task: String,
    pub main_agent: MainAgent,
    pub waiting: Waiting,
    pub expand: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct InspectorTab {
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

#[derive(Debug, Clone, Deserialize)]
pub struct ThemeSpec {
    pub id: String,
    pub label: String,
    pub mode: String,
    pub font_sans: String,
    pub font_brand: String,
    pub font_mono: String,
    #[serde(default)]
    pub font_label: Option<String>,
    pub border_width: f32,
    pub hard_shadow: bool,
    #[serde(default)]
    pub radii: HashMap<String, f32>,
    #[serde(default)]
    pub palette: HashMap<String, String>,
}

impl Scene {
    /// Load the shared scene definition that is compiled into the binary.
    pub fn load() -> Self {
        let raw = include_str!("../../common/scene.json");
        serde_json::from_str(raw).expect("common/scene.json must be valid")
    }

    pub fn theme(&self, key: &str) -> &ThemeSpec {
        self.themes
            .get(key)
            .unwrap_or_else(|| panic!("theme `{key}` missing from scene.json"))
    }
}
