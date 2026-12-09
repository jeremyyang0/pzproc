"""pzproc Python SDK（基于 Rust `pzproc-core` + PyO3 `abi3-py38`）。

提供两层接口：
1. 原生接口：`run()`、`spawn()`、`ManagedProcess`、`CancelHandle`、`ExitReport`；
2. 存量兼容层：`pzproc.compat.ProcessManager` / `pzproc.compat.subprocessx`，
   可直接平滑替换 `markrunner.process_manager.subprocessx`，摆脱 `pywin32` 与 `psutil` 依赖。
"""

from pzproc._pzproc import (
    CancelHandle,
    ExitReport,
    ManagedProcess,
    run,
    spawn,
    version,
)
from pzproc.compat import CompatPopen, ProcessManager, subprocessx

__version__ = version()
__all__ = [
    "CancelHandle",
    "CompatPopen",
    "ExitReport",
    "ManagedProcess",
    "ProcessManager",
    "__version__",
    "run",
    "spawn",
    "subprocessx",
    "version",
]
