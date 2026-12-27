# 三期规划（目标 Rspack 4.0）：阶段硬隔离 Hooks 裁撤清单与类 Minimizer 通用后处理接口设计

> **阶段定位（Phase 3 / Rspack 4.0）**：本文档对应 [streaming-pipeline-architecture.md](./streaming-pipeline-architecture.md)，面向 **Rspack 4.0** 大版本规划，对照 Rspack 源码（`packages/rspack/src/Compiler.ts`、`packages/rspack/src/Compilation.ts`、`crates/rspack_core/src/compilation/mod.rs`、`crates/rspack_plugin_swc_js_minimizer`），系统梳理**拆除 3 道阶段硬隔离预计删除的 Hooks / 全局可变 API**，并重点定义**取代 `compilation.hooks.processAssets` 的「类 Minimizer Webpack Plugin 高级通用资产后处理接口」**。
>
> 配套文档：
> - 一期核心数据结构与 PoC：[module-static-enum-build-result-table-plan.md](./module-static-enum-build-result-table-plan.md)、[module-static-enum-poc-plan.md](./module-static-enum-poc-plan.md)
> - 一期 Make / Seal 并发架构：[make-parallel-architecture.md](./make-parallel-architecture.md)、[seal-parallel-architecture.md](./seal-parallel-architecture.md)
> - 二期 `Dependency` 与 `ChunkGraph` 扁平化规划：[dependency-arena-phase2-plan.md](./dependency-arena-phase2-plan.md)
> - 三期（Rspack 4.0）全流式流水线架构：[streaming-pipeline-architecture.md](./streaming-pipeline-architecture.md)
> - 总执行方案与演进路线图：[module-graph-flat-plan.md](./module-graph-flat-plan.md)

---

## 一、核心结论：75–80% 是 Hook，20–25% 是全局可变对象 API 与配置语义

拆除阶段硬屏障时，**主体（约 75–80%）确实是全图/全量资产级别的同步生命周期 Hook**；但另外 **20–25% 是与这些屏障强绑定的全局可变对象 API、Loader 后门和配置语义**（最典型的是 `[fullhash]`、`compilation.assets`、`loaderContext._compilation`）。

**如果只删 Hook 不删这 20–25% 的非 Hook API，硬屏障依然无法真正消除**：
- 只要保留 `[fullhash]`，哪怕第 1 个异步 Chunk 也必须等全图所有 Chunk 渲染完毕才能确定文件名；
- 只要保留 `compilation.assets` / `getAssetBuffer()`，所有 Chunk 的源码缓冲就无法在写盘后立即释放；
- 只要保留 `loaderContext._compilation` / `addInclude()` / `rebuildModule()`，Make 阶段就无法保证叶→根拓扑流单调推进。

---

## 二、按被拆除的 3 道硬屏障逐项裁撤清单

### 2.1 拆除屏障 A：打通「Make ∥ 自底向上全图分析」

此屏障要求“所有模块全部构建完、进入全局静止点后，才能启动导出/异步/副作用分析与 Barrel 跳边”。

| 类别 | 必须删除的公开 API | 源码落点 | 为什么会锁死流水线 |
| --- | --- | --- | --- |
| **Hook** | `compiler.hooks.finishMake` | `packages/rspack/src/Compiler.ts:127`<br>`crates/rspack_core/src/compiler/mod.rs:46` | 允许在所有模块建完后再追加/改写模块图，阻止 Make 期边建边流式分析 |
| **Hook** | `compilation.hooks.finishModules` | `packages/rspack/src/Compilation.ts:306`<br>`crates/rspack_core/src/compilation/mod.rs:103` | 向插件传入全量 `Iterable<Module>` 并在分析前/后任意读写模块状态 |
| **Hook** | `compilation.hooks.seal` | `packages/rspack/src/Compilation.ts:333`<br>`crates/rspack_core/src/compilation/mod.rs:104` | Make 与分析之间的显式全局静止点钩子 |
| **Hook** | `compilation.hooks.optimizeDependencies` | `crates/rspack_core/src/compilation/mod.rs:112`（Rust） | 允许外部插件在 Make 后整体改写依赖边 |
| **Hook** | `compilation.hooks.needAdditionalPass`<br>`compiler.hooks.additionalPass` | `packages/rspack/src/Compilation.ts:335`<br>`packages/rspack/src/Compiler.ts:129` | 允许整轮打包结束后打回重跑整条管线 |
| **非 Hook API** | `compilation.addInclude()`<br>`compilation.addEntry()` | `packages/rspack/src/Compilation.ts:1091,1099` | 允许在编译中途任意时机往图里动态注入新入口与子图（须收敛为启动前声明入口或 resolve 阶段声明依赖） |
| **非 Hook API** | `compilation.rebuildModule()` | `packages/rspack/src/Compilation.ts:1076` | 允许在分析或构建中途打断并重编单模块，破坏叶→根拓扑流单调性 |
| **非 Hook API** | `loaderContext._compilation`<br>`loaderContext._compiler`<br>`loaderContext._module` | `packages/rspack/src/loader-runner/index.ts:171-173` | Loader 直接逃逸访问/篡改全局 `Compilation` 状态（仅保留声明式 `addDependency`、`emitFile` 等单模块上下文能力） |

