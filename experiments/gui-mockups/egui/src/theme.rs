//! Theme engine for the mockup.
//!
//! Every color comes from Scene.themes tokens; this module turns one theme token set
//! into egui Style/Visuals and provides font, radius and painting helpers.
//! DSH uses Noto Sans + Montserrat + IBM Plex Mono with rounded, flat surfaces.
//! WAGECAGE.WTF uses Roboto + Roboto Condensed (uppercase tracked labels) + IBM Plex
//! Mono with square corners, 2 px hard borders and 4/4/0 hard offset shadows.

use std::sync::Arc;

use egui::{
    style::{WidgetVisuals, Widgets},
    text::{LayoutJob, TextFormat},
    Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, FontSelection, Margin,
    Stroke, StrokeKind, Style, TextStyle, Theme, ThemePreference, Visuals,
};

use crate::scene::{Palette, ThemeDef};

pub const F_DSH_SANS: &str = "dsh-sans";
pub const F_DSH_SEMI: &str = "dsh-semi";
pub const F_DSH_BOLD: &str = "dsh-bold";
pub const F_DSH_BRAND: &str = "dsh-brand";
pub const F_WC_SANS: &str = "wc-sans";
pub const F_WC_MED: &str = "wc-med";
pub const F_WC_BOLD: &str = "wc-bold";
pub const F_WC_LABEL: &str = "wc-label";
pub const F_WC_LABEL_SEMI: &str = "wc-label-semi";
pub const F_MONO: &str = "mono";
pub const F_MONO_MED: &str = "mono-med";

fn family(name: &str) -> FontFamily {
    FontFamily::Name(name.into())
}

/// Register all bundled fonts (static instances derived from common/fonts plus the
/// Phosphor icon font) on the egui context. Safe to call once at startup.
pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();

    let data: [(&str, &[u8]); 11] = [
        (
            F_DSH_SANS,
            include_bytes!("../assets/fonts/NotoSans-Regular.ttf"),
        ),
        (
            F_DSH_SEMI,
            include_bytes!("../assets/fonts/NotoSans-SemiBold.ttf"),
        ),
        (
            F_DSH_BOLD,
            include_bytes!("../assets/fonts/NotoSans-Bold.ttf"),
        ),
        (
            F_DSH_BRAND,
            include_bytes!("../assets/fonts/Montserrat-Bold.ttf"),
        ),
        (
            F_WC_SANS,
            include_bytes!("../assets/fonts/Roboto-Regular.ttf"),
        ),
        (
            F_WC_MED,
            include_bytes!("../assets/fonts/Roboto-Medium.ttf"),
        ),
        (F_WC_BOLD, include_bytes!("../assets/fonts/Roboto-Bold.ttf")),
        (
            F_WC_LABEL,
            include_bytes!("../assets/fonts/RobotoCondensed-Bold.ttf"),
        ),
        (
            F_WC_LABEL_SEMI,
            include_bytes!("../assets/fonts/RobotoCondensed-SemiBold.ttf"),
        ),
        (
            F_MONO,
            include_bytes!("../assets/fonts/IBMPlexMono-Regular.ttf"),
        ),
        (
            F_MONO_MED,
            include_bytes!("../assets/fonts/IBMPlexMono-Medium.ttf"),
        ),
    ];
    for (name, bytes) in data {
        fonts
            .font_data
            .insert(name.to_owned(), Arc::new(FontData::from_static(bytes)));
    }

    // Phosphor regular icons (adds the "phosphor" family and a fallback).
    egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);

    let fallbacks = ["phosphor", "egui-icons"];
    let mk = |primary: &[&str]| -> Vec<String> {
        primary
            .iter()
            .chain(fallbacks.iter())
            .map(|s| (*s).to_owned())
            .collect()
    };

    fonts.families.insert(family(F_DSH_SANS), mk(&[F_DSH_SANS]));
    fonts
        .families
        .insert(family(F_DSH_SEMI), mk(&[F_DSH_SEMI, F_DSH_SANS]));
    fonts
        .families
        .insert(family(F_DSH_BOLD), mk(&[F_DSH_BOLD, F_DSH_SANS]));
    fonts
        .families
        .insert(family(F_DSH_BRAND), mk(&[F_DSH_BRAND, F_DSH_SANS]));
    fonts.families.insert(family(F_WC_SANS), mk(&[F_WC_SANS]));
    fonts
        .families
        .insert(family(F_WC_MED), mk(&[F_WC_MED, F_WC_SANS]));
    fonts
        .families
        .insert(family(F_WC_BOLD), mk(&[F_WC_BOLD, F_WC_SANS]));
    fonts
        .families
        .insert(family(F_WC_LABEL), mk(&[F_WC_LABEL, F_WC_SANS]));
    fonts
        .families
        .insert(family(F_WC_LABEL_SEMI), mk(&[F_WC_LABEL_SEMI, F_WC_SANS]));
    fonts.families.insert(family(F_MONO), mk(&[F_MONO, "Hack"]));
    fonts
        .families
        .insert(family(F_MONO_MED), mk(&[F_MONO_MED, F_MONO, "Hack"]));

    // Sensible generic families for stock egui widgets and commonmark.
    fonts.families.insert(
        FontFamily::Proportional,
        mk(&[F_DSH_SANS, F_WC_SANS, F_MONO]),
    );
    fonts
        .families
        .insert(FontFamily::Monospace, mk(&[F_MONO, "Hack"]));

    ctx.set_fonts(fonts);
}

