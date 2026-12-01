//! The single IPC entry point for the renderer.
//!
//! `apps/desktop/electron/preload/index.ts` exposes one generic bridge —
//! `invoke(channel, ...args)` over a whitelisted channel table
//! (packages/shared/src/protocol.ts) — and `apps/desktop/src/lib/api.ts` funnels
//! every renderer call through it. That single seam is why this shell can keep
//! the renderer untouched: one command, one channel string, one router.
//!
//! Three kinds of channel live here:
//!   * shell-owned   — window chrome, app identity, quit; implemented in Rust.
//!   * host-rpc      — a straight forward to the same JSON-RPC method the
//!                     Electron handler called; see `PASSTHROUGH`.
//!   * not ported    — everything still living in the Electron main process.
//!                     They return `UNSUPPORTED` with the channel in the message
//!                     so a missing port is visible in the UI and countable in
//!                     the logs instead of silently resolving to `undefined`.

use serde::Serialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Manager, State};

use crate::chrome;
use crate::fonts;
use crate::host::{EmitEvent, HostError, HostState, Paths};
use crate::notify;
use crate::shell;
use crate::updates;

/// Mirrors `AppError` in packages/shared/src/errors.ts, which is exactly what
/// the renderer's `invoke()` wrapper reads (`api.ts:373`). Tauri serialises the
/// command's error type into the rejection payload, so this struct *is* the wire
/// contract: dropping `code` here would collapse `PROTOCOL_MISMATCH`,
/// `HOST_OVERLOADED` and `NOT_FOUND` into one indistinguishable "出错了".
#[derive(Debug, Serialize)]
pub struct AppError {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    pub retriable: bool,
}

impl AppError {
    fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            details: None,
            retriable: false,
        }
    }

    fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }
}

impl From<HostError> for AppError {
    fn from(error: HostError) -> Self {
        Self {
            code: error.code,
            message: error.message,
            details: Some(error.details),
            retriable: error.retriable,
        }
    }
}

/// `process.platform` spelling, not `std::env::consts::OS`: the renderer
/// compares against "win32"/"darwin" (src/main.tsx:30, WindowControls.tsx:18).
pub const fn node_platform() -> &'static str {
    if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
}

/// Channels whose Electron handler is a near 1:1 forward to the Rust host.
/// `(channel, host method)`. Every method here was checked against the dispatch
/// table in crates/host-core/src/rpc/mod.rs — a wrong name shows up in the UI as
/// `method not found`, which is how `project.get` was caught.
/// Argument shaping the Electron handler performed is noted where it exists;
/// anything not listed here has not been ported yet.
const PASSTHROUGH: &[(&str, &str)] = &[
    ("pi-desktop/app/health", "app.health"),
    ("pi-desktop/app/getOnboarding", "app.getOnboarding"),
    ("pi-desktop/settings/get", "settings.get"),
    ("pi-desktop/settings/set", "settings.set"),
    ("pi-desktop/session/list", "session.list"),
    ("pi-desktop/session/get", "session.get"),
    ("pi-desktop/session/create", "session.create"),
    ("pi-desktop/session/delete", "session.delete"),
    ("pi-desktop/session/rename", "session.rename"),
    // session-ipc.ts forwards the same {query, offset} payload.
    ("pi-desktop/session/search", "search.sessions"),
    // workspace-ipc.ts:251 forwards to `projects.list`; `project.get` is
    // `workspace.get` plus Electron-only "auto-open the dev bundle" shaping.
    ("pi-desktop/project/list", "projects.list"),
    ("pi-desktop/project/get", "workspace.get"),
    ("pi-desktop/providers/list", "providers.list"),
    ("pi-desktop/providers/listModels", "providers.listModels"),
    ("pi-desktop/plugin/list", "plugins.list"),
    ("pi-desktop/plans/pending", "plans.pending"),
    ("pi-desktop/notification/list", "notification.list"),
];

fn passthrough_method(channel: &str) -> Option<&'static str> {
    PASSTHROUGH
        .iter()
        .find(|(name, _)| *name == channel)
        .map(|(_, method)| *method)
}