---

### 2.2 拆除屏障 B：将 `CodeGeneration` 前移进 Make（`.o` 可重定位预生成）

此屏障要求“等 Chunk 划分、模块 ID、Tree Runtime 全部定型后，再统一对所有模块执行代码生成”。

| 类别 | 必须删除的公开 API | 源码落点 | 为什么会锁死流水线 |
| --- | --- | --- | --- |
| **Hook** | `compilation.hooks.optimizeModules`<br>`compilation.hooks.afterOptimizeModules` | `packages/rspack/src/Compilation.ts:296-297` | 向插件暴露全量 `Iterable<Module>`，允许在 Make 后任意删改模块 |
| **Hook** | `compilation.hooks.optimizeTree` | `packages/rspack/src/Compilation.ts:298` | 传入全量 `(Iterable<Chunk>, Iterable<Module>)`，允许在分组后再任意重排模块与 Chunk |
| **Hook** | `compilation.hooks.optimizeChunkModules` | `packages/rspack/src/Compilation.ts:301` | 允许在 Chunk 定型后替换/合并任意模块（含自定义 `concatenationScope`） |
| **Hook** | `compilation.hooks.beforeModuleIds`<br>`compilation.hooks.reviveModules`<br>`compilation.hooks.moduleIds`<br>`compilation.hooks.recordModules` | `packages/rspack/src/Compilation.ts:305`<br>`crates/rspack_core/src/compilation/mod.rs:118-121` | 强迫全图模块就绪后才能统一分配 Module ID；`.o` 预生成要求 ID 由路径/内容哈希本地确定性生成，不跑全图 JS 钩子 |
| **Hook** | `compilation.hooks.optimizeCodeGeneration`<br>`compilation.hooks.afterCodeGeneration` | `crates/rspack_core/src/compilation/mod.rs:132-133`（Rust） | 要求全量模块 Codegen 前后停顿并允许跨模块读/改生成代码 |
| **Hook** | `compilation.hooks.additionalModuleRuntimeRequirements`<br>`compilation.hooks.runtimeRequirementInModule` | `crates/rspack_core/src/compilation/mod.rs:124-125`（Rust） | 跨模块动态迭代追加单模块 Runtime 需求；改为 `.o` 阶段静态记录位图 |
| **Hook** | `compilation.hooks.additionalTreeRuntimeRequirements`<br>`compilation.hooks.runtimeRequirementInTree`<br>`compilation.hooks.runtimeModule` | `packages/rspack/src/Compilation.ts:326-332` | 允许插件在全树阶段动态注入任意自定义 `RuntimeModule` JS 代码，强迫等全树完成再做 Codegen/Hash |
| **Hook** | `RuntimePlugin.getCompilationHooks().{createScript, createLink, linkPreload, linkPrefetch}` | `packages/rspack/src/builtin-plugin/RuntimePlugin.ts:15-20` | 耦合 `Chunk` + 全量 `Compilation` 的运行时代码拼接（若保留须降级为无状态纯函数配置） |
| **非 Hook API** | `compilation.codeGenerationResults` | `packages/rspack/src/Compilation.ts:624` | 暴露全量模块 Codegen 中间产物表，阻止单模块 `.o` 直接流式 patch |
| **非 Hook API** | `compilation.addRuntimeModule(chunk, runtimeModule)` | `packages/rspack/src/Compilation.ts:1083` | 允许插件往任意 Chunk 动态塞入自定义运行时模块 |
| **非 Hook API** | `compilation.dependencyTemplates` / 可插拔 `DependencyTemplate` | `crates/rspack_core/src/compilation/mod.rs:212` | 基于全图 `ReplaceSource` 延迟打补丁的模型，须由 `.o` 重定位表取代 |
| **非 Hook API** | `compilation.modules` / `builtModules` / `chunks` / `moduleGraph` / `chunkGraph` 的**跨阶段随机访问** | `packages/rspack/src/Compilation.ts:510,590-607` | 插件在任意阶段假设整图和所有对象全量常驻且可遍历，破坏流式分片与及时释放 |

---

