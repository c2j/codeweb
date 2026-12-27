use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use petgraph::graph::NodeIndex;
use petgraph::visit::EdgeRef;
use petgraph::Direction;

use crate::graph::key::NodeKey;

/// Display style for call chain output.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChainStyle {
    /// Traditional tree view with box-drawing characters.
    #[default]
    Tree,
    /// Path-based view: each root-to-leaf path shown as a separate trace line.
    Path,
}

impl std::str::FromStr for ChainStyle {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "tree" => Ok(ChainStyle::Tree),
            "path" => Ok(ChainStyle::Path),
            other => Err(format!(
                "unknown chain style '{}', expected 'tree' or 'path'",
                other
            )),
        }
    }
}

pub struct TreeNode {
    pub idx: NodeIndex,
    pub edge_label: Option<String>,
    pub children: Vec<TreeNode>,
    /// True when direct children of this node could not all be added to the
    /// tree (node budget / depth clamp hit). A node with `children: []` and
    /// `has_more: false` is a genuine leaf; with `has_more: true` it is a
    /// truncated "fake leaf".
    pub has_more: bool,
    /// Number of direct children that exist in the graph but are missing
    /// from the tree (always 0 when `has_more` is false).
    pub more_count: usize,
}

pub struct CallChain {
    pub target: NodeIndex,
    pub callers: Vec<TreeNode>,
    pub callees: Vec<TreeNode>,
}

pub struct DegreeInfo {
    pub idx: NodeIndex,
    pub in_degree: usize,
    pub out_degree: usize,
    pub total_degree: usize,
}

/// Compute the display label fragment (without surrounding brackets) for a
/// single edge weight. Returns `None` when the edge type has no directional
/// marker (e.g. `ContainsRoutine`/`ContainsMethod`, structural-only edges).
fn edge_label_part(edge: &crate::graph::Edge) -> Option<String> {
    use crate::graph::{CallScope, DataFlowKind, Edge};
    match edge {
        Edge::DirectCall { scope, .. } => Some(match scope {
            CallScope::IntraPackage => "intra".into(),
            CallScope::CrossPackage => "cross".into(),
            CallScope::External => "external".into(),
        }),
        Edge::TableAccess {
            flow_kind,
            modes,
            write_kinds,
            ..
        } => {
            let mut parts = Vec::new();
            if matches!(flow_kind, DataFlowKind::DefinitionDependency) {
                parts.push("dep".to_string());
            }
            if let Some(mode_label) = crate::graph::access_mode_label(*modes, write_kinds) {
                parts.push(mode_label);
            }
            if parts.is_empty() {
                None
            } else {
                Some(parts.join(","))
            }
        }
        Edge::DependsOn { .. } => Some("depends_on".into()),
        Edge::DynamicCall { .. } => Some("dynamic".into()),
        Edge::UsesBuiltinFunction { .. } => Some("builtin".into()),
        Edge::CallsProcedure { .. } => Some("calls".into()),
        Edge::InvokesMapper { .. } => Some("invokes".into()),
        Edge::CallsJava { .. } => Some("calls_java".into()),
        Edge::Extends { .. } => Some("extends".into()),
        Edge::Implements { .. } => Some("implements".into()),
        Edge::TriggersRoutine { .. } => Some("triggers".into()),
        Edge::ReferencesType { .. } => Some("ref_type".into()),
        Edge::UsesSequence { .. } => Some("uses_seq".into()),
        Edge::IndexesTable { .. } => Some("indexes".into()),
        Edge::AliasesObject { .. } => Some("aliases".into()),
        Edge::AnchorsOn { .. } => Some("T".into()),
        Edge::ContainsRoutine | Edge::ContainsMethod => None,
        _ => None,
    }
}

