# PI-Desktop → Tauri 2 迁移方案

> 基线：`PI-Desktop-fork` @ `f783cf3`（`fix(app): port the correctness fixes from upstream v0.24.0-beta.7`）
> 本文所有行号均来自该提交的工作区快照，路径相对仓库根。
> 标注 **待验证** 的条目表示：读代码不足以定论，必须在 P0 阶段用探针程序实测后再定稿。
> 分析期间仓库前进了一步：`fa5cdb8 feat(desktop): Tauri 2 shell ...` 已落地一个可编译的 P0 shell，
> 本文 §1.7 / §3 P0 / §8.1 已按该提交的现状改写（其余章节仍是面向未迁移部分的设计）。

---

## 0. 结论先行

| 结论 | 内容 |
|---|---|
| 推荐路线 | **C：Tauri 2 shell（Rust）+ 增量下沉**，以 B 的形态作为 P0–P2 的过渡脚手架 |
| 一句话理由 | Electron 主进程 82,215 行里**真正与窗口/系统打交道的是少数**（`ipcMain.handle` 全仓仅 4 处，其中 2 处在统一注册器 `ipc/register.ts`；`new BrowserWindow` 全仓 7 处，含光标浮层、语音浮窗、插件面板等辅助窗口），而 **153/404 个 IPC 通道本来就只是 host-core JSON-RPC 的转发壳**，把这 153 个通道改为 Rust 直连 stdio 可一次性去掉一层 Node 进程、一层 JSON 序列化和一层校验 |
| 渲染层改动 | **0 个业务文件**。`window.piDesktop` 契约用 Tauri `initialization_script` 重建（§5），615 个 `src/**/*.ts(x)` 不动；仅 4 处拖拽调用点 + CSS 拖拽变量受 `-webkit-app-region` 影响需补 shim |
| 不可回避的硬骨头 | ① WebView2 无 `-webkit-app-region`；② 无 `webUtils.getPathForFile`；③ 无 per-view session partition；④ 无 `MessageChannelMain`（Live Voice 音频端口）；⑤ 自定义 scheme 在 Windows 上变成 `http://<scheme>.localhost/`，CSP 与相对路径语义改变；⑥ `electron-updater` 的 `latest.yml` 与 `tauri-plugin-updater` 的 `latest.json` 不兼容 |
| 预计总量 | **40.5 人周**（分阶段求和）/ **≈46.5 人周**（含 15% 缓冲），单工程师口径；3 人并行约 15–17 周。见 §7 |
| 可回滚性 | 每个阶段双栈共存：Electron 与 Tauri 共用同一份 `apps/desktop/out/renderer` 与同一个 `PI_DESKTOP_DATA_DIR`，P0–P4 期间可用环境变量随时切回 Electron |

---

## 1. 现状盘点

### 1.1 进程与分层

```
┌─────────────────────────────────────────────────────────────────┐
│ Renderer (React 19 + Vite)  apps/desktop/src  615 个 ts/tsx      │
│   唯一 IPC 缝隙：src/lib/api.ts:368 invoke() → window.piDesktop   │
└───────────────┬─────────────────────────────────────────────────┘
                │ contextBridge (electron/preload/index.ts:67)
┌───────────────▼─────────────────────────────────────────────────┐
│ Electron main  82,215 行 / 329 个 .ts   electron/main/**         │
│  ├─ ipc/register.ts:117  registerIpcHandlers()  404 通道注册表    │
│  ├─ bootstrap/startup.ts  boot 顺序（协议→托盘→菜单→IPC→窗口）    │
│  └─ 31 个领域 IPC 模块（session/agent/workspace/plugin/voice…）   │
└──┬───────────────────┬───────────────────────┬──────────────────┘
   │ stdio NDJSON      │ stdio NDJSON          │ UtilityProcess/child
   │ JSON-RPC          │ JSON-RPC              │
┌──▼───────────────┐ ┌─▼─────────────────────┐ ┌▼──────────────────┐
│ host-core (Rust) │ │ agent sidecar (Node)  │ │ plugin-host (Node)│
│ SQLite + 设置 +   │ │ packages/agent-runtime│ │ 每插件一进程       │
│ 会话 + 工作区     │ │ sidecar.js            │ │                   │
└──────────────────┘ └───────────────────────┘ └───────────────────┘
```

后面所有判断都建立在这四条事实上：

1. **Rust 已经是唯一的数据所有者**。`crates/host-core` 拥有 SQLite、设置、会话、项目、插件注册表；TS 侧没有第二个写者（`apps/pi-host/README.md:5`："Only Rust owns SQLite and provider persistence"；`packages/host-runtime/src/host-process.ts` 头部注释亦称其为 "the Rust host-core child over stdio NDJSON JSON-RPC"）。
2. **渲染层只有一个入口**：`apps/desktop/src/lib/api.ts` 的 `invoke()`（第 368 行），它只依赖 `window.piDesktop` 的 7 个字段（声明在 `api.ts:346-367`）。
3. **主进程的 Electron 耦合面很窄**：`ipcMain.handle` 只出现在 `ipc/register.ts:238,253` 与 `plugin-panel-host.ts:237,300`；`new BrowserWindow` 只在 `bootstrap/window.ts:226`；`new WebContentsView` 只在 `browser-view.ts:1031`、`plugin-view-host.ts:557`、`plugin-panel-host.ts:476` 附近。其余八万行是**业务逻辑**，不是窗口逻辑。
4. **已经有一个无 Electron 的同构宿主机**：`apps/pi-host` 用 `@pi-desktop/host-runtime` + `@pi-desktop/agent-host` + `@pi-desktop/racp` 跑通了"会话 + 工具 + 审批 + 工作区"的完整数据面，并自带 Node 运行时打包脚本（`apps/pi-host/scripts/bundle.mjs:1-16`）。这是路线 C 的现成拼图。

### 1.2 Rust host-core

| 项 | 值 | 证据 |
|---|---|---|
| 传输 | stdin/stdout，每行一个 JSON-RPC 2.0 对象（NDJSON） | `crates/host-core/src/rpc/mod.rs:2036` 起的方法分派；读循环 `mod.rs:239-320` |
| 方法分派 | 一个巨型 `match` + 6 个前缀分派（`configSync.` / `backgroundContinuations.` / `backgroundJobs.` / `tools.fileBatch` / `computer.` / `modes.`） | `mod.rs:2011-2034` |
| 方法数 | 方法分派臂中出现的 `<域>.<方法>` 字面量 **176 个**（去重后的分派臂统计；另有 6 个前缀分派不在此列），其中 `session.*` 33 个 | 对 `mod.rs` 正则统计 |
| 握手 | `app.handshake` 校验 `protocolVersion` 与 `PROTOCOL_VERSION`（= 11），不匹配返回 `1011 PROTOCOL_MISMATCH`；未握手时除 `app.handshake` 外一律 `1001 UNAUTHORIZED` | `mod.rs:2046-2057`、`mod.rs:2000-2009`；`packages/shared/src/protocol.ts:1` |
| 健康检查 | `app.health` | `mod.rs:2088` |
| 单行上限 | `MAX_STDIN_LINE_BYTES`，超限走 `StdinEvent::Oversize` | `mod.rs:239,422`、`packages/shared/src/rpc-limits.ts` |
| 二进制名 | `pi-desktop-host-core`（Windows 加 `.exe`） | `apps/desktop/electron/main/host-process.ts:23-45` `resolveHostBinary()` |
| 环境 | `PI_DESKTOP_DATA_DIR` 指定数据目录；子进程环境剥离代理变量 | `packages/host-runtime/src/host-process.ts:5,33`（`stripProxyEnv`） |
| 设置存放位置 | **host-core 内**（`settings.get` / `settings.set`） | `mod.rs:2553`、`mod.rs:2587`；调用方 `electron/main/ipc/settings-ipc.ts:67,85` |

> 迁移含义：Rust shell **不需要 Node 就能拿到 153 个通道的数据**，只要把 `HostProcess`（392 行 TS）翻译成 `tokio::process::Command` + 行分帧（约 200 行 Rust）。

### 1.3 TS host-runtime 客户端（必须逐条复刻的语义）

`packages/host-runtime/src/host-process.ts`（392 行）是唯一实现：

- `class HostProcess`（:68）：`spawn` 子进程，维护 `pending: Map<id, {resolve, reject, timer}>`。
- `call<T>(method, params)`（:270）：分配 id、写一行、按 `rpcTimeoutMs(method)` 计时。
- `callOnce`（:293）：单次尝试；`HOST_OVERLOADED` 时按 `HOST_OVERLOAD_RETRY_DELAYS_MS = [50, 100, 200, 400]`（:14）重试。
- `handshake()`（:361）：发 `app.handshake { protocolVersion: PROTOCOL_VERSION }`。
- `dispose()`（:365）：`HOST_DISPOSE_GRACE_MS = 3000` 优雅退出，`HOST_FORCE_KILL_GRACE_MS = 1000` 强杀。
- 退出诊断：`onStderr` + `diagnoseFailure`；Electron 侧注入 `DbSchemaTooNewError` / `GlibcUnsupportedError`（`apps/desktop/electron/main/host-process.ts:13-19`）。
- 通知通道：`handlers: Set<HostNotificationHandler>`，`(method, params)` 形式，用于 `session.*` / `agent.*` 事件推送。

**这六条语义就是 P2 的验收基准**：超时表、过载重试退避、优雅退出、stderr 分类、通知分帧、id 复用。任何一条不同，用户都能感知（比如退出时留下僵尸 host-core 抢 SQLite 写锁）。

### 1.4 Electron main：82,215 行分布

`find apps/desktop/electron -name '*.ts' ! -name '*.test.ts' | xargs wc -l` → **82,215 行 / 329 文件**。

| 目录 | 代表文件（行数） | 迁移归属 |
|---|---|---|
| `electron/main/bootstrap/` | `window.ts` 2309、`app-lifecycle.ts`（托盘/主题/徽标约 900）、`startup.ts` 577、`launcher.ts`、`shutdown.ts`、`close-behavior.ts`、`confirmed-quit.ts` | **P0/P1/P4 → Rust** |
| `electron/main/ipc/` | 33 个模块；`workspace-ipc.ts` 47 通道、`session-ipc.ts` 27、`skills-ipc.ts` 24、`provider-ipc.ts` 19、`app-ipc.ts` 17、`agent-ipc.ts` 17、`plugin-ipc.ts` 17 | 按通道分流（§2.5） |
| `browser-*.ts`（12 个） | `browser-view.ts` 1197、`browser-host.ts` 675、`browser-cdp.ts`、`browser-downloads.ts`、`browser-cloak.ts`、`browser-find.ts`、`browser-capture.ts`、`browser-adblock.ts` | **P3 → Rust + 子 WebView** |
| `plugin-*.ts`（30+ 个） | `plugin-runtime.ts`（约 3k 行）、`plugin-view-host.ts`、`plugin-panel-host.ts`、`plugin-renderer-protocol.ts`、`plugin-host-process.mjs`、`plugin-runtime.ts:2950` 的 `keyboard.globalShortcut` 授权 | **留在 Node 能力侧车** |
| `live-voice/` + `voice-*.ts` | `live-voice/audio-port.ts`（`MessageChannelMain`）、`call-service.ts`、`widget-window.ts`、`voice-service.ts` | **P5，传输层必须重做** |
| `computer-use/` | `capture.ts`、`provider.ts`、`permission.ts`、`cursor-overlay.ts` | **P5** |
| `remote/`（29 个） | `backend-router.ts`、`remote-backend.ts`、`ssh-*.ts`、`pi-host-installer.ts` | 保留（SSH/RACP 客户端），可留在 Node |
| `runtime/`（23 个） | `mode-*.ts`、`scheduled*.ts`、`session-coordination.ts`、`event-persistence.ts`、`sidecar.ts` | 逐步并回 Node 侧车 |
| `storage/` | `bootstrap.ts`、`preferences.ts`、`ipc.ts`、`files.ts` | **P1 → Rust** |
| `host-process.ts`、`agent-sidecar.ts` | 子进程定位与诊断 | **P2 → Rust** |


### 1.5 React renderer：615 个 ts/tsx 文件 / 32,503 行

```
find apps/desktop/src -name '*.ts' -o -name '*.tsx' | wc -l   → 615   （其中 .tsx 262）
find apps/desktop/src -name '*.ts' -o -name '*.tsx' | xargs wc -l → 32,503
find apps/desktop/src \( -name '*.ts' -o -name '*.tsx' -o -name '*.css' \) | xargs wc -l → 65,062
```

渲染层的全部平台假设收敛在四处，迁移只需处理这四处：

| 位置 | 用法 | 影响 |
|---|---|---|
| `src/lib/api.ts:368-386` | `invoke()` + `Result<T>` 解包 + `guardRemoteInvocation` | 契约必须保持 `{ok:true,data}` 或 `{ok:false,error}` 两种形状（`packages/shared/src/errors.ts:10-12`） |
| `src/main.tsx:20-30` | `window.piDesktop?.platform` 决定 `data-platform`；macOS 写 `--ds-traffic-light-edge` | 首帧前必须可用 → 初始化脚本 |
| `src/components/WindowControls.tsx:20-83` | `api.windowControl(action)`，action ∈ getState / minimize / toggleMaximize / close | 通道 `pi-desktop/window/control`（`window-ipc.ts:183`） |
| `src/styles/chrome.css` + `chat-shell.css` | 34 处 `--window-drag-region` / `-webkit-app-region` | WebView2 里 `-webkit-app-region` 是空操作，必须补 shim（§6 R1） |

另有两个**次要但真实**的依赖：

- `src/lib/maximized-window-chrome.ts:37` 通过 `getComputedStyle(...).getPropertyValue("--window-drag-region")` 判断双击是否发生在拖拽带上（macOS 才启用，`platform !== "darwin"` 直接 return，:13）。这个自定义属性是现成的、与 Electron 无关的"拖拽带"语义载体——正好是我们 shim 的抓手。
- `getDroppedFilePath` 的 4 个调用点：`src/components/Sidebar.tsx:2089`、`src/features/chat/composer/hooks/useComposerAttachments.ts:275,282,567`、`src/components/settings/RemoteHostsPage.tsx:192`。

### 1.6 apps/pi-host：已经跑通的 headless host

| 项 | 值 | 证据 |
|---|---|---|
| 组成 | `AgentHost` + `RuntimeService` + `RuntimeSupervisor` + `HostProcess` + `AgentSidecar` + `RacpServer` | `apps/pi-host/src/app.ts:3-15,47` |
| 对外协议 | **RACP over WebSocket，仅 loopback** | `app.ts:264` `bindRacpWebSocket({ server, authenticator, host: config.host, port: config.port })` |
| 方法命名 | **斜杠分隔**（`session/get`、`session/attach`、`turn/start`、`turn/cancel`、`workspace/list`）——与 host-core 的点分命名是两套 | `apps/desktop/electron/main/remote/remote-backend.ts:222,265-266`；`packages/racp/src/operations.ts:306` |
| 鉴权 | `DeviceTokenAuthenticator` + 单次配对 token（`--pair`） | `app.ts:24,58`；`apps/pi-host/src/cli.ts:8-10` |
| 启动输出 | stdout 只输出 `PI_HOST_READY {...}` / `PI_HOST_PAIRING_TOKEN {...}`，其余走结构化 stderr | `cli.ts:6-12` |
| 打包 | `dist-bundle/pi-host-<ver>-<platform>-<arch>/`：`pi-host.js`、`agent-runtime/`、`bin/pi-desktop-host-core`、`bin/node`、可选 `node-pty`、`SHA256SUMS` | `apps/pi-host/scripts/bundle.mjs:1-16` |
| 已有 RACP 客户端 | `remote-backend.ts` 实现 `handles(channel)` + `invoke(channel,args)`，把 12 个 IPC 通道翻成 RACP 方法 | `electron/main/remote/backend-router.ts:36-38,155`；`remote-backend.ts:169` |

**这是全案最重要的既有资产**：`BackendRouter` 的 `handles(channel)` / `invoke(channel, args)` 双方法接口，正是 Tauri 侧"通道路由器"应该照抄的形状（§3.4）。pi-host 打包脚本已经把"Node 运行时 + agent-runtime + host-core 二进制"如何一起搬运解决过了，P6 可直接复用。

### 1.7 已落地的 Tauri shell（分析期间新增，commit `fa5cdb8`）

