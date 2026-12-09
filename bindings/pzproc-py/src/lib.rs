//! `pzproc._pzproc`：基于 PyO3 (`abi3-py38`) 暴露给 Python 3.8+（含 markrunner）的
//! 跨平台进程树管控原生扩展模块。
//!
//! 核心特性：
//! - 全部阻塞等待与子进程监管均释放 Python GIL（`py.allow_threads`），不阻塞宿主看门狗与心跳线程；
//! - Windows 原生 Win32 Job Object (`KILL_ON_JOB_CLOSE`) + `CREATE_NEW_PROCESS_GROUP` + `NORMAL_PRIORITY_CLASS`；
//! - Linux/Unix 原生独立进程组 (`setpgid`) + `PR_SET_PDEATHSIG(SIGKILL)`；
//! - 自动识别 UTF-8 / GB18030 流式输出，支持实时回调、捕获输出、总超时/静默超时、优雅取消与立即强杀整棵进程树。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use pyo3::exceptions::{PyOSError, PyRuntimeError, PyTimeoutError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList, PyTuple};
use pzproc_core::{
    CancelHandle as CoreCancelHandle, CommandInput, ExitReport as CoreExitReport, ProcessEvent,
    ProcessRunner, RunSpec, ShellKind, StreamKind, TimeoutPolicy,
};
use tokio::runtime::{Builder, Runtime};
use tokio::sync::mpsc;

/// 共享后台 Tokio 多线程运行时，避免每次启动子进程反复创建线程池。
fn shared_runtime() -> PyResult<&'static Runtime> {
    static RT: OnceLock<Result<Runtime, String>> = OnceLock::new();
    let res = RT.get_or_init(|| {
        Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("pzproc-py")
            .build()
            .map_err(|e| format!("初始化 pzproc Tokio 运行时失败: {e}"))
    });
    res.as_ref()
        .map_err(|msg| PyRuntimeError::new_err(msg.clone()))
}

fn parse_shell(shell: &str) -> PyResult<ShellKind> {
    match shell.trim().to_ascii_lowercase().as_str() {
        "" | "auto" => Ok(ShellKind::Auto),
        "cmd" => Ok(ShellKind::Cmd),
        "powershell" | "pwsh" => Ok(ShellKind::Powershell),
        "bash" => Ok(ShellKind::Bash),
        "sh" => Ok(ShellKind::Sh),
        other => Err(PyValueError::new_err(format!(
            "不支持的 shell 类型: {other}（可选: auto/cmd/powershell/bash/sh）"
        ))),
    }
}

fn parse_command_input(command: &Bound<'_, PyAny>, shell: &str) -> PyResult<CommandInput> {
    if let Ok(script) = command.extract::<String>() {
        if script.trim().is_empty() {
            return Err(PyValueError::new_err("shell 命令脚本不能为空"));
        }
        return Ok(CommandInput::Shell {
            shell: parse_shell(shell)?,
            script,
        });
    }
    if command.is_instance_of::<PyList>() || command.is_instance_of::<PyTuple>() {
        let items: Vec<String> = command.extract()?;
        if items.is_empty() || items[0].trim().is_empty() {
            return Err(PyValueError::new_err("argv 命令数组不能为空"));
        }
        let program = items[0].clone();
        let args = items[1..].to_vec();
        return Ok(CommandInput::Argv { program, args });
    }
    Err(PyTypeError::new_err(
        "command 必须为 str（Shell 脚本）或 list[str]/tuple[str, ...]（直接 argv）",
    ))
}

#[allow(clippy::too_many_arguments)]
fn build_run_spec(
    command: &Bound<'_, PyAny>,
    shell: &str,
    cwd: Option<String>,
    env: Option<HashMap<String, String>>,
    clear_env: bool,
    total_timeout_secs: u64,
    idle_timeout_secs: u64,
    graceful_cancel_secs: u64,
    cleanup_tree_on_exit: bool,
) -> PyResult<RunSpec> {
    let cmd = parse_command_input(command, shell)?;
    Ok(RunSpec {
        command: cmd,
        cwd: cwd.filter(|s| !s.trim().is_empty()).map(PathBuf::from),
        env: env.unwrap_or_default(),
        clear_env,
        cleanup_tree_on_exit,
        timeouts: TimeoutPolicy {
            total_timeout_secs,
            idle_timeout_secs,
            graceful_cancel_secs: graceful_cancel_secs.max(1),
        },
    })
}