### 2.3 拆除屏障 C：打通 Per-Chunk 流式管线（`Link → Minify → ContentHash → 写盘即释放`）

**这是 Webpack 生态中最重、对并发度与峰值 RSS 杀伤力最大的一组公开 API。**

| 类别 | 必须删除的公开 API | 源码落点 | 为什么会锁死流水线 |
| --- | --- | --- | --- |
| **Hook** | **`compilation.hooks.processAssets`**（含全部 16 个 `PROCESS_ASSETS_STAGE_*`） | `packages/rspack/src/Compilation.ts:291,1233-1248` | **头号全局资产屏障**：强迫所有 Chunk 的未压缩代码、Minify 产物、SourceMap 同时驻留内存，按全局 Stage 依次排队串行遍历 |
| **Hook** | `compilation.hooks.additionalAssets`<br>`compilation.hooks.afterProcessAssets` | `packages/rspack/src/Compilation.ts:292,295` | 依赖全量资产在内存中就绪后统一增补或审视 |
| **Hook** | `compilation.hooks.afterSeal`<br>`compiler.hooks.afterCompile` | `packages/rspack/src/Compilation.ts:334`<br>`packages/rspack/src/Compiler.ts:126` | 要求在写盘前全量资产完整驻留于 `compilation` 中 |
| **Hook** | **`compiler.hooks.shouldEmit`** | `packages/rspack/src/Compiler.ts:101` | 要求等**全部**产物产出完才能决定“是否写盘”，直接把所有磁盘写 I/O 卡死在最后一个 Chunk 之后 |
| **Hook** | **`compiler.hooks.emit`** | `packages/rspack/src/Compiler.ts:116` | 写盘前最后一刻仍允许插件读/改/删/重命名任意文件，彻底阻断“算完一个 Chunk 立刻写盘” |
| **Hook** | `compilation.hooks.chunkHash`<br>`JavascriptModulesPlugin.getCompilationHooks().chunkHash`<br>`compilation.hooks.contentHash` | `packages/rspack/src/Compilation.ts:307`<br>`packages/rspack/src/builtin-plugin/JavascriptModulesPlugin.ts:10`<br>`crates/rspack_core/src/compilation/mod.rs:135` | 压缩前基于未最终化代码算“预估 hash”，导致必须额外引入二遍重算 |
| **Hook** | `RealContentHashPlugin.getCompilationHooks().updateHash` | `packages/rspack/src/builtin-plugin/RealContentHashPlugin.ts:15` | 改为「先 Minify 再单遍算真实 ContentHash」后，整套二遍替换 hash 机制彻底淘汰 |
| **Hook** | `compilation.hooks.chunkAsset`<br>`compilation.hooks.renderManifest` | `packages/rspack/src/Compilation.ts:308`<br>`crates/rspack_core/src/compilation/mod.rs:138` | 与全量 `CreateChunkAssetsPass` 强绑定，改为 Per-Chunk 流式事件 |
| **非 Hook API** | **`compilation.assets`**（`Record<string, Source>` Proxy） | `packages/rspack/src/Compilation.ts:535,628` | 允许任意 `Object.keys` / 读取 / 覆写 / 删除全部资产源码，强迫所有文件内容常驻内存 |
| **非 Hook API** | **`compilation.getAssets()`**<br>**`compilation.getAsset(name)`**<br>**`compilation.getAssetBuffer(name)`** | `packages/rspack/src/Compilation.ts:782-799` | 假设已产出的所有文件内容随时可从内存读回；流式写盘即 `drop` 后无法满足 |
| **非 Hook API** | **`compilation.emitAsset()`**<br>**`compilation.updateAsset()`**<br>**`compilation.deleteAsset()`**<br>**`compilation.renameAsset()`** | `packages/rspack/src/Compilation.ts:739-777` | 允许跨 Chunk 任意改名或修改别的文件，阻断写盘即释放 |
| **配置/语义 API** | **`compilation.hash` / `compilation.fullHash`**<br>以及模板占位符 **`[fullhash]` / `[hash]`** | `packages/rspack/src/Compilation.ts:524-530`<br>`crates/rspack_core/src/compilation/create_hash/mod.rs:43` | **致命的全局耦合**：只要任意文件名或内容引用 `[fullhash]`，就必须等全部 Chunk 算完才能确定第 1 个 Chunk 的文件名，直接锁死流式写盘；须仅保留单 Chunk 的 `[contenthash]` |
| **非 Hook API** | `Stats` 中暴露实时 `compilation.assets` 源码（如 `source: true` 或 `stats.compilation.assets`） | `packages/rspack/src/Compilation.ts:255,1035` | 阻止写盘后立即释放源码 buffer；改为流式收集不可变轻量 `BuildManifest` |
| **非 Hook API** | `compilation.createChildCompiler()` | `packages/rspack/src/Compilation.ts:1039` | 允许在 `make` / `processAssets` 任意阶段递归拉起共享父级生命周期的子编译器，破坏流式边界 |

