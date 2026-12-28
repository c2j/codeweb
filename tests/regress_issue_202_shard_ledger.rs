//! Issue #202 · Tier 5a-1 — shard-plan telemetry (§11.4-1 / §11.7).
//!
//! Before any shard container exists, the run must disclose *how it will be*
//! sharded and what each shard window costs in residency. 5a-1 is pure INFO
//! telemetry: one `stage=shard_plan` header per run plus exactly one
//! `stage=shard_residency` bill per planned shard, in ascending order, with zero
//! behaviour change to the monolithic build.

use codeweb::project::Project;
use std::fs;
use std::sync::Mutex;
use tempfile::TempDir;

// Serialize tests in this binary that share the global parse_log handle.
static PARSE_LOG_LOCK: Mutex<()> = Mutex::new(());

fn write_sql_corpus(src_dir: &std::path::Path, n: usize) {
    for i in 1..=n {
        fs::write(
            src_dir.join(format!("t{i:02}.sql")),
            format!(
                r#"
CREATE OR REPLACE PROCEDURE app.p{i:02}() AS $$
BEGIN
    INSERT INTO app.t{i:02}_log (c) SELECT x FROM app.t{i:02}_src;
END;
$$ LANGUAGE plpgsql;
"#
            ),
        )
        .unwrap();
    }
}

fn analyze_with_window(tmp: &TempDir, files: usize, window: Option<usize>) -> String {
    let _guard = PARSE_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = tmp.path();
    let src_dir = root.join("sql");
    fs::create_dir_all(&src_dir).unwrap();
    write_sql_corpus(&src_dir, files);

    // Neutralize outer RSS overrides so "warn-free this run" stays deterministic.
    std::env::remove_var("CODEWEB_RSS_LIMIT_MB");
    std::env::remove_var("CODEWEB_RSS_WARN_MB");

    let mut project = Project::init_at(root, &[src_dir], "shard-ledger").unwrap();
    if let Some(window) = window {
        let toml_path = root.join("codeweb.toml");
        let toml = fs::read_to_string(&toml_path).unwrap();
        fs::write(
            &toml_path,
            toml.replace(
                "# build_shard_files = 2000",
                &format!("build_shard_files = {window}"),
            ),
        )
        .unwrap();
        project = Project::open_exact(root).unwrap();
    }
    project.analyze().unwrap();
    drop(project);

    fs::read_to_string(root.join(".codeweb").join("parse.log")).expect("parse.log")
}

fn residency_lines(log: &str) -> Vec<(usize, usize)> {
    log.lines()
        .filter(|l| l.contains("stage=shard_residency "))
        .map(|l| {
            let shard = l
                .split("shard=")
                .nth(1)
                .and_then(|s| s.split_whitespace().next())
                .and_then(|s| s.parse().ok())
                .expect("shard index field");
            let done = l
                .split("done_files=")
                .nth(1)
                .and_then(|s| s.split_whitespace().next())
                .and_then(|s| s.parse().ok())
                .expect("done_files field");
            (shard, done)
        })
        .collect()
}

/// Configured window: 5 files / window 2 → plan bills 3 shards and exactly one
/// ascending residency report per shard, closing at the planned cumulative
/// counts, with nodes/edges/rss fields present and the run warn-free.
#[test]
fn should_bill_one_residency_report_per_planned_shard() {
    let tmp = TempDir::new().unwrap();
    let log = analyze_with_window(&tmp, 5, Some(2));

    let plan = log
        .lines()
        .find(|l| l.contains("stage=shard_plan "))
        .expect("one shard_plan header");
    assert!(
        plan.contains("shards=3") && plan.contains("window=2") && plan.contains("files=5"),
        "plan header must disclose shards/window/run files, got: {plan}"
    );
    assert_eq!(
        log.matches("stage=shard_plan ").count(),
        1,
        "exactly one plan header per run"
    );

    let bills = residency_lines(&log);
    assert_eq!(
        bills,
        vec![(0, 2), (1, 4), (2, 5)],
        "one ascending residency bill per shard, last one partial, closing at the planned counts"
    );
    for l in log.lines().filter(|l| l.contains("stage=shard_residency ")) {
        assert!(
            l.contains("nodes=") && l.contains("edges=") && l.contains("rss_mb="),
            "residency bill needs the skeleton counts and rss: {l}"
        );
    }

    let plan_pos = log.find("stage=shard_plan ").unwrap();
    let first_bill = log.find("stage=shard_residency ").unwrap();
    assert!(
        plan_pos < first_bill,
        "the plan header precedes the residency bills it indexes"
    );
    assert!(
        !log.contains("WARN"),
        "shard telemetry is INFO-only and must not add warn side effects:\n{log}"
    );

    // Zero behaviour change: the monolithic store still loads and bills save.
    let mut reopened = Project::open_exact(tmp.path()).unwrap();
    let store = reopened
        .load_store()
        .expect("store loads after a sharded-plan run");
    assert_eq!(store.manifest().len(), 5);
}

/// No knob: the disclosed default window is used, a small corpus plans one
/// shard, and the residency report still closes at the run total.
#[test]
fn should_plan_a_single_default_shard_when_the_knob_is_unset() {
    let tmp = TempDir::new().unwrap();
    let log = analyze_with_window(&tmp, 3, None);

    let plan = log
        .lines()
        .find(|l| l.contains("stage=shard_plan "))
        .expect("one shard_plan header");
    assert!(
        plan.contains("shards=1") && plan.contains("files=3"),
        "default window must fold a tiny corpus into one shard, got: {plan}"
    );
    assert_eq!(
        residency_lines(&log),
        vec![(0, 3)],
        "still exactly one residency report, closing at the full run"
    );
    assert!(!log.contains("WARN"), "warn-free:\n{log}");
}

/// Teeth for "a configured 0 clamps to 1": with the raw value the reporter would
/// group per file (via `plan_build_shards`' own clamp) yet the header would
/// advertise an impossible window=0.
#[test]
fn should_clamp_a_configured_zero_window_to_one_file_per_shard() {
    let log = analyze_with_window(&TempDir::new().unwrap(), 3, Some(0));
    let plan = log
        .lines()
        .find(|l| l.contains("stage=shard_plan "))
        .expect("plan header");
    assert!(
        plan.contains("window=1") && plan.contains("shards=3"),
        "configured 0 must bill as window=1, one shard per file: {plan}"
    );
    assert_eq!(
        residency_lines(&log),
        vec![(0, 1), (1, 2), (2, 3)],
        "clamped window still bills every shard exactly once"
    );
}
