//! Lazy serving view over a persisted store (issue #202 5b-2, §11.5-2).
//!
//! `mcp` and `serve` boot through this instead of `GraphStore::load_bincode`:
//! for a v20 store carrying the 5b-1 summary layers, startup binds only the
//! `ResidentIndexes` (META + SYMBOL_SUMMARY + ADJ_SUMMARY) and answers the
//! load-time contract — node/edge counts, emptiness — from them. The GRAPH
//! section is decoded once, on the first query that actually needs node
//! payloads, and the decoded `Arc<GraphStore>` is reused from then on. Stores
//! that predate the summary layers keep the legacy eager behavior unchanged.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::graph::store::GraphStore;
use crate::graph::store_index::ResidentIndexes;

/// Where the serving view reads its graph from.
enum Inner {
    /// v20 store with intact summary layers: the GRAPH section lives on disk
    /// until the first `graph()` call.
    Lazy {
        path: PathBuf,
        resident: Box<ResidentIndexes>,
        /// Held across the decode so concurrent first queries wait once and
        /// then share the same handle. A failed decode caches nothing — the
        /// next call retries, mirroring `Project::load_store`.
        decoded: Mutex<Option<Arc<GraphStore>>>,
    },
    /// Legacy path: fully hydrated at open (pre-5b-1 stores, JSON format,
    /// freshly analyzed graphs).
    Eager(Arc<GraphStore>),
}

pub struct ServingStore {
    inner: Inner,
}

impl ServingStore {
    /// Open a bincode store for serving without deciding up front whether the
    /// GRAPH section will ever be needed.
    pub fn open_bincode(path: &Path) -> crate::error::Result<Self> {
        match ResidentIndexes::load(path) {
            Ok(resident) => Ok(Self {
                inner: Inner::Lazy {
                    path: path.to_path_buf(),
                    resident: Box::new(resident),
                    decoded: Mutex::new(None),
                },
            }),
            Err(resident_err) => {
                // Clause 4 targets the load side, not old stores: a store that
                // predates (or wrecks) the summary layers keeps the pre-5b-2
                // eager behavior instead of refusing to serve.
                eprintln!(
                    "codeweb: resident indexes unavailable for {} ({resident_err}); serving eagerly",
                    path.display()
                );
                // The legacy boot sequence ran `ensure_consistency_with_progress`
                // right after the eager load — the fallback keeps that promise.
                let mut store = GraphStore::load_bincode(path)?;
                store.ensure_consistency_with_progress();
                Ok(Self::from_store(store))
            }
        }
    }

    /// Wrap an already-hydrated store (fresh analyze, JSON load, tests).
    pub fn from_store(store: GraphStore) -> Self {
        Self {
            inner: Inner::Eager(Arc::new(store)),
        }
    }

    /// The payload-capable handle: the decode-once memo behind `graph()`.
    /// The deferred `ensure_consistency_with_progress` rides the first decode,
    /// so a stale-index rebuild shows up on the first query, not at boot.
    pub fn graph(&self) -> crate::error::Result<Arc<GraphStore>> {
        match &self.inner {
            Inner::Eager(store) => Ok(store.clone()),
            Inner::Lazy {
                path,
                decoded,
                resident: _,
            } => {
                let mut slot = decoded.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(store) = slot.as_ref() {
                    return Ok(store.clone());
                }
                let mut store = GraphStore::load_bincode(path)?;
                store.ensure_consistency_with_progress();
                let store = Arc::new(store);
                *slot = Some(store.clone());
                Ok(store)
            }
        }
    }

    /// Node count answerable at boot — from the CSR offsets while lazy, never
    /// forcing a decode.
    pub fn node_count(&self) -> usize {
        match &self.inner {
            Inner::Eager(store) => store.graph().node_count(),
            Inner::Lazy { resident, .. } => resident.adjacency.in_offsets.len() - 1,
        }
    }

    /// Edge count answerable at boot — one catalog side is enough, the load
    /// belts guarantee both agree.
    pub fn edge_count(&self) -> usize {
        match &self.inner {
            Inner::Eager(store) => store.graph().edge_count(),
            Inner::Lazy { resident, .. } => resident.adjacency.in_edges.len(),
        }
    }

    /// Whether the payload handle is already in memory (diagnostics/tests).
    pub fn is_decoded(&self) -> bool {
        match &self.inner {
            Inner::Eager(_) => true,
            Inner::Lazy { decoded, .. } => {
                decoded.lock().unwrap_or_else(|e| e.into_inner()).is_some()
            }
        }
    }

