# Rspack Make 阶段并发架构设计

> 本文档是 Rspack 扁平化与全阶段并发改造系列架构文档之一，聚焦 **Make 阶段（`BuildModuleGraphPhasePass`）如何基于 `ModuleGraph { inner: Arc<ModuleGraphData> }` + 持 `Weak<ModuleGraphData>` 的统一多域 `TlsCursor` + 全域 `ConcurrentArena<I, T, const SEG_LEN: usize>`，彻底移除旧 `TaskLoop` 单写者调度器，升级为无装箱、零收尾搬运的直线并发流水线**。
>
> 配套文档：
> - 终态核心数据结构（全图 `ConcurrentArena` 重塑 `ModuleGraphData`）：[module-static-enum-build-result-table-plan.md](./module-static-enum-build-result-table-plan.md)
> - 大重构三阶段 PoC 执行与评测方案：[module-static-enum-poc-plan.md](./module-static-enum-poc-plan.md)
> - Seal 阶段并发架构：[seal-parallel-architecture.md](./seal-parallel-architecture.md)
> - 去 Webpack 硬隔离的流式流水线架构：[streaming-pipeline-architecture.md](./streaming-pipeline-architecture.md)
> - 公开 API 裁撤清单与流式替代模型：[streaming-pipeline-api-removals.md](./streaming-pipeline-api-removals.md)
> - 旧过渡方案对照（无 `enum` 三表保留存档）：[module-graph-data-structures.md](./module-graph-data-structures.md)

---

## 一、现状瓶颈：为什么 `TaskLoop` 调度器已失去存在意义

当前 Make 阶段的 `repair` 驱动依赖 `crates/rspack_core/src/utils/task_loop.rs`（`TaskType::Main` / `TaskType::Background` + `mpsc::unbounded_channel<WorkerMessage>` + `Box<dyn Task<Ctx>>`），其本质是为了规避**单写者 `ModuleGraph`（`&mut TaskContext`）**而引入的折中：
1. **单写者串行瓶颈**：每个模块被硬拆成 `FactorizeTask(Bg) → FactorizeResultTask(Main) → BuildTask(Bg) → BuildResultTask(Main) → ProcessDependenciesTask(Main)`，每次写图都必须跨 `unbounded_channel` 回到单一 `Main` 协程排队；
2. **异步钩子阻塞写者**：`succeed_module`、`still_valid_module` 等异步钩子同样串行卡在唯一 `Main` 协程上，执行 JS 回调期间阻塞其他已完成 `Build` 的模块入图与派发子依赖；
3. **堆分配与虚派发开销**：每个阶段步骤都要装箱成 `Box<dyn Task<Ctx>>` 经由 channel 接力，每次 `finish()` 还要执行 `Arc::from(Box<dyn Module>)` 二次堆分配与拷贝，且为了并行 `Factorize` 去重额外维护了一张全量并发哈希表 `ModuleBuildRegistry::claimed_modules`（`factorize.rs:106`）；
4. **N-API 构建期依赖散落裸指针**：`Box<NormalModule>` 在任务间反复 move，构建期 JS 回调依赖 10 处散落 `NonNull<dyn Module>` 裸指针桥接。

当 [module-static-enum-build-result-table-plan.md](./module-static-enum-build-result-table-plan.md) 中的 **`ModuleGraph { inner: Arc<ModuleGraphData> }` + 持 `Weak<ModuleGraphData>` 的多域 `TlsCursor` + 全图 8 张 `ConcurrentArena` + `papaya::HashMap` 并发 `id_to_idx` + `make` 末单次 `Arc::get_mut(&mut mg.inner)` 零锁批量冻结** 就位后，不再存在单写者 `Main` 协程与 `Background` 的割裂——**现有 `TaskLoop` 调度器可直接整文件删除**。

---

## 二、改造后的直线并发 `async` 流水线（全域 `ConcurrentArena` 原地对位直写）

每个模块的构建从多段跨 channel 接力，收敛为**一条无装箱、零 channel 往返、构建完成当场落盘各表的直线 `async` 流水线**：

