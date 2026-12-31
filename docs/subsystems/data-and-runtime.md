# 存储、同步、运行时与自更新契约 (`docs/subsystems/data-and-runtime.md`)

> 适用范围：`cbx-storage`、`cbx-engine`、`cbx-sync`、`cbx-ipc`、`cbx-host`、`cbx-updater`、`cbx-ocr`。
> 修改任一外部落盘格式、线协议或并发边界时，须同步更新对应 `compat_*` 金样夹具与本文档。

---

## 1. 置顶顺序、热索引与冷搜索

- **置顶顺序与迁移**：活动记录置顶序号从 `1` 连续递增；空位移直接返回不写盘也不记 `sync_oplog`。单删与批删复用同一路径；[本地写入](../../crates/cbx-storage/src/history_maintenance.rs) 与 [远端写入](../../crates/cbx-storage/src/history_sync.rs) 在事务内用 `shift_pin_neighbors`；[migrations.rs](../../crates/cbx-storage/src/migrations.rs) 负责压实异常置顶序、维护部分覆盖索引，并在修改表结构前对未来/损坏 `schema_meta.version` 执行 Fail-Closed（历史库上限 `v4`，保险箱上限 `v2`）。
- **热索引与部分镜像**：[HotIndex](../../crates/cbx-engine/src/hot_index.rs) 维持 ID、槽位与排序表一一对应，置顶/收藏/带分组或标签项受保护且可超软上限；`upsert_batch` 批量变更仅重排一次。[引擎](../../crates/cbx-engine/src/engine/mod.rs) 以 `cold_ceiling` 约束遗漏记录上界，执行 `clear_unpinned` 时同步清空 `cold_ceiling`；仅空查询、未指定分组且非收藏页可走部分镜像快速路径，无法确认时回退 SQLite。
- **冷搜索回退**：[ClipRepo::query_direct_candidates](../../crates/cbx-storage/src/history_queries.rs) 仅返回直接候选。[cold_query.rs](../../crates/cbx-engine/src/cold_query.rs) 对涉及 Unicode 大小写折叠的直接文本候选按至多 256 条、估算 4 MiB 分批排名，保留同一 SQLite 读快照中的全局时间基准和同分排序。单条超出批次资源预算的记录独立计算。正则查询在 SQLite 的当前语句中检查五个文本字段，只为匹配后进入当前页的候选装载摘要。普通文本无直接命中且长度 ≤ 24 字符时流式扫描过滤后的行，长词不进入模糊回退。

---

## 2. 存储并发安全、保险箱与 WebDAV 同步

- **写入准入与关闭**：所有引擎句柄共用一个可撤销的发送端。关闭时停止新准入，已取得发送端的请求完成非阻塞入队或回滚预留。单写者等待最后一个发送端释放，执行已接受的交互写入并取消待执行的查询和后台任务，随后完成检查点并退出。控制通道的 WAL 截断请求从发送到等待回执共用 1.5 秒预算，超时不表示截断成功。