impl ThemeDef {
    // ---- typography -------------------------------------------------------

    pub fn font_regular(&self, size: f32) -> FontId {
        if self.is_wagecage() {
            FontId::new(size, family(F_WC_SANS))
        } else {
            FontId::new(size, family(F_DSH_SANS))
        }
    }

    /// Medium / semibold weight for UI labels.
    pub fn font_medium(&self, size: f32) -> FontId {
        if self.is_wagecage() {
            FontId::new(size, family(F_WC_MED))
        } else {
            FontId::new(size, family(F_DSH_SEMI))
        }
    }

    pub fn font_bold(&self, size: f32) -> FontId {
        if self.is_wagecage() {
            FontId::new(size, family(F_WC_BOLD))
        } else {
            FontId::new(size, family(F_DSH_BOLD))
        }
    }

    /// Brand / display face: Montserrat Bold for DSH; condensed bold for WAGECAGE.
    pub fn font_brand(&self, size: f32) -> FontId {
        if self.is_wagecage() {
            FontId::new(size, family(F_WC_LABEL))
        } else {
            FontId::new(size, family(F_DSH_BRAND))
        }
    }

    /// Section / tab / button labels. Callers uppercase the text for WAGECAGE and
    /// add letter spacing via layout_text(..., tracking).
    pub fn font_label(&self, size: f32) -> FontId {
        if self.is_wagecage() {
            FontId::new(size, family(F_WC_LABEL))
        } else {
            FontId::new(size, family(F_DSH_SEMI))
        }
    }

    pub fn font_label_semi(&self, size: f32) -> FontId {
        if self.is_wagecage() {
            FontId::new(size, family(F_WC_LABEL_SEMI))
        } else {
            FontId::new(size, family(F_DSH_SEMI))
        }
    }

    pub fn font_mono(&self, size: f32) -> FontId {
        FontId::new(size, family(F_MONO))
    }

    pub fn font_mono_med(&self, size: f32) -> FontId {
        FontId::new(size, family(F_MONO_MED))
    }

    pub fn icon_font(&self, size: f32) -> FontId {
        FontId::new(size, family("phosphor"))
    }

    /// Uppercase labels for the WAGECAGE language; unchanged for DSH.
    pub fn label_case(&self, text: &str) -> String {
        if self.is_wagecage() {
            text.to_uppercase()
        } else {
            text.to_owned()
        }
    }

    pub fn tracking(&self, base: f32) -> f32 {
        if self.is_wagecage() {
            base
        } else {
            0.0
        }
    }

    pub fn font_selection(&self, size: f32) -> FontSelection {
        FontSelection::FontId(self.font_regular(size))
    }

    // ---- shape tokens -----------------------------------------------------

    pub fn radius(&self, px: u16) -> CornerRadius {
        // CornerRadius stores u8 radii; the pill token (999) clamps to fully round.
        CornerRadius::same(px.min(255) as u8)
    }

    pub fn radius_f(&self, px: u16) -> f32 {
        px as f32
    }

    pub fn pill(&self) -> CornerRadius {
        self.radius(self.radii.pill)
    }

    pub fn border_px(&self) -> f32 {
        self.border_width as f32
    }

    pub fn hairline(&self) -> Stroke {
        if self.is_wagecage() {
            Stroke::new(1.0, self.palette.border_subtle)
        } else {
            Stroke::new(1.0, self.palette.border_subtle)
        }
    }

    /// Border used for cards / panels / inputs.
    pub fn card_stroke(&self) -> Stroke {
        if self.is_wagecage() {
            Stroke::new(self.border_px(), self.palette.border)
        } else {
            Stroke::new(1.0, self.palette.border)
        }
    }

