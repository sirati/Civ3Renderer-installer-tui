#![forbid(unsafe_code)]

use std::collections::{BTreeMap, VecDeque};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, IsTerminal, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crossterm::cursor::{Hide, MoveToColumn, MoveUp, Show};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::style::{Color as CtColor, Print, ResetColor, SetForegroundColor};
use crossterm::terminal::{
    Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Gauge, List, ListItem, Paragraph};

const DEFAULT_CIV3R_URL: &str = "https://github.com/sirati/Civ3Renderer.git";
const DEFAULT_TUI_URL: &str = "https://github.com/sirati/Civ3Renderer-installer-tui.git";
const DEFAULT_TUI_FLAKE: &str = "github:sirati/Civ3Renderer-installer-tui";

static RPC_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug)]
struct SavedChoices {
    install_location: String, // "local" | "remote"
    target_os: String,        // "windows" | "linux" | "macos"
    package_format: String,   // "bundle" | "deb"
    jobs: Option<usize>,
    game_dir: String,
    source_ssh_target: String,
    source_ssh_port: String,
    source_ssh_dir: String,
    ssh_target: String,
    ssh_port: String,
    ssh_key: String,
    desktop_shortcut: bool,
    start_menu_shortcut: bool,
    install_deb: bool,
    out_dir: String,
}

impl Default for SavedChoices {
    fn default() -> Self {
        Self {
            install_location: "local".to_string(),
            target_os: "linux".to_string(),
            package_format: "bundle".to_string(),
            jobs: None,
            game_dir: String::new(),
            source_ssh_target: String::new(),
            source_ssh_port: "22".to_string(),
            source_ssh_dir: String::new(),
            ssh_target: String::new(),
            ssh_port: "22".to_string(),
            ssh_key: String::new(),
            desktop_shortcut: true,
            start_menu_shortcut: true,
            install_deb: true,
            out_dir: String::new(),
        }
    }
}

#[derive(Clone, Debug)]
struct Cli {
    host_os: String,
    backend: String,
    container_name: String,
    work_volume: String,
    nix_volume: String,
    podman_was_running: bool,
    repo_url: String,
    branch: String,
    tui_flake: String,
    tui_branch: String,
    repo_dir: PathBuf,
    state_dir: PathBuf,
    tui_bin: PathBuf,
    host_rpc_dir: Option<PathBuf>,
    log_file: PathBuf,
    host_log_file: Option<String>,
    saved_build_prog: Option<PathBuf>,
    has_admin: bool,
    no_sandbox: bool,
    skip_self_update: bool,
    reuse_saved: bool,
    update_only: bool,
    yes: bool,
    no_tui: bool,
    dry_run: bool,
    // Optional CLI overrides
    opt_location: Option<String>,
    opt_target: Option<String>,
    opt_format: Option<String>,
    opt_jobs: Option<usize>,
    opt_game_dir: Option<String>,
    opt_ssh_target: Option<String>,
    opt_ssh_port: Option<String>,
    opt_ssh_key: Option<String>,
    opt_desktop_shortcut: Option<bool>,
    opt_start_menu_shortcut: Option<bool>,
    opt_install_deb: Option<bool>,
}

impl Cli {
    fn display_log_path(&self) -> String {
        self.host_log_file
            .clone()
            .unwrap_or_else(|| self.log_file.display().to_string())
    }
}

#[derive(Clone, Debug, Default)]
struct MacosToolPlan {
    has_xcode_clt: bool,
    has_rust: bool,
    has_nix: bool,
    install_xcode_clt: bool,
    install_rust: bool,
}

fn strip_utf8_bom(s: &str) -> &str {
    s.strip_prefix('\u{feff}').unwrap_or(s)
}

fn short_rev(rev: &str) -> &str {
    let mut end = 0;
    for (idx, ch) in rev.char_indices().take(7) {
        end = idx + ch.len_utf8();
    }
    &rev[..end]
}

fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn ps_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn write_windows_utf8_bom(path: &Path, content: &str) -> io::Result<()> {
    let mut bytes = Vec::with_capacity(3 + content.len());
    bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    bytes.extend_from_slice(content.as_bytes());
    fs::write(path, bytes)
}

fn expand_local_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        if let Ok(h) = env::var("HOME") {
            return PathBuf::from(h);
        }
    } else if let Some(rest) = raw.strip_prefix("~/") {
        if let Ok(h) = env::var("HOME") {
            return PathBuf::from(h).join(rest);
        }
    }
    PathBuf::from(raw)
}

fn validate_civ3_dir_local(raw: &str) -> bool {
    let p = expand_local_tilde(raw);
    p.join("Conquests").join("Civ3Conquests.exe").is_file()
        || p.join("Civ3Conquests.exe").is_file()
}

fn detect_local_has_dpkg() -> bool {
    Command::new("sh")
        .args(["-c", "command -v dpkg >/dev/null 2>&1"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn is_remote_forge_flake(flake: &str) -> bool {
    flake.starts_with("github:")
        || flake.starts_with("gitlab:")
        || flake.starts_with("sourcehut:")
}

fn tui_flake_ref(flake: &str, branch: &str) -> String {
    if is_remote_forge_flake(flake) {
        let parts: Vec<&str> = flake.split('/').collect();
        if parts.len() == 2 && !branch.is_empty() {
            return format!("{flake}/{branch}");
        }
    }
    flake.to_string()
}

fn tui_flake_rev_ref(flake: &str, rev: &str) -> String {
    if is_remote_forge_flake(flake) && !rev.is_empty() {
        let parts: Vec<&str> = flake.split('/').collect();
        if parts.len() >= 2 {
            return format!("{}/{}/{rev}", parts[0], parts[1]);
        }
    }
    flake.to_string()
}

fn prefetched_rev_matches(state_dir: &Path, repo_head: Option<&str>) -> bool {
    let Some(head) = repo_head.filter(|h| !h.is_empty()) else {
        return false;
    };
    let rev_path = state_dir
        .parent()
        .unwrap_or(state_dir)
        .join(".prefetched-build-rev");
    let Ok(raw) = fs::read_to_string(rev_path) else {
        return false;
    };
    let rev = raw.trim();
    !rev.is_empty() && rev == head
}

fn ssh_known_hosts_path(cli: &Cli) -> PathBuf {
    let _ = fs::create_dir_all(&cli.state_dir);
    cli.state_dir.join("known_hosts")
}

fn add_ssh_common_args(
    cmd: &mut Command,
    cli: &Cli,
    port: &str,
    key: &str,
    is_scp: bool,
    extra_opts: &[&str],
) {
    let kh = ssh_known_hosts_path(cli);
    cmd.args(["-o", "StrictHostKeyChecking=accept-new"]);
    cmd.args(["-o", &format!("UserKnownHostsFile={}", kh.display())]);
    for opt in extra_opts {
        cmd.args(["-o", opt]);
    }
    cmd.args([if is_scp { "-P" } else { "-p" }, port]);
    if !key.is_empty() {
        cmd.args(["-i", key]);
    }
}

/// Shared shell snippet generating a working `play-civ3.sh` launcher wrapper inside
/// a compiled macOS bundle directory (`$OUT_DIR`), resolving both the `Conquests`
/// subdirectory and Wine automatically.
const MACOS_PLAY_WRAPPER_SNIPPET: &str = r#"cat > "$OUT_DIR/play-civ3.sh" <<'WRAP'
#!/usr/bin/env bash
set -euo pipefail
DIST_DIR=$(cd "$(dirname "$0")" && pwd -P)
if [ $# -lt 1 ] || [ "$1" = "-h" ] || [ "$1" = "--help" ]; then
  echo "Usage: $0 \"/path/to/Civilization III Complete\" [extra civ3-play-macos flags...]"
  exit 0
fi
GAME_IN="$1"
shift
if [ -f "$GAME_IN/Conquests/Civ3Conquests.exe" ]; then
  CONQ="$GAME_IN/Conquests"
elif [ -f "$GAME_IN/Civ3Conquests.exe" ]; then
  CONQ="$GAME_IN"
else
  echo "play-civ3.sh: Civ3Conquests.exe not found in '$GAME_IN' or '$GAME_IN/Conquests'" >&2
  exit 1
fi
WINE_BIN="${CIV3R_WINE:-}"
if [ -n "$WINE_BIN" ] && [ -x "$WINE_BIN/bin/wine" ]; then
  WINE_BIN="$WINE_BIN/bin/wine"
fi
if [ -z "$WINE_BIN" ]; then
  for c in \
    "$(command -v wine 2>/dev/null || true)" \
    "/Applications/Wine Stable.app/Contents/Resources/wine/bin/wine" \
    "/Applications/Wine Devel.app/Contents/Resources/wine/bin/wine" \
    "/opt/homebrew/bin/wine" \
    "/usr/local/bin/wine"; do
    if [ -n "$c" ] && [ -x "$c" ]; then WINE_BIN="$c"; break; fi
  done
fi
[ -n "$WINE_BIN" ] || { echo "play-civ3.sh: Wine not found. Install Wine Stable or set CIV3R_WINE=/path/to/wine." >&2; exit 1; }
export CIV3R_BRIDGE="$DIST_DIR/bin/IFC23.dll"
export CIV3R_NATIVE_DIR="$DIST_DIR/native"
[ -f "$DIST_DIR/bin/sound.dll" ] && export CIV3R_SOUND_DLL="$DIST_DIR/bin/sound.dll"
[ -f "$DIST_DIR/bin/steam_api.dll" ] && export CIV3R_STEAM_API_DLL="$DIST_DIR/bin/steam_api.dll"
[ -d "$DIST_DIR/directplay" ] && export CIV3R_DIRECTPLAY_DIR="$DIST_DIR/directplay"
export WGPU_BACKEND="${WGPU_BACKEND:-metal}"
exec "$DIST_DIR/bin/civ3-play-macos" --in-process --game "$CONQ" --wine "$WINE_BIN" "$@"
WRAP
chmod 0755 "$OUT_DIR/play-civ3.sh"
"#;

/// Shared Bash 3.2-compatible snippet that detects any existing macOS
/// `Civilization III.app` bundle (created via `civ3-app-macos bundle`) and
/// upgrades its runtime binaries + app executable in place while keeping its
/// `Contents/Resources/civ3r-app.conf`, Wine prefix, and user settings intact.
const MACOS_APP_UPGRADE_SNIPPET: &str = r#"
_c3r_arch=$(uname -m)
case "$_c3r_arch" in
  arm64|aarch64) _c3r_unix_dir=aarch64-unix ;;
  x86_64) _c3r_unix_dir=x86_64-unix ;;
  *) _c3r_unix_dir="" ;;
esac
_c3r_out_canon=$(cd "$OUT_DIR" 2>/dev/null && pwd -P || printf '%s' "$OUT_DIR")
for _c3r_app in "$HOME/Applications/Civilization III.app" "/Applications/Civilization III.app"; do
  _c3r_conf="$_c3r_app/Contents/Resources/civ3r-app.conf"
  [ -f "$_c3r_conf" ] && [ -w "$_c3r_app/Contents/MacOS" ] || continue
  _c3r_root=$(awk -F= '/^root=/{sub(/^root=/,""); print; exit}' "$_c3r_conf")
  _c3r_home=$(awk -F= '/^env=CIV3R_HOME=/{sub(/^env=CIV3R_HOME=/,""); print; exit}' "$_c3r_conf")
  _c3r_exec=$(awk -F= '/^exec=/{sub(/^exec=/,""); print; exit}' "$_c3r_conf")
  _c3r_rt="$_c3r_home"
  if [ -z "$_c3r_rt" ] && [ -n "$_c3r_exec" ]; then
    _c3r_rt=$(dirname "$(dirname "$_c3r_exec")")
  fi
  if [ -z "$_c3r_rt" ] && [ -n "$_c3r_root" ]; then
    _c3r_rt="$_c3r_root/runtime"
  fi
  if [ -n "$_c3r_rt" ] && [ -d "$_c3r_rt" ]; then
    _c3r_rt_canon=$(cd "$_c3r_rt" 2>/dev/null && pwd -P || printf '%s' "$_c3r_rt")
    if [ "$_c3r_rt_canon" != "$_c3r_out_canon" ]; then
      mkdir -p "$_c3r_rt/bin" "$_c3r_rt/native/i386-windows"
      for _bf in civ3-play-macos civ3-app-macos; do
        if [ -f "$OUT_DIR/bin/$_bf" ]; then
          install -m 755 "$OUT_DIR/bin/$_bf" "$_c3r_rt/bin/$_bf"
          /usr/bin/codesign --force -s - "$_c3r_rt/bin/$_bf"
        fi
      done
      for _df in IFC23.dll sound.dll steam_api.dll; do
        [ -f "$OUT_DIR/bin/$_df" ] && cp -f "$OUT_DIR/bin/$_df" "$_c3r_rt/bin/$_df"
      done
      if [ -f "$OUT_DIR/native/i386-windows/civ3r_native.dll" ]; then
        cp -f "$OUT_DIR/native/i386-windows/civ3r_native.dll" "$_c3r_rt/native/i386-windows/civ3r_native.dll"
      fi
      if [ -n "$_c3r_unix_dir" ] && [ -f "$OUT_DIR/native/$_c3r_unix_dir/civ3r_native.so" ]; then
        mkdir -p "$_c3r_rt/native/$_c3r_unix_dir"
        cp -f "$OUT_DIR/native/$_c3r_unix_dir/civ3r_native.so" "$_c3r_rt/native/$_c3r_unix_dir/civ3r_native.so"
        /usr/bin/codesign --force -s - "$_c3r_rt/native/$_c3r_unix_dir/civ3r_native.so"
      fi
      if [ -d "$OUT_DIR/directplay" ]; then
        mkdir -p "$_c3r_rt/directplay"
        cp -f "$OUT_DIR/directplay"/* "$_c3r_rt/directplay/"
      fi
      echo "Updated existing macOS runtime: $_c3r_rt"
    fi
  fi
  if [ -f "$OUT_DIR/bin/civ3-app-macos" ]; then
    install -m 755 "$OUT_DIR/bin/civ3-app-macos" "$_c3r_app/Contents/MacOS/civ3-app-macos"
    /usr/bin/codesign --force --deep -s - "$_c3r_app"
    echo "Updated existing macOS app bundle: $_c3r_app"
  fi
done
"#;

// ---------------------------------------------------------------------------
// Host RPC client (executes commands on the outer host via /host-rpc pipe dir)
// ---------------------------------------------------------------------------

struct HostRpc {
    dir: PathBuf,
    host_os: String,
}

impl HostRpc {
    fn from_cli(cli: &Cli) -> Option<Self> {
        let dir = cli.host_rpc_dir.clone()?;
        if dir.is_dir() {
            Some(Self {
                dir,
                host_os: cli.host_os.clone(),
            })
        } else {
            None
        }
    }

    fn exec(&self, script: &str) -> Result<(i32, String), String> {
        self.exec_with_timeout(script, Duration::from_secs(600))
    }

    fn exec_with_timeout(&self, script: &str, timeout: Duration) -> Result<(i32, String), String> {
        let id = RPC_SEQ.fetch_add(1, Ordering::SeqCst);
        let ext = if self.host_os == "windows" { "ps1" } else { "sh" };
        let req_script = self.dir.join(format!("req-{id}.{ext}"));
        let req_ready_tmp = self.dir.join(format!("req-{id}.ready.tmp"));
        let req_ready = self.dir.join(format!("req-{id}.ready"));
        let res_out = self.dir.join(format!("res-{id}.out"));
        let res_rc = self.dir.join(format!("res-{id}.rc"));
        let res_done = self.dir.join(format!("res-{id}.done"));

        if self.host_os == "windows" {
            write_windows_utf8_bom(&req_script, script)
                .map_err(|e| format!("host rpc write failed: {e}"))?;
        } else {
            fs::write(&req_script, script).map_err(|e| format!("host rpc write failed: {e}"))?;
        }
        fs::write(&req_ready_tmp, format!("{id}\n"))
            .map_err(|e| format!("host rpc signal failed: {e}"))?;
        fs::rename(&req_ready_tmp, &req_ready)
            .map_err(|e| format!("host rpc rename failed: {e}"))?;

        let deadline = Instant::now() + timeout;
        while !res_done.exists() {
            if Instant::now() > deadline {
                return Err("host rpc timed out waiting for host command".to_string());
            }
            thread::sleep(Duration::from_millis(40));
        }

        let raw_output = fs::read_to_string(&res_out).unwrap_or_default();
        let output = strip_utf8_bom(&raw_output).to_string();
        let rc: i32 = fs::read_to_string(&res_rc)
            .unwrap_or_else(|_| "1".to_string())
            .trim()
            .parse()
            .unwrap_or(1);

        let _ = fs::remove_file(&req_script);
        let _ = fs::remove_file(&req_ready);
        let _ = fs::remove_file(&res_out);
        let _ = fs::remove_file(&res_rc);
        let _ = fs::remove_file(&res_done);

        Ok((rc, output))
    }

    /// Writes a self-contained host script into `/host-rpc/post-exit.{sh,ps1}`
    /// that the bootstrapper executes headlessly AFTER the container TUI exits
    /// (so stopping/removing the container or Podman VM never kills the TUI mid-RPC).
    fn write_post_exit_script(&self, cli: &Cli, delete_env: bool, pending_deb: Option<&str>) {
        let stop_podman_vm = cli.backend == "podman"
            && !cli.podman_was_running
            && matches!(cli.host_os.as_str(), "macos" | "windows");

        if self.host_os == "windows" {
            let esc = |s: &str| s.replace('\'', "''");
            let ctr = esc(&cli.backend);
            let cn = esc(&cli.container_name);
            let wv = esc(&cli.work_volume);
            let nv = esc(&cli.nix_volume);
            let mut body = String::from("$ErrorActionPreference = 'Continue'\n");
            if delete_env {
                body.push_str(&format!(
                    "Write-Host '  [..] Removing build container and volumes...' -ForegroundColor Cyan\n\
                     & '{ctr}' rm -f '{cn}' 2>$null | Out-Null\n\
                     & '{ctr}' volume rm '{wv}' '{nv}' 2>$null | Out-Null\n\
                     Write-Host '  [OK] Removed build container and volumes' -ForegroundColor Green\n"
                ));
            } else {
                body.push_str(&format!(
                    "Write-Host '  [..] Shutting down build container...' -ForegroundColor Cyan\n\
                     & '{ctr}' stop -t 2 '{cn}' 2>$null | Out-Null\n\
                     Write-Host '  [OK] Build container stopped' -ForegroundColor Green\n"
                ));
            }
            if stop_podman_vm {
                body.push_str(
                    "Write-Host '  [..] Stopping Podman VM (was not running before install)...' -ForegroundColor Cyan\n\
                     & podman machine stop 2>$null | Out-Null\n\
                     Write-Host '  [OK] Podman VM stopped' -ForegroundColor Green\n"
                );
            }
            let _ = write_windows_utf8_bom(&self.dir.join("post-exit.ps1"), &body);
        } else {
            let esc = |s: &str| s.replace('\'', "'\\''");
            let ctr = esc(&cli.backend);
            let cn = esc(&cli.container_name);
            let wv = esc(&cli.work_volume);
            let nv = esc(&cli.nix_volume);
            let mut body = String::from("#!/usr/bin/env bash\nset +e\n");
            if delete_env {
                body.push_str(&format!(
                    "printf '  \\033[36m[..]\\033[0m Removing build container and volumes...\\n'\n\
                     '{ctr}' rm -f '{cn}' >/dev/null 2>&1 || true\n\
                     '{ctr}' volume rm '{wv}' '{nv}' >/dev/null 2>&1 || true\n\
                     printf '  \\033[32m[OK]\\033[0m Removed build container and volumes\\n'\n"
                ));
            } else {
                body.push_str(&format!(
                    "printf '  \\033[36m[..]\\033[0m Shutting down build container...\\n'\n\
                     '{ctr}' stop -t 2 '{cn}' >/dev/null 2>&1 || true\n\
                     printf '  \\033[32m[OK]\\033[0m Build container stopped\\n'\n"
                ));
            }
            if stop_podman_vm {
                body.push_str(
                    "printf '  \\033[36m[..]\\033[0m Stopping Podman VM (was not running before install)...\\n'\n\
                     podman machine stop >/dev/null 2>&1 || true\n\
                     printf '  \\033[32m[OK]\\033[0m Podman VM stopped\\n'\n"
                );
            }
            if let Some(deb) = pending_deb {
                let deb_q = esc(deb);
                body.push_str(&format!(
                    "printf '  \\033[36m[..]\\033[0m Installing Debian package (sudo password may be requested)...\\n'\n\
                     if command -v apt-get >/dev/null 2>&1; then\n\
                       sudo apt-get install -y --reinstall '{deb_q}' || sudo dpkg -i '{deb_q}'\n\
                     elif command -v dpkg >/dev/null 2>&1; then\n\
                       sudo dpkg -i '{deb_q}'\n\
                     fi\n"
                ));
            }
            let _ = fs::write(self.dir.join("post-exit.sh"), body);
        }
    }

    fn probe_macos_tools(&self) -> (bool, bool, bool) {
        let script = r#"
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
xcode=0
rust=0
nix=0
if xcode-select -p >/dev/null 2>&1 && command -v codesign >/dev/null 2>&1 && command -v cc >/dev/null 2>&1; then
  xcode=1
fi
if command -v cargo >/dev/null 2>&1 || [ -x "$HOME/.cargo/bin/cargo" ]; then
  rust=1
fi
if command -v nix >/dev/null 2>&1 || [ -r /nix/var/nix/profiles/default/etc/profile.d/nix-daemon.sh ]; then
  nix=1
fi
printf 'XCODE=%d\nRUST=%d\nNIX=%d\n' "$xcode" "$rust" "$nix"
"#;
        match self.exec(script) {
            Ok((0, out)) => parse_macos_probe(&out),
            _ => (false, false, false),
        }
    }

    fn install_macos_tools(&self, install_xcode: bool, install_rust: bool) -> Result<String, String> {
        let script = format!(
            r#"set -euo pipefail
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
if [ '{ix}' = '1' ]; then
  if ! xcode-select -p >/dev/null 2>&1 || ! command -v cc >/dev/null 2>&1; then
    echo "Triggering Apple Xcode Command Line Tools installer..."
    xcode-select --install >/dev/null 2>&1 || true
    echo "Waiting for Xcode Command Line Tools installation to complete (confirm the macOS dialog if shown)..."
    waited=0
    while ! xcode-select -p >/dev/null 2>&1 || ! command -v cc >/dev/null 2>&1; do
      sleep 3
      waited=$((waited + 3))
      if [ "$waited" -ge 1800 ]; then
        echo "Timed out waiting for Xcode Command Line Tools." >&2
        exit 1
      fi
    done
    echo "Xcode Command Line Tools ready: $(xcode-select -p)"
  fi
fi
if [ '{ir}' = '1' ]; then
  if ! command -v cargo >/dev/null 2>&1 && [ ! -x "$HOME/.cargo/bin/cargo" ]; then
    echo "Installing Rust (rustup) into $HOME/.cargo..."
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path --profile minimal
    echo "Rust toolchain ready: $("$HOME/.cargo/bin/rustc" --version)"
  fi
fi
"#,
            ix = if install_xcode { 1 } else { 0 },
            ir = if install_rust { 1 } else { 0 },
        );
        let (rc, out) = self.exec_with_timeout(&script, Duration::from_secs(2100))?;
        if rc != 0 {
            return Err(format!("macOS tool installation failed (rc={rc}):\n{out}"));
        }
        Ok(out)
    }

    fn build_local_macos(
        &self,
        ctr: &str,
        container_name: &str,
        container_repo: &str,
        container_dlls_dir: &str,
        jobs: Option<usize>,
        game_dir: &str,
        saved_out_dir: &str,
    ) -> Result<String, String> {
        let esc = |s: &str| s.replace('\'', "'\\''");
        let jobs_env = jobs
            .map(|j| format!("export CARGO_BUILD_JOBS='{j}'\n"))
            .unwrap_or_default();
        let script = format!(
            r#"set -euo pipefail
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
{jobs_env}CTR='{ctr}'
CN='{cn}'
CREPO='{crepo}'
CDLLS='{cdlls}'
GAME_DIR='{gdir}'
SAVED_OUT='{saved_out}'
BUILD_ROOT="$HOME/.cache/civ3r-macos-build"
REPO_DIR="$BUILD_ROOT/Civ3Renderer"
DLLS_DIR="$BUILD_ROOT/macos-dlls"
if [ -n "${{CIV3R_HOST_OUT_DIR:-}}" ]; then
  OUT_DIR="$CIV3R_HOST_OUT_DIR"
elif [ -n "$SAVED_OUT" ]; then
  OUT_DIR="$SAVED_OUT"
else
  OUT_DIR="$HOME/Civ3Renderer/dist/macos"
fi
case "$OUT_DIR" in '~') OUT_DIR="$HOME" ;; '~/'*) OUT_DIR="$HOME/${{OUT_DIR#\~/}}" ;; esac

mkdir -p "$BUILD_ROOT" "$DLLS_DIR" "$OUT_DIR"
find "$REPO_DIR" -depth -delete 2>/dev/null || true
find "$DLLS_DIR" -depth -delete 2>/dev/null || true
mkdir -p "$REPO_DIR" "$DLLS_DIR"

echo "==> Copying Civ3Renderer source (excluding container target/dist) and companion DLLs..."
"$CTR" exec "$CN" tar -C "$CREPO" --exclude=./target --exclude=./dist -cf - . | tar -C "$REPO_DIR" -xf -
"$CTR" cp "${{CN}}:${{CDLLS}}/." "$DLLS_DIR/"

export CIV3R_BRIDGE="$DLLS_DIR/bin/IFC23.dll"
export CIV3R_SOUND_DLL="$DLLS_DIR/bin/sound.dll"
export CIV3R_STEAM_API_DLL="$DLLS_DIR/bin/steam_api.dll"
export CIV3R_NATIVE_DLL="$DLLS_DIR/native/i386-windows/civ3r_native.dll"
[ -d "$DLLS_DIR/directplay" ] && export CIV3R_DIRECTPLAY_DIR="$DLLS_DIR/directplay"
[ -f "$DLLS_DIR/civ3_shaders.spv" ] && export CIV3_PRECOMPILED_SPV="$DLLS_DIR/civ3_shaders.spv"
[ -f "$DLLS_DIR/viewer_shaders.spv" ] && export VIEWER_PRECOMPILED_SPV="$DLLS_DIR/viewer_shaders.spv"
export CARGO_TARGET_DIR="$BUILD_ROOT/target"

cd "$REPO_DIR"
echo "==> Building native macOS Metal renderer & launcher..."
if [ -x "$HOME/.cargo/bin/cargo" ] || command -v cargo >/dev/null 2>&1; then
  bash ./tools/build-variant macos "$OUT_DIR"
elif [ -r /nix/var/nix/profiles/default/etc/profile.d/nix-daemon.sh ] || command -v nix >/dev/null 2>&1; then
  [ -r /nix/var/nix/profiles/default/etc/profile.d/nix-daemon.sh ] && . /nix/var/nix/profiles/default/etc/profile.d/nix-daemon.sh
  nix --extra-experimental-features 'nix-command flakes' run .#build-macos -- "$OUT_DIR"
else
  echo "Neither cargo nor nix found on macOS host." >&2
  exit 1
fi

echo "==> Ad-hoc code signing macOS binaries..."
for f in "$OUT_DIR/bin/civ3-play-macos" "$OUT_DIR/bin/civ3-app-macos" "$OUT_DIR/native/aarch64-unix/civ3r_native.so" "$OUT_DIR/native/x86_64-unix/civ3r_native.so"; do
  [ -f "$f" ] && /usr/bin/codesign --force -s - "$f"
done

{wrapper}
{app_upgrade}
echo "Built and signed macOS bundle at: $OUT_DIR"
if [ -n "$GAME_DIR" ]; then
  echo "Launch with: \"$OUT_DIR/play-civ3.sh\" \"$GAME_DIR\""
else
  echo "Launch with: \"$OUT_DIR/play-civ3.sh\" \"/path/to/Civilization III Complete\""
fi
"#,
            jobs_env = jobs_env,
            ctr = esc(ctr),
            cn = esc(container_name),
            crepo = esc(container_repo),
            cdlls = esc(container_dlls_dir),
            gdir = esc(game_dir),
            saved_out = esc(saved_out_dir),
            wrapper = MACOS_PLAY_WRAPPER_SNIPPET,
            app_upgrade = MACOS_APP_UPGRADE_SNIPPET,
        );
        let (rc, out) = self.exec_with_timeout(&script, Duration::from_secs(3600))?;
        if rc != 0 {
            return Err(format!("Native macOS build failed (rc={rc}):\n{out}"));
        }
        Ok(out)
    }

    fn detect_civ3_installations(&self) -> Vec<String> {
        let script = if self.host_os == "windows" {
            r#"
$candidates = [System.Collections.Generic.List[string]]::new()
$steamRoots = [System.Collections.Generic.List[string]]::new()
foreach ($regPath in @("HKCU:\Software\Valve\Steam", "HKLM:\SOFTWARE\WOW6432Node\Valve\Steam", "HKLM:\SOFTWARE\Valve\Steam")) {
    try {
        $p = (Get-ItemProperty -Path $regPath -ErrorAction SilentlyContinue)
        foreach ($prop in @("SteamPath", "InstallPath")) {
            if ($p -and $p.$prop) {
                $steamRoots.Add(($p.$prop -replace '/', '\'))
            }
        }
    } catch {}
}
foreach ($d in @("C:\Program Files (x86)\Steam", "C:\Program Files\Steam")) {
    $steamRoots.Add($d)
}
$libRoots = [System.Collections.Generic.List[string]]::new()
foreach ($sr in $steamRoots) {
    if ($sr -and [IO.Directory]::Exists($sr)) {
        $libRoots.Add($sr)
        $vdf = [IO.Path]::Combine($sr, "steamapps", "libraryfolders.vdf")
        if ([IO.File]::Exists($vdf)) {
            try {
                foreach ($line in [IO.File]::ReadLines($vdf)) {
                    if ($line -match '"path"\s+"([^"]+)"') {
                        $libRoots.Add(($Matches[1] -replace '\\\\', '\'))
                    }
                }
            } catch {}
        }
    }
}
foreach ($lr in $libRoots) {
    $candidates.Add([IO.Path]::Combine($lr, "steamapps", "common", "Sid Meier's Civilization III Complete"))
}
foreach ($d in @(
    "C:\GOG Games\Civilization III Complete",
    "C:\Program Files (x86)\GOG Galaxy\Games\Civilization III Complete",
    "C:\Games\Civilization III Complete",
    "D:\Games\Civilization III Complete",
    "E:\Games\Civilization III Complete",
    "D:\SteamLibrary\steamapps\common\Sid Meier's Civilization III Complete",
    "E:\SteamLibrary\steamapps\common\Sid Meier's Civilization III Complete"
)) {
    $candidates.Add($d)
}
$seen = @{}
foreach ($c in $candidates) {
    if ([string]::IsNullOrWhiteSpace($c)) { continue }
    $key = $c.TrimEnd('\').ToLowerInvariant()
    if ($seen.ContainsKey($key)) { continue }
    $seen[$key] = $true
    try {
        if ([IO.File]::Exists([IO.Path]::Combine($c, "Conquests", "Civ3Conquests.exe")) -or
            [IO.File]::Exists([IO.Path]::Combine($c, "Civ3Conquests.exe"))) {
            Write-Output $c
        }
    } catch {}
}
"#
        } else if self.host_os == "macos" {
            r#"
check_dir() {
  local d="$1"
  [ -n "$d" ] && [ -d "$d" ] || return 0
  if [ -f "$d/Conquests/Civ3Conquests.exe" ] || [ -f "$d/Civ3Conquests.exe" ]; then
    local canon
    canon=$(cd "$d" 2>/dev/null && pwd -P || printf '%s' "$d")
    case ":$SEEN:" in
      *":$canon:"*) ;;
      *) SEEN="${SEEN}:${canon}"; printf '%s\n' "$canon" ;;
    esac
  fi
}
SEEN=""
# Existing Civ3Renderer macOS installs / extracted game data
check_dir "$HOME/Library/Application Support/civ3r/game-transfer/extracted/Civilization III Complete"
check_dir "$HOME/Library/Application Support/civ3r/game/Civilization III Complete"
# Steam (primary + all libraries from libraryfolders.vdf)
for sroot in \
  "$HOME/Library/Application Support/Steam" \
  "$HOME/.steam/steam" \
  "$HOME/.local/share/Steam"
do
  [ -d "$sroot" ] || continue
  check_dir "$sroot/steamapps/common/Sid Meier's Civilization III Complete"
  vdf="$sroot/steamapps/libraryfolders.vdf"
  if [ -f "$vdf" ]; then
    while IFS= read -r lib; do
      [ -n "$lib" ] && check_dir "$lib/steamapps/common/Sid Meier's Civilization III Complete"
    done < <(sed -nE 's/.*"path"[[:space:]]+"([^"]+)".*/\1/p' "$vdf" 2>/dev/null || true)
  fi
done
# Common manual / GOG / bottle locations
for d in \
  "$HOME/Games/Civilization III Complete" \
  "$HOME/GOG Games/Civilization III Complete" \
  "/Applications/Civilization III Complete" \
  "$HOME/Applications/Civilization III Complete"
do
  check_dir "$d"
done
"#
        } else {
            r#"
check_dir() {
  local d="$1"
  [ -n "$d" ] && [ -d "$d" ] || return 0
  if [ -f "$d/Conquests/Civ3Conquests.exe" ] || [ -f "$d/Civ3Conquests.exe" ]; then
    local canon
    canon=$(cd "$d" 2>/dev/null && pwd -P || printf '%s' "$d")
    case ":$SEEN:" in
      *":$canon:"*) ;;
      *) SEEN="${SEEN}:${canon}"; printf '%s\n' "$canon" ;;
    esac
  fi
}
SEEN=""
# Steam (native, Flatpak, Snap) + all library folders from libraryfolders.vdf
for sroot in \
  "$HOME/.local/share/Steam" \
  "$HOME/.steam/steam" \
  "$HOME/.steam/root" \
  "$HOME/.var/app/com.valvesoftware.Steam/.local/share/Steam" \
  "$HOME/snap/steam/common/.local/share/Steam"
