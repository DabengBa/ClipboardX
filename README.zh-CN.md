<div align="center">

<img src="assets/brand/app_icon.svg" width="88" height="88" alt="ClipboardX 品牌图标" />

# ClipboardX

[English](README.md) · 简体中文

<p align="center" style="display: flex; justify-content: center; align-items: center; gap: 6px; flex-wrap: wrap;">
  <a href="https://github.com/GXSZone/ClipboardX/releases/latest" style="display: inline-flex; align-items: center;"><img src="https://img.shields.io/github/v/release/GXSZone/ClipboardX?style=flat-square&amp;color=3B82F6" width="94" height="20" alt="Release" style="display: inline-block; vertical-align: middle;" /></a>
  <a href="https://github.com/GXSZone/ClipboardX/blob/main/LICENSE-MIT" style="display: inline-flex; align-items: center;"><img src="https://img.shields.io/badge/License-MIT-22C55E?style=flat-square" width="82" height="20" alt="License: MIT" style="display: inline-block; vertical-align: middle;" /></a>
  <a href="https://www.rust-lang.org/" style="display: inline-flex; align-items: center;"><img src="https://img.shields.io/badge/Rust-2024%20Edition-F59E0B?style=flat-square" width="114" height="20" alt="Rust" style="display: inline-block; vertical-align: middle;" /></a>
  <a href="https://github.com/GXSZone/ClipboardX/releases/latest" style="display: inline-flex; align-items: center;"><img src="https://img.shields.io/badge/Platform-Windows%20%7C%20macOS%20%7C%20Linux-A78BFA?style=flat-square" width="210" height="20" alt="Platforms" style="display: inline-block; vertical-align: middle;" /></a>
  <a href="https://linux.do/" style="display: inline-flex; align-items: center;"><img src="https://img.shields.io/badge/Community-LINUX%20DO-06B6D4?style=flat-square" width="138" height="20" alt="LINUX DO" style="display: inline-block; vertical-align: middle;" /></a>
</p>