开始写这份方案时 `apps/desktop/src-tauri/` 只是一个未跟踪的骨架（`Cargo.toml`/`build.rs`/`tauri.conf.json`/`capabilities`，无 `src/`）；分析过程中它被实现并提交为 `fa5cdb8 feat(desktop): Tauri 2 shell that keeps the React renderer and host-core`。当前状态：

| 文件 | 行数 | 内容 |
|---|---|---|
| `src/main.rs` | 122 | `WebviewWindowBuilder`（1440×900、min 900×600、`decorations(false)`、`shadow(true)`、`background_color(24,24,24)`、`visible(false)` + `on_page_load` 显示）、`generate_handler![bridge::pi_invoke, chrome::pi_start_drag]`、启动后 `host::HostClient::spawn` |
| `src/bridge.rs` | 193 | 单一 `pi_invoke` 命令；`const PASSTHROUGH: &[(&str,&str)]` **30 条** channel→host method；未迁移通道返回 `PI_IPC_UNIMPLEMENTED` |
| `src/host.rs` | 281 | `resolve_binary()`、`default_data_dir()`、`HostClient::spawn/call/shutdown`、`PROTOCOL_VERSION`、`EmitEvent` |
| `src/chrome.rs` | 45 | `control(window, action)`（getState/minimize/toggleMaximize/close）+ `pi_start_drag` → `window.start_dragging()` |
| `src/shim.js` | 215 | 注入 `window.piDesktop`：`invoke` → `pi_invoke`、`on` → 单一 `pi-event` 流按 channel 过滤、`platform` 由 UA 推导、`locale` 由 `navigator.language` |
| `tauri.conf.json` | — | `windows: []`（窗口在代码里建）、`security.csp: null`、`bundle.resources: []`、`targets:["nsis"]` |

**它与本方案的差距（P0/P1 的待办，不是重做）**：

1. **错误形状**：`pi_invoke` 返回 `Result<Value, String>`，渲染层拿到的是 `{code:"INTERNAL", message:"..."}`（`api.ts:373-385` 只读 `error.code/message`）。本方案要求 `AppError{code,message,details,retriable}`（§5.3），否则 `PROTOCOL_MISMATCH`、`HOST_OVERLOADED` 这类可判别错误在 UI 上全变成同一句"出错了"。
2. **CSP 仍为 `null`**：`tauri.conf.json` 的 `security.csp` 没写，等于没有 CSP；`apps/desktop/index.html:4-8` 的 `<meta>` 仍在但 origin 已变（§5.5）。
3. **`platform` 由 UA 推导**（`shim.js` 读 `navigator.userAgent`）：WebView2 的 UA 会被站点/插件改写，也不保证将来不含 "Windows" 之外的字样；应改为服务端注入常量（§5.2）。
4. **`getVersion` 的 `platform` 字段**用 `std::env::consts::OS`（`windows`/`macos`），与 Electron 的 `process.platform`（`win32`/`darwin`）不同；`AppVersionInfo.platform` 若被 UI 展示或分支使用会不一致（**待验证** 渲染层是否用它做判断）。
5. **`systemFonts` 返回 `[]`**（`bridge.rs` 注释承认"Empty is honest"）：设置页会退化为内置字体列表。
6. **30/153 条 host 路由**：`PASSTHROUGH` 只覆盖 app/settings/session/project/providers/plugin/plans/notification 的一小部分，其余 123 条仍 `PI_IPC_UNIMPLEMENTED`。
7. **无托盘、无通知、无更新、无资源打包**（`bundle.resources: []`），`docs/tauri-migration.md` 在 `main.rs` 的文档注释里被引用但**文件不存在**。
8. **`tauri.conf.json` 的 `version: "0.24.0"` 与 `apps/desktop/package.json` 的 `0.24.0-fork.49` 不一致**：`appGetVersion` 会报错误的版本号（§4.9）。

> **更新（commit `3f5b0ec`）**：上面 8 条里 1/2/3/4/5/8 已在代码中关闭——`AppError{code,message,details,retriable}` 透传 host 令牌、显式 CSP、平台由主进程注入常量、`app/getVersion.platform` 改为 `win32`/`darwin`/`linux`、`systemFonts` 读 Windows 字体注册表、版本对齐 `0.24.0-fork.49`。第 6 条（host 路由覆盖）额外补到 17 条直连 + 10 个壳内实现，启动期已无 `PI_IPC_UNIMPLEMENTED`；第 7 条（托盘/通知/更新/资源打包）仍是 P4 的活。

### 1.8 404 个 IPC 通道的实测分布

统计来源：`packages/shared/src/protocol.ts`（`IPC.invoke` 起于 :71，`IPC.event` 起于 :513，`IPC_WHITELIST` 在 :591 由两者 `Object.values` 合并）。

| 维度 | 数量 |
|---|---|
| `IPC.invoke.*`（请求/响应） | **354** |
| `IPC.event.*`（主进程 → 渲染层推送） | **50** |
| 合计（= 白名单大小） | **404** |
| 能在 `ipc/` 里定位到注册点的 invoke 通道 | **349**（5 个例外：`storageClearCache`、`storageRemoveBackup`、`workspaceReviewTurns/Changes/Context`，由上层包装注册） |
| 处理器中直接 `host.call(...)` 的通道 | **153** |
| 处理器中直接 `sidecar.call(...)` 的通道 | **12** |
| 两者都碰（如 `settingsGet`） | **12** |
| **纯 shell**（既不碰 host-core 也不碰 sidecar） | **196** |

按模块的落位（实测）：

| IPC 模块 | 通道数 | 其中 host | 其中 sidecar |
|---|---|---|---|
| `ipc/workspace-ipc.ts` | 47 | 25 | 0 |
| `ipc/session-ipc.ts` | 27 | 23 | 3 |
| `ipc/skills-ipc.ts` | 24 | 21 | 0 |
| `ipc/provider-ipc.ts` | 19 | 11 | 0 |
| `ipc/app-ipc.ts` | 17 | 5 | 0 |
| `ipc/agent-ipc.ts` | 17 | 11 | 8 |
| `ipc/plugin-ipc.ts` | 17 | 10 | 0 |
| `ipc/live-voice-ipc.ts` | 16 | 0 | 0 |
| `ipc/modes-ipc.ts` | 15 | 0 | 0 |
| `ipc/config-sync-ipc.ts` / `plugin-ui-ipc.ts` / `market-ipc.ts` | 13 / 13 / 13 | 0 / 0 / 11 | 0 |
| `ipc/window-ipc.ts` | 12 | 0 | 0 |
| `ipc/voice-ipc.ts` / `worktree-ipc.ts` / `mcp-ipc.ts` | 11 / 11 / 11 | 0 / 11 / 9 | 0 |
| `ipc/notification-ipc.ts` | 6 | 4 | 0 |
| `ipc/computer-ipc.ts` | 4 | 4 | 0 |
| 其余（`scheduled`/`remote-*`/`diagnostics`/`speech`/`storage`/`composer`/`jev`/`sidebar-preferences`/`startup-animation`/`agent-import`/`plugin-launcher`/`background-tasks`） | 共 60 | 22 | 1 |

这张表直接决定了 §2.5 的三分法：**196 个纯 shell 通道 = Rust 手写；153 个 host 通道 = Rust 转发（可代码生成）；12 个 sidecar 通道 = Rust 转发给 Node 子进程**。

> **口径对照**：上表按「处理器里碰过谁」计数（一个通道可以既算 host 又算 sidecar，故 153+12+196 大于 349）。若按「该通道唯一的主数据源」严格归一类，实测结果是 **host-rpc 141 / node-js 169 / electron-native 91 / 未注册 3**（共 404，逐条机器清单见 `docs/tauri-ipc-inventory.json`：`layer` 字段即此分类，`method` 字段给出可直连的 host-core 方法名）。两张表不矛盾：141 是「只转发 host」的严格子集，153 是「至少转发过一次 host」的上界。


---

## 2. 三条候选路线

### 2.1 路线 A：主进程整体用 Rust 重写

**定义**：`apps/desktop/electron` 全量废弃，404 个通道全部在 Rust 实现；Node 只在"agent sidecar"和"plugin host"两处作为被 fork 的子进程存在。

**必须重写的非窗口逻辑（按文件计）**：

| 子系统 | 现有实现 | Rust 重写代价 |
|---|---|---|
| MCP 客户端 | `mcp-stdio-launch.ts`、`mcp-control.ts`、`mcp-oauth.ts`、`mcp-oauth-discovery.ts`、`mcp-registry-catalog.ts`、`mcp-legacy-sse.ts`、`user-mcp.ts` | 高：stdio JSON-RPC + OAuth 回调服务器 + SSE 兼容 |
| OAuth（厂商） | `oauth.ts`、`provider-endpoint-probe.ts`、`provider-certificate-retry.ts` | 高：回调端口、PKCE、证书错误重试 |
| npm 安装器 | `npm-installer.ts`、`npm-executable.ts`、`npm-registry-proxy.ts`、`npm-install-recovery.ts` | 高：要在 Rust 里调 npm/解压/权限 |
| 网络代理与证书 | `network-proxy.ts`（含 `session.fromPartition("persist:work-browser")` 打补丁）、`public-https-fetch.ts`、`network-notice.ts` | 高：代理对 WebView2 的影响面未知，**待验证** |
| 插件运行时 | `plugin-runtime.ts`（约 3k 行，含权限网关、host API 白名单、`plugin-host-process.mjs` 用 `process.parentPort`） | 极高：插件是 JS，必须留在 JS |
| 语音 | `voice-service.ts`、`audio-backend.ts`（`@picovoice/pvrecorder-node`，N-API）、`transcribe-native-library.ts`（koffi + `transcribe.dll`） | 极高：N-API 只能在 Node 里加载 |
| 计算机使用 | `computer-use/capture.ts`、`cursor-overlay.ts`、`permission.ts` | 中：Rust 可用 `windows`/`xcap` crate，但权限流程要重做 |
| 远程主机 | `remote/` 29 个文件（SSH、隧道、RACP 客户端、安装器） | 高：`ssh2`→`russh`，行为差异大 |

**优点**：最终产物最干净（单二进制 + 一个 Node 子进程），无双重 IPC。
**缺点**：等于把 82k 行 + 五个 Node 专属库重写一遍；插件系统（JS）和语音（N-API）**在原理上无法用 Rust 重写**，所以"纯 Rust"其实是伪命题——最终仍会有 Node。
**工作量**：**95–130 人周**。**结论：不可选。**

### 2.2 路线 B：Tauri 只做窗口，Node 侧车跑"现有 TS 主进程"

**定义**：`apps/desktop/electron/main/**` 原样搬进一个 Node 进程（`--headless`），用一层 "electron-compat" 适配器把 `BrowserWindow` / `ipcMain` / `dialog` / `Tray` / `protocol` 转发成 Tauri 命令与事件；Tauri 只负责窗口、WebView、托盘、更新。

**这层适配器要实现的 API 面（实测调用点数）**：

| Electron API | 仓库内出现文件数 | 适配器难度 |
|---|---|---|
| `BrowserWindow` | 52（创建仅 1 处：`bootstrap/window.ts:226`） | 中：大部分是 `isDestroyed()/getBounds()/hide()` 转发 |
| `webContents.send` | 9（统一经 `index.ts:493 sendToRenderer`） | 低：一个函数 |
| `ipcMain.handle/on` | 2 文件（`ipc/register.ts:238,253`、`plugin-panel-host.ts:237,263,273,300`） | 低：一个注册表 |
| `dialog.*` | 19 文件 39 处 | 低：`tauri-plugin-dialog` |
| `Tray` / `Menu` | `bootstrap/app-lifecycle.ts:244-290` | 中 |
| `protocol.handle` | 5 文件（`gen-ui-protocol.ts:164`、`plugin-asset-protocol.ts:63`、`plugin-renderer-protocol.ts:92`、`startup-animation-protocol.ts:63`） | **高**：协议必须在 WebView 侧注册，不能留在 Node |
| `session.fromPartition` | `browser-view.ts:1037`、`plugin-panel-host.ts:476`、`plugin-view-host.ts:547`、`network-proxy.ts:154,227` | **极高**：WebView2 无等价物 |
| `WebContentsView` | 3 文件 | **极高**：子视图必须由 Tauri 创建 |

**优点**：82k 行业务逻辑（会话协调、模式、定时任务、插件、语音、远程）几乎零改动；过渡期风险最低；P0 就能出一版能跑的窗口。
**缺点**：① 进程数从 3 变 4（Tauri + Node 主进程 + host-core + agent sidecar）；② `WebContentsView` 与 `session partition` 这两项**原理上无法适配**，P3 必然要回到 Rust 重写浏览器/插件视图；③ 保留了 82k 行技术债与 Electron 类型依赖；④ 内存占用不会比现在好（Node 主进程 + WebView2 双份）。
**工作量**：**18–24 人周**到"功能等价"，但 **P3 之后会返工**，实际总成本 28–34 人周。

### 2.3 路线 C：Tauri shell + 增量 Rust（推荐）

**定义**：Rust 拥有 shell 层（窗口、chrome、托盘、对话框、协议、存储、更新、通知、快捷键）；**数据面直连 host-core**（153 通道）；**只把"必须是 JS"的部分**留成一个 `pi-capability-host` Node 侧车（由 `apps/pi-host` 改造而来，负责插件运行时、Live Voice 音频、语音转写、computer-use 的 Node 依赖），通过 loopback RACP-WS 与 Rust 通信。

分期形态：

```
P0–P2（过渡形态 ≈ B）
  Rust shell ──stdio──▶ host-core（153 通道直连，P2 起）
       └────WS 命令桥────▶ Node "shell-ipc" 侧车（仍跑 ipc/*.ts 的未迁移部分）

P5 之后（目标形态）
  Rust shell ──stdio──▶ host-core
       ├────RACP-WS──▶ pi-capability-host（agent sidecar 由它托管）
       └────子 WebView────▶ 浏览器 / 插件面板
```

**优点**：
- 404 通道里 **196 个纯 shell + 153 个 host 转发 = 349 个不依赖 Node 业务代码**，只有 12 个 sidecar 通道 + 插件/语音/远程需要 Node；
- 进程数从 3 降到 2（Rust + 一个 Node 能力宿主），冷启动与内存都改善；
- 每阶段可独立发布，且 P0–P2 期间**保留 Electron 作为回退**（同一份 renderer、同一个数据目录，见 §8 验收）；
- 复用 pi-host 已验证的 RACP 服务端/客户端与打包脚本，避免重新发明。

**缺点**：196 个 shell 通道要逐个用 Rust 重写（但多数是 10–40 行的转发 + 校验）；插件面板/浏览器子视图在 WebView2 上的能力缺口是硬风险（§6）。
**工作量**：**40.5 人周（含缓冲 ≈46.5）**（明细见 §7）。

### 2.4 三路线对比

| 维度 | A 纯 Rust | B Node 侧车 | C 增量 Rust（推荐） |
|---|---|---|---|
| 到"能开机"的时间 | 10 周 | **2–3 周** | **3–4 周** |
| 到"功能等价" | 95–130 周 | 18–24 周 + 6–8 返工 | 40.5 周（含缓冲 46.5） |
| 保留的 TS 业务代码 | 0 | ~80k 行 | ~25k 行（插件+语音+远程+模式） |
| 最终进程数 | 3 | 4 | **2–3** |
| 安装包体积（估） | 最小 | 最大（Electron 无、Node 有） | 中（Node 运行时约 45MB，见 pi-host bundle） |
| 回滚成本 | 无法回滚 | 低 | 低（P0–P4 双栈） |
| 主要失败模式 | 永远做不完 | 卡在 `WebContentsView`/分区 | 卡在 WebView2 子视图能力 |
| 团队要求 | Rust + 全栈重写 | TS 为主 | Rust 3 人 + TS 1 人 |

### 2.5 404 个通道的落位判定

判定规则（按优先级，逐条短路）：

```
R1  通道只操作窗口/系统（窗口控制、托盘、对话框、通知、快捷键、更新、剪贴板、字体、屏幕）
    → S（Rust shell 原生）
R2  通道处理器体里只有 host.call(...) + 形状校验
    → H（Rust → host-core stdio 直连；形状校验抄成 serde 结构体或先用 Value 透传）
R3  通道处理器体里调 sidecar.call(...)
    → N（Rust → Node 能力宿主，经 RACP-WS 或 stdio）
R4  通道依赖 Node 专属库（plugin-runtime、node-pty、koffi、pvrecorder、ssh2）
    → N（原样保留）
R5  通道创建/操作子 WebView（browser*、pluginView*、pluginPanel*）
    → S+N（视图生命周期在 Rust，页面内容与 preload 桥在 Node 侧生成）
R6  其余 → 默认先用 N 过渡（B 形态），P5 后按热点迁 S
```

