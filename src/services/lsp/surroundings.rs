//! What may use a symbol in the repository around the directory a command runs in.
//!
//! A server reads the files below its root, and of those beyond only what a project
//! leads it to. A command run in a directory of a repository would otherwise answer that
//! nothing uses what the rest of the repository does, so the files there that may use
//! the symbol are told ([`LeftOutCause::OutsideRoot`]). They are told by their text:
//! only the server of a command run from the repository's top can name the uses.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use tokio::sync::Mutex;

use super::LspService;
use super::projects::files_matching;
use super::qualified::names_calling;
use super::traces::Traces;
use super::written_paths::WrittenPath;
use crate::error::LspError;
use crate::infra::ast::{files_reached, identifier_at, imported_words, modules_imported};
use crate::infra::file_filter::{FileFilter, is_read_by_programs};
use crate::infra::git::{self, Tracked};
use crate::infra::spelled::Spelled;
use crate::models::diagnostic::DiagnosticsReport;
use crate::models::lsp::*;
use crate::models::symbol::{Language, Location, Symbol};
use crate::services::source_scan::scan_all;

/// What the text of each file outside the root tells whatever symbol is asked about, and
/// that of each below it where an object may come out through those.
#[derive(Default)]
struct Surroundings {
    /// The files outside the root that import each word from below it ([`imported_words`]).
    importing: HashMap<String, Vec<Arc<Path>>>,
    /// The files that import each word, and the modules each of them imports
    /// ([`files_reached`]).
    linked: HashMap<String, Vec<Arc<Path>>>,
    modules: HashMap<Arc<Path>, Vec<PathBuf>>,
    /// Of Python, what each file spells, settings outside the root included.
    spelled: Vec<(Arc<Path>, Spelled)>,
}

/// Tells with an answer of `inner` about a symbol's uses the files outside the root
/// that may hold more.
pub struct SurroundingsLspService {
    inner: Arc<dyn LspService + Send + Sync>,
    root: PathBuf,
    /// The top directory of the repository.
    top: PathBuf,
    /// The rules by which the files of the repository are its source, where git tracks
    /// the root: a repository that only happens to lie above holds nothing of it.
    rules: OnceLock<Option<FileFilter>>,
    /// What was read for each language. The files are read once: a command writes none
    /// outside the root.
    read: Mutex<HashMap<Language, Arc<Surroundings>>>,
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
                rules: OnceLock::new(),
                read: Mutex::default(),
            }),
            None => inner,
        }
    }

    fn rules(&self) -> Option<&FileFilter> {
        let read = || {
            let is_held = Tracked::under(&self.top).holds(&self.root);
            is_held.then(|| FileFilter::new(&self.top))
        };
        self.rules.get_or_init(read).as_ref()
    }

    fn is_outside(&self, file: &Path) -> bool {
        !file.starts_with(&self.root)
            && file.starts_with(&self.top)
            && self.rules().is_some_and(|rules| !rules.is_ignored(file))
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
            match self.may_use(&declared).await {
                Ok(may_use) => files.extend(may_use),
                Err(error) => {
                    tracing::warn!("what is outside the root is not known: {error}");
                    answer.indexing = Some(IndexingDegradation::TimedOut);
                }
            }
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
    async fn may_use(&self, at: &Location) -> Result<Vec<PathBuf>, LspError> {
        let Ok(content) = tokio::fs::read_to_string(&at.file).await else {
            return Ok(Vec::new());
        };
        let Some(mut traces) = Traces::of(at, &content, &self.root) else {
            return Ok(Vec::new());
        };
        let language = Language::from_path(&at.file);
        let around = self.around_of(language).await?;
        let mut files: BTreeSet<&Arc<Path>> = (traces.imported.iter())
            .filter_map(|word| around.importing.get(word))
            .flatten()
            .collect();
        let reached = match traces.is_reached_through_others {
            true => around.reached_from(&at.file),
            false => HashMap::new(),
        };
        files.extend(reached.keys());
        let files = (files.into_iter()).filter(|file| !file.starts_with(&self.root));
        let files: Vec<PathBuf> = files.map(|file| file.to_path_buf()).collect();
        let name = identifier_at(&content, (at.line, at.column)).unwrap_or_default();
        for called in std::mem::take(&mut traces.called) {
            traces.called.extend(around.names_calling(called).await?);
        }
        let mut files = files_matching(&files, move |text| traces.are_spelled_in(text)).await?;
        if language == Language::Python
            && let Ok(path) = WrittenPath::to(name, std::iter::once(at), &self.top).await
        {
            let writing = around.writing(&path).into_iter();
            let outside = writing.filter(|file| !file.starts_with(&self.root));
            files.extend(path.written_in(outside.collect(), HashSet::new()).await?);
        }
        Ok(files)
    }

    async fn around_of(&self, language: Language) -> Result<Arc<Surroundings>, LspError> {
        let language = alike(language);
        let mut known = self.read.lock().await;
        if let Some(around) = known.get(&language) {
            return Ok(Arc::clone(around));
        }
        let is_python = language == Language::Python;
        let is_linked = is_linked(language);
        let mut files = (self.rules())
            .map(|rules| rules.discover_files(&[]).files)
            .unwrap_or_default();
        let root = self.root.clone();
        files.retain(|file| {
            let is_outside = !file.starts_with(&root);
            match alike(Language::from_path(file)) == language {
                true => is_outside || is_linked,
                false => is_outside && is_python && is_read_by_programs(file),
            }
        });
        let read = scan_all(files, move |around: &mut Surroundings, file, text| {
            around.add(file, text, &root, language);
        })
        .await?;
        let mut around = Surroundings::default();
        for share in read {
            for (known, read) in [
                (&mut around.importing, share.importing),
                (&mut around.linked, share.linked),
            ] {
                for (word, files) in read {
                    known.entry(word).or_default().extend(files);
                }
            }
            around.modules.extend(share.modules);
            around.spelled.extend(share.spelled);
        }
        let around = Arc::new(around);
        known.insert(language, Arc::clone(&around));
        Ok(around)
    }
}

