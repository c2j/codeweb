use axum::{
    extract::{Path, Query, State},
    http::{header, StatusCode},
    middleware,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use petgraph::graph::NodeIndex;
use petgraph::visit::EdgeRef;
use serde_json::Value;
use tower_http::cors::CorsLayer;

use codeweb::graph::key::NodeKey;
use codeweb::graph::node_sub_type_tag;
use codeweb::graph::query::spec::QuerySpec;
use codeweb::graph::store::GraphStore;
use codeweb::graph::traverse::{self, MatchRank, TreeNode};
use codeweb::graph::{CodeGraph, Edge, Node};
use codeweb::sql_match::PreparedQuery;

use super::access_log;
use super::state::AppState;

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/api/v1/stats", get(stats))
        .route("/api/v1/files", get(files))
        .route("/api/v1/nodes", get(nodes))
        .route("/api/v1/nodes/:id", get(node_detail))
        .route("/api/v1/nodes/:id/callers", get(node_callers))
        .route("/api/v1/nodes/:id/callees", get(node_callees))
        .route("/api/v1/nodes/search-sql", get(search_sql))
        .route("/api/v1/trace", get(trace))
        .route("/api/v1/columns", get(columns))
        .route("/api/v1/lineage", get(lineage))
        .route("/api/v1/query", post(execute_query))
        .route("/api/v1/export", get(export))
        .route("/api/v1/graph", get(graph_data))
        .fallback(super::assets::serve_asset)
        .layer(CorsLayer::permissive())
        .layer(middleware::from_fn(access_log::access_log_middleware))
        .with_state(state)
}

async fn stats(State(state): State<AppState>) -> Result<impl IntoResponse, StatusCode> {
    let store = state
        .try_store()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut stats = serde_json::to_value(store.stats()).unwrap_or_else(|_| serde_json::json!({}));
    stats["project_name"] = serde_json::Value::String(state.project_name().to_string());
    Ok(Json(stats))
}

#[derive(serde::Deserialize)]
struct NodesQuery {
    search: Option<String>,
    node_type: Option<String>,
    orphan: Option<bool>,
    low_degree: Option<usize>,
    limit: Option<usize>,
    offset: Option<usize>,
}

async fn nodes(
    State(state): State<AppState>,
    Query(query): Query<NodesQuery>,
) -> Result<impl IntoResponse, StatusCode> {
    let store = state
        .try_store()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let max_degree = if query.orphan == Some(true) {
        Some(0)
    } else {
        query.low_degree
    };

    let type_filter = query.node_type.map(|t| t.to_lowercase());
    let search_lower = query.search.map(|s| s.to_lowercase());

    let summaries = store.node_summaries();

    let mut filtered: Vec<_> = summaries
        .iter()
        .filter(|s| {
            if let Some(ref tf) = type_filter {
                if s.type_tag != *tf {
                    return false;
                }
            }
            if let Some(ref sl) = search_lower {
                if !s.key_lower.contains(sl) {
                    return false;
                }
            }
            true
        })
        .filter(|s| {
            if let Some(max) = max_degree {
                let total = s.in_degree + s.out_degree;
                if total > max {
                    return false;
                }
            }
            true
        })
        .collect();

    if let Some(ref sl) = search_lower {
        filtered.sort_by(|a, b| {
            let rank_a = MatchRank::classify(sl, &a.key_lower);
            let rank_b = MatchRank::classify(sl, &b.key_lower);
            match rank_a.cmp(&rank_b) {
                std::cmp::Ordering::Equal => a.key.cmp(&b.key),
                other => other,
            }
        });
    }

    let total_count = filtered.len();
    let limit_val = query.limit.unwrap_or(100);
    let offset_val = query.offset.unwrap_or(0);

    let result: Vec<Value> = filtered
        .into_iter()
        .skip(offset_val)
        .take(limit_val)
        .map(|s| {
            serde_json::json!({
                "id": s.id,
                "key": &s.key,
                "type": &s.type_tag,
                "in_degree": s.in_degree,
                "out_degree": s.out_degree,
            })
        })
        .collect();

    Ok(Json(serde_json::json!({
        "total": total_count,
        "limit": limit_val,
        "offset": offset_val,
        "nodes": result,
    })))
}

