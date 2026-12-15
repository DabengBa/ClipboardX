# 14-Crate 三层同异分离与单点排障契约 (`docs/subsystems/platform-isolation.md`)

> 本文档是 ClipboardX 14-Crate 三层同异分离架构的运行时契约与单点排障地图。
> 变更本页描述的 Trait 边界、DAG 规则或门面接口时，须在同一提交同步更新本文档与 `crates/cbx-model/tests/architecture_axioms.rs`。

---

## 1. 三层同异分离与唯一事实来源

1. **领域模型层（`crates/cbx-model`）**
   - `#![forbid(unsafe_code)]`，零内部依赖。
   - 唯一定义 `ClipRowMeta` / `ColdClipDetail`、`ClipboardSensitivity` / `ClipboardWriteBatch`、`VaultRowMeta` / `VaultSecretDetail`、`FilterTab`、`SmartSubtype`、`SettingsTab`、`ShortcutAction`、`SoundCue`、`ThemeTokens`、`ThemeSignature`、`AppConfig`、`PlatformCapabilities`、`CapabilityState`、`HoverPopupSurfaceStrategy`、`SecretStorePolicy`、`SelfUpdateStrategy`、`CocoaMultiDisplaySpace`、进程级 `global_window_roles()`、`wayland_window_app_id()`、`TrayMenuAction` 与领域错误。
   - `tests/architecture_axioms.rs` 作为全仓编译与测试期架构护栏。
2. **跨端共性契约与共享算法层（`crates/platform/cbx-platform-shared`）**
   - `#![forbid(unsafe_code)]`，仅依赖 `cbx-model`，统一承载 8 大正交能力契约与 100% 跨端无 OS API 共享算法：
     - `window_frame`（无边框、圆角、跨端 `14pt` 透明自绘阴影 `CUSTOM_SHADOW_MARGIN_LOGICAL`、录屏保护、常驻显隐 `set_main_window_visible`、被动键焦点展示 `show_main_window_passive_key`、阶段感知动态最小追踪尺寸 `set_main_window_min_visual_size`、原子窗口过渡）
     - `window_focus`（前景应用记录/还原、本进程焦点排空 `relinquish_own_window_focus`、辅助弹窗协调、失焦探测与光标悬停检测）
     - `display`（多屏工作区、光标屏定位、目标屏硬件级 DPI 缩放 `monitor_scale_factor_at`、X11 工作区与 `WM_CLASS` 字节解析）
     - `clipboard`（零黑盒原生剪贴板事件处理器 `NativeChangeProcessor`、多格式编解码、可配置有界文件管理器复制入库、纯 HTML 可见文本回填、UNC 网络路径零阻塞防护、读写同源三端隐私标记契约与 `ClipboardSensitivity::Confidential` 原子发射表、序列号防自回环与 RAII 还原守卫、`AutofillTargetDriver::write_confidential_text`）
     - `input`（零 `enigo` 粘贴与按键注入、物理键态查询、两态无抢焦覆盖层被动按键路由、全局热键槽位规划与交互感知触发状态机）
     - `drag`（跨应用原生拖出编解码、临时文件托管与 RAII 拖拽状态守卫）
     - `desktop`（系统托盘契约、开机自启路径转义与防 AppTranslocation/AppImage 陷阱、单实例锁与唤醒 IPC）。托盘资源由 `BRAND_TRAY_ICON_PNG`（彩色）与 `BRAND_TRAY_TEMPLATE_PNG`（透明度蒙版）统一提供。macOS 菜单栏使用系统着色的模板，Windows、Linux 托盘和 macOS 小胶囊沿用彩色图标。
     - `system` & `audio_cue`（能力探测契约、工作集修剪、系统原生 OCR 契约、默认外置文本编辑器契约 `default_text_editor_command`、回滚安全原子目录交换、外部 URL 与文件定位安全校验、零依赖内存 RIFF/WAVE 微音效合成与 75ms 突发节流 `play_sound_cue`）
