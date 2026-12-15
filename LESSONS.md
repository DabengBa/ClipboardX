<!-- reviewed-through: refactor/arch-v2 (2026-12-09 +0800) -->
# ClipboardX 实战经验教训库 (`LESSONS.md`)

> 本文件记录已合入变更、社区 Issue 与多 Agent 协作中真实踩过的坑。**改动代码前必读。**
>
> **运作规则（经验进化飞轮）**：
> 1. 每次复盘近期提交时，重点审计三件事：**哪些改动很快被二次打补丁重修？哪些本不该合入？哪些验证过薄？**
> 2. 每条教训必须包含 **规则（Rule）→ 原因（Why）→ 铁证（Evidence：真实 Commit / Issue / 日期）→ `Seen`（在不同日期被复盘命中的次数）**。
> 3. **三犯入典**：同一模式在 **3 个不同日期** 反复出现时，将其晋升至 [docs/code-standards.md](docs/code-standards.md)，并优先转化为 `crates/cbx-model/tests/architecture_axioms.rs` 或单元测试的**机器强制门禁**。
> 4. **定期压缩防膨胀**：当历史条目过长时，将已固化的旧流水归档于 Git 历史，正文仅保留高信号速查规则，控制上下文开销。

---

## 活跃教训（按模块归类）

### 1. macOS 后台线程严禁调用依赖 HIToolbox 主队列断言的按键模拟库
- **规则**：macOS 的粘贴与按键模拟必须直接使用线程安全的原生 `CoreGraphics`（`CGEventCreateKeyboardEvent` + `CGEventPost`，显式附带 `NX_DEVICELCMDKEYMASK`），全仓严禁引入 `enigo`。
- **原因**：`enigo` 在解析 `Key::Unicode('v')` 时会调用 `TISCopyCurrentKeyboardInputSource()`，在后台粘贴线程执行会直接触发 HIToolbox `_dispatch_assert_queue_fail` 导致 `EXC_BREAKPOINT (SIGTRAP)` 闪退。
- **铁证**：Issue `#2`、commit `a480885`、`569180b`、`e4640dc`（已固化为架构公理 `axiom_no_enigo_dependency_in_workspace`）。
- **Seen**：2（2026-12-03, 2026-12-04）

### 2. macOS 菜单栏常驻应用必须在 `[NSApp run]` 前后全程维持 `Accessory` 激活策略
- **规则**：在 `gpui-kit 0.13.0`（`gpui-pre 0.3.16`）下，macOS 启动 `Application` 时必须通过能力驱动（`should_remember_window_on_launch()`，严禁对 Linux 开启以免禁用显示服务器连接）附加 `.with_windowing(WindowingRequest::Headless)`，并在窗口显隐路径通过 `ensure_accessory_activation_policy()` 双保险维持 `NSApplicationActivationPolicyAccessory`。
- **原因**：`gpui-pre-macos 0.3.16` 的 `did_finish_launching` 会先按内部 `state.activation_policy`（默认 `Regular`）执行一次 `setActivationPolicy` 再进入 `app.run` 回调；若不提前声明 `WindowingRequest::Headless`，启动瞬间 Dock 栏会闪现图标且 GPUI 内部状态与真实 `NSApp` 失同步。
- **铁证**：Issue `#2`、commit `a480885`、`50f6dd1` 及 `gpui-kit 0.13.0` 升级核查。
- **Seen**：2（2026-12-04, 2026-12-09）

### 3. macOS 自更新必须走 `.app` 整包原子事务，并守住超时与软链清理
- **规则**：macOS 不得做单二进制原地覆盖；必须 `ditto` 解压验签后同卷 `renamex_np(RENAME_SWAP)` 交换整包，启动等待必须设置有限超时（60s），清理暂存目录时同步清理悬空 `active` 软链，且全部事务状态机收敛在 `crates/cbx-updater`。
- **原因**：仅替换 Mach-O 二进制会破坏 `.app` 整体签名；无上限轮询会导致升级 helper 永不退出；残留悬空软链会干扰下次更新探测。
- **铁证**：Issue `#6`、PR `#7`、commit `60dc37c`、`a480885`、`6fc658f`、`66f61b2`。
- **Seen**：2（2026-12-04）

