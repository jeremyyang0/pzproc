use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// 子进程输出流来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamKind {
    Stdout,
    Stderr,
}

/// 子进程结束汇总报告。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitReport {
    pub pid: Option<u32>,
    pub exit_code: Option<i32>,
    pub cancelled: bool,
    pub timed_out: bool,
    pub idle_timed_out: bool,
    pub duration_ms: u64,
}

impl ExitReport {
    /// 正常执行完成且退出码为 0。
    pub fn is_success(&self) -> bool {
        !self.cancelled && !self.timed_out && !self.idle_timed_out && self.exit_code == Some(0)
    }
}

/// 流式事件协议（可供 Rust 回调消费，也可直接序列化为 NDJSON 输出）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProcessEvent {
    Started {
        pid: u32,
        timestamp: DateTime<Utc>,
    },
    Output {
        stream: StreamKind,
        data: String,
        timestamp: DateTime<Utc>,
    },
    Exited {
        report: ExitReport,
        timestamp: DateTime<Utc>,
    },
}
