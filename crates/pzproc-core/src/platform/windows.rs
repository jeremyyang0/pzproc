use std::ffi::c_void;
use std::mem::size_of;
use std::os::windows::process::CommandExt;
use std::ptr;

use tokio::process::{Child, Command};
use tracing::warn;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::Console::{GenerateConsoleCtrlEvent, CTRL_BREAK_EVENT};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, NORMAL_PRIORITY_CLASS,
};

use crate::error::ProcError;

/// 为子进程启用独立进程组与常规优先级：
/// - `CREATE_NEW_PROCESS_GROUP` 确保 `CTRL_BREAK_EVENT` 只作用于子进程树而不影响父进程；
/// - `NORMAL_PRIORITY_CLASS` 避免多核受限测试机上子进程反向饿死宿主心跳与日志通道。
pub fn configure_command(cmd: &mut Command) {
    cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | NORMAL_PRIORITY_CLASS);
}

/// Windows 平台进程树守护句柄，基于 Win32 Job Object (`KILL_ON_JOB_CLOSE`)。
pub struct ProcessGuard {
    pid: u32,
    job: Option<HANDLE>,
}

// Win32 Job HANDLE 在跨线程调用 TerminateJobObject / CloseHandle 时线程安全。
unsafe impl Send for ProcessGuard {}
unsafe impl Sync for ProcessGuard {}

impl ProcessGuard {
    /// 创建带 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 的 Job Object 并绑定到子进程。
    pub fn attach(child: &Child) -> Result<Self, ProcError> {
        let pid = child.id().unwrap_or(0);
        let Some(raw_handle) = child.raw_handle() else {
            return Ok(Self { pid, job: None });
        };

        unsafe {
            let job = CreateJobObjectW(ptr::null(), ptr::null());
            if job.is_null() {
                warn!("创建 Windows Job Object 失败，回退为单进程终止");
                return Ok(Self { pid, job: None });
            }

            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

            let configured = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const c_void,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if configured == 0 {
                warn!("配置 Job Object KILL_ON_JOB_CLOSE 失败，释放句柄并回退");
                CloseHandle(job);
                return Ok(Self { pid, job: None });
            }

            let assigned = AssignProcessToJobObject(job, raw_handle);
            if assigned == 0 {
                // 极短生命周期进程已退出，或 Windows 7 嵌套 Job Object 不支持时（ERROR_ACCESS_DENIED），
                // 安全释放句柄并在强杀阶段自动回退到 taskkill /F /T 进程树清扫。
                warn!(
                    pid,
                    "绑定子进程到 Job Object 失败（可能已退出或处于 Windows 7 嵌套 Job 中），已启用进程树兜底清扫"
                );
                CloseHandle(job);
                return Ok(Self { pid, job: None });
            }

            Ok(Self {
                pid,
                job: Some(job),
            })
        }
    }

    /// 发送优雅中断信号（CTRL_BREAK_EVENT）。
    pub fn graceful_stop(&self) {
        if self.pid == 0 {
            return;
        }
        unsafe {
            let _ = GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, self.pid);
        }
    }

    /// 强制原子终止整棵 Job Object 进程树；若未能绑定 Job（如 Windows 7 嵌套 Job），
    /// 回退使用 `taskkill /F /T /PID` 清扫整棵子/孙进程树。
    pub fn force_kill_tree(&self) -> Result<(), ProcError> {
        if let Some(job) = self.job {
            unsafe {
                if TerminateJobObject(job, 1) == 0 {
                    return Err(ProcError::Platform(format!(
                        "TerminateJobObject 失败 (pid={})",
                        self.pid
                    )));
                }
            }
            return Ok(());
        }

        if self.pid != 0 {
            let _ = std::process::Command::new("taskkill")
                .args(["/F", "/T", "/PID", &self.pid.to_string()])
                .creation_flags(CREATE_NO_WINDOW)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
        Ok(())
    }
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        if let Some(job) = self.job.take() {
            unsafe {
                CloseHandle(job);
            }
        }
    }
}
