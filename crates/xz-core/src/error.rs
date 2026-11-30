use thiserror::Error;

/// 统一错误类型。对外暴露 `Result<T>` 别名，避免各层各造一套错误枚举。
#[derive(Debug, Error)]
pub enum Error {
    #[error("配置错误: {0}")]
    Config(String),
    #[error("协议错误: {0}")]
    Protocol(String),
    #[error("provider 错误({provider}): {source}")]
    Provider {
        provider: &'static str,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("I/O 错误: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;