3. **三端物理隔离单包层（`crates/platform/cbx-platform-{win,macos,linux}`）**
   - **全仓唯一允许 `unsafe_code` 的隔离区**，每块 `unsafe` 必附 `// SAFETY:`。
   - **三端互不依赖**，且同端内部严格划分为两层：
     - **同端基建层 (`src/ffi/`)**：Win32 HWND/子类化/分层幕布/键盘钩子/OLE COM vtable、macOS Objective-C Runtime/AppKit/AX/CoreGraphics/Security、Linux `dlopen(libX11/libXrandr/libXfixes/libXtst)` 动态符号表与纯 Rust `zbus`（零外部 `dbus-send` 子进程）在同端只写一份，彻底消除跨文件重复 FFI；
     - **故障域单文件层**：
       - Windows (`cbx-platform-win/src/{clipboard,desktop,display,drag,focus,input,system,window}.rs`)
       - macOS (`cbx-platform-macos/src/{clipboard,desktop,display,drag,focus,input,system,window}.rs`)
       - Linux (`cbx-platform-linux/src/common/{desktop,display,system}.rs` + `x11/{clipboard,drag,focus,input,window}.rs` + `wayland/{clipboard,input_drag,window}.rs`)
   - **兄弟能力文件零横向引用公理**：各故障域单文件只能依赖本包 `crate::ffi`、`cbx_platform_shared` 与 `cbx_model`，**严禁兄弟能力文件之间互相 `use`**（Linux 下同时禁止 `common`、`x11`、`wayland` 跨组互引），`src/ffi/` 亦严禁反向引用能力文件。
4. **纯安全平台装配门面（`crates/platform/cbx-platform`）**
   - `#![forbid(unsafe_code)]`，全仓唯一通过 `[target.'cfg(target_os = "...")'.dependencies]` 条件链接并装配当前宿主机后端实现、编排跨能力粘贴/自动填充流程并输出 `PlatformBundle` 的模块。
5. **纯安全持久化、业务与桌面端层**
   - 存储与外围：`cbx-storage`（合并 SQLite + CAS Blob 持久化、统一 `PRAGMA journal_size_limit = 16 MiB` WAL 封顶、密码保险箱私有单点门禁 `VaultSessionGate`（严分主动操作续期与被动刷新不续期 + 后台定时主动擦除过期 DEK）与 Ditto 流式迁移）、`cbx-ocr`、`cbx-updater`（含 `prune_stale_updates_dir` 更新暂存自清理）、`cbx-sync`（按需零常驻端口局域网扫码秒传 + 客户端 E2EE WebDAV 增量 `sync_oplog` 合并同步）；
   - 引擎与状态机：`cbx-engine`（SoA `HotIndex` + 完整正则/拼音/FTS 混合检索 + 单写者 `CoreEngineActor` 发布 `ArcSwap<RenderSnapshot>` + `storage_migration` 排除 `logs`/`updates` 等瞬态目录并自动清扫源目录残留）、`cbx-shell-fsm`（纯函数 `ShellFsm` + `FocusStack` + 两态焦点模式 `PanelFocusMode` + 目标屏优先混合 DPI 物理几何求解器）；
   - UI 与宿主：`cbx-ui-primitives`（瘦身 `gpui-kit 0.13.0`、精选本地 SVG、色阶缓存、统一 `UiScale`）、`cbx-app`（单 `FocusDriver`、单 `EffectExecutor`、`DiskBoundedRollingLog` 全目录硬字节日志预算引擎、常驻隐藏主窗口复用与前置焦点归还、设置页全量三态 `CapabilityState` 门控与完整磁盘回收闭环、输入法 `is_composing()` 防误触、单 `storage_worker` 写者、分层 `GpuImageRegistry`、零 `rusqlite`、零 `target_os`）。

---

## 2. 单点排障定位表

