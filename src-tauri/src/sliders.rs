// The auto-hiding glass windows of main.cjs (createSlider / bounds / place / the cursor watch): the notch at the top of
// every screen, the side panel on the rightmost screen's right edge, the Spotify slide-in on the leftmost's left edge and
// a dock per screen on its dock.json edge. Hidden, each sits fully off its edge; a click-through window with a short
// accent dash (indicator.html) marks the hot spot, and the cursor touching that spot opens the slider.
// Only with --edges: while the Electron app is the default it owns the screen edges.
use crate::winsys::{dock_conf, save_dock_conf, win_cmd};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::Mutex;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, WebviewWindow};

const CORNER: f64 = 12.0;
const DOCK_THICK: f64 = 280.0;
const DOCK_STEP: f64 = 60.0;
const STACK_GRID: f64 = 420.0;
const SPOTIFY_H: f64 = 470.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct R { pub x: f64, pub y: f64, pub w: f64, pub h: f64 }
impl R { pub fn has(&self, x: f64, y: f64) -> bool { x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h } }

// hot_id: the indicator's HWND, kept so its space reservation can be released after the window is gone
pub struct Slider { pub kind: &'static str, pub label: String, pub hot: String, pub hot_id: isize, pub screen: R, pub sc: f64, pub edge: String, pub open: bool, pub wide: bool }
pub static SLIDERS: Mutex<Vec<Slider>> = Mutex::new(Vec::new());
// a panic while it was held must not stop the cursor watch and the re-layout for good (docks gone after a screen switch, 04/12)
fn sl() -> std::sync::MutexGuard<'static, Vec<Slider>> { SLIDERS.lock().unwrap_or_else(|e| e.into_inner()) }
static NEXT: AtomicUsize = AtomicUsize::new(0); // window labels are never reused (a destroyed one may still be closing)
static EXTRA: AtomicUsize = AtomicUsize::new(0); // open apps that aren't pinned (main.cjs extraApps)

// along the dock's edge: every pinned app + its own pins + open unpinned apps + the stacks + trash and the 5 tools (main.cjs dock size)
fn dock_items() -> f64 {
    let pins = dirs::data_dir().map(|d| d.join("Microsoft\\Internet Explorer\\Quick Launch\\User Pinned\\TaskBar"));
    let lnk = pins.and_then(|p| std::fs::read_dir(p).ok()).map(|d| d.flatten().filter(|f| f.path().extension().is_some_and(|e| e.eq_ignore_ascii_case("lnk"))).count()).unwrap_or(0);
    let c = dock_conf();
    let own = c["_pins"].as_array().map_or(0, |a| a.len());
    let stacks = std::fs::read_to_string(art_core::dir().join("stacks.json")).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_array().map(|a| a.len())).unwrap_or(4);
    (lnk + own + EXTRA.load(Relaxed) + stacks + 7) as f64
}

/// size of the window and of its hot spot (main.cjs KINDS); (w, h, len) and (hot w, hot h, hot x?, bottom, corner)
fn size(kind: &str, b: R, edge: &str) -> ((f64, f64, f64), (f64, f64, Option<f64>, bool, bool)) {
    match kind {
        "notch" => ((720.0, 560.0, 0.0), (120.0, 6.0, None, false, false)),
        "panel" => ((380.0, b.h, 0.0), (CORNER, CORNER, None, false, true)),
        "spotify" => ((280.0, SPOTIFY_H, 0.0), (CORNER, CORNER, None, false, true)),
        _ => {
            let side = edge == "left" || edge == "right";
            let along = (if side { b.h } else { b.w }) - 40.0;
            let len = ((dock_items()) * DOCK_STEP + 80.0).min(along);
            let thick = DOCK_THICK + STACK_GRID;
            let s = if side { (thick, len.max(480.0), len) } else { (len.max(560.0), thick, len) };
            let hot = match edge { "top" => ((b.w / 2.0).round() - 90.0, 4.0, Some(b.x), false, false),
                "left" | "right" => (4.0, b.h - CORNER * 4.0, None, true, false), _ => (b.w - CORNER * 8.0, 4.0, None, false, false) };
            (s, hot)
        }
    }
}

