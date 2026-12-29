use crate::parser::{AnchorKind, AnchorSite, ColumnAnalysis};

pub mod builder;
pub mod cluster;
pub mod columns;
pub mod conflict;
pub mod extract;
pub mod format;
pub mod inspect;
pub mod key;
pub mod lineage;
pub mod query;
pub mod runmerge;
pub mod search;
pub mod shard;
pub mod sidecar;
pub mod store;
pub mod store_envelope;
pub mod store_index;
pub mod store_serving;
pub mod traverse;

use bitflags::bitflags;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct JsonMap(pub BTreeMap<String, serde_json::Value>);

impl JsonMap {
    pub fn new() -> Self {
        Self(BTreeMap::new())
    }
}

impl Default for JsonMap {
    fn default() -> Self {
        Self::new()
    }
}

impl Serialize for JsonMap {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            self.0.serialize(serializer)
        } else {
            let json_str = serde_json::to_string(&self.0).unwrap_or_default();
            serializer.serialize_str(&json_str)
        }
    }
}

impl<'de> Deserialize<'de> for JsonMap {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            let map: BTreeMap<String, serde_json::Value> = BTreeMap::deserialize(deserializer)?;
            Ok(JsonMap(map))
        } else {
            let json_str: String = String::deserialize(deserializer)?;
            let map: BTreeMap<String, serde_json::Value> =
                serde_json::from_str(&json_str).unwrap_or_default();
            Ok(JsonMap(map))
        }
    }
}

bitflags! {
    /// Access mode for table references. Bits map 1:1 onto openGauss
    /// table-lock levels L1–L8 (see `graph::conflict`).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub struct AccessMode: u8 {
        const Read                   = 0b0000_0001; // L1 AccessShare
        const Write                  = 0b0000_0010; // L3 RowExclusive
        const LockRead               = 0b0000_0100; // L2 RowShare
        const AccessExclusive        = 0b0000_1000; // L8
        const ShareUpdateExclusive   = 0b0001_0000; // L4
        const Share                  = 0b0010_0000; // L5
        const ShareRowExclusive      = 0b0100_0000; // L6
        const Exclusive              = 0b1000_0000; // L7
    }
}

/// Scope of a call relationship — determined by comparing caller and callee package context.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CallScope {
    /// Call within the same package (highest coupling, internal implementation detail).
    IntraPackage,
    /// Call across different packages (interface-level coupling).
    CrossPackage,
    /// Call to an external/standalone routine.
    External,
}

/// Distinguishes data flow semantics for TableAccess edges.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DataFlowKind {
    /// Runtime DML access (procedure/function → table via SELECT/INSERT/UPDATE/DELETE).
    DmlAccess,
    /// Definition-time dependency (view/materialized view → table).
    DefinitionDependency,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EdgeCategory {
    /// Control flow: one routine invokes another.
    Call,
    /// Structural containment: package→routine, class→method.
    Composition,
    /// Data flow: read/write between routines and tables, structural dependencies.
    DataFlow,
    /// Type/object reference: routine references a type, sequence, trigger, synonym.
    Reference,
    /// Inheritance: extends/implements.
    Inheritance,
}

impl FromStr for EdgeCategory {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_lowercase().as_str() {
            "call" => Ok(EdgeCategory::Call),
            "dataflow" => Ok(EdgeCategory::DataFlow),
            "reference" => Ok(EdgeCategory::Reference),
            "composition" => Ok(EdgeCategory::Composition),
            "inheritance" => Ok(EdgeCategory::Inheritance),
            other => Err(format!(
                "unknown edge type: '{}'. Valid: call, dataflow, reference, composition, inheritance",
                other
            )),
        }
    }
}

/// What kind of write operation was performed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WriteKind {
    Insert,
    InsertSelect,
    Update,
    Delete,
    MergeInsert,
    MergeUpdate,
    MergeDelete,
    SelectInto,
    Truncate,
    AlterTable,
    DropTable,
    CreateIndex,
    CreateIndexConcurrent,
    LockTable,
    Reindex,
    Vacuum,
    VacuumFull,
    Analyze,
    Cluster,
}

/// Stable display label for a [`WriteKind`], shared by detail/trace, exports, and lineage.
/// The snake_case form (`insert_select`) is the canonical on-screen spelling.
pub fn write_kind_label(kind: &WriteKind) -> &'static str {
    match kind {
        WriteKind::Insert => "insert",
        WriteKind::InsertSelect => "insert_select",
        WriteKind::Update => "update",
        WriteKind::Delete => "delete",
        WriteKind::MergeInsert => "merge_insert",
        WriteKind::MergeUpdate => "merge_update",
        WriteKind::MergeDelete => "merge_delete",
        WriteKind::SelectInto => "select_into",
        WriteKind::Truncate => "truncate",
        WriteKind::AlterTable => "alter",
        WriteKind::DropTable => "drop",
        WriteKind::CreateIndex => "create_index",
        WriteKind::CreateIndexConcurrent => "create_index_concurrent",
        WriteKind::LockTable => "lock_table",
        WriteKind::Reindex => "reindex",
        WriteKind::Vacuum => "vacuum",
        WriteKind::VacuumFull => "vacuum_full",
        WriteKind::Analyze => "analyze",
        WriteKind::Cluster => "cluster",
    }
}

/// Serialize `Edge::TableAccess::write_kinds` in a stable order.
///
/// The field is a `HashSet`, so the derived impl emitted its iteration order:
/// two runs on the same input produced different store bytes and different
/// `export --format json` output for an identical graph (issue #175). Sorting by
/// the canonical label keeps the wire format a plain sequence — token spellings
/// and bincode layout are unchanged — while making it a pure function of the
/// content.
fn serialize_sorted_write_kinds<S>(
    kinds: &std::collections::HashSet<WriteKind>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    let mut sorted: Vec<&WriteKind> = kinds.iter().collect();
    sorted.sort_by_key(|kind| write_kind_label(kind));
    sorted.serialize(serializer)
}

pub fn is_ddl_write_kind(kind: &WriteKind) -> bool {
    matches!(
        kind,
        WriteKind::Truncate
            | WriteKind::AlterTable
            | WriteKind::DropTable
            | WriteKind::CreateIndex
            | WriteKind::CreateIndexConcurrent
            | WriteKind::Reindex
            | WriteKind::Cluster
    )
}

fn is_ops_write_kind(kind: &WriteKind) -> bool {
    matches!(
        kind,
        WriteKind::LockTable | WriteKind::Vacuum | WriteKind::VacuumFull | WriteKind::Analyze
    )
}

fn ddl_display_label(kind: &WriteKind) -> &'static str {
    match kind {
        WriteKind::CreateIndex | WriteKind::CreateIndexConcurrent => "create_index",
        other => write_kind_label(other),
    }
}

pub fn highest_lock_level(modes: AccessMode) -> Option<u8> {
    if modes.contains(AccessMode::AccessExclusive) {
        Some(8)
    } else if modes.contains(AccessMode::Exclusive) {
        Some(7)
    } else if modes.contains(AccessMode::ShareRowExclusive) {
        Some(6)
    } else if modes.contains(AccessMode::Share) {
        Some(5)
    } else if modes.contains(AccessMode::ShareUpdateExclusive) {
        Some(4)
    } else if modes.contains(AccessMode::Write) {
        Some(3)
    } else if modes.contains(AccessMode::LockRead) {
        Some(2)
    } else if modes.contains(AccessMode::Read) {
        Some(1)
    } else {
        None
    }
}

/// Access-mode label content for a TableAccess edge, e.g. `R`, `W:insert_select,delete`
/// or `R,W:update` — the style `detail` shows on CALLERS lines (wrapped in `[...]` by
/// the caller). `None` when the edge carries no access mode at all.
pub fn access_mode_label(
    modes: AccessMode,
    write_kinds: &std::collections::HashSet<WriteKind>,
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if modes.contains(AccessMode::Read) {
        parts.push("R".to_string());
    }
    if modes.contains(AccessMode::Write) {
        let mut wk: Vec<&str> = write_kinds
            .iter()
            .filter(|k| !is_ddl_write_kind(k) && !is_ops_write_kind(k))
            .map(write_kind_label)
            .collect();
        wk.sort_unstable();
        if wk.is_empty() {
            parts.push("W".to_string());
        } else {
            parts.push(format!("W:{}", wk.join(",")));
        }
    }
    if modes.contains(AccessMode::LockRead) {
        parts.push("lock".to_string());
    }
    let highest = highest_lock_level(modes);
    let has_ddl = write_kinds.iter().any(is_ddl_write_kind);
    if let Some(level) = highest {
        if level >= 4 || has_ddl {
            parts.push(format!("L{level}"));
        }
    }
    if has_ddl {
        let mut d: Vec<&str> = write_kinds
            .iter()
            .filter(|k| is_ddl_write_kind(k))
            .map(ddl_display_label)
            .collect();
        d.sort_unstable();
        d.dedup();
        parts.push(format!("D:{}", d.join(",")));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(","))
    }
}

/// Whether a routine is a procedure or a function.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RoutineKind {
    Procedure,
    Function,
}

/// Unique identifier for a stored procedure or function (unified).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RoutineId {
    pub schema: Option<String>,
    pub package: Option<String>,
    pub name: String,
    pub kind: RoutineKind,
}

impl RoutineId {
    pub fn from_qualified_name(qualified: &str, kind: RoutineKind) -> Self {
        if let Some((schema, name)) = qualified.rsplit_once('.') {
            Self {
                schema: Some(schema.to_string()),
                package: None,
                name: name.to_string(),
                kind,
            }
        } else {
            Self {
                schema: None,
                package: None,
                name: qualified.to_string(),
                kind,
            }
        }
    }

    pub fn from_object_name(parts: &[ogsql_parser::Ident], kind: RoutineKind) -> Self {
        match parts.len() {
            0 => Self {
                schema: None,
                package: None,
                name: String::new(),
                kind,
            },
            1 => Self {
                schema: None,
                package: None,
                name: parts[0].to_string(),
                kind,
            },
            _ => Self {
                schema: Some(parts[..parts.len() - 1].join(".")),
                package: None,
                name: parts[parts.len() - 1].to_string(),
                kind,
            },
        }
    }

    pub fn normalized(&self) -> Self {
        Self {
            schema: self.schema.as_ref().map(|s| s.to_lowercase()),
            package: self.package.as_ref().map(|p| p.to_lowercase()),
            name: self.name.to_lowercase(),
            kind: self.kind,
        }
    }
}

impl fmt::Display for RoutineId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (&self.schema, &self.package) {
            (Some(s), Some(p)) => write!(f, "{}.{}.{}", s, p, self.name),
            (Some(s), None) => write!(f, "{}.{}", s, self.name),
            (None, Some(p)) => write!(f, "{}.{}", p, self.name),
            (None, None) => write!(f, "{}", self.name),
        }
    }
}

/// Source location within a file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceLocation {
    pub file: Arc<PathBuf>,
    pub line: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnSummary {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub is_primary_key: bool,
    #[serde(default)]
    pub default_value: Option<String>,
    #[serde(default)]
    pub comment: Option<String>,
}

