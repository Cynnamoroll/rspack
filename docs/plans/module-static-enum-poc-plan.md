# 大重构 PoC 执行方案：全图 `ConcurrentArena` 重塑 `ModuleGraphData` → Make 并发 → Seal 并发

> 本文档是按 **[module-static-enum-build-result-table-plan.md](./module-static-enum-build-result-table-plan.md)（通用 `ArenaIdx<T>` + 二合一 `ConcurrentArena<I, T, SEG_LEN>` 全面重塑 `ModuleGraphData`：`16 B ModuleMeta` + `128 B #[repr(align(64))] struct Module` + `8 B build_results` + `32 B Connection` + `24 B DependencyNode` + `ModuleGraphSealState` + `ModuleView<'a>`）** 落地的**完整大重构 PoC 执行手册**。
>
> 核心执行节奏严格分为 **3 大必选提交阶段 + 1 个底层分配后端三方案对比实验阶段（Stage 3 vs Stage 4A `-128 B` 页头补偿 vs Stage 4B 单块 `mmap`）+ 3 道全量 Benchmark 对比关卡**（以改造前基线为锚点）：
> 1. **Stage 0（基线锁定）**：在改动前统一采集 `~/projects/rspack-ecosystem-benchmark` 与仓内 CI Benchmark（`walltime` + `benches` + 内存快照）的 `baseline`；
> 2. **Stage 1（数据结构彻底重构，独立提交）**：扩展 `rspack_allocative` 支持具名常量泛型容器，落地 `ArenaIdx<T>` + `IdxAllocator` + 二合一 `ConcurrentArena`（方案 A：常规 `2^k` `mimalloc` `alloc_zeroed` 延迟物理页提交），取消 `SegmentModuleStore` 并退役 `module_graph/rollback/*`，整体重塑 `ModuleGraphData` 与 `ModuleGraphSealState`，通过 `16 B ModuleView<'a>` 中间兼容态分步平滑迁移全仓调用点，全量测试通过后**单独提交**；
> 3. **Stage 2（Make 阶段无锁直线并发改造，独立提交 + Bench Gate 1）**：彻底删除 `TaskLoop` 单写者调度器，切入 `tokio::spawn` work-stealing 直线流水线 + `papaya` 无锁前置去重 + 各域 `ConcurrentArena` 原地对位无锁直写（消灭 `staged_edges` / `staged_build_results` / 收尾 `ModuleMeta` 扫描投影），**单独提交后跑全套 Bench 对比改造前 `baseline`**；
> 4. **Stage 3（Seal 阶段全链路并行化改造，独立提交 + Bench Gate 2）**：落地 Per-Segment 原地无锁并行写、并行图算法（BFS / 分桶 `ExportsInfo` / 基于 `ConcurrentArena` `is_seal` 段的三步并发 Scope Hoisting）与跨 Pass DAG / Cache-Hot 融合，**单独提交后跑全套 Bench 同时对比 Stage 2 与改造前 `baseline`**（同时作为底层分配后端三方案对比的 **方案 A 基线 `3-seal-parallel`**）；
> 5. **Stage 4（底层分配后端三方案对比实验：一期选型 A vs B + 终极方案 C 摸高，独立提交 + Bench Gate 3）**：在业务代码 0 改动前提下，先用 **Stage 4A（方案 B：`-128 B` 页头补偿段）** 对比 **Stage 3（方案 A：常规 `2^k` `mimalloc` 段）** 决定一期落地选型（有收益则采用，无收益则不做 `-128 B` 补偿直接保留方案 A）；再用 **Stage 4B（方案 C：直通 OS 连续虚拟页 `mmap` 平坦内存）** 摸清终极方案的性能/内存上限（因跨平台开发成本，方案 C 短期一期先不上，仅作上限参照与后续演进依据）。

---

## 一、目标终态架构速览（Stage 1 完成后定格的底层布局）

```text
ArenaIdx<T> (#[repr(transparent)] NonZeroU32 + PhantomData<fn() -> T>, Option<ArenaIdx<T>> == 4 B):
  - ModuleIdx = ArenaIdx<Module> (MODULE_SEG_LEN = 256):
      [31: is_seal(1b)] [30..29: module_kind(2b)] [28: has_layer(1b)] [27..25: hot_type(3b, 1..=7)]
      [24..20: reserved(5b)] [19..8: seg_id(12b, 0..4095)] [7..0: offset(8b, 0..255)]
  - ConnectionIdx = ArenaIdx<ModuleGraphConnection> (CONNECTION_SEG_LEN = 1024):
      [31: is_seal(1b)] [30: valid=1(1b)] [29..22: reserved(8b)] [21..10: seg_id(12b)] [9..0: offset(10b)]

ModuleGraphData (直接替代旧 ModuleGraphData + rollback/*，无 SegmentModuleStore 中间层):
  1. 模块域 (共享 module_alloc: IdxAllocator<ModuleIdx, MODULE_SEG_LEN> + papaya id_to_idx):
     - module_metas:  ConcurrentArena<ModuleIdx, ModuleMeta, MODULE_SEG_LEN>             //  16 B/槽,  4 KB/段
     - module_data:   ConcurrentArena<ModuleIdx, Module, MODULE_SEG_LEN>                 // 128 B/槽, 32 KB/段 (#[repr(align(64))])
     - build_results: ConcurrentArena<ModuleIdx, Arc<ModuleBuildResult>, MODULE_SEG_LEN> //   8 B/槽,  2 KB/段 (2 万模块仅 160 KB 常驻 L2)
     - module_nodes:  ConcurrentArena<ModuleIdx, ModuleGraphNode, MODULE_SEG_LEN>        // issuer + all_dependencies + make 邻接集 (0 Overlay!)
  2. 连接域 (conn_alloc: IdxAllocator<ConnectionIdx, CONNECTION_SEG_LEN>):
     - connections:   ConcurrentArena<ConnectionIdx, ModuleGraphConnection, CONNECTION_SEG_LEN> // 32 B/槽, 32 KB/段
  3. 依赖与异步块域 (100% Make 写入、Seal 纯只读，0 Overlay):
     - dep_nodes:         ConcurrentArena<DependencyId, DependencyNode, DEP_SEG_LEN>      // 24 B/槽 (合并 dependencies + parents)
     - dep_to_conn:       ConcurrentArena<DependencyId, ConnectionIdx, DEP_SEG_LEN>       //  4 B/槽,  4 KB/段
     - dep_conditions:    ConcurrentArena<DependencyId, DependencyCondition, DEP_SEG_LEN> // 16 B/槽
     - lazy_dependencies: ConcurrentBitSet<DependencyId, DEP_SEG_LEN>
     - blocks:            papaya::HashMap<AsyncDependenciesBlockIdentifier, AsyncDependenciesBlockRef, FxBuildHasher>
  4. Seal 瞬态层 (Watch reset() 时 drop_seal_segments() + self.seal = None 两行 O(1) 清空):
     - seal: Option<ModuleGraphSealState> // frozen_adjacency + order_metas(12 B) + connection_overlay + adjacency_overlay + dep_meta_map + extra_bailouts
```

