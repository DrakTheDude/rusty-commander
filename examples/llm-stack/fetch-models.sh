#!/usr/bin/env bash
# =============================================================================
# fetch-models.sh — download GGUFs into stack/models/ via plain resumable curl
#
# Uses atomic .part downloads and plain HTTPS resolve/main (avoiding hf-xet
# Downloads GGUF weights reliably over HTTP/1.1 to avoid HTTP/2 CDN stalls.
#
# Usage:
#   bash stack/fetch-models.sh qwen4      # Qwen4-35B-A3B UD-IQ4_XS (20.5 + 11.5 GB)
#   bash stack/fetch-models.sh qwen36     # Qwen3.6-35B-A3B UD-IQ4_XS (17.7 GB)
#   bash stack/fetch-models.sh gemma4     # Gemma-4-26B-A4B-it UD-Q4_K_XL (17.0 GB)
#   bash stack/fetch-models.sh gemma31    # Gemma-4-31B-it dense UD-Q4_K_XL
#   bash stack/fetch-models.sh qwen38     # Qwen3.8-27B UD-Q4_K_M dense (16.6 GB)
#   bash stack/fetch-models.sh magistral  # Mistral Magistral-Small-2509 UD-Q4_K_XL
#   bash stack/fetch-models.sh devstral   # Mistral Devstral-Small-2507 UD-Q4_K_XL
#   bash stack/fetch-models.sh core       # qwen4 + qwen36 + gemma4 + qwen38
#   bash stack/fetch-models.sh all        # everything above
# =============================================================================
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MODEL_DIR="${MODEL_DIR:-${SCRIPT_DIR}/models}"
mkdir -p "$MODEL_DIR"

# Format: "hf_repo::remote_path[::local_filename]"
QWEN4=(
  "unsloth/Qwen4-35B-A3B-GGUF::UD-IQ4_XS/Qwen4-35B-A3B-UD-IQ4_XS-00001-of-00002.gguf::Qwen4-35B-A3B-UD-IQ4_XS-00001-of-00002.gguf"
  "unsloth/Qwen4-35B-A3B-GGUF::UD-IQ4_XS/Qwen4-35B-A3B-UD-IQ4_XS-00002-of-00002.gguf::Qwen4-35B-A3B-UD-IQ4_XS-00002-of-00002.gguf"
)
QWEN36=(
  "unsloth/Qwen3.6-35B-A3B-GGUF::Qwen3.6-35B-A3B-UD-IQ4_XS.gguf"
)
GEMMA4=(
  "unsloth/gemma-4-26B-A4B-it-GGUF::gemma-4-26B-A4B-it-UD-Q4_K_XL.gguf"
)
GEMMA31=(
  "unsloth/gemma-4-31B-it-GGUF::gemma-4-31B-it-UD-Q4_K_XL.gguf"
)
QWEN38=(
  "unsloth/Qwen3.8-27B-GGUF::Qwen3.8-27B-UD-Q4_K_M.gguf"
)
MAGISTRAL=(
  "unsloth/Magistral-Small-2509-GGUF::Magistral-Small-2509-UD-Q4_K_XL.gguf"
)
DEVSTRAL=(
  "unsloth/Devstral-Small-2507-GGUF::Devstral-Small-2507-UD-Q4_K_XL.gguf"
)

TARGETS=()
if [[ $# -eq 0 ]]; then
  set -- core
fi

for arg in "$@"; do
  case "$arg" in
    qwen4)     TARGETS+=("${QWEN4[@]}") ;;
    qwen36)    TARGETS+=("${QWEN36[@]}") ;;
    gemma4)    TARGETS+=("${GEMMA4[@]}") ;;
    gemma31)   TARGETS+=("${GEMMA31[@]}") ;;
    qwen38)    TARGETS+=("${QWEN38[@]}") ;;
    magistral) TARGETS+=("${MAGISTRAL[@]}") ;;
    devstral)  TARGETS+=("${DEVSTRAL[@]}") ;;
    core)      TARGETS+=("${QWEN4[@]}" "${QWEN36[@]}" "${GEMMA4[@]}" "${QWEN38[@]}") ;;
    all)       TARGETS+=("${QWEN4[@]}" "${QWEN36[@]}" "${GEMMA4[@]}" "${GEMMA31[@]}" "${QWEN38[@]}" "${MAGISTRAL[@]}" "${DEVSTRAL[@]}") ;;
    *)
      echo "Unknown target: $arg" >&2
      echo "Usage: $0 [qwen4|qwen36|gemma4|gemma31|qwen38|magistral|devstral|core|all]..." >&2
      exit 1
      ;;
  esac
done

for entry in "${TARGETS[@]}"; do
  repo="${entry%%::*}"
  rest="${entry#*::}"
  if [[ "$rest" == *"::"* ]]; then
    remote_path="${rest%%::*}"
    local_name="${rest#*::}"
  else
    remote_path="$rest"
    local_name="$(basename "$remote_path")"
  fi

  dest="${MODEL_DIR}/${local_name}"
  url="https://huggingface.co/${repo}/resolve/main/${remote_path}"

  if [[ -f "$dest" ]]; then
    echo "[skip] $local_name ($(du -h "$dest" | cut -f1))"
    continue
  fi

  echo "[pull] ${repo}/${remote_path} -> ${local_name}"
  curl -fL --retry 5 --retry-delay 2 -C - --progress-bar -o "${dest}.part" "$url"
  mv "${dest}.part" "$dest"
  echo "[done] $local_name ($(du -h "$dest" | cut -f1))"
done

echo ""
echo "[ok] ${MODEL_DIR}:"
du -sh "${MODEL_DIR}"/*.gguf 2>/dev/null || echo "  (no .gguf files yet)"