#[derive(serde::Deserialize)]
struct SearchSqlQuery {
    q: String,
    /// Return whole `body_sql` fragments instead of a preview (issue #202 Tier 4).
    #[serde(default)]
    full: Option<bool>,
}

async fn search_sql(
    State(state): State<AppState>,
    Query(query): Query<SearchSqlQuery>,
) -> Result<impl IntoResponse, StatusCode> {
    let store = state
        .try_store()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let graph = store.graph();
    let prepared = PreparedQuery::new(&query.q);
    let results = store.search_by_sql(&query.q);
    let nodes: Vec<Value> = results
        .into_iter()
        .map(|(idx, display_key, score)| {
            let node = &graph[idx];
            let detail = node_sub_type_tag(node);
            let in_deg = graph
                .neighbors_directed(idx, petgraph::Direction::Incoming)
                .count();
            let out_deg = graph
                .neighbors_directed(idx, petgraph::Direction::Outgoing)
                .count();
            // `body_sql` lives in the records container since v18: hydrate the node this
            // result renders and keep the array shape the UI already reads (§4.3-7).
            let (preview, body_sql_error) =
                match store.body_sql_preview(idx, query.full.unwrap_or(false)) {
                    Ok(preview) => (preview, None),
                    Err(err) => (None, Some(err.to_string())),
                };
            let body_sql: Option<Vec<Value>> = preview.as_ref().map(|preview| {
                preview
                    .fragments
                    .iter()
                    .map(|s| {
                        let mut entry = serde_json::json!({
                            "sql": preview.text(s),
                            "kind": s.kind,
                            "matched": prepared.matches(&s.sql_text),
                        });
                        if preview.truncated {
                            entry["sql_bytes"] = serde_json::json!(s.sql_text.len());
                        }
                        entry
                    })
                    .collect()
            });
            serde_json::json!({
                "id": idx.index(),
                "key": display_key,
                "type": detail,
                "score": (score * 100.0).round() / 100.0,
                "in_degree": in_deg,
                "out_degree": out_deg,
                "body_sql": body_sql,
                "body_sql_truncated": preview.as_ref().is_some_and(|p| p.truncated),
                "body_sql_total_bytes": preview.as_ref().map(|p| p.total_bytes),
                "body_sql_error": body_sql_error,
            })
        })
        .collect();
    Ok(Json(serde_json::json!({
        "total": nodes.len(),
        "nodes": nodes,
    })))
}