- **具名常量与 `rspack_allocative` 维护性准则**：
  - 全仓代码一律使用具名常量（`MODULE_SEG_LEN`、`CONNECTION_SEG_LEN`、`DEP_SEG_LEN`、`ARENA_MAX_SEGS`），**禁止**为了迁就 `rspack_allocative` 反射而在结构定义里硬编码魔法字面量；在 `crates/rspack_allocative`（或 `ConcurrentArena` 显式 `impl Allocative`）中扩展常量泛型容器适配，从源头避免单态化符号名冲突。
- **编译期尺寸硬门禁**（在 `crates/rspack_core/src/module_graph/concurrent_arena.rs` 写入静态断言）：
  ```rust
  const _: () = {
    assert!(std::mem::size_of::<Option<ModuleIdx>>() == 4);
    assert!(std::mem::size_of::<Option<ConnectionIdx>>() == 4);
    assert!(std::mem::size_of::<Option<ModuleMeta>>() == 16);
    assert!(std::mem::size_of::<Option<Module>>() == 128);
    assert!(std::mem::align_of::<Module>() == 64);
    assert!(std::mem::size_of::<Option<Arc<ModuleBuildResult>>>() == 8);
    assert!(std::mem::size_of::<Option<ModuleGraphConnection>>() == 32);
    assert!(std::mem::size_of::<Option<DependencyNode>>() == 24);
    assert!(std::mem::size_of::<ModuleView<'static>>() == 16);
  };
  ```

### 1.2 PoC 专项工程准则：`unsafe` 快速绕过与结论强制登记

> **核心原则**：本 PoC 的第一目标是**以最短工程路径验证架构上限与真实 Benchmark 收益**。凡是**物理上无内存搬迁、无多线程同址非原子写（Data Race）**，仅仅因为 Rust 借用检查器、生命周期级联传染或 N-API 安全守卫封装需要耗费大量重构成本的问题，**PoC 阶段一律果断用局部 `unsafe` 绕过，绝不恋战做类型体操**，并在最终输出结论中逐项如实列出。

1. **优先允许直接用 `unsafe` 绕过的 4 类高摩擦点**：
   - **N-API 模块绑定层（免做 `ModuleBindingGuard` 全套状态机）**：依托 `ConcurrentArena` 内 `Box<RawSegment<Module, MODULE_SEG_LEN>>` / `Box<Segment<Module, MODULE_SEG_LEN>>` 一旦分配定址永不搬迁的性质，N-API 层在 PoC 期可直接沿用/扩展轻量裸指针（如 `(NonNull<Module>, Option<NonNull<ModuleBuildResult>>)`）桥接 JS 访问，无需花费大量工时重构 `rspack_binding_api` 的双态 RAII `ModuleBindingGuard`；
   - **`ModuleView<'a>` 跨 `async` Hook / 旧 Trait 的生命周期传染**：遇到 `async_trait`、复杂闭包或插件 Hook 因引入 `ModuleView<'a>` 触发 `'a` 生命周期大面积级联传染时，在已知 `ModuleGraphData` 在当前编译阶段只读存活的作用域内，直接用局部 `unsafe { std::mem::transmute }` 擦除/桥接生命周期（与仓内现有 `rspack_parallel::scope` `token.used` 同级），避免无关 Hook 大面积改泛型；
   - **按互不重叠 `seg_id` / `ArenaIdx` 的 Rayon 原地并行写**：Stage 2 对位直写、Stage 3 按段并行写 Artifact 或按 `seg_id` 分桶原地修改 `ExportsInfoData` 时，只要算法/ID 唯一性已保证不同线程访问的段/槽位互不相交，直接用 `UnsafeCell` / `SyncPtr`（`unsafe impl Send + Sync`）原地写，不在 PoC 期花时间封装复杂的 Safe 借用分割器；
   - **`ConcurrentArena` 段读取与冻结移交**：可直接用 `AtomicPtr` / `OnceBox` / `UnsafeCell` 配合 `unsafe { &*ptr }` 实现零开销无锁读与 `#[repr(transparent)]` 冻结移交。
2. **不可触碰的物理底线（确保 Bench 数据 100% 真实有效）**：
   - 严禁对未定址、仍可能 `Vec::realloc` 搬迁的内存持裸指针；严禁两个线程在无同步/未分桶下同时非原子写同一个槽位（防止 Bench 崩溃或结果失真）。
3. **强制打标与结论归集规范**：
   - 代码中每一处 PoC 捷径必须统一加注释前缀：`// POC-UNSAFE(Uxx): <绕过的具体编译/架构问题> | <正式合入 main 时的安全收敛方案>`；
   - PoC 结束输出结论报告时，必须执行 `rg -n "POC-UNSAFE" crates/` 将全部绕过项汇总进**第八节《PoC `unsafe` 绕过问题与正式收敛清单》**。

---

## 二、Stage 0：改造前基线采集（未改一行代码前先锁死 `baseline`）

在当前分支起点（或干净 `main` 基线 commit）一次性跑完并归档 `baseline`（所有后续阶段严格复用同一台机器、同一套电源模式、清空后台高负载进程）：

### 0.1 准备两套 Benchmark 环境（仅首次执行一次）
```bash
# 1) 准备仓内 CI Benchmark fixtures (.bench/rspack-benchcases，含自动生成的 threejs-10x 与 css)
cd /Users/bytedance/.t3/worktrees/rspack/t3-b4e37a36-e22471b2b47db700
pnpm run bench:prepare

# 2) 克隆并安装外部端到端基准仓库到 ~/projects/rspack-ecosystem-benchmark
mkdir -p ~/projects
if [ ! -d ~/projects/rspack-ecosystem-benchmark ]; then
  git clone https://github.com/web-infra-dev/rspack-ecosystem-benchmark.git ~/projects/rspack-ecosystem-benchmark
fi
cd ~/projects/rspack-ecosystem-benchmark
pnpm install
```

