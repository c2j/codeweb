#[allow(unused_imports)]
use crate::graph::key::NodeKey;
use crate::graph::runmerge::{DiskRunBuilder, DiskRunIndex, RunMode};
use crate::graph::store::GraphStore;
use crate::graph::{
    determine_call_scope, extract_routine_id, AccessMode, BodySqlSlot, CallScope, CodeGraph,
    ColumnDataSlot, DataFlowKind, Edge, Node, RoutineId, RoutineKind, SourceLocation,
};
use crate::graph::{ColumnSummary, DistributeInfo, IndexConstraint, PartitionInfo};
use crate::parser::{
    AllParsedFiles, AnchorExtractor, CallEdge, CallExtractor, ParsedFile, TypeSequenceRefExtractor,
};
use ogsql_parser::ast::{
    AlterTableAction, ColumnConstraint, PackageItem, Statement, TableConstraint,
};
use ogsql_parser::{walk_pl_block, walk_statement, Tokenizer};

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

/// Known GaussDB/openGauss system schemas.
/// Tables/views in these schemas are marked `system: true`.
const SYSTEM_SCHEMAS: &[&str] = &[
    "pg_catalog",
    "information_schema",
    "sys",
    "dbe_perf",
    "dbe_pldebugger",
    "dbe_scheduler",
    "dbe_session",
    "db4ai",
    "snapshot",
    "wdr_snapshot",
    "cstore",
];

/// Known system table/view names that lack a schema qualifier (e.g. `dual`).
const KNOWN_SYSTEM_NAMES: &[&str] = &["dual", "sys_dummy"];

/// Extract column summaries from a CREATE VIEW / CREATE MATERIALIZED VIEW
/// statement. Uses explicit column list if present, otherwise derives
/// column names from the SELECT targets.
fn extract_view_columns(
    explicit_columns: &[String],
    targets: &[ogsql_parser::ast::SelectTarget],
) -> Vec<ColumnSummary> {
    // Prefer explicit column list (CREATE VIEW v(col1, col2) AS ...)
    if !explicit_columns.is_empty() {
        return explicit_columns
            .iter()
            .map(|name| ColumnSummary {
                name: name.clone(),
                data_type: String::new(),
                nullable: true,
                is_primary_key: false,
                default_value: None,
                comment: None,
            })
            .collect();
    }

    // Derive column names from SELECT targets
    let mut columns = Vec::new();
    for target in targets {
        match target {
            ogsql_parser::ast::SelectTarget::Expr(expr, alias) => {
                let name = match alias {
                    Some(a) => a.to_string(),
                    None => extract_column_name_from_expr(expr),
                };
                if !name.is_empty() {
                    columns.push(ColumnSummary {
                        name,
                        data_type: String::new(),
                        nullable: true,
                        is_primary_key: false,
                        default_value: None,
                        comment: None,
                    });
                }
            }
            ogsql_parser::ast::SelectTarget::Star(_alias) => {
                // Cannot determine individual column names from SELECT *
                // without source table info; skip.
            }
        }
    }
    columns
}

/// Extract a column name from a SELECT expression.
/// For simple ColumnRef expressions, returns the column name.
/// For all other expressions, returns a "?" placeholder.
fn extract_column_name_from_expr(expr: &ogsql_parser::ast::Expr) -> String {
    use ogsql_parser::ast::Expr;
    match expr {
        Expr::ColumnRef(name) | Expr::ColumnRefOuterJoin(name) => {
            name.last().map(|i| i.to_string()).unwrap_or_default()
        }
        _ => String::new(),
    }
}

fn is_system(schema: Option<&str>, name: &str) -> bool {
    if KNOWN_SYSTEM_NAMES.contains(&name.to_lowercase().as_str()) {
        return true;
    }
    schema
        .map(|s| SYSTEM_SCHEMAS.contains(&s.to_lowercase().as_str()))
        .unwrap_or(false)
}

/// Dedup key for `AnchorsOn` edges within a single routine/package-variable
/// scope: (lowercased object, column, kind, site). See
/// [`GraphBuilder::anchor_dedup_key`] for why signature anchors and
/// variable/nested-type anchors can collide on this key.
type AnchorDedupKey = (
    String,
    Option<String>,
    crate::parser::AnchorKind,
    crate::parser::AnchorSite,
);

pub struct GraphBuilder;

/// A column comment from a standalone `COMMENT ON COLUMN` statement,
/// deferred until all table columns are populated in `finalize_graph`.
pub struct DeferredColumnComment {
    pub table_key: String,
    pub col_name: String,
    pub comment: String,
}

/// Accumulated indexing state for incremental graph building across chunks.
pub struct GraphBuildContext {
    pub graph: CodeGraph,
    pub proc_index: HashMap<RoutineId, petgraph::graph::NodeIndex>,
    pub package_index: HashMap<String, petgraph::graph::NodeIndex>,
    pub mapper_index: HashMap<String, petgraph::graph::NodeIndex>,
    pub table_index: HashMap<String, petgraph::graph::NodeIndex>,
    pub type_index: HashMap<String, petgraph::graph::NodeIndex>,
    pub sequence_index: HashMap<String, petgraph::graph::NodeIndex>,
    pub inferred_sequence_index: HashMap<String, petgraph::graph::NodeIndex>,
    /// Shared dedup index for BuiltinFunction nodes (keyed by lowercased name).
    /// Threaded through SQL-proc / XML-mapper / Java / JSP paths so the same
    /// builtin called from multiple paths is a single graph node.
    pub builtin_index: HashMap<String, petgraph::graph::NodeIndex>,
    /// Branch predicates keyed by the routine's serialized [`NodeKey`]. Kept outside
    /// the graph because predicates are an analysis side-table, not traversable edges.
    pub procedure_predicates: HashMap<String, Vec<crate::parser::PlPredicate>>,
    /// Declared parameters keyed by the routine's serialized [`NodeKey`], the same
    /// side-table shape as `procedure_predicates` (#181).
    pub routine_parameters: HashMap<String, Vec<crate::parser::RoutineParameter>>,
    /// Deferred column comments from `COMMENT ON COLUMN` statements.
    /// Collected during `create_sql_nodes` and applied in `finalize_graph`
    /// after all table columns are populated.
    pub deferred_column_comments: Vec<DeferredColumnComment>,
    /// Transient build-time column-analysis container (issue #202 Tier 4 §5.4, 4c-2).
    /// `Project::analyze` enables it so each chunk's `Inline` analyses spill to disk before
    /// the next AST batch lands; one-shot `build()` callers leave it `None`.
    pub build_spill: Option<std::sync::Arc<crate::graph::sidecar::BuildColumnSpill>>,
    /// Reader over the previous (base) records container on an incremental build: surviving
    /// `Stored` slots reference it with canonical (untagged) offsets, and `finalize_graph`
    /// must be able to hydrate them (PR #210 review note #4).
    pub carried_records: Option<std::sync::Arc<crate::graph::sidecar::SidecarReader>>,
    /// Next edge index to examine for spilling. The chunk loop is append-only — edges are
    /// removed only inside `finalize_graph`, after the last spill pass — so every edge below
    /// the cursor has already been visited.
    pub spill_cursor: usize,
    /// Next node index to examine for body spilling (4c-3b). Same append-only window as
    /// [`Self::spill_cursor`]: routine nodes are removed only inside `finalize_graph`,
    /// after the last spill pass.
    pub body_spill_cursor: usize,
    /// 5a-3 (issue #202 Tier 4): when set (`shard_build` is default-on since
    /// 5a-3), the resolve post-pass answers routine lookups from disk-resident
    /// sorted runs built on this temp-file base path instead of the four RAM
    /// indexes. `Project::analyze` wires it; one-shot `build()` callers leave
    /// it `None`.
    pub resolve_runs_base: Option<PathBuf>,
}

impl Default for GraphBuildContext {
    fn default() -> Self {
        Self::new()
    }
}
impl GraphBuildContext {
    pub fn new() -> Self {
        Self {
            graph: CodeGraph::new(),
            proc_index: HashMap::new(),
            package_index: HashMap::new(),
            mapper_index: HashMap::new(),
            table_index: HashMap::new(),
            type_index: HashMap::new(),
            sequence_index: HashMap::new(),
            inferred_sequence_index: HashMap::new(),
            builtin_index: HashMap::new(),
            procedure_predicates: HashMap::new(),
            routine_parameters: HashMap::new(),
            deferred_column_comments: Vec::new(),
            build_spill: None,
            carried_records: None,
            spill_cursor: 0,
            body_spill_cursor: 0,
            resolve_runs_base: None,
        }
    }

    /// Seed a `GraphBuildContext` from a surviving `CodeGraph` and routine
    /// side-tables so dirty files can be parsed and merged incrementally.
    pub fn from_existing(
        graph: CodeGraph,
        procedure_predicates: HashMap<String, Vec<crate::parser::PlPredicate>>,
        routine_parameters: HashMap<String, Vec<crate::parser::RoutineParameter>>,
    ) -> Self {
        let mut ctx = Self {
            graph,
            proc_index: HashMap::new(),
            package_index: HashMap::new(),
            mapper_index: HashMap::new(),
            table_index: HashMap::new(),
            type_index: HashMap::new(),
            sequence_index: HashMap::new(),
            inferred_sequence_index: HashMap::new(),
            builtin_index: HashMap::new(),
            procedure_predicates,
            routine_parameters,
            deferred_column_comments: Vec::new(),
            build_spill: None,
            carried_records: None,
            spill_cursor: 0,
            body_spill_cursor: 0,
            resolve_runs_base: None,
        };

        for idx in ctx.graph.node_indices() {
            match &ctx.graph[idx] {
                Node::Procedure { id, .. } | Node::Function { id, .. } => {
                    ctx.proc_index.insert(id.normalized(), idx);
                }
                Node::Package { schema, name, .. } => {
                    let key = normalize_object_key(schema.as_deref(), name);
                    ctx.package_index.insert(key, idx);
                }
                Node::MappedStatement {
                    namespace,
                    statement_id,
                    ..
                } => {
                    ctx.mapper_index
                        .insert(format!("{}.{}", namespace, statement_id), idx);
                }
                Node::Table {
                    schema,
                    name,
                    explicit,
                    ..
                } => {
                    let full_key = normalize_table_key(schema.as_deref(), name);
                    if *explicit {
                        ctx.table_index.insert(full_key, idx);
                    } else {
                        ctx.table_index.entry(full_key).or_insert(idx);
                    }
                    if schema.is_some() {
                        ctx.table_index.entry(name.to_lowercase()).or_insert(idx);
                    }
                }
                Node::View {
                    schema,
                    name,
                    explicit,
                    ..
                } => {
                    let full_key = normalize_table_key(schema.as_deref(), name);
                    if *explicit {
                        ctx.table_index.insert(full_key, idx);
                    } else {
                        ctx.table_index.entry(full_key).or_insert(idx);
                    }
                    if schema.is_some() {
                        ctx.table_index.entry(name.to_lowercase()).or_insert(idx);
                    }
                }
                Node::MaterializedView { schema, name, .. } => {
                    let full_key = normalize_table_key(schema.as_deref(), name);
                    ctx.table_index.insert(full_key, idx);
                    if schema.is_some() {
                        ctx.table_index.entry(name.to_lowercase()).or_insert(idx);
                    }
                }
                Node::Type { schema, name, .. } => {
                    let short_key = normalize_object_key(None, name);
                    let full_key = normalize_object_key(schema.as_deref(), name);
                    ctx.type_index.entry(short_key).or_insert(idx);
                    ctx.type_index.insert(full_key, idx);
                }
                Node::Sequence {
                    schema,
                    name,
                    explicit,
                    ..
                } => {
                    let short_key = normalize_object_key(None, name);
                    let full_key = normalize_object_key(schema.as_deref(), name);
                    if *explicit {
                        ctx.sequence_index.entry(short_key).or_insert(idx);
                        ctx.sequence_index.insert(full_key, idx);
                    } else {
                        ctx.inferred_sequence_index.insert(full_key, idx);
                    }
                }
                Node::BuiltinFunction { name, .. } => {
                    ctx.builtin_index.insert(name.to_lowercase(), idx);
                }
                // Seed `proc_index` with surviving Unresolved nodes so a reparse
                // round that hits the same missing callee reuses the node instead
                // of stacking a fresh Unresolved (issue #202 Tier 3 review P2).
                // Key matches the `create_edges` lookup: Procedure-kind first,
                // Function-kind fallback also registered.
                Node::Unresolved { raw_expr, .. } => {
                    let proc_id = RoutineId::from_qualified_name(raw_expr, RoutineKind::Procedure);
                    ctx.proc_index.entry(proc_id.normalized()).or_insert(idx);
                    let func_id = RoutineId::from_qualified_name(raw_expr, RoutineKind::Function);
                    ctx.proc_index.entry(func_id.normalized()).or_insert(idx);
                }
                _ => {}
            }
        }

        ctx
    }
}

/// A call extracted from a SQL statement (XML-mapper / Java / JSP path).
///
/// Carries builtin metadata so consumers can branch: builtins become
/// `BuiltinFunction` nodes + `UsesBuiltinFunction` edges; everything else
/// follows the existing `CallsProcedure` path.
#[derive(Clone)]
#[cfg(any(feature = "jsp", feature = "java"))]
pub(crate) struct ExtractedCall {
    pub callee_name: String,
    pub builtin_meta: Option<ogsql_parser::ast::BuiltinFuncMeta>,
}

impl GraphBuilder {
    pub fn new() -> Self {
        Self
    }

    pub fn build(&self, files: &[ParsedFile]) -> CodeGraph {
        Self::build_graph_internal(files, &[], &[], &[])
    }

    #[cfg_attr(feature = "jsp", allow(dead_code))]
    pub fn build_all(&self, all: &AllParsedFiles) -> CodeGraph {
        // feature 关闭时 AllParsedFiles 无对应字段，用空切片补位
        // （stub 类型见 parser::ibatis_loader / java_loader / java_method）。
        #[cfg(feature = "jsp")]
        let ibatis = &all.ibatis_files;
        #[cfg(not(feature = "jsp"))]
        let ibatis: &[crate::parser::ibatis_loader::IbatisParsedFile] = &[];
        #[cfg(feature = "java")]
        let java = &all.java_files;
        #[cfg(not(feature = "java"))]
        let java: &[crate::parser::java_loader::JavaParsedFile] = &[];
        #[cfg(feature = "java")]
        let java_method_results = &all.java_method_results;
        #[cfg(not(feature = "java"))]
        let java_method_results: &[crate::parser::java_method::JavaParseResult] = &[];
        Self::build_graph_internal(&all.sql_files, ibatis, java, java_method_results)
    }

    #[allow(dead_code)]
    pub fn build_store(&self, all: &AllParsedFiles, project_name: &str) -> GraphStore {
        let mut ctx = GraphBuildContext::new();
        Self::build_sql_chunk(&mut ctx, &all.sql_files);
        #[cfg(feature = "jsp")]
        Self::add_ibatis_nodes_from_parsed(
            &all.ibatis_files,
            &mut ctx.graph,
            &mut ctx.proc_index,
            &mut ctx.mapper_index,
            &mut ctx.table_index,
            &mut ctx.builtin_index,
        );
        #[cfg(feature = "java")]
        Self::add_java_nodes_from_parsed(
            &all.java_files,
            &mut ctx.graph,
            &mut ctx.proc_index,
            &ctx.mapper_index,
            &mut ctx.table_index,
            &mut ctx.builtin_index,
        );
        #[cfg(feature = "java")]
        Self::add_java_method_nodes_from_parsed(
            &all.java_method_results,
            &mut ctx.graph,
            &mut ctx.proc_index,
            &ctx.mapper_index,
        );
        Self::finalize_graph(&mut ctx);
        let predicates = std::mem::take(&mut ctx.procedure_predicates);
        let parameters = std::mem::take(&mut ctx.routine_parameters);
        let mut store = GraphStore::from_graph(project_name, ctx.graph);
        store.set_procedure_predicates(predicates);
        store.set_routine_parameters(parameters);
        store
    }

    fn build_graph_internal(
        sql_files: &[ParsedFile],
        ibatis_files: &[crate::parser::ibatis_loader::IbatisParsedFile],
        java_files: &[crate::parser::java_loader::JavaParsedFile],
        java_method_results: &[crate::parser::java_method::JavaParseResult],
    ) -> CodeGraph {
        let mut ctx = GraphBuildContext::new();

        Self::build_sql_chunk(&mut ctx, sql_files);
        #[cfg(feature = "jsp")]
        Self::add_ibatis_nodes_from_parsed(
            ibatis_files,
            &mut ctx.graph,
            &mut ctx.proc_index,
            &mut ctx.mapper_index,
            &mut ctx.table_index,
            &mut ctx.builtin_index,
        );
        #[cfg(feature = "java")]
        Self::add_java_nodes_from_parsed(
            java_files,
            &mut ctx.graph,
            &mut ctx.proc_index,
            &ctx.mapper_index,
            &mut ctx.table_index,
            &mut ctx.builtin_index,
        );
        #[cfg(feature = "java")]
        Self::add_java_method_nodes_from_parsed(
            java_method_results,
            &mut ctx.graph,
            &mut ctx.proc_index,
            &ctx.mapper_index,
        );
        #[cfg(not(feature = "jsp"))]
        let _ = ibatis_files;
        #[cfg(not(feature = "java"))]
        let _ = (java_files, java_method_results);
        Self::finalize_graph(&mut ctx);

        ctx.graph
    }

    /// Build graph with explicit JSP file results. Only available with `jsp` feature.
    #[cfg(feature = "jsp")]
    pub fn build_all_with_jsp(
        &self,
        all: &AllParsedFiles,
        jsp_files: &[crate::parser::jsp_loader::JspFileResult],
    ) -> CodeGraph {
        let mut ctx = GraphBuildContext::new();
        Self::build_sql_chunk(&mut ctx, &all.sql_files);
        Self::add_ibatis_nodes_from_parsed(
            &all.ibatis_files,
            &mut ctx.graph,
            &mut ctx.proc_index,
            &mut ctx.mapper_index,
            &mut ctx.table_index,
            &mut ctx.builtin_index,
        );
        Self::add_java_nodes_from_parsed(
            &all.java_files,
            &mut ctx.graph,
            &mut ctx.proc_index,
            &ctx.mapper_index,
            &mut ctx.table_index,
            &mut ctx.builtin_index,
        );
        Self::add_java_method_nodes_from_parsed(
            &all.java_method_results,
            &mut ctx.graph,
            &mut ctx.proc_index,
            &ctx.mapper_index,
        );
        Self::add_jsp_nodes_from_parsed(jsp_files, &mut ctx);
        let mut simple_to_fqn: HashMap<String, String> = HashMap::new();
        for result in &all.java_method_results {
            for class in &result.classes {
                simple_to_fqn.insert(class.name.clone(), class.fqn.clone());
            }
        }
        Self::bridge_jsp_to_java_methods(&mut ctx.graph, jsp_files, &simple_to_fqn);
        Self::finalize_graph(&mut ctx);
        ctx.graph
    }

    /// Process a single chunk of parsed SQL files into the accumulating context.
    /// The context's indices are updated so that subsequent chunks can
    /// reference nodes created in earlier chunks.
    pub fn build_sql_chunk(ctx: &mut GraphBuildContext, sql_files: &[ParsedFile]) {
        Self::create_sql_nodes(
            sql_files,
            &mut ctx.graph,
            &mut ctx.proc_index,
            &mut ctx.package_index,
            &mut ctx.table_index,
            &mut ctx.type_index,
            &mut ctx.sequence_index,
            &mut ctx.inferred_sequence_index,
            &mut ctx.deferred_column_comments,
        );
        Self::create_sql_edges(
            sql_files,
            &mut ctx.graph,
            &mut ctx.proc_index,
            &mut ctx.table_index,
            &ctx.type_index,
            &mut ctx.builtin_index,
        );
        Self::create_object_ref_edges(
            sql_files,
            &mut ctx.graph,
            &ctx.proc_index,
            &ctx.type_index,
            &ctx.sequence_index,
            &mut ctx.inferred_sequence_index,
            &ctx.package_index,
            &mut ctx.table_index,
        );
        Self::collect_procedure_predicates(ctx, sql_files);
        Self::collect_routine_parameters(ctx, sql_files);
    }

    /// Record every declared parameter list, keyed by the routine's serialized
    /// [`NodeKey`]. The key construction must mirror `collect_procedure_predicates`
    /// (and therefore `NodeKey::from_node`'s normalization) or the side table is
    /// silently unreachable.
    fn collect_routine_parameters(ctx: &mut GraphBuildContext, files: &[ParsedFile]) {
        for file in files {
            for info in &file.statements {
                match &info.statement {
                    Statement::CreateProcedure(procedure) => {
                        let id =
                            RoutineId::from_object_name(&procedure.name, RoutineKind::Procedure)
                                .normalized();
                        Self::record_routine_parameters(
                            ctx,
                            NodeKey::Procedure {
                                schema: id.schema,
                                package: id.package,
                                name: id.name,
                            }
                            .to_string(),
                            &procedure.parameters,
                        );
                    }
                    Statement::CreateFunction(function) => {
                        let id = RoutineId::from_object_name(&function.name, RoutineKind::Function)
                            .normalized();
                        Self::record_routine_parameters(
                            ctx,
                            NodeKey::Function {
                                schema: id.schema,
                                package: id.package,
                                name: id.name,
                            }
                            .to_string(),
                            &function.parameters,
                        );
                    }
                    Statement::CreatePackage(package) => {
                        Self::collect_package_parameters(ctx, &package.name, &package.items)
                    }
                    Statement::CreatePackageBody(package) => {
                        Self::collect_package_parameters(ctx, &package.name, &package.items)
                    }
                    _ => {}
                }
            }
        }
    }

    fn collect_package_parameters(
        ctx: &mut GraphBuildContext,
        name: &ogsql_parser::ast::ObjectName,
        items: &[PackageItem],
    ) {
        // Mirrors `collect_package_predicates`'s RoutineId construction.
        let schema = (name.len() > 1).then(|| name[..name.len() - 1].join("."));
        let package_name = name.last().map(ToString::to_string);
        for item in items {
            match item {
                PackageItem::Procedure(procedure) => {
                    // `create_package_nodes` only creates a routine node for an item
                    // with a body, so a spec-only declaration is skipped here too —
                    // otherwise its parameters could be attributed to a node built
                    // from a different (body) declaration.
                    if procedure.block.is_none() {
                        continue;
                    }
                    let id = RoutineId {
                        schema: schema.clone(),
                        package: package_name.clone(),
                        name: procedure.name.join("."),
                        kind: RoutineKind::Procedure,
                    }
                    .normalized();
                    Self::record_routine_parameters(
                        ctx,
                        NodeKey::Procedure {
                            schema: id.schema,
                            package: id.package,
                            name: id.name,
                        }
                        .to_string(),
                        &procedure.parameters,
                    );
                }
                PackageItem::Function(function) => {
                    if function.block.is_none() {
                        continue;
                    }
                    let id = RoutineId {
                        schema: schema.clone(),
                        package: package_name.clone(),
                        name: function.name.join("."),
                        kind: RoutineKind::Function,
                    }
                    .normalized();
                    Self::record_routine_parameters(
                        ctx,
                        NodeKey::Function {
                            schema: id.schema,
                            package: id.package,
                            name: id.name,
                        }
                        .to_string(),
                        &function.parameters,
                    );
                }
                _ => {}
            }
        }
    }

    /// Record a declaration's parameters under `key`, first declaration wins.
    ///
    /// Mirrors how the routine node itself is kept (`or_insert_with`): an overload
    /// pair must not end up with the first body and the last signature. An empty
    /// list is recorded as empty rather than skipped, so a parameterless first
    /// declaration is not silently replaced by a later overload's parameters.
    fn record_routine_parameters(
        ctx: &mut GraphBuildContext,
        key: String,
        parameters: &[ogsql_parser::ast::RoutineParam],
    ) {
        ctx.routine_parameters.entry(key).or_insert_with(|| {
            parameters
                .iter()
                .map(crate::parser::RoutineParameter::from_ast)
                .collect()
        });
    }

    fn collect_procedure_predicates(ctx: &mut GraphBuildContext, files: &[ParsedFile]) {
        for file in files {
            for info in &file.statements {
                match &info.statement {
                    Statement::CreateProcedure(procedure) => {
                        // Storage key must match the lowercase normalization that
                        // `NodeKey::from_node` applies (graph nodes are keyed off
                        // `RoutineId::normalized()`); otherwise `cmd_predicates`
                        // silently misses raw-case routines (#167 Finding 1).
                        let id =
                            RoutineId::from_object_name(&procedure.name, RoutineKind::Procedure)
                                .normalized();
                        if let Some(block) = &procedure.block {
                            Self::collect_block_predicates(
                                ctx,
                                NodeKey::Procedure {
                                    schema: id.schema.clone(),
                                    package: id.package.clone(),
                                    name: id.name.clone(),
                                }
                                .to_string(),
                                block,
                            );
                        }
                    }
                    Statement::CreateFunction(function) => {
                        let id = RoutineId::from_object_name(&function.name, RoutineKind::Function)
                            .normalized();
                        if let Some(block) = &function.block {
                            Self::collect_block_predicates(
                                ctx,
                                NodeKey::Function {
                                    schema: id.schema.clone(),
                                    package: id.package.clone(),
                                    name: id.name.clone(),
                                }
                                .to_string(),
                                block,
                            );
                        }
                    }
                    Statement::CreatePackage(package) => {
                        Self::collect_package_predicates(ctx, &package.name, &package.items)
                    }
                    Statement::CreatePackageBody(package) => {
                        Self::collect_package_predicates(ctx, &package.name, &package.items)
                    }
                    _ => {}
                }
            }
        }
    }

    fn collect_package_predicates(
        ctx: &mut GraphBuildContext,
        name: &ogsql_parser::ast::ObjectName,
        items: &[PackageItem],
    ) {
        // Mirrors `create_package_nodes`'s RoutineId construction exactly, then
        // normalizes it — this must produce the same key as the actual graph
        // node's `NodeKey::from_node` (#167 Finding 1).
        let schema = (name.len() > 1).then(|| name[..name.len() - 1].join("."));
        let package_name = name.last().map(ToString::to_string);
        for item in items {
            match item {
                PackageItem::Procedure(procedure) => {
                    if let Some(block) = &procedure.block {
                        let id = RoutineId {
                            schema: schema.clone(),
                            package: package_name.clone(),
                            name: procedure.name.join("."),
                            kind: RoutineKind::Procedure,
                        }
                        .normalized();
                        Self::collect_block_predicates(
                            ctx,
                            NodeKey::Procedure {
                                schema: id.schema,
                                package: id.package,
                                name: id.name,
                            }
                            .to_string(),
                            block,
                        );
                    }
                }
                PackageItem::Function(function) => {
                    if let Some(block) = &function.block {
                        let id = RoutineId {
                            schema: schema.clone(),
                            package: package_name.clone(),
                            name: function.name.join("."),
                            kind: RoutineKind::Function,
                        }
                        .normalized();
                        Self::collect_block_predicates(
                            ctx,
                            NodeKey::Function {
                                schema: id.schema,
                                package: id.package,
                                name: id.name,
                            }
                            .to_string(),
                            block,
                        );
                    }
                }
                _ => {}
            }
        }
    }

    fn collect_block_predicates(
        ctx: &mut GraphBuildContext,
        key: String,
        block: &ogsql_parser::ast::plpgsql::PlBlock,
    ) {
        let mut columns = crate::parser::ColumnAccessExtractor::new();
        walk_pl_block(&mut columns, block);
        let procedure_ctx = columns.procedure_context();
        let predicates = crate::parser::extract_predicates(block, &procedure_ctx);
        if !predicates.is_empty() {
            ctx.procedure_predicates.insert(key, predicates);
        }
    }

    /// Finalize the graph after all files are processed.
    /// Must be called exactly once after all chunks and non-SQL files are added.
    pub fn finalize_graph(ctx: &mut GraphBuildContext) {
        Self::dedup_table_view_nodes(&mut ctx.graph);
        apply_deferred_column_comments(ctx);
        let hydrate = Self::slot_hydrator(ctx.build_spill.clone(), ctx.carried_records.clone());
        Self::merge_table_access_edges(&mut ctx.graph, &hydrate);
        // 5a-3: with `resolve_runs_base` wired (`shard_build` default-on), answer
        // lookups from disk-resident sorted runs; any IO failure falls back to
        // the RAM maps so the resolve pass itself can never fail the build.
        if let Some(base) = ctx.resolve_runs_base.clone() {
            match Self::resolve_unresolved_nodes_runs(
                &mut ctx.graph,
                &base,
                DEFAULT_RESOLVE_RUN_CAP,
            ) {
                Ok(stats) => crate::parse_log::info(
                    "(post-pass)",
                    &format!(
                        "stage=shard_resolve mode=runs records={} spill_runs={} cap={}",
                        stats.records, stats.spill_runs, DEFAULT_RESOLVE_RUN_CAP
                    ),
                ),
                Err(e) => {
                    crate::parse_log::warn(
                        "(post-pass)",
                        &format!("stage=shard_resolve mode=maps_fallback error={e}"),
                    );
                    Self::resolve_unresolved_nodes(&mut ctx.graph);
                }
            }
        } else {
            Self::resolve_unresolved_nodes(&mut ctx.graph);
        }
        // Must run last: rewiring in the earlier passes can append a second copy
        // of an edge that already existed.
        Self::drop_identical_duplicate_edges(&mut ctx.graph, &hydrate);
    }

    /// Enable the transient build-time spill container for a chunked build (4c-2). Only
    /// `Project::analyze` calls this; one-shot `build()` paths keep every analysis
    /// resident exactly as before. See [`Self::spill_column_analysis`].
    pub fn enable_build_spill(
        ctx: &mut GraphBuildContext,
        store_path: &std::path::Path,
    ) -> crate::error::Result<()> {
        ctx.build_spill = Some(std::sync::Arc::new(
            crate::graph::sidecar::BuildColumnSpill::create(store_path)?,
        ));
        Ok(())
    }

    /// Move the `Inline` column analyses added since the previous pass into the build-time
    /// spill container, converting their slots to `Stored` (issue #202 Tier 4 §5.4, 4c-2).
    ///
    /// The convertibility predicate and the record payloads mirror the `Inline` branch of
    /// `GraphStore::flush_records` exactly, so a saved store reads the same bytes either way:
    /// a `TableAccess` converts only once `read_tables` is populated (the #147 tri-state stays
    /// inline) and stores a full `ColumnAnalysis` with `read_tables` cleared; a `DependsOn`
    /// always converts and stores just its `Vec<ColumnMapping>`.
    ///
    /// Without [`Self::enable_build_spill`] this is a no-op. An I/O error aborts the build
    /// mid-edge; the caller (the chunk loop in `Project::analyze`) propagates it and discards
    /// the graph, so the transiently `Empty` slot never reaches a save.
    pub fn spill_column_analysis(ctx: &mut GraphBuildContext) -> crate::error::Result<()> {
        let Some(spill) = ctx.build_spill.clone() else {
            return Ok(());
        };
        // The chunk loop is append-only between passes, so edge indices below the next
        // snapshot are exactly the ones this call has not examined yet.
        let next_index = ctx.graph.edge_count();
        while ctx.spill_cursor < next_index {
            let idx = petgraph::graph::EdgeIndex::new(ctx.spill_cursor);
            ctx.spill_cursor += 1;
            let tag = ctx.graph[idx].kind_tag();
            if tag != 10 && tag != 11 {
                continue;
            }
            let slot = match Self::edge_column_slot_mut(&mut ctx.graph[idx]) {
                Some(column_analysis) if matches!(*column_analysis, ColumnDataSlot::Inline(_)) => {
                    std::mem::replace(column_analysis, ColumnDataSlot::Empty)
                }
                _ => continue,
            };
            let analysis = match slot {
                ColumnDataSlot::Inline(analysis) => analysis,
                other => {
                    if let Some(column_analysis) = Self::edge_column_slot_mut(&mut ctx.graph[idx]) {
                        *column_analysis = other;
                    }
                    continue;
                }
            };
            let reference = match tag {
                11 => Some(spill.append(&analysis.column_mappings)?),
                _ if analysis.read_tables.is_some() => {
                    let mut stored = (*analysis).clone();
                    stored.read_tables = None;
                    Some(spill.append(&stored)?)
                }
                _ => None,
            };
            let final_slot = match reference {
                Some(reference) => ColumnDataSlot::stored_from_inline(reference, &analysis, tag),
                None => ColumnDataSlot::Inline(analysis),
            };
            if let Some(column_analysis) = Self::edge_column_slot_mut(&mut ctx.graph[idx]) {
                *column_analysis = final_slot;
            }
        }
        Ok(())
    }

    /// Move the `Inline` routine bodies added since the previous pass into the build-time
    /// spill container, converting their slots to tag-carrying `Stored` (issue #202 Tier 4
    /// §11.3, 4c-3b L1).
    ///
    /// Convertibility and payload mirror the `Inline` branch of `GraphStore::flush_records`
    /// exactly — non-empty bodies only, the whole `Vec<ProcedureBodySql>` as one
    /// `RecordKind::BodySql` record, counts kept in the slot — so the save-time repack from
    /// the spill produces the identical canonical container. Only `Procedure`/`Function`
    /// slots move; every other node kind is skipped. Without [`Self::enable_build_spill`]
    /// this is a no-op, and an I/O error aborts the build mid-node exactly like
    /// [`Self::spill_column_analysis`] does mid-edge.
    pub fn spill_body_sql(ctx: &mut GraphBuildContext) -> crate::error::Result<()> {
        let Some(spill) = ctx.build_spill.clone() else {
            return Ok(());
        };
        // Append-only between passes (see `body_spill_cursor`), so the cursor skips
        // exactly the nodes a previous pass already examined.
        let next_index = ctx.graph.node_count();
        while ctx.body_spill_cursor < next_index {
            let idx = petgraph::graph::NodeIndex::new(ctx.body_spill_cursor);
            ctx.body_spill_cursor += 1;
            let fragments = match &mut ctx.graph[idx] {
                Node::Procedure { body_sql, .. } | Node::Function { body_sql, .. } => {
                    match body_sql {
                        BodySqlSlot::Inline(fragments) if !fragments.is_empty() => {
                            std::mem::take(fragments)
                        }
                        _ => continue,
                    }
                }
                _ => continue,
            };
            let total_bytes = fragments
                .iter()
                .map(|f| f.sql_text.len())
                .sum::<usize>()
                .try_into()
                .map_err(|_| crate::error::CodeWebError::ExportError {
                    message: format!(
                        "body_sql of node {} exceeds the 4 GiB sidecar size field",
                        idx.index()
                    ),
                })?;
            let fragment_count = fragments.len() as u32;
            let reference = spill.append(&fragments)?;
            if let Node::Procedure { body_sql, .. } | Node::Function { body_sql, .. } =
                &mut ctx.graph[idx]
            {
                *body_sql = BodySqlSlot::Stored {
                    sidecar: reference,
                    fragment_count,
                    total_bytes,
                };
            }
        }
        Ok(())
    }

    /// The `ColumnDataSlot` of any edge-shaped payload that carries one (the two slots the
    /// records container stores; every other edge kind is `None`).
    fn edge_column_slot_mut(edge: &mut Edge) -> Option<&mut ColumnDataSlot> {
        match edge {
            Edge::TableAccess {
                column_analysis, ..
            }
            | Edge::DependsOn {
                column_analysis, ..
            } => Some(column_analysis),
            _ => None,
        }
    }

    /// Build the provider `merge_table_access_edges` and `drop_identical_duplicate_edges` use
    /// to reconstruct a `Stored` slot's analysis (4c-2).
    ///
    /// Tagged refs live in the still-open build spill; untagged refs belong to the base
    /// container an incremental build preserved. A slot whose container is neither (e.g. a
    /// one-shot `build()` over a loaded store graph) hydrates to `None` — the same degraded
    /// union the pre-4c-2 `as_inline()` skip produced, now reached only when reading is truly
    /// impossible rather than unconditionally.
    fn slot_hydrator(
        spill: Option<std::sync::Arc<crate::graph::sidecar::BuildColumnSpill>>,
        carried: Option<std::sync::Arc<crate::graph::sidecar::SidecarReader>>,
    ) -> impl Fn(&ColumnDataSlot) -> Option<crate::parser::ColumnAnalysis> {
        move |slot| {
            use crate::graph::sidecar::{BuildColumnSpill, RecordKind};
            use crate::parser::{ColumnAnalysis, ColumnMapping};
            let ColumnDataSlot::Stored {
                sidecar,
                read_tables,
                ..
            } = slot
            else {
                return None;
            };
            let read_raw = if BuildColumnSpill::owns(sidecar) {
                match spill.as_deref() {
                    Some(source) => source.read_raw(sidecar),
                    None => return None,
                }
            } else {
                match carried.as_deref() {
                    Some(reader) => reader.read_raw(sidecar),
                    None => return None,
                }
            };
            let (kind, payload) = match read_raw {
                Ok(record) => record,
                Err(e) => {
                    eprintln!("codeweb: column-analysis hydrate failed: {e}");
                    return None;
                }
            };
            use bincode::Options;
            let options = bincode::DefaultOptions::new()
                .with_fixint_encoding()
                .with_limit(payload.len() as u64);
            let mut analysis = match kind {
                RecordKind::ColumnMappings => {
                    match options.deserialize::<Vec<ColumnMapping>>(&payload) {
                        Ok(column_mappings) => ColumnAnalysis {
                            column_mappings,
                            ..Default::default()
                        },
                        Err(e) => {
                            eprintln!("codeweb: column-mappings hydrate failed: {e}");
                            return None;
                        }
                    }
                }
                _ => match options.deserialize::<ColumnAnalysis>(&payload) {
                    Ok(analysis) => analysis,
                    Err(e) => {
                        eprintln!("codeweb: column-analysis decode failed: {e}");
                        return None;
                    }
                },
            };
            analysis.read_tables = Some(read_tables.iter().map(|t| t.to_string()).collect());
            Some(analysis)
        }
    }

    /// Re-attach incoming boundary edges stashed before incremental eviction.
    ///
    /// If the target symbol survived or was recreated during reparse, the edge
    /// reconnects directly; if the target was deleted or renamed, routine calls
    /// fall back to `Node::Unresolved` (so `finalize_graph` can re-resolve if
    /// another schema defines it) and table/sequence references demote cleanly
    /// to implicit nodes.
    pub fn restore_stashed_boundary_edges(
        ctx: &mut GraphBuildContext,
        stashed: Vec<crate::graph::store::StashedBoundaryEdge>,
    ) {
        if stashed.is_empty() {
            return;
        }
        let mut key_to_idx: HashMap<crate::graph::key::NodeKey, petgraph::graph::NodeIndex> = ctx
            .graph
            .node_indices()
            .map(|idx| (crate::graph::key::NodeKey::from_node(&ctx.graph[idx]), idx))
            .collect();
        // Mirror the full-build `proc_index` reuse: one callee string maps to one
        // Unresolved node so repeated incremental rounds never stack duplicates
        // (issue #202 Tier 3 review P2).
        let mut unresolved_by_expr: HashMap<String, petgraph::graph::NodeIndex> = HashMap::new();
        for idx in ctx.graph.node_indices() {
            if let Node::Unresolved { raw_expr, .. } = &ctx.graph[idx] {
                unresolved_by_expr
                    .entry((**raw_expr).clone())
                    .or_insert(idx);
            }
        }

        for item in stashed {
            let Some(&src_idx) = key_to_idx.get(&item.src_key) else {
                continue;
            };
            if let Some(&dst_idx) = key_to_idx.get(&item.dst_key) {
                ctx.graph.add_edge(src_idx, dst_idx, item.edge);
                continue;
            }

            match (&item.dst_node, &item.edge) {
                (
                    Node::Procedure { id, .. } | Node::Function { id, .. },
                    Edge::DirectCall { .. }
                    | Edge::CallsProcedure { .. }
                    | Edge::TriggersRoutine { .. }
                    | Edge::DynamicCall { .. },
                ) => {
                    let raw_expr = match &item.edge {
                        Edge::DynamicCall { raw_expr, .. } => raw_expr.clone(),
                        _ => id.to_string(),
                    };
                    let unresolved_idx = if let Some(&idx) = unresolved_by_expr.get(&raw_expr) {
                        idx
                    } else {
                        let context = match &ctx.graph[src_idx] {
                            Node::Procedure { id, .. } | Node::Function { id, .. } => {
                                id.to_string()
                            }
                            Node::MappedStatement {
                                namespace,
                                statement_id,
                                ..
                            } => format!("{namespace}.{statement_id}"),
                            Node::Trigger { name, .. } => name.clone(),
                            Node::JavaMethod { fqn, .. } => fqn.clone(),
                            _ => item.src_key.to_string(),
                        };
                        let idx = ctx.graph.add_node(Node::Unresolved {
                            raw_expr: Box::new(raw_expr.clone()),
                            context: Box::new(context),
                        });
                        unresolved_by_expr.insert(raw_expr, idx);
                        idx
                    };
                    ctx.graph.add_edge(src_idx, unresolved_idx, item.edge);
                }
                (
                    Node::Table {
                        schema,
                        name,
                        system,
                        ..
                    }
                    | Node::View {
                        schema,
                        name,
                        system,
                        ..
                    },
                    Edge::TableAccess { .. }
                    | Edge::DependsOn { .. }
                    | Edge::AnchorsOn { .. }
                    | Edge::IndexesTable { .. },
                ) => {
                    let table_key = normalize_table_key(schema.as_deref(), name);
                    let dst_idx = *ctx.table_index.entry(table_key).or_insert_with(|| {
                        let node = Node::Table {
                            schema: schema.clone(),
                            name: name.clone(),
                            explicit: false,
                            system: *system,
                            location: None,
                            columns: Box::new(Vec::new()),
                            partition_by: None,
                            distribute_by: None,
                            tablespace: None,
                            temporary: false,
                            unlogged: false,
                            ddl_source: None,
                        };
                        let key = crate::graph::key::NodeKey::from_node(&node);
                        let idx = ctx.graph.add_node(node);
                        key_to_idx.insert(key, idx);
                        idx
                    });
                    ctx.graph.add_edge(src_idx, dst_idx, item.edge);
                }
                (
                    Node::MaterializedView { schema, name, .. },
                    Edge::TableAccess { .. }
                    | Edge::DependsOn { .. }
                    | Edge::AnchorsOn { .. }
                    | Edge::IndexesTable { .. },
                ) => {
                    let table_key = normalize_table_key(schema.as_deref(), name);
                    let dst_idx = *ctx.table_index.entry(table_key).or_insert_with(|| {
                        let node = Node::Table {
                            schema: schema.clone(),
                            name: name.clone(),
                            explicit: false,
                            system: false,
                            location: None,
                            columns: Box::new(Vec::new()),
                            partition_by: None,
                            distribute_by: None,
                            tablespace: None,
                            temporary: false,
                            unlogged: false,
                            ddl_source: None,
                        };
                        let key = crate::graph::key::NodeKey::from_node(&node);
                        let idx = ctx.graph.add_node(node);
                        key_to_idx.insert(key, idx);
                        idx
                    });
                    ctx.graph.add_edge(src_idx, dst_idx, item.edge);
                }
                (Node::Sequence { schema, name, .. }, Edge::UsesSequence { .. }) => {
                    let seq_key = normalize_object_key(schema.as_deref(), name);
                    let dst_idx = if let Some(&idx) = ctx
                        .sequence_index
                        .get(&seq_key)
                        .or_else(|| ctx.inferred_sequence_index.get(&seq_key))
                    {
                        idx
                    } else {
                        let node = Node::Sequence {
                            schema: schema.clone(),
                            name: name.clone(),
                            explicit: false,
                            location: None,
                        };
                        let key = crate::graph::key::NodeKey::from_node(&node);
                        let idx = ctx.graph.add_node(node);
                        ctx.inferred_sequence_index.insert(seq_key, idx);
                        key_to_idx.insert(key, idx);
                        idx
                    };
                    ctx.graph.add_edge(src_idx, dst_idx, item.edge);
                }
                _ => {}
            }
        }
    }

    /// Drop edges that are indistinguishable from an earlier one: same endpoints,
    /// same type and same serialized payload. Edges that differ in any payload
    /// field survive, since the payload is part of the key.
    fn drop_identical_duplicate_edges(
        graph: &mut CodeGraph,
        hydrate: &dyn Fn(&ColumnDataSlot) -> Option<crate::parser::ColumnAnalysis>,
    ) {
        // Group by endpoints *and edge variant* first: only a group with more
        // than one member can hold a duplicate, so payloads are serialized only
        // for those instead of once per edge.
        type EdgeKey = (
            petgraph::graph::NodeIndex,
            petgraph::graph::NodeIndex,
            std::mem::Discriminant<Edge>,
        );
        let key_of = |graph: &CodeGraph, edge_idx: petgraph::graph::EdgeIndex| -> EdgeKey {
            let (src, dst) = graph
                .edge_endpoints(edge_idx)
                .expect("edge_indices yields live edges");
            (src, dst, std::mem::discriminant(&graph[edge_idx]))
        };

        // Pass 1: just count, so the common case (no repeated key) returns
        // without allocating per-group `Vec`s.
        let mut counts: HashMap<EdgeKey, usize> = HashMap::new();
        for edge_idx in graph.edge_indices() {
            *counts.entry(key_of(graph, edge_idx)).or_insert(0) += 1;
        }
        let repeated: HashSet<EdgeKey> = counts
            .into_iter()
            .filter(|(_, count)| *count > 1)
            .map(|(key, _)| key)
            .collect();
        if repeated.is_empty() {
            return;
        }

        // Pass 2: only the repeated keys, whose members are then compared by
        // payload.
        let mut groups: HashMap<EdgeKey, Vec<petgraph::graph::EdgeIndex>> = HashMap::new();
        for edge_idx in graph.edge_indices() {
            let key = key_of(graph, edge_idx);
            if repeated.contains(&key) {
                groups.entry(key).or_default().push(edge_idx);
            }
        }

        let mut to_remove: Vec<petgraph::graph::EdgeIndex> = Vec::new();
        for members in groups.values() {
            if members.len() < 2 {
                continue;
            }
            // `members` is in ascending edge-index order, so the first copy is
            // the one that survives regardless of map iteration order.
            let mut seen_payloads: HashSet<String> = HashSet::new();
            for &edge_idx in members {
                // A failed serialization must not make unrelated edges compare
                // equal, so the fallback key is unique per edge.
                let payload = serde_json::to_string(&graph[edge_idx]).unwrap_or_else(|_| {
                    // The refusal is expected for a spilled edge (the JSON bridge
                    // rejects `Stored` slots, §5.3 row 9): hydrating a clone keeps the
                    // key byte-equal to what the same edge produces on an all-Inline
                    // build, so a spilled build's dedup decisions match its twin.
                    let mut probe = graph[edge_idx].clone();
                    if let Some(slot) = Self::edge_column_slot_mut(&mut probe) {
                        if matches!(*slot, ColumnDataSlot::Stored { .. }) {
                            if let Some(analysis) = hydrate(slot) {
                                *slot = ColumnDataSlot::Inline(Box::new(analysis));
                            }
                        }
                    }
                    serde_json::to_string(&probe)
                        .unwrap_or_else(|_| format!("\u{0}unserializable-{}", edge_idx.index()))
                });
                if !seen_payloads.insert(payload) {
                    to_remove.push(edge_idx);
                }
            }
        }

        // petgraph's `remove_edge` is a swap-remove, so delete descending.
        to_remove.sort_unstable();
        for idx in to_remove.into_iter().rev() {
            graph.remove_edge(idx);
        }
    }

    // ── Pass 1: Create all SQL nodes ─────────────────────────────
    // Merged from: create_procedure_nodes + detect_and_create_partial_nodes
    // + add_view_nodes (5 loops → 1 loop)

    #[allow(clippy::too_many_arguments)]
    fn create_sql_nodes(
        files: &[ParsedFile],
        graph: &mut CodeGraph,
        proc_index: &mut HashMap<RoutineId, petgraph::graph::NodeIndex>,
        package_index: &mut HashMap<String, petgraph::graph::NodeIndex>,
        table_index: &mut HashMap<String, petgraph::graph::NodeIndex>,
        type_index: &mut HashMap<String, petgraph::graph::NodeIndex>,
        sequence_index: &mut HashMap<String, petgraph::graph::NodeIndex>,
        inferred_sequence_index: &mut HashMap<String, petgraph::graph::NodeIndex>,
        deferred_column_comments: &mut Vec<DeferredColumnComment>,
    ) {
        for file in files {
            let file_arc: Arc<PathBuf> = Arc::new(file.path.clone());
            let mut spec_decls: Vec<(String, String, RoutineKind)> = Vec::new();
            let mut body_impls: Vec<(String, String)> = Vec::new();
            let mut has_body = false;

            for info in &file.statements {
                match &info.statement {
                    Statement::CreateProcedure(p) => {
                        let id = RoutineId::from_object_name(&p.name, RoutineKind::Procedure);
                        let body_sql: BodySqlSlot = p
                            .block
                            .as_ref()
                            .map(|b| {
                                crate::parser::extract_body_sql(b)
                                    .into_iter()
                                    .map(|sql| crate::graph::ProcedureBodySql {
                                        sql_text: sql.sql_text,
                                        kind: sql.kind,
                                        line: sql.line,
                                    })
                                    .collect::<Vec<crate::graph::ProcedureBodySql>>()
                            })
                            .unwrap_or_default()
                            .into();
                        let norm_id = id.normalized();
                        Self::upsert_routine_node(graph, proc_index, norm_id.clone(), || {
                            Node::Procedure {
                                id: norm_id,
                                location: SourceLocation {
                                    file: file_arc.clone(),
                                    line: info.start_line,
                                },
                                partial: false,
                                body_sql,
                            }
                        });
                    }
                    Statement::CreateFunction(f) => {
                        let id = RoutineId::from_object_name(&f.name, RoutineKind::Function);
                        let body_sql: BodySqlSlot = f
                            .block
                            .as_ref()
                            .map(|b| {
                                crate::parser::extract_body_sql(b)
                                    .into_iter()
                                    .map(|sql| crate::graph::ProcedureBodySql {
                                        sql_text: sql.sql_text,
                                        kind: sql.kind,
                                        line: sql.line,
                                    })
                                    .collect::<Vec<crate::graph::ProcedureBodySql>>()
                            })
                            .unwrap_or_default()
                            .into();
                        let norm_id = id.normalized();
                        Self::upsert_routine_node(graph, proc_index, norm_id.clone(), || {
                            Node::Function {
                                id: norm_id,
                                location: SourceLocation {
                                    file: file_arc.clone(),
                                    line: info.start_line,
                                },
                                partial: false,
                                body_sql,
                            }
                        });
                    }
                    Statement::CreatePackage(pkg) => {
                        Self::create_package_nodes(
                            &pkg.name,
                            &pkg.items,
                            true,
                            info.start_line,
                            &file_arc,
                            graph,
                            proc_index,
                            package_index,
                        );
                        let pkg_name = pkg.name.last().cloned().unwrap_or_default().to_lowercase();
                        for item in &pkg.items {
                            let (name, kind) = match item {
                                PackageItem::Procedure(p) => (
                                    p.name
                                        .iter()
                                        .map(|i| i.to_string().to_lowercase())
                                        .collect::<Vec<_>>()
                                        .join("."),
                                    RoutineKind::Procedure,
                                ),
                                PackageItem::Function(f) => (
                                    f.name
                                        .iter()
                                        .map(|i| i.to_string().to_lowercase())
                                        .collect::<Vec<_>>()
                                        .join("."),
                                    RoutineKind::Function,
                                ),
                                PackageItem::Raw(_)
                                | PackageItem::Variable(_)
                                | PackageItem::Type(_)
                                | PackageItem::Cursor(_) => continue,
                            };
                            spec_decls.push((pkg_name.clone(), name, kind));
                        }
                    }
                    Statement::CreatePackageBody(pkg) => {
                        has_body = true;
                        Self::create_package_nodes(
                            &pkg.name,
                            &pkg.items,
                            false,
                            info.start_line,
                            &file_arc,
                            graph,
                            proc_index,
                            package_index,
                        );
                        let pkg_name = pkg.name.last().cloned().unwrap_or_default().to_lowercase();
                        for item in &pkg.items {
                            let name = match item {
                                PackageItem::Procedure(p) => p
                                    .name
                                    .iter()
                                    .map(|i| i.to_string().to_lowercase())
                                    .collect::<Vec<_>>()
                                    .join("."),
                                PackageItem::Function(f) => f
                                    .name
                                    .iter()
                                    .map(|i| i.to_string().to_lowercase())
                                    .collect::<Vec<_>>()
                                    .join("."),
                                PackageItem::Raw(_)
                                | PackageItem::Variable(_)
                                | PackageItem::Type(_)
                                | PackageItem::Cursor(_) => continue,
                            };
                            body_impls.push((pkg_name.clone(), name));
                        }
                    }
                    Statement::CreateTrigger(t) => {
                        let trigger_node = Node::Trigger {
                            name: t.name.clone(),
                            table: t.table.iter().map(|i| i.to_string()).collect(),
                            location: SourceLocation {
                                file: file_arc.clone(),
                                line: info.start_line,
                            },
                        };
                        let trigger_idx = graph.add_node(trigger_node);

                        let func_id =
                            RoutineId::from_object_name(&t.func_name, RoutineKind::Function);
                        let func_idx = proc_index.get(&func_id.normalized()).copied().unwrap_or_else(|| {
                            let raw = t.func_name.join(".");
                            let snippet = crate::parser::snippet::read_snippet(
                                &file.path,
                                info.start_line,
                                1,
                            );
                            let suffix = unresolved_creation_suffix(
                                Some((
                                    func_id.schema.as_deref(),
                                    func_id.package.as_deref(),
                                    &func_id.name,
                                )),
                                snippet.as_deref(),
                            );
                            crate::parse_log::warn(
                                &format!(
                                    "{}:{}",
                                    file.path.to_string_lossy(),
                                    info.start_line
                                ),
                                &format!(
                                    "unresolved: trigger '{}' references function '{}' not found in parsed files{}",
                                    t.name, raw, suffix
                                ),
                            );
                            let unresolved = Node::Unresolved {
                                raw_expr: Box::new(raw),
                                context: Box::new(format!("trigger:{}", t.name)),
                            };
                            let idx = graph.add_node(unresolved);
                            proc_index.insert(func_id.normalized(), idx);
                            idx
                        });

                        graph.add_edge(
                            trigger_idx,
                            func_idx,
                            Edge::TriggersRoutine {
                                location: SourceLocation {
                                    file: file_arc.clone(),
                                    line: info.start_line,
                                },
                            },
                        );
                    }
                    Statement::CreateView(v) => {
                        let view_schema = if v.name.len() > 1 {
                            Some(v.name[..v.name.len() - 1].join("."))
                        } else {
                            None
                        };
                        let view_name = v.name.last().cloned().unwrap_or_default().to_string();
                        let columns = extract_view_columns(&v.columns, &v.query.targets);
                        let ddl_source = Some(Box::new(info.sql_text.clone()));
                        let view_node = Node::View {
                            schema: view_schema.clone(),
                            name: view_name.clone(),
                            explicit: true,
                            system: is_system(view_schema.as_deref(), &view_name),
                            location: Some(SourceLocation {
                                file: file_arc.clone(),
                                line: info.start_line,
                            }),
                            columns: Box::new(columns),
                            ddl_source,
                        };
                        let view_idx = graph.add_node(view_node);

                        let view_key = normalize_table_key(view_schema.as_deref(), &view_name);
                        table_index.entry(view_key).or_insert(view_idx);
                        if view_schema.is_some() {
                            table_index
                                .entry(view_name.to_lowercase())
                                .or_insert(view_idx);
                        }

                        let mut extractor = crate::parser::TableAccessExtractor::new();
                        let wrapped = Statement::Select(ogsql_parser::ast::Spanned {
                            node: v.query.as_ref().clone(),
                            span: None,
                        });
                        walk_statement(&mut extractor, &wrapped);

                        let mut column_extractor = crate::parser::ColumnAccessExtractor::new();
                        column_extractor.extract_view_column_mappings(
                            &view_name,
                            &v.columns,
                            v.query.as_ref(),
                        );
                        let view_analysis = column_extractor.finish();
                        let view_column_analysis = if view_analysis.column_mappings.is_empty() {
                            None
                        } else {
                            Some(Box::new(crate::parser::ColumnAnalysis {
                                column_mappings: view_analysis.column_mappings,
                                ..Default::default()
                            }))
                        };

                        for access in &extractor.accesses {
                            let key = normalize_table_key(access.schema.as_deref(), &access.name);
                            let table_idx = *table_index.entry(key.clone()).or_insert_with(|| {
                                let node = Node::Table {
                                    schema: access.schema.clone(),
                                    name: access.name.clone(),
                                    explicit: false,
                                    system: is_system(access.schema.as_deref(), &access.name),
                                    location: None,
                                    columns: Box::new(vec![]),
                                    partition_by: None,
                                    distribute_by: None,
                                    tablespace: None,
                                    temporary: false,
                                    unlogged: false,
                                    ddl_source: None,
                                };
                                graph.add_node(node)
                            });
                            if access.schema.is_some() {
                                table_index
                                    .entry(access.name.to_lowercase())
                                    .or_insert(table_idx);
                            }
                            graph.add_edge(
                                view_idx,
                                table_idx,
                                Edge::DependsOn {
                                    location: SourceLocation {
                                        file: file_arc.clone(),
                                        line: info.start_line,
                                    },
                                    column_analysis: view_column_analysis.clone().into(),
                                },
                            );
                        }
                    }
                    Statement::CreateType(t) => {
                        let (schema, name) = split_object_name(&t.name);
                        let short_key = normalize_object_key(None, &name);
                        let full_key = normalize_object_key(schema.as_deref(), &name);
                        if !type_index.contains_key(&full_key) {
                            let type_kind = match &t.type_kind {
                                ogsql_parser::ast::TypeKind::Composite { .. } => "composite",
                                ogsql_parser::ast::TypeKind::Enum { .. } => "enum",
                                ogsql_parser::ast::TypeKind::Base { .. } => "base",
                                ogsql_parser::ast::TypeKind::Table { .. } => "table",
                                ogsql_parser::ast::TypeKind::Range { .. } => "range",
                                ogsql_parser::ast::TypeKind::Shell => "shell",
                            };
                            let type_node = Node::Type {
                                schema: schema.as_ref().map(|s| s.to_lowercase()),
                                name: name.to_lowercase(),
                                type_kind: type_kind.to_string(),
                                location: SourceLocation {
                                    file: file_arc.clone(),
                                    line: info.start_line,
                                },
                            };
                            let idx = graph.add_node(type_node);
                            type_index.entry(short_key).or_insert(idx);
                            type_index.insert(full_key, idx);
                        }
                    }
                    Statement::CreateSequence(s) => {
                        let (schema, name) = split_object_name(&s.name);
                        let short_key = normalize_object_key(None, &name);
                        let full_key = normalize_object_key(schema.as_deref(), &name);
                        if !sequence_index.contains_key(&full_key) {
                            // Promote only an exact inferred key; short-name fuzzing here
                            // could incorrectly bind sequences from different schemas.
                            let promoted = if schema.is_some() {
                                inferred_sequence_index.remove(&full_key)
                            } else {
                                inferred_sequence_index.remove(&short_key)
                            };
                            let idx = if let Some(idx) = promoted {
                                if let Node::Sequence {
                                    explicit, location, ..
                                } = &mut graph[idx]
                                {
                                    *explicit = true;
                                    *location = Some(SourceLocation {
                                        file: file_arc.clone(),
                                        line: info.start_line,
                                    });
                                }
                                idx
                            } else {
                                graph.add_node(Node::Sequence {
                                    schema: schema.as_ref().map(|s| s.to_lowercase()),
                                    name: name.to_lowercase(),
                                    explicit: true,
                                    location: Some(SourceLocation {
                                        file: file_arc.clone(),
                                        line: info.start_line,
                                    }),
                                })
                            };
                            sequence_index.entry(short_key).or_insert(idx);
                            sequence_index.insert(full_key, idx);
                        }
                    }
                    Statement::CreateIndex(i) => {
                        let idx_name = i
                            .name
                            .as_ref()
                            .map(|n| n.last().cloned().unwrap_or_default().to_string());
                        let (table_schema, table_name) = split_object_name(&i.table);
                        let index_columns: Vec<String> = i
                            .columns
                            .iter()
                            .filter_map(|c| {
                                c.name.clone().or_else(|| {
                                    c.expr.as_ref().map(crate::graph::format::format_expr)
                                })
                            })
                            .collect();
                        let where_clause = i
                            .where_clause
                            .as_ref()
                            .map(crate::graph::format::format_expr);
                        let index_node = Node::Index {
                            name: idx_name,
                            table_schema: table_schema.clone(),
                            table_name: table_name.clone(),
                            unique: i.unique,
                            global: false,
                            index_method: i.using_method.clone(),
                            columns: index_columns,
                            tablespace: i.tablespace.clone(),
                            where_clause,
                            constraint: None,
                            location: SourceLocation {
                                file: file_arc.clone(),
                                line: info.start_line,
                            },
                        };
                        let idx = graph.add_node(index_node);
                        let table_key = normalize_table_key(table_schema.as_deref(), &table_name);
                        let table_idx =
                            *table_index.entry(table_key.clone()).or_insert_with(|| {
                                let node = Node::Table {
                                    schema: table_schema.clone(),
                                    name: table_name.clone(),
                                    explicit: false,
                                    system: is_system(table_schema.as_deref(), &table_name),
                                    location: None,
                                    columns: Box::new(vec![]),
                                    partition_by: None,
                                    distribute_by: None,
                                    tablespace: None,
                                    temporary: false,
                                    unlogged: false,
                                    ddl_source: None,
                                };
                                graph.add_node(node)
                            });
                        graph.add_edge(
                            idx,
                            table_idx,
                            Edge::IndexesTable {
                                location: SourceLocation {
                                    file: file_arc.clone(),
                                    line: info.start_line,
                                },
                            },
                        );
                    }
                    Statement::CreateGlobalIndex(gi) => {
                        let idx_name = gi
                            .name
                            .as_ref()
                            .map(|n| n.last().cloned().unwrap_or_default().to_string());
                        let (table_schema, table_name) = split_object_name(&gi.table);
                        let index_columns: Vec<String> =
                            gi.columns.iter().map(|c| c.name.clone()).collect();
                        let where_clause = gi
                            .where_clause
                            .as_ref()
                            .map(crate::graph::format::format_expr);
                        let index_node = Node::Index {
                            name: idx_name,
                            table_schema: table_schema.clone(),
                            table_name: table_name.clone(),
                            unique: gi.unique,
                            global: true,
                            index_method: gi.using_method.clone(),
                            columns: index_columns,
                            tablespace: gi.tablespace.clone(),
                            where_clause,
                            constraint: None,
                            location: SourceLocation {
                                file: file_arc.clone(),
                                line: info.start_line,
                            },
                        };
                        let idx = graph.add_node(index_node);
                        let table_key = normalize_table_key(table_schema.as_deref(), &table_name);
                        let table_idx =
                            *table_index.entry(table_key.clone()).or_insert_with(|| {
                                let node = Node::Table {
                                    schema: table_schema.clone(),
                                    name: table_name.clone(),
                                    explicit: false,
                                    system: is_system(table_schema.as_deref(), &table_name),
                                    location: None,
                                    columns: Box::new(vec![]),
                                    partition_by: None,
                                    distribute_by: None,
                                    tablespace: None,
                                    temporary: false,
                                    unlogged: false,
                                    ddl_source: None,
                                };
                                graph.add_node(node)
                            });
                        graph.add_edge(
                            idx,
                            table_idx,
                            Edge::IndexesTable {
                                location: SourceLocation {
                                    file: file_arc.clone(),
                                    line: info.start_line,
                                },
                            },
                        );
                    }
                    Statement::AlterTable(alt) => {
                        let (table_schema, table_name) = split_object_name(&alt.name);
                        let table_key = normalize_table_key(table_schema.as_deref(), &table_name);
                        let table_idx =
                            *table_index.entry(table_key.clone()).or_insert_with(|| {
                                let node = Node::Table {
                                    schema: table_schema.clone(),
                                    name: table_name.clone(),
                                    explicit: false,
                                    system: is_system(table_schema.as_deref(), &table_name),
                                    location: None,
                                    columns: Box::new(vec![]),
                                    partition_by: None,
                                    distribute_by: None,
                                    tablespace: None,
                                    temporary: false,
                                    unlogged: false,
                                    ddl_source: None,
                                };
                                graph.add_node(node)
                            });

                        for action in &alt.actions {
                            if let AlterTableAction::AddConstraint { name, constraint } = action {
                                match constraint {
                                    TableConstraint::PrimaryKey {
                                        columns,
                                        using_index,
                                    } => {
                                        let index_name = name
                                            .clone()
                                            .or_else(|| using_index.clone())
                                            .unwrap_or_else(|| format!("{}_pkey", table_name));
                                        let index_node = Node::Index {
                                            name: Some(index_name),
                                            table_schema: table_schema.clone(),
                                            table_name: table_name.clone(),
                                            unique: true,
                                            global: false,
                                            index_method: Some("btree".to_string()),
                                            columns: columns.clone(),
                                            tablespace: None,
                                            where_clause: None,
                                            constraint: Some(IndexConstraint::PrimaryKey),
                                            location: SourceLocation {
                                                file: file_arc.clone(),
                                                line: info.start_line,
                                            },
                                        };
                                        let idx = graph.add_node(index_node);
                                        graph.add_edge(
                                            idx,
                                            table_idx,
                                            Edge::IndexesTable {
                                                location: SourceLocation {
                                                    file: file_arc.clone(),
                                                    line: info.start_line,
                                                },
                                            },
                                        );

                                        if let Node::Table {
                                            columns: ref mut tbl_cols,
                                            ..
                                        } = &mut graph[table_idx]
                                        {
                                            for col in tbl_cols.iter_mut() {
                                                if columns.contains(&col.name) {
                                                    col.is_primary_key = true;
                                                }
                                            }
                                        }
                                    }
                                    TableConstraint::Unique {
                                        columns,
                                        using_index,
                                        ..
                                    } => {
                                        let index_name = name
                                            .clone()
                                            .or_else(|| using_index.clone())
                                            .unwrap_or_else(|| {
                                                format!(
                                                    "{}_unique_{}",
                                                    table_name,
                                                    columns.join("_")
                                                )
                                            });
                                        let index_node = Node::Index {
                                            name: Some(index_name),
                                            table_schema: table_schema.clone(),
                                            table_name: table_name.clone(),
                                            unique: true,
                                            global: false,
                                            index_method: Some("btree".to_string()),
                                            columns: columns.clone(),
                                            tablespace: None,
                                            where_clause: None,
                                            constraint: Some(IndexConstraint::Unique),
                                            location: SourceLocation {
                                                file: file_arc.clone(),
                                                line: info.start_line,
                                            },
                                        };
                                        let idx = graph.add_node(index_node);
                                        graph.add_edge(
                                            idx,
                                            table_idx,
                                            Edge::IndexesTable {
                                                location: SourceLocation {
                                                    file: file_arc.clone(),
                                                    line: info.start_line,
                                                },
                                            },
                                        );
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    Statement::CreateTable(t) => {
                        let (schema, name) = split_object_name(&t.name);

                        let columns: Vec<ColumnSummary> = t
                            .columns
                            .iter()
                            .map(|c| {
                                let is_pk = c
                                    .constraints
                                    .iter()
                                    .any(|cc| matches!(cc, ColumnConstraint::PrimaryKey));
                                let nullable = !c
                                    .constraints
                                    .iter()
                                    .any(|cc| matches!(cc, ColumnConstraint::NotNull));
                                let default_value = c.constraints.iter().find_map(|cc| {
                                    if let ColumnConstraint::Default(expr) = cc {
                                        Some(crate::graph::format::format_expr(expr))
                                    } else {
                                        None
                                    }
                                });
                                ColumnSummary {
                                    name: c.name.clone(),
                                    data_type: crate::graph::format::format_data_type(&c.data_type),
                                    nullable,
                                    is_primary_key: is_pk,
                                    default_value,
                                    comment: c.comment.clone(),
                                }
                            })
                            .collect();

                        let partition_by = t.partition_by.as_ref().map(|p| match p {
                            ogsql_parser::ast::PartitionClause::Range {
                                columns,
                                partitions,
                                ..
                            } => PartitionInfo::Range {
                                columns: columns.iter().map(|c| c.join(".")).collect(),
                                partitions: partitions.iter().map(|pd| pd.name.clone()).collect(),
                            },
                            ogsql_parser::ast::PartitionClause::List {
                                columns,
                                partitions,
                                ..
                            } => PartitionInfo::List {
                                columns: columns.iter().map(|c| c.join(".")).collect(),
                                partitions: partitions.iter().map(|pd| pd.name.clone()).collect(),
                            },
                            ogsql_parser::ast::PartitionClause::Hash {
                                columns,
                                partitions_count,
                                ..
                            } => PartitionInfo::Hash {
                                columns: columns.iter().map(|c| c.join(".")).collect(),
                                partitions_count: *partitions_count,
                            },
                        });

                        let distribute_by = t.distribute_by.as_ref().map(|d| match d {
                            ogsql_parser::ast::DistributeClause::Hash { columns } => {
                                DistributeInfo::Hash {
                                    columns: columns.clone(),
                                }
                            }
                            ogsql_parser::ast::DistributeClause::Replication => {
                                DistributeInfo::Replication
                            }
                            ogsql_parser::ast::DistributeClause::RoundRobin { columns } => {
                                DistributeInfo::RoundRobin {
                                    columns: columns.clone(),
                                }
                            }
                            ogsql_parser::ast::DistributeClause::Modulo { columns } => {
                                DistributeInfo::Modulo {
                                    columns: columns.clone(),
                                }
                            }
                        });

                        let table_node = Node::Table {
                            schema: schema.clone(),
                            name: name.clone(),
                            explicit: true,
                            system: is_system(schema.as_deref(), &name),
                            location: Some(SourceLocation {
                                file: file_arc.clone(),
                                line: info.start_line,
                            }),
                            columns: Box::new(columns),
                            partition_by: partition_by.map(Box::new),
                            distribute_by: distribute_by.map(Box::new),
                            tablespace: t.tablespace.clone(),
                            temporary: t.temporary,
                            unlogged: t.unlogged,
                            ddl_source: None,
                        };

                        let key = normalize_table_key(schema.as_deref(), &name);
                        let idx = *table_index
                            .entry(key.clone())
                            .or_insert_with(|| graph.add_node(table_node));

                        // If the node already existed (implicit), replace its data
                        if let Node::Table {
                            location,
                            explicit,
                            system,
                            columns,
                            partition_by,
                            distribute_by,
                            tablespace,
                            temporary,
                            unlogged,
                            ..
                        } = &mut graph[idx]
                        {
                            *explicit = true;
                            *system = is_system(schema.as_deref(), &name);
                            *location = Some(SourceLocation {
                                file: file_arc.clone(),
                                line: info.start_line,
                            });
                            let new_cols: Vec<ColumnSummary> = t
                                .columns
                                .iter()
                                .map(|c| {
                                    let mut nullable = true;
                                    let mut is_pk = false;
                                    let mut default_value = None;
                                    for constraint in &c.constraints {
                                        match constraint {
                                            ColumnConstraint::NotNull => nullable = false,
                                            ColumnConstraint::PrimaryKey => is_pk = true,
                                            ColumnConstraint::Default(expr) => {
                                                default_value =
                                                    Some(crate::graph::format::format_expr(expr))
                                            }
                                            _ => {}
                                        }
                                    }
                                    ColumnSummary {
                                        name: c.name.clone(),
                                        data_type: crate::graph::format::format_data_type(
                                            &c.data_type,
                                        ),
                                        nullable,
                                        is_primary_key: is_pk,
                                        default_value,
                                        comment: c.comment.clone(),
                                    }
                                })
                                .collect();
                            if columns.is_empty() {
                                **columns = new_cols;
                            }
                            if partition_by.is_none() && t.partition_by.is_some() {
                                *partition_by = t.partition_by.as_ref().map(|p| {
                                    Box::new(match p {
                                        ogsql_parser::ast::PartitionClause::Range {
                                            columns,
                                            partitions,
                                            ..
                                        } => PartitionInfo::Range {
                                            columns: columns.iter().map(|c| c.join(".")).collect(),
                                            partitions: partitions
                                                .iter()
                                                .map(|pd| pd.name.clone())
                                                .collect(),
                                        },
                                        ogsql_parser::ast::PartitionClause::List {
                                            columns,
                                            partitions,
                                            ..
                                        } => PartitionInfo::List {
                                            columns: columns.iter().map(|c| c.join(".")).collect(),
                                            partitions: partitions
                                                .iter()
                                                .map(|pd| pd.name.clone())
                                                .collect(),
                                        },
                                        ogsql_parser::ast::PartitionClause::Hash {
                                            columns,
                                            partitions_count,
                                            ..
                                        } => PartitionInfo::Hash {
                                            columns: columns.iter().map(|c| c.join(".")).collect(),
                                            partitions_count: *partitions_count,
                                        },
                                    })
                                });
                            }
                            if distribute_by.is_none() && t.distribute_by.is_some() {
                                *distribute_by = t.distribute_by.as_ref().map(|d| {
                                    Box::new(match d {
                                        ogsql_parser::ast::DistributeClause::Hash { columns } => {
                                            DistributeInfo::Hash {
                                                columns: columns.clone(),
                                            }
                                        }
                                        ogsql_parser::ast::DistributeClause::Replication => {
                                            DistributeInfo::Replication
                                        }
                                        ogsql_parser::ast::DistributeClause::RoundRobin {
                                            columns,
                                        } => DistributeInfo::RoundRobin {
                                            columns: columns.clone(),
                                        },
                                        ogsql_parser::ast::DistributeClause::Modulo { columns } => {
                                            DistributeInfo::Modulo {
                                                columns: columns.clone(),
                                            }
                                        }
                                    })
                                });
                            }
                            if tablespace.is_none() {
                                *tablespace = t.tablespace.clone();
                            }
                            *temporary = t.temporary;
                            *unlogged = t.unlogged;
                        }

                        for constraint in &t.constraints {
                            match constraint {
                                TableConstraint::PrimaryKey {
                                    columns,
                                    using_index,
                                } => {
                                    let index_name = using_index.clone().unwrap_or_else(|| {
                                        format!("{}_{}_pkey", name, columns.join("_"))
                                    });
                                    let idx_node = Node::Index {
                                        name: Some(index_name),
                                        table_schema: schema.clone(),
                                        table_name: name.clone(),
                                        unique: true,
                                        global: false,
                                        index_method: Some("btree".to_string()),
                                        columns: columns.clone(),
                                        tablespace: None,
                                        where_clause: None,
                                        constraint: Some(IndexConstraint::PrimaryKey),
                                        location: SourceLocation {
                                            file: file_arc.clone(),
                                            line: info.start_line,
                                        },
                                    };
                                    let new_idx = graph.add_node(idx_node);
                                    graph.add_edge(
                                        new_idx,
                                        idx,
                                        Edge::IndexesTable {
                                            location: SourceLocation {
                                                file: file_arc.clone(),
                                                line: info.start_line,
                                            },
                                        },
                                    );
                                    if let Node::Table {
                                        columns: ref mut tbl_cols,
                                        ..
                                    } = &mut graph[idx]
                                    {
                                        for col in tbl_cols.iter_mut() {
                                            if columns.contains(&col.name) {
                                                col.is_primary_key = true;
                                            }
                                        }
                                    }
                                }
                                TableConstraint::Unique {
                                    columns,
                                    using_index,
                                    ..
                                } => {
                                    let index_name = using_index.clone().unwrap_or_else(|| {
                                        format!("{}_{}_unique", name, columns.join("_"))
                                    });
                                    let idx_node = Node::Index {
                                        name: Some(index_name),
                                        table_schema: schema.clone(),
                                        table_name: name.clone(),
                                        unique: true,
                                        global: false,
                                        index_method: Some("btree".to_string()),
                                        columns: columns.clone(),
                                        tablespace: None,
                                        where_clause: None,
                                        constraint: Some(IndexConstraint::Unique),
                                        location: SourceLocation {
                                            file: file_arc.clone(),
                                            line: info.start_line,
                                        },
                                    };
                                    let new_idx = graph.add_node(idx_node);
                                    graph.add_edge(
                                        new_idx,
                                        idx,
                                        Edge::IndexesTable {
                                            location: SourceLocation {
                                                file: file_arc.clone(),
                                                line: info.start_line,
                                            },
                                        },
                                    );
                                }
                                _ => {}
                            }
                        }

                        if schema.is_some() {
                            table_index.entry(name.to_lowercase()).or_insert(idx);
                        }
                    }
                    Statement::CreateMaterializedView(v) => {
                        let (schema, name) = split_object_name(&v.name);
                        let columns = extract_view_columns(&v.columns, &v.query.targets);
                        let ddl_source = Some(Box::new(info.sql_text.clone()));
                        let mview_node = Node::MaterializedView {
                            schema: schema.clone(),
                            name: name.clone(),
                            location: SourceLocation {
                                file: file_arc.clone(),
                                line: info.start_line,
                            },
                            columns: Box::new(columns),
                            ddl_source,
                        };
                        let mview_idx = graph.add_node(mview_node);

                        let mview_key = normalize_table_key(schema.as_deref(), &name);
                        table_index.entry(mview_key).or_insert(mview_idx);
                        if schema.is_some() {
                            table_index.entry(name.to_lowercase()).or_insert(mview_idx);
                        }

                        let mut extractor = crate::parser::TableAccessExtractor::new();
                        let wrapped = Statement::Select(ogsql_parser::ast::Spanned {
                            node: v.query.as_ref().clone(),
                            span: None,
                        });
                        walk_statement(&mut extractor, &wrapped);

                        let mut column_extractor = crate::parser::ColumnAccessExtractor::new();
                        column_extractor.extract_view_column_mappings(
                            &name,
                            &v.columns,
                            v.query.as_ref(),
                        );
                        let view_analysis = column_extractor.finish();
                        let view_column_analysis = if view_analysis.column_mappings.is_empty() {
                            None
                        } else {
                            Some(Box::new(crate::parser::ColumnAnalysis {
                                column_mappings: view_analysis.column_mappings,
                                ..Default::default()
                            }))
                        };

                        for access in &extractor.accesses {
                            let key = normalize_table_key(access.schema.as_deref(), &access.name);
                            let table_idx = *table_index.entry(key.clone()).or_insert_with(|| {
                                let node = Node::Table {
                                    schema: access.schema.clone(),
                                    name: access.name.clone(),
                                    explicit: false,
                                    system: is_system(access.schema.as_deref(), &access.name),
                                    location: None,
                                    columns: Box::new(vec![]),
                                    partition_by: None,
                                    distribute_by: None,
                                    tablespace: None,
                                    temporary: false,
                                    unlogged: false,
                                    ddl_source: None,
                                };
                                graph.add_node(node)
                            });
                            if access.schema.is_some() {
                                table_index
                                    .entry(access.name.to_lowercase())
                                    .or_insert(table_idx);
                            }
                            graph.add_edge(
                                mview_idx,
                                table_idx,
                                Edge::DependsOn {
                                    location: SourceLocation {
                                        file: file_arc.clone(),
                                        line: info.start_line,
                                    },
                                    column_analysis: view_column_analysis.clone().into(),
                                },
                            );
                        }
                    }
                    Statement::CreateSynonym(s) => {
                        let (schema, name) = split_object_name(&s.name);
                        let (target_schema, target_name) = split_object_name(&s.target);
                        let syn_node = Node::Synonym {
                            schema: schema.clone(),
                            name: name.clone(),
                            target_schema: target_schema.clone(),
                            target_name: target_name.clone(),
                            location: SourceLocation {
                                file: file_arc.clone(),
                                line: info.start_line,
                            },
                        };
                        let syn_idx = graph.add_node(syn_node);

                        let target_key =
                            normalize_table_key(target_schema.as_deref(), &target_name);
                        let target_idx = proc_index
                            .get(
                                &RoutineId::from_qualified_name(
                                    &target_key,
                                    RoutineKind::Procedure,
                                )
                                .normalized(),
                            )
                            .copied()
                            .or_else(|| {
                                proc_index
                                    .get(
                                        &RoutineId::from_qualified_name(
                                            &target_key,
                                            RoutineKind::Function,
                                        )
                                        .normalized(),
                                    )
                                    .copied()
                            })
                            .or_else(|| table_index.get(&target_key).copied())
                            .or_else(|| type_index.get(&target_key).copied())
                            .or_else(|| sequence_index.get(&target_key).copied())
                            .unwrap_or_else(|| {
                                let snippet = crate::parser::snippet::read_snippet(
                                    &file.path,
                                    info.start_line,
                                    1,
                                );
                                let (syn_schema, syn_name) = target_key
                                    .rsplit_once('.')
                                    .map(|(s, n)| (Some(s), n))
                                    .unwrap_or((None, target_key.as_str()));
                                let suffix = unresolved_creation_suffix(
                                    Some((syn_schema, None, syn_name)),
                                    snippet.as_deref(),
                                );
                                crate::parse_log::warn(
                                    &format!("{}:{}", file.path.to_string_lossy(), info.start_line),
                                    &format!(
                                        "unresolved: synonym '{}.{}' target '{}' not found{}",
                                        schema.as_deref().unwrap_or(""),
                                        name,
                                        target_key,
                                        suffix
                                    ),
                                );
                                let unresolved = Node::Unresolved {
                                    raw_expr: Box::new(target_key.clone()),
                                    context: Box::new(format!(
                                        "synonym:{}.{}",
                                        schema.as_deref().unwrap_or(""),
                                        name
                                    )),
                                };
                                graph.add_node(unresolved)
                            });
                        graph.add_edge(
                            syn_idx,
                            target_idx,
                            Edge::AliasesObject {
                                location: SourceLocation {
                                    file: file_arc.clone(),
                                    line: info.start_line,
                                },
                            },
                        );
                    }
                    Statement::CreateEvent(e) => {
                        let event_node = Node::Event {
                            name: e.name.clone(),
                            location: SourceLocation {
                                file: file_arc.clone(),
                                line: info.start_line,
                            },
                        };
                        graph.add_node(event_node);
                    }
                    Statement::Comment(comment_stmt)
                        if comment_stmt.object_type.eq_ignore_ascii_case("COLUMN") =>
                    {
                        let (schema, table, col_name) = split_comment_col_name(&comment_stmt.name);
                        let table_key = normalize_table_key(schema.as_deref(), &table);
                        deferred_column_comments.push(DeferredColumnComment {
                            table_key,
                            col_name,
                            comment: comment_stmt.comment.clone(),
                        });
                    }
                    _ => {}
                }
            }

            if !has_body {
                continue;
            }

            for (pkg_name, routine_name, kind) in &spec_decls {
                let found_in_body = body_impls
                    .iter()
                    .any(|(pn, rn)| pn == pkg_name && rn == routine_name);
                if !found_in_body {
                    let routine_id = RoutineId {
                        schema: None,
                        package: Some(pkg_name.clone()),
                        name: routine_name.clone(),
                        kind: *kind,
                    };
                    let norm_id = routine_id.normalized();
                    let needs_insert = proc_index
                        .get(&norm_id)
                        .is_none_or(|&idx| matches!(graph[idx], Node::Unresolved { .. }));
                    if needs_insert {
                        let file_str = file.path.to_string_lossy().to_string();
                        crate::parse_log::warn(
                            &file_str,
                            &format!(
                                "package '{}' spec declares '{}' but body implementation could not be parsed (partial node)",
                                pkg_name, routine_name
                            ),
                        );
                        let node = match kind {
                            RoutineKind::Procedure => Node::Procedure {
                                id: norm_id.clone(),
                                location: SourceLocation {
                                    file: file_arc.clone(),
                                    line: 0,
                                },
                                partial: true,
                                body_sql: crate::graph::BodySqlSlot::default(),
                            },
                            RoutineKind::Function => Node::Function {
                                id: norm_id.clone(),
                                location: SourceLocation {
                                    file: file_arc.clone(),
                                    line: 0,
                                },
                                partial: true,
                                body_sql: crate::graph::BodySqlSlot::default(),
                            },
                        };
                        let idx = graph.add_node(node);
                        proc_index.insert(norm_id, idx);

                        if let Some(&pkg_idx) = package_index.get(pkg_name) {
                            graph.add_edge(pkg_idx, idx, Edge::ContainsRoutine);
                        }
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn create_package_nodes(
        pkg_name: &ogsql_parser::ast::ObjectName,
        pkg_items: &[PackageItem],
        is_spec: bool,
        start_line: usize,
        file_path: &Arc<PathBuf>,
        graph: &mut CodeGraph,
        proc_index: &mut HashMap<RoutineId, petgraph::graph::NodeIndex>,
        package_index: &mut HashMap<String, petgraph::graph::NodeIndex>,
    ) {
        let pkg_name_part = pkg_name.last().cloned().unwrap_or_default().to_lowercase();
        let schema_part: Option<String> = if pkg_name.len() > 1 {
            Some(
                pkg_name[..pkg_name.len() - 1]
                    .iter()
                    .map(|i| i.to_string().to_lowercase())
                    .collect::<Vec<_>>()
                    .join("."),
            )
        } else {
            None
        };
        let qualified = match &schema_part {
            Some(ref s) => format!("{}.{}", s, pkg_name_part),
            None => pkg_name_part.clone(),
        };

        let pkg_idx = if is_spec {
            match package_index.get(&qualified) {
                Some(&idx) => {
                    if let Node::Package { location, .. } = &mut graph[idx] {
                        *location = SourceLocation {
                            file: file_path.clone(),
                            line: start_line,
                        };
                    }
                    idx
                }
                None => {
                    let idx = graph.add_node(Node::Package {
                        schema: schema_part.clone(),
                        name: pkg_name_part.clone(),
                        location: SourceLocation {
                            file: file_path.clone(),
                            line: start_line,
                        },
                    });
                    package_index.insert(qualified, idx);
                    idx
                }
            }
        } else {
            *package_index.entry(qualified).or_insert_with(|| {
                graph.add_node(Node::Package {
                    schema: schema_part.clone(),
                    name: pkg_name_part.clone(),
                    location: SourceLocation {
                        file: file_path.clone(),
                        line: start_line,
                    },
                })
            })
        };

        for item in pkg_items {
            let (proc_name, block, kind) = match item {
                PackageItem::Procedure(p) => (p.name.join("."), &p.block, RoutineKind::Procedure),
                PackageItem::Function(f) => (f.name.join("."), &f.block, RoutineKind::Function),
                PackageItem::Raw(_)
                | PackageItem::Variable(_)
                | PackageItem::Type(_)
                | PackageItem::Cursor(_) => continue,
            };
            let Some(_block) = block else {
                continue;
            };
            let body_sql: BodySqlSlot = block
                .as_ref()
                .map(|b| {
                    crate::parser::extract_body_sql(b)
                        .into_iter()
                        .map(|sql| crate::graph::ProcedureBodySql {
                            sql_text: sql.sql_text,
                            kind: sql.kind,
                            line: sql.line,
                        })
                        .collect::<Vec<crate::graph::ProcedureBodySql>>()
                })
                .unwrap_or_default()
                .into();
            let proc_id = RoutineId {
                schema: schema_part.clone(),
                package: Some(pkg_name_part.clone()),
                name: proc_name,
                kind,
            };
            let norm_id = proc_id.normalized();
            let proc_idx =
                Self::upsert_routine_node(graph, proc_index, norm_id.clone(), || match kind {
                    RoutineKind::Procedure => Node::Procedure {
                        id: norm_id,
                        location: SourceLocation {
                            file: file_path.clone(),
                            line: start_line,
                        },
                        partial: false,
                        body_sql,
                    },
                    RoutineKind::Function => Node::Function {
                        id: norm_id,
                        location: SourceLocation {
                            file: file_path.clone(),
                            line: start_line,
                        },
                        partial: false,
                        body_sql,
                    },
                });
            graph.add_edge(pkg_idx, proc_idx, Edge::ContainsRoutine);
        }
    }

    fn upsert_routine_node(
        graph: &mut CodeGraph,
        proc_index: &mut HashMap<RoutineId, petgraph::graph::NodeIndex>,
        id: RoutineId,
        make_node: impl FnOnce() -> Node,
    ) -> petgraph::graph::NodeIndex {
        if let Some(&existing) = proc_index.get(&id) {
            if !matches!(graph[existing], Node::Unresolved { .. }) {
                return existing;
            }
        }
        let idx = graph.add_node(make_node());
        proc_index.insert(id, idx);
        idx
    }

    // ── Pass 2: Create all SQL edges + table access ─────────────
    // Merged from: collect_call_edges + collect_table_access (2 loops → 1 loop)

    fn create_sql_edges(
        files: &[ParsedFile],
        graph: &mut CodeGraph,
        proc_index: &mut HashMap<RoutineId, petgraph::graph::NodeIndex>,
        table_index: &mut HashMap<String, petgraph::graph::NodeIndex>,
        type_index: &HashMap<String, petgraph::graph::NodeIndex>,
        builtin_index: &mut HashMap<String, petgraph::graph::NodeIndex>,
    ) {
        let mut all_edges = Vec::new();

        let known_types: HashSet<String> = type_index.keys().cloned().collect();

        let spec_items_by_pkg = build_spec_items_index(files);

        for file in files {
            let file_sw = std::time::Instant::now();
            let file_arc: Arc<PathBuf> = Arc::new(file.path.clone());
            for info in &file.statements {
                let mut extractor = CallExtractor::new(file_arc.clone(), known_types.clone());
                match &info.statement {
                    Statement::CreatePackage(pkg) => {
                        Self::collect_package_call_edges(
                            &pkg.name,
                            &pkg.items,
                            &[],
                            &mut extractor,
                        );
                    }
                    Statement::CreatePackageBody(pkg) => {
                        let inherited: &[PackageItem] = spec_items_by_pkg
                            .get(&pkg_qualified_key(&pkg.name))
                            .copied()
                            .unwrap_or(&[]);
                        Self::collect_package_call_edges(
                            &pkg.name,
                            &pkg.items,
                            inherited,
                            &mut extractor,
                        );
                    }
                    _ => {
                        walk_statement(&mut extractor, &info.statement);
                    }
                }
                all_edges.extend(extractor.edges);

                match &info.statement {
                    Statement::CreateProcedure(p) => {
                        let proc_id = RoutineId::from_object_name(&p.name, RoutineKind::Procedure);
                        if let Some(&proc_idx) = proc_index.get(&proc_id.normalized()) {
                            let (infos, cursor_ctx) =
                                Self::procedure_body_infos_with_fallback(p.block.as_ref(), info);
                            Self::collect_table_access_from_statements(
                                &infos,
                                &file_arc,
                                proc_idx,
                                proc_id.schema.as_deref(),
                                graph,
                                table_index,
                                cursor_ctx,
                            );
                        }
                    }
                    Statement::CreateFunction(f) => {
                        let proc_id = RoutineId::from_object_name(&f.name, RoutineKind::Function);
                        if let Some(&proc_idx) = proc_index.get(&proc_id.normalized()) {
                            let (infos, cursor_ctx) =
                                Self::procedure_body_infos_with_fallback(f.block.as_ref(), info);
                            Self::collect_table_access_from_statements(
                                &infos,
                                &file_arc,
                                proc_idx,
                                proc_id.schema.as_deref(),
                                graph,
                                table_index,
                                cursor_ctx,
                            );
                        }
                    }
                    Statement::CreatePackage(pkg) => {
                        Self::add_package_table_access(
                            &pkg.name,
                            &pkg.items,
                            info,
                            &file_arc,
                            proc_index,
                            graph,
                            table_index,
                        );
                    }
                    Statement::CreatePackageBody(pkg) => {
                        Self::add_package_table_access(
                            &pkg.name,
                            &pkg.items,
                            info,
                            &file_arc,
                            proc_index,
                            graph,
                            table_index,
                        );
                    }
                    _ => {}
                }
            }
            let extract_elapsed = file_sw.elapsed();
            if extract_elapsed > crate::parse_log::SLOW_FILE_THRESHOLD {
                crate::parse_log::warn(
                    &file.path.display().to_string(),
                    &format!(
                        "slow extract: call-edge + table-access extraction took {:.2}s ({} \
                         statements) — inspect for pathological EXECUTE IMMEDIATE / dynamic-SQL",
                        extract_elapsed.as_secs_f64(),
                        file.statements.len()
                    ),
                );
            }
        }

        Self::create_edges(&all_edges, graph, proc_index, builtin_index);
    }

    /// Dedup key for `AnchorsOn` edges within a single routine/package-variable
    /// scope: (lowercased object, lowercased column, kind, site). Signature anchors
    /// (`Param`/`ReturnType`) and variable/nested-type anchors are collected
    /// from different sources within the same routine and can collide on the
    /// same column (e.g. a `RETURN t.c%TYPE` clause and a `RESULT t.c%TYPE`
    /// local variable) — each distinct combination gets exactly one edge.
    fn anchor_dedup_key(a: &crate::parser::AnchorRef) -> AnchorDedupKey {
        (
            a.object.to_lowercase(),
            a.column.clone().map(|c| c.to_lowercase()),
            a.kind,
            a.site,
        )
    }

    /// Resolve a flat `%TYPE`/`%ROWTYPE` signature anchor to its target table (creating
    /// an inferred `Node::Table` if no DDL-backed table exists yet) and add an
    /// `AnchorsOn` edge from `proc_idx` to it (issue #158).
    fn add_anchor_edge(
        graph: &mut CodeGraph,
        proc_idx: petgraph::graph::NodeIndex,
        anchor: &crate::parser::AnchorRef,
        file: Arc<PathBuf>,
        line: usize,
        table_index: &mut HashMap<String, petgraph::graph::NodeIndex>,
    ) {
        let (schema, table) = match anchor.object.rsplit_once('.') {
            Some((s, t)) => (Some(s), t),
            None => (None, anchor.object.as_str()),
        };
        let key = normalize_table_key(schema, table);
        let table_idx = *table_index.entry(key).or_insert_with(|| {
            let node = Node::Table {
                schema: schema.map(str::to_string),
                name: table.to_string(),
                explicit: false,
                system: is_system(schema, table),
                location: None,
                columns: Box::new(vec![]),
                partition_by: None,
                distribute_by: None,
                tablespace: None,
                temporary: false,
                unlogged: false,
                ddl_source: None,
            };
            graph.add_node(node)
        });
        graph.add_edge(
            proc_idx,
            table_idx,
            Edge::AnchorsOn {
                kind: anchor.kind,
                column: anchor.column.clone(),
                site: anchor.site,
                location: SourceLocation { file, line },
            },
        );
    }

    /// Collect every `AnchorsOn` edge for a single routine: signature
    /// (`Param`/`ReturnType`) anchors from a flat type string, plus
    /// variable/nested-type anchors from walking `block` with a fresh
    /// `AnchorExtractor` (issue #158). `pkg_cursor_names` and
    /// `pkg_var_type_names` are empty for a top-level
    /// `CreateProcedure`/`CreateFunction`; a package member routine passes
    /// its package's cursor and variable/TYPE names so that `%ROWTYPE`/
    /// `%TYPE` anchored to any of them inside the body is guarded the same
    /// way a routine-local declaration would be — package-level
    /// declarations live outside the routine's own `PlBlock`, so the walker
    /// cannot see them without this injection. Shared across the three call
    /// sites: top-level procedure, top-level function, package member.
    #[allow(clippy::too_many_arguments)]
    fn collect_routine_anchor_edges(
        graph: &mut CodeGraph,
        proc_idx: petgraph::graph::NodeIndex,
        parameters: &[ogsql_parser::ast::RoutineParam],
        return_type: Option<&str>,
        block: Option<&ogsql_parser::ast::plpgsql::PlBlock>,
        pkg_cursor_names: &[String],
        pkg_var_type_names: &[String],
        file: Arc<PathBuf>,
        line: usize,
        table_index: &mut HashMap<String, petgraph::graph::NodeIndex>,
        anchor_seen: &mut HashSet<(petgraph::graph::NodeIndex, AnchorDedupKey)>,
    ) {
        // Signature (`Param`/`ReturnType`) anchors must be guarded the same
        // way the body-walk `AnchorExtractor` guards variable/nested-type
        // anchors: skip if the anchored object (lowercased, full string —
        // a schema-qualified `a.object` like `schema.table` never collides
        // with these bare names) matches a package cursor, a package
        // variable/TYPE, or another parameter's name. The *current*
        // parameter's own name is excluded from the "other param" check so
        // the Oracle self-naming idiom (`p(employees employees%ROWTYPE)`)
        // still anchors to the real table.
        let pkg_cursor_set: HashSet<String> = pkg_cursor_names.iter().cloned().collect();
        let pkg_var_type_set: HashSet<String> = pkg_var_type_names.iter().cloned().collect();
        let param_name_set: HashSet<String> =
            parameters.iter().map(|p| p.name.to_lowercase()).collect();

        for param in parameters {
            if let Some(a) = crate::parser::parse_anchor_from_type_string(
                &param.data_type,
                crate::parser::AnchorSite::Param,
            ) {
                let obj_lower = a.object.to_lowercase();
                let is_self = param.name.to_lowercase() == obj_lower;
                let guarded = pkg_cursor_set.contains(&obj_lower)
                    || pkg_var_type_set.contains(&obj_lower)
                    || (param_name_set.contains(&obj_lower) && !is_self);
                if guarded {
                    continue;
                }
                if anchor_seen.insert((proc_idx, Self::anchor_dedup_key(&a))) {
                    Self::add_anchor_edge(graph, proc_idx, &a, file.clone(), line, table_index);
                }
            }
        }
        if let Some(rt) = return_type {
            if let Some(a) = crate::parser::parse_anchor_from_type_string(
                rt,
                crate::parser::AnchorSite::ReturnType,
            ) {
                let obj_lower = a.object.to_lowercase();
                // No self-exclusion for RETURN — a routine has no "own
                // name" among its parameters, so any param-name match is
                // conservatively guarded.
                let guarded = pkg_cursor_set.contains(&obj_lower)
                    || pkg_var_type_set.contains(&obj_lower)
                    || param_name_set.contains(&obj_lower);
                if !guarded && anchor_seen.insert((proc_idx, Self::anchor_dedup_key(&a))) {
                    Self::add_anchor_edge(graph, proc_idx, &a, file.clone(), line, table_index);
                }
            }
        }

        let Some(block) = block else {
            return;
        };

        let mut anchor_extractor = AnchorExtractor::new();
        for cname in pkg_cursor_names {
            anchor_extractor.register_cursor_name(cname);
        }
        for vname in pkg_var_type_names {
            anchor_extractor.register_var_name(vname);
        }
        for param in parameters {
            anchor_extractor.register_var_name(&param.name);
        }
        walk_pl_block(&mut anchor_extractor, block);
        for a in &anchor_extractor.anchors {
            if anchor_seen.insert((proc_idx, Self::anchor_dedup_key(a))) {
                Self::add_anchor_edge(graph, proc_idx, a, file.clone(), line, table_index);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn create_object_ref_edges(
        files: &[ParsedFile],
        graph: &mut CodeGraph,
        proc_index: &HashMap<RoutineId, petgraph::graph::NodeIndex>,
        type_index: &HashMap<String, petgraph::graph::NodeIndex>,
        sequence_index: &HashMap<String, petgraph::graph::NodeIndex>,
        inferred_sequence_index: &mut HashMap<String, petgraph::graph::NodeIndex>,
        package_index: &HashMap<String, petgraph::graph::NodeIndex>,
        table_index: &mut HashMap<String, petgraph::graph::NodeIndex>,
    ) {
        let spec_items_by_pkg = build_spec_items_index(files);
        // A package's SPEC (`CreatePackage`) and BODY (`CreatePackageBody`)
        // are separate `Statement`s, each triggering its own
        // `collect_package_object_ref_edges` call for the same member
        // routines (same `RoutineId`/graph node). Keyed by package
        // qualified name so the dedup set spans *both* calls — a signature
        // anchor declared identically in the SPEC and the BODY collapses to
        // one edge; an anchor unique to only one side still survives.
        let mut pkg_anchor_seen: HashMap<
            String,
            HashSet<(petgraph::graph::NodeIndex, AnchorDedupKey)>,
        > = HashMap::new();

        let known_types: HashSet<String> = type_index.keys().cloned().collect();
        let mut extractor = TypeSequenceRefExtractor::new(known_types);

        for file in files {
            let file_arc: Arc<PathBuf> = Arc::new(file.path.clone());
            for info in &file.statements {
                extractor.reset();

                match &info.statement {
                    Statement::CreateProcedure(p) => {
                        let proc_id = RoutineId::from_object_name(&p.name, RoutineKind::Procedure);
                        extractor.current_context = proc_id.to_string();
                        if let Some(ref block) = p.block {
                            walk_pl_block(&mut extractor, block);
                        }
                        if let Some(&proc_idx) = proc_index.get(&proc_id.normalized()) {
                            for param in &p.parameters {
                                if let Some(&type_idx) =
                                    type_index.get(&param.data_type.to_lowercase())
                                {
                                    graph.add_edge(
                                        proc_idx,
                                        type_idx,
                                        Edge::ReferencesType {
                                            location: SourceLocation {
                                                file: file_arc.clone(),
                                                line: info.start_line,
                                            },
                                        },
                                    );
                                }
                            }
                            for type_ref in &extractor.type_refs {
                                if let Some(&type_idx) =
                                    type_index.get(&type_ref.type_name.to_lowercase())
                                {
                                    graph.add_edge(
                                        proc_idx,
                                        type_idx,
                                        Edge::ReferencesType {
                                            location: SourceLocation {
                                                file: file_arc.clone(),
                                                line: info.start_line,
                                            },
                                        },
                                    );
                                }
                            }
                            for seq_ref in &extractor.sequence_refs {
                                let seq_idx = Self::resolve_or_infer_sequence(
                                    &seq_ref.sequence_name,
                                    sequence_index,
                                    inferred_sequence_index,
                                    graph,
                                );
                                graph.add_edge(
                                    proc_idx,
                                    seq_idx,
                                    Edge::UsesSequence {
                                        location: SourceLocation {
                                            file: file_arc.clone(),
                                            line: info.start_line,
                                        },
                                    },
                                );
                            }
                            Self::collect_routine_anchor_edges(
                                graph,
                                proc_idx,
                                &p.parameters,
                                None,
                                p.block.as_ref(),
                                &[],
                                &[],
                                file_arc.clone(),
                                info.start_line,
                                table_index,
                                &mut HashSet::new(),
                            );
                        }
                    }
                    Statement::CreateFunction(f) => {
                        let proc_id = RoutineId::from_object_name(&f.name, RoutineKind::Function);
                        extractor.current_context = proc_id.to_string();
                        if let Some(ref block) = f.block {
                            walk_pl_block(&mut extractor, block);
                        }
                        if let Some(&proc_idx) = proc_index.get(&proc_id.normalized()) {
                            for param in &f.parameters {
                                if let Some(&type_idx) =
                                    type_index.get(&param.data_type.to_lowercase())
                                {
                                    graph.add_edge(
                                        proc_idx,
                                        type_idx,
                                        Edge::ReferencesType {
                                            location: SourceLocation {
                                                file: file_arc.clone(),
                                                line: info.start_line,
                                            },
                                        },
                                    );
                                }
                            }
                            if let Some(ref ret_type) = f.return_type {
                                if let Some(&type_idx) = type_index.get(&ret_type.to_lowercase()) {
                                    graph.add_edge(
                                        proc_idx,
                                        type_idx,
                                        Edge::ReferencesType {
                                            location: SourceLocation {
                                                file: file_arc.clone(),
                                                line: info.start_line,
                                            },
                                        },
                                    );
                                }
                            }
                            for type_ref in &extractor.type_refs {
                                if let Some(&type_idx) =
                                    type_index.get(&type_ref.type_name.to_lowercase())
                                {
                                    graph.add_edge(
                                        proc_idx,
                                        type_idx,
                                        Edge::ReferencesType {
                                            location: SourceLocation {
                                                file: file_arc.clone(),
                                                line: info.start_line,
                                            },
                                        },
                                    );
                                }
                            }
                            for seq_ref in &extractor.sequence_refs {
                                let seq_idx = Self::resolve_or_infer_sequence(
                                    &seq_ref.sequence_name,
                                    sequence_index,
                                    inferred_sequence_index,
                                    graph,
                                );
                                graph.add_edge(
                                    proc_idx,
                                    seq_idx,
                                    Edge::UsesSequence {
                                        location: SourceLocation {
                                            file: file_arc.clone(),
                                            line: info.start_line,
                                        },
                                    },
                                );
                            }
                            Self::collect_routine_anchor_edges(
                                graph,
                                proc_idx,
                                &f.parameters,
                                f.return_type.as_deref(),
                                f.block.as_ref(),
                                &[],
                                &[],
                                file_arc.clone(),
                                info.start_line,
                                table_index,
                                &mut HashSet::new(),
                            );
                        }
                    }
                    Statement::CreatePackage(pkg) => {
                        let anchor_seen = pkg_anchor_seen
                            .entry(pkg_qualified_key(&pkg.name))
                            .or_default();
                        Self::collect_package_object_ref_edges(
                            &pkg.name,
                            &pkg.items,
                            &[],
                            info,
                            &file_arc,
                            proc_index,
                            type_index,
                            sequence_index,
                            inferred_sequence_index,
                            package_index,
                            table_index,
                            graph,
                            anchor_seen,
                        );
                    }
                    Statement::CreatePackageBody(pkg) => {
                        let inherited: &[PackageItem] = spec_items_by_pkg
                            .get(&pkg_qualified_key(&pkg.name))
                            .copied()
                            .unwrap_or(&[]);
                        let anchor_seen = pkg_anchor_seen
                            .entry(pkg_qualified_key(&pkg.name))
                            .or_default();
                        Self::collect_package_object_ref_edges(
                            &pkg.name,
                            &pkg.items,
                            inherited,
                            info,
                            &file_arc,
                            proc_index,
                            type_index,
                            sequence_index,
                            inferred_sequence_index,
                            package_index,
                            table_index,
                            graph,
                            anchor_seen,
                        );
                    }
                    _ => {}
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_package_object_ref_edges(
        pkg_name: &ogsql_parser::ast::ObjectName,
        pkg_items: &[PackageItem],
        inherited_items: &[PackageItem],
        info: &ogsql_parser::StatementInfo,
        file_path: &Arc<PathBuf>,
        proc_index: &HashMap<RoutineId, petgraph::graph::NodeIndex>,
        type_index: &HashMap<String, petgraph::graph::NodeIndex>,
        sequence_index: &HashMap<String, petgraph::graph::NodeIndex>,
        inferred_sequence_index: &mut HashMap<String, petgraph::graph::NodeIndex>,
        package_index: &HashMap<String, petgraph::graph::NodeIndex>,
        table_index: &mut HashMap<String, petgraph::graph::NodeIndex>,
        graph: &mut CodeGraph,
        anchor_seen: &mut HashSet<(petgraph::graph::NodeIndex, AnchorDedupKey)>,
    ) {
        let pkg_name_part = pkg_name.last().cloned().unwrap_or_default().to_string();
        let schema_part: Option<String> = if pkg_name.len() > 1 {
            Some(pkg_name[..pkg_name.len() - 1].join("."))
        } else {
            None
        };
        let known_types: HashSet<String> = type_index.keys().cloned().collect();
        let mut extractor = TypeSequenceRefExtractor::new(known_types);

        // Package-level cursor names guard %ROWTYPE anchors for package-level
        // variables below, and are injected into every member routine's
        // AnchorExtractor so `rec pkg_cursor%ROWTYPE` inside a routine body
        // is guarded the same way a routine-local cursor would be (#158).
        // For a BODY, `inherited_items` carries the matching SPEC's public
        // Cursor/Variable/Type declarations.
        let pkg_cursor_names: Vec<String> = pkg_items
            .iter()
            .chain(inherited_items.iter())
            .filter_map(|item| match item {
                PackageItem::Cursor(c) => Some(c.name.to_lowercase()),
                _ => None,
            })
            .collect();

        // Package-level variable and TYPE names guard %TYPE anchors for
        // package-level variables below (a variable can shadow an earlier
        // sibling variable or a package-level TYPE, not just a cursor), and
        // are injected into every member routine's AnchorExtractor the same
        // way pkg_cursor_names is.
        let pkg_var_type_names: Vec<String> = pkg_items
            .iter()
            .chain(inherited_items.iter())
            .filter_map(|item| match item {
                PackageItem::Variable(v) => Some(v.name.to_lowercase()),
                PackageItem::Type(t) => Some(crate::parser::pl_type_decl_name(t).to_lowercase()),
                _ => None,
            })
            .collect();

        // Package-level item anchoring (Variable/Type below) uses an
        // incremental "declared earlier" set rather than the full
        // `pkg_var_type_names` above: a package-level declaration's own
        // name must never guard its own anchor (same insert-after-visit
        // principle as the extractor, applied to this loop's iteration
        // order), while a *later* sibling
        // referencing an *earlier* one is still guarded. Seeded from the
        // SPEC's inherited var/type names (already fully declared before
        // this BODY starts); cursor names stay on the full `pkg_cursor_names`
        // set above — cursor earlier-only ordering is a documented
        // non-goal.
        let mut declared_earlier: HashSet<String> = inherited_items
            .iter()
            .filter_map(|item| match item {
                PackageItem::Variable(v) => Some(v.name.to_lowercase()),
                PackageItem::Type(t) => Some(crate::parser::pl_type_decl_name(t).to_lowercase()),
                _ => None,
            })
            .collect();

        for item in pkg_items {
            if let PackageItem::Variable(v) = item {
                if let Some((object, column, kind)) =
                    crate::parser::anchor_from_pl_data_type(&v.data_type)
                {
                    let obj_lower = object.to_lowercase();
                    if !pkg_cursor_names.contains(&obj_lower)
                        && !declared_earlier.contains(&obj_lower)
                    {
                        let qualified = pkg_qualified_key(pkg_name);
                        if let Some(&pkg_idx) = package_index.get(&qualified) {
                            let anchor = crate::parser::AnchorRef {
                                object,
                                column,
                                kind,
                                site: crate::parser::AnchorSite::Variable,
                            };
                            Self::add_anchor_edge(
                                graph,
                                pkg_idx,
                                &anchor,
                                file_path.clone(),
                                info.start_line,
                                table_index,
                            );
                        }
                    }
                }
                declared_earlier.insert(v.name.to_lowercase());
                continue;
            }

            if let PackageItem::Type(t) = item {
                // Package-level nested TYPE declarations (`TABLE OF` /
                // `VARRAY OF` / `RECORD (...)`) anchor to the **package**
                // node, the same way a package-level Variable does (issue
                // #158 NestedType).
                for (object, column, kind) in crate::parser::anchor_targets_in_pl_type_decl(t) {
                    let obj_lower = object.to_lowercase();
                    if pkg_cursor_names.contains(&obj_lower)
                        || declared_earlier.contains(&obj_lower)
                    {
                        continue;
                    }
                    let qualified = pkg_qualified_key(pkg_name);
                    if let Some(&pkg_idx) = package_index.get(&qualified) {
                        let anchor = crate::parser::AnchorRef {
                            object,
                            column,
                            kind,
                            site: crate::parser::AnchorSite::NestedType,
                        };
                        Self::add_anchor_edge(
                            graph,
                            pkg_idx,
                            &anchor,
                            file_path.clone(),
                            info.start_line,
                            table_index,
                        );
                    }
                }
                declared_earlier.insert(crate::parser::pl_type_decl_name(t).to_lowercase());
                continue;
            }

            let (proc_name, parameters, return_type, block, kind) = match item {
                PackageItem::Procedure(p) => (
                    p.name.join("."),
                    p.parameters.as_slice(),
                    None,
                    &p.block,
                    RoutineKind::Procedure,
                ),
                PackageItem::Function(f) => (
                    f.name.join("."),
                    f.parameters.as_slice(),
                    f.return_type.as_ref(),
                    &f.block,
                    RoutineKind::Function,
                ),
                PackageItem::Raw(_)
                | PackageItem::Variable(_)
                | PackageItem::Type(_)
                | PackageItem::Cursor(_) => continue,
            };
            let proc_id = RoutineId {
                schema: schema_part.clone(),
                package: Some(pkg_name_part.clone()),
                name: proc_name,
                kind,
            };
            let Some(proc_idx) = proc_index.get(&proc_id.normalized()).copied() else {
                continue;
            };

            Self::collect_routine_anchor_edges(
                graph,
                proc_idx,
                parameters,
                return_type.map(|s| s.as_str()),
                block.as_ref(),
                &pkg_cursor_names,
                &pkg_var_type_names,
                file_path.clone(),
                info.start_line,
                table_index,
                anchor_seen,
            );

            let Some(ref block) = block else {
                continue;
            };

            extractor.reset();
            extractor.current_context = proc_id.to_string();
            walk_pl_block(&mut extractor, block);

            for type_ref in &extractor.type_refs {
                if let Some(&type_idx) = type_index.get(&type_ref.type_name.to_lowercase()) {
                    graph.add_edge(
                        proc_idx,
                        type_idx,
                        Edge::ReferencesType {
                            location: SourceLocation {
                                file: file_path.clone(),
                                line: info.start_line,
                            },
                        },
                    );
                }
            }
            for seq_ref in &extractor.sequence_refs {
                let seq_idx = Self::resolve_or_infer_sequence(
                    &seq_ref.sequence_name,
                    sequence_index,
                    inferred_sequence_index,
                    graph,
                );
                graph.add_edge(
                    proc_idx,
                    seq_idx,
                    Edge::UsesSequence {
                        location: SourceLocation {
                            file: file_path.clone(),
                            line: info.start_line,
                        },
                    },
                );
            }
        }
    }

    fn resolve_or_infer_sequence(
        sequence_name: &str,
        sequence_index: &HashMap<String, petgraph::graph::NodeIndex>,
        inferred_sequence_index: &mut HashMap<String, petgraph::graph::NodeIndex>,
        graph: &mut CodeGraph,
    ) -> petgraph::graph::NodeIndex {
        let normalized = sequence_name.to_lowercase();
        let (schema, name) = normalized
            .rsplit_once('.')
            .map_or((None, normalized.as_str()), |(schema, name)| {
                (Some(schema), name)
            });
        let full_key = normalize_object_key(schema, name);
        let short_key = normalize_object_key(None, name);

        // Schema-qualified references must not fall back to the short-name
        // alias: `hr.seq_id.nextval` is a different object from
        // `finance.seq_id` even though both share the short name `seq_id`.
        // Only unqualified references resolve through the short-name key
        // (which equals `full_key` when `schema` is `None`).
        let (lookup_key, insert_key) = if schema.is_some() {
            (full_key.clone(), full_key)
        } else {
            (short_key.clone(), short_key)
        };
        if let Some(&idx) = sequence_index
            .get(&lookup_key)
            .or_else(|| inferred_sequence_index.get(&lookup_key))
        {
            return idx;
        }

        let idx = graph.add_node(Node::Sequence {
            schema: schema.map(str::to_string),
            name: name.to_string(),
            explicit: false,
            location: None,
        });
        inferred_sequence_index.insert(insert_key, idx);
        idx
    }

    fn collect_package_call_edges(
        pkg_name: &ogsql_parser::ast::ObjectName,
        pkg_items: &[PackageItem],
        inherited_items: &[PackageItem],
        extractor: &mut CallExtractor,
    ) {
        let pkg_name_part = pkg_name.last().cloned().unwrap_or_default().to_string();
        let schema_part: Option<String> = if pkg_name.len() > 1 {
            Some(pkg_name[..pkg_name.len() - 1].join("."))
        } else {
            None
        };

        // Pre-pass: package-level Variable/Type names are visible to every
        // routine in the package. For a BODY, `inherited_items` carries the
        // matching SPEC's public Variable/Type declarations. Types are
        // registered once (sticky); variables must be re-injected per routine
        // because begin_routine_scope clears.
        let pkg_var_names: Vec<String> = pkg_items
            .iter()
            .chain(inherited_items.iter())
            .filter_map(|item| match item {
                PackageItem::Variable(v) => Some(v.name.to_lowercase()),
                _ => None,
            })
            .collect();
        for item in pkg_items.iter().chain(inherited_items.iter()) {
            if let PackageItem::Type(t) = item {
                extractor.register_type_name(crate::parser::pl_type_decl_name(t));
            }
        }

        for item in pkg_items {
            match item {
                PackageItem::Procedure(p) => {
                    if let Some(ref block) = p.block {
                        extractor.begin_routine_scope(&p.parameters);
                        extractor.extend_local_scope(pkg_var_names.iter().cloned());
                        extractor.current_procedure = Some(RoutineId {
                            schema: schema_part.clone(),
                            package: Some(pkg_name_part.clone()),
                            name: p.name.join("."),
                            kind: RoutineKind::Procedure,
                        });
                        walk_pl_block(extractor, block);
                    }
                }
                PackageItem::Function(f) => {
                    if let Some(ref block) = f.block {
                        extractor.begin_routine_scope(&f.parameters);
                        extractor.extend_local_scope(pkg_var_names.iter().cloned());
                        extractor.current_procedure = Some(RoutineId {
                            schema: schema_part.clone(),
                            package: Some(pkg_name_part.clone()),
                            name: f.name.join("."),
                            kind: RoutineKind::Function,
                        });
                        walk_pl_block(extractor, block);
                    }
                }
                PackageItem::Raw(_)
                | PackageItem::Variable(_)
                | PackageItem::Type(_)
                | PackageItem::Cursor(_) => {}
            }
        }
    }

    /// Find an existing `BuiltinFunction` node by lowercased name, or create a new one.
    ///
    /// Shared across the SQL-proc, XML-mapper, Java, and JSP paths so that the same
    /// builtin called from multiple sources collapses to a single node (dedup key:
    /// lowercased name, matching `NodeKey::BuiltinFunction`).
    fn find_or_create_builtin_node(
        graph: &mut CodeGraph,
        builtin_index: &mut HashMap<String, petgraph::graph::NodeIndex>,
        name: &str,
        meta: &ogsql_parser::ast::BuiltinFuncMeta,
        location: SourceLocation,
    ) -> petgraph::graph::NodeIndex {
        let name_lower = name.to_lowercase();
        let name_display = if name_lower != *name {
            format!("{} (raw={})", name_lower, name)
        } else {
            name_lower.clone()
        };
        let loc_file = location.file.display().to_string();
        let loc_line = location.line;
        if let Some(&idx) = builtin_index.get(&name_lower) {
            static REUSE_COUNTER: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            let n = REUSE_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            crate::parse_log::info(
                "builtin",
                &format!(
                    "[#{:<4} REUSE] {:>35} | domain={:>15} | {}:{}",
                    n, name_display, meta.domain, loc_file, loc_line,
                ),
            );
            return idx;
        }
        let idx = graph.add_node(Node::BuiltinFunction {
            name: name.to_string(),
            category: meta.category.clone(),
            domain: meta.domain.clone(),
            location,
        });
        builtin_index.insert(name_lower, idx);
        static CREATE_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = CREATE_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        crate::parse_log::info(
            "builtin",
            &format!(
                "[#{:<4} NEW  ] {:>35} | domain={:>15} category={:>12} | {}:{}",
                n, name_display, meta.domain, meta.category, loc_file, loc_line,
            ),
        );
        idx
    }

    fn create_edges(
        edges: &[CallEdge],
        graph: &mut CodeGraph,
        proc_index: &mut HashMap<RoutineId, petgraph::graph::NodeIndex>,
        builtin_index: &mut HashMap<String, petgraph::graph::NodeIndex>,
    ) {
        let pkg_member_lower: HashMap<(String, String), petgraph::graph::NodeIndex> = proc_index
            .iter()
            .filter_map(|(rid, &idx)| {
                rid.package
                    .as_ref()
                    .map(|pkg| ((pkg.to_lowercase(), rid.name.to_lowercase()), idx))
            })
            .collect();

        let mut seen: HashMap<(Option<String>, String), usize> = HashMap::new();

        for edge in edges {
            let caller_key = edge.caller.as_ref().map(|c| c.to_string());
            let callee_key = edge.callee_name.clone();
            let key = (caller_key.clone(), callee_key.clone());

            if seen.contains_key(&key) {
                continue;
            }
            seen.insert(key, edge.location.line);

            let caller_idx = edge.caller.as_ref().and_then(|id| {
                proc_index.get(&id.normalized()).copied().or_else(|| {
                    let alt_kind = match id.kind {
                        RoutineKind::Procedure => RoutineKind::Function,
                        RoutineKind::Function => RoutineKind::Procedure,
                    };
                    let alt_id = RoutineId {
                        schema: id.schema.clone(),
                        package: id.package.clone(),
                        name: id.name.clone(),
                        kind: alt_kind,
                    };
                    proc_index.get(&alt_id.normalized()).copied()
                })
            });

            // ── Built-in function: create/reuse BuiltinFunction node, connect with UsesBuiltinFunction ──
            if let Some(meta) = &edge.builtin_meta {
                let builtin_idx = Self::find_or_create_builtin_node(
                    graph,
                    builtin_index,
                    &edge.callee_name,
                    meta,
                    edge.location.clone(),
                );
                if let Some(caller_idx) = caller_idx {
                    graph.add_edge(
                        caller_idx,
                        builtin_idx,
                        Edge::UsesBuiltinFunction {
                            location: edge.location.clone(),
                        },
                    );
                }
                continue;
            }

            let callee_id =
                RoutineId::from_qualified_name(&edge.callee_name, RoutineKind::Procedure);
            let callee_idx = proc_index
                .get(&callee_id.normalized())
                .copied()
                .or_else(|| {
                    let func_id =
                        RoutineId::from_qualified_name(&edge.callee_name, RoutineKind::Function);
                    proc_index.get(&func_id.normalized()).copied()
                })
                .or_else(|| {
                    if callee_id.schema.is_some() && callee_id.package.is_none() {
                        let alt_id = RoutineId {
                            schema: None,
                            package: callee_id.schema.clone(),
                            name: callee_id.name.clone(),
                            kind: RoutineKind::Procedure,
                        };
                        proc_index.get(&alt_id.normalized()).copied()
                    } else {
                        None
                    }
                })
                .or_else(|| {
                    let name_lower = callee_id.name.to_lowercase();

                    if let Some(pkg) = &callee_id.package {
                        if let Some(&idx) =
                            pkg_member_lower.get(&(pkg.to_lowercase(), name_lower.clone()))
                        {
                            return Some(idx);
                        }
                    }

                    if let Some(schema) = &callee_id.schema {
                        let pkg_part = schema
                            .rsplit_once('.')
                            .map(|(_, pkg)| pkg)
                            .unwrap_or(schema);
                        if let Some(&idx) =
                            pkg_member_lower.get(&(pkg_part.to_lowercase(), name_lower))
                        {
                            return Some(idx);
                        }
                    }

                    None
                })
                .or_else(|| {
                    // Caller-context fallback: unqualified bare name → look up in caller's package.
                    // In PL/pgSQL, an unqualified call from within a package body first resolves
                    // to a member of the same package.
                    if callee_id.schema.is_none() && callee_id.package.is_none() {
                        if let Some(caller) = &edge.caller {
                            if let Some(pkg) = &caller.package {
                                let name_lower = callee_id.name.to_lowercase();
                                if let Some(&idx) =
                                    pkg_member_lower.get(&(pkg.to_lowercase(), name_lower))
                                {
                                    return Some(idx);
                                }
                            }
                        }
                    }
                    None
                });

            match (caller_idx, callee_idx) {
                (Some(from), Some(to)) => {
                    let scope = edge_call_scope(graph, from, to);
                    let g_edge = if edge.is_dynamic {
                        Edge::DynamicCall {
                            raw_expr: edge.callee_name.clone(),
                            location: edge.location.clone(),
                        }
                    } else {
                        Edge::DirectCall {
                            scope,
                            location: edge.location.clone(),
                        }
                    };
                    graph.add_edge(from, to, g_edge);
                }
                (Some(from), None) => {
                    let snippet = crate::parser::snippet::read_snippet(
                        edge.location.file.as_ref(),
                        edge.location.line,
                        1,
                    );
                    let suffix = unresolved_creation_suffix(
                        Some((
                            callee_id.schema.as_deref(),
                            callee_id.package.as_deref(),
                            &callee_id.name,
                        )),
                        snippet.as_deref(),
                    );
                    crate::parse_log::warn(
                        &format!(
                            "{}:{}",
                            edge.location.file.to_string_lossy(),
                            edge.location.line
                        ),
                        &format!(
                            "unresolved: call target '{}' (from {}:{}) not found in parsed files{}",
                            edge.callee_name,
                            edge.location
                                .file
                                .file_name()
                                .map(|f| f.to_string_lossy().to_string())
                                .unwrap_or_default(),
                            edge.location.line,
                            suffix
                        ),
                    );
                    let unresolved_node = Node::Unresolved {
                        raw_expr: Box::new(edge.callee_name.clone()),
                        context: Box::new(
                            edge.caller
                                .as_ref()
                                .map(|c| c.to_string())
                                .unwrap_or_default(),
                        ),
                    };
                    let to = graph.add_node(unresolved_node);
                    proc_index.insert(callee_id.normalized(), to);

                    let g_edge = if edge.is_dynamic {
                        Edge::DynamicCall {
                            raw_expr: edge.callee_name.clone(),
                            location: edge.location.clone(),
                        }
                    } else {
                        Edge::DirectCall {
                            scope: CallScope::External,
                            location: edge.location.clone(),
                        }
                    };
                    graph.add_edge(from, to, g_edge);
                }
                _ => {}
            }
        }
    }

    #[cfg(feature = "jsp")]
    pub(crate) fn add_ibatis_nodes_from_parsed(
        ibatis_files: &[crate::parser::ibatis_loader::IbatisParsedFile],
        graph: &mut CodeGraph,
        proc_index: &mut HashMap<RoutineId, petgraph::graph::NodeIndex>,
        mapper_index: &mut HashMap<String, petgraph::graph::NodeIndex>,
        table_index: &mut HashMap<String, petgraph::graph::NodeIndex>,
        builtin_index: &mut HashMap<String, petgraph::graph::NodeIndex>,
    ) {
        Self::add_ibatis_nodes_from_parsed_with_source_paths(
            ibatis_files,
            graph,
            proc_index,
            mapper_index,
            table_index,
            builtin_index,
            &[],
        )
    }

    /// Like `add_ibatis_nodes_from_parsed` but accepts `source_paths` to make stored paths relative.
    #[cfg(feature = "jsp")]
    pub(crate) fn add_ibatis_nodes_from_parsed_with_source_paths(
        ibatis_files: &[crate::parser::ibatis_loader::IbatisParsedFile],
        graph: &mut CodeGraph,
        proc_index: &mut HashMap<RoutineId, petgraph::graph::NodeIndex>,
        mapper_index: &mut HashMap<String, petgraph::graph::NodeIndex>,
        table_index: &mut HashMap<String, petgraph::graph::NodeIndex>,
        builtin_index: &mut HashMap<String, petgraph::graph::NodeIndex>,
        source_paths: &[PathBuf],
    ) {
        for ibatis_file in ibatis_files {
            let full_path =
                PathBuf::from(ibatis_file.result.file_path.as_deref().unwrap_or_default());
            let rel_path = source_paths
                .iter()
                .filter_map(|sp| full_path.strip_prefix(sp).ok())
                .next()
                .unwrap_or(&full_path);
            let xml_path = Arc::new(rel_path.to_path_buf());
            let namespace = &ibatis_file.result.namespace;

            for stmt in &ibatis_file.result.statements {
                let kind_label = crate::parser::ibatis_loader::statement_kind_label(&stmt.kind);
                let sql_text = {
                    let trimmed = stmt.flat_sql.trim();
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_string())
                    }
                };
                let mapper_key = format!("{}.{}", namespace, stmt.id);
                let node_idx = *mapper_index.entry(mapper_key.clone()).or_insert_with(|| {
                    let node = Node::MappedStatement {
                        namespace: namespace.clone(),
                        statement_id: stmt.id.clone(),
                        kind: kind_label.to_string(),
                        xml_file: (*xml_path).clone(),
                        line: stmt.line,
                        sql: sql_text,
                    };
                    graph.add_node(node)
                });

                if let Some((statements, _errors)) = &stmt.parse_result {
                    let calls = Self::extract_calls_from_statements(statements, &xml_path);
                    let mut seen_builtin: HashSet<String> = HashSet::new();
                    for call in calls {
                        if let Some(meta) = &call.builtin_meta {
                            if !seen_builtin.insert(call.callee_name.to_lowercase()) {
                                continue;
                            }
                            let builtin_idx = Self::find_or_create_builtin_node(
                                graph,
                                builtin_index,
                                &call.callee_name,
                                meta,
                                SourceLocation {
                                    file: xml_path.clone(),
                                    line: stmt.line,
                                },
                            );
                            graph.add_edge(
                                node_idx,
                                builtin_idx,
                                Edge::UsesBuiltinFunction {
                                    location: SourceLocation {
                                        file: xml_path.clone(),
                                        line: stmt.line,
                                    },
                                },
                            );
                            continue;
                        }
                        let callee_name = call.callee_name;
                        let callee_id =
                            RoutineId::from_qualified_name(&callee_name, RoutineKind::Procedure);
                        let callee_idx = proc_index.entry(callee_id.normalized()).or_insert_with(|| {
                            let snippet = crate::parser::snippet::read_snippet(
                                xml_path.as_ref(),
                                stmt.line,
                                1,
                            );
                            let suffix = unresolved_creation_suffix(
                                Some((
                                    callee_id.schema.as_deref(),
                                    callee_id.package.as_deref(),
                                    &callee_id.name,
                                )),
                                snippet.as_deref(),
                            );
                            crate::parse_log::warn(
                                &format!("{}:{}", xml_path.to_string_lossy(), stmt.line),
                                &format!(
                                    "unresolved: mapper '{}.{}' calls '{}' not found in parsed files{}",
                                    namespace, stmt.id, callee_name, suffix
                                ),
                            );
                            let unresolved = Node::Unresolved {
                                raw_expr: Box::new(callee_name.clone()),
                                context: Box::new(format!("{}.{}", namespace, stmt.id)),
                            };
                            graph.add_node(unresolved)
                        });
                        graph.add_edge(
                            node_idx,
                            *callee_idx,
                            Edge::CallsProcedure {
                                location: SourceLocation {
                                    file: xml_path.clone(),
                                    line: stmt.line,
                                },
                            },
                        );
                    }

                    Self::collect_table_access_from_statements(
                        statements,
                        &xml_path,
                        node_idx,
                        None,
                        graph,
                        table_index,
                        None,
                    );
                }
            }
        }
    }

    #[cfg(feature = "jsp")]
    pub(crate) fn append_ibatis_structured_variants(
        structured_files: &[crate::parser::ibatis_loader::IbatisStructuredFile],
        mapper_index: &HashMap<String, petgraph::graph::NodeIndex>,
        variant_map: &mut HashMap<String, Vec<String>>,
    ) {
        use ogsql_parser::ibatis::{ExpandConfig, IfExpandStrategy, PlaceholderStrategy};

        let config = ExpandConfig {
            max_depth: 8,
            max_variants: 100,
            foreach_sizes: vec![1, 3],
            if_strategy: IfExpandStrategy::Both,
            placeholder: PlaceholderStrategy::PreserveInternalMarkers,
            generate_parse_results: false,
        };

        for structured_file in structured_files {
            let namespace = &structured_file.result.namespace;

            for stmt in &structured_file.result.statements {
                if !stmt.has_dynamic_elements {
                    continue;
                }

                let mapper_key = format!("{}.{}", namespace, stmt.id);
                if !mapper_index.contains_key(&mapper_key) {
                    continue;
                }

                let variants = stmt.expand_variants(&config);
                let variant_sqls: Vec<String> = variants
                    .into_iter()
                    .map(|v| v.sql)
                    .filter(|sql| !sql.trim().is_empty())
                    .collect();

                if !variant_sqls.is_empty() {
                    variant_map.insert(mapper_key, variant_sqls);
                }
            }
        }
    }

    #[cfg(feature = "java")]
    pub(crate) fn add_java_nodes_from_parsed(
        java_files: &[crate::parser::java_loader::JavaParsedFile],
        graph: &mut CodeGraph,
        proc_index: &mut HashMap<RoutineId, petgraph::graph::NodeIndex>,
        mapper_index: &HashMap<String, petgraph::graph::NodeIndex>,
        table_index: &mut HashMap<String, petgraph::graph::NodeIndex>,
        builtin_index: &mut HashMap<String, petgraph::graph::NodeIndex>,
    ) {
        Self::add_java_nodes_from_parsed_with_source_paths(
            java_files,
            graph,
            proc_index,
            mapper_index,
            table_index,
            builtin_index,
            &[],
        )
    }

    /// Like `add_java_nodes_from_parsed` but accepts `source_paths` (absolute analysis source dirs)
    /// so that stored Java file paths are relative to the matching analysis path.
    #[cfg(feature = "java")]
    pub(crate) fn add_java_nodes_from_parsed_with_source_paths(
        java_files: &[crate::parser::java_loader::JavaParsedFile],
        graph: &mut CodeGraph,
        proc_index: &mut HashMap<RoutineId, petgraph::graph::NodeIndex>,
        mapper_index: &HashMap<String, petgraph::graph::NodeIndex>,
        table_index: &mut HashMap<String, petgraph::graph::NodeIndex>,
        builtin_index: &mut HashMap<String, petgraph::graph::NodeIndex>,
        source_paths: &[PathBuf],
    ) {
        let mut javasql_seen: HashSet<(PathBuf, usize)> = HashSet::new();
        for java_file in java_files {
            let full_path = PathBuf::from(&java_file.result.file_path);
            let rel_path = source_paths
                .iter()
                .filter_map(|sp| full_path.strip_prefix(sp).ok())
                .next()
                .unwrap_or(&full_path);
            let java_path = Arc::new(rel_path.to_path_buf());

            for extraction in &java_file.result.extractions {
                if !javasql_seen.insert(((*java_path).clone(), extraction.origin.line)) {
                    continue;
                }
                let method_label =
                    crate::parser::java_loader::extraction_method_label(&extraction.origin.method);
                let sql_text = {
                    let trimmed = extraction.sql.trim();
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_string())
                    }
                };
                let node = Node::JavaSql {
                    class_name: extraction.origin.class_name.clone(),
                    method_name: extraction.origin.method_name.clone(),
                    extraction_method: method_label.to_string(),
                    java_file: (*java_path).clone(),
                    line: extraction.origin.line,
                    sql: sql_text,
                };
                let node_idx = graph.add_node(node);

                if let Some(parse_result) = &extraction.parse_result {
                    let calls =
                        Self::extract_calls_from_statements(&parse_result.statements, &java_path);
                    let mut seen_builtin: HashSet<String> = HashSet::new();
                    for call in calls {
                        if let Some(meta) = &call.builtin_meta {
                            if !seen_builtin.insert(call.callee_name.to_lowercase()) {
                                continue;
                            }
                            let builtin_idx = Self::find_or_create_builtin_node(
                                graph,
                                builtin_index,
                                &call.callee_name,
                                meta,
                                SourceLocation {
                                    file: java_path.clone(),
                                    line: extraction.origin.line,
                                },
                            );
                            graph.add_edge(
                                node_idx,
                                builtin_idx,
                                Edge::UsesBuiltinFunction {
                                    location: SourceLocation {
                                        file: java_path.clone(),
                                        line: extraction.origin.line,
                                    },
                                },
                            );
                            continue;
                        }
                        let callee_name = call.callee_name;
                        let callee_id =
                            RoutineId::from_qualified_name(&callee_name, RoutineKind::Procedure);
                        let callee_idx = proc_index.entry(callee_id.normalized()).or_insert_with(|| {
                            let snippet = crate::parser::snippet::read_snippet(
                                java_path.as_ref(),
                                extraction.origin.line,
                                1,
                            );
                            let suffix = unresolved_creation_suffix(
                                Some((
                                    callee_id.schema.as_deref(),
                                    callee_id.package.as_deref(),
                                    &callee_id.name,
                                )),
                                snippet.as_deref(),
                            );
                            crate::parse_log::warn(
                                &format!(
                                    "{}:{}",
                                    java_path.to_string_lossy(),
                                    extraction.origin.line
                                ),
                                &format!(
                                    "unresolved: Java '{}.{}' calls '{}' not found in parsed files{}",
                                    extraction.origin.class_name.as_deref().unwrap_or("?"),
                                    extraction.origin.method_name.as_deref().unwrap_or("?"),
                                    callee_name,
                                    suffix
                                ),
                            );
                            let unresolved = Node::Unresolved {
                                raw_expr: Box::new(callee_name.clone()),
                                context: Box::new(format!(
                                    "{}.{}",
                                    extraction.origin.class_name.as_deref().unwrap_or("?"),
                                    extraction.origin.method_name.as_deref().unwrap_or("?")
                                )),
                            };
                            graph.add_node(unresolved)
                        });
                        graph.add_edge(
                            node_idx,
                            *callee_idx,
                            Edge::CallsProcedure {
                                location: SourceLocation {
                                    file: java_path.clone(),
                                    line: extraction.origin.line,
                                },
                            },
                        );
                    }

                    Self::collect_table_access_from_statements(
                        &parse_result.statements,
                        &java_path,
                        node_idx,
                        None,
                        graph,
                        table_index,
                        None,
                    );
                }

                if let (Some(class), Some(method)) = (
                    &extraction.origin.class_name,
                    &extraction.origin.method_name,
                ) {
                    let mapper_key = format!("{}.{}", class, method);
                    if let Some(&mapper_idx) = mapper_index.get(&mapper_key) {
                        graph.add_edge(
                            node_idx,
                            mapper_idx,
                            Edge::InvokesMapper {
                                location: SourceLocation {
                                    file: java_path.clone(),
                                    line: extraction.origin.line,
                                },
                            },
                        );
                    }
                }
            }
        }
    }

    #[cfg(any(feature = "jsp", feature = "java"))]
    fn extract_calls_from_statements(
        statements: &[ogsql_parser::StatementInfo],
        file_path: &Arc<PathBuf>,
    ) -> Vec<ExtractedCall> {
        let mut calls = Vec::new();
        for info in statements {
            let mut extractor = CallExtractor::new(file_path.clone(), HashSet::new());
            walk_statement(&mut extractor, &info.statement);
            for edge in extractor.edges {
                calls.push(ExtractedCall {
                    callee_name: edge.callee_name,
                    builtin_meta: edge.builtin_meta,
                });
            }
        }
        calls
    }

    #[allow(clippy::too_many_arguments)]
    fn add_package_table_access(
        pkg_name: &ogsql_parser::ast::ObjectName,
        pkg_items: &[PackageItem],
        info: &ogsql_parser::StatementInfo,
        file_path: &Arc<PathBuf>,
        proc_index: &HashMap<RoutineId, petgraph::graph::NodeIndex>,
        graph: &mut CodeGraph,
        table_index: &mut HashMap<String, petgraph::graph::NodeIndex>,
    ) {
        let pkg_name_part = pkg_name.last().cloned().unwrap_or_default().to_string();
        let schema_part: Option<String> = if pkg_name.len() > 1 {
            Some(pkg_name[..pkg_name.len() - 1].join("."))
        } else {
            None
        };
        for item in pkg_items {
            let (proc_name, block, kind) = match item {
                PackageItem::Procedure(p) => (p.name.join("."), &p.block, RoutineKind::Procedure),
                PackageItem::Function(f) => (f.name.join("."), &f.block, RoutineKind::Function),
                PackageItem::Raw(_)
                | PackageItem::Variable(_)
                | PackageItem::Type(_)
                | PackageItem::Cursor(_) => continue,
            };
            let proc_id = RoutineId {
                schema: schema_part.clone(),
                package: Some(pkg_name_part.clone()),
                name: proc_name,
                kind,
            };
            if let Some(&proc_idx) = proc_index.get(&proc_id.normalized()) {
                if let Some(ref block) = block {
                    let block_stmt = ogsql_parser::StatementInfo {
                        sql_text: String::new(),
                        start_line: info.start_line,
                        start_col: 0,
                        end_line: info.end_line,
                        end_col: 0,
                        statement: Statement::AnonyBlock(ogsql_parser::ast::Spanned {
                            node: ogsql_parser::ast::AnonyBlockStatement {
                                block: block.clone(),
                            },
                            span: None,
                        }),
                    };
                    let (infos, cursor_ctx) =
                        Self::procedure_body_infos_with_fallback(Some(block), &block_stmt);
                    Self::collect_table_access_from_statements(
                        &infos,
                        file_path,
                        proc_idx,
                        schema_part.as_deref(),
                        graph,
                        table_index,
                        cursor_ctx,
                    );
                }
            }
        }
    }

    /// Split a procedure/function body into one StatementInfo per SQL statement so table
    /// access and column analysis are statement-scoped (issue #147) instead of being
    /// aggregated over the whole block. Falls back to the whole-body statement when no
    /// per-statement SQL could be extracted from the block.
    fn procedure_body_infos_with_fallback(
        block: Option<&ogsql_parser::ast::plpgsql::PlBlock>,
        whole: &ogsql_parser::StatementInfo,
    ) -> (
        Vec<ogsql_parser::StatementInfo>,
        Option<crate::parser::ProcedureVarContext>,
    ) {
        let Some(block) = block else {
            return (vec![whole.clone()], None);
        };
        let mut out = Vec::new();
        for body in crate::parser::extract_body_sql(block) {
            // Prefer the statement AST from the original procedure-body parse: it keeps
            // procedure context (declared variables classify as PL variables, not bare
            // columns). Only raw text fragments (dynamic SQL, RETURN QUERY) are re-parsed.
            let statement = match body.statement {
                Some(stmt) => stmt,
                None => {
                    let Ok(tokens) = Tokenizer::new(&body.sql_text).tokenize() else {
                        continue;
                    };
                    let mut parser =
                        ogsql_parser::Parser::with_source(tokens, body.sql_text.clone());
                    match parser.parse_with_text().into_iter().next() {
                        Some(info) => info.statement,
                        None => continue,
                    }
                }
            };
            out.push(ogsql_parser::StatementInfo {
                sql_text: body.sql_text.clone(),
                start_line: body.line.unwrap_or(whole.start_line),
                start_col: 0,
                end_line: whole.end_line,
                end_col: 0,
                statement,
            });
        }
        if out.is_empty() {
            return (vec![whole.clone()], None);
        }
        // Procedure-level cursor pre-pass (issue #147): cursor declarations live outside
        // any SQL statement, so per-statement walks would lose the cursor → FETCH →
        // INSERT chain. Collect the context once here and seed each statement walk.
        let mut ctx = crate::parser::ColumnAccessExtractor::new();
        walk_pl_block(&mut ctx, block);
        let procedure_ctx = ctx.procedure_context();
        let context = if procedure_ctx.cursor_sources.is_empty()
            && procedure_ctx.fetch_vars.is_empty()
            && procedure_ctx.record_cursors.is_empty()
            && procedure_ctx.var_values.is_empty()
        {
            None
        } else {
            Some(procedure_ctx)
        };
        (out, context)
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_table_access_from_statements(
        statements: &[ogsql_parser::StatementInfo],
        file_path: &Arc<PathBuf>,
        source_idx: petgraph::graph::NodeIndex,
        owner_schema: Option<&str>,
        graph: &mut CodeGraph,
        table_index: &mut HashMap<String, petgraph::graph::NodeIndex>,
        cursor_context: Option<crate::parser::ProcedureVarContext>,
    ) {
        for info in statements {
            let mut extractor = crate::parser::TableAccessExtractor::new();
            walk_statement(&mut extractor, &info.statement);

            // Seed the per-statement column extractor with the procedure-level variable
            // context (issue #147) so FETCH-variable / %ROWTYPE record / %TYPE anchor
            // sources still resolve across statement boundaries.
            let mut column_extractor = match &cursor_context {
                Some(ctx) => crate::parser::ColumnAccessExtractor::new_with_context(ctx),
                None => crate::parser::ColumnAccessExtractor::new(),
            };
            walk_statement(&mut column_extractor, &info.statement);
            let mut column_analysis = column_extractor.finish();
            let has_column_data = !column_analysis.column_refs.is_empty()
                || !column_analysis.join_conditions.is_empty()
                || !column_analysis.hard_filters.is_empty()
                || !column_analysis.enum_mappings.is_empty()
                || !column_analysis.insert_columns.is_empty()
                || !column_analysis.update_columns.is_empty()
                || !column_analysis.select_into.is_empty()
                || !column_analysis.column_mappings.is_empty();

            // Strip fields that no graph consumer (`columns`, `lineage`, `mcp`, `serve`)
            // reads from `Edge::TableAccess` before cloning across multi-table edges.
            column_analysis.column_refs.clear();
            column_analysis.alias_map.clear();

            // Tables the statement's column analysis resolves to (issue #147): the
            // cursor/FETCH chain and record variables feed this statement's values from
            // tables the statement does not name directly. Adding them to read_tables
            // restores the cursor-mediated hop (`INSERT INTO dst VALUES (v_id)` reads
            // src_cursor through the cursor) without re-aggregating other statements.
            let mut resolved_tables: Vec<String> = Vec::new();
            for mapping in &column_analysis.column_mappings {
                for source in &mapping.sources {
                    if let crate::parser::ColumnSource::Column {
                        table: Some(table), ..
                    } = source
                    {
                        let table = table.to_lowercase();
                        if !resolved_tables.contains(&table) {
                            resolved_tables.push(table);
                        }
                    }
                }
            }

            let mut read_only_template: Option<crate::parser::ColumnAnalysis> = None;

            for access in &extractor.accesses {
                let key = if access.schema.is_none() && owner_schema.is_some() {
                    let qualified = normalize_table_key(owner_schema, &access.name);
                    if table_index.contains_key(&qualified) {
                        qualified
                    } else {
                        normalize_table_key(None, &access.name)
                    }
                } else {
                    normalize_table_key(access.schema.as_deref(), &access.name)
                };
                let table_idx = *table_index.entry(key.clone()).or_insert_with(|| {
                    let node = Node::Table {
                        schema: access.schema.clone(),
                        name: access.name.clone(),
                        explicit: false,
                        system: is_system(access.schema.as_deref(), &access.name),
                        location: None,
                        columns: Box::new(vec![]),
                        partition_by: None,
                        distribute_by: None,
                        tablespace: None,
                        temporary: false,
                        unlogged: false,
                        ddl_source: None,
                    };
                    graph.add_node(node)
                });
                if access.schema.is_some() {
                    table_index
                        .entry(access.name.to_lowercase())
                        .or_insert(table_idx);
                }
                // Statement-scoped hop basis (issue #147): the OTHER tables this statement
                // touches (lowercased), excluding the edge's own target, plus any tables
                // its column analysis resolves to via cursors/records. The lineage walk
                // uses it to connect only same-statement reads to a write.
                let self_name = access.name.to_lowercase();
                let mut read_tables: Vec<String> = extractor
                    .accesses
                    .iter()
                    .map(|a| a.name.to_lowercase())
                    .filter(|t| *t != self_name)
                    .collect();
                for t in &resolved_tables {
                    if t != &self_name && !read_tables.contains(t) {
                        read_tables.push(t.clone());
                    }
                }
                graph.add_edge(
                    source_idx,
                    table_idx,
                    Edge::TableAccess {
                        flow_kind: DataFlowKind::DmlAccess,
                        modes: access.modes,
                        write_kinds: access.write_kinds.clone(),
                        location: SourceLocation {
                            file: file_path.clone(),
                            line: info.start_line,
                        },
                        column_analysis: if has_column_data || !read_tables.is_empty() {
                            // Column mappings, insert_columns, and update_columns describe
                            // the *written* target table. Build a read-only template once
                            // per statement so read edges omit write-only payloads while
                            // retaining statement-level joins/filters/read_tables.
                            let mut ca = if access.modes.contains(AccessMode::Write) {
                                column_analysis.clone()
                            } else {
                                read_only_template
                                    .get_or_insert_with(|| crate::parser::ColumnAnalysis {
                                        join_conditions: column_analysis.join_conditions.clone(),
                                        hard_filters: column_analysis.hard_filters.clone(),
                                        enum_mappings: column_analysis.enum_mappings.clone(),
                                        select_into: column_analysis.select_into.clone(),
                                        cross_table_equalities: column_analysis
                                            .cross_table_equalities
                                            .clone(),
                                        ..Default::default()
                                    })
                                    .clone()
                            };
                            ca.read_tables = Some(read_tables);
                            crate::graph::ColumnDataSlot::Inline(Box::new(ca))
                        } else {
                            crate::graph::ColumnDataSlot::Empty
                        },
                    },
                );
            }
        }
    }

    /// Add JSP page + JSP SQL nodes to the graph and link them to existing
    /// procedures/tables. Available only with the `jsp` feature.
    #[cfg(feature = "jsp")]
    pub(crate) fn add_jsp_nodes_from_parsed(
        jsp_results: &[crate::parser::jsp_loader::JspFileResult],
        ctx: &mut GraphBuildContext,
    ) -> Vec<petgraph::graph::NodeIndex> {
        use crate::parser::jsp_loader::infer_kind;

        let mut page_indices = Vec::with_capacity(jsp_results.len());
        for file_result in jsp_results {
            let jsp_path: Arc<PathBuf> = Arc::new(file_result.file.clone());

            let page_node = Node::JspPage {
                path: file_result.file.clone(),
                display_name: file_result.display_name.clone(),
                line: file_result.line,
                url_pattern: None,
            };
            let page_idx = ctx.graph.add_node(page_node);
            page_indices.push(page_idx);

            let mut seen_sql: HashSet<String> = HashSet::new();
            for extraction in &file_result.extractions {
                let sql_hash =
                    blake3::hash(extraction.sql.as_bytes()).to_hex().as_str()[..16].to_string();
                if !seen_sql.insert(sql_hash.clone()) {
                    continue;
                }

                let kind = infer_kind(extraction);
                let parsed = extraction.parse_result.is_some();
                let sql_node = Node::JspSql {
                    sql: extraction.sql.clone(),
                    file: file_result.file.clone(),
                    line: extraction.origin.line,
                    kind,
                    parsed,
                };
                let sql_idx = ctx.graph.add_node(sql_node);

                ctx.graph.add_edge(page_idx, sql_idx, Edge::ContainsSql);

                if let Some(parse_result) = &extraction.parse_result {
                    let calls =
                        Self::extract_calls_from_statements(&parse_result.statements, &jsp_path);
                    let mut seen_builtin: HashSet<String> = HashSet::new();
                    for call in calls {
                        if let Some(meta) = &call.builtin_meta {
                            if !seen_builtin.insert(call.callee_name.to_lowercase()) {
                                continue;
                            }
                            let builtin_idx = Self::find_or_create_builtin_node(
                                &mut ctx.graph,
                                &mut ctx.builtin_index,
                                &call.callee_name,
                                meta,
                                SourceLocation {
                                    file: jsp_path.clone(),
                                    line: extraction.origin.line,
                                },
                            );
                            ctx.graph.add_edge(
                                sql_idx,
                                builtin_idx,
                                Edge::UsesBuiltinFunction {
                                    location: SourceLocation {
                                        file: jsp_path.clone(),
                                        line: extraction.origin.line,
                                    },
                                },
                            );
                            continue;
                        }
                        let callee_name = call.callee_name;
                        let callee_id =
                            RoutineId::from_qualified_name(&callee_name, RoutineKind::Procedure);
                        let callee_idx =
                                ctx.proc_index.entry(callee_id.normalized()).or_insert_with(|| {
                                    let snippet = crate::parser::snippet::read_snippet(
                                        jsp_path.as_ref(),
                                        extraction.origin.line,
                                        1,
                                    );
                                    let suffix = unresolved_creation_suffix(
                                        Some((
                                            callee_id.schema.as_deref(),
                                            callee_id.package.as_deref(),
                                            &callee_id.name,
                                        )),
                                        snippet.as_deref(),
                                    );
                                    crate::parse_log::warn(
                                        &format!(
                                            "{}:{}",
                                            jsp_path.to_string_lossy(),
                                            extraction.origin.line
                                        ),
                                        &format!(
                                            "unresolved: JSP '{}' calls '{}' not found in parsed files{}",
                                            file_result.display_name, callee_name, suffix
                                        ),
                                    );
                                let unresolved = Node::Unresolved {
                                    raw_expr: Box::new(callee_name.clone()),
                                    context: Box::new(file_result.display_name.clone()),
                                };
                                ctx.graph.add_node(unresolved)
                            });
                        ctx.graph.add_edge(
                            sql_idx,
                            *callee_idx,
                            Edge::CallsProcedure {
                                location: SourceLocation {
                                    file: jsp_path.clone(),
                                    line: extraction.origin.line,
                                },
                            },
                        );
                    }

                    Self::collect_table_access_from_statements(
                        &parse_result.statements,
                        &jsp_path,
                        sql_idx,
                        None,
                        &mut ctx.graph,
                        &mut ctx.table_index,
                        None,
                    );
                }
            }

            for err in &file_result.errors {
                crate::parse_log::warn(
                    &file_result.file.to_string_lossy(),
                    &format!("[jsp] {}", err),
                );
            }
        }
        page_indices
    }

    fn dedup_table_view_nodes(graph: &mut CodeGraph) {
        let mut merges: Vec<(petgraph::graph::NodeIndex, petgraph::graph::NodeIndex)> = Vec::new();

        // Phase 1: merge Table nodes into View/MaterializedView nodes
        {
            let mut view_map: HashMap<String, petgraph::graph::NodeIndex> = HashMap::new();

            for idx in graph.node_indices() {
                let (schema, name) = match &graph[idx] {
                    Node::View { schema, name, .. } => (schema.clone(), name.clone()),
                    Node::MaterializedView { schema, name, .. } => (schema.clone(), name.clone()),
                    _ => continue,
                };
                let key = normalize_table_key(schema.as_deref(), &name);
                view_map.entry(key).or_insert(idx);
                if schema.is_some() {
                    view_map.entry(name.to_lowercase()).or_insert(idx);
                }
            }

            if !view_map.is_empty() {
                for idx in graph.node_indices() {
                    let (schema, name) = match &graph[idx] {
                        Node::Table { schema, name, .. } => (schema.clone(), name.clone()),
                        _ => continue,
                    };
                    let key = normalize_table_key(schema.as_deref(), &name);
                    if let Some(&view_idx) = view_map.get(&key) {
                        merges.push((idx, view_idx));
                        continue;
                    }
                    if schema.is_none() {
                        if let Some(&view_idx) = view_map.get(&name.to_lowercase()) {
                            merges.push((idx, view_idx));
                        }
                    }
                }
            }
        }

        // Track from_idx nodes already targeted by Phase 1 to avoid
        // double-merge panics (removing a node twice causes petgraph
        // "node indices out of bounds" on the second attempt).
        let phase1_targets: std::collections::HashSet<petgraph::graph::NodeIndex> =
            merges.iter().map(|(from, _)| *from).collect();

        // Phase 2: merge bare-name Table nodes into schema-qualified Table nodes
        {
            // bare_name_lower → (schema, idx)
            let mut qualified: HashMap<String, (String, petgraph::graph::NodeIndex)> =
                HashMap::new();
            let mut bare: HashMap<String, petgraph::graph::NodeIndex> = HashMap::new();

            for idx in graph.node_indices() {
                // Skip Table nodes already scheduled for merge in Phase 1
                if phase1_targets.contains(&idx) {
                    continue;
                }
                let (schema, name) = match &graph[idx] {
                    Node::Table { schema, name, .. } => (schema.clone(), name.clone()),
                    _ => continue,
                };
                let lower = name.to_lowercase();
                match &schema {
                    Some(s) => {
                        // Keep first schema-qualified entry per bare name
                        qualified.entry(lower.clone()).or_insert((s.clone(), idx));
                    }
                    None => {
                        bare.entry(lower).or_insert(idx);
                    }
                }
            }

            // Only merge if there's exactly one schema for the bare name
            for (name_lower, &bare_idx) in &bare {
                if let Some(&(_, qual_idx)) = qualified.get(name_lower) {
                    if bare_idx != qual_idx && !phase1_targets.contains(&qual_idx) {
                        merges.push((bare_idx, qual_idx));
                    }
                }
            }
        }

        if merges.is_empty() {
            return;
        }

        // Defense-in-depth: deduplicate by from_idx — keep first occurrence
        // (Phase 1 merges are appended first, so they take priority).
        let mut seen_from = std::collections::HashSet::new();
        merges.retain(|(from, _)| seen_from.insert(*from));
        // Phase 2 collects its pairs by iterating a `HashMap` of bare table
        // names, so `merges` used to arrive here in an order that varied per
        // process. Phase A re-appends rewired edges in `merges` order, which
        // made the graph's edge array (and therefore the exported NDJSON) differ
        // between two runs on the same input even when every count matched
        // (issue #175). Sorting by node index makes the append order, and the
        // leftover array order, a pure function of the input.
        merges.sort_unstable();

        // Phase A: rewire all edges from merged nodes to their targets.
        // This must happen BEFORE any removal because petgraph's Graph uses
        // swap_remove semantics — removing a node invalidates any cached
        // NodeIndex that pointed to the old last slot. Doing all rewiring
        // first (without removals) keeps every index in `merges` valid.
        use petgraph::visit::EdgeRef;
        for &(from_idx, into_idx) in &merges {
            // Skip if the target is no longer present (shouldn't happen
            // before removal, but guard defensively).
            if graph.node_weight(from_idx).is_none() || graph.node_weight(into_idx).is_none() {
                continue;
            }
            let incoming: Vec<_> = graph
                .edges_directed(from_idx, petgraph::Direction::Incoming)
                .map(|e| (e.source(), e.weight().clone()))
                .collect();
            for (src, weight) in incoming {
                graph.add_edge(src, into_idx, weight);
            }
            let outgoing: Vec<_> = graph
                .edges_directed(from_idx, petgraph::Direction::Outgoing)
                .map(|e| (e.target(), e.weight().clone()))
                .collect();
            for (dst, weight) in outgoing {
                graph.add_edge(into_idx, dst, weight);
            }
        }

        // Phase B: remove all merged nodes in descending index order.
        // Removing higher indices first guarantees lower indices stay
        // valid under petgraph's swap_remove semantics (the same pattern
        // used by resolve_unresolved_nodes).
        let mut to_remove: Vec<petgraph::graph::NodeIndex> =
            merges.iter().map(|(from, _)| *from).collect();
        to_remove.sort_unstable();
        to_remove.dedup();
        for idx in to_remove.into_iter().rev() {
            // Guard: the node may already be gone if a Phase 1 merge's
            // from_idx was targeted as into_idx by another iteration
            // (Phase A rewiring already handled that chain).
            if graph.node_weight(idx).is_some() {
                graph.remove_node(idx);
            }
        }
    }

    /// Append items from `src` to `dst` that are not already in `seen`
    /// (order-preserving, O(1) amortized per item).
    fn extend_unique_with_set<T: Clone + std::hash::Hash + Eq>(
        dst: &mut Vec<T>,
        seen: &mut HashSet<T>,
        src: &[T],
    ) {
        for item in src {
            if !seen.contains(item) {
                seen.insert(item.clone());
                dst.push(item.clone());
            }
        }
    }

    /// Union the per-statement `ColumnAnalysis` of duplicate `TableAccess` edges sharing a
    /// `(src, dst, flow_kind)` key.
    ///
    /// `hydrate` reconstructs a `Stored` operand's full analysis from its slot (4c-2 build-time
    /// spill), grafting `read_tables` back so the #147 tri-state survives. It takes the slot —
    /// not an edge index — because the production provider reads the spill file and the carried
    /// base container, both reachable from the slot's `SidecarRef`, while the caller holds
    /// `&mut graph`. `Inline` operands never invoke it; a build that has not spilled yet passes
    /// a provider returning `None` and the union reads the inline slots.
    fn merge_table_access_edges(
        graph: &mut CodeGraph,
        hydrate: &dyn Fn(&ColumnDataSlot) -> Option<crate::parser::ColumnAnalysis>,
    ) {
        use crate::parser::{
            ColumnAnalysis, ColumnMapping, ColumnRef, CrossTableEquality, EnumMapping, HardFilter,
            InsertColumnInfo, JoinCondition, SelectIntoMapping, UpdateColumnInfo,
        };
        use std::borrow::Cow;

        struct ColumnAnalysisMergeSets {
            column_mappings: HashSet<ColumnMapping>,
            read_tables: Option<HashSet<String>>,
            join_conditions: HashSet<JoinCondition>,
            cross_table_equalities: HashSet<CrossTableEquality>,
            hard_filters: HashSet<HardFilter>,
            enum_mappings: HashSet<EnumMapping>,
            select_into: HashSet<SelectIntoMapping>,
            insert_columns: HashSet<InsertColumnInfo>,
            update_columns: HashSet<UpdateColumnInfo>,
            column_refs: HashSet<ColumnRef>,
        }

        impl ColumnAnalysisMergeSets {
            fn from_analysis(ca: &ColumnAnalysis) -> Self {
                Self {
                    column_mappings: ca.column_mappings.iter().cloned().collect(),
                    read_tables: ca
                        .read_tables
                        .as_ref()
                        .map(|rt| rt.iter().cloned().collect()),
                    join_conditions: ca.join_conditions.iter().cloned().collect(),
                    cross_table_equalities: ca.cross_table_equalities.iter().cloned().collect(),
                    hard_filters: ca.hard_filters.iter().cloned().collect(),
                    enum_mappings: ca.enum_mappings.iter().cloned().collect(),
                    select_into: ca.select_into.iter().cloned().collect(),
                    insert_columns: ca.insert_columns.iter().cloned().collect(),
                    update_columns: ca.update_columns.iter().cloned().collect(),
                    column_refs: ca.column_refs.iter().cloned().collect(),
                }
            }
        }

        let mut merge_targets: HashMap<
            (
                petgraph::graph::NodeIndex,
                petgraph::graph::NodeIndex,
                DataFlowKind,
            ),
            Vec<petgraph::graph::EdgeIndex>,
        > = HashMap::new();
        for edge_idx in graph.edge_indices() {
            if let Edge::TableAccess { flow_kind, .. } = &graph[edge_idx] {
                let (src, dst) = graph.edge_endpoints(edge_idx).unwrap();
                merge_targets
                    .entry((src, dst, *flow_kind))
                    .or_default()
                    .push(edge_idx);
            }
        }
        let mut edges_to_remove = Vec::new();
        for (_, mut edge_indices) in merge_targets {
            if edge_indices.len() <= 1 {
                continue;
            }
            let keep = edge_indices.remove(0);
            let (mut merged_modes, mut merged_kinds, mut merged_col) = if let Edge::TableAccess {
                modes,
                write_kinds,
                column_analysis,
                ..
            } = &graph[keep]
            {
                (
                    *modes,
                    write_kinds.clone(),
                    match column_analysis {
                        ColumnDataSlot::Inline(a) => Some(Box::new((**a).clone())),
                        ColumnDataSlot::Stored { .. } => hydrate(column_analysis).map(Box::new),
                        ColumnDataSlot::Empty => None,
                    },
                )
            } else {
                continue;
            };
            // Lazily allocated once per merge group only when at least two edges
            // carry a `ColumnAnalysis`, keeping multi-edge merges O(total items).
            let mut merge_sets: Option<ColumnAnalysisMergeSets> = None;
            for &remove_idx in &edge_indices {
                if let Edge::TableAccess {
                    modes,
                    write_kinds,
                    column_analysis,
                    ..
                } = &graph[remove_idx]
                {
                    merged_modes |= *modes;
                    for wk in write_kinds {
                        merged_kinds.insert(*wk);
                    }
                    // Union the per-statement analyses across all edges merged into this
                    // (src, dst, flow_kind) key (issue #147 introduced column_mappings/
                    // read_tables union; issue #165 extends the union to every diagnostic
                    // Vec field — join_conditions, hard_filters, enum_mappings,
                    // select_into, insert_columns, update_columns, column_refs — plus an
                    // alias_map extend (first-wins on key collision), so statements that
                    // write the same table with distinct filters/joins don't lose all but
                    // the first statement's diagnostics.
                    let ca = match column_analysis {
                        ColumnDataSlot::Inline(a) => Some(Cow::Borrowed(&**a)),
                        ColumnDataSlot::Stored { .. } => hydrate(column_analysis).map(Cow::Owned),
                        ColumnDataSlot::Empty => None,
                    };
                    if let Some(ca) = ca {
                        match &mut merged_col {
                            Some(m) => {
                                let sets = merge_sets.get_or_insert_with(|| {
                                    ColumnAnalysisMergeSets::from_analysis(m)
                                });
                                Self::extend_unique_with_set(
                                    &mut m.column_mappings,
                                    &mut sets.column_mappings,
                                    &ca.column_mappings,
                                );
                                match (&ca.read_tables, &mut m.read_tables) {
                                    (Some(rt), Some(m_rt)) => {
                                        let seen_rt = sets
                                            .read_tables
                                            .get_or_insert_with(|| m_rt.iter().cloned().collect());
                                        Self::extend_unique_with_set(m_rt, seen_rt, rt);
                                    }
                                    (Some(rt), None) => {
                                        sets.read_tables = Some(rt.iter().cloned().collect());
                                        m.read_tables = Some(rt.clone());
                                    }
                                    _ => {}
                                }
                                Self::extend_unique_with_set(
                                    &mut m.join_conditions,
                                    &mut sets.join_conditions,
                                    &ca.join_conditions,
                                );
                                Self::extend_unique_with_set(
                                    &mut m.cross_table_equalities,
                                    &mut sets.cross_table_equalities,
                                    &ca.cross_table_equalities,
                                );
                                Self::extend_unique_with_set(
                                    &mut m.hard_filters,
                                    &mut sets.hard_filters,
                                    &ca.hard_filters,
                                );
                                Self::extend_unique_with_set(
                                    &mut m.enum_mappings,
                                    &mut sets.enum_mappings,
                                    &ca.enum_mappings,
                                );
                                Self::extend_unique_with_set(
                                    &mut m.select_into,
                                    &mut sets.select_into,
                                    &ca.select_into,
                                );
                                Self::extend_unique_with_set(
                                    &mut m.insert_columns,
                                    &mut sets.insert_columns,
                                    &ca.insert_columns,
                                );
                                Self::extend_unique_with_set(
                                    &mut m.update_columns,
                                    &mut sets.update_columns,
                                    &ca.update_columns,
                                );
                                Self::extend_unique_with_set(
                                    &mut m.column_refs,
                                    &mut sets.column_refs,
                                    &ca.column_refs,
                                );
                                for (alias, table) in &ca.alias_map {
                                    m.alias_map
                                        .entry(alias.clone())
                                        .or_insert_with(|| table.clone());
                                }
                            }
                            None => merged_col = Some(Box::new(ca.into_owned())),
                        }
                    }
                }
            }
            if let Edge::TableAccess {
                modes,
                write_kinds,
                column_analysis,
                ..
            } = &mut graph[keep]
            {
                *modes = merged_modes;
                *write_kinds = merged_kinds;
                *column_analysis = merged_col.into();
            }
            edges_to_remove.extend(edge_indices);
        }
        // petgraph's `remove_edge` is a swap-remove: removing the batch in
        // `merge_targets` HashMap iteration order made an intended removal a
        // silent no-op whenever the swapped-in edge was itself pending, so a
        // duplicate `table_access` edge survived nondeterministically (issue
        // #175). Descending order keeps every pending index valid.
        crate::graph::remove_edges_descending(graph, edges_to_remove);
    }

    /// Post-processing pass: resolve unresolved nodes against the complete graph.
    ///
    /// After all nodes and edges are created, some unresolved nodes may actually
    /// correspond to existing procedure/function nodes that weren't matched during
    /// edge creation (e.g. due to kind mismatch Procedure↔Function, case differences,
    /// or missing caller context). This pass attempts to resolve them and rewire edges.
    ///
    /// Also removes noise unresolved nodes whose `raw_expr` is an AST debug string
    /// (PlVariable, BinaryOp, FunctionCall, Literal) or a known non-routine pattern
    /// (SELF.xxx, collection methods .EXTEND/.TRIM/.DELETE, system packages).
    fn resolve_unresolved_nodes(graph: &mut CodeGraph) {
        let mut lower_qualified: HashMap<String, petgraph::graph::NodeIndex> = HashMap::new();
        let mut bare_name_lower: HashMap<String, Vec<petgraph::graph::NodeIndex>> = HashMap::new();
        let mut bare_name_schemas: HashMap<
            String,
            Vec<(Option<String>, petgraph::graph::NodeIndex)>,
        > = HashMap::new();
        let mut pkg_member_lower: HashMap<(String, String), petgraph::graph::NodeIndex> =
            HashMap::new();
        Self::index_routine_lookup_targets(
            graph,
            &mut lower_qualified,
            &mut bare_name_lower,
            &mut bare_name_schemas,
            &mut pkg_member_lower,
        );
        Self::resolve_via(
            graph,
            &MapLookup {
                lower_qualified: &lower_qualified,
                bare_name_lower: &bare_name_lower,
                bare_name_schemas: &bare_name_schemas,
                pkg_member_lower: &pkg_member_lower,
            },
        );
    }

    /// 5a-3 (issue #202 Tier 4): the same resolve pass as
    /// [`Self::resolve_unresolved_nodes`], but the four survivor indexes live in
    /// disk-resident sorted runs built on `temp_base`
    /// ([`crate::graph::runmerge`]) instead of four RAM hash maps. Returns the
    /// build bill for the `stage=shard_resolve` ledger line; the run files are
    /// removed when the internal `RunLookup` drops.
    pub(crate) fn resolve_unresolved_nodes_runs(
        graph: &mut CodeGraph,
        temp_base: &std::path::Path,
        run_cap: usize,
    ) -> crate::error::Result<ResolveRunStats> {
        let lookup = RunLookup::from_graph(graph, temp_base, run_cap)?;
        let stats = lookup.stats();
        Self::resolve_via(graph, &lookup);
        Ok(stats)
    }

    fn index_routine_lookup_targets(
        graph: &CodeGraph,
        lower_qualified: &mut HashMap<String, petgraph::graph::NodeIndex>,
        bare_name_lower: &mut HashMap<String, Vec<petgraph::graph::NodeIndex>>,
        bare_name_schemas: &mut HashMap<String, Vec<(Option<String>, petgraph::graph::NodeIndex)>>,
        pkg_member_lower: &mut HashMap<(String, String), petgraph::graph::NodeIndex>,
    ) {
        for idx in graph.node_indices() {
            let routine_id = match &graph[idx] {
                Node::Procedure { id, .. } | Node::Function { id, .. } => id,
                _ => continue,
            };
            let qualified_lower = routine_id.to_string().to_lowercase();
            // First registration wins (prefer real nodes over unresolved that
            // may have been inserted into proc_index during edge creation).
            lower_qualified.entry(qualified_lower).or_insert(idx);

            let name_lower = routine_id.name.to_lowercase();
            bare_name_lower
                .entry(name_lower.clone())
                .or_default()
                .push(idx);
            bare_name_schemas
                .entry(name_lower)
                .or_default()
                .push((routine_id.schema.as_ref().map(|s| s.to_lowercase()), idx));

            if let Some(ref pkg) = routine_id.package {
                pkg_member_lower
                    .entry((pkg.to_lowercase(), routine_id.name.to_lowercase()))
                    .or_insert(idx);
            }
            // For schema-qualified standalone routines, also index as if
            // schema were a package name (schema-as-package fallback).
            if let Some(ref schema) = routine_id.schema {
                if routine_id.package.is_none() {
                    pkg_member_lower
                        .entry((schema.to_lowercase(), routine_id.name.to_lowercase()))
                        .or_insert(idx);
                }
            }
        }
    }

    /// Shared resolve engine: identical decisions for every [`RoutineLookup`]
    /// backend, so a twin run of the maps and runs backends must produce a
    /// byte-identical graph (issue #202 5a-3 twin red-line).
    fn resolve_via(graph: &mut CodeGraph, lookup: &dyn RoutineLookup) {
        // ── Collect unresolved nodes ──
        let unresolved: Vec<petgraph::graph::NodeIndex> = graph
            .node_indices()
            .filter(|idx| matches!(&graph[*idx], Node::Unresolved { .. }))
            .collect();

        let mut to_remove: Vec<petgraph::graph::NodeIndex> = Vec::new();
        let mut resolved_count: usize = 0;
        let mut noise_count: usize = 0;
        let mut candidate_index: Option<RoutineCandidateIndex> = None;
        let mut survivor_nearest_emitted: usize = 0;
        let mut survivor_nearest_omitted: usize = 0;

        for &unres_idx in &unresolved {
            let raw_expr: String = match &graph[unres_idx] {
                Node::Unresolved { raw_expr, .. } => (**raw_expr).clone(),
                _ => continue,
            };
            if let Some(rule) = noise_rule(&raw_expr) {
                crate::parse_log::info(
                    "(post-pass)",
                    &format!("noise-filtered '{}' (rule: {})", raw_expr, rule),
                );
                noise_count += 1;
                to_remove.push(unres_idx);
                continue;
            }

            // ── Collect caller schemas from incoming edges for disambiguation ──
            let caller_schemas: Vec<Option<String>> = graph
                .neighbors_directed(unres_idx, petgraph::Direction::Incoming)
                .filter_map(|src| match &graph[src] {
                    Node::Procedure { id, .. } | Node::Function { id, .. } => {
                        Some(id.schema.as_ref().map(|s| s.to_lowercase()))
                    }
                    _ => None,
                })
                .collect();

            // ── Try to resolve ──
            match try_resolve_via(&raw_expr, lookup, &caller_schemas) {
                ResolveOutcome::Resolved(target_idx, strategy) => {
                    if target_idx == unres_idx {
                        continue; // shouldn't happen, but guard
                    }

                    use petgraph::visit::EdgeRef;
                    let incoming: Vec<(petgraph::graph::NodeIndex, Option<String>, Edge)> = graph
                        .edges_directed(unres_idx, petgraph::Direction::Incoming)
                        .map(|e| {
                            let src = e.source();
                            let schema = match &graph[src] {
                                Node::Procedure { id, .. } | Node::Function { id, .. } => {
                                    id.schema.as_ref().map(|s| s.to_lowercase())
                                }
                                _ => None,
                            };
                            (src, schema, e.weight().clone())
                        })
                        .collect();

                    // When Strategy 5 is the deciding factor AND multiple distinct
                    // caller schemas exist, resolve each edge independently based on
                    // that edge's source-node schema. Otherwise, all edges go to the
                    // same target (caller-independent strategies are correct for all).
                    // Only count non-None schemas (Proc/Function callers); non-Proc
                    // callers such as Trigger/Package bodies don't carry schema context.
                    let distinct_schemas: std::collections::HashSet<&str> = incoming
                        .iter()
                        .filter_map(|(_, s, _)| s.as_deref())
                        .collect();
                    let needs_per_edge =
                        strategy == ResolutionStrategy::CallerSchema && distinct_schemas.len() > 1;

                    for (src, src_schema, weight) in incoming {
                        let edge_target = if needs_per_edge {
                            let single_schema: Vec<Option<String>> = vec![src_schema];
                            match try_resolve_via(&raw_expr, lookup, &single_schema) {
                                ResolveOutcome::Resolved(idx, _) => idx,
                                ResolveOutcome::Miss(_) => target_idx,
                            }
                        } else {
                            target_idx
                        };

                        graph.add_edge(src, edge_target, weight);
                    }
                    to_remove.push(unres_idx);
                    resolved_count += 1;
                }
                ResolveOutcome::Miss(trace) => {
                    let formatted = if survivor_nearest_emitted < MAX_SURVIVOR_NEAREST_DIAGNOSTICS {
                        let index = candidate_index.get_or_insert_with(|| {
                            RoutineCandidateIndex::build_from_targets(
                                &lookup.qualified_targets(),
                                graph,
                            )
                        });
                        let nearest = index.nearest(&raw_expr, 3, 3);
                        survivor_nearest_emitted += 1;
                        format_survivor_diagnostic(&raw_expr, &trace, &nearest)
                    } else {
                        survivor_nearest_omitted += 1;
                        format_survivor_diagnostic_without_nearest(&raw_expr, &trace)
                    };
                    crate::parse_log::warn("(post-pass)", &formatted);
                }
            }
        }

        let survivors = unresolved.len() - resolved_count - noise_count;
        if survivor_nearest_omitted > 0 {
            crate::parse_log::info(
                "(post-pass)",
                &format!(
                    "nearest-candidate diagnostics capped at {} ({} additional survivors omitted)",
                    MAX_SURVIVOR_NEAREST_DIAGNOSTICS, survivor_nearest_omitted
                ),
            );
        }
        crate::parse_log::info(
            "(post-pass)",
            &format!(
                "resolve_unresolved_nodes: created={} resolved={} noise={} survivors={}",
                unresolved.len(),
                resolved_count,
                noise_count,
                survivors
            ),
        );

        // ── Remove resolved/filtered nodes ──
        // petgraph::Graph::remove_node swaps the last node into the freed slot,
        // so indices shift on each removal. Remove in descending index order
        // (with dedup) to keep all pending indices in to_remove valid.
        to_remove.sort_unstable();
        to_remove.dedup();
        for idx in to_remove.into_iter().rev() {
            graph.remove_node(idx);
        }
    }

    #[cfg(feature = "java")]
    pub(crate) fn add_java_method_nodes_from_parsed(
        java_results: &[crate::parser::java_method::JavaParseResult],
        graph: &mut CodeGraph,
        _proc_index: &mut HashMap<RoutineId, petgraph::graph::NodeIndex>,
        mapper_index: &HashMap<String, petgraph::graph::NodeIndex>,
    ) {
        let mut class_index: HashMap<String, petgraph::graph::NodeIndex> = HashMap::new();
        let mut method_index: HashMap<String, petgraph::graph::NodeIndex> = HashMap::new();
        let mut simple_name_to_fqn: HashMap<String, String> = HashMap::new();
        let mut import_map: HashMap<PathBuf, HashMap<String, String>> = HashMap::new();

        for result in java_results {
            let mut file_imports = HashMap::new();
            for import in &result.imports {
                if let Some(simple) = import.rsplit('.').next() {
                    file_imports.insert(simple.to_string(), import.clone());
                }
            }
            import_map.insert(result.file.clone(), file_imports);
            for class in &result.classes {
                simple_name_to_fqn.insert(class.name.clone(), class.fqn.clone());
            }
        }

        let mut method_to_mappers: HashMap<String, Vec<(String, petgraph::graph::NodeIndex)>> =
            HashMap::new();
        for (key, &idx) in mapper_index.iter() {
            if let Some((_, method)) = key.rsplit_once('.') {
                method_to_mappers
                    .entry(method.to_string())
                    .or_default()
                    .push((key.clone(), idx));
            }
        }

        for result in java_results {
            for class in &result.classes {
                class_index.entry(class.fqn.clone()).or_insert_with(|| {
                    let node = Node::JavaClass {
                        fqn: class.fqn.clone(),
                        name: class.name.clone(),
                        package: if class.package.is_empty() {
                            None
                        } else {
                            Some(class.package.clone())
                        },
                        file: class.file.clone(),
                        line: class.line,
                    };
                    graph.add_node(node)
                });
            }
        }

        for result in java_results {
            for class in &result.classes {
                let class_idx = class_index[&class.fqn];
                if let Some(extends_name) = &class.extends {
                    if let Some(parent_fqn) = resolve_fqn(
                        extends_name,
                        &simple_name_to_fqn,
                        import_map.get(&result.file),
                    ) {
                        if let Some(&parent_idx) = class_index.get(&parent_fqn) {
                            graph.add_edge(
                                class_idx,
                                parent_idx,
                                Edge::Extends {
                                    location: SourceLocation {
                                        file: Arc::new(class.file.clone()),
                                        line: class.line,
                                    },
                                },
                            );
                        }
                    }
                }
                for iface_name in &class.implements {
                    if let Some(iface_fqn) = resolve_fqn(
                        iface_name,
                        &simple_name_to_fqn,
                        import_map.get(&result.file),
                    ) {
                        if let Some(&iface_idx) = class_index.get(&iface_fqn) {
                            graph.add_edge(
                                class_idx,
                                iface_idx,
                                Edge::Implements {
                                    location: SourceLocation {
                                        file: Arc::new(class.file.clone()),
                                        line: class.line,
                                    },
                                },
                            );
                        }
                    }
                }
            }
        }

        for result in java_results {
            for method in &result.methods {
                let method_fqn = format!("{}.{}", method.class_fqn, method.name);
                let method_idx = *method_index.entry(method_fqn.clone()).or_insert_with(|| {
                    let node = Node::JavaMethod {
                        fqn: method_fqn.clone(),
                        class_fqn: method.class_fqn.clone(),
                        name: method.name.clone(),
                        signature: method.signature.clone(),
                        file: method.file.clone(),
                        line: method.line,
                    };
                    graph.add_node(node)
                });

                if let Some(&class_idx) = class_index.get(&method.class_fqn) {
                    graph.add_edge(class_idx, method_idx, Edge::ContainsMethod);
                }
            }
        }

        for result in java_results {
            for method in &result.methods {
                let method_fqn = format!("{}.{}", method.class_fqn, method.name);
                let method_idx = method_index[&method_fqn];

                for call in &method.calls {
                    let location = SourceLocation {
                        file: Arc::new(method.file.clone()),
                        line: call.line,
                    };

                    if is_sqlsession_method(&call.method) {
                        if let Some(ns_id) = call.string_args.first() {
                            if let Some(&mapper_idx) = mapper_index.get(ns_id) {
                                graph.add_edge(
                                    method_idx,
                                    mapper_idx,
                                    Edge::InvokesMapper { location },
                                );
                                continue;
                            }
                        }
                    }

                    if let Some(obj) = &call.object {
                        if let Some(obj_fqn) =
                            resolve_fqn(obj, &simple_name_to_fqn, import_map.get(&result.file))
                        {
                            let mapper_key = format!("{}.{}", obj_fqn, call.method);
                            if let Some(&mapper_idx) = mapper_index.get(&mapper_key) {
                                graph.add_edge(
                                    method_idx,
                                    mapper_idx,
                                    Edge::InvokesMapper { location },
                                );
                                continue;
                            }

                            let mut found_mapper = false;
                            if let Some(candidates) = method_to_mappers.get(&call.method) {
                                for (key, mapper_idx) in candidates {
                                    if let Some((ns, _)) = key.rsplit_once('.') {
                                        let ns_simple = ns.rsplit('.').next().unwrap_or(ns);
                                        if names_match(obj, ns_simple) {
                                            graph.add_edge(
                                                method_idx,
                                                *mapper_idx,
                                                Edge::InvokesMapper {
                                                    location: location.clone(),
                                                },
                                            );
                                            found_mapper = true;
                                            break;
                                        }
                                    }
                                }
                            }
                            if found_mapper {
                                continue;
                            }

                            let callee_fqn = format!("{}.{}", method.class_fqn, call.method);
                            if let Some(&callee_idx) = method_index.get(&callee_fqn) {
                                graph.add_edge(
                                    method_idx,
                                    callee_idx,
                                    Edge::CallsJava { location },
                                );
                                continue;
                            }
                        } else {
                            let mut found_mapper = false;
                            if let Some(candidates) = method_to_mappers.get(&call.method) {
                                for (key, mapper_idx) in candidates {
                                    if let Some((ns, _)) = key.rsplit_once('.') {
                                        let ns_simple = ns.rsplit('.').next().unwrap_or(ns);
                                        if names_match(obj, ns_simple) {
                                            graph.add_edge(
                                                method_idx,
                                                *mapper_idx,
                                                Edge::InvokesMapper {
                                                    location: location.clone(),
                                                },
                                            );
                                            found_mapper = true;
                                            break;
                                        }
                                    }
                                }
                            }
                            if found_mapper {
                                continue;
                            }

                            let callee_fqn = format!("{}.{}", method.class_fqn, call.method);
                            if let Some(&callee_idx) = method_index.get(&callee_fqn) {
                                graph.add_edge(
                                    method_idx,
                                    callee_idx,
                                    Edge::CallsJava { location },
                                );
                            }
                        }
                    } else {
                        let callee_fqn = format!("{}.{}", method.class_fqn, call.method);
                        if let Some(&callee_idx) = method_index.get(&callee_fqn) {
                            graph.add_edge(method_idx, callee_idx, Edge::CallsJava { location });
                        }
                    }
                }
            }
        }

        for result in java_results {
            if result.di_injections.is_empty() {
                continue;
            }
            let file_imports = import_map.get(&result.file);
            let owning_class = result.classes.first();
            let Some(owning_class) = owning_class else {
                continue;
            };
            let Some(&owning_class_idx) = class_index.get(&owning_class.fqn) else {
                continue;
            };

            for injection in &result.di_injections {
                let target_fqn =
                    resolve_fqn(&injection.type_name, &simple_name_to_fqn, file_imports);
                let Some(target_fqn) = target_fqn else {
                    continue;
                };
                let Some(&target_class_idx) = class_index.get(&target_fqn) else {
                    continue;
                };

                let location = SourceLocation {
                    file: Arc::new(result.file.clone()),
                    line: injection.line,
                };
                graph.add_edge(
                    owning_class_idx,
                    target_class_idx,
                    Edge::CallsJava { location },
                );
            }
        }

        // Bridge: connect JavaSql nodes to their parent JavaMethod.
        // JavaSql nodes are created in a prior pass (add_java_nodes_from_parsed)
        // without method edges. Now that JavaMethod nodes exist, link them.
        let mut javasql_indices: Vec<petgraph::graph::NodeIndex> = Vec::new();
        for idx in graph.node_indices() {
            if matches!(graph[idx], Node::JavaSql { .. }) {
                javasql_indices.push(idx);
            }
        }
        for idx in javasql_indices {
            if let Node::JavaSql {
                ref class_name,
                ref method_name,
                ..
            } = graph[idx]
            {
                let m = match method_name {
                    Some(m) => m,
                    None => continue,
                };
                let c = class_name.as_deref().unwrap_or("");
                // Resolve short class name to FQN, then build method FQN
                let class_fqn = simple_name_to_fqn
                    .get(c)
                    .cloned()
                    .unwrap_or_else(|| c.to_string());
                let method_fqn = format!("{}.{}", class_fqn, m);
                if let Some(&method_idx) = method_index.get(&method_fqn) {
                    graph.add_edge(method_idx, idx, Edge::ContainsSql);
                }
            }
        }
    }

    #[cfg(feature = "jsp")]
    pub(crate) fn bridge_jsp_to_java_methods(
        graph: &mut CodeGraph,
        jsp_files: &[crate::parser::jsp_loader::JspFileResult],
        simple_to_fqn: &HashMap<String, String>,
    ) {
        if jsp_files.is_empty() {
            return;
        }
        let bridge = JspJavaBridgeIndex::from_graph(graph);

        let mut file_to_jsp: HashMap<PathBuf, petgraph::graph::NodeIndex> = HashMap::new();
        for idx in graph.node_indices() {
            if let Node::JspPage { ref path, .. } = graph[idx] {
                file_to_jsp.insert(path.clone(), idx);
            }
        }

        for jsp_file in jsp_files {
            if jsp_file.java_refs.is_empty() {
                continue;
            }
            let Some(&jsp_idx) = file_to_jsp.get(&jsp_file.file) else {
                continue;
            };
            bridge.bridge_file(graph, jsp_idx, &jsp_file.java_refs, simple_to_fqn);
        }
    }
}

#[cfg(feature = "jsp")]
pub(crate) struct JspJavaBridgeIndex {
    method_index: HashMap<String, petgraph::graph::NodeIndex>,
    class_index: HashMap<String, petgraph::graph::NodeIndex>,
}

#[cfg(feature = "jsp")]
impl JspJavaBridgeIndex {
    pub(crate) fn from_graph(graph: &CodeGraph) -> Self {
        let mut method_index: HashMap<String, petgraph::graph::NodeIndex> = HashMap::new();
        let mut class_index: HashMap<String, petgraph::graph::NodeIndex> = HashMap::new();
        for idx in graph.node_indices() {
            match &graph[idx] {
                Node::JavaMethod { ref fqn, .. } => {
                    method_index.insert(fqn.clone(), idx);
                }
                Node::JavaClass { ref fqn, .. } => {
                    class_index.insert(fqn.clone(), idx);
                }
                _ => {}
            }
        }
        Self {
            method_index,
            class_index,
        }
    }

    pub(crate) fn bridge_chunk(
        &self,
        graph: &mut CodeGraph,
        jsp_files: &[crate::parser::jsp_loader::JspFileResult],
        page_indices: &[petgraph::graph::NodeIndex],
        simple_to_fqn: &HashMap<String, String>,
    ) {
        for (jsp_file, &jsp_idx) in jsp_files.iter().zip(page_indices.iter()) {
            if jsp_file.java_refs.is_empty() {
                continue;
            }
            self.bridge_file(graph, jsp_idx, &jsp_file.java_refs, simple_to_fqn);
        }
    }

    fn bridge_file(
        &self,
        graph: &mut CodeGraph,
        jsp_idx: petgraph::graph::NodeIndex,
        java_refs: &[crate::parser::jsp_types::JspJavaRef],
        simple_to_fqn: &HashMap<String, String>,
    ) {
        for r in java_refs {
            let class_fqn = simple_to_fqn
                .get(&r.class_name)
                .cloned()
                .unwrap_or_else(|| r.class_name.clone());
            let location = crate::graph::SourceLocation {
                file: Arc::new(PathBuf::new()),
                line: r.line,
            };
            if r.method_name == "<init>" {
                if let Some(&class_idx) = self.class_index.get(&class_fqn) {
                    graph.add_edge(jsp_idx, class_idx, Edge::CallsJava { location });
                }
            } else {
                let method_fqn = format!("{}.{}", class_fqn, r.method_name);
                if let Some(&method_idx) = self.method_index.get(&method_fqn) {
                    graph.add_edge(jsp_idx, method_idx, Edge::CallsJava { location });
                }
            }
        }
    }
}

#[cfg(feature = "java")]
fn resolve_fqn(
    simple_name: &str,
    simple_name_to_fqn: &HashMap<String, String>,
    file_imports: Option<&HashMap<String, String>>,
) -> Option<String> {
    if simple_name.contains('.') {
        return Some(simple_name.to_string());
    }
    if let Some(imports) = file_imports {
        if let Some(fqn) = imports.get(simple_name) {
            return Some(fqn.clone());
        }
    }
    if let Some(fqn) = simple_name_to_fqn.get(simple_name) {
        return Some(fqn.clone());
    }
    None
}

#[cfg(feature = "java")]
fn is_sqlsession_method(method: &str) -> bool {
    matches!(
        method,
        "selectList"
            | "selectOne"
            | "selectMap"
            | "select"
            | "insert"
            | "update"
            | "delete"
            | "query"
            | "queryForList"
            | "queryForObject"
    )
}

#[cfg(feature = "java")]
fn names_match(field_name: &str, class_name: &str) -> bool {
    if field_name == class_name {
        return true;
    }
    let mut chars = field_name.chars();
    if let Some(first) = chars.next() {
        let capitalized = first.to_uppercase().to_string() + chars.as_str();
        if capitalized == class_name {
            return true;
        }
    }
    false
}

/// Check if an unresolved node's `raw_expr` is clearly not a routine name.
///
/// Filters out AST debug strings from dynamic SQL (PlVariable, BinaryOp,
/// FunctionCall, Literal), object member access (SELF.xxx), PL/SQL collection
/// methods (.EXTEND, .TRIM, .DELETE), and known system packages/functions.
fn noise_rule(raw_expr: &str) -> Option<&'static str> {
    let trimmed = raw_expr.trim();
    if trimmed.starts_with("PlVariable(")
        || trimmed.starts_with("BinaryOp ")
        || trimmed.starts_with("BinaryOp{")
        || trimmed.starts_with("FunctionCall ")
        || trimmed.starts_with("FunctionCall{")
        || trimmed.starts_with("Literal(")
        || trimmed.starts_with("ColumnRef(")
    {
        return Some("ast-debug-string");
    }
    let upper = trimmed.to_uppercase();
    if upper.starts_with("SELF.") {
        return Some("self-member");
    }
    if upper.ends_with(".EXTEND")
        || upper.ends_with(".TRIM")
        || upper.ends_with(".DELETE")
        || upper.ends_with(".COUNT")
        || upper.ends_with(".FIRST")
        || upper.ends_with(".LAST")
        || upper.ends_with(".NEXT")
        || upper.ends_with(".PRIOR")
        || upper.ends_with(".EXISTS")
    {
        return Some("collection-method");
    }
    if ogsql_parser::parser::function_registry::lookup_builtin_meta(trimmed).is_some() {
        return Some("builtin-function");
    }
    None
}

/// Which resolution strategy succeeded.
///
/// Used in `resolve_unresolved_nodes` to decide whether per-edge rewiring is
/// needed: Strategy 5 (CallerSchema) is caller-dependent — when multiple
/// distinct caller schemas share the same unresolved node, each edge must be
/// rewired to the target matching that edge's source-node schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResolutionStrategy {
    /// Strategy 1: Case-insensitive exact qualified-name match
    ExactQualified,
    /// Strategy 2: Bare name extracted from qualified (single unambiguous match)
    BareNameQualified,
    /// Strategy 3: Qualified prefix treated as package name
    SchemaAsPackage,
    /// Strategy 4: Unqualified bare name (single unambiguous match)
    SingleBareName,
    /// Strategy 5: Caller-schema disambiguation — **caller-dependent**
    CallerSchema,
    /// Strategy 6: Prefer schema=None (default schema)
    DefaultSchema,
    /// Strategy 7: Ambiguous — pick first candidate (best-effort)
    Ambiguous,
}

/// Outcome of multi-strategy routine resolution.
///
/// Either `Resolved(idx, strategy)` on success, or `Miss(trace)` with a
/// diagnostic trace explaining why all 7 strategies failed.
#[derive(Debug, Clone)]
pub(crate) enum ResolveOutcome {
    Resolved(petgraph::graph::NodeIndex, ResolutionStrategy),
    Miss(StrategyTrace),
}

/// Diagnostic trace for a failed resolution attempt.
///
/// Records per-strategy state at the time each strategy ran, so that
/// downstream consumers (logging, survivor reporting) can root-cause WHY
/// a reference could not be resolved.
///
/// Field conventions:
/// - `parsed_schema` / `parsed_name`: split of `raw_name` via `rsplit_once('.')`.
/// - `s1_qualified_key`: the lowercased `raw_name` used as the key in S1.
/// - `s1_hit` / `s3_hit`: whether that strategy's lookup succeeded.
/// - `s3_lookup`: the `(pkg_part_lower, name_part_lower)` pair used in S3,
///   or `None` when `raw_name` contained no dot.
/// - `caller_schemas`: snapshot of the caller-schema slice passed in.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub(crate) struct StrategyTrace {
    pub parsed_schema: Option<String>,
    pub parsed_name: String,
    pub s1_qualified_key: String,
    pub s1_hit: bool,
    pub s3_lookup: Option<(String, String)>,
    pub s3_hit: bool,
    pub caller_schemas: Vec<Option<String>>,
}

/// Multi-strategy routine resolution for unresolved nodes.
///
/// Resolution priority:
/// 1. Case-insensitive exact qualified-name match
/// 2. Qualified name → bare-name (unique match)
/// 3. Qualified name → schema-as-package lookup
/// 4. Unqualified bare name → unique match
/// 5. Ambiguous bare name → caller-schema disambiguation
/// 6. Ambiguous bare name → schema=None (default-schema) preference
/// 7. Ambiguous bare name → first candidate (best-effort)
/// Test/compat wrapper over [`try_resolve_via`] with the RAM-map backend.
#[cfg(test)]
fn try_resolve_routine(
    raw_name: &str,
    lower_qualified: &HashMap<String, petgraph::graph::NodeIndex>,
    bare_name_lower: &HashMap<String, Vec<petgraph::graph::NodeIndex>>,
    bare_name_schemas: &HashMap<String, Vec<(Option<String>, petgraph::graph::NodeIndex)>>,
    pkg_member_lower: &HashMap<(String, String), petgraph::graph::NodeIndex>,
    caller_schemas: &[Option<String>],
) -> ResolveOutcome {
    try_resolve_via(
        raw_name,
        &MapLookup {
            lower_qualified,
            bare_name_lower,
            bare_name_schemas,
            pkg_member_lower,
        },
        caller_schemas,
    )
}

/// 5a-3 (issue #202 Tier 4): backend seam for the resolve post-pass. The five
/// methods mirror the four RAM survivor indexes plus the diagnostic target
/// list. All keys arrive already lowercased; all returned numbers are petgraph
/// node indices.
pub(crate) trait RoutineLookup {
    /// Strategy 1 key: qualified display name → first-registered routine.
    fn qualified(&self, key: &str) -> Option<u32>;
    /// All routines sharing a bare name, ascending by node index (S2/S4 only
    /// test `len == 1`, order matters solely for determinism).
    fn bare(&self, key: &str) -> Option<Vec<u32>>;
    /// `(schema, node)` pairs for a bare name, ascending by node index — S5–S7
    /// pick the first match in this order, which replicates the RAM map's
    /// insertion order because nodes are indexed in ascending order.
    fn bare_schemas(&self, key: &str) -> Option<Vec<(Option<String>, u32)>>;
    /// Strategy 3 key: `(package_or_schema, member)`, both parts lowercased.
    fn pkg_member(&self, pkg: &str, name: &str) -> Option<u32>;
    /// Distinct routine nodes backing nearest-candidate WARN diagnostics.
    fn qualified_targets(&self) -> Vec<u32>;
}

/// The pre-5a-3 backend: four in-RAM hash indexes.
struct MapLookup<'a> {
    lower_qualified: &'a HashMap<String, petgraph::graph::NodeIndex>,
    bare_name_lower: &'a HashMap<String, Vec<petgraph::graph::NodeIndex>>,
    bare_name_schemas: &'a HashMap<String, Vec<(Option<String>, petgraph::graph::NodeIndex)>>,
    pkg_member_lower: &'a HashMap<(String, String), petgraph::graph::NodeIndex>,
}

impl RoutineLookup for MapLookup<'_> {
    fn qualified(&self, key: &str) -> Option<u32> {
        self.lower_qualified.get(key).map(|i| i.index() as u32)
    }
    fn bare(&self, key: &str) -> Option<Vec<u32>> {
        self.bare_name_lower
            .get(key)
            .map(|v| v.iter().map(|i| i.index() as u32).collect())
    }
    fn bare_schemas(&self, key: &str) -> Option<Vec<(Option<String>, u32)>> {
        self.bare_name_schemas.get(key).map(|v| {
            v.iter()
                .map(|(s, i)| (s.clone(), i.index() as u32))
                .collect()
        })
    }
    fn pkg_member(&self, pkg: &str, name: &str) -> Option<u32> {
        self.pkg_member_lower
            .get(&(pkg.to_string(), name.to_string()))
            .map(|i| i.index() as u32)
    }
    fn qualified_targets(&self) -> Vec<u32> {
        self.lower_qualified
            .values()
            .map(|i| i.index() as u32)
            .collect()
    }
}

/// Composite key for the package-member run: `pkg \u{1} name`. U+0001 cannot
/// appear in an identifier, so prefix/split is unambiguous.
fn pkg_run_key(pkg: &str, name: &str) -> String {
    format!("{pkg}\u{1}{name}")
}

/// Default per-run record cap for the run-backed resolve pass: keeps spill
/// runs small while a real corpus still spills repeatedly, exercising the
/// external merge.
pub(crate) const DEFAULT_RESOLVE_RUN_CAP: usize = 4096;

/// 5a-3 backend: the four survivor indexes as disk-resident sorted runs
/// ([`crate::graph::runmerge`]). `qualified`/`pkg_member` fold duplicate keys
/// to the smallest value (mirroring the RAM maps' `or_insert`
/// first-registration-wins over ascending indices); `bare`/`bare_schemas`
/// keep every entry, ascending by node index. The parent directory of
/// `temp_base` must already exist; run files are deleted when each
/// `DiskRunIndex` drops.
pub(crate) struct RunLookup {
    qualified: DiskRunIndex,
    bare: DiskRunIndex,
    bare_schemas: DiskRunIndex,
    pkg_member: DiskRunIndex,
}

impl RunLookup {
    pub(crate) fn from_graph(
        graph: &CodeGraph,
        temp_base: &std::path::Path,
        run_cap: usize,
    ) -> crate::error::Result<Self> {
        let sub = |tag: &str| -> PathBuf {
            let mut p = temp_base.as_os_str().to_os_string();
            p.push(format!(".{tag}"));
            PathBuf::from(p)
        };
        let mut qualified = DiskRunBuilder::create(&sub("q"), RunMode::FoldMin, run_cap)?;
        let mut bare = DiskRunBuilder::create(&sub("b"), RunMode::KeepAll, run_cap)?;
        let mut bare_schemas = DiskRunBuilder::create(&sub("bs"), RunMode::KeepAll, run_cap)?;
        let mut pkg_member = DiskRunBuilder::create(&sub("p"), RunMode::FoldMin, run_cap)?;
        for idx in graph.node_indices() {
            let routine_id = match &graph[idx] {
                Node::Procedure { id, .. } | Node::Function { id, .. } => id,
                _ => continue,
            };
            let v = idx.index() as u32;
            let name_lower = routine_id.name.to_lowercase();
            qualified.push(routine_id.to_string().to_lowercase(), None, v)?;
            bare.push(name_lower.clone(), None, v)?;
            bare_schemas.push(
                name_lower.clone(),
                routine_id.schema.as_ref().map(|s| s.to_lowercase()),
                v,
            )?;
            if let Some(ref pkg) = routine_id.package {
                pkg_member.push(pkg_run_key(&pkg.to_lowercase(), &name_lower), None, v)?;
            } else if let Some(ref schema) = routine_id.schema {
                pkg_member.push(pkg_run_key(&schema.to_lowercase(), &name_lower), None, v)?;
            }
        }
        Ok(Self {
            qualified: qualified.finish()?,
            bare: bare.finish()?,
            bare_schemas: bare_schemas.finish()?,
            pkg_member: pkg_member.finish()?,
        })
    }

    pub(crate) fn stats(&self) -> ResolveRunStats {
        ResolveRunStats {
            records: self.qualified.records
                + self.bare.records
                + self.bare_schemas.records
                + self.pkg_member.records,
            spill_runs: self.qualified.runs
                + self.bare.runs
                + self.bare_schemas.runs
                + self.pkg_member.runs,
        }
    }
}

/// Bill of the disk-run construction, for the `stage=shard_resolve` ledger line.
#[derive(Debug)]
pub(crate) struct ResolveRunStats {
    pub records: u64,
    pub spill_runs: usize,
}

impl RoutineLookup for RunLookup {
    fn qualified(&self, key: &str) -> Option<u32> {
        self.qualified.first(key)
    }
    fn bare(&self, key: &str) -> Option<Vec<u32>> {
        let all = self.bare.all(key);
        (!all.is_empty()).then(|| all.into_iter().map(|(_, v)| v).collect())
    }
    fn bare_schemas(&self, key: &str) -> Option<Vec<(Option<String>, u32)>> {
        let all = self.bare_schemas.all(key);
        (!all.is_empty()).then_some(all)
    }
    fn pkg_member(&self, pkg: &str, name: &str) -> Option<u32> {
        self.pkg_member.first(&pkg_run_key(pkg, name))
    }
    fn qualified_targets(&self) -> Vec<u32> {
        self.qualified.values()
    }
}

fn try_resolve_via(
    raw_name: &str,
    lookup: &dyn RoutineLookup,
    caller_schemas: &[Option<String>],
) -> ResolveOutcome {
    let name_lower = raw_name.to_lowercase();

    // Parse raw_name for trace: split into (schema, name) via rsplit_once('.').
    let (parsed_schema, parsed_name) = raw_name
        .rsplit_once('.')
        .map(|(s, n)| (Some(s.to_string()), n.to_string()))
        .unwrap_or_else(|| (None, raw_name.to_string()));

    // Initialize trace — fields are filled in as each strategy runs.
    let mut trace = StrategyTrace {
        parsed_schema,
        parsed_name,
        s1_qualified_key: name_lower.clone(),
        s1_hit: false,
        s3_lookup: None,
        s3_hit: false,
        caller_schemas: caller_schemas.to_vec(),
    };

    // Strategy 1: Case-insensitive exact match (handles Procedure↔Function implicitly
    // because the qualified index is keyed by display string which doesn't include kind)
    if let Some(target) = lookup.qualified(&name_lower) {
        trace.s1_hit = true;
        return ResolveOutcome::Resolved(
            petgraph::graph::NodeIndex::new(target as usize),
            ResolutionStrategy::ExactQualified,
        );
    }

    // Strategy 2: If raw_name is "schema.name", try bare name (unique match)
    if let Some(dot_pos) = raw_name.rfind('.') {
        let bare = &raw_name[dot_pos + 1..];
        let bare_lower = bare.to_lowercase();
        if let Some(matches) = lookup.bare(&bare_lower) {
            if matches.len() == 1 {
                return ResolveOutcome::Resolved(
                    petgraph::graph::NodeIndex::new(matches[0] as usize),
                    ResolutionStrategy::BareNameQualified,
                );
            }
        }
    }

    // Strategy 3: Schema-as-package: treat the prefix as a package name
    if let Some(dot_pos) = raw_name.rfind('.') {
        let pkg_part = &raw_name[..dot_pos];
        let name_part = &raw_name[dot_pos + 1..];
        let pkg_part_lower = pkg_part.to_lowercase();
        let name_part_lower = name_part.to_lowercase();
        trace.s3_lookup = Some((pkg_part_lower.clone(), name_part_lower.clone()));
        if let Some(target) = lookup.pkg_member(&pkg_part_lower, &name_part_lower) {
            trace.s3_hit = true;
            return ResolveOutcome::Resolved(
                petgraph::graph::NodeIndex::new(target as usize),
                ResolutionStrategy::SchemaAsPackage,
            );
        }
    }

    // Strategy 4: Unqualified bare name — single unambiguous match
    if !raw_name.contains('.') {
        if let Some(matches) = lookup.bare(&name_lower) {
            if matches.len() == 1 {
                return ResolveOutcome::Resolved(
                    petgraph::graph::NodeIndex::new(matches[0] as usize),
                    ResolutionStrategy::SingleBareName,
                );
            }
        }
    }

    // Strategy 5–7: Ambiguous bare-name disambiguation.
    let bare_lookup = raw_name
        .rsplit_once('.')
        .map(|(_, bare)| bare.to_lowercase())
        .unwrap_or_else(|| name_lower.clone());

    if let Some(candidates) = lookup.bare_schemas(&bare_lookup) {
        if candidates.len() > 1 {
            // Strategy 5: Prefer candidate in the caller's schema.
            for caller_schema in caller_schemas.iter().flatten() {
                if let Some(&(_, target)) = candidates
                    .iter()
                    .find(|(s, _)| s.as_deref() == Some(caller_schema.as_str()))
                {
                    return ResolveOutcome::Resolved(
                        petgraph::graph::NodeIndex::new(target as usize),
                        ResolutionStrategy::CallerSchema,
                    );
                }
            }

            // Strategy 6: No caller-schema match — prefer schema=None (default schema).
            if let Some(&(_, target)) = candidates.iter().find(|(s, _)| s.is_none()) {
                return ResolveOutcome::Resolved(
                    petgraph::graph::NodeIndex::new(target as usize),
                    ResolutionStrategy::DefaultSchema,
                );
            }

            // Strategy 7: Truly ambiguous — best-effort: pick first candidate.
            return ResolveOutcome::Resolved(
                petgraph::graph::NodeIndex::new(candidates[0].1 as usize),
                ResolutionStrategy::Ambiguous,
            );
        }
    }

    ResolveOutcome::Miss(trace)
}

/// Standard Levenshtein edit distance (case-sensitive).
///
/// Uses O(min(m,n)) memory with a two-row DP table.
#[cfg(test)]
fn levenshtein(a: &str, b: &str) -> usize {
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let a_len = a_chars.len();
    let b_len = b_chars.len();

    if a_len == 0 {
        return b_len;
    }
    if b_len == 0 {
        return a_len;
    }

    let mut prev: Vec<usize> = (0..=b_len).collect();
    let mut curr: Vec<usize> = vec![0; b_len + 1];

    for i in 1..=a_len {
        curr[0] = i;
        for j in 1..=b_len {
            let cost = if a_chars[i - 1] == b_chars[j - 1] {
                0
            } else {
                1
            };
            curr[j] = std::cmp::min(
                std::cmp::min(curr[j - 1] + 1, prev[j] + 1),
                prev[j - 1] + cost,
            );
        }
        std::mem::swap(&mut prev, &mut curr);
    }

    prev[b_len]
}

fn unresolved_creation_suffix(
    parsed: Option<(Option<&str>, Option<&str>, &str)>,
    snippet: Option<&str>,
) -> String {
    let mut out = String::new();
    if let Some((schema, package, name)) = parsed {
        out.push_str(&format!(
            "\n  parsed: {{schema:{:?}, package:{:?}, name:{:?}}}",
            schema, package, name
        ));
    }
    if let Some(s) = snippet {
        out.push('\n');
        out.push_str(s);
    }
    out
}

/// Cap per-run nearest-candidate edit-distance diagnostics in `resolve_unresolved_nodes`
/// so large corpora with many external/missing targets stay bounded instead of spinning
/// O(survivors * routines) on a single core (issue #202).
const MAX_SURVIVOR_NEAREST_DIAGNOSTICS: usize = 100;

/// Bounded Levenshtein edit distance reusing caller-owned DP buffers.
/// Returns `None` early as soon as the edit distance is guaranteed to exceed `max_distance`.
fn levenshtein_bounded(
    a_chars: &[char],
    b_chars: &[char],
    max_distance: usize,
    prev: &mut Vec<usize>,
    curr: &mut Vec<usize>,
) -> Option<usize> {
    let a_len = a_chars.len();
    let b_len = b_chars.len();
    if a_len.abs_diff(b_len) > max_distance {
        return None;
    }
    if a_len == 0 {
        return Some(b_len);
    }
    if b_len == 0 {
        return Some(a_len);
    }

    prev.clear();
    prev.extend(0..=b_len);
    curr.clear();
    curr.resize(b_len + 1, 0);

    for i in 1..=a_len {
        curr[0] = i;
        let mut row_min = i;
        let a_ch = a_chars[i - 1];
        for j in 1..=b_len {
            let cost = usize::from(a_ch != b_chars[j - 1]);
            let val = (curr[j - 1] + 1).min(prev[j] + 1).min(prev[j - 1] + cost);
            curr[j] = val;
            if val < row_min {
                row_min = val;
            }
        }
        if row_min > max_distance {
            return None;
        }
        std::mem::swap(prev, curr);
    }

    let dist = prev[b_len];
    (dist <= max_distance).then_some(dist)
}

/// Pre-lowercased, length-bucketed index of routine bare names for fast
/// bounded edit-distance candidate lookup.
struct RoutineCandidateIndex {
    by_len: HashMap<usize, Vec<(Vec<char>, RoutineId)>>,
}

impl RoutineCandidateIndex {
    #[cfg(test)]
    fn build(
        lower_qualified: &HashMap<String, petgraph::graph::NodeIndex>,
        graph: &CodeGraph,
    ) -> Self {
        let targets: Vec<u32> = lower_qualified.values().map(|i| i.index() as u32).collect();
        Self::build_from_targets(&targets, graph)
    }

    fn build_from_targets(targets: &[u32], graph: &CodeGraph) -> Self {
        let mut by_len: HashMap<usize, Vec<(Vec<char>, RoutineId)>> = HashMap::new();
        for &target in targets {
            let idx = petgraph::graph::NodeIndex::new(target as usize);
            let routine_id = match &graph[idx] {
                Node::Procedure { id, .. } | Node::Function { id, .. } => id,
                _ => continue,
            };
            let chars: Vec<char> = routine_id.name.to_lowercase().chars().collect();
            by_len
                .entry(chars.len())
                .or_default()
                .push((chars, routine_id.clone()));
        }
        Self { by_len }
    }

    fn nearest(
        &self,
        raw_name: &str,
        max_distance: usize,
        limit: usize,
    ) -> Vec<(usize, RoutineId)> {
        if limit == 0 {
            return Vec::new();
        }
        let bare_chars: Vec<char> = raw_name
            .rsplit_once('.')
            .map(|(_, b)| b)
            .unwrap_or(raw_name)
            .to_lowercase()
            .chars()
            .collect();
        let bare_len = bare_chars.len();
        let min_len = bare_len.saturating_sub(max_distance);
        let max_len = bare_len.saturating_add(max_distance);

        let mut candidates: Vec<(usize, RoutineId)> = Vec::new();
        let mut prev = Vec::with_capacity(max_len + 1);
        let mut curr = Vec::with_capacity(max_len + 1);

        for len in min_len..=max_len {
            let Some(bucket) = self.by_len.get(&len) else {
                continue;
            };
            for (name_chars, routine_id) in bucket {
                if let Some(dist) =
                    levenshtein_bounded(&bare_chars, name_chars, max_distance, &mut prev, &mut curr)
                {
                    candidates.push((dist, routine_id.clone()));
                }
            }
        }

        candidates.sort_by_key(|(dist, _)| *dist);
        candidates.truncate(limit);
        candidates
    }
}

/// Find nearest routine candidates by Levenshtein distance on the bare name.
///
/// Extracts the bare (unqualified) part of `raw_name` and compares it
/// against each routine's `name` field (lowercased). Returns up to `limit`
/// candidates within `max_distance`, sorted by ascending distance.
#[cfg(test)]
fn nearest_routine_candidates(
    raw_name: &str,
    lower_qualified: &HashMap<String, petgraph::graph::NodeIndex>,
    graph: &CodeGraph,
    max_distance: usize,
    limit: usize,
) -> Vec<(usize, RoutineId)> {
    RoutineCandidateIndex::build(lower_qualified, graph).nearest(raw_name, max_distance, limit)
}

fn format_survivor_trace_lines(raw_expr: &str, trace: &StrategyTrace) -> Vec<String> {
    let mut lines = Vec::with_capacity(5);
    lines.push(format!(
        "unresolved(post-pass): '{}' survived resolution",
        raw_expr
    ));
    lines.push(format!(
        "  parsed = {{schema:{:?}, package:None, name:{:?}}}",
        trace.parsed_schema, trace.parsed_name,
    ));
    lines.push(format!(
        "  S1 lower_qualified['{}'] -> miss",
        trace.s1_qualified_key
    ));
    if let Some((ref pkg, ref name)) = trace.s3_lookup {
        lines.push(format!(
            "  S3 pkg_member_lower[('{}','{}')] -> miss",
            pkg, name
        ));
    }
    lines
}

fn format_survivor_diagnostic_without_nearest(raw_expr: &str, trace: &StrategyTrace) -> String {
    format_survivor_trace_lines(raw_expr, trace).join("\n")
}

/// Format a rich survivor diagnostic string for logging.
///
/// Pure function (no I/O). The caller is responsible for writing the
/// returned string to the log via [`crate::parse_log::warn`].
fn format_survivor_diagnostic(
    raw_expr: &str,
    trace: &StrategyTrace,
    nearest: &[(usize, RoutineId)],
) -> String {
    let mut lines = format_survivor_trace_lines(raw_expr, trace);

    // Nearest candidates by edit distance
    if nearest.is_empty() {
        lines.push("  nearest by edit distance: (none within edit-distance threshold)".to_string());
    } else {
        let nearest_fmt: Vec<String> = nearest
            .iter()
            .map(|(dist, id)| {
                let fmt_opt = |o: &Option<String>| {
                    o.as_deref()
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| "None".to_string())
                };
                format!(
                    "'{}' {{schema:{},package:{},name:{},kind:{:?}}}(d={})",
                    id,
                    fmt_opt(&id.schema),
                    fmt_opt(&id.package),
                    id.name,
                    id.kind,
                    dist,
                )
            })
            .collect();
        lines.push(format!(
            "  nearest by edit distance: {}",
            nearest_fmt.join(", ")
        ));
    }

    lines.join("\n")
}

/// Normalize a table/view name for case-insensitive lookup in `table_index`.
///
/// openGauss/GaussDB (like PostgreSQL) folds unquoted identifiers to lowercase,
/// so `MV_ACCOUNT_PRIV` and `mv_account_priv` are the same object.
fn normalize_table_key(schema: Option<&str>, name: &str) -> String {
    match schema {
        Some(s) => format!("{}.{}", s.to_lowercase(), name.to_lowercase()),
        None => name.to_lowercase(),
    }
}

/// Normalize a non-table object key for case-insensitive lookup.
fn normalize_object_key(schema: Option<&str>, name: &str) -> String {
    match schema {
        Some(s) => format!("{}.{}", s.to_lowercase(), name.to_lowercase()),
        None => name.to_lowercase(),
    }
}

/// Split a `COMMENT ON COLUMN` object name into (schema, table, column).
/// Handles 2-part `["tbl", "col"]` and 3-part `["schema", "tbl", "col"]`.
fn split_comment_col_name(name: &[ogsql_parser::Ident]) -> (Option<String>, String, String) {
    if name.len() <= 2 {
        (
            None,
            name.first().map(|i| i.to_string()).unwrap_or_default(),
            name.get(1).map(|i| i.to_string()).unwrap_or_default(),
        )
    } else {
        let schema = name[..name.len() - 2]
            .iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(".");
        (
            Some(schema),
            name[name.len() - 2].to_string(),
            name[name.len() - 1].to_string(),
        )
    }
}

fn apply_deferred_column_comments(ctx: &mut GraphBuildContext) {
    for dc in &ctx.deferred_column_comments {
        let Some(&table_idx) = ctx.table_index.get(&dc.table_key) else {
            continue;
        };
        // Guard: table_index may be stale after dedup_table_view_nodes
        // merged/removed Table nodes. NodeIndex survives swap_remove only
        // if it wasn't the swapped-out last slot.
        let Some(node) = ctx.graph.node_weight_mut(table_idx) else {
            continue;
        };
        if let Node::Table { columns, .. } = node {
            for col in columns.iter_mut() {
                if col.name.eq_ignore_ascii_case(&dc.col_name) {
                    col.comment = Some(dc.comment.clone());
                    break;
                }
            }
        }
    }
}

fn split_object_name(name: &[ogsql_parser::Ident]) -> (Option<String>, String) {
    if name.len() <= 1 {
        (
            None,
            name.first().map(|i| i.to_string()).unwrap_or_default(),
        )
    } else {
        (
            Some(name[..name.len() - 1].join(".")),
            name[name.len() - 1].to_string(),
        )
    }
}

// Lowercased qualified package name (`schema.pkg`) used as the case-insensitive
// key for linking a package BODY to its SPEC. Mirrors the key built inline by
// `create_package_nodes`; kept separate to avoid a wider refactor of that fn.
fn pkg_qualified_key(name: &ogsql_parser::ast::ObjectName) -> String {
    let pkg_part = name.last().cloned().unwrap_or_default().to_lowercase();
    if name.len() > 1 {
        let schema: String = name[..name.len() - 1]
            .iter()
            .map(|i| i.to_string().to_lowercase())
            .collect::<Vec<_>>()
            .join(".");
        format!("{}.{}", schema, pkg_part)
    } else {
        pkg_part
    }
}

// Index package SPEC items by lowercased qualified package name so a package
// BODY can inherit the SPEC's public Cursor/Variable/Type declarations into
// both the call-edge extraction scope (`create_sql_edges`) and the anchor
// guard scope (`create_object_ref_edges`). SPEC and BODY are parsed as
// independent statements; without this linkage, a spec-declared symbol used
// in a body procedure is misread as a call, or a spec-declared name shadows
// a real table without guarding a BODY member routine's anchor to it.
fn build_spec_items_index(files: &[ParsedFile]) -> HashMap<String, &[PackageItem]> {
    let mut spec_items_by_pkg: HashMap<String, &[PackageItem]> = HashMap::new();
    for file in files {
        for info in &file.statements {
            if let Statement::CreatePackage(pkg) = &info.statement {
                spec_items_by_pkg.insert(pkg_qualified_key(&pkg.name), &pkg.items);
            }
        }
    }
    spec_items_by_pkg
}

fn edge_call_scope(
    graph: &CodeGraph,
    caller_idx: petgraph::graph::NodeIndex,
    callee_idx: petgraph::graph::NodeIndex,
) -> CallScope {
    let caller = extract_routine_id(&graph[caller_idx]);
    let callee = extract_routine_id(&graph[callee_idx]);
    match (caller, callee) {
        (Some(a), Some(b)) => determine_call_scope(&a, &b),
        _ => CallScope::External,
    }
}

impl Default for GraphBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use crate::graph::builder::GraphBuilder;
    use crate::graph::key::NodeKey;
    use crate::graph::{Edge, Node};
    use crate::parser::ParsedFile;
    use std::collections::HashMap;
    use std::path::PathBuf;

    fn parse_sql(sql: &str) -> Vec<ogsql_parser::StatementInfo> {
        let tokens = ogsql_parser::Tokenizer::new(sql).tokenize().unwrap();
        let mut parser = ogsql_parser::Parser::with_source(tokens, sql.to_string());
        parser.parse_with_text()
    }

    fn build_from_sql(sql: &str) -> crate::graph::CodeGraph {
        let stmts = parse_sql(sql);
        let parsed = vec![ParsedFile {
            path: PathBuf::from("test.sql"),
            statements: stmts,
            content_hash: String::new(),
        }];
        GraphBuilder::new().build(&parsed)
    }

    #[test]
    fn procedure_predicates_are_collected_under_routine_node_key() {
        let sql = r#"
            CREATE TABLE main_data(x VARCHAR(10));
            CREATE PROCEDURE P AS
              CURSOR c IS SELECT x FROM main_data;
              r c%ROWTYPE;
            BEGIN
              IF r.x = '1' THEN NULL; END IF;
            END;
        "#;
        let parsed = vec![ParsedFile {
            path: PathBuf::from("test.sql"),
            statements: parse_sql(sql),
            content_hash: String::new(),
        }];
        let mut ctx = crate::graph::builder::GraphBuildContext::new();

        GraphBuilder::build_sql_chunk(&mut ctx, &parsed);

        // #167 fix: storage keys are lowercase-normalized (matching `NodeKey::from_node`),
        // so the raw-case "P" from the source is stored as "proc:p".
        let predicates = ctx
            .procedure_predicates
            .get("proc:p")
            .expect("predicates stored by routine node key");
        assert_eq!(predicates.len(), 1);
        assert_eq!(predicates[0].confidence, crate::parser::Confidence::High);
    }

    /// Regression for the review Finding 1: `collect_procedure_predicates` /
    /// `collect_package_predicates` must build storage keys using the SAME
    /// lowercase normalization that `NodeKey::from_node` applies when
    /// `cmd_predicates` looks the key back up. Fixture procedures are declared
    /// UPPERCASE (both standalone and inside a package body) to prove the
    /// storage key isn't accidentally case-matching by coincidence.
    #[test]
    fn predicates_stored_under_lowercase_node_key() {
        let sql = r#"
            CREATE TABLE main_data(x VARCHAR(10));

            CREATE PROCEDURE PRC_STAR_MARKET AS
              CURSOR c IS SELECT x FROM main_data;
              r c%ROWTYPE;
            BEGIN
              IF r.x = '1' THEN NULL; END IF;
            END;

            CREATE OR REPLACE PACKAGE BODY PKG_MAIN AS
                PROCEDURE PRC_IN_PKG IS
                  CURSOR c IS SELECT x FROM main_data;
                  r c%ROWTYPE;
                BEGIN
                  IF r.x = '2' THEN NULL; END IF;
                END;
            END PKG_MAIN;
        "#;
        let parsed = vec![ParsedFile {
            path: PathBuf::from("test.sql"),
            statements: parse_sql(sql),
            content_hash: String::new(),
        }];
        let mut ctx = crate::graph::builder::GraphBuildContext::new();

        GraphBuilder::build_sql_chunk(&mut ctx, &parsed);

        let standalone_idx = ctx
            .graph
            .node_indices()
            .find(|&idx| {
                matches!(&ctx.graph[idx], Node::Procedure { id, .. } if id.name == "prc_star_market")
            })
            .expect("standalone procedure node exists");
        let standalone_key = NodeKey::from_node(&ctx.graph[standalone_idx]).to_string();
        let predicates = ctx
            .procedure_predicates
            .get(&standalone_key)
            .unwrap_or_else(|| {
                panic!(
                    "predicates stored under key matching NodeKey::from_node ({standalone_key}); \
                     available keys: {:?}",
                    ctx.procedure_predicates.keys().collect::<Vec<_>>()
                )
            });
        assert_eq!(predicates.len(), 1);

        let package_idx = ctx
            .graph
            .node_indices()
            .find(|&idx| {
                matches!(&ctx.graph[idx], Node::Procedure { id, .. } if id.name == "prc_in_pkg")
            })
            .expect("package procedure node exists");
        let package_key = NodeKey::from_node(&ctx.graph[package_idx]).to_string();
        let predicates = ctx
            .procedure_predicates
            .get(&package_key)
            .unwrap_or_else(|| {
                panic!(
                    "package predicates stored under key matching NodeKey::from_node ({package_key}); \
                     available keys: {:?}",
                    ctx.procedure_predicates.keys().collect::<Vec<_>>()
                )
            });
        assert_eq!(predicates.len(), 1);
    }

    /// Two builds of the same input must produce the same graph, edge order
    /// included. `HashMap`/`HashSet` iteration order varies per instance, so
    /// building twice in one process is enough to expose an order-sensitive
    /// rewrite; the fixture is the dynamic-SQL case that surfaced it.
    #[test]
    fn building_the_same_input_twice_yields_the_same_edge_order() {
        use crate::graph::builder::GraphBuildContext;
        use crate::graph::CodeGraph as CG;

        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/regress/execute_immediate_expr/cases/ei_complex_expr.sql");
        let parsed = crate::parser::parse_sql_files(&[path.clone()]);
        assert!(!parsed.is_empty(), "fixture must parse: {}", path.display());

        let edge_sequence = |graph: &CG| -> Vec<String> {
            graph
                .edge_indices()
                .map(|e| {
                    let (src, dst) = graph.edge_endpoints(e).unwrap();
                    let debug = format!("{:?}", &graph[e]);
                    let tag: String = debug
                        .chars()
                        .take_while(|c| c.is_alphanumeric() || *c == '_')
                        .collect();
                    format!("{}->{}:{}", src.index(), dst.index(), tag)
                })
                .collect()
        };
        let build_once = || {
            let mut ctx = GraphBuildContext::new();
            GraphBuilder::build_sql_chunk(&mut ctx, &parsed);
            GraphBuilder::finalize_graph(&mut ctx);
            edge_sequence(&ctx.graph)
        };

        let first = build_once();
        let second = build_once();

        let divergence = first
            .iter()
            .zip(second.iter())
            .position(|(a, b)| a != b)
            .map(|i| (i, first[i].clone(), second[i].clone()));
        assert_eq!(
            first, second,
            "the same input must produce the same edge order; first divergence at {:?}",
            divergence
        );
        assert!(
            first.len() > 10,
            "fixture should produce a non-trivial graph, got {} edges",
            first.len()
        );
    }

    /// `merge_table_access_edges` batches removals in `merge_targets` HashMap
    /// iteration order while `petgraph`'s `remove_edge` is a swap-remove, so the
    /// batch must be deleted in descending index order or an intended removal
    /// becomes a no-op. Several duplicate groups make an arbitrary order almost
    /// never come out perfectly descending.
    #[test]
    fn merge_table_access_edges_leaves_no_duplicate_across_multiple_groups() {
        use crate::graph::{AccessMode, CodeGraph, DataFlowKind, SourceLocation};
        use std::collections::HashSet;
        use std::sync::Arc;

        let file = Arc::new(PathBuf::from("t.sql"));
        let loc = |line: usize| SourceLocation {
            file: file.clone(),
            line,
        };

        let mut graph = CodeGraph::new();
        let proc_idx = graph.add_node(Node::Unresolved {
            raw_expr: Box::new("p".to_string()),
            context: Box::new("test".to_string()),
        });
        let table_idx: Vec<_> = (0..8)
            .map(|i| {
                graph.add_node(Node::Unresolved {
                    raw_expr: Box::new(format!("t{i}")),
                    context: Box::new("test".to_string()),
                })
            })
            .collect();

        // All "keep" edges first, then all "remove" edges. The removals then
        // include the last edge index, the configuration that breaks under an
        // arbitrary removal order.
        for (i, &t) in table_idx.iter().enumerate() {
            graph.add_edge(
                proc_idx,
                t,
                Edge::TableAccess {
                    flow_kind: DataFlowKind::DmlAccess,
                    modes: AccessMode::Read,
                    write_kinds: HashSet::new(),
                    location: loc(i),
                    column_analysis: crate::graph::ColumnDataSlot::Empty,
                },
            );
        }
        for (i, &t) in table_idx.iter().enumerate() {
            graph.add_edge(
                proc_idx,
                t,
                Edge::TableAccess {
                    flow_kind: DataFlowKind::DmlAccess,
                    modes: AccessMode::Write,
                    write_kinds: HashSet::new(),
                    location: loc(100 + i),
                    column_analysis: crate::graph::ColumnDataSlot::Empty,
                },
            );
        }
        assert_eq!(graph.edge_count(), 16);

        GraphBuilder::merge_table_access_edges(&mut graph, &|_| None);

        let mut seen: HashSet<(petgraph::graph::NodeIndex, petgraph::graph::NodeIndex)> =
            HashSet::new();
        for edge_idx in graph.edge_indices() {
            let (src, dst) = graph.edge_endpoints(edge_idx).unwrap();
            assert!(
                matches!(&graph[edge_idx], Edge::TableAccess { .. }),
                "non-TableAccess edge {edge_idx:?} appeared out of nowhere"
            );
            assert!(
                seen.insert((src, dst)),
                "duplicate table_access edge {src:?}->{dst:?} survived the merge"
            );
        }
        assert_eq!(
            seen.len(),
            8,
            "each of the 8 proc->table groups must collapse to exactly 1 edge, got {}",
            seen.len()
        );
        assert_eq!(graph.edge_count(), 8);
    }

    /// PR #210 review note #4: `merge_table_access_edges` read its operands through
    /// `as_inline()`, so a `Stored` operand's analysis silently dropped out of the union.
    /// The merge is now hydrate-aware — `Stored` operands reconstruct through the injected
    /// provider — and every union result must equal the all-`Inline` twin's, field for
    /// field, including the #147 `read_tables` tri-state and alias first-wins.
    #[test]
    fn should_merge_sidecar_backed_stored_operands() {
        use crate::graph::sidecar::SidecarRef;
        use crate::graph::{AccessMode, CodeGraph, ColumnDataSlot, DataFlowKind, SourceLocation};
        use crate::parser::{ColumnAnalysis, FilterOperator, FilterValue, HardFilter, TableAlias};
        use std::collections::HashSet;
        use std::sync::Arc;

        fn filter(column: &str, value: i64) -> HardFilter {
            HardFilter {
                table: None,
                column: column.to_string(),
                operator: FilterOperator::Eq,
                value: FilterValue::Integer(value),
                transform: None,
            }
        }

        fn analysis(
            hard_filters: Vec<HardFilter>,
            read_tables: Option<Vec<String>>,
            aliases: &[(&str, &str)],
        ) -> ColumnAnalysis {
            let mut a = ColumnAnalysis {
                hard_filters,
                read_tables,
                ..Default::default()
            };
            a.alias_map = aliases
                .iter()
                .map(|(alias, table)| {
                    (
                        alias.to_string(),
                        TableAlias {
                            schema: None,
                            table: table.to_string(),
                        },
                    )
                })
                .collect();
            a
        }

        let keep1 = analysis(
            vec![filter("col", 1), filter("dup", 9)],
            Some(vec!["s".into()]),
            &[("x", "A")],
        );
        let rem1 = analysis(
            vec![filter("col", 2), filter("dup", 9)],
            Some(vec!["u".into()]),
            &[("x", "B"), ("y", "C")],
        );
        // Pre-#147 shape: `read_tables: None` stays `Inline` even on a spilled store
        // (only populated slots convert), so group 2 exercises mixed operands.
        let keep2 = analysis(vec![filter("tri", 3)], None, &[]);
        let rem2 = analysis(vec![], Some(vec![]), &[]);
        let keep3 = analysis(vec![filter("a", 1)], Some(vec![]), &[]);
        let rem3 = analysis(vec![filter("a", 1), filter("b", 2)], Some(vec![]), &[]);
        let fixtures = [(keep1, rem1), (keep2, rem2), (keep3, rem3)];

        fn build_graph(
            fixtures: &[(ColumnAnalysis, ColumnAnalysis)],
            stored: bool,
        ) -> (
            CodeGraph,
            Vec<petgraph::graph::NodeIndex>,
            HashMap<u64, ColumnAnalysis>,
        ) {
            let file = Arc::new(PathBuf::from("t.sql"));
            let mut graph = CodeGraph::new();
            let proc = graph.add_node(Node::Unresolved {
                raw_expr: Box::new("p".to_string()),
                context: Box::new("test".to_string()),
            });
            let mut dsts = Vec::new();
            let mut provider_map = HashMap::new();
            for (g, (keep, rem)) in fixtures.iter().enumerate() {
                let dst = graph.add_node(Node::Unresolved {
                    raw_expr: Box::new(format!("t{g}")),
                    context: Box::new("test".to_string()),
                });
                dsts.push(dst);
                for (ca, mode, line) in [
                    (keep, AccessMode::Read, 2 * g),
                    (rem, AccessMode::Write, 2 * g + 1),
                ] {
                    let spill = stored && ca.read_tables.is_some();
                    let slot = if spill {
                        ColumnDataSlot::stored_from_inline(
                            SidecarRef {
                                offset: line as u64,
                                len: 1,
                            },
                            ca,
                            10, // Edge::TableAccess kind tag
                        )
                    } else {
                        ColumnDataSlot::Inline(Box::new(ca.clone()))
                    };
                    graph.add_edge(
                        proc,
                        dst,
                        Edge::TableAccess {
                            flow_kind: DataFlowKind::DmlAccess,
                            modes: mode,
                            write_kinds: HashSet::new(),
                            location: SourceLocation {
                                file: file.clone(),
                                line,
                            },
                            column_analysis: slot,
                        },
                    );
                    if spill {
                        // Canonical record shape (store.rs `append_column_record`): the
                        // sidecar payload carries `read_tables: None`; the slot keeps it.
                        let mut canonical = ca.clone();
                        canonical.read_tables = None;
                        provider_map.insert(line as u64, canonical);
                    }
                }
            }
            (graph, dsts, provider_map)
        }

        let (mut graph_inline, dsts_inline, _) = build_graph(&fixtures, false);
        let (mut graph_stored, dsts_stored, provider_map) = build_graph(&fixtures, true);
        assert_eq!(
            graph_stored.edge_count(),
            6,
            "fixture: three 2-edge groups per (proc, table, flow_kind) key"
        );
        assert_eq!(
            provider_map.len(),
            5,
            "only analyses with populated read_tables spill; keep2 stays Inline"
        );

        GraphBuilder::merge_table_access_edges(&mut graph_inline, &|_| None);
        // Mirrors the production provider shape: keyed by the slot's `SidecarRef`, returns the
        // canonical (read_tables-cleared) payload, then grafts the slot's inline read_tables back.
        GraphBuilder::merge_table_access_edges(&mut graph_stored, &|slot| {
            let ColumnDataSlot::Stored {
                sidecar,
                read_tables,
                ..
            } = slot
            else {
                return None;
            };
            let mut ca = provider_map.get(&sidecar.offset)?.clone();
            ca.read_tables = Some(read_tables.iter().map(|t| t.to_string()).collect());
            Some(ca)
        });

        fn merged(graph: &CodeGraph, dst: petgraph::graph::NodeIndex) -> &ColumnAnalysis {
            let mut found: Option<&ColumnAnalysis> = None;
            for e in graph.edge_indices() {
                let (_src, d) = graph.edge_endpoints(e).unwrap();
                if d != dst {
                    continue;
                }
                assert!(
                    found.is_none(),
                    "group to {dst:?} must collapse to exactly one edge"
                );
                match &graph[e] {
                    Edge::TableAccess {
                        modes,
                        column_analysis,
                        ..
                    } => {
                        assert!(
                            modes.contains(AccessMode::Read) && modes.contains(AccessMode::Write),
                            "modes must union across the merged group"
                        );
                        match column_analysis {
                            ColumnDataSlot::Inline(a) => found = Some(a),
                            other => {
                                panic!("merge result must be materialized Inline, got {other:?}")
                            }
                        }
                    }
                    other => panic!("expected only TableAccess edges, got {other:?}"),
                }
            }
            found.expect("surviving merged edge missing")
        }

        for (label, graph, dsts) in [
            ("inline", &graph_inline, &dsts_inline),
            ("stored", &graph_stored, &dsts_stored),
        ] {
            assert_eq!(
                graph.edge_count(),
                3,
                "{label}: each group collapses to one edge"
            );

            let g1 = merged(graph, dsts[0]);
            let filters1: HashSet<&HardFilter> = g1.hard_filters.iter().collect();
            assert_eq!(
                filters1.len(),
                3,
                "{label}: overlapping filters must dedup to {{col=1, col=2, dup=9}}, got {:?}",
                g1.hard_filters
            );
            assert!(filters1.contains(&filter("col", 1)), "{label}: keep filter");
            assert!(
                filters1.contains(&filter("col", 2)),
                "{label}: remove filter must not be dropped from {label} graph"
            );
            assert!(
                filters1.contains(&filter("dup", 9)),
                "{label}: shared filter"
            );
            assert_eq!(
                g1.read_tables,
                Some(vec!["s".to_string(), "u".to_string()]),
                "{label}: read_tables union must be keep-then-remove order"
            );
            assert_eq!(
                g1.alias_map.get("x"),
                Some(&TableAlias {
                    schema: None,
                    table: "A".into()
                }),
                "{label}: alias_map must stay first-wins"
            );
            assert_eq!(
                g1.alias_map.get("y"),
                Some(&TableAlias {
                    schema: None,
                    table: "C".into()
                }),
                "{label}: the remove operand's aliases must survive the union"
            );

            let g2 = merged(graph, dsts[1]);
            assert_eq!(
                g2.hard_filters,
                vec![filter("tri", 3)],
                "{label}: keep's filter must survive the mixed merge"
            );
            assert_eq!(
                g2.read_tables,
                Some(vec![]),
                "{label}: hydrated Some(empty) must not degrade to the pre-#147 None fallback"
            );

            let g3 = merged(graph, dsts[2]);
            let filters3: HashSet<&HardFilter> = g3.hard_filters.iter().collect();
            assert_eq!(
                filters3.len(),
                2,
                "{label}: dedup across hydrated operands, got {:?}",
                g3.hard_filters
            );
            assert!(filters3.contains(&filter("a", 1)), "{label}: shared filter");
            assert!(filters3.contains(&filter("b", 2)), "{label}: extra filter");
        }
    }

    /// 方案A (issue #165): merged TableAccess edges must UNION diagnostic fields,
    /// not keep only the first edge's. Two statements → same proc/table pair with
    /// distinct hard filters (and only one carrying a join condition) must both
    /// survive the merge, not just the first statement's.
    #[test]
    fn merge_table_access_unions_hard_filters_and_joins() {
        let sql = r#"
            CREATE TABLE s (col NUMBER, id NUMBER);
            CREATE TABLE u (id NUMBER);
            CREATE TABLE t (col NUMBER);

            CREATE OR REPLACE PROCEDURE p AS
            BEGIN
                INSERT INTO t(col) SELECT x.col FROM s x WHERE x.col = 1;
                INSERT INTO t(col) SELECT y.col FROM s y JOIN u z ON y.id = z.id WHERE y.col = 2;
            END;
        "#;
        let graph = build_from_sql(sql);

        let proc_idx = graph
            .node_indices()
            .find(|i| matches!(&graph[*i], Node::Procedure { id, .. } if id.name == "p"))
            .expect("procedure p should exist");
        let table_t_idx = graph
            .node_indices()
            .find(|i| matches!(&graph[*i], Node::Table { name, .. } if name == "t"))
            .expect("table t should exist");

        let write_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| {
                let (src, dst) = graph.edge_endpoints(*e).unwrap();
                src == proc_idx
                    && dst == table_t_idx
                    && matches!(&graph[*e], Edge::TableAccess { modes, .. } if modes.contains(crate::graph::AccessMode::Write))
            })
            .collect();
        assert_eq!(
            write_edges.len(),
            1,
            "the two INSERT statements into t should merge into exactly 1 TableAccess edge, got {}",
            write_edges.len()
        );

        let ca = match &graph[write_edges[0]] {
            Edge::TableAccess {
                column_analysis: crate::graph::ColumnDataSlot::Inline(ca),
                ..
            } => ca,
            other => panic!("expected TableAccess edge with column_analysis, got {other:?}"),
        };

        use crate::parser::{FilterOperator, FilterValue};

        let has_filter_1 = ca.hard_filters.iter().any(|hf| {
            hf.column == "col"
                && hf.operator == FilterOperator::Eq
                && hf.value == FilterValue::Integer(1)
        });
        let has_filter_2 = ca.hard_filters.iter().any(|hf| {
            hf.column == "col"
                && hf.operator == FilterOperator::Eq
                && hf.value == FilterValue::Integer(2)
        });
        assert!(
            has_filter_1,
            "merged hard_filters should still contain the first statement's col=1 filter, got: {:?}",
            ca.hard_filters
        );
        assert!(
            has_filter_2,
            "merged hard_filters should contain the second statement's col=2 filter \
             (this is the union bug: pre-fix code only kept the first edge's hard_filters), got: {:?}",
            ca.hard_filters
        );

        assert_eq!(
            ca.join_conditions.len(),
            1,
            "merged join_conditions should contain the join from the second statement \
             (pre-fix code kept only the first edge's join_conditions, which had none), got: {:?}",
            ca.join_conditions
        );
        let jc = &ca.join_conditions[0];
        assert_eq!(jc.left_table, "s");
        assert_eq!(jc.left_column, "id");
        assert_eq!(jc.right_table, "u");
        assert_eq!(jc.right_column, "id");

        // column_mappings must still be deduplicated (both statements produce the
        // identical mapping t.col ← s.col), not doubled by the union.
        assert_eq!(
            ca.column_mappings.len(),
            1,
            "identical column_mappings across merged statements should stay deduplicated, got: {:?}",
            ca.column_mappings
        );
    }

    #[test]
    fn package_body_creates_package_and_procedure_nodes() {
        let sql = r#"
            CREATE OR REPLACE PACKAGE BODY pkg_api AS
                PROCEDURE do_work(p_id INT) IS
                BEGIN
                    helper.validate(p_id);
                END;
            END pkg_api;
        "#;
        let graph = build_from_sql(sql);

        let package_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(&graph[*i], Node::Package { name, .. } if name == "pkg_api"))
            .collect();
        assert_eq!(package_nodes.len(), 1, "Expected exactly 1 Package node");

        let proc_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(&graph[*i], Node::Procedure { id, .. } if id.name == "do_work" && id.package == Some("pkg_api".to_string())))
            .collect();
        assert_eq!(
            proc_nodes.len(),
            1,
            "Expected 1 Procedure with package=Some(pkg_api)"
        );

        let contains_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| matches!(&graph[*e], Edge::ContainsRoutine))
            .collect();
        assert_eq!(contains_edges.len(), 1, "Expected 1 ContainsRoutine edge");
    }

    #[test]
    fn package_body_procedure_calls_have_correct_caller() {
        let sql = r#"
            CREATE OR REPLACE PACKAGE BODY pkg_api AS
                PROCEDURE do_work(p_id INT) IS
                BEGIN
                    helper.validate(p_id);
                    helper.process(p_id);
                END;
            END pkg_api;
        "#;
        let graph = build_from_sql(sql);

        let direct_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| matches!(&graph[*e], Edge::DirectCall { .. }))
            .collect();
        assert_eq!(direct_edges.len(), 2, "Expected 2 DirectCall edges");

        let dowork_idx = graph
            .node_indices()
            .find(|i| matches!(&graph[*i], Node::Procedure { id, .. } if id.name == "do_work"))
            .expect("do_work node should exist");

        for edge_idx in &direct_edges {
            let (src, _) = graph.edge_endpoints(*edge_idx).unwrap();
            assert_eq!(
                src, dowork_idx,
                "DirectCall edges should originate from do_work"
            );
        }
    }

    /// issue #158: a function's flat, schema-qualified
    /// `RETURN bigfund.par_sys_purchase.purchase_days%TYPE` signature must produce an
    /// `AnchorsOn` edge from the function to the (inferred, no-DDL)
    /// `bigfund.par_sys_purchase` table, carrying the anchored column and schema.
    #[test]
    fn should_create_anchor_edge_from_function_return_type() {
        let sql = r#"
            CREATE OR REPLACE FUNCTION BIGFUND.FNC_GET_PURCHASE_JS_DAYS
            RETURN bigfund.par_sys_purchase.purchase_days%TYPE
            IS
            BEGIN
                RETURN NULL;
            END;
        "#;
        let graph = build_from_sql(sql);

        let func_idx = graph
            .node_indices()
            .find(|i| matches!(&graph[*i], Node::Function { id, .. } if id.name.eq_ignore_ascii_case("FNC_GET_PURCHASE_JS_DAYS")))
            .expect("function node should exist");

        let anchor_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| {
                graph.edge_endpoints(*e).map(|(s, _)| s) == Some(func_idx)
                    && matches!(&graph[*e], Edge::AnchorsOn { .. })
            })
            .collect();
        assert_eq!(
            anchor_edges.len(),
            1,
            "Expected 1 AnchorsOn edge from function"
        );

        let (_, target) = graph.edge_endpoints(anchor_edges[0]).unwrap();
        match &graph[anchor_edges[0]] {
            Edge::AnchorsOn {
                kind, column, site, ..
            } => {
                assert!(matches!(kind, crate::parser::AnchorKind::PercentType));
                assert_eq!(column.as_deref(), Some("purchase_days"));
                assert!(matches!(site, crate::parser::AnchorSite::ReturnType));
            }
            other => panic!("expected Edge::AnchorsOn, got {:?}", other),
        }

        match &graph[target] {
            Node::Table {
                schema,
                name,
                explicit,
                ..
            } => {
                assert_eq!(schema.as_deref(), Some("bigfund"));
                assert_eq!(name.to_lowercase(), "par_sys_purchase");
                assert!(
                    !explicit,
                    "table with no DDL must be inferred (explicit=false)"
                );
            }
            other => panic!("expected Node::Table, got {:?}", other),
        }
    }

    /// issue #158: a procedure parameter with a flat `%ROWTYPE` signature must
    /// produce an `AnchorsOn` edge (site=Param, column=None) to the anchored table.
    #[test]
    fn should_create_anchor_edge_from_param_type() {
        let sql = r#"
            CREATE OR REPLACE PROCEDURE proc_test(p_in DAT_TRD_REPURCHASE%ROWTYPE)
            IS
            BEGIN
                NULL;
            END;
        "#;
        let graph = build_from_sql(sql);

        let proc_idx = graph
            .node_indices()
            .find(|i| matches!(&graph[*i], Node::Procedure { id, .. } if id.name.eq_ignore_ascii_case("proc_test")))
            .expect("procedure node should exist");

        let anchor_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| {
                graph.edge_endpoints(*e).map(|(s, _)| s) == Some(proc_idx)
                    && matches!(&graph[*e], Edge::AnchorsOn { .. })
            })
            .collect();
        assert_eq!(
            anchor_edges.len(),
            1,
            "Expected 1 AnchorsOn edge from procedure"
        );

        match &graph[anchor_edges[0]] {
            Edge::AnchorsOn {
                kind, column, site, ..
            } => {
                assert!(matches!(kind, crate::parser::AnchorKind::PercentRowType));
                assert_eq!(*column, None);
                assert!(matches!(site, crate::parser::AnchorSite::Param));
            }
            other => panic!("expected Edge::AnchorsOn, got {:?}", other),
        }
    }

    /// issue #158: a routine body that both `SELECT`s from a table and
    /// declares a `%TYPE` variable anchored to the same table must produce
    /// two distinct edges — `TableAccess` (DML) and `AnchorsOn` (schema
    /// anchor) — neither collapsing into or replacing the other.
    #[test]
    fn should_keep_table_access_and_anchor_edges_separate() {
        let sql = r#"
            CREATE OR REPLACE FUNCTION fnc_test RETURN INT
            IS
                v par_sys_purchase.purchase_days%TYPE;
            BEGIN
                SELECT t.purchase_days INTO v FROM par_sys_purchase t;
                RETURN v;
            END;
        "#;
        let graph = build_from_sql(sql);

        let func_idx = graph
            .node_indices()
            .find(|i| matches!(&graph[*i], Node::Function { id, .. } if id.name.eq_ignore_ascii_case("fnc_test")))
            .expect("function node should exist");
        let table_idx = graph
            .node_indices()
            .find(|i| matches!(&graph[*i], Node::Table { name, .. } if name.eq_ignore_ascii_case("par_sys_purchase")))
            .expect("par_sys_purchase table node should exist");

        let edges_between: Vec<_> = graph
            .edge_indices()
            .filter(|e| graph.edge_endpoints(*e) == Some((func_idx, table_idx)))
            .map(|e| &graph[e])
            .collect();

        let table_access_count = edges_between
            .iter()
            .filter(|e| matches!(e, Edge::TableAccess { .. }))
            .count();
        let anchor_count = edges_between
            .iter()
            .filter(|e| matches!(e, Edge::AnchorsOn { .. }))
            .count();
        assert_eq!(
            table_access_count, 1,
            "expected exactly 1 TableAccess edge, got {:?}",
            edges_between
        );
        assert_eq!(
            anchor_count, 1,
            "expected exactly 1 AnchorsOn edge, got {:?}",
            edges_between
        );

        let has_read = edges_between.iter().any(|e| {
            matches!(e, Edge::TableAccess { modes, .. } if modes.contains(crate::graph::AccessMode::Read))
        });
        assert!(has_read, "TableAccess edge must carry Read mode");
    }

    /// issue #158 (D3 non-goal / #147 guard): a `cursor%ROWTYPE` record
    /// variable must NOT produce an `AnchorsOn` edge — the cursor's query
    /// source table only gets the normal `TableAccess` edge.
    #[test]
    fn should_not_create_anchor_edge_for_cursor_rowtype() {
        let sql = r#"
            CREATE OR REPLACE PROCEDURE proc_test
            IS
                CURSOR c IS SELECT * FROM t_main;
                rec c%ROWTYPE;
            BEGIN
                OPEN c;
                CLOSE c;
            END;
        "#;
        let graph = build_from_sql(sql);

        let proc_idx = graph
            .node_indices()
            .find(|i| matches!(&graph[*i], Node::Procedure { id, .. } if id.name.eq_ignore_ascii_case("proc_test")))
            .expect("procedure node should exist");

        let anchor_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| {
                graph.edge_endpoints(*e).map(|(s, _)| s) == Some(proc_idx)
                    && matches!(&graph[*e], Edge::AnchorsOn { .. })
            })
            .collect();
        assert!(
            anchor_edges.is_empty(),
            "cursor%ROWTYPE must not produce any AnchorsOn edge, got {:?}",
            anchor_edges.iter().map(|e| &graph[*e]).collect::<Vec<_>>()
        );

        let table_idx = graph
            .node_indices()
            .find(|i| matches!(&graph[*i], Node::Table { name, .. } if name.eq_ignore_ascii_case("t_main")))
            .expect("t_main table node should exist");
        let has_table_access = graph.edge_indices().any(|e| {
            graph.edge_endpoints(e) == Some((proc_idx, table_idx))
                && matches!(&graph[e], Edge::TableAccess { .. })
        });
        assert!(
            has_table_access,
            "t_main must still get a TableAccess edge from the cursor's SELECT"
        );
    }

    /// issue #158: a package-level variable's `%TYPE` anchors to the
    /// **package** node (package-level variables belong to the package, not
    /// to any single routine), while a package member function's
    /// `RETURN ...%TYPE` signature anchors to that **routine's** node.
    #[test]
    fn should_anchor_package_level_variable_and_routine_signature() {
        let sql = r#"
            CREATE OR REPLACE PACKAGE BODY pkg_anchor AS
                v_x some_table.some_col%TYPE;

                FUNCTION f RETURN other_tbl.other_col%TYPE IS
                BEGIN
                    RETURN NULL;
                END;
            END pkg_anchor;
        "#;
        let graph = build_from_sql(sql);

        let pkg_idx = graph
            .node_indices()
            .find(|i| matches!(&graph[*i], Node::Package { name, .. } if name == "pkg_anchor"))
            .expect("package node should exist");
        let func_idx = graph
            .node_indices()
            .find(|i| matches!(&graph[*i], Node::Function { id, .. } if id.name.eq_ignore_ascii_case("f")))
            .expect("function node should exist");

        // Package-level variable anchor: pkg -> some_table, site=Variable.
        let pkg_anchor_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| {
                graph.edge_endpoints(*e).map(|(s, _)| s) == Some(pkg_idx)
                    && matches!(&graph[*e], Edge::AnchorsOn { .. })
            })
            .collect();
        assert_eq!(
            pkg_anchor_edges.len(),
            1,
            "expected exactly 1 AnchorsOn edge from the package node"
        );
        let (_, pkg_anchor_target) = graph.edge_endpoints(pkg_anchor_edges[0]).unwrap();
        match &graph[pkg_anchor_target] {
            Node::Table { name, .. } => assert_eq!(name.to_lowercase(), "some_table"),
            other => panic!("expected Node::Table, got {:?}", other),
        }
        match &graph[pkg_anchor_edges[0]] {
            Edge::AnchorsOn { column, site, .. } => {
                assert_eq!(column.as_deref(), Some("some_col"));
                assert!(matches!(site, crate::parser::AnchorSite::Variable));
            }
            other => panic!("expected Edge::AnchorsOn, got {:?}", other),
        }

        // Routine signature anchor: f -> other_tbl, site=ReturnType.
        let func_anchor_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| {
                graph.edge_endpoints(*e).map(|(s, _)| s) == Some(func_idx)
                    && matches!(&graph[*e], Edge::AnchorsOn { .. })
            })
            .collect();
        assert_eq!(
            func_anchor_edges.len(),
            1,
            "expected exactly 1 AnchorsOn edge from the package function"
        );
        let (_, func_anchor_target) = graph.edge_endpoints(func_anchor_edges[0]).unwrap();
        match &graph[func_anchor_target] {
            Node::Table { name, .. } => assert_eq!(name.to_lowercase(), "other_tbl"),
            other => panic!("expected Node::Table, got {:?}", other),
        }
        match &graph[func_anchor_edges[0]] {
            Edge::AnchorsOn { column, site, .. } => {
                assert_eq!(column.as_deref(), Some("other_col"));
                assert!(matches!(site, crate::parser::AnchorSite::ReturnType));
            }
            other => panic!("expected Edge::AnchorsOn, got {:?}", other),
        }
    }

    /// issue #158: a package-level `CURSOR` guards a package-level
    /// `%ROWTYPE` variable anchored to it — no `AnchorsOn` (or table) edge
    /// must be created for the cursor name itself.
    #[test]
    fn should_skip_package_level_cursor_rowtype() {
        let sql = r#"
            CREATE OR REPLACE PACKAGE BODY pkg_cur AS
                CURSOR c IS SELECT * FROM t_pkg_main;
                rec c%ROWTYPE;

                PROCEDURE noop IS
                BEGIN
                    NULL;
                END;
            END pkg_cur;
        "#;
        let graph = build_from_sql(sql);

        let anchor_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| matches!(&graph[*e], Edge::AnchorsOn { .. }))
            .collect();
        assert!(
            anchor_edges.is_empty(),
            "package-level cursor%ROWTYPE must not produce any AnchorsOn edge, got {:?}",
            anchor_edges.iter().map(|e| &graph[*e]).collect::<Vec<_>>()
        );

        let cursor_node = graph.node_indices().find(
            |i| matches!(&graph[*i], Node::Table { name, .. } if name.eq_ignore_ascii_case("c")),
        );
        assert!(
            cursor_node.is_none(),
            "the cursor name 'c' must never become a table node"
        );
    }

    /// A routine parameter is never a `PlDeclaration` inside
    /// the block, so the body-walking `AnchorExtractor` cannot see it
    /// without explicit injection. A `%TYPE` anchored to a parameter name
    /// must be guarded like any other local variable — not resolved into a
    /// fake inferred table.
    #[test]
    fn should_skip_type_anchored_to_param_name() {
        let sql = r#"
            CREATE OR REPLACE PROCEDURE proc_param_guard(p_emp VARCHAR2)
            IS
                v p_emp.empno%TYPE;
            BEGIN
                NULL;
            END;
        "#;
        let graph = build_from_sql(sql);

        let proc_idx = graph
            .node_indices()
            .find(|i| matches!(&graph[*i], Node::Procedure { id, .. } if id.name.eq_ignore_ascii_case("proc_param_guard")))
            .expect("procedure node should exist");

        let anchor_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| {
                graph.edge_endpoints(*e).map(|(s, _)| s) == Some(proc_idx)
                    && matches!(&graph[*e], Edge::AnchorsOn { .. })
            })
            .collect();
        assert!(
            anchor_edges.is_empty(),
            "parameter name p_emp must guard the %TYPE anchor, got {:?}",
            anchor_edges.iter().map(|e| &graph[*e]).collect::<Vec<_>>()
        );

        let fake_table = graph.node_indices().find(
            |i| matches!(&graph[*i], Node::Table { name, .. } if name.eq_ignore_ascii_case("p_emp")),
        );
        assert!(
            fake_table.is_none(),
            "parameter name p_emp must never become a table node"
        );
    }

    /// A package-level `%TYPE` anchored to an *earlier*
    /// package-level variable name must be guarded (not just cursor names),
    /// while a real table anchor on another package variable is unaffected.
    #[test]
    fn should_skip_package_var_anchored_to_earlier_package_var() {
        let sql = r#"
            CREATE OR REPLACE PACKAGE BODY pkg_var_guard AS
                v_emp employees%ROWTYPE;
                v_id v_emp.empno%TYPE;
            END pkg_var_guard;
        "#;
        let graph = build_from_sql(sql);

        let pkg_idx = graph
            .node_indices()
            .find(|i| matches!(&graph[*i], Node::Package { name, .. } if name == "pkg_var_guard"))
            .expect("package node should exist");

        let anchor_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| {
                graph.edge_endpoints(*e).map(|(s, _)| s) == Some(pkg_idx)
                    && matches!(&graph[*e], Edge::AnchorsOn { .. })
            })
            .collect();
        assert_eq!(
            anchor_edges.len(),
            1,
            "expected exactly 1 AnchorsOn edge (v_emp -> employees); v_id must be guarded, got {:?}",
            anchor_edges.iter().map(|e| &graph[*e]).collect::<Vec<_>>()
        );
        let (_, target) = graph.edge_endpoints(anchor_edges[0]).unwrap();
        match &graph[target] {
            Node::Table { name, .. } => assert_eq!(name.to_lowercase(), "employees"),
            other => panic!("expected Node::Table, got {:?}", other),
        }

        let fake_table = graph.node_indices().find(
            |i| matches!(&graph[*i], Node::Table { name, .. } if name.eq_ignore_ascii_case("v_emp")),
        );
        assert!(
            fake_table.is_none(),
            "package variable name v_emp must never become a table node"
        );
    }

    /// A package-level `TYPE ... IS RECORD (...)` name is
    /// visible to every member routine in the package (like a package-level
    /// cursor). A `%TYPE` inside a member routine's body anchored to that
    /// package-level TYPE name must be guarded, not resolved into a fake
    /// inferred table.
    #[test]
    fn should_skip_type_anchored_to_package_level_record() {
        let sql = r#"
            CREATE OR REPLACE PACKAGE BODY pkg_rec_guard AS
                TYPE pkg_rec_t IS RECORD (col1 INTEGER);

                FUNCTION f RETURN INT IS
                    v pkg_rec_t.col1%TYPE;
                BEGIN
                    RETURN NULL;
                END;
            END pkg_rec_guard;
        "#;
        let graph = build_from_sql(sql);

        let anchor_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| matches!(&graph[*e], Edge::AnchorsOn { .. }))
            .collect();
        assert!(
            anchor_edges.is_empty(),
            "package-level TYPE name pkg_rec_t must guard the member routine's %TYPE anchor, got {:?}",
            anchor_edges.iter().map(|e| &graph[*e]).collect::<Vec<_>>()
        );

        let fake_table = graph.node_indices().find(
            |i| matches!(&graph[*i], Node::Table { name, .. } if name.eq_ignore_ascii_case("pkg_rec_t")),
        );
        assert!(
            fake_table.is_none(),
            "package-level TYPE name pkg_rec_t must never become a table node"
        );
    }

    /// Issue #158 NestedType: a package-level nested `TYPE`
    /// declaration (`TABLE OF` / `RECORD (...)`) whose element/field type is
    /// `%TYPE`-anchored to a real table must produce an `AnchorsOn` edge
    /// from the **package** node (site=NestedType) — the same site used for
    /// routine-local nested TYPE declarations. A nested TYPE anchored to
    /// another package-level TYPE name must be guarded like any other
    /// package-level name collision.
    #[test]
    fn should_anchor_package_level_nested_type() {
        let sql = r#"
            CREATE OR REPLACE PACKAGE BODY pkg_nested_type AS
                TYPE t_list IS TABLE OF some_table.some_col%TYPE;
                TYPE t_rec IS RECORD (f other_table.other_col%TYPE);
                TYPE t_bad IS TABLE OF t_list.col%TYPE;
            END pkg_nested_type;
        "#;
        let graph = build_from_sql(sql);

        let pkg_idx = graph
            .node_indices()
            .find(|i| matches!(&graph[*i], Node::Package { name, .. } if name == "pkg_nested_type"))
            .expect("package node should exist");

        let anchor_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| {
                graph.edge_endpoints(*e).map(|(s, _)| s) == Some(pkg_idx)
                    && matches!(&graph[*e], Edge::AnchorsOn { .. })
            })
            .collect();
        assert_eq!(
            anchor_edges.len(),
            2,
            "expected 2 AnchorsOn edges (t_list->some_table, t_rec->other_table); t_bad must be guarded, got {:?}",
            anchor_edges.iter().map(|e| &graph[*e]).collect::<Vec<_>>()
        );

        let mut targets: Vec<(String, Option<String>)> = anchor_edges
            .iter()
            .map(|&e| {
                let (_, target) = graph.edge_endpoints(e).unwrap();
                let name = match &graph[target] {
                    Node::Table { name, .. } => name.to_lowercase(),
                    other => panic!("expected Node::Table, got {:?}", other),
                };
                let column = match &graph[e] {
                    Edge::AnchorsOn { column, site, .. } => {
                        assert!(matches!(site, crate::parser::AnchorSite::NestedType));
                        column.clone()
                    }
                    other => panic!("expected Edge::AnchorsOn, got {:?}", other),
                };
                (name, column)
            })
            .collect();
        targets.sort();
        assert_eq!(
            targets,
            vec![
                ("other_table".to_string(), Some("other_col".to_string())),
                ("some_table".to_string(), Some("some_col".to_string())),
            ]
        );

        let fake_table = graph.node_indices().find(
            |i| matches!(&graph[*i], Node::Table { name, .. } if name.eq_ignore_ascii_case("t_list")),
        );
        assert!(
            fake_table.is_none(),
            "package-level TYPE name t_list must never become a table node"
        );
    }

    /// A package BODY's anchor guards must
    /// inherit its SPEC's cursor/variable/TYPE names, the same way the
    /// call-edge extraction path already inherits `spec_items_by_pkg`.
    /// Without inheritance, a member routine in the BODY that anchors to a
    /// SPEC-declared variable/TYPE produces a false table anchor because
    /// `collect_package_object_ref_edges` only sees the BODY's own
    /// `pkg_items` when building its guard sets.
    #[test]
    fn should_inherit_spec_names_for_body_anchor_guards() {
        let sql = r#"
            CREATE OR REPLACE PACKAGE pkg_spec AS
                CURSOR c IS SELECT id FROM t_cursor_src;
                TYPE rec_t IS RECORD (f INTEGER);
                v_emp employees%ROWTYPE;
            END pkg_spec;

            CREATE OR REPLACE PACKAGE BODY pkg_spec AS
                PROCEDURE p_body IS
                    v1 rec_t.f%TYPE;
                    v2 v_emp.empno%TYPE;
                    v_ok real_table.real_col%TYPE;
                BEGIN
                    NULL;
                END;
            END pkg_spec;
        "#;
        let graph = build_from_sql(sql);

        let anchor_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| matches!(&graph[*e], Edge::AnchorsOn { .. }))
            .collect();

        // Two legitimate anchors survive: SPEC's own v_emp->employees, and
        // BODY's v_ok->real_table. rec_t/v_emp must be guarded in the BODY
        // member routine via SPEC inheritance (v1/v2 produce no anchors).
        assert_eq!(
            anchor_edges.len(),
            2,
            "expected 2 AnchorsOn edges (v_emp->employees from SPEC, v_ok->real_table \
             from BODY); v1/v2 must be guarded via SPEC inheritance, got {:?}",
            anchor_edges.iter().map(|e| &graph[*e]).collect::<Vec<_>>()
        );
        let mut target_names: Vec<String> = anchor_edges
            .iter()
            .map(|&e| {
                let (_, target) = graph.edge_endpoints(e).unwrap();
                match &graph[target] {
                    Node::Table { name, .. } => name.to_lowercase(),
                    other => panic!("expected Node::Table, got {:?}", other),
                }
            })
            .collect();
        target_names.sort();
        assert_eq!(target_names, vec!["employees", "real_table"]);

        for fake in ["c", "rec_t", "v_emp"] {
            let fake_table = graph.node_indices().find(
                |i| matches!(&graph[*i], Node::Table { name, .. } if name.eq_ignore_ascii_case(fake)),
            );
            assert!(
                fake_table.is_none(),
                "SPEC-declared name '{}' must never become a table node",
                fake
            );
        }
    }

    /// Issue #158: a routine parameter's flat
    /// `%ROWTYPE` signature anchor bypasses the guard entirely — the
    /// signature loop in `collect_routine_anchor_edges` never consults
    /// `pkg_cursor_names`/`pkg_var_type_names`/other-param names, unlike
    /// the body-walk `AnchorExtractor` which does. `p(p_rec c%ROWTYPE)`
    /// with `c` a package-level cursor must not produce a fake `c` table.
    #[test]
    fn should_skip_signature_anchor_to_package_cursor() {
        let sql = r#"
            CREATE OR REPLACE PACKAGE BODY pkg_sig_cursor AS
                CURSOR c IS SELECT id FROM t_cursor_src;

                PROCEDURE p(p_rec c%ROWTYPE) IS
                BEGIN
                    NULL;
                END;
            END pkg_sig_cursor;
        "#;
        let graph = build_from_sql(sql);

        let anchor_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| matches!(&graph[*e], Edge::AnchorsOn { .. }))
            .collect();
        assert!(
            anchor_edges.is_empty(),
            "package cursor 'c' must guard the signature %ROWTYPE anchor, got {:?}",
            anchor_edges.iter().map(|e| &graph[*e]).collect::<Vec<_>>()
        );

        let fake_table = graph.node_indices().find(
            |i| matches!(&graph[*i], Node::Table { name, .. } if name.eq_ignore_ascii_case("c")),
        );
        assert!(
            fake_table.is_none(),
            "cursor name 'c' must never become a table node via a signature anchor"
        );
    }

    /// Same bypass as above (issue #158), but for
    /// package-level TYPE and Variable names anchored via a parameter's
    /// `%TYPE` signature.
    #[test]
    fn should_skip_signature_anchor_to_package_type_and_variable() {
        let sql = r#"
            CREATE OR REPLACE PACKAGE BODY pkg_sig_type_var AS
                TYPE emp_rec IS RECORD (f INTEGER);
                v_emp employees%ROWTYPE;

                FUNCTION f1(p_id emp_rec.empno%TYPE) RETURN INT IS
                BEGIN
                    RETURN NULL;
                END;

                PROCEDURE p2(p_id v_emp.empno%TYPE) IS
                BEGIN
                    NULL;
                END;
            END pkg_sig_type_var;
        "#;
        let graph = build_from_sql(sql);

        let anchor_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| matches!(&graph[*e], Edge::AnchorsOn { .. }))
            .collect();

        // Only the SPEC-independent package-level v_emp->employees anchor
        // (from the Variable declaration itself) may survive; f1/p2's
        // signature anchors to emp_rec/v_emp must both be guarded.
        assert_eq!(
            anchor_edges.len(),
            1,
            "expected exactly 1 AnchorsOn edge (v_emp->employees); f1/p2 signature \
             anchors to emp_rec/v_emp must be guarded, got {:?}",
            anchor_edges.iter().map(|e| &graph[*e]).collect::<Vec<_>>()
        );
        let (_, target) = graph.edge_endpoints(anchor_edges[0]).unwrap();
        match &graph[target] {
            Node::Table { name, .. } => assert_eq!(name.to_lowercase(), "employees"),
            other => panic!("expected Node::Table, got {:?}", other),
        }

        for fake in ["emp_rec", "v_emp"] {
            let fake_table = graph.node_indices().find(
                |i| matches!(&graph[*i], Node::Table { name, .. } if name.eq_ignore_ascii_case(fake)),
            );
            assert!(
                fake_table.is_none(),
                "'{}' must never become a table node via a signature anchor",
                fake
            );
        }
    }

    /// Issue #158: a package member routine's signature
    /// declared in the SPEC (`CREATE PACKAGE ... PROCEDURE p(t t%ROWTYPE);`,
    /// no body) and re-declared in the BODY (`CREATE PACKAGE BODY ...
    /// PROCEDURE p(t t%ROWTYPE) IS ... END;`, with body) both resolve to the
    /// same `RoutineId`/graph node — `create_object_ref_edges` walks the
    /// SPEC statement and the BODY statement separately, each calling
    /// `collect_package_object_ref_edges` → `collect_routine_anchor_edges`
    /// once. Without a dedup set that spans *both* calls, the identical
    /// `Param` signature anchor (`t t%ROWTYPE`) is emitted twice. A
    /// `Variable`-site anchor that only exists in the BODY's local
    /// declaration must still be emitted — different `site` never folds.
    #[test]
    fn should_dedupe_signature_anchors_across_spec_and_body() {
        let sql = r#"
            CREATE OR REPLACE PACKAGE pkg_spec_body_dup AS
                PROCEDURE p(t t%ROWTYPE);
            END pkg_spec_body_dup;

            CREATE OR REPLACE PACKAGE BODY pkg_spec_body_dup AS
                PROCEDURE p(t t%ROWTYPE) IS
                    v1 other_table.other_col%TYPE;
                BEGIN
                    NULL;
                END;
            END pkg_spec_body_dup;
        "#;
        let graph = build_from_sql(sql);

        let anchor_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| matches!(&graph[*e], Edge::AnchorsOn { .. }))
            .collect();
        assert_eq!(
            anchor_edges.len(),
            2,
            "expected exactly 2 AnchorsOn edges (t->t Param anchor deduped across \
             SPEC+BODY, plus v1->other_table Variable anchor from BODY only), got {:?}",
            anchor_edges.iter().map(|e| &graph[*e]).collect::<Vec<_>>()
        );

        let param_anchors: Vec<_> = anchor_edges
            .iter()
            .filter(|&&e| {
                matches!(
                    &graph[e],
                    Edge::AnchorsOn {
                        site: crate::parser::AnchorSite::Param,
                        ..
                    }
                )
            })
            .collect();
        assert_eq!(
            param_anchors.len(),
            1,
            "the identical t->t Param signature anchor from SPEC and BODY must \
             collapse to exactly 1 edge, got {:?}",
            param_anchors
                .iter()
                .map(|&&e| &graph[e])
                .collect::<Vec<_>>()
        );
        let (_, target) = graph.edge_endpoints(*param_anchors[0]).unwrap();
        match &graph[target] {
            Node::Table { name, .. } => assert_eq!(name.to_lowercase(), "t"),
            other => panic!("expected Node::Table, got {:?}", other),
        }

        let variable_anchors: Vec<_> = anchor_edges
            .iter()
            .filter(|&&e| {
                matches!(
                    &graph[e],
                    Edge::AnchorsOn {
                        site: crate::parser::AnchorSite::Variable,
                        ..
                    }
                )
            })
            .collect();
        assert_eq!(
            variable_anchors.len(),
            1,
            "the BODY-only v1->other_table Variable anchor must still be emitted \
             (different site never folds), got {:?}",
            variable_anchors
                .iter()
                .map(|&&e| &graph[e])
                .collect::<Vec<_>>()
        );
        let (_, target) = graph.edge_endpoints(*variable_anchors[0]).unwrap();
        match &graph[target] {
            Node::Table { name, .. } => assert_eq!(name.to_lowercase(), "other_table"),
            other => panic!("expected Node::Table, got {:?}", other),
        }
    }

    /// Issue #158: the signature guard must
    /// exclude the *currently declared* parameter's own name from the
    /// "other param names" skip set — `PROCEDURE p(employees employees%ROWTYPE)`
    /// is the Oracle self-naming idiom (parameter named after its anchored
    /// table) and must still anchor to the real `employees` table.
    #[test]
    fn should_still_anchor_param_named_after_table() {
        let sql = r#"
            CREATE OR REPLACE PROCEDURE p(employees employees%ROWTYPE)
            IS
            BEGIN
                NULL;
            END;
        "#;
        let graph = build_from_sql(sql);

        let proc_idx = graph
            .node_indices()
            .find(|i| matches!(&graph[*i], Node::Procedure { id, .. } if id.name.eq_ignore_ascii_case("p")))
            .expect("procedure node should exist");

        let anchor_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| {
                graph.edge_endpoints(*e).map(|(s, _)| s) == Some(proc_idx)
                    && matches!(&graph[*e], Edge::AnchorsOn { .. })
            })
            .collect();
        assert_eq!(
            anchor_edges.len(),
            1,
            "self-named parameter must still anchor to the real table, got {:?}",
            anchor_edges.iter().map(|e| &graph[*e]).collect::<Vec<_>>()
        );
        match &graph[anchor_edges[0]] {
            Edge::AnchorsOn { site, .. } => {
                assert!(matches!(site, crate::parser::AnchorSite::Param));
            }
            other => panic!("expected Edge::AnchorsOn, got {:?}", other),
        }
        let (_, target) = graph.edge_endpoints(anchor_edges[0]).unwrap();
        match &graph[target] {
            Node::Table { name, .. } => assert_eq!(name.to_lowercase(), "employees"),
            other => panic!("expected Node::Table, got {:?}", other),
        }
    }

    /// Issue #158: the self-naming idiom applies
    /// to package-level variable declarations too — `v_emp v_emp%ROWTYPE`
    /// at package scope must anchor to the real `v_emp` table (insert-
    /// after-visit in the extractor), while a sibling variable anchored to
    /// that same, now *earlier*-declared package variable (`v_id
    /// v_emp.empno%TYPE`) is still guarded by the earlier-only set.
    #[test]
    fn should_anchor_package_var_self_named_after_table() {
        let sql = r#"
            CREATE OR REPLACE PACKAGE BODY pkg_self_named AS
                v_emp v_emp%ROWTYPE;
                v_id v_emp.empno%TYPE;
            END pkg_self_named;
        "#;
        let graph = build_from_sql(sql);

        let pkg_idx = graph
            .node_indices()
            .find(|i| matches!(&graph[*i], Node::Package { name, .. } if name == "pkg_self_named"))
            .expect("package node should exist");

        let anchor_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| {
                graph.edge_endpoints(*e).map(|(s, _)| s) == Some(pkg_idx)
                    && matches!(&graph[*e], Edge::AnchorsOn { .. })
            })
            .collect();
        assert_eq!(
            anchor_edges.len(),
            1,
            "expected exactly 1 AnchorsOn edge (v_emp->v_emp table, self-named); v_id \
             must still be guarded (v_emp declared earlier), got {:?}",
            anchor_edges.iter().map(|e| &graph[*e]).collect::<Vec<_>>()
        );
        let (_, target) = graph.edge_endpoints(anchor_edges[0]).unwrap();
        match &graph[target] {
            Node::Table { name, .. } => assert_eq!(name.to_lowercase(), "v_emp"),
            other => panic!("expected Node::Table, got {:?}", other),
        }
        match &graph[anchor_edges[0]] {
            Edge::AnchorsOn { site, .. } => {
                assert!(matches!(site, crate::parser::AnchorSite::Variable));
            }
            other => panic!("expected Edge::AnchorsOn, got {:?}", other),
        }
    }

    #[test]
    fn trigger_creates_trigger_node_and_edge() {
        let sql = r#"
            CREATE OR REPLACE FUNCTION trg_func() RETURNS TRIGGER AS $$
            BEGIN
                RETURN NEW;
            END;
            $$ LANGUAGE plpgsql;

            CREATE TRIGGER trg_after_insert
            AFTER INSERT ON t_users
            FOR EACH ROW EXECUTE PROCEDURE trg_func();
        "#;
        let graph = build_from_sql(sql);

        let trigger_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(graph[*i], Node::Trigger { .. }))
            .collect();
        assert_eq!(trigger_nodes.len(), 1, "Expected 1 Trigger node");

        if let Node::Trigger { name, .. } = &graph[trigger_nodes[0]] {
            assert_eq!(name, "trg_after_insert");
        }

        let trigger_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| matches!(graph[*e], Edge::TriggersRoutine { .. }))
            .collect();
        assert_eq!(trigger_edges.len(), 1, "Expected 1 TriggersRoutine edge");

        let (src, dst) = graph.edge_endpoints(trigger_edges[0]).unwrap();
        assert!(matches!(graph[src], Node::Trigger { .. }));
        assert!(matches!(graph[dst], Node::Function { .. }));
    }

    #[test]
    fn standalone_call_to_package_routine_resolves() {
        let sql = r#"
            CREATE OR REPLACE PROCEDURE caller_proc() AS $$
            BEGIN
                pkg_api.do_work(42);
            END;
            $$;

            CREATE OR REPLACE PACKAGE BODY pkg_api AS
                PROCEDURE do_work(p_id INT) IS
                BEGIN
                    helper.validate(p_id);
                END;
            END pkg_api;
        "#;
        let graph = build_from_sql(sql);

        let caller_idx = graph
            .node_indices()
            .find(|i| matches!(&graph[*i], Node::Procedure { id, .. } if id.name == "caller_proc"))
            .expect("caller_proc should exist");

        let dowork_idx = graph
            .node_indices()
            .find(|i| matches!(&graph[*i], Node::Procedure { id, .. } if id.name == "do_work"))
            .expect("do_work should exist");

        let has_edge = graph.edge_indices().any(|e| {
            matches!(&graph[e], Edge::DirectCall { .. }) && {
                let (src, dst) = graph.edge_endpoints(e).unwrap();
                src == caller_idx && dst == dowork_idx
            }
        });
        assert!(
            has_edge,
            "Expected DirectCall edge from caller_proc to do_work"
        );

        if let Node::Procedure { id, .. } = &graph[dowork_idx] {
            assert_eq!(id.package, Some("pkg_api".to_string()));
        }
    }

    #[test]
    fn view_creates_view_node_and_table_refs() {
        let sql = r#"
            CREATE VIEW v_active_users AS
            SELECT u.id, u.name
            FROM t_users u
            WHERE u.status = 'ACTIVE';
        "#;
        let graph = build_from_sql(sql);

        let view_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(graph[*i], Node::View { .. }))
            .collect();
        assert_eq!(view_nodes.len(), 1, "Expected 1 View node");

        if let Node::View { name, .. } = &graph[view_nodes[0]] {
            assert_eq!(name, "v_active_users");
        }

        let refs_from_view: Vec<_> = graph
            .edges_directed(view_nodes[0], petgraph::Direction::Outgoing)
            .filter(|e| matches!(e.weight(), Edge::DependsOn { .. }))
            .collect();
        assert_eq!(
            refs_from_view.len(),
            1,
            "View should depend on 1 table (t_users)"
        );
    }

    #[test]
    fn view_extracts_explicit_column_list() {
        let sql = r#"
            CREATE VIEW v_report (id, total, status) AS
            SELECT a.id, SUM(a.amount), a.status
            FROM t_accounts a
            GROUP BY a.id, a.status;
        "#;
        let graph = build_from_sql(sql);
        let view_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(graph[*i], Node::View { .. }))
            .collect();
        assert_eq!(view_nodes.len(), 1);
        if let Node::View { columns, .. } = &graph[view_nodes[0]] {
            assert_eq!(columns.len(), 3, "should have 3 explicit columns");
            assert_eq!(columns[0].name, "id");
            assert_eq!(columns[1].name, "total");
            assert_eq!(columns[2].name, "status");
        } else {
            panic!("expected View node");
        }
    }

    #[test]
    fn view_extracts_columns_from_select_targets() {
        let sql = r#"
            CREATE VIEW v_active_users AS
            SELECT u.id, u.name, u.email
            FROM t_users u
            WHERE u.status = 'ACTIVE';
        "#;
        let graph = build_from_sql(sql);
        let view_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(graph[*i], Node::View { .. }))
            .collect();
        assert_eq!(view_nodes.len(), 1);
        if let Node::View { columns, .. } = &graph[view_nodes[0]] {
            assert_eq!(
                columns.len(),
                3,
                "should extract 3 columns from SELECT targets"
            );
            assert_eq!(columns[0].name, "id");
            assert_eq!(columns[1].name, "name");
            assert_eq!(columns[2].name, "email");
        } else {
            panic!("expected View node");
        }
    }

    #[test]
    fn view_select_star_has_empty_columns() {
        let sql = "CREATE VIEW v_all AS SELECT * FROM t_users;";
        let graph = build_from_sql(sql);
        let view_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(graph[*i], Node::View { .. }))
            .collect();
        if let Node::View { columns, .. } = &graph[view_nodes[0]] {
            assert!(
                columns.is_empty(),
                "SELECT * cannot determine individual column names without table info"
            );
        }
    }

    #[test]
    fn view_stores_ddl_source() {
        let sql = "CREATE VIEW v_test AS SELECT 1 AS flag;";
        let graph = build_from_sql(sql);
        let view_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(graph[*i], Node::View { .. }))
            .collect();
        if let Node::View { ddl_source, .. } = &graph[view_nodes[0]] {
            // DDL source is stored — may be empty in test parser but is present in production
            assert!(
                ddl_source.is_some(),
                "view should have ddl_source field set"
            );
        }
    }

    #[test]
    fn view_has_file_location() {
        let sql = "CREATE VIEW v_loc AS SELECT 1;";
        let graph = build_from_sql(sql);
        let view_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(graph[*i], Node::View { .. }))
            .collect();
        if let Node::View { location, .. } = &graph[view_nodes[0]] {
            assert!(location.is_some(), "view should have a file location");
        }
    }

    #[test]
    fn create_type_creates_type_node() {
        let sql = r#"
            CREATE TYPE my_schema.my_enum AS ENUM ('a', 'b');
        "#;
        let graph = build_from_sql(sql);
        let type_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(&graph[*i], Node::Type { name, .. } if name == "my_enum"))
            .collect();
        assert_eq!(type_nodes.len(), 1, "Expected 1 Type node");
    }

    #[test]
    fn create_sequence_creates_sequence_node() {
        let sql = r#"
            CREATE SEQUENCE my_seq START 1;
        "#;
        let graph = build_from_sql(sql);
        let seq_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(&graph[*i], Node::Sequence { name, .. } if name == "my_seq"))
            .collect();
        assert_eq!(seq_nodes.len(), 1, "Expected 1 Sequence node");
    }

    #[test]
    fn create_index_creates_index_node_and_indexes_table_edge() {
        let sql = r#"
            CREATE TABLE t_users (id INT);
            CREATE UNIQUE INDEX idx_users ON t_users (id);
        "#;
        let graph = build_from_sql(sql);
        let idx_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(&graph[*i], Node::Index { name: Some(n), .. } if n == "idx_users"))
            .collect();
        assert_eq!(idx_nodes.len(), 1, "Expected 1 Index node");

        let idx_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| matches!(&graph[*e], Edge::IndexesTable { .. }))
            .collect();
        assert_eq!(idx_edges.len(), 1, "Expected 1 IndexesTable edge");
    }

    #[test]
    fn create_materialized_view_creates_mview_node_and_table_access() {
        let sql = r#"
            CREATE TABLE t_src (id INT);
            CREATE MATERIALIZED VIEW mv_data AS SELECT * FROM t_src;
        "#;
        let graph = build_from_sql(sql);
        let mview_nodes: Vec<_> = graph
            .node_indices()
            .filter(
                |i| matches!(&graph[*i], Node::MaterializedView { name, .. } if name == "mv_data"),
            )
            .collect();
        assert_eq!(mview_nodes.len(), 1, "Expected 1 MaterializedView node");

        let refs: Vec<_> = graph
            .edges_directed(mview_nodes[0], petgraph::Direction::Outgoing)
            .filter(|e| matches!(e.weight(), Edge::DependsOn { .. }))
            .collect();
        assert_eq!(refs.len(), 1, "MView should depend on 1 table");
    }

    #[test]
    fn create_synonym_creates_synonym_node_and_aliases_edge() {
        let sql = r#"
            CREATE TABLE real_table (id INT);
            CREATE SYNONYM s_table FOR real_table;
        "#;
        let graph = build_from_sql(sql);
        let syn_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(&graph[*i], Node::Synonym { name, .. } if name == "s_table"))
            .collect();
        assert_eq!(syn_nodes.len(), 1, "Expected 1 Synonym node");

        let alias_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| matches!(&graph[*e], Edge::AliasesObject { .. }))
            .collect();
        assert_eq!(alias_edges.len(), 1, "Expected 1 AliasesObject edge");
    }

    #[test]
    fn create_event_creates_event_node() {
        let sql = r#"
            CREATE EVENT my_event ON SCHEDULE EVERY 1 DAY DO BEGIN END;
        "#;
        let graph = build_from_sql(sql);
        let event_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(&graph[*i], Node::Event { name, .. } if name == "my_event"))
            .collect();
        assert_eq!(event_nodes.len(), 1, "Expected 1 Event node");
    }

    #[test]
    fn procedure_referencing_type_creates_references_type_edge() {
        let sql = r#"
            CREATE TYPE my_custom_type AS (x INT);
            CREATE PROCEDURE test_proc() AS $$
            DECLARE
                v_foo my_custom_type;
            BEGIN
                NULL;
            END;
            $$ LANGUAGE plpgsql;
        "#;
        let graph = build_from_sql(sql);
        let type_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| matches!(&graph[*e], Edge::ReferencesType { .. }))
            .collect();
        assert_eq!(type_edges.len(), 1, "Expected 1 ReferencesType edge");
    }

    #[test]
    fn procedure_using_nextval_creates_uses_sequence_edge() {
        let sql = r#"
            CREATE SEQUENCE my_seq START 1;
            CREATE PROCEDURE test_proc() AS $$
            BEGIN
                SELECT nextval('my_seq') INTO v_id;
            END;
            $$ LANGUAGE plpgsql;
        "#;
        let graph = build_from_sql(sql);
        let seq_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| matches!(&graph[*e], Edge::UsesSequence { .. }))
            .collect();
        assert_eq!(seq_edges.len(), 1, "Expected 1 UsesSequence edge");
    }

    #[test]
    fn procedure_using_dot_nextval_creates_uses_sequence_edge() {
        let sql = r#"
            CREATE SEQUENCE my_seq START 1;
            CREATE PROCEDURE test_proc() AS $$
            BEGIN
                v_id := my_seq.NEXTVAL;
            END;
            $$ LANGUAGE plpgsql;
        "#;
        let graph = build_from_sql(sql);
        let seq_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| matches!(&graph[*e], Edge::UsesSequence { .. }))
            .collect();
        assert_eq!(
            seq_edges.len(),
            1,
            "Expected 1 UsesSequence edge from dot NEXTVAL"
        );
    }

    fn assert_single_inferred_sequence(graph: &crate::graph::CodeGraph, expected_name: &str) {
        let seq_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| matches!(&graph[*e], Edge::UsesSequence { .. }))
            .collect();
        assert_eq!(seq_edges.len(), 1, "Expected exactly 1 UsesSequence edge");
        let (_, target) = graph.edge_endpoints(seq_edges[0]).unwrap();
        assert!(
            matches!(
                &graph[target],
                Node::Sequence {
                    name,
                    explicit: false,
                    location: None,
                    ..
                } if name == expected_name
            ),
            "UsesSequence should target inferred sequence {expected_name}"
        );
    }

    #[test]
    fn procedure_using_nextval_without_ddl_creates_inferred_sequence_node() {
        let graph = build_from_sql(
            r#"
            CREATE PROCEDURE test_proc() AS $$
            DECLARE v BIGINT;
            BEGIN
                SELECT nextval('seq_batch_payment') INTO v FROM sys_dummy;
            END;
            $$ LANGUAGE plpgsql;
            "#,
        );

        assert_single_inferred_sequence(&graph, "seq_batch_payment");
    }

    #[test]
    fn select_dot_nextval_into_from_sys_dummy_creates_edge_with_ddl() {
        let graph = build_from_sql(
            r#"
            CREATE SEQUENCE seq_batch_payment;
            CREATE PROCEDURE test_proc() AS $$
            DECLARE v BIGINT;
            BEGIN
                SELECT seq_batch_payment.nextval INTO v FROM sys_dummy;
            END;
            $$ LANGUAGE plpgsql;
            "#,
        );

        let seq_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| matches!(&graph[*e], Edge::UsesSequence { .. }))
            .collect();
        assert_eq!(seq_edges.len(), 1, "Expected exactly 1 UsesSequence edge");
        let (_, target) = graph.edge_endpoints(seq_edges[0]).unwrap();
        assert!(matches!(
            &graph[target],
            Node::Sequence { explicit: true, .. }
        ));
    }

    #[test]
    fn qualified_sequence_ref_does_not_collapse_to_other_schemas_sequence() {
        // `finance.seq_id` has DDL, the procedure references `hr.seq_id.nextval`.
        // The hr-qualified reference must NOT bind through the short-name alias
        // to finance's sequence: same short name, different schema, different node.
        let graph = build_from_sql(
            r#"
            CREATE SEQUENCE finance.seq_id START 1;
            CREATE PROCEDURE test_proc() AS $$
            DECLARE v_id BIGINT;
            BEGIN
                v_id := hr.seq_id.NEXTVAL;
            END;
            $$ LANGUAGE plpgsql;
            "#,
        );

        let seq_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| matches!(&graph[*e], Edge::UsesSequence { .. }))
            .collect();
        assert_eq!(seq_edges.len(), 1, "Expected exactly 1 UsesSequence edge");
        let (_, target) = graph.edge_endpoints(seq_edges[0]).unwrap();
        assert!(
            matches!(
                &graph[target],
                Node::Sequence {
                    schema: Some(schema),
                    name,
                    explicit: false,
                    ..
                } if schema == "hr" && name == "seq_id"
            ),
            "qualified ref must target inferred hr.seq_id, got: {:?}",
            &graph[target]
        );
    }

    #[test]
    fn two_schema_qualified_inferred_sequence_refs_create_distinct_nodes() {
        let graph = build_from_sql(
            r#"
            CREATE PROCEDURE test_proc() AS $$
            DECLARE v_a BIGINT; v_b BIGINT;
            BEGIN
                v_a := finance.seq_id.NEXTVAL;
                v_b := hr.seq_id.NEXTVAL;
            END;
            $$ LANGUAGE plpgsql;
            "#,
        );

        let targets: Vec<_> = graph
            .edge_indices()
            .filter(|e| matches!(&graph[*e], Edge::UsesSequence { .. }))
            .map(|e| graph.edge_endpoints(e).unwrap().1)
            .collect();
        assert_eq!(targets.len(), 2, "Expected 2 UsesSequence edges");
        let mut schemas: Vec<&str> = targets
            .iter()
            .map(|&t| match &graph[t] {
                Node::Sequence {
                    schema: Some(s), ..
                } => s.as_str(),
                other => panic!("unexpected target node: {other:?}"),
            })
            .collect();
        schemas.sort_unstable();
        assert_eq!(
            schemas,
            vec!["finance", "hr"],
            "distinct inferred nodes per schema"
        );
    }

    #[test]
    fn two_chunk_reference_then_ddl_promotes_inferred_sequence() {
        use crate::graph::builder::GraphBuildContext;

        let mut ctx = GraphBuildContext::new();
        let file1 = ParsedFile {
            path: PathBuf::from("chunk1.sql"),
            statements: parse_sql(
                r#"
                CREATE PROCEDURE proc_a() AS $$
                DECLARE v_id BIGINT;
                BEGIN
                    v_id := my_seq.NEXTVAL;
                END;
                $$ LANGUAGE plpgsql;
                "#,
            ),
            content_hash: String::new(),
        };
        GraphBuilder::build_sql_chunk(&mut ctx, &[file1]);

        let file2 = ParsedFile {
            path: PathBuf::from("chunk2.sql"),
            statements: parse_sql("CREATE SEQUENCE my_seq;"),
            content_hash: String::new(),
        };
        GraphBuilder::build_sql_chunk(&mut ctx, &[file2]);
        GraphBuilder::finalize_graph(&mut ctx);

        let sequences: Vec<_> = ctx
            .graph
            .node_indices()
            .filter(
                |&idx| matches!(&ctx.graph[idx], Node::Sequence { name, .. } if name == "my_seq"),
            )
            .collect();
        assert_eq!(sequences.len(), 1, "expected one promoted sequence node");
        let sequence_idx = sequences[0];
        assert!(matches!(
            &ctx.graph[sequence_idx],
            Node::Sequence {
                explicit: true,
                location: Some(_),
                ..
            }
        ));
        let uses_sequence_targets: Vec<_> = ctx
            .graph
            .edge_indices()
            .filter(|&idx| matches!(&ctx.graph[idx], Edge::UsesSequence { .. }))
            .map(|idx| ctx.graph.edge_endpoints(idx).unwrap().1)
            .collect();
        assert_eq!(uses_sequence_targets, vec![sequence_idx]);
    }

    #[test]
    fn two_chunk_duplicate_references_share_single_inferred_sequence() {
        use crate::graph::builder::GraphBuildContext;

        let mut ctx = GraphBuildContext::new();
        for (path, procedure) in [("chunk1.sql", "proc_a"), ("chunk2.sql", "proc_b")] {
            let file = ParsedFile {
                path: PathBuf::from(path),
                statements: parse_sql(&format!(
                    r#"
                    CREATE PROCEDURE {procedure}() AS $$
                    DECLARE v_id BIGINT;
                    BEGIN
                        v_id := my_seq.NEXTVAL;
                    END;
                    $$ LANGUAGE plpgsql;
                    "#
                )),
                content_hash: String::new(),
            };
            GraphBuilder::build_sql_chunk(&mut ctx, &[file]);
        }
        GraphBuilder::finalize_graph(&mut ctx);

        let sequences: Vec<_> = ctx
            .graph
            .node_indices()
            .filter(
                |&idx| matches!(&ctx.graph[idx], Node::Sequence { name, .. } if name == "my_seq"),
            )
            .collect();
        assert_eq!(sequences.len(), 1, "expected one shared inferred sequence");
        let sequence_idx = sequences[0];
        assert!(matches!(
            &ctx.graph[sequence_idx],
            Node::Sequence {
                explicit: false,
                location: None,
                ..
            }
        ));
        let uses_sequence_targets: Vec<_> = ctx
            .graph
            .edge_indices()
            .filter(|&idx| matches!(&ctx.graph[idx], Edge::UsesSequence { .. }))
            .map(|idx| ctx.graph.edge_endpoints(idx).unwrap().1)
            .collect();
        assert_eq!(uses_sequence_targets, vec![sequence_idx, sequence_idx]);
    }

    #[test]
    fn ddl_does_not_promote_other_schema_inferred_sequence() {
        use crate::graph::builder::GraphBuildContext;

        let mut ctx = GraphBuildContext::new();
        let file1 = ParsedFile {
            path: PathBuf::from("chunk1.sql"),
            statements: parse_sql(
                r#"
                CREATE PROCEDURE proc_a() AS $$
                DECLARE v_id BIGINT;
                BEGIN
                    v_id := hr.seq_id.NEXTVAL;
                END;
                $$ LANGUAGE plpgsql;
                "#,
            ),
            content_hash: String::new(),
        };
        GraphBuilder::build_sql_chunk(&mut ctx, &[file1]);

        let file2 = ParsedFile {
            path: PathBuf::from("chunk2.sql"),
            statements: parse_sql("CREATE SEQUENCE finance.seq_id;"),
            content_hash: String::new(),
        };
        GraphBuilder::build_sql_chunk(&mut ctx, &[file2]);
        GraphBuilder::finalize_graph(&mut ctx);

        let hr_sequence = ctx
            .graph
            .node_indices()
            .find(|&idx| {
                matches!(
                    &ctx.graph[idx],
                    Node::Sequence {
                        schema: Some(schema),
                        name,
                        explicit: false,
                        ..
                    } if schema == "hr" && name == "seq_id"
                )
            })
            .expect("expected inferred hr.seq_id");
        let finance_sequences: Vec<_> = ctx
            .graph
            .node_indices()
            .filter(|&idx| {
                matches!(
                    &ctx.graph[idx],
                    Node::Sequence {
                        schema: Some(schema),
                        name,
                        explicit: true,
                        location: Some(_),
                    } if schema == "finance" && name == "seq_id"
                )
            })
            .collect();
        assert_eq!(finance_sequences.len(), 1);
        assert_eq!(
            ctx.graph
                .node_indices()
                .filter(|&idx| matches!(&ctx.graph[idx], Node::Sequence { name, .. } if name == "seq_id"))
                .count(),
            2
        );
        let uses_sequence_targets: Vec<_> = ctx
            .graph
            .edge_indices()
            .filter(|&idx| matches!(&ctx.graph[idx], Edge::UsesSequence { .. }))
            .map(|idx| ctx.graph.edge_endpoints(idx).unwrap().1)
            .collect();
        assert_eq!(uses_sequence_targets, vec![hr_sequence]);
    }

    #[test]
    fn dot_nextval_assignment_without_ddl_creates_inferred_sequence_node() {
        let graph = build_from_sql(
            r#"
            CREATE PROCEDURE test_proc() AS $$
            DECLARE v_id BIGINT;
            BEGIN
                v_id := my_seq.NEXTVAL;
            END;
            $$ LANGUAGE plpgsql;
            "#,
        );

        assert_single_inferred_sequence(&graph, "my_seq");
    }

    #[test]
    fn insert_values_nextval_without_ddl_creates_inferred_sequence_node() {
        let graph = build_from_sql(
            r#"
            CREATE PROCEDURE test_proc() AS $$
            BEGIN
                INSERT INTO t(id) VALUES(my_seq.NEXTVAL);
            END;
            $$ LANGUAGE plpgsql;
            "#,
        );

        assert_single_inferred_sequence(&graph, "my_seq");
    }

    #[test]
    fn inferred_sequence_schema_qualified_ref_resolves() {
        let graph = build_from_sql(
            r#"
            CREATE PROCEDURE test_proc() AS $$
            DECLARE v BIGINT;
            BEGIN
                SELECT s1.my_seq.nextval INTO v FROM sys_dummy;
            END;
            $$ LANGUAGE plpgsql;
            "#,
        );

        assert_single_inferred_sequence(&graph, "my_seq");
    }

    #[test]
    fn gap_detection_creates_partial_nodes_for_missing_body_items() {
        use ogsql_parser::ast::{
            CreatePackageBodyStatement, CreatePackageStatement, PackageItem, PackageProcedure,
        };

        let spec = ogsql_parser::StatementInfo {
            sql_text: String::new(),
            start_line: 1,
            start_col: 0,
            end_line: 5,
            end_col: 0,
            statement: ogsql_parser::ast::Statement::CreatePackage(ogsql_parser::ast::Spanned {
                node: CreatePackageStatement {
                    replace: true,
                    name: vec!["pkg_test".into()],
                    authid: None,
                    items: vec![
                        PackageItem::Procedure(PackageProcedure {
                            name: vec!["prc_found".into()],
                            parameters: vec![],
                            block: None,
                            start_line: 2,
                            end_line: 2,
                        }),
                        PackageItem::Procedure(PackageProcedure {
                            name: vec!["prc_missing".into()],
                            parameters: vec![],
                            block: None,
                            start_line: 3,
                            end_line: 3,
                        }),
                    ],
                },
                span: None,
            }),
        };

        let body = ogsql_parser::StatementInfo {
            sql_text: String::new(),
            start_line: 7,
            start_col: 0,
            end_line: 20,
            end_col: 0,
            statement: ogsql_parser::ast::Statement::CreatePackageBody(
                ogsql_parser::ast::Spanned {
                    node: CreatePackageBodyStatement {
                        replace: true,
                        name: vec!["pkg_test".into()],
                        items: vec![PackageItem::Procedure(PackageProcedure {
                            name: vec!["prc_found".into()],
                            parameters: vec![],
                            block: Some(ogsql_parser::ast::plpgsql::PlBlock {
                                label: None,
                                declarations: vec![],
                                body: vec![],
                                exception_block: None,
                                end_label: None,
                            }),
                            start_line: 8,
                            end_line: 18,
                        })],
                    },
                    span: None,
                },
            ),
        };

        let files = vec![ParsedFile {
            path: PathBuf::from("test.sql"),
            statements: vec![spec, body],
            content_hash: String::new(),
        }];

        let graph = GraphBuilder::new().build(&files);

        let procs: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(&graph[*i], Node::Procedure { .. }))
            .collect();
        assert_eq!(procs.len(), 2, "Expected 2 procedure nodes");

        let found_node = procs
            .iter()
            .find(|i| {
                if let Node::Procedure { id, .. } = &graph[**i] {
                    id.name == "prc_found"
                } else {
                    false
                }
            })
            .expect("prc_found should exist");
        if let Node::Procedure { partial, .. } = &graph[*found_node] {
            assert!(!partial, "prc_found should NOT be partial");
        }

        let missing_node = procs
            .iter()
            .find(|i| {
                if let Node::Procedure { id, .. } = &graph[**i] {
                    id.name == "prc_missing"
                } else {
                    false
                }
            })
            .expect("prc_missing should exist as partial node");
        if let Node::Procedure { partial, .. } = &graph[*missing_node] {
            assert!(partial, "prc_missing SHOULD be partial");
        }

        let pkg_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(&graph[*i], Node::Package { .. }))
            .collect();
        assert_eq!(pkg_nodes.len(), 1, "Expected 1 package node");
        let edges_from_pkg: Vec<_> = graph
            .edges_directed(pkg_nodes[0], petgraph::Direction::Outgoing)
            .filter(|e| matches!(e.weight(), Edge::ContainsRoutine))
            .collect();
        assert_eq!(
            edges_from_pkg.len(),
            2,
            "Package should have 2 ContainsRoutine edges"
        );
    }

    #[test]
    fn view_and_table_reference_dedup_case_insensitive() {
        let sql = r#"
            CREATE VIEW BIGFUND.MV_ACCOUNT_PRIV AS
            SELECT * FROM account_priv;

            CREATE OR REPLACE PROCEDURE query_priv() AS $$
            BEGIN
                SELECT * FROM mv_account_priv;
            END;
            $$;
        "#;
        let graph = build_from_sql(sql);

        let view_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(&graph[*i], Node::View { name, .. } if name.to_lowercase() == "mv_account_priv"))
            .collect();
        assert_eq!(
            view_nodes.len(),
            1,
            "Expected exactly 1 View node for mv_account_priv"
        );

        let table_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(&graph[*i], Node::Table { name, .. } if name.to_lowercase() == "mv_account_priv"))
            .collect();
        assert_eq!(
            table_nodes.len(),
            0,
            "No Table node should be created for mv_account_priv — it's a View"
        );

        let proc_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(&graph[*i], Node::Procedure { id, .. } if id.name == "query_priv"))
            .collect();
        assert_eq!(proc_nodes.len(), 1);

        use petgraph::visit::EdgeRef;
        let access_edges: Vec<_> = graph
            .edges_directed(proc_nodes[0], petgraph::Direction::Outgoing)
            .filter(|e| matches!(e.weight(), Edge::TableAccess { .. }))
            .collect();
        assert_eq!(
            access_edges.len(),
            1,
            "Procedure should reference the view via 1 TableAccess edge"
        );

        let target = access_edges[0].target();
        assert!(
            matches!(&graph[target], Node::View { .. }),
            "TableAccess edge should point to the View node, not a Table node"
        );
    }

    #[test]
    fn table_name_case_insensitive_dedup() {
        let sql = r#"
            CREATE OR REPLACE PROCEDURE p1() AS $$
            BEGIN
                INSERT INTO MY_TABLE VALUES (1);
            END;
            $$;

            CREATE OR REPLACE PROCEDURE p2() AS $$
            BEGIN
                DELETE FROM my_table WHERE id = 1;
            END;
            $$;
        "#;
        let graph = build_from_sql(sql);

        let table_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(&graph[*i], Node::Table { name, .. } if name.to_lowercase() == "my_table"))
            .collect();
        assert_eq!(
            table_nodes.len(),
            1,
            "MY_TABLE and my_table should resolve to a single Table node"
        );
    }

    /// The builder merges per edge type (`merge_table_access_edges`, the
    /// `AnchorsOn` key, ...), so a type without a merge can keep two edges that
    /// are indistinguishable to every consumer. `tests/regress` has two such
    /// pairs today (`contains_routine`, `references_type`).
    #[test]
    fn identical_duplicate_edges_are_dropped_but_distinguishable_ones_survive() {
        use crate::graph::builder::GraphBuildContext;
        use crate::graph::{AnchorKind, AnchorSite, CodeGraph as CG, DataFlowKind};
        use std::sync::Arc;

        let file = Arc::new(PathBuf::from("t.sql"));
        let loc = |line: usize| crate::graph::SourceLocation {
            file: file.clone(),
            line,
        };

        let mut ctx = GraphBuildContext::new();
        let proc_idx = ctx.graph.add_node(Node::Unresolved {
            raw_expr: Box::new("p".to_string()),
            context: Box::new("test".to_string()),
        });
        let type_idx = ctx.graph.add_node(Node::Unresolved {
            raw_expr: Box::new("t".to_string()),
            context: Box::new("test".to_string()),
        });
        let other_idx = ctx.graph.add_node(Node::Unresolved {
            raw_expr: Box::new("q".to_string()),
            context: Box::new("test".to_string()),
        });

        // Indistinguishable: same endpoints, same type, same payload.
        ctx.graph.add_edge(
            proc_idx,
            type_idx,
            Edge::ReferencesType { location: loc(7) },
        );
        ctx.graph.add_edge(
            proc_idx,
            type_idx,
            Edge::ReferencesType { location: loc(7) },
        );
        // Fieldless duplicates are indistinguishable by construction.
        ctx.graph
            .add_edge(proc_idx, other_idx, Edge::ContainsRoutine);
        ctx.graph
            .add_edge(proc_idx, other_idx, Edge::ContainsRoutine);
        // Distinguishable: same endpoints and type, different payloads.
        ctx.graph.add_edge(
            proc_idx,
            other_idx,
            Edge::AnchorsOn {
                kind: AnchorKind::PercentType,
                column: Some("c".to_string()),
                site: AnchorSite::ReturnType,
                location: loc(3),
            },
        );
        ctx.graph.add_edge(
            proc_idx,
            other_idx,
            Edge::AnchorsOn {
                kind: AnchorKind::PercentType,
                column: Some("c".to_string()),
                site: AnchorSite::Variable,
                location: loc(3),
            },
        );
        ctx.graph.add_edge(
            proc_idx,
            other_idx,
            Edge::TableAccess {
                flow_kind: DataFlowKind::DmlAccess,
                modes: crate::graph::AccessMode::Read,
                write_kinds: std::collections::HashSet::new(),
                location: loc(4),
                column_analysis: crate::graph::ColumnDataSlot::Empty,
            },
        );
        ctx.graph.add_edge(
            proc_idx,
            other_idx,
            Edge::TableAccess {
                flow_kind: DataFlowKind::DefinitionDependency,
                modes: crate::graph::AccessMode::Read,
                write_kinds: std::collections::HashSet::new(),
                location: loc(4),
                column_analysis: crate::graph::ColumnDataSlot::Empty,
            },
        );

        GraphBuilder::finalize_graph(&mut ctx);
        let graph: &CG = &ctx.graph;

        let count =
            |predicate: fn(&Edge) -> bool| graph.edge_weights().filter(|e| predicate(e)).count();
        assert_eq!(
            count(|e| matches!(e, Edge::ReferencesType { .. })),
            1,
            "byte-identical references_type edges must collapse to one"
        );
        assert_eq!(
            count(|e| matches!(e, Edge::ContainsRoutine)),
            1,
            "byte-identical fieldless edges must collapse to one"
        );
        assert_eq!(
            count(|e| matches!(e, Edge::AnchorsOn { .. })),
            2,
            "anchors that differ in site must both survive"
        );
        assert_eq!(
            count(|e| matches!(e, Edge::TableAccess { .. })),
            2,
            "table_access edges that differ in flow_kind must both survive"
        );
    }

    #[test]
    fn table_created_before_view_definition_gets_merged() {
        let sql = r#"
            CREATE VIEW other_view AS
            SELECT * FROM v_par_client_acnt_info_noflag;

            CREATE VIEW BIGFUND.v_par_client_acnt_info_noflag AS
            SELECT * FROM account_priv;
        "#;
        let graph = build_from_sql(sql);

        let view_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(&graph[*i], Node::View { name, .. } if name.to_lowercase() == "v_par_client_acnt_info_noflag"))
            .collect();
        assert_eq!(
            view_nodes.len(),
            1,
            "Should have exactly 1 View node for v_par_client_acnt_info_noflag"
        );

        let table_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(&graph[*i], Node::Table { name, .. } if name.to_lowercase() == "v_par_client_acnt_info_noflag"))
            .collect();
        assert_eq!(
            table_nodes.len(),
            0,
            "Table node for v_par_client_acnt_info_noflag should be merged into the View node"
        );
    }

    #[test]
    fn bare_name_table_merged_into_schema_qualified() {
        let sql = r#"
            CREATE OR REPLACE PROCEDURE p1() AS $$
            BEGIN
                SELECT * FROM aas_account;
            END;
            $$;

            CREATE OR REPLACE PROCEDURE p2() AS $$
            BEGIN
                INSERT INTO bigfund.aas_account VALUES (1);
            END;
            $$;
        "#;
        let graph = build_from_sql(sql);

        let account_tables: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(&graph[*i], Node::Table { name, .. } if name.to_lowercase() == "aas_account"))
            .collect();
        assert_eq!(
            account_tables.len(),
            1,
            "aas_account and bigfund.aas_account should resolve to a single Table node"
        );

        if let Node::Table { schema, name, .. } = &graph[account_tables[0]] {
            assert_eq!(name.to_lowercase(), "aas_account");
            assert_eq!(
                schema.as_ref().map(|s| s.to_lowercase()),
                Some("bigfund".to_string()),
                "Should keep the schema-qualified node"
            );
        }
    }

    /// Regression test: a bare Table targeted by both Phase 1 (Table→View merge)
    /// and Phase 2 (bare→schema-qualified merge) caused petgraph panic.
    /// The crash requires multi-chunk processing where table_index dedup
    /// doesn't suppress the bare Table node — this test exercises the code
    /// path to ensure the dedup + defense-in-depth guard work correctly.
    #[test]
    fn bare_table_merged_into_view_and_schema_qualified_no_panic() {
        let sql = r#"
            CREATE OR REPLACE PROCEDURE p1() AS $$
            BEGIN
                SELECT * FROM orders;
            END;
            $$;

            CREATE OR REPLACE PROCEDURE p2() AS $$
            BEGIN
                INSERT INTO bigfund.orders VALUES (1);
            END;
            $$;

            CREATE VIEW orders AS
            SELECT * FROM another_table;
        "#;
        let graph = build_from_sql(sql);

        let view_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(&graph[*i], Node::View { name, .. } if name.to_lowercase() == "orders"))
            .collect();
        assert_eq!(view_nodes.len(), 1, "View 'orders' should exist");
    }

    /// Simulates the chunked-processing crash: Phase 1 removes a qualified
    /// Table (merged into View), then Phase 2 tries to merge a bare Table
    /// into that now-removed qualified Table → add_edge panics on dead idx.
    ///
    /// View query table references (unlike procedure body references) do NOT
    /// insert bare-name entries into table_index, so the chunk-1 qualified
    /// Table does not suppress the chunk-2 bare Table creation.
    #[test]
    fn qualified_table_into_view_merged_then_bare_into_qualified() {
        use crate::graph::builder::GraphBuildContext;
        use crate::parser::ParsedFile;
        use std::path::PathBuf;

        let mut ctx = GraphBuildContext::new();

        // Chunk 1: View query creates qualified Table "bigfund.orders"
        // without polluting table_index["orders"] (View query handler
        // lacks the bare-name insertion present in procedure-body handler).
        let file1 = ParsedFile {
            path: PathBuf::from("chunk1.sql"),
            statements: parse_sql("CREATE VIEW v1 AS SELECT * FROM bigfund.orders;"),
            content_hash: String::new(),
        };
        GraphBuilder::build_sql_chunk(&mut ctx, &[file1]);

        // Chunk 2: View "bigfund.orders" + bare Table "orders" from procedure
        let file2 = ParsedFile {
            path: PathBuf::from("chunk2.sql"),
            statements: parse_sql(
                "\
                CREATE VIEW bigfund.orders AS SELECT * FROM x;\n\
                CREATE OR REPLACE PROCEDURE p2() AS $$\n\
                BEGIN\n\
                    SELECT * FROM orders;\n\
                END;\n\
                $$;",
            ),
            content_hash: String::new(),
        };
        GraphBuilder::build_sql_chunk(&mut ctx, &[file2]);

        // This would panic before the fix. After the fix, it completes.
        GraphBuilder::finalize_graph(&mut ctx);

        let view_nodes: Vec<_> = ctx
            .graph
            .node_indices()
            .filter(|i| {
                matches!(&ctx.graph[*i], Node::View { schema, name, .. }
                    if *schema == Some("bigfund".to_string()) && name.to_lowercase() == "orders")
            })
            .collect();
        assert_eq!(view_nodes.len(), 1, "View 'bigfund.orders' should exist");
    }

    #[test]
    fn create_table_produces_rich_table_node() {
        let sql = r#"
            CREATE TABLE public.orders (
                id BIGINT NOT NULL PRIMARY KEY,
                amount NUMERIC(10,2) DEFAULT 0,
                status VARCHAR(20),
                created_at TIMESTAMP NOT NULL
            ) PARTITION BY RANGE (created_at)
            DISTRIBUTE BY HASH (id)
            TABLESPACE pg_default;
        "#;
        let graph = build_from_sql(sql);

        let table_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(&graph[*i], Node::Table { .. }))
            .collect();

        assert_eq!(table_nodes.len(), 1, "should have exactly one table node");
        let table_node = &graph[table_nodes[0]];

        if let Node::Table {
            schema,
            name,
            location,
            columns,
            partition_by,
            distribute_by,
            tablespace,
            temporary,
            unlogged,
            ..
        } = table_node
        {
            assert_eq!(schema.as_deref(), Some("public"));
            assert_eq!(name, "orders");
            assert!(location.is_some(), "should have source location");
            assert_eq!(columns.len(), 4);
            assert!(columns[0].is_primary_key);
            assert_eq!(columns[0].name, "id");
            assert!(!columns[0].nullable);
            assert!(partition_by.is_some());
            assert!(distribute_by.is_some());
            assert_eq!(tablespace.as_deref(), Some("pg_default"));
            assert!(!temporary);
            assert!(!unlogged);
        } else {
            panic!("expected Table node");
        }
    }

    #[test]
    fn create_table_simple_no_partition() {
        let sql = "CREATE TABLE simple_t (id INT, name TEXT);";
        let graph = build_from_sql(sql);

        let table_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(&graph[*i], Node::Table { name, .. } if name == "simple_t"))
            .collect();

        assert_eq!(table_nodes.len(), 1);
        if let Node::Table {
            columns,
            partition_by,
            distribute_by,
            location,
            ..
        } = &graph[table_nodes[0]]
        {
            assert!(location.is_some());
            assert_eq!(columns.len(), 2);
            assert!(partition_by.is_none());
            assert!(distribute_by.is_none());
        } else {
            panic!("expected Table");
        }
    }

    #[test]
    fn create_table_merges_with_implicit_reference() {
        let sql = r#"
            CREATE TABLE public.my_table (id INT PRIMARY KEY);
            CREATE PROCEDURE do_insert() AS BEGIN INSERT INTO my_table(id) VALUES(1); END;
        "#;
        let graph = build_from_sql(sql);

        let table_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(&graph[*i], Node::Table { name, .. } if name == "my_table"))
            .collect();

        assert_eq!(table_nodes.len(), 1, "should merge into single table node");
        if let Node::Table {
            columns, location, ..
        } = &graph[table_nodes[0]]
        {
            assert!(
                !columns.is_empty(),
                "merged node should keep columns from CREATE TABLE"
            );
            assert!(
                location.is_some(),
                "merged node should have location from CREATE TABLE"
            );
        }
    }

    #[test]
    fn unresolved_call_to_function_resolved_via_kind_swap() {
        let sql = r#"
            CREATE OR REPLACE FUNCTION BIGFUND.get_par_fund_info_a(p_id INT)
            RETURNS VARCHAR AS $$
            BEGIN
                RETURN 'test';
            END;
            $$;

            CREATE OR REPLACE PACKAGE BODY BIGFUND.PKG_TRD_BALANCE_ACCRUAL AS
                PROCEDURE prc_trd_ej_listquery_zh IS
                BEGIN
                    BIGFUND.get_par_fund_info_a(1);
                END;
            END;
        "#;
        let graph = build_from_sql(sql);

        let unresolved: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(&graph[*i], Node::Unresolved { .. }))
            .collect();
        assert!(
            unresolved.is_empty(),
            "Expected no unresolved nodes, but found: {:?}",
            unresolved
                .iter()
                .map(|i| match &graph[*i] {
                    Node::Unresolved { raw_expr, .. } => (**raw_expr).clone(),
                    _ => String::new(),
                })
                .collect::<Vec<_>>()
        );

        let func_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(&graph[*i], Node::Function { id, .. } if id.name == "get_par_fund_info_a"))
            .collect();
        assert_eq!(func_nodes.len(), 1, "Expected exactly 1 Function node");

        let proc_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(&graph[*i], Node::Procedure { id, .. } if id.name == "prc_trd_ej_listquery_zh"))
            .collect();
        assert_eq!(proc_nodes.len(), 1, "Expected exactly 1 Procedure node");

        let call_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| matches!(&graph[*e], Edge::DirectCall { .. }))
            .collect();
        assert_eq!(
            call_edges.len(),
            1,
            "Expected 1 DirectCall edge from procedure to function"
        );

        let (src, dst) = graph.edge_endpoints(call_edges[0]).unwrap();
        assert_eq!(
            src, proc_nodes[0],
            "Call should originate from prc_trd_ej_listquery_zh"
        );
        assert_eq!(
            dst, func_nodes[0],
            "Call should target get_par_fund_info_a function"
        );
    }

    #[test]
    fn unresolved_call_case_insensitive_resolved() {
        let sql = r#"
            CREATE OR REPLACE PROCEDURE BIGFUND.MT_541_CREATE AS $$
            BEGIN
                NULL;
            END;
            $$;

            CREATE OR REPLACE PACKAGE BODY BIGFUND.PKG_INST_CONTROL AS
                PROCEDURE proc_inst_mt_gen IS
                BEGIN
                    mt_541_create;
                END;
            END;
        "#;
        let graph = build_from_sql(sql);

        let unresolved: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(&graph[*i], Node::Unresolved { .. }))
            .collect();
        assert!(
            unresolved.is_empty(),
            "Expected no unresolved nodes (case-insensitive match should resolve), found: {:?}",
            unresolved
                .iter()
                .map(|i| match &graph[*i] {
                    Node::Unresolved { raw_expr, .. } => (**raw_expr).clone(),
                    _ => String::new(),
                })
                .collect::<Vec<_>>()
        );

        let proc_create: Vec<_> = graph
            .node_indices()
            .filter(
                |i| matches!(&graph[*i], Node::Procedure { id, .. } if id.name == "mt_541_create"),
            )
            .collect();
        assert_eq!(proc_create.len(), 1, "Expected mt_541_create procedure");
    }

    #[test]
    fn noise_unresolved_self_reference_removed() {
        let sql = r#"
            CREATE OR REPLACE PACKAGE BODY BIGFUND.OBJ_ACCOUNT_RECORDSET2 AS
                PROCEDURE add_set_member IS
                BEGIN
                    SELF.account_record_entries(1);
                END;
            END;
        "#;
        let graph = build_from_sql(sql);

        let unresolved: Vec<_> = graph
            .node_indices()
            .filter(|i| {
                matches!(&graph[*i], Node::Unresolved { raw_expr, .. }
                if raw_expr.contains("SELF."))
            })
            .collect();
        assert!(
            unresolved.is_empty(),
            "SELF.xxx unresolved nodes should be filtered as noise"
        );
    }

    #[test]
    fn noise_unresolved_system_function_removed() {
        let sql = r#"
            CREATE OR REPLACE PROCEDURE BIGFUND.JOB_MAP_OBJECT.submit_by_scheduler AS $$
            BEGIN
                DBE_SCHEDULER.enable('my_job');
            END;
            $$;
        "#;
        let graph = build_from_sql(sql);

        let unresolved: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(&graph[*i], Node::Unresolved { .. }))
            .collect();
        assert!(
            unresolved.is_empty(),
            "DBE_SCHEDULER.enable unresolved node should be filtered as system call"
        );
    }

    #[test]
    fn noise_filter_recognizes_dbe_xmldom_builtins() {
        assert!(super::noise_rule("dbe_xmldom.setattribute").is_some());
        assert!(super::noise_rule("dbe_xmldom.appendchild").is_some());
        assert!(super::noise_rule("DBE_XMLDOM.SETATTRIBUTE").is_some());
    }

    #[test]
    fn noise_filter_preserves_prior_system_package_coverage() {
        assert!(super::noise_rule("dbe_scheduler.enable").is_some());
        assert!(super::noise_rule("dbe_output.put_line").is_some());
        assert!(super::noise_rule("DBE_OUTPUT.PUT_LINE").is_some());
    }

    #[test]
    fn noise_filter_keeps_user_routines_unfiltered() {
        assert!(super::noise_rule("calc_total").is_none());
        assert!(super::noise_rule("biz.calc_total").is_none());
        assert!(super::noise_rule("my_pkg.do_work").is_none());
    }

    #[test]
    fn noise_rule_returns_reason_for_each_category() {
        assert_eq!(super::noise_rule("PlVariable(x)"), Some("ast-debug-string"));
        assert_eq!(super::noise_rule("SELF.foo"), Some("self-member"));
        assert_eq!(
            super::noise_rule("mylist.EXTEND"),
            Some("collection-method")
        );
        assert_eq!(
            super::noise_rule("dbe_output.put_line"),
            Some("builtin-function")
        );
        assert_eq!(super::noise_rule("calc_total"), None);
    }

    #[test]
    fn raise_statement_does_not_spawn_unresolved() {
        let sql = r#"
            CREATE PROCEDURE log_warn AS $$
            BEGIN
                RAISE NOTICE 'started';
                RAISE WARNING 'risky value: %', 42;
            END;
            $$;
        "#;
        let graph = build_from_sql(sql);
        let unresolved: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(&graph[*i], Node::Unresolved { .. }))
            .collect();
        assert!(
            unresolved.is_empty(),
            "RAISE statements must not spawn unresolved nodes: {:?}",
            unresolved
                .iter()
                .map(|i| format!("{:?}", graph[*i]))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn dbe_xmldom_calls_not_unresolved_in_build() {
        let sql = r#"
            CREATE PROCEDURE build_xml_doc AS $$
            DECLARE
                l_doc  INTEGER;
                l_elem INTEGER;
            BEGIN
                l_doc  := dbe_xmldom.newdomdocument();
                l_elem := dbe_xmldom.createelement(l_doc, 'root');
                dbe_xmldom.setattribute(l_elem, 'id', '1');
                dbe_xmldom.appendchild(l_doc, l_elem);
            END;
            $$;
        "#;
        let graph = build_from_sql(sql);
        let unresolved: Vec<_> = graph
            .node_indices()
            .filter(|i| matches!(&graph[*i], Node::Unresolved { .. }))
            .collect();
        let details: Vec<_> = unresolved
            .iter()
            .map(|i| format!("{:?}", graph[*i]))
            .collect();
        assert!(
            unresolved.is_empty(),
            "dbe_xmldom builtins must not spawn unresolved nodes: {details:?}"
        );
    }

    #[test]
    fn duplicate_ibatis_files_produce_single_mapper_node() {
        use crate::graph::builder::GraphBuildContext;
        use ogsql_parser::ibatis::{ParsedMapper, ParsedStatement, StatementKind};

        let stmt = ParsedStatement {
            id: "findById".to_string(),
            kind: StatementKind::Select,
            parameter_type: None,
            result_type: None,
            flat_sql: "SELECT * FROM users WHERE id = #{id}".to_string(),
            parameters: vec![],
            has_dynamic_elements: false,
            line: 5,
            body_start_line: 5,
            parse_result: None,
            database_id: None,
            statement_type: None,
        };

        let make_parsed_file = |path_str: &str| crate::parser::ibatis_loader::IbatisParsedFile {
            path: PathBuf::from(path_str),
            result: ParsedMapper {
                file_path: Some(path_str.to_string()),
                namespace: "com.example.UserMapper".to_string(),
                statements: vec![stmt.clone()],
                errors: vec![],
            },
            content_hash: "abc".to_string(),
        };

        let ibatis_files = vec![
            make_parsed_file("/a/UserMapper.xml"),
            make_parsed_file("/b/UserMapper.xml"),
        ];

        let mut ctx = GraphBuildContext::new();
        GraphBuilder::add_ibatis_nodes_from_parsed(
            &ibatis_files,
            &mut ctx.graph,
            &mut ctx.proc_index,
            &mut ctx.mapper_index,
            &mut ctx.table_index,
            &mut ctx.builtin_index,
        );

        let mapper_nodes: Vec<_> = ctx
            .graph
            .node_indices()
            .filter(|i| {
                matches!(
                    &ctx.graph[*i],
                    Node::MappedStatement { statement_id, namespace, .. }
                    if *statement_id == "findById" && *namespace == "com.example.UserMapper"
                )
            })
            .collect();

        assert_eq!(
            mapper_nodes.len(),
            1,
            "duplicate ibatis files with same namespace.statement_id should produce exactly 1 MappedStatement node, got {}",
            mapper_nodes.len()
        );
    }

    #[test]
    fn builtin_function_captured_from_mapper_sql() {
        use crate::graph::builder::GraphBuildContext;
        use ogsql_parser::ibatis::{ParsedMapper, ParsedStatement, StatementKind};

        // SQL containing a builtin aggregate function
        let sql = "SELECT COUNT(*) FROM orders";
        // Parse it to get StatementInfo carrying builtin metadata (ogsql-parser v0.8.11 tags builtins during parsing)
        let statements = parse_sql(sql);

        let stmt = ParsedStatement {
            id: "countOrders".to_string(),
            kind: StatementKind::Select,
            parameter_type: None,
            result_type: None,
            flat_sql: sql.to_string(),
            parameters: vec![],
            has_dynamic_elements: false,
            line: 5,
            body_start_line: 5,
            parse_result: Some((statements, vec![])),
            database_id: None,
            statement_type: None,
        };

        let ibatis_file = crate::parser::ibatis_loader::IbatisParsedFile {
            path: PathBuf::from("/mapper/OrderMapper.xml"),
            result: ParsedMapper {
                file_path: Some("/mapper/OrderMapper.xml".to_string()),
                namespace: "com.example.OrderMapper".to_string(),
                statements: vec![stmt],
                errors: vec![],
            },
            content_hash: "abc".to_string(),
        };

        let mut ctx = GraphBuildContext::new();
        GraphBuilder::add_ibatis_nodes_from_parsed(
            std::slice::from_ref(&ibatis_file),
            &mut ctx.graph,
            &mut ctx.proc_index,
            &mut ctx.mapper_index,
            &mut ctx.table_index,
            &mut ctx.builtin_index,
        );

        // Assert a BuiltinFunction node named "count" exists (case-insensitive)
        let has_count = ctx.graph.node_weights().any(|n| {
            matches!(n, Node::BuiltinFunction { name, .. } if name.eq_ignore_ascii_case("count"))
        });
        assert!(has_count, "expected a BuiltinFunction node for COUNT");

        // Assert a UsesBuiltinFunction edge connects the mapper to the builtin
        let has_edge = ctx
            .graph
            .edge_weights()
            .any(|e| matches!(e, Edge::UsesBuiltinFunction { .. }));
        assert!(
            has_edge,
            "expected a UsesBuiltinFunction edge from the mapper"
        );
    }

    #[test]
    fn duplicate_java_files_produce_single_javasql_node() {
        use crate::graph::builder::GraphBuildContext;
        use ogsql_parser::java::{
            ExtractedSql, ExtractionMethod, JavaExtractResult, ParameterStyle, SqlKind, SqlOrigin,
        };

        let extraction = ExtractedSql {
            sql: "SELECT * FROM users".to_string(),
            origin: SqlOrigin {
                method: ExtractionMethod::Annotation,
                class_name: Some("UserDao".to_string()),
                method_name: Some("findAll".to_string()),
                annotation_name: None,
                api_method_name: None,
                variable_name: None,
                line: 10,
                column: 0,
            },
            sql_kind: SqlKind::NativeSql,
            parameter_style: ParameterStyle::None,
            is_concatenated: false,
            is_text_block: false,
            parse_result: None,
        };

        let make_java_file =
            |path_str: &str, file_path: &str| crate::parser::java_loader::JavaParsedFile {
                path: PathBuf::from(path_str),
                result: JavaExtractResult {
                    file_path: file_path.to_string(),
                    extractions: vec![extraction.clone()],
                    errors: vec![],
                },
                content_hash: "abc".to_string(),
            };

        // Same file_path inside result — simulates same file scanned twice via overlapping dirs
        let java_files = vec![
            make_java_file("/a/UserDao.java", "/src/UserDao.java"),
            make_java_file("/b/UserDao.java", "/src/UserDao.java"),
        ];

        let mut ctx = GraphBuildContext::new();
        GraphBuilder::add_java_nodes_from_parsed(
            &java_files,
            &mut ctx.graph,
            &mut ctx.proc_index,
            &ctx.mapper_index,
            &mut ctx.table_index,
            &mut ctx.builtin_index,
        );

        let javasql_nodes: Vec<_> = ctx
            .graph
            .node_indices()
            .filter(|i| {
                matches!(
                    &ctx.graph[*i],
                    Node::JavaSql { class_name, method_name, line, .. }
                    if *class_name == Some("UserDao".to_string())
                        && *method_name == Some("findAll".to_string())
                        && *line == 10
                )
            })
            .collect();

        assert_eq!(
            javasql_nodes.len(),
            1,
            "duplicate Java extractions with same file+line should produce exactly 1 JavaSql node, got {}",
            javasql_nodes.len()
        );
    }

    #[test]
    fn builtin_function_captured_from_java_sql() {
        use crate::graph::builder::GraphBuildContext;
        use ogsql_parser::java::{
            ExtractedSql, ExtractionMethod, JavaExtractResult, ParameterStyle, SqlKind, SqlOrigin,
            SqlParseResult,
        };

        let sql = "SELECT SUBSTR(name, 1, 3) FROM users";
        let statements = parse_sql(sql);

        let extraction = ExtractedSql {
            sql: sql.to_string(),
            origin: SqlOrigin {
                method: ExtractionMethod::Annotation,
                class_name: Some("UserDao".to_string()),
                method_name: Some("findUsers".to_string()),
                annotation_name: None,
                api_method_name: None,
                variable_name: None,
                line: 10,
                column: 0,
            },
            sql_kind: SqlKind::NativeSql,
            parameter_style: ParameterStyle::None,
            is_concatenated: false,
            is_text_block: false,
            parse_result: Some(SqlParseResult {
                statements,
                errors: vec![],
            }),
        };

        let java_file = crate::parser::java_loader::JavaParsedFile {
            path: PathBuf::from("/dao/UserDao.java"),
            result: JavaExtractResult {
                file_path: "/src/UserDao.java".to_string(),
                extractions: vec![extraction],
                errors: vec![],
            },
            content_hash: "abc".to_string(),
        };

        let mut ctx = GraphBuildContext::new();
        GraphBuilder::add_java_nodes_from_parsed(
            std::slice::from_ref(&java_file),
            &mut ctx.graph,
            &mut ctx.proc_index,
            &ctx.mapper_index,
            &mut ctx.table_index,
            &mut ctx.builtin_index,
        );

        let has_substr = ctx.graph.node_weights().any(|n| {
            matches!(n, Node::BuiltinFunction { name, .. } if name.eq_ignore_ascii_case("substr"))
        });
        assert!(has_substr, "expected a BuiltinFunction node for SUBSTR");

        // Assert a UsesBuiltinFunction edge connects the JavaSql node to the builtin
        let has_edge = ctx
            .graph
            .edge_weights()
            .any(|e| matches!(e, Edge::UsesBuiltinFunction { .. }));
        assert!(
            has_edge,
            "expected a UsesBuiltinFunction edge from the JavaSql node"
        );
    }

    #[test]
    #[cfg(feature = "jsp")]
    fn builtin_function_captured_from_jsp_sql() {
        use crate::graph::builder::GraphBuildContext;
        use crate::parser::jsp_loader::load_jsp_string;
        use ogsql_parser::java::JavaExtractConfig;

        let jsp_source = r#"<%@ page import="java.sql.*" %>
<%
Connection conn = DriverManager.getConnection("jdbc:default:connection");
Statement stmt = conn.createStatement();
ResultSet rs = stmt.executeQuery("SELECT COUNT(*) FROM products");
%>"#;
        let config = JavaExtractConfig {
            extra_sql_methods: vec![],
            extra_sql_var_patterns: vec![],
        };
        let jsp_result = load_jsp_string(
            jsp_source.to_string(),
            std::path::Path::new("/web/products.jsp"),
            &config,
        );

        let mut ctx = GraphBuildContext::new();
        GraphBuilder::add_jsp_nodes_from_parsed(std::slice::from_ref(&jsp_result), &mut ctx);

        let has_count = ctx.graph.node_weights().any(|n| {
            matches!(n, Node::BuiltinFunction { name, .. } if name.eq_ignore_ascii_case("count"))
        });
        assert!(has_count, "expected a BuiltinFunction node for COUNT");

        let has_edge = ctx
            .graph
            .edge_weights()
            .any(|e| matches!(e, Edge::UsesBuiltinFunction { .. }));
        assert!(
            has_edge,
            "expected a UsesBuiltinFunction edge from the JspSql node"
        );
    }

    #[test]
    fn builtin_node_cross_path_dedup() {
        use crate::graph::builder::GraphBuildContext;
        use crate::parser::ParsedFile;
        use ogsql_parser::ibatis::{ParsedMapper, ParsedStatement, StatementKind};

        let proc_sql = r#"
            CREATE PROCEDURE use_count AS $$
            BEGIN
                PERFORM COUNT(*) FROM dual;
            END;
            $$;
        "#;
        let parsed_sql = vec![ParsedFile {
            path: PathBuf::from("proc.sql"),
            statements: parse_sql(proc_sql),
            content_hash: String::new(),
        }];

        let mapper_sql = "SELECT COUNT(*) FROM orders";
        let mapper_stmt = ParsedStatement {
            id: "countOrders".to_string(),
            kind: StatementKind::Select,
            parameter_type: None,
            result_type: None,
            flat_sql: mapper_sql.to_string(),
            parameters: vec![],
            has_dynamic_elements: false,
            line: 5,
            body_start_line: 5,
            parse_result: Some((parse_sql(mapper_sql), vec![])),
            database_id: None,
            statement_type: None,
        };
        let ibatis_file = crate::parser::ibatis_loader::IbatisParsedFile {
            path: PathBuf::from("/mapper/OrderMapper.xml"),
            result: ParsedMapper {
                file_path: Some("/mapper/OrderMapper.xml".to_string()),
                namespace: "com.example.OrderMapper".to_string(),
                statements: vec![mapper_stmt],
                errors: vec![],
            },
            content_hash: "abc".to_string(),
        };

        let mut ctx = GraphBuildContext::new();
        GraphBuilder::build_sql_chunk(&mut ctx, &parsed_sql);
        GraphBuilder::add_ibatis_nodes_from_parsed(
            std::slice::from_ref(&ibatis_file),
            &mut ctx.graph,
            &mut ctx.proc_index,
            &mut ctx.mapper_index,
            &mut ctx.table_index,
            &mut ctx.builtin_index,
        );

        let count_nodes = ctx.graph.node_weights().filter(|n| {
            matches!(n, Node::BuiltinFunction { name, .. } if name.eq_ignore_ascii_case("count"))
        }).count();
        assert_eq!(
            count_nodes, 1,
            "cross-path dedup: one COUNT node shared between proc and mapper"
        );

        let builtin_edges = ctx
            .graph
            .edge_weights()
            .filter(|e| matches!(e, Edge::UsesBuiltinFunction { .. }))
            .count();
        assert_eq!(
            builtin_edges, 2,
            "two callers (proc + mapper) should produce two UsesBuiltinFunction edges"
        );
    }

    #[test]
    fn builtin_edge_dedup_within_single_statement() {
        use crate::graph::builder::GraphBuildContext;
        use ogsql_parser::ibatis::{ParsedMapper, ParsedStatement, StatementKind};

        let sql = "SELECT COUNT(*) + COUNT(*) FROM orders";
        let stmt = ParsedStatement {
            id: "doubleCount".to_string(),
            kind: StatementKind::Select,
            parameter_type: None,
            result_type: None,
            flat_sql: sql.to_string(),
            parameters: vec![],
            has_dynamic_elements: false,
            line: 5,
            body_start_line: 5,
            parse_result: Some((parse_sql(sql), vec![])),
            database_id: None,
            statement_type: None,
        };
        let ibatis_file = crate::parser::ibatis_loader::IbatisParsedFile {
            path: PathBuf::from("/mapper/OrderMapper.xml"),
            result: ParsedMapper {
                file_path: Some("/mapper/OrderMapper.xml".to_string()),
                namespace: "com.example.OrderMapper".to_string(),
                statements: vec![stmt],
                errors: vec![],
            },
            content_hash: "abc".to_string(),
        };

        let mut ctx = GraphBuildContext::new();
        GraphBuilder::add_ibatis_nodes_from_parsed(
            std::slice::from_ref(&ibatis_file),
            &mut ctx.graph,
            &mut ctx.proc_index,
            &mut ctx.mapper_index,
            &mut ctx.table_index,
            &mut ctx.builtin_index,
        );

        let count_nodes = ctx.graph.node_weights().filter(|n| {
            matches!(n, Node::BuiltinFunction { name, .. } if name.eq_ignore_ascii_case("count"))
        }).count();
        assert_eq!(count_nodes, 1, "one COUNT node");

        let builtin_edges = ctx
            .graph
            .edge_weights()
            .filter(|e| matches!(e, Edge::UsesBuiltinFunction { .. }))
            .count();
        assert_eq!(
            builtin_edges, 1,
            "COUNT appearing twice in one statement should produce one edge (dedup)"
        );
    }

    #[test]
    fn duplicate_java_classes_produce_single_class_node() {
        use crate::graph::builder::GraphBuildContext;
        use crate::parser::java_method::{JavaClassInfo, JavaParseResult};

        let class = JavaClassInfo {
            fqn: "com.example.UserDao".to_string(),
            name: "UserDao".to_string(),
            package: "com.example".to_string(),
            extends: None,
            implements: vec![],
            file: PathBuf::from("/a/UserDao.java"),
            line: 3,
        };

        let make_result = |path_str: &str| JavaParseResult {
            file: PathBuf::from(path_str),
            package: "com.example".to_string(),
            imports: vec![],
            classes: vec![class.clone()],
            methods: vec![],
            di_injections: vec![],
            content_hash: "abc".to_string(),
        };

        let results = vec![
            make_result("/a/UserDao.java"),
            make_result("/b/UserDao.java"),
        ];

        let mut ctx = GraphBuildContext::new();
        GraphBuilder::add_java_method_nodes_from_parsed(
            &results,
            &mut ctx.graph,
            &mut ctx.proc_index,
            &ctx.mapper_index,
        );

        let class_nodes: Vec<_> = ctx
            .graph
            .node_indices()
            .filter(|i| {
                matches!(
                    &ctx.graph[*i],
                    Node::JavaClass { fqn, .. } if fqn == "com.example.UserDao"
                )
            })
            .collect();

        assert_eq!(
            class_nodes.len(),
            1,
            "duplicate JavaClassInfo with same FQN should produce exactly 1 JavaClass node, got {}",
            class_nodes.len()
        );
    }

    #[test]
    fn function_call_in_expression_creates_edge() {
        let sql = r#"
            CREATE FUNCTION calc_total(p INT) RETURNS INTEGER AS $$
            BEGIN RETURN p * 2; END;
            $$;
            CREATE PROCEDURE process_order AS $$
            DECLARE v INT;
            BEGIN
                v := calc_total(1);
            END;
            $$;
        "#;
        let graph = build_from_sql(sql);

        let func_idx = graph
            .node_indices()
            .find(|i| matches!(&graph[*i], Node::Function { id, .. } if id.name == "calc_total"))
            .expect("calc_total Function node should exist");

        let proc_idx = graph
            .node_indices()
            .find(
                |i| matches!(&graph[*i], Node::Procedure { id, .. } if id.name == "process_order"),
            )
            .expect("process_order Procedure node should exist");

        let has_edge = graph.edge_indices().any(|e| {
            let (src, dst) = graph.edge_endpoints(e).unwrap();
            src == proc_idx && dst == func_idx && matches!(&graph[e], Edge::DirectCall { .. })
        });
        assert!(
            has_edge,
            "Expected DirectCall edge from process_order to calc_total"
        );
    }

    #[test]
    fn function_call_via_perform_creates_edge() {
        let sql = r#"
            CREATE FUNCTION bar() RETURNS INTEGER AS $$
            BEGIN RETURN 1; END;
            $$;
            CREATE PROCEDURE foo() AS $$
            BEGIN
                PERFORM bar();
            END;
            $$;
        "#;
        let graph = build_from_sql(sql);

        let bar_idx = graph
            .node_indices()
            .find(|i| matches!(&graph[*i], Node::Function { id, .. } if id.name == "bar"))
            .expect("bar Function node should exist");

        let has_edge = graph.edge_indices().any(|e| {
            let (_, dst) = graph.edge_endpoints(e).unwrap();
            dst == bar_idx && matches!(&graph[e], Edge::DirectCall { .. })
        });
        assert!(has_edge, "Expected DirectCall edge to bar via PERFORM");
    }

    #[test]
    fn builtin_function_not_captured_as_call() {
        let sql = r#"
            CREATE PROCEDURE aggregate_data AS $$
            BEGIN
                PERFORM COUNT(*) FROM dual;
            END;
            $$;
        "#;
        let graph = build_from_sql(sql);

        let call_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| {
                matches!(
                    &graph[*e],
                    Edge::DirectCall { .. } | Edge::DynamicCall { .. }
                )
            })
            .collect();
        assert!(
            call_edges.is_empty(),
            "Built-in COUNT should not create call edges"
        );
    }

    #[test]
    fn builtin_function_captured_as_node() {
        let sql = r#"
            CREATE PROCEDURE aggregate_data AS $$
            BEGIN
                PERFORM COUNT(*) FROM dual;
            END;
            $$;
        "#;
        let graph = build_from_sql(sql);

        // Assert a BuiltinFunction node exists for COUNT
        let builtin_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| {
                matches!(
                    &graph[*i],
                    Node::BuiltinFunction { name, .. } if name.eq_ignore_ascii_case("count")
                )
            })
            .collect();
        assert_eq!(
            builtin_nodes.len(),
            1,
            "Expected exactly one BuiltinFunction node for 'count'"
        );

        // Verify category and domain are populated (from AST builtin meta)
        let builtin_idx = builtin_nodes[0];
        match &graph[builtin_idx] {
            Node::BuiltinFunction {
                category, domain, ..
            } => {
                assert!(!category.is_empty(), "category should not be empty");
                assert!(!domain.is_empty(), "domain should not be empty");
            }
            _ => panic!("expected BuiltinFunction node"),
        }

        // Assert a UsesBuiltinFunction edge exists from the procedure
        let has_uses_edge = graph
            .edge_indices()
            .any(|e| matches!(&graph[e], Edge::UsesBuiltinFunction { .. }));
        assert!(
            has_uses_edge,
            "Expected at least one UsesBuiltinFunction edge"
        );

        // Verify the edge connects the procedure to the builtin node
        let procedure_idx = graph
            .node_indices()
            .find(
                |i| matches!(&graph[*i], Node::Procedure { id, .. } if id.name == "aggregate_data"),
            )
            .expect("Procedure node aggregate_data should exist");
        let edge_connects_proc_to_builtin = graph.edge_indices().any(|e| {
            let (src, dst) = graph.edge_endpoints(e).unwrap();
            src == procedure_idx
                && dst == builtin_idx
                && matches!(&graph[e], Edge::UsesBuiltinFunction { .. })
        });
        assert!(
            edge_connects_proc_to_builtin,
            "Expected UsesBuiltinFunction edge from aggregate_data to count"
        );
    }

    #[test]
    fn procedure_call_builtin_captured_as_node() {
        let sql = r#"
            CREATE PROCEDURE log_msg AS $$
            BEGIN
                dbe_output.put_line('hello');
            END;
            $$;
        "#;
        let graph = build_from_sql(sql);

        let builtin_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| {
                matches!(
                    &graph[*i],
                    Node::BuiltinFunction { name, .. }
                        if name.eq_ignore_ascii_case("dbe_output.put_line")
                )
            })
            .collect();
        assert_eq!(
            builtin_nodes.len(),
            1,
            "Expected one BuiltinFunction node for dbe_output.put_line (procedure call path)"
        );

        match &graph[builtin_nodes[0]] {
            Node::BuiltinFunction {
                category, domain, ..
            } => {
                assert!(!category.is_empty(), "category should not be empty");
                assert!(!domain.is_empty(), "domain should not be empty");
            }
            _ => panic!("expected BuiltinFunction node"),
        }

        let proc_idx = graph
            .node_indices()
            .find(|i| matches!(&graph[*i], Node::Procedure { id, .. } if id.name == "log_msg"))
            .expect("Procedure log_msg should exist");
        let has_edge = graph.edge_indices().any(|e| {
            let (src, dst) = graph.edge_endpoints(e).unwrap();
            src == proc_idx
                && dst == builtin_nodes[0]
                && matches!(&graph[e], Edge::UsesBuiltinFunction { .. })
        });
        assert!(
            has_edge,
            "Expected UsesBuiltinFunction edge from log_msg to dbe_output.put_line"
        );
    }

    #[test]
    fn operator_any_creates_builtin_node() {
        let sql = "CREATE OR REPLACE PROCEDURE proc_any() AS $$
        BEGIN
            FOR r IN (SELECT * FROM t1 WHERE col > ANY(SELECT col FROM t2)) LOOP
                NULL;
            END LOOP;
        END;
        $$ LANGUAGE plpgsql;";
        let graph = build_from_sql(sql);
        let any_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| {
                matches!(&graph[*i], Node::BuiltinFunction { name, category, .. }
                    if name.eq_ignore_ascii_case("any") && category == "Operator")
            })
            .collect();
        assert_eq!(
            any_nodes.len(),
            1,
            "expected one BuiltinFunction node for ANY"
        );
        let has_edge = graph
            .edge_indices()
            .any(|e| matches!(&graph[e], Edge::UsesBuiltinFunction { .. }));
        assert!(has_edge, "expected UsesBuiltinFunction edge");
    }

    #[test]
    fn operator_exists_creates_builtin_node() {
        let sql = "CREATE OR REPLACE PROCEDURE proc_exists() AS $$
        BEGIN
            FOR r IN (SELECT * FROM t1 WHERE EXISTS(SELECT 1 FROM t2 WHERE t2.id = t1.id)) LOOP
                NULL;
            END LOOP;
        END;
        $$ LANGUAGE plpgsql;";
        let graph = build_from_sql(sql);
        let exists_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| {
                matches!(&graph[*i], Node::BuiltinFunction { name, category, domain, .. }
                    if name.eq_ignore_ascii_case("exists")
                    && category == "Operator"
                    && domain == "Predicate")
            })
            .collect();
        assert_eq!(
            exists_nodes.len(),
            1,
            "expected one BuiltinFunction node for EXISTS"
        );
    }

    #[test]
    fn operator_in_subquery_creates_builtin_node() {
        let sql = "CREATE OR REPLACE PROCEDURE proc_in() AS $$
        BEGIN
            FOR r IN (SELECT * FROM t1 WHERE col IN (SELECT col FROM t2)) LOOP
                NULL;
            END LOOP;
        END;
        $$ LANGUAGE plpgsql;";
        let graph = build_from_sql(sql);
        let in_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| {
                matches!(&graph[*i], Node::BuiltinFunction { name, domain, .. }
                    if name.eq_ignore_ascii_case("in") && domain == "Predicate")
            })
            .collect();
        assert_eq!(
            in_nodes.len(),
            1,
            "expected one BuiltinFunction node for IN"
        );
    }

    #[test]
    fn operator_all_creates_builtin_node() {
        let sql = "CREATE OR REPLACE PROCEDURE proc_all() AS $$
        BEGIN
            FOR r IN (SELECT * FROM t1 WHERE col > ALL(SELECT col FROM t2)) LOOP
                NULL;
            END LOOP;
        END;
        $$ LANGUAGE plpgsql;";
        let graph = build_from_sql(sql);
        let all_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| {
                matches!(&graph[*i], Node::BuiltinFunction { name, domain, .. }
                    if name.eq_ignore_ascii_case("all") && domain == "Comparison")
            })
            .collect();
        assert_eq!(
            all_nodes.len(),
            1,
            "expected one BuiltinFunction node for ALL"
        );
    }

    #[test]
    fn operator_some_creates_builtin_node() {
        let sql = "CREATE OR REPLACE PROCEDURE proc_some() AS $$
        BEGIN
            FOR r IN (SELECT * FROM t1 WHERE col = SOME(SELECT col FROM t2)) LOOP
                NULL;
            END LOOP;
        END;
        $$ LANGUAGE plpgsql;";
        let graph = build_from_sql(sql);
        let some_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| {
                matches!(&graph[*i], Node::BuiltinFunction { name, .. }
                    if name.eq_ignore_ascii_case("some"))
            })
            .collect();
        assert_eq!(
            some_nodes.len(),
            1,
            "expected one BuiltinFunction node for SOME"
        );
        let any_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| {
                matches!(&graph[*i], Node::BuiltinFunction { name, .. }
                    if name.eq_ignore_ascii_case("any"))
            })
            .collect();
        assert!(any_nodes.is_empty(), "SOME should NOT create an ANY node");
    }

    #[test]
    fn operator_not_in_creates_builtin_node() {
        let sql = "CREATE OR REPLACE PROCEDURE proc_not_in() AS $$
        BEGIN
            FOR r IN (SELECT * FROM t1 WHERE col NOT IN (SELECT col FROM t2)) LOOP
                NULL;
            END LOOP;
        END;
        $$ LANGUAGE plpgsql;";
        let graph = build_from_sql(sql);
        let not_in_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| {
                matches!(&graph[*i], Node::BuiltinFunction { name, domain, .. }
                    if name.eq_ignore_ascii_case("not_in") && domain == "Predicate")
            })
            .collect();
        assert_eq!(
            not_in_nodes.len(),
            1,
            "expected one BuiltinFunction node for NOT_IN"
        );
    }

    #[test]
    fn operator_extraction_does_not_break_function_call() {
        let sql = "CREATE OR REPLACE PROCEDURE proc_with_count() AS $$
        BEGIN
            PERFORM COUNT(*) FROM dual;
        END;
        $$ LANGUAGE plpgsql;";
        let graph = build_from_sql(sql);
        let count_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| {
                matches!(&graph[*i], Node::BuiltinFunction { name, .. }
                    if name.eq_ignore_ascii_case("count"))
            })
            .collect();
        assert_eq!(
            count_nodes.len(),
            1,
            "COUNT should still be extracted as BuiltinFunction"
        );
        for idx in graph.node_indices() {
            if let Node::BuiltinFunction { name, category, .. } = &graph[idx] {
                if category == "Operator" {
                    panic!(
                        "unexpected Operator node '{}' from FunctionCall-only SQL",
                        name
                    );
                }
            }
        }
    }

    #[test]
    fn hint_tablescan_creates_builtin_node() {
        let sql = "CREATE OR REPLACE PROCEDURE proc_hint() AS $$
        BEGIN
            FOR r IN (SELECT /*+ tablescan(t1) */ * FROM t1) LOOP
                NULL;
            END LOOP;
        END;
        $$ LANGUAGE plpgsql;";
        let graph = build_from_sql(sql);
        let hint_nodes: Vec<_> = graph
            .node_indices()
            .filter(|i| {
                matches!(&graph[*i], Node::BuiltinFunction { name, category, .. }
                    if name.eq_ignore_ascii_case("tablescan") && category == "Hint")
            })
            .collect();
        assert_eq!(
            hint_nodes.len(),
            1,
            "expected one BuiltinFunction node for tablescan hint"
        );
    }

    #[test]
    fn hint_nestloop_creates_builtin_node() {
        let sql = "CREATE OR REPLACE PROCEDURE proc_hints() AS $$
        BEGIN
            FOR r IN (SELECT /*+ nestloop(t1 t2) */ * FROM t1 JOIN t2 ON t1.id = t2.id) LOOP
                NULL;
            END LOOP;
        END;
        $$ LANGUAGE plpgsql;";
        let graph = build_from_sql(sql);
        let nestloop: Vec<_> = graph
            .node_indices()
            .filter(
                |i| matches!(&graph[*i], Node::BuiltinFunction { name, .. } if name == "nestloop"),
            )
            .collect();
        assert_eq!(nestloop.len(), 1, "expected nestloop node");
    }

    #[test]
    fn multi_hint_use_cplan_indexscan_not_combined() {
        let sql = "CREATE OR REPLACE PROCEDURE p() AS $$
        BEGIN
            FOR r IN (SELECT /*+ use_cplan indexscan(t1) */ * FROM t1) LOOP NULL; END LOOP;
        END;
        $$ LANGUAGE plpgsql;";
        let graph = build_from_sql(sql);
        let use_cplan: Vec<_> = graph
            .node_indices()
            .filter(
                |i| matches!(&graph[*i], Node::BuiltinFunction { name, .. } if name == "use_cplan"),
            )
            .collect();
        let indexscan: Vec<_> = graph
            .node_indices()
            .filter(
                |i| matches!(&graph[*i], Node::BuiltinFunction { name, .. } if name == "indexscan"),
            )
            .collect();
        assert_eq!(use_cplan.len(), 1, "use_cplan should be a separate node");
        assert_eq!(indexscan.len(), 1, "indexscan should be a separate node");
        let combined: Vec<_> = graph
            .node_indices()
            .filter(
                |i| matches!(&graph[*i], Node::BuiltinFunction { name, .. } if name.contains(' ')),
            )
            .collect();
        assert!(combined.is_empty(), "no hint node should contain spaces");
    }

    #[test]
    fn duplicate_java_methods_produce_single_method_node() {
        use crate::graph::builder::GraphBuildContext;
        use crate::parser::java_method::{JavaClassInfo, JavaMethodInfo, JavaParseResult};

        let class = JavaClassInfo {
            fqn: "com.example.UserDao".to_string(),
            name: "UserDao".to_string(),
            package: "com.example".to_string(),
            extends: None,
            implements: vec![],
            file: PathBuf::from("/a/UserDao.java"),
            line: 3,
        };

        let method = JavaMethodInfo {
            name: "findAll".to_string(),
            class_fqn: "com.example.UserDao".to_string(),
            signature: "List<User> findAll()".to_string(),
            file: PathBuf::from("/a/UserDao.java"),
            line: 8,
            calls: vec![],
        };

        let make_result = |path_str: &str| JavaParseResult {
            file: PathBuf::from(path_str),
            package: "com.example".to_string(),
            imports: vec![],
            classes: vec![class.clone()],
            methods: vec![method.clone()],
            di_injections: vec![],
            content_hash: "abc".to_string(),
        };

        let results = vec![
            make_result("/a/UserDao.java"),
            make_result("/b/UserDao.java"),
        ];

        let mut ctx = GraphBuildContext::new();
        GraphBuilder::add_java_method_nodes_from_parsed(
            &results,
            &mut ctx.graph,
            &mut ctx.proc_index,
            &ctx.mapper_index,
        );

        let method_nodes: Vec<_> = ctx
            .graph
            .node_indices()
            .filter(|i| {
                matches!(
                    &ctx.graph[*i],
                    Node::JavaMethod { fqn, .. } if fqn == "com.example.UserDao.findAll"
                )
            })
            .collect();

        assert_eq!(
            method_nodes.len(),
            1,
            "duplicate JavaMethodInfo with same FQN should produce exactly 1 JavaMethod node, got {}",
            method_nodes.len()
        );
    }

    #[test]
    fn plsql_varray_type_constructor_not_unresolved() {
        let sql = r#"
            CREATE OR REPLACE PROCEDURE PROC_VARRAY AS
            BEGIN
                DECLARE
                    TYPE arr_type IS VARRAY(4) OF VARCHAR2(100);
                    table_array arr_type := arr_type('A','B','C','D');
                BEGIN
                    NULL;
                END;
            END;
        "#;
        let graph = build_from_sql(sql);
        let unresolved: Vec<String> = graph
            .node_indices()
            .filter_map(|i| match &graph[i] {
                Node::Unresolved { raw_expr, .. } => Some((**raw_expr).clone()),
                _ => None,
            })
            .collect();
        assert!(
            unresolved.is_empty(),
            "VARRAY type constructor must not spawn unresolved node: {:?}",
            unresolved
        );
    }

    #[test]
    fn plsql_table_of_type_constructor_not_unresolved() {
        let sql = r#"
            CREATE OR REPLACE PROCEDURE PROC_TABLEOF AS
            BEGIN
                DECLARE
                    TYPE t_work_array IS TABLE OF VARCHAR2(100);
                    v_work_array t_work_array := t_work_array();
                BEGIN
                    NULL;
                END;
            END;
        "#;
        let graph = build_from_sql(sql);
        let unresolved: Vec<String> = graph
            .node_indices()
            .filter_map(|i| match &graph[i] {
                Node::Unresolved { raw_expr, .. } => Some((**raw_expr).clone()),
                _ => None,
            })
            .collect();
        assert!(
            unresolved.is_empty(),
            "TABLE OF type constructor must not spawn unresolved node: {:?}",
            unresolved
        );
    }

    #[test]
    fn plsql_index_by_type_declaration_no_unresolved() {
        let sql = r#"
            CREATE OR REPLACE PROCEDURE PROC_INDEXBY AS
            BEGIN
                DECLARE
                    TYPE vchartab IS TABLE OF VARCHAR2(4000) INDEX BY INTEGER;
                    vchar_array vchartab;
                BEGIN
                    vchar_array(1) := 'x';
                END;
            END;
        "#;
        let graph = build_from_sql(sql);
        let unresolved: Vec<String> = graph
            .node_indices()
            .filter_map(|i| match &graph[i] {
                Node::Unresolved { raw_expr, .. } => Some((**raw_expr).clone()),
                _ => None,
            })
            .collect();
        assert!(
            unresolved.is_empty(),
            "INDEX BY collection indexing on local var must not spawn unresolved node: {:?}",
            unresolved
        );
    }

    #[test]
    fn plsql_package_variable_collection_index_not_unresolved() {
        let sql = r#"
            CREATE OR REPLACE PACKAGE BODY BIGFUND.PKG_CLR_RULE_OPT AS
                TYPE vchartab_pkg IS TABLE OF VARCHAR2(4000) INDEX BY INTEGER;
                vchar_array_pkg vchartab_pkg;

                PROCEDURE use_pkg_var IS
                BEGIN
                    vchar_array_pkg(1) := 'x';
                END;
            END;
        "#;
        let graph = build_from_sql(sql);
        let unresolved: Vec<String> = graph
            .node_indices()
            .filter_map(|i| match &graph[i] {
                Node::Unresolved { raw_expr, .. } => Some((**raw_expr).clone()),
                _ => None,
            })
            .collect();
        assert!(
            unresolved.is_empty(),
            "package-level variable used as collection index must not spawn unresolved node: {:?}",
            unresolved
        );
    }

    #[test]
    fn plsql_package_type_constructor_not_unresolved() {
        // The constructor call must be inside a PROCEDURE body (not a
        // package-level Variable initializer) so collect_package_call_edges
        // actually walks it — package Variable initializers are never visited.
        let sql = r#"
            CREATE OR REPLACE PACKAGE BODY BIGFUND.PKG_DEMO AS
                TYPE int_list IS TABLE OF INTEGER;

                PROCEDURE init IS
                    v int_list := int_list(1, 2, 3);
                BEGIN
                    NULL;
                END;
            END;
        "#;
        let graph = build_from_sql(sql);
        let unresolved: Vec<String> = graph
            .node_indices()
            .filter_map(|i| match &graph[i] {
                Node::Unresolved { raw_expr, .. } => Some((**raw_expr).clone()),
                _ => None,
            })
            .collect();
        assert!(
            unresolved.is_empty(),
            "package-level TYPE used as constructor in procedure body must not spawn unresolved \
             node: {:?}",
            unresolved
        );
    }

    #[test]
    fn spec_declared_collection_var_visible_in_body_no_unresolved() {
        // TYPE + variable declared in the package SPEC; used in the package
        // BODY. The body extractor must inherit the spec's public symbols so
        // `vchar_array(1)` is not misread as a procedure call.
        let sql = r#"
            CREATE OR REPLACE PACKAGE pkg_specdemo IS
                TYPE vchartab IS TABLE OF VARCHAR2(4000) INDEX BY INTEGER;
                vchar_array vchartab;
            END pkg_specdemo;

            CREATE OR REPLACE PACKAGE BODY pkg_specdemo AS
                PROCEDURE use_it IS
                BEGIN
                    vchar_array(1) := 'x';
                END use_it;
            END pkg_specdemo;
        "#;
        let graph = build_from_sql(sql);
        let unresolved: Vec<String> = graph
            .node_indices()
            .filter_map(|i| match &graph[i] {
                Node::Unresolved { raw_expr, .. } => Some((**raw_expr).clone()),
                _ => None,
            })
            .collect();
        assert!(
            unresolved.is_empty(),
            "spec-declared collection variable used in body must not spawn unresolved node: {:?}",
            unresolved
        );
    }

    #[test]
    fn spec_declared_var_visible_in_body_with_pkg_name_case_mismatch() {
        // Spec and body use DIFFERENT casing for the package name. Spec↔body
        // linkage must be case-insensitive so the spec's symbols still seed
        // the body extractor's scope.
        let sql = r#"
            CREATE OR REPLACE PACKAGE PKG_SPECCASE IS
                TYPE vchartab IS TABLE OF VARCHAR2(4000) INDEX BY INTEGER;
                vchar_array vchartab;
            END PKG_SPECCASE;

            CREATE OR REPLACE PACKAGE BODY pkg_speccase AS
                PROCEDURE use_it IS
                BEGIN
                    vchar_array(1) := 'x';
                END use_it;
            END pkg_speccase;
        "#;
        let graph = build_from_sql(sql);
        let unresolved: Vec<String> = graph
            .node_indices()
            .filter_map(|i| match &graph[i] {
                Node::Unresolved { raw_expr, .. } => Some((**raw_expr).clone()),
                _ => None,
            })
            .collect();
        assert!(
            unresolved.is_empty(),
            "spec-declared variable must remain visible to body even when package name casing \
             differs; got unresolved: {:?}",
            unresolved
        );
    }

    #[test]
    fn plsql_type_filter_does_not_suppress_real_call() {
        let sql = r#"
            CREATE OR REPLACE PROCEDURE real_callee AS BEGIN NULL; END;

            CREATE OR REPLACE PROCEDURE caller AS
            BEGIN
                DECLARE
                    TYPE local_type IS TABLE OF VARCHAR2(10);
                    v local_type := local_type();
                BEGIN
                    real_callee();
                END;
            END;
        "#;
        let graph = build_from_sql(sql);

        let unresolved: Vec<String> = graph
            .node_indices()
            .filter_map(|i| match &graph[i] {
                Node::Unresolved { raw_expr, .. } => Some((**raw_expr).clone()),
                _ => None,
            })
            .collect();
        assert!(
            unresolved.is_empty(),
            "no unresolved nodes expected: {:?}",
            unresolved
        );

        let call_edges: Vec<_> = graph
            .edge_indices()
            .filter(|e| matches!(&graph[*e], Edge::DirectCall { .. }))
            .collect();
        assert_eq!(
            call_edges.len(),
            1,
            "real_callee() call must still produce a DirectCall edge"
        );
    }

    // ── try_resolve_routine tests ────────────────────────────────────

    /// Helper to build resolver indexes from a graph, matching the logic
    /// in `resolve_unresolved_nodes`.
    fn build_resolver_indexes(
        graph: &crate::graph::CodeGraph,
    ) -> (
        HashMap<String, petgraph::graph::NodeIndex>,
        HashMap<String, Vec<petgraph::graph::NodeIndex>>,
        HashMap<String, Vec<(Option<String>, petgraph::graph::NodeIndex)>>,
        HashMap<(String, String), petgraph::graph::NodeIndex>,
    ) {
        let mut lower_qualified: HashMap<String, petgraph::graph::NodeIndex> = HashMap::new();
        let mut bare_name_lower: HashMap<String, Vec<petgraph::graph::NodeIndex>> = HashMap::new();
        let mut bare_name_schemas: HashMap<
            String,
            Vec<(Option<String>, petgraph::graph::NodeIndex)>,
        > = HashMap::new();
        let mut pkg_member_lower: HashMap<(String, String), petgraph::graph::NodeIndex> =
            HashMap::new();

        for idx in graph.node_indices() {
            let routine_id = match &graph[idx] {
                crate::graph::Node::Procedure { id, .. }
                | crate::graph::Node::Function { id, .. } => id,
                _ => continue,
            };
            let qualified_lower = routine_id.to_string().to_lowercase();
            lower_qualified.entry(qualified_lower).or_insert(idx);

            let name_lower = routine_id.name.to_lowercase();
            bare_name_lower
                .entry(name_lower.clone())
                .or_default()
                .push(idx);
            bare_name_schemas
                .entry(name_lower)
                .or_default()
                .push((routine_id.schema.as_ref().map(|s| s.to_lowercase()), idx));

            // Schema-as-package indexing (same logic as resolve_unresolved_nodes)
            if let Some(ref schema) = routine_id.schema {
                if routine_id.package.is_none() {
                    pkg_member_lower
                        .entry((schema.to_lowercase(), routine_id.name.to_lowercase()))
                        .or_insert(idx);
                }
            }
        }

        (
            lower_qualified,
            bare_name_lower,
            bare_name_schemas,
            pkg_member_lower,
        )
    }

    #[test]
    fn try_resolve_routine_resolved_returns_correct_idx() {
        // Test (a): a resolvable name returns Resolved(idx) with the SAME idx
        // as the old code path (regression guard).
        use crate::graph::{RoutineId, RoutineKind, SourceLocation};
        use std::sync::Arc;

        let mut graph = crate::graph::CodeGraph::new();
        let proc_idx = graph.add_node(crate::graph::Node::Procedure {
            id: RoutineId {
                schema: Some("public".to_string()),
                package: None,
                name: "my_proc".to_string(),
                kind: RoutineKind::Procedure,
            },
            location: SourceLocation {
                file: Arc::new(std::path::PathBuf::from("test.sql")),
                line: 1,
            },
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });

        let (lower_qualified, bare_name_lower, bare_name_schemas, pkg_member_lower) =
            build_resolver_indexes(&graph);

        let result = super::try_resolve_routine(
            "public.my_proc",
            &lower_qualified,
            &bare_name_lower,
            &bare_name_schemas,
            &pkg_member_lower,
            &[],
        );

        match result {
            super::ResolveOutcome::Resolved(idx, _) => assert_eq!(
                idx, proc_idx,
                "Resolved index must match the known procedure node"
            ),
            super::ResolveOutcome::Miss(trace) => {
                panic!("Expected Resolved but got Miss with trace: {trace:?}")
            }
        }
    }

    #[test]
    fn try_resolve_routine_miss_has_correct_trace() {
        // Test (b): a name with no match returns Miss whose StrategyTrace
        // fields are correct and s1_hit == false.
        let lower_qualified = HashMap::new();
        let bare_name_lower = HashMap::new();
        let bare_name_schemas = HashMap::new();
        let pkg_member_lower = HashMap::new();
        let caller_schemas: Vec<Option<String>> = vec![];

        let result = super::try_resolve_routine(
            "nonexistent.proc",
            &lower_qualified,
            &bare_name_lower,
            &bare_name_schemas,
            &pkg_member_lower,
            &caller_schemas,
        );

        match result {
            super::ResolveOutcome::Resolved(_, _) => {
                panic!("Expected Miss for a name with no matching nodes")
            }
            super::ResolveOutcome::Miss(trace) => {
                // parsed_schema/name from rsplit_once('.')
                assert_eq!(
                    trace.parsed_schema,
                    Some("nonexistent".to_string()),
                    "parsed_schema should be the part before the last dot"
                );
                assert_eq!(
                    trace.parsed_name, "proc",
                    "parsed_name should be the part after the last dot"
                );
                // s1_qualified_key = raw_name.to_lowercase()
                assert_eq!(
                    trace.s1_qualified_key, "nonexistent.proc",
                    "s1_qualified_key should be the lowercased raw_name"
                );
                assert!(!trace.s1_hit, "s1 must not have hit on empty indexes");
                // raw_name contains '.' so s3_lookup should be set
                assert_eq!(
                    trace.s3_lookup,
                    Some(("nonexistent".to_string(), "proc".to_string())),
                    "s3_lookup should be (pkg_part_lower, name_part_lower)"
                );
                assert!(!trace.s3_hit, "s3 must not have hit on empty indexes");
                assert!(
                    trace.caller_schemas.is_empty(),
                    "caller_schemas should match the passed slice"
                );
            }
        }
    }

    #[test]
    fn try_resolve_routine_ambiguous_bare_resolves_via_s7() {
        // Test (c): 2 procedures sharing the same name but different schemas.
        // Old behavior resolves via S7 (first-candidate best-effort).
        // New behavior must match.
        use crate::graph::{RoutineId, RoutineKind, SourceLocation};
        use std::sync::Arc;

        let mut graph = crate::graph::CodeGraph::new();
        let _idx_a = graph.add_node(crate::graph::Node::Procedure {
            id: RoutineId {
                schema: Some("schema_a".to_string()),
                package: None,
                name: "shared_name".to_string(),
                kind: RoutineKind::Procedure,
            },
            location: SourceLocation {
                file: Arc::new(std::path::PathBuf::from("test.sql")),
                line: 1,
            },
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let _idx_b = graph.add_node(crate::graph::Node::Procedure {
            id: RoutineId {
                schema: Some("schema_b".to_string()),
                package: None,
                name: "shared_name".to_string(),
                kind: RoutineKind::Procedure,
            },
            location: SourceLocation {
                file: Arc::new(std::path::PathBuf::from("test.sql")),
                line: 2,
            },
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });

        let (lower_qualified, bare_name_lower, bare_name_schemas, pkg_member_lower) =
            build_resolver_indexes(&graph);

        // Query by bare name (no qualifier) with no caller schemas.
        // Old code: S4 sees 2 matches → ambiguous → S5/S6 no match → S7 picks first.
        // S7 always resolves, so we assert Resolved.
        let result = super::try_resolve_routine(
            "shared_name",
            &lower_qualified,
            &bare_name_lower,
            &bare_name_schemas,
            &pkg_member_lower,
            &[], // empty caller schemas
        );

        match result {
            super::ResolveOutcome::Resolved(idx, _) => {
                // S7 picks the first candidate registered (schema_a's entry).
                assert_eq!(
                    idx, _idx_a,
                    "S7 should resolve to the first-registered candidate (schema_a)"
                );
            }
            super::ResolveOutcome::Miss(trace) => {
                panic!("Expected Resolved (S7 disambiguation) but got Miss: {trace:?}");
            }
        }
    }

    // ── survivor diagnostic tests ──

    #[test]
    fn levenshtein_identical() {
        assert_eq!(super::levenshtein("hello", "hello"), 0);
    }

    #[test]
    fn levenshtein_one_edit() {
        assert_eq!(super::levenshtein("hello", "hallo"), 1);
    }

    #[test]
    fn levenshtein_empty_vs_nonempty() {
        assert_eq!(super::levenshtein("", "hello"), 5);
        assert_eq!(super::levenshtein("hello", ""), 5);
    }

    #[test]
    fn levenshtein_insert_delete() {
        assert_eq!(super::levenshtein("hello", "hell"), 1);
        assert_eq!(super::levenshtein("hell", "hello"), 1);
    }

    #[test]
    fn levenshtein_case_sensitive() {
        // levenshtein is case-sensitive; callers lowercase inputs first
        assert_eq!(super::levenshtein("Hello", "hello"), 1);
    }

    #[test]
    fn format_survivor_diagnostic_with_s3() {
        use crate::graph::{RoutineId, RoutineKind};

        let trace = super::StrategyTrace {
            parsed_schema: Some("S".to_string()),
            parsed_name: "M".to_string(),
            s1_qualified_key: "s.m".to_string(),
            s1_hit: false,
            s3_lookup: Some(("s".to_string(), "m".to_string())),
            s3_hit: false,
            caller_schemas: vec![],
        };

        let candidates = vec![(
            1usize,
            RoutineId {
                schema: Some("S".to_string()),
                package: Some("P".to_string()),
                name: "M".to_string(),
                kind: RoutineKind::Procedure,
            },
        )];

        let output = super::format_survivor_diagnostic("S.M", &trace, &candidates);

        assert!(output.contains("'S.M' survived resolution"), "raw_expr");
        assert!(output.contains("S1"), "s1 line");
        assert!(output.contains("miss"), "miss indicator");
        assert!(output.contains("S3"), "s3 line present");
        assert!(output.contains("'S.P.M'"), "candidate display");
        assert!(output.contains("(d=1)"), "distance");
        assert!(output.contains("package:P"), "candidate package field");
    }

    #[test]
    fn format_survivor_diagnostic_no_s3() {
        use crate::graph::RoutineId;

        let trace = super::StrategyTrace {
            parsed_schema: None,
            parsed_name: "M".to_string(),
            s1_qualified_key: "m".to_string(),
            s1_hit: false,
            s3_lookup: None,
            s3_hit: false,
            caller_schemas: vec![],
        };

        let candidates: Vec<(usize, RoutineId)> = vec![];

        let output = super::format_survivor_diagnostic("M", &trace, &candidates);

        assert!(output.contains("'M' survived resolution"));
        assert!(
            !output.contains("S3"),
            "must not contain S3 when s3_lookup is None"
        );
        assert!(
            output.contains("(none within edit-distance threshold)"),
            "none within threshold"
        );
    }

    #[test]
    fn unresolved_creation_suffix_includes_parsed_and_snippet() {
        let suffix = super::unresolved_creation_suffix(
            Some((Some("PKG"), None, "LOG_ORDER")),
            Some(">  42 |   call"),
        );
        assert!(
            suffix.contains(r#"parsed: {schema:Some("PKG"), package:None, name:"LOG_ORDER"}"#),
            "got: {}",
            suffix
        );
        assert!(
            suffix.contains(">  42 |   call"),
            "snippet missing: {}",
            suffix
        );
    }

    #[test]
    fn unresolved_creation_suffix_none_yields_empty() {
        assert_eq!(super::unresolved_creation_suffix(None, None), "");
    }

    #[test]
    fn unresolved_creation_suffix_only_snippet_when_no_parsed() {
        let suffix = super::unresolved_creation_suffix(None, Some("> 1 | x"));
        assert!(!suffix.contains("parsed"), "no parsed line: {}", suffix);
        assert!(suffix.contains("> 1 | x"));
    }

    #[test]
    fn nearest_routine_candidates_finds_close() {
        use crate::graph::{CodeGraph, Node, RoutineId, RoutineKind, SourceLocation};
        use std::sync::Arc;

        let mut graph = CodeGraph::new();
        let idx = graph.add_node(Node::Procedure {
            id: RoutineId {
                schema: Some("S".to_string()),
                package: None,
                name: "process_order".to_string(),
                kind: RoutineKind::Procedure,
            },
            location: SourceLocation {
                file: Arc::new(PathBuf::from("test.sql")),
                line: 1,
            },
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });

        let mut lower_qualified = HashMap::new();
        lower_qualified.insert("s.process_order".to_string(), idx);

        // "process_orders" is 1 edit from "process_order"
        let result =
            super::nearest_routine_candidates("s.process_orders", &lower_qualified, &graph, 3, 3);

        assert!(!result.is_empty(), "should find a close candidate");
        assert_eq!(result[0].0, 1, "edit distance should be 1");
        assert_eq!(result[0].1.name, "process_order");
    }

    #[test]
    fn nearest_routine_candidates_distant_returns_empty() {
        use crate::graph::{CodeGraph, Node, RoutineId, RoutineKind, SourceLocation};
        use std::sync::Arc;

        let mut graph = CodeGraph::new();
        let idx = graph.add_node(Node::Procedure {
            id: RoutineId {
                schema: None,
                package: None,
                name: "calculate_total".to_string(),
                kind: RoutineKind::Procedure,
            },
            location: SourceLocation {
                file: Arc::new(PathBuf::from("test.sql")),
                line: 1,
            },
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });

        let mut lower_qualified = HashMap::new();
        lower_qualified.insert("calculate_total".to_string(), idx);

        // "xyzzy" is far from "calculate_total" (>3 edits at 10 chars)
        let result = super::nearest_routine_candidates("xyzzy", &lower_qualified, &graph, 3, 3);

        assert!(result.is_empty(), "distant name should return empty");
    }

    #[test]
    fn comment_on_column_populates_column_comment() {
        let sql = r#"
            CREATE TABLE orders (
                id INTEGER,
                amount NUMERIC
            );
            COMMENT ON COLUMN orders.id IS 'primary key';
            COMMENT ON COLUMN orders.amount IS 'order amount';
        "#;
        let graph = build_from_sql(sql);

        let table_idx = graph
            .node_indices()
            .find(|&i| matches!(&graph[i], Node::Table { name, .. } if name == "orders"))
            .expect("orders table should exist");

        if let Node::Table { columns, .. } = &graph[table_idx] {
            assert_eq!(columns.len(), 2);
            let id_col = columns.iter().find(|c| c.name == "id").unwrap();
            let amount_col = columns.iter().find(|c| c.name == "amount").unwrap();
            assert_eq!(id_col.comment.as_deref(), Some("primary key"));
            assert_eq!(amount_col.comment.as_deref(), Some("order amount"));
        } else {
            panic!("expected table node");
        }
    }

    #[test]
    fn comment_on_column_with_schema_qualifier() {
        let sql = r#"
            CREATE TABLE public.items (
                name TEXT
            );
            COMMENT ON COLUMN public.items.name IS 'item name';
        "#;
        let graph = build_from_sql(sql);

        let table_idx = graph
            .node_indices()
            .find(|&i| matches!(&graph[i], Node::Table { name, .. } if name == "items"))
            .expect("items table should exist");

        if let Node::Table { columns, .. } = &graph[table_idx] {
            let name_col = columns.iter().find(|c| c.name == "name").unwrap();
            assert_eq!(name_col.comment.as_deref(), Some("item name"));
        } else {
            panic!("expected table node");
        }
    }

    #[test]
    fn comment_on_column_before_create_table_is_applied() {
        let sql = r#"
            COMMENT ON COLUMN users.email IS 'user email';
            CREATE TABLE users (
                id INTEGER,
                email TEXT
            );
        "#;
        let graph = build_from_sql(sql);

        let table_idx = graph
            .node_indices()
            .find(|&i| matches!(&graph[i], Node::Table { name, .. } if name == "users"))
            .expect("users table should exist");

        if let Node::Table { columns, .. } = &graph[table_idx] {
            let email_col = columns.iter().find(|c| c.name == "email").unwrap();
            assert_eq!(email_col.comment.as_deref(), Some("user email"));
        } else {
            panic!("expected table node");
        }
    }

    #[test]
    fn comment_on_column_with_chinese_characters() {
        let sql = r#"
            CREATE TABLE products (
                name TEXT
            );
            COMMENT ON COLUMN products.name IS '产品名称';
        "#;
        let graph = build_from_sql(sql);

        let table_idx = graph
            .node_indices()
            .find(|&i| matches!(&graph[i], Node::Table { name, .. } if name == "products"))
            .expect("products table should exist");

        if let Node::Table { columns, .. } = &graph[table_idx] {
            let name_col = columns.iter().find(|c| c.name == "name").unwrap();
            assert_eq!(name_col.comment.as_deref(), Some("产品名称"));
            assert_eq!(name_col.comment.as_deref().unwrap().len(), 12);
        } else {
            panic!("expected table node");
        }
    }

    #[test]
    fn should_not_square_parallel_edges_when_deduping_table_view_nodes() {
        use crate::graph::{
            AccessMode, CodeGraph, DataFlowKind, Edge, Node, RoutineId, RoutineKind, SourceLocation,
        };
        use std::sync::Arc;

        let mut graph = CodeGraph::new();
        let file = Arc::new(PathBuf::from("pkg.sql"));
        let proc_idx = graph.add_node(Node::Procedure {
            id: RoutineId {
                schema: Some("app".to_string()),
                package: None,
                name: "p_reader".to_string(),
                kind: RoutineKind::Procedure,
            },
            location: SourceLocation {
                file: file.clone(),
                line: 1,
            },
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let bare_table = graph.add_node(Node::Table {
            schema: None,
            name: "orders".to_string(),
            explicit: false,
            system: false,
            location: None,
            columns: Box::default(),
            partition_by: None,
            distribute_by: None,
            tablespace: None,
            temporary: false,
            unlogged: false,
            ddl_source: None,
        });
        let qualified_table = graph.add_node(Node::Table {
            schema: Some("app".to_string()),
            name: "orders".to_string(),
            explicit: true,
            system: false,
            location: Some(SourceLocation {
                file: file.clone(),
                line: 2,
            }),
            columns: Box::default(),
            partition_by: None,
            distribute_by: None,
            tablespace: None,
            temporary: false,
            unlogged: false,
            ddl_source: None,
        });

        for line in 10..15 {
            graph.add_edge(
                proc_idx,
                bare_table,
                Edge::TableAccess {
                    flow_kind: DataFlowKind::DmlAccess,
                    modes: AccessMode::Read,
                    write_kinds: std::collections::HashSet::new(),
                    location: SourceLocation {
                        file: file.clone(),
                        line,
                    },
                    column_analysis: crate::graph::ColumnDataSlot::Empty,
                },
            );
        }

        GraphBuilder::dedup_table_view_nodes(&mut graph);

        assert!(
            graph
                .node_indices()
                .any(|i| matches!(&graph[i], Node::Table { schema: Some(s), name, .. } if s == "app" && name == "orders")),
            "qualified table node should survive dedup"
        );
        let _ = qualified_table;
        assert_eq!(
            graph.edge_count(),
            5,
            "rewiring 5 parallel edges should preserve 5 edges, not 5*5=25"
        );
    }

    #[test]
    fn should_not_square_parallel_edges_when_resolving_unresolved_nodes() {
        use crate::graph::{CodeGraph, Edge, Node, RoutineId, RoutineKind, SourceLocation};
        use std::sync::Arc;

        let mut graph = CodeGraph::new();
        let file = Arc::new(PathBuf::from("caller.sql"));
        let caller_idx = graph.add_node(Node::Procedure {
            id: RoutineId {
                schema: Some("app".to_string()),
                package: None,
                name: "p_caller".to_string(),
                kind: RoutineKind::Procedure,
            },
            location: SourceLocation {
                file: file.clone(),
                line: 1,
            },
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let target_idx = graph.add_node(Node::Procedure {
            id: RoutineId {
                schema: Some("app".to_string()),
                package: None,
                name: "p_target".to_string(),
                kind: RoutineKind::Procedure,
            },
            location: SourceLocation {
                file: file.clone(),
                line: 20,
            },
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let unres_idx = graph.add_node(Node::Unresolved {
            raw_expr: Box::new("app.p_target".to_string()),
            context: Box::new("app.p_caller".to_string()),
        });

        for line in 5..9 {
            graph.add_edge(
                caller_idx,
                unres_idx,
                Edge::CallsProcedure {
                    location: SourceLocation {
                        file: file.clone(),
                        line,
                    },
                },
            );
        }

        GraphBuilder::resolve_unresolved_nodes(&mut graph);

        assert!(
            graph
                .edges_connecting(caller_idx, target_idx)
                .next()
                .is_some(),
            "unresolved target should resolve to app.p_target"
        );
        assert_eq!(
            graph.edge_count(),
            4,
            "rewiring 4 parallel edges should preserve 4 edges, not 4*4=16"
        );
    }

    #[test]
    fn should_merge_many_table_access_edges_preserving_order_and_dedup() {
        use crate::graph::{
            AccessMode, CodeGraph, DataFlowKind, Edge, Node, RoutineId, RoutineKind, SourceLocation,
        };
        use crate::parser::{
            ColumnAnalysis, ColumnContext, ColumnMapping, ColumnRef, MappingKind, TableAlias,
        };
        use std::collections::{BTreeMap, HashSet};
        use std::sync::Arc;

        let mut graph = CodeGraph::new();
        let file = Arc::new(PathBuf::from("merge_many.sql"));
        let proc_idx = graph.add_node(Node::Procedure {
            id: RoutineId {
                schema: Some("app".to_string()),
                package: None,
                name: "p_many_access".to_string(),
                kind: RoutineKind::Procedure,
            },
            location: SourceLocation {
                file: file.clone(),
                line: 1,
            },
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let tbl_idx = graph.add_node(Node::Table {
            schema: Some("app".to_string()),
            name: "t_target".to_string(),
            explicit: true,
            system: false,
            location: Some(SourceLocation {
                file: file.clone(),
                line: 1,
            }),
            columns: Box::default(),
            partition_by: None,
            distribute_by: None,
            tablespace: None,
            temporary: false,
            unlogged: false,
            ddl_source: None,
        });

        for i in 0..200usize {
            let mut alias_map = BTreeMap::new();
            alias_map.insert(
                "a".to_string(),
                TableAlias {
                    schema: Some("app".to_string()),
                    table: format!("tbl_{}", i),
                },
            );
            let ca = ColumnAnalysis {
                alias_map,
                column_refs: vec![
                    ColumnRef {
                        resolved_table: Some("t_target".to_string()),
                        alias_prefix: Some("a".to_string()),
                        column: "shared_col".to_string(),
                        contexts: vec![ColumnContext::WhereClause],
                    },
                    ColumnRef {
                        resolved_table: Some("t_target".to_string()),
                        alias_prefix: Some("a".to_string()),
                        column: format!("col_{i}"),
                        contexts: vec![ColumnContext::SelectTarget],
                    },
                ],
                column_mappings: vec![
                    ColumnMapping {
                        target_table: Some("t_target".to_string()),
                        target_column: "shared".to_string(),
                        sources: vec![],
                        kind: MappingKind::Direct,
                        expression: None,
                        position: Some(0),
                    },
                    ColumnMapping {
                        target_table: Some("t_target".to_string()),
                        target_column: format!("c_{i}"),
                        sources: vec![],
                        kind: MappingKind::Direct,
                        expression: None,
                        position: Some(i + 1),
                    },
                ],
                read_tables: Some(vec!["shared_src".to_string(), format!("src_{i}")]),
                ..ColumnAnalysis::default()
            };
            graph.add_edge(
                proc_idx,
                tbl_idx,
                Edge::TableAccess {
                    modes: AccessMode::Read,
                    write_kinds: HashSet::new(),
                    flow_kind: DataFlowKind::DmlAccess,
                    location: SourceLocation {
                        file: file.clone(),
                        line: i + 10,
                    },
                    column_analysis: crate::graph::ColumnDataSlot::Inline(Box::new(ca)),
                },
            );
        }

        GraphBuilder::merge_table_access_edges(&mut graph, &|_| None);

        assert_eq!(graph.edge_count(), 1);
        let edge = graph.edge_weights().next().unwrap();
        let Edge::TableAccess {
            column_analysis: crate::graph::ColumnDataSlot::Inline(ca),
            ..
        } = edge
        else {
            panic!("expected merged TableAccess with ColumnAnalysis");
        };
        assert_eq!(ca.column_refs.len(), 201);
        assert_eq!(ca.column_refs[0].column, "shared_col");
        assert_eq!(ca.column_refs[1].column, "col_0");
        assert_eq!(ca.column_mappings.len(), 201);
        assert_eq!(ca.column_mappings[0].target_column, "shared");
        assert_eq!(ca.column_mappings[1].target_column, "c_0");
        let rt = ca.read_tables.as_ref().unwrap();
        assert_eq!(rt.len(), 201);
        assert_eq!(rt[0], "shared_src");
        assert_eq!(rt[1], "src_0");
        // alias_map keeps first-wins
        assert_eq!(ca.alias_map.get("a").unwrap().table, "tbl_0");
    }

    #[test]
    fn should_strip_unused_refs_and_write_only_fields_from_read_table_access_edges() {
        let sql = r#"
CREATE PROCEDURE p_etl AS
BEGIN
    INSERT INTO dst_tbl (c1, c2)
    SELECT a.x, b.y
    FROM src_a a
    JOIN src_b b ON a.id = b.id
    WHERE a.flag = '1';
END;
"#;
        let graph = build_from_sql(sql);

        let mut saw_dst = false;
        let mut saw_src_a = false;
        let mut saw_src_b = false;

        for edge_idx in graph.edge_indices() {
            let Edge::TableAccess {
                modes,
                column_analysis: crate::graph::ColumnDataSlot::Inline(ca),
                ..
            } = &graph[edge_idx]
            else {
                continue;
            };
            let (_, dst) = graph.edge_endpoints(edge_idx).unwrap();
            let Node::Table { name, .. } = &graph[dst] else {
                continue;
            };
            assert!(
                ca.column_refs.is_empty(),
                "TableAccess edge to `{name}` must not retain unused column_refs"
            );
            assert!(
                ca.alias_map.is_empty(),
                "TableAccess edge to `{name}` must not retain unused alias_map"
            );

            match name.as_str() {
                "dst_tbl" => {
                    saw_dst = true;
                    assert!(modes.contains(crate::graph::AccessMode::Write));
                    assert!(
                        !ca.column_mappings.is_empty(),
                        "write edge must keep column_mappings"
                    );
                    assert!(
                        !ca.insert_columns.is_empty(),
                        "write edge must keep insert_columns"
                    );
                    assert!(!ca.join_conditions.is_empty());
                    assert!(!ca.hard_filters.is_empty());
                    let rt = ca.read_tables.as_ref().expect("write edge read_tables");
                    assert!(rt.contains(&"src_a".to_string()));
                    assert!(rt.contains(&"src_b".to_string()));
                }
                "src_a" | "src_b" => {
                    if name == "src_a" {
                        saw_src_a = true;
                    } else {
                        saw_src_b = true;
                    }
                    assert!(!modes.contains(crate::graph::AccessMode::Write));
                    assert!(
                        ca.column_mappings.is_empty(),
                        "read-only edge to `{name}` must not duplicate column_mappings"
                    );
                    assert!(
                        ca.insert_columns.is_empty(),
                        "read-only edge to `{name}` must not duplicate insert_columns"
                    );
                    assert!(
                        ca.update_columns.is_empty(),
                        "read-only edge to `{name}` must not duplicate update_columns"
                    );
                    assert!(
                        !ca.join_conditions.is_empty(),
                        "read-only edge to `{name}` must preserve join_conditions for --table queries"
                    );
                    assert!(
                        !ca.hard_filters.is_empty(),
                        "read-only edge to `{name}` must preserve hard_filters for --table queries"
                    );
                    assert!(ca.read_tables.is_some());
                }
                _ => {}
            }
        }

        assert!(saw_dst && saw_src_a && saw_src_b);
    }

    #[test]
    fn should_keep_only_column_mappings_on_view_depends_on_edges() {
        let sql = r#"
CREATE VIEW v_joined AS
SELECT a.x, b.y
FROM t_left a
JOIN t_right b ON a.id = b.id
WHERE a.status = 'ACTIVE';
"#;
        let graph = build_from_sql(sql);

        let mut depends_on_count = 0usize;
        for edge_idx in graph.edge_indices() {
            if let Edge::DependsOn {
                column_analysis: crate::graph::ColumnDataSlot::Inline(ca),
                ..
            } = &graph[edge_idx]
            {
                depends_on_count += 1;
                assert!(!ca.column_mappings.is_empty());
                assert!(ca.column_refs.is_empty());
                assert!(ca.alias_map.is_empty());
                assert!(ca.join_conditions.is_empty());
                assert!(ca.hard_filters.is_empty());
            }
        }
        assert_eq!(depends_on_count, 2);
    }

    #[cfg(feature = "jsp")]
    #[test]
    fn should_expand_ibatis_variants_incrementally_across_chunks() {
        use ogsql_parser::ibatis::parse_mapper_bytes_structured_with_path;

        let xml_a = br#"<?xml version="1.0" encoding="UTF-8"?>
<mapper namespace="com.demo.MapperA">
  <select id="findA">
    SELECT id FROM orders WHERE 1 = 1
    <if test="status != null">AND status = #{status}</if>
  </select>
</mapper>"#;
        let xml_b = br#"<?xml version="1.0" encoding="UTF-8"?>
<mapper namespace="com.demo.MapperB">
  <select id="findB">
    SELECT id FROM items WHERE 1 = 1
    <if test="kind != null">AND kind = #{kind}</if>
  </select>
</mapper>"#;

        let s_a = crate::parser::ibatis_loader::IbatisStructuredFile {
            path: PathBuf::new(),
            result: parse_mapper_bytes_structured_with_path(xml_a, Some("a.xml")),
            content_hash: String::new(),
        };
        let s_b = crate::parser::ibatis_loader::IbatisStructuredFile {
            path: PathBuf::new(),
            result: parse_mapper_bytes_structured_with_path(xml_b, Some("b.xml")),
            content_hash: String::new(),
        };

        let mut mapper_index = HashMap::new();
        mapper_index.insert(
            "com.demo.MapperA.findA".to_string(),
            petgraph::graph::NodeIndex::new(0),
        );
        mapper_index.insert(
            "com.demo.MapperB.findB".to_string(),
            petgraph::graph::NodeIndex::new(1),
        );

        let mut incremental = HashMap::new();
        GraphBuilder::append_ibatis_structured_variants(
            std::slice::from_ref(&s_a),
            &mapper_index,
            &mut incremental,
        );
        GraphBuilder::append_ibatis_structured_variants(
            std::slice::from_ref(&s_b),
            &mapper_index,
            &mut incremental,
        );

        let mut combined = HashMap::new();
        GraphBuilder::append_ibatis_structured_variants(&[s_a, s_b], &mapper_index, &mut combined);
        assert_eq!(incremental, combined);
        assert!(incremental["com.demo.MapperA.findA"].len() >= 2);
        assert!(incremental["com.demo.MapperB.findB"].len() >= 2);
    }

    #[cfg(feature = "jsp")]
    #[test]
    fn should_bridge_jsp_to_java_methods_per_chunk_via_bridge_index() {
        use crate::graph::builder::{GraphBuildContext, JspJavaBridgeIndex};
        use crate::parser::jsp_loader::load_jsp_string;
        use ogsql_parser::java::JavaExtractConfig;

        let mut ctx = GraphBuildContext::new();
        let java_file = PathBuf::from("src/OrderDao.java");
        let class_idx = ctx.graph.add_node(Node::JavaClass {
            fqn: "com.demo.OrderDao".to_string(),
            name: "OrderDao".to_string(),
            package: Some("com.demo".to_string()),
            file: java_file.clone(),
            line: 1,
        });
        let method_idx = ctx.graph.add_node(Node::JavaMethod {
            fqn: "com.demo.OrderDao.loadById".to_string(),
            class_fqn: "com.demo.OrderDao".to_string(),
            name: "loadById".to_string(),
            signature: "loadById(int)".to_string(),
            file: java_file,
            line: 5,
        });

        let mut simple_to_fqn = HashMap::new();
        simple_to_fqn.insert("OrderDao".to_string(), "com.demo.OrderDao".to_string());

        let config = JavaExtractConfig {
            extra_sql_methods: vec![],
            extra_sql_var_patterns: vec![],
        };
        let chunk_1 = vec![load_jsp_string(
            "<% OrderDao.loadById(1); %>".to_string(),
            std::path::Path::new("/web/list.jsp"),
            &config,
        )];
        let chunk_2 = vec![load_jsp_string(
            "<% OrderDao dao = new OrderDao(); %>".to_string(),
            std::path::Path::new("/web/create.jsp"),
            &config,
        )];

        let bridge = JspJavaBridgeIndex::from_graph(&ctx.graph);
        let pages_1 = GraphBuilder::add_jsp_nodes_from_parsed(&chunk_1, &mut ctx);
        bridge.bridge_chunk(&mut ctx.graph, &chunk_1, &pages_1, &simple_to_fqn);
        let pages_2 = GraphBuilder::add_jsp_nodes_from_parsed(&chunk_2, &mut ctx);
        bridge.bridge_chunk(&mut ctx.graph, &chunk_2, &pages_2, &simple_to_fqn);

        assert!(
            ctx.graph
                .edges_connecting(pages_1[0], method_idx)
                .any(|e| matches!(e.weight(), Edge::CallsJava { .. })),
            "chunk 1 JSP static call must bridge to JavaMethod"
        );
        assert!(
            ctx.graph
                .edges_connecting(pages_2[0], class_idx)
                .any(|e| matches!(e.weight(), Edge::CallsJava { .. })),
            "chunk 2 JSP constructor call must bridge to JavaClass"
        );
    }

    #[test]
    fn should_seed_context_from_existing_graph_and_restore_boundary_edges() {
        use crate::graph::builder::GraphBuildContext;
        use crate::graph::key::NodeKey;
        use crate::graph::store::StashedBoundaryEdge;
        use crate::graph::{
            AccessMode, CallScope, CodeGraph, DataFlowKind, RoutineId, RoutineKind, SourceLocation,
        };
        use petgraph::visit::EdgeRef;
        use std::collections::HashSet;

        let b_file = std::sync::Arc::new(PathBuf::from("b.sql"));
        let a_file = std::sync::Arc::new(PathBuf::from("a.sql"));
        let loc_b = SourceLocation {
            file: b_file.clone(),
            line: 10,
        };
        let loc_a = SourceLocation {
            file: a_file.clone(),
            line: 1,
        };

        // Surviving graph contains proc_b (from unchanged b.sql) and re-parsed proc_a (from a.sql).
        let mut graph = CodeGraph::new();
        let proc_b_node = Node::Procedure {
            id: RoutineId {
                schema: Some("s".to_string()),
                package: None,
                name: "proc_b".to_string(),
                kind: RoutineKind::Procedure,
            },
            location: loc_b.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        };
        let proc_a_node = Node::Procedure {
            id: RoutineId {
                schema: Some("s".to_string()),
                package: None,
                name: "proc_a".to_string(),
                kind: RoutineKind::Procedure,
            },
            location: loc_a.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        };
        let pkg_node = Node::Package {
            schema: Some("s".to_string()),
            name: "pkg_keep".to_string(),
            location: loc_b.clone(),
        };
        let seq_keep = Node::Sequence {
            schema: Some("s".to_string()),
            name: "seq_keep".to_string(),
            explicit: true,
            location: Some(loc_b.clone()),
        };

        let proc_b_idx = graph.add_node(proc_b_node.clone());
        let proc_a_idx = graph.add_node(proc_a_node.clone());
        let _pkg_idx = graph.add_node(pkg_node);
        let _seq_idx = graph.add_node(seq_keep);

        let mut ctx = GraphBuildContext::from_existing(graph, HashMap::new(), HashMap::new());
        assert!(ctx.proc_index.contains_key(&RoutineId {
            schema: Some("s".to_string()),
            package: None,
            name: "proc_b".to_string(),
            kind: RoutineKind::Procedure,
        }));
        assert!(ctx.package_index.contains_key("s.pkg_keep"));
        assert!(ctx.sequence_index.contains_key("s.seq_keep"));

        let deleted_proc = Node::Procedure {
            id: RoutineId {
                schema: Some("s".to_string()),
                package: None,
                name: "proc_deleted".to_string(),
                kind: RoutineKind::Procedure,
            },
            location: loc_a.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        };
        let deleted_table = Node::Table {
            schema: Some("s".to_string()),
            name: "tbl_deleted".to_string(),
            explicit: true,
            system: false,
            location: Some(loc_a.clone()),
            columns: Box::new(vec![]),
            partition_by: None,
            distribute_by: None,
            tablespace: None,
            temporary: false,
            unlogged: false,
            ddl_source: None,
        };
        let deleted_seq = Node::Sequence {
            schema: Some("s".to_string()),
            name: "seq_deleted".to_string(),
            explicit: true,
            location: Some(loc_a.clone()),
        };

        let src_key = NodeKey::from_node(&proc_b_node);
        let stashed = vec![
            // Target still exists -> reattach directly.
            StashedBoundaryEdge {
                src_key: src_key.clone(),
                dst_key: NodeKey::from_node(&proc_a_node),
                dst_node: proc_a_node,
                edge: Edge::DirectCall {
                    scope: CallScope::External,
                    location: loc_b.clone(),
                },
            },
            // Target routine deleted -> fallback to Unresolved.
            StashedBoundaryEdge {
                src_key: src_key.clone(),
                dst_key: NodeKey::from_node(&deleted_proc),
                dst_node: deleted_proc,
                edge: Edge::DirectCall {
                    scope: CallScope::External,
                    location: loc_b.clone(),
                },
            },
            // Target explicit table deleted -> demote to implicit Table.
            StashedBoundaryEdge {
                src_key: src_key.clone(),
                dst_key: NodeKey::from_node(&deleted_table),
                dst_node: deleted_table,
                edge: Edge::TableAccess {
                    flow_kind: DataFlowKind::DmlAccess,
                    modes: AccessMode::Read,
                    write_kinds: HashSet::new(),
                    location: loc_b.clone(),
                    column_analysis: crate::graph::ColumnDataSlot::Empty,
                },
            },
            // Target explicit sequence deleted -> demote to implicit Sequence.
            StashedBoundaryEdge {
                src_key,
                dst_key: NodeKey::from_node(&deleted_seq),
                dst_node: deleted_seq,
                edge: Edge::UsesSequence {
                    location: loc_b.clone(),
                },
            },
        ];

        GraphBuilder::restore_stashed_boundary_edges(&mut ctx, stashed);

        // 1. DirectCall to recreated proc_a reattached.
        assert!(ctx
            .graph
            .edges_connecting(proc_b_idx, proc_a_idx)
            .any(|e| matches!(e.weight(), Edge::DirectCall { .. })));

        // 2. DirectCall to deleted proc_deleted became Unresolved.
        let has_unresolved = ctx
            .graph
            .edges_directed(proc_b_idx, petgraph::Direction::Outgoing)
            .any(|e| matches!(&ctx.graph[e.target()], Node::Unresolved { raw_expr, .. } if raw_expr.as_str() == "s.proc_deleted"));
        assert!(
            has_unresolved,
            "deleted callee must fall back to Unresolved"
        );

        // 3. TableAccess to deleted explicit table demoted to implicit Table.
        let has_implicit_tbl = ctx
            .graph
            .edges_directed(proc_b_idx, petgraph::Direction::Outgoing)
            .any(|e| matches!(&ctx.graph[e.target()], Node::Table { name, explicit: false, location: None, .. } if name == "tbl_deleted"));
        assert!(
            has_implicit_tbl,
            "deleted explicit table must demote to implicit"
        );

        // 4. UsesSequence to deleted explicit sequence demoted to implicit Sequence.
        let has_implicit_seq = ctx
            .graph
            .edges_directed(proc_b_idx, petgraph::Direction::Outgoing)
            .any(|e| matches!(&ctx.graph[e.target()], Node::Sequence { name, explicit: false, location: None, .. } if name == "seq_deleted"));
        assert!(
            has_implicit_seq,
            "deleted explicit sequence must demote to implicit"
        );
    }

    /// Review note 3 (T5) teeth: the `spill_column_analysis` convertibility predicate must
    /// mirror `flush_records`' `Inline` branch exactly — a pre-#147 `TableAccess` with
    /// `read_tables: None` stays `Inline`, a carrier converts to a full-analysis record with
    /// `read_tables` cleared, and `DependsOn` always converts to a bare-mappings record.
    /// Widening the gate to "always" (or flipping the two arms) turns this test red.
    #[test]
    fn should_spill_only_convertible_slots_into_build_spill() {
        use crate::graph::sidecar::RecordKind;
        use crate::graph::{AccessMode, ColumnDataSlot, DataFlowKind, SourceLocation};
        use crate::parser::{ColumnAnalysis, ColumnMapping, MappingKind};
        use bincode::Options;

        let dir = tempfile::TempDir::new().unwrap();
        let mut ctx = crate::graph::builder::GraphBuildContext::new();
        GraphBuilder::enable_build_spill(&mut ctx, &dir.path().join("store.bincode")).unwrap();

        let file = std::sync::Arc::new(PathBuf::from("t.sql"));
        let unresolved = |name: &str| Node::Unresolved {
            raw_expr: Box::new(name.to_string()),
            context: Box::new("test".to_string()),
        };
        let proc = ctx.graph.add_node(unresolved("p"));
        let tbl = ctx.graph.add_node(unresolved("t"));
        let loc = |line: usize| SourceLocation {
            file: file.clone(),
            line,
        };
        let mapping = |col: &str| ColumnMapping {
            target_table: Some("t".to_string()),
            target_column: col.to_string(),
            sources: vec![],
            kind: MappingKind::Direct,
            expression: None,
            position: Some(0),
        };

        // Edge 0: pre-#147 TableAccess (`read_tables: None`) — not spillable.
        ctx.graph.add_edge(
            proc,
            tbl,
            Edge::TableAccess {
                modes: AccessMode::Read,
                write_kinds: Default::default(),
                flow_kind: DataFlowKind::DmlAccess,
                location: loc(1),
                column_analysis: ColumnDataSlot::Inline(Box::new(ColumnAnalysis {
                    column_mappings: vec![mapping("a")],
                    read_tables: None,
                    ..ColumnAnalysis::default()
                })),
            },
        );
        // Edge 1: carrier TableAccess — converts, slot keeps the inline read set.
        ctx.graph.add_edge(
            proc,
            tbl,
            Edge::TableAccess {
                modes: AccessMode::Write,
                write_kinds: Default::default(),
                flow_kind: DataFlowKind::DmlAccess,
                location: loc(2),
                column_analysis: ColumnDataSlot::Inline(Box::new(ColumnAnalysis {
                    column_mappings: vec![mapping("b")],
                    read_tables: Some(vec!["s".to_string()]),
                    ..ColumnAnalysis::default()
                })),
            },
        );
        // Edge 2: DependsOn — always converts, even with `read_tables: None`.
        ctx.graph.add_edge(
            proc,
            tbl,
            Edge::DependsOn {
                location: loc(3),
                column_analysis: ColumnDataSlot::Inline(Box::new(ColumnAnalysis {
                    column_mappings: vec![mapping("c")],
                    read_tables: None,
                    ..ColumnAnalysis::default()
                })),
            },
        );

        GraphBuilder::spill_column_analysis(&mut ctx).unwrap();
        let spill = ctx.build_spill.clone().unwrap();
        assert_eq!(
            spill.record_count(),
            2,
            "exactly the carrier TableAccess and the DependsOn append records"
        );

        let slot_of = |i: usize| match &ctx.graph[petgraph::graph::EdgeIndex::new(i)] {
            Edge::TableAccess {
                column_analysis, ..
            }
            | Edge::DependsOn {
                column_analysis, ..
            } => column_analysis,
            other => panic!("unexpected edge kind {other:?}"),
        };
        assert!(
            matches!(slot_of(0), ColumnDataSlot::Inline(a) if a.read_tables.is_none()),
            "non-carrier TableAccess must stay Inline across the spill pass"
        );
        let ColumnDataSlot::Stored {
            sidecar,
            read_tables,
            ..
        } = slot_of(1)
        else {
            panic!("carrier TableAccess must convert to Stored")
        };
        assert_eq!(
            read_tables.iter().map(|t| t.as_ref()).collect::<Vec<_>>(),
            vec!["s"],
            "the slot keeps the inline read set for the graft"
        );
        let (kind, payload) = spill.read_raw(sidecar).unwrap();
        assert_ne!(
            kind,
            RecordKind::ColumnMappings,
            "tag-10 records store the full analysis"
        );
        let stored_ca: ColumnAnalysis = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .with_limit(payload.len() as u64)
            .deserialize(&payload)
            .unwrap();
        assert!(
            stored_ca.read_tables.is_none(),
            "canonical TableAccess payload clears read_tables"
        );

        let ColumnDataSlot::Stored { sidecar, .. } = slot_of(2) else {
            panic!("DependsOn must always convert to Stored")
        };
        let (kind, payload) = spill.read_raw(sidecar).unwrap();
        assert_eq!(kind, RecordKind::ColumnMappings);
        let maps: Vec<ColumnMapping> = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .with_limit(payload.len() as u64)
            .deserialize(&payload)
            .unwrap();
        assert_eq!(maps, vec![mapping("c")]);
    }

    /// 4c-3b (L1): routine bodies mirror the 4c-2 column-analysis spill — each chunk
    /// pass moves non-empty `Inline` bodies into the build-spill container as
    /// tag-carrying `Stored` refs, in node order and with exactly the same payload
    /// framing as the `Inline` branch of `GraphStore::flush_records`, so the save-time
    /// repack is byte-equivalent. Empty bodies stay `Inline` (they were never
    /// externalized); the cursor converts freshly appended nodes on the next pass and
    /// re-runs convert nothing; without `enable_build_spill` the pass is a no-op.
    #[test]
    fn should_spill_inline_routine_bodies_into_build_spill() {
        use crate::graph::sidecar::{BuildColumnSpill, RecordKind};
        use crate::graph::{
            BodySqlSlot, Node, ProcedureBodySql, RoutineId, RoutineKind, SourceLocation,
        };
        use bincode::Options;

        let dir = tempfile::TempDir::new().unwrap();
        let mut ctx = crate::graph::builder::GraphBuildContext::new();
        GraphBuilder::enable_build_spill(&mut ctx, &dir.path().join("store.bincode")).unwrap();

        let file = std::sync::Arc::new(PathBuf::from("t.sql"));
        let frag = |text: &str, line: usize| ProcedureBodySql {
            sql_text: text.to_string(),
            kind: "INSERT".to_string(),
            line: Some(line),
        };
        let loc = SourceLocation {
            file: file.clone(),
            line: 1,
        };
        let id = |name: &str, kind| RoutineId {
            schema: Some("app".to_string()),
            package: None,
            name: name.to_string(),
            kind,
        };
        let bodies = || {
            vec![
                frag("insert into app.a select * from app.b", 2),
                frag("commit", 9),
            ]
        };
        ctx.graph.add_node(Node::Procedure {
            id: id("p_etl", RoutineKind::Procedure),
            location: loc.clone(),
            partial: false,
            body_sql: BodySqlSlot::Inline(bodies()),
        });
        ctx.graph.add_node(Node::Function {
            id: id("f_cnt", RoutineKind::Function),
            location: loc.clone(),
            partial: false,
            body_sql: BodySqlSlot::Inline(vec![frag("select count(*) from app.b", 3)]),
        });
        ctx.graph.add_node(Node::Procedure {
            id: id("p_empty", RoutineKind::Procedure),
            location: loc.clone(),
            partial: false,
            body_sql: BodySqlSlot::Inline(Vec::new()),
        });
        ctx.graph.add_node(Node::Unresolved {
            raw_expr: Box::new("dyn_call".to_string()),
            context: Box::new("test".to_string()),
        });

        GraphBuilder::spill_body_sql(&mut ctx).unwrap();
        let spill = ctx.build_spill.clone().unwrap();
        assert_eq!(
            spill.record_count(),
            2,
            "the two non-empty bodies append exactly one record each"
        );

        fn body_slot(graph: &crate::graph::CodeGraph, i: usize) -> &BodySqlSlot {
            match &graph[petgraph::graph::NodeIndex::new(i)] {
                Node::Procedure { body_sql, .. } | Node::Function { body_sql, .. } => body_sql,
                other => panic!("unexpected node {other:?}"),
            }
        }
        let BodySqlSlot::Stored {
            sidecar,
            fragment_count,
            total_bytes,
        } = body_slot(&ctx.graph, 0)
        else {
            panic!("non-empty body must convert to Stored")
        };
        assert!(
            BuildColumnSpill::owns(sidecar),
            "build-time body refs carry the spill tag"
        );
        assert_eq!(*fragment_count, 2);
        assert_eq!(
            *total_bytes as usize,
            bodies().iter().map(|f| f.sql_text.len()).sum::<usize>(),
            "total_bytes is the sql_text byte sum, as flush_records computes it"
        );
        let first_offset = sidecar.offset;
        let (kind, payload) = spill.read_raw(sidecar).unwrap();
        assert_eq!(kind, RecordKind::BodySql);
        let back: Vec<ProcedureBodySql> = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .with_limit(payload.len() as u64)
            .deserialize(&payload)
            .unwrap();
        assert_eq!(back, bodies(), "the spilled payload round-trips exactly");
        assert!(
            matches!(
                body_slot(&ctx.graph, 1),
                BodySqlSlot::Stored {
                    fragment_count: 1,
                    ..
                }
            ),
            "the function body converts too"
        );
        assert!(
            matches!(body_slot(&ctx.graph, 2), BodySqlSlot::Inline(f) if f.is_empty()),
            "empty bodies must stay Inline (flush_records never externalizes them)"
        );

        // Cursor semantics: appended nodes convert on the next pass, converted ones
        // and untouched nodes do not move again, re-runs are no-ops.
        ctx.graph.add_node(Node::Procedure {
            id: id("p_late", RoutineKind::Procedure),
            location: loc.clone(),
            partial: false,
            body_sql: BodySqlSlot::Inline(vec![frag("update app.a set x = 1", 1)]),
        });
        GraphBuilder::spill_body_sql(&mut ctx).unwrap();
        assert_eq!(
            spill.record_count(),
            3,
            "only the appended node converts on the next pass"
        );
        let BodySqlSlot::Stored { sidecar, .. } = body_slot(&ctx.graph, 0) else {
            panic!("converted slot must not churn")
        };
        assert_eq!(sidecar.offset, first_offset, "cursor skips converted nodes");
        assert!(matches!(
            body_slot(&ctx.graph, 4),
            BodySqlSlot::Stored { .. }
        ));
        GraphBuilder::spill_body_sql(&mut ctx).unwrap();
        assert_eq!(
            spill.record_count(),
            3,
            "a re-run with no new nodes is a no-op"
        );

        // No spill container enabled → pure no-op (one-shot build() shape).
        let mut plain = crate::graph::builder::GraphBuildContext::new();
        plain.graph.add_node(Node::Procedure {
            id: id("p_plain", RoutineKind::Procedure),
            location: loc,
            partial: false,
            body_sql: BodySqlSlot::Inline(bodies()),
        });
        GraphBuilder::spill_body_sql(&mut plain).unwrap();
        assert!(
            matches!(
                &plain.graph[petgraph::graph::NodeIndex::new(0)],
                Node::Procedure {
                    body_sql: BodySqlSlot::Inline(_),
                    ..
                }
            ),
            "without enable_build_spill the bodies stay resident"
        );
    }

    /// Review note 2 (T2) teeth: the "serialize failed → hydrate a clone" branch of
    /// `drop_identical_duplicate_edges` is the dedup path for spilled builds. Two
    /// byte-identical `DependsOn` edges with `Stored` slots must collapse to one — exactly
    /// the decision the all-`Inline` twin makes — while a same-group pair with distinct
    /// payloads must survive in both. Corpus-level duplicate construction is impossible
    /// (extractor `add_access` dedups by `(schema, name)`), so the pairs are synthesized.
    #[test]
    fn should_dedup_identical_stored_edges_via_hydration_in_drop_pass() {
        use crate::graph::sidecar::SidecarRef;
        use crate::graph::{CodeGraph, ColumnDataSlot, SourceLocation};
        use crate::parser::{ColumnAnalysis, ColumnMapping, MappingKind};

        let mapping = |col: &str| ColumnMapping {
            target_table: None,
            target_column: col.to_string(),
            sources: vec![],
            kind: MappingKind::Direct,
            expression: None,
            position: Some(0),
        };
        let dup = || ColumnAnalysis {
            column_mappings: vec![mapping("d")],
            ..ColumnAnalysis::default()
        };
        let diff_x = || ColumnAnalysis {
            column_mappings: vec![mapping("x")],
            ..ColumnAnalysis::default()
        };
        let diff_y = || ColumnAnalysis {
            column_mappings: vec![mapping("y")],
            ..ColumnAnalysis::default()
        };

        // offset -> canonical bare payload, mirroring `slot_hydrator` for tag 11.
        let mut map: HashMap<u64, ColumnAnalysis> = HashMap::new();
        let mut build = |stored: bool| -> CodeGraph {
            let file = std::sync::Arc::new(PathBuf::from("v.sql"));
            let mut graph = CodeGraph::new();
            let proc = graph.add_node(Node::Unresolved {
                raw_expr: Box::new("v".to_string()),
                context: Box::new("test".to_string()),
            });
            let t1 = graph.add_node(Node::Unresolved {
                raw_expr: Box::new("t1".to_string()),
                context: Box::new("test".to_string()),
            });
            let t2 = graph.add_node(Node::Unresolved {
                raw_expr: Box::new("t2".to_string()),
                context: Box::new("test".to_string()),
            });
            // (line, dst, analysis, spill offset or None)
            let edges = [
                (7usize, t1, dup(), 100u64),
                (7, t1, dup(), 101),
                (9, t2, diff_x(), 200),
                (9, t2, diff_y(), 201),
            ];
            for (line, dst, ca, offset) in edges {
                let slot = if stored {
                    map.insert(
                        offset,
                        ColumnAnalysis {
                            column_mappings: ca.column_mappings.clone(),
                            ..ColumnAnalysis::default()
                        },
                    );
                    ColumnDataSlot::stored_from_inline(SidecarRef { offset, len: 1 }, &ca, 11)
                } else {
                    ColumnDataSlot::Inline(Box::new(ca))
                };
                graph.add_edge(
                    proc,
                    dst,
                    Edge::DependsOn {
                        location: SourceLocation {
                            file: file.clone(),
                            line,
                        },
                        column_analysis: slot,
                    },
                );
            }
            graph
        };

        let mut g_inline = build(false);
        let mut g_stored = build(true);
        let provider = |slot: &ColumnDataSlot| -> Option<ColumnAnalysis> {
            let ColumnDataSlot::Stored {
                sidecar,
                read_tables,
                ..
            } = slot
            else {
                return None;
            };
            let mut ca = map.get(&sidecar.offset)?.clone();
            ca.read_tables = Some(read_tables.iter().map(|t| t.to_string()).collect());
            Some(ca)
        };
        GraphBuilder::drop_identical_duplicate_edges(&mut g_inline, &provider);
        GraphBuilder::drop_identical_duplicate_edges(&mut g_stored, &provider);

        let count_to = |g: &CodeGraph, dst: petgraph::graph::NodeIndex| -> usize {
            g.edge_indices()
                .filter(|&e| g.edge_endpoints(e).unwrap().1 == dst)
                .count()
        };
        let (dup_idx, diff_idx) = {
            let dup = g_inline
                .node_indices()
                .find(|&i| matches!(&g_inline[i], Node::Unresolved { raw_expr, .. } if &**raw_expr == "t1"))
                .unwrap();
            let diff = g_inline
                .node_indices()
                .find(|&i| matches!(&g_inline[i], Node::Unresolved { raw_expr, .. } if &**raw_expr == "t2"))
                .unwrap();
            (dup, diff)
        };
        assert_eq!(
            count_to(&g_inline, dup_idx),
            1,
            "inline twin: identical DependsOn pair collapses"
        );
        assert_eq!(
            count_to(&g_inline, diff_idx),
            2,
            "inline twin: distinct payloads survive"
        );
        assert_eq!(
            count_to(&g_stored, dup_idx),
            1,
            "spilled build: identical Stored pair must collapse via the hydrate branch"
        );
        assert_eq!(
            count_to(&g_stored, diff_idx),
            2,
            "spilled build: distinct Stored payloads must survive"
        );
    }
    // ── 5a-3: map vs run resolve backends ─────────────────────────────

    fn bk_proc(
        graph: &mut crate::graph::CodeGraph,
        schema: Option<&str>,
        package: Option<&str>,
        name: &str,
    ) -> petgraph::graph::NodeIndex {
        graph.add_node(Node::Procedure {
            id: crate::graph::RoutineId {
                schema: schema.map(|s| s.to_string()),
                package: package.map(|s| s.to_string()),
                name: name.to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: crate::graph::SourceLocation {
                file: std::sync::Arc::new(PathBuf::from("bk.sql")),
                line: 1,
            },
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        })
    }

    fn bk_unresolved(graph: &mut crate::graph::CodeGraph, raw: &str) -> petgraph::graph::NodeIndex {
        graph.add_node(Node::Unresolved {
            raw_expr: Box::new(raw.to_string()),
            context: Box::new("bk".to_string()),
        })
    }

    fn bk_call(
        graph: &mut crate::graph::CodeGraph,
        caller: petgraph::graph::NodeIndex,
        target: petgraph::graph::NodeIndex,
    ) {
        graph.add_edge(
            caller,
            target,
            Edge::DirectCall {
                scope: crate::graph::CallScope::External,
                location: crate::graph::SourceLocation {
                    file: std::sync::Arc::new(PathBuf::from("bk.sql")),
                    line: 2,
                },
            },
        );
    }

    fn bk_graph() -> crate::graph::CodeGraph {
        let mut g = crate::graph::CodeGraph::new();
        let p1a = bk_proc(&mut g, Some("app"), None, "p1");
        let _p1b = bk_proc(&mut g, Some("other"), None, "p1");
        let _sp = bk_proc(&mut g, Some("s"), Some("pkg"), "sp");
        let _x = bk_proc(&mut g, Some("s2"), None, "x");
        let _dup1 = bk_proc(&mut g, Some("app"), None, "dup");
        let _dup2 = bk_proc(&mut g, Some("app"), None, "dup");
        let caller = bk_proc(&mut g, Some("app"), None, "main");
        let _u1 = bk_unresolved(&mut g, "app.p1");
        let _u2 = bk_unresolved(&mut g, "pkg.sp");
        let _u3 = bk_unresolved(&mut g, "dup");
        let _u4 = bk_unresolved(&mut g, "x");
        let _u5 = bk_unresolved(&mut g, "s3.sp2");
        let _u6 = bk_unresolved(&mut g, "SELF.foo");
        // S6: schema-None candidate preferred; S7: ambiguous first candidate.
        let _p3_none = bk_proc(&mut g, None, None, "p3");
        let _p3_other = bk_proc(&mut g, Some("other"), None, "p3");
        let _p4a = bk_proc(&mut g, Some("aa"), None, "p4");
        let _p4b = bk_proc(&mut g, Some("bb"), None, "p4");
        // S5 with a non-first winner: the caller-schema match is the LATER
        // candidate, so dropping schema payloads (or mis-schemaring) cannot
        // hide behind the S6/S7 first-candidate fallback (T4 mutation tooth).
        let _pk1 = bk_proc(&mut g, Some("s2"), None, "pk");
        let _pk2 = bk_proc(&mut g, Some("app"), None, "pk");
        let _u7 = bk_unresolved(&mut g, "p3");
        let _u8 = bk_unresolved(&mut g, "p4");
        let _u9 = bk_unresolved(&mut g, "pk");
        for u in [_u1, _u2, _u3, _u4, _u5, _u6, _u7, _u8, _u9] {
            bk_call(&mut g, caller, u);
        }
        let _ = p1a;
        g
    }

    fn bk_signature(g: &crate::graph::CodeGraph) -> Vec<(String, Vec<(u32, u32, Vec<u8>)>)> {
        use petgraph::visit::EdgeRef;
        let mut out = Vec::new();
        for idx in g.node_indices() {
            let mut edges = Vec::new();
            for e in g.edges_directed(idx, petgraph::Direction::Outgoing) {
                edges.push((
                    idx.index() as u32,
                    e.target().index() as u32,
                    bincode::serialize(e.weight()).unwrap(),
                ));
            }
            edges.sort();
            out.push((NodeKey::from_node(&g[idx]).to_string(), edges));
        }
        out
    }

    #[test]
    fn should_resolve_identically_through_map_and_run_backends() {
        let dir = tempfile::TempDir::new().unwrap();
        let base = dir.path().join("bk.crun");
        let mut g_maps = bk_graph();
        let mut g_runs = g_maps.clone();
        GraphBuilder::resolve_unresolved_nodes(&mut g_maps);
        let stats = GraphBuilder::resolve_unresolved_nodes_runs(&mut g_runs, &base, 2).unwrap();
        assert!(
            stats.records > 0 && stats.spill_runs > 1,
            "cap 2 must spill: {stats:?}"
        );
        assert_eq!(
            bk_signature(&g_maps),
            bk_signature(&g_runs),
            "run-backed resolve must reproduce the map-backed graph exactly"
        );
        // Strategy coverage sanity: survivors and resolutions present.
        assert!(g_maps.node_indices().any(
            |i| matches!(&g_maps[i], Node::Unresolved { raw_expr, .. } if &**raw_expr == "s3.sp2")
        ));
        assert!(!g_maps.node_indices().any(|i| matches!(&g_maps[i], Node::Unresolved { raw_expr, .. } if &**raw_expr == "SELF.foo")), "noise removed");
    }
}
