#!/usr/bin/env bash
# First-run in-container bash TUI that bootstraps and compiles the shared Rust
# installer TUI (civ3r-installer-tui) into /work/bin/civ3r-installer-tui, then
# execs into it.
set -euo pipefail

TUI_FLAKE="${CIV3R_TUI_FLAKE:-github:sirati/Civ3Renderer-installer-tui}"
TUI_REPO_URL="${CIV3R_TUI_REPO_URL:-https://github.com/sirati/Civ3Renderer-installer-tui.git}"
TUI_BRANCH="${CIV3R_TUI_BRANCH:-main}"
TUI_BIN="/work/bin/civ3r-installer-tui"
STATE_DIR="/work/state"
JOBS="${CIV3R_JOBS:-}"
LOG_FILE="/work/bootstrap-tui.log"

export HOME="${HOME:-/work/home}"
export CARGO_HOME="${CARGO_HOME:-/work/cargo}"
export RUSTUP_HOME="${RUSTUP_HOME:-/work/rustup}"
mkdir -p "$HOME/.config/nix" "$CARGO_HOME" "$RUSTUP_HOME" /work/bin "$STATE_DIR"

USE_TUI=0
if [ -t 1 ] && [ -t 0 ] && [ "${CIV3R_NO_TUI:-0}" != "1" ]; then
  USE_TUI=1
fi
TUI_ACTIVE=0
START_TS=$(date +%s)
SPINNER=("|" "/" "-" "\\")
SPIN_I=0
STEPS=("Configure Nix flakes in container" "Fetch & compile Rust installer TUI" "Launch Rust installer TUI")
STATUS=("pending" "pending" "pending")
NOTE=("" "" "")
ACT="Starting container bootstrap..."
SUB_PCT=0
LOGS=()

enter_tui() {
  [ "$USE_TUI" = 1 ] || return 0
  printf '\033[?1049h\033[?25l\033[2J\033[H'
  TUI_ACTIVE=1
}
exit_tui() {
  if [ "$TUI_ACTIVE" = 1 ]; then
    printf '\033[0m\033[?25h\033[?1049l'
    TUI_ACTIVE=0
  fi
}
trap exit_tui EXIT INT TERM

