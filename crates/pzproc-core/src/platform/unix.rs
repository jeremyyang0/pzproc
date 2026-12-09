use tokio::process::{Child, Command};

use crate::error::ProcError;

/// 在 Unix 子进程 `exec` 前创建独立进程组，并在 Linux 上绑定 `PR_SET_PDEATHSIG`。
pub fn configure_command(cmd: &mut Command) {
    // SAFETY: `pre_exec` 仅调用异步信号安全的系统调用 `setpgid` 与 `prctl`。
    unsafe {
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            #[cfg(target_os = "linux")]
            {
                let _ = libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            }
            Ok(())
        });
    }
}

/// Unix 平台进程组守护句柄。
pub struct ProcessGuard {
    pgid: libc::pid_t,
}

impl ProcessGuard {
    pub fn attach(child: &Child) -> Result<Self, ProcError> {
        let pgid = child.id().unwrap_or(0) as libc::pid_t;
        Ok(Self { pgid })
    }

    /// 向整棵进程组发送 `SIGINT` + `SIGTERM` 请求优雅退出。
    pub fn graceful_stop(&self) {
        if self.pgid <= 0 {
            return;
        }
        unsafe {
            let _ = libc::killpg(self.pgid, libc::SIGINT);
            let _ = libc::killpg(self.pgid, libc::SIGTERM);
        }
    }

    /// 向整棵进程组发送 `SIGKILL` 强制清理。
    pub fn force_kill_tree(&self) -> Result<(), ProcError> {
        if self.pgid <= 0 {
            return Ok(());
        }
        unsafe {
            if libc::killpg(self.pgid, libc::SIGKILL) != 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::ESRCH) {
                    return Err(ProcError::Platform(format!(
                        "killpg(SIGKILL) 失败 (pgid={}): {err}",
                        self.pgid
                    )));
                }
            }
        }
        Ok(())
    }
}
