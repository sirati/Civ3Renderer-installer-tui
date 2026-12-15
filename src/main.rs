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
        }
    }
}

#[derive(Clone, Debug)]
struct Cli {
    host_os: String,
    backend: String,
    container_name: String,
    repo_url: String,
    branch: String,
    tui_branch: String,
    repo_dir: PathBuf,
    state_dir: PathBuf,
    tui_bin: PathBuf,
    host_rpc_dir: Option<PathBuf>,
    log_file: PathBuf,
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
        let id = RPC_SEQ.fetch_add(1, Ordering::SeqCst);
        let ext = if self.host_os == "windows" { "ps1" } else { "sh" };
        let req_script = self.dir.join(format!("req-{id}.{ext}"));
        let req_ready = self.dir.join(format!("req-{id}.ready"));
        let res_out = self.dir.join(format!("res-{id}.out"));
        let res_rc = self.dir.join(format!("res-{id}.rc"));
        let res_done = self.dir.join(format!("res-{id}.done"));

        fs::write(&req_script, script).map_err(|e| format!("host rpc write failed: {e}"))?;
        fs::write(&req_ready, format!("{id}\n"))
            .map_err(|e| format!("host rpc signal failed: {e}"))?;

        let deadline = Instant::now() + Duration::from_secs(600);
        while !res_done.exists() {
            if Instant::now() > deadline {
                return Err("host rpc timed out waiting for host command".to_string());
            }
            thread::sleep(Duration::from_millis(40));
        }

        let output = fs::read_to_string(&res_out).unwrap_or_default();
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

    fn request_delete_env(&self) {
        let _ = fs::write(self.dir.join("delete-env"), "1\n");
    }