do
  [ -d "$sroot" ] || continue
  check_dir "$sroot/steamapps/common/Sid Meier's Civilization III Complete"
  vdf="$sroot/steamapps/libraryfolders.vdf"
  if [ -f "$vdf" ]; then
    while IFS= read -r lib; do
      [ -n "$lib" ] && check_dir "$lib/steamapps/common/Sid Meier's Civilization III Complete"
    done < <(sed -nE 's/.*"path"[[:space:]]+"([^"]+)".*/\1/p' "$vdf" 2>/dev/null || true)
  fi
done
# Existing Civ3Renderer runtime or common GOG / Games folders
for d in \
  "${XDG_DATA_HOME:-$HOME/.local/share}/civ3r/game/Civilization III Complete" \
  "$HOME/Games/Civilization III Complete" \
  "$HOME/GOG Games/Civilization III Complete"
do
  check_dir "$d"
done
"#
        };
        match self.exec(script) {
            Ok((0, out)) => out
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect(),
            _ => Vec::new(),
        }
    }

    fn validate_civ3_dir(&self, path: &str) -> Result<bool, String> {
        let script = if self.host_os == "windows" {
            let escaped = path.replace('\'', "''");
            format!(
                "$p = '{escaped}'\n\
                 if ([IO.File]::Exists([IO.Path]::Combine($p, 'Conquests', 'Civ3Conquests.exe'))) {{ Write-Output 'OK'; exit 0 }}\n\
                 if ([IO.File]::Exists([IO.Path]::Combine($p, 'Civ3Conquests.exe'))) {{ Write-Output 'OK'; exit 0 }}\n\
                 exit 1\n"
            )
        } else {
            let escaped = path.replace('\'', "'\\''");
            format!(
                "p='{escaped}'\n\
                 case \"$p\" in '~') p=\"$HOME\" ;; '~/'*) p=\"$HOME/${{p#\\~/}}\" ;; esac\n\
                 if [ -f \"$p/Conquests/Civ3Conquests.exe\" ] || [ -f \"$p/Civ3Conquests.exe\" ]; then echo OK; exit 0; fi\n\
                 exit 1\n"
            )
        };
        let (rc, _) = self.exec(&script)?;
        Ok(rc == 0)
    }

    fn detect_host_has_dpkg(&self) -> bool {
        if self.host_os != "linux" {
            return false;
        }
        matches!(self.exec("command -v dpkg >/dev/null 2>&1"), Ok((0, _)))
    }

    fn install_local_windows(
        &self,
        ctr: &str,
        container_name: &str,
        artifact_path: &str,
        game_dir: &str,
        desktop_shortcut: bool,
        start_menu_shortcut: bool,
        no_register: bool,
    ) -> Result<String, String> {
        let esc = |s: &str| s.replace('\'', "''");
        let build_only = game_dir.is_empty();
        let script = format!(
            "$ErrorActionPreference = 'Stop'\n\
             $ctr = '{ctr}'\n\
             $cn = '{cn}'\n\
             $art = '{art}'\n\
             $gdir = '{gdir}'\n\
             $buildOnly = ${bo}\n\
             $wantDesk = ${desk}\n\
             $wantStart = ${start}\n\
             $noReg = ${noreg}\n\
             $dataRoot = if ($env:LOCALAPPDATA) {{ Join-Path $env:LOCALAPPDATA 'Civ3Renderer' }} else {{ Join-Path ([IO.Path]::GetTempPath()) 'Civ3Renderer' }}\n\
             $conq = ''\n\
             $rt = ''\n\
             if (-not $buildOnly) {{\n\
               $resolved = (Resolve-Path -LiteralPath $gdir).Path\n\
               if (Test-Path -LiteralPath (Join-Path $resolved 'Conquests\\Civ3Conquests.exe')) {{\n\
                 $conq = Join-Path $resolved 'Conquests'\n\
                 $rt = Join-Path $resolved 'civ3r-wow64'\n\
               }} elseif (Test-Path -LiteralPath (Join-Path $resolved 'Civ3Conquests.exe')) {{\n\
                 $conq = $resolved\n\
                 $rt = Join-Path (Split-Path -Parent $resolved) 'civ3r-wow64'\n\
               }} else {{ throw \"Civ3Conquests.exe not found in $gdir\" }}\n\
               $stage = Join-Path $dataRoot ('stage-' + [Guid]::NewGuid().ToString('N'))\n\
               New-Item -ItemType Directory -Path $stage -Force | Out-Null\n\
               try {{\n\
                 & $ctr cp \"${{cn}}:${{art}}/.\" $stage\n\
                 if ($LASTEXITCODE -ne 0) {{ throw \"$ctr cp failed with $LASTEXITCODE\" }}\n\
                 $inst = Join-Path $stage 'install-windows.ps1'\n\
                 $params = @{{ GameDir = $conq; RuntimeDir = $rt }}\n\
                 if ($noReg) {{ $params['NoRegister'] = $true }}\n\
                 & $inst @params\n\
               }} finally {{\n\
                 if (Test-Path -LiteralPath $stage) {{ Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue }}\n\
               }}\n\
               $launcher = Join-Path $rt 'Play Civilization III (Civ3Renderer).cmd'\n\
               $icon = (Join-Path $conq 'Civ3Conquests.exe') + ',0'\n\
               $shell = New-Object -ComObject WScript.Shell\n\
               if ($wantDesk) {{\n\
                 $lnk = Join-Path ([Environment]::GetFolderPath('Desktop')) 'Civilization III (Civ3Renderer).lnk'\n\
                 $sc = $shell.CreateShortcut($lnk); $sc.TargetPath = $launcher; $sc.WorkingDirectory = $rt; $sc.IconLocation = $icon; $sc.Save()\n\
                 Write-Output \"Created Desktop shortcut: $lnk\"\n\
               }}\n\
               if ($wantStart) {{\n\
                 $lnk = Join-Path ([Environment]::GetFolderPath('Programs')) 'Civilization III (Civ3Renderer).lnk'\n\
                 $sc = $shell.CreateShortcut($lnk); $sc.TargetPath = $launcher; $sc.WorkingDirectory = $rt; $sc.IconLocation = $icon; $sc.Save()\n\
                 Write-Output \"Created Start Menu shortcut: $lnk\"\n\
               }}\n\
             }} else {{\n\
               $rt = Join-Path $dataRoot 'dist\\windows'\n\
               New-Item -ItemType Directory -Path $rt -Force | Out-Null\n\
               foreach ($sub in @('dllpath', 'runtime', 'directplay')) {{\n\
                 $old = Join-Path $rt $sub\n\
                 if (Test-Path -LiteralPath $old) {{ Remove-Item -LiteralPath $old -Recurse -Force -ErrorAction SilentlyContinue }}\n\
               }}\n\
               & $ctr cp \"${{cn}}:${{art}}/.\" $rt\n\
               if ($LASTEXITCODE -ne 0) {{ throw \"$ctr cp failed with $LASTEXITCODE\" }}\n\
             }}\n\
             Write-Output \"Installed to: $rt\"\n",
            ctr = esc(ctr),
            cn = esc(container_name),
            art = esc(artifact_path),
            gdir = esc(game_dir),
            bo = if build_only { "true" } else { "false" },
            desk = if desktop_shortcut { "true" } else { "false" },
            start = if start_menu_shortcut { "true" } else { "false" },
            noreg = if no_register { "true" } else { "false" },
        );
        let (rc, out) = self.exec(&script)?;
        if rc != 0 {
            return Err(format!("Windows host install failed (rc={rc}):\n{out}"));
        }
        Ok(out)
    }

    fn install_local_unix(
        &self,
        ctr: &str,
        container_name: &str,
        artifact_path: &str,
        artifact_kind: &str,
        install_deb: bool,
        has_admin: bool,
        game_dir: &str,
        saved_out_dir: &str,
    ) -> Result<String, String> {
        let esc = |s: &str| s.replace('\'', "'\\''");
        let script = format!(
            "set -euo pipefail\n\
             CTR='{ctr}'\n\
             CN='{cn}'\n\
             ART='{art}'\n\
             KIND='{kind}'\n\
             GDIR='{gdir}'\n\
             SAVED_OUT='{saved_out}'\n\
             if [ \"$KIND\" = 'linux-deb' ]; then\n\
               OUT=\"${{CIV3R_HOST_OUT_DIR:-$HOME/.cache/civ3r-packages}}\"\n\
               mkdir -p \"$OUT\"\n\
               NAME=$(basename \"$ART\")\n\
               \"$CTR\" cp \"${{CN}}:${{ART}}\" \"$OUT/$NAME\"\n\
               echo \"Copied Debian package to: $OUT/$NAME\"\n\
               if [ '{inst_deb}' = '1' ] && [ '{admin}' = '1' ]; then\n\
                 if sudo -n true 2>/dev/null; then\n\
                   if command -v apt-get >/dev/null 2>&1; then sudo apt-get install -y --reinstall \"$OUT/$NAME\" || sudo dpkg -i \"$OUT/$NAME\";\n\
                   elif command -v dpkg >/dev/null 2>&1; then sudo dpkg -i \"$OUT/$NAME\"; fi\n\
                 else\n\
                   echo \"PENDING_SUDO_DEB=$OUT/$NAME\"\n\
                   echo \"Will install Debian package with sudo after container exits.\"\n\
                 fi\n\
               else\n\
                 echo \"Install or upgrade with: sudo apt install --reinstall \\\"$OUT/$NAME\\\"\"\n\
               fi\n\
               if [ -n \"$GDIR\" ]; then\n\
                 echo \"Launch with: civ3renderer \\\"$GDIR\\\"\"\n\
               fi\n\
             else\n\
               SUB=$(basename \"$ART\")\n\
               if [ -n \"${{CIV3R_HOST_OUT_DIR:-}}\" ]; then\n\
                 DST=\"$CIV3R_HOST_OUT_DIR/$SUB\"\n\
               elif [ -n \"$SAVED_OUT\" ]; then\n\
                 DST=\"$SAVED_OUT\"\n\
               else\n\
                 DST=\"${{XDG_DATA_HOME:-$HOME/.local/share}}/civ3r/dist/$SUB\"\n\
               fi\n\
               case \"$DST\" in '~') DST=\"$HOME\" ;; '~/'*) DST=\"$HOME/${{DST#\\~/}}\" ;; esac\n\
               mkdir -p \"$DST\"\n\
               for _sub in bin native directplay dllpath runtime; do\n\
                 [ -d \"$DST/$_sub\" ] && find \"$DST/$_sub\" -depth -delete 2>/dev/null || true\n\
               done\n\
               \"$CTR\" cp \"${{CN}}:${{ART}}/.\" \"$DST/\"\n\
               echo \"Copied output bundle to: $DST\"\n\
               if [ -n \"$GDIR\" ]; then\n\
                 echo \"Game directory selected: $GDIR\"\n\
               fi\n\
             fi\n",
            ctr = esc(ctr),
            cn = esc(container_name),
            art = esc(artifact_path),
            kind = esc(artifact_kind),
            gdir = esc(game_dir),
            saved_out = esc(saved_out_dir),
            inst_deb = if install_deb { 1 } else { 0 },
            admin = if has_admin { 1 } else { 0 },
        );
        let (rc, out) = self.exec(&script)?;
        if rc != 0 {
            return Err(format!("Host copy/install failed (rc={rc}):\n{out}"));
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// TUI rendering
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum StepState {
    Pending,
    Running,
    Done,
    Skipped,
    Failed,
}

struct Step {
    name: String,
    state: StepState,
    started: Option<Instant>,
    elapsed: Option<Duration>,
    note: String,
}

struct Tui {
    use_tui: bool,
    terminal: Option<Terminal<CrosstermBackend<io::Stdout>>>,
    start: Instant,
    last_render: Instant,
    spinner_idx: usize,
    title: String,
    steps: Vec<Step>,
    activity: String,
    sub_percent: i32,
    sub_detail: String,
    logs: VecDeque<String>,
    display_log_path: String,
    log_writer: Option<File>,
    dry_run: bool,
}

impl Tui {
    fn new(cli: &Cli, title: String, step_names: Vec<String>) -> Self {
        let is_tty = io::stdout().is_terminal() && io::stdin().is_terminal();
        let use_tui = !cli.no_tui && is_tty;
        let log_writer = if cli.dry_run {
            None
        } else {
            if let Some(parent) = cli.log_file.parent() {
                let _ = fs::create_dir_all(parent);
            }
            OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&cli.log_file)
                .ok()
        };
        let steps = step_names
            .into_iter()
            .map(|name| Step {
                name,
                state: StepState::Pending,
                started: None,
                elapsed: None,
                note: String::new(),
            })
            .collect();
        Self {
            use_tui,
            terminal: None,
            start: Instant::now(),
            last_render: Instant::now() - Duration::from_secs(1),
            spinner_idx: 0,
            title,
            steps,
            activity: "Starting...".to_string(),
            sub_percent: -1,
            sub_detail: String::new(),
            logs: VecDeque::with_capacity(200),
            display_log_path: cli.display_log_path(),
            log_writer,
            dry_run: cli.dry_run,
        }
    }

    fn enter(&mut self) {
        if !self.use_tui || self.terminal.is_some() {
            return;
        }
        let _ = enable_raw_mode();
        let mut stdout = io::stdout();
        if execute!(stdout, EnterAlternateScreen, Hide).is_err() {
            let _ = disable_raw_mode();
            self.use_tui = false;
            return;
        }
        let backend = CrosstermBackend::new(stdout);
        match Terminal::new(backend) {
            Ok(mut term) => {
                let _ = term.clear();
                self.terminal = Some(term);
            }
            Err(_) => {
                let _ = execute!(io::stdout(), Show, LeaveAlternateScreen);
                let _ = disable_raw_mode();
                self.use_tui = false;
            }
        }
    }

    fn exit(&mut self) {
        if let Some(mut term) = self.terminal.take() {
            let _ = term.show_cursor();
            let _ = execute!(term.backend_mut(), Show, LeaveAlternateScreen);
            let _ = disable_raw_mode();
        }
    }

    fn log(&mut self, raw: &str) {
        let clean = strip_ansi(raw);
        if let Some(ref mut f) = self.log_writer {
            let _ = writeln!(f, "{clean}");
        }
        let display = simplify_nix_hashes(&clean);
        if display.is_empty() {
            return;
        }
        if self.logs.len() >= 200 {
            self.logs.pop_front();
        }
        self.logs.push_back(display.clone());
        if !self.use_tui {
            println!("    {display}");
        }
    }

    fn start_step(&mut self, idx: usize, activity: &str) {
        let total = self.steps.len();
        if let Some(s) = self.steps.get_mut(idx) {
            s.state = StepState::Running;
            s.started = Some(Instant::now());
            self.activity = if activity.is_empty() {
                s.name.clone()
            } else {
                activity.to_string()
            };
            self.sub_percent = -1;
            self.sub_detail.clear();
            if !self.use_tui {
                println!("==> [{}/{}] {}", idx + 1, total, s.name);
            }
        }
        self.render(true);
    }

    fn complete_step(&mut self, idx: usize, note: &str, skipped: bool) {
        if let Some(s) = self.steps.get_mut(idx) {
            if let Some(st) = s.started {
                s.elapsed = Some(st.elapsed());
            }
            s.state = if skipped {
                StepState::Skipped
            } else {
                StepState::Done
            };
            s.note = note.to_string();
            self.sub_percent = -1;
            self.sub_detail.clear();
            if !self.use_tui {
                let tag = if skipped { "SKIP" } else { "DONE" };
                if note.is_empty() {
                    println!("    [{tag}] {}", s.name);
                } else {
                    println!("    [{tag}] {} ({note})", s.name);
                }
            }
        }
        self.render(true);
    }

    fn fail_step(&mut self, idx: usize, msg: &str) {
        if let Some(s) = self.steps.get_mut(idx) {
            if let Some(st) = s.started {
                s.elapsed = Some(st.elapsed());
            }
            s.state = StepState::Failed;
        }
        self.activity = format!("FAILED: {msg}");
        self.log(&format!("ERROR: {msg}"));
        self.render(true);
    }

    fn overall_percent(&self) -> i32 {
        if self.steps.is_empty() {
            return 100;
        }
        let mut units = 0.0_f64;
        for s in &self.steps {
            match s.state {
                StepState::Done | StepState::Skipped => units += 1.0,
                StepState::Running => {
                    if self.sub_percent >= 0 {
                        units += f64::from(self.sub_percent.clamp(0, 100)) / 100.0;
                    } else {
                        units += 0.15;
                    }
                }
                StepState::Pending | StepState::Failed => {}
            }
        }
        ((units / self.steps.len() as f64) * 100.0).floor() as i32
    }

    fn render(&mut self, force: bool) {
        if !self.use_tui || self.terminal.is_none() {
            return;
        }
        let now = Instant::now();
        if !force && now.duration_since(self.last_render) < Duration::from_millis(80) {
            return;
        }
        self.last_render = now;
        const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        self.spinner_idx = (self.spinner_idx + 1) % SPINNER.len();

        let pct = self.overall_percent().clamp(0, 100) as u16;
        let active_step = self
            .steps
            .iter()
            .enumerate()
            .find(|(_, s)| s.state == StepState::Running)
            .map(|(i, _)| i + 1)
            .unwrap_or_else(|| {
                self.steps
                    .iter()
                    .filter(|s| matches!(s.state, StepState::Done | StepState::Skipped))
                    .count()
            });
        let total_steps = self.steps.len();
        let elapsed = format!("Elapsed {}", fmt_dur(self.start.elapsed()));
        let spin = SPINNER[self.spinner_idx];

        let title = self.title.clone();
        let activity = self.activity.clone();
        let sub_percent = self.sub_percent;
        let sub_detail = self.sub_detail.clone();
        let dry_run = self.dry_run;
        let log_path_display = self.display_log_path.clone();

        let step_rows: Vec<(String, Style, String)> = self
            .steps
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let (badge, style, tstr) = match s.state {
                    StepState::Pending => (" · ".to_string(), Style::default().fg(Color::DarkGray), String::new()),
                    StepState::Done => (
                        " ✓ ".to_string(),
                        Style::default().fg(Color::Green),
                        s.elapsed.map(fmt_dur).unwrap_or_default(),
                    ),
                    StepState::Skipped => (
                        " - ".to_string(),
                        Style::default().fg(Color::Yellow),
                        "skipped".to_string(),
                    ),
                    StepState::Running => (
                        format!(" {spin} "),
                        Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                        s.started.map(|st| fmt_dur(st.elapsed())).unwrap_or_default(),
                    ),
                    StepState::Failed => (
                        " ✗ ".to_string(),
                        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                        s.elapsed.map(fmt_dur).unwrap_or_default(),
                    ),
                };
                let mut label = format!("{badge}{}. {}", i + 1, s.name);
                if !s.note.is_empty() {
                    label.push_str(&format!(" ({})", s.note));
                }
                (label, style, tstr)
            })
            .collect();

        let logs_snapshot: Vec<String> = self.logs.iter().cloned().collect();
        let steps_height = (step_rows.len() as u16 + 2).min(12);

        if let Some(term) = self.terminal.as_mut() {
            let _ = term.draw(|frame| {
                let area = frame.area();
                let chunks = Layout::vertical([
                    Constraint::Length(3),            // Header
                    Constraint::Length(3),            // Overall progress gauge
                    Constraint::Length(steps_height), // Step checklist
                    Constraint::Length(4),            // Activity + subtask progress
                    Constraint::Min(4),               // Scrolling log output
                ])
                .split(area);

                // 1. Header
                let header_block = Block::bordered()
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(Color::Cyan));
                let header_inner = header_block.inner(chunks[0]);
                frame.render_widget(header_block, chunks[0]);
                let header_cols = Layout::horizontal([
                    Constraint::Min(10),
                    Constraint::Length(elapsed.len() as u16 + 1),
                ])
                .split(header_inner);
                frame.render_widget(
                    Paragraph::new(Line::from(Span::styled(
                        format!(" {title}"),
                        Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
                    ))),
                    header_cols[0],
                );
                frame.render_widget(
                    Paragraph::new(Line::from(Span::styled(
                        elapsed,
                        Style::default().fg(Color::DarkGray),
                    ))),
                    header_cols[1],
                );

                // 2. Overall Gauge
                let overall_gauge = Gauge::default()
                    .block(
                        Block::bordered()
                            .border_type(BorderType::Rounded)
                            .border_style(Style::default().fg(Color::DarkGray))
                            .title(format!(" Overall (Step {active_step}/{total_steps}) ")),
                    )
                    .gauge_style(Style::default().fg(Color::Cyan).bg(Color::DarkGray))
                    .percent(pct)
                    .label(format!("{pct}%"));
                frame.render_widget(overall_gauge, chunks[1]);

                // 3. Steps List
                let steps_block = Block::bordered()
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(Color::DarkGray))
                    .title(" Steps ");
                let list_inner_w = steps_block.inner(chunks[2]).width as usize;
                let items: Vec<ListItem> = step_rows
                    .iter()
                    .map(|(label, style, tstr)| {
                        let pad = list_inner_w.saturating_sub(label.chars().count() + tstr.len() + 1);
                        let line = if tstr.is_empty() {
                            Line::from(Span::styled(label.clone(), *style))
                        } else {
                            Line::from(vec![
                                Span::styled(label.clone(), *style),
                                Span::raw(" ".repeat(pad)),
                                Span::styled(tstr.clone(), Style::default().fg(Color::DarkGray)),
                            ])
                        };
                        ListItem::new(line)
                    })
                    .collect();
                frame.render_widget(List::new(items).block(steps_block), chunks[2]);

                // 4. Activity & Subtask Progress
                let act_block = Block::bordered()
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(Color::DarkGray))
                    .title(" Current Task ");
                let act_inner = act_block.inner(chunks[3]);
                frame.render_widget(act_block, chunks[3]);
                let act_rows = Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).split(act_inner);
                frame.render_widget(
                    Paragraph::new(Line::from(Span::styled(
                        format!(" {activity}"),
                        Style::default().fg(Color::White),
                    ))),
                    act_rows[0],
                );
                if sub_percent >= 0 {
                    let sp = sub_percent.clamp(0, 100) as u16;
                    let slabel = if sub_detail.is_empty() {
                        format!("{sp}%")
                    } else {
                        format!("{sp}%  {sub_detail}")
                    };
                    let sub_gauge = Gauge::default()
                        .gauge_style(Style::default().fg(Color::Green).bg(Color::DarkGray))
                        .percent(sp)
                        .label(slabel);
                    frame.render_widget(sub_gauge, act_rows[1]);
                } else {
                    let detail_txt = if sub_detail.is_empty() {
                        format!(" {spin} Working...")
                    } else {
                        format!(" {spin} {sub_detail}")
                    };
                    frame.render_widget(
                        Paragraph::new(Line::from(Span::styled(
                            detail_txt,
                            Style::default().fg(Color::DarkGray),
                        ))),
                        act_rows[1],
                    );
                }

                // 5. Scrolling Live Output
                let log_title = if dry_run {
                    " Output (dry run) ".to_string()
                } else {
                    format!(" Output (log: {log_path_display}) ")
                };
                let log_block = Block::bordered()
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(Color::DarkGray))
                    .title(log_title);
                let visible_rows = log_block.inner(chunks[4]).height as usize;
                let start = logs_snapshot.len().saturating_sub(visible_rows);
                let log_items: Vec<ListItem> = logs_snapshot[start..]
                    .iter()
                    .map(|l| {
                        let style = if l.starts_with("ERROR:") || l.contains("error:") {
                            Style::default().fg(Color::Red)
                        } else if l.starts_with("warning:") {
                            Style::default().fg(Color::Yellow)
                        } else {
                            Style::default().fg(Color::Gray)
                        };
                        ListItem::new(Line::from(Span::styled(format!(" {l}"), style)))
                    })
                    .collect();
                frame.render_widget(List::new(log_items).block(log_block), chunks[4]);
            });
        }
    }
}

