# Changelog

所有面向用户的重要功能更新、体验优化与问题修复均记录于此。

发版时，[`.github/workflows/release.yml`](.github/workflows/release.yml) 会优先提取本文件中对应版本标签（如 `## [v0.3.2]`）下的内容作为 GitHub Release 正文与应用内更新说明；若未手动编写，则自动基于两次标签之间的提交历史按类别生成变更列表。

## [v0.8.26]

### 搜索、焦点与粘贴

- 修复快速关闭并重新唤起面板时，旧窗口的焦点事件干扰当前搜索输入的问题。中文组字期间暂停快捷粘贴，避免选词时误贴。
- 首屏刷新后，回车和快捷槽位会再次核对选中条目与目标窗口。搜索已改变或目标失效时取消本次粘贴。
- 修复 Windows 面板多次隐藏后重新唤起时键盘焦点可能丢失的问题。
- 选择「记住上次位置」后，拖动面板或胶囊会同步更新位置。修复靠近顶部收起、悬停展开和重启后跳回侧边的问题。
- 改进连续直贴和队列粘贴时的修饰键处理。修复 Linux X11 下输入法局部更新导致组字内容丢失的问题。

### 图片、存储与同步

- 修复剪贴板读取遇忙时，新内容可能被记到上一个应用名下的问题。暂停期间已跳过的复制不会在恢复后被重复采集。
- 改进 Windows 延迟提供剪贴板内容时的历史记录去重，重新复制相同内容仍可正常处理。
- 悬停及双栏预览先显示缩略图，停留后按需加载更清晰的预览。查看原图或放大时再加载高分辨率版本。
- 图片可单独设置保留天数和数量，减少截图对文本记录保留空间的影响。
- 改进 WebDAV 下载跳转兼容性，限制重定向次数，跨站下载时不转发原站认证信息。
- 高精度 OCR 插件的 7z 解压已内置，无需另装 7-Zip。

### 显示与更新

- 自动渲染选择会参考已连接显示器的最高缩放倍率。改进 Linux 面板恢复与悬停预览行为。
- 增加 Linux ARM64 的 AppImage 和 tar.gz 构建。更新时加强归档完整性校验，保留回退副本直到新版确认启动。

## [v0.8.25] - 2026-12-29

### 操作与可靠性

- 关闭「用后移至列表顶部」后，重复捕获相同内容时保留原有时间线位置。开启后，连续使用不同条目时按使用顺序提到普通列表顶部。
- 修复旧贴图任务阻塞新请求的问题。贴图读取、解码或开窗失败时显示提示。OCR 插件安装错误可换行显示。
- 设置中的快捷键录入在系统监听没有返回按键时，也能处理当前窗口收到的组合键。Esc 可退出录入。
- 输入法组字与焦点切换重叠时阻止误触粘贴。macOS 自动粘贴前核对原窗口，目标变化或无法确认时停止投递。
- 修复图片在纯文本粘贴模式下可能变成尺寸描述的问题。文件路径和富文本仍支持转换为纯文本。
- 历史搜索清空后只显示已确认的结果。Ditto 大库迁移分批处理并显示进度。
- WebDAV 测试连接会写入并读回临时文件。服务器要求下载重定向时会报告失败，不自动跟随跳转。

### 渲染与升级

- 三端使用单进程 GPUI。在外观设置中可选择自动、CPU 或 GPU，重启生效。自动模式会参考显示器刷新率和缩放比例。高刷屏表现因设备和驱动而异。
- 为支持旧版更新器，压缩包在本版保留 `clipboardx-daemon` 过渡副本。日常运行仅需启动 `clipboardx`。

### English

- Duplicate captures now respect Move to Top on Use. New sticker requests supersede stale ones. Sticker failures are reported and long OCR installation errors wrap.
- Improved shortcut recording, IME handoff and macOS paste target checks. Plain paste preserves image pixels. Large Ditto imports show progress.
- WebDAV connection tests now verify downloads. Redirected downloads remain unsupported.
- Choose Auto, CPU or GPU in Appearance and restart. The single-process app includes a temporary daemon copy in tarballs for older updaters.

## [v0.8.24] - 2026-12-23

> 输入法首字直达、WebDAV 凭据持久化、三端底层加固与 22-Crate 架构拆分版本：修复被动悬浮模式下中文输入法首字母未进入原生 IME 的问题（#71）；修复 WebDAV 连接测试与手动同步后后台同步缺少凭据的问题（#70）；修复 Linux Wayland EIS 自动粘贴协议握手与端序问题；系统加固 CAS 存储并发安全、三端原生剪贴板/热键/拖拽边界与自更新快照安全性，并完成 22-Crate 模块化拆分与外部契约金样守护。

### ✨ 问题修复与体验优化
- **修复中文输入法首字未进入原生 IME（#71）**：
  - 被动悬浮模式（`PassiveOverlay`）首次按键切入搜索框时，正确将首键通过系统原生 IME 路径重放，避免拼音首字母直接落入裸英文字符。
- **修复 WebDAV 凭据持久化与后台自动同步一致性（#70）**：
  - 连接测试与手动同步成功后将有效 WebDAV 密码与 E2EE 主口令写回系统凭据存储并通知后台 worker 重载；修复 `key_check.cxs` 缺失修复前缺少仓库口令验证与就地编辑触发 OTP 后的同步撤回逻辑。
- **修复 Linux Wayland EIS 自动粘贴与桌面交互细节**：
  - 对齐 `libei` 协议规范协商 `ei_handshake.context_type = sender(2)` 与原生端序帧格式，修复纯 Wayland 自动粘贴丢键；
  - 修复悬停预览移回主面板时误关闭、应用级粘贴格式规则在面板持焦点时未命中原目标窗口、畸形十六进制色值校验、渲染期原生窗口同步重入及开关卡片键盘/无障碍激活问题。

### 🔧 三端底层加固与 22-Crate 架构拆分
- **存储、同步与自更新可靠性加固**：
  - 为 CAS Blob 写入与垃圾回收增加跨进程生命周期锁（带重入与有界超时告警）及暂存宽限期标记，避免并发窗口误删；
  - 为图像优化、缩略图与 Ditto 解码器统一施加尺寸与内存上限；修复 `.master.key` 并发创建竞争、保险箱初始化失败残留清理及自更新硬链接快照回退复制误删活二进制问题；
  - 加固 OCR 插件签名 ID 绑定与解压子进程组清理，并提升双进程 IPC 延迟写与背压容错。
- **三端平台隔离加固**：
  - **Windows**：通过原始键盘输入检测低级键盘钩子静默失效、补齐部分 `SendInput` 修饰键恢复与 OLE 介质释放；
  - **macOS**：加固取色器回退截图与主线程粘贴板交接锁释放，避免等待阻塞；
  - **Linux**：拒绝截断的 MIME 载荷、限制 GNOME 伴生桥 D-Bus 调用与修复非 ASCII MIME 前缀字节切片；
  - **跨端共性**：自动填充修饰键释放后复核前台窗口目标、按用户隔离拖拽临时目录权限并区分单实例锁 I/O 错误。
- **22-Crate 架构演进与外部契约金样测试**：
  - 将原单体应用拆分为 `cbx-ipc`、`cbx-runtime`、`cbx-daemon`、`cbx-ui-{core,vault,history,settings,shell}` 与极薄双二进制组合根 `cbx-app`，全仓领域错误收敛为结构化 `ErrorDetail` + `ErrorCode`；
  - 新增旧版配置、历史库 v1–v4、保险箱 v1–v2、存储迁移指针、IPC v2 线帧、WebDAV 缓存与更新清单金样测试，并对未来/损坏 schema 版本执行 Fail-Closed 保护。

---

