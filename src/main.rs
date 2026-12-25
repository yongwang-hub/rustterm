#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod error;
mod icon;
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
static LOG_FILE_PATH: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

pub(crate) fn log_file_path() -> Option<&'static std::path::PathBuf> {
    LOG_FILE_PATH.get()
}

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
    apply_window_icon(&window);
    let window_handle = window.as_weak();
    let _ = MAIN_WINDOW.set(window_handle.clone());
    let controller = ui::AppController::new(window, runtime.handle().clone());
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
    controller
        .borrow()
        .install_native_file_drop(window.window());
    log::info!("进入 Slint 事件循环");
    let event_loop_result = slint::run_event_loop_until_quit();
    log::info!("Slint 事件循环已结束：{event_loop_result:?}");
    event_loop_result?;
    window.hide()?;
    Ok(())
}

/// 把代码里定义的矢量图标交给窗口，显示在标题栏与任务栏。
fn apply_window_icon(window: &MainWindow) {
    match slint::Image::load_from_svg_data(icon::ICON_SVG.as_bytes()) {
        Ok(image) => window.set_window_icon(image),
        Err(error) => log::warn!("加载窗口图标失败：{error}"),
    }
}

fn initialize_logging() {
    let preferred_path = config::ConfigStore::default_directory()
        .ok()
        .map(|directory| directory.join("logs").join("rustterm.log"));
    let fallback_path = std::env::temp_dir().join("rustterm.log");

    for path in preferred_path
        .into_iter()
        .chain(std::iter::once(fallback_path))
    {
        if let Some(parent) = path.parent() {
            if std::fs::create_dir_all(parent).is_err() {
                continue;
            }
        }
        let Ok(file) = File::create(&path) else {
            continue;
        };
        if WriteLogger::init(LevelFilter::Info, LogConfig::default(), file).is_ok() {
            let _ = LOG_FILE_PATH.set(path);
            break;
        }
    }
    if let Some(path) = log_file_path() {
        log::info!("日志文件：{}", path.display());
    }
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_info| {
        let location = panic_info
            .location()
            .map(|location| {
                format!(
                    "{}:{}:{}",
                    location.file(),
                    location.line(),
                    location.column()
                )
            })
            .unwrap_or_else(|| "未知位置".into());
        let message = if let Some(message) = panic_info.payload().downcast_ref::<&str>() {
            *message
        } else if let Some(message) = panic_info.payload().downcast_ref::<String>() {
            message.as_str()
        } else {
            "未知 panic"
        };
        log::error!("程序 panic：{message}（{location}）");
        log::error!(
            "panic 调用栈：{}",
            std::backtrace::Backtrace::force_capture()
        );
        eprintln!("RustTerm panic: {message} at {location}");
        previous_hook(panic_info);
    }));
}
