use std::path::Path;
use std::time::Duration;

use russh_sftp::client::SftpSession;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::error::{AppError, AppResult};
use crate::ssh::client::SshHandle;

const SFTP_TIMEOUT: Duration = Duration::from_secs(20);
const COPY_BUFFER_SIZE: usize = 32 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub permissions: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteListing {
    pub path: String,
    pub entries: Vec<RemoteEntry>,
}

async fn open_sftp(handle: &SshHandle) -> AppResult<SftpSession> {
    let channel = tokio::time::timeout(SFTP_TIMEOUT, handle.channel_open_session())
        .await
        .map_err(|_| AppError::Sftp("打开 SFTP 通道超时".into()))?
        .map_err(|error| AppError::Sftp(format!("打开 SFTP 通道失败：{error}")))?;
    tokio::time::timeout(SFTP_TIMEOUT, channel.request_subsystem(true, "sftp"))
        .await
        .map_err(|_| AppError::Sftp("请求 SFTP 子系统超时".into()))?
        .map_err(|error| AppError::Sftp(format!("请求 SFTP 子系统失败：{error}")))?;
    let stream = channel.into_stream();
    let config = russh_sftp::client::Config {
        max_concurrent_writes: 1,
        ..russh_sftp::client::Config::default()
    };
    tokio::time::timeout(SFTP_TIMEOUT, SftpSession::new_with_config(stream, config))
        .await
        .map_err(|_| AppError::Sftp("初始化 SFTP 会话超时".into()))?
        .map_err(|error| AppError::Sftp(format!("初始化 SFTP 会话失败：{error}")))
}

async fn timeout_sftp<T, E, F>(future: F, message: &str) -> AppResult<T>
where
    F: std::future::Future<Output = Result<T, E>>,
    E: std::fmt::Display,
{
    tokio::time::timeout(SFTP_TIMEOUT, future)
        .await
        .map_err(|_| AppError::Sftp(message.to_owned()))?
        .map_err(|error| AppError::Sftp(format!("{message}：{error}")))
}

pub async fn list_dir(handle: &SshHandle, path: &str) -> AppResult<RemoteListing> {
    let sftp = open_sftp(handle).await?;
    let path = if path.trim().is_empty() { "." } else { path };
    let canonical = timeout_sftp(sftp.canonicalize(path), "获取远程目录绝对路径失败").await?;
    let read_dir = timeout_sftp(sftp.read_dir(&canonical), "读取远程目录失败").await?;
    let mut entries = Vec::new();

    for entry in read_dir {
        let metadata = entry.metadata();
        let name = entry.file_name();
        if name == "." || name == ".." || name.contains('\0') {
            continue;
        }
        let path = entry.path();
        entries.push(RemoteEntry {
            name,
            path,
            is_dir: metadata.is_dir(),
            size: metadata.size.unwrap_or(0),
            permissions: metadata.permissions.unwrap_or(0),
        });
    }
    entries.sort_by(|left, right| match (left.is_dir, right.is_dir) {
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        _ => left.name.to_lowercase().cmp(&right.name.to_lowercase()),
    });
    let _ = sftp.close().await;
    Ok(RemoteListing {
        path: canonical,
        entries,
    })
}

pub fn parent_remote(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "/" || trimmed == "." {
        return None;
    }
    match trimmed.rsplit_once('/') {
        Some((prefix, _)) if prefix.is_empty() => Some("/".into()),
        Some((prefix, _)) => Some(prefix.into()),
        None => Some(".".into()),
    }
}

pub fn join_remote(parent: &str, name: &str) -> String {
    if parent.ends_with('/') {
        format!("{parent}{name}")
    } else {
        format!("{parent}/{name}")
    }
}

pub fn remote_file_name(path: &str) -> &str {
    path.rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(path)
}

pub async fn download<F>(
    handle: &SshHandle,
    remote_path: &str,
    local_path: &Path,
    mut on_progress: F,
) -> AppResult<u64>
where
    F: FnMut(u64) + Send,
{
    let sftp = open_sftp(handle).await?;
    let metadata = timeout_sftp(sftp.metadata(remote_path), "读取远程文件信息失败").await?;
    if metadata.is_dir() {
        return Err(AppError::Sftp("暂不支持下载整个目录".into()));
    }
    let total = metadata.size.unwrap_or(0);
    let mut remote_file = timeout_sftp(sftp.open(remote_path), "打开远程文件失败").await?;
    let mut local_file = tokio::fs::File::create(local_path).await?;
    let mut buffer = vec![0_u8; COPY_BUFFER_SIZE];
    let mut transferred = 0_u64;

    loop {
        let count = remote_file
            .read(&mut buffer)
            .await
            .map_err(|error| AppError::Sftp(format!("读取远程文件失败：{error}")))?;
        if count == 0 {
            break;
        }
        local_file.write_all(&buffer[..count]).await?;
        transferred = transferred.saturating_add(count as u64);
        on_progress(transferred);
    }
    local_file.flush().await?;
    local_file.sync_all().await?;
    let _ = remote_file.close().await;
    let _ = sftp.close().await;
    if total > 0 && transferred != total {
        return Err(AppError::Sftp(format!(
            "下载长度不完整：已接收 {transferred} / {total} 字节"
        )));
    }
    Ok(transferred)
}