- **CAS Blob 并发删除安全**：[history_maintenance.rs](../../crates/cbx-storage/src/history_maintenance.rs) 的 GC 与孤立清理在连接锁内执行，并通过 [BlobStore::lock_blob_lifecycle](../../crates/cbx-storage/src/crypto.rs) 获取 `<blob_root>/.gc.lock` 跨进程独占锁（同线程嵌套可重入，外层有界等待默认 `10s`，超时返回 `StorageError::BlobIo`）。[BlobStore::put_bytes](../../crates/cbx-storage/src/crypto.rs) 先写 `.pending/<hash>.pending` 标记（600s 宽限）再原子落盘，入库提交后调用 `mark_blobs_committed` 清除标记再触发 GC，避免并发窗口误删。
- **分段审计计时**：[切片指标](../../crates/cbx-storage/src/cas_audit_metrics.rs) 分开记录锁获取耗时和实际持锁耗时。锁文件准备、失败尝试计入获取耗时，成功后从取得守卫计至释放完成。重叠的数据库锁和分片锁取最长单次持有时间。切片仍按完整墙钟计时，原有取消、重试和删除前复验预算不扣除等待。引用扫描覆盖两张表的完整有符号主键范围，从最小整数开始，按最后已接收主键的后继值续读，最大整数后直接结束该表。引用扫描只在首片短暂取得写连接的实际路径，随即释放连接锁。按任务打开一条只读连接，页缓存目标为 128 KiB，每批最多 16 行，关闭本批游标后再更新布隆过滤器。跨片不保留读事务，收集结束、失败或取消时关闭只读连接。只读打开或查询失败时停止回收。只读查询耗时计入完整切片并单列，前台连接锁与分片锁仍独立计时。孤儿回收在分片独占期间先检查暂存路径，再持写连接锁复核最新引用直到原子改名完成。记录复核查询、改名及其后的分片解锁时长，实际删除暂存文件仍在锁外执行。超出剩余字节预算的行留到下一片，单行无法容纳时停止回收。每片最多处理一个孤儿候选，以持锁上限与整片时长中较短者为窗口，复验可用时间不得超过该窗口和切片剩余时间中较小的一项。为删除与解锁保留至少三分之二窗口，避免短切片因持锁上限较长而永远无法开始复验。余量不足时不申请分片锁。取得分片锁后，在目录、文件、待写标记和数据库操作之间分别检查剩余时间。文件系统单次阻塞和调度延迟仍计入实际持锁耗时。重试必须重新取得租约并完成全部复验。
- **保险箱免密策略**：[授权宿主](../../crates/cbx-host/src/runtime/vault_auth.rs) 在单写者校验显式授权票据、核对可信凭据后保存策略。配置写入或授权检查失败时尝试恢复此前的系统凭据，恢复失败时报告需要核对。配置与系统凭据分开保存，异常重启后缺少有效可信凭据时维持锁定，需通过口令或可用的显式授权恢复。
- **OTP 与远端同步事务**：`purge_expired_otp` 在同一 `IMMEDIATE` 事务内完成查询、保护列复验与 tombstone；`apply_remote_sync_event` 仅在 LWW 守卫通过后物化远端 inline 图像 CAS；组名统一经 `validate_group_name` 校验。
- **保险箱会话与界面撤销**：存储独占 DEK。显式读取和写入可续期，列表、状态、TOTP 倒计时和维护检查仅读取到期状态。锁定、到期和会话切换使原 `VaultEpoch` 失效，查询、预览、凭据复制与自动填充都要核对接受动作时的代次。历史界面按代次清除保险箱搜索、编辑、选择及 TOTP 缓存，外壳关闭并清除保险箱辅助弹窗。桌面贴纸只读取普通历史项。
- **机密剪贴板与诊断**：用户名、密码与 TOTP 通过宿主的静默机密通道复制。清理必须核对平台写入凭据，归属不明时保留现有内容并报告。入站隐私过滤先于指纹计算、合并与历史写入。诊断只保留近期日志的 `WARN`、`ERROR`、`CRASH` 类型及热键注册异常是否存在。
- **密码保险箱与主密钥**：[VaultStore::init_with_passphrase](../../crates/cbx-storage/src/vault.rs) 初始化或信封写失败时清理新建 `vault.db`/WAL/SHM；[aead_envelope.rs](../../crates/cbx-storage/src/aead_envelope.rs) 口令下限 8 字节；[fs_atomic.rs](../../crates/cbx-config/src/fs_atomic.rs) 在 Unix 用 `0o600`、Windows 用 owner-only ACL。[FileMasterKeyMigration::resolve](../../crates/cbx-storage/src/keyring.rs) 以 create-if-absent 发布 `.master.key`，并发失败方重读获胜密钥而不覆盖；凭据清除失败必须向上报错（`NotFound` 视为已清除）。
- **图像解码与查询上限**：图像解码统一走 `image::Limits`（最大边 `16384`、最大分配 `256 MiB`）；[history_queries.rs](../../crates/cbx-storage/src/history_queries.rs) 在 SQLite 里完成 Unicode 文本、应用和标签过滤，再应用结果上限。视图换代时可中止当前搜索 SQL，查询退出即移除 SQLite 进度回调；[history_sync_export.rs](../../crates/cbx-storage/src/history_sync_export.rs) 批量预加载避免 N+1 查询。
- **WebDAV 同步与凭据保存**：
  - [WebDavTransport::list_dir_entries](../../crates/cbx-sync/src/webdav.rs) 仅在外层 `404`/`405`/`501` 或完整空目录时由上层核对根清单。`207` 按完整目录身份校验资源和属性状态，允许有成功属性的可选属性缺失，遇到失败资源、必需属性失败、无效或截断 XML 时拒绝整份结果。诊断记录响应序号与状态类别，隐藏远端地址、认证和原始报文。鉴权拒绝优先于同一响应的可重试状态；不缓存进程期 `ensured_dirs` 跳过 `MKCOL`；`test_connection` 执行真实写探测并清理；
  - [同步节点登记](../../crates/cbx-sync/src/engine_registry.rs) 在新节点发布前以 `If-None-Match: *` 或强 ETag 的 `If-Match` 更新加密根清单。冲突或回执未知时有界读取并合并。 同目录一次性条件探针只包含随机字节。清理无法确认时不使用根条件写，记录脱敏失败并允许完整目录路径继续。旧根清单只有在目录响应明确确认集合自身、且列出的节点覆盖旧清单时才能用于降级，登记尚未发布、验证器不足或能力不明时不报告完整拉取。只拉取不更新根清单。
  - 服务无法保证根清单条件更新时，发布未登记节点前确认独立完整目录并写入加密的目录依赖标志。标志只禁用同一集合的根清单回退，正常目录发现仍可使用。不能自动撤销标志，因为其他客户端可能已写入标志但仍在发布节点。要恢复安全回退，须使用完成全量迁移的新集合。 旧客户端可读取原有节点列表和加密对象，但它们的写入不遵守登记约束。同一集合启用根清单回退前，所有写入端必须升级或被限制为只读，并以完整目录核对已有节点。旧写入端仍在使用时须依赖完整目录发现，不能把新根清单的验证标志当作旧写入的完整性证明。
  - 写请求结果不明时，使用有界读取核对同一路径的密封字节。首次核对不能确认时保留待上传水位，下一轮先验证已发布的节点清单，再决定是否重传。HTTP 退避支持秒数和 HTTP 日期。
  - [verify_existing_repository_meta](../../crates/cbx-sync/src/engine.rs) 在 `repo_meta.json` 存在而 `key_check.cxs` 缺失时，先认证已有加密对象证明口令，再以 `put_bytes_if_absent` 补写；`compact_local_batches_if_needed` 错误严禁吞掉；
  - [同步提交](../../crates/cbx-sync/src/engine_commit.rs) 分别维护正常拉取水位与分组时钟回放水位。只有所有回放批次都已确认才在同一事务内清除待办和回放水位；仓库换代与旧水位清理同事务。预算截断保留已确认前缀。[同步状态](../../crates/cbx-sync/src/status.rs) 仅在全部完成时刷新成功时间，旧状态文件缺少终态字段时仍可读取。
  - [引擎队列](../../crates/cbx-engine/src/actor_queue.rs) 在工作执行期间保留字节预算。直接写入的正文、别名、OCR、派生文本、凭据草稿以及筛选条件按持有的缓冲区容量计费。采集事件还计入来源信息、原生格式名与数据、文件路径及容器分配。队列预算限制已接纳的请求，不含上游构造请求的临时分配、执行过程的工作内存和返回结果。有回执的工作先消费请求载荷并释放该请求的预留，再发送结果。调用方收到结果后可立即再次使用已释放的预算。
  - [响应读取](../../crates/cbx-sync/src/webdav_body.rs) 在读取前检查已知报头长度，并持续约束无长度和分块响应。[批次解码](../../crates/cbx-sync/src/batch_decode.rs) 按事件准入，提交后将候选指纹转移到确认缓存，省去同时驻留的指纹副本。
  - [同步调度](../../crates/cbx-host/src/runtime/sync_worker.rs) 将写入提醒、周期、唤出和桌面恢复交给同一引擎同步协调器，手动与命令行使用同一数据集租约。调度信号只负责唤醒，待上传由本地 oplog 序号与当前远端连续确认水位比较得出。按需模式不安排周期任务，凭据缺失、不可读或鉴权拒绝时暂停无效自动重试。服务端退避限制可提前唤醒的最早执行时间。
  - [同步批次](../../crates/cbx-sync/src/engine.rs) 按数据集及 WebDAV 端点、账号、集合隔离水位和缓存，每轮冻结 oplog 上界。远端 manifest 确认序号和本地已核对的连续序号分别保存，避免将有意过滤的序号当成上传回执。已验证 manifest 超前时先提交确认，再按新水位重新导出。旧版未绑定远端的确认水位不直接复用，历史分组回放请求由每个远端独立完成。
  - [同步凭据](../../crates/cbx-ui-settings/src/sync_card.rs) 仅由显式保存绑定到当前端点、账号与集合。测试连接和手动同步可用临时输入，成功时提示后台仍使用已保存的设置。仅使用已保存凭据且起止时目标均匹配的手动同步可以更新持久化状态。空表单仅解析匹配远端的已保存凭据。旧凭据无远端归属记录时提示重新保存。凭据不可读时保持原文件，清除后同步清空表单与宿主缓存。