impl Drop for Tui {
    fn drop(&mut self) {
        self.exit();
    }
}

/// Replaces `/nix/store/<32-char-hash>-<name>` paths in displayed log lines with
/// just `<name>` so users see readable package names instead of Nix store hashes.
fn simplify_nix_hashes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(idx) = rest.find("/nix/store/") {
        out.push_str(&rest[..idx]);
        let after = &rest[idx + "/nix/store/".len()..];
        if after.len() > 33 && after.as_bytes()[32] == b'-' {
            rest = &after[33..];
        } else {
            out.push_str("/nix/store/");
            rest = after;
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

fn fmt_dur(d: Duration) -> String {
    let s = d.as_secs();
    let h = s / 3600;
    let m = (s % 3600) / 60;
    let rem = s % 60;
    if h > 0 {
        format!("{h:02}:{m:02}:{rem:02}")
    } else {
        format!("{m:02}:{rem:02}")
    }
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for ch in chars.by_ref() {
                    if ('@'..='~').contains(&ch) {
                        break;
                    }
                }
            }
            continue;
        }
        if c == '\r' || c == '\0' {
            continue;
        }
        if c == '\t' {
            out.push(' ');
        } else {
            out.push(c);
        }
    }
    out
}

struct RawModeGuard;

impl RawModeGuard {
    fn enter() -> Option<Self> {
        if io::stdin().is_terminal() && io::stdout().is_terminal() && enable_raw_mode().is_ok() {
            Some(Self)
        } else {
            None
        }
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
    }
}