| 故障现象 | 唯一落刀文件 |
| :--- | :--- |
| Windows 圆角/白边/拖拽限宽/录屏保护/常驻显隐 | `crates/platform/cbx-platform-win/src/window.rs` |
| Windows 系统路径定位（`explorer.exe /select,"<path>"` 剥离 `\\?\` / `\\?\UNC\`、解码 `file://` URI 与相对路径绝对化）、确认弹窗、默认编辑器、WinMM `waveOut` 15s 租约音效与 WinRT OCR | `crates/platform/cbx-platform-win/src/system.rs` + `src/ffi/audio.rs` |
| Windows `Win+V` 无锁环形缓冲钩子（15s 静默卸钩自愈看门狗）或 `SendInput` 粘贴 | `crates/platform/cbx-platform-win/src/input.rs` + `src/ffi/kbd_hook.rs` |
| Windows 剪贴板非空 `HWND_MESSAGE` 监听、90ms 突发合并、锁外 `CF_HDROP` 本地卷探盘、挂起延迟渲染 owner 防死锁、双格式图片写入与单锁原子 4 项隐私标记发射 | `crates/platform/cbx-platform-win/src/clipboard.rs` |
| Windows 屏幕放大镜 `9×9` 像素网格 GDI 采样（含负坐标副屏与 RAII 句柄保护） | `crates/platform/cbx-platform-win/src/display.rs` |
| Windows 拖出文本/图片/文件及 `28×28` 浮动圆角徽章到外部应用 | `crates/platform/cbx-platform-win/src/drag.rs` |
| Windows 托盘/自启/`TaskbarCreated` 自愈/`Explorer\Advanced\DisabledHotkeys` `Win+V` 原生接管 | `crates/platform/cbx-platform-win/src/desktop.rs` |
| macOS 无边框全透明画布（`[NSColor clearColor]` + `setHasShadow: false`）、`14pt` 阴影边距、动态 `contentMinSize` / Space 切换 / Accessory 策略、盲拖仅走原生门禁（`performWindowDragWithEvent:` 校验 `LeftMouseDown` 与 `windowNumber` + `NSEventTrackingRunLoopMode` 回退） | `crates/platform/cbx-platform-macos/src/window.rs` |
| macOS 屏幕放大镜像素网格 CoreGraphics 采样、异构双屏 `backingScaleFactor` 与多屏工作区 | `crates/platform/cbx-platform-macos/src/display.rs` |
| macOS `NSPasteboard` 剪贴板读写（原子多格式合并写入、只读 `read_clipboard_for_capture` 与隐私标记发射、UTF-16 有界回退解码、`NSArray`/`NSData`/`NSString` 全量类型防护与 `Oversized` 别名短路） | `crates/platform/cbx-platform-macos/src/clipboard.rs` + `src/ffi/{appkit,objc,pasteboard}.rs` |
| macOS 原生拖出（优先非辅助可见主面板/贴纸，拒选 `NSStatusBarWindow` 与辅助弹窗，校验 `windowNumber > 0`） | `crates/platform/cbx-platform-macos/src/drag.rs` |
| macOS `NonactivatingPanel` 被动 keyWindow 追踪、`yieldActivationToApplication:` 焦点排空栅栏与悬停预览/托盘/右键/取色浮窗透明自绘阴影（禁用 `Titled` 原生黑线） | `crates/platform/cbx-platform-macos/src/focus.rs` |
| macOS 托盘（左键切换面板 + 零 GPU 原生 `NSMenu` 右键菜单）、零 GPU 常驻主线程 `NSApplication` Accessory 事件泵、纯原生零 Metal `NSPanel + NSVisualEffectView + CAGradientLayer` 侧边小胶囊、双进程热分离（60s 热驻留后无闪烁原地交接退出 `ClipboardX-ui`），以及默认零 Metal 纯 2D `IOSurface + CALayer` 软件光栅呈现（`gpui-pre-apple`/`gpui-pre-macos` 共享 `gpui-pre-swrast` 内核，空闲 100ms/2s 与遮挡期自动 `IOSurfaceSetPurgeable` 回收，支持 `GPUI_MACOS_RENDERER=metal` 回退） | `crates/platform/cbx-platform-macos/src/desktop.rs` + `src/ffi/{daemon_host,capsule}.rs` + `GXSZone/gpui-pre-patches` |
| macOS Vision OCR / Keychain 签名探针 / `.app` 原子交换 / 双分配器内存回收（`mi_collect(true)` 触发 `MADV_FREE_REUSABLE` + `malloc_zone_pressure_relief(NULL, 0)`，使用 Darwin `RTLD_DEFAULT = -2` 并在 `cbx-app/build.rs` 保留动态导出） | `crates/platform/cbx-platform-macos/src/system.rs` + `src/ffi/memory.rs` |
| Linux 托盘（纯 Rust KSNI D-Bus）/ 自启 / 单实例唤醒 | `crates/platform/cbx-platform-linux/src/common/desktop.rs` |
| Linux X11 `XGetImage` 屏幕放大镜像素采样与纯 Wayland 诚实能力门控 | `crates/platform/cbx-platform-linux/src/common/display.rs` |
| Linux X11 剪贴板读写与 `INCR` 增量分片（写侧引用计数退订外部 `PropertyChangeMask`、同槽位非 `INCR` 复用取消与零窗口拦截；读侧 600ms 块间刷新 + 5s 总上限、`bytes_after` 显式删属性、按目标隔离属性、非文本超限 Fail-Closed 与读后 owner 防撕裂） | `crates/platform/cbx-platform-linux/src/x11/clipboard.rs` + `src/ffi/x11_clipboard.rs` |
| Linux X11 粘贴注入或 XDND 拖拽（原生 X11 与强制 XWayland 启动） | `crates/platform/cbx-platform-linux/src/x11/{input,drag}.rs` |
| Linux Wayland 原生零子进程 Data-Control 协议（纯 Rust 直连 `$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY`，优先 `ext_data_control_manager_v1` 回退 `zwlr_data_control_manager_v1`、单连接多 MIME 原子读写与 `x-kde-passwordManagerHint` 隐私发射、0Hz `poll(2)` 事件流监视 + 极端受限回退） | `crates/platform/cbx-platform-linux/src/wayland/clipboard.rs` + `src/ffi/{wayland_wire,wayland_data_control}.rs` |
| Linux Wayland XDG Portal `GlobalShortcuts`（沙箱感知免误注册）、`RemoteDesktop` 会话、`EIS` 直贴（含 `SCM_RIGHTS` XKB v1 keymap 动态 `'v'` 映射支持 Dvorak/Colemak/AZERTY）与原生 Wayland 拖拽诚实能力降级 | `crates/platform/cbx-platform-linux/src/wayland/input_drag.rs` + `src/ffi/{eis,eis_wire,eis_keymap,portal,portal_remote_desktop}.rs` |
| 剪贴板持久化、两阶段待清理缓冲池、密码保险箱与 Ditto 迁移 | `crates/cbx-storage/src/` |
| 局域网扫码秒传（按需随机端口 + 一次性 Token）与客户端 E2EE WebDAV 增量同步 | `crates/cbx-sync/src/` |
| 全局界面等比缩放与无描边色阶 | `crates/cbx-ui-primitives` + `crates/cbx-model/src/settings.rs` |

