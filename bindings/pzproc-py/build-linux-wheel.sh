#!/usr/bin/env bash
set -euo pipefail

IMAGE="${MATURIN_IMAGE:-ghcr.io/pyo3/maturin:latest}"
COMPAT="${MANYLINUX_COMPAT:-manylinux2014}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PZPROC_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
mkdir -p "${SCRIPT_DIR}/dist"

echo "==> [1/3] Running pzproc-core Rust unit tests on Linux ..."
docker run --rm \
  --entrypoint /bin/bash \
  -v "${PZPROC_ROOT}:/io" \
  -w /io \
  -e "CARGO_TARGET_DIR=/tmp/pzproc-linux-target" \
  "${IMAGE}" \
  -lc "cargo test --workspace"

echo "==> [2/3] Building Linux ${COMPAT} cp38-abi3 wheel using ${IMAGE} ..."
docker run --rm \
  -v "${PZPROC_ROOT}:/io" \
  -w /io/bindings/pzproc-py \
  -e "CARGO_TARGET_DIR=/tmp/pzproc-linux-target" \
  "${IMAGE}" \
  build --release \
  --compatibility "${COMPAT}" \
  --interpreter /opt/python/cp39-cp39/bin/python \
  --out /io/bindings/pzproc-py/dist

WHEEL_NAME="$(ls -t "${SCRIPT_DIR}"/dist/pzproc-*-cp38-abi3-*linux*.whl | head -n 1 | xargs basename)"
echo "==> Built Linux wheel: ${WHEEL_NAME}"

echo "==> [3/3] Verifying ${WHEEL_NAME} on Linux Python 3.9 & 3.12 ..."
docker run --rm \
  --entrypoint /bin/bash \
  -v "${PZPROC_ROOT}:/io" \
  "${IMAGE}" \
  -lc "
    set -euo pipefail
    for py in /opt/python/cp39-cp39/bin/python /opt/python/cp312-cp312/bin/python; do
      if [ -x \"\$py\" ]; then
        echo \"--- Testing with \$py ---\"
        venv=\"/tmp/verify-\$(basename \$(dirname \$(dirname \$py)))\"
        rm -rf \"\$venv\"
        \"\$py\" -m venv \"\$venv\"
        \"\$venv/bin/pip\" install --quiet --no-deps \"/io/bindings/pzproc-py/dist/${WHEEL_NAME}\"
        \"\$venv/bin/python\" /io/bindings/pzproc-py/tests/test_pzproc_sdk.py
      fi
    done
  "
