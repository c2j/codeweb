---
title: 追踪与查询
linkTitle: 追踪与查询
description: 追踪调用链、检查可达性、计算影响面、按 SQL 片段搜索，以及执行声明式 JSON 查询。
weight: 30
---

## 追踪 {#trace}

`codeweb trace <FROM>` 围绕节点游走完整调用链，打印上游调用方与下游被调用方。默认按节点键做子串匹配。

```bash
codeweb trace "process_order"
codeweb trace "process_order" --style path     # 平铺路径列表，非树形
codeweb trace "t_order" --exact                # 大小写不敏感的精确键匹配
codeweb trace "order.*insert" --regex          # 节点键正则匹配
codeweb trace "calc" --all-matches             # 处理所有匹配节点
codeweb trace "calc" --fail-on-multiple        # 匹配歧义时报错
codeweb trace "trim" --builtfunc               # 显示内置函数调用(默认隐藏)
```

## 详情 {#detail}

`codeweb detail <NAMES>...` 显示每个节点的直接上游/下游，可选附带源码上下文:

```bash
codeweb detail "calculate_total"
codeweb detail "calculate_total" --files          # 列出链路涉及的源码文件
codeweb detail "pkg_order" --summarize-tables     # 聚合包的读写表访问
codeweb detail "v_order" --related-ddl            # 附带索引、同义词、触发器
codeweb detail "v_order" --verbose                # 附带 DDL 源文本
codeweb detail "calculate_total" --depth -1       # 不限深度(默认 1)
```

`--depth` 接受 `1`(直接)、`0`(仅目标)、`-1`(不限)。

## 可达性检查 {#inspect}

`codeweb inspect` 查找连接两个及以上节点的有向路径，覆盖所有边类型:

```bash
codeweb inspect "createOrder" "pkg_payment"
codeweb inspect "createOrder" "pkg_payment" --max-depth 15 --max-paths 10
codeweb inspect "createOrder" "pkg_payment" --style tree
codeweb inspect "createOrder" "pgl_unused" --unreachable   # 同时显示 0 条路径的节点对
```

## 影响分析 {#impact}

`codeweb impact` 回答"这次改动会影响什么"——按文件或按节点。两个目标参数互斥:

```bash
# 文件内全部节点的上下游(JSON，可接入 git diff 钩子)
codeweb impact --file src/main/java/com/example/OrderMapper.java --format json

# 单个符号
codeweb impact --node "proc_create_order" --format text

# 加深遍历并限定边类别
codeweb impact --node "orders" --depth 2 --edge-types call,dataflow
```

`--edge-types` 接受 `all`(默认)、`call`、`dataflow`、`reference`、`composition`、`inheritance`。

## 按 SQL 片段搜索 {#search-by-sql-fragment}

`codeweb trace-sql` 按 SQL 文本(大小写不敏感子串)搜索 `mapper` 与 `sql` 节点，并回溯到调用它们的 Java 方法:

```bash
codeweb trace-sql "UPDATE inventory SET"
codeweb trace-sql --file fragment.sql     # 从文件读取片段(避免 shell 引号转义)
codeweb trace-sql - <<'EOF'
SELECT * FROM orders WHERE status = 'PENDING'
EOF
```

## 去重 {#deduplicate}

`codeweb dedup` 合并重复节点与边(例如同一张表在多个分析阶段分别以有 DDL / 无 DDL 形式出现):

```bash
codeweb dedup --dry-run          # 仅预览
codeweb dedup                    # 原地去重
codeweb dedup -o cleaned.bincode # 写入新的 store
```

## 声明式查询 {#declarative-queries}

`codeweb query` 对图谱执行 JSON `QuerySpec`。一个 spec 由三部分组成:`start`(起点节点)、`steps`(遍历)、`collect`(结果形态)。

```bash
codeweb query --spec '{"start":{"type":"proc","name":"order"},"collect":"nodes"}'
codeweb query --file spec.json
```

| 字段 | 取值 | 含义 |
| --- | --- | --- |
| `start` | `type`、`name`、`schema` | 起点节点;三个字段均可选 |
| `steps[]` | `{"action":"outgoing","edge_categories":[...],"max_depth":N}` | 沿出边遍历 |
| | `{"action":"incoming", ...}` | 沿入边遍历 |
| | `{"action":"filter","type_tag":"table","schema":"public"}` | 过滤当前节点集 |
| | `{"action":"until","type_tag":"table"}` | 到达某节点类型即停止 |
| `collect` | `nodes`(默认)、`paths`、`subgraph` | 结果形态 |

`edge_categories` 接受 `call`、`composition`、`dataflow`、`reference`、`inheritance`，见[边类型]({{< relref "graph-model" >}}#edge-kinds)。同一 spec 格式也适用于 HTTP(`POST /api/v1/query`)与 MCP(`codeweb_query`)，一份 spec 可同时服务 CLI、脚本与 LLM 客户端。
