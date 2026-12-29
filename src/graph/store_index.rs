//! Issue #202 Tier 5 §11.5-1 (5b-1): the two resident query-side index layers.
//!
//! `save_bincode` appends two derived sections to the v20 envelope so a query
//! process can stay resident on summaries alone instead of hydrating the whole
//! graph (clause 4 of #202):
//!
//! - **Symbol summary** (tag 8): every node's lowercased `NodeKey`, type tag,
//!   schema, dense node index, and — for flushed carriers — the canonical
//!   `SidecarRef` so a hit's body is a direct pread into the records container.
//! - **Adjacency summary** (tag 9): a CSR over dense node indices cataloging
//!   each node's in/out neighbours *and* their edge slots. Neighbours ride
//!   along because the GRAPH section is still one blob until 4d-2 splits the
//!   skeleton; the slots are what a skeleton read will address later.
//!
//! The layers are pure projections of the graph captured at save time, so an
//! inline write-back that mutates the graph before the next save can never
//! strand them (the §9.3 discipline). `STORE_VERSION` stays 20: the envelope
//! contract is "never renumber, only append", and a reader predating 5b-1
//! skips the new tags positionally.

use crate::graph::sidecar::SidecarRef;
use petgraph::visit::EdgeRef;
use serde::{Deserialize, Serialize};

/// One node's entry in the symbol summary (§11.5-1 layer ①).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolSummaryEntry {
    /// `NodeKey::from_node(...).to_string()` — already lowercase (§11.4-2).
    pub key: String,
    /// `node_type_tag` short name ("proc", "func", "table", …).
    pub kind: String,
    /// Lowered schema when the node carries one.
    pub schema: Option<String>,
    /// Dense petgraph node index — the hydration address into the GRAPH section.
    pub idx: u32,
    /// Canonical body ref when the slot was flushed to the records container.
    /// `None` means the body (if any) is inline and needs the GRAPH section.
    pub body: Option<SidecarRef>,
}

/// Symbol summary section payload: entries sorted by `(key, idx)` plus the
/// inverse permutation so an idx → entry lookup is O(1) (adjacency answers
/// need names, and names must not cost a scan).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SymbolSummarySection {
    pub entries: Vec<SymbolSummaryEntry>,
    /// `ordinal_by_idx[i]` is the position in `entries` of the node with
    /// dense index `i`. Covers every node, so its length is the node count.
    pub ordinal_by_idx: Vec<u32>,
}

/// Adjacency summary section payload (§11.5-1 layer ②): CSR over dense node
/// indices. For node `i`, its in-neighbours are `in_nodes[in_offsets[i] ..
/// in_offsets[i+1]]` with the cataloged edge slots alongside; per-node lists
/// are sorted by edge slot so the layout is deterministic. Degrees are
/// `offset[i+1] - offset[i]` — never stored twice.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AdjacencySummarySection {
    pub in_nodes: Vec<u32>,
    pub in_edges: Vec<u32>,
    pub out_nodes: Vec<u32>,
    pub out_edges: Vec<u32>,
    /// Length is `node_count + 1` on each side.
    pub in_offsets: Vec<u32>,
    pub out_offsets: Vec<u32>,
}

/// Layer ① capture: one entry per node, sorted, with the idx permutation.
pub fn build_symbol_summary(graph: &crate::graph::CodeGraph) -> SymbolSummarySection {
    use crate::graph::store::extract_schema;
    use crate::graph::{BodySqlSlot, Node};

    let mut entries: Vec<SymbolSummaryEntry> = graph
        .node_indices()
        .map(|idx| {
            let node = &graph[idx];
            let body = match node {
                Node::Procedure { body_sql, .. } | Node::Function { body_sql, .. } => {
                    match body_sql {
                        BodySqlSlot::Stored { sidecar, .. } => Some(*sidecar),
                        _ => None,
                    }
                }
                _ => None,
            };
            SymbolSummaryEntry {
                key: crate::graph::key::NodeKey::from_node(node).to_string(),
                kind: crate::graph::node_type_tag(node).to_string(),
                schema: extract_schema(node).map(str::to_lowercase),
                idx: idx.index() as u32,
                body,
            }
        })
        .collect();
    entries.sort_by(|a, b| a.key.cmp(&b.key).then(a.idx.cmp(&b.idx)));
    let mut ordinal_by_idx = vec![u32::MAX; graph.node_count()];
    for (pos, entry) in entries.iter().enumerate() {
        ordinal_by_idx[entry.idx as usize] = pos as u32;
    }
    SymbolSummarySection {
        entries,
        ordinal_by_idx,
    }
}

