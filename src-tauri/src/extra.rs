// The rest of main.cjs's channels, same JSON: the notch's Claude tab (claude.cjs: transcripts + the hook listener on
// 127.0.0.1:8797, held permission requests, replies through the one-shot relay), the clipboard history (memory only),
// the Ideas tab (ideas.cjs), notes:open, overlay:openApp, the desktop widgets (widgets.json + widget:menu) and the Joint
// Remote receiver (receiver.cjs, port 8733 + announce.ps1). The listeners and the widgets start only with --edges: side
// by side, Electron owns those ports and windows.
// grab:* and ask:* live in grab.rs, the HA views (Max, YouTube) in haview.rs.
use crate::winsys::{ps, script, win_cmd};
use base64::Engine;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager, WebviewWindow};
use tauri_plugin_opener::OpenerExt;

static APP: OnceLock<AppHandle> = OnceLock::new();
fn now_ms() -> f64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as f64).unwrap_or(0.0) }
fn home() -> PathBuf { dirs::home_dir().unwrap_or_default() }
fn truthy(v: &Value) -> bool {
    match v { Value::Null => false, Value::Bool(b) => *b, Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0), Value::String(s) => !s.is_empty(), _ => true }
}
/// JS String(v) for the values these files hold
fn js_string(v: &Value) -> String {
    match v { Value::Null => "undefined".into(), Value::String(s) => s.clone(), Value::Array(a) => a.iter().map(|x| if x.is_null() { String::new() } else { js_string(x) }).collect::<Vec<_>>().join(","), x => x.to_string() }
}
fn cut(s: &str, n: usize) -> String { s.chars().take(n).collect() }
fn put(o: &mut Map<String, Value>, k: &str, v: &Value) { if !v.is_null() { o.insert(k.into(), v.clone()); } } // JS drops undefined keys
fn wrap(r: Result<Value, String>) -> Value { match r { Ok(v) => json!({ "ok": true, "value": v }), Err(e) => json!({ "error": e }) } }
/// encodeURIComponent
fn enc(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}
/// decodeURIComponent (None where JS throws)
fn dec(s: &str) -> Option<String> {
    let (b, mut out, mut i) = (s.as_bytes(), vec![], 0);
    while i < b.len() {
        if b[i] == b'%' { out.push(u8::from_str_radix(s.get(i + 1..i + 3)?, 16).ok()?); i += 3 } else { out.push(b[i]); i += 1 }
    }
    String::from_utf8(out).ok()
}
/// path.resolve(p) inside path.resolve(root) (component-wise; `strict`: not the root itself)
fn inside(p: &str, root: &str, strict: bool) -> bool {
    let (Ok(p), Ok(r)) = (std::path::absolute(p), std::path::absolute(root)) else { return false };
    p.starts_with(&r) && !(strict && p == r)
}
fn ideas_conf() -> (String, String) {
    let c = art_core::house()["ideas"].clone();
    (c["vault"].as_str().unwrap_or("").into(), c["folder"].as_str().unwrap_or("").into())
}