    /// Strong major-section rule.
    pub fn section_stroke(&self) -> Stroke {
        if self.is_wagecage() {
            Stroke::new(self.border_px(), self.palette.border_strong)
        } else {
            Stroke::new(1.0, self.palette.border_subtle)
        }
    }

    /// Hard offset shadow for buttons/cards in WAGECAGE themes, None for DSH.
    pub fn hard_shadow(&self, offset: f32) -> Option<(egui::Vec2, Color32)> {
        if self.hard_shadow {
            Some((egui::vec2(offset, offset), self.palette.shadow))
        } else {
            None
        }
    }

    /// Soft blue-tinted selection glow: DSH uses a soft accent outline, WAGECAGE a hard border.
    pub fn selected_outline(&self) -> Stroke {
        if self.is_wagecage() {
            Stroke::new(self.border_px(), self.palette.accent)
        } else {
            Stroke::new(1.5, mix(self.palette.accent, self.palette.bg, 0.15))
        }
    }

    pub fn panel_bg(&self) -> Color32 {
        self.palette.bg
    }

    pub fn sidebar_bg(&self) -> Color32 {
        self.palette.bg_sidebar
    }

    pub fn inspector_bg(&self) -> Color32 {
        self.palette.bg
    }

    // ---- egui style -------------------------------------------------------

    pub fn build_style(&self) -> Style {
        let mut style = Style::default();
        let p = &self.palette;
        let wc = self.is_wagecage();
        let bw = self.border_px();

        style.text_styles = [
            (TextStyle::Small, self.font_regular(10.5)),
            (TextStyle::Body, self.font_regular(13.5)),
            (TextStyle::Monospace, self.font_mono(12.0)),
            (TextStyle::Button, self.font_medium(12.5)),
            (
                TextStyle::Heading,
                if wc {
                    self.font_label(16.5)
                } else {
                    self.font_bold(17.0)
                },
            ),
        ]
        .into();

        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(8.0, 5.0);
        style.spacing.window_margin = Margin::same(0);
        style.spacing.menu_margin = Margin::same(6);
        style.spacing.indent = 16.0;
        style.spacing.interact_size = egui::vec2(32.0, 28.0);
        style.spacing.scroll.bar_width = if wc { 7.0 } else { 4.0 };
        style.spacing.scroll.floating = true;
        style.spacing.scroll.dormant_background_opacity = if wc { 0.0 } else { 0.0 };
        style.spacing.scroll.active_background_opacity = if wc { 0.0 } else { 0.0 };
        style.spacing.scroll.interact_background_opacity = if wc { 0.0 } else { 0.0 };
        style.spacing.scroll.dormant_handle_opacity = if wc { 0.55 } else { 0.45 };
        style.spacing.scroll.active_handle_opacity = 0.85;
        style.spacing.scroll.interact_handle_opacity = 0.95;
        style.interaction.selectable_labels = false;
        style.url_in_tooltip = true;
        style.animation_time = 0.10;

        let mut visuals = if self.is_light() {
            Visuals::light()
        } else {
            Visuals::dark()
        };
        visuals.dark_mode = !self.is_light();
        visuals.override_text_color = Some(p.text);
        visuals.weak_text_color = Some(p.text_faint);
        visuals.hyperlink_color = p.accent_hover;
        visuals.faint_bg_color = p.bg_surface2;
        visuals.extreme_bg_color = p.bg_surface;
        visuals.panel_fill = p.bg;
        visuals.window_fill = p.bg_surface;
        visuals.window_stroke = Stroke::new(bw, p.border);
        visuals.window_corner_radius = self.radius(self.radii.md);
        visuals.menu_corner_radius = self.radius(self.radii.sm);
        visuals.window_shadow = egui::epaint::Shadow::NONE;
        visuals.popup_shadow = egui::epaint::Shadow::NONE;
        visuals.selection.bg_fill = p.accent_soft;
        visuals.selection.stroke = Stroke::new(1.0, p.on_accent);
        visuals.warn_fg_color = p.warning;
        visuals.error_fg_color = p.danger;
        visuals.code.bg_color = p.bg_code;
        visuals.code.stroke = Stroke::new(1.0, p.border_subtle);
        visuals.code.text_color = Some(p.text);
        visuals.code.corner_radius = self.radius(self.radii.xs);
        visuals.code.margin = Margin::symmetric(4, 0);

        let radius = self.radius(self.radii.md);
        let stroke_w = if wc { bw } else { 1.0 };
        visuals.widgets = Widgets {
            noninteractive: WidgetVisuals {
                bg_fill: p.bg,
                weak_bg_fill: p.bg_surface,
                bg_stroke: Stroke::new(stroke_w, p.border),
                corner_radius: if wc { CornerRadius::ZERO } else { radius },
                fg_stroke: Stroke::new(1.0, p.text),
                expansion: 0.0,
            },
            inactive: WidgetVisuals {
                bg_fill: p.bg_surface2,
                weak_bg_fill: p.bg_surface,
                bg_stroke: Stroke::new(stroke_w, p.border),
                corner_radius: if wc { CornerRadius::ZERO } else { radius },
                fg_stroke: Stroke::new(1.0, p.text_secondary),
                expansion: 0.0,
            },
            hovered: WidgetVisuals {
                bg_fill: p.bg_surface3,
                weak_bg_fill: p.bg_hover,
                bg_stroke: Stroke::new(stroke_w, if wc { p.border } else { p.border_strong }),
                corner_radius: if wc { CornerRadius::ZERO } else { radius },
                fg_stroke: Stroke::new(1.0, p.text),
                expansion: 0.0,
            },
            active: WidgetVisuals {
                bg_fill: p.bg_active,
                weak_bg_fill: p.bg_surface3,
                bg_stroke: Stroke::new(stroke_w, if wc { p.accent } else { p.border_strong }),
                corner_radius: if wc { CornerRadius::ZERO } else { radius },
                fg_stroke: Stroke::new(1.0, p.text),
                expansion: 0.0,
            },
            open: WidgetVisuals {
                bg_fill: p.bg_active,
                weak_bg_fill: p.bg_hover,
                bg_stroke: Stroke::new(stroke_w, p.border),
                corner_radius: if wc { CornerRadius::ZERO } else { radius },
                fg_stroke: Stroke::new(1.0, p.text),
                expansion: 0.0,
            },
        };
        style.visuals = visuals;
        style
    }

