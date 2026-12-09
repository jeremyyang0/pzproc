<#
.SYNOPSIS
    使用官方 PyO3 maturin (manylinux2014 / glibc 2.17) Docker 镜像在 Linux 环境中编译
    跨发行版、跨 Python 3.8+ 的 `cp38-abi3` Linux Wheel，并在容器内用多版本 Python 运行全部进程树测试。

.EXAMPLE
    .\build-linux-wheel.ps1
    .\build-linux-wheel.ps1 -Compatibility manylinux2014
#>
param(
    [string]$Image = "ghcr.io/pyo3/maturin:latest",
    [string]$Compatibility = "manylinux2014",
    [switch]$SkipVerify
)

$ErrorActionPreference = "Stop"
$PzprocRoot = (Resolve-Path "$PSScriptRoot\..\..").Path
$DistDir = Join-Path $PSScriptRoot "dist"
New-Item -ItemType Directory -Force -Path $DistDir | Out-Null

Write-Host "==> [1/3] Running pzproc-core Rust unit tests on Linux ..."
docker run --rm `
    --entrypoint /bin/bash `
    -v "${PzprocRoot}:/io" `
    -w /io `
    -e "CARGO_TARGET_DIR=/tmp/pzproc-linux-target" `
    $Image `
    -lc "cargo test --workspace"
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "==> [2/3] Building Linux $Compatibility cp38-abi3 wheel using $Image ..."
docker run --rm `
    -v "${PzprocRoot}:/io" `
    -w /io/bindings/pzproc-py `
    -e "CARGO_TARGET_DIR=/tmp/pzproc-linux-target" `
    $Image `
    build --release `
    --compatibility $Compatibility `
    --interpreter /opt/python/cp39-cp39/bin/python `
    --out /io/bindings/pzproc-py/dist

if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$Wheel = Get-ChildItem -Path $DistDir -Filter "pzproc-*-cp38-abi3-*linux*.whl" |
    Sort-Object LastWriteTime -Descending | Select-Object -First 1
if (-not $Wheel) {
    throw "未在 $DistDir 找到 Linux wheel 产物"
}
Write-Host "==> Built Linux wheel: $($Wheel.Name) ($($Wheel.Length) bytes)"

if (-not $SkipVerify) {
    Write-Host "==> [3/3] Verifying $($Wheel.Name) inside Linux container (Python 3.9 & 3.12) ..."
    $VerifyScript = @"
set -euo pipefail
for py in /opt/python/cp39-cp39/bin/python /opt/python/cp312-cp312/bin/python; do
  if [ -x "`$py" ]; then
    echo "--- Testing with `$py ---"
    venv="/tmp/verify-`$(basename `$(dirname `$(dirname `$py)))"
    rm -rf "`$venv"
    "`$py" -m venv "`$venv"
    "`$venv/bin/pip" install --quiet --no-deps "/io/bindings/pzproc-py/dist/$($Wheel.Name)"
    "`$venv/bin/python" /io/bindings/pzproc-py/tests/test_pzproc_sdk.py
  fi
done
"@
    docker run --rm `
        --entrypoint /bin/bash `
        -v "${PzprocRoot}:/io" `
        $Image `
        -lc $VerifyScript
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}
Write-Host "==> Linux wheel build & verification complete!"