// ---- a tiny HTTP/1.1 reader for the two listeners (one request per connection, Content-Length bodies)
struct Req { method: String, path: String, headers: HashMap<String, String>, body: String, peer: String }
fn read_req(s: &mut TcpStream, max_body: usize) -> Result<Req, u16> {
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    let (mut buf, mut tmp) = (Vec::new(), [0u8; 4096]);
    let end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") { break i }
        if buf.len() > 65536 { return Err(431) }
        let n = s.read(&mut tmp).map_err(|_| 400u16)?;
        if n == 0 { return Err(400) }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..end]).to_string();
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let (method, path) = (first.next().unwrap_or("").to_string(), first.next().unwrap_or("").to_string());
    let headers: HashMap<String, String> = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
    // shortcut: no chunked bodies (Claude's hook script and Joint Remote both send Content-Length); add if a client needs it
    let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    if len > max_body { return Err(413) }
    let mut body = buf[end + 4..].to_vec();
    while body.len() < len { let n = s.read(&mut tmp).map_err(|_| 400u16)?; if n == 0 { break } body.extend_from_slice(&tmp[..n]) }
    body.truncate(len);
    let peer = s.peer_addr().map(|a| a.ip().to_string()).unwrap_or_default();
    Ok(Req { method, path, headers, body: String::from_utf8_lossy(&body).into(), peer })
}
fn respond(s: &mut TcpStream, status: u16, body: &str) {
    let _ = s.set_nonblocking(false);
    let _ = write!(s, "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        if status == 200 { "OK" } else { "Error" }, body.len());
    let _ = s.flush();
}
fn serve(addr: &str, f: fn(TcpStream)) {
    let Ok(l) = TcpListener::bind(addr) else { eprintln!("port taken: {addr}"); return }; // like Electron: the feature just stays empty
    std::thread::spawn(move || for s in l.incoming().flatten() { std::thread::spawn(move || f(s)); });
}

// ================= Claude tab (claude.cjs) =================
struct Pending { session: String, tool: Value, input: Value, cwd: Value, at: f64, res: TcpStream }
#[derive(Default)]
struct Claude { sessions: Map<String, Value>, pending: BTreeMap<u64, Pending>, seq: u64 }
static CLAUDE: Mutex<Option<Claude>> = Mutex::new(None);
fn claude<R>(f: impl FnOnce(&mut Claude) -> R) -> R { f(CLAUDE.lock().unwrap().get_or_insert_with(Claude::default)) }
const RECENT: f64 = 12.0 * 3600e3;

fn claude_changed() {
    let n = claude(|c| c.pending.len());
    if let Some(app) = APP.get() { let _ = app.emit("claude:changed", json!([])); let _ = app.emit("claude:pending", json!([n])); }
}
fn tail(file: &Path) -> Option<String> {
    let mut f = std::fs::File::open(file).ok()?;
    let size = f.metadata().ok()?.len();
    let n = size.min(400_000);
    std::io::Seek::seek(&mut f, std::io::SeekFrom::Start(size - n)).ok()?;
    let mut b = vec![0; n as usize];
    f.read_exact(&mut b).ok()?;
    Some(String::from_utf8_lossy(&b).into())
}
/// the JSON string right after `"key":` in a raw line
fn str_after(line: &str, key: &str) -> Option<String> {
    let i = line.find(key)? + key.len() - 1; // at the value's opening quote
    serde_json::Deserializer::from_str(&line[i..]).into_iter::<String>().next()?.ok()
}
fn base(p: &str) -> String { Path::new(p).file_name().map(|s| s.to_string_lossy().into()).unwrap_or_default() }
/// a session's name: its title from the transcript (as the Claude app shows it), else its folder
fn title(transcript: &Value, cwd: &Value) -> String {
    if let Some(t) = transcript.as_str().and_then(|t| tail(Path::new(t))) {
        let lines: Vec<&str> = t.split('\n').rev().collect();
        if let Some(s) = lines.iter().find_map(|l| str_after(l, "\"customTitle\":\"")) { return s }
        if let Some(s) = lines.iter().find_map(|l| str_after(l, "\"type\":\"summary\",\"summary\":\"")) { return s }
    }
    let b = base(cwd.as_str().unwrap_or(""));
    if b.is_empty() { "Claude".into() } else { b }
}
fn touch(c: &mut Claude, e: &Value, state: &str, message: Option<Value>) {
    let id = js_string(&e["session_id"]);
    let mut s = c.sessions.get(&id).cloned().unwrap_or_else(|| { let mut o = Map::new(); o.insert("id".into(), json!(id)); put(&mut o, "cwd", &e["cwd"]); Value::Object(o) });
    if !truthy(&s["name"]) || state == "working" { s["name"] = json!(title(&e["transcript_path"], &e["cwd"])) }
    s["state"] = json!(state);
    if let Some(m) = message.filter(|m| !m.is_null()) { s["message"] = m }
    s["at"] = json!(now_ms());
    c.sessions.insert(id, s);
}
/// a session moved on: any request still open for it was answered somewhere else
fn settle(c: &mut Claude, session: &str) {
    let ids: Vec<u64> = c.pending.iter().filter(|(_, p)| p.session == session).map(|(k, _)| *k).collect();
    for k in ids { if let Some(mut p) = c.pending.remove(&k) { respond(&mut p.res, 200, "{}") } }
}
fn hook(mut s: TcpStream) {
    let r = match read_req(&mut s, 10 << 20) { Ok(r) => r, Err(code) => return respond(&mut s, code, "") };
    if r.method != "POST" || r.path != "/hook" { return respond(&mut s, 404, "") }
    let Ok(e) = serde_json::from_str::<Value>(&r.body) else { return respond(&mut s, 200, "{}") };
    let sid = js_string(&e["session_id"]);
    let ev = e["hook_event_name"].as_str().unwrap_or("");
    let done = claude(|c| {
        match ev {
            "PermissionRequest" => {
                touch(c, &e, "waiting", Some(json!(js_string(&e["tool_name"]))));
                c.seq += 1;
                let p = Pending { session: sid, tool: e["tool_name"].clone(), input: e["tool_input"].clone(), cwd: e["cwd"].clone(), at: now_ms(), res: s };
                c.pending.insert(c.seq, p);
                return None // held until the user answers (or the hook gives up)
            }
            "UserPromptSubmit" => { settle(c, &sid); touch(c, &e, "working", Some(json!(""))) }
            "PostToolUse" => { settle(c, &sid); touch(c, &e, "working", None) }
            "Stop" => { settle(c, &sid); let m = e["last_assistant_message"].as_str().unwrap_or(""); touch(c, &e, "done", Some(json!(cut(m, 160)))) }
            "Notification" => touch(c, &e, if e["notification_type"] == "idle_prompt" { "idle" } else { "waiting" }, Some(e["message"].clone())),
            "SessionEnd" => { settle(c, &sid); c.sessions.remove(&sid); }
            _ => {}
        }
        Some(s)
    });
    if let Some(mut s) = done { respond(&mut s, 200, "{}") }
    claude_changed();
}
/// Claude Code gave up waiting: its connection closed
fn drop_closed() {
    let gone = claude(|c| {
        let ids: Vec<u64> = c.pending.iter().filter(|(_, p)| {
            let _ = p.res.set_nonblocking(true);
            match p.res.peek(&mut [0u8; 1]) { Ok(n) => n == 0, Err(e) => e.kind() != std::io::ErrorKind::WouldBlock }
        }).map(|(k, _)| *k).collect();
        for k in &ids { c.pending.remove(k); }
        !ids.is_empty()
    });
    if gone { claude_changed() }
}
/// the user's answer from the notch
fn decide(id: &str, allow: bool) -> bool {
    let Some(mut p) = id.parse().ok().and_then(|k| claude(|c| c.pending.remove(&k))) else { return false };
    let d = if allow { json!({ "behavior": "allow" }) } else { json!({ "behavior": "deny", "message": "Denied by the user from the A.R.T. notch" }) };
    respond(&mut p.res, 200, &json!({ "hookSpecificOutput": { "hookEventName": "PermissionRequest", "decision": d } }).to_string());
    claude_changed();
    true
}

// transcripts: ~/.claude/projects/<folder>/<session id>.jsonl, so the tab lists recent sessions even without hooks
static TAILS: Mutex<Option<HashMap<PathBuf, (f64, std::sync::Arc<Vec<Value>>)>>> = Mutex::new(None);
fn mtime_ms(p: &Path) -> Option<f64> { std::fs::metadata(p).and_then(|m| m.modified()).ok()?.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs_f64() * 1000.0) }
fn read_tail(file: &Path, mtime: f64) -> std::sync::Arc<Vec<Value>> {
    if let Some((m, e)) = TAILS.lock().unwrap().as_ref().and_then(|t| t.get(file)) { if *m == mtime { return e.clone() } }
    // the first line of a tail may be cut: skipped (like claude.cjs, even when the whole file fits)
    let e: std::sync::Arc<Vec<Value>> = std::sync::Arc::new(tail(file).map(|t| t.split('\n').skip(1).filter_map(|l| serde_json::from_str(l).ok()).collect::<Vec<Value>>()).unwrap_or_default());
    TAILS.lock().unwrap().get_or_insert_with(HashMap::new).insert(file.into(), (mtime, e.clone()));
    e
}
fn step(who: &str, text: String, at: &Value) -> Value { let mut o = Map::new(); o.insert("who".into(), json!(who)); o.insert("text".into(), json!(text)); put(&mut o, "at", at); Value::Object(o) }
/// the readable steps of a transcript: what the user asked, what Claude answered, which tools it used
fn steps(entries: &[Value]) -> Vec<Value> {
    let mut out = vec![];
    for j in entries {
        if truthy(&j["isSidechain"]) { continue }
        let content = &j["message"]["content"];
        if j["type"] == "user" {
            let text = match content {
                Value::String(s) => s.clone(),
                Value::Array(a) => a.iter().filter(|c| c["type"] == "text").map(|c| c["text"].as_str().unwrap_or("")).collect::<Vec<_>>().join(" "),
                _ => String::new(),
            };
            if !text.is_empty() && !text.starts_with('<') { out.push(step("user", cut(&text, 400), &j["timestamp"])) }
        } else if j["type"] == "assistant" {
            for c in content.as_array().into_iter().flatten() {
                let t = c["text"].as_str().unwrap_or("");
                if c["type"] == "text" && !t.trim().is_empty() { out.push(step("claude", cut(t, 600), &j["timestamp"])) }
                if c["type"] == "tool_use" {
                    let i = &c["input"];
                    let what = ["description", "command", "file_path", "pattern", "url", "query"].iter().map(|k| &i[*k]).find(|v| truthy(v))
                        .map(|v| v.as_str().map(String::from).unwrap_or_else(|| v.to_string())).unwrap_or_default();
                    out.push(step("tool", cut(&format!("{}: {what}", js_string(&c["name"])), 200), &j["timestamp"]));
                }
            }
        }
    }
    out
}
fn transcripts() -> Vec<Value> {
    let (root, now) = (home().join(".claude").join("projects"), now_ms());
    let mut list = vec![];
    for d in std::fs::read_dir(&root).into_iter().flatten().flatten() {
        let dname = d.file_name().to_string_lossy().to_string();
        for f in std::fs::read_dir(d.path()).into_iter().flatten().flatten() {
            let fname = f.file_name().to_string_lossy().to_string();
            if !fname.ends_with(".jsonl") { continue }
            let file = f.path();
            let Some(m) = mtime_ms(&file) else { continue };
            if now - m > RECENT { continue }
            let entries = read_tail(&file, m);
            let (mut name, mut cwd) = (String::new(), String::new());
            for j in entries.iter() {
                if truthy(&j["customTitle"]) { name = js_string(&j["customTitle"]) }
                if truthy(&j["cwd"]) { cwd = js_string(&j["cwd"]) }
            }
            let s = steps(&entries);
            let last = s.iter().rev().find(|x| x["who"] == "claude").or(s.last());
            let message = last.and_then(|l| l["text"].as_str()).map(|t| t.split('\n').next().unwrap_or("").to_string()).unwrap_or_default();
            let name = if !name.is_empty() { name } else if !base(&cwd).is_empty() { base(&cwd) } else { dname.clone() };
            list.push(json!({ "id": &fname[..fname.len() - 6], "file": file.to_string_lossy(), "name": name, "cwd": cwd, "at": m, "message": message,
                // without hooks: a transcript written in the last 30 s means the session is busy
                "state": if now - m < 30000.0 { "working" } else { "done" } }));
        }
    }
    list
}
/// a session's latest steps, for the tab's expanded view
fn detail(id: &str) -> Value {
    let Some(t) = transcripts().into_iter().find(|x| x["id"] == id) else { return json!([]) };
    let file = PathBuf::from(t["file"].as_str().unwrap_or(""));
    let s = steps(&read_tail(&file, mtime_ms(&file).unwrap_or(0.0)));
    json!(s[s.len().saturating_sub(14)..])
}
fn claude_state() -> Value {
    let mut merged: Map<String, Value> = transcripts().into_iter().map(|t| (js_string(&t["id"]), t)).collect();
    let (sessions, pending) = claude(|c| (c.sessions.clone(), c.pending.iter().map(|(k, p)| (*k, p.session.clone(), p.tool.clone(), p.input.clone(), p.cwd.clone(), p.at)).collect::<Vec<_>>()));
    // hook reports are fresher: their state (waiting for permission, done...) wins
    for (id, s) in &sessions {
        let t = merged.get(id).cloned();
        let mut o = t.clone().and_then(|t| t.as_object().cloned()).unwrap_or_default();
        for (k, v) in s.as_object().into_iter().flatten() { if v.is_null() { o.remove(k); } else { o.insert(k.clone(), v.clone()); } }
        let tn = t.as_ref().map(|t| t["name"].clone()).unwrap_or(Value::Null);
        o.remove("name"); put(&mut o, "name", if truthy(&tn) { &tn } else { &s["name"] });
        let tm = t.as_ref().map(|t| t["message"].clone()).unwrap_or(Value::Null);
        o.remove("message"); put(&mut o, "message", if truthy(&s["message"]) { &s["message"] } else { &tm });
        o.insert("at".into(), json!(s["at"].as_f64().unwrap_or(0.0).max(t.as_ref().and_then(|t| t["at"].as_f64()).unwrap_or(0.0))));
        merged.insert(id.clone(), Value::Object(o));
    }
    let now = now_ms();
    let mut list: Vec<Value> = merged.values().filter(|s| now - s["at"].as_f64().unwrap_or(0.0) < RECENT).cloned().collect();
    list.sort_by(|a, b| b["at"].as_f64().unwrap_or(0.0).total_cmp(&a["at"].as_f64().unwrap_or(0.0)));
    for s in &mut list { if let Some(o) = s.as_object_mut() { o.remove("file"); } }
    let pending: Vec<Value> = pending.into_iter().map(|(k, session, tool, input, cwd, at)| {
        let mut o = Map::new();
        o.insert("id".into(), json!(k.to_string())); o.insert("session".into(), json!(session));
        put(&mut o, "tool", &tool); put(&mut o, "input", &input); put(&mut o, "cwd", &cwd); o.insert("at".into(), json!(at));
        let n = merged.get(&session).map(|m| m["name"].clone()).filter(|n| !n.is_null()).or_else(|| sessions.get(&session).map(|s| s["name"].clone())).unwrap_or(Value::Null);
        put(&mut o, "name", &n);
        Value::Object(o)
    }).collect();
    json!({ "sessions": list, "pending": pending })
}
/// a one-shot Claude Code relay (house.json relayName) whose only tools are ListAgents and SendMessage: the user's exact words
/// to that session. No session kept, no user settings or MCP servers, no retries
fn relay(session: &str, text: &str) -> Result<Value, String> {
    let dir = art_core::dir().join("relay");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let exe = home().join(".local").join("bin").join("claude.exe");
    let cli = if exe.exists() { exe.to_string_lossy().to_string() } else { "claude".into() };
    let prompt = format!("Use SendMessage to send a message to the Claude session whose name is exactly \"{session}\" (find it with ListAgents \
        if you need to). The message text must be exactly the text between the markers, unchanged, with nothing added:\n<<<\n{text}\n>>>\n\
        Then answer only \"ok\", or the problem in a few words.");
    let h = art_core::house();
    let name = if truthy(&h["relayName"]) { js_string(&h["relayName"]) } else { "Me (notch)".into() };
    let mut c = std::process::Command::new(&cli);
    std::os::windows::process::CommandExt::creation_flags(&mut c, 0x0800_0000);
    let mut child = c.args(["-p", &prompt, "--output-format", "json", "--tools", "ListAgents,SendMessage", "--allowedTools", "ListAgents", "SendMessage",
        "--strict-mcp-config", "--setting-sources", "project", "--no-session-persistence", "--name", &name, "--model", "haiku"])
        .current_dir(&dir).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null())
        .spawn().map_err(|e| cut(&e.to_string(), 160))?;
    let mut out = child.stdout.take().ok_or("no answer")?;
    let reader = std::thread::spawn(move || { let mut s = String::new(); let _ = out.read_to_string(&mut s); s });
    let (start, mut err) = (std::time::Instant::now(), None);
    loop {
        match child.try_wait() {
            Ok(Some(st)) => { if !st.success() { err = Some(format!("Command failed: {st}")) } break }
            Ok(None) if start.elapsed() < Duration::from_secs(120) => std::thread::sleep(Duration::from_millis(200)),
            _ => { let _ = child.kill(); err = Some("timed out".into()); break }
        }
    }
    let j: Value = serde_json::from_str(&reader.join().unwrap_or_default()).unwrap_or(json!({}));
    if truthy(&j["result"]) && !truthy(&j["is_error"]) { return Ok(json!(js_string(&j["result"]).trim())) }
    Err(cut(&if truthy(&j["subtype"]) { js_string(&j["subtype"]) } else { err.unwrap_or("no answer".into()) }, 160))
}

