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
    analyze_patched(tmp, files, window, Some(false))
}

/// Lay down the corpus + `codeweb.toml` with the 5a-2 knobs patched, but do
/// not analyze — for arms that run the build through the CLI binary (which
/// carries per-child env the in-proc tests must never set).
fn prepare_patched_project(
    tmp: &TempDir,
    files: usize,
    window: Option<usize>,
    shard_build: Option<bool>,
) {
    let root = tmp.path();
    let src_dir = root.join("sql");
    fs::create_dir_all(&src_dir).unwrap();
    write_sql_corpus(&src_dir, files);

    Project::init_at(root, &[src_dir], "shard-ledger").unwrap();
    let toml_path = root.join("codeweb.toml");
    let mut toml = fs::read_to_string(&toml_path).unwrap();
    if let Some(window) = window {
        toml = toml.replace(
            "# build_shard_files = 2000",
            &format!("build_shard_files = {window}"),
        );
    }
    if let Some(shard_build) = shard_build {
        toml = toml.replace(
            "# shard_build = true",
            &format!("shard_build = {shard_build}"),
        );
    }
    fs::write(&toml_path, toml).unwrap();
}

/// Analyze `files` procedures with the 5a-2 knobs patched into the template.
/// `shard_build`: `None` leaves the template's commented default-on line alone,
/// `Some(b)` writes it explicitly. The caller keeps `tmp` alive and inspects
/// the artifacts afterwards.
fn analyze_patched(
    tmp: &TempDir,
    files: usize,
    window: Option<usize>,
    shard_build: Option<bool>,
) -> String {
    let _guard = PARSE_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = tmp.path();

    // Neutralize outer RSS overrides so "warn-free this run" stays deterministic.
    std::env::remove_var("CODEWEB_RSS_LIMIT_MB");
    std::env::remove_var("CODEWEB_RSS_WARN_MB");
    std::env::remove_var("CODEWEB_KEEP_SHARD");

    prepare_patched_project(tmp, files, window, shard_build);
    let mut project = Project::open_exact(root).unwrap();
    project.analyze().unwrap();
    drop(project);

    fs::read_to_string(root.join(".codeweb").join("parse.log")).expect("parse.log")
}

/// Per-node/per-edge bincode dump of the saved graph, with the TempDir root
/// normalized away. store.bincode embeds absolute source paths, so raw bytes
/// can never match across two directories; the red line is instead byte-exact
/// over the graph payload once each arm's root (canonical and as-created form)
/// is swapped for a fixed placeholder. Strictly stronger than the #175
/// canonical signature, which only tags edge variants.
fn graph_bytes(tmp: &TempDir) -> Vec<u8> {
    let as_created = tmp.path().to_string_lossy().into_owned();
    let canonical = std::fs::canonicalize(tmp.path())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut out = Vec::new();
    {
        let mut project = Project::open_exact(tmp.path()).unwrap();
        let store = project.load_store().expect("store loads");
        let graph = store.graph();
        for idx in graph.node_indices() {
            out.extend(bincode::serialize(&graph[idx]).unwrap());
        }
        for idx in graph.edge_indices() {
            let (s, d) = graph.edge_endpoints(idx).unwrap();
            out.extend(bincode::serialize(&(s.index() as u32, d.index() as u32)).unwrap());
            out.extend(bincode::serialize(&graph[idx]).unwrap());
        }
    }
    let mut roots = vec![as_created, canonical];
    roots.sort_by_key(|r| std::cmp::Reverse(r.len())); // longest form first
    for root in roots {
        if !root.is_empty() {
            replace_all(&mut out, root.as_bytes(), b"@@ROOT@@");
        }
    }
    out
}

fn replace_all(haystack: &mut Vec<u8>, needle: &[u8], with: &[u8]) {
    let mut cursor = 0usize;
    while let Some(pos) = find_sub(haystack, needle, cursor) {
        haystack.splice(pos..pos + needle.len(), with.iter().copied());
        cursor = pos + with.len();
    }
}

