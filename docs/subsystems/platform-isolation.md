# 平台隔离与单点排障契约 (`docs/subsystems/platform-isolation.md`)

> 适用范围：`crates/platform/**`、跨端剪贴板/隐私/热键/窗口/托盘/拖拽及平台排障。
> 变更本页描述的 Trait 边界、DAG 规则或门面接口时，须在同一提交同步更新本文档与 `crates/cbx-domain/tests/architecture_axioms.rs`。

---

## 1. 平台层边界与模型契约

1. **领域模型层（`crates/cbx-domain`）**
   - 门面 `lib.rs` 及 `cbx-shell-fsm`、`cbx-platform-shared` 均禁止 `pub use <module>::*;` 通配重导出（由 `crates/cbx-domain/tests/axioms/refactor_guardrails.rs` A2 公理强制）。
   - 领域错误（`crates/cbx-domain/src/error.rs`）带诊断信息的变体统一携带 `ErrorDetail { ErrorCode, message }`，禁止新增裸 `String` 载荷变体（A1 公理强制）。
   - `cbx-domain` 仅保留便携领域类型（含 `WindowRole` 与 `WAYLAND_DESKTOP_APP_ID`）；OS 原生窗口句柄 `NativeWindowHandle`、按键注入来源分类 `KeyInjectionKind` 与 Wayland `app_id` 解析策略 `wayland_window_app_id()` 归属 `cbx-platform-shared::window_identity`。
   - `CapabilitySet` 记录凭据注入能力的运行时状态与来源。独立的 `ShellPolicy` 只允许具有当前支持证据与目标令牌的凭据填充，并按用户设置安排剪贴板恢复。其他状态停止填充。手动复制由单独的保险箱操作发起。
2. **跨端共享层（`crates/platform/cbx-platform-shared`）**
   - 原生剪贴板读取按同一份隐私规则快照判定。应用黑名单、忽略标题、保密标记、隐私浏览或文件管理器规则变化，以及暂停后恢复，均使尚未交付的旧读取失效。重复保存相同规则不取消读取。允许记录隐私浏览内容时，仍不记录隐私窗口标题。
   - 承载 8 大正交能力 Trait 与跨端共享算法：`window_frame`、`window_identity`、`window_focus`、`display`、`clipboard`、`input`、`drag`、`desktop`、`system` & `audio_cue`。
   - 窗口过渡经 `PlatformBundle::enter_atomic_window_transition` 获取守卫。`WindowFrameBackend` 开启成功返回独立编号，不支持或失败时返回 `None`。绘制完成或取消只归还一次原编号。Windows 遮罩绑定原窗口，解绑、销毁或替换后，过期回调不能操作新窗口。Win+V 接管仍由 `WinVTakeover` 扩展提供。
   - 托盘资源由 `BRAND_TRAY_ICON_PNG`（彩色）与 `BRAND_TRAY_TEMPLATE_PNG`（模板）统一提供：macOS 菜单栏用模板图标，Windows/Linux 托盘与 macOS 小胶囊用彩色图标。
3. **三端物理隔离单包层（`crates/platform/cbx-platform-{win,macos,linux}`）**
   - 全仓唯一允许 `unsafe_code` 的区域，每块 `unsafe` 必附 `// SAFETY:`；三端互不依赖。
   - 同端共享 FFI 仅放在唯一的 `src/ffi/`；各故障域模块（单文件或同名目录）仅允许依赖 `crate::ffi`、`cbx_platform_shared` 与 `cbx_domain`，**严禁兄弟故障域横向互引**（Linux 同时禁止 `common`/`x11`/`wayland` 跨组互引），`src/ffi/` 严禁反向引用能力文件。
4. **纯安全门面层（`crates/platform/cbx-platform`）**
   - 全仓唯一通过 `[target.'cfg(target_os = "...")'.dependencies]` 条件链接对应 OS 包并编排跨能力协同（`PlatformBundle`）的模块。
   - 通过 `InputBackend::probe_sensitive_input` 按需重查凭据注入能力。初次填充和每次派发前以实时证据判断，并在修饰键等待结束后核对目标窗口与安全输入。Windows 核对输入桌面与目标进程完整性级别，macOS 无提示查询辅助功能，X11 实测 XTEST，Wayland 因无可核验的目标而拒绝自动填充。
   - 普通粘贴派发前检查当前系统剪贴板的保密标记。普通 Wayland 粘贴仍可使用 RemoteDesktop/EIS，并在门户准备完成后、发送按键前执行此检查。
   - `DesktopBackend::watch_capability_changes` 通过可释放的订阅报告唤醒、桌面会话等变化。回调只提示重新探测。显示和应用激活继续使用已有界面观察者。保险箱授权始终在操作边界重查，桌面事件不携带授权结果。