// ================= clipboard history: the last 30 texts and pictures, memory only; private copies skipped =================
mod clip {
    use super::*;
    use windows_sys::Win32::System::DataExchange::*;
    use windows_sys::Win32::System::Memory::*;
    use windows_sys::Win32::Foundation::GlobalFree;
    const CF_UNICODETEXT: u32 = 13;
    const CF_DIB: u32 = 8;
    pub struct Clip { pub id: u64, pub kind: &'static str, pub text: Option<String>, pub dib: Option<Vec<u8>>, pub thumb: Option<String>, pub at: u64, pub sig: String }
    pub static CLIPS: Mutex<Vec<Clip>> = Mutex::new(Vec::new());

    fn fmt(name: &str) -> u32 { let w: Vec<u16> = name.encode_utf16().chain([0]).collect(); unsafe { RegisterClipboardFormatW(w.as_ptr()) } }
    /// the bytes of one clipboard format (the clipboard must be open)
    unsafe fn bytes(f: u32) -> Option<Vec<u8>> {
        let h = GetClipboardData(f);
        if h.is_null() { return None }
        let p = GlobalLock(h) as *const u8;
        if p.is_null() { return None }
        let v = std::slice::from_raw_parts(p, GlobalSize(h)).to_vec();
        GlobalUnlock(h);
        Some(v)
    }
    struct Open;
    impl Open { fn new() -> Option<Open> { (unsafe { OpenClipboard(std::ptr::null_mut()) } != 0).then_some(Open) } }
    impl Drop for Open { fn drop(&mut self) { unsafe { CloseClipboard(); } } }

    enum Got { Text(String), Image(Vec<u8>) }
    fn read() -> Option<Got> {
        let _o = Open::new()?;
        unsafe {
            if IsClipboardFormatAvailable(fmt("ExcludeClipboardContentFromMonitorProcessing")) != 0 { return None }
            if let Some(b) = bytes(fmt("CanIncludeInClipboardHistory")) { if b.len() >= 4 && u32::from_le_bytes([b[0], b[1], b[2], b[3]]) == 0 { return None } }
            if IsClipboardFormatAvailable(CF_DIB) != 0 { if let Some(d) = bytes(CF_DIB) { if rgba(&d).is_some() { return Some(Got::Image(d)) } } }
            let w = bytes(CF_UNICODETEXT)?;
            let u: Vec<u16> = w.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&c| c != 0).collect();
            Some(Got::Text(String::from_utf16_lossy(&u)))
        }
    }
    pub fn write(c: &Clip) {
        let (f, data) = match (&c.text, &c.dib) {
            (Some(t), _) => (CF_UNICODETEXT, t.encode_utf16().chain([0]).flat_map(|u| u.to_le_bytes()).collect::<Vec<u8>>()),
            (_, Some(d)) => (CF_DIB, d.clone()),
            _ => return,
        };
        let Some(_o) = Open::new() else { return };
        unsafe {
            let h = GlobalAlloc(GMEM_MOVEABLE, data.len());
            if h.is_null() { return }
            let p = GlobalLock(h) as *mut u8;
            if p.is_null() { GlobalFree(h); return }
            std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
            GlobalUnlock(h);
            EmptyClipboard();
            if SetClipboardData(f, h).is_null() { GlobalFree(h); } // on success the clipboard owns it
        }
    }
    /// a CF_DIB (24/32-bit) as (width, height, top-down RGBA)
    pub fn rgba(d: &[u8]) -> Option<(usize, usize, Vec<u8>)> {
        let u32_at = |i: usize| d.get(i..i + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
        let (hs, w, h) = (u32_at(0)? as usize, u32_at(4)? as i32, u32_at(8)? as i32);
        let (bpp, comp, used) = (u16::from_le_bytes([*d.get(14)?, *d.get(15)?]) as usize, u32_at(16)?, u32_at(32)? as usize);
        if w <= 0 || h == 0 || !(bpp == 24 || bpp == 32) || !(comp == 0 || comp == 3) { return None }
        let (w, top_down, hh) = (w as usize, h < 0, h.unsigned_abs() as usize);
        let off = hs + if comp == 3 && hs == 40 { 12 } else { 0 } + used * 4;
        let stride = (w * bpp).div_ceil(32) * 4;
        if d.len() < off + stride * hh { return None }
        let mut out = vec![0u8; w * hh * 4];
        for y in 0..hh {
            let row = &d[off + stride * if top_down { y } else { hh - 1 - y }..];
            for x in 0..w {
                let p = &row[x * bpp / 8..];
                out[(y * w + x) * 4..][..4].copy_from_slice(&[p[2], p[1], p[0], if bpp == 32 { p[3] } else { 255 }]);
            }
        }
        if bpp == 32 && out.chunks(4).all(|p| p[3] == 0) { for p in out.chunks_mut(4) { p[3] = 255 } } // alpha unused
        Some((w, hh, out))
    }
    /// box-averaged to `tw` pixels wide (Electron's resize({ width }))
    pub fn scale(w: usize, h: usize, px: &[u8], tw: usize) -> (usize, usize, Vec<u8>) {
        let th = ((h as f64 * tw as f64 / w as f64).round() as usize).max(1);
        let mut out = vec![0u8; tw * th * 4];
        for y in 0..th {
            let (y0, y1) = (y * h / th, ((y + 1) * h / th).max(y * h / th + 1));
            for x in 0..tw {
                let (x0, x1) = (x * w / tw, ((x + 1) * w / tw).max(x * w / tw + 1));
                let mut s = [0u64; 4];
                for yy in y0..y1 { for xx in x0..x1 { for (k, v) in s.iter_mut().enumerate() { *v += px[(yy * w + xx) * 4 + k] as u64 } } }
                let n = ((y1 - y0) * (x1 - x0)) as u64;
                for k in 0..4 { out[(y * tw + x) * 4 + k] = (s[k] / n) as u8 }
            }
        }
        (tw, th, out)
    }
    fn png_url(w: usize, h: usize, px: &[u8]) -> Option<String> {
        let mut out = Vec::new();
        { let mut e = png::Encoder::new(&mut out, w as u32, h as u32); e.set_color(png::ColorType::Rgba); e.set_depth(png::BitDepth::Eight); e.write_header().ok()?.write_image_data(px).ok()?; }
        Some(format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(out)))
    }
    fn fnv(b: &[u8]) -> u64 { b.iter().fold(0xcbf29ce484222325u64, |h, &x| (h ^ x as u64).wrapping_mul(0x100000001b3)) }