async fn node_detail(
    State(state): State<AppState>,
    Path(id): Path<usize>,
    Query(query): Query<DetailQuery>,
) -> Result<impl IntoResponse, StatusCode> {
    let store = state
        .try_store()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let graph = store.graph();
    let idx = NodeIndex::new(id);

    if idx.index() >= graph.node_count() {
        return Err(StatusCode::NOT_FOUND);
    }

    let node = &graph[idx];
    let depth = query.depth.unwrap_or(1);
    let in_deg = graph
        .neighbors_directed(idx, petgraph::Direction::Incoming)
        .count();
    let out_deg = graph
        .neighbors_directed(idx, petgraph::Direction::Outgoing)
        .count();

    let callers: Vec<Value> =
        traverse::neighbors_at_depth(graph, idx, petgraph::Direction::Incoming, depth)
            .into_iter()
            .map(|n| {
                let key = NodeKey::from_node(&graph[n]);
                serde_json::json!({
                    "id": n.index(),
                    "key": key.to_string(),
                    "type": node_sub_type_tag(&graph[n]),
                })
            })
            .collect();

    let callees: Vec<Value> =
        traverse::neighbors_at_depth(graph, idx, petgraph::Direction::Outgoing, depth)
            .into_iter()
            .map(|n| {
                let key = NodeKey::from_node(&graph[n]);
                serde_json::json!({
                    "id": n.index(),
                    "key": key.to_string(),
                    "type": node_sub_type_tag(&graph[n]),
                })
            })
            .collect();

    let key = NodeKey::from_node(node);
    let mut properties: Vec<Value> = Vec::new();
    match node {
        Node::MappedStatement {
            namespace,
            statement_id,
            kind,
            xml_file,
            line,
            sql,
            ..
        } => {
            properties.push(serde_json::json!({"label": "namespace", "value": namespace}));
            properties.push(serde_json::json!({"label": "statement_id", "value": statement_id}));
            properties.push(serde_json::json!({"label": "kind", "value": kind}));
            properties
                .push(serde_json::json!({"label": "file", "value": xml_file.to_string_lossy()}));
            properties.push(serde_json::json!({"label": "line", "value": line}));
            if let Some(sql_text) = sql {
                properties.push(serde_json::json!({"label": "sql", "value": sql_text}));
            }
        }
        Node::JavaSql {
            class_name,
            method_name,
            extraction_method,
            java_file,
            line,
            sql,
            ..
        } => {
            properties
                .push(serde_json::json!({"label": "file", "value": java_file.to_string_lossy()}));
            properties.push(serde_json::json!({"label": "line", "value": line}));
            if let Some(c) = class_name {
                properties.push(serde_json::json!({"label": "class", "value": c}));
            }
            if let Some(m) = method_name {
                properties.push(serde_json::json!({"label": "method", "value": m}));
            }
            properties.push(serde_json::json!({"label": "extraction", "value": extraction_method}));
            if let Some(sql_text) = sql {
                properties.push(serde_json::json!({"label": "sql", "value": sql_text}));
            }
        }
        Node::Table {
            schema,
            name,
            location,
            columns,
            tablespace,
            temporary,
            unlogged,
            ddl_source,
            ..
        } => {
            if let Some(s) = schema {
                properties.push(serde_json::json!({"label": "schema", "value": s}));
            }
            properties.push(serde_json::json!({"label": "name", "value": name}));
            if let Some(loc) = location {
                properties.push(
                    serde_json::json!({"label": "file", "value": loc.file.to_string_lossy()}),
                );
                properties.push(serde_json::json!({"label": "line", "value": loc.line}));
            }
            if !columns.is_empty() {
                let col_summary: Vec<Value> = columns.iter().map(|c| {
                    serde_json::json!({"name": c.name, "type": c.data_type, "nullable": c.nullable, "pk": c.is_primary_key, "description": c.comment})
                }).collect();
                properties.push(serde_json::json!({"label": "columns", "value": col_summary}));
            }
            {
                let index_list: Vec<Value> = graph
                    .edges_directed(idx, petgraph::Direction::Incoming)
                    .filter(|e| matches!(e.weight(), Edge::IndexesTable { .. }))
                    .filter_map(|e| {
                        if let Node::Index {
                            name,
                            unique,
                            index_method,
                            columns,
                            constraint,
                            ..
                        } = &graph[e.source()]
                        {
                            Some(serde_json::json!({
                                "name": name,
                                "unique": unique,
                                "method": index_method,
                                "columns": columns,
                                "constraint": constraint.as_ref().map(|c| match c {
                                    codeweb::graph::IndexConstraint::PrimaryKey => "PRIMARY KEY",
                                    codeweb::graph::IndexConstraint::Unique => "UNIQUE",
                                }),
                            }))
                        } else {
                            None
                        }
                    })
                    .collect();
                if !index_list.is_empty() {
                    properties.push(serde_json::json!({"label": "indexes", "value": index_list}));
                }
            }
            if *temporary {
                properties.push(serde_json::json!({"label": "temporary", "value": "true"}));
            }
            if *unlogged {
                properties.push(serde_json::json!({"label": "unlogged", "value": "true"}));
            }
            if let Some(ts) = tablespace {
                properties.push(serde_json::json!({"label": "tablespace", "value": ts}));
            }
            if let Some(ddl) = ddl_source {
                properties.push(serde_json::json!({"label": "ddl", "value": ddl.as_ref()}));
            }
        }
        Node::Procedure {
            id,
            location,
            partial,
            ..
        }
        | Node::Function {
            id,
            location,
            partial,
            ..
        } => {
            properties.push(serde_json::json!({"label": "schema", "value": id.schema}));
            properties.push(serde_json::json!({"label": "package", "value": id.package}));
            properties.push(serde_json::json!({"label": "name", "value": id.name}));
            properties.push(
                serde_json::json!({"label": "file", "value": location.file.to_string_lossy()}),
            );
            properties.push(serde_json::json!({"label": "line", "value": location.line}));
            if *partial {
                properties.push(serde_json::json!({"label": "partial", "value": "true"}));
            }
            // Read only this node's body out of the records container; a body the size
            // of the largest delivery-corpus one (1.3 MB) stays a preview unless asked
            // for whole (§4.3-7).
            let preview = store
                .body_sql_preview(idx, query.full.unwrap_or(false))
                .map_err(|err| {
                    eprintln!("node_detail: {}", err);
                    StatusCode::INTERNAL_SERVER_ERROR
                })?;
            if let Some(preview) = preview.as_ref() {
                let body_sql_list: Vec<Value> = preview
                    .fragments
                    .iter()
                    .map(|s| {
                        let mut entry = serde_json::json!({
                            "sql": preview.text(s),
                            "kind": s.kind,
                        });
                        if preview.truncated {
                            entry["sql_bytes"] = serde_json::json!(s.sql_text.len());
                        }
                        entry
                    })
                    .collect();
                properties.push(serde_json::json!({"label": "body_sql", "value": body_sql_list}));
                if preview.truncated {
                    properties.push(serde_json::json!({
                        "label": "body_sql_truncated",
                        "value": "true",
                    }));
                    properties.push(serde_json::json!({
                        "label": "body_sql_total_bytes",
                        "value": preview.total_bytes,
                    }));
                }
            }
        }
        Node::JavaMethod {
            fqn,
            class_fqn,
            name,
            signature,
            file,
            line,
            ..
        } => {
            properties.push(serde_json::json!({"label": "fqn", "value": fqn}));
            properties.push(serde_json::json!({"label": "class_fqn", "value": class_fqn}));
            properties.push(serde_json::json!({"label": "name", "value": name}));
            properties.push(serde_json::json!({"label": "signature", "value": signature}));
            properties.push(serde_json::json!({"label": "file", "value": file.to_string_lossy()}));
            properties.push(serde_json::json!({"label": "line", "value": line}));
        }
        _ => {}
    }

    let result = serde_json::json!({
        "id": idx.index(),
        "key": key.to_string(),
        "type": node_sub_type_tag(node),
        "in_degree": in_deg,
        "out_degree": out_deg,
        "callers": callers,
        "callees": callees,
        "properties": properties,
    });

    Ok(Json(result))
}

