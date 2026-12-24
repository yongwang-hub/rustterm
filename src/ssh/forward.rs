use std::collections::HashMap;
use std::sync::Arc;

use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::RwLock;
use tokio::task::JoinHandle;

use crate::error::{AppError, AppResult};
use crate::model::{ForwardKind, ForwardRule};
use crate::ssh::client::SshHandle;

#[derive(Clone, Default)]
pub struct RemoteForwards {
    targets: Arc<RwLock<HashMap<u16, String>>>,
}

impl RemoteForwards {
    pub async fn set(&self, port: u16, target: String) {
        self.targets.write().await.insert(port, target);
    }

    pub async fn clear(&self) {
        self.targets.write().await.clear();
    }

    pub async fn target(&self, port: u16) -> Option<String> {
        self.targets.read().await.get(&port).cloned()
    }
}

pub struct ForwardRuntime {
    tasks: Vec<RunningForward>,
    remote: RemoteForwards,
}

struct RunningForward {
    kind: ForwardKind,
    listen_host: String,
    listen_port: u16,
    task: JoinHandle<()>,
}

impl ForwardRuntime {
    pub fn new(remote: RemoteForwards) -> Self {
        Self {
            tasks: Vec::new(),
            remote,
        }
    }

    pub async fn start_all(
        &mut self,
        handle: &Arc<SshHandle>,
        rules: &[ForwardRule],
    ) -> Vec<(String, Option<String>)> {
        self.stop_all(handle).await;
        let mut results = Vec::new();
        for rule in rules {
            let result = match rule.kind {
                ForwardKind::Local => start_local(handle.clone(), rule).await.map(|task| {
                    self.tasks.push(RunningForward {
                        kind: rule.kind,
                        listen_host: rule.listen_host.clone(),
                        listen_port: rule.listen_port,
                        task,
                    });
                    None
                }),
                ForwardKind::Remote => start_remote(handle.clone(), rule, self.remote.clone())
                    .await
                    .map(|(task, actual_port)| {
                        self.tasks.push(RunningForward {
                            kind: rule.kind,
                            listen_host: rule.listen_host.clone(),
                            listen_port: actual_port,
                            task,
                        });
                        Some(format!("远程监听端口：{actual_port}"))
                    }),
            };
            if let Err(error) = result {
                results.push((rule.id.clone(), Some(error.to_string())));
            }
        }
        results
    }

    pub async fn stop_all(&mut self, handle: &SshHandle) {
        for running in self.tasks.drain(..) {
            running.task.abort();
            if running.kind == ForwardKind::Remote {
                let _ = handle
                    .cancel_tcpip_forward(&running.listen_host, u32::from(running.listen_port))
                    .await;
            }
        }
        self.remote.clear().await;
    }
}

async fn start_local(handle: Arc<SshHandle>, rule: &ForwardRule) -> AppResult<JoinHandle<()>> {
    let address = format!("{}:{}", rule.listen_host, rule.listen_port);
    let listener = TcpListener::bind(&address)
        .await
        .map_err(|error| AppError::Forward(format!("本地转发无法监听 {address}：{error}")))?;
    let target_host = rule.target_host.clone();
    let target_port = u32::from(rule.target_port);
    let task = tokio::spawn(async move {
        loop {
            let (stream, originator) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(error) => {
                    log::warn!("本地转发接受连接失败：{error}");
                    continue;
                }
            };
            let handle = handle.clone();
            let host = target_host.clone();
            tokio::spawn(async move {
                let originator_port = originator.port() as u32;
                let channel = match handle
                    .channel_open_direct_tcpip(
                        host.clone(),
                        target_port,
                        originator.ip().to_string(),
                        originator_port,
                    )
                    .await
                {
                    Ok(channel) => channel,
                    Err(error) => {
                        log::debug!("打开转发通道 {host}:{target_port} 失败：{error}");
                        return;
                    }
                };
                if let Err(error) = relay_local(stream, channel).await {
                    log::debug!("本地转发连接结束：{error}");
                }
            });
        }
    });
    Ok(task)
}

async fn start_remote(
    handle: Arc<SshHandle>,
    rule: &ForwardRule,
    remote: RemoteForwards,
) -> AppResult<(JoinHandle<()>, u16)> {
    let requested_port = u32::from(rule.listen_port);
    let response_port = handle
        .tcpip_forward(rule.listen_host.clone(), requested_port)
        .await
        .map_err(|error| {
            AppError::Forward(format!(
                "远程转发 {}:{} 请求失败：{error}",
                rule.listen_host, rule.listen_port
            ))
        })?;
    let actual_port = if requested_port == 0 {
        u16::try_from(response_port).map_err(|_| {
            AppError::Forward(format!("服务器返回了无效的远程监听端口：{response_port}"))
        })?
    } else {
        rule.listen_port
    };
    if actual_port == 0 {
        return Err(AppError::Forward(
            "服务器未返回动态远程转发的实际监听端口".into(),
        ));
    }
    remote
        .set(
            actual_port,
            format!("{}:{}", rule.target_host, rule.target_port),
        )
        .await;
    Ok((
        tokio::spawn(async move { std::future::pending::<()>().await }),
        actual_port,
    ))
}

pub async fn relay_local(
    mut tcp: TcpStream,
    ssh: russh::Channel<russh::client::Msg>,
) -> std::io::Result<()> {
    let mut ssh_stream = ssh.into_stream();
    let result = copy_bidirectional(&mut tcp, &mut ssh_stream).await;
    result.map(|_| ())
}

pub async fn relay_remote(
    ssh: russh::Channel<russh::client::Msg>,
    target: String,
) -> std::io::Result<()> {
    let (host, port) = target
        .rsplit_once(':')
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "无效的转发目标"))?;
    let port = port
        .parse::<u16>()
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "无效的转发端口"))?;
    let mut tcp = TcpStream::connect((host, port)).await?;
    let mut ssh_stream = ssh.into_stream();
    let result = copy_bidirectional(&mut tcp, &mut ssh_stream).await;
    result.map(|_| ())
}
