# 二期规划方案：`Dependency` 静态读缓存去全局 ID + `ChunkGraph / BlockIdx` 全量扁平化

> 本文档为一期 **[module-static-enum-build-result-table-plan.md](./module-static-enum-build-result-table-plan.md)** 与 **[module-static-enum-poc-plan.md](./module-static-enum-poc-plan.md)** 完成后的**二期独立演进规划（Phase 2）**，包含两条正交可独立推进的深水区扁平化主线：
>
> - **二期主线 A（`Dependency` 静态读缓存与脱缓存 ID）**：**保留 `Arc<dyn Dependency>`（零拆解 77 个依赖结构体）**，将 `DependencyId` 彻底移出持久化缓存（缓存内改用模块局部 `LocalDepIdx(u32)`，消灭 SWC 解析期百万次全局 `SeqCst` 原子争用），在入图与 `cache restore` 时通过 `TlsCursor` 批量连续分配 `DependencyIdx = ArenaIdx<DependencyNode>`，并在 `ConcurrentArena` 中建立 **`64 B` 单缓存行静态读缓存（Read Cache）**，消除 80%+ 热路径对 `Arc<dyn Dependency>` 的胖指针解引用与 vtable 虚调用。
> - **二期主线 B（`ChunkGraph`、`ChunkGroup` 与 `AsyncDependenciesBlock` 全量扁平化）**：废除 `ChunkUkey / ChunkGroupUkey` 的进程全局静态 `AtomicU32`，升级为编译内 `0..C` 稠密 `ChunkIdx / ChunkGroupIdx`（将 6 张核心 `FxHashMap` 拍平为连续数组并解锁 `ChunkBitSet`）；将 `ChunkGraph`（Module ↔ Chunk 二部图）双端从字符串哈希表改造为 `ModuleIdx` 平坦数组 + 自适应 `ChunkModuleSet (SmallVec / ModuleBitSet)` + 冻结 `ordered_modules`；合并消除 `ChunkGroup` 上 `2 × G` 张 `IdentifierMap`；并将 `AsyncDependenciesBlock` 切入 `BlockIdx` 彻底堵住动态 `import()` 长字符串全局 `Ustr` 驻留泄漏。

---

## 一、核心设计动机与破局思路

