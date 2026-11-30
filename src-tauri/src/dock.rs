// The dock's channels (main.cjs "dock" section): the taskbar's pinned apps + the dock's own pins, icons (dock-icons.ps1,
// icon packs), running apps and their windows (windows.ps1), stacks, Windows tools, the tray, and the right-click menus
// (labels in Spanish with MENU_ES). Same JSON and the same allowlists as main.cjs.
// Window geometry (placing, reserving, recreating docks) is the slider window manager's (sliders.rs); with no --edges
// there are no dock windows and those calls do nothing.
use crate::winsys::{dock_conf, ps, run, save_dock_conf, win_cmd};
use base64::Engine;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};
use tauri::menu::{CheckMenuItem, IsMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::{AppHandle, Emitter, Manager, WebviewWindow, Wry};
use tauri_plugin_opener::OpenerExt;

// ---- per-dock state the page reports (main.cjs keeps it on its `wins` entries); read by the window manager
#[derive(Clone, Default)]
pub struct DockState { pub pinned: bool, pub thick: Option<f64>, pub expanded: bool }
static STATE: Mutex<Option<HashMap<String, DockState>>> = Mutex::new(None);
pub fn state(label: &str) -> DockState { STATE.lock().unwrap().as_ref().and_then(|m| m.get(label).cloned()).unwrap_or_default() }
fn set_state(label: &str, f: impl FnOnce(&mut DockState)) { f(STATE.lock().unwrap().get_or_insert_with(HashMap::new).entry(label.into()).or_default()) }

// right-click menus follow the page's language, sent with each menu request
static LANG: Mutex<String> = Mutex::new(String::new());
const MENU_ES: &[(&str, &str)] = &[("Run as administrator", "Ejecutar como administrador"), ("Open file location", "Abrir la ubicación del archivo"),
    ("Keep in dock", "Mantener en el dock"), ("Remove from dock", "Quitar del dock"), ("Dock", "Dock"), ("Close all windows", "Cerrar todas las ventanas"),
    ("Close window", "Cerrar ventana"), ("Add stack…", "Añadir pila…"), ("Remove stack", "Quitar la pila"), ("Add a stack to the dock", "Añadir una pila al dock"),
    ("Left", "Izquierda"), ("Right", "Derecha"), ("Top", "Arriba"), ("Bottom", "Abajo"), ("Off on this screen", "Sin dock en esta pantalla"),
    ("Icon pack", "Pack de iconos"), ("System icons", "Iconos del sistema"), ("Open icon packs folder", "Abrir la carpeta de packs de iconos"),
    ("Distance from edge", "Distancia al borde"), ("Keep the dock open", "Mantener el dock abierto"), ("Reserve the dock's space", "Reservar el espacio del dock"), ("Always on top", "Siempre visible"),
    ("Turn the dock back on", "Volver a poner el dock"), ("Screen", "Pantalla"), ("Left screen only", "Solo la pantalla izquierda"), ("Right screen only", "Solo la pantalla derecha"), ("Both screens", "Las dos pantallas"), ("left", "izquierda"), ("right", "derecha"),
    ("Magnify", "Ampliación"), ("Off", "Sin ampliación"), ("Small", "Pequeña"), ("Medium", "Media"), ("Large", "Grande"), ("Extra large", "Muy grande")];
pub(crate) fn tr(s: &str, lang: &str) -> String {
    if lang == "es" { MENU_ES.iter().find(|(k, _)| *k == s).map_or(s, |(_, v)| v).into() } else { s.into() }
}
fn l(s: &str) -> String { let g = LANG.lock().unwrap(); tr(s, if g.is_empty() { "es" } else { g.as_str() }) }

// ---- paths
fn icons() -> PathBuf { art_core::dir().join("icon-cache") }
fn packs_dir() -> PathBuf { art_core::dir().join("icon-packs") }
fn stack_conf() -> PathBuf { art_core::dir().join("stacks.json") }
fn pins_dir() -> PathBuf {
    PathBuf::from(std::env::var("APPDATA").unwrap_or_default()).join(r"Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar")
}
fn stem(p: &str) -> String { Path::new(p).file_stem().map(|s| s.to_string_lossy().into()).unwrap_or_default() }
fn base_lower(p: &str) -> String { Path::new(p).file_name().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default() }
fn capital(s: &str) -> String { let mut c = s.chars(); c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default() }
fn data_url(mime: &str, bytes: &[u8]) -> String { format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes)) }
fn png_url(p: &Path) -> Option<String> { std::fs::read(p).ok().map(|b| data_url("image/png", &b)) }
fn save_conf_key(k: &str, v: Value) { let mut c = dock_conf(); c[k] = v; save_dock_conf(&c) }

// ---- order: the user's ("_order" in dock.json); names not in it keep their order after it
fn rank(order: &[String], name: &str) -> usize { order.iter().position(|n| n == name).unwrap_or(order.len()) }
fn sort_ranked(items: &mut [Value], order: &[String]) { items.sort_by_key(|a| rank(order, a["name"].as_str().unwrap_or(""))) } // stable, like JS sort
fn order() -> Vec<String> {
    dock_conf()["_order"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)).collect()
}

// ---- which exe a shortcut starts (WScript.Shell, cached); own pins are the exe itself
static TARGETS: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);
async fn resolve_targets(lnks: &[String]) {
    let todo: Vec<String> = { let g = TARGETS.lock().unwrap(); lnks.iter().filter(|l| g.as_ref().map_or(true, |m| !m.contains_key(*l))).cloned().collect() };
    if todo.is_empty() { return }
    let list = todo.join("\n");
    let out = tokio::task::spawn_blocking(move || {
        let s = "[Console]::OutputEncoding = [Text.Encoding]::UTF8; $s = New-Object -ComObject WScript.Shell; \
                 foreach ($l in ($env:ART_LNKS -split \"`n\")) { try { [Console]::Out.WriteLine($s.CreateShortcut($l).TargetPath) } catch { [Console]::Out.WriteLine('') } }";
        ps(&["-Command", s]).env("ART_LNKS", list).output().ok().map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    }).await.ok().flatten().unwrap_or_default();
    let mut lines = out.lines();
    let mut g = TARGETS.lock().unwrap();
    let m = g.get_or_insert_with(HashMap::new);
    for l in todo { m.insert(l, lines.next().unwrap_or("").trim().into()); }
}
fn target(lnk: &str) -> String { TARGETS.lock().unwrap().as_ref().and_then(|m| m.get(lnk).cloned()).unwrap_or_default() }
fn exe_of(lnk: &str) -> String { if lnk.to_lowercase().ends_with(".lnk") { base_lower(&target(lnk)) } else { base_lower(lnk) } }

