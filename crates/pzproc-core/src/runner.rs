use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::{mpsc, watch};
use tracing::{debug, warn};

#[cfg(windows)]
use crate::config::CommandInput;
use crate::config::RunSpec;
use crate::decoder::SmartDecoder;
use crate::error::ProcError;
use crate::event::{ExitReport, ProcessEvent, StreamKind};
use crate::platform;
#[cfg(windows)]
use crate::shell::is_windows_cmd_shell;
use crate::shell::resolve_command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CancelState {
    Running,
    Graceful,
    Force,
}

/// 可克隆的取消控制句柄，支持从外部任务随时优雅终止或立即强杀运行中的子进程树。
#[derive(Debug, Clone)]
pub struct CancelHandle {
    tx: watch::Sender<CancelState>,
}

impl CancelHandle {
    pub fn new() -> (Self, CancelSignal) {
        let (tx, rx) = watch::channel(CancelState::Running);
        (Self { tx }, CancelSignal { rx })
    }

    /// 触发优雅取消信号（先发送 `CTRL_BREAK` / `SIGINT+SIGTERM`，宽限超时后再强杀进程树；幂等）。
    pub fn cancel(&self) {
        let _ = self.tx.send_if_modified(|state| {
            if *state == CancelState::Running {
                *state = CancelState::Graceful;
                true
            } else {
                false
            }
        });
    }

    /// 立即强制终止整棵子进程树（跳过优雅等待窗口；幂等，也可升级已触发的优雅取消）。
    pub fn force_kill(&self) {
        let _ = self.tx.send_if_modified(|state| {
            if *state != CancelState::Force {
                *state = CancelState::Force;
                true
            } else {
                false
            }
        });
    }

    pub fn is_cancelled(&self) -> bool {
        *self.tx.borrow() != CancelState::Running
    }
}

/// 供 `ProcessRunner` 内部监听的取消信号接收端。
#[derive(Debug, Clone)]
pub struct CancelSignal {
    rx: watch::Receiver<CancelState>,
}

impl CancelSignal {
    async fn wait_cancelled(&mut self) -> CancelState {
        let cur = *self.rx.borrow();
        if cur != CancelState::Running {
            return cur;
        }
        while self.rx.changed().await.is_ok() {
            let cur = *self.rx.borrow();
            if cur != CancelState::Running {
                return cur;
            }
        }
        // 发送端全部释放后永不触发取消，挂起即可。
        std::future::pending::<CancelState>().await
    }

    async fn wait_force_kill(&mut self) {
        if *self.rx.borrow() == CancelState::Force {
            return;
        }
        while self.rx.changed().await.is_ok() {
            if *self.rx.borrow() == CancelState::Force {
                return;
            }
        }
        std::future::pending::<()>().await;
    }

    pub async fn cancelled(&mut self) {
        let _ = self.wait_cancelled().await;
    }
}

/// 受控跨平台进程执行器。
#[derive(Debug, Default, Clone)]
pub struct ProcessRunner;

impl ProcessRunner {
    pub fn new() -> Self {
        Self
    }