### 0.2 采集改造前 `baseline` 数据并落盘归档
```bash
# ── A. 仓内 CI Benchmark 基线 ──────────────────────────────────────────
cd /Users/bytedance/.t3/worktrees/rspack/t3-b4e37a36-e22471b2b47db700

# A1. 多核真实墙钟大数据量基准 (--bench walltime: threejs-10x dev & prod-sourcemap, 最高 16 线程)
BENCH_MODE=walltime RSPACK_BENCHCASES_DIR=$PWD/.bench/rspack-benchcases \
  cargo bench -p rspack_benchmark --bench walltime -- --save-baseline baseline

# A2. 全阶段与图 API 微基准 (--bench benches: Criterion 墙钟基线)
BENCH_MODE=walltime RSPACK_BENCHCASES_DIR=$PWD/.bench/rspack-benchcases \
  cargo bench -p rspack_benchmark --bench benches -- \
  "build_module_graph|module_graph_api|persistent_cache_restore|flag_dependency_exports|flag_dependency_usage|build_chunk_graph|split_chunks|create_concatenate_module|concatenate_module_code_generation|create_module_ids|create_module_hashes|runtime_requirements|create_module_assets|bundle@threejs|bundle@basic-react|bundle@css" \
  --save-baseline baseline

# A3. (若本机已装 codspeed + valgrind / Linux 容器) 采集 CI Simulation 指令数基线
# pnpm run build:bench:main && pnpm run bench:rust:local | tee .bench/codspeed-0-baseline.txt

# A4. 图存储内存与 Watch 多轮 Rebuild 内存基线
mkdir -p .bench/results
cargo run --profile release-debug -p rspack_benchmark --example module_graph_rebuild_memory \
  > .bench/results/memory-0-baseline.txt
ROTATE=1 LOOKUP_LOOP=50 cargo run --profile release-debug -p rspack_benchmark --example module_graph_rebuild_memory \
  > .bench/results/memory-rotate-0-baseline.txt

# ── B. ~/projects/rspack-ecosystem-benchmark 端到端基线 ─────────────────
pnpm run build:cli:release
RSPACK_WORKTREE=$PWD

cd ~/projects/rspack-ecosystem-benchmark
rm -rf output output-0-baseline
RSPACK_DIR="$RSPACK_WORKTREE" node bin/cli.js bench
cp -r output output-0-baseline
```

---

## 三、Stage 1：数据结构彻底改造（全图 `ConcurrentArena` 重塑 `ModuleGraphData`，独立提交）

> **本阶段铁律**：**只改数据结构、内存布局、CSR、Artifact 扁平化与访问接口，暂不改 `make` 阶段 `TaskLoop` 并发度与 `seal` 阶段 Pass 并行度**——既保证出了问题 100% 归因到数据结构，又能通过 4 个内部子提交（`1A → 1B → 1C → 1D`）让 `ModuleView<'a>` 平滑过渡，每一步 `cargo check --workspace` 全绿。

### Step 1A：`NormalModule` / `ConcatenatedModule` 字段瘦身底座
1. **落地 `ResolvedModuleEffect`（`-96 B`）**：按 [normal-module-slim-plan.md](./normal-module-slim-plan.md) 将 `module_type` + `effect_indices` + `loaders` + `loader_metadata` + `extract_source_map` 合并为规则级去重缓存的 `Arc<ResolvedModuleEffect>`，`run_loaders` 改为切片借用。
2. **落地 `[AtomicU32; 2]` + `OnceBox<NormalModuleExtra>` + 删除 `SourceSizeCache`（`-160 B` / `-120 B`）**：按 [normal-module-once-box-plan.md](./normal-module-once-box-plan.md) 改造 `NormalModule` 与 `ConcatenatedModule::cached_size: f64`，整文件删除 `crates/rspack_core/src/utils/source_size_cache.rs` 与废弃 `debug_id`。
3. **8 B 字符串瘦指针化（`-40 B`）与静态 `Option<FactoryMeta>`**：
   - `pub type ModuleLayer = rspack_intern::Atom;`（`crates/rspack_core/src/lib.rs:327`）；
   - 新增基于 `triomphe::ThinArc<(), u8>` 的 8 B `ThinStr`，将 `NormalModule::{request, user_request}` 改为 `Option<ThinStr>`，`raw_request` 改为 `Atom`；
   - 将 `RstestPlugin::optimize_dependencies`（`crates/rspack_plugin_rstest/src/plugin.rs:187`）对 `factory_meta` 的 Seal 越界写迁入 `SideEffectsStateArtifact`，使 `factory_meta` 退化为纯静态 `Option<FactoryMeta>`（1 B `Copy`）。

### Step 1B：`ArenaIdx<T>` + `ConcurrentArena` + 整体重塑 `ModuleGraphData`（退役 `rollback/*`）
1. **扩展 `rspack_allocative` 并落地通用并发分段原语**：
   - 在 `crates/rspack_allocative` 补齐 `OnceBox` 与 const 泛型容器 `Allocative` 支持（保持全仓直接使用 `MODULE_SEG_LEN`、`CONNECTION_SEG_LEN`、`DEP_SEG_LEN`、`ARENA_MAX_SEGS` 具名常量）；
   - 新增 `crates/rspack_core/src/module_graph/arena_idx.rs`（`ArenaItem`、`ArenaIdx<T>`、`ModuleIdx`、`ConnectionIdx`）与 `concurrent_arena.rs`（`IdxAllocator`、持 `Weak<ModuleGraphData>` + 双会话槽 `[SessionCursor; 2]` 的统一多域 `TlsCursor`、`Segment`、`RawSegment`、无冗余内层 `Arc` 的 `ConcurrentArena`、持 `Arc<ModuleGraphData>` 的 `OwnedArenaSlot`、`ConcurrentBitSet`、`ModuleBitSet`），并将外层 `ModuleGraph` 改为 `pub struct ModuleGraph { inner: Arc<ModuleGraphData> }`；
   - **`mimalloc v3` 物理页与对齐硬约束**：建段一律使用 **`alloc_zeroed`（`Box::new_zeroed`）**（借全表 `Option<T>` 的全 `0` niche 让 `mimalloc` `memid.initially_zero` 直接跳过 `memset`，使未写满尾段的未触碰 OS 页保持 0 物理 RSS），且**严禁给 `Segment` 加 `#[repr(align(4096))]`**（避免触发 `mimalloc` `align > 1024 B` 的 `size + align - 1` 过度分配浪费，保持 `<= 64 B / 128 B` 自然命中 `page + 128 B` Cache Line 对齐快路径）。
