#!/usr/bin/env bash
# Inicia o app no celular com um modo específico (autostart).
# Uso: ./scripts/run-mode.sh "640x480@30:raw"
set -euo pipefail
MODE="${1:-1920x1080@30:h264}"
adb forward tcp:5000 tcp:5000 >/dev/null
adb shell am force-stop com.camify.app
adb shell am start -n com.camify.app/.MainActivity --ez autostart true --es mode "$MODE" >/dev/null
echo "Camify iniciado no modo $MODE"