---

## 三、删完之后如何提供扩展能力？（流式插件 API 替代模型）

砍掉上述全局屏障 API 并不是放弃扩展性，而是将插件契约从 **“随时暂停全图、任意读写全局 `Compilation`”** 升级为 **“受限作用域 + 流式数据管线”**（更接近 Rollup/Rolldown/Vite 的清晰边界，但底层具备多线程 Rust `.o` 链接与流式写盘能力）：

| 阶段 | 保留 / 新增的流式公开 API | 作用域与并发保证 | 典型生态插件承接方式 |
| --- | --- | --- | --- |
| **Wave 1（单模块流 `1 → 1` & 模块归约 `N → K`）** | `resolveId` / `load` / `transform`<br>**`ModuleMapReduce<K, V>`**（见第五节） | **单模块隔离**，不暴露全局 `compilation`；`map` 输出随模块进持久化缓存，Worker 本地 `combine` 去重，Watch `O(Δ)` 增量归约 | Babel/SWC/Vue 转换；全站三方 License 聚合、SVG 雪碧图、i18n 词包提取、原子 CSS 汇总、重复依赖审计 |
| **Sync Core（声明式规则）** | 声明式 `splitChunks` / `manualChunks(moduleMeta) -> group`<br>静态 `entry` / `external` 配置 | **纯函数/声明式**，在纯整数图核内极速执行，不暴露可变图对象 | 拆 vendor 包、路由分包、微前端 external |
| **Wave 2（单资产流 `1 → 1` & 资产归约 `N → K`）** | **类 Minimizer 通用后处理器 `AssetPostProcessor`**（见第四节）<br>**`AssetMapReduce<K, V>`**（见第五节）<br>`onAssetEmitted(record)` | **单资产隔离**（Rust 前置过滤 + 共享 Worker Pool 与缓存）；`AssetMapReduce.map` 提取轻量摘要后，**原大 buffer 立即异步写盘并 `drop` 释放** | JS/CSS 压缩、Banner、混淆、单文件 `.gz`/`.br`；Workbox SW 预缓存清单、自定义字节签名/SRI 汇总、包体积预算门禁 |
| **Finalize（零 Map 轻量收尾）** | `finalizeBundle(manifest: BuildManifest)`<br>`done(manifest)` | 此时 50 MB+ 业务 JS/CSS 源码已全部写盘并释放，只传 **~50 KB 的 `BuildManifest`**（entrypoint、真实 `contenthash` 文件名、依赖边、大小） | `HtmlPlugin`（生成 `index.html`）、`ManifestPlugin`（生成 `asset-manifest.json`） |

> **关键洞察**：用 **「`1 → 1` `AssetPostProcessor` + `N → K` `ModuleMapReduce / AssetMapReduce` + 零 Map `BuildManifest`」** 这三层并发原语替代几十个杂乱的命令式全局 Hook，既覆盖了 99% 真实生态插件场景，又从根源上消除了多线程共享状态竞态、并发乱序导致的非确定性 Hash 抖动、以及全量源码驻留导致的峰值 RSS 爆炸。

---

## 四、`processAssets` 升级方案：类似 Minimizer Webpack Plugin 的高级通用后处理接口

### 4.1 为什么底层 `processAssets(assets)` 必须被高层通用接口取代？
现状 `compilation.hooks.processAssets` 向单线程 JS 回调直接暴露**全局可变的 `Record<string, Source>` 全量资产表**，存在 4 个结构性缺陷：
1. **黑盒全量屏障**：框架无法预知某个 JS 插件会读/改哪些文件，被迫等待**全部 Chunk** 渲染完并同时驻留内存后才能进入 16 个全局 Stage 排队串行执行；
2. **无效跨 N-API 开销**：即便插件只想处理 `.svg` 或某个特定入口 JS，若未在 Rust 侧前置过滤，仍会产生多余的跨语言调度；
3. **每个插件重复造轮子**：像 `TerserWebpackPlugin` / `CssMinimizerWebpackPlugin` / `ImageMinimizerWebpackPlugin` / `CompressionWebpackPlugin` 不得不在 `processAssets` 之上各自手写上千行的「正则匹配 + SourceMap 链式合并 + 内容哈希持久化缓存 + Node `worker_threads` 多核池」；
4. **破坏真实 `[contenthash]` 单遍流水**：在全量 `processAssets` 模型下只能先算预估 hash、压缩后再靠 `RealContentHashPlugin` 全图二次重算替换。