---

## 3. 三端各模块实机验收证据分级表

| 验证等级 | 证据形态与环境边界 | 覆盖子系统与自动化测试锚点 |
| :--- | :--- | :--- |
| **L1 · 真机隔离系统内核测试** | 在真实 OS 内核上创建进程私有的系统资源（不污染宿主机剪贴板或用户注册表）执行端到端读写 | • Windows 隔离窗口站 (`CreateWindowStationW` + `CreateDesktopW`) 多格式与图片双通单锁剪贴板读写：`crates/platform/cbx-platform-win/tests/isolated_winsta_clipboard.rs`<br>• Windows 隔离临时注册表子键 `DisabledHotkeys` 非破坏性往返：`cbx-platform-win/src/desktop.rs`<br>• Windows 离屏/桌面 GDI `BitBlt` 连续采样零句柄泄漏：`cbx-platform-win/src/display.rs` |
| **L2 · 真实合成器 / 会话沙箱 CI** | 在 Linux X11 (`Xvfb` + 窗口管理器 + D-Bus 会话总线) 与 Wayland (`weston`/`sway` 沙箱)、macOS 15 Runner、Windows Runner 上执行真实进程启动与托盘生命周期 | • 三端启动与托盘完整生命周期冒烟（含 Linux `GPUI_IDLE_GPU_RELEASE_MS=50` 零窗口 `WgpuContext` 释放与二次开窗重建实弹验证，依赖外部 `[patch.crates-io]` `GXSZone/gpui-pre-patches` 直至上游 `gpui#375/#388` 合入）：`clipboardx --smoke-test`<br>• 零隐私脱敏环境与能力三态探针：`clipboardx --diagnose`<br>• Linux 纯 Rust `ksni` D-Bus 托盘与 `zbus` Portal 协议编解码单测 |
| **L3 · GPUI 无头视图与规模基准门禁** | 在 GPUI 测试调度器中实例化完整 `AppWorkspaceView` / `HistoryPanel` / `SettingsView`，以及在真实 SQLite + `HotIndex` 上压测 50,000 条多格式数据集 | • 桌面应用全功能交互回归：`crates/cbx-app/src/headless_ui_tests.rs`<br>• 50,000 条多格式水合、五维 + `tag:` 检索延迟预算与一致性基准：`crates/cbx-engine/tests/scale_50k_benchmark.rs` |
| **L4 · 纯函数状态机属性测试与反例守护** | `proptest` 随机操作序列模型检验 + `counterexample_*` 历史竞品故障显式反例回归测试 | • `cbx-shell-fsm`（面板显隐、焦点栈、顺序粘贴队列、鼠标长按呼出、斜向悬停走廊）<br>• `cbx-platform-shared`（热键四槽规划、`QuirkEngine` 应用规则、剪贴板防回环、像素网格步幅解码） |

---

## 4. 自动化架构公理门禁

由 `cargo test -p cbx-model --test architecture_axioms`（模块化拆分于 `crates/cbx-model/tests/axioms/{dag,platform,privacy,hygiene}.rs`）结合词法状态机剥离注释与字符串字面量，自动校验全部 21 项架构不变量（涵盖 14-Crate DAG、故障域零横向引用、`unsafe` 隔离含 `daemon_main.rs`、业务层零 `target_os`/`cfg(unix|windows)` 与零 `.is_wayland()`/`.is_x11()`/`OsKind::` 隐式分支、生产代码零 `cas_thumb_bytes()` 伪屏障、三端 PE/GLIBC 打包校验门禁及 1,500 行高内聚上限）。
