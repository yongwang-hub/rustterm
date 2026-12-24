mod config;
mod error;
mod model;
mod session;
mod ssh;
mod terminal;
mod tray;
mod ui;

use simplelog::{Config as LogConfig, LevelFilter, WriteLogger};
use std::fs::File;

slint::include_modules!();

static MAIN_WINDOW: std::sync::OnceLock<slint::Weak<MainWindow>> = std::sync::OnceLock::new();

pub(crate) fn main_window_handle() -> slint::Weak<MainWindow> {
    MAIN_WINDOW.get().cloned().unwrap_or_default()
}

fn main() -> Result<(), slint::PlatformError> {
    initialize_logging();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("rustterm-io")
        .build()
        .map_err(|error| {
            eprintln!("创建异步运行时失败：{error}");
            slint::PlatformError::Other(error.to_string())
        })?;

    let window = MainWindow::new()?;
    let window_handle = window.as_weak();
    let _ = MAIN_WINDOW.set(window_handle.clone());
    let _controller = ui::AppController::new(window, runtime.handle().clone());
    let tray_runtime = tray::install();
    log::info!("托盘可用：{}", tray_runtime.is_some());
    let Some(window) = window_handle.upgrade() else {
        return Ok(());
    };
    window.window().on_close_requested(move || {
        log::info!("收到主窗口关闭请求，托盘可用={}", tray_runtime.is_some());
        if tray_runtime.is_none() {
            let _ = slint::quit_event_loop();
        }
        slint::CloseRequestResponse::HideWindow
    });
    window.show()?;
    slint::run_event_loop_until_quit()?;
    window.hide()?;
    Ok(())
}

fn initialize_logging() {
    let path = std::env::temp_dir().join("rustterm.log");
    if let Ok(file) = File::create(path) {
        let _ = WriteLogger::init(LevelFilter::Info, LogConfig::default(), file);
    }
}
