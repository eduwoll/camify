#!/usr/bin/env bash
# Carrega o v4l2loopback como /dev/video10 com o rótulo "Camify".
# Precisa de root apenas na primeira vez (ou após reboot).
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
elif sudo -n true 2>/dev/null; then
  sudo $CMD
else
  echo "O módulo v4l2loopback precisa ser carregado com root. Execute:"
  echo
  echo "  sudo $CMD"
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
