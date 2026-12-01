//! Frameless window chrome.
//!
//! The renderer draws its own minimize/maximize/close band on Windows and Linux
//! (`apps/desktop/src/components/WindowControls.tsx`) and calls the
//! `pi-desktop/window/control` channel. The Electron main process answered that
//! with BrowserWindow methods plus a maximize/fullscreen interlock
//! (apps/desktop/electron/main/ipc/window-ipc.ts:183). Tauri's equivalents are
//! on `WebviewWindow`; the interlock does not apply here because the window is
//! frameless and has no native fullscreen path from this channel.

use serde_json::{json, Value};
use tauri::WebviewWindow;

fn state(window: &WebviewWindow) -> Result<Value, String> {
    Ok(json!({
        "maximized": window.is_maximized().map_err(|e| e.to_string())?,
        // No vibrancy surface outside macOS; the renderer must not read
        // "not applicable" as "translucent" (same contract as Electron).
        "macosWindowTranslucency": false,
    }))
}

pub fn control(window: &WebviewWindow, action: &str) -> Result<Value, String> {
    match action {
        "getState" => {}
        "minimize" => window.minimize().map_err(|e| e.to_string())?,
        "toggleMaximize" => {
            if window.is_maximized().map_err(|e| e.to_string())? {
                window.unmaximize().map_err(|e| e.to_string())?;
            } else {
                window.maximize().map_err(|e| e.to_string())?;
            }
        }
        "close" => window.close().map_err(|e| e.to_string())?,
        other => return Err(format!("unsupported window control action: {other}")),
    }
    state(window)
}

/// Backs the drag shim in `src/shim.js`: WebView2 ignores `-webkit-app-region`,
/// so dragging is an explicit window op instead of a CSS side effect.
#[tauri::command]
pub async fn pi_start_drag(window: WebviewWindow) -> Result<(), String> {
    window.start_dragging().map_err(|e| e.to_string())
}