---

## 3. 声明式 CLI、单进程宿主与配置落盘

- **声明式 CLI 与薄入口**：[paths.rs](../../crates/cbx-config/src/paths.rs) 由 [ALL_CLI_OPTION_SPECS](../../crates/cbx-config/src/cli_spec.rs) 唯一驱动；数据目录取最后一个非空覆盖值，CLI 解析与启动辅助位于 [daemon/mod.rs](../../crates/cbx-host/src/cli.rs) 与 [launch.rs](../../crates/cbx-host/src/launch.rs)，GPUI 启动位于 [startup.rs](../../crates/cbx-ui-shell/src/startup.rs)；三端只构建一个 `clipboardx` 二进制，`cbx-app/src` 仅保留 `main.rs`，无头一次性任务位于 [cli_ops.rs](../../crates/cbx-host/src/cli_ops.rs)，原生冒烟流程位于 [smoke.rs](../../crates/cbx-ui-shell/src/smoke.rs)。
- **历史条目激活**：列表、双栏粘贴与仅复制快捷键绑定已显示的条目及查询代际。视图校验选中行版本，宿主在同一个 SQLite 读事务中核对条目身份、类型、原始内容哈希与编辑正文并取出格式。使用记录导致的排序时间变化不改变载荷，未移顶的正文编辑也会使旧载荷失效。写入失败或取消时不触发粘贴后关闭。
- **单进程宿主**：三端都只运行一个进程，没有守护进程、UI 子进程或管道协议；[cbx-ipc](../../crates/cbx-ipc/src/host/mod.rs) 只定义进程内端口 trait，剪贴板写入、自动粘贴与保险箱代填统一经 [clipboard_dispatch.rs](../../crates/cbx-host/src/runtime/clipboard_dispatch.rs) 在串行粘贴执行器上完成，保险箱 DEK 不离开宿主。
- **局域网分享与退出**：[宿主管理会话](../../crates/cbx-host/src/runtime/lan_drop.rs)只在用户打开分享时创建一个活动会话。同一会话的取消、超时和应用退出关闭监听器与所有已接连接，关闭界面不等待已接收的存储回调。应用正常退出时先停止接收，并在引擎仍可处理已接受请求时等待回调结束。关闭期间拒绝新会话。WebDAV 自动同步仅在启用并设置端点时启动，退出时阻止新的同步和网络请求，已发出的同步请求按其超时预算结束。
- **更新与存储迁移**：第二实例仍优先转发命令。首实例在迁移写入前核验更新交接并持有现有数据目录与迁移端点的更新会话锁，随后将有效数据目录的锁交给启动守卫。更新交接启动暂缓待处理的数据目录迁移。迁移不会复制或删除仍可能被其他进程使用的锁文件。迁移计划必须指向当前数据源。启动及 CLI 在会话锁创建目录前检查待迁移源，锁定两端后再次检查。源不可用时保留原指针和计划，恢复后重试。接入已有数据集时禁止将消失的目标重建为空库。
- **受管线程、自愈与配置一致性**：
  - [worker_supervisor.rs](../../crates/cbx-host/src/runtime/worker_supervisor.rs) 提供 `spawn_named_worker`、`spawn_tracked_task` 与 `SelfHealingActor`，生产代码禁止丢弃线程创建错误；
  - 单进程周期更新检查并入 [maintenance_worker.rs](../../crates/cbx-host/src/runtime/maintenance_worker.rs) 统一调度器，经外壳心跳静置自愈；机密剪贴板写入前须过 `ensure_running()` 门禁（Fail-Closed）；
  - 热键重注册失败时回退到原注册，WebDAV 同步以租约串行执行。
  - [ConfigPersister](../../crates/cbx-host/src/runtime/config_persister.rs) 仅在配置落盘与自启同步均成功后清除待办；配置变更由 [config_methods.rs](../../crates/cbx-host/src/runtime/config_methods.rs) 排程落盘并通知维护 worker；启用开机自启时，每次启动都会把自启项改写为当前可执行文件。
  - [config.rs](../../crates/cbx-config/src/config.rs) 的 `load_existing_readonly_for_os` 缺失返回 `Ok(None)`、损坏返回 `ErrorCode::Config` 且不改写文件（Fail-Closed）；`load_or_default` 损坏先备份 `.bak` 再重置；`window-state.toml` 与 `config.toml` 独立隔离。