fn catalog(
    graph: &crate::graph::CodeGraph,
    idx: petgraph::graph::NodeIndex,
    dir: petgraph::Direction,
) -> Vec<(u32, u32)> {
    let mut slots: Vec<(u32, u32)> = graph
        .edges_directed(idx, dir)
        .map(|e| {
            let other = match dir {
                petgraph::Direction::Outgoing => e.target(),
                petgraph::Direction::Incoming => e.source(),
            };
            (e.id().index() as u32, other.index() as u32)
        })
        .collect();
    slots.sort_unstable();
    slots
}

/// Layer ② capture: CSR of both directions over every dense node index.
pub fn build_adjacency_summary(graph: &crate::graph::CodeGraph) -> AdjacencySummarySection {
    let mut out = AdjacencySummarySection {
        in_offsets: Vec::with_capacity(graph.node_count() + 1),
        out_offsets: Vec::with_capacity(graph.node_count() + 1),
        ..Default::default()
    };
    out.in_offsets.push(0);
    out.out_offsets.push(0);
    for idx in graph.node_indices() {
        for (edge, other) in catalog(graph, idx, petgraph::Direction::Incoming) {
            out.in_edges.push(edge);
            out.in_nodes.push(other);
        }
        for (edge, other) in catalog(graph, idx, petgraph::Direction::Outgoing) {
            out.out_edges.push(edge);
            out.out_nodes.push(other);
        }
        out.in_offsets.push(out.in_nodes.len() as u32);
        out.out_offsets.push(out.out_nodes.len() as u32);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::store::{GraphStore, STORE_VERSION};
    use crate::graph::{BodySqlSlot, CodeGraph, Node, RoutineId, RoutineKind, SourceLocation};
    use petgraph::graph::NodeIndex;
    use std::sync::Arc;
    use tempfile::TempDir;

    fn frag(sql_text: &str, line: usize) -> crate::graph::ProcedureBodySql {
        crate::graph::ProcedureBodySql {
            sql_text: sql_text.to_string(),
            kind: "select".to_string(),
            line: Some(line),
        }
    }

    /// Same graph shape as the 5b-1 emission test: 4 nodes, 2 edges, two
    /// flushed body carriers and one empty-body non-carrier.
    fn save_fixture(dir: &TempDir) -> std::path::PathBuf {
        use crate::graph::{DataFlowKind, Edge};
        let path = dir.path().join("store.bincode");
        let loc = SourceLocation {
            file: Arc::new(std::path::PathBuf::from("s.sql")),
            line: 1,
        };
        let mut graph = CodeGraph::new();
        graph.add_node(Node::Procedure {
            id: RoutineId {
                schema: Some("APP".to_string()),
                package: None,
                name: "P_CALLER".to_string(),
                kind: RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: BodySqlSlot::Inline(vec![
                frag("call app.pkg.p_callee()", 1),
                frag("select 1", 2),
            ]),
        });
        graph.add_node(Node::Procedure {
            id: RoutineId {
                schema: Some("APP".to_string()),
                package: Some("PKG".to_string()),
                name: "P_CALLEE".to_string(),
                kind: RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: BodySqlSlot::Inline(vec![frag("select x from app.orders for update", 1)]),
        });
        graph.add_node(Node::Function {
            id: RoutineId {
                schema: None,
                package: None,
                name: "free_fn".to_string(),
                kind: RoutineKind::Function,
            },
            location: loc.clone(),
            partial: false,
            body_sql: BodySqlSlot::Inline(vec![]),
        });
        graph.add_node(Node::Trigger {
            name: "TG_ORDERS".to_string(),
            table: vec!["app.orders".to_string()],
            location: loc.clone(),
        });
        graph.add_edge(
            NodeIndex::new(0),
            NodeIndex::new(1),
            Edge::CallsProcedure { location: loc.clone() },
        );
        graph.add_edge(
            NodeIndex::new(2),
            NodeIndex::new(1),
            Edge::TableAccess {
                flow_kind: DataFlowKind::DmlAccess,
                modes: crate::graph::AccessMode::empty(),
                write_kinds: Default::default(),
                location: loc,
                column_analysis: Default::default(),
            },
        );
        let mut store = GraphStore::from_graph("resident", graph);
        store.save_bincode(&path).unwrap();
        path
    }

    /// 5b-1 Red (§11.5-1): the resident view loads META + the two summary
    /// sections only — a wrecked GRAPH payload must not be noticed — and answers
    /// name/adjacency/body-address queries from the layers alone.
    #[test]
    fn should_load_resident_indexes_without_decoding_the_graph_section() {
        use crate::graph::store_envelope::SectionTable;

        let dir = TempDir::new().unwrap();
        let path = save_fixture(&dir);
        let view = ResidentIndexes::load(&path).expect("fresh store serves resident indexes");
        assert_eq!(view.meta.project_name, "resident");
        assert_eq!(view.symbols.entries.len(), 4);
        assert_eq!(view.meta.version, STORE_VERSION);

        // --- lookups ---
        let hit = view
            .lookup_key("PROC:APP.P_CALLER")
            .expect("lookup is case-insensitive over the lowercase keys");
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].idx, 0);
        assert_eq!(hit[0].kind, "proc");
        assert_eq!(hit[0].schema.as_deref(), Some("app"));
        assert!(view.lookup_key("proc:app.nope").is_none());
        let procs = view.by_prefix("proc:app.");
        assert_eq!(procs.len(), 2);
        assert_eq!(view.entry(1).unwrap().key, "proc:app.pkg.p_callee");
        let callers: Vec<(u32, u32)> = view.in_neighbors(1).collect();
        assert_eq!(callers, vec![(0, 0), (2, 1)]);
        let callees: Vec<(u32, u32)> = view.out_neighbors(0).collect();
        assert_eq!(callees, vec![(1, 0)]);
        assert_eq!(view.in_degree(1), 2);
        assert_eq!(view.out_degree(1), 0);
        assert_eq!(view.in_degree(3), 0);

        // --- the symbol body ref hydrates straight from the records container ---
        let sidecar = view.meta.sidecar.expect("fixture flushed bodies");
        let reader = crate::graph::sidecar::SidecarReader::open(
            &path,
            sidecar.generation,
            &sidecar.digest,
        )
        .unwrap();
        let body_ref = view.entry(0).unwrap().body.expect("carrier 0 has a canonical ref");
        let fragments: Vec<crate::graph::ProcedureBodySql> = reader.read(&body_ref).unwrap();
        assert_eq!(
            fragments.iter().map(|f| f.sql_text.as_str()).collect::<Vec<_>>(),
            vec!["call app.pkg.p_callee()", "select 1"],
            "the summary ref addresses the exact body without touching GRAPH"
        );

        // --- zero-read proof: wreck every byte of the GRAPH section payload ---
        let bytes = std::fs::read(&path).unwrap();
        let table = SectionTable::parse(&bytes, STORE_VERSION).unwrap();
        let graph_entry = table
            .entries
            .iter()
            .find(|e| e.tag == crate::graph::store_envelope::SECTION_GRAPH)
            .unwrap();
        let mut wrecked = bytes.clone();
        for b in wrecked
            [graph_entry.offset as usize..(graph_entry.offset + graph_entry.len) as usize]
            .iter_mut()
        {
            *b ^= 0xFF;
        }
        std::fs::write(&path, &wrecked).unwrap();
        let view = ResidentIndexes::load(&path)
            .expect("skipped sections are never read, so a wrecked GRAPH is invisible");
        assert_eq!(view.symbols.entries.len(), 4);

        // --- the wanted sections are still crc-gated ---
        let table = SectionTable::parse(&wrecked, STORE_VERSION).unwrap();
        let sym_entry = table
            .entries
            .iter()
            .find(|e| e.tag == crate::graph::store_envelope::SECTION_SYMBOL_SUMMARY)
            .unwrap();
        let mut wrecked2 = wrecked.clone();
        wrecked2[sym_entry.offset as usize + 8] ^= 0xA5;
        std::fs::write(&path, &wrecked2).unwrap();
        let err = ResidentIndexes::load(&path)
            .expect_err("a wrecked wanted section must fail its digest gate");
        assert!(err.to_string().contains("crc"), "{err}");

        // --- a store predating the layers is refused, not half-served ---
        let mut renamed = wrecked.clone();
        let adj_entry = table
            .entries
            .iter()
            .find(|e| e.tag == crate::graph::store_envelope::SECTION_ADJACENCY_SUMMARY)
            .unwrap();
        let adj_at = SectionTable::entry_offset(
            table
                .entries
                .iter()
                .position(|e| e.tag == crate::graph::store_envelope::SECTION_ADJACENCY_SUMMARY)
                .unwrap(),
        );
        renamed[adj_at..adj_at + 4].copy_from_slice(&20u32.to_le_bytes());
        std::fs::write(&path, &renamed).unwrap();
        let err =
            ResidentIndexes::load(&path).expect_err("a missing adjacency layer must not load");
        assert!(
            err.to_string().contains("adjacency"),
            "the refusal names the missing layer: {err}"
        );
        assert!(adj_entry.len > 0);

        // --- a pre-envelope (legacy stream) file is refused ---
        let dir2 = TempDir::new().unwrap();
        let legacy = dir2.path().join("store.bincode");
        let mut junk = b"CWEBSTAR".to_vec();
        junk.extend_from_slice(&[7u8; 2048]);
        std::fs::write(&legacy, &junk).unwrap();
        assert!(ResidentIndexes::load(&legacy).is_err());
    }
}
