fn main() {
    // the sliders' hover dash page lives with the Electron files; served from dist like the app's own page
    println!("cargo:rerun-if-changed=../electron/indicator.html");
    if std::path::Path::new("../dist").is_dir() { let _ = std::fs::copy("../electron/indicator.html", "../dist/indicator.html"); }
    tauri_build::build()
}
