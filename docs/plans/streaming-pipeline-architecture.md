# 三期规划（目标 Rspack 4.0）：拆除阶段硬隔离的全流式流水线架构

> **阶段定位（Phase 3 / Rspack 4.0）**：本文档为一期（`ModuleGraphData` 全图 `ConcurrentArena` 重构 + Make/Seal 并发化）与二期（`Dependency` `64 B` 静态读缓存去全局 ID + `ChunkGraph / BlockIdx` 扁平化）完成后的**三期架构规划，目标版本 Rspack 4.0**。
>
> 在 Rspack 4.0 中，预计通过大版本 Breaking Change **主动裁撤一批锁死全局同步栅栏的遗留阶段 Hooks**，并将头号串行与内存屏障 **`compilation.hooks.processAssets` 改造为类似 Webpack/Rspack Minimizer Plugin 的高级通用单资产后处理接口**（完整裁撤清单与通用后处理接口设计见 **[streaming-pipeline-api-removals.md](./streaming-pipeline-api-removals.md)**），从而彻底拆除阶段硬隔离，实现端到端流式编译链接管线。
>
> 配套文档：
> - 一期核心数据结构：[module-static-enum-build-result-table-plan.md](./module-static-enum-build-result-table-plan.md) 与 PoC 手册 [module-static-enum-poc-plan.md](./module-static-enum-poc-plan.md)
> - 一期 Make / Seal 并发架构：[make-parallel-architecture.md](./make-parallel-architecture.md)、[seal-parallel-architecture.md](./seal-parallel-architecture.md)
> - 二期 `Dependency` 与 `ChunkGraph` 扁平化规划：[dependency-arena-phase2-plan.md](./dependency-arena-phase2-plan.md)
> - 三期（Rspack 4.0）Hooks 裁撤清单与类 Minimizer 通用后处理接口：[streaming-pipeline-api-removals.md](./streaming-pipeline-api-removals.md)

---

## 一、本质拆分：人为阶段墙 vs 数学上不可消除的全局屏障

当前 Webpack / Rspack 的 `run_passes`（`crates/rspack_core/src/compilation/run_passes.rs:46-70`）存在约 22 个顺序 Pass 与十余道全局同步栅栏。如果去掉 Webpack 兼容性包袱，必须先区分**哪些屏障只是插件生命周期契约强加的**，**哪些是 JS/ESM 优化打包语义在数学上不可消除的**：

### 1.1 真正不可消除的数学屏障只有 2 个
只要仍需支持完整的生产级全图优化（**Tree-Shaking + Code Splitting + Scope Hoisting**），存在且仅存在 **2 个闭世界（Closed-World）同步点**：
1. **同步点 1：全图可达性与 `Used Exports`（Tree-Shaking）**：
   - 导出裁切是闭世界性质——只要依赖图里还有最后一个未解析完的文件，它仍可能 `import { foo }` 或 `import * as ns` 使上游模块 `M` 的导出重新变活，因此必须在全部可达模块发现完毕后才能最终判定哪些导出可删除；
2. **同步点 2：全局 Chunk 归属与合并（`BuildChunkGraph` + `SplitChunks` + Scope Hoisting 分组）**：
   - 判定共享模块应归属哪个 Chunk（如 `minChunks >= 2`、公共 vendor 拆分）以及能否安全内联提升进单一 Chunk，必须看到指向该模块的全部 ChunkGroup。

### 1.2 核心架构洞察
在我们设计的 **`ArenaIdx<T>`（`ModuleIdx` / `ConnectionIdx`）+ 全图冻结 `ConcurrentArena`（`ModuleGraphData`）+ `FrozenAdjacencyCsr` + `ModuleBitSet`** 之上：
- 上述 2 个真正的同步点都是**纯整数图核**（不碰 AST、不碰源码字符串、不碰磁盘 I/O），2 万模块规模下合计只需 **5–15 ms**；
- 真正消耗 90%+ 端到端时间与峰值内存的重活——**文件解析转译、代码生成、SourceMap、Minify 压缩、哈希计算、写盘 I/O**——**全部与全局同步点解耦，可以流式重叠执行**。

---

## 二、三波流「编译器 + 链接器」流水线架构

借鉴原生工具链（`clang -c` 并行产出 `.o` 目标文件 + `mold/lld` 极速重定位链接），整条打包管线可收敛为 **Wave 1（流式前端编译）→ Sync Core（极薄纯整数图核）→ Wave 2（Per-Chunk 流式链接压缩写盘）**：