/// where the window sits open and closed, and its hot spot (main.cjs bounds())
pub fn bounds(kind: &str, b: R, edge: &str) -> (R, R, R) {
    let ((w, h, _), (hw, hh, hx, bottom, corner)) = size(kind, b, edge);
    let (cx, cy) = ((b.x + (b.w - w) / 2.0).round(), (b.y + (b.h - h) / 2.0).round());
    let hx = hx.unwrap_or_else(|| (b.x + (b.w - hw) / 2.0).round());
    let hy = if corner { b.y } else if bottom { b.y + b.h - hh } else { (b.y + (b.h - hh) / 2.0).round() };
    let r = |x, y| R { x, y, w, h };
    match edge {
        "top" => (r(cx, b.y), r(cx, b.y - h - 60.0), R { x: hx, y: b.y, w: hw, h: hh }),
        "bottom" => (r(cx, b.y + b.h - h), r(cx, b.y + b.h + 60.0), R { x: hx, y: b.y + b.h - hh, w: hw, h: hh }),
        "left" => { let top = if kind == "spotify" { b.y } else { cy }; (r(b.x, top), r(b.x - w - 60.0, top), R { x: b.x, y: hy, w: hw, h: hh }) }
        _ => { let top = if kind == "panel" { b.y } else { cy }; (r(b.x + b.w - w, top), r(b.x + b.w + 60.0, top), R { x: b.x + b.w - hw, y: hy, w: hw, h: hh }) }
    }
}

/// the dock's visible, clickable part inside its window (main.cjs dockShape): the icons' strip, the full depth while
/// the cursor is on it (wide, for the magnify wave), or the whole window while a stack is open
pub fn dock_shape(edge: &str, (w, h, len): (f64, f64, f64), thick: Option<f64>, wide: bool, expanded: bool) -> R {
    if expanded { return R { x: 0.0, y: 0.0, w, h } }
    let off = ((w.max(h) - len) / 2.0).round();
    let t = match thick.filter(|t| *t > 0.0) { Some(t) if !wide => t, _ => DOCK_THICK };
    match edge {
        "left" => R { x: 0.0, y: off, w: t, h: len },
        "right" => R { x: w - t, y: off, w: t, h: len },
        "top" => R { x: off, y: 0.0, w: len, h: t },
        _ => R { x: off, y: h - t, w: len, h: t },
    }
}
fn shape_of(s: &Slider) -> R {
    let st = crate::dock::state(&s.label);
    dock_shape(&s.edge, size(s.kind, s.screen, &s.edge).0, st.thick, s.wide, st.expanded)
}
/// a dock's visible part relative to its window (notch:inside counts only that); None for the other sliders
pub fn dock_part(label: &str) -> Option<R> { sl().iter().find(|s| s.label == label && s.kind == "dock").map(shape_of) }

mod win {
    use windows_sys::Win32::Graphics::Gdi::{CreateRectRgn, SetWindowRgn};
    use windows_sys::Win32::UI::WindowsAndMessaging::{SetWindowPos, HWND_TOP, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE};
    // the system owns the region after SetWindowRgn: not deleted here
    pub fn region(h: isize, (l, t, r, b): (i32, i32, i32, i32)) { unsafe { SetWindowRgn(h as _, CreateRectRgn(l, t, r, b), 1); } }
    pub fn raise(h: isize, topmost: bool) { unsafe { SetWindowPos(h as _, if topmost { HWND_TOPMOST } else { HWND_TOP }, 0, 0, 0, 0, SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE); } }
}
fn hwnd(w: &WebviewWindow) -> Option<isize> { w.hwnd().ok().map(|h| h.0 as isize) }
fn hwnd_of(app: &AppHandle, label: &str) -> Option<isize> { app.get_webview_window(label).as_ref().and_then(hwnd) }
/// window region in physical pixels (logical × the screen's scale), relative to the window
fn phys(r: R, sc: f64) -> (i32, i32, i32, i32) {
    let p = |v: f64| (v * sc).round() as i32;
    (p(r.x), p(r.y), p(r.x + r.w), p(r.y + r.h))
}
fn set_shape(app: &AppHandle, label: &str, r: R, sc: f64) {
    if let Some(h) = hwnd_of(app, label) { let _ = app.run_on_main_thread(move || win::region(h, phys(r, sc))); }
}
/// shown without taking the focus (Electron's showInactive): tao's show() activates the window (SW_SHOW), and an
/// activated borderless window gets its "Tauri App" title bar painted by Windows (seen on every dock press, 30/11)
fn show_inactive(app: &AppHandle, label: &str) {
    if let Some(h) = hwnd_of(app, label) {
        let _ = app.run_on_main_thread(move || unsafe { windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow(h as _, windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNOACTIVATE); });
    }
}
fn raise(app: &AppHandle, label: &str, topmost: bool) {
    if let Some(h) = hwnd_of(app, label) { let _ = app.run_on_main_thread(move || win::raise(h, topmost)); }
}

