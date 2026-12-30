# 工程验收、发版与社区 PR 安全规范 (`docs/subsystems/engineering-workflow.md`)

> 适用范围：提交代码、红绿验收、多 Agent 协作、发版与外部社区 PR 审查。

---

## 1. 变更质量原则

| 规则 | 审查要点 |
| :--- | :--- |
| **一提交一目标** | 每个 commit 只解决一个明确问题；顺路发现的无关 Bug 或重构另起 commit，保证任意修复可独立 `revert`。 |
| **覆盖所有同类分支（Sibling）** | 修复一处问题时全局检索同模式代码（其他平台分支、其他视图入口、其他提示文案与调用方）一并修齐。 |
| **全链路闭环检查** | 从输入/OS 事件追到落盘/UI 呈现/资源释放，单个辅助函数正确不代表端到端正确。 |
| **读取失败为「未知」，绝非「空」** | 配置、密钥、更新状态、权限检查发生读取/解析错误时一律 Fail-Closed，严禁静默重建、覆盖密钥或放行。 |
| **不覆盖用户显式配置** | 新增默认值或自动策略时必须测试“用户已设定不同值”的场景。 |
| **高频路径按调用频率计费** | 剪贴板轮询、热键回调、每帧渲染与列表刷新严控分配与 I/O，先短路再重解析。 |
| **三端差异严守单点隔离** | 平台差异仅落于 `crates/platform/cbx-platform-{win,macos,linux}` 与 `PlatformCapabilities`/`cbx-shell-fsm::policy`，业务层禁散落 `#[cfg(target_os)]`。 |
| **按目标 OS 真实行为验证** | 与 OS 协议、剪贴板隐私标记、打包签名交互时核查真实系统行为，不靠猜测。 |
| **文档同提交同步、禁写易过期计数** | 仅写入当前分支已落地的长期不变量；严禁维护历史提交流水表、硬编码测试数或引入过程草稿。 |

---

## 2. 测试与「反自欺欺人」验收标准

任何修复或特性合入前必须满足以下条件，并在 **Commit Body** 留痕：

1. **「故意打坏」红绿验证（Break It On Purpose）**
   - Bug 修复必须附带回归测试，并确认临时回退修复逻辑后新测试跑出真实行为级 `FAIL`（编译失败或跳过不算数），恢复后全绿。
   - 在 Commit Body 写明“哪个测试守住了该修复，以及未修复前的失败行为”。
2. **测试沙箱化与零外网依赖**
   - 所有测试运行在独立临时目录，严禁读写宿主机真实数据库、`config.toml`、Keychain 或真实剪贴板；不依赖实时公网接口；后台线程、子进程与锁须在测试结束前回收。
3. **禁止绕过失败或门禁**
   - 不得以“主干原本就红”或“单独跑能过”绕过失败；严禁新增 `#[allow(clippy::*)]`。
4. **全仓门禁 + 跨端静态校验**
   - 本地必跑：
     ```powershell
     cargo fmt --all -- --check
     cargo check --workspace --all-targets
     cargo clippy --workspace --all-targets -- -D warnings
     cargo test --workspace --all-targets
     ```
   - 改动涉及 `cbx-platform-macos`、`cbx-platform-linux`、`cbx-updater` 或 `cfg(unix)` 时，在 Windows 宿主机须使用 `cargo clippy --target {aarch64-apple-darwin,x86_64-apple-darwin,x86_64-unknown-linux-gnu} -- -D warnings` 做交叉静态校验。
   - 未真机实测的平台行为，必须在 Commit Body 与汇报中如实注明“未真机实测”。

### 单进程渲染与关窗回归

- 三端共用 GPUI 视图与同一修订的 `gpui-pre-swrast`。默认由 Windows 分层窗口、macOS IOSurface 和 Linux 共享内存呈现。对照时分别在测试子进程设置 `GPUI_WINDOWS_RENDERER=d3d11`、`GPUI_MACOS_RENDERER=metal`、`GPUI_LINUX_RENDERER=wgpu`，记录实际后端与可执行文件哈希。Windows 的系统合成器仍可能使用 GPU。
- Windows 适配层位于 `third_party/gpui-pre-windows`，基于 Apache-2.0 的 `gpui-pre-windows 0.3.16`。升级时核对 `Cargo.toml` 中的上游修订、许可证、字体子像素顺序、会话恢复、窗口样式和软件绘制缓冲区。MSVC 构建检查延迟导入表，另外核对运行时模块和显存。保留 D3D11 对照入口。
- 通过 `cargo build --release -p cbx-app --features cbx-ui-shell/perf-probe` 构建。用独立空路径运行 `--perf-stage f-wake --data-dir <新的绝对路径> --perf-hold-ms 2400`。检查五次 `awake`、两次 `retired`、第二次窗口帧回调和 `finish`。Windows 还应确认两次会话均已断开。其他平台须另查原生窗口和缓冲池释放。帧回调、实体销毁、进程内存与实际显示分别记录。
- 正式切换前覆盖透明边缘、缩放、字体、图像、预览、拖放、输入法、焦点、快速重开和多窗口并存。单项探针不代表包含监听、托盘和后台服务的完整常驻。

---

## 3. 多 Agent 协作、Git 纪律与发版准则

Linux 在 x86_64 和 aarch64 原生运行器中分别构建并验证 AppImage 和 tar.gz。两个架构的 tar.gz 均只含 clipboardx。构建和签名前均流式核对完整 ELF、256 MiB 解包上限、tar 结束区和 gzip 尾部，拒绝截断、拼接与多余数据。构建时另比对原始二进制摘要。过渡副本随 v0.8.25 退役。四个 Linux 资产必须具备与架构和包格式一致的签名清单条目，缺少签名密钥时停止发布。签名前逐一核验 Windows x86_64 便携包和安装包、macOS 双架构 ZIP 和 DMG、Linux 双架构 AppImage 和 tar.gz。目录与 SHA256SUMS.txt 必须逐项一致，拒绝缺失、空文件、重复校验行、非普通文件及未知额外产物。若提供 Windows ARM64 便携包，同步验收并加入更新清单。

