use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// 跨平台 Shell 类型枚举。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ShellKind {
    /// Windows 默认使用 cmd，Unix 默认使用 sh。
    #[default]
    Auto,
    Cmd,
    Powershell,
    Bash,
    Sh,
}

/// 命令调用形态：Shell 脚本或直接 argv 启动。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum CommandInput {
    Shell {
        #[serde(default)]
        shell: ShellKind,
        script: String,
    },
    Argv {
        program: String,
        #[serde(default)]
        args: Vec<String>,
    },
}

/// 超时与取消宽限策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeoutPolicy {
    /// 总超时秒数；0 表示不限制总时长。
    #[serde(default)]
    pub total_timeout_secs: u64,
    /// 无输出静默超时秒数；0 表示不启用。
    #[serde(default)]
    pub idle_timeout_secs: u64,
    /// 优雅终止信号后的强杀宽限秒数。
    #[serde(default = "default_graceful_cancel_secs")]
    pub graceful_cancel_secs: u64,
}

fn default_graceful_cancel_secs() -> u64 {
    15
}

impl Default for TimeoutPolicy {
    fn default() -> Self {
        Self {
            total_timeout_secs: 0,
            idle_timeout_secs: 0,
            graceful_cancel_secs: default_graceful_cancel_secs(),
        }
    }
}

impl TimeoutPolicy {
    pub fn total_timeout(&self) -> Option<Duration> {
        (self.total_timeout_secs > 0).then(|| Duration::from_secs(self.total_timeout_secs))
    }

    pub fn idle_timeout(&self) -> Option<Duration> {
        (self.idle_timeout_secs > 0).then(|| Duration::from_secs(self.idle_timeout_secs))
    }

    pub fn graceful_cancel(&self) -> Duration {
        Duration::from_secs(self.graceful_cancel_secs.max(1))
    }
}

/// 单次受控进程运行规格。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunSpec {
    pub command: CommandInput,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub clear_env: bool,
    /// 主进程退出后是否主动清扫同进程树内残余子/孙进程（如被测 GUI 应用），默认 true。
    #[serde(default = "default_cleanup_tree_on_exit")]
    pub cleanup_tree_on_exit: bool,
    #[serde(default)]
    pub timeouts: TimeoutPolicy,
}

fn default_cleanup_tree_on_exit() -> bool {
    true
}

impl RunSpec {
    /// 使用 Shell 命令构造运行规格。
    pub fn shell(shell: ShellKind, script: impl Into<String>) -> Self {
        Self {
            command: CommandInput::Shell {
                shell,
                script: script.into(),
            },
            cwd: None,
            env: HashMap::new(),
            clear_env: false,
            cleanup_tree_on_exit: true,
            timeouts: TimeoutPolicy::default(),
        }
    }

    /// 使用直接程序与参数数组构造运行规格。
    pub fn argv(program: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            command: CommandInput::Argv {
                program: program.into(),
                args,
            },
            cwd: None,
            env: HashMap::new(),
            clear_env: false,
            cleanup_tree_on_exit: true,
            timeouts: TimeoutPolicy::default(),
        }
    }

    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    pub fn with_timeouts(mut self, timeouts: TimeoutPolicy) -> Self {
        self.timeouts = timeouts;
        self
    }
}