fn key(b: R) -> String { format!("{},{}", b.x, b.y) }
// "Always on top" (the dock's menu, per screen, on unless turned off)
fn on_top(b: R) -> bool { dock_conf()["_onTop"][key(b)] != false }

// physical pixels: a logical position is converted with the scale of the screen the window is on now, which is wrong
// across screens of different scales (the 250% TV as primary next to a 100% HP, 04/12); R is in its own screen's DIP
fn set(app: &AppHandle, label: &str, r: R, sc: f64) {
    if let Some(w) = app.get_webview_window(label) {
        let _ = w.set_position(tauri::PhysicalPosition::new((r.x * sc).round() as i32, (r.y * sc).round() as i32));
        let _ = w.set_size(tauri::PhysicalSize::new((r.w * sc).round() as u32, (r.h * sc).round() as u32));
        // crossing onto a screen of another scale, Windows rescales and shifts the window once: put it back
        let _ = w.set_position(tauri::PhysicalPosition::new((r.x * sc).round() as i32, (r.y * sc).round() as i32));
        let _ = w.set_size(tauri::PhysicalSize::new((r.w * sc).round() as u32, (r.h * sc).round() as u32));
    }
}
// the notch's height for its tab's tiles (Notch.jsx notch:height, main.cjs w.fit), per notch window
static FIT: Mutex<Vec<(String, f64)>> = Mutex::new(Vec::new());
fn fit_of(label: &str) -> Option<f64> { FIT.lock().unwrap().iter().find(|(l, _)| l == label).map(|(_, h)| *h) }
/// the open and closed rects at height h, still hanging from the same edge
pub fn fit_notch(o: &mut R, c: &mut R, screen: R, edge: &str, h: f64) {
    o.h = h; c.h = h;
    if edge == "bottom" { o.y = screen.y + screen.h - h } else { c.y = screen.y - h - 60.0 }
}
/// notch:height: 160-560; applied at once while the notch is open
pub fn notch_height(app: &AppHandle, label: &str, h: f64) {
    if !(160.0..=2000.0).contains(&h) { return } // up to the screen (Notch.jsx caps it there)
    let h = h.round();
    { let mut f = FIT.lock().unwrap(); if f.iter().any(|(l, v)| l == label && *v == h) { return } f.retain(|(l, _)| l != label); f.push((label.to_string(), h)); }
    let open = sl().iter().any(|s| s.label == label && s.kind == "notch" && s.open);
    if open { place(app, label, true) }
}
/// opens or closes a slider (main.cjs place()); open = the window on screen, the dash hidden
pub fn place(app: &AppHandle, label: &str, open: bool) {
    let mut all = sl();
    let Some(s) = all.iter_mut().find(|s| s.label == label || s.hot == label) else { return };
    s.open = open;
    let (mut o, mut c, hot) = bounds(s.kind, s.screen, &s.edge);
    if s.kind == "notch" { if let Some(h) = fit_of(&s.label) { fit_notch(&mut o, &mut c, s.screen, &s.edge, h) } }
    set(app, &s.hot, hot, s.sc);
    if s.kind == "dock" { set_shape(app, &s.label, shape_of(s), s.sc) }
    set(app, &s.label, if open { o } else { c }, s.sc);
    if let Some(h) = app.get_webview_window(&s.hot) { if open { let _ = h.hide(); } else { show_inactive(app, &s.hot) } }
    show_inactive(app, &s.label);
    if open { if let Some(w) = app.get_webview_window(&s.label) { let _ = w.emit_to(w.label(), "notch:opened", json!([])); } }
    // a dock that isn't always on top still comes up front when it opens
    if open && s.kind == "dock" && !on_top(s.screen) { raise(app, &s.label, false) }
}
fn is_open(label: &str) -> bool { sl().iter().any(|s| s.label == label && s.open) }
fn docks() -> Vec<String> { sl().iter().filter(|s| s.kind == "dock").map(|s| s.label.clone()).collect() }
/// every dock placed again with its new size (main.cjs refreshDocks / extraApps)
pub fn refresh(app: &AppHandle) { for l in docks() { place(app, &l, is_open(&l)) } }
/// the number of open unpinned apps the docks make room for; a change resizes every dock
pub fn set_extra(app: &AppHandle, n: usize) { if EXTRA.swap(n, Relaxed) != n { refresh(app) } }