```text
MakeJob（持有 Arc<ModuleGraphData>，处理 Entry / DependencyGroup）
  │
  ├─ 1. factorize()（resolve + create_module_class / factory.create）
  │     ├─ 前置去重（95%+ NormalModule 热路径）：
  │     │  先用 NormalModule::create_identifier(&data, modifiers) 查 papaya::HashMap `id_to_idx`：
  │     │    ├─ 80–90% 重复依赖边当场拿到目标 `target_idx: ModuleIdx`（连 Module 构造都省掉！）
  │     │    └─ 胜出者在当前 Tokio OS 线程访问统一 `TlsCursor`（`sessions` 命中 `active_session_id`，~1–2 ns）：
  │     │       推进 `module` 域游标领走唯一 `idx: ModuleIdx`，直接写入 `graph.module_data.init_active_slot(idx, module)`
  │     │       产出 `OwnedArenaSlot`（0 Box、0 Arc、0 ModuleBuildResult 预分配；
  │     │       若后续被 Delegated/LazyCompilation 替换或判定 Deferred，Drop 清槽并做同线程 LIFO 尾槽回退）
  │     │
  │     └─ 连接原地落槽（所有指向 target_idx 的模块/上下文依赖边）：
  │        同一线程推进 `TlsCursor.connection` 域游标领走 `conn_id: ConnectionIdx`，
  │        直接向 `graph.connections` 原地写入 `32 B` `ModuleGraphConnection`，
  │        并当场对位写 `graph.dep_to_conn.put_active(dep_id, conn_id)`（若有条件则写 `dep_conditions`）！
  │        （注：彻底消灭 `staged_edges` 完整结构体缓冲与收尾搬运！）
  │
  ├─ 2. build() / ModuleBuildCache::restore()（仅首次认领该 ModuleIdx 的胜出者执行）
  │     ├─ 持久化/内存缓存命中：`restore()` 直接拿到 `Arc<ModuleBuildResult>`（0 空结果废分配！）
  │     └─ 缓存未命中：
  │        ├─ 在任务栈分配独占 `UniqueArc<ModuleBuildResult>`，传入 `module.build(&build_ctx, &mut result)`
  │        ├─ 纯 Rust 路径（SWC parse/transform）：零锁零原子；CPU 重算受 `Semaphore(num_cpus)` 保护
  │        └─ JS 回调窗口（buildModule / JS Loader / Parallel Worker）：释放 CPU 许可后异步回调 JS，
  │           定址在 `ConcurrentArena` `RawSegment` 内的 `Module` 永不搬迁
  │
  ├─ 3. succeed_module / still_valid_module → 趁 L1 Cache 最热当场对位直写全图各 Arena！
  │     ├─ 无论 `.await` 后被 work-steal 到哪条 Tokio OS 线程，当前任务在全进程内唯一独占该 `idx: ModuleIdx`
  │     └─ 完成 `into_arc()` 与 errored `build_meta` 回填后，**当场无锁对位直写**：
  │        ├─ `slot.commit()` 就地确认 `graph.module_data[idx]`
  │        ├─ `graph.build_results.put_active(idx, Arc::clone(&result))`（8 B/槽）
  │        ├─ `graph.module_metas.put_active(idx, ModuleMeta::project(&module, &result))`（16 B/槽，免收尾扫描投影！）
  │        ├─ 遍历模块全部依赖直接写 `graph.dep_nodes.put_active(dep_id, ...)`（24 B/槽）
  │        │  （异步块直插 `graph.blocks`，延迟桶边原子置位 `graph.lazy_dependencies`）
  │        └─ `graph.module_nodes.put_active(idx, ModuleGraphNode { issuer, all_dependencies, ... })`
  │
  └─ 4. 将每个非延迟子依赖组通过 `tokio::spawn` 推入 Tokio 任务队列（绝不在父任务内联调用 `module_factory`）
        └─ 空闲 Tokio OS 工作线程通过 work-stealing 窃取任务，在目标线程本地完成 resolve + TlsCursor 占槽 + build
```

