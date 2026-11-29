// HA dashboard views (house.json "views": Max, YouTube…) inside a page: the Tauri side of src/HaView.jsx, which
// reports the rect its view takes. Not a child webview of the page's window: a second webview makes that window no
// WebviewWindow any more (tauri: get_webview_window and the ipc command's window argument fail), so the view is its
// own borderless, see-through window owned by the page's window (Windows keeps it just above its owner), kept over
// the rect and hidden with the owner. Same WebView2 profile as the pages (the default data dir): HA's login is kept.
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Mutex;
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

/// per page window: the rect the page wants (CSS px), the HA address shown, where the view is now (screen px)
struct View { rect: Option<[f64; 4]>, url: String, at: Option<[i32; 4]> }
static VIEWS: Mutex<BTreeMap<String, View>> = Mutex::new(BTreeMap::new());
static FOLLOW: std::sync::Once = std::sync::Once::new();

fn ha_label(parent: &str) -> String { format!("{parent}-ha") }

/// the view's screen rect: the page's rect inside its window's client area (clipped to it); None = nothing to show
fn place(p: &WebviewWindow, r: [f64; 4]) -> Option<[i32; 4]> {
    let (pos, size, sc) = (p.inner_position().ok()?, p.inner_size().ok()?, p.scale_factor().ok()?);
    clip((pos.x, pos.y), (size.width as f64, size.height as f64), sc, r)
}
fn clip(pos: (i32, i32), size: (f64, f64), sc: f64, r: [f64; 4]) -> Option<[i32; 4]> {
    let (x0, y0) = ((r[0] * sc).max(0.0), (r[1] * sc).max(0.0));
    let (x1, y1) = (((r[0] + r[2]) * sc).min(size.0), ((r[1] + r[3]) * sc).min(size.1));
    if x1 - x0 < 1.0 || y1 - y0 < 1.0 { return None }
    Some([pos.0 + x0.round() as i32, pos.1 + y0.round() as i32, (x1 - x0).round() as i32, (y1 - y0).round() as i32])
}

// these run when the document is created, before it has a root element: each waits for it, and each fails alone
const SUBFRAME_BG: &str = r#"(() => { if (window.top === window) return;
  // HA's dark card colour under a page embedded in HA (Invidious), from its first paint: a page's own body background
  // still paints over it. (A "has it its own?" check misread Invidious, which turns dark only after loading.)
  const go = () => { const html = document.documentElement; if (!html) return requestAnimationFrame(go);
    html.style.backgroundColor = '#1c1c1c'; html.style.scrollbarWidth = 'none' };
  try { go() } catch (e) {}
})()"#;
const TOP_NO_SCROLLBARS: &str = r#"(() => { if (window.top !== window) return;
  const go = () => { const html = document.documentElement; if (!html) return requestAnimationFrame(go); html.style.scrollbarWidth = 'none' };
  try { go() } catch (e) {}
})()"#;

/// keeps every view over its rect: follows the owner's moves and slides, hides with it, closes with it
fn follow(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            VIEWS.lock().unwrap().retain(|parent, v| {
                let Some(w) = app.get_webview_window(&ha_label(parent)) else { return true }; // still being made
                let Some(p) = app.get_webview_window(parent) else { let _ = w.close(); return false };
                let shown = p.is_visible().unwrap_or(false) && !p.is_minimized().unwrap_or(false);
                let want = v.rect.filter(|_| shown).and_then(|r| place(&p, r));
                if want != v.at { if let Ok(h) = w.hwnd() { win::set(h.0 as _, want) } v.at = want }
                true
            });
        }
    });
}

