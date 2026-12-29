# codeweb Tier 4：内存线性占有（路径 B）线性化设计

> 对象：issue `c2j/codeweb#202` 路径 B。当前基线 `main` = `2fc2b9a`（Tier 3 P2），`v0.9.13`，`STORE_VERSION = 17`（`src/graph/store.rs:56`）。
> **进度补记（2026-12-28）**：上句为成文日期快照。§4/§5（4b 全链 + 4c-1/4c-2）与 4a（#213）、4c-3a（#214）、4c-3b（#215，合并后账本实测中位 1,075 MB）、4c-3c（#216）均已落地 main，`STORE_VERSION = 19`，4c-2 实测见 §9.2c；5a-1 已落地 `af84fa4`（PR #217）、5a-2 已落地 `bef4279`（PR #218，落地勘误见 §11.7）、5a-3 已落地 `ba7f61c`（PR #219，落地勘误见 §11.7）、处置 A（save 后删容器）勘误见 §11.7；4d-1（v20 分节信封，STORE_VERSION 19→20）已落地 `ee67b0e`（PR #221，勘误见 §11.7）；5b-1（两层常驻索引 = v20 追加节 8/9 + `ResidentIndexes` serving 视图）已落地 `2bdcc15`（PR #222）；5b-2（mcp/serve 惰性水合 = `ServingStore` 常驻启动视图 + GRAPH decode-once + 缺层回退 eager）已落地 `63e6a8f`（PR #223，落地记录见 §11.7）；注清（#219 注 1/2 + #220 注 1/2/3 落地，#218 注 1/4/5 随归家关闭，落地记录见 §11.7）已落地 `87d953d`（PR #224，落地记录见 §11.7）；5e（水位验收夹具矩阵 + harness `docs/ledger/waterline.sh` 入库，条款 2/3/4/5/6 判定，落地记录见 §11.7）已随 PR #225 落地；4d-2/4d-3 尚未开工。
> 本文只设计 **4b / 4c / 4d**。4a（硬上限守卫）与 4e（大项目验收夹具）仅在 §1.3 与 §9 作为范围边界出现。
> **2026-12-28 口径修订**：#202 的关闭条件已从「线性低常数」改为「有界水位」（见 issue 正文修订节与本文 §11）。§9.2/§9.3 的线性绝对线（≤1,052 MB、≤60 MB/千文件、≤ store×2）**降级为阶段性中间门禁**，不再是路径 B 的关闭判据；Tier 5（5a/5b）才是关闭条件。
> 命名遵循 `docs/plans/` 既有惯例（中文正文 + 英文标识符原样保留）。

## 1. 背景与验收映射

### 1.1 为什么 #202 仍然 open

路径 A（O(N²) 挂起）已由三个 PR 关闭（`81433ca` Tier 1 / `33e059a`+`b42b8cb` Tier 2 / `a779ae1`+`2fc2b9a` Tier 3）。评审保留 issue 的理由是路径 B（内存线性占有）只得到改善：

| 指标（评审实测） | Tier 1 前 | 当前合并态 |
|---|---:|---:|
| 全量 init 峰值 RSS（14,616 文件 / 263 MB 源码） | 2,235 MB | 1,854 MB（−17%） |
| `store.bincode` | 398 MB | 261 MB（−35%） |
| 单文件编辑 analyze | 22.8 s / 2,054 MB（全量重建） | 3.5 s / 719 MB（真增量） |
| `mcp` 冷启动 | — | 1.09 s / 1,161 MB ≈ **store × 4（未解决）** |

规模外推（评审实测）：2× 合并语料 29,232 文件 → init 27.0 s / 1,949 MB；合成 128k 文件（448,498 节点 / 1,151,993 边）→ init 10.6 s / 2,311 MB，增量 13.6 s / 1,523 MB，`mcp` 冷启动 1.09 s / 1,161 MB（store 289 MB × 4）。

### 1.2 验收条目 → 本文小节映射

| 评审硬性验收 | 子项目 | 本文 | 落点 |
|---|---|---|---|
| **硬上限守卫** | 4a | ✗ 不设计 | §1.3 / §9.1 |
| **常驻大头按需化** | 4b + 4c | ✓ §4 + §5 | `body_sql` / `column_analysis` 入 sidecar |
| **加载路径亚线性** | 4d | ✓ §6 | 分节信封 + 骨架/权重分离 + 索引分层 |
| **大项目验收点** | 4e | ✗ 不设计 | §9.4 |

### 1.3 范围边界

- **4a** 是独立小 PR：新增 `CODEWEB_RSS_LIMIT_MB`（默认由物理内存推导），越限时**主动优雅终止并输出可执行建议**，消除"无 panic、无日志、被内核杀掉"。只加 warn-only 的 `CODEWEB_RSS_WARN_MB` 不满足验收——该开关已存在（`src/project/runtime.rs:16-17`，`DEFAULT_RSS_WARN_THRESHOLD_MB = 2048` 是**固定值、不随物理内存缩放**），它的提示文案（`rss_warning_message` `src/project/runtime.rs:127-142`）已包含"缩小扫描范围 / `analysis.sql_chunk_size` / 拆分语料"三条建议，可直接复用为 4a 的终止文案。
  - **默认阈值 = W（2026-12-28 水位口径，取代原「物理内存 ~75%」）**：`min(2048 MB, ⌊物理内存 × 25%⌋)`，16 GB 机 → **2,048 MB**，与 §11.2 的 W **同源推导**（单一推导函数）。语义从"贴着 OOM 线兜底（留 25% 给页缓存，防逼进 swap 后由 OOM killer 收尾）"改为"水位封顶，宁可提前优雅终止换平坦度"——旧 75% 论证仅在**用户显式给 `CODEWEB_RSS_LIMIT_MB`** 时保留其含义：显式值原样生效，不叠加任何百分比。
  - **需要一个物理内存探测点**（仓内目前只有 RSS 探测、没有总内存探测，已核实 `src/` 无 `MemTotal`/`hw.memsize` 引用）：Linux 读 `/proc/meminfo` 的 `MemTotal`，macOS 走 `sysctl -n hw.memsize`。macOS 用 `std::process::Command` 与既有 `current_rss_bytes()` 在 mac 上 `ps -o rss= -p <pid>`（`src/project/runtime.rs:100-111`）同口径 —— **零新增依赖、零 `unsafe`**，也不需要新 feature flag。取不到总内存时退回固定 2048 MB 并在文案里说明"未能探测物理内存"。
  - **覆盖面含 `mcp` / `serve`**，不只是 `analyze`：验收表里 1,161 MB 那一行是 `mcp` 冷启动，4a 只在 analyze 生效等于没覆盖它。检查点放在既有 `log_stage_metrics` 的调用节奏上（analyze 各 stage）+ `mcp`/`serve` 加载 store 后的首次探测。
  - 测试除 `should_terminate_with_advice_on_rss_limit` 外，**必须再加 `should_leave_store_intact_when_rss_limit_terminates`**（落地时两目标合并为一条复合名顺序测试，见 §9.1 落地勘误）：越限终止后 `.codeweb/` 里不得留下半成品（`.tmp` 文件、被截断的 store），且下次启动仍能正常加载或明确报版本不符。终止路径不得走 `panic!`/`unwrap`（AGENTS.md：库代码不用 panic 做控制流）——返回 `Err` 并由 CLI 统一 `ExitCode`。
- **4e** 是验收夹具（16 GB 机器 / ~80k `.sql` / 1.5 GB 源码跑通 init 且可 mcp 查询、进程退出码 0），不含新代码路径。

### 1.4 本文必须守住的硬约束

1. **持久化布局 feature 无关**（项目记忆规则 `codeweb GraphStore 持久化布局 feature 无关不变量`；代码依据 `src/graph/store.rs:41-49` 的 v16 说明 + `src/graph/mod.rs:955` 的守卫测试 + `src/graph/store.rs:2144-2171` 的 `StoreStats` 注释）：任何参与序列化的字段/变体一律不得加 `cfg(feature = ...)`。**新增的 `SidecarRef` 与 `read_tables` 内联字段同样受此约束**，`analyze` / `mcp` / `serve` / `jsp` / `search-sql-v2` 任意组合下布局字节级一致。
2. **确定性（issue #175）**：sidecar 记录顺序必须是图 slot 顺序的纯函数（`project/mod.rs:228-236` 的确定性注释、NDJSON 导出字节一致）。
3. **`ensure_consistency` 在健康 store 上必须是 no-op**（Tier 2 P1 修复 `b42b8cb`，`src/graph/store.rs:723-743`）——4d 的惰性索引不得把它变成每次启动都重建。
4. **STORE_VERSION 阶梯**：本文每处布局变更都 bump（18 → 19 → 20），拒绝旧 store 的路径复用 `CodeWebError::StoreVersionMismatch`（`src/error.rs:73-82`，其建议命令是 `codeweb analyze -p <root>`，不是 `codeweb init`）。
5. AGENTS.md：TDD Red→Green→Refactor；库代码禁 `anyhow` / `unwrap` / `expect` 控制流 / `panic!`；**新增运行时依赖、`unsafe`、新 feature flag 属 Ask first**——本设计因此刻意不引入 `memmap2`、不使用 `mmap`（见 §3.5、§6.6）。

## 2. 现状量化

### 2.1 度量方法（实测，非估算）

为避免 3 分钟以上的 workspace 编译，我没有跑 `cargo`，而是**按 wire 的精确定义手写了一个 bincode 解码器**（Python `struct`，`python3 -I -` 直读，不落盘任何文件），在真实 store 上逐字段走流，以**全流对齐**（图段结束位置恰好等于后续段起始、最终消费偏移恰好等于文件大小）作为解码正确性证明。

- 样本 **S1**：`fluxgauss-verify16/extracted_dg/.codeweb/store.bincode`，`STORE_VERSION = 16`，project `fluxgauss-verify16-dg`，567 个 `.sql`，988 节点 / 4,826 边 slot，10,671,933 B。
- 样本 **S2**（评审补充要求 1，本文原来的 `[估算]` 已被它替换）：`/tmp/codeweb-issue202-bench/runs/tier3-tip/.codeweb/store.bincode`，`STORE_VERSION = 17`，**交付语料本体 14,616 个 `.sql`**（只读，未改动交付目录），43,436 节点 / 286,324 边 slot，282,701,810 B。
- 解码器验证链：① 先用 S1 复现已有的 §2.2–§2.4 全部数字 → **63 checks / 0 mismatches**；② 由 `git show 33e059a^:src/graph/store.rs` 与 HEAD 对比得出 v16→v17 的**唯一 wire 差异是 `GraphStore` 字段表**（7 个派生索引改 `#[serde(skip)]`、`file_edges`/`reverse_deps` 删除），`graph/mod.rs`、`parser/extractor.rs`、`predicates.rs`、`routine.rs`、`fingerprint.rs`、`graph/key.rs` 两个 commit 之间**逐字节相同** ⇒ 同一解码器可直接用于 v17；③ 在 S2 上跑，最终消费偏移 **282,701,810 == 文件大小**、`graph_end` == 首个非图段起点、`node_holes` = 0、`edge_bound` = live slot ⇒ 对齐成立。
- 独立交叉核对（不依赖解码器自证）：解出的 manifest 段 **4,041,576 B == 磁盘上 `store.bincode.manifest` 的实际大小**；manifest 条目 **14,616 == `.sql` 文件数**；`routine_parameters` 条目 **20,596 == Procedure+Function 节点数**；`sql_fingerprint_index` 条目 **125,373 == body fragment 数**。四项全中。
- S1 是 view/DDL 密集的小切片，**占比与 S2 差得很远**（见 §2.6 的对照表）；本文凡引 S1 比例处都已补上 S2 实测值。
- **口径约定**（复现必需，S1/S2 同法）：图段 = 绝对结束偏移（13 B 头 + 49 B meta + 图字节）；节点/边 payload = 变体字段字节之和（`Σ bytes[v] − 4×count`，变体 tag 与 slot 的 9 B 计入 framing）；`body_sql` = `Vec` 载荷（含 8 B 前缀）**加上**无 body 的 routine 节点的空 `Vec` 前缀（S1 为 41 个）；`column_analysis` = 结构体字节 + **全部** `Option` tag（含 `None` 的 1 B）。
- 格式依据（vendor 源码核对）：bincode 1.3.3 `LegacyEncoding` = LE + `FixintEncoding`（自然宽度，`usize`→`u64` 8 B）+ `U32` variant tag + `Option` 1 B tag + seq/map 长度 8 B + string 8 B len；`bitflags` 2.10 非 human-readable = 原始 bits（`AccessMode: u8` = 1 B）；`petgraph::Graph` 序列化 = `collect_seq_exact`，节点**无 Option tag**、`node_holes` 恒为空、每边 = `u8(1)` tag + `u32 src` + `u32 dst` + `E`（`petgraph-0.7.1/src/graph_impl/serialization.rs`，见 §6.2）。
- 解码器与产物：`/tmp/codeweb-v17-wire/`（`wire_v17.py`、`validate_s1.py`、`derive.py`、`gen_tables.py`、`s1.json`、`s2.json`、`RESULTS.md`）。

### 2.2 磁盘字节分布（S1，实测）

| 项 | 字节 | 占文件 | 占图段 |
|---|---:|---:|---:|
| 文件总计 | 10,671,933 | 100% | — |
| 图段（graph） | 8,576,417 | 80.4% | 100% |
| ├ 节点 payload | 2,167,026 | 20.3% | 25.3% |
| ├ 边 payload | 6,342,611 | 59.4% | 74.0% |
| └ framing（计数/EdgeProperty/tag） | 66,780 | 0.6% | 0.8% |
| 非图段（v16 持久化索引 + manifest + side tables） | 2,095,516 | 19.6% | — |

节点变体（988 个，holes = 0）：Procedure 218 / 1,451,227 B、Table 381 / 513,677 B、Function 105 / 96,630 B、View 67 / 63,118 B、BuiltinFunction 88 / 19,333 B、Package 81 / 17,314 B、Sequence 27 / 3,584 B、Unresolved 20 / 1,741 B、MaterializedView 1 / 402 B。

边变体（4,826 slot，全部 live）：**DependsOn 308 / 3,422,004 B（图段 39.9%，均 11,110 B）**、**TableAccess 1,125 / 2,339,958 B（27.3%，均 2,080 B）**、AnchorsOn 1,360 / 277,947、UsesBuiltinFunction 957 / 169,959、DirectCall 740 / 134,539、UsesSequence 61 / 10,676、ContainsRoutine 275 / 1,100（均 4 B）。

### 2.3 评审点名的两块常驻大头（实测）

| payload | S1 字节 | S1 占图段 | S2 字节（v17 交付语料，实测） | S2 占图段 | S2 占文件 | 载体 |
|---|---:|---:|---:|---:|---:|---|
| `body_sql` | 1,469,334（Procedure 1,397,612 + Function 71,722） | 17.1% | **86,248,777**（Procedure 84,525,365 + Function 1,699,188） | **35.87%** | **30.51%** | `Node::Procedure/Function`（`src/graph/mod.rs:459-478`，元素类型 `ProcedureBodySql{sql_text,kind,line}` 在 `src/graph/mod.rs:452-457`） |
| `column_analysis` | 5,504,266 | **64.2%** | **97,736,000**（TableAccess 82,042,861 + DependsOn 15,614,458） | **40.65%** | **34.57%** | `Edge::TableAccess`（`src/graph/mod.rs:806`）**与** `Edge::DependsOn`（`src/graph/mod.rs:811`） |

⇒ **交付语料上两者是 53 : 47，不是 S1 显示的 75 : 25。** 这直接改变了 4b/4c 的优先级判断：4b 一步就搬走文件 **30.5%** 的字节（原按 S1 外推只有 ~14%），而 §9.2 里「常驻 payload 归零」这条的两半收益比初稿预估均衡得多。

`column_analysis` 按字段的字节分布（S1 实测，降序）：`column_mappings` 3,822,669（图段 44.6%）、`column_refs` 894,536、`select_into` 155,576、`hard_filters` 141,336、`join_conditions` 129,778、`insert_columns` 126,466、`alias_map` 100,372、`read_tables` 43,870、`enum_mappings` 41,503、`update_columns` 24,378、`cross_table_equalities` 22,349。

> 原列表末项「结构头 11,416」在复核中**不可复现**：按 §2.1 的口径，S1 的 CA 结构内 framing 是 **1,433 B**；11,416 = 1,427 个 map × 8 B 长度前缀，是 §5.3-7 讨论空容器开销时用的另一个作用域，两处此前混用了标签。S2 上同类数字见 §2.6 的 CA 内部 framing 分解。

**presence（S1 实测）**：TableAccess 1,125/1,125 带 analysis；DependsOn 302/308 带 analysis；`read_tables` 在全部 1,125 条 TableAccess 上均为 `Some`。剥离 analysis 后裸边：TableAccess 211,885 B = **188 B/边**，DependsOn 45,811 B = **149 B/边**。也就是说 **DependsOn 字节的 98.7%、TableAccess 字节的 90.9% 都是 `column_analysis`**——评审点 2 的判断在字节层完全成立。

**presence（S2 实测，同一结论更强）**：TableAccess 75,519 Some / 19 None；DependsOn 3,133 Some / 10 None（合计 78,652 个 analysis）。CA 字节/边 vs 裸边字节/边：TableAccess **1,087.1 vs 127.6（CA 占 89.5%）**，DependsOn **4,969.0 vs 88.0（CA 占 98.3%）**。CA 结构体大小 min 89 / max **157,756** B，>1 kB 21,535 个、>10 kB 1,151 个、>100 kB 6 个；均值 97,736,000 / 78,652 = **1,242 B/条**。⇒ 容器侧无压力（4b-1 的单记录上限是 `u32::MAX`，实测最大值只用到 0.004%），但 **§5.3-1 的 hydrate LRU 必须按字节封顶而不是按条数**：512 条听起来很小，撞上 1,151 条 >10 kB 的分布就可能常驻几十 MB，把 4c 省下的又吃回去。落地为「LRU 总字节 ≤ 8 MB 且 ≤ 512 条」。

v17 已删的 `column_refs`(894,536) + `alias_map`(100,372) = 994,908 B（文件 9.3%）解释了 Tier 2 的 398→261 MB 的一部分；但 `column_mappings` 原样存活（写边 + view `DependsOn`，见 `src/graph/builder.rs:1279-1286`：view 的 `DependsOn` 只保留 `column_mappings`），因此 **`column_analysis` 在 v17 仍是头号持久化项**。

### 2.4 结构密度与内存放大模型

实测元素计数（S1，`column_analysis` 作用域，与 §2.1 口径一致）：`ColumnMapping` 25,931、`ColumnSource` 26,282（1.01 个/映射）、`FilterValue` 4,203、字符串 **168,638** 个（均长 **17.82 B**）、seq **56,310** 个共 **108,042** 项、`Option` tag **135,881** 个；全文件作用域则是字符串 **252,627**、seq **61,894**、`Option` tag **186,651**。

> 复核更正：初稿这里的「字符串 206,482 个均长 27.0 B、seq 58,299 个共 125,598 项、Option 161,744 个」在两个作用域里都对不上（介于 CA 作用域与全文件作用域之间，疑为走流中途的部分计数），字节列可复现、计数列不可。§2.5-② 已改用上面带作用域标签的数字。S2 全文件口径备查：字符串 5,390,301 个 / 203,836,392 B、seq 1,466,495 个 / 2,502,495 项、map 78,657 个 / 118,213 条、`Option` tag 3,060,947 个。

实测出现率（S1，`column_mappings` 内）：`target_table` Some 100.0%、`position` Some 100.0%、`expression` Some 10.5%；`kind` = Direct 89.5% / Derived 10.1% / Aggregated 0.4%；`ColumnSource` = Column 19,810 / Literal 5,238 / Variable 1,234，其中 Column 的 `table` Some 90.4%。

**同一分布的 S2 实测（345,695 个 mapping，替换初稿靠 S1 外推的 ±5pp 置信）**：`target_table` Some **100.0%**、`position` Some **100.0%**、`expression` Some **14.5%**；`kind` = Direct 85.5% / Derived 12.9% / Aggregated 1.6%；`ColumnSource` = Column 57.6% / Literal 16.5% / **Variable 25.9%（S1 只有 4.7%，5.5 倍差）** / Dynamic 0；Column 的 `table` Some 82.3%。每条 mapping 摊到 **127.9 B** CA 字节（S1：147.4 B）；`ColumnSource` 363,510（1.05 个/映射）、`FilterValue` 368,730。

**S2 的 CA 内部 framing 分解（这是 §2.5-②「短字符串/容器内联头是主因」的直接证据）**：字符串载荷 52,231,488 B = **53.48%**（均长 **16.97 B**）、定长整数/枚举 tag/bool 8,663,712 = 8.87%，其余全是"结构开销"——字符串长度前缀 24,619,976 = **25.21%**（3,077,497 个）、容器长度前缀 10,472,328 = **10.72%**（1,230,389 个 seq + 78,652 个 map，其中 **map 条目数 = 0**）、`Option` tag 1,669,815 = 1.71%。⇒ **CA 字节的 35.93% 与真实数据无关，只是 wire 侧的头；同一批头在内存里更贵（8 B → 24 B 头 + 取整堆块）。** 另：`alias_map` 与 `column_refs` 在 S2 的 75,519 条 TableAccess 上**全部为空**（各只占 0.64%，即 8 B 空容器头 × 条数），说明 Tier 2 的裁剪在交付语料上已经彻底清空这两项——4c 若把它们从 `ColumnAnalysis` 里删干净，还能再省 1,258,432 B 的头部（0.45% 文件），且不影响任何现有查询。

⇒ **初稿给的「±5 个百分点外推」不够：真实语料的 `Variable` 来源占比高出一个数量级，`column_mappings` 占 CA 的比例差约 24 个百分点。** 对 4c 的影响是正向的：`Variable` 来源多意味着列级血缘的"可静态解析"比例更低、更多查询根本不需要 hydrate 全量 mapping，inline `mapping_count` + `read_tables` 的设计（§5.2）因此更划算。