逐模块落位结果：

| 模块 | 通道 | 落位 | 备注 |
|---|---|---|---|
| `storage/ipc.ts`（3） | storageGet/Choose/Migrate | **S** | `prepareStorage()`（`storage/bootstrap.ts:24`）要在任何写者之前跑 |
| `ipc/settings-ipc.ts`（4） | settingsGet/Set/… | **S→H** | 设置在 host-core（`mod.rs:2553/2587`），Rust 直接转发；`applyApplicationMenuSettings` 等副作用留在 Rust |
| `ipc/app-ipc.ts`（17） | getVersion/health/onboarding/quit/systemFonts/updates* | **S**（updates 走 `tauri-plugin-updater`） | `appHealth` 需要 host-core `app.health`（`mod.rs:2088`） |
| `ipc/window-ipc.ts`（12） | windowControl、work-panel 几何、closeBehavior、lifecycleDialog、menuRendererReady、nativeMenuAction | **S** | 全部是窗口/生命周期；`windowControl` 见 §4.1 |
| `ipc/session-ipc.ts`（27） | sessionList/Get/Create/Fork/Search… | **H** | 23 个是 host.call；3 个走 sidecar（`agent-ipc` 相邻逻辑） |
| `ipc/workspace-ipc.ts`（47） | fs*/project*/browser* | **H + S** | 25 个 host.call；其中 7 个 `browser*` 是 P3 的 Rust 侧 |
| `ipc/skills-ipc.ts`（24）、`provider-ipc.ts`（19）、`market-ipc.ts`（13）、`mcp-ipc.ts`（11）、`worktree-ipc.ts`（11）、`modes-ipc.ts`（15） | — | **H** | 纯 host-core 读写；modes 前缀在 `mod.rs:2027` 单独分派 |
| `ipc/agent-ipc.ts`（17） | agentPrompt/Steer/Stop/Queue* | **N** | 8 个 sidecar；与 `AgentHostBridge`（`agent-host-bridge.ts`）耦合 |
| `ipc/plugin-*.ts`（17+13+4） | plugin*、pluginView*、pluginLauncher* | **N** | plugin-runtime 3k 行 + 插件进程 |
| `ipc/live-voice-ipc.ts`（16）、`voice-ipc.ts`（11）、`speech-ipc.ts`（3）、`computer-ipc.ts`（4） | — | **N**（P5 逐个评估） | Live Voice 的 `MessagePort` 必须换传输 |
| `ipc/config-sync-ipc.ts`（13）、`scheduled-ipc.ts`（7）、`background-tasks-ipc.ts`（4） | — | **N→H** | config-sync 已有 `configSync.` 前缀在 host-core（`mod.rs:2011`） |
| `ipc/remote-*.ts`（11） | remote host 配对/SSH | **N** | ssh2 + 安装器 |
| `ipc/diagnostics-ipc.ts`（2） | devtoolsToggle、日志 | **S** | devtools 见 §6 R9 |

合计口径说明：§1.8 的三个硬数字是 **196 纯 shell / 153 host / 12 sidecar**（三者在 `both` 上重叠 12）。
把 R1–R6 套上去后，**H 类 ≈ 153 个**（全部落在 Rust → host-core）；**196 个纯 shell 里只有约 55–65 个是真正的窗口/系统操作（S）**，其余（插件 UI、Live Voice、模式、config-sync、远程主机、scheduled）因为绑 JS 运行时或长连接而归入 **N ≈ 130–140**。

### 2.6 为什么推荐 C，而不是 B

三条硬理由，都来自代码：

1. **B 的核心假设不成立**。B 想"原样复用 TS 主进程"，但主进程对 Electron 的依赖里有三项**没有适配层能实现**：`WebContentsView`（`browser-view.ts:1031`、`plugin-view-host.ts:557`）必须由持有窗口的那一侧创建；`session.fromPartition`（`browser-view.ts:1037`、`plugin-view-host.ts:547`）决定 cookie/缓存隔离，WebView2 只有"整个 WebView2 环境一个 user data folder"的粒度（**待验证** wry 是否暴露 per-webview `data_directory`）；`protocol.handle`（4 个文件）注册在 WebView 侧。也就是说 B 在 P3 一定要拆开，前面 18–24 周里约有 6–8 周是**可预见的返工**。
2. **153 个通道的 Node 层是纯开销**。它们现在做的事情是：`ipcMain.handle` → `wrap()` → `getBackendRouter().route()` → `host.call(method, params)` → 序列化 → stdio。Rust 直连后这条链只剩 `pi_invoke` → `serde_json` → stdio，**每次会话列表刷新少两次 JSON 往返和一个 Node 事件循环 tick**。这对首屏和长会话滚动是可测量的收益（P2 验收里量化，见 §8）。
3. **C 的过渡形态就是 B**，所以 C 不是"更激进"，而是"先拿 B 的好处，再把该下沉的下沉"。P0–P2 期间 Rust 侧只做窗口 + 存储 + host-core 转发，`agent-ipc`/`plugin-ipc`/`voice` 仍然跑在 Node 侧车里，**一个字符都不用改**——`apps/pi-host` 已经证明这些包在无 Electron 环境下可以独立启动（`apps/pi-host/src/app.ts:47-70`）。

**哪 ~131 个通道会长期留在 Node**：插件（34）、Live Voice（16）、语音（11+3）、agent 会话推进（17）、远程主机（11）、computer-use（4）、模式（15）、config-sync（13）、scheduled（7）。它们共同点是：**要么跑第三方 JS（插件），要么绑 N-API 原生库（pvrecorder/koffi），要么是长连接流（RACP/SSH）**。


---

## 3. 分阶段迁移步骤

每个阶段都遵守三条纪律：

1. **可独立发布**：阶段结束时 Electron 与 Tauri 都能构建（Electron 走 `pnpm --filter @pi-desktop/desktop dev`，Tauri 走 `pnpm -C apps/desktop tauri:dev`），两者共享 `apps/desktop/out/renderer`。
2. **可独立验证**：每阶段有 §8 的命令与可观测输出。
3. **数据目录不变**：始终是 `~/.pi-desktop`（打包）/ `~/.pi-desktop-dev`（开发），见 `electron/main/data-paths.ts:26-33` 与 `PI_DESKTOP_DATA_DIR` 覆盖。

新增 crate 的目录约定（全部落在 `apps/desktop/src-tauri/src/`）：

```
src/
  main.rs              # 入口：tauri::Builder + setup
  app.rs               # 生命周期状态机（对应 bootstrap/startup.ts）
  window.rs            # 主窗口创建 + chrome（对应 bootstrap/window.ts）
  bridge.js            # initialization_script 的源码（include_str!）
  channels/
    mod.rs             # 通道路由器：assert_allowed + dispatch
    generated.rs       # build.rs 生成的通道白名单
    shell.rs           # S 类：窗口/托盘/对话框/剪贴板/字体
    host.rs            # H 类：host-core 转发
    capability.rs      # N 类：转发给 Node 能力宿主
  host_client.rs       # host-core stdio 客户端（对应 host-runtime/host-process.ts）
  protocol/
    gen_ui.rs          # pi-genui:
    asset.rs           # plugin-asset:
    renderer.rs        # plugin-renderer:
    startup.rs         # pi-startup:
  storage.rs           # data dir / 单实例 / 存储位置
  tray.rs
  updater.rs
  notify.rs
```

> 已落地的 P0（`fa5cdb8`）用的是更扁的布局，与本表的映射关系：
> `main.rs` ↔ `app.rs` + `window.rs`；`bridge.rs` ↔ `channels/mod.rs` + `channels/shell.rs`（`pi_invoke` 与 `PASSTHROUGH`）；
> `host.rs` ↔ `host_client.rs`；`shim.js` ↔ `bridge.js`；`chrome.rs` 是 `channels/shell.rs` 里窗口部分的独立文件。
> 后续阶段建议**沿用现有文件名**继续加（`bridge.rs` 里再拆 `channels/`），避免为了对齐命名而制造一次无意义的 rename diff。

### P0：Shell 启动（窗口 + 拖拽 + 桥 + 版本/健康）

**目标**：`cargo tauri dev` 打开一个与现在视觉一致的 frameless 窗口，渲染层能 `invoke` 到真实通道并拿到数据；标题栏可拖、双击最大化、三键可用。

**现状**：`fa5cdb8` 已实现主干（§1.7）。P0 的剩余工作是"把主干收口成可交付"，差集如下——**不需要重写 `main.rs`/`chrome.rs`/`host.rs`**，只补下列 8 项：

| # | 待办 | 文件 | 验收要点 |
|---|---|---|---|
| 1 | 结构化错误：`Result<Value, String>` → `Result<Value, RpcError>`（`{code,message,details,retriable}`） | `src/bridge.rs` 的 `pi_invoke` 签名 + `shim.js` 的 catch 分支 | `HOST_OVERLOADED` / `PROTOCOL_MISMATCH` / `NOT_IMPLEMENTED` 能原样传到 `api.ts:373-385` |
| 2 | 通道白名单固化：`PASSTHROUGH` 之外的 374 个通道也要有"允许/未实现"的明确判定，而不是落到 catch-all | `src/bridge.rs` + 新建 `build.rs` 生成 `generated.rs` | 调用未迁移通道返回 `NOT_IMPLEMENTED`（现有 `PI_IPC_UNIMPLEMENTED` 保留为同一语义） |
| 3 | `platform` 改为注入常量（现在由 `shim.js` 嗅探 UA） | `src/main.rs`（注入）+ `shim.js` | 断网/改 UA 后 `data-platform` 仍正确 |
| 4 | macOS chrome：`title_bar_style(Overlay)` + 交通灯位置（x=16,y=16） | `src/chrome.rs` | 与 `packages/shared/src/window-chrome.ts:18` 对齐，`--ds-traffic-light-edge=76px` 不被遮挡 |
| 5 | 启动动画/语言改为注入（现 `shim.js` 用 `navigator.language`） | `src/main.rs` + `shim.js` | 首帧前 `startupAnimation` 有值；`locale` 与 `app.getLocale()` 一致 |
| 6 | 双击最大化（现在只有 `start_drag`） | `shim.js` 的 mousedown + `chrome::control("toggleMaximize")` | 双击标题栏切换，`WindowControls.tsx` 状态同步 |
| 7 | CSP 落地 | `tauri.conf.json` 的 `app.security.csp` | 见 §5.5；`csp: null` 必须消失 |
| 8 | 版本一致性 | `tauri.conf.json` `version` ← `package.json` | `appGetVersion` 返回 `0.24.0-fork.49`；CI 校验两处相等 |

**会坏什么**：

- `src/main.tsx:20` 的 `window.piDesktop?.platform` 若为空会落到 `"darwin"` 分支，Windows 上会隐藏自绘三键并预留交通灯空间 → 注入必须同步且首帧前完成。
- 首帧前的启动动画参数：Electron 用 `additionalArguments` 传 `--pi-desktop-locale=` / `--pi-desktop-startup-animation=`（`window.ts:276-285`）；Tauri 没有 argv 注入，改为初始化脚本内联 JSON（§5.2），`decodeStartupAnimationArgument` 的读取逻辑要接受第二种来源。
- `assertMainWindowSender`（`ipc/register.ts:257`）在 Tauri 侧对应"校验 `WebviewWindow` label == `main`"；现有 `pi_invoke` 收了 `AppHandle` 没校验 label，P3 引入插件子 WebView 后必须补。

**验证**：见 §8 P0。

### P1：存储 + 设置

**目标**：`storage*` 与 `settings*` 通道在 Rust 侧工作；数据目录选择、迁移、缓存清理与现在一致；设置读写仍落在 host-core（`settings.get/set`）。

| 动作 | 文件 | 说明 |
|---|---|---|
| 数据目录解析 | `storage.rs::resolve_paths()` | 对应 `install.ts` 的 `defaultDataDir`、`data-paths.ts:26-33` 的 `~/.pi-desktop` / `~/.pi-desktop-dev`；`PI_DESKTOP_DATA_DIR` 覆盖 |
| 单实例 | `storage.rs` + `tauri-plugin-single-instance` | 对应 `installation.ts:18-21`（`requestSingleInstanceLock`，`PI_DESKTOP_DATA_DIR` 存在时不强制） |
| 存储位置偏好 | `storage.rs` 读写 `storage-location.json` | 对应 `storage/preferences.ts:5-55`（`STORAGE_PREFERENCE_FILE`、`readStoragePreferences`、`writeStoragePreferences`）——**文件格式必须逐字节兼容**，否则升级后用户数据"丢失" |
| 迁移/清缓存 | `channels/shell.rs::storage_*` | 对应 `storage/ipc.ts:31-70`；`storageMigrate` 要能在迁移后重启（Electron 用 `app.relaunch()`，`index.ts:1001`） |
| 设置 | `channels/host.rs` 转发 `settings.get`/`settings.set` | `settings-ipc.ts:67,85`；`settings.set` 在 host-core 是"合并写"（`mod.rs:1004` 注释） |
| 设置副作用 | `app.rs::apply_settings_effects()` | 对应 `settings-ipc.ts` 的 `applyApplicationMenuSettings` / `applyDeveloperMode` / `applyPreventScreenSleep` / `applyKeepAwakeWhileRunning` / `applyUpdatePreference` 五个回调 |
| 系统字体 | `channels/shell.rs::system_fonts` | 对应 `app-ipc.ts:124` + `system-fonts.ts`；Rust 侧需枚举字体（Windows: DirectWrite；macOS: CoreText）——**待验证** crate 选择 |
| 启动动画 | `protocol/startup.rs` | 对应 `startup-animation-protocol.ts:37-63`；见 §6 R5 |

**会坏什么**：

- `settings.set` 的校验在 TS 侧是 `validateSettingsWrite`（`settings-ipc.ts:20` 注入）。Rust 侧若先不移植校验，非法设置会写进 SQLite → **必须**先在 Rust 侧做"只允许已存在键 + 类型匹配"的最小校验，完整校验在 P2 由 host-core schema 兜底（**待验证** host-core 是否已校验）。
- `preventScreenSleep` / `keepAwakeWhileRunning` 依赖 `powerSaveBlocker`（`app-lifecycle.ts:586,591` + `keep-awake.ts:1-60`）。Tauri 无等价物，需 `SetThreadExecutionState`（Win）/ `IOPowerAssertion`（mac）/ `systemd-inhibit`（Linux）。**缺少时不会崩，但"防止息屏"失效** ——要在验收里显式检查。

**验证**：见 §8 P1。

### P2：会话/Agent 数据面接 host-core

**目标**：Rust 直接 spawn host-core、握手、转发 153 个 H 类通道；`session.list/get/create/fork` 等由 Rust 返回；agent 推进仍走 Node。

| 动作 | 文件 | 说明 |
|---|---|---|
| 二进制定位 | `host_client.rs::resolve_binary()` | 对应 `electron/main/host-process.ts:23-45`：`PI_DESKTOP_HOST_BIN` → `<resources>/bin/pi-desktop-host-core[.exe]` → `target/{debug,release}/` |
| 客户端 | `host_client.rs::HostClient` | 复刻 `host-process.ts` 六条语义（§1.3）：`call`、`call_once`（过载退避 50/100/200/400ms）、`handshake`、`dispose`（3000/1000ms）、stderr 诊断、通知回调 |
| 握手 | `app.rs` | `app.handshake {protocolVersion: 11}`（`mod.rs:2046`），失败要能把 `PROTOCOL_MISMATCH` 显示成可读错误 |
| 通道转发表 | `channels/host.rs` | 153 条 `channel → method` 映射；**建议自动生成**：写一个 `scripts/gen-host-routes.mjs` 扫 `electron/main/ipc/*.ts` 里 `handle(IPC.invoke.X, ...)` 与函数体里的 `host.call("y.z")` 配对（首次生成后人工 review 一次） |
| 参数形状 | `channels/host.rs` | 先 `serde_json::Value` 透传，仅对 `sessionId`/`projectPath` 做长度与非空校验（对齐 `session-ipc.ts:445` 附近的 `INVALID_ARGUMENT` 习惯） |
| 事件推送 | `app.rs::pump_host_notifications()` | host-core 的 notification → `window.emit(mapped_channel, payload)`；映射表同样需要"host 方法 → `IPC.event.*`"的对照（现状在 `index.ts:493 sendToRenderer` 与各 handler 的 `sendToRenderer` 调用处） |
| agent 通道 | `channels/capability.rs` | 12 个 sidecar 通道转发给 Node 能力宿主（P2 阶段可以先由 Node 侧车托管 sidecar，Rust 只转发） |
| 启动顺序 | `app.rs` | 对齐 `bootstrap/startup.ts:200-260`：协议注册 → 关闭偏好 → 托盘 → 菜单 → IPC → 后端路由 → 窗口 |

