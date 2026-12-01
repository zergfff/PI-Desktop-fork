//! System tray.
//!
//! Electron built the same surface in `electron/main/tray.ts` (session list,
//! unread badge, show/hide). This shell keeps the essentials — show/hide, the
//! three navigation commands, update check, quit — and emits the renderer's own
//! menu-command channel so the app reacts exactly as it does to a menu click.
//! The tray session list is deliberately absent: it needs the host's session
//! index and an unread badge, which is P4 work.

use serde_json::json;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager};

/// Channel the renderer subscribes to for menu commands (protocol.ts `menuCommand`).
const MENU_COMMAND_CHANNEL: &str = "pi-desktop/menu/event/command";

fn emit_command(app: &AppHandle, command: &str) {
    let _ = app.emit(
        "pi-event",
        json!({ "channel": MENU_COMMAND_CHANNEL, "args": [{ "command": command }] }),
    );
}

fn show_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

fn toggle_window(app: &AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let visible = window.is_visible().unwrap_or(false);
    let minimized = window.is_minimized().unwrap_or(false);
    if visible && !minimized {
        let _ = window.hide();
    } else {
        show_window(app);
    }
}

pub fn install(app: &AppHandle) -> tauri::Result<()> {
    let toggle = MenuItem::with_id(app, "toggle-window", "Show / hide window", true, None::<&str>)?;
    let new_task = MenuItem::with_id(app, "new-task", "New task", true, None::<&str>)?;
    let search = MenuItem::with_id(app, "open-search", "Search", true, None::<&str>)?;
    let settings = MenuItem::with_id(app, "open-settings", "Settings", true, None::<&str>)?;
    let check_updates = MenuItem::with_id(app, "check-updates", "Check for updates", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let sep_a = PredefinedMenuItem::separator(app)?;
    let sep_b = PredefinedMenuItem::separator(app)?;

    let menu = Menu::with_items(
        app,
        &[
            &toggle,
            &sep_a,
            &new_task,
            &search,
            &settings,
            &sep_b,
            &check_updates,
            &quit,
        ],
    )?;

    let mut builder = TrayIconBuilder::with_id("pi-desktop-tray")
        .tooltip("PI-Desktop")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "toggle-window" => toggle_window(app),
            "new-task" => {
                show_window(app);
                emit_command(app, "newTask");
            }
            "open-search" => {
                show_window(app);
                emit_command(app, "openSearch");
            }
            "open-settings" => {
                show_window(app);
                emit_command(app, "openSettings");
            }
            "check-updates" => {
                show_window(app);
                emit_command(app, "checkForUpdates");
            }
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                toggle_window(tray.app_handle());
            }
        });

    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)?;
    Ok(())
}
