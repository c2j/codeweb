---
title: MCP 工具
linkTitle: MCP 工具
description: 将 codeweb 作为 Model Context Protocol 服务器运行，在 Claude Desktop、Cursor 或任意 MCP 客户端中查询图谱。
weight: 80
---

## 启动 MCP 服务 {#start-the-mcp-server}

以 `mcp` feature 构建后，`codeweb mcp` 通过 stdio 提供 JSON-RPC:

```bash
cargo build --release --features mcp
codeweb mcp --project /path/to/your/project
```

在 MCP 客户端中注册，例如 Claude Desktop 的 `claude_desktop_config.json`:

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

## 生命周期 {#lifecycle}

即使目录里还没有 `codeweb.toml`，服务也会正常启动:查询返回 `status: "uninitialized"`，进程不会退出。

1. `codeweb_init` 在服务目录写入 `codeweb.toml` 与 `.codeweb/`，自身不做分析。
2. `codeweb_analyze` 构建或增量刷新图谱，并热替换进运行中的服务，后续查询无需重启即可看到新图。
3. `codeweb_diff` 列出距上次分析新增、修改、删除的文件。

## 工具 {#tools}

| 工具 | 参数 | 说明 |
| --- | --- | --- |
| `codeweb_init` | `name`(可选，默认取目录名)、`paths`(可选，默认 `["."]`) | 初始化项目;不做分析 |
| `codeweb_analyze` | — | 构建/刷新图谱并热替换 |
| `codeweb_diff` | — | 距上次分析的变更 |
| `codeweb_stats` | — | 按类型统计节点数、边数、状态;建议最先调用 |
| `codeweb_nodes` | `search`、`node_type`、`limit`、`offset` | 节点列表，支持过滤与分页 |
| `codeweb_node_detail` | `ids`(列表)、`depth`(`1` 直接，`0` 不限，`N` 跳) | 属性、上游、下游 |
| `codeweb_trace` | `from`、`depth`、`max_nodes` | 双向调用链，嵌套树形式 |
| `codeweb_search_sql` | `sql` | 按 SQL 文本搜索 `mapper`/`sql` 节点，带相关性评分 |
| `codeweb_query` | `spec` | 执行[QuerySpec]({{< relref "trace-and-query" >}}#declarative-queries) |
| `codeweb_column_analysis` | `procedure` 或 `package` 二选一、`table`(可选) | 与 `codeweb columns --format json` 相同的 JSON schema |
| `codeweb_lineage` | `target`、`direction`、`depth` | 与 `codeweb lineage --format json` 相同的函数与 JSON 形状 |

## 安全边界 {#security-boundaries}

读取可指向 `analysis.paths` 列出的任意目录，但所有写入都被限制在服务目录内:被篡改后逃逸出该目录的 `store.path` 会被拒绝。除上述生命周期工具外，服务不暴露 shell 执行与文件写入能力。
