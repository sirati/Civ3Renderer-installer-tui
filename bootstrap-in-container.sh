#!/usr/bin/env bash
# First-run in-container bootstrapper that compiles the shared Rust installer
# TUI (civ3r-installer-tui) into /work/bin/civ3r-installer-tui, then execs into
# it. Uses a single-line progress bar (no hand-drawn full-screen ASCII boxes)
# so terminal resizes never corrupt the screen before ratatui takes over.
set -euo pipefail

TUI_FLAKE="${CIV3R_TUI_FLAKE:-github:sirati/Civ3Renderer-installer-tui}"
TUI_BRANCH="${CIV3R_TUI_BRANCH:-main}"
TUI_BIN="/work/bin/civ3r-installer-tui"
STATE_DIR="/work/state"
JOBS="${CIV3R_JOBS:-}"
if [ -d /host-logs ]; then
  LOG_FILE="/host-logs/civ3r-bootstrap-tui.log"
else
  LOG_FILE="/work/bootstrap-tui.log"
fi
HOST_LOG_DISPLAY="${CIV3R_HOST_BOOTSTRAP_LOG:-$LOG_FILE}"

export HOME="${HOME:-/work/home}"
export CARGO_HOME="${CARGO_HOME:-/work/cargo}"
export RUSTUP_HOME="${RUSTUP_HOME:-/work/rustup}"
mkdir -p "$HOME/.config/nix" "$CARGO_HOME" "$RUSTUP_HOME" /work/bin "$STATE_DIR"
: > "$LOG_FILE" 2>/dev/null || true

USE_PROGRESS=0
if [ -t 1 ] && [ "${CIV3R_NO_TUI:-0}" != "1" ]; then
  USE_PROGRESS=1
fi

START_TS=$(date +%s)
LAST_ACT="Preparing Nix environment"
LAST_PCT=0

fmt_dur() {
  local s="$1"
  printf '%02d:%02d' $((s / 60)) $((s % 60))
}

draw_progress() {
  local pct="$1" msg="$2"
  LAST_PCT="$pct"
  LAST_ACT="$msg"
  local el
  el=$(fmt_dur $(( $(date +%s) - START_TS )))
  if [ "$USE_PROGRESS" = 0 ]; then
    printf '  [%3d%%] %s (%s)\n' "$pct" "$msg" "$el"
    return 0
  fi
  local width=22 filled empty bar
  (( pct < 0 )) && pct=0
  (( pct > 100 )) && pct=100
  filled=$(( (pct * width + 50) / 100 ))
  (( filled > width )) && filled=$width
  empty=$((width - filled))
  bar="$(printf '%*s' "$filled" '' | tr ' ' '#')$(printf '%*s' "$empty" '' | tr ' ' '-')"
  # Truncate message to fit narrow terminals cleanly on a single line.
  local max_msg=46
  if (( ${#msg} > max_msg )); then
    msg="${msg:0:$((max_msg - 3))}..."
  fi
  printf '\r\033[K  \033[36m[%s] %3d%%\033[0m  %-*s  \033[90m%s\033[0m' "$bar" "$pct" "$max_msg" "$msg" "$el"
}

finish_line() {
  local ok="$1" msg="$2"
  local el
  el=$(fmt_dur $(( $(date +%s) - START_TS )))
  if [ "$USE_PROGRESS" = 1 ]; then
    printf '\r\033[K'
  fi
  if [ "$ok" = "1" ]; then
    printf '  \033[32m[OK]\033[0m %s \033[90m(%s)\033[0m\n' "$msg" "$el"
  else
    printf '  \033[31m[!!]\033[0m %s \033[90m(%s)\033[0m\n' "$msg" "$el" >&2
  fi
}

# Step 1: Configure Nix
draw_progress 5 "Configuring Nix flakes"
mkdir -p /etc/nix
if ! grep -q 'experimental-features' /etc/nix/nix.conf 2>/dev/null; then
  printf 'experimental-features = nix-command flakes\nsandbox = false\n' >> /etc/nix/nix.conf
fi
if ! grep -q 'experimental-features' "$HOME/.config/nix/nix.conf" 2>/dev/null; then
  printf 'experimental-features = nix-command flakes\nsandbox = false\n' >> "$HOME/.config/nix/nix.conf"
fi
nix --extra-experimental-features 'nix-command flakes' --option sandbox false --version >> "$LOG_FILE" 2>&1 || true

# Step 2: Build Rust installer TUI
draw_progress 12 "Resolving installer TUI flake"

NIX_JOB_ARGS=()
if [ -n "$JOBS" ]; then
  NIX_JOB_ARGS=(--max-jobs "$JOBS" --cores "$JOBS")
fi

out_path=""
fetch_total=0
fetch_done=0
build_total=0
build_done=0
nix_rc=0

tui_flake_ref() {
  case "$1" in
    github:*/*/*|gitlab:*/*/*|sourcehut:*/*/*) printf '%s' "$1" ;;
    github:*/*|gitlab:*/*|sourcehut:*/*) printf '%s/%s' "$1" "$2" ;;
    *) printf '%s' "$1" ;;
  esac
}
TUI_FLAKE_REF=$(tui_flake_ref "$TUI_FLAKE" "$TUI_BRANCH")
NIX_REFRESH_ARGS=()
case "$TUI_FLAKE_REF" in
  github:*|gitlab:*|sourcehut:*) NIX_REFRESH_ARGS=(--refresh) ;;
