#!/bin/bash
# Phase C on-instance setup — idempotent. Run by orchestrator user-data
# (or by hand over SSM) on the Deep Learning AMI (Ubuntu 22.04).
#
# Env (set by user-data; all optional for manual runs):
#   MODE            extract|embed (embed skips the 63GB LLM download)
#   MODEL_SNAPSHOT  1 if a model EBS snapshot volume is attached (/dev/sdf)
#   MODEL_DIR       default /opt/phasec/gpt-oss-120b
#   BUCKET/SHARD_PREFIX  when set, heartbeat.json is refreshed in S3 at
#                   each milestone so orchestrator stuck-detection (30min)
#                   never fires during a healthy setup.
#
# Model strategy: snapshot volume if attached, else existing MODEL_DIR,
# else Hugging Face download of openai/gpt-oss-120b (~63GB MXFP4,
# ~20min). Across many shards the download repeats per instance — prefer
# --model-snapshot in the orchestrator (see README).
set -euo pipefail
mkdir -p /opt/phasec
exec > >(tee -a /opt/phasec/setup.log) 2>&1

MODE="${MODE:-extract}"
MODEL_SNAPSHOT="${MODEL_SNAPSHOT:-0}"
MODEL_DIR="${MODEL_DIR:-/opt/phasec/gpt-oss-120b}"
EMBED_MODEL="${EMBED_MODEL:-BAAI/bge-m3}"

hb() {
  if [ -n "${BUCKET:-}" ] && [ -n "${SHARD_PREFIX:-}" ] && command -v aws >/dev/null 2>&1; then
    printf '{"ts": %s, "mode": "%s", "records_done": 0, "batch_idx": -2, "source": "setup"}' \
      "$(date +%s)" "$MODE" | aws s3 cp - "s3://$BUCKET/$SHARD_PREFIX/heartbeat.json" >/dev/null 2>&1 || true
  fi
}

echo "=== phasec setup mode=$MODE snapshot=$MODEL_SNAPSHOT model_dir=$MODEL_DIR ==="
hb

# GPU must be visible before we spend time installing anything.
nvidia-smi --query-gpu=name,memory.total --format=csv
GPU_COUNT=$(nvidia-smi --query-gpu=name --format=csv,noheader | wc -l)
if [ "$MODE" = "extract" ] && [ "$GPU_COUNT" -lt 4 ]; then
  echo "ERROR: extract mode needs 4 GPUs (TP=4), found $GPU_COUNT" >&2
  exit 1
fi
if [ "$GPU_COUNT" -lt 1 ]; then
  echo "ERROR: mode=$MODE needs a GPU, found $GPU_COUNT" >&2
  exit 1
fi

# venv (create once; pip installs below are idempotent).
# --system-site-packages: the DLAMI ships torch/CUDA; inheriting it
# keeps OCR/embed setup minutes shorter than a pip torch download.
if [ ! -x /opt/phasec/venv/bin/python ]; then
  if ! python3 -m venv --system-site-packages /opt/phasec/venv; then
    # DLAMI system python lacks ensurepip (python3-venv absent).
    apt-get update -qq && apt-get install -y -qq python3-venv python3.10-venv || true
    rm -rf /opt/phasec/venv
    python3 -m venv --system-site-packages /opt/phasec/venv
  fi
fi
# Stop unattended-upgrades: it hogs a full core on every fresh
# worker (2026-12-03 audit) and starves render/detection.
systemctl mask --now unattended-upgrades.service apt-daily.service apt-daily-upgrade.service 2>/dev/null || true
pkill -f unattended-upgrade 2>/dev/null || true
# shellcheck disable=SC1091
. /opt/phasec/venv/bin/activate
pip install -q --upgrade pip
pip install -q "boto3>=1.34" "huggingface_hub[cli]>=0.24"
if [ "$MODE" = "extract" ]; then
  # vllm pulls torch; sentence-transformers rides along for co-pack.
  pip install -q "vllm>=0.11,<0.13" "sentence-transformers>=2.7,<4"
elif [ "$MODE" = "embed" ] || [ "$MODE" = "fleet" ]; then
  pip install -q "sentence-transformers>=2.7,<4"
fi
hb

if [ "$MODE" = "ocr" ] || [ "$MODE" = "fleet" ]; then
  # OCR stage: Surya (GPU) + PyMuPDF rendering + poppler tools.
  # Surya 0.22 needs a llama.cpp backend (LLAMA_CPP_BINARY); the DLAMI
  # may not ship llama-server — fail loud here rather than OCR-empty.
  # SURYA_ONLY=1 (chunk/embed-first default, JISHAN standing
  # decision): Tesseract triage is NOT adopted, so tesseract is
  # installed only when SURYA_ONLY=0.
  pip install -q "surya-ocr>=0.14" "PyMuPDF>=1.24" "Pillow>=10"
  APT_PKGS="poppler-utils"
  if [ "${SURYA_ONLY:-1}" != "1" ]; then
    APT_PKGS="$APT_PKGS tesseract-ocr"
  fi
  if ! command -v pdftoppm >/dev/null 2>&1 || { [ "${SURYA_ONLY:-1}" != "1" ] && ! command -v tesseract >/dev/null 2>&1; }; then
    apt-get update -qq && apt-get install -y -qq $APT_PKGS
  fi
  command -v surya_ocr >/dev/null 2>&1 || { echo "ERROR: surya_ocr not on PATH" >&2; exit 1; }
  command -v pdftoppm >/dev/null 2>&1 || { echo "ERROR: pdftoppm (poppler-utils) not on PATH" >&2; exit 1; }
  if [ "${SURYA_ONLY:-1}" != "1" ]; then
    command -v tesseract >/dev/null 2>&1 || { echo "ERROR: tesseract not on PATH" >&2; exit 1; }
  fi
  python -c "import torch; assert torch.cuda.is_available(), 'torch CUDA unavailable'; print('torch', torch.__version__, 'cuda ok')" || { echo "ERROR: torch/CUDA not usable" >&2; exit 1; }
  # Seed the HF model cache from S3 (surya + bge-m3 tar) so cold
  # launches skip the HF download (2026-12-03 audit: launch-to-GPU
  # was 25-35 min, mostly model download).
  python - <<'PY' || true
