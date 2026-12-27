//! Vector icons, brand marks, OS/bundled font installation, and portal theme watching.

use super::*;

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

pub(super) fn system_font_db() -> &'static fontdb::Database {
    static DB: OnceLock<fontdb::Database> = OnceLock::new();
    DB.get_or_init(|| {
        let mut db = fontdb::Database::new();
        db.load_system_fonts();
        db
    })
}

pub(super) fn resolve_os_font_bytes(family: &str) -> Option<Vec<u8>> {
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
