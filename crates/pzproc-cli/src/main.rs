use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use pzproc_core::{CancelHandle, ProcessEvent, ProcessRunner, RunSpec, ShellKind, StreamKind, TimeoutPolicy};
use tokio::sync::mpsc;

#[derive(Debug, Parser)]
#[command(name = "pzproc", version, about = "跨平台受控进程管理工具（基于 pzproc-core）")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// 执行命令并启用进程树管控、超时与优雅取消
    Run {
        /// 执行所用的 Shell 类型
        #[arg(long, value_enum, default_value_t = CliShell::Auto)]
        shell: CliShell,

        /// 工作目录
        #[arg(long)]
        cwd: Option<PathBuf>,

        /// 总超时秒数（0 表示不限）
        #[arg(long, default_value_t = 0)]
        timeout: u64,

        /// 无输出静默超时秒数（0 表示不限）
        #[arg(long, default_value_t = 0)]
        idle_timeout: u64,

        /// 取消/超时后等待优雅退出的宽限秒数
        #[arg(long, default_value_t = 15)]
        grace: u64,

        /// 以 NDJSON 结构化事件流输出到 stdout
        #[arg(long, default_value_t = false)]
        ndjson: bool,

        /// 直接以 argv 方式启动程序（不经 Shell 解析）
        #[arg(long, default_value_t = false)]
        no_shell: bool,

        /// 待执行的命令与参数（放在 `--` 后）
        #[arg(required = true, trailing_var_arg = true)]
        cmd: Vec<String>,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliShell {
    Auto,
    Cmd,
    Powershell,
    Bash,
    Sh,
}

impl From<CliShell> for ShellKind {
    fn from(value: CliShell) -> Self {
        match value {
            CliShell::Auto => ShellKind::Auto,
            CliShell::Cmd => ShellKind::Cmd,
            CliShell::Powershell => ShellKind::Powershell,
            CliShell::Bash => ShellKind::Bash,
            CliShell::Sh => ShellKind::Sh,
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();

    match cli.command {
        Commands::Run {
            shell,
            cwd,
            timeout,
            idle_timeout,
            grace,
            ndjson,
            no_shell,
            cmd,
        } => {
            let mut spec = if no_shell {
                let (program, args) = cmd.split_first().expect("clap enforces required cmd");
                RunSpec::argv(program.clone(), args.to_vec())
            } else {
                RunSpec::shell(shell.into(), cmd.join(" "))
            };
            if let Some(dir) = cwd {
                spec = spec.with_cwd(dir);
            }
            spec = spec.with_timeouts(TimeoutPolicy {
                total_timeout_secs: timeout,
                idle_timeout_secs: idle_timeout,
                graceful_cancel_secs: grace,
            });

            let (cancel_handle, cancel_signal) = CancelHandle::new();
            let ctrl_c_handle = cancel_handle.clone();
            tokio::spawn(async move {
                if tokio::signal::ctrl_c().await.is_ok() {
                    ctrl_c_handle.cancel();
                }
            });

            let (tx, mut rx) = mpsc::channel::<ProcessEvent>(256);
            let printer = tokio::spawn(async move {
                while let Some(event) = rx.recv().await {
                    if ndjson {
                        if let Ok(line) = serde_json::to_string(&event) {
                            println!("{line}");
                        }
                    } else if let ProcessEvent::Output { stream, data, .. } = event {
                        match stream {
                            StreamKind::Stdout => print!("{data}"),
                            StreamKind::Stderr => eprint!("{data}"),
                        }
                    }
                }
            });

            let runner = ProcessRunner::new();
            let result = runner.run(&spec, cancel_signal, Some(tx)).await;
            let _ = printer.await;

            match result {
                Ok(report) => {
                    if report.is_success() {
                        ExitCode::SUCCESS
                    } else if let Some(code) = report.exit_code {
                        ExitCode::from((code & 0xff) as u8)
                    } else {
                        ExitCode::from(1)
                    }
                }
                Err(err) => {
                    eprintln!("pzproc error: {err}");
                    ExitCode::from(2)
                }
            }
        }
    }
}
