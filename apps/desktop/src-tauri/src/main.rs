//! PI-Desktop shell: Tauri 2 window + the renderer bridge + the Rust host-core
//! sidecar. Replaces the Electron main process for the shell-level surface; see
//! docs/tauri-migration.md for what is still served by Electron.

mod bridge;
mod chrome;
mod fonts;
mod host;
mod notify;
mod shell;
mod tray;
mod updates;

use tauri::window::Color;
use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};

/// Injected before any page script: re-creates the preload contract
/// (`window.piDesktop`) on top of Tauri. Kept in its own file because it is
/// JavaScript that ships verbatim.
const BRIDGE_SCRIPT: &str = include_str!("shim.js");

fn main() {
    let app = tauri::Builder::default()
        .plugin(notify::plugin())
        .plugin(tauri_plugin_opener::init())
        .manage(host::HostState::default())
        .manage(shell::PendingDialogs::default())
        .manage(notify::ViewingSession::default())
        .manage(updates::Cache::default())
        .manage(shell::ZoomLevel::default())
        .invoke_handler(tauri::generate_handler![
            bridge::pi_invoke,
            chrome::pi_start_drag,
        ])
        .setup(|app| {
            // One data directory for the sidecar and the shell's own files, so
            // `sidebar-preferences.json` and the host database stay in sync with
            // an Electron install pointed at the same folder.
            let data_dir = host::default_data_dir();
            app.manage(host::Paths(data_dir.clone()));

            // The platform must be known before the renderer's first paint
            // (`src/main.tsx` sets `data-platform`), so it is injected as a
            // constant instead of sniffed from the user agent, which WebView2
            // and plugins are free to rewrite.
            let init_script = format!(
                "window.__PI_PLATFORM__ = {};\n{}",
                serde_json::to_string(bridge::node_platform()).unwrap_or_else(|_| "\"linux\"".into()),
                BRIDGE_SCRIPT
            );

            let window = WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
                .title("PI-Desktop")
                .inner_size(1440.0, 900.0)
                .min_inner_size(900.0, 600.0)
                .center()
                .decorations(false)
                .shadow(true)
                .background_color(Color(24, 24, 24, 255))
                .drag_and_drop(false)
                .zoom_hotkeys_enabled(false)
                .initialization_script(&init_script)
                .visible(false)
                // The renderer paints its own chrome in the first frame; showing
                // the window only once the page has loaded avoids a blank flash
                // where Electron used a pre-paint background colour.
                .on_page_load(|window, _payload| {
                    let _ = window.show();
                })
                .build()?;

            let handle = app.handle().clone();
            let sidecar_dir = data_dir.clone();
            tauri::async_runtime::spawn(async move {
                match host::resolve_binary() {
                    Some(binary) => {
                        eprintln!(
                            "[pi-shell] host-core: {} (data: {})",
                            binary.display(),
                            sidecar_dir.display()
                        );
                        match host::HostClient::spawn(handle.clone(), binary, sidecar_dir).await {
                            Ok(client) => {
                                let state = handle.state::<host::HostState>();
                                *state.0.lock().await = Some(client);
                                bridge::emit(
                                    &handle,
                                    "pi-desktop/app/event/hostStatus",
                                    vec![serde_json::json!({ "ok": true })],
                                );
                            }
                            Err(error) => {
                                eprintln!("[pi-shell] host-core failed to start: {error}");
                                bridge::emit(
                                    &handle,
                                    "pi-desktop/app/event/hostStatus",
                                    vec![serde_json::json!({ "ok": false, "message": error })],
                                );
                            }
                        }
                    }
                    None => {
                        eprintln!("[pi-shell] host-core binary not found");
                        bridge::emit(
                            &handle,
                            "pi-desktop/app/event/hostStatus",
                            vec![serde_json::json!({
                                "ok": false,
                                "message": "host-core binary not found; run `cargo build -p host-core`",
                            })],
                        );
                    }
                }
            });

            if std::env::var("PI_SHELL_DEVTOOLS").is_ok() {
                window.open_devtools();
            }

            // Tray after the window exists: its menu calls back into the window.
            if let Err(error) = tray::install(app.handle()) {
                eprintln!("[pi-shell] tray unavailable: {error}");
            }

            // Smoke hook: PI_SHELL_SMOKE=1 exercises the two system integrations
            // that a headless test cannot click — a native notification and the
            // release check — and prints what actually happened.
            if std::env::var("PI_SHELL_SMOKE").is_ok() {
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
                    eprintln!(
                        "[smoke] tray: {}",
                        if handle.tray_by_id("pi-desktop-tray").is_some() {
                            "registered"
                        } else {
                            "missing"
                        }
                    );
                    match notify::show(&handle, "PI-Desktop", "Notification smoke test") {
                        Ok(()) => eprintln!("[smoke] notification: shown"),
                        Err(error) => eprintln!("[smoke] notification failed: {error}"),
                    }
                    let current = handle.package_info().version.to_string();
                    match updates::latest(&current).await {
                        Ok(Some(release)) => eprintln!(
                            "[smoke] update check: {} -> {}",
                            current, release.version
                        ),
                        Ok(None) => eprintln!("[smoke] update check: up to date ({current})"),
                        Err(error) => eprintln!("[smoke] update check failed: {error}"),
                    }
                });
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let app = window.app_handle();
                let data_dir = app.state::<host::Paths>().0.clone();
                match shell::read_close_behavior(&data_dir).as_str() {
                    // Close-to-tray: the window disappears, the process keeps the
                    // tray (and the host sidecar) alive.
                    "tray" => {
                        api.prevent_close();
                        let _ = window.hide();
                    }
                    // The renderer owns the dialog (api.ts onLifecycleDialogRequest).
                    "ask" => {
                        api.prevent_close();
                        let request_id = format!(
                            "close-{}",
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|since| since.as_millis())
                                .unwrap_or_default()
                        );
                        app.state::<shell::PendingDialogs>()
                            .insert(&request_id, "close-behavior");
                        let _ = window.show();
                        bridge::emit(
                            app,
                            "pi-desktop/window/event/lifecycleDialogRequest",
                            vec![shell::lifecycle_request_payload(&request_id, "close-behavior")],
                        );
                    }
                    _ => {}
                }
            }
            // WindowControls.tsx subscribes to these two channels to swap the
            // maximize glyph and hide the panel toggle in fullscreen.
            if let tauri::WindowEvent::Resized(_) = event {
                let app = window.app_handle();
                let maximized = window.is_maximized().unwrap_or(false);
                let fullscreen = window.is_fullscreen().unwrap_or(false);
                bridge::emit(
                    app,
                    "pi-desktop/window/event/maximized",
                    vec![serde_json::json!({ "maximized": maximized })],
                );
                bridge::emit(
                    app,
                    "pi-desktop/window/event/fullscreen",
                    vec![serde_json::json!({ "fullScreen": fullscreen })],
                );
            }
        })
        .build(tauri::generate_context!())
        .expect("failed to build the PI-Desktop shell");

    app.run(|_app, event| {
        if let tauri::RunEvent::Exit = event {
            // Best effort: the sidecar is killed by the OS when the shell dies,
            // but a clean exit also drains the JSON-RPC pipe.
        }
    });
}
