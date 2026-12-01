# PI-Desktop shell (Tauri 2)

The Electron main process replaced by a Rust/Tauri shell, with the existing
React renderer and the existing Rust `host-core` sidecar kept as they are.

```
┌──────────────────────────────┐        ┌─────────────────────────────┐
│ React renderer (unchanged)   │ invoke │ Tauri command  pi_invoke     │
│ window.piDesktop.invoke(...) ├───────►│  router (src/bridge.rs)      │
└──────────────────────────────┘        └──────┬──────────────┬────────┘
        ▲  window.piDesktop.on(...)            │              │
        │  "pi-event" stream                   │ JSON-RPC     │ window ops
        │                             ┌────────▼─────┐ ┌──────▼───────┐
        └─────────────────────────────┤ host-core    │ │ WebView2     │
                                      │ (sidecar)    │ │ chrome       │
                                      └──────────────┘ └──────────────┘
```

## Why the renderer is untouched

`apps/desktop/electron/preload/index.ts` exposes exactly one bridge —
`invoke(channel, ...args)`, `on(channel, listener)`, `channels`, `platform`,
`locale`, `startupAnimation`, `getDroppedFilePath` — over the whitelisted channel
table in `packages/shared/src/protocol.ts`. Every renderer call goes through
`apps/desktop/src/lib/api.ts`, which unwraps the `{ ok, data | error }`
envelope. `src/shim.js` re-creates that contract on top of Tauri's IPC and is
injected with `initialization_script`, so no renderer file changes.

Two details the shim has to get right:

* **Result envelope.** `api.ts` reads `result.ok` / `result.error.message`; a
  rejected Tauri promise would surface as
  `Cannot read properties of undefined`. `toFailure()` builds the same envelope
  Electron's `wrap()` builds in `electron/main/ipc/register.ts`.
* **Drag regions.** The stylesheet uses `-webkit-app-region`, which WebView2
  ignores. The same rules publish `--window-drag-region: drag | no-drag`, so the
  shim walks up from the pointer and calls `pi_start_drag` when the token is
  `drag`, and toggles maximize on double click.

## Build and run

```bash
# 1. renderer bundle (same output electron-vite produces)
pnpm install
pnpm --filter @pi-desktop/desktop build     # -> apps/desktop/out/renderer

# 2. the Rust sidecar the shell spawns
cargo build -p host-core                    # -> target/debug/pi-desktop-host-core(.exe)

# 3. the shell
cd apps/desktop/src-tauri
cargo run                                   # dev window
cargo build --release                       # shell binary
```

`host-core` is resolved the same way `resolveHostBinary()` does it in
`electron/main/host-process.ts`: `PI_DESKTOP_HOST_CORE`, `bin/<exe>` next to the
shell binary, `target/{debug,release}`, then the installed
`C:\Program Files\PI-Desktop\resources\bin`. `PI_SHELL_DEVTOOLS=1` opens
devtools on the main window.

## What this shell already serves

| Channel | Implementation |
|---|---|
| `app/getVersion`, `app/health`, `app/quit`, `app/systemFonts` | `src/bridge.rs` |
| `window/control` (`getState`/`minimize`/`toggleMaximize`/`close`) | `src/chrome.rs` |
| `window/setBackgroundColor`, `window/setWorkPanelReservation` | `src/bridge.rs` |
| `menu/rendererReady`, `updates/getState` | `src/bridge.rs` |
| `window/event/maximized`, `window/event/fullscreen` | `on_window_event` in `src/main.rs` |
| `session/*`, `settings/*`, `projects.list`, `workspace.get`, `providers.list(Models)`, `plugins.list`, `plans.pending`, `notification.list`, `search.sessions` | host-core JSON-RPC passthrough |
| `hostStatus`, `session/event/changed`, `plans/event/changed`, `notification/event/changed`, `todos/event/changed` | host push → `pi-event` (`EVENT_ROUTES`) |

Everything else still lives in the Electron main process and answers with
`code: "UNSUPPORTED"` and the message `PI_IPC_UNIMPLEMENTED: <channel> is still
served by the Electron main process` — visible in the UI and countable in the
log, never a silent `undefined`. At boot that is currently 11 channels:
`composer/commands`, `modes/catalog`, `plugin/views`, `plugin/themes`,
`plugin/session/active`, `sidebar/preferences/get`, `tray/setSessionPreferences`,
`voice/live/status`, `computer/grant/describe`, `window/lifecycleDialog/ready`,
`notification/setViewingSession`.

Errors keep the renderer's `AppError` contract (`packages/shared/src/errors.ts`):
host failures carry host-core's own token (`NOT_FOUND`, `PROTOCOL_MISMATCH`,
`HOST_OVERLOADED`), timeouts report `TIMEOUT` with `retriable: true`, and a dead
sidecar reports `HOST_UNAVAILABLE`.

## Known gaps in this shell

* `getDroppedFilePath` returns `null`: Tauri's native drag-drop is disabled so
  the renderer's HTML5 drop handling keeps working, and the webview cannot map a
  dropped `File` back to a path. Needs a drag-drop bridge before file-drop
  features ship.
* No tray, native menu, notifications, updater, or close-to-tray behaviour.
* `dev` runs against the built `out/renderer`; there is no HMR dev server wiring
  yet (`beforeDevCommand` + `devUrl`).

See `docs/tauri-migration.md` for the phased plan and the per-channel inventory.