#[derive(serde::Deserialize)]
struct TraceQuery {
    from: String,
    depth: Option<usize>,
    max_nodes: Option<usize>,
}

#[derive(serde::Deserialize)]
struct DetailQuery {
    depth: Option<usize>,
    /// Return whole `body_sql` fragments instead of a preview (issue #202 Tier 4).
    #[serde(default)]
    full: Option<bool>,
}

async fn trace(
    State(state): State<AppState>,
    Query(query): Query<TraceQuery>,
) -> Result<impl IntoResponse, StatusCode> {
    let store = state
        .try_store()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let matches = store.search_nodes(&query.from);
    let graph = store.graph();

    if matches.is_empty() {
        return Err(StatusCode::NOT_FOUND);
    }

    let (start_idx, _) = &matches[0];
    let depth = query.depth.unwrap_or(2).min(10);
    let max_nodes = query.max_nodes.unwrap_or(500);
    let (chain, visited) = traverse::trace_chain(graph, *start_idx, depth, max_nodes, false);

    let target_key = NodeKey::from_node(&graph[chain.target]);
    let result = serde_json::json!({
        "target": {
            "id": chain.target.index(),
            "key": target_key.to_string(),
            "type": node_sub_type_tag(&graph[chain.target]),
        },
        "callers": tree_nodes_to_json(&chain.callers, graph),
        "callees": tree_nodes_to_json(&chain.callees, graph),
        "caller_count": chain.callers.len(),
        "callee_count": chain.callees.len(),
        "truncated": visited >= max_nodes,
    });

    Ok(Json(result))
}

/// Resolve `name` (substring match, same as `trace`/CLI `columns`/`lineage`) to a single
/// node — shared by the `columns` and `lineage` handlers.
enum ResolveNodeError {
    Empty,
    Ambiguous(usize),
}

