use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::mpsc;

use crate::error::AppResult;
use crate::model::{SessionId, SessionState, TerminalSize};
use crate::session::messages::{SessionCommand, SessionEvent};
use crate::ssh::client::{ClientHandler, SharedSsh, close, connect, open_shell};
use crate::ssh::forward::{ForwardRuntime, RemoteForwards};
use crate::ssh::host_key::{HostKeyBroker, HostKeyDecisionRegistry};
use crate::terminal::TerminalEmulator;

const INPUT_CAPACITY: usize = 64;
const OUTPUT_CAPACITY: usize = 16;
const FRAME_INTERVAL: Duration = Duration::from_millis(16);
const MAX_BATCH_BYTES: usize = 512 * 1024;
const RECONNECT_DELAYS: [u64; 5] = [2, 4, 8, 16, 30];

pub struct SessionWorker {
    id: SessionId,
    spec: crate::model::ConnectionSpec,
    initial_size: TerminalSize,
    commands: mpsc::Receiver<SessionCommand>,
    command_sender: mpsc::Sender<SessionCommand>,
    events: mpsc::Sender<SessionEvent>,
    decisions: HostKeyDecisionRegistry,
    shared_ssh: SharedSsh,
    active: bool,
    reconnect_attempt: usize,
}

impl SessionWorker {
    pub fn new(
        id: SessionId,
        spec: crate::model::ConnectionSpec,
        initial_size: TerminalSize,
        events: mpsc::Sender<SessionEvent>,
        decisions: HostKeyDecisionRegistry,
        shared_ssh: SharedSsh,
    ) -> Self {
        let (command_sender, commands) = mpsc::channel(INPUT_CAPACITY);
        Self {
            id,
            spec,
            initial_size,
            commands,
            command_sender,
            events,
            decisions,
            shared_ssh,
            active: true,
            reconnect_attempt: 0,
        }
    }

    pub fn command_sender(&self) -> mpsc::Sender<SessionCommand> {
        self.command_sender.clone()
    }

    pub fn spawn(mut self, runtime: &tokio::runtime::Handle) {
        runtime.spawn(async move {
            if let Err(error) = self.run().await {
                log::error!("会话 {} 无法启动终端：{error}", self.id.0);
                let _ = self
                    .events
                    .send(SessionEvent::State {
                        session_id: self.id,
                        state: SessionState::Failed,
                        message: Some(error.to_string()),
                    })
                    .await;
            }
        });
    }

    async fn run(&mut self) -> AppResult<()> {
        let mut emulator = TerminalEmulator::new(self.initial_size)?;
        let mut ever_connected = false;

        loop {
            let state = if ever_connected {
                SessionState::Reconnecting
            } else {
                SessionState::Connecting
            };
            emit_state(&self.events, self.id, state, None).await;

            match self.run_once(&mut emulator, &mut ever_connected).await {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(error) => {
                    log::warn!("会话 {} 连接中断：{error}", self.id.0);
                    if ever_connected {
                        let _ = self
                            .events
                            .send(SessionEvent::State {
                                session_id: self.id,
                                state: SessionState::Reconnecting,
                                message: Some(error.to_string()),
                            })
                            .await;
                    } else {
                        emit_state(
                            &self.events,
                            self.id,
                            SessionState::Failed,
                            Some(error.to_string()),
                        )
                        .await;
                    }
                }
            }

            if ever_connected && self.spec.auto_reconnect {
                let delay =
                    RECONNECT_DELAYS[self.reconnect_attempt.min(RECONNECT_DELAYS.len() - 1)];
                self.reconnect_attempt = self.reconnect_attempt.saturating_add(1);
                emit_state(
                    &self.events,
                    self.id,
                    SessionState::Reconnecting,
                    Some(format!("{delay} 秒后自动重连，可点击“取消重连”")),
                )
                .await;
                match self.wait_reconnect(Duration::from_secs(delay)).await {
                    WaitResult::Retry => continue,
                    WaitResult::Cancel => {}
                    WaitResult::Close => return Ok(()),
                }
            }

            emit_state(
                &self.events,
                self.id,
                SessionState::Disconnected,
                Some("连接已断开，可点击“重新连接”".into()),
            )
            .await;
            if !self.wait_manual_reconnect().await {
                return Ok(());
            }
            self.reconnect_attempt = 0;
        }
    }

