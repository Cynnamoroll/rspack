# 终态架构设计：通用 `ArenaIdx<T>` + `ConcurrentArena` 全面重塑 `ModuleGraphData`（静态 `struct Module` + `build_results` 独立拆表）

> 本文档记录与旧过渡方案（[module-graph-data-structures.md](./module-graph-data-structures.md)）并列的**彻底重构终态架构**（配套三阶段落地与双基准评测手册见 **[module-static-enum-poc-plan.md](./module-static-enum-poc-plan.md)**）：
> 1. **统一索引与并发分段原语**：以 4 B 强类型泛型句柄 **`ArenaIdx<T>`**（`Option<ArenaIdx<T>> == 4 B`）与二合一并发分段表 **`ConcurrentArena<I, T, const SEG_LEN: usize>`**（合入原静态 `SegmentVec` 与活跃写 `ConcurrentArena`）作为全图唯一底层容器；
> 2. **静态模块 + `build_results` 独立拆表**：将 `Arc<ModuleBuildResult>` 拆为独立 `ConcurrentArena`（`8 B/槽`，`2 KB/段`），模块本体收敛为 `#[repr(align(64))] pub struct Module` + `pub enum ModuleKind`（精确 `128 B/槽`，`32 KB/段`），通过 `16 B` 寄存器双指针视图 `ModuleView<'a>` 零分配访问；
> 3. **取消 `SegmentModuleStore` 与 `module_graph/rollback/*`，整体重塑 `ModuleGraphData`**：将 `ModuleGraphData` 原有全部 9 个字段与 `ModuleGraphModule` 按真实写入生命周期重组为**「模块域 + 连接域 + 依赖/异步块域（全 `ConcurrentArena`）+ 单一 `Option<ModuleGraphSealState>` 瞬态层」**，使 Watch `reset()` 退化为 2 行 `O(1)` 释放。

---

## 一、核心设计动机

