# `pzproc` Python SDK (`PyO3 abi3-py38`)

基于 Rust [`pzproc-core`](../../crates/pzproc-core) 构建的跨平台受控进程树管理 SDK。一份 `cp38-abi3` wheel 可直接兼容 Python 3.8 ~ 3.14+，零 `pywin32` / `psutil` 依赖，供 `markrunner` 等 Python 框架直接复用。

## 平台兼容性

- **Windows x64**：支持 **Windows 7 SP1 x64 及以上**（`x86_64-pc-windows-msvc` 构建阶段通过 `build.rs` 自动链接 `third-party/yy-thunks/x64/YY_Thunks_for_Win7.obj` 并设置 `/SUBSYSTEM:WINDOWS,6.01`，PE 导入表无任何 Win8+/Win10+ 专属 API）。
- **Linux x86_64**：支持 **manylinux2014（glibc ≥ 2.17）** 及以上（CentOS 7 / Ubuntu 18.04+ / Debian 9+ / Alpine glibc 等）。

## 构建 Wheel

```powershell
cd F:\Code\PzAuto\NG\pzproc\bindings\pzproc-py
maturin build --release --out dist
```

## 快速用法

### 1. 原生流式运行 + 进程树超时回收

```python
import pzproc

report = pzproc.run(
    ["python", "-m", "pytest", "-q"],
    cwd="/path/to/repo",
    total_timeout_secs=300,
    idle_timeout_secs=120,
    on_output=lambda stream, chunk: print(f"[{stream}] {chunk}", end=""),
)
print(report.is_success, report.exit_code, report.duration_ms)
```

### 2. 非阻塞句柄 + 外部看门狗强杀整棵进程树

```python
import pzproc

proc = pzproc.spawn(["python", "-m", "pytest"], cwd="/path/to/repo")
try:
    report = proc.wait(timeout=60.0)
except TimeoutError:
    proc.kill_tree()  # Win32 Job Object / Unix killpg 原子清扫整棵子/孙进程树
```

### 3. `markrunner` 现有 `subprocessx` 无缝兼容层

```python
from pzproc.compat import subprocessx

proc = subprocessx.Popen(["python", "-m", "pytest"], cwd=workdir, env=env)
try:
    returncode = proc.wait()
finally:
    subprocessx.cleanup_tree(proc)
```
