---
title: 列级分析
linkTitle: 列级分析
description: 按过程/包聚合过滤条件、连接、SELECT INTO 映射与谓词 —— 测试数据与 mock 生成的机器可读入口。
weight: 50
---

## 按过程聚合 {#aggregate-per-procedure}

`codeweb columns` 按过程或包导出:硬过滤、连接条件、`SELECT INTO` 映射、枚举/列映射。`--procedure` 与 `--package` 必须二选一:

```bash
codeweb columns --procedure "proc_create_order" --format json
codeweb columns --package "pkg_order" --format json
codeweb columns --package "pkg_order" --table "orders" --format json   # 收窄到单表
```

输出为 JSON(schema 来自 issue #165)。`--procedure` 与 `--package` 使用与 `trace` 相同的子串匹配;匹配到多个节点时命令失败。

## 种子提示 {#seed-hints}

`--format seed-hints`(issue #181)输出一份用于生成测试数据的表需求清单:涉及的表与每表操作、例程签名、硬过滤、跨表等式、判别列取值。每条带 provenance 与 confidence。

```bash
codeweb columns --procedure "proc_create_order" --format seed-hints
codeweb columns --procedure "proc_create_order" --format seed-hints \
  --discriminator "operation_no"
```

- `--discriminator` 指定一个列，其字面取值会被枚举为 `discriminator_values`。该参数可重复，并覆盖 `codeweb.toml` 中的 `discriminator_columns`:

```toml
[analysis]
discriminator_columns = ["operation_no"]
```

默认列表为空:codeweb 没有内置领域知识，需要项目显式启用。

## 谓词 {#predicates}

`codeweb predicates --procedure <NAME>` 将 PL `IF`/`CASE` 条件解析为表列，输出 JSON:

```bash
codeweb predicates --procedure "proc_create_order" --format json
```

`--format json` 是当前唯一支持的取值。

## 标记 WDR 报告行 {#mark-wdr-report-rows}

`codeweb mark` 为 WDR SQL detail CSV 的行标注其与目标图节点的关系——可用于把慢 SQL 报告关联回过程与 Mapper:

```bash
codeweb mark --csv wdr_sql_detail.csv --node "proc_create_order" -o marked.csv
codeweb mark --csv wdr_sql_detail.csv --node "orders" --node "pkg_order"   # 多目标，输出到 stdout
```

## 多接口入口 {#interfaces}

列级分析在所有使用面上都可用:

- CLI:`codeweb columns`、`codeweb predicates`
- HTTP:`GET /api/v1/columns?procedure=...|package=...[&table=...]`
- MCP:`codeweb_column_analysis`(与 CLI 相同的 JSON schema)