1. **剥离 `ModuleBuildResultState` 的两态枚举税（`16 B → 8 B`）与缓存命中废分配**：
   - 现状 `ModuleBuildResultState`（[module.rs:155-162](../../crates/rspack_core/src/module.rs#L155-L162)）为承载构建期 `Unbuilt(UniqueArc<_>)` 与完成后 `Built(Arc<_>)` 被迫占 **`16 B`**，且 `NormalModule::new` 在 `ModuleBuildCache::restore()` 前无条件预分配空 `UniqueArc<ModuleBuildResult>`（缓存命中即白分配+丢弃）；
   - 拆出独立 `build_results` 表后：`factorize` 只构造纯静态 `Module`（**0 `ModuleBuildResult` 分配**）；缓存命中直接将 `Arc<ModuleBuildResult>` 写入 `build_results[idx]`，未命中才在 `build()` 栈上构造并在完成瞬间写入 `build_results[idx]`。
2. **二合一 `ConcurrentArena` 实现跨 `.await` 对位直写，省去中转缓冲与收尾投影扫描**：
   - 将原设计的「冻结容器 `SegmentVec` + 临时构建账本」合并为统一的 **`ConcurrentArena<I, T, const SEG_LEN: usize>`**，活跃段目录直接按 `seg_id (0..ARENA_MAX_SEGS)` 对位懒分配；
   - 同一个 `ModuleIdx` 在整个 `MakeJob` 期间天然拥有同坐标各表 `(seg_id, offset)` 槽位的独占写权：哪怕 `.await` 后被 work-steal 到其他 OS 线程完成 `build()`，也能趁当前核心 L1 Cache 最热时**当场无锁直写 `build_results[idx]` 与 `module_metas[idx]`**，彻底省掉 `staged_build_results` 中转 `Vec` 与 `make` 末全表扫描投影。
3. **拆解 `ModuleGraphModule` 与 `DependencyId` 表，彻底淘汰 `OverlayMap` / `RollbackMap` / `PagedSlots`**：
   - 全仓源码审计表明：现有 `module_graph_modules` 之所以使用沉重的 `OverlayMap`（导致增量模式下 `CodeSplitter` 每写一个模块的 `depth / pre_order_index` 就深拷贝整颗 `ModuleGraphModule` 及其 `Vec` / `FxHashSet`），仅仅因为混装了 Seal 临时排序字段；
   - 现有 4 张按 `DependencyId` 索引的表（含 `dependency_id_to_connection_id`）在 **Seal 期 0 处写入**（原 `Overlay` 为纯死代码）；
   - 将全部 Seal 期派生/覆写状态集中收进 `Option<ModuleGraphSealState>` 后，持久化层全部收敛为只增不改（仅 `cutout` 删槽）的 `ConcurrentArena`，整套 `crates/rspack_core/src/module_graph/rollback/` 可整目录删除。

### 可维护性原则：具名常量优先，扩展 `rspack_allocative` 而非迁就字面量
- 全仓所有分段表与数组统一使用清晰的**具名常量**（`MODULE_SEG_LEN`、`CONNECTION_SEG_LEN`、`DEP_SEG_LEN`、`ARENA_MAX_SEGS`），绝不为规避 `rspack_allocative` 早期反射对未求值常量表达式的符号名冲突而到处硬编码魔法数字；
- 在 `crates/rspack_allocative` 侧直接为 `ConcurrentArena<I, T, SEG_LEN>` / `Segment<T, SEG_LEN>` 提供显式 `impl Allocative` 扩展（或增强宏对 const 泛型的支持），保证业务代码 100% 干净可维护。

---

## 二、通用索引 `ArenaIdx<T>` 与二合一 `ConcurrentArena`

### 2.1 4 B 强类型泛型索引：`ArenaIdx<T>`（`Option<ArenaIdx<T>> == 4 B`）

通过 `NonZeroU32` + `PhantomData<fn() -> T>` + `#[repr(transparent)]`，在不约束 `T: Copy / Eq / Hash / Send / Sync / Allocative` 的前提下保持 `ArenaIdx<T>` 与 `Option<ArenaIdx<T>>` 恒为 **4 B**，并在编译期杜绝 `ModuleIdx` 与 `ConnectionIdx` 混传：

```rust
pub const MODULE_SEG_SHIFT: u32 = 8;
pub const MODULE_SEG_LEN: usize = 1 << MODULE_SEG_SHIFT;         // 256
pub const CONNECTION_SEG_SHIFT: u32 = 10;
pub const CONNECTION_SEG_LEN: usize = 1 << CONNECTION_SEG_SHIFT; // 1024
pub const DEP_SEG_SHIFT: u32 = 10;
pub const DEP_SEG_LEN: usize = 1 << DEP_SEG_SHIFT;               // 1024
pub const ARENA_SEG_BITS: u32 = 12;
pub const ARENA_MAX_SEGS: usize = 1 << ARENA_SEG_BITS;           // 4096

pub trait ArenaItem {
  const SEG_SHIFT: u32;
  const SEG_BITS: u32 = ARENA_SEG_BITS;
}

#[derive(Allocative)]
#[allocative(bound = "")]
#[repr(transparent)]
pub struct ArenaIdx<T> {
  raw: NonZeroU32,
  #[allocative(skip)]
  _marker: PhantomData<fn() -> T>, // 无条件 Send + Sync + Unpin，不引入所有权 dropck
}

// 手写无 T 约束的 Copy / Clone / PartialEq / Eq / PartialOrd / Ord / Hash / Debug
impl<T> Copy for ArenaIdx<T> {}
impl<T> Clone for ArenaIdx<T> { fn clone(&self) -> Self { *self } }
// ... (PartialEq / Eq / Hash / Ord / Debug 直接转发 self.raw)

impl<T: ArenaItem> ArenaIdx<T> {
  #[inline]
  pub const fn raw(self) -> u32 { self.raw.get() }
  #[inline]
  pub const fn offset(self) -> usize { (self.raw.get() & ((1 << T::SEG_SHIFT) - 1)) as usize }
  #[inline]
  pub const fn seg_id(self) -> usize {
    ((self.raw.get() >> T::SEG_SHIFT) & ((1 << T::SEG_BITS) - 1)) as usize
  }
  #[inline]
  pub const fn slot_index(self) -> usize {
    (self.raw.get() & ((1 << (T::SEG_SHIFT + T::SEG_BITS)) - 1)) as usize
  }
  /// 所有 ArenaIdx 统一约定最高位 bit 31 为 Seal 临时段标记（1 条符号位比较指令）
  #[inline]
  pub const fn is_seal(self) -> bool { (self.raw.get() as i32) < 0 }
}

pub type ModuleIdx = ArenaIdx<Module>;                 // SEG_SHIFT = 8  (256/段，上限 104 万模块)
pub type ConnectionIdx = ArenaIdx<ModuleGraphConnection>; // SEG_SHIFT = 10 (1024/段，上限 419 万条边)
```

#### 两类核心 `ArenaIdx` 的位域分工

```text
ModuleIdx = ArenaIdx<Module> (SEG_SHIFT = 8, 256 槽/段):
  31        30..29         28         27..25             24..20       19..8         7..0
  +---------+--------------+----------+------------------+------------+-------------+----------+
  | is_seal | module_kind  | has_layer| hot_type (1..=7) |  reserved  |   seg_id    |  offset  |
  |  1 bit  |    2 bit     |  1 bit   | 3 bit (永不为 0)  |   5 bit    |   12 bit    |  8 bit   |
  +---------+--------------+----------+------------------+------------+-------------+----------+

ConnectionIdx = ArenaIdx<ModuleGraphConnection> (SEG_SHIFT = 10, 1024 槽/段):
  31        30             29..22                        21..10        9..0
  +---------+--------------+-----------------------------+-------------+----------+
  | is_seal | valid (= 1)  |          reserved           |   seg_id    |  offset  |
  |  1 bit  | 1b (保非零)   |            8 bit            |   12 bit    |  10 bit  |
  +---------+--------------+-----------------------------+-------------+----------+
```

- `impl ArenaIdx<Module>` 挂载模块专属 0 访存热判断（`is_normal()`、`has_layer()`、`hot_module_type()`、`is_js_like()`）；
- `ConnectionIdx` 借 `bit 30 = 1` 永不为 0，使 `Option<ConnectionIdx> == 4 B`，顺手消除旧 `dependency_id_to_connection_id` 手工 `id + 1` 的编码转换。

---

### 2.2 `Arc<ModuleGraphData>`、统一 `TlsCursor`（`Weak<ModuleGraphData>`）与 `ConcurrentArena`

将外层 `ModuleGraph` 直接定义为 `pub struct ModuleGraph { inner: Arc<ModuleGraphData> }` 后，带来一整串架构简化：
1. **统一 `TlsCursor` 直接持有 `Weak<ModuleGraphData>`**：每个阶段（Make 期 Tokio 工作线程、Seal 期 Scope Hoisting Rayon 工作线程）不再只写单个 Arena，而是同时向模块域和连接域分配槽位并写入多张同坐标表；每个 OS 线程仅维护 1 份 `TlsCursor`（内置 2 槽 `[SessionCursor; 2]`，使主图与 `importModule` 的 `ModuleExecutor` 子图在同一 Tokio 线程交错时零游标驱逐、零段空洞）；
2. **省掉全部 8 张 `ConcurrentArena` 各自独立的 `Arc<ActiveSegments>` 与 `StealCell`**：所有活跃段生命周期统一由外层唯一的 `Arc<ModuleGraphData>` 托管（`OwnedArenaSlot` 持 `Arc<ModuleGraphData>`，`TlsCursor` 与 N-API `ReadOnlyModuleGuard` 仅持 `Weak<ModuleGraphData>`）；阶段结束只需 **1 次 `Arc::get_mut(&mut self.inner)`**（0 锁），即可同时在运行时强证明全图 8 张表均已零在途写任务，并直接拿到 `&mut ModuleGraphData` 批量冻结！

```rust
/// 同坐标表共享的段生命周期与段号分配器（Module 域 1 个，Connection 域 1 个）
pub struct IdxAllocator<I, const SEG_LEN: usize> {
  reserved_seg_ids: smallvec::SmallVec<[u32; 64]>,
  empty_segs: parking_lot::Mutex<Vec<u32>>,
  empty_seg_count: AtomicU32,
  seg_live: Box<[u16; ARENA_MAX_SEGS]>,
  seg_generations: Box<[u32; ARENA_MAX_SEGS]>,
  next_seg: AtomicU32,
  make_end_seg: u32,
  seal_mode: bool,
  _idx: PhantomData<fn() -> I>,
}

#[derive(Clone, Copy, Default)]
struct DomainCursor {
  seg_id: u32,
  next_off: u16, // 0 或 == SEG_LEN 时向对应 IdxAllocator 领新段
}

struct SessionCursor {
  /// 与 `ModuleGraphData::active_session_id`（全局 `NEXT_SESSION_ID: AtomicU64` 递增分配）比对：
  /// 无论是跨 Watch rebuild、Make -> Seal 阶段切换，还是多 Compiler 切换，1 次整数比较即可判别
  session_id: u64,
  /// 指向当前活跃图的弱引用：不钉死常驻线程内存、不阻碍阶段末 `Arc::get_mut(&mut mg.inner)`，
  /// 且在未显式传 `&Arc<ModuleGraphData>` 的插件回调（如 `create_module_class`）内可直接 `.upgrade()`
  graph: Weak<ModuleGraphData>,
  module: DomainCursor,     // MODULE_SEG_LEN = 256
  connection: DomainCursor, // CONNECTION_SEG_LEN = 1024
}

/// 每个 OS 工作线程（Tokio 与 Rayon 通用）`thread_local!` 上的统一多域写入游标：
/// 保留 2 个会话槽（仅 ~80 B），主编译与 Loader `importModule` 子图（`ModuleExecutor`）同线程交错时零驱逐
struct TlsCursor {
  thread_slot: usize,
  sessions: [SessionCursor; 2],
}

#[repr(transparent)]
pub struct Segment<T, const SEG_LEN: usize> {
  pub slots: [Option<T>; SEG_LEN],
}

#[repr(transparent)]
pub struct RawSegment<T, const SEG_LEN: usize> {
  pub slots: [std::cell::UnsafeCell<Option<T>>; SEG_LEN],
}
unsafe impl<T: Send, const SEG_LEN: usize> Sync for RawSegment<T, SEG_LEN> {}

/// 二合一并发分段表：外层已由唯一 `Arc<ModuleGraphData>` 托管，表内零冗余 `Arc` / `StealCell`！
pub struct ConcurrentArena<I, T, const SEG_LEN: usize> {
  /// 已冻结只读段目录（4096 * 8 B = 32 KB）：Watch 增量 make 期旧段零锁只读；Seal 期全表零锁只读（0 unsafe）
  frozen: Box<[Option<Box<Segment<T, SEG_LEN>>>; ARENA_MAX_SEGS]>,
  /// 仅在并发写入期（make 或 seal 并行追加段）为 Some，按 `seg_id` 直接对位懒分配，freeze() 后置回 None
  active: Option<Box<[once_cell::race::OnceBox<RawSegment<T, SEG_LEN>>; ARENA_MAX_SEGS]>>,
  _idx: PhantomData<fn(I) -> I>,
}
```

#### 核心操作契约
1. **`mg.begin_active_session(mode)`**：通过 `Arc::get_mut(&mut self.inner)` 分配新全局 `active_session_id: u64`，开启本阶段所需表的 `active` 目录，并为前 `W` 个 OS 线程逻辑预留首段 `seg_id`（0 字节物理预分配）。
2. **`init_active_slot(&self, idx: I, val: T)` / `put_active(&self, idx: I, val: T)`**：
   - `TlsCursor` 命中 `session_id == graph.active_session_id` 时零原子推进对应域的 `DomainCursor`（`module` 或 `connection`）；
   - 定位 `active[idx.seg_id()].get_or_init(|| Box::new(RawSegment::empty()))`（`mimalloc` 线程本地建段定址，多线程首次同抢一新段时 CAS 败者仅立即释放自己刚建的全 `None` 空段），向当前任务独占的 `slots[idx.offset()]` 原地写入；
   - `module_data` 在 `factorize` 时返回持有 `Arc<ModuleGraphData>` 的 `OwnedArenaSlot`（异常/取消/`Deferred` 时 `Drop` 清槽并支持同线程 LIFO 尾槽回退）；`build_results`、`module_metas`、`module_nodes` 在 `build()` 完成瞬间直接 `put_active(idx, ...)` 对位落槽。
3. **`mg.freeze_active_session()`**：
   - 阶段结束单次调用 **`Arc::get_mut(&mut self.inner)`**（成功即运行时强证明全进程零在途任务与 `OwnedArenaSlot`），置 `active_session_id = 0`，将各表 `active` 中非空的 `Box<RawSegment<T, SEG_LEN>>` 通过 `#[repr(transparent)]` 零拷贝转回 `Box<Segment<T, SEG_LEN>>` 挂入 `frozen[seg_id]`（2 万模块 `< 1 µs`）。
4. **`get(&self, idx: I) -> Option<&T>`**：
   - 冻结态直读 `self.frozen[idx.seg_id()].as_ref()?.slots[idx.offset()].as_ref()`——**100% Safe Rust、零锁、零原子、零 `StealCell`、2 条位运算直达**。

---

### 2.3 底层分配器行为剖析：`mimalloc v3` 对齐规律 vs 单次 `mmap / VirtualAlloc` 平坦虚拟内存后端

核对仓内实际编译的 `mimalloc v3`（`crates/rspack_allocator` → `libmimalloc-sys 0.1.44` `c_src/mimalloc/v3`）源码后，`ConcurrentArena` 的物理内存分配遵循以下设计规范与可选升级路径：

#### 1. `mimalloc v3` 真实行为与两条硬性实现规则（Stage 1~3 默认后端）
- **1 GiB 用户态虚拟池 + OS Demand Paging**：
  - `<= 32 MiB`（`MI_ARENA_MAX_OBJ_SIZE = 512 × 64 KiB`）且对齐 `<= 64 KiB` 的块**不会**每次调 OS `mmap`，而是在 `mimalloc` 预留的 1 GiB `mi_arena_t` 虚拟池内用原子位图切分 `64 KiB` Slice（`2 KB/4 KB` 段走 `64 KiB` Small 页，`32 KB` 段走 `512 KiB` Medium 页）；
  - 无论 Linux、macOS 还是 Windows，OS 物理页（RSS）均在**首次向该 4 KB/16 KB 页写入字节触发 Page Fault** 时才按需分配（Linux 下 `mimalloc` 默认还对大块启用 `MADV_HUGEPAGE` 透明 2 MiB 大页优化 TLB）。
- **`+128 B` 页头偏移与 Cache Line 对齐（严禁给 `Segment` 加 `#[repr(align(4096))]`！）**：
  - `mimalloc v3` 在每张 `64 KiB / 512 KiB` `mi_page_t` 起始偏移 `0` 处存放 `128 B` 页头（`MI_PAGE_INFO_SIZE = 128 B`），仅对 `<= 1 KiB`（`MI_PAGE_MAX_START_BLOCK_ALIGN2`）的 2 幂次块做自身大小自然对齐；所有 `> 1 KiB` 的段均从 **`page + 128 B`** 开始；
  - `128 B` 恰为 x86 `64 B` Cache Line 的 2 倍、Apple Silicon `128 B` 缓存行扇区的 1 倍，因此段内 `16 B / 32 B / 64 B / 128 B` 元素 **100% 严格对齐硬件 Cache Line 边界**，且 `512 KiB` 页末尾未使用的 `32,640 B`（`reserved = 15`）永不写入、**物理 RSS 浪费为 0 B**；
  - **避坑铁律 A**：**严禁给 `Segment` 强加 `#[repr(align(4096))]`**——一旦 `align > 1024 B`，`mimalloc`（`alloc-aligned.c:80-83`）会退化为 `size + align - 1` 过度分配（`4 KB` 段变 `8 KB` 浪费 50%，`32 KB` 段变 `40 KB` 浪费 25%）；保持对齐 `<= 64 B / 128 B` 即可零浪费命中快路径；
  - **避坑铁律 B**：建段必须走 **`alloc_zeroed`（`Box::new_zeroed` / `mi_zalloc`）** 而非用户态 `[const { None }; SEG_LEN]` 赋值！因所有表元素 `Option<T>` 均利用 `NonNull` / `NonZeroU32` niche 使 `None == 全 0`，`mi_zalloc` 识别 OS 新匿名零页（`memid.initially_zero`）直接跳过 `memset`，使未写满尾段的后半部分**连物理页都不分配（0 RSS）**。

#### 2. 绕过 `mimalloc` 直走 `mmap / VirtualAlloc` 的两种姿势对比与 A/B 演进后端
- **错误姿势（每段单独 `mmap` / `VirtualAlloc`）——严禁采用**：
  - 多核并发建段频繁争抢内核进程页表锁（`mm->mmap_lock`）、制造上千碎 VMA、`munmap` 触发全核 IPI **TLB Shootdown**，且 Windows `VirtualAlloc` 地址粒度硬限制为 `64 KiB`（小段虚拟空间膨胀 16~32 倍），性能显著劣于 `mimalloc`。
- **高上限姿势（每张 `ConcurrentArena` 启动仅调 1 次 `mmap(MAP_NORESERVE)` / `VirtualAlloc(MEM_RESERVE)` 预留连续平坦虚拟空间 `VirtualFlatBackend`）**：
  - 在 64 位系统（128 TiB 虚拟地址空间）上，按最大容量一次性为每张表预留连续虚拟地址（如 100 万模块上限：`module_metas` `16 MiB`、`module_data` `128 MiB`、`build_results` `8 MiB`、`connections` `128 MiB`，合计约 ~300 MiB 虚拟地址，初始物理 RSS 为 **`0 B`**）；
  - **核心硬件收益（超越单纯“页对齐”）**：**彻底消除 `frozen[4096]` 与 `active[4096]` 二级段指针表**！整张表退化为一根永不 `realloc` 搬迁的连续基址 `base_ptr: NonNull<Option<T>>`，`arena.get(idx)` 从「查 `spine` → 追段指针 → 加段内偏移」的二级访存直接降维为 **`*(base_ptr.add(idx.slot_index()))` 单指令基址偏移直达**，同时 100% 严格对齐 OS 4 KB / 16 KB / 2 MB THP 页边界；
  - **正式落地必须兜住的 4 个跨平台工程细节**（作为 Stage 4 A/B 实测收益达标后的正式化条件）：
    1. **虚拟块进程级回收池（防 `munmap` TLB Shootdown）**：针对 Loader `importModule`（`ModuleExecutor` 子图）、多 Compiler 及单进程数千次单测高频建图/毁图场景，销毁图时不可直接 `munmap`，须将高水位以下已触碰区间重置后放回进程级空闲池复用；
    2. **macOS 与 Linux 空段物理页回收差异**：Linux 对空段调 `madvise(MADV_DONTNEED)` 即可释放 RSS 并保证重读全 `0`；但 **macOS 的 `MADV_DONTNEED` / `MADV_FREE_REUSABLE` 不保证清零**，macOS 必须按 `16 KiB` 页粒度调用 `mmap(seg_ptr, len, PROT_READ|PROT_WRITE, MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS, -1, 0)` 原子重置为零页；
    3. **Windows 两阶段提交**：先 `VirtualAlloc(..., MEM_RESERVE, PAGE_NOACCESS)` 预留整表，再在 `IdxAllocator` 首次触碰某 `64 KiB` 块时按原子位图调 `VirtualAlloc(..., MEM_COMMIT, PAGE_READWRITE)`，空块回收调 `VirtualFree(..., MEM_DECOMMIT)`；
    4. **`wasm32` 与受限容器回退**：`wasm32`（`@rspack/browser`）或 `RLIMIT_AS`（`ulimit -v`）受限环境无缝回退至默认分段 `Box` 后端。

---

## 三、全新 `ModuleGraphData` 全景布局（直接取代原 `ModuleGraphData` + `SegmentModuleStore` + `rollback::*`）

### 3.1 原 `ModuleGraphData` 全量字段审计与重映射

| 原 `ModuleGraphData` / `MGM` 字段 | 真实写阶段 | 重构后归属与类型 | 单槽体积与关键收益 |
| --- | --- | --- | --- |
| `modules` | Make（+ Seal `is_seal` 段） | **`module_metas`** + **`module_data`** + **`build_results`**（3 张 `ConcurrentArena<ModuleIdx, _, MODULE_SEG_LEN>`） | `16 B`（`4 KB/段`）+ `128 B`（`32 KB/段`）+ `8 B`（`2 KB/段`） |
| `module_graph_modules`（拓扑核：`issuer` + `all_dependencies` + Make 邻接集） | **仅 Make**（+ `cutout`） | **`module_nodes: ConcurrentArena<ModuleIdx, ModuleGraphNode, MODULE_SEG_LEN>`** | **0 `OverlayMap`**！`issuer` 改存 `ModuleIdx`（4 B），删掉重复 `module_identifier` |
| `module_graph_modules`（Seal 排序核：`depth` / `pre_order` / `post_order` + Seal `bailout`） | **仅 Seal**（`reset` 丢弃） | **`seal.order_metas: Vec<ModuleOrderMeta>`** + **`seal.extra_bailouts`** | `12 B/模块`（消除增量模式下 `CodeSplitter` 对全图 `ModuleGraphModule` 的隐式深拷贝）；初始构建期 bailout 直读 `build_results[idx].build_info` |
| `connections` | Make + Seal（`<1%` 改旧边 + Scope Hoisting 建新边） | **`connections: ConcurrentArena<ConnectionIdx, ModuleGraphConnection, CONNECTION_SEG_LEN>`** + `seal.connection_overlay` | **`32 B/槽`**（`32 KB/段`，4 个模块字段全换 `ModuleIdx`）；Make 零 `staged_edges` 搬运，Seal 克隆边直写 `is_seal` 段 |
| `dependencies` + `dependency_id_to_parents` | **仅 Make**（+ `cutout`） | 二合一为 **`dep_nodes: ConcurrentArena<DependencyId, DependencyNode, DEP_SEG_LEN>`** | **`24 B/槽`**（一期按现成 `DependencyId` 对位写，不改缓存；二期升级为 `DependencyIdx` + `64 B` `Arc<dyn Dependency>` 静态读缓存并让 `DependencyId` 退出缓存，见 [dependency-arena-phase2-plan.md](./dependency-arena-phase2-plan.md)） |
| `dependency_id_to_connection_id` | **仅 Make**（+ `cutout`） | **`dep_to_conn: ConcurrentArena<DependencyId, ConnectionIdx, DEP_SEG_LEN>`** | **`4 B/槽`**（`4 KB/段`；全仓证实 Seal 0 写入，砍掉原死代码 `Overlay` 与 `+1` 转换） |
| `connection_to_condition` | **仅 Make**（+ `cutout`） | **`dep_conditions: ConcurrentArena<DependencyId, DependencyCondition, DEP_SEG_LEN>`** | **`16 B/槽`**（仅 `conn.conditional == true` 的 ~25% 边读写） |
| `lazy_dependencies` | **仅 Make**（+ `cutout`） | **`lazy_dependencies: ConcurrentBitSet<DependencyId, DEP_SEG_LEN>`** | 带 `has_any: AtomicBool` 空集快路径，Make 原子置位，Seal `O(1)` 单比特测试（淘汰 `FxHashSet`） |
| `blocks` | **仅 Make**（+ `cutout`） | **`blocks: papaya::HashMap<AsyncDependenciesBlockIdentifier, AsyncDependenciesBlockRef, FxBuildHasher>`** | 仅 `< 5%` 含动态 `import()` 模块有值，无锁并发写、0 Overlay |
| `dep_meta_map` | **仅 Seal**（`reset` 丢弃） | **`seal.dep_meta_map: FxHashMap<DependencyId, DependencyExtraMeta>`** | 仅 `SideEffectsFlagPlugin` 写入，`reset()` 一键清空 |

### 3.2 `ModuleGraphData` 与 `ModuleGraphSealState` 完整结构定义

```rust
pub struct ModuleGraph {
  pub(super) inner: Arc<ModuleGraphData>,
}

pub struct ModuleGraphData {
  pub active_session_id: u64, // 0 表示冻结态；>0 为当前 Make / Seal 并发写会话 ID

  // ================= 1. 模块域（共享 ModuleIdx 坐标，MODULE_SEG_LEN = 256） =================
  pub id_to_idx: papaya::HashMap<ModuleIdentifier, ModuleIdx, FxBuildHasher>,
  pub module_alloc: IdxAllocator<ModuleIdx, MODULE_SEG_LEN>,

  pub module_metas:  ConcurrentArena<ModuleIdx, ModuleMeta, MODULE_SEG_LEN>,             //  16 B/槽,  4 KB/段
  pub module_data:   ConcurrentArena<ModuleIdx, Module, MODULE_SEG_LEN>,                 // 128 B/槽, 32 KB/段
  pub build_results: ConcurrentArena<ModuleIdx, Arc<ModuleBuildResult>, MODULE_SEG_LEN>, //   8 B/槽,  2 KB/段
  pub module_nodes:  ConcurrentArena<ModuleIdx, ModuleGraphNode, MODULE_SEG_LEN>,        // Make 拓扑核 (0 Overlay)

  // ================= 2. 连接域（ConnectionIdx 坐标，CONNECTION_SEG_LEN = 1024） =============
  pub conn_alloc: IdxAllocator<ConnectionIdx, CONNECTION_SEG_LEN>,
  pub connections: ConcurrentArena<ConnectionIdx, ModuleGraphConnection, CONNECTION_SEG_LEN>, // 32 B/槽, 32 KB/段

  // ================= 3. 依赖与异步块域（DependencyId 坐标，100% Make 写、Seal 纯只读） ========
  pub dep_nodes:         ConcurrentArena<DependencyId, DependencyNode, DEP_SEG_LEN>,      // 24 B/槽
  pub dep_to_conn:       ConcurrentArena<DependencyId, ConnectionIdx, DEP_SEG_LEN>,       //  4 B/槽,  4 KB/段
  pub dep_conditions:    ConcurrentArena<DependencyId, DependencyCondition, DEP_SEG_LEN>, // 16 B/槽
  pub lazy_dependencies: ConcurrentBitSet<DependencyId, DEP_SEG_LEN>,
  pub blocks: papaya::HashMap<AsyncDependenciesBlockIdentifier, AsyncDependenciesBlockRef, FxBuildHasher>,

  // ================= 4. Seal 瞬态层（Watch reset() 时 self.seal = None 一键清空！） ===========
  pub seal: Option<ModuleGraphSealState>,
}

pub struct ModuleGraphNode {
  pub issuer: ModuleIssuerIdx,               // Unset | None | Some(ModuleIdx) -> 4 B!
  pub all_dependencies: Box<[DependencyId]>, // 16 B，按 AST 解析顺序冻结
  pub outgoing: CompactConnectionSet,        // Make 期维护供增量 cutout 使用；Seal 期走 CSR
  pub incoming: CompactConnectionSet,
}

/// 4 个模块引用全部升级为 4 B ModuleIdx / Option<ModuleIdx>，整颗结构体从 48 B 压至精确 32 B（半条 Cache Line）
pub struct ModuleGraphConnection {
  pub id: ConnectionIdx,                           // 4 B (NonZeroU32)
  pub dependency_id: DependencyId,                 // 4 B
  pub original_module_idx: Option<ModuleIdx>,      // 4 B
  pub resolved_original_module_idx: Option<ModuleIdx>, // 4 B
  pub resolved_module_idx: ModuleIdx,              // 4 B
  pub module_idx: ModuleIdx,                       // 4 B
  pub active: bool,                                // 1 B
  pub conditional: bool,                           // 1 B (+ 6 B pad = 32 B)
}

pub struct DependencyNode {
  pub dependency: DependencyRef,                             // 8 B (Arc<dyn Dependency>)
  pub block: Option<AsyncDependenciesBlockIdentifier>,       // 8 B (Ustr niche)
  pub parent_module_idx: Option<ModuleIdx>,                  // 4 B (NonZeroU32 niche)
  pub index_in_block: u32,                                   // 4 B (总计精确 24 B)
}

pub struct ModuleGraphSealState {
  /// Make 结束无条件构建的确定性双向 CSR：
  /// - out_edges[u] 直接按父模块 u 的 all_dependencies（AST 源码序）排列，使 CodeSplitter DFS
  ///   的 get_ordered_outgoing_connections 直接零查表扫 CSR 切片，且 100% 脱离线程调度顺序；
  /// - in_edges[v] 按 (original_module_identifier, index_in_parent) 确定性排序。
  pub frozen_adjacency: FrozenAdjacencyCsr,
  /// CodeSplitter 遍历序号（depth / pre_order_index / post_order_index，12 B/槽，按 slot_index 连续存储）
  pub order_metas: Vec<ModuleOrderMeta>,
  /// 仅 <1% 在 Seal 期被 SideEffects / Concatenation / EsmLibrary 重定向或置 inactive 的旧 Make 边
  pub connection_overlay: FxHashMap<ConnectionIdx, OverlayValue<ModuleGraphConnection>>,
  /// 仅 <1% 在 Seal 期发生边增删的旧 Make 节点的邻接覆盖（配合 CSR modified_out / modified_in 位图）
  pub adjacency_overlay: FxHashMap<ModuleIdx, (CompactConnectionSet, CompactConnectionSet)>,
  /// SideEffectsFlagPlugin 重定向导出的元信息
  pub dep_meta_map: FxHashMap<DependencyId, DependencyExtraMeta>,
  /// Seal 期追加的 optimization_bailout（读取时与 build_results[idx].build_info.optimization_bailouts 拼接）
  pub extra_bailouts: FxHashMap<ModuleIdx, Vec<OptimizationBailoutItem>>,
}
```

- **极简 `ModuleGraph::reset()`**：
  ```rust
  pub fn reset(&mut self) {
    self.drop_seal_segments(); // module_alloc / conn_alloc 整段丢弃 >= make_end_seg 的 is_seal 段
    self.seal = None;          // O(1) 清空全部 Seal 瞬态表，零逐表回滚遍历！
  }
  ```

---

## 四、模块域三张核心表设计：`16 B ModuleMeta` + `128 B Module` + `16 B ModuleView<'a>`

### 4.1 `16 B` 热元数据 `ModuleMeta`（`4 KB/段`）

```rust
/// 剔除已被 ModuleIdx 高 12 位折叠的 kind / has_layer / hot_type 后，精确 16 B（1 条 Cache Line 装 4 个模块）
pub struct ModuleMeta {
  pub identifier: ModuleIdentifier,      // 8 B (Ustr, NonNull niche -> Option<ModuleMeta> == 16 B)
  pub build_meta: PackedBuildMeta,       // 4 B (u32 无损位打包 BuildMeta 全部 8 个字段 17 bit)
  pub build_info_flags: BuildInfoFlags,  // 2 B (u16: strict / top_level_declarations / need_create_require / json_is_object 等)
  pub factory_meta: Option<FactoryMeta>, // 1 B (Rstest mock 标记迁入 SideEffectsStateArtifact 后 100% 静态 Copy)
  pub source_types_bits: u8,             // 1 B (常见内置 SourceType 位掩码)
}
```

### 4.2 静态公共头 `#[repr(align(64))] struct Module`（精确 `128 B`，`32 KB/段`）与 `enum ModuleKind`

> 自然布局下 `Module` 为 `120 B`（`30 KB/段` 在 `mimalloc` 页分配器中本就会进 `32 KB` 物理档位，且 `120 B` 会导致 87.5% 元素跨 Cache Line）。加 `#[repr(align(64))]` 后 `rustc` 实测 **`size_of::<Module>() == size_of::<Option<Module>>() == 128 B`**：**物理内存 0 字节增加（同为 `32 KB/段`），同时强制对齐硬件 64 B Cache Line 边界、恢复 `offset << 7` 单指令寻址，并白留 15 B 内联扩展余量。**

```rust
#[repr(align(64))]
pub struct Module {
  pub id: ModuleIdentifier,               // 8 B (Ustr, NonNull niche)
  pub layer: Option<Atom>,                // 8 B (ModuleLayer = Atom)
  pub factory_meta: Option<FactoryMeta>,  // 1 B (静态 Copy)
  pub kind: ModuleKind,                   // 96 B (88 B NormalModuleData + tag/pad；结构体尾部剩 15 B 免费余量)
}

pub enum ModuleKind {
  /// 95%+ 热路径：唯一直接 inline 的变体（88 B），0 Box、0 Arc、0 vtable
  Normal(NormalModuleData),

  // --- rspack_core 内置的其余 5 种核心模块：内部套 Box（8 B），严禁直接 inline 大结构体撑爆 Normal 槽位 ---
  Concatenated(Box<ConcatenatedModuleData>),
  External(Box<ExternalModuleData>),
  Context(Box<ContextModuleData>),
  Raw(Box<RawModuleData>),
  SelfModule(Box<SelfModuleData>),

  // --- 下游独立插件 crate（MF 5 种 / DLL 2 种 / RSC / ExtractCss / LazyCompilation）的解耦扩展口 ---
  Plugin(Box<dyn PluginModule>), // 16 B
}

/// 剥离公共头（id / layer / factory_meta）与 build_result 后的纯 NormalModule 独有字段（精确 88 B）
pub struct NormalModuleData {
  pub context: Context,                                 // 0..8   (8 B, Atom)
  pub request: Option<ThinStr>,                         // 8..16  (8 B, triomphe::ThinArc<(), u8>)
  pub user_request: Option<ThinStr>,                    // 16..24 (8 B)
  pub raw_request: Atom,                                // 24..32 (8 B)
  pub resource_data: Arc<ResourceData>,                 // 32..40 (8 B)
  pub match_resource: Option<Box<ResourceData>>,        // 40..48 (8 B)
  pub effect: Arc<ResolvedModuleEffect>,                // 48..56 (8 B, 含去重 module_type / rule_options / loaders / effect_indices)
  pub extra: OnceBox<NormalModuleExtra>,                // 56..64 (8 B, asset_filename_override)
  pub parser_and_generator: Box<dyn ParserAndGenerator>,// 64..80 (16 B)
  pub cached_source_sizes: [AtomicU32; 2],              // 80..88 (8 B, align 4)
}
```

### 4.3 跨函数访问契约：16 B 寄存器双指针视图 `ModuleView<'a>`

```rust
#[derive(Clone, Copy)]
pub struct ModuleView<'a> {
  pub module: &'a Module,                  // 8 B
  pub build_result: &'a ModuleBuildResult, // 8 B（总计 16 B，与原 &dyn Module 胖指针同宽，双寄存器传参）
}
```

在 `ModuleView<'a>` 上直接提供与旧 `&dyn Module` 同名同签名的访问方法（`.identifier()`、`.module_type()`、`.build_info()`、`.build_meta()`、`.get_dependencies()`、`.get_blocks()`、`.diagnostics()`、`.as_normal()` 等），构建签名升级为输出式 `Module::build(&self, ctx: &BuildContext, out: &mut ModuleBuildResult) -> Result<()>`。

---

## 五、与旧过渡方案（方案一）的内存布局与局部性对比（`rustc` 实测）

| 评估维度 | 旧方案一（`normal_modules` 内嵌 `build_result` + 稀疏 `other_modules` + 保留 `PagedSlots`） | 本终态方案（全图 `ConcurrentArena` + 静态 `Module` + `build_results` 独立表 + `ModuleGraphSealState`） | 胜出方 |
| --- | --- | --- | --- |
| **模块主表对齐与寻址** | `16 B`（`<< 4`）、`128 B`（`<< 7`）、`8 B`（`<< 3`） | 加 `#[repr(align(64))]` 后同为 **`16 B`（`<< 4`）、`128 B`（`<< 7`）、`8 B`（`<< 3`）**，硬件 64 B 强制对齐且自带 15 B 扩展余量 | **本方案优** |
| **同时读模块属性 + `build_info`** | 读 `NormalModule` 拿 `Arc`，再解引用堆上 `ModuleBuildResult` | `build_results` 2 万模块全表仅 **`160 KB`（常驻 L1/L2 Cache）**，`build_results[idx]` ~1 ns 命中，无额外 DRAM Miss | **打平** |
| **只扫 `build_result`（写缓存 `store_pending`、`CreateModuleAssets`、全图 `diagnostics`）** | 被迫跨 `128 B` 步长扫 `32 KB` 模块段（1 条 Cache Line 仅 0.5 个模块，污染缓存） | 顺序流式扫 `2 KB/段` 的 `build_results` 表（**1 条 Cache Line 装 8 个 `Arc`，缓存密度高 16 倍**），完全不碰 `module_data` | **本方案大胜** |
| **混合模块（`Concatenated` / `External` / `Context`）访问** | 跳 `other_modules` → 追 `Arc<dyn Module>` → vtable 虚调用 | 全图模块公共头同处连续段原地直读，6 种内置核心模块全静态 `match`，**0 跳表、0 `Arc`、0 vtable** | **本方案大胜** |
| **边与依赖表 + Watch `reset()`** | `connections` / `dependencies` 仍留 `PagedSlots` + `OverlayMap`，`CodeSplitter` 触发全图 `MGM` 深拷贝 | 全图统一为 `ConcurrentArena`（边压至 `32 B`、依赖压至 `24 B`，Make 零 `staged_edges/deps` 搬运），`reset()` 2 行 `O(1)` 清空 `ModuleGraphSealState` | **本方案压倒性胜出** |
