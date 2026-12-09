# pzproc — 跨平台受控进程树管理底座（Rust + CLI + Python SDK）

`pzproc` 将跨平台子进程与进程树管控能力收口为单一 Rust 底座，采用 **「一核三壳」** 结构：

- **`crates/pzproc-core`**：核心 Rust 库，提供：
  - **Windows（兼容 Windows 7 SP1 x64 及以上）**：Win32 Job Object（`KILL_ON_JOB_CLOSE`）+ `CREATE_NEW_PROCESS_GROUP` + `NORMAL_PRIORITY_CLASS` + `CTRL_BREAK_EVENT` 优雅中断 + `TerminateJobObject` 原子清扫整棵进程树；`pzproc-cli` 与 `pzproc-py` 在 `x86_64-pc-windows-msvc` 下默认链接 MIT 协议的 `YY-Thunks v1.2.3`（`third-party/yy-thunks/x64/YY_Thunks_for_Win7.obj`），并将 PE 子系统最低版本锁定为 `6.01`，消除现代 Rust `std` 引入的 Win8+/Win10+ 导入符号（如 `ProcessPrng`、`WaitOnAddress`、`GetSystemTimePreciseAsFileTime`）。
  - **Linux / Unix**：独立进程组（`setpgid`）+ `PR_SET_PDEATHSIG(SIGKILL)` + `SIGINT`/`SIGTERM` → `killpg(SIGKILL)`；
  - 总超时、无输出静默超时、`cleanup_tree_on_exit` 残留孙进程清扫、`CancelHandle`（支持优雅取消 `cancel()` 与立即强杀 `force_kill()`）、UTF-8/GB18030 智能解码流式输出。
- **`crates/pzproc-cli`**：独立 CLI（支持 `--ndjson` 结构化事件流），便于 Node.js / Shell / 运维脚本调用。
- **`bindings/pzproc-py`**：基于 PyO3（`abi3-py38`）的跨平台 Python SDK（零 `pywin32` / `psutil` 依赖），提供原生 `run()` / `spawn()` / `ManagedProcess` / `CancelHandle` 接口，以及兼容 `subprocess.Popen` 与 `markrunner` 的 `pzproc.compat.subprocessx` 适配层。

> 关联项目：[jeremyyang0/pzagent-ng](https://github.com/jeremyyang0/pzagent-ng)（Rust 单机桥接端） · [jeremyyang0/testx-ng](https://github.com/jeremyyang0/testx-ng)（Go 平台执行内核与 Web 控制台）

## 快速开始

### Rust 核心库与 CLI

```bash
cargo test --workspace
cargo run -p pzproc-cli -- run --ndjson --timeout 15 -- echo "hello pzproc"
```

### 构建 Python SDK Wheel（Python 3.8 ~ 3.14+ 通用 `cp38-abi3`）

```powershell
# Windows wheel (cp38-abi3-win_amd64)
cd bindings/pzproc-py
maturin build --release --out dist

# Linux 跨发行版 wheel (manylinux2014 / glibc 2.17，通过 Docker 自动编译并多版本验证)
.\build-linux-wheel.ps1
# 或 Linux/macOS 主机：
./build-linux-wheel.sh
```
