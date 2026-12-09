//! `pzproc-core`：跨平台受控进程执行与进程树回收核心库。

pub mod config;
pub mod decoder;
pub mod error;
pub mod event;
pub mod platform;
pub mod runner;
pub mod shell;

pub use config::{CommandInput, RunSpec, ShellKind, TimeoutPolicy};
pub use decoder::SmartDecoder;
pub use error::ProcError;
pub use event::{ExitReport, ProcessEvent, StreamKind};
pub use runner::{CancelHandle, CancelSignal, ProcessRunner};
