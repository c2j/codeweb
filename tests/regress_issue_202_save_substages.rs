//! Issue #202 · Tier 4 · 4c-3a — save-substage telemetry ledger (§11.3).
//!
//! The single `stage=save` line hid four very different memory events. This
//! bill pins the Phase 6 split: `save_index` (eager fingerprint/lock index
//! build or the incremental remap), `save_variant_map` (variant enrichment),
//! `save_manifest` (manifest rewrite), and `save_flush_records` (the records
//! container rewrite inside `save_bincode`). Zero behaviour change: the
//! aggregate `save` line stays, the substage lines are INFO-only (no extra
//! warn side effects), and the ledger feeds the 5a window budget + the
//! flatness numeric line (#202 clause 3).

use codeweb::parse_log;
use codeweb::project::Project;
use std::fs;
use std::sync::Mutex;
use tempfile::TempDir;

// Serialize tests in this binary that share the global parse_log handle.
static PARSE_LOG_LOCK: Mutex<()> = Mutex::new(());

fn write_corpus(src_dir: &std::path::Path) {
    fs::write(
        src_dir.join("etl.sql"),
        r#"
CREATE TABLE app.src_a (id INT, x TEXT, flag TEXT);
CREATE TABLE app.dst_tbl (c1 TEXT, c2 TEXT);

CREATE OR REPLACE PROCEDURE app.p_etl() AS $$
BEGIN
    INSERT INTO app.dst_tbl (c1, c2)
    SELECT a.x, a.flag FROM app.src_a a WHERE a.flag = '1';
END;
$$ LANGUAGE plpgsql;
"#,
    )
    .unwrap();
}

/// One analyze must bill exactly one INFO line per Phase 6 substage, in
/// execution order, with the aggregate `save` line preserved unchanged, and the
/// whole run must stay warn-free (`parse_log::init` zeroes the counters per
/// run, so `summary()` is a run-scoped guard — review note 2).
#[test]
fn should_bill_phase6_substages_in_order_on_full_build() {
    let _guard = PARSE_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    let src_dir = tmp.path().join("sql");
    fs::create_dir_all(&src_dir).unwrap();
    write_corpus(&src_dir);

    // Neutralize outer overrides so "zero warns this run" stays deterministic:
    // a leaked CODEWEB_RSS_LIMIT_MB would legitimately warn via the note-5
    // echo, a leaked CODEWEB_RSS_WARN_MB could trip the aggregate rss warning.
    std::env::remove_var("CODEWEB_RSS_LIMIT_MB");
    std::env::remove_var("CODEWEB_RSS_WARN_MB");

    let mut project = Project::init_at(tmp.path(), &[src_dir], "substage-ledger").unwrap();
    project.analyze().unwrap();

    let log_path = tmp.path().join(".codeweb").join("parse.log");
    let log = fs::read_to_string(&log_path).expect("parse.log should exist");

    let stages = [
        "stage=save_index ",
        "stage=save_variant_map ",
        "stage=save_manifest ",
        "stage=save_flush_records ",
    ];
    let mut last_pos = 0usize;
    for stage in stages {
        assert_eq!(
            log.matches(stage).count(),
            1,
            "expected exactly one INFO bill line for {stage}, got:\n{log}"
        );
        let pos = log.find(stage).unwrap();
        assert!(
            pos > last_pos,
            "{stage} must be billed after the previous substage"
        );
        last_pos = pos;
        let line = log
            .lines()
            .find(|l| l.contains(stage))
            .unwrap_or_else(|| panic!("no line for {stage}"));
        assert!(
            line.starts_with("[INFO]"),
            "substage billing must be INFO-only, got: {line}"
        );
        assert!(
            line.contains("elapsed_ms=") && line.contains("rss_mb="),
            "substage lines must carry the same metrics as the aggregate, got: {line}"
        );
    }
    // INFO-only means more than the line prefix: a substage must never
    // piggyback a WARN bill either (e.g. if `log_substage_metrics` ever grows
    // a threshold check, this catches it).
    for line in log.lines().filter(|l| l.starts_with("[WARN]")) {
        for name in [
            "save_index",
            "save_variant_map",
            "save_manifest",
            "save_flush_records",
        ] {
            assert!(
                !line.contains(name),
                "substage billing must have no warn side effect, got: {line}"
            );
        }
    }
    // Run-scoped counter guard catches any warn this run emitted, including
    // messages that avoid naming the substages (the token scan above cannot).
    let (warnings, _errors) = parse_log::summary();
    assert_eq!(
        warnings, 0,
        "the substage ledger must add zero warn side effects to a full build, \
         got parse.log:\n{log}"
    );
    // Aggregate preserved and last: the ledger must stay additive.
    let agg = log
        .find("stage=save elapsed_ms=")
        .expect("aggregate stage=save line must remain");
    assert!(
        agg > last_pos,
        "aggregate save must close the substage bill"
    );
}

/// The incremental path remaps preserved indexes instead of rebuilding them —
/// it must still produce the full substage bill (parse.log is per-run truncated,
/// so this asserts the latest analyze alone carries all four stages, i.e. the
/// `from_incremental_graph` arm is billed, not silently skipped).
#[test]
fn should_bill_phase6_substages_on_incremental_refresh_too() {
    let _guard = PARSE_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    let src_dir = tmp.path().join("sql");
    fs::create_dir_all(&src_dir).unwrap();
    write_corpus(&src_dir);

    std::env::remove_var("CODEWEB_RSS_LIMIT_MB");
    std::env::remove_var("CODEWEB_RSS_WARN_MB");

    let mut project = Project::init_at(tmp.path(), &[src_dir.clone()], "substage-inc").unwrap();
    project.analyze().unwrap();

    fs::write(
        src_dir.join("extra.sql"),
        "CREATE TABLE app.src_b (id INT);\n",
    )
    .unwrap();
    let mut reopened = Project::find(tmp.path()).unwrap();
    let report = reopened.analyze().unwrap();
    assert!(
        !report.is_full_build,
        "adding one file to a built project must take the incremental path"
    );

    let log_path = tmp.path().join(".codeweb").join("parse.log");
    let log = fs::read_to_string(&log_path).expect("parse.log should exist");
    for stage in [
        "stage=save_index ",
        "stage=save_variant_map ",
        "stage=save_manifest ",
        "stage=save_flush_records ",
    ] {
        assert_eq!(
            log.matches(stage).count(),
            1,
            "the incremental analyze must re-bill {stage} in its own log, got:\n{log}"
        );
    }
    // Same run-scoped warn-free guard; the counters were re-zeroed by this
    // second analyze's `parse_log::init`, so they bill the incremental run.
    let (warnings, _errors) = parse_log::summary();
    assert_eq!(
        warnings, 0,
        "the incremental ledger must also add zero warn side effects, got:\n{log}"
    );
}