### 4.2 类 Minimizer Plugin 的高级通用后处理接口设计（`AssetPostProcessor`）

参考 `TerserWebpackPlugin` 与 Rspack 内置 `SwcJsMinimizerRspackPlugin`（`packages/rspack/src/builtin-plugin/SwcJsMinimizerPlugin.ts`、`crates/rspack_plugin_swc_js_minimizer/src/lib.rs:195-295`）的成功范式，在 Rspack 4.0 中将「声明式过滤 + 单资产纯变换 + 伴随文件产出 + 框架级缓存与多核调度」提炼为一等公民的**通用资产后处理接口**：

```ts
export interface AssetPostProcessorOptions<T = Record<string, unknown>> {
  /** 处理器唯一标识（参与持久化缓存命名空间与 ContentHash 计算） */
  name: string;

  /**
   * 1. 声明式前置匹配条件（全部下沉至 Rust 原生侧过滤！）：
   * 不匹配的资产 0 N-API 跨界、0 源码拷贝，直接流向下一环节。
   */
  test?: AssetConditions;
  include?: AssetConditions;
  exclude?: AssetConditions;
  /** 按资产元信息过滤（例如跳过已 minimized 资产，或仅匹配 javascript / css / asset） */
  filterInfo?: {
    minimized?: boolean;
    development?: boolean;
    hotModuleReplacement?: boolean;
  };

  /**
   * 2. 单资产后处理管线内的相对阶段（仅作用于同一个单资产的流水顺序，不再是全图全局屏障！）：
   * 例如：'additions' (Banner/Footer) -> 'optimize' (变换/插桩) -> 'minimize' (压缩) -> 'compress' (.gz/.br 派生)
   */
  phase?: 'additions' | 'optimize' | 'minimize' | 'compress';

  /**
   * 3. 可序列化的处理器配置项：
   * Rspack 自动对其计算确定性 optionsHash，自动混入目标资产的 ContentHash 与持久化缓存 Key！
   */
  processorOptions?: T;
  /** 显式缓存版本号（当外部依赖或自定义脚本升级时主动失效缓存） */
  cacheVersion?: string;

  /**
   * 4. 三选一执行后端（统一契约：只接收单个资产，绝不暴露全局 compilation.assets！）：
   * - worker: 类似 TerserWebpackPlugin `minify` 自定义函数模块路径，由 Rspack 统一托管多核 worker_threads 池并行执行；
   * - transform: 主线程异步单资产变换函数（适合轻量后处理）；
   * - (内置 Rust 插件如 SwcJsMinimizer / LightningCssMinimizer / Banner / Compression 直接在 Rust Rayon 线程池内零拷贝执行同一契约)
   */
  worker?: string;
  transform?: (
    input: SingleAssetInput,
    options: T,
  ) => Promise<SingleAssetOutput> | SingleAssetOutput;
}

export interface SingleAssetInput {
  /** 逻辑资产路径（定最终 [contenthash] 前的稳定模板名或资源名） */
  filename: string;
  source: Uint8Array | string;
  sourceMap?: string;
  info: Readonly<AssetInfo>;
}

export interface SingleAssetOutput {
  /** 变换后的主资产内容（若仅派生 .gz 等伴随文件而不改原文件，可省略或原样透传） */
  source?: Uint8Array | string;
  /** 变换后的局部 SourceMap（由 Rspack Rust 侧自动与上游 SourceMap 高性能链式合并） */
  sourceMap?: string;
  /** 更新后的 AssetInfo（如标记 minimized: true） */
  info?: Partial<AssetInfo>;
  /**
   * 伴随派生资产（原生覆盖 .LICENSE.txt 注释提取、.gz / .br 预压缩文件等场景，无需调用全局 compilation.emitAsset！）
   */
  companionAssets?: Array<{
    filenameSuffixOrTemplate: string; // 如 "[file].LICENSE.txt" 或 "[file].gz"
    source: Uint8Array | string;
    info?: Partial<AssetInfo>;
  }>;
  diagnostics?: Diagnostic[];
}
```

### 4.3 该接口带来的 4 项架构级收益
1. **彻底打通 Per-Chunk 流式写盘即释放内存**：
   - 因为所有 `AssetPostProcessor` 均只依赖**当前单个资产自身**，任意非入口 Chunk 一旦在 Wave 2 完成 `.o` 链接，立刻在当前线程/Worker 流式跑完匹配它的全部 `AssetPostProcessor`（如 `Banner → SwcJsMinimizer → Gzip`）→ **对最终字节单遍算出真实 `[contenthash]`** → 异步落盘主文件与 `companionAssets` → **当场 `drop` 释放该 Chunk 的全部内存 buffer**（峰值 RSS 大幅下降）；
