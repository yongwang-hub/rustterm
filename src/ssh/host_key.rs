use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use russh::keys::ssh_key::{HashAlg, PublicKey};
use russh::keys::{PublicKeyOrCertificate, known_hosts};
use tokio::sync::oneshot;

use crate::error::{AppError, AppResult};
use crate::model::{HostKeyDecision, HostKeyPrompt, SessionId};

type PendingDecisions = Arc<Mutex<HashMap<SessionId, oneshot::Sender<HostKeyDecision>>>>;

#[derive(Clone, Default)]
pub struct HostKeyDecisionRegistry {
    pending: PendingDecisions,
}

impl HostKeyDecisionRegistry {
    pub fn complete(&self, session_id: SessionId, decision: HostKeyDecision) -> bool {
        let sender = self
            .pending
            .lock()
            .ok()
            .and_then(|mut pending| pending.remove(&session_id));
        match sender {
            Some(sender) => sender.send(decision).is_ok(),
            None => false,
        }
    }

    fn register(
        &self,
        session_id: SessionId,
        sender: oneshot::Sender<HostKeyDecision>,
    ) -> AppResult<()> {
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| AppError::Ssh("主机密钥等待状态已损坏".into()))?;
        if let Some(previous) = pending.insert(session_id, sender) {
            let _ = previous.send(HostKeyDecision::Reject);
        }
        Ok(())
    }

    fn remove(&self, session_id: SessionId) {
        if let Ok(mut pending) = self.pending.lock() {
            pending.remove(&session_id);
        }
    }
}

#[derive(Clone)]
pub struct HostKeyBroker {
    session_id: SessionId,
    host: String,
    port: u16,
    prompt_sender: tokio::sync::mpsc::Sender<HostKeyPrompt>,
    decisions: HostKeyDecisionRegistry,
}

impl HostKeyBroker {
    pub fn new(
        session_id: SessionId,
        host: String,
        port: u16,
        prompt_sender: tokio::sync::mpsc::Sender<HostKeyPrompt>,
        decisions: HostKeyDecisionRegistry,
    ) -> Self {
        Self {
            session_id,
            host,
            port,
            prompt_sender,
            decisions,
        }
    }

    pub async fn check(&self, presented: &PublicKeyOrCertificate) -> Result<bool, russh::Error> {
        let key = presented.public_key();
        let path = known_hosts_path()
            .map_err(|error| russh::Error::IO(std::io::Error::other(error.to_string())))?;

        let (changed, changed_line) =
            match known_hosts::check_known_hosts_path(&self.host, self.port, &key, &path) {
                Ok(trusted) if trusted => return Ok(true),
                Ok(_) => (false, None),
                Err(russh::keys::Error::KeyChanged { line }) => (true, Some(line)),
                Err(error) => {
                    return Err(russh::Error::IO(std::io::Error::other(error.to_string())));
                }
            };

        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        let prompt = HostKeyPrompt {
            session_id: self.session_id,
            host: self.host.clone(),
            port: self.port,
            fingerprint,
            changed,
        };

        let (sender, receiver) = oneshot::channel();
        self.decisions
            .register(self.session_id, sender)
            .map_err(|error| russh::Error::IO(std::io::Error::other(error.to_string())))?;

        if self.prompt_sender.send(prompt).await.is_err() {
            self.decisions.remove(self.session_id);
            return Ok(false);
        }

        let decision = receiver.await.unwrap_or(HostKeyDecision::Reject);
        self.decisions.remove(self.session_id);
        if decision == HostKeyDecision::Reject {
            return Ok(false);
        }

        if decision == HostKeyDecision::TrustAlways {
            if let Err(error) = remember_key(&self.host, self.port, &key, &path, changed_line) {
                log::warn!("保存主机密钥失败：{error}");
                return Err(russh::Error::IO(std::io::Error::other(format!(
                    "无法保存主机密钥：{error}"
                ))));
            }
        }

        Ok(true)
    }
}

fn known_hosts_path() -> AppResult<PathBuf> {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .ok_or_else(|| AppError::Ssh("无法定位用户目录以读取 known_hosts".into()))?;
    Ok(home.join(".ssh").join("known_hosts"))
}

fn remember_key(
    host: &str,
    port: u16,
    key: &PublicKey,
    path: &PathBuf,
    changed_line: Option<usize>,
) -> AppResult<()> {
    if let Some(line_number) = changed_line {
        replace_changed_key(host, port, key, path, line_number)?;
    } else {
        known_hosts::learn_known_hosts_path(host, port, key, path)
            .map_err(|error| AppError::Ssh(error.to_string()))?;
    }
    Ok(())
}

fn replace_changed_key(
    host: &str,
    port: u16,
    key: &PublicKey,
    path: &PathBuf,
    line_number: usize,
) -> AppResult<()> {
    let content = std::fs::read_to_string(path)?;
    let host_pattern = if port == 22 {
        host.to_owned()
    } else {
        format!("[{host}]:{port}")
    };
    let replacement = format!(
        "{host_pattern} {}",
        key.to_openssh().map_err(|e| AppError::Ssh(e.to_string()))?
    );
    let output = replace_physical_line(&content, line_number, &replacement)?;

    let backup = path.with_file_name("known_hosts.rustterm.bak");
    std::fs::copy(path, &backup)?;
    let temporary = path.with_file_name("known_hosts.rustterm.tmp");
    std::fs::write(&temporary, output)?;
    // Rust 在 Windows 上使用带替换语义的 MoveFileExW，可直接覆盖已有文件；
    // 若重命名失败，原 known_hosts 仍保留，备份也已生成。
    std::fs::rename(&temporary, path)?;

    Ok(())
}

fn replace_physical_line(
    content: &str,
    line_number: usize,
    replacement: &str,
) -> AppResult<String> {
    if line_number == 0 {
        return Err(AppError::Ssh("主机密钥行号无效".into()));
    }

    let mut output = String::with_capacity(content.len() + replacement.len());
    let mut replaced = false;
    for (index, line) in content.split_inclusive('\n').enumerate() {
        if index + 1 == line_number {
            let newline = if line.ends_with("\r\n") {
                "\r\n"
            } else if line.ends_with('\n') {
                "\n"
            } else {
                ""
            };
            output.push_str(replacement);
            output.push_str(newline);
            replaced = true;
        } else {
            output.push_str(line);
        }
    }

    if !replaced {
        return Err(AppError::Ssh(format!(
            "known_hosts 中不存在第 {line_number} 行，未更新主机密钥"
        )));
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::replace_physical_line;

    #[test]
    fn replaces_only_the_physical_line_and_preserves_crlf() {
        let content = "# comment\r\n\r\nother ssh-ed25519 AAAA\r\ntarget ssh-ed25519 BBBB\r\nlast ssh-ed25519 CCCC";
        let output = replace_physical_line(content, 4, "target ssh-ed25519 NEW").unwrap();
        assert_eq!(
            output,
            "# comment\r\n\r\nother ssh-ed25519 AAAA\r\ntarget ssh-ed25519 NEW\r\nlast ssh-ed25519 CCCC"
        );
    }

    #[test]
    fn rejects_a_missing_physical_line() {
        assert!(replace_physical_line("only\n", 3, "new").is_err());
        assert!(replace_physical_line("only\n", 0, "new").is_err());
    }
}
