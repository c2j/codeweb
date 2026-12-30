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

/// Hard-stop waterline env var (issue #202 clause 1): unlike `CODEWEB_RSS_WARN_MB`
/// this terminates the run gracefully instead of only logging.
pub const RSS_LIMIT_ENV_VAR: &str = "CODEWEB_RSS_LIMIT_MB";

/// Debug switch keeping the transient `store.cwebshard` container after a
/// successful save (disposition A, PR #219 review) for offline inspection.
pub const KEEP_SHARD_ENV_VAR: &str = "CODEWEB_KEEP_SHARD";

/// Ceiling of the derived default, i.e. `min(cap, physical / 4)` — the waterline
/// `W` from the design doc §11.2. Same numeric cap as the warn threshold today,
/// deliberately a separate constant because the semantics differ (stop vs log).
pub const RSS_LIMIT_CAP_MB: u64 = DEFAULT_RSS_WARN_THRESHOLD_MB;
/// Used when total physical memory cannot be detected at all.
pub const RSS_LIMIT_FALLBACK_MB: u64 = DEFAULT_RSS_WARN_THRESHOLD_MB;
/// Fraction denominator of the physical-memory-derived waterline (25%).
pub const RSS_LIMIT_PHYSICAL_DIVISOR: u64 = 4;

/// The single accept-rule for `CODEWEB_KEEP_SHARD` values: the off words
/// `0` / `false` / `off` / `no` (trimmed, case-insensitive — #220 注 1) and
/// empty drop the container; any other non-empty value keeps it.
pub fn parse_keep_shard_env(raw: &str) -> bool {
    let v = raw.trim();
    if v.is_empty() || v == "0" {
        return false;
    }
    !matches!(v.to_ascii_lowercase().as_str(), "false" | "off" | "no")
}