    fn detect_civ3_installations(&self) -> Vec<String> {
        let script = if self.host_os == "windows" {
            r#"
$candidates = @(
    "C:\Program Files (x86)\Steam\steamapps\common\Sid Meier's Civilization III Complete",
    "C:\Program Files\Steam\steamapps\common\Sid Meier's Civilization III Complete",
    "D:\SteamLibrary\steamapps\common\Sid Meier's Civilization III Complete",
    "E:\SteamLibrary\steamapps\common\Sid Meier's Civilization III Complete",
    "C:\GOG Games\Civilization III Complete",
    "C:\Program Files (x86)\GOG Galaxy\Games\Civilization III Complete",
    "C:\Games\Civilization III Complete",
    "D:\Games\Civilization III Complete"
)
try {
    $steamReg = (Get-ItemProperty -Path "HKCU:\Software\Valve\Steam" -ErrorAction SilentlyContinue).SteamPath
    if ($steamReg) {
        $candidates += (Join-Path ($steamReg -replace '/', '\') "steamapps\common\Sid Meier's Civilization III Complete")
    }
} catch {}
$seen = @{}
foreach ($c in $candidates) {
    if ($c -and (-not $seen.ContainsKey($c))) {
        $seen[$c] = $true
        if ((Test-Path -LiteralPath (Join-Path $c "Conquests\Civ3Conquests.exe")) -or
            (Test-Path -LiteralPath (Join-Path $c "Civ3Conquests.exe"))) {
            Write-Output $c
        }
    }
}
"#
        } else if self.host_os == "macos" {
            r#"
for d in \
  "$HOME/Games/Civilization III Complete" \
  "$HOME/Library/Application Support/Steam/steamapps/common/Sid Meier's Civilization III Complete" \
  "/Applications/Civilization III Complete"
do
  if [ -f "$d/Conquests/Civ3Conquests.exe" ] || [ -f "$d/Civ3Conquests.exe" ]; then
    printf '%s\n' "$d"
  fi
done
"#
        } else {
            r#"
for d in \
  "$HOME/.local/share/Steam/steamapps/common/Sid Meier's Civilization III Complete" \
  "$HOME/.steam/steam/steamapps/common/Sid Meier's Civilization III Complete" \
  "$HOME/Games/Civilization III Complete" \
  "$HOME/GOG Games/Civilization III Complete"
do
  if [ -f "$d/Conquests/Civ3Conquests.exe" ] || [ -f "$d/Civ3Conquests.exe" ]; then
    printf '%s\n' "$d"
  fi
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
                 if (Test-Path -LiteralPath (Join-Path $p 'Conquests\\Civ3Conquests.exe')) {{ Write-Output 'OK'; exit 0 }}\n\
                 if (Test-Path -LiteralPath (Join-Path $p 'Civ3Conquests.exe')) {{ Write-Output 'OK'; exit 0 }}\n\
                 exit 1\n"
            )
        } else {
            let escaped = path.replace('\'', "'\\''");
            format!(
                "p='{escaped}'\n\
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
             }} else {{\n\
               $rt = Join-Path $dataRoot 'dist\\windows'\n\
             }}\n\
             New-Item -ItemType Directory -Path $rt -Force | Out-Null\n\
             & $ctr cp \"${{cn}}:${{art}}/.\" $rt\n\
             if ($LASTEXITCODE -ne 0) {{ throw \"$ctr cp failed with $LASTEXITCODE\" }}\n\
             if (-not $buildOnly) {{\n\
               $inst = Join-Path $rt 'install-windows.ps1'\n\
               $params = @{{ GameDir = $conq; RuntimeDir = $rt }}\n\
               if ($noReg) {{ $params['NoRegister'] = $true }}\n\
               & $inst @params\n\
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
    ) -> Result<String, String> {
        let esc = |s: &str| s.replace('\'', "'\\''");
        let script = format!(
            "set -euo pipefail\n\
             CTR='{ctr}'\n\
             CN='{cn}'\n\
             ART='{art}'\n\
             KIND='{kind}'\n\
             OUT=\"${{CIV3R_HOST_OUT_DIR:-$PWD/dist}}\"\n\
             mkdir -p \"$OUT\"\n\
             if [ \"$KIND\" = 'linux-deb' ]; then\n\
               NAME=$(basename \"$ART\")\n\
               \"$CTR\" cp \"${{CN}}:${{ART}}\" \"$OUT/$NAME\"\n\
               echo \"Copied Debian package to: $OUT/$NAME\"\n\
               if [ '{inst_deb}' = '1' ] && [ '{admin}' = '1' ]; then\n\
                 if command -v apt-get >/dev/null 2>&1; then sudo apt-get install -y \"$OUT/$NAME\";\n\
                 elif command -v dpkg >/dev/null 2>&1; then sudo dpkg -i \"$OUT/$NAME\"; fi\n\
               fi\n\
             else\n\
               SUB=$(basename \"$ART\")\n\
               mkdir -p \"$OUT/$SUB\"\n\
               \"$CTR\" cp \"${{CN}}:${{ART}}/.\" \"$OUT/$SUB/\"\n\
               echo \"Copied output bundle to: $OUT/$SUB\"\n\
             fi\n",
            ctr = esc(ctr),
            cn = esc(container_name),
            art = esc(artifact_path),
            kind = esc(artifact_kind),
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
    active: bool,
    start: Instant,
    last_render: Instant,
    spinner_idx: usize,
    title: String,
    steps: Vec<Step>,
    activity: String,
    sub_percent: i32,
    sub_detail: String,
    logs: VecDeque<String>,
    log_path: PathBuf,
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
                .append(true)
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
            active: false,
            start: Instant::now(),
            last_render: Instant::now() - Duration::from_secs(1),
            spinner_idx: 0,
            title,
            steps,
            activity: "Starting...".to_string(),
            sub_percent: -1,
            sub_detail: String::new(),
            logs: VecDeque::with_capacity(200),
            log_path: cli.log_file.clone(),
            log_writer,
            dry_run: cli.dry_run,
        }
    }

    fn enter(&mut self) {
        if !self.use_tui || self.active {
            return;
        }
        let mut out = io::stdout();
        let _ = write!(out, "\x1b[?1049h\x1b[?25l\x1b[2J\x1b[H");
        let _ = out.flush();
        self.active = true;
    }

    fn exit(&mut self) {
        if !self.active {
            return;
        }
        let mut out = io::stdout();
        let _ = write!(out, "\x1b[0m\x1b[?25h\x1b[?1049l");
        let _ = out.flush();
        self.active = false;
    }

    fn log(&mut self, raw: &str) {
        let clean = strip_ansi(raw);
        if let Some(ref mut f) = self.log_writer {
            let _ = writeln!(f, "{clean}");
        }
        if self.logs.len() >= 200 {
            self.logs.pop_front();
        }
        self.logs.push_back(clean.clone());
        if !self.use_tui {
            println!("    {clean}");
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
        if !self.use_tui || !self.active {
            return;
        }
        let now = Instant::now();
        if !force && now.duration_since(self.last_render) < Duration::from_millis(80) {
            return;
        }
        self.last_render = now;
        const SPINNER: [&str; 4] = ["|", "/", "-", "\\"];
        self.spinner_idx = (self.spinner_idx + 1) % SPINNER.len();

        let (cols, rows) = term_size();
        let w = cols.max(64);
        let h = rows.max(20);
        let inner = w - 4;
        let top = format!("+{}+", "=".repeat(w - 2));
        let sep = format!("+{}+", "-".repeat(w - 2));

        let elapsed = format!("Elapsed: {}", fmt_dur(self.start.elapsed()));
        let mut buf = String::with_capacity(w * h);
        buf.push_str("\x1b[H");
        buf.push_str(&format!("\x1b[36m{top}\x1b[0m\r\n"));

        let title_max = inner.saturating_sub(elapsed.len() + 1).max(10);
        let title_fit = fit_pad(&self.title, title_max);
        let gap = inner.saturating_sub(title_fit.chars().count() + elapsed.len());
        buf.push_str(&format!(
            "\x1b[1;37m| {title_fit}{}{elapsed} |\x1b[0m\r\n",
            " ".repeat(gap)
        ));
        buf.push_str(&format!("\x1b[36m{top}\x1b[0m\r\n"));

        let pct = self.overall_percent();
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
        let bar_w = inner.saturating_sub(30).clamp(16, 40);
        let overall = format!(
            "Overall: {} {:3}%   Step {}/{}",
            fmt_bar(pct, bar_w),
            pct,
            active_step,
            self.steps.len()
        );
        buf.push_str(&format!(
            "\x1b[33m| {} |\x1b[0m\r\n",
            fit_pad(&overall, inner)
        ));
        buf.push_str(&format!("\x1b[36m{sep}\x1b[0m\r\n"));

        for (i, s) in self.steps.iter().enumerate() {
            let (badge, color, tstr) = match s.state {
                StepState::Pending => ("[  ]".to_string(), "90", String::new()),
                StepState::Done => (
                    "[OK]".to_string(),
                    "32",
                    s.elapsed.map(fmt_dur).unwrap_or_default(),
                ),
                StepState::Skipped => ("[--]".to_string(), "33", "skipped".to_string()),
                StepState::Running => (
                    format!("[{}>]", SPINNER[self.spinner_idx]),
                    "36",
                    s.started.map(|st| fmt_dur(st.elapsed())).unwrap_or_default(),
                ),
                StepState::Failed => (
                    "[!!]".to_string(),
                    "31",
                    s.elapsed.map(fmt_dur).unwrap_or_default(),
                ),
            };
            let mut label = format!("{badge} {}. {}", i + 1, s.name);
            if !s.note.is_empty() {
                label.push_str(&format!(" ({})", s.note));
            }
            let max_lbl = inner.saturating_sub(tstr.len() + 1).max(10);
            let lbl_fit = fit_pad(&label, max_lbl);
            let gap = inner.saturating_sub(lbl_fit.chars().count() + tstr.len());
            buf.push_str(&format!(
                "\x1b[{color}m| {lbl_fit}{}{tstr} |\x1b[0m\r\n",
                " ".repeat(gap)
            ));
        }

        buf.push_str(&format!("\x1b[36m{sep}\x1b[0m\r\n"));
        buf.push_str(&format!(
            "\x1b[37m| {} |\x1b[0m\r\n",
            fit_pad(&format!("Activity: {}", self.activity), inner)
        ));
        if self.sub_percent >= 0 {
            let sbar = fmt_bar(self.sub_percent, 28);
            let line = format!(
                "Progress: {sbar} {:3}%  {}",
                self.sub_percent, self.sub_detail
            );
            buf.push_str(&format!("\x1b[32m| {} |\x1b[0m\r\n", fit_pad(&line, inner)));
        } else {
            let line = if self.sub_detail.is_empty() {
                "Working..."
            } else {
                &self.sub_detail
            };
            buf.push_str(&format!("\x1b[90m| {} |\x1b[0m\r\n", fit_pad(line, inner)));
        }
        buf.push_str(&format!("\x1b[36m{sep}\x1b[0m\r\n"));

        let lhead = if self.dry_run {
            "Live output (dry run)".to_string()
        } else {
            format!("Live output (log: {})", self.log_path.display())
        };
        buf.push_str(&format!(
            "\x1b[36m| {} |\x1b[0m\r\n",
            fit_pad(&lhead, inner)
        ));

        let header_rows = 10 + self.steps.len();
        let log_rows = h.saturating_sub(header_rows + 1).max(2);
        let start = self.logs.len().saturating_sub(log_rows);
        for r in 0..log_rows {
            if let Some(line) = self.logs.get(start + r) {
                let txt = format!("> {line}");
                buf.push_str(&format!("\x1b[37m| {} |\x1b[0m\r\n", fit_pad(&txt, inner)));
            } else {
                buf.push_str(&format!("| {} |\r\n", " ".repeat(inner)));
            }
        }
        buf.push_str(&format!("\x1b[36m{top}\x1b[0m"));

        let mut out = io::stdout();
        let _ = out.write_all(buf.as_bytes());
        let _ = out.flush();
    }
}

impl Drop for Tui {
    fn drop(&mut self) {
        self.exit();
    }
}

fn term_size() -> (usize, usize) {
    if let (Ok(c), Ok(r)) = (env::var("COLUMNS"), env::var("LINES")) {
        if let (Ok(cw), Ok(rh)) = (c.parse::<usize>(), r.parse::<usize>()) {
            if cw >= 40 && rh >= 12 {
                return (cw, rh);
            }
        }
    }
    if let Ok(out) = Command::new("stty").arg("size").stderr(Stdio::null()).output() {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout);
            let mut it = s.split_whitespace();
            if let (Some(r), Some(c)) = (it.next(), it.next()) {
                if let (Ok(rh), Ok(cw)) = (r.parse::<usize>(), c.parse::<usize>()) {
                    if cw >= 40 && rh >= 12 {
                        return (cw, rh);
                    }
                }
            }
        }
    }
    (96, 28)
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

fn fmt_bar(pct: i32, width: usize) -> String {
    let p = pct.clamp(0, 100) as usize;
    let filled = ((p * width) + 50) / 100;
    let filled = filled.min(width);
    format!("[{}{}]", "#".repeat(filled), "-".repeat(width - filled))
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

fn fit_pad(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars {
        let mut res = s.to_string();
        res.push_str(&" ".repeat(max_chars - chars.len()));
        res
    } else if max_chars > 3 {
        let mut res: String = chars[..max_chars - 3].iter().collect();
        res.push_str("...");
        res
    } else {
        chars[..max_chars].iter().collect()
    }
}

fn read_line_prompt(prompt: &str) -> String {
    print!("{prompt}");
    let _ = io::stdout().flush();
    let mut line = String::new();
    let _ = io::stdin().read_line(&mut line);
    line.trim().to_string()
}

fn prompt_yes_no(question: &str, default_yes: bool) -> bool {
    let hint = if default_yes { "[Y/n]" } else { "[y/N]" };
    let ans = read_line_prompt(&format!("{question} {hint} ")).to_ascii_lowercase();
    if ans.is_empty() {
        default_yes
    } else {
        ans == "y" || ans == "yes"
    }
}

fn prompt_choice(title: &str, options: &[(&str, &str)], default_idx: usize) -> usize {
    println!();
    println!("{title}");
    for (i, (label, desc)) in options.iter().enumerate() {
        println!("  [{}] {:<18} {}", i + 1, label, desc);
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
         INSTALL_DEB={}\n",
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
    parts.join(", ")
}

fn run_streamed<F>(tui: &mut Tui, mut cmd: Command, mut on_line: F) -> Result<(), String>
where
    F: FnMut(&str, &mut Tui),
{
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
        tui.render(false);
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
        let note = if cur_rev.len() >= 7 {
            format!("current {}", &cur_rev[..7])
        } else {
            "up to date".to_string()
        };
        tui.complete_step(step_idx, &note, true);
        return Ok(false);
    }

    tui.log(&format!(
        "Newer installer TUI available ({} -> {}); compiling update...",
        if cur_rev.is_empty() { "unknown" } else { &cur_rev[..cur_rev.len().min(7)] },
        &remote_rev[..remote_rev.len().min(7)]
    ));
    tui.activity = "Compiling updated installer TUI...".to_string();
    tui.render(true);

    let flake_ref = format!("{DEFAULT_TUI_FLAKE}/{}", cli.tui_branch);
    let mut cmd = nix_cmd(cli.no_sandbox, choices.jobs);
    cmd.args(["build", "--no-link", "--print-out-paths", &flake_ref]);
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

    tui.complete_step(step_idx, &format!("updated to {}", &remote_rev[..7]), false);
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

fn resolve_interactive_choices(cli: &Cli, rpc: Option<&HostRpc>) -> (SavedChoices, Option<String>) {
    let saved = load_saved_choices(&cli.state_dir);
    let interactive = !cli.yes && !cli.reuse_saved && io::stdin().is_terminal();
    let installed_rev = read_installed_civ3r_rev(&cli.state_dir);

    if cli.reuse_saved {
        if let Some(mut s) = saved {
            apply_cli_overrides(cli, &mut s);
            return (s, installed_rev);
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
                    println!("Civ3Renderer is already up to date ({}).", &inst[..7]);
                    std::process::exit(0);
                }
            }
            return (s, installed_rev);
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
                return (s, installed_rev);
            }
        }
    } else if cli.yes {
        if let Some(mut s) = saved {
            apply_cli_overrides(cli, &mut s);
            return (s, installed_rev);
        }
    }

