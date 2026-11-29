// Runs electron/preload.cjs unchanged inside Tauri: a stand-in `require('electron')` whose ipcRenderer goes to the Rust
// `ipc` command (invoke/send) and to Tauri events (on/off). Rust emits every event as an array of the listener's args.
(() => {
  const T = () => window.__TAURI_INTERNALS__
  // binary chunks (the mic's PCM) travel as plain byte arrays
  const plain = (a) => a instanceof ArrayBuffer ? Array.from(new Uint8Array(a))
    : ArrayBuffer.isView(a) ? Array.from(new Uint8Array(a.buffer, a.byteOffset, a.byteLength)) : a
  const unlisten = new Map()
  const ipcRenderer = {
    invoke: (ch, ...a) => T().invoke('ipc', { ch, a: a.map(plain) }),
    send: (ch, ...a) => { T().invoke('ipc', { ch, a: a.map(plain) }).catch(() => {}) },
    on: (ch, fn) => {
      // this window's events: the shell targets a page with emit_to(label), or every page with emit()
      unlisten.set(fn, window.__TAURI__.webviewWindow.getCurrentWebviewWindow().listen(ch,(e) => fn({}, ...(Array.isArray(e.payload) ? e.payload : [e.payload]))))
      return ipcRenderer
    },
    off: (_ch, fn) => { unlisten.get(fn)?.then((u) => u()); unlisten.delete(fn); return ipcRenderer },
  }
  const contextBridge = { exposeInMainWorld: (k, v) => { window[k] = v } }
  const require = (n) => (n === 'electron' ? { ipcRenderer, contextBridge } : {})
  // electron/preload.cjs, in its own scope (it declares its own contextBridge/ipcRenderer)
  ;((require) => {
  /*PRELOAD*/
  })(require)
})()
