//! Linking the Cargo workspaces of a tree in rust-analyzer.
//!
//! rust-analyzer loads one manifest, the nearest at or above its root, or else
//! those of the directories just below, and reports itself ready: a crate that
//! workspace leaves out is not analyzed, and its uses of the others are
//! missing from an answer that reads as whole. It takes a list of manifests in
//! place of that one, also while it runs. So the workspaces a question is about
//! are added to the list when it is asked, and no other: one that cannot be
//! resolved, as a test fixture may not, leaves the server unhealthy and every
//! answer of it unconfirmed.
//!
//! A list the user configures, or a `rust-project.json`, is left as it is.
//!
//! It asks to be told of changes in the crates it holds, so a crate that appears beside
//! them it reads only when it is asked to read the workspace again. It is asked for no
//! other: a second reading right after its own drops what the first one found (1.101.0).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::Value;

use super::diagnostic_pull::PROJECT_METHOD;
use super::{GivenProjects, IndexingEvent, LspClient, ProjectScope};
use crate::error::LspError;
use crate::infra::cargo_workspaces::{CargoWorkspace, CargoWorkspaces, MANIFEST, manifests};
use crate::infra::lsp::configuration::{CONFIGURATION_METHOD, RUST_ANALYZER};
use crate::infra::lsp::protocol::FileChangeType;
use crate::infra::lsp::watch::{FileChange, PathKind};
use crate::models::lsp::{IndexingDegradation, path_to_uri};
use crate::models::symbol::Language;

/// The most workspaces added to the one rust-analyzer finds by itself. Each
/// has its own dependencies, which the server analyzes apart.
const MAX_LINKED_WORKSPACES: usize = 20;

const LINKED_PROJECTS: &str = "linkedProjects";

const CRATES_ASKED_AT_ONCE: usize = 64;

/// How long the server is given to load a linked workspace before it is asked
/// again whether it has.
const LOAD_CHECK_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Default)]
pub(super) struct LinkedProjects {
    /// Counts the changes that can alter which workspaces the tree holds.
    changes: AtomicU64,
    /// Counts the manifests that appeared where the server watches nothing, and those of
    /// them it has read.
    appeared: AtomicU64,
    read: AtomicU64,
    links: tokio::sync::Mutex<Option<Links>>,
}

struct Links {
    /// [`LinkedProjects::changes`] when the workspaces were read.
    at: u64,
    workspaces: Arc<CargoWorkspaces>,
    /// The manifests rust-analyzer finds by itself.
    found: Vec<PathBuf>,
    linked: Vec<PathBuf>,
    /// A source file of each linked workspace the server has not named the
    /// project of yet.
    loading: Vec<PathBuf>,
}

impl LinkedProjects {
    pub(super) fn outdate(&self) {
        self.changes.fetch_add(1, Ordering::AcqRel);
    }

    pub(super) fn note(&self, changes: &[FileChange], is_watched: impl Fn(&FileChange) -> bool) {
        let concerns =
            |change: &FileChange| change.kind != PathKind::File || change.path.ends_with(MANIFEST);
        if changes.iter().any(concerns) {
            self.outdate();
        }
        let appears = |change: &FileChange| {
            change.change == FileChangeType::Created
                && change.path.ends_with(MANIFEST)
                && !is_watched(change)
        };
        if changes.iter().any(appears) {
            self.appeared.fetch_add(1, Ordering::AcqRel);
        }
    }
}

impl Links {
    fn has(&self, workspace: &CargoWorkspace) -> bool {
        self.linked.contains(&workspace.manifest)
            || self.found.iter().any(|manifest| workspace.holds(manifest))
    }
}

/// The manifests rust-analyzer finds from `root` by itself, as its
/// `ProjectManifest::discover` does.
fn found_from(root: &Path) -> Vec<PathBuf> {
    let above = root
        .ancestors()
        .map(|directory| directory.join(MANIFEST))
        .find(|manifest| manifest.is_file());
    if let Some(manifest) = above {
        return vec![manifest];
    }
    std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path().join(MANIFEST))
        .filter(|manifest| manifest.is_file())
        .collect()
}

