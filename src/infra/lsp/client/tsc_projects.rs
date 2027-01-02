//! Holding the projects of a workspace in a tsc server.
//!
//! tsc finds the uses of a symbol in the projects it has loaded and in no
//! other, and says nothing of the rest. It loads the project of a file it is
//! asked about, and drops one again when a document opens and none of its own
//! is open. Left alone, its answer about a symbol other projects use follows
//! from which files were asked about before. So one document of each project is
//! kept open, and every file no project includes, up to
//! [`MAX_HELD_DOCUMENTS`]; [`LspClient::hold_projects`] names the files beyond.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures::future::join_all;
use serde::Deserialize;

use super::LspClient;
use crate::error::LspError;
use crate::infra::file_filter::{FileFilter, has_extension};
use crate::infra::lsp::watch::{FileChange, PathKind};
use crate::models::lsp::{path_to_uri, uri_to_path};
use crate::models::symbol::Language;

const PROJECT_METHOD: &str = "custom/projectInfo";

/// The most documents kept open to hold projects. Each project held costs the
/// server its program's memory, some 80 MB in a workspace of 17.
const MAX_HELD_DOCUMENTS: usize = 50;

/// How many files are asked about at once.
const CONCURRENT_QUESTIONS: usize = 32;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectInfo {
    /// Empty for a file no configuration file includes.
    config_file_path: String,
}

#[derive(Default)]
pub(super) struct HeldProjects {
    /// Counts the changes that can move a file from one project to another, but for
    /// those of the sources ([`LspClient::sources_reshaped`]).
    changes: AtomicU64,
    last: tokio::sync::Mutex<Option<Held>>,
}

struct Held {
    /// The two counts of such changes when the projects were looked up.
    at: (u64, u64),
    beyond: Arc<Vec<PathBuf>>,
}

impl HeldProjects {
    pub(super) fn outdate(&self) {
        self.changes.fetch_add(1, Ordering::AcqRel);
    }

    /// Take note of changes on disk: a configuration file's, or a directory's that
    /// may have held one. What an editor wrote a file by way of is gone too, and has
    /// an extension.
    pub(super) fn note(&self, changes: &[FileChange]) {
        let concerns = |change: &FileChange| match change.kind {
            PathKind::Directory => true,
            PathKind::Unknown if change.path.extension().is_none() => true,
            PathKind::File | PathKind::Unknown => has_extension(&change.path, &["json"]),
        };
        if changes.iter().any(concerns) {
            self.outdate();
        }
    }
}

/// The extensions of the files a tsc server reads, whichever of its two
/// languages it serves.
pub(super) fn source_extensions() -> Vec<&'static str> {
    [Language::TypeScript, Language::JavaScript]
        .iter()
        .flat_map(|language| language.extensions().iter().copied())
        .collect()
}

/// Whether `directory` or one above it holds a file tsc reads a project from.
fn is_configured(directory: &Path, known: &mut HashMap<PathBuf, bool>) -> bool {
    if let Some(&known) = known.get(directory) {
        return known;
    }
    let configured = ["tsconfig.json", "jsconfig.json"]
        .iter()
        .any(|name| directory.join(name).is_file())
        || directory
            .parent()
            .is_some_and(|above| is_configured(above, known));
    known.insert(directory.to_path_buf(), configured);
    configured
}

impl LspClient {
    /// Whether the server searches the projects it has loaded and no other.
    pub async fn searches_loaded_projects(&self) -> bool {
        // tsc calls itself `typescript-go` before 7.1.
        matches!(
            self.server_name().await.as_deref(),
            Some("typescript" | "typescript-go")
        )
    }

    /// The configuration file of the project the server reads `file` in, which
    /// it loads to answer; `None` where no configuration file includes it, and
    /// the server then reads it only while it is open.
    pub async fn project_of(&self, file: &Path) -> Result<Option<String>, LspError> {
        let params = serde_json::json!({ "textDocument": { "uri": path_to_uri(file) } });
        let info: ProjectInfo = crate::infra::deadline::run(self.config.request_timeout(), async {
            self.exchange(PROJECT_METHOD, Some(params)).await
        })
        .await?;
        Ok(Some(info.config_file_path).filter(|path| !path.is_empty()))
    }