四组构建上传前记录标签、提交、工作流运行 ID、目标组及每件产物的长度与 SHA-256。签名前在隔离目录核对实际收集到的文件，包括 Windows 安装程序与两份 DMG。全部一致才交付签名目录。构建记录仅在工作流内部传递，不随版本发布，也不替代更新器验签。

Windows 便携 ZIP 和 macOS 应用 ZIP 在构建机上必须回读唯一的主程序，核对架构、大小以及与打包输入一致的 SHA-256。macOS 以本地签名后的应用内程序为准，并验证 DMG 完整性。发布任务收集 ZIP 时再次检查程序路径、架构与解压大小，失败时停止签名。归档验证不代替系统签名、安装和升级回退演练。

1. **Worktree 会话独占**：并发 Agent 须使用独立 git worktree，严禁共用 checkout/index 或清理其他会话文件；避免单机并发从零冷编译完整 workspace。
2. **提交前“图货核对”**：每次 commit 后、推送前核对 `git show --stat HEAD` 与 `git log -1 --format=%B`，确认无夹带无关文件或误删测试，且 Commit Body 非空。
3. **过程文档零入库**：临时规划、草稿、报告严禁写入仓库目录（`.trae/`、`docs/superpowers/`、`docs/architecture/`、`docs/arch-v2/` 已由 `.gitignore` 与公理双重拦截）。
4. **评审准则**：必须拉到最新 `main` 真跑全量门禁，不能只看 diff；合并社区 PR 前用 `gh pr merge --match-head-commit <sha>` 锁定审查 SHA。
5. **发版准则（Tag ≠ Release）**：
   - 发布标签必须为小写 `v` 加完整包版本，含预发布后缀。构建前用 Cargo 元数据核对应用、宿主、设置中心和更新器的实际版本。离线签名工具在读取产物和密钥前再次核对自身编译版本。标签错配时停止，避免安装后的版本判断与更新清单不一致。
   - Windows Setup 通过 [专用安装工作器](../../crates/cbx-host/examples/windows_setup.rs) 持有安装目录和更新会话锁，在同卷流式校验暂存文件、快照旧版并调用 Win32 原子替换。主程序成功替换后才轮换回退版本。重试先核对已完成的快照与现有程序，未替换时保留上一代备份，主程序缺失时优先恢复完整快照。遇到运行中的目标可执行文件时安装退出，用户可关闭应用后重试。卸载仅清理由当前安装拥有的程序、注册项和快捷方式，保留用户配置及其他路径的安装。
   - Linux AppImage 的 XKB/XCB 备用库从 Ubuntu 22.04 构建镜像导出。上传前在同一镜像核对完整包的应用 ELF 和备用库，并运行解包模式的 `--version` 与裸候选输出比对。
   - 严禁未经用户明确指令擅自 `git push` 或打 Tag；
   - 正式发版须同时满足：① 目标 SHA 的三端 GitHub Actions CI 全部 `success`（`cancelled` 不算）；② 打 Tag 前先 `git fetch --tags` 确认版本号无冲突；③ GitHub Releases 页面确认 Windows / macOS (`aarch64` & `x86_64`) / Linux 全部构建产物、`SHA256SUMS.txt` 与签名清单 `clipboardx-manifest.json` 均已上传且标记为 `Latest`。

---

## 4. 社区 PR 安全熔断（Harm-First）与致谢规则

### 安全熔断（先查危害，再跑代码）
本地检出并运行任何外部社区 PR 前必须通读完整 diff；**命中以下任一条立即暂停执行并交由人类 Maintainer 人工裁决**，严禁在存有真实数据的环境运行：
1. 修改 `.github/`（工作流、权限、Secrets）、发版/打包/签名脚本或 Ed25519 公钥常量；
2. 新增未授权网络请求、域名、遥测上报、推广链接，或将剪贴板内容、日志、密钥、配置外传；
3. 在无关路径读写用户凭据库、`.master.key`、`vault.db`、`history.db` 或宿主敏感目录；
4. 引入违背瘦身原则的新依赖（如 `tokio`/`reqwest`/`hyper`/`enigo`）、`[patch]`/`git` 依赖、预编译二进制、`build.rs` 联网下载或混淆载荷；
5. 将 `unsafe` 扩散到 `crates/platform/cbx-platform-{win,macos,linux}/` 之外，或用 `#[allow(...)]` 绕过门禁。

### 快速礼貌关闭情形
- 直接违背 `AGENTS.md` 红线（引入遥测、破坏离线加密或回退分层 Crate 架构与三端平台隔离）且未提出新论据；
- 被拒后未解决核心问题原样重提，或批量自动生成的低质灌水 PR。

### 署名致谢与治理边界
- **直接合入分支**：保留原作者 commit 历史与作者信息，补充加固以独立 commit 叠加。
- **吸收 Issue 补丁/夹具/根因代码**：在 commit body 末尾追加 `Co-authored-by: <login> <id>+<login>@users.noreply.github.com`。
- **高质量缺陷报告与定位线索**：在 commit message/body 注明 `(#N, @login)` 致谢并在 Issue 同步进展。
- **异常贡献者边界**：Agent 仅汇总客观证据向人类 Maintainer 提出建议，严禁擅自拉黑或争辩。
