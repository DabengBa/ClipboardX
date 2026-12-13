# 历史记录、交互和回归验证契约

## 置顶顺序与写入

活动记录的置顶序号从 1 连续递增。相同输入顺序下，移动只改变源和目标之间的序号，其他记录相对顺序保持。单删和批删复用同一路径。[本地写入](../../crates/cbx-storage/src/history_maintenance.rs) 与 [逐条远端写入](../../crates/cbx-storage/src/history_sync.rs) 在事务中使用 `shift_pin_neighbors`。冲突合并也须释放被替代项的槽位。这个契约没有假设并发多端编辑会收敛。

[迁移](../../crates/cbx-storage/src/migrations.rs) 通过 `compact_pin_orders` 按旧序号和 ID 压实重复、稀疏和极大序号。`idx_items_unpinned_updated` 仅索引活动且未置顶的记录，支持 [record_paste_usage](../../crates/cbx-storage/src/history_repo.rs) 查找最新时间，代价是索引空间和写入维护。

[性质与回归](../../crates/cbx-storage/tests/historical_bug_properties.rs) 使用独立向量核对操作序列、双向移动、旧库和哈希冲突。手工基准用 5 万条记录和 1024 条置顶，分别报告每组 32 次操作的均值。

```powershell
cargo test -p cbx-storage --test historical_bug_properties benchmark_pin_and_paste_moves_in_50k_history -- --ignored --nocapture
```

## 热索引与分页

[HotIndex](../../crates/cbx-engine/src/hot_index.rs) 保持 ID、槽位和排序表一一对应。重复 ID 以后一次输入为准，置顶、收藏、带分组或标签的项受保护。批量装载先选取保留集合，再建立掩码和排序表。受保护项可超过软上限。单项更新用二分定位，交换删除时同步修正槽位。

[引擎](../../crates/cbx-engine/src/engine.rs) 从 SQLite 排序前缀和全部受保护记录构造部分镜像。`cold_ceiling` 保守地限制遗漏记录的最大时间与 ID 排序键。仅空查询、未指定分组且非收藏页可以走部分镜像快速路径，须取满一页且末项置顶或严格新于冷记录上界。无法确认时回到 SQLite。完整镜像无此限制。

[微基准](../../crates/cbx-engine/tests/perf_benchmarks.rs) 分开计量 5000 条中更新和删除各 500 次，以及 25000 条候选装载至 5000 条的耗时。输入构造在计时外，结果取五轮中位数。该基准不包含 SQL 和 UI。

```powershell
cargo test --release -p cbx-engine --test perf_benchmarks perf_hot_mutations -- --ignored --nocapture
```

## 冷搜索候选

[HistoryStore::query_direct_candidates](../../crates/cbx-storage/src/history_queries.rs) 只返回直接候选，避免把最近窗口的模糊命中当成全库结果。[搜索服务](../../crates/cbx-engine/src/service_tags.rs) 保留结构过滤，普通文本没有直接命中且长度不超过 24 个字符时流式扫描所有符合过滤条件的行。该路径最坏需要遍历全库。直接命中和长词不走此回退。

[冷热差分测试](../../crates/cbx-engine/tests/invariants_formal.rs) 比较查询结果，并用 246 条记录验证窗口两端的子序列命中。测试范围不保证任意长词或混合直接与模糊命中时的全局等价。

## 启动与重启

[cli_options](../../crates/cbx-engine/src/paths.rs) 跳过可执行文件名，独立的 `--data-dir`、`--open-settings` 各绑定下一词，即使该词以连字符开头。未绑定的 `--` 结束解析。目录采用最后一个非空覆盖值。[模式识别](../../crates/cbx-app/src/daemon/mod.rs) 与 [重启参数构造](../../crates/cbx-app/src/daemon/launch.rs) 共用该规则，两个可执行入口复用启动流程。

## 顺序粘贴队列

[SequentialPasteQueue](../../crates/cbx-shell-fsm/src/paste_queue.rs) 使用 `peek` 读取待贴项，满载时可以回收已消费前缀。`retain_items` 稳定过滤并修正游标。停止已耗尽的录制后，下次从空队列开始。

[AppRuntime](../../crates/cbx-app/src/runtime/paste_queue_runtime.rs) 是唯一消费方。后台捕获可以追加和回收已消费前缀。加载和剪贴板写入期间释放队列锁，写入成功并复核队首后再推进。`advance_sequential_paste_queue` 用 Result 返回失败，加载或写入失败保留重试位置。成功仅表示剪贴板已接受写入，系统粘贴仍异步执行。

`reconcile_paste_queue` 经 [CoreEngineActor::missing_clip_ids](../../crates/cbx-engine/src/actor.rs) 确认记录缺失才清理。搜索结果不可见、分页截断或引擎不可用均不能作为已删除的依据。无头测试使用临时存储和可控写入结果。

## 显示器与弹窗

[work_span_bounds](../../crates/cbx-model/src/display_space.rs) 在可容纳窗口时优先保持请求边距，空间不足则取剩余空间的一半向下取整。工作区为半开区间，最近像素按右端点和下端点减一计算。跨极端坐标使用无符号距离并扩宽累加。

[停靠](../../crates/cbx-shell-fsm/src/dock_geometry.rs) 和 [弹窗](../../crates/cbx-shell-fsm/src/popup_geometry.rs) 共用边距规则。托盘初始视觉位置和物理位置须一致，插入点屏幕提示失效时使用在线显示器。240 像素工作区容纳 226 像素窗口时，两端各留 7 像素。