import boto3
s3 = boto3.client("s3", region_name="ap-south-1")
s3.download_file("indian-tribunal-judgments-lex-149",
                 "_bootstrap/jv-phasec/hf-cache.tar", "/tmp/hf-cache.tar")
print("hf cache tar downloaded")
PY
  if [ -f /tmp/hf-cache.tar ]; then
    mkdir -p /root/.cache && tar xf /tmp/hf-cache.tar -C /root/.cache && rm -f /tmp/hf-cache.tar
    echo "hf cache seeded"
  fi
  # Pre-warm Surya weights on a 1x1 image (downloads models once).
  python - <<'PY'
from PIL import Image
Image.new("RGB", (8, 8), "white").save("/tmp/phasec-surya-warm.png")
PY
  mkdir -p /tmp/phasec-surya-warm && cp /tmp/phasec-surya-warm.png /tmp/phasec-surya-warm/
  # Keep the warm-up vLLM server alive on the runner's port so the
  # first real batch does not pay a second server spawn.
  SURYA_INFERENCE_KEEP_ALIVE=1 SURYA_INFERENCE_PORT=18000 surya_ocr /tmp/phasec-surya-warm --output_dir /tmp/phasec-surya-warm/out || true
  hb
fi

if [ "$MODE" = "extract" ]; then
  if [ -f "$MODEL_DIR/config.json" ]; then
    echo "model already present at $MODEL_DIR — skipping download"
  elif [ "$MODEL_SNAPSHOT" = "1" ]; then
    # Snapshot volume attached as /dev/sdf (NVMe: /dev/nvme1n1 on g5/g6e).
    DEV=""
    for cand in /dev/sdf /dev/nvme1n1 /dev/xvdf; do
      if [ -b "$cand" ]; then DEV="$cand"; break; fi
    done
    if [ -z "$DEV" ]; then
      echo "ERROR: MODEL_SNAPSHOT=1 but no snapshot device found" >&2
      exit 1
    fi
    mkdir -p /mnt/model-snap "$MODEL_DIR"
    mount -o ro "$DEV" /mnt/model-snap
    if [ -f /mnt/model-snap/config.json ]; then
      mount --bind /mnt/model-snap "$MODEL_DIR"
    elif [ -f /mnt/model-snap/gpt-oss-120b/config.json ]; then
      mount --bind /mnt/model-snap/gpt-oss-120b "$MODEL_DIR"
    else
      echo "ERROR: snapshot volume has no config.json at root or gpt-oss-120b/" >&2
      exit 1
    fi
    echo "model restored from snapshot $DEV -> $MODEL_DIR"
  else
    echo "downloading openai/gpt-oss-120b (~63GB) to $MODEL_DIR"
    if command -v hf >/dev/null 2>&1; then
      hf download openai/gpt-oss-120b --local-dir "$MODEL_DIR"
    else
      huggingface-cli download openai/gpt-oss-120b --local-dir "$MODEL_DIR"
    fi
  fi
  test -f "$MODEL_DIR/config.json"
  hb
elif [ "$MODE" = "embed" ] || [ "$MODE" = "fleet" ]; then
  # Embed mode / fleet co-pack: stage the pinned bge-m3 weights
  # from S3 (fast, no HF hub stalls under fleet concurrency —
  # hub metadata checks on load hung the embed fleet at 0% GPU
  # on 2026-12-05). STEncoder loads JV_EMBED_MODEL_DIR with
  # local_files_only. Fall back to the HF pre-warm if the S3
  # staging is absent.
  EMBED_DIR="/opt/phasec/models/bge-m3"
  if [ -n "${BUCKET:-}" ] && aws s3 sync "s3://$BUCKET/_bootstrap/jv-phasec/models/bge-m3-5617a9f/" "$EMBED_DIR/" --only-show-errors && [ -f "$EMBED_DIR/config.json" ]; then
    echo "bge-m3 weights staged from S3 to $EMBED_DIR"
  else
    echo "S3 weights staging unavailable; HF pre-warm fallback"
    python -c "from sentence_transformers import SentenceTransformer; SentenceTransformer('$EMBED_MODEL', revision='5617a9f61b028005a4858fdac845db406aefb181', model_kwargs={'torch_dtype': 'float16'})"
  fi
  hb
fi

python - <<'PY'
import json, platform
versions = {"python": platform.python_version()}
for mod in ("vllm", "sentence_transformers", "boto3", "torch", "surya", "fitz"):
    try:
        versions[mod] = __import__(mod).__version__
    except Exception as exc:  # record, don't hide
        versions[mod] = f"unavailable: {exc}"
open("/opt/phasec/SETUP_DONE", "w").write(json.dumps(versions, indent=1) + "\n")
print(json.dumps(versions, indent=1))
PY
echo SETUP_DONE