### 4. OS 凭据库稳定性属于平台能力，启动失败严禁静默退出
- **规则**：
  1. 严禁在 `crates/cbx-storage` 或 `crates/cbx-app` 里用 `#[cfg(target_os)]` 硬编码凭据存储差异；必须由三端 OS crate 在 `PlatformCapabilities.secret_store_policy` 动态探测（Windows 凭据库 / macOS 检测稳定 `TeamIdentifier` 区分正式签名与 ad-hoc / Linux 检测 D-Bus Secret Service 可用性）。当前 `history.db` 已解耦为无密钥明文 SQLite（冷启动零 Keyring 阻塞），`SecretStorePolicy` 专用于旧库自动迁移、密码保险箱受信解锁与 E2EE 同步凭据密封。
  2. `AppRuntime::bootstrap()` 失败时必须弹出跨平台原生错误框（`show_native_confirm_dialog`）展示具体原因与日志目录路径，严禁仅 `eprintln!` 后静默退出。
- **原因**：macOS ad-hoc 签名每次发版 `cdhash` 变化会导致 `login.keychain-db` 反复弹窗授权，Linux 极简 WM（Niri/Hyprland）可能无 keyring daemon；任何引导异常静默退出都会让桌面用户无从排查。
- **铁证**：Issue `#10`、commit `d13de46`、`0668986`（已固化为 `axiom_no_target_os_leak_in_storage`）。
- **Seen**：2（2026-12-04）

### 5. UI 状态展示必须消费真实后端能力探针，严禁“假就绪”
- **规则**：OCR 就绪态、自动粘贴、全局热键、原生拖放、自更新方式等所有平台相关 UI 展示与交互，必须统一消费 `OcrProvider::is_available()`、`PlatformCapabilities`、`CapabilityState` 与 `SelfUpdateStrategy`，不得假设所有系统都具备同一能力。
- **原因**：Linux 无系统原生 OCR 时若显示「Native · 就绪」并静默跳过识别，会直接误导用户。
- **铁证**：Issue `#5`、commit `a480885`、`51e9ba2`。
- **Seen**：1（2026-12-04）

### 6. 预览布局不得写死早期固定窗口尺寸，且缩略图与原图必须分层解耦
- **规则**：
  1. 自适应预览容器必须响应实际可用宽高并受原图逻辑像素上限约束，不得写死固定小窗盒模型。
  2. 列表行缩略图（`thumb_ref`）与主预览大图（`blob_ref` 原图）必须在 `crates/cbx-app/src/image_registry.rs` 分层有界 LRU 缓存，并在隐窗/两级待机回收时通过 `release_gpu_image` 释放 GPU 纹理。
- **原因**：可拉伸大窗和平铺 WM 下写死尺寸会造成大面积留白；主预览复用缩略图会导致“1:1 原图”与大窗自适应明显发糊。
- **铁证**：Issue `#9`、commit `51e9ba2`。
- **Seen**：1（2026-12-04）

### 7. Windows 宿主机改动非 Windows 平台代码必须交叉静态验证，并跟踪新版 Rust Clippy
- **规则**：修改 `crates/platform/cbx-platform-{macos,linux}`、`crates/cbx-updater` 或条件编译分支后，必须在提交前交叉验证对应分支编译；固定大小切片分块（含测试代码）统一使用 `as_chunks::<N>()`（禁用 `chunks_exact(N)`），C 字符串统一用 `c"..."` 字面量。
- **原因**：仅在本机跑默认目标会跳过其他 OS 条件分支；Rust `1.100+` 新增的 `clippy::chunks_exact_to_as_chunks` 在 CI `-D warnings` 下直接报错。
- **铁证**：commit `86eeda5`、`50f6dd1`、`569180b`、`4f8a2b2`。
- **Seen**：3（2026-12-04；已固化为 `axiom_no_constant_chunks_exact_in_workspace`）

