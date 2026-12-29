---
title: 快速上手
linkTitle: 快速上手
description: 构建 codeweb、分析一个真实项目，并追踪第一条调用链。
weight: 10
---

## codeweb 做什么 {#what-codeweb-does}

codeweb 解析源码目录并构建有向语义图，核心链路连接四层:

```text
Java 方法 ──InvokesMapper──▶ MappedStatement ──CallsProcedure──▶ 存储过程 ──DirectCall──▶ 存储过程
                                                                    │
                                                                    └──TableAccess──▶ 表
```

- **SQL 层**:从 openGauss / GaussDB 方言的 SQL 中解析存储过程、函数、包、表、视图、触发器等 DDL 对象。
- **Mapper 层**:从 XML mapper 文件中解析 MyBatis/iBatis 的 `<select>` / `<update>` / `<insert>` / `<delete>` 语句。
- **Java 层**:用 tree-sitter 解析方法与类，并抽取注解与 JDBC 调用中内嵌的 SQL。
- **JSP 层**(默认 feature `jsp`):抽取 scriptlet、declaration、expression 中内嵌的 SQL。

图谱支持双向查询:谁调用了某个存储过程、某个 Java 方法触达了哪些表、修改一张表会影响什么。

## 从源码构建 {#build-from-source}

codeweb 是单一 Rust crate，需要最新 stable 工具链。

```bash
git clone https://github.com/c2j/codeweb.git
cd codeweb

# CLI + TUI + JSP + Java 抽取(默认 features)
cargo build --release

# 加上 HTTP 服务器与浏览器 UI
cargo build --release --features serve

# 加上面向 LLM 客户端的 MCP 服务器
cargo build --release --features mcp

# 全部功能
cargo build --release --features full
```

二进制位于 `target/release/codeweb`。可用子命令取决于 feature 组合:`serve` 需要 `serve` feature,`mcp` 需要 `mcp` feature。完整 feature 矩阵见[架构]({{< relref "architecture" >}})。

## 创建项目 {#create-a-project}

`codeweb init` 写入 `codeweb.toml` 与 `.codeweb/` 状态目录，登记待分析源码目录，并立即执行首次全量分析:

```bash
codeweb init my-project \
  -d ./src/main/java \
  -d ./src/main/resources/mapper \
  -d ./sql
```

- 不带 `--root` 时，项目创建在当前目录，每个 `-d` 路径只登记为分析路径。`-d` 指向当前目录之外时，项目也不会被建到那边。
- `--root <dir>` 把项目创建到 `<dir>`。目标目录非空且没有 `codeweb.toml` 时会拒绝，除非加 `--force`。

生成的 `codeweb.toml` 控制分析范围:

```toml
[project]
name = "my-project"

[analysis]
paths = ["./src/main/java", "./src/main/resources/mapper", "./sql"]
# exclude = ["**/test/**"]
# discriminator_columns = ["operation_no"]

[analysis.java]
# extra_sql_methods = ["doQuery"]
# extra_sql_var_patterns = ["QUERY"]
```

## 分析与巡检 {#analyze-and-inspect}

在你执行 `codeweb init` 的同一目录——即存放 `codeweb.toml` 的项目根——运行(或在任意目录传 `-p <dir>`):

```bash
codeweb analyze        # init 已执行过首次分析，这里按增量刷新
codeweb stats          # 按类型统计节点/边数量
codeweb files          # 已分析文件及节点数
codeweb diff           # 距上次分析的变更
```

之后的 `codeweb analyze` 只重新解析指纹(blake3 哈希)有变化的文件，迭代很快。需要强制全量时，删除 `.codeweb/fingerprints` 状态即可。

## 追踪第一条调用链 {#trace-your-first-chain}

使用仓库自带的演示源码，在 codeweb 检出目录内执行:

```bash
codeweb init demo \
  -d lib/codeweb-complex-demo/sql \
  -d lib/codeweb-complex-demo/xml \
  -d lib/codeweb-complex-demo/java
codeweb analyze
codeweb trace "process_order"
codeweb trace-sql "UPDATE inventory"
```

`trace` 以树形打印匹配节点的上游调用方与下游被调用方。`trace-sql` 按 SQL 片段搜索 `MappedStatement` 与 `JavaSql` 节点，并回溯到能触达它们的 Java 方法。

## 选择交互方式 {#pick-an-interface}

| 使用面 | 命令 | Feature | 提供能力 |
| ------ | ---- | ------- | -------- |
| CLI | `codeweb <command>` | 默认 | 全部分析与导出命令 |
| TUI | `codeweb tui` | 默认 | 终端浏览器，支持搜索与节点详情 |
| 浏览器 UI | `codeweb serve` | `serve` | Cytoscape.js 画布 + REST API |
| MCP | `codeweb mcp` | `mcp` | 面向 LLM 客户端的 11 个 JSON-RPC 工具 |

## 下一步 {#next-steps}

- [CLI 参考]({{< relref "cli-reference" >}}) —— 全部命令与参数。
- [图模型]({{< relref "graph-model" >}}) —— 节点类型、边类型与命名规则。
- [追踪与查询]({{< relref "trace-and-query" >}}) —— 影响分析与 JSON 查询引擎。
- [HTTP API]({{< relref "serve" >}}) 与 [MCP 工具]({{< relref "mcp" >}}) —— 自动化集成。
