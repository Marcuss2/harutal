//! Application state and top-level draw dispatch shared by the native window,
//! the offscreen screenshot renderer and the benchmark.

use egui_commonmark::CommonMarkCache;

use crate::scene::{Scene, ThemeDef};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockKind {
    Paragraph,
    Heading,
    Table,
    List,
}

#[derive(Debug, Clone)]
pub struct Block {
    pub kind: BlockKind,
    pub source: String,
}

/// Split the assistant markdown into top-level blocks so the transcript can be
/// virtualized per block. Table rows and list items stay in one block each.
pub fn split_markdown_blocks(markdown: &str) -> Vec<Block> {
    let mut blocks: Vec<Block> = Vec::new();
    let mut cur: Vec<&str> = Vec::new();
    let mut cur_kind = BlockKind::Paragraph;

    fn flush(blocks: &mut Vec<Block>, cur: &mut Vec<&str>, kind: BlockKind) {
        if !cur.is_empty() {
            blocks.push(Block {
                kind,
                source: cur.join("\n"),
            });
            cur.clear();
        }
    }

    for line in markdown.lines() {
        let line = line.trim_end();
        if line.trim().is_empty() {
            flush(&mut blocks, &mut cur, cur_kind);
            continue;
        }
        let kind = if line.starts_with('|') {
            BlockKind::Table
        } else if line.starts_with("- ") {
            BlockKind::List
        } else if line.starts_with('#') {
            BlockKind::Heading
        } else {
            BlockKind::Paragraph
        };
        // Consecutive table rows / list items stay in one block; headings are always single-line.
        if !cur.is_empty() && (kind != cur_kind || cur_kind == BlockKind::Heading) {
            flush(&mut blocks, &mut cur, cur_kind);
        }
        if cur.is_empty() {
            cur_kind = kind;
        }
        cur.push(line);
    }
    flush(&mut blocks, &mut cur, cur_kind);
    blocks
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeasureKey {
    pub md_width_bits: u32,
    pub theme_id: String,
}

pub struct TranscriptState {
    pub blocks: Vec<Block>,
    pub cache: CommonMarkCache,
    pub heights: Vec<f32>,
    pub measured_key: Option<MeasureKey>,
}

impl TranscriptState {
    pub fn new(markdown: &str) -> Self {
        Self {
            blocks: split_markdown_blocks(markdown),
            cache: CommonMarkCache::default(),
            heights: Vec::new(),
            measured_key: None,
        }
    }

    pub fn invalidate(&mut self) {
        self.measured_key = None;
        self.heights.clear();
    }
}

pub struct AppState {
    pub scene: Scene,
    pub theme_id: String,
    pub composer_text: String,
    /// Whether animated details (pulsing status dots, streaming caret) advance.
    /// Off for deterministic screenshots, on for the native app (--animate) and bench.
    pub animate: bool,
    pub anim_t: f32,
    pub bench_frame: u64,
    pub fonts_installed: bool,
    pub applied_theme: Option<String>,
    pub transcript: TranscriptState,
    /// Index into inspector.tabs for the active tab (defaults to the "Tasks" tab).
    pub active_tab: usize,
    /// Index into inspector.filters for the active filter tag (0 = "All").
    pub active_filter: usize,
}

impl AppState {
    pub fn new(scene: Scene, theme_id: &str, animate: bool) -> Self {
        let resolved = scene
            .resolve_theme_id(theme_id)
            .unwrap_or_else(|| "dsh".to_owned());
        let blocks = split_markdown_blocks(&scene.assistant.markdown);
        let active_tab = scene
            .inspector
            .tabs
            .iter()
            .position(|t| t.active)
            .unwrap_or(0);
        Self {
            scene,
            theme_id: resolved,
            composer_text: String::new(),
            animate,
            anim_t: 0.0,
            bench_frame: 0,
            fonts_installed: false,
            applied_theme: None,
            transcript: TranscriptState {
                blocks,
                cache: CommonMarkCache::default(),
                heights: Vec::new(),
                measured_key: None,
            },
            active_tab,
            active_filter: 0,
        }
    }

    pub fn theme(&self) -> &ThemeDef {
        self.scene.theme(&self.theme_id)
    }

    pub fn set_theme(&mut self, id: &str) {
        if let Some(resolved) = self.scene.resolve_theme_id(id) {
            if resolved != self.theme_id {
                self.theme_id = resolved;
                self.transcript.invalidate();
            }
        }
    }

    pub fn cycle_theme(&mut self) {
        let next = self.scene.next_theme_id(&self.theme_id);
        self.set_theme(&next);
    }

    /// Install fonts once and apply the egui style whenever the theme changes.
    pub fn ensure_ready(&mut self, ctx: &egui::Context) {
        if !self.fonts_installed {
            crate::theme::install_fonts(ctx);
            self.fonts_installed = true;
        }
        if self.applied_theme.as_deref() != Some(self.theme_id.as_str()) {
            let theme = self.scene.theme(&self.theme_id).clone();
            crate::theme::apply_theme(ctx, &theme);
            self.applied_theme = Some(self.theme_id.clone());
        }
    }

    /// Draw the complete scene into the root Ui (from eframe, kittest or raw wgpu).
    ///
    /// The layout uses the Ui's actual available rect, so the native window is
    /// responsive: at exactly 1600x1000 (offscreen screenshots / benchmark use an
    /// explicit 1600x1000 screen rect) it produces the sidebar 255 / inspector 390
    /// layout; in wider or narrower native windows the two rails shrink/clamp and
    /// the center column flexes.
    pub fn draw(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        self.ensure_ready(&ctx);

        // Keyboard shortcut: T cycles DSH Dark -> WAGECAGE Dark -> WAGECAGE Light.
        // Ignore while the composer has keyboard focus so typing a "t" works.
        if !ctx.egui_wants_keyboard_input() && ctx.input(|i| i.key_pressed(egui::Key::T)) {
            self.cycle_theme();
        }

        if self.animate {
            self.anim_t = ui.input(|i| i.time) as f32;
        } else {
            self.anim_t = 0.0;
        }

        let theme = self.scene.theme(&self.theme_id).clone();
        let root = ui.max_rect();
        ui.painter()
            .rect_filled(root, egui::CornerRadius::ZERO, theme.palette.bg);

        let Regions {
            sidebar: sidebar_rect,
            center: center_rect,
            inspector: inspector_rect,
        } = layout_regions(root);

        crate::sidebar::draw(ui, &self.scene, &theme, sidebar_rect);
        crate::center::draw(ui, self, &theme, center_rect);
        crate::inspector::draw(ui, self, &theme, inspector_rect);
    }
}

/// Horizontal region split for the current viewport width.
pub struct Regions {
    pub sidebar: egui::Rect,
    pub center: egui::Rect,
    pub inspector: egui::Rect,
}

/// Fixed-at-1600 rails that flex with the viewport: sidebar 255 px and inspector
/// 390 px at >= 1600 px wide (exactly SPEC's layout), shrinking proportionally on
/// narrower windows (min 170 / 260 px) so the center column can flex down to
/// ~470 px at 900 px width. Wider windows keep the rails fixed and grow the center.
pub fn layout_regions(root: egui::Rect) -> Regions {
    let w = root.width();
    let sidebar_w = (w * 0.18).clamp(170.0, crate::scene::SIDEBAR_W);
    let inspector_w = (w * 0.27).clamp(260.0, crate::scene::INSPECTOR_W);
    let sidebar =
        egui::Rect::from_min_max(root.min, egui::pos2(root.left() + sidebar_w, root.bottom()));
    let inspector =
        egui::Rect::from_min_max(egui::pos2(root.right() - inspector_w, root.top()), root.max);
    let center = egui::Rect::from_min_max(
        egui::pos2(sidebar.right(), root.top()),
        egui::pos2(inspector.left(), root.bottom()),
    );
    Regions {
        sidebar,
        center,
        inspector,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_splits_into_expected_blocks() {
        let scene = Scene::load();
        let blocks = split_markdown_blocks(&scene.assistant.markdown);
        let kinds: Vec<BlockKind> = blocks.iter().map(|b| b.kind).collect();
        assert!(kinds.contains(&BlockKind::Table));
        assert!(kinds.contains(&BlockKind::Heading));
        assert!(kinds.contains(&BlockKind::List));
        // The table stays a single block containing all rows.
        let table = blocks.iter().find(|b| b.kind == BlockKind::Table).unwrap();
        assert_eq!(table.source.lines().count(), 6);
        // All non-whitespace source content is preserved.
        let joined: String = blocks
            .iter()
            .map(|b| b.source.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        for word in [
            "egui / eframe 0.38.x",
            "Ruled out:",
            "Fallback posture",
            "streaming tail",
        ] {
            assert!(joined.contains(word), "missing {word} after block split");
        }
        assert!(joined.contains("**My read:**"));
        assert!(joined.contains("- **A."));
    }

    #[test]
    fn regions_match_spec_at_1600_and_flex_elsewhere() {
        let r = |w: f32, h: f32| {
            layout_regions(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(w, h),
            ))
        };
        let spec = r(1600.0, 1000.0);
        assert_eq!(spec.sidebar.width(), 255.0);
        assert_eq!(spec.inspector.width(), 390.0);
        assert_eq!(spec.center.width(), 955.0);
        let narrow = r(1100.0, 700.0);
        assert!(
            narrow.center.width() > 560.0,
            "center must flex, got {}",
            narrow.center.width()
        );
        assert_eq!(
            narrow.sidebar.width() + narrow.center.width() + narrow.inspector.width(),
            1100.0
        );
        assert!(narrow.sidebar.width() < 255.0 && narrow.inspector.width() < 390.0);
        let wide = r(2000.0, 1250.0);
        assert_eq!(wide.sidebar.width(), 255.0);
        assert_eq!(wide.inspector.width(), 390.0);
        assert_eq!(wide.center.width(), 1355.0);
        assert_eq!(wide.center.height(), 1250.0);
    }

    #[test]
    fn state_cycles_themes_and_invalidates_layout() {
        let scene = Scene::load();
        let mut state = AppState::new(scene, "dsh", false);
        state.transcript.measured_key = Some(MeasureKey {
            md_width_bits: 0,
            theme_id: "dsh".into(),
        });
        state.cycle_theme();
        assert_eq!(state.theme_id, "wagecage-dark");
        assert!(state.transcript.measured_key.is_none());
        state.cycle_theme();
        assert_eq!(state.theme_id, "wagecage-light");
        state.cycle_theme();
        assert_eq!(state.theme_id, "dsh");
    }
}
