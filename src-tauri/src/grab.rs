// The screen grabber and Circle to Ask (grab.cjs), same channels and JSON: grab:start captures every screen (GDI), then
// a frozen full-screen overlay per screen (?view=grab-select) picks a region; the cut opens the editor (grab-edit) or,
// in 'ask' mode, the ask window (grab-ask); grab:copy / save / pin / close; ask:run asks Ollama, Claude (the CLI) or
// Gemini (HA's AI Task) about the picture, the answer back as 'ask:chunk' events.
use base64::Engine;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::os::windows::process::CommandExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager, WebviewWindow};

const NO_WINDOW: u32 = 0x0800_0000;
struct Shot { label: String, sc: f64, work: (f64, f64, f64, f64), w: usize, h: usize, px: Vec<u8> }
static SHOTS: Mutex<Vec<Shot>> = Mutex::new(Vec::new());
static MODE: Mutex<&'static str> = Mutex::new("grab");
static DATA: Mutex<Option<HashMap<String, Value>>> = Mutex::new(None); // label -> win.grab
static NEXT: AtomicU64 = AtomicU64::new(0);
static ASKS: Mutex<Option<HashMap<String, Arc<AtomicBool>>>> = Mutex::new(None); // label -> stop

fn set_data(label: &str, v: Value) { DATA.lock().unwrap().get_or_insert_with(HashMap::new).insert(label.into(), v); }
fn b64() -> base64::engine::GeneralPurpose { base64::engine::general_purpose::STANDARD }

mod gdi {
    use windows_sys::Win32::Graphics::Gdi::*;
    use windows_sys::Win32::System::DataExchange::*;
    use windows_sys::Win32::System::Memory::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_SHOWNOACTIVATE};
    use windows_sys::Win32::Foundation::GlobalFree;
    const CF_DIB: u32 = 8;
    /// a part of the virtual screen in physical pixels, as top-down RGBA
    pub fn capture(x: i32, y: i32, w: i32, h: i32) -> Option<Vec<u8>> {
        unsafe {
            let sdc = GetDC(std::ptr::null_mut());
            let mdc = CreateCompatibleDC(sdc);
            let bmp = CreateCompatibleBitmap(sdc, w, h);
            let old = SelectObject(mdc, bmp);
            let ok = BitBlt(mdc, 0, 0, w, h, sdc, x, y, SRCCOPY | CAPTUREBLT) != 0;
            SelectObject(mdc, old);
            let mut bi: BITMAPINFO = std::mem::zeroed();
            bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            (bi.bmiHeader.biWidth, bi.bmiHeader.biHeight, bi.bmiHeader.biPlanes, bi.bmiHeader.biBitCount) = (w, -h, 1, 32);
            let mut px = vec![0u8; w as usize * h as usize * 4];
            let n = GetDIBits(mdc, bmp, 0, h as u32, px.as_mut_ptr() as _, &mut bi, DIB_RGB_COLORS);
            DeleteObject(bmp);
            DeleteDC(mdc);
            ReleaseDC(std::ptr::null_mut(), sdc);
            if !ok || n == 0 { return None }
            for p in px.chunks_exact_mut(4) { p.swap(0, 2); p[3] = 255 }
            Some(px)
        }
    }
    pub fn clipboard_dib(d: &[u8]) -> bool {
        unsafe {
            // another app may hold the clipboard for a moment
            if !(0..10).any(|_| OpenClipboard(std::ptr::null_mut()) != 0 || { std::thread::sleep(std::time::Duration::from_millis(30)); false }) { return false }
            let h = GlobalAlloc(GMEM_MOVEABLE, d.len());
            let p = if h.is_null() { std::ptr::null_mut() } else { GlobalLock(h) as *mut u8 };
            let ok = !p.is_null() && {
                std::ptr::copy_nonoverlapping(d.as_ptr(), p, d.len());
                GlobalUnlock(h);
                EmptyClipboard();
                !SetClipboardData(CF_DIB, h).is_null() // on success the clipboard owns it
            };
            if !ok && !h.is_null() { GlobalFree(h); }
            CloseClipboard();
            ok
        }
    }
    pub fn show_inactive(h: isize) { unsafe { ShowWindow(h as _, SW_SHOWNOACTIVATE); } }
}

