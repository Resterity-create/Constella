#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod artwork;
mod audio;
mod layout;
mod lyrics;
mod model;
#[cfg(target_os = "linux")]
mod mpris;
#[cfg(not(target_os = "linux"))]
#[path = "player_cross.rs"]
mod mpris;
#[cfg(target_os = "linux")]
mod niri;
mod shader;
mod spotify_api;
#[cfg(target_os = "linux")]
mod wallpaper;

use app::ConstellaApp;
use eframe::egui;

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let demo_flag = args.iter().any(|a| a == "--demo");
    let window_flag = args.iter().any(|a| a == "--window" || a == "--settings");

    #[cfg(target_os = "linux")]
    if !window_flag {
        if let Err(err) = wallpaper::run_wallpaper(demo_flag) {
            eprintln!("constella wallpaper mode failed ({err}), falling back to window mode");
        } else {
            return Ok(());
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = window_flag;

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1180.0, 680.0])
            .with_min_inner_size([520.0, 340.0])
            .with_app_id("xyz.constella.App")
            .with_title("Constella"),
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };

    eframe::run_native(
        "Constella",
        native_options,
        Box::new(move |cc| {
            let mut app = ConstellaApp::new(cc);
            if demo_flag {
                app.enable_demo();
            }
            Ok(Box::new(app))
        }),
    )
}