```text
Wave 1: 流式 Make ∥ 自底向上分析 ∥ 投机式可重定位预代码生成 (.o)
  [Resolve + Read + SWC Parse/Transform]
    ├── 1. 单模块立即产出可重定位模块对象 (.o) + 触发声明式 ModuleMapReduce.map（结果随模块进持久化缓存，Worker 本地 combine 去重）：
    │      预打印 JS 字节流 + 紧凑重定位表（import/export 绑定槽位、dead-range 字节区间、runtime 位图）
    │      + 预编码 VLQ SourceMap 片段 + 路径哈希预分配的确定性 Module ID
    └── 2. 每模块维护 pending_deps: AtomicU32（叶 → 根拓扑反向流式唤醒）：
           当模块所有出边依赖构建完时，立刻流式完成：
           - ProvidedExports（含 export * 透传）
           - InferAsync（TLA 传染）
           - SideEffects / DeferredPureChecks 与 Barrel 跳边
           （仅极少数循环依赖 SCC 留到 Wave 1 末尾做 < 1 ms Tarjan 收敛）
                    │
                    ▼   唯一极薄同步核（~5–15 ms，纯整数 CSR / BitSet，零 AST/字符串）
Sync Core:
  1. UsedExports CSR BFS（全图 Tree-Shaking 活跃导出定型）
  2. BuildChunkGraph + SplitChunks + Scope Hoisting 分组（Chunk 成员定型）
                    │
                    ▼   彻底无全局屏障！每个非 Entry Chunk 100% 独立流式推进
Wave 2: Per-Chunk 端到端流式管线（算完即写盘、写完即释放内存）
  Chunk C 分组确定
    ─▶ Link / Patch .o 重定位槽位 + Scope Hoisting 拼接（数据热在 L2/L3 Cache）
    ─▶ 归约本 Chunk RuntimeRequirements
    ─▶ 流式经过类 Minimizer 通用单资产后处理链（AssetPostProcessor：Banner / SWC & LightningCSS Minify / 自定义混淆 / Gzip 等，内置持久化缓存与多核 Worker 池，其他 Chunk 仍在 Link 时已开始后处理）
    ─▶ 对最终后处理字节单遍计算真实 ContentHash（+ 触发 AssetMapReduce.map 提取百字节级轻量摘要）
       （彻底消除 Webpack 先算假 hash 再由 RealContentHashPlugin 二次重算）
    ─▶ 异步直写磁盘（含 `.LICENSE.txt` / `.gz` / `.map` 等伴随资产）并立即 drop 释放本 Chunk 全部源码/SourceMap 缓冲（峰值 RSS 断崖下降）
    ─▶ 产出 ~200 B 轻量 ChunkEmitRecord 写入 BuildManifest，并唤醒依赖它的 Entry/Runtime Chunk
                    │
                    ▼   仅 Entry/Runtime Chunk 末尾等待几百字节异步 Chunk Hash 表
Finalize:
  - Entry / Runtime Chunk 填入异步 chunk_id → contenthash 映射表，走同一条后处理 → Hash → 写盘路径
  - 并行归约输出 ModuleMapReduce / AssetMapReduce 的独立聚合资产与诊断，并触发 finalizeBundle(BuildManifest)（< 1 ms 生成 index.html / asset-manifest.json）
```

---

## 三、四项决定性流水线收益

1. **Make 与自底向上分析 100% 重叠**：
   - 利用每模块 `pending_deps: AtomicU32` 在叶子模块解析完时叶→根反向拓扑唤醒，边 Make 边流式完成 `ProvidedExports`、`InferAsync`、`SideEffects` 与 Barrel 跳边；
   - Make 结束瞬间，原本 `FinishModules` + `SideEffectsFlag` 的 95%+ 工作已同步完成，仅极少数强连通分量（循环依赖 SCC）在末尾做一次 < 1 ms Tarjan 不动点收敛。
2. **`CodeGeneration` 前移进 Make（`.o` 重定位模型）**：
   - 90%+ 的代码生成工作（TS 类型擦除、JSX 转换、语法降级、JS 打印、单模块 VLQ SourceMap 编码）本质上只依赖单模块自身；
   - 在 Make 期的 I/O 与 Loader 空隙中提前产出带重定位槽位的 `.o` 字节流（且 Module ID 直接基于路径哈希确定性预分配），Seal 期的 Codegen 退化为类似 `mold` 的极速内存 patch，不再把整棵 AST/源码留到最后重扫与 `ReplaceSource`。
3. **打穿 `CodeGen → Render → Minify → ContentHash → Emit` 五道全局栅栏**：
   - 现状中占生产构建 30–50% 时间的压缩与磁盘写盘被迫等到所有 Chunk 渲染完毕才能启动，且全部 Chunk 的未压缩源码、压缩产物、SourceMap 缓冲必须同时驻留内存；
   - 改为 Per-Chunk 流水后，异步 Chunk 各自独立链接→压缩→单遍算真实 ContentHash→写盘→立即释放内存，仅 Entry/Runtime Chunk 在末尾等待几百字节的异步 Chunk Hash 映射表（若改用外部 Import Map / Manifest，连 Entry Chunk 也无需等待）。
4. **Dev / 无全局优化模式实现真正的端到端全流式**：
   - 开发模式无需全图 Tree-Shaking 与 SplitChunks，可直接绕过 Sync Core，模块从文件读入到产出可执行模块/HMR 补丁全程零全局屏障连续流水。

---

## 四、Rspack 4.0 API 演进与 `processAssets` 替代边界

在 Rspack 4.0 中打通上述 3 道核心屏障（Make ∥ 自底向上分析、Codegen 前移 `.o`、Per-Chunk 流式后处理与写盘即释放），核心动作是：
1. **删除锁死全局静止点的阶段 Hooks**（如 `finishModules` / `seal` / `optimizeTree` / `processAssets` 16 个全局 Stage / `shouldEmit` / `emit`）及 `[fullhash]`、全量内存常驻 `compilation.assets` 等耦合语义；
2. **用「类似 Minimizer Webpack Plugin 的高级通用单资产后处理接口」取代 `processAssets`**（声明式 `test/include/exclude` Rust 前置过滤 + 单资产隔离变换与伴随产物输出 + 框架托管多核 Worker Pool 与持久化缓存），并用末尾轻量只读 `BuildManifest` 承接 HTML / Manifest 等聚合元数据生成。

完整裁撤清单与通用后处理接口规范详见：[streaming-pipeline-api-removals.md](./streaming-pipeline-api-removals.md)。