单条 `ColumnMapping` 的 wire vs RAM（**wire 实测，RAM 为 `[估算]`**，方法：按 `src/parser/extractor.rs:2165-2181` 字段表逐项算 64-bit 布局，macOS malloc 16 B quantum + 16 B header，`String` 按实测均长 27 B 归入 48 B 档）：

| 项 | wire | RAM |
|---|---:|---:|
| 内联 struct（6 字段） | 8+8 计长度前缀 ≈ 40 | 136（`Option<String>`24 + `String`24 + `Option<usize>`8 + `Vec`24 + `MappingKind`32 + `Option<String>`24） |
| `sources`（1.01 × `ColumnSource` 56 B） | 8 + 56 | 72（vec 分配）+ 80（内嵌字符串） |
| 短字符串（table/column/expression，按实测出现率） | ≈ 45 | ≈ 101 |
| 合计 | **147.0（实测均值）** | **≈ 389** |

⇒ **`column_mappings` 的内存放大 ≈ 2.65×（S1 wire 147 B 口径）**；按 S2 实测 **127.9 B/mapping** 重算，同一条 RAM ≈ 389 B 不变（RAM 由字段表决定，与语料无关），放大约 **3.0×** —— 语料越"程序密集"（`Variable` 来源 25.9%、字符串更短），wire 更省而内存不省，**放大税比初稿估计的更重**。`body_sql` 因为是"少量大字符串"，放大仅 ≈ 1.15× `[估算]`（S1 wire 8+867 → RAM 24+880+24+40 = 976 B/fragment；S2 的 `sql_text` 均长 656.5 B，量级同上）。这决定了 **4b 的收益主要来自"搬走"，4c 的收益同时来自"搬走"和"不再放大"**。

### 2.5 启动 RSS ≈ store × 4 的四项假设判定

| 假设贡献者 | 判定 | 依据 |
|---|---|---|
| ① bincode `Vec` 倍增预留 | **不成立** | petgraph 用 `collect_seq_exact`，bincode 在 `deserialize_seq` 前给出精确 `size_hint`，`Vec` 一次 `with_capacity` 到位；`load_bincode` 也已是 `BufReader`+`deserialize_from` 流式（`src/graph/store.rs:1530-1617`），**不存在"整文件读进 Vec"** |
| ② 短字符串/容器的内联头放大 | **主因** | S2 实测更直接：CA 字节的 **35.93% 纯粹是 wire 侧的头**（字符串长度前缀 25.21% + 容器长度前缀 10.72% + Option tag 1.71%），真实载荷只占 62.35%（§2.4 末）。S1 侧同口径：CA 作用域 168,638 个均长 17.82 B 的字符串、56,310 个 seq、135,881 个 Option；wire 上 8 B 长度前缀，内存里 24 B 头 + 取整堆块 |
| ③ `rebuild_graph_indexes` 的 7 个派生索引 | **次主因** | `src/graph/store.rs:199-272` 单遍分配全部 7 个（`node_key_index`/`node_summaries`/`file_nodes`/`type_tag_index`/`name_index`/`schema_index`/`edge_category_index`），全部 O(节点/边)；`node_key_index` 以 `NodeKey`（含 String/PathBuf）为哈希键 |
| ④ 枚举宽度税 | **次主因** | `CodeGraph = petgraph::Graph<Node, Edge>`（`src/graph/mod.rs:847`），节点存储是 `Vec<Node<N,u32>>`，**每个 slot 恒为 `size_of::<Node>()`（受最宽变体决定）+ 8 B**（`next: [EdgeIndex;2]`），边 slot 恒为 `size_of::<Edge>() + 16 B`。仓内已有守卫 `node_enum_size_below_200_bytes`（`src/graph/mod.rs:1612-1619`）与打印点 `synthetic_100k_nodes_memory_report`（`src/graph/mod.rs:1622-1701`，`eprintln!("Node size: {} bytes", ...)`）——**4b 落地前先跑这两个测试，把 `[估算]` 换成实测** |

### 2.6 交付语料 v17（S2）实测分布 —— 替换初稿的 `[估算]` 外推

评审补充要求 1：4b-2 之前必须用全量真实语料重跑 wire 解码。已完成，S1 复核 63/63 一致后在 S2 上取到**字节精确**结果（对齐证明见 §2.1）。

| 项 | 字节 | 占文件 | 占图段 |
|---|---:|---:|---:|
| 文件总计 | 282,701,810（269.6 MiB） | 100.00% | — |
| 头 + `GraphStore` meta | 46 | 0.02% | — |
| **图段** | **240,428,237** | **85.05%** | 100% |
| ├ 节点 payload | 105,979,323 | 37.49% | 44.08% |
| ├ 边 payload | 130,552,884 | 46.18% | 54.30% |
| └ framing（节点 tag 173,744 + 边 tag 1,145,296 + slot 9 B × 286,324 + 图计数 28 + 头 46） | 3,896,030 | 1.38% | 1.62% |
| **非图段合计** | **42,273,573** | **14.95%** | — |
| ├ `procedure_predicates` | 16,671,457 | 5.90% | — |
| ├ `sql_fingerprint_index` | 13,492,342 | 4.77% | — |
| ├ `routine_parameters` | 8,047,638 | 2.85% | — |
| ├ manifest 段 | 4,041,576 | 1.43% | — |
| └ `lock_clause_index` | 20,560 | 0.01% | — |

节点侧：43,436 节点 / holes 0；**Procedure 18,441 个 / 88,109,251 B（图段 36.62%，4,773.9 B/节点）**，其中 **96.02% 是 `body_sql`**（剥掉 body 后 Procedure 只剩 190.3 B/节点）；Table 9,315 / 12,466,713、Index 9,493 / 2,131,230、Function 2,155 / 2,103,715、View 1,190 / 923,544、Package 1,715 / 273,229，其余变体合计 < 0.15%。未出现的变体（0 个）：MappedStatement、JavaSql、JavaMethod、JavaClass、Trigger、Type、Event、Custom、JspPage、JspSql。

边侧（286,324 slot，**dead/None slot = 0**）：TableAccess 75,538 / 92,735,990 B（图段 38.57%）、DependsOn 3,143 / 15,935,126（6.63%，**5,070 B/边**）、AnchorsOn 66,604 / 10,166,161、UsesBuiltinFunction 70,823 / 8,942,631、DirectCall 37,205 / 4,846,521、ContainsRoutine 19,415 / 252,395。

**dead slot = 0 这个事实顺手确认了 §6.4 的 `EDGE_SKELETON` 尺寸**：12 B × 286,324 = **3,435,888 B**，且没有"死槽压缩"可捡——骨架段就是全量。

`body_sql` 的细分（S2 vs S1，全部实测）：

| 量 | S2 | S1 |
|---|---:|---:|
| 口径总量 | **86,248,777**（30.51% 文件 / 35.87% 图段） | 1,469,334 |
| 可搬走的 `Vec` 载荷（含 8 B 前缀） | 86,224,553 | 1,469,006 |
| 其中 `sql_text` 载荷 | 82,305,113 | 1,415,541 |
| fragment 数 / 携带者数 | **125,373 / 17,568**（Proc 15,807 of 18,441；Func 1,761 of 2,155） | 1,694 / 282 |
| fragment/携带者 · `sql_text` B/fragment | 7.14 · **656.5** | 6.01 · 835.6 |
| `SqlFragment` 定长部分（31 B × frags） | 3,886,563 | 52,514 |
| 每携带者 min / max / >10 kB | 37 / **1,294,589** / 1,806 | 85 / 244,368 / 25 |
| `kind` 直方图 | SELECT 72,741 · INSERT 24,878 · UPDATE 10,915 · DELETE 9,540 · SQL 6,956 · MERGE 343 | SELECT 1,071 · UPDATE 247 · INSERT 221 · SQL 89 · DELETE 52 · MERGE 14 |

⇒ 最大单个 body_sql 记录 **1,294,589 B（1.23 MB）**，1,806 个携带者 >10 kB。这再次说明按字节封顶的 hydrate 缓存对 4b 也必要（同 §2.3 末）。

**初稿 `[估算]` 与实测的差（诚实记账）**：

| 量 | 初稿估算 | S2 实测 | 偏差 |
|---|---:|---:|---|
| `store.bincode` | 261 MB | 269.6 MiB | +3.3%（口径：MiB） |
| `body_sql` | ≈ 40 MB | **82.2 MiB** | **+105%** |
| `column_analysis` | ≈ 123 MB | **93.2 MiB** | **−24%** |
| CA : body | 75 : 25 | **53 : 47** | 主次反转 |
| `column_mappings` 占 CA | ≈ 69.5% | **45.29%**（TA 内 35.16% / DO 内 98.54%） | −24 pp |

CA 字段级降序（S2，占 CA）：`column_mappings` 44,230,017 = **45.29%**、`select_into` 15,216,032 = 15.58%、`hard_filters` 11,113,268 = 11.38%、`join_conditions` 8,910,401 = 9.12%、`enum_mappings` 6,176,741 = 6.32%、`insert_columns` 4,352,156 = 4.46%、**`read_tables` 3,843,413 = 3.94%**、`update_columns` 1,282,584 = 1.31%、`cross_table_equalities` 1,274,275 = 1.30%、`alias_map` / `column_refs` 各 629,216 = 0.64%（两者在 S2 **全部为空**）。

⇒ §5.2 的「`read_tables` 内联」在 S2 上的成本是 **3,843,413 B / 75,519 = 50.9 B/边**（S1 估的 39 B/边），仍然远小于整条 CA 的 1,087 B/边，结论不变；但 `column_mappings` 单项只占 CA 的 45%（不是 70%），意味着 **4c 若只裁 `column_mappings` 拿不到预期的一半收益**，必须整条 `ColumnAnalysis` 入 sidecar（本设计的做法）。

### 2.6b 4b+4c 之后的两文件拆分（**推断**：S2 实测字节 × 本文的内联/记录形状，未编译未运行）

| 文件 | 字节 | 说明 |
|---|---:|---|
| `store.bincode` | **104,658,023**（99.8 MiB） | 今日文件的 **37.02%**（初稿估 37.5%，聚合巧合接近，内部构成已按实测重写） |
| `store.bincode.records` | **180,582,707**（172.2 MiB） | 64 B 文件头 + 96,220 × 8 B 记录头；kind1 86,365,097 / kind2 78,806,733 / kind3 15,410,813 |
| 磁盘合计 | **285,240,730** | **+0.90%**（见 §3.7 的更正） |
| 记录数 | 96,220（body 17,568 / CA 75,519 / DO-mappings 3,133） | 均值 1,877 B |

推导：body 86,224,553 → 17,568 × 24 B 内联 = 421,632（净减 85,802,921）；CA(TA) 82,118,380 → 75,519 × 21 B = 1,585,899 + `read_tables` 3,840,280 留在内联（净减 76,692,201）；CA(DO) 15,617,591 → 3,133 × 21 B + 3,133（净减 15,548,665）。

> 上式的 24 B / 21 B 是**内联字段宽度合计的占位**（body：`SidecarRef` 12 + `fragment_count` 4 + `total_bytes` 8；CA：`SidecarRef` 12 + `mapping_count` 4 + `edge_kind_tag` 1 + 变体 tag 4），4b-2 / 4c-1 定稿结构体后必须按 `bincode` 实际编码宽度重算一遍；两者对总量的影响 < 0.6 MB，不会推翻 §3.7 的 +0.90% 结论，但 §9 的验收表要用重算值，不要沿用这里。
>
> **4b-2 已重算 body 侧（实测，非手算）**：`total_bytes` 定稿为 `u32` 而非占位假设的 `u64`，加 4 B 变体判别码 ⇒ `BodySqlSlot::Stored` 的 bincode 宽度 = **24 B**（判别码 4 + `SidecarRef` 12 + `fragment_count` 4 + `total_bytes` 4），常驻 `size_of::<BodySqlSlot>()` = **32 B**（8 字节对齐后的填充）。对 S2 的 20,596 个 routine：占位口径 24 B（12+4+8）与定稿口径 24 B 相同 ⇒ 上表的 86,224,553 → 421,632 B 换算**不变**，§3.7 的 +0.90% 与 §9 的磁盘验收线原样沿用。宽度由守卫测试 `guard_body_sql_slot_variant_indices`（`src/graph/mod.rs`，`bincode::serialized_size(&Stored) == 24` 且 `size_of::<BodySqlSlot>() <= 32`）钉死，改字段必须显式 bump `STORE_VERSION`。CA 侧待 4c-1 定稿后同法重算。

**4b-2 实测回填本表（推断 → 实测，仅 body 侧）**：同一次 `init` 产出的两个文件为 `store.bincode` **196,911,038 B** + `store.bincode.records` **86,365,161 B**（§9.2b）。对上表的推导逐项校验：

- `store.bincode` 净减 **85,790,772 B**（282,701,810 → 196,911,038）vs 推导 85,802,921 → 差 **12,149 B（0.014%）**。差值来源：推导按 20,596 个 routine 全建 carrier × 24 B 内联，实测只有 **17,568** 个非空 slot 建 carrier（§4.2 空 body 不落记录），其余为空 `Inline`（4 B 长度前缀）。
- `records` 实测 86,365,161 B vs 推导 kind1 86,365,097 B → 差 **64 B**，即文件头单列与否；区域字节（`records_len` = 86,365,100）与推导一致到 3 B 以内。
- 剩余待 4c 拿走的份额 = 196,911,038 − 本表终值 104,658,023 = **92,253,015 B**，与 §2.6 的 `column_analysis` 图段占比自洽。
- 磁盘合计 +0.20% 实测 vs §3.7 修正后的 +0.90% 预算：4b-2 只搬 body，CA 侧的 8 B 记录头与 mapping 拆分尚未发生，因此**此处 +0.20% 不是 §3.7 那行的复核结论**，4c-1 须另测合计是否仍 ≤ +1%。

### 2.6c 仍然只能 `[估算]` 的量

**4b-2 已闭合（实测）**：

```
$ cargo test --features full -- node_enum_size_below_200_bytes synthetic_100k_nodes_memory_report -- --nocapture
Node size: 192 bytes
Edge size: 80 bytes
```

即 §2.5-④ 的枚举宽度税取真值 `size_of::<Node>()` = **192 B**、`size_of::<Edge>()` = **80 B**（守卫 `node_enum_size_below_200_bytes` 通过，192 < 200）。换算：

- §6.3 的节点槽预算 `448,498 × (size_of::<Node>() + 8)` = 448,498 × **200 B** = **89,699,600 B（85.5 MiB）**，落在原 `≤ 93 MB` 上界内。
- 边槽 `1,151,993 × (80 + 16)` = **110,591,328 B（105.5 MiB）**（128k 合成语料的 `edge_bound`，见 §2.6 末的规模行）。
- 4b-2 的 `Vec<ProcedureBodySql>` → `BodySqlSlot` 让 `body_sql` 字段从 24 B 变 32 B，但 routine 变体不是 `Node` 的最宽变体（`Procedure` 其余字段 + 最宽变体决定 192 B），**枚举宽度未变**；该字段的常驻收益因此来自 payload 本体（S2 实测 86,248,777 B）离开 `Node`，而不是槽位变窄。

§2.4 的 RAM 列与 §6.5 的预算分解按上述真值口径记账；`mcp` 冷启动的实测常驻仍以 §9.3 的采样为准。

### 2.7 实测 / 推算 分界声明

- **实测**：§2.1–§2.4 的 S1 全部字节与计数（63/63 复核一致）、**§2.6 的 S2 交付语料 v17 全部字节与计数（字节精确对齐 + 四项独立交叉核对）**、§1.1 的评审指标（来自任务书转述的评审数据）。
- **推断**：§2.6b 的两文件拆分（实测字节 × 本文形状，未编译）、§2.4 的 RAM 列（布局手算 + malloc 档位假设）、§6.5 的启动预算分解。
- **~~`[估算]` 未闭合~~**：`size_of::<Node>()` = 192 B / `size_of::<Edge>()` = 80 B 已由 §2.6c 的两个既有测试取到真值（4b-2）。仍为推算的是 §2.4 的 RAM 列与 §6.5 的预算分解（malloc 行为未实测）。
- ~~**`[估算]`**：§2.6 的语料外推~~ —— **已作废**：评审补充要求 1 完成后，§2.6 改为 S2 实测，初稿的外推表与其 ±5pp 置信声明一并由实测替换（偏差见 §2.6 末的记账表：`body_sql` +105%、`column_analysis` −24%、主次反转）。

## 3. Sidecar 总体布局

### 3.1 文件与命名

沿用仓内既有 sidecar 先例：`manifest_sidecar_path()` 用**完整文件名**（`file_name()`，不是 `file_stem()`）派生 sidecar 名（`src/graph/store.rs:1522-1528`，写读入口 `save_manifest_sidecar`/`load_manifest_sidecar` `src/graph/store.rs:1466-1521`）。4b-1 已按同一口径实现：

```rust
// src/graph/sidecar.rs（新文件，已实现）
/// Sidecar path for a given store path, following the `store.bincode.manifest`
/// precedent: derived from the *full* file name, so two stores in one directory
/// can never share one sidecar.
pub fn records_sidecar_path(store_path: &Path) -> PathBuf {
    let stem = store_path.file_name().map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "store".to_string());
    store_path.with_file_name(format!("{stem}.records"))
}
```

新文件：`.codeweb/store.bincode` + `.codeweb/store.bincode.records`（同目录，随 `.codeweb/` 既有忽略规则覆盖，目录由 `src/project/mod.rs:116-120` 创建）。

> 评审纠正采纳：设计稿初稿写的是 `file_stem()` → `store.records`，与仓内先例不一致（`file_stem()` 把 `store.bincode` 削成 `store`，同目录下不同 store 会撞同一个 sidecar）。实现按先例走 `file_name()`，路径名随之为 `store.bincode.records`。

### 3.2 记录寻址：为什么三把候选 key 都不能用

| 候选 key | 结论 | 依据 |
|---|---|---|
| `NodeIndex` / `EdgeIndex` | **不可跨 save 稳定**：`Graph` 无洞（`petgraph/serialization.rs`："node_holes is always empty"），`remove_node` 是 swap-remove，`prepare_incremental_update` 因此必须**降序**删除（`src/graph/store.rs:530-534`）；任何一次删除都会重排高位 slot | 外部索引文件一旦按 index 建表，增量后全部失效 |
| `NodeKey` | **不唯一**：真实语料 43,438 节点 / 43,390 唯一 key，且 `node_key_index` 因 NodeKey 合法重复被排除出 `needs_index_rebuild`（Tier 2 P1，`b42b8cb`；`src/graph/store.rs:723-728`） | 需要额外 disambiguation，且 24–40 B/条 key 落在 sidecar 索引里反而更贵 |
| `(src_key, dst_key, tag)` 三元组 | 边侧更糟：`DependsOn`/`TableAccess` 同端点可并行多边（`write_kinds` 不同），三元组不是主键；且三元组 wire 成本 ≥ 记录本身收益 | 见 §5.1 |

**采用方案**：ref **内联在 payload 里**，无独立索引文件——

```rust
/// 指向 sidecar 中一条记录。12 B，Copy，feature 无关（禁止 cfg）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidecarRef {
    pub offset: u64, // 相对 records 区起始
    pub len: u32,    // 记录总长（含 8 B 记录头）
}
```

若未来需要"按 slot 扫描"的旁路索引，用**稠密位置数组** `Vec<(u64 off, u32 len)>`（12 B/slot，448,498 节点 = 5.4 MB）而不是哈希表（≥ 3× 且键膨胀）；本文不建该文件，因为 §6 的骨架加载已经给出 slot 顺序。

### 3.3 append-only vs rewrite-per-save

| 维度 | append-only + freelist | **rewrite-per-save（选定）** |
|---|---|---|
| 崩溃一致性 | 需 tombstone + GC；store 与 sidecar 可能引用已回收偏移 | 每次 save 全量重排，两文件同代次发布，无 orphan 记录 |
| 确定性 #175 | offset 依赖 sidecar 历史状态 → 同一图两次构建得到不同 offset，违反"纯函数"要求 | offset 是 slot 顺序的纯函数，天然确定 |
| save 写放大 | 只写增量 | **不比今天更贵**：`save_bincode` 本来就整体重序列化图（`src/graph/store.rs:1391-1464`），4b/4c 只是把同样的字节从 `store.bincode` 挪到 `store.bincode.records`，总写字节不变 |
| 增量编辑后的垃圾 | 长期累积（500 次编辑） | 无 |
| 实现复杂度 | 高（freelist 持久化 + 压缩 + 校验） | 低 |

### 3.4 崩溃一致性与代次绑定

写入顺序与既有原子写路径（`store.bincode` 用 `.{file_name}.{pid}.{seq}.tmp` + rename，Windows 下 rename 重试，`src/graph/store.rs:1391-1464`）一致：

1. 写 `.store.bincode.records.{pid}.{seq}.tmp` → `flush` → `fsync` → rename 到 `store.bincode.records`（`SidecarWriter::{create, append, finish}`，`src/graph/sidecar.rs`；`Drop` 在未 `finish` 时删临时文件，故中止的 save 不留半成品）；
2. 再走今天的 `save_bincode`（其中 `META` 段持久化 `sidecar_generation: u64` + `sidecar_digest: [u8; 16]`）。

`generation` 取 store 内单调计数（不用时钟，避免同秒覆盖）。`digest = blake3(&records_region)` 截断 16 B——**blake3 已是非 optional 依赖**（`Cargo.toml`），零新增。

若在 1、2 之间崩溃 → 新 sidecar + 旧 store：旧 store 的 generation 与新 sidecar 头部不匹配，`load_bincode` 报 `CodeWebError::SidecarMismatch`（新增 `thiserror` 变体，放 `src/error.rs`，与 `StoreVersionMismatch` 同风格、同样给出 `codeweb analyze -p <root>` 建议）→ 走 `Project::stale_store_version` 自愈重分析路径（`src/project/mod.rs:758-780`、`src/project/mod.rs:974-980`）。**绝不静默降级为"查不到 payload"**。

