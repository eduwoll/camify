#!/usr/bin/env bash
# Sobe o daemon no AOA já em um modo específico.
# Uso: ./scripts/run-mode.sh "640x480@30:raw"
set -euo pipefail
MODE="${1:-1920x1080@30:h264}"
cd "$(dirname "$0")/../desktop"
echo "Camify iniciando no modo $MODE via AOA"
exec cargo run --release -p camify-cli -- --mode "$MODE"