/// Aggregate the label of every parallel edge between `from` and `to` into a
/// single bracketed, comma-joined, de-duplicated (first-seen order) string.
///
/// petgraph is a multigraph: the same node pair may carry several edges of
/// different kinds (e.g. `TableAccess` + `AnchorsOn`). Only inspecting the
/// first edge (as the old implementation did) silently drops labels for the
/// rest — this aggregates them so callers see every applicable marker, e.g.
/// `[R,T]` instead of just `[R]` or `[T]` (issue #158).
///
/// `AnchorsOn` is always the single letter `T`. Column names stay on the
/// edges and are not printed in the tree.
pub(crate) fn edge_label_for(
    graph: &crate::graph::CodeGraph,
    from: NodeIndex,
    to: NodeIndex,
) -> Option<String> {
    // `edges_connecting` iterates parallel edges LIFO; `.rev()` restores the
    // creation order of the *surviving* edges — robust even if other edges
    // were removed via `remove_edge` (which does a swap_remove and reuses
    // `EdgeIndex` slots, so sorting by index would scramble order instead).
    let mut parts: Vec<String> = Vec::new();
    for e in graph
        .edges_connecting(from, to)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        if let Some(label) = edge_label_part(e.weight()) {
            if !parts.contains(&label) {
                parts.push(label);
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(format!("[{}]", parts.join(",")))
    }
}

/// Direct neighbors of `start`, one entry per `NodeIndex`, in the order
/// `neighbors_directed` first yields each one. Parallel edges collapse here
/// so the tree prints one row; the graph keeps every edge.
fn direct_neighbors(
    graph: &crate::graph::CodeGraph,
    start: NodeIndex,
    direction: Direction,
    ancestors: &HashSet<NodeIndex>,
    skip_builtins: bool,
) -> Vec<NodeIndex> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for n in graph.neighbors_directed(start, direction) {
        if ancestors.contains(&n) {
            continue;
        }
        if skip_builtins && matches!(graph[n], crate::graph::Node::BuiltinFunction { .. }) {
            continue;
        }
        if seen.insert(n) {
            out.push(n);
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn build_tree_dfs(
    graph: &crate::graph::CodeGraph,
    start: NodeIndex,
    direction: Direction,
    ancestors: &mut HashSet<NodeIndex>,
    depth: usize,
    max_depth: usize,
    max_nodes: usize,
    visited: &mut usize,
    skip_builtins: bool,
) -> (Vec<TreeNode>, usize) {
    let neighbors = direct_neighbors(graph, start, direction, ancestors, skip_builtins);
    let effective = neighbors.len();

    if *visited >= max_nodes {
        return (Vec::new(), effective);
    }
    if depth > max_depth {
        if max_depth > 20 {
            // Warn only at high limits — small limits are intentional, not runaway chains.
            let key = crate::graph::key::NodeKey::from_node(&graph[start]);
            eprintln!(
                "  ⚠ trace depth exceeded {} at '{}' — possible runaway chain, stopping",
                max_depth, key
            );
        }
        return (Vec::new(), effective);
    }

    let mut roots = Vec::new();
    for neighbor in neighbors {
        if *visited >= max_nodes {
            break;
        }
        let (from, to) = match direction {
            Direction::Outgoing => (start, neighbor),
            Direction::Incoming => (neighbor, start),
        };
        let edge_label = edge_label_for(graph, from, to);
        ancestors.insert(neighbor);
        *visited += 1;
        let (children, unexpanded) = build_tree_dfs(
            graph,
            neighbor,
            direction,
            ancestors,
            depth + 1,
            max_depth,
            max_nodes,
            visited,
            skip_builtins,
        );
        ancestors.remove(&neighbor);
        roots.push(TreeNode {
            idx: neighbor,
            edge_label,
            children,
            has_more: unexpanded > 0,
            more_count: unexpanded,
        });
    }
    let unexpanded_here = effective - roots.len();
    (roots, unexpanded_here)
}

pub fn trace_chain(
    graph: &crate::graph::CodeGraph,
    start: NodeIndex,
    max_depth: usize,
    max_nodes: usize,
    skip_builtins: bool,
) -> (CallChain, usize) {
    let mut visited = 0usize;

    let callers = if max_depth == 0 {
        Vec::new()
    } else {
        let mut caller_ancestors = HashSet::new();
        caller_ancestors.insert(start);
        let (nodes, _) = build_tree_dfs(
            graph,
            start,
            Direction::Incoming,
            &mut caller_ancestors,
            1,
            max_depth,
            max_nodes,
            &mut visited,
            skip_builtins,
        );
        nodes
    };

    let callees = if max_depth == 0 {
        Vec::new()
    } else {
        let mut callee_ancestors = HashSet::new();
        callee_ancestors.insert(start);
        let (nodes, _) = build_tree_dfs(
            graph,
            start,
            Direction::Outgoing,
            &mut callee_ancestors,
            1,
            max_depth,
            max_nodes,
            &mut visited,
            skip_builtins,
        );
        nodes
    };

    (
        CallChain {
            target: start,
            callers,
            callees,
        },
        visited,
    )
}

/// Collect all unique nodes within `depth` hops of `start` in the given direction.
///
/// Returns a flat list excluding `start` itself. Each node appears at most once
/// (first discovery wins). `depth=1` returns direct neighbors only;
/// `depth=0` means unlimited (expands until the connected component is exhausted).
#[cfg(any(feature = "serve", feature = "mcp"))]
pub fn neighbors_at_depth(
    graph: &crate::graph::CodeGraph,
    start: NodeIndex,
    direction: Direction,
    depth: usize,
) -> Vec<NodeIndex> {
    let depth = if depth == 0 { usize::MAX } else { depth };
    let mut visited = HashSet::new();
    visited.insert(start);
    let mut frontier = vec![start];
    let mut result = Vec::new();
    for _ in 0..depth {
        let mut next = Vec::new();
        for &node in &frontier {
            for neighbor in graph.neighbors_directed(node, direction) {
                if visited.insert(neighbor) {
                    result.push(neighbor);
                    next.push(neighbor);
                }
            }
        }
        if next.is_empty() {
            break;
        }
        frontier = next;
    }
    result
}

/// Collect all unique source files involved in a call chain.
///
/// Returns a sorted list of `(file_path, node_labels)` tuples, ordered by
/// the number of nodes in descending order (most-referenced files first).
///
/// When `related_ddl` is true, also attach satellite DDL of chain nodes:
/// incoming [`crate::graph::Edge::IndexesTable`] / [`crate::graph::Edge::AliasesObject`]
/// (indexes, synonyms) and triggers whose `table` matches a table/view/mview
/// already in the chain. Dependent views and DML callers are not included.
pub fn collect_chain_files(
    chain: &CallChain,
    graph: &crate::graph::CodeGraph,
    related_ddl: bool,
) -> Vec<(PathBuf, Vec<String>)> {
    let mut file_nodes: BTreeMap<PathBuf, Vec<String>> = BTreeMap::new();
    let mut chain_nodes = HashSet::new();

    insert_file_node(graph, chain.target, &mut file_nodes);
    chain_nodes.insert(chain.target);
    collect_tree_files(&chain.callers, graph, &mut file_nodes, &mut chain_nodes);
    collect_tree_files(&chain.callees, graph, &mut file_nodes, &mut chain_nodes);

    if related_ddl {
        attach_related_ddl(graph, &chain_nodes, &mut file_nodes);
    }

    let mut result: Vec<_> = file_nodes.into_iter().collect();
    result.sort_by_key(|b| std::cmp::Reverse(b.1.len()));
    result
}

fn insert_file_node(
    graph: &crate::graph::CodeGraph,
    idx: NodeIndex,
    file_nodes: &mut BTreeMap<PathBuf, Vec<String>>,
) {
    let file = graph[idx].file();
    if !file.as_os_str().is_empty() {
        let key = crate::graph::node_display_name(&graph[idx]);
        let entry = file_nodes.entry(file.to_path_buf()).or_default();
        if !entry.contains(&key) {
            entry.push(key);
        }
    }
}

fn collect_tree_files(
    nodes: &[TreeNode],
    graph: &crate::graph::CodeGraph,
    file_nodes: &mut BTreeMap<PathBuf, Vec<String>>,
    chain_nodes: &mut HashSet<NodeIndex>,
) {
    for node in nodes {
        insert_file_node(graph, node.idx, file_nodes);
        chain_nodes.insert(node.idx);
        collect_tree_files(&node.children, graph, file_nodes, chain_nodes);
    }
}

fn attach_related_ddl(
    graph: &crate::graph::CodeGraph,
    chain_nodes: &HashSet<NodeIndex>,
    file_nodes: &mut BTreeMap<PathBuf, Vec<String>>,
) {
    use crate::graph::{Edge, Node};

    let mut host_names: HashSet<(Option<String>, String)> = HashSet::new();
    for &idx in chain_nodes {
        match &graph[idx] {
            Node::Table { schema, name, .. }
            | Node::View { schema, name, .. }
            | Node::MaterializedView { schema, name, .. } => {
                host_names.insert((
                    schema.as_ref().map(|s| s.to_lowercase()),
                    name.to_lowercase(),
                ));
            }
            _ => {}
        }

        for edge in graph.edges_directed(idx, Direction::Incoming) {
            match edge.weight() {
                Edge::IndexesTable { .. } | Edge::AliasesObject { .. } => {
                    insert_file_node(graph, edge.source(), file_nodes);
                }
                _ => {}
            }
        }
    }

    if host_names.is_empty() {
        return;
    }

    for idx in graph.node_indices() {
        if let Node::Trigger { table, .. } = &graph[idx] {
            if trigger_matches_hosts(table, &host_names) {
                insert_file_node(graph, idx, file_nodes);
            }
        }
    }
}

fn trigger_matches_hosts(
    trigger_table: &[String],
    hosts: &HashSet<(Option<String>, String)>,
) -> bool {
    let Some(name) = trigger_table.last() else {
        return false;
    };
    let name = name.to_lowercase();
    let schema = if trigger_table.len() >= 2 {
        Some(trigger_table[trigger_table.len() - 2].to_lowercase())
    } else {
        None
    };

    hosts.iter().any(|(host_schema, host_name)| {
        if *host_name != name {
            return false;
        }
        match (&schema, host_schema) {
            (Some(s), Some(h)) => s == h,
            _ => true,
        }
    })
}

pub fn find_nodes_by_name(
    graph: &crate::graph::CodeGraph,
    query: &str,
) -> Vec<(NodeIndex, String)> {
    let lower = query.to_lowercase();
    let mut results: Vec<(NodeIndex, String, MatchRank)> = Vec::new();
    for idx in graph.node_indices() {
        let key = NodeKey::from_node(&graph[idx]);
        let display = key.to_string();
        let display_lower = display.to_lowercase();
        if let Some(rank) = MatchRank::classify(&lower, &display_lower) {
            results.push((idx, display, rank));
        }
    }
    results.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.1.cmp(&b.1)));
    results
        .into_iter()
        .map(|(idx, display, _)| (idx, display))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MatchRank {
    Exact,
    WordBoundary,
    Substring,
}

impl MatchRank {
    pub fn classify(query: &str, candidate: &str) -> Option<Self> {
        if candidate == query {
            return Some(MatchRank::Exact);
        }
        let name_part = candidate
            .split_once(':')
            .map(|(_, n)| n)
            .unwrap_or(candidate);
        if name_part == query {
            return Some(MatchRank::Exact);
        }
        let bare_name = name_part
            .rsplit_once('.')
            .map(|(_, n)| n)
            .unwrap_or(name_part);
        if bare_name == query {
            return Some(MatchRank::Exact);
        }
        if candidate.contains(query) {
            let idx = candidate.find(query)?;
            let after = idx + query.len();
            let is_word_char = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
            let at_boundary = idx == 0
                || !is_word_char(candidate.as_bytes()[idx - 1])
                || (after < candidate.len() && !is_word_char(candidate.as_bytes()[after]));
            if at_boundary {
                Some(MatchRank::WordBoundary)
            } else {
                Some(MatchRank::Substring)
            }
        } else {
            None
        }
    }
}

pub fn low_degree_nodes(graph: &crate::graph::CodeGraph, max_degree: usize) -> Vec<DegreeInfo> {
    let mut nodes: Vec<DegreeInfo> = graph
        .node_indices()
        .filter_map(|idx| {
            let in_deg = graph.neighbors_directed(idx, Direction::Incoming).count();
            let out_deg = graph.neighbors_directed(idx, Direction::Outgoing).count();
            let total = in_deg + out_deg;
            if total <= max_degree {
                Some(DegreeInfo {
                    idx,
                    in_degree: in_deg,
                    out_degree: out_deg,
                    total_degree: total,
                })
            } else {
                None
            }
        })
        .collect();

    nodes.sort_by(|a, b| {
        a.total_degree.cmp(&b.total_degree).then_with(|| {
            let key_a = NodeKey::from_node(&graph[a.idx]).to_string();
            let key_b = NodeKey::from_node(&graph[b.idx]).to_string();
            key_a.cmp(&key_b)
        })
    });

    nodes
}

fn format_tree_node(
    node: &TreeNode,
    graph: &crate::graph::CodeGraph,
    prefix: &str,
    is_last: bool,
    lines: &mut Vec<String>,
) {
    let connector = if is_last { "└── " } else { "├── " };
    let key = crate::graph::node_display_name(&graph[node.idx]);
    let label = node
        .edge_label
        .as_deref()
        .map(|l| format!(" {}", l))
        .unwrap_or_default();
    lines.push(format!("{}{}{}{}", prefix, connector, key, label));

    let child_prefix = if is_last {
        format!("{}    ", prefix)
    } else {
        format!("{}│   ", prefix)
    };
    for (i, child) in node.children.iter().enumerate() {
        let last = i == node.children.len() - 1;
        format_tree_node(child, graph, &child_prefix, last, lines);
    }
}

pub fn format_chain_tree(chain: &CallChain, graph: &crate::graph::CodeGraph) -> String {
    let mut lines = Vec::new();

    lines.push("── CALLERS ──".to_string());
    if chain.callers.is_empty() {
        lines.push("  (none)".to_string());
    } else {
        for (i, caller) in chain.callers.iter().enumerate() {
            let is_last = i == chain.callers.len() - 1;
            let prefix = "  ";
            let connector = if is_last { "└── " } else { "├── " };
            let key = crate::graph::node_display_name(&graph[caller.idx]);
            let label = caller
                .edge_label
                .as_deref()
                .map(|l| format!(" {}", l))
                .unwrap_or_default();
            lines.push(format!("{}{}{}{}", prefix, connector, key, label));

            let child_prefix = if is_last { "      " } else { "  │   " };
            for (ci, child) in caller.children.iter().enumerate() {
                let child_last = ci == caller.children.len() - 1;
                format_tree_node(child, graph, child_prefix, child_last, &mut lines);
            }
        }
    }

    lines.push(String::new());
    lines.push("── TARGET ──".to_string());
    let key = crate::graph::node_display_name(&graph[chain.target]);
    lines.push(format!("  {}", key));

    lines.push(String::new());
    lines.push("── CALLEES ──".to_string());
    if chain.callees.is_empty() {
        lines.push("  (none)".to_string());
    } else {
        for (i, callee) in chain.callees.iter().enumerate() {
            let is_last = i == chain.callees.len() - 1;
            let prefix = "  ";
            let connector = if is_last { "└── " } else { "├── " };
            let key = crate::graph::node_display_name(&graph[callee.idx]);
            let label = callee
                .edge_label
                .as_deref()
                .map(|l| format!(" {}", l))
                .unwrap_or_default();
            lines.push(format!("{}{}{}{}", prefix, connector, key, label));

            let child_prefix = if is_last { "      " } else { "  │   " };
            for (ci, child) in callee.children.iter().enumerate() {
                let child_last = ci == callee.children.len() - 1;
                format_tree_node(child, graph, child_prefix, child_last, &mut lines);
            }
        }
    }

    lines.join("\n")
}

#[derive(Clone)]
struct PathStep {
    idx: NodeIndex,
    edge_label: Option<String>,
}

fn collect_leaf_paths(roots: &[TreeNode]) -> Vec<Vec<PathStep>> {
    let mut paths = Vec::new();
    let mut current = Vec::new();
    for root in roots {
        collect_paths_recursive(root, &mut current, &mut paths);
    }
    paths
}

fn collect_paths_recursive(
    node: &TreeNode,
    current: &mut Vec<PathStep>,
    paths: &mut Vec<Vec<PathStep>>,
) {
    current.push(PathStep {
        idx: node.idx,
        edge_label: node.edge_label.clone(),
    });
    if node.children.is_empty() {
        paths.push(current.clone());
    } else {
        for child in &node.children {
            collect_paths_recursive(child, current, paths);
        }
    }
    current.pop();
}

pub fn format_chain_paths(chain: &CallChain, graph: &crate::graph::CodeGraph) -> String {
    let mut lines = Vec::new();
    let target_key = crate::graph::node_display_name(&graph[chain.target]);

    // --- CALLERS: each path from farthest caller → direct caller → T0 ---
    let caller_paths = collect_leaf_paths(&chain.callers);
    // Reverse each path so it reads: farthest entry → ... → direct caller → T0
    let mut caller_paths: Vec<_> = caller_paths
        .into_iter()
        .map(|mut p| {
            p.reverse();
            p
        })
        .collect();
    // Sort by path length descending (longest first = deepest call chain)
    caller_paths.sort_by_key(|b| std::cmp::Reverse(b.len()));

    lines.push(format!("── CALLERS ({} paths) ──", caller_paths.len()));
    if caller_paths.is_empty() {
        lines.push("  (none)".to_string());
    } else {
        for (pi, path) in caller_paths.iter().enumerate() {
            let path_num = pi + 1;
            let hops = path.len();
            lines.push(format!("Path {:<4} {:>3} hops", path_num, hops));
            for (depth, step) in path.iter().enumerate() {
                let indent = "    ".repeat(depth);
                let key = crate::graph::node_display_name(&graph[step.idx]);
                let label = step
                    .edge_label
                    .as_deref()
                    .map(|l| format!(" {}", l))
                    .unwrap_or_default();
                lines.push(format!("{}→ {}{}", indent, key, label));
            }
            let t0_indent = "    ".repeat(path.len());
            lines.push(format!("{}→ T0 {}", t0_indent, target_key));
            if pi < caller_paths.len() - 1 {
                lines.push(String::new());
            }
        }
    }

    // --- CONVERGENCE summary ---
    if !caller_paths.is_empty() {
        let mut convergence: std::collections::HashMap<NodeIndex, usize> =
            std::collections::HashMap::new();
        for path in &caller_paths {
            for step in path {
                *convergence.entry(step.idx).or_insert(0) += 1;
            }
        }
        let mut conv_entries: Vec<_> = convergence.into_iter().collect();
        conv_entries.sort_by_key(|b| std::cmp::Reverse(b.1));
        lines.push(String::new());
        lines.push("── CONVERGENCE ──".to_string());
        for (idx, count) in &conv_entries {
            if *count > 1 {
                let key = crate::graph::node_display_name(&graph[*idx]);
                lines.push(format!("  {} ← {} paths", key, count));
            }
        }
    }

    // --- TARGET ---
    lines.push(String::new());
    lines.push("── TARGET ──".to_string());
    lines.push(format!("  {}", target_key));

    // --- CALLEES: each path from T0 → direct callee → deepest leaf ---
    let callee_paths = collect_leaf_paths(&chain.callees);
    let mut callee_paths = callee_paths;
    callee_paths.sort_by_key(|b| std::cmp::Reverse(b.len()));

    lines.push(String::new());
    lines.push(format!("── CALLEES ({} paths) ──", callee_paths.len()));
    if callee_paths.is_empty() {
        lines.push("  (none)".to_string());
    } else {
        for (pi, path) in callee_paths.iter().enumerate() {
            let path_num = pi + 1;
            let hops = path.len();
            lines.push(format!("Path {:<4} {:>3} hops", path_num, hops));
            for (depth, step) in path.iter().enumerate() {
                let indent = "    ".repeat(depth);
                let key = crate::graph::node_display_name(&graph[step.idx]);
                let label = step
                    .edge_label
                    .as_deref()
                    .map(|l| format!(" {}", l))
                    .unwrap_or_default();
                lines.push(format!("{}→ {}{}", indent, key, label));
            }
            if pi < callee_paths.len() - 1 {
                lines.push(String::new());
            }
        }
    }

    lines.join("\n")
}

pub fn format_chain(
    chain: &CallChain,
    graph: &crate::graph::CodeGraph,
    style: ChainStyle,
) -> String {
    match style {
        ChainStyle::Tree => format_chain_tree(chain, graph),
        ChainStyle::Path => format_chain_paths(chain, graph),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn match_rank_exact_beats_word_boundary() {
        let query = "func:bigfund.fnc_get_bank_account";
        let candidate_exact = "func:bigfund.fnc_get_bank_account";
        let candidate_longer = "func:bigfund.fnc_get_bank_account2";

        let rank_exact = MatchRank::classify(query, candidate_exact).unwrap();
        let rank_longer = MatchRank::classify(query, candidate_longer).unwrap();
        assert!(rank_exact < rank_longer);
    }

    #[test]
    fn match_rank_bare_name_is_exact() {
        let query = "fnc_get_bank_account";
        let candidate = "func:bigfund.fnc_get_bank_account";
        let rank = MatchRank::classify(query, candidate).unwrap();
        assert_eq!(rank, MatchRank::Exact);
    }

    #[test]
    fn match_rank_schema_qualified_is_exact() {
        let query = "bigfund.fnc_get_bank_account";
        let candidate = "func:bigfund.fnc_get_bank_account";
        let rank = MatchRank::classify(query, candidate).unwrap();
        assert_eq!(rank, MatchRank::Exact);
    }

    #[test]
    fn match_rank_word_boundary_beats_substring() {
        let query = "bank";
        let candidate_boundary = "func:bank_stuff";
        let candidate_mid = "func:someabankc_stuff";

        let rank_boundary = MatchRank::classify(query, candidate_boundary).unwrap();
        let rank_mid = MatchRank::classify(query, candidate_mid).unwrap();
        assert!(rank_boundary < rank_mid);
    }

    // ── builtin function filter tests ──

    /// Helper: collect all node keys from a tree into a set.
    fn tree_node_keys(nodes: &[TreeNode], graph: &crate::graph::CodeGraph) -> Vec<String> {
        let mut keys = Vec::new();
        for node in nodes {
            keys.push(NodeKey::from_node(&graph[node.idx]).to_string());
            keys.extend(tree_node_keys(&node.children, graph));
        }
        keys
    }

    fn make_test_graph() -> (
        crate::graph::CodeGraph,
        petgraph::graph::NodeIndex,
        petgraph::graph::NodeIndex,
    ) {
        use crate::graph::{Edge, RoutineId, RoutineKind, SourceLocation};
        use std::path::PathBuf;
        use std::sync::Arc;

        let mut graph = petgraph::Graph::new();
        let loc = SourceLocation {
            file: Arc::new(PathBuf::from("test.sql")),
            line: 1,
        };

        let proc_a = graph.add_node(crate::graph::Node::Procedure {
            id: RoutineId {
                schema: None,
                package: None,
                name: "proc_a".into(),
                kind: RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });

        let builtin_count = graph.add_node(crate::graph::Node::BuiltinFunction {
            name: "count".into(),
            category: "aggregate".into(),
            domain: "sql".into(),
            location: loc.clone(),
        });

        graph.add_edge(
            proc_a,
            builtin_count,
            Edge::UsesBuiltinFunction { location: loc },
        );

        (graph, proc_a, builtin_count)
    }

    #[test]
    fn trace_chain_hides_builtins_when_skip() {
        let (graph, proc_a, _builtin) = make_test_graph();

        let (chain, _) = trace_chain(&graph, proc_a, 10, 100, true);

        // Proc_a's callees tree should NOT contain the builtin node
        let callee_keys = tree_node_keys(&chain.callees, &graph);
        assert!(
            !callee_keys.iter().any(|k| k == "builtin:count"),
            "Expected builtin:count to be filtered out from callees, but found it in: {:?}",
            callee_keys
        );

        // Callers should still be empty (no incoming edges to proc_a)
        assert!(chain.callers.is_empty(), "Expected no callers");
    }

    #[test]
    fn trace_chain_shows_builtins_when_not_skip() {
        let (graph, proc_a, _builtin) = make_test_graph();

        let (chain, _) = trace_chain(&graph, proc_a, 10, 100, false);

        // Callees tree SHOULD contain the builtin node
        let callee_keys = tree_node_keys(&chain.callees, &graph);
        assert!(
            callee_keys.iter().any(|k| k == "builtin:count"),
            "Expected builtin:count to be present in callees when skip_builtins=false, got: {:?}",
            callee_keys
        );
    }

    #[test]
    fn trace_chain_from_builtin_shows_callers() {
        let (graph, _proc_a, builtin_count) = make_test_graph();

        // Start from builtin, skip_builtins=true — the builtin node itself
        // should still be traversed (it's the start node), and its callers
        // (incoming neighbors) should include proc_a regardless of skip_builtins
        // because skip_builtins only filters the *neighbors* of the current node,
        // not the start node.
        let (chain, _) = trace_chain(&graph, builtin_count, 10, 100, true);

        // Callers should include proc_a
        let caller_keys = tree_node_keys(&chain.callers, &graph);
        assert!(
            caller_keys.iter().any(|k| k == "proc:proc_a"),
            "Expected proc_a to be in callers when tracing from builtin, got: {:?}",
            caller_keys
        );
    }

    // ── edge_label_for completeness tests ──
    // Regression: edge_label_for returns None for many edge types, causing
    // inspect --style tree to show edges without directional markers.
    // See Issue #4, #6, #7 in the inspect direction bug report.

    fn make_loc() -> crate::graph::SourceLocation {
        crate::graph::SourceLocation {
            file: std::sync::Arc::new(std::path::PathBuf::from("test.sql")),
            line: 1,
        }
    }

    fn add_proc_node(
        graph: &mut crate::graph::CodeGraph,
        name: &str,
    ) -> petgraph::graph::NodeIndex {
        graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("sch".into()),
                package: None,
                name: name.to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: make_loc(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        })
    }

    #[test]
    fn edge_label_direct_call_intra_package() {
        let mut graph = crate::graph::CodeGraph::new();
        let a = add_proc_node(&mut graph, "a");
        let b = add_proc_node(&mut graph, "b");
        graph.add_edge(
            a,
            b,
            crate::graph::Edge::DirectCall {
                scope: crate::graph::CallScope::IntraPackage,
                location: make_loc(),
            },
        );

        let label = edge_label_for(&graph, a, b);
        assert_eq!(
            label.as_deref(),
            Some("[intra]"),
            "DirectCall[IntraPackage] must produce [intra] label"
        );
    }

    #[test]
    fn edge_label_direct_call_cross_package() {
        let mut graph = crate::graph::CodeGraph::new();
        let a = add_proc_node(&mut graph, "a");
        let b = add_proc_node(&mut graph, "b");
        graph.add_edge(
            a,
            b,
            crate::graph::Edge::DirectCall {
                scope: crate::graph::CallScope::CrossPackage,
                location: make_loc(),
            },
        );

        let label = edge_label_for(&graph, a, b);
        assert_eq!(
            label.as_deref(),
            Some("[cross]"),
            "DirectCall[CrossPackage] must produce [cross] label"
        );
    }

    #[test]
    fn edge_label_direct_call_external_has_label() {
        // REGRESSION: CallScope::External currently returns None via `None?`
        // in edge_label_for, leaving the edge unmarked.
        // This test documents the current (suboptimal) behavior.
        let mut graph = crate::graph::CodeGraph::new();
        let a = add_proc_node(&mut graph, "a");
        let b = add_proc_node(&mut graph, "b");
        graph.add_edge(
            a,
            b,
            crate::graph::Edge::DirectCall {
                scope: crate::graph::CallScope::External,
                location: make_loc(),
            },
        );

        let label = edge_label_for(&graph, a, b);
        assert_eq!(
            label.as_deref(),
            Some("[external]"),
            "DirectCall[External] must produce [external] label"
        );
    }

    #[test]
    fn edge_label_dynamic_call() {
        let mut graph = crate::graph::CodeGraph::new();
        let a = add_proc_node(&mut graph, "a");
        let b = add_proc_node(&mut graph, "b");
        graph.add_edge(
            a,
            b,
            crate::graph::Edge::DynamicCall {
                raw_expr: "some_var".into(),
                location: make_loc(),
            },
        );

        let label = edge_label_for(&graph, a, b);
        assert_eq!(
            label.as_deref(),
            Some("[dynamic]"),
            "DynamicCall must produce [dynamic] label"
        );
    }

    #[test]
    fn edge_label_calls_procedure_has_label() {
        // REGRESSION: CallsProcedure edges (used by MyBatis/JavaSql→Procedure)
        // currently fall through to `_ => None` in edge_label_for.
        // In inspect --style tree, these edges appear without ← markers.
        let mut graph = crate::graph::CodeGraph::new();
        let a = add_proc_node(&mut graph, "a"); // stand-in for a non-proc caller
        let b = add_proc_node(&mut graph, "b");
        graph.add_edge(
            a,
            b,
            crate::graph::Edge::CallsProcedure {
                location: make_loc(),
            },
        );

        let label = edge_label_for(&graph, a, b);
        assert_eq!(
            label.as_deref(),
            Some("[calls]"),
            "CallsProcedure must produce [calls] label for direction clarity"
        );
    }

    #[test]
    fn edge_label_uses_builtin_function() {
        let mut graph = crate::graph::CodeGraph::new();
        let a = add_proc_node(&mut graph, "a");
        let b = graph.add_node(crate::graph::Node::BuiltinFunction {
            name: "count".into(),
            category: "aggregate".into(),
            domain: "sql".into(),
            location: make_loc(),
        });
        graph.add_edge(
            a,
            b,
            crate::graph::Edge::UsesBuiltinFunction {
                location: make_loc(),
            },
        );

        let label = edge_label_for(&graph, a, b);
        assert_eq!(
            label.as_deref(),
            Some("[builtin]"),
            "UsesBuiltinFunction must produce [builtin] label"
        );
    }

    // ── has_more / more_count truncation markers (Issue #152) ──

    /// Build a linear call chain n0 → n1 → … → n_{k-1} of procedure nodes.
    fn make_chain(names: &[&str]) -> (crate::graph::CodeGraph, Vec<petgraph::graph::NodeIndex>) {
        let mut graph = crate::graph::CodeGraph::new();
        let idxs: Vec<_> = names.iter().map(|n| add_proc_node(&mut graph, n)).collect();
        for w in idxs.windows(2) {
            graph.add_edge(
                w[0],
                w[1],
                crate::graph::Edge::DirectCall {
                    scope: crate::graph::CallScope::IntraPackage,
                    location: make_loc(),
                },
            );
        }
        (graph, idxs)
    }

    fn add_call(graph: &mut crate::graph::CodeGraph, from: NodeIndex, to: NodeIndex) {
        graph.add_edge(
            from,
            to,
            crate::graph::Edge::DirectCall {
                scope: crate::graph::CallScope::IntraPackage,
                location: make_loc(),
            },
        );
    }

    #[test]
    fn truncated_by_budget_marks_has_more_with_exact_count() {
        // Chain a→b→c→d with budget 2: b and c are visited; recursion into c
        // hits the budget cap, so c is a "fake leaf" with one hidden child (d).
        let (graph, idxs) = make_chain(&["a", "b", "c", "d"]);
        let (chain, _) = trace_chain(&graph, idxs[0], 10, 2, false);

        let b = &chain.callees[0];
        assert!(!b.has_more, "b is fully expanded within budget");
        assert_eq!(b.more_count, 0);

        let c = &b.children[0];
        assert!(c.has_more, "budget-truncated node must report has_more");
        assert_eq!(c.more_count, 1, "d is the single unexpanded direct child");
        assert!(
            c.children.is_empty(),
            "truncated node must have no children"
        );
    }

    #[test]
    fn sibling_truncation_marks_parent_has_more() {
        // a→b, b→{c,d} with budget 2: only one of c/d fits; the other is
        // silently dropped by the loop break — b must report it.
        let (mut graph, idxs) = make_chain(&["a", "b"]);
        let c = add_proc_node(&mut graph, "c");
        let d = add_proc_node(&mut graph, "d");
        add_call(&mut graph, idxs[1], c);
        add_call(&mut graph, idxs[1], d);
        let (chain, _) = trace_chain(&graph, idxs[0], 10, 2, false);

        let b = &chain.callees[0];
        assert!(
            b.has_more,
            "loop-break truncation must mark parent has_more"
        );
        assert_eq!(b.more_count, 1, "exactly one direct child was dropped");
        assert_eq!(b.children.len(), 1, "only one of c/d fits in budget");
    }

    #[test]
    fn depth_boundary_marks_has_more() {
        // a→b→c with max_depth=1: b is shown but its children are not explored.
        let (graph, idxs) = make_chain(&["a", "b", "c"]);
        let (chain, _) = trace_chain(&graph, idxs[0], 1, 100, false);

        let b = &chain.callees[0];
        assert!(b.has_more, "depth-clamped node must report has_more");
        assert_eq!(b.more_count, 1, "c is the single unexplored direct child");
        assert!(b.children.is_empty());
    }

    #[test]
    fn true_leaf_has_no_more() {
        let (graph, idxs) = make_chain(&["a", "b"]);
        let (chain, _) = trace_chain(&graph, idxs[0], 10, 100, false);

        let b = &chain.callees[0];
        assert!(!b.has_more, "a real leaf must not be flagged as truncated");
        assert_eq!(b.more_count, 0);
    }

    #[test]
    fn cycle_neighbors_do_not_false_positive() {
        // a↔b: b's only neighbor is its own ancestor and must be excluded,
        // so b is a genuine leaf — has_more must stay false.
        let (mut graph, idxs) = make_chain(&["a", "b"]);
        add_call(&mut graph, idxs[1], idxs[0]);
        let (chain, _) = trace_chain(&graph, idxs[0], 10, 100, false);

        let b = &chain.callees[0];
        assert!(
            !b.has_more,
            "ancestor-filtered neighbors must not count as more"
        );
        assert_eq!(b.more_count, 0);
    }

    #[test]
    fn skip_builtins_respected_in_more_count() {
        // b→{builtin, c} with skip_builtins=true: the builtin is filtered
        // before counting, so b shows exactly one child and no truncation.
        let (mut graph, idxs) = make_chain(&["a", "b"]);
        let c = add_proc_node(&mut graph, "c");
        add_call(&mut graph, idxs[1], c);
        let builtin = graph.add_node(crate::graph::Node::BuiltinFunction {
            name: "count".into(),
            category: "aggregate".into(),
            domain: "sql".into(),
            location: make_loc(),
        });
        graph.add_edge(
            idxs[1],
            builtin,
            crate::graph::Edge::UsesBuiltinFunction {
                location: make_loc(),
            },
        );
        let (chain, _) = trace_chain(&graph, idxs[0], 10, 100, true);

        let b = &chain.callees[0];
        assert!(!b.has_more, "filtered builtins must not inflate more_count");
        assert_eq!(b.more_count, 0);
        assert_eq!(b.children.len(), 1, "only proc c remains after filtering");
    }

    #[test]
    fn edge_label_none_for_unlabeled_edge_types() {
        let unlabeled_edges: Vec<crate::graph::Edge> = vec![
            crate::graph::Edge::ContainsRoutine,
            crate::graph::Edge::ContainsMethod,
        ];

        for edge in &unlabeled_edges {
            let mut g = crate::graph::CodeGraph::new();
            let x = add_proc_node(&mut g, "x");
            let y = add_proc_node(&mut g, "y");
            g.add_edge(x, y, edge.clone());
            let label = edge_label_for(&g, x, y);
            assert!(
                label.is_none(),
                "{:?} currently returns None — consider adding a label",
                edge
            );
        }
    }

    // ── collect_chain_files / related DDL ──

    fn loc_in(file: &str) -> crate::graph::SourceLocation {
        crate::graph::SourceLocation {
            file: std::sync::Arc::new(std::path::PathBuf::from(file)),
            line: 1,
        }
    }

    fn add_proc_in(
        graph: &mut crate::graph::CodeGraph,
        name: &str,
        file: &str,
    ) -> petgraph::graph::NodeIndex {
        graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: None,
                package: None,
                name: name.to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc_in(file),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        })
    }

    fn add_table_in(
        graph: &mut crate::graph::CodeGraph,
        name: &str,
        file: &str,
    ) -> petgraph::graph::NodeIndex {
        graph.add_node(crate::graph::Node::Table {
            schema: None,
            name: name.to_string(),
            explicit: true,
            system: false,
            location: Some(loc_in(file)),
            columns: Box::new(vec![]),
            partition_by: None,
            distribute_by: None,
            tablespace: None,
            temporary: false,
            unlogged: false,
            ddl_source: None,
        })
    }

    // ── parallel edge label aggregation tests (issue #158, Task 8) ──

    fn add_table_node(
        graph: &mut crate::graph::CodeGraph,
        name: &str,
    ) -> petgraph::graph::NodeIndex {
        graph.add_node(crate::graph::Node::Table {
            schema: Some("sch".into()),
            name: name.to_string(),
            explicit: false,
            system: false,
            location: None,
            columns: Box::new(vec![]),
            partition_by: None,
            distribute_by: None,
            tablespace: None,
            temporary: false,
            unlogged: false,
            ddl_source: None,
        })
    }

    fn add_index_in(
        graph: &mut crate::graph::CodeGraph,
        name: &str,
        table_name: &str,
        file: &str,
    ) -> petgraph::graph::NodeIndex {
        graph.add_node(crate::graph::Node::Index {
            name: Some(name.to_string()),
            table_schema: None,
            table_name: table_name.to_string(),
            unique: false,
            global: false,
            index_method: Some("btree".into()),
            columns: vec!["id".into()],
            tablespace: None,
            where_clause: None,
            constraint: None,
            location: loc_in(file),
        })
    }

    fn table_access_edge(file: &str) -> crate::graph::Edge {
        crate::graph::Edge::TableAccess {
            flow_kind: crate::graph::DataFlowKind::DmlAccess,
            modes: crate::graph::AccessMode::Read,
            write_kinds: std::collections::HashSet::new(),
            location: loc_in(file),
            column_analysis: crate::graph::ColumnDataSlot::Empty,
        }
    }

    fn proc_table_index_graph(
        index_file: &str,
    ) -> (
        crate::graph::CodeGraph,
        petgraph::graph::NodeIndex,
        petgraph::graph::NodeIndex,
        petgraph::graph::NodeIndex,
    ) {
        let mut graph = crate::graph::CodeGraph::new();
        let proc = add_proc_in(&mut graph, "create_order", "proc.sql");
        let table = add_table_in(&mut graph, "t_users", "table.sql");
        let index = add_index_in(&mut graph, "idx_users", "t_users", index_file);
        graph.add_edge(proc, table, table_access_edge("proc.sql"));
        graph.add_edge(
            index,
            table,
            crate::graph::Edge::IndexesTable {
                location: loc_in(index_file),
            },
        );
        (graph, proc, table, index)
    }

    fn files_contain(files: &[(PathBuf, Vec<String>)], path: &str) -> bool {
        files.iter().any(|(p, _)| p.to_string_lossy() == path)
    }

    fn labels_in<'a>(files: &'a [(PathBuf, Vec<String>)], path: &str) -> Vec<&'a str> {
        files
            .iter()
            .find(|(p, _)| p.to_string_lossy() == path)
            .map(|(_, labels)| labels.iter().map(String::as_str).collect())
            .unwrap_or_default()
    }

    #[test]
    fn collect_chain_files_omits_separate_index_file_by_default() {
        let (graph, proc, _table, _index) = proc_table_index_graph("index.sql");
        let (chain, _) = trace_chain(&graph, proc, 1, usize::MAX, true);
        let files = collect_chain_files(&chain, &graph, false);

        assert!(files_contain(&files, "proc.sql"));
        assert!(files_contain(&files, "table.sql"));
        assert!(
            !files_contain(&files, "index.sql"),
            "default --files is call-chain only; index.sql must stay out: {files:?}"
        );
    }

    #[test]
    fn collect_chain_files_includes_separate_index_file_with_related_ddl() {
        let (graph, proc, _table, _index) = proc_table_index_graph("index.sql");
        let (chain, _) = trace_chain(&graph, proc, 1, usize::MAX, true);
        let files = collect_chain_files(&chain, &graph, true);

        assert!(
            files_contain(&files, "index.sql"),
            "related-ddl must attach IndexesTable satellites: {files:?}"
        );
        let idx_labels = labels_in(&files, "index.sql");
        assert!(
            idx_labels.iter().any(|l| l.contains("idx_users")),
            "index.sql should list the index node, got {idx_labels:?}"
        );
    }

    #[test]
    fn collect_chain_files_related_ddl_same_file_adds_index_label_not_path() {
        let (graph, proc, _table, _index) = proc_table_index_graph("table.sql");
        let (chain, _) = trace_chain(&graph, proc, 1, usize::MAX, true);
        let files = collect_chain_files(&chain, &graph, true);

        assert_eq!(
            files.len(),
            2,
            "index sharing table.sql must not add a third path: {files:?}"
        );
        let table_labels = labels_in(&files, "table.sql");
        assert!(
            table_labels.iter().any(|l| l.contains("t_users")),
            "table.sql should still list the table, got {table_labels:?}"
        );
        assert!(
            table_labels.iter().any(|l| l.contains("idx_users")),
            "table.sql should also list the co-located index, got {table_labels:?}"
        );
    }

    #[test]
    fn should_aggregate_parallel_edge_labels_into_one_bracket() {
        // proc → table with both TableAccess[Read] and AnchorsOn edges
        // (parallel edges on the same node pair, e.g. `%TYPE` anchor + SELECT).
        let mut graph = crate::graph::CodeGraph::new();
        let proc = add_proc_node(&mut graph, "proc_a");
        let table = add_table_node(&mut graph, "par_sys_purchase");

        graph.add_edge(
            proc,
            table,
            crate::graph::Edge::TableAccess {
                flow_kind: crate::graph::DataFlowKind::DmlAccess,
                modes: crate::graph::AccessMode::Read,
                write_kinds: std::collections::HashSet::new(),
                column_analysis: crate::graph::ColumnDataSlot::Empty,
                location: make_loc(),
            },
        );
        graph.add_edge(
            proc,
            table,
            crate::graph::Edge::AnchorsOn {
                kind: crate::parser::AnchorKind::PercentType,
                column: Some("purchase_days".into()),
                site: crate::parser::AnchorSite::Variable,
                location: make_loc(),
            },
        );

        let label = edge_label_for(&graph, proc, table);
        assert_eq!(
            label.as_deref(),
            Some("[R,T]"),
            "parallel TableAccess[Read] + AnchorsOn edges must aggregate into one bracket"
        );
    }

    #[test]
    fn collect_chain_files_related_ddl_includes_synonym_and_trigger_files() {
        let (mut graph, proc, table, _index) = proc_table_index_graph("index.sql");
        let syn = graph.add_node(crate::graph::Node::Synonym {
            schema: None,
            name: "s_users".into(),
            target_schema: None,
            target_name: "t_users".into(),
            location: loc_in("synonym.sql"),
        });
        graph.add_edge(
            syn,
            table,
            crate::graph::Edge::AliasesObject {
                location: loc_in("synonym.sql"),
            },
        );
        graph.add_node(crate::graph::Node::Trigger {
            name: "trg_users".into(),
            table: vec!["t_users".into()],
            location: loc_in("trigger.sql"),
        });
        graph.add_node(crate::graph::Node::Trigger {
            name: "trg_other".into(),
            table: vec!["t_other".into()],
            location: loc_in("other_trigger.sql"),
        });

        let (chain, _) = trace_chain(&graph, proc, 1, usize::MAX, true);
        let files = collect_chain_files(&chain, &graph, true);

        assert!(files_contain(&files, "synonym.sql"), "{files:?}");
        assert!(files_contain(&files, "trigger.sql"), "{files:?}");
        assert!(
            !files_contain(&files, "other_trigger.sql"),
            "trigger on a table not in the chain must stay out: {files:?}"
        );
    }

    #[test]
    fn collect_chain_files_related_ddl_on_table_target_includes_indexes() {
        let (graph, _proc, table, _index) = proc_table_index_graph("index.sql");
        let (chain, _) = trace_chain(&graph, table, 1, usize::MAX, true);
        let files = collect_chain_files(&chain, &graph, true);

        assert!(
            files_contain(&files, "index.sql"),
            "detail on the table itself should still attach satellite index files: {files:?}"
        );
    }

    #[test]
    fn collect_chain_files_related_ddl_depth_zero_proc_has_no_table_satellites() {
        let (graph, proc, _table, _index) = proc_table_index_graph("index.sql");
        let (chain, _) = trace_chain(&graph, proc, 0, usize::MAX, true);
        let files = collect_chain_files(&chain, &graph, true);

        assert!(files_contain(&files, "proc.sql"));
        assert!(
            !files_contain(&files, "index.sql"),
            "depth 0 has no table in the chain, so no index satellites: {files:?}"
        );
        assert!(
            !files_contain(&files, "table.sql"),
            "depth 0 should not list the table file either: {files:?}"
        );
    }

    #[test]
    fn collect_chain_files_related_ddl_does_not_pull_dependent_views() {
        let (mut graph, proc, table, _index) = proc_table_index_graph("index.sql");
        let view = graph.add_node(crate::graph::Node::View {
            schema: None,
            name: "v_users".into(),
            explicit: true,
            system: false,
            location: Some(loc_in("view.sql")),
            columns: Box::new(vec![]),
            ddl_source: None,
        });
        graph.add_edge(
            view,
            table,
            crate::graph::Edge::DependsOn {
                location: loc_in("view.sql"),
                column_analysis: crate::graph::ColumnDataSlot::Empty,
            },
        );

        let (chain, _) = trace_chain(&graph, proc, 1, usize::MAX, true);
        let files = collect_chain_files(&chain, &graph, true);

        assert!(
            !files_contain(&files, "view.sql"),
            "dependent views are impact, not satellite DDL: {files:?}"
        );
    }

    #[test]
    fn should_keep_single_edge_label_unchanged() {
        // Regression lock: single-edge cases must keep producing exactly the
        // same label as before aggregation was introduced.

        // TableAccess[Read] only → [R]
        let mut g1 = crate::graph::CodeGraph::new();
        let proc1 = add_proc_node(&mut g1, "proc_r");
        let table1 = add_table_node(&mut g1, "t_read");
        g1.add_edge(
            proc1,
            table1,
            crate::graph::Edge::TableAccess {
                flow_kind: crate::graph::DataFlowKind::DmlAccess,
                modes: crate::graph::AccessMode::Read,
                write_kinds: std::collections::HashSet::new(),
                column_analysis: crate::graph::ColumnDataSlot::Empty,
                location: make_loc(),
            },
        );
        assert_eq!(edge_label_for(&g1, proc1, table1).as_deref(), Some("[R]"));

        // DirectCall (default scope: IntraPackage) only → [intra]
        let mut g2 = crate::graph::CodeGraph::new();
        let a = add_proc_node(&mut g2, "a");
        let b = add_proc_node(&mut g2, "b");
        g2.add_edge(
            a,
            b,
            crate::graph::Edge::DirectCall {
                scope: crate::graph::CallScope::IntraPackage,
                location: make_loc(),
            },
        );
        assert_eq!(edge_label_for(&g2, a, b).as_deref(), Some("[intra]"));

        // AnchorsOn only → [T]
        let mut g3 = crate::graph::CodeGraph::new();
        let proc3 = add_proc_node(&mut g3, "proc_t");
        let table3 = add_table_node(&mut g3, "t_anchor");
        g3.add_edge(
            proc3,
            table3,
            crate::graph::Edge::AnchorsOn {
                kind: crate::parser::AnchorKind::PercentType,
                column: None,
                site: crate::parser::AnchorSite::Param,
                location: make_loc(),
            },
        );
        assert_eq!(edge_label_for(&g3, proc3, table3).as_deref(), Some("[T]"));
    }

    #[test]
    fn should_dedupe_and_keep_first_seen_order() {
        // Two equivalent TableAccess[Read] edges collapse to a single "R".
        let mut graph = crate::graph::CodeGraph::new();
        let proc = add_proc_node(&mut graph, "proc_dup");
        let table = add_table_node(&mut graph, "t_dup");

        graph.add_edge(
            proc,
            table,
            crate::graph::Edge::TableAccess {
                flow_kind: crate::graph::DataFlowKind::DmlAccess,
                modes: crate::graph::AccessMode::Read,
                write_kinds: std::collections::HashSet::new(),
                column_analysis: crate::graph::ColumnDataSlot::Empty,
                location: make_loc(),
            },
        );
        graph.add_edge(
            proc,
            table,
            crate::graph::Edge::TableAccess {
                flow_kind: crate::graph::DataFlowKind::DmlAccess,
                modes: crate::graph::AccessMode::Read,
                write_kinds: std::collections::HashSet::new(),
                column_analysis: crate::graph::ColumnDataSlot::Empty,
                location: make_loc(),
            },
        );
        // A distinct AnchorsOn edge should still be appended after the
        // deduped TableAccess label, preserving first-seen order.
        graph.add_edge(
            proc,
            table,
            crate::graph::Edge::AnchorsOn {
                kind: crate::parser::AnchorKind::PercentType,
                column: Some("col".into()),
                site: crate::parser::AnchorSite::Variable,
                location: make_loc(),
            },
        );

        let label = edge_label_for(&graph, proc, table);
        assert_eq!(
            label.as_deref(),
            Some("[R,T]"),
            "duplicate TableAccess[Read] labels must collapse to one 'R', \
             followed by the distinct AnchorsOn 'T' in first-seen order"
        );
    }

    #[test]
    fn should_aggregate_three_parallel_edge_kinds() {
        // Three distinct edge kinds on the same node pair — TableAccess[Read],
        // AnchorsOn, and DependsOn — added in that order, must all survive
        // aggregation in creation order: "[R,T,depends_on]".
        let mut graph = crate::graph::CodeGraph::new();
        let proc = add_proc_node(&mut graph, "proc_triple");
        let table = add_table_node(&mut graph, "t_triple");

        graph.add_edge(
            proc,
            table,
            crate::graph::Edge::TableAccess {
                flow_kind: crate::graph::DataFlowKind::DmlAccess,
                modes: crate::graph::AccessMode::Read,
                write_kinds: std::collections::HashSet::new(),
                column_analysis: crate::graph::ColumnDataSlot::Empty,
                location: make_loc(),
            },
        );
        graph.add_edge(
            proc,
            table,
            crate::graph::Edge::AnchorsOn {
                kind: crate::parser::AnchorKind::PercentType,
                column: Some("col".into()),
                site: crate::parser::AnchorSite::Variable,
                location: make_loc(),
            },
        );
        graph.add_edge(
            proc,
            table,
            crate::graph::Edge::DependsOn {
                location: make_loc(),
                column_analysis: crate::graph::ColumnDataSlot::Empty,
            },
        );

        let label = edge_label_for(&graph, proc, table);
        assert_eq!(
            label.as_deref(),
            Some("[R,T,depends_on]"),
            "three distinct parallel edge kinds must all appear in creation order"
        );
    }

    fn add_anchor(
        graph: &mut crate::graph::CodeGraph,
        from: petgraph::graph::NodeIndex,
        to: petgraph::graph::NodeIndex,
        column: Option<&str>,
        kind: crate::parser::AnchorKind,
        site: crate::parser::AnchorSite,
    ) {
        graph.add_edge(
            from,
            to,
            crate::graph::Edge::AnchorsOn {
                kind,
                column: column.map(str::to_string),
                site,
                location: make_loc(),
            },
        );
    }

    fn add_read(
        graph: &mut crate::graph::CodeGraph,
        from: petgraph::graph::NodeIndex,
        to: petgraph::graph::NodeIndex,
    ) {
        graph.add_edge(
            from,
            to,
            crate::graph::Edge::TableAccess {
                flow_kind: crate::graph::DataFlowKind::DmlAccess,
                modes: crate::graph::AccessMode::Read,
                write_kinds: std::collections::HashSet::new(),
                column_analysis: crate::graph::ColumnDataSlot::Empty,
                location: make_loc(),
            },
        );
    }

    #[test]
    fn should_keep_single_column_anchor_as_bare_t() {
        let mut graph = crate::graph::CodeGraph::new();
        let proc = add_proc_node(&mut graph, "proc_one");
        let table = add_table_node(&mut graph, "par_sys_purchase");
        add_anchor(
            &mut graph,
            proc,
            table,
            Some("purchase_days"),
            crate::parser::AnchorKind::PercentType,
            crate::parser::AnchorSite::Variable,
        );
        assert_eq!(edge_label_for(&graph, proc, table).as_deref(), Some("[T]"));

        // Read is added after the anchor, so creation order puts T before R.
        add_read(&mut graph, proc, table);
        assert_eq!(
            edge_label_for(&graph, proc, table).as_deref(),
            Some("[T,R]")
        );
    }

    #[test]
    fn should_keep_bare_t_when_same_column_has_two_sites() {
        let mut graph = crate::graph::CodeGraph::new();
        let proc = add_proc_node(&mut graph, "proc_sites");
        let table = add_table_node(&mut graph, "par_sys_purchase");
        add_read(&mut graph, proc, table);
        add_anchor(
            &mut graph,
            proc,
            table,
            Some("purchase_days"),
            crate::parser::AnchorKind::PercentType,
            crate::parser::AnchorSite::ReturnType,
        );
        add_anchor(
            &mut graph,
            proc,
            table,
            Some("purchase_days"),
            crate::parser::AnchorKind::PercentType,
            crate::parser::AnchorSite::Variable,
        );
        assert_eq!(
            edge_label_for(&graph, proc, table).as_deref(),
            Some("[R,T]")
        );
    }

    #[test]
    fn should_keep_multi_column_anchors_as_bare_t() {
        let mut graph = crate::graph::CodeGraph::new();
        let proc = add_proc_node(&mut graph, "proc_log");
        let table = add_table_node(&mut graph, "db_log");
        for col in ["proc_name", "step_no", "sql_txt", "sql_param"] {
            add_anchor(
                &mut graph,
                proc,
                table,
                Some(col),
                crate::parser::AnchorKind::PercentType,
                crate::parser::AnchorSite::Variable,
            );
        }
        assert_eq!(edge_label_for(&graph, proc, table).as_deref(), Some("[T]"));
    }

    #[test]
    fn should_keep_one_t_among_other_edge_labels() {
        let mut graph = crate::graph::CodeGraph::new();
        let proc = add_proc_node(&mut graph, "proc_pos");
        let table = add_table_node(&mut graph, "t_pos");
        add_read(&mut graph, proc, table);
        add_anchor(
            &mut graph,
            proc,
            table,
            Some("a"),
            crate::parser::AnchorKind::PercentType,
            crate::parser::AnchorSite::Variable,
        );
        add_anchor(
            &mut graph,
            proc,
            table,
            Some("b"),
            crate::parser::AnchorKind::PercentType,
            crate::parser::AnchorSite::Variable,
        );
        graph.add_edge(
            proc,
            table,
            crate::graph::Edge::DependsOn {
                location: make_loc(),
                column_analysis: crate::graph::ColumnDataSlot::Empty,
            },
        );
        assert_eq!(
            edge_label_for(&graph, proc, table).as_deref(),
            Some("[R,T,depends_on]")
        );

        let mut graph = crate::graph::CodeGraph::new();
        let proc = add_proc_node(&mut graph, "proc_pos2");
        let table = add_table_node(&mut graph, "t_pos2");
        add_anchor(
            &mut graph,
            proc,
            table,
            Some("a"),
            crate::parser::AnchorKind::PercentType,
            crate::parser::AnchorSite::Variable,
        );
        add_anchor(
            &mut graph,
            proc,
            table,
            Some("b"),
            crate::parser::AnchorKind::PercentType,
            crate::parser::AnchorSite::Variable,
        );
        add_read(&mut graph, proc, table);
        assert_eq!(
            edge_label_for(&graph, proc, table).as_deref(),
            Some("[T,R]")
        );
    }

    fn direct_call(
        graph: &mut crate::graph::CodeGraph,
        from: petgraph::graph::NodeIndex,
        to: petgraph::graph::NodeIndex,
    ) {
        graph.add_edge(
            from,
            to,
            crate::graph::Edge::DirectCall {
                scope: crate::graph::CallScope::IntraPackage,
                location: make_loc(),
            },
        );
    }

    #[test]
    fn should_collapse_parallel_callees_to_one_row_in_first_seen_order() {
        let mut graph = crate::graph::CodeGraph::new();
        let p = add_proc_node(&mut graph, "p");
        let b = add_proc_node(&mut graph, "b");
        let a = add_proc_node(&mut graph, "a");
        direct_call(&mut graph, p, b);
        direct_call(&mut graph, p, a);
        direct_call(&mut graph, p, b);

        let (chain, _) = trace_chain(&graph, p, 1, usize::MAX, true);
        assert_eq!(chain.callees.len(), 2);
        assert_eq!(chain.callees[0].idx, b);
        assert_eq!(chain.callees[1].idx, a);
    }

    #[test]
    fn should_collapse_parallel_incoming_anchors_to_one_caller() {
        let mut graph = crate::graph::CodeGraph::new();
        let proc = add_proc_node(&mut graph, "proc_in");
        let table = add_table_node(&mut graph, "t_in");
        add_anchor(
            &mut graph,
            proc,
            table,
            Some("c1"),
            crate::parser::AnchorKind::PercentType,
            crate::parser::AnchorSite::Variable,
        );
        add_anchor(
            &mut graph,
            proc,
            table,
            Some("c2"),
            crate::parser::AnchorKind::PercentType,
            crate::parser::AnchorSite::Variable,
        );

        let (chain, _) = trace_chain(&graph, table, 1, usize::MAX, true);
        assert_eq!(chain.callers.len(), 1);
        assert_eq!(chain.callers[0].idx, proc);
        assert_eq!(chain.callers[0].edge_label.as_deref(), Some("[T]"));
    }

    #[test]
    fn should_keep_node_reached_from_two_parents() {
        let mut graph = crate::graph::CodeGraph::new();
        let root = add_proc_node(&mut graph, "root");
        let a = add_proc_node(&mut graph, "a");
        let b = add_proc_node(&mut graph, "b");
        let c = add_proc_node(&mut graph, "c");
        direct_call(&mut graph, root, a);
        direct_call(&mut graph, root, b);
        direct_call(&mut graph, a, c);
        direct_call(&mut graph, b, c);

        let (chain, _) = trace_chain(&graph, root, 2, usize::MAX, true);
        assert_eq!(chain.callees.len(), 2);
        assert!(
            chain
                .callees
                .iter()
                .all(|n| n.children.len() == 1 && n.children[0].idx == c),
            "each parent must keep its own edge to C"
        );
    }

    #[test]
    fn should_not_count_parallel_edges_as_extra_neighbors_when_truncated() {
        let mut graph = crate::graph::CodeGraph::new();
        let a = add_proc_node(&mut graph, "a");
        let b = add_proc_node(&mut graph, "b");
        let c = add_proc_node(&mut graph, "c");
        let d = add_proc_node(&mut graph, "d");
        direct_call(&mut graph, a, b);
        direct_call(&mut graph, b, d);
        direct_call(&mut graph, b, c);
        direct_call(&mut graph, b, c);
        direct_call(&mut graph, b, c);

        let (chain, _) = trace_chain(&graph, a, 3, 2, true);
        assert_eq!(chain.callees.len(), 1);
        let b_node = &chain.callees[0];
        assert_eq!(b_node.idx, b);
        assert_eq!(b_node.children.len(), 1);
        assert_eq!(b_node.children[0].idx, c);
        assert_eq!(b_node.more_count, 1);
        assert!(b_node.has_more);
    }

    #[test]
    fn should_not_spend_node_budget_on_duplicate_edges() {
        let mut graph = crate::graph::CodeGraph::new();
        let g = add_proc_node(&mut graph, "g");
        let p = add_proc_node(&mut graph, "p");
        let a = add_proc_node(&mut graph, "a");
        let b = add_proc_node(&mut graph, "b");
        direct_call(&mut graph, g, p);
        direct_call(&mut graph, p, a);
        direct_call(&mut graph, p, a);
        direct_call(&mut graph, p, b);
        direct_call(&mut graph, p, b);

        // P plus two unique children. Four edges out of P must not eat the budget.
        let (chain, _) = trace_chain(&graph, g, 2, 3, true);
        assert_eq!(chain.callees.len(), 1);
        let p_node = &chain.callees[0];
        assert_eq!(p_node.idx, p);
        assert_eq!(p_node.children.len(), 2);
        assert!(!p_node.has_more);
        assert_eq!(p_node.more_count, 0);
    }

    #[test]
    fn should_emit_one_path_for_a_neighbor_with_parallel_edges() {
        let mut graph = crate::graph::CodeGraph::new();
        let proc = add_proc_node(&mut graph, "proc_path");
        let table = add_table_node(&mut graph, "db_log");
        for col in ["proc_name", "step_no", "sql_txt"] {
            add_anchor(
                &mut graph,
                proc,
                table,
                Some(col),
                crate::parser::AnchorKind::PercentType,
                crate::parser::AnchorSite::Variable,
            );
        }

        let (chain, _) = trace_chain(&graph, proc, 1, usize::MAX, true);
        let rendered = format_chain_paths(&chain, &graph);
        let callees = rendered
            .split("── CALLEES (")
            .nth(1)
            .unwrap_or_else(|| panic!("missing CALLEES header:\n{rendered}"));
        assert!(
            callees.starts_with("1 paths)"),
            "parallel edges must not become extra paths: {callees}"
        );
        let name = "table:sch.db_log";
        assert_eq!(
            callees.matches(name).count(),
            1,
            "table display name must appear once: {callees}"
        );
    }
}
