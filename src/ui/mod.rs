use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use arboard::Clipboard;
use slint::{Color, ComponentHandle, Model, ModelRc, Timer, TimerMode, VecModel};
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::mpsc;

use crate::config::{ConfigStore, SavedProfile, SecretKind, SecretStore};
use crate::model::{
    ConnectionSpec, HostKeyDecision, HostKeyPrompt, SessionId, SessionState, TerminalLine,
    TerminalSize, TerminalSnapshot,
};
use crate::session::messages::{CommandSender, SessionCommand, SessionEvent};
use crate::session::worker::SessionWorker;
use crate::ssh::client::SharedSsh;
use crate::ssh::host_key::HostKeyDecisionRegistry;
use crate::ssh::sftp::{self, RemoteEntry};
use crate::terminal::input::{KeyInput, paste_bytes};
use crate::{
    AboutWindow, MainWindow, RemoteFile, SavedProfileItem, SessionTab, SftpWindow,
    TerminalSegment as UiSegment, TransferWindow,
};

const CURSOR_BLINK_INTERVAL: Duration = Duration::from_millis(530);
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(120);
const PROFILE_DOUBLE_CLICK_INTERVAL: Duration = Duration::from_millis(500);

fn is_profile_double_click(
    previous: Option<(&str, std::time::Instant)>,
    profile_id: &str,
    now: std::time::Instant,
) -> bool {
    previous.is_some_and(|(previous_id, clicked_at)| {
        previous_id == profile_id && now.duration_since(clicked_at) <= PROFILE_DOUBLE_CLICK_INTERVAL
    })
}

#[cfg(test)]
mod profile_click_tests {
    use super::*;

    #[test]
    fn only_two_recent_clicks_on_the_same_profile_connect() {
        let now = std::time::Instant::now();
        let recent = now - Duration::from_millis(120);
        assert!(is_profile_double_click(
            Some(("server-a", recent)),
            "server-a",
            now
        ));
        assert!(!is_profile_double_click(
            Some(("server-b", recent)),
            "server-a",
            now
        ));
        assert!(!is_profile_double_click(None, "server-a", now));
    }

    #[test]
    fn slow_second_click_starts_a_new_click_sequence() {
        let now = std::time::Instant::now();
        let stale = now - PROFILE_DOUBLE_CLICK_INTERVAL - Duration::from_millis(1);
        assert!(!is_profile_double_click(
            Some(("server-a", stale)),
            "server-a",
            now
        ));
    }
}

struct SessionUi {
    command: CommandSender,
    title: String,
    state: SessionState,
    target: String,
    username: String,
    snapshot: Option<TerminalSnapshot>,
    rows_model: Rc<VecModel<crate::TerminalLine>>,
    shared_ssh: SharedSsh,
}

struct PendingHostKey {
    session_id: SessionId,
}

enum TransferUpdate {
    FileStarted {
        index: usize,
        total: usize,
        name: String,
        size: u64,
        target: String,
    },
    Progress {
        transferred: u64,
        speed: u64,
    },
    FileCompleted,
    QueueFinished {
        uploaded: usize,
        failed: Vec<String>,
        cancelled: bool,
    },
}

pub struct AppController {
    app_weak: Option<std::rc::Weak<RefCell<Self>>>,
    window: MainWindow,
    runtime: TokioHandle,
    sessions: HashMap<SessionId, SessionUi>,
    order: Vec<SessionId>,
    active: Option<SessionId>,
    next_id: u64,
    event_sender: mpsc::Sender<SessionEvent>,
    decisions: HostKeyDecisionRegistry,
    pending_host_key: Option<PendingHostKey>,
    host_key_queue: std::collections::VecDeque<HostKeyPrompt>,
    clipboard: Option<Clipboard>,
    cell_width: f32,
    cell_height: f32,
    terminal_pixel_size: (f32, f32),
    resize_timer: Timer,
    pending_size: Option<(f32, f32)>,
    config_store: ConfigStore,
    profiles: Vec<SavedProfile>,
    last_profile_click: Option<(String, std::time::Instant)>,
    sftp_window: Option<SftpWindow>,
    sftp_model: Rc<VecModel<RemoteFile>>,
    sftp_generation: AtomicU64,
    sftp_session: Option<SessionId>,
    transfer_window: Option<TransferWindow>,
    about_window: Option<(
        AboutWindow,
        slint_ui_kit::WindowChrome,
        slint_ui_kit::ModalHandle,
    )>,
    transfer_cancel: Option<Arc<AtomicBool>>,
    transfer_generation: u64,
    transfer_session: Option<SessionId>,
    transfer_file_size: u64,
    transfer_target: String,
    native_drag_paths: Vec<std::path::PathBuf>,
    native_drag_timer: Timer,
}

impl AppController {
    pub fn new(window: MainWindow, runtime: TokioHandle) -> Rc<RefCell<Self>> {
        let (event_sender, events) = mpsc::channel(256);
        let decisions = HostKeyDecisionRegistry::default();
        let clipboard = Clipboard::new().ok();
        let config_store = match ConfigStore::default_path() {
            Ok(store) => store,
            Err(error) => {
                log::error!("初始化配置目录失败：{error}");
                ConfigStore::new(std::env::temp_dir().join("rustterm-sessions.json"))
            }
        };
        let (profiles, config_error) = match config_store.load() {
            Ok(profiles) => (profiles, None),
            Err(error) => (Vec::new(), Some(error.to_string())),
        };
        let controller = Rc::new(RefCell::new(Self {
            app_weak: None,
            window,
            runtime,
            sessions: HashMap::new(),
            order: Vec::new(),
            active: None,
            next_id: 1,
            event_sender,
            decisions,
            pending_host_key: None,
            host_key_queue: std::collections::VecDeque::new(),
            clipboard,
            cell_width: 7.8,
            cell_height: 19.0,
            terminal_pixel_size: (800.0, 480.0),
            resize_timer: Timer::default(),
            pending_size: None,
            config_store,
            profiles,
            last_profile_click: None,
            sftp_window: None,
            sftp_model: Rc::new(VecModel::from(Vec::<RemoteFile>::new())),
            sftp_generation: AtomicU64::new(0),
            sftp_session: None,
            transfer_window: None,
            about_window: None,
            transfer_cancel: None,
            transfer_generation: 0,
            transfer_session: None,
            transfer_file_size: 0,
            transfer_target: String::new(),
            native_drag_paths: Vec::new(),
            native_drag_timer: Timer::default(),
        }));

        controller.borrow_mut().app_weak = Some(Rc::downgrade(&controller));
        controller
            .borrow()
            .install_callbacks(Rc::downgrade(&controller));
        controller
            .borrow()
            .start_event_pump(events, Rc::downgrade(&controller));
        controller
            .borrow()
            .start_cursor_blink(Rc::downgrade(&controller));
        controller.borrow_mut().refresh_profiles();
        if let Some(error) = config_error {
            controller.borrow().window.set_notice_text(error.into());
        }
        controller
    }

