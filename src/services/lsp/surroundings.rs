//! What may use a symbol in the repository around the directory a command runs in.
//!
//! A server reads the files below its root, and of those beyond only what a project
//! leads it to. A command run in a directory of a repository would otherwise answer that
//! nothing uses what the rest of the repository does, so the files there that may use
//! the symbol are told ([`LeftOutCause::OutsideRoot`]). They are told by their text:
//! only the server of a command run from the repository's top can name the uses.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::Mutex;

use super::LspService;
use super::projects::files_matching;
use super::traces::Traces;
use crate::error::LspError;
use crate::infra::ast::imported_words;
use crate::infra::git::{self, Tracked};
use crate::models::diagnostic::DiagnosticsReport;
use crate::models::lsp::*;
use crate::models::symbol::{Language, Location, Symbol};
use crate::services::source_scan::scan;

/// The files that import each word ([`imported_words`]).
type Importing = HashMap<String, Vec<PathBuf>>;

/// Tells with an answer of `inner` about a symbol's uses the files outside the root
/// that may hold more.
pub struct SurroundingsLspService {
    inner: Arc<dyn LspService + Send + Sync>,
    root: PathBuf,
    /// The top directory of the repository.
    top: PathBuf,
    /// The files of each language outside the root. They are read once: a command
    /// writes none of them.
    importing: Mutex<HashMap<Language, Arc<Importing>>>,
}

impl SurroundingsLspService {
    /// `inner`, as it is where no repository goes on above `root`.
    pub fn around(
        root: &Path,
        inner: Arc<dyn LspService + Send + Sync>,
    ) -> Arc<dyn LspService + Send + Sync> {
        match git::top_of(root).filter(|top| *top != root) {
            Some(top) => Arc::new(Self {
                inner,
                root: root.to_path_buf(),
                top: top.to_path_buf(),
                importing: Mutex::default(),
            }),
            None => inner,
        }
    }

    /// The files git tracks outside the root, where it tracks the root too: a
    /// repository that only happens to lie above holds nothing of it.
    fn tracked(&self) -> Option<Arc<Tracked>> {
        Some(Tracked::under(&self.top)).filter(|tracked| tracked.holds(&self.root))
    }

    fn is_outside(&self, file: &Path) -> bool {
        !file.starts_with(&self.root) && self.tracked().is_some_and(|tracked| tracked.holds(file))
    }

    /// `answer` about the symbol at a position, with the files outside the root that
    /// may use it, `named` by the server among them.
    async fn told<T>(
        &self,
        (file, line, column): (&Path, u32, u32),
        mut answer: Indexed<T>,
        named: BTreeSet<PathBuf>,
    ) -> Indexed<T> {
        let mut files = named;
        let asked = || Location::point(file.to_path_buf(), line, column);
        let declared = match self.inner.goto_definition(file, line, column).await {
            Ok(definition) => {
                let named = definition.data.map(|definition| definition.location);
                Some(named.unwrap_or_else(asked))
            }
            Err(error) if error.is_unsupported() => Some(asked()),
            // The answer stands, and which files outside it leaves out is not known.
            Err(error) => {
                tracing::warn!("what is asked about is not placed: {error}");
                answer.indexing = answer.indexing.max(Some(IndexingDegradation::Partial));
                None
            }
        };
        // What is declared elsewhere is asked about for its uses in this directory.
        let declared = declared.filter(|at| at.file.starts_with(&self.root));
        if let Some(declared) = declared {
            for part in &mut answer.left_out {
                if part.cause == LeftOutCause::NotSource {
                    files.extend(part.files.extract_if(.., |file| self.is_outside(file)));
                }
            }
            answer.left_out.retain(|part| !part.files.is_empty());
            files.extend(self.may_use(&declared).await);
        }
        let mut left_out = std::mem::take(&mut answer.left_out);
        if !files.is_empty() {
            left_out.push(LeftOut {
                files: files.into_iter().collect(),
                cause: LeftOutCause::OutsideRoot {
                    top: self.top.clone(),
                },
            });
        }
        answer.leaving_out(left_out)
    }

    /// The files outside the root that may use what is declared at `at`.
    async fn may_use(&self, at: &Location) -> Vec<PathBuf> {
        let Ok(content) = tokio::fs::read_to_string(&at.file).await else {
            return Vec::new();
        };
        let Some(traces) = Traces::of(at, &content, &self.root) else {
            return Vec::new();
        };
        let importing = self.importing(Language::from_path(&at.file)).await;
        let files: BTreeSet<PathBuf> = (traces.imported.iter())
            .filter_map(|word| importing.get(word))
            .flatten()
            .cloned()
            .collect();
        let files: Vec<PathBuf> = files.into_iter().collect();
        files_matching(&files, move |text| traces.are_spelled_in(text)).await
    }