**会坏什么**：

- `session.list` 在 TS 侧不止转发：`session-ipc.ts:225` 之后还会 `enrichSession`、拼 worktree 信息（`worktree*` 11 个通道）。Rust 先返回原始 host-core 结果会让侧边栏缺字段 → 验收必须逐字段比对（§8 P2 的 schema diff）。
- 会话事件顺序：渲染层依赖 `agent/event/message` 与 `session.*` 通知的**相对顺序**（`runtime/event-persistence.ts`、`session-coordination.ts`）。Rust 单线程 pump 天然保序，但要禁止在 `spawn_blocking` 里并发 emit。
- host-core 退出后的重连语义：`host-process.ts:122-138` 区分 `intentional`。Rust 侧若不记录"是我主动 dispose"，用户退出时会看到错误弹窗。

**验证**：见 §8 P2。

### P3：浏览器 / 子 WebView

**目标**：`work-panel` 里的内嵌浏览器（`BrowserPane`）与插件面板（`PluginViewHost`）以 Tauri 子 WebView 实现，bounds 同步、缩放、下载、find-in-page 行为对齐。

| 动作 | 文件 | 说明 |
|---|---|---|
| 子视图抽象 | `webview_child.rs` | 封装 `Window::add_child(WebviewBuilder, LogicalPosition, LogicalSize)`；`set_bounds`/`set_visible`/`close`；几何换算抄 `plugin-view-bounds.ts:11 scaleBoundsToDip()`（CSS px → DIP，`zoomFactor`） |
| 浏览器视图 | `webview_child.rs::BrowserChild` | 对应 `browser-view.ts:243 BrowserPane`、`browser-host.ts:171 BrowserHost`；导航状态机 `normalizeUrl`（`browser-view.ts:146`）、`resolveLocalFile`（:206）保持 |
| 通道 | `channels/shell.rs` 中 7 个 `browser*` | `browserNavigate`/`browserAction`/`browserSetBounds`/`browserSetVisible`/`browserOpenExternal`/`browserGetState`/`browserGetPages`（均在 `workspace-ipc.ts`） |
| 插件视图 | `webview_child.rs::PluginChild` | 对应 `plugin-view-host.ts:124 PluginViewHost`、`plugin-panel-host.ts`；**页面内容与 preload 桥仍在 Node**（`plugin-panel.ts` 1043 行的 `pluginBridge`） |
| 下载 | `webview_child.rs` + `notify` | 对应 `browser-downloads.ts:165 will-download`、`item.setSavePath`（:207）；WebView2 的 `DownloadStarting` 事件（**待验证** wry 是否暴露） |
| 内容策略 | `browser-adblock.ts` | 对应 `session.webRequest`/`onBeforeRequest` 拦截（`browser-view.ts` 内 adblock）；Tauri/WebView2 只能通过 `WebResourceRequested` 过滤（**待验证** 是否可从 wry 挂） |
| CDP | `browser-cdp.ts` 的 30+ 白名单方法 | Electron 用 `wc.debugger.attach("1.3")`（`browser-cdp.ts:153`）。WebView2 有 `CallDevToolsProtocolMethod`，但 wry 不暴露 → 需要 `with_webview` 拿 `ICoreWebView2` 再走 COM（**待验证**） |

**会坏什么**：

- **`session.fromPartition("persist:work-browser")`（`browser-view.ts:1037`）没有等价物**。WebView2 只有"环境级 user data folder"。可选方案：(a) 所有子 WebView 共用一个 profile，接受 cookie 与主 UI 共享；(b) 每个逻辑分区起一个 `WebContext`（wry 层需要改）→ 代价是内存翻倍；(c) 保留浏览器在 Node 侧用 Electron 独立进程（自欺欺人，不推荐）。**这是 P3 的第一个决策点，必须在 P3 第一天定。**
- 插件 egress 策略（`plugin-panel-host.ts:148-160` 的 `setPermissionRequestHandler`/`setPermissionCheckHandler`）在 WebView2 上要换成 `CoreWebView2.PermissionRequested` 处理。
- 视图层级：Electron 的 `WebContentsView` 永远画在 renderer 之上（`plugin-view-host.ts:51` 注释明说）。Tauri 子 WebView 同理，但**剪裁**行为不同（Electron 用 `View` 裁剪，`browser-view.ts:589 addChildView`），圆角/工作面板拖拽分隔条（`work-panel-window.ts` 的 reservation 逻辑）会在子视图边缘出现 1px 缝——**待验证**。

**验证**：见 §8 P3。

### P4：托盘 / 通知 / 更新 / 开机自启

| 动作 | 文件 | 说明 |
|---|---|---|
| 托盘 | `tray.rs` | 对应 `app-lifecycle.ts:276-290`：`new Tray(nativeImage.resize(16/18))`、`setToolTip(APP_NAME)`、动态菜单（会话分组 + viewMore + quit，:221-248）；macOS 模板图 `setTemplateImage(true)` |
| 托盘会话刷新 | `tray.rs` + `channels/capability.rs` | `traySessions.refresh()`（`tray-sessions.ts`）依赖 host-core 会话列表；节流与 `traySetSessionPreferences`（`window-ipc.ts:76`）一致 |
| 任务栏未读 | `tray.rs` | `taskbar-unread-badge.ts` / `taskbar-unread-overlay.ts`：Windows 用 overlay icon（`SetOverlayIcon`），Tauri 无 API → 走 `windows` crate |
| 通知 | `notify.rs` | 对应 `notification-ipc.ts:143 notificationShowNative` 与 `notification-policy.ts` 的 `shouldShowNativeNotification`（可见/聚焦/正在看该会话时抑制）；`tauri-plugin-notification` + 点击回跳（`onAction` → `restoreMainWindow` + 打开会话） |
| 关闭行为 | `app.rs` | `close-behavior.ts`：`ask`/`tray`/`quit` 三态；macOS 关窗不退；`confirmed-quit.ts` 的顺序关停 |
| 自动更新 | `updater.rs` + `tauri-plugin-updater` | 见 §4.7；`electron-updater` 语义（`update-policy.ts`、`manual-update-reminder.ts`、`update-cache*.ts`）需要映射成 `UpdateState` 状态机（`app-ipc.ts:227-238` 六个通道） |
| 开机自启 | `app.rs` | 仓库目前**没有** `setLoginItemSettings`（`grep -rn setLoginItemSettings electron/` 为空）→ 现在无此功能，迁移时不做，若要加用 `tauri-plugin-autostart` |
| 快捷键 | `channels/shell.rs` | `bootstrap/launcher.ts:297-351` 两个全局快捷键（插件启动器、窗口显隐）→ `tauri-plugin-global-shortcut`；`plugin-runtime.ts:2950` 的插件 `keyboard.globalShortcut` 经 `keyboard.setGlobalShortcut`（host-core `mod.rs:2109`）→ 需在 Rust 侧落地 |
| 防止息屏 | `app.rs` | 见 P1 备注 |

**会坏什么**：托盘菜单是**动态**的（按会话分组，最多 N 项 + "查看更多"）。Tauri 的 `TrayIcon::set_menu` 每次重建菜单，在 macOS 上会闪烁——需要差分更新（比对上一版菜单树，只在变化时 `set_menu`）。

### P5：原生模块（语音、computer-use、node-pty）

| 模块 | 现状 | 迁移判断 |
|---|---|---|
| Live Voice 音频 | `live-voice/audio-port.ts:37 new MessageChannelMain()` → preload 转 `window.postMessage(..., [port])`（`preload/index.ts:36-38`）→ renderer worker `live-call-controller.ts:93 onLiveVoicePort` | **必须重做**：WebView2 没有可转移的 MessagePort 到原生侧。方案：Rust 起 loopback WebSocket（`127.0.0.1:0`），renderer 的 AudioWorklet 直接 `new WebSocket()` 推 PCM；Rust 侧转发给能力宿主。**验收必须测端到端延迟**（目标 < 60ms 单向） |
| 语音转写 | `voice-service.ts` + `@picovoice/pvrecorder-node`（N-API）+ `transcribe-cpp`（koffi，`transcribe-native-library.ts:1-20` 解释 asar 解包问题） | **留在 Node**（N-API 只能在 Node 进程内 `require`）。`asarUnpack` 的坑消失（Tauri 不打 asar），但 `TRANSCRIBE_LIBRARY` 环境变量仍要设（`transcribe-native-library.ts`） |
| 麦克风权限 | `installLiveMicrophonePermissionHandlers`（`index.ts:1154`）+ `checkMicrophonePermission/requestMicrophonePermission`（`audio-backend.ts`） | WebView2 的 `getUserMedia` 权限由 WebView2 自身 `PermissionRequested` 决定（**待验证** 是否需要在 Windows 设置里额外授权）；macOS 仍需 TCC，`Info.plist` 的 `NSMicrophoneUsageDescription` 已存在（`package.json` build.mac.extendInfo） |
| computer-use | `computer-use/capture.ts`（截屏）、`cursor-overlay.ts`（覆盖层窗口）、`permission.ts` | 截屏可迁 Rust（`xcap`/`windows` crate）；覆盖层窗口是独立透明置顶窗口，Tauri 支持（`always_on_top` + `transparent`），但**点击穿透**（`set_ignore_cursor_events`）与 Electron `setIgnoreMouseEvents(true, {forward:true})` 语义不同（**待验证**） |
| node-pty | 仅 `apps/pi-host` 用（`package.json` optionalDependencies），桌面端**未使用** | 无需迁移；pi-host 打包脚本已处理 spawn-helper 权限（`scripts/spawn-helper-permissions.mjs`） |
| 插件宿主进程 | `plugin-host-process.mjs` 用 `process.parentPort`（Electron `utilityProcess.fork` 专属） | 改成普通 `child_process.fork` + `process.send`，或 stdio 帧（文件头已定义 `{t:"init"}` / `{t:"call"}` / `{t:"res"}` 线协议，换载体只改 20 行） |

**会坏什么**：Live Voice 是**唯一**依赖 Electron `MessageChannelMain` 的功能（`grep -rn MessageChannelMain electron/` 只命中 `audio-port.ts:1`）。它一旦不可用，"实时语音"整个功能下线，必须在 P5 单独验收，不能混在 P4 里。

### P6：打包 / 更新 / 签名

| 动作 | 文件 | 说明 |
|---|---|---|
| 打包配置 | `src-tauri/tauri.conf.json` 的 `bundle` | 目标：Windows `nsis` + `zip`（现有 electron-builder 有 `nsis`/`zip`/`portable` 三种，`package.json` build.win.target）；macOS `dmg` + `app`；Linux `appimage`/`deb`/`rpm` |
| 资源搬运 | `tauri.conf.json` `bundle.resources` | 对齐 `package.json` 的 `extraResources`：`agent-runtime/`（`packages/agent-runtime/dist-bundle`）、`skills/`、`gen-ui/`、`plugins/`、`models.dev/`、`bin/pi-desktop-host-core[.exe]`、`tray-icon.png` |
| Node 运行时 | 复用 `apps/pi-host/scripts/bundle.mjs` | 打包 `bin/node` + `pi-host.js`（能力宿主入口），`SHA256SUMS` 校验（`package-integrity.mjs`） |
| 图标 | `src-tauri/icons/`（缺失） | 从 `apps/desktop/build/icon.ico`/`icon.icns`/`icon.png` 生成 `tauri icon` |
| NSIS 定制 | `bundle.windows.nsis.installerHooks` | 现仓库有 `build/installer.nsh`（自定义 NSIS 片段），要移植或放弃 |
| 更新源 | `.github/workflows` + `latest.json` | GitHub Releases 由 `zergfff/PI-Desktop-fork` 发布（`package.json` build.publish）；`electron-updater` 用 `latest.yml`，Tauri 用 `latest.json` + minisign 签名 → **两套产物并存**，或写一个 `scripts/gen-latest-json.mjs` 从现有产物生成 |
| 签名 | `APPLE_CERTIFICATE` / `TAURI_SIGNING_PRIVATE_KEY` | macOS 公证（`build/entitlements.mac.plist` 已有）流程不变；Windows 目前是否签名 **待验证**（仓库里未见 signtool 配置） |
| 升级路径兼容 | 迁移期 | **老用户从 Electron 版升级到 Tauri 版**：安装器 appId 相同（`net.aiuo.pi-desktop`）但更新元数据不同 → 必须走"一次性手动下载"或让 Tauri 版自带一个 electron-updater 兼容的 `latest.yml` 生成器。这是最容易被忽略的发布风险 |


---

## 4. Electron API → Tauri 2 逐项映射

### 4.1 窗口与自定义 chrome

| Electron | 现仓库用法 | Tauri 2 对应 | 差异 / 处置 |
|---|---|---|---|
| `new BrowserWindow({...})` | `bootstrap/window.ts:226`（唯一创建点） | `WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))` | 构造参数一一映射，见下方逐项 |
| `frame: false`（Win/Linux） | `window.ts:256` | `.decorations(false)` | 等价；同时 `tauri.conf.json` 里 `decorations:false` 已设 |
| `thickFrame: false` | `window.ts:257` | 无对应 | **待验证**：Windows 上关掉 thickFrame 会让窗口失去原生阴影/Aero Snap，Tauri 默认 thin frame；要复刻"可拖边缘缩放"需 `.shadow(true)` + 自绘 resize 热区 |
| `titleBarStyle: "hiddenInset"` | `window.ts:243`（macOS） | `.title_bar_style(TitleBarStyle::Overlay)` + `.hidden_title(true)` | 语义接近；`hiddenInset` 会把红绿灯下移，Overlay 需要配合交通灯位置 |
| `titleBarOverlay`（Windows 原生三键叠加层） | **未使用**（`grep -rn titleBarOverlay apps/desktop/electron` 0 命中；三键由 `src/components/WindowControls.tsx` 自绘） | 无需迁移 | 顺带说明：若将来想改用 Windows 原生 caption buttons，Tauri 没有等价配置，只能 `decorations(true)` + `titleBarStyle: Overlay`（会丢掉 46px 自绘标题栏的视觉） |
| `trafficLightPosition: {x:16,y:16}` | `window.ts:244`，常量在 `packages/shared/src/window-chrome.ts:18` | macOS 扩展 trait 上的交通灯位置设置（**待验证** API 名） | 若 Tauri 只支持 x 偏移，则 y 用 `hidden_title` + 顶部 padding 补偿，渲染层的 `--ds-traffic-light-edge: 76px`（`main.tsx:26-30`）不用改 |
| `show: false` + 首帧后 show | `window.ts:231` | `.visible(false)` + `window.show()`（在 `WebviewWindow::on_page_load` / `ready` 后） | 直接等价；注意 Tauri 的 `visible:false` 在 Windows 上仍会创建 WebView2 控制器 |
| `minWidth/minHeight` | `window.ts:296-315` `setNativeMinimumSize` 按工作区动态钳制 | `.min_inner_size()` + 运行时 `set_min_size` | 仓库的逻辑（`nativeWindowMinimumSize`，`window-native-behavior.ts`）依赖 `screen.getDisplayMatching().workArea` → 对应 `window.current_monitor()` + `monitor.work_area()`（**待验证** Tauri 是否给 work area，否则用 `monitor.size - taskbar` 估算） |
| `window-hide/show/focus` | `app-lifecycle.ts:214-220 toggleMainWindow` | `Window::hide/show/set_focus` | 等价 |
| `-webkit-app-region: drag` | `chrome.css:30,195,304,598,642,684` 等 34 处 | **无**（WebView2 忽略该属性；Tauri 的等价物是 HTML 属性 `data-tauri-drag-region`） | **必须 shim**：见 §5.3。渲染层 CSS 不改，靠 `--window-drag-region` 自定义属性判定命中 |
| `-webkit-app-region: no-drag` | 同上，26 处 | 同上 | shim 里 `--window-drag-region != drag` 即视为不可拖 |
| 双击标题栏最大化 | `src/lib/maximized-window-chrome.ts:32-46`（仅 macOS 修复） | 无原生等价（Windows 上 `decorations:false` 后双击不再自带） | 在 shim 的 `mousedown` 命中拖拽带且 `detail===2` 时调 `toggleMaximize` |
| `window.maximize()/unmaximize()/isMaximized()` | `window-ipc.ts:183` 起 | `toggle_maximize/is_maximized` | 等价；最大化事件 `tauri://resize` → 要区分 max/restore（Tauri 有 `is_maximized()` 轮询或 `WindowEvent::Resized` + 判定） |
| Windows 11 圆角 | `window-native-corners.ts` `installWindows11CornerController` | 无 | 保留（系统默认圆角即可），但 `applyWindowCornerRadius` 那套用 DWM API 的实现要删 |
| Windows 原生 Snap | `window-native-snap.ts` `installWindowsNativeSnap` | 无 | **待验证**：`decorations:false` 下 Tauri 是否仍支持 Aero Snap；若否，需 WM_NCHITTEST 钩子 |
| 背景色 / 透明 | `window-background.ts`、`applyMainWindowBackground` | `.background_color()` / `.transparent(true)` | 等价；`transparent` 在 macOS 需 `macOSPrivateApi` |
| `window.setTitle` / 标题 | 无（frameless） | `.title()` | 无需 |