/// Drains any unread keystrokes/newlines left in the TTY buffer (for example from
/// pressing Enter during the bootstrap phase or podman/docker PTY handoff) so
/// prompts never auto-skip to their default value.
fn flush_stdin_events() {
    let Some(_guard) = RawModeGuard::enter() else {
        return;
    };
    while event::poll(Duration::from_millis(35)).unwrap_or(false) {
        let _ = event::read();
    }
}

fn read_line_prompt(prompt: &str) -> String {
    flush_stdin_events();
    print!("{prompt}");
    let _ = io::stdout().flush();
    let mut line = String::new();
    let _ = io::stdin().read_line(&mut line);
    line.trim().to_string()
}

fn prompt_yes_no(question: &str, default_yes: bool) -> bool {
    let hint = if default_yes { "[Y/n]" } else { "[y/N]" };
    if io::stdin().is_terminal() && io::stdout().is_terminal() {
        flush_stdin_events();
        print!("{question} {hint} ");
        let _ = io::stdout().flush();
        if let Some(_guard) = RawModeGuard::enter() {
            loop {
                if let Ok(Event::Key(k)) = event::read() {
                    if k.kind != KeyEventKind::Press {
                        continue;
                    }
                    if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
                        drop(_guard);
                        println!("^C");
                        std::process::exit(130);
                    }
                    match k.code {
                        KeyCode::Enter => {
                            drop(_guard);
                            println!("{}", if default_yes { "yes" } else { "no" });
                            return default_yes;
                        }
                        KeyCode::Char('y') | KeyCode::Char('Y') => {
                            drop(_guard);
                            println!("yes");
                            return true;
                        }
                        KeyCode::Char('n') | KeyCode::Char('N') => {
                            drop(_guard);
                            println!("no");
                            return false;
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    let ans = read_line_prompt(&format!("{question} {hint} ")).to_ascii_lowercase();
    if ans.is_empty() {
        default_yes
    } else {
        ans == "y" || ans == "yes"
    }
}

fn prompt_choice_owned(title: &str, options: &[(String, String)], default_idx: usize) -> usize {
    let default_idx = default_idx.min(options.len().saturating_sub(1));
    if io::stdin().is_terminal() && io::stdout().is_terminal() && !options.is_empty() {
        flush_stdin_events();
        println!();
        let mut stdout = io::stdout();
        let _ = execute!(
            stdout,
            SetForegroundColor(CtColor::White),
            Print(title),
            ResetColor,
            Print("\n"),
            SetForegroundColor(CtColor::DarkGrey),
            Print("  (Use Up/Down arrows or number keys, then Enter)\n"),
            ResetColor
        );

        let mut selected = default_idx;
        let render_options = |sel: usize, first: bool| {
            let mut out = io::stdout();
            if !first {
                let _ = execute!(out, MoveUp(options.len() as u16));
            }
            for (i, (label, desc)) in options.iter().enumerate() {
                let _ = execute!(out, MoveToColumn(0), Clear(ClearType::CurrentLine));
                if i == sel {
                    if desc.is_empty() {
                        let _ = execute!(
                            out,
                            SetForegroundColor(CtColor::Cyan),
                            Print(format!("  ▸ [{}] {label}\r\n", i + 1)),
                            ResetColor
                        );
                    } else {
                        let _ = execute!(
                            out,
                            SetForegroundColor(CtColor::Cyan),
                            Print(format!("  ▸ [{}] {:<20} ", i + 1, label)),
                            SetForegroundColor(CtColor::White),
                            Print(format!("{desc}\r\n")),
                            ResetColor
                        );
                    }
                } else if desc.is_empty() {
                    let _ = execute!(
                        out,
                        SetForegroundColor(CtColor::Grey),
                        Print(format!("    [{}] {label}\r\n", i + 1)),
                        ResetColor
                    );
                } else {
                    let _ = execute!(
                        out,
                        SetForegroundColor(CtColor::Grey),
                        Print(format!("    [{}] {:<20} ", i + 1, label)),
                        SetForegroundColor(CtColor::DarkGrey),
                        Print(format!("{desc}\r\n")),
                        ResetColor
                    );
                }
            }
            let _ = out.flush();
        };

        if let Some(_guard) = RawModeGuard::enter() {
            render_options(selected, true);
            loop {
                if let Ok(Event::Key(k)) = event::read() {
                    if k.kind != KeyEventKind::Press {
                        continue;
                    }
                    if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
                        drop(_guard);
                        println!();
                        std::process::exit(130);
                    }
                    match k.code {
                        KeyCode::Up | KeyCode::Char('k') => {
                            selected = if selected == 0 { options.len() - 1 } else { selected - 1 };
                            render_options(selected, false);
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            selected = (selected + 1) % options.len();
                            render_options(selected, false);
                        }
                        KeyCode::Enter => {
                            return selected;
                        }
                        KeyCode::Char(ch) if ch.is_ascii_digit() => {
                            let n = (ch as u8 - b'0') as usize;
                            if n >= 1 && n <= options.len() {
                                selected = n - 1;
                                render_options(selected, false);
                                return selected;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    println!();
    println!("{title}");
    for (i, (label, desc)) in options.iter().enumerate() {
        if desc.is_empty() {
            println!("  [{}] {label}", i + 1);
        } else {
            println!("  [{}] {:<20} {desc}", i + 1, label);
        }
    }
    loop {
        let raw = read_line_prompt(&format!(
            "Select [1-{}] (default: {}): ",
            options.len(),
            default_idx + 1
        ));
        if raw.is_empty() {
            return default_idx;
        }
        if let Ok(n) = raw.parse::<usize>() {
            if n >= 1 && n <= options.len() {
                return n - 1;
            }
        }
        println!("Enter a number between 1 and {}.", options.len());
    }
}

fn prompt_choice(title: &str, options: &[(&str, &str)], default_idx: usize) -> usize {
    let owned: Vec<(String, String)> = options
        .iter()
        .map(|(a, b)| ((*a).to_string(), (*b).to_string()))
        .collect();
    prompt_choice_owned(title, &owned, default_idx)
}

fn parse_macos_probe(out: &str) -> (bool, bool, bool) {
    let mut xcode = false;
    let mut rust = false;
    let mut nix = false;
    for line in out.lines() {
        let l = line.trim();
        if l == "XCODE=1" { xcode = true; }
        if l == "RUST=1" { rust = true; }
        if l == "NIX=1" { nix = true; }
    }
    (xcode, rust, nix)
}

fn probe_remote_macos_tools(cli: &Cli, choices: &SavedChoices) -> Result<(bool, bool, bool), String> {
    let mut ssh = ssh_tool_cmd("ssh", cli.no_sandbox, choices.jobs);
    add_ssh_common_args(
        &mut ssh,
        cli,
        &choices.ssh_port,
        &choices.ssh_key,
        false,
        &["ConnectTimeout=10", "BatchMode=yes"],
    );
    ssh.arg(&choices.ssh_target).arg(
        r#"export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"; x=0; r=0; n=0; xcode-select -p >/dev/null 2>&1 && command -v codesign >/dev/null 2>&1 && command -v cc >/dev/null 2>&1 && x=1; (command -v cargo >/dev/null 2>&1 || [ -x "$HOME/.cargo/bin/cargo" ]) && r=1; (command -v nix >/dev/null 2>&1 || [ -r /nix/var/nix/profiles/default/etc/profile.d/nix-daemon.sh ]) && n=1; printf 'XCODE=%d\nRUST=%d\nNIX=%d\n' "$x" "$r" "$n""#,
    );
    match ssh.output() {
        Ok(o) if o.status.success() => Ok(parse_macos_probe(&String::from_utf8_lossy(&o.stdout))),
        Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
        Err(e) => Err(format!("ssh spawn failed: {e}")),
    }
}

fn detect_civ3_installations_native(host_os: &str) -> Vec<String> {
    let script = if host_os == "macos" {
        r#"
check_dir() {
  local d="$1"
  [ -n "$d" ] && [ -d "$d" ] || return 0
  if [ -f "$d/Conquests/Civ3Conquests.exe" ] || [ -f "$d/Civ3Conquests.exe" ]; then
    local canon
    canon=$(cd "$d" 2>/dev/null && pwd -P || printf '%s' "$d")
    case ":$SEEN:" in
      *":$canon:"*) ;;
      *) SEEN="${SEEN}:${canon}"; printf '%s\n' "$canon" ;;
    esac
  fi
}
SEEN=""
check_dir "$HOME/Library/Application Support/civ3r/game-transfer/extracted/Civilization III Complete"
check_dir "$HOME/Library/Application Support/civ3r/game/Civilization III Complete"
for sroot in "$HOME/Library/Application Support/Steam" "$HOME/.steam/steam" "$HOME/.local/share/Steam"; do
  [ -d "$sroot" ] || continue
  check_dir "$sroot/steamapps/common/Sid Meier's Civilization III Complete"
  vdf="$sroot/steamapps/libraryfolders.vdf"
  if [ -f "$vdf" ]; then
    while IFS= read -r lib; do
      [ -n "$lib" ] && check_dir "$lib/steamapps/common/Sid Meier's Civilization III Complete"
    done < <(sed -nE 's/.*"path"[[:space:]]+"([^"]+)".*/\1/p' "$vdf" 2>/dev/null || true)
  fi
done
for d in "$HOME/Games/Civilization III Complete" "$HOME/GOG Games/Civilization III Complete" "/Applications/Civilization III Complete" "$HOME/Applications/Civilization III Complete"; do
  check_dir "$d"
done
"#
    } else {
        r#"
check_dir() {
  local d="$1"
  [ -n "$d" ] && [ -d "$d" ] || return 0
  if [ -f "$d/Conquests/Civ3Conquests.exe" ] || [ -f "$d/Civ3Conquests.exe" ]; then
    local canon
    canon=$(cd "$d" 2>/dev/null && pwd -P || printf '%s' "$d")
    case ":$SEEN:" in
      *":$canon:"*) ;;
      *) SEEN="${SEEN}:${canon}"; printf '%s\n' "$canon" ;;
    esac
  fi
}
SEEN=""
for sroot in "$HOME/.local/share/Steam" "$HOME/.steam/steam" "$HOME/.steam/root" "$HOME/.var/app/com.valvesoftware.Steam/.local/share/Steam" "$HOME/snap/steam/common/.local/share/Steam"; do
  [ -d "$sroot" ] || continue
  check_dir "$sroot/steamapps/common/Sid Meier's Civilization III Complete"
  vdf="$sroot/steamapps/libraryfolders.vdf"
  if [ -f "$vdf" ]; then
    while IFS= read -r lib; do
      [ -n "$lib" ] && check_dir "$lib/steamapps/common/Sid Meier's Civilization III Complete"
    done < <(sed -nE 's/.*"path"[[:space:]]+"([^"]+)".*/\1/p' "$vdf" 2>/dev/null || true)
  fi
done
for d in "${XDG_DATA_HOME:-$HOME/.local/share}/civ3r/game/Civilization III Complete" "$HOME/Games/Civilization III Complete" "$HOME/GOG Games/Civilization III Complete"; do
  check_dir "$d"
done
"#
    };
    match Command::new("bash").args(["-c", script]).output() {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

fn tail_log_lines(path: &Path, count: usize) -> Vec<String> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let lines: Vec<String> = text
        .lines()
        .map(|l| l.trim_end().to_string())
        .filter(|l| !l.trim().is_empty())
        .collect();
    let start = lines.len().saturating_sub(count);
    lines[start..].to_vec()
}

fn load_kv(path: &Path) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    if let Ok(text) = fs::read_to_string(path) {
        for line in text.lines() {
            if let Some((k, v)) = line.split_once('=') {
                map.insert(k.trim().to_string(), v.trim().to_string());
            }
        }
    }
    map
}

fn load_saved_choices(state_dir: &Path) -> Option<SavedChoices> {
    let p = state_dir.join("last-config.env");
    if !p.exists() {
        return None;
    }
    let m = load_kv(&p);
    if m.is_empty() {
        return None;
    }
    let mut c = SavedChoices::default();
    if let Some(v) = m.get("INSTALL_LOCATION") { c.install_location = v.clone(); }
    if let Some(v) = m.get("TARGET_OS") { c.target_os = v.clone(); }
    if let Some(v) = m.get("PACKAGE_FORMAT") { c.package_format = v.clone(); }
    if let Some(v) = m.get("JOBS") { c.jobs = v.parse().ok(); }
    if let Some(v) = m.get("GAME_DIR") { c.game_dir = v.clone(); }
    if let Some(v) = m.get("SOURCE_SSH_TARGET") { c.source_ssh_target = v.clone(); }
    if let Some(v) = m.get("SOURCE_SSH_PORT") { c.source_ssh_port = v.clone(); }
    if let Some(v) = m.get("SOURCE_SSH_DIR") { c.source_ssh_dir = v.clone(); }
    if let Some(v) = m.get("SSH_TARGET") { c.ssh_target = v.clone(); }
    if let Some(v) = m.get("SSH_PORT") { c.ssh_port = v.clone(); }
    if let Some(v) = m.get("SSH_KEY") { c.ssh_key = v.clone(); }
    if let Some(v) = m.get("DESKTOP_SHORTCUT") { c.desktop_shortcut = v == "1"; }
    if let Some(v) = m.get("START_MENU_SHORTCUT") { c.start_menu_shortcut = v == "1"; }
    if let Some(v) = m.get("INSTALL_DEB") { c.install_deb = v == "1"; }
    if let Some(v) = m.get("INSTALL_OUT_DIR") { c.out_dir = v.clone(); }
    Some(c)
}

fn save_choices(state_dir: &Path, c: &SavedChoices) {
    let _ = fs::create_dir_all(state_dir);
    let jobs_s = c.jobs.map(|j| j.to_string()).unwrap_or_default();
    let body = format!(
        "INSTALL_LOCATION={}\n\
         TARGET_OS={}\n\
         PACKAGE_FORMAT={}\n\
         JOBS={jobs_s}\n\
         GAME_DIR={}\n\
         SOURCE_SSH_TARGET={}\n\
         SOURCE_SSH_PORT={}\n\
         SOURCE_SSH_DIR={}\n\
         SSH_TARGET={}\n\
         SSH_PORT={}\n\
         SSH_KEY={}\n\
         DESKTOP_SHORTCUT={}\n\
         START_MENU_SHORTCUT={}\n\
         INSTALL_DEB={}\n\
         INSTALL_OUT_DIR={}\n",
        c.install_location,
        c.target_os,
        c.package_format,
        c.game_dir,
        c.source_ssh_target,
        c.source_ssh_port,
        c.source_ssh_dir,
        c.ssh_target,
        c.ssh_port,
        c.ssh_key,
        if c.desktop_shortcut { 1 } else { 0 },
        if c.start_menu_shortcut { 1 } else { 0 },
        if c.install_deb { 1 } else { 0 },
        c.out_dir,
    );
    let _ = fs::write(state_dir.join("last-config.env"), body);
}

fn describe_choices(c: &SavedChoices) -> String {
    let mut parts = vec![
        format!("location={}", c.install_location),
        format!("target={}", c.target_os),
    ];
    if c.target_os == "linux" {
        parts.push(format!("format={}", c.package_format));
    }
    if let Some(j) = c.jobs {
        parts.push(format!("jobs={j}"));
    }
    if c.install_location == "remote" && !c.ssh_target.is_empty() {
        parts.push(format!("ssh={}:{}", c.ssh_target, c.ssh_port));
    }
    if !c.game_dir.is_empty() {
        parts.push(format!("game_dir={}", c.game_dir));
    }
    if !c.out_dir.is_empty() {
        parts.push(format!("out_dir={}", c.out_dir));
    }
    parts.join(", ")
}

fn run_streamed<F>(tui: &mut Tui, mut cmd: Command, mut on_line: F) -> Result<(), String>
where
    F: FnMut(&str, &mut Tui),
{
    if tui.use_tui {
        cmd.stdin(Stdio::null());
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn command: {e}"))?;

    let queue: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
    let mut readers = Vec::new();

    if let Some(stdout) = child.stdout.take() {
        let q = Arc::clone(&queue);
        readers.push(thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                if let Ok(mut guard) = q.lock() {
                    guard.push_back(line);
                }
            }
        }));
    }
    if let Some(stderr) = child.stderr.take() {
        let q = Arc::clone(&queue);
        readers.push(thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                if let Ok(mut guard) = q.lock() {
                    guard.push_back(line);
                }
            }
        }));
    }

    let status = loop {
        let mut drained = false;
        loop {
            let next = queue.lock().ok().and_then(|mut g| g.pop_front());
            match next {
                Some(line) => {
                    drained = true;
                    on_line(&line, tui);
                }
                None => break,
            }
        }
        let mut force_redraw = false;
        while tui.use_tui && event::poll(Duration::ZERO).unwrap_or(false) {
            match event::read() {
                Ok(Event::Resize(_, _)) => {
                    force_redraw = true;
                }
                Ok(Event::Key(k))
                    if k.kind == KeyEventKind::Press
                        && k.modifiers.contains(KeyModifiers::CONTROL)
                        && k.code == KeyCode::Char('c') =>
                {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("cancelled by user (Ctrl+C)".to_string());
                }
                _ => {}
            }
        }
        tui.render(force_redraw);
        if let Some(st) = child.try_wait().map_err(|e| format!("wait error: {e}"))? {
            break st;
        }
        if !drained {
            thread::sleep(Duration::from_millis(60));
        }
    };

    for h in readers {
        let _ = h.join();
    }
    while let Some(line) = queue.lock().ok().and_then(|mut g| g.pop_front()) {
        on_line(&line, tui);
    }
    tui.render(true);

    if !status.success() {
        return Err(format!("command exited with {status}"));
    }
    Ok(())
}

fn nix_cmd(no_sandbox: bool, jobs: Option<usize>) -> Command {
    let mut cmd = Command::new("nix");
    cmd.args(["--extra-experimental-features", "nix-command flakes"]);
    if no_sandbox {
        cmd.args(["--option", "sandbox", "false"]);
    }
    if let Some(j) = jobs {
        let js = j.to_string();
        cmd.args(["--max-jobs", &js, "--cores", &js]);
        cmd.env("CARGO_BUILD_JOBS", &js);
    }
    cmd
}

fn tool_or_nix_cmd(tool: &str, pkg: &str, no_sandbox: bool, jobs: Option<usize>, args: &[&str]) -> Command {
    let has_tool = Command::new(tool)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if has_tool {
        let mut cmd = Command::new(tool);
        cmd.args(args);
        cmd
    } else {
        let mut cmd = nix_cmd(no_sandbox, jobs);
        cmd.args(["shell", pkg, "-c", tool]);
        cmd.args(args);
        cmd
    }
}

fn ssh_tool_cmd(tool: &str, no_sandbox: bool, jobs: Option<usize>) -> Command {
    let has_tool = Command::new("sh")
        .args(["-c", &format!("command -v {tool} >/dev/null 2>&1")])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if has_tool {
        Command::new(tool)
    } else {
        let mut cmd = nix_cmd(no_sandbox, jobs);
        cmd.args(["shell", "nixpkgs#openssh", "-c", tool]);
        cmd
    }
}

fn measure_disk_usage(paths: &[&Path]) -> Vec<String> {
    let existing: Vec<&Path> = paths.iter().copied().filter(|p| p.exists()).collect();
    if existing.is_empty() {
        return Vec::new();
    }
    let mut cmd = Command::new("du");
    cmd.arg("-sh");
    for p in existing {
        cmd.arg(p);
    }
    match cmd.output() {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

fn detect_ssh_agent() -> Option<String> {
    let sock = env::var("SSH_AUTH_SOCK").ok()?;
    if !sock.is_empty() && Path::new(&sock).exists() {
        Some(sock)
    } else {
        None
    }
}

fn maybe_self_update(cli: &Cli, tui: &mut Tui, step_idx: usize, choices: &SavedChoices) -> Result<bool, String> {
    if cli.skip_self_update || cli.dry_run {
        tui.complete_step(step_idx, if cli.dry_run { "dry-run" } else { "up to date" }, true);
        return Ok(false);
    }
    let cur_rev = fs::read_to_string(cli.state_dir.join("tui-rev"))
        .unwrap_or_default()
        .trim()
        .to_string();

    let ls_out = tool_or_nix_cmd(
        "git",
        "nixpkgs#git",
        cli.no_sandbox,
        choices.jobs,
        &["ls-remote", DEFAULT_TUI_URL, &format!("refs/heads/{}", cli.tui_branch)],
    )
    .output();

    let remote_rev = match ls_out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    };

    if remote_rev.is_empty() || remote_rev == cur_rev {
        let note = if !cur_rev.is_empty() {
            format!("current {}", short_rev(&cur_rev))
        } else {
            "up to date".to_string()
        };
        tui.complete_step(step_idx, &note, true);
        return Ok(false);
    }

    tui.log(&format!(
        "Newer installer TUI available ({} -> {}); compiling update...",
        if cur_rev.is_empty() { "unknown" } else { short_rev(&cur_rev) },
        short_rev(&remote_rev)
    ));
    tui.activity = "Compiling updated installer TUI...".to_string();
    tui.render(true);

    let flake_ref = tui_flake_rev_ref(&cli.tui_flake, &remote_rev);
    let mut cmd = nix_cmd(cli.no_sandbox, choices.jobs);
    cmd.arg("build");
    if is_remote_forge_flake(&flake_ref) {
        cmd.arg("--refresh");
    }
    cmd.args(["--no-link", "--print-out-paths", &flake_ref]);
    let mut built_store_path = String::new();
    run_streamed(tui, cmd, |line, t| {
        t.log(line);
        if line.starts_with("/nix/store/") {
            built_store_path = line.trim().to_string();
        }
    })?;

    let new_bin = PathBuf::from(&built_store_path).join("bin/civ3r-installer-tui");
    if !new_bin.exists() {
        tui.complete_step(step_idx, "kept current", true);
        return Ok(false);
    }

    if let Some(parent) = cli.tui_bin.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp_bin = cli.tui_bin.with_extension("new");
    fs::copy(&new_bin, &tmp_bin).map_err(|e| format!("failed to stage new TUI binary: {e}"))?;
    fs::rename(&tmp_bin, &cli.tui_bin).map_err(|e| format!("failed to install new TUI binary: {e}"))?;
    let _ = fs::create_dir_all(&cli.state_dir);
    let _ = fs::write(cli.state_dir.join("tui-rev"), format!("{remote_rev}\n"));
    save_choices(&cli.state_dir, choices);

    tui.complete_step(step_idx, &format!("updated to {}", short_rev(&remote_rev)), false);
    tui.exit();

    let mut reexec = Command::new(&cli.tui_bin);
    for arg in env::args().skip(1) {
        if arg != "--skip-self-update" && arg != "--reuse-saved" {
            reexec.arg(arg);
        }
    }
    reexec.arg("--skip-self-update").arg("--reuse-saved");
    let err = reexec.exec();
    Err(format!("failed to exec updated TUI: {err}"))
}

fn fetch_remote_head(url: &str, branch: &str, no_sandbox: bool, jobs: Option<usize>) -> Option<String> {
    let out = tool_or_nix_cmd(
        "git",
        "nixpkgs#git",
        no_sandbox,
        jobs,
        &["ls-remote", url, &format!("refs/heads/{branch}")],
    )
    .output()
    .ok()?;
    if !out.status.success() {
        return None;
    }
    let rev = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()?
        .trim()
        .to_string();
    if rev.len() >= 7 { Some(rev) } else { None }
}

fn read_installed_civ3r_rev(state_dir: &Path) -> Option<String> {
    let rev = fs::read_to_string(state_dir.join("civ3r-rev")).ok()?;
    let rev = rev.trim().to_string();
    if rev.is_empty() { None } else { Some(rev) }
}

fn write_installed_civ3r_rev(state_dir: &Path, rev: &str) {
    let _ = fs::create_dir_all(state_dir);
    let _ = fs::write(state_dir.join("civ3r-rev"), format!("{rev}\n"));
}

fn read_repo_head(repo_dir: &Path, no_sandbox: bool, jobs: Option<usize>) -> Option<String> {
    let r = repo_dir.to_string_lossy().to_string();
    let out = tool_or_nix_cmd("git", "nixpkgs#git", no_sandbox, jobs, &["-C", &r, "rev-parse", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let rev = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if rev.len() >= 7 { Some(rev) } else { None }
}

fn prompt_macos_tool_plan(
    cli: &Cli,
    rpc: Option<&HostRpc>,
    choices: &SavedChoices,
    interactive: bool,
) -> MacosToolPlan {
    let mut plan = MacosToolPlan::default();
    let is_remote = choices.install_location == "remote";
    if choices.target_os != "macos" || (cli.backend == "native" && !is_remote) || cli.dry_run {
        return plan;
    }

    let target_label = if is_remote {
        format!("remote Mac ({})", choices.ssh_target)
    } else {
        "this Mac".to_string()
    };

    let (has_xcode, has_rust, has_nix) = if is_remote {
        match probe_remote_macos_tools(cli, choices) {
            Ok(res) => res,
            Err(err) => {
                eprintln!(
                    "Warning: could not probe tools on {} via SSH ({}); skipping automatic tool installation.",
                    choices.ssh_target,
                    if err.is_empty() { "connection failed" } else { &err }
                );
                return plan;
            }
        }
    } else if let Some(r) = rpc {
        r.probe_macos_tools()
    } else {
        (false, false, false)
    };

    plan.has_xcode_clt = has_xcode;
    plan.has_rust = has_rust;
    plan.has_nix = has_nix;

    if !interactive {
        plan.install_xcode_clt = !has_xcode;
        plan.install_rust = !has_rust && !has_nix;
        return plan;
    }

    if !has_xcode {
        println!();
        println!(
            "Native macOS Metal compilation and code signing on {target_label} require Apple Xcode Command Line Tools (clang, Metal SDK, codesign)."
        );
        plan.install_xcode_clt = prompt_yes_no(
            &format!("Install Xcode Command Line Tools on {target_label} before building?"),
            true,
        );
    }

    if !has_rust && !has_nix {
        println!();
        println!(
            "Neither Rust (cargo) nor Nix was detected on {target_label}. Compiling the native macOS Metal binaries requires Rust (rustup, ~300 MB, no admin required)."
        );
        plan.install_rust = prompt_yes_no(
            &format!("Install Rust (rustup) on {target_label} before building?"),
            true,
        );
    }

    plan
}

fn resolve_interactive_choices(
    cli: &Cli,
    rpc: Option<&HostRpc>,
) -> (SavedChoices, Option<String>, MacosToolPlan) {
    let saved = load_saved_choices(&cli.state_dir);
    let interactive = !cli.yes && !cli.reuse_saved && io::stdin().is_terminal();
    let installed_rev = read_installed_civ3r_rev(&cli.state_dir);

    if cli.reuse_saved {
        if let Some(mut s) = saved {
            apply_cli_overrides(cli, &mut s);
            let plan = prompt_macos_tool_plan(cli, rpc, &s, false);
            return (s, installed_rev, plan);
        }
    }

    if cli.update_only {
        if let Some(mut s) = saved {
            apply_cli_overrides(cli, &mut s);
            let latest = if cli.dry_run {
                None
            } else {
                fetch_remote_head(&cli.repo_url, &cli.branch, cli.no_sandbox, s.jobs)
            };
            if let (Some(inst), Some(lat)) = (&installed_rev, &latest) {
                if inst == lat {
                    println!("Civ3Renderer is already up to date ({}).", short_rev(inst));
                    std::process::exit(0);
                }
            }
            let plan = prompt_macos_tool_plan(cli, rpc, &s, interactive);
            return (s, installed_rev, plan);
        }
        eprintln!("No previous installation state found; running initial setup.");
    }

    if interactive {
        if let Some(ref prev) = saved {
            let latest = if cli.dry_run {
                None
            } else {
                fetch_remote_head(&cli.repo_url, &cli.branch, cli.no_sandbox, prev.jobs)
            };
            println!();
            println!("Existing installation found:");
            println!("  Settings:  {}", describe_choices(prev));
            match (&installed_rev, &latest) {
                (Some(inst), Some(lat)) if inst == lat => {
                    println!("  Version:   {} (up to date)", &inst[..inst.len().min(7)]);
                }
                (Some(inst), Some(lat)) => {
                    println!(
                        "  Version:   {} -> {} (update available!)",
                        &inst[..inst.len().min(7)],
                        &lat[..lat.len().min(7)]
                    );
                }
                (Some(inst), None) => {
                    println!("  Version:   {}", &inst[..inst.len().min(7)]);
                }
                (None, Some(lat)) => {
                    println!("  Latest:    {}", &lat[..lat.len().min(7)]);
                }
                (None, None) => {}
            }

            let action = prompt_choice(
                "What would you like to do?",
                &[
                    ("Update", "Pull latest Civ3Renderer, rebuild incrementally, and reinstall"),
                    ("Reinstall", "Rebuild and reinstall with the exact same settings"),
                    ("Reconfigure", "Change target, paths, SSH settings, or shortcuts"),
                ],
                0,
            );
            if action == 0 || action == 1 {
                if action == 0 {
                    if let (Some(inst), Some(lat)) = (&installed_rev, &latest) {
                        if inst == lat
                            && !prompt_yes_no(
                                "Already on the latest commit. Rebuild and reinstall anyway?",
                                false,
                            )
                        {
                            println!("Nothing to update.");
                            std::process::exit(0);
                        }
                    }
                }
                let mut s = prev.clone();
                apply_cli_overrides(cli, &mut s);
                let plan = prompt_macos_tool_plan(cli, rpc, &s, interactive);
                return (s, installed_rev, plan);
            }
        }
    } else if cli.yes {
        if let Some(mut s) = saved {
            apply_cli_overrides(cli, &mut s);
            let plan = prompt_macos_tool_plan(cli, rpc, &s, false);
            return (s, installed_rev, plan);
        }
    }

    let mut c = SavedChoices::default();
    c.target_os = match cli.host_os.as_str() {
        "windows" => "windows".to_string(),
        "macos" => "macos".to_string(),
        _ => "linux".to_string(),
    };
    apply_cli_overrides(cli, &mut c);

    if !interactive {
        let plan = prompt_macos_tool_plan(cli, rpc, &c, false);
        return (c, installed_rev, plan);
    }

    println!();
    if let Some(sock) = detect_ssh_agent() {
        println!("SSH agent detected inside container: {sock}");
    }

    // 1. Local vs remote SSH
    if cli.opt_location.is_none() {
        let loc_idx = prompt_choice(
            "Where should Civ3Renderer be installed?",
            &[
                ("Local machine", &format!("Install on this {} host", cli.host_os)),
                ("Remote via SSH", "Compile here and deploy over SSH to Windows, Linux, or macOS"),
            ],
            0,
        );
        c.install_location = if loc_idx == 1 { "remote" } else { "local" }.to_string();
    }

    // 2. Target OS
    if cli.opt_target.is_none() {
        if c.install_location == "remote" {
            let t_idx = prompt_choice(
                "Select remote machine OS:",
                &[
                    ("Windows", "Cross-compile in container & deploy over SSH"),
                    ("Linux", "Compile in container & install .deb or bundle over SSH"),
                    ("macOS", "Cross-build DLLs in container & compile native Metal on the remote Mac"),
                ],
                0,
            );
            c.target_os = match t_idx {
                0 => "windows",
                1 => "linux",
                _ => "macos",
            }
            .to_string();
        } else if cli.host_os == "macos" && cli.backend != "native" {
            let t_idx = prompt_choice(
                "Select build target for this Mac:",
                &[
                    ("macOS", "Native Metal renderer for this Mac (builds DLLs in container, compiles & signs on macOS)"),
                    ("Windows", "Cross-compile a Windows bundle on this Mac"),
                ],
                0,
            );
            c.target_os = if t_idx == 1 { "windows" } else { "macos" }.to_string();
        } else {
            c.target_os = cli.host_os.clone();
        }
    }

    // 3. Remote SSH or local game folder discovery (Steam libraries + existing installs)
    if c.install_location == "remote" {
        if cli.opt_ssh_target.is_none() {
            loop {
                let t = read_line_prompt("Remote SSH target (e.g. user@192.168.1.20): ");
                if !t.is_empty() {
                    c.ssh_target = t;
                    break;
                }
            }
        }
        if cli.opt_ssh_port.is_none() {
            let p = read_line_prompt("SSH port [22]: ");
            c.ssh_port = if p.is_empty() { "22".to_string() } else { p };
        }
        if cli.opt_ssh_key.is_none() {
            let hint = if detect_ssh_agent().is_some() {
                "SSH identity key path (leave empty to use forwarded SSH agent): "
            } else {
                "SSH identity key path (leave empty for default key / password prompt): "
            };
            c.ssh_key = read_line_prompt(hint);
        }
        if cli.opt_game_dir.is_none() {
            let example = match c.target_os.as_str() {
                "windows" => r#"C:\Games\Civilization III Complete"#,
                "macos" => "/Users/you/Games/Civilization III Complete",
                _ => "/home/you/Games/Civilization III Complete",
            };
            loop {
                let d = read_line_prompt(&format!(
                    "Remote Civilization III (with C3X) directory (e.g. {example}): "
                ));
                if !d.is_empty() || c.target_os != "windows" {
                    c.game_dir = d;
                    break;
                }
                println!("A remote Windows Civilization III directory is required for SSH deployment.");
            }
        }
    } else if cli.opt_game_dir.is_none() {
        let detected = match rpc {
            Some(r) => r.detect_civ3_installations(),
            None => detect_civ3_installations_native(&cli.host_os),
        };

        let mut options: Vec<(String, String)> = Vec::new();
        println!();
        if detected.is_empty() {
            println!("No Civilization III: Complete installation was found in common or Steam locations on this machine.");
        } else {
            println!(
                "Found {} Civilization III: Complete installation(s) on this {} host:",
                detected.len(),
                cli.host_os
            );
            for path in &detected {
                options.push(("Detected install".to_string(), path.clone()));
            }
        }
        let custom_idx = options.len();
        options.push((
            "Local folder".to_string(),
            if detected.is_empty() {
                "Enter a folder path on this machine".to_string()
            } else {
                "Enter a different folder path on this machine".to_string()
            },
        ));
        let ssh_idx = options.len();
        options.push((
            "Copy over SSH".to_string(),
            "Fetch Civilization III files from another machine over SSH".to_string(),
        ));
        let build_only_idx = options.len();
        options.push((
            "Build only".to_string(),
            "Compile bundle without touching any game folder".to_string(),
        ));

        let src_idx = prompt_choice_owned(
            "Where are your Civilization III: Complete (with C3X) game files?",
            &options,
            0,
        );

        if src_idx < detected.len() {
            c.game_dir = detected[src_idx].clone();
        } else if src_idx == build_only_idx {
            c.game_dir.clear();
        } else if src_idx == ssh_idx {
            loop {
                let t = read_line_prompt("Source SSH machine (e.g. user@192.168.1.50): ");
                if !t.is_empty() {
                    c.source_ssh_target = t;
                    break;
                }
            }
            let p = read_line_prompt("Source SSH port [22]: ");
            c.source_ssh_port = if p.is_empty() { "22".to_string() } else { p };
            loop {
                let d = read_line_prompt("Path to Civilization III Complete on source machine: ");
                if !d.is_empty() {
                    c.source_ssh_dir = d;
                    break;
                }
            }
            let default_local = if cli.host_os == "windows" {
                r#"C:\Games\Civilization III Complete"#
            } else {
                "~/Games/Civilization III Complete"
            };
            let dst = read_line_prompt(&format!(
                "Local destination folder on this machine [{default_local}]: "
            ));
            c.game_dir = if dst.is_empty() {
                default_local.to_string()
            } else {
                dst
            };
        } else if src_idx == custom_idx {
            loop {
                let ans = read_line_prompt(
                    "Enter path to Civilization III Complete on host (or 'build-only'): ",
                );
                if ans.eq_ignore_ascii_case("build-only") {
                    c.game_dir.clear();
                    break;
                }
                if ans.is_empty() {
                    continue;
                }
                if let Some(r) = rpc {
                    match r.validate_civ3_dir(&ans) {
                        Ok(true) => {
                            c.game_dir = ans;
                            break;
                        }
                        Ok(false) => {
                            println!("Civ3Conquests.exe was not found in '{ans}'. Try again.");
                        }
                        Err(e) => {
                            println!("Could not validate path on host ({e}); accepting as entered.");
                            c.game_dir = ans;
                            break;
                        }
                    }
                } else if validate_civ3_dir_local(&ans) {
                    c.game_dir = expand_local_tilde(&ans).to_string_lossy().to_string();
                    break;
                } else {
                    println!("Civ3Conquests.exe was not found in '{ans}'. Try again.");
                }
            }
        }
    }

    // 4. Linux package format (check host dpkg via Host RPC or locally when native)
    if c.target_os == "linux" && cli.opt_format.is_none() {
        let host_has_dpkg = c.install_location == "remote"
            || match rpc {
                Some(r) => r.detect_host_has_dpkg(),
                None => detect_local_has_dpkg(),
            };
        if host_has_dpkg {
            let f_idx = prompt_choice(
                "Select Linux package format:",
                &[
                    ("Debian .deb", "Native package (/usr/bin/civ3renderer + app menu entry)"),
                    ("Folder bundle", "Portable dist/linux/ folder"),
                ],
                0,
            );
            c.package_format = if f_idx == 0 { "deb" } else { "bundle" }.to_string();
            if c.package_format == "deb" && cli.opt_install_deb.is_none() {
                c.install_deb = prompt_yes_no("Install the .deb package automatically once built?", true);
            }
        } else {
            c.package_format = "bundle".to_string();
        }
    }

    // 5. Local Windows shortcuts
    if c.install_location == "local" && c.target_os == "windows" && !c.game_dir.is_empty() {
        if cli.opt_desktop_shortcut.is_none() {
            c.desktop_shortcut =
                prompt_yes_no("Create a Desktop shortcut for Civilization III (Civ3Renderer)?", true);
        }
        if cli.opt_start_menu_shortcut.is_none() {
            c.start_menu_shortcut = prompt_yes_no(
                "Create a Start Menu shortcut for Civilization III (Civ3Renderer)?",
                true,
            );
        }
    }

    // 6. macOS host prerequisites (ask before installing Xcode CLT / Rust)
    let macos_plan = prompt_macos_tool_plan(cli, rpc, &c, interactive);

    (c, installed_rev, macos_plan)
}

fn apply_cli_overrides(cli: &Cli, c: &mut SavedChoices) {
    if let Some(ref v) = cli.opt_location { c.install_location = v.clone(); }
    if let Some(ref v) = cli.opt_target { c.target_os = v.clone(); }
    if let Some(ref v) = cli.opt_format { c.package_format = v.clone(); }
    if let Some(v) = cli.opt_jobs { c.jobs = Some(v); }
    if let Some(ref v) = cli.opt_game_dir { c.game_dir = v.clone(); }
    if let Some(ref v) = cli.opt_ssh_target { c.ssh_target = v.clone(); }
    if let Some(ref v) = cli.opt_ssh_port { c.ssh_port = v.clone(); }
    if let Some(ref v) = cli.opt_ssh_key { c.ssh_key = v.clone(); }
    if let Some(v) = cli.opt_desktop_shortcut { c.desktop_shortcut = v; }
    if let Some(v) = cli.opt_start_menu_shortcut { c.start_menu_shortcut = v; }
    if let Some(v) = cli.opt_install_deb { c.install_deb = v; }
}

fn parse_args() -> Result<Cli, String> {
    let mut cli = Cli {
        host_os: env::consts::OS.to_string(),
        backend: "podman".to_string(),
        container_name: "civ3r-nix-builder".to_string(),
        work_volume: env::var("CIV3R_WORK_VOLUME")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "civ3r-nix-work".to_string()),
        nix_volume: env::var("CIV3R_NIX_VOLUME")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "civ3r-nix-store".to_string()),
        podman_was_running: env::var("CIV3R_PODMAN_WAS_RUNNING")
            .ok()
            .map(|v| v == "1")
            .unwrap_or(true),
        repo_url: DEFAULT_CIV3R_URL.to_string(),
        branch: "master".to_string(),
        tui_flake: env::var("CIV3R_TUI_FLAKE")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| DEFAULT_TUI_FLAKE.to_string()),
        tui_branch: "main".to_string(),
        repo_dir: PathBuf::from("/work/Civ3Renderer"),
        state_dir: PathBuf::from("/work/state"),
        tui_bin: PathBuf::from("/work/bin/civ3r-installer-tui"),
        host_rpc_dir: Some(PathBuf::from("/host-rpc")),
        log_file: PathBuf::from("/work/civ3r-installer.log"),
        host_log_file: env::var("CIV3R_HOST_LOG_FILE")
            .ok()
            .filter(|v| !v.is_empty()),
        saved_build_prog: None,
        has_admin: true,
        no_sandbox: false,
        skip_self_update: false,
        reuse_saved: false,
        update_only: false,
        yes: false,
        no_tui: false,
        dry_run: false,
        opt_location: None,
        opt_target: None,
        opt_format: None,
        opt_jobs: None,
        opt_game_dir: None,
        opt_ssh_target: None,
        opt_ssh_port: None,
        opt_ssh_key: None,
        opt_desktop_shortcut: None,
        opt_start_menu_shortcut: None,
        opt_install_deb: None,
    };

    let args: Vec<String> = env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let mut take_val = |flag: &str| -> Result<String, String> {
            i += 1;
            args.get(i)
                .cloned()
                .ok_or_else(|| format!("{flag} requires a value"))
        };
        match a.as_str() {
            "-h" | "--help" => {
                println!(
                    "Usage: civ3r-installer-tui [options]\n\
                     \n\
                     Shared Civ3Renderer installer & updater TUI.\n\
                     Uses /host-rpc to dynamically inspect and install onto the host OS, remembers\n\
                     choices in /work/state/last-config.env, self-updates, and deploys locally or via SSH.\n"
                );
                std::process::exit(0);
            }
            "--host-os" => cli.host_os = take_val("--host-os")?,
            "--backend" => cli.backend = take_val("--backend")?,
            "--container-name" => cli.container_name = take_val("--container-name")?,
            "--work-volume" => cli.work_volume = take_val("--work-volume")?,
            "--nix-volume" => cli.nix_volume = take_val("--nix-volume")?,
            "--podman-was-running" => cli.podman_was_running = take_val("--podman-was-running")? == "1",
            "--location" => cli.opt_location = Some(take_val("--location")?),
            "--target" => cli.opt_target = Some(take_val("--target")?),
            "--package-format" => cli.opt_format = Some(take_val("--package-format")?),
            "--jobs" => {
                let raw = take_val("--jobs")?;
                let parsed: usize = raw
                    .parse()
                    .map_err(|_| format!("--jobs expects a positive integer, got '{raw}'"))?;
                if parsed == 0 {
                    return Err("--jobs must be at least 1".to_string());
                }
                cli.opt_jobs = Some(parsed);
            }
            "--game-dir" => cli.opt_game_dir = Some(take_val("--game-dir")?),
            "--ssh-target" => cli.opt_ssh_target = Some(take_val("--ssh-target")?),
            "--ssh-port" => cli.opt_ssh_port = Some(take_val("--ssh-port")?),
            "--ssh-key" => cli.opt_ssh_key = Some(take_val("--ssh-key")?),
            "--desktop-shortcut" => cli.opt_desktop_shortcut = Some(take_val("--desktop-shortcut")? == "1"),
            "--start-menu-shortcut" => cli.opt_start_menu_shortcut = Some(take_val("--start-menu-shortcut")? == "1"),
            "--install-deb" => cli.opt_install_deb = Some(take_val("--install-deb")? == "1"),
            "--has-admin" => cli.has_admin = take_val("--has-admin")? == "1",
            "--repo-url" => cli.repo_url = take_val("--repo-url")?,
            "--branch" => cli.branch = take_val("--branch")?,
            "--tui-branch" => cli.tui_branch = take_val("--tui-branch")?,
            "--repo-dir" => cli.repo_dir = PathBuf::from(take_val("--repo-dir")?),
            "--state-dir" => cli.state_dir = PathBuf::from(take_val("--state-dir")?),
            "--tui-bin" => cli.tui_bin = PathBuf::from(take_val("--tui-bin")?),
            "--host-rpc-dir" => cli.host_rpc_dir = Some(PathBuf::from(take_val("--host-rpc-dir")?)),
            "--log-file" => cli.log_file = PathBuf::from(take_val("--log-file")?),
            "--host-log-file" => cli.host_log_file = Some(take_val("--host-log-file")?),
            "--saved-build-prog" => cli.saved_build_prog = Some(PathBuf::from(take_val("--saved-build-prog")?)),
            "--no-sandbox" => cli.no_sandbox = true,
            "--skip-self-update" => cli.skip_self_update = true,
            "--reuse-saved" => cli.reuse_saved = true,
            "--update" => cli.update_only = true,
            "--yes" | "-y" => cli.yes = true,
            "--no-tui" => cli.no_tui = true,
            "--dry-run" => cli.dry_run = true,
            other => return Err(format!("unknown argument '{other}' (see --help)")),
        }
        i += 1;
    }

    if cli.backend == "docker" || cli.backend == "podman" {
        cli.no_sandbox = true;
    }
    Ok(cli)
}

fn main() {
    let cli = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("civ3r-installer-tui: {e}");
            std::process::exit(2);
        }
    };

    let rpc = HostRpc::from_cli(&cli);

    // Always stage a safe default headless post-exit script on the host right away
    // (stops the container and shuts down Podman VM if it wasn't running before)
    // so even an early error or Ctrl+C never leaves the container/VM running.
    if matches!(cli.backend.as_str(), "docker" | "podman") {
        if let Some(ref r) = rpc {
            r.write_post_exit_script(&cli, false, None);
        }
    }

    let (mut choices, prev_civ3r_rev, macos_plan) = resolve_interactive_choices(&cli, rpc.as_ref());
    if !cli.dry_run {
        save_choices(&cli.state_dir, &choices);
    }

    let is_remote = choices.install_location == "remote";
    let fetch_game_via_ssh = !is_remote && !choices.source_ssh_target.is_empty() && !choices.source_ssh_dir.is_empty();
    let container_backend = matches!(cli.backend.as_str(), "podman" | "docker");
    let macos_hybrid = choices.target_os == "macos" && (container_backend || is_remote);
    let remote_macos = is_remote && choices.target_os == "macos";
    let local_macos_hybrid = !is_remote && macos_hybrid;
    let need_macos_tool_install =
        macos_hybrid && (macos_plan.install_xcode_clt || macos_plan.install_rust);
    let want_deb = choices.target_os == "linux" && choices.package_format == "deb";
    let local_container_handoff = !is_remote && !local_macos_hybrid && rpc.is_some() && container_backend;
    let native_linux_deb_install = !is_remote && !container_backend && want_deb && choices.install_deb && cli.has_admin;
    let native_macos_finalize = !is_remote && !container_backend && choices.target_os == "macos";

    // Ensure panics restore terminal raw mode and alternate screen cleanly.
    let default_panic = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), Show, LeaveAlternateScreen);
        default_panic(info);
    }));

    let mut step_names = vec![
        "Check for newer installer TUI".to_string(),
        "Verify Nix & enable flakes".to_string(),
    ];
    if fetch_game_via_ssh {
        step_names.push(format!("Fetch Civilization III files from {}", choices.source_ssh_target));
    }
    step_names.push("Clone / update Civ3Renderer".to_string());
    if macos_hybrid {
        step_names.push("Cross-build macOS companion DLLs & GPU shaders".to_string());
        if need_macos_tool_install {
            step_names.push("Install Xcode Command Line Tools / Rust on macOS".to_string());
        }
        if remote_macos {
            step_names.push(format!("Compile & sign native macOS Metal build on {}", choices.ssh_target));
        } else {
            step_names.push("Compile & sign native macOS Metal build on this Mac".to_string());
        }
    } else {
        step_names.push(format!("Compile Civ3Renderer ({})", choices.target_os));
        if want_deb {
            step_names.push("Package Linux .deb installer".to_string());
        }
        if is_remote {
            step_names.push(format!("Deploy over SSH to {}", choices.ssh_target));
        } else if local_container_handoff {
            step_names.push(format!("Install onto {} host via host bridge", cli.host_os));
        } else if native_linux_deb_install {
            step_names.push("Install Debian .deb package on this host".to_string());
        } else if native_macos_finalize {
            step_names.push("Sign macOS binaries & update launcher".to_string());
        }
    }
    step_names.push("Measure disk usage".to_string());

    let mut title = format!(
        "Civ3Renderer Installer ({} -> {} {}, {})",
        cli.host_os, choices.install_location, choices.target_os, cli.backend
    );
    if cli.dry_run {
        title.push_str(" [DRY RUN]");
    }
    let mut tui = Tui::new(&cli, title, step_names);
    tui.enter();

    let run_result: Result<(String, String, Vec<String>, Option<String>, Option<String>), (usize, String)> = (|| {
        let mut idx = 0;
        let mut pending_host_deb: Option<String> = None;
        let mut updated_out_dir: Option<String> = None;

        // Step 0: Self-update check
        tui.start_step(idx, "Checking for newer Civ3Renderer-installer-tui...");
        let _ = maybe_self_update(&cli, &mut tui, idx, &choices).map_err(|e| (idx, e))?;
        idx += 1;

        // Step 1: Verify Nix & flakes
        tui.start_step(idx, "Checking Nix and flake configuration...");
        if cli.dry_run {
            tui.log("[dry-run] Would verify nix --version and flakes.");
            if let Some(ref r) = rpc {
                if let Ok((0, out)) = r.exec_with_timeout("echo HOST_RPC_ALIVE", Duration::from_secs(1)) {
                    tui.log(&format!("Host RPC verified: {}", out.trim()));
                }
            }
            thread::sleep(Duration::from_millis(120));
            tui.complete_step(idx, "dry-run", false);
        } else {
            if let Ok(home) = env::var("HOME") {
                let conf_dir = PathBuf::from(home).join(".config/nix");
                let _ = fs::create_dir_all(&conf_dir);
                let conf = conf_dir.join("nix.conf");
                let cur = fs::read_to_string(&conf).unwrap_or_default();
                if !cur.contains("experimental-features") {
                    let mut extra = String::from("experimental-features = nix-command flakes\n");
                    if cli.no_sandbox {
                        extra.push_str("sandbox = false\n");
                    }
                    let _ = OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&conf)
                        .and_then(|mut f| f.write_all(extra.as_bytes()));
                }
            }
            let mut cmd = nix_cmd(cli.no_sandbox, choices.jobs);
            cmd.arg("--version");
            run_streamed(&mut tui, cmd, |line, t| t.log(line)).map_err(|e| (idx, e))?;
            if let Some(j) = choices.jobs {
                tui.log(&format!("Build parallelism restricted to {j} core(s)/job(s)."));
            }
            if let Some(sock) = detect_ssh_agent() {
                tui.log(&format!("Forwarded SSH agent available: {sock}"));
            }
            tui.complete_step(idx, "flakes ready", false);
        }
        idx += 1;

        // Optional step: Fetch Civilization III game files from another machine over SSH
        if fetch_game_via_ssh {
            tui.start_step(
                idx,
                &format!(
                    "Fetching Civilization III files from {}:{} ({})...",
                    choices.source_ssh_target, choices.source_ssh_port, choices.source_ssh_dir
                ),
            );
            let already_there = match rpc.as_ref() {
                Some(r) => r.validate_civ3_dir(&choices.game_dir).unwrap_or(false),
                None => validate_civ3_dir_local(&choices.game_dir),
            };
            if cli.dry_run {
                tui.log(&format!(
                    "[dry-run] Would copy {}:{} -> {}",
                    choices.source_ssh_target, choices.source_ssh_dir, choices.game_dir
                ));
                thread::sleep(Duration::from_millis(120));
                tui.complete_step(idx, "dry-run", false);
            } else if already_there {
                tui.log(&format!(
                    "Game files already present at {}; skipping SSH transfer.",
                    choices.game_dir
                ));
                tui.complete_step(idx, "already present", true);
            } else {
                let stage_dir = if rpc.is_some() {
                    cli.state_dir.join("civ3-game-files")
                } else {
                    expand_local_tilde(&choices.game_dir)
                };
                if rpc.is_some() {
                    let _ = fs::remove_dir_all(&stage_dir);
                }
                fs::create_dir_all(&stage_dir).map_err(|e| (idx, format!("mkdir failed: {e}")))?;

                let mut scp = ssh_tool_cmd("scp", cli.no_sandbox, choices.jobs);
                scp.arg("-r");
                add_ssh_common_args(&mut scp, &cli, &choices.source_ssh_port, &choices.ssh_key, true, &[]);
                let remote_src = format!(
                    "{}:{}",
                    choices.source_ssh_target,
                    shell_single_quote(&format!("{}/.", choices.source_ssh_dir))
                );
                scp.arg(remote_src).arg(&stage_dir);
                run_streamed(&mut tui, scp, |line, t| t.log(line)).map_err(|e| (idx, e))?;

                if let Some(ref r) = rpc {
                    let stage_str = stage_dir.to_string_lossy();
                    let copy_res = if cli.host_os == "windows" {
                        let esc_dst = ps_single_quote(&choices.game_dir);
                        let esc_ctr = ps_single_quote(&cli.backend);
                        let esc_src = ps_single_quote(&format!("{}:{stage_str}/.", cli.container_name));
                        r.exec(&format!(
                            "$ErrorActionPreference='Stop'\n\
                             New-Item -ItemType Directory -Path {esc_dst} -Force | Out-Null\n\
                             & {esc_ctr} cp {esc_src} {esc_dst}\n\
                             if ($LASTEXITCODE -ne 0) {{ throw 'cp failed' }}\n"
                        ))
                    } else {
                        let esc_dst = shell_single_quote(&choices.game_dir);
                        let esc_ctr = shell_single_quote(&cli.backend);
                        let esc_src = shell_single_quote(&format!("{}:{stage_str}/.", cli.container_name));
                        r.exec(&format!(
                            "set -euo pipefail\n\
                             DST={esc_dst}\n\
                             case \"$DST\" in '~') DST=\"$HOME\" ;; '~/'*) DST=\"$HOME/${{DST#\\~/}}\" ;; esac\n\
                             mkdir -p \"$DST\"\n\
                             {esc_ctr} cp {esc_src} \"$DST/\"\n"
                        ))
                    };
                    match copy_res {
                        Ok((0, out)) => {
                            for l in out.lines() {
                                tui.log(l);
                            }
                        }
                        Ok((rc, out)) => {
                            return Err((idx, format!("host copy of game files failed (rc={rc}): {out}")));
                        }
                        Err(e) => return Err((idx, e)),
                    }
                    let _ = fs::remove_dir_all(&stage_dir);
                }
                tui.complete_step(idx, "copied via SSH", false);
            }
            idx += 1;
        }

        // Clone / update Civ3Renderer
        tui.start_step(
            idx,
            &format!("Fetching Civ3Renderer into {}...", cli.repo_dir.display()),
        );
        if cli.dry_run {
            tui.log(&format!(
                "[dry-run] Would clone/update {} (branch {}) into {}",
                cli.repo_url,
                cli.branch,
                cli.repo_dir.display()
            ));
            thread::sleep(Duration::from_millis(120));
            tui.complete_step(idx, "dry-run", false);
        } else if cli.repo_dir.join(".git").exists() {
            let repo_str = cli.repo_dir.to_string_lossy().to_string();
            let fetch = tool_or_nix_cmd(
                "git",
                "nixpkgs#git",
                cli.no_sandbox,
                choices.jobs,
                &["-C", &repo_str, "fetch", "origin", &cli.branch],
            );
            run_streamed(&mut tui, fetch, |line, t| t.log(line)).map_err(|e| (idx, e))?;
            let target_ref = format!("origin/{}", cli.branch);
            if container_backend {
                let co = tool_or_nix_cmd(
                    "git",
                    "nixpkgs#git",
                    cli.no_sandbox,
                    choices.jobs,
                    &["-C", &repo_str, "checkout", "-B", &cli.branch, "--force", &target_ref],
                );
                run_streamed(&mut tui, co, |line, t| t.log(line)).map_err(|e| (idx, e))?;
            } else {
                let st_out = tool_or_nix_cmd(
                    "git",
                    "nixpkgs#git",
                    cli.no_sandbox,
                    choices.jobs,
                    &["-C", &repo_str, "status", "--porcelain", "--untracked-files=no"],
                )
                .output()
                .map_err(|e| (idx, format!("git status failed: {e}")))?;
                if !st_out.stdout.is_empty() {
                    return Err((
                        idx,
                        format!(
                            "local checkout '{}' has uncommitted modifications; commit or stash them before updating",
                            cli.repo_dir.display()
                        ),
                    ));
                }
                let co = tool_or_nix_cmd(
                    "git",
                    "nixpkgs#git",
                    cli.no_sandbox,
                    choices.jobs,
                    &["-C", &repo_str, "checkout", "-B", &cli.branch, &target_ref],
                );
                run_streamed(&mut tui, co, |line, t| t.log(line)).map_err(|e| (idx, e))?;
            }
            tui.complete_step(idx, &cli.branch, false);
        } else {
            if let Some(parent) = cli.repo_dir.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let repo_str = cli.repo_dir.to_string_lossy().to_string();
            let clone = tool_or_nix_cmd(
                "git",
                "nixpkgs#git",
                cli.no_sandbox,
                choices.jobs,
                &["clone", "--branch", &cli.branch, &cli.repo_url, &repo_str],
            );
            run_streamed(&mut tui, clone, |line, t| t.log(line)).map_err(|e| (idx, e))?;
            tui.complete_step(idx, &cli.branch, false);
        }
        idx += 1;

        let mut artifact_path = String::new();
        let mut artifact_kind: String;

        if macos_hybrid {
            // Cross-build companion 32-bit Windows DLLs + SPIR-V shader inside container
            let build_app = ".#build-macos-dlls";
            tui.start_step(idx, "Cross-building 32-bit Windows DLLs & GPU shaders for macOS...");
            tui.sub_percent = 5;
            tui.sub_detail = "Evaluating Nix flake & fetching build dependencies...".to_string();
            tui.render(true);

            if cli.dry_run {
                for (p, m) in [(40, "Building i686 DLLs"), (80, "Compiling SPIR-V shaders"), (100, "Staged")] {
                    tui.sub_percent = p;
                    tui.sub_detail = m.to_string();
                    tui.log(&format!("[dry-run] {m}"));
                    tui.render(true);
                    thread::sleep(Duration::from_millis(120));
                }
                tui.complete_step(idx, "dry-run", false);
            } else {
                let mut cmd = nix_cmd(cli.no_sandbox, choices.jobs);
                cmd.args(["run", build_app]).current_dir(&cli.repo_dir);
                let mut crate_count: i32 = 0;
                run_streamed(&mut tui, cmd, |line, t| {
                    t.log(line);
                    if line.contains("copying path '/nix/store/") || line.contains("downloading 'https://") {
                        if t.sub_percent < 25 { t.sub_percent = 20; }
                        t.sub_detail = "Fetching Nix store packages...".to_string();
                    } else if line.contains("rustup") || line.contains("toolchain") {
                        if t.sub_percent < 35 { t.sub_percent = 30; }
                        t.sub_detail = "Setting up Rust toolchain...".to_string();
                    } else if line.contains("civ3-shaders") || line.contains("spirv") {
                        if t.sub_percent < 75 { t.sub_percent = 70; }
                        t.sub_detail = "Precompiling GPU shaders (SPIR-V)...".to_string();
                    } else if let Some(rest) = line.trim_start().strip_prefix("Compiling ") {
                        crate_count += 1;
                        let est = (35 + crate_count / 6).min(88);
                        if est > t.sub_percent { t.sub_percent = est; }
                        let name = rest.split_whitespace().next().unwrap_or(rest);
                        t.sub_detail = format!("Compiling {name} ({crate_count} crates)...");
                    }
                })
                .map_err(|e| (idx, e))?;
                tui.sub_percent = 100;
                tui.complete_step(idx, "dist/macos-dlls", false);
            }
            let dlls_dir = cli
                .repo_dir
                .join("dist/macos-dlls")
                .to_string_lossy()
                .to_string();
            idx += 1;

            // Optional step: Install consented Xcode CLT / Rust on the target Mac
            if need_macos_tool_install {
                tui.start_step(idx, "Installing consented macOS build tools...");
                if cli.dry_run {
                    tui.log(&format!(
                        "[dry-run] Would install on Mac: xcode_clt={}, rust={}",
                        macos_plan.install_xcode_clt, macos_plan.install_rust
                    ));
                    thread::sleep(Duration::from_millis(120));
                    tui.complete_step(idx, "dry-run", false);
                } else if remote_macos {
                    let mut cmd = ssh_tool_cmd("ssh", cli.no_sandbox, choices.jobs);
                    add_ssh_common_args(&mut cmd, &cli, &choices.ssh_port, &choices.ssh_key, false, &[]);
                    let remote_setup = format!(
                        r#"set -euo pipefail
if [ '{ix}' = '1' ] && ! xcode-select -p >/dev/null 2>&1; then
  echo "Installing Xcode Command Line Tools on remote Mac..."
  xcode-select --install >/dev/null 2>&1 || true
  if ! xcode-select -p >/dev/null 2>&1; then
    label=$(softwareupdate -l 2>/dev/null | sed -nE 's/^\* Label: (Command Line Tools.*)/\1/p' | head -n 1 || true)
    if [ -n "$label" ]; then
      softwareupdate -i "$label" --verbose
    fi
  fi
  xcode-select -p >/dev/null 2>&1 || {{ echo "Xcode Command Line Tools installation did not complete." >&2; exit 1; }}
fi
if [ '{ir}' = '1' ] && ! command -v cargo >/dev/null 2>&1 && [ ! -x "$HOME/.cargo/bin/cargo" ]; then
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path --profile minimal
fi
"#,
                        ix = if macos_plan.install_xcode_clt { 1 } else { 0 },
                        ir = if macos_plan.install_rust { 1 } else { 0 },
                    );
                    cmd.arg(&choices.ssh_target).arg(remote_setup);
                    run_streamed(&mut tui, cmd, |line, t| t.log(line)).map_err(|e| (idx, e))?;
                    tui.complete_step(idx, "tools ready", false);
                } else if let Some(ref r) = rpc {
                    tui.sub_detail = "Confirm the macOS dialog if Xcode CLT prompt appears...".to_string();
                    tui.render(true);
                    let out = r
                        .install_macos_tools(macos_plan.install_xcode_clt, macos_plan.install_rust)
                        .map_err(|e| (idx, e))?;
                    for line in out.lines() {
                        tui.log(line);
                    }
                    tui.complete_step(idx, "tools ready", false);
                }
                idx += 1;
            }

            // Native macOS Metal compilation + codesign on the Mac
            if remote_macos {
                tui.start_step(
                    idx,
                    &format!("Compiling & signing native macOS build on {}...", choices.ssh_target),
                );
                if cli.dry_run {
                    tui.log(&format!(
                        "[dry-run] Would copy DLLs and build macOS Metal bundle on {}:{}",
                        choices.ssh_target, choices.ssh_port
                    ));
                    thread::sleep(Duration::from_millis(120));
                    tui.complete_step(idx, "dry-run", false);
                } else {
                    let mut ssh_mk = ssh_tool_cmd("ssh", cli.no_sandbox, choices.jobs);
                    add_ssh_common_args(&mut ssh_mk, &cli, &choices.ssh_port, &choices.ssh_key, false, &[]);
                    ssh_mk
                        .arg(&choices.ssh_target)
                        .arg("find ~/Civ3Renderer-dlls -depth -delete 2>/dev/null || true; mkdir -p ~/Civ3Renderer-dlls");
                    run_streamed(&mut tui, ssh_mk, |line, t| t.log(line)).map_err(|e| (idx, e))?;

                    let mut scp = ssh_tool_cmd("scp", cli.no_sandbox, choices.jobs);
                    scp.arg("-r");
                    add_ssh_common_args(&mut scp, &cli, &choices.ssh_port, &choices.ssh_key, true, &[]);
                    scp.arg(format!("{dlls_dir}/."))
                        .arg(format!("{}:~/Civ3Renderer-dlls/", choices.ssh_target));
                    run_streamed(&mut tui, scp, |line, t| t.log(line)).map_err(|e| (idx, e))?;

                    let mut cmd = ssh_tool_cmd("ssh", cli.no_sandbox, choices.jobs);
                    add_ssh_common_args(&mut cmd, &cli, &choices.ssh_port, &choices.ssh_key, false, &[]);
                    let br_q = shell_single_quote(&cli.branch);
                    let url_q = shell_single_quote(&cli.repo_url);
                    let gdir_q = shell_single_quote(&choices.game_dir);
                    let remote_script = format!(
                        r#"set -euo pipefail
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
[ -r /nix/var/nix/profiles/default/etc/profile.d/nix-daemon.sh ] && . /nix/var/nix/profiles/default/etc/profile.d/nix-daemon.sh
BR={br_q}
URL={url_q}
GAME_DIR={gdir_q}
OUT_DIR="$HOME/Civ3Renderer/dist/macos"
if [ -d ~/Civ3Renderer/.git ]; then
  git -C ~/Civ3Renderer fetch origin "$BR" && git -C ~/Civ3Renderer checkout -B "$BR" "origin/$BR"
else
  git clone --branch "$BR" "$URL" ~/Civ3Renderer
fi
export CIV3R_BRIDGE="$HOME/Civ3Renderer-dlls/bin/IFC23.dll"
export CIV3R_SOUND_DLL="$HOME/Civ3Renderer-dlls/bin/sound.dll"
export CIV3R_STEAM_API_DLL="$HOME/Civ3Renderer-dlls/bin/steam_api.dll"
export CIV3R_NATIVE_DLL="$HOME/Civ3Renderer-dlls/native/i386-windows/civ3r_native.dll"
[ -d "$HOME/Civ3Renderer-dlls/directplay" ] && export CIV3R_DIRECTPLAY_DIR="$HOME/Civ3Renderer-dlls/directplay"
[ -f "$HOME/Civ3Renderer-dlls/civ3_shaders.spv" ] && export CIV3_PRECOMPILED_SPV="$HOME/Civ3Renderer-dlls/civ3_shaders.spv"
[ -f "$HOME/Civ3Renderer-dlls/viewer_shaders.spv" ] && export VIEWER_PRECOMPILED_SPV="$HOME/Civ3Renderer-dlls/viewer_shaders.spv"
cd ~/Civ3Renderer
if command -v cargo >/dev/null 2>&1; then
  bash ./tools/build-variant macos "$OUT_DIR"
else
  nix --extra-experimental-features 'nix-command flakes' run .#build-macos -- "$OUT_DIR"
fi
for f in "$OUT_DIR/bin/civ3-play-macos" "$OUT_DIR/bin/civ3-app-macos" "$OUT_DIR/native/aarch64-unix/civ3r_native.so" "$OUT_DIR/native/x86_64-unix/civ3r_native.so"; do
  [ -f "$f" ] && /usr/bin/codesign --force -s - "$f"
done
{wrapper}
{app_upgrade}
if [ -n "$GAME_DIR" ]; then
  echo "Launch on remote Mac with: \"$OUT_DIR/play-civ3.sh\" \"$GAME_DIR\""
fi
"#,
                        br_q = br_q,
                        url_q = url_q,
                        gdir_q = gdir_q,
                        wrapper = MACOS_PLAY_WRAPPER_SNIPPET,
                        app_upgrade = MACOS_APP_UPGRADE_SNIPPET,
                    );
                    cmd.arg(&choices.ssh_target).arg(remote_script);
                    run_streamed(&mut tui, cmd, |line, t| t.log(line)).map_err(|e| (idx, e))?;
                    tui.complete_step(idx, "built & signed on remote Mac", false);
                }
                artifact_path = format!("{}:~/Civ3Renderer/dist/macos", choices.ssh_target);
                artifact_kind = "remote-macos".to_string();
                idx += 1;
            } else {
                tui.start_step(idx, "Compiling & signing native macOS Metal build on this Mac...");
                tui.sub_detail = "Running native macOS build via host bridge...".to_string();
                tui.render(true);
                if cli.dry_run {
                    tui.log("[dry-run] Would copy DLLs/source to macOS host, build Metal renderer, and codesign.");
                    thread::sleep(Duration::from_millis(120));
                    tui.complete_step(idx, "dry-run", false);
                    artifact_path = "dist/macos".to_string();
                } else if let Some(ref r) = rpc {
                    let out = r
                        .build_local_macos(
                            &cli.backend,
                            &cli.container_name,
                            &cli.repo_dir.to_string_lossy(),
                            &dlls_dir,
                            choices.jobs,
                            &choices.game_dir,
                            &choices.out_dir,
                        )
                        .map_err(|e| (idx, e))?;
                    for line in out.lines() {
                        tui.log(line);
                        if let Some(p) = line.strip_prefix("Built and signed macOS bundle at: ") {
                            let trimmed = p.trim().to_string();
                            updated_out_dir = Some(trimmed.clone());
                            artifact_path = trimmed;
                        }
                    }
                    if artifact_path.is_empty() {
                        artifact_path = "~/Civ3Renderer/dist/macos".to_string();
                    }
                    tui.complete_step(idx, "built & signed on Mac", false);
                }
                artifact_kind = "macos-bundle".to_string();
                idx += 1;
            }
        } else {
            // Compile target inside container / native Nix
            let build_app = format!(".#build-{}", choices.target_os);
            let expected_prog_tag = format!("build-{}", choices.target_os);
            tui.start_step(idx, &format!("Compiling Civ3Renderer ({build_app})..."));
            tui.sub_percent = 5;
            tui.sub_detail = "Evaluating Nix flake & fetching build dependencies...".to_string();
            tui.render(true);

            if cli.dry_run {
                for (p, m) in [(30, "Fetching Nix deps"), (70, "Compiling Rust & shaders"), (100, "Bundled")] {
                    tui.sub_percent = p;
                    tui.sub_detail = m.to_string();
                    tui.log(&format!("[dry-run] {m}"));
                    tui.render(true);
                    thread::sleep(Duration::from_millis(120));
                }
                tui.complete_step(idx, "dry-run", false);
            } else {
                let repo_head = read_repo_head(&cli.repo_dir, cli.no_sandbox, choices.jobs);
                let use_saved = if cli.repo_url == DEFAULT_CIV3R_URL
                    && cli.branch == "master"
                    && prefetched_rev_matches(&cli.state_dir, repo_head.as_deref())
                {
                    cli.saved_build_prog.as_ref().filter(|p| {
                        p.exists()
                            && p.file_name()
                                .and_then(|n| n.to_str())
                                .map(|n| n.ends_with(&expected_prog_tag))
                                .unwrap_or(false)
                    })
                } else {
                    None
                };
                let mut cmd = if let Some(prog) = use_saved {
                    tui.log(&format!("Using pre-evaluated build program: {}", prog.display()));
                    let mut c = Command::new(prog);
                    if let Some(j) = choices.jobs {
                        c.env("CARGO_BUILD_JOBS", j.to_string());
                    }
                    c
                } else {
                    let mut c = nix_cmd(cli.no_sandbox, choices.jobs);
                    c.args(["run", &build_app]);
                    c
                };
                cmd.current_dir(&cli.repo_dir);
                let mut crate_count: i32 = 0;
                run_streamed(&mut tui, cmd, |line, t| {
                    t.log(line);
                    if line.contains("copying path '/nix/store/") || line.contains("downloading 'https://") {
                        if t.sub_percent < 25 { t.sub_percent = 20; }
                        t.sub_detail = "Fetching Nix store packages...".to_string();
                    } else if line.contains("rustup") || line.contains("toolchain") {
                        if t.sub_percent < 35 { t.sub_percent = 30; }
                        t.sub_detail = "Setting up Rust toolchain...".to_string();
                    } else if line.contains("civ3-shaders") || line.contains("spirv") {
                        if t.sub_percent < 55 { t.sub_percent = 50; }
                        t.sub_detail = "Compiling GPU shaders (SPIR-V)...".to_string();
                    } else if let Some(rest) = line.trim_start().strip_prefix("Compiling ") {
                        crate_count += 1;
                        let est = (35 + crate_count / 8).min(88);
                        if est > t.sub_percent { t.sub_percent = est; }
                        let name = rest.split_whitespace().next().unwrap_or(rest);
                        t.sub_detail = format!("Compiling {name} ({crate_count} crates)...");
                    } else if line.contains("dist/windows") || line.contains("dist/linux") || line.contains("dist/macos") {
                        t.sub_percent = 95;
                        t.sub_detail = format!("Assembling dist/{}...", choices.target_os);
                    }
                })
                .map_err(|e| (idx, e))?;
                tui.sub_percent = 100;
                tui.complete_step(idx, &format!("dist/{}", choices.target_os), false);
            }
            artifact_path = cli
                .repo_dir
                .join(format!("dist/{}", choices.target_os))
                .to_string_lossy()
                .to_string();
            artifact_kind = format!("{}-bundle", choices.target_os);
            idx += 1;

            if want_deb {
                tui.start_step(idx, "Packaging dist/linux into civ3renderer_0.1.0_amd64.deb...");
                if cli.dry_run {
                    tui.log("[dry-run] Would run nix run .#build-linux-deb");
                    thread::sleep(Duration::from_millis(120));
                    tui.complete_step(idx, "dry-run", false);
                } else {
                    let mut cmd = nix_cmd(cli.no_sandbox, choices.jobs);
                    cmd.args(["run", ".#build-linux-deb"]).current_dir(&cli.repo_dir);
                    run_streamed(&mut tui, cmd, |line, t| t.log(line)).map_err(|e| (idx, e))?;
                    tui.complete_step(idx, "civ3renderer_0.1.0_amd64.deb", false);
                }
                artifact_path = cli
                    .repo_dir
                    .join("dist/civ3renderer_0.1.0_amd64.deb")
                    .to_string_lossy()
                    .to_string();
                artifact_kind = "linux-deb".to_string();
                idx += 1;
            }

            if is_remote {
                tui.start_step(
                    idx,
                    &format!("Deploying {} build over SSH to {}...", choices.target_os, choices.ssh_target),
                );
                if cli.dry_run {
                    tui.log(&format!(
                        "[dry-run] Would deploy {artifact_path} ({artifact_kind}) over SSH to {}:{} (game_dir={})",
                        choices.ssh_target, choices.ssh_port, choices.game_dir
                    ));
                    thread::sleep(Duration::from_millis(120));
                    tui.complete_step(idx, "dry-run", false);
                } else if choices.target_os == "windows" {
                    let kh = ssh_known_hosts_path(&cli);
                    let mut cmd = nix_cmd(cli.no_sandbox, choices.jobs);
                    cmd.args([
                        "run",
                        ".#deploy-windows",
                        "--",
                        "--port",
                        &choices.ssh_port,
                        "--ssh-opt",
                        "StrictHostKeyChecking=accept-new",
                        "--ssh-opt",
                        &format!("UserKnownHostsFile={}", kh.display()),
                    ]);
                    if !choices.ssh_key.is_empty() {
                        cmd.args(["--identity", &choices.ssh_key]);
                    }
                    cmd.arg(&choices.ssh_target)
                        .arg(&choices.game_dir)
                        .current_dir(&cli.repo_dir);
                    run_streamed(&mut tui, cmd, |line, t| t.log(line)).map_err(|e| (idx, e))?;
                    tui.complete_step(idx, "deployed", false);
                } else if choices.target_os == "linux" {
                    if want_deb {
                        let mut scp = ssh_tool_cmd("scp", cli.no_sandbox, choices.jobs);
                        add_ssh_common_args(&mut scp, &cli, &choices.ssh_port, &choices.ssh_key, true, &[]);
                        scp.arg(&artifact_path)
                            .arg(format!("{}:/tmp/civ3renderer_0.1.0_amd64.deb", choices.ssh_target));
                        run_streamed(&mut tui, scp, |line, t| t.log(line)).map_err(|e| (idx, e))?;

                        if choices.install_deb {
                            let install_cmd = "sudo -n apt-get install -y --reinstall /tmp/civ3renderer_0.1.0_amd64.deb || sudo -n dpkg -i /tmp/civ3renderer_0.1.0_amd64.deb";
                            let mut ssh = ssh_tool_cmd("ssh", cli.no_sandbox, choices.jobs);
                            add_ssh_common_args(&mut ssh, &cli, &choices.ssh_port, &choices.ssh_key, false, &[]);
                            ssh.arg(&choices.ssh_target).arg(install_cmd);
                            if let Err(err) = run_streamed(&mut tui, ssh, |line, t| t.log(line)) {
                                if !cli.yes && io::stdin().is_terminal() {
                                    tui.log("Remote sudo requires a password; prompting interactively...");
                                    tui.exit();
                                    let mut ssh_tty = ssh_tool_cmd("ssh", cli.no_sandbox, choices.jobs);
                                    ssh_tty.arg("-t");
                                    add_ssh_common_args(&mut ssh_tty, &cli, &choices.ssh_port, &choices.ssh_key, false, &[]);
                                    ssh_tty.arg(&choices.ssh_target).arg(
                                        "sudo apt-get install -y --reinstall /tmp/civ3renderer_0.1.0_amd64.deb || sudo dpkg -i /tmp/civ3renderer_0.1.0_amd64.deb",
                                    );
                                    let st = ssh_tty.status();
                                    tui.enter();
                                    match st {
                                        Ok(s) if s.success() => {}
                                        Ok(s) => return Err((idx, format!("remote .deb install exited with {s}"))),
                                        Err(e) => return Err((idx, format!("remote .deb install failed: {e}"))),
                                    }
                                } else {
                                    return Err((idx, err));
                                }
                            }
                        }
                    } else {
                        let mut ssh_mk = ssh_tool_cmd("ssh", cli.no_sandbox, choices.jobs);
                        add_ssh_common_args(&mut ssh_mk, &cli, &choices.ssh_port, &choices.ssh_key, false, &[]);
                        ssh_mk.arg(&choices.ssh_target).arg(
                            "find ~/civ3renderer-dist/linux -depth -delete 2>/dev/null || true; mkdir -p ~/civ3renderer-dist/linux",
                        );
                        run_streamed(&mut tui, ssh_mk, |line, t| t.log(line)).map_err(|e| (idx, e))?;

                        let mut scp = ssh_tool_cmd("scp", cli.no_sandbox, choices.jobs);
                        scp.arg("-r");
                        add_ssh_common_args(&mut scp, &cli, &choices.ssh_port, &choices.ssh_key, true, &[]);
                        scp.arg(format!("{artifact_path}/."))
                            .arg(format!("{}:~/civ3renderer-dist/linux/", choices.ssh_target));
                        run_streamed(&mut tui, scp, |line, t| t.log(line)).map_err(|e| (idx, e))?;
                    }
                    tui.complete_step(idx, "deployed", false);
                }
                idx += 1;
            } else if local_container_handoff {
                tui.start_step(idx, &format!("Installing onto {} host via host bridge...", cli.host_os));
                if cli.dry_run {
                    tui.log(&format!(
                        "[dry-run] Would copy {artifact_path} ({artifact_kind}) onto {} host via /host-rpc",
                        cli.host_os
                    ));
                    thread::sleep(Duration::from_millis(120));
                    tui.complete_step(idx, "dry-run", false);
                } else if let Some(ref r) = rpc {
                    let out = if cli.host_os == "windows" {
                        r.install_local_windows(
                            &cli.backend,
                            &cli.container_name,
                            &artifact_path,
                            &choices.game_dir,
                            choices.desktop_shortcut,
                            choices.start_menu_shortcut,
                            !cli.has_admin,
                        )
                        .map_err(|e| (idx, e))?
                    } else {
                        r.install_local_unix(
                            &cli.backend,
                            &cli.container_name,
                            &artifact_path,
                            &artifact_kind,
                            choices.install_deb,
                            cli.has_admin,
                            &choices.game_dir,
                            &choices.out_dir,
                        )
                        .map_err(|e| (idx, e))?
                    };
                    for line in out.lines() {
                        if let Some(deb) = line.strip_prefix("PENDING_SUDO_DEB=") {
                            pending_host_deb = Some(deb.trim().to_string());
                            continue;
                        }
                        tui.log(line);
                        if let Some(p) = line.strip_prefix("Installed to: ") {
                            artifact_path = p.trim().to_string();
                        } else if let Some(p) = line.strip_prefix("Copied output bundle to: ") {
                            let trimmed = p.trim().to_string();
                            updated_out_dir = Some(trimmed.clone());
                            artifact_path = trimmed;
                        } else if let Some(p) = line.strip_prefix("Copied Debian package to: ") {
                            artifact_path = p.trim().to_string();
                        }
                    }
                    let note = if pending_host_deb.is_some() {
                        "copied; sudo install after exit"
                    } else {
                        "installed on host"
                    };
                    tui.complete_step(idx, note, false);
                }
                idx += 1;
            } else if native_linux_deb_install {
                tui.start_step(idx, "Installing Debian .deb package on this host...");
                if cli.dry_run {
                    tui.log(&format!(
                        "[dry-run] Would install {artifact_path} with sudo apt-get install -y --reinstall"
                    ));
                    thread::sleep(Duration::from_millis(120));
                    tui.complete_step(idx, "dry-run", false);
                } else {
                    let has_nopass = Command::new("sudo")
                        .args(["-n", "true"])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status()
                        .map(|s| s.success())
                        .unwrap_or(false);
                    let deb_q = shell_single_quote(&artifact_path);
                    let sh_cmd = format!(
                        "if command -v apt-get >/dev/null 2>&1; then sudo apt-get install -y --reinstall {deb_q} || sudo dpkg -i {deb_q}; \
                         elif command -v dpkg >/dev/null 2>&1; then sudo dpkg -i {deb_q}; \
                         else echo 'apt-get/dpkg not found' >&2; exit 1; fi"
                    );
                    if has_nopass {
                        let mut cmd = Command::new("bash");
                        cmd.args(["-c", &sh_cmd]);
                        run_streamed(&mut tui, cmd, |line, t| t.log(line)).map_err(|e| (idx, e))?;
                        tui.complete_step(idx, "installed", false);
                    } else if !cli.yes && io::stdin().is_terminal() {
                        tui.log("Requesting sudo password to install Debian package...");
                        tui.exit();
                        let st = Command::new("bash").args(["-c", &sh_cmd]).status();
                        tui.enter();
                        match st {
                            Ok(s) if s.success() => tui.complete_step(idx, "installed", false),
                            Ok(s) => return Err((idx, format!("Debian package install exited with {s}"))),
                            Err(e) => return Err((idx, format!("Debian package install failed: {e}"))),
                        }
                    } else {
                        tui.log(&format!(
                            "Non-interactive sudo unavailable; install manually with: sudo apt install --reinstall \"{artifact_path}\""
                        ));
                        tui.complete_step(idx, "needs sudo", true);
                    }
                }
                idx += 1;
            } else if native_macos_finalize {
                tui.start_step(idx, "Ad-hoc signing macOS binaries & updating launcher...");
                if cli.dry_run {
                    tui.log(&format!(
                        "[dry-run] Would sign {artifact_path}, write play-civ3.sh, and update Civilization III.app if present"
                    ));
                    thread::sleep(Duration::from_millis(120));
                    tui.complete_step(idx, "dry-run", false);
                } else {
                    let out_q = shell_single_quote(&artifact_path);
                    let gdir_q = shell_single_quote(&choices.game_dir);
                    let finalize_sh = format!(
                        r#"set -euo pipefail
OUT_DIR={out_q}
GAME_DIR={gdir_q}
for f in "$OUT_DIR/bin/civ3-play-macos" "$OUT_DIR/bin/civ3-app-macos" "$OUT_DIR/native/aarch64-unix/civ3r_native.so" "$OUT_DIR/native/x86_64-unix/civ3r_native.so"; do
  [ -f "$f" ] && /usr/bin/codesign --force -s - "$f"
done
{wrapper}
{app_upgrade}
if [ -n "$GAME_DIR" ]; then
  echo "Launch with: \"$OUT_DIR/play-civ3.sh\" \"$GAME_DIR\""
fi
"#,
                        out_q = out_q,
                        gdir_q = gdir_q,
                        wrapper = MACOS_PLAY_WRAPPER_SNIPPET,
                        app_upgrade = MACOS_APP_UPGRADE_SNIPPET,
                    );
                    let mut cmd = Command::new("bash");
                    cmd.args(["-c", &finalize_sh]);
                    run_streamed(&mut tui, cmd, |line, t| t.log(line)).map_err(|e| (idx, e))?;
                    updated_out_dir = Some(artifact_path.clone());
                    tui.complete_step(idx, "signed & ready", false);
                }
                idx += 1;
            }
        }

        // Final step: Measure disk usage
        tui.start_step(idx, "Measuring build environment disk usage...");
        let usage = if cli.dry_run {
            vec!["4.2G\t/nix".to_string(), "1.8G\t/work".to_string()]
        } else {
            let nix_p = Path::new("/nix");
            let work_p = Path::new("/work");
            let tgt_p = cli.repo_dir.join("target");
            if container_backend {
                measure_disk_usage(&[nix_p, work_p])
            } else {
                measure_disk_usage(&[nix_p, tgt_p.as_path()])
            }
        };
        for u in &usage {
            tui.log(&format!("Disk usage: {u}"));
        }
        tui.complete_step(idx, "ready", false);
        tui.activity = "All steps completed.".to_string();
        tui.render(true);
        thread::sleep(Duration::from_millis(200));

        Ok((artifact_path, artifact_kind, usage, pending_host_deb, updated_out_dir))
    })();

    let (artifact_path, artifact_kind, usage, pending_host_deb, updated_out_dir) = match run_result {
        Ok(v) => {
            tui.exit();
            v
        }
        Err((step_idx, err)) => {
            tui.fail_step(step_idx, &err);
            tui.exit();
            eprintln!("\nCiv3Renderer installer failed at step {}: {err}", step_idx + 1);
            if !cli.dry_run {
                let tail = tail_log_lines(&cli.log_file, 20);
                if !tail.is_empty() {
                    eprintln!("\nRecent log output:");
                    for line in tail {
                        eprintln!("  {line}");
                    }
                }
                eprintln!("\nFull log: {}", cli.display_log_path());
            }
            std::process::exit(1);
        }
    };

    if !cli.dry_run {
        if let Some(out_dir) = updated_out_dir {
            if choices.out_dir != out_dir {
                choices.out_dir = out_dir;
                save_choices(&cli.state_dir, &choices);
            }
        }
    }

    println!();
    println!("Civ3Renderer installer finished.");
    println!("  Target:   {} ({})", choices.target_os, choices.install_location);
    println!("  Artifact: {artifact_path} ({artifact_kind})");
    if !cli.dry_run {
        let new_rev = read_repo_head(&cli.repo_dir, cli.no_sandbox, choices.jobs)
            .or_else(|| fetch_remote_head(&cli.repo_url, &cli.branch, cli.no_sandbox, choices.jobs));
        if let Some(ref nr) = new_rev {
            write_installed_civ3r_rev(&cli.state_dir, nr);
            match prev_civ3r_rev {
                Some(ref pr) if pr != nr => println!(
                    "  Updated:  {} -> {}",
                    &pr[..pr.len().min(7)],
                    &nr[..nr.len().min(7)]
                ),
                Some(ref pr) => println!("  Version:  {} (reinstalled)", &pr[..pr.len().min(7)]),
                None => println!("  Version:  {}", &nr[..nr.len().min(7)]),
            }
        }
        println!("  Log:      {}", cli.display_log_path());
    }

    if container_backend {
        println!();
        println!("Build environment disk usage:");
        if usage.is_empty() {
            println!("  (size unavailable)");
        } else {
            for u in &usage {
                println!("  {u}");
            }
        }
        println!("The build container will now be shut down.");
        if cli.backend == "podman"
            && !cli.podman_was_running
            && matches!(cli.host_os.as_str(), "macos" | "windows")
        {
            println!("Podman's background VM will also be stopped because it was not running when you started.");
        }
        println!("Keeping the cached volumes makes future updates ~100x faster.");
        let mut delete_env = false;
        if !cli.yes && io::stdin().is_terminal() {
            delete_env = prompt_yes_no(
                &format!("Delete the {} build container and cached volumes?", cli.backend),
                false,
            );
        }
        if let Some(ref r) = rpc {
            r.write_post_exit_script(&cli, delete_env, pending_host_deb.as_deref());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_utf8_bom_only_when_present() {
        assert_eq!(
            strip_utf8_bom("\u{feff}C:\\Games\\Civilization III Complete"),
            "C:\\Games\\Civilization III Complete"
        );
        assert_eq!(strip_utf8_bom("plain"), "plain");
        assert_eq!(strip_utf8_bom(""), "");
    }

    #[test]
    fn short_rev_handles_short_and_long_shas() {
        assert_eq!(short_rev(""), "");
        assert_eq!(short_rev("abc"), "abc");
        assert_eq!(short_rev("1234567"), "1234567");
        assert_eq!(short_rev("f17d47c9d67a5aed367d94f61dc03c7fab7de870"), "f17d47c");
    }

    #[test]
    fn quoting_helpers_escape_single_quotes() {
        assert_eq!(shell_single_quote("Sid Meier's Civ"), "'Sid Meier'\\''s Civ'");
        assert_eq!(ps_single_quote("Sid Meier's Civ"), "'Sid Meier''s Civ'");
    }

    #[test]
    fn tui_flake_ref_appends_branch_only_for_forge_refs() {
        assert_eq!(
            tui_flake_ref("github:sirati/Civ3Renderer-installer-tui", "main"),
            "github:sirati/Civ3Renderer-installer-tui/main"
        );
        assert_eq!(
            tui_flake_ref("path:/work/local-tui", "main"),
            "path:/work/local-tui"
        );
        assert_eq!(
            tui_flake_ref("github:sirati/Civ3Renderer-installer-tui/dev", "main"),
            "github:sirati/Civ3Renderer-installer-tui/dev"
        );
    }

    #[test]
    fn parse_macos_probe_extracts_flags() {
        assert_eq!(parse_macos_probe("XCODE=1\nRUST=0\nNIX=1\n"), (true, false, true));
        assert_eq!(parse_macos_probe(""), (false, false, false));
    }

    #[test]
    fn simplify_nix_hashes_hides_store_hashes() {
        assert_eq!(
            simplify_nix_hashes("copying path '/nix/store/0123456789abcdef0123456789abcdef-ratatui-0.29.0'"),
            "copying path 'ratatui-0.29.0'"
        );
    }

    #[test]
    fn windows_post_exit_script_includes_utf8_bom_and_podman_vm_stop() {
        let dir = env::temp_dir().join(format!("civ3r-tui-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let rpc = HostRpc {
            dir: dir.clone(),
            host_os: "windows".to_string(),
        };
        let cli = Cli {
            host_os: "windows".to_string(),
            backend: "podman".to_string(),
            container_name: "civ3r-nix-builder".to_string(),
            work_volume: "civ3r-nix-work".to_string(),
            nix_volume: "civ3r-nix-store".to_string(),
            podman_was_running: false,
            repo_url: DEFAULT_CIV3R_URL.to_string(),
            branch: "master".to_string(),
            tui_flake: DEFAULT_TUI_FLAKE.to_string(),
            tui_branch: "main".to_string(),
            repo_dir: PathBuf::from("/work/Civ3Renderer"),
            state_dir: dir.clone(),
            tui_bin: PathBuf::from("/work/bin/civ3r-installer-tui"),
            host_rpc_dir: Some(dir.clone()),
            log_file: dir.join("log.txt"),
            host_log_file: None,
            saved_build_prog: None,
            has_admin: true,
            no_sandbox: true,
            skip_self_update: true,
            reuse_saved: false,
            update_only: false,
            yes: true,
            no_tui: true,
            dry_run: true,
            opt_location: None,
            opt_target: None,
            opt_format: None,
            opt_jobs: None,
            opt_game_dir: None,
            opt_ssh_target: None,
            opt_ssh_port: None,
            opt_ssh_key: None,
            opt_desktop_shortcut: None,
            opt_start_menu_shortcut: None,
            opt_install_deb: None,
        };
        rpc.write_post_exit_script(&cli, false, None);
        let bytes = fs::read(dir.join("post-exit.ps1")).unwrap();
        assert_eq!(&bytes[..3], &[0xEF, 0xBB, 0xBF]);
        let body = String::from_utf8_lossy(&bytes[3..]);
        assert!(body.contains("stop -t 2 'civ3r-nix-builder'"));
        assert!(body.contains("podman machine stop"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tui_flake_rev_ref_pins_exact_commit_for_forge_refs() {
        assert_eq!(
            tui_flake_rev_ref("github:sirati/Civ3Renderer-installer-tui", "deadbeef1234"),
            "github:sirati/Civ3Renderer-installer-tui/deadbeef1234"
        );
        assert_eq!(
            tui_flake_rev_ref("github:sirati/Civ3Renderer-installer-tui/main", "deadbeef1234"),
            "github:sirati/Civ3Renderer-installer-tui/deadbeef1234"
        );
        assert_eq!(
            tui_flake_rev_ref("path:/work/local-tui", "deadbeef1234"),
            "path:/work/local-tui"
        );
        assert!(is_remote_forge_flake("github:sirati/Civ3Renderer-installer-tui"));
        assert!(!is_remote_forge_flake("path:/work/local-tui"));
    }

    #[test]
    fn prefetched_rev_matches_validates_exact_head() {
        let base = env::temp_dir().join(format!("civ3r-prefetch-test-{}", std::process::id()));
        let state = base.join("state");
        let _ = fs::create_dir_all(&state);
        assert!(!prefetched_rev_matches(&state, Some("abc1234")));
        fs::write(base.join(".prefetched-build-rev"), "abc1234\n").unwrap();
        assert!(prefetched_rev_matches(&state, Some("abc1234")));
        assert!(!prefetched_rev_matches(&state, Some("def5678")));
        assert!(!prefetched_rev_matches(&state, None));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn saved_choices_round_trip_and_backward_compat_out_dir() {
        let dir = env::temp_dir().join(format!("civ3r-cfg-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        fs::write(
            dir.join("last-config.env"),
            "INSTALL_LOCATION=local\nTARGET_OS=macos\nPACKAGE_FORMAT=bundle\nGAME_DIR=/Users/test/Civ3\n",
        )
        .unwrap();
        let legacy = load_saved_choices(&dir).unwrap();
        assert_eq!(legacy.target_os, "macos");
        assert_eq!(legacy.out_dir, "");

        let mut updated = legacy;
        updated.out_dir = "/Users/test/Civ3Renderer/dist/macos".to_string();
        save_choices(&dir, &updated);
        let reloaded = load_saved_choices(&dir).unwrap();
        assert_eq!(reloaded.out_dir, "/Users/test/Civ3Renderer/dist/macos");
        assert!(describe_choices(&reloaded).contains("out_dir=/Users/test/Civ3Renderer/dist/macos"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unix_post_exit_script_stages_reinstall_deb_after_container_stop() {
        let dir = env::temp_dir().join(format!("civ3r-unix-post-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let rpc = HostRpc {
            dir: dir.clone(),
            host_os: "linux".to_string(),
        };
        let cli = Cli {
            host_os: "linux".to_string(),
            backend: "podman".to_string(),
            container_name: "civ3r-nix-builder".to_string(),
            work_volume: "civ3r-nix-work".to_string(),
            nix_volume: "civ3r-nix-store".to_string(),
            podman_was_running: true,
            repo_url: DEFAULT_CIV3R_URL.to_string(),
            branch: "master".to_string(),
            tui_flake: DEFAULT_TUI_FLAKE.to_string(),
            tui_branch: "main".to_string(),
            repo_dir: PathBuf::from("/work/Civ3Renderer"),
            state_dir: dir.clone(),
            tui_bin: PathBuf::from("/work/bin/civ3r-installer-tui"),
            host_rpc_dir: Some(dir.clone()),
            log_file: dir.join("log.txt"),
            host_log_file: None,
            saved_build_prog: None,
            has_admin: true,
            no_sandbox: true,
            skip_self_update: true,
            reuse_saved: false,
            update_only: false,
            yes: false,
            no_tui: true,
            dry_run: true,
            opt_location: None,
            opt_target: None,
            opt_format: None,
            opt_jobs: None,
            opt_game_dir: None,
            opt_ssh_target: None,
            opt_ssh_port: None,
            opt_ssh_key: None,
            opt_desktop_shortcut: None,
            opt_start_menu_shortcut: None,
            opt_install_deb: None,
        };
        rpc.write_post_exit_script(&cli, false, Some("/home/u/.cache/civ3r-packages/civ3renderer_0.1.0_amd64.deb"));
        let body = fs::read_to_string(dir.join("post-exit.sh")).unwrap();
        let stop_pos = body.find("stop -t 2 'civ3r-nix-builder'").unwrap();
        let deb_pos = body.find("apt-get install -y --reinstall '/home/u/.cache/civ3r-packages/civ3renderer_0.1.0_amd64.deb'").unwrap();
        assert!(deb_pos > stop_pos);
        let _ = fs::remove_dir_all(&dir);
    }
}