/// RGBA as a bottom-up 32-bit CF_DIB
fn dib(w: usize, h: usize, px: &[u8]) -> Vec<u8> {
    let mut d = Vec::with_capacity(40 + w * h * 4);
    for v in [40u32, w as u32, h as u32] { d.extend(v.to_le_bytes()) }
    d.extend(1u16.to_le_bytes()); d.extend(32u16.to_le_bytes());
    for v in [0u32, (w * h * 4) as u32, 0, 0, 0, 0] { d.extend(v.to_le_bytes()) }
    for row in px.chunks_exact(w * 4).rev() { for p in row.chunks_exact(4) { d.extend([p[2], p[1], p[0], p[3]]) } }
    d
}
fn png_bytes(w: usize, h: usize, px: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    { let mut e = png::Encoder::new(&mut out, w as u32, h as u32); e.set_color(png::ColorType::Rgba); e.set_depth(png::BitDepth::Eight);
      e.set_compression(png::Compression::Fast); e.write_header().ok()?.write_image_data(px).ok()?; }
    Some(out)
}
fn png_url(w: usize, h: usize, px: &[u8]) -> String {
    png_bytes(w, h, px).map(|b| format!("data:image/png;base64,{}", b64().encode(b))).unwrap_or_default()
}
/// a data URL's PNG bytes
fn url_png(url: &str) -> Option<Vec<u8>> { b64().decode(url.split_once("base64,")?.1.trim()).ok() }
/// PNG bytes as (width, height, RGBA)
fn decode(b: &[u8]) -> Option<(usize, usize, Vec<u8>)> {
    let mut d = png::Decoder::new(std::io::Cursor::new(b));
    d.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut r = d.read_info().ok()?;
    let mut buf = vec![0u8; r.output_buffer_size()?];
    let f = r.next_frame(&mut buf).ok()?;
    let (w, h) = (f.width as usize, f.height as usize);
    let px: Vec<u8> = match f.color_type {
        png::ColorType::Rgba => buf[..w * h * 4].to_vec(),
        png::ColorType::Rgb => buf[..w * h * 3].chunks_exact(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect(),
        png::ColorType::GrayscaleAlpha => buf[..w * h * 2].chunks_exact(2).flat_map(|p| [p[0], p[0], p[0], p[1]]).collect(),
        _ => buf[..w * h].iter().flat_map(|&g| [g, g, g, 255]).collect(),
    };
    Some((w, h, px))
}
/// grab:pick's {x, y, w, h} in the overlay's points to a pixel rect of the shot (Electron's rounding, kept inside it)
fn cut_rect(r: &Value, k: f64, w: usize, h: usize) -> Option<(usize, usize, usize, usize)> {
    let f = |n: &str| r[n].as_f64();
    let x = ((f("x")? * k).round().max(0.0) as usize).min(w.checked_sub(1)?);
    let y = ((f("y")? * k).round().max(0.0) as usize).min(h.checked_sub(1)?);
    let cw = ((f("w")? * k).round().max(1.0) as usize).min(w - x);
    let ch = ((f("h")? * k).round().max(1.0) as usize).min(h - y);
    Some((x, y, cw, ch))
}
fn crop(px: &[u8], w: usize, (x, y, cw, ch): (usize, usize, usize, usize)) -> Vec<u8> {
    (y..y + ch).flat_map(|r| px[(r * w + x) * 4..(r * w + x + cw) * 4].iter().copied()).collect()
}
/// "2026-11-30 12.34.56" (UTC, as Electron's toISOString)
fn stamp(secs: u64) -> String {
    let (days, s) = ((secs / 86400) as i64, secs % 86400);
    // civil from days (H. Hinnant)
    let z = days + 719468;
    let (era, doe) = (z.div_euclid(146097), z.rem_euclid(146097));
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02} {:02}.{:02}.{:02}", s / 3600, s / 60 % 60, s % 60)
}
/// complete Ollama stream lines out of the buffer
fn lines(buf: &mut Vec<u8>) -> Vec<String> {
    let Some(i) = buf.iter().rposition(|&b| b == b'\n') else { return vec![] };
    let rest = buf.split_off(i + 1);
    let done = std::mem::replace(buf, rest);
    String::from_utf8_lossy(&done).lines().filter(|l| !l.trim().is_empty()).map(String::from).collect()
}

