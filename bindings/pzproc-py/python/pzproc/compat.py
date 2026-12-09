"""面向存量 `markrunner.process_manager.subprocessx` 的无缝兼容适配层。

使用方式：
    from pzproc.compat import subprocessx

    proc = subprocessx.Popen([sys.executable, "-m", "pytest"], cwd=workdir, env=env)
    rc = proc.wait()
    subprocessx.cleanup_tree(proc)

底层 100% 由 Rust `pzproc-core` 托管（Windows Job Object / Unix 进程组 + PR_SET_PDEATHSIG），
彻底移除对 `pywin32` 与 `psutil` 的运行时依赖。
"""

from __future__ import annotations

import os
import subprocess
import sys
import threading
from typing import Any, Callable, Dict, Mapping, Optional, Sequence, Tuple, Union

from pzproc._pzproc import ExitReport, ManagedProcess, spawn

CommandArg = Union[str, Sequence[str]]


class CompatPopen:
    """对齐 `subprocess.Popen` 常用接口的 Rust 托管进程包装器。"""

    def __init__(self, args: CommandArg, inner: ManagedProcess, capture_output: bool = False) -> None:
        self.args = args
        self._inner = inner
        self._capture_output = capture_output
        self._last_report: Optional[ExitReport] = None

    @property
    def pid(self) -> Optional[int]:
        return self._inner.pid

    @property
    def returncode(self) -> Optional[int]:
        return self._inner.returncode

    @property
    def report(self) -> Optional[ExitReport]:
        if self._last_report is not None:
            return self._last_report
        return self._inner.report()

    def poll(self) -> Optional[int]:
        return self._inner.poll()

    def wait(self, timeout: Optional[float] = None) -> int:
        try:
            rep = self._inner.wait(timeout=timeout)
        except TimeoutError as exc:
            raise subprocess.TimeoutExpired(self.args, timeout or 0.0) from exc
        self._last_report = rep
        return rep.exit_code if rep.exit_code is not None else -1

    def communicate(self, timeout: Optional[float] = None) -> Tuple[str, str]:
        self.wait(timeout=timeout)
        rep = self.report
        if rep is None:
            return "", ""
        return rep.stdout or "", rep.stderr or ""

    def terminate(self) -> None:
        """发送优雅终止信号（宽限后由 Rust 自动强杀整棵进程树）。"""
        self._inner.cancel()

    def kill(self) -> None:
        """立即强杀整棵进程树。"""
        self._inner.kill_tree(wait=True, timeout=5.0)

    def kill_tree(self, wait: bool = True, timeout: float = 5.0) -> Optional[ExitReport]:
        rep = self._inner.kill_tree(wait=wait, timeout=timeout)
        if rep is not None:
            self._last_report = rep
        return rep

    def __enter__(self) -> "CompatPopen":
        return self

    def __exit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> bool:
        if self._inner.is_running:
            self.kill_tree(wait=True, timeout=5.0)
        return False

    def __repr__(self) -> str:
        return f"CompatPopen(pid={self.pid!r}, returncode={self.returncode!r})"