2. **整体替换 `ModuleGraphData`（无 `SegmentModuleStore`，整目录删除 `module_graph/rollback/*`）**：
   - **模块域**：`id_to_idx`（`papaya::HashMap` + `FxBuildHasher`）、`module_alloc`、`module_metas`（`16 B/槽`）、`module_data`、`build_results`、`module_nodes`（拆出纯 Make 拓扑核 `issuer: ModuleIssuerIdx` + `all_dependencies: Box<[DependencyId]>` + `CompactConnectionSet`，0 `OverlayMap`）；
   - **连接域**：`conn_alloc` + `connections: ConcurrentArena<ConnectionIdx, ModuleGraphConnection, CONNECTION_SEG_LEN>`（4 个模块字段全换 `ModuleIdx`，压至 **`32 B/槽`**）；
   - **依赖与异步块域（100% Make 写入、0 Overlay）**：合并 `dependencies` + `dependency_id_to_parents` 为 `dep_nodes`（**`24 B/槽`**）、`dep_to_conn`（**`4 B/槽`**）、`dep_conditions`（`16 B/槽`）、`lazy_dependencies: ConcurrentBitSet`、`blocks: papaya::HashMap`；
   - **Seal 瞬态层 `seal: Option<ModuleGraphSealState>`**：收纳 `frozen_adjacency`（`out_edges` 直接按父模块 `all_dependencies` AST 源码序排列，`in_edges` 按 `(original_module_id, index_in_parent)` 确定性排序）、`order_metas: Vec<ModuleOrderMeta>`（`12 B/槽`，承接 `CodeSplitter` 的 `depth / pre_order / post_order`，彻底消灭全图 `MGM` 深拷贝）、`connection_overlay`、`adjacency_overlay`、`dep_meta_map`、`extra_bailouts`；`ModuleGraph::reset()` 收敛为 `drop_seal_segments()` + `self.seal = None`。
3. **伴随 Artifact 扁平化**：扁平化 `ExportsInfoArtifact`、`AsyncModulesArtifact`、`ImportedByDeferModulesArtifact` 对齐 `ModuleIdx::slot_index()`，同步维护 `cutout` 清槽防 ABA 契约。

### Step 1C：`ModuleView<'a>` 中间兼容态平滑迁移 + `build_results` 独立拆表
采用**「先上双指针视图 `ModuleView<'a>` 兼容旧方法名，再拆 `build_results` 表，最后收口 `enum ModuleKind`」**的三步桥接法：

1. **第一小步：引入 `16 B` `ModuleView<'a>` 并提供同名方法集**：
   ```rust
   #[derive(Clone, Copy)]
   pub struct ModuleView<'a> {
     pub module: &'a Module,                  // 过渡期第一小步可先指向 &'a dyn LegacyModule，1D 切为 &'a Module
     pub build_result: &'a ModuleBuildResult, // 8 B
   }
   ```
   - 在 `ModuleView<'a>` 上直接实现 `DependenciesBlock`、`Diagnosable` 以及与旧 `&dyn Module` **100% 同名同签名**的固有方法（`.identifier()`、`.module_type()`、`.build_info()`、`.build_meta()`、`.get_dependencies()`、`.get_blocks()`、`.source_types()`、`.size()`、`.readable_identifier()`、`.lib_ident()`、`.name_for_condition()`、`.as_normal()`、`.downcast_plugin_ref::<T>()`）；
   - 让 `ModuleGraph::module_by_identifier` / `module_by_idx` / `modules()` 返回 `ModuleView<'a>`：全仓 80% 链式调用零改动编译通过；剩余 20% 显式接收 `&ModuleRef` / `&dyn Module` 的函数按 crate 逐个把形参替换为 `ModuleView<'_>`（遇到跨 `async` Hook 生命周期级联传染直接按 1.2 节打 `POC-UNSAFE` 擦除绕过）。
2. **第二小步：将 `build_result` 正式剥离进 `build_results: ConcurrentArena<ModuleIdx, Arc<ModuleBuildResult>, MODULE_SEG_LEN>`（`8 B/槽`，`2 KB/段`）**：
   - `factorize` 创建模块时 **0 `ModuleBuildResult` 分配**；`ModuleBuildCache::restore` 命中直接将缓存的 `Arc<ModuleBuildResult>` 写入 `build_results`；未命中才分配 `UniqueArc<ModuleBuildResult>` 执行 `build()` 并在完成时 `into_arc()` 写入 `build_results`。

### Step 1D：收口 `#[repr(align(64))] struct Module` + `enum ModuleKind` + `OwnedArenaSlot` + 4 热点 Pass 切 CSR
1. 将 `rspack_core` 内置的 6 种核心模块（`Normal(NormalModuleData)` inline `88 B`；`Concatenated` / `External` / `Context` / `Raw` / `SelfModule` 内部套 `Box<...>`）正式收敛为 **`#[repr(align(64))] pub struct Module`（精确 `128 B`）+ `pub enum ModuleKind`**；
2. 为下游独立插件 crate 的 10 种模块提供 `PluginModule` 并接入 `ModuleKind::Plugin(Box<dyn PluginModule>)`，彻底删除旧 `ModuleRef(Arc<dyn Module>)`；
3. 接通 `module_data.init_active_slot` + `OwnedArenaSlot`（使 `NormalModule` 构建全程 0 `Box`、0 `Arc`）；`rspack_binding_api` 侧遵循 **1.2 节准则**，在段定址不搬迁前提下直接用轻量裸指针 `POC-UNSAFE` 快速桥接 `(Module, ModuleBuildResult)`；
4. 将 4 个最热 Seal Pass（`FlagDependencyExports`、`FlagDependencyUsage`、`CodeSplitter`、`ModuleConcatenation`）的图遍历切换至 `ModuleIdx` + `ConnectionIdx` + `16 B ModuleMeta` + `CSR`（其中 `CodeSplitter::get_ordered_outgoing_connections` 直接零查表扫天然源码序的 CSR `out_edges`）。

### Stage 1 提交门禁与独立 Commit
```bash
cargo fmt --all --check
cargo check --workspace --all-targets --features allocative
pnpm run lint:rs
pnpm run test:rs
pnpm run build:cli:dev
pnpm --dir tests/rspack-test run test:base
pnpm run test:hot
pnpm --dir tests/rspack-test run test -t "cacheCases"
```
全部通过后**单独提交 Stage 1**（例如：`refactor(core): replace ModuleGraphData with unified ConcurrentArena tables, static 128B Module, and split build_results`）。

---

## 四、Stage 2：Make 阶段无锁直线并发改造（独立提交 + Bench Gate 1）

详细并发设计对齐 [make-parallel-architecture.md](./make-parallel-architecture.md)，并充分利用全表 `ConcurrentArena` 的跨线程对位无锁直写能力：

### 2.1 核心改造项
1. **整文件删除 `TaskLoop` 单写者调度器**：
   - 删除 `crates/rspack_core/src/utils/task_loop.rs` 及五段跨 `unbounded_channel` 装箱接力，收敛为单一无装箱直线 `async fn run_make_job(...)`；
   - 子依赖统一通过 `tokio::spawn` 推入 Tokio 任务队列（不在父任务内联递归调用 `module_factory`），利用 Tokio work-stealing 将 `resolve + create_module_class + TlsCursor 占槽 + mimalloc 建段 + build` 自然打散到所有 OS 核心。
