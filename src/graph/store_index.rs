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

/// The query-side resident view (§11.5-1): META plus the two summary layers,
/// read through `LoadProfile::serving()`. Everything else — GRAPH, MANIFEST,
/// the eager maps — is skipped positionally and never read, so the process
/// footprint is the index slope, not the store size (clause 4 of #202).
#[derive(Debug, Clone)]
pub struct ResidentIndexes {
    pub meta: crate::graph::store_envelope::MetaSection,
    pub symbols: SymbolSummarySection,
    pub adjacency: AdjacencySummarySection,
}

fn prefix_upper(prefix: &str) -> Option<String> {
    let mut bytes = prefix.as_bytes().to_vec();
    while let Some(&last) = bytes.last() {
        if last < 0xFF {
            let mut bumped = bytes;
            let cut = bumped.len() - 1;
            bumped[cut] = last + 1;
            return String::from_utf8(bumped).ok();
        }
        bytes.pop();
    }
    None
}

impl ResidentIndexes {
    /// Load only the serving sections. A store predating either layer (or the
    /// v20 envelope itself) is refused loudly — a half-populated view that
    /// silently answers "no callers" is the failure mode this guards.
    pub fn load(path: &std::path::Path) -> crate::error::Result<Self> {
        use crate::graph::store::GraphStore;
        use crate::graph::store::STORE_VERSION;
        use crate::graph::store_envelope::{
            LoadProfile, MetaSection, SectionTable, HEADER_LEN, MAX_SECTIONS,
            SECTION_ADJACENCY_SUMMARY, SECTION_META, SECTION_SYMBOL_SUMMARY, TABLE_ENTRY_LEN,
        };
        use std::io::Read;

        let err = |message: String| crate::error::CodeWebError::ExportError { message };
        let io_err = |e: std::io::Error| crate::error::CodeWebError::FileRead {
            path: path.to_path_buf(),
            source: e,
        };

        let mut file = std::fs::File::open(path).map_err(io_err)?;
        let file_len = file.metadata().map_err(io_err)?.len();
        // Refuse anything that is not a v20-envelope store before reading a table.
        if GraphStore::peek_version(path) != Some(STORE_VERSION) {
            return Err(err(format!(
                "resident index load: {} is not a v{STORE_VERSION} envelope store (re-analyze)",
                path.display()
            )));
        }
        let mut head = [0u8; HEADER_LEN];
        file.read_exact(&mut head)
            .map_err(|_| err("resident index load: file ends inside the header".into()))?;
        let count = u32::from_le_bytes(head[13..17].try_into().unwrap()) as usize;
        if count == 0 || count > MAX_SECTIONS {
            return Err(err(format!(
                "invalid v20 section table: declared section count {count} is out of range"
            )));
        }
        let mut prefix = head.to_vec();
        prefix.resize(HEADER_LEN + count * TABLE_ENTRY_LEN, 0);
        file.read_exact(&mut prefix[HEADER_LEN..])
            .map_err(|_| err("resident index load: file ends inside the section table".into()))?;
        let table = SectionTable::parse_prefix(&prefix, STORE_VERSION, file_len)?;

        let profile = LoadProfile::serving();
        let mut meta = None;
        let mut symbols = None;
        let mut adjacency = None;
        for entry in &table.entries {
            if !profile.wants(entry.tag) {
                continue;
            }
            match entry.tag {
                SECTION_META => {
                    meta = Some(GraphStore::read_envelope_section::<MetaSection>(
                        &mut file, entry, path,
                    )?)
                }
                SECTION_SYMBOL_SUMMARY => {
                    symbols = Some(GraphStore::read_envelope_section::<SymbolSummarySection>(
                        &mut file, entry, path,
                    )?)
                }
                SECTION_ADJACENCY_SUMMARY => {
                    adjacency = Some(
                        GraphStore::read_envelope_section::<AdjacencySummarySection>(
                            &mut file, entry, path,
                        )?,
                    )
                }
                _ => {}
            }
        }
        let meta = meta.ok_or_else(|| {
            err("resident index load: the store has no META section to bind".into())
        })?;
        let symbols = symbols.ok_or_else(|| {
            err(
                "resident index load: the store predates the symbol summary layer (re-analyze)"
                    .into(),
            )
        })?;
        let adjacency = adjacency.ok_or_else(|| {
            err(
                "resident index load: the store predates the adjacency summary layer (re-analyze)"
                    .into(),
            )
        })?;
        // META carries its own copy of the format version (#222 注 3): the
        // envelope gate proved the header, but a writer that moved on must not
        // bind accessors (or sidecar pointers) to a foreign layout.
        if meta.version != STORE_VERSION {
            return Err(err(format!(
                "resident index load: meta version {} disagrees with the envelope v{STORE_VERSION}",
                meta.version
            )));
        }
        // A section the profile wanted but the table lacks would also leave a
        // hole against the graph this view claims to summarize. Shape belts:
        // every accessor indexes through these invariants, and a crc-honest
        // crafted section passes the digest gate, so the belts are the last
        // line (PR #222 注 1).
        if symbols.entries.len() != symbols.ordinal_by_idx.len()
            || symbols
                .ordinal_by_idx
                .iter()
                .any(|&o| o as usize >= symbols.entries.len())
        {
            return Err(err(format!(
                "resident index load: symbol entries ({}) and ordinals ({}) disagree",
                symbols.entries.len(),
                symbols.ordinal_by_idx.len()
            )));
        }
        let n = symbols.entries.len();
        let mut seen_ordinals = vec![false; n];
        for &ordinal in &symbols.ordinal_by_idx {
            if seen_ordinals[ordinal as usize] {
                return Err(err(format!(
                    "resident index load: symbol ordinals are not a bijection over the {n} entries"
                )));
            }
            seen_ordinals[ordinal as usize] = true;
        }
        for (pos, entry) in symbols.entries.iter().enumerate() {
            if entry.idx as usize >= n || symbols.ordinal_by_idx[entry.idx as usize] != pos as u32 {
                return Err(err(format!(
                    "resident index load: symbol ordinal inverse disagrees with entry idx at position {pos}"
                )));
            }
        }
        if symbols
            .entries
            .windows(2)
            .any(|w| (&w[0].key, w[0].idx) > (&w[1].key, w[1].idx))
        {
            return Err(err(
                "resident index load: symbol entries are not sorted by (key, idx)".into(),
            ));
        }
        let csr_ok = |offsets: &[u32], nodes: &[u32], edges: &[u32]| {
            offsets.first() == Some(&0)
                && offsets.last().map(|&n| n as usize) == Some(nodes.len())
                && nodes.len() == edges.len()
                && offsets.windows(2).all(|w| w[0] <= w[1])
        };
        if !csr_ok(
            &adjacency.in_offsets,
            &adjacency.in_nodes,
            &adjacency.in_edges,
        ) || !csr_ok(
            &adjacency.out_offsets,
            &adjacency.out_nodes,
            &adjacency.out_edges,
        ) {
            return Err(err(
                "resident index load: adjacency CSR offsets disagree with the catalogs".into(),
            ));
        }
        // Node count is the one figure both sides must agree on (#222 注 2):
        // an explicit refusal, not a debug-only panic.
        if adjacency.in_offsets.len() != adjacency.out_offsets.len() {
            return Err(err(
                "resident index load: adjacency in/out offset tables differ in length".into(),
            ));
        }
        Ok(Self {
            meta,
            symbols,
            adjacency,
        })
    }

