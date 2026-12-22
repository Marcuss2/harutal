//! Custom GFM table renderer for the assistant answer.
//!
//! egui_commonmark 0.27 lays tables out in an unconstrained horizontal ScrollArea,
//! so the shared 4-column table overflowed the 760 px transcript column instead of
//! wrapping. This module renders the table block from scene.json with wrapped cells,
//! inline **bold** and code spans, DSH hairlines or WAGECAGE hard grid rules.

use std::sync::Arc;

use egui::text::{LayoutJob, TextFormat};
use egui::{pos2, vec2, Color32, FontId, Galley, Margin, Rect, Stroke, StrokeKind, Ui};

use crate::scene::ThemeDef;
use crate::theme::{paint_box, with_alpha};

pub struct TableLayout {
    pub col_widths: Vec<f32>,
    /// Row 0 is the header row.
    pub rows: Vec<Vec<Arc<Galley>>>,
    pub row_heights: Vec<f32>,
    pub total_h: f32,
    pub pad_x: f32,
    pub pad_y: f32,
    pub header_pad_y: f32,
    pub width: f32,
    pub wc: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InlineKind {
    Normal,
    Bold,
    Code,
}

fn split_table_row(line: &str) -> Vec<String> {
    let t = line.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = t.strip_suffix('|').unwrap_or(t);
    t.split('|').map(|c| c.trim().to_owned()).collect()
}

fn is_delimiter_row(cells: &[String]) -> bool {
    !cells.is_empty()
        && cells.iter().all(|c| {
            let c = c.trim();
            !c.is_empty() && c.chars().all(|ch| ch == '-' || ch == ':' || ch == ' ')
        })
}

/// Parse **bold** and code spans in a cell, producing a wrapped LayoutJob whose
/// sections carry real bold faces (DSH Noto Sans Bold, WAGECAGE Roboto Bold) and
/// code chips (IBM Plex Mono with background + border).
fn inline_job(
    theme: &ThemeDef,
    text: &str,
    base_font: FontId,
    base_color: Color32,
    base_size: f32,
    wrap_width: f32,
    header: bool,
) -> LayoutJob {
    let p = &theme.palette;
    let wc = theme.is_wagecage();
    let mut job = LayoutJob::default();
    job.wrap.max_width = wrap_width;

    let mut segments: Vec<(String, InlineKind)> = Vec::new();
    let mut cur = String::new();
    let mut kind = InlineKind::Normal;
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    let backtick = '\u{60}';
    while i < chars.len() {
        let ch = chars[i];
        if ch == '*' && i + 1 < chars.len() && chars[i + 1] == '*' && !header {
            if !cur.is_empty() {
                segments.push((std::mem::take(&mut cur), kind));
            }
            kind = if kind == InlineKind::Bold {
                InlineKind::Normal
            } else {
                InlineKind::Bold
            };
            i += 2;
            continue;
        }
        if ch == backtick && !header {
            if !cur.is_empty() {
                segments.push((std::mem::take(&mut cur), kind));
            }
            kind = if kind == InlineKind::Code {
                InlineKind::Normal
            } else {
                InlineKind::Code
            };
            i += 1;
            continue;
        }
        cur.push(ch);
        i += 1;
    }
    if !cur.is_empty() {
        segments.push((cur, kind));
    }

    for (seg, k) in segments {
        if seg.is_empty() {
            continue;
        }
        let fmt = match k {
            InlineKind::Normal => TextFormat {
                font_id: base_font.clone(),
                color: base_color,
                ..Default::default()
            },
            InlineKind::Bold => TextFormat {
                font_id: if header {
                    theme.font_label(base_size)
                } else if wc {
                    theme.font_bold(base_size)
                } else {
                    theme.font_bold(base_size)
                },
                color: p.text,
                ..Default::default()
            },
            InlineKind::Code => TextFormat {
                font_id: theme.font_mono(base_size - 1.0),
                color: p.text,
                background: p.bg_code,
                background_stroke: Stroke::new(1.0, p.border_subtle),
                background_corner_radius: theme.radius(if wc { 0 } else { 3 }),
                background_margin: Margin::symmetric(if wc { 3 } else { 2 }, 0),
                ..Default::default()
            },
        };
        job.append(&seg, 0.0, fmt);
    }
    job
}

/// Build the table layout (galleys + row heights) for a markdown table block.
/// Deterministic for a given width and theme, so it can be used for both the
/// one-time height measurement pass and the visible rendering pass.
pub fn build(ui: &Ui, theme: &ThemeDef, source: &str, width: f32) -> Option<TableLayout> {
    let lines: Vec<&str> = source.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.len() < 2 {
        return None;
    }
    let mut rows_src: Vec<Vec<String>> = Vec::new();
    let header = split_table_row(lines[0]);
    let ncols = header.len().max(1);
    rows_src.push(header);
    for line in &lines[1..] {
        let cells = split_table_row(line);
        if is_delimiter_row(&cells) && rows_src.len() == 1 {
            continue;
        }
        let mut cells = cells;
        cells.resize(ncols, String::new());
        rows_src.push(cells);
    }

    let wc = theme.is_wagecage();
    let p = &theme.palette;
    let pad_x = if wc { 12.0 } else { 10.0 };
    let pad_y = if wc { 12.0 } else { 9.0 };
    let header_pad_y = if wc { 10.0 } else { 8.0 };

    // Column proportions tuned for the shared 4-column Option/Upside/Downside/Fit table.
    let fracs: Vec<f32> = match ncols {
        4 => vec![0.19, 0.27, 0.30, 0.24],
        n => vec![1.0 / n as f32; n],
    };
    let mut col_widths: Vec<f32> = fracs
        .iter()
        .map(|f| (width * f * 2.0).round() / 2.0)
        .collect();
    // Fix rounding drift so the columns exactly fill width.
    let sum: f32 = col_widths.iter().sum();
    if let Some(last) = col_widths.last_mut() {
        *last += width - sum;
    }

    let mut rows: Vec<Vec<Arc<Galley>>> = Vec::with_capacity(rows_src.len());
    let mut row_heights: Vec<f32> = Vec::with_capacity(rows_src.len());

    for (ri, cells) in rows_src.iter().enumerate() {
        let is_header = ri == 0;
        let mut galleys = Vec::with_capacity(ncols);
        let mut max_h: f32 = 0.0;
        for (ci, cell) in cells.iter().enumerate() {
            let wrap = (col_widths[ci] - pad_x * 2.0).max(20.0);
            let (base_font, base_color, base_size, text) = if is_header {
                let size = if wc { 10.0 } else { 11.5 };
                let font = if wc {
                    theme.font_label(size)
                } else {
                    theme.font_medium(size)
                };
                let color = if wc { p.text_secondary } else { p.text_muted };
                let text = if wc {
                    cell.to_uppercase()
                } else {
                    cell.clone()
                };
                (font, color, size, text)
            } else {
                let size = if wc { 12.2 } else { 12.5 };
                let font = theme.font_regular(size);
                (font, p.text_secondary, size, cell.clone())
            };
            let job = inline_job(
                theme, &text, base_font, base_color, base_size, wrap, is_header,
            );
            let g = ui.painter().layout_job(job);
            max_h = max_h.max(g.size().y);
            galleys.push(g);
        }
        let py = if is_header { header_pad_y } else { pad_y };
        row_heights.push((max_h + py * 2.0).max(if is_header { 30.0 } else { 34.0 }));
        rows.push(galleys);
    }

    let total_h: f32 = row_heights.iter().sum();
    Some(TableLayout {
        col_widths,
        rows,
        row_heights,
        total_h,
        pad_x,
        pad_y,
        header_pad_y,
        width,
        wc,
    })
}

/// Paint a built table into rect (whose width must equal layout.width).
pub fn draw(painter: &egui::Painter, theme: &ThemeDef, layout: &TableLayout, rect: Rect) {
    let p = &theme.palette;
    let wc = layout.wc;

    if wc {
        // Hard ledger table: square outer border, tinted header, hard grid rules.
        let header_h = layout.row_heights.first().copied().unwrap_or(30.0);
        let header_rect = Rect::from_min_size(rect.min, vec2(rect.width(), header_h));
        painter.rect_filled(header_rect, egui::CornerRadius::ZERO, p.bg_surface3);

        let mut y = rect.top();
        for (ri, row) in layout.rows.iter().enumerate() {
            let rh = layout.row_heights[ri];
            let mut x = rect.left();
            for (ci, g) in row.iter().enumerate() {
                let cw = layout.col_widths[ci];
                let gx = x + layout.pad_x;
                let gy = y + (rh - g.size().y) * 0.5;
                painter.galley(pos2(gx, gy), g.clone(), p.text);
                x += cw;
            }
            y += rh;
        }

        // Column dividers.
        let mut x = rect.left();
        for cw in &layout.col_widths[..layout.col_widths.len().saturating_sub(1)] {
            x += *cw;
            painter.line_segment(
                [pos2(x, rect.top() + 2.0), pos2(x, rect.bottom() - 2.0)],
                Stroke::new(1.0, p.border_subtle),
            );
        }
        // Row rules: strong ink under the header, subtle rules between body rows.
        let mut y = rect.top();
        for (ri, rh) in layout.row_heights.iter().enumerate() {
            y += *rh;
            if ri + 1 < layout.row_heights.len() {
                let stroke = if ri == 0 {
                    Stroke::new(2.0, p.border_strong)
                } else {
                    Stroke::new(1.0, p.border_subtle)
                };
                painter.line_segment(
                    [pos2(rect.left() + 2.0, y), pos2(rect.right() - 2.0, y)],
                    stroke,
                );
            }
        }
        // Outer border last, inside the bounds.
        painter.rect_stroke(
            rect,
            egui::CornerRadius::ZERO,
            Stroke::new(theme.border_px(), p.border_strong),
            StrokeKind::Inside,
        );
    } else {
        // DSH: quiet open table, hairline row rules, muted header labels.
        let mut y = rect.top();
        for (ri, row) in layout.rows.iter().enumerate() {
            let rh = layout.row_heights[ri];
            let mut x = rect.left();
            for (ci, g) in row.iter().enumerate() {
                let cw = layout.col_widths[ci];
                let gx = x + layout.pad_x;
                let gy = y + (rh - g.size().y) * 0.5;
                let fallback = if ri == 0 {
                    p.text_muted
                } else {
                    p.text_secondary
                };
                painter.galley(pos2(gx, gy), g.clone(), fallback);
                x += cw;
            }
            y += rh;
            if ri + 1 < layout.rows.len() {
                let stroke = if ri == 0 {
                    Stroke::new(1.0, p.border)
                } else {
                    Stroke::new(1.0, with_alpha(p.border_subtle, 190))
                };
                painter.line_segment([pos2(rect.left(), y), pos2(rect.right(), y)], stroke);
            }
        }
        // Faint outer group outline like the surrounding DSH table block.
        let _ = paint_box;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::Scene;

    #[test]
    fn table_builds_with_text_and_heights() {
        let scene = Scene::load();
        let theme = scene.theme("dsh");
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx);
        crate::theme::apply_theme(&ctx, theme);
        let mut out = String::new();
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1600.0, 1000.0))),
            ..Default::default()
        };
        // Fonts/styles installed above take effect on the next pass.
        let mut warm = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1600.0, 1000.0))),
                ..Default::default()
            },
            |_ui| {},
        );
        warm.textures_delta.clear();
        let mut output = ctx.run_ui(input, |ui| {
            let source = "| Option | Upside | Downside | Fit |\n|---|---|---|---|\n| **egui / eframe 0.38.x** | Lowest risk; good IME/CJK progress through 0.38; MIT/Apache; active releases | Still 0.x; complex chrome/docking assembled from primitives; visual polish takes work | **Recommended primary** |";
            let t = build(ui, &theme, source, 760.0).unwrap();
            out.push_str(&format!("rows={} total_h={:.1} row_heights={:?}\n", t.rows.len(), t.total_h, t.row_heights));
            for (ri, r) in t.rows.iter().enumerate() {
                for (ci, g) in r.iter().enumerate() {
                    out.push_str(&format!("  [{ri}][{ci}] text={:?} size={:?} sections={}\n", g.job.text, g.size(), g.job.sections.len()));
                }
            }
            assert!(t.total_h > 60.0, "total_h too small");
        });
        output.textures_delta.clear();
        println!("{out}");
        assert!(out.contains("Option"));
    }

    #[test]
    fn scene_table_has_five_rows() {
        let scene = Scene::load();
        let blocks = crate::app::split_markdown_blocks(&scene.assistant.markdown);
        let table_block = blocks
            .iter()
            .find(|b| b.kind == crate::app::BlockKind::Table)
            .expect("table block");
        println!("TABLE SOURCE:\n{}", table_block.source);
        let theme = scene.theme("dsh");
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx);
        crate::theme::apply_theme(&ctx, theme);
        let mut warm = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1600.0, 1000.0))),
                ..Default::default()
            },
            |_ui| {},
        );
        warm.textures_delta.clear();
        let mut out = String::new();
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1600.0, 1000.0))),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            let t = build(ui, theme, &table_block.source, 760.0).unwrap();
            out.push_str(&format!(
                "rows={} total_h={:.1} heights={:?}\n",
                t.rows.len(),
                t.total_h,
                t.row_heights
            ));
            for (ri, r) in t.rows.iter().enumerate() {
                out.push_str(&format!(
                    "  row {ri}: {:?} | h={}\n",
                    r[0].job.text, t.row_heights[ri]
                ));
            }
        });
        output.textures_delta.clear();
        println!("{out}");
        assert!(out.contains("rows=5"));
        assert!(out.contains("Slint 1.19"));
    }
}