    /// Style tweaks scoped to markdown rendering via egui_commonmark.
    pub fn markdown_style(&self, style: &mut Style) {
        let p = &self.palette;
        let wc = self.is_wagecage();
        let mut v = style.visuals.clone();
        // Body text uses the secondary tone so egui_commonmark's strong runs (which use
        // visuals.strong_text_color() == widgets.active.fg_stroke.color) read brighter.
        v.override_text_color = Some(p.text_secondary);
        v.widgets.active.fg_stroke.color = p.text;
        v.weak_text_color = Some(p.text_muted);
        v.hyperlink_color = if wc { p.accent_hover } else { p.accent_hover };
        // Group frames (used by egui_commonmark tables) and striped rows.
        v.widgets.noninteractive.bg_fill = p.bg_surface;
        v.widgets.noninteractive.weak_bg_fill = p.bg_surface2;
        v.widgets.noninteractive.bg_stroke = Stroke::new(
            if wc { self.border_px() } else { 1.0 },
            if wc { p.border } else { p.border },
        );
        v.widgets.noninteractive.corner_radius = self.radius(self.radii.sm);
        v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.text_secondary);
        v.faint_bg_color = if wc { p.bg_surface2 } else { p.bg_surface2 };
        v.extreme_bg_color = p.bg_surface;
        v.code.bg_color = p.bg_code;
        v.code.stroke = Stroke::new(
            if wc { self.border_px() } else { 1.0 },
            if wc { p.border_subtle } else { p.border_subtle },
        );
        v.code.corner_radius = self.radius(if wc { 0 } else { self.radii.xs });
        v.code.text_color = Some(if wc { p.text } else { p.text });
        v.code.margin = Margin::symmetric(3, 0);
        v.grid.striped = true;
        v.grid.stripe_fill = Some(p.bg_surface2);
        style.visuals = v;

        // Heading sizes for commonmark: scale down from the base Heading style.
        style.text_styles.insert(
            TextStyle::Heading,
            if wc {
                self.font_label(16.5)
            } else {
                self.font_bold(17.0)
            },
        );
        style.text_styles.insert(
            TextStyle::Body,
            if wc {
                self.font_regular(13.5)
            } else {
                self.font_regular(14.0)
            },
        );
        style
            .text_styles
            .insert(TextStyle::Monospace, self.font_mono(12.0));
        style.spacing.item_spacing = egui::vec2(6.0, 5.0);
    }
}

/// Apply a theme to the egui context. Fonts are installed separately once.
pub fn apply_theme(ctx: &egui::Context, theme: &ThemeDef) {
    let style = Arc::new(theme.build_style());
    ctx.set_theme(ThemePreference::Dark);
    ctx.set_style_of(Theme::Dark, style.clone());
    ctx.set_style_of(Theme::Light, style);
}

