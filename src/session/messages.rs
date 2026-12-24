use crate::model::{HostKeyPrompt, SessionId, SessionState, TerminalSize, TerminalSnapshot};

#[derive(Debug)]
pub enum SessionCommand {
    SetActive(bool),
    Input(Vec<u8>),
    Resize(TerminalSize),
    Scroll(i32),
    Reconnect,
    CancelReconnect,
    Close,
}

#[derive(Debug)]
pub enum SessionEvent {
    State {
        session_id: SessionId,
        state: SessionState,
        message: Option<String>,
    },
    Frame {
        session_id: SessionId,
        snapshot: Box<TerminalSnapshot>,
    },
    HostKey(HostKeyPrompt),
    Title {
        session_id: SessionId,
        title: String,
    },
}

pub type CommandSender = tokio::sync::mpsc::Sender<SessionCommand>;