5. **原生窗口与图形会话**
   - 生产窗口通过 [外壳统一开窗入口](../../crates/cbx-ui-shell/src/window_session.rs) 创建。外壳统一协调开窗请求、原生窗口存活状态和需要按需启停的图形会话。GPUI 管理渲染器与设备，平台后端负责核验原生窗口存活。
   - 显式面板唤起按既有平台能力选择输入路径。平台无可靠非激活键路由时，外壳请求激活；支持低级键捕获或非激活键窗时沿用被动输入。悬停展开保持非激活，键盘焦点以平台或窗口回执为准。
   - Windows 按需连接图形会话。最后一个逻辑窗口关闭后，只有本轮无开窗请求在途且已登记的原生窗口均确认销毁，才允许断开会话。句柄存活、回执未知或创建失败时保留会话。可见胶囊和独立窗口存活期间保持图形会话运行。
   - 停靠胶囊与历史面板共享同一个原生窗。胶囊启动不创建历史、保险箱或设置视图，也不初始化主窗图片缓存。展开先挂载历史，收拢在动画交接后卸载历史和设置，并释放这个挂载代的图片和异步工作；延迟回调不能作用于下一代。独立预览和贴纸窗口管理各自的绘制资源。
   - macOS 保持 Accessory 激活策略，Linux 遵循当前显示服务器连接生命周期。两端仍通过统一入口创建窗口。

---

## 2. 单点排障定位表

