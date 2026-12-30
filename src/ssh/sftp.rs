use std::path::Path;
use std::time::Duration;

use russh_sftp::client::SftpSession;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::error::{AppError, AppResult};
use crate::ssh::client::SshHandle;

const SFTP_TIMEOUT: Duration = Duration::from_secs(20);
const COPY_BUFFER_SIZE: usize = 32 * 1024;
const SHELL_DIR_TIMEOUT: Duration = Duration::from_secs(3);
const SHELL_DIR_COMMAND: &str = r#"p=$PPID; kids=$(cat /proc/$p/task/$p/children 2>/dev/null); [ -z "$kids" ] && kids=$(ps -o pid= --ppid "$p" 2>/dev/null); for c in $kids; do if [ "$c" != "$$" ]; then case "$(readlink /proc/$c/fd/0 2>/dev/null)" in /dev/pts/*|/dev/tty*) readlink /proc/$c/cwd 2>/dev/null; break;; esac; fi; done"#;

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
    login_user: &str,
    on_progress: F,
) -> AppResult<u64>
where
    F: FnMut(u64) + Send,
{
    upload_inner(
        handle,
        local_path,
        remote_path,
        login_user,
        None,
        on_progress,
    )
    .await
}

pub async fn upload_cancellable<F>(
    handle: &SshHandle,
    local_path: &Path,
    remote_path: &str,
    login_user: &str,
    cancel: &std::sync::atomic::AtomicBool,
    on_progress: F,
) -> AppResult<u64>
where
    F: FnMut(u64) + Send,
{
    upload_inner(
        handle,
        local_path,
        remote_path,
        login_user,
        Some(cancel),
        on_progress,
    )
    .await
}

async fn upload_inner<F>(
    handle: &SshHandle,
    local_path: &Path,
    remote_path: &str,
    login_user: &str,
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
    let mut remote_file =
        match tokio::time::timeout(SFTP_TIMEOUT, sftp.open_with_flags(remote_path, flags)).await {
            Err(_) => return Err(AppError::Sftp(format!("创建远程文件超时：{remote_path}"))),
            Ok(Ok(file)) => file,
            Ok(Err(error)) => {
                return Err(classify_open_error(&sftp, &error, remote_path, login_user).await);
            }
        };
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

/// 通过独立的 exec 通道查询交互式 shell 进程的当前工作目录。
/// 失败时返回 None，由调用方回退到 SFTP 主目录。
pub async fn shell_working_directory(handle: &SshHandle) -> Option<String> {
    match tokio::time::timeout(SHELL_DIR_TIMEOUT, query_shell_working_directory(handle)).await {
        Ok(result) => result,
        Err(_) => {
            log::warn!("查询终端当前目录超时，回退到服务器主目录");
            None
        }
    }
}

async fn query_shell_working_directory(handle: &SshHandle) -> Option<String> {
    let mut channel = handle.channel_open_session().await.ok()?;
    channel.exec(true, SHELL_DIR_COMMAND).await.ok()?;
    let mut output = Vec::new();
    loop {
        match channel.wait().await {
            Some(russh::ChannelMsg::Data { data }) => {
                output.extend_from_slice(&data);
                if output.len() > 4096 {
                    break;
                }
            }
            Some(russh::ChannelMsg::Eof | russh::ChannelMsg::Close) | None => break,
            Some(_) => {}
        }
    }
    let _ = channel.close().await;
    let parsed = parse_shell_directory(&String::from_utf8_lossy(&output));
    match &parsed {
        Some(path) => log::info!("终端当前目录：{path}"),
        None => log::warn!("未能获取终端当前目录，回退到服务器主目录"),
    }
    parsed
}

fn parse_shell_directory(output: &str) -> Option<String> {
    let path = output.trim();
    if path.starts_with('/')
        && !path.contains('\n')
        && !path.contains('\0')
        && !path.ends_with(" (deleted)")
    {
        Some(path.to_owned())
    } else {
        None
    }
}

async fn classify_open_error(
    sftp: &SftpSession,
    error: &russh_sftp::client::error::Error,
    remote_path: &str,
    login_user: &str,
) -> AppError {
    use russh_sftp::client::error::Error as SftpError;
    use russh_sftp::protocol::StatusCode;

    if let SftpError::Status(status) = error {
        match status.status_code {
            StatusCode::PermissionDenied => {
                return AppError::Sftp(format!(
                    "没有写入权限，无法创建 {remote_path}：当前 SFTP 身份为 {login_user}（切换 shell 用户不会改变 SFTP 身份），请上传到该用户有写权限的目录，或上传后使用 sudo 移动"
                ));
            }
            StatusCode::NoSuchFile => {
                return AppError::Sftp(format!("目标目录不存在，无法创建 {remote_path}"));
            }
            _ => {}
        }
    }
    let exists = tokio::time::timeout(SFTP_TIMEOUT, sftp.try_exists(remote_path))
        .await
        .is_ok_and(|result| matches!(result, Ok(true)));
    if exists {
        return AppError::Sftp(format!("目标文件已存在：{remote_path}（同名文件不会覆盖）"));
    }
    AppError::Sftp(format!("创建远程文件失败 {remote_path}：{error}"))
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

    #[test]
    fn shell_directory_output_is_validated() {
        assert_eq!(
            parse_shell_directory("/home/jyd\n").as_deref(),
            Some("/home/jyd")
        );
        assert_eq!(
            parse_shell_directory("/home/my dir\r\n").as_deref(),
            Some("/home/my dir")
        );
        assert_eq!(parse_shell_directory(""), None);
        assert_eq!(parse_shell_directory(".\n"), None);
        assert_eq!(
            parse_shell_directory("bash: /proc: Permission denied\n"),
            None
        );
        assert_eq!(parse_shell_directory("/home/gone (deleted)\n"), None);
    }
}