    async fn importing(&self, language: Language) -> Arc<Importing> {
        // One server reads both.
        let alike = |language| match language {
            Language::JavaScript => Language::TypeScript,
            language => language,
        };
        let language = alike(language);
        let mut known = self.importing.lock().await;
        if let Some(importing) = known.get(&language) {
            return Arc::clone(importing);
        }
        let tracked = self.tracked().unwrap_or_default();
        let outside = tracked.files.iter().filter(|file| {
            !file.starts_with(&self.root) && alike(Language::from_path(file)) == language
        });
        let root = self.root.clone();
        let read = scan(
            outside.cloned().collect(),
            u64::MAX,
            crate::infra::deadline::current(),
            move |importing: &mut Importing, file, text| {
                for word in imported_words(file, text, Some(&root)) {
                    importing.entry(word).or_default().push(file.to_path_buf());
                }
            },
        )
        .await;
        let mut importing = Importing::new();
        for (word, files) in read.gathered.into_iter().flatten() {
            importing.entry(word).or_default().extend(files);
        }
        let importing = Arc::new(importing);
        known.insert(language, Arc::clone(&importing));
        importing
    }
}

#[async_trait]
impl LspService for SurroundingsLspService {
    async fn find_symbols(
        &self,
        file: &Path,
        options: FindSymbolsOptions,
    ) -> Result<Vec<Symbol>, LspError> {
        self.inner.find_symbols(file, options).await
    }

    async fn workspace_symbols(
        &self,
        query: &str,
        language: Language,
    ) -> Result<Indexed<Vec<Symbol>>, LspError> {
        self.inner.workspace_symbols(query, language).await
    }

    async fn find_references(
        &self,
        file: &Path,
        line: u32,
        column: u32,
    ) -> Result<Indexed<Vec<Location>>, LspError> {
        let answer = self.inner.find_references(file, line, column).await?;
        Ok((self.told((file, line, column), answer, BTreeSet::new())).await)
    }

    async fn goto_definition(
        &self,
        file: &Path,
        line: u32,
        column: u32,
    ) -> Result<Indexed<Option<Definition>>, LspError> {
        self.inner.goto_definition(file, line, column).await
    }

    async fn goto_type_definition(
        &self,
        file: &Path,
        line: u32,
        column: u32,
    ) -> Result<Indexed<Vec<Location>>, LspError> {
        self.inner.goto_type_definition(file, line, column).await
    }

    async fn find_implementations(
        &self,
        file: &Path,
        line: u32,
        column: u32,
    ) -> Result<Indexed<Vec<Location>>, LspError> {
        let answer = self.inner.find_implementations(file, line, column).await?;
        Ok((self.told((file, line, column), answer, BTreeSet::new())).await)
    }

    async fn hover(
        &self,
        file: &Path,
        line: u32,
        column: u32,
    ) -> Result<Indexed<Option<HoverInfo>>, LspError> {
        self.inner.hover(file, line, column).await
    }

    async fn diagnostics(&self, file: &Path) -> Result<DiagnosticsReport, LspError> {
        self.inner.diagnostics(file).await
    }

    async fn prepare_rename(
        &self,
        file: &Path,
        line: u32,
        column: u32,
    ) -> Result<Option<PrepareRenameResult>, LspError> {
        self.inner.prepare_rename(file, line, column).await
    }

    /// An edit of a file outside the root is not one this command can make.
    async fn rename(
        &self,
        file: &Path,
        line: u32,
        column: u32,
        new_name: &str,
    ) -> Result<Indexed<Option<RenameResult>>, LspError> {
        let mut answer = self.inner.rename(file, line, column, new_name).await?;
        let mut named = BTreeSet::new();
        if let Some(renamed) = &mut answer.data {
            let edited = renamed.changes.iter().map(|change| &change.file);
            named.extend(edited.filter(|file| self.is_outside(file)).cloned());
            renamed
                .changes
                .retain(|change| !named.contains(&change.file));
        }
        Ok(self.told((file, line, column), answer, named).await)
    }

    async fn incoming_calls(
        &self,
        file: &Path,
        line: u32,
        column: u32,
    ) -> Result<Indexed<Vec<CallHierarchyItem>>, LspError> {
        let answer = self.inner.incoming_calls(file, line, column).await?;
        Ok((self.told((file, line, column), answer, BTreeSet::new())).await)
    }

    async fn outgoing_calls(
        &self,
        file: &Path,
        line: u32,
        column: u32,
    ) -> Result<Indexed<Vec<CallHierarchyItem>>, LspError> {
        self.inner.outgoing_calls(file, line, column).await
    }

    async fn note_files_edited(&self, files: &[PathBuf]) {
        self.inner.note_files_edited(files).await;
    }

    async fn shutdown(&self) {
        self.inner.shutdown().await;
    }
}