/// the taskbar's pinned shortcuts + the dock's own pins ("_pins": [{name, exe}], skipped when the taskbar has that program)
pub(crate) async fn dock_apps() -> Vec<Value> {
    let mut pinned: Vec<(String, String)> = std::fs::read_dir(pins_dir()).into_iter().flatten().flatten()
        .filter_map(|e| { let f = e.file_name().to_string_lossy().into_owned(); f.to_lowercase().ends_with(".lnk").then(|| (f[..f.len() - 4].to_string(), e.path().to_string_lossy().into_owned())) })
        .collect();
    pinned.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    resolve_targets(&pinned.iter().map(|p| p.1.clone()).collect::<Vec<_>>()).await;
    let on_taskbar: HashSet<String> = pinned.iter().map(|p| exe_of(&p.1)).collect();
    let conf = dock_conf();
    let own = conf["_pins"].as_array().into_iter().flatten().filter_map(|p| {
        let (name, exe) = (p["name"].as_str()?, p["exe"].as_str()?);
        (Path::new(exe).exists() && !on_taskbar.contains(&exe_of(exe))).then(|| json!({ "name": name, "lnk": exe, "own": true }))
    });
    let mut all: Vec<Value> = pinned.into_iter().map(|(name, lnk)| json!({ "name": name, "lnk": lnk })).chain(own).collect();
    sort_ranked(&mut all, &order());
    all
}
async fn in_dock(lnk: &str) -> bool { dock_apps().await.iter().any(|a| a["lnk"] == lnk) }

