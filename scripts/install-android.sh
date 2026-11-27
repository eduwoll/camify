#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../android"
adb install -r app/build/outputs/apk/debug/app-debug.apk
echo "Instalado. O app é controlado pela GUI desktop (Iniciar/Parar e modo)."