// the display's monitor id (MONITOR\<EDID maker+model>\…) for a screen name like \.\DISPLAY1
fn monitor_id(name: &str) -> String {
    use windows_sys::Win32::Graphics::Gdi::{EnumDisplayDevicesW, DISPLAY_DEVICEW};
    let n: Vec<u16> = name.encode_utf16().chain([0]).collect();
    // every monitor of the adapter is listed under each of its outputs (the TV first here): the active one is this screen's
    for i in 0.. {
        let mut d: DISPLAY_DEVICEW = unsafe { std::mem::zeroed() };
        d.cb = std::mem::size_of::<DISPLAY_DEVICEW>() as u32;
        if unsafe { EnumDisplayDevicesW(n.as_ptr(), i, &mut d, 0) } == 0 { break }
        if d.StateFlags & 1 != 0 { return String::from_utf16_lossy(&d.DeviceID).trim_end_matches('\0').to_string() }
    }
    String::new()
}
// screens never used (dock.json "_skipScreens": parts of a monitor id, e.g. a TV Windows switches on for a moment)
fn skipped(name: &str) -> bool {
    let c = dock_conf();
    let Some(list) = c["_skipScreens"].as_array().filter(|l| !l.is_empty()) else { return false };
    let id = monitor_id(name);
    list.iter().filter_map(|v| v.as_str()).any(|p| !p.is_empty() && id.contains(p))
}
fn screens(app: &AppHandle) -> Vec<(R, f64)> {
    app.available_monitors().unwrap_or_default().iter().filter(|m| !m.name().is_some_and(|n| skipped(n))).map(|m| {
        let sc = m.scale_factor();
        (R { x: m.position().x as f64 / sc, y: m.position().y as f64 / sc, w: m.size().width as f64 / sc, h: m.size().height as f64 / sc }, sc)
    }).collect()
}
// dock edge per screen from dock.json keyed "x,y"; default left on the leftmost screen, right on the others
fn default_edge(b: R, all: &[R]) -> &'static str { if all.iter().all(|o| b.x <= o.x) { "left" } else { "right" } }
fn dock_edge(b: R, all: &[R]) -> String {
    dock_conf()[key(b)].as_str().map(String::from).unwrap_or_else(|| default_edge(b, all).into())
}