// ---- icon packs: icon-packs/<pack>/<app>.png|.svg by name (letters and digits, any case) or the pack's map.json
fn norm(s: &str) -> String { s.to_lowercase().chars().filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit()).collect() }
fn pack_file(files: &[String], map: &Value, app: &str) -> Option<String> {
    if let Some(f) = map[app].as_str().filter(|f| !f.is_empty()) { return Some(f.into()) }
    files.iter().find(|f| { let lf = f.to_lowercase(); (lf.ends_with(".png") || lf.ends_with(".svg")) && norm(&stem(f)) == norm(app) }).cloned()
}
fn pack_icon(app: &str) -> String {
    // the chosen pack; none chosen yet = Mac Dark ("" = the system's own icons)
    let pack = dock_conf()["_iconPack"].as_str().map(String::from).unwrap_or_else(|| "Mac Dark".into());
    if pack.is_empty() { return String::new() }
    let dir = packs_dir().join(&pack);
    let map = std::fs::read_to_string(dir.join("map.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(json!({}));
    let files: Vec<String> = std::fs::read_dir(&dir).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    let Some(f) = pack_file(&files, &map, app) else { return String::new() };
    std::fs::read(dir.join(&f)).map(|b| data_url(if f.to_lowercase().ends_with(".svg") { "image/svg+xml" } else { "image/png" }, &b)).unwrap_or_default()
}
fn packs() -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(packs_dir()).into_iter().flatten().flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    v.sort();
    v
}
fn mtime(p: &Path) -> Option<SystemTime> { std::fs::metadata(p).and_then(|m| m.modified()).ok() }
async fn dock_icons(out: PathBuf, files: Vec<String>) {
    if files.is_empty() { return }
    let mut args = vec![out.to_string_lossy().into_owned()];
    args.extend(files);
    run("dock-icons.ps1", args).await; // writes PNGs, answers nothing
}

// thumbnails (pictures) or icons as Explorer draws them, as data URLs, one per path ("" when none); flags 4 = icon only
const THUMBS_PS: &str = r#"[Console]::OutputEncoding = [Text.Encoding]::UTF8
Add-Type -ReferencedAssemblies System.Drawing -TypeDefinition @'
using System; using System.Drawing; using System.IO; using System.Runtime.InteropServices;
public static class ArtThumb {
  [ComImport, Guid("bcc18b79-ba16-442f-80c4-8a59c30c463b"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
  interface IShellItemImageFactory { void GetImage(SIZE size, int flags, out IntPtr phbm); }
  [StructLayout(LayoutKind.Sequential)] struct SIZE { public int cx, cy; public SIZE(int x, int y) { cx = x; cy = y; } }
  [DllImport("shell32.dll", CharSet = CharSet.Unicode, PreserveSig = false)]
  static extern void SHCreateItemFromParsingName(string path, IntPtr pbc, ref Guid riid, out IShellItemImageFactory ppv);
  [DllImport("gdi32.dll")] static extern bool DeleteObject(IntPtr h);
  [StructLayout(LayoutKind.Sequential)] struct BITMAP { public int bmType, bmWidth, bmHeight, bmWidthBytes; public ushort bmPlanes, bmBitsPixel; public IntPtr bmBits; }
  [DllImport("gdi32.dll")] static extern int GetObject(IntPtr h, int size, out BITMAP bm);
  [StructLayout(LayoutKind.Sequential)] struct BMIH { public int biSize, biWidth, biHeight; public short biPlanes, biBitCount; public int biCompression, biSizeImage, biXPelsPerMeter, biYPelsPerMeter, biClrUsed, biClrImportant; }
  [StructLayout(LayoutKind.Sequential)] struct DIBSECTION { public BITMAP dsBm; public BMIH dsBmih; public int f0, f1, f2; public IntPtr dshSection; public int dsOffset; }
  [DllImport("gdi32.dll")] static extern int GetObject(IntPtr h, int size, out DIBSECTION ds);
  // a DIB section says its own row order (biHeight > 0: bottom row first); a picture read the wrong way is upside down
  static Bitmap View(DIBSECTION ds) {
    var bm = ds.dsBm; var fmt = System.Drawing.Imaging.PixelFormat.Format32bppPArgb;
    return ds.dsBmih.biHeight > 0 ? new Bitmap(bm.bmWidth, bm.bmHeight, -bm.bmWidthBytes, fmt, bm.bmBits + bm.bmWidthBytes * (bm.bmHeight - 1))
      : new Bitmap(bm.bmWidth, bm.bmHeight, bm.bmWidthBytes, fmt, bm.bmBits);
  }
  public static string Png(string path, int px, int flags) {
    Guid iid = typeof(IShellItemImageFactory).GUID; IShellItemImageFactory f;
    SHCreateItemFromParsingName(path, IntPtr.Zero, ref iid, out f);
    IntPtr hbm; f.GetImage(new SIZE(px, px), flags, out hbm);
    try {
      var ms = new MemoryStream(); DIBSECTION ds; GetObject(hbm, Marshal.SizeOf(typeof(DIBSECTION)), out ds); var bm = ds.dsBm;
      if (bm.bmBitsPixel != 32 || bm.bmBits == IntPtr.Zero) { using (var b = Image.FromHbitmap(hbm)) b.Save(ms, System.Drawing.Imaging.ImageFormat.Png); }
      else using (var view = View(ds))
        using (var copy = new Bitmap(view)) copy.Save(ms, System.Drawing.Imaging.ImageFormat.Png);
      return "data:image/png;base64," + Convert.ToBase64String(ms.ToArray());
    } finally { DeleteObject(hbm); }
  }
}
'@
foreach ($p in ($env:ART_PATHS -split "`n")) { try { [Console]::Out.WriteLine([ArtThumb]::Png($p, [int]$env:ART_PX, [int]$env:ART_FLAGS)) } catch { [Console]::Out.WriteLine('') } }
"#;
async fn thumbs(paths: Vec<String>, px: u32, flags: u32) -> Vec<String> {
    if paths.is_empty() { return vec![] }
    let n = paths.len();
    let enc = base64::engine::general_purpose::STANDARD.encode(THUMBS_PS.encode_utf16().flat_map(|u| u.to_le_bytes()).collect::<Vec<u8>>());
    let out = tokio::task::spawn_blocking(move || {
        ps(&["-EncodedCommand", &enc]).env("ART_PATHS", paths.join("\n")).env("ART_PX", px.to_string()).env("ART_FLAGS", flags.to_string())
            .output().ok().map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    }).await.ok().flatten().unwrap_or_default();
    let mut v: Vec<String> = out.lines().map(|l| l.trim().to_string()).collect();
    v.resize(n, String::new());
    v
}

// ---- running apps: windows of pinned apps (by shortcut) and of every other open app ("exe:<path>"), in that order
const SETTINGS_HOST: &str = "applicationframehost";
// shortcut: Settings is the one app taken to run in Windows' shared window host; another hosted app would show as Settings
fn settings_host(p: &str) -> bool { let l = p.to_lowercase(); l.ends_with(SETTINGS_HOST) || l.ends_with("applicationframehost.exe") }
fn mine() -> String { std::env::current_exe().map(|p| base_lower(&p.to_string_lossy())).unwrap_or_default() }
async fn app_windows() -> Vec<(String, Vec<Value>)> {
    let list = win_cmd("list".into()).await.as_array().cloned().unwrap_or_default();
    let mine = mine();
    let (mut by, mut used): (Vec<(String, Vec<Value>)>, HashSet<i64>) = (vec![], HashSet::new());
    let exe = |w: &Value| w["exe"].as_str().unwrap_or("").to_string();
    for a in dock_apps().await {
        let (lnk, name) = (a["lnk"].as_str().unwrap_or(""), a["name"].as_str().unwrap_or(""));
        let mut e = exe_of(lnk);
        if e.is_empty() && name.to_lowercase().contains("explorer") { e = "explorer.exe".into() }
        if e.is_empty() || e == mine { continue }
        let ws: Vec<Value> = list.iter().filter(|w| base_lower(&exe(w)) == e && (e != "explorer.exe" || w["cls"] == "CabinetWClass")).cloned().collect();
        ws.iter().for_each(|w| { used.insert(w["hwnd"].as_i64().unwrap_or(0)); });
        if !ws.is_empty() { by.push((lnk.into(), ws)) }
    }
    for w in &list {
        let (x, base) = (exe(w), base_lower(&exe(w)));
        // skip our own windows, the shell's explorer windows (folders are CabinetWClass) and windows without an exe
        if used.contains(&w["hwnd"].as_i64().unwrap_or(0)) || x.is_empty() || base == mine || (base == "explorer.exe" && w["cls"] != "CabinetWClass") { continue }
        let k = format!("exe:{x}");
        match by.iter_mut().find(|(key, _)| *key == k) { Some((_, v)) => v.push(w.clone()), None => by.push((k, vec![w.clone()])) }
    }
    by
}
async fn windows_of(key: &str) -> Vec<Value> { app_windows().await.into_iter().find(|(k, _)| k == key).map(|(_, v)| v).unwrap_or_default() }

pub(crate) fn open_app(app: &AppHandle, p: &str) -> Value {
    let r = if settings_host(p) { app.opener().open_url("ms-settings:", None::<&str>) } else { app.opener().open_path(p, None::<&str>) };
    json!(r.err().map(|e| e.to_string()).unwrap_or_default()) // shell.openPath: "" or the error
}
fn hidden(exe: &str, args: &[&str]) { let _ = std::process::Command::new(exe).args(args).creation_flags(0x0800_0000).spawn(); }
fn run_as_admin(p: &str) { let c = format!("Start-Process -FilePath '{}' -Verb RunAs", p.replace('\'', "''")); let _ = ps(&["-Command", &c]).spawn(); }

// ---- stacks: stacks.json [{name, path} | {name, type: "network"}]; defaults are Windows' own folders
const RECYCLE: &str = "shell:RecycleBinFolder";
const NETWORK: &str = "shell:NetworkPlacesFolder";
fn stacks(app: &AppHandle) -> Vec<Value> {
    if let Some(v) = std::fs::read_to_string(stack_conf()).ok().and_then(|s| serde_json::from_str::<Vec<Value>>(&s).ok()) { return v }
    let home = dirs_home();
    let dir = |r: tauri::Result<PathBuf>, n: &str| r.unwrap_or_else(|_| home.join(n)).to_string_lossy().into_owned();
    let p = app.path();
    vec![json!({ "name": "Downloads", "path": dir(p.download_dir(), "Downloads") }), json!({ "name": "Documents", "path": dir(p.document_dir(), "Documents") }),
         json!({ "name": "Pictures", "path": dir(p.picture_dir(), "Pictures") }), json!({ "name": "Red", "type": "network" })]
}
fn dirs_home() -> PathBuf { PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()) }
fn save_stacks(list: &[Value]) { let _ = std::fs::create_dir_all(art_core::dir()); let _ = std::fs::write(stack_conf(), serde_json::to_string_pretty(list).unwrap_or_default()); }
// mapped network drives from `net use` (Explorer's own Network view can take minutes)
fn parse_net_use(out: &str) -> Vec<Value> {
    out.lines().filter_map(|line| {
        let t: Vec<&str> = line.split_whitespace().collect();
        let (d, unc) = if line.starts_with(char::is_whitespace) { (*t.first()?, *t.get(1)?) } else { (*t.get(1)?, *t.get(2)?) };
        let b = d.as_bytes();
        if !(b.len() == 2 && b[0].is_ascii_uppercase() && b[1] == b':' && unc.starts_with(r"\\")) { return None }
        let parts: Vec<&str> = unc.split('\\').collect();
        Some(json!({ "name": format!("{d} {} ({})", parts.last()?, parts.get(2)?), "path": format!("{d}\\") }))
    }).collect()
}
async fn net_drives() -> Vec<Value> {
    let out = tokio::task::spawn_blocking(|| std::process::Command::new("net").arg("use").creation_flags(0x0800_0000).output().ok()).await.ok().flatten();
    out.map(|o| parse_net_use(&String::from_utf8_lossy(&o.stdout))).unwrap_or_default()
}
/// dock:open opens only what the dock shows: a stack's folder or a file directly in it, Network, the Recycle Bin, a drive
fn open_ok(p: &str, dirs: &[String], nets: &[String]) -> bool {
    if p == RECYCLE || p == NETWORK { return true }
    if Path::new(p).components().any(|c| matches!(c, std::path::Component::ParentDir)) { return false } // tighter than main.cjs: no "..\"
    let parent = Path::new(p).parent().map(|x| x.to_string_lossy().into_owned()).unwrap_or_default();
    dirs.iter().any(|d| d == p || *d == parent) || nets.iter().any(|n| n == p)
}

// ---- screens: a dock page knows its edge and screen from its URL (?edge=…&screen=x,y), as main.cjs creates it
fn query(w: &WebviewWindow, k: &str) -> Option<String> { w.url().ok()?.query_pairs().find(|(n, _)| n == k).map(|(_, v)| v.into_owned()) }
// shortcut: Electron's screen key is the display's DIP origin; physical / own scale matches it on side-by-side screens at one scale
fn mon_key(m: &tauri::Monitor) -> String { let (p, s) = (m.position(), m.scale_factor()); format!("{},{}", (p.x as f64 / s).round(), (p.y as f64 / s).round()) }
fn screen_key(w: &WebviewWindow) -> String {
    query(w, "screen").or_else(|| w.current_monitor().ok().flatten().map(|m| mon_key(&m))).unwrap_or_default()
}
fn on_top(key: &str) -> bool { dock_conf()["_onTop"][key] != false }
fn refresh_docks(app: &AppHandle) {
    crate::sliders::refresh(app); // every dock resized before it re-reads its apps/stacks
    let _ = app.emit("dock:changed", json!([]));
}
fn set_pack(app: &AppHandle, p: Option<String>) { save_conf_key("_iconPack", json!(p.unwrap_or_default())); refresh_docks(app) }
fn set_own_pins(app: &AppHandle, list: Vec<Value>) { save_conf_key("_pins", json!(list)); refresh_docks(app) }
fn pins() -> Vec<Value> { dock_conf()["_pins"].as_array().cloned().unwrap_or_default() }

// ---- native menus: a small template like Electron's; clicks run through one app-wide menu listener
type Act = Box<dyn FnOnce(&AppHandle) + Send>;
pub(crate) enum It { Item(String, bool, Option<Act>), Check(String, bool, Act), Sep, Sub(String, Vec<It>) }
fn item(label: String, f: impl FnOnce(&AppHandle) + Send + 'static) -> It { It::Item(label, true, Some(Box::new(f))) }
pub(crate) fn check(label: String, on: bool, f: impl FnOnce(&AppHandle) + Send + 'static) -> It { It::Check(label, on, Box::new(f)) }
static ACTS: Mutex<Option<HashMap<String, Act>>> = Mutex::new(None);
static LISTENING: OnceLock<()> = OnceLock::new();
static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
fn build(app: &AppHandle, items: Vec<It>, acts: &mut HashMap<String, Act>) -> tauri::Result<Vec<Box<dyn IsMenuItem<Wry>>>> {
    let mut out: Vec<Box<dyn IsMenuItem<Wry>>> = vec![];
    for it in items {
        let id = format!("dock-{}", NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        out.push(match it {
            It::Item(t, en, f) => { if let Some(f) = f { acts.insert(id.clone(), f); } Box::new(MenuItem::with_id(app, id, t, en, None::<&str>)?) }
            It::Check(t, on, f) => { acts.insert(id.clone(), f); Box::new(CheckMenuItem::with_id(app, id, t, true, on, None::<&str>)?) }
            It::Sep => Box::new(PredefinedMenuItem::separator(app)?),
            It::Sub(t, sub) => {
                let kids = build(app, sub, acts)?;
                let refs: Vec<&dyn IsMenuItem<Wry>> = kids.iter().map(|k| k.as_ref()).collect();
                Box::new(Submenu::with_items(app, t, true, &refs)?)
            }
        });
    }
    Ok(out)
}
pub(crate) fn popup(app: &AppHandle, w: &WebviewWindow, items: Vec<It>) {
    LISTENING.get_or_init(|| app.on_menu_event(|app, e| {
        let f = ACTS.lock().unwrap().as_mut().and_then(|m| m.remove(e.id().as_ref()));
        if let Some(f) = f { f(app) }
    }));
    let mut acts = HashMap::new();
    let Ok(kids) = build(app, items, &mut acts) else { return };
    *ACTS.lock().unwrap() = Some(acts); // the newest menu's actions only
    let refs: Vec<&dyn IsMenuItem<Wry>> = kids.iter().map(|k| k.as_ref()).collect();
    if let Ok(m) = Menu::with_items(app, &refs) { let _ = w.popup_menu(&m); }
}
fn spawn(f: impl std::future::Future<Output = ()> + Send + 'static) { tauri::async_runtime::spawn(f); }

// the dock's own items (also the "Dock" submenu of an app's menu)
fn dock_menu_items(app: &AppHandle, w: &WebviewWindow, stack_name: Option<String>) -> Vec<It> {
    let (key, edge, label) = (screen_key(w), query(w, "edge").unwrap_or_default(), w.label().to_string());
    let conf = dock_conf();
    let mut v = vec![];
    { let (k, w2) = (key.clone(), w.clone());
      v.push(check(l("Always on top"), on_top(&key), move |_| {
        let on = !on_top(&k);
        let mut c = dock_conf(); c["_onTop"] = merge(&c["_onTop"], &k, json!(on)); save_dock_conf(&c);
        let _ = w2.set_always_on_top(on);
      })); }
    // reserved: Windows keeps this dock's strip free (maximized windows stop at its edge); per screen
    { let (k, lb) = (key.clone(), label.clone());
      v.push(check(l("Reserve the dock's space"), conf["_reserve"][&key] == true, move |app| {
        let mut c = dock_conf(); let on = c["_reserve"][&k] != true; c["_reserve"] = merge(&c["_reserve"], &k, json!(on)); save_dock_conf(&c);
        crate::sliders::reserve(app, &lb);
      })); }
    // pinned: this dock stays out instead of hiding (the page keeps the pin)
    { let w2 = w.clone();
      v.push(check(l("Keep the dock open"), state(&label).pinned, move |_| { let _ = w2.emit_to(w2.label(), "dock:pin", json!([])); })); }
    v.push(It::Sep);
    v.push(item(l("Add stack…"), |app| { let app = app.clone(); spawn(async move { add_stack(&app).await }) }));
    if let Some(n) = stack_name {
        v.push(item(format!("{} \"{n}\"", l("Remove stack")), move |app| {
            let list: Vec<Value> = stacks(app).into_iter().filter(|s| s["name"] != n.as_str()).collect();
            save_stacks(&list); refresh_docks(app);
        }));
    }
    v.push(It::Sep);
    for (k, name) in [("left", "Left"), ("right", "Right"), ("top", "Top"), ("bottom", "Bottom"), ("off", "Off on this screen")] {
        let (key, lb) = (key.clone(), label.clone());
        v.push(check(format!("{}: {}", l("Dock"), l(name)), k == edge, move |app| {
            save_conf_key(&key, json!(k));
            crate::sliders::move_dock(app, &lb, k);
        }));
    }
    // screens whose dock was turned off have no dock to right-click: turned back on from here
    for (key, name) in off_screens(app) {
        v.push(item(format!("{}: {name}", l("Turn the dock back on")), move |app| {
            let mut c = dock_conf();
            if let Some(o) = c.as_object_mut() { o.remove(&key); }
            save_dock_conf(&c);
            crate::sliders::dock_on(app, &key);
        }));
    }
    v.push(It::Sep);
    let chosen = conf["_iconPack"].as_str().map(String::from);
    let mut pk = vec![check(l("System icons"), chosen.as_deref() == Some(""), |app| set_pack(app, None))];
    for p in packs() {
        let on = chosen.as_deref().unwrap_or("Mac Dark") == p;
        pk.push(check(p.clone(), on, move |app| set_pack(app, Some(p))));
    }
    pk.push(It::Sep);
    pk.push(item(l("Open icon packs folder"), |app| { let _ = std::fs::create_dir_all(packs_dir()); let _ = app.opener().open_path(packs_dir().to_string_lossy(), None::<&str>); }));
    v.push(It::Sub(l("Icon pack"), pk));
    // how far the icons sit from the screen edge, for every dock (each page keeps it)
    v.push(It::Sub(l("Distance from edge"), [2, 6, 12, 20].into_iter().map(|px| item(format!("{px} px"), move |app| { let _ = app.emit("dock:gap", json!([px])); })).collect()));
    // how much the icons grow under the cursor, for this dock only
    v.push(It::Sub(l("Magnify"), [("Off", 1.0), ("Small", 1.5), ("Medium", 2.0), ("Large", 3.0), ("Extra large", 4.0)].into_iter().map(|(n, f)| {
        let w2 = w.clone();
        item(l(n), move |_| { let _ = w2.emit_to(w2.label(), "dock:magnify", json!([f])); })
    }).collect()));
    v
}
fn merge(obj: &Value, k: &str, v: Value) -> Value { let mut o = obj.as_object().cloned().unwrap_or_default(); o.insert(k.into(), v); Value::Object(o) }
// screens with their dock set to "off", named by position ("Screen 2 (right)")
fn off_screens(app: &AppHandle) -> Vec<(String, String)> {
    let mut all = app.available_monitors().unwrap_or_default();
    all.sort_by_key(|m| m.position().x);
    let (n, conf) = (all.len(), dock_conf());
    all.iter().enumerate().filter(|(_, m)| conf[mon_key(m)] == "off").map(|(i, m)| {
        let side = if n > 1 { format!(" ({})", l(if i == 0 { "left" } else { "right" })) } else { String::new() };
        (mon_key(m), format!("{} {}{side}", l("Screen"), i + 1))
    }).collect()
}
// Windows' folder picker (no dialog plugin in this shell)
async fn add_stack(app: &AppHandle) {
    let title = l("Add a stack to the dock");
    let p = tokio::task::spawn_blocking(move || {
        let s = "[Console]::OutputEncoding = [Text.Encoding]::UTF8; Add-Type -AssemblyName System.Windows.Forms; $d = New-Object System.Windows.Forms.FolderBrowserDialog; \
                 $d.Description = $env:ART_TITLE; if ($d.ShowDialog() -eq 'OK') { [Console]::Out.WriteLine($d.SelectedPath) }";
        ps(&["-STA", "-Command", s]).env("ART_TITLE", title).output().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    }).await.ok().flatten().unwrap_or_default();
    let mut list = stacks(app);
    if p.is_empty() || list.iter().any(|s| s["path"] == p.as_str()) { return }
    let name = Path::new(&p).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.clone());
    list.push(json!({ "name": name, "path": p }));
    save_stacks(&list); refresh_docks(app);
}

// Windows' own Search (Win+S) and Task View (Win+Tab); the rest are the shell's own; Taskbar is the page's own switch
const DOCK_TOOLS: &[(&str, Option<u8>)] = &[("Search", Some(0x53)), ("All desktops", Some(0x09)), ("Taskbar", None), ("Terminal (Admin)", None), ("Screensaver", None), ("Screens", None)];

/// the dock channels; None = not one of these
pub async fn dispatch(app: &AppHandle, window: &WebviewWindow, ch: &str, a: &[Value]) -> Option<Value> {
    let s = |i: usize| a.get(i).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let b = |i: usize| a.get(i).and_then(|v| v.as_bool()).unwrap_or(false);
    let set_lang = |i: usize| *LANG.lock().unwrap() = s(i);
    Some(match ch {
        "dock:apps" => {
            let apps = dock_apps().await;
            let ic = icons();
            let icon_file = |lnk: &str| ic.join(format!("{}.png", stem(lnk)));
            // a shortcut changed after its cached icon gets a fresh one
            let stale: Vec<String> = apps.iter().filter_map(|a| a["lnk"].as_str()).filter(|l| match (mtime(&icon_file(l)), mtime(Path::new(l))) { (Some(i), Some(f)) => i < f, _ => true }).map(String::from).collect();
            dock_icons(ic.clone(), stale).await;
            let mut all: Vec<Value> = apps.into_iter().chain(DOCK_TOOLS.iter().map(|(n, _)| json!({ "name": n, "lnk": format!("tool:{n}"), "tool": true }))).collect();
            sort_ranked(&mut all, &order());
            json!(all.into_iter().map(|mut a| {
                let mut icon = pack_icon(a["name"].as_str().unwrap_or(""));
                let from_pack = !icon.is_empty(); // pack icons are already squircles: drawn full-tile
                if icon.is_empty() && a["tool"] != true { icon = png_url(&icon_file(a["lnk"].as_str().unwrap_or(""))).unwrap_or_default() }
                a["icon"] = json!(icon); a["fromPack"] = json!(from_pack);
                a
            }).collect::<Vec<_>>())
        }
        "dock:order" => {
            let Some(names) = a.first().and_then(|v| v.as_array()).filter(|n| n.iter().all(|x| x.is_string())) else { return Some(Value::Null) };
            save_conf_key("_order", json!(names)); refresh_docks(app);
            Value::Null
        }
        "dock:launch" => { let l = s(0); if in_dock(&l).await { open_app(app, &l) } else { json!(false) } }
        "dock:running" => {
            let keys: Vec<String> = app_windows().await.into_iter().map(|(k, _)| k).filter(|k| k.starts_with("exe:")).collect();
            crate::sliders::set_extra(app, keys.len()); // a change in open unpinned apps resizes every dock
            let exe_dir = icons().join("exe");
            let fresh: Vec<String> = keys.iter().map(|k| k[4..].to_string()).filter(|e| !exe_dir.join(format!("{}.png", stem(e))).exists()).collect();
            dock_icons(exe_dir.clone(), fresh).await;
            let mut out: Vec<Value> = keys.iter().map(|k| {
                let base = stem(&k[4..]);
                let name = if settings_host(&base) { "Settings".into() } else { capital(&base) };
                let mut icon = pack_icon(&name);
                let from_pack = !icon.is_empty();
                if icon.is_empty() { icon = png_url(&exe_dir.join(format!("{base}.png"))).unwrap_or_default() }
                json!({ "key": k, "name": name, "icon": icon, "fromPack": from_pack })
            }).collect();
            // still none (e.g. apps in WindowsApps): the exe's icon at 128 px (main.cjs app.getFileIcon)
            let miss: Vec<usize> = (0..out.len()).filter(|&i| out[i]["icon"] == "").collect();
            let got = thumbs(miss.iter().map(|&i| keys[i][4..].to_string()).collect(), 128, 4).await;
            for (i, g) in miss.into_iter().zip(got) { out[i]["icon"] = json!(g) }
            json!(out)
        }
        "dock:windows" => {
            let m: serde_json::Map<String, Value> = app_windows().await.into_iter()
                .map(|(k, ws)| (k, json!(ws.iter().map(|w| json!({ "min": w["min"], "fg": w["fg"] })).collect::<Vec<_>>()))).collect();
            Value::Object(m)
        }
        // a click on an app: launch it; or minimize its window in front; or bring back its top window
        "dock:activate" => {
            let key = s(0);
            let ws = windows_of(&key).await;
            if ws.is_empty() {
                let p = if let Some(e) = key.strip_prefix("exe:") { Some(e.to_string()) } else if in_dock(&key).await { Some(key.clone()) } else { None };
                return Some(p.map_or(json!(false), |p| open_app(app, &p)))
            }
            // a minimized window can still be Windows' foreground one (the dock never takes focus): not in front
            let hwnd = |w: &Value| w["hwnd"].as_i64().unwrap_or(0);
            match ws.iter().find(|w| w["fg"] == true && w["min"] != true) {
                Some(f) => win_cmd(format!("min {}", hwnd(f))).await,
                None => win_cmd(format!("front {}", hwnd(ws.iter().find(|w| w["fg"] == true).unwrap_or(&ws[0])))).await,
            }
        }
        // right-click on an app: its windows, open another, run as administrator, open file location, close; then the dock menu
        "dock:appMenu" => {
            let lnk = s(0);
            set_lang(1);
            set_state(window.label(), |d| d.pinned = b(2));
            let app_entry = if let Some(e) = lnk.strip_prefix("exe:") { Some(json!({ "name": capital(&stem(&lnk)), "lnk": e })) }
                else { dock_apps().await.into_iter().find(|x| x["lnk"] == lnk.as_str()) };
            let Some(ae) = app_entry else { return Some(Value::Null) };
            let (name, path, own) = (ae["name"].as_str().unwrap_or("").to_string(), ae["lnk"].as_str().unwrap_or("").to_string(), ae["own"] == true);
            let ws = windows_of(&lnk).await;
            let tgt = match lnk.strip_prefix("exe:") { Some(e) => e.to_string(), None => { resolve_targets(&[lnk.clone()]).await; target(&lnk) } };
            let mut v: Vec<It> = ws.iter().map(|x| {
                let h = x["hwnd"].as_i64().unwrap_or(0);
                let t: String = x["title"].as_str().unwrap_or("").chars().take(60).collect();
                item(format!("{}{t}", if x["min"] == true { "◦ " } else { "• " }), move |_| spawn(async move { win_cmd(format!("front {h}")).await; }))
            }).collect();
            if !ws.is_empty() { v.push(It::Sep) }
            { let p = path.clone(); v.push(item(name.clone(), move |app| { open_app(app, &p); })); }
            { let p = path.clone(); v.push(item(l("Run as administrator"), move |_| run_as_admin(&p))); }
            v.push(It::Item(l("Open file location"), !tgt.is_empty(), Some(Box::new(move |app: &AppHandle| { let _ = app.opener().reveal_item_in_dir(&tgt); }))));
            // the dock's own pins (an open app kept in the dock; taskbar pins come and go with the taskbar)
            if lnk.starts_with("exe:") {
                let (n, p) = (name.clone(), path.clone());
                v.push(item(l("Keep in dock"), move |app| { let mut l = pins(); l.push(json!({ "name": n, "exe": p })); set_own_pins(app, l) }));
            }
            if own {
                let p = path.clone();
                v.push(item(l("Remove from dock"), move |app| set_own_pins(app, pins().into_iter().filter(|x| x["exe"] != p.as_str()).collect())));
            }
            if !ws.is_empty() {
                let hs: Vec<i64> = ws.iter().map(|x| x["hwnd"].as_i64().unwrap_or(0)).collect();
                v.push(It::Sep);
                v.push(item(l(if ws.len() > 1 { "Close all windows" } else { "Close window" }), move |_| spawn(async move { for h in hs { win_cmd(format!("close {h}")).await; } })));
            }
            v.push(It::Sep);
            v.push(It::Sub(l("Dock"), dock_menu_items(app, window, None)));
            popup(app, window, v);
            Value::Null
        }
        "dock:menu" => {
            set_lang(1);
            set_state(window.label(), |d| d.pinned = b(2));
            let name = a.first().and_then(|v| v.as_str()).filter(|n| !n.is_empty()).map(String::from);
            let items = dock_menu_items(app, window, name);
            popup(app, window, items);
            Value::Null
        }
        "dock:tool" => {
            match s(0).as_str() {
                // which screens to use (each HDMI switch keeps its screen "connected"), the same as the Start shortcuts
                "Screens" => {
                    let vbs = dirs_home().join(r"screen-toggle\toggle.vbs").to_string_lossy().into_owned();
                    let v = [("Left screen only", "left"), ("Right screen only", "right"), ("Both screens", "both")].into_iter()
                        .map(|(t, m)| { let vbs = vbs.clone(); item(l(t), move |_| hidden("wscript.exe", &[&vbs, m])) }).collect();
                    popup(app, window, v);
                }
                // the moon: the screensaver chosen in Windows' settings, now (its .scr with /s)
                "Screensaver" => { let _ = ps(&["-Command", "$s = (Get-ItemProperty \"HKCU:\\Control Panel\\Desktop\").'SCRNSAVE.EXE'; if ($s) { Start-Process $s -ArgumentList \"/s\" }"]).spawn(); }
                "Terminal (Admin)" => { let _ = ps(&["-Command", "Start-Process wt.exe -Verb RunAs"]).spawn(); } // Windows asks through UAC
                n => if let Some((_, Some(vk))) = DOCK_TOOLS.iter().find(|(t, _)| *t == n) { return Some(win_cmd(format!("winvk {vk}")).await) },
            }
            Value::Null
        }
        "dock:stacks" => json!(stacks(app)),
        "dock:stack" => {
            let name = s(0);
            let Some(st) = stacks(app).into_iter().find(|x| x["name"] == name.as_str()) else { return Some(json!([])) };
            if st["type"] == "network" {
                let mut d = net_drives().await;
                let ic = thumbs(d.iter().map(|x| x["path"].as_str().unwrap_or("").to_string()).collect(), 96, 0).await;
                for (x, i) in d.iter_mut().zip(ic) { x["icon"] = json!(i) }
                return Some(json!(d))
            }
            let dir = PathBuf::from(st["path"].as_str().unwrap_or(""));
            let mut files: Vec<(String, String, SystemTime)> = std::fs::read_dir(&dir).into_iter().flatten().flatten().filter_map(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                if n.starts_with('.') || n == "desktop.ini" { return None }
                let p = e.path();
                Some((n, p.to_string_lossy().into_owned(), mtime(&p)?))
            }).collect();
            files.sort_by(|x, y| y.2.cmp(&x.2));
            files.truncate(15);
            let ic = thumbs(files.iter().map(|f| f.1.clone()).collect(), 96, 0).await;
            json!(files.into_iter().zip(ic).map(|((n, p, _), i)| json!({ "name": n, "path": p, "icon": i })).collect::<Vec<_>>())
        }
        "dock:open" => {
            let p = s(0);
            let dirs: Vec<String> = stacks(app).iter().filter_map(|x| x["path"].as_str().map(String::from)).collect();
            let quick = open_ok(&p, &dirs, &[]);
            let nets: Vec<String> = if quick { vec![] } else { net_drives().await.iter().filter_map(|d| d["path"].as_str().map(String::from)).collect() };
            if quick || open_ok(&p, &dirs, &nets) { open_app(app, &p) } else { json!(false) }
        }
        // an open stack needs room beside the dock: the window grows away from its edge
        "dock:expand" => {
            set_state(window.label(), |d| d.expanded = b(0));
            crate::sliders::place(app, window.label(), true); // the window keeps its size; its shape takes it all
            Value::Null
        }
        // what the icons really take (the page reports it): the reserved strip and the dock's shape follow it
        "dock:thick" => {
            let px = a.first().and_then(|v| v.as_f64());
            let changed = state(window.label()).thick != px;
            set_state(window.label(), |d| d.thick = px);
            if changed { crate::sliders::reserve(app, window.label()); crate::sliders::reshape(app, window.label()) } // a pinned dock is out already: narrow it now
            Value::Null
        }
        // the tray: the real taskbar comes back with its hidden-icons flyout open; with the taskbar switched off it hides
        // again once the cursor has been away from the bottom of the screens for 3 s
        "tray:show" => {
            run("taskbar.ps1", vec!["Show".into()]).await;
            win_cmd("tray".into()).await;
            let app = app.clone();
            spawn(async move {
                let mut away = 0;
                loop {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    let p = app.cursor_position().unwrap_or_default();
                    let bottom = app.monitor_from_point(p.x, p.y).ok().flatten()
                        .is_some_and(|m| p.y > (m.position().y + m.size().height as i32) as f64 - 520.0 * m.scale_factor());
                    away = if bottom { 0 } else { away + 1 };
                    if away >= 6 { break }
                }
                if dock_conf()["_hideTaskbar"] == true { run("taskbar.ps1", vec!["Hide".into()]).await; }
            });
            Value::Null
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn order_rank() {
        let order: Vec<String> = ["B", "A"].map(String::from).to_vec();
        let mut v = vec![json!({ "name": "A" }), json!({ "name": "X" }), json!({ "name": "B" }), json!({ "name": "Y" })];
        sort_ranked(&mut v, &order);
        assert_eq!(v.iter().map(|a| a["name"].as_str().unwrap()).collect::<Vec<_>>(), ["B", "A", "X", "Y"]);
    }
    #[test]
    fn packs_match_by_name_or_map() {
        let files: Vec<String> = ["google-chrome.PNG", "VLC media player.svg", "notes.txt"].map(String::from).to_vec();
        assert_eq!(pack_file(&files, &json!({}), "Google Chrome").as_deref(), Some("google-chrome.PNG"));
        assert_eq!(pack_file(&files, &json!({}), "VLC Media Player").as_deref(), Some("VLC media player.svg"));
        assert_eq!(pack_file(&files, &json!({ "Beeper": "b.png" }), "Beeper").as_deref(), Some("b.png"));
        assert_eq!(pack_file(&files, &json!({}), "notes"), None);
    }
    #[test]
    fn open_only_stack_items() {
        let dirs = vec![r"C:\Users\x\Downloads".to_string()];
        let nets = vec![r"Z:\".to_string()];
        assert!(open_ok(r"C:\Users\x\Downloads", &dirs, &nets) && open_ok(r"C:\Users\x\Downloads\a.pdf", &dirs, &nets));
        assert!(open_ok(r"Z:\", &dirs, &nets) && open_ok(RECYCLE, &dirs, &nets));
        assert!(!open_ok(r"C:\Users\x\Downloads\sub\a.pdf", &dirs, &nets) && !open_ok(r"C:\Windows\a.exe", &dirs, &nets));
        assert!(!open_ok(r"C:\Users\x\Downloads\..", &dirs, &nets) && !open_ok(r"C:\Users\x\Downloads\..\b.txt", &dirs, &nets));
    }
    #[test]
    fn net_use_lines() {
        let out = "New connections will be remembered.\r\n\r\nStatus       Local     Remote                    Network\r\n\
                   -------------------------------------------------------------------------------\r\n\
                   OK           Z:        \\\\server\\media         Microsoft Windows Network\r\n\
                   Unavailable  Y:        \\\\nas\\share\\sub        Microsoft Windows Network\r\n\
                   \x20            X:        \\\\box\\files           Microsoft Windows Network\r\n\
                   OK                     \\\\server\\ipc$          Microsoft Windows Network\r\nThe command completed successfully.\r\n";
        let d = parse_net_use(out);
        assert_eq!(d.len(), 3);
        assert_eq!(d[0], json!({ "name": "Z: media (server)", "path": "Z:\\" }));
        assert_eq!(d[1]["name"], "Y: sub (nas)");
        assert_eq!(d[2]["path"], "X:\\");
    }
    #[test]
    fn spanish_labels() { assert_eq!(tr("Close window", "es"), "Cerrar ventana"); assert_eq!(tr("Close window", "en"), "Close window"); assert_eq!(tr("Zzz", "es"), "Zzz"); }
    #[test]
    fn names() { assert_eq!(capital("vivaldi"), "Vivaldi"); assert!(settings_host("ApplicationFrameHost") && settings_host(r"C:\x\ApplicationFrameHost.exe")); assert_eq!(norm("VLC media-player 2"), "vlcmediaplayer2"); }
}
