---
title: 架构
linkTitle: 架构
description: codeweb 的构建方式 —— 解析流水线、图存储、feature 矩阵、模块地图与扩展点。
weight: 90
---

## 流水线 {#pipeline}

```text
扫描 (globset) → 加载(编码检测) → 解析(rayon，并行)
      │                │                          │
      │           SQL: ogsql-parser          调用关系
      │           XML: iBatis loader          (caller, callee, Edge)
      │           Java: tree-sitter-java           │
      │           JSP: 预处理为 Java                ▼
      ▼                                    GraphBuilder
  指纹 (blake3)                                    │
 (增量重解析)                                      ▼
                                         GraphStore (petgraph)
                                                │        │
                                     bincode 落盘       内存索引
                                                     │         │          │
                                                 CLI/TUI   serve (axum)  mcp (rmcp)
                                                              │
                                                   导出: dot / json / mermaid / ndjson
```

1. **扫描** —— `parser/scanner.rs` 按配置的 include 路径与 exclude 规则发现文件。
2. **解析** —— `parser/extractor.rs` 在 rayon 线程池上并行处理。SQL 走 [ogsql-parser](https://github.com/c2j/ogsql-parser)(openGauss/GaussDB 方言),mapper XML 走它的 iBatis loader,Java 走 tree-sitter-java,JSP 先经预处理器合成 Java 再复用 Java SQL 抽取。
3. **构建** —— `graph/builder.rs` 把关系变成节点和边，将名称解析为带 schema/包限定符的键，把只被 DML 引用、无 DDL 的目标标记为推测型(`*`)节点。
4. **存储** —— `graph/store.rs` 用 petgraph 保存图并建查询索引，序列化为 bincode 存放在 `.codeweb/` 下，支持 store 的合并与去重，以及基于 blake3 指纹的增量重解析。
5. **服务** —— 同一份 store 同时支撑 CLI/TUI、axum HTTP 服务与 rmcp MCP 服务。

## Feature 矩阵 {#feature-flags}

| Feature | 启用能力 | 默认 |
| ------- | ------- | ---- |
| `cli` | 基于 clap 的命令行 | 是 |
| `tui` | ratatui + crossterm 终端 UI | 是 |
| `java` | tree-sitter-java 抽取 + ogsql-parser 的 Java SQL 抽取 | 是 |
| `jsp` | JSP scriptlet/declaration/expression SQL 抽取(隐含 `java` 与 ogsql-parser 的 `ibatis` feature) | 是 |
| `serve` | axum HTTP 服务、浏览器 UI(rust-embed)、访问日志 | 否 |
| `mcp` | rmcp MCP 服务，工具 schema 由 schemars 生成 | 否 |
| `analyze` | 纯库构建形态(无 CLI/TUI/serve/MCP)，用于把分析能力嵌入其他 Rust 应用 | 否 |
| `search-sql-v2` | 激活增强 token 归一化 SQL 匹配的 search-sql-v2 测试套件;当前只影响测试，各构建的运行时搜索行为一致 | 否 |
| `full` | 以上全部 | 否 |

Feature 组合直接影响运行时:不带 `serve` 或 `mcp` 构建的二进制完全缺失对应子命令。默认构建已包含 Java 与 JSP 的 SQL 抽取;只有服务类接口需要显式启用。

## 模块地图 {#module-map}

| 模块 | 职责 |
| --- | --- |
| `src/main.rs` | clap 入口与命令分发 |
| `src/parser/` | 文件扫描、加载与关系抽取(`extractor.rs`、`ibatis_loader.rs`、`java_loader.rs`、`java_method.rs`、`jsp_loader.rs`、`jsp_preprocessor.rs`、`fingerprint.rs`) |
| `src/graph/` | 图模型:`store.rs`(GraphStore、索引、去重、合并)、`builder.rs`、`traverse.rs`、`lineage.rs`、`cluster.rs`、`columns.rs`、`conflict.rs`、`key.rs`;`query/`(QuerySpec 引擎)、`search/`(模糊 + SQL 搜索) |
| `src/export/` | `dot.rs`、`json.rs`、`mermaid.rs`、`ndjson.rs` |
| `src/import/` | CGEF 文档模型、解析器、校验器、自定义 schema 注册表、路径前缀映射 |
| `src/server/` | axum 路由、handlers、状态、内嵌 UI 资源、访问日志(`serve`) |
| `src/mcp/` | MCP 服务入口与工具定义(`mcp`) |
| `src/tui/` | 终端 UI 应用与主题(`tui`) |
| `src/project/` | `codeweb.toml` 加载与项目生命周期 |
| `locales/` | 仓库根下的 rust-i18n 语言目录(`en`、`zh-CN`) |

## 扩展点 {#extension-points}

- **新源语言**:在 `src/parser/` 下新增 loader，把关系以 `(caller, callee, Edge)` 三元组输出，交给图构建器——JSP loader 是完整范例(预处理为合成 Java，复用 Java 抽取)。
- **外部图谱**:任意工具产出 CGEF JSON 后 `codeweb import`;自定义节点/边类型成为一等 `custom` 节点与 `CustomEdge` 边。
- **自动化**:通过 REST API、MCP 工具，或带 JSON spec 的 `codeweb query` 驱动同一份 store。

## 已知限制 {#known-limitations}

- 动态 SQL(目标字符串非常量的 `EXECUTE IMMEDIATE`)会生成指向 `unres` 节点的 `DynamicCall` 边;codeweb 只解析静态可见的部分，其余标记为未解析，不做猜测。
- JSP 抽取复用 Java SQL 的关键字门控，scriptlet 中的 JDBC escape 调用(如 `{call pkg.x(...)}`)当前会被过滤;JSP 直接调用存储过程需要后续 post-processor 支持。
- 解析器面向 openGauss/GaussDB 方言;其他厂商方言可能只能部分解析或解析失败。
- codeweb 只分析静态源码:运行时配置、反射分发、动态拼装的 SQL，只有在代码里以字面量形式出现时才能被捕获。