    /// 按 `RunSpec` 启动并全程监管子进程树，实时向 `events` 通道推送事件并返回汇总 `ExitReport`。
    pub async fn run(
        &self,
        spec: &RunSpec,
        mut cancel: CancelSignal,
        events: Option<mpsc::Sender<ProcessEvent>>,
    ) -> Result<ExitReport, ProcError> {
        let resolved = resolve_command(&spec.command)?;
        let started_instant = Instant::now();

        let mut cmd = Command::new(&resolved.program);
        #[cfg(windows)]
        {
            if let CommandInput::Shell { shell, script } = &spec.command {
                if is_windows_cmd_shell(*shell) {
                    // Windows cmd.exe 不识别 MSVCRT 的 `\"` 转义；使用 `/S /C "<script>"` 原样保留内部全部引号。
                    cmd.raw_arg("/S");
                    cmd.raw_arg("/C");
                    cmd.raw_arg(format!("\"{script}\""));
                } else {
                    cmd.args(&resolved.args);
                }
            } else {
                cmd.args(&resolved.args);
            }
        }
        #[cfg(not(windows))]
        {
            cmd.args(&resolved.args);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        if let Some(cwd) = &spec.cwd {
            cmd.current_dir(cwd);
        }
        if spec.clear_env {
            cmd.env_clear();
        }
        if !spec.env.is_empty() {
            cmd.envs(&spec.env);
        }

        platform::configure_command(&mut cmd);

        let mut child = cmd
            .spawn()
            .map_err(|e| ProcError::SpawnFailed(format!("{}: {e}", resolved.program)))?;
        let pid = child.id();
        let guard = platform::attach_guard(&child)?;

        debug!(program = %resolved.program, ?pid, "子进程已启动");
        if let (Some(pid_val), Some(tx)) = (pid, events.as_ref()) {
            let _ = tx
                .send(ProcessEvent::Started {
                    pid: pid_val,
                    timestamp: Utc::now(),
                })
                .await;
        }

        let last_activity_ms = Arc::new(AtomicU64::new(0));
        let stdout_task = child.stdout.take().map(|reader| {
            tokio::spawn(pump_stream(
                reader,
                StreamKind::Stdout,
                started_instant,
                Arc::clone(&last_activity_ms),
                events.clone(),
            ))
        });
        let stderr_task = child.stderr.take().map(|reader| {
            tokio::spawn(pump_stream(
                reader,
                StreamKind::Stderr,
                started_instant,
                Arc::clone(&last_activity_ms),
                events.clone(),
            ))
        });

        let total_deadline = spec.timeouts.total_timeout();
        let idle_timeout = spec.timeouts.idle_timeout();
        let graceful_window = spec.timeouts.graceful_cancel();

        let mut cancelled = false;
        let mut force_kill_now = false;
        let mut timed_out = false;
        let mut idle_timed_out = false;

        let exit_status = tokio::select! {
            status = child.wait() => {
                Some(status?)
            }
            mode = cancel.wait_cancelled() => {
                cancelled = true;
                force_kill_now = mode == CancelState::Force;
                None
            }
            _ = wait_optional_timeout(total_deadline) => {
                timed_out = true;
                None
            }
            _ = wait_idle_timeout(idle_timeout, started_instant, Arc::clone(&last_activity_ms)) => {
                idle_timed_out = true;
                None
            }
        };

        let final_status = match exit_status {
            Some(status) => {
                // 主进程退出后，先主动清扫同 Job Object / 进程组下可能残留的脱离控制台/GUI 孙进程，
                // 避免残余子进程继续持有继承的 stdout/stderr 管道或污染下一批测试。
                if spec.cleanup_tree_on_exit {
                    let _ = guard.force_kill_tree();
                }
                Some(status)
            }
            None => {
                let graceful_exit = if force_kill_now {
                    None
                } else {
                    debug!(?pid, cancelled, timed_out, idle_timed_out, "触发优雅终止子进程树");
                    guard.graceful_stop();
                    tokio::select! {
                        res = tokio::time::timeout(graceful_window, child.wait()) => {
                            match res {
                                Ok(wait_res) => Some(wait_res?),
                                Err(_) => None,
                            }
                        }
                        _ = cancel.wait_force_kill() => {
                            debug!(?pid, "优雅等待期间收到立即强杀指令");
                            None
                        }
                    }
                };
                match graceful_exit {
                    Some(status) => {
                        if spec.cleanup_tree_on_exit {
                            let _ = guard.force_kill_tree();
                        }
                        Some(status)
                    }
                    None => {
                        warn!(?pid, force_kill_now, "强制回收整棵子进程树");
                        if let Err(err) = guard.force_kill_tree() {
                            warn!(?pid, %err, "平台进程树强杀返回警告，继续尝试 child.kill()");
                        }
                        let _ = child.kill().await;
                        match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
                            Ok(Ok(s)) => Some(s),
                            _ => None,
                        }
                    }
                }
            }
        };

        // 等待输出管道完整刷出（加保护上限避免孤儿继承句柄永久阻塞）。
        if let Some(handle) = stdout_task {
            let _ = tokio::time::timeout(Duration::from_secs(3), handle).await;
        }
        if let Some(handle) = stderr_task {
            let _ = tokio::time::timeout(Duration::from_secs(3), handle).await;
        }

        let report = ExitReport {
            pid,
            exit_code: final_status.and_then(|s| s.code()),
            cancelled,
            timed_out,
            idle_timed_out,
            duration_ms: started_instant.elapsed().as_millis() as u64,
        };

        if let Some(tx) = events.as_ref() {
            let _ = tx
                .send(ProcessEvent::Exited {
                    report: report.clone(),
                    timestamp: Utc::now(),
                })
                .await;
        }

        Ok(report)
    }
}

