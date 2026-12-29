pub mod config;
pub mod runtime;

pub use runtime::{configured_worker_stack_size_bytes, ensure_rayon_pool_initialized};

use crate::error::{CodeWebError, Result};
use crate::graph::builder::{GraphBuildContext, GraphBuilder};
use crate::graph::store::GraphStore;
use crate::graph::store_serving::ServingStore;
use crate::parser;
use crate::parser::fingerprint::{compute_changes, FileChangeSet, FileRecord, FileType};
use config::ProjectConfig;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const CODEWEB_TOML: &str = "codeweb.toml";

pub struct Project {
    root: PathBuf,
    config: ProjectConfig,
    store: Option<GraphStore>,
}

#[derive(Debug)]
pub struct AnalyzeReport {
    pub files_scanned: usize,
    pub files_unchanged: usize,
    pub files_changed: usize,
    pub files_added: usize,
    pub files_deleted: usize,
    pub nodes: usize,
    pub edges: usize,
    pub is_full_build: bool,
    pub is_up_to_date: bool,
    pub elapsed_ms: u64,
}

impl Project {
    pub fn find(dir: &Path) -> Result<Self> {
        let mut current = if dir.is_absolute() {
            dir.to_path_buf()
        } else {
            std::env::current_dir().unwrap_or_default().join(dir)
        };

        loop {
            let toml_path = current.join(CODEWEB_TOML);
            if toml_path.exists() {
                return Self::load_from(&toml_path);
            }
            match current.parent() {
                Some(parent) => current = parent.to_path_buf(),
                None => break,
            }
        }

        Err(CodeWebError::ProjectNotFound {
            search_from: dir.to_path_buf(),
        })
    }

    /// 仅检查指定目录本身是否有 `codeweb.toml` 并加载（不向上查找）。
    /// 供嵌入方显式指定项目根时使用（docs/embeded-codeweb.md §3.2.2）。
    pub fn open_exact(project_root: &Path) -> Result<Self> {
        let toml_path = project_root.join(CODEWEB_TOML);
        if toml_path.is_file() {
            return Self::load_from(&toml_path);
        }
        Err(CodeWebError::ProjectNotFound {
            search_from: project_root.to_path_buf(),
        })
    }

    pub fn init(source_dirs: &[PathBuf], name: &str) -> Result<Self> {
        let cwd = std::env::current_dir().unwrap_or_default();
        Self::init_at(&cwd, source_dirs, name)
    }

    /// Initialize a project rooted at `root` instead of the process cwd.
    ///
    /// Writes `codeweb.toml` and `.codeweb/` under `root` and stores relative
    /// analysis paths relative to `root`. Callers that must not write outside a
    /// permitted directory (e.g. the MCP server) pass that directory as `root`.
    pub fn init_at(root: &Path, source_dirs: &[PathBuf], name: &str) -> Result<Self> {
        std::fs::create_dir_all(root).map_err(|e| CodeWebError::FileRead {
            path: root.to_path_buf(),
            source: e,
        })?;

        let toml_path = root.join(CODEWEB_TOML);
        if toml_path.exists() {
            return Err(CodeWebError::ProjectAlreadyExists { path: toml_path });
        }

        let paths: Vec<String> = if source_dirs.is_empty() {
            vec![".".to_string()]
        } else {
            source_dirs
                .iter()
                .map(|d| {
                    if d.is_absolute() {
                        d.to_string_lossy().to_string()
                    } else {
                        let relative = pathdiff::diff_paths(d, root).unwrap_or_else(|| d.clone());
                        relative.to_string_lossy().to_string()
                    }
                })
                .collect()
        };

        let content = ProjectConfig::template_with_paths(name, &paths);
        std::fs::write(&toml_path, &content).map_err(|e| CodeWebError::FileRead {
            path: toml_path.clone(),
            source: e,
        })?;

        let codeweb_dir = root.join(".codeweb");
        std::fs::create_dir_all(&codeweb_dir).map_err(|e| CodeWebError::FileRead {
            path: codeweb_dir,
            source: e,
        })?;

        Self::load_from(&toml_path)
    }

    fn load_from(toml_path: &Path) -> Result<Self> {
        let root = toml_path.parent().unwrap_or(Path::new(".")).to_path_buf();
        let content = std::fs::read_to_string(toml_path).map_err(|e| CodeWebError::FileRead {
            path: toml_path.to_path_buf(),
            source: e,
        })?;
        let config = ProjectConfig::load(&content).map_err(|e| CodeWebError::ConfigError {
            message: e.to_string(),
        })?;

        Ok(Project {
            root,
            config,
            store: None,
        })
    }