fn create(app: &AppHandle, kind: &'static str, screen: R, sc: f64, edge: &str) -> tauri::Result<String> {
    let label = format!("{kind}-{}", NEXT.fetch_add(1, Relaxed));
    let hot = format!("hot-{label}");
    let (_, closed, h) = bounds(kind, screen, edge);
    let mut b = crate::page(app, &label, &format!("view={kind}&edge={edge}&screen={}", key(screen)))?
        .position(closed.x, closed.y).inner_size(closed.w, closed.h).focusable(kind != "dock");
    if kind == "dock" && !on_top(screen) { b = b.always_on_top(false) }
    // the side panel is frosted glass while pinned; an effect can't be switched on a live window (panel_pinned recreates it)
    if kind == "panel" && dock_conf()["_panelPinned"] == true { b = b.effects(tauri::window::EffectsBuilder::new().effect(tauri::window::Effect::Acrylic).build()) }
    let win = b.build()?;
    set(app, &label, closed, sc);
    let corner = if kind == "panel" { "tr" } else if kind == "spotify" { "tl" } else { "" };
    let q = format!("indicator.html?edge={edge}&kind={kind}&corner={corner}&r={},{},{},{}", h.x, h.y, h.w, h.h);
    let w = crate::page_at(app, &hot, &q)?.position(h.x, h.y).inner_size(h.w.max(1.0), h.h.max(1.0)).focusable(false).build()?;
    set(app, &hot, h, sc);
    let _ = w.set_ignore_cursor_events(true);
    show_inactive(app, &hot);
    let s = Slider { kind, label: label.clone(), hot, hot_id: hwnd(&w).unwrap_or(0), screen, sc, edge: edge.into(), open: false, wide: false };
    if kind == "dock" { if let Some(h) = hwnd(&win) { let r = phys(shape_of(&s), sc); let _ = app.run_on_main_thread(move || win::region(h, r)); } }
    sl().push(s);
    Ok(label)
}
fn add(app: &AppHandle, kind: &'static str, s: R, sc: f64, edge: &str) -> Option<String> {
    create(app, kind, s, sc, edge).map_err(|e| eprintln!("{kind}: {e}")).ok()
}
fn later(app: &AppHandle, ms: u64, f: impl FnOnce(&AppHandle) + Send + 'static) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move { tokio::time::sleep(Duration::from_millis(ms)).await; f(&app) });
}

/// the notch on every screen, the panel on the rightmost, a dock per screen, Spotify on the leftmost (main.cjs layout()).
/// Called again when the screens change: the new windows are made first, then the old ones go
pub fn layout(app: &AppHandle) {
    let old = std::mem::take(&mut *sl());
    let all = screens(app);
    let rs: Vec<R> = all.iter().map(|s| s.0).collect();
    for (s, sc) in &all { add(app, "notch", *s, *sc, "top"); }
    if let Some((r, sc)) = all.iter().copied().reduce(|a, b| if b.0.x + b.0.w > a.0.x + a.0.w { b } else { a }) { add(app, "panel", r, sc, "right"); }
    for (s, sc) in &all {
        let e = dock_edge(*s, &rs);
        if e == "off" { continue }
        // a single screen left (the HDMI switch gave the others away, 04/12): both side docks on it
        if all.len() == 1 && (e == "left" || e == "right") { for e in ["left", "right"] { add(app, "dock", *s, *sc, e); } } else { add(app, "dock", *s, *sc, &e); }
    }
    if let Some((l, sc)) = all.iter().copied().reduce(|a, b| if b.0.x < a.0.x { b } else { a }) { add(app, "spotify", l, sc, "left"); }
    let new_docks = docks();
    later(app, 1500, move |app| for l in new_docks { reserve(app, &l) }); // once the windows exist
    for s in old { drop_windows(app, s) }
}