/// The one of the languages a server reads alike that stands for both.
fn alike(language: Language) -> Language {
    match language {
        Language::JavaScript => Language::TypeScript,
        language => language,
    }
}

/// Whether an object of `language` is followed through what imports its module.
fn is_linked(language: Language) -> bool {
    matches!(language, Language::Python | Language::TypeScript)
}

impl Surroundings {
    fn add(&mut self, file: &Path, text: &str, root: &Path, language: Language) {
        let shared: Arc<Path> = Arc::from(file);
        let is_source = alike(Language::from_path(file)) == language;
        if is_source && !file.starts_with(root) {
            for word in imported_words(file, text, Some(root)) {
                (self.importing.entry(word).or_default()).push(Arc::clone(&shared));
            }
        }
        if language == Language::Python {
            (self.spelled).push((Arc::clone(&shared), Spelled::of(text)));
        }
        if is_source && is_linked(language) {
            for word in imported_words(file, text, None) {
                (self.linked.entry(word).or_default()).push(Arc::clone(&shared));
            }
            self.modules.insert(shared, modules_imported(file, text));
        }
    }

    /// The files an object made of what `module` declares may come to
    /// ([`files_reached`]).
    fn reached_from(&self, module: &Path) -> HashMap<Arc<Path>, bool> {
        let importing = |word: &str| self.linked.get(word).map_or(&[][..], Vec::as_slice);
        let imported = |file: &Path| self.modules.get(file).map_or(&[][..], Vec::as_slice);
        files_reached(module, importing, imported)
    }

    /// The files that may write `path`.
    fn writing(&self, path: &WrittenPath) -> Vec<PathBuf> {
        self.spelling(|spelled| {
            let mut words = path.words();
            words.any(|words| words.iter().all(|word| spelled.may_hold(word)))
        })
    }

    /// The names by which a file may call what is `called`.
    async fn names_calling(&self, called: String) -> Result<BTreeSet<String>, LspError> {
        let files = self.spelling(|spelled| spelled.may_hold(&called));
        names_calling(files, called).await
    }

    fn spelling(&self, is_asked: impl Fn(&Spelled) -> bool) -> Vec<PathBuf> {
        let files = self.spelled.iter().filter(|(_, spelled)| is_asked(spelled));
        files.map(|(file, _)| file.to_path_buf()).collect()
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