async fn pump_stream<R: AsyncRead + Unpin>(
    mut reader: R,
    stream: StreamKind,
    started_instant: Instant,
    last_activity_ms: Arc<AtomicU64>,
    events: Option<mpsc::Sender<ProcessEvent>>,
) {
    let decoder = SmartDecoder::new();
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                let elapsed = started_instant.elapsed().as_millis() as u64;
                last_activity_ms.store(elapsed, Ordering::Relaxed);
                if let Some(tx) = events.as_ref() {
                    let data = decoder.decode(&buf[..n]);
                    if tx
                        .send(ProcessEvent::Output {
                            stream,
                            data,
                            timestamp: Utc::now(),
                        })
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
            Err(_) => break,
        }
    }
}

async fn wait_optional_timeout(limit: Option<Duration>) {
    match limit {
        Some(duration) => tokio::time::sleep(duration).await,
        None => std::future::pending().await,
    }
}

async fn wait_idle_timeout(
    limit: Option<Duration>,
    started_instant: Instant,
    last_activity_ms: Arc<AtomicU64>,
) {
    let Some(limit) = limit else {
        std::future::pending::<()>().await;
        return;
    };
    let limit_ms = limit.as_millis() as u64;
    let poll = Duration::from_millis(250);
    loop {
        tokio::time::sleep(poll).await;
        let now_ms = started_instant.elapsed().as_millis() as u64;
        let last_ms = last_activity_ms.load(Ordering::Relaxed);
        if now_ms.saturating_sub(last_ms) >= limit_ms {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ShellKind, TimeoutPolicy};

    #[tokio::test]
    async fn runs_shell_command_and_streams_output() {
        let runner = ProcessRunner::new();
        let (_cancel_handle, cancel_signal) = CancelHandle::new();
        let (tx, mut rx) = mpsc::channel(64);

        let spec = RunSpec::shell(ShellKind::Auto, "echo hello-pzproc");
        let report = runner.run(&spec, cancel_signal, Some(tx)).await.unwrap();
        assert!(report.is_success());

        let mut collected = String::new();
        while let Some(ev) = rx.recv().await {
            if let ProcessEvent::Output { data, .. } = ev {
                collected.push_str(&data);
            }
        }
        assert!(collected.contains("hello-pzproc"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn preserves_quoted_executable_path_in_windows_cmd() {
        let runner = ProcessRunner::new();
        let (_cancel_handle, cancel_signal) = CancelHandle::new();
        let (tx, mut rx) = mpsc::channel(64);

        let comspec = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_owned());
        let spec = RunSpec::shell(ShellKind::Cmd, format!("\"{comspec}\" /C echo quoted-ok"));
        let report = runner.run(&spec, cancel_signal, Some(tx)).await.unwrap();
        assert!(report.is_success(), "report={report:?}");

        let mut collected = String::new();
        while let Some(ev) = rx.recv().await {
            if let ProcessEvent::Output { data, .. } = ev {
                collected.push_str(&data);
            }
        }
        assert!(collected.contains("quoted-ok"), "collected={collected:?}");
    }

    #[tokio::test]
    async fn enforces_total_timeout_and_cleans_up_tree() {
        let runner = ProcessRunner::new();
        let (_cancel_handle, cancel_signal) = CancelHandle::new();

        let script = if cfg!(windows) {
            "ping -n 15 127.0.0.1 >nul"
        } else {
            "sleep 15"
        };
        let spec = RunSpec::shell(ShellKind::Auto, script).with_timeouts(TimeoutPolicy {
            total_timeout_secs: 1,
            idle_timeout_secs: 0,
            graceful_cancel_secs: 1,
        });

        let report = runner.run(&spec, cancel_signal, None).await.unwrap();
        assert!(report.timed_out);
        assert!(!report.is_success());
    }

    #[tokio::test]
    async fn supports_external_cancel_handle() {
        let runner = ProcessRunner::new();
        let (cancel_handle, cancel_signal) = CancelHandle::new();

        let script = if cfg!(windows) {
            "ping -n 15 127.0.0.1 >nul"
        } else {
            "sleep 15"
        };
        let spec = RunSpec::shell(ShellKind::Auto, script).with_timeouts(TimeoutPolicy {
            total_timeout_secs: 30,
            idle_timeout_secs: 0,
            graceful_cancel_secs: 1,
        });

        let killer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            cancel_handle.cancel();
        });

        let report = runner.run(&spec, cancel_signal, None).await.unwrap();
        let _ = killer.await;
        assert!(report.cancelled);
        assert!(!report.is_success());
    }
}
