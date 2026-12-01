/**
 * PI-Desktop renderer bridge for the Tauri shell.
 *
 * The renderer never talks to a privileged API surface directly: every call
 * goes through `window.piDesktop.invoke(channel, ...args)` /
 * `window.piDesktop.on(channel, listener)` (see
 * apps/desktop/electron/preload/index.ts and apps/desktop/src/lib/api.ts).
 * This script re-creates exactly that contract on top of Tauri 2, so all 615
 * renderer files stay unchanged:
 *
 *   window.piDesktop.invoke  ->  invoke("pi_invoke", { channel, args })
 *   window.piDesktop.on      ->  one "pi-event" stream filtered by channel
 *   window.piDesktop.platform/locale -> navigator (no IPC round-trip, so the
 *   window chrome lays out before first paint, as the preload did)
 *
 * It is injected with `initialization_script`, i.e. before any page script, and
 * must stay dependency-free: it runs in the webview, not in the bundle.
 */
(() => {
  const FLAG = "__piDesktopTauriBridge";
  if (window[FLAG]) return;
  window[FLAG] = true;

  const EVENT_STREAM = "pi-event";

  // Injected by the shell as `window.__PI_PLATFORM__` before this script runs
  // (main.rs), which is also the value the preload used to pass through
  // `process.platform`. The user-agent path is only a fallback: WebView2 UAs are
  // rewritten by sites and extensions and would misreport the chrome layout.
  const platform = (() => {
    const injected = typeof window.__PI_PLATFORM__ === "string" ? window.__PI_PLATFORM__ : "";
    if (injected) return injected;
    const ua = navigator.userAgent || "";
    if (/Windows/i.test(ua)) return "win32";
    if (/Macintosh|Mac OS X/i.test(ua)) return "darwin";
    return "linux";
  })();

  function tauriInternals() {
    return window.__TAURI_INTERNALS__ || null;
  }

  /**
   * The Tauri JS API is injected as its own document-start script; depending on
   * script order it may not be on `window` yet when this one runs. Both entry
   * points exist by the time the renderer issues its first call, but the event
   * pump starts immediately, so it waits for one of them.
   */
  async function waitFor(probe, hint) {
    for (let attempt = 0; attempt < 400; attempt += 1) {
      const found = probe();
      if (found) return found;
      await new Promise((resolve) => setTimeout(resolve, 5));
    }
    throw new Error(`tauri ${hint} unavailable`);
  }

  function invokeRaw(command, args) {
    return waitFor(() => {
      const core = window.__TAURI__ && window.__TAURI__.core;
      if (core && typeof core.invoke === "function") {
        return (cmd, payload) => core.invoke(cmd, payload);
      }
      const internals = tauriInternals();
      if (internals && typeof internals.invoke === "function") {
        return (cmd, payload) => internals.invoke(cmd, payload);
      }
      return null;
    }, "core.invoke").then((invoke) => invoke(command, args));
  }

  // ---- event stream -------------------------------------------------------
  const subscriptions = new Map();
  let pumpStarted = false;

  function dispatch(payload) {
    if (!payload || typeof payload.channel !== "string") return;
    const set = subscriptions.get(payload.channel);
    if (!set || set.size === 0) return;
    const args = Array.isArray(payload.args) ? payload.args : [];
    for (const listener of [...set]) {
      try {
        listener(...args);
      } catch (error) {
        console.error(`piDesktop listener failed for ${payload.channel}`, error);
      }
    }
  }

  function startEventPump() {
    if (pumpStarted) return;
    pumpStarted = true;
    void (async () => {
      try {
        const tauriEvent = await waitFor(
          () => (window.__TAURI__ && window.__TAURI__.event) || null,
          "event api",
        );
        await tauriEvent.listen(EVENT_STREAM, (event) => dispatch(event.payload));
        return;
      } catch {
        // Fall through to the internals path below.
      }
      try {
        const internals = await waitFor(tauriInternals, "internals");
        const handler = internals.transformCallback((raw) =>
          dispatch(raw && raw.payload),
        );
        await internals.invoke("plugin:event|listen", {
          event: EVENT_STREAM,
          target: { kind: "Any" },
          handler,
        });
      } catch (error) {
        pumpStarted = false;
        console.error("piDesktop bridge: could not attach the event stream", error);
      }
    })();
  }

  function on(channel, listener) {
    if (typeof channel !== "string" || typeof listener !== "function") {
      throw new Error("piDesktop.on(channel, listener) requires a channel and a function");
    }
    startEventPump();
    let set = subscriptions.get(channel);
    if (!set) {
      set = new Set();
      subscriptions.set(channel, set);
    }
    set.add(listener);
    return () => {
      set.delete(listener);
      if (set.size === 0) subscriptions.delete(channel);
    };
  }

  // ---- drag regions -------------------------------------------------------
  // WebView2 ignores `-webkit-app-region`, which the whole stylesheet relies on
  // for the titlebar band. The same rules also publish the intent as the
  // `--window-drag-region` custom property (chrome.css sets "drag"/"no-drag"),
  // so the shim can honour the existing CSS instead of duplicating hit areas in
  // JS. Walking up from the press target, the first explicit token wins.
  function dragRegionOwner(node) {
    for (let el = node; el && el !== document.documentElement; el = el.parentElement) {
      if (el.hasAttribute && el.hasAttribute("data-tauri-drag-region")) return el;
      const region = getComputedStyle(el).getPropertyValue("--window-drag-region").trim();
      if (region === "drag") return el;
      if (region === "no-drag") return null;
    }
    return null;
  }

  document.addEventListener(
    "mousedown",
    (event) => {
      if (event.button !== 0) return;
      if (event.shiftKey) return;
      const owner = dragRegionOwner(event.target);
      if (!owner) return;
      event.preventDefault();
      if (event.detail === 2) {
        void invokeRaw("pi_window", { action: "toggleMaximize" }).catch(() => {});
        return;
      }
      void invokeRaw("pi_start_drag").catch(() => {});
    },
    true,
  );

  // ---- the preload contract ----------------------------------------------
  // The preload hands the renderer a `Result<T>` envelope, never a rejected
  // promise: apps/desktop/src/lib/api.ts unwraps `{ok, data|error}` itself
  // (lib/api.ts:369). Resolving raw values here would make every call look
  // like `result.ok === undefined` and would surface as
  // "Cannot read properties of undefined".
  //
  // Errors arrive as the shell's serialized `AppError` ({code, message,
  // details, retriable}), so the renderer can still branch on
  // PROTOCOL_MISMATCH / HOST_OVERLOADED / TIMEOUT the way it does under
  // Electron; only a non-object rejection falls back to a generic code.
  function toFailure(error) {
    if (
      error &&
      typeof error === "object" &&
      typeof error.code === "string" &&
      typeof error.message === "string"
    ) {
      return {
        ok: false,
        error: {
          code: error.code,
          message: error.message,
          details: error.details,
          retriable: error.retriable === true,
        },
      };
    }
    const text =
      typeof error === "string"
        ? error
        : error && typeof error === "object" && "message" in error
          ? String(error.message)
          : String(error);
    return { ok: false, error: { code: "INTERNAL", message: text } };
  }

  const api = {
    invoke: async (channel, ...args) => {
      if (typeof channel !== "string") {
        return toFailure(`IPC channel must be a string, got ${String(channel)}`);
      }
      try {
        const data = await invokeRaw("pi_invoke", { channel, args });
        return { ok: true, data };
      } catch (error) {
        return toFailure(error);
      }
    },
    on,
    platform,
    locale: navigator.language || undefined,
    startupAnimation: undefined,
    // Tauri's native drag-drop is disabled in tauri.conf.json so the renderer's
    // own HTML5 drop handling keeps working; that also means the webview can no
    // longer map a dropped File to a filesystem path. Callers already treat
    // null as "no path available".
    getDroppedFilePath: () => null,
  };

  try {
    Object.defineProperty(window, "piDesktop", {
      value: api,
      writable: false,
      configurable: false,
    });
  } catch {
    window.piDesktop = api;
  }
})();
