#!/usr/bin/env bash
# Run the embedding-backend bench on the backend box (invoked via SSM
# from .github/workflows/bench-embed.yml as hatch).
#
# Uses a DEDICATED, standalone venv (~/workspace/embed-bench/venv):
# pip installs land only there and can never break the live jv-embed
# service's environment (a bridged venv would shadow bench-env's
# numpy-1.x-era sklearn/scipy with numpy 2 and break imports). The
# bench process is separate from the running sidecar and never
# restarts or reconfigures it.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$REPO_ROOT"

BENCH_HOME="$HOME/workspace/embed-bench"
VENV="$BENCH_HOME/venv"
BASE_PY="$HOME/workspace/ocr-bench/bench-env/bin/python"
mkdir -p "$BENCH_HOME"

if [ ! -x "$VENV/bin/python" ]; then
  echo "→ creating bench venv at $VENV"
  if [ -x "$BASE_PY" ]; then
    "$BASE_PY" -m venv "$VENV"
  else
    python3 -m venv "$VENV"
  fi
fi

echo "→ installing bench dependencies"
"$VENV/bin/pip" install -q --upgrade pip
# Matched CUDA-13 set: ORT 1.32 (CUDA 13 build) + TensorRT 10.16
# (cu13 payload, libnvinfer.so.10). The first bench run mixed
# tensorrt-cu12 with the CUDA-13 ORT and the TRT EP failed to load.
"$VENV/bin/pip" install -q \
  torch sentence-transformers transformers \
  "onnxruntime-gpu==1.32.0" onnx "tensorrt-cu13==10.16.1.11"

# ORT's TRT/CUDA EPs dlopen libnvinfer/libcurand/etc. from the pip
# NVIDIA payloads; put every nvidia lib dir + tensorrt_libs on the
# loader path (the first run missed nvidia/curand/lib).
SITE_PACKAGES="$("$VENV/bin/python" -c 'import site; print(site.getsitepackages()[0])')"
NV_LIBS="$(ls -d "$SITE_PACKAGES"/nvidia/*/lib 2>/dev/null | paste -sd: -)"
export LD_LIBRARY_PATH="$SITE_PACKAGES/tensorrt_libs:$NV_LIBS:${LD_LIBRARY_PATH:-}"
echo "→ LD_LIBRARY_PATH=$LD_LIBRARY_PATH"

echo "→ EP preflight (fail fast if TRT/CUDA EPs cannot load)"
"$VENV/bin/python" - <<'PYEOF'
import onnxruntime as ort
providers = ort.get_available_providers()
print("available providers:", providers)
missing = [p for p in ("TensorrtExecutionProvider", "CUDAExecutionProvider") if p not in providers]
if missing:
    import subprocess, glob, os
    for lib in glob.glob(os.path.join(os.path.dirname(ort.__file__), "capi", "libonnxruntime_providers_*.so")):
        print(subprocess.run(["ldd", lib], capture_output=True, text=True).stdout)
    raise SystemExit(f"EP preflight FAILED, missing: {missing}")
print("EP preflight OK")
PYEOF

echo "→ GPU state before bench"
nvidia-smi --query-gpu=name,memory.total,memory.used,utilization.gpu --format=csv,noheader || true

echo "→ running bench"
set +e
"$VENV/bin/python" tools/embed/bench_embed_backends.py --out "$BENCH_HOME/bench-report.json"
BENCH_EXIT=$?
set -e
echo "→ bench exit code: $BENCH_EXIT"

echo "→ staging report to S3"
aws s3 cp "$BENCH_HOME/bench-report.json" \
  "s3://indian-tribunal-judgments-lex-149/_bootstrap/jv-bench/bench-report.json" \
  || echo "⚠ S3 staging failed; report is in the SSM output above"
echo "✓ bench complete"
exit $BENCH_EXIT