**`SidecarReader::open` 只做 O(1) 浅检（4b-1 已实现，与设计稿初稿的措辞有差别，以此为准）**：能否打开 + 头部 magic/version + `generation` 相等 + **头部 `digest` 字段值**等于 store 引用值 + `records_start + records_len ≤ 文件大小`。头部里存的是 digest 的**值**，浅检只比对这个值、不重算 records 区哈希——每次 `mcp` 启动都重算 ~160 MB 会把 Tier 4 省下的时间吃回去。真正的全量重算放在显式 API `SidecarReader::verify_digest()`，给 `doctor` 与测试用。因此"records 区内容被逐字节改写但长度与头部未动"这类损坏在 open 阶段不可见，会在 `read()` 解码该条记录时以 `CodeWebError::CorruptRecord { offset, .. }` 暴露（每条记录自带 `record_len` ⇒ 能定位到具体记录，不会误读邻居）。

### 3.5 读取 API：不用 mmap

```rust
// src/graph/sidecar.rs（4b-1 已实现；无 unsafe、无新依赖）
pub enum RecordKind { BodySql = 1, ColumnAnalysis = 2, ColumnMappings = 3 }   // #[repr(u32)]
pub trait SidecarRecord: Serialize + DeserializeOwned { const KIND: RecordKind; }

pub struct SidecarReader { records_path: PathBuf, file: PositionalFile,
                           header: SidecarHeader, hydrate_count: AtomicU64 }

impl SidecarReader {
    pub fn open(store_path: &Path, expected_generation: u64,
                expected_digest: &[u8; 16]) -> crate::error::Result<Self>;   // §3.4 的浅检
    pub fn read<T: SidecarRecord>(&self, reference: &SidecarRef) -> crate::error::Result<T>;
    pub fn has_kind(&self, kind: RecordKind) -> bool;   // 只查头部 kind_bits，O(1)
    pub fn hydrate_count(&self) -> u64;                 // 验收 4b/4c 的"按需"是否真的按需
    pub fn verify_digest(&self) -> crate::error::Result<bool>;   // 深检，doctor/测试用
}
```

`read` 内部：按 `records_start + offset` 定位读 `8 B 记录头 + payload`，校验 `record_len == reference.len`、`kind == T::KIND`，再 `bincode` 定宽解码；任何不符返回 `CorruptRecord { offset, .. }` 而不是邻居记录的内容。

`PositionalFile` 是 cfg 别名：unix 下就是 `File`（`FileExt::read_at` 是幂等偏移读，`&self` 即可并发）；**`#[cfg(not(unix))]` 下是 `Mutex<File>`**，因为 Windows 只提供 `seek_read`，它会移动共享文件指针，多线程并发读会互相踩。两条路径都不用 `unsafe`、都不加依赖。

`read_at` 是 `&self` + 幂等偏移读，天然线程安全，可放进 `Arc<GraphStore>`；页缓存负责热记录，**不计入进程 RSS**。被否决的替代方案：`memmap2`（新增运行时依赖 → AGENTS.md Ask first）、`libc::mmap`（`unsafe` → Ask first，且带来 §7 的 mmap 生命周期风险：store 替换后旧映射悬垂）。

### 3.6 字节布局草图

```
store.bincode.records
┌ offset  size  field ─────────────────────────────────────────────┐
│ 0       8     magic  b"CWEBRECS"                                  │
│ 8       4     format version (u32 = 1)                            │
│ 12      4     header size (u32 = 64)                              │
│ 16      8     generation (u64)  ── 与 store META 侧一致           │
│ 24      16    blake3(records)[..16]                               │
│ 40      4     record_count (u32)                                  │
│ 44      4     kind_count (u32 = 3)                                │
│ 48      8     records_start (u64, 8-byte aligned)                 │
│ 56      8     records_len (u64)                                   │
│ 64      …     padding to records_start                            │
├ records 区（每条自描述，便于损坏后逐条跳过）──────────────────────┤
│ 0       4     record_len (u32) = 8 + payload_len                  │
│ 4       4     kind   (u32: 1=BodySql 2=ColumnAnalysis 3=ColumnMappings) │
│ 8       n     payload = bincode(Fixint) of Vec<ProcedureBodySql> / ColumnAnalysis / Vec<ColumnMapping> │
└───────────────────────────────────────────────────────────────────┘
```

一条 body_sql 记录（S1 实测均值：1,694 fragment / 282 节点 = 6.0 fragment，867.4 B/fragment）：

```
00000000  38 21 00 00  01 00 00 00  06 00 00 00 00 00 00 00   !8....1.........
00000010  a4 03 00 00 00 00 00 00  53 45 4c 45 43 54 20 ...   ........SELECT
             ^record_len=0x2138   ^kind=1  ^seq len=6   ^str len=0x3a4
```

（草图为示意：首 8 B 是 `record_len`+`kind`，随后是 bincode 的 `Vec<ProcedureBodySql>` 长度前缀 8 B、每项的 `sql_text` 8 B 长度 + 字节、`kind` 字符串、`Option<usize>` tag+8 B。）

### 3.7 字节预算

| 文件 | 今天（S2 实测） | 4b+4c 后（§2.6b 推断） | 常驻? |
|---|---:|---:|---|
| `store.bincode` | 282,701,810 B（269.6 MiB） | **104,658,023 B（99.8 MiB）** = 今天的 37.02% | 是（加载后） |
| `store.bincode.records` | — | **180,582,707 B（172.2 MiB）** | **否**（按需页缓存） |
| `store.manifest` | 已有 sidecar（4,041,576 B，实测与图内 manifest 段一致） | 不变 | 部分是 |
| 磁盘合计 | 282,701,810 B | **285,240,730 B = +0.90%** | — |

> **更正**：初稿写的是"磁盘不变"。按 S2 实测字节 × 内联形状推算，落盘总量实际**多 0.90%**（+2,538,920 B），来源是记录头（96,220 × 8 B = 769,760）+ 文件头 + `read_tables`/`mapping_count`/`edge_kind_tag` 的内联重复（约 1.77 MB）。**这仍在 §9.2「磁盘不显著回退」的容忍内**，但措辞必须从"不变"改成"≤ +1%"，不能让评审按字面"不变"验收。
>
> **另一处必须核对的口径**：评审给的交付语料基线是 store **261 MB**，而本轮实测同一个 bench run 目录下的 v17 store 是 **282,701,810 B（269.6 MiB）**。两者差 ~3%，可能是语料快照或统计方式（`ls -l` vs `du -h`）不同。**§9.3 验收时以"同一次 analyze 产出的两个文件的 `stat` 字节数"为分母**，不要混用跨 run 的 261 MB。

### 3.8 STORE_VERSION 与守卫

| PR | 变更 | STORE_VERSION |
|---|---|---|
| 4b-2 | `body_sql` → `BodySqlSlot` | 17 → **18** |
| 4c-1 | `column_analysis` → `ColumnDataSlot`（+ `read_tables` 内联） | 18 → **19** |
| 4d-1/2 | 分节信封 + 骨架/权重分离 | 19 → **20** |

**阶梯已定（2026-12-26 决定）**：逐步 bump，不把 4b/4c/4d 压成单个版本号——每步只引入一类布局变更，回归可精确定位到 PR。代价是每个 bump 都要重跑一次 `codeweb analyze -p`（交付语料全量 init 27.0 s 实测，可接受），且**已发布版本的布局不得再变**。三处 bump 都复用现有拒绝路径：`peek_version`/`file_is_current`（`src/graph/store.rs:1623-1645`，只读 13 B 头）、`load_bincode` 的 magic+version 预检（`src/graph/store.rs:1558-1575`）、以及 `should_keep_persisted_enum_variants_feature_independent` 守卫（`src/graph/mod.rs:955`、`src/graph/store.rs:7432-7433` 的 `STORE_VERSION == 17` 断言需同步改为 18/19/20）。新增断言：sidecar 相关字段上不得出现任何 `cfg`（用 JSON 导出可见性验证：human-readable serde 下 `"sidecar"` 键在所有 feature 组合都存在）。

## 4. 4b `body_sql` 按需化

### 4.1 数据模型

```rust
// src/graph/mod.rs（替换 Procedure/Function 的 body_sql: Vec<ProcedureBodySql>；4b-2 已实现）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]   // 无 Copy，见下
pub enum BodySqlSlot {
    /// 构建期内联（尚未 flush）：AST 抽取与指纹/锁子句索引共享同一份数据
    Inline(Vec<ProcedureBodySql>),
    /// 已落 sidecar：常驻 32 B / 落盘 24 B
    Stored {
        sidecar: SidecarRef, // offset u64 + len u32 → 12 B（bincode 自然宽度，无需 serde(with)）
        fragment_count: u32, // 4 B：search 预筛 / stats 计数 / 上限保护
        total_bytes: u32,    // 4 B：hydration 前的内存守卫 + 截断展示（§9.1 的 4a 语义）
    },
}

#[serde(default, with = "body_sql_slot_serde")] body_sql: BodySqlSlot,   // 两个 routine 变体同此标注
```

三处与初稿不同，均以实现为准：

1. **不能是 `Copy`**：`Inline` 拥有 `Vec<ProcedureBodySql>`，`Copy` 与 Drop 冲突（初稿把 `#[derive(Copy)]` 写上去是错的，`cargo check` 直接拒绝）。Tier 4 要的是"槽位小、移动便宜"，`Clone` 已足够；槽位本身仍只有 32 B。
2. **宽度是 24 B 落盘 / 32 B 常驻，不是 20 B**：初稿漏算了 4 B 变体判别码；`total_bytes` 从 `u64` 收成 `u32`（单条 body 记录远小于 4 GiB，超限在 `flush_body_sql` 里报 `ExportError`），所以 `Stored` = 4 + 12 + 4 + 4 = **24 B**，`size_of::<BodySqlSlot>()` 因 8 字节对齐是 **32 B**。两条都由 `guard_body_sql_slot_variant_indices` 用 `bincode::serialized_size` / `size_of` 钉死（§2.6b 的换算因此不变）。
3. **需要一个 serde 桥**：初稿"无需 `serde(with)`"只对 bincode 成立。`save_json`/导出的 JSON 契约是裸数组 `"body_sql": [...]`，而 derive 会输出 `{"Stored":{...}}`；`body_sql_slot_serde` 按 `is_human_readable()` 分流——JSON 走数组（`Stored` 无法在 JSON 里指向文件，故**报错而非静默发 `[]`**，导出路径先 hydrate），bincode 1.3.3 报 `false` 走 derive。加上 `#[serde(default)]`，v17 及更早的 store 缺字段时读回 `Inline(空)`，语义与"body 已被裁剪"一致。

`Inline`/`Stored` 是枚举变体、参与序列化 ⇒ 受 §1.4-1 约束（无 cfg），且变体 index 变更必须 bump 版本 ⇒ 在守卫测试里钉死：`guard_body_sql_slot_variant_indices`。

**为什么不用评审提的另一方案"持久化 file+offset 指向源文件"**：`ProcedureBodySql.sql_text` 并非总是源码子串——`Execute` 的参数是非字面表达式时走 `format!("{:?}", ...)` 合成分支（`src/parser/extractor.rs:138`，同文件 `:704`、`:4414`、`:4570` 是同类"Debug 合成串"点），指向源文件会丢内容。专用 sidecar 无此风险。（评审纠正：初稿把这一条挂在 `src/graph/builder.rs:3928-3960` 的 `procedure_body_infos_with_fallback` 上，位置错了——合成发生在抽取器，不在图构建器。）

### 4.2 生产者与 flush 点（4b 的关键：**构建期即落盘**，直接压 init 峰值）

`body_sql` 只有三个生产点，全部在 routine 节点定稿处，且**没有任何合并语义**（不像 `ColumnAnalysis` 要 union）：

| 生产点 | 位置 | 动作 |
|---|---|---|
| 独立 `CREATE PROCEDURE/FUNCTION` | `src/graph/builder.rs:1040-1100`（slot 写入 `body_sql` 见 :1069、:1098） | 节点 upsert 前 flush |
| package item 内的 routine | `src/graph/builder.rs:2282-2320`（:2311、:2320） | 同上 |
| `upsert_routine_node` | `src/graph/builder.rs:2327-2341` | 覆盖写：新记录 append，旧 ref 随 rewrite-per-save 自然作废 |

flush 时机 = 指纹/锁子句索引建完之后（顺序不可颠倒，见 §4.3 第 1、2 行）。写入顺序 = 节点创建顺序 = 确定性成立（§1.4-2）。

**4b-2 实现把 flush 点从"构建期三处"改成了"save 时一处"（`GraphStore::flush_body_sql`，由 `save_bincode` 调用）**，理由三条：

| 初稿方案（builder 三处 flush） | 实际采用的 save 时 flush | 为什么换 |
|---|---|---|
| 每个生产点 append 一条记录 | 只在 save 时按存活图整体重排 | `upsert_routine_node` 是**首定义优先**（`src/graph/builder.rs:2327-2341` 只在目标槽为空时写入），构建期 flush 后被丢弃的定义仍会留下记录；同名 routine 在 package/独立 DDL 两处出现时，构建期 append 出的记录直接成为孤儿，只能靠额外的墓碑/GC 收尾——与 §3.3"无 freelist、无 tombstone、无孤儿"的选择冲突 |
| 生产点写侧要拿到 writer（`builder.rs` 无 store 路径上下文） | builder 只负责把片段放进 `Inline` | 传 `SidecarWriter` 进 `finalize_graph` 调用链需要新增参数与生命周期，改动面远大于收益 |
| 构建期 flush 才能压 init 峰值 | save 时 flush | init 峰值的真正大头是 `column_analysis`（S2 实测 97,736,000 B / 40.65%，且 `merge_table_access_edges` 要求全量在内存），`body_sql` 侧的峰值收益在 §5.4/4c-2 才兑现；4b-2 兑现的是**磁盘搬家 + 加载后按需**，见 §9.2 实测行 |

eager 索引因此**天然**位于 flush 之前（`from_graph` / `rebuild_graph_indexes` 之后才可能 save），两个索引入口走 `indexable_body_texts`，该函数带 `debug_assert!(!slot.is_stored(), ...)`：一旦有人把顺序改反，debug 构建立刻炸，而不是静默少索引条目。`rebuild_secondary_indexes` 与 `ensure_consistency_with_progress` 是显式重建入口，先 `hydrate_body_sql_for_reindex()` 再索引（§4.3-11）。

### 4.3 消费点逐个处置（`body_sql` 全仓 201 处，真实读取点如下）

| # | 读取点 | 现状 | 处置 | 理由 |
|---|---|---|---|---|
| 1 | `src/graph/store.rs:315-327` `index_sql_fingerprint_for_node`（Procedure） | 遍历 `body_sql` 调 `sql_match::sql_fingerprint` | **保持 eager**：在 flush 之前调用，签名不变 | 评审明确要求"必须留在 eager" |
| 2 | `src/graph/store.rs:328-340` 同上（Function） | 同 | 同 | 同 |
| 3 | `src/graph/store.rs:383-389` `index_lock_clause_for_node` | `body_sql.iter().map(\|s\| s.sql_text.as_str())` | **保持 eager**（与 1/2 同一 flush 前窗口） | 索引是 AST 派生、必须持久化（`src/graph/store.rs:50-55`） |
| 4 | `src/graph/store.rs:963` `search_by_sql`（注意：真实函数名是 `search_by_sql`，不是 brief 里的 `search_text`），其 body_sql 全扫在 `:1026-1049` | 逐节点读 `body_sql` | **改为 records 区顺序扫**：`SidecarReader::scan(kind=BodySql)` 按 1 MiB 滑窗顺序解码，边解边匹配，只回传命中节点的 slot；先走 fingerprint/lock 快路径（`src/graph/store.rs:965-990`） | 顺序读 + 页缓存友好，RSS O(window)，不 O(payload)。**4b-2 现状：仍是逐节点扫，但读取改走 `store.body_sql_for_scan(idx)`（内部 `node_body_sql` ⇒ 只为正在测的那个节点 hydrate）**，顺序扫扫描器与 §9.2 的 p95 ≤ 3 s 预算在 4b-3 兑现 |
| 5 | `src/main.rs:2999-3067` `codeweb search-sql` 打印（过滤匹配 fragment、最多 5 段） | 直接读 `body_sql` | 命中后按 slot 定向 hydrate（几十条） | 有界 |
| 6 | `src/mcp/tools.rs:640-673` `codeweb_node_detail`；`:772-799` 搜索结果详情 | 输出 `body_sql` 数组 | **lazy hydrate**，并加 `truncated: true` + `total_bytes` 提示（`total_bytes > 64 KiB` 时默认只回片段摘要）。**4b-2 已实现**：`GraphStore::body_sql_preview(idx, full)` 返回 `BodySqlPreview{fragments, total_bytes, truncated}`，`BODY_SQL_PREVIEW_LIMIT = 64 KiB` / `BODY_SQL_PREVIEW_CHARS = 400`；MCP 的 `codeweb_node_detail`/`codeweb_search_by_sql` 与 HTTP 的 `/api/v1/nodes/:id`、`/api/v1/nodes/search-sql` 新增 `body_sql_full` / `?full=` 逃生阀，截断时额外给出 `body_sql_truncated` / `body_sql_total_bytes` / 每片 `sql_bytes`，读不到容器时给出 `body_sql_error`（不再静默返回空数组），JSON 字段名与数组形状不变 | mcp 冷启动是主要受益路径 |
| 7 | `src/server/handlers.rs:165-193`（`"body_sql"` JSON 字段）、`:372-402`（properties） | 直接读 | 同 6，保持 JSON 字段名与形状不变（前端零改动） | 兼容性 |
| 8 | `src/mark.rs:185-186`、`all_body_sql` `:295-300`、匹配 `:365-371` | 借用 `&ProcedureBodySql` | **4b-2 已实现**：删除 `all_body_sql(node)`，改为 `caller_body_sql(store, idx) -> Vec<ProcedureBodySql>`（内部 `node_body_sql`，签名从借用变拥有；读不到容器时报 `mark: …` 并跳过该 caller） | `codeweb mark` 是 CLI 批处理，hydrate 成本可接受；顺序扫 §4.3-4 复用同一实现 |
| 9 | `src/graph/store.rs:868-898` `stats()` | **不读 body_sql**（纠正 brief 的"stats 需要 body_sql"） | 新增 `body_sql_fragments` / `body_sql_bytes` 由 inline 计数直接求和（O(1)/节点，无 hydrate）。**4b-2 已具备数据面**：`body_sql_fragment_count` / `body_sql_total_bytes` 对 `Stored` 也零 hydrate 作答（`should_report_body_sql_totals_without_hydration` 锁定 `sidecar_reads() == 0`），`StoreStats` 加字段本身留给 4b-3 与扫描器同批 | 给评审要的可见性，且内存中性 |
| 10 | `src/graph/store.rs:930-957` `enrich_fingerprint_index_with_variants` | **完全不碰 Procedure/Function**：只遍历 `variant_map` 的 `mapper:` NodeKey（纠正 brief） | 无需改动；补一条断言测试防止未来误改 | — |
| 11 | `src/graph/store.rs:1874-1878` `rebuild_secondary_indexes` | 需要全部 body_sql 重建两个持久化索引 | 走 §4.3-4 的扫描器，`eprintln!` 阶段计时（复用 `format_stage_metrics`，`src/project/runtime.rs`）。**4b-2 现状：`hydrate_body_sql_for_reindex()` 先整体水合再重建两个持久化索引**（流式化留到 4b-3）；`load_bincode` 不在这条路上——两个索引是 `#[serde(default)]` 持久化的，健康 store 加载后直接可用，冷启动一条 body 都不读（`should_still_index_fingerprint_and_lock_clause_before_flush` 断言 `sidecar_reads() == 0`） | 已知昂贵路径，显式化 |
| 12 | `src/export/ndjson.rs:1-160` | **从不导出 body_sql**（节点记录只有 `record/id/type_tag/type/name/schema`；边记录只有 `record/source/target/type`）——纠正 brief 的"ndjson 为兼容保持 inline" | **零改动** | — |
| 13 | `src/export/json.rs` | 不导出 body_sql（只导出 `column_analysis`，见 :297/:780-823） | 零改动（4c 处理） | |
| 14 | `GraphStore::save_json` / `load_json`（`src/graph/store.rs:1670-1709`） | serde derive 全量 dump，**隐式包含 body_sql** | 新增 `to_json_document()` 水合式序列化：遍历图 hydrate 后输出，`load_json` 读回时再走 `Inline → flush` 同一路径；否则 `--format json` 的既有消费者会看到 `{"Stored":{...}}` 而破坏 | 这是 4b 最容易被漏掉的破坏点 |
| 15 | `src/tui/app.rs` | **今天没有 body viewer**（`body_sql` 只出现在 :1226 测试夹具；:1162-1191 展示的是 `MappedStatement`/`JavaSql` 的 `sql`）——纠正 brief | 作为 4b 之后的可选项：详情面板按需 `node_body_sql()`；**不在关键路径** | — |
| 16 | dot / mermaid 导出 | 不携带 payload | 零改动（对应 brief 的"dot/mermaid skip"，实际为"本来就没有"） | |

### 4.4 与 `prepare_incremental_update` 的交互（评审点名的踩雷区）

必须显式定义的三件事：

1. **脏文件节点被驱逐**（`src/graph/store.rs:530-534` 的降序 `remove_node`、`:536-582` 的孤儿清理环）：其 sidecar 记录**不标记 freed、不就地重写**——因为 §3.3 选定 rewrite-per-save，本轮 save 会以存活图为准整体重排 records，被驱逐节点的记录自然消失。因此 sidecar 无 freelist、无 tombstone、无孤儿。
2. **边界边 stash**（`src/graph/store.rs:518-523`，`StashedBoundaryEdge { dst_node: self.graph[dst].clone(), edge: graph[edge_idx].clone() }`）：今天这里深克隆 `body_sql`（以及 `column_analysis`，见 §5.3）。4b 后 `Node::Procedure.body_sql` 变成 32 B 的 `Stored`（§4.1 实测口径），**stash 的克隆成本从 KB 级降到 32 B**——这是 719 MB（单文件增量）与 1,523 MB（128k 增量）的免费改善。
3. **重解析后 re-add**：**append 新记录，不复用旧 offset**。同一例程的 body_sql 内容通常相同，但复用 offset 需要内容哈希比对 + 变长处理，收益只有 save 时的写字节（已被 §3.3 论证不是瓶颈）。