---

## 4. 自更新原子替换与 OCR 归档安全闸门

- **自更新与 Clean-Room 重启**：
  - [verifier.rs](../../crates/cbx-updater/src/verifier.rs) 独立验证清单、更新通道和平台包，拒绝缺少顶层 `manifest_signature_hex` 的清单。[github.rs](../../crates/cbx-updater/src/github.rs) 只负责联网发现和下载。API 与网页回退均核对所选版本和发现标签，验签失败时不切换来源。关闭网络功能仍须运行签名和归档兼容测试；
  - [tarball.rs](../../crates/cbx-updater/src/tarball.rs) 从 Linux `.tar.gz` 只提取唯一的 `clipboardx`，Windows 便携 ZIP 只提取唯一的 `ClipboardX.exe`（忽略大小写）。本地改名只影响替换和重启路径，不参与包内程序选择。Linux 归档继续执行安全检查（校验和、路径穿越、链接与解压炸弹防护，其余普通文件跳过）。独占创建暂存目录及文件，验证可执行文件填充、至少两个零块且最多 1 MiB 的对齐结束区、单一 gzip 数据流的校验值和实际文件结尾。失败清理本次暂存，全部通过后再经原子替换与 `.old` 备份更新；
  - Windows 与 Linux 的应用内二进制替换遇到未确认的 `.old` 时停止。启动确认仅清理本次启动时已发现的备份，主程序缺失或为空时保留恢复副本。旧 Linux 守护程序的备份以现有主程序为确认依据；
  - [Windows 安装交接](../../crates/cbx-updater/src/windows_msi.rs) 由复制到更新暂存区的 helper 接管更新会话和移交锁。原进程交出会话后才开始安装。失败或取消删除可回收的阶段文件，仍被占用的 helper 在安全时机清理。正常退出关闭检查、下载和应用操作的准入，发送取消并等待已启动的任务清理阶段文件。
  - [installer.rs](../../crates/cbx-updater/src/installer.rs) 快照优先 `hard_link`、回退复制时 `remove_source = false` 绝不删活二进制；原地替换统一返回 `UpdateApplyOutcome::SwappedPendingExitRelaunch`，依次释放 `startup_guard`、`log_guard`、`instance_guard` 后经 [launch.rs](../../crates/cbx-host/src/launch.rs) 剥离 `.cbx-prev` 并 Clean-Room 重启。