fn hwnd(w: &WebviewWindow) -> Option<isize> { w.hwnd().ok().map(|h| h.0 as isize) }
fn logical(r: tauri::PhysicalRect<i32, u32>, sc: f64) -> (f64, f64, f64, f64) {
    (r.position.x as f64 / sc, r.position.y as f64 / sc, r.size.width as f64 / sc, r.size.height as f64 / sc)
}
fn on_close(w: &WebviewWindow) {
    let l = w.label().to_string();
    w.on_window_event(move |e| if let tauri::WindowEvent::Destroyed = e {
        if let Some(m) = DATA.lock().unwrap().as_mut() { m.remove(&l); }
        if let Some(s) = ASKS.lock().unwrap().as_mut().and_then(|m| m.remove(&l)) { s.store(true, Relaxed) }
    });
}
type B<'a> = tauri::WebviewWindowBuilder<'a, tauri::Wry, AppHandle>;
/// a grab window (editor, ask, pin): opaque, its picture in grab:data, shown and focused
fn open(app: &AppHandle, kind: &str, image: String, (x, y, w, h): (f64, f64, f64, f64), more: impl FnOnce(B) -> B) {
    let label = format!("{kind}-{}", NEXT.fetch_add(1, Relaxed));
    set_data(&label, json!({ "image": image }));
    let Ok(b) = crate::page(app, &label, &format!("view={kind}")) else { return };
    let b = b.position(x, y).inner_size(w, h).transparent(false).background_color(tauri::window::Color(5, 5, 5, 255));
    if let Ok(w) = more(b).build() { on_close(&w); let _ = w.show(); let _ = w.set_focus(); }
}

async fn start(app: &AppHandle, how: &'static str) {
    {
        let mut s = SHOTS.lock().unwrap();
        s.retain(|x| app.get_webview_window(&x.label).is_some()); // an overlay closed some other way
        if !s.is_empty() { return }
    }
    *MODE.lock().unwrap() = how;
    // our windows step aside for the capture and come back right after (main.cjs hideNotch); the dashboard, widgets
    // and grab windows stay, as in Electron
    let shown: Vec<WebviewWindow> = app.webview_windows().into_values()
        .filter(|w| !["grab-", "overlay", "widget-"].iter().any(|p| w.label().starts_with(p)) && w.is_visible().unwrap_or(false)).collect();
    for w in &shown { let _ = w.hide(); }
    tokio::time::sleep(Duration::from_millis(250)).await;
    let mons = app.available_monitors().unwrap_or_default();
    let rects: Vec<(i32, i32, i32, i32)> = mons.iter().map(|m| (m.position().x, m.position().y, m.size().width as i32, m.size().height as i32)).collect();
    let caps = tokio::task::spawn_blocking(move || rects.into_iter().map(|(x, y, w, h)| gdi::capture(x, y, w, h)).collect::<Vec<_>>()).await.unwrap_or_default();
    let hs: Vec<isize> = shown.iter().filter_map(hwnd).collect();
    let _ = app.run_on_main_thread(move || for h in hs { gdi::show_inactive(h) });
    let own = std::process::id() as u64;
    let wins: Vec<Value> = crate::winsys::win_cmd("rects".into()).await.as_array().cloned().unwrap_or_default()
        .into_iter().filter(|r| r["pid"].as_u64() != Some(own)).collect();
    for (i, (m, px)) in mons.iter().zip(caps).enumerate() {
        let (sc, p, sz) = (m.scale_factor(), *m.position(), *m.size());
        let (w, h) = (sz.width as usize, sz.height as usize);
        let px = px.unwrap_or_default();
        // the windows on this screen, in its own points, front to back (rects are physical pixels)
        let f = |r: &Value, k: &str| r[k].as_f64().unwrap_or(0.0);
        let (bx, by, bw, bh) = (p.x as f64, p.y as f64, w as f64, h as f64);
        let mine: Vec<Value> = wins.iter().filter(|r| f(r, "x") < bx + bw && f(r, "x") + f(r, "w") > bx && f(r, "y") < by + bh && f(r, "y") + f(r, "h") > by)
            .map(|r| json!({ "x": (f(r, "x") - bx) / sc, "y": (f(r, "y") - by) / sc, "w": f(r, "w") / sc, "h": f(r, "h") / sc, "title": r["title"] })).collect();
        let image = if px.is_empty() { String::new() } else { let px = px.clone(); tokio::task::spawn_blocking(move || png_url(w, h, &px)).await.unwrap_or_default() };
        let label = format!("grab-select-{i}-{}", NEXT.fetch_add(1, Relaxed));
        set_data(&label, json!({ "image": image, "rects": mine, "scale": sc, "mode": how }));
        let Ok(b) = crate::page(app, &label, "view=grab-select") else { continue };
        let Ok(win) = b.position(bx / sc, by / sc).inner_size(bw / sc, bh / sc).build() else { continue };
        let _ = win.set_position(p);
        let _ = win.set_size(sz);
        on_close(&win);
        let _ = win.show();
        let _ = win.set_focus();
        SHOTS.lock().unwrap().push(Shot { label, sc, work: logical(m.work_area().clone(), sc), w, h, px });
    }
}