### 8. 多 Agent 并行协作与 Windows PowerShell 命令行纪律
- **规则**：
  1. 多 Agent 并发开发必须使用独立 git worktree，严禁跨会话共用索引或覆盖他人未提交改动；提交前必须核对 `git show --stat HEAD` 与 commit 说明完全一致。
  2. 在 Windows PowerShell 5.1 中发送含反引号的 Markdown（如 `gh issue comment`）必须使用单引号 here-string (`@' ... '@`)，且不得在 `Select-String -Path` 中误用 PowerShell 5.1 不支持的 `**` 多级通配符。
- **原因**：双引号中反引号是 PowerShell 转义符；共享工作树极易串入其他会话改动。
- **铁证**：Issue `#8` 评论排版修复、14-Crate 多波并行重构实践。
- **Seen**：2（2026-12-04, 2026-12-09）

### 9. 跨平台 CI 单测不得违背无头运行器、AppKit 主线程与 Apple Silicon `arm64e` 签名约束
- **规则**：
  1. Windows 单测不得假设无头 CI 运行器必然具备交互式窗口站（如 `GetClipboardSequenceNumber()` 无桌面会话时合法返回 `0` → `None`）。
  2. macOS 单测不得在 `cargo test` 工作线程调用强制 AppKit 主线程的 GUI 对象；纯逻辑映射须独立拆测。
  3. macOS `.app` 签名集成测试不得复制系统自带 `arm64e` 二进制（如 `/usr/bin/true`）再 ad-hoc 重签执行——须编译原生非 `arm64e` 测试桩二进制。
- **原因**：GitHub Actions `windows-latest` 无交互式 `WinSta0`；`macos-15` 系统二进制带 `arm64e` slice，ad-hoc 重签后会被内核 AMFI 直接 `SIGKILL`。
- **铁证**：CI run `47350309145` / `47353502988`、commit `686b4ff`、`dce3255`。
- **Seen**：1（2026-12-04）

### 10. Windows 测试桩禁用 PowerShell 冷启动；Unix `flock` 必须用 RAII 显式 `unlock()`；Linux 子进程防 `ETXTBSY`
- **规则**：
  1. Windows 全仓（含测试模拟 stdio 子进程）一律禁止拉起 `powershell.exe`，测试桩统一使用纯 `cmd.exe` 内建指令（`@echo off` / `echo` / `set /p`）。
  2. macOS / Unix 上通过 `File::try_lock()` 获取的排他 `flock` 必须封装为 RAII Guard 并在 `Drop` 中显式调用 `File::unlock()`。
  3. Linux 动态写盘赋权后立即 `spawn` 插件可执行文件必须走 `ETXTBSY`（`os error 26`）短退避重试。
- **原因**：高负载 CI VM 上 PowerShell CLR 冷启动超 15 秒且易触发桌面杀软拦截；多线程并发 `posix_spawn` 会短暂继承内核 `fileglob` 导致裸 `File` drop 锁未立放；Linux 内核关闭可写 fd 与 `execve` 存在瞬时 `ETXTBSY` 竞态。
- **铁证**：CI run `47361489260`、commit `f329536`、`crates/cbx-ocr/src/plugin.rs`、`crates/cbx-updater/src/lifecycle.rs`。
- **Seen**：2（2026-12-04, 2026-12-07）

### 11. 发版铁律：必须先等 `main` 最终提交三端 CI 100% 全绿，再对同一 SHA 打 Tag
- **规则**：推送版本号升级或收尾提交至 `main` 后，严禁同步或提前推送 `vX.Y.Z` tag；必须确认 `windows-latest` / `macos-15` / `ubuntu-latest` 三端 CI 全部 `success` 后，再对同一 `HEAD` SHA 推送 Release tag。
- **原因**：同步推 tag 会在三端 CI 尚未验证通过时直接触发正式构建发版流水线。
- **铁证**：CI run `47361489260` 与已撤回的过早 Release run `47361517966`。
- **Seen**：1（2026-12-04）