### 4.2 IPC 与事件

| Electron | 现仓库用法 | Tauri 2 对应 | 差异 / 处置 |
|---|---|---|---|
| `ipcMain.handle(channel, fn)` | `ipc/register.ts:238,253`；`plugin-panel-host.ts:237,300` | `#[tauri::command]` + `Builder::invoke_handler(generate_handler![pi_invoke, ...])` | **不要**把 404 个通道做成 404 个 command（会导致 `capabilities` 爆炸）；用**一个** `pi_invoke(channel, args)` 命令 + Rust 内部路由（已有先例：`capabilities/default.json` 的注释明说 "Every privileged operation goes through the app's own pi_invoke router"） |
| `ipcRenderer.invoke(channel, ...args)` | `preload/index.ts:22-25` | 桥内 `window.__TAURI_INTERNALS__.invoke("pi_invoke", { channel, args })` | 注意 Tauri 的 args 是**单个对象**，参数打包成数组放进 `args` |
| 多参数 invoke | 渲染层大量 `invoke(ch, {a}, {b})`（如 `api.ts:820` sessionCreate 传 2 个参数） | — | 桥必须 `(...args) => invoke("pi_invoke", {channel, args})`，不能只取第一个 |
| 返回值 `Result<T>` 包装 | `wrap()`（`ipc/register.ts` 内）+ `api.ts:373-380` 解包 | Rust 返回 `serde_json::Value`，桥原样透传 | **必须保持** `{ok:true,data}` / `{ok:false,error:AppError}` 形状（`errors.ts:1-12`：`AppError = {code,message,details?,retriable?,causeCode?,traceId?}`），否则 615 个文件全挂 |
| 错误码 `errorCode` | `ErrorCodes`（`packages/shared/src/error-codes`）+ `rpc-error.ts` | 自定义 `#[derive(Serialize)] struct RpcError { code, message, details }` | 通道白名单拒绝要抛 `IPC channel not allowed: X`（`preload/index.ts:17` 原文），便于排查 |
| `ipcMain.on`（单向） | `plugin-panel-host.ts:263,273`（`pi-plugin-panel-drop` 等） | `#[tauri::command]` 或 `window.emit` 反向 | 插件面板那条留在 Node；若迁到 Tauri 用 command |
| `webContents.send(channel, payload)` | 统一经 `index.ts:493 sendToRenderer` | `window.emit(channel, payload)` | 白名单检查（`IPC_WHITELIST`）在 Rust 侧保留：`if !IPC_ALLOWED.contains(channel) { return }` |
| `ipcRenderer.on(channel, cb)` | `preload/index.ts:26-32`，返回 unsubscribe | `window.__TAURI__.event.listen(channel, ({payload}) => cb(payload))` | **Tauri 的 `listen` 是 async 返回 Promise<UnlistenFn>，而契约要求同步返回 `() => void`** → 桥内先返回一个闭包，内部 `pending.then(un => ...)`，并在卸载前缓存 |
| 事件通道命名 | `pi-desktop/agent/event/message` 等（含 `/`） | Tauri 事件名允许 `/`（**待验证** 是否限制字符集） | 若受限，用 `evt:` 前缀 + 内嵌原名映射表，桥内保持对外名字不变 |
| 事件广播粒度 | `webContents.send` 只发给主窗口 | `window.emit`（单窗口）/ `app.emit`（全局） | 插件面板与 Live Voice 小窗只应收到自己的事件 → 全部用 `window.emit` |
| `event.sender.id` 身份校验 | `assertMainWindowSender`（`register.ts:257`） | command 参数里带 `tauri::WebviewWindow`，比对 `label == "main"` | 等价 |

### 4.3 preload / contextBridge

| Electron | 现仓库用法 | Tauri 2 对应 | 差异 / 处置 |
|---|---|---|---|
| `contextBridge.exposeInMainWorld("piDesktop", api)` | `preload/index.ts:67` | `WebviewWindowBuilder::initialization_script(include_str!("bridge.js"))` | 无沙箱隔离：初始化脚本与页面同 world，渲染层可直接改写 `window.piDesktop`（Electron 下 contextBridge 是隔离的）。风险见 §6 R12 |
| `process.platform` | `preload/index.ts:47` | 注入常量（编译期 `cfg!(target_os)`） | 必须同步、首帧可用 |
| `process.argv` 里的 `--pi-desktop-locale=` | `preload/index.ts:9-13`、`window.ts:277` | 初始化脚本内联 JSON | 见 §5.2 |
| `process.argv` 里的启动动画参数 | `preload/index.ts:56` + `startup-animation.ts` `encodeStartupAnimationArgument` | 同上 | 渲染层 `decodeStartupAnimationArgument(process.argv)` 需要改成"读注入对象"（1 处，`useStartupAnimation.ts:107` 附近） |
| `webUtils.getPathForFile(file)` | `preload/index.ts:58-64` | **无** | 见 §6 R2 / §5.6 |
| `ipcRenderer.on` 的 `event.ports[0]` | `preload/index.ts:36-38`（Live Voice） | **无** | 见 §6 R4 / P5 |
| 第二套 preload `plugin-panel.ts`（`pluginBridge`） | `preload/plugin-panel.ts:80` | 子 WebView 的 `initialization_script` | 插件面板迁到 Tauri 后同样用初始化脚本；**P3 之前不动** |

### 4.4 对话框 / 菜单 / 剪贴板 / 图片

| Electron | 现仓库用法 | Tauri 2 对应 | 差异 / 处置 |
|---|---|---|---|
| `dialog.showOpenDialog` | 39 处（`composer-picker.ts`、`browser-downloads.ts:150`、`worktree`、`storage/ipc.ts:39`） | `tauri-plugin-dialog` 的 `open()`（Rust: `app.dialog().file().pick_folder()`） | 返回 `FileResponse`；**多选/目录混合选择**在 Tauri 要两次调用（`pick_files` + `pick_folder`），`storageChoose` 这类只选目录的无影响 |
| `dialog.showSaveDialog` | `browser-downloads.ts`、导出类 | `save_file()` | 等价 |
| `dialog.showMessageBox` | `close-behavior.ts:82,126`、`renderer-crash-loop-window.ts:33`、`lifecycle-dialog.ts` | `message()` / 自定义窗口 | 关闭确认框需要 3 个按钮（`ask`/`tray`/`quit`）+ "记住选择" → Tauri 的 `message` 支持 `buttons` 但不支持 checkbox，**要有自定义窗口作为兜底** |
| `Menu.buildFromTemplate` + `setContextMenu` | `app-lifecycle.ts:244`（托盘）、`work-panel-tab-menu.ts` | `tauri::menu::{Menu, MenuItem, PredefinedMenuItem}` + `TrayIcon::set_menu` | mac 模板图与分隔符语义一致 |
| `Menu.setApplicationMenu` | `application-menu.ts:243,247` | `app.set_menu(menu)` | macOS 全局菜单 + Windows 无人使用（frameless 自绘）；`application-menu.ts` 的 `installEditableContextMenu`（右键菜单）→ `Menu::popup` |
| 原生菜单动作 | `NATIVE_MENU_ACTIONS`（`protocol.ts:24-42`：undo/redo/cut/copy/paste/selectAll/reload/zoom/…） | `PredefinedMenuItem::{Undo,Redo,Cut,Copy,Paste,SelectAll}` + `WebviewWindow::eval` 兜底 | `reload/zoomIn/zoomOut/resetZoom/toggleFullScreen` 对应 `Webview::eval("location.reload()")`、`set_zoom`、`set_fullscreen` |
| `clipboard.readText/writeText/writeImage` | `clipboard-history.ts`、`composer-paste.ts`、`composer-clipboard-directories.ts` | `tauri-plugin-clipboard-manager` | 文本/图片 OK；**目录粘贴**（`readClipboardDirectories`，`api.ts:1150`）读的是 `CF_HDROP`/`NSFilenamesPboardType`，插件未必暴露（**待验证**）→ 兜底用 `windows`/`objc2` 直接读 |
| `nativeImage.createFromPath/resize` | `app-lifecycle.ts:266-276`（托盘）、`taskbar-unread-overlay.ts` | `tauri::image::Image::from_bytes` + `image` crate resize | 等价；mac 的 `setTemplateImage(true)` → `TrayIconBuilder::icon_as_template(true)` |
| `screen.getPrimaryDisplay/getDisplayMatching` | 13 处（窗口钳制、`clampBoundsToWorkArea`） | `app.available_monitors()` / `window.current_monitor()` | 无 `getDisplayMatching(rect)` → 自己算最大相交面积（`work-panel-window.ts` 里已有纯函数可移植） |
| `screen.getCursorScreenPoint` | `launcher.ts`（插件启动器定位） | `app.cursor_position()` | 等价 |

### 4.5 自定义协议与资源

CSP 原文（`apps/desktop/index.html:4-8`）：
`script-src 'self' 'unsafe-inline' 'unsafe-eval' blob: plugin-renderer:`、`img-src … plugin-asset:`、`media-src … pi-startup:`、`frame-src pi-genui:`、`connect-src … plugin-renderer:`。

| Electron | 现仓库用法 | Tauri 2 对应 | 差异 / 处置 |
|---|---|---|---|
| `protocol.registerSchemesAsPrivileged([...])` | `plugin-schemes.ts:18-23`（四个 scheme 一起注册，注释解释"只能注册一次"） | **无**（不需要特权声明） | 但 `standard`/`secure`/`supportFetchAPI`/`corsEnabled`/`stream` 的语义要**逐条补齐**，见下 |
| `protocol.handle("plugin-asset", …)` | `plugin-asset-protocol.ts:63`；privileges: standard+secure+fetch+cors+stream（:50-57） | `register_uri_scheme_protocol("plugin-asset", handler)` | Windows 上 URL 变成 `http://plugin-asset.localhost/<host>/<path>`；**CSP 里写 `plugin-asset:` 不再匹配** → 必须改成 `http://plugin-asset.localhost`（或开启 `use_https_scheme` 后用 `https://`） |
| `protocol.handle("plugin-renderer", …)` | `plugin-renderer-protocol.ts:92`；带 `corsEnabled`（插件 ES module 跨源 import） | 同上 + 响应头 `Access-Control-Allow-Origin: *` | **插件 `manifest.renderer` 的 ES module 动态 import 依赖 CORS**，Tauri 自定义协议默认不带 CORS 头 → 手动加 |
| `protocol.handle("pi-genui", …)` | `gen-ui-protocol.ts:164`；`frame-src` 里的 iframe | 同上 | iframe 内是独立 document；Windows 上 origin 变成 `http://pi-genui.localhost`，页面里的相对路径/`localStorage` 分区语义都变（`standard+secure` 时 Electron 给的是 `pi-genui://host/path`） |
| `protocol.handle("pi-startup", …)` | `startup-animation-protocol.ts:63`；`stream:true`（视频需 range） | 同上 + **必须实现 Range 请求** | Tauri 的 handler 返回 `http::Response`，要自己解析 `Range` 头并回 206，否则 `<video>` 无法 seek（现有实现用 `Readable.toWeb` 流式返回，`startup-animation-protocol.ts:83`） |
| `app://` / `file://` 加载 renderer | `loadFile(../renderer/index.html)`（`window.ts:2305`） | `WebviewUrl::App("index.html")` → `tauri://localhost`（Win 上是 `http://tauri.localhost`） | **CSP 的 `'self'` 语义随 origin 变**；`localStorage` 的 origin 也变 → **老用户升级后 renderer 本地状态（主题、侧栏偏好等）会"丢失"**，需一次性迁移脚本（读旧 `file://`/`app://` 的 IndexedDB/LS 不现实）→ 改为 P1 就把这些偏好搬进 host-core 设置 |
| `session.defaultSession.protocol` | 同上 | `register_uri_scheme_protocol` 是**全局**的（per-app，不是 per-webview） | 插件面板也要用同一套 handler，靠 path 里的 pluginId 区分 |


### 4.6 会话分区 / 子视图 / 下载 / 自动化

| Electron | 现仓库用法 | Tauri 2 对应 | 差异 / 处置 |
|---|---|---|---|
| `session.fromPartition("persist:work-browser")` | `browser-view.ts:40 PARTITION`、`:1037` | **无 per-webview 分区** | WebView2 的隔离粒度是 user data folder（整个 WebView2 环境）。选项：(a) 全应用一个 profile；(b) 每个分区一个 `WebContext`（需改 wry）；(c) 浏览器独立进程。**P3 决策点** |
| `session.fromPartition("persist:plugin-<id>")` | `plugin-panel-host.ts:177-184 pluginSessionPartition()`、`:476-477` | 同上 | 插件之间的 cookie 隔离是**安全边界的一部分**（插件 egress 白名单 `plugin-panel-host.ts:148`）。若退化成共享 profile，等于削弱隔离 → 需要在 PR 里显式声明为"已知安全回退" |
| `applyPluginEgressPolicy(ses, …)` | `plugin-panel-host.ts:551` | WebView2 `WebResourceRequested` 过滤 | **待验证** wry 是否暴露；否则只能在页面侧 `fetch` 拦截（不安全） |
| `new WebContentsView({webPreferences:{preload}})` | `browser-view.ts:1031`、`plugin-view-host.ts:557` | `WebviewBuilder::new(...).initialization_script(...)` + `window.add_child(...)` | 子 WebView 无法用 preload（无隔离 world），插件面板的 `pluginBridge`（1043 行）要在初始化脚本里重建 |
| `view.setBounds({x,y,width,height})` | `browser-view.ts:514-531`、`plugin-view-host.ts:348-358` | `Webview::set_position/set_size`（Logical） | 现有换算 `scaleBoundsToDip`（`plugin-view-bounds.ts:11`）可直接移植；注意 Tauri 的 position 是**相对父窗口客户区**，与 Electron 的 `contentView` 坐标系一致 |
| `contentView.addChildView/removeChildView` | `browser-view.ts:589`、`plugin-view-host.ts:446,508` | `Window::add_child` / `Webview::close()` | 无 `removeChildView` → 只能销毁重建（会丢页面状态），**视图要缓存而不是反复销毁** |
| `view.setVisible(false)` | `plugin-view-host.ts:209,358` | `Webview::hide()/show()` | **待验证** hide 后是否仍占 GPU；若否，用 `set_size(0,0)` 兜底 |
| `wc.setZoomFactor` | `browser-view.ts:799`、`plugin-view-host.ts` `applyZoom` | `Webview::set_zoom(f64)` | 等价；注意 Electron 的 zoom 影响 CSS px，Tauri 的 `set_zoom` 也是 |
| `session.on("will-download")` | `browser-downloads.ts:165`、`item.setSavePath`(:207) | WebView2 `DownloadStarting` 事件 | **待验证** wry 暴露与否；否则下载会落到默认目录，功能退化 |
| `webContents.findInPage` | `browser-find.ts:4`（注释说明不用它，自己实现高亮） | WebView2 `Find` | 现状已绕开，无需迁移 |
| `wc.debugger.attach("1.3")` + `sendCommand` | `browser-cdp.ts:153`，白名单 30+ 方法（`BROWSER_CDP_ALLOWLIST`） | WebView2 `CallDevToolsProtocolMethod` | wry 不暴露 → `with_webview` 取 `ICoreWebView2` COM 接口；`Page.captureScreenshot`/`Input.dispatchMouseEvent` 在 WebView2 都支持，但**返回格式与 target 概念不同**（无 Target 域） |
| `wc.capturePage()` | `browser-capture.ts` | `WebviewWindow::...` 无；用 CDP `Page.captureScreenshot` | 同一路径解决 |
| `wc.setUserAgent` | `browser-cloak.ts` | `WebviewBuilder::user_agent()` | 等价（仅创建时，运行时改需 CDP） |
| `contents.setWindowOpenHandler` | `index.ts:1127`、`browser-view.ts`、`plugin-view-host.ts:583` | `WebviewBuilder::on_new_window` 或注入 JS 拦 `window.open` | Tauri 默认**会**开新窗口；必须显式禁用（`on_new_window` 返回 deny），否则插件页面能弹出无策略窗口（现有 `index.ts:1127` 正是全局 deny） |
| `will-attach-webview` → `preventDefault` | `index.ts:1129-1131`（禁 `<webview>` 标签） | 不存在该标签 | 无需迁移 |
| `wc.session.setPermissionRequestHandler` | `browser-view.ts:1072`、`plugin-panel-host.ts:148` | WebView2 `PermissionRequested` | 同 egress 问题，**待验证** wry 暴露 |

