---
title: 血缘分析
linkTitle: 血缘分析
description: 表级与列级血缘，支持上游、下游与双向模式，可导出为 tree、JSON、DOT、Mermaid。
weight: 40
---

## 运行血缘 {#run-lineage}

`codeweb lineage <TARGET>` 计算数据如何流入和流出某张表或某个列:

```bash
codeweb lineage "orders"                                   # 表级
codeweb lineage "orders.status"                            # 列级
codeweb lineage "public.orders.status"                     # 带 schema 的列
codeweb lineage "table:public.orders"                      # 节点键语法，与 trace/detail 相同
```

选项:

```bash
codeweb lineage "orders" --direction upstream    # 谁写入/定义它
codeweb lineage "orders" --direction downstream  # 谁消费它
codeweb lineage "orders" --depth 5               # 递归深度(默认 5)
codeweb lineage "orders" --flow-only             # 隐藏纯引用型来源
```

`--direction` 接受 `upstream`、`downstream` 或 `both`(默认)。

## 输出格式 {#output-formats}

```bash
codeweb lineage "orders" --format json      # 机器可读
codeweb lineage "orders" --format dot -o lineage.dot
codeweb lineage "orders" --format mermaid   # 可嵌入 markdown
```

`--format dot` 与 `--format mermaid` 导出实体子图。默认 `--format tree` 通过 `--view` 支持四种渲染:

| 视图 | 渲染方式 |
| --- | --- |
| `tree`(默认) | 缩进血缘树 |
| `entity` | 仅实体，不含过程 |
| `relation` | 显式 `source──process──▶target` 行 |
| `grouped` | 按连接过程分组 |

## 调整数据流判定 {#tune-flow-detection}

`--flow-only` 会隐藏只引用表而不搬运数据的来源。阈值在 `codeweb.toml` 中配置:

```toml
[lineage]
# 数据流边生效所需的最小列重叠数与占比
```

`[lineage]` 段暴露 flow 阈值(未覆盖时使用 `flow_min_overlap`、`flow_min_ratio` 默认值)。

## 列级分析 {#column-level-analysis}

血缘回答"这个列从哪来"。反问题——"某个过程对它的表施加了哪些过滤、连接与映射"——使用[列级分析]({{< relref "column-analysis" >}})命令 `codeweb columns` 与 `codeweb predicates`。HTTP 等价入口是 `GET /api/v1/lineage`;MCP 等价工具是 `codeweb_lineage`。