    pub fn watch(app: AppHandle) {
        std::thread::spawn(move || {
            let (mut last_seq, mut last_sig) = (0u32, String::new());
            loop {
                std::thread::sleep(Duration::from_secs(1));
                let seq = unsafe { GetClipboardSequenceNumber() };
                if seq == last_seq { continue } // nothing new on the clipboard
                last_seq = seq;
                let Some(got) = read() else { continue };
                let (kind, sig, text, dib, thumb) = match got {
                    Got::Image(d) => {
                        let Some((w, h, px)) = rgba(&d) else { continue };
                        let (tw, th, t) = scale(w, h, &px, 160);
                        ("image", format!("{}:{w}:{:x}", w * h * 4, fnv(&d)), None, Some(d), png_url(tw, th, &t))
                    }
                    Got::Text(t) if !t.trim().is_empty() => ("text", t.clone(), Some(t), None, None),
                    _ => continue,
                };
                if sig == last_sig { continue }
                last_sig = sig.clone();
                {
                    let mut c = CLIPS.lock().unwrap();
                    c.retain(|x| x.sig != sig);
                    let now = super::now_ms() as u64;
                    c.insert(0, Clip { id: now, kind, text, dib, thumb, at: now, sig });
                    c.truncate(30);
                }
                let _ = app.emit("clip:changed", json!([]));
            }
        });
    }
}
fn clip_id(a: &[Value]) -> u64 { a.first().and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f as u64))).unwrap_or(0) }