### 1.1 现状 `Dependency` 的三大痛点
1. **SWC 多核解析期的百万级全局单点 `SeqCst` 原子争用**：
   - 2 万模块项目通常产出 **50 万 ~ 150 万个 `Dependency`**（一句 `import { a, b, c }` 即产出 1 个 `SideEffect` + 3 个 `Specifier`）；
   - 现状每次 `Dependency::new()` 都调用 `DependencyId::new()` → [crates/rspack_tasks/src/lib.rs:37-40](../../crates/rspack_tasks/src/lib.rs#L37-L40) 的 `dependenc_id_generator.fetch_add(1, Ordering::SeqCst)`，16 个解析线程高频争抢同一条缓存行。
2. **`DependencyId` 进持久化缓存导致 ID 空间跨代无限膨胀、阻碍 Portable Cache**：
   - 现状每个 `Dependency` 把全局 `DependencyId(u32)` 原样序列化进 `ModuleBuildResult` 落盘，迫使 [compiler/mod.rs:36-38,244-289](../../crates/rspack_core/src/compiler/mod.rs#L36-L38) 持久化 `Meta::max_dependency_id` 在热启动时继续往上累加；多代增量后 ID 空间越来越稀疏，且绑定了单机历史构建状态。
3. **热路径为读几个 1 B 静态枚举反复追 `Arc<dyn Dependency>` 胖指针 + vtable 虚调用**：
   - `factorize`、`set_resolved_module`、`CodeSplitter`、HMR、`Stats` 高频调用 `dep.category()`、`dep.dependency_type()`、`dep.could_affect_referencing_module()`、`dep.get_phase()`、`dep.lazy_role()`、`as_module_dependency().request()` / `weak()` / `get_optional()`，每次都要跨堆追逐不同大小档位的具体依赖结构体并走虚表间接跳转。

### 1.2 为什么「保留 `Arc<dyn Dependency>` + Arena 静态读缓存」是最优解？
全仓共有 **77 个 `impl Dependency`**（横跨 `javascript`、`css`、`mf`、`rsc`、`hmr`、`wasm` 等十余个 crate）。若强行把 77 个结构体逐一拆成 `Header + Box<dyn Payload>`，机械改造极大且破坏 `Arc<ModuleBuildResult>` 内存缓存零拷贝共享。

直接采用**「`Arc<dyn Dependency>` 原样保留作冷载荷 + `ConcurrentArena` 存 `64 B` 静态读缓存节点 `DependencyNode`」**可同时拿到全部收益：
1. **77 个 `Dependency` 结构体无需拆解**，内存缓存与持久化缓存照旧零拷贝共享/序列化 `Arc<dyn Dependency>`；
2. **`DependencyId` 彻底退出 `Dependency` 与缓存**：单模块解析与缓存内仅用 `0..K` 的局部序号 `LocalDepIdx(u32)`（0 原子争用）；
3. **入图 / `cache restore` 时批量连续占槽 + 热缓存一次性投影**：模块构建完成或缓存恢复命中时，在当前线程 `TlsCursor` 上一次性连续划走 `K` 个 `DependencyIdx`，扫一遍 `Arc<dyn Dependency>` 把高频静态属性投影进连续的 `64 B` `DependencyNode` 槽位——此后 80%+ 图遍历只读 `ConcurrentArena` 中的连续 `64 B` 缓存行，**0 堆追逐、0 vtable**；仅 `get_exports` / `get_referenced_exports` / `render` 等特定算法按需访问同槽位持有的 `raw: Arc<dyn Dependency>`。

---

## 二、核心数据结构与内存布局

### 2.1 双层 ID 解耦：`LocalDepIdx`（缓存层） vs `DependencyIdx`（图 Arena 层）

```rust
/// 1. 模块内局部依赖下标（0..K，仅在单模块 parse 与 ModuleBuildResult 缓存内部使用）：
///    单文件 Parser 用普通栈上 u32 顺序递增生成，0 原子指令、100% 跨机器可移植（Portable Cache 友好）
#[cacheable(hashable)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LocalDepIdx(pub u32);

/// 2. 图全局依赖 Arena 句柄（绝不进持久化缓存，入图或 cache restore 时由 TlsCursor 批量连续分配）：
///    依赖总数约为模块数的 25~50 倍（20 万模块超大仓可达 800 万~1200 万依赖），
///    故将段长设为 DEP_SEG_LEN = 4096 (12 bit offset + 12 bit seg_id = 1,677 万上限)！
pub const DEP_SEG_SHIFT: u32 = 12;
pub const DEP_SEG_LEN: usize = 1 << DEP_SEG_SHIFT; // 4096 槽/段 (单段 4096 * 64 B = 256 KB)

impl ArenaItem for DependencyNode {
  const SEG_SHIFT: u32 = DEP_SEG_SHIFT; // 12
  const SEG_BITS: u32 = ARENA_SEG_BITS; // 12 -> 最高支持 16,777,216 个活跃依赖
}

pub type DependencyIdx = ArenaIdx<DependencyNode>; // Option<DependencyIdx> == 4 B
```

```text
DependencyIdx = ArenaIdx<DependencyNode> (DEP_SEG_SHIFT = 12, 4096 槽/段, 上限 1677 万):
  31        30             29..24       23..12        11..0
  +---------+--------------+------------+-------------+----------+
  | is_seal | valid (= 1)  |  reserved  |   seg_id    |  offset  |
  |  1 bit  | 1b (保非零)   |   6 bit    |   12 bit    |  12 bit  |
  +---------+--------------+------------+-------------+----------+
```

---

### 2.2 `64 B` 单缓存行静态读缓存节点：`DependencyNode`

将原 `dep_nodes`（`dependencies` + `parents`）、`dep_to_conn` 以及 `Arc<dyn Dependency>` 的全部高频只读属性合并为单颗严格对齐 64 B 硬件缓存行的 `DependencyNode`（单段 `4096 × 64 B = 256 KB` 整页，`offset << 6` 单指令移位寻址）：

```rust
/// ConcurrentArena<DependencyIdx, DependencyNode, DEP_SEG_LEN> 槽位结构：
/// size_of::<DependencyNode>() == size_of::<Option<DependencyNode>>() == 64 B（借 Arc NonNull niche）
#[repr(align(64))]
pub struct DependencyNode {
  // --- 1. 原始动态依赖共享句柄（与 ModuleBuildCache 零拷贝共享同一个 Arc<dyn Dependency>） ---
  pub raw: DependencyRef,                                     //  0..16 (16 B 胖指针，仅特定语义/CodeGen 方法解引用)

  // --- 2. 图拓扑与父子关联（直接吸收原 dependencies / parents / dep_to_conn 三张表） ---
  pub parent_block: Option<AsyncDependenciesBlockIdentifier>, // 16..24 ( 8 B, Ustr NonNull niche)
  pub request: Option<Atom>,                                  // 24..32 ( 8 B, ModuleDependency::request 预提取，factorize 免追指针)
  pub parent_module_idx: Option<ModuleIdx>,                   // 32..36 ( 4 B, NonZeroU32 niche)
  pub connection_idx: Option<ConnectionIdx>,                  // 36..40 ( 4 B, factorize 连边后原地填入)
  pub index_in_block: u32,                                    // 40..44 ( 4 B)
  pub local_idx: LocalDepIdx,                                 // 44..48 ( 4 B, 对应父模块 all_dependencies[local_idx])

  // --- 3. 从 Arc<dyn Dependency> 一次性投影的静态读缓存（Read Cache，消灭 80%+ 热路径虚调用） ---
  pub source_order: i32,                                      // 48..52 ( 4 B, None 记为 i32::MAX)
  pub flags: DependencyStaticFlags,                           // 52..54 ( 2 B 位掩码，见下)
  pub dependency_type: DependencyType,                        // 54..56 ( 2 B, 含 ContextElement(ContextTypePrefix))
  pub category: DependencyCategory,                           // 56..57 ( 1 B, Esm / CommonJS / Url / Css / Worker ...)
  pub affect_type: AffectType,                                // 57..58 ( 1 B, True / False / Transitive)
  pub phase: ImportPhase,                                     // 58..59 ( 1 B, Evaluation / Source / Defer)
  // 59..64: 剩余 5 B 免费对齐余量（整颗精确 64 B = 1 条硬件 Cache Line！）
}

bitflags::bitflags! {
  #[derive(Debug, Clone, Copy, PartialEq, Eq)]
  pub struct DependencyStaticFlags: u16 {
    const IS_MODULE_DEP          = 1 << 0; // as_module_dependency().is_some()
    const IS_CONTEXT_DEP         = 1 << 1; // as_context_dependency().is_some()
    const HAS_CODEGEN            = 1 << 2; // as_dependency_code_generation().is_some()
    const HAS_CONDITION          = 1 << 3; // module_dep.get_condition().is_some()
    const WEAK                   = 1 << 4; // module_dep.weak()
    const OPTIONAL               = 1 << 5; // module_dep.get_optional()
    const LAZY_ROLE_MODULE       = 1 << 6; // LazyRole::Module
    const LAZY_ROLE_PROXY        = 1 << 7; // LazyRole::Proxy
    const SKIP_ASYNC_ENTRYPOINTS = 1 << 8; // dep.skip_async_entrypoints()
    const FORWARDS_THIS_FREE     = 1 << 9; // dep.forwards_this_free()
    const IS_EXECUTOR_RESULT     = 1 << 10;// dep.is_module_executor_result()
  }
}
```

### 2.3 16 B 寄存器视图 `DependencyView<'a>` 与 `TlsCursor` 批量连续占槽

1. **`TlsCursor` 扩展 `dependency: DomainCursor` 并支持 `alloc_batch(k)`**：
   - 在 [make-parallel-architecture.md](./make-parallel-architecture.md) 的 `SessionCursor` 中新增第 3 个域游标 `dependency: DomainCursor`（`DEP_SEG_LEN = 4096`）；
   - 当模块拥有 `K` 个依赖入图时：若当前段剩余空间 `4096 - next_off >= K`（99% 命中），**单条 `next_off += K` 一次性划出物理连续的 `K` 个 `DependencyIdx`**，使同一模块的所有 `DependencyNode` 在 64 KB/256 KB 物理页内紧挨排布，遍历模块出边时触发完美的硬件顺序预取（Hardware Prefetcher）！
2. **热读走缓存、冷读透传 `raw` 的 `DependencyView<'a>`**：
   ```rust
   #[derive(Clone, Copy)]
   pub struct DependencyView<'a> {
     pub idx: DependencyIdx,
     pub node: &'a DependencyNode,
   }
   ```
   - `.id()`、`.category()`、`.dependency_type()`、`.could_affect_referencing_module()`、`.get_phase()`、`.request()`、`.weak()`、`.get_optional()`、`.lazy_role()`、`.source_order()`、`.parent_module_idx()`、`.connection_idx()` **全部直读 `self.node` 的 64 B 缓存行（0 追指针、0 vtable）**；
   - `.get_exports()`、`.get_referenced_exports()`、`.get_diagnostics()`、`.update_hash()`、`DependencyTemplate::render()` 按需访问 `self.node.raw` 并显式传入 `self.idx`（或 `self`）。

---

## 三、全仓 `DependencyId` 脱缓存审计与精确改造清单

经全仓源码扫描，将 `DependencyId` 从 `Arc<dyn Dependency>` 与 `ModuleBuildResult` 剥离只需处理以下两类确定位置：

### 3.1 `ModuleBuildResult` 内部 6 处交叉引用 → 全部改为模块内相对 `LocalDepIdx(u32)`

这 6 处引用 **100% 指向同一模块自身内部的依赖**，入图后通过 `module_nodes[module_idx].all_dependencies[local_idx.0 as usize]` 即可 **`O(1)` 换算为图全局 `DependencyIdx`**：

| # | 位置 | 现状类型 | 二期改造后类型 |
| --- | --- | --- | --- |
| 1 | [module.rs:112](../../crates/rspack_core/src/module.rs#L112) `ModuleBuildResult::code_generation_dependencies` | `Vec<DependencyId>` | `Vec<LocalDepIdx>` |
| 2 | [module.rs:490](../../crates/rspack_core/src/module.rs#L490) `BuildInfo::all_star_exports` | `Vec<DependencyId>` | `Vec<LocalDepIdx>` |
| 3 | [module.rs:341-342](../../crates/rspack_core/src/module.rs#L341-L342) `CssExports` / `CssLocalNames` | `Map<SmolStr, DependencyId>` | `Map<SmolStr, LocalDepIdx>` |
| 4 | [icss_symbol.rs:39](../../crates/rspack_plugin_css/src/dependency/icss_symbol.rs#L39) & [icss_export.rs:20-79](../../crates/rspack_plugin_css/src/dependency/icss_export.rs#L20-L79) | `target: DependencyId` / `composes: Vec<DependencyId>` | `LocalDepIdx` / `Vec<LocalDepIdx>` |
| 5 | [esm_accept_dependency.rs:14](../../crates/rspack_plugin_javascript/src/dependency/hmr/esm_accept_dependency.rs#L14) `ESMHotAcceptDependency` | `dependency_ids: Vec<DependencyId>` | `Vec<LocalDepIdx>` |
| 6 | [branch_guard.rs:56](../../crates/rspack_plugin_javascript/src/dependency/branch_guard.rs#L56) `DependencyBranchGuard` | `DependencyId` | `LocalDepIdx` |

- 同步删除 [crates/rspack_tasks/src/lib.rs:20,37-50](../../crates/rspack_tasks/src/lib.rs#L37-L50) 的 `dependenc_id_generator: AtomicU32` 与 [crates/rspack_core/src/compiler/mod.rs:36-38,244-289](../../crates/rspack_core/src/compiler/mod.rs#L36-L38) 的持久化 `Meta::max_dependency_id`。

### 3.2 77 个 `impl Dependency` 中的 `self.id` 清理（62 个直接删，仅 15 个改由方法签名传入 `DependencyIdx`）

- **62 个依赖实现**：全结构体除 `fn id(&self) -> &DependencyId { &self.id }` 外 **0 处读取 `self.id`**——从 `trait Dependency` 移除 `fn id(&self)` 后，直接删掉这 62 个结构体上的 `id: DependencyId` 字段（每 100 万个依赖直接省下 **4~8 MB** 堆内存，且使 `Arc<dyn Dependency>` 成为 100% 纯不可变 AST 产物，主编译与 `ModuleExecutor` 并发共享同一份 `MemoryCache` 条目也绝对安全！）；
- **仅有的 15 个在方法内部通过 `self.id` 反查 `ModuleGraph` 的依赖**（`ESMImportSpecifier`、`ESMExportImportedSpecifier`、`ESMImportSideEffect`、`Import`、`ImportEager`、`ImportWeak`、`Provide`、`CommonJsRequire`、`CommonJsFullRequire`、`CommonJsExportRequire`、`CommonJsSelfReference`、`CommonJsExports`、`ContextElement`、`CssUrl`、`CssIcssImport`、`CssIcssExport`）：
  - 为 `Dependency::{get_exports, get_referenced_exports, get_diagnostics, get_module_evaluation_side_effects_state}`、`ModuleDependency::get_condition`、`DependencyCodeGeneration::update_hash`、`DependencyTemplate::render` 增加 `dep_idx: DependencyIdx`（或 `DependencyView<'_>`）入参；
  - 更进一步：它们内部原本反查最多的 `mg.get_parent_module(&self.id)` 与 `mg.connection_by_dependency_id(&self.id)`，现在直接就在入参 `dep_view.node.parent_module_idx` 和 `dep_view.node.connection_idx` 里，**连查表都省了**！

---

## 四、全生命周期执行流程（冷构建 vs 持久化缓存 `restore`）

```text
1. Parse 阶段（冷构建未命中缓存）：
   单文件 SWC / CSS Parser 维护栈变量 `local_seq: u32 = 0`
     ─▶ 构造各 `Arc<dyn Dependency>`（无全局原子调用、不含全局 ID）
     ─▶ 模块内交叉引用记 `LocalDepIdx(0..K)`
     ─▶ 产出 `Arc<ModuleBuildResult>`（可随时原样序列化落盘，100% Portable）

2. 入图投影阶段（冷构建 `build()` 完成，或 `ModuleBuildCache::restore()` 命中！）：
   当前线程 `MakeJob` 拿到 `Arc<ModuleBuildResult>`（内含 `K` 个依赖）
     ─▶ 调用 `TlsCursor.dependency` 在 `graph.dep_nodes` 批量连续领走 `K` 个 `DependencyIdx`
     ─▶ 趁 `Arc<dyn Dependency>` 热在缓存，单遍提取静态属性 + `Arc::clone` 填入 64 B `DependencyNode`
     ─▶ 生成 `all_dependencies: Box<[DependencyIdx]>`（即该模块的 `LocalDepIdx -> DependencyIdx` 映射表）
     ─▶ 对 `flags.contains(IS_MODULE_DEP | IS_CONTEXT_DEP)` 的依赖直读 `node.request` 派发子任务；
        子任务解析出目标 `ModuleIdx` 后，分配 `ConnectionIdx` 并原地回填 `dep_nodes[dep_idx].connection_idx`！

3. Watch `cutout` 增量删除：
   `revoke_module(module_idx)` 遍历 `module_nodes[module_idx].all_dependencies`：
     ─▶ 将每个 `dep_idx` 在 `dep_nodes` / `dep_conditions` 置 `None`，递减 `dep_alloc.seg_live[seg_id]`
     ─▶ 同一模块的 `K` 个依赖当初是连续占槽的，删除模块时极易整段归零，立即释放 256 KB 整段归还 `empty_segs`！
```

---

## 五、二期主线 B：`ChunkGraph`、`ChunkGroup` 与 `AsyncDependenciesBlock` 全量扁平化

在一期完成 `ModuleGraphData` 的 `ModuleIdx` 扁平化后，Seal 中后段最大的剩余哈希表开销集中在 `BuildChunkGraphArtifact`（[chunk_graph/mod.rs](../../crates/rspack_core/src/chunk_graph/mod.rs)、[chunk_graph_module.rs](../../crates/rspack_core/src/chunk_graph/chunk_graph_module.rs)、[chunk_graph_chunk.rs](../../crates/rspack_core/src/chunk_graph/chunk_graph_chunk.rs)、[ukey.rs](../../crates/rspack_core/src/ukey.rs)、[chunk_group.rs](../../crates/rspack_core/src/chunk_group.rs)）。本主线将其全面接入 `ArenaIdx` 与位图体系：

### 5.1 `ChunkIdx` / `ChunkGroupIdx` 编译内 `0..C` 稠密化（淘汰进程全局静态 `AtomicU32`）

- **现状痛点**：[ukey.rs:5,35](../../crates/rspack_core/src/ukey.rs#L5) 使用进程级 `static NEXT_CHUNK_UKEY: AtomicU32` 与 `NEXT_CHUNK_GROUP_UKEY` 全局递增发号。虽然它们从不进持久化缓存，但跨多轮 Watch rebuild 或多 Compiler 会无限向上累加变稀疏，迫使全仓 **6 张核心表**全部只能用 `FxHashMap`：
  - `ChunkByUkey`（[lib.rs:332](../../crates/rspack_core/src/lib.rs#L332)）与 `ChunkGroupByUkey`（[lib.rs:440](../../crates/rspack_core/src/lib.rs#L440)）
  - `ChunkGraph::chunk_graph_chunk_by_chunk_ukey`（[chunk_graph/mod.rs:20](../../crates/rspack_core/src/chunk_graph/mod.rs#L20)）
  - `Compilation` 上的 `cgc_runtime_requirements_artifact`、`chunk_hashes_artifact`、`chunk_render_artifact`
- **改造设计**：
  1. 改为每轮 `Compilation`（`BuildChunkGraphArtifact`）内从 `0` 开始分配的 **`ChunkIdx = ArenaIdx<Chunk>`** 与 **`ChunkGroupIdx = ArenaIdx<ChunkGroup>`**（`Option == 4 B`，回收空槽走空闲栈）；
  2. 上述 **6 张 `FxHashMap` 全部升级为连续 `Vec<Option<T>>` 平坦数组**（`O(1)` 下标直取、0 哈希，且 `Chunk` 与 `ChunkGraphChunk` 直接同下标对位，消除每次查 Chunk 连查两张 `FxHashMap`）；
  3. 单次编译 Chunk 数通常仅 `10 ~ 2000` 个，直接解锁紧凑的 **`ChunkBitSet`**（2000 个 Chunk 仅 `256 B` = 4 条 Cache Line）！

### 5.2 `ChunkGraph`（Module ↔ Chunk 二部图）双端去字符串哈希表与集合位图化

`ChunkGraph` 在 `SplitChunks`、`MergeDuplicateChunks`、`RemoveEmptyChunks`、`ModuleConcatenation`、`CodeGeneration`、`RuntimeRequirements`、`CreateHash` 中被查询数百万次：

1. **Module → Chunks 端（`ChunkGraphModule`）**：
   - 将 `chunk_graph_module_by_module_identifier: IdentifierMap<ChunkGraphModule>`（[chunk_graph/mod.rs:19](../../crates/rspack_core/src/chunk_graph/mod.rs#L19)）替换为按 **`ModuleIdx::slot_index()` 对位索引的平坦数组 / `ConcurrentArena`**；
   - 将 `ChunkGraphModule::chunks: SsoHashSet<ChunkUkey>`（[chunk_graph_module.rs:109](../../crates/rspack_core/src/chunk_graph/chunk_graph_module.rs#L109)，占 40 B）替换为有序 `SmallVec<[ChunkIdx; 4]>`（高频共享基础模块如 `react` 超阈值自动升级 `ChunkBitSet`），使整颗 `ChunkGraphModule`（含 `extras: Option<Box<ChunkGraphModuleExtras>>`）压至 **`32 B`（半条 Cache Line）**。
2. **Chunk → Modules 端（`ChunkGraphChunk`）**：
   - **现状痛点**：[chunk_graph_chunk.rs:85-93](../../crates/rspack_core/src/chunk_graph/chunk_graph_chunk.rs#L85-L93) 为**每一个 Chunk** 单独维护一张 `modules: IdentifierSet`（500 个 Chunk 即 500 张字符串 `HashSet`）与一张 `entry_modules: IdentifierLinkedMap`；
   - **自适应双态 `ChunkModuleSet`**：
     ```rust
     pub enum ChunkModuleSet {
       /// 小异步 Chunk（<= 32 模块）：有序紧凑内联/小数组，零位图冗余
       Small(SmallVec<[ModuleIdx; 8]>),
       /// 大入口 / Vendor Chunk（> 32 模块）：2 万模块仅占 2.5 KB！
       BitSet(ModuleBitSet),
     }
     ```
   - `entry_modules` 替换为 `SmallVec<[(ModuleIdx, ChunkGroupIdx); 2]>`（99% Chunk 仅 0~1 个入口模块，省去每 Chunk 一张 `LinkedHashMap`），`source_types_by_module` 替换为 `FxHashMap<ModuleIdx, SourceTypeBits(u16)>`；
   - **三大算法级加速**：
     - **`is_module_in_chunk(module_idx, chunk_idx)`**：从两次哈希查表降至 **1 次数组索引 + 1 条位测试（`< 1 ns`）**；
     - **`MergeDuplicateChunks` 与 `SplitChunks` 批量集合运算**：判断两 Chunk 模块集合相等/子集、或从原父 Chunk 批量剥离被拆分的公共模块集（`parent.modules &= !split_modules`），从逐个 `HashSet` 循环增删升级为 **`u64` 按位批处理**；
     - **一次排序多阶段共享 `ordered_modules: Option<Box<[ModuleIdx]>>`**：在 `OptimizeChunkModules` 与 `ModuleIds` 定型后，按每个 Chunk 并行一次性生成排好序的连续模块切片，后续 `RuntimeRequirements`、`CreateHash`、`CreateChunkAssets` 直接遍历该切片，彻底消除多阶段重复 `.collect::<Vec<_>>()` + 排序。

### 5.3 消除 `ChunkGroup` 身上的 `2 × G` 张 `IdentifierMap`

- **现状痛点**：[chunk_group.rs:33-34](../../crates/rspack_core/src/chunk_group.rs#L33-L34) 在每个 `ChunkGroup` 上分别维护 `module_pre_order_indices: IdentifierMap<u32>` 与 `module_post_order_indices: IdentifierMap<u32>`（300 个动态 `import()` 即 **600 张字符串哈希表**），外加 [build_chunk_graph_artifact.rs:28](../../crates/rspack_core/src/artifacts/build_chunk_graph_artifact.rs#L28) 的 `module_idx: IdentifierMap<(u32, u32)>`；
- **改造设计**：两表合一并切入 `ModuleIdx` 键（`FxHashMap<ModuleIdx, (u32, u32)>`，大入口 `ChunkGroup` 与 `BuildChunkGraphArtifact::module_idx` 直接用按 `ModuleIdx::slot_index()` 索引的紧凑数组），哈希表数量减半、彻底消除 `CodeSplitter` 写入与 CSS 模块排序时的字符串哈希。

### 5.4 `AsyncDependenciesBlock` 切入 `LocalBlockIdx` + `BlockIdx`（根治 Watch 行列号 `Ustr` 泄漏）

- **现状痛点**：每个动态 `import('./foo')` 都会在 [dependencies_block.rs:189-215](../../crates/rspack_core/src/dependencies_block.rs#L189-L215) 把父模块 ID、子请求和源码位置 `|loc=12:4-12:25` 拼成 ~200 B 长字符串并驻留进全局永不释放的 `Ustr` 池，用作 `ModuleGraph::blocks` 与 `ChunkGraph::{block_to_chunk_group_ukey, block_loading_chunks}` 的键——**Watch 模式下用户每次换行导致 `loc` 行号变化，都会向全局 `Ustr` 池永久泄漏新字符串**！
- **改造设计**：
  1. 与 `LocalDepIdx` 完全对称：单模块 `ModuleBuildResult` 缓存内用 `LocalBlockIdx(u32)`（0 字符串拼接、0 `Ustr` 驻留），入图时在 `ModuleGraphData::blocks: ConcurrentArena<BlockIdx, AsyncDependenciesBlockRef, BLOCK_SEG_LEN>` 分配 4 B **`BlockIdx = ArenaIdx<AsyncDependenciesBlock>`**；
  2. `ChunkGraph::block_to_chunk_group_ukey` 与 `block_loading_chunks` 同步拍平为按 `BlockIdx::slot_index()` 索引的 `Vec<Option<ChunkGroupIdx>>` 与 `Vec<Option<SmallVec<[ChunkIdx; 2]>>>`；
  3. 联动收益：上文 `2.2` 节 `DependencyNode::parent_block` 也从 `8 B`（`Option<AsyncDependenciesBlockIdentifier>`）进一步缩至 **`4 B`（`Option<BlockIdx>`）**！

---

## 六、二期分步实施顺序（主线 A 与主线 B 正交可独立推进）

### 主线 A：`Dependency` 静态读缓存与脱缓存 ID（Step 2A-1 ~ 2A-4）
1. **Step 2A-1（`DependencyNode` `64 B` 读缓存先行，不动缓存格式）**：在 `ModuleGraphData::dep_nodes` 落地 `64 B` `DependencyNode` 静态属性投影与 `DependencyView<'a>`，将热路径虚调用切到读缓存；
2. **Step 2A-2（`LocalDepIdx` 替换 6 处模块内交叉引用）**：将 `code_generation_dependencies`、`all_star_exports`、CSS ICSS、HMR Accept、`BranchGuard` 切换为 `LocalDepIdx(u32)` + `all_dependencies[local_idx]` 映射；
3. **Step 2A-3（15 个依赖方法签名注入 `DependencyView` 并删 `Dependency::id(&self)`）**：移除全部 77 个依赖结构体的 `id: DependencyId` 字段，彻底删除 `CompilerContext::dependenc_id_generator` 与 `Meta::max_dependency_id`；
4. **Step 2A-4（切入 `TlsCursor.dependency` 批量连续分配 `DependencyIdx` + Benchmark 验收）**：用 `rspack-ecosystem-benchmark` 与 `build_module_graph` / `persistent_cache_restore` 量化消除百万次 `SeqCst` 原子争用与依赖虚调用的净收益。

### 主线 B：`ChunkGraph / ChunkGroup / BlockIdx` 扁平化（Step 2B-1 ~ 2B-3）
1. **Step 2B-1（`ChunkIdx / ChunkGroupIdx` 编译内稠密化）**：改造 `ukey.rs`、`ChunkByUkey`、`ChunkGroupByUkey`、`ChunkGraph::chunk_graph_chunk_by_chunk_ukey` 及 `cgc_* / chunk_*` Artifact 为连续数组；
2. **Step 2B-2（`ChunkGraph` 双端拍平 + `ChunkModuleSet` 位图化 + `ChunkGroup` 合并）**：将 `ChunkGraphModule` 对齐 `ModuleIdx`，`ChunkGraphChunk` 切入 `ChunkModuleSet` + `ordered_modules`，加速 `SplitChunks` / `MergeDuplicateChunks` / `CreateHash` / `CreateChunkAssets`；
3. **Step 2B-3（`BlockIdx` 替换 `AsyncDependenciesBlockIdentifier`）**：消除动态 `import()` 长字符串拼接与 Watch `Ustr` 驻留增长，拍平 `block_to_chunk_group_ukey` 与 `block_loading_chunks`。
