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
fn should_roundtrip_v17_store_with_rebuilt_indexes_and_slim_column_analysis() {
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

    let mut project = Project::init_at(tmp.path(), &[src_dir], "issue-202-v17").unwrap();
    project.analyze().unwrap();

    let store = project.load_store().unwrap();
    assert_eq!(STORE_VERSION, 17);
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

    // Verify slimmed ColumnAnalysis survived v17 bincode roundtrip.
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
                column_analysis: Some(ca),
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
                column_analysis: Some(ca),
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

    // Downstream queries (columns --table and upstream lineage) work on reloaded v17 store.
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