#[tauri::command]
pub async fn pi_invoke(
    app: AppHandle,
    state: State<'_, HostState>,
    channel: String,
    args: Vec<Value>,
) -> Result<Value, AppError> {
    let first = args.first().cloned().unwrap_or(Value::Null);

    match channel.as_str() {
        "pi-desktop/app/getVersion" => {
            let host = state.0.lock().await.clone();
            let (host_version, host_protocol) = match host {
                Some(client) => match client.call("app.getVersion", json!({})).await {
                    Ok(info) => (
                        info.get("version").and_then(|v| v.as_str()).map(str::to_string),
                        info.get("protocolVersion").and_then(|v| v.as_u64()),
                    ),
                    Err(error) => {
                        eprintln!("[pi-shell] app.getVersion via host failed: {error}");
                        (None, None)
                    }
                },
                None => (None, None),
            };
            Ok(json!({
                "name": "PI-Desktop",
                "version": app.package_info().version.to_string(),
                "protocolVersion": crate::host::PROTOCOL_VERSION,
                "hostProtocolVersion": host_protocol,
                "hostVersion": host_version,
                "platform": node_platform(),
                "arch": std::env::consts::ARCH,
            }))
        }
        "pi-desktop/app/quit" => {
            if let Some(client) = state.0.lock().await.clone() {
                client.shutdown().await;
            }
            app.exit(0);
            Ok(Value::Null)
        }
        // Installed font families, read from the Windows font key (Electron used
        // a native helper for the same list).
        "pi-desktop/app/systemFonts" => Ok(json!(fonts::installed_font_families())),
        "pi-desktop/window/control" => {
            let action = first
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let window = app
                .get_webview_window("main")
                .ok_or_else(|| AppError::new("INTERNAL", "main window missing"))?;
            chrome::control(&window, &action).map_err(|error| AppError::new("INTERNAL", error))
        }
        "pi-desktop/window/closeBehavior/get" => {
            let paths = app.state::<Paths>();
            Ok(json!({
                "behavior": shell::read_close_behavior(&paths.0),
                "supported": true,
            }))
        }
        "pi-desktop/window/closeBehavior/set" => {
            let paths = app.state::<Paths>();
            let behavior = first
                .get("behavior")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            shell::write_close_behavior(&paths.0, behavior)
                .map_err(|error| AppError::new("INVALID_ARGUMENT", error))?;
            Ok(json!({ "behavior": behavior }))
        }
        // The renderer draws the quit/close dialog; the answer comes back through
        // `window/lifecycleDialog/respond` and is matched against the pending id.
        "pi-desktop/window/lifecycleDialog/respond" => {
            let request_id = first
                .get("requestId")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let choice = first
                .get("choice")
                .and_then(|v| v.as_str())
                .unwrap_or("cancel")
                .to_string();
            let known = app
                .state::<shell::PendingDialogs>()
                .take(&request_id)
                .is_some();
            if !known {
                return Ok(json!({ "accepted": false }));
            }
            match choice.as_str() {
                "tray" => {
                    if let Some(window) = app.get_webview_window("main") {
                        let _ = window.hide();
                    }
                }
                "quit" | "confirm" => app.exit(0),
                _ => {}
            }
            Ok(json!({ "accepted": true }))
        }
        // The renderer recomputes the window background on every theme change;
        // Electron painted the native window, here the webview's own background
        // colour is the equivalent surface.
        "pi-desktop/window/setBackgroundColor" => {
            let dark = first
                .get("theme")
                .and_then(|v| v.as_str())
                .map(|theme| theme != "light")
                .unwrap_or(true);
            if let Some(window) = app.get_webview_window("main") {
                let color = if dark { (24u8, 24u8, 24u8, 255u8) } else { (255, 255, 255, 255) };
                window
                    .set_background_color(Some(tauri::window::Color(color.0, color.1, color.2, color.3)))
                    .map_err(|error| AppError::new("INTERNAL", error.to_string()))?;
            }
            Ok(Value::Null)
        }
        // Electron grew/shrunk the native window so the docked panel would not
        // overlap the conversation. The Tauri window keeps its size — the dock is
        // in-flow, not an overlay — so the request is echoed back with a zero
        // reservation and the renderer keeps its own budget arithmetic.
        "pi-desktop/window/setWorkPanelReservation" => {
            let requested = first
                .get("width")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0)
                .round() as i64;
            Ok(json!({ "requested": requested, "reserved": 0 }))
        }
        // No native application menu is ported yet; acknowledging readiness
        // keeps the shell from treating the missing menu as a failed boot.
        "pi-desktop/menu/rendererReady" => Ok(json!(true)),
        // Menu-equivalent actions the renderer can invoke directly (zoom, window
        // state, reload). Electron routed these through `executeNativeMenuAction`
        // so the maximize/fullscreen interlock lived in one place.
        "pi-desktop/menu/nativeAction" => {
            let action = first
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let window = app
                .get_webview_window("main")
                .ok_or_else(|| AppError::new("INTERNAL", "main window missing"))?;
            let mut maximized = window.is_maximized().unwrap_or(false);
            let mut full_screen = window.is_fullscreen().unwrap_or(false);
            match action.as_str() {
                "minimize" => window.minimize().map_err(|e| AppError::new("INTERNAL", e.to_string()))?,
                "toggleMaximize" => {
                    if maximized {
                        let _ = window.unmaximize();
                    } else {
                        let _ = window.maximize();
                    }
                    maximized = window.is_maximized().unwrap_or(false);
                }
                "toggleFullScreen" => {
                    let _ = window.set_fullscreen(!full_screen);
                    full_screen = window.is_fullscreen().unwrap_or(false);
                }
                "close" => {
                    let _ = window.close();
                }
                "zoomIn" => zoom_by(&app, &window, 0.1)?,
                "zoomOut" => zoom_by(&app, &window, -0.1)?,
                "resetZoom" => window.set_zoom(1.0).map_err(|e| AppError::new("INTERNAL", e.to_string()))?,
                "reload" => window.reload().map_err(|e| AppError::new("INTERNAL", e.to_string()))?,
                "restoreMainWindow" | "toggleMainWindow" => {
                    let _ = window.show();
                    let _ = window.unminimize();
                    let _ = window.set_focus();
                }
                // Clipboard/undo need the focused webview's input pipeline; the
                // renderer's own handlers already cover them.
                "undo" | "redo" | "cut" | "copy" | "paste" | "selectAll" => {}
                other => {
                    return Err(AppError::new(
                        "UNSUPPORTED",
                        format!("unsupported native menu action: {other}"),
                    ))
                }
            }
            Ok(json!({ "maximized": maximized, "fullScreen": full_screen }))
        }
        "pi-desktop/updates/getState" => {
            let cached = app.state::<updates::Cache>().0.lock().await.clone();
            if cached.is_null() {
                let paths = app.state::<Paths>();
                Ok(build_update_state(&app, &paths.0, "idle", None, None))
            } else {
                Ok(cached)
            }
        }
        "pi-desktop/updates/check" => {
            let current = app.package_info().version.to_string();
            let paths = app.state::<Paths>();
            let data_dir = paths.0.clone();
            let next = match updates::latest(&current).await {
                Ok(Some(release)) => {
                    build_update_state(&app, &data_dir, "available", Some(&release), None)
                }
                Ok(None) => build_update_state(&app, &data_dir, "up-to-date", None, None),
                Err(error) => build_update_state(&app, &data_dir, "error", None, Some(error)),
            };
            *app.state::<updates::Cache>().0.lock().await = next.clone();
            emit(&app, "pi-desktop/updates/event/state", vec![next.clone()]);
            Ok(next)
        }
        // Installing needs an artefact the Tauri bundle signs itself; until then
        // the honest answer is "open the releases page", not a fake progress bar.
        "pi-desktop/updates/download" | "pi-desktop/updates/install" => {
            let paths = app.state::<Paths>();
            let state = build_update_state(
                &app,
                &paths.0,
                "available",
                None,
                Some("in-app install is not enabled in this build; open the releases page".to_string()),
            );
            *app.state::<updates::Cache>().0.lock().await = state.clone();
            Ok(state)
        }
        "pi-desktop/updates/openReleases" => {
            tauri_plugin_opener::open_url(updates::RELEASES_PAGE, None::<&str>)
                .map_err(|error| AppError::new("INTERNAL", error.to_string()))?;
            Ok(Value::Null)
        }
        "pi-desktop/updates/dismiss" => {
            let paths = app.state::<Paths>();
            let version = first
                .get("version")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            shell::write_dismissed_update(&paths.0, version.as_deref())
                .map_err(|error| AppError::new("INTERNAL", error))?;
            let cached = app.state::<updates::Cache>().0.lock().await.clone();
            Ok(cached)
        }
        // ---- remaining shell-level channels ---------------------------------
        // Each of these replaces an Electron handler that owned a subsystem this
        // shell does not carry yet. They answer with the empties the renderer
        // already handles, so a boot is clean and the gap is documented instead
        // of surfacing as a red toast on every launch.
        "pi-desktop/window/lifecycleDialog/ready" => Ok(json!({ "ready": true })),
        "pi-desktop/tray/setSessionPreferences" => Ok(json!({ "ok": true })),
        "pi-desktop/notification/setViewingSession" => {
            let session_id = first
                .get("sessionId")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            if let Ok(mut viewing) = app.state::<notify::ViewingSession>().0.lock() {
                *viewing = session_id;
            }
            Ok(json!({ "ok": true }))
        }
        "pi-desktop/notification/showNative" => {
            let id = first.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let session_id = first.get("sessionId").and_then(|v| v.as_str()).unwrap_or("");
            let title = first.get("title").and_then(|v| v.as_str()).unwrap_or("").trim();
            let body = first.get("body").and_then(|v| v.as_str()).unwrap_or("").trim();
            if id.is_empty() || session_id.is_empty() || title.is_empty() {
                return Ok(json!({ "shown": false }));
            }
            // Nothing to announce about the session already on screen.
            let viewing = app
                .state::<notify::ViewingSession>()
                .0
                .lock()
                .map(|viewing| viewing.clone())
                .unwrap_or(None);
            if viewing.as_deref() == Some(session_id) {
                return Ok(json!({ "shown": false }));
            }
            match notify::show(&app, title, body) {
                Ok(()) => Ok(json!({ "shown": true })),
                Err(error) => {
                    eprintln!("[pi-shell] native notification failed: {error}");
                    Ok(json!({ "shown": false }))
                }
            }
        }
        "pi-desktop/plugin/session/active" => Ok(json!({ "ok": true })),
        // No plugin runtime in this shell yet: no themes, no views.
        "pi-desktop/plugin/themes" => Ok(json!([])),
        "pi-desktop/plugin/views" => Ok(json!([])),
        "pi-desktop/computer/grant/describe" => Ok(json!({ "grant": null })),
        // Voice is not ported: report a disabled catalog rather than failing, so
        // `start()` rejects with LIVE_DISABLED instead of a transport error.
        "pi-desktop/voice/live/status" => Ok(json!({
            "enabled": false,
            "settingsRevision": 0,
            "bindings": [],
            "call": null,
        })),
        // Modes are Markdown files under <data>/modes; the shell serves the
        // empty catalog until that store lands.
        "pi-desktop/modes/catalog" => {
            let paths = app.state::<Paths>();
            Ok(json!({
                "modes": [],
                "diagnostics": [],
                "directory": paths.0.join("modes").to_string_lossy(),
            }))
        }
        // Composer slash-commands merge plugins, skills, MCP and templates — all
        // Electron/Node surface. An empty catalog keeps the composer usable.
        "pi-desktop/composer/commands" => Ok(json!({ "commands": [] })),
        "pi-desktop/sidebar/preferences/get" => {
            let paths = app.state::<Paths>();
            read_sidebar_preferences(&paths.0)
        }
        "pi-desktop/sidebar/preferences/set" => {
            let paths = app.state::<Paths>();
            write_sidebar_preferences(&paths.0, &first)?;
            Ok(Value::Null)
        }
        other => {
            if let Some(method) = passthrough_method(other) {
                let client = state
                    .client()
                    .await
                    .map_err(|error| AppError::new("HOST_UNAVAILABLE", error))?;
                let params = match first {
                    Value::Null => json!({}),
                    value => value,
                };
                return client.call(method, params).await.map_err(AppError::from);
            }
            let message = format!("{other} is still served by the Electron main process");
            eprintln!("[pi-shell] PI_IPC_UNIMPLEMENTED: {other}");
            Err(AppError::new("UNSUPPORTED", message).with_details(json!({ "channel": other })))
        }
    }
}

