#!/usr/bin/env bash
# Carrega o v4l2loopback como /dev/video10 com o rótulo "Camify".
# Usa pkexec (polkit) para obter root; nunca sudo.
set -euo pipefail

VIDEO_NR="${VIDEO_NR:-10}"
LABEL="${LABEL:-Camify}"
DEV="/dev/video${VIDEO_NR}"
CMD="modprobe v4l2loopback video_nr=${VIDEO_NR} card_label=${LABEL} exclusive_caps=1 max_buffers=4"

if [ -e "$DEV" ]; then
  echo "OK: $DEV já existe"
  exit 0
fi

if [ "$(id -u)" -eq 0 ]; then
  $CMD
elif command -v pkexec >/dev/null 2>&1; then
  pkexec sh -c "$CMD"
  rc=$?
  if [ "$rc" -ne 0 ]; then
    echo "pkexec retornou $rc (126 = autorização negada/cancelada)."
    echo "Execute manualmente: pkexec sh -c '$CMD'"
    exit "$rc"
  fi
else
  echo "O módulo v4l2loopback precisa de root. Execute:"
  echo
  echo "  pkexec sh -c '$CMD'"
  echo
  echo "Depois confirme com: ls -l $DEV"
  exit 1
fi

if [ -e "$DEV" ]; then
  echo "OK: $DEV criado"
else
  echo "ERRO: $DEV não apareceu. Verifique 'dmesg | tail'."
  exit 1
fi
