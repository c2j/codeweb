//! Issue #202 · Tier 4 · 4c-3b — build-time `body_sql` spill (§11.3 L1).
//!
//! Chunked builds externalize routine bodies into the transient spill container while
//! parsing, so the eager indexes and the save re-pack must work through that indirection
//! without changing anything a query can see. This regress drives the real chunk loop
//! (`sql_chunk_size = 1`, three files → three spill passes) through `Project::analyze`,
//! then repeats the incremental path after an edit. Zero semantic change is the contract:
//! stored slots, container census, query results, and the indexes all match what an
//! all-inline build would produce, and the run stays warn-free.

use codeweb::graph::store::GraphStore;
use codeweb::graph::{Node, ProcedureBodySql};
use codeweb::parse_log;
use codeweb::project::Project;
use std::fs;
use std::sync::Mutex;
use tempfile::TempDir;

// Tests in this binary share the global parse_log handle.
static PARSE_LOG_LOCK: Mutex<()> = Mutex::new(());

fn write_corpus(sql_dir: &std::path::Path) {
    fs::create_dir_all(sql_dir).unwrap();
    fs::write(
        sql_dir.join("f_alpha.sql"),
        r#"
CREATE TABLE app.t1 (id INT, a1 TEXT);
CREATE OR REPLACE PROCEDURE app.p_alpha() AS $$
BEGIN
    SELECT a1 FROM app.t1 FOR UPDATE;
    SELECT a1 FROM app.t1;
END;
$$ LANGUAGE plpgsql;
"#,
    )
    .unwrap();
    fs::write(
        sql_dir.join("f_beta.sql"),
        r#"
CREATE TABLE app.t2 (id INT, b1 TEXT);
CREATE OR REPLACE PROCEDURE app.p_beta() AS $$
BEGIN
    SELECT b1 FROM app.t2 FOR SHARE;
END;
$$ LANGUAGE plpgsql;
"#,
    )
    .unwrap();
    fs::write(
        sql_dir.join("f_gamma.sql"),
        r#"
CREATE TABLE app.t3 (id INT, c1 TEXT);
CREATE OR REPLACE PROCEDURE app.p_gamma() AS $$
BEGIN
    SELECT c1 FROM app.t3;
    UPDATE app.t3 SET c1 = c1;
    SELECT c1 FROM app.t3 FOR UPDATE OF c1;
END;
$$ LANGUAGE plpgsql;
"#,
    )
    .unwrap();
}

fn all_sql_texts(store: &GraphStore, proc_name: &str, expect_stored: bool) -> Vec<String> {
    let mut hits: Vec<Vec<ProcedureBodySql>> = Vec::new();
    for idx in store.graph().node_indices() {
        if let Node::Procedure { id, body_sql, .. } = &store.graph()[idx] {
            assert_eq!(
                body_sql.is_stored(),
                expect_stored,
                "{}: the save must {}",
                id.name,
                if expect_stored {
                    "leave the body as a container pointer"
                } else {
                    "keep the body inline (JSON format never builds spill)"
                },
            );
            if id.name == proc_name {
                hits.push(store.node_body_sql(idx).unwrap());
            }
        }
    }
    assert_eq!(hits.len(), 1, "exactly one procedure named {proc_name}");
    hits.into_iter().flatten().map(|f| f.sql_text).collect()
}

#[test]
fn should_keep_spilled_bodies_queryable_and_indexes_exact_through_chunked_builds() {
    let _guard = PARSE_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::remove_var("CODEWEB_RSS_LIMIT_MB");
    std::env::remove_var("CODEWEB_RSS_WARN_MB");

    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let sql_dir = root.join("sql");
    write_corpus(&sql_dir);

    Project::init_at(root, &[sql_dir.clone()], "body-spill").unwrap();
    // Force one file per chunk: three SQL files → three spill passes over the cursor.
    let toml_path = root.join("codeweb.toml");
    let toml = fs::read_to_string(&toml_path).unwrap();
    assert!(toml.contains("# sql_chunk_size = 100"));
    fs::write(
        &toml_path,
        toml.replace("# sql_chunk_size = 100", "sql_chunk_size = 1"),
    )
    .unwrap();

    let mut project = Project::open_exact(root).unwrap();
    project.analyze().unwrap();
    let store = GraphStore::load_bincode(&root.join(".codeweb").join("store.bincode")).unwrap();

    // Bodies survive the spill → save → reload round trip with exact texts.
    let alpha = all_sql_texts(&store, "p_alpha", true);
    assert_eq!(alpha.len(), 2, "p_alpha keeps both fragments: {alpha:?}");
    assert!(alpha[0].contains("for update"));
    let beta = all_sql_texts(&store, "p_beta", true);
    assert_eq!(beta.len(), 1);
    assert!(beta[0].contains("for share"));
    let gamma = all_sql_texts(&store, "p_gamma", true);
    assert_eq!(
        gamma.len(),
        3,
        "p_gamma keeps all three fragments: {gamma:?}"
    );

    // The eager indexes saw every spilled body: three routines with distinct lock kinds,
    // one fingerprint entry per non-empty fragment.
    let locks = store.lock_clause_index();
    assert!(
        locks.contains_key("for_update") && locks.contains_key("for_share"),
        "both lock kinds must be indexed through the spill: {locks:?}"
    );
    let fingerprint_entries: usize = store
        .sql_fingerprint_index()
        .values()
        .map(|v| v.len())
        .sum();
    assert_eq!(
        fingerprint_entries, 6,
        "2 + 1 + 3 fragments must each contribute one fingerprint entry"
    );

    // 4c-3b adds no warn side effects (run-scoped counters, zeroed at `parse_log::init`).
    let (warnings, errors) = parse_log::summary();
    assert_eq!(
        (warnings, errors),
        (0, 0),
        "a spilled full build must stay warn-free"
    );

    // --- incremental: the re-parsed file's bodies spill again and re-index exactly ---
    fs::write(
        sql_dir.join("f_beta.sql"),
        r#"
CREATE OR REPLACE PROCEDURE app.p_beta() AS $$
BEGIN
    SELECT b1 FROM app.t2 FOR NO KEY UPDATE;
    SELECT b2 FROM app.t2;
END;
$$ LANGUAGE plpgsql;
"#,
    )
    .unwrap();
    project.analyze().unwrap();
    let store = GraphStore::load_bincode(&root.join(".codeweb").join("store.bincode")).unwrap();

    let beta = all_sql_texts(&store, "p_beta", true);
    assert_eq!(
        beta.len(),
        2,
        "edited body reflects both new fragments: {beta:?}"
    );
    assert!(beta[0].contains("for no key update"));
    let alpha = all_sql_texts(&store, "p_alpha", true);
    assert_eq!(alpha.len(), 2, "carried procedures keep their bodies");
    assert!(
        store.lock_clause_index().contains_key("for_no_key_update"),
        "the delta re-index must read the re-parsed body through the spill"
    );
    assert!(
        !store.lock_clause_index().contains_key("for_share"),
        "the evicted node's lock kind must be gone, not ghost-preserved"
    );
    let fingerprint_entries: usize = store
        .sql_fingerprint_index()
        .values()
        .map(|v| v.len())
        .sum();
    assert_eq!(
        fingerprint_entries, 7,
        "2 (alpha) + 2 (beta edited) + 3 (gamma) = seven fragment entries"
    );

    let (warnings, errors) = parse_log::summary();
    assert_eq!(
        (warnings, errors),
        (0, 0),
        "a spilled incremental build must stay warn-free"
    );
}