    fn install_callbacks(&self, weak: std::rc::Weak<RefCell<Self>>) {
        let window = &self.window;

        let weak_new = weak.clone();
        window.on_new_session_requested(move || {
            if let Some(app) = weak_new.upgrade() {
                app.borrow_mut().open_connection_dialog();
            }
        });

        let weak_reconnect = weak.clone();
        window.on_reconnect_requested(move |id| {
            if let Some(app) = weak_reconnect.upgrade() {
                let app = app.borrow();
                let session_id = SessionId(id.max(0) as u64);
                if let Some(session) = app.sessions.get(&session_id) {
                    let _ = session.command.try_send(SessionCommand::Reconnect);
                }
            }
        });
        let weak_cancel_reconnect = weak.clone();
        window.on_cancel_reconnect_requested(move |id| {
            if let Some(app) = weak_cancel_reconnect.upgrade() {
                let app = app.borrow();
                let session_id = SessionId(id.max(0) as u64);
                if let Some(session) = app.sessions.get(&session_id) {
                    let _ = session.command.try_send(SessionCommand::CancelReconnect);
                }
            }
        });
        window.on_can_accept_files(|data| data.has_file_paths());
        let weak_files = weak.clone();
        window.on_files_dropped(move |data| {
            let paths = match data.file_paths() {
                Ok(paths) => paths.map(std::path::PathBuf::from).collect::<Vec<_>>(),
                Err(error) => {
                    log::warn!("读取拖入文件路径失败：{error}");
                    if let Some(app) = weak_files.upgrade() {
                        app.borrow()
                            .window
                            .set_notice_text(format!("读取拖入文件路径失败：{error}").into());
                    }
                    return;
                }
            };
            if let Some(app) = weak_files.upgrade() {
                app.borrow_mut().upload_dropped_files(paths);
            }
        });
        let weak_sftp = weak.clone();
        window.on_sftp_requested(move || {
            if let Some(app) = weak_sftp.upgrade() {
                app.borrow_mut().open_sftp();
            }
        });
        let weak_load = weak.clone();
        window.on_load_profile(move |id| {
            if let Some(app) = weak_load.upgrade() {
                let mut app = app.borrow_mut();
                if let Some(index) = app.profile_index(&id) {
                    app.window.set_selected_profile_id(id);
                    app.load_profile(index);
                    app.window.set_connect_dialog_visible(true);
                    app.window.set_form_error("".into());
                }
            }
        });
        let weak_connect_profile = weak.clone();
        window.on_connect_profile(move |id| {
            if let Some(app) = weak_connect_profile.upgrade() {
                app.borrow_mut().handle_profile_click(&id);
            }
        });
        let weak_delete = weak.clone();
        window.on_delete_profile(move |id| {
            if let Some(app) = weak_delete.upgrade() {
                app.borrow_mut().delete_profile(&id);
            }
        });

        let weak_submit = weak.clone();
        window.on_submit_connection(move || {
            if let Some(app) = weak_submit.upgrade() {
                app.borrow_mut().submit_connection();
            }
        });

        let weak_cancel = weak.clone();
        window.on_cancel_connection(move || {
            if let Some(app) = weak_cancel.upgrade() {
                app.borrow().window.set_connect_dialog_visible(false);
                app.borrow().window.set_form_error("".into());
            }
        });

        let weak_about = weak.clone();
        window.on_about_requested(move || {
            if let Some(app) = weak_about.upgrade() {
                app.borrow_mut().show_about_window();
            }
        });

        let weak_logs = weak.clone();
        window.on_open_log_directory(move || {
            let Some(app) = weak_logs.upgrade() else {
                return;
            };
            let Some(log_path) = crate::log_file_path() else {
                app.borrow()
                    .window
                    .set_notice_text("日志文件当前不可用".into());
                return;
            };
            let directory = log_path.parent().unwrap_or(log_path);
            match std::process::Command::new("explorer.exe")
                .arg(directory)
                .spawn()
            {
                Ok(_) => log::info!("已打开日志目录：{}", directory.display()),
                Err(error) => {
                    log::error!("打开日志目录失败：{error}");
                    app.borrow_mut()
                        .window
                        .set_notice_text(format!("无法打开日志目录：{error}").into());
                }
            }
        });

        let weak_select = weak.clone();
        window.on_select_session_requested(move |id| {
            if let Some(app) = weak_select.upgrade() {
                app.borrow_mut().select_session(SessionId(id.max(0) as u64));
            }
        });

        let weak_close = weak.clone();
        window.on_close_session_requested(move |id| {
            if let Some(app) = weak_close.upgrade() {
                app.borrow_mut().close_session(SessionId(id.max(0) as u64));
            }
        });

        let weak_key = weak.clone();
        window.on_terminal_key(move |text, control, alt, shift| {
            if let Some(app) = weak_key.upgrade() {
                let app = app.borrow();
                let Some(session_id) = app.active else { return };
                let Some(session) = app.sessions.get(&session_id) else {
                    return;
                };

                if shift && !control {
                    let page = session
                        .snapshot
                        .as_ref()
                        .map(|snapshot| snapshot.rows.saturating_sub(1) as i32)
                        .unwrap_or(23);
                    if text.as_str()
                        == char::from(slint::private_unstable_api::re_exports::Key::PageUp)
                            .to_string()
                            .as_str()
                    {
                        let _ = session.command.try_send(SessionCommand::Scroll(page));
                        return;
                    }
                    if text.as_str()
                        == char::from(slint::private_unstable_api::re_exports::Key::PageDown)
                            .to_string()
                            .as_str()
                    {
                        let _ = session.command.try_send(SessionCommand::Scroll(-page));
                        return;
                    }
                }

                let application_cursor = session
                    .snapshot
                    .as_ref()
                    .map(|snapshot| snapshot.application_cursor)
                    .unwrap_or(false);
                let mut modifiers =
                    slint::private_unstable_api::re_exports::KeyboardModifiers::default();
                modifiers.control = control;
                modifiers.alt = alt;
                modifiers.shift = shift;
                let input = KeyInput {
                    text: text.to_string(),
                    modifiers,
                };
                if let Some(bytes) = input.encode(application_cursor, false) {
                    let _ = session.command.try_send(SessionCommand::Input(bytes));
                }
            }
        });

        let weak_scroll = weak.clone();
        window.on_terminal_scroll(move |delta| {
            if let Some(app) = weak_scroll.upgrade() {
                let app = app.borrow();
                let Some(session_id) = app.active else { return };
                let Some(session) = app.sessions.get(&session_id) else {
                    return;
                };
                let lines = if delta > 0.0 {
                    3
                } else if delta < 0.0 {
                    -3
                } else {
                    0
                };
                if lines != 0 {
                    let _ = session.command.try_send(SessionCommand::Scroll(lines));
                }
            }
        });

        let weak_paste = weak.clone();
        window.on_paste_requested(move || {
            if let Some(app) = weak_paste.upgrade() {
                let mut app = app.borrow_mut();
                let text = app
                    .clipboard
                    .as_mut()
                    .and_then(|clipboard| clipboard.get_text().ok());
                if let Some(text) = text {
                    if let Some(session_id) = app.active {
                        if let Some(session) = app.sessions.get(&session_id) {
                            let bracketed = session
                                .snapshot
                                .as_ref()
                                .map(|snapshot| snapshot.bracketed_paste)
                                .unwrap_or(false);
                            let _ = session
                                .command
                                .try_send(SessionCommand::Input(paste_bytes(&text, bracketed)));
                        }
                    }
                }
            }
        });

        let weak_host_key = weak.clone();
        window.on_host_key_decision(move |decision| {
            if let Some(app) = weak_host_key.upgrade() {
                let mut app = app.borrow_mut();
                let Some(pending) = app.pending_host_key.take() else {
                    return;
                };
                let decision = match decision {
                    0 => HostKeyDecision::AcceptOnce,
                    1 => HostKeyDecision::TrustAlways,
                    _ => HostKeyDecision::Reject,
                };
                app.decisions.complete(pending.session_id, decision);
                app.present_next_host_key();
            }
        });

        let weak_notice = weak.clone();
        window.on_dismiss_notice(move || {
            if let Some(app) = weak_notice.upgrade() {
                app.borrow().window.set_notice_text("".into());
            }
        });

        let weak_size = weak;
        window.on_terminal_size_changed(move |width, height| {
            if let Some(app) = weak_size.upgrade() {
                app.borrow_mut().schedule_resize(width, height);
            }
        });
    }

