#!/usr/bin/env bash
# Verifica as dependências de desenvolvimento e impressão de próximos passos.
set -uo pipefail

ok=0
fail=0

check() {
  local name="$1" cmd="$2" hint="$3"
  if command -v "$cmd" >/dev/null 2>&1; then
    echo "OK   $name: $($cmd --version 2>&1 | head -1)"
    ok=$((ok+1))
  else
    echo "FALTA $name — $hint"
    fail=$((fail+1))
  fi
}

check "adb" adb "instale android-tools-adb"
check "ffmpeg" ffmpeg "instale ffmpeg pelo gerenciador de pacotes"
check "java" java "instale JDK 17"
check "cargo" cargo "curl https://sh.rustup.rs -sSf | sh"
check "gradle wrapper" ./scripts/build-android.sh "wrapper em android/gradlew"

if [ -e /dev/video10 ]; then
  echo "OK   v4l2loopback: /dev/video10"
else
  echo "FALTA v4l2loopback — rode ./scripts/v4l2loopback.sh"
  fail=$((fail+1))
fi

if adb get-state >/dev/null 2>&1; then
  echo "OK   dispositivo Android: $(adb shell getprop ro.product.model | tr -d '\r')"
else
  echo "FALTA dispositivo Android com depuração USB"
  fail=$((fail+1))
fi

echo
echo "Resumo: $ok ok, $fail pendente(s)."
[ "$fail" -eq 0 ]
