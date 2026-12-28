//! Issue #202 clause 1 (4a): `CODEWEB_RSS_LIMIT_MB` must turn the old silent
//! OOM death into a graceful, informative termination — non-zero exit, advice
//! text, and the on-disk `.codeweb/` left exactly as the last good save.
//!
//! Design doc §9.1: after a limit-induced stop there must be no `.tmp` debris,
//! the store must not be truncated, and a later `codeweb stats` must still load
//! it (pinned inside `should_terminate_with_advice_on_rss_limit_and_leave_store_intact_when_rss_limit_terminates`
//! below — the two design-doc Red names landed as this one compound test).
//!
//! Serve-side manual acceptance (CI skips `test_serve_*` by convention, so the
//! `serve_load` probe has no automated guard — re-run this by hand whenever the
//! probe moves): `CODEWEB_RSS_LIMIT_MB=1 codeweb serve -p <built project>
//! --addr 127.0.0.1:<port>` must exit non-zero with `stage=serve_load` advice
//! and must never bind the port.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use tempfile::TempDir;

fn codeweb_bin() -> PathBuf {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target");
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

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

fn write_corpus(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    for i in 0..3 {
        std::fs::write(
            dir.join(format!("p{i}.sql")),
            format!("CREATE OR REPLACE PROCEDURE pr{i} AS BEGIN NULL; END;\n/;\n"),
        )
        .unwrap();
    }
}

fn run_cwd(dir: &Path, args: &[&str], limit_mb: Option<&str>) -> Output {
    let mut cmd = Command::new(codeweb_bin());
    cmd.current_dir(dir).args(args);
    match limit_mb {
        Some(mb) => cmd.env("CODEWEB_RSS_LIMIT_MB", mb),
        None => cmd.env_remove("CODEWEB_RSS_LIMIT_MB"),
    };
    cmd.output().expect("failed to run codeweb")
}

/// Full init succeeds with a generous limit; a re-run with a 1 MiB limit must
/// terminate with advice (never exit 0), and the previously saved store must
/// survive byte-identical with no `.tmp` debris (design §9.1).
#[test]
fn should_terminate_with_advice_on_rss_limit_and_leave_store_intact_when_rss_limit_terminates() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("proj");
    write_corpus(&root);
    let root_arg = root.to_str().unwrap().to_string();

    let init = run_cwd(
        &root,
        &["init", "proj", "--root", &root_arg, "--force"],
        Some("1000000"),
    );
    assert!(
        init.status.success(),
        "baseline init failed: {}",
        stderr_of(&init)
    );
    let store_dir = root.join(".codeweb");
    let store_before = std::fs::read(store_dir.join("store.bincode")).unwrap();

    // touch a file so analyze does real work instead of reporting "up to date"
    std::fs::write(
        root.join("p0.sql"),
        "-- touched\nCREATE OR REPLACE PROCEDURE pr0 AS BEGIN NULL; END;\n/;\n",
    )
    .unwrap();

    let killed = run_cwd(&root, &["analyze", "-p", &root_arg], Some("1"));
    assert!(
        !killed.status.success(),
        "analyze under a 1 MiB limit must terminate non-zero, got success\nstderr: {}",
        stderr_of(&killed)
    );
    let err = stderr_of(&killed);
    assert!(
        err.contains("stage=scan"),
        "scan must be the checkpoint that terminates first, otherwise the \
         store-intact-after-stop guarantee rests on later checkpoints only:\n{err}"
    );
    assert!(
        err.contains("CODEWEB_RSS_LIMIT_MB"),
        "advice must name the override:\n{err}"
    );
    assert!(
        err.contains("sql_chunk_size"),
        "advice must name the chunk knob:\n{err}"
    );

    let leftovers: Vec<_> = std::fs::read_dir(&store_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".tmp"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "limit termination left .tmp debris: {leftovers:?}"
    );
    assert_eq!(
        std::fs::read(store_dir.join("store.bincode")).unwrap(),
        store_before,
        "store.bincode must be byte-identical after a pre-save limit stop"
    );

    let stats = run_cwd(&root, &["stats", "-p", &root_arg], Some("1000000"));
    assert!(
        stats.status.success(),
        "store must still load afterwards: {}",
        stderr_of(&stats)
    );
}

/// A mistyped `CODEWEB_RSS_LIMIT_MB` must not be swallowed silently: the run
/// proceeds on the derived default, but parse.log carries one WARN line naming
/// the var and the offending value (PR #213 review note 5).
#[test]
fn should_echo_unusable_rss_limit_env_value_in_parse_log() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("proj");
    write_corpus(&root);
    let root_arg = root.to_str().unwrap().to_string();

    let init = run_cwd(
        &root,
        &["init", "proj", "--root", &root_arg, "--force"],
        Some("2G"),
    );
    assert!(
        init.status.success(),
        "an unusable limit value must fall back, not fail: {}",
        stderr_of(&init)
    );
    let log = std::fs::read_to_string(root.join(".codeweb").join("parse.log"))
        .expect("parse.log should exist");
    let warned = log
        .lines()
        .filter(|l| l.starts_with("[WARN]") && l.contains("CODEWEB_RSS_LIMIT_MB=\"2G\""))
        .count();
    assert_eq!(
        warned, 1,
        "parse.log must echo the unusable override exactly once, got:\n{log}"
    );
}

/// `mcp` must apply the same waterline after loading the store: over the limit
/// it exits non-zero with advice instead of serving until the kernel kills it.
#[cfg(feature = "mcp")]
#[test]
fn should_terminate_mcp_with_advice_on_rss_limit() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("proj");
    write_corpus(&root);
    let root_arg = root.to_str().unwrap().to_string();

    let init = run_cwd(
        &root,
        &["init", "proj", "--root", &root_arg, "--force"],
        Some("1000000"),
    );
    assert!(
        init.status.success(),
        "baseline init failed: {}",
        stderr_of(&init)
    );

    // stdin closed immediately; the load-time probe must fire before serving
    let child = Command::new(codeweb_bin())
        .current_dir(&root)
        .args(["mcp", "-p", &root_arg])
        .env("CODEWEB_RSS_LIMIT_MB", "1")
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn codeweb mcp");
    let out = child.wait_with_output().unwrap();
    assert!(
        !out.status.success(),
        "mcp under a 1 MiB limit must exit non-zero, got {}",
        out.status
    );
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        err.contains("stage=mcp_load"),
        "termination must come from the mcp load-time probe:\n{err}"
    );
    assert!(
        err.contains("CODEWEB_RSS_LIMIT_MB"),
        "mcp advice must name the override:\n{err}"
    );
}