// ---- reserved strips: Windows keeps a dock's strip free (maximized windows stop at its edge); the reservation
// belongs to the dock's indicator window, which is always there (windows.ps1 appbar / appbaroff)
/// windows.ps1's appbar command for a dock: edge 0 left, 1 top, 2 right, 3 bottom; the strip in physical pixels
fn appbar(id: isize, edge: &str, b: R, sc: f64, thick: Option<f64>) -> String {
    let t = thick.unwrap_or(DOCK_THICK); // what the icons really take (the page reports it)
    let (n, r) = match edge {
        "left" => (0, [b.x, b.y, b.x + t, b.y + b.h]),
        "top" => (1, [b.x, b.y, b.x + b.w, b.y + t]),
        "right" => (2, [b.x + b.w - t, b.y, b.x + b.w, b.y + b.h]),
        _ => (3, [b.x, b.y + b.h - t, b.x + b.w, b.y + b.h]),
    };
    format!("appbar {id} {n} {}", r.map(|v| (v * sc).round().to_string()).join(" "))
}
// Explorer lays the taskbar out again when a reserved strip changes, which shows it: hidden again if it's switched off
fn rehide_taskbar() {
    tauri::async_runtime::spawn(async {
        for _ in 0..17 { // 200 ms .. 5 s, as main.cjs (Explorer can show it seconds later)
            tokio::time::sleep(Duration::from_millis(300)).await;
            if dock_conf()["_hideTaskbar"] == true { win_cmd("tbhide".into()).await; }
        }
    });
}
fn release(id: isize) {
    if id == 0 { return }
    tauri::async_runtime::spawn(async move { win_cmd(format!("appbaroff {id}")).await; rehide_taskbar() });
}
/// reserves or releases a dock's strip as dock.json "_reserve" says for its screen (main.cjs reserveDock)
pub fn reserve(app: &AppHandle, label: &str) {
    let Some((id, edge, b, sc)) = sl().iter().find(|s| s.label == label && s.kind == "dock").map(|s| (s.hot_id, s.edge.clone(), s.screen, s.sc)) else { return };
    if id == 0 { return }
    if dock_conf()["_reserve"][key(b)] != true { return release(id) }
    let cmd = appbar(id, &edge, b, sc, crate::dock::state(label).thick);
    let (app, label) = (app.clone(), label.to_string());
    tauri::async_runtime::spawn(async move {
        win_cmd(cmd).await;
        rehide_taskbar();
        // Windows moves windows out of a newly reserved strip, this dock included: put it back on its edge
        tokio::time::sleep(Duration::from_millis(300)).await;
        place(&app, &label, is_open(&label));
    });
}
/// re-shapes a dock after the page reported its icons' real thickness (dock:thick)
pub fn reshape(app: &AppHandle, label: &str) {
    let v = sl().iter().find(|s| s.label == label && s.kind == "dock").map(|s| (shape_of(s), s.sc));
    if let Some((r, sc)) = v { set_shape(app, label, r, sc) }
}

fn drop_windows(app: &AppHandle, s: Slider) {
    if s.kind == "dock" { release(s.hot_id) }
    for l in [&s.label, &s.hot] { if let Some(w) = app.get_webview_window(l) { let _ = w.destroy(); } }
}
fn remove(app: &AppHandle, label: &str) -> Option<(R, f64, String)> {
    let s = { let mut all = sl(); let i = all.iter().position(|s| s.label == label)?; all.remove(i) };
    let r = (s.screen, s.sc, s.edge.clone());
    drop_windows(app, s);
    Some(r)
}
/// a dock moved to another edge of its screen, or turned off there (the menu has already saved it)
/// (menu clicks run on the main thread; windows are built off it, as in an async command)
pub fn move_dock(app: &AppHandle, label: &str, edge: &'static str) {
    let Some((b, sc, _)) = remove(app, label) else { return };
    if edge == "off" { return }
    later(app, 0, move |app| if let Some(l) = add(app, "dock", b, sc, edge) { later(app, 800, move |app| reserve(app, &l)) });
}
/// a screen's dock back on its default edge, like a first start (the menu has already removed its "off")
pub fn dock_on(app: &AppHandle, screen_key: &str) {
    let all = screens(app);
    let rs: Vec<R> = all.iter().map(|s| s.0).collect();
    let Some((b, sc)) = all.iter().copied().find(|(b, _)| key(*b) == screen_key) else { return };
    let edge = dock_edge(b, &rs);
    later(app, 0, move |app| if let Some(l) = add(app, "dock", b, sc, &edge) { later(app, 800, move |app| reserve(app, &l)) });
}
/// panel:pinned: saved as dock.json "_panelPinned"; the panel is made again (acrylic while pinned, see-through otherwise)
pub fn panel_pinned(app: &AppHandle, label: &str, on: bool) {
    let mut c = dock_conf();
    if !sl().iter().any(|s| s.label == label && s.kind == "panel") || (c["_panelPinned"] == true) == on { return }
    c["_panelPinned"] = json!(on);
    save_dock_conf(&c);
    if let Some((b, sc, edge)) = remove(app, label) { add(app, "panel", b, sc, &edge); }
}
/// the notch slider on the screen under the cursor, and whether it is open
pub fn notch_here(app: &AppHandle) -> Option<(String, bool)> {
    let (x, y, _) = crate::cursor(app);
    sl().iter().find(|s| s.kind == "notch" && s.screen.has(x, y)).map(|s| (s.label.clone(), s.open))
}
/// releases every dock's strip, synchronously (the app is quitting)
pub fn release_all() {
    let ids: Vec<isize> = sl().iter().filter(|s| s.kind == "dock" && s.hot_id != 0).map(|s| s.hot_id).collect();
    for id in ids { tauri::async_runtime::block_on(win_cmd(format!("appbaroff {id}"))); }
}

