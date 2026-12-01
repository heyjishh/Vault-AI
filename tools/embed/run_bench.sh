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
"$VENV/bin/pip" install -q \
  torch sentence-transformers transformers \
  onnxruntime-gpu onnx tensorrt-cu12

# ORT's TensorRT EP dlopens libnvinfer from the pip tensorrt-cu12
# payload; put the venv's TRT + NVIDIA lib dirs on the loader path
# so the EP is found regardless of ORT's preload behaviour.
SITE_PACKAGES="$("$VENV/bin/python" -c 'import site; print(site.getsitepackages()[0])')"
export LD_LIBRARY_PATH="$SITE_PACKAGES/tensorrt_libs:$SITE_PACKAGES/nvidia/cudnn/lib:$SITE_PACKAGES/nvidia/cublas/lib:${LD_LIBRARY_PATH:-}"
echo "→ LD_LIBRARY_PATH=$LD_LIBRARY_PATH"

echo "→ GPU state before bench"
nvidia-smi --query-gpu=name,memory.total,memory.used,utilization.gpu --format=csv,noheader || true

echo "→ running bench"
"$VENV/bin/python" tools/embed/bench_embed_backends.py --out "$BENCH_HOME/bench-report.json"

echo "→ staging report to S3"
aws s3 cp "$BENCH_HOME/bench-report.json" \
  "s3://indian-tribunal-judgments-lex-149/_bootstrap/jv-bench/bench-report.json" \
  || echo "⚠ S3 staging failed; report is in the SSM output above"
echo "✓ bench complete"
