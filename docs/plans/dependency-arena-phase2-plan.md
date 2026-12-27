# 二期架构方案：保留 `Arc<dyn Dependency>` + `ConcurrentArena` 静态读缓存 + `DependencyId` 退出缓存

> 本文档为一期 **[module-static-enum-build-result-table-plan.md](./module-static-enum-build-result-table-plan.md)** 与 **[module-static-enum-poc-plan.md](./module-static-enum-poc-plan.md)** 完成后的**二期独立演进方案（Phase 2）**。
>
> **一、二期边界划分**：
> - **一期（当前三阶段 PoC）**：完全不动全仓 77 个 `Dependency` 结构体与 `ModuleBuildResult` 缓存序列化格式，仅在 `ModuleGraphData` 侧用 `ConcurrentArena` 承载模块、连接与按现成 `DependencyId` 对位索引的依赖表，确保以最小变量验证 Module + Make + Seal 并发收益；
> - **二期（本方案）**：**保留 `Arc<dyn Dependency>`（零拆解 77 个依赖结构体）**，将 `DependencyId` 彻底移出持久化缓存（缓存内改用模块局部相对下标 `LocalDepIdx(u32)`，消灭 SWC 解析期百万次全局 `SeqCst` 原子争用），在入图与 `cache restore` 时通过 `TlsCursor` 批量连续分配 `DependencyIdx = ArenaIdx<DependencyNode>`，并在 `ConcurrentArena` 中建立 **`64 B` 单缓存行静态读缓存（Read Cache）**，消除 80%+ 热路径对 `Arc<dyn Dependency>` 的胖指针解引用与 vtable 虚调用。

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

## 五、分步实施顺序（二期内部 4 小步）

1. **Step 2A（`DependencyNode` 读缓存先行，不动缓存格式）**：先在 `ModuleGraphData::dep_nodes` 中落好 `64 B` `DependencyNode` 静态属性投影与 `DependencyView<'a>`，将热路径虚调用切到读缓存；
2. **Step 2B（`LocalDepIdx` 替换 6 处模块内交叉引用）**：将 `code_generation_dependencies`、`all_star_exports`、CSS ICSS、HMR Accept、`BranchGuard` 切换为 `LocalDepIdx(u32)` + `all_dependencies[local_idx]` 映射；
3. **Step 2C（15 个依赖方法签名注入 `DependencyIdx` / `DependencyView` 并删 `Dependency::id(&self)`）**：移除全部 77 个依赖结构体的 `id: DependencyId` 字段，彻底删除 `CompilerContext::dependenc_id_generator` 与 `Meta::max_dependency_id`；
4. **Step 2D（切入 `TlsCursor.dependency` 批量连续分配 `DependencyIdx` + Benchmark 验收）**：利用 `rspack-ecosystem-benchmark` 与 `build_module_graph` / `persistent_cache_restore` 量化消除百万次 `SeqCst` 原子争用与依赖虚调用的净收益。
