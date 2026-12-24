use slint::ComponentHandle;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder, TrayIconEvent};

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

    let icon = match Icon::from_rgba(terminal_icon_rgba(), 32, 32) {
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

fn terminal_icon_rgba() -> Vec<u8> {
    let mut pixels = vec![0_u8; 32 * 32 * 4];
    for y in 0..32 {
        for x in 0..32 {
            let index = (y * 32 + x) * 4;
            let inside = (4..28).contains(&x) && (6..26).contains(&y);
            let border = (3..29).contains(&x) && (5..27).contains(&y) && !(4..28).contains(&x)
                || ((5..27).contains(&y) && !(6..26).contains(&y));
            let (r, g, b, a) = if inside {
                (16, 24, 31, 255)
            } else if border {
                (76, 168, 190, 255)
            } else {
                (0, 0, 0, 0)
            };
            pixels[index] = r;
            pixels[index + 1] = g;
            pixels[index + 2] = b;
            pixels[index + 3] = a;
        }
    }
    for (x, y) in [(9, 12), (10, 13), (11, 14), (10, 15), (9, 16)] {
        paint(&mut pixels, x, y, 126, 224, 190);
    }
    for x in 14..22 {
        paint(&mut pixels, x, 17, 126, 224, 190);
    }
    pixels
}

fn paint(pixels: &mut [u8], x: usize, y: usize, r: u8, g: u8, b: u8) {
    let index = (y * 32 + x) * 4;
    if index + 3 < pixels.len() {
        pixels[index] = r;
        pixels[index + 1] = g;
        pixels[index + 2] = b;
        pixels[index + 3] = 255;
    }
}
