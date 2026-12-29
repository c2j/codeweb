use serde::Deserialize;
use std::collections::HashMap;

#[derive(Debug, Deserialize)]
pub struct ProjectConfig {
    pub project: ProjectMeta,
    #[serde(default)]
    pub analysis: AnalysisConfig,
    #[serde(default)]
    pub store: StoreConfig,
    #[serde(default)]
    pub lineage: LineageConfig,
}

#[derive(Debug, Deserialize)]
pub struct ProjectMeta {
    pub name: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Deserialize)]
pub struct AnalysisConfig {
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub encoding: HashMap<String, String>,
    #[serde(default)]
    pub java: JavaConfig,
    /// Number of SQL files parsed per memory chunk. Smaller = lower peak memory.
    /// Default: 100. Upper bound: 100 (set lower only).
    #[serde(default = "default_sql_chunk_size")]
    pub sql_chunk_size: usize,
    /// Files per planned build shard (issue #202 §11.4-1, Tier 5a window).
    /// 5a-1: drives only the `shard_plan` / `shard_residency` telemetry bills;
    /// the build stays monolithic. Unset = `runtime::DEFAULT_BUILD_SHARD_FILES`.
    #[serde(default)]
    pub build_shard_files: Option<usize>,
    /// Additionally flush the parsed skeleton (per-shard node blocks, one
    /// global edge block) and the sorted symbol runs into a transient shard
    /// container next to the store (issue #202 §11.4-1, Tier 5a-2), and run
    /// the resolve post-pass on disk-resident sorted runs instead of the four
    /// RAM indexes (Tier 5a-3). Default-on since 5a-3: the RAM graph is still
    /// the build's source of truth, so the flush currently costs I/O and buys
    /// determinism ground for the release path; the final store stays
    /// byte-identical either way (twin tests). Set `shard_build = false` to
    /// keep the pure-RAM build.
    #[serde(default = "default_shard_build_on")]
    pub shard_build: bool,
    /// Column names whose literal values `codeweb columns --format seed-hints`
    /// enumerates as `discriminator_values` (#181). Empty by default: codeweb has
    /// no built-in domain knowledge, so a project opts in explicitly.
    ///
    /// ```toml
    /// [analysis]
    /// discriminator_columns = ["operation_no"]
    /// ```
    #[serde(default)]
    pub discriminator_columns: Vec<String>,
}

fn default_sql_chunk_size() -> usize {
    100
}

fn default_shard_build_on() -> bool {
    true
}

// Kept in lockstep with `default_shard_build_on`: a missing `[analysis]`
// section must mean the same thing as an empty one (issue #202 5a-3 default-on).
impl Default for AnalysisConfig {
    fn default() -> Self {
        Self {
            paths: Vec::new(),
            exclude: Vec::new(),
            encoding: HashMap::new(),
            java: JavaConfig::default(),
            sql_chunk_size: default_sql_chunk_size(),
            build_shard_files: None,
            shard_build: default_shard_build_on(),
            discriminator_columns: Vec::new(),
        }
    }
}

/// Java SQL extraction tuning.
///
/// ```toml
/// [analysis.java]
/// extra_sql_methods = ["doQuery", "runSql"]
/// extra_sql_var_patterns = ["QUERY", "CMD", "STMT"]
/// ```
#[derive(Debug, Default, Deserialize)]
pub struct JavaConfig {
    /// Additional method names whose first string argument is treated as SQL.
    /// Appended to ogsql-parser's built-in list (prepareStatement, createNativeQuery, etc.).
    #[serde(default)]
    pub extra_sql_methods: Vec<String>,