### 4.7 系统集成

| Electron | 现仓库用法 | Tauri 2 对应 | 差异 / 处置 |
|---|---|---|---|
| `shell.openExternal(url)` | 9 处，全部经 `safe-open-external.ts`（`parseAllowedExternalUrl`，:14） | `tauri-plugin-opener` 的 `open_url()` | 保留白名单函数（纯函数，可直接移植成 Rust 或留在调用点前校验）；`openPath`（工作区文件）→ `open_path()` |
| `powerSaveBlocker.start("prevent-display-sleep")` | `app-lifecycle.ts:586,591` + `keep-awake.ts` | **无插件** | `SetThreadExecutionState(ES_DISPLAY_REQUIRED)`（Win）/ `IOPMAssertionCreateWithName`（mac）/ `systemd-inhibit`（Linux） |
| `globalShortcut.register/unregister` | `launcher.ts:297,306,346,351`；`shutdown.ts:155,159` | `tauri-plugin-global-shortcut` | 等价；注册失败（被占用）要像现在一样返回 `{registered:false}` 并提示 |
| `nativeTheme.themeSource` / `shouldUseDarkColors` | `app-lifecycle.ts:628-629,679,783-784` | `Window::set_theme` / `app.set_theme` + `theme()` | `themeSource="system"` 时跟随 OS：Tauri 的 `theme_changed` 事件；`shouldUseDarkColors` → `window.theme() == Theme::Dark` |
| `new Notification()` + `show()` + `click` | `notification-ipc.ts:143`、`services/desktop-services.ts:37,44` | `tauri-plugin-notification` | 点击回调 `onAction`；**Windows 上必须注册 AppUserModelID**，否则 toast 不显示或点击不回跳（见 §6 R10） |
| `Tray` + `setContextMenu` | `app-lifecycle.ts:244,276-290` | `TrayIconBuilder` + `set_menu` | 见 P4 闪烁备注 |
| `app.setBadgeCount` / 任务栏 overlay | `taskbar-unread-badge.ts`、`taskbar-unread-overlay.ts` | macOS `set_badge_count` 有；Windows overlay 无 | Win 用 `ITaskbarList3::SetOverlayIcon` |
| `app.getPath("userData"/"crashDumps"/"logs")` | `storage/bootstrap.ts`、`startup.ts:202` `app.getPath("crashDumps")` | `app.path().app_data_dir()/app_log_dir()` | 路径**不同**（Electron `%APPDATA%/PI-Desktop`，Tauri 用 `identifier`）。必须显式 `app.set_path` 或自算，否则老用户数据目录变了 |
| `safeStorage.encryptString/decryptString` | `startup.ts:259-261`、`remote-host-registry.ts:252` | 无 | Windows `CryptProtectData`（DPAPI）/ macOS Keychain。**密文格式不同 → 已配对的远程主机 token 需重新配对**（要在发布说明里写） |
| `crashReporter` | 未使用（`crash-report.ts` 是自研 dump 上报） | 无 | 保留自研逻辑 |
| `app.relaunch()` | `index.ts:1001`（存储迁移后重启） | `app.restart()` | 等价 |
| `app.requestSingleInstanceLock` + `second-instance` | `installation.ts:19`、`entry.ts:10-16` | `tauri-plugin-single-instance` | 等价；`PI_DESKTOP_DATA_DIR` 存在时不强制（`installation.ts:18`） |
| `powerMonitor.on("suspend"/"lock-screen")` | `index.ts:1163-1164` | 无插件 | 用于结束 Live Voice 通话；**P5 专属**，可在 P5 用平台 API 补 |
| `webContents.openDevTools({mode:"detach"})` | `diagnostics-ipc.ts:44`、`window.ts:2302` | `WebviewWindow::open_devtools()` | Tauri 的 devtools 需 `devtools` feature 且 release 也可开；detach 模式不支持（内嵌面板） |
| `app.getVersion()` | `app-ipc.ts:73` | `app.package_info().version` | `tauri.conf.json` 的 `version` 要在构建时与 `package.json` 同步（现在 `0.24.0` vs `0.24.0-fork.49` 已不一致 —— **必须脚本化**） |
| `app.getLocale()` | `window.ts:277` | `tauri-plugin-os` 的 `locale()` | 等价；注意返回形如 `zh-CN` vs Electron 的 `zh-CN`，需比对 |
| `app.setAboutPanelOptions` | `startup.ts:229-233` | 无 | macOS 需自建 about 菜单项 |

### 4.8 打包 / 更新 / 安装产物

| Electron | 现仓库用法 | Tauri 2 对应 | 差异 / 处置 |
|---|---|---|---|
| `electron-builder` `target: nsis` | `package.json` build.win（x64，`artifactName PI-Desktop-Setup-${version}.${ext}`） | `bundle.targets: ["nsis"]` | NSIS 模板不同：Tauri 的 `installMode`（`currentUser`/`perMachine`）、`installerHooks` 替代 `build/installer.nsh` |
| `target: zip` / `portable` | 同上 | `bundle.targets` 加 `zip`；portable 无内置 → 用 `nsis` + `Portable` 变体（**待验证** Tauri 2 是否支持 portable） | 若无法 portable，用 NSIS 的 `--portable` 参数化构建 |
| `target: dmg` / `zip`（mac） | `package.json` build.mac | `dmg` + `app` | 背景图/窗口布局需在 `bundle.macOS.dmg` 重现（现有 `dmg-background.png`） |
| `target: AppImage/deb/rpm`（linux） | 同上 | `appimage`/`deb`/`rpm` | rpm 依赖 `rpmbuild`，CI 要装 |
| `asarUnpack`（`@koromix/**/*.node`、`transcribe-cpp`） | `package.json` build.asarUnpack | 无 asar | 资源直接落地，`transcribe-native-library.ts` 的 asar 路径改写逻辑可删（但要保留 `TRANSCRIBE_LIBRARY` 指向） |
| `electron-updater` + `latest.yml` | `updater.ts:24,358,407,461` | `tauri-plugin-updater` + `latest.json`（minisign 签名） | **不兼容**。两条路：(a) 双产物（旧版留 electron-updater 源）；(b) 生成器把 Tauri 产物写成 `latest.yml` 结构。签名密钥体系也必须新建 |
| `extraResources`（agent-runtime、skills、gen-ui、plugins、models.dev、bin/host-core） | `package.json` build.mac/win/linux.extraResources | `bundle.resources: { "resources/agent-runtime": "agent-runtime", ... }` | 路径映射要一一对应；代码里读资源位置的 `process.resourcesPath`（`host-process.ts:30`、`agent-sidecar.ts:21`）→ `app.path().resource_dir()` |
| 自动更新 UI 状态 | `updatesGetState/Check/Download/Install/OpenReleases/Dismiss`（`app-ipc.ts:227-238`）+ `UpdateState` | 自建状态机包一层 `tauri-plugin-updater` | 渲染层的 `UpdateState` 形状不可变 → 需要适配层（约 300 行） |
| 渠道/预发布 | `update-policy.ts`、`update-cache.ts` | Tauri updater 支持 `endpoints` 多源 + `channels` | 语义要对齐（`beta` 通道映射到不同 endpoint） |

### 4.9 其他零散项

| Electron | 现仓库用法 | Tauri 2 对应 | 处置 |
|---|---|---|---|
| `app.isPackaged` | `installation.ts:11`、`data-paths.ts` | `tauri::is_dev()` 或 `cfg!(debug_assertions)` | 注意 dev 与 debug 不完全等价（`cargo build --release` + dev server 的组合） |
| `module-path.ts getModuleDirectory(import.meta.url)` | 全仓用于定位资源 | 编译期 `env!("CARGO_MANIFEST_DIR")` / `app.path()` | Rust 侧无需该函数 |
| `process.execPath` + `ELECTRON_RUN_AS_NODE` | `agent-sidecar.ts:64,80` | 打包的 `bin/node`（pi-host `bundle.mjs` 已产出） | **必须**随包分发 Node，否则 sidecar 无法启动 |
| `utilityProcess.fork` | `plugin-host-process.mjs` 用 `process.parentPort` | `std::process::Command` + stdio 帧 | 插件宿主改为普通 fork，改 `plugin-host-process.mjs` 的父通道实现（约 30 行） |
| `nativeTheme.on("updated")` | `app-lifecycle.ts:783` | `WindowEvent::ThemeChanged` | 等价 |
| 应用菜单快捷键 | `application-menu.ts`（含 keybindings） | `MenuItem::with_accelerator` | 自定义 keybinding（`settings.keybindings`）→ Tauri 需运行时重建菜单 |


---

## 5. 保留的渲染层契约（bridge shim 规格）

### 5.1 必须重建的 7 个字段

`apps/desktop/src/lib/api.ts:346-367` 声明的契约，一字不改：

```ts
window.piDesktop = {
  invoke: <T>(channel: string, ...args: unknown[]) => Promise<Result<T>>,
  on: (channel: string, listener: (...args: unknown[]) => void) => () => void,
  onLiveVoicePort?: () => () => void,          // P5 前可缺失，调用点已用 ?.
  channels: IPC,                                // 404 个常量的对象树
  platform: NodeJS.Platform,                    // 首帧同步可用
  locale?: string,                              // 首帧同步可用
  startupAnimation?: StartupAnimationDescriptor | null,
  getDroppedFilePath?: (file: File) => string | null,
};
```

注意 `onLiveVoicePort` 在 `api.ts:363` 已是可选，`live-call-controller.ts:93` 用 `window.piDesktop?.onLiveVoicePort?.() ?? (() => undefined)` 兜底 → **P0–P4 可以不实现它**，这是唯一可以合法缺失的成员。

### 5.2 注入方式：initialization_script

Tauri 的初始化脚本在页面脚本之前、Tauri 自身内部脚本之后执行，是唯一能"首帧前提供同步值"的机制（等价于 Electron 的 `additionalArguments`，`window.ts:276-285`）。

Rust 侧（`window.rs`）：

```rust
let boot = serde_json::json!({
    // 必须是 Node 的 process.platform 取值，渲染层按 "darwin" 判分支（main.tsx:26、WindowControls.tsx:20）
    "platform": if cfg!(target_os = "macos") { "darwin" }
                else if cfg!(target_os = "windows") { "win32" } else { "linux" },
    "locale": tauri_plugin_os::locale(),        // 对应 app.getLocale()
    "startupAnimation": startup_animation,      // 对应 decodeStartupAnimationArgument()
    "version": app.package_info().version.to_string(),
    "channels": include_str!("../../../../packages/shared/generated/ipc-channels.json"),
});

WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
    .initialization_script(include_str!("bridge.js"))
    .initialization_script(&format!("window.__PI_BOOT__ = {boot};"))
    .decorations(false)
    .visible(false)
    .drag_drop_enabled(false)          // 与 src-tauri/tauri.conf.json 一致
    .zoom_hotkeys_enabled(false)
    .build()?;
```

`channels` 字段目前**没有渲染层读者**（`grep -rn "piDesktop\.channels" apps/desktop/src` 为空；`api.ts` 用的是从包内 `import` 的 `IPC`），但 `preload/index.ts:43` 把它作为同步值暴露，第三方/插件代码可能依赖它，所以必须照旧提供。**生成物必须与 `packages/shared/src/protocol.ts` 完全一致**：由 `scripts/gen-ipc-channels.mjs` 生成，CI 里用 `git diff --exit-code` 校验；同一份 JSON 也作为 Rust 侧 `ALLOWED` 白名单的唯一来源，避免两份名单漂移。

### 5.3 bridge.js 骨架

```js
// src-tauri/src/bridge.js —— 在页面脚本前执行
(function () {
  const BOOT = window.__PI_BOOT__ || {};
  const ALLOWED = new Set();
  (function walk(node) {                     // 展开 IPC 对象树取叶子字符串
    for (const v of Object.values(node || {})) {
      if (typeof v === "string") ALLOWED.add(v);
      else if (v && typeof v === "object") walk(v);
    }
  })(BOOT.channels);

  const invokeRaw = (cmd, args) =>
    window.__TAURI_INTERNALS__.invoke(cmd, args);   // withGlobalTauri:true 亦可走 __TAURI__

  function assertChannel(channel) {
    if (!ALLOWED.has(channel)) throw new Error("IPC channel not allowed: " + channel);
  }

  // ---- 拖拽带：WebView2 无 -webkit-app-region，用 --window-drag-region 判定 ----
  let dragging = false;
  window.addEventListener("mousedown", (e) => {
    if (e.button !== 0 || !(e.target instanceof Element)) return;
    const region = getComputedStyle(e.target).getPropertyValue("--window-drag-region").trim();
    if (region !== "drag") return;
    if (e.detail === 2) {                                  // 双击最大化
      e.preventDefault();
      invokeRaw("pi_invoke", { channel: "pi-desktop/window/control", args: [{ action: "toggleMaximize" }] });
      return;
    }
    e.preventDefault();
    dragging = true;
    invokeRaw("plugin:window|start_dragging", { label: "main" }).finally(() => { dragging = false; });
  }, true);
  // 拖拽期间吞掉 click/选择，避免 220ms 后误触
  window.addEventListener("click", (e) => { if (dragging) { e.stopPropagation(); e.preventDefault(); } }, true);
  window.addEventListener("selectstart", (e) => {
    if (getComputedStyle(e.target).getPropertyValue("--window-drag-region").trim() === "drag") e.preventDefault();
  }, true);

  // ---- 事件：Tauri 的 listen() 返回 Promise<UnlistenFn>，契约要求同步返回 unsubscribe ----
  let nextId = 1;
  const handlers = new Map();          // id -> listener

  function on(channel, listener) {
    assertChannel(channel);
    const id = nextId++;
    handlers.set(id, listener);
    let un = null, cancelled = false;
    // 自己分配 callback id（Rust 侧 emit 的 payload 会以该 id 回到 runCallback）
    invokeRaw("plugin:event|listen", {
      event: channel,
      target: { kind: "Window", label: "main" },
      handler: id,
    }).then((u) => { un = u; if (cancelled) u(); });
    return () => {
      cancelled = true;
      handlers.delete(id);
      if (un) un();
      else invokeRaw("plugin:event|unlisten", { event: channel, eventId: id }).catch(() => {});
    };
  }

  // Tauri 的事件分发会调用 __TAURI_INTERNALS__.runCallback(id, payload)，
  // 引导脚本里把 id 空间接管到 handlers：
  const prevRun = window.__TAURI_INTERNALS__.runCallback;
  window.__TAURI_INTERNALS__.runCallback = (id, data) => {
    const fn = handlers.get(id);
    if (fn) { fn(data); return; }
    return prevRun(id, data);
  };

  window.piDesktop = {
    invoke: async (channel, ...args) => {
      assertChannel(channel);
      try {
        const value = await invokeRaw("pi_invoke", { channel, args });
        return { ok: true, data: value };
      } catch (e) {
        const err = e && typeof e === "object" ? e : { message: String(e) };
        return { ok: false, error: { code: err.code || "INTERNAL", message: err.message || "invoke failed", details: err.details, retriable: err.retriable } };
      }
    },
    on,
    channels: BOOT.channels,
    platform: BOOT.platform,
    locale: BOOT.locale,
    startupAnimation: BOOT.startupAnimation ?? null,
    getDroppedFilePath: (file) => (file && file.__piPath) || null,   // 见 §5.6
  };
})();
```

