# ClipboardX 工程规范与架构宪章 (`AGENTS.md`)

> 本文件为 ClipboardX 仓库的最高工程与架构契约。所有开发、重构、测试与代码审查必须严格遵守。

## 0. 开工必读与规范索引

- **改动代码前必须先读**：[LESSONS.md](LESSONS.md)（按日期计次演进的实战踩坑库；同一问题出现 ≥3 次即晋升为机器门禁）。
- **代码规范与强验收门禁**：[docs/code-standards.md](docs/code-standards.md)（一提交一目标、故意打坏红绿验收、多 Agent worktree 防撞、Commit Body 审计留痕、Tag ≠ Release）。
- **子系统契约文档**：[docs/subsystems/README.md](docs/subsystems/README.md)（含 [14-Crate 三层同异分离与单点排障契约](docs/subsystems/platform-isolation.md)；改子系统边界须同提交同步更新）。
- **社区 PR 安全熔断与致谢**：[docs/contributors.md](docs/contributors.md)（Harm-First 安全预检、分级署名与人工裁决边界）。

---

## 1. 产品定位

- **目标平台**：Windows / macOS / Linux（Windows 与 macOS 体验优先；Linux X11 全功能支持，Wayland 原生协议优先 + 优雅降级）。
- **核心原则**：纯离线单机、MIT 开源、极速无感直贴、开放历史存储与加密密码保险箱解耦、系统原生 + 按需插件化 OCR、零后台遥测。

---

## 2. 14-Crate 三层同异分离架构与严格 DAG

```text
crates/
├── cbx-model/                    # [SSOT][forbid(unsafe)] 领域模型、ThemeTokens、AppConfig、PlatformCapabilities、多屏几何、窗口角色注册表、事件与错误
├── platform/                     # 三层同异分离平台子系统（保留 crates/platform/** 路径无缝对齐三端 CI）
│   ├── cbx-platform-shared/      # [forbid(unsafe)] 8 大正交后端 Trait + 跨端 100% 共享算法（防回环、多屏几何、热键 FSM、拖放编解码、单实例锁、隐私标记）
│   ├── cbx-platform-win/         # [unsafe 隔离区] 共享唯一 src/ffi/ + 8 个零互调故障域单文件：{clipboard,desktop,display,drag,focus,input,system,window}.rs
│   ├── cbx-platform-macos/       # [unsafe 隔离区] 共享唯一 src/ffi/ + 8 个零互调故障域单文件：{clipboard,desktop,display,drag,focus,input,system,window}.rs
│   ├── cbx-platform-linux/       # [unsafe 隔离区] 共享唯一 src/ffi/(dlopen X11 + 纯 Rust zbus，零 dbus-send) + common/ + x11/ + wayland/
│   └── cbx-platform/             # [forbid(unsafe)] 纯安全统一门面：按 cfg(target_os) 条件链接单个 OS 包并编排跨能力协同（PlatformBundle）
├── cbx-storage/                  # [forbid(unsafe)] 合并 SQLite + CAS Blob 持久化、密钥派生与 Ditto 流式迁移
├── cbx-ocr/                      # [forbid(unsafe)] 纯安全异步 OCR 调度（零 target_os、插件验签、有界解压与子进程池）
├── cbx-updater/                  # [forbid(unsafe)] Ed25519 验签 + 流式 SHA-256 校验更新器（零 target_os）
├── cbx-sync/                     # [forbid(unsafe)] 按需零常驻端口局域网扫码秒传 + 客户端 E2EE WebDAV 增量 sync_oplog 同步（零 target_os）
├── cbx-engine/                   # [forbid(unsafe)] SoA 热索引 + 多维检索与语义解析 + 单写者 CoreEngineActor 发布 ArcSwap 快照
├── cbx-shell-fsm/                # [forbid(unsafe)] 纯函数窗口外壳状态机与确定性键盘焦点栈（零 UI 依赖）
├── cbx-ui-primitives/            # [forbid(unsafe)] 瘦身 gpui-kit 视觉原语、色阶缓存、精选本地 SVG、物理弹簧与统一 UiScale
└── cbx-app/                      # [forbid(unsafe)] GPUI 桌面端主机（[[bin]] `clipboardx` + 零 GPU 薄守护 `clipboardx-daemon`，零 rusqlite，零 target_os，单写者/FocusDriver/EffectExecutor）
```