class ProcessManager:
    """对齐 `markrunner.process_manager._ProcessManager` 的 Drop-in 实现。"""

    TimeoutExpired = subprocess.TimeoutExpired
    run = staticmethod(subprocess.run)

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._by_pid: Dict[int, CompatPopen] = {}

    def Popen(
        self,
        cmd: CommandArg,
        *,
        cwd: Optional[Union[str, os.PathLike]] = None,
        env: Optional[Mapping[str, str]] = None,
        shell: Union[bool, str] = False,
        stdout: Any = None,
        stderr: Any = None,
        on_output: Optional[Callable[[str, str], Any]] = None,
        total_timeout_secs: int = 0,
        idle_timeout_secs: int = 0,
        graceful_cancel_secs: int = 15,
        cleanup_tree_on_exit: bool = True,
        **_ignored_kwargs: Any,
    ) -> CompatPopen:
        """按 `subprocess.Popen` 习惯拉起受控进程树。

        - `stdout=None`（默认）时，通过流式回调实时透传到当前进程 `sys.stdout`/`sys.stderr`；
        - `stdout=subprocess.PIPE` 或 `stderr=subprocess.PIPE` 时，自动捕获并通过 `communicate()` 返回；
        - `stdout=subprocess.DEVNULL` 时静默丢弃输出。
        """
        capture_output = stdout == subprocess.PIPE or stderr == subprocess.PIPE
        forward_stdout = stdout is None
        forward_stderr = stderr is None or (stderr == subprocess.STDOUT and forward_stdout)

        def _default_output(stream: str, chunk: str) -> None:
            if on_output is not None:
                on_output(stream, chunk)
            if stream == "stdout" and forward_stdout:
                try:
                    sys.stdout.write(chunk)
                    sys.stdout.flush()
                except Exception:
                    pass
            elif stream == "stderr" and forward_stderr:
                target = sys.stdout if stderr == subprocess.STDOUT else sys.stderr
                try:
                    target.write(chunk)
                    target.flush()
                except Exception:
                    pass

        need_callback = on_output is not None or forward_stdout or forward_stderr

        if isinstance(cmd, (list, tuple)):
            cmd_arg: CommandArg = [os.fspath(part) for part in cmd]
            shell_name = "auto"
        else:
            cmd_arg = str(cmd)
            shell_name = shell if isinstance(shell, str) else "auto"

        env_dict: Optional[Dict[str, str]] = None
        clear_env = False
        if env is not None:
            # 对齐 subprocess.Popen(env=...)：传入 env 时以调用方提供的字典作为完整环境。
            env_dict = {str(k): str(v) for k, v in env.items()}
            clear_env = True

        cwd_str = os.fspath(cwd) if cwd is not None else None
        inner = spawn(
            cmd_arg,
            shell=shell_name,
            cwd=cwd_str,
            env=env_dict,
            clear_env=clear_env,
            total_timeout_secs=int(total_timeout_secs),
            idle_timeout_secs=int(idle_timeout_secs),
            graceful_cancel_secs=int(graceful_cancel_secs),
            cleanup_tree_on_exit=bool(cleanup_tree_on_exit),
            capture_output=capture_output,
            on_output=_default_output if need_callback else None,
        )
        proc = CompatPopen(cmd_arg, inner, capture_output=capture_output)
        if proc.pid is not None:
            with self._lock:
                self._by_pid[proc.pid] = proc
        return proc

    def _lookup(self, proc_or_pid: Any) -> Optional[CompatPopen]:
        if isinstance(proc_or_pid, CompatPopen):
            return proc_or_pid
        if isinstance(proc_or_pid, ManagedProcess):
            return CompatPopen("", proc_or_pid)
        pid = getattr(proc_or_pid, "pid", None)
        if pid is None:
            try:
                pid = int(proc_or_pid)
            except (TypeError, ValueError):
                return None
        with self._lock:
            return self._by_pid.get(int(pid))

    def close_job(self, proc_or_pid: Any) -> None:
        """注销本地进程跟踪表（Rust 底层会在进程树退出时自动释放 Win32 Job 句柄，无泄漏风险）。"""
        pid = getattr(proc_or_pid, "pid", None)
        if pid is None:
            try:
                pid = int(proc_or_pid)
            except (TypeError, ValueError):
                return
        with self._lock:
            self._by_pid.pop(int(pid), None)

    def kill_tree(self, proc_or_pid: Any, exit_code: int = 1) -> None:
        """立即强制清理整棵进程树（幂等）。"""
        self.cleanup_tree(proc_or_pid, exit_code=exit_code, force=True)

    def cleanup_tree(self, proc_or_pid: Any, exit_code: int = 1, force: bool = True) -> None:
        """统一清理框架托管的进程树，支持正常结束、异常退出与取消后的幂等兜底。"""
        _ = exit_code
        proc = self._lookup(proc_or_pid)
        if proc is None:
            return
        try:
            if force:
                proc.kill_tree(wait=True, timeout=5.0)
            else:
                proc.terminate()
        finally:
            self.close_job(proc)


subprocessx = ProcessManager()