fn resolve_node(
    store: &GraphStore,
    name: &str,
    fail_on_multiple: bool,
) -> Result<NodeIndex, ResolveNodeError> {
    match store.resolve_single_node(
        name,
        codeweb::graph::search::MatchMode::Substring,
        false,
        fail_on_multiple,
    ) {
        codeweb::graph::search::ResolveResult::Single(idx, _) => Ok(idx),
        codeweb::graph::search::ResolveResult::Empty => Err(ResolveNodeError::Empty),
        codeweb::graph::search::ResolveResult::Ambiguous => Err(ResolveNodeError::Ambiguous(
            store
                .search_nodes_with_mode(name, codeweb::graph::search::MatchMode::Substring)
                .len(),
        )),
        codeweb::graph::search::ResolveResult::Multiple(_) => unreachable!("all_matches is false"),
    }
}

fn resolve_http_error(name: &str, error: ResolveNodeError) -> (StatusCode, String) {
    match error {
        ResolveNodeError::Empty => (
            StatusCode::NOT_FOUND,
            format!("No nodes matching '{}'", name),
        ),
        ResolveNodeError::Ambiguous(count) => (
            StatusCode::BAD_REQUEST,
            format!("Ambiguous match: {} candidates for '{}'", count, name),
        ),
    }
}

#[derive(serde::Deserialize)]
struct ColumnsQuery {
    procedure: Option<String>,
    package: Option<String>,
    table: Option<String>,
}

async fn columns(
    State(state): State<AppState>,
    Query(query): Query<ColumnsQuery>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    if query.procedure.is_some() == query.package.is_some() {
        return Err((
            StatusCode::BAD_REQUEST,
            "exactly one of 'procedure' or 'package' query parameters is required".to_string(),
        ));
    }

    let store = state
        .try_store()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let graph = store.graph();
    let table_filter = query.table.as_deref();

    let result = if let Some(name) = &query.procedure {
        let idx =
            resolve_node(&store, name, true).map_err(|error| resolve_http_error(name, error))?;
        if !matches!(&graph[idx], Node::Procedure { .. } | Node::Function { .. }) {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("'{}' is not a procedure or function", name),
            ));
        }
        codeweb::graph::columns::column_analysis_of_routine(&store, idx, table_filter)
    } else {
        let name = query.package.as_ref().expect("checked exactly-one above");
        let idx =
            resolve_node(&store, name, true).map_err(|error| resolve_http_error(name, error))?;
        if !matches!(&graph[idx], Node::Package { .. }) {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("'{}' is not a package", name),
            ));
        }
        codeweb::graph::columns::column_analysis_of_package(&store, idx, table_filter)
    };

    match result {
        Some(analysis) => Ok(Json(analysis)),
        None => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed to aggregate column analysis".to_string(),
        )),
    }
}

#[derive(serde::Deserialize)]
struct LineageQuery {
    target: String,
    direction: Option<String>,
    depth: Option<usize>,
}

