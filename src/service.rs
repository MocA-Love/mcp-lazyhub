//! The installed copy of lazyhub and the service that starts it at login.
//!
//! `setup` copies the running binary to `<state>/bin/` and registers that copy, so the
//! registration keeps working when npm or Node.js versions move the package around.
//! `update` replaces the copy and restarts the hub; bridges reconnect on their own.

use crate::{hub_is_running, open_endpoint, paths, read_endpoints, sys};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn bin_path() -> PathBuf {
    paths().state.join("bin").join(if sys::WINDOWS { "lazyhub.exe" } else { "lazyhub" })
}

/// Service name; tests set LAZYHUB_SERVICE to stay away from the real one.
fn label() -> String {
    std::env::var("LAZYHUB_SERVICE").unwrap_or_else(|_| {
        if cfg!(target_os = "macos") { "local.mcp-lazyhub".into() } else { "mcp-lazyhub".into() }
    })
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// Copy the running binary to bin_path() without touching a copy that may be running.
pub fn install_binary() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find this program: {e}"))?;
    let dest = bin_path();
    if same_file(&exe, &dest) {
        return Ok(dest);
    }
    let dir = dest.parent().unwrap();
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let tmp = dir.join(format!(".lazyhub-new-{}", std::process::id()));
    fs::copy(&exe, &tmp).map_err(|e| format!("cannot copy {} to {}: {e}", exe.display(), tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755));
    }
    let mut moved_aside = None;
    if sys::WINDOWS && dest.exists() {
        // a running .exe cannot be replaced, but it can be renamed out of the way
        let old = dir.join("lazyhub.old.exe");
        let _ = fs::remove_file(&old);
        let old = if old.exists() { dir.join(format!("lazyhub.old-{}.exe", std::process::id())) } else { old };
        fs::rename(&dest, &old).map_err(|e| format!("cannot move {} aside: {e}", dest.display()))?;
        moved_aside = Some(old);
    }
    fs::rename(&tmp, &dest).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        if let Some(old) = &moved_aside {
            let _ = fs::rename(old, &dest);
        }
        format!("cannot install {}: {e}", dest.display())
    })?;
    Ok(dest)
}

fn run(program: &str, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    sys::detach(&mut cmd);
    let out = crate::output_within(&mut cmd, Duration::from_secs(60)).map_err(|e| format!("{program} {}: {e}", args.join(" ")))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        Err(format!("{program} {}: {}", args.join(" "), err.trim()))
    }
}

