// A.R.T. Desktop, Tauri v2 shell for Windows. Runs side by side with the Electron app: its notch opens with Ctrl+Alt+T
// and its dashboard with Ctrl+Alt+Shift+T (Electron keeps its own windows, edges and Ctrl+Alt+H). The React UI and
// electron/preload.cjs run unchanged; every ipc channel goes to art-core's dispatch first, then to the shell's own
// channels below; the rest answer null (not ported yet).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod winsys;
mod dock;
mod sliders;
mod extra;
mod haview;
mod grab;
use serde_json::{json, Value};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use tauri_plugin_global_shortcut::ShortcutState;
use tauri_plugin_opener::OpenerExt;

const NOTCH: (f64, f64) = (720.0, 560.0); // main.cjs KINDS.notch
static SHIM: Mutex<String> = Mutex::new(String::new());
// --edges: this shell owns the screen edges (sliders, docks, the master pull at start); without it, Electron does
static EDGES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
fn edges() -> bool { EDGES.load(std::sync::atomic::Ordering::Relaxed) }

/// an A.R.T. page (dist/index.html?view=…) with the Electron bridge; hidden until shown
fn page<'a>(app: &'a AppHandle, label: &str, query: &str) -> tauri::Result<tauri::WebviewWindowBuilder<'a, tauri::Wry, AppHandle>> {
    page_at(app, label, &format!("index.html?{query}"))
}
/// embedded ws-scrcpy screens (Screens tab, the dashboard's ADB/Stream panels): their device buttons in the A.R.T. look
/// (round, near-black, accent when pressed), no scrollbars; the VNC viewer without scrollbars (main.cjs SCRCPY_CSS)
fn frame_style() -> String {
    let accent = art_core::accent()["accent"].as_str().unwrap_or("#E8650A").to_string();
    let host = art_core::house()["adbControl"]["scrcpy"].as_str().and_then(|u| u.split("://").nth(1)).and_then(|r| r.split('/').next()).unwrap_or("").to_string();
    let css = [
        "::-webkit-scrollbar{display:none}", "html,body{overflow:hidden!important;background:#000}",
        ".control-buttons-list{overflow:hidden!important;justify-content:space-evenly;align-items:center;padding:.4rem 0;box-sizing:border-box;background:#000!important}",
        ".control-button{margin:0!important;flex-shrink:0;width:1.95rem!important;height:1.95rem!important;border-radius:999px;background:#1C1C1E!important;opacity:1!important;display:flex;align-items:center;justify-content:center}",
        ".control-button>svg{fill:#d8d8d8!important;width:60%;height:60%}", &format!(".control-button:hover>svg{{fill:{accent}!important}}"),
        &format!(".control-button:active{{background:{accent}!important}}"), ".control-button:active>svg{fill:#050505!important}",
        ".control-wrapper>label{margin:0!important;flex-shrink:0;width:1.95rem;height:1.95rem;border-radius:999px;background:#1C1C1E;display:flex!important;align-items:center;justify-content:center;cursor:pointer}",
        ".control-wrapper>label>svg{fill:#d8d8d8!important;width:60%;height:60%}", &format!(".control-wrapper>label:hover>svg{{fill:{accent}!important}}"),
        &format!(".control-wrapper>input:checked+label{{background:{accent}}}"), ".control-wrapper>input:checked+label>svg{fill:#050505!important}",
    ].join("");
    format!(r#"(() => {{ if (window.top === window) return;
  const css = location.host === {host} ? {css} : /vnc-control/.test(location.href) ? "::-webkit-scrollbar{{display:none}}" : "";
  if (!css) return;
  const add = () => document.head.insertAdjacentHTML("beforeend", "<style>" + css + "</style>");
  document.head ? add() : document.addEventListener("DOMContentLoaded", add);
}})()"#, host = serde_json::to_string(&host).unwrap(), css = serde_json::to_string(&css).unwrap())
}
// no Windows title bar painted on our borderless windows: tao keeps WS_CAPTION, and Windows' default handling of
// WM_NCACTIVATE / WM_NCPAINT painted a classic "Tauri App" bar over the dock (seen in the 30/11 screen recording at the
// dock window's top-left, clipped to its strip). lParam -1 tells DefWindowProc not to repaint the frame (Chromium does
// the same); WM_NCPAINT is skipped
unsafe extern "system" fn no_frame_paint(h: windows_sys::Win32::Foundation::HWND, msg: u32, wp: usize, lp: isize, _id: usize, _d: usize) -> isize {
    use windows_sys::Win32::UI::WindowsAndMessaging::{WM_NCACTIVATE, WM_NCPAINT};
    match msg {
        WM_NCPAINT => 0,
        // answered here (TRUE: the activation goes ahead): even with lParam -1, DefWindowProc painted the whole classic
        // frame around the notch when a click activated it (30/11 recording + message log: frame up at WM_NCACTIVATE,
        // gone at the next resize)
        WM_NCACTIVATE => 1,
        _ => windows_sys::Win32::UI::Shell::DefSubclassProc(h, msg, wp, lp),
    }
}
fn guard_frame(h: isize) { unsafe { windows_sys::Win32::UI::Shell::SetWindowSubclass(h as _, Some(no_frame_paint), 0xA27F, 0); } }
/// any page of the app (e.g. the sliders' indicator.html) with the bridge
fn page_at<'a>(app: &'a AppHandle, label: &str, url: &str) -> tauri::Result<tauri::WebviewWindowBuilder<'a, tauri::Wry, AppHandle>> {
    let b = WebviewWindowBuilder::new(app, label, WebviewUrl::App(url.into()))
        .initialization_script(SHIM.lock().unwrap().as_str())
        .initialization_script(frame_style()) // runs in every frame on Windows (the _for_all_frames variant ran in none)
        .transparent(true).decorations(false).shadow(false).resizable(false)
        .always_on_top(true).skip_taskbar(true).visible(false);
    // debug builds: DevTools protocol on 127.0.0.1:9339, to check pages without showing or clicking them
    #[cfg(debug_assertions)]
    let b = b.additional_browser_args("--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection --remote-debugging-port=9339");
    // release builds: only when started with ART_CDP_PORT set (a one-off check or settings copy; localhost only)
    #[cfg(not(debug_assertions))]
    let b = match std::env::var("ART_CDP_PORT").ok().and_then(|p| p.parse::<u16>().ok()) {
        Some(p) => b.additional_browser_args(&format!("--remote-debugging-port={p}")),
        None => b,
    };
    Ok(b)
}