/// the screens as one string: a change of it (not of a work area, which a reservation changes) lays everything out again
pub fn screens_shape(ms: &[(String, i32, i32, u32, u32, f64)]) -> String {
    ms.iter().map(|(n, x, y, w, h, sc)| format!("{n}@{x},{y} {w}x{h} {sc}")).collect::<Vec<_>>().join(";")
}
fn shape_now(app: &AppHandle) -> String {
    let ms: Vec<_> = app.available_monitors().unwrap_or_default().iter()
        .map(|m| (m.name().cloned().unwrap_or_default(), m.position().x, m.position().y, m.size().width, m.size().height, m.scale_factor())).collect();
    screens_shape(&ms)
}
/// lay out again once the screens have settled on a new shape (unchanged across two polls, 1.5 s apart)
fn settled(applied: &str, prev: &str, now: &str) -> bool { !now.is_empty() && now != applied && now == prev }

/// cursor watch: a closed slider opens when the cursor is inside its hot spot; an open dock goes full depth while the
/// cursor is on its icons. Also: the dashes back on top every 2 s, and a new layout when the screens change
pub fn watch(app: AppHandle) {
    let a = app.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let (x, y, _) = crate::cursor(&a);
            let mut shapes = vec![];
            let hit = {
                let mut all = sl();
                for s in all.iter_mut().filter(|s| s.kind == "dock" && s.open && !crate::dock::state(&s.label).expanded) {
                    let (o, r) = (bounds(s.kind, s.screen, &s.edge).0, shape_of(s));
                    let wide = R { x: o.x + r.x, y: o.y + r.y, ..r }.has(x, y);
                    if wide != s.wide { s.wide = wide; shapes.push((s.label.clone(), shape_of(s), s.sc)) }
                }
                all.iter().find(|s| !s.open && bounds(s.kind, s.screen, &s.edge).2.has(x, y)).map(|s| s.label.clone())
            };
            for (l, r, sc) in shapes { set_shape(&a, &l, r, sc) }
            if let Some(l) = hit { place(&a, &l, true) }
        }
    });
    // other always-on-top windows (taskbar, full-screen apps, flyouts) can end up above the dashes: put them back on top
    let a = app.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let hots: Vec<String> = sl().iter().filter(|s| !s.open).map(|s| s.hot.clone()).collect();
            for h in hots {
                if let Some(w) = a.get_webview_window(&h) { let _ = w.set_always_on_top(true); }
                raise(&a, &h, true);
            }
        }
    });
    tauri::async_runtime::spawn(async move {
        let mut applied = shape_now(&app);
        let mut prev = applied.clone();
        loop {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let now = shape_now(&app);
            if settled(&applied, &prev, &now) { applied = now.clone(); layout(&app) }
            prev = now;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    const S: R = R { x: 0.0, y: 0.0, w: 1920.0, h: 1080.0 };
    #[test]
    fn notch_top_centre() {
        let (o, c, h) = bounds("notch", S, "top");
        assert_eq!((o.x, o.y, o.w, o.h), (600.0, 0.0, 720.0, 560.0));
        assert_eq!(c.y, -620.0);
        assert_eq!((h.x, h.y, h.w, h.h), (900.0, 0.0, 120.0, 6.0));
    }
    #[test]
    fn panel_right_corner() {
        let (o, c, h) = bounds("panel", S, "right");
        assert_eq!((o.x, o.y, o.h), (1540.0, 0.0, 1080.0));
        assert_eq!(c.x, 1980.0);
        assert_eq!((h.x, h.y, h.w), (1908.0, 0.0, CORNER));
        assert!(h.has(1915.0, 5.0) && !h.has(1900.0, 5.0));
    }
    #[test]
    fn spotify_hangs_from_top_left() {
        let (o, _, h) = bounds("spotify", S, "left");
        assert_eq!((o.x, o.y, h.x, h.y), (0.0, 0.0, 0.0, 0.0));
    }
    #[test]
    fn notch_fits_its_tiles() {
        let scr = R { x: 0.0, y: 0.0, w: 1920.0, h: 1080.0 };
        let (mut o, mut c) = (R { x: 600.0, y: 0.0, w: 720.0, h: 560.0 }, R { x: 600.0, y: -620.0, w: 720.0, h: 560.0 });
        fit_notch(&mut o, &mut c, scr, "top", 300.0);
        assert_eq!((o.y, o.h, c.y, c.h), (0.0, 300.0, -360.0, 300.0));
    }
    #[test]
    fn dock_shape_strip_wide_expanded() {
        let s = (700.0, 1000.0, 800.0); // a side dock: thick 700, long 1000, icons along 800
        assert_eq!(dock_shape("left", s, Some(90.0), false, false), R { x: 0.0, y: 100.0, w: 90.0, h: 800.0 });
        assert_eq!(dock_shape("right", s, Some(90.0), false, false), R { x: 610.0, y: 100.0, w: 90.0, h: 800.0 });
        assert_eq!(dock_shape("left", s, Some(90.0), true, false).w, DOCK_THICK); // the cursor on it: full depth
        assert_eq!(dock_shape("left", s, None, false, false).w, DOCK_THICK); // thickness not reported yet
        assert_eq!(dock_shape("left", s, Some(0.0), false, false).w, DOCK_THICK);
        assert_eq!(dock_shape("left", s, Some(90.0), false, true), R { x: 0.0, y: 0.0, w: 700.0, h: 1000.0 });
        let b = (1000.0, 700.0, 800.0);
        assert_eq!(dock_shape("bottom", b, Some(90.0), false, false), R { x: 100.0, y: 610.0, w: 800.0, h: 90.0 });
        assert_eq!(dock_shape("top", b, Some(90.0), false, false), R { x: 100.0, y: 0.0, w: 800.0, h: 90.0 });
        assert_eq!(phys(R { x: 0.0, y: 100.0, w: 90.0, h: 800.0 }, 1.5), (0, 150, 135, 1350));
    }
    #[test]
    fn appbar_strip_in_pixels() {
        let b = R { x: 1920.0, y: 0.0, w: 1280.0, h: 720.0 };
        assert_eq!(appbar(42, "right", b, 1.5, Some(100.0)), "appbar 42 2 4650 0 4800 1080");
        assert_eq!(appbar(42, "left", S, 1.0, None), "appbar 42 0 0 0 280 1080");
        assert_eq!(appbar(42, "bottom", S, 1.0, Some(90.0)), "appbar 42 3 0 990 1920 1080");
    }
    #[test]
    fn edge_defaults() {
        let r = R { x: 1920.0, ..S };
        let all = [S, r];
        assert_eq!(default_edge(S, &all), "left");
        assert_eq!(default_edge(r, &all), "right");
        assert_eq!(default_edge(S, &[S]), "left");
        assert_eq!(key(r), "1920,0");
    }
    #[test]
    fn relayout_only_on_settled_screen_change() {
        let one = screens_shape(&[("A".into(), 0, 0, 1920, 1080, 1.0)]);
        let two = screens_shape(&[("A".into(), 0, 0, 1920, 1080, 1.0), ("B".into(), 1920, 0, 2560, 1440, 1.25)]);
        assert_eq!(two, "A@0,0 1920x1080 1;B@1920,0 2560x1440 1.25");
        assert_ne!(one, screens_shape(&[("A".into(), 0, 0, 1920, 1080, 1.5)])); // a new scale counts
        assert!(!settled(&one, &one, &one)); // nothing changed
        assert!(!settled(&one, &one, &two)); // just changed: wait for it to settle
        assert!(settled(&one, &two, &two));
        assert!(!settled(&one, &two, "")); // no screens at all (switching): keep the windows
    }
}
