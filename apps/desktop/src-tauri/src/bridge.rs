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
use tauri::{AppHandle, Manager, State};

use crate::chrome;
use crate::host::{EmitEvent, HostError, HostState};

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
const fn node_platform() -> &'static str {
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
        // Installed font families; the Electron build shells out to DirectWrite
        // through a native helper. Empty is honest: Settings falls back to the
        // bundled list instead of offering font names this shell cannot apply.
        "pi-desktop/app/systemFonts" => Ok(json!([])),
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
        "pi-desktop/window/closeBehavior/get" => Ok(json!({
            "behavior": "quit",
            "supported": true,
        })),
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
        // overlap the conversation. The Tauri window keeps its size and the
        // renderer's own in-flow panel covers the same ground, so the
        // reservation is acknowledged without a native resize.
        "pi-desktop/window/setWorkPanelReservation" => Ok(Value::Null),
        // No native application menu is ported yet; acknowledging readiness
        // keeps the shell from treating the missing menu as a failed boot.
        "pi-desktop/menu/rendererReady" => Ok(json!(true)),
        "pi-desktop/updates/getState" => Ok(json!({
            "mode": "manual",
            "preference": "manual",
            "defaultPreference": "manual",
            "automaticSupported": false,
            "status": "idle",
            "currentVersion": app.package_info().version.to_string(),
        })),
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
