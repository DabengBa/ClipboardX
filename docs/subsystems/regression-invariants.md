# 历史记录、交互和回归验证契约

## 置顶顺序与写入

活动记录的置顶序号从 1 连续递增。相同输入顺序下，移动只改变源和目标之间的序号，其他记录相对顺序保持。单删和批删复用同一路径。[本地写入](../../crates/cbx-storage/src/history_maintenance.rs) 与 [逐条远端写入](../../crates/cbx-storage/src/history_sync.rs) 在事务中使用 `shift_pin_neighbors`。冲突合并也须释放被替代项的槽位。这个契约没有假设并发多端编辑会收敛。

[迁移](../../crates/cbx-storage/src/migrations.rs) 通过 `compact_pin_orders` 按旧序号和 ID 压实重复、稀疏和极大序号。`idx_items_unpinned_updated` 仅索引活动且未置顶的记录，支持 [record_paste_usage](../../crates/cbx-storage/src/history_repo.rs) 查找最新时间，代价是索引空间和写入维护。

[性质与回归](../../crates/cbx-storage/tests/historical_bug_properties.rs) 使用独立向量核对操作序列、双向移动、旧库和哈希冲突。手工基准用 5 万条记录和 1024 条置顶，分别报告每组 32 次操作的均值。

```powershell
cargo test -p cbx-storage --test historical_bug_properties benchmark_pin_and_paste_moves_in_50k_history -- --ignored --nocapture
```
