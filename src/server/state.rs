use std::path::PathBuf;
use std::sync::Arc;

use codeweb::graph::store::GraphStore;
use codeweb::graph::CodeGraph;
use codeweb::project::Project;

#[derive(Clone)]
pub struct AppState {
    #[allow(dead_code)]
    project_name: String,
    project_root: PathBuf,
    store: Arc<GraphStore>,
}

impl AppState {
    pub fn new(mut project: Project) -> Self {
        let name = project.name().to_string();
        let root = project.root().to_path_buf();
        let mut store = project
            .take_store()
            .unwrap_or_else(|| GraphStore::new(&name));
        store.ensure_consistency_with_progress();
        Self {
            project_name: name,
            project_root: root,
            store: Arc::new(store),
        }
    }

    #[allow(dead_code)]
    pub fn from_store(store: GraphStore, root: PathBuf) -> Self {
        let name = store.project_name.clone();
        Self {
            project_name: name,
            project_root: root,
            store: Arc::new(store),
        }
    }

    pub fn store(&self) -> &GraphStore {
        &self.store
    }

    pub fn graph(&self) -> &CodeGraph {
        self.store.graph()
    }

    #[allow(dead_code)]
    pub fn project_name(&self) -> &str {
        &self.project_name
    }

    pub fn project_root(&self) -> &PathBuf {
        &self.project_root
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// 5b-2 Red (§11.5-2): `codeweb serve` boot answers the banner counts from
    /// the resident layers; the graph decodes only when a query needs node
    /// payloads — and then exactly once for every later query.
    #[test]
    fn should_boot_serve_state_without_decoding_the_graph() {
        let tmpdir = tempfile::tempdir().unwrap();
        fs::write(
            tmpdir.path().join("p.sql"),
            "CREATE OR REPLACE PROCEDURE s.p_caller() AS $$\nBEGIN\n    CALL s.p_target();\nEND;\n$$ LANGUAGE plpgsql;\n",
        )
        .unwrap();
        let mut proj = Project::init_at(tmpdir.path(), &[PathBuf::from(".")], "boot").unwrap();
        proj.analyze().unwrap();

        let state = AppState::new(proj).unwrap();
        assert!(
            !state.is_decoded(),
            "serve boot must not hydrate the store on the load side"
        );
        assert!(state.node_count() > 0);
        let edges = state.edge_count();
        let store = state.try_store().unwrap();
        assert_eq!(store.graph().node_count(), state.node_count());
        assert_eq!(store.graph().edge_count(), edges);
        assert!(state.is_decoded(), "first payload touch decodes once");
    }
}
