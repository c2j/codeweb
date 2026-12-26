//! Runtime resource configuration (worker stack size, rayon global pool
//! bootstrap) and stage-level timing / RSS observability for `Project::analyze`.

use std::sync::Once;

/// Default stack size (MiB) for main and rayon worker threads.
///
/// `ogsql-parser` uses recursive descent and AST walkers that can recurse deeply
/// on large PL/pgSQL packages and nested subqueries; 16 MiB doubles the previous
/// 8 MiB CLI-only setting and also protects library / embedded callers.
pub const DEFAULT_WORKER_STACK_SIZE_MB: usize = 16;
pub const MIN_WORKER_STACK_SIZE_MB: usize = 4;
pub const MAX_WORKER_STACK_SIZE_MB: usize = 256;
pub const WORKER_STACK_ENV_VAR: &str = "CODEWEB_STACK_SIZE_MB";

pub const DEFAULT_RSS_WARN_THRESHOLD_MB: u64 = 2048;
pub const RSS_WARN_ENV_VAR: &str = "CODEWEB_RSS_WARN_MB";

static RAYON_POOL_INIT: Once = Once::new();

/// Resolve worker stack size in bytes from an optional explicit override (MiB)
/// and optional environment variable value, clamped to `[4, 256]` MiB.
pub fn resolve_worker_stack_size_bytes(override_mb: Option<usize>, env_val: Option<&str>) -> usize {
    let mb = override_mb
        .filter(|&v| v > 0)
        .or_else(|| {
            env_val
                .and_then(|s| s.trim().parse::<usize>().ok())
                .filter(|&v| v > 0)
        })
        .unwrap_or(DEFAULT_WORKER_STACK_SIZE_MB);
    let clamped = mb.clamp(MIN_WORKER_STACK_SIZE_MB, MAX_WORKER_STACK_SIZE_MB);
    clamped * 1024 * 1024
}

/// Resolve the active worker stack size from `CODEWEB_STACK_SIZE_MB` (or 16 MiB).
pub fn configured_worker_stack_size_bytes() -> usize {
    let env_val = std::env::var(WORKER_STACK_ENV_VAR).ok();
    resolve_worker_stack_size_bytes(None, env_val.as_deref())
}

/// Resolve the RSS warning threshold in bytes from `CODEWEB_RSS_WARN_MB` (or 2048 MiB).
pub fn resolve_rss_warn_threshold_bytes(env_val: Option<&str>) -> u64 {
    let mb = env_val
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_RSS_WARN_THRESHOLD_MB);
    mb.saturating_mul(1024 * 1024)
}

pub fn configured_rss_warn_threshold_bytes() -> u64 {
    let env_val = std::env::var(RSS_WARN_ENV_VAR).ok();
    resolve_rss_warn_threshold_bytes(env_val.as_deref())
}

/// Ensure rayon's global thread pool has been configured with at least the
/// configured worker stack size. `Once` guarantees the builder only runs once
/// per process; the CLI installs the pool from `main` before any analyze call,
/// so this path is a guard for library embedders that reach `Project::analyze`
/// directly. A second `build_global()` would return `Err` (rayon only allows
/// one global pool) and the error is intentionally discarded — the existing
/// pool, whatever its stack size, keeps serving scoped work.
pub fn ensure_rayon_pool_initialized() {
    RAYON_POOL_INIT.call_once(|| {
        let stack_size = configured_worker_stack_size_bytes();
        let _ = rayon::ThreadPoolBuilder::new()
            .stack_size(stack_size)
            .thread_name(|idx| format!("codeweb-worker-{idx}"))
            .build_global();
    });
}

/// Parse `VmRSS:` (in kB) from Linux `/proc/self/status` contents into bytes.
pub fn parse_proc_status_rss_bytes(content: &str) -> Option<u64> {
    for line in content.lines() {
        let Some(rest) = line.strip_prefix("VmRSS:") else {
            continue;
        };
        let kib = rest.split_whitespace().next()?.parse::<u64>().ok()?;
        return Some(kib.saturating_mul(1024));
    }
    None
}

/// Parse `ps -o rss= -p <pid>` output (in KiB) into bytes.
pub fn parse_ps_rss_kib_bytes(output: &str) -> Option<u64> {
    let kib = output.trim().parse::<u64>().ok()?;
    Some(kib.saturating_mul(1024))
}

/// Best-effort current process RSS in bytes without `unsafe` or extra crates.
pub fn current_rss_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        parse_proc_status_rss_bytes(&status)
    }
    #[cfg(target_os = "macos")]
    {
        let pid = std::process::id().to_string();
        let out = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &pid])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8(out.stdout).ok()?;
        parse_ps_rss_kib_bytes(&text)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

