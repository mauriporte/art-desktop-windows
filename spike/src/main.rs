// Go/no-go spike: transparent + click-through + always-on-top + never takes focus, on WebView2.
// Prints the window's extended styles and the foreground window before/after, then exits after 20 s.
use tauri::Manager;
use windows_sys::Win32::{Foundation::HWND, UI::WindowsAndMessaging::*};

fn main() {
    tauri::Builder::default()
        .setup(|app| {
            let fg_before = unsafe { GetForegroundWindow() } as usize;
            let w = app.get_webview_window("spike").unwrap();
            w.set_ignore_cursor_events(true)?;
            let hwnd = w.hwnd()?.0 as HWND;
            unsafe {
                // never activates on click or show: WS_EX_NOACTIVATE (tool windows like the notch need this)
                let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex | WS_EX_NOACTIVATE as isize);
            }
            let hwnd_u = hwnd as usize;
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(3));
                let hwnd = hwnd_u as HWND;
                let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
                let fg_after = unsafe { GetForegroundWindow() } as usize;
                let under = unsafe { WindowFromPoint(windows_sys::Win32::Foundation::POINT { x: 120, y: 100 }) } as usize;
                println!("hwnd={hwnd_u:#x} exstyle={ex:#x} layered={} transparent={} topmost={} noactivate={} toolwindow={}",
                    ex & WS_EX_LAYERED != 0, ex & WS_EX_TRANSPARENT != 0, ex & WS_EX_TOPMOST != 0,
                    ex & WS_EX_NOACTIVATE != 0, ex & WS_EX_TOOLWINDOW != 0);
                println!("foreground before={fg_before:#x} after={fg_after:#x} stole_focus={}", fg_after == hwnd_u);
                println!("window_at(120,100)={under:#x} click_through={}", under != hwnd_u);
                std::thread::sleep(std::time::Duration::from_secs(17));
                std::process::exit(0);
            });
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("spike failed");
}