async fn lineage(
    State(state): State<AppState>,
    Query(query): Query<LineageQuery>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    let store = state
        .try_store()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let graph = store.graph();
    let depth = query.depth.unwrap_or(5);
    let direction = query.direction.as_deref().unwrap_or("both");

    let dir_spec = match direction.to_lowercase().as_str() {
        "upstream" => Some(codeweb::graph::lineage::LineageDirection::Upstream),
        "downstream" => Some(codeweb::graph::lineage::LineageDirection::Downstream),
        "both" => None,
        _ => {
            return Err((
                StatusCode::BAD_REQUEST,
                format!(
                    "Unknown direction: {}. Use 'upstream', 'downstream' or 'both'",
                    direction
                ),
            ));
        }
    };

    let parsed = codeweb::graph::lineage::parse_lineage_target(graph, &query.target)
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;

    match parsed {
        codeweb::graph::lineage::ParsedLineageTarget::Column(table, column) => {
            let render = |dir: codeweb::graph::lineage::LineageDirection| {
                let node =
                    codeweb::graph::lineage::lineage_column(&store, &table, &column, dir, depth);
                codeweb::graph::lineage::format_column_lineage_json(&node, graph)
            };
            let json = match dir_spec {
                Some(dir) => render(dir),
                None => serde_json::json!({
                    "upstream": render(codeweb::graph::lineage::LineageDirection::Upstream),
                    "downstream": render(codeweb::graph::lineage::LineageDirection::Downstream),
                }),
            };
            Ok(Json(json))
        }
        codeweb::graph::lineage::ParsedLineageTarget::Table(table_name) => {
            let table_idx = resolve_node(&store, &table_name, false).map_err(|_| {
                (
                    StatusCode::NOT_FOUND,
                    format!("No table found matching '{}'", table_name),
                )
            })?;
            if !matches!(&graph[table_idx], Node::Table { .. } | Node::View { .. }) {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!("'{}' is not a table or view", table_name),
                ));
            }

            let cfg = codeweb::graph::lineage::LineageConfig::default();
            let opts = codeweb::graph::lineage::DisplayOptions::new(
                codeweb::graph::lineage::LineageView::Tree,
                false,
            );
            let json = match dir_spec {
                Some(dir) => {
                    let node =
                        codeweb::graph::lineage::lineage_table(&store, table_idx, dir, depth, &cfg);
                    codeweb::graph::lineage::format_lineage_json(&node, graph, &opts)
                }
                None => {
                    let up = codeweb::graph::lineage::lineage_table(
                        &store,
                        table_idx,
                        codeweb::graph::lineage::LineageDirection::Upstream,
                        depth,
                        &cfg,
                    );
                    let down = codeweb::graph::lineage::lineage_table(
                        &store,
                        table_idx,
                        codeweb::graph::lineage::LineageDirection::Downstream,
                        depth,
                        &cfg,
                    );
                    serde_json::json!({
                        "upstream": codeweb::graph::lineage::format_lineage_json(&up, graph, &opts),
                        "downstream": codeweb::graph::lineage::format_lineage_json(&down, graph, &opts),
                    })
                }
            };
            Ok(Json(json))
        }
    }
}

async fn execute_query(
    State(state): State<AppState>,
    Json(spec): Json<QuerySpec>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    let store = state
        .try_store()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    match spec.execute(&store) {
        Ok(result) => Ok(Json(result)),
        Err(e) => Err((StatusCode::BAD_REQUEST, e)),
    }
}

#[derive(serde::Deserialize)]
struct NeighborsQuery {
    limit: Option<usize>,
    offset: Option<usize>,
    depth: Option<usize>,
}

async fn node_callers(
    State(state): State<AppState>,
    Path(id): Path<usize>,
    Query(query): Query<NeighborsQuery>,
) -> Result<impl IntoResponse, StatusCode> {
    let store = state
        .try_store()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let graph = store.graph();
    let idx = NodeIndex::new(id);

    if idx.index() >= graph.node_count() {
        return Err(StatusCode::NOT_FOUND);
    }

    let depth = query.depth.unwrap_or(1);
    let all: Vec<Value> =
        traverse::neighbors_at_depth(graph, idx, petgraph::Direction::Incoming, depth)
            .into_iter()
            .map(|n| {
                let key = NodeKey::from_node(&graph[n]);
                serde_json::json!({
                    "id": n.index(),
                    "key": key.to_string(),
                    "type": node_sub_type_tag(&graph[n]),
                })
            })
            .collect();

    let total = all.len();
    let limit_val = query.limit.unwrap_or(50);
    let offset_val = query.offset.unwrap_or(0);

    let nodes: Vec<Value> = all.into_iter().skip(offset_val).take(limit_val).collect();

    Ok(Json(serde_json::json!({
        "total": total,
        "limit": limit_val,
        "offset": offset_val,
        "nodes": nodes,
    })))
}

