//! V1 native egui/eframe desktop GUI: workspace/session list, timeline, right inspector,
//! composer/Stop, approvals, Paradox nested tooltips, OS/Qt theming, and schema-generated settings
//! (ADRs 0002/0017).

pub mod app;
pub mod approval_card;
pub mod composer;
pub mod context_meter;
pub mod context_tape;
pub mod inspector;
pub mod mission;
pub mod os_theme;
pub mod paradox_tooltip;
mod portal;
pub mod review;
pub mod session_bridge;
pub mod settings;
pub mod sidebar;
pub mod skills_browser;
pub mod slash_palette;
pub mod suggestion_popover;
pub mod timeline;
pub mod view_model;
pub mod warnings_drawer;
