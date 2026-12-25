use slint::ComponentHandle;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder, TrayIconEvent};

/// 托盘图标边长（像素），与构建脚本生成的位图尺寸一致。
const TRAY_ICON_SIZE: u32 = 32;

/// 构建脚本按 `src/icon.rs` 中的 SVG 渲染出的托盘图标（直通 alpha RGBA）。
static TRAY_ICON_RGBA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/icon-32.rgba"));

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    Show,
    Quit,
}

pub struct TrayRuntime {
    _icon: TrayIcon,
    _menu: Menu,
}

pub fn install() -> Option<TrayRuntime> {
    let menu = Menu::new();
    let show = MenuItem::with_id("rustterm-show", "显示主窗口", true, None);
    let quit = MenuItem::with_id("rustterm-quit", "退出 RustTerm", true, None);
    if let Err(error) = menu.append_items(&[&show, &PredefinedMenuItem::separator(), &quit]) {
        log::warn!("创建托盘菜单失败：{error}");
        return None;
    }

    let icon = match Icon::from_rgba(
        TRAY_ICON_RGBA.to_vec(),
        TRAY_ICON_SIZE,
        TRAY_ICON_SIZE,
    ) {
        Ok(icon) => icon,
        Err(error) => {
            log::warn!("创建托盘图标失败：{error}");
            return None;
        }
    };
    let tray = match TrayIconBuilder::new()
        .with_id("rustterm-tray")
        .with_tooltip("RustTerm")
        .with_icon(icon)
        .with_menu(Box::new(menu.clone()))
        .with_menu_on_left_click(false)
        .build()
    {
        Ok(tray) => tray,
        Err(error) => {
            log::warn!("创建系统托盘失败：{error}");
            return None;
        }
    };

    let (sender, receiver) = std::sync::mpsc::channel::<TrayAction>();
    let event_sender = sender.clone();
    TrayIconEvent::set_event_handler(Some(move |event| {
        if matches!(
            event,
            TrayIconEvent::Click { .. } | TrayIconEvent::DoubleClick { .. }
        ) {
            let _ = event_sender.send(TrayAction::Show);
        }
    }));
    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |event: MenuEvent| {
        let action = match event.id().as_ref() {
            "rustterm-show" => TrayAction::Show,
            "rustterm-quit" => TrayAction::Quit,
            _ => return,
        };
        let _ = sender.send(action);
    })));

    std::thread::Builder::new()
        .name("rustterm-tray-events".into())
        .spawn(move || {
            while let Ok(action) = receiver.recv() {
                let _ = slint::invoke_from_event_loop(move || match action {
                    TrayAction::Show => {
                        if let Some(window) = crate::main_window_handle().upgrade() {
                            window.show().ok();
                            window.window().request_redraw();
                        }
                    }
                    TrayAction::Quit => {
                        let _ = slint::quit_event_loop();
                    }
                });
            }
        })
        .ok();

    log::info!("系统托盘已创建");
    Some(TrayRuntime {
        _icon: tray,
        _menu: menu,
    })
}