/// Records the source table column that a view column is derived from.
// TODO: wire this into builder + format_referenced_tables for reliable column lineage
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[allow(dead_code)]
pub struct ViewColumnSource {
    pub view_column: String,
    pub table_schema: Option<String>,
    pub table_name: String,
    pub table_column: String,
    pub data_type: Option<String>,
}

/// Partition strategy for a table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PartitionInfo {
    Range {
        columns: Vec<String>,
        #[serde(default)]
        partitions: Vec<String>,
    },
    List {
        columns: Vec<String>,
        #[serde(default)]
        partitions: Vec<String>,
    },
    Hash {
        columns: Vec<String>,
        #[serde(default)]
        partitions_count: Option<u32>,
    },
}

/// Distribution strategy for a distributed table (openGauss/GaussDB).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DistributeInfo {
    Hash { columns: Vec<String> },
    Replication,
    RoundRobin { columns: Vec<String> },
    Modulo { columns: Vec<String> },
}

/// Describes why an index exists — standalone CREATE INDEX or via a constraint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IndexConstraint {
    /// Index backs a PRIMARY KEY constraint.
    PrimaryKey,
    /// Index backs a UNIQUE constraint.
    Unique,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcedureBodySql {
    pub sql_text: String,
    pub kind: String,
    pub line: Option<usize>,
}

/// Where a routine's body SQL fragments live: inline in the graph, or in the
/// records sidecar with only a pointer here (issue #202 Tier 4, stage 4b-2).
///
/// `Inline` owns a `Vec`, so this type **cannot be `Copy`** — the design doc's
/// §4.1 note claiming otherwise was wrong. Tier 4 needs the slot to be small and
/// cheap to move, which `Clone` already gives.
///
/// Serialized inside `Node`, so the variant order is part of the store layout and
/// must stay feature-independent; `guard_body_sql_slot_variant_indices` pins the
/// bincode discriminants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BodySqlSlot {
    /// The fragments themselves. Every store before 4b-2 wrote this variant.
    Inline(Vec<ProcedureBodySql>),
    /// The fragments live in `.codeweb/store.bincode.records`. The two counts are
    /// duplicated here on purpose: `stats` and the truncation display answer
    /// "how many fragments, how many bytes" from the graph alone, no sidecar read.
    Stored {
        sidecar: sidecar::SidecarRef,
        fragment_count: u32,
        total_bytes: u32,
    },
}

impl Default for BodySqlSlot {
    fn default() -> Self {
        Self::Inline(Vec::new())
    }
}

impl From<Vec<ProcedureBodySql>> for BodySqlSlot {
    fn from(fragments: Vec<ProcedureBodySql>) -> Self {
        Self::Inline(fragments)
    }
}

impl BodySqlSlot {
    /// Whether the routine has no body SQL at all. A `Stored` slot with zero
    /// fragments never gets written (nothing to externalize), so that branch is
    /// defensive rather than reachable.
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Inline(fragments) => fragments.is_empty(),
            Self::Stored { fragment_count, .. } => *fragment_count == 0,
        }
    }

    /// Fragment count without touching the sidecar.
    pub fn fragment_count(&self) -> usize {
        match self {
            Self::Inline(fragments) => fragments.len(),
            Self::Stored { fragment_count, .. } => *fragment_count as usize,
        }
    }

    /// The inline fragments, or `None` when they are in the sidecar. Callers that
    /// get `None` must go through `GraphStore::node_body_sql` instead of assuming
    /// an empty body.
    pub fn as_inline(&self) -> Option<&Vec<ProcedureBodySql>> {
        match self {
            Self::Inline(fragments) => Some(fragments),
            Self::Stored { .. } => None,
        }
    }

    /// Whether the payload needs a sidecar read.
    pub fn is_stored(&self) -> bool {
        matches!(self, Self::Stored { .. })
    }
}

/// Serde bridge keeping the two on-disk shapes that `body_sql` has to serve.
///
/// JSON (`is_human_readable() == true`, i.e. `serde_json`) keeps the pre-4b-2
/// array shape `"body_sql": [...]`; bincode 1.3.3 reports `false` and gets the
/// derived variant encoding, so no `Stored` pointer can be mistaken for a body.
/// A `Stored` slot has no array to show — its bytes are in a file JSON cannot
/// reference — so exporting one fails loudly instead of emitting `[]`. Export
/// paths hydrate first; see `GraphStore::hydrate_body_sql`.
mod body_sql_slot_serde {
    use super::{BodySqlSlot, ProcedureBodySql};
    use serde::{de::Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(slot: &BodySqlSlot, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            match slot.as_inline() {
                Some(fragments) => fragments.serialize(serializer),
                None => Err(serde::ser::Error::custom(
                    "body_sql is in the records sidecar; hydrate it before JSON export",
                )),
            }
        } else {
            slot.serialize(serializer)
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BodySqlSlot, D::Error> {
        if deserializer.is_human_readable() {
            Vec::<ProcedureBodySql>::deserialize(deserializer).map(BodySqlSlot::Inline)
        } else {
            BodySqlSlot::deserialize(deserializer)
        }
    }
}

/// Inline copy of the tables a `TableAccess`/`DependsOn` edge reads, kept beside the
/// [`ColumnDataSlot`] so the columns/lineage consumers answer "which tables" without
/// a sidecar hydrate.
///
/// A boxed slice, not a `Vec`: `Box<[Box<str>]>` is 16 B resident instead of 24 B and
/// serializes to the identical sequence on the wire, so it changes neither the bincode
/// layout nor the JSON shape versus the `Vec<String>` it replaces.
pub type ReadTablesInline = Box<[Box<str>]>;

/// Zero-allocation view over a [`ColumnDataSlot`]'s inline `read_tables`, hiding the
/// `Vec<String>` (from an `Inline` analysis) versus `Box<[Box<str>]>` (from a `Stored`
/// slot) split so the lineage hop filter iterates `&str` without a sidecar read.
pub enum ReadTablesRefs<'a> {
    None,
    Inline(std::slice::Iter<'a, String>),
    Stored(std::slice::Iter<'a, Box<str>>),
}

impl<'a> Iterator for ReadTablesRefs<'a> {
    type Item = &'a str;
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            ReadTablesRefs::None => None,
            ReadTablesRefs::Inline(it) => it.next().map(String::as_str),
            ReadTablesRefs::Stored(it) => it.next().map(Box::<str>::as_ref),
        }
    }
}

/// Where a `TableAccess`/`DependsOn` edge's `column_analysis` payload lives: inline in
/// the graph during build (edge merging needs it there) or as a pointer into the records
/// sidecar at rest (issue #202 Tier 4, stage 4c).
///
/// `Inline` owns a `Box<ColumnAnalysis>` and `Stored` owns a boxed `read_tables`, so
/// this type **cannot be `Copy`** — the same `Clone`-only reality as [`BodySqlSlot`],
/// and the same design-doc §5.1 `Copy` claim that does not survive `Box`.
///
/// Serialized inside `Edge`, so the variant order is part of the store layout and must
/// stay feature-independent; `guard_column_data_slot_variant_indices` pins the bincode
/// discriminants. The `Empty`/`Inline` split mirrors the field this replaces:
/// `Empty` == the old `None`, `Inline(ca)` == the old `Some(Box::new(ca))`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub enum ColumnDataSlot {
    /// The edge carries no column analysis. Replaces `Option::None`.
    #[default]
    Empty,
    /// The full analysis, resident in the graph. Build/merge-time state; every store
    /// before 4c wrote the equivalent `Some(..)` here.
    Inline(Box<ColumnAnalysis>),
    /// The analysis lives in `.codeweb/store.bincode.records`. `mapping_count` and
    /// `read_tables` are duplicated inline so the common "how many mappings / which
    /// tables" consumers answer from the graph alone — no sidecar read (issue #202
    /// §5.2). `edge_kind_tag` records which `Edge` variant the record decodes back
    /// into, so the reader reconstructs `TableAccess` vs `DependsOn` correctly.
    Stored {
        sidecar: sidecar::SidecarRef,
        /// `column_mappings.len()`, kept inline for lineage diagnostics
        /// (`edges_without_column_data`).
        mapping_count: u32,
        /// The owning `Edge` variant's declaration index — see [`Edge::kind_tag`].
        edge_kind_tag: u8,
        read_tables: ReadTablesInline,
    },
}

impl ColumnDataSlot {
    /// Whether the edge has no column analysis at all (the old `Option::is_none`).
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    /// `column_mappings.len()` without touching the sidecar. Backs the
    /// `edges_without_column_data` diagnostic: a `Stored` slot whose record holds an
    /// empty `column_mappings` still reports `0` here.
    pub fn mapping_count(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Inline(analysis) => analysis.column_mappings.len(),
            Self::Stored { mapping_count, .. } => *mapping_count as usize,
        }
    }

    /// Which `Edge` variant a `Stored` record decodes back into; `None` for the
    /// in-graph forms, which are already the right variant.
    pub fn edge_kind_tag(&self) -> Option<u8> {
        match self {
            Self::Stored { edge_kind_tag, .. } => Some(*edge_kind_tag),
            _ => None,
        }
    }

    /// The inline analysis, or `None` when it is in the sidecar. Callers that get
    /// `None` must hydrate through the store rather than assume an empty analysis.
    pub fn as_inline(&self) -> Option<&ColumnAnalysis> {
        match self {
            Self::Inline(analysis) => Some(analysis),
            _ => None,
        }
    }

    /// Whether the edge's `read_tables` set is answerable **without** a sidecar read.
    ///
    /// `Inline` mirrors the `ColumnAnalysis.read_tables` option: `true` only once the
    /// builder populated it (issue #147 statement scoping), `false` for a pre-#147 edge
    /// so lineage falls back to connecting all of a routine's reads/writes. `Stored` is
    /// always `true` because [`Self::from_inline`] only converts a slot whose
    /// `read_tables` is already `Some` — an un-populated edge stays `Inline` and keeps
    /// the `false` branch, so the tri-state survives the flush. `Empty` is `false`.
    pub fn has_inline_read_tables(&self) -> bool {
        match self {
            Self::Empty => false,
            Self::Inline(analysis) => analysis.read_tables.is_some(),
            Self::Stored { .. } => true,
        }
    }

    /// Iterate the edge's `read_tables` with no allocation and no sidecar read, for the
    /// lineage hop filter that runs per candidate edge (§5.2: hydrating a 51 B payload to
    /// avoid a 51 B inline copy would re-buy the amplification the slot removed). Reads
    /// from the `ColumnAnalysis` when `Inline`, from the boxed slice when `Stored`.
    /// Yields nothing when [`Self::has_inline_read_tables`] is `false`; a present-but-empty
    /// set (a bare `UPDATE t SET ...`) is a legitimate empty iteration, not a fallback.
    pub fn read_tables_refs(&self) -> ReadTablesRefs<'_> {
        match self {
            Self::Empty => ReadTablesRefs::None,
            Self::Inline(analysis) => match analysis.read_tables.as_ref() {
                Some(tables) => ReadTablesRefs::Inline(tables.iter()),
                None => ReadTablesRefs::None,
            },
            Self::Stored { read_tables, .. } => ReadTablesRefs::Stored(read_tables.iter()),
        }
    }

    /// The inline `read_tables` a `Stored` slot carries, or `None`. `Inline` keeps its
    /// `read_tables` inside the `ColumnAnalysis`, not in this slot.
    pub fn read_tables_inline(&self) -> Option<&ReadTablesInline> {
        match self {
            Self::Stored { read_tables, .. } => Some(read_tables),
            _ => None,
        }
    }

    /// Whether the payload needs a sidecar read.
    pub fn is_stored(&self) -> bool {
        matches!(self, Self::Stored { .. })
    }

    /// The inline analysis as an owned `Option<Box<ColumnAnalysis>>`, for export DTOs still
    /// shaped that way. `Empty` yields `None`; a `Stored` slot also yields `None` because its
    /// bytes are not in the graph — callers hydrate first: a persisted store through
    /// `GraphStore::edge_column_analysis`, and the build-time merge through its injected
    /// hydrate provider (4c-2 spills `Inline` → `Stored` during chunked builds).
    pub fn to_owned_option(&self) -> Option<Box<ColumnAnalysis>> {
        self.as_inline().map(|analysis| Box::new(analysis.clone()))
    }

    /// Build the `Stored` form of a slot from a live `Inline` analysis that `flush_records`
    /// has just written to the sidecar at `reference`. `mapping_count` and `read_tables`
    /// are lifted out of the analysis so the common consumers answer them without a hydrate
    /// (§5.2); `tag` is the owning `Edge` variant's [`Edge::kind_tag`], which tells the
    /// reader whether the record is a full `ColumnAnalysis` (`TableAccess`) or a bare
    /// `Vec<ColumnMapping>` (`DependsOn`, §5.3 row 7).
    pub fn stored_from_inline(
        reference: sidecar::SidecarRef,
        analysis: &ColumnAnalysis,
        tag: u8,
    ) -> Self {
        let read_tables: ReadTablesInline = analysis
            .read_tables
            .as_ref()
            .map(|tables| {
                tables
                    .iter()
                    .map(|t| -> Box<str> { t.as_str().into() })
                    .collect()
            })
            .unwrap_or_default();
        Self::Stored {
            sidecar: reference,
            mapping_count: analysis.column_mappings.len() as u32,
            edge_kind_tag: tag,
            read_tables,
        }
    }
}

