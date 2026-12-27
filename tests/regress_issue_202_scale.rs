use codeweb::parse_log;
use codeweb::project::Project;
use std::fs;
use std::sync::Mutex;
use std::time::Instant;
use tempfile::TempDir;

// Serialize tests in this binary that share the global parse_log handle.
static PARSE_LOG_LOCK: Mutex<()> = Mutex::new(());

/// Generate a synthetic SQL corpus with `num_files` files:
/// each file defines 3 procedures and each procedure calls 2 unresolved targets
/// drawn from a pool of `survivors_pool` undefined routines.
fn generate_unresolved_corpus(dir: &std::path::Path, num_files: usize, survivors_pool: usize) {
    for i in 0..num_files {
        let mut sql = String::new();
        for j in 0..3 {
            let u1 = (i * 3 + j) % survivors_pool;
            let u2 = (i * 3 + j + 1) % survivors_pool;
            sql.push_str(&format!(
                "CREATE OR REPLACE PROCEDURE s.proc_{i}_{j}() AS $$\n\
                 BEGIN\n\
                     CALL ext_pkg.missing_target_{u1}();\n\
                     CALL ext_pkg.missing_target_{u2}();\n\
                 END;\n\
                 $$ LANGUAGE plpgsql;\n"
            ));
        }
        fs::write(dir.join(format!("f_{i:04}.sql")), sql).unwrap();
    }
}

#[test]
fn should_cap_unresolved_survivor_nearest_diagnostics_at_scale() {
    let _guard = PARSE_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    let src_dir = tmp.path().join("sql");
    fs::create_dir_all(&src_dir).unwrap();

    // 400 files => 1,200 routines, 300 distinct unresolved survivors.
    // On the unfixed O(survivors * routines) Levenshtein path this runs
    // 360,000 full Levenshtein allocations and logs per-survivor nearest
    // candidates for all 300 entries with no cap.
    generate_unresolved_corpus(&src_dir, 400, 300);

    let mut project = Project::init_at(tmp.path(), &[src_dir], "issue-202-repro").unwrap();
    let start = Instant::now();
    let report = project.analyze().unwrap();
    let elapsed = start.elapsed();
    eprintln!(
        "[issue-202 repro] 400 files (1200 routines, 300 survivors): nodes={} edges={} elapsed={:?}",
        report.nodes, report.edges, elapsed
    );

    let log_path = tmp.path().join(".codeweb").join("parse.log");
    let log = fs::read_to_string(&log_path).expect("parse.log should exist");
    let nearest_lines = log.matches("nearest by edit distance:").count();

    assert!(
        nearest_lines < 300,
        "expected survivor nearest-candidate diagnostics to be capped below 300, got {} (elapsed {:?})",
        nearest_lines,
        elapsed
    );
    assert!(
        log.contains("nearest-candidate diagnostics capped")
            || log.contains("omitted")
            || log.contains("suppressed"),
        "expected parse.log to record a summary note when survivor diagnostics are capped"
    );
}

#[test]
fn should_flush_buffered_parse_log_on_flush_and_summary() {
    let _guard = PARSE_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    parse_log::init(tmp.path());

    parse_log::info("a.sql", "buffered info entry");
    parse_log::flush();

    let log_path = tmp.path().join("parse.log");
    let after_flush = fs::read_to_string(&log_path).expect("parse.log should exist");
    assert!(
        after_flush.contains("a.sql: buffered info entry"),
        "parse_log::flush() must persist buffered entries to disk"
    );

    parse_log::warn("b.sql", "buffered warn entry");
    let (warnings, errors) = parse_log::summary();
    assert_eq!(warnings, 1);
    assert_eq!(errors, 0);

    let after_summary = fs::read_to_string(&log_path).expect("parse.log should exist");
    assert!(
        after_summary.contains("b.sql: buffered warn entry"),
        "parse_log::summary() must flush buffered entries to disk"
    );
}

