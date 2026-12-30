# codeweb

**Semantic Code Graph Analyzer** — build traversable call/reference graphs across SQL, Java, and MyBatis.

[English](#english) | [中文](#中文)

📄 Documentation: https://c2j.github.io/codeweb/
📄 文档站点：https://c2j.github.io/codeweb/（含离线包 codeweb-docs-offline.zip 下载）

---

<a id="english"></a>

## Overview

codeweb analyzes semantic relationships in source code and produces a directed call/reference graph. It starts from SQL stored procedure call relationships (openGauss / GaussDB dialect), extends through MyBatis/iBatis XML mappers, and bridges to Java method calls — forming a complete `Java Method → Mapper → SQL → Stored Procedure` chain.

```
Java Method ──InvokesMapper──▶ MappedStatement ──CallsProcedure──▶ Procedure ──DirectCall──▶ Procedure
                                                                    │
                                                                    └──TableAccess──▶ Table
```

## Features

- **SQL Stored Procedure Call Graph** — Parse SQL files to extract `CALL` / `EXECUTE` relationships between stored procedures, functions, and packages
- **MyBatis/iBatis XML Mapper Chain** — Link `MappedStatement → SQL → Stored Procedure` via XML mapper files
- **Java Method Calls + Bridge** — Parse Java source to extract method calls and bridge `Java Method → Mapper → SQL → Stored Procedure`
- **Bidirectional Query Engine** — `callers()`, `callees()`, `trace()` (bidirectional), `impact()` (change analysis)
- **Incremental Analysis** — Only re-parse changed files for fast iteration
- **Multiple Export Formats** — DOT (Graphviz), JSON, Mermaid
- **CGEF Import/Merge** — Import external graph data via [CGEF](docs/cgef-user-guide.md) format and merge with local analysis; supports custom node/edge types
- **Interactive TUI** — Terminal-based graph explorer with keyboard navigation, search, and node detail
- **HTTP Server + Browser UI** — Cytoscape.js-based interactive visualization with RESTful API (feature-gated behind `serve`)
- **Declarative Query API** — JSON QuerySpec for complex multi-step traversals with filter, path collection, and subgraph extraction
- **SQL Fragment Search** — Find MappedStatement / JavaSql nodes by SQL content and trace back to Java callers
- **i18n** — Chinese and English interface (via rust-i18n)

## Stack

| Component | Technology |
|-----------|-----------|
| Language | Rust (latest stable) |
| SQL Parsing | [ogsql-parser](https://github.com/c2j/ogsql-parser) (hand-written recursive descent parser for openGauss/GaussDB) |
| Graph | [petgraph](https://crates.io/crates/petgraph) (in-memory directed graph) |
| Java Parsing | [tree-sitter-java](https://crates.io/crates/tree-sitter-java) |
| XML Parsing | via ogsql-parser `ibatis` feature |
| CLI | [clap](https://crates.io/crates/clap) |
| TUI | [ratatui](https://crates.io/crates/ratatui) + [crossterm](https://crates.io/crates/crossterm) |
| HTTP Server | [axum](https://crates.io/crates/axum) + [tokio](https://crates.io/crates/tokio) (feature-gated) |
| Browser UI | Cytoscape.js + dagre layout (embedded via [rust-embed](https://crates.io/crates/rust-embed)) |
| i18n | [rust-i18n](https://crates.io/crates/rust-i18n) (en, zh-CN) |
| Progress | [indicatif](https://crates.io/crates/indicatif) |
| Hashing | [blake3](https://crates.io/crates/blake3) (file fingerprinting) |
| MCP | [rmcp](https://crates.io/crates/rmcp) (Model Context Protocol server, feature-gated) |

## Installation

### Build from Source

```bash
git clone https://github.com/c2j/cobweb.git
cd cobweb

# Build CLI + TUI (default features)
cargo build

# Build with HTTP server + browser UI
cargo build --features serve

# Build all features
cargo build --features full
```

### Feature Flags

| Feature | Description | Default |
|---------|-------------|---------|
| `cli` | CLI via clap | ✅ |
| `tui` | Interactive terminal UI | ✅ |
| `serve` | HTTP server + browser UI | ❌ |
| `mcp` | MCP server for LLM integration (Claude Desktop, Cursor, etc.) | ❌ |
| `jsp` | JSP embedded SQL extraction (scriptlet JDBC, declarations) | ✅ |
| `full` | All features (cli + tui + serve + mcp + jsp + search-sql-v2) | ❌ |
| `search-sql-v2` | Enhanced SQL search with fingerprint-based indexing | ❌ |

## Quick Start

```bash
# Initialize a new project and analyze
codeweb init my-project -d ./src/main/java -d ./src/main/resources/mapper -d ./sql

# Or analyze an existing project
cd my-project
codeweb analyze

# View project statistics
codeweb stats

# List analyzed files
codeweb files

# Show changes since last analysis
codeweb diff

# Trace call chain from a node
codeweb trace "process_order"

# Show node details with callers/callees
codeweb detail "calculate_total"
codeweb detail "calculate_total" --files --related-ddl

# Search nodes by SQL fragment and trace to Java callers
codeweb trace-sql "SELECT * FROM orders WHERE"

# List nodes with filtering
codeweb nodes -s order -t proc
codeweb nodes --orphan
codeweb nodes --has-partition
codeweb nodes --sort-by total:desc
codeweb nodes --sort-by in:asc,out:desc

# Deduplicate graph nodes and edges
codeweb dedup --dry-run
codeweb dedup

# Show file-level impact analysis (JSON for integration)
codeweb impact --file src/main/java/com/example/Mapper.java --format json

# Show impact analysis for a single node (by symbol name)
codeweb impact --node "proc_create_order" --format json

# Execute declarative JSON QuerySpec
codeweb query --spec '{"start":{"type":"proc","name":"order"},"collect":"nodes"}'

# Export graph
codeweb export --format dot --output graph.dot
codeweb export --format mermaid --output graph.mmd
codeweb export --format json --output graph.json

# Interactive TUI
codeweb tui

# HTTP server with browser UI
codeweb serve --addr 127.0.0.1:3000 --open

# MCP server for LLM integration
codeweb mcp

# Import external CGEF graph and merge
codeweb import --file enterprise-graph.json --output erp-store.bincode
codeweb merge -o full-graph.bincode my-project.bincode erp-store.bincode
```

## CLI Reference

| Command | Description |
|---------|-------------|
| `codeweb init <name> [-d <dirs>] [--root <dir>]` | Initialize and analyze a new project. Without `--root` the project is created in the cwd and `-d` only registers analysis paths (a `-d` outside the cwd does not move the project there); `--root <dir>` creates it in `<dir>` instead (refused when that dir is non-empty without a codeweb.toml, unless `--force`) |
| `codeweb analyze` | Analyze project (full or incremental) |
| `codeweb diff` | Show changes since last analysis |
| `codeweb export` | Export graph to DOT/JSON/Mermaid |
| `codeweb trace <node>` | Trace complete call chain from a node |
| `codeweb detail <node>` | Show callers/callees detail for a node |
| `codeweb stats` | Show project statistics |
| `codeweb files` | List analyzed files with node counts |
| `codeweb nodes` | List graph nodes with filtering |
| `codeweb trace-sql <sql>` | Search by SQL fragment and trace to Java methods |
| `codeweb lineage <target>` | Table-level and column-level lineage analysis |
| `codeweb columns --procedure <name>` | Aggregate column-analysis for a procedure/package (`--format json`, or `seed-hints` for the predicate/table requirement inventory: signature, per-table ops, cross-table equalities, configurable discriminator values, each with provenance + confidence) |
| `codeweb predicates --procedure <name>` | PL IF/CASE predicates resolved to table columns (JSON) |
| `codeweb query` | Execute declarative JSON QuerySpec |
| `codeweb extract` | Export the dependency closure of nodes as trimmed SQL definition files (`--node`/`--nodes-file`, `--direction outgoing|incoming`, `--depth`, `--output`, `--overwrite`, `--report`) |
| `codeweb import` | Import CGEF JSON graph file |
| `codeweb merge` | Merge multiple graph stores |
| `codeweb dedup` | Deduplicate graph nodes and edges |
| `codeweb impact --file <path>` | Show upstream/downstream impact for all nodes in a file |
| `codeweb impact --node <name>` | Show upstream/downstream impact for a single node symbol |
| `codeweb tui` | Open interactive TUI |
| `codeweb serve` | Start HTTP server with browser UI |
| `codeweb mcp` | Start MCP server (stdio JSON-RPC for LLM clients) |

## Node Types

Tags with `*` suffix indicate inferred nodes (referenced in DML but without DDL definition).

| Type | Tag | Description |
|------|-----|-------------|
| Procedure | `proc` | Stored procedure |
| Procedure (partial) | `proc*` | Stored procedure with incomplete body parsing |
| Function | `func` | Function |
| Function (partial) | `func*` | Function with incomplete body parsing |
| Table | `table` | Database table (with DDL) |
| Table (inferred) | `table*` | Database table referenced in DML, no DDL found |
| View | `view` | View (with DDL) |
| View (inferred) | `view*` | View referenced in DML, no DDL found |
| MappedStatement | `mapper` | MyBatis/iBatis mapped statement |
| JavaMethod | `method` | Java method |
| JavaClass | `class` | Java class |
| JavaSql | `sql` | SQL embedded in Java (annotations, JDBC) |
| JspPage | `jsp` | JSP page (only with `jsp` feature) |
| JspSql | `jspsql` | SQL embedded in JSP (only with `jsp` feature) |
| Package | `pkg` | Database package |
| Trigger | `trigger` | Database trigger |
| Type | `type` | Custom type |
| Sequence | `seq` | Sequence |
| Index | `index` | Index |
| MaterializedView | `mview` | Materialized view |
| Synonym | `synonym` | Synonym |
| Event | `event` | Event |
| BuiltinFunction | `builtin` | Built-in SQL function (COUNT, SUBSTR, etc.) |
| Unresolved | `unres` | Unresolved reference |

System tables/views in known system schemas (`pg_catalog`, `sys`, `dbe_*`, etc.) and well-known system names (`dual`, `sys_dummy`) are marked with `system: true` in JSON output. Use `--system` flag to filter them.

## Extracting Dependency-Closure SQL (`extract`)

Given one or more graph nodes, `codeweb extract` computes the dependency
closure (outgoing = dependencies, by default; `--direction incoming` for
callers) and writes the **original SQL definition text** of every closure
member into an output directory, trimmed per file — same-file definitions the
closure doesn't need are left out.

```sh
codeweb extract -p <project> \
    --node proc:sales.pkg_a.a1 --node pkg_a.a4 \
    --output ./dependency_sources
# or read roots from a file (one NodeKey or object name per line,
# `#` comments / blank lines skipped):
codeweb extract -p <project> --nodes-file targets.txt --output ./dependency_sources
```

Behavior:

- Roots resolve like `trace`/`detail` (substring by default,
  `--exact`/`--regex`), but **strictly**: an ambiguous or unmatched root is
  recorded in the report's `errors` and the command exits non-zero — a fuzzy
  name never silently exports the wrong definition. `--all-matches` is the
  explicit opt-in that expands a name to every match.
- `--depth N` bounds recursion (default: unlimited); depth 0 = roots only.
- Statement boundaries come from a **fresh re-parse** of the involved files at
  extraction time (`StatementInfo` line/col spans — strings, comments,
  dollar-quoted bodies and nested BEGIN/END are handled by the parser), so
  existing stores keep working without re-analysis. A stored location whose
  line no longer matches a statement (file changed since `codeweb analyze`)
  is reported, never guessed.
- Output paths mirror the source layout relative to the project root
  (canonicalized, so `..` segments that re-enter the root still map
  correctly); a source path that cannot be mapped safely under the root —
  or two sources colliding on one output path — is a hard error, never a
  silent flatten. Output file order follows the source file order.
- The original SQL files are **never modified**; `--output`/`--report`
  targets equal to or containing the project root or any source file are
  refused before anything is written or deleted.
- An existing output directory is refused (non-zero exit) unless `--overwrite`
  is given (clears it first).
- Members without an extractable SQL definition — unresolved dynamic calls,
  inferred tables/views, built-in functions, XML/Java/JSP graph nodes, partial
  package-spec declarations — are listed in the `--report <path>` JSON (roots,
  closure nodes with status, per-file ranges, unresolved, warnings, errors).
  A stale store (source changed since `codeweb analyze`) is recorded in
  `errors` and exits non-zero — no boundary is ever invented; run
  `codeweb analyze` to refresh.
- Package members are trimmed **at member level**: when the closure hits
  members of package `P`, the output is a reassembled
  `CREATE [OR REPLACE] PACKAGE [BODY] P AS|IS … END P;` containing only the
  selected member bodies (or, for the spec, only their signatures — every
  overload) plus the
  package-level declarations they transitively reference — deployable, never
  the whole package verbatim. Selecting any member also pulls in the
  package's spec statement (from whichever file it lives in, trimmed to the
  selected signatures plus the declarations the member bodies reference);
  when no spec exists in the analyzed sources a minimal spec is synthesized
  from the member signatures and a warning is recorded. Reassembly is
  two-phase — all package statements are decomposed before any member is
  selected — so the result never depends on file order. A kept member that
  references a same-package
  sibling member by name pulls that sibling into the selection (iterated to
  a fixpoint), so the reassembled package stays self-contained even when the
  graph has no edge for the call (e.g. dynamic SQL). Declaration and sibling
  retention are lexical approximations (word-boundary, case-insensitive):
  references hidden inside string-built SQL that never names the sibling
  cannot be seen. When a needed package statement's member boundaries
  cannot be determined reliably, the file fails explicitly — an error is
  recorded, nothing is written for it, and the run exits non-zero — rather
  than silently emitting the whole package.

A minimal runnable example lives in
[`tests/fixtures/extract`](tests/fixtures/extract/README.md) (A1→B1→C1 chain
across three files) and is exercised by `tests/extract_test.rs`.

## HTTP API (serve mode)

When built with `--features serve`, codeweb provides a RESTful API:

| Method | Path | Description |
|--------|------|-------------|
| GET | `/api/v1/stats` | Project statistics |
| GET | `/api/v1/nodes` | Node list (search, filter, paginate) |
| GET | `/api/v1/nodes/:id` | Node detail (callers, callees, properties) |
| GET | `/api/v1/nodes/:id/callers` | Upstream callers |
| GET | `/api/v1/nodes/:id/callees` | Downstream callees |
| GET | `/api/v1/nodes/search-sql` | Search nodes by SQL fragment |
| GET | `/api/v1/trace` | Bidirectional call chain tracing |
| GET | `/api/v1/lineage` | Table-level and column-level lineage |
| GET | `/api/v1/columns` | Aggregate column-analysis for a procedure/package |
| POST | `/api/v1/query` | Execute declarative QuerySpec |
| GET | `/api/v1/export` | Export graph (DOT/JSON/Mermaid) |

See [docs/serve-api-guide.md](docs/serve-api-guide.md) for full API documentation.

## MCP Integration (mcp mode)

When built with `--features mcp`, codeweb can run as an MCP (Model Context Protocol) server, allowing LLM clients (Claude Desktop, Cursor, VS Code Copilot Chat, etc.) to query the code graph directly via stdio JSON-RPC.

### Quick Start

```bash
# Build with MCP support
cargo build --features mcp

# Run MCP server (stdio JSON-RPC)
codeweb mcp --project /path/to/your/project
```

### Claude Desktop Configuration

Add to `claude_desktop_config.json`:

```json
{
  "mcpServers": {
    "codeweb": {
      "command": "/path/to/codeweb",
      "args": ["mcp", "--project", "/path/to/your/project"]
    }
  }
}
```

### MCP Tools

| Tool | Description |
|------|-------------|
| `codeweb_init` | Create `codeweb.toml` + `.codeweb/` in the served directory (no analysis) |
| `codeweb_analyze` | Build/refresh the graph and hot-swap it in (no restart needed) |
| `codeweb_diff` | List files changed since the last analysis |
| `codeweb_stats` | Project statistics (node/edge/file counts by type) |
| `codeweb_nodes` | List nodes with search, type filter, pagination |
| `codeweb_node_detail` | Node properties, callers, and callees by ID. Bodies over 64 KiB are cut to 400 chars per fragment and flagged `body_sql_truncated` + `body_sql_total_bytes`; pass `body_sql_full: true` for the whole text |
| `codeweb_trace` | Bidirectional call chain tracing from a node name |
| `codeweb_search_sql` | Search nodes by SQL text content with scoring. Same body preview rule as `codeweb_node_detail`: over 64 KiB → 400 chars per fragment unless `body_sql_full: true` |
| `codeweb_query` | Execute declarative JSON QuerySpec for complex traversals |
| `codeweb_column_analysis` | Aggregate column-analysis for a procedure/package |
| `codeweb_lineage` | Table-level and column-level lineage analysis |

### Lifecycle (init / analyze / diff)

The server starts even when the directory has no `codeweb.toml` yet: queries then
return `status: "uninitialized"` instead of the process exiting.

1. `codeweb_init` — writes `codeweb.toml` + `.codeweb/` under the served directory.
   It never analyzes on its own.
2. `codeweb_analyze` — builds or incrementally refreshes the graph and hot-swaps it
   into the running server, so later queries see it without a restart.
3. `codeweb_diff` — lists files changed since the last analysis.

Reads may point at any directory (`analysis.paths`), but every write is confined to
the served directory: a tampered `store.path` that escapes it is rejected.

## Project Structure

```
src/
├── main.rs              # CLI entry point
├── error.rs             # Error types (thiserror)
├── parse_log.rs         # Parse warning/error logging
├── parser/              # SQL/Java/XML parsing layer
│   ├── extractor.rs     # Call relationship extractor
│   ├── loader.rs        # File loading
│   ├── scanner.rs       # Source file scanner
│   ├── ibatis_loader.rs # MyBatis XML mapper loading
│   ├── java_loader.rs   # Java source loading
│   ├── java_method.rs   # Java method extraction (tree-sitter)
│   └── fingerprint.rs   # File fingerprinting for incremental analysis
├── graph/               # Graph model layer
│   ├── store.rs         # GraphStore (serialization, merge, dedup, indexing)
│   ├── builder.rs       # Graph construction
│   ├── traverse.rs      # Traversal & chain formatting
│   ├── resolver.rs      # Node resolution
│   ├── key.rs           # Node key types
│   ├── search/          # Fuzzy search & SQL search
│   └── query/           # Declarative query engine (QuerySpec)
├── export/              # Export layer
│   ├── dot.rs           # Graphviz DOT format
│   ├── json.rs          # JSON serialization
│   └── mermaid.rs       # Mermaid flowchart
├── import/              # CGEF import layer
│   ├── format.rs        # CGEF document model
│   ├── parser.rs        # CGEF parser
│   ├── validator.rs     # Validation
│   ├── schema.rs        # Custom schema registry
│   └── path_mapper.rs   # Path prefix mapping
├── server/              # HTTP server (feature-gated)
│   ├── mod.rs           # Server entry & startup
│   ├── handlers.rs      # API route handlers
│   ├── state.rs         # Application state
│   ├── assets.rs        # Embedded browser UI
│   └── access_log.rs    # HTTP access logging
├── mcp/                 # MCP server for LLM integration (feature-gated)
│   ├── mod.rs           # Module declarations
│   ├── server.rs        # Server entry & startup
│   └── tools.rs         # MCP tool definitions & handlers
├── tui/                 # Terminal UI (feature-gated)
│   ├── mod.rs           # TUI entry
│   ├── app.rs           # Application logic
│   └── theme.rs         # Color theme
└── project/             # Project management
    ├── mod.rs           # Project lifecycle
    └── config.rs        # codeweb.toml parsing
```

## Development

```bash
cargo build                  # build
cargo build --features serve # build with HTTP server + browser UI
cargo build --features mcp   # build with MCP server
cargo test                   # run all tests
cargo test --features serve  # run all tests including serve integration tests
cargo test --features mcp    # run all tests including MCP integration tests
cargo clippy -- -D warnings  # lint (CI-gating level)
cargo clippy --features serve -- -D warnings
cargo fmt -- --check         # format check
```

## Documentation

- [Getting Started](docs/getting-started.md) — 30-minute tutorial with real examples
- [User Guide](docs/user-guide.md) — Complete user manual (Chinese)
- [Roadmap](docs/plans/roadmap.md) — Implementation roadmap (Chinese)
- [CGEF User Guide](docs/cgef-user-guide.md) — Graph import/merge format (Chinese)
- [OP to CGEF Guide](docs/op2cgef-guide.md) — Enterprise Excel lineage to CGEF (Chinese)
- [Serve API Guide](docs/serve-api-guide.md) — HTTP API reference (Chinese)
- [Developer Guide](docs/DeveloperGuide.md) — Architecture & extension guide for MCP/API developers (Chinese)
- [Contribution Guide](CONTRIBUTION.md) — Contribution guidelines for collaborators (Chinese)
- [CGEF JSON Schema](docs/cgef-schema.json) — JSON Schema for CGEF validation

## License

This project is licensed under the terms specified in the [LICENSE](LICENSE) file.

---

<a id="中文"></a>

## 概述

codeweb 分析源代码中的语义关系，构建可遍历的调用/引用有向图。从 SQL 存储过程调用关系起步（openGauss / GaussDB 方言），扩展到 MyBatis/iBatis XML Mapper，再桥接到 Java 方法调用 — 形成完整的 `Java 方法 → Mapper → SQL → 存储过程` 调用链。

```
Java方法 ──InvokesMapper──▶ MappedStatement ──CallsProcedure──▶ 存储过程 ──DirectCall──▶ 存储过程
                                                                   │
                                                                   └──TableAccess──▶ 表
```

## 功能特性

- **SQL 存储过程调用图** — 解析 SQL 文件，提取存储过程、函数、包之间的 `CALL` / `EXECUTE` 调用关系
- **MyBatis/iBatis XML Mapper 链路** — 关联 `MappedStatement → SQL → 存储过程`
- **Java 方法调用 + 桥接** — 解析 Java 源码，提取方法调用，桥接 `Java 方法 → Mapper → SQL → 存储过程`
- **双向查询引擎** — 支持 `callers()`、`callees()`、`trace()`（双向）、`impact()`（变更影响分析）
- **增量分析** — 仅重新解析变更的文件，快速迭代
- **多种导出格式** — DOT（Graphviz）、JSON、Mermaid
- **CGEF 导入/合并** — 通过 [CGEF](docs/cgef-user-guide.md) 格式导入外部图谱数据并与本地分析结果合并；支持自定义节点/边类型
- **交互式 TUI** — 终端图形浏览器，支持键盘导航、搜索和节点详情
- **HTTP 服务器 + 浏览器 UI** — 基于 Cytoscape.js 的交互式可视化，提供 RESTful API（`serve` feature gate）
- **声明式查询 API** — JSON QuerySpec，支持多步骤遍历、过滤、路径收集和子图提取
- **SQL 片段搜索** — 按 SQL 内容搜索 MappedStatement / JavaSql 节点，并追溯到 Java 调用方
- **国际化** — 中英文界面（通过 rust-i18n）

## 技术栈

| 组件 | 技术 |
|------|------|
| 语言 | Rust（最新稳定版） |
| SQL 解析 | [ogsql-parser](https://github.com/c2j/ogsql-parser)（手写递归下降解析器，支持 openGauss/GaussDB） |
| 图引擎 | [petgraph](https://crates.io/crates/petgraph)（内存有向图） |
| Java 解析 | [tree-sitter-java](https://crates.io/crates/tree-sitter-java) |
| XML 解析 | 通过 ogsql-parser `ibatis` feature |
| CLI | [clap](https://crates.io/crates/clap) |
| TUI | [ratatui](https://crates.io/crates/ratatui) + [crossterm](https://crates.io/crates/crossterm) |
| HTTP 服务器 | [axum](https://crates.io/crates/axum) + [tokio](https://crates.io/crates/tokio)（feature gate） |
| 浏览器 UI | Cytoscape.js + dagre 布局（通过 [rust-embed](https://crates.io/crates/rust-embed) 嵌入） |
| 国际化 | [rust-i18n](https://crates.io/crates/rust-i18n)（en, zh-CN） |
| 进度条 | [indicatif](https://crates.io/crates/indicatif) |
| 哈希 | [blake3](https://crates.io/crates/blake3)（文件指纹） |

## 安装

### 从源码构建

```bash
git clone https://github.com/c2j/cobweb.git
cd cobweb

# 构建 CLI + TUI（默认 features）
cargo build

# 构建 HTTP 服务器 + 浏览器 UI
cargo build --features serve

# 构建全部功能
cargo build --features full
```

### Feature Flags

| Feature | 说明 | 默认启用 |
|---------|------|---------|
| `cli` | 命令行界面（clap） | ✅ |
| `tui` | 交互式终端 UI | ✅ |
| `serve` | HTTP 服务器 + 浏览器 UI | ❌ |
| `mcp` | MCP 服务器，用于 LLM 集成（Claude Desktop、Cursor 等） | ❌ |
| `jsp` | JSP 内嵌 SQL 抽取（scriptlet JDBC、declaration） | ✅ |
| `full` | 全部功能（cli + tui + serve + mcp + jsp + search-sql-v2） | ❌ |
| `search-sql-v2` | 增强 SQL 搜索（基于指纹索引） | ❌ |

## 快速开始

```bash
# 初始化新项目并分析
codeweb init my-project -d ./src/main/java -d ./src/main/resources/mapper -d ./sql

# 或分析已有项目
cd my-project
codeweb analyze

# 查看项目统计
codeweb stats

# 列出已分析文件
codeweb files

# 显示自上次分析以来的变更
codeweb diff

# 从节点追踪调用链
codeweb trace "process_order"

# 查看节点详情（含上游/下游）
codeweb detail "calculate_total"
codeweb detail "calculate_total" --files --related-ddl

# 按 SQL 片段搜索并追踪到 Java 调用方
codeweb trace-sql "SELECT * FROM orders WHERE"

# 列出节点（支持过滤）
codeweb nodes -s order -t proc
codeweb nodes --orphan
codeweb nodes --has-partition
codeweb nodes --sort-by total:desc
codeweb nodes --sort-by in:asc,out:desc

# 去重图谱节点和边
codeweb dedup --dry-run
codeweb dedup

# 显示文件级影响分析（JSON 供集成）
codeweb impact --file src/main/java/com/example/Mapper.java --format json

# 按节点名查询影响分析
codeweb impact --node "proc_create_order" --format json

# 执行声明式 JSON QuerySpec
codeweb query --spec '{"start":{"type":"proc","name":"order"},"collect":"nodes"}'

# 导出图谱
codeweb export --format dot --output graph.dot
codeweb export --format mermaid --output graph.mmd
codeweb export --format json --output graph.json

# 交互式 TUI
codeweb tui

# HTTP 服务器 + 浏览器 UI
codeweb serve --addr 127.0.0.1:3000 --open

# 导入外部 CGEF 图谱并合并
codeweb import --file enterprise-graph.json --output erp-store.bincode
codeweb merge -o full-graph.bincode my-project.bincode erp-store.bincode
```

## CLI 命令参考

| 命令 | 说明 |
|------|------|
| `codeweb init <name> [-d <dirs>] [--root <dir>]` | 初始化并分析新项目。不给 `--root` 时项目建在当前目录，`-d` 只登记分析路径（`-d` 指向当前目录之外也不会把项目建到那边）；给 `--root <dir>` 时项目建在 `<dir>`（该目录非空且无 codeweb.toml 时需 `--force`） |
| `codeweb analyze` | 分析项目（全量或增量） |
| `codeweb diff` | 显示自上次分析以来的变更 |
| `codeweb export` | 导出图谱为 DOT/JSON/Mermaid |
| `codeweb trace <node>` | 从节点追踪完整调用链 |
| `codeweb detail <node>` | 查看节点的调用方/被调用方详情 |
| `codeweb stats` | 查看项目统计 |
| `codeweb files` | 列出已分析文件及节点数 |
| `codeweb nodes` | 列出图节点（支持过滤） |
| `codeweb trace-sql <sql>` | 按 SQL 片段搜索并追踪到 Java 方法 |
| `codeweb lineage <target>` | 表级与列级血缘分析 |
| `codeweb columns --procedure <name>` | 按过程/包聚合列级分析结果（`--format json`；`--format seed-hints` 为谓词/表需求清单：签名、每表操作、跨表等式、可配置判别列取值，每条带 provenance + confidence） |
| `codeweb predicates --procedure <name>` | 解析 PL IF/CASE 条件为表列谓词 (JSON) |
| `codeweb query` | 执行声明式 JSON QuerySpec |
| `codeweb extract` | 将节点的依赖闭包导出为按文件裁剪的 SQL 定义文件（`--node`/`--nodes-file`，`--direction outgoing|incoming`，`--depth`，`--output`，`--overwrite`，`--report`） |
| `codeweb import` | 导入 CGEF JSON 图谱文件 |
| `codeweb merge` | 合并多个图谱存储 |
| `codeweb dedup` | 去重图谱节点和边 |
| `codeweb impact --file <path>` | 显示文件内所有节点的上下游影响 |
| `codeweb impact --node <name>` | 显示单个节点符号的上下游影响 |
| `codeweb tui` | 打开交互式 TUI |
| `codeweb serve` | 启动 HTTP 服务器 + 浏览器 UI |
| `codeweb mcp` | 启动 MCP 服务器（stdio JSON-RPC，供 LLM 客户端调用） |

## 节点类型

带 `*` 后缀的标签表示推测型节点（在 DML 中引用但无对应 DDL 定义）。

| 类型 | 标签 | 说明 |
|------|------|------|
| 存储过程 | `proc` | Stored Procedure |
| 存储过程（部分解析） | `proc*` | 存储过程 body 未完整解析 |
| 函数 | `func` | Function |
| 函数（部分解析） | `func*` | 函数 body 未完整解析 |
| 表 | `table` | Database Table（有 DDL） |
| 表（推测型） | `table*` | 在 DML 中引用，无对应 DDL |
| 视图 | `view` | View（有 DDL） |
| 视图（推测型） | `view*` | 在 DML 中引用，无对应 DDL |
| 映射语句 | `mapper` | MyBatis/iBatis MappedStatement |
| Java 方法 | `method` | Java Method |
| Java 类 | `class` | Java Class |
| Java 内嵌 SQL | `sql` | Java 中的 SQL（注解、JDBC） |
| JSP 页面 | `jsp` | JSP 页面（需启用 `jsp` feature） |
| JSP 内嵌 SQL | `jspsql` | JSP 中的 SQL（需启用 `jsp` feature） |
| 包 | `pkg` | Database Package |
| 触发器 | `trigger` | Database Trigger |
| 自定义类型 | `type` | Custom Type |
| 序列 | `seq` | Sequence |
| 索引 | `index` | Index |
| 物化视图 | `mview` | Materialized View |
| 同义词 | `synonym` | Synonym |
| 事件 | `event` | Event |
| 内建函数 | `builtin` | 内置 SQL 函数（COUNT、SUBSTR 等） |
| 未解析引用 | `unres` | Unresolved Reference |

已知系统 schema（`pg_catalog`、`sys`、`dbe_*` 等）和系统表名（`dual`、`sys_dummy`）中的表/视图会标记 `system: true`。可使用 `--system` 过滤。

## 提取依赖闭包 SQL（extract）

以一个或多个图节点为起点，`codeweb extract` 沿依赖方向递归计算闭包（默认
`outgoing` = 依赖方；`--direction incoming` = 调用方），把闭包内每个对象的
**原始 SQL 定义**按文件裁剪后写入输出目录——同文件内闭包不需要的定义不会
被携带。

```sh
codeweb extract -p <project> \
    --node proc:sales.pkg_a.a1 --node pkg_a.a4 \
    --output ./dependency_sources
# 也可从文件读取起点（每行一个 NodeKey 或对象名，`#` 注释行与空行跳过）：
codeweb extract -p <project> --nodes-file targets.txt --output ./dependency_sources
```

行为约定：

- 起点解析与 `trace`/`detail` 一致（默认子串匹配，`--exact`/`--regex`），但
  **严格**：歧义或无匹配的起点会记入报告 `errors` 并以非 0 退出——模糊
  名称绝不会静默导出错误的定义。`--all-matches` 是显式放行选项，把一个
  名称展开为全部命中。
- `--depth N` 限制递归深度（默认不限；0 = 仅起点自身）。
- 定义边界来自提取时对相关文件的**现场重新解析**（`StatementInfo`
  行/列 span——字符串、注释、dollar-quoted、嵌套 BEGIN/END 由 parser 处理），
  既有图谱无需重新分析即可复用。存储位置在重新解析后对不上任何语句
  （`codeweb analyze` 之后文件已变化）会记入 `errors` 并以非 0 退出，
  绝不猜测边界。
- 输出路径按相对项目根的目录结构镜像源码布局（经 canonicalize，回绕到
  根内的 `..` 段也能正确映射）；无法安全映射到根内的源路径、或多个源文件
  映射到同一输出路径，均为硬错误，绝不静默平铺。输出文件内的定义按原文件
  顺序排列。
- **绝不修改**原始 SQL 文件；`--output`/`--report` 目标等于或包含项目根
  或任一源文件时，在任何写入/删除之前即被拒绝。
- 输出目录已存在时默认拒绝（退出非 0）；`--overwrite` 才会清空重建。
- 没有可提取 SQL 定义的闭包成员——未解析动态调用、推断型表/视图、内建函数、
  XML/Java/JSP 图节点、包规范 partial 声明——全部列入 `--report <path>` JSON
  （roots、closure_nodes 状态、逐文件 range、unresolved、warnings、errors）。
  源文件在 `codeweb analyze` 之后发生过变化时记入 `errors` 并以非 0 退出、
  不编造边界，请重新 `codeweb analyze` 后再提取。
- 包成员按**成员级**裁剪：闭包命中包 `P` 的成员时，输出为重组的
  `CREATE [OR REPLACE] PACKAGE [BODY] P AS|IS … END P;`——只含选中成员
  的函数体（规范侧则只含其签名，同名重载全部保留），以及这些成员传递
  引用到的包级声明，可部署但绝不再是整包原文。任选一个成员即自动拉取
  该包的规范语句（Trimmed 到选中签名 + 成员体引用到的声明）；分析源中
  不存在规范时按成员签名合成最小规范并记 warning。重组为两阶段——先分解
  全部包语句再选成员——结果与文件顺序无关。被保留成员按名字引用同包兄弟
  成员时会把兄弟拉进选择集并迭代到不动点，图谱缺边（如动态 SQL）也能保持
  包自洽。声明与兄弟保留都是词法近似（词边界 + 大小写不敏感）：藏在
  字符串拼接 SQL 里、从不点名的引用无法识别。需要同步输出的包语句若成员
  边界无法可靠判定，整个文件显式失败——记入 errors、不产出该文件、退出
  非 0——绝不静默回退为整包原文。

最小可运行示例见
[`tests/fixtures/extract`](tests/fixtures/extract/README.md)（跨三个文件的
A1→B1→C1 链），由 `tests/extract_test.rs` 覆盖。

## HTTP API（serve 模式）

使用 `--features serve` 构建时，codeweb 提供 RESTful API：

| 方法 | 路径 | 说明 |
|------|------|------|
| GET | `/api/v1/stats` | 项目统计信息 |
| GET | `/api/v1/nodes` | 节点列表（搜索、过滤、分页） |
| GET | `/api/v1/nodes/:id` | 节点详情（属性、上游、下游） |
| GET | `/api/v1/nodes/:id/callers` | 上游调用方 |
| GET | `/api/v1/nodes/:id/callees` | 下游被调用方 |
| GET | `/api/v1/nodes/search-sql` | 按 SQL 文本搜索节点 |
| GET | `/api/v1/trace` | 双向调用链追踪 |
| GET | `/api/v1/lineage` | 表级与列级血缘分析 |
| GET | `/api/v1/columns` | 按过程/包聚合列级分析结果 |
| POST | `/api/v1/query` | 执行声明式 QuerySpec |
| GET | `/api/v1/export` | 导出图谱（DOT/JSON/Mermaid） |

完整 API 文档见 [docs/serve-api-guide.md](docs/serve-api-guide.md)。

## MCP 集成（mcp 模式）

使用 `--features mcp` 构建时，codeweb 可作为 MCP（Model Context Protocol）服务器运行，允许 LLM 客户端（Claude Desktop、Cursor、VS Code Copilot Chat 等）通过 stdio JSON-RPC 直接查询代码图谱。

### 快速开始

```bash
# 构建 MCP 支持
cargo build --features mcp

# 运行 MCP 服务器（stdio JSON-RPC）
codeweb mcp --project /path/to/your/project
```

### Claude Desktop 配置

在 `claude_desktop_config.json` 中添加：

```json
{
  "mcpServers": {
    "codeweb": {
      "command": "/path/to/codeweb",
      "args": ["mcp", "--project", "/path/to/your/project"]
    }
  }
}
```

### MCP 工具

| 工具 | 说明 |
|------|------|
| `codeweb_init` | 在服务目录创建 `codeweb.toml` + `.codeweb/`（不触发分析） |
| `codeweb_analyze` | 构建/刷新图谱并热替换到内存（无需重启） |
| `codeweb_diff` | 列出相对上次分析变更的文件 |
| `codeweb_stats` | 项目统计（各类型节点/边/文件数量） |
| `codeweb_nodes` | 节点列表（搜索、类型过滤、分页） |
| `codeweb_node_detail` | 节点详情：属性 + 上游调用方 + 下游被调用方。过程体超过 64 KiB 时按每片段 400 字符截断，并给出 `body_sql_truncated` / `body_sql_total_bytes`；传 `body_sql_full: true` 取全文 |
| `codeweb_trace` | 从节点名双向追踪调用链 |
| `codeweb_search_sql` | 按 SQL 文本搜索节点（含相关性评分）。body 预览口径同 `codeweb_node_detail`：超过 64 KiB 截到每片段 400 字符，`body_sql_full: true` 取全文 |
| `codeweb_query` | 执行声明式 JSON QuerySpec，支持复杂多步遍历 |
| `codeweb_column_analysis` | 按过程/包聚合列级分析结果 |
| `codeweb_lineage` | 表级与列级血缘分析 |

### 生命周期工具（init / analyze / diff）

即使目录里还没有 `codeweb.toml`，服务也会正常启动：查询返回
`status: "uninitialized"`，而不是进程直接退出。

1. `codeweb_init` —— 在服务目录写入 `codeweb.toml` + `.codeweb/`，**不会**自动分析。
2. `codeweb_analyze` —— 构建或增量刷新图谱，并热替换到运行中的服务，后续查询无需重启即可看到。
3. `codeweb_diff` —— 列出相对上次分析变更的文件。

读取可以指向任意目录（`analysis.paths`），但所有写入都被限制在服务目录内：
`store.path` 若被改成逃逸出该目录会被拒绝。

## 项目结构

```
src/
├── main.rs              # CLI 入口
├── error.rs             # 错误类型（thiserror）
├── parse_log.rs         # 解析警告/错误日志
├── parser/              # SQL/Java/XML 解析层
│   ├── extractor.rs     # 调用关系提取器
│   ├── loader.rs        # 文件加载
│   ├── scanner.rs       # 源文件扫描器
│   ├── ibatis_loader.rs # MyBatis XML Mapper 加载
│   ├── java_loader.rs   # Java 源码加载
│   ├── java_method.rs   # Java 方法提取（tree-sitter）
│   └── fingerprint.rs   # 文件指纹（增量分析）
├── graph/               # 图模型层
│   ├── store.rs         # GraphStore（序列化、合并、去重、索引）
│   ├── builder.rs       # 图构建
│   ├── traverse.rs      # 遍历 & 链路格式化
│   ├── resolver.rs      # 节点解析
│   ├── key.rs           # 节点标识类型
│   ├── search/          # 模糊搜索 & SQL 搜索
│   └── query/           # 声明式查询引擎（QuerySpec）
├── export/              # 导出层
│   ├── dot.rs           # Graphviz DOT 格式
│   ├── json.rs          # JSON 序列化
│   └── mermaid.rs       # Mermaid 流程图
├── import/              # CGEF 导入层
│   ├── format.rs        # CGEF 文档模型
│   ├── parser.rs        # CGEF 解析器
│   ├── validator.rs     # 校验
│   ├── schema.rs        # 自定义类型注册表
│   └── path_mapper.rs   # 路径前缀映射
├── server/              # HTTP 服务器（feature gate）
│   ├── mod.rs           # 服务入口和启动
│   ├── handlers.rs      # API 路由处理
│   ├── state.rs         # 应用状态
│   ├── assets.rs        # 嵌入式浏览器 UI
│   └── access_log.rs    # HTTP 访问日志
├── mcp/                 # MCP 服务器，LLM 集成（feature gate）
│   ├── mod.rs           # 模块声明
│   ├── server.rs        # 服务入口和启动
│   └── tools.rs         # MCP 工具定义和处理
├── tui/                 # 终端 UI（feature gate）
│   ├── mod.rs           # TUI 入口
│   ├── app.rs           # 应用逻辑
│   └── theme.rs         # 颜色主题
└── project/             # 项目管理
    ├── mod.rs           # 项目生命周期
    └── config.rs        # codeweb.toml 解析
```

## 开发

```bash
cargo build                  # 构建
cargo build --features serve # 构建 HTTP 服务器 + 浏览器 UI
cargo build --features mcp   # 构建 MCP 服务器
cargo test                   # 运行全部测试
cargo test --features serve  # 运行包含 serve 的全部测试
cargo test --features mcp    # 运行包含 MCP 的全部测试
cargo clippy -- -D warnings  # 代码检查（CI 级别）
cargo clippy --features serve -- -D warnings
cargo fmt -- --check         # 格式检查
```

## 文档

- [入门指南](docs/getting-started_zh.md) — 30 分钟上手教程（含可运行示例）
- [用户指南](docs/user-guide.md) — 完整的用户使用手册
- [实施路线图](docs/plans/roadmap.md) — 完整的实施计划
- [CGEF 用户指南](docs/cgef-user-guide.md) — 图谱导入/合并格式说明
- [OP 血缘转 CGEF 指南](docs/op2cgef-guide.md) — 企业 Excel 血缘数据转 CGEF 格式
- [Serve API 指南](docs/serve-api-guide.md) — HTTP API 参考
- [开发指南](docs/DeveloperGuide.md) — 面向 MCP/API 等开发者的架构与扩展指南
- [贡献指南](CONTRIBUTION.md) — 面向合作开发者的贡献规范
- [CGEF JSON Schema](docs/cgef-schema.json) — CGEF 格式校验 Schema

## 许可证

本项目采用 [LICENSE](LICENSE) 文件中指定的许可条款。