    fn start_event_pump(
        &self,
        mut events: mpsc::Receiver<SessionEvent>,
        weak: std::rc::Weak<RefCell<Self>>,
    ) {
        let _ = slint::spawn_local(async move {
            while let Some(first) = events.recv().await {
                let mut batch = vec![first];
                while let Ok(event) = events.try_recv() {
                    batch.push(event);
                }
                let Some(app) = weak.upgrade() else { break };
                app.borrow_mut().drain_events(batch);
            }
        });
    }

    fn start_cursor_blink(&self, weak: std::rc::Weak<RefCell<Self>>) {
        let timer = Timer::default();
        timer.start(TimerMode::Repeated, CURSOR_BLINK_INTERVAL, move || {
            let Some(app) = weak.upgrade() else { return };
            let app = app.borrow();
            let visible = app.active.is_some_and(|id| {
                app.sessions.get(&id).is_some_and(|session| {
                    session.snapshot.as_ref().is_some_and(|snapshot| {
                        snapshot.cursor_visible
                            && !app.window.get_connect_dialog_visible()
                            && !app.window.get_host_key_dialog_visible()
                    })
                })
            });
            if visible {
                app.window
                    .set_cursor_blink_on(!app.window.get_cursor_blink_on());
            } else if app.window.get_cursor_blink_on() {
                app.window.set_cursor_blink_on(false);
            }
        });
        std::mem::forget(timer);
    }

    fn open_connection_dialog(&mut self) {
        self.window.set_selected_profile_id("".into());
        self.window.set_form_profile_name("".into());
        self.window.set_form_host("127.0.0.1".into());
        self.window.set_form_port("22".into());
        self.window.set_form_username("root".into());
        self.window.set_form_password("".into());
        self.window.set_form_save_profile(true);
        self.window.set_form_remember_secret(false);
        self.window.set_form_auto_reconnect(true);
        self.window.set_connect_dialog_visible(true);
        self.window.set_form_error("".into());
    }

    fn profile_index(&self, profile_id: &str) -> Option<usize> {
        self.profiles
            .iter()
            .position(|profile| profile.id == profile_id)
    }

    fn handle_profile_click(&mut self, profile_id: &str) {
        let now = std::time::Instant::now();
        let previous = self
            .last_profile_click
            .as_ref()
            .map(|(id, clicked_at)| (id.as_str(), *clicked_at));
        let is_double_click = is_profile_double_click(previous, profile_id, now);
        if is_double_click {
            self.last_profile_click = None;
            self.connect_profile(profile_id);
        } else {
            self.last_profile_click = Some((profile_id.to_owned(), now));
        }
    }

    fn connect_profile(&mut self, profile_id: &str) {
        let Some(index) = self.profile_index(profile_id) else {
            return;
        };
        let profile = self.profiles[index].clone();
        self.window
            .set_selected_profile_id(profile.id.clone().into());
        self.load_profile(index);

        if self.window.get_form_password().is_empty() {
            self.window.set_connect_dialog_visible(true);
            self.window
                .set_form_error("该连接未保存密码，请输入密码后连接；也可以勾选保存密码。".into());
            return;
        }

        log::info!("通过左侧已保存配置发起连接：{}", profile.id);
        self.submit_connection();
    }

    fn submit_connection(&mut self) {
        let host = self.window.get_form_host().trim().to_string();
        let port_text = self.window.get_form_port().trim().to_string();
        let username = self.window.get_form_username().trim().to_string();
        let port = match port_text.parse::<u16>() {
            Ok(port) if port > 0 => port,
            _ => {
                self.window
                    .set_form_error("端口必须是 1–65535 的整数".into());
                return;
            }
        };
        if host.is_empty() || username.is_empty() {
            self.window.set_form_error("主机和用户名不能为空".into());
            return;
        }

        let selected_id = self.window.get_selected_profile_id().to_string();
        let existing_id = self
            .profiles
            .iter()
            .find(|profile| profile.id == selected_id)
            .map(|profile| profile.id.clone());
        let save_profile = self.window.get_form_save_profile();
        let profile_id = if save_profile {
            Some(existing_id.clone().unwrap_or_else(SavedProfile::new_id))
        } else {
            None
        };
        let password = self.window.get_form_password().to_string();
        let remember_secret = save_profile && self.window.get_form_remember_secret();
        let auto_reconnect = self.window.get_form_auto_reconnect();

        if let Some(id) = &profile_id {
            let profile = SavedProfile {
                id: id.clone(),
                name: self.window.get_form_profile_name().to_string(),
                host: host.clone(),
                port,
                username: username.clone(),
                remember_secret,
                auto_reconnect,
            };
            if let Err(error) = self.upsert_profile(profile) {
                self.window.set_form_error(error.to_string().into());
                return;
            }
            let secret_result = if remember_secret {
                SecretStore::set(id, SecretKind::Password, &password)
            } else {
                SecretStore::delete(id, SecretKind::Password)
            };
            if let Err(error) = secret_result {
                self.window.set_form_error(error.to_string().into());
                return;
            }
        }

        let spec = ConnectionSpec {
            host: host.clone(),
            port,
            username: username.clone(),
            password: Some(password),
            remember_secret,
            auto_reconnect,
        };

        let id = SessionId(self.next_id);
        self.next_id += 1;
        let size = self.current_terminal_size();
        let shared_ssh = SharedSsh::default();
        let worker = SessionWorker::new(
            id,
            spec.clone(),
            size,
            self.event_sender.clone(),
            self.decisions.clone(),
            shared_ssh.clone(),
        );
        let command = worker.command_sender();
        worker.spawn(&self.runtime);

        let rows_model = Rc::new(VecModel::from(Vec::<crate::TerminalLine>::new()));
        self.sessions.insert(
            id,
            SessionUi {
                command,
                title: format!("{username}@{host}"),
                state: SessionState::Connecting,
                target: format!("{username}@{host}:{port}"),
                username: username.clone(),
                snapshot: None,
                rows_model,
                shared_ssh,
            },
        );
        self.order.push(id);
        if let Some(previous) = self.active.and_then(|old| self.sessions.get(&old)) {
            let _ = previous.command.try_send(SessionCommand::SetActive(false));
        }
        self.active = Some(id);
        self.window.set_connect_dialog_visible(false);
        self.window.set_form_error("".into());
        self.refresh_tabs();
        self.show_active_session();
    }

    fn refresh_profiles(&mut self) {
        let items = self
            .profiles
            .iter()
            .map(|profile| SavedProfileItem {
                id: profile.id.clone().into(),
                title: profile.title().into(),
                target: profile.target().into(),
            })
            .collect::<Vec<_>>();
        self.window
            .set_profile_model(ModelRc::new(VecModel::from(items)));
        let selected = self.window.get_selected_profile_id().to_string();
        if !self.profiles.iter().any(|profile| profile.id == selected) {
            self.window.set_selected_profile_id("".into());
        }
    }

    fn upsert_profile(&mut self, profile: SavedProfile) -> crate::error::AppResult<()> {
        let profile_id = profile.id.clone();
        match self.profiles.iter_mut().find(|item| item.id == profile.id) {
            Some(existing) => *existing = profile,
            None => self.profiles.push(profile),
        }
        self.config_store.save(&self.profiles)?;
        self.refresh_profiles();
        self.window.set_selected_profile_id(profile_id.into());
        Ok(())
    }