2. **框架统一接管持久化缓存与 `optionsHash`**：
   - 插件作者不再手写缓存逻辑：Rspack 在 Rust 侧自动以 `(processor.name, optionsHash, cacheVersion, inputEtag)` 查询内存/磁盘 `Cache`，命中直接跳过变换与跨语言调用，且修改 `processorOptions` 自动使缓存与输出 `[contenthash]` 精确失效；
3. **框架统一托管多核调度（Rust Rayon + 共享 JS Worker Pool）**：
   - 内置 Rust 处理器直接在 Rayon 上零拷贝串联；第三方重 CPU 的 JS 处理器（如自定义混淆器、SVGO、图片压缩）只需指定 `worker: require.resolve(...)`，由 Rspack 共享的 `worker_threads` 池按资产大小降序（参考 `SwcJsMinimizerRspackPlugin` 长任务优先调度）并发执行，避免每个第三方插件各自拉起一套 Node Worker 池抢核；
4. **覆盖 95%+ 现有 `processAssets` 真实用例**：
   - **代码压缩 / 混淆**（Terser / SWC / LightningCSS / JavaScriptObfuscator）→ `phase: 'minimize'`；
   - **Banner / Footer / Wrapper / SourceMap 改写** → `phase: 'additions' | 'optimize'`；
   - **提取 `.LICENSE.txt` / 生成 `.gz` & `.br` / 导出独立 `.map`** → `companionAssets`；
   - **跨多模块/多产物聚合派生新文件或全局校验** → 分流至第五节 `ModuleMapReduce` / `AssetMapReduce`；
   - **仅需文件名元数据的 `index.html` / `manifest.json`** → 分流至末尾只读 `finalizeBundle(manifest: BuildManifest)`。

---

## 五、跨对象并发聚合原语：类 Hadoop MapReduce 模型（`ModuleMapReduce` & `AssetMapReduce`）

### 5.1 为什么并发 Bundler 必须提供显式 MapReduce 原语？
在旧 Webpack 模型中，凡是需要“从 N 个模块或 N 个产物里提取片段、汇总生成 K 个聚合文件”的插件（如全站三方协议去重 `THIRD-PARTY-LICENSES.txt`、SVG Sprite 雪碧图合并、i18n 词条提取、原子 CSS 汇总、Workbox SW 预缓存摘要），全部依赖**订阅全图命令式 Hook + 在单线程 JS 闭包里维护可变 `Map/Set`**。在多核并发 + 流式释放架构下，旧写法会撞上三大死结：**多线程共享可变闭包竞态**、**并发完成顺序漂移破坏产物确定性**、**为等末尾遍历被迫将全部源码钉死在内存里**。

引入显式的 **`Map → (Combine) → Shuffle（Rust 强制确定性排序）→ Reduce`** 并发原语，可一次性提供 4 项框架级保证：
1. **多核并行 `Map` + Worker 本地 `Combiner` 削减 99% 跨 N-API 流量**：`map` 为单对象无状态纯函数，由框架分发至共享 `worker_threads` 池（或 Rust Rayon）并行执行；可选的 `combine(key, values) -> Value` 先在**每个 Worker 线程本地内存**按 `Key` 幂等合并去重（如 2 万模块提取出几百个重复 `react@19.0.0` license，在 Worker 本地先压成 1 条），每个 Worker 结束仅跨 N-API 传输一次极小预归约批次；
2. **Rust 侧 `Shuffle` 强制兜底 100% 确定性**：无论各线程 `Map` 谁先完成，Rspack 在进入 `Reduce` 前统一在 Rust 侧按 **`(Key, 确定性来源锚点如 ModuleIdentifier / finalFilename)`** 归并排序，插件作者无需心智负担即可保证输出字节与 `[contenthash]` 100% 稳定，且不同 `Key` 之间的 `reduce(key, sortedValues)` 可继续多核并行；
3. **单向数据流保住「写盘即释放大内存」**：**铁律——`Reduce` 只能产出「新的独立聚合资产（`assets`）」或「编译诊断（`diagnostics`）」，绝不可反向修改已在 Wave 2 算完 `[contenthash]` 并写盘释放的主 Chunk 字节**；因此在 `AssetMapReduce` 中，10 MB 的 Chunk 源码流过 `map(asset)` 提取出 200 B 摘要后，**原 10 MB 大 buffer 依然当场异步写盘并 `drop` 释放**；
4. **模块级持久化缓存与 Watch `O(Δ)` 增量归约**：`ModuleMapReduce.map` 的输出直接随 `ModuleBuildResult` 落入持久化缓存；热启动或 Watch HMR 修改 1 个文件时，未改动的 99.9% 模块零成本复用缓存的 `(K, V)`，仅重算变更模块的 `map` 与受影响 `Key` 的 `reduce`。