// ================= Ideas tab (ideas.cjs) =================
fn val(v: &str) -> Value {
    let v = v.trim();
    if v.starts_with('"') || v.starts_with('[') { serde_json::from_str(v).unwrap_or(json!(v)) } else { json!(v) }
}
/// one idea note (front matter, title, place), or None without front matter
fn parse_note(t: &str, path: &str, stem: &str) -> Option<Value> {
    let rest = t.strip_prefix("---\r\n").or_else(|| t.strip_prefix("---\n"))?;
    let fm_text = rest[..rest.find("\n---")?].trim_end_matches('\r');
    let mut fm = Map::new();
    for l in fm_text.split('\n').map(|l| l.trim_end_matches('\r')) {
        let Some((k, v)) = l.split_once(':') else { continue };
        if !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') { fm.insert(k.into(), val(v)); }
    }
    let key = "google.com/maps/search/?api=1&query=";
    let place = t.find(key).map(|i| t[i + key.len()..].chars().take_while(|c| !c.is_whitespace() && !")]>\"".contains(*c)).collect::<String>())
        .filter(|q| !q.is_empty()).and_then(|q| dec(&q)).map(|q| q.replace('+', " ")).unwrap_or_default();
    let title = t.split('\n').find_map(|l| l.trim_end_matches('\r').strip_prefix("# ").filter(|r| !r.is_empty())).unwrap_or(stem).trim().to_string();
    let g = |k: &str| fm.get(k).cloned().unwrap_or(Value::Null);
    let mut o = Map::new();
    o.insert("id".into(), json!(path));
    o.insert("title".into(), json!(title));
    o.insert("collection".into(), if truthy(&g("collection")) { g("collection") } else { json!("—") });
    for k in ["type", "summary", "status", "created"] { put(&mut o, k, &g(k)) }
    let w = if g("type") == "plan" { g("where") } else { Value::Null };
    o.insert("place".into(), if !place.is_empty() { json!(place) } else if truthy(&w) { w } else { json!("") });
    Some(Value::Object(o))
}
fn read_notes(dir: &Path) -> Result<Vec<Value>, String> {
    fn walk(p: &Path, top: bool, out: &mut Vec<Value>) -> Result<(), String> {
        for f in std::fs::read_dir(p).map_err(|e| e.to_string())?.flatten() {
            let q = f.path();
            let name = f.file_name().to_string_lossy().to_string();
            if f.file_type().map(|t| t.is_dir()).unwrap_or(false) { walk(&q, false, out)? }
            // the index notes sit at the top of the folder; ideas are in subfolders
            else if !top && name.ends_with(".md") {
                let t = std::fs::read_to_string(&q).map_err(|e| e.to_string())?;
                let stem = q.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                if let Some(n) = parse_note(&t, &q.to_string_lossy(), &stem) { out.push(n) }
            }
        }
        Ok(())
    }
    let mut out = vec![];
    walk(dir, true, &mut out)?;
    out.sort_by(|a, b| js_string(&b["created"]).cmp(&js_string(&a["created"])));
    Ok(out)
}
fn ideas_dir() -> Option<PathBuf> { let (v, f) = ideas_conf(); (!v.is_empty() && art_core::house()["ideas"].is_object()).then(|| Path::new(&v).join(f)) }
// map points: Nominatim, 1 request a second as its rules ask, kept in ~/.config/art-desktop/geocode.json
static GEO: Mutex<Option<Map<String, Value>>> = Mutex::new(None);
static QUEUE: Mutex<Vec<String>> = Mutex::new(Vec::new());
static RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
fn geo_file() -> PathBuf { art_core::dir().join("geocode.json") }
fn geo<R>(f: impl FnOnce(&mut Map<String, Value>) -> R) -> R {
    f(GEO.lock().unwrap().get_or_insert_with(|| std::fs::read_to_string(geo_file()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()))
}
async fn geo_work() {
    if RUNNING.swap(true, std::sync::atomic::Ordering::SeqCst) { return }
    let client = reqwest::Client::builder().user_agent("ART-Desktop/1.0 (Ideas Browser; personal use)").timeout(Duration::from_secs(10)).build();
    let sleep = |ms| tokio::time::sleep(Duration::from_millis(ms));
    while let Some(q) = { let mut g = QUEUE.lock().unwrap(); if g.is_empty() { None } else { Some(g.remove(0)) } } {
        if geo(|g| g.contains_key(&q)) { continue }
        let Ok(c) = &client else { break };
        match c.get(format!("https://nominatim.openstreetmap.org/search?format=json&limit=1&q={}", enc(&q))).send().await {
            Ok(r) if r.status().as_u16() == 429 => { QUEUE.lock().unwrap().insert(0, q); sleep(30000).await; continue }
            Ok(r) => {
                let j: Value = if r.status().is_success() { r.json().await.unwrap_or(json!([])) } else { json!([]) };
                let num = |v: &Value| v.as_str().and_then(|s| s.parse::<f64>().ok()).map(|f| json!(f)).unwrap_or(json!(null));
                // null: looked up, nothing found (not asked again)
                let p = if j[0].is_object() { json!([num(&j[0]["lat"]), num(&j[0]["lon"])]) } else { Value::Null };
                let all = geo(|g| { g.insert(q, p); Value::Object(g.clone()) });
                let _ = std::fs::create_dir_all(art_core::dir());
                let _ = std::fs::write(geo_file(), all.to_string());
            }
            Err(_) => { QUEUE.lock().unwrap().push(q); sleep(5000).await }
        }
        sleep(1100).await;
    }
    RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
}

// ================= Joint Remote receiver (receiver.cjs), --edges only =================
mod receiver {
    use super::*;
    pub const PORT: u16 = 8733;
    const SKEW_MS: u128 = 30000;
    static SEEN: Mutex<Vec<(String, u128)>> = Mutex::new(Vec::new()); // nonce -> ms: a signed request can't be sent twice
    struct Pairing { code: Option<String>, until: f64, tries: u32 }
    static PAIRING: Mutex<Pairing> = Mutex::new(Pairing { code: None, until: 0.0, tries: 0 });
    pub static ANNOUNCE: Mutex<Option<std::process::Child>> = Mutex::new(None);

    pub fn verify(secret: &[u8], method: &str, p: &str, t: u128, nonce: &str, body: &str, sig: &str, now: u128) -> bool {
        if now.abs_diff(t) > SKEW_MS || nonce.len() < 8 || nonce.len() > 64 { return false }
        let mut seen = SEEN.lock().unwrap();
        seen.retain(|(_, at)| now.saturating_sub(*at) <= 2 * SKEW_MS);
        let want = art_core::remote::sign(secret, method, p, t, nonce, body);
        let same = want.len() == sig.len() && want.bytes().zip(sig.bytes()).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0; // constant time
        if seen.iter().any(|(n, _)| n == nonce) || !same { return false }
        seen.push((nonce.into(), now));
        true
    }
    /// paired by id, or (pairs made from this PC as the sender keep no id) by address
    pub fn peer_for(peers: &Value, id: &str, host: &str) -> Option<Value> {
        peers.as_object()?.values().find(|p| truthy(&p["id"]) && p["id"] == id).cloned().or_else(|| peers.get(host).filter(|p| !p.is_null()).cloned())
    }
    fn random(n: usize) -> Vec<u8> { let mut b = vec![0u8; n]; ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b).expect("system random"); b }
    pub fn hostname() -> String {
        let mut buf = [0u16; 256];
        let mut n = buf.len() as u32;
        use windows_sys::Win32::System::SystemInformation::{ComputerNameDnsHostname, GetComputerNameExW};
        if unsafe { GetComputerNameExW(ComputerNameDnsHostname, buf.as_mut_ptr(), &mut n) } != 0 { String::from_utf16_lossy(&buf[..n as usize]) } else { std::env::var("COMPUTERNAME").unwrap_or_default() }
    }
    pub fn save(st: &Value) {
        let _ = std::fs::create_dir_all(art_core::dir());
        let _ = std::fs::write(art_core::dir().join("joint-remote.json"), st.to_string());
    }
    // Windows virtual keys for Joint Remote's key names; Win+key ones open Windows' own panels
    const VK: &[(&str, u8)] = &[("up", 0x26), ("down", 0x28), ("left", 0x25), ("right", 0x27), ("center", 0x0D), ("back", 0xA6), ("volume_up", 0xAF), ("volume_down", 0xAE), ("mute", 0xAD)];
    const WIN: &[(&str, u8)] = &[("home", 0x44 /* Win+D */), ("recents", 0x09 /* Win+Tab */), ("notifications", 0x4E /* Win+N */)];
    const MEDIA: &[(&str, &str)] = &[("play_pause", "play"), ("next", "next"), ("previous", "prev"), ("play", "resume"), ("pause", "pause"), ("stop", "stop")];
    fn find<T: Copy>(m: &[(&str, T)], k: &str) -> Option<T> { m.iter().find(|(a, _)| *a == k).map(|(_, b)| *b) }

    async fn now_playing() -> Value {
        let m = win_cmd("media".into()).await;
        if m.is_null() || truthy(&m["error"]) || !truthy(&m["app"]) { let pm = vis_status(VIS_PORT).await; return json!({ "state": "none", "follow": follow_of(&pm), "projectm": pm, "apps": installed() }) }
        let pm = vis_status(VIS_PORT).await;
        let art = if truthy(&m["hasArt"]) { win_cmd("mediaart".into()).await["art"].clone() } else { Value::Null };
        let or = |k: &str, d: Value| if m[k].is_null() { d } else { m[k].clone() };
        json!({ "app": m["app"], "appLabel": if truthy(&m["appLabel"]) { m["appLabel"].clone() } else { m["app"].clone() }, "title": m["title"], "artist": m["artist"], "state": if truthy(&m["playing"]) { "playing" } else if matches!(m["status"].as_str(), Some("Stopped" | "Closed")) { "stopped" } else { "paused" },
            "position": or("position", json!(0)), "duration": or("duration", json!(0)), "updatedAt": or("updatedAt", json!(now_ms() as u64)), "art": art, "follow": follow_of(&pm), "projectm": pm, "apps": installed() })
    }
    pub async fn command(j: &Value) -> (u16, Value) {
        let ok = || (200, json!({ "ok": true }));
        let k = j["key"].as_str().unwrap_or("");
        match j["type"].as_str().unwrap_or("") {
            "now" => (200, now_playing().await),
            "key" => {
                if let Some(m) = find(MEDIA, k) { return if truthy(&win_cmd(format!("mediactl {m}")).await) { ok() } else { (409, json!({ "error": "nothing is playing here" })) } }
                if let Some(v) = find(VK, k) { win_cmd(format!("key {v}")).await; return ok() }
                if let Some(v) = find(WIN, k) { win_cmd(format!("winvk {v}")).await; return ok() }
                (501, json!({ "error": format!("this device can't press {}", js_string(&j["key"])) }))
            }
            "text" => {
                let t = if j["text"].is_null() { String::new() } else { js_string(&j["text"]) };
                win_cmd(format!("type {}", base64::engine::general_purpose::STANDARD.encode(t))).await;
                ok()
            }
            "link" => {
                let u = js_string(&j["url"]);
                let l = u.to_ascii_lowercase();
                if !(l.starts_with("http://") || l.starts_with("https://")) { return (400, json!({ "error": "only web links" })) }
                if let Some(app) = APP.get() { let _ = app.opener().open_url(u, None::<&str>); }
                ok()
            }
            // the music visualizer (projectM): Joint Remote's next / previous / lock buttons, one word to its local UDP port
            "vis" => {
                let w = j["vis"].as_str().or(j["action"].as_str()).unwrap_or(""); // "vis" is the agreed key; "action" also works
                if !VIS.contains(&w) { return (400, json!({ "error": "unknown visualizer action" })) }
                // projectM closed: the follow words still take effect, in its follow.txt (read when it next starts)
                if w.starts_with("follow") && vis_status(VIS_PORT).await == json!(false) {
                    return match follow_write(w) { Ok(v) => (200, json!({ "ok": true, "follow": v })), Err(e) => (500, json!({ "error": e.to_string() })) }
                }
                if vis_send(w, VIS_PORT) { ok() } else { (503, json!({ "error": "couldn't reach the visualizer" })) } // same as the Mac
            }
            // Joint Remote's open buttons: only these two programs, detached (receiver.cjs LAUNCH)
            "launch" => {
                let Some(p) = launch_path(j["app"].as_str().unwrap_or("")) else { return (400, json!({ "error": "unknown app" })) };
                if !p.exists() { return (404, json!({ "error": "not installed here" })) }
                const DETACHED: u32 = 0x0000_0008; // DETACHED_PROCESS: it outlives this app
                match std::os::windows::process::CommandExt::creation_flags(std::process::Command::new(&p).current_dir(p.parent().unwrap_or(&p)), DETACHED).spawn() {
                    Ok(_) => ok(),
                    Err(e) => (500, json!({ "error": e.to_string() })),
                }
            }
            _ => (400, json!({ "error": "unknown command" })),
        }
    }
    // "follow the phone" survives projectM being closed: projectM keeps it in follow.txt ("1"/"0") next to its exe (receiver.cjs)
    fn follow_file() -> Option<PathBuf> { Some(launch_path("projectm")?.parent()?.join("follow.txt")) }
    fn follow_read() -> bool { follow_file().and_then(|f| std::fs::read_to_string(f).ok()).is_some_and(|s| s.trim() == "1") }
    pub fn follow_next(w: &str, now: bool) -> bool { match w { "follow on" => true, "follow off" => false, _ => !now } }
    fn follow_write(w: &str) -> std::io::Result<bool> {
        let v = follow_next(w, follow_read());
        std::fs::write(follow_file().ok_or_else(|| std::io::Error::other("no folder"))?, if v { "1" } else { "0" })?;
        Ok(v)
    }
    fn follow_of(pm: &Value) -> Value { if pm.is_object() { json!(pm["follow"] == true) } else { json!(follow_read()) } }
    pub fn launch_path(app: &str) -> Option<PathBuf> {
        let (dir, exe) = match app { "flux_music" => ("ART Flux Music", "flux-music.exe"), "projectm" => ("ART projectM", "projectm-music.exe"), _ => return None };
        Some(dirs::data_local_dir()?.join("Programs").join(dir).join(exe))
    }
    fn installed() -> Value { json!({ "flux_music": launch_path("flux_music").is_some_and(|p| p.exists()), "projectm": launch_path("projectm").is_some_and(|p| p.exists()) }) }
    /// only these words, only to this PC (receiver.cjs VIS)
    pub const VIS: [&str; 8] = ["next", "prev", "lock", "lock on", "lock off", "follow", "follow on", "follow off"];
    pub const VIS_PORT: u16 = 47778;
    /// projectM's answer to "status" as {locked, preset}, or false when it doesn't answer within 300 ms (receiver.cjs visStatus)
    pub async fn vis_status(port: u16) -> Value {
        tokio::task::spawn_blocking(move || {
            let s = std::net::UdpSocket::bind("127.0.0.1:0").ok()?;
            s.set_read_timeout(Some(std::time::Duration::from_millis(300))).ok()?;
            s.send_to(b"status", ("127.0.0.1", port)).ok()?;
            let mut b = [0u8; 4096];
            let (n, _) = s.recv_from(&mut b).ok()?;
            let j: Value = serde_json::from_slice(&b[..n]).ok()?;
            (j["projectm"] == true).then(|| json!({ "locked": j["locked"] == true, "follow": j["follow"] == true, "preset": j["preset"].as_str().unwrap_or("") }))
        }).await.ok().flatten().unwrap_or(json!(false))
    }
    /// false when the send itself fails (UDP can't tell whether projectM is listening)
    pub fn vis_send(word: &str, port: u16) -> bool {
        std::net::UdpSocket::bind("127.0.0.1:0").and_then(|s| s.send_to(word.as_bytes(), ("127.0.0.1", port))).is_ok()
    }
    fn pair_start() -> (u16, Value) {
        let mut p = PAIRING.lock().unwrap();
        if now_ms() < p.until - 55000.0 { return (429, json!({ "error": "wait a moment" })) } // a new code at most every 5 s
        let code = loop { let b = random(4); let x = u32::from_le_bytes([b[0], b[1], b[2], b[3]]); if x < 4_294_000_000 { break format!("{:06}", x % 1_000_000) } };
        *p = Pairing { code: Some(code.clone()), until: now_ms() + 60000.0, tries: 0 };
        // shortcut: a plain long toast (Electron's was "critical, never times out"); the code is 6 digits, safe in the script
        let s = format!("$m=[Windows.UI.Notifications.ToastNotificationManager,Windows.UI.Notifications,ContentType=WindowsRuntime];\
            $x=$m::GetTemplateContent([Windows.UI.Notifications.ToastTemplateType]::ToastText02);$t=$x.GetElementsByTagName('text');\
            [void]$t.Item(0).AppendChild($x.CreateTextNode('Joint Remote pairing code'));[void]$t.Item(1).AppendChild($x.CreateTextNode('{code}'));\
            $x.DocumentElement.SetAttribute('duration','long');\
            $m::CreateToastNotifier('{{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}}\\WindowsPowerShell\\v1.0\\powershell.exe').Show([Windows.UI.Notifications.ToastNotification]::new($x))");
        let _ = ps(&["-Command", &s]).spawn();
        (200, json!({ "ok": true }))
    }
    fn pair_finish(j: &Value, host: &str) -> (u16, Value) {
        let mut p = PAIRING.lock().unwrap();
        let Some(code) = p.code.clone().filter(|_| now_ms() <= p.until) else { return (403, json!({ "error": "no code on screen: start pairing again" })) };
        if (if j["code"].is_null() { String::new() } else { js_string(&j["code"]) }) != code {
            p.tries += 1;
            if p.tries >= 3 { p.code = None }
            return (403, json!({ "error": "wrong code" }))
        }
        p.code = None;
        let (mut st, secret) = (art_core::remote::store(), base64::engine::general_purpose::STANDARD.encode(random(32)));
        let mut peer = Map::new();
        peer.insert("name".into(), if truthy(&j["name"]) { j["name"].clone() } else { json!(host) });
        put(&mut peer, "id", &j["id"]);
        peer.insert("kind".into(), if truthy(&j["kind"]) { j["kind"].clone() } else { json!("") });
        peer.insert("secret".into(), json!(secret));
        st["peers"][host] = Value::Object(peer);
        save(&st);
        (200, json!({ "id": st["id"], "name": hostname(), "kind": "desktop", "secret": secret }))
    }
    pub fn conn(mut s: TcpStream) {
        let r = match read_req(&mut s, 20000) { Ok(r) => r, Err(413) => return respond(&mut s, 413, r#"{"error":"too big"}"#), Err(c) => return respond(&mut s, c, r#"{"error":"bad request"}"#) };
        if r.method != "POST" { return respond(&mut s, 405, r#"{"error":"POST only"}"#) }
        let j: Value = match serde_json::from_str(if r.body.is_empty() { "{}" } else { &r.body }) { Ok(j) => j, Err(e) => return respond(&mut s, 400, &json!({ "error": e.to_string() }).to_string()) };
        let (code, v) = match r.path.as_str() {
            "/pair/start" => pair_start(),
            "/pair/finish" => pair_finish(&j, &r.peer),
            "/cmd" => {
                let h = |k: &str| r.headers.get(k).cloned().unwrap_or_default();
                match peer_for(&art_core::remote::store()["peers"], &h("x-id"), &r.peer) {
                    None => (401, json!({ "error": "not paired" })),
                    Some(peer) => {
                        let secret = base64::engine::general_purpose::STANDARD.decode(peer["secret"].as_str().unwrap_or("")).unwrap_or_default();
                        let t = h("x-time").parse::<u128>();
                        if !t.is_ok_and(|t| verify(&secret, "POST", "/cmd", t, &h("x-nonce"), &r.body, &h("x-sig"), now_ms() as u128)) {
                            (401, json!({ "error": "bad signature or clock" }))
                        } else { tauri::async_runtime::block_on(command(&j)) }
                    }
                }
            }
            _ => (404, json!({ "error": "not found" })),
        };
        respond(&mut s, code, &v.to_string());
    }
    /// the network announcement, for as long as the app runs (one left by a killed app is stopped first)
    pub fn announce() {
        let _ = ps(&["-Command", "Get-CimInstance Win32_Process -Filter \"Name='powershell.exe'\" | ? CommandLine -match 'announce\\.ps1' | % { Stop-Process -Id $_.ProcessId -Force }"]).output();
        let st = art_core::remote::store();
        save(&st); // the announced id is the one pairing hands out
        let child = ps(&["-File", &script("announce.ps1"), "-Name", &hostname(), "-Port", &PORT.to_string(), "-Id", st["id"].as_str().unwrap_or("")])
            .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().ok();
        *ANNOUNCE.lock().unwrap() = child;
    }
}

// ================= desktop widgets (widgets.json), --edges only =================
fn widgets_file() -> PathBuf { art_core::dir().join("widgets.json") }
fn read_widgets() -> Vec<Value> { std::fs::read_to_string(widgets_file()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default() }
fn save_widgets(l: &[Value]) { let _ = std::fs::create_dir_all(art_core::dir()); let _ = std::fs::write(widgets_file(), serde_json::to_string_pretty(l).unwrap_or_default()); }
fn widget_index(label: &str) -> Option<usize> { label.strip_prefix("widget-")?.parse().ok() }
fn on_top(i: usize) -> bool { read_widgets().get(i).is_some_and(|w| truthy(&w["onTop"])) }
fn to_back(w: &WebviewWindow, i: usize) { if !on_top(i) { if let Ok(h) = w.hwnd() { crate::win::bottom(h.0 as _) } } }
fn create_widgets(app: &AppHandle) {
    for (i, c) in read_widgets().iter().enumerate() {
        let n = |k: &str| c[k].as_f64().unwrap_or(0.0);
        let Ok(b) = crate::page(app, &format!("widget-{i}"), &format!("view=widget&type={}", enc(&js_string(&c["type"])))) else { continue };
        let Ok(w) = b.position(n("x"), n("y")).inner_size(n("width"), n("height")).always_on_top(truthy(&c["onTop"])).focused(false).build() else { continue };
        let _ = w.show();
        // on the desktop: behind every other window (unless "Always on top"), sent back there when it loses focus; dragged: remembered
        to_back(&w, i);
        let w2 = w.clone();
        w.on_window_event(move |e| match e {
            tauri::WindowEvent::Focused(false) => to_back(&w2, i),
            tauri::WindowEvent::Moved(p) => {
                let sc = w2.scale_factor().unwrap_or(1.0);
                let mut l = read_widgets();
                if let Some(x) = l.get_mut(i) { x["x"] = json!((p.x as f64 / sc).round()); x["y"] = json!((p.y as f64 / sc).round()); save_widgets(&l) }
            }
            _ => {}
        });
    }
}

pub fn setup(app: &AppHandle) {
    let _ = APP.set(app.clone());
    clip::watch(app.clone());
    if !crate::edges() { return }
    serve("127.0.0.1:8797", hook);
    std::thread::spawn(|| loop { std::thread::sleep(Duration::from_secs(1)); drop_closed() });
    serve(&format!("0.0.0.0:{}", receiver::PORT), receiver::conn);
    std::thread::spawn(receiver::announce);
    // the announcement goes with the app (the notch lives as long as it does)
    if let Some(n) = app.get_webview_window("notch") {
        n.on_window_event(|e| if let tauri::WindowEvent::Destroyed = e { if let Some(mut c) = receiver::ANNOUNCE.lock().unwrap().take() { let _ = c.kill(); } });
    }
    create_widgets(app);
}

pub async fn dispatch(app: &AppHandle, window: &WebviewWindow, ch: &str, a: &[Value]) -> Option<Value> {
    let s = |i: usize| a.get(i).map(|v| if v.is_string() { js_string(v) } else if v.is_null() { "undefined".into() } else { v.to_string() }).unwrap_or("undefined".into());
    let blocking = |f: Box<dyn FnOnce() -> Value + Send>| async move { tokio::task::spawn_blocking(f).await.unwrap_or(Value::Null) };
    Some(match ch {
        "claude:state" => blocking(Box::new(claude_state)).await,
        "claude:detail" => { let id = s(0); blocking(Box::new(move || detail(&id))).await }
        "claude:decide" => { let (id, allow) = (s(0), a.get(1).is_some_and(truthy)); blocking(Box::new(move || json!(decide(&id, allow)))).await }
        "claude:reply" | "overlay:relay" => {
            let (session, text) = (a.first().map(js_string).unwrap_or("undefined".into()), a.get(1).map(js_string).unwrap_or("undefined".into()));
            blocking(Box::new(move || wrap(relay(&session, &text)))).await
        }
        "clip:list" => json!(clip::CLIPS.lock().unwrap().iter().map(|c| {
            let mut o = Map::new();
            o.insert("id".into(), json!(c.id)); o.insert("kind".into(), json!(c.kind)); o.insert("at".into(), json!(c.at));
            if let Some(t) = &c.text { o.insert("text".into(), json!(t)); }
            if let Some(t) = &c.thumb { o.insert("thumb".into(), json!(t)); }
            Value::Object(o)
        }).collect::<Vec<_>>()),
        "clip:copy" => {
            let id = clip_id(a);
            let c = clip::CLIPS.lock().unwrap().iter().find(|x| x.id == id).map(|c| clip::Clip { id: c.id, kind: c.kind, text: c.text.clone(), dib: c.dib.clone(), thumb: None, at: c.at, sig: String::new() });
            if let Some(c) = c { let _ = tokio::task::spawn_blocking(move || clip::write(&c)).await; }
            Value::Null
        }
        "clip:remove" => { let id = clip_id(a); clip::CLIPS.lock().unwrap().retain(|x| x.id != id); Value::Null }
        "clip:clear" => { clip::CLIPS.lock().unwrap().clear(); Value::Null }
        "ideas:list" => match ideas_dir() {
            None => json!({ "error": "No ideas folder in house.json" }),
            Some(d) => match tokio::task::spawn_blocking(move || read_notes(&d)).await.unwrap_or(Err("failed".into())) {
                Ok(n) => json!({ "notes": n }),
                Err(e) => json!({ "error": e }),
            },
        },
        // the map's points so far, and how many places are still being looked up (starts the lookups)
        "ideas:geo" => {
            let notes = match ideas_dir() { Some(d) => tokio::task::spawn_blocking(move || read_notes(&d)).await.ok().and_then(|r| r.ok()).unwrap_or_default(), None => vec![] };
            let mut places: Vec<String> = vec![];
            for p in notes.iter().filter_map(|n| n["place"].as_str()).filter(|p| !p.is_empty()) { if !places.iter().any(|x| x == p) { places.push(p.into()) } }
            let (all, left) = geo(|g| { let left: Vec<String> = places.into_iter().filter(|p| !g.contains_key(p)).collect(); (Value::Object(g.clone()), left) });
            let n = left.len();
            *QUEUE.lock().unwrap() = left;
            tauri::async_runtime::spawn(geo_work());
            json!({ "geo": all, "pending": n })
        }
        "ideas:open" => {
            let (p, d) = (s(0), ideas_dir().map(|d| d.to_string_lossy().to_string()).unwrap_or_default());
            if !d.is_empty() && inside(&p, &d, true) { let _ = app.opener().open_url(format!("obsidian://open?path={}", enc(&p)), None::<&str>); }
            Value::Null
        }
        // an Obsidian note inside house.json's ideas.vault only
        "notes:open" => {
            let (p, v) = (s(0), ideas_conf().0);
            if !v.is_empty() && inside(&p, &v, false) { let _ = app.opener().open_url(format!("obsidian://open?path={}", enc(&p)), None::<&str>); }
            Value::Null
        }
        // a link tile: one of the dock's apps by name
        // the dashboard's Global Player (main.cjs ha:gpNow / ha:gpCmd): this PC first, then every paired Joint Remote device
        // in the Remote page's order, each asked "now" in parallel (3 s); one that doesn't answer is an offline row
        "ha:gpNow" => {
            let host_name = std::os::windows::process::CommandExt::creation_flags(&mut std::process::Command::new("hostname"), 0x0800_0000).output().ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).filter(|h| !h.is_empty())
                .unwrap_or_else(|| std::env::var("COMPUTERNAME").unwrap_or_default()); // the case hostname gives, like os.hostname()
            let me = async { let (c, v) = receiver::command(&json!({ "type": "now" })).await; let mut v = if v.is_object() { v } else { json!({}) };
                v["name"] = json!(host_name); v["host"] = json!(""); v["online"] = json!(c == 200); v };
            let list: Vec<Value> = art_core::remote::devices().as_array().cloned().unwrap_or_default().into_iter().filter(|d| d["paired"] == true && d["host"].is_string()).collect();
            let hs: Vec<_> = list.into_iter().map(|d| tauri::async_runtime::spawn(async move {
                let host = d["host"].as_str().unwrap_or("").to_string();
                match art_core::remote::send(&host, json!({ "type": "now" }), 3000).await {
                    Ok(mut v) => { if !v.is_object() { v = json!({}) } v["name"] = d["name"].clone(); v["host"] = json!(host); v["online"] = json!(true); v }
                    Err(_) => json!({ "name": d["name"], "host": host, "online": false }),
                }
            })).collect();
            let me = me.await;
            let mut others = Vec::new();
            for h in hs { others.push(h.await.unwrap_or(Value::Null)) }
            json!({ "ok": true, "value": std::iter::once(me).chain(others).collect::<Vec<_>>() })
        }
        // ADB Control's device list, read here: the page can't fetch it (no CORS header) (main.cjs ha:adbView)
        "ha:adbView" => {
            let api = art_core::house()["adbControl"]["api"].as_str().unwrap_or("").trim_end_matches('/').to_string();
            if api.is_empty() { return Some(json!({ "error": "No adbControl.api in house.json" })) }
            let url = format!("{api}/viewdata{}", if s(0) == "stream" { "?mode=stream" } else { "" });
            match reqwest::Client::new().get(url).timeout(std::time::Duration::from_secs(8)).send().await {
                Ok(r) if r.status().is_success() => match r.json::<Value>().await { Ok(v) => json!({ "ok": true, "value": v }), Err(e) => json!({ "error": e.to_string() }) },
                Ok(r) => json!({ "error": format!("ADB Control {}", r.status().as_u16()) }),
                Err(e) => json!({ "error": e.to_string() }),
            }
        }
        "ha:gpCmd" => {
            let host = a.first().and_then(|v| v.as_str()).unwrap_or("").to_string();
            let cmd = a.get(1).cloned().unwrap_or(Value::Null);
            let Some(c) = gp_allowed(&cmd) else { return Some(json!({ "error": "Not allowed" })) };
            if host.is_empty() {
                let (code, v) = receiver::command(&c).await;
                return Some(if code == 200 { json!({ "ok": true, "value": v }) } else { json!({ "error": v["error"].as_str().map(String::from).unwrap_or(format!("error {code}")) }) })
            }
            if !art_core::remote::store()["peers"][&host].is_object() { return Some(json!({ "error": "not paired" })) }
            match art_core::remote::send(&host, c, 4000).await { Ok(v) => json!({ "ok": true, "value": v }), Err(e) => json!({ "error": e }) }
        }
        // a "launch" tile: only the name is shared; this device's house.json "launch": { name: { exe, args } } says what
        // runs, so the shared master can't start arbitrary programs (Electron main.cjs overlay:launch)
        "overlay:launch" => {
            if let Some((exe, args)) = a.first().and_then(|v| v.as_str()).and_then(|n| launch_spec(&art_core::house(), n)) {
                let _ = std::process::Command::new(exe).args(args).spawn();
                let pinned = std::fs::read_to_string(art_core::dir().join("overlay.json")).ok()
                    .and_then(|t| serde_json::from_str::<Value>(&t).ok()).is_some_and(|o| o["pinned"] == true);
                if !pinned { if let Some(w) = app.get_webview_window("overlay") { let _ = w.close(); } }
            }
            Value::Null
        }
        "overlay:openApp" => {
            let name = a.first().cloned().unwrap_or(Value::Null);
            if let Some(x) = crate::dock::dock_apps().await.into_iter().find(|x| x["name"] == name) { crate::dock::open_app(app, x["lnk"].as_str().unwrap_or("")); }
            Value::Null
        }
        "widget:menu" => {
            let Some(i) = widget_index(window.label()) else { return Some(Value::Null) };
            let Some(on) = read_widgets().get(i).map(|w| truthy(&w["onTop"])) else { return Some(Value::Null) };
            let label = window.label().to_string();
            crate::dock::popup(app, window, vec![crate::dock::check(crate::dock::tr("Always on top", &s(0)), on, move |app| {
                let mut l = read_widgets();
                if let Some(w) = l.get_mut(i) { w["onTop"] = json!(!on); save_widgets(&l) }
                if let Some(w) = app.get_webview_window(&label) { let _ = w.set_always_on_top(!on); if on { to_back(&w, i) } }
            })]);
            Value::Null
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn uri_coding() {
        assert_eq!(enc("C:\\a b/ñ?&"), "C%3A%5Ca%20b%2F%C3%B1%3F%26");
        assert_eq!(dec("Caf%C3%A9+Bar").as_deref(), Some("Café+Bar"));
        assert!(dec("%E0%A4%A").is_none() && dec("%FF").is_none());
    }
    #[test]
    fn inside_the_vault_only() {
        assert!(inside("C:\\v\\n\\a.md", "C:\\v", false) && inside("C:\\v", "C:\\v", false) && !inside("C:\\v", "C:\\v", true));
        assert!(!inside("C:\\v\\..\\x.md", "C:\\v", false) && !inside("C:\\v2\\a.md", "C:\\v", false));
    }
    #[test]
    fn transcript_steps() {
        let e: Vec<Value> = serde_json::from_str(r#"[
            {"type":"user","message":{"content":"hola"},"timestamp":"t1"},
            {"type":"user","message":{"content":"<command>x</command>"}},
            {"type":"user","isSidechain":true,"message":{"content":"side"}},
            {"type":"assistant","message":{"content":[{"type":"text","text":"  "},{"type":"text","text":"done"},{"type":"tool_use","name":"Bash","input":{"description":"","command":"ls"}}]},"timestamp":"t2"}]"#).unwrap();
        let s = steps(&e);
        assert_eq!(s.len(), 3);
        assert_eq!(s[0], json!({ "who": "user", "text": "hola", "at": "t1" }));
        assert_eq!(s[2]["text"], "Bash: ls");
        assert_eq!(str_after(r#"{"customTitle":"My \"x\"","a":1}"#, "\"customTitle\":\"").as_deref(), Some("My \"x\""));
        assert_eq!(title(&Value::Null, &json!("C:\\Users\\x\\proj")), "proj");
    }
    #[test]
    fn idea_notes() {
        let t = "---\r\ncollection: Food\r\ntype: plan\r\nwhere: Somewhere\r\ntags: [\"a\"]\r\ncreated: \"2026-11-01\"\r\n---\r\n# Pizza place \r\nhttps://www.google.com/maps/search/?api=1&query=Caf%C3%A9+Roma)\r\n";
        let n = parse_note(t, "p.md", "stem").unwrap();
        assert_eq!((n["title"].as_str(), n["collection"].as_str(), n["place"].as_str(), n["created"].as_str()), (Some("Pizza place"), Some("Food"), Some("Café Roma"), Some("2026-11-01")));
        let n = parse_note("---\ntype: plan\nwhere: Park\n---\nno title", "p.md", "stem").unwrap();
        assert_eq!((n["title"].as_str(), n["collection"].as_str(), n["place"].as_str()), (Some("stem"), Some("—"), Some("Park")));
        assert!(n.get("summary").is_none() && parse_note("# no front matter", "p", "s").is_none());
    }
    #[test]
    fn receiver_auth() {
        let k = [b'k'; 32];
        let s = art_core::remote::sign(&k, "POST", "/cmd", 1000, "abcdefgh", "{}");
        assert!(!receiver::verify(&k, "POST", "/cmd", 1000, "abcdefgh", "{\"x\":1}", &s, 1000), "body changed");
        assert!(!receiver::verify(&k, "POST", "/cmd", 1000, "abcdefgh", "{}", &s, 1000 + 30001), "stale");
        assert!(receiver::verify(&k, "POST", "/cmd", 1000, "abcdefgh", "{}", &s, 1000), "good");
        assert!(!receiver::verify(&k, "POST", "/cmd", 1000, "abcdefgh", "{}", &s, 1000), "replayed");
        assert!(!receiver::verify(&k, "POST", "/cmd", 1000, "short", "{}", &s, 1000), "nonce");
        let peers = json!({ "1.1.1.1": { "id": "a" }, "2.2.2.2": {} });
        assert_eq!(receiver::peer_for(&peers, "a", "9.9.9.9"), Some(json!({ "id": "a" })));
        assert_eq!(receiver::peer_for(&peers, "b", "2.2.2.2"), Some(json!({})));
        assert!(receiver::peer_for(&peers, "b", "9.9.9.9").is_none());
    }
    #[test]
    fn dib_pictures() {
        // 2x2, 24-bit, bottom-up: rows padded to 8 bytes; bottom row blue/green, top row red/white
        let mut d = vec![0u8; 40];
        d[0] = 40; d[4] = 2; d[8] = 2; d[12] = 1; d[14] = 24;
        d.extend_from_slice(&[255, 0, 0, 0, 255, 0, 0, 0, 0, 0, 255, 255, 255, 255, 0, 0]);
        let (w, h, px) = clip::rgba(&d).unwrap();
        assert_eq!((w, h), (2, 2));
        assert_eq!(&px[..8], &[255, 0, 0, 255, 255, 255, 255, 255]); // top row first
        assert_eq!(&px[8..12], &[0, 0, 255, 255]);
        let (tw, th, t) = clip::scale(w, h, &px, 1);
        assert_eq!((tw, th, t[3]), (1, 1, 255));
        assert!(clip::rgba(&d[..50]).is_none());
    }
    #[test]
    fn js_values() {
        assert_eq!(js_string(&Value::Null), "undefined");
        assert_eq!(js_string(&json!(["a", 1])), "a,1");
        assert!(truthy(&json!("x")) && !truthy(&json!("")) && !truthy(&json!(0)) && truthy(&json!({})));
    }
}

/// what a "launch" tile runs on this device: house.json "launch"[name] = { exe, args? }
fn launch_spec(house: &Value, name: &str) -> Option<(String, Vec<String>)> {
    let l = house.get("launch")?.get(name)?;
    let exe = l.get("exe")?.as_str().filter(|e| !e.is_empty())?.to_string();
    let args = l.get("args").and_then(|v| v.as_array()).map(|v| v.iter().map(|x| x.as_str().map(String::from).unwrap_or_else(|| x.to_string())).collect()).unwrap_or_default();
    Some((exe, args))
}

#[cfg(test)]
mod launch_tests {
    use super::*;
    #[test]
    fn launch_reads_only_this_devices_map() {
        let h = serde_json::json!({ "launch": { "Flux": { "exe": "flux.scr", "args": ["/s"] }, "Bad": { "exe": "" } } });
        assert_eq!(launch_spec(&h, "Flux"), Some(("flux.scr".into(), vec!["/s".into()])));
        assert_eq!(launch_spec(&h, "Bad"), None);
        assert_eq!(launch_spec(&h, "Other"), None);
        assert_eq!(launch_spec(&serde_json::json!({}), "Flux"), None);
    }
}

#[cfg(test)]
mod vis_tests {
    #[test]
    fn vis_sends_one_word_to_localhost() {
        let r = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        r.set_read_timeout(Some(std::time::Duration::from_secs(2))).unwrap();
        assert!(super::receiver::vis_send("lock on", r.local_addr().unwrap().port()));
        let mut b = [0u8; 32];
        let (n, _) = r.recv_from(&mut b).unwrap();
        assert_eq!(&b[..n], b"lock on");
        assert!(super::receiver::VIS.contains(&"prev") && !super::receiver::VIS.contains(&"rm -rf"));
    }
}

#[cfg(test)]
mod vis_status_tests {
    #[test]
    fn status_reads_projectm_or_false() { tauri::async_runtime::block_on(async {
        let r = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = r.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut b = [0u8; 16];
            let (_, from) = r.recv_from(&mut b).unwrap();
            r.send_to(br#"{"projectm":true,"locked":true,"follow":true,"group":"g","preset":"p"}"#, from).unwrap();
        });
        assert_eq!(super::receiver::vis_status(port).await, serde_json::json!({ "locked": true, "follow": true, "preset": "p" }));
        let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap(); // nobody answers
        assert_eq!(super::receiver::vis_status(silent.local_addr().unwrap().port()).await, serde_json::json!(false));
    }) }
}

#[cfg(test)]
mod launch_buttons_tests {
    #[test]
    fn only_the_two_apps() {
        assert!(super::receiver::launch_path("flux_music").unwrap().ends_with("ART Flux Music/flux-music.exe"));
        assert!(super::receiver::launch_path("projectm").unwrap().ends_with("ART projectM/projectm-music.exe"));
        assert!(super::receiver::launch_path("../cmd").is_none() && super::receiver::launch_path("").is_none());
    }
}

#[cfg(test)]
mod follow_tests {
    #[test]
    fn follow_words() {
        use super::receiver::follow_next as f;
        assert!(f("follow on", false) && f("follow on", true) && !f("follow off", true) && f("follow", false) && !f("follow", true));
    }
}

/// only the Global Player's own commands go out (main.cjs GP_OK)
pub fn gp_allowed(cmd: &Value) -> Option<Value> {
    let (field, ok): (&str, &[&str]) = match cmd["type"].as_str()? {
        "key" => ("key", &["play_pause", "play", "pause", "stop", "next", "previous"]),
        "vis" => ("vis", &["next", "prev", "lock on", "lock off", "follow on", "follow off"]),
        "launch" => ("app", &["flux_music", "projectm"]),
        _ => return None,
    };
    let v = cmd[field].as_str().filter(|v| ok.contains(v))?;
    Some(json!({ "type": cmd["type"], field: v }))
}
#[cfg(test)]
mod gp_tests {
    use serde_json::json;
    #[test]
    fn only_global_player_commands() {
        assert_eq!(super::gp_allowed(&json!({ "type": "vis", "vis": "lock on", "x": 1 })), Some(json!({ "type": "vis", "vis": "lock on" })));
        assert!(super::gp_allowed(&json!({ "type": "text", "text": "x" })).is_none() && super::gp_allowed(&json!({ "type": "key", "key": "home" })).is_none());
        assert!(super::gp_allowed(&json!({ "type": "launch", "app": "cmd" })).is_none());
    }
}

