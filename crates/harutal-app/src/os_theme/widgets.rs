//! Themed buttons and button tone rendering.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ButtonTone {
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
pub(super) enum IconPlacement {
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
    pub(super) fn new(label: String, tone: ButtonTone, theme: &HarutalTheme) -> Self {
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
                        valign: egui::Align::Center,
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
                        valign: egui::Align::Center,
                        ..Default::default()
                    },
                );
                job.append(
                    &self.label,
                    5.0,
                    egui::TextFormat {
                        font_id: button_font,
                        color: fg_override,
                        valign: egui::Align::Center,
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
                        valign: egui::Align::Center,
                        ..Default::default()
                    },
                );
                job.append(
                    icon,
                    5.0,
                    egui::TextFormat {
                        font_id: icon_font,
                        color: fg_override,
                        valign: egui::Align::Center,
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
