#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../android"
adb install -r app/build/outputs/apk/debug/app-debug.apk
echo "Instalado. Abra o Camify no celular e toque em Iniciar."