/// Push a shell-originated event to the renderer (window state, menu commands).
pub fn emit(app: &AppHandle, channel: &str, args: Vec<Value>) {
    let _ = app.emit_event(json!({ "channel": channel, "args": args }));
}

/// Tauri can set a webview zoom factor but not read it back, so the shell keeps
/// the level it last applied and clamps it to the 0.3–3.0 range Electron's zoom
/// menu used.
fn zoom_by(app: &AppHandle, window: &tauri::WebviewWindow, delta: f32) -> Result<(), AppError> {
    let state = app.state::<shell::ZoomLevel>();
    let mut level = state
        .0
        .lock()
        .map_err(|_| AppError::new("INTERNAL", "zoom state poisoned"))?;
    let current = if *level <= 0.0 { 1.0 } else { *level };
    let next = (current + delta).clamp(0.3, 3.0);
    window
        .set_zoom(next as f64)
        .map_err(|error| AppError::new("INTERNAL", error.to_string()))?;
    *level = next;
    Ok(())
}

/// `UpdateState` (packages/shared/src/types/platform.ts:57). The shell only
/// offers manual delivery: it can detect a release and open the releases page,
/// not install one, so `mode` is always "manual" and `automaticSupported` false.
fn build_update_state(
    app: &AppHandle,
    data_dir: &Path,
    status: &str,
    release: Option<&updates::Release>,
    error: Option<String>,
) -> Value {
    let dismissed = shell::read_dismissed_update(data_dir);
    let mut state = json!({
        "mode": "manual",
        "preference": "manual",
        "defaultPreference": "manual",
        "automaticSupported": false,
        "status": status,
        "currentVersion": app.package_info().version.to_string(),
    });
    if let Some(release) = release {
        state["availableVersion"] = json!(release.version);
        state["manualReminder"] = json!(dismissed.as_deref() != Some(release.version.as_str()));
        if let Some(notes) = &release.notes {
            state["releaseNotes"] = json!(notes);
        }
    }
    if let Some(error) = error {
        state["error"] = json!(error);
    }
    state
}

