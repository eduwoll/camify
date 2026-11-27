#!/usr/bin/env bash
# Prepara o ambiente (v4l2loopback, adb, binários) e abre a GUI do Camify.
#
# Uso:
#   ./scripts/init.sh              # verifica tudo, compila o que faltar e abre a GUI
#   ./scripts/init.sh --no-build   # não recompila (usa desktop/target/release)
#   ./scripts/init.sh --check      # só verifica o ambiente; não compila nem abre a GUI
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/.." && pwd)"
DESKTOP="$ROOT/desktop"
VIDEO_NR="${VIDEO_NR:-10}"
DEV="${DEV:-/dev/video${VIDEO_NR}}"
PKG="com.camify.app"

BUILD=1
CHECK_ONLY=0

usage() {
  echo "Uso: $0 [--no-build] [--check]"
  echo "  --no-build  não roda cargo build; exige os binários já compilados"
  echo "  --check     só verifica o ambiente; não compila nem inicia a GUI"
}

for arg in "$@"; do
  case "$arg" in
    --no-build) BUILD=0 ;;
    --check) CHECK_ONLY=1 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Opção desconhecida: $arg" >&2; usage >&2; exit 2 ;;
  esac
done

fail() {
  echo "ERRO: $*" >&2
  exit 1
}

warn() {
  echo "AVISO: $*" >&2
}

# --- 1. Ferramentas obrigatórias -------------------------------------------
command -v cargo >/dev/null 2>&1 || fail "cargo não encontrado (instale o Rust)."
command -v adb >/dev/null 2>&1 || fail "adb não encontrado (instale android-tools / platform-tools)."
command -v pkexec >/dev/null 2>&1 || warn "pkexec não encontrado; o reset automático do v4l2loopback pela GUI não vai funcionar."

# --- 2. Sink v4l2loopback --------------------------------------------------
if [ -e "$DEV" ]; then
  echo "OK: $DEV existe"
else
  echo "Criando $DEV via v4l2loopback (pkexec pode pedir autorização)…"
  if ! "$HERE/v4l2loopback.sh"; then
    fail "não foi possível criar $DEV. Rode ./scripts/v4l2loopback.sh manualmente."
  fi
fi

# --- 3. Celular via adb ----------------------------------------------------
adb start-server >/dev/null 2>&1 || true

# Uma linha por aparelho pronto: <serial> <estado>
mapfile -t DEVICES < <(adb devices | awk 'NR > 1 && $2 == "device" { print $1 }')
if [ "${#DEVICES[@]}" -eq 0 ]; then
  warn "nenhum aparelho adb em estado 'device'."
  warn "conecte o celular com depuração USB e autorize o computador;"
  warn "a GUI vai abrir, mas o daemon só conecta com o celular presente."
elif [ "${#DEVICES[@]}" -gt 1 ]; then
  warn "${#DEVICES[@]} aparelhos conectados (${DEVICES[*]}); escolha um na GUI."
else
  echo "OK: aparelho adb ${DEVICES[0]}"
  if ! adb -s "${DEVICES[0]}" shell pm list packages "$PKG" 2>/dev/null | grep -qx "package:$PKG"; then
    warn "$PKG não está instalado em ${DEVICES[0]}; rode ./scripts/install-android.sh."
  fi
fi

if pgrep -x camifyd >/dev/null 2>&1; then
  warn "já existe um camifyd rodando; pare-o antes de usar o botão Iniciar da GUI."
fi

command -v ffplay >/dev/null 2>&1 || warn "ffplay não encontrado; o botão 'Abrir viewer' vai falhar."

# --- 4. Binários -----------------------------------------------------------
GUI_BIN="$DESKTOP/target/release/camify-gui"
DAEMON_BIN="$DESKTOP/target/release/camifyd"

if [ "$BUILD" -eq 1 ]; then
  echo "Compilando camifyd e camify-gui (release)…"
  ( cd "$DESKTOP" && cargo build --release -p camify-cli -p camify-gui )
fi

[ -x "$GUI_BIN" ] || fail "GUI não encontrada em $GUI_BIN. Rode sem --no-build."
[ -x "$DAEMON_BIN" ] || warn "daemon não encontrado em $DAEMON_BIN; a GUI não vai conseguir iniciar."

# --- 5. Abrir a GUI --------------------------------------------------------
if [ "$CHECK_ONLY" -eq 1 ]; then
  echo "OK: ambiente pronto. Rode $0 para abrir a GUI."
  exit 0
fi

echo "Abrindo a GUI do Camify…"
cd "$DESKTOP"
exec "$GUI_BIN"