    pub fn analyze(&mut self) -> Result<AnalyzeReport> {
        let start = std::time::Instant::now();
        ensure_rayon_pool_initialized();
        let rss_warn_threshold = runtime::configured_rss_warn_threshold_bytes();

        let codeweb_dir = self.root.join(".codeweb");
        crate::parse_log::init(&codeweb_dir);
        struct ParseLogFlushGuard;
        impl Drop for ParseLogFlushGuard {
            fn drop(&mut self) {
                crate::parse_log::flush();
            }
        }
        let _log_flush_guard = ParseLogFlushGuard;

        // Resolved after `parse_log::init` so an unusable override echoes into
        // parse.log (PR #213 review note 5); first use is the post-scan checkpoint.
        let rss_limit = runtime::configured_rss_limit();

        let input_paths: Vec<PathBuf> = if self.config.analysis.paths.is_empty() {
            vec![self.root.clone()]
        } else {
            self.config
                .analysis
                .paths
                .iter()
                .map(|p| self.root.join(p))
                .collect()
        };

        // Phase 1: Scan files
        let scan_start = std::time::Instant::now();
        let pb = indicatif::ProgressBar::new_spinner();
        pb.set_style(
            indicatif::ProgressStyle::default_spinner()
                .template("{spinner} {msg}")
                .unwrap(),
        );
        pb.set_message("Scanning files...");
        let current_files = scan_with_fingerprints(&input_paths, &self.config.analysis.exclude);
        let files_scanned = current_files.len();
        pb.finish_with_message(format!("Scanned {} files", files_scanned));

        // Phase 2: Diff against manifest (sidecar file, no full store load)
        let existing_manifest: HashMap<PathBuf, FileRecord> = self.load_manifest_only();

        let changes = compute_changes(&current_files, &existing_manifest);
        runtime::log_stage_metrics("scan", scan_start.elapsed().as_millis(), rss_warn_threshold);
        runtime::check_rss_limit("scan", &rss_limit)?;

        let is_up_to_date = changes.is_empty() && self.store_is_current();

        if is_up_to_date && !existing_manifest.is_empty() {
            return Ok(AnalyzeReport {
                files_scanned,
                files_unchanged: changes.unchanged.len(),
                files_changed: 0,
                files_added: 0,
                files_deleted: 0,
                nodes: self
                    .store
                    .as_ref()
                    .map(|s| s.graph().node_count())
                    .unwrap_or(0),
                edges: self
                    .store
                    .as_ref()
                    .map(|s| s.graph().edge_count())
                    .unwrap_or(0),
                is_full_build: false,
                is_up_to_date: true,
                elapsed_ms: start.elapsed().as_millis() as u64,
            });
        }

        // Split scanned files by type (no re-scanning — reuse Phase 1 results)
        let mut all_sql_paths: Vec<PathBuf> = Vec::new();
        let mut all_java_paths: Vec<PathBuf> = Vec::new();
        let mut all_xml_paths: Vec<PathBuf> = Vec::new();
        #[cfg(feature = "jsp")]
        let mut all_jsp_paths: Vec<PathBuf> = Vec::new();
        for (path, file_type) in &current_files {
            match file_type {
                FileType::Sql => all_sql_paths.push(path.clone()),
                FileType::Java => all_java_paths.push(path.clone()),
                FileType::Xml => all_xml_paths.push(path.clone()),
                #[cfg(feature = "jsp")]
                FileType::Jsp => all_jsp_paths.push(path.clone()),
            }
        }

        // Chunk order decides node creation order, so it decides graph indices
        // and therefore exported NDJSON. `scan_directory` yields WalkDir order,
        // which is filesystem readdir order and not guaranteed stable, so sort
        // every list so the same source set always produces the same graph
        // (issue #175).
        all_sql_paths.sort();
        all_java_paths.sort();
        all_xml_paths.sort();
        #[cfg(feature = "jsp")]
        all_jsp_paths.sort();

        let mut incremental_fallback = should_use_incremental_build(
            &existing_manifest,
            self.store_is_current(),
            &changes,
            &current_files,
        );
        let existing_store = if incremental_fallback.is_none() {
            match self.take_or_load_store() {
                Some(store) => Some(store),
                None => {
                    incremental_fallback = Some("failed to load existing store");
                    None
                }
            }
        } else {
            None
        };

        struct IncrementalCarry {
            manifest: HashMap<PathBuf, FileRecord>,
            preserved_indexes: crate::graph::store::PreservedSqlIndexes,
            stashed_edges: Vec<crate::graph::store::StashedBoundaryEdge>,
            reindexed_files: std::collections::HashSet<PathBuf>,
        }

        let is_full_build = existing_store.is_none();
        let (mut ctx, incremental_carry): (GraphBuildContext, Option<IncrementalCarry>) =
            if let Some(prev_store) = existing_store {
                use crate::parser::fingerprint::canonical_key;
                use std::collections::HashSet;

                let mut evict_paths: HashSet<PathBuf> = HashSet::new();
                for p in changes.modified.iter().chain(changes.deleted.iter()) {
                    evict_paths.insert(p.clone());
                }
                let snapshot = prev_store.prepare_incremental_update(&evict_paths);

                let deleted_canon: HashSet<PathBuf> =
                    changes.deleted.iter().map(|p| canonical_key(p)).collect();
                let mut reparse_exact: HashSet<PathBuf> = HashSet::new();
                let mut reparse_canon: HashSet<PathBuf> = HashSet::new();
                for p in snapshot
                    .expanded_evict_paths
                    .iter()
                    .chain(changes.added.iter())
                {
                    let ck = canonical_key(p);
                    if !deleted_canon.contains(&ck) {
                        reparse_exact.insert(p.clone());
                        reparse_canon.insert(ck);
                    }
                }
                let should_reparse = |p: &PathBuf| {
                    reparse_exact.contains(p) || reparse_canon.contains(&canonical_key(p))
                };

                all_sql_paths.retain(should_reparse);
                all_java_paths.retain(should_reparse);
                all_xml_paths.retain(should_reparse);
                #[cfg(feature = "jsp")]
                all_jsp_paths.retain(should_reparse);

                let mut reindexed_files: HashSet<PathBuf> = HashSet::new();
                reindexed_files.extend(all_sql_paths.iter().cloned());
                reindexed_files.extend(all_java_paths.iter().cloned());
                reindexed_files.extend(all_xml_paths.iter().cloned());
                #[cfg(feature = "jsp")]
                reindexed_files.extend(all_jsp_paths.iter().cloned());

                let ctx = GraphBuildContext::from_existing(
                    snapshot.graph,
                    snapshot.procedure_predicates,
                    snapshot.routine_parameters,
                );
                let carry = IncrementalCarry {
                    manifest: snapshot.manifest,
                    preserved_indexes: snapshot.preserved_indexes,
                    stashed_edges: snapshot.stashed_edges,
                    reindexed_files,
                };
                (ctx, Some(carry))
            } else {
                (GraphBuildContext::new(), None)
            };

        // 4c-2 (issue #202): chunked builds move each chunk's column analyses into a
        // transient spill container so one AST batch's heap is freed before the next
        // lands. `finalize_graph` re-reads whatever it needs; the save re-packs the
        // survivors into the canonical container. Incremental builds additionally keep
        // the base container readable, so carried `Stored` slots hydrate instead of
        // silently dropping out of the merge (PR #210 review note #4).
        // 4c-3b: the same container also holds routine bodies (`spill_body_sql` below),
        // so the L1 body payload leaves the heap at chunk granularity too.
        // The JSON store format stays on the pre-4c-2 resident build: `save_json`
        // hydrates bodies from the canonical container only, which it never writes, so
        // build-spill tags would strand the export (PR #215 review blocker).
        if matches!(self.config.store.format, config::StoreFormat::Bincode) {
            GraphBuilder::enable_build_spill(&mut ctx, &self.store_path())?;
        }
        if let Some(carry) = incremental_carry.as_ref() {
            ctx.carried_records = carry
                .preserved_indexes
                .carried_records
                .as_ref()
                .map(|records| records.reader.clone());
        }

        #[cfg(feature = "jsp")]
        let total =
            all_sql_paths.len() + all_java_paths.len() + all_xml_paths.len() + all_jsp_paths.len();
        #[cfg(not(feature = "jsp"))]
        let total = all_sql_paths.len() + all_java_paths.len() + all_xml_paths.len();

        if is_full_build {
            crate::parse_log::info(
                "analyze",
                &format!(
                    "full build (reason: {}): parsing {} file(s)",
                    incremental_fallback.unwrap_or("full rebuild"),
                    total
                ),
            );
        } else {
            crate::parse_log::info(
                "analyze",
                &format!(
                    "incremental update: {} dirty ({} modified, {} added, {} deleted), reparsing {} file(s)",
                    changes.total_changes(),
                    changes.modified.len(),
                    changes.added.len(),
                    changes.deleted.len(),
                    total
                ),
            );
        }

        // 5a-1 (issue #202 §11.4): plan this run's shard windows and bill residency
        // at each shard completion. INFO telemetry only — the build stays monolithic
        // until 5a-2 gives the plan a flush window.
        let shard_window =
            runtime::resolve_build_shard_window(self.config.analysis.build_shard_files);
        let mut shard_reporter =
            runtime::ShardReporter::new(runtime::plan_build_shards(total, shard_window));

        // Phase 3-4: Chunked parsing + streaming graph building
        // SQL files are parsed in chunks to bound peak memory. Each chunk's
        // parsed AST is dropped before the next chunk begins.
        let parse_build_start = std::time::Instant::now();
        let pb = indicatif::ProgressBar::new(total as u64);
        pb.set_style(
            indicatif::ProgressStyle::with_template(
                "  {bar:40.cyan/blue} {pos}/{len} {wide_msg:.dim}",
            )
            .unwrap()
            .progress_chars("━━╾─"),
        );

        const DEFAULT_SQL_CHUNK_SIZE: usize = 100;
        let sql_chunk_size = self
            .config
            .analysis
            .sql_chunk_size
            .max(1)
            .min(DEFAULT_SQL_CHUNK_SIZE.max(1));
        let total_sql = all_sql_paths.len();
        let sql_chunks = total_sql.div_ceil(sql_chunk_size);

        let mut all_hashes: Vec<(PathBuf, String, parser::fingerprint::FileType)> = Vec::new();

        pb.set_message(format!("Parsing SQL (1/{})...", sql_chunks));
        for (chunk_idx, chunk) in all_sql_paths.chunks(sql_chunk_size).enumerate() {
            pb.set_message(format!("Parsing SQL ({}/{})...", chunk_idx + 1, sql_chunks));
            let parsed = parser::parse_sql_files(chunk);
            pb.inc(chunk.len() as u64);

            // Collect lightweight hashes before dropping parsed data
            for pf in &parsed {
                all_hashes.push((pf.path.clone(), pf.content_hash.clone(), FileType::Sql));
            }

            GraphBuilder::build_sql_chunk(&mut ctx, &parsed);
            GraphBuilder::spill_column_analysis(&mut ctx)?;
            GraphBuilder::spill_body_sql(&mut ctx)?;
            shard_reporter.note_files(chunk.len(), ctx.graph.node_count(), ctx.graph.edge_count());
            // parsed dropped here — AST memory freed
        }

        let source_paths: Vec<PathBuf> = if self.config.analysis.paths.is_empty() {
            vec![self.root.clone()]
        } else {
            self.config
                .analysis
                .paths
                .iter()
                .map(|p| self.root.join(p))
                .collect()
        };
        // jsp/java 都关闭的嵌入形态下，source_paths 只被这两段消费。
        #[cfg(not(any(feature = "jsp", feature = "java")))]
        let _ = &source_paths;

        // Java files are typically heavier per-file than SQL, use smaller chunks.
        // feature 门控：`java` 关闭（如 SpinDuck 嵌入形态）时整段不编译，
        // 计数与 FQN 表给占位值，报告与 finish 文案沿用。
        #[cfg(feature = "java")]
        const JAVA_CHUNK_SIZE: usize = 50;
        #[cfg(feature = "java")]
        let java_config = ogsql_parser::java::JavaExtractConfig {
            extra_sql_methods: self.config.analysis.java.extra_sql_methods.clone(),
            extra_sql_var_patterns: self.config.analysis.java.extra_sql_var_patterns.clone(),
        };
        #[cfg(feature = "java")]
        let mut java_files_count = 0usize;
        #[cfg(feature = "java")]
        let mut simple_to_fqn: HashMap<String, String> = HashMap::new();
        #[cfg(feature = "java")]
        if !is_full_build {
            for idx in ctx.graph.node_indices() {
                if let crate::graph::Node::JavaClass { name, fqn, .. } = &ctx.graph[idx] {
                    simple_to_fqn.insert(name.clone(), fqn.clone());
                }
            }
        }
        #[cfg(not(feature = "java"))]
        let java_files_count = 0usize;
        #[cfg(not(feature = "java"))]
        let _simple_to_fqn: HashMap<String, String> = HashMap::new();

        #[cfg(feature = "java")]
        if !all_java_paths.is_empty() {
            let java_chunks = all_java_paths.len().div_ceil(JAVA_CHUNK_SIZE);
            for (chunk_idx, chunk) in all_java_paths.chunks(JAVA_CHUNK_SIZE).enumerate() {
                pb.set_message(format!(
                    "Parsing Java ({}/{})...",
                    chunk_idx + 1,
                    java_chunks
                ));
                let combined =
                    parser::java_loader::load_java_files_combined_with_config(chunk, &java_config);
                pb.inc(chunk.len() as u64);

                for (path, c) in &combined {
                    all_hashes.push((path.clone(), c.content_hash.clone(), FileType::Java));
                    for class in &c.method_result.classes {
                        simple_to_fqn.insert(class.name.clone(), class.fqn.clone());
                    }
                }

                let (jf_chunk, jmr_chunk): (Vec<_>, Vec<_>) = combined
                    .into_iter()
                    .map(|(path, c)| {
                        (
                            parser::JavaParsedFile {
                                path,
                                result: c.sql_result,
                                content_hash: c.content_hash,
                            },
                            c.method_result,
                        )
                    })
                    .unzip();
                java_files_count += jf_chunk.len();

                GraphBuilder::add_java_nodes_from_parsed_with_source_paths(
                    &jf_chunk,
                    &mut ctx.graph,
                    &mut ctx.proc_index,
                    &ctx.mapper_index,
                    &mut ctx.table_index,
                    &mut ctx.builtin_index,
                    &source_paths,
                );
                GraphBuilder::add_java_method_nodes_from_parsed(
                    &jmr_chunk,
                    &mut ctx.graph,
                    &mut ctx.proc_index,
                    &ctx.mapper_index,
                );
                GraphBuilder::spill_column_analysis(&mut ctx)?;
                GraphBuilder::spill_body_sql(&mut ctx)?;
                shard_reporter.note_files(
                    chunk.len(),
                    ctx.graph.node_count(),
                    ctx.graph.edge_count(),
                );
                // jf_chunk + jmr_chunk dropped here
            }
        }

        // XML: chunked combined parse (flat + structured in one read) → build → expand variants → drop
        // feature 门控：mapper 链归属 `jsp`（jdp 蕴含 java，见 Cargo.toml features）。
        #[cfg(feature = "jsp")]
        const XML_CHUNK_SIZE: usize = 50;
        #[cfg(feature = "jsp")]
        let mut ibatis_files_count = 0usize;
        #[cfg(not(feature = "jsp"))]
        let ibatis_files_count = 0usize;
        #[cfg(feature = "jsp")]
        let mut variant_map: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        #[cfg(not(feature = "jsp"))]
        let variant_map: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();

        #[cfg(feature = "jsp")]
        if !all_xml_paths.is_empty() {
            let xml_chunks = all_xml_paths.len().div_ceil(XML_CHUNK_SIZE);
            for (chunk_idx, chunk) in all_xml_paths.chunks(XML_CHUNK_SIZE).enumerate() {
                pb.set_message(format!(
                    "Parsing XML mappers ({}/{})...",
                    chunk_idx + 1,
                    xml_chunks
                ));
                let combined = parser::ibatis_loader::load_ibatis_files_combined(chunk);
                pb.inc(chunk.len() as u64);

                let mut flat_chunk: Vec<parser::ibatis_loader::IbatisParsedFile> =
                    Vec::with_capacity(combined.len());
                let mut structured_chunk: Vec<parser::ibatis_loader::IbatisStructuredFile> =
                    Vec::with_capacity(combined.len());

                for cf in combined {
                    all_hashes.push((cf.path.clone(), cf.content_hash.clone(), FileType::Xml));
                    flat_chunk.push(parser::ibatis_loader::IbatisParsedFile {
                        path: cf.path,
                        result: cf.flat,
                        content_hash: cf.content_hash,
                    });
                    structured_chunk.push(parser::ibatis_loader::IbatisStructuredFile {
                        path: PathBuf::new(),
                        result: cf.structured,
                        content_hash: String::new(),
                    });
                }
                ibatis_files_count += flat_chunk.len();

                GraphBuilder::add_ibatis_nodes_from_parsed_with_source_paths(
                    &flat_chunk,
                    &mut ctx.graph,
                    &mut ctx.proc_index,
                    &mut ctx.mapper_index,
                    &mut ctx.table_index,
                    &mut ctx.builtin_index,
                    &source_paths,
                );
                GraphBuilder::append_ibatis_structured_variants(
                    &structured_chunk,
                    &ctx.mapper_index,
                    &mut variant_map,
                );
                GraphBuilder::spill_column_analysis(&mut ctx)?;
                GraphBuilder::spill_body_sql(&mut ctx)?;
                shard_reporter.note_files(
                    chunk.len(),
                    ctx.graph.node_count(),
                    ctx.graph.edge_count(),
                );
                // flat_chunk + structured_chunk dropped here
            }
        }

        // JSP: chunked parse → build → bridge → drop
        #[cfg(feature = "jsp")]
        {
            const JSP_CHUNK_SIZE: usize = 50;
            let mut jsp_files_count = 0usize;

            if !all_jsp_paths.is_empty() {
                let jsp_bridge = crate::graph::builder::JspJavaBridgeIndex::from_graph(&ctx.graph);
                let jsp_chunks = all_jsp_paths.len().div_ceil(JSP_CHUNK_SIZE);
                for (chunk_idx, chunk) in all_jsp_paths.chunks(JSP_CHUNK_SIZE).enumerate() {
                    pb.set_message(format!("Parsing JSP ({}/{})...", chunk_idx + 1, jsp_chunks));
                    let results =
                        crate::parser::jsp_loader::load_jsp_files_from_paths(chunk, &java_config);
                    pb.inc(chunk.len() as u64);
                    jsp_files_count += results.len();

                    for result in &results {
                        let hash = blake3::hash(result.synthesized.source.as_bytes())
                            .to_hex()
                            .to_string();
                        all_hashes.push((result.file.clone(), hash, FileType::Jsp));
                    }

                    let page_indices = GraphBuilder::add_jsp_nodes_from_parsed(&results, &mut ctx);
                    jsp_bridge.bridge_chunk(
                        &mut ctx.graph,
                        &results,
                        &page_indices,
                        &simple_to_fqn,
                    );
                    GraphBuilder::spill_column_analysis(&mut ctx)?;
                    GraphBuilder::spill_body_sql(&mut ctx)?;
                    shard_reporter.note_files(
                        chunk.len(),
                        ctx.graph.node_count(),
                        ctx.graph.edge_count(),
                    );
                    // results dropped here
                }
            }

            pb.finish_with_message(format!(
                "Parsed {} files ({} SQL, {} Java, {} XML, {} JSP)",
                total_sql + java_files_count + ibatis_files_count + jsp_files_count,
                total_sql,
                java_files_count,
                ibatis_files_count,
                jsp_files_count,
            ));
        }
        #[cfg(not(feature = "jsp"))]
        pb.finish_with_message(format!(
            "Parsed {} files ({} SQL, {} Java, {} XML)",
            total_sql + java_files_count + ibatis_files_count,
            total_sql,
            java_files_count,
            ibatis_files_count,
        ));

        runtime::log_stage_metrics(
            "parse_build",
            parse_build_start.elapsed().as_millis(),
            rss_warn_threshold,
        );
        runtime::check_rss_limit("parse_build", &rss_limit)?;

        // 5a-2 (issue #202 §11.4-1): `shard_build`-gated flush of the parse-phase skeleton
        // and sorted symbol runs to a transient shard container next to the
        // store. The RAM graph stays untouched — finalize ignores the
        // container, the save path sweeps it once the store has landed
        // (disposition A + #220 注 2), and the twin test pins byte-identical
        // stores either way. The boundary table is the reporter's settled
        // shard ends; on an incremental run the first block also spans the
        // carried prefix, and a tail sample short of the final node count is
        // widened so the table always covers the graph.
        if self.config.analysis.shard_build && ctx.graph.node_count() > 0 {
            let node_count = ctx.graph.node_count();
            let mut bases: Vec<usize> = shard_reporter.node_bases().to_vec();
            match bases.last_mut() {
                Some(tail) if *tail < node_count => *tail = node_count,
                None => bases.push(node_count),
                _ => {}
            }
            let container_path = self.store_path().with_extension("cwebshard");
            let meta =
                crate::graph::shard::ShardContainer::write(&container_path, &ctx.graph, &bases)?;
            runtime::log_shard_flush(&container_path, &meta);
        }

        // 5a-3: on default-on `shard_build` runs the resolve post-pass answers
        // from disk-resident sorted runs instead of the four RAM indexes. The
        // temp run files live next to the store and delete themselves on drop.
        if self.config.analysis.shard_build {
            ctx.resolve_runs_base = Some(
                self.store_path()
                    .with_file_name(format!(".store.cwebruns.{}.crun", std::process::id())),
            );
        }

        let finalize_start = std::time::Instant::now();
        let mut incremental_carry = incremental_carry;
        if let Some(carry) = incremental_carry.as_mut() {
            GraphBuilder::restore_stashed_boundary_edges(
                &mut ctx,
                std::mem::take(&mut carry.stashed_edges),
            );
        }

        GraphBuilder::finalize_graph(&mut ctx);
        runtime::log_stage_metrics(
            "finalize",
            finalize_start.elapsed().as_millis(),
            rss_warn_threshold,
        );
        // Last stop before Phase 6 rewrites `.codeweb/store.bincode`: terminating
        // here leaves the previous store untouched (design §9.1 "store intact"
        // requirement). Phase 5's shard_build writes (container, resolve runs)
        // land beside it as transient artifacts, never on the store itself.
        runtime::check_rss_limit("finalize", &rss_limit)?;

        // Phase 6: Build store
        let save_start = std::time::Instant::now();
        let procedure_predicates = std::mem::take(&mut ctx.procedure_predicates);
        let routine_parameters = std::mem::take(&mut ctx.routine_parameters);
        let build_spill = ctx.build_spill.take();
        let mut new_store = if let Some(carry) = incremental_carry {
            GraphStore::from_incremental_graph_with_spill(
                &self.config.project.name,
                ctx.graph,
                crate::graph::store::IncrementalBuildInputs {
                    preserved_indexes: carry.preserved_indexes,
                    reindexed_files: &carry.reindexed_files,
                    procedure_predicates,
                    routine_parameters,
                    manifest: carry.manifest,
                },
                build_spill.as_ref(),
            )?
        } else {
            let mut store = GraphStore::from_graph_with_spill(
                &self.config.project.name,
                ctx.graph,
                build_spill.as_ref(),
            )?;
            store.set_procedure_predicates(procedure_predicates);
            store.set_routine_parameters(routine_parameters);
            store
        };
        new_store.attach_build_spill(build_spill);
        // 4c-3a bill: eager fingerprint/lock index build (full) or preserved-index
        // remap (incremental) both happen inside the store constructor above.
        runtime::log_substage_metrics("save_index", save_start.elapsed().as_millis());

        let variant_start = std::time::Instant::now();
        new_store.enrich_fingerprint_index_with_variants(&variant_map);
        // 4c-3c L3: the map's only reader just ran; free its strings before the save
        // window's serialization churn instead of at function end.
        drop(variant_map);
        runtime::log_substage_metrics("save_variant_map", variant_start.elapsed().as_millis());

        // Build manifest from collected hashes (no re-reading files). 4c-3c L3: consume
        // the vector — cloning each entry left a second full copy resident through save.
        let manifest_start = std::time::Instant::now();
        let mut new_records = Vec::with_capacity(all_hashes.len());
        for (path, hash, file_type) in std::mem::take(&mut all_hashes) {
            if let Some(record) = FileRecord::from_parts(path, hash, file_type) {
                new_records.push(record);
            }
        }
        new_store.update_manifest(new_records);
        new_store.remove_manifest_entries(&changes.deleted);
        runtime::log_substage_metrics("save_manifest", manifest_start.elapsed().as_millis());

        let nodes = new_store.graph().node_count();
        let edges = new_store.graph().edge_count();

        self.save_store(&mut new_store)?;
        // Disposition A (PR #219 review), broadened per #220 注 2/3: every
        // successful save sweeps `store.cwebshard` — including leftovers from
        // kept runs or pre-#220 writers, not just a container this run wrote.
        // `CODEWEB_KEEP_SHARD` still opts out (false/off/no read as off,
        // 注 1). Best-effort but not silent (注 3): the store is committed,
        // yet a removal that fails for any reason besides absence warns.
        if !runtime::keep_shard_container() {
            let container_path = self.store_path().with_extension("cwebshard");
            if let Err(e) = std::fs::remove_file(&container_path) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    crate::parse_log::warn(
                        "analyze",
                        &format!(
                            "could not remove transient shard container {}: {e}",
                            container_path.display()
                        ),
                    );
                }
            }
        }
        runtime::log_stage_metrics("save", save_start.elapsed().as_millis(), rss_warn_threshold);
        self.store = Some(new_store);

        let elapsed_ms = start.elapsed().as_millis() as u64;

        Ok(AnalyzeReport {
            files_scanned,
            files_unchanged: changes.unchanged.len(),
            files_changed: changes.modified.len(),
            files_added: changes.added.len(),
            files_deleted: changes.deleted.len(),
            nodes,
            edges,
            is_full_build,
            is_up_to_date: false,
            elapsed_ms,
        })
    }

    pub fn diff(&self) -> Result<FileChangeSet> {
        let input_paths: Vec<PathBuf> = if self.config.analysis.paths.is_empty() {
            vec![self.root.clone()]
        } else {
            self.config
                .analysis
                .paths
                .iter()
                .map(|p| self.root.join(p))
                .collect()
        };

        let current_files = scan_with_fingerprints(&input_paths, &self.config.analysis.exclude);
        let existing_manifest = self.load_manifest_only();

        Ok(compute_changes(&current_files, &existing_manifest))
    }

    pub fn store(&self) -> Option<&GraphStore> {
        self.store.as_ref()
    }

    /// Take ownership of the loaded store, avoiding an expensive deep clone.
    /// Returns `None` if no store has been loaded yet.
    pub fn take_store(&mut self) -> Option<GraphStore> {
        self.store.take()
    }

    pub fn load_store(&mut self) -> Result<&GraphStore> {
        let store_path = self.store_path();
        if self.store.is_none() && store_path.exists() {
            let loaded = match self.config.store.format {
                config::StoreFormat::Bincode => GraphStore::load_bincode(&store_path)?,
                config::StoreFormat::Json => GraphStore::load_json(&store_path)?,
            };
            self.store = Some(loaded);
        }
        self.store
            .as_ref()
            .ok_or_else(|| CodeWebError::StoreNotFound {
                path: store_path.clone(),
            })
    }

    /// Serving-side load (issue #202 5b-2, §11.5-2): bind the resident view of
    /// an on-disk bincode store without hydrating the GRAPH section. JSON
    /// stores and pre-summary stores keep the eager shape — `open_bincode`
    /// falls back internally, so this only fails when even the eager load
    /// cannot read the store (or there is none).
    pub fn load_serving_store(&mut self) -> Result<ServingStore> {
        let store_path = self.store_path();
        if !store_path.exists() {
            return Err(CodeWebError::StoreNotFound {
                path: store_path.clone(),
            });
        }
        match self.config.store.format {
            config::StoreFormat::Bincode => ServingStore::open_bincode(&store_path),
            config::StoreFormat::Json => Ok(ServingStore::from_store(GraphStore::load_json(
                &store_path,
            )?)),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn name(&self) -> &str {
        &self.config.project.name
    }

    pub fn config(&self) -> &ProjectConfig {
        &self.config
    }

    pub fn store_path(&self) -> PathBuf {
        self.root.join(&self.config.store.path)
    }

    /// Persist `store` to the configured location. Takes `&mut` because saving moves
    /// routine bodies into the records sidecar and rewrites their slots (#202 Tier 4);
    /// the caller keeps the store (and the pointers) it handed in.
    pub fn save_store(&self, store: &mut GraphStore) -> Result<()> {
        let path = self.store_path();
        match self.config.store.format {
            config::StoreFormat::Bincode => store.save_bincode(&path)?,
            config::StoreFormat::Json => store.save_json(&path)?,
        }
        Ok(())
    }

    /// Load only the manifest (file list + hashes) from the sidecar file,
    /// without deserializing the full graph. Fast path for diff/up-to-date checks.
    pub fn load_manifest_only(&self) -> HashMap<PathBuf, FileRecord> {
        let store_path = self.store_path();
        GraphStore::load_manifest_sidecar(&store_path).unwrap_or_default()
    }

    /// Version of the on-disk store when it exists but predates the current
    /// layout, i.e. `analyze` is about to replace it (issue #180). `None` when
    /// the store is already current, absent, or unreadable/headerless.
    pub fn stale_store_version(&self) -> Option<u32> {
        if self.store_is_current() {
            return None;
        }
        let path = self.store_path();
        let version = match self.config.store.format {
            config::StoreFormat::Bincode => GraphStore::peek_version(&path),
            config::StoreFormat::Json => GraphStore::json_peek_version(&path),
        };
        version.filter(|found| *found != crate::graph::store::STORE_VERSION)
    }

    /// True when the on-disk store carries the current layout version. The
    /// manifest sidecar has no version header, so fingerprints alone cannot
    /// detect a store written by an older layout. Bincode probes only the
    /// 13-byte header; JSON decodes only the `version` field.
    fn store_is_current(&self) -> bool {
        let store_path = self.store_path();
        if !store_path.exists() {
            return false;
        }
        match self.config.store.format {
            config::StoreFormat::Bincode => GraphStore::file_is_current(&store_path),
            config::StoreFormat::Json => GraphStore::json_file_is_current(&store_path),
        }
    }

    pub fn try_load_store(&mut self) -> Option<&GraphStore> {
        if self.store.is_none() {
            let store_path = self.store_path();
            if store_path.exists() {
                let loaded = match self.config.store.format {
                    config::StoreFormat::Bincode => GraphStore::load_bincode(&store_path).ok(),
                    config::StoreFormat::Json => GraphStore::load_json(&store_path).ok(),
                };
                self.store = loaded;
            }
        }
        self.store.as_ref()
    }

    fn take_or_load_store(&mut self) -> Option<GraphStore> {
        if let Some(store) = self.store.take() {
            return Some(store);
        }
        let store_path = self.store_path();
        if !store_path.exists() {
            return None;
        }
        match self.config.store.format {
            config::StoreFormat::Bincode => GraphStore::load_bincode(&store_path).ok(),
            config::StoreFormat::Json => GraphStore::load_json(&store_path).ok(),
        }
    }
}

const INCREMENTAL_MAX_DIRTY_FILES: usize = 200;

/// Returns `None` when incremental analysis is safe and profitable, or
/// `Some(reason)` explaining why `Project::analyze` must run a full rebuild.
fn should_use_incremental_build(
    existing_manifest: &HashMap<PathBuf, FileRecord>,
    store_is_current: bool,
    changes: &FileChangeSet,
    current_files: &[(PathBuf, FileType)],
) -> Option<&'static str> {
    if existing_manifest.is_empty() {
        return Some("empty manifest");
    }
    if !store_is_current {
        return Some("store missing or stale version");
    }
    let dirty_count = changes.total_changes();
    if dirty_count == 0 {
        return Some("no file changes");
    }
    if dirty_count > INCREMENTAL_MAX_DIRTY_FILES {
        return Some("dirty file count exceeds incremental threshold");
    }
    if dirty_count > 2 && dirty_count * 4 > current_files.len() {
        return Some("dirty file ratio exceeds incremental threshold");
    }

    let mut type_by_path: HashMap<&Path, FileType> = HashMap::with_capacity(current_files.len());
    let mut repo_has_java = false;
    let mut repo_has_xml = false;
    #[cfg(feature = "jsp")]
    let mut repo_has_jsp = false;
    #[cfg(not(feature = "jsp"))]
    let repo_has_jsp = false;
    for (path, ft) in current_files {
        type_by_path.insert(path.as_path(), *ft);
        match ft {
            FileType::Java => repo_has_java = true,
            FileType::Xml => repo_has_xml = true,
            #[cfg(feature = "jsp")]
            FileType::Jsp => repo_has_jsp = true,
            FileType::Sql => {}
        }
    }
    for rec in existing_manifest.values() {
        match rec.file_type {
            FileType::Java => repo_has_java = true,
            FileType::Xml => repo_has_xml = true,
            #[cfg(feature = "jsp")]
            FileType::Jsp => repo_has_jsp = true,
            FileType::Sql => {}
        }
    }

    let mut dirty_has_java = false;
    let mut dirty_has_xml = false;
    for path in changes
        .modified
        .iter()
        .chain(changes.added.iter())
        .chain(changes.deleted.iter())
    {
        let ft = type_by_path
            .get(path.as_path())
            .copied()
            .or_else(|| existing_manifest.get(path).map(|r| r.file_type));
        match ft {
            Some(FileType::Java) => dirty_has_java = true,
            Some(FileType::Xml) => dirty_has_xml = true,
            _ => {}
        }
    }

    if dirty_has_xml && repo_has_java {
        return Some("XML changed in mixed Java+XML project");
    }
    if dirty_has_java && (repo_has_xml || repo_has_jsp) {
        return Some("Java changed in mixed Java/XML/JSP project");
    }
    None
}