    fn load_profile(&mut self, index: usize) {
        let Some(profile) = self.profiles.get(index).cloned() else {
            return;
        };
        self.window
            .set_form_profile_name(profile.name.clone().into());
        self.window.set_form_host(profile.host.into());
        self.window.set_form_port(profile.port.to_string().into());
        self.window.set_form_username(profile.username.into());
        self.window.set_form_save_profile(true);
        self.window
            .set_form_remember_secret(profile.remember_secret);
        self.window.set_form_auto_reconnect(profile.auto_reconnect);
        self.window.set_form_password("".into());
        if profile.remember_secret {
            match SecretStore::get(&profile.id, SecretKind::Password) {
                Ok(Some(secret)) => self.window.set_form_password(secret.into()),
                Ok(None) => {}
                Err(error) => self.window.set_notice_text(error.to_string().into()),
            }
        }
    }

    fn delete_profile(&mut self, profile_id: &str) {
        let Some(index) = self
            .profiles
            .iter()
            .position(|profile| profile.id == profile_id)
        else {
            return;
        };
        let profile = self.profiles[index].clone();
        self.profiles.retain(|item| item.id != profile.id);
        if let Err(error) = self.config_store.save(&self.profiles) {
            self.window.set_form_error(error.to_string().into());
            return;
        }
        SecretStore::delete_profile_secrets(&profile.id);
        if self.window.get_selected_profile_id() == profile.id {
            self.window.set_selected_profile_id("".into());
        }
        self.window.set_form_profile_name("".into());
        self.refresh_profiles();
    }

    fn active_ssh(&self) -> Option<(SessionId, SharedSsh)> {
        let id = self.active?;
        Some((id, self.sessions.get(&id)?.shared_ssh.clone()))
    }

    fn require_active_session(&self) -> Option<SessionId> {
        let id = self.active?;
        if !self.sessions.contains_key(&id) {
            return None;
        }
        Some(id)
    }

    fn open_sftp(&mut self) {
        let Some(session_id) = self.require_active_session() else {
            self.window
                .set_notice_text("请先新建并连接一个 SSH 会话".into());
            return;
        };
        if self
            .sessions
            .get(&session_id)
            .is_some_and(|session| session.state != SessionState::Connected)
        {
            self.window
                .set_notice_text("SSH 尚未连接，SFTP 将在连接恢复后可用".into());
        }
        if let Some(window) = &self.sftp_window {
            window.show().ok();
            window.window().request_redraw();
            return;
        }
        let Some(window) = SftpWindow::new().ok() else {
            return;
        };
        window.set_files(ModelRc::from(self.sftp_model.clone()));
        let Some(weak) = self.app_weak.clone() else {
            return;
        };
        self.sftp_window = Some(window.clone_strong());
        self.sftp_session = Some(session_id);
        self.install_sftp_callbacks(&window, weak);
        window.show().ok();
        self.refresh_sftp();
    }

    fn install_sftp_callbacks(&self, window: &SftpWindow, weak: std::rc::Weak<RefCell<Self>>) {
        let close_weak = weak.clone();
        let close = window.clone_strong();
        window.on_close_requested(move || {
            close.hide().ok();
            if let Some(app) = close_weak.upgrade() {
                let mut app = app.borrow_mut();
                app.sftp_window = None;
                app.sftp_session = None;
                app.sftp_generation.fetch_add(1, Ordering::SeqCst);
            }
        });
        let refresh = weak.clone();
        window.on_refresh_requested(move || {
            if let Some(app) = refresh.upgrade() {
                app.borrow_mut().refresh_sftp();
            }
        });
        let navigate = weak.clone();
        window.on_navigate_requested(move |path| {
            if let Some(app) = navigate.upgrade() {
                let mut app = app.borrow_mut();
                let path = if path == ".." {
                    let current = app
                        .sftp_window
                        .as_ref()
                        .map(|w| w.get_remote_path().to_string());
                    current
                        .as_deref()
                        .and_then(sftp::parent_remote)
                        .unwrap_or_else(|| ".".into())
                } else {
                    path.to_string()
                };
                if let Some(window) = &app.sftp_window {
                    window.set_remote_path(path.clone().into());
                }
                app.load_sftp_dir(path);
            }
        });
        let open = weak.clone();
        window.on_open_requested(move |path, is_dir| {
            if !is_dir {
                return;
            }
            if let Some(app) = open.upgrade() {
                let mut app = app.borrow_mut();
                if let Some(window) = &app.sftp_window {
                    window.set_remote_path(path.clone());
                }
                app.load_sftp_dir(path.to_string());
            }
        });
        let download = weak.clone();
        window.on_download_requested(move |path| {
            if let Some(app) = download.upgrade() {
                app.borrow_mut().choose_download(path.to_string());
            }
        });
        let upload = weak;
        window.on_upload_requested(move || {
            if let Some(app) = upload.upgrade() {
                app.borrow_mut().choose_upload();
            }
        });
    }

    fn refresh_sftp(&mut self) {
        let path = self
            .sftp_window
            .as_ref()
            .map(|window| window.get_remote_path().to_string())
            .unwrap_or_else(|| ".".into());
        self.load_sftp_dir(path);
    }

    fn load_sftp_dir(&mut self, path: String) {
        let Some((session_id, ssh)) = self.active_ssh() else {
            return;
        };
        if self.sftp_session != Some(session_id) {
            self.sftp_session = Some(session_id);
        }
        let generation = self.sftp_generation.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(window) = &self.sftp_window {
            window.set_busy(true);
            window.set_status_text("正在读取目录…".into());
        }
        let (result_sender, result_receiver) = tokio::sync::oneshot::channel();
        self.runtime.spawn(async move {
            let result = match ssh.get().await {
                Some(handle) => sftp::list_dir(&handle, &path).await,
                None => Err(crate::error::AppError::Sftp("SSH 尚未连接".into())),
            };
            let _ = result_sender.send(result);
        });
        let weak = self.app_weak.clone();
        let _ = slint::spawn_local(async move {
            let Ok(result) = result_receiver.await else {
                return;
            };
            let Some(app) = weak.and_then(|weak| weak.upgrade()) else {
                return;
            };
            let app = app.borrow_mut();
            if app.sftp_generation.load(Ordering::SeqCst) != generation {
                return;
            }
            let Some(window) = &app.sftp_window else {
                return;
            };
            window.set_busy(false);
            match result {
                Ok(listing) => {
                    let files = listing
                        .entries
                        .iter()
                        .map(remote_file_item)
                        .collect::<Vec<_>>();
                    let count = files.len();
                    app.sftp_model.set_vec(files);
                    window.set_remote_path(listing.path.clone().into());
                    window.set_selected_path("".into());
                    window.set_selected_directory(false);
                    window.set_status_text(format!("{count} 项").into());
                }
                Err(error) => window.set_status_text(error.to_string().into()),
            }
        });
    }

    pub fn install_native_file_drop(&self, chrome: &slint_ui_kit::WindowChrome) {
        use slint::winit_030::{EventResult, winit::event::WindowEvent};

        let weak = self.app_weak.clone().unwrap_or_default();
        chrome.on_event(move |_, event| match event {
            WindowEvent::HoveredFile(path) => {
                log::info!("拖放文件进入窗口：{}", path.display());
                EventResult::PreventDefault
            }
            WindowEvent::HoveredFileCancelled => {
                log::info!("拖放离开窗口");
                EventResult::PreventDefault
            }
            WindowEvent::DroppedFile(path) => {
                log::info!("收到拖放文件：{}", path.display());
                if let Some(app) = weak.upgrade() {
                    let mut app = app.borrow_mut();
                    app.native_drag_paths.push(path.clone());
                    app.schedule_native_drop_flush();
                }
                EventResult::PreventDefault
            }
            _ => EventResult::Propagate,
        });
        log::info!("已安装 Windows 原生文件拖放事件处理");
    }

