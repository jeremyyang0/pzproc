#[cfg(windows)]
mod windows;
#[cfg(unix)]
mod unix;

use tokio::process::{Child, Command};

use crate::error::ProcError;

#[cfg(windows)]
pub use self::windows::ProcessGuard;
#[cfg(unix)]
pub use self::unix::ProcessGuard;

/// 在子进程启动前挂载平台隔离标志（Windows 进程组 / Unix `setpgid` + `PR_SET_PDEATHSIG`）。
pub fn configure_command(cmd: &mut Command) {
    #[cfg(windows)]
    windows::configure_command(cmd);
    #[cfg(unix)]
    unix::configure_command(cmd);
}

/// 在子进程启动后绑定进程树管控句柄（Windows Job Object / Unix PGID）。
pub fn attach_guard(child: &Child) -> Result<ProcessGuard, ProcError> {
    #[cfg(windows)]
    {
        windows::ProcessGuard::attach(child)
    }
    #[cfg(unix)]
    {
        unix::ProcessGuard::attach(child)
    }
}