2. **`papaya` 无锁前置去重 + 启动逻辑预留零争用建段**：
   - 在 `create_module_class` 前先用 `NormalModule::create_identifier(&data, modifiers)` 查 `id_to_idx` 无锁原子认领——80–90% 重复依赖边在分配 `Module` 前当场早退，彻底删除 `ModuleBuildRegistry::claimed_modules`；
   - `make` 启动前 `module_alloc` 与 `conn_alloc` 为前 `W` 个 Tokio OS 线程逻辑预留首段号（0 字节物理预分配），启动瞬间各线程凭 `tls.thread_slot` 零原子认领首段。
3. **全域 `ConcurrentArena` 原地对位直写（彻底消灭 `staged_build_results` / `staged_edges` / `staged_deps` 搬运）**：
   - **`factorize` 边落槽**：解析出目标 `ModuleIdx` 后，直接在当前线程通过 `conn_alloc`（`TlsCursor`）向 `connections` 原地写入 `32 B` `ModuleGraphConnection` 拿到 `ConnectionIdx`，并当场 `dep_to_conn.put_active(dep_id, conn_id)`（若有条件则 `dep_conditions.put_active`）；
   - **`build` / `cache restore` 完成即落盘（L1 Cache 最热时刻）**：无论 `.await` 后唤醒在哪条 OS 线程，拿着当前任务独占的 `idx: ModuleIdx` **当场无锁对位直写**：
     - `build_results.put_active(idx, Arc::clone(&result))`
     - `module_metas.put_active(idx, ModuleMeta::project(&module, &result))`（**省去 `make` 末全表投影扫描**！）
     - 遍历模块依赖直接 `dep_nodes.put_active(dep_id, ...)` 并写入 `module_nodes.put_active(idx, ...)`（`blocks` 直插 `papaya::HashMap`，`lazy_dependencies` 原子置位）；
   - 纯 CPU 重算段（SWC parse / transform）受 `Semaphore(num_cpus)` 保护，进入 JS Loader / Hook `.await` 前释放许可；仅 `file_counter_delta` 与轻量的边索引对走线程本地/分片归集。
4. **`make` 末微秒级冻结与确定性 CSR 构建**：
   - `active_jobs` 归零后，主线程单次调用 **`Arc::get_mut(&mut mg.inner)`**（0 锁，运行时一次性强证明全图全部 8 张 `ConcurrentArena` 均零在途写指针，`TlsCursor` 仅持 `Weak<ModuleGraphData>` 不阻碍 `get_mut`），批量将各表 `active` 段零拷贝挂入 `frozen` 并置 `active_session_id = 0`（`< 1 µs`）；
   - 按 `module_nodes[u].all_dependencies` 顺序并行填充 `FrozenAdjacencyCsr::out_edges`（天然源码序），按 `(original_module_id, index_in_parent)` 确定性构建 `in_edges`，初始化 `self.seal = Some(ModuleGraphSealState { ... })`，4 路并行归并 `FileCounter`。
5. **`ModuleExecutor` 解耦与 Watch `cutout` 闭环**：
   - 删除 `module_executor/overwrite.rs`，改为 `RepairObserver` 机制；验证 Watch `cutout` 整段 `seg_live == 0` 时同步释放同坐标各 `ConcurrentArena` 空段归还 `empty_segs`。

### 2.2 验证、独立提交与 **Bench Gate 1（对比改造前 `baseline`）**
1. **正确性与确定性门禁**：跑通 Stage 1 全部测试集 + `watchCases` + `loaderCases`，并校验同一生产项目连续 5 次冷构建产物字节级 100% 一致；随后**单独提交 Stage 2**（例如：`perf(core): replace make TaskLoop with lock-free parallel pipeline over ConcurrentArena`）。
2. **执行第六节全套 Benchmark（归档为 `2-make-parallel`）并与 Stage 0 `baseline` 全面对比**：
   - 重点观测 `build_module_graph`、`persistent_cache_restore`、`bundle@threejs-10x-development`（`walltime`）、`10000_development-mode`、`arco-pro_development-mode`、`rome_development-mode` 的总耗时降幅与峰值 RSS 降幅。

---

## 五、Stage 3：Seal 阶段全链路并行化改造（独立提交 + Bench Gate 2）

详细并发设计对齐 [seal-parallel-architecture.md](./seal-parallel-architecture.md)，充分榨干全图冻结 `ConcurrentArena` 与 `ModuleGraphSealState` 的局部性：

### 3.1 第 1 层：Per-Module Seal Artifact 对齐 `ModuleIdx` + 按 `MODULE_SEG_LEN(256)` 原地无锁并行写
1. 将 `ChunkGraphModule`、`ModuleIdsArtifact`、`CgmHashArtifact`、`CodeGenerationResults`、`CgmRuntimeRequirementsArtifact`、`SideEffectsStateArtifact` 全部对齐为按 `ModuleIdx::slot_index()` 索引的扁平数组 / `ConcurrentArena`；
2. 将 `CreateModuleHashes`、`SideEffectsFlag::finish_modules`、`CodeGeneration` + `process_modules_runtime_requirements` 改造为 `par_chunks_mut(MODULE_SEG_LEN)` 原地写入各自独占的结果段，**彻底消灭所有「并行算 `Vec` → 单线程循环 `HashMap::insert` + `rehash`」的串行归并墙**；
3. **Per-Segment Cache-Hot 流水融合**：在无 `code_generation_dependencies` 且无 `after_code_generation` JS hook 的常规模块上，同一 Rayon 任务算完 `CodeGenerationResult` 后趁 L1/L2 热缓存当场计算该模块的 `runtime_requirements`；
4. **基于紧凑 `build_results` 表的 `CreateModuleAssetsPass` 提速与提前并行**：直接流式扫描 `2 KB/段` 的 `build_results` 表（8 个模块/Cache Line，完全不碰 `128 B` 的 `module_data` 表），并与后续 Chunk 产物阶段解耦并行。

### 3.2 第 2 层：核心串行图算法内部并发化 + 跨 Pass DAG 并行
1. **`FinishModules` 内部 Pass 级 DAG 并行 + 并行 BFS**：
   - 并行执行 **`InferAsyncModulesPlugin` ∥（`FlagDependencyExportsPlugin` → `SideEffectsFlag::finish_modules`）**；
   - `InferAsyncModulesPlugin` 扫连续 `4 KB` `module_metas` 段获取 TLA 种子，沿 `CSR` 入边做层次同步并行 BFS；
   - `FlagDependencyExportsPlugin` 与 `FlagDependencyUsagePlugin` 将每轮活跃 `batch` 按 `idx.seg_id()` 分桶，每个 Rayon 任务独占该段 `&mut` **原地修改 `ExportsInfoData`**，彻底消灭 `ExportsInfoData::clone()` 与 `std::mem::take` 搬运。