### 12. Linux GPUI 应用严禁引入 GTK 托盘后端，且启动烟雾测试必须覆盖托盘生命周期
- **规则**：
  1. Linux 托盘在 `crates/platform/cbx-platform-linux` 中直接使用纯 Rust D-Bus `ksni` + `zbus`（`async-io`，零 `tokio`、零 `dbus-send`），严禁引入依赖 GTK 主循环的 `libappindicator` / `gtk`。
  2. `--smoke-test` 必须执行与真实启动一致的托盘创建、状态切换与窗口复用/重开双循环路径，严禁绕过 `ensure_tray_created()` 造成假绿。
- **原因**：GPUI 进程不初始化 GTK3 运行时，挂载 `libappindicator` 会直接触发 `GTK has not been initialized` `SIGABRT`。
- **铁证**：Issue `#15`、PR `#16`（commit `480649c`）（已固化为 `axiom_linux_tray_uses_ksni_without_gtk_appindicator`）。
- **Seen**：1（2026-12-07）

### 13. Windows `GWLP_WNDPROC` 子类化必须按 HWND 独立映射并保留至 `WM_NCDESTROY` 完成
- **规则**：对 GPUI 窗口安装 `GWLP_WNDPROC` 子类化时，必须统一接入 `cbx_model::global_subclass_chain_table()` 按 `hwnd` 独立记录原始 `WNDPROC`，在 `reset_*_window()` 时仅注销角色槽位，严禁提前删除子类化映射；仅在 `WM_NCDESTROY` 完整转发回原始 GPUI `WNDPROC` 返回后调用 `take_on_ncdestroy`。
- **原因**：`gpui-pre-windows`（含 `0.3.12` 与 `0.3.16`）将 `DestroyWindow(hwnd)` 延后在异步任务中执行并在 `WM_NCDESTROY` 回收 `GWLP_USERDATA`；提前清零 `ORIG_WNDPROC` 会导致 GPUI 漏接销毁消息、死句柄滞留 `raw_window_handles` 引发 `0x80070578` 刷屏与崩溃。
- **铁证**：Windows 11 崩溃诊断报告、commit `0d1a0b8`、`crates/platform/cbx-platform-win/src/ffi/win32_hwnd.rs`。
- **Seen**：1（2026-12-07）

### 14. 持 GPUI `&mut App` / `&mut Context` 借用期间严禁同步调用触发 Win32 模态循环或同步 `WndProc` 的原生定位 API
- **规则**：凡会同步向当前线程窗口派发 `WM_MOVE` / `WM_SIZE` / `WM_ACTIVATE` 或进入系统模态消息循环的原生 Win32 API（`SetWindowPos`、`ShowWindow`、`DoDragDrop`、同步 `SC_SIZE` 等），严禁在 `ShellController` 或各浮窗视图（含主面板、悬停预览、外部右键菜单、取色放大镜 `ColorLoupePopupView`）持 GPUI `AppCell` 借用期间同步调用；必须延后至借用释放后的 `async` 任务顶层或通过 `PostMessageW` 异步执行，且跨屏浮窗必须动态查询目标坐标的 `monitor_scale_factor_at` 而非缓存初始窗口缩放率。
- **原因**：在 `gpui-kit 0.13.0`（`gpui-pre-windows 0.3.16`）中，虽然上游已将 `on_display_changed` 与 `active_status_change` 改为异步 `executor.spawn`（消除了旧版 `0.3.12` 跨屏二次 `borrow_mut()` 的 `0xC0000409` 硬崩溃），但 `WM_MOVE`（`on_moved`）与 `WM_SIZE`（`on_resize`）仍同步调用 `AsyncApp::update_window` (`try_borrow_mut()`)——持借用同步调 `SetWindowPos` 仍会报 `RefCell already borrowed` 并直接丢失当次 `window.bounds_changed` 同步；而 `DoDragDrop` 模态循环若持借用阻塞则会导致一切后台唤醒任务重入失败。
- **铁证**：commit `e8388a8`、多屏副屏唤起与 `ColorLoupePopupView` 跨屏防回归审计（2026-12-09）。
- **Seen**：2（2026-12-07, 2026-12-09）