`restore_stashed_boundary_edges` + `from_incremental_graph`（`src/graph/builder.rs:781-851+`、`src/graph/store.rs:601+`、`src/project/mod.rs:610-663`）只用 `NodeKey` 建 `key_to_idx` 映射，不读 payload，因此 4b 对其透明。

### 4.5 测试计划（TDD，先 Red）

| 层 | 测试名 | 断言 |
|---|---|---|
| 单元 | `should_keep_body_sql_accessor_equal_to_inline_across_sidecar` | 对同一图，`Inline` 形态与"flush→reload→hydrate"形态的 `Vec<ProcedureBodySql>` 逐字段相等（含 `kind`/`line` 顺序） |
| 单元 | `guard_body_sql_slot_variant_indices` | `BodySqlSlot::Inline` = 0、`Stored` = 1；扩到 `Node::Procedure` 变体 index 不变 |
| 集成 | `should_split_body_sql_into_records_sidecar_on_save` | `store.bincode` 体积下降 ≥ body_sql 占比，`store.bincode.records` 出现且 `record_count` = 携带 ≥1 fragment 的 routine 数 |
| 集成 | `should_still_index_fingerprint_and_lock_clause_before_flush` | 两个持久化索引在 4b 后条目集合与 Tier-3 基线完全一致（这是 eager 守门测试） |
| 集成 | `should_stream_scan_body_sql_for_search_by_sql` | `search_by_sql` 结果集与内联基线一致，且峰值 RSS < 阈值（用 `current_rss_bytes()`，`src/project/runtime.rs`） |
| Fuzz/鲁棒 | `should_reject_truncated_record_and_report_sidecar_mismatch` + 随机截断/翻转 records 区字节的 round-trip fuzz | 返回 `SidecarMismatch`/`CorruptRecord`，**不 panic**（AGENTS.md never 清单） |
| 兼容 | `should_hydrate_body_sql_in_json_document_export` | `save_json`/`load_json` 往返后 payload 等价，且 JSON 中仍是 `"body_sql": [...]` 形状 |

**4b-2 实际落地**（`src/graph/store.rs` 的 `mod tests`，除首条外均为本阶段新增；全部先 Red 后 Green）：

| 测试 | 锁住的行为 |
|---|---|
| `should_keep_body_sql_accessor_equal_to_inline_across_sidecar` | 同一图上 `Inline` 形态、flush 之后的 `Stored` 形态、reload 之后的 `Stored` 形态，三者 `node_body_sql` 逐字段相等（Procedure 与 Function 都覆盖）；且形态切换不改 `fragment_count`/`total_bytes` |
| `guard_body_sql_slot_variant_indices`（`src/graph/mod.rs`） | 判别码 `Inline`=0/`Stored`=1、`Node::Procedure`=0 不变；`Stored` 落盘 24 B、`size_of::<BodySqlSlot>()` ≤ 32 B；JSON 侧仍是裸数组 |
| `should_split_body_sql_into_records_sidecar_on_save` | `store.bincode` 里搜不到 body 文本字节、`store.bincode.records` 里搜得到；`peek_version` = 18；save 后不留 `.tmp` |
| `should_still_index_fingerprint_and_lock_clause_before_flush` | eager 索引条目集合跨 save+load **完全相等**，且 `load_bincode` 与 fingerprint/lock 快路径查询全程 `sidecar_reads() == 0` |
| `should_search_body_sql_after_sidecar_round_trip` | `search_by_sql` 慢路径（逐节点 hydrate）结果集与内联基线一致，两个 body 互不串台，并确实产生了记录读（`sidecar_reads() > 0`） |
| `should_hydrate_body_sql_in_json_document_export` | 70 KB 的 body 在 JSON 文档里**整段**出现（导出不截断），形状是数组；水合后 store 仍可用，下一次 save 发布 generation 2 |
| `should_repack_surviving_records_on_the_next_save` | 增量驱逐两个 carrier 后：快照携带 `carried_records`、存活节点在下次 save 前仍可读旧代次；save 后 `generation`+1、`record_count` 从 3 降到 1、被驱逐正文在容器里字节级消失 |
| `should_merge_stores_without_dangling_body_refs` | `merge` 后不留悬垂 `SidecarRef`（合并 store 无容器、body 回到 `Inline`），再 save 才重新发布 records，往返后两个 body 完整 |
| `should_refuse_to_hydrate_when_the_records_container_is_missing` | 删掉 `.records` 后 `load_bincode` 返回 `CodeWebError::SidecarMismatch` 并给出 `codeweb analyze` 修复命令，**绝不**退化成"该过程没有 SQL" |
| `should_report_body_sql_totals_without_hydration` | 图内作答的计数/字节数与内联基线相等，空 body 不发布记录，`search_nodes` 零容器读；单节点 `body_sql_preview` 恰好 1 次记录读 |
| `should_preview_a_body_over_the_limit_and_keep_the_whole_on_request` | >64 KiB 的 body 默认截到 `BODY_SQL_PREVIEW_CHARS` 且带 `total_bytes`；`full = true` 拿全文；未超限不截 |
| `should_retire_the_records_container_when_no_body_is_left` | 无 carrier 的保存必须**删掉**容器并清空 `sidecar_meta()`：rewrite-per-save 不留墓碑，也不该在 bodyless store 旁边留一个 86 MB 孤儿文件；reload 后绑定仍为空（§3.3） |
| `should_error_instead_of_exporting_an_unhydrated_body_pointer` | 容器句柄为 `None` 时三条出口全部报错而非退化：`node_body_sql` → `SidecarMismatch`、`to_json_document()` → 水合失败、直接 `serde_json::to_string(&store)` → 桥接层拒绝（`Stored` 永不以 `[]` 出厂，§4.3-14） |

4b-1 的容器层测试（`src/graph/sidecar.rs`：round-trip、代次错位、截断、越界 ref、确定性字节、12 B ref 宽度）原样保留。**三条容器层测试是本阶段新增**——4b-1 只有 API 没有调用点，接入时才暴露这些缺口：

| 测试 | 锁住的行为 |
|---|---|
| `should_copy_records_through_raw_bytes_without_reencoding` | `read_raw` + `append_raw` 的搬运是字节级的：重存后记录 payload 与原容器逐字节相同、kind 一致，且 raw 路径**不**计进水合读次数（否则 §9.2 的"按需"指标被搬运污染） |
| `should_only_report_sidecar_tmp_files_old_enough_to_be_abandoned` | `stale_tmp_paths` 只报本进程命名形态且 `modified < cutoff` 的 tmp；新鲜的与形状不符的文件不得被 `sweep_stale_tmp_files` 删掉（否则误删并发 analyze 的在写文件） |
| `should_keep_every_record_kind_within_the_kind_bits_field` | `ALL_RECORD_KINDS` 登记了每一个 `RecordKind` 且各自的 bit 互不相同——头里只有 4 B `kind_bits`，第 33 个 kind 会静默挤掉别人 |

**非永真自检（mutation matrix）**：把每条生产守卫各弄坏一处（每次只改一个 token，跑完整 16 条测试集，跑完立刻还原），14 条变异里 **13 条变红**。矩阵逐条与捕获测试名见 4b-2 PR（#208）描述；mutation harness 是一次性脚本，未入库。唯一 `MISSED` 是 `M13`（删掉 `RecordKind::bit()` 的 `debug_assert!`）：现有 kind 编号都 ≤ 32，断言今天不可能触发，属**前瞻守卫**而非可捕获行为；捕获它需要新增第 33 个 `RecordKind`，不在本阶段范围。`M03`（容器缺失时返回空 body）由 `should_error_instead_of_exporting_an_unhydrated_body_pointer` 捕获，`M01`（carrier 过滤器放宽到空 slot）由 `should_report_body_sql_totals_without_hydration` 捕获——两条都是 sibling 测试抓到而非点名的那条，这正是跑整组而不是跑单条的原因。

## 5. 4c `column_analysis` 按需化

### 5.1 边侧 key space 为何不同，以及为什么仍选内联 ref

`column_analysis` 挂在 **petgraph 边权重**（`src/graph/mod.rs:766-812`：`Edge::TableAccess{ flow_kind, modes, write_kinds, location, column_analysis }` 在 :806、`Edge::DependsOn{ ..., column_analysis }` 在 :811，**两处都有**，`Option<Box<ColumnAnalysis>>`）。候选 key：

- **`EdgeIndex`**：`Graph`（非 `StableGraph`）边存储是稠密 `Vec<Edge<E,u32>>`，无洞；删除节点会连带重排高位边 slot ⇒ 跨 save 不稳定，与 §3.2 同一结论。
- **`(src_key, dst_key, tag)` 三元组**：`tag`（`Edge` 判别值）不足以定主键——`TableAccess` 允许同端点并行边（`write_kinds`/`flow_kind` 不同），`merge_table_access_edges`（`src/graph/builder.rs:4443+`）之前也可能并存；三元组需要再加 disambiguator，且 `NodeKey` 本身 24–40 B，索引开销反噬收益。
- **选定**：**内联 `SidecarRef`**（12 B，`Copy`）。slot 顺序即图顺序，`rewrite-per-save` 保证 ref 与 records 同代次。

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ColumnDataSlot {
    Inline(Box<ColumnAnalysis>),                 // 未分批构建/merge 结果/read_tables=None 的边
    Stored { sidecar: SidecarRef,               // 12 B
             mapping_count: u32,                 // 4 B：lineage 诊断用，免 hydrate
             edge_kind_tag: u8,                  // 1 B：见下
             read_tables: ReadTablesInline },    // 见 §5.2
}
```

两处按评审意见收紧：

- **`read_tables` 用 `ReadTablesInline = Box<[Box<str>]>`（boxed slice，不是 `Vec<String>`）**：`Vec` 是 cap 字段（24 B 头）+ 每元素 24 B 的 `String` 头，内联字段只为承载实测 39 B/边（S1）/ **50.9 B/边（S2）**的内容，用 `Vec<String>` 会把刚省下的放大税在热路径上重新买回来。boxed slice 无 cap、元素头 16 B，且 serde 布局与 `Vec` 完全一致（`u64 len` + 元素序列），不改变 wire 兼容性。
- **`edge_kind_tag` 必须与 `Edge` 的 serde 判别值同源**：`src/graph/mod.rs:767` 的 `pub enum Edge` 是 plain serde derive，判别值即声明序号（`TableAccess` = 10、`DependsOn` = 11，已按声明顺序点数核实）。因此 tag 不得由手写常量给出，而应由**同一个 match 的分支**（或 `Edge::kind_tag()` 与 serde 共用的枚举序号）产生，并配守卫测试 `should_keep_edge_kind_tag_in_sync_with_serde_discriminants`：对每种 `Edge` 变体断言 `kind_tag() ==` 该变体 bincode 编码的首个 `u32` 变体索引。漏了这条守卫，插入一个变体就会让 4c 之后重建的 store 把 `TableAccess` 的列数据错认成别的边类型，且不会有任何报错。

### 5.2 内联保留哪些字段（实测依据）

`read_tables` 在 S1 只占 43,870 B（**39 B/边**）、S2 实测 3,843,413 B（**50.9 B/边**，126,150 个条目 / 2,151,409 B 字符串，即均 1.67 项/边、17 B/项）且 100% present，而 lineage 的语句级跳数限制**每个 hop 都要读它**（`src/graph/lineage.rs:504-520`，Downstream/Upstream 双向）。内联成本对比整条 CA：S2 上 50.9 B 内联换掉 1,087.1 B hydrate（**省 95.3%**）。`mapping_count` 服务 `edges_without_column_data` 诊断（`src/graph/lineage.rs:429-460` 的 `column_analysis.as_ref().is_none_or(|a| a.column_mappings.is_empty())`）。

⇒ **`read_tables` + `mapping_count` 内联，其余全部入 sidecar**。这样 lineage 遍历的 hop 过滤与"无列数据"统计**不需要任何 hydrate**，只有真正输出列级血缘时才按边 hydrate。`cross_table_equalities`(22 KB)/`enum_mappings`(42 KB)/`select_into`(156 KB) 是纯诊断面，随 `ColumnAnalysis` 整体入 sidecar。

### 5.3 消费点逐个处置

| # | 读取点 | 需求 | 处置 |
|---|---|---|---|
| 1 | `src/graph/lineage.rs:300-330`（routine 走 `TableAccess.column_analysis.column_mappings`、view 走 `DependsOn.column_analysis.column_mappings`） | 每条 hop 的列映射 | 按 `EdgeIndex` hydrate（一次查询 ≤ 邻居数，实测每 routine 邻居 O(10)）；`Arc<SidecarReader>` 上挂 hydrate 缓存，**按字节与条数双封顶（≤ 8 MB 且 ≤ 512 条，见 §2.3 末）**，重复遍历不重复读 |
| 2 | `src/graph/lineage.rs:429-460`（`edges_without_column_data`） | 只要"是否为空" | 用 inline `mapping_count`，**不 hydrate** |
| 3 | `src/graph/lineage.rs:504-520`（`read_tables` 跳数限制） | 每 hop | inline `read_tables`（§5.2） |
| 4 | `src/graph/columns.rs:399 column_analysis_of_routine`、`:443 column_analysis_of_package`（调用方：`src/main.rs:2060-2062`、`src/mcp/tools.rs:870-881`、`src/server/handlers.rs:557-568`，即 `codeweb columns` / `codeweb_column_analysis`） | 单个 routine/package 的全部列面 | hydrate 该 routine 邻边集合（有界），聚合逻辑本身不变 |
| 5 | `src/graph/builder.rs:4443+` `merge_table_access_edges`（`ColumnAnalysisMergeSets` 对每个 Vec 字段做并集） | **必须两个操作数都完整** | 因此 4c-1 的分割点必须在 `finalize_graph` **之后**（`src/graph/builder.rs:764-772` 的 `dedup_table_view_nodes → apply_deferred_column_comments → merge_table_access_edges → resolve_unresolved_nodes → drop_identical_duplicate_edges`，落点在 `src/project/mod.rs:610-663` 的 `finalize_graph → from_incremental_graph → save_store` 之间） |
| 6 | `src/graph/builder.rs:4005-4044`（Tier 2 的 `column_refs.clear()` / `alias_map.clear()` 裁剪点）与 `:4044-4131` `read_only_template`（只留 `join_conditions`/`hard_filters`/`enum_mappings`/`select_into`/`cross_table_equalities` + `ca.read_tables = Some(read_tables)`） | 生产/裁剪 | 保持；4c-1 只改最终存放位置 |
| 7 | `src/graph/builder.rs:1279-1286`（view `DependsOn` 只保 `column_mappings`） | 记录类型不同 | 落 sidecar 时用 `kind = ColumnMappings`（记录 3），省掉 `ColumnAnalysis` 的 11 个空字段头（实测 S1 空容器头开销 11,416 B / 1,427 = 8 B/记录，可忽略，但**记录类型区分让 §6 的"选择性重建"能按 kind 跳过**） |
| 8 | `src/graph/conflict.rs`（`conflicts`） | **零处引用 `column_analysis`**（已核实） | 无需改动——**纠正 brief 把 `conflicts` 列为消费方**。`conflicts` 依赖 `AccessMode`/`write_kinds`/lock-clause 索引，全部仍内联/持久化 |
| 9 | `src/export/json.rs:297, 780-823` | 唯一把 `column_analysis` 复制进导出文档的导出器 | 走 hydrate；`column_analysis` 输出形状与字段名保持不变 |
| 10 | `src/embed.rs:795, 803, 849`、`src/graph/traverse.rs`（7 处）、`src/graph/query/{spec,traversal,filter}.rs`（共 7 处）、`src/graph/cluster.rs`、`src/import/parser.rs`、`src/graph/store.rs` 测试 | 全部是 `column_analysis: None` 的**构造点** | 机械改名 `ColumnDataSlot::Empty`（或 `None` 的 slot 形态）。**这 30+ 处是 4c-1 LOC 的主要来源**（全仓 `column_analysis` 出现 157 次） |
| 11 | `src/export/ndjson.rs` | 不携带 | 零改动 |
| 12 | `save_json` / `load_json` | 隐式含 `ColumnAnalysis` | 同 §4.3-14 的水合式文档输出 |

### 5.4 4c-1 只降常驻、4c-2 才降峰值（必须让评审知道差别）

- **4c-1（save 时分割）**：影响"加载后常驻"与"增量编辑" ——`mcp` 冷启动 1,161 MB、单文件增量 719 MB、128k 增量 1,523 MB，以及 §4.4-2 的 stash 深克隆。
- **init 峰值（1,854 / 2,311 / 1,949 MB）基本不动**：因为 `merge_table_access_edges` 要求全量 `ColumnAnalysis` 在内存。若 4c-1 后仍达不到评审目标，再做 **4c-2（构建期 flush + sidecar-backed merge）**：按 `analysis.sql_chunk_size`（`src/project/mod.rs:366` `DEFAULT_SQL_CHUNK_SIZE = 100`）分批，只 hydrate 本批涉及的边。4c-2 风险显著更高（触碰 `builder.rs:4443+` 合并语义与 #175 确定性）。

**4c-2 是"条件阻塞"而非"可选优化"（评审措辞采纳）**：路径 B 的验收里 init 峰值那一行（§9.2）在 4c-2 之前**不会达标**。因此 4c-2 的条件不是"评审想不想要"，而是"§9.2 峰值那一行判不判"。PR-4c-1 的描述必须原样带上这句：

> PR 4c-1 只兑现「加载后常驻」与「增量编辑」两行验收（`mcp` 冷启动 1,161 MB、单文件增量 719 MB、128k 增量 1,523 MB）；**init 峰值 1,854 MB 一步不动**，因为 `merge_table_access_edges` 需要完整 `ColumnAnalysis` 在内存。若按 §9.2 的峰值阈值判本 PR，结果是「未达标」，这是预期而非回归；峰值收益在条件项 4c-2（构建期 flush + sidecar-backed merge）兑现。

#### 4c-2 落地说明（已实现）

构建期 flush 与 sidecar-backed merge 按本节原设想落地，机制如下：

- **`BuildColumnSpill`（`src/graph/sidecar.rs`）**：临时容器，记录 framing 与 canonical 容器逐字节相同（`u32 record_len | u32 kind | payload`，bincode Fixint），无 header/digest——文件只活过一次构建，`Drop` 删除；命名复用 `tmp_path_for`，崩溃残留由既有 stale-tmp 清扫回收。**SPILL_TAG = bit 63**：temp 与 canonical 的 offset 都从 0 起编号，slot 里带 tag 的 ref 即 temp 来源，保存时 `flush_records` 把每个 spill ref 重写为 canonical ref，tag 永不落盘。
- **`GraphBuilder::enable_build_spill` + `spill_column_analysis`（`src/graph/builder.rs`）**：`Project::analyze` 在每个 chunk 的 build 之后调用，把该批新增的 `Inline` 边搬进 temp 容器并转 `Stored`。可转换谓词与 payload 形状与 `flush_records` 的 Inline 分支完全一致（`TableAccess` 仅 `read_tables.is_some()` 时转换、写入清空 `read_tables` 的完整 `ColumnAnalysis`；`DependsOn` 恒转换、只写 `Vec<ColumnMapping>`），所以同一语料分批与否产出的 records 字节相同。一次性 `build()` 路径不启用，行为不变。
- **`slot_hydrator`（`finalize_graph`）**：merge 与 `drop_identical_duplicate_edges` 共用一个按 slot 取数的 provider——tagged ref 读仍在追加的 temp 容器，untagged ref 读增量构建携带的 base 容器（`ctx.carried_records`，即 PR #210 note #4 对增量场景的修复）；两者皆缺时退化为 `None` 并 `eprintln` 告警（等价于修复前的无条件跳过）。drop 通道原先对 `Stored` 边序列化成 JSON 失败后按「唯一键」保留，spilled 构建会比全内联构建少删重复边，现在 hydrate 克隆后再比较，两侧决策一致。
- **`GraphStore::attach_build_spill` + `flush_records` tag 分支**：store 持有 temp 容器的 `Arc`（`#[serde(skip, default)]`，永不序列化），保存时 tagged ref 从 temp 容器读原始记录再 `append_raw` 重排，canonical ref 写回 slot；函数返回时 `Arc` 归零、临时文件即删。
- **测试**：`should_round_trip_build_spill_records_while_still_appending`（边追加边读取、tag 域、kind 守卫、Drop 清理）；`should_merge_sidecar_backed_stored_operands`（merge 走 slot provider + graft，含 `Some(empty)` 三态不降级）；`should_spill_only_convertible_slots_into_build_spill`（spill 谓词表：非载体 `TableAccess` 留 `Inline`、carrier 写完整 CA 且清 `read_tables`、`DependsOn` 恒写裸 mappings——评审注记 3 / T5 牙齿）；`should_dedup_identical_stored_edges_via_hydration_in_drop_pass`（drop 的 hydrate-克隆重试分支：`Stored` 重复边折叠决策与全内联 twin 一致——评审注记 2 / T2 牙齿；extractor `add_access` 按 `(schema,name)` 去重，语料级重复边构造不出，故合成图单测）；`should_keep_merge_results_with_chunked_column_analysis`（同一语料分批 spill / 不 spill 双生构建：records 字节相同、跨 chunk 合并组并集相同、`drop_identical` 决策相同）。§9.2c 记录了 init 峰值实测与等价性证据。

### 5.5 迁移与测试

v18/v19 均不做自动迁移（沿用 `StoreVersionMismatch` 语义，`src/error.rs:73-82`）。测试：

