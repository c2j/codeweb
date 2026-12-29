use crate::graph::key::NodeKey;
use crate::graph::node_type_tag;
use crate::graph::sidecar::{self, SidecarMeta, SidecarReader, SidecarWriter};
use crate::graph::{
    BodySqlSlot, CodeGraph, ColumnDataSlot, Edge, Node, ProcedureBodySql, ReadTablesInline,
};
use crate::parser::fingerprint::FileRecord;
use crate::parser::{AnchorKind, AnchorSite};
use crate::sql_match;
use petgraph::graph::NodeIndex;
use petgraph::visit::EdgeRef;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Magic bytes prefixing every `store.bincode` file. Lets `load_bincode`
/// validate the file and check the format version *before* attempting bincode
/// deserialization (which fails opaquely on cross-version layout drift).
/// See issue #110.
const STORE_MAGIC: [u8; 9] = *b"CWEBSTORE";

/// GraphStore on-disk format version. Bump when the serialized struct layout
/// changes. Validated in the file header (post-header era files) and again in
/// `GraphStore.version` after deserialize (legacy files + belt-and-suspenders).
///
/// v10: `merge_table_access_edges` now unions ALL `ColumnAnalysis` diagnostic
/// Vec fields (join_conditions/hard_filters/enum_mappings/select_into/
/// insert_columns/update_columns/column_refs) instead of keeping only the
/// first merged edge's, plus a reserved (serde-default) `HardFilter.transform`
/// slot for future function-wrapped-column filters. Refs #165, #169.
/// v11: adds the `procedure_predicates` side-table populated by the branch-aware
/// PL/SQL predicate pass (#167).
/// v12: `PredicateClause` gains a reserved (serde-default) `transform` slot for
/// column-transform conditions (e.g. `substr(col,1,2) = 'x'`), mirroring
/// `HardFilter.transform`. Refs #167, #169.
/// v13: adds the `Edge::AnchorsOn` variant for `%TYPE`/`%ROWTYPE` schema
/// anchors (issue #158).
/// v14: adds the `routine_parameters` side-table (declared signatures) and
/// `ColumnAnalysis.cross_table_equalities` (expression-keyed cross-table
/// equalities), both #181.
/// v15: `PredicateClause.raw_column` (the written field name when it differs from
/// the resolved column) and first-declaration-wins `routine_parameters`, both #181.
/// v16: **store layout is now feature-independent**. `Node::JspPage` /
/// `Node::JspSql` / `Node::JspSql.kind` / `Edge::ContainsSql` /
/// `NodeKey::JspPage` / `NodeKey::JspSql` / `StoreStats.jsp_*` are no longer
/// behind `cfg(feature = "jsp"/"java")`: bincode encodes enum variants by
/// index, so a `full`-feature build and an `analyze`-only build (the SpinDuck
/// embed form) previously wrote mutually unreadable stores. Layout must stay
/// identical for every feature combination from here on; the guard test
/// `graph::tests::should_keep_persisted_enum_variants_feature_independent`
/// pins the variant indices. v15 stores are rejected (re-analyze to rebuild).
/// v17: removes unused `file_edges` and `reverse_deps` indexes from `GraphStore`,
/// skips persisting linearly-reconstructible graph indexes (`node_key_index`,
/// `node_summaries`, `file_nodes`, `type_tag_index`, `name_index`, `schema_index`,
/// `edge_category_index` — rebuilt on load in a single pass), and trims unused
/// `column_refs`/`alias_map` and write-only fields on read `TableAccess` edges
/// (issue #202 Tier 2). v16 stores are rejected (re-analyze to rebuild).
/// v18: `Node::Procedure`/`Node::Function` carry `body_sql` as a `BodySqlSlot` and
/// `GraphStore` gains the `sidecar` binding, so procedure bodies live in the
/// `.codeweb/store.bincode.records` container instead of in the graph segment
/// (issue #202 Tier 4 4b-2). v17 stores are rejected (re-analyze to rebuild).
/// v19: `Edge::TableAccess`/`Edge::DependsOn` carry `column_analysis` as a
/// `ColumnDataSlot` instead of `Option<Box<ColumnAnalysis>>` (issue #202 Tier 4 4c-1).
/// The bincode variant encoding changes the graph segment's byte layout, so v18 stores
/// are rejected (re-analyze to rebuild). 4c-2 keeps this layout: a chunked
/// `Project::analyze` build spills payloads into a transient temp container during the
/// build and `flush_records` re-writes them into the records container, while a one-shot
/// `build()` still serializes the `Inline` slots at save time.
pub const STORE_VERSION: u32 = 20;
/// Age a `.codeweb/*.tmp` must exceed before `save_bincode` sweeps it. Generous on
/// purpose: a save of the 14.6k-file corpus takes seconds, and deleting a tmp that is
/// still being renamed would turn another process's healthy save into a failure.
const STALE_TMP_AGE: std::time::Duration = std::time::Duration::from_secs(3600);
/// An incoming edge crossing from a surviving (unchanged) node into an evicted
/// (modified/deleted) node, stashed so incremental analysis can re-attach it
/// once dirty files are reparsed.
#[derive(Debug, Clone)]
pub struct StashedBoundaryEdge {
    pub src_key: NodeKey,
    pub dst_key: NodeKey,
    pub dst_node: Node,
    pub edge: crate::graph::Edge,
}

/// Surviving `sql_fingerprint_index` and `lock_clause_index` entries keyed by
/// `NodeKey` so petgraph `swap_remove` during node eviction never invalidates them,
/// plus the records container the surviving `Stored` bodies point into.
#[derive(Debug, Clone, Default)]
pub struct PreservedSqlIndexes {
    pub sql_fingerprints: HashMap<String, Vec<(NodeKey, String)>>,
    pub lock_clauses: HashMap<String, Vec<(NodeKey, String)>>,
    /// Container the carried graph's `BodySqlSlot::Stored` pointers belong to, `None`
    /// when every surviving body is inline.
    pub carried_records: Option<CarriedRecords>,
}

/// The records container a batch of `BodySqlSlot::Stored` pointers belongs to.
///
/// An incremental rebuild keeps the surviving nodes — and their pointers — so it must
/// keep the container they point into as well (§4.4). Without it those bodies would be
/// either re-read from a file the new store does not know about, or lost; the next
/// `save_bincode` re-publishes the container as a fresh generation.
#[derive(Debug, Clone)]
pub struct CarriedRecords {
    pub meta: SidecarMeta,
    pub reader: std::sync::Arc<SidecarReader>,
    pub path: PathBuf,
}

/// Surviving state produced by evicting dirty files from an existing `GraphStore`.
#[derive(Debug)]
pub struct IncrementalSnapshot {
    pub graph: CodeGraph,
    pub manifest: HashMap<PathBuf, FileRecord>,
    pub procedure_predicates: HashMap<String, Vec<crate::parser::PlPredicate>>,
    pub routine_parameters: HashMap<String, Vec<crate::parser::RoutineParameter>>,
    pub preserved_indexes: PreservedSqlIndexes,
    pub stashed_edges: Vec<StashedBoundaryEdge>,
    pub expanded_evict_paths: HashSet<PathBuf>,
}

/// The non-graph inputs of the incremental store constructors (4c-3b), bundled so the
/// spill-aware variant stays within clippy's arity limit. `IncrementalSnapshot` plus the
/// caller's freshly re-parsed file set.
pub struct IncrementalBuildInputs<'a> {
    pub preserved_indexes: PreservedSqlIndexes,
    pub reindexed_files: &'a HashSet<PathBuf>,
    pub procedure_predicates: HashMap<String, Vec<crate::parser::PlPredicate>>,
    pub routine_parameters: HashMap<String, Vec<crate::parser::RoutineParameter>>,
    pub manifest: HashMap<PathBuf, FileRecord>,
}

/// Pre-computed lightweight summary of a graph node for fast listing/filtering.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeSummary {
    pub id: usize,
    pub key: String,
    pub key_lower: String,
    pub type_tag: String,
    pub in_degree: usize,
    pub out_degree: usize,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphStore {
    pub version: u32,
    pub project_name: String,
    pub created_at: u64,
    pub updated_at: u64,

    graph: CodeGraph,
    #[serde(skip)]
    node_key_index: HashMap<NodeKey, NodeIndex>,
    #[serde(skip)]
    node_summaries: Vec<NodeSummary>,

    #[serde(skip)]
    file_nodes: HashMap<PathBuf, Vec<NodeKey>>,

    manifest: HashMap<PathBuf, FileRecord>,

    /// Index: type tag → list of NodeIndex (e.g., "proc" → [idx1, idx2, ...])
    #[serde(skip)]
    type_tag_index: HashMap<String, Vec<NodeIndex>>,
    /// Index: lowercase name → list of (NodeIndex, display_key) for prefix/substring search
    #[serde(skip)]
    name_index: Vec<(String, NodeIndex)>,
    /// Index: schema name → list of NodeIndex
    #[serde(skip)]
    schema_index: HashMap<String, Vec<NodeIndex>>,
    /// Index: EdgeCategory → list of EdgeIndex for fast edge-type filtering
    #[serde(skip)]
    edge_category_index: HashMap<String, Vec<petgraph::graph::EdgeIndex>>,
    /// Index: normalized SQL fingerprint → list of (NodeIndex, display_key)
    /// Built from MappedStatement and JavaSql nodes for O(1) lookup.
    #[serde(default)]
    sql_fingerprint_index: HashMap<String, Vec<(NodeIndex, String)>>,
    /// Index: lock clause kind key → list of (NodeIndex, display_key)
    /// Built from ogsql-parser AST for O(1) lookup of FOR UPDATE / FOR SHARE etc.
    #[serde(default)]
    lock_clause_index: HashMap<String, Vec<(NodeIndex, String)>>,
    /// Routine NodeKey string (`proc:...` / `func:...`) → PL IF/CASE predicates.
    #[serde(default)]
    pub procedure_predicates: HashMap<String, Vec<crate::parser::PlPredicate>>,
    /// Routine NodeKey string → declared parameters, in signature order (#181).
    #[serde(default)]
    pub routine_parameters: HashMap<String, Vec<crate::parser::RoutineParameter>>,
    /// Identity of the records container this store's `BodySqlSlot::Stored` pointers
    /// belong to (v18+, issue #202 Tier 4). `None` means the store keeps every body
    /// inline and therefore needs no container at all.
    ///
    /// Persisted, so a store and its sidecar can be cross-checked on load; a
    /// disagreement is `CodeWebError::SidecarMismatch`, never an empty body.
    #[serde(default)]
    sidecar: Option<SidecarMeta>,
    /// Count of `BodySql` records the container holds — the leading region that
    /// [`Self::body_source`] zips against the graph's `Stored` body carriers. Kept apart
    /// from `sidecar.record_count` (which is now bodies **plus** column-analysis records)
    /// because the sequential body scan must not be disauthorized by the presence of
    /// column-analysis records behind it (issue #202 Tier 4 §5.3).
    #[serde(default)]
    sidecar_body_records: Option<u32>,
    /// Live reader over `sidecar`'s file. Rebuilt by `load_bincode`/`save_bincode`
    /// and never serialized; shared with `Clone` so a store copy keeps hydrating.
    #[serde(skip)]
    records: Option<std::sync::Arc<SidecarReader>>,
    /// Transient build-time container (issue #202 Tier 4 §5.4, 4c-2), attached by
    /// `Project::analyze` right after the graph is built. Never serialized: `flush_records`
    /// rewrites every spill-referencing slot to canonical offsets during the save, and
    /// dropping the last handle deletes the temp file — a spill can therefore never be
    /// reachable from a loaded store.
    #[serde(skip, default)]
    build_spill: Option<std::sync::Arc<sidecar::BuildColumnSpill>>,
    /// Bounded (byte- and entry-capped, §5.3) cache of hydrated column analyses, keyed
    /// by `(generation, offset)` so two stores sharing this `Arc` can never cross containers.
    /// Never serialized; a re-flush or reopen clears it with the reader it belongs to.
    #[serde(skip, default)]
    ca_cache: std::sync::Arc<std::sync::Mutex<ColumnAnalysisCache>>,
    /// Where the container was last read from, kept only so an error can name the
    /// file when `records` is absent but the graph still holds pointers into it.
    #[serde(skip)]
    records_path: Option<std::path::PathBuf>,
}

/// Bodies above this stay a preview in JSON responses (§4.3-6/7). The largest delivery
/// corpus procedure is 1.3 MB, which no tool result should carry unasked.
pub const BODY_SQL_PREVIEW_LIMIT: u64 = 64 * 1024;

/// Characters of SQL text each fragment keeps once a body is previewed.
pub const BODY_SQL_PREVIEW_CHARS: usize = 400;

/// One routine's hydrated body, as a JSON response should render it (§4.3-6/7).
///
/// From v18 the text lives in the records container, so a response reads the single node
/// it renders and the peak stays at the largest body instead of at every body. Only
/// `truncated` bodies have their text cut, by [`Self::text`]; fragment order and the
/// fragment set never change, so a pre-sidecar consumer still sees the same array.
pub struct BodySqlPreview {
    pub fragments: Vec<ProcedureBodySql>,
    /// Whole body size, from the slot — available without hydrating.
    pub total_bytes: u64,
    pub truncated: bool,
}

impl BodySqlPreview {
    /// Text of `fragment` for the response: complete unless the body was previewed.
    pub fn text<'a>(&self, fragment: &'a ProcedureBodySql) -> &'a str {
        if !self.truncated {
            return &fragment.sql_text;
        }
        match fragment.sql_text.char_indices().nth(BODY_SQL_PREVIEW_CHARS) {
            Some((cut, _)) => &fragment.sql_text[..cut],
            None => &fragment.sql_text,
        }
    }
}

/// Entry cap for the hydrated column-analysis cache (issue #202 §5.3: "≤ 512 条").
const CA_CACHE_MAX_ENTRIES: usize = 512;

/// Byte cap for the hydrated column-analysis cache (issue #202 §5.3: "≤ 8 MB"). Measured
/// against each record's on-disk length, the quantity the resident budget actually trades.
const CA_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Byte- and entry-bounded LRU of hydrated `ColumnAnalysis` values, keyed by
/// `(generation, offset)` (§5.3): the generation component lets several stores that share
/// this `Arc` never serve a record that belongs to another container. Kept small and
/// linear because a lineage query touches at most a routine's neighbours, so 512 entries
/// already cover realistic working sets without a hash ring.
#[derive(Debug, Default)]
struct ColumnAnalysisCache {
    map: HashMap<(u64, u64), (crate::parser::ColumnAnalysis, u32)>,
    /// Access order, oldest first. `VecDeque` is fine at the 512-entry ceiling.
    order: std::collections::VecDeque<(u64, u64)>,
    bytes: usize,
}

impl ColumnAnalysisCache {
    fn get(&mut self, key: (u64, u64)) -> Option<crate::parser::ColumnAnalysis> {
        let (analysis, _) = self.map.get(&key)?.clone();
        // Refresh recency: move the key to the back of the order deque.
        if let Some(pos) = self.order.iter().position(|k| *k == key) {
            self.order.remove(pos);
            self.order.push_back(key);
        }
        Some(analysis)
    }

    fn insert(&mut self, key: (u64, u64), analysis: crate::parser::ColumnAnalysis, cost: u32) {
        if self.map.contains_key(&key) {
            return;
        }
        self.bytes += cost as usize;
        self.map.insert(key, (analysis, cost));
        self.order.push_back(key);
        // Evict least-recently-used until both caps hold again. A single record larger than
        // the whole byte budget is still kept (one entry) so a query for it can succeed;
        // the entry cap bounds how many such records accumulate.
        while (self.map.len() > CA_CACHE_MAX_ENTRIES || self.bytes > CA_CACHE_MAX_BYTES)
            && self.map.len() > 1
        {
            match self.order.pop_front() {
                Some(evict) => {
                    if let Some((_, cost)) = self.map.remove(&evict) {
                        self.bytes -= cost as usize;
                    }
                }
                None => break,
            }
        }
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
        self.bytes = 0;
    }
}

#[allow(dead_code)]
impl GraphStore {
    pub fn new(project_name: &str) -> Self {
        let now = timestamp_ms();
        Self {
            version: STORE_VERSION,
            project_name: project_name.to_string(),
            created_at: now,
            updated_at: now,
            graph: CodeGraph::new(),
            node_key_index: HashMap::new(),
            node_summaries: Vec::new(),
            file_nodes: HashMap::new(),
            manifest: HashMap::new(),
            type_tag_index: HashMap::new(),
            name_index: Vec::new(),
            schema_index: HashMap::new(),
            edge_category_index: HashMap::new(),
            sql_fingerprint_index: HashMap::new(),
            lock_clause_index: HashMap::new(),
            procedure_predicates: HashMap::new(),
            routine_parameters: HashMap::new(),
            sidecar: None,
            sidecar_body_records: None,
            records: None,
            records_path: None,
            ca_cache: Default::default(),
            build_spill: None,
        }
    }

    pub fn from_graph(project_name: &str, graph: CodeGraph) -> Self {
        let sql_fingerprint_index = Self::build_sql_fingerprint_index(&graph);
        let lock_clause_index = Self::build_lock_clause_index(&graph);
        Self::new_indexed(
            project_name,
            graph,
            sql_fingerprint_index,
            lock_clause_index,
        )
    }

    /// 4c-3b (issue #202): full-build store constructor for graphs whose bodies were
    /// already externalized into the build spill by `GraphBuilder::spill_body_sql`. The
    /// eager indexes read the spilled payloads per node (one fragment list alive at a
    /// time) instead of the inline slots; a `None` spill is the old resident path.
    /// 4c-3c: the eager pass itself lives in the [`Self::attach_graph_indexes`] seam now;
    /// this constructor is `from_graph_unindexed` + one attach, unchanged in output.
    pub fn from_graph_with_spill(
        project_name: &str,
        graph: CodeGraph,
        build_spill: Option<&std::sync::Arc<sidecar::BuildColumnSpill>>,
    ) -> crate::error::Result<Self> {
        let mut store = Self::from_graph_unindexed(project_name, graph);
        store.attach_graph_indexes(build_spill)?;
        Ok(store)
    }

    /// 4c-3c (issue #202 §11.3 L2): constructor seam for Tier 5a — a store WITHOUT the
    /// eagerly-derived SQL maps. A shard flush must not rebuild the global
    /// fingerprint/lock index per shard, so shard stores come from here and exactly one
    /// [`Self::attach_graph_indexes`] runs after the merged graph is final. Everything
    /// else (linear indexes, timestamps) matches [`Self::from_graph`].
    pub fn from_graph_unindexed(project_name: &str, graph: CodeGraph) -> Self {
        Self::new_indexed(project_name, graph, HashMap::new(), HashMap::new())
    }

    /// 4c-3c counterpart of the `from_graph*` eager pass: builds both derived maps with
    /// the same walks (and the same 4c-3b spill provider) and *replaces* the store's
    /// current maps. Insertion order is untouched because the walk stays in
    /// `node_indices` order, so an attached store equals the constructor output
    /// index-for-index and entry-for-entry.
    pub fn attach_graph_indexes(
        &mut self,
        build_spill: Option<&std::sync::Arc<sidecar::BuildColumnSpill>>,
    ) -> crate::error::Result<()> {
        let (sql_fingerprint_index, lock_clause_index) = match build_spill {
            Some(spill) => (
                Self::build_sql_fingerprint_index_from_spill(&self.graph, spill)?,
                Self::build_lock_clause_index_from_spill(&self.graph, spill)?,
            ),
            None => (
                Self::build_sql_fingerprint_index(&self.graph),
                Self::build_lock_clause_index(&self.graph),
            ),
        };
        self.sql_fingerprint_index = sql_fingerprint_index;
        self.lock_clause_index = lock_clause_index;
        Ok(())
    }

    fn new_indexed(
        project_name: &str,
        graph: CodeGraph,
        sql_fingerprint_index: HashMap<String, Vec<(NodeIndex, String)>>,
        lock_clause_index: HashMap<String, Vec<(NodeIndex, String)>>,
    ) -> Self {
        let now = timestamp_ms();
        let mut store = Self {
            version: STORE_VERSION,
            project_name: project_name.to_string(),
            created_at: now,
            updated_at: now,
            graph,
            node_key_index: HashMap::new(),
            node_summaries: Vec::new(),
            file_nodes: HashMap::new(),
            manifest: HashMap::new(),
            type_tag_index: HashMap::new(),
            name_index: Vec::new(),
            schema_index: HashMap::new(),
            edge_category_index: HashMap::new(),
            sql_fingerprint_index,
            lock_clause_index,
            procedure_predicates: HashMap::new(),
            routine_parameters: HashMap::new(),
            sidecar: None,
            sidecar_body_records: None,
            records: None,
            records_path: None,
            ca_cache: Default::default(),
            build_spill: None,
        };
        store.rebuild_graph_indexes();
        store
    }

    /// Rebuilds the linearly-derivable graph indexes skipped from on-disk storage.
    fn rebuild_graph_indexes(&mut self) {
        let node_count = self.graph.node_count();
        self.node_key_index.clear();
        self.node_key_index.reserve(node_count);
        self.node_summaries.clear();
        self.node_summaries.reserve(node_count);
        self.file_nodes.clear();
        self.type_tag_index.clear();
        self.name_index.clear();
        self.name_index.reserve(node_count);
        self.schema_index.clear();
        self.edge_category_index.clear();

        for idx in self.graph.node_indices() {
            let node = &self.graph[idx];
            let key = NodeKey::from_node(node);
            let key_str = key.to_string();
            let key_lower = key_str.to_lowercase();
            let tag = node_type_tag(node).to_string();

            if let Some(file) = node_source_file(node) {
                self.file_nodes.entry(file).or_default().push(key.clone());
            }
            self.node_key_index.insert(key, idx);

            self.type_tag_index
                .entry(tag.clone())
                .or_default()
                .push(idx);
            self.name_index.push((key_lower.clone(), idx));

            if let Some(schema) = extract_schema(node) {
                self.schema_index
                    .entry(schema.to_lowercase())
                    .or_default()
                    .push(idx);
            }

            let in_deg = self
                .graph
                .neighbors_directed(idx, petgraph::Direction::Incoming)
                .count();
            let out_deg = self
                .graph
                .neighbors_directed(idx, petgraph::Direction::Outgoing)
                .count();
            self.node_summaries.push(NodeSummary {
                id: idx.index(),
                key: key_str,
                key_lower,
                type_tag: tag,
                in_degree: in_deg,
                out_degree: out_deg,
            });
        }
        self.name_index.sort_by(|a, b| a.0.cmp(&b.0));

        use crate::graph::EdgeCategory;
        for edge_idx in self.graph.edge_indices() {
            let cat = self.graph[edge_idx].category();
            let key = match cat {
                EdgeCategory::Call => "call",
                EdgeCategory::Composition => "composition",
                EdgeCategory::DataFlow => "dataflow",
                EdgeCategory::Reference => "reference",
                EdgeCategory::Inheritance => "inheritance",
            };
            self.edge_category_index
                .entry(key.to_string())
                .or_default()
                .push(edge_idx);
        }
    }

    /// Body texts the eager indexes are built from (§4.2: indexing happens before the
    /// flush, so the slots still hold their fragments).
    ///
    /// Reached only with a `None` `streamed` argument — i.e. `from_graph` (nothing flushed
    /// yet), the incremental reindex of freshly-parsed nodes, and the `build_*_index`
    /// wrappers those share. A streamed rebuild instead passes `Some(fragments)` pulled from
    /// the container scan, so it never hits this fallback with a stored slot. A stored slot
    /// reaching *here* would silently shrink the index, so debug builds say so loudly.
    fn indexable_body_texts(slot: &BodySqlSlot) -> Vec<&str> {
        debug_assert!(
            !slot.is_stored(),
            "body_sql was flushed to the records container before indexing; hydrate first"
        );
        match slot {
            BodySqlSlot::Inline(fragments) => {
                fragments.iter().map(|s| s.sql_text.as_str()).collect()
            }
            BodySqlSlot::Stored { .. } => Vec::new(),
        }
    }

    /// Body texts for the indexers, from a streamed record when the caller is walking the
    /// container (`rebuild_sql_indexes_streamed`), else from the inline slot. Keeping the
    /// two paths in one function is what lets a streamed rebuild reproduce the exact
    /// per-key insert order of a fully-hydrated one.
    fn body_texts_for_index<'f>(
        slot: &'f BodySqlSlot,
        streamed: Option<&'f Vec<ProcedureBodySql>>,
    ) -> Vec<&'f str> {
        match streamed {
            Some(fragments) => fragments.iter().map(|s| s.sql_text.as_str()).collect(),
            None => Self::indexable_body_texts(slot),
        }
    }

    fn build_sql_fingerprint_index(graph: &CodeGraph) -> HashMap<String, Vec<(NodeIndex, String)>> {
        let mut index: HashMap<String, Vec<(NodeIndex, String)>> = HashMap::new();
        for idx in graph.node_indices() {
            Self::index_sql_fingerprint_for_node(graph, idx, &mut index, None);
        }
        index
    }

    fn index_sql_fingerprint_for_node(
        graph: &CodeGraph,
        idx: NodeIndex,
        index: &mut HashMap<String, Vec<(NodeIndex, String)>>,
        streamed: Option<&Vec<ProcedureBodySql>>,
    ) {
        match &graph[idx] {
            Node::MappedStatement {
                sql: Some(sql_text),
                namespace,
                statement_id,
                ..
            } => {
                let fp = sql_match::sql_fingerprint(sql_text);
                let display_key = format!("mapper:{}.{}", namespace, statement_id);
                index.entry(fp).or_default().push((idx, display_key));
            }
            Node::JavaSql {
                sql: Some(sql_text),
                class_name,
                method_name,
                line,
                ..
            } => {
                let fp = sql_match::sql_fingerprint(sql_text);
                let ctx = match (class_name, method_name) {
                    (Some(c), Some(m)) => format!("{}.{}", c, m),
                    (Some(c), None) => c.clone(),
                    (None, Some(m)) => m.clone(),
                    (None, None) => "?".to_string(),
                };
                let display_key = format!("javasql:{}:{}", ctx, line);
                index.entry(fp).or_default().push((idx, display_key));
            }
            Node::Procedure { id, body_sql, .. } => {
                if body_sql.is_empty() {
                    return;
                }
                let display_key = format!("proc:{}", id);
                for sql_text in Self::body_texts_for_index(body_sql, streamed) {
                    let fp = sql_match::sql_fingerprint(sql_text);
                    index
                        .entry(fp)
                        .or_default()
                        .push((idx, display_key.clone()));
                }
            }
            Node::Function { id, body_sql, .. } => {
                if body_sql.is_empty() {
                    return;
                }
                let display_key = format!("func:{}", id);
                for sql_text in Self::body_texts_for_index(body_sql, streamed) {
                    let fp = sql_match::sql_fingerprint(sql_text);
                    index
                        .entry(fp)
                        .or_default()
                        .push((idx, display_key.clone()));
                }
            }
            _ => {}
        }
    }

    fn build_lock_clause_index(graph: &CodeGraph) -> HashMap<String, Vec<(NodeIndex, String)>> {
        let mut index: HashMap<String, Vec<(NodeIndex, String)>> = HashMap::new();
        for idx in graph.node_indices() {
            Self::index_lock_clause_for_node(graph, idx, &mut index, None);
        }
        index
    }

    /// The one body reader for the 4c-3b indexing seam: a `Stored` slot tagged into the
    /// build spill is decoded here so the per-node indexers keep receiving their fragments
    /// through the existing `streamed` argument. Untagged `Stored` (carried from a previous
    /// save) and `Inline` slots return `None` and keep their established paths — the
    /// carried nodes are covered by the preserved-index remap, never by a rebuild.
    fn spilled_body_fragments(
        spill: &sidecar::BuildColumnSpill,
        graph: &CodeGraph,
        idx: NodeIndex,
    ) -> crate::error::Result<Option<Vec<ProcedureBodySql>>> {
        match &graph[idx] {
            Node::Procedure { body_sql, .. } | Node::Function { body_sql, .. } => match body_sql {
                BodySqlSlot::Stored { sidecar, .. } if sidecar::BuildColumnSpill::owns(sidecar) => {
                    spill.read::<Vec<ProcedureBodySql>>(sidecar).map(Some)
                }
                _ => Ok(None),
            },
            _ => Ok(None),
        }
    }

    /// Streaming twins of the `build_*_index` wrappers: one spilled body is decoded,
    /// consumed, and dropped per node, so the index pass adds a single record to the peak
    /// instead of re-materializing every body (§4.2's insert order is untouched because the
    /// walk stays in `node_indices` order).
    fn build_sql_fingerprint_index_from_spill(
        graph: &CodeGraph,
        spill: &sidecar::BuildColumnSpill,
    ) -> crate::error::Result<HashMap<String, Vec<(NodeIndex, String)>>> {
        let mut index: HashMap<String, Vec<(NodeIndex, String)>> = HashMap::new();
        for idx in graph.node_indices() {
            let streamed = Self::spilled_body_fragments(spill, graph, idx)?;
            Self::index_sql_fingerprint_for_node(graph, idx, &mut index, streamed.as_ref());
        }
        Ok(index)
    }

    fn build_lock_clause_index_from_spill(
        graph: &CodeGraph,
        spill: &sidecar::BuildColumnSpill,
    ) -> crate::error::Result<HashMap<String, Vec<(NodeIndex, String)>>> {
        let mut index: HashMap<String, Vec<(NodeIndex, String)>> = HashMap::new();
        for idx in graph.node_indices() {
            let streamed = Self::spilled_body_fragments(spill, graph, idx)?;
            Self::index_lock_clause_for_node(graph, idx, &mut index, streamed.as_ref());
        }
        Ok(index)
    }

    fn index_lock_clause_for_node(
        graph: &CodeGraph,
        idx: NodeIndex,
        index: &mut HashMap<String, Vec<(NodeIndex, String)>>,
        streamed: Option<&Vec<ProcedureBodySql>>,
    ) {
        let (display_key, sql_texts): (String, Vec<&str>) = match &graph[idx] {
            Node::MappedStatement {
                sql: Some(sql_text),
                namespace,
                statement_id,
                ..
            } => (
                format!("mapper:{}.{}", namespace, statement_id),
                vec![sql_text.as_str()],
            ),
            Node::JavaSql {
                sql: Some(sql_text),
                class_name,
                method_name,
                line,
                ..
            } => {
                let ctx = match (class_name, method_name) {
                    (Some(c), Some(m)) => format!("{}.{}", c, m),
                    (Some(c), None) => c.clone(),
                    (None, Some(m)) => m.clone(),
                    (None, None) => "?".to_string(),
                };
                (format!("javasql:{}:{}", ctx, line), vec![sql_text.as_str()])
            }
            Node::Procedure { id, body_sql, .. } => (
                format!("proc:{}", id),
                Self::body_texts_for_index(body_sql, streamed),
            ),
            Node::Function { id, body_sql, .. } => (
                format!("func:{}", id),
                Self::body_texts_for_index(body_sql, streamed),
            ),
            _ => return,
        };
        for sql in sql_texts {
            if let Some(kind) = sql_match::detect_lock_clause_in_sql(sql) {
                index
                    .entry(kind.index_key().to_string())
                    .or_default()
                    .push((idx, display_key.clone()));
            }
        }
    }

    /// Evict nodes/edges belonging to `dirty_paths` (plus package spec/body peer
    /// files sharing a `Node::Package`), stash incoming boundary edges from
    /// surviving nodes, prune orphaned implicit/unresolved/builtin nodes, and
    /// preserve surviving SQL/lock indexes keyed by `NodeKey`.
    pub fn prepare_incremental_update(
        mut self,
        dirty_paths: &HashSet<PathBuf>,
    ) -> IncrementalSnapshot {
        use crate::parser::fingerprint::canonical_key;

        let mut expanded_evict_paths = dirty_paths.clone();
        let mut expanded_evict_canon: HashSet<PathBuf> = expanded_evict_paths
            .iter()
            .map(|p| canonical_key(p))
            .collect();
        let is_evicted_path = |p: &Path, exact: &HashSet<PathBuf>, canon: &HashSet<PathBuf>| {
            exact.contains(p) || canon.contains(&canonical_key(p))
        };

        for pkg_idx in self.graph.node_indices() {
            if !matches!(&self.graph[pkg_idx], Node::Package { .. }) {
                continue;
            }
            let mut peer_files: HashSet<PathBuf> = HashSet::new();
            if let Some(f) = node_source_file(&self.graph[pkg_idx]) {
                peer_files.insert(f);
            }
            for edge_ref in self
                .graph
                .edges_directed(pkg_idx, petgraph::Direction::Outgoing)
            {
                if matches!(edge_ref.weight(), crate::graph::Edge::ContainsRoutine) {
                    if let Some(f) = node_source_file(&self.graph[edge_ref.target()]) {
                        peer_files.insert(f);
                    }
                }
            }
            if peer_files
                .iter()
                .any(|p| is_evicted_path(p, &expanded_evict_paths, &expanded_evict_canon))
            {
                for peer in peer_files {
                    expanded_evict_canon.insert(canonical_key(&peer));
                    expanded_evict_paths.insert(peer);
                }
            }
        }

        let mut evict_nodes: HashSet<NodeIndex> = HashSet::new();
        let mut evicted_key_strings: HashSet<String> = HashSet::new();
        for idx in self.graph.node_indices() {
            let node = &self.graph[idx];
            if matches!(node, Node::BuiltinFunction { .. } | Node::Unresolved { .. }) {
                continue;
            }
            if let Some(file) = node_source_file(node) {
                if is_evicted_path(&file, &expanded_evict_paths, &expanded_evict_canon) {
                    evict_nodes.insert(idx);
                    evicted_key_strings.insert(NodeKey::from_node(node).to_string());
                }
            }
        }

        let mut preserved_fingerprints: HashMap<String, Vec<(NodeKey, String)>> = HashMap::new();
        for (fp, entries) in self.sql_fingerprint_index {
            let kept: Vec<(NodeKey, String)> = entries
                .into_iter()
                .filter_map(|(idx, display)| {
                    if evict_nodes.contains(&idx) {
                        return None;
                    }
                    let node = self.graph.node_weight(idx)?;
                    Some((NodeKey::from_node(node), display))
                })
                .collect();
            if !kept.is_empty() {
                preserved_fingerprints.insert(fp, kept);
            }
        }

        let mut preserved_locks: HashMap<String, Vec<(NodeKey, String)>> = HashMap::new();
        for (kind, entries) in self.lock_clause_index {
            let kept: Vec<(NodeKey, String)> = entries
                .into_iter()
                .filter_map(|(idx, display)| {
                    if evict_nodes.contains(&idx) {
                        return None;
                    }
                    let node = self.graph.node_weight(idx)?;
                    Some((NodeKey::from_node(node), display))
                })
                .collect();
            if !kept.is_empty() {
                preserved_locks.insert(kind, kept);
            }
        }

        self.procedure_predicates
            .retain(|k, _| !evicted_key_strings.contains(k));
        self.routine_parameters
            .retain(|k, _| !evicted_key_strings.contains(k));

        let mut stashed_edges: Vec<StashedBoundaryEdge> = Vec::new();
        let mut dirty_file_edges: Vec<petgraph::graph::EdgeIndex> = Vec::new();
        for edge_idx in self.graph.edge_indices() {
            let Some((src, dst)) = self.graph.edge_endpoints(edge_idx) else {
                continue;
            };
            let edge_from_dirty_file = edge_source_file(&self.graph[edge_idx])
                .is_some_and(|p| is_evicted_path(p, &expanded_evict_paths, &expanded_evict_canon));
            if edge_from_dirty_file {
                dirty_file_edges.push(edge_idx);
                continue;
            }
            if !evict_nodes.contains(&src) && evict_nodes.contains(&dst) {
                stashed_edges.push(StashedBoundaryEdge {
                    src_key: NodeKey::from_node(&self.graph[src]),
                    dst_key: NodeKey::from_node(&self.graph[dst]),
                    dst_node: self.graph[dst].clone(),
                    edge: self.graph[edge_idx].clone(),
                });
            }
        }

        crate::graph::remove_edges_descending(&mut self.graph, dirty_file_edges);

        // Descending index order keeps every pending NodeIndex valid under petgraph swap-remove.
        let mut evict_list: Vec<NodeIndex> = evict_nodes.into_iter().collect();
        evict_list.sort_unstable_by_key(|a| std::cmp::Reverse(a.index()));
        for idx in evict_list {
            self.graph.remove_node(idx);
        }

        loop {
            let mut orphans: Vec<NodeIndex> = self
                .graph
                .node_indices()
                .filter(|&idx| {
                    let is_prunable = matches!(
                        &self.graph[idx],
                        Node::Unresolved { .. }
                            | Node::BuiltinFunction { .. }
                            | Node::Table {
                                explicit: false,
                                location: None,
                                ..
                            }
                            | Node::View {
                                explicit: false,
                                location: None,
                                ..
                            }
                            | Node::Sequence {
                                explicit: false,
                                location: None,
                                ..
                            }
                    );
                    if !is_prunable {
                        return false;
                    }
                    self.graph
                        .neighbors_directed(idx, petgraph::Direction::Incoming)
                        .next()
                        .is_none()
                        && self
                            .graph
                            .neighbors_directed(idx, petgraph::Direction::Outgoing)
                            .next()
                            .is_none()
                })
                .collect();
            if orphans.is_empty() {
                break;
            }
            orphans.sort_unstable_by_key(|a| std::cmp::Reverse(a.index()));
            for idx in orphans {
                self.graph.remove_node(idx);
            }
        }

        IncrementalSnapshot {
            graph: self.graph,
            manifest: self.manifest,
            procedure_predicates: self.procedure_predicates,
            routine_parameters: self.routine_parameters,
            preserved_indexes: PreservedSqlIndexes {
                sql_fingerprints: preserved_fingerprints,
                lock_clauses: preserved_locks,
                // The surviving nodes keep their pointers, so the container they point
                // into travels with them (§4.4). Pointers with no container are caught
                // by `flush_body_sql`/`node_body_sql`; a store that never flushed has
                // neither and legitimately carries `None`.
                carried_records: match (self.sidecar, self.records.take(), self.records_path.take())
                {
                    (Some(meta), Some(reader), Some(path)) => {
                        Some(CarriedRecords { meta, reader, path })
                    }
                    _ => None,
                },
            },
            stashed_edges,
            expanded_evict_paths,
        }
    }

    /// Reconstruct a `GraphStore` after incremental graph updates: rebuilds
    /// linear derived graph indexes, remaps preserved SQL/lock indexes by
    /// `NodeKey`, and indexes only nodes belonging to `reindexed_files`.
    ///
    pub fn from_incremental_graph(
        project_name: &str,
        graph: CodeGraph,
        preserved_indexes: PreservedSqlIndexes,
        reindexed_files: &HashSet<PathBuf>,
        procedure_predicates: HashMap<String, Vec<crate::parser::PlPredicate>>,
        routine_parameters: HashMap<String, Vec<crate::parser::RoutineParameter>>,
        manifest: HashMap<PathBuf, FileRecord>,
    ) -> Self {
        let inputs = IncrementalBuildInputs {
            preserved_indexes,
            reindexed_files,
            procedure_predicates,
            routine_parameters,
            manifest,
        };
        Self::from_incremental_graph_impl(project_name, graph, inputs, &HashMap::new())
    }

    /// 4c-3b (issue #202): incremental twin of [`Self::from_graph_with_spill`]. The delta
    /// re-index normally reads the freshly-parsed nodes' bodies from their inline slots;
    /// when `spill_body_sql` has already externalized them, their payloads are preloaded
    /// per node here. The preload is bounded by the edited-file slice — surviving nodes ride
    /// the preserved-index remap and are never re-read — so the incremental peak stays
    /// chunk-sized.
    pub fn from_incremental_graph_with_spill(
        project_name: &str,
        graph: CodeGraph,
        inputs: IncrementalBuildInputs<'_>,
        build_spill: Option<&std::sync::Arc<sidecar::BuildColumnSpill>>,
    ) -> crate::error::Result<Self> {
        let spilled = match build_spill {
            None => HashMap::new(),
            Some(spill) => {
                let mut map = HashMap::new();
                for i in Self::reindexed_node_set(&graph, inputs.reindexed_files) {
                    let idx = NodeIndex::new(i);
                    if let Some(fragments) = Self::spilled_body_fragments(spill, &graph, idx)? {
                        map.insert(i, fragments);
                    }
                }
                map
            }
        };
        Ok(Self::from_incremental_graph_impl(
            project_name,
            graph,
            inputs,
            &spilled,
        ))
    }

    /// The nodes of a re-parsed file, via the same exact/canonical path double-match the
    /// delta re-index applies — shared with the spilled-body preload so both agree.
    fn reindexed_node_set(graph: &CodeGraph, reindexed_files: &HashSet<PathBuf>) -> HashSet<usize> {
        let reindexed_canon: HashSet<PathBuf> = reindexed_files
            .iter()
            .map(|p| crate::parser::fingerprint::canonical_key(p))
            .collect();
        let mut set = HashSet::new();
        for idx in graph.node_indices() {
            if let Some(file) = node_source_file(&graph[idx]) {
                if reindexed_files.contains(&file)
                    || reindexed_canon.contains(&crate::parser::fingerprint::canonical_key(&file))
                {
                    set.insert(idx.index());
                }
            }
        }
        set
    }

    fn from_incremental_graph_impl(
        project_name: &str,
        graph: CodeGraph,
        inputs: IncrementalBuildInputs<'_>,
        spilled: &HashMap<usize, Vec<ProcedureBodySql>>,
    ) -> Self {
        let IncrementalBuildInputs {
            preserved_indexes,
            reindexed_files,
            procedure_predicates,
            routine_parameters,
            manifest,
        } = inputs;
        let now = timestamp_ms();
        let carried_records = preserved_indexes.carried_records;
        let (sidecar, records, records_path) = match carried_records {
            Some(carried) => (Some(carried.meta), Some(carried.reader), Some(carried.path)),
            None => (None, None, None),
        };
        let mut store = Self {
            version: STORE_VERSION,
            project_name: project_name.to_string(),
            created_at: now,
            updated_at: now,
            graph,
            node_key_index: HashMap::new(),
            node_summaries: Vec::new(),
            file_nodes: HashMap::new(),
            manifest,
            type_tag_index: HashMap::new(),
            name_index: Vec::new(),
            schema_index: HashMap::new(),
            edge_category_index: HashMap::new(),
            sql_fingerprint_index: HashMap::new(),
            lock_clause_index: HashMap::new(),
            procedure_predicates,
            routine_parameters,
            sidecar,
            // The carried container is stale for the edited graph: the next save's
            // `flush_records` recomputes both the container and this count. Until then the
            // sequential body scan stays disauthorized (`None` never equals a carrier
            // count), which is the safe fallback, not a correctness loss.
            sidecar_body_records: None,
            records,
            records_path,
            ca_cache: Default::default(),
            build_spill: None,
        };
        store.rebuild_graph_indexes();

        for (fp, entries) in preserved_indexes.sql_fingerprints {
            for (key, display) in entries {
                if let Some(&idx) = store.node_key_index.get(&key) {
                    store
                        .sql_fingerprint_index
                        .entry(fp.clone())
                        .or_default()
                        .push((idx, display));
                }
            }
        }
        for (kind, entries) in preserved_indexes.lock_clauses {
            for (key, display) in entries {
                if let Some(&idx) = store.node_key_index.get(&key) {
                    store
                        .lock_clause_index
                        .entry(kind.clone())
                        .or_default()
                        .push((idx, display));
                }
            }
        }

        if !reindexed_files.is_empty() {
            let targets = Self::reindexed_node_set(&store.graph, reindexed_files);
            for idx in store.graph.node_indices() {
                if !targets.contains(&idx.index()) {
                    continue;
                }
                Self::index_sql_fingerprint_for_node(
                    &store.graph,
                    idx,
                    &mut store.sql_fingerprint_index,
                    spilled.get(&idx.index()),
                );
                Self::index_lock_clause_for_node(
                    &store.graph,
                    idx,
                    &mut store.lock_clause_index,
                    spilled.get(&idx.index()),
                );
            }
        }

        store
    }

    pub fn set_procedure_predicates(
        &mut self,
        predicates: HashMap<String, Vec<crate::parser::PlPredicate>>,
    ) {
        self.procedure_predicates = predicates;
    }

    pub fn set_routine_parameters(
        &mut self,
        parameters: HashMap<String, Vec<crate::parser::RoutineParameter>>,
    ) {
        self.routine_parameters = parameters;
    }

    pub fn graph(&self) -> &CodeGraph {
        &self.graph
    }

    #[allow(dead_code)]
    pub fn partition(
        &self,
        config: &crate::graph::cluster::ClusterConfig,
    ) -> crate::graph::cluster::PartitionReport {
        crate::graph::cluster::partition(&self.graph, config)
    }

    /// True when any persisted derived graph index is missing or stale.
    ///
    /// `node_key_index` is deliberately excluded from the criteria: several
    /// legitimate node shapes collapse to the same `NodeKey` (e.g. multiple
    /// anonymous `CREATE INDEX` on the same table all fold to `idx:<table>`)
    /// and `rebuild_graph_indexes` uses `HashMap::insert`, so a healthy store
    /// can have `node_key_index.len() < graph.node_count()` permanently. The
    /// three remaining checks are populated in lockstep with `node_key_index`
    /// (one push per node) and are not deduplicated, so any of them being
    /// short already implies `node_key_index` is out of sync — checking the
    /// dedup'd map separately only produces false positives that would
    /// discard dynamic XML variant fingerprints injected by
    /// [`GraphStore::enrich_fingerprint_index_with_variants`].
    pub fn needs_index_rebuild(&self) -> bool {
        let expected = self.graph.node_count();
        self.node_summaries.len() != expected
            || self.name_index.len() != expected
            || self.type_tag_index.values().map(|v| v.len()).sum::<usize>() != expected
    }

    pub fn ensure_consistency(&mut self) {
        if !self.needs_index_rebuild() {
            return;
        }
        let expected = self.graph.node_count();
        eprintln!(
            "store: stale indexes (node_summaries {}/{}, name_index {}, type_tag_index total {}), rebuilding...",
            self.node_summaries.len(),
            expected,
            self.name_index.len(),
            self.type_tag_index.values().map(|v| v.len()).sum::<usize>(),
        );
        self.rebuild_secondary_indexes();
    }

    pub fn ensure_consistency_with_progress(&mut self) {
        if !self.needs_index_rebuild() {
            return;
        }
        let expected = self.graph.node_count();
        // The fingerprint and lock-clause indexes below are derived from body text; they
        // are rebuilt by a single sequential scan (`rebuild_sql_indexes_streamed`) rather
        // than by hydrating every body into an inline slot first.

        let pb = indicatif::ProgressBar::new(expected as u64);
        pb.set_style(
            indicatif::ProgressStyle::with_template(
                "  {spinner} Rebuilding indexes {bar:40.cyan/blue} {pos}/{len} {msg}",
            )
            .unwrap()
            .progress_chars("━━╾─"),
        );
        pb.set_message("node indexes...");

        self.node_key_index.clear();
        self.node_key_index.reserve(expected);
        self.file_nodes.clear();
        self.type_tag_index.clear();
        self.name_index.clear();
        self.name_index.reserve(expected);
        self.schema_index.clear();
        self.edge_category_index.clear();
        self.node_summaries.clear();
        self.node_summaries.reserve(expected);

        for idx in self.graph.node_indices() {
            let node = &self.graph[idx];
            let tag = node_type_tag(node).to_string();
            self.type_tag_index
                .entry(tag.clone())
                .or_default()
                .push(idx);

            let key = NodeKey::from_node(node);
            let key_str = key.to_string();
            let key_lower = key_str.to_lowercase();
            if let Some(file) = node_source_file(node) {
                self.file_nodes.entry(file).or_default().push(key.clone());
            }
            self.node_key_index.insert(key, idx);
            self.name_index.push((key_lower.clone(), idx));

            if let Some(schema) = extract_schema(node) {
                self.schema_index
                    .entry(schema.to_lowercase())
                    .or_default()
                    .push(idx);
            }

            let in_deg = self
                .graph
                .neighbors_directed(idx, petgraph::Direction::Incoming)
                .count();
            let out_deg = self
                .graph
                .neighbors_directed(idx, petgraph::Direction::Outgoing)
                .count();
            self.node_summaries.push(NodeSummary {
                id: idx.index(),
                key: key_str,
                key_lower,
                type_tag: tag,
                in_degree: in_deg,
                out_degree: out_deg,
            });

            pb.inc(1);
        }

        pb.set_message("sorting...");
        self.name_index.sort_by(|a, b| a.0.cmp(&b.0));

        pb.set_style(
            indicatif::ProgressStyle::with_template("  {spinner} Rebuilding edge indexes...")
                .unwrap(),
        );
        use crate::graph::EdgeCategory;
        for edge_idx in self.graph.edge_indices() {
            let cat = self.graph[edge_idx].category();
            let key = match cat {
                EdgeCategory::Call => "call",
                EdgeCategory::Composition => "composition",
                EdgeCategory::DataFlow => "dataflow",
                EdgeCategory::Reference => "reference",
                EdgeCategory::Inheritance => "inheritance",
            };
            self.edge_category_index
                .entry(key.to_string())
                .or_default()
                .push(edge_idx);
        }

        pb.set_message("sql indexes...");
        self.rebuild_sql_indexes_streamed();

        pb.finish_with_message(format!(
            "Indexes rebuilt ({} nodes, {} edges)",
            expected,
            self.graph.edge_count()
        ));
    }

    pub fn node_summaries(&self) -> &[NodeSummary] {
        &self.node_summaries
    }

    pub fn node_key_index(&self) -> &HashMap<NodeKey, NodeIndex> {
        &self.node_key_index
    }

    pub fn manifest(&self) -> &HashMap<PathBuf, FileRecord> {
        &self.manifest
    }

    pub fn file_nodes(&self) -> &HashMap<PathBuf, Vec<NodeKey>> {
        &self.file_nodes
    }

    pub fn stats(&self) -> StoreStats {
        let mut s = StoreStats::default();
        for idx in self.graph.node_indices() {
            match &self.graph[idx] {
                Node::Procedure { .. } => {
                    s.procedures += 1;
                    self.count_body_totals(idx, &mut s);
                }
                Node::Function { .. } => {
                    s.functions += 1;
                    self.count_body_totals(idx, &mut s);
                }
                Node::Unresolved { .. } => s.unresolved += 1,
                Node::MappedStatement { .. } => s.mappers += 1,
                Node::JavaSql { .. } => s.java_sql += 1,
                Node::JavaMethod { .. } => s.java_methods += 1,
                Node::JavaClass { .. } => s.java_classes += 1,
                Node::Table { .. } => s.tables += 1,
                Node::View { .. } => s.views += 1,
                Node::Package { .. } => s.packages += 1,
                Node::Trigger { .. } => s.triggers += 1,
                Node::Type { .. } => s.types += 1,
                Node::Sequence { .. } => s.sequences += 1,
                Node::Index { .. } => s.indexes += 1,
                Node::MaterializedView { .. } => s.materialized_views += 1,
                Node::Synonym { .. } => s.synonyms += 1,
                Node::Event { .. } => s.events += 1,
                Node::BuiltinFunction { .. } => s.builtin_functions += 1,
                Node::Custom { .. } => s.custom_nodes += 1,
                Node::JspPage { .. } => s.jsp_pages += 1,
                Node::JspSql { .. } => s.jsp_sql += 1,
            }
        }
        s.edges = self.graph.edge_count();
        s.files = self.manifest.len();
        s
    }

    pub fn nodes_by_type(&self, type_tag: &str) -> &[NodeIndex] {
        self.type_tag_index
            .get(type_tag)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    pub fn name_index(&self) -> &[(String, NodeIndex)] {
        &self.name_index
    }

    pub fn schema_index(&self) -> &HashMap<String, Vec<NodeIndex>> {
        &self.schema_index
    }

    pub fn edges_by_category(&self, category: &str) -> &[petgraph::graph::EdgeIndex] {
        self.edge_category_index.get(category).map_or(&[], |v| v)
    }

    pub fn sql_fingerprint_index(&self) -> &HashMap<String, Vec<(NodeIndex, String)>> {
        &self.sql_fingerprint_index
    }

    pub fn lock_clause_index(&self) -> &HashMap<String, Vec<(NodeIndex, String)>> {
        &self.lock_clause_index
    }

    /// Enrich the SQL fingerprint index with expanded dynamic SQL variants.
    /// For each mapper node that has dynamic elements, expands all possible SQL variants
    /// and adds their fingerprints to the index.
    pub fn enrich_fingerprint_index_with_variants(
        &mut self,
        variant_map: &HashMap<String, Vec<String>>,
    ) {
        for (mapper_key, variant_sqls) in variant_map {
            let node_idx = match self.node_key_index.get(&NodeKey::Mapper {
                namespace: mapper_key
                    .rsplit_once('.')
                    .map(|(ns, _)| ns.to_string())
                    .unwrap_or_default(),
                statement_id: mapper_key
                    .rsplit_once('.')
                    .map(|(_, id)| id.to_string())
                    .unwrap_or_default(),
            }) {
                Some(idx) => *idx,
                None => continue,
            };
            let display_key = format!("mapper:{}", mapper_key);
            for variant_sql in variant_sqls {
                let fp = sql_match::sql_fingerprint(variant_sql);
                self.sql_fingerprint_index
                    .entry(fp)
                    .or_default()
                    .push((node_idx, display_key.clone()));
            }
        }
    }

    /// Search nodes by SQL text content (substring match, case-insensitive).
    /// Checks MappedStatement.sql, JavaSql.sql, Procedure.body_sql, Function.body_sql.
    /// Returns Vec of (NodeIndex, display_key, relevance_score) sorted by score descending,
    /// then by node type prefix and display key as tiebreakers.
    pub fn search_by_sql(&self, query: &str) -> Vec<(NodeIndex, String, f64)> {
        let normalized = sql_match::normalize_for_matching(&query.to_lowercase());
        let fp = blake3::hash(normalized.as_bytes()).to_hex().to_string();
        if let Some(hits) = self.sql_fingerprint_index.get(&fp) {
            if !hits.is_empty() {
                let mut results: Vec<(NodeIndex, String, f64)> = hits
                    .iter()
                    .map(|(idx, key)| (*idx, key.clone(), 1.0))
                    .collect();
                sql_match::sort_scored_results(&mut results);
                return results;
            }
        }

        if let Some(kind) = sql_match::classify_lock_clause_query(query) {
            let key = kind.index_key().to_string();
            if let Some(hits) = self.lock_clause_index.get(&key) {
                if !hits.is_empty() {
                    let mut results: Vec<(NodeIndex, String, f64)> = hits
                        .iter()
                        .map(|(idx, display_key)| (*idx, display_key.clone(), 0.9))
                        .collect();
                    sql_match::sort_scored_results(&mut results);
                    return results;
                }
            }
        }

        let prepared = sql_match::PreparedQuery::new(query);
        let mut results: Vec<(NodeIndex, String, f64)> = Vec::new();
        let mut bodies = self.body_source();
        for idx in self.graph.node_indices() {
            match &self.graph[idx] {
                Node::MappedStatement {
                    sql: Some(sql_text),
                    namespace,
                    statement_id,
                    ..
                } => {
                    if prepared.matches(sql_text) {
                        let score = prepared.score(sql_text);
                        results.push((
                            idx,
                            format!("mapper:{}.{}", namespace, statement_id),
                            score,
                        ));
                    }
                }
                Node::JavaSql {
                    sql: Some(sql_text),
                    class_name,
                    method_name,
                    line,
                    ..
                } if prepared.matches(sql_text) => {
                    let ctx = match (class_name, method_name) {
                        (Some(c), Some(m)) => format!("{}.{}", c, m),
                        (Some(c), None) => c.clone(),
                        (None, Some(m)) => m.clone(),
                        (None, None) => "?".to_string(),
                    };
                    let score = prepared.score(sql_text);
                    results.push((idx, format!("javasql:{}:{}", ctx, line), score));
                }
                Node::Procedure { id, .. } | Node::Function { id, .. } => {
                    let mut best: Option<f64> = None;
                    for sql in bodies.fragments_for(self, idx) {
                        if prepared.matches(&sql.sql_text) {
                            let s = prepared.score(&sql.sql_text);
                            best = Some(best.map_or(s, |b| b.max(s)));
                        }
                    }
                    if let Some(score) = best {
                        let prefix = if matches!(self.graph[idx], Node::Function { .. }) {
                            "func"
                        } else {
                            "proc"
                        };
                        results.push((idx, format!("{}:{}", prefix, id), score));
                    }
                }
                _ => {}
            }
        }
        sql_match::sort_scored_results(&mut results);
        results
    }

    /// How the fallback search loop should obtain routine bodies.
    ///
    /// A saved graph keeps every body as one record, so asking for them one node at a
    /// time costs a positional read per body — 17,566 reads over ~86 MB on the delivery
    /// corpus, which is the latency this stage exists to remove. [`sidecar::RecordScan`]
    /// reads the same bytes as one sequential pass. The pass is only taken when the
    /// carrier census and the container header agree, because zip-ing graph order against
    /// region order is what makes the pairing correct; on any disagreement or damaged
    /// frame it reverts to the per-node reads, whose degrade-per-node behaviour
    /// [`Self::body_sql_for_scan`] documents.
    fn body_source(&self) -> BodySource<'_> {
        let Some(reader) = self.records.as_deref() else {
            return BodySource::ByNode;
        };
        let carriers = self.stored_carrier_count();
        // `flush_records` appends every body record first, so the leading region the scan
        // walks is exactly the body carriers. The authorization must therefore be against
        // the BODY record count, not `sidecar.record_count` (which since 4c also counts the
        // column-analysis records appended behind them). A `None` count can never equal a
        // positive carrier census, so a store that never flushed stays on the safe path.
        let records = self.sidecar_body_records.map(|n| n as usize);
        if records != Some(carriers) {
            // Zero Stored carriers means every body already lives inline in the graph, so
            // there is no live pointer to zip against the region — per-node reads serve them
            // for free. A long-lived session that fully hydrated (JSON export / merge) lands
            // here while the records container still holds its original count; that is benign,
            // not a signal to re-analyze, so stay quiet rather than alarm on every slow search.
            if carriers == 0 {
                return BodySource::ByNode;
            }
            eprintln!(
                "store: {} body carriers but the body-record census does not match (container \
                 holds {} records total); run codeweb analyze -p <root> (falling back to \
                 per-record reads)",
                carriers,
                reader.record_count(),
            );
            return BodySource::ByNode;
        }
        BodySource::Pass(reader.scan_records())
    }

    /// Nodes whose body lives in the records container, i.e. the carriers in the order
    /// [`Self::flush_body_sql`] appended them.
    fn stored_carrier_count(&self) -> usize {
        self.graph
            .node_indices()
            .filter(|&idx| matches!(self.body_sql_slot(idx), Some(BodySqlSlot::Stored { .. })))
            .count()
    }

    /// Add one routine's body shape to the aggregate stats, reading only the slot header.
    /// A `Stored` body contributes the fragment count and byte total that `flush_body_sql`
    /// recorded in the graph, so `codeweb stats` never hydrates a body to count it.
    fn count_body_totals(&self, idx: NodeIndex, s: &mut StoreStats) {
        let Some(slot) = self.body_sql_slot(idx) else {
            return;
        };
        if slot.is_empty() {
            return;
        }
        s.bodies += 1;
        s.body_fragments += slot.fragment_count();
        s.body_bytes += self.body_sql_total_bytes(idx);
    }
}

/// Body supply for the infallible search loop; see [`GraphStore::body_source`].
///
/// The pass is consumed lazily against the node walk, and only nodes whose slot is
/// `Stored` take a record from it — the census that authorized the pairing counts exactly
/// those nodes, so skipping the rest is what keeps record *k* on carrier *k*.
enum BodySource<'a> {
    Pass(sidecar::RecordScan<'a>),
    ByNode,
}

impl<'a> BodySource<'a> {
    /// The body of `idx` in carrier order. A scan that cannot answer for the current
    /// node switches the rest of the loop to per-node reads and re-asks, so the caller
    /// never sees a body go missing because the container surprised it.
    fn fragments_for(&mut self, store: &GraphStore, idx: NodeIndex) -> Vec<ProcedureBodySql> {
        // Only carriers own a record in the container. A bodyless or still-inline routine
        // must not pull one off the scan, or every later carrier shifts by a slot and a
        // search hands back the wrong procedure.
        if !matches!(store.body_sql_slot(idx), Some(BodySqlSlot::Stored { .. })) {
            return store.body_sql_for_scan(idx);
        }
        let problem = match self {
            BodySource::Pass(scan) => match scan.next() {
                Some(Ok((sidecar::RecordKind::BodySql, payload))) => {
                    match sidecar::decode_body_payload(&payload) {
                        Ok(fragments) => return fragments,
                        Err(reason) => format!("body record did not decode: {}", reason),
                    }
                }
                Some(Ok((found, _))) => {
                    format!("scan met a {:?} record where a BodySql was due", found)
                }
                Some(Err(err)) => format!("scan stopped: {}", err),
                None => "scan ran out of records mid-graph".to_string(),
            },
            BodySource::ByNode => return store.body_sql_for_scan(idx),
        };
        eprintln!(
            "store: node {} body unavailable from the sequential scan ({}); falling back to per-record reads",
            idx.index(),
            problem
        );
        *self = BodySource::ByNode;
        store.body_sql_for_scan(idx)
    }
}

// SQL matching functions moved to crate::sql_match

/// Returns true if the query looks like a plain text search (no wildcards
/// or regex metacharacters), making it safe for binary search optimization.
fn is_simple_query(lower: &str) -> bool {
    !lower.contains('*') && !lower.contains('?') && !lower.contains('\\')
}

impl GraphStore {
    /// Search nodes by name using the sorted name_index.
    /// Returns Vec of (NodeIndex, display_key) ranked by MatchRank (Exact > WordBoundary > Substring).
    /// If `limit` is Some(n), returns at most n results after ranking.
    pub fn search_nodes(&self, query: &str) -> Vec<(NodeIndex, String)> {
        self.search_nodes_limit(query, None)
    }

    /// Search nodes with optional result limit.
    pub fn search_nodes_limit(
        &self,
        query: &str,
        limit: Option<usize>,
    ) -> Vec<(NodeIndex, String)> {
        use crate::graph::traverse::MatchRank;
        let lower = query.to_lowercase();
        let mut results: Vec<(NodeIndex, String, MatchRank)> = Vec::new();
        let mut seen: HashSet<NodeIndex> = HashSet::new();

        // Fast path: binary search for exact and prefix matches.
        // The name_index is sorted by lowercase key, so we can use
        // binary search for O(log n) lookup on exact/prefix queries.
        // Always followed by the full linear scan — fast path can miss
        // substring matches that don't start with the query prefix.
        if is_simple_query(&lower) {
            // Try exact match first
            let exact_pos = self
                .name_index
                .binary_search_by(|(k, _)| k.as_str().cmp(&lower));
            if let Ok(pos) = exact_pos {
                // Found exact match — collect all adjacent entries with
                // the same key (multiple nodes can share the same
                // lowercase key, e.g. same name in different schemas).
                let mut i = pos;
                while i > 0 && self.name_index[i - 1].0 == lower {
                    i -= 1;
                }
                while i < self.name_index.len() && self.name_index[i].0 == lower {
                    let idx = self.name_index[i].1;
                    seen.insert(idx);
                    let display =
                        crate::graph::key::NodeKey::from_node(&self.graph[idx]).to_string();
                    results.push((idx, display, MatchRank::Exact));
                    i += 1;
                }
            } else {
                // No exact match — try prefix match via partition_point.
                let start = self
                    .name_index
                    .partition_point(|(k, _)| k.as_str() < lower.as_str());
                let mut i = start;
                while i < self.name_index.len() && self.name_index[i].0.starts_with(lower.as_str())
                {
                    let idx = self.name_index[i].1;
                    if seen.insert(idx) {
                        let display =
                            crate::graph::key::NodeKey::from_node(&self.graph[idx]).to_string();
                        if let Some(rank) = MatchRank::classify(&lower, &self.name_index[i].0) {
                            results.push((idx, display, rank));
                        }
                    }
                    i += 1;
                }
            }
        }

        // Full linear scan: catches substring matches the fast path
        // missed (keys that contain the query but don't start with it).
        for (key_lower, idx) in &self.name_index {
            if seen.contains(idx) {
                continue;
            }
            if !key_lower.contains(&lower) {
                continue;
            }
            let display = crate::graph::key::NodeKey::from_node(&self.graph[*idx]).to_string();
            if let Some(rank) = MatchRank::classify(&lower, key_lower) {
                results.push((*idx, display, rank));
            }
        }

        // 2. JavaSql semantic key fallback
        //
        // When query is "javasql:ClassName.methodName", the name_index won't
        // match (it stores "javasql:/path/file:line" via NodeKey Display).
        // Search JavaSql nodes by their (class_name, method_name) derived
        // display key — the same format used by search_by_sql().
        //
        // This bridges the gap between search results (which show
        // "javasql:ClassName.method:line") and CLI commands like detail/trace
        // (which use search_nodes() for lookup).
        if let Some(stripped) = lower.strip_prefix("javasql:") {
            let semantic_query = stripped.trim();
            // Strip trailing :line for semantic matching, but keep it for
            // disambiguation when multiple nodes share the same class+method.
            let line_filter: Option<usize> = semantic_query
                .rsplit_once(':')
                .and_then(|(_, line_str)| line_str.parse::<usize>().ok());
            let class_method_query = match line_filter {
                Some(_) => semantic_query
                    .rsplit_once(':')
                    .map(|(prefix, _)| prefix)
                    .unwrap_or(semantic_query),
                None => semantic_query,
            };
            if !class_method_query.is_empty() {
                for idx in self.nodes_by_type("sql") {
                    if results.iter().any(|(i, _, _)| i == idx) {
                        continue;
                    }
                    let semantic_candidate: Option<String> = match &self.graph[*idx] {
                        Node::JavaSql {
                            class_name: Some(c),
                            method_name: Some(m),
                            ..
                        } => Some(format!("{}.{}", c, m).to_lowercase()),
                        Node::JavaSql {
                            class_name: Some(c),
                            method_name: None,
                            ..
                        } => Some(c.to_lowercase()),
                        Node::JavaSql {
                            class_name: None,
                            method_name: Some(m),
                            ..
                        } => Some(m.to_lowercase()),
                        _ => None,
                    };
                    if let Some(candidate) = semantic_candidate {
                        if let Some(rank) = MatchRank::classify(class_method_query, &candidate) {
                            let display = crate::graph::key::NodeKey::from_node(&self.graph[*idx])
                                .to_string();
                            results.push((*idx, display, rank));
                        }
                    }
                }
            }
        }

        // 3. JspPage display_name fallback
        //
        // When query is "jsp:legacy/customer-detail.jsp", the name_index won't
        // match (it stores "jsp:/absolute/path/to/file.jsp" via NodeKey Display).
        // Search JspPage nodes by their display_name.
        #[cfg(feature = "jsp")]
        if let Some(stripped) = lower.strip_prefix("jsp:") {
            let semantic_query = stripped.trim();
            if !semantic_query.is_empty() {
                for idx in self.nodes_by_type("jsp") {
                    if results.iter().any(|(i, _, _)| i == idx) {
                        continue;
                    }
                    if let Node::JspPage {
                        ref display_name, ..
                    } = self.graph[*idx]
                    {
                        let candidate = display_name.to_lowercase();
                        if let Some(rank) = MatchRank::classify(semantic_query, &candidate) {
                            let display = NodeKey::from_node(&self.graph[*idx]).to_string();
                            results.push((*idx, display, rank));
                        }
                    }
                }
            }
        }

        // 4. JspSql display_name fallback
        //
        // When query is "jspsql:jsp/legacy/page.jsp:44", the name_index won't
        // match (it stores "jspsql:/absolute/path:line:hash").
        // Search JspSql nodes by shortened file path + line.
        #[cfg(feature = "jsp")]
        if let Some(stripped) = lower.strip_prefix("jspsql:") {
            let semantic_query = stripped.trim();
            if !semantic_query.is_empty() {
                for idx in self.nodes_by_type("jspsql") {
                    if results.iter().any(|(i, _, _)| i == idx) {
                        continue;
                    }
                    if let Node::JspSql { ref file, line, .. } = self.graph[*idx] {
                        let short = crate::parser::jsp_preprocessor::compute_display_name(file);
                        let candidate = format!("{}:{}", short.to_lowercase(), line);
                        if let Some(rank) = MatchRank::classify(semantic_query, &candidate) {
                            let display = NodeKey::from_node(&self.graph[*idx]).to_string();
                            results.push((*idx, display, rank));
                        }
                    }
                }
            }
        }

        results.sort_by(|a, b| {
            a.2.cmp(&b.2)
                .then_with(|| {
                    let deg_a = self.graph.neighbors_undirected(a.0).count();
                    let deg_b = self.graph.neighbors_undirected(b.0).count();
                    deg_b.cmp(&deg_a)
                })
                .then_with(|| a.1.cmp(&b.1))
        });
        let iter = results.into_iter().map(|(idx, display, _)| (idx, display));
        match limit {
            Some(n) => iter.take(n).collect(),
            None => iter.collect(),
        }
    }

    /// Search nodes with explicit match mode.
    ///
    /// - `Exact`: binary search in name_index for exact lowercase key.
    /// - `Regex`: compile query as regex, linear scan matching keys.
    /// - `Substring`: delegates to `search_nodes()`.
    pub fn search_nodes_with_mode(
        &self,
        query: &str,
        mode: crate::graph::search::MatchMode,
    ) -> Vec<(NodeIndex, String)> {
        self.search_nodes_with_mode_limit(query, mode, None)
    }

    /// Search nodes with explicit match mode and optional result limit.
    pub fn search_nodes_with_mode_limit(
        &self,
        query: &str,
        mode: crate::graph::search::MatchMode,
        limit: Option<usize>,
    ) -> Vec<(NodeIndex, String)> {
        match mode {
            crate::graph::search::MatchMode::Substring => self.search_nodes_limit(query, limit),
            crate::graph::search::MatchMode::Exact => {
                let lower = query.to_lowercase();
                let exact_pos = self
                    .name_index
                    .binary_search_by(|(k, _)| k.as_str().cmp(&lower));
                match exact_pos {
                    Ok(pos) => {
                        let mut results = Vec::new();
                        let mut i = pos;
                        while i > 0 && self.name_index[i - 1].0 == lower {
                            i -= 1;
                        }
                        while i < self.name_index.len() && self.name_index[i].0 == lower {
                            let idx = self.name_index[i].1;
                            let display =
                                crate::graph::key::NodeKey::from_node(&self.graph[idx]).to_string();
                            results.push((idx, display));
                            i += 1;
                        }
                        results
                    }
                    Err(_) => Vec::new(),
                }
            }
            crate::graph::search::MatchMode::Regex => {
                let re = match regex::Regex::new(query) {
                    Ok(r) => r,
                    Err(_) => return Vec::new(),
                };
                let mut results: Vec<(NodeIndex, String)> = Vec::new();
                for (key_lower, idx) in &self.name_index {
                    if re.is_match(key_lower) {
                        let display =
                            crate::graph::key::NodeKey::from_node(&self.graph[*idx]).to_string();
                        results.push((*idx, display));
                    }
                }
                results
            }
        }
    }

    /// Resolve a single node name, handling ambiguity.
    ///
    /// Returns `Single` on unique match, `Multiple` when `all_matches` is true
    /// and multiple hits exist, or `Empty` when `fail_on_multiple` is true for
    /// ambiguous queries. Prints diagnostics to stderr when multiple matches
    /// are found.
    pub fn resolve_single_node(
        &self,
        name: &str,
        mode: crate::graph::search::MatchMode,
        all_matches: bool,
        fail_on_multiple: bool,
    ) -> crate::graph::search::ResolveResult {
        use crate::graph::search::ResolveResult;
        let matches = self.search_nodes_with_mode(name, mode);

        if matches.is_empty() {
            return ResolveResult::Empty;
        }

        if matches.len() == 1 {
            return ResolveResult::Single(matches[0].0, matches[0].1.clone());
        }

        eprintln!("Multiple matches found:");
        for (i, (_, display)) in matches.iter().enumerate() {
            eprintln!("  {}: {}", i + 1, display);
        }

        if all_matches {
            ResolveResult::Multiple(matches)
        } else if fail_on_multiple {
            eprintln!("Ambiguous match. Use --exact or refine the query.");
            ResolveResult::Ambiguous
        } else {
            eprintln!("Using first match: {}", matches[0].1);
            ResolveResult::Single(matches[0].0, matches[0].1.clone())
        }
    }

    pub fn update_manifest(&mut self, records: Vec<FileRecord>) {
        for record in records {
            self.manifest.insert(record.path.clone(), record);
        }
        self.touch();
    }

    pub fn remove_manifest_entries(&mut self, paths: &[PathBuf]) {
        for path in paths {
            self.manifest.remove(path);
        }
        self.touch();
    }

    /// Save the store, splitting procedure/function bodies into the records
    /// container first so the graph segment carries pointers only (issue #202
    /// Tier 4 4b-2).
    ///
    /// Takes `&mut self` because the slots are rewritten to `Stored` as part of the
    /// save: after this returns, the in-memory store matches what is on disk and no
    /// longer holds the bodies.
    /// One v20 section write: pad to an 8-byte boundary, stream the value's
    /// bincode through the crc-tee, and hand back the entry describing it.
    /// `pos` is the caller's write position, advanced over padding + payload.
    fn write_envelope_section<W: std::io::Write, T: serde::Serialize>(
        writer: &mut W,
        pos: &mut u64,
        tag: u32,
        value: &T,
        tmp_path: &Path,
    ) -> crate::error::Result<crate::graph::store_envelope::SectionEntry> {
        use crate::graph::store_envelope::{SectionEntry, SectionSink, KIND_BINCODE};
        use std::io::Write;
        let io_err = |e: std::io::Error| crate::error::CodeWebError::FileRead {
            path: tmp_path.to_path_buf(),
            source: e,
        };
        let pad = (8 - (*pos % 8)) % 8;
        if pad > 0 {
            writer
                .write_all(&[0u8; 7][..pad as usize])
                .map_err(io_err)?;
            *pos += pad;
        }
        let mut sink = SectionSink::new(writer);
        bincode::serialize_into(&mut sink, value).map_err(|e| {
            crate::error::CodeWebError::ExportError {
                message: format!("bincode serialize section {tag:#x}: {e}"),
            }
        })?;
        sink.flush().map_err(io_err)?;
        let entry = SectionEntry {
            tag,
            kind: KIND_BINCODE,
            offset: *pos,
            len: sink.len(),
            crc32: sink.crc32(),
            reserved: 0,
        };
        *pos += entry.len;
        Ok(entry)
    }

    pub fn save_bincode(&mut self, path: &Path) -> crate::error::Result<()> {
        use std::io::{BufWriter, Seek, SeekFrom, Write};
        use std::sync::atomic::{AtomicU64, Ordering};

        static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| crate::error::CodeWebError::FileRead {
                path: parent.to_path_buf(),
                source: e,
            })?;
        }

        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "store".to_string());
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_path =
            path.with_file_name(format!(".{file_name}.{}.{}.tmp", std::process::id(), seq));

        // Durability order (§3.4): publish the records container, fsynced by
        // `SidecarWriter::finish`, *before* the store that names its generation. A
        // crash in between leaves a store whose binding matches nothing, which loads
        // as `SidecarMismatch` and self-heals through a full re-analyze — never as an
        // empty body.
        //
        // 4c-3a bill: flush_records is timed here because it is the memory-heavy
        // sub-step of this write (it re-packs every payload); the streaming
        // serialize + rename below are the residual of the aggregate `save` line.
        let flush_start = std::time::Instant::now();
        self.flush_records(path)?;
        crate::project::runtime::log_substage_metrics(
            "save_flush_records",
            flush_start.elapsed().as_millis(),
        );

        let write_result: crate::error::Result<()> = (|| {
            let file = std::fs::File::create(&tmp_path).map_err(|e| {
                crate::error::CodeWebError::FileRead {
                    path: tmp_path.clone(),
                    source: e,
                }
            })?;
            // v20 envelope (issue #202 Tier 4 §6.3): fixed header + placeholder
            // table, then one independently encoded section per field group,
            // each streamed through a crc-tee so the 90 MB-class graph section
            // never gains a second full copy in RAM. The table is back-filled
            // after the last section, when offsets/lengths/digests are known.
            use crate::graph::store_envelope::{
                MetaSection, SectionEntry, SectionTable, HEADER_LEN, KIND_BINCODE,
                SECTION_ADJACENCY_SUMMARY, SECTION_FINGERPRINTS, SECTION_GRAPH,
                SECTION_LOCK_CLAUSES, SECTION_MANIFEST, SECTION_META, SECTION_PREDICATES,
                SECTION_ROUTINE_PARAMS, SECTION_SYMBOL_SUMMARY,
            };

            let tags: [u32; 9] = [
                SECTION_META,
                SECTION_GRAPH,
                SECTION_MANIFEST,
                SECTION_FINGERPRINTS,
                SECTION_LOCK_CLAUSES,
                SECTION_PREDICATES,
                SECTION_ROUTINE_PARAMS,
                SECTION_SYMBOL_SUMMARY,
                SECTION_ADJACENCY_SUMMARY,
            ];
            let io_err = |e: std::io::Error| crate::error::CodeWebError::FileRead {
                path: tmp_path.clone(),
                source: e,
            };

            let mut writer = BufWriter::with_capacity(256 * 1024, file);
            let placeholder = SectionTable {
                version: STORE_VERSION,
                flags: 0,
                entries: tags
                    .iter()
                    .map(|&tag| SectionEntry {
                        tag,
                        kind: KIND_BINCODE,
                        offset: 0,
                        len: 0,
                        crc32: 0,
                        reserved: 0,
                    })
                    .collect(),
            };
            let encoded = placeholder.encode();
            writer.write_all(&encoded).map_err(&io_err)?;
            let mut pos: u64 = encoded.len() as u64;

            let mut filled = Vec::with_capacity(tags.len());
            filled.push(Self::write_envelope_section(
                &mut writer,
                &mut pos,
                SECTION_META,
                &MetaSection {
                    version: STORE_VERSION,
                    project_name: self.project_name.clone(),
                    created_at: self.created_at,
                    updated_at: self.updated_at,
                    sidecar: self.sidecar,
                    sidecar_body_records: self.sidecar_body_records,
                },
                &tmp_path,
            )?);
            filled.push(Self::write_envelope_section(
                &mut writer,
                &mut pos,
                SECTION_GRAPH,
                &self.graph,
                &tmp_path,
            )?);
            filled.push(Self::write_envelope_section(
                &mut writer,
                &mut pos,
                SECTION_MANIFEST,
                &self.manifest,
                &tmp_path,
            )?);
            filled.push(Self::write_envelope_section(
                &mut writer,
                &mut pos,
                SECTION_FINGERPRINTS,
                &self.sql_fingerprint_index,
                &tmp_path,
            )?);
            filled.push(Self::write_envelope_section(
                &mut writer,
                &mut pos,
                SECTION_LOCK_CLAUSES,
                &self.lock_clause_index,
                &tmp_path,
            )?);
            filled.push(Self::write_envelope_section(
                &mut writer,
                &mut pos,
                SECTION_PREDICATES,
                &self.procedure_predicates,
                &tmp_path,
            )?);
            filled.push(Self::write_envelope_section(
                &mut writer,
                &mut pos,
                SECTION_ROUTINE_PARAMS,
                &self.routine_parameters,
                &tmp_path,
            )?);
            // 5b-1 (§11.5-1): the two resident index layers, captured AFTER
            // flush_records so the symbol bodies carry the canonical container
            // refs this save just published.
            filled.push(Self::write_envelope_section(
                &mut writer,
                &mut pos,
                SECTION_SYMBOL_SUMMARY,
                &crate::graph::store_index::build_symbol_summary(&self.graph),
                &tmp_path,
            )?);
            filled.push(Self::write_envelope_section(
                &mut writer,
                &mut pos,
                SECTION_ADJACENCY_SUMMARY,
                &crate::graph::store_index::build_adjacency_summary(&self.graph),
                &tmp_path,
            )?);

            // The buffer is empty after the flush, so the inner `into_inner`
            // cannot fail; then back-fill the table at its fixed home. The
            // placeholder had the same width and the header half is
            // byte-identical, so every already written section offset remains valid.
            writer.flush().map_err(&io_err)?;
            let mut file = writer.into_inner().map_err(|e| io_err(e.into_error()))?;
            let table_bytes = SectionTable {
                version: STORE_VERSION,
                flags: 0,
                entries: filled,
            }
            .encode();
            file.seek(SeekFrom::Start(HEADER_LEN as u64))
                .map_err(&io_err)?;
            file.write_all(&table_bytes[HEADER_LEN..])
                .map_err(&io_err)?;
            file.flush().map_err(&io_err)?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }

        let rename_res = std::fs::rename(&tmp_path, path);
        #[cfg(windows)]
        let rename_res = rename_res.or_else(|_| {
            let _ = std::fs::remove_file(path);
            std::fs::rename(&tmp_path, path)
        });
        if let Err(e) = rename_res {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(crate::error::CodeWebError::FileRead {
                path: path.to_path_buf(),
                source: e,
            });
        }

        Self::save_manifest_sidecar(path, &self.manifest)?;
        self.sweep_stale_tmp_files(path);
        Ok(())
    }

    /// Remove temporary files a killed save left in `.codeweb/`.
    ///
    /// A `SIGKILL` skips the writer's `Drop`, so
    /// `.store.bincode.<pid>.<seq>.tmp` and
    /// `.store.bincode.records.<pid>.<seq>.tmp` can pile up next to a healthy store.
    /// Only files older than [`STALE_TMP_AGE`] are touched, so a concurrent
    /// `codeweb analyze` writing its own tmp is never raced.
    fn sweep_stale_tmp_files(&self, store_path: &Path) {
        for stale in sidecar::stale_tmp_paths(store_path, STALE_TMP_AGE) {
            let _ = std::fs::remove_file(&stale);
        }
    }

    /// The `body_sql` slot of a routine node, `None` for every other node type.
    fn body_sql_slot(&self, idx: NodeIndex) -> Option<&BodySqlSlot> {
        match &self.graph[idx] {
            Node::Procedure { body_sql, .. } | Node::Function { body_sql, .. } => Some(body_sql),
            _ => None,
        }
    }

    fn body_sql_slot_mut(&mut self, idx: NodeIndex) -> Option<&mut BodySqlSlot> {
        match &mut self.graph[idx] {
            Node::Procedure { body_sql, .. } | Node::Function { body_sql, .. } => Some(body_sql),
            _ => None,
        }
    }

    fn first_stored_body(&self) -> Option<NodeIndex> {
        self.graph
            .node_indices()
            .find(|&idx| matches!(self.body_sql_slot(idx), Some(BodySqlSlot::Stored { .. })))
    }

    /// Fragment count of a routine's body, answered from the graph alone.
    pub fn body_sql_fragment_count(&self, idx: NodeIndex) -> usize {
        self.body_sql_slot(idx)
            .map_or(0, BodySqlSlot::fragment_count)
    }

    /// Bytes of SQL text behind a routine's body, answered from the graph alone.
    pub fn body_sql_total_bytes(&self, idx: NodeIndex) -> u64 {
        match self.body_sql_slot(idx) {
            Some(BodySqlSlot::Inline(fragments)) => {
                fragments.iter().map(|f| f.sql_text.len() as u64).sum()
            }
            Some(BodySqlSlot::Stored { total_bytes, .. }) => u64::from(*total_bytes),
            None => 0,
        }
    }

    /// The persisted records-container binding, if this store has one.
    pub fn sidecar_meta(&self) -> Option<SidecarMeta> {
        self.sidecar
    }

    /// Body records decoded from the container so far. Lets a caller (and the tests)
    /// prove a query path stayed on the inline summaries.
    pub fn sidecar_reads(&self) -> u64 {
        self.records.as_ref().map_or(0, |r| r.hydrate_count())
    }

    /// Sequential passes started over the container so far. Kept apart from
    /// [`Self::sidecar_reads`] so a whole-region scan can never be mistaken for
    /// on-demand hydration in the §9.2 oracle.
    pub fn sidecar_scans(&self) -> u64 {
        self.records.as_ref().map_or(0, |r| r.scan_count())
    }

    /// Deep integrity verdict on the records container for the `codeweb stats` diagnostic
    /// (design §4.6 / §698): recompute the region digest and compare it with the header.
    /// `Ok(None)` when the store has no container; `Ok(Some(true/false))` when it does.
    ///
    /// This streams the whole file, so it is deliberately a one-shot diagnostic a human
    /// asks for via `stats` — never run on `open` or in any query path, which would rehash
    /// the full region on every load and undo the memory/time Tier 4 saved.
    pub fn verify_records_digest(&self) -> crate::error::Result<Option<bool>> {
        match self.records.as_deref() {
            Some(reader) => Ok(Some(reader.verify_digest()?)),
            None => Ok(None),
        }
    }

    /// Body fragments of node `idx`, hydrating from the container when the slot
    /// points there. Non-routine nodes yield an empty vector.
    ///
    /// A pointer with no readable container is an error rather than an empty body:
    /// a caller must never be able to mistake "the sidecar is gone" for "this
    /// procedure has no SQL".
    pub fn node_body_sql(&self, idx: NodeIndex) -> crate::error::Result<Vec<ProcedureBodySql>> {
        match self.body_sql_slot(idx) {
            None => Ok(Vec::new()),
            Some(BodySqlSlot::Inline(fragments)) => Ok(fragments.clone()),
            Some(BodySqlSlot::Stored { sidecar, .. }) => {
                let reference = *sidecar;
                let reader = self
                    .records
                    .as_deref()
                    .ok_or_else(|| self.records_missing_error(idx))?;
                reader.read(&reference)
            }
        }
    }

    /// One routine's body for a JSON response, hydrated lazily and previewed when it is
    /// big (§4.3-6/7). `None` for a non-routine node or an empty body, which is how the
    /// pre-sidecar code decided to omit the field entirely.
    ///
    /// `full` opts out of the cut, so a caller that really wants a 1.3 MB body still can.
    pub fn body_sql_preview(
        &self,
        idx: NodeIndex,
        full: bool,
    ) -> crate::error::Result<Option<BodySqlPreview>> {
        if self.body_sql_fragment_count(idx) == 0 {
            return Ok(None);
        }
        let total_bytes = self.body_sql_total_bytes(idx);
        Ok(Some(BodySqlPreview {
            fragments: self.node_body_sql(idx)?,
            total_bytes,
            truncated: !full && total_bytes > BODY_SQL_PREVIEW_LIMIT,
        }))
    }

    /// Body fragments for the infallible query paths.
    ///
    /// `search_by_sql` predates the sidecar and keeps its plain `Vec` return, so a
    /// record that cannot be read has no `Result` to travel in: it is reported on
    /// stderr with the repair command and that node counts as a non-match. Every
    /// other consumer uses [`Self::node_body_sql`], which propagates.
    fn body_sql_for_scan(&self, idx: NodeIndex) -> Vec<ProcedureBodySql> {
        match self.node_body_sql(idx) {
            Ok(fragments) => fragments,
            Err(err) => {
                eprintln!("store: {}", err);
                Vec::new()
            }
        }
    }

    fn records_missing_error(&self, idx: NodeIndex) -> crate::error::CodeWebError {
        crate::error::CodeWebError::SidecarMismatch {
            path: self.records_path.clone().unwrap_or_default(),
            reason: format!(
                "node {} references a records container but none is open; run codeweb analyze -p <root>",
                idx.index()
            ),
        }
    }

    fn records_kind_error(
        &self,
        offset: u64,
        found: sidecar::RecordKind,
    ) -> crate::error::CodeWebError {
        crate::error::CodeWebError::CorruptRecord {
            path: self.records_path.clone().unwrap_or_default(),
            offset,
            reason: format!(
                "re-pack expected a {:?} record but the container holds a {:?}",
                sidecar::RecordKind::BodySql,
                found
            ),
        }
    }

    /// The `column_analysis` of edge `idx`, hydrating from the container on demand.
    ///
    /// The resident counterpart to [`Self::node_body_sql`]: an `Inline` analysis is cloned
    /// straight out of the graph, while a `Stored` one is read by its pointer and served
    /// through the byte/entry-capped [`ColumnAnalysisCache`] (§5.3) so a lineage traversal
    /// that revisits an edge does not re-read it. The `read_tables` the slot keeps inline
    /// is grafted back onto the returned analysis; a `TableAccess` record was only flushed
    /// once `read_tables` was populated, so that graft is faithful, and a `DependsOn`
    /// record never consults `read_tables` without hydrating, so grafting an empty set
    /// there is inert.
    pub fn edge_column_analysis(
        &self,
        idx: petgraph::graph::EdgeIndex,
    ) -> crate::error::Result<Option<Box<crate::parser::ColumnAnalysis>>> {
        let slot = match self.column_data_slot(idx) {
            Some(slot) => slot,
            None => return Ok(None),
        };
        match slot {
            ColumnDataSlot::Empty => Ok(None),
            ColumnDataSlot::Inline(analysis) => Ok(Some(analysis.clone())),
            ColumnDataSlot::Stored {
                sidecar,
                edge_kind_tag,
                read_tables,
                ..
            } => {
                let reader = self
                    .records
                    .as_deref()
                    .ok_or_else(|| self.column_records_missing_error(idx))?;
                let key = (reader.generation(), sidecar.offset);
                if let Some(cached) = self.ca_cache.lock().ok().and_then(|mut c| c.get(key)) {
                    return Ok(Some(Box::new(cached)));
                }
                let mut analysis = match Self::record_kind_for_tag(*edge_kind_tag) {
                    Some(sidecar::RecordKind::ColumnMappings) => {
                        let mappings: Vec<crate::parser::ColumnMapping> = reader.read(sidecar)?;
                        crate::parser::ColumnAnalysis {
                            column_mappings: mappings,
                            ..Default::default()
                        }
                    }
                    _ => reader.read::<crate::parser::ColumnAnalysis>(sidecar)?,
                };
                analysis.read_tables = Some(read_tables.iter().map(|t| t.to_string()).collect());
                if let Ok(mut cache) = self.ca_cache.lock() {
                    cache.insert(key, analysis.clone(), sidecar.len);
                }
                Ok(Some(Box::new(analysis)))
            }
        }
    }

    /// The `edge_column_analysis` result for the infallible query paths: an unreadable or
    /// absent container is reported on stderr with the repair command and reads as "no
    /// column data", never as a corrupt store — mirroring [`Self::body_sql_for_scan`].
    pub fn edge_column_analysis_or_empty(
        &self,
        idx: petgraph::graph::EdgeIndex,
    ) -> Option<crate::parser::ColumnAnalysis> {
        match self.edge_column_analysis(idx) {
            Ok(Some(analysis)) => Some(*analysis),
            Ok(None) => None,
            Err(err) => {
                eprintln!("store: {}", err);
                None
            }
        }
    }

    /// Rewrite every `Stored` column-analysis slot back to `Inline` by reading the
    /// container. Only for paths that need all of them at once — the JSON export (§5.3 row
    /// 9, whose serde bridge refuses a `Stored` slot) and store merge. Per-query consumers
    /// use [`Self::edge_column_analysis`] so the peak stays at the working set.
    pub fn hydrate_column_analysis_all(&mut self) -> crate::error::Result<usize> {
        let stored: Vec<(
            petgraph::graph::EdgeIndex,
            sidecar::SidecarRef,
            u8,
            ReadTablesInline,
        )> = self
            .graph
            .edge_indices()
            .filter_map(|idx| match self.column_data_slot(idx) {
                Some(ColumnDataSlot::Stored {
                    sidecar,
                    edge_kind_tag,
                    read_tables,
                    ..
                }) => Some((idx, *sidecar, *edge_kind_tag, read_tables.clone())),
                _ => None,
            })
            .collect();
        if stored.is_empty() {
            return Ok(0);
        }
        let first = stored[0].0;
        let reader = self
            .records
            .clone()
            .ok_or_else(|| self.column_records_missing_error(first))?;
        for (idx, reference, tag, read_tables) in &stored {
            let mut analysis = match Self::record_kind_for_tag(*tag) {
                Some(sidecar::RecordKind::ColumnMappings) => {
                    let mappings: Vec<crate::parser::ColumnMapping> = reader.read(reference)?;
                    crate::parser::ColumnAnalysis {
                        column_mappings: mappings,
                        ..Default::default()
                    }
                }
                _ => reader.read::<crate::parser::ColumnAnalysis>(reference)?,
            };
            analysis.read_tables = Some(read_tables.iter().map(|t| t.to_string()).collect());
            if let Some(slot) = self.column_data_slot_mut(*idx) {
                *slot = ColumnDataSlot::Inline(Box::new(analysis));
            }
        }
        Ok(stored.len())
    }

    /// A graph clone with every `Stored` column-analysis slot materialised back to `Inline`,
    /// for export paths that hold only a shared `&GraphStore` and cannot hydrate in place.
    ///
    /// The JSON serde bridge (§5.3 row 9) refuses a `Stored` slot, and the clone is handed to
    /// `to_json` by value, so the sidecar read has to happen here. The clone itself is bounded
    /// by the working set that export already materialises; per-query consumers still use
    /// [`Self::edge_column_analysis`] and never reach this.
    pub fn exportable_graph(&self) -> crate::error::Result<CodeGraph> {
        let mut graph = self.graph.clone();
        let stored: Vec<(
            petgraph::graph::EdgeIndex,
            sidecar::SidecarRef,
            u8,
            ReadTablesInline,
        )> = self
            .graph
            .edge_indices()
            .filter_map(|idx| match self.column_data_slot(idx) {
                Some(ColumnDataSlot::Stored {
                    sidecar,
                    edge_kind_tag,
                    read_tables,
                    ..
                }) => Some((idx, *sidecar, *edge_kind_tag, read_tables.clone())),
                _ => None,
            })
            .collect();
        if stored.is_empty() {
            return Ok(graph);
        }
        let reader = self
            .records
            .clone()
            .ok_or_else(|| self.column_records_missing_error(stored[0].0))?;
        for (idx, reference, tag, read_tables) in &stored {
            let mut analysis = match Self::record_kind_for_tag(*tag) {
                Some(sidecar::RecordKind::ColumnMappings) => {
                    let mappings: Vec<crate::parser::ColumnMapping> = reader.read(reference)?;
                    crate::parser::ColumnAnalysis {
                        column_mappings: mappings,
                        ..Default::default()
                    }
                }
                _ => reader.read::<crate::parser::ColumnAnalysis>(reference)?,
            };
            analysis.read_tables = Some(read_tables.iter().map(|t| t.to_string()).collect());
            Self::set_column_slot_inline(
                &mut graph,
                *idx,
                ColumnDataSlot::Inline(Box::new(analysis)),
            );
        }
        Ok(graph)
    }

    /// Rewrite every `Stored` slot back to `Inline` by reading the container.
    ///
    /// Only for paths that genuinely need all bodies at once — JSON export and store
    /// merge. Query paths hydrate one node at a time via [`Self::node_body_sql`], and
    /// [`Self::rebuild_sql_indexes_streamed`] pulls bodies from a single scan, both of
    /// which keep the peak at the largest single record.
    pub fn hydrate_body_sql(&mut self) -> crate::error::Result<usize> {
        let stored: Vec<(NodeIndex, sidecar::SidecarRef)> = self
            .graph
            .node_indices()
            .filter_map(|idx| match self.body_sql_slot(idx) {
                Some(BodySqlSlot::Stored { sidecar, .. }) => Some((idx, *sidecar)),
                _ => None,
            })
            .collect();
        if stored.is_empty() {
            return Ok(0);
        }
        let first = stored[0].0;
        let reader = self
            .records
            .clone()
            .ok_or_else(|| self.records_missing_error(first))?;
        for (idx, reference) in &stored {
            let fragments: Vec<ProcedureBodySql> = reader.read(reference)?;
            if let Some(slot) = self.body_sql_slot_mut(*idx) {
                *slot = BodySqlSlot::Inline(fragments);
            }
        }
        Ok(stored.len())
    }

    /// Move inline bodies and column analyses into the records container and rewrite their
    /// slots to pointers (issue #202 Tier 4 §3.3 / §5).
    ///
    /// Rewrite-per-save: the whole container is rebuilt from the live graph on every
    /// save, so an offset is a pure function of the graph (#175 determinism) and evicted
    /// payloads leave no orphan record, freelist, or tombstone behind. Payloads that already
    /// live in the previous container move as raw bytes — re-encoding them would put back in
    /// RAM exactly what the sidecar took out.
    ///
    /// **Bodies are appended first, in node order; column analyses second, in edge order.**
    /// That ordering is what lets [`Self::body_source`] walk the leading region as the body
    /// scan: the scan consumes one record per `Stored` body carrier and never reaches the
    /// column-analysis records, which are read on demand by [`Self::edge_column_analysis`].
    /// `sidecar_body_records` records the body count so the census gate stays exact even
    /// though `sidecar.record_count` now counts both kinds.
    fn flush_records(&mut self, store_path: &Path) -> crate::error::Result<()> {
        let carriers: Vec<NodeIndex> = self
            .graph
            .node_indices()
            .filter(|&idx| self.body_sql_slot(idx).is_some_and(|s| !s.is_empty()))
            .collect();
        let ca_carriers: Vec<petgraph::graph::EdgeIndex> = self
            .graph
            .edge_indices()
            .filter(|&idx| self.column_analysis_is_carrier(idx))
            .collect();
        if carriers.is_empty() && ca_carriers.is_empty() {
            return self.retire_records(store_path);
        }

        let generation = self.sidecar.map_or(1, |meta| meta.generation + 1);
        // Taken out of `self` so the graph can be mutated below, and dropped before
        // `finish()` renames over the file (Windows refuses to rename a live handle).
        let previous = self.records.take();
        // Same dance for the build-time spill (4c-2): its slots are rewritten to canonical
        // refs below, and the temp file must die with the save.
        let build_spill = self.build_spill.take();
        let mut writer = SidecarWriter::create(store_path, generation)?;
        let mut rewrites: Vec<(NodeIndex, sidecar::SidecarRef, u32, u32)> =
            Vec::with_capacity(carriers.len());

        for &idx in &carriers {
            let (reference, fragment_count, total_bytes) = match self.body_sql_slot(idx) {
                Some(BodySqlSlot::Inline(fragments)) => {
                    let total = fragments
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
                    let reference = writer.append(fragments)?;
                    (reference, fragments.len() as u32, total)
                }
                Some(BodySqlSlot::Stored {
                    sidecar,
                    fragment_count,
                    total_bytes,
                }) => {
                    let (sidecar_ref, count, bytes) = (*sidecar, *fragment_count, *total_bytes);
                    // A tagged ref points into the still-open build spill (4c-3b); an
                    // untagged one into the previous canonical container. Both carry the
                    // identical record framing, so the re-pack is the same call either way.
                    let (kind, payload) = if sidecar::BuildColumnSpill::owns(&sidecar_ref) {
                        let spill = build_spill
                            .as_deref()
                            .ok_or_else(|| self.records_missing_error(idx))?;
                        spill.read_raw(&sidecar_ref)?
                    } else {
                        let reader = previous
                            .as_deref()
                            .ok_or_else(|| self.records_missing_error(idx))?;
                        reader.read_raw(&sidecar_ref)?
                    };
                    if kind != sidecar::RecordKind::BodySql {
                        return Err(self.records_kind_error(sidecar_ref.offset, kind));
                    }
                    let reference = writer.append_raw(sidecar::RecordKind::BodySql, &payload)?;
                    (reference, count, bytes)
                }
                None => continue,
            };
            rewrites.push((idx, reference, fragment_count, total_bytes));
        }

        // Body records occupy the region prefix; the count the census gate compares against
        // is fixed here, before any column-analysis record is appended.
        let body_records = writer.record_count();

        let mut ca_rewrites: Vec<(petgraph::graph::EdgeIndex, crate::graph::ColumnDataSlot)> =
            Vec::with_capacity(ca_carriers.len());
        for &idx in &ca_carriers {
            let slot = match self.column_data_slot(idx) {
                Some(slot) => slot.clone(),
                None => continue,
            };
            let new_slot = match &slot {
                ColumnDataSlot::Inline(analysis) => {
                    let edge_tag = self.edge_kind_tag(idx);
                    let reference = self.append_column_record(&mut writer, idx, analysis)?;
                    ColumnDataSlot::stored_from_inline(reference, analysis, edge_tag)
                }
                ColumnDataSlot::Stored {
                    sidecar,
                    mapping_count,
                    edge_kind_tag,
                    read_tables,
                } => {
                    // A tagged ref points into the still-open build spill; an untagged one
                    // into the previous canonical container. Both hold the identical record
                    // framing, so the re-pack below is the same call either way.
                    let (kind, payload) = if sidecar::BuildColumnSpill::owns(sidecar) {
                        let spill = build_spill
                            .as_deref()
                            .ok_or_else(|| self.column_records_missing_error(idx))?;
                        spill.read_raw(sidecar)?
                    } else {
                        let reader = previous
                            .as_deref()
                            .ok_or_else(|| self.column_records_missing_error(idx))?;
                        reader.read_raw(sidecar)?
                    };
                    let expected = Self::record_kind_for_tag(*edge_kind_tag);
                    if Some(kind) != expected {
                        return Err(self.column_records_kind_error(sidecar.offset, kind));
                    }
                    let reference = writer.append_raw(kind, &payload)?;
                    ColumnDataSlot::Stored {
                        sidecar: reference,
                        mapping_count: *mapping_count,
                        edge_kind_tag: *edge_kind_tag,
                        read_tables: read_tables.clone(),
                    }
                }
                ColumnDataSlot::Empty => continue,
            };
            ca_rewrites.push((idx, new_slot));
        }

        drop(previous);
        let meta = writer.finish()?;

        for (idx, reference, fragment_count, total_bytes) in rewrites {
            if let Some(body_sql) = self.body_sql_slot_mut(idx) {
                *body_sql = BodySqlSlot::Stored {
                    sidecar: reference,
                    fragment_count,
                    total_bytes,
                };
            }
        }
        for (idx, new_slot) in ca_rewrites {
            if let Some(column_analysis) = self.column_data_slot_mut(idx) {
                *column_analysis = new_slot;
            }
        }
        self.sidecar = Some(meta);
        self.sidecar_body_records = Some(body_records);
        self.records_path = Some(sidecar::records_sidecar_path(store_path));
        let reader = SidecarReader::open(store_path, meta.generation, &meta.digest)?;
        self.records = Some(std::sync::Arc::new(reader));
        // The container this cache read from is gone; drop it so no stale generation serves.
        if let Ok(mut cache) = self.ca_cache.lock() {
            cache.clear();
        }
        Ok(())
    }

    /// Whether edge `idx` carries a column analysis that belongs in the container: a
    /// `Stored` slot (re-pack), or an `Inline` analysis that is safe to convert. A
    /// `TableAccess` is only converted once `read_tables` is populated, so the
    /// `Some(empty)` / `None` distinction that drives the lineage hop fallback (#147) is
    /// preserved rather than flattened into an empty inline copy; a `DependsOn` carries no
    /// such distinction (its `read_tables` is never read without hydrating) and always moves.
    fn column_analysis_is_carrier(&self, idx: petgraph::graph::EdgeIndex) -> bool {
        match self.column_data_slot(idx) {
            Some(ColumnDataSlot::Stored { .. }) => true,
            Some(ColumnDataSlot::Inline(analysis)) => match &self.graph[idx] {
                Edge::DependsOn { .. } => true,
                _ => analysis.read_tables.is_some(),
            },
            _ => false,
        }
    }

    fn column_data_slot(&self, idx: petgraph::graph::EdgeIndex) -> Option<&ColumnDataSlot> {
        match &self.graph[idx] {
            Edge::TableAccess {
                column_analysis, ..
            }
            | Edge::DependsOn {
                column_analysis, ..
            } => Some(column_analysis),
            _ => None,
        }
    }

    fn column_data_slot_mut(
        &mut self,
        idx: petgraph::graph::EdgeIndex,
    ) -> Option<&mut ColumnDataSlot> {
        match &mut self.graph[idx] {
            Edge::TableAccess {
                column_analysis, ..
            }
            | Edge::DependsOn {
                column_analysis, ..
            } => Some(column_analysis),
            _ => None,
        }
    }

    /// [`Self::column_data_slot_mut`] for a foreign graph clone (see [`Self::exportable_graph`]).
    fn set_column_slot_inline(
        graph: &mut CodeGraph,
        idx: petgraph::graph::EdgeIndex,
        slot: ColumnDataSlot,
    ) {
        match &mut graph[idx] {
            Edge::TableAccess {
                column_analysis, ..
            }
            | Edge::DependsOn {
                column_analysis, ..
            } => *column_analysis = slot,
            _ => {}
        }
    }

    fn edge_kind_tag(&self, idx: petgraph::graph::EdgeIndex) -> u8 {
        self.graph[idx].kind_tag()
    }

    /// Which `RecordKind` an edge's column analysis is stored under, derived from the
    /// owning variant's kind tag (§5.3 row 7): `TableAccess` (10) → a full
    /// `ColumnAnalysis`; `DependsOn` (11) → a bare `Vec<ColumnMapping>`.
    fn record_kind_for_tag(tag: u8) -> Option<sidecar::RecordKind> {
        match tag {
            10 => Some(sidecar::RecordKind::ColumnAnalysis),
            11 => Some(sidecar::RecordKind::ColumnMappings),
            _ => None,
        }
    }

    /// Append one `Inline` analysis to the container under the kind its edge selects,
    /// storing a `TableAccess` analysis with `read_tables` cleared (it is duplicated inline
    /// in the slot) and a `DependsOn` as just its `column_mappings`.
    fn append_column_record(
        &self,
        writer: &mut SidecarWriter,
        idx: petgraph::graph::EdgeIndex,
        analysis: &crate::parser::ColumnAnalysis,
    ) -> crate::error::Result<sidecar::SidecarRef> {
        match self.edge_kind_tag(idx) {
            11 => writer.append(&analysis.column_mappings.clone()),
            _ => {
                let mut stored = analysis.clone();
                stored.read_tables = None;
                writer.append(&stored)
            }
        }
    }

    fn column_records_missing_error(
        &self,
        idx: petgraph::graph::EdgeIndex,
    ) -> crate::error::CodeWebError {
        crate::error::CodeWebError::SidecarMismatch {
            path: self.records_path.clone().unwrap_or_default(),
            reason: format!(
                "edge {} references a records container but none is open; run codeweb analyze -p <root>",
                idx.index()
            ),
        }
    }

    fn column_records_kind_error(
        &self,
        offset: u64,
        found: sidecar::RecordKind,
    ) -> crate::error::CodeWebError {
        crate::error::CodeWebError::CorruptRecord {
            path: self.records_path.clone().unwrap_or_default(),
            offset,
            reason: format!(
                "column-analysis re-pack met an unexpected {:?} record",
                found
            ),
        }
    }

    /// Attach the transient container of a chunked build (issue #202 Tier 4 §5.4, 4c-2),
    /// handed over by `Project::analyze` right after the store takes the spilled graph.
    /// The next `flush_records` consumes it; a store that never carried spill refs simply
    /// drops it, deleting the temp file.
    pub fn attach_build_spill(&mut self, spill: Option<std::sync::Arc<sidecar::BuildColumnSpill>>) {
        self.build_spill = spill;
    }

    /// Forget the container: no live node points into it any more, so the file goes
    /// with them and the next save starts a fresh generation.
    fn retire_records(&mut self, store_path: &Path) -> crate::error::Result<()> {
        self.sidecar = None;
        self.sidecar_body_records = None;
        if let Ok(mut cache) = self.ca_cache.lock() {
            cache.clear();
        }
        // Dropped first: an open handle blocks the removal on Windows.
        self.records = None;
        let records_path = sidecar::records_sidecar_path(store_path);
        match std::fs::remove_file(&records_path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(crate::error::CodeWebError::FileRead {
                    path: records_path,
                    source: e,
                })
            }
        }
        self.records_path = None;
        Ok(())
    }

    /// Open and validate the container the persisted binding points at. Called by
    /// `load_bincode`; a binding whose file is missing, of another generation, or with
    /// another digest is `SidecarMismatch`, which `Project::analyze` turns into a full
    /// rebuild instead of serving empty payloads.
    fn open_records(&mut self, store_path: &Path) -> crate::error::Result<()> {
        self.records_path = Some(sidecar::records_sidecar_path(store_path));
        if let Ok(mut cache) = self.ca_cache.lock() {
            cache.clear();
        }
        let Some(meta) = self.sidecar else {
            // Deep defence against a half-copied artefact set: META says "no container"
            // while nodes still carry `Stored` pointers. Reachable only from hand-written
            // wire bytes; pinned by `should_reject_stored_pointers_when_the_meta_claims_no_container`
            // (PR #208 note 3). Without it such a pointer would silently read as "this
            // procedure has no SQL". Column-analysis pointers get the same treatment (#202 4c).
            if let Some(idx) = self.first_stored_body() {
                return Err(self.records_missing_error(idx));
            }
            if let Some(idx) = self.first_stored_column() {
                return Err(self.column_records_missing_error(idx));
            }
            self.records = None;
            return Ok(());
        };
        let reader = SidecarReader::open(store_path, meta.generation, &meta.digest)?;
        self.records = Some(std::sync::Arc::new(reader));
        Ok(())
    }

    fn first_stored_column(&self) -> Option<petgraph::graph::EdgeIndex> {
        self.graph.edge_indices().find(|&idx| {
            matches!(
                self.column_data_slot(idx),
                Some(ColumnDataSlot::Stored { .. })
            )
        })
    }

    fn save_manifest_sidecar(
        store_path: &Path,
        manifest: &HashMap<PathBuf, FileRecord>,
    ) -> crate::error::Result<()> {
        use std::io::{BufWriter, Write};

        let manifest_path = Self::manifest_sidecar_path(store_path);
        let file = std::fs::File::create(&manifest_path).map_err(|e| {
            crate::error::CodeWebError::FileRead {
                path: manifest_path.clone(),
                source: e,
            }
        })?;
        let mut writer = BufWriter::with_capacity(64 * 1024, file);
        bincode::serialize_into(&mut writer, manifest).map_err(|e| {
            crate::error::CodeWebError::ExportError {
                message: format!("manifest bincode serialize: {}", e),
            }
        })?;
        writer
            .flush()
            .map_err(|e| crate::error::CodeWebError::FileRead {
                path: manifest_path,
                source: e,
            })?;
        Ok(())
    }

    pub fn load_manifest_sidecar(
        store_path: &Path,
    ) -> crate::error::Result<HashMap<PathBuf, FileRecord>> {
        use bincode::Options;
        use std::io::BufReader;

        let manifest_path = Self::manifest_sidecar_path(store_path);
        if !manifest_path.exists() {
            return Ok(HashMap::new());
        }
        let file = std::fs::File::open(&manifest_path).map_err(|e| {
            crate::error::CodeWebError::FileRead {
                path: manifest_path,
                source: e,
            }
        })?;
        let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
        let mut reader = BufReader::with_capacity(64 * 1024, file);
        bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .allow_trailing_bytes()
            .with_limit(file_len)
            .deserialize_from(&mut reader)
            .map_err(|e| crate::error::CodeWebError::ExportError {
                message: format!("manifest bincode deserialize: {}", e),
            })
    }

    fn manifest_sidecar_path(store_path: &Path) -> PathBuf {
        let stem = store_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "store".to_string());
        store_path.with_file_name(format!("{stem}.manifest"))
    }

    pub fn load_bincode(path: &Path) -> crate::error::Result<Self> {
        Self::load_bincode_with_profile(path, &crate::graph::store_envelope::LoadProfile::full())
    }

    /// Stream-verify one section's crc32 over its exact byte range, then seek
    /// back and decode it straight off the file — the payload never exists as
    /// one extra RAM buffer.
    pub(crate) fn read_envelope_section<T: serde::de::DeserializeOwned>(
        file: &mut std::fs::File,
        entry: &crate::graph::store_envelope::SectionEntry,
        path: &Path,
    ) -> crate::error::Result<T> {
        use crate::graph::store_envelope::{Crc32, KIND_BINCODE};
        if entry.kind != KIND_BINCODE {
            // #221 注 3: a section is only decoded under the kind this reader
            // understands; a future kind fails here instead of misparsing.
            return Err(crate::error::CodeWebError::ExportError {
                message: format!(
                    "section {:#x} declares unsupported kind {}",
                    entry.tag, entry.kind
                ),
            });
        }
        use bincode::Options;
        use std::io::{BufReader, Read, Seek, SeekFrom};

        let io_err = |e: std::io::Error| crate::error::CodeWebError::FileRead {
            path: path.to_path_buf(),
            source: e,
        };
        file.seek(SeekFrom::Start(entry.offset)).map_err(io_err)?;
        let mut crc = Crc32::new();
        let mut chunk = [0u8; 64 * 1024];
        let mut remaining = entry.len;
        while remaining > 0 {
            let want = std::cmp::min(remaining, chunk.len() as u64) as usize;
            let n = file.read(&mut chunk[..want]).map_err(io_err)?;
            if n == 0 {
                return Err(crate::error::CodeWebError::ExportError {
                    message: format!("section {:#x} payload runs past EOF", entry.tag),
                });
            }
            crc.update(&chunk[..n]);
            remaining -= n as u64;
        }
        if crc.finalize() != entry.crc32 {
            return Err(crate::error::CodeWebError::ExportError {
                message: format!(
                    "section {:#x} failed its crc32 gate (stored {:#010x})",
                    entry.tag, entry.crc32
                ),
            });
        }

        file.seek(SeekFrom::Start(entry.offset)).map_err(io_err)?;
        let reader = BufReader::with_capacity(256 * 1024, file.by_ref().take(entry.len));
        bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .with_limit(entry.len)
            .deserialize_from(reader)
            .map_err(|e| crate::error::CodeWebError::ExportError {
                message: format!("bincode deserialize section {:#x}: {e}", entry.tag),
            })
    }

    /// v20 envelope load (§6.3): validate the whole table against the file
    /// bounds first, then per section — only for tags the profile wants —
    /// crc32-verify and decode. Skipped sections are never read and their
    /// fields keep the in-memory default. A headerless legacy stream predates
    /// sections, so a profile cannot narrow it; it loads in full as before.
    pub fn load_bincode_with_profile(
        path: &Path,
        profile: &crate::graph::store_envelope::LoadProfile,
    ) -> crate::error::Result<Self> {
        use crate::graph::store_envelope::{
            MetaSection, SectionTable, HEADER_LEN, MAX_SECTIONS, TABLE_ENTRY_LEN,
        };
        use bincode::Options;
        use std::io::{BufReader, Read, Seek, SeekFrom};

        let mut file =
            std::fs::File::open(path).map_err(|e| crate::error::CodeWebError::FileRead {
                path: path.to_path_buf(),
                source: e,
            })?;
        let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);

        // Probe the first 13 bytes for the magic + version header without loading
        // the whole store into an extra Vec<u8> in RAM.
        let mut header = [0u8; 13];
        let mut read_len = 0;
        while read_len < header.len() {
            let n = file.read(&mut header[read_len..]).map_err(|e| {
                crate::error::CodeWebError::FileRead {
                    path: path.to_path_buf(),
                    source: e,
                }
            })?;
            if n == 0 {
                break;
            }
            read_len += n;
        }

        let has_valid_magic = read_len == 13 && header[..9] == STORE_MAGIC;
        if has_valid_magic {
            let stored_ver = u32::from_le_bytes([header[9], header[10], header[11], header[12]]);
            if stored_ver != STORE_VERSION {
                return Err(crate::error::CodeWebError::StoreVersionMismatch {
                    path: path.to_path_buf(),
                    found: stored_ver,
                    expected: STORE_VERSION,
                });
            }

            // Read exactly the header + table region, then validate every bound
            // before any payload byte is touched.
            let io_err = |e: std::io::Error| crate::error::CodeWebError::FileRead {
                path: path.to_path_buf(),
                source: e,
            };
            file.seek(SeekFrom::Start(0)).map_err(io_err)?;
            let mut head = [0u8; HEADER_LEN];
            file.read_exact(&mut head)
                .map_err(|_| crate::error::CodeWebError::ExportError {
                    message: "invalid v20 section table: file ends inside the header".into(),
                })?;
            let count = u32::from_le_bytes(head[13..17].try_into().unwrap()) as usize;
            if count == 0 || count > MAX_SECTIONS {
                return Err(crate::error::CodeWebError::ExportError {
                    message: format!(
                        "invalid v20 section table: declared section count {count} is out of range"
                    ),
                });
            }
            let mut prefix = head.to_vec();
            prefix.resize(HEADER_LEN + count * TABLE_ENTRY_LEN, 0);
            file.read_exact(&mut prefix[HEADER_LEN..]).map_err(|_| {
                crate::error::CodeWebError::ExportError {
                    message: "invalid v20 section table: file ends inside the section table".into(),
                }
            })?;
            let table = SectionTable::parse_prefix(&prefix, STORE_VERSION, file_len)?;

            let mut store = Self::new("");
            for entry in &table.entries {
                // #221 注 2: the graph's `Stored` pointers are only meaningful
                // with the container binding META carries, so asking for the
                // GRAPH pins META regardless of the profile's own mask.
                let wants = profile.wants(entry.tag)
                    || (entry.tag == crate::graph::store_envelope::SECTION_META
                        && profile.wants(crate::graph::store_envelope::SECTION_GRAPH));
                if !wants {
                    continue;
                }
                match entry.tag {
                    crate::graph::store_envelope::SECTION_META => {
                        let meta: MetaSection =
                            Self::read_envelope_section(&mut file, entry, path)?;
                        store.version = meta.version;
                        store.project_name = meta.project_name;
                        store.created_at = meta.created_at;
                        store.updated_at = meta.updated_at;
                        store.sidecar = meta.sidecar;
                        store.sidecar_body_records = meta.sidecar_body_records;
                    }
                    crate::graph::store_envelope::SECTION_GRAPH => {
                        store.graph = Self::read_envelope_section(&mut file, entry, path)?;
                    }
                    crate::graph::store_envelope::SECTION_MANIFEST => {
                        store.manifest = Self::read_envelope_section(&mut file, entry, path)?;
                    }
                    crate::graph::store_envelope::SECTION_FINGERPRINTS => {
                        store.sql_fingerprint_index =
                            Self::read_envelope_section(&mut file, entry, path)?;
                    }
                    crate::graph::store_envelope::SECTION_LOCK_CLAUSES => {
                        store.lock_clause_index =
                            Self::read_envelope_section(&mut file, entry, path)?;
                    }
                    crate::graph::store_envelope::SECTION_PREDICATES => {
                        store.procedure_predicates =
                            Self::read_envelope_section(&mut file, entry, path)?;
                    }
                    crate::graph::store_envelope::SECTION_ROUTINE_PARAMS => {
                        store.routine_parameters =
                            Self::read_envelope_section(&mut file, entry, path)?;
                    }
                    _ => {
                        // Unknown tag: forward-compat. Positional skip only — its
                        // payload is never decoded by a reader that predates it.
                    }
                }
            }

            // Belt-and-suspenders: catches a store section that disagreed with
            // the file header despite passing its digest gate.
            if store.version != STORE_VERSION {
                return Err(crate::error::CodeWebError::StoreVersionMismatch {
                    path: path.to_path_buf(),
                    found: store.version,
                    expected: STORE_VERSION,
                });
            }
            // Bind the graph's `Stored` slots to their container before anything reads a
            // body. A missing or diverging file is an error here, so a half-written save
            // can never serve empty procedure bodies: `Project::take_or_load_store` turns
            // the failure into a full rebuild.
            store.open_records(path)?;
            store.rebuild_graph_indexes();
            return Ok(store);
        }

        file.seek(SeekFrom::Start(0))
            .map_err(|e| crate::error::CodeWebError::FileRead {
                path: path.to_path_buf(),
                source: e,
            })?;
        let payload_limit = file_len;
        let mut reader = BufReader::with_capacity(256 * 1024, file);
        // Bound bincode allocations to the remaining file size so corrupted or
        // non-store files fail immediately instead of attempting huge allocations.
        let store_result: Result<Self, _> = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .allow_trailing_bytes()
            .with_limit(payload_limit)
            .deserialize_from(&mut reader);
        let mut store: Self = match store_result {
            Ok(s) => s,
            Err(e) => {
                // If deserialization failed and the file looks like it has a header
                // (13+ bytes) but the magic didn't match, give a friendly error.
                if read_len == 13 && header[..9] != STORE_MAGIC {
                    return Err(crate::error::CodeWebError::ExportError {
                        message: format!(
                            "not a codeweb store (bad magic: expected CWEBSTORE, got {:?})",
                            &header[..9]
                        ),
                    });
                }
                return Err(crate::error::CodeWebError::ExportError {
                    message: format!("bincode deserialize: {} ({} bytes)", e, file_len),
                });
            }
        };

        // Belt-and-suspenders: catches legacy files whose struct.version field was
        // set to a mismatched value, and corrupted/garbage files that happened to
        // deserialize to *something*.
        if store.version != STORE_VERSION {
            return Err(crate::error::CodeWebError::StoreVersionMismatch {
                path: path.to_path_buf(),
                found: store.version,
                expected: STORE_VERSION,
            });
        }
        store.open_records(path)?;
        store.rebuild_graph_indexes();
        Ok(store)
    }

    /// Peek at the on-disk store's format version WITHOUT deserializing the
    /// payload. Returns `None` when the file is missing, unreadable, or has no
    /// recognizable header (legacy pre-#110 stores); callers treat `None` as
    /// stale.
    pub fn peek_version(path: &Path) -> Option<u32> {
        use std::io::Read;
        let mut file = std::fs::File::open(path).ok()?;
        let mut header = [0u8; 13];
        file.read_exact(&mut header).ok()?;
        if header[..9] != STORE_MAGIC {
            return None;
        }
        Some(u32::from_le_bytes([
            header[9], header[10], header[11], header[12],
        ]))
    }

    /// True when the on-disk bincode store's 13-byte header carries the
    /// expected magic and `version == STORE_VERSION`. Missing, unreadable, or
    /// headerless files are not current. Payload readability is NOT checked —
    /// a truncated or corrupt payload behind a valid header still counts as
    /// current (the analyze up-to-date fast path only needs the layout probe;
    /// the manifest sidecar has no version header, so this is what lets it
    /// detect a store written by an older layout).
    pub fn file_is_current(path: &Path) -> bool {
        Self::peek_version(path).is_some_and(|v| v == STORE_VERSION)
    }

    /// True when the on-disk JSON store's `version` field equals
    /// `STORE_VERSION`. Decodes ONLY that field (serde ignores the rest of the
    /// document), so the up-to-date fast path never constructs the full graph.
    /// Missing, unreadable, malformed, or stale-versioned files are not
    /// current — payload validity is not otherwise checked.
    pub fn json_file_is_current(path: &Path) -> bool {
        Self::json_peek_version(path).is_some_and(|version| version == STORE_VERSION)
    }

    /// Peek at the JSON store's `version` field WITHOUT decoding the graph,
    /// mirroring [`Self::peek_version`] for the bincode header. Returns `None`
    /// when the file is missing, unreadable, or malformed.
    pub fn json_peek_version(path: &Path) -> Option<u32> {
        #[derive(serde::Deserialize)]
        struct StoreVersionProbe {
            version: u32,
        }
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<StoreVersionProbe>(&text).ok())
            .map(|probe| probe.version)
    }

    /// The store as a JSON document, with `body_sql` back in the array shape the format
    /// has always had (§4.3-14).
    ///
    /// `--format json` predates the sidecar and its consumers read `body_sql` as a
    /// list, so the export must never emit `{"Stored": …}`; the serde bridge refuses
    /// to serialize a pointer for a human-readable format, and this method hydrates
    /// first so it never has to. Callers that keep using the store afterwards get the
    /// inline bodies back, which the next `save_bincode` re-publishes as generation+1.
    pub fn to_json_document(&mut self) -> crate::error::Result<String> {
        self.hydrate_body_sql()?;
        serde_json::to_string_pretty(self).map_err(|e| crate::error::CodeWebError::ExportError {
            message: format!("json serialize: {}", e),
        })
    }

    pub fn save_json(&mut self, path: &Path) -> crate::error::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| crate::error::CodeWebError::FileRead {
                path: parent.to_path_buf(),
                source: e,
            })?;
        }
        let json = self.to_json_document()?;
        std::fs::write(path, json).map_err(|e| crate::error::CodeWebError::FileRead {
            path: path.to_path_buf(),
            source: e,
        })?;
        Self::save_manifest_sidecar(path, &self.manifest)?;
        Ok(())
    }

    pub fn load_json(path: &Path) -> crate::error::Result<Self> {
        let json =
            std::fs::read_to_string(path).map_err(|e| crate::error::CodeWebError::FileRead {
                path: path.to_path_buf(),
                source: e,
            })?;
        let mut store: Self =
            serde_json::from_str(&json).map_err(|e| crate::error::CodeWebError::ExportError {
                message: format!("json deserialize: {}", e),
            })?;
        if store.version != STORE_VERSION {
            return Err(crate::error::CodeWebError::StoreVersionMismatch {
                path: path.to_path_buf(),
                found: store.version,
                expected: STORE_VERSION,
            });
        }
        store.rebuild_graph_indexes();
        Ok(store)
    }

    fn touch(&mut self) {
        self.updated_at = timestamp_ms();
    }

    /// `AnchorsOn` edges use a merge-spanning `(src, dst, kind, lowercased
    /// column, site)` key, mirroring `dedup()`'s `(kind, column, site)` key
    /// (see `should_keep_distinct_anchor_edges_through_dedup`): identical
    /// anchors collapse across stores while two params anchoring the same
    /// table on different columns both survive. Every other edge type
    /// keeps the per-store generic `(src, dst, tag)` key (`seen_edges`,
    /// below) — not reset per store would starve
    /// `merge_duplicate_table_access_edges`'s cross-store `AccessMode`
    /// union of the second store's `TableAccess` edge to union against.
    fn anchor_merge_key(
        src: &NodeKey,
        dst: &NodeKey,
        edge: &crate::graph::Edge,
    ) -> Option<AnchorMergeKey> {
        match edge {
            crate::graph::Edge::AnchorsOn {
                kind, column, site, ..
            } => Some((
                src.clone(),
                dst.clone(),
                *kind,
                column.clone().map(|c| c.to_lowercase()),
                *site,
            )),
            _ => None,
        }
    }

    /// Merge multiple stores into one, deduplicating shared nodes by NodeKey.
    /// Edges pointing to the same semantic entity are consolidated.
    ///
    /// Uses two-phase matching for Procedure/Function nodes:
    ///   Phase 1 — exact NodeKey match (schema + package + name)
    ///   Phase 2 — relaxed match (package + name, ignoring schema)
    /// This handles the case where SQL analysis produces `proc:BIGFUND.PKG_FOO.sp`
    /// but CGEF import produces `proc:pkg_foo.sp` (no schema).
    pub fn merge(mut stores: Vec<Self>, merged_name: &str) -> Self {
        // Copying a node must not copy a `SidecarRef`: that offset belongs to *its
        // own* container and the merged store has none, so the bodies come back inline
        // first (§4.3-9). `merge` is infallible, so an unreadable container is reported
        // and leaves that store's routine pointers dangling rather than silently
        // dropping their SQL — reading one of those pointers errors, see
        // `node_body_sql`.
        for store in &mut stores {
            if let Err(err) = store.hydrate_body_sql() {
                eprintln!("merge: {}", err);
            }
        }
        let mut merged = GraphStore::new(merged_name);
        // `AnchorsOn` edges use a dedicated cross-store key (see
        // `anchor_merge_key`); `merged.graph` starts empty above, so this
        // naturally covers "already in the accumulator" duplicates from
        // earlier stores without needing to be seeded from anything.
        let mut seen_anchor_keys: HashSet<AnchorMergeKey> = HashSet::new();
        // For each routine node that survives the merge, the index of the store it
        // came from. Its parameters are copied from that store only: a store that
        // contributed a node without a `routine_parameters` entry (an imported or
        // partial node) must not inherit another store's signature.
        let mut routine_param_sources: HashMap<String, usize> = HashMap::new();

        for (store_index, store) in stores.iter().enumerate() {
            for (key, predicates) in &store.procedure_predicates {
                let entry = merged.procedure_predicates.entry(key.clone()).or_default();
                for predicate in predicates {
                    if !entry.contains(predicate) {
                        entry.push(predicate.clone());
                    }
                }
            }
            let mut idx_map: HashMap<NodeIndex, NodeIndex> = HashMap::new();

            // Build a reverse-relaxed index: maps relaxed(key) → existing index
            // for nodes that have schema. Allows matching incoming schema-less
            // nodes against existing schema-qualified nodes.
            let relaxed_reverse: HashMap<NodeKey, NodeIndex> = merged
                .node_key_index
                .iter()
                .filter_map(|(key, &idx)| key.relaxed().map(|rk| (rk, idx)))
                .collect();

            for old_idx in store.graph.node_indices() {
                let key = NodeKey::from_node(&store.graph[old_idx]);

                // Phase 1: exact NodeKey match
                if let Some(&existing) = merged.node_key_index.get(&key) {
                    idx_map.insert(old_idx, existing);
                    continue;
                }

                // Phase 2a: incoming has schema → try relaxed (drop schema)
                if let Some(ref rk) = key.relaxed() {
                    if let Some(&existing) = merged.node_key_index.get(rk) {
                        idx_map.insert(old_idx, existing);
                        continue;
                    }
                }

                // Phase 2b: incoming has no schema → check if a schema-qualified
                // version already exists via the reverse-relaxed index
                if let Some(&existing) = relaxed_reverse.get(&key) {
                    idx_map.insert(old_idx, existing);
                    continue;
                }

                // No match — add as new node
                let new_idx = merged.graph.add_node(store.graph[old_idx].clone());
                merged.node_key_index.insert(key.clone(), new_idx);
                routine_param_sources.insert(key.to_string(), store_index);
                idx_map.insert(old_idx, new_idx);
            }

            let mut seen_edges: HashSet<(NodeKey, NodeKey, String)> = HashSet::new();
            let mut table_access_merge_map: HashMap<
                (NodeKey, NodeKey),
                petgraph::graph::EdgeIndex,
            > = HashMap::new();
            for old_edge_idx in store.graph.edge_indices() {
                let (src, dst) = store.graph.edge_endpoints(old_edge_idx).unwrap();
                let src_key = NodeKey::from_node(&store.graph[src]);
                let dst_key = NodeKey::from_node(&store.graph[dst]);
                let edge_type = edge_type_tag(&store.graph[old_edge_idx]);

                let is_duplicate =
                    match Self::anchor_merge_key(&src_key, &dst_key, &store.graph[old_edge_idx]) {
                        Some(anchor_key) => !seen_anchor_keys.insert(anchor_key),
                        None => {
                            let dedup_key = (src_key.clone(), dst_key.clone(), edge_type.clone());
                            !seen_edges.insert(dedup_key)
                        }
                    };
                if is_duplicate {
                    continue;
                }

                let new_src = idx_map[&src];
                let new_dst = idx_map[&dst];
                let new_edge =
                    merged
                        .graph
                        .add_edge(new_src, new_dst, store.graph[old_edge_idx].clone());

                if edge_type == "table_access" {
                    table_access_merge_map.insert((src_key, dst_key), new_edge);
                }
            }

            Self::merge_duplicate_table_access_edges(&mut merged.graph);

            for (file, records) in &store.manifest {
                merged.manifest.insert(file.clone(), records.clone());
            }
        }

        // Copy each surviving routine's signature from the store that contributed
        // its node. A winner with no entry keeps none (an imported/partial node must
        // not pick up another store's signature); an empty list is a declaration too
        // and is copied as-is.
        for (key, store_index) in &routine_param_sources {
            if let Some(parameters) = stores[*store_index].routine_parameters.get(key) {
                merged
                    .routine_parameters
                    .insert(key.clone(), parameters.clone());
            }
        }

        merged.rebuild_secondary_indexes();
        merged.touch();
        merged
    }

    /// Rebuild the two body-derived indexes (`sql_fingerprint_index`, `lock_clause_index`)
    /// in a single node walk that pulls each `Stored` body from one sequential scan, so a
    /// reindex costs a pass over the container rather than materializing every body into
    /// inline slots (issue #202 Tier 4 4b-3). Peak extra memory is one body, not the whole
    /// region. Reusing [`BodySource`] keeps the pairing and its degrade-on-surprise rules
    /// identical to [`Self::search_by_sql`], and the one merged walk reproduces the exact
    /// per-key insert order of the two separate builds it replaces — so the resulting maps
    /// are byte-for-byte what a fully-hydrated rebuild produced.
    ///
    /// Both entry points predate `Result`: a container that surprises the scan falls back
    /// to per-node reads inside [`BodySource::fragments_for`], and a missing container
    /// degrades node-by-node. The index may be incomplete in that case — which the next
    /// healthy `analyze` repairs — never a panic and never a silent success.
    fn rebuild_sql_indexes_streamed(&mut self) {
        let mut fingerprint: HashMap<String, Vec<(NodeIndex, String)>> = HashMap::new();
        let mut lock_clause: HashMap<String, Vec<(NodeIndex, String)>> = HashMap::new();
        {
            let mut source = self.body_source();
            for idx in self.graph.node_indices() {
                // Only routine nodes carry a body; pulling for the others would both read
                // nothing and (for a Stored slot) mis-pair the scan against carrier order.
                let frags = if matches!(
                    self.graph[idx],
                    Node::Procedure { .. } | Node::Function { .. }
                ) {
                    Some(source.fragments_for(self, idx))
                } else {
                    None
                };
                Self::index_sql_fingerprint_for_node(
                    &self.graph,
                    idx,
                    &mut fingerprint,
                    frags.as_ref(),
                );
                Self::index_lock_clause_for_node(
                    &self.graph,
                    idx,
                    &mut lock_clause,
                    frags.as_ref(),
                );
            }
        }
        self.sql_fingerprint_index = fingerprint;
        self.lock_clause_index = lock_clause;
    }

    fn rebuild_secondary_indexes(&mut self) {
        self.rebuild_graph_indexes();
        self.rebuild_sql_indexes_streamed();
    }

    #[allow(dead_code)]
    pub fn dead_routines(&self) -> Vec<NodeIndex> {
        self.nodes_by_type("proc")
            .iter()
            .chain(self.nodes_by_type("func").iter())
            .filter(|&&idx| {
                self.graph
                    .neighbors_directed(idx, petgraph::Direction::Incoming)
                    .count()
                    == 0
                    && self
                        .graph
                        .neighbors_directed(idx, petgraph::Direction::Outgoing)
                        .count()
                        == 0
            })
            .copied()
            .collect()
    }

    #[allow(dead_code)]
    pub fn entry_points(&self) -> Vec<NodeIndex> {
        self.graph
            .node_indices()
            .filter(|&idx| {
                self.graph
                    .neighbors_directed(idx, petgraph::Direction::Incoming)
                    .count()
                    == 0
            })
            .collect()
    }

    #[allow(dead_code)]
    pub fn find_cycles(&self) -> Vec<Vec<NodeIndex>> {
        petgraph::algo::kosaraju_scc(&self.graph)
            .into_iter()
            .filter(|scc| scc.len() > 1)
            .collect()
    }

    #[allow(dead_code)]
    pub fn impact(&self, node: NodeIndex, max_depth: Option<usize>) -> Vec<NodeIndex> {
        use crate::graph::query::filter::EdgeFilter;
        use crate::graph::query::traversal::GraphTraversal;

        let mut traversal = GraphTraversal::new(&self.graph, node)
            .incoming()
            .edge_filter(EdgeFilter::new());

        if let Some(depth) = max_depth {
            traversal = traversal.max_depth(depth);
        }

        traversal.collect_nodes()
    }

    fn merge_duplicate_table_access_edges(graph: &mut crate::graph::CodeGraph) {
        use std::collections::HashMap;
        let mut merge_targets: HashMap<
            (
                petgraph::graph::NodeIndex,
                petgraph::graph::NodeIndex,
                crate::graph::DataFlowKind,
            ),
            Vec<petgraph::graph::EdgeIndex>,
        > = HashMap::new();
        for edge_idx in graph.edge_indices() {
            if let crate::graph::Edge::TableAccess { flow_kind, .. } = &graph[edge_idx] {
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
            let (mut merged_modes, mut merged_kinds) =
                if let crate::graph::Edge::TableAccess {
                    modes, write_kinds, ..
                } = &graph[keep]
                {
                    (*modes, write_kinds.clone())
                } else {
                    continue;
                };
            for &remove_idx in &edge_indices {
                if let crate::graph::Edge::TableAccess {
                    modes, write_kinds, ..
                } = &graph[remove_idx]
                {
                    merged_modes |= *modes;
                    for wk in write_kinds {
                        merged_kinds.insert(*wk);
                    }
                }
            }
            if let crate::graph::Edge::TableAccess {
                modes, write_kinds, ..
            } = &mut graph[keep]
            {
                *modes = merged_modes;
                *write_kinds = merged_kinds;
            }
            edges_to_remove.extend(edge_indices);
        }
        // Same swap-remove hazard as the single-store path (issue #175):
        // descending order keeps every pending EdgeIndex valid.
        crate::graph::remove_edges_descending(graph, edges_to_remove);
    }
}

pub(crate) fn extract_schema(node: &Node) -> Option<&str> {
    match node {
        Node::Procedure { id, .. } | Node::Function { id, .. } => id.schema.as_deref(),
        Node::Table { schema, .. } | Node::View { schema, .. } => schema.as_deref(),
        Node::Package { schema, .. } => schema.as_deref(),
        Node::Type { schema, .. } => schema.as_deref(),
        Node::Sequence { schema, .. } => schema.as_deref(),
        Node::MaterializedView { schema, .. } => schema.as_deref(),
        Node::Synonym { schema, .. } => schema.as_deref(),
        _ => None,
    }
}

pub fn node_source_file(node: &Node) -> Option<PathBuf> {
    match node {
        Node::Procedure { location, .. } => Some(location.file.to_path_buf()),
        Node::Function { location, .. } => Some(location.file.to_path_buf()),
        Node::MappedStatement { xml_file, .. } => Some(xml_file.clone()),
        Node::JavaSql { java_file, .. } => Some(java_file.clone()),
        Node::JavaMethod { file, .. } => Some(file.clone()),
        Node::JavaClass { file, .. } => Some(file.clone()),
        Node::Table { location, .. } => location.as_ref().map(|l| l.file.to_path_buf()),
        Node::View { location, .. } => location.as_ref().map(|l| l.file.to_path_buf()),
        Node::Unresolved { .. } => None,
        Node::Package { location, .. } => Some(location.file.to_path_buf()),
        Node::Trigger { location, .. } => Some(location.file.to_path_buf()),
        Node::Type { location, .. } => Some(location.file.to_path_buf()),
        Node::Sequence { location, .. } => location.as_ref().map(|l| l.file.to_path_buf()),
        Node::Index { location, .. } => Some(location.file.to_path_buf()),
        Node::MaterializedView { location, .. } => Some(location.file.to_path_buf()),
        Node::Synonym { location, .. } => Some(location.file.to_path_buf()),
        Node::Event { location, .. } => Some(location.file.to_path_buf()),
        Node::BuiltinFunction { location, .. } => Some(location.file.to_path_buf()),
        Node::Custom { location, .. } => location.as_ref().map(|l| l.file.to_path_buf()),
        Node::JspPage { path, .. } => Some(path.clone()),
        Node::JspSql { file, .. } => Some(file.clone()),
    }
}

fn edge_source_file(edge: &crate::graph::Edge) -> Option<&Path> {
    match edge {
        crate::graph::Edge::DirectCall { location, .. }
        | crate::graph::Edge::DynamicCall { location, .. }
        | crate::graph::Edge::CallsProcedure { location }
        | crate::graph::Edge::InvokesMapper { location }
        | crate::graph::Edge::CallsJava { location }
        | crate::graph::Edge::UsesBuiltinFunction { location }
        | crate::graph::Edge::Extends { location }
        | crate::graph::Edge::Implements { location }
        | crate::graph::Edge::TableAccess { location, .. }
        | crate::graph::Edge::DependsOn { location, .. }
        | crate::graph::Edge::TriggersRoutine { location }
        | crate::graph::Edge::ReferencesType { location }
        | crate::graph::Edge::UsesSequence { location }
        | crate::graph::Edge::IndexesTable { location }
        | crate::graph::Edge::AliasesObject { location }
        | crate::graph::Edge::AnchorsOn { location, .. } => Some(location.file.as_path()),
        crate::graph::Edge::CustomEdge { location, .. } => {
            location.as_ref().map(|l| l.file.as_path())
        }
        crate::graph::Edge::ContainsMethod
        | crate::graph::Edge::ContainsSql
        | crate::graph::Edge::ContainsRoutine => None,
    }
}

#[allow(dead_code)]
fn timestamp_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// See [`GraphStore::anchor_merge_key`] for why `AnchorsOn` edges get a
/// dedicated cross-store dedup key, checked separately from the generic
/// per-store `(src, dst, tag)` key used by every other edge type in `merge`.
type AnchorMergeKey = (NodeKey, NodeKey, AnchorKind, Option<String>, AnchorSite);

fn edge_type_tag(edge: &crate::graph::Edge) -> String {
    match edge {
        crate::graph::Edge::DirectCall { scope, .. } => match scope {
            crate::graph::CallScope::IntraPackage => "intra_call",
            crate::graph::CallScope::CrossPackage => "cross_call",
            crate::graph::CallScope::External => "direct",
        },
        crate::graph::Edge::DynamicCall { .. } => "dynamic",
        crate::graph::Edge::CallsProcedure { .. } => "calls_procedure",
        crate::graph::Edge::InvokesMapper { .. } => "invokes_mapper",
        crate::graph::Edge::CallsJava { .. } => "calls_java",
        crate::graph::Edge::UsesBuiltinFunction { .. } => "uses_builtin_function",
        crate::graph::Edge::ContainsMethod => "contains_method",
        crate::graph::Edge::ContainsSql => "contains_sql",
        crate::graph::Edge::Extends { .. } => "extends",
        crate::graph::Edge::Implements { .. } => "implements",
        crate::graph::Edge::TableAccess { .. } => "table_access",
        crate::graph::Edge::DependsOn { .. } => "depends_on",
        crate::graph::Edge::ContainsRoutine => "contains_routine",
        crate::graph::Edge::TriggersRoutine { .. } => "triggers_routine",
        crate::graph::Edge::ReferencesType { .. } => "references_type",
        crate::graph::Edge::UsesSequence { .. } => "uses_sequence",
        crate::graph::Edge::IndexesTable { .. } => "indexes_table",
        crate::graph::Edge::AliasesObject { .. } => "aliases_object",
        crate::graph::Edge::AnchorsOn { .. } => "anchors_on",
        crate::graph::Edge::CustomEdge { type_name, .. } => {
            return format!("custom:{}", type_name);
        }
    }
    .to_string()
}

#[allow(dead_code)]
fn pick_richer_node(a: &Node, idx_a: NodeIndex, b: &Node, idx_b: NodeIndex) -> NodeIndex {
    match (a, b) {
        (Node::Procedure { partial: false, .. }, Node::Procedure { partial: true, .. }) => idx_a,
        (Node::Procedure { partial: true, .. }, Node::Procedure { partial: false, .. }) => idx_b,
        (Node::Function { partial: false, .. }, Node::Function { partial: true, .. }) => idx_a,
        (Node::Function { partial: true, .. }, Node::Function { partial: false, .. }) => idx_b,
        (
            Node::Table {
                location: Some(_), ..
            },
            Node::Table { location: None, .. },
        ) => idx_a,
        (
            Node::Table { location: None, .. },
            Node::Table {
                location: Some(_), ..
            },
        ) => idx_b,
        (
            Node::Sequence {
                location: Some(_), ..
            },
            Node::Sequence { location: None, .. },
        ) => idx_a,
        (
            Node::Sequence { location: None, .. },
            Node::Sequence {
                location: Some(_), ..
            },
        ) => idx_b,
        _ => idx_a,
    }
}

#[derive(Debug, Default, Serialize)]
pub struct StoreStats {
    pub procedures: usize,
    pub functions: usize,
    pub unresolved: usize,
    pub mappers: usize,
    pub java_sql: usize,
    pub java_methods: usize,
    pub java_classes: usize,
    pub tables: usize,
    pub views: usize,
    pub packages: usize,
    pub triggers: usize,
    pub types: usize,
    pub sequences: usize,
    pub indexes: usize,
    pub materialized_views: usize,
    pub synonyms: usize,
    pub events: usize,
    pub builtin_functions: usize,
    pub custom_nodes: usize,
    pub custom_edges: usize,
    pub edges: usize,
    pub files: usize,
    // jsp_* 是**持久化**统计字段：不随 feature 门控（store bincode 布局稳定
    // 对 feature 组合的硬约束，见 STORE_VERSION 注释）。
    pub jsp_pages: usize,
    pub jsp_sql: usize,
    // Tier 4 §4.3-4：body 的聚合计数从 slot 头算，Inline 与 Stored 一视同仁，绝不为
    // 汇总把整区水合。三个字段都是持久化口径（`stats` 跨版本要可比）。
    pub bodies: usize,
    pub body_fragments: usize,
    pub body_bytes: u64,
}

#[derive(Debug, Default, Serialize)]
pub struct DedupReport {
    pub nodes_before: usize,
    pub nodes_after: usize,
    pub nodes_removed: usize,
    pub edges_before: usize,
    pub edges_after: usize,
    pub edges_removed: usize,
    pub unresolved_resolved: usize,
}

impl GraphStore {
    /// Rebuild all indexes from scratch after structural graph changes.
    /// Covers: node_key_index, file_nodes, secondary indexes, fingerprint and lock indexes.
    fn rebuild_all_indexes(&mut self) {
        self.rebuild_secondary_indexes();
    }

    /// Deduplicate nodes by [`NodeKey`], rewire edges, deduplicate edges, and rebuild all indexes.
    ///
    /// # Phases
    ///
    /// 1. **Node dedup** — groups nodes by [`NodeKey`]. When duplicates exist, uses
    ///    [`pick_richer_node`] to decide which to keep, then rewires all edges from the
    ///    removed node to the canonical node.
    /// 2. **Edge dedup** — for each `(src, dst, edge_type)` group, keeps one edge.
    ///    [`Edge::TableAccess`] edges have their `modes` / `write_kinds` merged.
    /// 3. **(implicit)** — [`NodeKey::Unresolved`] dedup is already handled by Phase 1.
    /// 4. **Rebuild indexes** — all secondary indexes, file maps, and reverse deps are
    ///    reconstructed from scratch.
    pub fn dedup(&mut self) -> DedupReport {
        let nodes_before = self.graph.node_count();
        let edges_before = self.graph.edge_count();

        let nodes_removed;
        let edges_removed;
        let unresolved_resolved;

        {
            let all_indices: Vec<NodeIndex> = self.graph.node_indices().collect();

            let mut canonical: HashMap<NodeKey, NodeIndex> = HashMap::new();
            for &idx in &all_indices {
                let key = NodeKey::from_node(&self.graph[idx]);
                canonical.entry(key).or_insert(idx);
            }

            let mut to_remove: Vec<NodeIndex> = Vec::new();
            let mut removed_to_canonical: HashMap<NodeIndex, NodeIndex> = HashMap::new();
            let mut unresolved_count = 0usize;

            for &idx in &all_indices {
                let key = NodeKey::from_node(&self.graph[idx]);
                let c_idx = canonical[&key];
                if idx == c_idx {
                    continue;
                }

                let keep = pick_richer_node(&self.graph[c_idx], c_idx, &self.graph[idx], idx);

                if keep == idx {
                    canonical.insert(key, idx);
                    to_remove.push(c_idx);
                    removed_to_canonical.insert(c_idx, idx);
                    if matches!(&self.graph[c_idx], Node::Unresolved { .. }) {
                        unresolved_count += 1;
                    }
                } else {
                    to_remove.push(idx);
                    removed_to_canonical.insert(idx, c_idx);
                    if matches!(&self.graph[idx], Node::Unresolved { .. }) {
                        unresolved_count += 1;
                    }
                }
            }

            let mut final_mapping: HashMap<NodeIndex, NodeIndex> = HashMap::new();
            for &remove in &to_remove {
                let mut canon = remove;
                while let Some(&next) = removed_to_canonical.get(&canon) {
                    canon = next;
                }
                final_mapping.insert(remove, canon);
            }

            #[allow(clippy::type_complexity)]
            let mut rewires: Vec<(NodeIndex, NodeIndex, crate::graph::Edge)> = Vec::new();

            for (&remove, &canon) in &final_mapping {
                for edge_ref in self
                    .graph
                    .edges_directed(remove, petgraph::Direction::Incoming)
                {
                    let src = edge_ref.source();
                    let final_src = final_mapping.get(&src).copied().unwrap_or(src);
                    if final_src != canon {
                        rewires.push((final_src, canon, edge_ref.weight().clone()));
                    }
                }
                for edge_ref in self
                    .graph
                    .edges_directed(remove, petgraph::Direction::Outgoing)
                {
                    let dst = edge_ref.target();
                    let final_dst = final_mapping.get(&dst).copied().unwrap_or(dst);
                    if canon != final_dst {
                        rewires.push((canon, final_dst, edge_ref.weight().clone()));
                    }
                }
            }

            for (src, dst, weight) in &rewires {
                self.graph.add_edge(*src, *dst, weight.clone());
            }

            nodes_removed = to_remove.len();
            unresolved_resolved = unresolved_count;

            let mut sorted_remove: Vec<NodeIndex> = to_remove;
            sorted_remove.sort();
            sorted_remove.dedup();
            sorted_remove.sort_by(|a, b| b.cmp(a));
            for idx in sorted_remove {
                self.graph.remove_node(idx);
            }
        }

        {
            let all_edges: Vec<petgraph::graph::EdgeIndex> = self.graph.edge_indices().collect();
            let mut edge_groups: HashMap<
                (NodeIndex, NodeIndex, String),
                Vec<petgraph::graph::EdgeIndex>,
            > = HashMap::new();
            for &edge_idx in &all_edges {
                let (src, dst) = self.graph.edge_endpoints(edge_idx).unwrap();
                let tag = edge_type_tag(&self.graph[edge_idx]);
                edge_groups
                    .entry((src, dst, tag))
                    .or_default()
                    .push(edge_idx);
            }

            // Phase A: collect all edge data and TableAccess merge info
            // BEFORE any removal. petgraph remove_edge uses swap_remove,
            // so interleaving access with removal can panic when a cached
            // EdgeIndex equals the swapped-out last slot.
            let mut to_remove: Vec<petgraph::graph::EdgeIndex> = Vec::new();
            for ((_src, _dst, tag), group) in edge_groups {
                if group.len() <= 1 {
                    continue;
                }
                if tag == "anchors_on" {
                    // `AnchorsOn` edges on the same (proc, table) pair are not
                    // interchangeable duplicates: distinct params/vars can each
                    // anchor a different column of the same table (issue #158).
                    // Only collapse edges whose (kind, column, site) are all equal;
                    // keep one representative per distinct combination.
                    let mut seen: Vec<(
                        crate::parser::AnchorKind,
                        Option<String>,
                        crate::parser::AnchorSite,
                    )> = Vec::new();
                    for &edge_idx in &group {
                        if let crate::graph::Edge::AnchorsOn {
                            kind, column, site, ..
                        } = &self.graph[edge_idx]
                        {
                            let key = (*kind, column.clone().map(|c| c.to_lowercase()), *site);
                            if seen.contains(&key) {
                                to_remove.push(edge_idx);
                            } else {
                                seen.push(key);
                            }
                        }
                    }
                    continue;
                }
                let mut group = group;
                let keep = group.remove(0);
                if tag == "table_access" {
                    // Merge modes/write_kinds from all remove edges into keep.
                    let mut merged_modes: Option<crate::graph::AccessMode> = None;
                    let mut merged_kinds: Vec<crate::graph::WriteKind> = Vec::new();
                    for &remove_idx in &group {
                        if let crate::graph::Edge::TableAccess {
                            modes, write_kinds, ..
                        } = &self.graph[remove_idx]
                        {
                            merged_modes = Some(merged_modes.map_or(*modes, |m| m | *modes));
                            merged_kinds.extend(write_kinds.iter().copied());
                        }
                    }
                    if let Some(modes) = merged_modes {
                        if let crate::graph::Edge::TableAccess {
                            modes: keep_modes,
                            write_kinds: keep_kinds,
                            ..
                        } = &mut self.graph[keep]
                        {
                            *keep_modes |= modes;
                            keep_kinds.extend(merged_kinds);
                        }
                    }
                }
                to_remove.extend(group.iter().copied());
            }

            // Phase B: remove edges in descending index order.
            // Higher indices removed first → lower pending indices stay valid.
            to_remove.sort_unstable();
            to_remove.dedup();
            edges_removed = to_remove.len();
            for idx in to_remove.into_iter().rev() {
                self.graph.remove_edge(idx);
            }
        }

        self.rebuild_all_indexes();
        self.updated_at = timestamp_ms();

        DedupReport {
            nodes_before,
            nodes_after: self.graph.node_count(),
            nodes_removed,
            edges_before,
            edges_after: self.graph.edge_count(),
            edges_removed,
            unresolved_resolved,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tempfile::TempDir;

    fn sql_text_matches(sql_text: &str, query_lower: &str) -> bool {
        let prepared = crate::sql_match::PreparedQuery::new(query_lower);
        prepared.matches(sql_text)
    }

    #[test]
    fn pick_richer_node_prefers_located_sequence() {
        let inferred = Node::Sequence {
            schema: None,
            name: "my_seq".to_string(),
            explicit: false,
            location: None,
        };
        let located = Node::Sequence {
            schema: None,
            name: "my_seq".to_string(),
            explicit: true,
            location: Some(crate::graph::SourceLocation {
                file: Arc::new(PathBuf::from("sequence.sql")),
                line: 1,
            }),
        };
        let idx_a = NodeIndex::new(0);
        let idx_b = NodeIndex::new(1);

        assert_eq!(pick_richer_node(&inferred, idx_a, &located, idx_b), idx_b);
    }

    #[test]
    fn test_bincode_roundtrip_edge_only() {
        let mut graph = CodeGraph::new();
        let proc = crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("pkg".to_string()),
                package: None,
                name: "do_work".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: crate::graph::SourceLocation {
                file: std::sync::Arc::new(std::path::PathBuf::from("a.sql")),
                line: 1,
            },
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        };
        let table = crate::graph::Node::Table {
            schema: Some("public".to_string()),
            name: "orders".to_string(),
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
        };
        let proc_idx = graph.add_node(proc);
        let table_idx = graph.add_node(table);
        graph.add_edge(
            proc_idx,
            table_idx,
            crate::graph::Edge::TableAccess {
                flow_kind: crate::graph::DataFlowKind::DmlAccess,
                modes: crate::graph::AccessMode::Read,
                write_kinds: std::collections::HashSet::new(),
                location: crate::graph::SourceLocation {
                    file: std::sync::Arc::new(std::path::PathBuf::from("a.sql")),
                    line: 5,
                },
                column_analysis: crate::graph::ColumnDataSlot::Empty,
            },
        );

        let bytes = bincode::serialize(&graph).unwrap();
        let back: CodeGraph = bincode::deserialize(&bytes).unwrap();
        assert_eq!(back.node_count(), 2);
        assert_eq!(back.edge_count(), 1);
    }

    #[test]
    fn test_bincode_roundtrip_via_file() {
        let dir = TempDir::new().unwrap();

        let mut graph = CodeGraph::new();
        let proc = crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("pkg".to_string()),
                package: None,
                name: "do_work".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: crate::graph::SourceLocation {
                file: std::sync::Arc::new(std::path::PathBuf::from("a.sql")),
                line: 1,
            },
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        };
        let table = crate::graph::Node::Table {
            schema: Some("public".to_string()),
            name: "orders".to_string(),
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
        };
        let proc_idx = graph.add_node(proc);
        let table_idx = graph.add_node(table);
        let write_kinds = std::collections::HashSet::new();
        graph.add_edge(
            proc_idx,
            table_idx,
            crate::graph::Edge::TableAccess {
                flow_kind: crate::graph::DataFlowKind::DmlAccess,
                modes: crate::graph::AccessMode::Read,
                write_kinds,
                location: crate::graph::SourceLocation {
                    file: std::sync::Arc::new(std::path::PathBuf::from("a.sql")),
                    line: 5,
                },
                column_analysis: crate::graph::ColumnDataSlot::Empty,
            },
        );

        let mut store = GraphStore::from_graph("test", graph);
        let path = dir.path().join("test.bincode");
        store.save_bincode(&path).unwrap();

        let bytes = std::fs::read(&path).unwrap();
        eprintln!("File size: {} bytes", bytes.len());

        let loaded = GraphStore::load_bincode(&path).unwrap();
        assert_eq!(loaded.graph().node_count(), 2);
        assert_eq!(loaded.graph().edge_count(), 1);
    }

    #[test]
    fn test_bincode_roundtrip_with_custom_node() {
        let mut graph = CodeGraph::new();
        let mut key_fields = std::collections::BTreeMap::new();
        key_fields.insert("interface".to_string(), "com.example.Svc".to_string());
        let mut props = std::collections::BTreeMap::new();
        props.insert("version".to_string(), serde_json::json!("2.0"));
        let node = crate::graph::Node::Custom {
            type_name: Box::new("dubbo_service".to_string()),
            label: Box::new("com.example.Svc".to_string()),
            key_fields: Box::new(key_fields),
            properties: Box::new(crate::graph::JsonMap(props)),
            location: None,
        };
        graph.add_node(node);

        let mut store = GraphStore::from_graph("test", graph);
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("test.bincode");
        store.save_bincode(&path).unwrap();

        let loaded = GraphStore::load_bincode(&path).unwrap();
        assert_eq!(loaded.graph().node_count(), 1);
    }

    #[test]
    fn test_bincode_roundtrip_table_with_partition_and_distribute() {
        // Regression test: PartitionInfo/DistributeInfo used #[serde(tag = "...")]
        // which requires deserialize_any — bincode does not support that.
        let mut graph = CodeGraph::new();
        let table = crate::graph::Node::Table {
            schema: Some("public".to_string()),
            name: "orders".to_string(),
            explicit: false,
            system: false,
            location: None,
            columns: Box::new(vec![
                crate::graph::ColumnSummary {
                    name: "id".to_string(),
                    data_type: "BIGINT".to_string(),
                    nullable: false,
                    is_primary_key: true,
                    default_value: None,
                    comment: None,
                },
                crate::graph::ColumnSummary {
                    name: "created_at".to_string(),
                    data_type: "TIMESTAMP".to_string(),
                    nullable: false,
                    is_primary_key: false,
                    default_value: Some("now()".to_string()),
                    comment: Some("creation time".to_string()),
                },
            ]),
            partition_by: Some(Box::new(crate::graph::PartitionInfo::Range {
                columns: vec!["created_at".to_string()],
                partitions: vec!["p_2024".to_string(), "p_2025".to_string()],
            })),
            distribute_by: Some(Box::new(crate::graph::DistributeInfo::Hash {
                columns: vec!["user_id".to_string()],
            })),
            tablespace: Some("pg_default".to_string()),
            temporary: false,
            unlogged: false,
            ddl_source: None,
        };
        graph.add_node(table);

        let mut store = GraphStore::from_graph("partition-test", graph);
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("partition.bincode");
        store.save_bincode(&path).unwrap();

        let loaded = GraphStore::load_bincode(&path).unwrap();
        assert_eq!(loaded.graph().node_count(), 1);

        let raw_nodes = loaded.graph().raw_nodes();
        let table_node = &raw_nodes[0].weight;
        match table_node {
            crate::graph::Node::Table {
                name,
                columns,
                partition_by,
                distribute_by,
                ..
            } => {
                assert_eq!(name, "orders");
                assert_eq!(columns.len(), 2);
                assert!(partition_by.is_some());
                assert!(distribute_by.is_some());
            }
            other => panic!("Expected Table node, got {:?}", other),
        }
    }

    #[test]
    fn test_old_cache_version_rejected() {
        let dir = TempDir::new().unwrap();
        let json_path = dir.path().join("test.json");

        let graph = CodeGraph::new();
        let mut store = GraphStore::from_graph("test", graph);
        store.save_json(&json_path).unwrap();

        let loaded = GraphStore::load_json(&json_path);
        assert!(loaded.is_ok(), "Current version should load fine");

        let json_str = std::fs::read_to_string(&json_path).unwrap();
        let mut json_val: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        json_val["version"] = serde_json::Value::from(3u64);
        std::fs::write(&json_path, serde_json::to_string(&json_val).unwrap()).unwrap();

        let result = GraphStore::load_json(&json_path);
        assert!(result.is_err(), "Version 3 cache should be rejected");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("store version mismatch"),
            "Error should mention version: {}",
            err_msg
        );
    }

    #[test]
    fn save_bincode_writes_magic_version_header() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("with_header.bincode");
        let mut store = GraphStore::new("probe-test");
        store.save_bincode(&path).unwrap();

        let bytes = std::fs::read(&path).unwrap();
        assert!(
            bytes.len() >= 13,
            "file must have at least a 13-byte header"
        );
        assert_eq!(&bytes[..9], b"CWEBSTORE", "magic header must be CWEBSTORE");
        let stored_ver = u32::from_le_bytes(bytes[9..13].try_into().unwrap());
        assert_eq!(
            stored_ver, STORE_VERSION,
            "header version must match constant"
        );
    }

    #[test]
    fn load_bincode_round_trips_with_header() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("roundtrip.bincode");
        let mut store = GraphStore::from_graph("roundtrip", CodeGraph::new());
        store.save_bincode(&path).unwrap();
        let loaded = GraphStore::load_bincode(&path);
        assert!(
            loaded.is_ok(),
            "round-trip should succeed: {:?}",
            loaded.err()
        );
        assert_eq!(loaded.unwrap().version, STORE_VERSION);
    }

    #[test]
    fn procedure_predicates_survive_bincode_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("predicates.bincode");
        let mut store = GraphStore::from_graph("roundtrip", CodeGraph::new());
        store.procedure_predicates.insert(
            "proc:p".to_string(),
            vec![crate::parser::PlPredicate {
                id: "B001".to_string(),
                line: 3,
                origin: "IF r.x = '1'".to_string(),
                kind: crate::parser::PredicateKind::If,
                confidence: crate::parser::Confidence::High,
                table_predicate: Some(crate::parser::TablePredicate {
                    table: "t".to_string(),
                    clauses: vec![
                        crate::parser::PredicateClause {
                            column: "x".to_string(),
                            op: crate::parser::FilterOperator::Eq,
                            value: crate::parser::FilterValue::String("1".to_string()),
                            transform: None,
                            raw_column: None,
                        },
                        // #167/#169: a transform-carrying clause must also survive the
                        // bincode round-trip via the hand-written `is_human_readable`
                        // Serialize impl (skip_serializing_if would corrupt the layout).
                        crate::parser::PredicateClause {
                            column: "stock_kind".to_string(),
                            op: crate::parser::FilterOperator::Eq,
                            value: crate::parser::FilterValue::String("05".to_string()),
                            transform: Some(crate::parser::FilterTransform {
                                fn_name: "substr".to_string(),
                                args: vec![
                                    crate::parser::FilterValue::Integer(1),
                                    crate::parser::FilterValue::Integer(2),
                                ],
                            }),
                            raw_column: None,
                        },
                    ],
                }),
                needs_review: None,
                param_table_hint: None,
            }],
        );

        store.save_bincode(&path).unwrap();
        let loaded = GraphStore::load_bincode(&path).unwrap();

        assert_eq!(loaded.procedure_predicates, store.procedure_predicates);
    }

    #[test]
    fn routine_parameters_survive_bincode_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("parameters.bincode");
        let mut store = GraphStore::from_graph("roundtrip", CodeGraph::new());
        store.routine_parameters.insert(
            "proc:pkg_x.p".to_string(),
            vec![
                crate::parser::RoutineParameter {
                    name: "p_i_date".to_string(),
                    mode: None,
                    data_type: "varchar2".to_string(),
                    default_value: None,
                },
                crate::parser::RoutineParameter {
                    name: "p_o_cnt".to_string(),
                    mode: Some("OUT".to_string()),
                    data_type: "number".to_string(),
                    default_value: Some("0".to_string()),
                },
            ],
        );

        store.save_bincode(&path).unwrap();
        let loaded = GraphStore::load_bincode(&path).unwrap();

        assert_eq!(loaded.routine_parameters, store.routine_parameters);
    }

    /// A store written by the previous layout (version 7, before `ColumnAnalysis.read_tables`,
    /// issue #147) must be rejected by the version gate with the friendly message, not fail
    /// with a raw bincode deserialize error after passing the check.
    #[test]
    fn load_bincode_rejects_previous_layout_version() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("v7.bincode");
        // Simulate a store file written by the previous version: magic + version=7 header.
        // The version gate must reject it before any deserialization of the payload.
        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(&STORE_MAGIC);
        bytes.extend_from_slice(&7u32.to_le_bytes());
        bytes.extend_from_slice(&[0u8; 8]);
        std::fs::write(&path, &bytes).unwrap();

        let result = GraphStore::load_bincode(&path);
        assert!(result.is_err(), "previous-version cache must be rejected");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("store version mismatch"),
            "error should mention the version gate: {}",
            err_msg
        );
    }

    #[test]
    fn load_bincode_rejects_pre_issue_159_version() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("v8.bincode");
        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(&STORE_MAGIC);
        bytes.extend_from_slice(&8u32.to_le_bytes());
        bytes.extend_from_slice(&[0u8; 8]);
        std::fs::write(&path, &bytes).unwrap();

        let result = GraphStore::load_bincode(&path);
        assert!(result.is_err(), "pre-issue-159 cache must be rejected");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("store version mismatch"),
            "error should mention the version gate: {}",
            err_msg
        );
        assert!(
            !GraphStore::file_is_current(&path),
            "pre-issue-159 cache must be treated as stale"
        );
    }

    /// Issue #180: a stale-store error must be actionable on its own. The real
    /// report was `codeweb detail <proc>` on a v8 store printing only
    /// "unsupported cache version 8, expected 13" — no file, no directory, and a
    /// bare `codeweb analyze` that the user then ran from the wrong tree.
    #[test]
    fn stale_store_error_names_versions_path_and_repair_command() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("baseline");
        let store_dir = root.join(".codeweb");
        std::fs::create_dir_all(&store_dir).unwrap();
        let path = store_dir.join("store.bincode");
        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(&STORE_MAGIC);
        bytes.extend_from_slice(&8u32.to_le_bytes());
        bytes.extend_from_slice(&[0u8; 8]);
        std::fs::write(&path, &bytes).unwrap();

        let err_msg = GraphStore::load_bincode(&path).unwrap_err().to_string();

        assert!(
            err_msg.contains("store version mismatch"),
            "must keep the version-gate wording: {err_msg}"
        );
        assert!(
            err_msg.contains("version 8"),
            "must name the found version: {err_msg}"
        );
        assert!(
            err_msg.contains(&format!("expected {STORE_VERSION}")),
            "must name the expected version: {err_msg}"
        );
        assert!(
            err_msg.contains("codeweb analyze -p"),
            "must give a runnable repair command: {err_msg}"
        );
        let root_str = root.display().to_string();
        assert!(
            err_msg.contains(&root_str),
            "repair command must point at the project root ({root_str}): {err_msg}"
        );
        assert!(
            err_msg.contains("not migrated"),
            "must warn that the old store is not migrated automatically: {err_msg}"
        );
    }

    /// Issue #180: same requirement for the JSON store format — the JSON path
    /// used to print the bare version message as well.
    #[test]
    fn stale_json_store_error_names_versions_path_and_repair_command() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("baseline");
        let store_dir = root.join(".codeweb");
        std::fs::create_dir_all(&store_dir).unwrap();
        let path = store_dir.join("store.json");

        let mut store = GraphStore::from_graph("stale", CodeGraph::new());
        store.save_json(&path).unwrap();
        let mut json_val: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        json_val["version"] = serde_json::Value::from(8u64);
        std::fs::write(&path, serde_json::to_string(&json_val).unwrap()).unwrap();

        let err_msg = GraphStore::load_json(&path).unwrap_err().to_string();

        assert!(
            err_msg.contains("version 8"),
            "must name the found version: {err_msg}"
        );
        assert!(
            err_msg.contains(&format!("expected {STORE_VERSION}")),
            "must name the expected version: {err_msg}"
        );
        assert!(
            err_msg.contains("codeweb analyze -p"),
            "must give a runnable repair command: {err_msg}"
        );
        let root_str = root.display().to_string();
        assert!(
            err_msg.contains(&root_str),
            "repair command must point at the project root ({root_str}): {err_msg}"
        );
    }

    #[test]
    fn load_bincode_falls_back_for_legacy_headerless_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("legacy.bincode");
        // Simulate a pre-header (legacy) file: raw bincode payload, no magic prefix.
        let store = GraphStore::from_graph("legacy", CodeGraph::new());
        let raw = bincode::serialize(&store).unwrap();
        std::fs::write(&path, &raw).unwrap();

        let loaded = GraphStore::load_bincode(&path);
        assert!(
            loaded.is_ok(),
            "legacy headerless file must still load: {:?}",
            loaded.err()
        );
        assert_eq!(loaded.unwrap().project_name, "legacy");
    }

    #[test]
    fn load_bincode_rejects_wrong_magic_with_friendly_error() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("not_a_store.bincode");
        // 13+ bytes starting with something other than the magic.
        let mut bytes = b"NOPESTORE".to_vec();
        bytes.extend_from_slice(&STORE_VERSION.to_le_bytes());
        bytes.extend_from_slice(b"garbage payload that is not bincode");
        std::fs::write(&path, &bytes).unwrap();

        let result = GraphStore::load_bincode(&path);
        assert!(result.is_err(), "wrong magic must error");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("not a codeweb store") || err_msg.contains("bad magic"),
            "wrong-magic error should name the problem: {}",
            err_msg
        );
    }

    #[test]
    fn load_bincode_rejects_header_version_mismatch_with_friendly_error() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("wrong_ver.bincode");
        // Header with correct magic but a future version number, followed by junk payload.
        let mut bytes = b"CWEBSTORE".to_vec();
        let future_ver: u32 = 99;
        bytes.extend_from_slice(&future_ver.to_le_bytes());
        bytes.extend_from_slice(b"payload does not matter, version check fires first");
        std::fs::write(&path, &bytes).unwrap();

        let result = GraphStore::load_bincode(&path);
        assert!(result.is_err(), "version mismatch must error");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("store version mismatch"),
            "version-mismatch error should mention version: {}",
            err_msg
        );
        assert!(
            err_msg.contains("99"),
            "error should report the found version (99): {}",
            err_msg
        );
    }

    #[test]
    fn peek_version_returns_header_version() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("peek.bincode");
        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(&STORE_MAGIC);
        bytes.extend_from_slice(&STORE_VERSION.to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();

        assert_eq!(GraphStore::peek_version(&path), Some(STORE_VERSION));
        assert!(GraphStore::file_is_current(&path));
    }

    #[test]
    fn peek_version_none_for_legacy_headerless_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("legacy.bincode");
        let store = GraphStore::from_graph("legacy", CodeGraph::new());
        let raw = bincode::serialize(&store).unwrap();
        std::fs::write(&path, &raw).unwrap();

        assert_eq!(GraphStore::peek_version(&path), None);
        assert!(!GraphStore::file_is_current(&path));
    }

    #[test]
    fn peek_version_none_for_missing_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("missing.bincode");
        assert_eq!(GraphStore::peek_version(&path), None);
        assert!(!GraphStore::file_is_current(&path));
    }

    /// A store with an `Edge::AnchorsOn` edge (issue #158, `%TYPE`/`%ROWTYPE` schema
    /// anchors) must round-trip through bincode save/load with the variant fields and
    /// `EdgeCategory::Reference` intact.
    #[test]
    fn should_roundtrip_anchors_on_edge_through_bincode_store() {
        use crate::parser::{AnchorKind, AnchorSite};

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("anchors_on.bincode");

        let mut graph = CodeGraph::new();
        let file = std::sync::Arc::new(std::path::PathBuf::from("a.sql"));
        let loc = crate::graph::SourceLocation {
            file: file.clone(),
            line: 7,
        };

        let proc = crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("public".to_string()),
                package: None,
                name: "proc_purchase".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        };
        let table = crate::graph::Node::Table {
            schema: Some("public".to_string()),
            name: "par_sys_purchase".to_string(),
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
        };

        let proc_idx = graph.add_node(proc);
        let table_idx = graph.add_node(table);
        graph.add_edge(
            proc_idx,
            table_idx,
            crate::graph::Edge::AnchorsOn {
                kind: AnchorKind::PercentType,
                column: Some("purchase_days".to_string()),
                site: AnchorSite::Variable,
                location: loc.clone(),
            },
        );

        let mut store = GraphStore::from_graph("anchors-on-test", graph);
        store.save_bincode(&path).unwrap();
        let loaded = GraphStore::load_bincode(&path).expect("round-trip should succeed");

        assert_eq!(loaded.graph.node_count(), 2);
        assert_eq!(loaded.graph.edge_count(), 1);

        let edge = loaded
            .graph
            .edge_weights()
            .next()
            .expect("one edge must be present");
        assert_eq!(edge.category(), crate::graph::EdgeCategory::Reference);
        match edge {
            crate::graph::Edge::AnchorsOn {
                kind,
                column,
                site,
                location,
            } => {
                assert!(matches!(kind, AnchorKind::PercentType));
                assert_eq!(column.as_deref(), Some("purchase_days"));
                assert!(matches!(site, AnchorSite::Variable));
                assert_eq!(location.line, 7);
            }
            other => panic!("expected Edge::AnchorsOn, got {:?}", other),
        }
    }

    /// issue #158 code review: `dedup()`'s generic same-(src,dst,tag) collapse
    /// ("keep = group.remove(0)") must not apply to `AnchorsOn` edges wholesale —
    /// two params anchoring the *same* table on *different* columns
    /// (`p1 emp.id%TYPE`, `p2 emp.name%TYPE`) produce two distinct, both-correct
    /// `AnchorsOn` edges on the same (proc, table) pair. Only an exact
    /// `(kind, column, site)` duplicate should be removed.
    #[test]
    fn should_keep_distinct_anchor_edges_through_dedup() {
        use crate::parser::{AnchorKind, AnchorSite};

        let mut graph = CodeGraph::new();
        let loc = crate::graph::SourceLocation {
            file: std::sync::Arc::new(std::path::PathBuf::from("a.sql")),
            line: 1,
        };

        let proc_idx = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: None,
                package: None,
                name: "proc_emp".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let table_idx = graph.add_node(crate::graph::Node::Table {
            schema: None,
            name: "emp".to_string(),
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
        });

        // p1 emp.id%TYPE
        graph.add_edge(
            proc_idx,
            table_idx,
            crate::graph::Edge::AnchorsOn {
                kind: AnchorKind::PercentType,
                column: Some("id".to_string()),
                site: AnchorSite::Param,
                location: loc.clone(),
            },
        );
        // p2 emp.name%TYPE
        graph.add_edge(
            proc_idx,
            table_idx,
            crate::graph::Edge::AnchorsOn {
                kind: AnchorKind::PercentType,
                column: Some("name".to_string()),
                site: AnchorSite::Param,
                location: loc.clone(),
            },
        );
        // Exact duplicate of p1 — this one must be removed.
        graph.add_edge(
            proc_idx,
            table_idx,
            crate::graph::Edge::AnchorsOn {
                kind: AnchorKind::PercentType,
                column: Some("id".to_string()),
                site: AnchorSite::Param,
                location: loc.clone(),
            },
        );

        let mut store = GraphStore::from_graph("test", graph);
        assert_eq!(store.graph().edge_count(), 3);

        let report = store.dedup();
        assert_eq!(
            report.edges_removed, 1,
            "only the exact duplicate should be removed"
        );
        assert_eq!(store.graph().edge_count(), 2);

        let mut columns: Vec<Option<String>> = store
            .graph()
            .edge_weights()
            .map(|e| match e {
                crate::graph::Edge::AnchorsOn { column, .. } => column.clone(),
                other => panic!("expected Edge::AnchorsOn, got {:?}", other),
            })
            .collect();
        columns.sort();
        assert_eq!(
            columns,
            vec![Some("id".to_string()), Some("name".to_string())]
        );
    }

    /// issue #158 external review (Finding 3): the `(kind, column, site)` dedup key
    /// for `AnchorsOn` edges must fold `column` case-insensitively — openGauss folds
    /// unquoted identifiers to lowercase, so `emp.id%TYPE` and `emp.ID%TYPE` name the
    /// same column and must collapse to a single edge, not two.
    #[test]
    fn should_dedupe_anchor_edges_case_insensitively_by_column() {
        use crate::parser::{AnchorKind, AnchorSite};

        let mut graph = CodeGraph::new();
        let loc = crate::graph::SourceLocation {
            file: std::sync::Arc::new(std::path::PathBuf::from("a.sql")),
            line: 1,
        };

        let proc_idx = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: None,
                package: None,
                name: "proc_emp".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let table_idx = graph.add_node(crate::graph::Node::Table {
            schema: None,
            name: "emp".to_string(),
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
        });

        // v1 emp.id%TYPE
        graph.add_edge(
            proc_idx,
            table_idx,
            crate::graph::Edge::AnchorsOn {
                kind: AnchorKind::PercentType,
                column: Some("id".to_string()),
                site: AnchorSite::Variable,
                location: loc.clone(),
            },
        );
        // v2 emp.ID%TYPE — same column, different case; must dedup with v1.
        graph.add_edge(
            proc_idx,
            table_idx,
            crate::graph::Edge::AnchorsOn {
                kind: AnchorKind::PercentType,
                column: Some("ID".to_string()),
                site: AnchorSite::Variable,
                location: loc.clone(),
            },
        );

        let mut store = GraphStore::from_graph("test", graph);
        assert_eq!(store.graph().edge_count(), 2);

        let report = store.dedup();
        assert_eq!(
            report.edges_removed, 1,
            "case-only-differing column must be treated as the same anchor edge"
        );
        assert_eq!(store.graph().edge_count(), 1);
    }

    /// Mirrors `load_bincode_rejects_header_version_mismatch_with_friendly_error`: a
    /// store saved under the current `STORE_VERSION` whose on-disk header byte is then
    /// rewritten to `STORE_VERSION - 1` must be rejected by `load_bincode` with the
    /// friendly "store version mismatch" message, not a raw bincode error.
    #[test]
    fn should_reject_store_with_stale_version() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("stale.bincode");

        let mut store = GraphStore::from_graph("stale-version-test", CodeGraph::new());
        store.save_bincode(&path).unwrap();

        // Header layout (see save_bincode): 9-byte magic + 4-byte LE version at offset 9..13.
        let mut bytes = std::fs::read(&path).unwrap();
        assert!(bytes.len() >= 13, "file must have the magic+version header");
        let stale_ver = STORE_VERSION - 1;
        bytes[9..13].copy_from_slice(&stale_ver.to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();

        let result = GraphStore::load_bincode(&path);
        assert!(result.is_err(), "stale-version store must be rejected");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("store version mismatch"),
            "error should mention the version gate: {}",
            err_msg
        );
        assert!(
            err_msg.contains(&stale_ver.to_string()),
            "error should report the stale version ({}): {}",
            stale_ver,
            err_msg
        );
    }

    #[test]
    fn json_file_is_current_true_for_current_version_document() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("current.json");
        let mut store = GraphStore::from_graph("probe", CodeGraph::new());
        store.save_json(&path).unwrap();

        assert!(GraphStore::json_file_is_current(&path));
    }

    #[test]
    fn json_file_is_current_false_for_stale_version() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("v7.json");
        std::fs::write(&path, r#"{"version": 7, "project_name": "stale"}"#).unwrap();

        assert!(!GraphStore::json_file_is_current(&path));
    }

    #[test]
    fn json_file_is_current_false_for_corrupt_or_missing_file() {
        let dir = TempDir::new().unwrap();
        let corrupt = dir.path().join("corrupt.json");
        std::fs::write(&corrupt, "not json at all").unwrap();
        assert!(!GraphStore::json_file_is_current(&corrupt));

        let missing = dir.path().join("missing.json");
        assert!(!GraphStore::json_file_is_current(&missing));
    }

    #[test]
    fn type_tag_index_returns_correct_nodes() {
        let mut graph = CodeGraph::new();
        let file = std::sync::Arc::new(std::path::PathBuf::from("a.sql"));
        let loc = crate::graph::SourceLocation { file, line: 1 };

        for i in 0..3 {
            graph.add_node(crate::graph::Node::Procedure {
                id: crate::graph::RoutineId {
                    schema: Some("public".to_string()),
                    package: None,
                    name: format!("proc{}", i),
                    kind: crate::graph::RoutineKind::Procedure,
                },
                location: loc.clone(),
                partial: false,
                body_sql: crate::graph::BodySqlSlot::default(),
            });
        }
        for i in 0..2 {
            graph.add_node(crate::graph::Node::Table {
                schema: Some("public".to_string()),
                name: format!("table{}", i),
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
            });
        }
        graph.add_node(crate::graph::Node::Function {
            id: crate::graph::RoutineId {
                schema: Some("public".to_string()),
                package: None,
                name: "my_func".to_string(),
                kind: crate::graph::RoutineKind::Function,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });

        let store = GraphStore::from_graph("test", graph);
        assert_eq!(store.nodes_by_type("proc").len(), 3);
        assert_eq!(store.nodes_by_type("table*").len(), 2);
        assert_eq!(store.nodes_by_type("func").len(), 1);
        assert_eq!(store.nodes_by_type("view").len(), 0);
    }

    #[test]
    fn name_index_is_sorted_and_complete() {
        let mut graph = CodeGraph::new();
        let file = std::sync::Arc::new(std::path::PathBuf::from("a.sql"));
        let loc = crate::graph::SourceLocation { file, line: 1 };

        graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("public".to_string()),
                package: None,
                name: "zebra".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        graph.add_node(crate::graph::Node::Table {
            schema: Some("public".to_string()),
            name: "apple".to_string(),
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
        });
        graph.add_node(crate::graph::Node::Function {
            id: crate::graph::RoutineId {
                schema: Some("public".to_string()),
                package: None,
                name: "mango".to_string(),
                kind: crate::graph::RoutineKind::Function,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });

        let store = GraphStore::from_graph("test", graph);
        let name_index = store.name_index();
        assert_eq!(name_index.len(), 3);
        for i in 1..name_index.len() {
            assert!(
                name_index[i - 1].0 <= name_index[i].0,
                "name_index should be sorted"
            );
        }
    }

    #[test]
    fn schema_index_groups_by_schema() {
        let mut graph = CodeGraph::new();
        let file = std::sync::Arc::new(std::path::PathBuf::from("a.sql"));
        let loc = crate::graph::SourceLocation { file, line: 1 };

        graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("schema_a".to_string()),
                package: None,
                name: "p1".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        graph.add_node(crate::graph::Node::Table {
            schema: Some("schema_a".to_string()),
            name: "t1".to_string(),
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
        });
        graph.add_node(crate::graph::Node::Function {
            id: crate::graph::RoutineId {
                schema: Some("schema_b".to_string()),
                package: None,
                name: "f1".to_string(),
                kind: crate::graph::RoutineKind::Function,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        graph.add_node(crate::graph::Node::View {
            schema: Some("schema_b".to_string()),
            name: "v1".to_string(),
            explicit: false,
            system: false,
            location: None,
            columns: Box::new(vec![]),
            ddl_source: None,
        });
        graph.add_node(crate::graph::Node::Trigger {
            name: "trig1".to_string(),
            table: vec!["t1".to_string()],
            location: loc.clone(),
        });

        let store = GraphStore::from_graph("test", graph);
        let schema_index = store.schema_index();
        assert_eq!(schema_index.get("schema_a").map(|v| v.len()), Some(2));
        assert_eq!(schema_index.get("schema_b").map(|v| v.len()), Some(2));
        assert_eq!(schema_index.get("schema_c").map(|v| v.len()), None);
    }

    #[test]
    fn search_nodes_finds_exact_match() {
        let mut graph = CodeGraph::new();
        let file = std::sync::Arc::new(std::path::PathBuf::from("a.sql"));
        let loc = crate::graph::SourceLocation { file, line: 1 };

        graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("public".to_string()),
                package: None,
                name: "do_work".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        graph.add_node(crate::graph::Node::Table {
            schema: Some("public".to_string()),
            name: "orders".to_string(),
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
        });

        let store = GraphStore::from_graph("test", graph);
        let results = store.search_nodes("do_work");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].1, "proc:public.do_work");
    }

    #[test]
    fn search_nodes_finds_substring_match() {
        let mut graph = CodeGraph::new();
        let file = std::sync::Arc::new(std::path::PathBuf::from("a.sql"));
        let loc = crate::graph::SourceLocation { file, line: 1 };

        graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("public".to_string()),
                package: None,
                name: "calculate_total".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        graph.add_node(crate::graph::Node::Function {
            id: crate::graph::RoutineId {
                schema: Some("public".to_string()),
                package: None,
                name: "get_total_amount".to_string(),
                kind: crate::graph::RoutineKind::Function,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });

        let store = GraphStore::from_graph("test", graph);
        let results = store.search_nodes("total");
        assert_eq!(results.len(), 2);
        assert!(results[0].1.contains("total"));
    }

    #[test]
    fn search_nodes_returns_empty_for_no_match() {
        let mut graph = CodeGraph::new();
        let file = std::sync::Arc::new(std::path::PathBuf::from("a.sql"));
        let loc = crate::graph::SourceLocation { file, line: 1 };

        graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("public".to_string()),
                package: None,
                name: "do_work".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });

        let store = GraphStore::from_graph("test", graph);
        let results = store.search_nodes("nonexistent");
        assert!(results.is_empty());
    }

    #[test]
    fn search_nodes_prefers_higher_degree_on_same_rank() {
        let mut graph = CodeGraph::new();
        let file = std::sync::Arc::new(std::path::PathBuf::from("a.sql"));
        let loc = crate::graph::SourceLocation {
            file: file.clone(),
            line: 1,
        };

        let func_a = graph.add_node(crate::graph::Node::Function {
            id: crate::graph::RoutineId {
                schema: Some("public".to_string()),
                package: None,
                name: "do_work".to_string(),
                kind: crate::graph::RoutineKind::Function,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let proc_a = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("public".to_string()),
                package: None,
                name: "do_work".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let proc_b = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("public".to_string()),
                package: None,
                name: "other".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        // Give proc_a a call edge → more connections → should rank higher
        graph.add_edge(
            proc_a,
            proc_b,
            crate::graph::Edge::DirectCall {
                scope: crate::graph::CallScope::CrossPackage,
                location: loc,
            },
        );

        let store = GraphStore::from_graph("test", graph);
        let results = store.search_nodes("do_work");

        assert_eq!(results.len(), 2, "both func and proc match");
        // proc with more connections should come first
        assert!(
            results[0].1.starts_with("proc:"),
            "higher-degree node (proc) should be first, got: {}",
            results[0].1
        );
    }

    #[test]
    fn edge_category_index_groups_correctly() {
        let mut graph = CodeGraph::new();
        let file = std::sync::Arc::new(std::path::PathBuf::from("a.sql"));
        let loc = crate::graph::SourceLocation { file, line: 1 };

        let proc_a = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("public".to_string()),
                package: None,
                name: "proc_a".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let proc_b = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("public".to_string()),
                package: None,
                name: "proc_b".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let table = graph.add_node(crate::graph::Node::Table {
            schema: Some("public".to_string()),
            name: "orders".to_string(),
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
        });

        graph.add_edge(
            proc_a,
            proc_b,
            crate::graph::Edge::DirectCall {
                scope: crate::graph::CallScope::External,
                location: loc.clone(),
            },
        );
        graph.add_edge(
            proc_a,
            table,
            crate::graph::Edge::TableAccess {
                flow_kind: crate::graph::DataFlowKind::DmlAccess,
                modes: crate::graph::AccessMode::Read,
                write_kinds: std::collections::HashSet::new(),
                location: loc.clone(),
                column_analysis: crate::graph::ColumnDataSlot::Empty,
            },
        );
        graph.add_edge(
            proc_a,
            table,
            crate::graph::Edge::TriggersRoutine {
                location: loc.clone(),
            },
        );

        let store = GraphStore::from_graph("test", graph);

        let call_edges = store.edges_by_category("call");
        assert_eq!(call_edges.len(), 1);
        assert!(matches!(
            store.graph()[call_edges[0]],
            crate::graph::Edge::DirectCall { .. }
        ));

        let dataflow_edges = store.edges_by_category("dataflow");
        assert_eq!(dataflow_edges.len(), 1);
        assert!(matches!(
            store.graph()[dataflow_edges[0]],
            crate::graph::Edge::TableAccess { .. }
        ));

        let reference_edges = store.edges_by_category("reference");
        assert_eq!(reference_edges.len(), 1);
        assert!(matches!(
            store.graph()[reference_edges[0]],
            crate::graph::Edge::TriggersRoutine { .. }
        ));

        let composition_edges = store.edges_by_category("composition");
        assert!(composition_edges.is_empty());
    }

    #[test]
    fn dead_routines_finds_unreferenced_procs() {
        let mut graph = CodeGraph::new();
        let file = std::sync::Arc::new(std::path::PathBuf::from("a.sql"));
        let called = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: None,
                package: None,
                name: "called".into(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: crate::graph::SourceLocation {
                file: file.clone(),
                line: 1,
            },
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let orphan = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: None,
                package: None,
                name: "orphan".into(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: crate::graph::SourceLocation {
                file: file.clone(),
                line: 2,
            },
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let caller = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: None,
                package: None,
                name: "caller".into(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: crate::graph::SourceLocation {
                file: file.clone(),
                line: 3,
            },
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        graph.add_edge(
            caller,
            called,
            crate::graph::Edge::DirectCall {
                scope: crate::graph::CallScope::IntraPackage,
                location: crate::graph::SourceLocation {
                    file: file.clone(),
                    line: 3,
                },
            },
        );

        let store = GraphStore::from_graph("test", graph);
        let dead = store.dead_routines();
        assert!(dead.contains(&orphan));
        assert!(!dead.contains(&called));
        assert!(
            !dead.contains(&caller),
            "caller has no incoming edges but it calls something"
        );
    }

    #[test]
    fn find_cycles_detects_mutual_calls() {
        let mut graph = CodeGraph::new();
        let file = std::sync::Arc::new(std::path::PathBuf::from("a.sql"));
        let a = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: None,
                package: None,
                name: "a".into(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: crate::graph::SourceLocation {
                file: file.clone(),
                line: 1,
            },
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let b = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: None,
                package: None,
                name: "b".into(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: crate::graph::SourceLocation {
                file: file.clone(),
                line: 2,
            },
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        graph.add_edge(
            a,
            b,
            crate::graph::Edge::DirectCall {
                scope: crate::graph::CallScope::IntraPackage,
                location: crate::graph::SourceLocation {
                    file: file.clone(),
                    line: 1,
                },
            },
        );
        graph.add_edge(
            b,
            a,
            crate::graph::Edge::DirectCall {
                scope: crate::graph::CallScope::IntraPackage,
                location: crate::graph::SourceLocation {
                    file: file.clone(),
                    line: 2,
                },
            },
        );

        let store = GraphStore::from_graph("test", graph);
        let cycles = store.find_cycles();
        assert_eq!(cycles.len(), 1);
        assert_eq!(cycles[0].len(), 2);
    }

    #[test]
    fn impact_traces_backward() {
        let mut graph = CodeGraph::new();
        let file = std::sync::Arc::new(std::path::PathBuf::from("a.sql"));
        let target = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: None,
                package: None,
                name: "target".into(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: crate::graph::SourceLocation {
                file: file.clone(),
                line: 1,
            },
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let caller = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: None,
                package: None,
                name: "caller".into(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: crate::graph::SourceLocation {
                file: file.clone(),
                line: 2,
            },
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let grandcaller = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: None,
                package: None,
                name: "grandcaller".into(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: crate::graph::SourceLocation {
                file: file.clone(),
                line: 3,
            },
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        graph.add_edge(
            caller,
            target,
            crate::graph::Edge::DirectCall {
                scope: crate::graph::CallScope::IntraPackage,
                location: crate::graph::SourceLocation {
                    file: file.clone(),
                    line: 2,
                },
            },
        );
        graph.add_edge(
            grandcaller,
            caller,
            crate::graph::Edge::DirectCall {
                scope: crate::graph::CallScope::IntraPackage,
                location: crate::graph::SourceLocation {
                    file: file.clone(),
                    line: 3,
                },
            },
        );

        let store = GraphStore::from_graph("test", graph);
        let impacted = store.impact(target, None);
        assert_eq!(impacted.len(), 2);
        assert!(impacted.contains(&caller));
        assert!(impacted.contains(&grandcaller));
    }

    fn make_proc(schema: Option<&str>, package: Option<&str>, name: &str) -> crate::graph::Node {
        crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: schema.map(String::from),
                package: package.map(String::from),
                name: name.to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: crate::graph::SourceLocation {
                file: std::sync::Arc::new(std::path::PathBuf::from("test.sql")),
                line: 1,
            },
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        }
    }

    fn param(name: &str) -> crate::parser::RoutineParameter {
        crate::parser::RoutineParameter {
            name: name.to_string(),
            mode: None,
            data_type: "number".to_string(),
            default_value: None,
        }
    }

    #[test]
    fn merge_relaxed_match_schema_vs_no_schema() {
        // Store A: SQL analysis produces procedures WITH schema
        let mut graph_a = CodeGraph::new();
        let p1 = graph_a.add_node(make_proc(
            Some("BIGFUND"),
            Some("PKG_IMPORT_EXCEL"),
            "PROC_IMPORT_EXCEL",
        ));
        let p2 = graph_a.add_node(make_proc(
            Some("BIGFUND"),
            Some("PKG_SQS_CASH_MANAGE"),
            "PROC_UPDATE_TRAN_STATUS",
        ));
        graph_a.add_edge(
            p1,
            p2,
            crate::graph::Edge::DirectCall {
                scope: crate::graph::CallScope::CrossPackage,
                location: crate::graph::SourceLocation {
                    file: std::sync::Arc::new(std::path::PathBuf::from("a.sql")),
                    line: 10,
                },
            },
        );
        let store_a = GraphStore::from_graph("sql-analysis", graph_a);

        // Store B: CGEF import produces procedures WITHOUT schema
        let mut graph_b = CodeGraph::new();
        let p3 = graph_b.add_node(make_proc(
            None,
            Some("pkg_import_excel"),
            "proc_import_excel",
        ));
        let table = graph_b.add_node(crate::graph::Node::Table {
            schema: Some("public".to_string()),
            name: "t_orders".to_string(),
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
        });
        graph_b.add_edge(
            p3,
            table,
            crate::graph::Edge::TableAccess {
                flow_kind: crate::graph::DataFlowKind::DmlAccess,
                modes: crate::graph::AccessMode::Write,
                write_kinds: std::collections::HashSet::new(),
                location: crate::graph::SourceLocation {
                    file: std::sync::Arc::new(std::path::PathBuf::from("lineage/excel")),
                    line: 0,
                },
                column_analysis: crate::graph::ColumnDataSlot::Empty,
            },
        );
        let store_b = GraphStore::from_graph("cgef-import", graph_b);

        let merged = GraphStore::merge(vec![store_a, store_b], "combined");

        // PROC_IMPORT_EXCEL should have been merged into one node (schema-relaxed match)
        assert_eq!(
            merged.graph().node_count(),
            3,
            "expected 3 nodes (2 procs + 1 table), got {}",
            merged.graph().node_count()
        );
        assert_eq!(
            merged.graph().edge_count(),
            2,
            "expected 2 edges (call + table_access), got {}",
            merged.graph().edge_count()
        );

        // Verify the table access edge points from the merged procedure to the table
        let proc_nodes: Vec<_> = merged
            .graph()
            .node_indices()
            .filter(|i| matches!(merged.graph()[*i], crate::graph::Node::Procedure { .. }))
            .collect();
        let import_excel_nodes: Vec<_> = proc_nodes
            .iter()
            .filter(|&&i| {
                let key = crate::graph::key::NodeKey::from_node(&merged.graph()[i]);
                key.to_string().contains("import_excel")
            })
            .collect();
        assert_eq!(
            import_excel_nodes.len(),
            1,
            "PROC_IMPORT_EXCEL should be a single merged node"
        );
    }

    #[test]
    fn merge_case_insensitive_procedure_keys() {
        let mut graph_a = CodeGraph::new();
        graph_a.add_node(make_proc(Some("BIGFUND"), Some("PKG_FOO"), "DO_WORK"));
        let store_a = GraphStore::from_graph("a", graph_a);

        let mut graph_b = CodeGraph::new();
        graph_b.add_node(make_proc(Some("bigfund"), Some("pkg_foo"), "do_work"));
        let store_b = GraphStore::from_graph("b", graph_b);

        let merged = GraphStore::merge(vec![store_a, store_b], "combined");
        assert_eq!(
            merged.graph().node_count(),
            1,
            "same procedure with different case should deduplicate to 1 node"
        );
    }

    /// Merging stores that declare the same routine with *different* signatures
    /// must keep the first store's declaration whole. Appending parameter by
    /// parameter would synthesize a signature no declaration has, while the
    /// surviving body is the first store's.
    #[test]
    fn merge_keeps_the_first_routine_signature_whole() {
        let key = NodeKey::Procedure {
            schema: Some("public".to_string()),
            package: None,
            name: "p".to_string(),
        }
        .to_string();

        let mut graph_a = CodeGraph::new();
        graph_a.add_node(make_proc(Some("public"), None, "p"));
        let mut store_a = GraphStore::from_graph("a", graph_a);
        store_a.set_routine_parameters(HashMap::from([(key.clone(), vec![param("p_i_date")])]));

        let mut graph_b = CodeGraph::new();
        graph_b.add_node(make_proc(Some("public"), None, "p"));
        let mut store_b = GraphStore::from_graph("b", graph_b);
        store_b.set_routine_parameters(HashMap::from([(
            key.clone(),
            vec![param("p_i_date"), param("p_i_bs")],
        )]));

        let merged = GraphStore::merge(vec![store_a, store_b], "combined");
        let params = merged
            .routine_parameters
            .get(&key)
            .expect("signature present");
        assert_eq!(
            params.len(),
            1,
            "the first declaration must be kept whole, not appended to: {params:?}"
        );
        assert_eq!(params[0].name, "p_i_date");
    }

    /// A store that contributes the surviving node but declares no parameters (an
    /// imported or partially-parsed routine) must not inherit a later store's
    /// signature: the node's body and its signature have to come from the same
    /// declaration.
    #[test]
    fn merge_does_not_backfill_a_signature_from_a_later_store() {
        let key = NodeKey::Procedure {
            schema: Some("public".to_string()),
            package: None,
            name: "p".to_string(),
        }
        .to_string();

        let mut graph_a = CodeGraph::new();
        graph_a.add_node(make_proc(Some("public"), None, "p"));
        let store_a = GraphStore::from_graph("a", graph_a);

        let mut graph_b = CodeGraph::new();
        graph_b.add_node(make_proc(Some("public"), None, "p"));
        let mut store_b = GraphStore::from_graph("b", graph_b);
        store_b.set_routine_parameters(HashMap::from([(key.clone(), vec![param("p_i_date")])]));

        let merged = GraphStore::merge(vec![store_a, store_b], "combined");
        assert!(
            !merged.routine_parameters.contains_key(&key),
            "the winning node's store has no signature, so none may be invented: {:?}",
            merged.routine_parameters
        );
    }

    /// An empty parameter list is still a declaration: a later store's non-empty
    /// list must not replace it.
    #[test]
    fn merge_keeps_an_empty_declaration() {
        let key = NodeKey::Procedure {
            schema: Some("public".to_string()),
            package: None,
            name: "p".to_string(),
        }
        .to_string();

        let mut graph_a = CodeGraph::new();
        graph_a.add_node(make_proc(Some("public"), None, "p"));
        let mut store_a = GraphStore::from_graph("a", graph_a);
        store_a.set_routine_parameters(HashMap::from([(key.clone(), Vec::new())]));

        let mut graph_b = CodeGraph::new();
        graph_b.add_node(make_proc(Some("public"), None, "p"));
        let mut store_b = GraphStore::from_graph("b", graph_b);
        store_b.set_routine_parameters(HashMap::from([(key.clone(), vec![param("p_i_date")])]));

        let merged = GraphStore::merge(vec![store_a, store_b], "combined");
        assert_eq!(
            merged.routine_parameters.get(&key),
            Some(&Vec::new()),
            "an empty declaration must survive, got {:?}",
            merged.routine_parameters
        );
    }

    #[test]
    fn merge_no_schema_matches_schema_qualified() {
        let mut graph_a = CodeGraph::new();
        graph_a.add_node(make_proc(
            Some("bigfund"),
            Some("pkg_import_excel"),
            "proc_import_excel",
        ));
        let store_a = GraphStore::from_graph("a", graph_a);

        let mut graph_b = CodeGraph::new();
        graph_b.add_node(make_proc(
            None,
            Some("pkg_import_excel"),
            "proc_import_excel",
        ));
        let store_b = GraphStore::from_graph("b", graph_b);

        let merged = GraphStore::merge(vec![store_a, store_b], "combined");
        assert_eq!(
            merged.graph().node_count(),
            1,
            "no-schema procedure should match schema-qualified via relaxed key"
        );
    }

    #[test]
    fn merge_different_procedures_stay_separate() {
        let mut graph_a = CodeGraph::new();
        graph_a.add_node(make_proc(Some("bigfund"), Some("pkg_foo"), "proc_a"));
        let store_a = GraphStore::from_graph("a", graph_a);

        let mut graph_b = CodeGraph::new();
        graph_b.add_node(make_proc(None, Some("pkg_bar"), "proc_b"));
        let store_b = GraphStore::from_graph("b", graph_b);

        let merged = GraphStore::merge(vec![store_a, store_b], "combined");
        assert_eq!(
            merged.graph().node_count(),
            2,
            "different procedures should remain separate"
        );
    }

    /// Issue #158: `merge`'s edge dedup key is `(src, dst, edge_type_tag)`
    /// only — parallel to the generic same-(src,dst,tag) collapse that
    /// `dedup()` was fixed to exclude `AnchorsOn` from
    /// (`should_keep_distinct_anchor_edges_through_dedup`). Two params
    /// anchoring the *same* table on *different* columns (`p1 emp.id%TYPE`,
    /// `p2 emp.name%TYPE`) must survive a `merge` the same way they survive
    /// a `dedup` — only an exact `(kind, column, site)` duplicate collapses.
    #[test]
    fn should_keep_distinct_anchor_edges_through_merge() {
        use crate::parser::{AnchorKind, AnchorSite};

        let loc = crate::graph::SourceLocation {
            file: std::sync::Arc::new(std::path::PathBuf::from("a.sql")),
            line: 1,
        };

        let mut graph_a = CodeGraph::new();
        let proc_idx = graph_a.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: None,
                package: None,
                name: "proc_emp".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let table_idx = graph_a.add_node(crate::graph::Node::Table {
            schema: None,
            name: "emp".to_string(),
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
        });
        // p1 emp.id%TYPE
        graph_a.add_edge(
            proc_idx,
            table_idx,
            crate::graph::Edge::AnchorsOn {
                kind: AnchorKind::PercentType,
                column: Some("id".to_string()),
                site: AnchorSite::Param,
                location: loc.clone(),
            },
        );
        // p2 emp.name%TYPE
        graph_a.add_edge(
            proc_idx,
            table_idx,
            crate::graph::Edge::AnchorsOn {
                kind: AnchorKind::PercentType,
                column: Some("name".to_string()),
                site: AnchorSite::Param,
                location: loc.clone(),
            },
        );
        let store_a = GraphStore::from_graph("a", graph_a);

        // An unrelated second store — merge must still produce both distinct
        // anchor edges from store_a untouched.
        let mut graph_b = CodeGraph::new();
        graph_b.add_node(make_proc(None, Some("pkg_other"), "proc_unrelated"));
        let store_b = GraphStore::from_graph("b", graph_b);

        let merged = GraphStore::merge(vec![store_a, store_b], "combined");

        let anchor_edges: Vec<_> = merged
            .graph()
            .edge_weights()
            .filter(|e| matches!(e, crate::graph::Edge::AnchorsOn { .. }))
            .collect();
        assert_eq!(
            anchor_edges.len(),
            2,
            "expected 2 distinct AnchorsOn edges (id, name) to survive merge, got {:?}",
            anchor_edges
        );
        let mut columns: Vec<Option<String>> = anchor_edges
            .iter()
            .map(|e| match e {
                crate::graph::Edge::AnchorsOn { column, .. } => column.clone(),
                other => panic!("expected Edge::AnchorsOn, got {:?}", other),
            })
            .collect();
        columns.sort();
        assert_eq!(
            columns,
            vec![Some("id".to_string()), Some("name".to_string())]
        );
    }

    /// Regression guard (#158): a whole-merge generic `(src, dst, tag)` key
    /// would drop the second store's `TableAccess` edge for a given (proc,
    /// table) pair before `merge_duplicate_table_access_edges` can union
    /// its `AccessMode`/`write_kinds` against the first store's edge — a
    /// global tag-only key silently drops the second store's edge before
    /// it ever reaches the union step, so `Write` from store_b is lost and
    /// only `Read` from store_a survives. Per-store keys plus the
    /// dedicated `AnchorsOn` merge key above keep both behaviors.
    #[test]
    fn should_union_table_access_modes_across_stores_on_merge() {
        let loc = crate::graph::SourceLocation {
            file: std::sync::Arc::new(std::path::PathBuf::from("a.sql")),
            line: 1,
        };

        let mut graph_a = CodeGraph::new();
        let proc_a = graph_a.add_node(make_proc(None, Some("pkg_x"), "proc_a"));
        let table_a = graph_a.add_node(crate::graph::Node::Table {
            schema: None,
            name: "t_orders".to_string(),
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
        });
        graph_a.add_edge(
            proc_a,
            table_a,
            crate::graph::Edge::TableAccess {
                flow_kind: crate::graph::DataFlowKind::DmlAccess,
                modes: crate::graph::AccessMode::Read,
                write_kinds: std::collections::HashSet::new(),
                location: loc.clone(),
                column_analysis: crate::graph::ColumnDataSlot::Empty,
            },
        );
        let store_a = GraphStore::from_graph("a", graph_a);

        let mut graph_b = CodeGraph::new();
        let proc_b = graph_b.add_node(make_proc(None, Some("pkg_x"), "proc_a"));
        let table_b = graph_b.add_node(crate::graph::Node::Table {
            schema: None,
            name: "t_orders".to_string(),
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
        });
        graph_b.add_edge(
            proc_b,
            table_b,
            crate::graph::Edge::TableAccess {
                flow_kind: crate::graph::DataFlowKind::DmlAccess,
                modes: crate::graph::AccessMode::Write,
                write_kinds: std::collections::HashSet::new(),
                location: loc.clone(),
                column_analysis: crate::graph::ColumnDataSlot::Empty,
            },
        );
        let store_b = GraphStore::from_graph("b", graph_b);

        let merged = GraphStore::merge(vec![store_a, store_b], "combined");

        let access_edges: Vec<_> = merged
            .graph()
            .edge_weights()
            .filter(|e| matches!(e, crate::graph::Edge::TableAccess { .. }))
            .collect();
        assert_eq!(
            access_edges.len(),
            1,
            "proc_a->t_orders from both stores must resolve to the same merged \
             node pair and collapse to a single TableAccess edge, got {:?}",
            access_edges
        );
        match access_edges[0] {
            crate::graph::Edge::TableAccess { modes, .. } => {
                assert!(
                    modes.contains(crate::graph::AccessMode::Read),
                    "Read from store_a must survive, got {:?}",
                    modes
                );
                assert!(
                    modes.contains(crate::graph::AccessMode::Write),
                    "Write from store_b must not be silently dropped, got {:?}",
                    modes
                );
            }
            other => panic!("expected Edge::TableAccess, got {:?}", other),
        }
    }

    /// Locks the `seen_anchor_keys` cross-store property (the flip side of
    /// `should_keep_distinct_anchor_edges_through_merge`, which checks
    /// *different*-column anchors survive): two stores each carrying the
    /// exact same `AnchorsOn` edge (same kind/column/site) on the same
    /// (proc, table) pair must collapse to exactly one edge after `merge`,
    /// not two.
    #[test]
    fn should_dedupe_identical_anchor_edge_across_stores() {
        use crate::parser::{AnchorKind, AnchorSite};

        let loc = crate::graph::SourceLocation {
            file: std::sync::Arc::new(std::path::PathBuf::from("a.sql")),
            line: 1,
        };

        let mut graph_a = CodeGraph::new();
        let proc_a = graph_a.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: None,
                package: None,
                name: "proc_emp".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let table_a = graph_a.add_node(crate::graph::Node::Table {
            schema: None,
            name: "emp".to_string(),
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
        });
        graph_a.add_edge(
            proc_a,
            table_a,
            crate::graph::Edge::AnchorsOn {
                kind: AnchorKind::PercentType,
                column: Some("id".to_string()),
                site: AnchorSite::Param,
                location: loc.clone(),
            },
        );
        let store_a = GraphStore::from_graph("a", graph_a);

        // store_b: identical proc/table node keys and the identical
        // AnchorsOn edge — after node-key merge this resolves to the same
        // (proc, table) pair as store_a's.
        let mut graph_b = CodeGraph::new();
        let proc_b = graph_b.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: None,
                package: None,
                name: "proc_emp".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let table_b = graph_b.add_node(crate::graph::Node::Table {
            schema: None,
            name: "emp".to_string(),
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
        });
        graph_b.add_edge(
            proc_b,
            table_b,
            crate::graph::Edge::AnchorsOn {
                kind: AnchorKind::PercentType,
                column: Some("id".to_string()),
                site: AnchorSite::Param,
                location: loc.clone(),
            },
        );
        let store_b = GraphStore::from_graph("b", graph_b);

        let merged = GraphStore::merge(vec![store_a, store_b], "combined");

        let anchor_edges: Vec<_> = merged
            .graph()
            .edge_weights()
            .filter(|e| matches!(e, crate::graph::Edge::AnchorsOn { .. }))
            .collect();
        assert_eq!(
            anchor_edges.len(),
            1,
            "identical AnchorsOn edges from two stores on the same (proc, table) \
             pair must collapse to exactly 1 edge, got {:?}",
            anchor_edges
        );
    }

    /// Issue #175: the cross-store path (`codeweb merge`) batches its
    /// `table_access` removals through the same helper, so it is exposed to the
    /// same swap-remove hazard. A single duplicated `(proc, table)` pair cannot
    /// expose it (one removal is always safe); with several pairs an arbitrary
    /// removal order almost never comes out perfectly descending, so this fails
    /// reliably before the fix and is deterministic after it.
    #[test]
    fn merge_leaves_no_duplicate_table_access_across_stores() {
        let loc = crate::graph::SourceLocation {
            file: std::sync::Arc::new(std::path::PathBuf::from("a.sql")),
            line: 1,
        };

        let build = |name: &str, modes: crate::graph::AccessMode| {
            let mut graph = CodeGraph::new();
            let proc_idx = graph.add_node(make_proc(None, Some("pkg_x"), "proc_a"));
            for i in 0..8 {
                let table = graph.add_node(crate::graph::Node::Table {
                    schema: None,
                    name: format!("t_{i}"),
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
                });
                graph.add_edge(
                    proc_idx,
                    table,
                    crate::graph::Edge::TableAccess {
                        flow_kind: crate::graph::DataFlowKind::DmlAccess,
                        modes,
                        write_kinds: std::collections::HashSet::new(),
                        location: loc.clone(),
                        column_analysis: crate::graph::ColumnDataSlot::Empty,
                    },
                );
            }
            GraphStore::from_graph(name, graph)
        };

        let merged = GraphStore::merge(
            vec![
                build("a", crate::graph::AccessMode::Read),
                build("b", crate::graph::AccessMode::Write),
            ],
            "combined",
        );

        let mut seen: std::collections::HashSet<(NodeIndex, NodeIndex)> =
            std::collections::HashSet::new();
        for edge_idx in merged.graph().edge_indices() {
            let crate::graph::Edge::TableAccess { modes, .. } = &merged.graph()[edge_idx] else {
                continue;
            };
            let (src, dst) = merged.graph().edge_endpoints(edge_idx).unwrap();
            assert!(
                seen.insert((src, dst)),
                "duplicate TableAccess edge {src:?}->{dst:?} survived the merge"
            );
            assert!(
                modes.contains(crate::graph::AccessMode::Read)
                    && modes.contains(crate::graph::AccessMode::Write),
                "both stores' access modes must be unioned onto the surviving edge, got {modes:?}"
            );
        }
        assert_eq!(
            seen.len(),
            8,
            "each of the 8 proc->table pairs must collapse to exactly 1 edge, got {}",
            seen.len()
        );
    }

    #[test]
    fn merge_populates_node_summaries() {
        let file = std::sync::Arc::new(std::path::PathBuf::from("a.sql"));
        let loc = crate::graph::SourceLocation { file, line: 1 };

        let mut graph_a = CodeGraph::new();
        let proc_a = graph_a.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("s1".into()),
                package: None,
                name: "proc_a".into(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let table = graph_a.add_node(crate::graph::Node::Table {
            schema: Some("public".into()),
            name: "orders".into(),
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
        });
        graph_a.add_edge(
            proc_a,
            table,
            crate::graph::Edge::TableAccess {
                flow_kind: crate::graph::DataFlowKind::DmlAccess,
                modes: crate::graph::AccessMode::Read,
                write_kinds: std::collections::HashSet::new(),
                location: loc.clone(),
                column_analysis: crate::graph::ColumnDataSlot::Empty,
            },
        );
        let store_a = GraphStore::from_graph("a", graph_a);

        let mut graph_b = CodeGraph::new();
        graph_b.add_node(crate::graph::Node::Function {
            id: crate::graph::RoutineId {
                schema: Some("s2".into()),
                package: None,
                name: "func_b".into(),
                kind: crate::graph::RoutineKind::Function,
            },
            location: loc,
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let store_b = GraphStore::from_graph("b", graph_b);

        let merged = GraphStore::merge(vec![store_a, store_b], "combined");

        assert_eq!(merged.graph().node_count(), 3);

        let summaries = merged.node_summaries();
        assert_eq!(summaries.len(), 3, "merge must rebuild node_summaries");

        let proc_summary = summaries.iter().find(|s| s.key.contains("proc_a")).unwrap();
        assert_eq!(proc_summary.type_tag, "proc");
        assert_eq!(proc_summary.out_degree, 1);
        assert_eq!(proc_summary.in_degree, 0);

        let table_summary = summaries.iter().find(|s| s.key.contains("orders")).unwrap();
        assert_eq!(table_summary.type_tag, "table*");
        assert_eq!(table_summary.in_degree, 1);
        assert_eq!(table_summary.out_degree, 0);

        let func_summary = summaries.iter().find(|s| s.key.contains("func_b")).unwrap();
        assert_eq!(func_summary.type_tag, "func");
        assert_eq!(func_summary.in_degree, 0);
        assert_eq!(func_summary.out_degree, 0);

        let stats = merged.stats();
        assert_eq!(stats.procedures, 1);
        assert_eq!(stats.functions, 1);
        assert_eq!(stats.tables, 1);
    }

    #[test]
    fn ensure_consistency_rebuilds_stale_indexes() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_proc(Some("public"), None, "do_work"));
        graph.add_node(make_proc(Some("public"), None, "other"));
        let mut store = GraphStore::from_graph("test", graph);

        assert_eq!(store.node_summaries().len(), 2);
        assert_eq!(store.name_index().len(), 2);

        store.node_summaries.clear();
        store.name_index.clear();
        store.type_tag_index.clear();
        assert!(store.node_summaries().is_empty());

        store.ensure_consistency();

        assert_eq!(store.node_summaries().len(), 2, "node_summaries rebuilt");
        assert_eq!(store.name_index().len(), 2, "name_index rebuilt");
        assert_eq!(store.type_tag_index.get("proc").map(|v| v.len()), Some(2),);
    }

    #[test]
    fn ensure_consistency_noop_when_consistent() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_proc(Some("public"), None, "do_work"));
        let mut store = GraphStore::from_graph("test", graph);

        let summaries_before = store.node_summaries().len();
        store.ensure_consistency();
        assert_eq!(store.node_summaries().len(), summaries_before);
    }

    #[test]
    fn should_not_flag_index_rebuild_for_legitimate_duplicate_node_keys() {
        // Two anonymous `CREATE INDEX` on the same table fold to the same
        // NodeKey (`idx:<table>`), so `node_key_index.len() < graph.node_count()`
        // is a healthy invariant, not a staleness signal. ensure_consistency
        // must not mis-fire a rebuild on such a store (issue #202 PR #204 P1):
        // a spurious rebuild drops iBatis dynamic variant fingerprints injected
        // by `enrich_fingerprint_index_with_variants`.
        use crate::graph::SourceLocation;
        use std::sync::Arc;

        let loc = SourceLocation {
            file: Arc::new(std::path::PathBuf::from("dup.sql")),
            line: 1,
        };
        let anon_index = |cols: Vec<String>| Node::Index {
            name: None,
            table_schema: Some("public".into()),
            table_name: "dup_tbl".into(),
            unique: false,
            global: false,
            index_method: None,
            columns: cols,
            tablespace: None,
            where_clause: None,
            constraint: None,
            location: loc.clone(),
        };
        let mut graph = CodeGraph::new();
        graph.add_node(anon_index(vec!["col_a".into()]));
        graph.add_node(anon_index(vec!["col_b".into()]));
        let mut store = GraphStore::from_graph("test", graph);
        assert!(
            store.node_key_index.len() < store.graph.node_count(),
            "fixture must exercise NodeKey collapse: keys={} nodes={}",
            store.node_key_index.len(),
            store.graph.node_count(),
        );
        assert!(
            !store.needs_index_rebuild(),
            "healthy store with duplicate NodeKeys must not flag ensure_consistency rebuild"
        );

        // Round-trip through save/load and re-check: same conclusion.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.bincode");
        store.save_bincode(&path).unwrap();
        let mut reloaded = GraphStore::load_bincode(&path).unwrap();
        assert!(
            !reloaded.needs_index_rebuild(),
            "duplicate-NodeKey store must still be considered consistent after bincode roundtrip"
        );
        reloaded.ensure_consistency();
        assert!(
            !reloaded.needs_index_rebuild(),
            "ensure_consistency must leave a healthy duplicate-NodeKey store untouched"
        );
    }

    #[test]
    fn sql_text_matches_multiline() {
        let sql = "DELETE FROM bigfund.dat_batch_task_aspect_log\n        WHERE data_date < TO_CHAR(TRUNC(SYSDATE) - 15, 'YYYYMMDD')";
        let query = "delete from bigfund.dat_batch_task_aspect_log where data_date";
        assert!(
            sql_text_matches(sql, query),
            "should match across line break"
        );
    }

    #[test]
    fn sql_text_matches_multiline_with_wildcard() {
        let sql = "SELECT *\nFROM   my_table\nWHERE  id = ?";
        let query = "select * from my_table where id = ?";
        assert!(
            sql_text_matches(sql, query),
            "should match with normalized whitespace"
        );
    }

    #[test]
    fn sql_text_matches_tabs_and_spaces() {
        let sql = "SELECT\t*\tFROM\tmy_table  WHERE\tx = 1";
        let query = "select * from my_table where x = 1";
        assert!(
            sql_text_matches(sql, query),
            "should normalize tabs and multiple spaces"
        );
    }

    #[test]
    fn sql_text_matches_no_false_positive() {
        let sql = "SELECT FROM_TABLE FROM my_table";
        let query = "from table from my";
        assert!(
            !sql_text_matches(sql, query),
            "should not match unrelated fragments"
        );
    }

    #[test]
    fn sql_text_matches_exact_no_change() {
        let sql = "SELECT * FROM my_table WHERE id = 1";
        let query = "select * from my_table";
        assert!(
            sql_text_matches(sql, query),
            "exact match should still work"
        );
    }

    #[test]
    fn sql_text_matches_carriage_return() {
        let sql = "DELETE FROM table\r\nWHERE id = 1";
        let query = "delete from table where id = 1";
        assert!(
            sql_text_matches(sql, query),
            "should handle CRLF line endings"
        );
    }

    #[test]
    fn sql_text_matches_operator_spacing() {
        let sql =
            "SELECT * FROM t_orders WHERE user_id = __XML_PARAM_userId__ AND status = 'CREATED'";
        let query = "select * from t_orders where user_id=?";
        assert!(
            sql_text_matches(sql, query),
            "should match despite different spacing around ="
        );
    }

    #[test]
    fn sql_text_matches_operator_no_space_query() {
        let sql = "SELECT * FROM t_orders WHERE user_id = ? AND status = 'CREATED'";
        let query = "select   * from   t_orders where user_id=?";
        assert!(
            sql_text_matches(sql, query),
            "should match with extra spaces in query and no space around ="
        );
    }

    #[test]
    fn sql_text_matches_greater_than_operator() {
        let sql = "SELECT * FROM logs WHERE created_at >= ? AND type = 'ERROR'";
        let query = "select * from logs where created_at>=?";
        assert!(
            sql_text_matches(sql, query),
            "should match >= operator with different spacing"
        );
    }

    #[test]
    fn sql_text_matches_paren_spacing() {
        let sql = "SELECT TO_CHAR( TRUNC(SYSDATE) - 15 , 'YYYYMMDD' ) FROM dual";
        let query = "select to_char(trunc(sysdate)-?,'yyyymmdd') from dual";
        assert!(
            sql_text_matches(sql, query),
            "should match despite different paren/comma spacing"
        );
    }

    #[test]
    fn sql_text_matches_nested_paren_spacing() {
        let sql = "DELETE FROM t WHERE dt < TO_CHAR( TRUNC( SYSDATE ) - ? , ? )";
        let query = "delete from t where dt < to_char(trunc(sysdate)-?,?)";
        assert!(
            sql_text_matches(sql, query),
            "should match nested function calls with extra spaces around parens"
        );
    }

    #[test]
    fn sql_text_matches_comma_list_spacing() {
        let sql = "SELECT MAX( id ) , MIN( name ) FROM t";
        let query = "select max(id),min(name) from t";
        assert!(
            sql_text_matches(sql, query),
            "should match comma-separated list with different spacing"
        );
    }

    #[test]
    fn sql_text_matches_xml_raw_placeholder_as_wildcard() {
        let sql = "UPDATE __XML_RAW_tableName__ t SET t.req_host_ip = __XML_PARAM_hostIp__, t.file_type = __XML_PARAM_fileType__ WHERE t.data_date = __XML_PARAM_dataDate__";
        let query = "update ? t set t.req_host_ip = ?";
        assert!(
            sql_text_matches(sql, query),
            "__XML_RAW__ and __XML_PARAM__ should be normalized to ? so query ? wildcard matches"
        );
    }

    #[test]
    fn sql_text_matches_xml_raw_with_query_wildcard() {
        let sql = "UPDATE __XML_RAW_tableName__ t SET t.status = '1'";
        let query = "update ? t set t.status='1'";
        assert!(
            sql_text_matches(sql, query),
            "? wildcard in query should match __XML_RAW__ placeholder in SQL"
        );
    }

    #[test]
    fn sql_text_matches_xml_param_chain() {
        let sql = "SELECT * FROM orders WHERE user_id = __XML_PARAM_userId__ AND status = __XML_PARAM_status__";
        let query = "select * from orders where user_id=? and status=?";
        assert!(
            sql_text_matches(sql, query),
            "should match multiple __XML_PARAM__ placeholders with ? wildcards"
        );
    }

    #[test]
    fn sql_text_matches_xml_raw_with_type_hint() {
        let sql = "SELECT __XML_RAW_STRING_column__ FROM users";
        let query = "select ? from users";
        assert!(
            sql_text_matches(sql, query),
            "__XML_RAW_STRING_*__ should be normalized to ? so query ? wildcard matches"
        );
    }

    #[test]
    fn sql_text_matches_xml_raw_generic_pattern_matches_concrete() {
        let sql = "SELECT __XML_RAW_tableName__ FROM users";
        let query = "select orders from users";
        assert!(
            sql_text_matches(sql, query),
            "generic ${{tableName}} pattern should match concrete table name via bidirectional wildcard"
        );
    }

    #[test]
    fn sql_text_matches_xml_raw_concrete_value_in_query() {
        let sql = "UPDATE __XML_RAW_tableName__ t SET t.req_host_ip = __XML_PARAM_hostIp__, t.file_type = __XML_PARAM_fileType__ WHERE t.data_date = __XML_PARAM_dataDate__";
        let query = "update dat_mdb_text t set t.req_host_ip = ?";
        assert!(
            sql_text_matches(sql, query),
            "concrete table name in query should match __XML_RAW__ via bidirectional wildcard"
        );
    }

    #[test]
    fn sql_text_matches_xml_raw_concrete_without_query_wildcard() {
        let sql = "UPDATE __XML_RAW_tableName__ t SET t.status = '1'";
        let query = "update dat_mdb_text t set t.status='1'";
        assert!(
            sql_text_matches(sql, query),
            "concrete table name should match __XML_RAW__ even without query ? wildcard"
        );
    }

    #[test]
    fn sql_text_matches_fully_dynamic_sql_is_excluded() {
        let sql = "__XML_RAW_I_am_Free_SQL__";
        let query = "select * from a where user_id=?";
        assert!(
            !sql_text_matches(sql, query),
            "fully dynamic SQL (normalizes to all ?) must not match specific queries"
        );
    }

    #[test]
    fn sql_text_matches_fully_dynamic_sql_no_match_without_query_wildcard() {
        let sql = "__XML_RAW_anything__";
        let query = "select * from orders";
        assert!(
            !sql_text_matches(sql, query),
            "fully dynamic SQL must not match even without query wildcard"
        );
    }

    #[test]
    fn sql_text_matches_query_with_wildcard_subset_ok() {
        let sql = "SELECT * FROM __XML_RAW_tableName__ WHERE user_id = __XML_PARAM_userId__ AND status = 'CREATED'";
        let query = "select * from a where user_id=?";
        assert!(
            sql_text_matches(sql, query),
            "query ending with ? should match SQL with extra conditions absorbed by the wildcard"
        );
    }

    #[test]
    fn sql_text_matches_query_with_extra_condition_rejected() {
        let sql = "SELECT * FROM __XML_RAW_tableName__ WHERE user_id = __XML_PARAM_userId__ AND status = 'CREATED'";
        let query = "select * from a where user_id=? and q=t";
        assert!(
            !sql_text_matches(sql, query),
            "query with extra conditions not in SQL must not match"
        );
    }

    #[test]
    fn sql_text_matches_query_with_multiple_extra_conditions_rejected() {
        let sql = "SELECT * FROM __XML_RAW_tableName__ WHERE user_id = __XML_PARAM_userId__ AND status = 'CREATED'";
        let query = "select * from a where user_id=? and q=t and ttt is true";
        assert!(
            !sql_text_matches(sql, query),
            "query with multiple extra conditions not in SQL must not match"
        );
    }

    #[test]
    fn sql_text_matches_query_no_wildcard_value_in_tail_ok() {
        let sql = "SELECT * FROM __XML_RAW_tableName__ WHERE user_id = __XML_PARAM_userId__ AND status = 'CREATED'";
        let query = "select * from orders where user_id=123";
        assert!(
            sql_text_matches(sql, query),
            "query without ? should match even if tail has parameter value for SQL ?"
        );
    }

    // --- Statement type gate tests (E series) ---

    #[test]
    fn sql_text_matches_update_query_rejects_select_sql() {
        let sql = "SELECT ROW_NUMBER() OVER (ORDER BY __XML_RAW_sortColumnName__) AS DATA_ORDER, __XML_RAW_columnNameSql__ FROM __XML_RAW_tableName__ WHERE __XML_RAW_tradeDateName__ = __XML_PARAM_tradeDate__ and __XML_RAW_fundCodeName__ = __XML_PARAM_fundCode__";
        let query = "UPDATE DAT_MDB_TEXT t SET t.req_host_ip = ?, t.file_type = ?, t.interface_type = ? WHERE t.data_date = ? AND t.req_file_name = ?";
        assert!(
            !sql_text_matches(sql, query),
            "UPDATE query must not match SELECT SQL"
        );
    }

    #[test]
    fn sql_text_matches_update_query_rejects_select_sql_short() {
        let sql = "SELECT * FROM __XML_RAW_table__ WHERE __XML_RAW_cond__ = __XML_PARAM_val__";
        let query = "update orders set status = ? where id = ?";
        assert!(
            !sql_text_matches(sql, query),
            "UPDATE query must not match SELECT SQL even with short templates"
        );
    }

    #[test]
    fn sql_text_matches_update_query_rejects_select_dynamic() {
        let sql = "SELECT __XML_RAW_col__ FROM __XML_RAW_table__ WHERE __XML_RAW_cond__ = __XML_PARAM_val__";
        let query = "update ? set ?=? where ?=?";
        assert!(
            !sql_text_matches(sql, query),
            "UPDATE query must not match fully dynamic SELECT template"
        );
    }

    // --- Same table, different operation (F series) ---

    #[test]
    fn sql_text_matches_select_vs_delete_same_table() {
        let sql = "SELECT * FROM orders WHERE id = ?";
        let query = "delete from orders where id = ?";
        assert!(
            !sql_text_matches(sql, query),
            "DELETE query must not match SELECT SQL even on same table"
        );
    }

    #[test]
    fn sql_text_matches_insert_vs_update_same_table() {
        let sql = "INSERT INTO users (id, name) VALUES (?, ?)";
        let query = "update users set name = ? where id = ?";
        assert!(
            !sql_text_matches(sql, query),
            "UPDATE query must not match INSERT SQL on same table"
        );
    }

    #[test]
    fn sql_text_matches_select_vs_update_different_table() {
        let sql = "SELECT a, b FROM table_x WHERE c = ? AND d = ?";
        let query = "update table_y set e = ? where f = ? and g = ?";
        assert!(
            !sql_text_matches(sql, query),
            "UPDATE query must not match SELECT SQL on different tables"
        );
    }

    // --- K5 series: short segment patterns ---

    #[test]
    fn sql_text_matches_select_two_placeholders() {
        let sql = "SELECT ?, ?";
        let query = "select 1, 2";
        assert!(
            sql_text_matches(sql, query),
            "SELECT ?,? should match select 1, 2"
        );
    }

    #[test]
    fn sql_text_matches_select_three_placeholders() {
        let sql = "SELECT ?, ?, ?";
        let query = "select 1, 2, 3";
        assert!(
            sql_text_matches(sql, query),
            "SELECT ?,?,? should match select 1, 2, 3"
        );
    }

    #[test]
    fn sql_text_matches_values_placeholders() {
        let sql = "INSERT INTO t VALUES (?, ?, ?)";
        let query = "insert into t values (1, 2, 3)";
        assert!(
            sql_text_matches(sql, query),
            "VALUES(?,?,?) should match concrete values"
        );
    }

    #[test]
    fn sql_text_matches_single_placeholder_segment() {
        let sql = "SELECT * FROM ?";
        let query = "select * from orders";
        assert!(
            sql_text_matches(sql, query),
            "SELECT * FROM ? should match concrete table"
        );
    }

    // --- Correct UPDATE-to-UPDATE match (D series) ---

    #[test]
    fn sql_text_matches_update_template_to_concrete() {
        let sql = "UPDATE __XML_RAW_tableName__ t SET t.req_host_ip = __XML_PARAM_hostIp__, t.file_type = __XML_PARAM_fileType__ WHERE t.data_date = __XML_PARAM_dataDate__";
        let query =
            "UPDATE DAT_MDB_TEXT t SET t.req_host_ip = ?, t.file_type = ? WHERE t.data_date = ?";
        assert!(
            sql_text_matches(sql, query),
            "UPDATE template should match UPDATE query with same structure"
        );
    }

    #[test]
    fn sql_text_matches_update_template_partial() {
        let sql = "UPDATE __XML_RAW_tableName__ t SET t.req_host_ip = __XML_PARAM_hostIp__, t.file_type = __XML_PARAM_fileType__ WHERE t.data_date = __XML_PARAM_dataDate__";
        let query = "update dat_mdb_text t set t.req_host_ip = ?";
        assert!(
            sql_text_matches(sql, query),
            "partial UPDATE query should still match UPDATE template"
        );
    }

    // --- Extra conditions rejected (H series) ---

    #[test]
    fn sql_text_matches_query_extra_condition_rejected() {
        let sql = "SELECT * FROM __XML_RAW_tableName__ WHERE user_id = __XML_PARAM_userId__";
        let query = "select * from a where user_id=? and q=t";
        assert!(
            !sql_text_matches(sql, query),
            "query with extra conditions not in SQL must not match"
        );
    }

    // --- WITH CTE compatibility (K1) ---

    #[test]
    fn sql_text_matches_with_cte_select_body() {
        let sql = "WITH cte AS (SELECT 1) SELECT * FROM cte";
        let query = "select * from cte";
        assert!(
            sql_text_matches(sql, query),
            "WITH...SELECT should be compatible with SELECT query"
        );
    }

    #[test]
    fn sql_text_matches_with_cte_vs_update_rejected() {
        let sql = "WITH cte AS (SELECT 1) SELECT * FROM cte";
        let query = "update cte set x = 1";
        assert!(
            !sql_text_matches(sql, query),
            "WITH...SELECT must not match UPDATE query"
        );
    }

    // --- MERGE statement ---

    #[test]
    fn sql_text_matches_merge_to_merge() {
        let sql = "MERGE INTO target t USING source s ON (t.id = s.id) WHEN MATCHED THEN UPDATE SET t.val = s.val";
        let query = "merge into target t using source s on (t.id = s.id)";
        assert!(
            sql_text_matches(sql, query),
            "MERGE query should match MERGE SQL"
        );
    }

    // --- Completely unrelated SQL (J series) ---

    #[test]
    fn sql_text_matches_unrelated_sql_rejected() {
        let sql = "SELECT id, name FROM users WHERE status = 'ACTIVE'";
        let query = "update orders set total = 100 where order_id = 5";
        assert!(
            !sql_text_matches(sql, query),
            "completely unrelated SQL must not match"
        );
    }

    #[test]
    fn sql_text_matches_different_columns_rejected() {
        let sql = "SELECT user_id FROM orders WHERE user_id = ?";
        let query = "select user_name from orders where user_name = ?";
        assert!(
            !sql_text_matches(sql, query),
            "different column names must not match"
        );
    }

    // --- Table name gate tests ---

    #[test]
    fn sql_text_matches_update_different_concrete_table_rejected() {
        let sql = "UPDATE dat_ftp_text t SET t.req_status = __XML_PARAM_status__, t.req_file_content = __XML_PARAM_content__ WHERE t.seq_no = __XML_PARAM_seqNo__ AND t.data_date = __XML_PARAM_dataDate__ AND t.req_file_name = __XML_PARAM_fileName__";
        let query = "UPDATE DAT_MDB_TEXT t SET t.req_host_ip = ?, t.file_type = ? WHERE t.data_date = ? AND t.req_file_name = ?";
        assert!(
            !sql_text_matches(sql, query),
            "UPDATE on different concrete table must not match"
        );
    }

    #[test]
    fn sql_text_matches_select_different_concrete_view_rejected() {
        let sql = "SELECT * FROM V_ACCTBALBOOK WHERE fund_code = __XML_PARAM_fundCode__ AND accountdate = __XML_PARAM_date__";
        let query = "SELECT t.fund_code FROM V_JK_RCS_ACCTBALBOOK t WHERE accountdate = ?";
        assert!(
            !sql_text_matches(sql, query),
            "SELECT from different concrete view must not match"
        );
    }

    #[test]
    fn sql_text_matches_select_unrelated_table_rejected() {
        let sql = "SELECT DISTINCT (t.e2) e2, t.e3 FROM tmp_trd_pre_acctdata t WHERE fund_code = __XML_PARAM_fundCode__ AND accountdate = __XML_PARAM_date__";
        let query = "SELECT t.fund_code FROM V_JK_RCS_ACCTBALBOOK t WHERE accountdate = ?";
        assert!(
            !sql_text_matches(sql, query),
            "SELECT from completely unrelated table must not match"
        );
    }

    #[test]
    fn sql_text_matches_dynamic_table_template_accepts_concrete() {
        let sql = "UPDATE __XML_RAW_tableName__ t SET t.status = __XML_PARAM_status__ WHERE t.id = __XML_PARAM_id__";
        let query = "update orders t set t.status = ? where t.id = ?";
        assert!(
            sql_text_matches(sql, query),
            "dynamic table template (?) must accept any concrete table"
        );
    }

    #[test]
    fn sql_text_matches_dynamic_from_template_accepts_concrete() {
        let sql = "SELECT * FROM __XML_RAW_tableName__ WHERE id = __XML_PARAM_id__";
        let query = "select * from users where id = ?";
        assert!(
            sql_text_matches(sql, query),
            "dynamic FROM template (?) must accept any concrete table"
        );
    }

    #[test]
    fn sql_text_matches_same_concrete_table_different_first_set_col_rejected() {
        let sql = "UPDATE orders SET status = __XML_PARAM_status__ WHERE id = __XML_PARAM_id__";
        let query = "update orders set name = ? where id = ?";
        assert!(
            !sql_text_matches(sql, query),
            "different first SET column should not match"
        );
    }

    #[test]
    fn sql_text_matches_case2_full_scenario() {
        let sql = "SELECT ROW_NUMBER() OVER (ORDER BY __XML_RAW_sortColumnName__) AS DATA_ORDER, __XML_RAW_columnNameSql__ FROM __XML_RAW_tableName__ WHERE __XML_RAW_tradeDateName__ = __XML_PARAM_tradeDate__";
        let query = "SELECT t.FUND_CODE || ? || t.ACCOUNTDATE || ? FROM V_JK_RCS_ACCTBALBOOK t WHERE ACCOUNTDATE = ?";
        assert!(
            !sql_text_matches(sql, query),
            "fully dynamic SELECT template must not match specific SELECT on different view"
        );
    }

    #[test]
    fn test_bincode_roundtrip_with_non_utf8_path() {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            use std::sync::Arc;

            let raw = std::ffi::OsStr::from_bytes(b"/some/\xff\xfe/path.sql");
            let raw_path = std::path::PathBuf::from(raw);
            let sanitized = crate::parser::scanner::sanitize_path(&raw_path);
            assert!(sanitized.to_str().is_some(), "sanitized should be UTF-8");

            let mut graph = CodeGraph::new();
            let proc = crate::graph::Node::Procedure {
                id: crate::graph::RoutineId {
                    schema: None,
                    package: None,
                    name: "test_proc".to_string(),
                    kind: crate::graph::RoutineKind::Procedure,
                },
                location: crate::graph::SourceLocation {
                    file: Arc::new(sanitized),
                    line: 1,
                },
                partial: false,
                body_sql: crate::graph::BodySqlSlot::default(),
            };
            graph.add_node(proc);

            let mut store = GraphStore::from_graph("test", graph);
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("test.bincode");

            store
                .save_bincode(&path)
                .expect("bincode serialize should succeed with sanitized path");

            let loaded = GraphStore::load_bincode(&path).unwrap();
            assert_eq!(loaded.graph().node_count(), 1);
        }
    }

    // --- SQL search test helpers ---

    fn make_mapper_node(
        namespace: &str,
        statement_id: &str,
        sql: Option<&str>,
    ) -> crate::graph::Node {
        crate::graph::Node::MappedStatement {
            namespace: namespace.to_string(),
            statement_id: statement_id.to_string(),
            kind: "select".to_string(),
            xml_file: std::path::PathBuf::from("test.xml"),
            line: 1,
            sql: sql.map(String::from),
        }
    }

    fn make_javasql_node(
        class: Option<&str>,
        method: Option<&str>,
        sql: Option<&str>,
    ) -> crate::graph::Node {
        crate::graph::Node::JavaSql {
            class_name: class.map(String::from),
            method_name: method.map(String::from),
            extraction_method: "annotation".to_string(),
            java_file: std::path::PathBuf::from("Test.java"),
            line: 1,
            sql: sql.map(String::from),
        }
    }

    fn make_view_node(name: &str, schema: Option<&str>) -> crate::graph::Node {
        crate::graph::Node::View {
            schema: schema.map(String::from),
            name: name.to_string(),
            explicit: false,
            system: false,
            location: None,
            columns: Box::new(vec![]),
            ddl_source: None,
        }
    }

    // --- search_by_sql: exact and substring matching ---

    #[test]
    fn search_by_sql_finds_mapper_with_exact_sql() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "com.example.UserDao",
            "findById",
            Some("SELECT * FROM users WHERE id = ?"),
        ));
        graph.add_node(make_mapper_node(
            "com.example.OrderDao",
            "findAll",
            Some("SELECT * FROM orders"),
        ));
        let store = GraphStore::from_graph("test", graph);

        let results = store.search_by_sql("select * from users where id = ?");
        assert_eq!(results.len(), 1);
        assert!(results[0].1.contains("UserDao"));
        assert!(results[0].1.contains("findById"));
    }

    #[test]
    fn search_by_sql_finds_mapper_with_substring() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "com.example.UserDao",
            "findById",
            Some("SELECT id, name, email FROM users WHERE id = ? AND status = 'ACTIVE'"),
        ));
        let store = GraphStore::from_graph("test", graph);

        let results = store.search_by_sql("from users where id = ?");
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn search_by_sql_finds_javasql_node() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_javasql_node(
            Some("UserRepository"),
            Some("findByName"),
            Some("SELECT * FROM users WHERE name = ?"),
        ));
        let store = GraphStore::from_graph("test", graph);

        let results = store.search_by_sql("from users where name");
        assert_eq!(results.len(), 1);
        assert!(results[0].1.contains("UserRepository"));
        assert!(results[0].1.contains("findByName"));
    }

    #[test]
    fn search_by_sql_returns_empty_for_no_match() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "com.example.UserDao",
            "findById",
            Some("SELECT * FROM users WHERE id = ?"),
        ));
        let store = GraphStore::from_graph("test", graph);

        let results = store.search_by_sql("delete from orders where id = ?");
        assert!(results.is_empty());
    }

    #[test]
    fn search_by_sql_skips_nodes_without_sql() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node("com.example.Dao", "noop", None));
        graph.add_node(make_mapper_node(
            "com.example.Dao",
            "selectOne",
            Some("SELECT 1 FROM dual"),
        ));
        let store = GraphStore::from_graph("test", graph);

        let results = store.search_by_sql("select 1");
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn search_by_sql_case_insensitive() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "com.example.Dao",
            "find",
            Some("select * from users where id = ?"),
        ));
        let store = GraphStore::from_graph("test", graph);

        assert_eq!(store.search_by_sql("SELECT * FROM USERS").len(), 1);
        assert_eq!(store.search_by_sql("select * from users").len(), 1);
        assert_eq!(store.search_by_sql("Select * From Users").len(), 1);
    }

    #[test]
    fn search_by_sql_multiple_matches() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "com.example.UserDao",
            "findActive",
            Some("SELECT * FROM users WHERE status = 'ACTIVE'"),
        ));
        graph.add_node(make_mapper_node(
            "com.example.AdminDao",
            "findActiveAdmins",
            Some("SELECT * FROM users WHERE status = 'ACTIVE' AND role = 'ADMIN'"),
        ));
        graph.add_node(make_mapper_node(
            "com.example.OrderDao",
            "findAll",
            Some("SELECT * FROM orders"),
        ));
        let store = GraphStore::from_graph("test", graph);

        let results = store.search_by_sql("from users where status = 'active'");
        assert_eq!(results.len(), 2);
    }

    // --- search_by_sql: keyword gate ---

    #[test]
    fn search_by_sql_rejects_select_vs_update() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao",
            "selectUsers",
            Some("SELECT * FROM users WHERE id = ?"),
        ));
        let store = GraphStore::from_graph("test", graph);

        assert!(
            store
                .search_by_sql("update users set name = ? where id = ?")
                .is_empty(),
            "UPDATE query must not match SELECT SQL"
        );
    }

    #[test]
    fn search_by_sql_rejects_insert_vs_delete() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao",
            "insertOrder",
            Some("INSERT INTO orders (id, name) VALUES (?, ?)"),
        ));
        let store = GraphStore::from_graph("test", graph);

        assert!(
            store
                .search_by_sql("delete from orders where id = ?")
                .is_empty(),
            "DELETE query must not match INSERT SQL"
        );
    }

    #[test]
    fn search_by_sql_select_compatible_with_with() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao",
            "cteQuery",
            Some("WITH cte AS (SELECT 1) SELECT * FROM cte"),
        ));
        let store = GraphStore::from_graph("test", graph);

        assert_eq!(
            store.search_by_sql("select * from cte").len(),
            1,
            "SELECT query should match WITH...SELECT SQL"
        );
    }

    #[test]
    fn search_by_sql_merge_matches_merge() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao", "mergeData",
            Some("MERGE INTO target t USING src s ON (t.id = s.id) WHEN MATCHED THEN UPDATE SET t.val = s.val"),
        ));
        let store = GraphStore::from_graph("test", graph);

        assert_eq!(
            store
                .search_by_sql("merge into target t using src s on (t.id = s.id)")
                .len(),
            1,
            "MERGE query should match MERGE SQL"
        );
    }

    // --- search_by_sql: wildcard and XML placeholder ---

    #[test]
    fn search_by_sql_query_wildcard_matches_concrete_sql() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao",
            "findById",
            Some("SELECT * FROM users WHERE id = 123"),
        ));
        let store = GraphStore::from_graph("test", graph);

        assert_eq!(
            store
                .search_by_sql("select * from users where id = ?")
                .len(),
            1
        );
    }

    #[test]
    fn search_by_sql_xml_param_placeholder_matches_wildcard_query() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao", "find",
            Some("SELECT * FROM users WHERE id = __XML_PARAM_userId__ AND status = __XML_PARAM_status__"),
        ));
        let store = GraphStore::from_graph("test", graph);

        assert_eq!(
            store
                .search_by_sql("select * from users where id=? and status=?")
                .len(),
            1
        );
    }

    #[test]
    fn search_by_sql_xml_raw_placeholder_matches_concrete() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao",
            "dynamicUpdate",
            Some("UPDATE __XML_RAW_tableName__ t SET t.status = '1'"),
        ));
        let store = GraphStore::from_graph("test", graph);

        assert_eq!(
            store
                .search_by_sql("update orders t set t.status='1'")
                .len(),
            1,
            "concrete table name should match __XML_RAW__ placeholder"
        );
    }

    #[test]
    fn search_by_sql_fully_dynamic_sql_rejected() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao",
            "freeSql",
            Some("__XML_RAW_I_am_Free_SQL__"),
        ));
        let store = GraphStore::from_graph("test", graph);

        assert!(
            store
                .search_by_sql("select * from users where id = ?")
                .is_empty(),
            "fully dynamic SQL must not match specific queries"
        );
    }

    #[test]
    fn search_by_sql_query_extra_condition_with_two_wildcards_matches() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao",
            "find",
            Some("SELECT * FROM users WHERE id = __XML_PARAM_id__"),
        ));
        let store = GraphStore::from_graph("test", graph);

        // Current behavior: query "id=? and name=?" splits into segments
        // ["id=", " and name="] — both appear in the normalized SQL,
        // so this matches. This is a known over-matching case that P0
        // token normalization should fix.
        let results = store.search_by_sql("select * from users where id=? and name=?");
        assert_eq!(
            results.len(),
            1,
            "current behavior: multi-wildcard query matches even with extra conditions"
        );
    }

    #[test]
    fn search_by_sql_operator_spacing_normalized() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao",
            "find",
            Some("SELECT * FROM t_orders WHERE user_id = __XML_PARAM_id__ AND status = 'CREATED'"),
        ));
        let store = GraphStore::from_graph("test", graph);

        assert_eq!(
            store
                .search_by_sql("select * from t_orders where user_id=?")
                .len(),
            1,
            "different spacing around = should still match"
        );
    }

    // --- search_by_sql: table name gate ---

    #[test]
    fn search_by_sql_different_concrete_table_rejected() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao",
            "updateA",
            Some("UPDATE table_a SET x = 1 WHERE id = ?"),
        ));
        let store = GraphStore::from_graph("test", graph);

        assert!(
            store
                .search_by_sql("update table_b set x = 1 where id = ?")
                .is_empty(),
            "UPDATE on different concrete table must not match"
        );
    }

    #[test]
    fn search_by_sql_dynamic_table_accepts_any_concrete() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao", "dynamicUpdate",
            Some("UPDATE __XML_RAW_tableName__ SET status = __XML_PARAM_s__ WHERE id = __XML_PARAM_id__"),
        ));
        let store = GraphStore::from_graph("test", graph);

        assert_eq!(
            store
                .search_by_sql("update orders set status = ? where id = ?")
                .len(),
            1,
            "dynamic table template must accept any concrete table"
        );
    }

    #[test]
    fn search_by_sql_select_different_table_rejected() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao",
            "selectA",
            Some("SELECT * FROM table_a WHERE x = ?"),
        ));
        let store = GraphStore::from_graph("test", graph);

        assert!(
            store
                .search_by_sql("select * from table_b where x = ?")
                .is_empty(),
            "SELECT from different table must not match"
        );
    }

    #[test]
    fn search_by_sql_different_set_column_rejected() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao",
            "updateStatus",
            Some("UPDATE orders SET status = __XML_PARAM_s__ WHERE id = __XML_PARAM_id__"),
        ));
        let store = GraphStore::from_graph("test", graph);

        assert!(
            store
                .search_by_sql("update orders set name = ? where id = ?")
                .is_empty(),
            "different first SET column must not match"
        );
    }

    // --- search_by_sql: normalization edge cases ---

    #[test]
    fn search_by_sql_multiline_normalized() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao", "delete",
            Some("DELETE FROM bigfund.dat_log\n        WHERE data_date < TO_CHAR(TRUNC(SYSDATE) - 15, 'YYYYMMDD')"),
        ));
        let store = GraphStore::from_graph("test", graph);

        assert_eq!(
            store
                .search_by_sql("delete from bigfund.dat_log where data_date")
                .len(),
            1
        );
    }

    #[test]
    fn search_by_sql_crlf_normalized() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao",
            "delete",
            Some("DELETE FROM table\r\nWHERE id = 1"),
        ));
        let store = GraphStore::from_graph("test", graph);

        assert_eq!(
            store.search_by_sql("delete from table where id = 1").len(),
            1
        );
    }

    #[test]
    fn search_by_sql_paren_and_comma_spacing() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao",
            "select",
            Some("SELECT TO_CHAR( TRUNC(SYSDATE) - 15 , 'YYYYMMDD' ) FROM dual"),
        ));
        let store = GraphStore::from_graph("test", graph);

        assert_eq!(
            store
                .search_by_sql("select to_char(trunc(sysdate)-?,'yyyymmdd') from dual")
                .len(),
            1
        );
    }

    #[test]
    fn search_by_sql_xml_raw_with_type_hint() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao",
            "select",
            Some("SELECT __XML_RAW_STRING_column__ FROM users"),
        ));
        let store = GraphStore::from_graph("test", graph);

        assert_eq!(store.search_by_sql("select ? from users").len(), 1);
    }

    // --- search_by_sql: "for update" clause ---

    #[test]
    fn search_by_sql_for_update_matches_mapper() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "com.example.OrderDao",
            "lockById",
            Some("SELECT * FROM orders WHERE id = ? FOR UPDATE"),
        ));
        let store = GraphStore::from_graph("test", graph);
        let results = store.search_by_sql("for update");
        assert_eq!(results.len(), 1);
        assert!(results[0].1.contains("lockById"));
    }

    #[test]
    fn search_by_sql_for_update_matches_javasql() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_javasql_node(
            Some("OrderRepository"),
            Some("lockById"),
            Some("SELECT * FROM orders WHERE id = ? FOR UPDATE"),
        ));
        let store = GraphStore::from_graph("test", graph);
        let results = store.search_by_sql("for update");
        assert_eq!(results.len(), 1);
        assert!(results[0].1.contains("lockById"));
    }

    #[test]
    fn search_by_sql_for_update_matches_procedure_body_sql() {
        let mut graph = CodeGraph::new();
        graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: None,
                package: None,
                name: "lock_order".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: crate::graph::SourceLocation {
                file: Arc::new(PathBuf::from("test.sql")),
                line: 1,
            },
            partial: false,
            body_sql: crate::graph::BodySqlSlot::from(vec![crate::graph::ProcedureBodySql {
                sql_text: "SELECT * FROM t_orders WHERE id = p_id FOR UPDATE".to_string(),
                kind: "SELECT".to_string(),
                line: Some(5),
            }]),
        });
        let store = GraphStore::from_graph("test", graph);
        let results = store.search_by_sql("for update");
        assert_eq!(results.len(), 1);
        assert!(results[0].1.contains("lock_order"));
    }

    #[test]
    fn search_by_sql_for_update_case_insensitive() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao",
            "lock",
            Some("SELECT * FROM t FOR UPDATE"),
        ));
        let store = GraphStore::from_graph("test", graph);
        assert_eq!(store.search_by_sql("for update").len(), 1);
        assert_eq!(store.search_by_sql("FOR UPDATE").len(), 1);
        assert_eq!(store.search_by_sql("For Update").len(), 1);
    }

    #[test]
    fn search_by_sql_for_update_extra_whitespace_in_sql() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao",
            "lock",
            Some("SELECT * FROM t WHERE id = ? FOR   UPDATE"),
        ));
        let store = GraphStore::from_graph("test", graph);
        assert_eq!(store.search_by_sql("for update").len(), 1);
    }

    #[test]
    fn search_by_sql_for_update_not_matched_without_clause() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao",
            "selectAll",
            Some("SELECT id, name FROM orders WHERE status = 'ACTIVE'"),
        ));
        let store = GraphStore::from_graph("test", graph);
        assert!(
            store.search_by_sql("for update").is_empty(),
            "SQL without FOR UPDATE clause must not match"
        );
    }

    #[test]
    fn search_by_sql_for_update_in_string_literal_ignored() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao",
            "selectByStatus",
            Some("SELECT * FROM orders WHERE status = 'for update'"),
        ));
        let store = GraphStore::from_graph("test", graph);
        assert!(
            store.search_by_sql("for update").is_empty(),
            "'for update' inside a string literal must be normalized away"
        );
    }

    #[test]
    fn search_by_sql_for_update_in_comment_ignored() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao",
            "selectAll",
            Some("-- for update\nSELECT id, name FROM orders"),
        ));
        let store = GraphStore::from_graph("test", graph);
        assert!(
            store.search_by_sql("for update").is_empty(),
            "'for update' inside a line comment must be stripped before matching"
        );
    }

    #[test]
    fn search_by_sql_for_update_matches_nowait_variant() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao",
            "lockNowait",
            Some("SELECT * FROM orders WHERE id = ? FOR UPDATE NOWAIT"),
        ));
        let store = GraphStore::from_graph("test", graph);
        let results = store.search_by_sql("for update");
        assert_eq!(results.len(), 1);
        assert!(results[0].1.contains("lockNowait"));
    }

    #[test]
    fn search_by_sql_for_update_nowait_full_phrase() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao",
            "lockNowait",
            Some("SELECT * FROM orders WHERE id = ? FOR UPDATE NOWAIT"),
        ));
        let store = GraphStore::from_graph("test", graph);
        assert_eq!(store.search_by_sql("for update nowait").len(), 1);
    }

    #[test]
    fn search_by_sql_for_update_skip_then_wait_clause() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao",
            "lockSkip",
            Some("SELECT * FROM orders WHERE id = ? FOR UPDATE SKIP LOCKED"),
        ));
        let store = GraphStore::from_graph("test", graph);
        let results = store.search_by_sql("for update");
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn search_by_sql_for_update_not_confused_by_update_dml() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao",
            "updateStatus",
            Some("UPDATE orders SET status = ? WHERE id = ?"),
        ));
        let store = GraphStore::from_graph("test", graph);
        assert!(
            store.search_by_sql("for update").is_empty(),
            "UPDATE DML without FOR UPDATE clause must not match"
        );
    }

    // --- lock clause index (build-time ogsql-parser AST) ---

    #[test]
    fn lock_clause_index_contains_mapper_with_for_update() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao",
            "lockById",
            Some("SELECT * FROM orders WHERE id = ? FOR UPDATE"),
        ));
        let store = GraphStore::from_graph("test", graph);
        let index = store.lock_clause_index();
        assert!(index.contains_key("for_update"));
        assert_eq!(index["for_update"].len(), 1);
        assert!(index["for_update"][0].1.contains("lockById"));
    }

    #[test]
    fn lock_clause_index_for_share_separate_from_for_update() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao",
            "lockShare",
            Some("SELECT * FROM orders WHERE id = ? FOR SHARE"),
        ));
        let store = GraphStore::from_graph("test", graph);
        let index = store.lock_clause_index();
        assert!(index.contains_key("for_share"));
        assert!(!index.contains_key("for_update"));
    }

    #[test]
    fn lock_clause_index_empty_for_regular_select() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao",
            "findAll",
            Some("SELECT id, name FROM orders WHERE status = 'ACTIVE'"),
        ));
        let store = GraphStore::from_graph("test", graph);
        assert!(store.lock_clause_index().is_empty());
    }

    #[test]
    fn search_by_sql_for_update_uses_lock_clause_fast_path() {
        // Fast path returns score 0.9 (not 1.0 from fingerprint exact match).
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao",
            "lock",
            Some("SELECT * FROM t FOR UPDATE"),
        ));
        let store = GraphStore::from_graph("test", graph);
        let results = store.search_by_sql("for update");
        assert_eq!(results.len(), 1);
        assert!((results[0].2 - 0.9).abs() < 0.001);
    }

    #[test]
    fn lock_clause_index_roundtrip_through_bincode() {
        let mut graph = CodeGraph::new();
        graph.add_node(make_mapper_node(
            "dao",
            "lock",
            Some("SELECT * FROM t FOR UPDATE"),
        ));
        let mut store = GraphStore::from_graph("test", graph);
        assert_eq!(store.lock_clause_index()["for_update"].len(), 1);

        let tmp = tempfile::NamedTempFile::new().unwrap();
        store.save_bincode(tmp.path()).unwrap();
        let loaded = GraphStore::load_bincode(tmp.path()).unwrap();
        assert_eq!(loaded.lock_clause_index()["for_update"].len(), 1);
    }

    // =======================================================================
    // RED tests (search-sql-v2) — expected future behavior
    // Activate with: cargo test --features search-sql-v2
    // =======================================================================

    // ── Dedup tests ───────────────────────────────────────────────────────────

    #[test]
    fn dedup_removes_duplicate_procedures() {
        let mut graph = CodeGraph::new();
        let loc = crate::graph::SourceLocation {
            file: std::sync::Arc::new(std::path::PathBuf::from("a.sql")),
            line: 1,
        };

        // Two procedures with same NodeKey.
        let _p1 = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("public".to_string()),
                package: None,
                name: "do_work".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let _p2 = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("public".to_string()),
                package: None,
                name: "do_work".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });

        // A third node that calls p2 (the duplicate).
        let caller = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("public".to_string()),
                package: None,
                name: "caller".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });

        // Add edge from caller to p2 (index 1, the duplicate).
        graph.add_edge(
            caller,
            graph.node_indices().nth(1).unwrap(),
            crate::graph::Edge::DirectCall {
                scope: crate::graph::CallScope::IntraPackage,
                location: loc.clone(),
            },
        );

        let mut store = GraphStore::from_graph("test", graph);
        assert_eq!(store.graph().node_count(), 3);

        let report = store.dedup();

        assert_eq!(
            report.nodes_removed, 1,
            "one duplicate procedure should be removed"
        );
        assert_eq!(
            store.graph().node_count(),
            2,
            "should have 2 nodes after dedup (caller + surviving proc)"
        );

        // The caller should still have an edge to the surviving procedure.
        let proc_indices: Vec<_> = store
            .graph()
            .node_indices()
            .filter(|i| {
                matches!(&store.graph()[*i], crate::graph::Node::Procedure { .. }) && {
                    let key = crate::graph::key::NodeKey::from_node(&store.graph()[*i]);
                    key.to_string().contains("do_work")
                }
            })
            .collect();
        assert_eq!(proc_indices.len(), 1, "only one do_work procedure survives");

        let caller_indices: Vec<_> = store
            .graph()
            .node_indices()
            .filter(|i| {
                matches!(&store.graph()[*i], crate::graph::Node::Procedure { .. }) && {
                    let key = crate::graph::key::NodeKey::from_node(&store.graph()[*i]);
                    key.to_string().contains("caller")
                }
            })
            .collect();
        assert_eq!(caller_indices.len(), 1, "caller should survive");

        let has_edge = store.graph().edge_indices().any(|e| {
            let (src, dst) = store.graph().edge_endpoints(e).unwrap();
            src == caller_indices[0] && dst == proc_indices[0]
        });
        assert!(
            has_edge,
            "caller should have edge rewired to surviving procedure"
        );
    }

    #[test]
    fn dedup_prefers_non_partial() {
        let mut graph = CodeGraph::new();
        let loc = crate::graph::SourceLocation {
            file: std::sync::Arc::new(std::path::PathBuf::from("a.sql")),
            line: 1,
        };

        // Partial procedure.
        let _partial = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: None,
                package: None,
                name: "calc".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: true,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        // Non-partial procedure with same key.
        let _full = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: None,
                package: None,
                name: "calc".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });

        let mut store = GraphStore::from_graph("test", graph);
        let report = store.dedup();

        assert_eq!(report.nodes_removed, 1);
        assert_eq!(store.graph().node_count(), 1);

        // The surviving node should be non-partial.
        let surviving = &store.graph()[NodeIndex::new(0)];
        match surviving {
            crate::graph::Node::Procedure { partial, .. } => {
                assert!(!partial, "non-partial procedure should survive");
            }
            _ => panic!("expected Procedure node"),
        }
    }

    #[test]
    fn dedup_merges_table_nodes() {
        let mut graph = CodeGraph::new();

        // Implicit table (no location).
        graph.add_node(crate::graph::Node::Table {
            schema: Some("public".to_string()),
            name: "orders".to_string(),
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
        });
        // DDL table (with location).
        graph.add_node(crate::graph::Node::Table {
            schema: Some("public".to_string()),
            name: "orders".to_string(),
            explicit: true,
            system: false,
            location: Some(crate::graph::SourceLocation {
                file: std::sync::Arc::new(std::path::PathBuf::from("ddl.sql")),
                line: 10,
            }),
            columns: Box::new(vec![]),
            partition_by: None,
            distribute_by: None,
            tablespace: None,
            temporary: false,
            unlogged: false,
            ddl_source: None,
        });

        let mut store = GraphStore::from_graph("test", graph);
        let report = store.dedup();

        assert_eq!(report.nodes_removed, 1);
        assert_eq!(store.graph().node_count(), 1);

        // The surviving node should have a location (DDL table wins).
        let surviving = &store.graph()[NodeIndex::new(0)];
        match surviving {
            crate::graph::Node::Table { location, .. } => {
                assert!(location.is_some(), "DDL table with location should survive");
            }
            _ => panic!("expected Table node"),
        }
    }

    #[test]
    fn dedup_deduplicates_edges() {
        let mut graph = CodeGraph::new();
        let loc = crate::graph::SourceLocation {
            file: std::sync::Arc::new(std::path::PathBuf::from("a.sql")),
            line: 1,
        };

        let pa = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: None,
                package: None,
                name: "a".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let pb = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: None,
                package: None,
                name: "b".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });

        // Two identical DirectCall edges.
        graph.add_edge(
            pa,
            pb,
            crate::graph::Edge::DirectCall {
                scope: crate::graph::CallScope::IntraPackage,
                location: loc.clone(),
            },
        );
        graph.add_edge(
            pa,
            pb,
            crate::graph::Edge::DirectCall {
                scope: crate::graph::CallScope::IntraPackage,
                location: loc.clone(),
            },
        );

        let mut store = GraphStore::from_graph("test", graph);
        assert_eq!(store.graph().edge_count(), 2);

        let report = store.dedup();

        assert_eq!(report.edges_removed, 1);
        assert_eq!(store.graph().edge_count(), 1);
    }

    #[test]
    fn dedup_clean_graph_noop() {
        let mut graph = CodeGraph::new();
        let loc = crate::graph::SourceLocation {
            file: std::sync::Arc::new(std::path::PathBuf::from("a.sql")),
            line: 1,
        };

        graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: None,
                package: None,
                name: "a".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: None,
                package: None,
                name: "b".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });

        let mut store = GraphStore::from_graph("test", graph);
        let nodes_before = store.graph().node_count();
        let edges_before = store.graph().edge_count();

        let report = store.dedup();

        assert_eq!(report.nodes_removed, 0);
        assert_eq!(report.edges_removed, 0);
        assert_eq!(report.nodes_after, nodes_before);
        assert_eq!(report.edges_after, edges_before);
    }

    #[test]
    fn dedup_report_counts() {
        let mut graph = CodeGraph::new();
        let loc = crate::graph::SourceLocation {
            file: std::sync::Arc::new(std::path::PathBuf::from("a.sql")),
            line: 1,
        };

        // Three procs: two identical (dup), one unique.
        graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: None,
                package: None,
                name: "dup".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: None,
                package: None,
                name: "dup".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: None,
                package: None,
                name: "unique".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });

        let mut store = GraphStore::from_graph("test", graph);
        let report = store.dedup();

        assert_eq!(report.nodes_before, 3);
        assert_eq!(report.nodes_after, 2);
        assert_eq!(report.nodes_removed, 1);
        assert_eq!(report.unresolved_resolved, 0);
    }

    #[test]
    fn dedup_unresolved_nodes_deduped_by_key() {
        let mut graph = CodeGraph::new();
        let loc = crate::graph::SourceLocation {
            file: std::sync::Arc::new(std::path::PathBuf::from("a.sql")),
            line: 1,
        };

        // Two Procs that call the same Unresolved target.
        let p1 = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: None,
                package: None,
                name: "p1".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let p2 = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: None,
                package: None,
                name: "p2".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });

        // Two identical Unresolved nodes (same raw_expr + context).
        let u1 = graph.add_node(crate::graph::Node::Unresolved {
            raw_expr: Box::new("some_func".to_string()),
            context: Box::new("test.sql".to_string()),
        });
        let u2 = graph.add_node(crate::graph::Node::Unresolved {
            raw_expr: Box::new("some_func".to_string()),
            context: Box::new("test.sql".to_string()),
        });

        graph.add_edge(
            p1,
            u1,
            crate::graph::Edge::DynamicCall {
                raw_expr: "some_func".to_string(),
                location: loc.clone(),
            },
        );
        graph.add_edge(
            p2,
            u2,
            crate::graph::Edge::DynamicCall {
                raw_expr: "some_func".to_string(),
                location: loc.clone(),
            },
        );

        let mut store = GraphStore::from_graph("test", graph);
        assert_eq!(store.graph().node_count(), 4);

        let report = store.dedup();

        // One Unresolved node should be removed.
        assert_eq!(report.nodes_removed, 1);
        assert_eq!(report.unresolved_resolved, 1);
        assert_eq!(store.graph().node_count(), 3);

        // Both procs should now have edges to the single surviving Unresolved node.
        let unresolved_indices: Vec<_> = store
            .graph()
            .node_indices()
            .filter(|i| matches!(&store.graph()[*i], crate::graph::Node::Unresolved { .. }))
            .collect();
        assert_eq!(unresolved_indices.len(), 1);

        let surviving_u = unresolved_indices[0];
        let p1_has_edge = store.graph().edge_indices().any(|e| {
            let (src, dst) = store.graph().edge_endpoints(e).unwrap();
            src == p1 && dst == surviving_u
        });
        let p2_has_edge = store.graph().edge_indices().any(|e| {
            let (src, dst) = store.graph().edge_endpoints(e).unwrap();
            src == p2 && dst == surviving_u
        });
        assert!(
            p1_has_edge,
            "p1 should have edge to surviving Unresolved node"
        );
        assert!(
            p2_has_edge,
            "p2 should have edge to surviving Unresolved node"
        );
    }

    // ═══════════════════════════════════════════════════════════════
    // Regression: search_nodes correctness (issue #116)
    // These must pass identically before AND after binary search opt.
    // ═══════════════════════════════════════════════════════════════

    #[test]
    fn search_nodes_exact_match_returns_correct_node() {
        let mut graph = CodeGraph::new();
        let file = Arc::new(PathBuf::from("a.sql"));
        let loc = crate::graph::SourceLocation {
            file: file.clone(),
            line: 1,
        };

        let pkg_idx = graph.add_node(crate::graph::Node::Package {
            schema: Some("public".to_string()),
            name: "pkg_a".to_string(),
            location: loc.clone(),
        });
        let proc1_idx = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("public".to_string()),
                package: Some("pkg_a".to_string()),
                name: "proc_alpha".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let _proc2_idx = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("public".to_string()),
                package: Some("pkg_a".to_string()),
                name: "proc_alpha_beta".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        graph.add_edge(pkg_idx, proc1_idx, crate::graph::Edge::ContainsRoutine);
        graph.add_edge(pkg_idx, _proc2_idx, crate::graph::Edge::ContainsRoutine);

        let store = GraphStore::from_graph("test", graph);

        // Exact match on "proc_alpha" should return BOTH proc_alpha and
        // proc_alpha_beta (substring), with exact match ranked first.
        let results = store.search_nodes("proc_alpha");
        assert_eq!(
            results.len(),
            2,
            "should match both proc_alpha and proc_alpha_beta"
        );
        // Exact match (proc_alpha) comes before substring match (proc_alpha_beta)
        assert!(
            results[0].1.contains("proc_alpha"),
            "exact match should be first, got: {}",
            results[0].1
        );
    }

    #[test]
    fn search_nodes_case_insensitive() {
        let mut graph = CodeGraph::new();
        let file = Arc::new(PathBuf::from("a.sql"));
        let loc = crate::graph::SourceLocation { file, line: 1 };

        graph.add_node(crate::graph::Node::Function {
            id: crate::graph::RoutineId {
                schema: Some("public".to_string()),
                package: None,
                name: "func_gamma".to_string(),
                kind: crate::graph::RoutineKind::Function,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });

        let store = GraphStore::from_graph("test", graph);

        // Case-insensitive search should still find the node
        let results = store.search_nodes("FUNC_GAMMA");
        assert_eq!(results.len(), 1);
        assert!(results[0].1.contains("func_gamma"));

        let results = store.search_nodes("Gamma");
        assert_eq!(results.len(), 1);
        assert!(results[0].1.contains("func_gamma"));
    }

    #[test]
    fn search_nodes_package_substring_matches_package_procedures() {
        let mut graph = CodeGraph::new();
        let file = Arc::new(PathBuf::from("a.sql"));
        let loc = crate::graph::SourceLocation { file, line: 1 };

        graph.add_node(crate::graph::Node::Package {
            schema: Some("public".to_string()),
            name: "pkg_b".to_string(),
            location: loc.clone(),
        });
        graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("public".to_string()),
                package: Some("pkg_b".to_string()),
                name: "proc_one".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });

        let store = GraphStore::from_graph("test", graph);

        // Searching for "pkg_b" should match package and its procedure
        let results = store.search_nodes("pkg_b");
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn search_nodes_returns_empty_for_no_match_regress() {
        let mut graph = CodeGraph::new();
        let file = Arc::new(PathBuf::from("a.sql"));
        let loc = crate::graph::SourceLocation { file, line: 1 };

        graph.add_node(crate::graph::Node::Table {
            schema: Some("public".to_string()),
            name: "orders".to_string(),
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
        });

        let store = GraphStore::from_graph("test", graph);
        let results = store.search_nodes("nonexistent_table");
        assert!(results.is_empty());
    }

    #[test]
    fn search_nodes_multi_word_match_returns_all() {
        // Regression: ensure that when multiple unrelated nodes match
        // the same substring, ALL are returned (not just first).
        let mut graph = CodeGraph::new();
        let file = Arc::new(PathBuf::from("a.sql"));
        let loc = crate::graph::SourceLocation { file, line: 1 };

        for name in &["handler_init", "handler_process", "handler_cleanup"] {
            graph.add_node(crate::graph::Node::Procedure {
                id: crate::graph::RoutineId {
                    schema: Some("public".to_string()),
                    package: None,
                    name: name.to_string(),
                    kind: crate::graph::RoutineKind::Procedure,
                },
                location: loc.clone(),
                partial: false,
                body_sql: crate::graph::BodySqlSlot::default(),
            });
        }

        let store = GraphStore::from_graph("test", graph);
        let results = store.search_nodes("handler");
        assert_eq!(results.len(), 3, "all 3 handler_* nodes should match");
    }

    #[test]
    fn search_nodes_returns_prefix_and_substring_matches_together() {
        let mut graph = CodeGraph::new();
        let file = Arc::new(PathBuf::from("a.sql"));
        let loc = crate::graph::SourceLocation { file, line: 1 };

        graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("public".to_string()),
                package: None,
                name: "proc_a".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        graph.add_node(crate::graph::Node::Table {
            schema: Some("public".to_string()),
            name: "proc_log".to_string(),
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
        });

        let store = GraphStore::from_graph("test", graph);

        let results = store.search_nodes("proc");
        assert_eq!(
            results.len(),
            2,
            "both proc:public.proc_a (prefix match) and table:public.proc_log (substring \
             match) must be returned; fast path must not suppress substring hits"
        );
    }

    #[test]
    fn search_nodes_with_mode_exact_only_returns_exact_key_match() {
        let mut graph = CodeGraph::new();
        let file = Arc::new(PathBuf::from("a.sql"));
        let loc = crate::graph::SourceLocation { file, line: 1 };

        graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("public".to_string()),
                package: None,
                name: "create_order".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("public".to_string()),
                package: None,
                name: "create_order_v2".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });

        let store = GraphStore::from_graph("test", graph);

        let results = store.search_nodes_with_mode(
            "proc:public.create_order",
            crate::graph::search::MatchMode::Exact,
        );
        assert_eq!(
            results.len(),
            1,
            "exact mode should only return exact key match"
        );
        assert!(results[0].1.ends_with("create_order"));
    }

    #[test]
    fn resolve_single_node_returns_single_on_unique_match() {
        let mut graph = CodeGraph::new();
        let file = Arc::new(PathBuf::from("a.sql"));
        let loc = crate::graph::SourceLocation { file, line: 1 };

        graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("public".to_string()),
                package: None,
                name: "unique_proc".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });

        let store = GraphStore::from_graph("test", graph);
        let result = store.resolve_single_node(
            "unique_proc",
            crate::graph::search::MatchMode::Substring,
            false,
            false,
        );

        match result {
            crate::graph::search::ResolveResult::Single(_idx, name) => {
                assert!(name.contains("unique_proc"));
            }
            other => panic!("expected Single, got {:?}", other),
        }
    }

    #[test]
    fn resolve_single_node_returns_empty_on_no_match() {
        let store = GraphStore::from_graph("test", CodeGraph::new());
        let result = store.resolve_single_node(
            "nonexistent",
            crate::graph::search::MatchMode::Substring,
            false,
            false,
        );
        assert!(
            matches!(result, crate::graph::search::ResolveResult::Empty),
            "expected Empty, got {:?}",
            result
        );
    }

    #[test]
    fn resolve_single_node_fail_on_multiple_returns_ambiguous() {
        let mut graph = CodeGraph::new();
        let file = Arc::new(PathBuf::from("a.sql"));
        let loc = crate::graph::SourceLocation { file, line: 1 };

        for name in &["do_work", "do_work_v2"] {
            graph.add_node(crate::graph::Node::Procedure {
                id: crate::graph::RoutineId {
                    schema: Some("public".to_string()),
                    package: None,
                    name: name.to_string(),
                    kind: crate::graph::RoutineKind::Procedure,
                },
                location: loc.clone(),
                partial: false,
                body_sql: crate::graph::BodySqlSlot::default(),
            });
        }

        let store = GraphStore::from_graph("test", graph);
        let result = store.resolve_single_node(
            "do_work",
            crate::graph::search::MatchMode::Substring,
            false,
            true,
        );
        assert!(
            matches!(result, crate::graph::search::ResolveResult::Ambiguous),
            "fail_on_multiple should return Ambiguous when ambiguous, got {:?}",
            result
        );
    }

    #[test]
    fn resolve_single_node_all_matches_returns_multiple() {
        let mut graph = CodeGraph::new();
        let file = Arc::new(PathBuf::from("a.sql"));
        let loc = crate::graph::SourceLocation { file, line: 1 };

        for name in &["handler_a", "handler_b", "handler_c"] {
            graph.add_node(crate::graph::Node::Procedure {
                id: crate::graph::RoutineId {
                    schema: Some("public".to_string()),
                    package: None,
                    name: name.to_string(),
                    kind: crate::graph::RoutineKind::Procedure,
                },
                location: loc.clone(),
                partial: false,
                body_sql: crate::graph::BodySqlSlot::default(),
            });
        }

        let store = GraphStore::from_graph("test", graph);
        let result = store.resolve_single_node(
            "handler",
            crate::graph::search::MatchMode::Substring,
            true,
            false,
        );

        match result {
            crate::graph::search::ResolveResult::Multiple(results) => {
                assert_eq!(results.len(), 3);
            }
            other => panic!("expected Multiple, got {:?}", other),
        }
    }

    #[test]
    fn summarize_tables_aggregates_child_proc_table_access() {
        use std::collections::{BTreeMap, HashSet};

        let file = Arc::new(PathBuf::from("test.sql"));
        let loc = crate::graph::SourceLocation {
            file: file.clone(),
            line: 1,
        };

        let mut graph = CodeGraph::new();
        let pkg = graph.add_node(crate::graph::Node::Package {
            schema: Some("public".to_string()),
            name: "pkg_test".to_string(),
            location: loc.clone(),
        });

        let proc1 = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("public".to_string()),
                package: Some("pkg_test".to_string()),
                name: "create_order".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let proc2 = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("public".to_string()),
                package: Some("pkg_test".to_string()),
                name: "update_order".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let proc3 = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("public".to_string()),
                package: Some("pkg_test".to_string()),
                name: "read_customer".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });

        graph.add_edge(pkg, proc1, crate::graph::Edge::ContainsRoutine);
        graph.add_edge(pkg, proc2, crate::graph::Edge::ContainsRoutine);
        graph.add_edge(pkg, proc3, crate::graph::Edge::ContainsRoutine);

        let orders = graph.add_node(crate::graph::Node::Table {
            schema: Some("public".to_string()),
            name: "orders".to_string(),
            explicit: true,
            system: false,
            location: None,
            columns: Box::new(vec![]),
            partition_by: None,
            distribute_by: None,
            tablespace: None,
            temporary: false,
            unlogged: false,
            ddl_source: None,
        });
        let customers = graph.add_node(crate::graph::Node::Table {
            schema: Some("public".to_string()),
            name: "customers".to_string(),
            explicit: true,
            system: false,
            location: None,
            columns: Box::new(vec![]),
            partition_by: None,
            distribute_by: None,
            tablespace: None,
            temporary: false,
            unlogged: false,
            ddl_source: None,
        });
        let audit_log = graph.add_node(crate::graph::Node::Table {
            schema: Some("public".to_string()),
            name: "audit_log".to_string(),
            explicit: true,
            system: false,
            location: None,
            columns: Box::new(vec![]),
            partition_by: None,
            distribute_by: None,
            tablespace: None,
            temporary: false,
            unlogged: false,
            ddl_source: None,
        });

        let mut wk = HashSet::new();
        wk.insert(crate::graph::WriteKind::Insert);
        graph.add_edge(
            proc1,
            orders,
            crate::graph::Edge::TableAccess {
                flow_kind: crate::graph::DataFlowKind::DmlAccess,
                modes: crate::graph::AccessMode::Write,
                write_kinds: wk.clone(),
                location: loc.clone(),
                column_analysis: crate::graph::ColumnDataSlot::Empty,
            },
        );
        graph.add_edge(
            proc1,
            audit_log,
            crate::graph::Edge::TableAccess {
                flow_kind: crate::graph::DataFlowKind::DmlAccess,
                modes: crate::graph::AccessMode::Write,
                write_kinds: wk,
                location: loc.clone(),
                column_analysis: crate::graph::ColumnDataSlot::Empty,
            },
        );

        let mut wk2 = HashSet::new();
        wk2.insert(crate::graph::WriteKind::Update);
        graph.add_edge(
            proc2,
            orders,
            crate::graph::Edge::TableAccess {
                flow_kind: crate::graph::DataFlowKind::DmlAccess,
                modes: crate::graph::AccessMode::Write,
                write_kinds: wk2.clone(),
                location: loc.clone(),
                column_analysis: crate::graph::ColumnDataSlot::Empty,
            },
        );
        graph.add_edge(
            proc2,
            audit_log,
            crate::graph::Edge::TableAccess {
                flow_kind: crate::graph::DataFlowKind::DmlAccess,
                modes: crate::graph::AccessMode::Write,
                write_kinds: wk2,
                location: loc.clone(),
                column_analysis: crate::graph::ColumnDataSlot::Empty,
            },
        );

        graph.add_edge(
            proc3,
            customers,
            crate::graph::Edge::TableAccess {
                flow_kind: crate::graph::DataFlowKind::DmlAccess,
                modes: crate::graph::AccessMode::Read,
                write_kinds: HashSet::new(),
                location: loc.clone(),
                column_analysis: crate::graph::ColumnDataSlot::Empty,
            },
        );

        let store = GraphStore::from_graph("test", graph);
        let graph = store.graph();

        let mut summary: BTreeMap<
            String,
            (crate::graph::AccessMode, HashSet<crate::graph::WriteKind>),
        > = BTreeMap::new();
        for edge_ref in graph.edges_directed(pkg, petgraph::Direction::Outgoing) {
            if !matches!(edge_ref.weight(), crate::graph::Edge::ContainsRoutine) {
                continue;
            }
            let child = edge_ref.target();
            for ta_ref in graph.edges_directed(child, petgraph::Direction::Outgoing) {
                if let crate::graph::Edge::TableAccess {
                    flow_kind,
                    modes,
                    write_kinds,
                    ..
                } = ta_ref.weight()
                {
                    if *flow_kind != crate::graph::DataFlowKind::DmlAccess {
                        continue;
                    }
                    let dst = ta_ref.target();
                    if let crate::graph::Node::Table { name, .. } = &graph[dst] {
                        let entry = summary
                            .entry(name.clone())
                            .or_insert_with(|| (crate::graph::AccessMode::empty(), HashSet::new()));
                        entry.0 |= *modes;
                        for wk in write_kinds {
                            entry.1.insert(*wk);
                        }
                    }
                }
            }
        }

        assert_eq!(summary.len(), 3);
        // orders: Insert from proc1 + Update from proc2
        let o = summary.get("orders").unwrap();
        assert!(o.0.contains(crate::graph::AccessMode::Write));
        assert!(
            o.1.contains(&crate::graph::WriteKind::Insert)
                && o.1.contains(&crate::graph::WriteKind::Update)
        );
        // customers: Read only
        let c = summary.get("customers").unwrap();
        assert!(c.0.contains(crate::graph::AccessMode::Read));
        assert!(!c.0.contains(crate::graph::AccessMode::Write));
        // audit_log: Insert from two procs
        let a = summary.get("audit_log").unwrap();
        assert!(a.0.contains(crate::graph::AccessMode::Write));
    }

    #[test]
    fn subgraph_filter_by_name_reduces_node_count() {
        let file = Arc::new(PathBuf::from("test.sql"));
        let loc = crate::graph::SourceLocation { file, line: 1 };

        let mut graph = CodeGraph::new();
        let proc_a = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("public".to_string()),
                package: None,
                name: "target_proc".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let proc_b = graph.add_node(crate::graph::Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("public".to_string()),
                package: None,
                name: "other_proc".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let table = graph.add_node(crate::graph::Node::Table {
            schema: Some("public".to_string()),
            name: "orders".to_string(),
            explicit: true,
            system: false,
            location: None,
            columns: Box::new(vec![]),
            partition_by: None,
            distribute_by: None,
            tablespace: None,
            temporary: false,
            unlogged: false,
            ddl_source: None,
        });

        graph.add_edge(
            proc_a,
            table,
            crate::graph::Edge::TableAccess {
                flow_kind: crate::graph::DataFlowKind::DmlAccess,
                modes: crate::graph::AccessMode::Write,
                write_kinds: HashSet::new(),
                location: loc.clone(),
                column_analysis: crate::graph::ColumnDataSlot::Empty,
            },
        );
        graph.add_edge(
            proc_b,
            proc_a,
            crate::graph::Edge::DirectCall {
                scope: crate::graph::CallScope::CrossPackage,
                location: loc,
            },
        );

        let store = GraphStore::from_graph("test", graph);

        // Filter by "target_proc" → should include target_proc, orders
        // (direct neighbor), and proc_b (calls target_proc).
        let matches = store.search_nodes("target_proc");
        assert_eq!(matches.len(), 1);

        let mut selected: HashSet<NodeIndex> = HashSet::new();
        let graph = store.graph();
        for (idx, _) in &matches {
            selected.insert(*idx);
            for n in graph.neighbors_directed(*idx, petgraph::Direction::Outgoing) {
                selected.insert(n);
            }
            for n in graph.neighbors_directed(*idx, petgraph::Direction::Incoming) {
                selected.insert(n);
            }
        }
        // target_proc + orders (outgoing) + proc_b (incoming via DirectCall)
        assert_eq!(selected.len(), 3);

        // Edges between selected nodes: TableAccess + DirectCall
        let edge_count: usize = graph
            .edge_indices()
            .filter(|e| {
                let (s, d) = graph.edge_endpoints(*e).unwrap();
                selected.contains(&s) && selected.contains(&d)
            })
            .count();
        assert_eq!(edge_count, 2);
    }

    #[test]
    fn search_nodes_limit_respects_limit() {
        let file = Arc::new(PathBuf::from("a.sql"));
        let loc = crate::graph::SourceLocation { file, line: 1 };
        let mut graph = CodeGraph::new();
        for i in 0..10 {
            graph.add_node(crate::graph::Node::Procedure {
                id: crate::graph::RoutineId {
                    schema: Some("public".to_string()),
                    package: None,
                    name: format!("proc_{}", i),
                    kind: crate::graph::RoutineKind::Procedure,
                },
                location: loc.clone(),
                partial: false,
                body_sql: crate::graph::BodySqlSlot::default(),
            });
        }
        let store = GraphStore::from_graph("test", graph);

        let all = store.search_nodes("proc_");
        assert_eq!(all.len(), 10, "should find all 10");

        let limited = store.search_nodes_limit("proc_", Some(3));
        assert_eq!(limited.len(), 3, "limit 3 should return 3 results");
    }

    #[test]
    fn should_preserve_procedure_body_sql_fingerprints_on_index_rebuild() {
        let mut graph = CodeGraph::new();
        graph.add_node(Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("app".to_string()),
                package: None,
                name: "p_find_order".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: crate::graph::SourceLocation {
                file: std::sync::Arc::new(PathBuf::from("orders.sql")),
                line: 1,
            },
            partial: false,
            body_sql: crate::graph::BodySqlSlot::from(vec![crate::graph::ProcedureBodySql {
                sql_text: "SELECT order_id FROM orders WHERE status = 'OPEN'".to_string(),
                kind: "SELECT".to_string(),
                line: Some(5),
            }]),
        });
        let mut store = GraphStore::from_graph("test", graph);
        assert!(
            !store.sql_fingerprint_index().is_empty(),
            "from_graph should index Procedure body_sql fingerprints"
        );

        // Simulate stale/empty derived indexes that trigger rebuild_secondary_indexes.
        store.node_summaries.clear();
        store.name_index.clear();
        store.type_tag_index.clear();
        store.sql_fingerprint_index.clear();

        store.ensure_consistency();

        assert!(
            !store.sql_fingerprint_index().is_empty(),
            "rebuild_secondary_indexes must re-index Procedure/Function body_sql fingerprints"
        );
    }

    #[test]
    fn should_stream_save_and_load_bincode_without_leftover_temp_files() {
        let dir = TempDir::new().unwrap();
        let store_path = dir.path().join("graph.bincode");

        let mut graph = CodeGraph::new();
        graph.add_node(Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("app".to_string()),
                package: None,
                name: "p_stream_roundtrip".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: crate::graph::SourceLocation {
                file: std::sync::Arc::new(PathBuf::from("stream.sql")),
                line: 1,
            },
            partial: false,
            body_sql: crate::graph::BodySqlSlot::from(vec![crate::graph::ProcedureBodySql {
                sql_text: "SELECT id FROM orders FOR UPDATE".to_string(),
                kind: "SELECT".to_string(),
                line: Some(3),
            }]),
        });

        let mut store = GraphStore::from_graph("stream-v1", graph);
        store.save_bincode(&store_path).unwrap();

        // Overwriting an existing store must also succeed cleanly and leave no temp
        // files. Since v18 the second save starts from the store as saved — a graph
        // cloned out of it would carry body pointers with no container to read them
        // from, so it could not index them. `drop(store)` releases the first handle
        // before the container is renamed over it.
        let mut store2 = GraphStore::load_bincode(&store_path).unwrap();
        drop(store);
        store2.project_name = "stream-v2".to_string();
        store2.update_manifest(vec![]);
        store2.save_bincode(&store_path).unwrap();

        let entries: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            !entries.iter().any(|name| name.ends_with(".tmp")),
            "save_bincode must not leave behind temporary files: {:?}",
            entries
        );

        let loaded = GraphStore::load_bincode(&store_path).unwrap();
        assert_eq!(loaded.project_name, "stream-v2");
        assert_eq!(loaded.graph().node_count(), 1);
        assert_eq!(loaded.lock_clause_index().len(), 1);
        assert_eq!(loaded.sql_fingerprint_index().len(), 1);

        // Short (<13 byte) corrupted file must error cleanly rather than panic.
        let tiny_path = dir.path().join("tiny.bincode");
        std::fs::write(&tiny_path, b"short").unwrap();
        assert!(GraphStore::load_bincode(&tiny_path).is_err());
    }

    #[test]
    fn should_skip_derived_graph_indexes_on_disk_and_rebuild_on_load() {
        assert_eq!(
            STORE_VERSION, 20,
            "Tier 4 4d-1 wraps store.bincode in the v20 section envelope (table + per-section crc32) and bumps STORE_VERSION to 20"
        );

        let dir = TempDir::new().unwrap();
        let bin_path = dir.path().join("graph.bincode");
        let json_path = dir.path().join("graph.json");

        let mut graph = CodeGraph::new();
        let p_idx = graph.add_node(Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("sales".to_string()),
                package: None,
                name: "p_rebuild_check".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: crate::graph::SourceLocation {
                file: std::sync::Arc::new(PathBuf::from("sales.sql")),
                line: 10,
            },
            partial: false,
            body_sql: crate::graph::BodySqlSlot::from(vec![crate::graph::ProcedureBodySql {
                sql_text: "SELECT id FROM orders FOR UPDATE".to_string(),
                kind: "SELECT".to_string(),
                line: Some(12),
            }]),
        });
        let t_idx = graph.add_node(Node::Table {
            schema: Some("sales".to_string()),
            name: "orders".to_string(),
            explicit: true,
            system: false,
            location: Some(crate::graph::SourceLocation {
                file: std::sync::Arc::new(PathBuf::from("ddl.sql")),
                line: 1,
            }),
            columns: Box::new(vec![]),
            partition_by: None,
            distribute_by: None,
            tablespace: None,
            temporary: false,
            unlogged: false,
            ddl_source: None,
        });
        graph.add_edge(
            p_idx,
            t_idx,
            crate::graph::Edge::TableAccess {
                flow_kind: crate::graph::DataFlowKind::DmlAccess,
                modes: crate::graph::AccessMode::Read,
                write_kinds: std::collections::HashSet::new(),
                location: crate::graph::SourceLocation {
                    file: std::sync::Arc::new(PathBuf::from("sales.sql")),
                    line: 12,
                },
                column_analysis: crate::graph::ColumnDataSlot::Empty,
            },
        );

        let mut store = GraphStore::from_graph("v17-test", graph);
        store.save_bincode(&bin_path).unwrap();
        store.save_json(&json_path).unwrap();

        let raw_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&json_path).unwrap()).unwrap();
        let obj = raw_json.as_object().expect("JSON store must be an object");
        for skipped_field in [
            "node_key_index",
            "node_summaries",
            "file_nodes",
            "file_edges",
            "reverse_deps",
            "type_tag_index",
            "name_index",
            "schema_index",
            "edge_category_index",
        ] {
            assert!(
                !obj.contains_key(skipped_field),
                "derived/removed field `{skipped_field}` must not be serialized to disk"
            );
        }

        for loaded in [
            GraphStore::load_bincode(&bin_path).unwrap(),
            GraphStore::load_json(&json_path).unwrap(),
        ] {
            assert_eq!(loaded.node_key_index().len(), 2);
            assert_eq!(loaded.node_summaries().len(), 2);
            assert_eq!(loaded.file_nodes().len(), 2);
            assert_eq!(loaded.nodes_by_type("proc").len(), 1);
            assert_eq!(loaded.nodes_by_type("table").len(), 1);
            assert_eq!(loaded.name_index().len(), 2);
            assert_eq!(loaded.schema_index().get("sales").map(|v| v.len()), Some(2));
            assert_eq!(loaded.edges_by_category("dataflow").len(), 1);
            assert_eq!(loaded.sql_fingerprint_index().len(), 1);
            assert_eq!(loaded.lock_clause_index().len(), 1);
        }
    }

    #[test]
    fn should_evict_dirty_files_stash_boundary_edges_and_preserve_unchanged_sql_indexes() {
        let a_file = Arc::new(PathBuf::from("a.sql"));
        let b_file = Arc::new(PathBuf::from("b.sql"));
        let pkg_spec_file = Arc::new(PathBuf::from("pkg_spec.sql"));

        let loc_a = crate::graph::SourceLocation {
            file: a_file.clone(),
            line: 1,
        };
        let loc_b = crate::graph::SourceLocation {
            file: b_file.clone(),
            line: 1,
        };
        let loc_spec = crate::graph::SourceLocation {
            file: pkg_spec_file.clone(),
            line: 1,
        };

        let mut graph = CodeGraph::new();
        let proc_a = graph.add_node(Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("s".to_string()),
                package: None,
                name: "proc_a".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc_a.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::from(vec![crate::graph::ProcedureBodySql {
                sql_text: "SELECT id FROM t_a FOR UPDATE".to_string(),
                kind: "SELECT".to_string(),
                line: Some(3),
            }]),
        });
        let proc_b = graph.add_node(Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("s".to_string()),
                package: None,
                name: "proc_b".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc_b.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::from(vec![crate::graph::ProcedureBodySql {
                sql_text: "SELECT name FROM t_b FOR SHARE".to_string(),
                kind: "SELECT".to_string(),
                line: Some(3),
            }]),
        });
        let table_a = graph.add_node(Node::Table {
            schema: Some("s".to_string()),
            name: "t_a".to_string(),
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
        });
        let pkg_demo = graph.add_node(Node::Package {
            schema: Some("s".to_string()),
            name: "pkg_demo".to_string(),
            location: loc_spec.clone(),
        });
        let proc_pkg = graph.add_node(Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("s".to_string()),
                package: Some("pkg_demo".to_string()),
                name: "p_inner".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc_a.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        });
        let builtin_substr = graph.add_node(Node::BuiltinFunction {
            name: "substr".to_string(),
            category: "String".to_string(),
            domain: "SQL".to_string(),
            location: loc_a.clone(),
        });
        let orphan_unresolved = graph.add_node(Node::Unresolved {
            raw_expr: Box::new("only_from_a".to_string()),
            context: Box::new("proc:s.proc_a".to_string()),
        });
        let orphan_implicit_tbl = graph.add_node(Node::Table {
            schema: Some("s".to_string()),
            name: "only_from_a_tbl".to_string(),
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
        });

        graph.add_edge(pkg_demo, proc_pkg, crate::graph::Edge::ContainsRoutine);
        graph.add_edge(
            proc_b,
            proc_a,
            crate::graph::Edge::DirectCall {
                scope: crate::graph::CallScope::External,
                location: loc_b.clone(),
            },
        );
        graph.add_edge(
            proc_b,
            table_a,
            crate::graph::Edge::TableAccess {
                flow_kind: crate::graph::DataFlowKind::DmlAccess,
                modes: crate::graph::AccessMode::Read,
                write_kinds: HashSet::new(),
                location: loc_b.clone(),
                column_analysis: crate::graph::ColumnDataSlot::Empty,
            },
        );
        graph.add_edge(
            proc_b,
            builtin_substr,
            crate::graph::Edge::UsesBuiltinFunction {
                location: loc_b.clone(),
            },
        );
        graph.add_edge(
            proc_a,
            orphan_unresolved,
            crate::graph::Edge::DirectCall {
                scope: crate::graph::CallScope::External,
                location: loc_a.clone(),
            },
        );
        graph.add_edge(
            proc_a,
            orphan_implicit_tbl,
            crate::graph::Edge::TableAccess {
                flow_kind: crate::graph::DataFlowKind::DmlAccess,
                modes: crate::graph::AccessMode::Read,
                write_kinds: HashSet::new(),
                location: loc_a.clone(),
                column_analysis: crate::graph::ColumnDataSlot::Empty,
            },
        );

        let key_a = NodeKey::from_node(&graph[proc_a]).to_string();
        let key_b = NodeKey::from_node(&graph[proc_b]).to_string();

        let mut store = GraphStore::from_graph("inc-evict", graph);
        store.set_routine_parameters(HashMap::from([
            (key_a.clone(), vec![param("p_a")]),
            (key_b.clone(), vec![param("p_b")]),
        ]));

        let dirty = HashSet::from([PathBuf::from("a.sql")]);
        let snapshot = store.prepare_incremental_update(&dirty);

        // Package peer expansion: modifying a.sql (package body) must also include pkg_spec.sql.
        assert!(snapshot
            .expanded_evict_paths
            .contains(&PathBuf::from("a.sql")));
        assert!(snapshot
            .expanded_evict_paths
            .contains(&PathBuf::from("pkg_spec.sql")));

        // Surviving nodes: proc_b and shared BuiltinFunction("substr") only.
        assert_eq!(snapshot.graph.node_count(), 2);
        assert!(snapshot
            .graph
            .node_weights()
            .any(|n| matches!(n, Node::Procedure { id, .. } if id.name == "proc_b")));
        assert!(snapshot
            .graph
            .node_weights()
            .any(|n| matches!(n, Node::BuiltinFunction { name, .. } if name == "substr")));

        // Incoming boundary edges from proc_b -> proc_a and proc_b -> table_a must be stashed.
        assert_eq!(snapshot.stashed_edges.len(), 2);
        assert!(snapshot
            .stashed_edges
            .iter()
            .any(|e| matches!(e.edge, crate::graph::Edge::DirectCall { .. })));
        assert!(snapshot
            .stashed_edges
            .iter()
            .any(|e| matches!(e.edge, crate::graph::Edge::TableAccess { .. })));

        // Routine side-tables keep proc_b and evict proc_a.
        assert!(!snapshot.routine_parameters.contains_key(&key_a));
        assert!(snapshot.routine_parameters.contains_key(&key_b));

        // Preserved SQL/lock indexes retain proc_b (FOR SHARE) and drop proc_a (FOR UPDATE).
        assert_eq!(snapshot.preserved_indexes.lock_clauses.len(), 1);
        assert!(snapshot
            .preserved_indexes
            .lock_clauses
            .contains_key("for_share"));
        assert!(!snapshot
            .preserved_indexes
            .lock_clauses
            .contains_key("for_update"));
        assert_eq!(snapshot.preserved_indexes.sql_fingerprints.len(), 1);

        // Rebuilding store incrementally remaps preserved indexes to new NodeIndex and indexes only reindexed files.
        let mut updated_graph = snapshot.graph;
        updated_graph.add_node(Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("s".to_string()),
                package: None,
                name: "proc_a_v2".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: loc_a,
            partial: false,
            body_sql: crate::graph::BodySqlSlot::from(vec![crate::graph::ProcedureBodySql {
                sql_text: "SELECT id FROM t_a_v2 FOR NO KEY UPDATE".to_string(),
                kind: "SELECT".to_string(),
                line: Some(3),
            }]),
        });
        let reindexed = HashSet::from([PathBuf::from("a.sql")]);
        let rebuilt = GraphStore::from_incremental_graph(
            "inc-evict",
            updated_graph,
            snapshot.preserved_indexes,
            &reindexed,
            snapshot.procedure_predicates,
            snapshot.routine_parameters,
            snapshot.manifest,
        );
        assert!(rebuilt.lock_clause_index().contains_key("for_share"));
        assert!(rebuilt
            .lock_clause_index()
            .contains_key("for_no_key_update"));
        assert!(!rebuilt.lock_clause_index().contains_key("for_update"));
        assert_eq!(rebuilt.sql_fingerprint_index().len(), 2);
        // Every NodeIndex stored in lock_clause_index must point to the right surviving node.
        for entries in rebuilt.lock_clause_index().values() {
            for (idx, display) in entries {
                assert_eq!(
                    NodeKey::from_node(&rebuilt.graph()[*idx]).to_string(),
                    *display
                );
            }
        }
    }

    #[cfg(feature = "search-sql-v2")]
    mod search_sql_v2 {
        use super::*;
        use std::path::PathBuf;
        use std::sync::Arc;

        // --- P0: Token normalization ---

        #[test]
        fn sql_comments_stripped_before_matching() {
            assert!(
                sql_text_matches(
                    "SELECT * FROM users -- get all users\nWHERE id = 1",
                    "select * from users where id = ?",
                ),
                "SQL line comments should be stripped before matching"
            );
        }

        #[test]
        fn sql_block_comments_stripped() {
            assert!(
                sql_text_matches(
                    "SELECT /* comment */ * FROM users WHERE id = 1",
                    "select * from users where id = ?",
                ),
                "Block comments should be stripped before matching"
            );
        }

        #[test]
        fn string_literals_unified_to_wildcard() {
            assert!(
                sql_text_matches(
                    "SELECT * FROM users WHERE status = 'ACTIVE'",
                    "select * from users where status = ?",
                ),
                "String literals should be normalized to ? for matching"
            );
        }

        #[test]
        fn number_literals_unified_to_wildcard() {
            assert!(
                sql_text_matches(
                    "SELECT * FROM users WHERE age > 18",
                    "select * from users where age > ?",
                ),
                "Number literals should be normalized to ? for matching"
            );
        }

        #[test]
        fn trailing_semicolon_ignored() {
            assert!(
                sql_text_matches("SELECT * FROM users;", "select * from users"),
                "Trailing semicolons should not prevent matching"
            );
        }

        #[test]
        fn where_one_equals_one_removed() {
            assert!(
                sql_text_matches(
                    "SELECT * FROM users WHERE 1=1 AND id = ?",
                    "select * from users where id = ?",
                ),
                "WHERE 1=1 pattern should be stripped for matching"
            );
        }

        // --- P0: Scoring and ranking (search_by_sql_scored) ---

        #[test]
        #[ignore = "placeholder for future search_by_sql_scored API"]
        fn search_by_sql_returns_scored_results() {
            let mut graph = CodeGraph::new();
            graph.add_node(make_mapper_node(
                "dao",
                "exactMatch",
                Some("SELECT * FROM users WHERE id = ?"),
            ));
            graph.add_node(make_mapper_node(
                "dao",
                "partialMatch",
                Some("SELECT * FROM users WHERE id = ? AND name = ?"),
            ));
            graph.add_node(make_mapper_node(
                "dao",
                "differentTable",
                Some("SELECT * FROM orders WHERE id = ?"),
            ));
            let store = GraphStore::from_graph("test", graph);

            // search_by_sql_scored should return scored results
            // Placeholder: use existing search_by_sql until scored version exists
            let results = store.search_by_sql("select * from users where id = ?");
            assert_eq!(results.len(), 2, "should match 2 SQL nodes (users table)");

            // When search_by_sql_scored is implemented:
            // exact match should score higher than partial
            // exact.score should be >= 0.8
        }

        #[test]
        fn search_by_sql_exact_match_is_first_result() {
            let mut graph = CodeGraph::new();
            graph.add_node(make_mapper_node(
                "dao",
                "q",
                Some("SELECT id, name FROM users WHERE status = 'ACTIVE'"),
            ));
            let store = GraphStore::from_graph("test", graph);

            let results = store.search_by_sql("select id, name from users where status = 'active'");
            assert_eq!(results.len(), 1);
            // When scored: score should be >= 0.95, match_method should be "exact"
        }

        #[test]
        #[ignore = "placeholder for future search_by_sql_scored API"]
        fn search_by_sql_results_sorted_by_relevance() {
            let mut graph = CodeGraph::new();
            graph.add_node(make_mapper_node(
                "dao",
                "exact",
                Some("SELECT * FROM users WHERE id = ?"),
            ));
            graph.add_node(make_mapper_node(
                "dao",
                "similar",
                Some("SELECT * FROM users WHERE id = ? AND status = ?"),
            ));
            graph.add_node(make_mapper_node(
                "dao",
                "vague",
                Some("SELECT id FROM users"),
            ));
            let store = GraphStore::from_graph("test", graph);

            let results = store.search_by_sql("select * from users where id = ?");
            assert!(results.len() >= 2);
            // When scored: results should be sorted by score descending
        }

        // --- P1: Jaccard fallback ---

        #[test]
        fn similar_sql_matched_by_token_similarity() {
            let mut graph = CodeGraph::new();
            graph.add_node(make_mapper_node(
                "dao",
                "findUsers",
                Some("SELECT name, email, id FROM users WHERE status = 'ACTIVE'"),
            ));
            let store = GraphStore::from_graph("test", graph);

            // Currently fails: column order differs, substring match misses
            let results =
                store.search_by_sql("select id, name, email from users where status = 'active'");
            assert_eq!(
                results.len(),
                1,
                "column-reordered SQL should match via token similarity"
            );
        }

        #[test]
        fn slightly_different_sql_matched() {
            let mut graph = CodeGraph::new();
            graph.add_node(make_mapper_node(
                "dao",
                "find",
                Some("SELECT id, name FROM users WHERE status = 'ACTIVE' AND dept = 'IT'"),
            ));
            let store = GraphStore::from_graph("test", graph);

            // Currently passes via substring match already
            let results = store.search_by_sql("select id, name from users where status = 'active'");
            assert_eq!(results.len(), 1, "SQL with extra condition should match");
        }

        #[test]
        fn dissimilar_sql_not_matched() {
            let mut graph = CodeGraph::new();
            graph.add_node(make_mapper_node(
                "dao",
                "insert",
                Some("INSERT INTO orders (id, total) VALUES (?, ?)"),
            ));
            let store = GraphStore::from_graph("test", graph);

            let results = store.search_by_sql("select * from users where id = ?");
            assert!(results.is_empty(), "dissimilar SQL should not match");
        }

        // --- P1: Cross-type search ---

        #[test]
        fn search_by_sql_does_not_search_views() {
            let mut graph = CodeGraph::new();
            graph.add_node(make_view_node("v_active_users", Some("public")));
            let store = GraphStore::from_graph("test", graph);

            let results = store.search_by_sql("from users where status");
            assert!(
                results.is_empty(),
                "search_by_sql currently does not search View nodes"
            );
        }

        #[test]
        fn search_by_sql_covers_mapper_and_javasql() {
            let mut graph = CodeGraph::new();
            graph.add_node(make_mapper_node("dao", "find", Some("SELECT * FROM users")));
            graph.add_node(make_javasql_node(
                Some("Svc"),
                Some("query"),
                Some("SELECT * FROM orders"),
            ));
            let store = GraphStore::from_graph("test", graph);

            assert_eq!(store.search_by_sql("select * from users").len(), 1);
            assert_eq!(store.search_by_sql("select * from orders").len(), 1);
        }

        #[test]
        fn search_by_sql_finds_procedure_body_sql() {
            let mut graph = CodeGraph::new();
            graph.add_node(crate::graph::Node::Procedure {
                id: crate::graph::RoutineId {
                    schema: None,
                    package: None,
                    name: "get_users".to_string(),
                    kind: crate::graph::RoutineKind::Procedure,
                },
                location: crate::graph::SourceLocation {
                    file: Arc::new(PathBuf::from("test.sql")),
                    line: 1,
                },
                partial: false,
                body_sql: crate::graph::BodySqlSlot::from(vec![crate::graph::ProcedureBodySql {
                    sql_text: "SELECT * FROM t_users WHERE status = 'ACTIVE'".to_string(),
                    kind: "SELECT".to_string(),
                    line: Some(3),
                }]),
            });
            let store = GraphStore::from_graph("test", graph);
            let results = store.search_by_sql("select * from t_users where status");
            assert_eq!(results.len(), 1);
            assert!(results[0].1.contains("get_users"));
        }

        #[test]
        fn search_by_sql_finds_function_body_sql() {
            let mut graph = CodeGraph::new();
            graph.add_node(crate::graph::Node::Function {
                id: crate::graph::RoutineId {
                    schema: None,
                    package: None,
                    name: "count_orders".to_string(),
                    kind: crate::graph::RoutineKind::Function,
                },
                location: crate::graph::SourceLocation {
                    file: Arc::new(PathBuf::from("test.sql")),
                    line: 1,
                },
                partial: false,
                body_sql: crate::graph::BodySqlSlot::from(vec![crate::graph::ProcedureBodySql {
                    sql_text: "SELECT COUNT(*) FROM t_orders".to_string(),
                    kind: "SELECT".to_string(),
                    line: Some(3),
                }]),
            });
            let store = GraphStore::from_graph("test", graph);
            let results = store.search_by_sql("select count(*) from t_orders");
            assert_eq!(results.len(), 1);
            assert!(results[0].1.contains("count_orders"));
        }

        #[test]
        fn search_by_sql_proc_multiple_sqls_match_one() {
            let mut graph = CodeGraph::new();
            graph.add_node(crate::graph::Node::Procedure {
                id: crate::graph::RoutineId {
                    schema: None,
                    package: None,
                    name: "process".to_string(),
                    kind: crate::graph::RoutineKind::Procedure,
                },
                location: crate::graph::SourceLocation {
                    file: Arc::new(PathBuf::from("test.sql")),
                    line: 1,
                },
                partial: false,
                body_sql: crate::graph::BodySqlSlot::from(vec![
                    crate::graph::ProcedureBodySql {
                        sql_text: "UPDATE t_orders SET status = 'DONE'".to_string(),
                        kind: "UPDATE".to_string(),
                        line: Some(3),
                    },
                    crate::graph::ProcedureBodySql {
                        sql_text: "INSERT INTO t_log(msg) VALUES('done')".to_string(),
                        kind: "INSERT".to_string(),
                        line: Some(4),
                    },
                ]),
            });
            let store = GraphStore::from_graph("test", graph);
            let results = store.search_by_sql("insert into t_log");
            assert_eq!(results.len(), 1);
        }

        #[test]
        fn search_by_sql_proc_rejects_unrelated() {
            let mut graph = CodeGraph::new();
            graph.add_node(crate::graph::Node::Procedure {
                id: crate::graph::RoutineId {
                    schema: None,
                    package: None,
                    name: "reader".to_string(),
                    kind: crate::graph::RoutineKind::Procedure,
                },
                location: crate::graph::SourceLocation {
                    file: Arc::new(PathBuf::from("test.sql")),
                    line: 1,
                },
                partial: false,
                body_sql: crate::graph::BodySqlSlot::from(vec![crate::graph::ProcedureBodySql {
                    sql_text: "SELECT * FROM t_users".to_string(),
                    kind: "SELECT".to_string(),
                    line: Some(3),
                }]),
            });
            let store = GraphStore::from_graph("test", graph);
            let results = store.search_by_sql("insert into t_orders");
            assert!(results.is_empty());
        }

        // --- SQL fingerprint index ---

        #[test]
        fn fingerprint_index_built_for_mapper_sql() {
            let mut graph = CodeGraph::new();
            graph.add_node(make_mapper_node(
                "dao",
                "findById",
                Some("SELECT * FROM users WHERE id = __XML_PARAM_id__"),
            ));
            let store = GraphStore::from_graph("test", graph);

            // The fingerprint index should have at least one entry
            assert!(!store.sql_fingerprint_index().is_empty());
        }

        #[test]
        fn fingerprint_index_built_for_javasql() {
            let mut graph = CodeGraph::new();
            graph.add_node(make_javasql_node(
                Some("Svc"),
                Some("query"),
                Some("SELECT * FROM orders WHERE status = 'ACTIVE'"),
            ));
            let store = GraphStore::from_graph("test", graph);

            assert!(!store.sql_fingerprint_index().is_empty());
        }

        #[test]
        fn fingerprint_fast_path_hits_exact_match() {
            let mut graph = CodeGraph::new();
            graph.add_node(make_mapper_node(
                "dao",
                "findById",
                Some("SELECT * FROM users WHERE id = __XML_PARAM_id__"),
            ));
            let store = GraphStore::from_graph("test", graph);

            // Searching by SQL should find it via fingerprint fast-path
            let results = store.search_by_sql("SELECT * FROM users WHERE id = ?");
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].1, "mapper:dao.findById");
        }

        #[test]
        fn fingerprint_miss_falls_back_to_matching() {
            let mut graph = CodeGraph::new();
            graph.add_node(make_mapper_node(
                "dao",
                "findById",
                Some("SELECT * FROM users WHERE id = __XML_PARAM_id__ AND status = 'ACTIVE'"),
            ));
            let store = GraphStore::from_graph("test", graph);

            // Partial query won't match fingerprint, but should match via fallback
            let results = store.search_by_sql("from users where id");
            assert_eq!(results.len(), 1);
        }

        #[test]
        fn fingerprint_index_empty_for_graph_without_sql() {
            let mut graph = CodeGraph::new();
            graph.add_node(make_mapper_node("dao", "findById", None));
            let store = GraphStore::from_graph("test", graph);

            assert!(store.sql_fingerprint_index().is_empty());
        }

        #[test]
        fn enrich_fingerprint_index_adds_variant_sqls() {
            let mut graph = CodeGraph::new();
            let idx = graph.add_node(make_mapper_node(
                "dao",
                "dynamicQuery",
                Some("SELECT * FROM users WHERE 1=1"),
            ));
            let mut store = GraphStore::from_graph("test", graph);

            // Before enrichment, only the flat_sql fingerprint exists
            let before_count = store.sql_fingerprint_index().len();

            // Enrich with a variant SQL
            let mut variant_map = std::collections::HashMap::new();
            variant_map.insert(
                "dao.dynamicQuery".to_string(),
                vec![
                    "SELECT * FROM users WHERE 1=1 AND status = ?".to_string(),
                    "SELECT * FROM users WHERE 1=1 AND name = ?".to_string(),
                ],
            );
            store.enrich_fingerprint_index_with_variants(&variant_map);

            // After enrichment, more fingerprints should exist
            let after_count = store.sql_fingerprint_index().len();
            assert!(
                after_count > before_count,
                "expected more fingerprints after enrichment, got {} before, {} after",
                before_count,
                after_count
            );
        }

        #[test]
        fn enriched_variant_searchable_via_fast_path() {
            let mut graph = CodeGraph::new();
            let idx = graph.add_node(make_mapper_node(
                "dao",
                "search",
                Some("SELECT * FROM users WHERE 1=1"),
            ));
            let mut store = GraphStore::from_graph("test", graph);

            // Enrich with variant SQL
            let mut variant_map = std::collections::HashMap::new();
            variant_map.insert(
                "dao.search".to_string(),
                vec!["SELECT * FROM users WHERE 1=1 AND status = __XML_PARAM_status__".to_string()],
            );
            store.enrich_fingerprint_index_with_variants(&variant_map);

            // The variant should be findable via search_by_sql (fingerprint fast-path)
            let results = store.search_by_sql("SELECT * FROM users WHERE 1=1 AND status = ?");
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].1, "mapper:dao.search");
        }

        // --- SQL fingerprint index: backward compatibility ---

        #[test]
        fn fingerprint_bincode_roundtrip_preserves_index() {
            let dir = TempDir::new().unwrap();
            let mut graph = CodeGraph::new();
            graph.add_node(make_mapper_node(
                "dao",
                "findById",
                Some("SELECT * FROM users WHERE id = __XML_PARAM_id__"),
            ));
            let mut store = GraphStore::from_graph("test", graph);

            assert!(!store.sql_fingerprint_index().is_empty());
            let fp_count = store.sql_fingerprint_index().len();

            let path = dir.path().join("test.bincode");
            store.save_bincode(&path).unwrap();
            let loaded = GraphStore::load_bincode(&path).unwrap();

            assert_eq!(loaded.sql_fingerprint_index().len(), fp_count);
            // Fast-path should still work after round-trip
            let results = loaded.search_by_sql("SELECT * FROM users WHERE id = ?");
            assert_eq!(results.len(), 1);
        }

        #[test]
        fn fingerprint_backward_compat_empty_index_fallback() {
            let mut graph = CodeGraph::new();
            graph.add_node(make_mapper_node(
                "dao",
                "findById",
                Some("SELECT * FROM users WHERE id = __XML_PARAM_id__"),
            ));
            let mut store = GraphStore::from_graph("test", graph);

            // Simulate old cache: manually clear the fingerprint index
            store.sql_fingerprint_index.clear();

            // search_by_sql should still work via fallback (PreparedQuery)
            let results = store.search_by_sql("SELECT * FROM users WHERE id = ?");
            assert_eq!(results.len(), 1);
        }

        // --- SQL fingerprint index: index rebuild ---

        #[test]
        fn fingerprint_index_rebuilt_by_ensure_consistency() {
            let mut graph = CodeGraph::new();
            graph.add_node(make_mapper_node(
                "dao",
                "find",
                Some("SELECT * FROM users WHERE status = 'ACTIVE'"),
            ));
            let mut store = GraphStore::from_graph("test", graph);

            assert!(!store.sql_fingerprint_index().is_empty());
            let fp_before = store.sql_fingerprint_index().clone();

            // Clear core secondary indexes AND fingerprint index
            store.node_summaries.clear();
            store.name_index.clear();
            store.type_tag_index.clear();
            store.sql_fingerprint_index.clear();

            assert!(store.sql_fingerprint_index().is_empty());

            // ensure_consistency rebuilds all indexes including fingerprint index
            store.ensure_consistency();

            // Core indexes are rebuilt
            assert!(!store.node_summaries.is_empty());
            assert!(!store.name_index.is_empty());

            // Fingerprint index is also rebuilt
            assert!(!store.sql_fingerprint_index().is_empty());
            assert_eq!(store.sql_fingerprint_index().len(), fp_before.len());
        }

        // --- SQL fingerprint index: multi-hit scenarios ---

        #[test]
        fn fingerprint_multiple_mappers_same_sql() {
            let mut graph = CodeGraph::new();
            graph.add_node(make_mapper_node(
                "dao",
                "findActive",
                Some("SELECT * FROM users WHERE status = 'ACTIVE'"),
            ));
            graph.add_node(make_mapper_node(
                "dao",
                "findActiveCopy",
                Some("SELECT * FROM users WHERE status = 'ACTIVE'"),
            ));
            let store = GraphStore::from_graph("test", graph);

            // Same SQL → same fingerprint → both in same bucket
            let results = store.search_by_sql("SELECT * FROM users WHERE status = ?");
            assert_eq!(
                results.len(),
                2,
                "both mappers with identical SQL should be found"
            );

            let keys: Vec<&str> = results.iter().map(|(_, k, _)| k.as_str()).collect();
            assert!(keys.contains(&"mapper:dao.findActive"));
            assert!(keys.contains(&"mapper:dao.findActiveCopy"));
        }

        #[test]
        fn fingerprint_mixed_mapper_and_javasql() {
            let mut graph = CodeGraph::new();
            graph.add_node(make_mapper_node(
                "dao",
                "findUser",
                Some("SELECT * FROM users WHERE id = __XML_PARAM_id__"),
            ));
            graph.add_node(make_javasql_node(
                Some("UserService"),
                Some("getOrders"),
                Some("SELECT * FROM orders WHERE user_id = ?"),
            ));
            let store = GraphStore::from_graph("test", graph);

            assert_eq!(store.sql_fingerprint_index().len(), 2);
            assert_eq!(
                store
                    .search_by_sql("SELECT * FROM users WHERE id = ?")
                    .len(),
                1
            );
            assert_eq!(
                store
                    .search_by_sql("SELECT * FROM orders WHERE user_id = ?")
                    .len(),
                1
            );
        }

        #[test]
        fn fingerprint_no_results_for_unrelated_query() {
            let mut graph = CodeGraph::new();
            graph.add_node(make_mapper_node(
                "dao",
                "findUser",
                Some("SELECT * FROM users WHERE id = __XML_PARAM_id__"),
            ));
            let store = GraphStore::from_graph("test", graph);

            let results = store.search_by_sql("DELETE FROM products WHERE category = ?");
            assert!(results.is_empty());
        }

        // --- SQL fingerprint index: enrich edge cases ---

        #[test]
        fn enrich_empty_variant_map_no_crash() {
            let mut graph = CodeGraph::new();
            graph.add_node(make_mapper_node("dao", "find", Some("SELECT 1")));
            let mut store = GraphStore::from_graph("test", graph);

            let empty_map: HashMap<String, Vec<String>> = HashMap::new();
            store.enrich_fingerprint_index_with_variants(&empty_map);

            // No crash, fingerprint count unchanged
            assert_eq!(store.sql_fingerprint_index().len(), 1);
        }

        #[test]
        fn enrich_skips_non_mapper_node_index() {
            let mut graph = CodeGraph::new();
            // Add a procedure node (not a mapper)
            let proc_idx = graph.add_node(make_proc(Some("public"), None, "do_work"));
            let mut store = GraphStore::from_graph("test", graph);

            let before_count = store.sql_fingerprint_index().len();

            // Try to enrich with a non-mapper NodeIndex
            let mut variant_map = HashMap::new();
            variant_map.insert("nonexistent.key".to_string(), vec!["SELECT 1".to_string()]);
            store.enrich_fingerprint_index_with_variants(&variant_map);

            // Should be skipped — no new entries
            assert_eq!(store.sql_fingerprint_index().len(), before_count);
        }

        #[test]
        fn enrich_variant_sql_same_as_primary_adds_to_bucket() {
            let mut graph = CodeGraph::new();
            let idx = graph.add_node(make_mapper_node(
                "dao",
                "search",
                Some("SELECT * FROM users"),
            ));
            let mut store = GraphStore::from_graph("test", graph);

            // Primary SQL already fingerprinted
            let results_before = store.search_by_sql("SELECT * FROM users");
            assert_eq!(results_before.len(), 1);

            // Enrich with the SAME SQL as a variant
            let mut variant_map = HashMap::new();
            variant_map.insert(
                "dao.search".to_string(),
                vec!["SELECT * FROM users".to_string()],
            );
            store.enrich_fingerprint_index_with_variants(&variant_map);

            // Same fingerprint, but now 2 entries in the bucket
            let results_after = store.search_by_sql("SELECT * FROM users");
            assert_eq!(results_after.len(), 2, "duplicate variant adds to bucket");
        }

        #[test]
        fn enrich_multiple_variants_for_same_node() {
            let mut graph = CodeGraph::new();
            let idx = graph.add_node(make_mapper_node(
                "dao",
                "dynamicSearch",
                Some("SELECT * FROM users WHERE 1=1"),
            ));
            let mut store = GraphStore::from_graph("test", graph);

            let mut variant_map = HashMap::new();
            variant_map.insert(
                "dao.dynamicSearch".to_string(),
                vec![
                    "SELECT * FROM users WHERE 1=1 AND status = ?".to_string(),
                    "SELECT * FROM users WHERE 1=1 AND role = ?".to_string(),
                    "SELECT * FROM users WHERE 1=1 AND dept = ?".to_string(),
                ],
            );
            store.enrich_fingerprint_index_with_variants(&variant_map);

            // All 3 variants + 1 primary = 4 findable SQLs
            assert_eq!(
                store
                    .search_by_sql("SELECT * FROM users WHERE 1=1 AND status = ?")
                    .len(),
                1
            );
            assert_eq!(
                store
                    .search_by_sql("SELECT * FROM users WHERE 1=1 AND role = ?")
                    .len(),
                1
            );
            assert_eq!(
                store
                    .search_by_sql("SELECT * FROM users WHERE 1=1 AND dept = ?")
                    .len(),
                1
            );
        }

        // --- SQL fingerprint index: SQL complexity ---

        #[test]
        fn fingerprint_multi_table_join() {
            let mut graph = CodeGraph::new();
            graph.add_node(make_mapper_node(
                "mapper",
                "getUserWithOrders",
                Some(
                    "SELECT u.id, u.name, o.total \
                     FROM users u \
                     JOIN orders o ON u.id = o.user_id \
                     WHERE u.status = __XML_PARAM_status__ \
                     AND o.created > __XML_PARAM_date__",
                ),
            ));
            let store = GraphStore::from_graph("test", graph);

            let results = store.search_by_sql(
                "SELECT u.id, u.name, o.total FROM users u JOIN orders o ON u.id = o.user_id WHERE u.status = ? AND o.created > ?"
            );
            assert_eq!(results.len(), 1);
        }

        #[test]
        fn fingerprint_subquery() {
            let mut graph = CodeGraph::new();
            graph.add_node(make_mapper_node(
                "mapper",
                "findRecent",
                Some(
                    "SELECT * FROM orders WHERE user_id IN \
                     (SELECT id FROM users WHERE status = __XML_PARAM_status__)",
                ),
            ));
            let store = GraphStore::from_graph("test", graph);

            let results = store.search_by_sql(
                "SELECT * FROM orders WHERE user_id IN (SELECT id FROM users WHERE status = ?)",
            );
            assert_eq!(results.len(), 1);
        }

        #[test]
        fn fingerprint_case_when_expression() {
            let mut graph = CodeGraph::new();
            graph.add_node(make_mapper_node(
                "mapper",
                "categorize",
                Some(
                    "SELECT id, \
                     CASE WHEN score >= 90 THEN 'A' \
                          WHEN score >= 80 THEN 'B' \
                          ELSE 'C' END AS grade \
                     FROM students \
                     WHERE class_id = __XML_PARAM_classId__",
                ),
            ));
            let store = GraphStore::from_graph("test", graph);

            let results = store.search_by_sql(
                "SELECT id, CASE WHEN score >= ? THEN ? WHEN score >= ? THEN ? ELSE ? END AS grade FROM students WHERE class_id = ?"
            );
            assert_eq!(results.len(), 1);
        }

        #[test]
        fn fingerprint_group_by_having() {
            let mut graph = CodeGraph::new();
            graph.add_node(make_mapper_node(
                "mapper",
                "salesReport",
                Some(
                    "SELECT region, SUM(amount) as total \
                     FROM sales \
                     WHERE year = __XML_PARAM_year__ \
                     GROUP BY region \
                     HAVING SUM(amount) > __XML_PARAM_threshold__",
                ),
            ));
            let store = GraphStore::from_graph("test", graph);

            let results = store.search_by_sql(
                "SELECT region, SUM(amount) as total FROM sales WHERE year = ? GROUP BY region HAVING SUM(amount) > ?"
            );
            assert_eq!(results.len(), 1);
        }

        #[test]
        fn fingerprint_update_with_set() {
            let mut graph = CodeGraph::new();
            graph.add_node(make_mapper_node(
                "mapper",
                "updateStatus",
                Some(
                    "UPDATE users \
                     SET status = __XML_PARAM_status__, updated_at = __XML_PARAM_now__ \
                     WHERE id = __XML_PARAM_id__",
                ),
            ));
            let store = GraphStore::from_graph("test", graph);

            let results =
                store.search_by_sql("UPDATE users SET status = ?, updated_at = ? WHERE id = ?");
            assert_eq!(results.len(), 1);
        }

        #[test]
        fn fingerprint_delete_with_conditions() {
            let mut graph = CodeGraph::new();
            graph.add_node(make_mapper_node(
                "mapper",
                "cleanOld",
                Some(
                    "DELETE FROM logs \
                     WHERE created < __XML_PARAM_cutoff__ \
                     AND level = __XML_PARAM_level__",
                ),
            ));
            let store = GraphStore::from_graph("test", graph);

            let results = store.search_by_sql("DELETE FROM logs WHERE created < ? AND level = ?");
            assert_eq!(results.len(), 1);
        }

        #[test]
        fn fingerprint_insert_with_values() {
            let mut graph = CodeGraph::new();
            graph.add_node(make_mapper_node(
                "mapper",
                "insertUser",
                Some(
                    "INSERT INTO users (name, email, status) \
                     VALUES (__XML_PARAM_name__, __XML_PARAM_email__, 'ACTIVE')",
                ),
            ));
            let store = GraphStore::from_graph("test", graph);

            let results =
                store.search_by_sql("INSERT INTO users (name, email, status) VALUES (?, ?, ?)");
            assert_eq!(results.len(), 1);
        }

        #[test]
        fn fingerprint_xml_raw_placeholder() {
            let mut graph = CodeGraph::new();
            graph.add_node(make_mapper_node(
                "mapper",
                "dynamicSort",
                Some(
                    "SELECT * FROM users \
                     WHERE status = __XML_PARAM_status__ \
                     ORDER BY __XML_RAW_sortColumn__",
                ),
            ));
            let store = GraphStore::from_graph("test", graph);

            // __XML_RAW_*__ is also replaced with ? in normalize_for_matching
            let results = store.search_by_sql("SELECT * FROM users WHERE status = ? ORDER BY ?");
            assert_eq!(results.len(), 1);
        }

        #[test]
        fn fingerprint_where_one_equals_one_stripped() {
            let mut graph = CodeGraph::new();
            graph.add_node(make_mapper_node(
                "mapper",
                "search",
                Some("SELECT * FROM users WHERE 1=1 AND status = __XML_PARAM_status__"),
            ));
            let store = GraphStore::from_graph("test", graph);

            // normalize_for_matching strips "WHERE 1=1", so the fingerprint
            // should match a query without it
            let results = store.search_by_sql("SELECT * FROM users WHERE status = ?");
            assert_eq!(results.len(), 1);
        }

        #[test]
        fn fingerprint_comment_stripped() {
            let mut graph = CodeGraph::new();
            graph.add_node(make_mapper_node(
                "mapper",
                "findActive",
                Some("SELECT * FROM users /* active only */ WHERE status = 'ACTIVE'"),
            ));
            let store = GraphStore::from_graph("test", graph);

            // Comments are stripped in normalize_for_matching
            let results = store.search_by_sql("SELECT * FROM users WHERE status = ?");
            assert_eq!(results.len(), 1);
        }

        // --- SQL fingerprint index: integration (builder + store) ---

        #[test]
        fn fingerprint_integration_builder_structured_variants() {
            // Simulate what project/mod.rs does: build graph, create store, enrich
            let mut graph = CodeGraph::new();
            let mut _mapper_index: HashMap<String, petgraph::graph::NodeIndex> = HashMap::new();

            // Add a static mapper
            let static_idx = graph.add_node(make_mapper_node(
                "dao",
                "findById",
                Some("SELECT * FROM users WHERE id = __XML_PARAM_id__"),
            ));
            _mapper_index.insert("dao.findById".to_string(), static_idx);

            // Add a dynamic mapper (simulating what builder creates)
            let dynamic_idx = graph.add_node(make_mapper_node(
                "dao",
                "search",
                Some("SELECT * FROM users WHERE 1=1"),
            ));
            _mapper_index.insert("dao.search".to_string(), dynamic_idx);

            // Build store (primary fingerprints built here)
            let mut store = GraphStore::from_graph("test", graph);
            assert_eq!(store.sql_fingerprint_index().len(), 2);

            // Simulate variant expansion result from builder
            let mut variant_map = HashMap::new();
            variant_map.insert(
                "dao.search".to_string(),
                vec![
                    "SELECT * FROM users WHERE 1=1 AND status = __XML_PARAM_status__".to_string(),
                    "SELECT * FROM users WHERE 1=1 AND role = __XML_PARAM_role__".to_string(),
                    "SELECT * FROM users WHERE 1=1 AND dept = __XML_PARAM_dept__ AND status = __XML_PARAM_status__".to_string(),
                ],
            );
            store.enrich_fingerprint_index_with_variants(&variant_map);

            // Static mapper: found via primary fingerprint
            assert_eq!(
                store
                    .search_by_sql("SELECT * FROM users WHERE id = ?")
                    .len(),
                1
            );

            // Dynamic variants: found via enriched fingerprints
            assert_eq!(
                store
                    .search_by_sql("SELECT * FROM users WHERE 1=1 AND status = ?")
                    .len(),
                1
            );
            assert_eq!(
                store
                    .search_by_sql("SELECT * FROM users WHERE 1=1 AND role = ?")
                    .len(),
                1
            );
            assert_eq!(
                store
                    .search_by_sql("SELECT * FROM users WHERE 1=1 AND dept = ? AND status = ?")
                    .len(),
                1
            );

            // Original flat_sql still findable
            assert_eq!(
                store.search_by_sql("SELECT * FROM users WHERE 1=1").len(),
                1
            );
        }

        #[test]
        fn fingerprint_integration_roundtrip_with_variants() {
            let dir = TempDir::new().unwrap();

            let mut graph = CodeGraph::new();
            let idx = graph.add_node(make_mapper_node(
                "dao",
                "search",
                Some("SELECT * FROM users WHERE 1=1"),
            ));
            let mut store = GraphStore::from_graph("test", graph);

            let mut variant_map = HashMap::new();
            variant_map.insert(
                "dao.search".to_string(),
                vec!["SELECT * FROM users WHERE 1=1 AND status = __XML_PARAM_status__".to_string()],
            );
            store.enrich_fingerprint_index_with_variants(&variant_map);

            // Save + reload
            let path = dir.path().join("test.bincode");
            store.save_bincode(&path).unwrap();
            let loaded = GraphStore::load_bincode(&path).unwrap();

            // Both primary and variant fingerprints survive
            assert_eq!(
                loaded.search_by_sql("SELECT * FROM users WHERE 1=1").len(),
                1
            );
            assert_eq!(
                loaded
                    .search_by_sql("SELECT * FROM users WHERE 1=1 AND status = ?")
                    .len(),
                1
            );
        }
    }

    // ------------------------------------------------------------ Tier 4 4b-2 (§8)
    // From STORE_VERSION 18 every non-empty routine body lives in the records
    // container; these tests pin what callers may observe about that move.

    /// One routine node per `(name, fragments)` pair, bodies still inline the way a
    /// parse leaves them. `functions` are `Node::Function` instead of `Node::Procedure`.
    fn mixed_store(
        project: &str,
        procedures: &[(&str, &[&str])],
        functions: &[(&str, &[&str])],
    ) -> GraphStore {
        fn fragments_of(texts: &[&str]) -> crate::graph::BodySqlSlot {
            crate::graph::BodySqlSlot::from(
                texts
                    .iter()
                    .map(|sql| crate::graph::ProcedureBodySql {
                        sql_text: (*sql).to_string(),
                        kind: "SELECT".to_string(),
                        line: Some(2),
                    })
                    .collect::<Vec<_>>(),
            )
        }
        let mut graph = CodeGraph::new();
        for (name, texts) in procedures {
            graph.add_node(Node::Procedure {
                id: crate::graph::RoutineId {
                    schema: Some("app".to_string()),
                    package: None,
                    name: (*name).to_string(),
                    kind: crate::graph::RoutineKind::Procedure,
                },
                location: crate::graph::SourceLocation {
                    file: Arc::new(PathBuf::from(format!("{}.sql", name))),
                    line: 1,
                },
                partial: false,
                body_sql: fragments_of(texts),
            });
        }
        for (name, texts) in functions {
            graph.add_node(Node::Function {
                id: crate::graph::RoutineId {
                    schema: Some("app".to_string()),
                    package: None,
                    name: (*name).to_string(),
                    kind: crate::graph::RoutineKind::Function,
                },
                location: crate::graph::SourceLocation {
                    file: Arc::new(PathBuf::from(format!("{}.sql", name))),
                    line: 1,
                },
                partial: false,
                body_sql: fragments_of(texts),
            });
        }
        GraphStore::from_graph(project, graph)
    }

    fn sidecar_store(project: &str, bodies: &[(&str, &[&str])]) -> GraphStore {
        mixed_store(project, bodies, &[])
    }

    /// `(name, fragment texts)` for every routine, ordered by name so the same helper
    /// works before the flush, after it, and across a reload.
    fn bodies_of(store: &GraphStore) -> Vec<(String, Vec<String>)> {
        let mut out: Vec<(String, Vec<String>)> = store
            .graph()
            .node_indices()
            .filter_map(|idx| routine_name(store.graph(), idx).map(|name| (name, idx)))
            .map(|(name, idx)| {
                let texts = store
                    .node_body_sql(idx)
                    .expect("fixture bodies are readable")
                    .iter()
                    .map(|f| f.sql_text.clone())
                    .collect();
                (name, texts)
            })
            .collect();
        out.sort();
        out
    }

    /// `(name, fragment_count, total_bytes)` — the answers the graph must give on its
    /// own once the text is externalized.
    fn body_shape(store: &GraphStore) -> Vec<(String, usize, u64)> {
        let mut out: Vec<(String, usize, u64)> = store
            .graph()
            .node_indices()
            .filter_map(|idx| routine_name(store.graph(), idx).map(|name| (name, idx)))
            .map(|(name, idx)| {
                (
                    name,
                    store.body_sql_fragment_count(idx),
                    store.body_sql_total_bytes(idx),
                )
            })
            .collect();
        out.sort();
        out
    }

    fn routine_name(graph: &CodeGraph, idx: NodeIndex) -> Option<String> {
        match &graph[idx] {
            Node::Procedure { id, .. } | Node::Function { id, .. } => Some(id.name.clone()),
            _ => None,
        }
    }

    fn routine_index(store: &GraphStore, name: &str) -> NodeIndex {
        store
            .graph()
            .node_indices()
            .find(|&idx| routine_name(store.graph(), idx).as_deref() == Some(name))
            .unwrap_or_else(|| panic!("fixture has no routine {}", name))
    }

    #[test]
    fn should_keep_body_sql_accessor_equal_to_inline_across_sidecar() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("graph.bincode");
        let mut store = mixed_store(
            "sidecar-equal",
            &[
                ("p_alpha", &["SELECT a FROM t_a", "SELECT b FROM t_b"]),
                ("p_beta", &["SELECT c FROM t_c"]),
            ],
            &[("f_gamma", &["SELECT d FROM t_d"])],
        );
        let expected_bodies = bodies_of(&store);
        let expected_shape = body_shape(&store);
        assert_eq!(expected_bodies.len(), 3, "fixture carries three bodies");

        store.save_bincode(&path).unwrap();

        // The save moved all three bodies out of the graph...
        let meta = store
            .sidecar_meta()
            .expect("a store with bodies publishes a container");
        assert_eq!(meta.generation, 1);
        assert_eq!(meta.record_count, 3, "one record per body carrier");
        // ...without changing the answers the graph gives on its own, and without
        // reading a single record to do it...
        assert_eq!(body_shape(&store), expected_shape);
        assert_eq!(store.sidecar_reads(), 0, "shape getters must not hydrate");
        // ...while the accessor still returns exactly the inline fragments, now from
        // the container.
        assert_eq!(bodies_of(&store), expected_bodies);

        let loaded = GraphStore::load_bincode(&path).unwrap();
        assert_eq!(body_shape(&loaded), expected_shape);
        assert_eq!(bodies_of(&loaded), expected_bodies);
    }

    #[test]
    fn should_split_body_sql_into_records_sidecar_on_save() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("graph.bincode");
        let marker = "SELECT marker_zulu FROM t_marker";
        let mut store = sidecar_store(
            "sidecar-split",
            &[("p_marker", &[marker]), ("p_plain", &["SELECT 1"])],
        );

        store.save_bincode(&path).unwrap();

        let records_path = crate::graph::sidecar::records_sidecar_path(&path);
        assert!(records_path.exists(), "bodies land in their own file");
        let store_bytes = std::fs::read(&path).unwrap();
        let records_bytes = std::fs::read(&records_path).unwrap();
        assert!(
            !store_bytes
                .windows(marker.len())
                .any(|w| w == marker.as_bytes()),
            "the graph segment still carries body text"
        );
        assert!(records_bytes
            .windows(marker.len())
            .any(|w| w == marker.as_bytes()));
        assert_eq!(GraphStore::peek_version(&path), Some(STORE_VERSION));
        // The container is the only extra file; no writer temp survives the save.
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "unexpected temp files: {:?}",
            leftovers
        );
    }

    #[test]
    fn should_still_index_fingerprint_and_lock_clause_before_flush() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("graph.bincode");
        let mut store = sidecar_store(
            "eager-index",
            &[("p_locked", &["SELECT acct_id FROM accounts FOR UPDATE"])],
        );
        let fingerprints_before = store.sql_fingerprint_index().clone();
        let locks_before = store.lock_clause_index().clone();
        assert_eq!(
            fingerprints_before.len(),
            1,
            "the body was fingerprinted while still inline"
        );
        assert!(locks_before.contains_key("for_update"));

        store.save_bincode(&path).unwrap();
        let loaded = GraphStore::load_bincode(&path).unwrap();

        // Indexing happened before the flush, so both indexes persisted intact and a
        // reload needs no body reads to answer either indexed query path (§4.2).
        assert_eq!(loaded.sql_fingerprint_index(), &fingerprints_before);
        assert_eq!(loaded.lock_clause_index(), &locks_before);
        assert_eq!(loaded.sidecar_reads(), 0);
        assert_eq!(
            loaded
                .search_by_sql("SELECT acct_id FROM accounts FOR UPDATE")
                .len(),
            1
        );
        assert_eq!(
            loaded.sidecar_reads(),
            0,
            "indexed searches never touch the container"
        );
    }

    #[test]
    fn should_search_body_sql_after_sidecar_round_trip() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("graph.bincode");
        let mut store = sidecar_store(
            "scan",
            &[
                (
                    "p_orders",
                    &["SELECT order_id FROM orders WHERE status = 'OPEN'"],
                ),
                ("p_customers", &["SELECT name FROM customers"]),
            ],
        );
        let names = |hits: Vec<(NodeIndex, String, f64)>, store: &GraphStore| -> Vec<String> {
            let mut out: Vec<String> = hits
                .iter()
                .map(|(idx, _, _)| routine_name(store.graph(), *idx).unwrap_or_default())
                .collect();
            out.sort();
            out
        };
        let before = names(
            store.search_by_sql("select order_id from orders where status"),
            &store,
        );
        assert_eq!(before, vec!["p_orders".to_string()]);

        store.save_bincode(&path).unwrap();
        let loaded = GraphStore::load_bincode(&path).unwrap();

        // The substring scan reaches into the container for the bodies it tests and
        // answers exactly as it did while they were inline.
        let orders = names(
            loaded.search_by_sql("select order_id from orders where status"),
            &loaded,
        );
        assert_eq!(
            orders, before,
            "a search must survive the move to the container"
        );
        let customers = names(loaded.search_by_sql("select name from customers"), &loaded);
        assert_eq!(
            customers,
            vec!["p_customers".to_string()],
            "hydrating one body must not bleed into another"
        );
        // 4b-3 replaced the read-per-node strategy this assertion used to pin: the scan
        // still reaches the container, but as one sequential pass per slow-path query, so
        // it hydrates nothing. The second query above is an exact body fingerprint and is
        // answered from the index, hence one pass rather than two.
        assert_eq!(loaded.sidecar_scans(), 1, "慢路径整区一趟");
        assert_eq!(loaded.sidecar_reads(), 0, "扫描不算水合");
    }

    /// 4b-3：慢路径的读法从「每个存过一次定位读」换成「整区一趟」。这里同时钉三件事：
    /// 结果集与内联时逐字相同、Procedure 与 Function 交错时 zip 不错位、以及读法确实换了
    /// （零次水合、每次搜索恰好一趟扫描）。
    #[test]
    fn should_search_bodies_with_one_sequential_pass_instead_of_a_read_each() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("graph.bincode");
        let mut store = mixed_store(
            "seq-scan",
            &[
                (
                    "p_orders",
                    &["SELECT order_id FROM orders WHERE status = 'OPEN'"],
                ),
                (
                    "p_mixed",
                    &[
                        "SELECT 1 FROM dual",
                        "SELECT tag FROM audit WHERE tag = 'SEQ'",
                    ],
                ),
            ],
            &[(
                "f_customers",
                &["SELECT name FROM customers WHERE active = 1"],
            )],
        );
        let names = |hits: Vec<(NodeIndex, String, f64)>, graph: &CodeGraph| -> Vec<String> {
            let mut out: Vec<String> = hits
                .iter()
                .map(|(idx, _, _)| routine_name(graph, *idx).unwrap_or_default())
                .collect();
            out.sort();
            out
        };
        // 三条查询各指向不同位置的载体，zip 差一位就会报错名字。
        let probes: [(&str, &[&str]); 3] = [
            ("select order_id from orders", &["p_orders"]),
            ("select tag from audit", &["p_mixed"]),
            ("select name from customers", &["f_customers"]),
        ];
        for &(query, expected) in probes.iter() {
            assert_eq!(
                names(store.search_by_sql(query), store.graph()),
                expected.to_vec(),
                "inline fixture must answer before the sidecar is involved"
            );
        }

        store.save_bincode(&path).unwrap();
        let loaded = GraphStore::load_bincode(&path).unwrap();
        for &(query, expected) in probes.iter() {
            assert_eq!(
                names(loaded.search_by_sql(query), loaded.graph()),
                expected.to_vec(),
                "同一批查询走整区扫描必须给出和水合同样的命中"
            );
        }
        assert_eq!(
            loaded.sidecar_reads(),
            0,
            "顺序扫描不是逐条水合，counts 不能被它污染"
        );
        assert_eq!(
            loaded.sidecar_scans(),
            probes.len() as u64,
            "一次搜索一趟扫描，绝不是一存过一趟"
        );
    }

    /// 空 body 的存过不是载体，容器里没有它的记录。若扫描照例为它取一条，后面的载体
    /// 就会全体错位一位——命中的是别人的 body。这里钉住「扫描只为 Stored 载体前进」。
    #[test]
    fn should_not_let_a_bodyless_routine_shift_the_sequential_pass() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("graph.bincode");
        let mut store = mixed_store(
            "zip-align",
            &[
                ("p_a", &["SELECT aa FROM t_a WHERE x = 1"]),
                ("p_none", &[]),
                ("p_c", &["SELECT cc FROM t_c WHERE x = 1"]),
            ],
            &[
                ("f_none", &[]),
                ("f_d", &["SELECT dd FROM t_d WHERE x = 1"]),
            ],
        );
        store.save_bincode(&path).unwrap();
        let loaded = GraphStore::load_bincode(&path).unwrap();
        assert_eq!(
            loaded.sidecar_meta().map(|meta| meta.record_count),
            Some(3),
            "两个空 body 节点不该占容器位"
        );

        let names = |hits: Vec<(NodeIndex, String, f64)>| -> Vec<String> {
            let mut out: Vec<String> = hits
                .iter()
                .map(|(idx, _, _)| routine_name(loaded.graph(), *idx).unwrap_or_default())
                .collect();
            out.sort();
            out
        };
        assert_eq!(
            names(loaded.search_by_sql("select cc from t_c")),
            vec!["p_c".to_string()],
            "空 body 节点不得替后面的载体吃掉一条记录"
        );
        assert_eq!(
            names(loaded.search_by_sql("select dd from t_d")),
            vec!["f_d".to_string()],
            "Function 侧同样不得错位"
        );
        assert!(
            names(loaded.search_by_sql("select aa from t_a")).contains(&"p_a".to_string()),
            "第一个载体仍然命中"
        );
        assert_eq!(loaded.sidecar_reads(), 0, "对齐靠的是跳过，不是回退重读");
    }

    /// #209 注记 1：census 门（图中 `Stored` 载体数 == 容器 record_count）是唯一授权「节点序
    /// zip 区序」的守卫。放宽它（复审里的 `census → 恒放行` 变异）会让某个 `Stored` 载体错配到
    /// 邻居的记录——解码合法、却把别人的 body 当成自己的命中，静默返回错误存过。save→load 后
    /// 就地把一个 `Stored` 载体改回 `Inline` 制造真实不符，断言搜索落到逐条读（`scans == 0`）
    /// 且结果集仍等于按 `SidecarRef` 定位读的基准；再把最后一个也改回 `Inline` 覆盖「全内联」
    /// 的良性态（0 != 2），钉住它同样不开扫描。
    #[test]
    fn should_not_take_the_sequential_pass_when_the_census_disagrees() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("graph.bincode");
        let mut store = mixed_store(
            "census-desync",
            &[
                ("p_a", &["SELECT aa FROM t_a WHERE x = 1"]),
                ("p_b", &["SELECT bb FROM t_b WHERE x = 1"]),
            ],
            &[],
        );
        store.save_bincode(&path).unwrap();

        let names = |store: &GraphStore, hits: Vec<(NodeIndex, String, f64)>| -> Vec<String> {
            let mut out: Vec<String> = hits
                .iter()
                .map(|(idx, _, _)| routine_name(store.graph(), *idx).unwrap_or_default())
                .collect();
            out.sort();
            out
        };

        // 全新载入：载体数与容器记录数相等，才允许整区一趟、且零逐条水合。
        let mut ok = GraphStore::load_bincode(&path).unwrap();
        assert_eq!(
            names(&ok, ok.search_by_sql("select bb from t_b")),
            vec!["p_b".to_string()],
            "census 相符时基准命中 p_b"
        );
        assert_eq!(ok.sidecar_scans(), 1, "census 相符才允许整区扫描");
        assert_eq!(ok.sidecar_reads(), 0, "扫描不计入水合");

        // 制造真实不符：把 p_a 的槽位从 Stored 改回 Inline（用按 ref 定位读拿到真身）。图中只剩
        // p_b 一个 Stored 载体，容器却仍有 2 条记录 → census 1 != 2。
        let mut desync = GraphStore::load_bincode(&path).unwrap();
        let a = routine_index(&desync, "p_a");
        let a_body = desync.node_body_sql(a).unwrap();
        *desync.body_sql_slot_mut(a).expect("p_a has a slot") = BodySqlSlot::Inline(a_body);
        // p_b 的 body 靠它 slot 里的 SidecarRef 定位读，不受扫描错位影响 → 结果不变；且 census
        // 不符必须让它落到逐条读：一趟扫描都不许开。
        assert_eq!(
            names(&desync, desync.search_by_sql("select bb from t_b")),
            vec!["p_b".to_string()],
            "census 不符退到逐条读后结果集不得改变"
        );
        assert_eq!(
            desync.sidecar_scans(),
            0,
            "census 不符时绝不 zip 节点序与区序——这正是复审 `恒放行` 变异要杀的"
        );

        // 良性全内联：把最后一个 Stored 载体也改回 Inline → census 0 != 2，逐条读直接吃图里的
        // 内联 body，同样不得开扫描（并触发 body_source 的静默降级，不再吓唬用户重跑 analyze）。
        let b = routine_index(&desync, "p_b");
        let b_body = desync.node_body_sql(b).unwrap();
        *desync.body_sql_slot_mut(b).expect("p_b has a slot") = BodySqlSlot::Inline(b_body);
        assert_eq!(
            names(&desync, desync.search_by_sql("select aa from t_a")),
            vec!["p_a".to_string()],
            "全内联仍须命中内联 body"
        );
        assert_eq!(desync.sidecar_scans(), 0, "0 载体时更不该开扫描");
    }

    /// `stats()` 汇总 body 的条数 / 片段数 / 字节数，全部从图里的 slot 头得到：一次
    /// `codeweb stats` 不得为了计数就把整区 body 水合（§4.3-4，Tier 4 计数口径）。
    #[test]
    fn should_report_aggregate_body_totals_from_slots_without_reading() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("graph.bincode");
        let mut store = sidecar_store(
            "agg-totals",
            &[
                ("p_one", &["SELECT 1"]),
                ("p_many", &["SELECT a", "SELECT b", "SELECT c"]),
                ("p_none", &[]),
            ],
        );
        store.save_bincode(&path).unwrap();
        let loaded = GraphStore::load_bincode(&path).unwrap();

        let stats = loaded.stats();
        assert_eq!(stats.bodies, 2, "只有非空 body 计数");
        assert_eq!(stats.body_fragments, 4, "1 + 3 片段");
        assert_eq!(stats.body_bytes, 8 + 24, "SELECT 1 (8) + 3×8 (24)");
        assert_eq!(loaded.sidecar_reads(), 0, "计数走 slot 头，不为汇总而水合");
    }

    /// 4b-3：整区重建此前先把每个 body 水合进图（峰值 = 整区），只为喂 fingerprint /
    /// lock 两个索引。改成顺序扫一趟、命中即索引、槽位保持指针——峰值回到「单个最大
    /// body」，且索引结果与全量水合逐字节一致（含每个 key 下的插入顺序）。
    #[test]
    fn should_rebuild_sql_indexes_without_materializing_bodies() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("graph.bincode");
        let mut store = mixed_store(
            "streamed-reindex",
            &[
                ("p_lock", &["SELECT acct_id FROM accounts FOR UPDATE"]),
                ("p_plain", &["SELECT x FROM t_x", "SELECT y FROM t_y"]),
            ],
            &[("f_lock", &["SELECT z FROM t_z FOR UPDATE NOWAIT"])],
        );
        let fp_before = store.sql_fingerprint_index().clone();
        let lock_before = store.lock_clause_index().clone();
        assert!(!fp_before.is_empty() && !lock_before.is_empty());

        store.save_bincode(&path).unwrap();
        let mut loaded = GraphStore::load_bincode(&path).unwrap();
        // 强制走「派生索引失效 → 重建」这条真实路径。
        loaded.sql_fingerprint_index.clear();
        loaded.lock_clause_index.clear();
        loaded.rebuild_secondary_indexes();

        assert_eq!(
            loaded.sql_fingerprint_index(),
            &fp_before,
            "流式重建必须给出与内联时相同的 fingerprint 索引（含每个 key 下的顺序）"
        );
        assert_eq!(loaded.lock_clause_index(), &lock_before, "lock 索引同理");
        assert_eq!(
            loaded.sidecar_reads(),
            0,
            "重建不得把每个 body 逐条水合进图——那正是本步要消灭的峰值"
        );
        assert!(
            loaded.sidecar_scans() >= 1,
            "body 走的是顺序扫描，不是逐条读"
        );
        for name in ["p_lock", "p_plain", "f_lock"] {
            let idx = routine_index(&loaded, name);
            assert!(
                loaded.body_sql_slot(idx).is_some_and(|s| s.is_stored()),
                "{} 的槽位必须还是指针，否则又变回整区驻留",
                name
            );
        }
    }

    /// `codeweb stats`' deep integrity line needs a single store-level entry point: the
    /// records container's digest verdict, or `None` when there is no container. A byte
    /// flipped inside the region — leaving the header length and the store's digest
    /// reference untouched — must still pass `open` yet be caught here: the exact
    /// intra-region rot §4.6 says the shallow open check cannot see.
    #[test]
    fn should_report_the_records_digest_verdict_at_the_store_level() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("graph.bincode");

        // No container yet → the doctor line is simply absent, never an error.
        let mut plain = mixed_store("plain", &[("p_plain", &["SELECT 1 FROM t"])], &[]);
        assert_eq!(plain.verify_records_digest().unwrap(), None);

        // A published container hashes clean.
        plain.save_bincode(&path).unwrap();
        let loaded = GraphStore::load_bincode(&path).unwrap();
        assert_eq!(loaded.verify_records_digest().unwrap(), Some(true));

        // Flip the last region byte. The header's stored digest and the store's reference
        // are unchanged, so `open` still accepts the file — only the deep check notices.
        let records_path = crate::graph::sidecar::records_sidecar_path(&path);
        let mut bytes = std::fs::read(&records_path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        std::fs::write(&records_path, &bytes).unwrap();

        let rot = GraphStore::load_bincode(&path)
            .expect("open must still accept header-consistent intra-region rot");
        assert_eq!(rot.verify_records_digest().unwrap(), Some(false));
    }

    /// PR #208 note ③: pin the `open_records` guard that rejects a half-copied artefact set
    /// — a `store.bincode` whose META says "no records container" while its graph still
    /// carries `Stored` body pointers. Without the branch such a pointer degrades silently to
    /// "this procedure has no SQL"; with it the load must fail loudly.
    ///
    /// This state never comes off a healthy save, so it is reproduced by handing `open_records`
    /// exactly the two facts it inspects (`self.sidecar` and the graph) rather than rewriting
    /// the version-gated wire: a single flipped discriminant byte would misalign every field
    /// serialized after `sidecar`, so the load would fail on decode, not reach the guard. This
    /// is the mutation the reviewer's `first_stored_body → always None` probe survived;
    /// neutering the predicate (or the guard) makes `open_records` return `Ok` and this test red.
    #[test]
    fn should_reject_stored_pointers_when_the_meta_claims_no_container() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("graph.bincode");
        let mut store = sidecar_store("half-copy", &[("p_gone", &["SELECT secret FROM t"])]);
        store.save_bincode(&path).unwrap();
        let mut loaded = GraphStore::load_bincode(&path).unwrap();
        // The real artifact is coherent: a container exists and exactly one slot points into it.
        assert!(
            loaded.sidecar.is_some(),
            "healthy save carries a META record"
        );
        let carrier = routine_index(&loaded, "p_gone");
        assert!(
            matches!(
                loaded.body_sql_slot(carrier),
                Some(BodySqlSlot::Stored { .. })
            ),
            "fixture body must be a Stored pointer for the guard to apply"
        );

        // Simulate a store.bincode that lost its META: `sidecar = None` while a Stored pointer
        // survives. `open_records` reads only these, so it behaves exactly as if the deserialized
        // wire had carried that disagreement.
        loaded.sidecar = None;
        loaded.records = None;
        let err = loaded
            .open_records(&path)
            .expect_err("META absent but a body still points to the container");
        assert!(
            matches!(err, crate::error::CodeWebError::SidecarMismatch { .. }),
            "expected the half-copy guard error, got {err:?}"
        );
    }

    #[test]
    fn should_hydrate_body_sql_in_json_document_export() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("graph.bincode");
        let big = format!("SELECT {} FROM t_export", "x".repeat(70 * 1024));
        let mut store = sidecar_store(
            "json-export",
            &[
                ("p_export", &["SELECT small FROM t_small"]),
                ("p_big", &[big.as_str()]),
            ],
        );
        store.save_bincode(&path).unwrap();
        let mut loaded = GraphStore::load_bincode(&path).unwrap();

        let json = loaded.to_json_document().unwrap();
        let doc: serde_json::Value = serde_json::from_str(&json).unwrap();
        let nodes = doc
            .pointer("/graph/nodes")
            .and_then(serde_json::Value::as_array)
            .expect("exported graph nodes");
        let mut exported: Vec<(String, Vec<String>)> = nodes
            .iter()
            .filter_map(|node| {
                let routine = node.get("Procedure").or_else(|| node.get("Function"))?;
                let name = routine.pointer("/id/name")?.as_str()?.to_string();
                let texts = routine
                    .get("body_sql")?
                    .as_array()?
                    .iter()
                    .map(|f| {
                        f.get("sql_text")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default()
                            .to_string()
                    })
                    .collect();
                Some((name, texts))
            })
            .collect();
        exported.sort();
        assert_eq!(
            exported.len(),
            2,
            "every exported body is an array, never a Stored pointer"
        );

        // `body_sql` keeps the array-of-fragments shape JSON has always had, with the
        // text whole — the export never previews (§4.3-14).
        assert_eq!(
            exported,
            vec![
                ("p_big".to_string(), vec![big.clone()]),
                (
                    "p_export".to_string(),
                    vec!["SELECT small FROM t_small".to_string()]
                ),
            ]
        );
        // Hydrating for the export leaves the store usable: the next save re-publishes
        // the same two bodies as a new generation.
        assert_eq!(bodies_of(&loaded).len(), 2);
        loaded.save_bincode(&path).unwrap();
        assert_eq!(loaded.sidecar_meta().unwrap().generation, 2);
        assert_eq!(
            GraphStore::load_bincode(&path)
                .unwrap()
                .sidecar_meta()
                .unwrap()
                .record_count,
            2
        );
    }

    #[test]
    fn should_repack_surviving_records_on_the_next_save() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("graph.bincode");
        let mut store = sidecar_store(
            "repack",
            &[
                ("p_keep", &["SELECT keep_me FROM t_keep"]),
                ("p_go", &["SELECT drop_me FROM t_go"]),
                ("p_go_too", &["SELECT also_drop_me FROM t_go"]),
            ],
        );
        store.save_bincode(&path).unwrap();
        let records_path = crate::graph::sidecar::records_sidecar_path(&path);
        let first_len = std::fs::metadata(&records_path).unwrap().len();

        // Re-indexing p_go.sql and p_go_too.sql evicts two of the three carriers, whose
        // bodies still point into generation 1; the survivor keeps pointing there until
        // the next save (§4.4).
        let loaded = GraphStore::load_bincode(&path).unwrap();
        let dirty = HashSet::from([PathBuf::from("p_go.sql"), PathBuf::from("p_go_too.sql")]);
        let snapshot = loaded.prepare_incremental_update(&dirty);
        assert!(
            snapshot.preserved_indexes.carried_records.is_some(),
            "stored bodies carry their container through the snapshot"
        );
        let mut rebuilt = GraphStore::from_incremental_graph(
            "repack",
            snapshot.graph,
            snapshot.preserved_indexes,
            &HashSet::new(),
            snapshot.procedure_predicates,
            snapshot.routine_parameters,
            snapshot.manifest,
        );
        let kept = routine_index(&rebuilt, "p_keep");
        assert_eq!(rebuilt.body_sql_fragment_count(kept), 1);
        assert_eq!(
            rebuilt.node_body_sql(kept).unwrap()[0].sql_text,
            "SELECT keep_me FROM t_keep"
        );

        rebuilt.save_bincode(&path).unwrap();
        let meta = rebuilt.sidecar_meta().unwrap();
        assert_eq!(meta.generation, 2, "every save publishes a generation");
        assert_eq!(meta.record_count, 1, "evicted bodies are not carried along");
        let repacked = std::fs::read(&records_path).unwrap();
        assert!(repacked.len() < first_len as usize);
        assert!(
            !repacked
                .windows(b"drop_me".len())
                .any(|w| w == &b"drop_me"[..]),
            "orphans must not survive the re-pack"
        );

        let after = GraphStore::load_bincode(&path).unwrap();
        assert_eq!(
            bodies_of(&after),
            vec![(
                "p_keep".to_string(),
                vec!["SELECT keep_me FROM t_keep".to_string()]
            )]
        );
    }

    #[test]
    fn should_merge_stores_without_dangling_body_refs() {
        let a_dir = TempDir::new().unwrap();
        let b_dir = TempDir::new().unwrap();
        let out_dir = TempDir::new().unwrap();
        let a_path = a_dir.path().join("a.bincode");
        let b_path = b_dir.path().join("b.bincode");
        let mut a = sidecar_store("a", &[("p_alpha", &["SELECT 1 FROM t_alpha"])]);
        a.save_bincode(&a_path).unwrap();
        let mut b = sidecar_store(
            "b",
            &[("p_beta", &["SELECT 2 FROM t_beta", "SELECT 3 FROM t_gamma"])],
        );
        b.save_bincode(&b_path).unwrap();

        // Each store's pointers belong to its own container, so a merge that copied the
        // slots verbatim would leave half the bodies unreadable (§4.3-9).
        let loaded_a = GraphStore::load_bincode(&a_path).unwrap();
        let loaded_b = GraphStore::load_bincode(&b_path).unwrap();
        let merged = GraphStore::merge(vec![loaded_a, loaded_b], "merged");
        assert!(
            merged.sidecar_meta().is_none(),
            "the merged store has no container of its own"
        );
        let expected = vec![
            (
                "p_alpha".to_string(),
                vec!["SELECT 1 FROM t_alpha".to_string()],
            ),
            (
                "p_beta".to_string(),
                vec![
                    "SELECT 2 FROM t_beta".to_string(),
                    "SELECT 3 FROM t_gamma".to_string(),
                ],
            ),
        ];
        assert_eq!(bodies_of(&merged), expected);

        let merged_path = out_dir.path().join("merged.bincode");
        let mut merged = merged;
        merged.save_bincode(&merged_path).unwrap();
        assert_eq!(merged.sidecar_meta().unwrap().record_count, 2);
        let reloaded = GraphStore::load_bincode(&merged_path).unwrap();
        assert_eq!(bodies_of(&reloaded), expected);
    }

    #[test]
    fn should_refuse_to_hydrate_when_the_records_container_is_missing() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("graph.bincode");
        let mut store = sidecar_store("lost", &[("p_lost", &["SELECT lost FROM t_lost"])]);
        store.save_bincode(&path).unwrap();
        std::fs::remove_file(crate::graph::sidecar::records_sidecar_path(&path)).unwrap();

        // A store whose container is gone must not load as "procedures with no SQL":
        // the error is what makes `Project::take_or_load_store` fall back to a full
        // re-analyze (§3.4).
        let err = match GraphStore::load_bincode(&path) {
            Ok(_) => panic!("a store with unreadable bodies must not load"),
            Err(err) => err,
        };
        assert!(matches!(
            err,
            crate::error::CodeWebError::SidecarMismatch { .. }
        ));
        assert!(
            err.to_string().contains("codeweb analyze"),
            "the repair command is named: {}",
            err
        );
    }

    #[test]
    fn should_report_body_sql_totals_without_hydration() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("graph.bincode");
        let mut store = sidecar_store(
            "totals",
            &[
                ("p_one", &["SELECT 1"]),
                ("p_many", &["SELECT a", "SELECT b", "SELECT c"]),
                ("p_none", &[]),
            ],
        );
        let expected_shape = body_shape(&store);
        assert_eq!(
            expected_shape,
            vec![
                ("p_many".to_string(), 3, 24),
                ("p_none".to_string(), 0, 0),
                ("p_one".to_string(), 1, 8),
            ]
        );

        store.save_bincode(&path).unwrap();
        let loaded = GraphStore::load_bincode(&path).unwrap();

        // `stats`/summaries ask for counts and sizes for thousands of nodes; those
        // answers are 24 bytes wide and cost no reads (§4.3-4).
        assert_eq!(body_shape(&loaded), expected_shape);
        assert_eq!(
            loaded.sidecar_meta().unwrap().record_count,
            2,
            "an empty body publishes no record"
        );
        assert_eq!(loaded.sidecar_reads(), 0);
        assert!(!loaded.search_nodes("p_many").is_empty());
        assert_eq!(
            loaded.sidecar_reads(),
            0,
            "name search never touches bodies"
        );

        // One node's body costs exactly one record read.
        let preview = loaded
            .body_sql_preview(routine_index(&loaded, "p_one"), false)
            .unwrap()
            .expect("p_one has a body");
        assert_eq!(loaded.sidecar_reads(), 1);
        assert!(!preview.truncated);
        assert_eq!(preview.total_bytes, 8);
        assert_eq!(preview.text(&preview.fragments[0]), "SELECT 1");
        assert!(
            loaded
                .body_sql_preview(routine_index(&loaded, "p_none"), false)
                .unwrap()
                .is_none(),
            "a bodyless routine is omitted from the response, as before v18"
        );
    }

    #[test]
    fn should_preview_a_body_over_the_limit_and_keep_the_whole_on_request() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("graph.bincode");
        let big = format!("SELECT {} FROM t_big", "x".repeat(70 * 1024));
        let mut store = sidecar_store(
            "preview",
            &[("p_big", &[big.as_str()]), ("p_small", &["SELECT 1"])],
        );
        store.save_bincode(&path).unwrap();
        let loaded = GraphStore::load_bincode(&path).unwrap();

        let preview = loaded
            .body_sql_preview(routine_index(&loaded, "p_big"), false)
            .unwrap()
            .expect("p_big has a body");
        assert!(preview.truncated);
        assert_eq!(preview.total_bytes, big.len() as u64);
        assert_eq!(
            preview.text(&preview.fragments[0]).chars().count(),
            BODY_SQL_PREVIEW_CHARS,
            "the response carries a bounded prefix"
        );

        // A caller that asks for the whole body still gets it (§4.3-6).
        let full = loaded
            .body_sql_preview(routine_index(&loaded, "p_big"), true)
            .unwrap()
            .expect("p_big has a body");
        assert!(!full.truncated);
        assert_eq!(full.text(&full.fragments[0]), big);

        let small = loaded
            .body_sql_preview(routine_index(&loaded, "p_small"), false)
            .unwrap()
            .expect("p_small has a body");
        assert!(!small.truncated);
        assert_eq!(small.text(&small.fragments[0]), "SELECT 1");
    }

    #[test]
    fn should_retire_the_records_container_when_no_body_is_left() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("graph.bincode");
        let records_path = crate::graph::sidecar::records_sidecar_path(&path);
        let mut store = sidecar_store("retire", &[("p_last", &["SELECT last FROM t_last"])]);
        store.save_bincode(&path).unwrap();
        assert!(
            records_path.exists(),
            "a save with bodies publishes a container"
        );

        // Rewrite-per-save keeps no tombstones, so a graph that cites nothing must also
        // remove the file: an orphan container next to a bodyless store is the state
        // §3.3 exists to prevent, and it would survive as dead weight forever.
        let mut empty = GraphStore::from_graph("retire", CodeGraph::new());
        empty.save_bincode(&path).unwrap();
        assert!(
            empty.sidecar_meta().is_none(),
            "the persisted binding is cleared with the file"
        );
        assert!(!records_path.exists(), "nothing cites it, so it is gone");

        let reloaded = GraphStore::load_bincode(&path).unwrap();
        assert_eq!(reloaded.graph().node_count(), 0);
        assert!(reloaded.sidecar_meta().is_none());
    }

    #[test]
    fn should_error_instead_of_exporting_an_unhydrated_body_pointer() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("graph.bincode");
        let mut store = sidecar_store("unhydrated", &[("p_ptr", &["SELECT ptr FROM t_ptr"])]);
        store.save_bincode(&path).unwrap();
        let ptr = routine_index(&store, "p_ptr");
        assert!(
            store.body_sql_slot(ptr).unwrap().is_stored(),
            "saving moves the body out of the graph"
        );

        // With the container handle gone, the export must fail loudly. `[]` would be
        // indistinguishable from "this procedure has no SQL" (§4.3-14).
        store.records = None;
        let err = store
            .node_body_sql(ptr)
            .expect_err("a stored pointer with no reader is not an empty body");
        assert!(
            matches!(err, crate::error::CodeWebError::SidecarMismatch { .. }),
            "the query path names the missing container: {err}"
        );
        let err = store
            .to_json_document()
            .expect_err("an unreadable pointer must not export");
        assert!(
            matches!(err, crate::error::CodeWebError::SidecarMismatch { .. }),
            "hydration names the missing container: {err}"
        );

        // The serde bridge is the last line of defence for a caller that serializes the
        // store without going through `to_json_document`.
        let json =
            serde_json::to_string(&store).expect_err("Stored must not serialize as an array");
        assert!(
            json.to_string().contains("records sidecar"),
            "the error names the fix: {json}"
        );
    }

    /// 4c-3b Red 2 (issue #202): the eager `sql_fingerprint_index` / `lock_clause_index`
    /// must not notice that `spill_body_sql` already moved the bodies out of the graph.
    /// `from_graph_with_spill` on a spilled graph has to reproduce the inline twin's
    /// indexes exactly — same keys, same per-key insert order — or the save window
    /// silently shrinks the index instead of only its resident payload.
    #[test]
    fn should_index_spilled_bodies_exactly_like_inline_twins() {
        use crate::graph::builder::{GraphBuildContext, GraphBuilder};
        use crate::graph::{Node, RoutineId, RoutineKind, SourceLocation};

        fn frag(sql_text: &str, line: usize) -> ProcedureBodySql {
            ProcedureBodySql {
                sql_text: sql_text.to_string(),
                kind: "select".to_string(),
                line: Some(line),
            }
        }
        fn seed(graph: &mut CodeGraph) {
            let loc = SourceLocation {
                file: Arc::new(std::path::PathBuf::from("b.sql")),
                line: 1,
            };
            graph.add_node(Node::Procedure {
                id: RoutineId {
                    schema: Some("app".to_string()),
                    package: None,
                    name: "p_a".to_string(),
                    kind: RoutineKind::Procedure,
                },
                location: loc.clone(),
                partial: false,
                body_sql: BodySqlSlot::Inline(vec![
                    frag("select x from t1 for update", 1),
                    frag("select 1", 2),
                ]),
            });
            graph.add_node(Node::Function {
                id: RoutineId {
                    schema: Some("app".to_string()),
                    package: None,
                    name: "p_b".to_string(),
                    kind: RoutineKind::Function,
                },
                location: loc,
                partial: false,
                body_sql: BodySqlSlot::Inline(vec![frag("select y from t2 for update nowait", 1)]),
            });
        }

        // Inline twin: no spill at all, indexes built straight from the slots.
        let mut ctx_a = GraphBuildContext::new();
        seed(&mut ctx_a.graph);
        let inline = GraphStore::from_graph("twin", ctx_a.graph);
        assert!(
            !inline.sql_fingerprint_index.is_empty() && !inline.lock_clause_index.is_empty(),
            "fixture sanity: both indexes must have entries to compare"
        );

        // Spilled twin: same graph shape, bodies externalized before the store exists.
        let dir = TempDir::new().unwrap();
        let store_path = dir.path().join("store.bincode");
        let mut ctx_b = GraphBuildContext::new();
        GraphBuilder::enable_build_spill(&mut ctx_b, &store_path).unwrap();
        seed(&mut ctx_b.graph);
        GraphBuilder::spill_body_sql(&mut ctx_b).unwrap();
        let spill = ctx_b.build_spill.clone().unwrap();
        assert_eq!(spill.record_count(), 2, "both non-empty bodies spilled");
        let spilled = GraphStore::from_graph_with_spill("twin", ctx_b.graph, Some(&spill)).unwrap();

        assert_eq!(
            spilled.sql_fingerprint_index, inline.sql_fingerprint_index,
            "fingerprint index must be byte-for-byte the same despite the spilled bodies"
        );
        assert_eq!(
            spilled.lock_clause_index, inline.lock_clause_index,
            "lock clause index must see the FOR UPDATE texts through the spill"
        );
    }

    /// 4c-3b Red 2b (issue #202): when `spill_body_sql` has already externalized the
    /// re-parsed file's nodes, the delta re-index inside `from_incremental_graph` must still
    /// read their bodies — the spilled incremental store has to match the un-spilled
    /// incremental twin index-for-index, including the changed file's new lock kinds.
    #[test]
    fn should_reindex_spilled_delta_nodes_like_inline_twins() {
        use crate::graph::builder::{GraphBuildContext, GraphBuilder};
        use crate::graph::{RoutineId, RoutineKind, SourceLocation};

        fn proc(name: &str, file: &str, sql: &str) -> Node {
            Node::Procedure {
                id: RoutineId {
                    schema: Some("app".to_string()),
                    package: None,
                    name: name.to_string(),
                    kind: RoutineKind::Procedure,
                },
                location: SourceLocation {
                    file: Arc::new(std::path::PathBuf::from(file)),
                    line: 1,
                },
                partial: false,
                body_sql: BodySqlSlot::from(vec![ProcedureBodySql {
                    sql_text: sql.to_string(),
                    kind: "SELECT".to_string(),
                    line: Some(1),
                }]),
            }
        }

        let dirty: HashSet<std::path::PathBuf> =
            [std::path::PathBuf::from("edit.sql")].into_iter().collect();

        // --- inline twin: today's incremental shape ---
        let mut base_a = CodeGraph::new();
        base_a.add_node(proc("p_keep", "keep.sql", "select a from t1 for update"));
        base_a.add_node(proc("p_edit", "edit.sql", "select old from t2 for share"));
        let store_a = GraphStore::from_graph("inc", base_a);
        let snap_a = store_a.prepare_incremental_update(&dirty);
        let mut graph_a = snap_a.graph;
        graph_a.add_node(proc(
            "p_edit",
            "edit.sql",
            "select new from t2 for no key update",
        ));
        let rebuilt_a = GraphStore::from_incremental_graph(
            "inc",
            graph_a,
            snap_a.preserved_indexes,
            &dirty,
            snap_a.procedure_predicates,
            snap_a.routine_parameters,
            snap_a.manifest,
        );
        // Fixture sanity: the three index fates (kept / evicted / re-indexed) are distinct.
        assert!(rebuilt_a.lock_clause_index().contains_key("for_update"));
        assert!(!rebuilt_a.lock_clause_index().contains_key("for_share"));
        assert!(rebuilt_a
            .lock_clause_index()
            .contains_key("for_no_key_update"));

        // --- spilled twin: same rebuild, bodies externalized before the constructor ---
        let mut base_b = CodeGraph::new();
        base_b.add_node(proc("p_keep", "keep.sql", "select a from t1 for update"));
        base_b.add_node(proc("p_edit", "edit.sql", "select old from t2 for share"));
        let store_b = GraphStore::from_graph("inc", base_b);
        let snap_b = store_b.prepare_incremental_update(&dirty);
        let dir = TempDir::new().unwrap();
        let mut ctx = GraphBuildContext::new();
        GraphBuilder::enable_build_spill(&mut ctx, &dir.path().join("store.bincode")).unwrap();
        ctx.graph = snap_b.graph;
        ctx.graph.add_node(proc(
            "p_edit",
            "edit.sql",
            "select new from t2 for no key update",
        ));
        GraphBuilder::spill_body_sql(&mut ctx).unwrap();
        let spill = ctx.build_spill.clone().unwrap();
        assert_eq!(
            spill.record_count(),
            2,
            "kept and re-parsed bodies both spilled"
        );
        let rebuilt_b = GraphStore::from_incremental_graph_with_spill(
            "inc",
            ctx.graph,
            IncrementalBuildInputs {
                preserved_indexes: snap_b.preserved_indexes,
                reindexed_files: &dirty,
                procedure_predicates: snap_b.procedure_predicates,
                routine_parameters: snap_b.routine_parameters,
                manifest: snap_b.manifest,
            },
            Some(&spill),
        )
        .unwrap();

        assert_eq!(
            rebuilt_b.sql_fingerprint_index(),
            rebuilt_a.sql_fingerprint_index(),
            "the delta re-index must read spilled bodies through the provider"
        );
        assert_eq!(
            rebuilt_b.lock_clause_index(),
            rebuilt_a.lock_clause_index(),
            "the changed file's lock kinds must survive the spill"
        );
    }

    /// 4c-3b Red 3: the first save of a spilled build must re-pack the tagged payloads into
    /// the canonical container **byte-identically** to the inline twin's save — the zero-
    /// semantic-change claim of 4c-3b (§4.3). Today's `Stored` branch reads the *previous*
    /// container only, so a tagged ref without one fails the save outright.
    #[test]
    fn should_flush_spilled_bodies_into_byte_identical_records_container() {
        use crate::graph::builder::{GraphBuildContext, GraphBuilder};
        use crate::graph::{RoutineId, RoutineKind, SourceLocation};

        fn proc(name: &str, sqls: &[&str]) -> Node {
            Node::Procedure {
                id: RoutineId {
                    schema: Some("app".to_string()),
                    package: None,
                    name: name.to_string(),
                    kind: RoutineKind::Procedure,
                },
                location: SourceLocation {
                    file: Arc::new(std::path::PathBuf::from("x.sql")),
                    line: 1,
                },
                partial: false,
                body_sql: BodySqlSlot::from(
                    sqls.iter()
                        .enumerate()
                        .map(|(i, sql)| ProcedureBodySql {
                            sql_text: sql.to_string(),
                            kind: "SELECT".to_string(),
                            line: Some(i + 1),
                        })
                        .collect::<Vec<_>>(),
                ),
            }
        }
        fn seed(graph: &mut CodeGraph) {
            graph.add_node(proc(
                "p_a",
                &["select 1 from t", "select 2 from t for update"],
            ));
            graph.add_node(proc("p_empty", &[]));
            graph.add_node(proc("p_b", &["select 'payload keeps exact bytes' from u"]));
        }

        // Inline twin → canonical container from `Inline` fragments.
        let dir_a = TempDir::new().unwrap();
        let path_a = dir_a.path().join("store.bincode");
        let mut ctx_a = GraphBuildContext::new();
        seed(&mut ctx_a.graph);
        let mut store_a = GraphStore::from_graph("eq", ctx_a.graph);
        store_a.created_at = 0;
        store_a.updated_at = 0;
        store_a.save_bincode(&path_a).unwrap();

        // Spilled twin → same container re-packed from the tagged payloads.
        let dir_b = TempDir::new().unwrap();
        let path_b = dir_b.path().join("store.bincode");
        let mut ctx_b = GraphBuildContext::new();
        GraphBuilder::enable_build_spill(&mut ctx_b, &path_b).unwrap();
        seed(&mut ctx_b.graph);
        GraphBuilder::spill_body_sql(&mut ctx_b).unwrap();
        let spill = ctx_b.build_spill.clone();
        let mut store_b =
            GraphStore::from_graph_with_spill("eq", ctx_b.graph, spill.as_ref()).unwrap();
        store_b.attach_build_spill(ctx_b.build_spill.take());
        store_b.created_at = 0;
        store_b.updated_at = 0;
        store_b.save_bincode(&path_b).unwrap();

        let rec_a = std::fs::read(sidecar::records_sidecar_path(&path_a)).unwrap();
        let rec_b = std::fs::read(sidecar::records_sidecar_path(&path_b)).unwrap();
        assert_eq!(
            rec_a, rec_b,
            "the canonical records container must not change shape when bodies arrive via spill"
        );
        // The main store cannot be compared byte-wise across two maps (serde emits HashMap
        // iteration order, which is per-instance), so pin what the flush observably emits:
        // same container binding and same canonical slot pointers.
        assert_eq!(store_a.sidecar, store_b.sidecar, "same generation + digest");
        assert_eq!(
            store_a.sidecar_body_records, store_b.sidecar_body_records,
            "same census count"
        );
        for i in 0..3 {
            assert_eq!(
                store_a.body_sql_slot(NodeIndex::new(i)),
                store_b.body_sql_slot(NodeIndex::new(i)),
                "carrier slot {i} must hold the identical canonical ref"
            );
        }
    }

    /// 4c-3c Red (issue #202 §11.3 L2): the seam Tier 5a needs. `from_graph_unindexed`
    /// must produce a store WITHOUT the derived fingerprint/lock maps (shard flushes must
    /// not rebuild them per shard), and one `attach_graph_indexes` pass must then equal the
    /// constructor twins index-for-index and entry-for-entry — spilled and inline alike.
    /// Re-attach replaces instead of appending.
    #[test]
    fn should_attach_graph_indexes_to_an_unindexed_store_like_the_constructor_twins() {
        use crate::graph::builder::{GraphBuildContext, GraphBuilder};
        use crate::graph::{RoutineId, RoutineKind, SourceLocation};

        fn frag(sql_text: &str, line: usize) -> ProcedureBodySql {
            ProcedureBodySql {
                sql_text: sql_text.to_string(),
                kind: "select".to_string(),
                line: Some(line),
            }
        }
        fn seed(graph: &mut CodeGraph) {
            let loc = SourceLocation {
                file: Arc::new(std::path::PathBuf::from("s.sql")),
                line: 1,
            };
            graph.add_node(Node::Procedure {
                id: RoutineId {
                    schema: Some("app".to_string()),
                    package: None,
                    name: "p_one".to_string(),
                    kind: RoutineKind::Procedure,
                },
                location: loc.clone(),
                partial: false,
                body_sql: BodySqlSlot::Inline(vec![
                    frag("select x from t1 for update", 1),
                    frag("select 1", 2),
                ]),
            });
            graph.add_node(Node::Function {
                id: RoutineId {
                    schema: Some("app".to_string()),
                    package: None,
                    name: "p_two".to_string(),
                    kind: RoutineKind::Function,
                },
                location: loc,
                partial: false,
                body_sql: BodySqlSlot::Inline(vec![frag("select y from t2 for share", 1)]),
            });
        }

        // Reference: the inline constructor path as it runs in production today.
        let mut ctx_ref = GraphBuildContext::new();
        seed(&mut ctx_ref.graph);
        let reference = GraphStore::from_graph("seam", ctx_ref.graph);
        assert!(
            !reference.sql_fingerprint_index.is_empty() && !reference.lock_clause_index.is_empty(),
            "fixture sanity: both derived maps must have entries"
        );

        // Seam path, inline: unindexed is genuinely empty of derived maps but keeps the
        // linear indexes; one attach must land on the constructor twin exactly.
        let mut ctx_seam = GraphBuildContext::new();
        seed(&mut ctx_seam.graph);
        let mut seam = GraphStore::from_graph_unindexed("seam", ctx_seam.graph);
        assert!(
            seam.sql_fingerprint_index.is_empty() && seam.lock_clause_index.is_empty(),
            "from_graph_unindexed must not build the eager derived maps"
        );
        assert!(
            !seam.node_key_index.is_empty(),
            "the linear indexes are not the seam's business"
        );
        seam.attach_graph_indexes(None).unwrap();
        assert_eq!(
            seam.sql_fingerprint_index, reference.sql_fingerprint_index,
            "attach must reproduce the fingerprint map entry-for-entry"
        );
        assert_eq!(
            seam.lock_clause_index, reference.lock_clause_index,
            "attach must reproduce the lock map entry-for-entry"
        );
        seam.attach_graph_indexes(None).unwrap();
        assert_eq!(
            seam.sql_fingerprint_index, reference.sql_fingerprint_index,
            "re-attach replaces, never appends duplicates"
        );
        assert_eq!(
            seam.lock_clause_index, reference.lock_clause_index,
            "re-attach replaces, never appends duplicates"
        );

        // Seam path, spilled: attach(Some) must read through the same provider the
        // constructor uses, landing on the spilled constructor twin.
        let dir_a = TempDir::new().unwrap();
        let mut ctx_ctor = GraphBuildContext::new();
        GraphBuilder::enable_build_spill(&mut ctx_ctor, &dir_a.path().join("store.bincode"))
            .unwrap();
        seed(&mut ctx_ctor.graph);
        GraphBuilder::spill_body_sql(&mut ctx_ctor).unwrap();
        let spill_ctor = ctx_ctor.build_spill.clone().unwrap();
        let via_ctor =
            GraphStore::from_graph_with_spill("seam", ctx_ctor.graph, Some(&spill_ctor)).unwrap();

        let dir_b = TempDir::new().unwrap();
        let mut ctx_spill = GraphBuildContext::new();
        GraphBuilder::enable_build_spill(&mut ctx_spill, &dir_b.path().join("store.bincode"))
            .unwrap();
        seed(&mut ctx_spill.graph);
        GraphBuilder::spill_body_sql(&mut ctx_spill).unwrap();
        let spill_seam = ctx_spill.build_spill.clone().unwrap();
        let mut via_seam = GraphStore::from_graph_unindexed("seam", ctx_spill.graph);
        via_seam.attach_graph_indexes(Some(&spill_seam)).unwrap();

        assert_eq!(
            via_seam.sql_fingerprint_index, via_ctor.sql_fingerprint_index,
            "the spilled attach twin must equal the spilled constructor"
        );
        assert_eq!(
            via_seam.lock_clause_index, via_ctor.lock_clause_index,
            "the spilled attach twin must see every lock kind through the spill"
        );
        assert_eq!(
            via_seam.sql_fingerprint_index, reference.sql_fingerprint_index,
            "and through either route the inline reference still holds"
        );
    }

    /// 4d-1 Red (§6.3, §8-4d-1): the v20 store is a sectioned envelope. The
    /// table must describe every section exactly (bounds, 8-byte alignment,
    /// per-section crc32 over the real bytes), the default profile must load
    /// all of them (today's behaviour), and a profile that skips a section
    /// must leave that field at its default while everything else loads.
    #[test]
    fn should_read_v20_section_table_and_skip_unused_sections() {
        use crate::graph::store_envelope::{
            crc32, LoadProfile, SectionTable, KIND_BINCODE, SECTION_ADJACENCY_SUMMARY,
            SECTION_FINGERPRINTS, SECTION_GRAPH, SECTION_LOCK_CLAUSES, SECTION_MANIFEST,
            SECTION_META, SECTION_PREDICATES, SECTION_ROUTINE_PARAMS, SECTION_SYMBOL_SUMMARY,
        };

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("sections.bincode");

        let mut graph = CodeGraph::new();
        graph.add_node(Node::Procedure {
            id: crate::graph::RoutineId {
                schema: Some("app".to_string()),
                package: None,
                name: "p_sections".to_string(),
                kind: crate::graph::RoutineKind::Procedure,
            },
            location: crate::graph::SourceLocation {
                file: std::sync::Arc::new(PathBuf::from("sections.sql")),
                line: 1,
            },
            partial: false,
            body_sql: crate::graph::BodySqlSlot::from(vec![crate::graph::ProcedureBodySql {
                sql_text: "SELECT id FROM orders FOR UPDATE".to_string(),
                kind: "SELECT".to_string(),
                line: Some(2),
            }]),
        });
        let mut store = GraphStore::from_graph("sectioned", graph);
        store.update_manifest(vec![FileRecord {
            path: PathBuf::from("sections.sql"),
            content_hash: "hash-sections".to_string(),
            mtime_ns: 1_700_000_000_000_000_000,
            size: 42,
            file_type: crate::parser::fingerprint::FileType::Sql,
            parse_ok: true,
            node_count: 1,
        }]);
        // The derived indexes are persisted verbatim, so seed them directly —
        // the section round-trip, not the index builders, is under test here.
        store.sql_fingerprint_index.insert(
            "fp:select-orders".to_string(),
            vec![(NodeIndex::new(0), "app.p_sections".to_string())],
        );
        store.lock_clause_index.insert(
            "for_update:orders".to_string(),
            vec![(NodeIndex::new(0), "app.p_sections".to_string())],
        );
        store.procedure_predicates.insert(
            "proc:app.p_sections".to_string(),
            vec![crate::parser::PlPredicate {
                id: "pred-sections-1".to_string(),
                line: 3,
                origin: "app.p_sections".to_string(),
                kind: crate::parser::PredicateKind::If,
                confidence: crate::parser::Confidence::High,
                table_predicate: None,
                needs_review: None,
                param_table_hint: None,
            }],
        );
        store.routine_parameters.insert(
            "proc:app.p_sections".to_string(),
            vec![crate::parser::RoutineParameter {
                name: "p_in".to_string(),
                mode: Some("IN".to_string()),
                data_type: "NUMBER".to_string(),
                default_value: None,
            }],
        );
        store.save_bincode(&path).unwrap();

        // --- raw envelope walk: the table must describe every section exactly ---
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[..9], b"CWEBSTORE", "magic stays at offset 0");
        assert_eq!(
            u32::from_le_bytes(bytes[9..13].try_into().unwrap()),
            STORE_VERSION,
            "header version follows the STORE_VERSION bump to 20"
        );
        let table = SectionTable::parse(&bytes, STORE_VERSION).expect("v20 table parses");
        let mut seen: Vec<u32> = table.entries.iter().map(|e| e.tag).collect();
        seen.sort_unstable();
        assert_eq!(
            seen,
            vec![
                SECTION_META,
                SECTION_GRAPH,
                SECTION_MANIFEST,
                SECTION_FINGERPRINTS,
                SECTION_LOCK_CLAUSES,
                SECTION_PREDICATES,
                SECTION_ROUTINE_PARAMS,
                // 5b-1 appended the two resident index layers (§11.5-1).
                SECTION_SYMBOL_SUMMARY,
                SECTION_ADJACENCY_SUMMARY,
            ],
            "every persisted field group gets its own section"
        );
        for entry in &table.entries {
            assert_eq!(
                entry.kind, KIND_BINCODE,
                "bincode is today's only section kind"
            );
            assert_eq!(entry.reserved, 0);
            assert_eq!(
                entry.offset % 8,
                0,
                "section {:x} starts 8-byte aligned",
                entry.tag
            );
            let end = (entry.offset + entry.len) as usize;
            assert!(
                end <= bytes.len(),
                "section {:x} stays inside the file",
                entry.tag
            );
            assert_eq!(
                crc32(&bytes[entry.offset as usize..end]),
                entry.crc32,
                "crc32 covers exactly the section bytes for tag {:x}",
                entry.tag
            );
        }

        // --- default profile: today's behaviour, every field present ---
        let loaded = GraphStore::load_bincode(&path).unwrap();
        assert_eq!(loaded.project_name, "sectioned");
        assert_eq!(loaded.graph().node_count(), 1);
        assert_eq!(loaded.manifest().len(), 1);
        assert!(
            !loaded.sql_fingerprint_index().is_empty(),
            "fingerprints section loaded"
        );
        assert!(
            !loaded.lock_clause_index().is_empty(),
            "lock clauses section loaded"
        );
        assert_eq!(
            loaded.procedure_predicates.len(),
            1,
            "predicates section loaded"
        );
        assert_eq!(
            loaded.routine_parameters.len(),
            1,
            "routine params section loaded"
        );
        assert!(
            loaded
                .sql_fingerprint_index()
                .contains_key("fp:select-orders"),
            "the fingerprints section decodes into its own field, not the lock map's"
        );
        assert!(
            loaded.lock_clause_index().contains_key("for_update:orders"),
            "the lock clauses section decodes into its own field"
        );
        assert_eq!(
            loaded.procedure_predicates["proc:app.p_sections"][0].id, "pred-sections-1",
            "the predicates section decodes into its own field"
        );
        assert_eq!(
            loaded.routine_parameters["proc:app.p_sections"][0].name, "p_in",
            "the routine params section decodes into its own field"
        );

        // --- skip profile: the skipped field defaults, everything else loads ---
        let profile = LoadProfile::full().without(SECTION_ROUTINE_PARAMS);
        let partial = GraphStore::load_bincode_with_profile(&path, &profile).unwrap();
        assert!(
            partial.routine_parameters.is_empty(),
            "a skipped section must not be deserialized"
        );
        assert_eq!(
            partial.project_name, "sectioned",
            "other sections still load"
        );
        assert_eq!(partial.graph().node_count(), 1);
        assert_eq!(partial.procedure_predicates.len(), 1);
    }

    /// 4d-1 teeth: a section whose bytes diverge from its crc32, an entry
    /// aimed past EOF, and a truncated table must all be rejected at load —
    /// never served as a half-trusted graph.
    #[test]
    fn should_reject_a_section_whose_crc32_or_table_bounds_are_broken() {
        use crate::graph::store_envelope::{SectionTable, SECTION_GRAPH};

        let build_store = |dir: &TempDir| {
            let path = dir.path().join("broken.bincode");
            let mut graph = CodeGraph::new();
            graph.add_node(Node::Procedure {
                id: crate::graph::RoutineId {
                    schema: None,
                    package: None,
                    name: "p_broken".to_string(),
                    kind: crate::graph::RoutineKind::Procedure,
                },
                location: crate::graph::SourceLocation {
                    file: std::sync::Arc::new(PathBuf::from("b.sql")),
                    line: 1,
                },
                partial: false,
                body_sql: crate::graph::BodySqlSlot::from(vec![crate::graph::ProcedureBodySql {
                    sql_text: "SELECT 1".to_string(),
                    kind: "SELECT".to_string(),
                    line: Some(1),
                }]),
            });
            let mut store = GraphStore::from_graph("broken", graph);
            store.save_bincode(&path).unwrap();
            path
        };

        // (a) flip one payload byte inside the GRAPH section body.
        let dir = TempDir::new().unwrap();
        let path = build_store(&dir);
        let mut bytes = std::fs::read(&path).unwrap();
        let table = SectionTable::parse(&bytes, STORE_VERSION).unwrap();
        let graph = table
            .entries
            .iter()
            .find(|e| e.tag == SECTION_GRAPH)
            .unwrap()
            .clone();
        assert!(graph.len > 0);
        let mid = (graph.offset + graph.len / 2) as usize;
        bytes[mid] ^= 0xFF;
        std::fs::write(&path, &bytes).unwrap();
        let err = GraphStore::load_bincode(&path)
            .expect_err("a corrupted graph section must fail the crc32 gate");
        assert!(
            err.to_string().contains("crc"),
            "corruption should name the digest gate: {err}"
        );

        // (b) point the GRAPH entry past EOF.
        let dir = TempDir::new().unwrap();
        let path = build_store(&dir);
        let mut bytes = std::fs::read(&path).unwrap();
        let table = SectionTable::parse(&bytes, STORE_VERSION).unwrap();
        let idx = table
            .entries
            .iter()
            .position(|e| e.tag == SECTION_GRAPH)
            .unwrap();
        let entry_off = SectionTable::entry_offset(idx);
        let bogus = (bytes.len() as u64) + 4096;
        bytes[entry_off + 8..entry_off + 16].copy_from_slice(&bogus.to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();
        let err = GraphStore::load_bincode(&path)
            .expect_err("an offset past EOF must be rejected as a bad table");
        assert!(
            err.to_string().contains("section table"),
            "bounds corruption should name the table: {err}"
        );

        // (c) chop the file off in the middle of the table region.
        let dir = TempDir::new().unwrap();
        let path = build_store(&dir);
        let mut bytes = std::fs::read(&path).unwrap();
        let keep = SectionTable::entry_offset(2) + 16;
        bytes.truncate(keep);
        std::fs::write(&path, &bytes).unwrap();
        assert!(
            GraphStore::load_bincode(&path).is_err(),
            "a truncated table must not load"
        );
    }

    /// 5b-1 Red (issue #202 §11.5-1): `save_bincode` must also emit the two
    /// resident query-side index layers — a symbol summary (name/kind/schema →
    /// node idx + canonical body ref) and an adjacency summary (per-node in/out
    /// neighbor + edge-slot catalog) — as v20 sections 8 and 9.
    #[test]
    fn should_emit_symbol_and_adjacency_summary_sections_on_save() {
        use crate::graph::store_envelope::{
            SectionTable, KIND_BINCODE, SECTION_ADJACENCY_SUMMARY, SECTION_SYMBOL_SUMMARY,
        };
        use crate::graph::store_index::{AdjacencySummarySection, SymbolSummarySection};
        use crate::graph::{DataFlowKind, Edge, RoutineId, RoutineKind, SourceLocation};

        fn frag(sql_text: &str, line: usize) -> ProcedureBodySql {
            ProcedureBodySql {
                sql_text: sql_text.to_string(),
                kind: "select".to_string(),
                line: Some(line),
            }
        }

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("store.bincode");
        let loc = SourceLocation {
            file: Arc::new(std::path::PathBuf::from("s.sql")),
            line: 1,
        };
        let mut graph = CodeGraph::new();
        let n0 = graph.add_node(Node::Procedure {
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
        let n1 = graph.add_node(Node::Procedure {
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
        let n2 = graph.add_node(Node::Function {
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
        let n3 = graph.add_node(Node::Trigger {
            name: "TG_ORDERS".to_string(),
            table: vec!["app.orders".to_string()],
            location: loc.clone(),
        });
        assert_eq!(n0.index(), 0);
        assert_eq!(n1.index(), 1);
        graph.add_edge(
            n0,
            n1,
            Edge::CallsProcedure {
                location: loc.clone(),
            },
        );
        graph.add_edge(
            n2,
            n1,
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

        let bytes = std::fs::read(&path).unwrap();
        let table = SectionTable::parse(&bytes, STORE_VERSION).expect("v20 table parses");
        let section_payload = |tag: u32| -> Vec<u8> {
            let entry = table
                .entries
                .iter()
                .find(|e| e.tag == tag)
                .unwrap_or_else(|| panic!("section {tag:#x} must be in the table"));
            assert_eq!(entry.kind, KIND_BINCODE, "section {tag:#x} kind");
            assert_eq!(entry.reserved, 0);
            let span = &bytes[entry.offset as usize..(entry.offset + entry.len) as usize];
            assert_eq!(
                crate::graph::store_envelope::crc32(span),
                entry.crc32,
                "section {tag:#x} crc32 covers exactly its bytes"
            );
            span.to_vec()
        };

        // --- symbol summary ---
        let syms: SymbolSummarySection =
            bincode::deserialize(&section_payload(SECTION_SYMBOL_SUMMARY))
                .expect("symbol summary decodes");
        assert_eq!(syms.entries.len(), 4);
        assert_eq!(syms.ordinal_by_idx.len(), 4);
        let mut keys: Vec<&str> = syms.entries.iter().map(|e| e.key.as_str()).collect();
        let sorted = {
            let mut c = keys.clone();
            c.sort_unstable();
            c
        };
        assert_eq!(keys, sorted, "entries are sorted by their NodeKey string");
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "func:free_fn",
                "proc:app.p_caller",
                "proc:app.pkg.p_callee",
                "trigger:tg_orders",
            ],
            "keys are the lowercased NodeKey renderings"
        );
        for (pos, entry) in syms.entries.iter().enumerate() {
            assert_eq!(
                syms.ordinal_by_idx[entry.idx as usize], pos as u32,
                "ordinal_by_idx is the inverse permutation of entries"
            );
        }
        let by_idx = |i: usize| &syms.entries[syms.ordinal_by_idx[i] as usize];
        assert_eq!(by_idx(0).kind, "proc");
        assert_eq!(by_idx(0).schema.as_deref(), Some("app"));
        assert_eq!(by_idx(2).kind, "func");
        assert_eq!(by_idx(2).schema, None);
        assert_eq!(by_idx(3).kind, "trigger");
        assert_eq!(by_idx(3).key, "trigger:tg_orders");

        // Body refs must be the canonical post-flush pointers, not stale inline.
        let loaded = GraphStore::load_bincode(&path).unwrap();
        for i in [0usize, 1] {
            let slot = loaded.body_sql_slot(NodeIndex::new(i)).unwrap();
            let BodySqlSlot::Stored { sidecar, .. } = slot else {
                panic!("carrier {i} should have flushed to a Stored slot");
            };
            assert_eq!(
                by_idx(i).body.as_ref(),
                Some(sidecar),
                "carrier {i}: the summary carries the canonical container ref"
            );
        }
        assert_eq!(
            by_idx(2).body,
            None,
            "an empty body is never a carrier, so the summary has no ref"
        );

        // --- adjacency summary (CSR over dense node idx) ---
        let adj: AdjacencySummarySection =
            bincode::deserialize(&section_payload(SECTION_ADJACENCY_SUMMARY))
                .expect("adjacency summary decodes");
        assert_eq!(adj.in_offsets.len(), 5, "node_count + 1 offsets");
        assert_eq!(adj.out_offsets.len(), 5);
        let in_of = |i: usize| {
            let r = adj.in_offsets[i] as usize..adj.in_offsets[i + 1] as usize;
            (adj.in_nodes[r.clone()].to_vec(), adj.in_edges[r].to_vec())
        };
        let out_of = |i: usize| {
            let r = adj.out_offsets[i] as usize..adj.out_offsets[i + 1] as usize;
            (adj.out_nodes[r.clone()].to_vec(), adj.out_edges[r].to_vec())
        };
        assert_eq!(in_of(0), (vec![], vec![]));
        assert_eq!(out_of(0), (vec![1], vec![0]));
        assert_eq!(
            in_of(1),
            (vec![0, 2], vec![0, 1]),
            "neighbors and edge slots ascend per node"
        );
        assert_eq!(out_of(1), (vec![], vec![]));
        assert_eq!(out_of(2), (vec![1], vec![1]));
        assert_eq!(in_of(3), (vec![], vec![]));
        assert_eq!(
            adj.in_offsets[4] as usize + adj.out_offsets[4] as usize,
            loaded.graph().edge_count() * 2,
            "both endpoints of every edge are cataloged"
        );
    }

    /// One-procedure fixture store for the 5b-1 read-side gates (§11.7 前置:
    /// #221 注 2/注 3/注 4).
    fn gate_fixture_store(dir: &TempDir) -> PathBuf {
        use crate::graph::{RoutineId, RoutineKind, SourceLocation};
        let path = dir.path().join("gates.bincode");
        let mut graph = CodeGraph::new();
        graph.add_node(Node::Procedure {
            id: RoutineId {
                schema: Some("app".to_string()),
                package: None,
                name: "p_gates".to_string(),
                kind: RoutineKind::Procedure,
            },
            location: SourceLocation {
                file: Arc::new(std::path::PathBuf::from("g.sql")),
                line: 1,
            },
            partial: false,
            body_sql: BodySqlSlot::Inline(vec![ProcedureBodySql {
                sql_text: "select 1".to_string(),
                kind: "select".to_string(),
                line: Some(1),
            }]),
        });
        let mut store = GraphStore::from_graph("gates", graph);
        store.save_bincode(&path).unwrap();
        path
    }

    /// 5b-1 前置 #221 注 2: a profile that asks for the GRAPH must get META with
    /// it — `Stored` body pointers without the container binding are the exact
    /// combination that produces `records_missing_error` on first body touch.
    #[test]
    fn should_pin_the_meta_section_whenever_the_graph_is_loaded() {
        use crate::graph::store_envelope::{LoadProfile, SECTION_META};
        let dir = TempDir::new().unwrap();
        let path = gate_fixture_store(&dir);
        let profile = LoadProfile::full().without(SECTION_META);
        let store = GraphStore::load_bincode_with_profile(&path, &profile)
            .expect("a graph-only profile must still bind META implicitly");
        assert_eq!(
            store.project_name, "gates",
            "META was silently skipped instead of pinned to the GRAPH"
        );
        assert_eq!(store.graph().node_count(), 1);
        assert!(
            store.sidecar.is_some(),
            "the container binding must survive a without(META) profile"
        );
    }

    /// 5b-1 前置 #221 注 3: a wanted section's declared `kind` is enforced, so a
    /// future non-bincode kind can never be decoded as one. A section the
    /// profile skips keeps its forward-compatible zero-read behavior.
    #[test]
    fn should_gate_a_wanted_section_on_its_declared_kind() {
        use crate::graph::store_envelope::{
            LoadProfile, SectionTable, SECTION_FINGERPRINTS,
        };
        let dir = TempDir::new().unwrap();
        let path = gate_fixture_store(&dir);
        let mut bytes = std::fs::read(&path).unwrap();
        let table = SectionTable::parse(&bytes, STORE_VERSION).unwrap();
        let idx = table
            .entries
            .iter()
            .position(|e| e.tag == SECTION_FINGERPRINTS)
            .unwrap();
        let kind_at = SectionTable::entry_offset(idx) + 4;
        bytes[kind_at..kind_at + 4].copy_from_slice(&99u32.to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();

        let err = GraphStore::load_bincode(&path)
            .expect_err("an unknown kind on a wanted section must not decode");
        assert!(err.to_string().contains("kind"), "{err}");

        let skipped = GraphStore::load_bincode_with_profile(
            &path,
            &LoadProfile::full().without(SECTION_FINGERPRINTS),
        )
        .expect("a skipped section of unknown kind stays a positional no-op");
        assert_eq!(skipped.graph().node_count(), 1);
    }

    /// 5b-1 前置 #221 注 4: tags at or beyond the LoadProfile word width are
    /// refused rather than silently unaddressable, and section spans must not
    /// overlap — two entries aimed at one payload corrupt every later gate.
    #[test]
    fn should_refuse_overlapping_or_unaddressable_section_tables() {
        use crate::graph::store_envelope::{SectionTable, SECTION_FINGERPRINTS, SECTION_GRAPH, SECTION_MANIFEST};

        // (a) MANIFEST aimed at GRAPH's span.
        let dir = TempDir::new().unwrap();
        let path = gate_fixture_store(&dir);
        let mut bytes = std::fs::read(&path).unwrap();
        let table = SectionTable::parse(&bytes, STORE_VERSION).unwrap();
        let graph_at = SectionTable::entry_offset(
            table
                .entries
                .iter()
                .position(|e| e.tag == SECTION_GRAPH)
                .unwrap(),
        );
        let graph_off =
            u64::from_le_bytes(bytes[graph_at + 8..graph_at + 16].try_into().unwrap());
        let manifest_at = SectionTable::entry_offset(
            table
                .entries
                .iter()
                .position(|e| e.tag == SECTION_MANIFEST)
                .unwrap(),
        );
        bytes[manifest_at + 8..manifest_at + 16].copy_from_slice(&graph_off.to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();
        let err = GraphStore::load_bincode(&path)
            .expect_err("two sections cannot claim the same bytes");
        assert!(
            err.to_string().contains("overlap"),
            "an overlap must be named as such: {err}"
        );

        // (b) a tag the load profile cannot address.
        let dir = TempDir::new().unwrap();
        let path = gate_fixture_store(&dir);
        let mut bytes = std::fs::read(&path).unwrap();
        let table = SectionTable::parse(&bytes, STORE_VERSION).unwrap();
        let fp_at = SectionTable::entry_offset(
            table
                .entries
                .iter()
                .position(|e| e.tag == SECTION_FINGERPRINTS)
                .unwrap(),
        );
        bytes[fp_at..fp_at + 4].copy_from_slice(&40u32.to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();
        let err = GraphStore::load_bincode(&path)
            .expect_err("a tag past the profile mask must fail loudly, not no-op");
        assert!(
            err.to_string().contains("addressable"),
            "the refusal must name the profile range: {err}"
        );
    }
}