fn validate_callback(cb: &Option<PyObject>, name: &str) -> PyResult<()> {
    if let Some(obj) = cb {
        Python::with_gil(|py| {
            if !obj.bind(py).is_callable() {
                return Err(PyTypeError::new_err(format!("{name} 必须是可调用对象")));
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// 跨线程安全的取消句柄，可供外部看门狗线程随时触发优雅终止或立即强杀进程树。
#[pyclass(name = "CancelHandle")]
#[derive(Clone)]
pub struct PyCancelHandle {
    inner: CoreCancelHandle,
    signal: Arc<Mutex<Option<pzproc_core::CancelSignal>>>,
}

#[pymethods]
impl PyCancelHandle {
    #[new]
    fn new() -> Self {
        let (handle, signal) = CoreCancelHandle::new();
        Self {
            inner: handle,
            signal: Arc::new(Mutex::new(Some(signal))),
        }
    }

    /// 触发优雅取消（先发送 CTRL_BREAK / SIGINT+SIGTERM，宽限超时后强杀整棵进程树）。
    fn cancel(&self) {
        self.inner.cancel();
    }

    /// 立即强制终止整棵子进程树（跳过优雅等待窗口）。
    fn force_kill(&self) {
        self.inner.force_kill();
    }

    /// 是否已触发取消或强杀。
    #[getter]
    fn is_cancelled(&self) -> bool {
        self.inner.is_cancelled()
    }

    fn __repr__(&self) -> String {
        format!("CancelHandle(is_cancelled={})", self.inner.is_cancelled())
    }
}

impl PyCancelHandle {
    fn take_or_clone_signal(&self) -> pzproc_core::CancelSignal {
        let guard = self.signal.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(sig) => sig.clone(),
            None => CoreCancelHandle::new().1,
        }
    }
}

/// 子进程结束汇总报告。
#[pyclass(name = "ExitReport")]
#[derive(Clone, Debug)]
pub struct PyExitReport {
    #[pyo3(get)]
    pub pid: Option<u32>,
    #[pyo3(get)]
    pub exit_code: Option<i32>,
    #[pyo3(get)]
    pub cancelled: bool,
    #[pyo3(get)]
    pub timed_out: bool,
    #[pyo3(get)]
    pub idle_timed_out: bool,
    #[pyo3(get)]
    pub duration_ms: u64,
    #[pyo3(get)]
    pub stdout: Option<String>,
    #[pyo3(get)]
    pub stderr: Option<String>,
}

impl PyExitReport {
    fn from_core(report: CoreExitReport, stdout: Option<String>, stderr: Option<String>) -> Self {
        Self {
            pid: report.pid,
            exit_code: report.exit_code,
            cancelled: report.cancelled,
            timed_out: report.timed_out,
            idle_timed_out: report.idle_timed_out,
            duration_ms: report.duration_ms,
            stdout,
            stderr,
        }
    }
}

#[pymethods]
impl PyExitReport {
    /// 正常结束且退出码为 0。
    #[getter]
    fn is_success(&self) -> bool {
        !self.cancelled && !self.timed_out && !self.idle_timed_out && self.exit_code == Some(0)
    }

    /// 导出为纯 Python dict，便于 JSON 序列化与日志记录。
    fn to_dict<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let d = PyDict::new(py);
        d.set_item("pid", self.pid)?;
        d.set_item("exit_code", self.exit_code)?;
        d.set_item("cancelled", self.cancelled)?;
        d.set_item("timed_out", self.timed_out)?;
        d.set_item("idle_timed_out", self.idle_timed_out)?;
        d.set_item("duration_ms", self.duration_ms)?;
        d.set_item("is_success", self.is_success())?;
        if let Some(ref out) = self.stdout {
            d.set_item("stdout", out)?;
        }
        if let Some(ref err) = self.stderr {
            d.set_item("stderr", err)?;
        }
        Ok(d)
    }

    fn __repr__(&self) -> String {
        format!(
            "ExitReport(pid={:?}, exit_code={:?}, is_success={}, cancelled={}, timed_out={}, idle_timed_out={}, duration_ms={})",
            self.pid,
            self.exit_code,
            self.is_success(),
            self.cancelled,
            self.timed_out,
            self.idle_timed_out,
            self.duration_ms
        )
    }
}

struct ManagedInner {
    cancel: CoreCancelHandle,
    pid: AtomicU32,
    started_lock: Mutex<bool>,
    started_cv: Condvar,
    finished_lock: Mutex<Option<Result<PyExitReport, String>>>,
    finished_cv: Condvar,
}

impl ManagedInner {
    fn mark_started(&self, pid: u32) {
        self.pid.store(pid, Ordering::Release);
        let mut started = self.started_lock.lock().unwrap_or_else(|e| e.into_inner());
        if !*started {
            *started = true;
            self.started_cv.notify_all();
        }
    }

    fn mark_finished(&self, res: Result<PyExitReport, String>) {
        {
            let mut finished = self.finished_lock.lock().unwrap_or_else(|e| e.into_inner());
            *finished = Some(res);
            self.finished_cv.notify_all();
        }
        let mut started = self.started_lock.lock().unwrap_or_else(|e| e.into_inner());
        if !*started {
            *started = true;
            self.started_cv.notify_all();
        }
    }

    fn effective_returncode(report: &PyExitReport) -> i32 {
        match report.exit_code {
            Some(code) => code,
            None => -1,
        }
    }
}

/// 非阻塞受控子进程句柄，支持 `poll()` / `wait(timeout)` / `cancel()` / `kill_tree()` 及上下文管理，
/// 适合直接替代 `markrunner` 的 `subprocessx.Popen` + 看门狗线程模式。
#[pyclass(name = "ManagedProcess")]
pub struct PyManagedProcess {
    inner: Arc<ManagedInner>,
}

#[pymethods]
impl PyManagedProcess {
    /// 子进程 PID（启动成功后立即可读）。
    #[getter]
    fn pid(&self) -> Option<u32> {
        let p = self.inner.pid.load(Ordering::Acquire);
        if p == 0 {
            None
        } else {
            Some(p)
        }
    }

    /// 若进程已退出则返回退出码（被强杀无退出码时返回 -1），仍在运行返回 None。
    #[getter]
    fn returncode(&self) -> Option<i32> {
        let guard = self
            .inner
            .finished_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(Ok(report)) => Some(ManagedInner::effective_returncode(report)),
            Some(Err(_)) => Some(-1),
            None => None,
        }
    }

    /// 子进程是否仍在运行。
    #[getter]
    fn is_running(&self) -> bool {
        let guard = self
            .inner
            .finished_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.is_none()
    }

    /// 非阻塞轮询退出码（语义与 `subprocess.Popen.poll()` 一致）。
    fn poll(&self) -> Option<i32> {
        self.returncode()
    }

    /// 已退出时返回完整 `ExitReport`，仍在运行则返回 `None`。
    fn report(&self) -> Option<PyExitReport> {
        let guard = self
            .inner
            .finished_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(Ok(r)) => Some(r.clone()),
            _ => None,
        }
    }

    /// 等待进程树退出并返回 `ExitReport`（全程释放 Python GIL）。
    /// 指定 `timeout` 秒且超时未退出时抛出 `TimeoutError`（不会自动杀进程，由调用方决定后续动作）。
    #[pyo3(signature = (timeout=None))]
    fn wait(&self, py: Python<'_>, timeout: Option<f64>) -> PyResult<PyExitReport> {
        if let Some(t) = timeout {
            if !t.is_finite() || t < 0.0 {
                return Err(PyValueError::new_err("timeout 必须为非负有限数字"));
            }
        }
        let inner = Arc::clone(&self.inner);
        let wait_res = py.allow_threads(move || {
            let mut guard = inner.finished_lock.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(res) = guard.as_ref() {
                return Ok(res.clone());
            }
            match timeout {
                None => {
                    while guard.is_none() {
                        guard = inner
                            .finished_cv
                            .wait(guard)
                            .unwrap_or_else(|e| e.into_inner());
                    }
                    Ok(guard.as_ref().unwrap().clone())
                }
                Some(secs) => {
                    let deadline = std::time::Instant::now() + Duration::from_secs_f64(secs);
                    while guard.is_none() {
                        let now = std::time::Instant::now();
                        if now >= deadline {
                            return Err(());
                        }
                        let (next, timeout_res) = inner
                            .finished_cv
                            .wait_timeout(guard, deadline.saturating_duration_since(now))
                            .unwrap_or_else(|e| e.into_inner());
                        guard = next;
                        if timeout_res.timed_out() && guard.is_none() {
                            return Err(());
                        }
                    }
                    Ok(guard.as_ref().unwrap().clone())
                }
            }
        });

        match wait_res {
            Ok(Ok(report)) => Ok(report),
            Ok(Err(msg)) => Err(PyOSError::new_err(msg)),
            Err(()) => Err(PyTimeoutError::new_err("等待子进程退出超时")),
        }
    }

    /// 触发优雅取消（先发 CTRL_BREAK / SIGINT+SIGTERM，宽限超时后强杀整棵进程树；幂等）。
    fn cancel(&self) {
        self.inner.cancel.cancel();
    }

    /// 立即强制回收整棵子进程树（Win32 `TerminateJobObject` / Unix `killpg(SIGKILL)`；幂等）。
    #[pyo3(signature = (wait=true, timeout=5.0))]
    fn kill_tree(&self, py: Python<'_>, wait: bool, timeout: f64) -> PyResult<Option<PyExitReport>> {
        self.inner.cancel.force_kill();
        if !wait {
            return Ok(self.report());
        }
        match self.wait(py, Some(timeout.max(0.0))) {
            Ok(rep) => Ok(Some(rep)),
            Err(err) if err.is_instance_of::<PyTimeoutError>(py) => Ok(self.report()),
            Err(err) => Err(err),
        }
    }

    fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    #[pyo3(signature = (_exc_type=None, _exc_val=None, _exc_tb=None))]
    fn __exit__(
        &self,
        py: Python<'_>,
        _exc_type: Option<&Bound<'_, PyAny>>,
        _exc_val: Option<&Bound<'_, PyAny>>,
        _exc_tb: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<bool> {
        if self.is_running() {
            let _ = self.kill_tree(py, true, 5.0);
        }
        Ok(false)
    }

    fn __repr__(&self) -> String {
        format!(
            "ManagedProcess(pid={:?}, is_running={}, returncode={:?})",
            self.pid(),
            self.is_running(),
            self.returncode()
        )
    }
}

fn invoke_py_output(cb: &PyObject, stream: StreamKind, data: &str) {
    let stream_name = match stream {
        StreamKind::Stdout => "stdout",
        StreamKind::Stderr => "stderr",
    };
    Python::with_gil(|py| {
        if let Err(err) = cb.call1(py, (stream_name, data)) {
            err.print(py);
        }
    });
}

fn invoke_py_started(cb: &PyObject, pid: u32) {
    Python::with_gil(|py| {
        if let Err(err) = cb.call1(py, (pid,)) {
            err.print(py);
        }
    });
}

/// 同步运行受控子进程树直至结束（全程释放 Python GIL，支持流式输出回调、捕获输出、超时与外部取消）。
#[pyfunction]
#[pyo3(signature = (
    command,
    *,
    shell="auto",
    cwd=None,
    env=None,
    clear_env=false,
    total_timeout_secs=0,
    idle_timeout_secs=0,
    graceful_cancel_secs=15,
    cleanup_tree_on_exit=true,
    capture_output=false,
    on_output=None,
    on_started=None,
    cancel_handle=None,
))]
#[allow(clippy::too_many_arguments)]
fn run(
    py: Python<'_>,
    command: &Bound<'_, PyAny>,
    shell: &str,
    cwd: Option<String>,
    env: Option<HashMap<String, String>>,
    clear_env: bool,
    total_timeout_secs: u64,
    idle_timeout_secs: u64,
    graceful_cancel_secs: u64,
    cleanup_tree_on_exit: bool,
    capture_output: bool,
    on_output: Option<PyObject>,
    on_started: Option<PyObject>,
    cancel_handle: Option<PyCancelHandle>,
) -> PyResult<PyExitReport> {
    validate_callback(&on_output, "on_output")?;
    validate_callback(&on_started, "on_started")?;
    let spec = build_run_spec(
        command,
        shell,
        cwd,
        env,
        clear_env,
        total_timeout_secs,
        idle_timeout_secs,
        graceful_cancel_secs,
        cleanup_tree_on_exit,
    )?;
    let rt = shared_runtime()?;
    let (_default_cancel, cancel_signal) = match cancel_handle {
        Some(ref h) => (None, h.take_or_clone_signal()),
        None => {
            let (h, s) = CoreCancelHandle::new();
            (Some(h), s)
        }
    };

    let need_events = capture_output || on_output.is_some() || on_started.is_some();

    let result = py.allow_threads(move || {
        rt.block_on(async move {
            let runner = ProcessRunner::new();
            let (tx, rx) = if need_events {
                let (tx, rx) = mpsc::channel::<ProcessEvent>(256);
                (Some(tx), Some(rx))
            } else {
                (None, None)
            };

            let consumer = rx.map(|mut rx| {
                tokio::spawn(async move {
                    let mut stdout_buf = String::new();
                    let mut stderr_buf = String::new();
                    while let Some(ev) = rx.recv().await {
                        match ev {
                            ProcessEvent::Started { pid, .. } => {
                                if let Some(ref cb) = on_started {
                                    invoke_py_started(cb, pid);
                                }
                            }
                            ProcessEvent::Output { stream, data, .. } => {
                                if capture_output {
                                    match stream {
                                        StreamKind::Stdout => stdout_buf.push_str(&data),
                                        StreamKind::Stderr => stderr_buf.push_str(&data),
                                    }
                                }
                                if let Some(ref cb) = on_output {
                                    invoke_py_output(cb, stream, &data);
                                }
                            }
                            ProcessEvent::Exited { .. } => {}
                        }
                    }
                    (stdout_buf, stderr_buf)
                })
            });

            let run_res = runner.run(&spec, cancel_signal, tx).await;
            let (stdout_opt, stderr_opt) = match consumer {
                Some(handle) => match handle.await {
                    Ok((out, err)) if capture_output => (Some(out), Some(err)),
                    _ => (None, None),
                },
                None => (None, None),
            };

            match run_res {
                Ok(report) => Ok(PyExitReport::from_core(report, stdout_opt, stderr_opt)),
                Err(e) => Err(e.to_string()),
            }
        })
    });

    result.map_err(PyOSError::new_err)
}