    fn schedule_native_drop_flush(&mut self) {
        let weak = self.app_weak.clone().unwrap_or_default();
        self.native_drag_timer.start(
            TimerMode::SingleShot,
            Duration::from_millis(100),
            move || {
                let Some(app) = weak.upgrade() else {
                    return;
                };
                let paths = std::mem::take(&mut app.borrow_mut().native_drag_paths);
                if !paths.is_empty() {
                    app.borrow_mut().upload_dropped_files(paths);
                }
            },
        );
    }

    fn upload_dropped_files(&mut self, local_paths: Vec<std::path::PathBuf>) {
        log::info!("开始处理拖放队列，文件数={}", local_paths.len());
        if local_paths.is_empty() {
            return;
        }
        if self.transfer_cancel.is_some() {
            self.window
                .set_notice_text("当前已有文件传输，请等待完成或取消后再拖入".into());
            return;
        }
        let Some((session_id, ssh)) = self.active_ssh() else {
            self.window
                .set_notice_text("请先连接服务器，再拖入文件".into());
            return;
        };
        if !self
            .sessions
            .get(&session_id)
            .is_some_and(|session| session.state == SessionState::Connected)
        {
            self.window
                .set_notice_text("SSH 尚未连接，无法上传文件".into());
            return;
        }

        let login_user = self
            .sessions
            .get(&session_id)
            .map(|session| session.username.clone())
            .unwrap_or_default();
        let total = local_paths.len();
        log::info!("拖放队列属于会话 {session_id:?}，准备显示传输窗口");
        let window = match &self.transfer_window {
            Some(window) => window.clone_strong(),
            None => {
                let Some(window) = TransferWindow::new().ok() else {
                    log::error!("创建 TransferWindow 失败");
                    self.window.set_notice_text("无法创建文件传输窗口".into());
                    return;
                };
                log::info!("TransferWindow 已创建");
                let weak_cancel = self.app_weak.clone().unwrap_or_default();
                window.on_cancel_requested(move || {
                    if let Some(app) = weak_cancel.upgrade() {
                        app.borrow_mut().cancel_transfer();
                    }
                });
                let weak_close = self.app_weak.clone().unwrap_or_default();
                window.on_close_requested(move || {
                    if let Some(app) = weak_close.upgrade() {
                        app.borrow_mut().close_transfer_window();
                    }
                });
                let weak_native_close = self.app_weak.clone().unwrap_or_default();
                window.window().on_close_requested(move || {
                    let Some(app) = weak_native_close.upgrade() else {
                        return slint::CloseRequestResponse::HideWindow;
                    };
                    let cancelling = app.borrow().transfer_cancel.is_some();
                    if cancelling {
                        app.borrow_mut().cancel_transfer();
                        return slint::CloseRequestResponse::KeepWindowShown;
                    }
                    app.borrow_mut().close_transfer_window();
                    slint::CloseRequestResponse::HideWindow
                });
                self.transfer_window = Some(window.clone_strong());
                window
            }
        };

        let generation = self.transfer_generation.wrapping_add(1);
        self.transfer_generation = generation;
        self.transfer_session = Some(session_id);
        let cancel = Arc::new(AtomicBool::new(false));
        self.transfer_cancel = Some(cancel.clone());
        window.set_file_name("".into());
        window.set_file_size("0 B".into());
        window.set_transferred_size("0 B".into());
        window.set_speed_text("0 B/s".into());
        window.set_progress(0.0);
        window.set_finished(false);
        self.transfer_target = "服务器主目录".into();
        window.set_error_text("".into());
        window.set_status_text("正在准备传输…".into());
        window.set_queue_text(format!("共 {total} 个文件 · 同名文件不会覆盖").into());
        if let Err(error) = window.show() {
            log::error!("显示 TransferWindow 失败：{error}");
        } else {
            log::info!("TransferWindow 已显示");
        }
        window.window().request_redraw();
        self.window
            .set_transfer_text(format!("准备上传 {total} 个文件…").into());

        let weak = self.app_weak.clone().unwrap_or_default();
        let runtime = self.runtime.clone();
        let (update_sender, mut update_receiver) = mpsc::unbounded_channel();
        let _ = slint::spawn_local(async move {
            let mut uploaded = 0_usize;
            let mut failed = Vec::<String>::new();
            let mut cancelled = false;

            // 查询终端目录依赖 tokio 定时器，必须在 tokio 运行时中执行，不能在 Slint UI 线程直接 await。
            let (directory_sender, directory_receiver) = tokio::sync::oneshot::channel();
            let directory_ssh = ssh.clone();
            runtime.spawn(async move {
                let directory = match directory_ssh.get().await {
                    Some(handle) => sftp::shell_working_directory(&handle)
                        .await
                        .unwrap_or_else(|| ".".into()),
                    None => ".".into(),
                };
                let _ = directory_sender.send(directory);
            });
            let remote_directory = directory_receiver.await.unwrap_or_else(|_| ".".into());
            let target = if remote_directory == "." {
                "服务器主目录".to_owned()
            } else {
                remote_directory.clone()
            };
            log::info!("拖放上传目标目录：{target}");

            for (index, local_path) in local_paths.into_iter().enumerate() {
                if cancel.load(Ordering::Relaxed) {
                    cancelled = true;
                    break;
                }
                let file_name = local_path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| local_path.display().to_string());
                let metadata_path = local_path.clone();
                let file_size = runtime
                    .spawn(async move { tokio::fs::metadata(metadata_path).await })
                    .await
                    .ok()
                    .and_then(|result| result.ok())
                    .map(|metadata| metadata.len())
                    .unwrap_or(0);
                let _ = update_sender.send(TransferUpdate::FileStarted {
                    index: index + 1,
                    total,
                    name: file_name.clone(),
                    size: file_size,
                    target: target.clone(),
                });

                let Some(handle) = ssh.get().await else {
                    failed.push(format!("{file_name}：SSH 尚未连接"));
                    continue;
                };
                let remote_path =
                    match sftp::default_upload_remote_path(&remote_directory, &local_path) {
                        Ok(path) => path,
                        Err(error) => {
                            failed.push(format!("{file_name}：{error}"));
                            continue;
                        }
                    };
                let task_cancel = cancel.clone();
                let progress_sender = update_sender.clone();
                let task_path = local_path.clone();
                let task_user = login_user.clone();
                let result = runtime
                    .spawn(async move {
                        let mut last_time = std::time::Instant::now();
                        let mut last_bytes = 0_u64;
                        sftp::upload_cancellable(
                            &handle,
                            &task_path,
                            &remote_path,
                            &task_user,
                            &task_cancel,
                            move |transferred| {
                                let now = std::time::Instant::now();
                                let elapsed = now.duration_since(last_time).as_secs_f64();
                                if elapsed >= 0.1 {
                                    let speed =
                                        ((transferred - last_bytes) as f64 / elapsed) as u64;
                                    last_time = now;
                                    last_bytes = transferred;
                                    let _ = progress_sender
                                        .send(TransferUpdate::Progress { transferred, speed });
                                }
                            },
                        )
                        .await
                    })
                    .await;

                match result {
                    Ok(Ok(_)) => {
                        uploaded += 1;
                        let _ = update_sender.send(TransferUpdate::FileCompleted);
                    }
                    Ok(Err(error)) if matches!(error, crate::error::AppError::Cancelled) => {
                        cancelled = true;
                        break;
                    }
                    Ok(Err(error)) => failed.push(format!("{file_name}：{error}")),
                    Err(error) => failed.push(format!("{file_name}：上传任务失败：{error}")),
                }
            }

            let _ = update_sender.send(TransferUpdate::QueueFinished {
                uploaded,
                failed,
                cancelled,
            });
        });