/// Environment the hub needs: PATH (servers are often started with npx or uvx), plus the
/// lazyhub overrides so a test setup stays isolated.
fn service_env() -> Vec<(String, String)> {
    let mut env = Vec::new();
    for key in ["PATH", "LAZYHUB_CONFIG", "LAZYHUB_STATE_DIR"] {
        if let Ok(v) = std::env::var(key) {
            env.push((key.to_string(), v));
        }
    }
    env
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn home() -> PathBuf {
    std::env::var_os(if sys::WINDOWS { "USERPROFILE" } else { "HOME" }).map(PathBuf::from).unwrap_or_default()
}

fn plist_path() -> PathBuf {
    home().join("Library/LaunchAgents").join(format!("{}.plist", label()))
}

/// The unit file lives with lazyhub's state and is linked into systemd with `systemctl --user
/// link`, so it works whatever HOME or XDG_CONFIG_HOME this shell has.
fn unit_path() -> PathBuf {
    paths().state.join(format!("{}.service", label()))
}

fn unit_name() -> String {
    format!("{}.service", label())
}

#[cfg(unix)]
fn launchd_target() -> String {
    format!("gui/{}/{}", sys::uid(), label())
}
#[cfg(not(unix))]
fn launchd_target() -> String {
    String::new()
}

fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn powershell(script: &str) -> Result<String, String> {
    run("powershell.exe", &["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", script])
}

pub fn is_registered() -> bool {
    if cfg!(target_os = "macos") {
        run("launchctl", &["print", &launchd_target()]).is_ok()
    } else if sys::WINDOWS {
        powershell(&format!("if (Get-ScheduledTask -TaskName {} -ErrorAction SilentlyContinue) {{ 'yes' }}", ps_quote(&label())))
            .is_ok_and(|o| o.trim() == "yes")
    } else {
        run("systemctl", &["--user", "is-enabled", &unit_name()]).is_ok()
    }
}

/// Register `bin serve` to start at login, and start it now.
pub fn register(bin: &Path) -> Result<(), String> {
    let bin_s = bin.display().to_string();
    if cfg!(target_os = "macos") {
        let env: String = service_env()
            .iter()
            .map(|(k, v)| format!("    <key>{}</key><string>{}</string>\n", xml(k), xml(v)))
            .collect();
        let log = paths().logs.join("hub-stderr.log");
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{label}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{bin}</string>
    <string>serve</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
{env}  </dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ThrottleInterval</key><integer>10</integer>
  <key>StandardErrorPath</key><string>{log}</string>
</dict>
</plist>
"#,
            label = xml(&label()),
            bin = xml(&bin_s),
            log = xml(&log.display().to_string()),
        );
        let path = plist_path();
        fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
        let _ = fs::create_dir_all(&paths().logs);
        let _ = run("launchctl", &["bootout", &launchd_target()]);
        fs::write(&path, plist).map_err(|e| format!("{}: {e}", path.display()))?;
        bootstrap(&path)?;
    } else if sys::WINDOWS {
        let script = format!(
            "$a = New-ScheduledTaskAction -Execute 'conhost.exe' -Argument {arg}; \
             $t = New-ScheduledTaskTrigger -AtLogOn -User $env:USERNAME; \
             $s = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) -RestartCount 999 \
                  -RestartInterval (New-TimeSpan -Minutes 1) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries; \
             Register-ScheduledTask -TaskName {name} -Action $a -Trigger $t -Settings $s -Force | Out-Null; \
             Start-ScheduledTask -TaskName {name}",
            arg = ps_quote(&format!("--headless \"{bin_s}\" serve")),
            name = ps_quote(&label()),
        );
        powershell(&script)?;
    } else {
        let env: String = service_env()
            .iter()
            .map(|(k, v)| format!("Environment=\"{}={}\"\n", k, v.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%")))
            .collect();
        let unit = format!(
            "[Unit]\nDescription=mcp-lazyhub\n\n[Service]\nExecStart=\"{}\" serve\n{env}Restart=always\nRestartSec=10\n\n[Install]\nWantedBy=default.target\n",
            bin_s.replace('"', "\\\"").replace('%', "%%").replace('$', "$$")
        );
        let path = unit_path();
        fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
        fs::write(&path, unit).map_err(|e| format!("{}: {e}", path.display()))?;
        let _ = run("systemctl", &["--user", "disable", "--now", &unit_name()]);
        run("systemctl", &["--user", "link", &path.display().to_string()])?;
        run("systemctl", &["--user", "daemon-reload"])?;
        run("systemctl", &["--user", "enable", "--now", &unit_name()])?;
    }
    wait_until(true)
}

/// `launchctl bootstrap`, retried: right after a bootout launchd sometimes refuses for a moment.
fn bootstrap(plist: &Path) -> Result<(), String> {
    let domain = format!("gui/{}", uid_string());
    // a job that was just booted out can linger for a moment; wait until it is gone, or the
    // check below would mistake it for the new one
    for _ in 0..25 {
        if run("launchctl", &["print", &launchd_target()]).is_err() {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    let mut last = String::new();
    for attempt in 0..6 {
        if attempt > 0 {
            thread::sleep(Duration::from_millis(500 * attempt));
        }
        match run("launchctl", &["bootstrap", &domain, &plist.display().to_string()]) {
            Ok(_) => return Ok(()),
            Err(e) => last = e,
        }
        if run("launchctl", &["print", &launchd_target()]).is_ok() {
            return Ok(()); // it got loaded after all
        }
    }
    Err(last)
}

fn uid_string() -> String {
    #[cfg(unix)]
    return sys::uid().to_string();
    #[cfg(not(unix))]
    String::new()
}

/// Ask the running hub to shut down through its control endpoint.
pub fn stop_hub() -> bool {
    let Some(eps) = read_endpoints() else { return false };
    let control = eps.obj("control");
    let Ok(mut conn) = open_endpoint(&control, eps.str("token").as_deref()) else { return false };
    let _ = conn.write_all(b"stop\n");
    let mut reply = String::new();
    let _ = conn.read_to_string(&mut reply);
    reply.contains("stopping")
}

fn wait_until(running: bool) -> Result<(), String> {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(20) {
        if hub_is_running() == running {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(200));
    }
    Err(if running {
        format!("the hub did not start; see {}", paths().logs.join("hub-stderr.log").display())
    } else {
        "the hub did not stop".into()
    })
}

/// Restart the registered hub so that it runs the installed binary.
pub fn restart() -> Result<(), String> {
    if cfg!(target_os = "macos") {
        if run("launchctl", &["kickstart", "-k", &launchd_target()]).is_err() {
            // not loaded (a bootstrap that failed earlier): load the plist again
            bootstrap(&plist_path())?;
        }
    } else if sys::WINDOWS {
        if stop_hub() {
            wait_until(false)?;
        }
        // Task Scheduler ignores a start while the previous run (conhost) is still finishing
        powershell(&format!(
            "$n = {n}; for ($i = 0; $i -lt 50 -and (Get-ScheduledTask -TaskName $n).State -eq 'Running'; $i++) {{ Start-Sleep -Milliseconds 200 }}; \
             Start-ScheduledTask -TaskName $n",
            n = ps_quote(&label())
        ))?;
    } else {
        run("systemctl", &["--user", "restart", &unit_name()])?;
    }
    thread::sleep(Duration::from_millis(300));
    wait_until(true)
}

/// Stop the hub and remove the login registration. The installed binary stays.
pub fn unregister() -> Result<(), String> {
    if cfg!(target_os = "macos") {
        let _ = run("launchctl", &["bootout", &launchd_target()]);
        let _ = fs::remove_file(plist_path());
    } else if sys::WINDOWS {
        if stop_hub() {
            let _ = wait_until(false);
        }
        powershell(&format!(
            "if (Get-ScheduledTask -TaskName {n} -ErrorAction SilentlyContinue) {{ \
             Stop-ScheduledTask -TaskName {n}; Unregister-ScheduledTask -TaskName {n} -Confirm:$false }}",
            n = ps_quote(&label())
        ))?;
    } else {
        let _ = run("systemctl", &["--user", "disable", "--now", &unit_name()]);
        let _ = fs::remove_file(unit_path());
        let _ = run("systemctl", &["--user", "daemon-reload"]);
    }
    if hub_is_running() && stop_hub() {
        let _ = wait_until(false);
    }
    Ok(())
}

/// `lazyhub update`: install the running binary and restart the hub with it.
pub fn update() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let dest = bin_path();
    if same_file(&exe, &dest) {
        return Err(format!(
            "this is the installed copy ({}). Run the newer lazyhub you installed, e.g. `npm install -g mcp-lazyhub` then `lazyhub update`",
            dest.display()
        ));
    }
    let half_set_up = cfg!(target_os = "macos") && plist_path().exists(); // restart() reloads it
    if !is_registered() && !half_set_up {
        return Err("lazyhub is not set up yet; run `lazyhub init` first".into());
    }
    install_binary()?;
    restart()?;
    Ok(format!("updated {} to {VERSION} and restarted the hub", dest.display()))
}
