use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use arboard::Clipboard;
use slint::{Color, ComponentHandle, Model, ModelRc, Timer, TimerMode, VecModel};
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::mpsc;

use crate::config::{ConfigStore, SavedProfile, SecretKind, SecretStore};
use crate::model::{
    AuthMethod, ConnectionSpec, ForwardKind, ForwardRule, HostKeyDecision, HostKeyPrompt,
    SessionId, SessionState, TerminalLine, TerminalSize, TerminalSnapshot,
};
use crate::session::messages::{CommandSender, SessionCommand, SessionEvent};
use crate::session::worker::SessionWorker;
use crate::ssh::client::SharedSsh;
use crate::ssh::host_key::HostKeyDecisionRegistry;
use crate::ssh::sftp::{self, RemoteEntry};
use crate::terminal::input::{KeyInput, paste_bytes};
use crate::{
    ForwardItem, ForwardWindow, MainWindow, RemoteFile, SavedProfileItem, SessionTab, SftpWindow,
    TerminalSegment as UiSegment,
};

const CURSOR_BLINK_INTERVAL: Duration = Duration::from_millis(530);
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(120);

struct SessionUi {
    command: CommandSender,
    title: String,
    state: SessionState,
    target: String,
    snapshot: Option<TerminalSnapshot>,
    rows_model: Rc<VecModel<crate::TerminalLine>>,
    spec: ConnectionSpec,
    shared_ssh: SharedSsh,
}