        let weak_updates = weak;
        let _ = slint::spawn_local(async move {
            while let Some(update) = update_receiver.recv().await {
                let Some(app) = weak_updates.upgrade() else {
                    break;
                };
                let mut app = app.borrow_mut();
                app.handle_transfer_update(generation, update);
            }
        });
    }

    fn handle_transfer_update(&mut self, generation: u64, update: TransferUpdate) {
        if self.transfer_generation != generation {
            return;
        }
        let Some(window) = self
            .transfer_window
            .as_ref()
            .map(|window| window.clone_strong())
        else {
            return;
        };
        match update {
            TransferUpdate::FileStarted {
                index,
                total,
                name,
                size,
                target,
            } => {
                self.transfer_file_size = size;
                self.transfer_target = target.clone();
                window.set_file_name(name.clone().into());
                window.set_file_size(format_bytes(size).into());
                window.set_transferred_size("0 B".into());
                window.set_speed_text("0 B/s".into());
                window.set_progress(0.0);
                window.set_finished(false);
                window.set_status_text(format!("正在上传 {name}").into());
                window.set_queue_text(
                    format!("第 {index} 个，共 {total} 个 · 目标：{target}").into(),
                );
                if self.active == self.transfer_session {
                    self.window
                        .set_transfer_text(format!("上传 {index}/{total}：{name}").into());
                }
            }
            TransferUpdate::Progress { transferred, speed } => {
                window.set_transferred_size(format_bytes(transferred).into());
                window.set_speed_text(format!("{}/s", format_bytes(speed)).into());
                if self.transfer_file_size > 0 {
                    window.set_progress(
                        (transferred as f32 / self.transfer_file_size as f32).clamp(0.0, 1.0),
                    );
                }
            }
            TransferUpdate::FileCompleted => {
                window.set_transferred_size(format_bytes(self.transfer_file_size).into());
                window.set_progress(1.0);
                window.set_speed_text("完成".into());
                window.set_status_text("当前文件上传完成".into());
            }
            TransferUpdate::QueueFinished {
                uploaded,
                failed,
                cancelled,
            } => {
                self.transfer_cancel = None;
                window.set_finished(true);
                let summary = if cancelled {
                    format!("已取消；完成 {uploaded} 个，失败 {} 个", failed.len())
                } else if failed.is_empty() {
                    format!("全部完成：已上传 {uploaded} 个文件")
                } else {
                    format!("成功 {uploaded} 个，失败 {} 个", failed.len())
                };
                window.set_status_text(summary.clone().into());
                window.set_error_text(if failed.is_empty() {
                    "".into()
                } else {
                    failed.join("\n").into()
                });
                window.set_queue_text(
                    format!("目标：{} · 同名文件不会覆盖", self.transfer_target).into(),
                );
                if self.active == self.transfer_session {
                    self.window.set_transfer_text(summary.into());
                }
                for failure in &failed {
                    log::warn!("拖放上传失败：{failure}");
                }
                let close_when_done = window.get_close_when_done();
                if failed.is_empty() && !cancelled && close_when_done {
                    self.close_transfer_window();
                }
            }
        }
    }

    fn cancel_transfer(&mut self) {
        if let Some(cancel) = &self.transfer_cancel {
            cancel.store(true, Ordering::Relaxed);
            if let Some(window) = &self.transfer_window {
                window.set_status_text("正在取消，并清理本次未完成的文件…".into());
            }
        }
    }

    fn show_about_window(&mut self) {
        if let Some((window, _, _)) = &self.about_window {
            let _ = window.show();
            return;
        }
        let window = match AboutWindow::new() {
            Ok(window) => window,
            Err(error) => {
                log::error!("创建关于窗口失败：{error}");
                return;
            }
        };
        window.set_show_icon(true);
        window.set_app_icon(self.window.get_window_icon());
        window.set_app_name("RustTerm".into());
        window.set_app_version(format!("版本 {}", env!("CARGO_PKG_VERSION")).into());
        window.set_app_description("基于 Slint 的 SSH 终端工具".into());
        window.set_copyright("Copyright © 2026 RustTerm".into());
        window.set_license_name("GPL-3.0-only".into());
        window.set_project_url(self.window.get_project_url());
        let weak_close = self.app_weak.clone().unwrap_or_default();
        window.on_close_requested(move || {
            if let Some(app) = weak_close.upgrade() {
                app.borrow_mut().hide_about_window();
            }
        });
        window.on_open_url(|url| {
            log::info!("打开外部链接：{url}");
            if let Err(error) = webbrowser::open(url.as_str()) {
                log::warn!("打开链接失败：{error}");
            }
        });
        let weak_native = self.app_weak.clone().unwrap_or_default();
        window.window().on_close_requested(move || {
            if let Some(app) = weak_native.upgrade() {
                app.borrow_mut().hide_about_window();
            }
            slint::CloseRequestResponse::HideWindow
        });
        let chrome = slint_ui_kit::install_dialog_titlebar(window.window(), 40.0, 46.0);
        if let Err(error) = window.show() {
            log::error!("显示关于窗口失败：{error}");
            return;
        }
        let mut modal = slint_ui_kit::attach_modal(window.window(), self.window.window());
        let flash_window = window.as_weak();
        modal.set_outside_click_handler(move || {
            log::info!("模态弹窗收到外部点击，闪烁提示");
            if let Some(window) = flash_window.upgrade() {
                flash_about_window_pulse(&window, 2);
            }
        });
        self.about_window = Some((window, chrome, modal));
        let weak_retry = self.app_weak.clone().unwrap_or_default();
        slint::Timer::single_shot(Duration::from_millis(50), move || {
            if let Some(app) = weak_retry.upgrade() {
                app.borrow_mut().activate_about_modal();
            }
        });
    }

    fn activate_about_modal(&mut self) {
        if let Some((window, _, modal)) = self.about_window.as_mut() {
            modal.attach_dialog(window.window());
        }
    }

    fn hide_about_window(&mut self) {
        if let Some((window, _chrome, _modal)) = self.about_window.take() {
            let _ = window.hide();
        }
    }

    fn close_transfer_window(&mut self) {
        if self.transfer_cancel.is_some() {
            self.cancel_transfer();
            return;
        }
        self.transfer_generation = self.transfer_generation.wrapping_add(1);
        self.transfer_session = None;
        if let Some(window) = self.transfer_window.take() {
            window.hide().ok();
        }
    }

    fn choose_download(&mut self, remote_path: String) {
        let Some((session_id, ssh)) = self.active_ssh() else {
            return;
        };
        let suggested = sftp::remote_file_name(&remote_path).to_owned();
        let Some(window) = &self.sftp_window else {
            return;
        };
        let parent = window.window().window_handle();
        let dialog = rfd::AsyncFileDialog::new()
            .set_title("保存远程文件")
            .set_file_name(&suggested)
            .set_parent(&parent)
            .save_file();
        let weak = self.app_weak.clone();
        let runtime = self.runtime.clone();
        let _ = slint::spawn_local(async move {
            let Some(file) = dialog.await else {
                return;
            };
            let local_path = file.path().to_path_buf();
            if let Some(app) = weak.as_ref().and_then(|weak| weak.upgrade()) {
                if let Some(window) = &app.borrow().sftp_window {
                    window.set_busy(true);
                    window.set_status_text("正在下载…".into());
                }
            }
            let (sender, receiver) = tokio::sync::oneshot::channel();
            runtime.spawn(async move {
                let result = match ssh.get().await {
                    Some(handle) => {
                        sftp::download(&handle, &remote_path, &local_path, |_| {}).await
                    }
                    None => Err(crate::error::AppError::Sftp("SSH 尚未连接".into())),
                };
                let _ = sender.send(result);
            });
            let Ok(result) = receiver.await else { return };
            let Some(app) = weak.and_then(|weak| weak.upgrade()) else {
                return;
            };
            let app = app.borrow();
            if app.sftp_session != Some(session_id) {
                return;
            }
            if let Some(window) = &app.sftp_window {
                window.set_busy(false);
                match result {
                    Ok(bytes) => window.set_status_text(format!("下载完成：{bytes} 字节").into()),
                    Err(error) => window.set_status_text(error.to_string().into()),
                }
            }
        });
    }

    fn choose_upload(&mut self) {
        let Some((session_id, ssh)) = self.active_ssh() else {
            return;
        };
        let login_user = self
            .sessions
            .get(&session_id)
            .map(|session| session.username.clone())
            .unwrap_or_default();
        let remote_directory = self
            .sftp_window
            .as_ref()
            .map(|window| window.get_remote_path().to_string())
            .unwrap_or_else(|| ".".into());
        let Some(window) = &self.sftp_window else {
            return;
        };
        let parent = window.window().window_handle();
        let dialog = rfd::AsyncFileDialog::new()
            .set_title("选择要上传的文件")
            .set_parent(&parent)
            .pick_file();
        let weak = self.app_weak.clone();
        let runtime = self.runtime.clone();
        let _ = slint::spawn_local(async move {
            let Some(file) = dialog.await else {
                return;
            };
            let local_path = file.path().to_path_buf();
            let remote_path = match sftp::default_upload_remote_path(&remote_directory, &local_path)
            {
                Ok(path) => path,
                Err(error) => {
                    if let Some(app) = weak.as_ref().and_then(|weak| weak.upgrade()) {
                        if let Some(window) = &app.borrow().sftp_window {
                            window.set_status_text(error.to_string().into());
                        }
                    }
                    return;
                }
            };
            if let Some(app) = weak.as_ref().and_then(|weak| weak.upgrade()) {
                if let Some(window) = &app.borrow().sftp_window {
                    window.set_busy(true);
                    window.set_status_text("正在上传，同名文件不会被覆盖…".into());
                }
            }
            let (sender, receiver) = tokio::sync::oneshot::channel();
            runtime.spawn(async move {
                let result = match ssh.get().await {
                    Some(handle) => {
                        sftp::upload(&handle, &local_path, &remote_path, &login_user, |_| {}).await
                    }
                    None => Err(crate::error::AppError::Sftp("SSH 尚未连接".into())),
                };
                let _ = sender.send(result);
            });
            let Ok(result) = receiver.await else { return };
            let Some(app) = weak.and_then(|weak| weak.upgrade()) else {
                return;
            };
            let mut app = app.borrow_mut();
            if app.sftp_session != Some(session_id) {
                return;
            }
            if let Some(window) = &app.sftp_window {
                window.set_busy(false);
                match result {
                    Ok(bytes) => {
                        window.set_status_text(format!("上传完成：{bytes} 字节").into());
                        app.refresh_sftp();
                    }
                    Err(error) => window.set_status_text(error.to_string().into()),
                }
            }
        });
    }

    fn select_session(&mut self, id: SessionId) {
        if self.sessions.contains_key(&id) {
            if let Some(previous) = self.active.and_then(|old| self.sessions.get(&old)) {
                let _ = previous.command.try_send(SessionCommand::SetActive(false));
            }
            self.active = Some(id);
            self.refresh_tabs();
            self.show_active_session();
            if let Some(session) = self.sessions.get(&id) {
                let _ = session.command.try_send(SessionCommand::SetActive(true));
                let _ = session
                    .command
                    .try_send(SessionCommand::Resize(self.current_terminal_size()));
            }
        }
    }

    fn close_session(&mut self, id: SessionId) {
        if let Some(session) = self.sessions.remove(&id) {
            let _ = session.command.try_send(SessionCommand::Close);
        }
        self.order.retain(|entry| *entry != id);
        if self
            .pending_host_key
            .as_ref()
            .is_some_and(|pending| pending.session_id == id)
        {
            self.decisions.complete(id, HostKeyDecision::Reject);
            self.pending_host_key = None;
            self.present_next_host_key();
        }
        if self.active == Some(id) {
            self.active = self.order.last().copied();
        }
        self.refresh_tabs();
        self.show_active_session();
        if let Some(active) = self.active {
            if let Some(session) = self.sessions.get(&active) {
                let _ = session.command.try_send(SessionCommand::SetActive(true));
                let _ = session
                    .command
                    .try_send(SessionCommand::Resize(self.current_terminal_size()));
            }
        }
        if self.sftp_window.is_some() {
            self.sftp_session = None;
            self.sftp_generation.fetch_add(1, Ordering::SeqCst);
            if let Some(window) = &self.sftp_window {
                window.set_remote_path(".".into());
                window.set_selected_path("".into());
                window.set_status_text("已切换到当前会话，正在读取目录…".into());
            }
            self.refresh_sftp();
        }
    }

    fn refresh_tabs(&self) {
        let tabs = self
            .order
            .iter()
            .filter_map(|id| {
                let session = self.sessions.get(id)?;
                Some(SessionTab {
                    id: id.0 as i32,
                    title: session.title.clone().into(),
                    state: session.state.label().into(),
                    active: self.active == Some(*id),
                })
            })
            .collect::<Vec<_>>();
        self.window.set_tabs(ModelRc::new(VecModel::from(tabs)));
    }

    fn show_active_session(&self) {
        let Some(id) = self.active else {
            self.window.set_terminal_lines(ModelRc::default());
            self.window.set_active_session(-1);
            self.window.set_status_text("就绪".into());
            self.window.set_target_text("未连接".into());
            self.window.set_cursor_visible(false);
            return;
        };
        let Some(session) = self.sessions.get(&id) else {
            return;
        };

        self.window.set_active_session(id.0 as i32);
        self.window
            .set_terminal_lines(ModelRc::from(session.rows_model.clone()));
        self.window.set_target_text(session.target.clone().into());
        self.window.set_status_text(session.state.label().into());
        self.apply_snapshot(session.snapshot.as_ref());
    }

    fn drain_events(&mut self, events: Vec<SessionEvent>) {
        let mut needs_tabs = false;
        let mut latest_frames: HashMap<SessionId, TerminalSnapshot> = HashMap::new();

        for event in events {
            match event {
                SessionEvent::State {
                    session_id,
                    state,
                    message,
                } => {
                    if let Some(session) = self.sessions.get_mut(&session_id) {
                        session.state = state;
                    }
                    needs_tabs = true;
                    if self.active == Some(session_id) {
                        self.window.set_status_text(state.label().into());
                        if let Some(message) = message {
                            if matches!(
                                state,
                                SessionState::Failed
                                    | SessionState::Disconnected
                                    | SessionState::Reconnecting
                            ) {
                                self.window.set_notice_text(message.into());
                            }
                        }
                    }
                }
                SessionEvent::Frame {
                    session_id,
                    snapshot,
                } => {
                    latest_frames.insert(session_id, *snapshot);
                }
                SessionEvent::Title { session_id, title } => {
                    if let Some(session) = self.sessions.get_mut(&session_id) {
                        if !title.is_empty() && session.title != title {
                            session.title = title;
                            needs_tabs = true;
                        }
                    }
                }
                SessionEvent::HostKey(prompt) => {
                    self.host_key_queue.push_back(prompt);
                }
            }
        }

        for (session_id, snapshot) in latest_frames {
            let is_active = self.active == Some(session_id);
            if let Some(session) = self.sessions.get_mut(&session_id) {
                if is_active {
                    update_rows(&session.rows_model, &snapshot);
                }
                session.snapshot = Some(snapshot);
            }
            if is_active {
                if let Some(session) = self.sessions.get(&session_id) {
                    self.apply_snapshot(session.snapshot.as_ref());
                }
            }
        }

        if !self.host_key_queue.is_empty() && self.pending_host_key.is_none() {
            self.present_next_host_key();
        }
        if needs_tabs {
            self.refresh_tabs();
        }
    }

    fn present_next_host_key(&mut self) {
        if let Some(prompt) = self.host_key_queue.pop_front() {
            self.pending_host_key = Some(PendingHostKey {
                session_id: prompt.session_id,
            });
            self.window.set_host_key_title(
                if prompt.changed {
                    "主机密钥已变更"
                } else {
                    "确认主机密钥"
                }
                .into(),
            );
            self.window.set_host_key_fingerprint(
                format!("{}:{}\n{}", prompt.host, prompt.port, prompt.fingerprint).into(),
            );
            self.window.set_host_key_changed(prompt.changed);
            self.window.set_host_key_dialog_visible(true);
        } else {
            self.pending_host_key = None;
            self.window.set_host_key_dialog_visible(false);
        }
    }

    fn apply_snapshot(&self, snapshot: Option<&TerminalSnapshot>) {
        let Some(snapshot) = snapshot else {
            self.window.set_cursor_visible(false);
            return;
        };
        self.window
            .set_terminal_columns(i32::from(snapshot.columns));
        self.window.set_terminal_rows(i32::from(snapshot.rows));
        self.window.set_scroll_offset(snapshot.scroll_offset as i32);
        self.window.set_history_len(snapshot.history_len as i32);
        self.window.set_cursor_row(i32::from(snapshot.cursor_row));
        self.window
            .set_cursor_column(i32::from(snapshot.cursor_column));
        self.window.set_cursor_visible(snapshot.cursor_visible);
        self.window
            .set_cursor_style(i32::from(snapshot.cursor_style));
        if !snapshot.title.is_empty() {
            self.window
                .set_window_title(format!("{} — RustTerm", snapshot.title).into());
        }
    }

    fn schedule_resize(&mut self, width: f32, height: f32) {
        self.terminal_pixel_size = (width, height);
        self.pending_size = Some((width, height));
        let timer = &self.resize_timer;
        timer.stop();
        let Some(app_weak) = self.app_weak.clone() else {
            return;
        };
        timer.start(TimerMode::SingleShot, RESIZE_DEBOUNCE, move || {
            if let Some(app) = app_weak.upgrade() {
                app.borrow_mut().flush_resize();
            }
        });
    }

    fn flush_resize(&mut self) {
        let Some((width, height)) = self.pending_size.take() else {
            return;
        };
        self.cell_width = measure_cell_width();
        self.cell_height = 19.0;
        let columns = ((width - 20.0) / self.cell_width).floor().max(2.0) as u16;
        let rows = ((height - 16.0) / self.cell_height).floor().max(1.0) as u16;
        self.window.set_cell_width(self.cell_width);
        self.window.set_cell_height(self.cell_height);
        let size = TerminalSize {
            columns,
            rows,
            cell_width: self.cell_width.ceil() as u16,
            cell_height: self.cell_height.ceil() as u16,
        };
        if let Some(id) = self.active {
            if let Some(session) = self.sessions.get(&id) {
                let _ = session.command.try_send(SessionCommand::Resize(size));
            }
        }
    }

    fn current_terminal_size(&self) -> TerminalSize {
        let (width, height) = self.terminal_pixel_size;
        let columns = ((width - 20.0) / self.cell_width).floor().max(2.0) as u16;
        let rows = ((height - 16.0) / self.cell_height).floor().max(1.0) as u16;
        TerminalSize {
            columns,
            rows,
            cell_width: self.cell_width.ceil() as u16,
            cell_height: self.cell_height.ceil() as u16,
        }
    }
}