    /// Have the server hold the workspace's projects, and name the files whose
    /// project, or which themselves, it is not made to hold.
    ///
    /// The projects are looked up again only after a change that can move a
    /// file between them, or every time where no such change is reported.
    pub async fn hold_projects(&self) -> Result<Arc<Vec<PathBuf>>, LspError> {
        let mut last = self.held_projects.last.lock().await;
        self.refresh_drifted_overlays().await;
        let changes = (
            self.held_projects.changes.load(Ordering::Acquire),
            self.sources_reshaped().await,
        );
        if let Some(held) = last.as_ref()
            && held.at == changes
            && self.file_watching
        {
            return Ok(Arc::clone(&held.beyond));
        }
        let beyond = Arc::new(self.look_up_projects().await?);
        *last = Some(Held {
            at: changes,
            beyond: Arc::clone(&beyond),
        });
        Ok(beyond)
    }

    async fn look_up_projects(&self) -> Result<Vec<PathBuf>, LspError> {
        let mut held = HashSet::new();
        let pinned = self.document_cache.read().await.pinned();
        for uri in &pinned {
            let is_first = match self.project_of(&uri_to_path(uri)).await? {
                Some(project) => held.insert(project),
                None => false,
            };
            if !is_first {
                self.document_cache.write().await.unpin(uri);
            }
        }

        let files = FileFilter::new(&self.root)
            .discover_files(&source_extensions())
            .files;
        // Not asked about where nothing configures a project: the server would
        // build one of the file and all it imports to say that it has none.
        let mut configured = HashMap::new();
        let (files, mut loose): (Vec<PathBuf>, Vec<PathBuf>) =
            files.into_iter().partition(|file| {
                file.parent()
                    .is_some_and(|dir| is_configured(dir, &mut configured))
            });
        let mut beyond = Vec::new();
        for asked in files.chunks(CONCURRENT_QUESTIONS) {
            let projects = join_all(asked.iter().map(|file| self.project_of(file))).await;
            for (file, project) in asked.iter().zip(projects) {
                let Some(project) = project? else {
                    loose.push(file.clone());
                    continue;
                };
                if held.contains(&project) {
                    continue;
                }
                if held.len() == MAX_HELD_DOCUMENTS || !self.pin(file).await? {
                    beyond.push((file.clone(), project));
                    continue;
                }
                // Asked again: while the file was closed the answer could be
                // another project that reads it, which its being open does not
                // hold.
                match self.project_of(file).await? {
                    Some(own) if held.insert(own.clone()) => {}
                    own => {
                        let uri = path_to_uri(file);
                        self.document_cache.write().await.unpin(&uri);
                        if own.is_none() {
                            loose.push(file.clone());
                        }
                    }
                }
            }
        }
        let mut beyond: Vec<PathBuf> = beyond
            .into_iter()
            .filter(|(_, project)| !held.contains(project))
            .map(|(file, _)| file)
            .collect();
        let hold_loose = held.len() + loose.len() <= MAX_HELD_DOCUMENTS;
        for file in loose {
            if !hold_loose || !self.pin(&file).await? {
                beyond.push(file);
            }
        }
        beyond.sort();
        Ok(beyond)
    }

    /// Open `file` and keep it open whatever else is opened; `false` for one
    /// that cannot be read as text or is over the size cap.
    async fn pin(&self, file: &Path) -> Result<bool, LspError> {
        let is_oversized = tokio::fs::metadata(file)
            .await
            .is_ok_and(|metadata| metadata.len() > self.config.max_file_size_bytes);
        if is_oversized {
            return Ok(false);
        }
        let Ok(content) = tokio::fs::read_to_string(file).await else {
            return Ok(false);
        };
        let uri = path_to_uri(file);
        self.sync_document(&uri, &content).await?;
        self.document_cache.write().await.pin(&uri);
        Ok(true)
    }

    /// The files among `uris` the server no longer holds open.
    pub async fn closed_among(&self, uris: &[String]) -> Vec<PathBuf> {
        let cache = self.document_cache.read().await;
        uris.iter()
            .filter(|uri| !cache.docs.contains_key(*uri))
            .map(|uri| uri_to_path(uri))
            .collect()
    }
}
