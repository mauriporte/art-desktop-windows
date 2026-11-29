// Windows-only channels, through the Electron app's own PowerShell helpers in electron/ (same scripts, same JSON):
// windows.ps1 (one long-lived helper, a JSON line per command), radios.ps1, taskbar.ps1, traffic.ps1, and power.
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{mpsc, Mutex};
use std::time::Duration;

const NO_WINDOW: u32 = 0x0800_0000;
// shortcut: the scripts are found next to the source tree (dev builds); a bundled build will ship them as resources
pub fn script(name: &str) -> String { format!("{}\\..\\electron\\{name}", env!("CARGO_MANIFEST_DIR")) }
pub fn ps(args: &[&str]) -> Command {
    let mut c = Command::new("powershell.exe");
    c.arg("-NoProfile").args(args).creation_flags(NO_WINDOW);
    c
}
/// runs one helper script and parses its JSON answer (None when it fails or answers nothing parsable)
pub async fn run(name: &str, args: Vec<String>) -> Option<Value> {
    let f = script(name);
    tokio::task::spawn_blocking(move || {
        let out = ps(&["-File", &f]).args(&args).stderr(Stdio::null()).output().ok()?;
        serde_json::from_slice(&out.stdout).ok()
    }).await.ok().flatten()
}

// windows.ps1 runs for the app's lifetime; one command at a time, each answers exactly one JSON line (8 s at most)
struct Helper { child: Child, stdin: ChildStdin, lines: mpsc::Receiver<String> }
static HELPER: Mutex<Option<Helper>> = Mutex::new(None);
fn spawn_helper() -> Option<Helper> {
    let mut child = ps(&["-File", &script("windows.ps1")]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let (stdin, out) = (child.stdin.take()?, child.stdout.take()?);
    let (tx, lines) = mpsc::channel();
    std::thread::spawn(move || for l in BufReader::new(out).lines().map_while(Result::ok) { if tx.send(l).is_err() { break } });
    Some(Helper { child, stdin, lines })
}
pub async fn win_cmd(line: String) -> Value {
    tokio::task::spawn_blocking(move || {
        let mut g = HELPER.lock().unwrap();
        if g.as_mut().map_or(true, |h| h.child.try_wait().ok().flatten().is_some()) { *g = spawn_helper() }
        let h = g.as_mut()?;
        while h.lines.try_recv().is_ok() {} // a late answer from a command that timed out
        writeln!(h.stdin, "{line}").ok()?;
        match h.lines.recv_timeout(Duration::from_secs(8)) {
            Ok(l) => serde_json::from_str(&l).ok(),
            Err(_) => { let _ = h.child.kill(); *g = None; None }
        }
    }).await.ok().flatten().unwrap_or(Value::Null)
}
pub fn stop_helper() { if let Some(mut h) = HELPER.lock().unwrap().take() { let _ = h.child.kill(); } }

fn dock_conf_path() -> std::path::PathBuf { art_core::dir().join("dock.json") }
pub fn dock_conf() -> Value {
    std::fs::read_to_string(dock_conf_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(json!({}))
}
pub fn save_dock_conf(v: &Value) {
    let _ = std::fs::create_dir_all(art_core::dir());
    let _ = std::fs::write(dock_conf_path(), serde_json::to_string_pretty(v).unwrap_or_default());
}

// quick settings: volume, mute, energy saver, night light, Windows flyouts (Win+P/K/A); main.cjs QUICK
fn quick_ok(op: &str, v: &str) -> bool {
    let bit = v == "0" || v == "1";
    match op {
        "vol" => v.parse::<f64>().is_ok_and(|x| (0.0..=1.0).contains(&x)) && v.chars().all(|c| c.is_ascii_digit() || c == '.'),
        "mute" | "saver" | "night" => bit,
        "winkey" => matches!(v, "P" | "K" | "A"),
        _ => false,
    }
}
fn safe_name(s: &str) -> bool { !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || " _.()-".contains(c)) }

/// the Windows channels; None = not one of these
pub async fn dispatch(ch: &str, a: &[Value]) -> Option<Value> {
    let s = |i: usize| a.get(i).map(|v| v.as_str().map(String::from).unwrap_or_else(|| v.to_string())).unwrap_or_default();
    Some(match ch {
        "quick:get" => win_cmd("quick".into()).await,
        "quick:set" => if quick_ok(&s(0), &s(1)) { win_cmd(format!("{} {}", s(0), s(1))).await } else { json!(false) },
        "radios:get" => run("radios.ps1", vec![]).await.unwrap_or(json!({ "error": "radios.ps1 failed" })),
        "radios:set" => {
            let kind = s(0);
            if !matches!(kind.as_str(), "WiFi" | "Bluetooth" | "All") { return Some(json!({ "error": "bad request" })) }
            let on = if a.get(1).and_then(|v| v.as_bool()).unwrap_or(false) { "On" } else { "Off" };
            run("radios.ps1", vec![kind, on.into()]).await.unwrap_or(json!({ "error": "radios.ps1 failed" }))
        }
        // traffic.ps1 through the Windows admin prompt (UAC) every time
        "traffic:set" => {
            let (via, wifi, lan) = (s(0), s(1), s(2));
            if !matches!(via.as_str(), "vpn" | "lan") || !safe_name(&wifi) || !safe_name(&lan) { return Some(json!({ "error": "bad request" })) }
            let args = format!("-NoProfile -WindowStyle Hidden -File \"{}\" -Via {via} -Wifi \"{wifi}\" -Lan \"{lan}\"", script("traffic.ps1"));
            let cmd = format!("Start-Process powershell.exe -Verb RunAs -Wait -WindowStyle Hidden -ArgumentList '{}'", args.replace('\'', "''"));
            let r = tokio::task::spawn_blocking(move || ps(&["-Command", &cmd]).output()).await;
            match r {
                Ok(Ok(o)) if o.status.success() => json!({ "ok": true }),
                Ok(Ok(o)) => { let e = String::from_utf8_lossy(&o.stderr).to_string(); json!({ "error": if e.to_lowercase().contains("cancel") { "cancelled".into() } else { e.chars().take(200).collect::<String>() } }) }
                _ => json!({ "error": "traffic.ps1 failed" }),
            }
        }
        "power:do" => {
            let (exe, args): (&str, &[&str]) = match s(0).as_str() {
                "lock" => ("rundll32.exe", &["user32.dll,LockWorkStation"]),
                "sleep" => ("powershell.exe", &["-NoProfile", "-Command", "Add-Type -AssemblyName System.Windows.Forms; [Windows.Forms.Application]::SetSuspendState(\"Suspend\", $false, $false)"]),
                "signout" => ("shutdown.exe", &["/l"]),
                "restart" => ("shutdown.exe", &["/r", "/t", "0"]),
                "shutdown" => ("shutdown.exe", &["/s", "/t", "0"]),
                _ => return Some(Value::Null),
            };
            let _ = Command::new(exe).args(args).creation_flags(NO_WINDOW).spawn();
            Value::Null
        }
        // the taskbar switch: saved as dock.json "_hideTaskbar" (the shell broadcasts taskbar:changed)
        "taskbar:get" => json!(dock_conf()["_hideTaskbar"] == true),
        "taskbar:set" => {
            let hide = a.first().and_then(|v| v.as_bool()).unwrap_or(false);
            let mut c = dock_conf();
            c["_hideTaskbar"] = json!(hide);
            save_dock_conf(&c);
            run("taskbar.ps1", vec![if hide { "Hide" } else { "Show" }.into()]).await;
            json!(hide)
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quick_is_limited() {
        assert!(quick_ok("vol", "0.5") && quick_ok("vol", "1") && quick_ok("mute", "1") && quick_ok("winkey", "K"));
        assert!(!quick_ok("vol", "2") && !quick_ok("vol", "0.5;x") && !quick_ok("mute", "2") && !quick_ok("winkey", "R") && !quick_ok("x", "1"));
    }
    #[test]
    fn names_are_plain() { assert!(safe_name("Home-WiFi-5G") && !safe_name("a\";b") && !safe_name("")); }
}