fn update_rows(model: &Rc<VecModel<crate::TerminalLine>>, snapshot: &TerminalSnapshot) {
    let new_len = snapshot.lines.len();
    if model.row_count() != new_len {
        model.set_vec(
            snapshot
                .lines
                .iter()
                .map(ui_line)
                .collect::<Vec<crate::TerminalLine>>(),
        );
        return;
    }
    for (index, line) in snapshot.lines.iter().enumerate() {
        let should_update = model
            .row_data(index)
            .map(|old| !same_line(&old, line))
            .unwrap_or(true);
        if should_update {
            model.set_row_data(index, ui_line(line));
        }
    }
}

fn same_line(old: &crate::TerminalLine, new: &TerminalLine) -> bool {
    old.row == i32::from(new.row) && old.segments.row_count() == new.segments.len() as usize && {
        let old_segments = old.segments.iter().collect::<Vec<_>>();
        old_segments.iter().zip(&new.segments).all(|(old, new)| {
            old.column == i32::from(new.column)
                && old.columns == i32::from(new.columns)
                && old.text == new.text.as_str()
                && old.foreground == Color::from_argb_encoded(new.foreground)
                && old.background == Color::from_argb_encoded(new.background)
                && old.bold == new.bold
                && old.italic == new.italic
                && old.underline == new.underline
        })
    }
}

