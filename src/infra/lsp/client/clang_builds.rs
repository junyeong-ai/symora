//! Having clangd index every build of a tree.
//!
//! clangd finds the uses in the files it has indexed, and it indexes the files
//! a compilation database lists once it has looked for the build of one of
//! them. Left alone, its answer lacks every build no file was opened of, so one
//! of each is.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::Value;

use super::{GivenProjects, LspClient};
use crate::error::LspError;
use crate::infra::file_filter::{FileFilter, has_extension};
use crate::infra::lsp::protocol::FileChangeType;
use crate::infra::lsp::watch::{FileChange, PathKind};
use crate::models::lsp::{IndexingDegradation, path_to_uri};
use crate::models::symbol::Language;

/// Where clangd looks for a build in a directory and in each one above it.
const DATABASES: [&str; 2] = ["compile_commands.json", "build/compile_commands.json"];

/// The files that say how clangd reads a source.
const SETTINGS: [&str; 3] = ["compile_commands.json", "compile_flags.txt", ".clangd"];

/// The name clangd gives itself.
pub(super) const CLANGD: &str = "clangd";

const PROGRESS_TOKEN: &str = "backgroundIndexProgress";

/// How long a question waits for the index before it is answered from what
/// there is of it.
const INDEX_WAIT: Duration = Duration::from_secs(8);

/// How long clangd is given to start on the first build it finds. One it cannot
/// read, or a clangd told not to index, starts nothing.
const START_WAIT: Duration = Duration::from_secs(1);

/// How long the index rests between two builds opened together.
const REST: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct BackgroundIndex {
    has_started: bool,
    is_running: bool,
}

#[derive(Default)]
pub(super) struct ClangBuilds {
    /// Counts the changes to which files are the project's source.
    changes: AtomicU64,
    index: tokio::sync::watch::Sender<BackgroundIndex>,
    opened: tokio::sync::Mutex<Opened>,
}

#[derive(Default)]
struct Opened {
    /// [`ClangBuilds::changes`] when the sources were listed.
    at: Option<u64>,
    /// A source file of each directory that holds one.
    sources: BTreeMap<PathBuf, PathBuf>,
    databases: HashSet<PathBuf>,
}

impl ClangBuilds {
    pub(super) fn outdate(&self) {
        self.changes.fetch_add(1, Ordering::AcqRel);
    }

    pub(super) fn observe_progress(&self, params: &Value) {
        if params.get("token").and_then(Value::as_str) != Some(PROGRESS_TOKEN) {
            return;
        }
        let is_running = match params.pointer("/value/kind").and_then(Value::as_str) {
            Some("begin") => true,
            Some("end") => false,
            _ => return,
        };
        self.index.send_replace(BackgroundIndex {
            has_started: true,
            is_running,
        });
    }
}

/// Whether any of `changes` is to a source file or to how one is read, or took
/// a directory that may have held one. What went away unsaid to be a file or a
/// directory is taken for a file where its name has an extension: a build
/// renames what it writes into place.
pub(super) fn concern_sources(changes: &[FileChange]) -> bool {
    changes.iter().any(|change| {
        let is_setting = (change.path.file_name())
            .is_some_and(|name| SETTINGS.iter().any(|setting| name == *setting));
        let is_directory = match change.kind {
            PathKind::File => false,
            PathKind::Directory => true,
            PathKind::Unknown => change.path.extension().is_none(),
        };
        is_setting
            || has_extension(&change.path, Language::Cpp.extensions())
            || (is_directory && change.change == FileChangeType::Deleted)
    })
}

/// The database clangd reads the build of a file in `directory` from.
fn database_of(directory: &Path, known: &mut HashMap<PathBuf, Option<PathBuf>>) -> Option<PathBuf> {
    if let Some(known) = known.get(directory) {
        return known.clone();
    }
    let database = DATABASES
        .iter()
        .map(|name| directory.join(name))
        .find(|database| database.is_file())
        .or_else(|| database_of(directory.parent()?, known));
    known.insert(directory.to_path_buf(), database.clone());
    database
}

impl LspClient {
    /// Have clangd index every build of the workspace, and wait for it. Any
    /// other server is given nothing.
    pub async fn index_builds(&self) -> Result<GivenProjects, LspError> {
        if self.server_name().await.as_deref() != Some(CLANGD) {
            return Ok(GivenProjects::default());
        }
        let mut index = self.clang_builds.index.subscribe();
        let has_opened = self.open_builds().await?;
        let rests = async {
            if has_opened {
                let started = index.wait_for(|index| index.has_started);
                let _ = tokio::time::timeout(START_WAIT, started).await;
            }
            loop {
                let _ = index.wait_for(|index| !index.is_running).await;
                if !has_opened {
                    break;
                }
                let resumed = index.wait_for(|index| index.is_running);
                if tokio::time::timeout(REST, resumed).await.is_err() {
                    break;
                }
            }
        };
        let limit = crate::infra::deadline::expires_at(INDEX_WAIT);
        let end = limit.unwrap_or(tokio::time::Instant::now() + INDEX_WAIT);
        let rested = tokio::time::timeout_at(end, rests).await;
        Ok(GivenProjects {
            waited: rested.is_err().then_some(IndexingDegradation::TimedOut),
            left_out: Vec::new(),
        })
    }

    /// Open a file of each build none was opened of; whether there was any.
    async fn open_builds(&self) -> Result<bool, LspError> {
        let mut opened = self.clang_builds.opened.lock().await;
        let changes = self.clang_builds.changes.load(Ordering::Acquire);
        if opened.at != Some(changes) || !self.file_watching {
            let files = FileFilter::new(&self.root)
                .discover_files(Language::Cpp.extensions())
                .files;
            opened.sources = files
                .into_iter()
                .filter_map(|file| Some((file.parent()?.to_path_buf(), file)))
                .collect();
            opened.at = Some(changes);
        }
        let mut known = HashMap::new();
        let builds: BTreeMap<PathBuf, PathBuf> = opened
            .sources
            .iter()
            .filter_map(|(directory, file)| {
                Some((database_of(directory, &mut known)?, file.clone()))
            })
            .filter(|(database, _)| !opened.databases.contains(database))
            .collect();
        let mut has_opened = false;
        for (database, file) in builds {
            let Ok(content) = tokio::fs::read_to_string(&file).await else {
                continue;
            };
            self.sync_document(&path_to_uri(&file), &content).await?;
            opened.databases.insert(database);
            has_opened = true;
        }
        Ok(has_opened)
    }
}
