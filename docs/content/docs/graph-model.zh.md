---
title: 图模型
linkTitle: 图模型
description: 节点类型、边类型、节点键，以及 CLI 输出与导出中的推测型/系统标记。
weight: 20
---

## 节点类型 {#node-types}

每个节点在 CLI 输出和所有导出格式中都带类型标签。`*` 后缀是限定标记，含义因类型而异:`table*` / `view*` / `seq*` 表示**推测型**(对象在 DML 中被引用，但没有找到对应的 DDL 定义);`proc*` / `func*` 表示过程/函数体未能完整解析。

| 标签 | 含义 | 说明 |
| --- | --- | --- |
| `proc` / `proc*` | 存储过程 | `*` = body 未完整解析 |
| `func` / `func*` | 函数 | `*` = body 未完整解析 |
| `table` / `table*` | 表 | `*` = DML 中被引用，无 DDL |
| `view` / `view*` | 视图 | `*` = DML 中被引用，无 DDL |
| `seq` / `seq*` | 序列 | `*` = 被引用，无 DDL |
| `pkg` | 包 | |
| `trigger` | 触发器 | |
| `type` | 自定义类型 | |
| `index` | 索引 | |
| `mview` | 物化视图 | |
| `synonym` | 同义词 | |
| `event` | 事件 | |
| `builtin` | 内置 SQL 函数 | JSON 子类型:`builtin:func`、`builtin:op`、`builtin:hint`、`builtin:special` |
| `unres` | 未解析引用 | 动态或未匹配的调用目标 |
| `mapper` | MyBatis/iBatis 映射语句 | |
| `method` | Java 方法 | |
| `class` | Java 类 | |
| `sql` | Java 内嵌 SQL | 来自注解或 JDBC 调用 |
| `jsp` | JSP 页面 | 需要 `jsp` feature |
| `jspsql` | JSP 内嵌 SQL | 需要 `jsp` feature |
| `custom` | 导入的自定义节点 | 通过 CGEF 导入创建 |

位于已知系统 schema(`pg_catalog`、`sys`、`dbe_*` 等)或知名系统表名(`dual`、`sys_dummy`)中的表/视图，在 JSON 输出中标记 `system: true`;`codeweb nodes --system` 可筛出它们。

## 节点键 {#node-keys}

节点由 `NodeKey` 字符串标识，由名称、类型与来源位置组合而成:

- SQL 对象:`type:schema.name`(如 `table:public.orders`);包内定义的例程会带上包名。
- Java 方法:含类名的全限定名(`com.example.OrderService.createOrder`)。
- Mapper:`namespace.id`(`com.example.OrderMapper.insertOrder`)。

`trace`、`detail`、`inspect`、`impact` 的子串搜索都基于这些键匹配。`--exact` 为大小写不敏感的精确匹配，`--regex` 为正则匹配，`--fail-on-multiple` 在歧义时报错。

## 边类型 {#edge-kinds}

| 边 | 连接 | 含义 |
| --- | --- | --- |
| `DirectCall` | 过程 → 过程 | 静态 `CALL` / `PERFORM` |
| `DynamicCall` | 过程 → 未解析 | `EXECUTE IMMEDIATE` 目标非常量 |
| `CallsProcedure` | mapper / Java / JSP SQL → 存储过程 | SQL 体调用存储过程 |
| `InvokesMapper` | Java 方法 → 映射语句 | Mapper id 调用或接口绑定 |
| `CallsJava` | SQL / 过程 → Java 方法 | 出向调用 Java |
| `UsesBuiltinFunction` | 例程 → 内置函数 | `COUNT`、`SUBSTR`、运算符、hint |
| `ContainsMethod` | 类 → 方法 | Java 类结构 |
| `ContainsSql` | Java 方法 → JavaSql | 方法拥有内嵌 SQL |
| `Extends` / `Implements` | 类 → 类 | Java 继承 |
| `TableAccess` | 例程 / 语句 → 表 | 读写，带访问模式与写类型 |
| `DependsOn` | 节点 → 节点 | 结构依赖(视图、同义词) |
| `ContainsRoutine` | 包 → 例程 | 包体成员关系 |
| `TriggersRoutine` | 触发器 → 例程 | 触发器触发例程 |
| `ReferencesType` / `UsesSequence` / `IndexesTable` / `AliasesObject` | 例程 → 对象 | DDL 引用 |
| `AnchorsOn` | 例程 → 表/列 | `%TYPE` / `%ROWTYPE` 模式锚点;lineage、conflicts、`--summarize-tables` 均排除该边 |
| `CustomEdge` | 任意 → 任意 | 经 CGEF 导入，带自定义类型名 |

遍历时边归入五个类别:`call`、`composition`、`dataflow`、`reference`、`inheritance`。它们是 `codeweb impact --edge-types` 与[查询引擎]({{< relref "trace-and-query" >}}) `edge_categories` 字段接受的取值。
