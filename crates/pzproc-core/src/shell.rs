use crate::config::{CommandInput, ShellKind};
use crate::error::ProcError;

/// 已解析出的可执行程序与参数列表。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCommand {
    pub program: String,
    pub args: Vec<String>,
}

/// 判断当前命令在 Windows 下是否解析为 `cmd.exe`（需使用 `raw_arg` 规避 MSVCRT `\"` 转义）。
pub fn is_windows_cmd_shell(shell: ShellKind) -> bool {
    cfg!(windows) && matches!(shell, ShellKind::Auto | ShellKind::Cmd)
}

/// 将 `CommandInput` 按当前操作系统解析为具体可执行程序和参数。
pub fn resolve_command(input: &CommandInput) -> Result<ResolvedCommand, ProcError> {
    match input {
        CommandInput::Argv { program, args } => {
            let trimmed = program.trim();
            if trimmed.is_empty() {
                return Err(ProcError::InvalidSpec("program 不能为空".to_owned()));
            }
            Ok(ResolvedCommand {
                program: trimmed.to_owned(),
                args: args.clone(),
            })
        }
        CommandInput::Shell { shell, script } => {
            if script.trim().is_empty() {
                return Err(ProcError::InvalidSpec("shell script 不能为空".to_owned()));
            }
            Ok(resolve_shell_command(*shell, script))
        }
    }
}

fn resolve_shell_command(shell: ShellKind, script: &str) -> ResolvedCommand {
    let effective = match shell {
        ShellKind::Auto => {
            if cfg!(windows) {
                ShellKind::Cmd
            } else {
                ShellKind::Sh
            }
        }
        other => other,
    };

    match effective {
        ShellKind::Cmd => ResolvedCommand {
            program: std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_owned()),
            args: vec!["/C".to_owned(), script.to_owned()],
        },
        ShellKind::Powershell => {
            let program = if cfg!(windows) {
                "powershell.exe".to_owned()
            } else {
                "pwsh".to_owned()
            };
            ResolvedCommand {
                program,
                args: vec![
                    "-NoProfile".to_owned(),
                    "-NonInteractive".to_owned(),
                    "-Command".to_owned(),
                    script.to_owned(),
                ],
            }
        }
        ShellKind::Bash => ResolvedCommand {
            program: "bash".to_owned(),
            args: vec!["-c".to_owned(), script.to_owned()],
        },
        ShellKind::Sh | ShellKind::Auto => ResolvedCommand {
            program: "sh".to_owned(),
            args: vec!["-c".to_owned(), script.to_owned()],
        },
    }
}