fn pick(app: &AppHandle, from: &str, r: &Value) {
    let all = std::mem::take(&mut *SHOTS.lock().unwrap());
    for s in &all { if let Some(w) = app.get_webview_window(&s.label) { let _ = w.destroy(); } }
    let Some(s) = all.into_iter().find(|s| s.label == from) else { return };
    if r.is_null() || s.px.is_empty() { return }
    let Some(c) = cut_rect(r, s.sc, s.w, s.h) else { return };
    let image = png_url(c.2, c.3, &crop(&s.px, s.w, c));
    let (wx, wy, ww, wh) = s.work;
    if *MODE.lock().unwrap() == "ask" {
        let (w, h) = (460.0, 560.0);
        open(app, "grab-ask", image, (wx + ww - w - 40.0, wy + 40.0, w, h), |b| b.title("A.R.T. Ask").min_inner_size(300.0, 300.0))
    } else {
        // the editor, sized to the picture (at most most of the screen), on that screen
        let w = (c.2 as f64 + 40.0).max(640.0).min(ww - 80.0);
        // the toolbar wraps on a narrow window (every button stays reachable): room for its rows above a tiny picture
        let h = (c.3 as f64 + 120.0).max(260.0).min(wh - 80.0);
        open(app, "grab-edit", image, ((wx + (ww - w) / 2.0).round(), (wy + (wh - h) / 2.0).round(), w, h),
            |b| b.title("A.R.T. Grab").always_on_top(false).skip_taskbar(false).resizable(true).min_inner_size(360.0, 240.0))
    }
}

fn pin(app: &AppHandle, from: &WebviewWindow, url: &str) {
    let Some((sw, sh)) = url_png(url).and_then(|b| decode(&b)).map(|(w, h, _)| (w as f64, h as f64)) else { return };
    let p = from.outer_position().ok().map(|p| (p.x as f64, p.y as f64)).or_else(|| app.cursor_position().ok().map(|p| (p.x, p.y))).unwrap_or_default();
    let Some(m) = app.monitor_from_point(p.0, p.1).ok().flatten().or_else(|| app.primary_monitor().ok().flatten()) else { return };
    let (dx, dy, dw, dh) = logical(m.work_area().clone(), m.scale_factor());
    let k = 1f64.min(dw * 0.5 / sw).min(dh * 0.5 / sh);
    // shortcut: Tauri has no setAspectRatio, so a resized pin can stretch; add a WM_SIZING hook if that bothers
    open(app, "grab-pin", url.into(), (dx + 40.0, dy + 40.0, (sw * k).round(), (sh * k).round()), |b| b.resizable(true).maximizable(false).shadow(true).min_inner_size(32.0, 32.0))
}