impl LspClient {
    /// Have rust-analyzer load the workspaces of `scope` around `file`, and
    /// wait for it.
    pub(super) async fn link_projects(
        &self,
        file: &Path,
        scope: ProjectScope,
    ) -> Result<GivenProjects, LspError> {
        let mut links = self.linked_projects.links.lock().await;
        let Some(links) = self.read_links(&mut links).await? else {
            return Ok(GivenProjects::default());
        };
        let workspaces = Arc::clone(&links.workspaces);
        let read = match scope {
            ProjectScope::Own => workspaces.of(file).into_iter().collect(),
            ProjectScope::Using => workspaces.using(file),
        };
        let mut left_out = Vec::new();
        let mut added = false;
        for workspace in read {
            if links.has(workspace) {
                continue;
            }
            if links.linked.len() == MAX_LINKED_WORKSPACES {
                left_out.extend(workspace.package_directories());
                continue;
            }
            links.linked.push(workspace.manifest.clone());
            links.loading.push(workspace.source.clone());
            added = true;
        }
        if added {
            self.send_links(links).await?;
        }
        Ok(GivenProjects {
            waited: self.await_linked(links).await?,
            left_out,
        })
    }

    /// The directories of the packages rust-analyzer does not load.
    pub async fn unlinked_packages(&self) -> Result<Vec<PathBuf>, LspError> {
        let mut links = self.linked_projects.links.lock().await;
        let Some(links) = self.read_links(&mut links).await? else {
            return Ok(Vec::new());
        };
        Ok(links
            .workspaces
            .iter()
            .filter(|workspace| !links.has(workspace))
            .flat_map(CargoWorkspace::package_directories)
            .collect())
    }

    /// Whether the server, asked about a file several crates hold, answers for
    /// one of them.
    pub async fn answers_for_one_crate(&self) -> bool {
        self.server_name().await.as_deref() == Some(RUST_ANALYZER)
    }

    /// Whether more than one workspace may build the package of `file`: known
    /// of those symora links, and assumed of projects the user names.
    pub async fn may_be_in_several_workspaces(&self, file: &Path) -> Result<bool, LspError> {
        let mut links = self.linked_projects.links.lock().await;
        Ok(match self.read_links(&mut links).await? {
            Some(links) => links.workspaces.using(file).len() > 1,
            None => true,
        })
    }

    /// The directories whose source can use what any of `files` declares: the
    /// whole tree where its packages are not known.
    pub async fn packages_using(&self, files: &HashSet<PathBuf>) -> Result<Vec<PathBuf>, LspError> {
        let mut links = self.linked_projects.links.lock().await;
        let links = self.read_links(&mut links).await?;
        let packages: Vec<PathBuf> = links
            .iter()
            .flat_map(|links| {
                links
                    .workspaces
                    .packages_using(files.iter().map(PathBuf::as_path))
            })
            .map(Path::to_path_buf)
            .collect();
        Ok(match packages.is_empty() {
            true => vec![self.root.clone()],
            false => packages,
        })
    }

    /// Those of `files` that are in no crate the server reads.
    pub async fn in_no_crate(&self, files: Vec<PathBuf>) -> Result<Vec<PathBuf>, LspError> {
        if !self.answers_for_one_crate().await {
            return Ok(Vec::new());
        }
        let mut crateless = Vec::new();
        for asked in files.chunks(CRATES_ASKED_AT_ONCE) {
            let projects = asked.iter().map(|file| self.manifest_of(file));
            let projects = futures::future::try_join_all(projects).await?;
            let without = asked.iter().zip(projects).filter(|(_, own)| own.is_none());
            crateless.extend(without.map(|(file, _)| file.clone()));
        }
        Ok(crateless)
    }

    /// Whether `file` is a Rust one in no crate the server reads, of which it says
    /// nothing.
    pub async fn reads_no_crate_with(&self, file: &Path) -> Result<bool, LspError> {
        Ok(Language::from_path(file) == Language::Rust
            && !self.in_no_crate(vec![file.to_path_buf()]).await?.is_empty())
    }

    /// The manifest of the package `file` is in, as the server names it.
    async fn manifest_of(&self, file: &Path) -> Result<Option<Value>, LspError> {
        let document = serde_json::json!({ "textDocument": { "uri": path_to_uri(file) } });
        match self.request(PROJECT_METHOD, Some(document)).await {
            // It says so, by no code of its own, of a file it has not read.
            Err(LspError::ServerError { message, .. }) if message.starts_with("file not found") => {
                Ok(None)
            }
            answer => answer,
        }
    }

    /// Have the server read the crates that appeared where it watches nothing.
    async fn read_added_crates(&self) -> Result<(), LspError> {
        let appeared = self.linked_projects.appeared.load(Ordering::Acquire);
        if self.linked_projects.read.load(Ordering::Acquire) != appeared {
            self.apply_indexing_event(IndexingEvent::ServerBusy);
            (self.request::<Value>("rust-analyzer/reloadWorkspace", None)).await?;
            (self.linked_projects.read).store(appeared, Ordering::Release);
        }
        Ok(())
    }

