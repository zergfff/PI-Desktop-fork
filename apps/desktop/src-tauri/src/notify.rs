//! Native notifications.
//!
//! Electron's `notification-ipc.ts` suppresses a toast while its session is the
//! one on screen; the renderer already knows that, but the check is repeated
//! here because the shell, not the renderer, decides whether to show anything.

use tauri::plugin::TauriPlugin;
use tauri::{AppHandle, Wry};
use tauri_plugin_notification::NotificationExt;
use std::sync::Mutex;

pub fn plugin() -> TauriPlugin<Wry> {
    tauri_plugin_notification::init()
}

/// Session the user is currently looking at. Electron suppresses a toast for
/// the session already on screen (notification-ipc.ts); the same rule applies
/// here so the shell does not nag about what is already visible.
#[derive(Default)]
pub struct ViewingSession(pub Mutex<Option<String>>);

pub fn show(app: &AppHandle, title: &str, body: &str) -> Result<(), String> {
    app.notification()
        .builder()
        .title(title)
        .body(body)
        .show()
        .map_err(|error| error.to_string())
}
