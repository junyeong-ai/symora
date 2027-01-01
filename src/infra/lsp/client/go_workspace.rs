//! Joining the Go modules of a tree in gopls.
//!
//! gopls answers about a file from the module that holds it and the ones that
//! module builds against. What uses the module is searched only where a
//! `go.work` joins the two. Where none is in effect, one is written outside
//! the tree and gopls is told to read it. It joins the modules questions were
//! asked about and those that use them, and no other: gopls loads every
//! module it joins, and one that contradicts another leaves gopls without any.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

use super::{GivenProjects, LspClient};
use crate::error::LspError;
use crate::infra::go_modules::{GoCommand, GoModule, GoModules, MANIFEST, workspace_of};
use crate::infra::lsp::configuration::{CONFIGURATION_METHOD, ServerConfiguration};
use crate::infra::lsp::watch::{FileChange, PathKind};

/// The section gopls asks for, by the name it gives itself.
pub(super) const GOPLS: &str = "gopls";

/// The most modules joined.
const MAX_JOINED_MODULES: usize = 20;

#[derive(Default)]
pub(super) struct JoinedModules {
    /// Counts the changes that can alter which modules the tree holds.
    changes: AtomicU64,
    workspace: tokio::sync::Mutex<Option<Workspace>>,
}

struct Workspace {
    /// [`JoinedModules::changes`] when the modules were read.
    at: u64,
    modules: Arc<GoModules>,
    /// What the user's own `go.work` around a module joins, `None` where there
    /// is none.
    around: HashMap<PathBuf, Option<BTreeSet<PathBuf>>>,
    joined: BTreeSet<PathBuf>,
    /// Those `go` does not accept beside them.
    refused: BTreeSet<PathBuf>,
    /// The text gopls reads, empty where it was given none.
    text: String,
    /// Holds a file for each text there was: gopls reads the workspace again
    /// when it is told another file, and not when the file changes.
    files: Option<tempfile::TempDir>,
    written: usize,
}

impl JoinedModules {
    pub(super) fn outdate(&self) {
        self.changes.fetch_add(1, Ordering::AcqRel);
    }

    pub(super) fn note(&self, changes: &[FileChange]) {
        let concerns = |change: &FileChange| {
            change.kind != PathKind::File
                || (change.path.file_name())
                    .is_some_and(|name| name == MANIFEST || name == "go.work")
        };
        if changes.iter().any(concerns) {
            self.outdate();
        }
    }
}

impl Workspace {
    fn text_of(&self, joined: &BTreeSet<PathBuf>) -> String {
        let modules: Vec<&GoModule> = joined
            .iter()
            .filter_map(|directory| self.modules.at(directory))
            .collect();
        match modules.is_empty() {
            true => String::new(),
            false => workspace_of(&modules),
        }
    }

    /// Write `text` where gopls has not read one from; `None` where `go`
    /// refuses it.
    async fn write(&mut self, go: &GoCommand, text: &str) -> std::io::Result<Option<PathBuf>> {
        let files = match self.files.take() {
            Some(files) => files,
            None => tempfile::tempdir()?,
        };
        self.written += 1;
        let file = files.path().join(format!("{}.work", self.written));
        tokio::fs::write(&file, text).await?;
        let go = go.in_workspace(&file);
        let listed = go.run(files.path(), &["list", "-m"]).await;
        self.files = Some(files);
        Ok(listed.is_some().then_some(file))
    }
}

impl LspClient {
    /// Whether the server, asked about a symbol, answers for the files of one
    /// build.
    pub async fn answers_for_one_build(&self) -> bool {
        self.server_name().await.as_deref() == Some(GOPLS)
    }

    /// Have gopls join the module of `file` with those that use it.
    pub(super) async fn join_modules(&self, file: &Path) -> Result<GivenProjects, LspError> {
        let mut workspace = self.joined_modules.workspace.lock().await;
        let go = self.go_command();
        let workspace = self.read_modules(&mut workspace, &go).await?;
        let modules = Arc::clone(&workspace.modules);
        let Some(own) = modules.of(file) else {
            return Ok(GivenProjects::default());
        };
        let using = modules.using(own);
        if using.is_empty() {
            return Ok(GivenProjects::default());
        }
        let around = match workspace.around.get(&own.directory) {
            Some(known) => known.clone(),
            None => {
                let around = go.joined_around(&own.directory).await;
                (workspace.around).insert(own.directory.clone(), around.clone());
                around
            }
        };
        let joined = match around {
            Some(joined) => {
                if !workspace.text.is_empty() {
                    workspace.joined.clear();
                    workspace.text.clear();
                    self.read_workspace_from("").await?;
                }
                joined
            }
            None => {
                self.join(workspace, &go, own, &using).await?;
                match workspace.joined.contains(&own.directory) {
                    true => workspace.joined.clone(),
                    false => BTreeSet::new(),
                }
            }
        };
        let left_out = using
            .iter()
            .map(|module| module.directory.clone())
            .filter(|directory| !joined.contains(directory))
            .collect();
        Ok(GivenProjects {
            waited: None,
            left_out,
        })
    }