    /// Equal-range lookup over the sorted keys, case-insensitive like the
    /// `NodeKey` rendering it addresses.
    pub fn lookup_key(&self, key: &str) -> Option<&[SymbolSummaryEntry]> {
        let q = key.to_lowercase();
        let entries = &self.symbols.entries;
        let start = entries.partition_point(|e| e.key < q);
        let end = entries.partition_point(|e| e.key <= q);
        (start < end).then(|| &entries[start..end])
    }

    /// All entries whose key starts with `prefix` — contiguous because the
    /// entries are key-sorted.
    pub fn by_prefix(&self, prefix: &str) -> &[SymbolSummaryEntry] {
        let p = prefix.to_lowercase();
        let entries = &self.symbols.entries;
        if p.is_empty() {
            return entries;
        }
        let start = entries.partition_point(|e| e.key < p);
        let end = match prefix_upper(&p) {
            Some(upper) => entries.partition_point(|e| e.key < upper),
            None => {
                start
                    + entries[start..]
                        .iter()
                        .take_while(|e| e.key.starts_with(&p))
                        .count()
            }
        };
        &entries[start..end]
    }

    pub fn entry(&self, idx: u32) -> Option<&SymbolSummaryEntry> {
        self.symbols
            .ordinal_by_idx
            .get(idx as usize)
            .map(|&o| &self.symbols.entries[o as usize])
    }