/// `None` → `Empty`, `Some(b)` → `Inline(b)`. Lets builders that already produce the
/// pre-4c `Option<Box<ColumnAnalysis>>` hand their value over with `.into()` instead of
/// rewriting every branch.
impl From<Option<Box<ColumnAnalysis>>> for ColumnDataSlot {
    fn from(option: Option<Box<ColumnAnalysis>>) -> Self {
        match option {
            None => Self::Empty,
            Some(analysis) => Self::Inline(analysis),
        }
    }
}

impl From<ColumnAnalysis> for ColumnDataSlot {
    fn from(analysis: ColumnAnalysis) -> Self {
        Self::Inline(Box::new(analysis))
    }
}

/// Serde bridge keeping the two on-disk shapes `column_analysis` has to serve, exactly
/// mirroring [`body_sql_slot_serde`] for `body_sql`.
///
/// JSON (`is_human_readable() == true`) keeps the pre-4c `Option` shape — `null` for
/// `Empty`, the bare analysis object for `Inline` — so existing export consumers read it
/// unchanged; a `Stored` slot has no object to show (its bytes are in a file JSON cannot
/// reference) so exporting one fails loudly and callers hydrate first. bincode 1.3.3
/// reports `false` and gets the derived variant encoding (the change that bumps
/// `STORE_VERSION`).
mod column_data_slot_serde {
    use super::{ColumnAnalysis, ColumnDataSlot};
    use serde::{de::Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(
        slot: &ColumnDataSlot,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            match slot {
                ColumnDataSlot::Empty => serializer.serialize_none(),
                ColumnDataSlot::Inline(analysis) => analysis.serialize(serializer),
                ColumnDataSlot::Stored { .. } => Err(serde::ser::Error::custom(
                    "column_analysis is in the records sidecar; hydrate it before JSON export",
                )),
            }
        } else {
            slot.serialize(serializer)
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<ColumnDataSlot, D::Error> {
        if deserializer.is_human_readable() {
            Option::<ColumnAnalysis>::deserialize(deserializer).map(|option| match option {
                None => ColumnDataSlot::Empty,
                Some(analysis) => ColumnDataSlot::Inline(Box::new(analysis)),
            })
        } else {
            ColumnDataSlot::deserialize(deserializer)
        }
    }
}

/// A node in the call graph.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Node {
    /// A resolved stored procedure.
    Procedure {
        id: RoutineId,
        location: SourceLocation,
        #[serde(default)]
        partial: bool,
        #[serde(default, with = "body_sql_slot_serde")]
        body_sql: BodySqlSlot,
    },
    /// A resolved SQL function.
    Function {
        id: RoutineId,
        location: SourceLocation,
        #[serde(default)]
        partial: bool,
        #[serde(default, with = "body_sql_slot_serde")]
        body_sql: BodySqlSlot,
    },
    /// An unresolved call target (e.g. dynamic SQL).
    #[allow(clippy::box_collection)]
    Unresolved {
        raw_expr: Box<String>,
        context: Box<String>,
    },

    /// A MyBatis/iBatis mapped statement from XML.
    MappedStatement {
        namespace: String,
        statement_id: String,
        kind: String,
        xml_file: PathBuf,
        line: usize,
        #[serde(default)]
        sql: Option<String>,
    },

    /// SQL extracted from Java source (annotations, JDBC calls, constants).
    JavaSql {
        class_name: Option<String>,
        method_name: Option<String>,
        extraction_method: String,
        java_file: PathBuf,
        line: usize,
        #[serde(default)]
        sql: Option<String>,
    },

    /// A Java method declaration.
    JavaMethod {
        fqn: String,
        class_fqn: String,
        name: String,
        signature: String,
        file: PathBuf,
        line: usize,
    },
    /// A Java class or interface declaration.
    JavaClass {
        fqn: String,
        name: String,
        package: Option<String>,
        file: PathBuf,
        line: usize,
    },
    /// A database table.
    #[allow(clippy::box_collection)]
    Table {
        schema: Option<String>,
        name: String,
        /// true when table has a DDL definition (CREATE TABLE), false when only inferred from DML references.
        #[serde(default)]
        explicit: bool,
        /// true when table belongs to a known system schema (pg_catalog, sys, dbe_*, etc.).
        #[serde(default)]
        system: bool,
        /// None when table node was created implicitly (referenced but not parsed from DDL).
        #[serde(default)]
        location: Option<SourceLocation>,
        #[serde(default)]
        columns: Box<Vec<ColumnSummary>>,
        #[serde(default)]
        partition_by: Option<Box<PartitionInfo>>,
        #[serde(default)]
        distribute_by: Option<Box<DistributeInfo>>,
        #[serde(default)]
        tablespace: Option<String>,
        #[serde(default)]
        temporary: bool,
        #[serde(default)]
        unlogged: bool,
        #[serde(default)]
        ddl_source: Option<Box<String>>,
    },
    #[allow(dead_code)]
    #[allow(clippy::box_collection)]
    View {
        schema: Option<String>,
        name: String,
        /// true when view has a DDL definition (CREATE VIEW), false when only inferred from DML references.
        #[serde(default)]
        explicit: bool,
        /// true when view belongs to a known system schema (pg_catalog, sys, information_schema, etc.).
        #[serde(default)]
        system: bool,
        #[serde(default)]
        location: Option<SourceLocation>,
        #[serde(default)]
        columns: Box<Vec<ColumnSummary>>,
        #[serde(default)]
        ddl_source: Option<Box<String>>,
    },
    Package {
        schema: Option<String>,
        name: String,
        location: SourceLocation,
    },
    Trigger {
        name: String,
        table: Vec<String>,
        location: SourceLocation,
    },
    /// A user-defined TYPE (composite, enum, range, base, table-of, shell).
    Type {
        schema: Option<String>,
        name: String,
        type_kind: String,
        location: SourceLocation,
    },
    /// A database SEQUENCE.
    Sequence {
        schema: Option<String>,
        name: String,
        /// true when sequence has a DDL definition (CREATE SEQUENCE), false when
        /// only inferred from seq.nextval / currval / setval references.
        #[serde(default)]
        explicit: bool,
        /// None when sequence node was created implicitly (referenced but not parsed from DDL).
        #[serde(default)]
        location: Option<SourceLocation>,
    },
    /// A database INDEX.
    Index {
        name: Option<String>,
        table_schema: Option<String>,
        table_name: String,
        unique: bool,
        #[serde(default)]
        global: bool,
        #[serde(default)]
        index_method: Option<String>,
        #[serde(default)]
        columns: Vec<String>,
        #[serde(default)]
        tablespace: Option<String>,
        #[serde(default)]
        where_clause: Option<String>,
        #[serde(default)]
        constraint: Option<IndexConstraint>,
        location: SourceLocation,
    },
    /// A MATERIALIZED VIEW.
    #[allow(clippy::box_collection)]
    MaterializedView {
        schema: Option<String>,
        name: String,
        location: SourceLocation,
        #[serde(default)]
        columns: Box<Vec<ColumnSummary>>,
        #[serde(default)]
        ddl_source: Option<Box<String>>,
    },
    /// A database SYNONYM (alias for another object).
    Synonym {
        schema: Option<String>,
        name: String,
        target_schema: Option<String>,
        target_name: String,
        location: SourceLocation,
    },
    /// A scheduled EVENT (openGauss JOB).
    Event {
        name: String,
        location: SourceLocation,
    },
    /// A built-in SQL function (COUNT, SUBSTR, DBE_OUTPUT.PUT_LINE, ...).
    ///
    /// Created on-demand when a FunctionCall tagged `builtin: Some(..)` is
    /// encountered during extraction. Deduplication key: lowercased `name`.
    BuiltinFunction {
        name: String,
        category: String,
        domain: String,
        location: SourceLocation,
    },
    #[allow(clippy::box_collection)]
    Custom {
        type_name: Box<String>,
        label: Box<String>,
        key_fields: Box<BTreeMap<String, String>>,
        properties: Box<JsonMap>,
        location: Option<SourceLocation>,
    },
    /// A JSP page that contains embedded SQL.
    JspPage {
        path: PathBuf,
        display_name: String,
        #[serde(default)]
        line: usize,
        #[serde(default)]
        url_pattern: Option<String>,
    },
    /// SQL extracted from a JSP page (scriptlet, declaration, or JSTL tag).
    JspSql {
        sql: String,
        file: PathBuf,
        line: usize,
        kind: crate::parser::jsp_types::JspSqlKind,
        #[serde(default)]
        parsed: bool,
    },
}

/// Returns the short type tag string for a node (e.g. "proc", "table", "mapper").
pub fn node_type_tag(node: &Node) -> &'static str {
    match node {
        Node::Procedure { partial: true, .. } => "proc*",
        Node::Procedure { .. } => "proc",
        Node::Function { partial: true, .. } => "func*",
        Node::Function { .. } => "func",
        Node::Unresolved { .. } => "unres",
        Node::MappedStatement { .. } => "mapper",
        Node::JavaSql { .. } => "sql",
        Node::JavaMethod { .. } => "method",
        Node::JavaClass { .. } => "class",
        Node::Table {
            explicit: false, ..
        } => "table*",
        Node::Table { .. } => "table",
        Node::View {
            explicit: false, ..
        } => "view*",
        Node::View { .. } => "view",
        Node::Package { .. } => "pkg",
        Node::Trigger { .. } => "trigger",
        Node::Type { .. } => "type",
        Node::Sequence {
            explicit: false, ..
        } => "seq*",
        Node::Sequence { .. } => "seq",
        Node::Index { .. } => "index",
        Node::MaterializedView { .. } => "mview",
        Node::Synonym { .. } => "synonym",
        Node::Event { .. } => "event",
        Node::BuiltinFunction { .. } => "builtin",
        Node::Custom { .. } => "custom",
        Node::JspPage { .. } => "jsp",
        Node::JspSql { .. } => "jspsql",
    }
}