/// Same file `electron/main/sidebar-preferences.ts` writes, in the shared data
/// directory, so switching between the Electron build and this shell keeps the
/// sidebar's open projects and per-item metadata.
const SIDEBAR_PREFERENCES_FILE: &str = "sidebar-preferences.json";
const SIDEBAR_PREFERENCES_MAX_BYTES: usize = 2 * 1024 * 1024;

/// A missing backup is `null`, not an error — the renderer treats null as "use
/// my defaults". A malformed one is an error: silently replacing it would throw
/// away the user's only copy.
fn read_sidebar_preferences(data_dir: &Path) -> Result<Value, AppError> {
    let path = data_dir.join(SIDEBAR_PREFERENCES_FILE);
    match std::fs::read_to_string(&path) {
        Ok(raw) => {
            let value: Value = serde_json::from_str(&raw)
                .map_err(|error| AppError::new("INTERNAL", format!("sidebar preferences damaged: {error}")))?;
            validate_sidebar_preferences(&value)?;
            Ok(value)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Value::Null),
        Err(error) => Err(AppError::new(
            "INTERNAL",
            format!("cannot read sidebar preferences: {error}"),
        )),
    }
}

fn validate_sidebar_preferences(value: &Value) -> Result<(), AppError> {
    let record = |item: Option<&Value>| matches!(item, Some(Value::Object(_)));
    let valid = value.is_object()
        && value
            .get("openProjectPaths")
            .map(|paths| matches!(paths, Value::Array(_)))
            .unwrap_or(false)
        && record(value.get("sessionMeta"))
        && record(value.get("projectMeta"))
        && record(value.get("sessionView"));
    if valid {
        Ok(())
    } else {
        Err(AppError::new("INVALID_ARGUMENT", "invalid sidebar preferences"))
    }
}

