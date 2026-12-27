//! Native Harutal desktop application entrypoint.

use harutal_app::app::{HarutalApp, install_system_fonts};
use harutal_app::os_theme::{
    DEFAULT_WINDOW_HEIGHT, DEFAULT_WINDOW_WIDTH, HarutalTheme, MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH,
};

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        viewport: egui::ViewportBuilder::default()
            .with_title("Harutal")
            .with_inner_size([DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT])
            .with_min_inner_size([MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT]),
        ..Default::default()
    };
    eframe::run_native(
        "Harutal",
        options,
        Box::new(|cc| {
            install_system_fonts(&cc.egui_ctx);
            let prefer_dark = cc.egui_ctx.theme() != egui::Theme::Light;
            let theme = HarutalTheme::detect_from_env(prefer_dark);
            theme.apply_to_ctx(&cc.egui_ctx);
            Ok(Box::new(HarutalApp::new(cc)?))
        }),
    )
}