要点：

- **`invoke` 必须始终 resolve**，绝不 reject：`api.ts:368-386` 假定 `result.ok` 存在，reject 会变成未捕获异常（`api.ts` 的 `invoke` 没有 try/catch）。
- **错误形状固定** `AppError`（`errors.ts:1-8`）：`api.ts:373-385` 直接读 `result.error.code/message/details` 并把它们挂到抛出的 `Error` 上。
- **通道白名单必须与 `IPC_WHITELIST`（`protocol.ts:591`）等价**，否则插件页面或注入脚本能调任意 command。Rust 侧 `pi_invoke` 里**再校验一次**（纵深防御，Tauri capability 只约束 command 名，不约束参数）。

### 5.4 Rust 侧命令与路由

```rust
#[derive(serde::Serialize)]
struct RpcError { code: String, message: String, details: Option<serde_json::Value> }

#[tauri::command]
async fn pi_invoke(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, app::AppState>,
    channel: String,
    args: Vec<serde_json::Value>,
) -> Result<serde_json::Value, RpcError> {
    if window.label() != "main" { return Err(perm_denied()); }
    if !channels::ALLOWED.contains(&channel.as_str()) {
        return Err(RpcError { code: "INVALID_ARGUMENT".into(), message: format!("IPC channel not allowed: {channel}"), details: None });
    }
    channels::dispatch(&state, &channel, &args).await
}
```

`dispatch` 三分（顺序即优先级，对应 §2.5 规则）：

```rust
match channel {
    c if SHELL.contains(c)      => channels::shell::handle(&state, c, &args).await,
    c if HOST_ROUTES.contains(c)=> channels::host::forward(&state, c, &args).await,   // 153 条
    c if CAPABILITY.contains(c) => channels::capability::forward(&state, c, &args).await,
    _ => Err(unimplemented_channel(channel)),
}
```

`unimplemented_channel` 返回 `{code:"NOT_IMPLEMENTED", message:"channel X not migrated yet"}` —— 这正是 P0–P4 期间"未迁移通道"的可观测标记，渲染层会显示错误而不是白屏。

### 5.5 CSP 重写

`apps/desktop/index.html:4-8` 的 CSP 在 Tauri 下有两种放法，**推荐 B**：

- A：保留 `<meta http-equiv>` —— 但 `'self'` 现在指向 `http://tauri.localhost`，且自定义 scheme 的 origin 变了。
- B：删掉 `<meta>`，在 `tauri.conf.json` 的 `app.security.csp` 里写（Tauri 会注入到响应头，且支持 `nonce`/`hash` 占位）。这也让 `dev` 与 `prod` 能用不同策略（`devCsp`）。

新 CSP 草案（Windows 形态，`http://<scheme>.localhost`）：

```
default-src 'self';
script-src 'self' 'unsafe-inline' 'unsafe-eval' blob: http://plugin-renderer.localhost;
style-src 'self' 'unsafe-inline' http://plugin-renderer.localhost;
img-src 'self' data: blob: https: http://plugin-asset.localhost http://plugin-renderer.localhost;
font-src 'self' data: http://plugin-asset.localhost;
media-src 'self' data: blob: https: http://pi-startup.localhost;
connect-src 'self' ws://localhost:* http://localhost:* ws://127.0.0.1:* http://127.0.0.1:* http://plugin-renderer.localhost;
frame-src http://pi-genui.localhost;
```

必须同时验证：`'unsafe-eval'` 在 WebView2 上是否还需要（Vite dev 需要，prod 可能不需要 —— 现状是保留的，先保留）。macOS/Linux 上 Tauri 用 `<scheme>://localhost`，因此 CSP 需要**按平台生成**，不能写死一份。

### 5.6 getDroppedFilePath 与拖拽路径

`webUtils.getPathForFile` 无等价物。三条路，按可靠性排序：

1. **`dragDropEnabled: true` + Tauri 的 `tauri://drag-drop` 事件**：Tauri 拦截 OS 拖放，给出绝对路径列表 + 物理坐标。代价是 **HTML5 `dragenter/dragover/drop` 不再触发**，而渲染层依赖它们（`Sidebar.tsx:2089`、`useComposerAttachments.ts:567` 用 `event.dataTransfer`）。
2. **保持 `dragDropEnabled: false`，自己补路径**：WebView2 的 `File` 对象不带路径（`webkitRelativePath` 为空）。可在 `drop` 时把 `File` 上传到 Rust 侧临时目录再读——**不推荐**（大文件/目录会失败）。
3. **混合**：`dragDropEnabled: false` 保留 HTML5 事件，同时 Rust 用 `WM_DROPFILES` 钩子拿路径 + 屏幕坐标，桥内按"最近的 drop 事件时间戳 + 坐标"配对。**待验证**可行性（顺序与时序不保证）。

**推荐 1**，并把这 4 个调用点改成"drop 事件里用 `__piPath` 还原"：Rust 在 `drag-drop` 时按坐标做命中测试，把路径写进一个 `HashMap<file_name, path>` 并通过 `window.emit("pi-desktop/drag-paths", paths)` 推给渲染层，桥在 `drop` 的微任务里按 `File.name` 查表填充 `file.__piPath`。**这 4 个调用点是迁移中唯一需要改的渲染层代码**（约 40 行），且 `getDroppedFilePath` 签名不变。

### 5.7 Live Voice 端口（P5 前可缺省）

`preload/index.ts:33-42` + `live-voice/audio-port.ts:37` 的 `MessageChannelMain` → `window.postMessage(..., [port])` 链路在 WebView2 下不可复制。P5 方案：

- Rust 起 `127.0.0.1:0` 的 WebSocket（tokio-tungstenite），把端口号在 `prepare` 通道的返回值里给渲染层；
- 渲染层把 `AudioWorkletNode` 的 PCM 直接 `ws.send()`（`live-call-controller.ts` 已是 worker 侧，改 20 行）；
- Rust 侧把帧转给能力宿主（Node）里的 `call-service.ts`。

**注意**：这条链路是"低延迟音频"，WebSocket 帧开销（每 20ms 一帧，Opus 编码后约 40–80 字节）可接受，但**必须实测**（§8 P5 的延迟断言）。

### 5.8 渲染层需要改动的全部清单（共 6 处）

| 文件 | 行 | 改什么 |
|---|---|---|
| `src/lib/api.ts` | 363, 1152-1153 | 无改动（`?` 可选已就绪）；仅在类型注释里补 Tauri 说明 |
| `src/features/app/useStartupAnimation.ts` | 107 | `window.piDesktop?.startupAnimation` 保持；删除对 `process.argv` 的隐式依赖（若有） |
| `src/components/Sidebar.tsx` | 2089 | drop 路径还原（§5.6） |
| `src/features/chat/composer/hooks/useComposerAttachments.ts` | 275, 282, 567 | 同上 |
| `src/components/settings/RemoteHostsPage.tsx` | 192 | 同上 |
| `src/styles/chrome.css` + `chat-shell.css` | 34 处 | **不改**（`--window-drag-region` 已存在；`-webkit-app-region` 留着无副作用） |

其余 609 个文件零改动。


---

## 6. 风险清单（WebView2 vs Chromium 及周边）

严重度：**S1** 会阻断功能，**S2** 会明显退化，**S3** 可接受。

| # | 风险 | 现象与证据 | 影响面 | 缓解 | 状态 |
|---|---|---|---|---|---|
| R1 | **`-webkit-app-region` 在 WebView2 是空操作** | `chrome.css:30,195,304,598,642,684` 等 34 处依赖它；WebView2 不实现该属性 | 整个自绘标题栏不能拖 → 窗口无法移动，属"立刻致命" | `--window-drag-region` 自定义属性（仓库已有，`maximized-window-chrome.ts:37` 已在读它）+ §5.3 的 mousedown shim | 方案确定 |
| R2 | **`webUtils.getPathForFile` 无等价物** | `preload/index.ts:58-64`；4 个调用点（§5.6） | 拖文件进 Composer / 侧栏 / 远程主机身份文件全废 | `dragDotDropEnabled:true` + 路径回填；或 native drop 钩子 | **待验证**（需 P0 探针实测 WebView2 `File` 是否带任何路径线索） |
| R3 | **`session.fromPartition` 无 per-view 隔离** | `browser-view.ts:1037`、`plugin-panel-host.ts:476`、`plugin-view-host.ts:547` | 插件 cookie 隔离（安全边界）、浏览器会话隔离 | 单 profile 或 per-context（改 wry） | **待验证** wry 是否暴露 `data_directory` |
| R4 | **`MessageChannelMain` 不存在** | `live-voice/audio-port.ts:1,37`、`preload/index.ts:33-42` | Live Voice 完全不可用（P5 才处理，但 P0 起就该确认"可缺省"不崩） | §5.7 的 loopback WS | 方案确定，性能待测 |
| R5 | **自定义 scheme origin 改变** | `plugin-schemes.ts:18-23` 四个 scheme；CSP 与插件 ES module 的动态 import（`plugin-renderer-protocol.ts:92` 带 `corsEnabled`） | 插件渲染器加载失败、GenUI iframe 白屏、启动动画视频不播 | 生成平台相关 CSP；handler 里补 `Access-Control-Allow-Origin`；`pi-startup` 实现 Range | 方案确定 |
| R6 | **`pi-startup` 的 `<video>` 需要 Range** | `startup-animation-protocol.ts:83` 用流式 Response；WebView2 对 `http://` 视频会发 `Range: bytes=0-` | 启动动画黑屏/不能循环 | handler 解析 Range 回 206 | 方案确定 |
| R7 | **IME（中文/日文输入）** | 渲染层有大量受控 `<textarea>`/`contenteditable`（Composer）；WebView2 的 `compositionstart/update/end` 时序在部分版本与 Chromium 有差异 | 输入法组字丢字/重复上屏，中文用户体验灾难 | 必须在 P0 就做 IME 冒烟（拼音输入"你好"逐字 + 长句）；必要时用 `beforeinput` 兜底 | **待验证** |
| R8 | **下载处理** | `browser-downloads.ts:165 will-download` + `:207 setSavePath` + 下载面板 | 内嵌浏览器下载不可用/落错目录 | WebView2 `DownloadStarting`（需 wry 暴露，**待验证**）；否则 CDP `Browser.setDownloadBehavior` | **待验证** |
| R9 | **DevTools** | `diagnostics-ipc.ts:34-44`（detach 模式）、`window.ts:2302`（`PI_DESKTOP_DEVTOOLS=1`） | 开发者无法调试；社区 issue 模板会失效 | `open_devtools()`（内嵌面板）+ 保留 `devtools` feature；日志走现有 `logger.ts` | 可接受 |
| R10 | **通知点击激活** | `notification-ipc.ts:143` + `notification-policy.ts` 的可见性抑制；Windows 需 AppUserModelID | 点通知不回跳 → "任务完成"提醒失去意义 | `tauri-plugin-notification` + 显式设置 AUMID（NSIS 快捷方式属性）；点击 → `restoreMainWindow` + `openSession` | 方案确定，AUMID 细节**待验证** |
| R11 | **标题栏窗口控制（Windows 11 Snap / 圆角 / thickFrame）** | `window.ts:256-257`、`window-native-snap.ts`、`window-native-corners.ts` | 拖到屏幕边缘不吸附、无圆角、无双击最大化 | 自绘热区 + `WM_NCHITTEST`；或接受退化 | **待验证** |
| R12 | **无 contextBridge 隔离** | Electron 下 `preload/index.ts` 在隔离 world；Tauri 初始化脚本与页面同 world | 插件页面若能拿到主窗口的 `piDesktop`，就能绕过通道白名单（Rust 侧二次校验可挡） | Rust 侧校验 + 子 WebView 不注入 `piDesktop`（只注入 `pluginBridge`） | 方案确定 |
| R13 | **字体渲染与度量差异** | 大量布局依赖 `--ds-*` 尺寸与 `46px` 标题栏（`chrome.css`、`plugin-panel-chrome.ts:1` `PLUGIN_PANEL_TITLEBAR_HEIGHT = 46`） | 1–2px 错位、文本截断 | P0 做视觉回归截图比对（现状有 `browser-capture.ts` 与 `window.ts:2280` 附近的 CAPTURE 脚本可参考） | 待测 |
| R14 | **视频/音频编解码** | WebView2 跟随 Edge：H.264/AAC 通常可用，但依赖系统组件（`WebView2 Runtime` 版本） | 启动动画（可能是 mp4/webm）不播；插件音频失效 | 启动动画改用 WebM/VP9（Chromium 与 Edge 都内建）；或退化为静态图 | **待验证** |
| R15 | **`localStorage`/IndexedDB origin 变更** | renderer 从 `file://`/`app://` 迁到 `http://tauri.localhost` | 主题、侧栏折叠、草稿等本地状态丢失 | P1 把偏好迁进 host-core；首次启动做一次性"空白态引导" | 方案确定 |
| R16 | **`safeStorage` 密文不兼容** | `startup.ts:259-261`、`remote-host-registry.ts:252` | 已配对远程主机需重新配对 | 发布说明 + 检测到旧密文时提示重配对 | 方案确定 |
| R17 | **更新链断裂** | `electron-updater`（`updater.ts:24`）vs `tauri-plugin-updater` | 老用户收不到新版本 | 双源并存或 `latest.yml` 生成器（§4.8） | 方案确定 |
| R18 | **Node 运行时体积** | pi-host bundle 里 `bin/node` 约 45–70MB（`bundle.mjs:1-16`） | 安装包不降反升（去掉 Electron 的 150MB，加入 Node 的 50MB） | 可接受；或长期把能力宿主改为 Bun/单文件（**不推荐在迁移期做**） | 已接受 |

**必须在前两周用探针程序验证的 5 项**（否则后面所有估算失效）：

1. R2：WebView2 里拖入文件的 `File` 是否有任何路径线索。
2. R3：`tauri::webview::WebviewBuilder` 是否支持 per-webview `data_directory`。
3. R7：IME 组字时序。
4. R8：`DownloadStarting` 是否可从 wry 拿到。
5. R11：`decorations:false` 下 Aero Snap 是否仍工作。

---

## 7. 工作量估算

**假设**（不写清楚就是耍流氓）：

- 1 名熟悉 Rust + Tauri 2 的工程师为 1 人周 = 5 个有效工作日；**不含**代码评审、CI 搭建、发布演练的等待时间。
- 团队已有 Electron 版本的领域知识（不需要重新理解业务）。
- WebView2 能力缺口（§6 的 5 项探针）**结论为"可缓解"**；若 R3/R8 结论为"不可实现"，P3 追加 4–6 人周。
- 不含设计改版、不含新功能、不含 macOS 公证账号申请等外部依赖等待。
- 双栈共存（Electron 仍可构建）带来的额外维护成本按 +10% 计入各阶段。

| 阶段 | 内容 | 人周 | 并行度 | 关键不确定性 |
|---|---|---|---|---|
| **P0** | 收口已落地的 shell（`fa5cdb8`）：错误形状、CSP、注入常量、macOS chrome、白名单生成 | **4** | 2 人 × 2 周 | 交通灯位置 API、Aero Snap、IME 初测 |
| **P1** | 存储位置/迁移/单实例、设置读写、系统字体、启动动画协议 | **3.5** | 1.5 人 | `storage-location.json` 兼容、字体枚举 |
| **P2** | host-core 客户端、握手、153 通道转发、事件 pump、schema diff 校验 | **7** | 2 人 × 3.5 周 | 通道映射准确性、事件保序、`enrichSession` 类后处理 |
| **P3** | 子 WebView 抽象、浏览器、插件视图、下载、egress、CDP | **10** | 2 人 × 5 周 | 分区隔离（R3）、下载（R8）、CDP COM |
| **P4** | 托盘、通知、更新状态机、快捷键、防息屏、关闭行为 | **5** | 1.5 人 | 托盘菜单差分、AUMID、更新双源 |
| **P5** | Live Voice 传输重做、语音转写宿主、computer-use、插件宿主 fork 改造 | **6** | 2 人 × 3 周 | 音频延迟、覆盖层点击穿透 |
| **P6** | 打包、资源、Node 运行时、签名、升级路径、CI | **5** | 1.5 人 | 老版本升级、公证、portable |
| **合计** | | **40.5** | | |
| 缓冲（15%） | 探针结论不利 / 平台差异返工 | **+6** | | |
| **总计** | | **≈ 46.5 人周**（乐观 34，悲观 52） | 3 人并行 ≈ **15–17 周** | |

