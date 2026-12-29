<!-- reviewed-through: v0.8.23 (2026-12-23 +0800) -->
# ClipboardX 实战经验教训库 (`LESSONS.md`)

> 本文件记录真实踩坑沉淀的高信号规则。**改动代码前必读。**
>
> **运作规则**：
> 1. 每条活跃教训须包含 **规则 → 原因 → 铁证 → `Seen`**；同一模式在不同日期命中 ≥3 次即晋升至 [docs/subsystems/engineering-workflow.md](docs/subsystems/engineering-workflow.md) 或 `crates/cbx-domain/tests/architecture_axioms.rs` 机器门禁。
> 2. 已由机器门禁拦截的规则归入下方速查表，正文仅保留无法静态检查的实战踩坑。

---

## 一、已晋升机器门禁速查表（`architecture_axioms.rs` 强守护）

| 约束领域 | 核心红线 | 机器门禁锚点 |
| :--- | :--- | :--- |
| **依赖与平台隔离** | 严禁 `enigo`/`clipboard-rs`/`tokio`/`syntect`/`libappindicator`、UI 零 `rusqlite`；非平台层零 `target_os` / `cfg(unix\|windows)` / `.is_wayland()` / `OsKind::` 分支；`unsafe` 仅限三端 OS crate | 已固化为 `lean_dependencies_and_app_zero_rusqlite`、`non_platform_crates_contain_zero_target_os_conditionals`、`business_and_ui_crates_forbid_os_family_cfg_and_implicit_platform_branching`、`unsafe_code_strictly_quarantined_to_three_os_platform_crates` |
| **Lint 与高内聚** | 全仓零 `#[allow(clippy::*)]`、禁用常量 `chunks_exact(N)`（统一 `as_chunks::<N>()`）、单文件 1,500 行棘轮（超限须登记 `LINE_BUDGET_EXCEPTIONS` 上限且只降不升）、中英文键与占位符对称 | 已固化为 `zero_clippy_allows_zero_const_chunks_exact_and_line_budget_ratchet`、`bilingual_locale_files_maintain_strict_key_and_placeholder_symmetry` |
| **Vault 与机密剪贴板** | 保险箱会话仅经私有 `VaultSessionGate`（严分主动续期与被动读取），移除遗留明文 API；密码/TOTP 写入统一走静默机密通道与 30s 自毁 | 已固化为 `vault_session_gate_is_sole_accessor_and_legacy_plaintext_apis_are_removed`、`vault_secret_clipboard_writes_and_totp_renders_use_guarded_channels` |
| **磁盘预算与伪屏障** | 日志统一 `DiskBoundedRollingLog`（单日 8 MiB / 目录 32 MiB）、迁移排除 `logs`/`updates`、SQLite WAL 封顶 16 MiB；同步屏障用 `engine.sync_barrier()` 禁调 `cas_thumb_bytes()` | 已固化为 `disk_budget_log_cap_migration_exclusions_and_sqlite_wal_limit_enforced`、`production_app_forbids_cas_thumb_bytes_as_sync_barrier` |
| **归档、重启与退役符号** | 已删除的双进程符号（`WorkerIpcClient`、`run_thin_daemon` 等）保持零命中；`.7z`/macOS ZIP 解包前置清单审计、`0o0777` 权限掩码；自更新锁释放后 Clean-Room 重启；Mutter `transfer_async` 限流；`--check-update-once` 只读 Fail-Closed | 已固化为 `destructive_audit_invariants_lock_archive_gates_relaunch_and_compositor_caps` |
| **内存释放不换出** | 回收只归还分配器已释放的页（`malloc_trim` / `malloc_zone_pressure_relief`），禁止 `EmptyWorkingSet` / `SetProcessWorkingSetSize` / `MADV_PAGEOUT` / `MADV_DONTNEED` / `MADV_COLD` 把活跃页推入页面文件、swap 或压缩内存 | 已固化为 `memory_release_never_forces_live_pages_to_disk`、`counterexample_forced_eviction_detector_flags_api_calls_and_ignores_comments` |
| **线程与 UI 写操作** | `cbx-app` 生产代码禁止 `let _ =` / `.ok()` 丢弃线程创建错误（统一 `worker_supervisor`）；UI 目录关键写操作禁止 `let _ =` 吞错 | 已固化为 `cbx_app_forbids_discarded_thread_spawns`、`ui_modules_forbid_discarding_critical_write_results` |
| **词法扫描与文档同步** | 公理扫描须用词法状态机跳过嵌套块注释与含 URL 的字符串；变更日志、相对链接、`CliSpec` 保持同步 | 已固化为 `counterexample_lexical_scanner_handles_nested_block_comments_urls_and_raw_strings`、`markdown_relative_links_and_subsystem_code_paths_resolve_on_disk` |

---

## 二、活跃实战教训（静态扫描难以直接拦截的高频坑）