    pub fn resident(&self) -> Option<&ResidentIndexes> {
        match &self.inner {
            Inner::Lazy { resident, .. } => Some(resident),
            Inner::Eager(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::store::{GraphStore, STORE_VERSION};
    use crate::graph::store_envelope::SECTION_GRAPH;
    use crate::graph::store_envelope::{SectionTable, SECTION_SYMBOL_SUMMARY};
    use crate::graph::{
        BodySqlSlot, CodeGraph, DataFlowKind, Edge, Node, ProcedureBodySql, RoutineId, RoutineKind,
        SourceLocation,
    };
    use petgraph::graph::NodeIndex;
    use std::sync::Arc;
    use tempfile::TempDir;

    fn frag(sql_text: &str, line: usize) -> ProcedureBodySql {
        ProcedureBodySql {
            sql_text: sql_text.to_string(),
            kind: "select".to_string(),
            line: Some(line),
        }
    }

    /// Same graph shape as the 5b-1 resident fixture: 4 nodes, 2 edges, two
    /// flushed body carriers and one empty-body non-carrier.
    fn save_fixture(dir: &TempDir) -> std::path::PathBuf {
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
        let mut store = GraphStore::from_graph("serving", graph);
        store.save_bincode(&path).unwrap();
        path
    }

    /// Rewrite a section payload in place and recompute its crc so the table
    /// stays self-consistent — only content semantics can notice.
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

    /// Shrink the header's entry count so the symbol/adjacency layers exist on
    /// disk but are not addressed by the table — a store as a pre-5b-1 writer
    /// would have emitted it.
    fn demote_to_pre_summary_store(path: &std::path::Path) {
        let mut bytes = std::fs::read(path).unwrap();
        let table = SectionTable::parse(&bytes, STORE_VERSION).unwrap();
        let kept = table
            .entries
            .iter()
            .position(|e| e.tag == SECTION_SYMBOL_SUMMARY)
            .unwrap();
        bytes[13..17].copy_from_slice(&(kept as u32).to_le_bytes());
        std::fs::write(path, &bytes).unwrap();
    }

    /// 5b-2 Red (§11.5-2): opening a v20 store for serving binds the resident
    /// layers only. Counts come from the CSR table, and a GRAPH section that no
    /// longer decodes must not stop the startup view — it only fails the
    /// payload-touching path.
    #[test]
    fn should_serve_startup_answers_without_decoding_the_graph_section() {
        let dir = TempDir::new().unwrap();
        let path = save_fixture(&dir);

        let view = ServingStore::open_bincode(&path).expect("fresh store opens lazy");
        assert!(!view.is_decoded(), "startup must not hydrate the graph");
        assert!(view.resident().is_some());
        assert_eq!(view.node_count(), 4);
        assert_eq!(view.edge_count(), 2);

        // A wrecked GRAPH payload (valid crc, undecodable bytes) never reaches
        // the resident view — counts stay answerable, hydration is what fails.
        patch_payload_same_length(&path, SECTION_GRAPH, |p| {
            for byte in p.iter_mut() {
                *byte = 0xAB;
            }
        });
        let view = ServingStore::open_bincode(&path)
            .expect("resident layers are untouched by the GRAPH wreck");
        assert_eq!(view.node_count(), 4);
        assert_eq!(view.edge_count(), 2);
        let err = view
            .graph()
            .expect_err("the wrecked GRAPH section must fail on first decode");
        assert!(
            err.to_string().contains("section 0x2"),
            "the failure must name the graph section: {err}"
        );
    }

    /// 5b-2 Red: the graph decodes once and every later query reuses the same
    /// handle — no second decode, no per-query clone storms. The deferred
    /// index-consistency pass lands with this decode (searchable summaries).
    #[test]
    fn should_decode_the_graph_section_once_on_first_payload_touch() {
        let dir = TempDir::new().unwrap();
        let path = save_fixture(&dir);

        let view = ServingStore::open_bincode(&path).unwrap();
        assert!(!view.is_decoded());
        let first = view.graph().unwrap();
        assert_eq!(first.graph().node_count(), 4);
        assert_eq!(first.node_summaries().len(), 4, "deferred consistency pass");
        assert!(view.is_decoded());
        let second = view.graph().unwrap();
        assert!(
            Arc::ptr_eq(&first, &second),
            "the decode must be memoized, not repeated"
        );
    }

    /// 5b-2 Red: a store whose table does not carry the summary layers (an
    /// older writer) must not refuse the server — it falls back to the legacy
    /// eager view, decoded at open.
    #[test]
    fn should_fall_back_to_an_eager_view_when_the_summary_layers_are_absent() {
        let dir = TempDir::new().unwrap();
        let path = save_fixture(&dir);
        demote_to_pre_summary_store(&path);
        let err = ResidentIndexes::load(&path)
            .expect_err("the demoted store predates the summary layers");
        assert!(err.to_string().contains("predates"), "{err}");

        let view = ServingStore::open_bincode(&path).expect("fallback keeps serving");
        assert!(view.is_decoded());
        assert!(view.resident().is_none());
        assert_eq!(view.node_count(), 4);
        assert_eq!(view.edge_count(), 2);
        assert_eq!(view.graph().unwrap().node_summaries().len(), 4);
    }

    /// 5b-2 seam: a store that is already hydrated (fresh analyze, JSON
    /// format, tests) wraps into the same type without any file round trip.
    #[test]
    fn should_wrap_an_already_hydrated_store_as_an_eager_view() {
        let graph = CodeGraph::new();
        let store = GraphStore::from_graph("in-memory", graph);
        let view = ServingStore::from_store(store);
        assert!(view.is_decoded());
        assert!(view.resident().is_none());
        assert_eq!(view.node_count(), 0);
        assert_eq!(view.edge_count(), 0);
        assert_eq!(view.graph().unwrap().project_name, "in-memory");
    }
}