// ---- color utilities ------------------------------------------------------

/// Linear interpolation between two straight-alpha colors (t in 0..=1).
pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let a4 = a.to_srgba_unmultiplied();
    let b4 = b.to_srgba_unmultiplied();
    let l = |x: u8, y: u8| -> u8 {
        (x as f32 + (y as f32 - x as f32) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Color32::from_rgba_unmultiplied(
        l(a4[0], b4[0]),
        l(a4[1], b4[1]),
        l(a4[2], b4[2]),
        l(a4[3], b4[3]),
    )
}

/// Replace a color's alpha channel.
pub fn with_alpha(c: Color32, alpha: u8) -> Color32 {
    let s = c.to_srgba_unmultiplied();
    Color32::from_rgba_unmultiplied(s[0], s[1], s[2], alpha)
}

/// Blend a foreground over an opaque background with a given opacity, returning opaque color.
pub fn over(bg: Color32, fg: Color32, opacity: f32) -> Color32 {
    let fg = with_alpha(fg, (opacity.clamp(0.0, 1.0) * 255.0).round() as u8);
    let s = fg.to_srgba_unmultiplied();
    let b = bg.to_srgba_unmultiplied();
    let a = opacity.clamp(0.0, 1.0);
    Color32::from_rgb(
        (b[0] as f32 * (1.0 - a) + s[0] as f32 * a).round() as u8,
        (b[1] as f32 * (1.0 - a) + s[1] as f32 * a).round() as u8,
        (b[2] as f32 * (1.0 - a) + s[2] as f32 * a).round() as u8,
    )
}

// ---- text + box painting helpers -----------------------------------------

/// Lay out text with an explicit font, optional wrap width, row limit and tracking.
pub fn layout_text(
    ui: &egui::Ui,
    text: &str,
    font: FontId,
    color: Color32,
    wrap_width: f32,
    max_rows: usize,
    letter_spacing: f32,
) -> Arc<egui::Galley> {
    let mut job = LayoutJob::default();
    job.append(
        text,
        0.0,
        TextFormat {
            font_id: font,
            color,
            extra_letter_spacing: letter_spacing,
            ..Default::default()
        },
    );
    if wrap_width.is_finite() && wrap_width > 0.0 {
        job.wrap.max_width = wrap_width;
    }
    if max_rows > 0 {
        job.wrap.max_rows = max_rows;
        job.wrap.overflow_character = Some('…');
    }
    ui.painter().layout_job(job)
}

/// Measure a single-line string (no wrapping).
pub fn measure_text(ui: &egui::Ui, text: &str, font: FontId, letter_spacing: f32) -> egui::Vec2 {
    let galley = layout_text(
        ui,
        text,
        font,
        Color32::WHITE,
        f32::INFINITY,
        0,
        letter_spacing,
    );
    galley.size()
}

/// Paint a rounded (or square) box with optional shadow and inside border.
pub fn paint_box(
    painter: &egui::Painter,
    rect: egui::Rect,
    corner: CornerRadius,
    fill: Color32,
    border: Option<Stroke>,
    shadow: Option<(egui::Vec2, Color32)>,
) {
    if let Some((offset, color)) = shadow {
        if color.a() > 0 {
            painter.rect_filled(rect.translate(offset), corner, color);
        }
    }
    if fill.a() > 0 {
        painter.rect_filled(rect, corner, fill);
    }
    if let Some(stroke) = border {
        if stroke.width > 0.0 && stroke.color.a() > 0 {
            painter.rect_stroke(rect, corner, stroke, StrokeKind::Inside);
        }
    }
}

/// Paint only the shadow of a box (useful when content is painted separately).
pub fn paint_shadow(
    painter: &egui::Painter,
    rect: egui::Rect,
    corner: CornerRadius,
    shadow: Option<(egui::Vec2, Color32)>,
) {
    if let Some((offset, color)) = shadow {
        if color.a() > 0 {
            painter.rect_filled(rect.translate(offset), corner, color);
        }
    }
}

/// Draw a horizontal hairline or rule inside rect at y.
pub fn hline(painter: &egui::Painter, x0: f32, x1: f32, y: f32, stroke: Stroke) {
    painter.line_segment([egui::pos2(x0, y), egui::pos2(x1, y)], stroke);
}

/// Mix a raw palette color for convenience in layout modules.
pub fn hover_fill(p: &Palette, hovered: bool, base: Color32, hover: Color32) -> Color32 {
    if hovered {
        hover
    } else {
        let _ = p;
        base
    }
}
