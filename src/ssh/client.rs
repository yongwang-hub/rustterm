use std::sync::Arc;
use std::time::Duration;

use tokio::sync::RwLock;

use russh::Disconnect;
use russh::client::{AuthResult, Config, Handle, Handler};
use russh::keys::{PrivateKeyWithHashAlg, PublicKeyOrCertificate};

use crate::error::{AppError, AppResult};
use crate::model::{AuthMethod, ConnectionSpec, TerminalSize};
use crate::ssh::forward::RemoteForwards;
use crate::ssh::host_key::HostKeyBroker;

pub struct ClientHandler {
    broker: HostKeyBroker,
    pub remote_forwards: RemoteForwards,
}

impl ClientHandler {
    pub fn new(broker: HostKeyBroker, remote_forwards: RemoteForwards) -> Self {
        Self {
            broker,
            remote_forwards,
        }
    }
}

impl Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        self.broker.check(server_public_key).await
    }

    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: russh::Channel<russh::client::Msg>,
        _connected_address: &str,
        connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: russh::client::ChannelOpenHandle,
        _session: &mut russh::client::Session,
    ) -> Result<(), Self::Error> {
        let Some(target) = self.remote_forwards.target(connected_port as u16).await else {
            reply
                .reject(russh::ChannelOpenFailure::AdministrativelyProhibited)
                .await;
            return Ok(());
        };
        reply.accept().await;
        tokio::spawn(async move {
            if let Err(error) = crate::ssh::forward::relay_remote(channel, target).await {
                log::debug!("远程转发连接结束：{error}");
            }
        });
        Ok(())
    }
}

pub type SshHandle = Handle<ClientHandler>;

#[derive(Clone, Default)]
pub struct SharedSsh {
    handle: Arc<RwLock<Option<Arc<SshHandle>>>>,
}

impl SharedSsh {
    pub async fn set(&self, handle: Arc<SshHandle>) {
        *self.handle.write().await = Some(handle);
    }

    pub async fn get(&self) -> Option<Arc<SshHandle>> {
        self.handle.read().await.clone()
    }

    pub async fn clear(&self) {
        *self.handle.write().await = None;
    }
}

pub async fn connect(spec: &ConnectionSpec, handler: ClientHandler) -> AppResult<SshHandle> {
    let mut config = Config::default();
    config.nodelay = true;
    config.keepalive_interval = Some(Duration::from_secs(30));
    config.keepalive_max = 3;
    config.inactivity_timeout = None;
    config.channel_buffer_size = 16;
    let config = Arc::new(config);
    let address = (spec.host.as_str(), spec.port);
    let connect_future = russh::client::connect(config, address, handler);
    let mut handle = tokio::time::timeout(Duration::from_secs(20), connect_future)
        .await
        .map_err(|_| AppError::Ssh("连接超时（20 秒）".into()))?
        .map_err(|error| AppError::Ssh(friendly_ssh_error(error.to_string())))?;

    authenticate(&mut handle, spec).await?;
    Ok(handle)
}

pub async fn authenticate(handle: &mut SshHandle, spec: &ConnectionSpec) -> AppResult<()> {
    let authenticated = match spec.auth {
        AuthMethod::Password => {
            let password = spec.password.as_deref().unwrap_or_default();
            handle
                .authenticate_password(spec.username.clone(), password)
                .await
        }
        AuthMethod::PrivateKey => {
            let path = spec
                .private_key_path
                .as_ref()
                .ok_or_else(|| AppError::InvalidInput("未选择私钥文件".into()))?;
            let passphrase = spec.key_passphrase.as_deref();
            let key = russh::keys::load_secret_key(path, passphrase)
                .map_err(|error| AppError::Ssh(format!("读取私钥失败：{error}")))?;
            let hash_alg = if key.algorithm().is_rsa() {
                handle
                    .best_supported_rsa_hash()
                    .await
                    .map_err(|error| AppError::Ssh(error.to_string()))?
                    .flatten()
            } else {
                None
            };
            let key_with_hash = PrivateKeyWithHashAlg::new(Arc::new(key), hash_alg);
            handle
                .authenticate_publickey(spec.username.clone(), key_with_hash)
                .await
        }
    }
    .map_err(|error| AppError::Ssh(format!("认证失败：{error}")))?;

    match authenticated {
        AuthResult::Success => Ok(()),
        AuthResult::Failure { .. } => Err(AppError::Ssh("用户名、密码或密钥未被服务器接受".into())),
    }
}

pub async fn open_shell(
    handle: &SshHandle,
    size: TerminalSize,
) -> AppResult<russh::Channel<russh::client::Msg>> {
    let channel = handle
        .channel_open_session()
        .await
        .map_err(|error| AppError::Ssh(format!("打开 SSH 通道失败：{error}")))?;
    channel
        .request_pty(
            true,
            "xterm-256color",
            u32::from(size.columns),
            u32::from(size.rows),
            u32::from(size.columns) * u32::from(size.cell_width),
            u32::from(size.rows) * u32::from(size.cell_height),
            &[],
        )
        .await
        .map_err(|error| AppError::Ssh(format!("请求 PTY 失败：{error}")))?;
    channel
        .request_shell(true)
        .await
        .map_err(|error| AppError::Ssh(format!("启动 shell 失败：{error}")))?;
    Ok(channel)
}

pub async fn close(handle: &SshHandle) {
    let _ = handle
        .disconnect(Disconnect::ByApplication, "client closing", "en")
        .await;
}

fn friendly_ssh_error(message: String) -> String {
    if message.contains("UnknownKey") {
        "主机密钥未被信任，连接已拒绝".into()
    } else if message.contains("Connection refused") {
        "服务器拒绝连接，请检查地址和端口".into()
    } else if message.contains("timed out") {
        "连接超时，请检查网络和防火墙".into()
    } else {
        message
    }
}