| 测试名 | 断言 |
|---|---|
| `should_keep_lineage_columns_identical_after_column_analysis_sidecar` | 用现有 lineage/columns 快照测试（`src/graph/columns.rs:983` 一类）逐字节比对 4c 前后输出 |
| `should_not_hydrate_for_lineage_hop_filter` | 以 `SidecarReader::hydrate_count()` 计数器断言：只要 `read_tables`/`mapping_count` 足够就为 0（防止 inline 字段被悄悄删掉） |
| `should_split_view_dependency_as_column_mappings_record` | view `DependsOn` 落 `kind=3` 记录，`record_count` 与 302/308 的实测 presence 语义一致 |
| `should_keep_persisted_enum_variants_feature_independent`（扩展现有守卫） | 新 slot 类型在各 feature 下 index 不变 |
| `should_produce_identical_records_bytes_for_repeated_builds` | records 区字节一致（比较 records 区，排除 header 的 generation） |

## 6. 4d `load_bincode` 流式化 / 分节加载

### 6.1 前提纠正

`load_bincode` **今天已经是流式**：只读 13 B 头做 magic/version 预检（`src/graph/store.rs:1530-1575`，`BufReader::with_capacity(256 * 1024)` + `with_fixint_encoding().allow_trailing_bytes().with_limit(payload_limit).deserialize_from(&mut reader)`），Tier 1 起就没有"整文件读入 Vec"。因此"改成流式解码"**不是 4d 的内容**；4d 要解决的是**单一不可分割的 bincode 字节流无法跳过/延迟任何部分**。

### 6.2 索引保持的关键事实（4d 全部可行性的基础）

`CodeGraph = petgraph::Graph<Node, Edge>`（`src/graph/mod.rs:847`），其 serde 布局（`petgraph-0.7.1/src/graph_impl/serialization.rs`）：

```
u64 node_count | node_count × N (无 Option tag)
u64 0 (node_holes 恒空，deser_graph_node_holes 遇非空直接报错)
u32 EdgeProperty (Directed = 1)
u64 edge_bound | bound × [ u8(1) tag, u32 src, u32 dst, E ]
```

（S1 实测：node_count 988 / holes 0 / edge slots 4,826 / 全 live，与本布局完全吻合。）

`Graph::add_node` 的返回 index = `nodes.len()`（mod.rs:530），`Graph::add_edge` = `edges.len()`（mod.rs:567）且其头插 `next` 链（mod.rs:574-587）与反序列化用的 `link_edges()` 等价。**⇒ 只要按 slot 升序 replay `add_node` / `add_edge`，就能用纯公开 API 重建出 index 与邻接迭代顺序完全相同的图**——这正是把边权重拆成可跳过段的前提，也是 NDJSON 导出（id 来自 index，`src/export/ndjson.rs:1-160`）在 4d 后仍然确定的原因。

### 6.3 分节信封

```
store.bincode (v20)
[9] magic "CWEBSTORE" | [4] version = 20 | [4] section_count | [8] flags
section table: section_count × 32 B { tag: u32, kind: u32, offset: u64, len: u64, crc32: u32, reserved: u32 }
sections（8-byte 对齐，各自独立可解）:
  META            → project_name, created_at, updated_at, sidecar_generation, sidecar_digest, STORE_VERSION
  GRAPH_NODES     → u64 n + n × Node                       （Node 已无 payload，≈ 706 B/节点 实测 S1）
  EDGE_SKELETON   → u64 m + m × (u32 src, u32 dst, u8 kind_tag)   ← 12 B/边，无权重
  EDGE_WEIGHTS    → m × [u32 len, bincode(Edge 除 column_analysis)]，slot 升序，可 seek 单条
  MANIFEST / FINGERPRINTS / LOCK_CLAUSES / PREDICATES / ROUTINE_PARAMS
```

加载剖面（不引入 feature flag，改为运行时参数 + 默认全量，避开 AGENTS.md 的"新 feature flag = Ask first"）：

```rust
pub struct LoadProfile { pub sections: SectionSet, pub edge_weights: EdgeWeightsMode }
impl LoadProfile {
    pub fn full() -> Self;            // analyze / save 前回读：今天的等价行为
    pub fn query_serving() -> Self;   // mcp / serve：META+GRAPH_NODES+EDGE_SKELETON(+hot 索引延迟)
}
```

### 6.4 每查询惰性边权重解码

`EDGE_WEIGHTS` 段每条自描述长度 ⇒ `EdgeWeightIndex`（稠密 `Vec<(u64,u32)>`，12 B × 1,151,993 = **13.8 MB**，一次性载入并可被 §6.5 预算覆盖）。`EdgeIndex` → `(offset,len)` 直取，`read_at` + 定长 buffer 解码。

查询路径今天普遍 `&g[e]` 取 `&Edge`，无法容忍"可能失败"。折中：`query_serving` 剖面**仍然 eager 解 `EDGE_WEIGHTS`**（它只有 ~190 B/边，S1 实测 TableAccess 裸 188 B / DependsOn 裸 149 B），**真正跳过的是 `column_analysis`（已被 4c 移走）**；`EDGE_WEIGHTS` 的按需解留作 `stats_only` 剖面（serve 的健康检查、`codeweb stats`）。这样既兑现分节信封，又不把 `?` 传播到全部遍历代码（LOC 与风险都可控）。

### 6.5 启动 RSS 预算（合成 128k，store 289 MB；全部 `[估算]`，方法见注）

| 项 | 预算 |
|---|---:|
| `Vec<petgraph Node slot>` = 448,498 × (≤`size_of::<Node>()` + 8) ≤ 448,498 × 208 | ≤ 93 MB |
| `Vec<petgraph Edge slot>` = 1,151,993 × (≤88 + 16) | ≤ 120 MB |
| `EdgeWeightIndex`（12 B/slot） | 14 MB |
| hot：`name_index`（`Vec<(String,NodeIndex)>`，`store.rs:199-272` 排序） | ≈ 14 MB |
| hot：`node_summaries` | ≈ 35 MB |
| **延迟**：`node_key_index`/`type_tag_index`/`schema_index`/`file_nodes`/`edge_category_index` | 0（首次使用才建，≈ 150–220 MB） |
| `store.bincode` 的 `EDGE_WEIGHTS` 段 eager 解码 | ≈ 35 MB |
| BufReader 256 KiB + 解码临时 | < 5 MB |
| **合计（eager）** | **≈ 310–330 MB** |

`≤ store × 2` 的口径已定（2026-12-26 决定）：**两个分母都写进 §9.3 验收清单**，不做取舍——

- **主口径 = 持久化总足迹（`store.bincode` + `store.bincode.records`）**，因为 sidecar 字节不再常驻。128k：2 × (289 × 1.009) ≈ **583 MB** ⇒ 达标（当前 1,161 MB，需降 ≥50%；按 §6.5 预算 310–330 MB 落在约 −72%）。这是 4d-1/4d-2/4d-3 三步就能兑现的目标。
- **参考口径 = 仅 `store.bincode`**（字面兑现评审原话）。4b+4c 后 128k store ≈ 107 MB ⇒ 阈值 ≈ 214 MB，比 §6.5 的 310–330 MB 预算更紧，**需追加两项 4d 之外的工**：`node_summaries` 转惰性物化（≈ 35 MB）+ 枚举宽度税（§2.5-④，box 掉 `Node::Table`/`Node::Index` 的宽变体，≈ 40–60 MB `[估算]`）。列为 4d-4；**是否纳入验收推迟到 4d-3 合并后按 §9.3 实测缺口决定**（评审采纳：不在设计期拍板）。

两口径同表报告，避免验收时的分母歧义。

### 6.6 被否决的替代方案

| 方案 | 否决原因 |
|---|---|
| 单遍流式（bincode `read` API，无 seekable 布局） | bincode 是**无框位的定位流**，`Deserializer` 只有 `Read`，没有 skip/`seek` 能力（`src/graph/store.rs:1532` 甚至要 `Seek` 只为一处边界处理）：要跳过一段就必须先按顺序解出它的每一个长度前缀，等于把 5.5 MB/64% 的字节全部过一边，**省不了 CPU 也省不了峰值临时对象**。必须有外部分节 ⇒ 即 §6.3 |
| 按 NodeKind 分节惰性加载（评审提的第二方案） | 4b/4c 之后节点段只剩 ~706 B/节点（S1 实测），按 kind 分段带来的可跳过字节 < 20%，却要求 `Vec<Node>` 变成多段拼接并重构 index；**被 §6.3 的 skeleton/weights 分离吸收**。作为 4d-3 之后的可选项保留 |
| 把 `GraphStore.graph` 换成 `Graph<NodeSkeleton, EdgeSlotRef>` | 需重写 lineage/query/columns 全部 `&Edge` 读取（数十处），且 §1.4-1 与 #175 风险最大 |
| `memmap2` / `libc::mmap` | 新增依赖 / `unsafe`，均属 AGENTS.md Ask first；且 store 热替换（issue #171 的 `codeweb_analyze` 热替换路径）会让旧映射悬垂（§7-2）。`read_at` 已足够 |
| 改用 `StableGraph` 以获得 index 稳定性 | 变体 index、`store.rs:530-534` 降序删除、以及全部 `raw_nodes()`/`raw_edges()` 断言（如 `src/graph/store.rs:2632`）都要重写，收益已被 §3.2 的内联 ref 覆盖 |

### 6.7 `ensure_consistency` 必须保持 no-op（Tier 2 P1 的延续）

风险：`needs_index_rebuild()` 只检查 `node_summaries`/`name_index`/`type_tag_index` 是否与实际图相符（`src/graph/store.rs:723-728`），`ensure_consistency`（`:730-743`）在检测到过期时 `eprintln!("store: stale indexes ... rebuilding...")` 并重建，`ensure_consistency_with_progress`（`:745-850`）同理。**惰性加载会让这三个"未物化"的索引看起来为空 ⇒ 每次 mcp 启动都触发全量重建，直接抵消 4d。**

处置：给 `GraphStore` 增加一个 `#[serde(skip)] materialized: IndexTiers`（位集）；`needs_index_rebuild()` / `ensure_consistency()` 只对**已物化**的 tier 做校验，未物化 tier 由 `require_index(IndexTier)` 在使用点物化。`node_key_index` 维持 Tier 2 P1 的排除规则不变（NodeKey 合法重复）。测试 `should_not_flag_lazy_store_as_needing_index_rebuild` 断言：`query_serving` 剖面加载后 `needs_index_rebuild() == false` 且 `ensure_consistency()` **无任何 stderr 输出**。

### 6.8 v18/v19/v20 迁移故事

- 三处 bump 都只走**拒绝 + 重分析**，不做 in-place 迁移（与 v15→v16、v16→v17 一致，`src/graph/store.rs:41-55`）。
- `peek_version`/`file_is_current`（`src/graph/store.rs:1623-1645`）**只读 store.bincode 前 13 B**，不依赖 sidecar 存在 ⇒ 只读工具（`codeweb stats`、SpinDuck 的健康探测）在 sidecar 缺失时仍能正确报告版本，随后 `load_bincode` 才给 `SidecarMismatch`。
- 自愈路径保持可用：`stale_store_version`/`store_is_current`（`src/project/mod.rs:758-780`）+ `Project::analyze` 后的 `load_bincode` 断言（`src/project/mod.rs:974-980`）。
- 升级即"重跑一次 analyze"：交付语料全量 init 27.0 s（2× 语料实测）可接受，文档在 §9 给出命令。

## 7. 风险与回退

| # | 风险 | 触发场景 | 缓解 | 逃生开关 |
|---|---|---|---|---|
| 1 | **sidecar 损坏 / 半写**：store 与 records 代次错位，静默返回错误结果 | 崩溃在两次 rename 之间；磁盘满；误删 `store.bincode.records` | §3.4 的 generation + blake3 digest 双检（open 阶段的浅检，深检走 `verify_digest()`）；`SidecarMismatch` 给出与 `StoreVersionMismatch` 同文案的 `codeweb analyze -p <root>`；每条记录自带 `record_len` ⇒ 截断可定位到具体记录并区分"整体损坏 vs 单条损坏" | 不需要新 feature flag；`CODEWEB_RECORDS_OPTION=off` 类运行开关**不做**（Ask first），回退方式就是 revert 4b-2/4c-1 这两个 commit（布局回到 v17 时旧 store 仍被拒，需重分析——已在 §9 写明） |
| 2 | **mmap 生命周期**：热替换 store 后旧映射悬垂 | `codeweb_analyze` 热替换（issue #171 引入的行为） | **本设计不使用 mmap**（§6.6）：`SidecarReader` 持 `File`，随 `Arc<GraphStore>` 一起 drop；新 store 打开新 reader，代次校验拦住混用 | n/a |
| 3 | **`ensure_consistency` 被重新触发**：每次启动全量重建索引，4d 收益归零甚至变负 | 惰性 tier 未物化被误判为空 | §6.7 的 `IndexTiers` 位集 + 三条守门测试（`should_not_flag_lazy_store_as_needing_index_rebuild`、现有的 `duplicate-NodeKey` 一致性测试 `src/graph/store.rs:4825-4831`、`load_bincode` 后 `needs_index_rebuild()==false`） | 若分层过于脆弱：4d-3 单独 revert，保留 4d-1/4d-2 的分节信封（全量 eager 加载），仍拿到 4b/4c 的全部收益 |
| 4 | 水合把 `&` 借用变所有权，诱发 clone 风暴 | `lineage.rs`/`columns.rs`/`mark.rs` 热路径 | hydrate 返回 `Vec`/`Box`，但只在**输出边界**调用；遍历内部一律用 inline 摘要字段（`mapping_count`/`read_tables`）；LRU 按字节与条数双封顶（§2.3 末）防重复读 | — |
| 5 | `save_json` 语义漂移伤害 SpinDuck 等外部消费者 | §4.3-14 | 先落 `to_json_document()`（水合）再动 bincode 布局；JSON 字段名与形状列入 §9 的兼容性断言 | — |

## 8. 实施分解与顺序

每个 PR 独立可发布（tree 不断：4b-1 只加模块；4b-2 起每步 bump 版本并同 PR 更新守卫测试）。

| PR | 范围 | TDD Red 测试名 | 约 LOC | 依赖 |
|---|---|---|---:|---|
| 4b-1 | `src/graph/sidecar.rs`（`SidecarRef`/`SidecarWriter`/`SidecarReader`/header/generation/blake3）+ `CodeWebError::{SidecarMismatch, CorruptRecord}` + `records_sidecar_path` | `should_round_trip_sidecar_records_by_ref` | 450 | — |
| 4b-2 | `Node::Procedure/Function.body_sql → BodySqlSlot`；~~builder 三处 flush~~ → **`save_bincode` 里的 `flush_body_sql` 一处**（理由见 §4.2 末）；eager 索引保持 flush 前；accessor；消费点 1–14；`to_json_document()`；**STORE_VERSION 17→18** | `should_keep_body_sql_accessor_equal_to_inline_across_sidecar` | 900 → **实测见 §4.5 末与 PR 描述** | 4b-1 |
| 4b-3 | `search_by_sql` records 顺序扫 + `stats()` body_sql 计数 + `rebuild_secondary_indexes` 流式化。**含延迟预算（评审采纳）**：128k 语料上 `search_by_sql` 的 p95 ≤ **3 s**（records 顺序扫 ≈183 MB，冷页缓存下按 ~60 MB/s 计 ≈3 s）。测不到就退回"只为 Stored 记录建 fingerprint 摘要索引"，不得靠加内存换回 | `should_stream_scan_body_sql_for_search_by_sql` | 250 | 4b-2 |
| 4c-1 | `Edge::TableAccess/DependsOn.column_analysis → ColumnDataSlot` + inline `read_tables`/`mapping_count`；**finalize_graph 之后**分割；lineage/columns/json export hydrate；30+ 构造点改名；**18→19** | `should_keep_lineage_columns_identical_after_column_analysis_sidecar` | 1,100 | 4b-1 |
| 4c-2（已实现，机制见 §5.4 末） | 构建期 flush + sidecar-backed `merge_table_access_edges`/`drop_identical_duplicate_edges` | `should_keep_merge_results_with_chunked_column_analysis` | 600 | 4c-1 |
| 4d-1 | 分节信封 + section table + `crc32` + `LoadProfile::full()`（默认行为不变）；`peek_version` 适配；**19→20** | `should_read_v20_section_table_and_skip_unused_sections` | 700 | 4b-2, 4c-1 |
| 4d-2 | `GRAPH_NODES` / `EDGE_SKELETON` / `EDGE_WEIGHTS` 三分 + 升序 replay 重建 + index 一致性断言 | `should_reconstruct_identical_graph_indices_from_skeleton_and_weights` | 600 | 4d-1 |
| 4d-3 | `IndexTiers` 分层物化 + `needs_index_rebuild`/`ensure_consistency` tier-aware + `mcp`/`serve` 用 `query_serving()`。**除 §6.7 的三条守门测试外，评审点名再加一条回归**：`should_still_rebuild_indexes_after_inline_write_back` —— `Inline` slot 被写回（编辑/mark 路径）后重新加载，`needs_index_rebuild()` 仍须为 true 且索引真的重建。tier-aware 最容易漏的就是"惰性判定把脏 store 也当成干净"，那会让查询静默用旧索引 | `should_not_flag_lazy_store_as_needing_index_rebuild` | 350 | 4d-2 |
| 4d-4（条件，**决策推迟**） | 仅当评审按"≤ 2× `store.bincode` 单算"判验收时追加：`node_summaries` 惰性物化 + box 掉 `Node::Table`/`Node::Index` 宽变体（触碰遍历代码，风险最高）。**评审采纳：不在设计期拍板**，改为 4d-3 合并、按 §9.3 参考口径实测出数后，用实测缺口决定做/不做/做到哪一半 | `should_keep_query_results_with_lazy_node_summaries` | 500 | 4d-3 |
| （边界）4a | `CODEWEB_RSS_LIMIT_MB` 优雅终止（默认与 §11.2 的 W 同源推导，覆盖 analyze + mcp/serve，见 §1.3） | 落地为复合名 `should_terminate_with_advice_on_rss_limit_and_leave_store_intact_when_rss_limit_terminates` + `should_terminate_mcp_with_advice_on_rss_limit`（合并说明见 §9.1 落地勘误） | 150 | 可与 4b 并行 |
| （边界）4e | 80k 文件验收夹具 + `examples/` 或 `tests/` harness | — | 200 | 4b/4c/4d 后 |

**4b-2 交付补充（评审四条非阻塞建议的落点）**：

1. 公开 API 不得悬空 —— 建议要求"接到 `doctor` 的真实调用点上"。落法：`sidecar::stale_tmp_paths()` 由 `save_bincode` 末尾的 `sweep_stale_tmp_files()` 真实调用（每次 save 都清理 >1 h 的陈旧 `.store.bincode*.tmp` / `.store.bincode.records*.tmp`，不 race 并发 analyze）；`SidecarReader::verify_digest()` 属**深检**，挂在 4b-3 的 `stats()`/doctor 汇总里，与 §9.2 的 body_sql 计数同批，避免 4b-2 为凑调用点在每次加载重算 180 MB 哈希。
2. hydrate 缓存（§5.3-1 的"≤ 8 MB 且 ≤ 512 条"双封顶）**未在 4b-2 建**：4b-2 的读取点全是"单节点一次读"（`node_body_sql`），没有重复遍历同一节点的路径；LRU 挂在 4c-1 的 lineage 按边 hydrate 上才有对象。该行为记在 §4.3 第 4/9/11 行的"现状"里；等 4b-3/4c-1 出现重复读取同一记录的遍历路径时再建封顶缓存。
3. `#[serde(default)]` + `#[serde(with)]` 的 v17→v18 兼容：v17 store 因 `STORE_VERSION` 守卫直接被拒（§3.8 的"布局回到 v17 时旧 store 仍被拒，需重分析"），`default` 只服务同一 v18 布局内字段缺失（例如手工编辑的 JSON 文档、`load_json` 的旧导出）。
4. `total_bytes` 用 `u32` 的上限保护：单 routine body > 4 GiB 时 `flush_body_sql` 报 `ExportError` 并指明节点 index，不截断计数。

CI 门（每个 PR）：`cargo fmt --all -- --check`、`cargo clippy --features full -- -D warnings`、`cargo test --features full -- --skip test_path_mapping_applied --skip test_serve_`。**不得新增 `#[allow]` 或关闭 lint**（AGENTS.md Ask first）；不得自行 push/merge。

**2026-12-28 批次补充**：独立 4a 小 PR **先行**（§11.8 为权威执行序），4c-3 批次（save 子阶段账遥测 → L1 body 构建期 spill → L2 `from_graph` 索引按需化 + L3 驻留窗口 → L4 分配器决策点）随后，均保留为**中间批次**，用于压常数并给 Tier 5 定窗口；路径 B 的关闭依赖 §11 的 Tier 5（5a/5b）。推演见 §11.3。

## 9. 验收清单

> **2026-12-28 口径修订注**：本节各绝对线（§9.2 的 ≤1,052 MB / ≤60 MB/千文件 / 增量 ≤300 MB、§9.3 的 ≤ store×2 双口径）已按 issue #202 正文修订节降级为**阶段性中间门禁**——保留全部测量命令与判据用于回归与 Tier 5 预算推导，但达标不再构成 #202 关闭；关闭条件见 §11.2。

四小节标题即评审原文的 Tier 4 硬性验收短语。所有命令假定在 `lib/codeweb/` 下执行，`/path/to/corpus` 为占位（**不得**指向 `AbsoluteDONTUpload*` 或交付语料本体）。`/usr/bin/time -l` 的 `maximum resident set size` 即峰值 RSS（字节）。

### 9.1 硬上限守卫（4a）

```bash
cargo build --release --features full
CODEWEB_RSS_LIMIT_MB=6000 /usr/bin/time -l ./target/release/codeweb analyze -p /path/to/corpus; echo "exit=$?"
ls /path/to/corpus/.codeweb/            # 不得留下 .tmp / 半成品
```
期望：越限**非 0 退出并打印可执行建议**（缩小扫描范围 / `analysis.sql_chunk_size` / 分批构建，文案复用 `src/project/runtime.rs` 的 `rss_warning_message`），无"被内核静默杀掉"；且**终止后 `.codeweb/` 仍是上一次完整可用的状态**——不留 `.tmp`、store 不被截断、下次 `codeweb mcp` 能正常加载（由复合名测试 `should_terminate_with_advice_on_rss_limit_and_leave_store_intact_when_rss_limit_terminates` 锁定，见下方落地勘误）。不设 `CODEWEB_RSS_LIMIT_MB` 时默认 = W（`min(2048 MB, ⌊物理内存 × 25%⌋)`，与 §11.2 同源；原「物理内存 ~75%」表述已随 2026-12-28 口径修订作废），`mcp`/`serve` 冷启动路径同样生效。