### ✨ Native IME First-Key Fix, WebDAV Credential Persistence, Platform Hardening & 22-Crate Architecture (English)
> Fixes first-key native IME replay from passive overlay search (#71), persists verified WebDAV credentials for background sync (#70), fixes Linux Wayland EIS auto-paste handshake/endianness, hardens CAS storage concurrency, cross-platform clipboard/input/updater boundaries, and completes the 22-crate modular split with frozen compatibility fixtures.

- **Native IME First-Key Replay (#71)**: Replays the initial search keystroke through the native IME path after promoting from passive overlay, fixing dropped Chinese/CJK composition on the first letter.
- **WebDAV Credential Persistence & Sync Hardening (#70)**: Persists verified WebDAV and E2EE credentials after successful connection tests and manual syncs, verifies the repository key before repairing missing `key_check.cxs`, and retracts OTP-edited items from sync.
- **Wayland EIS Auto-Paste & Interaction Fixes**: Negotiates `ei_handshake.context_type = sender(2)` with native-endian frames for Wayland EIS auto-paste; keeps hover previews open when returning to the main panel, applies per-app paste rules to the pre-panel target, defers render-time native window sync outside GPUI borrows, adds Enter/Space and accessibility activation to switch cards, and rejects malformed hex color prefixes.
- **Storage, Platform, OCR & Updater Hardening**:
  - Guards staged CAS blobs with a reentrant, timeout-bounded cross-process lifecycle lock; enforces bounded decode limits across image/thumbnail/Ditto decoders; creates `.master.key` atomically if absent and cleans up partial vault initialization failures; preserves the live executable when hard-link update snapshots fall back to copy; binds signed OCR plugin IDs and terminates archive helper process groups on failure.
  - Hardens Windows raw-keyboard hook watchdog & partial `SendInput` recovery, macOS color-picker fallback & main-queue handoff locking, Linux truncated-MIME rejection & bounded GNOME bridge D-Bus calls, and cross-platform autofill target re-verification and user-isolated drag temp directories.
- **22-Crate Modular Split & Compatibility Fixtures**: Splits `cbx-app` into `cbx-ipc`, `cbx-runtime`, `cbx-daemon`, `cbx-ui-{core,vault,history,settings,shell}`, and a thin two-binary composition root, standardizes errors on `ErrorDetail` + `ErrorCode`, and adds golden compatibility tests with fail-closed future-schema guards.

## [v0.8.23] - 2026-12-21

> 多屏唤起与预览体验升级、Linux 双二进制原地自更新、顺序粘贴修复与跨进程可靠性重构版本：新增单本地图片文件直览（PR #67）与鼠标所在屏唤起及「屏幕居中」弹出位置（PR #68）；放大单栏图片悬停默认预览并独立持久化图片/文本缩放步数（#65）；支持 Linux `.tar.gz` 双二进制成对原子自更新（#66）；修复顺序粘贴连续触发时热键修饰键与合成粘贴快捷键冲突并补充空队列引导（#69）；同步实施受管线程原语、单进程静置自愈、类型级双进程 IPC 协议拆分与 UI 关键写操作错误处理四波重构。

### ✨ 新功能与交互体验
- **鼠标所在屏唤起与「屏幕居中」弹出位置（PR #68）**：
  - 在设置中心「外观」页新增「屏幕居中」弹出位置选项，并将多屏鼠标跟随逻辑统一接入单进程与常驻守护进程唤起链路。
- **单本地图片文件共享画布预览（PR #67）**：
  - 复制单个本地图片文件时，直接在右侧预览区复用统一图片画布分级渲染（缩略图与双栏 1:1 原图按需加载），并加固探测与加载之间的文件句柄及头部校验（防 TOCTOU）。
- **放大单栏图片悬停默认预览并独立持久化缩放步数（#65）**：
  - 将单栏模式下图片悬停卡片默认预览高度提升至 `160px`，并将图片与文本悬停缩放步数独立持久化保存，不再相互干扰。
- **支持 Linux `.tar.gz` 双二进制成对原子自更新（#66）**：
  - 针对 Linux `.tar.gz` 安装方式新增 `clipboardx` 与 `clipboardx-daemon` 双二进制成对校验、硬链接 `.old` 备份与原地原子替换（先守护进程后 UI，消除启动入口缺失窗口，且 `.old` 备份延后至同版本/同协议握手成功后清理）；
  - 同步对齐 `ExternalManual` 更新策略下的按钮文案、顶栏横幅引导与下载门禁，避免按钮标签与实际跳转行为不符。
- **优化顺序粘贴队列交互与连续触发可靠性（#69）**：
  - 在平台层引入修饰键感知粘贴和弦（`paste_chord`）与快速连按节奏，修复按住 `Ctrl+Shift+G` 等热键连续顺序粘贴时残留修饰键导致后续只贴出一次的问题；
  - 补充空队列操作引导与快捷键提示，并在工具箱中清晰展示连续复制入队与顺序粘贴用法。

### 🔧 架构重构与底层可靠性修复
- **统一受管线程原语与单进程静置自愈**：
  - 引入 `worker_supervisor`（`spawn_named_worker`、`spawn_tracked_task` 与 `SelfHealingActor`），迁移维护、WebDAV 自动同步、RapidOCR 下载、更新检查/下载与外部编辑器任务，并新增公理门禁禁止生产代码丢弃线程创建错误；
  - 将单进程周期更新检查收敛进 `maintenance_worker` 统一最小截止时间调度器，减少常驻睡眠线程；为 `AppRuntime` 暴露无锁健康检查并接入外壳自适应心跳，在 `EAGAIN` 等瞬态线程创建失败解除后静置即可自动恢复机密剪贴板、过期验证码与保险箱超时清理；
  - 机密剪贴板写入前强制校验维护线程就绪（Fail-Closed），普通写入成功后主动撤防旧自毁计时器；剪贴板监听重试线程创建失败时准确记录降级状态。
- **双进程 IPC 类型级命令/通知拆分**：
  - 将 `WorkerToDaemonMsg` 拆分为强制回执的 `DaemonCommand`、被动查询 `QueryVaultDek` 与单向 `DaemonNotice`，并将协议版本升至 `v2`；
  - 守护进程消息分发提取至 `daemon::ipc_dispatch`，所有状态变更命令在唯一出口统一返回 `Ack`，修复重启请求、连续复制入队开启/清空、顺序粘贴推进与保险箱自动填充在管道异常时状态分歧或误报成功的问题。
- **存储、同步、归档与 UI 写操作错误反馈**：
  - WebDAV 同步支持旧版升级后的分组分歧自愈、就地编辑触发 OTP 识别时阻断同步并纳入自动过期、损坏出站分组 oplog 阻断而不跳游标，以及凭据缺失/恢复在同进程内自动上报与恢复；
  - `.cbx` 导入前置校验资源完整性，保险箱恢复改用全语义去重键，批量加标签合并为单事务原子写入，图片暂存复用刷新 `mtime`，双栏原图读取失败回退缩略图时不再错误标记为全分辨率缓存；
  - `reclaim_disk_space` 读取 `PRAGMA wal_checkpoint(TRUNCATE)` 的 `busy` 状态并在设置页明确反馈；`ConfigPersister` 升级单调世代跟踪与内联落盘兜底；
  - 为 `AppRuntime` 关键剪贴板/更新/开机自启写操作标注 `#[must_use]`，清理历史面板、对话框、保险箱右栏、批量操作与设置页的写操作丢错点（失败弹 Toast、不误弹「已复制」或不误关面板），并新增 UI 关键写操作公理门禁。

### 🙏 社区致谢
- 感谢 `@JohnWJ-co` 贡献 PR #67（单本地图片文件预览）与 PR #68（鼠标所在屏唤起及屏幕居中弹出位置）。
- 感谢 `@LiuliGejin`（#65）、`@SHENRUN622`（#66）与 `@JsonBorn98`（#69）提供详细复现与体验建议。

---

### ✨ Multi-Monitor Summon, Local Image File Preview, Linux Dual-Binary Self-Update & Reliability Refactoring (English)
> Adds single local image file preview (PR #67) and cursor-monitor summoning with a centered popup position (PR #68), enlarges slim hover image previews with independent persisted zoom steps (#65), enables atomic paired Linux `.tar.gz` dual-binary self-updates (#66), fixes held-modifier conflicts during rapid sequential paste (#69), and ships four architectural hardening waves covering supervised workers, idle self-healing, typed daemon IPC, and explicit UI write error handling.

- **Cursor-Monitor Summon & Centered Popup Position (PR #68)**: Adds the `ScreenCenter` popup option in Appearance settings and aligns cursor-display summoning across both single-process and resident-daemon hosts.
- **Local Image File Preview on Shared Canvas (PR #67)**: Renders single copied local image files directly on the shared tiered image preview canvas, hardened with bounded single-handle reads and header re-validation against probe-to-load TOCTOU.
- **Larger Slim Hover Image Preview & Independent Zoom Persistence (#65)**: Raises slim-mode hover image preview height to `160px` and persists image and text hover zoom steps independently.
- **Atomic Paired Linux `.tar.gz` Dual-Binary Self-Update (#66)**: Supports paired verification, hardlink `.old` backups, and daemon-first atomic replacement for `clipboardx` + `clipboardx-daemon`, deferring `.old` cleanup until matching version/protocol worker handshake succeeds, and aligns `ExternalManual` update labels, banners, and download gating.
- **Modifier-Aware Sequential Paste & Empty-Queue UX (#69)**: Introduces modifier-aware paste chord emission (`paste_chord`) so holding a sequential paste hotkey (`Ctrl+Shift+G`) works reliably across consecutive presses, and adds empty-queue guidance and shortcut hints.
- **Supervised Workers, Idle Self-Healing, Typed Daemon IPC & Explicit UI Write Checks**:
  - Introduces `worker_supervisor` (`spawn_tracked_task`, `SelfHealingActor`) with an axiom gate forbidding discarded thread spawns; folds single-process periodic update checks into `maintenance_worker`'s unified scheduler and wires lock-free idle heartbeat respawning so confidential scrubbing, OTP expiry, and vault auto-lock recover automatically after transient `EAGAIN` failures; fails closed on confidential clipboard writes if the maintenance worker cannot run.
  - Splits `WorkerToDaemonMsg` into ACK-mandatory `DaemonCommand` and one-way `DaemonNotice` (protocol `v2`) with a single ACK exit path in `daemon::ipc_dispatch`, surfacing broken-pipe errors for relaunch, queue recording/clear, checked auto-paste, and vault autofill.
  - Self-heals legacy WebDAV group divergence on upgrade, applies OTP sync exclusion/expiry to edited text, fails closed on corrupt outbound group oplogs, and recovers in-process when WebDAV credentials return; validates `.cbx` archives pre-import, uses full semantic keys for vault restore deduplication, refreshes image staging `mtime`, prevents thumbnail fallbacks from caching as full resolution, surfaces SQLite WAL `busy` checkpoints in Settings, and adds `#[must_use]` plus an axiom gate preventing UI modules from discarding critical write errors.
- **Community Thanks**: Thanks to `@JohnWJ-co` for contributing PR #67 and PR #68, and to `@LiuliGejin` (#65), `@SHENRUN622` (#66), and `@JsonBorn98` (#69) for detailed reports and UX feedback.

## [v0.8.22] - 2026-12-20

> 图片预览缓存与流畅度优化版本：修复剪贴板含大尺寸图片时鼠标扫过列表及悬停预览卡顿的问题（#64），单栏模式与双栏默认自适应浏览统一使用轻量缩略图缓存，仅在双栏显式查看原图时按需加载原图。

### ⚡ 图片预览性能优化
- **单栏与双栏自适应浏览统一使用缩略图缓存，双栏按需加载原图（#64）**：
  - 引入 `ImagePreviewLoadTier` 图片预览加载策略：单栏模式（列表小图、悬停预览卡及滚轮缩放）全程复用共享缩略图缓存，不再在滑过列表时同步解码大原图；
  - 将缩略图 GPU 纹理上限从 `128px` 提升至 `256px`（与存储层 `thumb_ref` 1:1 对齐，减少 CPU 二次缩图并提升清晰度），共享缩略图 LRU 上限调整为 `16` 条 / `4 MiB`，可见缩略图预热批次提升至 `12` 条；
  - 双栏默认自适应浏览同样只加载缩略图缓存，仅在点击 `1:1 原图`、双击图片、按 `Space` 或滚轮放大进入原图查看时按需加载原图；退回自适应、切换条目或切回单栏时立即释放单槽原图缓存；
  - 粘贴、拖出、桌面贴纸与另存 PNG 仍直接读取原始无损图片。

### 🔧 测试与工程维护
- 串行化 macOS 平台窗口角色与托盘阴影边距单元测试，修复并发测试下共享状态竞态导致的偶发 CI 失败。

### 🙏 社区致谢
- 感谢 `@LiuliGejin` 在 #64 中反馈大尺寸图片扫过卡顿问题并提供清晰的复现截图。

---

### ⚡ Thumbnail-First Image Previews & On-Demand Full-Resolution Loading (English)
> Fixes stutter when hovering over large images in slim and fit-to-pane modes (#64) by routing slim and default dual-pane previews through the shared 256px thumbnail cache and loading full-resolution images only during explicit dual-pane inspection.

- **Thumbnail-First Previews & On-Demand Full Loading (#64)**:
  - Introduces `ImagePreviewLoadTier` so slim-mode list rows, hover popups (including wheel zoom), and dual-pane fit-to-pane browsing reuse the shared thumbnail cache (`thumb_ref`) without decoding full-resolution blobs.
  - Aligns `THUMB_GPU_MAX_EDGE` to `256px` (matching stored thumbnails 1:1 with zero CPU downscaling), expands the shared thumbnail LRU to `16` entries / `4 MiB`, and raises visible thumbnail pre-warming to `12` rows.
  - Loads the full-resolution image into the single-slot full cache only when explicitly inspecting actual size (`1:1` / zoomed view) in dual-pane mode, and drains it immediately when returning to fit mode, switching clips, or switching back to slim mode.
  - Keeps lossless full-blob reads for paste, drag-out, desktop stickers, and PNG export.
- **Test Stability**: Serializes macOS window-role and tray shadow-margin unit tests to eliminate parallel test flakiness in CI.
- **Community Thanks**: Thanks to `@LiuliGejin` (#64) for reporting large-image hover stutter with clear reproduction screenshots.

## [v0.8.21] - 2026-12-20

> Windows 被动覆盖层键盘导航修复、经典彩色分类徽章升级与全平台底层可靠性加固版本：修复 Windows 唤出面板后 `↑`/`↓`/`Tab` 按键事件透传给 Edge 等底层窗口的问题（#63）；升级「经典图标」为高对比度的分类语义彩色方块并与顶部分类标签页及右侧预览胶囊统一配色（#60）；同步修复跨平台存储、搜索撤销、局域网快传、WebDAV 同步、双进程守护、自更新生命周期、桌面交互与三端 FFI 的多项边界与静默失败问题。

### 🎨 交互与视觉升级
- **升级「经典图标」为类目对应语义彩色方案（#60）**：
  - 调整日常 `TXT`/`RTF`/`FIL`/`B64`/`SH` 默认落入灰色 `Slate` 的映射：按内容类目统一赋予清晰语义色（`TXT`/`RTF` 蓝、`IMG`/`URL` 翠绿、`FIL`/`JSN`/`TS` 琥珀金、`CODE`/`JWT`/`B64` 紫、`HEX` 真实色块与玫红、`SH` 终端深墨）；
  - 为四套内置主题与自定义配色新增专用经典色块色阶，提升色彩层次与饱和度，各色槽通过 WCAG AA（`>= 4.5:1`）对比度校验，在选中行蓝底上保持区分度并支持暗/亮主题热切换平滑插值；
  - 顶部分类标签栏激活态文字色与右侧预览顶栏类型胶囊同步联动同一套 SSOT 语义色，同时「默认双行」极简模式下的普通纯文本微标签仍维持克制中性。

### 🐛 Windows 焦点导航修复与全平台底层加固
- **修复 Windows 被动覆盖层唤出后键盘导航漏给底层浏览器（#63）**：
  - 通过 `raw-window-handle` 确定性原生句柄直接绑定主窗口与被动覆盖层会话，取代启发式 `EnumWindows` 窗口枚举；
  - 主召唤热键统一在 `WH_KEYBOARD_LL` 钩子侧实现预武装与双通道去重，注入 `VK_WIN_MASK` 避免 Edge 等应用触发 `SC_KEYMENU` 菜单栏夺焦（并校验 `SendInput` 注入返回值），单调剥离尚未松开的残留修饰键、接纳 PowerToys/AHK/Kanata 等外部重映射按键。
- **存储引擎、搜索撤销、归档与迁移修复**：
  - 统一全仓 `AeadEnvelope` 密码学信封并升级 `.cbx` v3 逐条流式分块加密导出/校验导入；加密导出时若保险箱读取失败立即报错（Fail-Closed），锁定时在成功提示中明确说明未包含保险箱；
  - 搜索失败时发布清空的错误快照并保持待刷新状态，避免新搜索框下残留或误贴旧结果，同时为无效正则表达式提供显式提示；
  - 将新建文本正文、别名与分组写入合并进单事务；批量删除在后续刷新失败时仍保留撤销快照，且撤销快照严格校验图片与原生格式 Blob 完整捕获，拒绝恢复悬空引用；
  - 修复存储目录迁移中断后残留目录被误判为可挂载数据目录的问题（新增未完成哨兵标记），修复自动淘汰清理失败仍记为完成及 Ditto 导入失败未刷新列表与遗漏不支持格式计数的问题。
- **局域网快传与 WebDAV E2EE 同步修复**：
  - 局域网快传将单条体积超限、校验失败与存储异常映射为明确 HTTP `413`/`422`/`500` 响应，修复桌面端丢弃内容时手机端仍显示已送达的问题；
  - WebDAV 同步修复 `PROPFIND` 500/截断响应误折为空列表、207 Multi-Status 未按 `<propstat>` 状态码过滤属性、仅凭 `Content-Length` 跳过清单拉取以及跨进程同步状态写盘非原子的问题，并新增分组 HLC LWW 时钟表修复删除与同名重建乱序分歧。
- **双进程守护、自更新与 OCR 插件可靠性修复**：
  - 双进程模式下暂停监听、跳过下次复制与配置重载升级为带回执的同步 RPC，配置落盘失败不触发守护进程重载旧值；热键冲突与开机自启注册失败自动回滚并提示；新增 UI 子进程 15 秒就绪超时看门狗与异步非阻塞退出回收，修复 macOS 胶囊待机交接失败仍退出 UI 的问题；
  - 机密剪贴板定时清理失败自动退避重试，剪贴板监听首次注册失败自动进入后台重连监督，去重窗口改为写入历史成功后再记录，单进程 OTP 清理查询出错保持定时任务活跃；
  - 自更新统一收口为在释放单实例锁与日志锁后以 Clean-Room 环境重启并传播重启失败非零退出码；Windows/Linux 更新替换与 OCR 插件升级改为前置权限设置并显式报告回滚结果，`.old` 旧版备份延后至就绪确认后再清理，后台清理保护待重启应用的暂存更新包，待更新缓存与下载入口执行严格 SemVer 大于校验；
  - 单实例备用唤醒通道由覆盖式单文件升级为有序 FIFO 文件队列，并发快捷粘贴命令不再互相覆盖。
- **桌面交互与三端平台 FFI 加固**：
  - Windows 防录屏保护改为全已注册窗口原子应用并在部分失败时回滚，设置页按平台真实返回值更新开关；文本编辑保存失败保留编辑器与输入内容，PNG 另存为改为原子落盘并反馈错误，预览片段复制、保险箱右键删除、外部编辑器写回（保留副本路径）、多文件拖放缺失路径、保险箱可信设备策略切换均补齐失败反馈与状态一致性；实时取色器采样中断时禁止提交过期色值并校验剪贴板与入库双结果；
  - OCR `.7z`/`tar` 插件与 macOS 更新包解包前审计符号链接穿越与解压炸弹（Windows 7-Zip 指定 `-sccUTF-8`）；WinMM 音频播放采用堆固定 `WaveHdr` 安全回收；macOS `NSPasteboard` 统一 `ObjcBool` ABI 与全阶段有界主线程交接超时；Linux 补齐 X11 失权保留进行中 INCR 传输与 `TIMESTAMP` 响应、Wayland Data Control 断开自动重连与桥接降级监督、`libei` 协议对齐、GNOME Bridge v2 鉴权、事务化 `SCM_RIGHTS` 解包与 AppImage `LD_LIBRARY_PATH` 净化。

### 🙏 社区致谢
- 感谢 `@JsonBorn98` 在 #63 中提供详尽的 Windows + Edge 复现步骤与诊断日志，感谢 `@kabuka7777` 在 #60 中反馈经典图标配色问题并提出与顶部分类标签页颜色联动的建议。

---

### 🎨 Vibrant Category-Aligned Classic Badges, Windows Passive-Overlay Navigation Fix & Cross-Platform Hardening (English)
> Fixes Windows passive-overlay keyboard leaks into Edge and other underlying apps (#63), upgrades classic leading badges with category-aligned WCAG AA colors synchronized with top filter tabs and preview pills (#60), and fixes reliability edge cases across storage, search/undo, LAN Quick Drop, WebDAV sync, dual-process daemon control, self-update lifecycle, desktop interactions, and Windows/macOS/Linux FFI.

- **Category-Aligned Classic Type Badges (#60)**: Replaces grey `Slate` fallback for everyday `TXT`, `RTF`, `FIL`, `B64`, and `SH` items; aligns content types (`TXT`/`RTF` Blue, `IMG`/`URL` Green, `FIL`/`JSN`/`TS` Amber, `CODE`/`JWT`/`B64` Purple, `HEX` Red + live swatch, `SH` Ink) across classic `26x26` tiles, active top filter tabs, and right-pane preview pills with WCAG AA (`>= 4.5:1`) contrast while keeping minimal `DefaultTwoLine` plain-text micro-tags subtle.
- **Windows Passive-Overlay Keyboard Authority (#63)**: Replaces heuristic `EnumWindows` matching with deterministic `raw-window-handle` bindings, pre-arms `WH_KEYBOARD_LL` on summon with dual-channel deduplication and `VK_WIN_MASK` `SC_KEYMENU` suppression (with verified `SendInput` return checks), monotonically strips held summon modifiers, and honors external key-remapping injections (PowerToys/AHK/Kanata).
- **Storage, Search, Undo, Archives & Migration**: Unifies `AeadEnvelope` and upgrades `.cbx` v3 streaming encrypted archives with fail-closed vault reads and explicit locked-vault notices; binds search snapshots atomically to active queries with explicit invalid-regex feedback; wraps text creation + alias + group into a single transaction; retains undo snapshots across post-delete refresh errors while validating full blob capture to avoid dangling references; adds a migration-in-progress sentinel to prevent partial target mounts; fixes retention prune retry backoff and Ditto partial-import reloads + unsupported counts.
- **LAN Quick Drop & WebDAV E2EE Sync**: Propagates LAN Quick Drop size-limit/validation/storage errors as HTTP `413`/`422`/`500` responses; filters WebDAV 207 Multi-Status properties by `2xx` `<propstat>` status (RFC 4918), requires `ETag`/`Last-Modified` validators instead of `Content-Length` alone (RFC 9110), writes sync status atomically, and adds HLC LWW convergence for group create/rename/delete events.
- **Dual-Process Daemon, Self-Update & OCR Lifecycle**: Upgrades pause/ignore/reload daemon controls to acknowledged RPCs with config-flush verification, automatic hotkey/autostart rollback, 15s UI-worker startup watchdogs, non-blocking worker reaping, and checked macOS standby capsule handoff; retries transient confidential clipboard scrubbing and initial watcher registration failures, records deduplication only after durable history writes, and keeps OTP expiry timers armed after transient DB errors; applies pre-swap Unix permissions and explicit rollback reporting for binary/OCR upgrades, defers Windows/Linux `.old` cleanup until startup readiness is confirmed, pins active staged updates against hourly cache pruning, enforces strict SemVer ordering for update caches/downloads, propagates relaunch failures via non-zero exit codes, and queues fallback single-instance wakeup files in FIFO order.
- **Desktop Interactions & Three-OS FFI**: Enforces atomic all-window Win32 capture protection with rollback and Settings UI checks; preserves the inline editor on save failures, writes PNG exports atomically with error toasts, reports failed snippet copies, vault deletions, external-editor writebacks (preserving the scratch file path), missing drag-out files, and keychain mismatches on trusted-vault toggles; invalidates live color-loupe confirmation when pixel sampling drops and checks both clipboard and history writes; preserves in-flight X11 INCR transfers across ownership loss and adds `TIMESTAMP` support (ICCCM), supervises Wayland Data Control watchers with automatic fallback, bounds macOS main-queue handoffs end-to-end, pins WinMM `WaveHdr` teardown, and enforces pre-extraction archive symlink/bomb audits (with `-sccUTF-8` for 7-Zip on Windows).
- **Community Thanks**: Thanks to `@JsonBorn98` (#63) and `@kabuka7777` (#60) for actionable reports and design feedback.

## [v0.8.20] - 2026-12-19

> 跨平台体验与底层可靠性专项版本：新增经典左侧彩色分类方块列表样式（#60）与默认关闭的面板外 `1~9` 全局快捷直贴及 `--paste-slot` CLI（#28）；根治 Windows 跨设备互联/延迟渲染剪贴板漏捕（#61）；全平台统一轻量无边框窗口根外壳，彻底消除 KDE/KWin 等 Wayland 合成器下的服务端标题栏与 20px 多余 CSD 边距（#62）。

### ✨ 新功能与交互体验
- **新增「经典方块 · 双行」列表样式与语义微标签配色（#60）**：在设置中心「外观」页提供 `ClassicBadgeTwoLine` 选项，回归经典左侧彩色分类方块视觉锚点，同时为微标签补齐语义色阶区分。
- **表驱动全局热键与面板外 `1~9` 全局快捷直贴（#28）**：重构全平台全局热键注册为统一表驱动架构，在设置中心「快捷键」页新增默认关闭的面板外 `1~9` 快捷直贴前缀（`Ctrl` / `Alt` / `Ctrl+Alt` 等可选，严格仅读取前 9 条剪贴板历史，绝不触碰保险箱）；双进程模式下由零 GPU `clipboardx-daemon` 直接完成极速直贴，并新增跨平台 CLI `clipboardx --paste-slot <1-9>` 供桌面快捷键或 Wayland 合成器绑定。

### 🐛 Windows 剪贴板监听与 Wayland 窗口装饰根治
- **彻底修复 Windows 跨设备互联与延迟渲染剪贴板监听不到（#61）**：
  - 将 Win32 锁内读取重构为三段式流水线（零副作用枚举格式 → 标准主负载提取并增加 `CF_UNICODETEXT` → `CF_TEXT` 系统代码页兜底 → 后置按预算采集自定义格式），不再把 `OpenClipboard` 独占锁内合法的 `WM_RENDERFORMAT` 延迟渲染序列号递增误判为 `Busy` 丢弃；
  - 为 Win32 监听线程引入纯函数序列号状态机与 600ms 零锁 `GetClipboardSequenceNumber()` 自愈看门狗（带有限重试配额防热循环），完整捕获跨设备突发多步跳变与漏消息；
  - 修正读侧隐私标记语义：不再因跨设备同步桥接常见的 `CanUploadToCloudClipboard == 0` 单独屏蔽本地剪贴板历史（仍严格拦截 `CanIncludeInClipboardHistory == 0` 等本地禁录标记，且密文写回照常写齐全部 4 项标记）；同步为跨端 `NativeChangeProcessor` 引入强类型结果契约与脱敏诊断日志。
- **彻底修复 KDE/KWin Wayland 强制服务端标题栏与边框，并统一全平台无边框根外壳（#62）**：
  - 在 `cbx-ui-primitives` 新增全平台统一 `BorderlessWindowRoot`，替换全部 8 处生产建窗点的 `gpui_kit::base::Root`，绕开 `gpui-component::WindowBorder` 强塞的 20px Linux CSD 透明边距、1px 灰框以及每窗 4 个无用覆盖层实体；
  - 彻底移除建窗后切回 `WindowDecorations::Server` 的历史妥协逻辑，原生 Wayland 全程保持 `WindowDecorations::Client` + `client_inset = 0` + 精确圆角半径：KDE/KWin、Hyprland、Sway 原生无边框无标题栏（零 KWin 规则与环境变量配置），GNOME Wayland 同步根除 20px 幽灵边距，且全程保持 `is_transparent() == true` 零管线重建。

### 🙏 社区致谢
- 感谢 `@LiuliGejin` 在 #61 中配合完成三步对照实测并锁定跨设备序列号跳变证据，感谢 `@SHENRUN622` 在 #62 中提供详尽的 KWin 几何数据与源码定位，感谢社区在 #28 与 #60 中提出的体验建议。

---

### ✨ Classic Badge List Style, Opt-in Global 1-9 Quick Paste, Win32 Clipboard Self-Healing & Native Wayland Borderless Root (English)
> Adds the classic colored-badge two-line list style (#60) and opt-in panel-free `1-9` global quick paste plus `--paste-slot <1-9>` CLI (#28), fixes Windows cross-device and delayed-rendering clipboard capture misses (#61), and replaces `gpui-component`'s `WindowBorder` root across all platforms to eliminate KDE/KWin Wayland server-side titlebars and 20px CSD insets (#62).

- **Classic Badge Two-Line Style (#60)**: Adds `ClassicBadgeTwoLine` list layout with colored left category badges and semantic micro-tag palette accents.
- **Table-Driven Global Hotkeys & Opt-in `1-9` Quick Paste (#28)**: Refactors global hotkey registration across Windows, macOS, and Linux into a unified table-driven contract, adds opt-in (default-off) panel-free `1-9` quick-paste prefixes strictly scoped to clipboard history (never vault entries), executes directly inside zero-GPU `clipboardx-daemon`, and exposes `clipboardx --paste-slot <1-9>` for Wayland/compositor keybindings.
- **Win32 Cross-Device & Delayed-Rendering Clipboard Capture Fix (#61)**: Splits locked Win32 reads into three stages (side-effect-free format enumeration, canonical payload read with `CF_UNICODETEXT -> CF_TEXT` ANSI fallback, and post-read custom format sampling), adopts in-lock `WM_RENDERFORMAT` sequence advances instead of rejecting them as `Busy`, adds a 600ms lock-free `GetClipboardSequenceNumber` watchdog with bounded retry budgets, narrows read-side DWORD confidential blocking to `CanIncludeInClipboardHistory == 0` (keeping all four emitted markers on confidential writes), and introduces strongly typed `ClipboardCaptureOutcome` with sanitized diagnostic logging.
- **Native Wayland Borderless Windows & Unified `BorderlessWindowRoot` (#62)**: Introduces `BorderlessWindowRoot` across all 8 production window sites, removing `gpui-component`'s 20px Linux `WindowBorder` inset and four unused per-window overlays, and removes the post-open `WindowDecorations::Server` switch so KDE KWin, Hyprland, Sway, and GNOME Wayland stay strictly frameless (`WindowDecorations::Client`, zero client inset, zero redundant pipeline rebuilds).
- **Community Thanks**: Thanks to `@LiuliGejin` (#61), `@SHENRUN622` (#62), and community contributors (#28, #60) for actionable diagnostics and feedback.

## [v0.8.19] - 2026-12-19

> macOS 默认零 Metal 软件渲染主线程死锁根治与窗口并发锁重构版本：彻底消除面板反复唤醒时 `CATransaction::flush()` 触发同步 `resetCursorRects` 导致的永久卡死，将渲染器锁与 `MacWindowState` 物理拆离并清零持锁 AppKit 布局调用，同时提升多屏高刷场景下 `IOSurface` 缓冲弹性。

### 🐛 macOS 软件渲染死锁根治与窗口锁架构重构
- **彻底修复 macOS 面板反复唤醒后无响应死锁（#59）**：移除 `gpui-pre-apple` 软件渲染器中冗余的同步 `CATransaction::flush()`（`CALayer.setContents` 本身已在当前活跃 CoreAnimation 事务内原子提交），彻底阻断 `makeKeyWindow` → `windowDidBecomeKey:` → `NSDisplayCycleFlush` → `resetCursorRects` 的同线程重入自死锁链路。
- **物理拆离渲染器锁与窗口大锁**：在 `gpui-pre-macos` 中将渲染器从 `MacWindowState` 拆出为独立互斥锁并严格执行单锁零嵌套不变量，使场景绘制、遮挡回收、尺寸变更与窗口销毁全程不持有窗口状态锁；同时将标题栏红绿灯布局、背景毛玻璃/透明度切换、缩放同步、光标失效及视图尺寸变更的 AppKit 调用全部迁至锁外，并为 `resetCursorRects` 补齐 `try_lock()` 延迟重排防线。
- **消除多屏快速唤醒时的 `IOSurface` 跳帧警告**：将软件渲染器按需惰性分配的 `IOSurface` 缓冲上限从 2 提升至 3（静止 100ms 标记可回收、1000ms 彻底释放），在不增加空闲内存的前提下消除三屏/高刷环境下的双缓冲全忙跳帧。

### 🙏 社区致谢
- 感谢 `@luweiCN` 在 #59 中提供多份高价值的 macOS `sample` 主线程堆栈与三屏/平铺窗口管理器（OmniWM）复现环境信息，助力快速精准定位并彻底根治底层死锁。

---

### 🐛 macOS Software Renderer Deadlock Fix & Disjoint Window/Renderer Locking (English)
> Eliminates the macOS main-thread freeze under the default zero-Metal software renderer when repeatedly summoning the panel (#59), physically decouples the renderer mutex from `MacWindowState`, removes in-lock AppKit layout mutations, and improves multi-display `IOSurface` frame pacing.

- **Eliminates macOS Repeated-Summon Main-Thread Deadlock (#59)**: Removes the synchronous `CATransaction::flush()` from the software renderer (`CALayer.setContents` already commits atomically within the active CoreAnimation transaction), breaking the `makeKeyWindow` → `windowDidBecomeKey:` → `NSDisplayCycleFlush` → `resetCursorRects` same-thread self-deadlock.
- **Disjoint Renderer Lock & Lock-Free AppKit Mutations**: Physically splits the renderer out of `MacWindowState` under a strict non-nested single-lock invariant so drawing, occlusion cleanup, drawable resizing, and window teardown never hold the window-state mutex; moves traffic-light layout, background appearance, backing-scale, cursor-rect invalidation, and `[super setFrameSize:]` AppKit calls outside window locks, and guards `resetCursorRects` with `try_lock()` plus deferred runloop invalidation.
- **Eliminates Multi-Display `IOSurface` Frame Drops**: Raises the on-demand `IOSurface` pool ceiling from 2 to 3 while preserving 100ms purgeable marking and 1000ms idle slot drops, preventing `unable to acquire IOSurface` frame drops on multi-monitor/high-refresh setups with zero extra idle memory.
- **Community Thanks**: Thanks to `@luweiCN` for reporting #59 with complete `sample` call stacks and multi-display/OmniWM diagnostics.

## [v0.8.18] - 2026-12-18

> 全栈架构收敛、性能优化与稳定性加固版本：彻底消除主线程 OCR 校验阻塞与单进程 280ms 空转轮询，完成配置三分与存储 Schema v4 收口，重构双进程宿主边界、设置中心、历史面板、外壳状态机与三端平台接口，并修复多处交互、安全与 macOS/日志/托盘体验缺陷。

### ⚡ 性能与后台功耗优化
- **消除主面板每帧 OCR 阻塞**：引入进程内后台校验与无锁缓存的 `OcrRuntimeRegistry`，彻底移除主面板渲染帧中的磁盘扫描与二进制 SHA-256 计算；修复非 Windows 一键安装插件门控问题，并改为带备份回滚的原子重装。
- **事件驱动维护替代 280ms 忙轮询**：单进程后台维护线程改为按最近截止时间与写入/配置事件精准唤醒睡眠，告别空闲期周期性空转；修复仅剩带标签验证码条目时后台无法跳过扫表的问题。
- **设置页耗时操作全部移出 UI 线程**：`.cbx` 导入导出、Ditto 迁移、保留策略清理与 `VACUUM`、离线 OCR 压缩包解压以及保险箱 `Argon2id` 主口令修改均迁至后台执行器并配合模态守卫，避免界面卡顿与双进程待机误退出。

### 🏗️ 架构收敛与存储升级
- **配置三分与 Schema v4 唯一真相**：将 `AppConfig` 拆分为跨机偏好 `PortablePreferences`、本机配置 `LocalMachineConfig` 与独立 `window-state.toml`（移除旧双缩放 `UiFontScale`）；SQLite 无损迁移至 Schema v4，以 `item_formats` 收口多格式存储真相并升级 `.cbx` v2 归档（完整导出大富文本格式、标签与派生文本），移除遗留的 v0.7 迁移代码与热读脱敏补丁；统一原子写文件（含 Windows 权限冲突重试）。
- **存储、同步与保险箱链路简化**：将 `HistoryStore` 拆分为 4 个聚合根借用视图、移除 `ClipboardService` 透传层并引入声明式 `MutationEffects`；统一 Base64、WebDAV 同步调度与编排管道并拆分 `lan_drop`（外置静态前端页）；统一保险箱结构化错误分类、跨进程会话同步钩子，并将 19 字段回调袋收敛为单一 `VaultAction` 枚举。
- **零 GUI 宿主与单/双进程统一**：抽出独立零 GUI `host/` 模块，移除 `daemon_main` 中的伪模块声明；引入统一 `HostClient`（`Direct` / `PipeRpc`）收敛跨进程分叉，统一更新检查周期，拆分 `updater_worker`，并修复双进程修改热键冲突时不回滚旧热键的问题。
- **外壳状态机真接入与平台边界净化**：移除未接线的旧 `ShellFsm` / `ListSelectionState` 死模型，接入精简的 `ShellMachine` 驱动 `ShellController`、统一 `WindowGeometryPipeline` 几何守卫，并强制托盘菜单、外部右键菜单与屏幕取色镜互斥共享瞬态弹窗槽位；在 `cbx-platform-shared` 引入 `WinVTakeover`、`DaemonPump`、`NativeCapsuleFactory`、`AtomicCurtainOps` 可选扩展接口与诚实默认实现，精简 Wayland 空壳样板，并将 X11 `INCR` 状态机与属性测试归位至 `cbx-platform-linux`。

### 🔒 安全与信任边界加固
- **保护已验签更新说明**：禁止未验签的 GitHub Release 正文覆盖清单中经 Ed25519 验签的更新说明，并清理遗留旧二进制钩子。
- **设置页凭据按需懒加载与离页清零**：打开设置中心不再提前解密 WebDAV 与 E2EE 同步口令；仅在进入「存储与备份」页时按需加载，切换离开或关闭设置页时立即清空内存中的密码输入框。
- **统一密钥检测规则**：收敛入库拦截与预览脱敏的密钥识别为单一实现，消除规则分裂。

### 🐛 交互与跨端稳定性修复
- **历史面板与设置页交互修复**：修复切行漏清 `group_editing_id`、切标签漏清 `content_editing_id`、设置页切页漏清 `custom_color_error` 与 IME 组合态漏列 `ignore_title_input`；用稳定内容指纹替代预览文本指针签名、将 `LanDrop` 接收同步移出渲染帧并绑定 `Drop` 自动停端口；为设置页、保险箱与历史面板 44 处手写按钮补齐盲拖点击守卫重置；清理零引用界面原语与未使用图标并去重 `is_zh_locale()`。
- **托盘、日志与 macOS 体验修复**：放大透明托盘图标并按缩放比例调整托盘菜单防止溢出；为 macOS 应用图标补齐 Apple HIG 安全区留白；稳定 macOS 单实例锁路径并回收卡住的退役 UI Worker；收紧第三方日志过滤、新增突发日志限流并强化超大旧日志清理。

---

### ⚡ Full-Stack Architecture Consolidation, Performance & Stability Hardening (English)
> Eliminates main-thread OCR SHA-256 stalls and 280ms single-process maintenance polling, finishes three-way config separation and SQLite Schema v4 consolidation, streamlines the dual-process host boundary, Settings center, History panel, shell state machine, and platform trait contracts, and resolves multiple UX, security, logging, tray, and macOS issues.

- **Performance & Idle Power**: Introduces background-verified, cached `OcrRuntimeRegistry` to remove per-frame disk scans and SHA-256 hashing from rendering (plus non-Windows installer gating fix and atomic rollback reinstall); replaces the 280ms single-process polling loop with deadline- and event-driven wakeups and fixes OTP scans when only tagged OTP rows remain; offloads `.cbx` export/import, Ditto migration, prune/VACUUM, offline OCR extraction, and vault `Argon2id` passphrase changes off the UI thread under a modal guard.
- **Architecture & Storage Consolidation**: Splits `AppConfig` into `PortablePreferences`, `LocalMachineConfig`, and standalone `window-state.toml` (removing legacy `UiFontScale`); migrates SQLite losslessly to Schema v4 centered on `item_formats` and upgrades `.cbx` v2 archives (preserving large rich-text formats, tags, and derived text), dropping legacy v0.7 migration code and read-time masking patches; unifies atomic file writes with Windows retries; splits `HistoryStore` into 4 aggregate repo views, removes `ClipboardService`, adds declarative `MutationEffects`, deduplicates Base64/WebDAV orchestration, splits `lan_drop` with an external HTML asset, and replaces the 19-field vault callback bag with a single `VaultAction` enum and session sync hooks.
- **Unified Host, Live Shell Machine & Platform ISP**: Extracts a zero-GUI `host/` module, removes the synthetic `mod runtime` shim in `daemon_main`, unifies `HostClient` (`Direct` / `PipeRpc`), splits `updater_worker`, and restores previous hotkeys when dual-process rebinding conflicts; replaces unused `ShellFsm` / `ListSelectionState` dead code with a live `ShellMachine`, unified `WindowGeometryPipeline` guard, and mutually exclusive transient popup slot ownership (`TrayMenu`, `ContextMenu`, `ColorLoupe`); adds ISP optional extension traits (`WinVTakeover`, `DaemonPump`, `NativeCapsuleFactory`, `AtomicCurtainOps`) with honest defaults to trim Wayland stub boilerplate, and moves the X11 `INCR` state machine and tests into `cbx-platform-linux`.
- **Security & UX Fixes**: Prevents unsigned release bodies from overriding Ed25519-signed notes; lazy-loads WebDAV/E2EE secrets only when entering Storage & Backup and wipes password inputs on tab exit/close; unifies secret detection across ingest and preview redaction; fixes stale `group_editing_id`, `content_editing_id`, `custom_color_error`, and missing `ignore_title_input` IME tracking; replaces pointer-based preview signatures with content fingerprints, defers `LanDrop` sync out of `render()` with `Drop` port teardown, adds missing blind-drag click guards across 44 buttons, prunes dead UI primitives/icons, enlarges the tray icon and menu scaling, applies macOS Apple HIG icon padding, stabilizes macOS single-instance locking and retiring worker reaping, and hardens log filtering, burst rate limiting, and oversized log cleanup.

## [v0.8.17] - 2026-12-18

> 唤窗与单栏交互闭环修复、软件内结构化 Markdown 更新日志阅读器与 WebDAV 同步设置页 Bento 设计系统统一版本：主面板从隐藏态或边缘胶囊唤出时默认复位至顶部最新条目，彻底修复单栏工具箱点击「分组筛选与管理」无响应问题，并全面升级软件内更新日志富文本渲染与设置页视觉一致性。

### ✨ 软件内更新日志富文本阅读器与设置页设计规范对齐
- **结构化双语 Markdown 更新日志**：升级发版说明提取脚本与客户端解析器（`release_notes_md`），完整保留版本导语（`>`）、语义分类标题、分级/有序列表、`**加粗**`、`` `行内代码` `` 高亮、链接与 `#Issue` 引用，按当前软件语言自动筛选中英文内容并向下兼容旧版清单格式；将「关于与更新」摘要卡与全岛更新日志阅读器重构为无边框模块化 Bento 卡片流与悬挂缩进排版，支持点击摘要底部直接展开完整阅读器。
- **WebDAV 同步设置卡片对齐项目 Bento 规范**：移除同步设置中的嵌套灰底容器、手绘分割线与不统一字号，将「自动同步节奏」与「唤出主面板时自动拉取」拆分为同级无边框 Bento 卡片与全宽三等分凹槽分段轨道，统一标题字阶（`SettingsTypography`）、27px 控件高度与等宽三按钮视觉层级，与下方 `.cbx` 归档及全设置页严格对齐。

### 🐛 唤窗默认归顶与单栏分组筛选修复
- **唤出主面板默认复位至顶部最新条目**：主面板从隐藏态或边缘胶囊待机态重新唤出时，同步将列表滚动位置、选中条目、右侧预览与分页限额复位至顶部最新第 0 条，并激活 6px 静止鼠标死区守卫防止静止指针抢焦；保留当前搜索词，同时在常显/置顶实时刷新、双栏批量多选与行内编辑期间维持原有锚点与滚动位置。
- **修复单栏模式「分组筛选与管理」无响应并统一快捷键**：解除分组筛选弹窗对单栏视图的历史渲染屏蔽并校准单栏安全定位（300px 视口零裁切），统一 `Ctrl/Cmd+K` 在单栏与双栏均打开分组筛选与管理弹窗；单栏激活分组筛选后点击底栏分组状态条可直接重开面板切换或管理分组。

### 🙏 社区致谢
- 感谢 Linux.do 社区用户（含 `@coffeeha` 等）反馈唤窗列表定位与单栏分组管理入口问题，推动本次交互修复与界面打磨。

---

### ✨ Rich In-App Markdown Release Notes, Bento Sync Settings Alignment & Slim/Summon UX Fixes (English)
> Resets the history list to the top latest entry whenever waking from hidden or mini-capsule standby, fixes the unresponsive slim-mode Group Filter & Manage toolbox entry, upgrades in-app release notes to localized rich Markdown Bento cards, and aligns the WebDAV sync settings layout with the workspace Bento design system.

- **Localized Rich Markdown Release Notes Reader**: Preserves structured bilingual Markdown (`>` summary quotes, section headings, nested/ordered lists, `**bold**`, `` `inline code` ``, links, and `#issue` refs) in signed release manifests and fallback bodies; introduces `release_notes_md` to filter notes by active `Locale` (with backward compatibility for legacy flat manifests) and renders modular zero-border Bento cards with hanging indents, GPUI `StyledText` spans, and clickable summary expansion.
- **Bento Design System Alignment for WebDAV Sync Settings**: Replaces the nested recessed box, hand-drawn 1px divider, and custom `10.2px` buttons with flush sibling zero-border Bento cards (credentials card, full-width 3-segment cadence track, and standard `bento_switch_card` pull-on-summon toggle), unifying `SettingsTypography`, 27px control heights, and balanced 3-column action buttons.
- **Auto-Reset History List to Top on Panel Summon**: Resets scroll offset, active selection, preview payload, and expanded pagination back to row 0 (`INITIAL_FETCH_LIMIT`) when waking from hidden or mini-capsule standby, arming the 6px stationary-cursor deadzone guard while preserving active search queries, live-visible anchors, batch multi-select, and inline editing.
- **Slim-Mode Group Filter Popover & Unified `Ctrl/Cmd+K` Shortcut**: Removes the legacy `slim_visual` render block on the group filter popover with slim-safe geometry, unifies `ShortcutAction::ToggleGroupFilter` across slim and dual-pane modes, and lets clicking the active group footer pill reopen the group popover.

## [v0.8.16] - 2026-12-18

> E2EE WebDAV 同步引擎 10× 瘦身与主界面极简主动同步入口版本（#57 深度根治）：彻底消除稳态重复 `Argon2id`（64 MiB/次）与 10 次串行无缓存 HTTP 开销，将空闲探测压缩至单次 1-RTT `PROPFIND`、未开启同步唤醒降至 0 次/小时，并在主面板双栏顶栏与单栏工具箱落地零侵入式一键双向同步与状态联动（100% 兼容现有 `v1` 远端仓库，零新增依赖）。

### ⚡ 密码学与网络 10× 瘦身（零重复 Argon2id · 1-RTT 探测 · 方向解耦）
- **零重复 `Argon2id` 密钥缓存**：以 `SHA-256(passphrase) + repo_salt_hex` 绑定缓存已验证的 `Zeroizing<E2eeMasterKey>`；单进程常驻于 `CoreEngineActor` 受锁会话（修改 URL/目录/口令或关闭同步时立即清零），双进程密封复用于系统凭据库/加密凭据文件中的 `StoredSyncCredentials`，`--sync-webdav-once` 冷启直接复用、彻底消灭 64 MiB 内存与 CPU 尖峰；遇 `repo_salt` 变更、`AuthenticationFailed` 或远端仓库清空时自动失效并回退完整校验。
- **轻量持久化缓存与连接复用**：在 `<data_dir>/webdav_sync_cache.json`（按 `endpoint + remote_dir` 哈希绑定，零明文剪贴板或凭据）持久化目录、盐值、本机 manifest 与远端节点指纹；稳态跳过 `4 × MKCOL`、`repo_meta.json`、`key_check.cxs`、`manifest.cxs` 与 `nodes/<local>.cxs`（`PUT` 遇 `404/409` 自动回退重建目录）；单进程长命复用 `WebDavTransport`（Keep-Alive 连接池与系统 CA 根证书）。
- **1-RTT 单请求变更探测与 `429` 限流退避**：新增 `SyncDirection::{Bidirectional, PushOnly, PullOnly}`，写后防抖仅执行 `PushOnly`（0 次 `PROPFIND`、0 次 peer `GET`）；将 `PROPFIND Depth: 1 nodes/` 升级为同时请求 `ETag` / `Last-Modified` / `Content-Length` 并结合 `If-None-Match`（`304` 直接跳过，无指纹服务器自动平滑回退）；统一识别 HTTP `429 / 503` 并解析 `Retry-After` 触发精准退避；新增 `BlobStorePort::exists` 替换 Pull 阶段整块读盘检查。

### 🔋 三档调度重塑、零空转睡眠与跨进程安全
- **三档调度模型（100% 兼容旧配置）**：重塑为「仅手动/唤窗（`OnDemand`，自动兼容旧 `balanced`：0 后台定时，仅唤窗/手动同步）」「智能省电（默认 `PowerSaver`：复制 5 秒后轻推 · 唤窗 1-RTT 极速拉取 · 每 10 分钟保底）」「实时协作（`Realtime`：复制 2 秒后轻推 · 唤窗 3 秒冷却拉取 · 每 30 秒保底）」。
- **彻底消灭 1 秒空转轮询**：单进程后台同步线程改为由 `CoreEngine` 写入事件驱动并按 `next_due_in` 精确睡眠，未开启同步或 `OnDemand` 空闲时彻底实现 **0 唤醒/小时**；凭据按需缓存于 `Zeroizing` 内存，静默无变更同步不唤醒已隐藏窗口。
- **跨进程 RAII 锁与双进程热重开**：单/双进程共享 `<data_dir>/webdav_sync.lock` 排他 RAII 文件锁（`Drop` 显式 `unlock()`），防止后台 `--sync-webdav-once` 与手动同步并发踩踏；Linux/macOS 薄守护进程在热重开已有 UI Worker 时同步触发唤窗拉取，同时保持守护进程零 TLS/零 GPU 体积不变。

### 🧭 主界面极简主动同步入口与状态联动
- **未启用 WebDAV 时 0 像素变化**：未开启或未配置同步地址时，主面板与工具箱保持完全干净不变。
- **双栏顶栏微状态与单栏工具箱入口**：双栏模式在 `● 监听中` 右侧紧邻渲染极简可点击同步微状态（正常态轻刷新图标、同步中 `同步中…`、异常/限流红/琥珀点），悬停 280ms 弹出摘要与报错详情，单击立即跳过冷却双向同步（右侧 4 枚固定图标对称性 0 破坏）；单栏模式在工具箱弹窗内紧邻「局域网秒传」新增「立即同步（WebDAV）」行与状态微胶囊，同步异常时工具箱按钮亮起提示点；全应用共享统一防重入 `trigger_manual_webdav_sync()` 与双语国际化文案。

### 🙏 社区致谢
- 感谢 `@SHENRUN622` 在 Issue `#57` 中持续提供真实跨端同步体验反馈与改进建议，推动本次 E2EE WebDAV 同步链路彻底重构升级。

---

### ⚡ 10× Leaner E2EE WebDAV Sync Engine & Minimal Main-Panel Sync Entry (English)
> Eliminates redundant steady-state `Argon2id` derivations (64 MiB/run) and 10-RTT uncached HTTP chatter (#57), cuts idle checks to a single 1-RTT `PROPFIND`, drops disabled/on-demand background wakeups to 0/hour, and adds a zero-clutter active sync entry in both dual-pane chrome and the slim toolbox popover (100% compatible with existing `v1` repositories, zero new dependencies).

- **Zero-Repeat `Argon2id` & Persistent Cache Reuse**: Caches verified `Zeroizing<E2eeMasterKey>` bound to `SHA-256(passphrase) + repo_salt_hex` inside `CoreEngineActor` (single-process, cleared immediately on config/credential change or disable) and sealed `StoredSyncCredentials` (dual-process `--sync-webdav-once`), automatically invalidating on `repo_salt` change, `AuthenticationFailed`, or remote wipe; persists non-sensitive endpoint-scoped metadata in `<data_dir>/webdav_sync_cache.json` to skip `4 × MKCOL`, `repo_meta.json`, `key_check.cxs`, `manifest.cxs`, and local node `GET`s (with automatic `404/409` `MKCOL` fallback), while reusing long-lived `WebDavTransport` connection pools and platform CA roots in single-process mode.
- **1-RTT Change Probes, Direction Decoupling & `429` Backoff**: Adds `SyncDirection::{Bidirectional, PushOnly, PullOnly}` so write-debounced uploads run `PushOnly` (0 `PROPFIND`, 0 peer `GET`); upgrades `PROPFIND Depth: 1 nodes/` to request `ETag`/`Last-Modified`/`Content-Length` with conditional `If-None-Match` (`304` skip, graceful fallback when servers omit metadata); parses HTTP `429/503` `Retry-After` into `SyncError::RateLimited`; replaces full-payload pull existence reads with zero-disk-read `BlobStorePort::exists`.
- **3-Tier Decoupled Cadence, Zero-Poll Sleep & Cross-Process Locking**: Reshapes `WebDavSyncCadence` into `OnDemand` (`alias = "balanced"`, 0 background timers), `PowerSaver` (default: 5s `PushOnly`, 5s summon pull, 10m fallback), and `Realtime` (2s `PushOnly`, 3s summon pull, 30s fallback); removes the 1s polling loop in `updater_worker.rs` in favor of `CoreEngine` `LocalMutation` wakeups and exact `next_due_in` sleeps (0 wakeups/hour when disabled/idle); adds an exclusive `<data_dir>/webdav_sync.lock` RAII lock with explicit `unlock()` on drop; triggers summon pull on daemon hot-reopen (`ForwardToActive`) while keeping `clipboardx-daemon` TLS-free.
- **Minimal Main-Panel Sync Entry**: Zero pixel changes when WebDAV is disabled; dual-pane `status_left` displays a subtle clickable sync status pill next to the listening indicator with a 280ms hover tooltip and intact 4-icon right-side symmetry; slim mode adds a `Sync Now (WebDAV)` row with relative-age/status badge next to LAN Quick Drop in the toolbox popover (plus an error dot on the toolbox button when failing); all surfaces share a unified, re-entrancy-guarded `trigger_manual_webdav_sync()`.

## [v0.8.15] - 2026-12-18

> Linux GNOME Wayland 零切 X11 伴生桥接、E2EE WebDAV 全异步非阻塞实时同步升级与局域网秒传/界面体验精修版本：原生交付 GNOME Shell 45–49 轻量伴生扩展与 Portal Clipboard 保底，整合 Wayland `SCM_RIGHTS` FD 队列严格对齐修复（#55），彻底重构 WebDAV 同步为三阶段非阻塞流水线（#56）并引入三档同步节奏、唤窗冷却拉取与跨进程状态摘要（#57），同步落地局域网秒传页强化（#54）与设置页 WCAG 对比度统一（#53）。

### 🔄 E2EE WebDAV 全异步非阻塞三阶段同步与实时性升级（#56, #57）
- **彻底告别点击同步/测试连接卡死界面（#56）**：将 `cbx-sync` 重构为 `prepare_local_snapshot` → `execute_network_stage` → `commit_remote_stage` 三阶段流水线，Argon2id 密钥派生、加解密、WebDAV 网络往返与 CAS Blob 校验落盘完全移出单线程 `CoreEngine`，同时将 `test_webdav_connection` 脱离 `CoreEngineActor::exec`；通过独立 `sync_mutex` 串行化并发请求并按快照水位推进，确保同步期间本地新复制条目零阻塞、零丢失。
- **三档自动同步节奏、唤出主面板异步拉取与跨进程状态摘要（#57）**：新增 `PowerSaver`（省电：45s/5m）、`Balanced`（均衡：10s/60s）与 `Realtime`（高频跨端：3s/20s）三档同步节奏预设；支持唤出主面板时按冷却间隔异步拉取远端新内容（单进程与零 GPU 薄守护双进程均已闭环）；新增脱敏持久化状态文件 `webdav_sync_status.json` 与设置页精确进行中横幅（区分保存凭据 / 测试连接 / 双向同步）及「上次同步状态」实时摘要条。

### 🐧 Linux GNOME Wayland 伴生桥接扩展、Portal 保底与 FD 队列对齐加固（#55）
- **GNOME Wayland 免切 X11 完整体验**：内置自包含 GNOME Shell 45–49 ESM 伴生桥接扩展（`clipboardx-bridge@gxszone.github.io`），通过本地会话 D-Bus 提供 0Hz 事件驱动的后台剪贴板监听与前台应用识别（零顶栏远程控制图标）；支持在「设置 → 关于」一键安装/更新/重检及 `--install-gnome-extension` / `--diagnose` 命令行诊断，并补充 `xdg-desktop-portal` Clipboard 保底链路。
- **Wayland 原生 data-control `SCM_RIGHTS` FD 1:1 严格对齐（#55）**：追踪活跃 selection source 生命周期直至收到 `wl_display.delete_id`，确保所有已取消/过期 source 滞留内核缓冲的迟到 `send` 事件 100% 弹出并关闭附带 FD，杜绝 FD 错位与目标应用粘贴卡死；升级 `serve_source_send_fd` 为非阻塞快路径 + 有界异步写管防队头阻塞，并加固 `recvmsg` 控制缓冲与断连处理。

### 📡 局域网扫码秒传（Quick Drop）增强与设置页可读性统一（#53, #54）
- **局域网扫码秒传页面交互升级（#54）**：局域网临时秒传门户新增一键粘贴剪贴板图片/文本、文件拖拽上传、多任务串行队列与实时状态反馈及完整中英双语界面。
- **设置页排版阶梯与 WCAG 对比度精修（#53）**：统一设置页各分组标题/正文/副标题字阶与字重，提升浅色与深色主题下辅助说明文字对比度至 WCAG 可读标准。

### 🙏 社区致谢
- 感谢 `@DabengBa` 提交 PR `#55` 修复 Wayland 原生 data-control `SCM_RIGHTS` FD 队列错位与粘贴阻塞问题。
- 感谢 `@SHENRUN622` 提交 Issue `#56` 与 `#57`，精准定位 WebDAV 同步卡死根因并提出跨端实时同步改进方案。
- 感谢参与反馈设置页字体对比度（`#53`）、局域网秒传（`#54`）及 Ubuntu 新版 GNOME Wayland 兼容性的各位社区用户。

---

### 🔄 Non-Blocking 3-Stage E2EE WebDAV Sync, GNOME Wayland Companion Bridge, Wayland FD Hardening & UX Polish (English)
> Delivers a zero-X11 GNOME Shell 45–49 companion bridge extension with Portal Clipboard fallback, integrates strict Wayland `SCM_RIGHTS` FD alignment (#55), refactors WebDAV sync into a non-blocking 3-stage pipeline (#56) with selectable cadence presets, cooldown-gated summon pull, and cross-process status persistence (#57), plus Quick Drop portal enhancements (#54) and WCAG settings contrast polish (#53).

- **Non-Blocking 3-Stage WebDAV Sync & Multi-Device Responsiveness (#56, #57)**: Refactors `cbx-sync` into `prepare_local_snapshot -> execute_network_stage -> commit_remote_stage` and moves `test_webdav_connection` off `CoreEngineActor::exec`, eliminating UI freezes during slow network I/O while preserving local copies captured mid-sync; adds `PowerSaver` / `Balanced` / `Realtime` sync cadences, cooldown-gated async pull on panel summon (both single-process and thin-daemon modes), sanitized `webdav_sync_status.json` persistence, distinct in-progress banners, and a live last-sync summary row.
- **GNOME Wayland Companion Bridge, Portal Fallback & Wayland FD Alignment (#55)**: Bundles an event-driven GNOME Shell 45–49 ESM companion extension (`clipboardx-bridge@gxszone.github.io`) with one-click Settings install/update/recheck, `--install-gnome-extension`, `--diagnose` reporting, and `xdg-desktop-portal` Clipboard fallback; integrates and hardens PR `#55` (`@DabengBa`) to track live source IDs until `wl_display.delete_id`, pair `SCM_RIGHTS` FDs 1:1 with send frames, and serve slow readers via bounded async pipe writers without head-of-line blocking.
- **LAN Quick Drop Portal & Settings Typography Contrast (#53, #54)**: Enhances the ephemeral LAN Quick Drop web portal with clipboard paste, drag-and-drop upload, serialized upload queueing, and bilingual UI; unifies settings typography scale and raises subtitle contrast to WCAG standards across light and dark themes.

## [v0.8.14] - 2026-12-17

> 全面统一设计系统 Token、双栏/单栏操作体验精简与窗口级零抖动交互根治版本：落地统一字阶/圆角/图标设计规范、四档全等高响应式右栏操作底栏、固定双槽位零抖动右键清洗二级菜单、超长 URL 预览自动换行，并从底层架构彻底根治冷启动双栏首帧过窄与拖动边框缩放误触发巨型白胶囊问题。

### 🎨 统一设计系统 Token、顶栏降噪与列表/预览视觉精修
- **参数级设计系统与架构公理守卫**：在 `cbx-model` 与 `cbx-ui-primitives` 中统一字号/行高/字重阶梯、圆角体系、无边框卡片层次与精调细线 SVG 图标，新增 `design_system` 架构公理持续锁定视觉令牌一致性。
- **顶栏减负、搜索栏对齐与列表信息层级优化**：精简单栏顶栏只保留高频核心控制并将「设置」移至双栏顶栏，工具聚合收敛至统一「工具箱」弹窗；双栏搜索栏与左侧列表栏严格等宽对齐；优化列表次行信息排布（来源应用紧跟相对时间流式追加）与右侧快捷键/快捷操作留白；修复右侧预览与悬停预览卡片中超长无空格 URL 横向溢出裁切操作栏的问题。

### ⚡ 四档等高响应式右栏 Action Dock 与无溢出文本清洗卡片
- **全宽到极窄四档等高自适应底栏**：将右栏底部操作栏拆分为独立宽度预算引擎（`action_dock.rs`），四档响应统一采用单一 `control_height`（`26px` / `24px` / `22px`），彻底消除窄栏下「粘贴」主按钮比同行图标高 `2px` 的视觉阶梯，并全宽保留 `[贴图][置顶][收藏][分组][编辑][删除]` 全部直达动作（取消遮挡预览区的溢出「更多」弹窗与冗余的双栏右键菜单）。
- **14 项文本清洗与转换浮窗防裁切**：双栏点击清洗入口弹出共享 14 项清洗与命名转换卡片，按实时窗口与右栏宽度双向夹紧并自动浮于操作底栏上方 `10px`，杜绝右侧溢出与压盖底栏。

### 🪟 单栏右键菜单扁平化与固定双槽位零抖动二级清洗弹窗
- **扁平单行右键菜单与 0ms 悬停即收**：去除单栏右键菜单中与列表行重复的「置顶/收藏」磁贴，全员改为清爽横向单行条目；鼠标从右键菜单滑向列表其他条目时 0ms 即时收起并切换。
- **固定双槽位透明画布 + 精确动态点击穿透**：在 Windows / macOS 自定义阴影平台上，带文本清洗能力的右键弹窗打开时一次性预分配联合透明画布并将主菜单绝对坐标焊死在目标屏幕位置；Hover「清洗与转换」向外侧远离主面板展开二级清洗卡片时 **0 次 `window.resize`、0 次 `SetWindowPos`、0 帧闪跳**，通过 Windows `WM_NCHITTEST -> HTTRANSPARENT` 与 macOS 动态命中矩形透传未展开透明槽位，彻底根治二级菜单展开时主菜单跳动、右侧键帽裁切及与主面板间距拉宽问题。

### 🛡️ 冷启动双栏首帧尺寸保护与窗口边框缩放免疫胶囊折叠
- **冷启动双栏首帧 100% 精确到位**：将主窗口几何放置令牌（`window_bounds_gen`）与焦点/置顶令牌（`window_focus_gen`）彻底解耦，防止 `TopmostOnly` / `Activate` 取消在途冷启动几何设置；加固 Windows 非激活冷启动无标题栏 `WS_POPUP` 窗口发现过滤器（精准排除 `WS_OVERLAPPED` 生命周期宿主与 `0×0` 热键泵窗），在 `ShowWindow` 后自动复检宽高偏差（`> 4px` 立即二次校正）并动态保护双栏最小宽度。
- **彻底隔离 OS 边框缩放与胶囊折叠**：在 Win32 `WNDPROC` 中成对追踪 `WM_ENTERSIZEMOVE` / `WM_EXITSIZEMOVE`，并在缩放手柄按下、悬停折叠定时器、失焦轮询与胶囊动画交接全链路接入 `is_main_window_user_resizing()` 免疫保护，叠加渲染层超大 `MiniCapsuleIdle` 自愈守卫，彻底根治持续拖拉右边缘时面板消失变成巨型白胶囊的缺陷。

---

### 🎨 Unified Design Tokens, Responsive Equal-Height Dock, Zero-Jitter Cascading Menu & Resize/Startup Hardening (English)
> Standardizes visual tokens and icon weights, introduces a 4-tier equal-height responsive Action Dock, eliminates jitter/clipping in cascading text-clean menus via a fixed dual-slot transparent canvas, wraps long URLs cleanly, and enforces cold-start geometry and border-resize invariants.

- **Unified Design System Tokens, Top-Bar De-cluttering & Long URL Wrapping**: Standardizes typography, radii, elevation, and refined SVG icon strokes guarded by a new `design_system` architecture axiom; streamlines the top bar (moving Settings into the dual-pane header and grouping utilities into a unified toolbox popover), aligns dual-pane search width with the list column, refines row secondary metadata with inline relative timestamps, and wraps unbroken long URLs cleanly in both right-pane and hover preview cards.
- **4-Tier Equal-Height Responsive Action Dock & Clamped Text-Clean Popover**: Extracts a width-budgeted Action Dock (`action_dock.rs`) sharing a single `control_height` (`26px` / `24px` / `22px`) across the primary Paste button and every sibling icon button, keeps all actions reachable inline across narrow panes without overflow menus or redundant dual-pane right-click menus, and clamps the 14-action text-cleaning popover cleanly inside window bounds above the dock.
- **Flat Slim Context Menu & Zero-Jitter Fixed Dual-Slot Cascading Submenu**: Flattens slim-mode right-click menus to uniform single-row items without duplicating inline pin/favorite tiles and dismisses immediately on hovering another row; pre-allocates a fixed dual-slot transparent canvas on custom-shadow hosts (Windows & macOS) with absolute card coordinates and dynamic `WM_NCHITTEST -> HTTRANSPARENT` / hit-rect passthrough so hovering "Clean & Transform" expands outward away from the main panel with zero window resizes, zero moves, zero right-edge clipping, and constant 6px panel spacing.
- **Cold-Start Dual-Pane Geometry & OS Border-Resize Invariants**: Decouples `window_bounds_gen` and `window_focus_gen` so focus/topmost updates never cancel cold-start placement, hardens hidden borderless `WS_POPUP` discovery on Windows, reconciles post-show width/height drift (`> 4px`), and scales the dual-pane minimum width with `effective_slim_width`; tracks Win32 `WM_ENTERSIZEMOVE`/`WM_EXITSIZEMOVE` across all hover/blur/morph collapse paths and adds an oversized `MiniCapsuleIdle` render self-healing guard so edge resizing can never collapse into a stretched giant capsule.

## [v0.8.13] - 2026-12-16

> 全仓安全底线收口、双进程闭环与展示层架构升级版本：统一单一 MIT 开源许可、默认开启开箱隐私防线、落地两层可插拔展示层动态 Span 级脱敏与内联分组管理，彻底根治三端 FFI/安全/自更新/E2EE 同步/双进程热键与预览缓存重置等核心问题。

### 🔐 隐私默认开启、两层可插拔动态脱敏与全窗口防录屏（#47）
- **开箱即用隐私安全与单一 MIT 许可**：默认开启敏感剪贴板标记拦截、无痕浏览跳过与高危密钥过滤；全仓统一为单一 `MIT` 开源协议消除许可证歧义；加固 `.cbx` 归档格式（v2 AEAD 认证外层元数据、导入自动剥离本机外部编辑器命令与高危安全策略、未设口令导出绝不写入保险箱明文）。
- **两层可插拔展示层动态 Span 级脱敏（#47 思路吸收与架构升级）**：彻底将脱敏从 SQLite 持久化层解耦——入库与编辑永远存储干净摘要，旧库曾固化的 `masked_preview` 在读路径零迁移按需无损还原；内置零依赖、0ms 纯离线 Layer 1（`DeterministicSpanDetector`）实时对整段与段落内嵌密钥、PEM 私钥、Bearer Token、密钥赋值、高熵秘密以及经校验的银行卡（Luhn）/身份证（GB 11643）/手机号执行保留前后缀的局部打码，同步防护搜索命中副标题 `match_snippet` 防泄密，并在右侧预览支持多行局部打码滚动查看；同步预留 `SensitiveDetector`（Layer 2）接口供未来独立沙箱子进程插件（如自然语言 PII 模型）零侵入叠加。
- **全辅助窗口防录屏与保险箱内存零化**：防录屏隐身（`hide_from_screen_capture`）全面覆盖主面板、悬停预览、桌面贴纸、右键菜单、托盘菜单与边缘胶囊；锁屏与取消编辑时彻底清空明文输入缓冲、撤销历史与池化预览残影。

### 🧩 内联分组管理、预览缓存契约与图片视口保活（#47, #48）
- **历史面板内联分组增删改**：分组弹窗原生支持新建、重命名（含实时重名冲突检测）与确认删除，并完整闭环跨设备 E2EE 分组同步与墓碑清理。
- **编译期穷举缓存契约与大图 1:1 缩放/平移保活（#48）**：在 `cbx-model` 引入穷举字段解构的 `ClipSummary::same_persisted_state` 彻底杜绝缓存失效漏判；将图片缩放与平移状态对象化为绑定 `(ClipItemId, content_hash)` 的 `ImageViewportState`，根治后台列表刷新重置大图 1:1 缩放与拖拽位置，同时统一单次锚定刷新与菜单关闭纯状态机（`cbx-shell-fsm/src/menu_policy.rs`）。
- **桌面贴纸与纹理回收闭环**：修复桌面贴纸点击 OCR 识别结果不回流、多屏跳回主屏、未跟随 `UiScale` 及 macOS 多贴纸属性互踩；面板收起时同步回收池化悬停窗口与编码 GIF 纹理，调低保留上限或 OTP 过期秒数立即触发裁剪。

### 🔄 双进程体验闭环与 E2EE / LAN 同步加固
- **macOS / Linux 双进程全功能闭环**：打通守护进程与 UI 子进程的全局顺序粘贴（`Cmd/Ctrl+Shift+G`）、紧凑切换、按住窥视（`SmartHybrid` / `HoldToPeek`）与“边复制边入队录制”同步；外部编辑器编辑期间锁定保护防止待机回收误杀，修复 Linux `xdg-open` 临时文件秒删竞态与含空格命令拆分；修复转交薄守护进程前提前丢弃更新启动守卫与单实例锁；补齐待机鼠标中键/侧键长按召唤、全局热键冲突回传、热驻留交接防吞键及胶囊/主面板坐标解耦。
- **WebDAV 自动同步与传输安全**：接入基于 `webdav_sync_enabled` 的后台自动同步调度与 `sync_device_name` 标识；强制 HTTPS-only 并禁用危险跨协议/私网重定向（防 SSRF）；修复同哈希合并漏发旧 `sync_uuid` 墓碑与恢复待清理条目漏同步问题；加固 LAN 扫码秒传断连错误处理与慢连接超时防护。

### 🛡️ 三端 FFI、自更新器、OCR 验签与工程门禁（#49）
- **三端平台层与自动填充隐私加固**：Windows 隔离 `waveOut` 堆缓冲消除栈 UAF、为 `SendInput` 打上自产注入标记消除卡键、加固热键重绑有序释放与无锁环形队列并发安全；macOS 为 `NSPasteboard` 补齐 ObjC 异常与并发锁隔离、原子写入隐私文件标记、修正 `BOOL` ABI 与隐藏态窗口空间策略，并消除薄守护 33 Hz 空转；Linux Wayland 将 `SCM_RIGHTS` FD 与协议帧严格绑定彻底杜绝跨应用写串管道，X11 隔离错误处理器并支持 XDND 大载荷 `INCR` 分片、修复非激活唤出抢焦点并消除无 OTP 时 5 秒空转；三端自动填充恢复原剪贴板时完整保留 `Confidential` 隐私标记。
- **自更新器与 OCR 插件供应链加固**：Ed25519 签名载荷扩展绑定 `channel` / `published_at` / `url` / `notes`；修复 Windows MSI 魔数校验防误覆盖主程序、Linux 双二进制部署自动降级手动更新、macOS `TeamIdentifier` 校验改为 Fail-Closed；OCR 插件启动运行前实时复核二进制完整性并收紧私有临时截图目录与冷启动清理。
- **CI、国际化与文档治理（#49）**：补齐 Linux `platform-probe.yml` 的 `clipboardx-daemon` 构建与 `xauth` 依赖；清零设置页硬编码双语文案、清理 185 个孤儿语言键并升级架构公理加入反向零孤儿键门禁；同步修正全部仓库、Issue 模板与子系统文档。

### 🙏 社区致谢
衷心感谢 `@ye4241` 在 PR `#47`、`#48`、`#49` 中关于 Linux CI 守护进程构建、列表刷新重置图片预览缓存根因定位、菜单状态机收口及展示层动态脱敏解耦思路的高质量发现与贡献！

---

### 🔐 Security Baselines, Layered Display-Time Redaction & Full Dual-Process Closure (English)
> Hardens privacy defaults, license compliance, cross-platform FFI/updater/OCR/sync boundaries, dual-process workflows, inline group CRUD, exhaustive preview cache validation, and layered display-time redaction.

- **Default-On Privacy Guards, Unified MIT License & `.cbx` Archive Hardening**: Enables confidential clipboard filtering, private-browsing exclusion, and high-confidence secret filtering by default; unifies the entire repository under a single `MIT` license; authenticates `.cbx` v2 manifest metadata inside AEAD AAD, strips host-specific external editor/security overrides on import, and blocks plaintext vault secret export without a passphrase.
- **Pluggable Layered Display-Time Span Redaction (#47)**: Decouples preview redaction from SQLite persistence—clean previews are persisted on ingest/edit while legacy baked `masked_preview` rows are transparently restored on read without mutating history. Built-in zero-dependency Layer 1 (`DeterministicSpanDetector`) masks secrets, PEM private keys, Bearer tokens, secret assignments, high-entropy tokens, and checksum-validated payment cards (Luhn), national IDs (GB 11643), and mobile numbers in-place with distinguishable prefix/suffix cues, protects search `match_snippet` subtitles against plaintext leaks, renders scrollable multiline partial redactions in the right preview pane, and exposes a pluggable `SensitiveDetector` (Layer 2) boundary for future out-of-process semantic guard plugins.
- **Full Screen-Capture Shielding & Vault Memory Scrubbing**: Extends `hide_from_screen_capture` to hover preview, pin stickers, context menus, tray menus, and floating capsules; scrubs plaintext input buffers, undo state, and pooled hover previews on lock or cancel.
- **Inline Group CRUD, Exhaustive Preview Cache Validation & Image Viewport Preservation (#47, #48)**: Adds inline group creation, rename conflict checking, and confirmed deletion with full E2EE tombstone sync; introduces compile-time exhaustive `ClipSummary::same_persisted_state` and `(ClipItemId, content_hash)`-bound `ImageViewportState` so background list refreshes never wipe 1:1 image zoom/pan; unifies tray/external context-menu dismissal policies into `cbx-shell-fsm::menu_policy`; fixes pin-sticker OCR reflow, multi-monitor/UiScale placement, and pooled hover/GIF texture eviction.
- **Dual-Process Feature Parity & E2EE / LAN Sync Hardening**: Wires sequential paste, compact toggle, hold-to-peek, queue recording, external-editor idle protection, standby mouse-hold triggers, hotkey conflict reporting, and separated capsule/panel coordinates across `clipboardx-daemon` and `--ui-worker`; adds background automatic WebDAV sync scheduling, strict HTTPS-only/no-SSRF redirect enforcement, tombstone propagation on hash merges, and bounded LAN quick-drop error/timeout handling.
- **3-OS FFI, Self-Updater, OCR & CI Hardening (#49)**: Fixes Windows WinMM `waveOut` UAF, `SendInput` tag injection, and hook ring races; isolates macOS `NSPasteboard` ObjC calls/concurrency and removes 33 Hz daemon spin; aligns Linux Wayland `SCM_RIGHTS` FDs with wire frames, adds X11 XDND `INCR` chunking and non-activating show, and preserves `Confidential` markers on autofill clipboard restore across all OSes; binds full manifest metadata in Ed25519 updater signatures, guards Windows MSI / Linux dual-binary / macOS `TeamIdentifier` upgrades, verifies OCR plugin integrity at runtime, completes Linux Platform Probe `clipboardx-daemon` + `xauth` builds, eliminates hardcoded settings copy + 185 orphan locale keys, and adds a reverse zero-orphan-key architecture axiom.
- **Community Credits**: Special thanks to `@ye4241` (#47, #48, #49) for the Linux Platform Probe daemon fix, preview cache invalidation root-cause & headless test coverage, menu close policy unification, and display-time redaction decoupling insights!

## [v0.8.12] - 2026-12-16

> 全面底层可靠性、安全与性能重构版本：面向 Windows、macOS、Linux 三端平台层、双进程保险箱与守护机制、存储/同步/OCR 核心引擎以及主面板高清渲染与键盘交互进行系统性根治与提速，并落地 21 项全仓架构公理与属性/反例测试防线。

### 🐧 Linux 原生 Wayland 协议、X11/Portal/EIS 加固与构建可复现性
- **纯 Rust Wayland `ext-data-control-v1` / `zwlr-data-control-v1` 剪贴板监听**：去除对外部 `wl-paste` 轮询的强依赖，原生实现异步事件流监听与零子进程读取，并补齐 XKB 布局感知的 libei/EIS 按键模拟、Portal 会话安全清理与 X11 窗口属性/焦点容错。
- **AppImage 构建可复现性加固**：固定 AppImage 运行时版本并严格校验打包依赖，持续维持 `ubuntu:22.04`（`GLIBC <= 2.35`）全发行版兼容基线。

### 🪟 Windows 无锁低级键盘钩子、剪贴板安全与静态 PE 发行门禁
- **全路径无锁 `WH_KEYBOARD_LL` 与多格式剪贴板加固**：消除低级键盘钩子回调中的潜在锁竞争，完善跨进程剪贴板重试、防回环与富文本/图像安全读取；重构 WinMM 音效租约独立隔离至 FFI 层。
- **静态 CRT 与 PE 导入表自动化验收**：在 CI 与发布流水线引入 `verify-pe-imports.py` 自动化校验并完善 NSIS 安装包升级清理逻辑，杜绝运行时 DLL 缺失与残留。

### 🍎 macOS 原子粘贴板、非 QWERTY 布局映射与双进程退出治理
- **原子多格式 `NSPasteboard` 写入与动态键位映射**：多格式写入单次声明类型并防状态竞态；模拟直贴按当前系统键盘布局动态反查键码，完整兼容 Dvorak / Colemak / AZERTY 等非 QWERTY 布局。
- **焦点切换与守护进程生命周期加固**：加固非激活浮动面板焦点交接、应用内更新跨进程协调及守护进程优雅终止机制，彻底消除僵尸子进程与退出竞态。

### ✨ 高清容器桶化预览、因果位移守卫与全端直打字体验
- **高分屏物理容器分档解码与全局缩放联动**：预览图片按容器实际物理尺寸分档解码（`512 / 768 / 1024 / 1536 / 2048 px`），消除双栏右栏硬编码高度裁切；悬停预览卡片与记忆窗口尺寸全面跟随全局 `UiScale` 等比联动。
- **因果位移守卫与全端列表直打字**：以 `6 pt/px` 因果指针位移死区取代固定魔数定时窗，消除键盘切行与悬停缩放时的误抢焦抖动；主面板与被动浮层共享统一 `Esc` 级联关闭逻辑，全端列表聚焦态支持 IME 安全的直接键入触发搜索；统一复制/粘贴/OCR/清洗/多选/拖拽使用频次统计，并为账号保险箱条目补齐 `Cmd/Ctrl+C` 与 `Cmd/Ctrl+Enter` 仅复制收起支持；深层「定位到时间线」超限时保留搜索上下文并弹出友好提示。

### 🔐 双进程保险箱安全、日志隔离与存储/同步/OCR 引擎提速
- **双进程保险箱超时锁与敏感内存零化**：严格落实跨进程自动锁定计时、IPC 凭据传输 `Zeroizing` 零化及安全退出清理；守护进程与 UI 进程分离每日日志文件并原子落盘，彻底避免多进程日志交错。
- **存储、E2EE 同步与 OCR 引擎全链路提速**：SQLite FTS5 更新触发器增加列变化守卫消除冗余写放大；保留清理升级为游标边界 + `500` 行微事务迭代收敛（兼顾防写锁饥饿与单次彻底收敛，并限制待清理缓冲池于 `256 MiB / 500` 条）；撤销恢复提速至 `O(1)`；WebDAV 同步切换为 HTTP `HEAD` 去重与 `If-None-Match: *` 原子初始化，并严格禁止一次性验证码（OTP）上传云端；局域网扫码秒传限制并发与解码边界；保留常驻热 OCR 插件工作进程并正确透传语言策略。
- **零隐式平台渗透与 21 项模块化架构门禁**：纯业务与 UI 层 100% 收口至 `PlatformCapabilities` 正交能力契约与 `SystemBackend` 抽象，全仓架构公理升级为带词法扫描器的模块化自动化门禁并覆盖全部历史缺陷的属性/反例测试。

---

### 🚀 Cross-Platform Reliability, Security, Performance & Architecture Hardening (English)
> A comprehensive platform, storage, sync, OCR, and UI hardening release across Windows, macOS, and Linux, backed by property/counterexample regression suites and 21 modular architecture axiom gates.

- **Linux Pure-Rust Wayland Data-Control, X11/Portal/EIS & Reproducible AppImage**: Implements native `ext-data-control-v1` / `zwlr-data-control-v1` clipboard watching without relying on `wl-paste` polling, adds XKB-aware EIS key injection and safer Portal/X11 session cleanup, and pins the AppImage runtime while keeping the `ubuntu:22.04` (`GLIBC <= 2.35`) compatibility baseline.
- **Windows Lock-Free Keyboard Hook, Clipboard Safety & PE/NSIS Gates**: Removes lock contention from `WH_KEYBOARD_LL` callbacks, hardens multi-format clipboard reads and WinMM audio leases, and enforces static-CRT / PE import verification (`verify-pe-imports.py`) plus cleaner NSIS packaging in CI and releases.
- **macOS Atomic Pasteboard, Layout-Aware Key Mapping & Clean Daemon Shutdown**: Makes multi-format `NSPasteboard` writes atomic, resolves synthetic paste keycodes dynamically for non-QWERTY layouts (Dvorak, Colemak, AZERTY, etc.), and hardens focus transitions, updater handoffs, and daemon termination.
- **High-DPI Bucketed Previews, Causal Hover Guards & Universal Type-to-Search**: Decodes preview images into DPR-aware physical size buckets (`512..2048 px`) with dynamic preview viewport sizing and full `UiScale` synchronization across hover cards and remembered window bounds; replaces fixed hover magic timers with `6 pt/px` causal pointer deadzones; unifies `Esc` cascade handling, IME-safe list type-to-search, usage accounting across all paste/drag paths, Vault copy-only shortcuts, and graceful deep-timeline jump notices.
- **Dual-Process Vault Security, Separated Atomic Logs & Storage/Sync/OCR Speedups**: Enforces dual-process vault idle lockouts and IPC `Zeroizing` buffers; splits daemon/UI daily logs with atomic record writes; guards SQLite FTS5 triggers against redundant updates, converges retention pruning via bounded 500-row keyset micro-transactions (`256 MiB / 500`-item pending-eviction cap), eliminates `O(N)` undo scans, switches WebDAV dedup to HTTP `HEAD` + `If-None-Match: *` while keeping ephemeral OTP codes strictly local-only, bounds LAN quick-drop image decoding/concurrency, preserves warm OCR plugin workers with language propagation, and enforces capability-driven zero-OS-branching business layers via 21 lexical-scanner architecture axioms.

## [v0.8.11] - 2026-12-15

> 汇总 `v0.8.11-beta.1 ~ beta.4` 及最新一轮渲染流畅度与内存深度优化，面向三端全面升级：macOS 切换默认零 Metal 纯 2D `IOSurface` 局部重绘引擎并压榨活跃/待机内存、Linux 切换 Ubuntu 22.04 容器基线（`GLIBC <= 2.35`）并加固 Wayland/X11 桌面集成、落地「定位到时间线」/来源窗口标题/`Cmd/Ctrl+Enter` 仅复制收起/顶栏悬停提示，并上线官方 macOS Homebrew Cask 与系统自适应模板托盘图标。

### ⚡ macOS 零 Metal 纯 2D `IOSurface` 局部重绘引擎与极致内存优化（#36）
- **默认零 Metal 纯 2D 渲染与精准脏区增量重绘**：macOS `ClipboardX-ui` 默认切换为共享纯 CPU 2D 软件光栅核心 `gpui-pre-swrast` + `IOSurface`/`CALayer` 零拷贝合成，彻底绕过 `MTLDevice`、Apple GPU 驱动与 `CAMetalLayer` 三重纹理（保留 `GPUI_MACOS_RENDERER=metal` 一键切回）；新增像素级等价的带边框实色矩形、圆角图片内部直写快路径及 `SceneDiff::{Unchanged, Partial(DirtyRect), Full}` 脏区增量重绘，2x Retina（`1520×984`）悬停行切局部重绘仅 **`~0.73 ms`**（约 17× 提速）、光标闪烁 **`~0.01 ms`**（约 1,250× 提速），无变化帧直接跳过且低频局部更新原地复用当前缓冲。
- **全链路活跃内存压榨、抑制 AutoFill 伴生进程与 20 秒无缝退回零 GPU 胶囊**：遮挡/隐藏瞬间清空 `CALayer.contents`、释放 `IOSurface` 池并将字形图集裁剪至 `256 KiB`；收起 200 ms 即时清理预览大图，温待机宽限由 `60 秒` 收紧至 **`20 秒`** 自动交接回原生零 GPU 小胶囊并退出 `ClipboardX-ui`（全系统仅剩约 **`7.2 MB`** 守护进程）；消除静态图片重复 PNG 编码、按屏幕 DPR 精准选边 Fit 预览（`480 / 640 / 768 px`，原图磁盘 100% 无损）并解码后主动还页；`Info.plist` 启用 `NSAutoFillRequiresTextContentTypeForOneTimeCodeOnMac` 抑制约 `11.7 MB` 的 `AutoFill (ClipboardX)` 伴生进程；守护进程剥离网络/TLS/同步依赖树、OCR 与配置写入懒启动并空闲退出、收紧 SQLite 缓存（实测 macOS 6×1600×1000 PNG 满载峰值从 `47 MB` 降至 **`~29.5 MB`（-37%）**，展开 **`~17–21 MB`**，`MALLOC_LARGE` 降低 **`52.7%`**）。

### 🐧 Linux 低版本 GLIBC 发行版兼容、Wayland 首登/零轮询与 X11 无边框加固（#39, #44, #45）
- **Linux `ubuntu:22.04` 容器基线构建与 `GLIBC <= 2.35` 强门禁（#44）**：Linux 正式发行包（AppImage / tar.gz）统一在 `ubuntu:22.04` 容器内构建并通过 ELF 符号上限门禁，原生兼容 Deepin 23、Debian 12、Ubuntu 22.04+ 等主流发行版。
- **Linux X11 无边框浮动主窗与 Wayland 首登/零轮询/存储 OCR 全面加固（#39, #45）**：X11 主面板改由 WM 原生托管无边框浮动窗体（`_NET_WM_STATE_SKIP_TASKBAR`/`SKIP_PAGER`/`ABOVE`），支持原生焦点切换与 8 方向平滑缩放并加固窗口/焦点探测；修复 KDE Wayland 首次登录热键 30 秒超时（刷新桌面数据库与 `kbuildsycoca` + Portal 注册短退避重试）；Unix 套接字监听在线时彻底跳过 16 Hz `wakeup.signal` 轮询并转为事件驱动动态休眠；保留上限启动/突发及时裁剪、升级 SQLite 部分稀疏索引并收紧 `PRAGMA wal_autocheckpoint` 至 `256` 页、无可用 OCR 引擎零读图零刷屏，并消除建窗占位字体 WARN 与退出期 `zbus` 拆流日志。

### 🧭 定位到时间线、轻量来源窗口标题与快捷交互升级（#12, #38）
- **「定位到时间线」、轻量来源窗口标题与单栏右键防误关（#12）**：搜索/筛选态按需提供「定位到时间线」（单栏外置右键菜单 / 双栏右栏顶部芯片），一键清空筛选、自动扩展深层历史窗口、居中高亮并防鼠标被动悬停覆盖，再次点击当前激活 Tab 平滑回顶；双栏右栏与单栏 Hover 预览新增清理后的轻量来源窗口标题（自动剔除无痕模式/敏感凭据/疑似密钥与云同步、全仓静态门禁保证日志零明文）；修复单栏外置右键弹窗弹出瞬间被焦点轮询误关。
- **`Cmd/Ctrl+Enter` 仅复制并收起、顶栏全图标 Tooltip 与 macOS 原生生态（#38, #40, #41, #42）**：新增 **`⌘Enter` / `Ctrl+Enter`** 仅复制并自动收起面板（保留 `Enter` 默认直贴、`Shift+Enter` 纯文本直贴、`Cmd/Ctrl+C` 仅复制保窗，支持搜索框聚焦与多选合并并同步快捷键速查表）；顶栏 9 个纯图标按钮全量补齐主题同步悬停 Tooltip；macOS 菜单栏切换系统自适应着色品牌剪影模板图标，并正式上线官方 Homebrew Cask（先执行 `brew tap gxszone/clipboardx https://github.com/GXSZone/ClipboardX.git`，再按需安装 `gxszone/clipboardx/clipboardx` 或 `gxszone/clipboardx/clipboardx@beta`）及发布后自动同步校验值。

### 🙏 社区致谢
衷心感谢 `@ye4241`（PR #40 / #41 / #42 与 macOS 真机实测）、`@SHENRUN622`（Issue #44 与 PR #45）、`@lhuanyun`（Issue #39 深度性能体检）、`@tonghejiao`（Issue #36 / #38）与 `@kadidalax`（Issue #12）的宝贵反馈与贡献！

---

### ⚡ macOS Zero-Metal Dirty-Rect 2D Renderer, Linux GLIBC 2.35 / Wayland / X11 Hardening & Productivity Upgrades (English)
> Consolidates `v0.8.11-beta.1 ~ beta.4` plus the latest rendering smoothness and memory optimization pass across macOS, Linux, Windows, and core UX.

- **macOS Zero-Metal 2D `IOSurface` Dirty-Rect Renderer (#36)**: Switches macOS `ClipboardX-ui` by default to the shared CPU 2D software rasterizer (`gpui-pre-swrast`) presenting BGRA `IOSurfaceRef` buffers zero-copy via `CALayer.contents`, bypassing `MTLDevice`, Apple GPU driver init, and triple `CAMetalLayer` drawables (`GPUI_MACOS_RENDERER=metal` stays available as an opt-in fallback); adds pixel-exact bordered solid-rect & rounded-image interior fast paths plus `SceneDiff::{Unchanged, Partial(DirtyRect), Full}` incremental redraws (`~0.73 ms` row-hover / `~0.01 ms` caret-blink at 2x Retina `1520×984`, skipping unchanged frames and reusing the visible surface in place on low-frequency partial updates).
- **Deep Active Memory Reduction, AutoFill Helper Suppression & 20s Zero-GPU Capsule Handoff (#36)**: Immediately clears `CALayer.contents`, drops the `IOSurface` pool, and trims the glyph atlas to `256 KiB` on occlusion/hide; evicts preview textures 200 ms after hide and shortens macOS warm standby from `60 s` to **`20 s`** before handing back to the zero-GPU native capsule (`~7.2 MB` daemon-only); removes static-image PNG re-encoding, chooses DPR-matched fit preview edges (`480 / 640 / 768 px`, lossless on-disk blobs), reclaims decoded heap pages, sets `NSAutoFillRequiresTextContentTypeForOneTimeCodeOnMac` to suppress the `~11.7 MB` `AutoFill (ClipboardX)` helper, strips network/TLS/sync crates from `clipboardx-daemon`, lazily spawns OCR/config writers with idle exit, and tightens SQLite caches (measured macOS 6×1600×1000 PNG peak `47 MB → ~29.5 MB`, active `~17–21 MB`, `MALLOC_LARGE` `-52.7%`).
- **Linux `ubuntu:22.04` Baseline Container Builds & `GLIBC <= 2.35` Gate (#44)**: Builds Linux release artifacts (AppImage / tar.gz) inside an `ubuntu:22.04` container verified against a `GLIBC <= 2.35` ELF symbol ceiling for Deepin 23, Debian 12, Ubuntu 22.04+, and newer distros.
- **Linux X11 WM-Managed Borderless Panel & Wayland/Daemon/Storage Hardening (#39, #45)**: Moves the X11 main panel to a WM-managed borderless floating window (`_NET_WM_STATE_SKIP_TASKBAR`/`SKIP_PAGER`/`ABOVE`) with hardened focus/window discovery and 8-edge resizing; fixes KDE Wayland first-login GlobalShortcuts timeouts via desktop cache refresh and bounded Portal retries; replaces 16 Hz `wakeup.signal` polling with event-driven daemon sleep; adds prompt retention pruning, partial sparse SQLite indexes, `256`-page WAL autocheckpoints, zero-overhead OCR gating, pre-seeded fonts, and scoped `zbus` shutdown log filtering.
- **Jump to Timeline, Lightweight Source Window Titles & Slim Context-Menu Fix (#12)**: Adds contextual **Jump to Timeline** in search/filter views (slim external right-click menu & dual-pane preview header) with deep-history expansion past `120` rows, passive-hover highlight protection, and scroll-to-top on active tab re-click; shows cleaned foreground source window titles in preview surfaces with full privacy guardrails (incognito/secret stripping, sync exclusion, static zero-log-leak gate); fixes slim external context-menu focus auto-dismissal.
- **`Cmd/Ctrl+Enter` Copy-Only & Dismiss, Topbar Tooltips, macOS Template Icon & Homebrew Cask (#38, #40, #41, #42)**: Adds `⌘Enter` / `Ctrl+Enter` copy-only & dismiss (including search-focused and multi-select flows), hover tooltips for all 9 topbar icon buttons, a system-tinted macOS menu bar brand silhouette template icon, and official `clipboardx` / `clipboardx@beta` Homebrew Casks with automated post-release checksum sync.
- **Community Credits**: Special thanks to `@ye4241` (#40, #41, #42 & real-hardware macOS profiling), `@SHENRUN622` (#44, #45), `@lhuanyun` (#39), `@tonghejiao` (#36, #38), and `@kadidalax` (#12)!

## [v0.8.11-beta.4] - 2026-12-15

> 包含 `v0.8.11-beta.1 ~ beta.3` 的全部更新（macOS 默认零 Metal 纯 2D `IOSurface` 渲染引擎、Linux Wayland 首登热键/零轮询/存储优化、`Cmd/Ctrl+Enter` 仅复制并收起与顶栏全图标悬停提示），并集中落地 Issue `#12` 的三项历史浏览/来源上下文/单栏右键体验升级，以及社区贡献的 macOS Homebrew Cask（含 Beta 通道）支持。

### 🧭 搜索/筛选结果一键「定位到时间线」（#12）
- **从搜索、标签、分组或分类结果直达原始时间上下文**：
  - **单栏模式**：仅在搜索/筛选态的外置右键菜单中按需出现「定位到时间线」项；
  - **双栏模式**：仅在搜索/筛选态的右侧详情顶部元信息区按需出现轻量「定位到时间线」按钮，平时默认全量时间线完全隐身零打扰；
  - 点击后自动清空搜索词与分组筛选、切回无过滤时间线（兼容「在全部中隐藏收藏」设置避免收藏项跳空）、针对超出默认 `120` 条的深层历史自动扩展加载窗口、居中滚动并选中高亮目标条目，同时归还焦点至列表以支持直接按 `↑/↓` 翻阅前后历史。

### 🪟 增强复制来源信息：轻量窗口标题展示（#12）
- **仅在右栏详情与单栏 Hover 预览展示，列表行空间零侵占**：
  - 复用三端既有轻量前景窗口标题（零 AppleScript / UI Automation 跨进程抓地址栏），自动清理控制/不可见字符与冗余应用/浏览器尾缀（如 `- Visual Studio Code`、`- Google Chrome`、`- 个人 - Microsoft Edge`），与来源应用名重复时自动省略；
  - 双栏右侧预览顶部元信息区与单栏 Hover 预览卡片按需以柔和次要行展示（右栏支持悬停查看完整精简标题）；
  - 严格守住隐私底线：无痕浏览器标题在采集出口即剥离、防肩窥脱敏凭据与含密钥标题自动抑制持久化/展示、云同步自动剥离本机窗口上下文，并新增全仓静态门禁保证 `tracing` 日志零输出窗口标题明文。

### 🛠️ 修复单栏外置右键菜单弹出瞬间自动消失（#12）
- 完善单栏外置右键弹窗与主面板的焦点协同、6px 间隙保护、外点宽限期及主窗 `Esc` 优先关闭逻辑，彻底消除弹出瞬间被焦点轮询误关的问题；同时维持“仅单栏用右键菜单、双栏由右栏操作”的清晰交互边界。

### 🍺 macOS Homebrew Cask 与 Beta 通道支持（PR #40 / #41，鸣谢 `@ye4241`）
- 新增官方 Homebrew Cask 配方，首次执行 `brew tap gxszone/clipboardx https://github.com/GXSZone/ClipboardX.git` 后，支持通过 `brew install --cask gxszone/clipboardx/clipboardx`（稳定版）与 `brew install --cask gxszone/clipboardx/clipboardx@beta`（测试版）安装、升级与清理，且发布流水线在发版后自动同步对应通道 Cask 与校验值；README 同步保留 `xattr -dr com.apple.quarantine` 备选命令。

---

### 🧭 Jump to Timeline, Lightweight Source Window Titles, Slim Context-Menu Fix & Homebrew Cask (English)
> Includes all changes from `v0.8.11-beta.1 ~ beta.3` (macOS default zero-Metal 2D `IOSurface` renderer, Linux Wayland/daemon/storage/OCR hardening, `Cmd/Ctrl+Enter` copy-only & dismiss, and topbar icon tooltips), plus three Issue `#12` UX improvements and community-contributed macOS Homebrew Cask support.

- **Jump to Timeline from Search & Filtered Views (#12)**:
  - Adds a contextual **Jump to Timeline** entry strictly while searching or filtering—inside the slim-mode external right-click menu and as a compact top-meta chip in the dual-pane right preview pane (completely hidden on the unfiltered timeline).
  - Clears active/pending search input and group filters, switches back to the target unfiltered timeline (respecting `hide_favorites_in_all`), computes the exact chronological index across hot/cold storage, expands the fetch window past `120` rows for deep history items, centers and selects the target clip, and returns keyboard focus to the list for immediate Up/Down context browsing.
- **Lightweight Source Window Title in Preview Surfaces (#12)**:
  - Reuses existing lightweight foreground window titles across Windows/macOS/Linux X11 (zero AppleScript/UI Automation address-bar scraping), strips BiDi/invisible characters and redundant trailing app/browser suffixes, suppresses pure app-name duplicates, and displays the cleaned title strictly in the dual-pane right preview header (with full-title hover tooltip) and slim hover preview card while keeping list rows untouched.
  - Enforces privacy guardrails: strips private-browsing window titles at capture time, suppresses titles on masked sensitive credentials and high-confidence secret titles, excludes local window context from E2EE sync, and enforces zero plaintext window titles in `tracing` logs via a static workspace test gate.
- **Slim External Context-Menu Stability Fix (#12)**:
  - Fixes slim-mode external right-click popups auto-dismissing immediately on focus polling across Windows/macOS/Linux with coordinated own-surface focus checks, 6px bridge hover grace, outside-click grace, and `Esc`-first dismissal, keeping dual-pane actions cleanly in the right preview pane.
- **macOS Homebrew Cask & Beta Channel (PR #40 / #41, thanks `@ye4241`)**:
  - Adds official `clipboardx` (stable) and `clipboardx@beta` (prerelease) Homebrew Casks with automated post-release Cask sync in `release.yml`, while keeping the `xattr` quarantine fallback documented in both READMEs.

## [v0.8.11-beta.3] - 2026-12-15

> 包含 `v0.8.11-beta.1`（macOS 默认零 Metal 纯 2D `IOSurface` 渲染引擎，#36）与 `v0.8.11-beta.2`（Linux KDE Wayland 首登热键、零轮询守护与存储/OCR 体检优化，#39），并新增全键盘「仅复制并收起」快捷键与顶栏全图标悬停提示。

### ⌨️ 新增 `Cmd+Enter` / `Ctrl+Enter` 仅复制并收起面板（#38）
- **新增「仅复制到剪贴板并自动收起面板」快捷键**：
  - macOS 使用 **`⌘Enter`**，Windows / Linux 使用 **`Ctrl+Enter`**，强制仅写入系统剪贴板（不触发模拟 `Cmd/Ctrl+V` 直贴），同时自动收起面板并将系统前台焦点归还给原应用（若开启了临时图钉置顶则保持面板打开）；
  - 支持在搜索框聚焦且输入筛选词时直接按下触发（自动同步刷新防抖搜索结果），亦支持多选批量模式合并纯文本仅复制并收起；
  - 完整保留 **`Enter`**（按设置默认直贴/复制并收起）、**`Shift+Enter`**（纯文本直贴）、**`Cmd/Ctrl+C`**（仅复制且保持面板打开）以及正文内联编辑态下 `Cmd/Ctrl+Enter` 优先保存编辑的既有行为；
  - **设置 → 快捷键** 速查表同步更新，并排对照展示 `Cmd/Ctrl+Enter` 与 `Cmd/Ctrl+C`。

### 💡 顶栏全部 9 个纯图标按钮补充悬停 Tooltip 提示
- **全量覆盖主面板顶栏图标按钮悬停名称与快捷键提示**：
  - 覆盖左上角图钉置顶（动态区分「固定窗口 / 取消固定窗口」）、顺序粘贴队列（动态显示录制态与待贴条数）、屏幕取色器、局域网扫码秒传、分组筛选（附 `⌘K` / `Ctrl+K`）、批量管理（动态区分进入/退出 `Esc`）、紧凑/双栏切换（附 `⌘\` / `Ctrl+\`）、设置（有新版本时自动提示）与收起面板（附 `Esc`）；
  - 采用与当前主题色板和 `UiScale` 同步的轻量悬浮气泡（280 ms 悬停触发），不占静息空间、不裁切且完全不干扰窗口盲拖与点击。

---

### ⌨️ `Cmd/Ctrl+Enter` Copy-Only & Dismiss + Topbar Icon Hover Tooltips (English)
> Includes the macOS default zero-Metal 2D `IOSurface` renderer from `v0.8.11-beta.1` (#36) and the Linux Wayland/daemon/storage/OCR hardening from `v0.8.11-beta.2` (#39), plus two keyboard and toolbar UX improvements.

- **`Cmd+Enter` / `Ctrl+Enter` Copy-Only & Dismiss (#38)**:
  - Adds `ShortcutAction::CopyOnlyAndDismiss` (`⌘Enter` on macOS, `Ctrl+Enter` on Windows/Linux) to copy the selected clip—or merged plain text in multi-select mode—to the clipboard without synthetic auto-paste, then dismiss the panel and restore OS foreground focus (respecting window-pin exemption).
  - Works directly while the search box is focused with a non-empty query (flushing pending debounced queries first), while preserving `Enter`/`Shift+Enter` paste, `Cmd/Ctrl+C` copy-only (keep panel open), and inline content-editor save priority.
  - Updates the Settings → Hotkeys cheat sheet to show `Cmd/Ctrl+Enter` alongside `Cmd/Ctrl+C`.
- **Hover Tooltips for All 9 Topbar Icon Buttons**:
  - Adds lightweight, theme-synced hover tooltips (280 ms dwell, with SSOT shortcut keycaps where applicable) to all 9 icon-only toolbar buttons: Brand/Window Pin, Sequential Paste Queue (showing recording/pending count), Screen Color Picker, LAN QR Quick Drop, Group Filter (`⌘K` / `Ctrl+K`), Batch Select (`Esc` to exit), Slim/Dual View Toggle (`⌘\` / `Ctrl+\`), Settings (highlighting available updates), and Hide Panel (`Esc`).

## [v0.8.11-beta.2] - 2026-12-15

> 包含 `v0.8.11-beta.1` 的 macOS 默认零 Metal 纯 2D `IOSurface` 渲染后端（#36），并落地 Linux / 守护进程 / 存储层与日志子系统的 5 项实测体检优化（#39）。

### ⚡ Linux Wayland 首登热键秒级可用与零空闲轮询（#39）
- **修复首次登录 KDE Wayland 热键 30 秒超时不可用**：
  - 首次创建或更新 `~/.local/share/applications/dev.clipboardx.ClipboardX.desktop` 后，静默执行带超时保护的 `update-desktop-database -q` 与 `kbuildsycoca6`/`kbuildsycoca5` 刷新桌面缓存；
  - 对 `org.freedesktop.host.portal.Registry.Register` 返回的瞬态 `App info not found` 增加有界短退避重试（`150 / 300 / 600 / 1000 ms`），`AlreadyRegistered` 视为幂等成功；新建 `.desktop` 后若 `CreateSession`/`BindShortcuts` 首次失败或超时，自动重建 D-Bus 连接短延迟重试一次。
- **彻底消除空闲期 16 Hz `wakeup.signal` 磁盘轮询与无效唤醒**：
  - 当 Linux 原生 Unix Domain Socket 单实例唤醒监听器在线时，守护进程与单进程模式完全跳过 `data_dir/wakeup.signal` 轮询，空闲 `openat ENOENT` 归零；
  - Linux KSNI 托盘与 Wayland Portal 全局热键接入事件推送回调，守护进程主循环由固定 `60 ms` 盲醒升级为按最近定时任务动态休眠（空闲最长直睡 `60 s`，热键与托盘 `< 1 ms` 实时唤醒），同时消除 `WorkerOwnedHotkeySubscription` 空闲期重复通道分配。

### 🚀 保留上限及时触发、写放大精简与零开销 OCR 门控（#39）
- **`max_items` 保留上限启动与突发写入及时收口**：
  - 新增 `RetentionPruneTracker`，启动 3 秒后立即执行首次存量裁剪，连续写入每满 32 条（间隔 `>= 2 s`）或修改保留配置时主动触发裁剪，不再干等 60 秒周期，空闲无 UI 进程时同步执行被动 `PRAGMA wal_checkpoint(PASSIVE)`。
- **SQLite 稀疏索引瘦身与 WAL 自动检查点收紧**：
  - 清理被 `idx_items_lifecycle_updated` 完全覆盖的旧 v1 冗余索引 `idx_items_pinned_updated`，并将 `idx_items_group_updated`、`idx_items_source`、`idx_items_last_pasted` 原地升级为部分稀疏索引（`WHERE ... IS NOT NULL`），全新入库路径跳过多余的 `DELETE FROM item_formats` 探测，显著降低普通纯文本入库脏页数与 WAL 写放大；
  - 将 `PRAGMA wal_autocheckpoint` 从默认 `1,000` 页（`~4.2 MiB`）收紧至 `256` 页（`~1 MiB`）。
- **无可用 OCR 引擎时零读图、零解码、零日志刷屏**：
  - 在截图入队前及 OCR 消费线程读图/PNG 解码前双层短路；Linux 未安装 OCR 插件等无可用引擎场景不再读取数据库图片、不再解码 PNG、不再发送无意义的 UI 刷新信号，提示日志降级为仅配置变更时记录一次 `debug`。

### 🧹 建窗字体探测与退出期日志消噪（#39）
- **消除每次建窗 `gpui-kit-font-that-is-not-installed` 占位字体查找与 WARN**：在 `gpui_kit::init` 之前向全局 `ComponentTheme` 预置显式 UI 与内嵌 `Fira Code` 等宽字体，彻底跳过缺失字体探测。
- **静默退出期第三方 `zbus` 拆流噪音**：默认日志过滤设为 `info,zbus::message_stream=error,zbus::connection=error`（完全尊重 `RUST_LOG` 覆盖与全部应用自身日志），消除退出关闭 D-Bus 连接时的 `Broken pipe` / `NameLost` 良性警告。

---

### ⚡ Linux Wayland First-Login Hotkeys, Zero-Polling Idle Loop & Storage/OCR Hardening (English)
> Includes the macOS default zero-Metal 2D `IOSurface` renderer from `v0.8.11-beta.1` (#36), plus 5 performance and desktop-integration fixes reported in #39.

- **KDE Wayland First-Login GlobalShortcuts Recovery (#39)**: Refreshes `update-desktop-database -q` and `kbuildsycoca6`/`kbuildsycoca5` with bounded timeouts after creating/updating the managed `.desktop` file, retries transient `App info not found` responses on `org.freedesktop.host.portal.Registry.Register` with short backoff (`150/300/600/1000 ms`), and performs one bounded D-Bus session retry if initial portal binding fails right after desktop entry creation.
- **Zero-Polling Event-Driven Idle Daemon (#39)**: Skips `data_dir/wakeup.signal` polling whenever the native Unix domain socket wakeup listener is active (0 idle `openat ENOENT` syscalls), adds event-push wake callbacks to Linux KSNI tray and Wayland Portal hotkeys so the daemon sleeps dynamically until the next timer deadline instead of waking at 16 Hz, and short-circuits idle `WorkerOwnedHotkeySubscription` polls.
- **Prompt Retention Pruning, Lower SQLite Write Amplification & Zero-Overhead OCR Gating (#39)**: Runs `prune_retention()` 3 s after startup, after burst writes (`>= 32` items, `>= 2 s` spacing), on config tightening, and on 60 s maintenance with idle passive WAL checkpoints; drops redundant v1 `idx_items_pinned_updated`, upgrades `idx_items_group_updated`/`idx_items_source`/`idx_items_last_pasted` to partial sparse indexes (`WHERE ... IS NOT NULL`), removes redundant `DELETE` on fresh `item_formats` inserts, tightens `PRAGMA wal_autocheckpoint` to `256` pages (`~1 MiB`), and short-circuits unavailable OCR engines before queueing or decoding images (no `INFO` spam).
- **Clean Startup & Shutdown Diagnostics (#39)**: Pre-seeds explicit UI and embedded `Fira Code` fonts before `gpui_kit::init` to eliminate per-window `gpui-kit-font-that-is-not-installed` lookups/warnings, and scopes default tracing filters to silence benign `zbus` teardown warnings (`zbus::message_stream=error,zbus::connection=error`) while preserving `RUST_LOG` overrides and all application logs.

## [v0.8.11-beta.1] - 2026-12-14

### ⚡ macOS 默认零 Metal 纯 2D `IOSurface` 渲染引擎（展开期内存大幅骤降，#36）
- **macOS GPUI 全面切换默认零 Metal 纯 2D 软件光栅后端（`IOSurface` + `CALayer`）**：
  - 将已验证成熟的纯 CPU 2D 软件光栅引擎与图集抽取为 Linux/macOS 共享核心 `gpui-pre-swrast`，支持任意行对齐步幅（`stride_pixels`）、macOS CoreText 线性单色字形混合（像素级对齐原 Metal 字重）及 `NativeViews` 透明洞切；
  - macOS 的 `ClipboardX-ui` 默认直接向 BGRA `IOSurfaceRef` 光栅绘制并零拷贝提交给 `CALayer.contents` 合成，**彻底跳过 `MTLDevice`、Apple AGX GPU 驱动、Metal 着色器管线与 `CAMetalLayer` 三重纹理的初始化**；
  - 新增主队列 GCD 定时与遮挡态 `IOSurfaceSetPurgeable(kIOSurfacePurgeableVolatile)` 回收（空闲 `100 ms` 回收多余缓冲、`2 s` 回收备用缓冲，窗口隐藏/遮挡瞬间全量标为可回收并在恢复显示被系统回收时自动触发重绘）；
  - 实测 macOS 虚拟机前景展开 `ClipboardX-ui` 仅 **`16 ~ 17 MB`**（`IOSurface` 展开仅 `2.4 MB`、遮挡瞬间回落 **`116 KB`**，`IOAccelerator = 0 B`），配合零 GPU 守护进程（`~7.4 MB`），有望将 Apple Silicon 真机展开活跃期内存从 `v0.8.10` 的 `99.6 MB`（专用 `234.1 MB`）大幅压低至约 **`25 ~ 40 MB`**；
  - 保留一键逃生舱：设置环境变量 **`GPUI_MACOS_RENDERER=metal`** 可随时切回原生 Metal 渲染后端以便真机 A/B 对比。

---

### ⚡ macOS Default Zero-Metal 2D `IOSurface` Renderer Preview (English)
- **Zero-Metal CPU 2D `IOSurface` + `CALayer` Default Renderer on macOS (#36)**:
  - Extracted the shared platform-independent CPU 2D rasterizer and sprite atlas (`gpui-pre-swrast`) used by both Linux and macOS, adding aligned row-stride support, linear CoreText glyph compositing matching `shaders.metal`, and `NativeViews` transparent cutout support.
  - macOS `ClipboardX-ui` now renders directly into BGRA `IOSurfaceRef` buffers presented zero-copy via `CALayer.contents` by default, bypassing `MTLDevice`, Apple GPU driver initialization, Metal shader pipelines, and `CAMetalLayer` drawables.
  - Added main-queue GCD idle reclamation (`100 ms` extra / `2 s` spare) and immediate occlusion-driven `IOSurfaceSetPurgeable(PurgeableVolatile)` on `windowDidChangeOcclusionState:`, automatically triggering redraws when reclaimed surfaces become visible again.
  - Retains full `GPUI_MACOS_RENDERER=metal` opt-in fallback for side-by-side comparison.

## [v0.8.10] - 2026-12-14

### ⚡ macOS 双进程零 GPU 守护、纯原生液态玻璃小胶囊与极速内存革命（#36）
- **macOS 零 GPU 常驻守护进程（`ClipboardX`）+ 按需短命界面进程（`ClipboardX-ui`）双进程热分离**：
  - 开机静默与闲置 60 秒后，GPUI/Metal 界面进程自动无缝退出并由零 GPU 守护进程托管，macOS 物理内存占用（`phys_footprint`）从旧版 `54+ MiB` 骤降至 **`6.7 ~ 7.5 MiB`（`IOAccelerator = 0 B`）**，追平 Windows / Linux 单数字待机水准；按下热键或点击小胶囊即刻复活界面进程；
  - 彻底根治后台被动复制与胶囊脉冲动画持续重置空闲计时器（`quiet_idle_since` 饿死）导致深待机回收长期无法触发的问题。
- **纯原生零 Metal 液态光学玻璃侧边小胶囊与原生托盘右键菜单**：
  - 使用 AppKit `NSPanel + NSVisualEffectView + CAGradientLayer + CALayer` 实现零 Metal 渲染的 135° 液态玻璃侧边小胶囊（含 14pt 透明自绘柔光阴影无黑边、悬停弹跳、跟手拖拽磁吸贴边、全屏自动隐身、捕获脉冲动画、顺序粘贴队列角标与多屏 Retina 坐标对齐），展开/回收交接先显后隐零闪烁；
  - 托盘图标接入原生 `NSMenu` 右键菜单，不唤醒任何 GPU 窗口即可切换监听、打开设置或退出。

### 🚀 全平台展开峰值与极限加载内存深度优化
- **三端 `PlatformAllocator` 平台化分工与 Release 回收实效修复**：
  - 排查定位 `mimalloc` v3 在 macOS 上默认 `os_tag = 100`（撞号 `VM_MEMORY_IOACCELERATOR`）滞留 `30~45 MiB` 空闲堆页，以及三端 Release `lto + strip` 下动态探测 `mi_collect` 失效的底层隐患；
  - macOS 统一切换为 Apple 原生 `libsystem_malloc`（大块解码缓冲释放即 `vm_deallocate` 零延迟归还 XNU，`malloc_zone_pressure_relief` 覆盖全堆），Windows 与 Linux GUI 保留 `mimalloc` 并改为编译期静态直连 `mi_collect(true)`，无 GUI 守护进程保持零 `mimalloc`；
  - macOS 真机实测：12×1080p 高熵图恶劣回退展开 UI 内存从 `70.1 MiB (Peak 97.3 MiB)` 降至 **`19 MB`**；极限 8×4K 大图展开仅 **`17 MB`**；10,000 条大库（40 MB DB）含 2 MiB 巨型 JSON 展开仅 **`22 MB`**。
- **三级 GPU 纹理硬限幅 + 单次解码入库（原图 100% 无损粘贴/拖放/另存）**：
  - 新增 `downscale_image_for_gpu_budget` 与单次解码入库 `put_optimized_image_with_thumbnail`（4K 截图入库不再解码两遍）；列表/悬浮缩略图限幅 `<= 256 px`（`4 MiB` LRU）、右侧 Fit 预览限幅 `<= 1024 px`（单槽 `8 MiB` LRU）、按 `Space` / `1:1` / 滚轮放大与桌面贴纸按需升清至 `<= 2048 px`，切图即时驱逐旧 GPU Atlas 纹理，同时对 `data:image/*` Base64 预览统一限幅；磁盘原始 `blobs/*.blob` 100% 原样无损保留。
- **万条大库流式字节封顶、`BoundedPreviewCache` 与零扫盘 `sync_barrier`**：
  - `HotIndex` 新增流式 SQLite 读取与 `8 MiB` 字节双封顶（100% 保护置顶/收藏/分组/标签项并严格维护 `cold_ceiling` 保证 SQLite 回退零漏召回），短命界面进程改为仅在搜索或翻页超 200 条时懒扩展；
  - 预览缓存升级为 `BoundedPreviewCache`（`8` 条 / `2 MiB` 上限，单条 `> 512 KiB` 不驻留、切离即释并还页）；列表刷新改用零 I/O `sync_barrier()` 彻底消除全盘缩略图 `stat()` 扫盘。

### 🛡️ 三端兼容性、稳定性与交互一致性全面加固
- **macOS**：消除悬浮预览卡黑线边框并加宽跨边界拖拽缩放命中区；拦截辅助窗口与状态栏抢占拖出/键窗身份；补全原生 UTF-16 剪贴板 UTI 有界回退与 Word 延迟 TIFF 防死锁保护；多屏异构 DPI 托盘右键菜单锚点精准贴合。
- **Linux（Wayland & X11）**：原生支持 `wl-copy --sensitive` 隐私标记与 `wl-paste --watch CLIPBOARD_STATE` 捕获；加固 libei 单帧按键打包、`EINTR` 重试与 Portal 防死锁；补齐 X11 弹窗精确坐标与阴影边距、XDND v5 拒绝位校验、INCR 槽位安全取消以及 `kdialog`/`zenity` 参数安全绑定。
- **Windows 与跨端核心**：统一 RFC 8089 `file://` URI 解码与混合斜杠/UNC 边界校验；修复 Windows `explorer.exe` 路径定位与跨 DPI 缩放对齐；修复降级 `UsernameOnly` 自动填充走机密通道写入、短词冷搜索全库回退、`HotIndex::clear_unpinned` 重置 `cold_ceiling`、连续置顶序号与顺序粘贴队列推进边界。

---

### ⚡ macOS Dual-Process Zero-GPU Daemon, Native Glass Capsule & Extreme-Load Memory Optimization (English)
- **macOS Dual-Process Hot-Standby Separation & Zero-Metal Native Liquid-Glass Capsule (#36)**:
  - Split macOS into a zero-GPU resident thin daemon (`ClipboardX`) and an on-demand ephemeral GPUI worker (`ClipboardX-ui`) with 60s warm-standby handoff, native `NSPanel`/`NSVisualEffectView`/`CALayer` liquid-glass side capsule (14pt custom soft shadow, hover bounce, drag docking, fullscreen auto-hide, capture pulse, queue badge), native `NSMenu` tray right-click menu, and anti-starvation idle-reclaim fixes.
  - Real macOS `footprint` standby memory drops from `54+ MiB` to **`6.7–7.5 MiB` (`IOAccelerator = 0 B`)**.
- **Tri-Platform Active Peak & Extreme-Load Memory Hardening**:
  - Unified `PlatformAllocator` in `cbx-platform`: macOS uses Apple native `libsystem_malloc` (eliminating `mimalloc` `os_tag = 100` fake `IOAccelerator` arena retention and returning large freed buffers immediately via `vm_deallocate`), while Windows/Linux GUI binaries keep `mimalloc` with statically linked `mi_collect(true)` so release stripping never disables heap trimming.
  - Enforced three-tier GPU texture bounds (`256px` thumbnails / `1024px` fit preview / on-demand `2048px` `1:1` & stickers with immediate atlas eviction and Base64 Data URI bounds) + single-decode image ingest while keeping on-disk blobs 100% lossless for paste/drag/save.
  - Added streaming byte-bounded SQLite hot-index loading (`8 MiB` dual cap with protected-item preservation), lazy ephemeral worker hot-index expansion, `BoundedPreviewCache` (`8` entries / `2 MiB` cap, skipping single items `> 512 KiB`), and zero-I/O `CoreEngineActor::sync_barrier()`.
  - Verified on macOS: active UI `phys_footprint` drops from `70.1 MiB (Peak 97.3 MiB)` to **`19 MB`** on 12×1080p fallback load, **`17 MB`** on 8×4K images, and **`22 MB`** on 10,000-row + 2 MiB JSON datasets.
- **Tri-Platform Compatibility & Reliability Hardening**:
  - Hardened macOS popup borders, resize hit targets, UTF-16 pasteboard bounds, deferred Word TIFF guards, and multi-DPI tray anchors; Linux Wayland `wl-copy --sensitive` / `CLIPBOARD_STATE`, libei/Portal/X11 INCR & XDND v5 correctness; Windows explorer path normalization, mixed-DPI resize, RFC 8089 file URI parsing, confidential autofill channel routing, cold short-query recall, and sequential paste queue progression.

## [v0.8.9] - 2026-12-13

### 🛠️ 关键体验与稳定性修复
- **修复全屏隐藏小胶囊后悬停展开导致快照永久冻结的问题**：
  - 根治启用「失焦缩成悬浮小胶囊 + 全屏自动隐藏 + 悬停展开」时，退出全屏再通过悬停展开面板后 `CoreEngine.ui_visible` 卡死为 `false` 导致的连锁故障（切回「全部/文本/图片…」后列表全部显示「暂无匹配记录」却仍显示旧总条数、以及新建账号后列表不刷新）；
  - 从引擎内核层将纯后台静默写入的懒物化（`publish_background_snapshot`）与所有 UI 过滤、密码箱增删改查/解锁/超时锁定及用户主动操作（立即发布 `publish_snapshot`）彻底解耦，并支持过滤查询自动自愈与脏快照冲刷；同时补齐 `ensure_window`、悬停/点击展开及全屏恢复胶囊全路径的可见态唤醒。
- **修复切换「账号」与历史分类 Tab 时搜索框占位符不同步**：
  - 新增 `sync_search_placeholder_for_tab` 统一同步，从「账号」Tab 切回「全部」「文本」等历史分类时实时恢复历史搜索占位提示，不再滞留「搜索站点、账号名或标签...」。
- **macOS 原生 8 方向无边框窗体拖拽缩放与回到小胶囊零闪烁原子重绘**：
  - 启用 `PlatformCapabilities::macos_cocoa().native_window_resize` 并在 `cbx-platform-macos` 实现非重入的 AppKit `NSEventTrackingRunLoopMode` 8 方向边角缩放追踪（严格锁定反侧锚边、同步单/双栏最大最小视觉宽高上限、支持 `Esc` 取消还原并干净交还 `LeftMouseUp`），彻底解决 macOS 下无法拖拽调整窗体大小的问题；
  - 消除 macOS 收缩回迷你胶囊时的 1 帧全窗巨型胶囊爆闪：同步交接帧先锁定目标胶囊局部矩形与液态玻璃材质，再通过零动画 `CATransaction` 同步触发 `GPUIView` 的 `displayLayer:`（`presentsWithTransaction = YES`）与 `[CATransaction flush]` 实现窗口缩容与 Metal 帧单次原子提交，并同步清理单双栏缩扩同类闪烁路径。

---

### 🛠️ Critical Stability & macOS Windowing Fixes (English)
- **Fixed Snapshot Freeze After Fullscreen Auto-Hide + Hover Capsule Expand**:
  - Resolved a state freeze when combining floating-capsule docking, fullscreen auto-hide, and hover-to-expand: leaving fullscreen and hover-expanding the capsule previously left `CoreEngine.ui_visible` stuck at `false`, silently dropping subsequent tab-switch filter queries (showing empty lists while retaining the old total item count) and newly created vault entries;
  - Decoupled passive background deferral (`publish_background_snapshot`) from interactive UI filters, vault mutations/timeout-locks, and user edits (`publish_snapshot`), added automatic `ui_visible` self-healing + dirty-snapshot flushing on filter queries, and fixed wakeup ordering across `ensure_window`, `restore_full_panel`, and `restore_capsule_from_fullscreen`.
- **Synced Search Input Placeholder Across Tabs**:
  - Automatically switches the top search-box placeholder between vault and clipboard history modes whenever `active_tab` changes, preventing the vault placeholder from remaining stuck on non-account tabs.
- **macOS 8-Edge Borderless Window Resizing & Flicker-Free Capsule Collapse**:
  - Enabled `native_window_resize` on macOS and implemented non-reentrant AppKit `NSEventTrackingRunLoopMode` 8-edge interactive resizing with Cocoa `+Y`-up anchor preservation, stage-aware min/max visual bounds clamping, `Esc` cancel-restore, and clean `LeftMouseUp` forwarding;
  - Eliminated the 1-frame full-window stretched-capsule flash when collapsing back to the floating mini-capsule by locking the pre-shrink handoff frame to the target capsule rect and committing macOS window size transitions inside zero-animation `CATransaction` blocks with synchronous `presentsWithTransaction` layer redraws.

## [v0.8.8] - 2026-12-12

### ✨ 全键盘流交互升级与命令行完善（#35, #34）
- **顶部分类标签键盘循环秒切（`Tab` / `Shift+Tab`）**：
  - 在主面板与零抢焦点悬浮态（`PassiveOverlay`）下新增 `Tab` / `Ctrl+Tab`（向右切换）与 `Shift+Tab` / `Ctrl+Shift+Tab`（向左切换），从默认「全部」按 **1 次 `Tab`** 即直达 **「收藏」**（`全部 ⇄ 收藏 ⇄ 账号 ⇄ 文本 ⇄ 图片 ⇄ 代码 ⇄ 颜色 ⇄ 文件`）（#35，感谢 `@sxqsfun` 建议）；
  - 支持在搜索框聚焦输入关键字后立即按 `Tab` 零延迟同步刷新跨分类过滤结果；打开任何内联编辑框或模态弹窗（`F2` 别名、`Ctrl/Cmd+E` 正文/凭证、分组、取色器等）时自动让位给表单原生焦点跳转，且严格放行系统 `Alt+Tab` 与 `Win/Super+Tab`。
- **设置页「内置面板快捷速查」双栏全量补全**：
  - 将「设置 → 快捷键 → 内置面板快捷速查（只读）」由 6 项扩充至完整的 **12 项（6×2 对称排版）**，清晰展示 `Tab / Shift+Tab`（切换分类）、`Ctrl/Cmd+E / F2`（编辑正文或凭证 / 修改别名）、`Ctrl/Cmd+G / Ctrl/Cmd+K`（移入分组 / 筛选分组）、`Ctrl/Cmd+C / Ctrl/Cmd+A`（仅复制 / 批量全选）、`Del / Ctrl/Cmd+Z`（删除 / 撤回）、`Ctrl/Cmd+F / Ctrl/Cmd+\`（聚焦搜索 / 单双栏切换）等内置高频快捷键（#35）。
- **CLI `--help` / `--version` 早期短路输出与 Wayland 自启动引导**：
  - `clipboardx` 与 `clipboardx-daemon` 启动首步支持 `-h` / `--help`、`-V` / `--version` 即时输出用法指南并退出（不触碰单实例锁、不拉起窗口），新增 `--background` 静默启动别名，并在 Wayland 会话开启「开机自动启动」时展示独立合成器（Niri / Hyprland / Sway）`clipboardx-daemon --minimized` 配置提示（#34，感谢 `@sxqsfun` 反馈）。

### ⚡ Linux 零 GPU 极简守护架构与自研 GPUI 原生纯 2D 共享内存渲染引擎（#22）
- **独立零 GPU 守护进程 `clipboardx-daemon` + 按需 `clipboardx --ui-worker` 双进程隔离**：
  - Linux 后台常驻切换为零 GUI / 零 GPU / 零字体库依赖的 `clipboardx-daemon`（配合 `0.1ms` Unix Domain Socket 即时唤醒与密码保险箱 `Zeroizing` 内存会话接力），面板关闭后内核 100% 物理回收界面进程资源，常驻待机内存从 `200+ MB` 压降至 **`3 ~ 8 MiB`**（私有匿名内存 `RssAnon ~0.9 MiB`，追平 Windows 待机水准）。
- **默认启用自研 GPUI 原生纯 2D 共享内存渲染后端（Wayland `wl_shm` + X11 `MIT-SHM`，零 Vulkan）**：
  - 默认模式（`GPUI_LINUX_RENDERER=shm`）基于 Linux `memfd_create` 匿名共享内存多缓冲池（`WaylandShmRenderer`）与 MIT-SHM 1.2 `AttachFd` / 分条带回退（`X11ShmRenderer`）直接提交帧缓冲，**100% 不再加载 `libvulkan`、Mesa 或触碰 `/dev/dri/*`、`/dev/nvidiactl`**，渲染器初始化降至 **`1 µs`**，免除一切环境变量配置即可在混合显卡、休眠独显、VFIO 虚拟机直通与无 GPU 环境下开箱秒开；
  - 像素级完整实现抗锯齿圆角/虚线框、sRGB 与 Oklab Bayer 抖动渐变、解析高斯圆角阴影、Slug 双射线矢量路径、灰度/LCD 亚像素字体及自适应超采样圆角图片预览，UI 视觉与 Windows（DirectX 11）、macOS（Metal）**100% 一致、零妥协**；
  - 保留可选硬件渲染开关 `GPUI_LINUX_RENDERER=wgpu`（内置跨发行版休眠副卡自动排除、Vulkan 优先初始化、零窗口空闲 GPU 释放及单色 Emoji 纹理越界修复）。

### 🚀 全平台核心引擎提速、磁盘空间硬封顶与形式化质量加固
- **核心引擎热路径提速与无损精简**：零拷贝 Top-K 检索、预排序热索引、无锁 `ArcSwap<AppConfig>` 热读取、隐藏态零开销快照物化与虚拟列表闭包外提，5,000 条记录下高频词搜索提速 **4.83×**、稀缺词搜索提速 **3.88×**、配置读取提速 **14.6×**，并净精简 1,804 行冗余代码。
- **全数据目录磁盘硬封顶与换盘迁移隔离**：`DiskBoundedRollingLog` 严格执行单日 `8 MiB` / 全目录 `32 MiB` / 最多 `7` 天硬上限并自动清退超标历史日志；换盘迁移自动跳过并清扫 `logs/` 与 `updates/` 瞬态残留；双库强制 `PRAGMA journal_size_limit = 16 MiB`。
- **形式化不变量证明与边缘修复**：修复双进程 IPC `SyncBarrier` 尾帧同步、`PRAGMA data_version` 跨进程检测、全角数字掩码饱和及托盘弹窗屏幕工作区纵向夹紧，新增全套形式化模型检验与历史缺陷属性测试防线。

### ❤️ 社区特别致谢
- 衷心感谢 `@sxqsfun` 在 `v0.8.8` 研发周期中围绕 Linux Wayland（CachyOS + Niri + 混合显卡 / VFIO 直通）待机内存、唤醒延迟、开机自启动与全键盘工作流提供的详尽实测数据、日志定位与连续多轮 Beta 验证（#22, #34, #35）！

---

### ✨ Keyboard Workflow Upgrades, Linux Zero-GPU Native 2D Engine & Core Speedups (English)
- **In-Panel Filter-Tab Keyboard Cycling & Complete 12-Item Shortcut Cheat Sheet (#35, #34)**:
  - Press `Tab` / `Ctrl+Tab` (next) or `Shift+Tab` / `Ctrl+Shift+Tab` (previous) in both standard and non-activating `PassiveOverlay` modes to cycle top filter tabs (`All ⇄ Favorites ⇄ Vault ⇄ Text ⇄ Image ⇄ Code ⇄ Color ⇄ Files`—one `Tab` from `All` jumps straight to `Favorites`), flushing pending search input synchronously while automatically yielding inside open inline/modal editors and never intercepting `Alt+Tab` or `Super/Win+Tab` (#35, thanks `@sxqsfun`);
  - Expanded **Settings → Hotkeys → Built-in Panel Shortcuts** from 6 to 12 bilingual entries (`Tab / Shift+Tab`, `Ctrl/Cmd+E / F2`, `Ctrl/Cmd+G / Ctrl/Cmd+K`, `Ctrl/Cmd+C / Ctrl/Cmd+A`, `Del / Ctrl/Cmd+Z`, `Ctrl/Cmd+F / Ctrl/Cmd+\`);
  - Added immediate `-h` / `--help` and `-V` / `--version` CLI output (exiting before single-instance locking or window creation), `--background` silent-launch alias, and a Wayland autostart hint for standalone compositors (`clipboardx-daemon --minimized`) (#34, thanks `@sxqsfun`).
- **Linux Zero-GPU Thin Daemon (`3 ~ 8 MiB` Standby) & Default Native 2D `wl_shm` / `MIT-SHM` Renderer (#22)**:
  - Paired a zero-GUI resident `clipboardx-daemon` (`RssAnon ~0.9 MiB`, `0.1ms` Unix Domain Socket wakeup) with an ephemeral `clipboardx --ui-worker` powered by a custom native 2D shared-memory GPUI renderer (`WaylandShmRenderer` + `X11ShmRenderer`, `1 µs` initialization, zero `libvulkan` / Mesa / `/dev/nvidiactl` contact), eliminating hybrid-GPU and VFIO passthrough wakeup stalls out of the box with 100% pixel-accurate UI fidelity (`GPUI_LINUX_RENDERER=wgpu` remains available opt-in).
- **Engine Hot-Path Speedups, Disk Budget Hard Caps & Formal Invariant Proofs**:
  - Up to **4.83×** faster search over 5,000 items via zero-copy Top-K ranking and lock-free `ArcSwap<AppConfig>` (`14.6×` faster reads), **32 MiB** aggregate log directory hard cap + `16 MiB` SQLite WAL cap + transient-free storage migration, and exhaustive FSM/storage/sync formal invariant and property regression suites.
- **Special Community Thanks**: Special thanks to `@sxqsfun` for extensive real-hardware diagnostics, `/proc` memory profiling, VFIO root-cause clues, and multi-beta verification on CachyOS + Niri (#22, #34, #35).

## [v0.8.8-beta.4] - 2026-12-12

> **预览版说明 / Preview Release Notice**：本版本为面向 Linux 原生纯 2D 共享内存极速渲染验证的 **Beta 预览版**（不影响正式通道 `v0.8.7`）。在保持 ClipboardX 原有 UI 视觉设计 **100% 零改动**（Windows DirectX 11 与 macOS Metal 完全不受影响）及守护进程 **`2 ~ 8 MiB`** 超低常驻待机内存的基础上，将 Linux 默认渲染引擎彻底切换为原生纯 2D 共享内存渲染后端（Wayland `wl_shm` + X11 `MIT-SHM`），从物理根源上彻底告别 Vulkan 显卡驱动与休眠/VFIO 直通独显唤醒卡顿。

### ⚡ Linux 原生纯 2D 共享内存渲染引擎（零 Vulkan、开箱即用瞬时唤醒）（#22）
- **默认启用 Wayland `wl_shm` / X11 `MIT-SHM` 原生纯 2D 共享内存渲染后端（上游 `gpui-pre-patches` 深度升级）**：
  - 针对混合显卡笔记本（尤其是闭源 NVIDIA 驱动未开启 `nvidia_drm.modeset=1` 或独显配置了 VFIO 虚拟机直通时，未在 `/sys/class/drm` 暴露 `cardN` 节点但 Vulkan Loader 仍通过 `nvidia_icd.json` 直连 `/dev/nvidiactl` 引发 `2.6s+` 硬件唤醒阻塞）及无 Vulkan/远程桌面/容器环境，在 `gpui-pre-linux` 中完整实现纯 2D 共享内存渲染器并设为默认（`GPUI_LINUX_RENDERER=shm`）：
    - **Wayland 端（`WaylandShmRenderer`）**：基于 Linux `memfd_create`（`F_SEAL_SHRINK`）匿名共享内存池与 `wl_shm::Format::Argb8888` / `Xrgb8888` 多缓冲槽位复用（精准监听合成器 `WlBuffer::Release` 防撕裂，完整适配分数缩放 `wp_viewport` 与透明圆角阴影无黑边）；
    - **X11 端（`X11ShmRenderer`）**：优先采用 MIT-SHM 1.2（`AttachFd`）零拷贝共享内存帧提交，并在远程 SSH X11 或受限容器环境下自动无缝降级为分条带 `PutImage`（永不触发 `BadLength`）。
  - **100% 零 Vulkan / 零 Mesa / 零 DRM 接触**：默认 `shm` 模式下，`clipboardx --ui-worker` 完全不初始化 `WgpuContext`、`libvulkan`、Mesa/LLVM、OpenGL 或任何 `/dev/dri/*` / `/dev/nvidiactl` 设备节点，免除一切环境变量手工配置，开箱即享毫秒级瞬时面板呼出。
- **像素级 UI 视觉完整还原（0 行 UI 业务代码改动）**：
  - 严格对齐原版 GPUI 着色器数学公式实现全套 2D 场景光栅化引擎（`SceneRasterizer` + `ShmAtlas`）：完整支持抗锯齿圆角卡片/边框/虚线框、sRGB 与 Oklab 线性渐变（含 Bayer 4×4 防色带抖动）、Raph Levien 解析高斯积分圆角阴影、Slug 双射线解析矢量路径、直/波浪下划线、Gamma 与对比度增强的灰度/LCD 亚像素文字渲染，以及支持圆角裁剪与自适应多点盒式超采样的清晰图片缩略图预览。
- **保留硬件 GPU 渲染可选开关**：
  - 如需显式切回 Vulkan / OpenGL 硬件渲染后端，可设置环境变量 `GPUI_LINUX_RENDERER=wgpu`（启用时 `v0.8.8-beta.3` 的跨发行版休眠副卡自动排除策略继续生效；VFIO 直通用户全局亦可通过 `VK_LOADER_DRIVERS_DISABLE=nvidia*` 加速系统内其他 Vulkan 应用）。

---

### ⚡ Linux Native 2D Shared-Memory Renderer (`wl_shm` / X11 `MIT-SHM`, Zero Vulkan) (English)
- **Default Zero-GPU 2D Shared-Memory Rendering Backend on Linux (#22)**:
  - Eliminates the root cause of 2.6s+ window-open stalls across all Linux hybrid-GPU, VFIO passthrough, proprietary NVIDIA (even without `nvidia_drm.modeset=1` `/sys/class/drm` nodes where Vulkan ICDs probe `/dev/nvidiactl` directly), VM, container, and remote X11 setups by defaulting `gpui-pre-linux` to a native 2D shared-memory software renderer (`GPUI_LINUX_RENDERER=shm`):
    - **Wayland (`WaylandShmRenderer`)**: `memfd_create` (`F_SEAL_SHRINK`) anonymous shared-memory buffers using premultiplied `wl_shm::Format::Argb8888` / `Xrgb8888` with `WlBuffer::Release` swapchain slot tracking and `wp_viewport` fractional HiDPI support;
    - **X11 (`X11ShmRenderer`)**: zero-copy MIT-SHM 1.2 (`AttachFd`) presentation with automatic stripe-chunked `xproto::put_image` fallback.
  - **Zero Vulkan / Mesa / DRM Initialization**: under the default `shm` backend, `clipboardx --ui-worker` never initializes `WgpuContext`, `libvulkan`, Mesa/LLVM, EGL/GL, `/dev/dri/*`, or `/dev/nvidiactl`, delivering instant out-of-the-box wakeup with zero manual environment configuration while keeping resident `clipboardx-daemon` standby RAM at `2 ~ 8 MiB`.
- **Full Pixel-Accurate 2D GPUI Scene Rasterization (Zero UI Code Changes)**:
  - Implements `SceneRasterizer` and `ShmAtlas` matching GPUI's native shader mathematics across rounded/bordered/dashed quads, sRGB & Oklab dithered linear gradients, analytic Gaussian drop/inset shadows, Slug dual-ray vector paths, straight/wavy underlines, gamma-corrected grayscale & LCD subpixel text, and rounded polychrome images with adaptive multi-tap box downsampling—leaving Windows (DirectX 11), macOS (Metal), and all ClipboardX UI code 100% untouched.
- **Opt-In Hardware GPU Escape Hatch**:
  - Set `GPUI_LINUX_RENDERER=wgpu` to opt back into hardware Vulkan/GL rendering (with `v0.8.8-beta.3` suspended-GPU ICD shielding automatically active only when `wgpu` is requested).

## [v0.8.8-beta.3] - 2026-12-12

> **预览版说明 / Preview Release Notice**：本版本为面向 Linux 混合显卡瞬间唤醒加速验证的 **Beta 预览版**（不影响正式通道 `v0.8.7`）。在 `v0.8.8-beta.2` 已将常驻守护进程待机内存实测压至 **`2 ~ 8 MiB`** 的基础上，彻底根治多显卡 / 混合显卡笔记本每次唤起面板触发休眠独显 PCIe 上电卡顿 `2.6s+` 的问题。

### ⚡ Linux 全拓扑混合显卡防唤醒加速与零黑屏自愈（#22）
- **零唤醒 `/sys/class/drm` 实时活跃卡探测（`< 0.3 ms`，不打开 `/dev/dri/*`）**：
  - 每次 `clipboardx-daemon` 拉起 `clipboardx --ui-worker` 前，纯只读读取内核 sysfs 的 `vendor`、`device`、`boot_vga`、`power/runtime_status` 与各物理显示接口 `status`，自动适应笔记本外接显示器热插拔与独显动态休眠/唤醒；
  - 单卡、纯独显台式机、外接屏直连独显激活状态以及虚拟机/无头环境保持 **零干预**，绝不误伤。
- **跨发行版全拓扑休眠副卡精准排除（零文件名硬编码）**：
  - **异构双卡且副卡休眠**（如 AMD/Intel 核显 + 休眠 NVIDIA 独显，或反转 MUX 独显直连 + 核显休眠）：按 Khronos 标准顺序动态扫描 `/etc/vulkan/icd.d`、`$XDG_DATA_DIRS/vulkan/icd.d`、`$HOME/.local/share/vulkan/icd.d`、`/run/opengl-driver/share/vulkan/icd.d`（NixOS）与 Flatpak Runtime 路径，解析真实 JSON 与当前 CPU 架构（兼容 `x86_64` / `aarch64` / `riscv64` / `loongarch64` 及 32/64 位 multilib 共存、Arch `radeon_icd.json` 与 Ubuntu/Fedora `*.x86_64.json`），仅将纯休眠厂商 ICD 排除于 `VK_DRIVER_FILES` / `VK_ICD_FILENAMES` 之外；并动态读取其 `implicit_layer.d/*.json` 精准禁用休眠卡隐式层，完好保留 `VkLayer_MESA_device_select` 等其他正常系统层；
  - **同厂商双卡且副卡休眠**（如 AMD 核显 + 休眠 AMD 独显、Intel 核显 + 休眠 Intel Arc 独显）：自动为活跃主卡注入 `MESA_VK_DEVICE_SELECT=<vendor>:<device>!` 与 `DRI_PRIME=0`，避免枚举唤醒休眠副卡。
- **尊重用户显式配置 + Fail-Open 自动自愈兜底**：
  - 检测到用户已设置 `VK_DRIVER_FILES` / `VK_ICD_FILENAMES` / `MESA_VK_DEVICE_SELECT` 或 `CLIPBOARDX_DISABLE_ICD_AFFINITY=1` 时自动跳过；
  - 若携带亲和环境变量的 UI 子进程在发出 `Ready` 前异常退出，`clipboardx-daemon` 自动记录告警、关闭亲和覆盖并立刻以系统默认环境无感重试，确保零黑屏风险。

---

### ⚡ Linux Cross-Distro Hybrid-GPU Suspended-dGPU Wakeup Shield & Fail-Open Recovery (English)
- **Zero-Wakeup `/sys/class/drm` Live GPU Topology Detection (`< 0.3 ms`, never opens `/dev/dri/*`)**:
  - Before spawning `clipboardx --ui-worker`, `clipboardx-daemon` inspects sysfs `vendor`, `device`, `boot_vga`, `power/runtime_status`, and connector `status` files to dynamically detect active vs. runtime-suspended idle GPUs—automatically adapting to hot-plugged external monitors and dGPU power state transitions while leaving single-GPU, desktop dGPU, active external-dGPU, VM, and headless systems untouched.
- **Exclusion-Based Cross-Distro & Cross-Architecture Vulkan ICD / Mesa Device Shielding (#22)**:
  - **Heterogeneous hybrid GPUs with a suspended idle vendor** (e.g., AMD/Intel iGPU + suspended NVIDIA dGPU, or reversed MUX dGPU + suspended iGPU): scans standard FHS, `$XDG_DATA_DIRS`, `$HOME/.local/share`, NixOS (`/run/opengl-driver`), and Flatpak Vulkan manifest roots, parses `ICD.library_path` and target CPU architecture (`x86_64`, `aarch64`, `riscv64`, `loongarch64`, filtering 32-bit multilib JSONs while supporting Arch's suffix-free `radeon_icd.json` and Debian/Fedora `*.x86_64.json`), excludes only runtime-suspended idle vendor ICDs via `VK_DRIVER_FILES` + `VK_ICD_FILENAMES`, and disables only suspended-vendor implicit layers using their own declared `disable_environment` entries and `VK_LOADER_LAYERS_DISABLE` (preserving `VkLayer_MESA_device_select`);
  - **Homogeneous dual GPUs with a suspended secondary GPU** (e.g., AMD iGPU + suspended AMD dGPU or Intel iGPU + suspended Intel Arc): steers Mesa directly to the active GPU via `MESA_VK_DEVICE_SELECT=<vendor>:<device>!` and `DRI_PRIME=0`.
- **User Override Respect & Fail-Open Automatic Retry**:
  - Honors pre-existing `VK_DRIVER_FILES`, `VK_ICD_FILENAMES`, `MESA_VK_DEVICE_SELECT`, and `CLIPBOARDX_DISABLE_ICD_AFFINITY=1`; if a UI worker spawned with affinity overrides exits before signaling `Ready`, `clipboardx-daemon` disables affinity for the session and immediately retries with the unmodified default environment.

## [v0.8.8-beta.2] - 2026-12-12

> **预览版说明 / Preview Release Notice**：本版本为面向 Linux 极致低占用、瞬时唤醒与核心引擎深度提速加固验证的 **Beta 预览版**（不影响正式通道 `v0.8.7`）。重点落地 **Linux 零 GPU 极简常驻守护进程 + 短命 UI-Worker 双进程物理隔离架构**、**Vulkan 优先跳过 Mesa EGL/GL 2.6 秒冷探测**、**0.1ms Unix Domain Socket 即时唤醒**，以及 **引擎热路径全面提速、形式化不变量验证与历史缺陷属性测试防线**。

### ⚡ Linux 极简双进程常驻与瞬时唤醒彻底重构（#22）
- **独立零 GPU 守护二进制 `clipboardx-daemon` + 按需短命 `clipboardx --ui-worker` 双进程物理隔离**：
  - 彻底突破单进程下 `libvulkan_radeon` / `libLLVM` / Mesa / 字体缓存卸载后仍常驻 70+ MB 匿名内存，以及单二进制 ELF Full RELRO `.data.rel.ro` 启动写脏与 `mimalloc` 每线程 arena 的物理天花板：Linux 常驻进程独立编译为 **零 `gpui-kit` / 零 `wgpu` / 零 `naga` / 零 `fontconfig` / 零 `mimalloc`** 的极简守护二进制 `clipboardx-daemon`（AppImage `AppRun` 与双二进制 tarball 均无缝自动入口，单二进制环境自动优雅回退），仅运行无热索引极简引擎、剪贴板监听与 X11 选区所有权守护、KSNI D-Bus 托盘、全局热键、30 秒机密剪贴板自毁器与串行自动粘贴/自动填充执行器；
  - 呼出面板或打开设置时通过匿名管道即时拉起短命 `--ui-worker` 子进程（首屏仅预热前 200 条实现 `< 3ms` 数据就绪，首帧渲染后 120ms 后台无感扩充至完整 5,000 条热索引）；隐藏面板且无活跃桌面贴纸/模态弹窗/后台下载时，UI 子进程优雅退出，由 Linux 内核物理回收 100% GPU、驱动与字体内存；
  - 完整保留密码保险箱跨开窗会话连续性（通过 `Zeroizing` 内存 DEK 短时接力并严格遵守超时/手动锁定/一次会话策略）、X11 选区持久化、防回环写入、机密自毁与设置热重载；可通过 `CLIPBOARDX_SINGLE_PROCESS=1` 一键回切单进程诊断模式。
- **消除每次开窗 2.6 秒卡顿：Vulkan 优先分阶段初始化（上游补丁更新）**：
  - 根因定位 `wgpu-core` 并发探测 `Backends::VULKAN | Backends::GL` 触发同步 Mesa EGL/OpenGL (`radeonsi`) 上下文冷初始化耗时 ~2.6 秒；改造 `gpui-pre-wgpu` 为 **Vulkan 优先、仅在 Vulkan 不可用时惰性回退 OpenGL**（支持 `GPUI_WGPU_BACKENDS=vulkan|gl|all`），并输出精确毫秒级分阶段 GPU 初始化日志（`instance` / `surface` / `enumerate` / `device` / `pipelines`），同时取消单进程默认 2 秒主动卸载 GPU 上下文。
- **0.1ms Unix Domain Socket 即时唤醒通道**：
  - 在 Linux 平台落地纯安全零轮询 Unix Domain Socket（`$XDG_RUNTIME_DIR/clipboardx-wakeup-<user>.sock`，`0600` 权限，RAII 自动清理），彻底消除原先 `clipboardx --toggle` 依赖文件信号轮询引入的最高 280ms 隐形唤醒延迟与空转唤醒。
- **Linux 双会话 + 零 GPU 守护进程物理内存红线 CI 门禁**：
  - Linux CI 新增真实 Weston Wayland 下的 `clipboardx-daemon --daemon-smoke-test` 全周期实弹校验：自动采样 UI 子进程退出后的 `/proc/<pid>/status` 实测 `VmRSS` / `RssAnon` / `Pss`，并硬断言常驻守护进程 `/proc/<pid>/maps` 零映射 `libvulkan` / `libEGL` / `libGL.so` / `libLLVM` / `libfontconfig` / `libfreetype` / `libwayland` / `libxkbcommon`，Release 构建强制校核 `RssAnon <= 4 MiB`、`VmRSS <= 10 MiB`。

### 🚀 核心引擎热路径提速与无损代码瘦身
- **零拷贝 Top-K 检索与预排序热索引**：
  - 将 `cbx-engine` 搜索热路径重构为无堆分配 Top-K 有界堆与预排序热索引，配合 `cbx-app` 无锁 `ArcSwap<AppConfig>` 热读取、隐藏态惰性快照物化、保险箱行缓存与虚拟列表行回调外提（消除每可见行每帧 8 次 `Rc::new` 堆分配）；
  - 5,000 条历史记录 `--release` 基准实测：高频词搜索提速 **4.83×**（`7,897 µs → 1,636 µs`）、稀缺词搜索提速 **3.88×**（`493 µs → 127 µs`）、空查询浏览提速 **2.0×**（`101 µs → 51 µs`）、配置并发读取提速 **14.6×**（`205 ns → 14 ns`）、隐藏态后台写入快照物化降至 **`0 µs`**。
- **跨模块高复用原语提炼（净精简 1,804 行冗余生产代码）**：
  - 在严格保持 14-Crate 架构与全量测试不变的前提下，将引擎 Actor 75 变体命令枚举重构为闭包派发通道，提炼设置页声明式控件原语并复用 `cbx-ocr` 标准 SHA-256，收敛历史面板共享模态框/遮罩与守护进程/SQLite 重复查询维护样板。

### 🛡️ 隐式不变量形式化验证、历史缺陷属性防线与反例根治
- **4 项形式化与属性测试直接捕获的真实边缘缺陷根治**：
  - 修复双进程 IPC 关闭窗口的尾帧截断竞态（新增 `SyncBarrier` 协议握手与双工内存流测试）；
  - 引入 SQLite `PRAGMA data_version` 检测，消除跨进程轮询无变更时的无效热索引重载；
  - 修复全角数字与扩展 Unicode 字符在序列掩码中的 36 位饱和溢出；
  - 修复托盘瞬态弹窗靠近屏幕底部向上翻转越界时的工作区纵向夹紧缺失。
- **全仓形式化模型检验与历史缺陷 Shrinking 属性测试套件**：
  - 新增引擎索引不变量、窗口外壳 FSM 穷举状态模型检验、加密保险箱/CAS 引用计数不变量、E2EE 同步收敛证明，以及覆盖 `cbx-model` / `cbx-platform-shared` / `cbx-storage` / `cbx-updater` 历史缺陷族的 `proptest` 属性与显式反例回归测试。

---

### ⚡ Linux Zero-GPU Thin Daemon, Instant Vulkan-First Wakeup & Sub-ms Socket IPC (English)
- **Linux Dedicated Zero-GPU Thin Daemon Binary (`clipboardx-daemon`) + Ephemeral `clipboardx --ui-worker` (#22)**:
  - Splits the Linux runtime into a dedicated `--no-default-features` resident daemon binary (`clipboardx-daemon`, compiled with zero `gpui-kit`, `wgpu`, `naga`, `fontconfig`, `wayland-client`, or `mimalloc` to eliminate multi-megabyte ELF Full RELRO `.data.rel.ro` dirty pages and per-thread allocator arenas) plus an on-demand `clipboardx --ui-worker` GPUI child process communicating over framed anonymous stdio pipes (AppImage `AppRun` and Linux tarballs wire it seamlessly with single-binary fallback);
  - UI workers hydrate only the top 200 items before first paint (`< 3ms` data readiness) and asynchronously expand to the full 5,000-item hot index 120ms later, then exit cleanly upon panel dismissal (when no pin stickers, modal dialogs, color loupe, or active downloads remain) so the Linux kernel physically reclaims 100% of Vulkan/Mesa/font pages;
  - Preserves vault timeout/session continuity via a zeroizing in-memory DEK handoff cache, full X11 selection ownership, self-write suppression, and live settings reload (`CLIPBOARDX_SINGLE_PROCESS=1` available for single-process diagnostics).
- **Eliminated 2.6s Window-Open Stall via Staged Vulkan-First WGPU Initialization**:
  - Updated `GXSZone/gpui-pre-patches` so `WgpuRenderer` probes `Backends::VULKAN` first and falls back to `Backends::GL` lazily only if Vulkan fails (`GPUI_WGPU_BACKENDS=vulkan|gl|all`), skipping expensive synchronous Mesa EGL/OpenGL cold probes and emitting per-stage millisecond timing logs while making single-process idle `WgpuContext` teardown opt-in.
- **Sub-Millisecond Unix Domain Socket Wakeup**:
  - Added a pure-safe `$XDG_RUNTIME_DIR/clipboardx-wakeup-<user>.sock` (`0600`, RAII cleanup) wakeup listener for Linux, removing up to 280ms of polling latency when invoking `clipboardx --toggle` via compositor bindings.
- **Linux Dual-Process RSS & Zero-GPU-Load CI Gate**:
  - Extended `tools/linux-sandbox/verify-linux-sessions.sh` with `--daemon-smoke-test` under headless Weston Wayland, asserting post-UI-worker-exit `/proc/<pid>/status` memory bounds (`RssAnon <= 4 MiB` and Release `VmRSS <= 10 MiB`) and verifying zero `libvulkan`/`libEGL`/`libGL.so`/`libLLVM` mappings in the resident thin daemon.
- **Core Engine Hot-Path Speedups & Lossless Codebase Streamlining**:
  - Replaced full-sort allocation in `cbx-engine` search with zero-copy Top-K ranking and pre-sorted hot indices, switched hot `AppConfig` reads to lock-free `ArcSwap`, deferred hidden-panel snapshot materialization, added vault row caching, and hoisted `list_view.rs` per-row closures out of the virtual list render loop (eliminating 8 `Rc::new` heap allocations per visible row per frame);
  - Release benchmarks over 5,000 items: common-term search **4.83× faster** (`7,897 µs → 1,636 µs`), rare-term search **3.88× faster** (`493 µs → 127 µs`), empty browse **2.0× faster** (`101 µs → 51 µs`), config reads **14.6× faster** (`205 ns → 14 ns`), and background writes while hidden **`0 µs`** snapshot materialization;
  - Consolidated duplicated actor dispatch, declarative settings controls, `cbx-ocr` SHA-256 verification, history modals, daemon dispatch loops, and SQLite query/maintenance plumbing for a net reduction of **1,804 lines** of production code without altering the 14-crate architecture or removing any test/feature.
- **Formal Invariant Proofs, Shrinking Property Regression Suites & 4 Counterexample Fixes**:
  - Fixed four edge-case bugs uncovered by formal checks and property shrinking: dual-process IPC shutdown tail-frame truncation (`SyncBarrier`), redundant cross-process hot-index reloads (`PRAGMA data_version`), full-width digit Unicode mask saturation, and upward-flipped tray popup work-area vertical clamping;
  - Added exhaustive FSM model checking, engine/storage/CAS/vault formal invariant suites, E2EE sync convergence proofs, and shrinking property regression suites covering historical bug families across `cbx-model`, `cbx-platform-shared`, `cbx-storage`, and `cbx-updater`.

## [v0.8.8-beta.1] - 2026-12-11

> **预览版说明 / Preview Release Notice**：本版本为面向尝鲜与问题验证的 **Beta 预览版**（不影响正式通道 `v0.8.7`）。重点验证 **Linux 零窗口空闲自动释放 `WgpuContext`（深度压降 Vulkan 待机内存）**、**修复上游 Linux 单色 Emoji 纹理越界报错**，以及 **全数据目录磁盘空间硬封顶与换盘迁移瞬态隔离重构**。

### 🚀 Linux 渲染内存深度压降与上游 GPUI 双修复
- **Linux 零窗口空闲自动释放共享 `WgpuContext`（#22，上游追踪 [zed-industries/gpui#375](https://github.com/zed-industries/gpui/issues/375)）**：
  - 通过独立可审计外挂补丁仓 `GXSZone/gpui-pre-patches` 在 Linux Wayland 与 X11 后端落地代际防抖的零窗口 GPU 释放机制：最后一个窗口关闭后默认等待 **2 秒**（可通过环境变量 `GPUI_IDLE_GPU_RELEASE_MS` 自定义毫秒数，设为 `off`/`none`/`never` 禁用）即安全卸载共享 `WgpuContext`（彻底释放 Mesa RADV / Vulkan 驱动上下文与内存池），并在重新开窗时保留合成器 GPU 提示自动无感重建；
  - 联动主窗隐藏后 **2.5 秒** 二次 `trim_process_working_set()`，在 GPU 上下文销毁后立刻将腾出的驱动堆页归还内核，无需等待 60 秒深度待机；同步在 Linux X11 / Wayland 双会话 CI 烟雾沙箱开启 `GPUI_IDLE_GPU_RELEASE_MS=50` 实弹检验「开窗 → 关窗销毁 GPU → 工作集回收 → 二次开窗重建渲染」完整闭环。
- **修复 Linux `gpui_wgpu` 单色 Emoji 回退触发 `Queue::write_texture` 越界报错（#22，上游追踪 [zed-industries/gpui#388](https://github.com/zed-industries/gpui/issues/388)）**：
  - 将彩色字体中回退至 `Source::Outline` 的 1 字节/像素 `Content::Mask` 字形正确展开为 4 字节/像素 straight-alpha BGRA，彻底消灭 `Copy at offset 0 for 396 bytes would end up overrunning the bounds of the Source buffer of size 99` 日志刷屏与丢帧，并将主动释放触发的 `DeviceLostReason::Destroyed` 回调降级为 `debug` 日志。

### 💾 全数据目录磁盘硬封顶与换盘迁移彻底重构
- **日志目录总字节硬封顶引擎 `DiskBoundedRollingLog`**：
  - 破坏式移除按进程会话重置的旧限流器与仅按文件数（`> 7`）裁剪的逻辑，统一执行单日 `8 MiB`、全目录总计 `32 MiB`、崩溃日志 `1 MiB`、最多 `7` 天的硬预算；
  - 启动打开当日日志时按真实磁盘长度初始化（封堵同日多次重启绕过上限），启动与跨午夜轮转立即淘汰任意单文件超标的历史巨型日志（彻底根治早期版本遗留 GB 级日志且总文件数 `< 7` 时永不清理的顽疾）。
- **换盘迁移瞬态目录隔离、SQLite WAL 硬封顶与磁盘回收闭环**：
  - 切换自定义存储目录时，体积预估与拷贝彻底跳过 `logs/` 与 `updates/`，且指针原子提交后自动清扫源目录遗留的瞬态缓存目录与信号文件，仅保留 `storage-location.toml`；
  - 为 `history.db` 与 `vault.db` 统一设置 `PRAGMA journal_size_limit = 16 MiB` 硬封顶，并将 `-wal`/`-shm` 真实计入设置页存储分布统计；
  - 新增 `cbx-updater` 过期暂存自清理 `prune_stale_updates_dir`，冷启动、周期维护与设置页「立即清理 / 释放磁盘空间」全面联动回收超标非活跃日志、`paste_staging` 与过期更新残留。

---

### 🚀 Linux Idle GPU Teardown, Upstream WGPU Fix & Storage Budget Refactor (English)
- **Linux Zero-Window Idle `WgpuContext` Teardown (#22, tracked upstream in [zed-industries/gpui#375](https://github.com/zed-industries/gpui/issues/375))**:
  - Applied an auditable `[patch.crates-io]` patchset (`GXSZone/gpui-pre-patches`) that tears down the shared `WgpuContext` on Linux Wayland/X11 after all windows remain closed for 2 seconds (`GPUI_IDLE_GPU_RELEASE_MS`, set `off`/`none`/`never` to disable) while preserving the compositor GPU hint for subsequent window reopens;
  - Paired with a 2.5s post-hide `trim_process_working_set()` follow-up so freed Vulkan driver heap allocations return to the OS kernel immediately, verified in both X11 and Wayland Linux CI smoke sandboxes with `GPUI_IDLE_GPU_RELEASE_MS=50`.
- **Fixed Linux Monochrome Emoji Fallback `Queue::write_texture` Overrun (#22, tracked upstream in [zed-industries/gpui#388](https://github.com/zed-industries/gpui/issues/388))**:
  - Expanded 1-bpp `swash::scale::image::Content::Mask` outline fallbacks for `is_emoji == true` glyphs into 4-bpp straight-alpha BGRA before `Polychrome` atlas uploads, eliminating repeated validation errors (`396` vs `99` bytes) and downgrading intentional `DeviceLostReason::Destroyed` callbacks to `debug`.
- **Data-Directory Disk Hard Caps & Transient-Free Storage Migration**:
  - Replaced session-only log caps with `DiskBoundedRollingLog` + `LogDiskBudget` (`8 MiB`/day, `32 MiB` aggregate ceiling, `1 MiB` crash log, `7` days), immediately evicting oversized legacy logs even when file count `< 7` and tracking real on-disk bytes across same-day restarts;
  - Excluded `logs/` and `updates/` from custom storage directory migration and swept retired source transient caches while preserving `storage-location.toml`;
  - Enforced `PRAGMA journal_size_limit = 16 MiB` on both `history.db` and `vault.db`, included `-wal`/`-shm` in storage usage breakdown, added `prune_stale_updates_dir`, and unified startup, periodic maintenance, and Settings disk reclamation.

## [v0.8.7] - 2026-12-11

### 🔒 安全架构加固与密码保险箱重构
- **密码保险箱单点超时门禁 `VaultSessionGate` 与后台主动清零（彻底修复超时锁定绕过与被动续命）**：
  - 将锁策略（`VaultUnlockPolicy` / 超时分钟数）与会话状态完全收归 `VaultStore` 内部私有单点门禁 `VaultSessionGate`，使全部读写、归档导出、改口令及受信任密钥环缓存操作在编译期均无法绕过超时校验或复活已过期会话（#31，感谢 `@3151568897` 反馈）；
  - 严格分离**显式用户主动交互**（未过期时续期闲置计时）与**被动后台/渲染读取**（普通剪贴板复制触发的 `publish_snapshot` 列表同步、TOTP 每秒 UI 倒计时重绘与状态查询均严查超时但绝不续期），彻底杜绝普通剪贴板操作或停留在 TOTP 界面导致保险箱永不锁定的隐患；
  - 接入后台约每 2 秒一次的零开销主动过期检查及设置收紧即时重检，到点立即 `Zeroizing` 擦除内存 DEK 并推送锁定态；同时彻底移除生产不再使用的遗留明文 API（`list_entries` / `get_entry`）。
- **跨端单锁原子机密剪贴板隐私标记与 30 秒智能自毁清理**：
  - 在领域模型引入 `ClipboardSensitivity::Confidential` 一等公民，读/写两侧共享唯一三端隐私标记常量源并加入双向自洽契约校验（#32，感谢 `@3151568897` 反馈）；
  - 三端单锁原子写入全部标准隐私标记（零竞态窗口）：Windows 单 `OpenClipboard` 锁内写入 `ExcludeClipboardContentFromMonitorProcessing`、`Clipboard Viewer Ignore`、`CanIncludeInClipboardHistory = 0`、`CanUploadToCloudClipboard = 0`；macOS 单次 `NSPasteboard` 事务附加 `org.nspasteboard.ConcealedType` / `TransientType` / `AutoGeneratedType`；Linux X11 同次接管广告 `x-kde-passwordManagerHint = "secret"`；Linux Wayland 修复读侧 `has_confidential_marker()` 探测；
  - 将自动填充密码步、无自动粘贴能力时的降级写入、以及保险箱手动「复制密码」「复制 TOTP」全部收口至静默机密通道（零提示音），并为非自动还原拷贝新增 **30 秒智能自毁清理**（仅存 SHA-256 摘要与序列号，零明文滞留内存，到期仅当剪贴板内容未变时静默清空）。

---

### 🔒 Security Architecture Hardening & Vault Refactor (English)
- **Single-Choke-Point `VaultSessionGate` & Proactive DEK Expiry**:
  - Moved lock-policy ownership and session lifetime enforcement into a private `VaultSessionGate` inside `VaultStore`, making it impossible at compile time for any read, write, archive export, passphrase attachment, or keyring caching operation to bypass timeout checks or resurrect expired sessions (#31, thanks `@3151568897`);
  - Separated explicit user-triggered actions (which renew idle expiration only while active) from passive background/render reads (`publish_snapshot` row sync, TOTP countdown repaints, and status queries), eliminating silent infinite timeout extension from routine clipboard activity;
  - Added ~2-second proactive background expiry scrubbing and immediate re-validation on settings tightening to zero expired DEKs without waiting for user input, and removed unused legacy plaintext `list_entries` / `get_entry` APIs.
- **Atomic Cross-Platform Confidential Clipboard Markers & 30s Auto-Clear Scrubbing**:
  - Promoted `ClipboardSensitivity::Confidential` to a first-class property on `ClipboardWriteBatch` backed by a shared read/write privacy marker SSOT and round-trip symmetry tests (#32, thanks `@3151568897`);
  - Emits standard OS privacy exclusion markers atomically within each platform's single clipboard write transaction: Windows (`ExcludeClipboardContentFromMonitorProcessing`, `Clipboard Viewer Ignore`, `CanIncludeInClipboardHistory = 0`, `CanUploadToCloudClipboard = 0`), macOS (`org.nspasteboard.ConcealedType`, `TransientType`, `AutoGeneratedType`), and Linux X11 (`x-kde-passwordManagerHint = "secret"`), while fixing Linux Wayland's `has_confidential_marker()` probe;
  - Routed autofill credentials, degraded copy-only autofill, manual copy-password, and copy-TOTP through a silent confidential channel backed by a digest-only 30-second auto-clear scrubber that clears the clipboard only if its sequence number and SHA-256 digest remain unchanged.

## [v0.8.6] - 2026-12-11

### 🐛 紧急热修
- **修复 Linux `v0.8.5` 启动 3~4 秒后触发工作集清理导致段错误退出的严重回归**：
  - 将 Linux 工作集扫描从 `/proc/self/maps` 升级为 Fail-Closed 的 **`/proc/self/smaps`** 物理脏页校验，仅当内核明确报告 `Private_Dirty == 0`、`Anonymous == 0` 且 `Rss > 0` 的纯文件段（如 Mesa / `libLLVM.so` 干净代码段与字体缓存）才允许执行 `MADV_DONTNEED`；
  - 对所有包含动态链接器重定位指针的 **ELF Full RELRO（`.data.rel.ro` `r--p` 私有脏页）** 与 `rw-p` 私有堆一律改走 100% 无损的 `MADV_PAGEOUT`，彻底杜绝抹除 GOT / vtable 重定位表导致的 `SIGSEGV`（#22，感谢 `@sxqsfun` 第一时间提供实测日志）；
  - 将 `trim_process_working_set()` 直接接入原生启动烟雾测试（`--smoke-test`），在两次开窗渲染之间由 Linux CI 真实内核实弹验证，永久防止此类回归再次流出。
- **修正 Linux Wayland Host Portal 注册接口名**：将 `xdg-desktop-portal` 非沙盒客户端注册接口由误写的 `org.freedesktop.portal.Registry` 更正为 Freedesktop 官方标准 **`org.freedesktop.host.portal.Registry`**，并提升注册日志可见性便于排查（#22）。

---

### 🐛 Hotfix (English)
- **Fixed Linux Startup Crash 3–4s After Launch in `v0.8.5` (ELF Full RELRO Protection)**:
  - Replaced `/proc/self/maps` permission-only checks with a fail-closed **`/proc/self/smaps`** scanner that issues `MADV_DONTNEED` strictly when the Linux kernel confirms `Private_Dirty == 0`, `Anonymous == 0`, and `Rss > 0`;
  - Routed ELF Full RELRO `.data.rel.ro` (`r--p` copy-on-write GOT/vtable relocations) and private writable heaps exclusively through lossless `MADV_PAGEOUT`, eliminating post-trim `SIGSEGV` crashes (#22, thanks `@sxqsfun`);
  - Wired `trim_process_working_set()` directly into the `--smoke-test` window reopen cycle so the Linux CI runner verifies live kernel working-set reclamation before every release.
- **Fixed Wayland Host Portal Registry D-Bus Interface Name**: Corrected the unsandboxed portal app-ID registration interface to **`org.freedesktop.host.portal.Registry`** and surfaced registration outcomes at `info`/`warn` log levels (#22).

## [v0.8.5] - 2026-12-11

### 🐛 问题修复与性能优化
- **Linux 待机内存全 VMA 双级工作集清空（`MADV_DONTNEED` + `MADV_PAGEOUT`）**：
  - 彻底拆分 `SystemBackend::trim_allocator_caches`（窗口活跃期抓图/OCR/定时任务仅清理 `mimalloc` + `malloc_trim(0)`）与 `SystemBackend::trim_process_working_set`（启动静默、关窗 200ms 后与深度待机无条件执行全量工作集回收）；
  - 对全部干净磁盘只读/代码段（含 Mesa / `libLLVM.so` / 显卡驱动 / 可执行段 / 系统字体与缓存）执行 `MADV_DONTNEED` 卸载 `RssFile`，对非活跃栈私有可写段（匿名堆与 `.so` 写时复制脏页）执行无损 `MADV_PAGEOUT` 换出至 `zram`/Swap，在保持热键毫秒级秒开的同时大幅压缩 Linux 待机驻留内存（#22，感谢 `@sxqsfun` 持续测试反馈）。
- **Linux Wayland 全局快捷键 `app_id` 注册与托管桌面条目自愈**：在建立 XDG Desktop Portal `GlobalShortcuts` / `RemoteDesktop` 会话前，自动确保存在隐藏的（`NoDisplay=true`、`StartupWMClass=clipboardx`）用户级 `dev.clipboardx.ClipboardX.desktop`（挪动便携目录或升级新版 `.AppImage` 时自动刷新 `Exec=`，绝不覆盖系统包或用户手写条目），并在同一 D-Bus 连接首条调用 `org.freedesktop.portal.Registry.Register("dev.clipboardx.ClipboardX", {})`，解决裸二进制 / AppImage 运行报 `An app id is required` 的问题（#22）。
- **跨平台 CJK UI 字体动态自适应匹配**：首次注册字体时按优先级动态探测 `cx.text_system().all_font_names()` 并缓存真实已安装的 CJK 字体家族（Arch / CachyOS / Ubuntu 自动命中 `Noto Sans CJK SC`，同步兼容 `Source Han Sans`、`PingFang SC`、`HarmonyOS Sans SC`、`MiSans`、`Sarasa`、`Microsoft YaHei UI`、文泉驿及内嵌 `Inter`），彻底消除 Linux 下反复打印 `failed to load font "Noto Sans SC"` 警告与无谓字体回退扫描（#22）。
- **修复 Linux X11 双通道图片粘贴把临时 PNG 重新录入为文件历史**：统一全平台 `write_batch` 经 `execute_suppressed_write_batch` 同步登记主负载与 `staged_file_paths`（原始及 URI 往返规范化后）双指纹；并在 X11 监听端记录自身 `CLIPBOARD` Selection Owner 窗口句柄，直接跳过本进程自写回读（#29，感谢 `@DabengBa` 精准定位）。
- **修复 Linux 文件粘贴/拖出/文件管理器定位误把字面反斜杠 `\` 编码为目录分隔符 `/`**：将全仓 3 处 `file://` URI 编码器（剪贴板 `text/uri-list`、X11 XDND 拖出、D-Bus `FileManager1`）收口至唯一 SSOT `encode_local_path_to_file_uri`，仅对明确 Windows 盘符/UNC 路径规范化 `\`，完整保留 POSIX 路径中的字面反斜杠（编码为 `%5C`）与合法尾随空格（编码为 `%20`），确保 `encode ↔ parse` 100% 往返无损（#30，感谢 `@DabengBa` 精准定位）。
- **AppImage 补齐 256×256 PNG `.DirIcon` 与 Bug 反馈模板优化**：在发版流水线自动生成并校验证书级 PNG 魔数的 `AppDir/.DirIcon` 以满足 AppImageHub 收录规范；同步升级 GitHub Bug Report 模板，优先引导通过 **设置 → 关于 → 环境诊断与运行日志** 一键 **「复制诊断报告」** 与 **「打开日志目录」**。

---

### 🐛 Bug Fixes & Performance (English)
- **Linux Dual-Tier Full-VMA Standby Working-Set Reclamation (`MADV_DONTNEED` + `MADV_PAGEOUT`)**:
  - Separated `SystemBackend::trim_allocator_caches` (allocator-only `mi_collect` + `malloc_trim(0)` during active capture/OCR/maintenance) from `SystemBackend::trim_process_working_set` (unconditional full VMA reclamation on startup trim, post-hide, and deep standby);
  - Evicts clean non-writable disk-backed mappings (including Mesa/`libLLVM.so`, executable text/rodata, system fonts, and caches) via `MADV_DONTNEED` and losslessly pages out idle private writable `rw-p` heaps and `.so` copy-on-write data segments via `MADV_PAGEOUT`, sharply lowering Linux standby RSS while preserving instant hotkey summon (#22, thanks `@sxqsfun`).
- **Wayland Portal `app_id` Registration & Managed Hidden `.desktop` Self-Healing**: Before opening `GlobalShortcuts` / `RemoteDesktop` portal sessions, atomically creates or refreshes a hidden (`NoDisplay=true`, `StartupWMClass=clipboardx`) ClipboardX-managed user-level `dev.clipboardx.ClipboardX.desktop` (preserving system and hand-authored entries) and calls `org.freedesktop.portal.Registry.Register("dev.clipboardx.ClipboardX", {})` on the new D-Bus connection, fixing `An app id is required` for bare tarballs and AppImages (#22).
- **Dynamic Cross-Platform CJK UI Font Resolution**: Probes `cx.text_system().all_font_names()` once during font registration to select and cache the highest-priority installed UI font family (automatically matching `Noto Sans CJK SC` on Arch/CachyOS/Ubuntu as well as `Source Han Sans`, `PingFang SC`, `HarmonyOS Sans SC`, `MiSans`, `Sarasa`, `Microsoft YaHei UI`, WenQuanYi, and embedded `Inter`), eliminating missing `Noto Sans SC` warnings and fallback scans (#22).
- **Fixed X11 Dual-Channel Image Paste Re-Ingesting Staged Temp PNG as Files History**: Unified all platform `write_batch` implementations onto `execute_suppressed_write_batch` (registering both primary and staged `Files` fingerprints on sequence-less backends) and tracked `SELF_SELECTION_OWNER_WINDOW` in X11 watcher loops to skip self-owned `CLIPBOARD` notifications (#29, thanks `@DabengBa`).
- **Preserved Literal POSIX Backslashes (`%5C`) & Trailing Spaces (`%20`) in `file://` URI Encoders**: Consolidated clipboard `text/uri-list`, X11 XDND drag-out, and D-Bus `FileManager1` URI encoders onto a single SSOT `encode_local_path_to_file_uri` that only normalizes `\` on explicit Windows drive/UNC paths while percent-encoding literal POSIX backslashes as `%5C` and preserving trailing spaces for lossless round-tripping (#30, thanks `@DabengBa`).
- **AppImageHub-Compliant 256×256 PNG `.DirIcon` & UI Diagnostics Issue Template**: Added automated 256×256 PNG `.DirIcon` generation and PNG-header validation to the Linux AppImage release job (backed by an architecture axiom), and updated the GitHub Bug Report template to highlight one-click **Settings → About → Diagnostics & Runtime Logs** (**Copy Diagnostic Report** / **Open Logs Folder**).

## [v0.8.4] - 2026-12-10

### 🐛 问题修复与体验优化
- **Windows 便携版免装 VC++ 运行库开箱即用（`+crt-static` 零外部 DLL 依赖）**：为 Windows 构建启用静态 Visual C++ 运行时链接并在发版流水线加入 PE 导入表门禁校验，彻底消除对外部 `VCRUNTIME140.dll` / `VCRUNTIME140_1.dll` 的动态依赖，在无安装权限、无外网的内网云桌面 / VDI 环境中解压即可直接运行（#26，感谢 `@penghuichou` 反馈）。
- **复制 / 粘贴微音效升级为独立应用音频通道并对齐全入口**：
  - Windows 端将旧式 `PlaySoundW` 升级为带 `60 秒` 空闲租约的原生 `WinMM waveOutOpen` 应用级独立 PCM 输出流（默认关闭时保持 `0` 线程、`0` 句柄、`0` 内存），搭配 `45ms` `-84 dBFS` 亚听觉唤醒导引波与清脆上扬双音，彻底解决 Intel 智音技术（SST）/ 蓝牙 / HDMI 声卡 D3 省电休眠吞掉短音及专注助手（`QUNS_BUSY`）静默压制提示音导致“时响时不响”的问题；
  - 统一收口全应用复制与粘贴发声门面——外部复制、面板快捷键、单击列表项、双栏/悬停卡/右键菜单/保险箱/贴纸/取色器所有鼠标复制按钮、顺序粘贴队列以及鼠标拖出条目粘贴（`NativeDragOutcome::Dropped`）100% 行为一致。
- **修复悬浮胶囊在专注助手或最大化办公窗口下被误判全屏而自动隐藏**：重写 Windows `is_fullscreen_app_active` 检测逻辑，剔除易被系统勿扰模式与最大化窗口触发的 `QUNS_BUSY`，改为仅在 `D3D 独占全屏 / 演示模式` 或非桌面/非任务栏且非带框标准最大化窗口真实几何完整覆盖所在显示器物理 `rcMonitor` 时才隐藏边缘胶囊。
- **修复窗口盲拖拽锁跨次残留偶发吞掉鼠标点击**：在鼠标释放后的移动帧自动重置 `WindowInputArbiter` 的 `last_drag_consumed` 状态，并为所有开关卡片、分段胶囊、操作栏按钮与悬停预览浮窗补齐按下护栏与冒泡隔离，确保拖拽窗口或胶囊后的下一次鼠标点击 100% 确定性触发。
- **Linux Wayland / X11 冷字体 `RssFile` 文件映射内存自动卸载**：在 Linux 工作集回收路径新增 `/proc/self/maps` 只读非可执行冷资源扫描，对启动时 `fontdb` 全系统字体发现及着色器/Fontconfig 缓存映射执行页对齐 `madvise(..., MADV_DONTNEED)`，无需手动清理系统 Page Cache 即可自动归还百兆级冷字体驻留页（#22，感谢 `@sxqsfun` 反馈）。

---

### 🐛 Bug Fixes & UX Improvements (English)
- **Zero-DLL Portable Windows Executables (`+crt-static`)**: Enabled static Visual C++ CRT linkage for Windows MSVC targets with an automated PE import gate in the release pipeline, eliminating external `VCRUNTIME140.dll` / `VCRUNTIME140_1.dll` dependencies so portable builds launch out-of-the-box on locked-down enterprise VDI and cloud desktops (#26, thanks `@penghuichou`).
- **Leased Application-Session Windows Audio Cues & 100% Trigger Parity**:
  - Replaced legacy `PlaySoundW` on Windows with a lazy `60s`-leased `WinMM waveOutOpen` application audio stream (`0` threads, `0` handles, and `0` buffers when disabled) and a `45ms` `-84 dBFS` sub-audible codec wakeup pilot ahead of crisp ascending two-tone chimes, eliminating cutoffs caused by Intel Smart Sound Technology (SST) / Bluetooth / HDMI D3 idle sleep and Windows Focus Assist (`QUNS_BUSY`) notification suppression;
  - Unified sound-cue dispatch across external copies, panel shortcuts, row clicks, all mouse copy buttons (dual-pane preview, hover card, context menu, vault, stickers, color picker), sequential paste queues, and completed native drag-out drops (`NativeDragOutcome::Dropped`).
- **Accurate Windows Fullscreen Capsule Auto-Hide Detection**: Removed `QUNS_BUSY` false positives from `is_fullscreen_app_active`, hiding the docked capsule only during exclusive D3D fullscreen, presentation mode, or non-desktop/non-taskbar/non-captioned-maximized foreground windows covering the full physical `rcMonitor`.
- **Eliminated Stale Blind-Drag Click Latch Swallowing Mouse Clicks**: Automatically cleared `WindowInputArbiter`'s post-drag latch on released pointer motion and isolated press propagation across Bento switch cards, segmented tracks, action-dock buttons, and hover-preview popups.
- **Linux Cold Font `RssFile` Mapping Eviction via `MADV_DONTNEED`**: Extended `trim_glibc_working_set()` to scan `/proc/self/maps` and apply `madvise(..., MADV_DONTNEED)` across strictly read-only, non-executable system font, Fontconfig, shader-cache, and `.blob` mappings after startup font discovery and on standby (#22, thanks `@sxqsfun`).

## [v0.8.3] - 2026-12-10

### ✨ 新功能与交互升级
- **左上角品牌图标悬停图钉「临时固定窗口」**：保持顶栏右侧仅两个功能按钮的极简布局，直接复用左上角 `26×26` 品牌图标槽位——平时显示品牌 Logo，鼠标悬停时切换为图钉图标，点击即可临时钉住面板（切换外部窗口与点击外部均保持置顶常显不收起），再次点击图钉或按 `Esc` 即可解除固定。
- **可选的零依赖「复制 / 粘贴微音效」反馈**：在「设置 → 常规与粘贴」新增「复制微音效」与「粘贴微音效」两个独立开关（全平台默认关闭，开启时即时试听）；采用纯内存程序化合成的无爆音微音效（复制 `34ms` 清脆微点击音、粘贴 `46ms` 上行双音提示）与 `75ms` 无锁防连响节流，分别通过 Windows `PlaySoundW`、macOS `NSSound` 及 Linux `pw-play` / `paplay` / `aplay` 零阻塞播放，密码保险箱与隐私排除拷贝全程静默（#25，感谢 `@kabuka7777` 建议）。

### 🐛 问题修复与性能优化
- **大批量图片清除/删除零卡死重构（单事务批量算子 + 部分覆盖索引 GC + 异步后台执行）**：彻底根治在分类标签页或双栏批量模式下清除数百张图片记录时 UI 主线程卡死无响应的问题——为 `clip_items(blob_ref)` 与 `clip_items(thumb_ref)` 补齐非空部分覆盖索引以彻底消除文件引用计数 GC 的全表扫描，新增单事务批量删除/批量分组/批量恢复与有界撤销快照预算（`<= 64` 条且总二进制 `<= 32 MiB`），单批操作仅发布 `1` 次渲染快照，并将批量删除、范围清空、全局清空与磁盘空间回收全面迁入后台执行器，UI 点击当帧即时响应零阻塞。
- **修复无抢焦覆盖层（`PassiveOverlay`）下点击双栏「批量管理」及弹出层闪退消失**：在 `cbx-shell-fsm` 提炼 `should_dismiss_transient_popovers_on_poll` 纯函数并在异步焦点晋升时附加过渡抑制窗，修复面板处于默认无抢焦 `PassiveOverlay` 常态（`now_focused == false`）时被 `30ms` 焦点轮询误触 `dismiss_transient_popovers` 导致点击顶栏「批量管理」、分组下拉菜单或确认弹窗闪一下即自动关闭的问题；同时在临时钉住窗口期间保留双栏批量管理与已勾选状态。
- **macOS 全局快捷键唤起面板置顶与 `AutoHide` 失焦收起修复**：修复 macOS 下按全局快捷键唤起历史面板时被当前前台窗口遮挡，以及开启「自动隐藏」后点击外部应用窗口不自动收起的问题；在 `cbx-shell-fsm` 统一收敛 `resolve_visible_panel_topmost` 置顶层级仲裁，并在 `cbx-platform-macos` 统一 `order_panel_front_and_make_key` 与可见面板 `keyWindow` 归属判定（#23, PR #24，感谢 `@Korov` 贡献与反馈）。
- **Linux Wayland（`niri` / `Hyprland` / `Sway`）待机内存深度瘦身**：
  - 新增 `PlatformCapabilities.edge_capsule_docking` 平台能力探针，在不支持边缘胶囊停靠的 Wayland 会话下自动以 `AutoHide` 运行（不覆盖用户落盘配置），收起面板时直接销毁 `WaylandWindow` 以彻底释放 `wl_surface`、Vulkan 交换链帧缓冲与 `WgpuRenderer` 纹理图集；
  - 将内嵌 UI 字体改为首次开窗前惰性注册，消除 `--minimized` 静默自启时的早期字体内存驻留；
  - 隐窗 `200ms` 后立即执行 `mi_collect(true)` 与 `malloc_trim(0)` 双层工作集修剪，主动将 Rust `mimalloc` 空闲段与 C 堆物理页归还内核（#22，感谢 `@sxqsfun` 反馈）。

---

### ✨ What's New & UX Upgrades (English)
- **Top-Left Brand Slot Hover-to-Pin Temporary Window Lock**: Preserved the clean two-button top-right header chrome by reusing the top-left `26×26` brand icon slot—displaying the brand logo at rest, morphing into a pin button on hover, and locking the panel topmost across external focus switches when pinned (click again or press `Esc` to unpin).
- **Zero-Dependency Opt-In Copy & Paste Micro-Sound Cues**: Added independent **Copy Micro-Sound** and **Paste Micro-Sound** toggles under **Settings → General & Paste** (disabled by default across all platforms, with instant preview on enable and a `75ms` lock-free cooldown; muted automatically for Vault and privacy-excluded copies), backed by procedural click-free WAV synthesis (`34ms` copy droplet click, `46ms` paste ascending chime) over native WinMM `PlaySoundW`, AppKit `NSSound`, and non-blocking Linux `pw-play` / `paplay` / `aplay` (#25, thanks `@kabuka7777`).

### 🐛 Bug Fixes & Performance (English)
- **Zero-Freeze Bulk Image Clear & Delete (Single-Transaction Batch Ops + Covering Partial-Index GC + Async Execution)**: Eliminated UI-thread hangs ("Not Responding") when clearing or deleting hundreds of image records by adding `WHERE IS NOT NULL` covering partial indexes on `clip_items(blob_ref)` and `clip_items(thumb_ref)` (zero full-table `SCAN` passes during blob reference GC), introducing single-transaction batch delete/group-assign/restore commands with bounded undo capture (`<= 64` items and `<= 32 MiB` aggregate blobs) that publish strictly one `RenderSnapshot`, and offloading all bulk clear, delete, and SQLite space-reclamation work onto `background_executor`.
- **Fixed Dual-Pane Batch Management & Popovers Flashing Closed Under `PassiveOverlay`**: Extracted `cbx-shell-fsm::should_dismiss_transient_popovers_on_poll` with an active-input promotion blur-suppression grace window so periodic `30ms` focus polls never mistake `PassiveOverlay`'s expected `now_focused == false` steady state for focus loss, and preserved active batch-selection state while the panel is temporarily pinned.
- **macOS Summoned Panel Front-Ordering & `AutoHide` Blur Dismissal**: Fixed summoned history panels opening behind the active application window on macOS and restored `AutoHide` dismissal on external window activation; unified visible panel z-order arbitration via `cbx-shell-fsm::resolve_visible_panel_topmost` and consolidated AppKit `order_panel_front_and_make_key` + visible `keyWindow` ownership checks (#23, PR #24, thanks `@Korov`).
- **Linux Wayland (`niri` / `Hyprland` / `Sway`) Idle Memory Reduction**:
  - Added `PlatformCapabilities.edge_capsule_docking` so Wayland sessions without edge-docking protocol support resolve blur behavior to `AutoHide` without mutating saved config, tearing down `WaylandWindow`, `wl_surface`, Vulkan swapchains, and `WgpuRenderer` texture atlases whenever the panel closes;
  - Deferred bundled font registration until right before the first window opens, keeping `--minimized` background autostart lean;
  - Triggered immediate `200ms` post-hide `mi_collect(true)` + `malloc_trim(0)` purging to return idle `mimalloc` segments and C heap pages to the OS kernel (#22, thanks `@sxqsfun`).

## [v0.8.2] - 2026-12-09

### ✨ 新功能与核心交互重构
- **两态无抢焦覆盖层（`PassiveOverlay` / `ActiveInput`）与瞬态弹窗保护**：彻底移除旧版按窗口类名猜测瞬态弹窗的启发式补丁，所有历史面板唤起（快捷键、鼠标长按、小胶囊展开）默认运行于零抢焦覆盖层模式——在 IntelliJ IDEA `Search Everywhere`、VS Code `Quick Open`、浏览器扩展浮窗或 Raycast 等失焦即隐的输入框上按快捷键呼出时，原输入框全程保持存活且不被顶掉；支持方向键/回车/面板快捷键与打字即搜无缝导航，仅在点击搜索框/编辑框、按 `Ctrl/Cmd+F` / `F2` / `Ctrl/Cmd+E` 或直接输入搜索字符时自动按需晋升至 `ActiveInput` 挂载完整输入法（感谢 `@taozi` 反馈）。
- **支持收录文件管理器 `Ctrl+C` 复制的文件并随时复用直贴**：解除旧版对资源管理器（Explorer / Finder / Nautilus / Dolphin）复制文件列表的硬编码拦截，默认支持收录单批 `1 ~ 256` 个本地复制文件进入「文件」分类（可在「设置 → 账号与隐私」按需开关），普通点击或 `Enter` 执行原生文件对象直贴，`Shift+Enter` 直接粘贴换行分隔的文件绝对路径纯文本（感谢 `@XianYuDaXian` 反馈）。

### 🐛 问题修复
- **统一面板快捷键单一事实源（SSOT）与收藏移出提示**：彻底统一键盘路由与单栏/双栏右键菜单角标——`Ctrl/Cmd+T` 贴到屏幕（置顶桌面贴纸）、`Ctrl/Cmd+P` 固定到顶部、`Ctrl/Cmd+S` 加入/取消收藏、`Ctrl/Cmd+C` 仅复制到剪贴板；当开启「全部列表隐藏已收藏条目」并在非收藏页按 `Ctrl/Cmd+S` 收藏时弹出明确 Toast 提示去向，避免误以为条目丢失（感谢 `@taozi` 反馈）。
- **异构混合 DPI 双屏跨屏唤起零压扁物理几何求解**：重构两阶段不动点目标显示器优先物理几何求解器（`resolve_popup_physical_placement`），彻底修复在 200% 与 100% 缩放异构双屏下使用「记住上次位置」、「跟随输入光标」或跨屏展开小胶囊时窗口按错误屏幕 DPI 换算导致 UI 严重压扁变形的问题，并为 macOS 补齐目标坐标 `NSScreen.backingScaleFactor` 硬件级缩放探测（感谢 `@taozi` 反馈）。
- **macOS 悬浮胶囊幽灵阴影/末帧闪白消除与焦点排空直贴栅栏**：
  - 将 macOS 主窗口升级为与 Windows 对齐的 `14pt` 透明自绘阴影画布，用全透明 `[NSColor clearColor]`（`alpha = 0.0`）+ `setHasShadow: false` 覆盖工具包默认的 `0.0001` 微透明底色，并跳过非 DWM 合成器的收缩冻结幕布空等帧，彻底消除 macOS 小胶囊展开/收缩背后的 `336×440` 原生大阴影残框、静止态边角灰影及收缩落地第 21 帧空壳闪白；
  - 精确追踪 macOS `NonactivatingPanel` 的 `keyWindow` 持有状态，在点击条目直贴前同步隐藏左侧悬停预览浮卡、主动释放自身 `keyWindow` 并调用 macOS 14+ `yieldActivationToApplication:`，在 `is_macos_target_ready_for_paste` 确认目标编辑器真正重获键盘路由后再注入合成 `⌘V`，修复点击胶囊条目发出了 `⌘V` 却粘贴不进目标编辑器的问题（感谢 `@wyztony` 反馈）。
- **双栏拖拽缩放防回弹跳动与单栏切换即时提交**：实现阶段感知的动态原生最小追踪尺寸（Windows `WM_GETMINMAXINFO` / macOS `contentMinSize`：胶囊与变形期 `38×38`、单栏 `280×320`、双栏与设置页 `560×320`），修复双栏缩窄越过 `560px` 边界松手回弹跳动、拖左/上边框后未保存新坐标导致下次呼出跳回原位的问题；将双栏收拢单栏的领域状态改为第 0 帧同步提交落盘，彻底修复「展开双栏 → 收缩单栏 → 立即缩成胶囊 → 再悬停展开仍显示双栏」的状态回退。
- **`Win+V` 智能混合触发防误缩回加固**：将智能混合模式默认长按速览阈值从 `260ms` 提升至 `500ms`（自动平滑迁移旧默认 `260ms`，保留用户自定义值），一旦在面板内产生按键或点击交互即解除松手自动收起，并将 Windows 开始菜单掩码键升级为成对原子 `KEYDOWN + KEYUP` 注入，消除偶发按 `Win+V` 展开后立即缩回的问题。

---

### ✨ What's New & Core Interaction Redesign (English)
- **Two-State Non-Activating Overlay (`PassiveOverlay` / `ActiveInput`)**: Replaced fragile Win32 class/style transient-popup heuristics with an explicit two-state focus architecture. Every history summon now opens in `PassiveOverlay` without stealing OS foreground activation—keeping focus-sensitive external popups such as IntelliJ IDEA `Search Everywhere`, VS Code `Quick Open`, browser extension popups, and Raycast alive—while routing arrow keys, shortcuts, and type-to-search seamlessly and promoting to `ActiveInput` on demand when clicking an input, pressing `Ctrl/Cmd+F` / `F2` / `Ctrl/Cmd+E`, or typing a search query (thanks `@taozi`).
- **Capture & Re-Paste Files Copied in File Managers**: Enabled bounded file-list capture (`1..=256` files per copy, configurable under **Settings → Account Vault & Privacy**) from Explorer, Finder, Nautilus, Dolphin, and other desktop file managers into the **Files** tab; pressing `Enter` or clicking re-pastes native file objects, while `Shift+Enter` pastes newline-separated file paths as plain text (thanks `@XianYuDaXian`).

### 🐛 Bug Fixes (English)
- **Unified Panel Shortcut SSOT & Favorite Move Toast**: Unified keyboard routing and context-menu shortcut badges on `cbx-model::ShortcutAction` (`Ctrl/Cmd+T` Pin to Screen desktop sticker, `Ctrl/Cmd+P` Pin to Top, `Ctrl/Cmd+S` Favorite, `Ctrl/Cmd+C` Copy Only) and added an explicit clarifying Toast when favoriting an item moves it out of the filtered **All** timeline (thanks `@taozi`).
- **Target-Monitor-First Mixed-DPI Multi-Display Placement**: Built a two-stage fixed-point physical placement solver (`resolve_popup_physical_placement`) paired with per-point `NSScreen.backingScaleFactor` probing so summoning via **Remember Last**, **Follow Caret**, or cross-monitor capsule expansion across heterogeneous 200% / 100% displays never squashes or mis-scales the UI (thanks `@taozi`).
- **macOS Transparent Custom-Shadow Chrome & Key-Window Drain Paste Gate**:
  - Enabled `14pt` transparent custom-shadow margins on macOS with zero-alpha `[NSColor clearColor]` + `setHasShadow: false` and single-step `!atomic_window_transition` capsule landing, eliminating WindowServer `336×440` ghost shadow frames, resting capsule corner artifacts, and frame-21 blank capsule flashes;
  - Tracked `NonactivatingPanel` key-window ownership, synchronously hid hover preview popups and yielded focus (`relinquish_own_window_focus` + macOS 14+ `yieldActivationToApplication:`), and gated synthetic `Cmd+V` emission on `is_macos_target_ready_for_paste` so capsule paste clicks reliably reach the target editor (thanks `@wyztony`).
- **Stage-Aware Native Min-Track Resize & Frame-0 Compact State Commit**: Enforced dynamic stage-aware native minimum track sizes (`38×38` capsule/morph, `280×320` slim, `560×320` dual/settings) with resting origin persistence after left/top border drags to eliminate dual-pane resize bounce and origin jumps; committed compact-mode transitions synchronously at frame 0 so collapsing dual-pane to slim and immediately parking into the mini-capsule never reverts to dual-pane on re-expand.
- **`Win+V` Hybrid Trigger Anti-Collapse Hardening**: Raised the default `SmartHybrid` hold-to-peek threshold from `260ms` to `500ms` (migrating legacy `260ms` defaults without overriding custom values), disarmed release auto-hide upon any panel interaction, and emitted paired atomic `KEYDOWN + KEYUP` Win-menu mask events to eliminate intermittent immediate collapse after pressing `Win+V`.

## [v0.8.1] - 2026-12-09

### ✨ 新功能与核心体验升级
- **自定义数据存储目录与无锁跨盘原子迁移**：在「设置 → 数据与备份」新增数据存储位置管理卡片，支持一键打开当前目录、选择自定义存储文件夹（如 `D:\ClipboardXData`）并在重启进程锁释放前完成 SQLite WAL 刷盘、跨盘全量复制校验、故障自动回滚与原目录清理；当目标目录已存在历史数据时支持无损直接挂载，亦可随时一键迁回系统默认路径。
- **零系统盘留痕绿色便携模式（Portable Mode）**：在可执行文件同级目录（含 Linux `$APPIMAGE` 所在目录、macOS `.app` 所在父目录）放置 `clipboardx.portable` 或 `portable` 标记文件后，所有历史库、加密保险箱、缩略图、OCR 插件与日志均 100% 写入同级 `./data/` 目录，不在 C 盘或系统用户目录创建任何文件；同时支持 `--data-dir <PATH>` 启动参数与 `CLIPBOARDX_DATA_DIR` 环境变量覆盖。
- **「设置 → 关于」一键复制脱敏诊断报告与打开日志目录**：新增可视化环境诊断与运行日志卡片，支持无需命令行一键复制零隐私脱敏 JSON 诊断报告（内置自写防回环抑制不污染剪贴板历史，并附带存储目录模式与脱敏后的全局快捷键冲突原因）以及直接在系统文件管理器中打开本地滚动日志目录。

### 🐛 问题修复
- **macOS 辅助功能权限引导与自动粘贴提示闭环**：修复在 macOS 新装或 ad-hoc 签名版本升级后（系统因二进制签名变更使旧辅助功能授权失效）点击条目静默跳过自动粘贴且无提示的问题；现自动触发 macOS 原生辅助功能授权引导弹窗（带 30 秒防连点冷却）并弹出明确引导 Toast，用户在「系统设置 → 隐私与安全性 → 辅助功能」重新勾选后无需重启即时恢复自动直贴。
- **待机外部前台窗口跟踪与全局主热键冲突提醒**：修复进入静默待机层后切换外部目标软件再通过菜单栏/小胶囊手动唤起时目标前台窗口未实时更新的问题（同时在窗口令牌未变化时跳过冗余跨进程元数据查询以保持零待机开销）；启动时若主唤起快捷键（如 `Cmd+Shift+V` / `Alt+V`）被其他应用占用，立即弹出 Toast 提醒更换；修复局部字段缺失的 `config.toml` 在非 Windows 平台回落 Windows 默认热键的问题。

---

### ✨ What's New & Core UX Upgrades (English)
- **Custom Data Storage Directory & Lock-Free Cross-Volume Migration**: Added a Data Storage Location card under **Settings → Data & Backup** supporting one-click folder reveal, custom directory selection (e.g. moving off `C:` to another drive), pre-lock startup migration after clean SQLite WAL truncation with full verification and automatic rollback on failure, direct non-destructive attachment to existing datasets, and one-click restoration to the OS default path.
- **Zero-System-Drive Portable Mode**: Placing a `clipboardx.portable` or `portable` marker next to the executable (including the host folder of a Linux `$APPIMAGE` or parent directory of a macOS `.app` bundle) stores all databases, blobs, thumbnails, OCR plugins, and logs strictly inside `./data/` without touching the system user profile; also added `--data-dir <PATH>` CLI flag and `CLIPBOARDX_DATA_DIR` environment variable overrides.
- **One-Click Privacy-Redacted Diagnostics & Logs Folder in Settings → About**: Added **Copy Diagnostic Report** (using self-write suppression so clipboard history stays clean, enriched with storage source provenance and home-redacted hotkey conflict diagnostics) and **Open Logs Folder** buttons across Windows, macOS, and Linux.

### 🐛 Bug Fixes (English)
- **macOS Accessibility Authorization Prompt & Paste Feedback Loop**: Fixed silent auto-paste skips when macOS Accessibility trust is missing or invalidated after an ad-hoc signed upgrade; ClipboardX now invokes `AXIsProcessTrustedWithOptions` (with a 30s cooldown) to trigger the native macOS Accessibility prompt alongside a localized guidance Toast, recovering live auto-paste immediately once re-authorized without restarting.
- **Standby Foreground Window Tracking & Toggle Hotkey Conflict Toast**: Fixed stale target foreground window tokens when switching external apps during quiet standby before manually opening ClipboardX from the menu bar or mini-capsule (while skipping redundant cross-process metadata IPC when the token is unchanged); surfaced an immediate Toast when the primary toggle shortcut conflicts with another app; ensured partial `config.toml` files backfill missing hotkey keys with OS-native defaults.

## [v0.8.0] - 2026-12-09

### ✨ 新功能与核心体验升级
- **零描边四级色阶 UI、按需焦点与浮窗协同重塑**：全面升级零描边四级色阶 Bento 视觉体系、内置 Inter 字体、单行紧凑/双行默认密度切换与 9 页分组设置中心；单栏模式升级为窗外独立圆角右键菜单（与悬停预览浮卡严格互斥零叠压，支持斜向三角瞄准走廊防误触与异行驻留 `200ms` 自动切换预览），悬停预览卡全类型支持滚轮连续缩放；顶栏搜索框改为严格按需获焦（仅鼠标点击搜索框或按 `Ctrl/Cmd+F` 才激活输入光标，彻底消除小胶囊悬停展开移开鼠标不缩回的问题）。
- **双栏批量管理、多标签 `#tag` 布尔检索与五维极速引擎**：双栏模式新增独立批量管理顶栏与右侧批量操作坞（「全选未固定」自动跳过置顶与收藏保护条目，支持原子批量删除 + 单步撤回、批量分组与合并粘贴）；新增条目多标签编辑器、快捷标签筛选条与 `tag:a tag:b|c` 布尔过滤，配合内存 SoA 热索引实现 FTS5 / 拼音 / 模糊 / 正则 / 标签五维毫秒级混合检索（5 万条历史基准门禁）。
- **顺序粘贴队列、13 种文本清洗/命名转换与按应用粘贴规则**：新增顺序粘贴队列（独立推进热键、连续录制模式、停靠小胶囊实时 `k/N` 进度角标）；右键菜单集成 13 种离线文本清洗与开发者命名风格转换（去首尾空白、压成单行、PDF 断行合并、去重排序、引号转义/反转义、`camelCase` / `PascalCase` / `snake_case` / `kebab-case` / `SCREAMING_SNAKE_CASE`）；新增按目标应用匹配的可视化粘贴格式/快捷键/延迟规则与鼠标长按原地唤起。
- **图片双通道粘贴、无损派生编辑与屏幕放大镜取色器**：默认支持图片双通道粘贴（同时写入内存图像与临时落盘 PNG 文件列表，无缝粘贴至终端、IDE 与各类聊天软件）；支持文本/富文本原地无损派生编辑并随时一键恢复原始多格式数据；新增独立置顶跟随的 `9×9` 屏幕放大镜像素取色器（支持 `1px` 方向键微调并自动复制记录 `#RRGGBB`）。
- **按需局域网扫码秒传与端到端加密（E2EE）WebDAV 增量同步（`cbx-sync`）**：新增零常驻端口的局域网二维码快传弹窗（打开即建临时令牌会话、关闭即刻释放端口，支持手机浏览器与桌面端双向传文本/文件）；新增基于客户端 `Argon2id` + `XChaCha20-Poly1305` 零知识加密与 HLC/UUIDv7 `sync_oplog` 的 WebDAV 多端增量同步（凭据密封于系统凭据库或本地加密密钥文件，`config.toml` 零明文）。

### 🏗️ 14-Crate 同异分离架构与存储解耦
- **历史库与密码保险箱解耦 + 72 小时待淘汰缓冲池**：将 `history.db` 升级为标准明文 SQLite 3 WAL + `1:N` 跨端多格式存储（内置 `v0.7.x` 加密历史库首次启动一次性崩溃安全影子解密平滑迁移，零历史丢失）并新增 **72 小时待淘汰缓冲池**（超限自动淘汰条目先进入缓冲池，72 小时内可在设置页一键全量恢复或立即彻底清除）；`vault.db` 保持强制 `Argon2id` + `XChaCha20-Poly1305` + `SQLite3MC` 全量加密，并新增离线 `TOTP` 动态验证码与分类筛选。
- **14-Crate 三层同异分离与强架构公理门禁**：全仓收敛为 14 个高内聚 Crate，三端 `unsafe` 严格隔离于 `cbx-platform-{win,macos,linux}` 的 8 个零横向互调故障域单文件，窗口外壳与焦点仲裁抽离为纯函数状态机 `cbx-shell-fsm`，强制执行单文件 `<= 1,500` 行零豁免、零 `#[allow(clippy::*)]`、应用层零 `rusqlite` / 零 `target_os` 及中英文语言包 100% 键与占位符对称。

### 🛡️ 跨端稳定性、安全与防回归加固
- **闪借去噪、防崩隔离舱与三端深度加固**：新增 `300ms` 瞬态剪贴板借用自动撤回（过滤划词翻译等工具短暂改写剪贴板造成的噪音记录）、同文本富格式渐进无损合并、不可信富文本解析 `catch_unwind` 隔离舱、UNC 网络共享路径零阻塞探测、Linux Wayland EIS 原生粘贴与 Portal 异步热键、Wayland 无边框窗口零 Vulkan 管线三重重建与 XWayland 桥接对齐（#21，感谢 `@DabengBa` 贡献）、全屏或无边框截图遮罩退出后小胶囊原地无激活静默恢复、Windows 跨屏 DPI 弹窗精准落位与子类化句柄防泄漏，以及 `--diagnose` 隐私脱敏诊断输出。

---

### ✨ What's New & Core UX Upgrades (English)
- **Borderless 4-Tier Tonal UI, Opt-In Search Focus & Popup Coordination**: Redesigned borderless 4-tier tonal Bento surfaces with bundled Inter typography, compact single-line / two-line row density, and a 9-page grouped Settings Center; upgraded slim mode to a standalone borderless external context-menu window (strictly mutually exclusive with hover preview popups, protected by a diagonal hover-aim triangle corridor with `200ms` dwell handover across rows) and continuous scroll-wheel zoom across all hover preview card types; made search input focus strictly opt-in (focused only on explicit click or `Ctrl/Cmd+F`, eliminating unexpected hover-expanded capsule lockups).
- **Dual-Pane Batch Management, Multi-Tag `#tag` Boolean Search & 5-Way Hybrid Engine**: Added a dedicated dual-pane batch management bar and right-pane batch dock ("Select All Unpinned" automatically protects top-pinned and favorited items, supporting atomic bulk delete with single-step undo, batch grouping, and merge-paste); added multi-tag editing, quick tag filter chips, and `tag:a tag:b|c` boolean queries backed by an in-memory SoA `HotIndex` and 5-way hybrid search (FTS5, Pinyin, fuzzy, regex, and tags, benchmark-gated at 50k items).
- **Sequential Paste Queue, 13 Text Transforms & Per-App Paste Rules**: Added a sequential paste queue with dedicated advance hotkey, live capture recording, and standby capsule `k/N` progress badge; integrated 13 offline text-cleaning and developer case transforms (`camelCase`, `PascalCase`, `snake_case`, `kebab-case`, `SCREAMING_SNAKE_CASE`, PDF line merge, deduplicate/sort, quote escape/unescape); added per-application paste format/shortcut/delay rules and mouse-button hold summon triggers.
- **Dual-Channel Image Paste, Lossless Derived Editing & Screen Magnifier Eyedropper**: Enabled dual-channel image paste by default (writing both in-memory bitmap data and a staged temporary PNG file path for terminals, IDEs, and chat apps); added in-place lossless `derived_text` editing with one-click restoration of original rich/native formats; added a native `9×9` screen magnifier color picker popup with `1px` arrow-key nudging and `#RRGGBB` capture.
- **Ephemeral LAN QR Quick Drop & Client-Side E2EE WebDAV Sync (`cbx-sync`)**: Added an on-demand LAN QR quick-drop modal with zero standby listening ports (ephemeral token session, immediate TCP port release on close, bidirectional mobile/desktop text & file transfer) and zero-knowledge client-side `Argon2id` + `XChaCha20-Poly1305` WebDAV incremental `sync_oplog` synchronization (credentials sealed in OS keyring or encrypted local secret store with zero plaintext in `config.toml`).

### 🏗️ 14-Crate Architecture & Storage Decoupling (English)
- **Decoupled Plaintext History & Encrypted Vault + 72h Pending Eviction Buffer**: Decoupled `history.db` into standard plaintext SQLite 3 WAL with `1:N` multi-format storage (including automatic one-time crash-safe shadow decryption migration from `v0.7.x` encrypted `history.db`) and a **72-hour pending eviction buffer** (auto-pruned items remain restorable for 72 hours before physical purge); `vault.db` remains strictly encrypted with `Argon2id` + `XChaCha20-Poly1305` + `SQLite3MC` and gains offline `TOTP` code generation and category filtering.
- **14-Crate Fault-Domain Isolation & Automated Architecture Axioms**: Consolidated the workspace into 14 high-cohesion crates with per-OS `unsafe` strictly quarantined inside 8 non-cross-calling fault-domain files per platform (`cbx-platform-{win,macos,linux}`), extracted pure window/focus policies into `cbx-shell-fsm`, and enforced `<= 1,500` lines per file, zero `#[allow(clippy::*)]`, zero `rusqlite` / `target_os` in `cbx-app`, and 100% `zh-CN` / `en-US` locale symmetry.

### 🛡️ Cross-Platform Stability, Security & Anti-Regression Hardening (English)
- **Flash-Borrow Denoising, Parser Bulkheads & Cross-OS Hardening**: Added `300ms` transient clipboard borrow retraction, progressive same-plain rich-format merging, `catch_unwind` isolation bulkheads for untrusted rich payload parsing, non-blocking UNC share path handling, Linux Wayland EIS paste and XDG Portal async hotkeys, zero-rebuild Wayland borderless window initialization and XWayland own-window routing alignment (#21, thanks `@DabengBa`), silent non-activating mini-capsule restoration after fullscreen or screen-capture overlays, Windows multi-DPI transient popup placement, and privacy-redacted `--diagnose` environment self-checks.

## [v0.7.4] - 2026-12-07

### 🐛 问题修复
- **Linux Wayland 主面板设置稳定 `app_id`（#17 / PR #18）**：在 Wayland 会话中为主悬浮面板显式上报 `app_id = "clipboardx"`，并在 Niri / Hyprland / Sway 等 Wayland 合成器下支持按 `app_id` 配置浮动、位置与透明度等窗口规则；非 Wayland 桌面保持默认行为不变（感谢 `@DabengBa` 反馈与 PR #18 贡献）。
- **Windows 11 窗口句柄泄漏、日志泛洪与 `0xC0000409` 崩溃根治**：
  - 将 `clipboardx-platform-win` 中的单槽 `GWLP_WNDPROC` 静态变量重构为按 HWND 独立索引的子类化转发表，并在 `window.remove_window()` 异步销毁期间完整保留原 GPUI `WNDPROC` 直至 `WM_NCDESTROY` 转发完成才自动清理，彻底消除死句柄滞留 VSync 重绘列表引发的每日数百万行 `ERROR : 无效的窗口句柄。 (0x80070578)` 刷屏与后续闪退；
  - 将主面板、胶囊拖动、动画滑行与悬浮预览中所有触发同步 `WndProc` 的 Win32 定位/激活调用全部移出 GPUI `&mut App` / `&mut Context` 借用区间（通过 `cx.spawn` 配合单调代号异步执行），彻底根治启动期 `RefCell already borrowed` 刷屏及跨屏/重入触发的 `0xC0000409 / FAST_FAIL_FATAL_APP_EXIT` 崩溃；
  - 新增单会话 `16 MiB` 日志体积硬上限防盘满，注册脱敏 Panic Hook（仅落盘线程与源码 `file:line:column`，零剪贴板/密码泄漏），并将 `--smoke-test` 扩展至覆盖「开窗 → 子类化 → 异步销毁 → 二次开窗」完整生命周期。
- **Windows 剪贴板跨格式串台乱码根治（#19）**：
  - 新增 Windows 原生单锁原子剪贴板快照（单次 `OpenClipboard` 内连读 `CF_UNICODETEXT`、`HTML Format`、`Rich Text Format` 与 `CF_LOCALE`，并在锁内复核前后 `GetClipboardSequenceNumber()` 一致性与大小上限，抢锁失败或序列号漂移时触发退避重试而绝不降级回无锁读取）；
  - 实现确定性跨格式污染检测与三层自愈：精准识别 `CF_LOCALE`（如 `0x0804` → `ࠄ`）与 UTF-8 `CF_HTML` 头部（如 `Version:0.9...` → `敖獲潩...`）误按 UTF-16LE 解码的串台，先执行 `35ms / 60ms` 短退避重读，仍污染则从同快照 `CF_HTML` 无损提取真实可读纯文本，无可用回退时宁可跳过也绝不将乱码写入历史库，且对所有正常中英文单字保持零误杀（感谢 `@Sun1827` 详尽复现反馈）。

---

### 🐛 Bug Fixes (English)
- **Stable Wayland `app_id` for Main Panel (#17 / PR #18)**: Set `app_id = "clipboardx"` for the main floating panel on Wayland sessions so compositors such as Niri, Hyprland, and Sway can reliably match window rules, while leaving non-Wayland sessions unchanged (thanks to `@DabengBa` for reporting and contributing PR #18).
- **Windows 11 HWND Leak, Log Flood & `0xC0000409` Crash Fix**:
  - Replaced single-slot `GWLP_WNDPROC` statics in `clipboardx-platform-win` with a per-HWND subclass forwarding table that keeps each window's original GPUI `WNDPROC` intact through asynchronous `DestroyWindow` until `WM_NCDESTROY` finishes propagating, eliminating dead-HWND leaks in GPUI's VSync redraw list (`0x80070578` log floods) and subsequent crashes.
  - Deferred all Win32 `SetWindowPos` / `ShowWindow` / `SetForegroundWindow` calls across the main panel, blind drag, glide animations, and hover preview outside active GPUI `App` / `Context` borrows via generation-guarded `cx.spawn` tasks, eliminating `RefCell already borrowed` storms and `0xC0000409 / FAST_FAIL_FATAL_APP_EXIT` aborts.
  - Added a `16 MiB` per-session rolling log cap, installed a privacy-sanitized panic hook recording only thread and `file:line:column` without user data, and extended `--smoke-test` to verify the open -> async destroy -> reopen window lifecycle.
- **Windows Clipboard Cross-Format Mojibake Fix (`ࠄ` / `敖獲潩...`) (#19)**:
  - Added a Windows native single-lock atomic text snapshot (`OpenClipboard` transaction reading `CF_UNICODETEXT` with strict NUL-bounded UTF-16LE decoding, `HTML Format`, `Rich Text Format`, and `CF_LOCALE` together while verifying `GetClipboardSequenceNumber()` consistency and size caps, retrying cleanly on lock contention or sequence drift instead of falling back to multi-lock reads).
  - Implemented deterministic detection and 3-tier recovery for `CF_LOCALE` (`0x0804` -> `ࠄ`) and UTF-8 `CF_HTML` header (`Version:0.9...` -> `敖獲潩...`) UTF-16LE misreads: short `35ms / 60ms` backoff retries, lossless plain-text extraction from the accompanying `CF_HTML` fragment, and safe skipping of unrecoverable corrupted snapshots—with zero false positives on ordinary Chinese/English single characters (thanks to `@Sun1827`).

## [v0.7.3] - 2026-12-07

### 🐛 问题修复
- **Linux 托盘切换纯 Rust D-Bus（KSNI）并彻底消除 GTK 未初始化启动崩溃（#15 / PR #16）**：将 Linux 托盘后端从依赖 GTK3 初始化与主循环的 `libappindicator` 切换为 `tray-icon` 原生纯 Rust D-Bus `ksni` 后端，彻底根治默认启用托盘时在 Wayland（Niri/Hyprland 等）与 X11/XWayland 环境下因 `GTK has not been initialized` 触发 `SIGABRT`（退出码 `134`）的问题，同时令 Linux AppImage / 二进制包实现零 GTK3 / 零 `libayatana-appindicator3` 运行时依赖（感谢 `@DabengBa` 的精准定位、实测与 PR #16 贡献）。
- **Linux 原生托盘菜单体验与三端功能拉齐**：为系统托盘设置稳定身份标识（`id = "clipboardx"`、SNI `title = "ClipboardX"`）便于 KDE/Waybar/GNOME 托盘宿主记忆显示偏好；Linux 原生菜单补齐「忽略下一次复制」动作（5 项完整对齐 Windows/macOS），并支持暂停态、隐私单次跳过态及设置页切换中/英文语言时的菜单文案热刷新。

### 🧪 质量与架构门禁加固
- **Linux 启动烟雾测试与零 GTK 防回退公理**：在 `--smoke-test` 中强制覆盖 Linux 托盘创建、实时菜单文案更新与退出销毁路径，并在 `architecture_axioms` 中新增防回退门禁，禁止重新引入 GTK / `libappindicator` 托盘依赖；同步清理 CI 与发版流水线中不再需要的 `libgtk-3-dev`、`libayatana-appindicator3-dev` 与历史残留 `libxdo-dev`。

---

### 🐛 Bug Fixes (English)
- **Linux Pure-Rust D-Bus (KSNI) Tray & Startup Crash Fix (#15 / PR #16)**: Switched the Linux tray backend from `libappindicator` (which requires GTK3 initialization and a GTK main loop) to `tray-icon`'s pure-Rust D-Bus `ksni` backend, eliminating the `GTK has not been initialized` `SIGABRT` (exit code `134`) crash on Wayland and X11/XWayland when the tray icon is enabled, and removing all GTK3 / `libayatana-appindicator3` compile and runtime dependencies from Linux builds and AppImages (thanks to `@DabengBa` for the detailed bug report, testing, and PR #16).
- **Linux Native Tray Identity, Parity & Live i18n Refresh**: Assigned a stable tray ID (`clipboardx`) and explicit SNI title (`ClipboardX`) for Linux StatusNotifier hosts, added **Ignore Next Copy** to the native Linux menu for full 5-item parity with Windows/macOS, and enabled live in-place menu label updates across pause toggles, one-shot ignore state transitions, and runtime locale switches.

### 🧪 Verification & Regression Guardrails
- **Native Tray Smoke Gate & Anti-Regression Axiom**: Extended Linux `--smoke-test` to exercise native tray creation, live D-Bus label refresh, and graceful shutdown/drop, added an architecture axiom preventing GTK/`libappindicator` tray regressions, and dropped unused `libgtk-3-dev`, `libayatana-appindicator3-dev`, and `libxdo-dev` packages from CI and release workflows.

## [v0.7.2] - 2026-12-05

### 🐛 问题修复
- **macOS 回车两阶段确定性回焦自动粘贴（#11）**：将面板回车确认拆分为 UI 主线程确定性阶段（收起/隐藏面板并立即无条件回焦原前台应用）与后台粘贴校验阶段；改为在回焦后执行 `Secure Event Input` 检测并加入 `60ms / 10ms` 瞬态安全输入宽限轮询、最长 `220ms` 修饰键松开等待及发键前前景目标复核，同时为跨线程待展示 Toast 增加 `2s` TTL 防止延迟幽灵提示，彻底修复 macOS 下按回车既不回焦又不自动粘贴的问题（感谢 `@Korov` 反馈与真机分析）。
- **macOS / Linux 悬停预览弹窗 1:1 原生圆角阴影卡片（#13）**：引入能力驱动的 `HoverPopupSurfaceStrategy`，Windows 保持固定无撕裂画布，macOS/Linux 自动切换为 1:1 贴合卡片表面；macOS 侧配置透明宿主底色、`CALayer` 精确圆角裁剪与 WindowServer 原生阴影，并修正 `orderFrontRegardless` 零参消息派发与 `invalidateShadow` 同步，彻底消除非矩形弹窗周围多余阴影壳与裁剪瑕疵。
- **全新安装 / 无系统 Keyring 环境本地主密钥冷启动修复**：允许在缺少系统 Keyring（如无头/精简桌面或全新独立数据目录）环境下平稳生成并加载本地 `0o600` 主密钥，避免首次启动阻塞。

### 🧪 质量与发布门禁加固
- **三端发布前强门禁**：新增 `--smoke-test` 原生进程启动冒烟校验与基于 `gpui-kit` 的无头 UI 回归测试，并在 [release.yml](.github/workflows/release.yml) 中将三端完整 CI 设为发版前置门禁。

---

### 🐛 Bug Fixes (English)
- **macOS Two-Stage Deterministic Refocus & Auto-Paste (#11)**: Split `Enter` confirmation into a synchronous UI-thread stage (dismiss/hide the panel and unconditionally restore the previous foreground app) and a background verification/paste stage. Moved `Secure Event Input` checks after focus restoration with a `60ms / 10ms` transient grace poll, up to `220ms` modifier-release settle wait, pre-keystroke foreground/secure-input re-verification, and a `2s` TTL on pending cross-thread toasts—resolving failures where pressing `Enter` on macOS neither refocused nor pasted (thanks to `@Korov`).
- **macOS / Linux 1:1 Native Rounded Hover Preview Card (#13)**: Introduced capability-driven `HoverPopupSurfaceStrategy` so Windows keeps its tear-free fixed canvas while macOS and Linux render 1:1 fitted popup cards. Configured transparent `NSWindow` backing, `CALayer` corner clipping, native WindowServer shadows, `invalidateShadow`, and zero-arg `orderFrontRegardless` on macOS to eliminate oversized shadow artifacts.
- **Fresh-Install Local Master Key Bootstrap**: Enabled safe local `0o600` master key initialization on fresh installs or environments without an OS keyring.

### 🧪 CI & Verification Hardening
- **Pre-Release 3-OS Gate**: Added native `--smoke-test` startup checks and headless GPUI UI tests, and wired full 3-OS CI as a required prerequisite before building release artifacts.

## [v0.7.1] - 2026-12-05

### 🐛 问题修复
- **Windows 托盘菜单点击外部关闭修复**：修复右键系统托盘图标弹出的自绘圆角菜单在 Windows 下点击外部桌面、任务栏、其他窗口或透明阴影边缘时无法自动关闭的问题。新增 Win32 前台激活突破（`SetForegroundWindow` + 必要时短暂 `AttachThreadInput`）、可见卡片区域精确命中判定（扣除透明阴影边）以及全局外部点击与系统前台失焦联动仲裁，同时支持点击阴影边缘与按 `Esc` 立即关闭。

---

### 🐛 Bug Fixes (English)
- **Windows Tray Menu Outside-Click Dismissal**: Fixed an issue where the custom rounded Windows system tray context menu failed to dismiss when clicking outside on the desktop, taskbar, other windows, or its transparent shadow margin. Added reliable Win32 foreground activation (`SetForegroundWindow` with transient `AttachThreadInput` fallback), exact visible-card cursor hit-testing excluding the shadow margin, and combined outside-click + OS foreground-loss dismissal alongside immediate shadow-host click and `Esc` closing.

## [v0.7.0] - 2026-12-04

### ✨ 新功能与高频体验升级
- **多选合并粘贴 & 批量删除**：支持 `Ctrl/Cmd+点击` 与 `Shift+方向键` 多选条目，底部切换紧凑操作条支持一键「合并粘贴（换行）/ 合并粘贴（空格）/ 批量删除」，按 `Esc` 或隐窗自动退出多选。
- **误删撤回（Undo Delete）与默认纯文本粘贴开关**：删除条目后支持 30 秒 / 最近 10 批内存无损撤回（`Ctrl/Cmd+Z` 或点击底部 Toast 撤回，保留别名/分组/置顶态）；常规设置新增「默认纯文本粘贴」（开启后 `Enter` 纯文本、`Shift+Enter` 保留格式）与「粘贴/复制后自动移至非置顶顶部」开关（#8，保持置顶 `pin_order` 不变）。
- **图片预览自适应动态缩放与原图清晰度修复（#9）**：移除右侧图片预览固定 `340×134` 盒模型，随窗口/平铺 WM 可用区域动态等比缩放且不超过原图上限；列表行缩略图与右侧主预览/1:1 原图分层加载，配合独立 24 MiB LRU 与隐窗 GPU 纹理释放，彻底告别放大发糊。
- **更多实用细节**：新增防录屏/屏幕共享窗口保护（Windows `WDA_EXCLUDEFROMCAPTURE` / macOS `NSWindowSharingNone`）、全屏游戏/视频自动隐藏停靠胶囊、隐藏托盘图标开关、托盘「忽略下一次复制」、文件条目「仅复制纯路径」与失效文件弱化标注、文本右键一键清洗粘贴（去空白/单行/大小写），以及 `.cbx` 归档可选导出/恢复非敏感配置偏好。

### 🛡️ 安全、隐私与三端兼容性深度加固
- **macOS 全面稳固（#2 / #6 / #7 / #10）**：
  - 彻底移除 `enigo`（全仓零 `enigo`），改用线程安全 `CoreGraphics` 虚拟键码粘贴并显式维持 `NSApplicationActivationPolicyAccessory`，根治后台粘贴 HIToolbox `SIGTRAP` 崩溃与 Dock 残留（#2）；
  - 落地 macOS `.app` 整包原子交换、签名校验、启动确认超时保护与失败自动回滚（#6 / PR #7）；
  - 新增能力驱动 `SecretStorePolicy`：实时探测代码签名 `TeamIdentifier`，开源 ad-hoc 签名包将 `history.db` 主密钥一次性从 Keychain 自动迁移至 `0o600` 本地受保护文件，根治每次升级反复弹 Keychain 授权窗并消除启动静默退出（三端统一弹出原生错误框 + 一键定位日志目录，#10）；
  - 修复 macOS RDP/虚拟机粘贴丢失 `Cmd` 掩码（补 `0x000008` 与本地键盘抑制）、全屏 Space 切屏落位、Word 延迟渲染卡死、`IsSecureEventInputEnabled` 安全输入框提示，以及无 Xcode CLT 时 `/usr/bin/swift` stub 假阳性弹窗。
- **Linux X11 / Wayland 体验全面拉齐（#5）**：
  - 修复 Linux AppIndicator / KSNI 托盘点击无反应（挂载原生 4 项托盘菜单并同步暂停状态）与 AppImage 开机自启写入临时 `/tmp/.mount_*` 失效问题（自动解析 `$APPIMAGE` 外壳路径）；
  - 真实反映 Linux 无系统原生 OCR 状态并提供离线插件引导（#5）；新增 `--toggle` CLI 供 Wayland 绑定系统快捷键唤起；新增终端软件自动切换 `Ctrl+Shift+V`、非拉丁 XKB 键盘布局物理 V 键兜底，以及基于 `dlopen("libXtst.so.6")` 的零 `enigo` 粘贴。
- **Windows 体验与稳定性加固**：
  - 新增 UAC 管理员提权目标窗口探测（中止无效模拟按键并给出清晰 Toast）、透明 PNG 写回同时写入 `"PNG"` 与 `CF_DIB` 根治透明图变黑底、休眠唤醒 `WM_POWERBROADCAST` 原地重挂 `WH_KEYBOARD_LL` 自愈、开机自启托盘退避重试自愈，以及 RDP / Win11 截图工具 / LibreOffice 轻量退避读取防抢锁。
- **核心安全与性能防线**：
  - 封堵 Vault 锁屏绕过漏洞（未解锁优先渲染锁屏并清零隐藏编辑器输入框）、自动填充明文密码永不滞留剪贴板、暂停监听前置零 I/O 拦截与恢复基线同步、浏览器无痕窗口与自定义正则/高置信密钥过滤；
  - 封堵 RapidOCR 第三方镜像无 SHA-256 校验风险（硬编码官方 SHA-256 强制验签）、插件 `manifest.executable` 路径穿越、OCR/更新器/归档下载与解压体积上限、OCR 子进程超时防死锁、SemVer 2.0.0 预发布号排序修复（`beta.10 > beta.2`）；
  - 新增 PNG 原始字节零解码 IHDR 直通快路径、浏览器单 `<img>` 壳识别、空搜索零大文本解密快路径、重复大图哈希快路径、`U+FFFC`/BiDi 控制符展示净化、搜索 60ms 防抖与 Enter 前同步 flush、非 ASCII Unicode 大小写折叠检索、SQLite 5s `busy_timeout`、串行原子配置保存与大型 `Ditto.db` 流式迁移。

### 🏗️ 11-Crate 物理隔离架构重构
- 完成 MIT 公理设计导向的 **11-Crate 物理隔离六边形架构**：将 Windows / macOS / Linux 全部原生 `unsafe` 后端物理拆分为三端互不依赖的独立 crate（`clipboardx-platform-{win,macos,linux}`）+ 纯安全共享基座 `clipboardx-platform-shared` + 纯安全门面 `clipboardx-platform`；拆解全部历史巨石文件，建立 **14 条自动化架构公理**（全仓零 `#[allow(clippy::*)]`、全部生产文件 `<= 2,500` 行零豁免、零 `enigo`、应用/存储层零 `target_os` 泄漏）。

### 🙏 社区致谢
感谢 `@Korov` 提交 PR `#7`（macOS `.app` 整包更新与回滚机制）与 `#6`/`#8` 建议，感谢 `@thirteen7`（`#2` 真机崩溃栈）、`@DabengBa`（`#5`/`#9` 精准源码排查）与 `@UnsplashZ`（`#10` macOS Keychain `cdhash` 深度诊断）的高质量反馈！

---

### ✨ What's New & UX Upgrades (English)
- **Multi-Select Merge Paste & Batch Delete**: Select multiple clips via `Ctrl/Cmd+Click` or `Shift+Arrow` and use the compact action bar to merge-paste (newline/space) or batch-delete; `Esc` or hiding clears selection.
- **Undo Delete & Default Plain-Text Paste**: Restorable in-memory delete undo stack (`10` batches / `30s` TTL via `Ctrl/Cmd+Z` or toast button, preserving aliases/groups/pins); added "Paste plain text by default" (`Enter` plain / `Shift+Enter` formatted) and "Move to top on copy/paste" (#8, preserving pinned `pin_order`).
- **Dynamic Responsive Image Preview & Full-Res Clarity (#9)**: Removed hardcoded `340×134` fit bounds so images scale smoothly to the preview pane up to original dimensions; separated list thumbnails (`thumb_ref`) from full-res preview/1:1 images (`blob_ref`) with a dedicated 24 MiB LRU and GPU texture eviction.
- **More Daily-Driver Polish**: Screen-capture protection (`WDA_EXCLUDEFROMCAPTURE` / `NSWindowSharingNone`), auto-hide docking capsule during fullscreen games/presentations, toggleable tray icon visibility, "Ignore next copy", file-entry "Copy path only" & missing-file indicator, quick text clean-and-paste actions, and optional non-sensitive `AppConfig` export/restore in `.cbx` archives.

### 🛡️ Security, Privacy & Cross-Platform Hardening (English)
- **macOS Overhaul (#2 / #6 / #7 / #10)**: Removed `enigo` workspace-wide in favor of thread-safe `CoreGraphics` key events + persistent `NSApplicationActivationPolicyAccessory` (#2); integrated atomic `.app` bundle replacement with verification, timeout, and rollback (#6 / PR #7); introduced capability-driven `SecretStorePolicy` probing code-signing `TeamIdentifier` to migrate ad-hoc builds to `0o600` `.master.key` without repeated Keychain prompts plus cross-platform native startup error dialogs (#10); fixed RDP `Cmd` mask (`0x000008`), dynamic full-screen Space switching, Word deferred-render hangs, `IsSecureEventInputEnabled` alerts, and `/usr/bin/swift` CLT stub false positives.
- **Linux X11 / Wayland Parity (#5)**: Attached native AppIndicator/KSNI tray menus for Linux click reliability; fixed AppImage autostart to register `$APPIMAGE` instead of ephemeral `/tmp/.mount_*`; surfaced accurate native OCR availability (#5); added `--toggle` CLI wakeup for Wayland shortcuts, automatic `Ctrl+Shift+V` in terminals, non-Latin XKB keycode fallback, and `dlopen("libXtst.so.6")` paste.
- **Windows Hardening**: Added UAC elevated-target detection with clear toast guidance, transparent PNG (`"PNG"` + `CF_DIB`) writeback to fix black alpha backgrounds, `WM_POWERBROADCAST` `WH_KEYBOARD_LL` self-healing after sleep/resume, tray creation retry on boot, and read backoff for RDP / Win11 Snipping Tool / LibreOffice.
- **Core Security & Performance**: Fixed Vault lock-screen bypass when an editor is open, guaranteed autofill password cleanup on clipboard restore failure or disabled restore, zero-I/O pause + resume baseline sync, private-browsing & custom regex / high-confidence secret filtering, pinned RapidOCR SHA-256 verification, plugin executable traversal blocking, bounded archive/download extraction, OCR worker timeouts, SemVer 2.0.0 prerelease ordering (`beta.10 > beta.2`), zero-decode PNG IHDR passthrough, single-`<img>` HTML detection, zero-big-text empty-search fast path, streaming `Ditto.db` migration, Unicode case-folding search, `60ms` search debounce with pre-Enter flush, `5s` SQLite `busy_timeout`, and serialized atomic config persistence.

### 🏗️ 11-Crate Physically Isolated Architecture (English)
- Re-architected into an 11-crate strictly acyclic DAG isolating all `unsafe` OS code in `clipboardx-platform-{win,macos,linux}` behind `clipboardx-platform-shared` and a pure-safe `clipboardx-platform` facade, decomposed all monolithic source files, and locked **14 automated architectural axioms** (zero production `#[allow(clippy::*)]`, zero files over 2,500 lines, zero `enigo`, zero `target_os` leaks in `app`/`storage`).

### 🙏 Community Credits
Special thanks to `@Korov` (PR `#7`, `#6`, `#8`), `@thirteen7` (`#2`), `@DabengBa` (`#5`, `#9`), and `@UnsplashZ` (`#10`) for their detailed reports and contributions!

## [v0.6.0] - 2026-12-04

### ✨ 新功能与交互升级
- **三端原生拖拽投放（Drag-Out）与置顶条目独立拖拽排序**：按住任意历史条目的左侧图标/缩略图即可直接向微信、资源管理器、编辑器、浏览器等外部应用原生拖放投放（Windows OLE `CF_UNICODETEXT`/`CF_TEXT`/`CF_OEMTEXT`/`UniformResourceLocator`/`CF_HDROP`，macOS Cocoa `NSDraggingSession`，Linux X11 `XDND v5` 含 `XdndProxy` 双向探测与 Wayland 优雅降级）；置顶条目在悬停或按住时切换为蓝色 6 点抓手（`⋮⋮`），支持列表内上下丝滑调整独立 `pin_order` 顺序（支持 `.cbx` 归档持久化），横向拉出或拖出面板边界即无缝切换为原生投放。
- **三边磁吸停靠（左 / 右 / 顶部 `58×38` 灵动胶囊）与物理动效升级**：新增顶部停靠横向灵动胶囊、二阶临界阻尼弹簧动画、速度投影甩动吸附、物理像素对齐、连续流体抽屉展开/收起过渡与安全三角悬停走廊，解决靠边展开/收起跳闪与斜向移动误切行问题。
- **跟随输入光标弹出（`FollowCaret`）与多屏热插拔保护**：新增「跟随输入光标」唤起位置（基于 Win32 `GetGUIThreadInfo` / macOS Accessibility / Linux X11，不可用时平滑回退跟随鼠标），并在记住位置模式加入多显示器热插拔自动归位保护。
- **智能融合检索与离线语义洞察**：检索排序融合 Frecency 频次衰减、字段权重与前台应用上下文加权，并引入剪贴板快速连复制去抖合并（`ClipboardCoalescer`）；内置纯离线 Cron 表达式解析、URL 追踪参数一键清理、SQL / cURL / IP / Email 识别、高熵凭据自动脱敏预览（可单条切换明文）与 OTP 验证码超时自动清理。

### ⚡ 性能、内存、磁盘与包体积深度优化
- **Release 体积与依赖瘦身**：启用 `lto = "fat"`、`panic = "abort"` 与分级优化（默认 `opt-level = "z"` + 7 个加解密/图片核心 crate `opt-level = 3`），用 `ureq 3.5` 替换 `reqwest`（Windows 依赖树移除 `tokio`/`hyper`/`h2`），对内嵌 `FiraCode` 字体进行子集化压缩（`-59%`），完整保留代码语法高亮，Windows Release 单文件仅约 `18.4 MiB`。
- **内存与显存分级回收**：全平台接入 `mimalloc` 全局分配器，引入带 `24 条 / 16 MiB` 字节预算与 `window.drop_image` GPU 显存释放的 `BoundedImageLruCache`、64 KB 大文本预览安全切片、以及 `10s / 60s` 分级闲置休眠自动销毁隐藏悬浮窗与待机降频。
- **磁盘空间透明瘦身**：启用 `PRAGMA auto_vacuum = INCREMENTAL` 与设置页一键回收磁盘空间（及存储目录一键打开），新增纯 Rust LZ77 `CXB2` 透明压缩（向后兼容 `CXB1`）与 `> 256 KB` PNG 自动无损 WebP 瘦身。

### 🐛 三端稳定性与细节打磨
- **根治悬浮预览卡片首次选字失效与弹窗外点关闭**：在悬停卡片滑入时原地预激活并聚焦只读文本框、离开回到主面板或隐藏时无感交还焦点，彻底修复 GPUI 异步激活导致首次拖选失效的问题；右键菜单与分组弹窗现支持点击屏幕任意面板外区域立即关闭（即使主窗钉住置顶）；移除大量 `#[cfg(target_os = "windows")]` 平台限制，使 macOS 与 Linux X11 全面共享悬浮预览池化复用、预激活与外点关闭能力。
- **三端平台桥深度加固**：引入 5 角色互斥的 `WindowRoleRegistry` 彻底隔离定格幕布窗与悬浮预览窗；macOS 修复异构多屏（Retina + 外接 1x）缩放偏差与 `NSDraggingSession` 生命周期保护；Linux X11 安装 `XSetErrorHandler` 防已关闭窗口崩溃、持久复用 X11 连接消除高频轮询握手开销、修复保密剪贴板无所有者时的阻塞，并为悬浮/托盘/贴纸窗补齐 `SKIP_TASKBAR` / `SKIP_PAGER`。

---

### ✨ What's New & Interaction Upgrades (English)
- **Cross-Platform Native Drag-Out & Independent Pinned Drag Reordering**: Grab any clip row's leading icon/thumbnail to drag text, images, or files directly into external apps (Windows OLE `CF_UNICODETEXT`/`CF_TEXT`/`CF_OEMTEXT`/`UniformResourceLocator`/`CF_HDROP`, macOS Cocoa `NSDraggingSession`, Linux X11 `XDND v5` with `XdndProxy` negotiation and Wayland fallback). Pinned rows switch to a 6-dot drag grip on hover/hold for vertical `pin_order` reordering (preserved in `.cbx` archives) and seamlessly hand off to native OS drag-out when pulled horizontally or past the panel edge.
- **3-Edge Docking (Left / Right / Top `58×38` Capsule) & Physics Motion**: Added top-edge horizontal docking capsule, critically damped spring transitions, velocity-projected edge flicking, physical-pixel snapping, fluid drawer transitions, and hover-aim safe triangle corridors.
- **Caret-Following Popup (`FollowCaret`) & Multi-Monitor Hot-Unplug Guard**: Added text-caret popup positioning with graceful pointer fallback, plus automatic recentering when a remembered monitor is disconnected.
- **Hybrid Frecency Ranking & Offline Semantic Insights**: Blended frecency decay, field weighting, and foreground-app context boosting with rapid clipboard coalescing; added offline Cron explanations, URL tracker stripping, SQL/cURL/IP/Email insights, Shannon-entropy secret masking with per-item reveal, and OTP auto-expiration.

### ⚡ Performance, Memory, Disk & Binary Size Optimization (English)
- **Lean Release Builds**: Configured `lto = "fat"`, `panic = "abort"`, tiered optimization (`opt-level = "z"` with `opt-level = 3` on crypto/image hot crates), replaced `reqwest` with `ureq 3.5`, and subsetted embedded `FiraCode` fonts (`-59%`) while preserving full `syntect` code highlighting (~`18.4 MiB` Windows release binary).
- **Bounded Memory/VRAM & Tiered Idle Standby**: Enabled `mimalloc`, added `BoundedImageLruCache` (`24` entries / `16 MiB` budget with explicit `window.drop_image` VRAM release), `64 KB` UTF-8-safe preview slicing, and `10s / 60s` tiered idle hibernation.
- **Transparent Disk Slimming**: Enabled SQLite incremental auto-vacuum with one-click disk reclaim and storage-folder reveal, pure-Rust LZ77 `CXB2` blob compression (backward compatible with `CXB1`), and lossless WebP slimming for `> 256 KB` PNGs.

### 🐛 Cross-Platform Stability & Polish (English)
- **Fixed First-Drag Text Selection in Hover Preview & Outside-Click Dismissal**: Pre-activates the hover preview popup in-place on pointer entry and smoothly restores main-panel focus on return/hide, eliminating GPUI's first-drag selection cancellation; context menus and group popovers now dismiss immediately on any outside click even when pinned; replaced Windows-only gating with runtime capability checks so macOS and Linux X11 share hover pooling, pre-activation, and outside-click dismissal.
- **Hardened Windows / macOS / Linux Native Bridges**: Added 5-role `WindowRoleRegistry` isolation, macOS mixed-DPI multi-monitor scaling & safe `NSDraggingSession` lifetime handling, and Linux X11 `XSetErrorHandler`, persistent shared X11 connection pooling, non-blocking confidential marker checks, and `SKIP_TASKBAR`/`SKIP_PAGER` window hints.

## [v0.5.0] - 2026-12-03

### ✨ 新功能与架构升级
- **自由选择复制（静默不入历史）& 悬停预览窗自由调高记忆**：简洁模式悬停预览、双栏右侧预览、图片 OCR 结果区与桌面便签均支持像浏览器一样鼠标拖选局部文字（配备清晰蓝色选区高亮），点击「复制选中」或按 `Ctrl/Cmd+C` 静默写入系统剪贴板供直接粘贴，绝不污染历史记录或触发列表跳动；悬停预览窗新增底部拖拽调高把手（`160–560px`），松手自动持久化记忆、双击一键恢复自适应高度。
- **主面板单/双栏宽高独立记忆**：自由拖拽调整主面板高度以及单栏/双栏各自的宽度后自动静默落盘记忆，重启、收起再唤起、胶囊展开/折叠与单双栏切换下均保持自定义尺寸。
- **聊天软件图片智能归类、自动 OCR 与 5 重防 OOM 护栏**：在微信、QQ、飞书、钉钉、Telegram 等聊天软件中复制的单张图片路径自动归类为「图片」入库（展示真实缩略图、大图预览、缓存清理不失效、以图片形态直贴并自动离线 OCR），同时自动过滤系统资源管理器（`Explorer` / `Finder`）的大批量文件复制搬运操作以防污染历史；内置 `16 MiB` 体积上限、解码前 `25 MP` / `128 MiB` 压缩炸弹拦截、非 PNG 超大图 `2560px` 智能等比瘦身、Windows WinRT 长图缩放 + EXIF 旋正与主动工作集内存回收。
- **启动 + 每 6 小时自动周期更新检测 & macOS Intel (`x86_64`) 签名发版**：后台更新升级为启动 15 秒首查（开机网络未就绪 3 分钟重试）+ 每 6 小时周期复查；GitHub Release 同步产出 Apple Silicon (`macos-aarch64`) 与 Intel 64 位 (`macos-x86_64`) 双架构 `.zip` / `.dmg` 及完整 Ed25519 签名清单。
- **MIT 公理设计架构重构与自动化契约门禁**：将三端平台 FFI 拆分为正交 `windows.rs` / `macos.rs` / `linux.rs` + 编译期 `PlatformFfi` 契约层，将 5,084 行设置中心拆分为 8 个高内聚子模块，建立唯一真源显式输入仲裁状态机 `WindowInputArbiter` 与数据驱动右键菜单；新增自动化架构公理测试、中英 i18n 100% 键对称性测试与 `Ditto.db` `REAL` 浮点列回归测试。

### 🐛 桌面贴纸与深度稳定性根治
- **全面打磨桌面贴纸（Pin to Screen）体验**：新增 `configure_pin_sticker_window()` 去除 Win11 DWM 外围矩形灰框，同时为便签卡片配上紧凑 `16px` 柔和双层环境投影与图片便签全圆角裁切（白底贴在白背景上清晰分层）；改用原生 `WindowControlArea::Drag` 恢复任意贴纸丝滑拖移；移除文本便签嵌套滚动容器彻底修复点击划选乱滚问题，并升级紧凑零描边可点击操作栏。
- **根治图片直贴自回环重复、偶发跳动与白框闪现**：针对 Windows `CF_DIB` / HTML 写回重编码启用短时通配自抑制，彻底消除直贴图片二次录成重复条目的问题；建窗前直接按目标坐标构造 `WindowBounds::Windowed` 消除唤起居中白框闪现；引入 `geom_gen` 代次令牌根治悬停胶囊死锁与动画踩踏；新增受管贴纸 HWND 隔离、实时 DPI 换算、设置页/菜单/文件框/IME 失焦豁免、原生 `SendInput` 原子 `Ctrl+V` + 剪贴板 6 次退避重试、热键 TTL 自愈与剪贴板监听指数退避自恢复。

---

### ✨ What's New & Architectural Overhaul (English)
- **Browser-Like Partial Text Selection Copy (Silent) & Resizable Hover Preview**: Hover previews (including image OCR panes), dual-pane previews, and desktop sticky notes now support mouse drag-selection with clear selection highlights and `Copy Selected` / `Ctrl/Cmd+C` that writes silently without polluting history or jumping the list; added a bottom drag handle (`160–560px`) on hover previews with persistent height memory and double-click auto-reset.
- **Persistent Main Panel Height & Independent Slim/Dual Widths**: Manually resized main panel height as well as separate slim-mode and dual-pane widths are now persisted silently across restarts, hide/show cycles, capsule transitions, and mode switches.
- **Smart IM Image Promotion, Hardened OCR & 5-Layer OOM Protection**: Single local image files copied from WeChat, QQ, Feishu/Lark, DingTalk, Telegram, etc. are automatically promoted into encrypted `Image` clips with thumbnails, image-native pasting, and offline OCR, while OS file manager (`Explorer` / `Finder`) bulk file transfers are skipped to keep history clean. Added `16 MiB` file cap, pre-decode `25 MP` / `128 MiB` decompression-bomb guards, `2560px` smart downscaling for oversized non-PNG photos, WinRT tall-image downscaling + EXIF auto-orientation, and working-set trimming.
- **Startup + 6-Hour Periodic Update Checks & macOS Intel (`x86_64`) Signed Releases**: Upgraded background updates to an initial 15s check (3-minute retry on boot failure) plus 6-hour periodic checks; CI now builds and Ed25519-signs both Apple Silicon (`macos-aarch64`) and Intel 64-bit (`macos-x86_64`) macOS packages.
- **MIT Axiomatic Design Refactor & Automated Contract Gates**: Split platform FFI into orthogonal `windows.rs` / `macos.rs` / `linux.rs` behind `PlatformFfi`, modularized the 5,084-line settings view into 8 cohesive submodules, introduced an SSOT `WindowInputArbiter` state machine and data-driven context menu, and added automated CI contract tests for DAG dependencies, `unsafe` isolation, brand asset SSOT, 100% i18n key/placeholder symmetry, and `Ditto.db` `REAL` regressions.

### 🐛 Pin Sticker & Deep Stability Fixes (English)
- **Polished Pin-to-Screen Desktop Stickers**: Eliminated the Win11 outer grey border via `configure_pin_sticker_window()` while adding soft dual-layer ambient shadows (`16px` margin) and rounded image sticker corners for clear separation over light backgrounds; restored smooth native dragging via `WindowControlArea::Drag`, removed nested scroll containers that caused note selection jumps, and upgraded interactive borderless action controls.
- **Eliminated Image Self-Recapture Duplicates, Window Jumps & White Flashes**: Added wildcard self-write suppression for re-encoded OS bitmap/HTML writebacks; constructed `WindowBounds::Windowed` at target coordinates before showing to eliminate first-frame white flashes; added monotonic `geom_gen` tokens, managed sticker HWND isolation, live per-monitor DPI conversion, blur exemptions for settings/menus/dialogs/IME, atomic Windows `SendInput` `Ctrl+V` with 6x clipboard retry, hotkey TTL self-healing, and exponential-backoff watcher supervision.

## [v0.4.0] - 2026-12-03

### ✨ 新功能与视觉升级
- **桌面贴纸（贴到屏幕 / Pin to Screen）**：支持通过预览底栏「贴到屏幕」、右键菜单或 `Ctrl+T` / `Cmd+T` 将任意图片、文本、代码、文件路径与色卡贴成独立无边框置顶贴纸悬浮在桌面上；支持多张并存、左键盲拖、滚轮缩放（`50%–250%`）、`Ctrl/Cmd+滚轮` 调不透明度（`30%–100%`）、`Ctrl/Cmd+0` 还原、图片悬停底部磨砂胶囊（含一键 OCR 与复制）及双击/`Esc` 关闭，并在常规页开放默认不透明度与关闭行为设置。
- **唤起弹出位置三选一（多屏防越界）**：在「常规与快捷键」新增 **自动贴边 / 跟随鼠标 / 记住上次位置** 三选一卡片，自动感知鼠标所在显示器工作区并防越界裁剪，拖动主面板后自动记住上次坐标。
- **全局等比界面缩放（`90%–150%`）与自定义主题配色**：在「外观与双主题」新增 `5%` 步进全局等比窗口与控件缩放；新增自定义面板底色与主题强调色（支持精选护眼低饱和圆点与 `#HEX` 输入），内置 WCAG 自动对比度保护与 4 级零描边色阶派生。
- **全新高光蓝宝石品牌图标 & 无底框玻璃嵌入悬浮胶囊**：全平台统一升级为高光蓝宝石四叶交叉 X 剪贴板矢量图标（Windows 多尺寸 `.ico` / macOS HIG `.icns` / Linux SVG / 系统托盘 / 应用内 UI），桌面悬浮胶囊同步升级为无底框玻璃封铸嵌入式深浅双色图标。

### 🐛 问题修复与打磨
- **根治长按 `Alt + V` 面板闪烁与 `vvvvvvvv` 漏入搜索框**：重构全局热键状态机抑制 OS `WM_HOTKEY` 自动连发，并在主面板新增热键物理释放守卫，确保主键完全松开后再移交搜索框焦点。
- **精简 Windows 任务管理器进程显示名与设置页排版打磨**：将 Windows 可执行文件描述精简为纯净的 `ClipboardX`；优化「常规与快捷键」三选一卡片与按钮对齐，并同步更新中英双语 README。

---

### ✨ What's New & Visual Polish (English)
- **Pin to Screen (Floating Desktop Stickers)**: Pin any image, text, code snippet, file list, or color swatch as an independent borderless always-on-top desktop sticker via the preview bar, context menu, or `Ctrl+T` / `Cmd+T`. Supports cascading multi-stickers, blind drag, wheel zoom (`50%–250%`), `Ctrl/Cmd+wheel` opacity (`30%–100%`), `Ctrl/Cmd+0` reset, hover frosted toolbar (with one-click OCR & copy), and configurable defaults in General settings.
- **3-Mode Popup Positioning (Multi-Monitor Aware)**: Added **Auto Edge / Follow Cursor / Remember Last** under General & Shortcuts, clamping gracefully inside the active cursor monitor's work area and persisting manual window drags.
- **Global Proportional UI Zoom (`90%–150%`) & Custom Theme Colors**: Added `5%`-step proportional UI/window scaling alongside custom panel background & accent colors (curated eye-care low-saturation presets + `#HEX` input) with automatic WCAG contrast protection and 4-level borderless tonal derivation.
- **Refreshed Sapphire-X Brand Icon & Frameless Glass-Embedded Capsule**: Unified the new high-gloss sapphire-X clipboard icon across Windows multi-size `.ico`, macOS Apple HIG `.icns`, Linux SVG, system tray, and in-app UI, with a frameless glass-embedded icon for the floating desktop capsule.

### 🐛 Bug Fixes & Refinements (English)
- **Fixed Long-Press `Alt + V` Flicker & `vvvvvvvv` Leaking into Search**: Suppressed OS `WM_HOTKEY` auto-repeat during hold sessions and added a physical key-release focus guard so held shortcut keys never leak into the search box.
- **Cleaner Windows Task Manager Process Name & UI Polish**: Simplified the Windows executable `FileDescription` to `ClipboardX`, refined General & Shortcuts card alignment, and updated bilingual README documentation.

## [v0.3.6] - 2026-12-03

### 🐛 问题修复
- **修复 Ditto 迁移读取 `REAL` 浮点列报错**：兼容真实 `Ditto.db` 中 `stickyClipOrder` / `stickyClipGroupOrder` 的 SQLite `REAL` 类型及其他列的动态类型转换（支持 `REAL / INTEGER / TEXT / BLOB / NULL`），并同步识别分组内置顶为收藏；存储页失败状态提示改为红色清晰展示。
- **修复修改快捷键时被无关槽位冲突连坐回滚**：设置快捷键（例如把「全局唤起」改为 `Win + V`）时，仅对当前编辑的槽位做严格冲突校验，不再因其他未修改默认快捷键（如 `Ctrl + Alt + P`）被第三方软件占用而导致保存失败。

---

### 🐛 Bug Fixes (English)
- **Fixed Ditto Migration `Invalid column type Real` Error**: Dynamically read `Main` and `Data` columns via SQLite `ValueRef` (supporting `REAL / INTEGER / TEXT / BLOB / NULL`) to support real-world `Ditto.db` schemas where `stickyClipOrder` and `stickyClipGroupOrder` are `REAL`, and highlighted storage error messages in red.
- **Fixed Unrelated Hotkey Slot Conflicts Blocking `Win + V` Edits**: Strictly validate only the hotkey slot currently being edited so an occupied secondary shortcut (such as `Ctrl + Alt + P`) no longer rolls back saving `Win + V`.

## [v0.3.5] - 2026-12-03

### 🐛 问题修复
- **修复 Linux Wayland（Niri / Hyprland / Sway 等）无法记录剪贴板与连续图片漏录问题**：开启 `clipboard-rs` 的 `wayland` 原生特性，并为 Linux Wayland 会话实现基于原始二进制字节 SHA-256 的变更指纹监听，确保文字、文件与连续复制多张不同 `image/png` 图片均可稳定捕获（Refs #3）。
- **修复底部条目右键菜单「删除条目」被窗口裁切**：改为按实际菜单项数量精确计算高度，并在靠近窗口底部右键时自动向上翻转展开，避免最底部选项被遮挡。
- **修复 macOS `.app` 应用图标缩在左上角异常**：移除 `qlmanage` 缩略图转换，改用符合 Apple HIG 规范居中留白的 `1024×1024` 高清透明 PNG 生成 `.icns` 图标包。
- **修复 Rust 1.100 CI Clippy 门禁**：将 `chunks_exact(2)` 升级为 `as_chunks::<2>().0`，确保全平台零警告通过。

---

### 🐛 Bug Fixes (English)
- **Fixed Linux Wayland Clipboard Capture & Consecutive PNG Detection**: Enabled the `wayland` feature on `clipboard-rs` (`wl-clipboard-rs`) and added a raw-byte SHA-256 fingerprint watcher for Linux Wayland sessions so text, files, and consecutive different `image/png` screenshots are all captured reliably (Refs #3).
- **Fixed Context Menu Clipping on Bottom Rows**: Computed exact menu height from rendered item count and flipped the menu upward automatically near the bottom edge so the "Delete" action is never clipped.
- **Fixed macOS `.app` Icon Scaling & Alignment**: Replaced `qlmanage` SVG rasterization with a centered `1024×1024` transparent PNG following Apple HIG icon padding to generate `AppIcon.icns`.
- **Fixed Rust 1.100 Clippy Gate**: Updated `chunks_exact(2)` calls to `as_chunks::<2>().0` for clean cross-platform CI builds.

## [v0.3.4] - 2026-12-03

### ✨ 新功能与体验优化
- **3 档界面字号设置**：在「外观与双主题」新增 `紧凑 (100%)` / `标准 (112%)` / `舒适大字 (125%)` 预设，联动调整列表行高、正文字号与代码预览区排版，高分屏阅读更轻松。
- **「全部」列表收藏可见性开关**：在「常规」新增「全部列表隐藏已收藏条目」开关（默认开启，关闭后收藏项以金色星标显示在「全部」中），同时满足纯净时间流与全集浏览两种习惯。
- **永不清理策略与加密数据目录入口**：保留天数与最大条数新增「永不清理 / 不限条数」选项；存储页直接展示本地加密数据路径并提供一键「打开目录 / 复制路径」。
- **Ditto 数据库一键迁移 (`Ditto.db`)**：支持自动探测本机 Windows / Microsoft Store 版 Ditto 数据库路径（也支持手动选择 `.db`），以只读方式安全导入文本、富文本、PNG/`CF_DIB` 图片、自定义分组、置顶（收藏）与备注，自动加密并按 SHA-256 幂等去重。
- **浅色主题色阶与阴影精细对齐**：全量对齐 Minimal Light 主题表面色阶与双层环境投影 Token。

### 🐛 问题修复
- **修复 macOS 启动崩溃 (`platform ivar is missing`)**：将系统托盘与全局热键初始化延后至 GPUI 应用事件循环就绪之后执行，避免 `NSStatusBar` 抢先创建普通 `NSApplication` 单例导致 `GPUIApplication` 缺少 `platform` ivar 崩溃退出（Fixes #2）。
- **完善 macOS `.app` 打包签名与系统版本声明**：发布流程新增 `codesign --force --deep --sign -` 整包 ad-hoc 签名与 `LSMinimumSystemVersion (13.0)`，改善 macOS Gatekeeper 首次打开体验。

---

### ✨ What's New & Improvements (English)
- **3-Tier Interface Font Scale**: Added `Compact (100%)` / `Standard (112%)` / `Comfortable (125%)` presets under Appearance, scaling list row heights, titles, preview body, and code blocks together for comfortable HiDPI reading.
- **Configurable Favorites Visibility in "All" Tab**: Added a toggle in General settings to hide or show starred favorites inside the default "All" timeline (enabled by default).
- **Never Auto-Prune & Data Directory Controls**: Added `Never` / `Unlimited` retention options; Storage settings now display the encrypted data directory path with one-click `Open Folder` and `Copy Path` actions.
- **One-Click Ditto Database Migration (`Ditto.db`)**: Automatically detects local Windows / Microsoft Store Ditto databases (or pick any `.db` manually) and performs read-only, SHA-256 deduplicated migration of text, rich text, PNG/`CF_DIB` images, groups, sticky favorites, and quick-paste aliases.
- **Refined Minimal Light Tokens**: Aligned Minimal Light tonal surface palette and ambient shadow tokens across the desktop UI.

### 🐛 Bug Fixes (English)
- **Fixed macOS Launch Crash (`platform ivar is missing`)**: Deferred system tray and global hotkey initialization until after GPUI's native `Application::run` finishes initializing `GPUIApplication`, preventing `tray-icon` from prematurely instantiating a plain `NSApplication` singleton (Fixes #2).
- **Improved macOS App Packaging**: Added ad-hoc deep code signing (`codesign --force --deep --sign -`) and `LSMinimumSystemVersion (13.0)` in `Info.plist` during release builds.

## [v0.3.3] - 2026-12-03

### ✨ 新功能与体验优化
- **软件内更新提示与更新内容展示**：主面板顶栏设置齿轮新增绿色更新提醒点，筛选条下方新增零描边可关闭更新轻提示条；设置中心「关于与更新」旁新增 `NEW` 徽章并展示版本跃迁、发布日期、本次更新内容清单、GitHub Release 外链与「忽略此版本」操作。

### 🐛 问题修复
- **修复更新状态流转与 CI 格式门禁**：下载与验签就绪阶段全程保留更新内容并在清单缺少说明时自动回退读取 GitHub Release 正文；同步修复 `rustfmt` 格式检查。

## [v0.3.2] - 2026-12-03

### ✨ 新功能与体验优化
- **「置顶」全面升级为「收藏」**：筛选标签、右键菜单、预览底栏及设置说明统一调整为「收藏 / 已收藏 / 取消收藏」，条目图标由图钉改为金色星标，与顶栏「窗口置顶」彻底区分。
- **「全部」分类回归纯粹时间流**：「全部」在默认列表（无搜索、无分组）下隐藏已收藏条目，新复制内容始终排在最上方；已收藏条目统一在「收藏」分类中管理。
- **搜索 / 分类 / 分组无缝召回**：在「全部」输入关键词、正则或 `app:` 筛选时仍会召回已收藏条目；切换至文本/图片/代码/颜色/文件分类或自定义分组时保留显示收藏项并统一按时间顺序排列；支持 `type:favorites` / `type:fav` / `type:star` 搜索前缀。
- **自动化 Release Notes**：发布工作流优先读取 `CHANGELOG.md`（缺失时自动按提交分类生成）写入 GitHub Release 与签名更新清单。

## [v0.3.1] - 2026-12-03

### ✨ 新功能
- **Windows 系统快捷键按需覆盖**：支持在设置中心捕获并覆盖 Windows `Win+*` 系统组合键（如 `Win+E` 等），满足自定义呼出习惯。

### 📝 文档
- 补充 Windows 系统快捷键覆盖设计文档与 README 社区链接。

## [v0.3.0] - 2026-11-30

### ✨ 新功能与体验优化
- **智能悬停预览**：简洁模式下支持滑过条目即时悬浮预览，支持滚轮翻阅与快速复制。
- **吸附胶囊与触发模式**：新增右侧贴边胶囊形态、吸附触发切换以及零跳动平滑展开/收起动效。

### 🐛 问题修复
- 修复跨平台 Clippy 检查，将 `set_opened_on_left` 正确限定在 Windows 平台。

## [v0.2.0] - 2026-11-24

### ⚡ 性能优化
- **极致低内存占用**：优化后台常驻内存至约 2.2 MB。

### 🐛 问题修复与体验优化
- 修复离线/在线更新器的代理兼容与回退逻辑。
- 刷新浅色主题与双语 README 宣传视觉展示。

## [v0.1.0] - 2026-11-24

### ✨ 首次发布
- 跨平台离线剪贴板管理工具 ClipboardX 首个开源版本（Windows / macOS / Linux），支持双库全量 SQLCipher 加密、账号保险箱一键连填、拼音/正则/FTS5 多维极速检索、系统原生与离线插件 OCR 以及 `.cbx` 加密归档迁移。