    let mut c = SavedChoices::default();
    c.target_os = match cli.host_os.as_str() {
        "windows" => "windows".to_string(),
        "macos" if cli.backend == "native" => "macos".to_string(),
        "macos" => "windows".to_string(),
        _ => "linux".to_string(),
    };
    apply_cli_overrides(cli, &mut c);

    if !interactive {
        return (c, installed_rev);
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
                    ("macOS", "Build natively on the remote Mac over SSH"),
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
            println!();
            println!("Note: A Linux container on macOS builds the Windows bundle (native macOS Metal builds require native macOS Nix).");
            c.target_os = "windows".to_string();
        } else {
            c.target_os = cli.host_os.clone();
        }
    }

    // 3. Remote SSH or local game folder discovery via Host RPC!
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
            c.game_dir = read_line_prompt(&format!(
                "Remote Civilization III (with C3X) directory (e.g. {example}): "
            ));
        }
    } else if cli.opt_game_dir.is_none() {
        // Dynamically scan the host for Civilization III via Host RPC, and also allow
        // fetching the Civilization III game files from another machine over SSH!
        let detected = rpc.map(|r| r.detect_civ3_installations()).unwrap_or_default();
        let src_idx = prompt_choice(
            "Where are your Civilization III: Complete (with C3X) game files?",
            &[
                (
                    "Local folder",
                    if detected.is_empty() {
                        "Use an existing folder on this machine"
                    } else {
                        "Use a detected or custom folder on this machine"
                    },
                ),
                (
                    "Copy over SSH",
                    "Fetch Civilization III files from another machine over SSH",
                ),
                ("Build only", "Compile bundle without touching any game folder"),
            ],
            0,
        );

        if src_idx == 2 {
            c.game_dir.clear();
        } else if src_idx == 1 {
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
        } else {
            if !detected.is_empty() {
                println!();
                println!("Detected Civilization III installations on host:");
                for (i, d) in detected.iter().enumerate() {
                    println!("  [{}] {d}", i + 1);
                }
            }
            loop {
                let prompt = if detected.is_empty() {
                    "Enter path to Civilization III Complete on host (or 'build-only'): ".to_string()
                } else {
                    format!(
                        "Select [1-{}], enter a full folder path, or 'build-only': ",
                        detected.len()
                    )
                };
                let ans = read_line_prompt(&prompt);
                if ans.eq_ignore_ascii_case("build-only") {
                    c.game_dir.clear();
                    break;
                }
                let cand = if let Ok(n) = ans.parse::<usize>() {
                    if n >= 1 && n <= detected.len() {
                        detected[n - 1].clone()
                    } else {
                        ans
                    }
                } else {
                    ans
                };
                if cand.is_empty() {
                    continue;
                }
                if let Some(r) = rpc {
                    match r.validate_civ3_dir(&cand) {
                        Ok(true) => {
                            c.game_dir = cand;
                            break;
                        }
                        Ok(false) => {
                            println!("Civ3Conquests.exe was not found in '{cand}'. Try again.");
                        }
                        Err(e) => {
                            println!("Could not validate path on host ({e}); accepting as entered.");
                            c.game_dir = cand;
                            break;
                        }
                    }
                } else {
                    c.game_dir = cand;
                    break;
                }
            }
        }
    }

    // 4. Linux package format (check host dpkg via Host RPC when local)
    if c.target_os == "linux" && cli.opt_format.is_none() {
        let host_has_dpkg = c.install_location == "remote"
            || rpc.map(|r| r.detect_host_has_dpkg()).unwrap_or(true);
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

    (c, installed_rev)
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
        repo_url: DEFAULT_CIV3R_URL.to_string(),
        branch: "master".to_string(),
        tui_branch: "main".to_string(),
        repo_dir: PathBuf::from("/work/Civ3Renderer"),
        state_dir: PathBuf::from("/work/state"),
        tui_bin: PathBuf::from("/work/bin/civ3r-installer-tui"),
        host_rpc_dir: Some(PathBuf::from("/host-rpc")),
        log_file: PathBuf::from("/work/civ3r-installer.log"),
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
    let (choices, prev_civ3r_rev) = resolve_interactive_choices(&cli, rpc.as_ref());
    if !cli.dry_run {
        save_choices(&cli.state_dir, &choices);
    }

    let is_remote = choices.install_location == "remote";
    let fetch_game_via_ssh = !is_remote && !choices.source_ssh_target.is_empty() && !choices.source_ssh_dir.is_empty();
    let remote_macos = is_remote && choices.target_os == "macos";
    let want_deb = choices.target_os == "linux" && choices.package_format == "deb";
    let local_container_handoff = !is_remote && rpc.is_some() && matches!(cli.backend.as_str(), "podman" | "docker");

    let mut step_names = vec![
        "Check for newer installer TUI".to_string(),
        "Verify Nix & enable flakes".to_string(),
    ];
    if fetch_game_via_ssh {
        step_names.push(format!("Fetch Civilization III files from {}", choices.source_ssh_target));
    }
    if remote_macos {
        step_names.push(format!("Build macOS bundle remotely on {}", choices.ssh_target));
    } else {
        step_names.push("Clone / update Civ3Renderer".to_string());
        step_names.push(format!("Compile Civ3Renderer ({})", choices.target_os));
        if want_deb {
            step_names.push("Package Linux .deb installer".to_string());
        }
        if is_remote {
            step_names.push(format!("Deploy over SSH to {}", choices.ssh_target));
        } else if local_container_handoff {
            step_names.push(format!("Install onto {} host via host bridge", cli.host_os));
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

    let run_result: Result<(String, String, Vec<String>), (usize, String)> = (|| {
        let mut idx = 0;

        // Step 0: Self-update check
        tui.start_step(idx, "Checking for newer Civ3Renderer-installer-tui...");
        let _ = maybe_self_update(&cli, &mut tui, idx, &choices).map_err(|e| (idx, e))?;
        idx += 1;

        // Step 1: Verify Nix & flakes
        tui.start_step(idx, "Checking Nix and flake configuration...");
        if cli.dry_run {
            tui.log("[dry-run] Would verify nix --version and flakes.");
            if let Some(ref r) = rpc {
                if let Ok((0, out)) = r.exec("echo HOST_RPC_ALIVE") {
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
            let already_there = rpc
                .as_ref()
                .and_then(|r| r.validate_civ3_dir(&choices.game_dir).ok())
                .unwrap_or(false);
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
                let stage_dir = PathBuf::from("/work/civ3-game-files");
                let _ = fs::remove_dir_all(&stage_dir);
                fs::create_dir_all(&stage_dir).map_err(|e| (idx, format!("mkdir failed: {e}")))?;

                let mut scp = ssh_tool_cmd("scp", cli.no_sandbox, choices.jobs);
                scp.args(["-r", "-P", &choices.source_ssh_port]);
                if !choices.ssh_key.is_empty() {
                    scp.args(["-i", &choices.ssh_key]);
                }
                scp.arg(format!("{}:{}/.", choices.source_ssh_target, choices.source_ssh_dir))
                    .arg(&stage_dir);
                run_streamed(&mut tui, scp, |line, t| t.log(line)).map_err(|e| (idx, e))?;

                if let Some(ref r) = rpc {
                    let copy_res = if cli.host_os == "windows" {
                        let esc_dst = choices.game_dir.replace('\'', "''");
                        let esc_ctr = cli.backend.replace('\'', "''");
                        let esc_cn = cli.container_name.replace('\'', "''");
                        r.exec(&format!(
                            "$ErrorActionPreference='Stop'\n\
                             New-Item -ItemType Directory -Path '{esc_dst}' -Force | Out-Null\n\
                             & '{esc_ctr}' cp '{esc_cn}:/work/civ3-game-files/.' '{esc_dst}'\n\
                             if ($LASTEXITCODE -ne 0) {{ throw 'cp failed' }}\n"
                        ))
                    } else {
                        let esc_dst = choices.game_dir.replace('\'', "'\\''");
                        let esc_ctr = cli.backend.replace('\'', "'\\''");
                        let esc_cn = cli.container_name.replace('\'', "'\\''");
                        r.exec(&format!(
                            "set -euo pipefail\n\
                             DST='{esc_dst}'\n\
                             case \"$DST\" in '~') DST=\"$HOME\" ;; '~/'*) DST=\"$HOME/${{DST#~/}}\" ;; esac\n\
                             mkdir -p \"$DST\"\n\
                             '{esc_ctr}' cp '{esc_cn}:/work/civ3-game-files/.' \"$DST/\"\n"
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
                }
                let _ = fs::remove_dir_all(&stage_dir);
                tui.complete_step(idx, "copied via SSH", false);
            }
            idx += 1;
        }

        let mut artifact_path = String::new();
        let mut artifact_kind = String::new();

        if remote_macos {
            tui.start_step(
                idx,
                &format!("Building Civ3Renderer natively on remote macOS host {}...", choices.ssh_target),
            );
            if cli.dry_run {
                tui.log(&format!(
                    "[dry-run] Would SSH to {}:{} and run nix run .#build-macos",
                    choices.ssh_target, choices.ssh_port
                ));
                thread::sleep(Duration::from_millis(120));
                tui.complete_step(idx, "dry-run", false);
            } else {
                let mut cmd = ssh_tool_cmd("ssh", cli.no_sandbox, choices.jobs);
                cmd.args(["-p", &choices.ssh_port]);
                if !choices.ssh_key.is_empty() {
                    cmd.args(["-i", &choices.ssh_key]);
                }
                let remote_script = format!(
                    "set -e; [ -r /nix/var/nix/profiles/default/etc/profile.d/nix-daemon.sh ] && . /nix/var/nix/profiles/default/etc/profile.d/nix-daemon.sh; \
                     if [ -d ~/Civ3Renderer/.git ]; then git -C ~/Civ3Renderer fetch origin {br} && git -C ~/Civ3Renderer checkout {br} && git -C ~/Civ3Renderer merge --ff-only origin/{br}; \
                     else git clone --branch {br} {url} ~/Civ3Renderer; fi; \
                     cd ~/Civ3Renderer && nix --extra-experimental-features 'nix-command flakes' run .#build-macos",
                    br = cli.branch,
                    url = cli.repo_url
                );
                cmd.arg(&choices.ssh_target).arg(remote_script);
                run_streamed(&mut tui, cmd, |line, t| t.log(line)).map_err(|e| (idx, e))?;
                tui.complete_step(idx, "built on remote Mac", false);
            }
            artifact_path = format!("{}:~/Civ3Renderer/dist/macos", choices.ssh_target);
            artifact_kind = "remote-macos".to_string();
            idx += 1;
        } else {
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
                let st_out = tool_or_nix_cmd(
                    "git",
                    "nixpkgs#git",
                    cli.no_sandbox,
                    choices.jobs,
                    &["-C", &repo_str, "status", "--porcelain"],
                )
                .output()
                .map_err(|e| (idx, format!("git status failed: {e}")))?;
                if st_out.stdout.is_empty() {
                    let target_ref = format!("origin/{}", cli.branch);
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

            // Compile target
            let build_app = format!(".#build-{}", choices.target_os);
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
                let mut cmd = if let Some(ref prog) = cli.saved_build_prog {
                    if prog.exists() {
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
                    }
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
                    let mut cmd = nix_cmd(cli.no_sandbox, choices.jobs);
                    cmd.args(["run", ".#deploy-windows", "--", "--port", &choices.ssh_port]);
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
                        scp.args(["-P", &choices.ssh_port]);
                        if !choices.ssh_key.is_empty() { scp.args(["-i", &choices.ssh_key]); }
                        scp.arg(&artifact_path)
                            .arg(format!("{}:/tmp/civ3renderer_0.1.0_amd64.deb", choices.ssh_target));
                        run_streamed(&mut tui, scp, |line, t| t.log(line)).map_err(|e| (idx, e))?;

                        if choices.install_deb {
                            let mut ssh = ssh_tool_cmd("ssh", cli.no_sandbox, choices.jobs);
                            ssh.args(["-t", "-p", &choices.ssh_port]);
                            if !choices.ssh_key.is_empty() { ssh.args(["-i", &choices.ssh_key]); }
                            ssh.arg(&choices.ssh_target)
                                .arg("sudo apt-get install -y /tmp/civ3renderer_0.1.0_amd64.deb || sudo dpkg -i /tmp/civ3renderer_0.1.0_amd64.deb");
                            run_streamed(&mut tui, ssh, |line, t| t.log(line)).map_err(|e| (idx, e))?;
                        }
                    } else {
                        let mut ssh_mk = ssh_tool_cmd("ssh", cli.no_sandbox, choices.jobs);
                        ssh_mk.args(["-p", &choices.ssh_port]);
                        if !choices.ssh_key.is_empty() { ssh_mk.args(["-i", &choices.ssh_key]); }
                        ssh_mk.arg(&choices.ssh_target).arg("mkdir -p ~/civ3renderer-dist");
                        run_streamed(&mut tui, ssh_mk, |line, t| t.log(line)).map_err(|e| (idx, e))?;

                        let mut scp = ssh_tool_cmd("scp", cli.no_sandbox, choices.jobs);
                        scp.args(["-r", "-P", &choices.ssh_port]);
                        if !choices.ssh_key.is_empty() { scp.args(["-i", &choices.ssh_key]); }
                        scp.arg(&artifact_path)
                            .arg(format!("{}:~/civ3renderer-dist/", choices.ssh_target));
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
                        )
                        .map_err(|e| (idx, e))?
                    };
                    for line in out.lines() {
                        tui.log(line);
                    }
                    tui.complete_step(idx, "installed on host", false);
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
            if matches!(cli.backend.as_str(), "docker" | "podman") {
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

        Ok((artifact_path, artifact_kind, usage))
    })();

    let (artifact_path, artifact_kind, usage) = match run_result {
        Ok(v) => {
            tui.exit();
            v
        }
        Err((step_idx, err)) => {
            tui.fail_step(step_idx, &err);
            tui.exit();
            eprintln!("\nCiv3Renderer installer failed at step {}: {err}", step_idx + 1);
            if !cli.dry_run {
                eprintln!("Full log: {}", cli.log_file.display());
            }
            std::process::exit(1);
        }
    };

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
        println!("  Log:      {}", cli.log_file.display());
    }

    if matches!(cli.backend.as_str(), "docker" | "podman") {
        println!();
        println!("Build environment disk usage:");
        if usage.is_empty() {
            println!("  (size unavailable)");
        } else {
            for u in &usage {
                println!("  {u}");
            }
        }
        println!("Keeping this container/volumes makes future updates ~100x faster.");
        if !cli.yes && io::stdin().is_terminal() {
            let keep = prompt_yes_no(
                &format!("Keep the {} build environment for fast updates?", cli.backend),
                true,
            );
            if !keep {
                if let Some(ref r) = rpc {
                    r.request_delete_env();
                }
            }
        }
    }
}