pub fn format_stage_metrics(stage: &str, elapsed_ms: u128, rss_bytes: Option<u64>) -> String {
    match rss_bytes {
        Some(bytes) => {
            let rss_mb = bytes as f64 / (1024.0 * 1024.0);
            format!("stage={stage} elapsed_ms={elapsed_ms} rss_mb={rss_mb:.1}")
        }
        None => format!("stage={stage} elapsed_ms={elapsed_ms} rss_mb=n/a"),
    }
}

pub fn rss_warning_message(
    stage: &str,
    rss_bytes: Option<u64>,
    threshold_bytes: u64,
) -> Option<String> {
    let bytes = rss_bytes?;
    if bytes < threshold_bytes {
        return None;
    }
    let rss_mb = bytes as f64 / (1024.0 * 1024.0);
    let threshold_mb = threshold_bytes as f64 / (1024.0 * 1024.0);
    Some(format!(
        "high memory usage at stage={stage}: rss_mb={rss_mb:.1} >= threshold_mb={threshold_mb:.0} \
         (hint: lower analysis.sql_chunk_size or split corpus; set {RSS_WARN_ENV_VAR} to adjust threshold)"
    ))
}

pub fn log_stage_metrics(stage: &str, elapsed_ms: u128, rss_warn_threshold: u64) {
    let rss = current_rss_bytes();
    crate::parse_log::info("analyze", &format_stage_metrics(stage, elapsed_ms, rss));
    if let Some(warn_msg) = rss_warning_message(stage, rss, rss_warn_threshold) {
        crate::parse_log::warn("memory", &warn_msg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_resolve_worker_stack_size_with_clamping_and_precedence() {
        let mib = 1024 * 1024;
        assert_eq!(
            resolve_worker_stack_size_bytes(None, None),
            DEFAULT_WORKER_STACK_SIZE_MB * mib
        );
        assert_eq!(resolve_worker_stack_size_bytes(None, Some("32")), 32 * mib);
        assert_eq!(
            resolve_worker_stack_size_bytes(Some(24), Some("32")),
            24 * mib,
            "explicit override takes precedence over env"
        );
        assert_eq!(
            resolve_worker_stack_size_bytes(None, Some("1")),
            MIN_WORKER_STACK_SIZE_MB * mib,
            "below-minimum value must clamp up"
        );
        assert_eq!(
            resolve_worker_stack_size_bytes(None, Some("1024")),
            MAX_WORKER_STACK_SIZE_MB * mib,
            "above-maximum value must clamp down"
        );
        assert_eq!(
            resolve_worker_stack_size_bytes(None, Some("not-a-number")),
            DEFAULT_WORKER_STACK_SIZE_MB * mib
        );
        assert_eq!(
            resolve_worker_stack_size_bytes(Some(0), Some("0")),
            DEFAULT_WORKER_STACK_SIZE_MB * mib
        );
    }

    #[test]
    fn should_parse_linux_proc_status_and_macos_ps_rss_outputs() {
        let proc_sample =
            "Name:\tcodeweb\nVmPeak:\t  512000 kB\nVmRSS:\t  131072 kB\nThreads:\t8\n";
        assert_eq!(
            parse_proc_status_rss_bytes(proc_sample),
            Some(131072 * 1024)
        );
        assert_eq!(parse_proc_status_rss_bytes("Name:\tcodeweb\n"), None);

        assert_eq!(parse_ps_rss_kib_bytes("   65536\n"), Some(65536 * 1024));
        assert_eq!(parse_ps_rss_kib_bytes(""), None);
    }

    #[test]
    fn should_format_stage_metrics_and_emit_rss_warning_only_above_threshold() {
        let mib = 1024 * 1024;
        assert_eq!(
            format_stage_metrics("scan", 42, Some(128 * mib)),
            "stage=scan elapsed_ms=42 rss_mb=128.0"
        );
        assert_eq!(
            format_stage_metrics("save", 7, None),
            "stage=save elapsed_ms=7 rss_mb=n/a"
        );

        assert!(rss_warning_message("parse_build", Some(512 * mib), 2048 * mib).is_none());
        let warn = rss_warning_message("parse_build", Some(2560 * mib), 2048 * mib)
            .expect("must warn when RSS >= threshold");
        assert!(warn.contains("stage=parse_build"));
        assert!(warn.contains("2560.0"));
        assert!(warn.contains("sql_chunk_size"));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn should_read_nonzero_current_rss_on_unix() {
        let rss = current_rss_bytes().expect("current_rss_bytes should succeed on Linux/macOS");
        assert!(rss > 0, "process RSS must be > 0 bytes");
    }
}
