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
| `window/setBackgroundColor`, `window/setWorkPanelReservation`, `window/lifecycleDialog/ready` | `src/bridge.rs` |
| `menu/rendererReady`, `updates/getState`, `tray/setSessionPreferences`, `notification/setViewingSession` | `src/bridge.rs` |
| `plugin/views`, `plugin/themes`, `plugin/session/active`, `modes/catalog`, `composer/commands`, `computer/grant/describe`, `voice/live/status` | `src/bridge.rs` (empty/disabled answers for subsystems this shell does not carry yet) |
| `app/systemFonts` | `src/fonts.rs` (Windows font registry) |
| `sidebar/preferences/get`, `sidebar/preferences/set` | `src/bridge.rs` — same `sidebar-preferences.json` the Electron build writes, atomic write + validation |
| `window/event/maximized`, `window/event/fullscreen` | `on_window_event` in `src/main.rs` |
| `session/*`, `settings/*`, `projects.list`, `workspace.get`, `providers.list(Models)`, `plugins.list`, `plans.pending`, `notification.list`, `search.sessions` | host-core JSON-RPC passthrough |
| `hostStatus`, `session/event/changed`, `plans/event/changed`, `notification/event/changed`, `todos/event/changed` | host push → `pi-event` (`EVENT_ROUTES`) |

Every channel the renderer calls during boot is now served: a fresh launch logs
no `PI_IPC_UNIMPLEMENTED`. Anything the renderer reaches later that is not in
this table still answers `code: "UNSUPPORTED"` with the channel in the message —
visible in the UI and countable in the log, never a silent `undefined`.

Errors keep the renderer's `AppError` contract (`packages/shared/src/errors.ts`):
host failures carry host-core's own token (`NOT_FOUND`, `PROTOCOL_MISMATCH`,
`HOST_OVERLOADED`), timeouts report `TIMEOUT` with `retriable: true`, and a dead
sidecar reports `HOST_UNAVAILABLE`.

## System integration

| Surface | Implementation | Verified by |
|---|---|---|
| Tray icon + menu (show/hide, new task, search, settings, update check, quit) | `src/tray.rs` | `PI_SHELL_SMOKE=1` logs `[smoke] tray: registered` |
| Close behaviour `ask` / `tray` / `quit`, persisted in the Electron build's `close-behavior.json` | `src/shell.rs` + `on_window_event` + `window/closeBehavior/*` | WM_CLOSE with `"tray"` → window hidden, process and sidecar alive |
| Renderer-drawn close/quit dialog (`window/lifecycleDialogRequest` → `respond`) | `src/main.rs` + `window/lifecycleDialog/respond` | — (needs a UI click; request ids are validated so a stale answer is refused) |
| Native notifications, suppressed for the session on screen | `src/notify.rs` + `notification/showNative` | `PI_SHELL_SMOKE=1` logs `[smoke] notification: shown` |
| Update detection against the fork's GitHub releases, releases page, dismissal reminder | `src/updates.rs` + `updates/*` | `PI_SHELL_SMOKE=1` logs `[smoke] update check: up to date (0.24.0-fork.49)`; `cargo test` covers version ranking |
| Menu-equivalent actions (minimize, maximize, fullscreen, zoom ±, reset, reload, restore) | `pi-desktop/menu/nativeAction` | zoom clamps to 0.3–3.0 and is tracked because Tauri has no zoom getter |

In-app **download/install** is deliberately not implemented: it needs a signed
Tauri bundle and its own `latest.json` feed, which the Electron installer does not
produce. `updates/download` and `updates/install` return the current state with
that reason instead of faking progress.

## Known gaps in this shell

These need the Node agent/plugin stack (P3–P5 in `docs/tauri-migration.md`), not
more shell code — the renderer gets an honest empty answer today:

* no plugin runtime (`plugin/views`, `plugin/themes` return `[]`),
* no modes store (`modes/catalog` returns an empty catalog; definitions live in
  `~/.pi/modes` and are loaded by `@pi-desktop/agent-runtime`),
* no slash-command catalog (`composer/commands` returns an empty list),
* no live voice (`voice/live/status` reports `enabled: false`) and no
  computer-use grants (`computer/grant/describe` returns `null`),
* `getDroppedFilePath` returns `null`: Tauri's native drag-drop is disabled so
  the renderer's HTML5 drop handling keeps working, and the webview cannot map a
  dropped `File` back to a path,
* `dev` runs against the built `out/renderer`; there is no HMR dev server wiring
  yet (`beforeDevCommand` + `devUrl`).
