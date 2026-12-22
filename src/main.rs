#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod gui;
mod logger;
mod nmea_client;
mod ntp_client;
mod sync_engine;
mod tray;
mod win_time;

use crate::config::{SyncConfig, APP_NAME, APP_VERSION};
use crate::gui::TSyncApp;
use crate::logger::AppLogger;
use crate::tray::{make_clock_rgba, TrayColor};
use crate::win_time::{is_admin, relaunch_as_admin, SingleInstanceLock};

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let no_elevate = args.iter().any(|a| a == "--no-elevate");
    let start_minimized_arg = args.iter().any(|a| a == "--minimized");
    let start_show = args.iter().any(|a| a == "--show") || !start_minimized_arg;

    // Auto-elevate to Administrator on startup unless --no-elevate is passed
    if !is_admin() && !no_elevate && relaunch_as_admin() {
        return Ok(());
    }

    // Prevent duplicate instances
    let _lock = match SingleInstanceLock::acquire() {
        Some(l) => l,
        None => return Ok(()),
    };

    let config = SyncConfig::load();
    let logger = AppLogger::new(config.log_max_mb, config.log_backup_count);
    logger.info(&format!(
        "Starting {APP_NAME} v{APP_VERSION} (source={}, mode={:?})",
        config.source_summary(),
        config.sync_mode
    ));

    let icon_rgba = make_clock_rgba(TrayColor::Off, 32);
    let viewport = eframe::egui::ViewportBuilder::default()
        .with_title(format!("{APP_NAME} v{APP_VERSION} - GPS NTP 시간 동기화"))
        .with_inner_size([840.0, 640.0])
        .with_min_inner_size([680.0, 500.0])
        .with_icon(eframe::egui::IconData {
            rgba: icon_rgba,
            width: 32,
            height: 32,
        });

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        APP_NAME,
        options,
        Box::new(move |cc| Ok(Box::new(TSyncApp::new(cc, config, logger, start_show)))),
    )
}