fn save(url: &str) -> Value {
    let Some(png) = url_png(url) else { return Value::Null };
    let dir = dirs::picture_dir().unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join("Pictures")).join("Screenshots");
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let p = dir.join(format!("ART {}.png", stamp(secs)));
    if std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&p, png)).is_err() { return Value::Null }
    let _ = std::process::Command::new("explorer.exe").raw_arg(format!("/select,\"{}\"", p.display())).spawn();
    json!(p.to_string_lossy())
}

// ---- Circle to Ask ----
fn claude(png: Vec<u8>, question: String, stop: Arc<AtomicBool>) -> Result<String, String> {
    let dir = art_core::dir().join("ask");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let file = dir.join("circled.png");
    std::fs::write(&file, png).map_err(|e| e.to_string())?;
    let exe = dirs::home_dir().unwrap_or_default().join(".local").join("bin").join("claude.exe");
    let cli = if exe.exists() { exe.into_os_string() } else { "claude".into() };
    let prompt = format!("Read the image file circled.png in the current folder (a part of my screen I circled), then answer my question about it. \
Answer directly, in my question's language, without mentioning the file.\nQuestion: {question}");
    let run = || -> Result<String, String> {
        let mut c = std::process::Command::new(&cli).args(["-p", &prompt, "--output-format", "json", "--tools", "Read", "--allowedTools", "Read",
            "--strict-mcp-config", "--setting-sources", "project", "--no-session-persistence", "--model", "sonnet"])
            .current_dir(&dir).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null())
            .creation_flags(NO_WINDOW).spawn().map_err(|e| e.to_string())?;
        let mut so = c.stdout.take().unwrap();
        let reader = std::thread::spawn(move || { let mut s = String::new(); let _ = std::io::Read::read_to_string(&mut so, &mut s); s });
        let t0 = Instant::now();
        let status = loop {
            if let Ok(Some(st)) = c.try_wait() { break Some(st) }
            if stop.load(Relaxed) || t0.elapsed() > Duration::from_secs(180) { let _ = c.kill(); let _ = c.wait(); break None }
            std::thread::sleep(Duration::from_millis(100));
        };
        let out = reader.join().unwrap_or_default();
        let j: Value = serde_json::from_str(&out).unwrap_or(json!({}));
        if let (Some(r), false) = (j["result"].as_str().filter(|r| !r.is_empty()), j["is_error"] == true) { return Ok(r.trim().into()) }
        if stop.load(Relaxed) { return Err("stopped".into()) }
        let why = j["result"].as_str().filter(|s| !s.is_empty()).or(j["subtype"].as_str()).map(String::from)
            .unwrap_or_else(|| if status.is_none() { "timed out".into() } else { "no answer".into() });
        Err(why.chars().take(200).collect())
    };
    let r = run();
    let _ = std::fs::remove_file(&file); // the screen picture doesn't stay on disk
    r
}

async fn gemini(png: Vec<u8>, question: String) -> Result<String, String> {
    let h = art_core::ha();
    if h.url.is_empty() || h.token.is_empty() { return Err("No HA token yet".into()) }
    let ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let form = reqwest::multipart::Form::new().text("media_content_id", "media-source://media_source/local/.")
        .part("file", reqwest::multipart::Part::bytes(png).file_name(format!("art-ask-{ms}.png")).mime_str("image/png").map_err(|e| e.to_string())?);
    let c = reqwest::Client::new();
    let up = c.post(format!("{}/api/media_source/local_source/upload", h.url)).bearer_auth(&h.token).multipart(form)
        .timeout(Duration::from_secs(20)).send().await.map_err(|e| e.to_string())?;
    if !up.status().is_success() { return Err(format!("HA upload {}", up.status().as_u16())) }
    let id = up.json::<Value>().await.map_err(|e| e.to_string())?["media_content_id"].clone();
    let body = json!({ "task_name": "A.R.T. Circle to Ask", "entity_id": "ai_task.google_ai_task", "instructions": question,
        "attachments": [{ "media_content_id": id, "media_content_type": "image/png" }] });
    let r = c.post(format!("{}/api/services/ai_task/generate_data?return_response", h.url)).bearer_auth(&h.token).json(&body)
        .timeout(Duration::from_secs(90)).send().await;
    tauri::async_runtime::spawn(async move { let _ = art_core::ha_more::ws(json!({ "type": "media_source/local_source/remove", "media_content_id": id })).await; });
    let r = r.map_err(|e| e.to_string())?;
    if !r.status().is_success() { let st = r.status().as_u16(); return Err(format!("HA {st}: {}", r.text().await.unwrap_or_default().chars().take(160).collect::<String>())) }
    let d = r.json::<Value>().await.map_err(|e| e.to_string())?["service_response"]["data"].clone();
    Ok(match d { Value::String(s) => s, Value::Null => String::new(), v => v.to_string() })
}