> **落地勘误（PR #213）**：本节与 §1.3、§8 表 (4a) 前置出的两个 Red 名在实现中合并为**一条顺序断言的集成测试** `should_terminate_with_advice_on_rss_limit_and_leave_store_intact_when_rss_limit_terminates`（"建议终止"与"终止后 store 完好"本是同一次 run 的连续断言；两个原始名各为该复合名的前缀/后缀子串，精确按名 grep 会落空，应以子串匹配）；另独立出 `should_terminate_mcp_with_advice_on_rss_limit` 覆盖 `mcp` 冷启动路径。测试位于 `tests/regress_issue_202_rss_limit.rs`。

### 9.2 常驻大头按需化（4b + 4c）

```bash
# 1) 基线数字先由既有守卫测试落到实测（替换 §2.5-④ 的 [估算]）
cargo test --features full node_enum_size_below_200 -- --nocapture
cargo test --features full synthetic_100k_nodes_memory_report -- --nocapture   # 打印 Node/Edge size

# 2) 全量 init：真实语料
/usr/bin/time -l ./target/release/codeweb analyze -p /path/to/corpus 2>&1 | tail -3
du -h /path/to/corpus/.codeweb/store.bincode /path/to/corpus/.codeweb/store.bincode.records
# 3) 增量（评审已实测的 3.5 s / 719 MB 场景）
touch /path/to/corpus/<one_file>.sql
/usr/bin/time -l ./target/release/codeweb analyze -p /path/to/corpus 2>&1 | tail -3
```

| 指标 | 当前基线 | 验收线 |
|---|---:|---:|
| init 峰值 RSS（14,616 文件 / 263 MB 源） | 1,854 MB | ≤ 263×4 = **1,052 MB** |
| 同上，按千文件 | ≈ **127 MB/千文件**（1,854/14.616） | ≤ **60 MB/千文件**（≈ 877 MB，比 ×4 更严，取更严者） |
| 单文件增量 analyze | 3.5 s / 719 MB | ≤ 4 s / **≤ 300 MB** |
| `store.bincode` + `store.bincode.records` | 评审基线 261 MB；本轮 S2 实测同一 run 目录为 282,701,810 B（§3.7 已标出口径差，验收须用同一次 analyze 的 `stat` 值） | 合计 ≤ 今天 × **1.01**（§2.6b 推断为 +0.90%；**磁盘不显著回退**，非"字节不变"） |
| 常驻 payload 字节 | `column_analysis` 图段 64.2%（S1）/ **40.65%（S2 实测）**，`body_sql` 17.1%（S1）/ **35.87%（S2 实测）** | 加载后图段内两者占比 = **0%**（`store.bincode` 内不再出现这两段） |
| 语义回归 | — | fingerprint/lock-clause 索引集合、lineage/columns/conflicts/search-sql、NDJSON 导出字节**全部与 Tier 3 基线一致** |
| `search_by_sql` p95（4b-3 的 records 顺序慢路径） | 内存全扫（无实测基线） | 128k 语料 **≤ 3 s**；超预算走 §8「4b-3」的退路（为 Stored 记录建 fingerprint 摘要索引），不得加回内存常驻 |

注意：init 峰值达标依赖 §5.4 的 4c-2；4c-1 单步只兑现"加载后常驻"与增量两项。**这条判断要在 PR-4c-1 描述里原样带上 §5.4 末尾那段引文，避免评审按 4c-1 判 1,052 MB 失败。**

### 9.2b 4b-2 实测验收（2026-12-26，S2 交付语料副本）

**方法（口径自洽，按下述步骤可复跑）**：两个 `--release --features full` 二进制取自相邻两个提交——v17 = `c182312`（4b-1 头，`body_sql` 仍内联）、v18 = `951641b`。语料为交付目录的只读副本（14,616 个 `.sql` / 269,492 KiB），**每个标签各自 `cp -c -R` 出一份 APFS clone**，避免 v17 的增量步骤污染 v18 看到的语料状态；跑前对每份 clone 执行 `find … -name '*.sql' -exec cat {} +` 预热 page cache——clone 共享数据块，不预热则后跑的一侧白捡缓存。计时用 `/usr/bin/time -l` 的 `maximum resident set size`。本轮 harness（`accept.sh` / `accept-b.sh` / `accept-c.sh` + `logs/`）是一次性验收脚本，留在 `/tmp/codeweb-4b2-accept/`，**未入库**——按上一步骤重跑即可，不必依赖那些文件存在。

| 场景 | v17 | v18 | 差 | 对照 §9.2 / §9.3 验收线 |
|---|---:|---:|---:|---|
| 冷 `init`（同一次 run 的 `stat`） | 14.01 s / 1,496 MiB | 13.30 s / 1,205 MiB | **−291 MiB (−19.5%)** | 未达标：≤1,052 MB 与 ≤60 MB/千文件（此处 82.4）依赖 4c-1 让 `column_analysis`（图段 40.65%）也走 sidecar |
| `store.bincode` | 282,701,810 B | 196,911,038 B | **−85,790,772 B (−30.3%)** | 与 §2.6 实测 `body_sql` 占图段 35.87% 同量级 |
| `store.bincode.records` | 不存在 | 86,365,161 B | +86,365,161 B | 两文件合计 283,276,199 B = **+0.20%**，在 §3.7 的 ≤+1% 线内 |
| `mcp` 冷启动 · `codeweb_stats` | 591 MiB | **491 MiB** | −100 MiB (−16.9%) | RSS/(store+records) 2.19× → **1.82×**，§9.3 主口径 ≤2× **已达标** |
| `mcp` 冷启动 · `search_sql`（preview / `body_sql_full`） | 597 / 598 MiB | 501 / 501 MiB | −96 / −97 MiB | 两种口径 RSS 相同 ⇒ 响应差异只来自片段是否截断，非常驻变化 |
| 单文件增量 `analyze`（真实 body 文本改动） | 3.24 s / 630 MiB | 3.26 s / 571 MiB | −59 MiB / 时间持平 | ≤300 MB 线仍属 4c-1；4b-2 只兑现 sidecar 那一半 |

**结构等价**（同一处语料改动，两个二进制各跑一遍）：

- 增量摘要逐字相同：`incremental build: 14616 files (14615 unchanged, 1 changed, 0 added, 0 deleted) → 43436 nodes, 286324 edges`；
- `codeweb stats` 文本 `diff` 为空；`export -f ndjson` 24,758,941 B **md5 一致**（`fc6b2f4c9477695f7c4fa919541b51ac`）；
- MCP `codeweb_search_sql` 的命中集合、`id`/`score`/度数、以及 `body_sql` 片段文本全部相等（preview 与 `body_sql_full:true` 两种口径下均为 11,934 字符）；v18 另外给出 `body_sql_total_bytes`（5,700 / 6,234），v17 该字段不存在——纯新增字段，不改既有值；
- 三轮保存后 `.codeweb/` 无 `.tmp` 残留，`mcp` stderr 无 `store: stale indexes`（§6.7 保持成立）。

**字节搬家直证**：把 `1_PROC_DARTS_FULL_SYNC.sql` 里的 `= 'DARTS_CONFIG'` 改成 `= '4B2MARKER9F3C71'` 再增量一次。v17 的 `store.bincode` +3 B 且标记命中 1 处；v18 的 `store.bincode` **字节不变、0 命中**，`store.bincode.records` +3 B / 1 处命中。这是 §9.2「常驻 payload 字节」一行对 `body_sql` 的兑现证据（`column_analysis` 属 4c）。

**records 头实测**（v18，init + 两轮增量之后）：magic `CWEBRECS`、container format v1、header 64 B、generation **3**（= 保存次数，印证 §3.3 rewrite-per-save）、`record_count` **17,568**、`kind_bits` **0x1**（仅 `BodySql` 一种 kind 在用）、`records_start` 64、`records_len` 86,365,100 → 64 + 86,365,100 = 86,365,164 = 文件实际大小。carrier 数 17,568 < 例程节点 20,596（18,441 procedure + 2,155 function），因为空 body 不建 carrier（§4.2）。

**本节不声称完成的部分**：§9.2 的 init 峰值 / 每千文件 / 增量 ≤300 MB 三条线，§9.2「常驻 payload 占比 = 0%」中的 `column_analysis` 半边，以及 §9.2 末行 `search_by_sql` records 顺序扫 p95 ≤3 s——分别属 4c-1、4c、4b-3。

### 9.2c 4c-1/4c-2 实测验收（2026-12-27，S2 交付语料副本）

**口径**：脚本 `/tmp/cw-perf/measure4c1.sh`；语料为 S2 交付目录（≈14,616 文件）经 APFS 克隆（`cp -c -R`）出的**独立副本**，每轮删掉 `.codeweb/` 重新 init，绝不触碰交付目录本体；峰值用 `/usr/bin/time -l` 的 `maximum resident set size`；二进制全部为 `cargo build --release --features full` 产物。三个被测点：v18（`bin-base`，4c 之前）、4c-1（main@d89ec10 + commit 1，即 a87e50f，init 行为与 main 等价）、4c-2（本提交，构建期 temp-spill + 分块 merge）。init 单轮噪声大，另跑 3 次仅 init 的采样给出噪声带。

| 指标（max RSS, MB） | v18 | 4c-1 | 4c-2 |
|---|---|---|---|
| init（全流程：init+inc+mcp 串联 harness） | 1,608 | 1,803 | **1,334** |
| init-only 3 次采样 | — | 1,475 / 1,703 / 1,703 | 1,433 / 1,443 / 1,594 |
| init-only 中位数 | — | ~1,703 | **~1,440** |
| mcp 冷启动 | 493 | 265 | 265 |
| 增量（改 1 文件） | 590 | 368 | 369 |
| store.bincode (B) | 189,914,935 | 97,384,530 | 97,384,530 |
| store.bincode.records (B) | 86,365,161 | 180,658,226 | 180,658,226 |
| `.codeweb/` 磁盘合计 (B) | 276,280,096 | 278,042,756 | 278,042,756 |

**等价性证据（4c-1 vs 4c-2，同语料）**：records 归一化（清零 header 中 pid/seq 字节段）后 sha256 逐字节相同（`4fa9e70b…4359238`）；`codeweb stats` 文本 diff 为空；4c-1 二进制可直接加载 4c-2 产出的 store（STORE_VERSION 仍为 19，交叉加载矩阵已证）；跑完 `.codeweb/` 无 `.tmp` 残留（spill 临时文件由 Drop 与既有 stale-tmp 清扫双重兜底）。集成测试 `should_keep_merge_results_with_chunked_column_analysis` 在合成语料上锁定了同一不变量（分块 spill 的合并结果与非分块内联 twin 逐字节等价），并以「provider 改回 `&|_| None` 即断言失败」验证了测试牙齿。

**结论（诚实口径）**：4c-2 相对 4c-1 把 init 峰值中位数从 ~1,703 MB 压到 ~1,440 MB（−260 MB，−15%；全流程 harness 口径 1,803 → 1,334，−469 MB，−26%），mcp / 增量 / 磁盘占用不变。**§9.2 的 init ≤1,052 MB 一条仍未达标**（差 ~290–390 MB），剩余峰值主要在 AST 批次本身、stash 深拷贝、索引重建与分配器碎片，属后续 4c-3+/4b 范畴——路径 B 不宣布完成，issue #202 保持 OPEN。

### 9.3 加载路径亚线性（4d）

```bash
# mcp 冷启动（RSS 采样法，避免管道时序抖动）
./target/release/codeweb mcp -p /path/to/corpus & pid=$!
peak=0; while kill -0 $pid 2>/dev/null; do
  r=$(ps -o rss= -p $pid); peak=$(( r > peak ? r : peak )); sleep 0.05; done
echo "peak_rss_mb=$(( peak / 1024 ))"
STORE_KB=$(( $(stat -f%z /path/to/corpus/.codeweb/store.bincode)/1024 ))
TOTAL_KB=$(( STORE_KB + $(stat -f%z /path/to/corpus/.codeweb/store.bincode.records)/1024 ))
echo "rss/store=$(( peak * 1024 / STORE_KB ))  rss/(store+records)=$(( peak * 1024 / TOTAL_KB ))"
```
再用一条真实查询确认没有隐藏的全量水合：`codeweb mcp -p /path/to/corpus` 上发 `initialize` + `codeweb_lineage`（带列级输出）+ `codeweb_node_detail`（Procedure），观察 stderr **不应出现** `store: stale indexes ... rebuilding...`（§6.7）。

| 指标 | 当前基线（评审实测） | 验收线 |
|---|---:|---:|
| `mcp` 冷启动 RSS / **持久化总足迹**（128k：`store.bincode` ≈107 + `store.bincode.records` ≈185 = **292 MB**，含 §3.7 的 +0.90% 净增）— **主口径** | 1,161 / 289 = **4.02×** | **≤ 2×**（≈ 583 MB；§6.5 预算 310–330 MB ⇒ 达标） |
| `mcp` 冷启动 RSS / **仅 `store.bincode`**（4b+4c 后 ≈106 MB）— **参考口径** | 1,161 / 289 = 4.02× | 目标 ≤ 2× = **≈214 MB**：§6.5 预算下**不达标**。是否追加 **4d-4**（`node_summaries` 惰性化 + box 宽 `Node` 变体，见 §6.5 末）**推迟到 4d-3 合并后按本行实测缺口决定**；4d-1/2/3 完成时此行按"报告值"记录，不判失败 |
| 冷启动耗时 | 1.09 s | ≤ 1.6 s（分节多一遍 seek，允许 +50%） |
| 加载后 `needs_index_rebuild()` | false（Tier 2 P1 保证） | **仍为 false**，且 `ensure_consistency()` 无输出 |
| **Inline 写回后重载** | 全量 eager，无从退化 | `needs_index_rebuild()` = **true** 且索引确实重建（`should_still_rebuild_indexes_after_inline_write_back`，§8「4d-3」） |
| RSS vs 节点数 | 线性于 payload | 线性项改为 O(nodes + edges)，payload 段为常数 |

### 9.4 大项目验收点（4e）

```bash
# 16 GB 机器 / ~80k 真实 .sql（约 1.5 GB 源码）
/usr/bin/time -l ./target/release/codeweb analyze -p /path/to/80k_corpus 2>&1 | tail -3; echo "exit=$?"
./target/release/codeweb stats -p /path/to/80k_corpus
./target/release/codeweb mcp -p /path/to/80k_corpus   # 必须能完成一次 codeweb_search_by_sql
```
期望：init 与 mcp 查询均成功、**退出码 0**（不是靠 swap 苟活：`vm_stat`/`sysctl vm.swapusage` 前后对比记录在验收日志）。按 §9.2 的 ≤60 MB/千文件换算，80k 文件的预算是 **≈ 4.8 GB**——在 16 GB 机器上可行但依赖 4c-2 兑现峰值收益。

## 10. 附：明确不做的事

1. **不改 `NodeKey` 语义**：`NodeKey` 继续允许合法重复（Tier 2 P1 正是据此把 `node_key_index` 排除出 `needs_index_rebuild`，`src/graph/store.rs:723-728`）；本设计用内联 `SidecarRef` 绕开"给 payload 找 key"，不引入 disambiguator、不改 `NodeKey::from_node`、不动守卫测试里钉死的变体 index（`src/graph/mod.rs:958-1010`）。
2. **不引入 namespace 层**：不为 sidecar 记录新增命名空间/作用域概念，也不把 `Node::MappedStatement.namespace` 提升为图分区。
3. **不删 7 个查询热路径派生索引**：`node_key_index`、`node_summaries`、`file_nodes`、`type_tag_index`、`name_index`、`schema_index`、`edge_category_index`（`src/graph/store.rs:199-272` 单遍重建）**只延迟物化**（§6.7 tier），签名、语义、`ensure_consistency` 判定口径都不变。
4. **库代码不引入 `anyhow`**：新增错误一律 `thiserror` 变体进 `src/error.rs`，与 `StoreVersionMismatch`（`src/error.rs:73-82`）同风格。
5. **不使用 `unsafe`**：不 mmap、不自建 arena、不 transmute 偏移；`current_rss_bytes()` 现有的安全实现路径（Linux `/proc/self/status`、macOS `ps -o rss=`）保持不变。
6. **不新增运行时 feature flag**（AGENTS.md Ask first）：加载剖面是运行时 `LoadProfile` 参数，不是 `Cargo.toml` feature；`jsp`/`search-sql-v2`/`analyze` 等现有 feature 集合不变，且 sidecar 相关字段一律无 `cfg`（§1.4-1、§3.8）。
7. **不做 store 跨版本自动迁移**：v18/v19/v20 一律拒绝旧 store + 提示重跑 `codeweb analyze -p`（沿用 v15→v16、v16→v17 的既定策略）。
8. **不改导出协议**：NDJSON 记录形状不变（本来就不含这两个 payload）；`export/json.rs` 的 `column_analysis` 字段名与结构不变；serve HTTP 的 `"body_sql"` 字段名不变。

## 11. Tier 5：有界水位架构（2026-12-28 口径修订新增）

### 11.1 为什么要改口径

§9.2 的线性线即使全部达标（≤1,052 MB 或更严的 ≈877 MB），内存仍随语料线性增长：80k 文件按当前 ~98 MB/千文件线性投影 ≈ 7.8 GB，语料再翻几倍必然超出任何物理内存。**终态目标是水位封顶**——内存开销上限与语料规模解耦，内存受限设备也能跑完大规模 SQL 分析，允许时间换空间。据此 #202 关闭条件修订（正文 2026-12-28），本文 §9 各线转为本节的地基与回归带。

### 11.2 关闭条款与实现相关定义

**水位定义**：`W := min(2048 MB, ⌊物理内存 × 25%⌋)`。实现要求：W 与 4a `CODEWEB_RSS_LIMIT_MB` 的默认值**同源**（代码里单一推导函数，两个常数可配），避免出现"告警线、上限线、验收线三套数字"。本节默认值**取代 §1.3 / §8 / §9.1 中历史的「物理内存 ~75%」表述**（2026-12-28 口径修订，三处已同步改写）。既有 `DEFAULT_RSS_WARN_THRESHOLD_MB = 2048`（`src/project/runtime.rs:16`）恰与 W 的帽值同值，4a 落地时同源推导可直接点名复用。

| # | 条款 | 判定测量 |
|---|---|---|
| 1 | `CODEWEB_RSS_LIMIT_MB` 硬上限（默认按 W 推导），越限优雅终止 + 可操作建议，覆盖 analyze 与 mcp/serve | §9.1 命令 + 落地测试（复合名见 §9.1 落地勘误） |
| 2 | 任意语料规模下 init/analyze 峰值 ≤ W | §11.7/5e 夹具矩阵逐档 `/usr/bin/time -l` |
| 3 | 曲线平坦度：语料 ×3 时 init 峰值增量 ≤ 20%·W（不设语料规模上限声明） | S2 vs 3× 夹具同法对拍 |
| 4 | mcp/serve 稳态 RSS ≤ W（同语料） | §9.3 采样法，分母换为 W |
| 5 | 时间换空间预算：analyze 墙钟 ≤ 当前 ~3×；磁盘足迹回退 ≤ +25% | §11.7/5e 夹具矩阵同时记录 wall 与 `du` |
| 6 | 16 GB 机 80k 真实 `.sql` init + mcp exit 0（作为推论验收点） | §9.4 命令原样 |

**平坦度夹具的坑（必须先说）**：3× 夹具不能用同名目录直接复制——跨目录同名节点按 `NodeKey` 合并且无命名空间隔离，S2 的 ×2 同名复制实测仅 1,949 MB 就是假低数字。正确做法是每份副本重命名根目录前缀（或注入 per-copy 的 schema 前缀），确保节点/边集合真的 ×3。具体数值线（20%·W）待 4c-3a 账本实测后在 issue 评论里定死为硬门禁；本节先固定口径性质。

### 11.3 Tier 4 剩余批次（定位调整：压常数 + 铺分片地基，不再是关闭线）

行序即执行序，以 §11.8 为准（**4a 先行**——条款 1 的兜底不依赖任何常数优化）：

| 步骤 | 内容 | 预期 init 峰值（S2 中位） | 对 Tier 5 的意义 | 置信 |
|---|---|---|---|---|
| 4a（独立小 PR，先行） | 硬上限 + 优雅终止（默认 = W，§11.2） | 不降峰值 | 条款 1，"内存受限设备跑不完也不被 SIGKILL"的兜底 | — |
| 4c-3a | save 拆 4 子 stage 遥测（fingerprint/lock 索引、variant_map、manifest、flush_records） | 0（零行为变更） | 出 init 峰值逐段账单——账本唯一权威基准取 4c-3a 实测（§9.2c 中位 ~1,440 MB 与 #211 复核采样中位 1,426 MB 同阶，后续引用不再混用），定量 5a 的窗口预算 | — |
| 4c-3b (L1) | `body_sql` 构建期 spill（复用 `BuildColumnSpill` 框架） | ~1,180–1,290 | 验证 spill 框架对第二类 payload 的可迁移性 | 中高 |
| 4c-3c (L2+L3) | `from_graph` 索引按需化 + variant_map/predicates 驻留窗口收窄 | ~1,000–1,150 | 5a 的 shard flush 不能带着 eager 索引逐 shard 重建，先砍掉 | 中 |
| 4c-3d (L4，决策点) | 分配器（mimalloc 或回收策略）+ 噪声带收敛 | ~900–1,050 | 平坦度测量要求噪声 ≪ 预算，否则判不了条款 3 | 中低（新依赖 Ask-first，双平台验证） |
| 4d（既有） | 分节信封 / 惰性索引 | 不降 init | 5b 的 v20 地基；5b 落地后「≤ store×2」口径作废 | — |