pub async fn dispatch(app: &AppHandle, window: &WebviewWindow, ch: &str, a: &[Value]) -> Option<Value> {
    match ch {
        // [path, {x, y, width, height}, script run in every HA page]
        "haview:show" => {
            let path = a.first().and_then(|v| v.as_str()).unwrap_or("");
            let base = art_core::ha().url;
            // HA pages by path only, like overlay:openHa
            let ok = path.chars().all(|c| c.is_ascii_alphanumeric() || "_-/?=&.".contains(c));
            let Some(url) = (ok && !base.is_empty()).then(|| format!("{base}/{path}").parse::<tauri::Url>().ok()).flatten() else { return Some(Value::Null) };
            let r = a.get(1).cloned().unwrap_or(Value::Null);
            let f = |k: &str| r[k].as_f64().unwrap_or(0.0);
            let rect = [f("x"), f("y"), f("width"), f("height")];
            let label = ha_label(window.label());
            match app.get_webview_window(&label) {
                Some(w) => {
                    let same = VIEWS.lock().unwrap().get(window.label()).is_some_and(|v| v.url == url.as_str());
                    if !same { let _ = w.navigate(url.clone()); }
                }
                None => {
                    let script = a.get(2).and_then(|v| v.as_str()).unwrap_or("");
                    let b = WebviewWindowBuilder::new(app, &label, WebviewUrl::External(url.clone()))
                        // here an initialization script runs in every frame (initialization_script_for_all_frames ran in
                        // none): the frame part darkens a page embedded in HA (Invidious) that has no background of its own,
                        // the top part hides HA's window scrollbars (::-webkit-scrollbar doesn't reach the root scroller here)
                        .initialization_script(format!("{SUBFRAME_BG};
{TOP_NO_SCROLLBARS};
try {{ {script} }} catch (e) {{}}"))
                        .transparent(true).decorations(false).shadow(false).resizable(false)
                        .skip_taskbar(true).visible(false).focused(false);
                    // the same browser args as main.rs page_at: WebView2 shares one profile only between equal arguments
                    #[cfg(debug_assertions)]
                    let b = b.additional_browser_args("--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection --remote-debugging-port=9339");
                    let Ok(b) = b.owner(window) else { return Some(Value::Null) };
                    if let Err(e) = b.build() { eprintln!("haview: {e}"); return Some(Value::Null) }
                }
            }
            let mut g = VIEWS.lock().unwrap();
            let v = g.entry(window.label().to_string()).or_insert(View { rect: None, url: String::new(), at: None });
            v.rect = Some(rect);
            v.url = url.to_string();
            drop(g);
            let app = app.clone();
            FOLLOW.call_once(move || follow(app));
            Some(Value::Null)
        }
        "haview:hide" => {
            if let Some(v) = VIEWS.lock().unwrap().get_mut(window.label()) { v.rect = None }
            Some(Value::Null)
        }
        _ => None,
    }
}

mod win {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SetWindowPos, ShowWindow, SWP_NOACTIVATE, SWP_NOZORDER, SWP_SHOWWINDOW, SW_HIDE};
    /// shown at a screen rect without taking the focus (the notch keeps its keyboard), or hidden
    pub fn set(h: windows_sys::Win32::Foundation::HWND, at: Option<[i32; 4]>) {
        unsafe {
            match at {
                Some([x, y, w, hh]) => { SetWindowPos(h, std::ptr::null_mut(), x, y, w, hh, SWP_NOACTIVATE | SWP_NOZORDER | SWP_SHOWWINDOW); }
                None => { ShowWindow(h, SW_HIDE); }
            }
        }
    }
}

#[test]
fn clips_to_the_window() {
    assert_eq!(clip((100, 0), (1080.0, 840.0), 1.5, [10.0, 20.0, 300.0, 200.0]), Some([115, 30, 450, 300]));
    assert_eq!(clip((0, 0), (720.0, 560.0), 1.0, [600.0, -10.0, 300.0, 100.0]), Some([600, 0, 120, 90]));
    assert_eq!(clip((0, 0), (720.0, 560.0), 1.0, [0.0, 0.0, 0.0, 0.0]), None); // a hidden tab
}