#[test]
fn should_roundtrip_v18_store_with_rebuilt_indexes_and_slim_column_analysis() {
    use codeweb::graph::columns::column_analysis_of_routine;
    use codeweb::graph::lineage::{lineage_table, LineageConfig, LineageDirection};
    use codeweb::graph::store::STORE_VERSION;
    use codeweb::graph::{AccessMode, Edge, Node};

    let _guard = PARSE_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    let src_dir = tmp.path().join("sql");
    fs::create_dir_all(&src_dir).unwrap();

    fs::write(
        src_dir.join("etl.sql"),
        r#"
CREATE TABLE app.src_a (id INT, x TEXT, flag TEXT);
CREATE TABLE app.src_b (id INT, y TEXT);
CREATE TABLE app.dst_tbl (c1 TEXT, c2 TEXT);

CREATE OR REPLACE PROCEDURE app.p_etl() AS $$
BEGIN
    INSERT INTO app.dst_tbl (c1, c2)
    SELECT a.x, b.y
    FROM app.src_a a
    JOIN app.src_b b ON a.id = b.id
    WHERE a.flag = '1';
END;
$$ LANGUAGE plpgsql;

CREATE VIEW app.v_dst AS
SELECT c1, c2 FROM app.dst_tbl WHERE c1 = 'OK';
"#,
    )
    .unwrap();

    let mut project = Project::init_at(tmp.path(), &[src_dir], "issue-202-v18").unwrap();
    project.analyze().unwrap();

    let store = project.load_store().unwrap();
    // v19 = v18 layout plus `Edge::TableAccess`/`DependsOn` carrying `column_analysis` as
    // a `ColumnDataSlot` (#202 Tier 4 4c-1); 4b-2 had put `body_sql` in the records
    // container, so this roundtrip also reloads the sidecar the store was saved with.
    assert_eq!(STORE_VERSION, 19);
    assert_eq!(store.version, STORE_VERSION);

    // All 7 derived graph indexes must be reconstructed on load from disk.
    let node_count = store.graph().node_count();
    assert!(node_count >= 5);
    assert_eq!(store.node_key_index().len(), node_count);
    assert_eq!(store.node_summaries().len(), node_count);
    assert!(!store.file_nodes().is_empty());
    assert!(!store.nodes_by_type("table").is_empty());
    assert!(!store.nodes_by_type("proc").is_empty());
    assert!(!store.nodes_by_type("view").is_empty());
    assert!(!store.name_index().is_empty());
    assert!(store.schema_index().contains_key("app"));
    assert!(!store.edges_by_category("dataflow").is_empty());

    // Verify slimmed ColumnAnalysis survived v18 bincode roundtrip.
    let mut saw_dst = false;
    let mut saw_src_a = false;
    let mut saw_view_dep = false;
    let mut proc_idx = None;
    let mut dst_idx = None;

    for idx in store.graph().node_indices() {
        match &store.graph()[idx] {
            Node::Procedure { id, .. } if id.name == "p_etl" => proc_idx = Some(idx),
            Node::Table { name, .. } if name == "dst_tbl" => dst_idx = Some(idx),
            _ => {}
        }
    }

    for edge_idx in store.graph().edge_indices() {
        match &store.graph()[edge_idx] {
            Edge::TableAccess { modes, .. } => {
                // #202 4c-1: after a disk roundtrip a carrier edge's column analysis lives in
                // the sidecar (`Stored`), so read it through the store accessor. The slim-CA
                // assertions below hold identically whether the slot is Inline or Stored.
                let Some(ca) = store.edge_column_analysis_or_empty(edge_idx) else {
                    continue;
                };
                assert!(ca.column_refs.is_empty());
                assert!(ca.alias_map.is_empty());
                let (_, dst) = store.graph().edge_endpoints(edge_idx).unwrap();
                if let Node::Table { name, .. } = &store.graph()[dst] {
                    if name == "dst_tbl" {
                        saw_dst = true;
                        assert!(modes.contains(AccessMode::Write));
                        assert!(!ca.column_mappings.is_empty());
                        assert!(!ca.insert_columns.is_empty());
                    } else if name == "src_a" {
                        saw_src_a = true;
                        assert!(!modes.contains(AccessMode::Write));
                        assert!(ca.column_mappings.is_empty());
                        assert!(ca.insert_columns.is_empty());
                        assert!(ca.update_columns.is_empty());
                        assert!(!ca.join_conditions.is_empty());
                        assert!(!ca.hard_filters.is_empty());
                    }
                }
            }
            Edge::DependsOn { .. } => {
                let Some(ca) = store.edge_column_analysis_or_empty(edge_idx) else {
                    continue;
                };
                saw_view_dep = true;
                assert!(!ca.column_mappings.is_empty());
                assert!(ca.column_refs.is_empty());
                assert!(ca.alias_map.is_empty());
                assert!(ca.join_conditions.is_empty());
                assert!(ca.hard_filters.is_empty());
            }
            _ => {}
        }
    }
    assert!(saw_dst && saw_src_a && saw_view_dep);

    // Downstream queries (columns --table and upstream lineage) work on reloaded v18 store.
    let diag = column_analysis_of_routine(store, proc_idx.unwrap(), Some("src_a"))
        .expect("routine column diagnostics");
    assert!(!diag.hard_filters.is_empty());
    assert!(!diag.join_conditions.is_empty());

    let lineage = lineage_table(
        store,
        dst_idx.unwrap(),
        LineageDirection::Upstream,
        2,
        &LineageConfig::default(),
    );
    let upstream_names: Vec<&str> = lineage
        .children
        .iter()
        .filter_map(|c| match &store.graph()[c.node.idx] {
            Node::Table { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        upstream_names.contains(&"src_a"),
        "expected src_a in upstream lineage of dst_tbl, got {upstream_names:?}"
    );
    assert!(
        upstream_names.contains(&"src_b"),
        "expected src_b in upstream lineage of dst_tbl, got {upstream_names:?}"
    );
}

#[test]
fn should_log_stage_timings_and_rss_observability_in_parse_log() {
    let _guard = PARSE_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    let src_dir = tmp.path().join("sql");
    fs::create_dir_all(&src_dir).unwrap();

    fs::write(
        src_dir.join("a.sql"),
        "CREATE OR REPLACE PROCEDURE s.p_obs() AS $$\nBEGIN\n    SELECT * FROM s.t_obs;\nEND;\n$$ LANGUAGE plpgsql;\n",
    )
    .unwrap();

    // Library exposes configurable worker stack size (default 16 MiB, clamped to [4, 256] MiB).
    let default_stack = codeweb::project::configured_worker_stack_size_bytes();
    assert!(
        default_stack >= 4 * 1024 * 1024,
        "worker stack size must be at least 4 MiB, got {default_stack}"
    );

    let mut project = Project::init_at(tmp.path(), &[src_dir], "issue-202-obs").unwrap();
    project.analyze().unwrap();

    let log_path = tmp.path().join(".codeweb").join("parse.log");
    let log = fs::read_to_string(&log_path).expect("parse.log should exist");

    for stage in [
        "stage=scan",
        "stage=parse_build",
        "stage=finalize",
        "stage=save",
    ] {
        assert!(
            log.contains(stage),
            "expected parse.log to record {stage}, got:\n{log}"
        );
    }
    assert!(
        log.contains("elapsed_ms=") && log.contains("rss_mb="),
        "expected stage lines to include elapsed_ms and rss_mb metrics, got:\n{log}"
    );
}

#[test]
fn should_incrementally_refresh_single_file_on_large_corpus_and_match_full_build() {
    use std::collections::BTreeMap;

    let _guard = PARSE_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    let src_dir = tmp.path().join("sql");
    fs::create_dir_all(&src_dir).unwrap();

    // 250 files forming a chain + shared target procedure.
    for i in 0..249 {
        let sql = format!(
            "CREATE OR REPLACE PROCEDURE s.p_{i:03}() AS $$\n\
             BEGIN\n\
                 CALL s.p_shared();\n\
             END;\n\
             $$ LANGUAGE plpgsql;\n"
        );
        fs::write(src_dir.join(format!("f_{i:03}.sql")), sql).unwrap();
    }
    fs::write(
        src_dir.join("shared.sql"),
        "CREATE OR REPLACE PROCEDURE s.p_shared() AS $$\nBEGIN\n    SELECT * FROM s.t_before;\nEND;\n$$ LANGUAGE plpgsql;\n",
    )
    .unwrap();

    let mut project =
        Project::init_at(tmp.path(), &[src_dir.clone()], "issue-202-inc-scale").unwrap();
    let first = project.analyze().unwrap();
    assert!(first.is_full_build);

    // Edit only shared.sql (1 out of 250 files).
    fs::write(
        src_dir.join("shared.sql"),
        "CREATE OR REPLACE PROCEDURE s.p_shared() AS $$\nBEGIN\n    SELECT * FROM s.t_after WHERE status = 'OK';\nEND;\n$$ LANGUAGE plpgsql;\n",
    )
    .unwrap();

    let mut reopened = Project::find(tmp.path()).unwrap();
    let second = reopened.analyze().unwrap();
    assert!(!second.is_up_to_date);
    assert!(
        !second.is_full_build,
        "editing 1 of 250 files must take incremental path"
    );
    assert_eq!(second.files_changed, 1);
    assert_eq!(second.files_unchanged, 249);

    let log_path = tmp.path().join(".codeweb").join("parse.log");
    let log = fs::read_to_string(&log_path).expect("parse.log should exist");
    assert!(
        log.contains("incremental update:") && log.contains("reparsing 1 file(s)"),
        "expected parse.log to confirm incremental update reparsing 1 file, got:\n{log}"
    );

    // Verify graph equivalence against a fresh full build on the same final corpus.
    let fresh_tmp = TempDir::new().unwrap();
    let mut fresh = Project::init_at(
        fresh_tmp.path(),
        std::slice::from_ref(&src_dir),
        "issue-202-inc-scale",
    )
    .unwrap();
    fresh.analyze().unwrap();

    let inc_store = reopened.load_store().unwrap();
    let fresh_store = fresh.load_store().unwrap();

    // Multiset node counts so duplicate-node accumulation (#202 Tier 3 review P2)
    // surfaces here instead of collapsing under a BTreeSet.
    let inc_nodes: BTreeMap<String, usize> = count_node_keys(inc_store.graph());
    let fresh_nodes: BTreeMap<String, usize> = count_node_keys(fresh_store.graph());
    assert_eq!(inc_nodes, fresh_nodes);
    assert_eq!(
        inc_store.graph().node_count(),
        fresh_store.graph().node_count(),
        "incremental vs fresh node totals must match"
    );
    assert_eq!(
        inc_store.graph().edge_count(),
        fresh_store.graph().edge_count()
    );
}

fn count_node_keys(graph: &codeweb::graph::CodeGraph) -> std::collections::BTreeMap<String, usize> {
    use codeweb::graph::key::NodeKey;
    let mut counts: std::collections::BTreeMap<String, usize> = Default::default();
    for idx in graph.node_indices() {
        *counts
            .entry(NodeKey::from_node(&graph[idx]).to_string())
            .or_insert(0) += 1;
    }
    counts
}

#[test]
fn should_not_accumulate_unresolved_nodes_across_repeated_incremental_rounds() {
    use codeweb::graph::Node;
    use std::collections::BTreeMap;

    let _guard = PARSE_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    let src_dir = tmp.path().join("sql");
    fs::create_dir_all(&src_dir).unwrap();

    // Three callers each point at a shared callee that lives in a dedicated
    // file. Deleting that file forces each caller to fall back to an Unresolved
    // node on the next analyze. Then edit the callers three rounds in a row: if
    // `restore_stashed_boundary_edges` re-adds a fresh Unresolved per round
    // (#202 Tier 3 review P2), the Unresolved count grows monotonically.
    for i in 0..3 {
        fs::write(
            src_dir.join(format!("caller_{i}.sql")),
            format!(
                "CREATE OR REPLACE PROCEDURE s.caller_{i}() AS $$\n\
                 BEGIN\n\
                     CALL s.missing_target();\n\
                 END;\n\
                 $$ LANGUAGE plpgsql;\n"
            ),
        )
        .unwrap();
    }
    fs::write(
        src_dir.join("callee.sql"),
        "CREATE OR REPLACE PROCEDURE s.missing_target() AS $$\nBEGIN\n    SELECT 1;\nEND;\n$$ LANGUAGE plpgsql;\n",
    )
    .unwrap();
    fs::write(
        src_dir.join("keep.sql"),
        "CREATE TABLE s.t_keep (id INT);\n",
    )
    .unwrap();

    let mut project =
        Project::init_at(tmp.path(), &[src_dir.clone()], "issue-202-unres-rounds").unwrap();
    project.analyze().unwrap();

    // Remove the callee so the next three rounds each rebuild the Unresolved edge.
    fs::remove_file(src_dir.join("callee.sql")).unwrap();
    let mut after_delete = Project::find(tmp.path()).unwrap();
    after_delete.analyze().unwrap();

    let unresolved_after_delete = {
        let store = after_delete.load_store().unwrap();
        count_unresolved(store.graph())
    };
    assert!(
        unresolved_after_delete >= 1,
        "expected at least one Unresolved target after callee deletion, got {unresolved_after_delete}"
    );

    let mut seen: Vec<usize> = vec![unresolved_after_delete];
    for i in 0..3 {
        fs::write(
            src_dir.join(format!("caller_{i}.sql")),
            format!(
                "CREATE OR REPLACE PROCEDURE s.caller_{i}() AS $$\n\
                 BEGIN\n\
                     CALL s.missing_target();\n\
                     SELECT * FROM s.t_keep;\n\
                 END;\n\
                 $$ LANGUAGE plpgsql;\n"
            ),
        )
        .unwrap();
        let mut reopened = Project::find(tmp.path()).unwrap();
        let report = reopened.analyze().unwrap();
        assert!(
            !report.is_full_build,
            "single-file edit should stay on the incremental path (round {i})"
        );
        let store = reopened.load_store().unwrap();
        seen.push(count_unresolved(store.graph()));
    }

    // Multiset sanity: duplicate raw_expr strings under Unresolved indicate
    // accumulation; assert every distinct callee maps to exactly one node.
    let mut final_project = Project::find(tmp.path()).unwrap();
    let final_store = final_project.load_store().unwrap();
    let mut by_expr: BTreeMap<String, usize> = Default::default();
    for idx in final_store.graph().node_indices() {
        if let Node::Unresolved { raw_expr, .. } = &final_store.graph()[idx] {
            *by_expr.entry((**raw_expr).clone()).or_insert(0) += 1;
        }
    }
    let dupes: Vec<(&String, &usize)> = by_expr.iter().filter(|(_, n)| **n > 1).collect();
    assert!(
        dupes.is_empty(),
        "Unresolved nodes must not duplicate per raw_expr across rounds, got: {dupes:?}"
    );
    assert_eq!(
        seen.windows(2).filter(|w| w[0] != w[1]).count(),
        0,
        "Unresolved count must be stable across rounds, observed series: {seen:?}"
    );
}

fn count_unresolved(graph: &codeweb::graph::CodeGraph) -> usize {
    use codeweb::graph::Node;
    graph
        .node_indices()
        .filter(|&i| matches!(&graph[i], Node::Unresolved { .. }))
        .count()
}

// ---------------------------------------------------------------------------
// #202 Tier 4, stage 4c-1 — ColumnAnalysis sidecar (§5.5 migration tests).
//
// The store is analysed and reloaded from disk so carrier edges are genuinely
// `Stored` (their column analysis lives in `.store.bincode.records`), which is
// the state the pre-4c unit tests never reach. These cover: representation
// equivalence, the hydrate-free hop filter, the view `DependsOn` → ColumnMappings
// split, and build determinism of the records region.
// ---------------------------------------------------------------------------

/// A three-table ETL plus a view, small enough to reason about but rich enough to
/// exercise every 4c-1 record kind: a write `TableAccess` (full ColumnAnalysis), a
/// read `TableAccess` (statement scoping), and a view `DependsOn` (bare ColumnMappings).
fn write_etl_corpus(src_dir: &std::path::Path) {
    fs::write(
        src_dir.join("etl.sql"),
        r#"
CREATE TABLE app.src_a (id INT, x TEXT, flag TEXT);
CREATE TABLE app.src_b (id INT, y TEXT);
CREATE TABLE app.dst_tbl (c1 TEXT, c2 TEXT);

CREATE OR REPLACE PROCEDURE app.p_etl() AS $$
BEGIN
    INSERT INTO app.dst_tbl (c1, c2)
    SELECT a.x, b.y
    FROM app.src_a a
    JOIN app.src_b b ON a.id = b.id
    WHERE a.flag = '1';
END;
$$ LANGUAGE plpgsql;

CREATE VIEW app.v_dst AS
SELECT c1, c2 FROM app.dst_tbl WHERE c1 = 'OK';
"#,
    )
    .unwrap();
}

fn etl_project(tag: &str) -> (TempDir, Project) {
    let tmp = TempDir::new().unwrap();
    let src_dir = tmp.path().join("sql");
    fs::create_dir_all(&src_dir).unwrap();
    write_etl_corpus(&src_dir);
    let mut project = Project::init_at(tmp.path(), &[src_dir], tag).unwrap();
    project.analyze().unwrap();
    (tmp, project)
}

/// §5.5 — column analysis rendered through a sidecar-backed store must be byte-identical
/// to the same graph with every slot materialised inline. Guards the whole 4c-1 premise:
/// moving `ColumnAnalysis` off the edge changes storage, never query output.
#[test]
fn should_keep_lineage_columns_identical_after_column_analysis_sidecar() {
    use codeweb::graph::columns::column_analysis_of_routine;
    use codeweb::graph::lineage::{
        format_lineage_tree, lineage_table, DisplayOptions, LineageConfig, LineageDirection,
        LineageView,
    };
    use codeweb::graph::Node;

    let _guard = PARSE_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_tmp, mut project) = etl_project("sidecar-equiv");
    // Reload from disk (Stored slots + a bound container), then take ownership so we can
    // flip only the column-analysis representation and compare the two query results.
    assert!(project.load_store().is_ok());
    let mut store = project.take_store().expect("store after reload");

    let (mut proc_idx, mut dst_idx) = (None, None);
    for idx in store.graph().node_indices() {
        match &store.graph()[idx] {
            Node::Procedure { id, .. } if id.name == "p_etl" => proc_idx = Some(idx),
            Node::Table { name, .. } if name == "dst_tbl" => dst_idx = Some(idx),
            _ => {}
        }
    }
    let (proc_idx, dst_idx) = (proc_idx.unwrap(), dst_idx.unwrap());
    let opts = DisplayOptions::new(LineageView::Tree, false);

    // Sidecar-backed query.
    let diag_stored = column_analysis_of_routine(&store, proc_idx, None).expect("stored diag");
    let node_stored = lineage_table(
        &store,
        dst_idx,
        LineageDirection::Upstream,
        3,
        &LineageConfig::default(),
    );
    let tree_stored =
        format_lineage_tree(&node_stored, &store, LineageDirection::Upstream, 0, &opts);

    // Make the equivalence non-vacuous: the stored store really did hydrate from the container.
    assert!(
        store.sidecar_reads() > 0,
        "reloaded v19 store must read CA back from the sidecar for the query to see it"
    );

    // Inline query: materialise every column-analysis slot back into the graph (bodies stay
    // in the container, so this isolates the CA representation) and re-run the same calls.
    let flipped = store.hydrate_column_analysis_all().unwrap();
    assert!(flipped > 0, "expected to flip Stored CA slots to inline");
    let diag_inline = column_analysis_of_routine(&store, proc_idx, None).expect("inline diag");
    let node_inline = lineage_table(
        &store,
        dst_idx,
        LineageDirection::Upstream,
        3,
        &LineageConfig::default(),
    );
    let tree_inline =
        format_lineage_tree(&node_inline, &store, LineageDirection::Upstream, 0, &opts);

    assert_eq!(
        serde_json::to_string(&diag_stored).unwrap(),
        serde_json::to_string(&diag_inline).unwrap(),
        "column diagnostics differ between sidecar-backed and inline representations"
    );
    assert_eq!(
        tree_stored, tree_inline,
        "lineage tree differs between sidecar-backed and inline representations"
    );
}

/// §5.5 — the lineage hop filter decides connectivity from `read_tables` / `mapping_count`
/// alone. Those are duplicated inline in the `Stored` slot precisely so this pass never
/// touches the container (§5.2). Assert the inline accessors add zero sidecar reads, while
/// still agreeing with the fully-hydrated payload.
#[test]
fn should_not_hydrate_for_lineage_hop_filter() {
    use codeweb::graph::{AccessMode, Edge, Node};

    let _guard = PARSE_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_tmp, mut project) = etl_project("hop-filter");
    let store = project.load_store().unwrap();

    let stored_edge = store
        .graph()
        .edge_indices()
        .find(|&e| {
            matches!(&store.graph()[e],
                Edge::TableAccess { modes, column_analysis, .. }
                    if modes.contains(AccessMode::Write) && column_analysis.is_stored())
        })
        .expect("etl corpus must flush at least one Stored write TableAccess slot");

    let (slot_read_tables, slot_mapping_count) = match &store.graph()[stored_edge] {
        Edge::TableAccess {
            column_analysis, ..
        } => {
            assert!(
                column_analysis.has_inline_read_tables(),
                "Stored slot must carry inline read_tables for the filter"
            );
            let before = store.sidecar_reads();
            let tables: Vec<String> = column_analysis
                .read_tables_refs()
                .map(|t| t.to_lowercase())
                .collect();
            let maps = column_analysis.mapping_count();
            assert_eq!(
                store.sidecar_reads(),
                before,
                "hop-filter inline accessors (read_tables_refs / mapping_count) must not hydrate (§5.2)"
            );
            assert!(
                !tables.is_empty(),
                "write edge read_tables must be populated inline"
            );
            (tables, maps)
        }
        _ => unreachable!(),
    };

    // The counter is real: hydrating the same edge does read the container.
    let hydrated = store
        .edge_column_analysis_or_empty(stored_edge)
        .expect("hydrate stored CA");
    assert!(
        store.sidecar_reads() >= 1,
        "edge_column_analysis must count a sidecar read"
    );
    assert_eq!(
        hydrated.column_mappings.len(),
        slot_mapping_count,
        "inline mapping_count must match the sidecar payload length"
    );
    let (_, dst) = store.graph().edge_endpoints(stored_edge).unwrap();
    assert!(
        matches!(&store.graph()[dst], Node::Table { name, .. } if name == "dst_tbl"),
        "sanity: write edge targets dst_tbl"
    );
    let hydrated_reads: Vec<String> = hydrated
        .read_tables
        .unwrap()
        .into_iter()
        .map(|t| t.to_lowercase())
        .collect();
    for t in &slot_read_tables {
        assert!(
            hydrated_reads.iter().any(|h| h == t),
            "inline read_tables {t:?} missing from the hydrated payload"
        );
    }
}