/// Write-then-rename so a crash mid-write cannot truncate the existing backup,
/// mirroring the atomic path in `sidebar-preferences.ts`.
fn write_sidebar_preferences(data_dir: &Path, value: &Value) -> Result<(), AppError> {
    validate_sidebar_preferences(value)?;
    let json = serde_json::to_string(value)
        .map_err(|error| AppError::new("INVALID_ARGUMENT", error.to_string()))?;
    if json.len() > SIDEBAR_PREFERENCES_MAX_BYTES {
        return Err(AppError::new(
            "INVALID_ARGUMENT",
            "sidebar preferences exceed the size limit",
        ));
    }
    std::fs::create_dir_all(data_dir)
        .map_err(|error| AppError::new("INTERNAL", format!("cannot create data dir: {error}")))?;
    let final_path = data_dir.join(SIDEBAR_PREFERENCES_FILE);
    let temp_path: PathBuf = data_dir.join(format!(
        ".sidebar-{}.tmp",
        std::process::id() as u64 * 1_000_000
            + std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|since| since.subsec_nanos() as u64)
                .unwrap_or_default()
    ));
    std::fs::write(&temp_path, json)
        .map_err(|error| AppError::new("INTERNAL", format!("cannot write sidebar preferences: {error}")))?;
    std::fs::rename(&temp_path, &final_path).map_err(|error| {
        let _ = std::fs::remove_file(&temp_path);
        AppError::new("INTERNAL", format!("cannot commit sidebar preferences: {error}"))
    })
}

/// Host-core speaks JSON-RPC method names; the renderer subscribes to protocol
/// event channels. Only pushes the shell already understands are mapped —
/// anything else is dropped rather than leaking a channel the renderer does not
/// listen on. Extend as phases land.
const EVENT_ROUTES: &[(&str, &str)] = &[
    ("plans.changed", "pi-desktop/plans/event/changed"),
    ("session.changed", "pi-desktop/session/event/changed"),
    ("notification.changed", "pi-desktop/notification/event/changed"),
    ("todos.changed", "pi-desktop/todos/event/changed"),
];

pub fn event_channel_for(method: &str) -> Option<&'static str> {
    EVENT_ROUTES
        .iter()
        .find(|(name, _)| *name == method)
        .map(|(_, channel)| *channel)
}