### 1. macOS 菜单栏应用必须在 `[NSApp run]` 前后维持 `Accessory` 激活策略
- **规则**：`gpui-kit 0.13.0` 下，macOS 启动 `Application` 必须按能力位（`should_remember_window_on_launch()`，切勿对 Linux 开启）附加 `.with_windowing(WindowingRequest::Headless)`，并在窗口显隐路径通过 `ensure_accessory_activation_policy()` 维持 `NSApplicationActivationPolicyAccessory`。
- **原因**：`gpui-pre-macos` 在 `did_finish_launching` 会先按默认 `Regular` 设置激活策略，不提前声明 `Headless` 会导致 Dock 闪现图标且内部状态失同步。
- **铁证**：Issue `#2`、commit `a480885`、`50f6dd1`。
- **Seen**：2（2026-12-04, 2026-12-09）

### 2. macOS 自更新必须走 `.app` 整包原子交换并设有限超时
- **规则**：macOS 不得做单二进制原地覆盖；须 `ditto` 前置审计解包后同卷 `renamex_np(RENAME_SWAP)` 交换整包，启动等待设 60s 上限，清理暂存目录时同步清理悬空 `active` 软链。
- **原因**：仅换 Mach-O 会破坏 `.app` 整体签名；无上限轮询会导致 helper 永不退出。
- **铁证**：Issue `#6`、PR `#7`、commit `60dc37c`、`66f61b2`。
- **Seen**：2（2026-12-04）

### 3. 启动失败严禁静默退出；UI 状态必须消费真实能力探针
- **规则**：`AppRuntime::bootstrap()` 失败须弹跨平台原生错误框展示原因与日志目录，不得仅 `eprintln!` 退出；OCR、自动粘贴、全局热键、自更新方式等 UI 文案与交互必须统一消费 `PlatformCapabilities` / `CapabilityState` / `SelfUpdateStrategy`，不得假设所有系统能力一致。
- **原因**：Linux 极简 WM 无原生 OCR 或无 keyring daemon 时，假就绪或静默退出会让用户无从排查。
- **铁证**：Issue `#5`、`#10`、`#66`、commit `d13de46`、`9edf458`。
- **Seen**：3（2026-12-04, 2026-12-20）

### 4. Windows `GWLP_WNDPROC` 子类化按 HWND 独立映射并保留至 `WM_NCDESTROY`
- **规则**：子类化统一经 `global_subclass_chain_table()` 按 `hwnd` 独立记录原始 `WNDPROC`；`reset_*_window()` 仅注销角色槽位，仅在 `WM_NCDESTROY` 转发回原 `WNDPROC` 返回后调用 `take_on_ncdestroy`。
- **原因**：`gpui-pre-windows` 延后异步 `DestroyWindow(hwnd)`，提前清零 `ORIG_WNDPROC` 会丢销毁消息引发 `0x80070578` 崩溃。
- **铁证**：commit `0d1a0b8`、`crates/platform/cbx-platform-win/src/ffi/win32_hwnd.rs`。
- **Seen**：1（2026-12-07）

### 5. 持 GPUI `&mut App`/`&mut Context`/`&mut Window` 借用期间严禁同步调用可重入原生 API
- **规则**：
  1. 持 GPUI 借用期间只做纯计算与状态写入，严禁同步调用 `SetWindowPos`、`ShowWindow`、`DoDragDrop`、同步 `SC_SIZE` 或任何会同步派发 `WM_MOVE`/`WM_SIZE`/`WM_NCCALCSIZE` 的原生 API；
  2. 原生窗口可见性、位置、尺寸、置顶、阴影命中区变更统一经 `cx.spawn`、`window.defer` 或 `PostMessageW` 延后至异步顶层执行，并携带单调 `bounds_gen`/`focus_gen`/`geom_gen` 令牌确认请求未过期；
  3. `render`/`window.draw` 同步路径禁止触碰原生窗口 API；跨屏浮窗须动态查目标屏 `monitor_scale_factor_at`；平台回调不得反向同步进入 GPUI（只经无锁队列 + wakeup）。
- **原因**：`WM_MOVE`/`WM_SIZE` 会同步重入 `AsyncApp::update_window`，持借用调用会触发 `RefCell already borrowed` 丢布局更新或阻塞后台唤醒。
- **铁证**：commit `e8388a8`、`crates/cbx-ui-shell/src/effect_main_window.rs`、`crates/cbx-ui-shell/src/workspace_render.rs`。
- **Seen**：2（2026-12-07, 2026-12-09）

### 6. Release 必须保持 `panic = "unwind"`；设计软件格式过滤不得误杀纯选区图片
- **规则**：根 `Cargo.toml` 的 `[profile.release]` 必须保持 `panic = "unwind"` 以保障 `catch_unwind` 解析隔离舱有效；`is_heavy_deferred_design_format` 仅在已有实质文本且无现成 `PNG` 时跳过慢速回退光栅化，无文本的 Photoshop/Illustrator 选区图片必须保留捕获。
- **原因**：`panic = "abort"` 会剥离栈展开表使 `catch_unwind` 失效；一刀切禁用图片读取会误丢设计软件选区复制。
- **铁证**：2026-12-09 全仓审计、`crates/cbx-content/src/isolation_bulkhead.rs`。
- **Seen**：1（2026-12-09）