/// §5.5 — a view `DependsOn` is stored as a bare `ColumnMappings` record (kind=3), not a
/// full `ColumnAnalysis`: hydrating it yields only `column_mappings`, while the write
/// `TableAccess` keeps the full analysis (insert/join/filters). The two record kinds must
/// not be collapsed.
#[test]
fn should_split_view_dependency_as_column_mappings_record() {
    use codeweb::graph::{AccessMode, Edge, Node};

    let _guard = PARSE_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_tmp, mut project) = etl_project("view-split");
    let store = project.load_store().unwrap();

    let mut saw_view_dep = false;
    let mut saw_full_write = false;

    for e in store.graph().edge_indices() {
        match &store.graph()[e] {
            Edge::DependsOn {
                column_analysis, ..
            } if column_analysis.is_stored() => {
                saw_view_dep = true;
                assert_eq!(
                    column_analysis.edge_kind_tag(),
                    Some(11),
                    "view slot must tag DependsOn (kind_tag 11 → RecordKind::ColumnMappings)"
                );
                let inline_maps = column_analysis.mapping_count();
                let ca = store
                    .edge_column_analysis_or_empty(e)
                    .expect("hydrate view DependsOn");
                assert!(
                    !ca.column_mappings.is_empty(),
                    "view DependsOn must carry column_mappings"
                );
                assert_eq!(
                    ca.column_mappings.len(),
                    inline_maps,
                    "inline mapping_count must match the ColumnMappings record"
                );
                assert!(
                    ca.join_conditions.is_empty()
                        && ca.hard_filters.is_empty()
                        && ca.insert_columns.is_empty()
                        && ca.update_columns.is_empty(),
                    "a ColumnMappings-only record must reconstruct empty for every other field, got {:?}",
                    ca
                );
            }
            Edge::TableAccess {
                modes,
                column_analysis,
                ..
            } if modes.contains(AccessMode::Write) && column_analysis.is_stored() => {
                let (_, dst) = store.graph().edge_endpoints(e).unwrap();
                if matches!(&store.graph()[dst], Node::Table { name, .. } if name == "dst_tbl") {
                    saw_full_write = true;
                    let ca = store
                        .edge_column_analysis_or_empty(e)
                        .expect("hydrate write TableAccess");
                    assert!(
                        !ca.insert_columns.is_empty(),
                        "write edge must store the full ColumnAnalysis (insert_columns present)"
                    );
                    assert!(
                        !ca.hard_filters.is_empty(),
                        "write edge must store the full ColumnAnalysis (hard_filters present)"
                    );
                }
            }
            _ => {}
        }
    }

    assert!(saw_view_dep, "expected a Stored view DependsOn edge");
    assert!(saw_full_write, "expected a Stored write TableAccess edge");
}