**严格 DAG 依赖边（严禁反向、越层或循环依赖）**：
- `cbx-model`：零内部依赖。
- `cbx-platform-shared`、`cbx-storage`、`cbx-ocr`、`cbx-shell-fsm`、`cbx-ui-primitives`：仅依赖 `cbx-model`。
- `cbx-platform-{win,macos,linux}`：仅依赖 `cbx-model` + `cbx-platform-shared`，**三端互不依赖**；包内各故障域能力单文件仅允许依赖本包 `ffi/` 与 `cbx-platform-shared`，**严禁兄弟能力文件横向互相 `use`**。
- `cbx-platform`：全仓唯一按 `[target.'cfg(target_os = "...")'.dependencies]` 条件链接对应 OS 包的纯安全门面。
- `cbx-updater`：仅依赖 `cbx-model` + `cbx-platform-shared`。
- `cbx-sync`：仅依赖 `cbx-model` + `cbx-storage`。
- `cbx-engine`：仅依赖 `cbx-model` + `cbx-storage`（及可选 `cbx-sync`）。
- `cbx-app`：仅依赖纯安全门面（`cbx-platform` / `cbx-platform-shared`）与业务层，严禁直接依赖 `rusqlite` 或任何 OS 实现包 `cbx-platform-{win,macos,linux}`。

**单点排障铁律**：Windows / macOS / Linux 任一平台故障只在对应 `cbx-platform-{win,macos,linux}` 唯一的故障域单文件内修复，绝不波及同包兄弟能力文件、核心业务与其他两端（详表见 [docs/subsystems/platform-isolation.md](docs/subsystems/platform-isolation.md)）。

---

## 3. 工程原则与 SSOT

1. **SSOT 唯一定义**：`FilterTab`、`SmartSubtype`、`SettingsTab`、`ShortcutAction`、`ThemeTokens`、`AppConfig`、`PlatformCapabilities`、多屏几何与窗口角色唯一定义在 `cbx-model`。
2. **三层同异分离与高内聚**：跨端共性算法沉入 `cbx-platform-shared`；同端共享底层 FFI 沉入唯一的 `src/ffi/`；各故障域能力物理隔离在独立单文件且禁止横向互调；源码注释统一使用简洁英文描述职责与设计意图，严禁出现过程性阶段或方案代号。
3. **一步到位重构**：破坏式替换旧类型与旧字段，严禁保留过渡 shim、废弃别名或死代码。
4. **务实瘦身依赖**：瘦身使用 `gpui-kit = { version = "0.13.0", default-features = false, features = ["gpui-pre", "component", "x11"] }`，D-Bus 栈（`ksni` / `zbus`）强制 `default-features = false` + `async-io`（零 `tokio`、零外部 `dbus-send` 子进程），保留 `regex` 与 `mimalloc`，严禁引入 `enigo` / `syntect` / `gpui-kit-assets` / `tracing-appender` / `reqwest` / `tokio` / `clipboard-rs` / `clipboard-win` / `arboard`。

---

## 4. 代码质量门禁（Rust 2024）

- **工具链与 Lint**：`edition = "2024"`、`rust-version = "1.94"`；生产代码严禁 `unwrap` / `expect` / `panic` / `todo` / `unimplemented` 与任何 `#[allow(clippy::*)]`。
- **内存与隐私安全**：全仓仅 `crates/platform/cbx-platform-{win,macos,linux}` 允许 `unsafe` 且每块必附 `// SAFETY:`，其余 11 个 Crate 强制 `#![forbid(unsafe_code)]`；密钥字节统一用 `zeroize::Zeroizing<...>`，剪贴板写回/还原用 RAII Guard；`tracing` 日志严禁输出剪贴板明文、账号、密码或窗口标题。
- **提交前强门禁**：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 全绿；由 `crates/cbx-model/tests/architecture_axioms.rs` 自动强制校验 14-Crate DAG、同包兄弟能力文件零横向引用、`unsafe` 隔离、非平台零 `target_os`、Linux 零 `dbus-send`、全仓零 `#[allow(clippy::*)]`、禁用常量 `chunks_exact(N)`、瘦身依赖、UI 零 `rusqlite`、单文件 `<= 1,500` 行高内聚上限、中英文 100% 键对称及治理文档完整性。
- **测试组织**：单元测试内联于源码底部 `#[cfg(test)] mod tests`；集成/属性/契约测试置于各 crate 的 `tests/` 目录。