### 7. 内存回收只释放空闲页；分配器保留策略须三端实测
- **规则**：回收只能丢弃缓存与渲染资源，并让分配器归还已释放的页；禁止强制换出活跃页（门禁见速查表）。内存验收使用不受工作集缩减影响的口径：Windows 提交内存（Private Bytes）、Linux 匿名 PSS 加 `VmSwap`、macOS physical footprint。引入、保留或调整分配器及其选项，须附三端对比数据；内存与延迟必须在同一构建、同一配置、同一场景下同时验收，不得只报其中一项。
- **原因**：强制缩减工作集只是把活跃页推进页面文件或 swap，任务管理器数字变小，提交内存不变，再次唤出时要从磁盘读回；分配器默认的保留策略会白占数十 MiB。
- **铁证**：2026-12-24 三端实测：Windows 工作集缩到 9 MiB 时提交内存仍为 110 MiB，闲置后唤出慢约 37 ms、约 1.2 万次缺页；Linux `mimalloc` arena 提前提交叠加透明大页占用 45 MiB `AnonHugePages`，单进程 swap 2.9 MiB；macOS `mimalloc` 滞留 30–45 MiB 后改用系统分配器（v0.8.10）。
- **Seen**：3（2026-12-14, 2026-12-24, 2026-12-24）
- **结论**：三端统一使用系统分配器。2026-12-24 同场景对比：Windows 系统堆隐藏后提交内存 73 MiB 对 mimalloc 106 MiB；Linux glibc（`M_ARENA_MAX=2`）匿名 PSS 11.9 MiB 对 15.5 MiB；唤出与隐藏延迟无差异，mimalloc 仅在微秒级分配密集路径占优。

### 8. 跨平台 CI 单测与无头运行器约束
- **规则**：
  1. 无头 GPUI UI 测试（`AppRuntime::new_for_headless_ui_test`）须注入内存模拟剪贴板后端，严禁依赖宿主机 `DISPLAY`/`WAYLAND_DISPLAY` 或污染宿主机剪贴板；
  2. Windows 测试桩禁用 `powershell.exe` 冷启动（统一用纯 `cmd.exe` 内建指令）；Unix `flock` 须用 RAII 显式 `unlock()`；Linux 写盘赋权后立即 `spawn` 须走 `ETXTBSY` 短退避重试；
  3. macOS 单测不得在工作线程调强主线程 AppKit 对象；`.app` 签名集成测试须编译原生非 `arm64e` 测试桩。
- **原因**：无头 CI 缺显示服务器或交互式 `WinSta0`、`powershell.exe` 冷启动慢、macOS `arm64e` 系统二进制重签会被 AMFI `SIGKILL`。
- **铁证**：CI run `47350309145`、`47361489260`、`50674360228`，commit `f329536`、`79381de`。
- **Seen**：3（2026-12-04, 2026-12-07, 2026-12-21）

### 9. 缩略图优先预览与单槽原图按需释放
- **规则**：入库与列表缩略图上限 256px。单栏悬停与双栏默认先显示缩略图，停稳后后台读取图片生成最长边 768px 的中清预览，禁止另外落盘。双栏显式点击查看原图、双击 1:1 或滚轮放大时才按需加载最长边 2048px 的原图档。中清与原图复用单槽，退出、切图、隐藏时取消和释放。禁止将中清或失败回退误标为原图。
- **原因**：大尺寸图片扫过列表同步解码原图会造成明显卡顿；回退缩略图误标全分辨率会导致原图恢复后预览持续发糊。
- **铁证**：Issue `#64`、commit `146adac`。
- **Seen**：2（2026-12-04, 2026-12-20）

### 10. 多 Agent 协作与 Windows PowerShell 5.1 命令行纪律
- **规则**：并发会话须使用独立 git worktree；PowerShell 5.1 不支持 `&&`/`||` 及 `Select-String -Path` 中的 `**` 通配符；发送含反引号的 `gh` 评论必须使用单引号 here-string（`@' ... '@`）。
- **原因**：双引号内反引号会被 PowerShell 转义吞掉，共享工作树易串入其他会话改动。
- **铁证**：Issue `#8` 评论修复、多波并行重构实践。
- **Seen**：3（2026-12-04, 2026-12-09, 2026-12-21）

### 11. 发版铁律：必须先等 `main` 最终提交三端 CI 全部通过，再对同一 SHA 打 Tag
- **规则**：推送 `main` 后严禁提前或同步推送 `vX.Y.Z` tag；须确认 `windows-latest`、`macos-15`、`ubuntu-latest` 三端 CI 全部 `success` 后再对同一 `HEAD` SHA 推送 tag，且仅在 Release 产物与校验清单全部上传后才宣告发版完成。
- **原因**：提前推 tag 会在 CI 尚有跨端失败时直接触发正式构建流水线。
- **铁证**：CI run `47361517966`、`50674360228`（拦截无头 Linux 测试问题后再绿灯发 `v0.8.23`）。
- **Seen**：2（2026-12-04, 2026-12-21）