/// §5.5 — flushing column analysis into the records region must be deterministic: the same
/// corpus analysed twice yields a byte-identical sidecar apart from the header generation
/// field (mirrors the #175 builder-determinism guarantee, now extended to CA records).
#[test]
fn should_produce_identical_records_bytes_for_repeated_builds() {
    use codeweb::graph::sidecar::records_sidecar_path;

    let _guard = PARSE_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let records_of = |tag: &str| -> (Vec<u8>, u32) {
        let (_tmp, mut project) = etl_project(tag);
        let store_path = project.store_path();
        let record_count = project
            .load_store()
            .unwrap()
            .sidecar_meta()
            .map(|m| m.record_count)
            .unwrap_or(0);
        let mut bytes =
            fs::read(records_sidecar_path(&store_path)).expect("records sidecar exists");
        // Zero out the generation field (header bytes 16..24) — the only intended variance.
        for b in bytes[16..24].iter_mut() {
            *b = 0;
        }
        assert!(
            bytes.len() > 64,
            "records file must carry a header + region"
        );
        (bytes, record_count)
    };

    // Same project name so no identity can leak into the comparison.
    let (a, rc_a) = records_of("rebuild");
    let (b, rc_b) = records_of("rebuild");

    assert_eq!(
        rc_a, rc_b,
        "record count must be stable across identical builds"
    );
    assert!(
        rc_a > 0,
        "4c-1 must have written CA records into the container"
    );
    assert_eq!(
        a, b,
        "records region (excluding header generation) must be byte-identical across repeated builds"
    );
}