/// Whether a successful save should leave the shard container on disk.
pub fn keep_shard_container() -> bool {
    std::env::var(KEEP_SHARD_ENV_VAR)
        .map(|v| parse_keep_shard_env(&v))
        .unwrap_or(false)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RssLimitSource {
    /// `CODEWEB_RSS_LIMIT_MB` set by the user — honored verbatim, no percentage.
    ExplicitEnv(u64),
    /// Derived `min(cap, physical / 4)`.
    PhysicalFraction,
    /// Physical memory undetectable; fell back to the cap.
    DetectionFallback,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RssLimit {
    pub bytes: u64,
    pub source: RssLimitSource,
}

/// The single accept-rule for `CODEWEB_RSS_LIMIT_MB` values (PR #214 review
/// note 4): trim, parse as `u64`, demand `> 0`. Consumed by both
/// [`resolve_rss_limit_bytes`] and [`rss_limit_env_parse_warning`] so the two
/// sides can no longer drift.
pub fn parse_rss_limit_env_mb(raw: &str) -> Option<u64> {
    raw.trim().parse::<u64>().ok().filter(|&v| v > 0)
}

/// Pure resolution of the RSS waterline: explicit env (MiB, must be > 0) wins
/// verbatim; otherwise `min(RSS_LIMIT_CAP_MB, total / 4)` when physical memory
/// is known, capped with a 1 MiB floor; otherwise the fallback cap.
pub fn resolve_rss_limit_bytes(
    explicit_mb: Option<&str>,
    total_mem_bytes: Option<u64>,
) -> RssLimit {
    let mib = 1024u64 * 1024;
    if let Some(mb) = explicit_mb.and_then(parse_rss_limit_env_mb) {
        return RssLimit {
            bytes: mb.saturating_mul(mib),
            source: RssLimitSource::ExplicitEnv(mb),
        };
    }
    match total_mem_bytes {
        Some(total) => {
            let derived = (total / RSS_LIMIT_PHYSICAL_DIVISOR).clamp(mib, RSS_LIMIT_CAP_MB * mib);
            RssLimit {
                bytes: derived,
                source: RssLimitSource::PhysicalFraction,
            }
        }
        None => RssLimit {
            bytes: RSS_LIMIT_FALLBACK_MB * mib,
            source: RssLimitSource::DetectionFallback,
        },
    }
}

/// Resolve the active waterline from `CODEWEB_RSS_LIMIT_MB` and (when unset)
/// detected physical memory.
pub fn configured_rss_limit() -> RssLimit {
    let env_val = std::env::var(RSS_LIMIT_ENV_VAR).ok();
    if let Some(warn) = rss_limit_env_parse_warning(env_val.as_deref()) {
        crate::parse_log::warn("memory", &warn);
    }
    resolve_rss_limit_bytes(env_val.as_deref(), detect_total_memory_bytes())
}

/// One-time echo (PR #213 review note 5) when `CODEWEB_RSS_LIMIT_MB` is set to
/// something `resolve_rss_limit_bytes` will ignore: without it, a typo like
/// `2G` only surfaces at termination, where the user believes their own number
/// was in force. Unset / empty stays silent; usable values never warn.
pub fn rss_limit_env_parse_warning(raw: Option<&str>) -> Option<String> {
    let raw = raw.filter(|s| !s.trim().is_empty())?;
    let usable = parse_rss_limit_env_mb(raw).is_some();
    if usable {
        return None;
    }
    Some(format!(
        "{RSS_LIMIT_ENV_VAR}=\"{raw}\" is not a positive integer MB value; ignoring it — \
         the waterline falls back to the derived default \
         (min({RSS_LIMIT_CAP_MB} MB, physical / 4))"
    ))
}

/// Parse `MemTotal:` (in kB) from Linux `/proc/meminfo` contents into bytes.
pub fn parse_meminfo_total_bytes(content: &str) -> Option<u64> {
    for line in content.lines() {
        let Some(rest) = line.strip_prefix("MemTotal:") else {
            continue;
        };
        let kib = rest.split_whitespace().next()?.parse::<u64>().ok()?;
        return Some(kib.saturating_mul(1024));
    }
    None
}

/// Parse `sysctl -n hw.memsize` output (raw bytes) into bytes.
pub fn parse_hw_memsize_bytes(output: &str) -> Option<u64> {
    output.trim().parse::<u64>().ok()
}

/// Best-effort total physical memory in bytes without `unsafe` or extra crates
/// (same style as [`current_rss_bytes`]).
pub fn detect_total_memory_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
        parse_meminfo_total_bytes(&meminfo)
    }
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("sysctl")
            .args(["-n", "hw.memsize"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8(out.stdout).ok()?;
        parse_hw_memsize_bytes(&text)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// The actionable advice block of a waterline termination (clause 1 of #202).
pub fn rss_limit_advice(limit: &RssLimit) -> String {
    let mut msg = String::from(
        "hint: narrow the analysis scope (-d dirs), lower `analysis.sql_chunk_size`, \
         or split the corpus and build in batches; raise the waterline explicitly \
         with CODEWEB_RSS_LIMIT_MB=<MB>",
    );
    if limit.source == RssLimitSource::DetectionFallback {
        msg.push_str(&format!(
            " (physical memory could not be detected; default fell back to {RSS_LIMIT_FALLBACK_MB} MB)"
        ));
    }
    msg
}

/// Terminate the run when the process RSS crossed the waterline. Returns a
/// regular `Err` (CLI maps it to exit code 1 + `error:` line) — never a panic,
/// so dropped guards still flush logs and temp files clean up via `Drop`.
pub fn check_rss_limit(stage: &str, limit: &RssLimit) -> crate::error::Result<()> {
    let mib = 1024u64 * 1024;
    match current_rss_bytes() {
        Some(rss) if rss >= limit.bytes => Err(crate::error::CodeWebError::RssLimitExceeded {
            stage: stage.to_string(),
            rss_mb: rss / mib,
            limit_mb: limit.bytes / mib,
            advice: rss_limit_advice(limit),
        }),
        _ => Ok(()),
    }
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

/// Parse `tasklist /FI "PID eq <pid>" /FO CSV /NH` output into bytes.
///
/// The working-set column is the last CSV field, e.g. `"3,064 K"`; locale
/// separators are dropped and the remainder is KiB. A run that matched no
/// process prints localized INFO prose instead of a quoted five-column row —
/// that, and anything without a quoted row, means "unavailable" (same
/// best-effort contract as the macOS `ps` branch).
pub fn parse_tasklist_working_set_bytes(output: &str) -> Option<u64> {
    let row = output
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with('"') && line.ends_with('"'))?;
    let working_set = row.rsplit("\",\"").next()?;
    let kib: String = working_set.chars().filter(char::is_ascii_digit).collect();
    if kib.is_empty() {
        return None;
    }
    kib.parse::<u64>().ok().map(|v| v.saturating_mul(1024))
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
    #[cfg(windows)]
    {
        let pid = std::process::id().to_string();
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        // tasklist writes the console OEM codepage; the quoted CSV row keeps
        // the working-set digits intact even where surrounding text decodes
        // lossily, and a bogus match would only shift a best-effort waterline.
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        parse_tasklist_working_set_bytes(&text)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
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

/// INFO-only bill line for Phase 6 sub-stages (issue #202 4c-3a): the ledger
/// must not add warn-threshold side effects on top of the aggregate `save`
/// line, so these boundaries report RSS without re-checking the threshold.
pub fn log_substage_metrics(stage: &str, elapsed_ms: u128) {
    let rss = current_rss_bytes();
    crate::parse_log::info("analyze", &format_stage_metrics(stage, elapsed_ms, rss));
}

/// Provisional default for `analysis.build_shard_files` (issue #202 §11.4-1).
/// 5a-1 only plans over it; 5a-2 gives it a flush window and 5e re-tunes it
/// against the measured per-shard residency slope — do not treat it as a
/// settled constant.
pub const DEFAULT_BUILD_SHARD_FILES: usize = 2000;

/// The build window config-first posture: explicit value wins, `0` clamps to
/// `1` exactly like `sql_chunk_size.max(1)` at use sites.
pub fn resolve_build_shard_window(configured: Option<usize>) -> usize {
    configured.unwrap_or(DEFAULT_BUILD_SHARD_FILES).max(1)
}

/// 5a-1 (issue #202 §11.7): the deterministic shard grouping for one run's file
/// lists. `done_at_end[i]` is the cumulative processed-file count that closes
/// shard `i`; ranges are contiguous over run order, the last shard may be
/// partial, and an empty run plans zero shards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShardPlan {
    pub window: usize,
    pub total_files: usize,
    pub done_at_end: Vec<usize>,
}

impl ShardPlan {
    pub fn shard_count(&self) -> usize {
        self.done_at_end.len()
    }
}

pub fn plan_build_shards(total_files: usize, window: usize) -> ShardPlan {
    let window = window.max(1);
    let done_at_end = (1..=total_files.div_ceil(window))
        .map(|i| (i * window).min(total_files))
        .collect();
    ShardPlan {
        window,
        total_files,
        done_at_end,
    }
}

/// INFO bill for the shard-plan header (issue #202 5a-1): the run's grouping,
/// disclosed before the first file parses. Deterministic (derived from the
/// sorted run lists + window alone), so twin equivalence paths can diff the
/// plan lines byte-for-byte.
pub fn log_shard_plan(plan: &ShardPlan) {
    crate::parse_log::info(
        "analyze",
        &format!(
            "stage=shard_plan shards={} window={} files={}",
            plan.shard_count(),
            plan.window,
            plan.total_files
        ),
    );
}

/// Per-shard residency bill (5a-1), INFO-only with the same no-warn side-effect
/// posture as the 4c-3a substage bills. `done_files` is the shard's planned
/// cumulative end; nodes/edges are the graph skeleton at the sampling boundary.
pub fn log_shard_residency(shard: usize, done_files: usize, nodes: usize, edges: usize) {
    let rss = current_rss_bytes().map(|b| format!("{:.1}", b as f64 / (1024.0 * 1024.0)));
    crate::parse_log::info(
        "analyze",
        &format!(
            "stage=shard_residency shard={shard} done_files={done_files} nodes={nodes} edges={edges} rss_mb={}",
            rss.unwrap_or_else(|| "n/a".to_string())
        ),
    );
}

/// 5a-2: bill one shard container write per sharded build. Same INFO-only
/// posture as the residency bills; the container itself lands in
/// `graph::shard`.
pub fn log_shard_flush(path: &std::path::Path, meta: &crate::graph::shard::ShardContainerMeta) {
    crate::parse_log::info(
        "analyze",
        &format!(
            "stage=shard_flush path={} blocks={} nodes={} edges={} syms={} bytes={}",
            path.display(),
            meta.blocks,
            meta.node_total,
            meta.edge_total,
            meta.sym_total,
            meta.bytes
        ),
    );
}

/// Cursor watching the per-type chunk loops: after each chunk advances the
/// processed count, bill every shard whose window ended at or before it —
/// exactly once, ascending. Telemetry only; nothing feeds back into the build.
#[derive(Debug)]
pub struct ShardReporter {
    plan: ShardPlan,
    processed: usize,
    next: usize,
    /// Cumulative node-count snapshot at each settled shard (5a-2 flush
    /// boundaries; same chunk-boundary sampling as the residency bill).
    node_bases: Vec<usize>,
}

impl ShardReporter {
    pub fn new(plan: ShardPlan) -> Self {
        log_shard_plan(&plan);
        Self {
            plan,
            processed: 0,
            next: 0,
            node_bases: Vec::new(),
        }
    }

    /// Cumulative node ends recorded at each settled shard, in shard order.
    /// 5a-2 uses these as the flush boundary table for the shard container.
    pub fn node_bases(&self) -> &[usize] {
        &self.node_bases
    }

    pub fn note_files(&mut self, files: usize, nodes: usize, edges: usize) {
        self.processed += files;
        while self.next < self.plan.done_at_end.len()
            && self.processed >= self.plan.done_at_end[self.next]
        {
            log_shard_residency(self.next, self.plan.done_at_end[self.next], nodes, edges);
            self.node_bases.push(nodes);
            self.next += 1;
        }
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
    fn should_parse_tasklist_working_set_csv_output() {
        // `tasklist /FI "PID eq 4242" /FO CSV /NH` row: the working-set column
        // is last and carries a locale thousands separator (`"3,064 K"`).
        let row = "\"codeweb.exe\",\"4242\",\"Console\",\"1\",\"3,064 K\"\r\n";
        assert_eq!(
            parse_tasklist_working_set_bytes(row),
            Some(3064 * 1024),
            "must read the working-set column as KiB"
        );
        // A non-matching pid prints a localized INFO line instead of CSV rows.
        assert_eq!(
            parse_tasklist_working_set_bytes(
                "INFO: No running tasks match the specified criteria.\r\n"
            ),
            None
        );
        assert_eq!(parse_tasklist_working_set_bytes(""), None);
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

    /// PR #214 review note 4: the accept-rule ("positive integer MB after
    /// trimming") had two copies — one in `resolve_rss_limit_bytes`, one in
    /// `rss_limit_env_parse_warning`. Pin the extracted shared rule on the same
    /// matrix both callers were locked to, so the next divergence fails here.
    #[test]
    fn should_accept_only_positive_integer_mb_in_the_shared_env_rule() {
        assert_eq!(parse_rss_limit_env_mb("1024"), Some(1024));
        assert_eq!(parse_rss_limit_env_mb(" 42 "), Some(42));
        assert_eq!(parse_rss_limit_env_mb("0"), None);
        assert_eq!(parse_rss_limit_env_mb("-5"), None);
        assert_eq!(parse_rss_limit_env_mb("2G"), None);
        assert_eq!(parse_rss_limit_env_mb("not-a-number"), None);
        assert_eq!(parse_rss_limit_env_mb(""), None);
    }

    #[test]
    fn should_warn_when_explicit_rss_limit_value_is_unusable() {
        // unset / empty: silent (the derived default is what the user asked for)
        assert_eq!(rss_limit_env_parse_warning(None), None);
        assert_eq!(rss_limit_env_parse_warning(Some("")), None);
        // usable values never warn, including the ones resolve() clamps
        assert_eq!(rss_limit_env_parse_warning(Some("1024")), None);
        assert_eq!(rss_limit_env_parse_warning(Some(" 42 ")), None);
        // unusable values must echo the var name and the offending text
        for bad in ["2G", "0", "-5", "not-a-number"] {
            let warn = rss_limit_env_parse_warning(Some(bad))
                .unwrap_or_else(|| panic!("\"{bad}\" must produce a warning"));
            assert!(
                warn.contains(bad) && warn.contains(RSS_LIMIT_ENV_VAR),
                "warning must name the var and the value: {warn}"
            );
        }
    }

    #[test]
    fn should_resolve_rss_limit_with_env_precedence_and_physical_fraction_default() {
        let mib = 1024 * 1024;
        // explicit env wins verbatim — no percentage of physical memory on top
        let l = resolve_rss_limit_bytes(Some("6000"), Some(16 * 1024 * mib));
        assert_eq!(l.bytes, 6000 * mib);
        assert_eq!(l.source, RssLimitSource::ExplicitEnv(6000));
        // default on a big box: capped at the waterline cap
        let l = resolve_rss_limit_bytes(None, Some(16 * 1024 * mib));
        assert_eq!(l.bytes, RSS_LIMIT_CAP_MB * mib);
        assert_eq!(l.source, RssLimitSource::PhysicalFraction);
        // default on a small box: physical / 4 wins under the cap
        let l = resolve_rss_limit_bytes(None, Some(4 * 1024 * mib));
        assert_eq!(l.bytes, 1024 * mib);
        // undetectable physical memory: capped fallback, disclosed via source
        let l = resolve_rss_limit_bytes(None, None);
        assert_eq!(l.bytes, RSS_LIMIT_FALLBACK_MB * mib);
        assert_eq!(l.source, RssLimitSource::DetectionFallback);
        // garbage / zero env values are ignored, not treated as a limit of 0
        let l = resolve_rss_limit_bytes(Some("not-a-number"), Some(8 * 1024 * mib));
        assert_eq!(l.bytes, RSS_LIMIT_CAP_MB * mib);
        let l = resolve_rss_limit_bytes(Some("0"), Some(8 * 1024 * mib));
        assert_eq!(l.bytes, RSS_LIMIT_CAP_MB * mib);
    }

    #[test]
    fn should_parse_total_memory_from_memtotal_and_hw_memsize() {
        assert_eq!(
            parse_meminfo_total_bytes("MemTotal:       16343104 kB\nMemFree:    1 kB\n"),
            Some(16343104 * 1024)
        );
        assert_eq!(parse_meminfo_total_bytes("MemFree: 1 kB\n"), None);
        assert_eq!(parse_meminfo_total_bytes("MemTotal:\n"), None);
        assert_eq!(parse_hw_memsize_bytes("17179869184\n"), Some(17179869184));
        assert_eq!(parse_hw_memsize_bytes("garbage"), None);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn should_detect_total_memory_on_unix() {
        let total = detect_total_memory_bytes().expect("MemTotal / hw.memsize must be readable");
        assert!(
            total >= 256 * 1024 * 1024,
            "detected physical memory {total} bytes is implausibly small"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn should_check_rss_limit_report_exceedance_with_actionable_advice() {
        let generous = resolve_rss_limit_bytes(Some("1000000"), None);
        assert!(
            check_rss_limit("scan", &generous).is_ok(),
            "a test process never reaches 1 TB of RSS"
        );
        let tiny = resolve_rss_limit_bytes(Some("1"), None);
        let err = check_rss_limit("parse_build", &tiny)
            .expect_err("any real RSS exceeds 1 MiB, so this must terminate");
        let msg = err.to_string();
        assert!(
            msg.contains("parse_build"),
            "message must name the stage: {msg}"
        );
        assert!(
            msg.contains("sql_chunk_size") && msg.contains("CODEWEB_RSS_LIMIT_MB"),
            "advice must name the chunk knob and the override: {msg}"
        );
        // the undetectable-physical-memory fallback must disclose itself
        let fallback = resolve_rss_limit_bytes(None, None);
        let advice = rss_limit_advice(&fallback);
        assert!(
            advice.contains("physical memory")
                || fallback.source == RssLimitSource::DetectionFallback,
            "fallback source must be reportable"
        );
    }

    /// 5a-1 Red (issue #202 §11.4/§11.7): the shard plan is a pure function over
    /// (total files, window). Shards cover contiguous run ranges; the last one may
    /// be partial; a zero window clamps to 1 like `sql_chunk_size` does at use.
    #[test]
    fn should_plan_contiguous_shards_over_run_file_totals() {
        let plan = plan_build_shards(5, 2);
        assert_eq!(
            plan.done_at_end,
            vec![2, 4, 5],
            "5 files / window 2 → 2+2+1"
        );
        assert_eq!(plan.shard_count(), 3);
        assert_eq!(plan.total_files, 5);
        assert_eq!(plan.window, 2);

        assert_eq!(plan_build_shards(10, 10).done_at_end, vec![10]);
        assert_eq!(plan_build_shards(11, 10).done_at_end, vec![10, 11]);
        assert_eq!(plan_build_shards(5, 10).done_at_end, vec![5]);
        assert!(
            plan_build_shards(0, 3).done_at_end.is_empty(),
            "an empty run has no shards to report"
        );
        assert_eq!(
            plan_build_shards(3, 0).done_at_end,
            vec![1, 2, 3],
            "window 0 must clamp to 1, never divide by zero"
        );
    }

    /// 5a-1: the effective window is config-first with a disclosed default, and a
    /// configured 0 still clamps to 1 (same posture as `sql_chunk_size.max(1)`).
    #[test]
    fn should_resolve_build_shard_window_from_config_or_default() {
        assert_eq!(resolve_build_shard_window(None), DEFAULT_BUILD_SHARD_FILES);
        assert_eq!(resolve_build_shard_window(Some(7)), 7);
        assert_eq!(resolve_build_shard_window(Some(0)), 1);
        assert!(
            DEFAULT_BUILD_SHARD_FILES >= 1,
            "the default window must never be empty"
        );
    }

    #[test]
    fn should_capture_node_bases_as_shards_settle() {
        let mut reporter = ShardReporter::new(plan_build_shards(5, 2));
        reporter.note_files(2, 3, 9);
        reporter.note_files(2, 7, 15);
        reporter.note_files(1, 8, 17);
        assert_eq!(
            reporter.node_bases(),
            &[3, 7, 8],
            "one cumulative node end per settled shard, in settle order"
        );
    }
}

#[cfg(test)]
mod keep_shard_tests {
    use super::parse_keep_shard_env;

    #[test]
    fn should_keep_the_shard_container_only_when_the_debug_switch_is_on() {
        assert!(!parse_keep_shard_env(""), "empty is not a request to keep");
        assert!(!parse_keep_shard_env("0"), "0 is the documented off value");
        assert!(parse_keep_shard_env("1"), "1 keeps the container");
        assert!(
            parse_keep_shard_env("yes"),
            "any other non-empty value keeps"
        );
    }

    /// #220 注 1 Red: `false`/`off`/`no` read as "switch off" to every human —
    /// treating them as "keep" contradicts the operator's intent. Case and
    /// surrounding blanks are tolerated on the way in.
    #[test]
    fn should_treat_intuitive_off_words_as_off_for_keep_shard() {
        for off in [
            "false", "False", "FALSE", "off", "OFF", "no", "No", " false ",
        ] {
            assert!(
                !parse_keep_shard_env(off),
                "{off:?} must read as off, not as a keep request"
            );
        }
        for on in ["1", "yes", "true", "keep", "2"] {
            assert!(parse_keep_shard_env(on), "{on:?} still keeps");
        }
    }
}