fn cursor(app: &AppHandle) -> (f64, f64, f64) {
    let p = app.cursor_position().unwrap_or_default();
    let sc = app.monitor_from_point(p.x, p.y).ok().flatten().map(|m| m.scale_factor()).unwrap_or(1.0);
    (p.x / sc, p.y / sc, sc)
}

// ---- notch ----
fn notch(app: &AppHandle) -> Option<WebviewWindow> { app.get_webview_window("notch") }
fn show_notch(app: &AppHandle) {
    let Some(w) = notch(app) else { return };
    let _ = w.show();
    let _ = w.set_focus();
    let _ = w.emit_to(w.label(), "notch:opened", json!([]));
}
fn toggle_notch(app: &AppHandle) {
    // --edges: the notch slider of the screen under the cursor
    if edges() { if let Some((l, open)) = sliders::notch_here(app) { sliders::place(app, &l, !open) } return }
    match notch(app) { Some(w) if w.is_visible().unwrap_or(false) => { let _ = w.hide(); } _ => show_notch(app) }
}

// ---- dashboard (main.cjs toggleOverlay / pinOverlay / through) ----
struct Through { on: bool, spot: Option<(f64, f64, f64, f64)> }
static THROUGH: Mutex<Through> = Mutex::new(Through { on: false, spot: None });
fn overlay_conf() -> Value {
    std::fs::read_to_string(art_core::dir().join("overlay.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(json!({}))
}
fn pin_overlay(w: &WebviewWindow, on: bool) {
    let _ = w.set_always_on_top(!on);
    if on { if let Ok(h) = w.hwnd() { win::bottom(h.0 as _) } }
}
fn toggle_overlay(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("overlay") { let _ = w.close(); return }
    // the usable area of the screen under the cursor (a reserved dock strip would push a full-size window off the edge)
    let p = app.cursor_position().unwrap_or_default();
    let Some(m) = app.monitor_from_point(p.x, p.y).ok().flatten().or_else(|| app.primary_monitor().ok().flatten()) else { return };
    let (a, sc) = (m.work_area(), m.scale_factor());
    let Ok(b) = page(app, "overlay", "view=overlay") else { return };
    let Ok(w) = b.position(a.position.x as f64 / sc, a.position.y as f64 / sc)
        .inner_size(a.size.width as f64 / sc, a.size.height as f64 / sc).build() else { return };
    *THROUGH.lock().unwrap() = Through { on: false, spot: None };
    let _ = w.show();
    if overlay_conf()["pinned"] == true { pin_overlay(&w, true) } else { let _ = w.set_focus(); }
    let w2 = w.clone();
    // pinned: back behind the windows after a click
    w.on_window_event(move |e| if let tauri::WindowEvent::Focused(false) = e { if overlay_conf()["pinned"] == true { pin_overlay(&w2, true) } });
}

#[tauri::command]
async fn ipc(app: AppHandle, window: WebviewWindow, ch: String, a: Vec<Value>) -> Value {
    if let Some(v) = art_core::dispatch(&ch, &a).await {
        if ch == "accent:set" { let _ = app.emit("accent", json!([art_core::accent()])); } // every page follows
        return v
    }
    if let Some(v) = winsys::dispatch(&ch, &a).await {
        if ch == "taskbar:set" { let _ = app.emit("taskbar:changed", json!([v])); } // docks and the notch's tile
        return v
    }
    if let Some(v) = dock::dispatch(&app, &window, &ch, &a).await { return v }
    if let Some(v) = extra::dispatch(&app, &window, &ch, &a).await { return v }
    if let Some(v) = haview::dispatch(&app, &window, &ch, &a).await { return v }
    if let Some(v) = grab::dispatch(&app, &window, &ch, &a).await { return v }
    let s = |i: usize| a.get(i).and_then(|v| v.as_str()).map(String::from);
    let on = || a.first().and_then(|v| v.as_bool()).unwrap_or(false);
    match ch.as_str() {
        "jarvis:start" => {
            let w = window.clone();
            let emit = move |ev: Value| { let _ = w.emit_to(w.label(), "jarvis:event", [ev]); };
            match art_core::assist::start(emit, s(0), a.get(1).and_then(|v| v.as_bool()).unwrap_or(false), s(2)).await {
                Ok(ok) => json!({ "ok": ok }),
                Err(e) => json!({ "error": e }),
            }
        }
        "jarvis:audio" => {
            let bytes: Vec<u8> = a.first().and_then(|v| v.as_array()).into_iter().flatten().filter_map(|b| b.as_u64().map(|b| b as u8)).collect();
            art_core::assist::audio(&bytes);
            Value::Null
        }
        "jarvis:stop" => { art_core::assist::stop(); Value::Null }
        "notch:open" => {
            let open = a.first() == Some(&json!(true));
            if edges() { sliders::place(&app, window.label(), open) } else if !open { let _ = window.hide(); }
            Value::Null
        }
        // the PC's own player (windows.ps1 media / mediaart / mediactl)
        "ha:local" => winsys::win_cmd("media".into()).await,
        "ha:localArt" => winsys::win_cmd("mediaart".into()).await,
        "ha:localCtl" => if matches!(s(0).as_deref(), Some("play" | "next" | "prev")) { winsys::win_cmd(format!("mediactl {}", s(0).unwrap())).await } else { json!(false) },
        // a link on the clipboard, to a device's remote (or opened on the TV)
        "remote:link" => {
            let clip = tokio::task::spawn_blocking(|| winsys::ps(&["-Command", "Get-Clipboard -Raw"]).output().ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default()).await.unwrap_or_default();
            match art_core::remote::link(&a.first().cloned().unwrap_or(Value::Null), &s(1).unwrap_or_default(), &clip).await {
                Ok(v) => json!({ "ok": true, "value": v }), Err(e) => json!({ "error": e }),
            }
        }
        "notch:height" => {
            let h = a.first().and_then(|v| v.as_f64()).unwrap_or(0.0);
            if edges() { sliders::notch_height(&app, window.label(), h) }
            else if window.label() == "notch" && (160.0..=2000.0).contains(&h) { let _ = window.set_size(tauri::LogicalSize::new(720.0, h.round())); }
            Value::Null
        }
        "notch:inside" => {
            let (x, y, _) = cursor(&app);
            let (Ok(p), Ok(sz), Ok(sc)) = (window.outer_position(), window.outer_size(), window.scale_factor()) else { return json!(false) };
            let (l, t) = (p.x as f64 / sc, p.y as f64 / sc);
            // a dock counts only its visible part (the strip, or the whole window with a stack open)
            let r = sliders::dock_part(window.label()).unwrap_or(sliders::R { x: 0.0, y: 0.0, w: sz.width as f64 / sc, h: sz.height as f64 / sc });
            json!(r.has(x - l, y - t))
        }
        // the side panel's pin: frosted glass while pinned (the panel is made again)
        "panel:pinned" => { if edges() { sliders::panel_pinned(&app, window.label(), on()) } Value::Null }
        "overlay:toggle" => { toggle_overlay(&app); Value::Null }
        "overlay:pin" => {
            if let Some(w) = app.get_webview_window("overlay") { pin_overlay(&w, on()) }
            Value::Null
        }
        "overlay:through" => {
            THROUGH.lock().unwrap().on = on();
            if let Some(w) = app.get_webview_window("overlay") { let _ = w.set_ignore_cursor_events(on()); }
            Value::Null
        }
        "overlay:throughSpot" => {
            let r = &a[0];
            let f = |k: &str| r[k].as_f64().unwrap_or(0.0);
            THROUGH.lock().unwrap().spot = Some((f("x"), f("y"), f("width"), f("height")));
            Value::Null
        }
        // the voice assistant tile: the dashboard closes and the notch opens its talk card
        "overlay:talk" => {
            if let Some(w) = app.get_webview_window("overlay") { let _ = w.close(); }
            let w = if edges() { sliders::notch_here(&app).and_then(|(l, _)| { sliders::place(&app, &l, true); app.get_webview_window(&l) }) }
                else { show_notch(&app); notch(&app) };
            if let Some(w) = w { let _ = w.emit_to(w.label(), "notch:talk", json!([a.first().cloned().unwrap_or(Value::Null), a.get(1).cloned().unwrap_or(Value::Null)])); }
            Value::Null
        }
        // web pages (http/https) or an Obsidian note; HA pages by path inside HA only
        "overlay:openUrl" => {
            let u = s(0).unwrap_or_default();
            let l = u.to_ascii_lowercase();
            if l.starts_with("http://") || l.starts_with("https://") || l.starts_with("obsidian://open?") { let _ = app.opener().open_url(u, None::<&str>); }
            Value::Null
        }
        "overlay:openHa" => {
            let p = s(0).unwrap_or_default();
            let ok = p.starts_with('/') && p.chars().all(|c| c.is_ascii_alphanumeric() || "_-/?=&.".contains(c));
            let url = art_core::ha().url;
            if ok && !url.is_empty() { let _ = app.opener().open_url(format!("{url}{p}"), None::<&str>); }
            Value::Null
        }
        _ => { eprintln!("not ported: {ch}"); Value::Null }
    }
}

mod win {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SetWindowPos, HWND_BOTTOM, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE};
    pub fn bottom(h: windows_sys::Win32::Foundation::HWND) { unsafe { SetWindowPos(h, HWND_BOTTOM, 0, 0, 0, 0, SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE); } }
}

fn main() {
    // no "ghost" windows: when the main thread is busy for a few seconds (an app the dock opens taking the focus),
    // Windows covered our windows with a white "Tauri App" title bar; Chromium/Electron turn ghosting off the same way
    unsafe { windows_sys::Win32::UI::WindowsAndMessaging::DisableProcessWindowsGhosting() }
    // a panic in a background task ends only that task, silently: keep its trace (the dead dock watch, 04/12)
    std::panic::set_hook(Box::new(|p| {
        use std::io::Write;
        let line = format!("{:?} {p}\n", std::time::SystemTime::now());
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(art_core::dir().join("art-desktop.log")) { let _ = f.write_all(line.as_bytes()); }
    }));
    *SHIM.lock().unwrap() = include_str!("shim.js").replace("/*PRELOAD*/", include_str!("../../electron/preload.cjs"));
    tauri::Builder::default()
        // every window: its frame never painted (guard_frame), on the window's own thread
        .on_page_load(|wv, _| { if let Ok(h) = wv.window().hwnd() { let h = h.0 as isize; let _ = wv.app_handle().run_on_main_thread(move || guard_frame(h)); } })
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new()
            .with_shortcuts(["ctrl+alt+t", "ctrl+alt+shift+t"]).expect("shortcut")
            .with_handler(|app, s, ev| if ev.state == ShortcutState::Pressed {
                if s.mods.contains(tauri_plugin_global_shortcut::Modifiers::SHIFT) { toggle_overlay(app) } else { toggle_notch(app) }
            })
            .build())
        .invoke_handler(tauri::generate_handler![ipc])
        .setup(|app| {
            // top-centre of the primary screen, like the Electron notch; hidden until the hotkey
            let m = app.primary_monitor()?.ok_or("no screen")?;
            let (sc, pos, size) = (m.scale_factor(), m.position(), m.size());
            let x = pos.x as f64 / sc + (size.width as f64 / sc - NOTCH.0) / 2.0;
            page(app.handle(), "notch", "view=notch&open=1")?.inner_size(NOTCH.0, NOTCH.1).position(x, pos.y as f64 / sc).build()?;
            EDGES.store(std::env::args().any(|a| a == "--edges"), std::sync::atomic::Ordering::Relaxed);
            if edges() { sliders::layout(app.handle()); sliders::watch(app.handle().clone()); }
            let h0 = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                // the master: merged into overlay.json only when this shell is the main app (side by side, Electron does it)
                if edges() { if let Some(acc) = art_core::overlay::pull(true).await { let _ = h0.emit("accent", json!([acc])); } }
                else { art_core::master_read().await; }
                loop { art_core::check_home().await; tokio::time::sleep(std::time::Duration::from_secs(20)).await }
            });
            // click-through dashboard: it takes clicks only while the cursor is on its click-through button
            let h = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    let t = { let g = THROUGH.lock().unwrap(); g.spot.filter(|_| g.on) };
                    let (Some((x, y, w, hh)), Some(win)) = (t, h.get_webview_window("overlay")) else { continue };
                    let (cx, cy, _) = cursor(&h);
                    let _ = win.set_ignore_cursor_events(!(cx >= x && cx < x + w && cy >= y && cy < y + hh));
                }
            });
            extra::setup(app.handle());
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("A.R.T. Desktop (Tauri) failed")
        .run(|_, e| if let tauri::RunEvent::Exit = e { sliders::release_all(); winsys::stop_helper() });
}