增量 ≤300 MB 线（当前 368/369）预期由 L4 + 4d 收口，同样按中间门禁对待。

> **落地勘误（PR #215）**：4c-3b 落在 4c-2 已有的 `BuildColumnSpill` temp 容器上——不引入新容器格式，`SPILL_TAG` 位只存在于构建期、从不落盘，故 `STORE_VERSION` 保持 19。实现为四处接缝：① `GraphBuilder::spill_body_sql` + `body_spill_cursor`（chunk 边界把非空 Inline body `mem::take` 进井、槽位改写为 tagged `Stored`；未启用 spill 时纯 no-op）；② eager 索引经逐节点 provider 穿井（`from_graph_with_spill`，与 inline 孪生逐键等值）；③ 增量侧只预载 reindexed 文件的 delta body（`from_incremental_graph_with_spill` + `IncrementalBuildInputs`，驻留有界）；④ `flush_records` tagged 槽位从 temp 容器原字节搬运重打包——**零语义变更由 records 容器字节等价单测直接钉死**。两处与成文预期的偏差：其一，实现比 §11.4「L1 只挪 payload，内存内 String 在 flush 前仍驻留」一句更彻底——body 字符串堆在 chunk 边界即释放，索引与 flush 期间单条驻留；其二，接线牙齿不在测试里——删掉 chunk 循环的 `spill_body_sql` 调用后所有等价性测试仍绿（保存容器不变，仅峰值不降），上表 ~1,180–1,290 MB 是否成立以合并后对权威基准 1× = 1,348 MB @ `6f9b5ee`（#214 账本，已贴 #202）的语料 A/B 为准。评审阻塞项修复（#215 复核意见）：`enable_build_spill` 现按 `store.format` 门控——`format = "json"` 走 4c-2 之前的常驻构建（JSON 导出只认 canonical 容器且从不写它，构建期 tag 会让 `analyze` 硬错），水位收益仅作用于默认的 bincode 路径，回归测 `should_keep_the_json_store_format_on_the_resident_build_path`。合并后账本（交替三轮，已贴 #202 与 #215）：候选中位 **1,075 MB**（1,073/1,075/1,088）vs 对照 1,354（1,299/1,354/1,396，权威 1× = 1,348 @ `6f9b5ee` 同噪声带），**−279 MB（−20.6%）**，优于预测区间 ~1,180–1,290；records 容器逐字节一致（sha 前缀 `46d37dd7…`，180,658,226 B）、主 store 字节数同为 96,028,066 B、mcp 冷启动 264 MB、单文件增量 365 MB、墙钟不变。

> **落地勘误（PR #216）**：4c-3c 落地为**构建侧接缝**，不是「惰性索引落盘」——惰性/按需持久化属 4d（§11.4，v20 wire 格式），本步零 wire 变更（`STORE_VERSION` 保持 19）。L2 = `GraphStore::from_graph_unindexed`（只建 `rebuild_graph_indexes` 加载期本就要重建的那些线性索引，fingerprint/lock 两张派生 map 留空）+ `attach_graph_indexes(build_spill)`（复用 4c-3b 的四条既有 walk，`node_indices` 顺序即插入序不变，且是**替换**非追加）；`from_graph_with_spill` 现为二者组合、输出逐键不变。5a 的 shard flush 由此可 per-shard 用 unindexed、merge 后一次 attach，不再逐 shard 重建 eager 索引（§11.8 表中 5a-2 的 4c-3c 前置就此落地）。L3 = 两处驻留窗口：`enrich_fingerprint_index_with_variants` 的读者跑完即 `drop(variant_map)`；manifest 循环改为消费 `std::mem::take(&mut all_hashes)`，不再逐条 clone 出第二份全量拷贝陪跑整个 save 序列化窗口。两处诚实披露：其一，S2 峰值本步收益 ≈0——上表 ~1,000–1,150 MB 区间已被 4c-3b 提前兑现（实测中位 1,075 MB 已在区间内），`save_variant_map` 账单 0 ms，非 jsp 语料下 variant_map 本身不存在；其二，「predicates 驻留窗口收窄」无可收对象——`procedure_predicates`/`routine_parameters` 本已走 `std::mem::take` 移动进 store（无双拷贝），且两张 map 是持久化字段、必须活到序列化，本行实际内容收窄为 variant_map + manifest 源向量两项。测试牙齿：`should_attach_graph_indexes_to_an_unindexed_store_like_the_constructor_twins`（unindexed 空图断言 + inline/spill 孪生互等 + re-attach 替换语义），变异四改四杀（unindexed 改 eager / spill 臂失聪——撞 `hydrate first` debug_assert / None 臂空手 / append-merge 替代替换）；L3 无专项断言可钉——其价值主张是驻留窗口而非行为，等价性由全量套件与语料账本承接。

### 11.4 5a：构建侧分片管线

目标：构建侧常驻 = 滑动窗口常数（与语料解耦），条款 2 在任意规模成立。

**必须出账的 O(N) 驻留项**（五步收不掉的）：图骨架（nodes/edges Vec + 邻接索引，全程驻留）、符号/调用解析表（`resolve_unresolved_nodes` 的 name→node 索引）、body SQL 字符串（L1 只挪 payload，内存内 String 在 flush 前仍驻留）、fingerprint/lock 索引 + variant_map（save 期全量 RAM）、查询侧整库水合（5b 处理）。

**机制草案**：

1. **shard 化构建**：按文件分组切 shard（分组参数即新的窗口配置，复用 `sql_chunk_size` 语义），每 shard 独立 build → payload 沿用 §5.4 spill/flush 框架落 shard 容器 → 图骨架按 shard 顺序 append 到磁盘容器后立即释放。
2. **符号摘要索引落盘**：name→(shard, offset) 索引改为磁盘常驻的有序 run——沿用 `SidecarReader` 同款的 pread 定位直读，之上叠加有序 run 二分（二分是新索引结构才有的属性，`SidecarReader` 本身是 O(1) 定址读；零新依赖、零 `unsafe`），替代 RAM HashMap。这是条款 3 平坦度的主要剩余增长项，须实测其每千文件斜率。
3. **跨 shard 解析 = 外部归并**：unresolved 边导出为 `(key, src, attrs)` 顺序 dump，有界内存的排序 run + 顺序 merge 两趟，再一遍回填。`nearest_routine_candidates` 类诊断路径不进 merge 关键路（保留熔断）。
4. **确定性红线**：`canonical_graph_signature`（#175 / Tier 3 P2）与既有等价性纪律要求分片切法、merge 趟次、shard 顺序不得改变输出多重集——5a 每个 PR 必带 twin 等价测（分片路径 vs 非分片路径逐字节对拍），等价测试形态沿用 4c-2 的 A/B 方法。
5. **STORE_VERSION**：shard 容器布局属存储布局变更，按惯例每 PR 只 bump 一类、拒绝旧 store + 提示重分析（§3.8 策略延续，预计 19→20 与 4d-1 合并评估先后）。5a-2 实况：容器是瞬态并行工件（不进 store、analyze 后保留不删），`STORE_VERSION` 保持 19；19→20 仍留 5b/4d-1 联合评估。

**时间/磁盘预算**：预期 wall 1.5–2.5×（顺序 I/O 主导，~百 MB/s）；shard 容器 + merge 临时文件 ≈ 今日 store+records ×（1+归并开销），条款 5 的 +25% 封边。

### 11.5 5b：查询侧惰性水合

目标：mcp/serve 稳态 RSS ≤ W（条款 4），store 体积增长不再带动常驻。

1. **常驻两层索引**：符号摘要（name/schema/kind → shard+offset）+ 邻接摘要（度数与 in/out 边槽位目录）。常驻大小 = 11.4-2 实测的索引斜率，须显著小于 payload 足迹。
2. **命中水合 + LRU 封顶**：查询触达的 shard 段按需 pread 水合；缓存沿用 §5.3-1 双封顶（字节帽 + 条数帽）思想扩展到 shard 级，保证长会话不漂移爬升。
3. **写回路径**：Inline 写回/编辑路径重载后的索引脏化判定沿用 §9.3 的 `should_still_rebuild_indexes_after_inline_write_back` 纪律。
4. **口径替换**：5b 落地验收时，§9.3 的「≤ store×2」正式作废（store 随规模涨、RSS 不跟），改为「稳态 RSS ≤ W 且 ×3 语料时增量 ≤ 20%·W」。

### 11.6 与 §10 的张力（决策点，Ask-first）

- §10-5 承诺「不 mmap、不自建 arena、无 `unsafe`」。5a/5b 的默认路线是 **pread + 自建窗口/有序 run**（与 `SidecarReader` 同族，无新依赖）；若实测性能不足需要 mmap，属于放宽 §10-5 + 新增 `unsafe`，须人工裁决。
- 嵌入式 KV（redb/rocksdb 等）作为 5a/5b 底坐属**新增运行时依赖**，仅列为备选方案供裁决，本设计默认不走。
- 不新增 feature flag（§10-6 不变）：窗口尺寸、merge 预算均为运行时配置项。

### 11.7 PR 切分草案（开工前按 TDD 逐 PR 细化 Red 名）

| PR | 范围 | 依赖 |
|---|---|---|
| 5a-1 | 窗口/分片配置 + 分片前导遥测（每 shard 驻留报表），零行为变更 | 4c-3a 账本 |
| 5a-2 | shard 容器 + per-shard flush（图骨架落盘、符号摘要索引落盘） | 5a-1, 4c-3c |
| 5a-3 | 跨 shard 外部归并解析 + 确定性 twin 等价测 | 5a-2 |
| 5b-1 | 两层常驻索引产出与加载（构建侧随 5a 产物 emit） | 4d-1, 5a-3 |
| 5b-2 | mcp/serve 惰性水合（落地口径改为整图 decode-once + 常驻启动视图，见 §11.7 落地记录；LRU 面 = 既有 CA 缓存 512 条/8 MiB 双封顶，不新建第三层） | 5b-1 |
| 5e | 水位验收夹具（改名 3× S2 + 80k 锚点）+ 测量 harness 入库——落地为 `docs/ledger/waterline.sh`（落地记录见 §11.7） | 5a-3, 5b-2 |

LOC 与版本 bump 次序待 4c-3a 账本后补；每 PR 仍走既有门禁三件套与 twin 等价测纪律。

> **落地勘误（PR #217）**：5a-1 落地形态 = `analysis.build_shard_files: Option<usize>` 旋钮（未设 = `DEFAULT_BUILD_SHARD_FILES = 2000`，**暂定常数**，注释已钉死「5a-2/5e 按实测每千文件斜率再调」）+ runtime 纯函数三件套（`plan_build_shards` / `resolve_build_shard_window` / `ShardReporter`）。账单两行：`stage=shard_plan shards window files`（解析开始前，确定性——派生自排序后的 run 列表与 window，twin 对拍可直接 diff）与 `stage=shard_residency shard done_files nodes edges rss_mb`（每 shard 恰一条、升序，4c-3a 同款 INFO-only 姿态）。零行为变更（构建仍整块）、零 wire 变更（`STORE_VERSION` 保持 19）。一处采样点披露：residency 落在 **chunk 边界**而非 shard 完成瞬间——window ≥ chunk 时两者一致，小 window 时多个 shard 共用同一边界快照（`done_files` 为计划值、`nodes/edges/rss` 来自采样点）；5a-2 逐 shard 落盘后采样点自然对齐，届时回看。增量 run 的 plan 覆盖的是按 dirty 集 retain 后的**真实重解析列表**。牙齿：单测 2 + 集成 3（`tests/regress_issue_202_shard_ledger.rs`：逐 shard 账单/默认单 shard/零窗钳位），变异三改三杀（resolve 去 max(1)、while→if 漏结算、末段去 min 越界）。

> **落地勘误（PR #218）**：5a-2 落地形态 = **容器 + 一次 flush 快照**，不是 §11.4-1 字面的"每 shard 落盘即释放"。① 激活为显式 opt-in `analysis.shard_build: bool`（默认 false + 模板行，人工裁决）——默认路径零 flush 零回归；5a-3 在 flush 能真正释放骨架后再议默认开。② flush 点在解析结束（chunk 循环后、`finalize_graph` 前），对活累积图按 `node_bases` 一次 partition 落 `.codeweb/store.cwebshard`；骨架不能 mid-parse 释放的原因：`petgraph::Graph` + GraphBuildContext 7 张 NodeIndex 键索引 + 解析期真跨片变异（表列 enrichment、builtin 去重）——逐 shard 释放归 5a-3。③ `node_bases` 在 shard settle 点捕获（与 residency 账单同款 chunk 边界采样）：window ≪ chunk 时全部 shard 同一采样结算 → 容器接受**非严格递增**边界表（相等邻值 = 空块）；增量 run 首块跨 carry-over 前缀。#217 注 1（模板插值默认窗口）就此闭合，注 4 部分闭合。④ 容器 = `[magic+version]` + 每 shard `[节点块 frame][符号 run frame]` + 全局 `[边块 frame]` + tail 锚定 footer，帧 tag/len 与 footer 交叉校验、`with_limit` 兜底、载荷统一 fixint bincode（写读混用 varint 会炸 deser，已锁牙齿）；符号 run 按 (key, idx) 稳定排序镜像 `name_index` first-occurrence，`lookup_symbol` = run 升序 + run 内偏移表 pread + 二分（§11.4-2 属性真实落地；零新依赖零 `unsafe`）。⑤ 孪生口径收窄（§11.4-4）：store.bincode 内嵌绝对 TempDir 根且 `PathMapper` 仅 CGEF import 侧可用，跨目录原始字节对比不可行 → 红线 = per-node/per-edge bincode + 双臂 root 归一化（as-created 与 canonical 形）+ store 长度相等 + 容器↔store 逐块/逐符号对账。⑥ 牙齿 = shard.rs 单测 7 + config 3 + runtime 1 + 集成 5；变异 7 探针全杀，2 探针首波存活后补牙反杀（单 run 内重复键 first-occurrence、帧 tag 与 footer 相悖必拒读；另记二分删窄的变异形态为活锁，不采信为证据）。

> **落地勘误（5a-3）**：本刀按人工裁决取 **A 档 = 机制 + twin**，不是 §11.4-3 字面的"unresolved 边导出 dump"。① 机制落在**查表侧**：`src/graph/runmerge.rs` 新增磁盘常驻有序 run 外部归并（FoldMin/KeepAll 两模式、spill parts、footer 锚定偏移表、`DiskRunIndex` Drop 即删）；builder 解析后处理开 `RoutineLookup` 接缝（`MapLookup` 四 RAM 图 / `RunLookup` 四 run 图），`try_resolve_routine` 与 `resolve_unresolved_nodes` 签名原样保留为 RAM 臂委托——人类测试零改动。unresolved 列表本体仍在图侧：骨架未释放（无流式 save 前释放只会挪峰，实测阶梯证之），逐片释放归 4d-1/5b-1。② 语义复刻红线：qualified/bare/pkg 首注册 = min idx（FoldMin 复刻 `or_insert`）、bare 列表与 S5–S7 候选 = 节点 idx 升序（run 按 (key,val) 全序复刻 map 插入序）；逐节点决策是纯函数，边追加按 idx 升序故 store 字节可孪生。③ `shard_build` **默认开**（人工裁决，覆盖 5a-2 的"默认 false 待评"承诺）：同一旋钮同时门控 5a-2 flush 与 run-backed resolve；RAM IO 故障 WARN 回落 maps 臂，构建不可能因此失败。④ 语料 A 账本（bin@b8b49d9，两轮 init + 单文件增量）：peak 1,126 / 1,221 MB（1× 基线中位 1,348 之下，条款 2 方向利好但**样本数不足以下平坦度结论**，×3 夹具留 5e）；wall 11.98 / 12.19 s（基线 ~13.2 s，远优于 ≤3×）；`shard_resolve mode=runs records=82325 spill_runs=24` 账单在案、run 临时文件零残留（增量路径同验）。**披露两笔**：磁盘 total=346,760,307 B = 基线 +25.17%，越出条款 5 的 +25% 封边 ~479 KB，根源是 69.7 MB 容器"保留不删"（5a-2 既定姿态）——处置（save 成功后删容器 vs 条款豁免）留给 PR 复核裁决（裁决后见下方处置 A 勘误）；增量 probe peak 487 vs 基线 364 MB（+34%，容器单块写出所致），增量不在关闭判据内、如实入账。⑤ twin 牙齿：单测 `should_resolve_identically_through_map_and_run_backends`（fixture 覆盖 S1–S7+Miss+noise，cap=2 强制多 spill；后补 S5 非首选胜者牙）+ 集成 `run_backed_resolve_matches_maps_and_bills_the_ledger` 与 `shard_build_is_default_on_and_matches_the_pure_ram_arm`（root 归一化图字节 + 账单 + 无残留）。变异 9 探针全杀（map 侧候选序倒置、run 侧 schema 丢失、fold 关闭/门翻转、footer 三守卫、Drop 停删、二分边界）；其中 footer 偏移越界/tail magic/版本三守卫首波存活后补牙反杀；`else-if→无条件 pkg push` 记为等价变异不采牙。⑥ #218 注 2（`CWEB_SRDS`→`CWEB_SHD`）与注 3（Phase 6 边界注释）已订正；注 1/注 4/注 5 仍挂 5b 消费前置。

> **落地勘误（处置 A，#219 复核裁决）**：容器在生产侧无消费者（唯一读者 = #218 容器↔store 对账测试；5b 消费的是 v20 store），69.7 MB 常驻换 +25.17% 磁盘越封边没有收益——采纳选项 A：`save_store` 成功后删除 `store.cwebshard`（`CODEWEB_KEEP_SHARD` 调试开关，trim 后非空且非 `"0"` 即保留；注清 PR 起 `false`/`off`/`no` 亦计入 off 值，见落地记录（注清）；§11.4-5 与 §11.7 的「analyze 后保留不删」姿态就此作废，条款 5 一次性豁免随本 PR 闭合）。对账测试 `should_expose_flushed_blocks_and_symbol_runs_matching_the_store` 改为带 env 的子进程臂（进程 env 永不被置位，防并发臂假红）；删除为 best-effort（store 已提交，删除失败不 fail run）。边界如实记录：①「save 失败 → 容器保留」由删除语句位于 `save_store(...)?` 之后的位置保证，无自动化测试（构造 save 失败场景成本不成比例）；② #219 注 3（flush `ShardContainer::write(...)?` 传播是默认开新增的硬失败面：`.codeweb` 只读/满盘时默认 analyze 失败）不随本 PR 改码，按裁决以「明确记录该边界」处置；③ 注 4（容器无 pid 隔离）的并发面因处置 A 缩小（静息不留文件），写窗口竞态仍留 5b 注 4（temp+rename）消化；④ 条款 5 磁盘复账（bin@`65e18e2`，语料 A 同路径长度目录两轮 init）：total=**277,025,408 B = 1× 基线逐字节相等（+0.00%）**，`store.cwebshard` 静息不存在、run 零残留；peak 1,084 / 1,179 MB（基线 1,348 之下），wall 13.4 / 14.5 s（≤3× 达标）；增量 probe peak 493 MB（写出瞬间峰值如披露仍在，留 5e 复测）。测量口径注：首轮用长了 2 字符的同级目录名复跑时 store +678 KB，系内嵌绝对路径每段 +2 B 的字节工件（records 容器两轮逐字节相等、同长度目录名复跑即归零），非布局回归。
> **落地记录（4d-1）**：v20 分节信封三段提交——`5a0920e` crc32（one-shot + streaming，已知向量 0xCBF43926 / 0 / 0xE8B7BE43）→ `9f70043` Red（§8 表名 `should_read_v20_section_table_and_skip_unused_sections` + 牙齿 `should_reject_a_section_whose_crc32_or_table_bounds_are_broken`，合法编译 Red = 仅缺 API）→ `ac9f794` Green → `5afde6a` 测试加固。**布局**：定长头 25 B（magic|version|count|flags）+ 32 B×7 表项（tag/kind/offset/len/crc32/reserved）+ 8 B 对齐分节；payload = 独立 bincode fixint 流（与 v19 顶层 `bincode::serialize` 同编码，hexdump 已核）。分节 = META（version/project_name/created_at/updated_at/sidecar/sidecar_body_records）/ GRAPH（**整体，三分留 4d-2**）/ MANIFEST / FINGERPRINTS / LOCK_CLAUSES / PREDICATES / ROUTINE_PARAMS。**写**：temp+rename 沿用；占位表先行，每节经 `SectionSink` tee 流盘即得 len+crc32（90 MB 级图节零额外 RAM 副本），`into_inner` 后 seek 回 25 回填真表（表宽不变，既有 offset 全部保持有效）。**读**：`load_bincode_with_profile(path, profile)` 先把全表对文件长度校验（count∈(0,4096]、起始对齐、越界、重复 tag 一律以「section table」错误拒绝），再对 profile wanted 的节以 64 KB 分块流式 crc32 校验后 seek+take+limit 解码；跳过的节一个字节都不读、字段保持默认。`load_bincode` = `LoadProfile::full()` 委托（默认行为不变）；legacy 无头流与 bad-magic 友好错误路径原样保留；`peek_version` 零改动（前 13 B 不变）。STORE_VERSION 19→20，两处镜像断言按守则同步（仅数值与措辞）。**牙齿加固**（`5afde6a`）：四张映射的内容锚定断言（杀 tag 接线互换）+ payload-EOF 错误文案与「section table」措辞分离（让表边界检查拥有专属击杀信号）。**变异电池 10/10 击杀**：M1 profile 调用点旁路、M2 crc 门拆除、M3 表越界检查拆除、M4 写侧对齐拆除、M5 tee 停止累加、M6 表回填置空、M7 FINGERPRINTS→lock 字段互换、M8 `wants` 恒真、M9 `without` 无效、M10 头部版本门拆除（由 issue-180 CLI 集成臂「version 8」错误文案击杀，唯一需重建二进制的臂）。**语料 A 复账**（bin@`5afde6a`，同路径长度 4 字符目录两轮 init）：store = **96,367,446 B（+264 B = 表 224 + 头扩 12 + 对齐 pad 28，两轮逐字节一致）**、records 180,658,226 B 逐字节不变、total 277,025,672 B = 基线 **+0.0001%**（≪ +25% 封边）；peak 1,311 / 1,210 MB（基线 1,348 之下）、wall 均 13.02 s（≪3×）、容器静息不存在、run 零残留。门禁：fmt / clippy(-D) / check(analyze) / 全量 test 55 ok 块 1,391 passed 0 failed。**注 1 勘误（PR #221 复核，随 5b-1 落账）**：bincode 1.x 的 `allow_trailing_bytes` 只作用于对完整字节切片的 `deserialize`，`deserialize_from` 本就不检查 reader 余量——正确措辞 = 「节内 trailing 字节不校验（crc 已门住字节）」，PR body 原「trailing 字节即失败」的说法作废；解码严格性由 crc + `take(len)` + `with_limit` 三者承担。

