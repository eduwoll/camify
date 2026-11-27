#!/usr/bin/env bash
# Sobe o daemon pelo AOA (modo dry-run se o v4l2loopback não existir).
set -euo pipefail
DEV="${1:-/dev/video10}"
cd "$(dirname "$0")/../desktop"
if [ -e "$DEV" ]; then
  exec cargo run --release -p camify-cli -- --v4l2 "$DEV"
else
  echo "Aviso: $DEV não existe. Rode scripts/v4l2loopback.sh."
  echo "Iniciando em --dry-run (decodifica e mostra estatísticas, sem câmera virtual)."
  exec cargo run --release -p camify-cli -- --dry-run
fi