2. **`BuildChunkGraph`（`CodeSplitter`）并发化**：
   - `prepare()` 按 `ModuleIdx` 扁平并行直填；`available_modules` 直接复用 `ModuleBitSet`；`assign_depths` 改为 `CSR` + `Vec<AtomicU32>` 层次同步并行 BFS 直接写入 `seal.order_metas`（`12 B/槽`，0 `OverlayMap` 克隆）；互不重叠 Entry / 异步子图并发展开，`pre_order_index` 扫天然源码序的 `CSR` `out_edges`（`< 1 ms`）严守 100% 产物确定性。
3. **`ModuleConcatenationPlugin`（Scope Hoisting）三步并发化（直接复用模块与连接双 `ConcurrentArena`）**：
   - **Step A（静态资格并行预筛）**：Rayon 按 `4 KB` 段并行扫 `16 B module_metas` + `CSR` 生成 `Vec<ConcatEligibility>`；
   - **Step B（候选组并行探索 + 确定性选组）**：按连通分量/Chunk 并行探索候选组，统一按（组大小 + root `ModuleIdentifier`）确定性选组；
   - **Step C（开启 `ConcurrentArena` Seal 写会话并行落盘）**：对 `module_data / build_results / module_metas / module_nodes` 与 `connections` 开启 `is_seal` 并发写会话（`seg_id >= make_end_seg`），各 Rayon Worker 无锁并行写入 `ModuleKind::Concatenated` 与克隆出的 `ModuleGraphConnection`，完事 `freeze()`；Watch `reset()` 时 `drop_seal_segments()` + `self.seal = None` 整段 `O(1)` 丢弃。

### 3.3 验证、独立提交与 **Bench Gate 2（同时对比 Stage 2 与改造前 `baseline`）**
1. 跑通全量 Rust / JS 测试（重点含 `hotCases`、`watchCases`、`cacheCases`、`configCases/split-chunks`、`configCases/scope-hoisting`），连续 5 次生产冷构建产物 hash 100% 一致；随后**单独提交 Stage 3**（例如：`perf(core): parallelize seal passes and graph algorithms over ConcurrentArena`）。
2. **执行第六节全套 Benchmark（归档为 `3-seal-parallel`），同时对比 Stage 2（纯 Seal 并行净收益）与 Stage 0 `baseline`（全链路累计总收益）**。

---

## 五（附）、Stage 4：底层分配后端三方案控制变量对比实验（Stage 3 vs Stage 4A `-128 B` 页头补偿 vs Stage 4B 单块 `mmap`）

