#!/usr/bin/env bash
# Visualiza a câmera virtual com o tamanho atual do /dev/video10.
# Funciona após trocar de resolução/modo; não fixe -video_size manualmente.
set -euo pipefail

DEV="${1:-/dev/video10}"
HERE="$(cd "$(dirname "$0")" && pwd)"
# O daemon publica o modo ativo; o G_FMT pode estar "preso" por um leitor.
MODE_FILE="${XDG_RUNTIME_DIR:-/tmp}/camify.mode"
SIZE=""
if [ -f "$MODE_FILE" ]; then
  SIZE="$(tr -d '[:space:]' < "$MODE_FILE")"
fi
if [ -z "$SIZE" ]; then
  SIZE="$(python3 "$HERE/../tools/v4l2_size.py" "$DEV" 2>/dev/null || true)"
fi
SIZE="${SIZE:-1920x1080}"

echo "Camify: abrindo $DEV em $SIZE (Ctrl+C para sair)"
exec ffplay -hide_banner -loglevel warning \
  -fflags nobuffer -flags low_delay \
  -f v4l2 -input_format nv12 -video_size "$SIZE" \
  -i "$DEV" \
  -window_title "Camify $SIZE"