| 故障现象 | 唯一落刀文件 |
| :--- | :--- |
| Windows 圆角/白边/拖拽限宽/录屏保护/常驻显隐 | `crates/platform/cbx-platform-win/src/window.rs` |
| Windows 路径定位（`explorer.exe /select`）、确认弹窗、默认编辑器、WinMM 音效与 WinRT OCR | `crates/platform/cbx-platform-win/src/system.rs` + `crates/platform/cbx-platform-win/src/ffi/audio.rs` |
| Windows `Win+V` 钩子自愈看门狗、`SendInput` 粘贴与全局热键 | `crates/platform/cbx-platform-win/src/input.rs` + `crates/platform/cbx-platform-win/src/ffi/kbd_hook.rs`（`src/input_hook_engine.rs`、`src/input_win_hotkey.rs`、`src/ffi/kbd_hook_keymap.rs`） |
| Windows 非空 `HWND_MESSAGE` 剪贴板监听、90ms 合并、`CF_HDROP` 本地卷探盘、双格式图片与单锁 4 项隐私标记 | `crates/platform/cbx-platform-win/src/clipboard.rs` |
| Windows 屏幕放大镜 `9×9` GDI 采样（含负坐标副屏） | `crates/platform/cbx-platform-win/src/display.rs` |
| Windows OLE 原生拖出与浮动徽章 | `crates/platform/cbx-platform-win/src/drag.rs`（`src/ffi/ole_data_object.rs`、`src/ffi/ole.rs`） |
| Windows 托盘/自启/`TaskbarCreated` 自愈/`DisabledHotkeys` 接管 | `crates/platform/cbx-platform-win/src/desktop.rs` |
| Windows 唤醒和当前桌面会话能力刷新 | `crates/platform/cbx-platform-win/src/desktop.rs` + `crates/platform/cbx-platform-win/src/ffi/desktop_capabilities.rs` |
| Windows 焦点捕获/还原/辅助弹窗协调 | `crates/platform/cbx-platform-win/src/focus.rs` |
| macOS 无边框全透明画布、`14pt` 阴影边距、动态 `contentMinSize`、Space 切换、Accessory 策略与盲拖门禁 | `crates/platform/cbx-platform-macos/src/window.rs` |
| macOS 放大镜 CoreGraphics 采样、异构双屏 `backingScaleFactor` 与多屏工作区 | `crates/platform/cbx-platform-macos/src/display.rs` |
| macOS `NSPasteboard` 读写、主线程交接、`ObjcBool` ABI、隐私标记与 UTF-16/TIFF→PNG 解码 | `crates/platform/cbx-platform-macos/src/clipboard.rs` + `crates/platform/cbx-platform-macos/src/ffi/{appkit,objc,objc_abi,pasteboard}.rs` |
| macOS 原生拖出窗口选择与校验 | `crates/platform/cbx-platform-macos/src/drag.rs` |
| macOS `NonactivatingPanel` 被动 keyWindow、焦点排空栅栏与辅助浮窗透明阴影 | `crates/platform/cbx-platform-macos/src/focus.rs` |
| macOS 合成输入、辅助功能提示与 `CGEvent` 过滤 | `crates/platform/cbx-platform-macos/src/input.rs` |
| macOS 托盘与状态栏菜单 | `crates/platform/cbx-platform-macos/src/desktop.rs` |
| macOS 唤醒和桌面会话能力刷新 | `crates/platform/cbx-platform-macos/src/desktop.rs` + `crates/platform/cbx-platform-macos/src/ffi/desktop_capabilities.rs` |
| macOS Vision OCR、Keychain 签名探针、`.app` 原子交换、`malloc_zone_pressure_relief` 内存回收与辅助功能设置深链 | `crates/platform/cbx-platform-macos/src/system.rs` + `crates/platform/cbx-platform-macos/src/ffi/memory.rs` |
| Linux 托盘（纯 Rust KSNI D-Bus）、自启与单实例唤醒 | `crates/platform/cbx-platform-linux/src/common/desktop.rs` |
| Linux X11 像素采样与纯 Wayland 诚实能力门控 | `crates/platform/cbx-platform-linux/src/common/display.rs` + `crates/platform/cbx-platform-linux/src/ffi/x11_pixel_sampler.rs` |
| Linux X11 错误隔离、剪贴板读写与 `INCR` 增量传输 | `crates/platform/cbx-platform-linux/src/x11/clipboard.rs` + `crates/platform/cbx-platform-linux/src/ffi/{x11,x11_conn,x11_clipboard,x11_incr}.rs` |
| Linux X11 粘贴注入、XDND 拖拽、焦点与窗口 | `crates/platform/cbx-platform-linux/src/x11/{input,drag,focus,window}.rs` |
| Linux X11 全局快捷键、按键重复与订阅销毁 | `crates/platform/cbx-platform-linux/src/x11/input/hotkeys.rs` 独占 X11 连接，按可读事件唤醒。按下前为配对松开保留队列容量，退出时通过控制套接字停止并回收线程。 |
| Linux Wayland 原生 Data-Control、GNOME 伴生桥与 Portal Clipboard | `crates/platform/cbx-platform-linux/src/wayland/{clipboard,window}.rs` + `crates/platform/cbx-platform-linux/src/ffi/{wayland_wire,wayland_data_control,wayland_data_control_pipe_io,unix_ancillary,gnome_extension,gnome_bridge,portal_clipboard,wl_cli}.rs` |
| Linux Wayland Portal `GlobalShortcuts`、`RemoteDesktop`、`EIS` 直贴与拖拽降级 | `crates/platform/cbx-platform-linux/src/wayland/input_drag.rs` + `crates/platform/cbx-platform-linux/src/ffi/{eis,eis_wire,eis_keymap,unix_ancillary,portal,portal_remote_desktop}.rs` |
| Linux 系统整合（Portal 注册、GNOME 扩展、密钥策略、GPU 亲和） | `crates/platform/cbx-platform-linux/src/common/system.rs` |

---

## 3. 跨端剪贴板、隐私与平台不变量

- **序列号结算防漏捕**：[ClipboardSequenceTracker::record_outcome](../../crates/platform/cbx-platform-shared/src/clipboard/watcher.rs) 仅结算实际读取的 `observed_seq`；[NativeChangeProcessor::process_change_tracked](../../crates/platform/cbx-platform-shared/src/clipboard/watcher.rs) 返回入口处实际读取的 `entry_seq`，读后观察到更新的 `latest_seq` 时保持未结算，避免漏捕。
- **macOS `changeCount` 捕获重试**：[macOS 监听器](../../crates/platform/cbx-platform-macos/src/clipboard.rs) 在同一 `changeCount` 下瞬态失败最多重试 5 轮；期间若计数变更，旧计数预算不沿用到新计数。
- **隐私标记与编解码边界**：
  - [is_windows_confidential_format_value](../../crates/platform/cbx-platform-shared/src/clipboard/privacy_markers.rs) 对 `CanIncludeInClipboardHistory` 缺失或不可读 DWORD 采取 Fail-Closed（仅 `Some(1)` 放行）；
  - [has_substantive_rtf](../../crates/platform/cbx-platform-shared/src/clipboard/html_codec.rs) 遇反斜杠后非 ASCII 字符须按 UTF-8 字符边界前进，禁止字节中途切片。
