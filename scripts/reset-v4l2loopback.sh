#!/usr/bin/env bash
# Recarrega o v4l2loopback. Use quando /dev/video10 existir mas o daemon
# falhar com "VIDIOC_S_FMT ... Invalid argument" (estado inconsistente após
# um kill no meio da escrita).
set -euo pipefail

VIDEO_NR="${VIDEO_NR:-10}"
LABEL="${LABEL:-Camify}"
CMD="modprobe -r v4l2loopback 2>/dev/null; modprobe v4l2loopback video_nr=${VIDEO_NR} card_label=${LABEL} exclusive_caps=1 max_buffers=4"

if [ "$(id -u)" -eq 0 ]; then
  sh -c "$CMD"
else
  pkexec sh -c "$CMD"
fi

sleep 1
if [ -e "/dev/video${VIDEO_NR}" ]; then
  echo "OK: /dev/video${VIDEO_NR} recriado"
else
  echo "ERRO: /dev/video${VIDEO_NR} não apareceu; veja 'dmesg | tail'"
  exit 1
fi