async fn ollama(image: &str, question: &str, model: &str, stop: &AtomicBool, say: impl Fn(String)) -> Result<(), String> {
    let Some(base) = art_core::house()["ollama"].as_str().filter(|s| !s.is_empty()).map(String::from) else { return Err("No Ollama address in house.json (\"ollama\")".into()) };
    let img = image.split_once("base64,").map(|x| x.1).unwrap_or(image);
    let body = json!({ "model": model, "stream": true, "think": false, "messages": [{ "role": "user", "content": question, "images": [img] }] });
    let mut r = reqwest::Client::new().post(format!("{}/api/chat", base.trim_end_matches('/'))).json(&body).send().await
        .map_err(|e| if e.is_connect() { "Ollama is not running on this PC".to_string() } else { e.to_string() })?;
    if !r.status().is_success() { let st = r.status().as_u16(); return Err(format!("Ollama {st}: {}", r.text().await.unwrap_or_default().chars().take(200).collect::<String>())) }
    let mut buf = Vec::new();
    loop {
        if stop.load(Relaxed) { return Err("stopped".into()) }
        match tokio::time::timeout(Duration::from_millis(250), r.chunk()).await {
            Err(_) => continue, // nothing yet: look at the stop flag again
            Ok(Ok(Some(b))) => buf.extend_from_slice(&b),
            Ok(Ok(None)) => return Ok(()),
            Ok(Err(e)) => return Err(e.to_string()),
        }
        for l in lines(&mut buf) {
            let j: Value = serde_json::from_str(&l).map_err(|e| e.to_string())?;
            if let Some(t) = j["message"]["content"].as_str().filter(|t| !t.is_empty()) { say(t.into()) }
        }
    }
}

async fn ask(window: &WebviewWindow, a: &[Value]) -> Value {
    let s = |i: usize| a.get(i).map(|v| if let Value::String(s) = v { s.clone() } else { v.to_string() }).unwrap_or_default();
    let (image, model) = (s(0), s(2));
    let question: String = s(1).chars().take(2000).collect();
    if !["qwen3.5:4b", "huihui_ai/qwen3.5-abliterated:9b", "claude", "gemini"].contains(&model.as_str()) { return json!({ "error": "unknown model" }) }
    let label = window.label().to_string();
    let stop = Arc::new(AtomicBool::new(false));
    if let Some(old) = ASKS.lock().unwrap().get_or_insert_with(HashMap::new).insert(label.clone(), stop.clone()) { old.store(true, Relaxed) }
    let w = window.clone();
    let say = move |t: String| { let _ = w.emit_to(w.label(), "ask:chunk", json!([t])); };
    let png = url_png(&image).unwrap_or_default();
    let r = match model.as_str() {
        "gemini" => gemini(png, question).await.map(&say),
        "claude" => { let st = stop.clone(); tokio::task::spawn_blocking(move || claude(png, question, st)).await.unwrap_or(Err("failed".into())).map(&say) }
        _ => ollama(&image, &question, &model, &stop, &say).await,
    };
    { let mut g = ASKS.lock().unwrap(); if let Some(m) = g.as_mut() { if m.get(&label).is_some_and(|x| Arc::ptr_eq(x, &stop)) { m.remove(&label); } } }
    match r { Ok(()) => json!({ "ok": true }), Err(_) if stop.load(Relaxed) => json!({ "error": "stopped" }), Err(e) => json!({ "error": e }) }
}

