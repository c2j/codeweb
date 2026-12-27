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
            Edge::TableAccess {
                modes,
                column_analysis: codeweb::graph::ColumnDataSlot::Inline(ca),
                ..
            } => {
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
            Edge::DependsOn {
                column_analysis: codeweb::graph::ColumnDataSlot::Inline(ca),
                ..
            } => {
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
    let diag = column_analysis_of_routine(store.graph(), proc_idx.unwrap(), Some("src_a"))
        .expect("routine column diagnostics");
    assert!(!diag.hard_filters.is_empty());
    assert!(!diag.join_conditions.is_empty());

    let lineage = lineage_table(
        store.graph(),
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