---

### 5.2 核心接口定义

```ts
export interface MapReduceOutput {
  assets?: Array<{
    /** 支持 [contenthash]，由 Rspack 对产出的 source 自动单遍计算 */
    filename: string;
    source: Uint8Array | string;
    info?: Partial<AssetInfo>;
  }>;
  diagnostics?: Diagnostic[];
}

/**
 * 原语 A：模块级并发采集归约（挂载在 Wave 1 Make 流，map 结果自动进 ModuleBuildCache，支持 Watch O(Δ) 增量更新）
 */
export interface ModuleMapReduceOptions<K extends string, V, Opts = Record<string, unknown>> {
  name: string;
  /** Rust 原生侧前置过滤（如仅匹配 node_modules 或 /\.svg$/），不匹配模块 0 N-API 开销 */
  test?: RuleSetCondition;
  include?: RuleSetCondition;
  exclude?: RuleSetCondition;
  options?: Opts;
  /** 可选：指向独立 Worker 模块导出 { map, combine?, reduce }，由 Rspack 共享 Worker 池多核执行 */
  worker?: string;

  /** 1. Map（单模块纯函数，并发执行；仅对全图可达的活跃模块生效） */
  map?: (module: ReadonlyModuleInput, options: Opts) => Array<[K, V]> | Promise<Array<[K, V]>>;
  /** 2. Combine（可选，满足结合律/幂等性：在每个 Worker 本地按 K 预合并去重，大幅减少跨线程序列化） */
  combine?: (key: K, values: V[], options: Opts) => V;
  /**
   * 3. Reduce（框架在 Rust 侧按 (K, module.identifier) 确定性排好序后调用；不同 K 之间可并行执行！）
   */
  reduce?: (key: K, sortedValues: V[], options: Opts) => MapReduceOutput | Promise<MapReduceOutput>;
}

/**
 * 原语 B：产物级并发采集归约（挂载在 Wave 2 单资产后处理完成、即将写盘并 drop 内存 buffer 前的最后一刻）
 */
export interface AssetMapReduceOptions<K extends string, V, Opts = Record<string, unknown>> {
  name: string;
  /** Rust 原生侧按产物文件名与 AssetInfo 前置过滤 */
  test?: AssetConditions;
  include?: AssetConditions;
  exclude?: AssetConditions;
  options?: Opts;
  worker?: string;

  /** 1. Map（提取轻量摘要 V；返回后该资产的大 source/sourceMap 缓冲立即异步写盘并从内存 drop！） */
  map?: (asset: ReadonlyFinalAssetInput, options: Opts) => Array<[K, V]> | Promise<Array<[K, V]>>;
  /** 2. Combine（可选，Worker 本地按 K 预归约） */
  combine?: (key: K, values: V[], options: Opts) => V;
  /** 3. Reduce（全部匹配资产流完后，按 (K, asset.finalFilename) 确定性排序归约，产出聚合清单或预算告警） */
  reduce?: (key: K, sortedValues: V[], options: Opts) => MapReduceOutput | Promise<MapReduceOutput>;
}
```

---

### 5.3 用户实战用法示例

#### 示例 1：`ModuleMapReduce` + `combine` 本地预去重 —— 全站三方开源协议汇总（`THIRD-PARTY-LICENSES.txt`）
- **场景特点**：2 万个模块中有 1.2 万个来自 `node_modules`，归属于约 200 个 npm 包；通过 `combine` 在各 Worker 本地按 `pkg@version` 去重，跨线程传输量从 1.2 万条压到几十条，且 Watch 改业务代码时因 `node_modules` 缓存全命中实现 **0 重算**：
```ts
// rspack.config.ts
import { defineModuleMapReduce } from '@rspack/core';

interface LicenseInfo {
  name: string;
  version: string;
  license: string;
}

const thirdPartyLicensePlugin = defineModuleMapReduce<'all', Record<string, LicenseInfo>>({
  name: 'third-party-licenses',
  // Rust 侧直接滤掉所有业务源码，仅 node_modules 模块触发 map
  include: /[\\/]node_modules[\\/]/,

  map(mod) {
    const pkg = mod.packageJson;
    if (!pkg?.name || !pkg?.version) return [];
    const id = `${pkg.name}@${pkg.version}`;
    return [['all', { [id]: { name: pkg.name, version: pkg.version, license: pkg.license ?? 'UNKNOWN' } }]];
  },

  // Hadoop Combiner：每个 Worker 线程内部先把上千个同包文件的记录合并成 1 个字典，再跨 N-API 回传！
  combine(_key, dicts) {
    return Object.assign({}, ...dicts);
  },

  reduce(_key, workerDicts) {
    const merged: Record<string, LicenseInfo> = Object.assign({}, ...workerDicts);
    const sortedPackages = Object.keys(merged)
      .sort()
      .map((id) => `${id} (${merged[id].license})`);
    return {
      assets: [
        {
          filename: 'THIRD-PARTY-LICENSES.txt',
          source: sortedPackages.join('\n') + '\n',
        },
      ],
    };
  },
});
```