---

## 三、统一多域 `TlsCursor`（`Weak<ModuleGraphData>`）+ 单外层 `Arc<ModuleGraphData>` + 双层限流

### 3.1 为什么 `TlsCursor` 直接持有 `Weak<ModuleGraphData>`（配合双会话槽 `[SessionCursor; 2]`）

1. **单线程一次绑定，同时服务该阶段写入的全部 Arena**：
   - 每个阶段并非只写一张表——Make 期同一线程既要给新建模块分配 `ModuleIdx`（供 `module_data` / `build_results` / `module_metas` / `module_nodes` 四表共享坐标），又要给每条解析边分配 `ConnectionIdx`（写 `connections`，规模是模块数的 5~10 倍）；Seal 期并行 Scope Hoisting 的 Rayon 线程同样同时分配合成 `ModuleIdx` 与克隆 `ConnectionIdx`；
   - `TlsCursor` 直接持有 **`Weak<ModuleGraphData>` + `session_id: u64` + `{ module: DomainCursor, connection: DomainCursor }`**，一套游标统管全图所有需要并发发号的域。
2. **全图共享唯一外层 `Arc<ModuleGraphData>`，表内 0 `Arc`、0 `StealCell`**：
   - 所有 8 张 `ConcurrentArena` 内部的活跃目录 `active` 只是普通的 `Option<Box<[OnceBox<RawSegment<T, SEG_LEN>>; ARENA_MAX_SEGS]>>`，无需每张表各自包一层 `Arc<ActiveSegments>`；
   - 常驻 Tokio / Rayon 工作线程的 `TlsCursor` 只持 `Weak<ModuleGraphData>`：既不会在编译结束后钉死旧图内存，也不会增加强引用计数阻碍阶段末主线程执行 `Arc::get_mut(&mut mg.inner)`；
   - 在未显式透传 `&Arc<ModuleGraphData>` 的插件钩子（如 5 个内置模块插件的 `create_module_class`）内部，也可直接通过 `tls.graph.upgrade()`（或 `task_local!`）拿到当前图句柄。
3. **`active_session_id: u64` + 双槽 `[SessionCursor; 2]` 的两个精妙作用**：
   - **防跨轮误写已冻结尾段**：跨 Watch rebuild 或从 `Make` 切到 `Seal` 时，同一个 `Arc<ModuleGraphData>` 依然存活（`Weak` 仍有效），但上一阶段未写满的尾段已被冻结进 `frozen` 只读；每次 `begin_active_session` 递增全局 `active_session_id: u64`（冻结时归 `0`），`TlsCursor` 只需 1 次 `u64` 判等即可识别新会话并自动领新段；
   - **兼容 Loader `importModule` 同线程嵌套零驱逐**：Loader 调用 `importModule` 时，主 `Compilation` 与子图 `ModuleExecutor` 会在**同一条 Tokio OS 线程**上交错运行；`TlsCursor` 保留 `sessions: [SessionCursor; 2]`（仅 ~80 B），主图与子图游标并存不互踢、零段空洞。

```rust
#[derive(Clone, Copy, Default)]
struct DomainCursor {
  seg_id: u32,
  next_off: u16, // 0 或 == SEG_LEN 时向对应 IdxAllocator (module_alloc / conn_alloc) 领新段
}

struct SessionCursor {
  session_id: u64,
  graph: Weak<ModuleGraphData>,
  module: DomainCursor,     // MODULE_SEG_LEN = 256
  connection: DomainCursor, // CONNECTION_SEG_LEN = 1024
}

struct TlsCursor {
  thread_slot: usize, // 进程内一次性静态线程槽号，用于冷启动零原子认领 reserved_seg_ids[thread_slot]
  sessions: [SessionCursor; 2],
}
```