pub async fn upload<F>(
    handle: &SshHandle,
    local_path: &Path,
    remote_path: &str,
    on_progress: F,
) -> AppResult<u64>
where
    F: FnMut(u64) + Send,
{
    upload_inner(handle, local_path, remote_path, None, on_progress).await
}

pub async fn upload_cancellable<F>(
    handle: &SshHandle,
    local_path: &Path,
    remote_path: &str,
    cancel: &std::sync::atomic::AtomicBool,
    on_progress: F,
) -> AppResult<u64>
where
    F: FnMut(u64) + Send,
{
    upload_inner(handle, local_path, remote_path, Some(cancel), on_progress).await
}

async fn upload_inner<F>(
    handle: &SshHandle,
    local_path: &Path,
    remote_path: &str,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    mut on_progress: F,
) -> AppResult<u64>
where
    F: FnMut(u64) + Send,
{
    let metadata = tokio::fs::metadata(local_path).await?;
    if !metadata.is_file() {
        return Err(AppError::Sftp("请选择一个本地文件".into()));
    }
    log::info!(
        "开始上传到 {remote_path}，本地文件大小={} 字节",
        metadata.len()
    );
    let sftp = open_sftp(handle).await?;
    let mut local_file = tokio::fs::File::open(local_path).await?;
    let flags = russh_sftp::protocol::OpenFlags::CREATE
        | russh_sftp::protocol::OpenFlags::EXCLUDE
        | russh_sftp::protocol::OpenFlags::WRITE;
    let mut remote_file = timeout_sftp(
        sftp.open_with_flags(remote_path, flags),
        "创建远程文件失败（同名文件不会被覆盖）",
    )
    .await?;
    let mut buffer = vec![0_u8; COPY_BUFFER_SIZE];
    let mut transferred = 0_u64;

    let result: AppResult<()> = async {
        loop {
            if cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed)) {
                return Err(AppError::Cancelled);
            }
            let count = local_file.read(&mut buffer).await?;
            if count == 0 {
                break;
            }
            remote_file.write_all(&buffer[..count]).await.map_err(|error| {
                AppError::Sftp(format!(
                    "写入远程文件失败（已提交 {transferred} 字节）：{error}；请检查服务器磁盘空间、inode、账户配额和目录写权限"
                ))
            })?;
            transferred = transferred.saturating_add(count as u64);
            on_progress(transferred);
        }
        remote_file
            .flush()
            .await
            .map_err(|error| AppError::Sftp(format!("刷新远程文件失败：{error}")))?;
        Ok(())
    }
    .await;

    let _ = remote_file.close().await;
    if let Err(error) = result {
        log::warn!("上传未完成，清理本次新建的远程文件 {remote_path}：{error}");
        if let Err(cleanup_error) = sftp.remove_file(remote_path).await {
            log::warn!("清理未完成远程文件失败：{cleanup_error}");
        }
        let _ = sftp.close().await;
        return Err(error);
    }
    let _ = sftp.close().await;
    Ok(transferred)
}

pub fn default_upload_remote_path(directory: &str, local_path: &Path) -> AppResult<String> {
    let name = local_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| AppError::Sftp("本地文件名不是有效的 UTF-8".into()))?;
    Ok(join_remote(directory, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_paths_use_forward_slashes() {
        assert_eq!(join_remote("/home/test", "a.txt"), "/home/test/a.txt");
        assert_eq!(join_remote("/", "a.txt"), "/a.txt");
        assert_eq!(
            parent_remote("/home/test/a.txt").as_deref(),
            Some("/home/test")
        );
        assert_eq!(parent_remote("/a.txt").as_deref(), Some("/"));
        assert_eq!(parent_remote("/"), None);
        assert_eq!(remote_file_name("/home/a.txt"), "a.txt");
    }
}