fn scan_with_fingerprints(paths: &[PathBuf], exclude: &[String]) -> Vec<(PathBuf, FileType)> {
    let mut files = Vec::new();
    let mut seen: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    for path in paths {
        let scanned = parser::scan_directory(path, exclude);
        for p in &scanned.sql_files {
            if seen.insert(p.clone()) {
                files.push((p.clone(), FileType::Sql));
            }
        }
        for p in &scanned.java_files {
            if seen.insert(p.clone()) {
                files.push((p.clone(), FileType::Java));
            }
        }
        for p in &scanned.xml_files {
            if seen.insert(p.clone()) {
                files.push((p.clone(), FileType::Xml));
            }
        }
        #[cfg(feature = "jsp")]
        for p in &scanned.jsp_files {
            if seen.insert(p.clone()) {
                files.push((p.clone(), FileType::Jsp));
            }
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// 5b-2 Red (§11.5-2): the serving seam opens an on-disk v20 bincode store
    /// through the resident view — boot answers counts without hydrating the
    /// graph, and the payload handle arrives on first touch.
    #[test]
    fn should_open_a_serving_store_without_hydrating_the_graph_section() {
        let tmpdir = tempfile::tempdir().unwrap();
        fs::write(
            tmpdir.path().join("p.sql"),
            "CREATE OR REPLACE PROCEDURE s.p_caller() AS $$\nBEGIN\n    CALL s.p_target();\nEND;\n$$ LANGUAGE plpgsql;\n",
        )
        .unwrap();
        let config = ProjectConfig::load(
            "[project]\nname = \"t\"\n\n[analysis]\npaths = [\".\"]\n\n[store]\npath = \".codeweb/store.bincode\"\nformat = \"bincode\"\n",
        )
        .unwrap();
        let mut proj = Project {
            root: tmpdir.path().to_path_buf(),
            config,
            store: None,
        };
        proj.analyze().unwrap();

        let view = proj
            .load_serving_store()
            .expect("bincode store opens for serving");
        assert!(
            !view.is_decoded(),
            "booting the serving seam must not hydrate the graph section"
        );

        let hydrated = proj.load_store().unwrap().graph();
        let nodes = hydrated.node_count();
        assert!(nodes > 0, "fixture must produce a non-empty graph");
        assert_eq!(view.node_count(), nodes);
        assert_eq!(view.edge_count(), hydrated.edge_count());
        assert_eq!(view.graph().unwrap().graph().node_count(), nodes);
    }

    #[test]
    fn analyze_rebuilds_when_store_version_stale() {
        let tmpdir = tempfile::tempdir().unwrap();
        fs::write(tmpdir.path().join("p1.sql"), "SELECT 1;").unwrap();
        let config = ProjectConfig::load(
            "[project]\nname = \"t\"\n\n[analysis]\npaths = [\".\"]\n\n[store]\npath = \".codeweb/store.bincode\"\nformat = \"bincode\"\n",
        )
        .unwrap();
        let mut proj = Project {
            root: tmpdir.path().to_path_buf(),
            config,
            store: None,
        };

        // Baseline: first analyze is a full build and writes a current store.
        let first = proj.analyze().unwrap();
        assert!(
            first.is_full_build,
            "first analyze on an empty cache must be a full build"
        );

        // Simulate a store written by an older binary (previous layout, e.g. v7
        // from before the STORE_VERSION 7→8 bump): overwrite the store bytes with
        // a stale-version header. The manifest sidecar is left untouched — file
        // fingerprints are unchanged, so the up-to-date check must not trust the
        // store version it never looked at.
        let store_path = tmpdir.path().join(".codeweb").join("store.bincode");
        let mut stale: Vec<u8> = Vec::new();
        stale.extend_from_slice(b"CWEBSTORE");
        stale.extend_from_slice(&7u32.to_le_bytes());
        stale.extend_from_slice(&[0u8; 8]);
        fs::write(&store_path, &stale).unwrap();

        // Core behavior: fingerprints unchanged BUT store layout is stale →
        // analyze must rebuild (self-heal), never report "Up to date".
        let second = proj.analyze().unwrap();
        assert!(
            !second.is_up_to_date,
            "a store whose version predates the current layout must NOT be reported up-to-date"
        );

        // Self-heal: after the rebuild the on-disk store must be loadable by the
        // current binary (version gate passes) instead of trapping stats/trace.
        let healed = GraphStore::load_bincode(&store_path);
        assert!(
            healed.is_ok(),
            "re-analyze must rewrite the store in the current layout: {:?}",
            healed.err().map(|e| e.to_string())
        );
    }

    #[test]
    fn init_at_creates_config_under_given_root_not_cwd() {
        let tmpdir = tempfile::tempdir().unwrap();
        let root = tmpdir.path().join("workspace");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src").join("a.sql"), "SELECT 1;").unwrap();

        let proj = Project::init_at(&root, &[PathBuf::from("src")], "demo").unwrap();

        assert_eq!(
            proj.root(),
            root,
            "init_at must anchor the project at the given root"
        );
        assert_eq!(proj.name(), "demo");
        assert!(
            root.join(CODEWEB_TOML).exists(),
            "codeweb.toml must be written under the given root"
        );
        assert!(
            root.join(".codeweb").is_dir(),
            ".codeweb/ must be created under the given root"
        );
        assert_eq!(
            proj.config().analysis.paths,
            vec!["src".to_string()],
            "relative analysis paths must be stored relative to the given root"
        );
        assert!(
            !tmpdir.path().join(CODEWEB_TOML).exists(),
            "init_at must not write to the process cwd"
        );
    }

    #[test]
    fn init_at_rejects_existing_project_root() {
        let tmpdir = tempfile::tempdir().unwrap();
        let root = tmpdir.path().join("workspace");
        fs::create_dir_all(&root).unwrap();

        Project::init_at(&root, &[PathBuf::from(".")], "first").unwrap();
        let second = Project::init_at(&root, &[PathBuf::from(".")], "second");

        assert!(
            matches!(second, Err(CodeWebError::ProjectAlreadyExists { .. })),
            "a second init_at on the same root must be rejected, got {:?}",
            second.err().map(|e| e.to_string())
        );
    }

    #[test]
    fn init_at_defaults_to_root_when_no_source_dirs_given() {
        let tmpdir = tempfile::tempdir().unwrap();
        let root = tmpdir.path().join("workspace");

        let proj = Project::init_at(&root, &[], "empty-dirs").unwrap();

        assert_eq!(
            proj.config().analysis.paths,
            vec![".".to_string()],
            "an empty dir list must fall back to the project root"
        );
    }

    #[test]
    fn init_at_keeps_absolute_source_dirs_absolute() {
        // MCP callers pass absolute paths, including directories outside the
        // project root (reads are unrestricted; only writes are confined).
        let tmpdir = tempfile::tempdir().unwrap();
        let root = tmpdir.path().join("workspace");
        let external = tmpdir.path().join("external-src");
        std::fs::create_dir_all(&external).unwrap();

        let proj = Project::init_at(&root, std::slice::from_ref(&external), "abs-paths").unwrap();

        assert_eq!(
            proj.config().analysis.paths,
            vec![external.to_string_lossy().to_string()],
            "absolute source dirs must be preserved verbatim"
        );
    }

    #[test]
    fn init_at_escapes_special_characters_in_project_name() {
        // The name comes from user/LLM input (`codeweb_init`), so it must not be
        // able to break the generated TOML (and brick the project on reload).
        let tmpdir = tempfile::tempdir().unwrap();
        let root = tmpdir.path().join("workspace");
        let name = "weird \"quoted\" \\ back\\slash";

        let proj = Project::init_at(&root, &[], name).unwrap();

        assert_eq!(
            proj.name(),
            name,
            "the project name must survive the round trip verbatim"
        );
        let written = fs::read_to_string(root.join(CODEWEB_TOML)).unwrap();
        assert!(
            written.contains(r#"name = "weird \"quoted\" \\ back\\slash""#),
            "the written config must escape the name, got:\n{written}"
        );

        // The critical consequence: the project must be loadable again.
        let reloaded = Project::find(&root).unwrap();
        assert_eq!(reloaded.name(), name);
    }

    #[test]
    fn scan_with_fingerprints_deduplicates_overlapping_paths() {
        let tmpdir = tempfile::tempdir().unwrap();
        let src_dir = tmpdir.path().join("src");
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(src_dir.join("test.sql"), "SELECT 1;").unwrap();

        // Pass both the parent dir and the child dir — test.sql should appear only once
        let paths = vec![tmpdir.path().to_path_buf(), src_dir.clone()];
        let result = scan_with_fingerprints(&paths, &[]);

        let sql_count = result
            .iter()
            .filter(|(p, ft)| *ft == FileType::Sql && p.file_name().unwrap() == "test.sql")
            .count();
        assert_eq!(
            sql_count, 1,
            "test.sql should appear exactly once even with overlapping scan paths, got {}",
            sql_count
        );
    }

    #[cfg(feature = "jsp")]
    #[test]
    fn should_analyze_xml_dynamic_variants_and_jsp_java_bridge_end_to_end() {
        let tmpdir = tempfile::tempdir().unwrap();
        let root = tmpdir.path();
        let src_dir = root.join("src");
        fs::create_dir_all(&src_dir).unwrap();

        fs::write(
            src_dir.join("OrderDao.java"),
            r#"package com.demo;
public class OrderDao {
    public static void loadById(int id) {}
}
"#,
        )
        .unwrap();

        fs::write(
            src_dir.join("OrderMapper.xml"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<mapper namespace="com.demo.OrderMapper">
  <select id="searchOrders">
    SELECT id, amount FROM orders WHERE tenant_id = #{tenantId}
    <if test="status != null">
      AND status = #{status}
    </if>
  </select>
</mapper>
"#,
        )
        .unwrap();

        fs::write(
            src_dir.join("orders.jsp"),
            r#"<%@ page import="com.demo.OrderDao" %>
<%
OrderDao dao = new OrderDao();
OrderDao.loadById(42);
%>"#,
        )
        .unwrap();

        let mut proj = Project::init_at(root, &[PathBuf::from("src")], "xml-jsp-e2e").unwrap();
        proj.analyze().unwrap();
        let store = proj.load_store().unwrap();

        let graph = store.graph();
        let has_method_call = graph.edge_indices().any(|e| {
            matches!(graph[e], crate::graph::Edge::CallsJava { .. })
                && matches!(graph[graph.edge_endpoints(e).unwrap().0], crate::graph::Node::JspPage { .. })
                && matches!(
                    graph[graph.edge_endpoints(e).unwrap().1],
                    crate::graph::Node::JavaMethod { ref fqn, .. } if fqn == "com.demo.OrderDao.loadById"
                )
        });
        let has_ctor_call = graph.edge_indices().any(|e| {
            matches!(graph[e], crate::graph::Edge::CallsJava { .. })
                && matches!(
                    graph[graph.edge_endpoints(e).unwrap().0],
                    crate::graph::Node::JspPage { .. }
                )
                && matches!(
                    graph[graph.edge_endpoints(e).unwrap().1],
                    crate::graph::Node::JavaClass { ref fqn, .. } if fqn == "com.demo.OrderDao"
                )
        });
        assert!(
            has_method_call,
            "JSP static method call must bridge to JavaMethod"
        );
        assert!(
            has_ctor_call,
            "JSP constructor call must bridge to JavaClass"
        );

        // Dynamic <if> expands into at least 2 distinct SQL variants (with and without `status = ?`),
        // producing distinct fingerprints referencing the mapper node in sql_fingerprint_index.
        let mapper_idx = store
            .graph()
            .node_indices()
            .find(|&idx| {
                matches!(
                    &store.graph()[idx],
                    crate::graph::Node::MappedStatement {
                        namespace,
                        statement_id,
                        ..
                    } if namespace == "com.demo.OrderMapper" && statement_id == "searchOrders"
                )
            })
            .expect("OrderMapper.searchOrders node must exist");

        let fp_hits = store
            .sql_fingerprint_index()
            .values()
            .filter(|entries| entries.iter().any(|(idx, _)| *idx == mapper_idx))
            .count();
        assert!(
            fp_hits >= 2,
            "dynamic XML mapper must index at least 2 distinct SQL variant fingerprints, got {fp_hits}"
        );
    }

    fn canonical_graph_signature(
        store: &GraphStore,
    ) -> (
        std::collections::BTreeMap<String, usize>,
        std::collections::BTreeMap<(String, String, String), usize>,
    ) {
        use crate::graph::key::NodeKey;
        let graph = store.graph();
        // Multiset (not set) so duplicate nodes/edges — the accumulation risk in
        // #202 Tier 3 review P2 — surface as a signature diff rather than
        // silently collapsing.
        let mut nodes: std::collections::BTreeMap<String, usize> = Default::default();
        for idx in graph.node_indices() {
            *nodes
                .entry(NodeKey::from_node(&graph[idx]).to_string())
                .or_insert(0) += 1;
        }
        let mut edges: std::collections::BTreeMap<(String, String, String), usize> =
            Default::default();
        for eidx in graph.edge_indices() {
            let (src, dst) = graph.edge_endpoints(eidx).unwrap();
            let edge_tag = match &graph[eidx] {
                crate::graph::Edge::DirectCall { .. } => "DirectCall",
                crate::graph::Edge::DynamicCall { .. } => "DynamicCall",
                crate::graph::Edge::CallsProcedure { .. } => "CallsProcedure",
                crate::graph::Edge::InvokesMapper { .. } => "InvokesMapper",
                crate::graph::Edge::CallsJava { .. } => "CallsJava",
                crate::graph::Edge::UsesBuiltinFunction { .. } => "UsesBuiltinFunction",
                crate::graph::Edge::ContainsMethod => "ContainsMethod",
                crate::graph::Edge::ContainsSql => "ContainsSql",
                crate::graph::Edge::Extends { .. } => "Extends",
                crate::graph::Edge::Implements { .. } => "Implements",
                crate::graph::Edge::TableAccess { .. } => "TableAccess",
                crate::graph::Edge::DependsOn { .. } => "DependsOn",
                crate::graph::Edge::ContainsRoutine => "ContainsRoutine",
                crate::graph::Edge::TriggersRoutine { .. } => "TriggersRoutine",
                crate::graph::Edge::ReferencesType { .. } => "ReferencesType",
                crate::graph::Edge::UsesSequence { .. } => "UsesSequence",
                crate::graph::Edge::IndexesTable { .. } => "IndexesTable",
                crate::graph::Edge::AliasesObject { .. } => "AliasesObject",
                crate::graph::Edge::CustomEdge { .. } => "CustomEdge",
                crate::graph::Edge::AnchorsOn { .. } => "AnchorsOn",
            };
            *edges
                .entry((
                    NodeKey::from_node(&graph[src]).to_string(),
                    edge_tag.to_string(),
                    NodeKey::from_node(&graph[dst]).to_string(),
                ))
                .or_insert(0) += 1;
        }
        (nodes, edges)
    }

    #[test]
    fn should_decide_incremental_eligibility_and_safe_fallbacks() {
        let mut manifest = HashMap::new();
        manifest.insert(
            PathBuf::from("/repo/a.sql"),
            FileRecord {
                path: PathBuf::from("/repo/a.sql"),
                content_hash: "h".to_string(),
                mtime_ns: 1,
                size: 10,
                file_type: FileType::Sql,
                parse_ok: true,
                node_count: 1,
            },
        );
        let one_sql = FileChangeSet {
            unchanged: vec![PathBuf::from("/repo/b.sql"), PathBuf::from("/repo/c.sql")],
            modified: vec![PathBuf::from("/repo/a.sql")],
            added: vec![],
            deleted: vec![],
        };
        let files = vec![
            (PathBuf::from("/repo/a.sql"), FileType::Sql),
            (PathBuf::from("/repo/b.sql"), FileType::Sql),
            (PathBuf::from("/repo/c.sql"), FileType::Sql),
        ];

        assert_eq!(
            should_use_incremental_build(&manifest, true, &one_sql, &files),
            None,
            "single SQL edit on current store must take incremental path"
        );
        assert!(
            should_use_incremental_build(&HashMap::new(), true, &one_sql, &files).is_some(),
            "empty manifest must require full build"
        );
        assert!(
            should_use_incremental_build(&manifest, false, &one_sql, &files).is_some(),
            "stale store must require full build"
        );

        // >25% dirty ratio with >2 dirty files must fall back to full build.
        let high_dirty = FileChangeSet {
            unchanged: vec![PathBuf::from("/repo/d.sql")],
            modified: vec![
                PathBuf::from("/repo/a.sql"),
                PathBuf::from("/repo/b.sql"),
                PathBuf::from("/repo/c.sql"),
            ],
            added: vec![],
            deleted: vec![],
        };
        assert!(
            should_use_incremental_build(&manifest, true, &high_dirty, &files).is_some(),
            "high dirty ratio with >2 dirty files must fall back to full build"
        );

        // Cross-language bridge hazard: Java edit in a Java+XML repo must fall back.
        let mixed_files = vec![
            (PathBuf::from("/repo/Dao.java"), FileType::Java),
            (PathBuf::from("/repo/Mapper.xml"), FileType::Xml),
            (PathBuf::from("/repo/a.sql"), FileType::Sql),
        ];
        let java_change = FileChangeSet {
            unchanged: vec![
                PathBuf::from("/repo/Mapper.xml"),
                PathBuf::from("/repo/a.sql"),
            ],
            modified: vec![PathBuf::from("/repo/Dao.java")],
            added: vec![],
            deleted: vec![],
        };
        assert!(
            should_use_incremental_build(&manifest, true, &java_change, &mixed_files).is_some(),
            "Java change in mixed Java+XML repo must fall back to full build"
        );
        // SQL-only edit in the same mixed repo remains incrementally eligible.
        assert_eq!(
            should_use_incremental_build(&manifest, true, &one_sql, &mixed_files),
            None,
            "SQL-only edit in mixed repo must stay incremental"
        );
    }

    #[test]
    fn should_incrementally_analyze_single_sql_edit_and_match_full_build() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("sql");
        fs::create_dir_all(&src).unwrap();

        fs::write(
            src.join("a.sql"),
            "CREATE OR REPLACE PROCEDURE s.proc_a() AS $$\nBEGIN\n    PERFORM * FROM s.t_old;\nEND;\n$$ LANGUAGE plpgsql;\n",
        )
        .unwrap();
        fs::write(
            src.join("b.sql"),
            "CREATE OR REPLACE PROCEDURE s.proc_b() AS $$\nBEGIN\n    CALL s.proc_a();\nEND;\n$$ LANGUAGE plpgsql;\n",
        )
        .unwrap();
        fs::write(
            src.join("c.sql"),
            "CREATE OR REPLACE PROCEDURE s.proc_c() AS $$\nBEGIN\n    CALL s.proc_b();\nEND;\n$$ LANGUAGE plpgsql;\n",
        )
        .unwrap();

        let mut proj = Project::init_at(tmp.path(), &[PathBuf::from("sql")], "inc-edit").unwrap();
        let first = proj.analyze().unwrap();
        assert!(first.is_full_build);

        // Edit only a.sql: switch table access from t_old to t_new + add FOR UPDATE lock.
        fs::write(
            src.join("a.sql"),
            "CREATE OR REPLACE PROCEDURE s.proc_a() AS $$\nBEGIN\n    SELECT * FROM s.t_new WHERE id = 1 FOR UPDATE;\nEND;\n$$ LANGUAGE plpgsql;\n",
        )
        .unwrap();

        // Reload from disk (store = None) to exercise the real CLI/embedder reopen path.
        let mut reopened = Project::find(tmp.path()).unwrap();
        let second = reopened.analyze().unwrap();
        assert!(!second.is_up_to_date);
        assert!(
            !second.is_full_build,
            "single SQL edit must run true incremental analyze (is_full_build = false)"
        );
        assert_eq!(second.files_changed, 1);
        assert_eq!(second.files_unchanged, 2);

        let inc_store = reopened.load_store().unwrap();
        assert!(
            !inc_store.lock_clause_index().is_empty(),
            "reparsed proc_a must update lock_clause_index with FOR UPDATE"
        );

        // Compare incremental graph against a brand-new full build on the exact same final files.
        let fresh_tmp = tempfile::tempdir().unwrap();
        let mut fresh_proj =
            Project::init_at(fresh_tmp.path(), std::slice::from_ref(&src), "inc-edit").unwrap();
        let fresh_report = fresh_proj.analyze().unwrap();
        assert!(fresh_report.is_full_build);
        let fresh_store = fresh_proj.load_store().unwrap();

        assert_eq!(
            canonical_graph_signature(inc_store),
            canonical_graph_signature(fresh_store),
            "incremental single-file edit graph must match fresh full build"
        );

        // A third analyze with no changes must report up-to-date.
        let third = reopened.analyze().unwrap();
        assert!(third.is_up_to_date);
    }

    #[test]
    fn should_incrementally_resolve_unresolved_call_when_sql_file_added() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("sql");
        fs::create_dir_all(&src).unwrap();

        fs::write(
            src.join("caller.sql"),
            "CREATE OR REPLACE PROCEDURE s.p_caller() AS $$\nBEGIN\n    CALL s.p_added();\nEND;\n$$ LANGUAGE plpgsql;\n",
        )
        .unwrap();
        fs::write(src.join("keep.sql"), "CREATE TABLE s.t_keep (id INT);\n").unwrap();

        let mut proj = Project::init_at(tmp.path(), &[PathBuf::from("sql")], "inc-add").unwrap();
        proj.analyze().unwrap();
        {
            let store = proj.load_store().unwrap();
            let has_unresolved = store
                .graph()
                .node_indices()
                .any(|idx| matches!(store.graph()[idx], crate::graph::Node::Unresolved { .. }));
            assert!(has_unresolved, "initial build must contain Unresolved call");
        }

        fs::write(
            src.join("added.sql"),
            "CREATE OR REPLACE PROCEDURE s.p_added() AS $$\nBEGIN\n    SELECT * FROM s.t_keep;\nEND;\n$$ LANGUAGE plpgsql;\n",
        )
        .unwrap();

        let second = proj.analyze().unwrap();
        assert!(!second.is_full_build);
        assert_eq!(second.files_added, 1);

        let store = proj.load_store().unwrap();
        let has_unresolved = store
            .graph()
            .node_indices()
            .any(|idx| matches!(store.graph()[idx], crate::graph::Node::Unresolved { .. }));
        assert!(
            !has_unresolved,
            "adding callee file incrementally must resolve previously Unresolved call"
        );

        let fresh_tmp = tempfile::tempdir().unwrap();
        let mut fresh_proj =
            Project::init_at(fresh_tmp.path(), std::slice::from_ref(&src), "inc-add").unwrap();
        fresh_proj.analyze().unwrap();
        assert_eq!(
            canonical_graph_signature(store),
            canonical_graph_signature(fresh_proj.load_store().unwrap())
        );
    }

    #[test]
    fn should_incrementally_handle_deleted_sql_file_by_demoting_table_and_unresolving_calls() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("sql");
        fs::create_dir_all(&src).unwrap();

        fs::write(
            src.join("ddl.sql"),
            "CREATE TABLE s.t_orders (id INT);\nCREATE OR REPLACE PROCEDURE s.p_target() AS $$\nBEGIN\n    SELECT 1;\nEND;\n$$ LANGUAGE plpgsql;\n",
        )
        .unwrap();
        fs::write(
            src.join("caller.sql"),
            "CREATE OR REPLACE PROCEDURE s.p_caller() AS $$\nBEGIN\n    CALL s.p_target();\n    SELECT * FROM s.t_orders;\nEND;\n$$ LANGUAGE plpgsql;\n",
        )
        .unwrap();
        fs::write(src.join("keep.sql"), "CREATE TABLE s.t_keep (id INT);\n").unwrap();

        let mut proj = Project::init_at(tmp.path(), &[PathBuf::from("sql")], "inc-del").unwrap();
        proj.analyze().unwrap();

        fs::remove_file(src.join("ddl.sql")).unwrap();

        let second = proj.analyze().unwrap();
        assert!(!second.is_full_build);
        assert_eq!(second.files_deleted, 1);

        let store = proj.load_store().unwrap();
        let orders_node = store
            .graph()
            .node_indices()
            .find_map(|idx| match &store.graph()[idx] {
                crate::graph::Node::Table {
                    name,
                    explicit,
                    location,
                    ..
                } if name == "t_orders" => Some((*explicit, location.is_some())),
                _ => None,
            });
        assert_eq!(
            orders_node,
            Some((false, false)),
            "deleted explicit table still referenced by surviving proc must be demoted to implicit"
        );

        let fresh_tmp = tempfile::tempdir().unwrap();
        let mut fresh_proj =
            Project::init_at(fresh_tmp.path(), std::slice::from_ref(&src), "inc-del").unwrap();
        fresh_proj.analyze().unwrap();
        assert_eq!(
            canonical_graph_signature(store),
            canonical_graph_signature(fresh_proj.load_store().unwrap())
        );
    }

    #[test]
    fn should_incrementally_reparse_package_spec_and_body_peers() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("sql");
        fs::create_dir_all(&src).unwrap();

        fs::write(
            src.join("pkg_spec.sql"),
            "CREATE OR REPLACE PACKAGE s.billing_pkg IS\n    PROCEDURE run_bill();\nEND billing_pkg;\n/\n",
        )
        .unwrap();
        fs::write(
            src.join("pkg_body.sql"),
            "CREATE OR REPLACE PACKAGE BODY s.billing_pkg IS\n    PROCEDURE run_bill() IS\n    BEGIN\n        SELECT * FROM s.t_v1;\n    END;\nEND billing_pkg;\n/\n",
        )
        .unwrap();
        fs::write(src.join("other.sql"), "CREATE TABLE s.t_other (id INT);\n").unwrap();

        let mut proj = Project::init_at(tmp.path(), &[PathBuf::from("sql")], "inc-pkg").unwrap();
        proj.analyze().unwrap();

        // Edit only pkg_body.sql; peer expansion must reparse pkg_spec.sql + pkg_body.sql together.
        fs::write(
            src.join("pkg_body.sql"),
            "CREATE OR REPLACE PACKAGE BODY s.billing_pkg IS\n    PROCEDURE run_bill() IS\n    BEGIN\n        SELECT * FROM s.t_v2;\n    END;\nEND billing_pkg;\n/\n",
        )
        .unwrap();

        let second = proj.analyze().unwrap();
        assert!(!second.is_full_build);

        let store = proj.load_store().unwrap();
        let fresh_tmp = tempfile::tempdir().unwrap();
        let mut fresh_proj =
            Project::init_at(fresh_tmp.path(), std::slice::from_ref(&src), "inc-pkg").unwrap();
        fresh_proj.analyze().unwrap();

        assert_eq!(
            canonical_graph_signature(store),
            canonical_graph_signature(fresh_proj.load_store().unwrap()),
            "split package incremental update must match fresh full build"
        );
    }

    #[cfg(feature = "jsp")]
    #[test]
    fn should_preserve_xml_dynamic_variants_and_jsp_bridge_during_sql_only_incremental_analyze() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(&src).unwrap();

        fs::write(
            src.join("OrderDao.java"),
            "package com.demo;\npublic class OrderDao {\n    public static void loadById(int id) {}\n}\n",
        )
        .unwrap();
        fs::write(
            src.join("OrderMapper.xml"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<mapper namespace="com.demo.OrderMapper">
  <select id="searchOrders">
    SELECT id, amount FROM orders WHERE tenant_id = #{tenantId}
    <if test="status != null">
      AND status = #{status}
    </if>
  </select>
</mapper>
"#,
        )
        .unwrap();
        fs::write(
            src.join("orders.jsp"),
            "<%@ page import=\"com.demo.OrderDao\" %>\n<%\nOrderDao dao = new OrderDao();\nOrderDao.loadById(42);\n%>\n",
        )
        .unwrap();
        fs::write(
            src.join("proc.sql"),
            "CREATE OR REPLACE PROCEDURE s.p_sync() AS $$\nBEGIN\n    SELECT * FROM orders;\nEND;\n$$ LANGUAGE plpgsql;\n",
        )
        .unwrap();

        let mut proj = Project::init_at(tmp.path(), &[PathBuf::from("src")], "inc-mixed").unwrap();
        proj.analyze().unwrap();

        // Modify only the SQL file; XML dynamic variants + JSP->Java bridge must survive intact.
        fs::write(
            src.join("proc.sql"),
            "CREATE OR REPLACE PROCEDURE s.p_sync() AS $$\nBEGIN\n    SELECT * FROM orders WHERE id = 1;\nEND;\n$$ LANGUAGE plpgsql;\n",
        )
        .unwrap();

        let second = proj.analyze().unwrap();
        assert!(!second.is_full_build);

        let store = proj.load_store().unwrap();
        let mapper_idx = store
            .graph()
            .node_indices()
            .find(|&idx| {
                matches!(
                    &store.graph()[idx],
                    crate::graph::Node::MappedStatement {
                        namespace,
                        statement_id,
                        ..
                    } if namespace == "com.demo.OrderMapper" && statement_id == "searchOrders"
                )
            })
            .expect("OrderMapper.searchOrders must survive SQL-only incremental analyze");

        let fp_hits = store
            .sql_fingerprint_index()
            .values()
            .filter(|entries| entries.iter().any(|(idx, _)| *idx == mapper_idx))
            .count();
        assert!(
            fp_hits >= 2,
            "unchanged dynamic XML mapper must keep >= 2 variant fingerprints, got {fp_hits}"
        );

        let has_jsp_java_edge = store.graph().edge_indices().any(|e| {
            matches!(store.graph()[e], crate::graph::Edge::CallsJava { .. })
                && matches!(
                    store.graph()[store.graph().edge_endpoints(e).unwrap().0],
                    crate::graph::Node::JspPage { .. }
                )
        });
        assert!(
            has_jsp_java_edge,
            "unchanged JSP->Java CallsJava edge must survive SQL-only incremental analyze"
        );
    }
}