/// 非阻塞拉起受控子进程树，立即返回 `ManagedProcess` 句柄（启动失败时直接抛出 `OSError`）。
#[pyfunction]
#[pyo3(signature = (
    command,
    *,
    shell="auto",
    cwd=None,
    env=None,
    clear_env=false,
    total_timeout_secs=0,
    idle_timeout_secs=0,
    graceful_cancel_secs=15,
    cleanup_tree_on_exit=true,
    capture_output=false,
    on_output=None,
    on_started=None,
    cancel_handle=None,
))]
#[allow(clippy::too_many_arguments)]
fn spawn(
    py: Python<'_>,
    command: &Bound<'_, PyAny>,
    shell: &str,
    cwd: Option<String>,
    env: Option<HashMap<String, String>>,
    clear_env: bool,
    total_timeout_secs: u64,
    idle_timeout_secs: u64,
    graceful_cancel_secs: u64,
    cleanup_tree_on_exit: bool,
    capture_output: bool,
    on_output: Option<PyObject>,
    on_started: Option<PyObject>,
    cancel_handle: Option<PyCancelHandle>,
) -> PyResult<PyManagedProcess> {
    validate_callback(&on_output, "on_output")?;
    validate_callback(&on_started, "on_started")?;
    let spec = build_run_spec(
        command,
        shell,
        cwd,
        env,
        clear_env,
        total_timeout_secs,
        idle_timeout_secs,
        graceful_cancel_secs,
        cleanup_tree_on_exit,
    )?;
    let rt = shared_runtime()?;

    let (core_cancel, cancel_signal) = match cancel_handle {
        Some(ref h) => (h.inner.clone(), h.take_or_clone_signal()),
        None => CoreCancelHandle::new(),
    };

    let inner = Arc::new(ManagedInner {
        cancel: core_cancel,
        pid: AtomicU32::new(0),
        started_lock: Mutex::new(false),
        started_cv: Condvar::new(),
        finished_lock: Mutex::new(None),
        finished_cv: Condvar::new(),
    });

    let task_inner = Arc::clone(&inner);
    rt.spawn(async move {
        let runner = ProcessRunner::new();
        let (tx, mut rx) = mpsc::channel::<ProcessEvent>(256);

        let pump_inner = Arc::clone(&task_inner);
        let consumer = tokio::spawn(async move {
            let mut stdout_buf = String::new();
            let mut stderr_buf = String::new();
            while let Some(ev) = rx.recv().await {
                match ev {
                    ProcessEvent::Started { pid, .. } => {
                        pump_inner.mark_started(pid);
                        if let Some(ref cb) = on_started {
                            invoke_py_started(cb, pid);
                        }
                    }
                    ProcessEvent::Output { stream, data, .. } => {
                        if capture_output {
                            match stream {
                                StreamKind::Stdout => stdout_buf.push_str(&data),
                                StreamKind::Stderr => stderr_buf.push_str(&data),
                            }
                        }
                        if let Some(ref cb) = on_output {
                            invoke_py_output(cb, stream, &data);
                        }
                    }
                    ProcessEvent::Exited { .. } => {}
                }
            }
            (stdout_buf, stderr_buf)
        });

        let run_res = runner.run(&spec, cancel_signal, Some(tx)).await;
        let (stdout_opt, stderr_opt) = match consumer.await {
            Ok((out, err)) if capture_output => (Some(out), Some(err)),
            _ => (None, None),
        };

        match run_res {
            Ok(report) => {
                if let Some(p) = report.pid {
                    task_inner.mark_started(p);
                }
                task_inner.mark_finished(Ok(PyExitReport::from_core(
                    report, stdout_opt, stderr_opt,
                )));
            }
            Err(e) => {
                task_inner.mark_finished(Err(e.to_string()));
            }
        }
    });

    // 短暂等待子进程启动完成以填充 PID（或捕获立即 spawn 失败抛出 OSError）。
    let wait_start = Arc::clone(&inner);
    let startup_err = py.allow_threads(move || {
        let mut started = wait_start
            .started_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !*started {
            let now = std::time::Instant::now();
            if now >= deadline {
                break;
            }
            let (next, _) = wait_start
                .started_cv
                .wait_timeout(started, deadline.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner());
            started = next;
        }
        let finished = wait_start
            .finished_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match finished.as_ref() {
            Some(Err(msg)) => Some(msg.clone()),
            _ => None,
        }
    });

    if let Some(err_msg) = startup_err {
        return Err(PyOSError::new_err(err_msg));
    }

    Ok(PyManagedProcess { inner })
}

#[pyfunction]
fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[pymodule]
fn _pzproc(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(version, m)?)?;
    m.add_function(wrap_pyfunction!(run, m)?)?;
    m.add_function(wrap_pyfunction!(spawn, m)?)?;
    m.add_class::<PyCancelHandle>()?;
    m.add_class::<PyExitReport>()?;
    m.add_class::<PyManagedProcess>()?;
    Ok(())
}