由于 `ConcurrentArena<I, T, SEG_LEN>` 已将底层物理存储完全收敛在模块内部，Stage 3（**方案 A：常规 `2^k` `mimalloc` `Box::new_zeroed` 分段**，`3-seal-parallel`）完成后，通过 **Stage 4A** 与 **Stage 4B** 两次极轻量独立提交完成**三方案控制变量对比**（底层原理详见 [module-static-enum-build-result-table-plan.md](./module-static-enum-build-result-table-plan.md#23-底层分配器三方案剖析与对比常规-2k-mimalloc-vs--128-b-页头补偿段-vs-单次-mmap--virtualalloc-平坦虚拟内存)）：

### 4.1 Stage 4A（方案 B）：段分配少 `128 B` 页头补偿（`128 KiB - 128 B` `mimalloc` Singleton 段，`Commit 4A`）
1. **实验改动内容（~20 行纯 Safe Rust，0 跨平台系统调用）**：
   - **瞄准 `> 64 KiB` Singleton 档位避开 `mi_bin` 向上取整**：`mimalloc v3` 对 `<= 64 KiB` 请求会经 `mi_bin` 向上取整回原 `2^k` 桶（如 `32 KiB - 128 B` 会被取整回 `32 KiB`）；因此将主力段目标窗口定在 **`128 KiB - 128 B = 130,944 B`**（`> 64 KiB` Singleton 档，不取整），使 `128 B (mi_page_t 页头) + 130,944 B == 128 KiB (2 × 64 KiB Slice)` 严丝合缝闭合在 32 张 4 KB 页 / 8 张 16 KB 页内，**彻底消除尾端 `+128 B` 跨 OS 页与跨 `64 KiB` Slice 错位溢出**；
   - **保持 `ArenaIdx` 100% 纯位运算寻址**：`ArenaIdx` 虚拟步长仍取 `2^k`（如 `ModuleIdx` 低 20 位改为 `10b seg_id + 10b offset` 虚拟步长 `1024`，`ConnectionIdx` 低 22 位改为 `10b seg_id + 12b offset` 虚拟步长 `4096`，`frozen` 段表同步从 `32 KB` 缩至 `8 KB` 常驻 L1d），而 `Segment` 物理数组长度取零余数整除的 **`PHYSICAL_SEG_LEN = (131072 - 128) / size_of::<Option<T>>()`**（`128 B Module` = `1023`、`32 B Connection` = `4092`、`24 B DependencyNode` = `5456`、`16 B ModuleMeta` = `8184`），`TlsCursor` 在 `next_off == PHYSICAL_SEG_LEN` 时换行到下一段，继续走 `Box::new_zeroed` 按需缺页提交。
2. **单独提交并执行 Bench Gate 3A（`STAGE_TAG="4a-mimalloc-minus-128b"`，直接对比 `3-seal-parallel`）**：
   - **隔离归因目标**：纯粹量化在 `mimalloc` 内部**消除页错位 / `64 KiB` Slice 溢出 + 段目录缩入 L1d** 的墙钟耗时与峰值 RSS 收益。

### 4.2 Stage 4B（方案 C）：绕过 `mimalloc` 的单块连续 `mmap(MAP_NORESERVE)` 平坦虚拟内存后端（`Commit 4B`）
1. **实验改动内容（Unix ~150 行 `VirtualFlatBackend`，业务代码 0 行改动）**：
   - **严禁每段单独调 `mmap`**；改为每张 `ConcurrentArena` 初始化时**仅调 1 次 `mmap(NULL, MAX_SLOTS * size_of::<Option<T>>(), PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0)`** 预留连续虚拟地址空间（OS 按需缺页给物理页，初始 RSS 为 0）；
   - **消除二级段目录**：删去 `frozen` 与 `active` 两层指针表，`get(idx)` / `put_active(idx, val)` 直接降维成单指令基址偏移 `base_ptr.add(idx.slot_index())`，且基址 100% 对齐 OS 4 KB / 16 KB / 2 MiB THP 页首；
   - **加进程级轻量虚拟块回收栈**：`ModuleGraph` drop 时不调 `munmap`（规避 `ModuleExecutor` 与多实例测试的跨核 TLB Shootdown），仅对高水位内已触碰区间析构元素并重置清零（Linux `madvise(MADV_DONTNEED)`，macOS 按 16 KB 对齐 `mmap(MAP_FIXED)` 重置匿名零页）后压入全局空闲池复用。
2. **单独提交并执行 Bench Gate 3B（`STAGE_TAG="4b-virtual-mmap"`，同时对比 `4a-mimalloc-minus-128b` 与 `3-seal-parallel`）**：
   - **上限探底目标**：跨平台直通 OS 虚拟页是架构终极形态，但短期因四平台（Linux / macOS / Windows / `wasm32`）开发与回收池成本**一期先不合入 `main`**；PoC 在 Unix 上实测该分支旨在摸清「消除二级段表跳转 + 原生整页对齐」的**理论上限**，评估后续排期的投入产出比。

### 4.3 三方案定位与一期选型结论
- **长期终极方案（方案 C / Stage 4B：跨平台直接向 OS 申请整页连续虚拟内存 `mmap / VirtualAlloc`）**：
  - 一级基址直达 + 100% OS 整页/大页对齐，定为**终极演进方案**；
  - **短期一期因跨平台开发成本先不上**，PoC 阶段仅用来看清理论性能与 RSS 上限（若上限空间可观，作为后续独立迭代再补齐 Windows `VirtualAlloc` + 进程级虚拟块回收池 + `wasm32` 回退）。
- **一期落地选型（方案 A 常规 `2^k` `mimalloc` vs 方案 B `-128 B` 页头补偿段）**：
  1. **若 `Stage 4A (-128 B)` 相比 `Stage 3 (常规 2^k)` 有明确实测正收益**：一期采用**方案 B（`128 KiB - 128 B` 页头补偿 `mimalloc` 段）**；
  2. **若 `Stage 4A (-128 B)` 相比 `Stage 3` 没有明显收益**：**一期不做 `-128 B` 补偿方案**，直接保留最简的**方案 A（常规 `2^k` `mimalloc` 分段）**。

---

## 六、标准化 Benchmark 对比手册（Stage 2 / Stage 3 / Stage 4A / Stage 4B 通用执行脚本）

每次到达 **Bench Gate 1（Stage 2）**、**Bench Gate 2（Stage 3，方案 A）**、**Bench Gate 3A（Stage 4A，方案 B `-128 B`）** 和 **Bench Gate 3B（Stage 4B，方案 C `mmap`）**，设置对应 `STAGE_TAG`（`2-make-parallel` / `3-seal-parallel` / `4a-mimalloc-minus-128b` / `4b-virtual-mmap`）按下面完全一致的命令跑满两套基准：

### 6.1 仓库内置 CI Benchmark（`walltime` + `benches` + 内存快照）

```bash
cd /Users/bytedance/.t3/worktrees/rspack/t3-b4e37a36-e22471b2b47db700
export STAGE_TAG="2-make-parallel" # Stage 3 时改为 "3-seal-parallel"

# 1) 多核端到端真实墙钟基准 (--bench walltime: threejs-10x-development & threejs-10x-production-sourcemap)
#    自动打印相对 Stage 0 baseline 的百分比变化，并保存当前阶段基线供下一阶段对比
BENCH_MODE=walltime RSPACK_BENCHCASES_DIR=$PWD/.bench/rspack-benchcases \
  cargo bench -p rspack_benchmark --bench walltime -- \
  --baseline baseline --save-baseline "$STAGE_TAG" \
  | tee ".bench/results/walltime-${STAGE_TAG}.txt"

# 2) 单阶段 & 图 API 基准 (--bench benches: Criterion 墙钟对比 baseline)
BENCH_MODE=walltime RSPACK_BENCHCASES_DIR=$PWD/.bench/rspack-benchcases \
  cargo bench -p rspack_benchmark --bench benches -- \
  "build_module_graph|module_graph_api|persistent_cache_restore|flag_dependency_exports|flag_dependency_usage|build_chunk_graph|split_chunks|create_concatenate_module|concatenate_module_code_generation|create_module_ids|create_module_hashes|runtime_requirements|create_module_assets|bundle@threejs|bundle@basic-react|bundle@css" \
  --baseline baseline --save-baseline "$STAGE_TAG" \
  | tee ".bench/results/benches-${STAGE_TAG}.txt"

# 3) (可选，Linux / 已装 CodSpeed Valgrind 环境) CI Simulation 指令数精确对比
# pnpm run build:bench:main
# pnpm run bench:rust:local | tee ".bench/results/codspeed-${STAGE_TAG}.txt"

# 4) 图内存占用与 Watch 50 轮旋转增量重编内存对比
cargo run --profile release-debug -p rspack_benchmark --example module_graph_rebuild_memory \
  > ".bench/results/memory-${STAGE_TAG}.txt"
ROTATE=1 LOOKUP_LOOP=50 cargo run --profile release-debug -p rspack_benchmark --example module_graph_rebuild_memory \
  > ".bench/results/memory-rotate-${STAGE_TAG}.txt"
```

*(Stage 3 完成后，可额外跑一条 `--baseline 2-make-parallel` 单独提取纯 Seal 并行化在每个 Stage 上的独立加速比。)*

---

### 6.2 外部生态端到端基准（`~/projects/rspack-ecosystem-benchmark`）

```bash
# 1) 在当前 Rspack 工作树编译完整的 Release CLI 与 JS 产物（严禁混用 dev 构建）
cd /Users/bytedance/.t3/worktrees/rspack/t3-b4e37a36-e22471b2b47db700
export STAGE_TAG="2-make-parallel" # Stage 3 时改为 "3-seal-parallel"
pnpm run build:cli:release
RSPACK_WORKTREE=$PWD

# 2) 进入 ~/projects/rspack-ecosystem-benchmark 运行基准并归档
cd ~/projects/rspack-ecosystem-benchmark
rm -rf output "output-${STAGE_TAG}"

# 全量运行（与 .github/workflows/ecosystem-benchmark.yml 一致）；
# 若需快速迭代核心高密度用例，可追加 --job 过滤：
#   10000_development-mode / 10000_production-mode / 10000_development-mode_hmr
#   arco-pro_development-mode / arco-pro_production-mode
#   rome_development-mode / rome_production-mode
RSPACK_DIR="$RSPACK_WORKTREE" node bin/cli.js bench
cp -r output "output-${STAGE_TAG}"
```

#### 同机 JSON 指标精确对比脚本（消除远端机器噪声，每个阶段直接输出 Markdown 对比表）
```bash
node -e '
const fs = require("fs");
const path = require("path");
const baseDir = process.argv[1];
const currDir = process.argv[2];
for (const file of fs.readdirSync(baseDir).sort()) {
  if (!file.endsWith(".json")) continue;
  const base = JSON.parse(fs.readFileSync(path.join(baseDir, file), "utf8"));
  const currPath = path.join(currDir, file);
  if (!fs.existsSync(currPath)) continue;
  const curr = JSON.parse(fs.readFileSync(currPath, "utf8"));
  console.log(`\n=== ${file.replace(/\.json$/, "")} ===`);
  for (const key of Object.keys(base)) {
    const b = base[key]?.mean ?? base[key];
    const c = curr[key]?.mean ?? curr[key];
    if (typeof b === "number" && typeof c === "number" && b > 0) {
      const diff = (((c - b) / b) * 100).toFixed(2);
      console.log(`  ${key.padEnd(28)} base=${b.toFixed(2).padStart(10)}  curr=${c.toFixed(2).padStart(10)}  (${diff > 0 ? "+" : ""}${diff}%)`);
    }
  }
}
' ~/projects/rspack-ecosystem-benchmark/output-0-baseline "output-${STAGE_TAG}"
```

---

## 七、分阶段里程碑交付汇总表

| 阶段 | Git 提交边界 | 核心验证关注点 | 预期主要收益项 |
| --- | --- | --- | --- |
| **Stage 0** | 无代码改动 | 锁定同机 `output-0-baseline` 与 Criterion `baseline` | 建立零噪声对比锚点 |
| **Stage 1** | **Commit 1**（可内分 `1A~1D` 4 个子提交） | 全量 Rust/JS 测试通过；静态尺寸断言 `16 B / 128 B / 8 B / 32 B / 24 B / 16 B` 成立；记录全部 `POC-UNSAFE` 点 | 全图 `ModuleGraphData` 彻底扁平化（`NormalModule` `424 B → 128 B`、`Connection` `48 B → 32 B`、退役 `rollback/*` 与 `MGM` `OverlayMap` 全图深拷贝、缓存 `restore` 零废分配）、CSR + `16 B ModuleMeta` 局部性收益 |
| **Stage 2** | **Commit 2** + **Bench Gate 1** | 对比 `baseline`：`build_module_graph`、`walltime`（`threejs-10x-dev`）、`ecosystem-benchmark` 各 `*_development-mode` 及 HMR | `make` 多核扩展性彻底打开，消除 `TaskLoop` 单写者串行墙、80%+ 重复依赖边模块构造，且模块/边/依赖/结果全部对位无锁直写 `ConcurrentArena` 零收尾搬运 |
| **Stage 3** | **Commit 3** + **Bench Gate 2** | 同时对比 `Stage 2` 与 `baseline`：`walltime`（`threejs-10x-prod`）、18 个 Seal Stage 微基准、`ecosystem-benchmark` 各 `*_production-mode` | Seal 20 个 Pass 消除 `HashMap` 串行归并墙与 `ExportsInfo` 克隆搬运，同时确立分配器三方案对比的 **方案 A（常规 `2^k` `mimalloc`）基线** |
| **Stage 4A** | **Commit 4A** + **Bench Gate 3A**（一期选型对比） | 对比 `Stage 3 (方案 A)`：验证 `128 KiB - 128 B` `mimalloc` 页头补偿段（方案 B）的真实耗时与峰值 RSS 收益 | **一期二选一决策点**：有明确收益则上一期，没收益则不做 `-128 B` 补偿直接保留方案 A |
| **Stage 4B** | **Commit 4B** + **Bench Gate 3B**（终极方案摸高） | 同时对比 `Stage 4A` 与 `Stage 3`：单块连续 `mmap(MAP_NORESERVE)` 直通 OS 整页的一级平坦基址耗时与 RSS | **终极方案上限探底**（短期因跨平台开发成本一期先不上，仅看上限供后续排期参考） |

---

## 八、PoC 最终结论输出模板（必须包含 `unsafe` 绕过清单）

PoC 跑完 Stage 3 Bench 后，最终输出的总结报告必须固定包含以下 **3 个部分**：

1. **分阶段性能与内存实测对比表（含分配后端三方案横向对比）**：
   - 仓内 CI Benchmark（`walltime` `threejs-10x` + `benches` 各单阶段 + `module_graph_rebuild_memory`）：`Baseline` vs `Stage 2 (Make 并发)` vs `Stage 3 (方案 A: 常规 2^k mimalloc)` vs `Stage 4A (方案 B: -128 B 页头补偿 mimalloc 段)` vs `Stage 4B (方案 C: 单次 mmap 平坦虚拟内存)`；
   - `~/projects/rspack-ecosystem-benchmark`（`10000` / `arco-pro` / `rome` 的 dev、prod、hmr 耗时与峰值 RSS）：`Baseline` vs `Stage 2` vs `Stage 3 (方案 A)` vs `Stage 4A (方案 B)` vs `Stage 4B (方案 C)`。
2. **全量 `POC-UNSAFE` 绕过问题与正式化收敛清单**（由 `rg -n "POC-UNSAFE" crates/` 自动扫描核对，零遗漏）：

   | 编号 | 代码位置 (`file:line`) | 用 `unsafe` 绕过的具体问题 | PoC 依赖的物理安全前提 | 正式合入 `main` 时的 Safe 收敛方案与工作量评估 |
   | --- | --- | --- | --- | --- |
   | `U01` | 例：`rspack_binding_api/src/module.rs` | N-API `ModuleHandle` 暂用定址裸指针直指 `(Module, ModuleBuildResult)`，绕过重构双态 `ModuleBindingGuard` | `Box<Segment>` 定址永不搬迁，测试期内无插件跨 `cutout` 悬垂读 | 补齐 `ModuleBindingGuard::{Owned, ReadOnly}`（持 `Weak` + `seg_generation`） |
   | `U02` | 例：`Async Hook / Plugin 桥接处` | 局部 `transmute` 擦除 `ModuleView<'a>` 生命周期，绕过 `'a` 向顶层 Hook Trait 级联传染 | 调用窗口内 `ModuleGraphData` 处于冻结只读存活态 | 调整对应 Hook Trait GAT / 生命周期参数或传 `(ModuleIdx, &ModuleGraph)` |
   | `U03` | 例：`Seal 分桶并行写` | 按 `seg_id` 分桶后用 `SyncPtr` 原地并行 `&mut` 写，绕过手写安全借用分割迭代器 | 分桶算法严格保证每个 `seg_id` 仅分配给唯一 Rayon 任务 | 在 `ConcurrentArena` 上封装 30 行安全的 `par_visit_buckets_mut` API |

3. **架构收益归因与正式排期建议**：明确哪些改动贡献了最大收益（可立即拆独立小 PR 先上 `main`），哪些 `POC-UNSAFE` 收敛成本最低/最高。