/// Human-readable display name for a node, suitable for CLI output.
///
/// Unlike [`NodeKey`] (which is a stable internal identifier based on full
/// paths), this returns a readable name — for JspPage/JspSql it uses a
/// shortened relative path, for others it falls back to [`NodeKey::to_string`].
pub fn node_display_name(node: &Node) -> String {
    if let Node::JspPage {
        ref display_name, ..
    } = node
    {
        return format!("jsp:{}", display_name);
    }
    if let Node::JspSql { ref file, line, .. } = node {
        // 展示名口径：jsp feature 下走 jsp_preprocessor 的统一缩短规则，
        // 其余构建（如嵌入形态）退回完整路径——展示差异不影响持久化布局。
        #[cfg(feature = "jsp")]
        let short = crate::parser::jsp_preprocessor::compute_display_name(file);
        #[cfg(not(feature = "jsp"))]
        let short = file.to_string_lossy().into_owned();
        return format!("jspsql:{}:{}", short, line);
    }
    key::NodeKey::from_node(node).to_string()
}

/// Returns a detailed sub-type tag for nodes that have internal categories.
///
/// For [`Node::BuiltinFunction`], the sub-tag distinguishes operators,
/// hints, and regular functions (e.g. "builtin:op", "builtin:hint",
/// "builtin:func"). Falls back to [`node_type_tag`] for all other node
/// types.
pub fn node_sub_type_tag(node: &Node) -> std::borrow::Cow<'static, str> {
    if let Node::BuiltinFunction { category, .. } = node {
        match category.as_str() {
            "Operator" => return std::borrow::Cow::Borrowed("builtin:op"),
            "Hint" => return std::borrow::Cow::Borrowed("builtin:hint"),
            "Special" => return std::borrow::Cow::Borrowed("builtin:special"),
            _ => return std::borrow::Cow::Borrowed("builtin:func"),
        }
    }
    std::borrow::Cow::Borrowed(node_type_tag(node))
}

/// An edge in the call graph.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(clippy::enum_variant_names)]
pub enum Edge {
    DirectCall {
        scope: CallScope,
        location: SourceLocation,
    },
    DynamicCall {
        raw_expr: String,
        location: SourceLocation,
    },

    CallsProcedure {
        location: SourceLocation,
    },
    InvokesMapper {
        location: SourceLocation,
    },

    CallsJava {
        location: SourceLocation,
    },
    /// A procedure/function calls a built-in SQL function.
    UsesBuiltinFunction {
        location: SourceLocation,
    },
    ContainsMethod,
    ContainsSql,
    Extends {
        location: SourceLocation,
    },
    Implements {
        location: SourceLocation,
    },
    TableAccess {
        flow_kind: DataFlowKind,
        modes: AccessMode,
        /// Sorted on the wire — see [`serialize_sorted_write_kinds`].
        #[serde(serialize_with = "serialize_sorted_write_kinds")]
        write_kinds: std::collections::HashSet<WriteKind>,
        location: SourceLocation,
        #[serde(default, with = "column_data_slot_serde")]
        column_analysis: ColumnDataSlot,
    },
    DependsOn {
        location: SourceLocation,
        #[serde(default, with = "column_data_slot_serde")]
        column_analysis: ColumnDataSlot,
    },
    ContainsRoutine,
    TriggersRoutine {
        location: SourceLocation,
    },
    ReferencesType {
        location: SourceLocation,
    },
    UsesSequence {
        location: SourceLocation,
    },
    IndexesTable {
        location: SourceLocation,
    },
    AliasesObject {
        location: SourceLocation,
    },
    CustomEdge {
        type_name: String,
        properties: JsonMap,
        location: Option<SourceLocation>,
    },

    /// Compile-time schema anchor: `%TYPE` / table-level `%ROWTYPE` (issue #158).
    /// Category = Reference. Visible in detail/trace/impact; excluded from
    /// lineage, conflicts, --summarize-tables, and community weighting.
    AnchorsOn {
        kind: AnchorKind,
        column: Option<String>,
        site: AnchorSite,
        location: SourceLocation,
    },
}

/// The call graph itself.
pub type CodeGraph = petgraph::Graph<Node, Edge>;

/// Remove a batch of edges by index, leaving no survivors.
///
/// `petgraph::Graph::remove_edge` is a swap-remove: it moves the *last* edge
/// into the freed slot. Removing a batch in arbitrary order therefore turns a
/// later removal into a silent no-op whenever the swapped-in edge was itself
/// pending removal, leaving a duplicate behind (issue #175 made `analyze` emit
/// a fluctuating edge count exactly this way). Removing in descending index
/// order keeps every pending index valid, since higher indices are gone before
/// a lower slot can receive one. Same pattern as `resolve_unresolved_nodes`
/// and `GraphStore::dedup`.
pub fn remove_edges_descending(
    graph: &mut CodeGraph,
    mut indices: Vec<petgraph::graph::EdgeIndex>,
) {
    indices.sort_unstable();
    indices.dedup();
    for idx in indices.into_iter().rev() {
        graph.remove_edge(idx);
    }
}

impl Edge {
    pub fn category(&self) -> EdgeCategory {
        match self {
            Edge::DirectCall { .. }
            | Edge::DynamicCall { .. }
            | Edge::CallsProcedure { .. }
            | Edge::InvokesMapper { .. }
            | Edge::CallsJava { .. }
            | Edge::UsesBuiltinFunction { .. } => EdgeCategory::Call,
            Edge::ContainsRoutine | Edge::ContainsMethod => EdgeCategory::Composition,
            Edge::ContainsSql => EdgeCategory::Composition,
            Edge::TableAccess { .. } | Edge::DependsOn { .. } => EdgeCategory::DataFlow,
            Edge::TriggersRoutine { .. }
            | Edge::ReferencesType { .. }
            | Edge::UsesSequence { .. }
            | Edge::IndexesTable { .. }
            | Edge::AliasesObject { .. }
            | Edge::AnchorsOn { .. } => EdgeCategory::Reference,
            Edge::Extends { .. } | Edge::Implements { .. } => EdgeCategory::Inheritance,
            Edge::CustomEdge { .. } => EdgeCategory::Reference,
        }
    }

    /// The variant's declaration index, which is also its bincode variant discriminant.
    ///
    /// `ColumnDataSlot::Stored { edge_kind_tag }` records which variant a sidecar record
    /// decodes back into; this is the single hand-authored mapping and
    /// `should_keep_edge_kind_tag_in_sync_with_serde_discriminants` pins it to serde, so
    /// inserting or reordering a variant cannot silently mis-tag stored records.
    pub fn kind_tag(&self) -> u8 {
        match self {
            Edge::DirectCall { .. } => 0,
            Edge::DynamicCall { .. } => 1,
            Edge::CallsProcedure { .. } => 2,
            Edge::InvokesMapper { .. } => 3,
            Edge::CallsJava { .. } => 4,
            Edge::UsesBuiltinFunction { .. } => 5,
            Edge::ContainsMethod => 6,
            Edge::ContainsSql => 7,
            Edge::Extends { .. } => 8,
            Edge::Implements { .. } => 9,
            Edge::TableAccess { .. } => 10,
            Edge::DependsOn { .. } => 11,
            Edge::ContainsRoutine => 12,
            Edge::TriggersRoutine { .. } => 13,
            Edge::ReferencesType { .. } => 14,
            Edge::UsesSequence { .. } => 15,
            Edge::IndexesTable { .. } => 16,
            Edge::AliasesObject { .. } => 17,
            Edge::CustomEdge { .. } => 18,
            Edge::AnchorsOn { .. } => 19,
        }
    }
}

pub fn determine_call_scope(caller: &RoutineId, callee: &RoutineId) -> CallScope {
    match (&caller.package, &callee.package) {
        (Some(a), Some(b)) if a.eq_ignore_ascii_case(b) => CallScope::IntraPackage,
        (Some(_), Some(_)) => CallScope::CrossPackage,
        _ => CallScope::External,
    }
}

fn extract_routine_id(node: &Node) -> Option<RoutineId> {
    match node {
        Node::Procedure { id, .. } | Node::Function { id, .. } => Some(id.clone()),
        _ => None,
    }
}