struct PendingHostKey {
    session_id: SessionId,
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
    sftp_window: Option<SftpWindow>,
    sftp_model: Rc<VecModel<RemoteFile>>,
    sftp_generation: AtomicU64,
    sftp_session: Option<SessionId>,
    forward_window: Option<ForwardWindow>,
    forward_model: Rc<VecModel<ForwardItem>>,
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
            sftp_window: None,
            sftp_model: Rc::new(VecModel::from(Vec::<RemoteFile>::new())),
            sftp_generation: AtomicU64::new(0),
            sftp_session: None,
            forward_window: None,
            forward_model: Rc::new(VecModel::from(Vec::<ForwardItem>::new())),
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
        window.on_reconnect_requested(move || {
            if let Some(app) = weak_reconnect.upgrade() {
                let app = app.borrow();
                if let Some(session) = app.active.and_then(|id| app.sessions.get(&id)) {
                    let _ = session.command.try_send(SessionCommand::Reconnect);
                }
            }
        });
        let weak_cancel_reconnect = weak.clone();
        window.on_cancel_reconnect_requested(move || {
            if let Some(app) = weak_cancel_reconnect.upgrade() {
                let app = app.borrow();
                if let Some(session) = app.active.and_then(|id| app.sessions.get(&id)) {
                    let _ = session.command.try_send(SessionCommand::CancelReconnect);
                }
            }
        });
        let weak_sftp = weak.clone();
        window.on_sftp_requested(move || {
            if let Some(app) = weak_sftp.upgrade() {
                app.borrow_mut().open_sftp();
            }
        });
        let weak_forwards = weak.clone();
        window.on_forwards_requested(move || {
            if let Some(app) = weak_forwards.upgrade() {
                app.borrow_mut().open_forwards();
            }
        });
        let weak_load = weak.clone();
        window.on_load_profile(move |id| {
            if let Some(app) = weak_load.upgrade() {
                let mut app = app.borrow_mut();
                if let Some(index) = app
                    .profiles
                    .iter()
                    .position(|profile| profile.id == id.as_str())
                {
                    app.window.set_selected_profile_id(id);
                    app.load_profile(index);
                }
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

        let weak_choose = weak.clone();
        window.on_choose_private_key(move || {
            let weak_for_dialog = weak_choose.clone();
            let _ = slint::spawn_local(async move {
                let file = rfd::AsyncFileDialog::new()
                    .set_title("选择 SSH 私钥")
                    .pick_file()
                    .await;
                if let (Some(file), Some(app)) = (file, weak_for_dialog.upgrade()) {
                    app.borrow()
                        .window
                        .set_form_key_path(file.path().to_string_lossy().into_owned().into());
                }
            });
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
        self.window.set_connect_dialog_visible(true);
        self.window.set_form_error("".into());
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

        let auth = if self.window.get_form_auth_index() == 1 {
            AuthMethod::PrivateKey
        } else {
            AuthMethod::Password
        };
        let private_key_path = self.window.get_form_key_path().to_string();
        if auth == AuthMethod::PrivateKey && private_key_path.trim().is_empty() {
            self.window.set_form_error("请选择私钥文件".into());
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
        let key_passphrase = self.window.get_form_passphrase().to_string();
        let remember_secret = save_profile && self.window.get_form_remember_secret();
        let auto_reconnect = self.window.get_form_auto_reconnect();
        let forwards = if save_profile {
            existing_id
                .as_ref()
                .and_then(|id| self.profiles.iter().find(|profile| &profile.id == id))
                .map(|profile| profile.forwards.clone())
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        if let Some(id) = &profile_id {
            let profile = SavedProfile {
                id: id.clone(),
                name: self.window.get_form_profile_name().to_string(),
                host: host.clone(),
                port,
                username: username.clone(),
                auth,
                private_key_path: if auth == AuthMethod::PrivateKey {
                    Some(private_key_path.clone().into())
                } else {
                    None
                },
                remember_secret,
                auto_reconnect,
                forwards: forwards.clone(),
            };
            if let Err(error) = self.upsert_profile(profile) {
                self.window.set_form_error(error.to_string().into());
                return;
            }
            let secret_result = if remember_secret {
                match auth {
                    AuthMethod::Password => SecretStore::set(id, SecretKind::Password, &password),
                    AuthMethod::PrivateKey => {
                        SecretStore::set(id, SecretKind::KeyPassphrase, &key_passphrase)
                    }
                }
            } else {
                match auth {
                    AuthMethod::Password => SecretStore::delete(id, SecretKind::Password),
                    AuthMethod::PrivateKey => SecretStore::delete(id, SecretKind::KeyPassphrase),
                }
            };
            if let Err(error) = secret_result {
                self.window.set_form_error(error.to_string().into());
                return;
            }
        }

        let spec = ConnectionSpec {
            profile_id: profile_id.clone(),
            host: host.clone(),
            port,
            username: username.clone(),
            auth,
            password: Some(password),
            private_key_path: if auth == AuthMethod::PrivateKey {
                Some(private_key_path.into())
            } else {
                None
            },
            key_passphrase: Some(key_passphrase).filter(|value| !value.is_empty()),
            remember_secret,
            auto_reconnect,
            forwards,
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
                snapshot: None,
                rows_model,
                spec,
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
        self.window.set_form_auth_index(match profile.auth {
            AuthMethod::Password => 0,
            AuthMethod::PrivateKey => 1,
        });
        self.window.set_form_key_path(
            profile
                .private_key_path
                .map(|path| path.to_string_lossy().into_owned().into())
                .unwrap_or_default(),
        );
        self.window.set_form_save_profile(true);
        self.window
            .set_form_remember_secret(profile.remember_secret);
        self.window.set_form_auto_reconnect(profile.auto_reconnect);
        self.window.set_form_password("".into());
        self.window.set_form_passphrase("".into());
        if profile.remember_secret {
            let kind = match profile.auth {
                AuthMethod::Password => SecretKind::Password,
                AuthMethod::PrivateKey => SecretKind::KeyPassphrase,
            };
            match SecretStore::get(&profile.id, kind) {
                Ok(Some(secret)) => match profile.auth {
                    AuthMethod::Password => self.window.set_form_password(secret.into()),
                    AuthMethod::PrivateKey => self.window.set_form_passphrase(secret.into()),
                },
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
                    Some(handle) => sftp::upload(&handle, &local_path, &remote_path, |_| {}).await,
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

    fn open_forwards(&mut self) {
        let Some((session_id, _)) = self.active_ssh() else {
            return;
        };
        let rules = self
            .sessions
            .get(&session_id)
            .map(|session| session.spec.forwards.clone())
            .unwrap_or_default();
        if let Some(window) = &self.forward_window {
            window.show().ok();
            window.window().request_redraw();
            self.forward_model
                .set_vec(rules.iter().map(forward_item).collect::<Vec<ForwardItem>>());
            return;
        }
        let Some(window) = ForwardWindow::new().ok() else {
            return;
        };
        window.set_rules(ModelRc::from(self.forward_model.clone()));
        self.forward_model
            .set_vec(rules.iter().map(forward_item).collect::<Vec<ForwardItem>>());
        let Some(weak) = self.app_weak.clone() else {
            return;
        };
        self.forward_window = Some(window.clone_strong());
        let close = window.clone_strong();
        let close_weak = weak.clone();
        window.on_close_requested(move || {
            close.hide().ok();
            if let Some(app) = close_weak.upgrade() {
                app.borrow_mut().forward_window = None;
            }
        });
        let add_weak = weak.clone();
        window.on_add_requested(move || {
            if let Some(app) = add_weak.upgrade() {
                app.borrow_mut().add_forward();
            }
        });
        let delete_weak = weak;
        window.on_delete_requested(move |id| {
            if let Some(app) = delete_weak.upgrade() {
                app.borrow_mut().delete_forward(&id);
            }
        });
        window.show().ok();
    }

    fn add_forward(&mut self) {
        let Some(id) = self.active else { return };
        let rule = {
            let Some(window) = &self.forward_window else {
                return;
            };
            let parse_port = |text: slint::SharedString| -> Option<u16> {
                text.trim().parse::<u16>().ok().filter(|port| *port > 0)
            };
            let (Some(listen_port), Some(target_port)) = (
                parse_port(window.get_listen_port()),
                parse_port(window.get_target_port()),
            ) else {
                window.set_status_text("监听端口和目标端口必须是 1–65535".into());
                return;
            };
            let listen_host = window.get_listen_host().trim().to_string();
            let target_host = window.get_target_host().trim().to_string();
            if listen_host.is_empty() || target_host.is_empty() {
                window.set_status_text("监听地址和目标地址不能为空".into());
                return;
            }
            ForwardRule {
                id: SavedProfile::new_id(),
                kind: if window.get_kind_index() == 1 {
                    ForwardKind::Remote
                } else {
                    ForwardKind::Local
                },
                listen_host,
                listen_port,
                target_host,
                target_port,
            }
        };
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        session.spec.forwards.push(rule);
        let rules = session.spec.forwards.clone();
        let _ = session
            .command
            .try_send(SessionCommand::SetForwards(rules.clone()));
        self.forward_model
            .set_vec(rules.iter().map(forward_item).collect::<Vec<ForwardItem>>());
        self.persist_active_profile_forwards(&rules);
        if let Some(window) = &self.forward_window {
            window.set_status_text("规则已保存并提交到当前连接".into());
        }
    }

    fn delete_forward(&mut self, rule_id: &str) {
        let Some(id) = self.active else { return };
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        session.spec.forwards.retain(|rule| rule.id != rule_id);
        let rules = session.spec.forwards.clone();
        let _ = session
            .command
            .try_send(SessionCommand::SetForwards(rules.clone()));
        self.forward_model
            .set_vec(rules.iter().map(forward_item).collect::<Vec<ForwardItem>>());
        if let Some(window) = &self.forward_window {
            window.set_status_text("规则已删除，监听已停止".into());
        }
        self.persist_active_profile_forwards(&rules);
    }

    fn persist_active_profile_forwards(&mut self, rules: &[ForwardRule]) {
        let Some(profile_id) = self.active.and_then(|id| {
            self.sessions
                .get(&id)
                .and_then(|session| session.spec.profile_id.clone())
        }) else {
            return;
        };
        if let Some(profile) = self
            .profiles
            .iter_mut()
            .find(|profile| profile.id == profile_id)
        {
            profile.forwards = rules.to_vec();
            if let Err(error) = self.config_store.save(&self.profiles) {
                self.window.set_notice_text(error.to_string().into());
            }
        }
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
                if self.forward_window.is_some() {
                    self.forward_model.set_vec(
                        session
                            .spec
                            .forwards
                            .iter()
                            .map(forward_item)
                            .collect::<Vec<ForwardItem>>(),
                    );
                }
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
                SessionEvent::ForwardStatus {
                    session_id,
                    message,
                } => {
                    let label = self
                        .sessions
                        .get(&session_id)
                        .and_then(|session| {
                            // 规则可能已在失败后删除，通知中保留会话标签即可。
                            Some(session.title.clone())
                        })
                        .unwrap_or_else(|| format!("会话 {}", session_id.0));
                    self.window
                        .set_notice_text(format!("{label}：{message}").into());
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

fn forward_item(rule: &ForwardRule) -> ForwardItem {
    ForwardItem {
        id: rule.id.clone().into(),
        label: rule.label().into(),
    }
}

fn measure_cell_width() -> f32 {
    // Cascadia Mono 13px 的 advance width 约为 7.8px；避免在 UI 线程做字体栅格化。
    7.8
}