- **OCR 插件与归档闸门**：
  - [validate_plugin_id](../../crates/cbx-ocr/src/catalog.rs) 仅允许单个 `Component::Normal` 且不含路径分隔符或保留设备名；
  - [normalized_archive_relative_components](../../crates/cbx-ocr/src/archive_gate.rs) 是 ZIP/7z 唯一路径入口，拒绝绝对路径、`..`、控制字符、保留名及大小写归一化重复条目。内置 sevenz-rust2 解码 7z，限制解码内存和每块字典总量（32 MiB）。ZIP 和 7z 写入前审计清单，逐项流式核对实际字节，拒绝链接和设备，仅在独占暂存目录创建新文件，校验完成再替换。OCR 外部进程使用[受管运行器](../../crates/cbx-ocr/src/process.rs)。Unix 使用独立进程组。Windows 子进程在恢复运行前须加入独立 Job Object，纳管失败时放弃启动。取消或超时终止该 Job，有限等待其中所有进程退出。若终止或等待失败，关闭 Job 时由系统继续清理。自动识别在接收和执行时检查配置，退出时关闭队列、取消外部请求并忽略迟到结果。

## 单实例唤醒与宿主生命周期

主实例在原生监听不可用时持有文件收件箱的独占锁。锁就绪后才公布本次会话前缀。维护线程仅以弱引用读取本会话命令，重启不清队列。旧会话的粘贴请求与无代次的旧文件不再执行，数据迁移排除整个 `wakeup_queue`。原生监听可用时不启动文件轮询。

再次启动时优先走原生通道。普通唤醒和切换在接收端未就绪时最多等待两秒，已交付的请求不重发。指定槽位的粘贴不等待接收端启动，避免延迟后改变目标窗口。无接收方时返回失败。成功仅表示本次会话接收了命令或命令已入队，不能用作粘贴完成回执。
