//! Rust side of the host-core link.
//!
//! The Electron main process talks to the Rust `host-core` binary through
//! `@pi-desktop/host-runtime` (packages/host-runtime/src/host-process.ts): one
//! JSON-RPC 2.0 request per line on stdin, one JSON object per line on stdout,
//! stderr for logs. This module is the same client in Rust, so the shell owns
//! the transport instead of shipping a Node process to own it.
//!
//! Protocol facts taken from that file, not invented here:
//!   * request envelope `{ jsonrpc: "2.0", id, method, params }` + "\n"
//!   * first call is `app.handshake` with `{ protocolVersion }`
//!   * responses carry `id`; anything without one is a push notification
//!     (turn events, host status) and is forwarded to the renderer as-is.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{oneshot, Mutex};

/// `PROTOCOL_VERSION` in packages/shared/src/protocol.ts.
pub const PROTOCOL_VERSION: u64 = 11;

/// A failed host call, shaped like `AppError` in packages/shared/src/errors.ts
/// so the renderer can still branch on `PROTOCOL_MISMATCH`, `NOT_FOUND`,
/// `HOST_OVERLOADED`. host-core reports the machine-readable token in
/// `error.data.errorCode`; the JSON-RPC number alone is not enough.
#[derive(Debug, Clone)]
pub struct HostError {
    pub code: String,
    pub message: String,
    pub details: Value,
    pub retriable: bool,
}

impl HostError {
    pub fn local(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            details: Value::Null,
            retriable: false,
        }
    }

    /// `{"code":-32601,"message":"...","data":{"errorCode":"NOT_FOUND",...}}`
    fn from_rpc(error: &Value) -> Self {
        let data = error.get("data").cloned().unwrap_or(Value::Null);
        let code = data
            .get("errorCode")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or_else(|| {
                error
                    .get("code")
                    .and_then(|v| v.as_i64())
                    .map(|code| format!("HOST_{code}"))
            })
            .unwrap_or_else(|| "INTERNAL".to_string());
        let message = error
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("host-core returned an error")
            .to_string();
        let retriable = data
            .get("retriable")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        Self {
            code,
            message,
            details: data,
            retriable,
        }
    }
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

pub struct Inner {
    stdin: Mutex<ChildStdin>,
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value, HostError>>>>,
    next_id: AtomicU64,
    dead: AtomicBool,
}

pub struct HostClient {
    inner: Arc<Inner>,
    child: Mutex<Option<Child>>,
}

impl HostClient {
    /// Spawn the sidecar and start pumping its stdout. Never blocks on the
    /// handshake: a host that dies during boot must not stall the window.
    pub async fn spawn(app: tauri::AppHandle, binary: PathBuf, data_dir: PathBuf) -> Result<Arc<Self>, String> {
        std::fs::create_dir_all(&data_dir).map_err(|e| format!("cannot create {}: {e}", data_dir.display()))?;

        let mut command = Command::new(&binary);
        command
            .env("PI_DESKTOP_DATA_DIR", &data_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = command
            .spawn()
            .map_err(|e| format!("cannot start {}: {e}", binary.display()))?;

        let stdin = child.stdin.take().ok_or("host-core stdin unavailable")?;
        let stdout = child.stdout.take().ok_or("host-core stdout unavailable")?;
        let stderr = child.stderr.take();

        let inner = Arc::new(Inner {
            stdin: Mutex::new(stdin),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            dead: AtomicBool::new(false),
        });

        let client = Arc::new(Self {
            inner: inner.clone(),
            child: Mutex::new(Some(child)),
        });

        // stdout pump: responses resolve the pending call, notifications go to
        // the renderer on the same `pi-event` stream the bridge listens to.
        {
            let inner = inner.clone();
            let app = app.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                loop {
                    match lines.next_line().await {
                        Ok(Some(line)) => {
                            if line.trim().is_empty() {
                                continue;
                            }
                            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                                eprintln!("[pi-shell] host-core non-JSON stdout: {line}");
                                continue;
                            };
                            if let Some(id) = message.get("id").and_then(|v| v.as_u64()) {
                                if let Some(tx) = inner.pending.lock().await.remove(&id) {
                                    let outcome = match message.get("error") {
                                        Some(error) if !error.is_null() => {
                                            Err(HostError::from_rpc(error))
                                        }
                                        _ => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                                    };
                                    let _ = tx.send(outcome);
                                }
                                continue;
                            }
                            if let Some(method) = message.get("method").and_then(|v| v.as_str()) {
                                let Some(channel) = crate::bridge::event_channel_for(method) else {
                                    eprintln!("[pi-shell] unmapped host push: {method}");
                                    continue;
                                };
                                let payload = json!({
                                    "channel": channel,
                                    "args": [message.get("params").cloned().unwrap_or(Value::Null)],
                                });
                                let _ = app.emit_event(payload);
                            }
                        }
                        Ok(None) => break,
                        Err(error) => {
                            eprintln!("[pi-shell] host-core stdout error: {error}");
                            break;
                        }
                    }
                }
                inner.dead.store(true, Ordering::SeqCst);
                let pending = std::mem::take(&mut *inner.pending.lock().await);
                for (_, tx) in pending {
                    let _ = tx.send(Err(HostError::local("HOST_UNAVAILABLE", "host-core exited")));
                }
                let _ = app.emit_event(json!({
                    "channel": "pi-desktop/app/event/hostStatus",
                    "args": [{"ok": false, "message": "host-core exited"}],
                }));
            });
        }

        if let Some(stderr) = stderr {
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    eprintln!("[host-core] {line}");
                }
            });
        }

        // Handshake mirrors HostProcess: without it the host rejects methods.
        match client
            .call("app.handshake", json!({ "protocolVersion": PROTOCOL_VERSION }))
            .await
        {
            Ok(version) => eprintln!("[pi-shell] host-core handshake ok: {version}"),
            Err(error) => eprintln!("[pi-shell] host-core handshake failed: {error}"),
        }

        Ok(client)
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value, HostError> {
        if self.inner.dead.load(Ordering::SeqCst) {
            return Err(HostError::local("HOST_UNAVAILABLE", "host-core is not running"));
        }
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.inner.pending.lock().await.insert(id, tx);

        let mut line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .map_err(|e| HostError::local("INTERNAL", e.to_string()))?;
        line.push('\n');
        {
            let mut stdin = self.inner.stdin.lock().await;
            stdin
                .write_all(line.as_bytes())
                .await
                .map_err(|e| HostError::local("HOST_UNAVAILABLE", format!("write to host-core failed: {e}")))?;
            stdin
                .flush()
                .await
                .map_err(|e| HostError::local("HOST_UNAVAILABLE", format!("flush to host-core failed: {e}")))?;
        }

        match tokio::time::timeout(Duration::from_secs(60), rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(HostError::local("HOST_UNAVAILABLE", "host-core dropped the request")),
            Err(_) => {
                self.inner.pending.lock().await.remove(&id);
                Err(HostError {
                    code: "TIMEOUT".to_string(),
                    message: format!("host-core call timed out: {method}"),
                    details: json!({ "method": method }),
                    retriable: true,
                })
            }
        }
    }

    pub async fn shutdown(&self) {
        self.inner.dead.store(true, Ordering::SeqCst);
        let mut guard = self.child.lock().await;
        if let Some(mut child) = guard.take() {
            let _ = child.kill().await;
        }
    }
}