async fn node_callees(
    State(state): State<AppState>,
    Path(id): Path<usize>,
    Query(query): Query<NeighborsQuery>,
) -> Result<impl IntoResponse, StatusCode> {
    let store = state
        .try_store()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let graph = store.graph();
    let idx = NodeIndex::new(id);

    if idx.index() >= graph.node_count() {
        return Err(StatusCode::NOT_FOUND);
    }

    let depth = query.depth.unwrap_or(1);
    let all: Vec<Value> =
        traverse::neighbors_at_depth(graph, idx, petgraph::Direction::Outgoing, depth)
            .into_iter()
            .map(|n| {
                let key = NodeKey::from_node(&graph[n]);
                serde_json::json!({
                    "id": n.index(),
                    "key": key.to_string(),
                    "type": node_sub_type_tag(&graph[n]),
                })
            })
            .collect();

    let total = all.len();
    let limit_val = query.limit.unwrap_or(50);
    let offset_val = query.offset.unwrap_or(0);

    let nodes: Vec<Value> = all.into_iter().skip(offset_val).take(limit_val).collect();

    Ok(Json(serde_json::json!({
        "total": total,
        "limit": limit_val,
        "offset": offset_val,
        "nodes": nodes,
    })))
}

async fn graph_data(State(state): State<AppState>) -> Result<impl IntoResponse, StatusCode> {
    let store = state
        .try_store()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let graph = match store.exportable_graph() {
        Ok(graph) => graph,
        Err(_) => return Err(StatusCode::INTERNAL_SERVER_ERROR),
    };
    match codeweb::export::json::to_json(&graph) {
        Ok(json) => Ok(([(header::CONTENT_TYPE, "application/json")], json)),
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

#[derive(serde::Deserialize)]
struct ExportQuery {
    format: String,
}

async fn export(
    State(state): State<AppState>,
    Query(query): Query<ExportQuery>,
) -> Result<impl IntoResponse, StatusCode> {
    let store = state
        .try_store()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let graph = store.graph();

    let (content_type, body) = match query.format.as_str() {
        "dot" => ("text/vnd.graphviz", codeweb::export::dot::to_dot(graph)),
        "json" => match store
            .exportable_graph()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
            .and_then(|graph| {
                codeweb::export::json::to_json(&graph)
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
            }) {
            Ok(json) => ("application/json", json),
            Err(status) => return Err(status),
        },
        "ndjson" => {
            let mut buf = Vec::new();
            if codeweb::export::ndjson::to_ndjson(graph, &mut buf).is_err() {
                return Err(StatusCode::INTERNAL_SERVER_ERROR);
            }
            (
                "application/x-ndjson",
                String::from_utf8_lossy(&buf).to_string(),
            )
        }
        "mermaid" => ("text/plain", codeweb::export::mermaid::to_mermaid(graph)),
        _ => return Err(StatusCode::BAD_REQUEST),
    };

    Ok(([(header::CONTENT_TYPE, content_type)], body))
}

async fn files(State(state): State<AppState>) -> Result<impl IntoResponse, StatusCode> {
    let store = state
        .try_store()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let manifest = store.manifest();
    let file_nodes = store.file_nodes();
    let root = state.project_root();

    let mut entries: Vec<_> = manifest.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));

    let result: Vec<Value> = entries
        .into_iter()
        .map(|(path, record)| {
            let rel = path.strip_prefix(root).unwrap_or(path);
            let type_tag = match record.file_type {
                codeweb::parser::fingerprint::FileType::Sql => "SQL",
                codeweb::parser::fingerprint::FileType::Java => "Java",
                codeweb::parser::fingerprint::FileType::Xml => "XML",
                #[cfg(feature = "jsp")]
                codeweb::parser::fingerprint::FileType::Jsp => "JSP",
            };
            let node_count = file_nodes
                .get(path as &std::path::Path)
                .map(|v| v.len())
                .unwrap_or(0);
            serde_json::json!({
                "path": rel.to_string_lossy(),
                "type": type_tag,
                "nodes": node_count,
            })
        })
        .collect();

    Ok(Json(result))
}

fn tree_nodes_to_json(nodes: &[TreeNode], graph: &CodeGraph) -> Vec<Value> {
    nodes
        .iter()
        .map(|node| {
            let key = NodeKey::from_node(&graph[node.idx]);
            serde_json::json!({
                "id": node.idx.index(),
                "key": key.to_string(),
                "type": node_sub_type_tag(&graph[node.idx]),
                "edge_label": node.edge_label,
                "has_more": node.has_more,
                "more_count": node.more_count,
                "children": tree_nodes_to_json(&node.children, graph),
            })
        })
        .collect()
}