    /// Additional variable-name substrings (case-insensitive) that signal SQL content.
    /// The built-in pattern "SQL" is always active; these are appended to it.
    #[serde(default)]
    pub extra_sql_var_patterns: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct StoreConfig {
    #[serde(default = "default_store_path")]
    pub path: String,
    #[serde(default = "default_store_format")]
    pub format: StoreFormat,
}

fn default_store_path() -> String {
    ".codeweb/store.bincode".to_string()
}

fn default_store_format() -> StoreFormat {
    StoreFormat::Bincode
}

impl Default for StoreConfig {
    fn default() -> Self {
        Self {
            path: default_store_path(),
            format: default_store_format(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StoreFormat {
    Bincode,
    Json,
}

/// Lineage display tuning (flow/reference classification, issue #146).
///
/// ```toml
/// [lineage]
/// flow_min_overlap = 8      # absolute minimum column overlap for a flow source
/// flow_min_ratio = 0.15     # minimum overlap ratio of the target's written columns
/// ignore_columns = ["id", "curr_date"]
/// ```
#[derive(Debug, Deserialize)]
pub struct LineageConfig {
    /// Absolute minimum column overlap for a source edge to count as a flow source.
    /// Effective threshold is `min(target_cols, max(flow_min_overlap, ceil(target_cols × ratio)))`
    /// so narrow tables are not excluded by the absolute floor alone.
    #[serde(default = "default_flow_min_overlap")]
    pub flow_min_overlap: usize,
    /// Minimum overlap ratio of the target's written columns for a flow source.
    #[serde(default = "default_flow_min_ratio")]
    pub flow_min_ratio: f64,
    /// Column names excluded from overlap computation (project-wide same-name noise,
    /// e.g. `id`/`curr_date` present in nearly every table).
    #[serde(default)]
    pub ignore_columns: Vec<String>,
}

fn default_flow_min_overlap() -> usize {
    8
}

fn default_flow_min_ratio() -> f64 {
    0.15
}

impl Default for LineageConfig {
    fn default() -> Self {
        Self {
            flow_min_overlap: default_flow_min_overlap(),
            flow_min_ratio: default_flow_min_ratio(),
            ignore_columns: Vec::new(),
        }
    }
}

/// Escape `value` so it can be embedded in a TOML basic string (`"..."`).
///
/// The project name and analysis paths come from user/LLM input, so an
/// unescaped quote or backslash would produce an unparseable `codeweb.toml`.
fn escape_toml_basic_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => {
                out.push_str(&format!("\\u{:04X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

impl ProjectConfig {
    pub fn load(toml_content: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(toml_content)
    }

    pub fn default_template(name: &str) -> String {
        Self::template_with_paths(name, &[".".to_string()])
    }

    pub fn template_with_paths(name: &str, paths: &[String]) -> String {
        let paths_toml = paths
            .iter()
            .map(|p| format!("\"{}\"", escape_toml_basic_string(p)))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            r#"[project]
name = "{}"

[analysis]
paths = [{}]
# exclude = ["**/test/**", "**/generated/**"]
# sql_chunk_size = 100
# Files per planned build shard (Tier 5a window); unset uses the built-in default.
# build_shard_files = {shard_files}
# Flush per-shard skeleton + symbol runs and resolve from disk runs (Tier 5a-2/5a-3).
# shard_build = true
# Columns whose literal values `columns --format seed-hints` enumerates as
# discriminator_values, e.g. discriminator_columns = ["operation_no"]
# discriminator_columns = []

# [analysis.java]
# extra_sql_methods = []
# extra_sql_var_patterns = []

[store]
path = ".codeweb/store.bincode"
format = "bincode"

# [lineage]
# flow_min_overlap = 8
# flow_min_ratio = 0.15
# ignore_columns = []
"#,
            escape_toml_basic_string(name),
            paths_toml,
            shard_files = super::runtime::DEFAULT_BUILD_SHARD_FILES
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discriminator_columns_default_to_empty() {
        let config = ProjectConfig::load("[project]\nname = \"p\"\n").expect("parse");
        assert!(
            config.analysis.discriminator_columns.is_empty(),
            "codeweb ships no built-in discriminator column"
        );
    }

    #[test]
    fn discriminator_columns_are_read_from_analysis() {
        let config = ProjectConfig::load(
            "[project]\nname = \"p\"\n\n[analysis]\ndiscriminator_columns = [\"operation_no\", \"biz_type\"]\n",
        )
        .expect("parse");
        assert_eq!(
            config.analysis.discriminator_columns,
            vec!["operation_no".to_string(), "biz_type".to_string()]
        );
    }

    #[test]
    fn template_mentions_discriminator_columns() {
        assert!(
            ProjectConfig::default_template("p").contains("discriminator_columns"),
            "the generated codeweb.toml should document the new setting"
        );
    }

    #[test]
    fn build_shard_files_defaults_to_none_and_is_read_from_analysis() {
        let absent = ProjectConfig::load("[project]\nname = \"p\"\n").expect("parse");
        assert_eq!(
            absent.analysis.build_shard_files, None,
            "an unset knob must stay distinguishable from an explicit value"
        );
        let set =
            ProjectConfig::load("[project]\nname = \"p\"\n\n[analysis]\nbuild_shard_files = 250\n")
                .expect("parse");
        assert_eq!(set.analysis.build_shard_files, Some(250));
    }

    #[test]
    fn template_mentions_build_shard_files() {
        assert!(
            ProjectConfig::default_template("p").contains("build_shard_files"),
            "the generated codeweb.toml should document the new setting"
        );
    }

    #[test]
    fn shard_build_defaults_on_since_5a3_and_is_read_from_analysis() {
        let absent = ProjectConfig::load("[project]\nname = \"p\"\n").unwrap();
        assert!(
            absent.analysis.shard_build,
            "5a-3 ships the knob default-on"
        );
        let off =
            ProjectConfig::load("[project]\nname = \"p\"\n\n[analysis]\nshard_build = false\n")
                .unwrap();
        assert!(!off.analysis.shard_build, "explicit false keeps pure-RAM");
        let set =
            ProjectConfig::load("[project]\nname = \"p\"\n\n[analysis]\nshard_build = true\n")
                .unwrap();
        assert!(set.analysis.shard_build);
    }

    #[test]
    fn template_mentions_shard_build() {
        assert!(
            ProjectConfig::default_template("p").contains("# shard_build = true"),
            "the generated codeweb.toml must document the default-on knob"
        );
    }

    #[test]
    fn template_interpolates_the_default_shard_window() {
        // Note #1 from PR #217 review: the template must track
        // `DEFAULT_BUILD_SHARD_FILES` instead of a second literal.
        assert!(
            ProjectConfig::default_template("p").contains(&format!(
                "# build_shard_files = {}",
                crate::project::runtime::DEFAULT_BUILD_SHARD_FILES
            )),
            "template default must be interpolated from the runtime constant"
        );
    }
}
