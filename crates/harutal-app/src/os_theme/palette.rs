//! OS/Qt palette parsing, contrast enforcement, and color helpers.

use super::*;

/// Computes the WCAG 2.1 contrast ratio between two opaque RGB colors (`1.0..=21.0`).
#[must_use]
pub fn contrast_ratio(a: Color32, b: Color32) -> f64 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

#[derive(Debug, Clone, Copy)]
pub(super) struct CoreRoles {
    pub(super) win_bg: Color32,
    pub(super) win_alt: Color32,
    pub(super) view_bg: Color32,
    pub(super) view_alt: Color32,
    pub(super) btn_bg: Color32,
    pub(super) fg: Color32,
    pub(super) fg_muted: Color32,
    pub(super) accent: Color32,
    pub(super) accent_fg: Color32,
    pub(super) link: Color32,
    pub(super) pos: Color32,
    pub(super) warn: Color32,
    pub(super) danger: Color32,
    pub(super) tip_bg: Color32,
    pub(super) tip_fg: Color32,
}

pub(super) fn theme_storage_id() -> egui::Id {
    egui::Id::unique("harutal_os_theme")
}

pub(super) fn xdg_config_home() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME")
        && !dir.is_empty()
    {
        return Some(PathBuf::from(dir));
    }
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config"))
}

pub(super) fn parse_ini(content: &str) -> BTreeMap<String, BTreeMap<String, String>> {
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

pub(super) fn ini_str<'a>(
    ini: &'a BTreeMap<String, BTreeMap<String, String>>,
    section: &str,
    key: &str,
) -> Option<&'a str> {
    ini.get(section)?.get(key).map(String::as_str)
}

pub(super) fn ini_rgb(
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

pub(super) fn parse_hex_argb(token: &str) -> Option<Color32> {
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

pub(super) fn parse_qt_font(raw: &str) -> Option<(String, String, f32)> {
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

pub(super) fn expand_qt_path(raw: &str, config_dir: &Path) -> PathBuf {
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

pub(super) fn srgb_channel(byte: u8) -> f64 {
    let c = f64::from(byte) / 255.0;
    if c <= 0.03928 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

pub(super) fn relative_luminance(color: Color32) -> f64 {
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

pub(super) fn recess_color(base: Color32, is_dark: bool, amount: f32) -> Color32 {
    let target = if is_dark {
        Color32::BLACK
    } else {
        Color32::from_rgb(0xd8, 0xdc, 0xe0)
    };
    mix_color(base, target, amount)
}

pub(super) fn elevate_color(base: Color32, is_dark: bool, amount: f32) -> Color32 {
    let target = if is_dark {
        Color32::WHITE
    } else {
        Color32::from_rgb(0xc8, 0xd2, 0xdc)
    };
    mix_color(base, target, amount)
}

pub(super) fn alpha_tint(color: Color32, alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
}

pub(super) fn ensure_contrast(
    fg: Color32,
    bg: Color32,
    min_ratio: f64,
    is_dark_bg: bool,
) -> Color32 {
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

pub(super) fn ensure_contrast_both(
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
