use thiserror::Error;

#[derive(Debug, Error)]
pub enum AppError {
    #[error("输入无效：{0}")]
    InvalidInput(String),
    #[error("SSH 错误：{0}")]
    Ssh(String),
    #[error("终端错误：{0}")]
    Terminal(String),
    #[error("配置错误：{0}")]
    Config(String),
    #[error("SFTP 错误：{0}")]
    Sftp(String),
    #[error("端口转发错误：{0}")]
    Forward(String),
    #[error("IO 错误：{0}")]
    Io(#[from] std::io::Error),
}

pub type AppResult<T> = Result<T, AppError>;