    /// The tree's workspaces and what is linked of them, read again after a
    /// change to a manifest; `None` where nothing is to be linked.
    async fn read_links<'a>(
        &self,
        links: &'a mut Option<Links>,
    ) -> Result<Option<&'a mut Links>, LspError> {
        if !self.answers_for_one_crate().await {
            return Ok(None);
        }
        self.read_added_crates().await?;
        if !self.chooses_projects() {
            return Ok(None);
        }
        let changes = self.linked_projects.changes.load(Ordering::Acquire);
        let is_current = links
            .as_ref()
            .is_some_and(|links| links.at == changes && self.file_watching);
        if !is_current {
            let found = found_from(&self.root);
            let mut all = manifests(&self.root);
            let is_one = found.len() < 2 && all.iter().all(|manifest| found.contains(manifest));
            let workspaces = match is_one {
                true => CargoWorkspaces::default(),
                false => {
                    all.extend(found.iter().cloned());
                    CargoWorkspaces::read(&self.root, all, &self.environment()).await
                }
            };
            let mut current = Links {
                at: changes,
                workspaces: Arc::new(workspaces),
                found,
                linked: Vec::new(),
                loading: Vec::new(),
            };
            if let Some(before) = links.take() {
                let stands = |manifest: &PathBuf| {
                    current
                        .workspaces
                        .iter()
                        .any(|workspace| workspace.manifest == *manifest)
                };
                let linked = before.linked.len();
                current.linked = before.linked.into_iter().filter(stands).collect();
                current.loading = before.loading;
                current.loading.retain(|source| source.is_file());
                if current.linked.len() < linked {
                    self.send_links(&current).await?;
                }
            }
            *links = Some(current);
        }
        Ok(links.as_mut())
    }

    /// Whether the projects are symora's to name.
    fn chooses_projects(&self) -> bool {
        let is_configured = self
            .rust_analyzer_options()
            .get(LINKED_PROJECTS)
            .and_then(Value::as_array)
            .is_some_and(|projects| !projects.is_empty());
        let describes_itself = ["rust-project.json", ".rust-project.json"]
            .iter()
            .any(|name| {
                self.root
                    .ancestors()
                    .any(|directory| directory.join(name).is_file())
            });
        !is_configured && !describes_itself
    }

    fn rust_analyzer_options(&self) -> Value {
        self.resolved_configuration()
            .settings
            .get(RUST_ANALYZER)
            .cloned()
            .unwrap_or_default()
    }

    async fn send_links(&self, links: &Links) -> Result<(), LspError> {
        let mut options = self.rust_analyzer_options();
        options[LINKED_PROJECTS] = links
            .found
            .iter()
            .chain(&links.linked)
            .map(|manifest| manifest.display().to_string())
            .collect();
        *self.settings.write().await = Some(serde_json::json!({ RUST_ANALYZER: options }));
        self.apply_indexing_event(IndexingEvent::ServerBusy);
        self.notify(
            CONFIGURATION_METHOD,
            Some(serde_json::json!({ "settings": null })),
        )
        .await
    }

    /// Wait until the server names a project for every linked workspace. Ready
    /// is not enough: it can be of the load that ran when the list was sent.
    async fn await_linked(
        &self,
        links: &mut Links,
    ) -> Result<Option<IndexingDegradation>, LspError> {
        let end = tokio::time::Instant::now() + self.config.indexing_wait(self.language);
        while let Some(source) = links.loading.last() {
            if let Some(degradation) = self.await_indexing_signal().await {
                return Ok(Some(degradation));
            }
            if self.manifest_of(source).await?.is_some() {
                links.loading.pop();
            } else if tokio::time::Instant::now() >= end {
                return Ok(Some(IndexingDegradation::TimedOut));
            } else {
                tokio::time::sleep(LOAD_CHECK_INTERVAL).await;
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_manifest_at_or_above_the_root_hides_those_below() {
        let dir = tempfile::tempdir().unwrap();
        for package in ["near", "deep/er"] {
            std::fs::create_dir_all(dir.path().join(package)).unwrap();
            std::fs::write(dir.path().join(package).join(MANIFEST), "").unwrap();
        }
        assert_eq!(found_from(dir.path()), [dir.path().join("near/Cargo.toml")]);
        let own = dir.path().join(MANIFEST);
        std::fs::write(&own, "").unwrap();
        assert_eq!(found_from(dir.path()), std::slice::from_ref(&own));
        assert_eq!(found_from(&dir.path().join("deep")), [own]);
    }
}