esac

set +e
exec 3< <(nix --extra-experimental-features 'nix-command flakes' --option sandbox false \
  "${NIX_JOB_ARGS[@]}" \
  build ${NIX_REFRESH_ARGS[@]+"${NIX_REFRESH_ARGS[@]}"} --no-link --print-out-paths "$TUI_FLAKE_REF" 2>&1)
nix_pid=$!
while IFS= read -r line <&3; do
  clean="${line//$'\r'/}"
  printf '%s\n' "$clean" >> "$LOG_FILE" 2>/dev/null || true
  if [[ "$clean" == /nix/store/* ]]; then
    out_path="$clean"
    continue
  fi
  if [[ "$clean" =~ these[[:space:]]+([0-9]+)[[:space:]]+paths[[:space:]]+will[[:space:]]+be[[:space:]]+fetched ]]; then
    fetch_total="${BASH_REMATCH[1]}"
    fetch_done=0
    pct=$(( LAST_PCT < 15 ? 15 : LAST_PCT ))
    draw_progress "$pct" "Downloading ${fetch_total} packages"
  elif [[ "$clean" =~ these[[:space:]]+([0-9]+)[[:space:]]+derivations[[:space:]]+will[[:space:]]+be[[:space:]]+built ]]; then
    build_total="${BASH_REMATCH[1]}"
    build_done=0
    if (( fetch_total == 0 )); then
      pct=$(( LAST_PCT < 72 ? 72 : LAST_PCT ))
      draw_progress "$pct" "Compiling ${build_total} package(s)"
    fi
  elif [[ "$clean" =~ copying[[:space:]]+path[[:space:]]+\'/nix/store/[0-9a-z]+-([^\']+)\' ]]; then
    pkg="${BASH_REMATCH[1]}"
    if (( fetch_total > 0 )); then
      fetch_done=$((fetch_done + 1))
      (( fetch_done > fetch_total )) && fetch_done=$fetch_total
      pct=$(( 15 + (fetch_done * 55) / fetch_total ))
      (( pct > 70 )) && pct=70
      (( pct < LAST_PCT )) && pct=$LAST_PCT
      draw_progress "$pct" "Downloading (${fetch_done}/${fetch_total}): ${pkg}"
    else
      pct=$(( LAST_PCT < 14 ? LAST_PCT + 1 : LAST_PCT ))
      draw_progress "$pct" "Downloading: ${pkg}"
    fi
  elif [[ "$clean" =~ building[[:space:]]+\'/nix/store/[0-9a-z]+-([^\']+)\.drv\' ]]; then
    pkg="${BASH_REMATCH[1]}"
    build_done=$((build_done + 1))
    if (( build_total > 0 )); then
      (( build_done > build_total )) && build_done=$build_total
      pct=$(( 72 + (build_done * 23) / build_total ))
      (( pct > 95 )) && pct=95
      (( pct < LAST_PCT )) && pct=$LAST_PCT
      draw_progress "$pct" "Compiling (${build_done}/${build_total}): ${pkg}"
    else
      pct=$(( LAST_PCT < 85 ? 85 : LAST_PCT ))
      draw_progress "$pct" "Compiling: ${pkg}"
    fi
  fi
done
exec 3<&-
wait "$nix_pid"
nix_rc=$?
set -e

if [ "$nix_rc" -ne 0 ] || [ -z "$out_path" ] || [ ! -x "$out_path/bin/civ3r-installer-tui" ]; then
  finish_line 0 "Failed to build civ3r-installer-tui (see $HOST_LOG_DISPLAY)"
  while IFS= read -r err_line; do
    printf '    %s\n' "$err_line" >&2
  done < <(tail -n 20 "$LOG_FILE" 2>/dev/null || true)
  exit 1
fi

cp -f "$out_path/bin/civ3r-installer-tui" "${TUI_BIN}.new"
chmod 0755 "${TUI_BIN}.new"
mv -f "${TUI_BIN}.new" "$TUI_BIN"

meta=$(nix --extra-experimental-features 'nix-command flakes' --option sandbox false \
  flake metadata ${NIX_REFRESH_ARGS[@]+"${NIX_REFRESH_ARGS[@]}"} --json "$TUI_FLAKE_REF" 2>/dev/null || true)
rev=""
if [[ "$meta" =~ \"revision\"[[:space:]]*:[[:space:]]*\"([0-9a-f]+)\" ]]; then
  rev="${BASH_REMATCH[1]}"
fi
[ -n "$rev" ] && printf '%s\n' "$rev" > "$STATE_DIR/tui-rev"

finish_line 1 "Installer TUI ready${rev:+ (${rev:0:7})}"
exec "$TUI_BIN" --skip-self-update "$@"
