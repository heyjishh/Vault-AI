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
  "onnxruntime-gpu==1.32.0" onnx "tensorrt-cu13==10.16.1.11" \
  nvidia-cudnn-cu13 nvidia-curand nvidia-cublas \
  nvidia-cuda-runtime nvidia-cufft

# ORT's TRT/CUDA EPs dlopen libnvinfer/libcurand/etc. from the pip
# NVIDIA payloads; put every nvidia lib dir + tensorrt_libs on the
# loader path (the first run missed nvidia/curand/lib).
SITE_PACKAGES="$("$VENV/bin/python" -c 'import site; print(site.getsitepackages()[0])')"
NV_LIBS="$(ls -d "$SITE_PACKAGES"/nvidia/*/lib 2>/dev/null | paste -sd: -)"
export LD_LIBRARY_PATH="$SITE_PACKAGES/tensorrt_libs:$NV_LIBS:${LD_LIBRARY_PATH:-}"
echo "→ LD_LIBRARY_PATH=$LD_LIBRARY_PATH"

echo "→ EP preflight (create real sessions; get_available_providers lies)"
"$VENV/bin/python" - <<'PYEOF'
import glob, os, subprocess, sys

import numpy as np
import onnx
import onnxruntime as ort
from onnx import TensorProto, helper

print("available providers:", ort.get_available_providers())
# Tiny identity-ish model: session creation forces the EP shared
# libraries to actually load (get_available_providers only lists
# compiled-in EPs and passed while libcurand was missing).
node = helper.make_node("Relu", ["x"], ["y"])
graph = helper.make_graph(
    [node],
    "preflight",
    [helper.make_tensor_value_info("x", TensorProto.FLOAT, [1, 4])],
    [helper.make_tensor_value_info("y", TensorProto.FLOAT, [1, 4])],
)
model = helper.make_model(graph, opset_imports=[helper.make_opsetid("", 14)])
path = "/tmp/ep-preflight.onnx"
onnx.save(model, path)

failed = []
for ep in ("TensorrtExecutionProvider", "CUDAExecutionProvider"):
    try:
        sess = ort.InferenceSession(path, providers=[ep, "CPUExecutionProvider"])
        active = sess.get_providers()
        out = sess.run(None, {"x": np.ones((1, 4), dtype=np.float32)})[0]
        ok = active[0] == ep and out.shape == (1, 4)
        print(f"{ep}: active={active} run_ok={ok}")
        if not ok:
            failed.append(ep)
    except Exception as e:
        print(f"{ep}: FAILED to create/run session: {e}")
        failed.append(ep)
if failed:
    for lib in sorted(glob.glob(os.path.join(os.path.dirname(ort.__file__), "capi", "libonnxruntime_providers_*.so"))):
        print(f"--- ldd {lib} ---")
        print(subprocess.run(["ldd", lib], capture_output=True, text=True).stdout)
    sys.exit(f"EP preflight FAILED: {failed}")
print("EP preflight OK")
PYEOF

echo "→ GPU state before bench"
nvidia-smi --query-gpu=name,memory.total,memory.used,utilization.gpu --format=csv,noheader || true

free -m | head -2

echo "→ running bench"
set +e
# Bench-only TRT envelope: production packs of ~1,200-char chunks
# stay under seq 640 at any batch the char cap allows; the full
# 256x1024 profile is the production default in the sidecar.
EMBED_TRT_PROFILE_MAX=256x640 \
  "$VENV/bin/python" tools/embed/bench_embed_backends.py --out "$BENCH_HOME/bench-report.json"
BENCH_EXIT=$?
set -e
echo "→ bench exit code: $BENCH_EXIT"
# Per-backend failures are data in the report, not harness
# failure: if a report exists, the run produced its deliverable.
if [ -f "$BENCH_HOME/bench-report.json" ]; then BENCH_EXIT=0; fi

echo "→ staging report to S3"
AWS_BIN="$(command -v aws || true)"
[ -z "$AWS_BIN" ] && [ -x /usr/local/bin/aws ] && AWS_BIN=/usr/local/bin/aws
[ -z "$AWS_BIN" ] && [ -x /usr/bin/aws ] && AWS_BIN=/usr/bin/aws
if [ -n "$AWS_BIN" ]; then
  "$AWS_BIN" s3 cp "$BENCH_HOME/bench-report.json" \
    "s3://indian-tribunal-judgments-lex-149/_bootstrap/jv-bench/bench-report.json" \
    || echo "⚠ S3 staging failed; report is in the SSM output above"
else
  echo "⚠ aws CLI not found on box; report is in the SSM output above"
fi
echo "✓ bench complete"
exit $BENCH_EXIT