fn ui_line(line: &TerminalLine) -> crate::TerminalLine {
    let segments = line
        .segments
        .iter()
        .map(|segment| UiSegment {
            column: i32::from(segment.column),
            columns: i32::from(segment.columns),
            text: segment.text.clone().into(),
            foreground: Color::from_argb_encoded(segment.foreground),
            background: Color::from_argb_encoded(segment.background),
            bold: segment.bold,
            italic: segment.italic,
            underline: segment.underline,
        })
        .collect::<Vec<_>>();
    crate::TerminalLine {
        row: i32::from(line.row),
        segments: ModelRc::new(VecModel::from(segments)),
    }
}

fn remote_file_item(entry: &RemoteEntry) -> RemoteFile {
    RemoteFile {
        name: entry.name.clone().into(),
        path: entry.path.clone().into(),
        directory: entry.is_dir,
        size: if entry.is_dir {
            String::new().into()
        } else {
            format_bytes(entry.size).into()
        },
    }
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let value = bytes as f64;
    if value < KIB {
        format!("{bytes} B")
    } else if value < KIB * KIB {
        format!("{:.1} KiB", value / KIB)
    } else if value < KIB * KIB * KIB {
        format!("{:.1} MiB", value / (KIB * KIB))
    } else {
        format!("{:.1} GiB", value / (KIB * KIB * KIB))
    }
}

fn measure_cell_width() -> f32 {
    // Cascadia Mono 13px 的 advance width 约为 7.8px；避免在 UI 线程做字体栅格化。
    7.8
}

fn flash_about_window_pulse(window: &AboutWindow, remaining: u8) {
    if remaining == 0 {
        window.set_attention_flash(false);
        return;
    }
    window.set_attention_flash(true);
    let weak = window.as_weak();
    slint::Timer::single_shot(Duration::from_millis(120), move || {
        if let Some(window) = weak.upgrade() {
            window.set_attention_flash(false);
            let next = window.as_weak();
            slint::Timer::single_shot(Duration::from_millis(90), move || {
                if let Some(window) = next.upgrade() {
                    flash_about_window_pulse(&window, remaining - 1);
                }
            });
        }
    });
}
