use std::path::PathBuf;
use std::sync::Arc;

use codeweb::graph::store::GraphStore;
use codeweb::graph::store_serving::ServingStore;
use codeweb::project::Project;

#[derive(Clone)]
pub struct AppState {
    #[allow(dead_code)]
    project_name: String,
    project_root: PathBuf,
    store: Arc<ServingStore>,
}

impl AppState {
    /// Boot the serve state for a project: opens the store's resident view
    /// (issue #202 5b-2) — no GRAPH hydration on the load side.
    pub fn new(mut project: Project) -> codeweb::error::Result<Self> {
        let name = project.name().to_string();
        let root = project.root().to_path_buf();
        let store = Arc::new(project.load_serving_store()?);
        Ok(Self {
            project_name: name,
            project_root: root,
            store,
        })
    }

    #[allow(dead_code)]
    pub fn from_store(store: GraphStore, root: PathBuf) -> Self {
        let name = store.project_name.clone();
        Self {
            project_name: name,
            project_root: root,
            store: Arc::new(ServingStore::from_store(store)),
        }
    }

    /// The payload-capable handle; the lazy view decodes once on first call.
    pub fn try_store(&self) -> codeweb::error::Result<Arc<GraphStore>> {
        self.store.graph()
    }

    /// Startup answers — served from the resident layers, never a decode.
    pub fn node_count(&self) -> usize {
        self.store.node_count()
    }

    pub fn edge_count(&self) -> usize {
        self.store.edge_count()
    }

    #[cfg(test)]
    pub fn is_decoded(&self) -> bool {
        self.store.is_decoded()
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