    /// Add `own` and as many of `using` as `go` accepts together.
    async fn join(
        &self,
        workspace: &mut Workspace,
        go: &GoCommand,
        own: &GoModule,
        using: &[&GoModule],
    ) -> Result<(), LspError> {
        let mut adding: Vec<PathBuf> = std::iter::once(own)
            .chain(using.iter().copied())
            .filter(|module| !module.is_vendored())
            .map(|module| module.directory.clone())
            .filter(|directory| !workspace.joined.contains(directory))
            .filter(|directory| !workspace.refused.contains(directory))
            .collect();
        adding.truncate(MAX_JOINED_MODULES.saturating_sub(workspace.joined.len()));
        if adding.is_empty() {
            return Ok(());
        }
        let mut read_from = None;
        let one_by_one = adding.iter().map(|directory| vec![directory.clone()]);
        for added in std::iter::once(adding.clone()).chain(one_by_one) {
            let mut joined = workspace.joined.clone();
            joined.extend(added);
            let text = workspace.text_of(&joined);
            if let Some(file) = workspace.write(go, &text).await? {
                (workspace.joined, workspace.text) = (joined, text);
                read_from = Some(file);
            }
            if adding.iter().all(|added| workspace.joined.contains(added)) {
                break;
            }
        }
        let refused = adding
            .into_iter()
            .filter(|added| !workspace.joined.contains(added));
        workspace.refused.extend(refused);
        match read_from {
            Some(file) => self.read_workspace_from(&file.display().to_string()).await,
            None => Ok(()),
        }
    }

    /// The tree's modules and what is joined of them, read again after a
    /// change to a manifest.
    async fn read_modules<'a>(
        &self,
        workspace: &'a mut Option<Workspace>,
        go: &GoCommand,
    ) -> Result<&'a mut Workspace, LspError> {
        let changes = self.joined_modules.changes.load(Ordering::Acquire);
        let is_current = (workspace.as_ref())
            .is_some_and(|workspace| workspace.at == changes && self.file_watching);
        if !is_current {
            let modules = Arc::new(GoModules::read(&self.root, go).await);
            let mut current = match workspace.take() {
                Some(before) => Workspace {
                    at: changes,
                    modules,
                    around: HashMap::new(),
                    refused: BTreeSet::new(),
                    ..before
                },
                None => Workspace {
                    at: changes,
                    modules,
                    around: HashMap::new(),
                    joined: BTreeSet::new(),
                    refused: BTreeSet::new(),
                    text: String::new(),
                    files: None,
                    written: 0,
                },
            };
            let modules = Arc::clone(&current.modules);
            (current.joined).retain(|directory| modules.at(directory).is_some());
            let text = current.text_of(&current.joined);
            if text != current.text {
                let file = match text.is_empty() {
                    true => None,
                    false => current.write(go, &text).await?,
                };
                match file {
                    Some(file) => {
                        current.text = text;
                        self.read_workspace_from(&file.display().to_string())
                            .await?;
                    }
                    None => {
                        current.joined.clear();
                        current.text.clear();
                        self.read_workspace_from("").await?;
                    }
                }
            }
            *workspace = Some(current);
        }
        Ok(workspace.as_mut().expect("the workspace was just read"))
    }

    /// Have gopls read `file` as its `go.work`, or look for one itself where
    /// it is empty.
    async fn read_workspace_from(&self, file: &str) -> Result<(), LspError> {
        let mut options = self.gopls_options();
        options["env"]["GOWORK"] = file.into();
        *self.settings.write().await = Some(serde_json::json!({ GOPLS: options }));
        self.notify(
            CONFIGURATION_METHOD,
            Some(serde_json::json!({ "settings": null })),
        )
        .await
    }

    fn gopls_options(&self) -> Value {
        ServerConfiguration::resolve(self.language, &self.root, &self.config).settings
    }

    /// The `go` command gopls runs: its process has the environment the user
    /// gives the server, and `go` that of its `env` option too.
    fn go_command(&self) -> GoCommand {
        let server = self.config.servers.get(self.language.lsp_id());
        let mut environment = server
            .and_then(|server| server.env.clone())
            .unwrap_or_default();
        let options = self.gopls_options();
        let own = options.get("env").and_then(Value::as_object);
        for (name, value) in own.into_iter().flatten() {
            if let Some(value) = value.as_str() {
                environment.insert(name.clone(), value.to_string());
            }
        }
        GoCommand(environment)
    }
}