fn find_sub(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    haystack[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| from + p)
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
#[test]
fn should_keep_store_bytes_identical_between_monolithic_and_sharded_flush() {
    let mono = TempDir::new().unwrap();
    let sharded = TempDir::new().unwrap();
    let log_mono = analyze_patched(&mono, 5, Some(2), Some(false));
    let log_sharded = analyze_patched(&sharded, 5, Some(2), Some(true));

    assert!(
        !log_mono.contains("stage=shard_flush "),
        "explicit false means opt-out: that path flushes nothing"
    );
    assert!(
        !mono
            .path()
            .join(".codeweb")
            .join("store.cwebshard")
            .exists(),
        "no container on the monolithic path"
    );

    let flush = log_sharded
        .lines()
        .find(|l| l.contains("stage=shard_flush "))
        .expect("one shard_flush bill per sharded run");
    for field in ["blocks=3", "nodes=", "edges=", "syms=", "bytes="] {
        assert!(
            flush.contains(field),
            "shard_flush bill lacks {field}: {flush}"
        );
    }
    assert!(
        !log_sharded.contains("WARN"),
        "flush telemetry is INFO-only, like every other 5a bill"
    );

    // The red line (§11.4-4): same corpus, same window — the graph the
    // store holds must not notice the container existed. Store bytes embed
    // the absolute TempDir root, so the twin is compared per node / per
    // edge through their bincode encodings with the root normalized
    // (see graph_bytes).
    let store_mono = fs::read(mono.path().join(".codeweb").join("store.bincode")).unwrap();
    let store_sharded = fs::read(sharded.path().join(".codeweb").join("store.bincode"))
        .expect("sharded run still saves the store");
    assert_eq!(store_mono.len(), store_sharded.len(), "twin store size");
    assert_eq!(
        graph_bytes(&mono),
        graph_bytes(&sharded),
        "twin red line: sharded flush must leave the graph byte-identical"
    );
}

/// Binary locator for the CLI arm of the container test: `CODEWEB_KEEP_SHARD`
/// stays a per-child env — the in-proc tests must never see it set (their
/// delete-after-save arm reads the process env during `analyze`).
fn codeweb_bin() -> std::path::PathBuf {
    let base = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target");
    let bin_name = if cfg!(windows) {
        "codeweb.exe"
    } else {
        "codeweb"
    };
    if let Ok(entries) = std::fs::read_dir(&base) {
        for entry in entries.flatten() {
            let p = entry.path().join("debug").join(bin_name);
            if p.exists() {
                return p;
            }
        }
    }
    base.join("debug").join(bin_name)
}

#[test]
fn should_expose_flushed_blocks_and_symbol_runs_matching_the_store() {
    let sharded = TempDir::new().unwrap();
    prepare_patched_project(&sharded, 5, Some(2), Some(true));
    let root_arg = sharded.path().to_str().unwrap().to_string();
    let out = std::process::Command::new(codeweb_bin())
        .current_dir(sharded.path())
        .args(["analyze", "-p", &root_arg])
        .env("CODEWEB_KEEP_SHARD", "1")
        .env_remove("CODEWEB_RSS_LIMIT_MB")
        .env_remove("CODEWEB_RSS_WARN_MB")
        .output()
        .expect("failed to run codeweb");
    assert!(
        out.status.success(),
        "CLI analyze failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let container_path = sharded.path().join(".codeweb").join("store.cwebshard");
    let container = codeweb::graph::shard::ShardContainer::open(&container_path)
        .expect("flushed container opens");
    assert_eq!(container.block_count(), 3, "window 2 over 5 files");

    let mut project = Project::open_exact(sharded.path()).unwrap();
    let store = project.load_store().expect("store loads");
    assert_eq!(container.node_total(), store.graph().node_count());
    assert_eq!(container.edges().unwrap().len(), store.graph().edge_count());

    // The container is a prefix of the saved graph: finalize did not
    // disturb it on this corpus, so global indices line up.
    use codeweb::graph::key::NodeKey;
    let mut global = 0usize;
    for block in 0..container.block_count() {
        for node in container.node_block(block).unwrap() {
            let live = &store.graph()[petgraph::graph::NodeIndex::new(global)];
            assert_eq!(
                NodeKey::from_node(&node).to_string(),
                NodeKey::from_node(live).to_string(),
                "container node {global}"
            );
            global += 1;
        }
    }

    // Symbol runs agree with the store's own sorted name_index, first
    // occurrence (lowest global index) per key.
    let mut first: std::collections::HashMap<&str, u32> = Default::default();
    for (key, idx) in store.name_index() {
        first.entry(key.as_str()).or_insert(idx.index() as u32);
    }
    assert!(!first.is_empty(), "corpus produced name entries");
    for (key, want) in &first {
        assert_eq!(
            container.lookup_symbol(key).map(|(_, idx)| idx),
            Some(*want),
            "symbol run lookup for {key}"
        );
    }
}

/// 5a-3 integration: with `shard_build` on, the resolve post-pass runs on
/// disk-resident sorted runs. The saved graph must be byte-identical (root
/// normalized) to the RAM-map run, the `stage=shard_resolve mode=runs` bill
/// must appear exactly once with no fallback, and every transient run file
/// must be gone when the process is done.
#[test]
fn run_backed_resolve_matches_maps_and_bills_the_ledger() {
    let off = TempDir::new().unwrap();
    let log_off = analyze_patched(&off, 40, None, Some(false));
    assert!(
        !log_off.contains("stage=shard_resolve "),
        "shard_build off must not touch the runs path"
    );

    let on = TempDir::new().unwrap();
    let log_on = analyze_patched(&on, 40, None, Some(true));
    let bills: Vec<&str> = log_on
        .lines()
        .filter(|l| l.contains("stage=shard_resolve "))
        .collect();
    assert_eq!(bills.len(), 1, "exactly one resolve bill: {bills:?}");
    let bill = bills[0];
    assert!(bill.contains("mode=runs"), "{bill}");
    for field in ["records=", "spill_runs=", "cap="] {
        assert!(bill.contains(field), "resolve bill lacks {field}: {bill}");
    }
    assert!(
        !log_on.contains("mode=maps_fallback"),
        "runs backend must not fall back on a healthy fs"
    );

    assert_eq!(
        graph_bytes(&off),
        graph_bytes(&on),
        "run-backed resolve must be store-identical to the RAM maps"
    );

    let runs_dir = on.path().join(".codeweb");
    let leftovers: Vec<String> = fs::read_dir(&runs_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".store.cwebruns."))
        .collect();
    assert!(
        leftovers.is_empty(),
        "transient run files survived the run: {leftovers:?}"
    );
}

/// R4 (5a-3 decision): the knob ships default-on. A run that never mentions
/// `shard_build` must flush the container, resolve from runs, and stay
/// store-identical to the explicit-false pure-RAM arm — and explicit false
/// must still switch both mechanisms off.
#[test]
fn shard_build_is_default_on_and_matches_the_pure_ram_arm() {
    let dflt = TempDir::new().unwrap();
    let log_dflt = analyze_patched(&dflt, 5, Some(2), None);
    assert!(
        log_dflt.contains("stage=shard_flush "),
        "untouched template flushes"
    );
    let bill = log_dflt
        .lines()
        .find(|l| l.contains("stage=shard_resolve "))
        .expect("untouched template resolves from runs");
    assert!(bill.contains("mode=runs"), "{bill}");
    assert!(!log_dflt.contains("WARN"), "warn-free:\n{log_dflt}");

    let off = TempDir::new().unwrap();
    let log_off = analyze_patched(&off, 5, Some(2), Some(false));
    assert!(!log_off.contains("stage=shard_flush "));
    assert!(!log_off.contains("stage=shard_resolve "));

    assert_eq!(graph_bytes(&dflt), graph_bytes(&off));
}

/// Disposition A (PR #219 review): the shard container has no production
/// consumer until 5b, so the default path must not leave the 69.7 MB file
/// resident — it is dropped after the store saves successfully, keeping the
/// clause-5 disk budget. The container write itself stays billed.
#[test]
fn should_drop_the_shard_container_after_a_successful_save() {
    let sharded = TempDir::new().unwrap();
    let log = analyze_patched(&sharded, 5, Some(2), None);
    assert!(
        log.contains("stage=shard_flush "),
        "the flush bill proves the container was written this run"
    );
    assert!(
        sharded
            .path()
            .join(".codeweb")
            .join("store.bincode")
            .exists(),
        "the store itself must still land"
    );
    assert!(
        !sharded
            .path()
            .join(".codeweb")
            .join("store.cwebshard")
            .exists(),
        "disposition A: no container survives a successful save"
    );
}

/// #220 注 2 Red: disposition A only captured a container written *this* run,
/// so a leftover from an older `CODEWEB_KEEP_SHARD=1` run (or a pre-#220
/// writer) survives every later run that never flushes — e.g. a
/// `shard_build = false` build. A successful save now sweeps the stale path
/// unconditionally (still honoring the debug switch) and stays silent.
#[test]
fn should_sweep_a_foreign_container_even_when_this_run_never_flushes() {
    let _guard = PARSE_LOG_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    std::env::remove_var("CODEWEB_RSS_LIMIT_MB");
    std::env::remove_var("CODEWEB_RSS_WARN_MB");
    std::env::remove_var("CODEWEB_KEEP_SHARD");

    prepare_patched_project(&tmp, 5, Some(2), Some(false));
    let leftover = tmp.path().join(".codeweb").join("store.cwebshard");
    fs::write(&leftover, b"leftover from a kept run").unwrap();

    let mut project = Project::open_exact(tmp.path()).unwrap();
    project.analyze().unwrap();
    drop(project);

    let log = fs::read_to_string(tmp.path().join(".codeweb").join("parse.log")).unwrap();
    assert!(
        !log.contains("stage=shard_flush "),
        "shard_build off: this run must not have flushed"
    );
    assert!(
        tmp.path().join(".codeweb").join("store.bincode").exists(),
        "the store landed, so the sweep window is open"
    );
    assert!(
        !leftover.exists(),
        "any successful save sweeps a stale container"
    );
    assert!(!log.contains("WARN"), "a completed sweep is warn-free:\n{log}");
}

/// #220 注 3 Red: the sweep is best-effort, but "best-effort" was silent —
/// a read-only `.codeweb` (here: the container path is a non-empty directory)
/// left no observable signal. Removal failures other than NotFound must WARN
/// while the committed store still stands.
#[test]
fn should_warn_when_a_stale_container_cannot_be_removed() {
    let _guard = PARSE_LOG_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    std::env::remove_var("CODEWEB_RSS_LIMIT_MB");
    std::env::remove_var("CODEWEB_RSS_WARN_MB");
    std::env::remove_var("CODEWEB_KEEP_SHARD");

    prepare_patched_project(&tmp, 5, Some(2), Some(false));
    let blocker = tmp.path().join(".codeweb").join("store.cwebshard");
    fs::create_dir_all(&blocker).unwrap();
    fs::write(blocker.join("blocker"), b"x").unwrap();

    let mut project = Project::open_exact(tmp.path()).unwrap();
    project
        .analyze()
        .expect("a stuck sweep must not fail a committed run");
    drop(project);

    let log = fs::read_to_string(tmp.path().join(".codeweb").join("parse.log")).unwrap();
    assert!(
        tmp.path().join(".codeweb").join("store.bincode").exists(),
        "the store itself is still committed"
    );
    assert!(
        log.contains("WARN") && log.contains("store.cwebshard"),
        "an unremovable container must leave a WARN naming it:\n{log}"
    );

    // Free the temp dir for recursive cleanup regardless of test outcome.
    let _ = fs::remove_dir_all(&blocker);
}