### 3.2 并发控制与双层限流
1. **终止与错误早停**：由 `active_jobs: AtomicUsize` 归零触发收尾，由 `first_error: OnceLock<Error>` 实现无锁早停（已占槽未 `commit()` 的 `OwnedArenaSlot` 在 `Drop` 时自动清空 `module_data` 槽位，其余 `build_results` / `module_metas` 尚未写入天然保持 `None`）。
2. **双层并发限流**：
   - **CPU 重算层（`tokio::sync::Semaphore(num_cpus)`）**：仅包裹 SWC parse / transform 等纯 CPU 密集段，进入 JS TSFN `.await` 前立即释放许可，让 JS 单线程 Loader 与 Rust 多核解析充分重叠；
   - **TSFN 背压层（可选 `Semaphore`）**：在重 JS Loader 场景下限制在途 JS 回调总数，防止未决源码字符串堆积抬高峰值 RSS。

---

## 四、启动逻辑预留、跨 `.await` 对位直写与 `make` 末单次 `Arc::get_mut` 冻结

### 4.1 逻辑槽位预留（0 内存预分配）与 `mimalloc` 按需对位建段
- **启动逻辑预留**：进入 `make` 前，`module_alloc` 与 `conn_alloc` 单线程为前 `W`（Tokio `num_workers`）个 OS 线程逻辑预留首段 `reserved_seg_ids`（0 字节物理预分配）；并发启动瞬间各线程凭 `tls.thread_slot` **零原子、零锁**拿走专属首段号；
- **按 `seg_id` 对位 `OnceBox` 懒建段**：各 `ConcurrentArena` 的 `active` 目录直接按 `seg_id (0..ARENA_MAX_SEGS)` 索引 `OnceBox<RawSegment<T, SEG_LEN>>`；首次写入某 `seg_id` 时由 `mimalloc` v3 线程本地分配整页 `RawSegment`（若两个跨 `.await` 唤醒线程首次同时触碰 `build_results` 的同一 `seg_id`，CAS 败者仅立即释放自己刚建的全 `None` 空段，已落槽数据零丢失）；
- **并发 `make` 期 `frozen` 全程只读**：活跃新段只在 `active[new_seg_id]` 中，绝不提前挂入 `frozen`；Watch 增量 `make` 读取未变更旧父模块时全程无锁直读 `frozen[old_seg_id]`，物理隔离零 Data Race。

### 4.2 极简 Staging（仅保留轻量统计与 CSR 边索引）
由于 `module_data`、`build_results`、`module_metas`、`module_nodes`、`connections`、`dep_nodes`、`dep_to_conn`、`dep_conditions`、`blocks`、`lazy_dependencies` **全部已在任务完成当下直接无锁落入各自容器**，分片 Staging 不再搬运任何重结构体，仅保留极轻量的：
- 边拓扑三元组 `(orig_idx: Option<ModuleIdx>, conn_id: ConnectionIdx, target_idx: ModuleIdx)`（用于收尾构建 CSR 与回填 `CompactConnectionSet`）
- `factorize_infos`、`built_module_ids` 与 `file_counter_delta`（文件 / 目录 / 缺失依赖增量）

### 4.3 并发去重与 `id_to_idx`（`papaya` + `FxBuildHasher`）
- `ModuleGraphData::id_to_idx` 采用 **`papaya::HashMap<ModuleIdentifier, ModuleIdx, FxBuildHasher>`**（无锁并发读写与扩容，消除 `DashMap` 分片锁竞争）；
- 在 `create_module_class`（PR #18255）构造 `Module` 前先计算 `NormalModule::create_identifier(&data, modifiers)` 查 `id_to_idx` 原子认领——80–90% 重复依赖边直接早退，彻底删除 `ModuleBuildRegistry::claimed_modules`。