pub async fn dispatch(app: &AppHandle, window: &WebviewWindow, ch: &str, a: &[Value]) -> Option<Value> {
    let url = || a.first().and_then(|v| v.as_str()).unwrap_or("").to_string();
    Some(match ch {
        "grab:start" => { start(app, if a.first().and_then(|v| v.as_str()) == Some("ask") { "ask" } else { "grab" }).await; Value::Null }
        "grab:data" => DATA.lock().unwrap().as_ref().and_then(|m| m.get(window.label()).cloned()).unwrap_or(Value::Null),
        "grab:pick" => { pick(app, window.label(), a.first().unwrap_or(&Value::Null)); Value::Null }
        "grab:copy" => {
            let u = url();
            let ok = tokio::task::spawn_blocking(move || url_png(&u).and_then(|b| decode(&b)).is_some_and(|(w, h, px)| gdi::clipboard_dib(&dib(w, h, &px)))).await.unwrap_or(false);
            json!(ok)
        }
        "grab:save" => { let u = url(); tokio::task::spawn_blocking(move || save(&u)).await.unwrap_or(Value::Null) }
        "grab:pin" => { pin(app, window, &url()); Value::Null }
        "grab:close" => { let _ = window.close(); Value::Null }
        "ask:run" => ask(window, a).await,
        "ask:stop" => { if let Some(s) = ASKS.lock().unwrap().as_ref().and_then(|m| m.get(window.label())) { s.store(true, Relaxed) } Value::Null }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cut_math() {
        // 150 % scale: points to pixels, Electron's rounding
        assert_eq!(cut_rect(&json!({ "x": 10, "y": 20.3, "w": 100, "h": 50 }), 1.5, 3840, 2160), Some((15, 30, 150, 75)));
        // a zero-size pick still cuts one pixel; a cut past the edge stays inside the shot
        assert_eq!(cut_rect(&json!({ "x": 0, "y": 0, "w": 0, "h": 0 }), 1.0, 10, 10), Some((0, 0, 1, 1)));
        assert_eq!(cut_rect(&json!({ "x": 8, "y": -3, "w": 50, "h": 50 }), 1.0, 10, 10), Some((8, 0, 2, 10)));
        assert_eq!(cut_rect(&json!({ "x": 1 }), 1.0, 10, 10), None);
        let px: Vec<u8> = (0..4 * 3 * 4).map(|i| i as u8).collect(); // 4x3
        assert_eq!(crop(&px, 4, (1, 1, 2, 1)), (20..28).collect::<Vec<u8>>());
    }
    #[test]
    fn png_dib_roundtrip() {
        let px = vec![1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255]; // 2x2
        assert_eq!(decode(&png_bytes(2, 2, &px).unwrap()), Some((2, 2, px.clone())));
        let url = png_url(2, 2, &px);
        assert_eq!(url_png(&url).and_then(|b| decode(&b)).map(|d| d.2), Some(px.clone()));
        let d = dib(2, 2, &px);
        assert_eq!(d.len(), 40 + 16);
        assert_eq!(&d[40..44], &[9, 8, 7, 255]); // bottom-up BGRA: the last row first
    }
    #[test]
    fn save_stamp() {
        assert_eq!(stamp(0), "1970-01-01 00.00.00");
        assert_eq!(stamp(1_796_041_496), "2026-11-30 12.24.56");
        assert_eq!(stamp(951_782_400), "2000-02-29 00.00.00");
    }
    #[test]
    fn stream_lines() {
        let mut b = b"{\"a\":1}\n\n{\"b\":".to_vec();
        assert_eq!(lines(&mut b), vec!["{\"a\":1}".to_string()]);
        assert_eq!(b, b"{\"b\":".to_vec());
        assert!(lines(&mut b).is_empty());
    }
}
