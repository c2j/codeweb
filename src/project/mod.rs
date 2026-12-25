pub mod config;

use crate::error::{CodeWebError, Result};
use crate::graph::builder::{GraphBuildContext, GraphBuilder};
use crate::graph::store::GraphStore;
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

        let codeweb_dir = self.root.join(".codeweb");
        crate::parse_log::init(&codeweb_dir);
        struct ParseLogFlushGuard;
        impl Drop for ParseLogFlushGuard {
            fn drop(&mut self) {
                crate::parse_log::flush();
            }
        }
        let _log_flush_guard = ParseLogFlushGuard;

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

        let is_up_to_date = changes.is_empty() && self.store_is_current();
        let is_full_build = existing_manifest.is_empty();

        if is_up_to_date && !is_full_build {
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

        #[cfg(feature = "jsp")]
        let total =
            all_sql_paths.len() + all_java_paths.len() + all_xml_paths.len() + all_jsp_paths.len();
        #[cfg(not(feature = "jsp"))]
        let total = all_sql_paths.len() + all_java_paths.len() + all_xml_paths.len();

        // Phase 3-4: Chunked parsing + streaming graph building
        // SQL files are parsed in chunks to bound peak memory. Each chunk's
        // parsed AST is dropped before the next chunk begins.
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

        let mut ctx = GraphBuildContext::new();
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

        GraphBuilder::finalize_graph(&mut ctx);

        // Phase 6: Build store
        let procedure_predicates = std::mem::take(&mut ctx.procedure_predicates);
        let routine_parameters = std::mem::take(&mut ctx.routine_parameters);
        let mut new_store = GraphStore::from_graph(&self.config.project.name, ctx.graph);
        new_store.set_procedure_predicates(procedure_predicates);
        new_store.set_routine_parameters(routine_parameters);
        new_store.enrich_fingerprint_index_with_variants(&variant_map);

        // Build manifest from collected hashes (no re-reading files)
        let mut new_records = Vec::new();
        for (path, hash, file_type) in &all_hashes {
            if let Some(record) = FileRecord::from_parts(path.clone(), hash.clone(), *file_type) {
                new_records.push(record);
            }
        }
        new_store.update_manifest(new_records);
        new_store.remove_manifest_entries(&changes.deleted);

        let nodes = new_store.graph().node_count();
        let edges = new_store.graph().edge_count();

        self.save_store(&new_store)?;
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

    pub fn save_store(&self, store: &GraphStore) -> Result<()> {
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
}
