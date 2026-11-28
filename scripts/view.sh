#!/usr/bin/env bash
# Visualiza a câmera virtual no formato atual (padrão /dev/video10, ou $1).
# Funciona após trocar de resolução/modo; não fixe -video_size manualmente.
set -euo pipefail

DEV="${1:-/dev/video10}"
HERE="$(cd "$(dirname "$0")" && pwd)"

if ! pgrep -x camifyd >/dev/null 2>&1; then
  echo "Camify: o daemon camifyd não está rodando."
  echo "  1) no celular, selecione o modo e toque em Iniciar"
  echo "  2) no PC: cd $HERE/../desktop"
  echo "     ./target/release/camifyd --device <serial> --v4l2 $DEV"
  exit 1
fi

if ! python3 "$HERE/../tools/v4l2_size.py" --check-capture "$DEV" >/dev/null 2>&1; then
  echo "Camify: $DEV está sem CAPTURE (sem produtor)."
  echo "  O daemon está rodando, mas o app não está transmitindo ou o sink"
  echo "  não foi configurado. Toque em Iniciar no celular e confira [stats]"
  echo "  no log do daemon. Se persistir, rode:"
  echo "    $HERE/reset-v4l2loopback.sh"
  exit 1
fi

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
TITLE="${CAMIFY_VIEWER_TITLE:-Camify}"
exec ffplay -hide_banner -loglevel warning \
  -fflags nobuffer -flags low_delay -framedrop \
  -f v4l2 -input_format nv12 -video_size "$SIZE" \
  -i "$DEV" \
  -window_title "$TITLE"
