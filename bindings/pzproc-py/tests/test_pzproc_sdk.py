"""pzproc Python SDK 全链路真实进程树验证套件（零第三方依赖，Python 3.8 ~ 3.13 通用）。

验证项：
1. argv 与 shell 执行、UTF-8 中文流式回调 (`on_output`)、输出捕获 (`capture_output`)；
2. 多级子/孙进程树在 `total_timeout_secs` 超时后被 Win32 Job Object / Unix 进程组完整连根清扫；
3. `idle_timeout_secs` 无输出静默超时回收；
4. 外部看门狗线程跨线程调用 `CancelHandle.cancel()` / `force_kill()`（验证 GIL 释放与秒级中断）；
5. `cleanup_tree_on_exit=True` 在主进程正常退出后清扫残留孙进程；
6. `pzproc.spawn()` 非阻塞 `ManagedProcess` 句柄（`pid`/`poll`/`wait(timeout)`/`kill_tree`/`with` 上下文）；
7. `pzproc.compat.subprocessx` 模拟 `markrunner/xrun/worker/batch_runner.py` 完整无缝替换验证。
"""

from __future__ import annotations

import os
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path

import pzproc
from pzproc.compat import ProcessManager, subprocessx


def is_pid_alive(pid: int) -> bool:
    """跨平台准确检测指定 PID 是否仍存活（Windows 用 OpenProcess+GetExitCodeProcess）。"""
    if pid <= 0:
        return False
    if os.name == "nt":
        import ctypes

        PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
        STILL_ACTIVE = 259
        kernel32 = ctypes.windll.kernel32
        handle = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, int(pid))
        if not handle:
            return False
        try:
            exit_code = ctypes.c_ulong(0)
            if kernel32.GetExitCodeProcess(handle, ctypes.byref(exit_code)) == 0:
                return False
            return exit_code.value == STILL_ACTIVE
        finally:
            kernel32.CloseHandle(handle)
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        return True


def wait_pid_dead(pid: int, timeout: float = 3.0) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if not is_pid_alive(pid):
            return True
        time.sleep(0.05)
    return not is_pid_alive(pid)


# 子进程脚本：再拉起一个沉睡 30s 的孙进程并把孙进程 PID 写进指定文件
GRANDCHILD_SPAWNER = """
import subprocess, sys, time
pid_file, parent_sleep = sys.argv[1], float(sys.argv[2])
gc = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(30)"])
with open(pid_file, "w", encoding="utf-8") as f:
    f.write(str(gc.pid))
    f.flush()
print(f"GRANDCHILD_PID={gc.pid}", flush=True)
if parent_sleep > 0:
    time.sleep(parent_sleep)
"""