render_tui() {
  [ "$TUI_ACTIVE" = 1 ] || return 0
  local cols=84 lines=24
  if read -r lines cols < <(stty size 2>/dev/null); then
    :
  else
    lines=24; cols=84
  fi
  [ -z "$cols" ] && cols=84
  [ -z "$lines" ] && lines=24
  (( cols < 64 )) && cols=64
  (( lines < 18 )) && lines=18
  local inner=$((cols - 4))
  local top="+$(printf '%*s' $((cols - 2)) '' | tr ' ' '=')+"
  local sep="+$(printf '%*s' $((cols - 2)) '' | tr ' ' '-')+"
  SPIN_I=$(( (SPIN_I + 1) % 4 ))
  local elapsed=$(( $(date +%s) - START_TS ))
  local el_str
  el_str=$(printf '%02d:%02d' $((elapsed / 60)) $((elapsed % 60)))

  local filled=$(( (SUB_PCT * 30 + 50) / 100 ))
  (( filled > 30 )) && filled=30
  local empty=$((30 - filled))
  local bar="[$(printf '%*s' "$filled" '' | tr ' ' '#')$(printf '%*s' "$empty" '' | tr ' ' '-')]"

  printf '\033[H'
  printf '\033[36m%s\033[0m\n' "$top"
  printf '\033[1;37m| %-*s %s |\033[0m\n' $((inner - ${#el_str} - 1)) "Civ3Renderer - Bootstrapping Installer TUI" "$el_str"
  printf '\033[36m%s\033[0m\n' "$top"
  printf '\033[33m| %-*s |\033[0m\n' "$inner" "Progress: ${bar} ${SUB_PCT}%"
  printf '\033[36m%s\033[0m\n' "$sep"
  local i
  for i in 0 1 2; do
    local b="[  ]" c="90"
    case "${STATUS[$i]}" in
      running) b="[${SPINNER[$SPIN_I]}>]"; c="36" ;;
      done) b="[OK]"; c="32" ;;
      failed) b="[!!]"; c="31" ;;
    esac
    local txt="${b} $((i+1)). ${STEPS[$i]}${NOTE[$i]:+ (${NOTE[$i]})}"
    printf '\033[%sm| %-*.*s |\033[0m\n' "$c" "$inner" "$inner" "$txt"
  done
  printf '\033[36m%s\033[0m\n' "$sep"
  printf '\033[37m| %-*.*s |\033[0m\n' "$inner" "$inner" "Activity: ${ACT}"
  printf '\033[36m%s\033[0m\n' "$sep"
  local log_rows=$((lines - 13))
  (( log_rows < 2 )) && log_rows=2
  local total=${#LOGS[@]}
  local start=$((total - log_rows))
  (( start < 0 )) && start=0
  local r
  for (( r = 0; r < log_rows; r++ )); do
    local idx=$((start + r))
    if (( idx < total )); then
      printf '\033[37m| %-*.*s |\033[0m\n' "$inner" "$inner" "> ${LOGS[$idx]}"
    else
      printf '| %-*s |\n' "$inner" ""
    fi
  done
  printf '\033[36m%s\033[0m' "$top"
}

log_msg() {
  local clean="${1//$'\r'/}"
  printf '%s\n' "$clean" >> "$LOG_FILE" 2>/dev/null || true
  LOGS+=("$clean")
  if (( ${#LOGS[@]} > 80 )); then
    LOGS=("${LOGS[@]: -80}")
  fi
  if [ "$TUI_ACTIVE" = 0 ]; then
    printf '    %s\n' "$clean"
  else
    render_tui
  fi
}

enter_tui

# Step 1: Configure Nix
STATUS[0]="running"
ACT="Enabling nix-command, flakes, and sandbox = false for container builds..."
SUB_PCT=15
render_tui

mkdir -p /etc/nix
if ! grep -q 'experimental-features' /etc/nix/nix.conf 2>/dev/null; then
  printf 'experimental-features = nix-command flakes\nsandbox = false\n' >> /etc/nix/nix.conf
fi
if ! grep -q 'experimental-features' "$HOME/.config/nix/nix.conf" 2>/dev/null; then
  printf 'experimental-features = nix-command flakes\nsandbox = false\n' >> "$HOME/.config/nix/nix.conf"
fi
log_msg "$(nix --extra-experimental-features 'nix-command flakes' --option sandbox false --version)"
STATUS[0]="done"
NOTE[0]="ready"
SUB_PCT=30
render_tui

# Step 2: Compile Rust installer TUI
STATUS[1]="running"
ACT="Building civ3r-installer-tui from ${TUI_FLAKE}/${TUI_BRANCH}..."
SUB_PCT=45
render_tui

NIX_JOB_ARGS=()
if [ -n "$JOBS" ]; then
  NIX_JOB_ARGS=(--max-jobs "$JOBS" --cores "$JOBS")
fi

out_path=""
fetch_total=0
fetch_done=0
build_total=0
build_done=0
while IFS= read -r line; do
  clean="${line//$'\r'/}"
  printf '%s\n' "$clean" >> "$LOG_FILE" 2>/dev/null || true
  if [[ "$clean" == /nix/store/* ]]; then
    out_path="$clean"
    continue
  fi
  if [[ "$clean" =~ these[[:space:]]+([0-9]+)[[:space:]]+paths[[:space:]]+will[[:space:]]+be[[:space:]]+fetched ]]; then
    fetch_total="${BASH_REMATCH[1]}"
    ACT="Downloading ${fetch_total} Nix packages..."
    SUB_PCT=35
    log_msg "Downloading ${fetch_total} packages..."
  elif [[ "$clean" =~ these[[:space:]]+([0-9]+)[[:space:]]+derivations[[:space:]]+will[[:space:]]+be[[:space:]]+built ]]; then
    build_total="${BASH_REMATCH[1]}"
    log_msg "Building ${build_total} package(s)..."
  elif [[ "$clean" =~ copying[[:space:]]+path[[:space:]]+\'/nix/store/[0-9a-z]+-([^\']+)\' ]]; then
    pkg="${BASH_REMATCH[1]}"
    fetch_done=$((fetch_done + 1))
    if (( fetch_total > 0 )); then
      SUB_PCT=$(( 35 + (fetch_done * 40) / fetch_total ))
      (( SUB_PCT > 75 )) && SUB_PCT=75
      ACT="Downloading (${fetch_done}/${fetch_total}): ${pkg}"
    else
      (( SUB_PCT < 75 )) && SUB_PCT=$((SUB_PCT + 2))
      ACT="Downloading: ${pkg}"
    fi
    log_msg "Fetching ${pkg}"
  elif [[ "$clean" =~ building[[:space:]]+\'/nix/store/[0-9a-z]+-([^\']+)\.drv\' ]]; then
    pkg="${BASH_REMATCH[1]}"
    build_done=$((build_done + 1))
    if (( build_total > 0 )); then
      SUB_PCT=$(( 75 + (build_done * 18) / build_total ))
      (( SUB_PCT > 93 )) && SUB_PCT=93
      ACT="Compiling (${build_done}/${build_total}): ${pkg}"
    else
      SUB_PCT=85
      ACT="Compiling: ${pkg}"
    fi
    log_msg "Compiling ${pkg}"
  elif [[ "$clean" == *"error:"* ]] || [[ "$clean" == *"warning:"* ]]; then
    log_msg "$clean"
  fi
done < <(nix --extra-experimental-features 'nix-command flakes' --option sandbox false \
  "${NIX_JOB_ARGS[@]}" \
  build --no-link --print-out-paths "${TUI_FLAKE}/${TUI_BRANCH}" 2>&1)

if [ -z "$out_path" ] || [ ! -x "$out_path/bin/civ3r-installer-tui" ]; then
  STATUS[1]="failed"
  ACT="Failed to build civ3r-installer-tui (see $LOG_FILE)"
  render_tui
  exit 1
fi

cp -f "$out_path/bin/civ3r-installer-tui" "${TUI_BIN}.new"
chmod 0755 "${TUI_BIN}.new"
mv -f "${TUI_BIN}.new" "$TUI_BIN"

meta=$(nix --extra-experimental-features 'nix-command flakes' --option sandbox false \
  flake metadata --json "${TUI_FLAKE}/${TUI_BRANCH}" 2>/dev/null || true)
rev=""
if [[ "$meta" =~ \"revision\"[[:space:]]*:[[:space:]]*\"([0-9a-f]+)\" ]]; then
  rev="${BASH_REMATCH[1]}"
fi
[ -n "$rev" ] && printf '%s\n' "$rev" > "$STATE_DIR/tui-rev"

STATUS[1]="done"
NOTE[1]="${rev:0:7}"
SUB_PCT=95
STATUS[2]="running"
ACT="Handing off to Rust installer TUI..."
render_tui
sleep 0.15

exit_tui
exec "$TUI_BIN" --skip-self-update "$@"
