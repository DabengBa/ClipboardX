# ClipboardX 工程代码规范与强验收门禁 (`docs/code-standards.md`)

> 本规范沉淀自架构宪章、历史回归教训与大规模多 Agent 协作实践。所有 PR、提交与代码审查必须逐条满足。
> 涉及子系统职责与边界变动时，须同步遵守 [docs/subsystems/README.md](subsystems/README.md)。

---

## 1. 变更质量原则

| 规则 | 审查要点 |
| :--- | :--- |
| **一提交一目标** | 每个 commit 只解决一个明确问题；顺路发现的无关 Bug 或重构必须另起 commit，保证任意修复可独立 `revert` 且测试归属清晰。 |
| **修复覆盖所有同类分支（Sibling）** | 修复一处问题时必须全局检索同模式代码（其他平台分支、其他视图入口、其他错误提示文案、其他调用方），在同一变更内一并修齐，杜绝“修完主路径漏掉旁路”。 |
| **全链路闭环检查** | 从用户输入/OS 事件一路追到落盘/UI 呈现/副作用释放，单个辅助函数正确不代表端到端正确（例如写入的 key 与读取的 key、缓存的图像与 GPU 纹理释放、按钮触发的实际运行二进制）。 |
| **读取/解析失败语义为「未知」，绝非「空」** | 配置文件、密钥文件、更新状态文件或权限检查发生读取/解析错误时，**严禁当作“不存在/空列表”静默重建或放行**（Fail-Closed）；尤其是密钥与加密库，读取失败绝不得生成新密钥覆写旧库。 |
| **绝不静默覆盖用户显式配置** | 新增默认值、配置迁移或自动策略时，必须显式测试“用户已手动设定不同值”的场景，确保不覆写用户意图。 |
| **高频路径必须按调用频率计费** | 凡落入剪贴板轮询、热键回调、悬停/滚动每帧渲染、列表刷新的逻辑，必须严控分配与 I/O（采样指纹、自适应退避、预计算 `PreparedPreview`、有界 LRU），先做廉价短路检查再做重解析。 |
| **三端差异严守单点隔离** | 平台差异只能落在 `crates/platform/cbx-platform-{win,macos,linux}` 与 `PlatformCapabilities` / `cbx-shell-fsm::policy`；严禁在 `cbx-engine`、`cbx-storage`、`cbx-sync`、`cbx-ocr`、`cbx-updater`、`cbx-ui-primitives`、`cbx-app` 业务层散落 `#[cfg(target_os)]`。 |
| **不盲信抽象层，按目标 OS/应用真实行为验证** | 与外部桌面应用、OS 协议、签名/打包机制交互时，必须查清真实字段值与系统行为（如 `CanIncludeInClipboardHistory == 0`、`NSPasteboard.changeCount`、`App Translocation`、`$APPIMAGE`），绝不靠猜。 |

---

## 2. 测试与「反自欺欺人」验收标准

任何修复或特性在合入前，必须满足以下硬性验收条件，并在 **Commit Body** 中留下可追溯记录（严禁只写在临时聊天里）：

1. **「故意打坏」红绿验证（Break It On Purpose）**
   - 每个 Bug 修复必须附带回归测试，且必须验证：**临时回退修复逻辑后，新测试会跑出真实的行为级 `FAIL`**（编译失败或被跳过不算数）；恢复修复后测试全绿。
   - 在 Commit Body 中明确写出“哪个测试守住了该修复，以及未修复前的失败行为”。
2. **测试沙箱化与零外网依赖**
   - 单元测试与集成测试必须运行在独立临时目录，严禁读写宿主机真实数据库、`config.toml` 或真实系统 Keychain/剪贴板造成污染；禁止依赖实时公网接口。
   - 测试启动的后台线程、临时进程或文件锁必须在测试结束前干净回收，绝不泄漏给下一个测试。
3. **禁止“主干原本就红”与“单跑能过”借口**
   - 遇到任何测试失败不得以“原本就红”或“单独跑能过”绕过；必须定位根因修复（怀疑竞态/偶发时至少多轮重复运行验证）。
   - 严禁通过添加 `#[allow(...)]` 绕过 Clippy 门禁（`architecture_axioms.rs` 已启用严格棘轮监控）。
4. **全仓门禁 + 跨端静态验证**
   - 本地必跑全套门禁：
     ```powershell
     cargo fmt --all -- --check
     cargo check --workspace --all-targets
     cargo clippy --workspace --all-targets -- -D warnings
     cargo test --workspace --all-targets
     ```
   - 改动涉及 `crates/platform/cbx-platform-macos`、`crates/platform/cbx-platform-linux`、`cbx-updater` 或 `cfg(unix)` 分支时，在 Windows 宿主机须使用 `cargo clippy --target {aarch64-apple-darwin,x86_64-apple-darwin,x86_64-unknown-linux-gnu} -- -D warnings` 对平台包与门面包做交叉静态校验。
   - 未能在真机 macOS/Linux 实测的行为，**必须在 Commit Body 与汇报中如实写明“未真机实测”**，严禁夸大验证范围。

---

## 3. 多 Agent 并发协作与 Git 纪律

1. **Worktree 严格会话独占**
   - 并发开发的每个 Agent 必须在独立的 git worktree 工作，严禁共用同一个 checkout 或共享 git index，严禁清理或提交其他会话的文件。
2. **单机全量编译/测试防争抢**
   - 同一台宿主机避免多个会话同时从零冷编译完整 workspace（`gpui-kit` + `sqlite3mc`），防止 CPU/内存过载导致假超时；测试未跑完绝不提前填写通过记录。
3. **提交前“图货核对”**
   - 每次 commit 后、合入/推送前，必须核对 `git show --stat HEAD` 与 `git log -1 --format=%B`：
     - diff 文件清单中若出现非本任务目标文件或误删测试文件，**立即中止并排查旧树覆盖**；
     - Commit Body 不得为空或遗留模板占位符，应写清变更原因、验证命令与结果。
4. **过程文档零入库**
   - 临时思考、草稿计划不得写入仓库目录（特别是严禁创建 `docs/superpowers/`，已被 `.gitignore` 与 `architecture_axioms.rs` 双重拦截）。

---

## 4. 代码评审与发版门禁

### 评审准则
- **必须真跑，只看 diff 不算 Review**：拉取变更合到最新 `main` 上执行全量门禁，并尝试从边界条件故意破坏核心不变量以检验测试是否真的能拦住。
- **锁定审查 SHA**：合并社区 PR 前确认审查后的 HEAD 未被悄悄追加未测提交（推荐使用 `gh pr merge --match-head-commit <sha>`）。

### 发版准则（Tag ≠ Release）
- 严禁未经用户明确指令擅自 `git push` 或打 Tag。
- 正式发版只有在同时满足以下条件后才算完成：
  1. 目标提交对应的 GitHub Actions CI 完整通过（`cancelled` 不算通过）；
  2. 打 Tag 前先 `git fetch --tags` 确认版本号唯一无冲突；
  3. GitHub Releases 页面确认 Windows / macOS (`aarch64` & `x86_64`) / Linux 全部构建产物、`SHA256SUMS.txt` 与签名清单 `clipboardx-manifest.json` 均已上传且标记为 `Latest`。
