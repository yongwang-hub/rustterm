use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SessionId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMethod {
    Password,
    PrivateKey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForwardKind {
    Local,
    Remote,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardRule {
    pub id: String,
    pub kind: ForwardKind,
    pub listen_host: String,
    pub listen_port: u16,
    pub target_host: String,
    pub target_port: u16,
}

impl ForwardRule {
    pub fn label(&self) -> String {
        let kind = match self.kind {
            ForwardKind::Local => "本地",
            ForwardKind::Remote => "远程",
        };
        format!(
            "{kind} {}:{} → {}:{}",
            self.listen_host, self.listen_port, self.target_host, self.target_port
        )
    }
}

#[derive(Debug, Clone)]
pub struct ConnectionSpec {
    pub profile_id: Option<String>,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth: AuthMethod,
    pub password: Option<String>,
    pub private_key_path: Option<PathBuf>,
    pub key_passphrase: Option<String>,
    #[allow(dead_code)]
    pub remember_secret: bool,
    pub auto_reconnect: bool,
    pub forwards: Vec<ForwardRule>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalSize {
    pub columns: u16,
    pub rows: u16,
    pub cell_width: u16,
    pub cell_height: u16,
}

impl TerminalSize {
    pub fn normalized(mut self) -> Self {
        self.columns = self.columns.max(2);
        self.rows = self.rows.max(1);
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    Connecting,
    Connected,
    Reconnecting,
    Disconnected,
    Failed,
}

impl SessionState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Connecting => "连接中",
            Self::Connected => "已连接",
            Self::Reconnecting => "重连中",
            Self::Disconnected => "已断开",
            Self::Failed => "连接失败",
        }
    }
}

#[derive(Debug, Clone)]
pub struct HostKeyPrompt {
    pub session_id: SessionId,
    pub host: String,
    pub port: u16,
    pub fingerprint: String,
    pub changed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostKeyDecision {
    AcceptOnce,
    TrustAlways,
    Reject,
}

#[derive(Debug, Clone)]
pub struct TerminalSegment {
    pub column: u16,
    pub columns: u16,
    pub text: String,
    pub foreground: u32,
    pub background: u32,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
}

#[derive(Debug, Clone)]
pub struct TerminalLine {
    pub row: u16,
    pub segments: Vec<TerminalSegment>,
}

#[derive(Debug, Clone)]
pub struct TerminalSnapshot {
    pub lines: Vec<TerminalLine>,
    pub cursor_row: u16,
    pub cursor_column: u16,
    pub cursor_visible: bool,
    pub cursor_style: u8,
    pub application_cursor: bool,
    pub bracketed_paste: bool,
    pub columns: u16,
    pub rows: u16,
    pub scroll_offset: usize,
    pub history_len: usize,
    pub title: String,
}