    /// 返回 true 表示用户关闭标签，false 表示连接结束并可重连。
    async fn run_once(
        &mut self,
        emulator: &mut TerminalEmulator,
        ever_connected: &mut bool,
    ) -> AppResult<bool> {
        let (host_key_sender, mut host_key_receiver) = mpsc::channel(8);
        let host_key_forwarder = {
            let events = self.events.clone();
            tokio::spawn(async move {
                while let Some(prompt) = host_key_receiver.recv().await {
                    if events.send(SessionEvent::HostKey(prompt)).await.is_err() {
                        break;
                    }
                }
            })
        };
        let remote_forwards = RemoteForwards::default();
        let broker = HostKeyBroker::new(
            self.id,
            self.spec.host.clone(),
            self.spec.port,
            host_key_sender,
            self.decisions.clone(),
        );
        let handler = ClientHandler::new(broker, remote_forwards.clone());
        // 连接 Future 只需要本次认证信息；不要让它的析构借用整个可变 spec。
        let connect_spec = self.spec.clone();
        let mut connect_future = Box::pin(connect(&connect_spec, handler));
        let handle = loop {
            tokio::select! {
                result = &mut connect_future => {
                    match result {
                        Ok(handle) => break Arc::new(handle),
                        Err(error) => {
                            host_key_forwarder.abort();
                            return Err(error);
                        }
                    }
                }
                command = self.commands.recv() => {
                    match command {
                        Some(SessionCommand::Close) | None => {
                            host_key_forwarder.abort();
                            return Ok(true);
                        }
                        Some(SessionCommand::Resize(size)) => self.initial_size = size,
                        Some(SessionCommand::CancelReconnect) => {}
                        Some(SessionCommand::Reconnect) => {}
                        _ => {}
                    }
                }
            }
        };

        let channel = match open_shell(&handle, self.initial_size).await {
            Ok(channel) => channel,
            Err(error) => {
                close(&handle).await;
                host_key_forwarder.abort();
                return Err(error);
            }
        };
        let (mut reader, writer) = channel.split();
        emulator.resize(self.initial_size);
        *ever_connected = true;
        self.reconnect_attempt = 0;
        self.shared_ssh.set(handle.clone()).await;
        emit_state(&self.events, self.id, SessionState::Connected, None).await;

        let mut forwards = ForwardRuntime::new(remote_forwards);
        let forward_results = forwards.start_all(&handle, &self.spec.forwards).await;
        for (_, error) in forward_results {
            if let Some(error) = error {
                let _ = self
                    .events
                    .send(SessionEvent::ForwardStatus {
                        session_id: self.id,
                        message: error,
                    })
                    .await;
            }
        }

        let (output_sender, mut output_receiver) = mpsc::channel::<Bytes>(OUTPUT_CAPACITY);
        let reader_task = tokio::spawn(async move {
            loop {
                match reader.wait().await {
                    Some(russh::ChannelMsg::Data { data })
                    | Some(russh::ChannelMsg::ExtendedData { data, .. }) => {
                        if output_sender.send(data).await.is_err() {
                            break;
                        }
                    }
                    Some(russh::ChannelMsg::Eof | russh::ChannelMsg::Close) | None => break,
                    Some(_) => {}
                }
            }
        });

        let mut pending_output = Vec::with_capacity(64 * 1024);
        let mut flush_interval = tokio::time::interval(FRAME_INTERVAL);
        flush_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut dirty = false;
        let mut output_closed = false;
        let mut last_title = String::new();
        emit_frame(&self.events, self.id, emulator, true, &mut last_title).await;
        let mut user_closed = false;

        loop {
            let active = self.active;
            tokio::select! {
                command = self.commands.recv() => {
                    match command {
                        Some(SessionCommand::SetActive(value)) => {
                            self.active = value;
                            if value {
                                emit_frame(&self.events, self.id, emulator, true, &mut last_title).await;
                                dirty = false;
                            }
                        }
                        Some(SessionCommand::Input(bytes)) => {
                            if emulator.scroll_to_bottom() {
                                emit_frame(&self.events, self.id, emulator, active, &mut last_title).await;
                            }
                            if let Err(error) = writer.data_bytes(bytes).await {
                                log::warn!("会话 {} 写入失败：{error}", self.id.0);
                            }
                        }
                        Some(SessionCommand::Resize(size)) => {
                            self.initial_size = size;
                            if emulator.resize(size) {
                                let result = writer
                                    .window_change(
                                        u32::from(size.columns),
                                        u32::from(size.rows),
                                        u32::from(size.columns) * u32::from(size.cell_width),
                                        u32::from(size.rows) * u32::from(size.cell_height),
                                    )
                                    .await;
                                if let Err(error) = result {
                                    log::warn!("会话 {} resize 发送失败：{error}", self.id.0);
                                }
                                emit_frame(&self.events, self.id, emulator, active, &mut last_title).await;
                            }
                        }
                        Some(SessionCommand::Scroll(lines)) => {
                            emulator.scroll_lines(lines);
                            emit_frame(&self.events, self.id, emulator, true, &mut last_title).await;
                        }
                        Some(SessionCommand::SetForwards(rules)) => {
                            let results = forwards.start_all(&handle, &rules).await;
                            self.spec.forwards = rules;
                            for (_, error) in results {
                                if let Some(message) = error {
                                    let _ = self.events.send(SessionEvent::ForwardStatus {
                                        session_id: self.id,
                                        message,
                                    }).await;
                                }
                            }
                        }
                        Some(SessionCommand::Reconnect | SessionCommand::CancelReconnect) => {}
                        Some(SessionCommand::Close) | None => {
                            user_closed = true;
                            break;
                        }
                    }
                }
                output = output_receiver.recv() => {
                    match output {
                        Some(bytes) => {
                            pending_output.extend_from_slice(&bytes);
                            dirty = true;
                            if pending_output.len() >= MAX_BATCH_BYTES {
                                process_output(emulator, &mut pending_output, &writer).await;
                                emit_frame(&self.events, self.id, emulator, active, &mut last_title).await;
                                dirty = false;
                            }
                        }
                        None => {
                            output_closed = true;
                            if !pending_output.is_empty() {
                                process_output(emulator, &mut pending_output, &writer).await;
                                emit_frame(&self.events, self.id, emulator, active, &mut last_title).await;
                                dirty = false;
                            }
                        }
                    }
                }
                _ = flush_interval.tick(), if dirty => {
                    if !pending_output.is_empty() {
                        process_output(emulator, &mut pending_output, &writer).await;
                    }
                    emit_frame(&self.events, self.id, emulator, active, &mut last_title).await;
                    dirty = false;
                }
            }

            if output_closed && pending_output.is_empty() {
                break;
            }
        }

        reader_task.abort();
        host_key_forwarder.abort();
        forwards.stop_all(&handle).await;
        self.shared_ssh.clear().await;
        let _ = writer.close().await;
        close(&handle).await;
        Ok(user_closed)
    }