    fn csr_range(offsets: &[u32], idx: u32) -> Option<std::ops::Range<usize>> {
        let i = idx as usize;
        let lo = *offsets.get(i)? as usize;
        let hi = *offsets.get(i + 1)? as usize;
        (lo <= hi).then_some(lo..hi)
    }

    /// `(neighbour node, edge slot)` for every incoming edge, edge-slot order.
    pub fn in_neighbors(&self, idx: u32) -> impl Iterator<Item = (u32, u32)> + '_ {
        let a = &self.adjacency;
        Self::csr_range(&a.in_offsets, idx)
            .into_iter()
            .flat_map(move |r| (r).map(move |j| (a.in_nodes[j], a.in_edges[j])))
    }

    /// `(neighbour node, edge slot)` for every outgoing edge, edge-slot order.
    pub fn out_neighbors(&self, idx: u32) -> impl Iterator<Item = (u32, u32)> + '_ {
        let a = &self.adjacency;
        Self::csr_range(&a.out_offsets, idx)
            .into_iter()
            .flat_map(move |r| (r).map(move |j| (a.out_nodes[j], a.out_edges[j])))
    }

    pub fn in_degree(&self, idx: u32) -> usize {
        Self::csr_range(&self.adjacency.in_offsets, idx)
            .map(|r| r.len())
            .unwrap_or(0)
    }

    pub fn out_degree(&self, idx: u32) -> usize {
        Self::csr_range(&self.adjacency.out_offsets, idx)
            .map(|r| r.len())
            .unwrap_or(0)
    }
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
            Edge::CallsProcedure {
                location: loc.clone(),
            },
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
        let reader =
            crate::graph::sidecar::SidecarReader::open(&path, sidecar.generation, &sidecar.digest)
                .unwrap();
        let body_ref = view
            .entry(0)
            .unwrap()
            .body
            .expect("carrier 0 has a canonical ref");
        let fragments: Vec<crate::graph::ProcedureBodySql> = reader.read(&body_ref).unwrap();
        assert_eq!(
            fragments
                .iter()
                .map(|f| f.sql_text.as_str())
                .collect::<Vec<_>>(),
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

    /// The load-time shape belts: a section that decodes but disagrees with
    /// itself (ordinal outside the entries, CSR offsets past the catalogs) is
    /// refused, because every accessor indexes through those invariants.
    #[test]
    fn should_refuse_resident_sections_that_disagree_with_themselves() {
        use crate::graph::store_envelope::{
            crc32, SectionTable, SECTION_ADJACENCY_SUMMARY, SECTION_SYMBOL_SUMMARY,
        };

        let patch_payload_last_u32 = |path: &std::path::Path, tag: u32, value: u32| {
            let bytes = std::fs::read(path).unwrap();
            let table = SectionTable::parse(&bytes, STORE_VERSION).unwrap();
            let idx = table.entries.iter().position(|e| e.tag == tag).unwrap();
            let at = SectionTable::entry_offset(idx);
            let entry = &table.entries[idx];
            let mut bytes = bytes;
            let span_start = entry.offset as usize;
            let last = span_start + entry.len as usize - 4;
            bytes[last..last + 4].copy_from_slice(&value.to_le_bytes());
            let new_crc = crc32(&bytes[span_start..span_start + entry.len as usize]);
            bytes[at + 24..at + 28].copy_from_slice(&new_crc.to_le_bytes());
            std::fs::write(path, &bytes).unwrap();
        };

        let dir = TempDir::new().unwrap();
        let path = save_fixture(&dir);

        patch_payload_last_u32(&path, SECTION_SYMBOL_SUMMARY, u32::MAX);
        let err = ResidentIndexes::load(&path)
            .expect_err("an ordinal past the entry list must be refused");
        assert!(err.to_string().contains("disagree"), "{err}");

        let dir = TempDir::new().unwrap();
        let path = save_fixture(&dir);
        patch_payload_last_u32(&path, SECTION_ADJACENCY_SUMMARY, 999_999);
        let err =
            ResidentIndexes::load(&path).expect_err("CSR offsets must match the catalog lengths");
        assert!(
            err.to_string().contains("CSR offsets disagree"),
            "the refusal must name the CSR belt: {err}"
        );

        // #222 note 2 (coverage): the existing arm above wrecks the *out* side
        // (payload tail); wrecking the *in* side tail must be refused too, so a
        // mutant that only disables the in-side csr_ok dies. Same belt, other arm.
        let dir = TempDir::new().unwrap();
        let path = save_fixture(&dir);
        {
            use crate::graph::store_envelope::{crc32, SectionTable, SECTION_ADJACENCY_SUMMARY};
            let adj: AdjacencySummarySection =
                read_section_payload(&path, SECTION_ADJACENCY_SUMMARY);
            let mut bytes = std::fs::read(&path).unwrap();
            let table = SectionTable::parse(&bytes, STORE_VERSION).unwrap();
            let pos = table
                .entries
                .iter()
                .position(|e| e.tag == SECTION_ADJACENCY_SUMMARY)
                .unwrap();
            let entry = table.entries[pos];
            let at = SectionTable::entry_offset(pos);
            let start = entry.offset as usize;
            // Payload field order: in_nodes, in_edges, out_nodes, out_edges,
            // in_offsets, out_offsets — so the last in-side offset sits four
            // bytes below the out_offsets block (u64 count + values).
            let out_block = 8 + 4 * adj.out_offsets.len();
            let hole = start + entry.len as usize - out_block - 4;
            bytes[hole..hole + 4].copy_from_slice(&999_999u32.to_le_bytes());
            let crc = crc32(&bytes[start..start + entry.len as usize]);
            bytes[at + 24..at + 28].copy_from_slice(&crc.to_le_bytes());
            std::fs::write(&path, &bytes).unwrap();
        }
        let err = ResidentIndexes::load(&path)
            .expect_err("the in-side CSR tail must be refused by the same belt");
        assert!(
            err.to_string().contains("CSR offsets disagree"),
            "the refusal names the CSR belt: {err}"
        );
    }

    /// Same-length payload surgery that keeps the section decodable and its
    /// crc32 honest: only the load-time shape belts can stop the result.
    /// (#222 note 1: crc-gated, self-consistent-but-wrong sections used to load.)
    fn patch_payload_same_length(path: &std::path::Path, tag: u32, f: impl FnOnce(&mut [u8])) {
        use crate::graph::store_envelope::{crc32, SectionTable};
        let mut bytes = std::fs::read(path).unwrap();
        let table = SectionTable::parse(&bytes, STORE_VERSION).unwrap();
        let pos = table.entries.iter().position(|e| e.tag == tag).unwrap();
        let entry = table.entries[pos];
        let at = SectionTable::entry_offset(pos);
        let (start, end) = (
            entry.offset as usize,
            entry.offset as usize + entry.len as usize,
        );
        f(&mut bytes[start..end]);
        let crc = crc32(&bytes[start..end]);
        bytes[at + 24..at + 28].copy_from_slice(&crc.to_le_bytes());
        std::fs::write(path, &bytes).unwrap();
    }

    fn read_section_payload<T: serde::de::DeserializeOwned>(path: &std::path::Path, tag: u32) -> T {
        use crate::graph::store_envelope::SectionTable;
        use bincode::Options;
        let bytes = std::fs::read(path).unwrap();
        let table = SectionTable::parse(&bytes, STORE_VERSION).unwrap();
        let entry = *table.entries.iter().find(|e| e.tag == tag).unwrap();
        bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .with_limit(entry.len)
            .deserialize(&bytes[entry.offset as usize..(entry.offset + entry.len) as usize])
            .unwrap()
    }

    /// Length-changing rewrite of the *trailing* section: the fixture store ends
    /// with ADJ_SUMMARY at EOF, so replacing it only touches its table entry.
    fn replace_trailing_payload(path: &std::path::Path, tag: u32, new_payload: &[u8]) {
        use crate::graph::store_envelope::{crc32, SectionTable};
        let mut bytes = std::fs::read(path).unwrap();
        let table = SectionTable::parse(&bytes, STORE_VERSION).unwrap();
        let pos = table.entries.iter().position(|e| e.tag == tag).unwrap();
        let entry = table.entries[pos];
        assert_eq!(
            entry.offset as usize + entry.len as usize,
            bytes.len(),
            "only the trailing section may be re-lengthed in place"
        );
        let at = SectionTable::entry_offset(pos);
        bytes.truncate(entry.offset as usize);
        bytes.extend_from_slice(new_payload);
        let len = new_payload.len() as u64;
        bytes[at + 16..at + 24].copy_from_slice(&len.to_le_bytes());
        let crc = crc32(new_payload);
        bytes[at + 24..at + 28].copy_from_slice(&crc.to_le_bytes());
        std::fs::write(path, &bytes).unwrap();
    }

    /// #222 note 3: `peek_version` gates the envelope header, but META carries
    /// its own copy of the version. A store whose META disagrees (crafted by an
    /// older/patched writer) must not bind accessors to a foreign layout.
    #[test]
    fn should_refuse_a_meta_section_whose_version_disagrees_with_the_envelope() {
        use crate::graph::store_envelope::SECTION_META;
        let dir = TempDir::new().unwrap();
        let path = save_fixture(&dir);
        patch_payload_same_length(&path, SECTION_META, |p| {
            p[0..4].copy_from_slice(&(STORE_VERSION - 1).to_le_bytes())
        });
        let err = ResidentIndexes::load(&path)
            .expect_err("a meta version under the envelope version must be refused");
        assert!(err.to_string().contains("meta version"), "{err}");
    }

    /// #221-adjacent (PR #222 note 1): length + range alone accept ordinals that
    /// repeat a position or disagree with the entry idx they claim to index.
    /// Both accessors (`by_prefix` partitioning, `entry(idx)`) require a true
    /// bijection consistent with `entries[].idx`.
    #[test]
    fn should_refuse_symbol_ordinals_that_are_not_a_bijection() {
        use crate::graph::store_envelope::SECTION_SYMBOL_SUMMARY;

        // --- repeated ordinal: two nodes claim the same entry position ---
        let dir = TempDir::new().unwrap();
        let path = save_fixture(&dir);
        patch_payload_same_length(&path, SECTION_SYMBOL_SUMMARY, |p| {
            // tail = ordinal_by_idx (4 u32); copy the last value onto the
            // third so two nodes map to the same position.
            let n = p.len();
            let last: [u8; 4] = p[n - 4..n].try_into().unwrap();
            p[n - 12..n - 8].copy_from_slice(&last);
        });
        let err = ResidentIndexes::load(&path)
            .expect_err("a repeated ordinal is not a permutation of the positions");
        assert!(err.to_string().contains("bijection"), "{err}");

        // --- swapped ordinals: still a permutation, but the inverse no
        // longer agrees with the idx each entry carries ---
        let dir = TempDir::new().unwrap();
        let path = save_fixture(&dir);
        patch_payload_same_length(&path, SECTION_SYMBOL_SUMMARY, |p| {
            let n = p.len();
            let a: [u8; 4] = p[n - 16..n - 12].try_into().unwrap();
            let b: [u8; 4] = p[n - 12..n - 8].try_into().unwrap();
            p[n - 16..n - 12].copy_from_slice(&b);
            p[n - 12..n - 8].copy_from_slice(&a);
        });
        let err = ResidentIndexes::load(&path)
            .expect_err("a swapped inverse must be refused by the idx-consistency belt");
        assert!(err.to_string().contains("inverse"), "{err}");
    }

    /// #222 note 1: `lookup_key` / `by_prefix` partition_point over the entries
    /// is only sound while the payload is actually (key, idx)-sorted. Swap two
    /// equal-length keys (crc stays honest) and refuse the wrecked order.
    #[test]
    fn should_refuse_symbol_entries_that_are_not_key_sorted() {
        use crate::graph::store_envelope::SECTION_SYMBOL_SUMMARY;
        let dir = TempDir::new().unwrap();
        let path = save_fixture(&dir);
        patch_payload_same_length(&path, SECTION_SYMBOL_SUMMARY, |p| {
            let a = b"proc:app.p_caller";
            let c = b"trigger:tg_orders";
            let ia = p
                .windows(a.len())
                .position(|w| w == a.as_slice())
                .expect("key a");
            let ic = p
                .windows(c.len())
                .position(|w| w == c.as_slice())
                .expect("key c");
            assert_eq!(
                a.len(),
                c.len(),
                "same-length swap keeps the payload length"
            );
            p[ia..ia + a.len()].copy_from_slice(c);
            p[ic..ic + c.len()].copy_from_slice(a);
        });
        let err = ResidentIndexes::load(&path)
            .expect_err("key-sortedness is an accessor precondition, not a nicety");
        assert!(err.to_string().contains("sorted"), "{err}");
    }

    /// #222 note 2: `debug_assert_eq!` on the two offset-table lengths panics
    /// under `cargo test` and vanishes in release — both must be a refusal.
    #[test]
    fn should_refuse_asymmetric_csr_offset_tables() {
        use crate::graph::store_envelope::SECTION_ADJACENCY_SUMMARY;
        use bincode::Options;
        let dir = TempDir::new().unwrap();
        let path = save_fixture(&dir);
        let mut adj: AdjacencySummarySection =
            read_section_payload(&path, SECTION_ADJACENCY_SUMMARY);
        // Repeat the last out offset: every csr_ok(in/out) invariant still
        // holds on each side; only the in/out length symmetry is broken.
        let last = *adj.out_offsets.last().unwrap();
        adj.out_offsets.push(last);
        let payload = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .serialize(&adj)
            .unwrap();
        replace_trailing_payload(&path, SECTION_ADJACENCY_SUMMARY, &payload);
        let err = ResidentIndexes::load(&path)
            .expect_err("asymmetric offset tables must fail as an Err, not a panic");
        assert!(
            err.to_string().contains("offset tables"),
            "the refusal names the length belt: {err}"
        );
    }

    /// §9.3 discipline for the persisted layers: every save re-captures the
    /// summaries from the graph *as it is then*. The production mutation that
    /// rewrites slots in place is the inline write-back (`hydrate_body_sql`),
    /// so a re-save after it must move bodies, refs, and the container
    /// generation together — never strand old-generation refs behind.
    #[test]
    fn should_recapture_the_summary_layers_after_an_inline_write_back() {
        let dir = TempDir::new().unwrap();
        let path = save_fixture(&dir);
        let first = ResidentIndexes::load(&path).unwrap();
        let first_generation = first.meta.sidecar.expect("fixture flushed").generation;

        // Round-trip: load the real store, inline-write every body back, re-save.
        let mut store = GraphStore::load_bincode(&path).unwrap();
        let hydrated = store.hydrate_body_sql().unwrap();
        assert_eq!(hydrated, 2, "both carriers return to inline slots");
        store.save_bincode(&path).unwrap();

        let view = ResidentIndexes::load(&path).expect("second save re-emits both layers");
        assert_eq!(view.symbols.entries.len(), 4, "node coverage unchanged");
        assert_eq!(view.in_neighbors(1).count(), 2, "edge coverage unchanged");
        let sidecar = view.meta.sidecar.expect("container still bound");
        assert!(
            sidecar.generation > first_generation,
            "re-externalizing bodies bumps the generation the summaries bind to"
        );

        // Every summary ref is the *new* canonical pointer: it matches the
        // graph slot the store itself now holds, and no entry kept an
        // old-generation address.
        let reader =
            crate::graph::sidecar::SidecarReader::open(&path, sidecar.generation, &sidecar.digest)
                .unwrap();
        let slot_of = |i: usize| match &store.graph()[NodeIndex::new(i)] {
            Node::Procedure { body_sql, .. } | Node::Function { body_sql, .. } => {
                Some(body_sql.clone())
            }
            _ => None,
        };
        for idx in 0..4u32 {
            let summary_body = view.entry(idx).unwrap().body;
            match slot_of(idx as usize) {
                Some(BodySqlSlot::Stored {
                    sidecar: ref_in_graph,
                    ..
                }) => {
                    assert_eq!(
                        summary_body,
                        Some(ref_in_graph),
                        "summary ref for node {idx} must equal the post-write-back slot"
                    );
                }
                _ => assert_eq!(summary_body, None, "a never-stored node must carry no ref"),
            }
        }
        // And the addresses actually resolve in the new generation: the write-back
        // content round-trips through the view alone.
        let fragments: Vec<crate::graph::ProcedureBodySql> =
            reader.read(&view.entry(0).unwrap().body.unwrap()).unwrap();
        assert_eq!(fragments[0].sql_text, "call app.pkg.p_callee()");
    }
}