### 15. 解析隔离舱要求 Release 开启 `panic = "unwind"`；重型设计软件格式过滤严禁误杀纯选区图片
- **规则**：
  1. 根 `Cargo.toml` 的 `[profile.release]` 必须保持 `panic = "unwind"`（不得设为 `panic = "abort"`），确保 `cbx-engine::isolation_bulkhead` 与 `cbx-storage::ditto` 的 `std::panic::catch_unwind` 在正式发布包中真正捕获不可信载荷解码异常（而非仅在默认 `unwind` 的 `cargo test` 下假绿）。
  2. `is_heavy_deferred_design_format`（如 `"Adobe Photoshop Image"` / `"8BPS"` / `"AICB"`）仅用于阻止抓取几百 MB 的私有 `NativeRaw` 大流，以及在**已有实质文本载荷且无现成 `PNG`** 时跳过慢速 fallback 光栅化；当剪贴板无文本（用户在 Photoshop / Illustrator 中直接复制选区或透明图层）时，必须正常保留 `PNG` / `CF_DIB` / `TIFF` 图片捕获。
- **原因**：`panic = "abort"` 会剥离栈展开表使全部 12 处 `catch_unwind` 形同虚设；将设计软件格式直接映射为 `allow_image_read = false` 会导致 Photoshop 复制选区图片被整单 `Skipped` 丢弃。
- **铁证**：重构分支全仓历史与竞品 Issue 防回归审查（2026-12-09）。
- **Seen**：1（2026-12-09）

### 16. Linux `MADV_DONTNEED` 严禁仅凭 `/proc/self/maps` 的 `r--p` 作用在 ELF Full RELRO 段，且 `--smoke-test` 必须实弹执行工作集回收
- **规则**：
  1. Linux 工作集回收必须读取 `/proc/self/smaps` 做 Fail-Closed 校验，仅当内核明确报告 `Private_Dirty == 0` 且 `Anonymous == 0` 且 `Rss > 0` 的干净磁盘文件段才允许下发 `MADV_DONTNEED`；任何含私有脏页的 ELF `r--p`（Full RELRO `.data.rel.ro` GOT/vtable）与 `rw-p` 堆一律走无损 `MADV_PAGEOUT`。
  2. 原生启动烟雾测试（`--smoke-test`）必须在两次开窗之间真实执行 `trim_process_working_set()`，由 `ubuntu-latest` CI 真核实弹检验重定位表与后续动态库调用零崩溃。
  3. 非沙盒应用向 `xdg-desktop-portal` 注册 `app_id` 的 D-Bus 接口是 `org.freedesktop.host.portal.Registry`（含 `host.` 命名空间），且失败不得静默吞进 `debug!` 日志。
- **原因**：ELF Full RELRO 段在动态链接器写入 GOT/vtable 指针后通过 `mprotect` 变为 `r--p`；对其调用 `MADV_DONTNEED` 会把私有写时复制脏页抹回磁盘未重定位零值，导致进程下一次跨库调用瞬间 `SIGSEGV`；此前 `--smoke-test` 未触发工作集回收导致 CI 漏检。
- **铁证**：Issue `#22`（`v0.8.5` Linux 打开 3 秒崩溃实测反馈，2026-12-11）。
- **Seen**：1（2026-12-11）

### 17. 密码保险箱会话生命周期必须收归私有单点门禁，严禁被动刷新续命或裸锁绕过
- **规则**：
  1. `VaultStore` 内部持有锁策略与会话状态，通过私有子模块 `VaultSessionGate` 作为唯一会话访问入口；禁止任何业务方法直接访问裸 `Mutex<Option<VaultSession>>` 或由外部调用方手动传入 `policy/timeout_minutes`。
  2. 严格区分 `SessionAccessMode::ActiveUserAction`（仅显式用户主动交互才在未过期时续期 `last_active_at`）与 `SessionAccessMode::PassiveRead`（`publish_snapshot` 列表同步、TOTP 每秒 UI 重绘、状态/剩余秒数查询均严查超时但绝不续期），并由后台心跳周期性调用 `expire_vault_if_timed_out()` 在超时到达后秒级擦除内存 DEK。
  3. 生产代码不再使用的遗留明文列表/单条读取 API（`list_entries` / `get_entry`）彻底移除，由 `architecture_axioms.rs` 机器守护。