/// §5.4 (4c-2) — the build-time spill must be a storage change only. The same corpus
/// chunk-built with and without per-chunk flushing has to merge to the same graph and save
/// the same records bytes: `merge_table_access_edges` reconstructs its operands from the
/// still-appending temp container, `drop_identical_duplicate_edges` compares hydrated clones,
/// and `flush_records` re-packs spill refs into canonical ones. Also locks the #147 tri-state
/// across the spill: a `read_tables: None` analysis stays inline and must not degrade.
#[test]
fn should_keep_merge_results_with_chunked_column_analysis() {
    use codeweb::graph::builder::{GraphBuildContext, GraphBuilder};
    use codeweb::graph::sidecar::records_sidecar_path;
    use codeweb::graph::store::GraphStore;
    use codeweb::graph::{ColumnDataSlot, Edge, Node};
    use codeweb::parser;
    use std::path::{Path, PathBuf};

    let _guard = PARSE_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    // Chunk 1 defines `p_etl` (write fed by a read — spills) and `p_bare` (write with no
    // read source — stays inline by the carrier gate). Chunk 2 writes the same
    // (proc, table, flow_kind) key again, so the final merge straddles the chunk boundary
    // and, on the spilling twin, reads both operands back from the build spill.
    let chunks: Vec<Vec<&str>> = vec![
        vec![
            r#"
CREATE TABLE app.src_a (id INT, x TEXT);
CREATE TABLE app.dst_tbl (c1 TEXT);
CREATE OR REPLACE PROCEDURE app.p_etl() AS $$
BEGIN
    INSERT INTO app.dst_tbl (c1) SELECT a.x FROM app.src_a a WHERE a.id = 1;
END;
$$ LANGUAGE plpgsql;
CREATE OR REPLACE PROCEDURE app.p_bare() AS $$
BEGIN
    INSERT INTO app.dst_tbl (c1) VALUES ('k');
END;
$$ LANGUAGE plpgsql;
"#,
        ],
        vec![
            r#"
CREATE TABLE app.src_b (id INT, y TEXT);
CREATE OR REPLACE PROCEDURE app.p_etl() AS $$
BEGIN
    INSERT INTO app.dst_tbl (c1) SELECT b.y FROM app.src_b b WHERE b.id = 2;
END;
$$ LANGUAGE plpgsql;
"#,
        ],
    ];

    fn build(spill: bool, chunks: &[Vec<&str>]) -> (TempDir, PathBuf, usize) {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("sql");
        fs::create_dir_all(&src).unwrap();
        let store_path = tmp.path().join("store.bincode");
        let mut ctx = GraphBuildContext::new();
        if spill {
            GraphBuilder::enable_build_spill(&mut ctx, &store_path).unwrap();
        }
        for (i, chunk) in chunks.iter().enumerate() {
            let mut paths = Vec::new();
            for (j, sql) in chunk.iter().enumerate() {
                let p = src.join(format!("f{i}_{j}.sql"));
                fs::write(&p, sql).unwrap();
                paths.push(p);
            }
            let parsed = parser::parse_sql_files(&paths);
            GraphBuilder::build_sql_chunk(&mut ctx, &parsed);
            GraphBuilder::spill_column_analysis(&mut ctx).unwrap();
        }
        GraphBuilder::finalize_graph(&mut ctx);
        let spill_records = ctx
            .build_spill
            .as_ref()
            .map(|s| s.record_count() as usize)
            .unwrap_or(0);
        let mut store = GraphStore::from_graph("chunked", ctx.graph);
        store.attach_build_spill(ctx.build_spill.take());
        store.save_bincode(&store_path).unwrap();
        (tmp, store_path, spill_records)
    }

    let (_tmp_a, path_a, spill_a) = build(false, &chunks);
    assert_eq!(
        spill_a, 0,
        "the control twin never enables the spill container"
    );
    let (_tmp_b, path_b, spill_b) = build(true, &chunks);
    assert!(
        spill_b > 0,
        "the spilling twin must actually have written build records"
    );

    let records_of = |store_path: &Path| -> Vec<u8> {
        let mut bytes = fs::read(records_sidecar_path(store_path)).expect("records sidecar");
        // The only intended variance between two saves is the header generation field.
        for b in bytes[16..24].iter_mut() {
            *b = 0;
        }
        bytes
    };
    assert_eq!(
        records_of(&path_a),
        records_of(&path_b),
        "spilled build must re-pack byte-identical records into the canonical container"
    );

    fn merged_view(store_path: &Path) -> Vec<(String, String, usize, Option<Vec<String>>, usize)> {
        let store = GraphStore::load_bincode(store_path).unwrap();
        let graph = store.exportable_graph().unwrap();
        let name = |idx: petgraph::graph::NodeIndex| match &graph[idx] {
            Node::Procedure { id, .. } => format!("proc:{}", id.name),
            Node::Table { name, .. } => format!("tbl:{name}"),
            other => format!("other:{:?}", std::mem::discriminant(other)),
        };
        let mut out = Vec::new();
        for e in graph.edge_indices() {
            if let Edge::TableAccess {
                column_analysis, ..
            } = &graph[e]
            {
                let (src, dst) = graph.edge_endpoints(e).unwrap();
                let ColumnDataSlot::Inline(a) = column_analysis else {
                    panic!("exportable graph must be fully materialised");
                };
                out.push((
                    name(src),
                    name(dst),
                    a.hard_filters.len(),
                    a.read_tables.clone(),
                    a.column_mappings.len(),
                ));
            }
        }
        out.sort();
        out
    }

    let view_a = merged_view(&path_a);
    let view_b = merged_view(&path_b);
    assert_eq!(
        view_a, view_b,
        "merge/dedup results must not depend on when the analyses were spilled"
    );

    let etl: Vec<_> = view_a
        .iter()
        .filter(|(s, d, ..)| s == "proc:p_etl" && d == "tbl:dst_tbl")
        .collect();
    assert_eq!(
        etl.len(),
        1,
        "the two chunks' writes to the same key must collapse into one edge, got {etl:?}"
    );
    let (_, _, filters, read_tables, _) = &etl[0];
    assert_eq!(
        *filters, 2,
        "hard filters from both chunks must survive the union"
    );
    let mut tables = read_tables
        .as_ref()
        .expect("hydrated union keeps read_tables Some")
        .clone();
    tables.sort();
    assert!(
        tables.iter().any(|t| t.ends_with("src_a")) && tables.iter().any(|t| t.ends_with("src_b")),
        "read_tables union must carry both chunks' sources, got {tables:?}"
    );

    let bare = view_a
        .iter()
        .find(|(s, d, ..)| s == "proc:p_bare" && d == "tbl:dst_tbl")
        .expect("p_bare write edge");
    assert_eq!(
        bare.3,
        Some(vec![]),
        "a VALUES-only write computes an empty read set; that `Some(empty)` shape — the \
         pre-#147-None sentinel it must never collapse into — must survive the spill round-trip \
         identically on both twins (the twin equality above already pins view_a == view_b)"
    );
}