/// Managed state: the shell boots even when the sidecar is missing, so this is
/// an `Option` the router turns into a clear error message.
#[derive(Default)]
pub struct HostState(pub Mutex<Option<Arc<HostClient>>>);

/// The data directory the sidecar and the shell share (`PI_DESKTOP_DATA_DIR`),
/// so shell-owned files such as `sidebar-preferences.json` land beside the ones
/// the Electron build writes and survive switching between the two.
pub struct Paths(pub PathBuf);

impl HostState {
    pub async fn client(&self) -> Result<Arc<HostClient>, String> {
        self.0
            .lock()
            .await
            .clone()
            .ok_or_else(|| "host-core is not running (sidecar binary not found)".to_string())
    }
}

/// Same search order as `resolveHostBinary()` in
/// apps/desktop/electron/main/host-process.ts, plus the installed layout so a
/// checkout can drive an already-installed host while iterating.
pub fn resolve_binary() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("PI_DESKTOP_HOST_CORE") {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Some(path);
        }
    }
    let exe = if cfg!(windows) {
        "pi-desktop-host-core.exe"
    } else {
        "pi-desktop-host-core"
    };
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(current) = std::env::current_exe() {
        if let Some(dir) = current.parent() {
            candidates.push(dir.join("bin").join(exe));
            candidates.push(dir.join(exe));
            // target/{debug,release}/pi-desktop-shell.exe -> repo root
            for up in [3usize, 4, 5] {
                let mut probe = dir.to_path_buf();
                for _ in 0..up {
                    probe = match probe.parent() {
                        Some(parent) => parent.to_path_buf(),
                        None => break,
                    };
                }
                candidates.push(probe.join("target").join("debug").join(exe));
                candidates.push(probe.join("target").join("release").join(exe));
            }
        }
    }
    if cfg!(windows) {
        candidates.push(PathBuf::from(format!(
            r"C:\Program Files\PI-Desktop\resources\bin\{exe}"
        )));
    }
    candidates.into_iter().find(|candidate| candidate.is_file())
}

pub fn default_data_dir() -> PathBuf {
    if let Ok(explicit) = std::env::var("PI_DESKTOP_DATA_DIR") {
        return PathBuf::from(explicit);
    }
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_else(|_| ".".to_string());
    Path::new(&home).join(".pi-desktop")
}

/// Emits on the bridge's single event stream. Kept as an extension so the shim
/// contract (`{ channel, args }`) lives in one place.
pub trait EmitEvent {
    fn emit_event(&self, payload: Value) -> Result<(), String>;
}

impl EmitEvent for tauri::AppHandle {
    fn emit_event(&self, payload: Value) -> Result<(), String> {
        use tauri::Emitter;
        self.emit("pi-event", payload).map_err(|e| e.to_string())
    }
}