#### 示例 2：`ModuleMapReduce` 多桶 `Key` 分组并行 `Reduce` —— 按目录自动分包生成多张 SVG 雪碧图
- **场景特点**：不同业务域的 `.svg` 图标（`src/icons/nav/*.svg`、`src/icons/editor/*.svg`）作为不同 `Key` 分桶；框架保证同桶内 `<symbol>` 按模块 ID 确定性排序（保证 `[contenthash]` 永不因线程调度抖动），且不同桶的 `reduce` 并行生成各自雪碧图：
```ts
import { defineModuleMapReduce } from '@rspack/core';

interface SvgSymbolItem {
  id: string;
  symbolXml: string;
}

const svgSpritePlugin = defineModuleMapReduce<string, SvgSymbolItem>({
  name: 'svg-sprite-aggregator',
  test: /\.svg$/,
  include: /[\\/]src[\\/]icons[\\/]/,

  map(mod) {
    // 例如 /app/src/icons/editor/bold.svg -> group = "editor", id = "icon-editor-bold"
    const match = mod.resourcePath.match(/icons[\\/]([^\\/]+)[\\/]([^\\/]+)\.svg$/);
    if (!match) return [];
    const [, group, name] = match;
    const id = `icon-${group}-${name}`;
    const body = mod.rawSource.toString().replace(/<\/?svg[^>]*>/g, '').trim();
    return [[group, { id, symbolXml: `<symbol id="${id}">${body}</symbol>` }]];
  },

  // 框架已按 (group, mod.identifier) 排好序，且 "nav" 与 "editor" 两个桶并行 reduce！
  reduce(group, sortedSymbols) {
    const svg = [
      '<svg xmlns="http://www.w3.org/2000/svg" style="display:none">',
      ...sortedSymbols.map((s) => s.symbolXml),
      '</svg>',
    ].join('');
    return {
      assets: [
        {
          filename: `sprites/${group}.[contenthash:8].svg`,
          source: svg,
        },
      ],
    };
  },
});
```

#### 示例 3：`AssetMapReduce` 趁大 Buffer 释放前提取摘要 —— Workbox 预缓存清单 + 产物体积门禁
- **场景特点**：需要读取压缩后的**最终产物字节**计算自定义 SHA-384 完整性摘要并检查单包体积上限；`map(asset)` 仅返回 ~120 B 的元数据对象，**原 Chunk 数 MB 的 JS buffer 随后立刻异步写盘并从内存释放**，全程不堆积峰值 RSS：
```ts
import crypto from 'node:crypto';
import { defineAssetMapReduce } from '@rspack/core';

interface PrecacheEntry {
  url: string;
  size: number;
  integrity: string;
}

const workboxAndBudgetPlugin = defineAssetMapReduce<'precache', PrecacheEntry, { maxAssetBytes: number }>({
  name: 'workbox-precache-and-budget',
  test: /\.(js|css|wasm)$/,
  exclude: /\.map$/,
  options: { maxAssetBytes: 500 * 1024 },

  map(asset) {
    const hash = crypto.createHash('sha384').update(asset.source).digest('base64');
    // 返回这 100 多字节后，asset.source 大缓冲立刻进入写盘队列并从内存 drop！
    return [[
      'precache',
      {
        url: `/${asset.finalFilename}`,
        size: asset.byteLength,
        integrity: `sha384-${hash}`,
      },
    ]];
  },

  reduce(_key, sortedEntries, { maxAssetBytes }) {
    const diagnostics = sortedEntries
      .filter((e) => e.size > maxAssetBytes)
      .map((e) => ({
        severity: 'warning' as const,
        message: `Asset ${e.url} (${(e.size / 1024).toFixed(1)} KB) exceeds budget ${(maxAssetBytes / 1024).toFixed(0)} KB`,
      }));

    return {
      diagnostics,
      assets: [
        {
          filename: 'precache-manifest.[contenthash:8].json',
          source: JSON.stringify(sortedEntries, null, 2),
        },
      ],
    };
  },
});
```