/// PR #215 review blocker: `[store] format = "json"` is documented in
/// `docs/user-guide.md`, and its save path hydrates bodies from the canonical container
/// only — a chunked build that spilled into the transient container left tagged pointers
/// the JSON export could not resolve, turning `analyze` into a hard error where `main`
/// succeeded. The JSON format must keep the pre-4c-2 resident build: analyze succeeds,
/// the document contains no container pointers, and bodies stay queryable inline — full
/// build and incremental alike.
#[test]
fn should_keep_the_json_store_format_on_the_resident_build_path() {
    let _guard = PARSE_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::remove_var("CODEWEB_RSS_LIMIT_MB");
    std::env::remove_var("CODEWEB_RSS_WARN_MB");

    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let sql_dir = root.join("sql");
    write_corpus(&sql_dir);

    Project::init_at(root, &[sql_dir.clone()], "json-format").unwrap();
    let toml_path = root.join("codeweb.toml");
    let toml = fs::read_to_string(&toml_path).unwrap();
    assert!(toml.contains("format = \"bincode\""));
    fs::write(
        &toml_path,
        toml.replace(
            "path = \".codeweb/store.bincode\"",
            "path = \".codeweb/store.json\"",
        )
        .replace("format = \"bincode\"", "format = \"json\"")
        .replace("# sql_chunk_size = 100", "sql_chunk_size = 1"),
    )
    .unwrap();

    let mut project = Project::open_exact(root).unwrap();
    project.analyze().unwrap();
    let store_path = root.join(".codeweb").join("store.json");
    let raw = fs::read_to_string(&store_path).unwrap();
    assert!(
        !raw.contains("\"Stored\""),
        "the human-readable store must never carry container pointers"
    );
    let store = GraphStore::load_json(&store_path).unwrap();

    let alpha = all_sql_texts(&store, "p_alpha", false);
    assert_eq!(alpha.len(), 2, "p_alpha keeps both fragments: {alpha:?}");
    assert!(alpha[0].contains("for update"));
    assert_eq!(all_sql_texts(&store, "p_beta", false).len(), 1);
    assert_eq!(all_sql_texts(&store, "p_gamma", false).len(), 3);

    let (warnings, errors) = parse_log::summary();
    assert_eq!(
        (warnings, errors),
        (0, 0),
        "a JSON build must stay warn-free"
    );

    // --- incremental on the JSON path: same resident contract after an edit ---
    fs::write(
        sql_dir.join("f_beta.sql"),
        r#"
CREATE OR REPLACE PROCEDURE app.p_beta() AS $$
BEGIN
    SELECT b1 FROM app.t2 FOR NO KEY UPDATE;
    SELECT b2 FROM app.t2;
END;
$$ LANGUAGE plpgsql;
"#,
    )
    .unwrap();
    project.analyze().unwrap();
    let raw = fs::read_to_string(&store_path).unwrap();
    assert!(
        !raw.contains("\"Stored\""),
        "the incremental JSON rewrite must stay pointer-free too"
    );
    let store = GraphStore::load_json(&store_path).unwrap();
    let beta = all_sql_texts(&store, "p_beta", false);
    assert_eq!(beta.len(), 2, "edited body has both fragments: {beta:?}");
    assert!(beta[0].contains("for no key update"));
    assert_eq!(all_sql_texts(&store, "p_alpha", false).len(), 2);

    let (warnings, errors) = parse_log::summary();
    assert_eq!(
        (warnings, errors),
        (0, 0),
        "a JSON incremental build must stay warn-free"
    );
}
