//! Shell-owned window lifecycle state.
//!
//! Two files are shared with the Electron build so switching between them keeps
//! the user's choice: `close-behavior.json` (a JSON string, see
//! apps/desktop/electron/main/window-preferences.ts:47) and the dismissed
//! update reminder. Everything else here is in-memory: a lifecycle dialog is
//! drawn by the renderer, and only the request id needs remembering.

use serde_json::json;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

pub const CLOSE_BEHAVIOR_FILE: &str = "close-behavior.json";
pub const DISMISSED_UPDATE_FILE: &str = "update-dismissed.json";

fn read_json_string(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<String>(&raw).ok()
}

fn write_atomic(path: &Path, contents: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let temp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&temp, contents).map_err(|error| error.to_string())?;
    std::fs::rename(&temp, path).map_err(|error| {
        let _ = std::fs::remove_file(&temp);
        error.to_string()
    })
}

/// `"quit"` is the shipped default: a frame with no tray must be closable
/// without a dialog the user never chose.
pub fn read_close_behavior(data_dir: &Path) -> String {
    match read_json_string(&data_dir.join(CLOSE_BEHAVIOR_FILE)).as_deref() {
        Some("ask") => "ask".to_string(),
        Some("tray") => "tray".to_string(),
        _ => "quit".to_string(),
    }
}

pub fn write_close_behavior(data_dir: &Path, behavior: &str) -> Result<(), String> {
    if !matches!(behavior, "ask" | "tray" | "quit") {
        return Err("invalid close behaviour".into());
    }
    write_atomic(
        &data_dir.join(CLOSE_BEHAVIOR_FILE),
        &serde_json::to_string(behavior).unwrap_or_else(|_| "\"quit\"".into()),
    )
}

pub fn read_dismissed_update(data_dir: &Path) -> Option<String> {
    read_json_string(&data_dir.join(DISMISSED_UPDATE_FILE))
}

pub fn write_dismissed_update(data_dir: &Path, version: Option<&str>) -> Result<(), String> {
    match version {
        Some(version) => write_atomic(
            &data_dir.join(DISMISSED_UPDATE_FILE),
            &serde_json::to_string(version).unwrap_or_else(|_| "\"\"".into()),
        ),
        None => {
            let path = data_dir.join(DISMISSED_UPDATE_FILE);
            match std::fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error.to_string()),
            }
        }
    }
}

/// Request the renderer is currently drawing a lifecycle dialog for. Keyed by
/// request id so a late answer cannot act on a newer request.
#[derive(Default)]
pub struct PendingDialogs(pub Mutex<HashMap<String, String>>);

impl PendingDialogs {
    pub fn insert(&self, request_id: &str, kind: &str) {
        if let Ok(mut pending) = self.0.lock() {
            pending.insert(request_id.to_string(), kind.to_string());
        }
    }

    pub fn take(&self, request_id: &str) -> Option<String> {
        self.0.lock().ok()?.remove(request_id)
    }
}

/// Payload the renderer expects on `pi-desktop/window/event/lifecycleDialogRequest`
/// (api.ts:onLifecycleDialogRequest) — shape kept identical to Electron's.
pub fn lifecycle_request_payload(request_id: &str, kind: &str) -> serde_json::Value {
    json!({ "requestId": request_id, "kind": kind })
}

/// The webview zoom factor the shell applied. Tauri can set zoom but not read
/// it back, so the shell tracks the level it last set (0.0 means "untouched").
#[derive(Default)]
pub struct ZoomLevel(pub Mutex<f32>);