> **落地记录（5b-1）**：两段八提交（#222 注 5 订正：C1–C4 六笔 + fmt + docs）——`3b69226`/`931369c`（C1：save 产节）→ `5fd9b54`/`73e2b09`（C2：serving 视图）→ `721837a`/`1abcbf2`（C3 读侧门 + C4 特征测试）→ `733278a` fmt。**决策**：§11.5-1 两层常驻索引落为 v20 store 追加节 **8 SYMBOL_SUMMARY / 9 ADJ_SUMMARY**（处置 A 删 `store.cwebshard` 后重新归家：save 时落盘、serving profile 加载）；STORE_VERSION **保持 20**——append-only 前后兼容：旧读者按表位跳过未知 tag，`GraphStore` 无对应字段故 `full()` 永不请求 8/9，两节只被独立视图 `ResidentIndexes`（`src/graph/store_index.rs`，`LoadProfile::serving()` = META|8|9）消费，测试实证 GRAPH 节一个字节都不解码。**层① 符号摘要**：entries {key = NodeKey Display（`from_node` 已小写，单键即可）、kind、schema、idx、body = SidecarRef} 按 (key,idx) 排序 + `ordinal_by_idx` 逆置换；body 引用在 **flush_records 之后**捕获 = flush 后规范容器指针（§9.3 纯投影，无新增可变状态）；`lookup_key` = 排序数组 partition_point 二分、`by_prefix` = 前系上界（末字节 bump）。**层② 邻接摘要**：dense NodeIndex 上的 CSR {in/out_nodes = 邻节点 idx、in/out_edges = 边槽、offsets len = node_count+1}，逐节点表按边槽显式排序（`edges_directed` 逆插入序）；**邻节点 idx 与边槽并储**——缺前者则 5b-2 作答须回读 GRAPH 节（隐性依赖 4d-2 三分），缺后者则 4d-2 骨架寻址无锚。**读侧门（#221 注 2/3/4 全部兑现）**：注 2 META pinning（加载 GRAPH 必并读 META，灭「`Stored` 指针 + records_missing_error」组合陷阱）；注 3 kind 门（wanted 节声明 kind≠bincode 即拒「declares unsupported kind」；跳过节保留按位前向兼容）+ `parse_prefix` 表铺砌/重叠检查（「sections … overlap」）；注 4 tag≥32 显式拒（「not addressable by a load profile」，LoadProfile u32 位集不可达，灭静默 no-op）。**拒收面**：版本≠20 直拒；缺 8/9 点名缺失层（「predates the symbol/adjacency summary layer (re-analyze)」）；形状自证——symbol entries↔ordinals 双射且值域受限、CSR first==0 / last==catalog 长度 / nodes==edges 长 / 单调。**牙齿**：C1 `should_emit_symbol_and_adjacency_summary_sections_on_save`（4 节点 2 边 fixture：表 tags、键字节序（`_`<`k`）、逆置换、canonical ref 与加载后槽位相等、CSR 内容、端点和==2×edges）；C2 `should_load_resident_indexes_without_decoding_the_graph_section` + `should_refuse_resident_sections_that_disagree_with_themselves`（payload 末 u32 改写并回算合法 crc——只有形状自证能拦）；C3 `should_pin_the_meta_section_whenever_the_graph_is_loaded` / `should_gate_a_wanted_section_on_its_declared_kind` / `should_refuse_overlapping_or_unaddressable_section_tables`。**披露（非 Red）**：C4 `should_recapture_the_summary_layers_after_an_inline_write_back` 为特征/回归闸——load→hydrate_body_sql→save→重载视图，generation 前进、逐节点 ref 与回写后槽位全等、正文经新代可读；「捕获一致」由 flush 后构造性保证，首跑即绿，如实入账。**变异电池 13/13 全杀**：M1 删节 emission、M2 丢 body ref、M3 ordinal 清零、M4 去 catalog 排序、M5 offsets 串错位累加、M6 serving→full、M7 删 META pin、M8 删 kind 门、M9 删重叠检查、M10 删 tag≥32 检查、M11 删 CSR 带、M12 `lookup_key` 右界改严格小于、M13 in/out 接线互换。**语料 A 复账**（bin@`733278a`，同路径长度 4 字符目录两轮 init）：store = **105,095,712 B（较 4d-1 +8,728,266 = tag8 3,798,157 + tag9 4,930,040 + 表两枚 64 + 对齐 padding 净增 5，两轮等长）**、records 180,658,226 B 逐字节不变、total 285,753,938 B = 1× 基线 **+3.15%**（≪ +25% 封边）；peak 1,273 / 1,098 MB（基线 1,348 之下，与 4d-1 的 1,311/1,210 同档——索引在 save 段流式产出，不加峰）、wall 14.22 / 14.15 s（vs 13.02，≈+9%，≪3×）、容器静息不存在、run 零残留。**常驻斜率账**：8.73 MB ÷ (43,600 节点 + 286,324 边) ≈ 87 B/节点 + 8.6 B/端点，两节合计 ≈ store payload 的 8%，显著小于 GRAPH+records 足迹，满足 §11.5-1 斜率红线；条款 4（serving 稳态 RSS ≤ W）封顶验证在 5b-2。门禁：fmt / clippy(-D) / check(analyze) / 全量 test 55 ok 块 **1,398 passed** 0 failed（较 4d-1 +7 例）。**#222 注 1/2/3 补强 + 注 4/5 订正（随 5b-2 落账）**：注 1——「双射」当时只查长度+值域，5b-2 C0 已补 ordinal 唯一性、`entries[i].idx` 逆像一致、(key,idx) 有序三带；注 2——CSR in/out 长度对称从 `debug_assert_eq!` 改显式 `Err`，形状自证拆 in/out 双臂；注 3——`meta.version` 与信封不一致拒收（一行 belt）；注 4——by_prefix 末字节 bump 的极端形态措辞订正为「非法 UTF-8 入口是末字节 `0xBF`（如 `"ÿ"`）」，PR #222 正文「全 0xFF」说法作废（历史不追改）；注 5——本段计数改「八」。

> **落地记录（5b-2）**：分支七提交 + 本 docs 笔——`64213fd`/`a7d7abb`（C0：#222 注 1/2/3 消费前置补带）→ `4aa9ea0`/`d07a474`（C1：`ServingStore`）→ `a3267f7`/`d0667c6`（C2：serve/mcp 接线）→ `9d13a00`（refactor + fmt）。**决策（§11.5-2 口径替换）**：字面的「shard 级 LRU 封顶」改为**常驻启动视图 + 整图 decode-once**（`src/graph/store_serving.rs`）——现有 serve/mcp 答复面几乎全部需要节点/边 payload，逐 shard 按需水合要重写全部答复器且输出逐字节孪生无把握；故 boot 只绑 `ResidentIndexes`（META|8|9），计数/空判定从常驻层作答，首个触达 payload 的查询持锁执行一次 `load_bincode`（Arc 备忘，并发首查共享），此后句柄即常驻。缓存不新建第三层：body 仍走 `SidecarReader` O(1) pread，CA 缓存沿用 store.rs 既有 512 条/8 MiB 双封顶。`graph()` 无一致性趟：`load_bincode` 尾部 `rebuild_graph_indexes()` 已自愈，boot 旧调 `ensure_consistency_with_progress` 对新载 store 可证空转（变异 M8/M9 幸存证实该面无牙），新路径删调用并注释在案。**回退面**：缺 8/9 层或摘要损坏 → eprintln WARN + eager（≤5b-1 行为原样）；JSON 与刚 analyze 完的 store 走 `from_store` = Eager；人类测试接缝 `AppState::from_store` 签名不变。**如实披露**：① GRAPH 节损坏（crc 合法）的 store 现在 boot 照常起、计数照常答，故障推迟到首查（mcp 回 error JSON / serve 500）——加载侧与故障面解耦是本刀语义；② `mcp_load`/`serve_load` 水线探针在 lazy 路径常态通过（boot 只剩索引斜率），条款 1 保护实质仍落在 analyze/decode 侧；③ CLI `analyze` 输出与 store 字节零变化（本刀不产节）。**牙齿**：C0 `should_refuse_a_meta_section_whose_version_disagrees_with_the_envelope` / `should_refuse_symbol_ordinals_that_are_not_a_bijection`（重复→bijection、交换→inverse 双臂）/ `should_refuse_symbol_entries_that_are_not_key_sorted` / `should_refuse_asymmetric_csr_offset_tables`（Red 形态 = 首跑 debug_assert panic，正是 #222 注 2 release 盲区）；C1 `should_serve_startup_answers_without_decoding_the_graph_section`（GRAPH 灌 0xAB 后计数照常、decode 必败且点名 section 0x2）/ `should_decode_the_graph_section_once_on_first_payload_touch`（`Arc::ptr_eq` 锁备忘）/ `should_fall_back_to_an_eager_view_when_the_summary_layers_are_absent`（表 count 改写模拟缺层年代）/ `should_wrap_an_already_hydrated_store_as_an_eager_view`；C2 `should_open_a_serving_store_without_hydrating_the_graph_section`（project 接缝）+ `should_boot_serve_state_without_decoding_the_graph`（AppState 启动）。**变异电池**：12 探针 = M1–M5 逐 belt 拆、M6 open 即水合、M7 删解码备忘、M10 缺层硬拒、M11 计数接错层、M13 project 接缝强制 eager、M8/M9（空转 ensure 行）——**10 杀，2 幸存即删线**（幸存面 = 可证空转，不作行为证据）。**语料 A 复账**（bin@`9d13a00`，项目目录 = 5b-1 账本 m5b1/run1/src 原封，store 105,095,712 B 逐字节相符——零 emission 变化）：mcp §9.3 式 ps 采样（initialize + stats + lineage + node_detail，窗口 5 s boot / 10 s 查询）：eager 臂（bin-5b1）boot **263 MB** = post 263（复现 264 基线）；lazy 臂两轮 boot **23 MB（−91%，纯索引斜率）** = post **288 MB**（≈ eager + 常驻索引，≪ W=2,048 MB）；serve 臂 eager 264 / lazy 277，`/api/v1/stats`（453 B）与 lineage JSON **双臂逐字节一致**（孪生红线），rebuild 标记 0（健康 store stderr 无 stale indexes）。**§11.5-4 口径替换生效**：「≤ store×2」作废，条款 4 = 稳态 ≤ W 且 ×3 语料增量 ≤ 20%·W，后者入 5e 夹具验收。门禁：fmt / clippy(-D) / check(analyze) / 全量 test 55 ok 块 **1,408 passed** 0 failed（较 5b-1 +10 例）。**落地补记**：squash 为 main `63e6a8f`；复核后 CI rust 1.101 追加点名 `store.rs` 五处 `map_err(&io_err)`（needless_borrows_for_generic_args，本地 1.100 未带出该 lint），分支上以 `a5b674d`/`538f833` 两笔等价修正（零捕获闭包为 Copy）后再落地。#223 复核注 1（`graph()` 惰性 decode 后无后续 RSS 门，实测 post ≪ W 故非阻塞）记为后续项：语料增大时再议 decode 成功后补 `check_rss_limit` 或订正措辞。

> **落地记录（注清）**：分支六提交——`e65d430`/`6ac1b7e`（B1：#219 注 1/2）、`265152a`/`2466dc5`（B2/B3：#220 注 1/2/3）（含本 docs 笔）。**落地面**：① `RunCursor::advance` 改回传 `Result`，`finish` 两处调用点 `?` 传播——中途条目读错不再吞成短索引，`stage=shard_resolve mode=maps_fallback` WARN + RAM 回落恢复为 #219 承诺的语义（上游 `resolve_unresolved_nodes_runs` 的 Err 分支原样存在，零接线）；② `DiskRunBuilder` 加 `consumed` 位 + `Drop`：未 finish 即弃或合并中途失败，自删 spill `.crunpart` 与半写 base（`DiskRunIndex` 侧原有 Drop 契约不动）；③ `DiskRunIndex::open` 补两条带——`offsets[0]==0`（「first offset is not zero」）与全表非降（「offset table is not monotonic」），杜绝 `decode` 的 `end - start` 下溢 panic——#218 注 1 同族的 runmerge 实例就此闭合；④ `CODEWEB_KEEP_SHARD` off 值扩集：`0`/`false`/`off`/`no`（trim + 大小写不敏感，#220 注 1）；⑤ 容器删除从「本轮 flush 过才删」改为**保存成功无条件扫**（#220 注 2）：先前 KEEP 轮或旧版本留下的 `store.cwebshard` 随任何一次成功 save 清除；`KEEP` 置位仍不扫；⑥ 删除失败除 `NotFound` 外记 WARN（消息含路径，#220 注 3），健康路径照旧 warn-free（既有断言不伤）。**不闭姿态（如实）**：#219 注 3（`ShardContainer::write(...)?` 硬失败面）按 #220 复核裁决维持「记录边界、不改码」；#220 注 4（RSS 硬终止后容器残留）仍等下一次成功 save 扫掉——本 PR 把等待条件从「下一轮须再次 flush」放宽为「任何成功 save」，未做终止侧删除；#218 注 1/4/5 按**归家作废**闭合：容器经处置 A 已无生产消费者，其「5b 消费前置」防线由 `ResidentIndexes` belts（5b-1/#222 注）+ `ServingStore`（5b-2）+ 本轮 runmerge belts 分接。**牙齿**（6 新例，人类测试零改动）：runmerge `should_fail_the_merge_when_a_spill_run_is_truncated_mid_entry`（第二块 spill 砍尾 3 B → finish 必败 + 零残留）/ `should_remove_spill_files_when_a_builder_is_dropped_unfinished` / `should_refuse_non_monotonic_or_misaligned_offset_tables`（双臂独立措辞）；runtime `should_treat_intuitive_off_words_as_off_for_keep_shard`；集成 `should_sweep_a_foreign_container_even_when_this_run_never_flushes`（shard_build=false 轮扫旧容器且 warn-free）/ `should_warn_when_a_stale_container_cannot_be_removed`（占位目录不可删 → WARN 点名 + store 照常提交）。**变异电池 7/7 全杀**：MA advance 恢复吞错、MB Drop 停清（consumed 强制真）、MC 零起点带拆、MD 单调带拆、ME off 值回退、MF 扫描停用、MG WARN 分支静默。**门禁**：fmt / clippy(-D) / check(analyze) / 全量 test 55 ok 块 **1,414 passed** 0 failed（较 5b-2 +6 例）。**落地补记**：squash 为 main `87d953d`（叠于 #223 `63e6a8f`）；#223 落地后 CI rust 1.101 的 `store.rs` lint 修正经 main 合流带入本链，docs 冲突取分支侧后由 #225 合并笔恢复 5b-2 落地补记。

> **落地记录（5e）**：harness 入库 `docs/ledger/waterline.sh`（四子命令 fixture / analyze / mcp / disk）。**验收中自我修正两处口径，如实入账**：① 首版 analyze 子命令计时「静默 init 之后的 analyze」——但 `cmd_init` 内联执行全量 analyze（src/main.rs），首轮矩阵的 peak 0 / wall 0.05–0.47 s 全部是 "Up to date" 空转读数（store 其实已由 init 建好）；改为计时 `init --force` 本身（与 5b-1 基线账同法）+ 先删旧 `.codeweb`/`codeweb.toml` + time 块缺失即 PARSE_FAIL 出声 + 无 "full build" 行提示。② records 容器实名 `store.bincode.records`（另有 `store.bincode.manifest`），disk() 增报 `store_plus_records` = 条款 5 账面口径（与 277,025,408 B 基线同口径；`total` 另含 manifest/parse.log，仅参考）。**复核注 1 修正**：total 行原写 `find -exec stat -f %z {} +`，部分 BSD find 实现会把 `%z` 当文件名传给 stat → **静默计 0**；改 `-print0 | xargs -0 stat -f %z`，三档复测 total 与原账一致（309,487,205 / 448,142,401 / 656,164,288 B）。**夹具**：语料 A = flux-gauss added_sql 14,616 SQL，APFS clone 逐套 `setK-<dir>` 改名目录（条款 3「同路径副本按 NodeKey 合并出假 ×1」形态就此杜绝），5 顶层目录 ×{1,3,6} 套 = **14,617 / 43,851 / 87,702 文件**（多出 1 个 = `sequence/readme.txt` 非 SQL 文件随目录克隆，s1 加一节点）。bin = 5e 分支 Rust 侧链尾（注清 `34c2265` 起零生产 diff；harness 笔 `826f1b1` 仅 docs/脚本），默认水线 W=2,048 MB @16 GB 机器，`/usr/bin/time -l` 三轮全新建库：
>
> | 夹具 | 文件 | EXIT | peak MB | wall s | store+records B |
> |---|---|---|---|---|---|
> | s1（×1 同态复账） | 14,617 | 0 | **1,274** | 12.99 | 287,788,634 |
> | s3（×3 改名目录） | 43,851 | 0 | **1,555** | 41.00 | 384,212,060 |
> | s6（80k 锚点 ≈6×） | 87,702 | 0 | **1,997** | 114.25 | 528,844,051 |
>
> mcp on s3（§9.3 式 ps 采样：initialize+stats+lineage+node_detail，5 s boot / 10 s 查询窗）：boot **33 MB** / post **445 MB** ≤ W；ids 2/3/4 全应答；rebuild 标记 0。**复核补测（注 2）**：mcp on s6（同一采样窗，target `deposit_save_data`）boot **47 MB** / post **567 MB** ≤ W，ids 全应答、rebuild 标记 0——条款 6「8 万级完成 init + mcp 查询并以 0 退出」就此严格闭合。**条款判定**：**2** 三档 peak 全 ≤ W ✓（6× 档距水线余量 51 MB；更大规模不再承诺静默通过——越线走条款 1 优雅终止、EXIT≠0 出声）；**3** ×3 平坦度 Δpeak = 1,555 − 1,274 = **281 MB ≤ 409.6 MB** ✓；**4** serving 稳态 ≤ W ✓（本 PR s3 现地复验 + #223 语料 A 账 boot −91% / post 288；加载侧不整库水合 = ServingStore 常驻视图，boot 33 MB 即纯索引斜率的直接读数）；**5** wall s1 12.99 s ≈ 基线 13.2 s 的 **0.98×** ≤3× ✓，磁盘 s1 store_plus_records 287,788,634 = 基线 **+3.89%** ≤ +25% ✓（records 180,658,226 与 5b-1 账逐字节相等；store +2.03 MB 由改名前缀嵌入路径与 readme 节点解释——夹具非字节级同源）；**6** 80k 锚点：s6 87,702 文件 **EXIT=0** ✓，且同项目 mcp 查询实测闭合（boot 47 / post 567 MB）。**旁账**：shard flush 账单随规模走（s3 blocks=22 / 184,642,491 B；s6 blocks=44 / 353,324,142 B），post-pass `mode=runs spill_runs=24` ×3/×6 均走外部归并臂，warn 随语料线性（8,687 / 22,635 / 43,557），`store.cwebshard` 三档静息均不存在（处置 A 兑现）。**如实边界**：×3 的过程节点按 NodeKey 合并（s3 nodes 66,497 vs s1 45,111，非 ×3）——文件/边/records/parse.log 真实 ×3，平坦度读数因此含合并红利；wall 超线性（×3 语料 3.2× 时间）来自边数 ×3（385k→1,156k）而非节点，条款 5 的 ≤3× 口径锚在 1× 基线对比、s1 达标。**门禁**：本 PR 零 Rust 生产 diff，fmt/clippy/test 沿用注清链尾（1,414 passed）；harness 自检 = mini 夹具真实读数（peak 11 MB / 含 full build 行 / PARSE_FAIL 臂可触发）+ 三档矩阵全程跑通；复验轮 = total 修正后三档复测同账 + s6 mcp 补测在案。**事后终把关（#225 复核追加，原始交付语料独立复跑同法矩阵）**：条款 1–6 全部独立成立——三档复测 peak 1,252 / 1,566 / 1,812 MB、wall 14.76 / 44.42 / 113.82 s、Δpeak 314 ≤ 409.6、磁盘 +0.6%~1.4% 偏差（路径前缀），mcp 三档 boot 23 / 33 / 47 MB、post 291 / 448 / 685 MB 全 ≤ W，serve 惰性稳态 23→281 MB，`CODEWEB_RSS_LIMIT_MB=1` 三路 rc=1 牙齿未钝化；披露 s6 mcp post 685 > 台账 567（lineage 目标与采样窗差异，仍 ≪ W）与跨套重名目标 serve lineage 400「Multiple matches」（NodeKey 并存的夹具形态，非回归）。

### 11.8 排序与关闭语义

1. **4a 独立小 PR 先行**（条款 1，立刻消灭"静默 SIGKILL"原始症状）→ 2. 4c-3 批次（压常数 + 噪声收敛）→ 3. 5a → 4. 5b → 5. 5e 夹具逐档验收条款 2–5 → #202 关闭。
- 若 5a 后平坦度不达标：回本节把剩余 O(N) 项补进账本继续削，**不接受**以"再降一档线性线"替代关闭。
- 本文 §9.2/§9.3 保留为回归带：每步合入仍按旧命令复测，防常数回退。