分路线对照：

| 路线 | 人周 | 说明 |
|---|---|---|
| A 纯 Rust | 95–130 | 不可行（插件/语音原理上不能重写） |
| B Node 侧车 | 18–24 + 6–8 返工 = **24–32** | 到"能跑"最快，但 P3 必须重做 |
| **C 增量 Rust** | **40.5（含缓冲 ≈46.5）** | 推荐 |

> 与 B 的差额（约 10–14 人周）买的是：进程数从 4 降到 2–3、内存下降、去掉 8 万行 Electron 耦合、以及**不再需要维护一个 "electron 兼容层" 这种长期负债**。若目标只是"一年内换个壳"，选 B；若目标是"长期摆脱 Electron"，选 C。


---

## 8. 验收清单（每阶段的命令与可观测结果）

约定：`$R` = 仓库根；`$T` = `apps/desktop/src-tauri`；`PI_DESKTOP_DATA_DIR` 用于隔离数据。

### 8.0 全阶段通用闸门

| 检查 | 命令 | 期望 |
|---|---|---|
| 渲染层未被改动 | `git -C $R diff --stat -- apps/desktop/src` | ≤ 6 个文件（§5.8 清单），行数 ≤ 120 |
| 新代码无 Electron 依赖 | `rg -n 'from "electron"' $T/src` | 0 命中 |
| Rust 质量 | `cargo clippy --manifest-path $T/Cargo.toml -- -D warnings` | 通过 |
| 渲染层类型 | `pnpm -C $R/apps/desktop typecheck` | 通过（与迁移前一致） |
| 通道白名单一致 | `node $R/scripts/gen-ipc-channels.mjs --check` | 退出码 0，与 `protocol.ts` 逐字一致 |
| 既有单测 | `pnpm -C $R test` | 与迁移前同结果 |

### 8.1 P0

| 命令 | 期望 |
|---|---|
| `pnpm -C $R/apps/desktop build` | 产出 `apps/desktop/out/renderer/index.html`（`frontendDist` 指向它） |
| `cargo build --manifest-path $T/Cargo.toml` | 通过；`$T/target/debug/pi-desktop-shell.exe` 存在 |
| `cargo tauri dev --config $T/tauri.conf.json` | 窗口出现，**无白屏**，标题栏可见 |
| DevTools 控制台：`window.piDesktop.platform` | `"windows"`（或 macos/linux） |
| 控制台：`await window.piDesktop.invoke("pi-desktop/app/getVersion")` | `{ok:true,data:{version:"0.24.0",...}}`，**形状**与 `app-ipc.ts:73` 的 `AppVersionInfo` 一致 |
| 控制台：`await window.piDesktop.invoke("pi-desktop/agent/prompt",{})` | `{ok:false,error:{code:"NOT_IMPLEMENTED"}}`（未迁移通道不会挂起） |
| 控制台：`window.piDesktop.platform` 在 UA 被改写后仍为 `"win32"` | 说明 platform 来自注入而非嗅探（P0 待办 #3） |
| `curl -s http://tauri.localhost` 的响应头 / `tauri.conf.json` | `Content-Security-Policy` 存在且非空（P0 待办 #7） |
| 控制台：`await window.piDesktop.invoke("pi-desktop/app/getVersion")` 的 `version` | `0.24.0-fork.49`（与 `apps/desktop/package.json` 一致，P0 待办 #8） |
| 控制台：`window.piDesktop.invoke("evil/channel")` | 抛 `IPC channel not allowed: evil/channel` |
| 鼠标拖标题栏 | 窗口跟随移动；松手不触发误点击 |
| 双击标题栏 | 最大化 / 还原切换，`windowControl("getState").maximized` 同步 |
| 点最小化/关闭 | 行为与 Electron 版一致（关闭走 `close-behavior`，P0 阶段默认 `quit`） |
| 视觉回归 | 截图与 Electron 版同尺寸对比，差异像素 < 0.5%（`node $R/scripts/visual-diff.mjs`，若不存在则人工比对） |

### 8.2 P1

| 命令 | 期望 |
|---|---|
| `PI_DESKTOP_DATA_DIR=$TMPDIR/pi-p1 cargo tauri dev` | 首次启动创建 `$TMPDIR/pi-p1`，不触碰 `~/.pi-desktop` |
| `ls ~/.pi-desktop/storage-location.json` | 文件格式与 Electron 版**逐字节兼容**（用 Electron 版写一次、Tauri 版读一次再写，`diff` 为 0） |
| 设置页改主题 → 重启 | 主题保持；`pi.sqlite` 里 `settings` 行被更新（`sqlite3 ~/.pi-desktop/pi.sqlite "select json_extract(value,'$.theme') from kv where key='settings'"` —— 表名以实际为准，**待验证**） |
| 触发"清缓存" | `browser` 目录下 `Cache/`、`Partitions/` 被清（`storage/files.ts:203` 的逻辑等价） |
| 触发"迁移存储位置" | 应用重启一次，新目录生效，旧目录保留备份 |
| 系统字体列表 | `systemFonts` 返回的字体数量 ≥ Electron 版 ±2 |

### 8.3 P2

| 命令 | 期望 |
|---|---|
| `PI_DESKTOP_DATA_DIR=$TMPDIR/pi-p2 cargo tauri dev` | host-core 子进程被拉起（`ps`/任务管理器可见 `pi-desktop-host-core`） |
| 控制台：`await window.piDesktop.invoke("pi-desktop/session/list")` | 与 Electron 版**JSON 深度相等**（见下） |
| 关闭窗口 | host-core 进程在 3s 内退出（`HOST_DISPOSE_GRACE_MS`），无残留 |
| 杀 host-core（`taskkill /f`） | 渲染层显示"host 不可用"错误，不崩溃；重新握手后恢复 |
| 版本不匹配（用旧 host-core 二进制） | 报 `PROTOCOL_MISMATCH` 且文案可读（对应 `mod.rs:2051`） |

**JSON 相等性校验脚本**（P2 的核心验收手段，新建 `scripts/compare-channels.mjs`）：

```
node scripts/compare-channels.mjs   --electron http://127.0.0.1:9222 \   # Electron 侧用 --remote-debugging-port 暴露
  --tauri    http://127.0.0.1:9223 \   # Tauri 侧 WebView2 同样开 CDP 端口
  --channels session/list,session/get,project/list,settings/get,skills/list
```

逐字段 diff，"只多不少"或"值相等"；有差异的字段必须登记到 `docs/tauri-channel-deltas.md` 并给出结论（是 Rust 侧漏了后处理，还是 TS 侧本来就在补丁）。

### 8.4 P3

| 命令/操作 | 期望 |
|---|---|
| 打开工作面板 → 浏览器 → 输入 `https://example.com` | 页面渲染；地址栏状态与 `browserGetState` 一致 |
| 拖动工作面板分隔条 | 子 WebView 与面板边缘对齐，无 1px 缝、无越界绘制（`clampGuestBounds`，`browser-host.ts:31`） |
| 缩放 125% / 80% | 内容随缩放，`browserSetBounds` 的 CSS→DIP 换算正确（`plugin-view-bounds.ts:11`） |
| 在页面里点链接（target=_blank） | 不开新窗口（对应 `index.ts:1127` 的全局 deny），按策略走 `openExternal` |
| 下载一个文件 | 落到设置里的下载目录；面板出现下载条目 |
| 打开一个声明 `manifest.renderer` 的插件 | 插件面板加载（`plugin-renderer:` 模块可 import，CORS 头正确） |
| 插件面板里的 `fetch` 到未授权域名 | 被拦（egress 策略生效） |
| 关掉再打开面板 | 页面状态按现有语义（`pluginViewHost` 缓存策略） |

### 8.5 P4

| 操作 | 期望 |
|---|---|
| 最小化窗口后点托盘图标 | 窗口恢复并聚焦（`app-lifecycle.ts:281-286`） |
| 托盘菜单 | 显示"打开"+ 会话分组 + "查看更多" + "退出"，点击会话能跳转 |
| 会话完成时窗口不可见 | 出系统通知；点通知回到该会话 |
| 会话完成但窗口聚焦在同会话 | **不出**通知（`shouldShowNativeNotification`） |
| 插件启动器快捷键 | 唤起/隐藏启动器；与设置里的自定义键位一致 |
| 关窗（closeBehavior=tray） | 窗口隐藏、进程存活、托盘可恢复 |
| 关窗（closeBehavior=ask） | 弹确认框，三选项，"记住"生效 |
| 更新检查（指向本地假 endpoint） | `updatesGetState` 返回 `{status:"available",version:...}`；`updatesDownload` 有进度事件 |
| 防息屏开关 | 开启后 `powercfg /requests`（Win）出现 `DISPLAY` 请求；关闭后消失 |

### 8.6 P5

| 操作 | 期望 |
|---|---|
| Live Voice 通话 30s | 建立、断开正常；延迟 p50 < 60ms、p95 < 120ms（内置探针统计，新建 `scripts/live-voice-latency.mjs`） |
| 通话中隐藏窗口 | 通话结束，原因 `window-hidden`（`index.ts:1134-1140` 的等价逻辑） |
| 语音转写一段 5s wav | 文本与 Electron 版一致（同一 fixture，`packages/voice-runtime` 测试样例） |
| computer-use 截屏 + 点击 | 坐标正确（含 DPI 缩放 125%/150%） |
| 覆盖层窗口 | 置顶、透明、点击穿透到下层（仅在授权会话） |
| 插件宿主进程被杀 | 插件标记为 crashed，可重启，不影响主进程 |

### 8.7 P6

| 命令 | 期望 |
|---|---|
| `cargo tauri build --config $T/tauri.conf.json` | 产出 `PI-Desktop-Setup-0.24.0.exe`（NSIS）+ zip |
| 安装包在干净 Win11 虚拟机安装 | 装到 `%LOCALAPPDATA%` 或 `Program Files`（按 installMode），开始菜单/桌面快捷方式存在 |
| 首启（无 WebView2 Runtime 的机器） | 安装器自动装 WebView2（`webviewInstallMode`），或给出明确提示 |
| 从 Tauri 0.23 升级到 0.24 | `tauri-plugin-updater` 下载并替换，版本号更新，`~/.pi-desktop` 数据不变 |
| 从 **Electron 0.24** 迁移到 Tauri 0.24 | 数据目录可读、SQLite 未被破坏；远程主机需重新配对（R16）；更新源已切换（R17） |
| `du -sh` 安装目录 | 记录基线（预计 180–240MB：Node 45–70MB + WebView2 依赖系统 + 资源） |
| 冒烟脚本 `node $R/scripts/e2e-desktop-smoke.mjs` | 通过（登录态、建会话、发一条消息、看文件、看 diff） |

---

## 9. 附录

### 9.1 附录 A：通道清单生成（P0 的第一次提交）

`scripts/gen-ipc-channels.mjs`（新建，约 80 行）：

1. 读 `packages/shared/src/protocol.ts`，用正则抓 `IPC.invoke`（:71 起）与 `IPC.event`（:513 起）里的 `key: "value"` 对；
2. 输出 `packages/shared/generated/ipc-channels.json`（对象树，供桥注入）与 `$T/src/channels/generated.rs`（`pub const ALLOWED: &[&str] = &[...]`）；
3. `--check` 模式只比对不写，供 CI 用；
4. 同时输出 `docs/tauri-channel-inventory.csv`：`channel,module,host_calls,sidecar_calls,route`（route ∈ S/H/N），route 由 §2.5 的 R1–R6 规则自动判定 + 人工复核。

### 9.2 附录 B：集中待验证清单

| # | 问题 | 验证方式 | 截止 |
|---|---|---|---|
| V1 | WebView2 拖入文件的 `File` 有无路径线索 | 30 行 HTML 探针 | P0 第 3 天 |
| V2 | `WebviewBuilder` 是否支持 per-webview `data_directory`（wry/WebView2） | 读 wry 源码 + 实测 | P0 第 5 天 |
| V3 | Tauri 2 macOS 交通灯位置 API 的确切形态（x/y 是否都可设） | 编译探针 | P0 |
| V4 | `decorations:false` 下 Aero Snap / 圆角 / thickFrame 行为 | 手工测试 | P0 |
| V5 | WebView2 IME 组字时序（拼音/日文） | 手工测试 | P0 |
| V6 | `DownloadStarting` 是否可从 wry 获取 | 读 wry `webview2` 模块 | P3 前 |
| V7 | CDP `CallDevToolsProtocolMethod` 是否可通过 `with_webview` 调到 | 写最小 COM 调用 | P3 前 |
| V8 | 自定义 scheme 在 Windows 的实际 origin、是否支持 `use_https_scheme` | 打印 `location.origin` | P0 |
| V9 | Tauri 事件名是否允许 `/` 与 `:` | 实测 emit/listen | P0 |
| V10 | `plugin-host-process.mjs` 改 `child_process.fork` 后 `process.parentPort` 的替代方案 | 读 Electron 文档 + 改 30 行试跑 | P5 前 |
| V11 | host-core 是否已校验 `settings.set` 的 schema（决定 Rust 侧校验强度） | 读 `mod.rs:2587` 附近 + 发非法值试 | P1 |
| V12 | 生产构建是否需要 `'unsafe-eval'` | 关掉 CSP 项跑全量 UI 测试 | P1 |

### 9.3 附录 C：关键文件索引（迁移期间高频查阅）

| 主题 | 文件:行 |
|---|---|
| 通道白名单与常量 | `packages/shared/src/protocol.ts:71`（invoke）、`:513`（event）、`:591`（whitelist） |
| IPC 注册与路由缝 | `apps/desktop/electron/main/ipc/register.ts:117,225-268` |
| BackendRouter（照抄的接口形状） | `apps/desktop/electron/main/remote/backend-router.ts:36-38,155` |
| 通道 → RACP 方法的既有映射范例 | `apps/desktop/electron/main/remote/remote-backend.ts:169-266` |
| 主窗口创建参数 | `apps/desktop/electron/main/bootstrap/window.ts:152,226-300` |
| 启动顺序 | `apps/desktop/electron/main/bootstrap/startup.ts:200-260` |
| 渲染层桥契约 | `apps/desktop/electron/preload/index.ts:21-67`；`apps/desktop/src/lib/api.ts:346-380` |
| host-core 客户端语义 | `packages/host-runtime/src/host-process.ts:68,270,293,361,365` |
| host-core 方法表 | `crates/host-core/src/rpc/mod.rs:2000-2110`（握手/健康/前缀分派）、`:2036`（match 起点） |
| 无 Electron 的参考宿主 | `apps/pi-host/src/app.ts:47-70,264`；`apps/pi-host/scripts/bundle.mjs:1-16` |
| 已有 Tauri 脚手架 | `apps/desktop/src-tauri/{Cargo.toml,tauri.conf.json,capabilities/default.json}` |
| 拖拽带语义载体 | `apps/desktop/src/lib/maximized-window-chrome.ts:37`；`src/styles/chrome.css:29` |
| CSP 原文 | `apps/desktop/index.html:4-8` |
| 四个自定义协议 | `plugin-schemes.ts:18`、`plugin-asset-protocol.ts:50,63`、`plugin-renderer-protocol.ts:79,92`、`gen-ui-protocol.ts:37,164`、`startup-animation-protocol.ts:37,63` |
| 分区使用点 | `browser-view.ts:40,1037`、`plugin-panel-host.ts:177,476`、`plugin-view-host.ts:547` |
| Live Voice 端口 | `electron/main/live-voice/audio-port.ts:37`；`preload/index.ts:33-42` |
| 打包资源清单 | `apps/desktop/package.json` 的 `build.extraResources` / `asarUnpack` |