### 4.4 `make` 结束微秒级收尾（单次 `Arc::get_mut` + 天然源码序 CSR）
当 `active_jobs` 归零、所有 `MakeJob` 退出后：
1. **单次 `Arc::get_mut(&mut mg.inner)` 全局零锁冻结**：
   - 强引用计数回落至 `1`，`Arc::get_mut(&mut mg.inner)` 一次性成功（运行时强证明全图 8 张 Arena 均零在途写指针）；
   - 置 `active_session_id = 0`，将本轮触碰过的 `seg_id` 在全部 8 张 `ConcurrentArena` 中的 `Box<RawSegment>` 通过 `#[repr(transparent)]` 零拷贝转回 `Box<Segment>` 挂入 `frozen[seg_id]`，同步统计 `seg_live[seg_id]` 并归还未触碰的预留段号（全程 `< 1 µs`，**0 `ModuleMeta` 扫描投影、0 结构体二次拷贝**）。
2. **构建确定性双向 `FrozenAdjacencyCsr` 并初始化 `ModuleGraphSealState`**：
   - **`out_edges[u]`**：直接按父模块 `module_nodes[u].all_dependencies`（AST 依赖解析顺序）经 `dep_to_conn` 映射落位——**不仅 100% 确定性（彻底脱离多线程 `ConnectionIdx` 分配序），还使 `out_edges[u]` 天然就是源码序**，`CodeSplitter` DFS 的 `get_ordered_outgoing_connections` 直接零查表扫 CSR 切片！
   - **`in_edges[v]`**：按 `(original_module_identifier, 父模块内依赖序号)` 确定性排序；
   - 初始化 `mg.inner.seal = Some(ModuleGraphSealState { frozen_adjacency, ... })`，`module_alloc` / `conn_alloc` 记录 `make_end_seg` 并切入 `seal_mode = true`。
3. **4 路并行归并 `FileCounter`**，无缝交棒给 [seal-parallel-architecture.md](./seal-parallel-architecture.md)。

---

## 五、旧调度器删除、`ModuleExecutor` 解耦与 Watch 增量闭环

### 5.1 调度器与旧回滚容器清理清单
1. **整文件删除 `TaskLoop`**：删除 `crates/rspack_core/src/utils/task_loop.rs` 及 `repair/` 下的 `Task` 包装壳与 `ModuleBuildRegistry`；
2. **整目录退役 `module_graph/rollback/*`**：删除 `RollbackMap`、`OverlayMap`、`DenseDependencyIdMap`、`DenseIdOverlayMap`、`PagedSlots`；
3. **解耦 `ModuleExecutor`**：删除 `module_executor/overwrite.rs`，引入零开销静态泛型 `RepairObserver`（主图传 `NoopObserver`，`ModuleExecutor` 传 `ExecutorObserver`）；`ModuleExecutor` 拥有自己独立的 `ModuleGraph { inner: Arc<ModuleGraphData> }` 与 `active_session_id`，与主图通过 `TlsCursor.sessions: [SessionCursor; 2]` 同线程无损共存。

### 5.2 Watch / Incremental Rebuild 闭环
1. **`reset()`（微秒级 `O(1)` 回滚 Seal 状态）**：
   - `Arc::get_mut(&mut mg.inner)` 后执行 **2 行代码**：`drop_seal_segments()`（整段丢弃模块域与连接域 `>= make_end_seg` 的 `is_seal` 段）+ `self.seal = None`（一键清空 CSR、`order_metas`、边/邻接 `overlay`、`dep_meta_map`、`extra_bailouts`）。
2. **`cutout`（单线程删旧与整段内存回收）**：
   - 将失效模块与依赖在对应 `ConcurrentArena` 的 `frozen[seg_id].slots[off]` 置 `None`，递减 `seg_live[seg_id]` 并同步清理 `id_to_idx` 与伴随 Artifact；
   - 一旦 `seg_live[seg_id] == 0`，同坐标全部 `ConcurrentArena` 同步 `drop` 释放该段内存归还 OS、递增 `seg_generations[seg_id]`，并将 `seg_id` 压回 `empty_segs` 供下一轮 `repair` 复用。
3. **`repair`（增量并发建新）**：
   - 调用 `begin_active_session` 分配新 `active_session_id`；各 Tokio 线程 `TlsCursor` 仅从 `empty_segs` / `next_seg` 领全空新段写入重编模块，同时无锁只读 `frozen` 中未失效的旧父模块段。