- **原因**：将超时校验分散在调用层导致 11 个解锁态方法中 9 个（含写操作、归档导出、改口令与缓存 Keyring）完全绕过超时且复活已过期会话；同时任意普通剪贴板复制触发的 `publish_snapshot` 与 TOTP 每秒重绘会无限重置超时倒计时，令自动锁定失效。
- **铁证**：Issue `#31`（2026-12-11；已固化为 `vault_session_gate_is_sole_accessor_and_legacy_plaintext_apis_are_removed`）。
- **Seen**：1（2026-12-11）

### 18. 跨端机密剪贴板写入必须以 `ClipboardSensitivity::Confidential` 单锁原子发射 OS 隐私标记并配限时自毁
- **规则**：
  1. 领域层 `ClipboardWriteBatch` 一等公民承载 `ClipboardSensitivity`，读写两侧共享 `cbx-platform-shared::privacy_markers` 唯一常量源；Windows（单锁写满 4 项标记与 `DWORD = 0`）、macOS（单次事务附加 `ConcealedType`/`TransientType`/`AutoGeneratedType`）、Linux X11（同次接管广告 `x-kde-passwordManagerHint = "secret"`）全部单锁原子发射。
  2. 自动填充密码步、无自动粘贴能力时的降级密码写入、以及手动「复制密码」「复制 TOTP」全部统一收口至静默机密通道（`write_confidential_text` / `write_vault_secret_to_clipboard`，零提示音）；非自动还原路径强制附加 30 秒智能自毁清理器（仅存 SHA-256 摘要与序列号，到期仅当剪贴板未变时静默清空）。
- **原因**：仅在读取侧屏蔽第三方密码管理器而忽略自身写入侧，会导致 Windows `Win+V`、云剪贴板与其他剪贴板工具在毫秒级抓走明文密码；手动复制密码与降级路径更会造成明文永久滞留系统剪贴板。
- **铁证**：Issue `#32`（2026-12-11；已固化为 `vault_secret_clipboard_writes_and_totp_renders_use_guarded_channels`）。
- **Seen**：1（2026-12-11）

### 19. 全数据目录瞬态文件必须实行硬字节封顶，且换盘迁移严禁搬运日志与更新缓存
- **规则**：
  1. 诊断日志引擎统一由 `DiskBoundedRollingLog` + `LogDiskBudget`（单日 `8 MiB`、目录总计 `32 MiB`、崩溃日志 `1 MiB`、最多 `7` 天）单点管控：打开当日日志时以真实磁盘长度初始化已写计数（封堵同日多次重启绕过上限），启动与跨午夜轮转时立即删除所有单文件超限历史日志（哪怕总文件数 `< 7`），并为当日活跃文件预留满额配额后按最旧优先淘汰直至总字节 `<= 32 MiB`；彻底移除按进程会话重置的 `BoundedLogWriter` / `MAX_LOG_BYTES_PER_SESSION`。
  2. `storage_migration.rs` 必须将 `"logs"` 与 `"updates"` 纳入 `TRANSIENT_OR_BOOTSTRAP_ENTRIES`（体积估算与迁移拷贝一律跳过），且指针原子提交后无论源目录是否等于 `bootstrap_dir` 均主动清扫源目录的 `DISPOSABLE_SOURCE_DIRS`（`logs`、`updates`、`paste_staging`、`editor_scratch`）与瞬态信号文件，仅留 `storage-location.toml`。
  3. `history.db` 与 `vault.db` 均通过统一常量 `SQLITE_JOURNAL_SIZE_LIMIT_BYTES`（`16 MiB`）设置 `PRAGMA journal_size_limit`，`storage_breakdown()` 必须计入 `-wal`/`-shm` 体积，且冷启动、周期维护及设置页「立即清理 / 释放磁盘空间」均联动清理超标历史日志、`paste_staging` 与 `updates/` 过期暂存残留。