- **三端原生实现不变量**：
  - **Windows**：机密写入先写隐私标记再写主载荷；watcher `stop` 幂等清零 HWND；键盘钩子看门狗仅在 `WM_INPUT` 原始键盘事件晚于最后一次钩子回调（含 250ms 容差）且冷却期已过时重装；`SendInput` 部分注入时按已注入前缀补齐恢复事件。
  - **macOS**：校验与构造全部完成后再 `prepareForNewContents`；UTI 匹配忽略 ASCII 大小写；主队列交接使用可取消 token 注册表避免超时泄漏 `Arc`；[display.rs](../../crates/platform/cbx-platform-macos/src/display.rs) 在旧截图 API 返回 `nil` 时回退有界 `screencapture`。
  - **Linux**：Portal 信号 MatchRule 限定 `sender = org.freedesktop.portal.Desktop`；X11 Claim 校验 `SetSelectionOwner` 与 owner，`SelectionNotify` 校验 `property == prop_atom` 与 requestor；跨格式读取遇 owner 或 `TIMESTAMP` 变化判定撕裂并返回 `Busy`。
- **伴生桥与自动填充校验**：GNOME 伴生桥不提供窗口 token，`foreground_window_capture` 保持 `false`。普通粘贴在支持合成输入但缺少 token 时可使用 `TokenlessDirect`。凭据自动填充需要可验证的目标与支持条件清理的剪贴板后端。修饰键释放后，写入归属、授权、前景窗口和提权状态须再次核验。恢复和清理仅对该次写入生效，失败须有限重试并提示。
- **机密剪贴板写入**：Windows 在同一个 `OpenClipboard` 锁内完成写入和归属凭证采集，并在锁内使用凭证执行条件清理或恢复。X11 和支持原生数据控制协议的 Wayland 可复制机密字段，通过退出本次专有源释放本次选择所有权。Linux 当前缺少安全的条件替换能力，拒绝使用剪贴板的凭据自动填充。macOS 及缺少原生数据控制协议的 Wayland 路径无法证明机密清理归属，在写入前返回可见错误。
- **单实例锁与拖拽临时目录**：`FileSingleInstanceLock::try_acquire_at` 仅在 `WouldBlock` 返回 `Ok(None)`，权限/只读等 I/O 失败返回 `Err`，启动遇 `LockFailed` 直接报错而不误唤醒；拖拽临时 PNG 目录按用户隔离，校验非符号链接、属主与 `0700` 权限，文件以 `0600` + `create_new` 写入，失败即删除。

---

## 4. 三端验收证据分级

| 等级 | 形态与环境边界 | 自动化测试锚点 |
| :--- | :--- | :--- |
| **L1 · 真机隔离内核测试** | 进程私有系统资源（不污染宿主机剪贴板/注册表） | `crates/platform/cbx-platform-win/tests/isolated_winsta_clipboard.rs`、Windows 临时子键 `DisabledHotkeys` 与 GDI 零句柄泄漏单测 |
| **L2 · 真实会话沙箱 CI** | Linux X11 (`Xvfb`)/Wayland 沙箱、macOS 15 与 Windows Runner | `clipboardx --smoke-test`、`clipboardx --diagnose`、`tools/linux-sandbox/verify-linux-sessions.sh` |
| **L3 · GPUI 无头与规模基准** | GPUI 测试调度器实例与 50,000 条真实 SQLite + `HotIndex` 压测 | `crates/cbx-ui-shell/src/headless_ui_tests.rs`、`crates/cbx-engine/tests/scale_50k_benchmark.rs` |
| **L4 · 纯函数属性与反例测试** | `proptest` 随机操作序列与 `counterexample_*` 回归 | `cbx-shell-fsm`、`cbx-platform-shared` 属性与反例测试套件 |

## 历史面板的焦点与窗口策略

宿主将窗口系统的固定能力投影为 `PanelPolicy`，同一外壳下的输入会话、焦点判定、历史窗口、胶囊展开与布局切换共享该策略。辅助功能授权、前台窗口身份和其他可变事实继续由运行时查询。激活判定只采样一次前台归属。过期或隐藏会话的回调不得取走当前会话的编辑请求。平台未提供原子切换时不申请冻结画面。
