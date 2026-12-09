use thiserror::Error;

/// `pzproc-core` 统一错误类型。
#[derive(Debug, Error)]
pub enum ProcError {
    #[error("无效的进程执行规格: {0}")]
    InvalidSpec(String),

    #[error("启动子进程失败: {0}")]
    SpawnFailed(String),

    #[error("平台进程管控操作失败: {0}")]
    Platform(String),

    #[error("I/O 错误: {0}")]
    Io(#[from] std::io::Error),
}