[官方网站](https://clipboardx.pages.dev) · [下载最新版安装包](https://github.com/GXSZone/ClipboardX/releases/latest) · [观看完整 36 秒有声高清宣传片 (1080p MP4)](assets/screenshots/clipboardx-promo-zh-preview.mp4)

<br />

<img src="assets/screenshots/promo-zh.gif" width="840" alt="ClipboardX V2 宣传片高光预览" />

</div>

---

## 界面预览

| 双栏主面板（Main V2 Light 四阶零描边） | 液态光学玻璃胶囊（38×58）与无抢焦单栏直贴 |
| :---: | :---: |
| ![双栏主面板 Main V2 Light](assets/screenshots/zh-v2-01-dual-light.png) | ![液态光学玻璃胶囊与无抢焦单栏直贴](assets/screenshots/zh-v2-02-capsule-slim.png) |

| 五维毫秒检索、智能解析卡与像素取色放大镜 | 1:1 原图预览、离线 OCR 与置顶桌面贴纸 |
| :---: | :---: |
| ![五维毫秒检索与像素取色放大镜](assets/screenshots/zh-v2-03-search-loupe.png) | ![1:1 原图离线 OCR 与置顶桌面贴纸](assets/screenshots/zh-v2-04-ocr-stickers.png) |

| 双栏防误贴批量管理与顺序粘贴队列 | 零常驻端口扫码秒传与客户端 E2EE 同步 |
| :---: | :---: |
| ![双栏防误贴批量管理与顺序粘贴队列](assets/screenshots/zh-v2-05-batch-queue.png) | ![零常驻端口扫码秒传与客户端 E2EE 同步](assets/screenshots/zh-v2-06-lan-sync.png) |

| 独立主口令加密保险箱与 2.2 MB 低内存实测 | One Dark 暗夜主题与自定义四阶色系派生 |
| :---: | :---: |
| ![独立主口令加密保险箱与 2.2 MB 低内存实测](assets/screenshots/zh-v2-07-vault-ram.png) | ![One Dark 暗夜主题与自定义四阶色系派生](assets/screenshots/zh-v2-08-night-theme.png) |

---

## 核心特性

- **原生 Rust + GPUI 单进程渲染**。在外观设置中选择自动、CPU 或 GPU，重启生效。自动模式在高刷或高缩放显示环境优先请求硬件加速。Windows 使用 Direct3D 11，macOS 使用 Metal，Linux 使用 WGPU，三端均保留软件渲染。
- **悬浮窗 ↔ 贴边光感玻璃胶囊 & 五种唤起位置**：失焦自动收拢为屏幕边缘 `38×58` 冰雾白磨砂胶囊，复制新内容时蓝绿流光脉冲提示，悬停即弹回、支持盲拖吸边；多屏下支持鼠标所在屏优先唤起，提供 **自动贴边 / 跟随鼠标 / 跟随输入光标 / 屏幕居中 / 记住上次位置** 五种策略，`Ctrl + \` 可在双栏与简洁单栏间 `180ms` 弹性切换。
- **桌面贴纸 / 贴到屏幕（Pin to Screen）**：可将任意截图、文本/代码便签、文件列表或色卡贴到屏幕最顶层独立悬浮（支持多张贴纸同时置顶）；支持左键盲拖、滚轮缩放（`50% ~ 250%`）、`Ctrl + 滚轮` 调透明度（`30% ~ 100%`）、一键复制 / OCR、双击或 `Esc` 快速关闭，并可在设置中自定义贴纸默认透明度与收起行为。
- **全局等比缩放与自定义配色**：支持 `90% ~ 150%`（5% 步进）全局等比界面缩放，窗口宽高、字体、行高与留白同步放大，彻底告别高分屏拥挤；支持任意 `#HEX` 自定义 **面板底色** 与 **主题强调色**（内置多款护眼暖纸 / 低饱和色点），自动派生 4 级零描边色阶并通过 WCAG 对比度保护文字可读性。
- **双模热键与一步直贴**：`Alt + V`（macOS `Cmd + Shift + V`，Windows 支持可选接管 `Win + V`）短按常驻、长按松手即收（内置长按防连发与防搜索框漏字保护）；单击 / `Enter` 无感直贴原窗口，`Ctrl + 1~9` 极速盲贴前 9 条。
- **多维毫秒检索、经典彩色徽章与分级图片预览**：融合 FTS5 全文、中文拼音首字母/全拼、模糊与正则（`/pattern/`）及前缀过滤（`type:image`、`app:chrome`）；提供「默认双行」与高对比度 WCAG AA 语义色「经典方块」列表样式；支持代码、JSON、JWT、色值（WCAG / OKLCH）、URL（去追踪参数）、单本地图片文件直览与离线 OCR（WinRT / macOS Vision / RapidOCR PP-OCRv4）；列表与自适应浏览统一复用 `256px` 缩略图缓存，仅在双栏显式 `1:1` 查看时按需加载原图。
- **极速历史库与独立加密保险箱解耦、扫码秒传、E2EE 同步与原子自更新**：开放历史库 `history.db`（零密钥环阻塞毫秒直开 + 内容寻址 CAS `.blob` 压缩去重）与强制主口令加密密码保险箱 `vault.db`（`Argon2id` + `XChaCha20-Poly1305` 信封 + ChaCha20 全页加密，全库强制 `PRAGMA temp_store = MEMORY`）物理隔离；支持 `账号 → Tab → 密码 → Enter` 一键连填并自动还原剪贴板、双栏专属批量管理、按需零常驻端口 **局域网扫码秒传**、客户端 **端到端加密（E2EE）WebDAV 增量同步**、**Ditto (`Ditto.db`)** 一键只读迁移、`.cbx` 便携归档、Linux 原生 Wayland 支持与签名原子自更新（含 Linux `.tar.gz` 双二进制成对原地替换），离线优先零遥测。

---

## 快捷键速查

| 快捷键 | 功能说明 |
| :--- | :--- |
| `Alt + V`（macOS：`Cmd + Shift + V`） | 智能双模呼出 / 收起（短按常驻，长按松手即收） |
| `Ctrl + \` | `180ms` 切换双栏 ↔ 简洁单栏 |
| `Ctrl + Alt + P` | 一键暂停 / 恢复剪贴板监听 |
| `Ctrl + Shift + G`（macOS：`Cmd + Shift + G`） | 顺序粘贴队列步进（依次直贴队列中的下一条） |
| `Enter` / 左键单击 | 直接粘贴到原窗口（保险箱页为**一键连填**） |
| `Shift + Enter` | 纯文本粘贴（保险箱页为仅填密码） |
| `Ctrl + Enter`（macOS：`Cmd + Enter`） | 仅复制选中项（不触发直贴）并自动收起面板 |
| `Ctrl + 1` ~ `Ctrl + 9` | 极速直贴第 1 ~ 9 条记录 |
| `Ctrl + T`（macOS：`Cmd + T`） | 将当前选中条目贴到屏幕（置顶桌面贴纸） |
| `Ctrl + P` / `Ctrl + S`（macOS：`Cmd + P` / `Cmd + S`） | 固定到列表顶部 / 加入或移出「★ 收藏」 |
| `Esc` | 清空搜索词，再按一次收起回到贴边胶囊或托盘（贴纸内为关闭贴纸） |

---

## 下载安装

前往 [GitHub Releases](https://github.com/GXSZone/ClipboardX/releases/latest) 获取全平台预编译安装包：

| 平台 | 安装包 |
| :--- | :--- |
| **Windows (x86_64)** | `clipboardx-windows-x86_64-setup.exe`（安装器） · `clipboardx-windows-x86_64-portable.zip`（便携版） |
| **macOS (Apple Silicon)** | `clipboardx-macos-aarch64.dmg` · `clipboardx-macos-aarch64.zip` |
| **macOS (Intel)** | `clipboardx-macos-x86_64.dmg` · `clipboardx-macos-x86_64.zip` |
| **Linux (x86_64)** | `clipboardx-linux-x86_64.AppImage` · `clipboardx-linux-x86_64.tar.gz` |
| **Linux (ARM64，待发布)** | `clipboardx-linux-aarch64.AppImage` · `clipboardx-linux-aarch64.tar.gz` |

> **macOS 首次打开**：发布包采用 ad-hoc 签名，未经 Apple 公证。手动安装和 Homebrew 安装都可能被 Gatekeeper 拦截。请先核实下载来源，再参考 [Apple 的安全说明](https://support.apple.com/zh-cn/102445)。若核实来源后系统仍提示「已损坏，无法打开」，可在终端执行一次：
> ```bash
> xattr -dr com.apple.quarantine /Applications/ClipboardX.app
> ```

### Homebrew（macOS 13 及以上，Apple Silicon / Intel）

本仓库同时作为 Homebrew tap，自动选择对应架构的安装包。首次安装时添加 tap，再选择一个通道：

```bash
brew tap gxszone/clipboardx https://github.com/GXSZone/ClipboardX.git
```

| 通道 | 安装命令 |
| :--- | :--- |
| [稳定版](Casks/clipboardx.rb) | `brew install --cask gxszone/clipboardx/clipboardx` |
| [Beta 版](Casks/clipboardx@beta.rb) | `brew install --cask gxszone/clipboardx/clipboardx@beta` |

两个通道共用 `ClipboardX.app` 和本地数据，不能同时安装。切换前请备份数据，先普通卸载当前版本（**不要加 `--zap`**），再安装另一版本。旧版本可能无法读取新版数据。Homebrew 不会修改应用内更新通道；如使用应用内更新，请在「设置 → 关于」中选择相应通道。

以下命令以稳定版为例，Beta 版请将 `clipboardx` 替换为 `clipboardx@beta`（tap 名称不变）。

- **升级**：可使用应用内更新，或运行 `brew upgrade --cask --greedy clipboardx`。
- **普通卸载**：`brew uninstall --cask clipboardx` 保留本地数据和设置。若已开启登录自启，请先在应用内关闭。
- **卸载并清理**：改用 `brew uninstall --cask --zap clipboardx`。**请先备份**：此命令会移除登录自启项，并将 `~/Library/Application Support/ClipboardX`（含默认存储的剪贴板历史、保险箱和设置）、缓存及偏好移至废纸篓。自定义或便携数据目录不会被清理，但指向自定义目录的配置会被移除。
- **移除安装源**：卸载后可运行 `brew untap gxszone/clipboardx`。

---

## 仓库架构

ClipboardX 采用 **25-Crate 分层架构**与严格 DAG 依赖：22 个上层与核心 crate 全部强制 `#![forbid(unsafe_code)]`，所有 OS 原生 FFI 物理隔离在三个互不依赖的平台 crate（`cbx-platform-{win,macos,linux}`，同端共享唯一 `src/ffi/`、兄弟故障域模块零横向互引）中并按目标平台条件链接；全平台实现 **零 `enigo`、零 `clipboard-rs` 依赖**（Windows 单锁原生剪贴板与 `SendInput`、macOS `NSPasteboard` 与 `CGEvent`、Linux 动态 `dlopen` `libX11`/`libXtst` + 纯 Rust `zbus` Wayland 原生协议接入），配合单写者 `CoreEngineActor` 无锁 `ArcSwap` 快照与瘦身 `gpui-kit 0.13` 驱动三端一致体验。

| Crate | 职责 |
| :--- | :--- |
| `cbx-domain` | 唯一事实来源（SSOT）：便携领域模型、`PlatformCapabilities`、主题色表、多屏几何、窗口角色、快捷键、`AppConfig` 与错误契约 |
| `cbx-config` | 进程配置：声明式 CLI 规格、`AppPaths` 目录解析与存储位置迁移、原子 TOML `ConfigStore`、崩溃安全原子写入与中英文 i18n（`t!`） |
| `cbx-content` | 纯函数内容分析：流式子类型探测、颜色/URL/时间戳/JWT/Base64/语法解析、语义与敏感识别、分层预览脱敏、文本清洗与变换、分词、拼音与解析防崩隔离舱 |
| `cbx-platform-shared` | 纯安全跨平台基座：8 大正交 OS 后端 Trait 及窗口标识类型、防自回环、错位乱码自愈、多屏 DPI 几何、热键状态机、`QuirkEngine`、拖放编解码与隐私标记规则 |
| `cbx-platform-win` | Windows 物理隔离后端（`unsafe` 边界）：Win32/DWM/OLE、非空 `HWND_MESSAGE` 单锁剪贴板、`WH_KEYBOARD_LL`、`SendInput`、分层冻帧幕布过渡与 OLE 原生拖出 |
| `cbx-platform-macos` | macOS 物理隔离后端（`unsafe` 边界）：AppKit/CoreGraphics/AX、`NSPasteboard`、`CGEvent` 原子粘贴、异构 Retina 独立缩放、全屏 Spaces 浮层与 `NSDraggingSession` |
| `cbx-platform-linux` | Linux 物理隔离后端（`unsafe` 边界）：动态 `dlopen` `libX11`/`libXrandr`/`libXFixes`/`libXtst`、XDND v5 原生拖出、纯 Rust `ksni`/`zbus` 托盘及 Wayland Portal/EIS 接入 |
| `cbx-platform` | 纯安全统一平台门面（仅条件链接当前平台 OS crate）：输出 `PlatformBundle`，编排剪贴板监听、粘贴前验靶与 `SecureInput` 重检、自动连填及动态 `QuirkEngine` |
| `cbx-storage` | 存储持久化：明文极速 SQLite `history.db` + LZ77/无损 WebP CAS `.blob`、强制主口令加密 `vault.db`、策略驱动 `OsSecretStore` 与 Ditto 流式迁移 |
| `cbx-ocr` | 纯安全异步 OCR 调度：系统原生识别（WinRT / macOS Vision）与 Ed25519/SHA-256 验签有界解压子进程插件池 |
| `cbx-updater` | 三端自更新器：Ed25519 清单验签、256 MiB 流式 SHA-256 校验、SemVer 2.0 排序与原子交换/事务回滚（macOS `renamex_np`） |
| `cbx-sync` | 按需零常驻端口局域网扫码秒传 + 客户端 `Argon2id + XChaCha20-Poly1305` 端到端加密 WebDAV 增量 `sync_oplog` 同步 |
| `cbx-engine` | SoA `HotIndex` 热索引、五维混合检索（FTS5/拼音/模糊/正则/标签）、`.cbx` 归档与单写者 `CoreEngineActor` |
| `cbx-shell-fsm` | 纯函数窗口外壳状态机、焦点仲裁、安全悬停三角走廊与顺序粘贴队列（零 UI 依赖） |
| `cbx-ipc` | 进程内宿主端口与跨边界数据类型（`host`） |
| `cbx-client` | UI 侧 `Host` 句柄：视图经 `cbx-ipc::host` 的类型化能力端口访问宿主 |
| `cbx-ui-primitives` | 瘦身 `gpui-kit` 视觉原语、色阶缓存、精选本地 SVG、弹簧动效参数与全局等比 `UiScale` |
| `cbx-host` | 唯一宿主：`AppRuntime`、配置持久化、受管后台 worker、CLI 解析与一次性任务、单实例启动与 Clean-Room 重启 |
| `cbx-ui-core` | 共享 UI 端口/类型、焦点驱动、GPUI 平台桥接、格式化辅助与确定性测试辅助 |
| `cbx-ui-vault` | 密码隔离账户保险箱 UI（解锁面板、列表与详情编辑器） |
| `cbx-ui-history` | 剪贴板历史面板、列表/预览渲染、批量管理、撤销、标签/分组浮层与预览加载器 |
| `cbx-ui-settings` | 设置中心标签页与卡片（外观、快捷键、隐私、OCR、存储、同步、更新说明与保险箱设置） |
| `cbx-ui-shell` | GPUI 窗口外壳协调器、胶囊形变、悬停预览、右键弹窗、托盘菜单、冒烟测试及启动/CLI 分发 |
| `cbx-app` | 极薄组合根，只构建一个 `clipboardx` 二进制（零 `rusqlite`、零 `target_os`） |

---

## 构建与运行

```bash
# 启动桌面应用
cargo run -p cbx-app

# 运行全仓编译检查、Clippy 门禁与单元测试
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

---

## 开源协议

基于 [MIT License](LICENSE-MIT) 开源。