    async fn wait_reconnect(&mut self, delay: Duration) -> WaitResult {
        let sleep = tokio::time::sleep(delay);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                () = &mut sleep => return WaitResult::Retry,
                command = self.commands.recv() => match command {
                    Some(SessionCommand::Close) | None => return WaitResult::Close,
                    Some(SessionCommand::Reconnect) => return WaitResult::Retry,
                    Some(SessionCommand::CancelReconnect) => return WaitResult::Cancel,
                    Some(SessionCommand::Resize(size)) => self.initial_size = size,
                    Some(SessionCommand::Scroll(_)) => {}
                    Some(SessionCommand::SetForwards(rules)) => self.spec.forwards = rules,
                    _ => {}
                }
            }
        }
    }

    async fn wait_manual_reconnect(&mut self) -> bool {
        loop {
            match self.commands.recv().await {
                Some(SessionCommand::Reconnect) => return true,
                Some(SessionCommand::Close) | None => return false,
                Some(SessionCommand::Resize(size)) => self.initial_size = size,
                Some(SessionCommand::SetActive(_))
                | Some(SessionCommand::Input(_))
                | Some(SessionCommand::Scroll(_))
                | Some(SessionCommand::SetForwards(_))
                | Some(SessionCommand::CancelReconnect) => {}
            }
        }
    }
}

enum WaitResult {
    Retry,
    Cancel,
    Close,
}

async fn process_output(
    emulator: &mut TerminalEmulator,
    pending_output: &mut Vec<u8>,
    writer: &russh::ChannelWriteHalf<russh::client::Msg>,
) {
    let responses = emulator.process(pending_output);
    pending_output.clear();
    if !responses.is_empty()
        && let Err(error) = writer.data_bytes(responses).await
    {
        log::debug!("发送终端自动应答失败：{error}");
    }
}

async fn emit_state(
    events: &mpsc::Sender<SessionEvent>,
    id: SessionId,
    state: SessionState,
    message: Option<String>,
) {
    let _ = events
        .send(SessionEvent::State {
            session_id: id,
            state,
            message,
        })
        .await;
}

async fn emit_frame(
    events: &mpsc::Sender<SessionEvent>,
    id: SessionId,
    emulator: &TerminalEmulator,
    include_snapshot: bool,
    last_title: &mut String,
) {
    let title = emulator.title();
    if !title.is_empty() && title != last_title {
        *last_title = title.to_owned();
        let _ = events
            .send(SessionEvent::Title {
                session_id: id,
                title: title.to_owned(),
            })
            .await;
    }

    if include_snapshot {
        let snapshot = emulator.snapshot();
        let _ = events
            .send(SessionEvent::Frame {
                session_id: id,
                snapshot: Box::new(snapshot),
            })
            .await;
    }
}