impl Node {
    #[allow(dead_code)]
    pub fn file(&self) -> &Path {
        match self {
            Node::Procedure { location, .. } => &location.file,
            Node::Function { location, .. } => &location.file,
            Node::Unresolved { .. } => Path::new(""),
            Node::MappedStatement { xml_file, .. } => xml_file,
            Node::JavaSql { java_file, .. } => java_file,
            Node::JavaMethod { file, .. } => file,
            Node::JavaClass { file, .. } => file,
            Node::Table { location, .. } => location
                .as_ref()
                .map(|l| l.file.as_path())
                .unwrap_or(Path::new("")),
            Node::View { location, .. } => location
                .as_ref()
                .map(|l| l.file.as_path())
                .unwrap_or(Path::new("")),
            Node::Package { location, .. } => &location.file,
            Node::Trigger { location, .. } => &location.file,
            Node::Type { location, .. } => &location.file,
            Node::Sequence { location, .. } => location
                .as_ref()
                .map(|l| l.file.as_path())
                .unwrap_or(Path::new("")),
            Node::Index { location, .. } => &location.file,
            Node::MaterializedView { location, .. } => &location.file,
            Node::Synonym { location, .. } => &location.file,
            Node::Event { location, .. } => &location.file,
            Node::BuiltinFunction { location, .. } => &location.file,
            Node::Custom { location, .. } => location
                .as_ref()
                .map(|l| l.file.as_path())
                .unwrap_or(Path::new("")),
            Node::JspPage { path, .. } => path.as_path(),
            Node::JspSql { file, .. } => file.as_path(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};

    /// 持久化布局守卫（STORE_VERSION v16，缺陷实证见 validation V47）：
    /// `Node` / `NodeKey` 的 bincode 编码用**变体索引**，所以这些变体在
    /// 任何 feature 组合下都必须存在且顺序不变。本测试在 analyze-only 构建
    /// （无 jsp/java）下编译通过 = 变体存在；下面再钉死索引数值，防止有人
    /// 重排/新增变体却不 bump STORE_VERSION。
    #[test]
    fn should_keep_persisted_enum_variants_feature_independent() {
        // 构造即证明变体存在（顺序由源码位置固定，不得再给它们加 cfg）。
        let page = Node::JspPage {
            path: std::path::PathBuf::from("a.jsp"),
            display_name: "a".to_string(),
            line: 1,
            url_pattern: None,
        };
        let sql = Node::JspSql {
            sql: "select 1".to_string(),
            file: std::path::PathBuf::from("a.jsp"),
            line: 2,
            kind: crate::parser::jsp_types::JspSqlKind::Scriptlet,
            parsed: false,
        };
        let key_page = key::NodeKey::JspPage {
            path: "a.jsp".to_string(),
        };
        let key_sql = key::NodeKey::JspSql {
            file: "a.jsp".to_string(),
            line: 2,
            sql_hash: "h".to_string(),
        };
        assert_eq!(node_type_tag(&page), "jsp");
        assert_eq!(node_type_tag(&sql), "jspsql");
        assert_eq!(key_page.to_string(), "jsp:a.jsp");
        assert_eq!(key_sql.to_string(), "jspsql:a.jsp:2:h");

        // 变体索引钉死：bincode 的枚举判别码 = 索引（u32 LE，前 4 字节）。
        let idx_of = |bytes: &[u8]| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        assert_eq!(
            idx_of(&bincode::serialize(&page).unwrap()),
            19,
            "Node::JspPage 索引变了：必须 bump STORE_VERSION 并显式迁移"
        );
        assert_eq!(
            idx_of(&bincode::serialize(&sql).unwrap()),
            20,
            "Node::JspSql 索引变了：必须 bump STORE_VERSION 并显式迁移"
        );
        assert_eq!(
            idx_of(&bincode::serialize(&Edge::ContainsSql).unwrap()),
            7,
            "Edge::ContainsSql 索引变了：必须 bump STORE_VERSION 并显式迁移"
        );
    }

    /// 持久化布局守卫（STORE_VERSION v17→v18，issue #202 Tier 4 4b-2）：
    /// `Node::Procedure` / `Node::Function` 的 `body_sql` 从 `Vec<ProcedureBodySql>`
    /// 变成 `BodySqlSlot`。bincode 用变体索引编码 enum，索引一漂，旧 store 就会把
    /// `Inline` 当 `Stored` 读（或反之）——那不是报错，是静默拿到一个指向别处的
    /// offset。这里钉死判别码，顺带钉死 `Node` 里两个例程变体的顺序。
    #[test]
    fn guard_body_sql_slot_variant_indices() {
        let idx_of = |bytes: &[u8]| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let inline = BodySqlSlot::Inline(vec![ProcedureBodySql {
            sql_text: "select 1".to_string(),
            kind: "SELECT".to_string(),
            line: Some(3),
        }]);
        let stored = BodySqlSlot::Stored {
            sidecar: sidecar::SidecarRef { offset: 0, len: 8 },
            fragment_count: 1,
            total_bytes: 9,
        };
        assert_eq!(
            idx_of(&bincode::serialize(&inline).unwrap()),
            0,
            "BodySqlSlot::Inline 索引变了：必须 bump STORE_VERSION 并显式迁移"
        );
        assert_eq!(
            idx_of(&bincode::serialize(&stored).unwrap()),
            1,
            "BodySqlSlot::Stored 索引变了：必须 bump STORE_VERSION 并显式迁移"
        );
        let proc = Node::Procedure {
            id: RoutineId {
                schema: None,
                package: None,
                name: "p".to_string(),
                kind: RoutineKind::Procedure,
            },
            location: SourceLocation {
                file: std::sync::Arc::new(std::path::PathBuf::from("a.sql")),
                line: 1,
            },
            partial: false,
            body_sql: inline.clone(),
        };
        assert_eq!(
            idx_of(&bincode::serialize(&proc).unwrap()),
            0,
            "Node::Procedure 索引变了：必须 bump STORE_VERSION 并显式迁移"
        );
        assert_eq!(
            bincode::serialized_size(&stored).unwrap(),
            24,
            "Stored 形态的落盘宽度变了（判别码 4 + SidecarRef 12 + fragment_count 4 + total_bytes 4）"
        );
        // 人可读侧仍必须是裸数组：JSON 是 `save_json` / 导出的形状契约，
        // 换成 {"Inline":[...]} 会让既有消费方静默读不到 body。
        let proc_json = serde_json::to_string(&proc).unwrap();
        assert!(
            proc_json.contains(r#""body_sql":[{"sql_text":"select 1","kind":"SELECT","line":3}]"#),
            "Node 的 JSON 里 body_sql 不再是数组形状：{}",
            proc_json
        );
        assert!(
            std::mem::size_of::<BodySqlSlot>() <= 32,
            "BodySqlSlot 常驻 {} B，超过 32 B 说明槽位又装回了 payload",
            std::mem::size_of::<BodySqlSlot>()
        );
        assert_ne!(
            bincode::serialize(&inline).unwrap(),
            bincode::serialize(&stored).unwrap(),
            "两种形态必须可区分，否则 v18 的读写会串台"
        );
    }

    /// 持久化布局守卫（issue #202 Tier 4 4c-1）：`ColumnDataSlot` 会成为 `Edge` 的落盘
    /// 字段，bincode 用变体索引编码 enum——索引一漂，旧记录就会把 `Empty` 当 `Inline` 读
    /// （或反之），把某个边界的 column 分析串到别的边上，静默错配而非报错。这里钉死判别码
    /// 与 `Stored` 的落盘宽度；宽度若变大，多半是 payload（完整 `ColumnAnalysis`）又被塞回
    /// 了图里，正是要避免的常驻膨胀。
    #[test]
    fn guard_column_data_slot_variant_indices() {
        let idx_of = |bytes: &[u8]| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let empty = ColumnDataSlot::Empty;
        let inline = ColumnDataSlot::Inline(Box::<ColumnAnalysis>::default());
        let stored = ColumnDataSlot::Stored {
            sidecar: sidecar::SidecarRef { offset: 0, len: 8 },
            mapping_count: 3,
            edge_kind_tag: 10,
            read_tables: Box::new([]),
        };
        assert_eq!(
            idx_of(&bincode::serialize(&empty).unwrap()),
            0,
            "ColumnDataSlot::Empty 索引变了：必须 bump STORE_VERSION 并显式迁移"
        );
        assert_eq!(
            idx_of(&bincode::serialize(&inline).unwrap()),
            1,
            "ColumnDataSlot::Inline 索引变了：必须 bump STORE_VERSION 并显式迁移"
        );
        assert_eq!(
            idx_of(&bincode::serialize(&stored).unwrap()),
            2,
            "ColumnDataSlot::Stored 索引变了：必须 bump STORE_VERSION 并显式迁移"
        );
        // Stored 头部宽度：判别码 4 + SidecarRef 12 + mapping_count 4 + edge_kind_tag 1
        // + 空 read_tables 序列长度前缀 8 = 29（read_tables 元素是变长，不计入固定预算）。
        assert_eq!(
            bincode::serialized_size(&stored).unwrap(),
            29,
            "ColumnDataSlot::Stored 落盘宽度变了：必须 bump STORE_VERSION 并显式迁移"
        );
        // 常驻侧必须仍是「小指针槽」——完整 CA 一旦回流内，本断言炸。
        assert!(
            std::mem::size_of::<ColumnDataSlot>() <= 64,
            "ColumnDataSlot 常驻 {} B，过大说明 payload 又装回了图里",
            std::mem::size_of::<ColumnDataSlot>()
        );
        // 三态互异，读写不能串台。
        assert_ne!(
            bincode::serialize(&empty).unwrap(),
            bincode::serialize(&inline).unwrap()
        );
        assert_ne!(
            bincode::serialize(&inline).unwrap(),
            bincode::serialize(&stored).unwrap()
        );
    }

    /// 守卫 `Edge::kind_tag` 手写的变体序号与 serde/bincode 判别码一致。
    /// `ColumnDataSlot::Stored { edge_kind_tag }` 用它标记记录该还原成哪个边变体；一旦有人
    /// 在 TableAccess(10)/DependsOn(11) 之前插入或重排变体，手写的 kind_tag 会与真实索引脱钩，
    /// 落盘记录就被还原成错误的边类型——本测试逐一比对，逼出「改布局必改这里」。
    #[test]
    fn should_keep_edge_kind_tag_in_sync_with_serde_discriminants() {
        let idx_of = |bytes: &[u8]| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let file = Arc::new(PathBuf::from("t.sql"));
        let loc = || SourceLocation {
            file: file.clone(),
            line: 1,
        };
        let samples = vec![
            Edge::DirectCall {
                scope: CallScope::External,
                location: loc(),
            },
            Edge::DynamicCall {
                raw_expr: "x".into(),
                location: loc(),
            },
            Edge::CallsProcedure { location: loc() },
            Edge::InvokesMapper { location: loc() },
            Edge::CallsJava { location: loc() },
            Edge::UsesBuiltinFunction { location: loc() },
            Edge::ContainsMethod,
            Edge::ContainsSql,
            Edge::Extends { location: loc() },
            Edge::Implements { location: loc() },
            Edge::TableAccess {
                flow_kind: DataFlowKind::DmlAccess,
                modes: AccessMode::Read,
                write_kinds: HashSet::new(),
                location: loc(),
                column_analysis: crate::graph::ColumnDataSlot::Empty,
            },
            Edge::DependsOn {
                location: loc(),
                column_analysis: crate::graph::ColumnDataSlot::Empty,
            },
            Edge::ContainsRoutine,
            Edge::TriggersRoutine { location: loc() },
            Edge::ReferencesType { location: loc() },
            Edge::UsesSequence { location: loc() },
            Edge::IndexesTable { location: loc() },
            Edge::AliasesObject { location: loc() },
            Edge::CustomEdge {
                type_name: "x".into(),
                properties: JsonMap::default(),
                location: None,
            },
            Edge::AnchorsOn {
                kind: AnchorKind::PercentType,
                column: None,
                site: AnchorSite::ReturnType,
                location: loc(),
            },
        ];
        assert_eq!(samples.len(), 20, "Edge 变体数变了，kind_tag 映射需同步");
        for edge in &samples {
            let tag = u32::from(edge.kind_tag());
            let wire = idx_of(&bincode::serialize(edge).unwrap());
            assert_eq!(
                tag, wire,
                "Edge::kind_tag={} 与 bincode 判别码={} 不符：变体被插入/重排，必须 bump STORE_VERSION 并同步 kind_tag",
                tag, wire
            );
        }
        // 两个携带 column 分析的变体，其序号是 edge_kind_tag 的关键锚点。
        let table_access = Edge::TableAccess {
            flow_kind: DataFlowKind::DmlAccess,
            modes: AccessMode::Read,
            write_kinds: HashSet::new(),
            location: loc(),
            column_analysis: crate::graph::ColumnDataSlot::Empty,
        };
        let depends_on = Edge::DependsOn {
            location: loc(),
            column_analysis: crate::graph::ColumnDataSlot::Empty,
        };
        assert_eq!(table_access.kind_tag(), 10);
        assert_eq!(depends_on.kind_tag(), 11);
    }

    /// 4c-1 保留 `Edge.column_analysis` 的人可读 JSON 形状，与旧的
    /// `Option<Box<ColumnAnalysis>>` 完全一致：`Empty` → `null`，`Inline` → 裸对象。
    /// store 的 JSON 格式（`save_json`/`load_json`）直接序列化 `Edge`，所以「行为不变」这条
    /// 论断正落在这个接缝上；`Stored` 的字节在 records 容器里、JSON 无法引用，必须显式报错
    /// 而非静默降级成 `null`。镜像 `guard_body_sql_slot_variant_indices` 里的 JSON 裸数组断言。
    #[test]
    fn should_keep_column_data_slot_human_readable_shape_bare_object() {
        let loc = || SourceLocation {
            file: Arc::new(PathBuf::from("a.sql")),
            line: 1,
        };
        let empty = Edge::DependsOn {
            location: loc(),
            column_analysis: ColumnDataSlot::Empty,
        };
        let json = serde_json::to_string(&empty).unwrap();
        assert!(
            json.contains(r#""column_analysis":null"#),
            "Empty 不再序列化成 null：{}",
            json
        );

        let inline = Edge::TableAccess {
            flow_kind: DataFlowKind::DmlAccess,
            modes: AccessMode::Read,
            write_kinds: HashSet::new(),
            location: loc(),
            column_analysis: ColumnDataSlot::Inline(Box::<ColumnAnalysis>::default()),
        };
        let json = serde_json::to_string(&inline).unwrap();
        assert!(
            json.contains(r#""column_analysis":{"#),
            "Inline 不再是裸对象：{}",
            json
        );
        assert!(
            !json.contains(r#""Inline""#) && !json.contains(r#""Stored""#),
            "JSON 泄漏了内部枚举判别名：{}",
            json
        );

        // 过桥往返：裸对象读回仍是 Inline，null 读回仍是 Empty。
        let back: Edge = serde_json::from_str(&json).unwrap();
        assert!(
            matches!(
                back,
                Edge::TableAccess {
                    column_analysis: ColumnDataSlot::Inline(_),
                    ..
                }
            ),
            "JSON 往返后 column_analysis 不再是 Inline"
        );

        let stored = Edge::DependsOn {
            location: loc(),
            column_analysis: ColumnDataSlot::Stored {
                sidecar: sidecar::SidecarRef { offset: 0, len: 8 },
                mapping_count: 1,
                edge_kind_tag: 11,
                read_tables: Box::new([]),
            },
        };
        assert!(
            serde_json::to_string(&stored).is_err(),
            "Stored 槽位必须拒绝直接 JSON 导出，而不是静默写成 null"
        );
    }

    #[test]
    fn access_mode_bitflags_or() {
        let rw = AccessMode::Read | AccessMode::Write;
        assert!(rw.contains(AccessMode::Read));
        assert!(rw.contains(AccessMode::Write));
        assert!(!rw.contains(AccessMode::LockRead));
        assert!(!rw.contains(AccessMode::AccessExclusive));
    }

    #[test]
    fn access_mode_eight_lock_levels_are_distinct() {
        let bits = [
            AccessMode::Read,
            AccessMode::LockRead,
            AccessMode::Write,
            AccessMode::ShareUpdateExclusive,
            AccessMode::Share,
            AccessMode::ShareRowExclusive,
            AccessMode::Exclusive,
            AccessMode::AccessExclusive,
        ];
        for (i, a) in bits.iter().enumerate() {
            for (j, b) in bits.iter().enumerate() {
                if i == j {
                    assert_eq!(*a, *b);
                } else {
                    assert!(!a.intersects(*b), "{i} must not overlap {j}");
                }
            }
        }
        assert_eq!(AccessMode::AccessExclusive.bits(), 0b1000);
        assert_eq!(AccessMode::ShareUpdateExclusive.bits(), 0b0001_0000);
        assert_eq!(AccessMode::Share.bits(), 0b0010_0000);
        assert_eq!(AccessMode::ShareRowExclusive.bits(), 0b0100_0000);
        assert_eq!(AccessMode::Exclusive.bits(), 0b1000_0000);
    }

    #[test]
    fn access_exclusive_u8_roundtrip_preserves_high_bits() {
        let modes = AccessMode::Read | AccessMode::Share | AccessMode::AccessExclusive;
        let json = serde_json::to_string(&modes).unwrap();
        let back: AccessMode = serde_json::from_str(&json).unwrap();
        assert_eq!(modes, back);
    }

    /// Issue #175: `petgraph::Graph::remove_edge` is a swap-remove: it moves the
    /// *last* edge into the freed slot. Removing a batch in arbitrary order
    /// therefore turns a later removal into a silent no-op whenever the
    /// swapped-in edge was itself pending removal, leaving a duplicate behind
    /// (that is what made `analyze` emit a fluctuating edge count). Descending
    /// order keeps every pending index valid, since higher indices are gone
    /// before a lower slot can receive one.
    #[test]
    fn remove_edges_descending_keeps_every_pending_index_valid() {
        let file = Arc::new(PathBuf::from("t.sql"));
        let loc = |line: usize| SourceLocation {
            file: file.clone(),
            line,
        };

        let mut graph = CodeGraph::new();
        let a = graph.add_node(Node::Unresolved {
            raw_expr: Box::new("a".to_string()),
            context: Box::new("test".to_string()),
        });
        let b = graph.add_node(Node::Unresolved {
            raw_expr: Box::new("b".to_string()),
            context: Box::new("test".to_string()),
        });

        // 5 edges; `location.line` identifies each survivor.
        let _e0 = graph.add_edge(a, b, Edge::UsesSequence { location: loc(0) });
        let e1 = graph.add_edge(a, b, Edge::UsesSequence { location: loc(1) });
        let _e2 = graph.add_edge(a, b, Edge::UsesSequence { location: loc(2) });
        let _e3 = graph.add_edge(a, b, Edge::UsesSequence { location: loc(3) });
        let e4 = graph.add_edge(a, b, Edge::UsesSequence { location: loc(4) });

        // Hand the removals over in non-descending order on purpose, and include
        // the last edge index: ascending removal would swap e4 into e1's slot and
        // then no-op on e4, leaving e4 alive.
        remove_edges_descending(&mut graph, vec![e4, e1]);

        let mut surviving: Vec<usize> = graph
            .edge_weights()
            .map(|edge| match edge {
                Edge::UsesSequence { location } => location.line,
                other => panic!("unexpected edge weight {other:?}"),
            })
            .collect();
        surviving.sort_unstable();
        assert_eq!(
            surviving,
            vec![0, 2, 3],
            "every pending removal must be gone (e1=line1, e4=line4) and only \
             untouched edges (e0, e2, e3) may survive"
        );
        assert_eq!(graph.edge_count(), 3);
    }

    #[test]
    fn write_kinds_serialize_in_a_stable_order() {
        use std::collections::HashSet;

        // `write_kinds` is a `HashSet`, so a plain derive emitted its iteration
        // order: two runs on the same input produced different store bytes and
        // different `export --format json` output for the same graph (issue
        // #175). The serialized form must be sorted by the canonical label.
        let kinds: HashSet<WriteKind> = [
            WriteKind::Update,
            WriteKind::Insert,
            WriteKind::Truncate,
            WriteKind::MergeDelete,
            WriteKind::Vacuum,
            WriteKind::Delete,
        ]
        .into_iter()
        .collect();
        let edge = Edge::TableAccess {
            flow_kind: DataFlowKind::DmlAccess,
            modes: AccessMode::Write,
            write_kinds: kinds.clone(),
            location: SourceLocation {
                file: Arc::new(PathBuf::from("t.sql")),
                line: 1,
            },
            column_analysis: crate::graph::ColumnDataSlot::Empty,
        };

        let json = serde_json::to_string(&edge).unwrap();
        assert!(
            json.contains(
                r#""write_kinds":["Delete","Insert","MergeDelete","Truncate","Update","Vacuum"]"#
            ),
            "write_kinds must serialize in sorted label order, got: {json}"
        );

        // Two independent sets with the same content must serialize identically.
        let reordered: HashSet<WriteKind> = [
            WriteKind::Vacuum,
            WriteKind::Delete,
            WriteKind::MergeDelete,
            WriteKind::Truncate,
            WriteKind::Insert,
            WriteKind::Update,
        ]
        .into_iter()
        .collect();
        let mut other = edge.clone();
        if let Edge::TableAccess { write_kinds, .. } = &mut other {
            *write_kinds = reordered;
        }
        assert_eq!(
            serde_json::to_string(&other).unwrap(),
            json,
            "the same write_kinds content must serialize identically regardless of insertion order"
        );
    }

    #[test]
    fn access_mode_empty_is_invalid() {
        let empty = AccessMode::empty();
        assert!(!empty.contains(AccessMode::Read));
        assert!(!empty.contains(AccessMode::Write));
        assert!(empty.is_empty());
    }

    #[test]
    fn write_kind_serialization_roundtrip() {
        let mut kinds = HashSet::new();
        kinds.insert(WriteKind::Insert);
        kinds.insert(WriteKind::Update);
        let json = serde_json::to_string(&kinds).unwrap();
        let deserialized: HashSet<WriteKind> = serde_json::from_str(&json).unwrap();
        assert_eq!(kinds, deserialized);
    }

    #[test]
    fn write_kind_label_covers_ddl_and_ops() {
        assert_eq!(write_kind_label(&WriteKind::AlterTable), "alter");
        assert_eq!(write_kind_label(&WriteKind::DropTable), "drop");
        assert_eq!(write_kind_label(&WriteKind::CreateIndex), "create_index");
        assert_eq!(
            write_kind_label(&WriteKind::CreateIndexConcurrent),
            "create_index_concurrent"
        );
        assert_eq!(write_kind_label(&WriteKind::LockTable), "lock_table");
        assert_eq!(write_kind_label(&WriteKind::Reindex), "reindex");
        assert_eq!(write_kind_label(&WriteKind::Vacuum), "vacuum");
        assert_eq!(write_kind_label(&WriteKind::VacuumFull), "vacuum_full");
        assert_eq!(write_kind_label(&WriteKind::Analyze), "analyze");
        assert_eq!(write_kind_label(&WriteKind::Cluster), "cluster");
        assert_eq!(write_kind_label(&WriteKind::Truncate), "truncate");
    }

    #[test]
    fn ddl_write_kind_predicate() {
        assert!(is_ddl_write_kind(&WriteKind::Truncate));
        assert!(is_ddl_write_kind(&WriteKind::AlterTable));
        assert!(is_ddl_write_kind(&WriteKind::DropTable));
        assert!(is_ddl_write_kind(&WriteKind::CreateIndex));
        assert!(is_ddl_write_kind(&WriteKind::CreateIndexConcurrent));
        assert!(is_ddl_write_kind(&WriteKind::Reindex));
        assert!(is_ddl_write_kind(&WriteKind::Cluster));
        assert!(!is_ddl_write_kind(&WriteKind::LockTable));
        assert!(!is_ddl_write_kind(&WriteKind::Vacuum));
        assert!(!is_ddl_write_kind(&WriteKind::Analyze));
        assert!(!is_ddl_write_kind(&WriteKind::VacuumFull));
        assert!(!is_ddl_write_kind(&WriteKind::Insert));
    }

    #[test]
    fn access_mode_label_keeps_rw_hides_l1_l2_l3() {
        let empty = HashSet::new();
        assert_eq!(
            access_mode_label(AccessMode::Read, &empty).as_deref(),
            Some("R")
        );
        let mut wk = HashSet::new();
        wk.insert(WriteKind::Insert);
        assert_eq!(
            access_mode_label(AccessMode::Write, &wk).as_deref(),
            Some("W:insert")
        );
    }

    #[test]
    fn access_mode_label_emits_l8_and_d_for_truncate() {
        let mut wk = HashSet::new();
        wk.insert(WriteKind::Truncate);
        assert_eq!(
            access_mode_label(AccessMode::AccessExclusive, &wk).as_deref(),
            Some("L8,D:truncate")
        );
    }

    #[test]
    fn access_mode_label_lock_table_l6_has_no_d() {
        let mut wk = HashSet::new();
        wk.insert(WriteKind::LockTable);
        assert_eq!(
            access_mode_label(AccessMode::ShareRowExclusive, &wk).as_deref(),
            Some("L6")
        );
    }

    #[test]
    fn access_mode_label_mixed_dml_ddl_highest_only() {
        let mut wk = HashSet::new();
        wk.insert(WriteKind::Insert);
        wk.insert(WriteKind::AlterTable);
        let modes = AccessMode::Read | AccessMode::Write | AccessMode::AccessExclusive;
        assert_eq!(
            access_mode_label(modes, &wk).as_deref(),
            Some("R,W:insert,L8,D:alter")
        );
    }

    #[test]
    fn highest_lock_level_prefers_l8_over_l1() {
        let modes = AccessMode::Read | AccessMode::AccessExclusive;
        assert_eq!(highest_lock_level(modes), Some(8));
        assert_eq!(highest_lock_level(AccessMode::Write), Some(3));
        assert_eq!(highest_lock_level(AccessMode::empty()), None);
    }

    #[test]
    fn routine_id_with_kind() {
        let id = RoutineId {
            schema: Some("myschema".to_string()),
            package: Some("pkg_api".to_string()),
            name: "do_work".to_string(),
            kind: RoutineKind::Procedure,
        };
        assert_eq!(id.to_string(), "myschema.pkg_api.do_work");
    }

    #[test]
    fn routine_id_function_display() {
        let id = RoutineId {
            schema: Some("public".to_string()),
            package: None,
            name: "calc_total".to_string(),
            kind: RoutineKind::Function,
        };
        assert_eq!(id.to_string(), "public.calc_total");
    }

    #[test]
    fn routine_id_equality_includes_kind() {
        let proc = RoutineId {
            schema: None,
            package: None,
            name: "do_thing".to_string(),
            kind: RoutineKind::Procedure,
        };
        let func = RoutineId {
            schema: None,
            package: None,
            name: "do_thing".to_string(),
            kind: RoutineKind::Function,
        };
        assert_ne!(
            proc, func,
            "Same name but different kind should not be equal"
        );
    }

    #[test]
    fn routine_id_standalone() {
        let id = RoutineId::from_qualified_name("my_proc", RoutineKind::Procedure);
        assert_eq!(id.schema, None);
        assert_eq!(id.package, None);
        assert_eq!(id.name, "my_proc");
        assert_eq!(id.to_string(), "my_proc");
    }

    #[test]
    fn routine_id_schema_qualified() {
        let id = RoutineId::from_qualified_name("public.my_proc", RoutineKind::Procedure);
        assert_eq!(id.schema, Some("public".to_string()));
        assert_eq!(id.package, None);
        assert_eq!(id.name, "my_proc");
        assert_eq!(id.to_string(), "public.my_proc");
    }

    #[test]
    fn routine_id_package_member_display() {
        let id = RoutineId {
            schema: None,
            package: Some("pkg_api".to_string()),
            name: "do_work".to_string(),
            kind: RoutineKind::Procedure,
        };
        assert_eq!(id.to_string(), "pkg_api.do_work");
    }

    #[test]
    fn routine_id_schema_package_member_display() {
        let id = RoutineId {
            schema: Some("myschema".to_string()),
            package: Some("pkg_utils".to_string()),
            name: "cleanup".to_string(),
            kind: RoutineKind::Procedure,
        };
        assert_eq!(id.to_string(), "myschema.pkg_utils.cleanup");
    }

    #[test]
    fn routine_id_equality() {
        let a = RoutineId {
            schema: None,
            package: Some("pkg".to_string()),
            name: "proc".to_string(),
            kind: RoutineKind::Procedure,
        };
        let b = RoutineId {
            schema: None,
            package: Some("pkg".to_string()),
            name: "proc".to_string(),
            kind: RoutineKind::Procedure,
        };
        assert_eq!(a, b);
    }

    #[test]
    fn routine_id_hash_in_hashmap() {
        let mut map = HashMap::new();
        let id = RoutineId {
            schema: None,
            package: Some("pkg".to_string()),
            name: "proc".to_string(),
            kind: RoutineKind::Procedure,
        };
        map.insert(id.clone(), 42);
        assert_eq!(map.get(&id), Some(&42));
    }

    #[test]
    fn new_node_variants_file() {
        let file = Arc::new(PathBuf::from("test.sql"));
        let loc = SourceLocation {
            file: file.clone(),
            line: 42,
        };

        let type_node = Node::Type {
            schema: Some("public".to_string()),
            name: "my_type".to_string(),
            type_kind: "composite".to_string(),
            location: loc.clone(),
        };
        assert_eq!(type_node.file(), Path::new("test.sql"));

        let seq_node = Node::Sequence {
            schema: Some("public".to_string()),
            name: "my_seq".to_string(),
            explicit: true,
            location: Some(loc.clone()),
        };
        assert_eq!(seq_node.file(), Path::new("test.sql"));

        let idx_node = Node::Index {
            name: Some("idx_name".to_string()),
            table_schema: Some("public".to_string()),
            table_name: "my_table".to_string(),
            unique: true,
            global: false,
            index_method: Some("btree".to_string()),
            columns: vec!["col_a".to_string(), "col_b".to_string()],
            tablespace: None,
            where_clause: None,
            constraint: Some(IndexConstraint::Unique),
            location: loc.clone(),
        };
        assert_eq!(idx_node.file(), Path::new("test.sql"));

        let mview_node = Node::MaterializedView {
            schema: Some("public".to_string()),
            name: "my_mview".to_string(),
            location: loc.clone(),
            columns: Box::new(vec![]),
            ddl_source: None,
        };
        assert_eq!(mview_node.file(), Path::new("test.sql"));

        let syn_node = Node::Synonym {
            schema: Some("public".to_string()),
            name: "my_syn".to_string(),
            target_schema: Some("other".to_string()),
            target_name: "real_obj".to_string(),
            location: loc.clone(),
        };
        assert_eq!(syn_node.file(), Path::new("test.sql"));

        let event_node = Node::Event {
            name: "my_event".to_string(),
            location: loc.clone(),
        };
        assert_eq!(event_node.file(), Path::new("test.sql"));
    }

    #[test]
    fn node_type_tag_inferred_sequence_is_seq_star() {
        let inferred = Node::Sequence {
            schema: None,
            name: "inferred_seq".to_string(),
            explicit: false,
            location: None,
        };
        let explicit = Node::Sequence {
            schema: None,
            name: "explicit_seq".to_string(),
            explicit: true,
            location: Some(SourceLocation {
                file: Arc::new(PathBuf::from("sequence.sql")),
                line: 1,
            }),
        };

        assert_eq!(node_type_tag(&inferred), "seq*");
        assert_eq!(inferred.file(), Path::new(""));
        assert_eq!(node_type_tag(&explicit), "seq");
    }

    #[test]
    fn new_edge_variants_construct() {
        let file = Arc::new(PathBuf::from("test.sql"));
        let loc = SourceLocation { file, line: 1 };

        let _ = Edge::ReferencesType {
            location: loc.clone(),
        };
        let _ = Edge::UsesSequence {
            location: loc.clone(),
        };
        let _ = Edge::IndexesTable {
            location: loc.clone(),
        };
        let _ = Edge::AliasesObject {
            location: loc.clone(),
        };
    }

    #[test]
    fn table_node_with_location_and_columns() {
        let file = Arc::new(PathBuf::from("create_tables.sql"));
        let table = Node::Table {
            explicit: true,
            system: false,
            schema: Some("public".to_string()),
            name: "orders".to_string(),
            location: Some(SourceLocation {
                file: file.clone(),
                line: 10,
            }),
            columns: Box::new(vec![
                ColumnSummary {
                    name: "id".to_string(),
                    data_type: "INTEGER".to_string(),
                    nullable: false,
                    is_primary_key: true,
                    default_value: None,
                    comment: None,
                },
                ColumnSummary {
                    name: "amount".to_string(),
                    data_type: "NUMERIC(10,2)".to_string(),
                    nullable: true,
                    is_primary_key: false,
                    default_value: Some("0".to_string()),
                    comment: Some("order amount".to_string()),
                },
            ]),
            partition_by: Some(Box::new(PartitionInfo::Range {
                columns: vec!["created_at".to_string()],
                partitions: vec!["p_2024".to_string(), "p_2025".to_string()],
            })),
            distribute_by: Some(Box::new(DistributeInfo::Hash {
                columns: vec!["id".to_string()],
            })),
            tablespace: Some("pg_default".to_string()),
            temporary: false,
            unlogged: false,
            ddl_source: Some(Box::new("CREATE TABLE public.orders (...)".to_string())),
        };
        assert_eq!(table.file(), Path::new("create_tables.sql"));
    }

    #[test]
    fn table_node_minimal_implicit() {
        let table = Node::Table {
            schema: None,
            explicit: false,
            system: false,
            name: "my_table".to_string(),
            location: None,
            columns: Box::new(vec![]),
            partition_by: None,
            distribute_by: None,
            tablespace: None,
            temporary: false,
            unlogged: false,
            ddl_source: None,
        };
        assert_eq!(table.file(), Path::new(""));
    }

    #[test]
    fn partition_info_serialization_roundtrip() {
        let info = PartitionInfo::Range {
            columns: vec!["created_at".to_string()],
            partitions: vec!["p_2024".to_string()],
        };
        let json = serde_json::to_string(&info).unwrap();
        let de: PartitionInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(info, de);
    }

    #[test]
    fn distribute_info_serialization_roundtrip() {
        let info = DistributeInfo::Hash {
            columns: vec!["user_id".to_string()],
        };
        let json = serde_json::to_string(&info).unwrap();
        let de: DistributeInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(info, de);
    }

    #[test]
    fn column_summary_serialization_roundtrip() {
        let col = ColumnSummary {
            name: "id".to_string(),
            data_type: "BIGINT".to_string(),
            nullable: false,
            is_primary_key: true,
            default_value: Some("nextval('seq')".to_string()),
            comment: None,
        };
        let json = serde_json::to_string(&col).unwrap();
        let de: ColumnSummary = serde_json::from_str(&json).unwrap();
        assert_eq!(col, de);
    }

    #[test]
    fn table_node_serde_backward_compat() {
        let json = r#"{"schema":"public","name":"t"}"#;
        let table: Node = serde_json::from_str(&format!("{{\"Table\":{}}}", json)).unwrap();
        if let Node::Table {
            schema,
            name,
            location,
            columns,
            ..
        } = table
        {
            assert_eq!(schema, Some("public".to_string()));
            assert_eq!(name, "t");
            assert!(location.is_none());
            assert!(columns.is_empty());
        } else {
            panic!("expected Table");
        }
    }

    #[test]
    fn node_enum_size_below_200_bytes() {
        assert!(
            std::mem::size_of::<Node>() < 200,
            "Node enum size is {} bytes, expected < 200",
            std::mem::size_of::<Node>()
        );
    }

    #[test]
    fn synthetic_100k_nodes_memory_report() {
        use std::sync::Arc;

        let mut graph = CodeGraph::new();
        let file = Arc::new(PathBuf::from("bench.sql"));
        let loc = SourceLocation {
            file: file.clone(),
            line: 1,
        };
        let edge = Edge::DirectCall {
            scope: CallScope::IntraPackage,
            location: loc.clone(),
        };

        let mut node_indices = Vec::with_capacity(100_000);

        // 50K Procedure nodes
        for i in 0..50_000 {
            let node = Node::Procedure {
                id: RoutineId {
                    schema: Some("bench".to_string()),
                    package: Some(format!("pkg_{}", i % 100)),
                    name: format!("proc_{}", i),
                    kind: RoutineKind::Procedure,
                },
                location: loc.clone(),
                partial: false,
                body_sql: crate::graph::BodySqlSlot::default(),
            };
            node_indices.push(graph.add_node(node));
        }

        // 50K Table nodes
        for i in 0..50_000 {
            let node = Node::Table {
                schema: Some("bench".to_string()),
                name: format!("table_{}", i),
                explicit: false,
                system: false,
                location: None,
                columns: Box::new(vec![ColumnSummary {
                    name: "id".to_string(),
                    data_type: "BIGINT".to_string(),
                    nullable: false,
                    is_primary_key: true,
                    default_value: None,
                    comment: None,
                }]),
                partition_by: None,
                distribute_by: None,
                tablespace: None,
                temporary: false,
                unlogged: false,
                ddl_source: None,
            };
            node_indices.push(graph.add_node(node));
        }

        // 200K edges between sequential nodes (bidirectional cycle)
        for i in 0..100_000 {
            let a = node_indices[i];
            let b = node_indices[(i + 1) % 100_000];
            graph.add_edge(a, b, edge.clone());
            graph.add_edge(b, a, edge.clone());
        }

        let node_count = graph.node_count();
        let edge_count = graph.edge_count();
        eprintln!("Node size: {} bytes", std::mem::size_of::<Node>());
        eprintln!("Edge size: {} bytes", std::mem::size_of::<Edge>());
        eprintln!("node_count: {}", node_count);
        eprintln!("edge_count: {}", edge_count);

        assert_eq!(node_count, 100_000);
        assert_eq!(edge_count, 200_000);

        let store = crate::graph::store::GraphStore::from_graph("bench", graph);
        let stats = store.stats();
        eprintln!("GraphStore stats: {:?}", stats);
    }

    #[test]
    fn node_type_tag_all_variants_non_empty() {
        use std::sync::Arc;

        let file = Arc::new(PathBuf::from("test.sql"));
        let loc = SourceLocation {
            file: file.clone(),
            line: 1,
        };

        let nodes: Vec<Node> = vec![
            Node::Procedure {
                id: RoutineId {
                    schema: Some("public".to_string()),
                    package: None,
                    name: "p".to_string(),
                    kind: RoutineKind::Procedure,
                },
                location: loc.clone(),
                partial: false,
                body_sql: crate::graph::BodySqlSlot::default(),
            },
            Node::Procedure {
                id: RoutineId {
                    schema: Some("public".to_string()),
                    package: None,
                    name: "p_partial".to_string(),
                    kind: RoutineKind::Procedure,
                },
                location: loc.clone(),
                partial: true,
                body_sql: crate::graph::BodySqlSlot::default(),
            },
            Node::Function {
                id: RoutineId {
                    schema: Some("public".to_string()),
                    package: None,
                    name: "f".to_string(),
                    kind: RoutineKind::Function,
                },
                location: loc.clone(),
                partial: false,
                body_sql: crate::graph::BodySqlSlot::default(),
            },
            Node::Function {
                id: RoutineId {
                    schema: Some("public".to_string()),
                    package: None,
                    name: "f_partial".to_string(),
                    kind: RoutineKind::Function,
                },
                location: loc.clone(),
                partial: true,
                body_sql: crate::graph::BodySqlSlot::default(),
            },
            Node::Package {
                schema: Some("public".to_string()),
                name: "my_pkg".to_string(),
                location: loc.clone(),
            },
            Node::Table {
                schema: Some("public".to_string()),
                name: "t".to_string(),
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
            },
            Node::Table {
                schema: Some("public".to_string()),
                name: "t_implicit".to_string(),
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
            },
            Node::View {
                schema: Some("public".to_string()),
                name: "v".to_string(),
                explicit: true,
                system: false,
                location: None,
                columns: Box::new(vec![]),
                ddl_source: None,
            },
            Node::View {
                schema: Some("public".to_string()),
                name: "v_implicit".to_string(),
                explicit: false,
                system: false,
                location: None,
                columns: Box::new(vec![]),
                ddl_source: None,
            },
            Node::MaterializedView {
                schema: Some("public".to_string()),
                name: "mv".to_string(),
                location: loc.clone(),
                columns: Box::new(vec![]),
                ddl_source: None,
            },
            Node::Trigger {
                name: "trig".to_string(),
                table: vec!["t".to_string()],
                location: loc.clone(),
            },
            Node::Type {
                name: "my_type".to_string(),
                schema: Some("public".to_string()),
                type_kind: "object".to_string(),
                location: loc.clone(),
            },
            Node::Sequence {
                name: "seq".to_string(),
                schema: Some("public".to_string()),
                explicit: true,
                location: Some(loc.clone()),
            },
            Node::Index {
                name: Some("idx".to_string()),
                table_schema: Some("public".to_string()),
                table_name: "t".to_string(),
                unique: false,
                global: false,
                index_method: None,
                columns: vec![],
                tablespace: None,
                where_clause: None,
                constraint: None,
                location: loc.clone(),
            },
            Node::Synonym {
                name: "syn".to_string(),
                schema: Some("public".to_string()),
                target_schema: Some("public".to_string()),
                target_name: "t".to_string(),
                location: loc.clone(),
            },
            Node::Event {
                name: "ev".to_string(),
                location: loc.clone(),
            },
            Node::BuiltinFunction {
                name: "count".to_string(),
                category: "Aggregate".to_string(),
                domain: "sql".to_string(),
                location: loc.clone(),
            },
            Node::Unresolved {
                raw_expr: Box::new("unknown_func".to_string()),
                context: Box::new("procedure body".to_string()),
            },
            Node::MappedStatement {
                namespace: "com.example.Mapper".to_string(),
                statement_id: "selectOrders".to_string(),
                kind: "select".to_string(),
                xml_file: PathBuf::from("Mapper.xml"),
                line: 10,
                sql: None,
            },
            Node::JavaSql {
                class_name: Some("OrderDao".to_string()),
                method_name: Some("findAll".to_string()),
                extraction_method: "annotation".to_string(),
                java_file: PathBuf::from("OrderDao.java"),
                line: 42,
                sql: Some("SELECT * FROM orders".to_string()),
            },
            Node::JavaMethod {
                fqn: "com.example.OrderService.process".to_string(),
                class_fqn: "com.example.OrderService".to_string(),
                name: "process".to_string(),
                signature: "(Order)void".to_string(),
                file: PathBuf::from("OrderService.java"),
                line: 15,
            },
            Node::JavaClass {
                fqn: "com.example.OrderService".to_string(),
                name: "OrderService".to_string(),
                package: Some("com.example".to_string()),
                file: PathBuf::from("OrderService.java"),
                line: 1,
            },
        ];

        let mut tags_found = std::collections::HashSet::new();
        for node in &nodes {
            let tag = node_type_tag(node);
            assert!(
                !tag.is_empty(),
                "node_type_tag returned empty string for node"
            );
            tags_found.insert(tag.to_string());
        }

        // All expected short tags must appear
        let expected_tags = [
            "proc", "proc*", "func", "func*", "pkg", "table", "table*", "view", "view*", "mview",
            "trigger", "type", "seq", "index", "synonym", "event", "builtin", "unres", "mapper",
            "sql", "method", "class",
        ];
        for expected in &expected_tags {
            assert!(
                tags_found.contains(*expected),
                "expected tag '{}' not found in node_type_tag output; found: {:?}",
                expected,
                tags_found
            );
        }
    }

    #[test]
    fn node_type_tag_short_names() {
        use std::sync::Arc;

        let file = Arc::new(PathBuf::from("test.sql"));
        let loc = SourceLocation {
            file: file.clone(),
            line: 1,
        };

        // Verify specific short-tag → variant mappings that
        // must NEVER change (CLI and JSON consumers depend on them).
        let proc = Node::Procedure {
            id: RoutineId {
                schema: Some("s".to_string()),
                package: None,
                name: "p".to_string(),
                kind: RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: false,
            body_sql: crate::graph::BodySqlSlot::default(),
        };
        assert_eq!(node_type_tag(&proc), "proc");

        let partial_proc = Node::Procedure {
            id: RoutineId {
                schema: Some("s".to_string()),
                package: None,
                name: "pp".to_string(),
                kind: RoutineKind::Procedure,
            },
            location: loc.clone(),
            partial: true,
            body_sql: crate::graph::BodySqlSlot::default(),
        };
        assert_eq!(node_type_tag(&partial_proc), "proc*");

        let pkg = Node::Package {
            schema: Some("s".to_string()),
            name: "pkg".to_string(),
            location: loc.clone(),
        };
        assert_eq!(node_type_tag(&pkg), "pkg");

        let tbl = Node::Table {
            schema: None,
            name: "t".to_string(),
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
        };
        assert_eq!(node_type_tag(&tbl), "table");

        let tbl_implicit = Node::Table {
            schema: None,
            name: "ti".to_string(),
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
        assert_eq!(node_type_tag(&tbl_implicit), "table*");

        let mview = Node::MaterializedView {
            schema: None,
            name: "mv".to_string(),
            location: loc.clone(),
            columns: Box::new(vec![]),
            ddl_source: None,
        };
        assert_eq!(node_type_tag(&mview), "mview");

        let builtin = Node::BuiltinFunction {
            name: "count".to_string(),
            category: "Aggregate".to_string(),
            domain: "sql".to_string(),
            location: loc.clone(),
        };
        assert_eq!(node_type_tag(&builtin), "builtin");

        let unres = Node::Unresolved {
            raw_expr: Box::new("x".to_string()),
            context: Box::new("body".to_string()),
        };
        assert_eq!(node_type_tag(&unres), "unres");
    }
}
