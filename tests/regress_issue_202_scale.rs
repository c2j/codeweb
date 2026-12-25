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