class TestPzprocSDK(unittest.TestCase):
    def test_01_version_and_streaming_utf8_output(self) -> None:
        self.assertTrue(pzproc.version().startswith("0."))
        events = []
        started_pids = []

        script = (
            "import sys; "
            "print('你好-pzproc-stdout', flush=True); "
            "print('告警-pzproc-stderr', file=sys.stderr, flush=True)"
        )
        rep = pzproc.run(
            [sys.executable, "-c", script],
            env={"PYTHONIOENCODING": "utf-8"},
            capture_output=True,
            on_started=lambda pid: started_pids.append(pid),
            on_output=lambda stream, chunk: events.append((stream, chunk)),
        )

        self.assertTrue(rep.is_success)
        self.assertEqual(rep.exit_code, 0)
        self.assertIsNotNone(rep.pid)
        self.assertEqual(started_pids, [rep.pid])
        self.assertIn("你好-pzproc-stdout", rep.stdout or "")
        self.assertIn("告警-pzproc-stderr", rep.stderr or "")
        joined_out = "".join(c for s, c in events if s == "stdout")
        joined_err = "".join(c for s, c in events if s == "stderr")
        self.assertIn("你好-pzproc-stdout", joined_out)
        self.assertIn("告警-pzproc-stderr", joined_err)
        self.assertEqual(rep.to_dict()["is_success"], True)

    def test_02_shell_mode_preserves_quoted_executable(self) -> None:
        cmd = f'"{sys.executable}" -c "print(123 + 456)"'
        rep = pzproc.run(cmd, shell="auto", capture_output=True)
        self.assertTrue(rep.is_success, repr(rep))
        self.assertIn("579", rep.stdout or "")

    def test_03_total_timeout_sweeps_grandchild_tree(self) -> None:
        with tempfile.TemporaryDirectory(prefix="pzproc-gc-") as td:
            pid_file = Path(td) / "gc.pid"
            rep = pzproc.run(
                [sys.executable, "-c", GRANDCHILD_SPAWNER, str(pid_file), "30"],
                total_timeout_secs=2,
                graceful_cancel_secs=1,
                capture_output=True,
            )
            self.assertTrue(rep.timed_out, repr(rep))
            self.assertFalse(rep.is_success)
            self.assertTrue(pid_file.is_file(), f"未产出孙进程 PID 文件: stdout={rep.stdout!r} stderr={rep.stderr!r}")
            gc_pid = int(pid_file.read_text(encoding="utf-8").strip())
            self.assertTrue(wait_pid_dead(gc_pid), f"孙进程 PID={gc_pid} 未随进程树一起被清理！")

    def test_04_idle_timeout_kills_silent_process(self) -> None:
        script = "import time; print('start', flush=True); time.sleep(20)"
        t0 = time.monotonic()
        rep = pzproc.run(
            [sys.executable, "-c", script],
            idle_timeout_secs=1,
            graceful_cancel_secs=1,
        )
        elapsed = time.monotonic() - t0
        self.assertTrue(rep.idle_timed_out, repr(rep))
        self.assertLess(elapsed, 8.0)

    def test_05_external_cancel_handle_releases_gil_and_kills_tree(self) -> None:
        with tempfile.TemporaryDirectory(prefix="pzproc-cancel-") as td:
            pid_file = Path(td) / "gc.pid"
            handle = pzproc.CancelHandle()

            def watchdog() -> None:
                deadline = time.monotonic() + 5.0
                while not pid_file.is_file() and time.monotonic() < deadline:
                    time.sleep(0.05)
                time.sleep(0.1)
                handle.force_kill()

            t = threading.Thread(target=watchdog, daemon=True)
            t.start()
            t0 = time.monotonic()
            rep = pzproc.run(
                [sys.executable, "-c", GRANDCHILD_SPAWNER, str(pid_file), "30"],
                total_timeout_secs=30,
                graceful_cancel_secs=10,
                cancel_handle=handle,
            )
            elapsed = time.monotonic() - t0
            t.join(timeout=3.0)

            self.assertTrue(handle.is_cancelled)
            self.assertTrue(rep.cancelled, repr(rep))
            self.assertLess(elapsed, 5.0, "force_kill 应跳过 10s 优雅等待窗口立即强杀")
            gc_pid = int(pid_file.read_text(encoding="utf-8").strip())
            self.assertTrue(wait_pid_dead(gc_pid), f"force_kill 后孙进程 PID={gc_pid} 仍存活！")

    def test_06_cleanup_tree_on_exit_sweeps_lingering_grandchild(self) -> None:
        with tempfile.TemporaryDirectory(prefix="pzproc-sweep-") as td:
            pid_file = Path(td) / "gc.pid"
            # 父进程 0s 直接正常退出，但留下了沉睡 30s 的孙进程
            rep = pzproc.run(
                [sys.executable, "-c", GRANDCHILD_SPAWNER, str(pid_file), "0"],
                cleanup_tree_on_exit=True,
            )
            self.assertTrue(rep.is_success, repr(rep))
            gc_pid = int(pid_file.read_text(encoding="utf-8").strip())
            self.assertTrue(wait_pid_dead(gc_pid), f"父进程正常退出后残留孙进程 PID={gc_pid} 未被清理！")

    def test_07_managed_process_spawn_poll_wait_timeout_and_context(self) -> None:
        with tempfile.TemporaryDirectory(prefix="pzproc-spawn-") as td:
            pid_file = Path(td) / "gc.pid"
            with pzproc.spawn(
                [sys.executable, "-c", GRANDCHILD_SPAWNER, str(pid_file), "30"],
                capture_output=True,
            ) as proc:
                self.assertIsNotNone(proc.pid)
                self.assertTrue(proc.is_running)
                self.assertIsNone(proc.poll())

                with self.assertRaises(TimeoutError):
                    proc.wait(timeout=0.2)
                # wait 超时不应自动杀进程
                self.assertTrue(proc.is_running)

                deadline = time.monotonic() + 5.0
                while not pid_file.is_file() and time.monotonic() < deadline:
                    time.sleep(0.05)
                gc_pid = int(pid_file.read_text(encoding="utf-8").strip())
                self.assertTrue(is_pid_alive(gc_pid))

            # 离开 with 块自动 kill_tree
            self.assertFalse(proc.is_running)
            self.assertIsNotNone(proc.returncode)
            self.assertTrue(wait_pid_dead(gc_pid), f"离开 with 块后孙进程 PID={gc_pid} 未被清理！")

        # 启动不存在的程序应立即抛出 OSError
        with self.assertRaises(OSError):
            pzproc.spawn(["__definitely_nonexistent_pzproc_binary_xyz__"])

    def test_08_markrunner_compat_subprocessx_drop_in(self) -> None:
        """模拟 markrunner/xrun/worker/batch_runner.py 的真实调用方式：
        subprocessx.Popen + 后台看门狗线程 kill_tree + finally 幂等 cleanup_tree。
        """
        pm = ProcessManager()
        # 1) 正常执行 + communicate()
        ok_proc = pm.Popen(
            [sys.executable, "-c", "import os; print('MR_ENV=' + os.environ.get('MR_FLAG', ''))"],
            env={**os.environ, "MR_FLAG": "rust-powered"},
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        out, err = ok_proc.communicate(timeout=10.0)
        self.assertEqual(ok_proc.returncode, 0)
        self.assertIn("MR_ENV=rust-powered", out)
        self.assertEqual(err, "")
        pm.cleanup_tree(ok_proc)
        pm.cleanup_tree(ok_proc)  # 重复调用幂等安全

        # 2) 看门狗线程中途 kill_tree 强杀卡死批次（含孙进程）
        with tempfile.TemporaryDirectory(prefix="pzproc-mr-") as td:
            pid_file = Path(td) / "gc.pid"
            proc = subprocessx.Popen(
                [sys.executable, "-c", GRANDCHILD_SPAWNER, str(pid_file), "30"],
                cwd=td,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            self.assertIsNotNone(proc.pid)

            def mr_watchdog() -> None:
                deadline = time.monotonic() + 5.0
                while not pid_file.is_file() and time.monotonic() < deadline:
                    time.sleep(0.05)
                time.sleep(0.1)
                subprocessx.kill_tree(proc)

            wd = threading.Thread(target=mr_watchdog, daemon=True)
            wd.start()
            try:
                rc = proc.wait()
            finally:
                wd.join(timeout=3.0)
                subprocessx.cleanup_tree(proc)

            self.assertNotEqual(rc, 0)
            self.assertIsNotNone(proc.report)
            self.assertTrue(proc.report.cancelled)
            gc_pid = int(pid_file.read_text(encoding="utf-8").strip())
            self.assertTrue(wait_pid_dead(gc_pid), f"markrunner compat kill_tree 后孙进程 PID={gc_pid} 仍存活！")


if __name__ == "__main__":
    print(f"Running pzproc SDK tests on Python {sys.version.split()[0]} ({sys.executable})")
    unittest.main(verbosity=2)