- **原因**：仅按文件数量（`> 7`）清理且按进程会话计数的旧日志器，在早期版本产生 3 个总计 `14.11 GB` 的巨型日志且总文件数仅 `6 < 7` 时永不清理；随后用户切换自定义存储目录时，迁移器又把这 `14.11 GB` 历史旧日志原封不动搬运到新盘并把源目录残骸留在旧盘。
- **铁证**：社区实测目录膨胀 `14.2 GB` 排查记录（2026-12-11；已固化为 `disk_budget_log_cap_migration_exclusions_and_sqlite_wal_limit_enforced`）。
- **Seen**：1（2026-12-11）

### 20. 业务层严禁隐式平台分支与 `cas_thumb_bytes()` 伪屏障，公理扫描器必须用词法状态机剥离注释与字符串
- **规则**：
  1. `cbx-app` 与 `cbx-shell-fsm` 生产代码严禁出现 `.is_wayland()`、`.is_x11()`、`OsKind::Windows/MacOs/Linux` 分支或 `#[cfg(unix|windows)]`；任何平台行为差异必须收口为 `PlatformCapabilities` 的正交语义能力位或下沉到 `cbx-platform-shared` 的 Trait（例如 `SystemBackend::default_text_editor_command`）。
  2. 同步等待单写者 `CoreEngineActor` 完成前置异步命令必须调用零 I/O 的 `engine.sync_barrier()`，严禁把扫描磁盘目录的 `cas_thumb_bytes()` 当作伪屏障。
  3. 架构公理源码扫描不得用 `line.split("//")` 粗糙截断，必须使用词法状态机跳过嵌套块注释、原始字符串和含 `https://` 的普通字符串字面量，防止误报或漏检。
- **原因**：分散的 `.is_wayland()` / `OsKind::` 分支会让平台逻辑反复渗透进 UI 与状态机；用 `cas_thumb_bytes()` 做屏障会在每次锁库、筛选和恢复时无谓触发全目录磁盘统计；简单 `//` 切分会把含 URL 的同一行后半截误当注释跳过检查。
- **铁证**：全仓历史 Issue 深度治理重构与模块化公理门禁升级（2026-12-16；已固化为 `business_and_ui_crates_forbid_os_family_cfg_and_implicit_platform_branching`、`production_app_forbids_cas_thumb_bytes_as_sync_barrier`、`counterexample_lexical_scanner_handles_nested_block_comments_urls_and_raw_strings`）。
- **Seen**：1（2026-12-16）

---

## 已晋升至 `docs/code-standards.md` / `architecture_axioms.rs` 的规则索引

- **Vault `VaultSessionGate` 单点门禁、遗留明文 API 清除与机密剪贴板出口强约束** → `architecture_axioms.rs`
- **全数据目录日志总字节硬封顶、迁移排除瞬态目录与 SQLite WAL `16 MiB` 封顶** → `architecture_axioms.rs`

- **14-Crate 严格 DAG 与同包兄弟故障域单文件零横向互引** → `architecture_axioms.rs`
- **全仓零 `enigo` / 零 `clipboard-rs` / 零 `tokio` / 零 `syntect` 依赖** → `architecture_axioms.rs`
- **Linux 托盘强制纯 Rust KSNI + `zbus`（零 GTK / 零 `dbus-send`）** → `architecture_axioms.rs`
- **`unsafe` 严格锁定在三端独立 OS Crate (`cbx-platform-{win,macos,linux}`)** → `architecture_axioms.rs`
- **应用层与存储层零 `target_os` 业务泄漏、UI 零 `rusqlite` 直连** → `architecture_axioms.rs`
- **Release 构建禁止 `panic = "abort"` 破坏解析隔离舱** → `isolation_bulkhead::tests`
- **严禁提交过程性 AI 草稿目录（`docs/superpowers/`）** → `architecture_axioms.rs`
- **中英文 i18n 100% 键对称与单文件 `<= 1,500` 行上限** → `architecture_axioms.rs`
- **禁止常量 `chunks_exact(N)`（Rust 1.100+ CI 兼容）** → `architecture_axioms.rs`
