use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::Serialize;

use crate::app::App;
use crate::cli::OutputContext;
use crate::cli::OutputError;
use crate::cli::commands::common::parse_symbol_kind;
use crate::cli::response::disclosure::{
    Cap, LowerBound, SearchSource, SymbolRerun, Uncovered, as_paths, coverage_shortfall,
    path_flags, relative_paths, with_coverage_disclosure,
};
use crate::cli::response::{CoverageGap, Section, SymbolSource};
use crate::cli::symbol_discovery::{
    DetectedLanguages, Rankable, RankedSymbol, no_languages_error, relevance_of,
    resolve_search_languages, sort_by_rank, symbol_match_priority, symbol_rank,
};
use crate::cli::utils::shell_arg;
use crate::cli::{FileSymbols, SymbolBackend};
use crate::error::LspError;
use crate::infra::file_filter::FileFilter;
use crate::models::lsp::{FindSymbolsOptions, IndexingDegradation};
use crate::models::symbol::{Language, Symbol, SymbolFilter, SymbolKind};
use crate::services::TestScope;
use crate::services::source_scan::{Scan, scan};
use crate::services::symbols::{NameWords, SymbolExtractor};

use super::common::{looks_like_symbol_path, resolve_search_paths};

#[derive(Clone, Serialize)]
struct SymbolResultOutput {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    name_path: Option<String>,
    kind: String,
    file: String,
    line: u32,
    column: u32,
    /// Present (true) only when `column` is a degraded wire-offset guess: a
    /// cross-file `workspace/symbol` result decoded against an unreadable line.
    #[serde(skip_serializing_if = "Option::is_none")]
    degraded_column: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    container: Option<String>,
    /// What read the row: `ast` a grammar, `document` a language server's
    /// listing of the file, `workspace` its search of the workspace.
    backend: &'static str,
    score: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    body: Option<String>,
}

/// A symbol search as the caller asked for it. Both routes answer the same
/// request, and the follow-ups they advise re-run it rather than a wider one.
struct SymbolSearch<'a> {
    query: &'a str,
    language: Option<&'a str>,
    kind: Option<SymbolKind>,
    /// Project-relative files or directories the answer is confined to;
    /// empty confines nothing.
    within: &'a [PathBuf],
    source: SymbolSource,
    limit: usize,
}

impl<'a> SymbolSearch<'a> {
    /// The search a disclosure's follow-ups re-run.
    fn rerun(&self) -> SymbolRerun<'a> {
        SymbolRerun {
            query: self.query,
            language: self.language,
            kind: self.kind,
            within: self.within,
            source: self.source,
        }
    }

    fn selection(&self) -> Selection {
        Selection {
            query: self.query.to_string(),
            kind: self.kind,
        }
    }
}

/// Which declarations a query finds, owned so a scan's workers can hold it.
#[derive(Clone)]
struct Selection {
    query: String,
    kind: Option<SymbolKind>,
}

impl Selection {
    fn of(&self, symbols: &[Symbol]) -> Vec<Symbol> {
        let path_query = looks_like_symbol_path(&self.query);
        let mut matched = SymbolFilter {
            pattern: path_query.then_some(self.query.as_str()),
            include_kinds: self.kind.as_ref().map(std::slice::from_ref),
            ..SymbolFilter::default()
        }
        .matches(symbols);
        if !path_query {
            matched.retain(|symbol| {
                symbol_match_priority(&self.query, &symbol.name, symbol.path()) > 0
            });
        }
        matched
    }
}

/// A symbol search as the command line states it.
pub struct SymbolQuery<'a> {
    pub query: &'a str,
    pub language: Option<&'a str>,
    pub kind: Option<&'a str>,
    pub paths: Option<&'a [PathBuf]>,
    pub workspace_symbols: bool,
    pub source: SymbolSource,
    pub limit: usize,
}

pub async fn execute_symbol_search(app: &App, request: SymbolQuery<'_>) -> Result<()> {
    let ctx = &app.output;
    let SymbolQuery {
        query,
        language,
        kind,
        paths,
        workspace_symbols,
        source,
        limit,
    } = request;

    let query = query.trim();
    if query.is_empty() {
        ctx.print_error(OutputError::invalid("Search query cannot be empty"));
        return Ok(());
    }

    // An empty page beside a count reads as rows left out by mistake.
    if limit == 0 {
        ctx.print_error(
            OutputError::invalid("--limit must be at least 1")
                .with_hint("Use --limit 1 to learn the count from a single result."),
        );
        return Ok(());
    }

    if language.map(Language::parse_or_default) == Some(Language::Unknown) {
        ctx.print_error(
            OutputError::invalid(format!(
                "Unknown language: {}",
                language.unwrap_or_default()
            ))
            .with_hint("Run 'symora doctor' to see supported languages."),
        );
        return Ok(());
    }

    let kind = match kind.map(parse_symbol_kind).transpose() {
        Ok(kind) => kind,
        Err(error) => {
            ctx.print_error(error);
            return Ok(());
        }
    };

    let within = match paths
        .map(|paths| resolve_search_paths(app, paths))
        .transpose()
    {
        Ok(within) => within.unwrap_or_default(),
        Err(error) => {
            ctx.print_error(error);
            return Ok(());
        }
    };
    // The project root among them confines nothing.
    let within = if within.iter().any(|path| path.as_os_str().is_empty()) {
        Vec::new()
    } else {
        within
    };
    let search = SymbolSearch {
        query,
        language,
        kind,
        within: &within,
        source,
        limit,
    };
    match workspace_symbols {
        true => search_servers(app, &search).await,
        false => search_source(app, &search).await,
    }
}

/// Answer from the project's files as they are now. A grammar reads the files
/// that spell the query's words; a language with none is read by its server,
/// and is no part of the answer's domain unless one of its files spells them.
async fn search_source(app: &App, search: &SymbolSearch<'_>) -> Result<()> {
    let ctx = &app.output;
    let languages: Vec<Language> = match search.language {
        Some(language) => vec![Language::parse_or_default(language)],
        None => Language::all()
            .into_iter()
            .filter(|language| language.is_code())
            .collect(),
    };
    let extensions: Vec<&str> = languages
        .iter()
        .flat_map(|language| language.extensions().iter().copied())
        .collect();
    let filter = match search.within.is_empty() {
        true => FileFilter::new(app.root()),
        false => FileFilter::for_paths(
            app.root(),
            search
                .within
                .iter()
                .map(|path| app.root().join(path))
                .collect(),
        ),
    };
    let discovery = filter.discover_files(&extensions);
    let mut unread = discovery.unreadable;
    if discovery.files.is_empty() && search.language.is_none() && search.within.is_empty() {
        let detected = DetectedLanguages {
            languages: Vec::new(),
            unread_paths: as_paths(&unread),
        };
        ctx.print_error(no_languages_error(ctx, &detected, None));
        return Ok(());
    }

    let budget_secs = app.config().lsp.timeout_secs;
    let deadline = crate::infra::deadline::expires_at(std::time::Duration::from_secs(budget_secs));
    let (parsed, served): (Vec<PathBuf>, Vec<PathBuf>) = discovery
        .files
        .into_iter()
        .partition(|file| SymbolExtractor::is_supported(Language::from_path(file)));

    let mut found = Found::default();
    let mut timed_out = false;
    let read = scan_declarations(app, search, parsed, deadline).await;
    unread.extend(read.unread);
    let mut oversized = read.oversized;
    timed_out |= read.timed_out;
    for worker in read.gathered {
        found.add(worker, search.limit, search.query, app.test_scope());
    }

    let cap = app.config().search.max_file_size_bytes();
    let spelling = scan_spelling(search.query, served, cap, deadline).await;
    unread.extend(spelling.unread);
    oversized.extend(spelling.oversized);
    timed_out |= spelling.timed_out;
    let mut candidates: Vec<PathBuf> = spelling.gathered.into_iter().flatten().collect();
    candidates.sort();
    // A file over the cap is worth naming only where it may hold what was
    // asked for.
    let spelling = scan_spelling(search.query, oversized, u64::MAX, deadline).await;
    unread.extend(spelling.unread);
    timed_out |= spelling.timed_out;
    let mut oversized: Vec<PathBuf> = spelling.gathered.into_iter().flatten().collect();
    oversized.sort();
    let served = list_served(app, search, candidates, deadline).await;
    timed_out |= served.timed_out;
    found.add(served.found, search.limit, search.query, app.test_scope());

    let mut bounds = Vec::new();
    if !unread.is_empty() {
        bounds.push(LowerBound::ScanCouldNotReadPaths(relative_paths(
            ctx,
            &as_paths(&unread),
        )));
    }
    if !oversized.is_empty() {
        bounds.push(LowerBound::FilesOverSizeCap(relative_paths(
            ctx,
            &as_paths(&oversized),
        )));
    }
    if timed_out {
        bounds.push(LowerBound::SourceSearchTimedOut { secs: budget_secs });
    }
    let shortfall = coverage_shortfall(&served.failures, &[]);
    let rows = found
        .symbols
        .into_iter()
        .map(|(backend, symbol)| {
            let (signature, body) = (symbol.signature.clone(), symbol.body.clone());
            let mut row = result_output(symbol, backend, search.query, app);
            if search.source != SymbolSource::Location {
                row.signature = signature;
            }
            if search.source == SymbolSource::Body {
                row.body = body;
            }
            row
        })
        .collect();
    publish(
        app,
        search.source,
        with_coverage_disclosure(
            finish_symbol_search(rows, found.count, search, app.test_scope(), &shortfall),
            &shortfall,
            search.rerun(),
            SearchSource::Files,
            &bounds,
        ),
    );
    Ok(())
}

/// The matches a search has met and the best of them, never many more than a
/// page: a query found in every file would otherwise hold every body in memory
/// to print a hundred.
#[derive(Default)]
struct Found {
    count: usize,
    symbols: Vec<(&'static str, Symbol)>,
}

impl Found {
    fn add(&mut self, other: Found, limit: usize, query: &str, test_scope: &TestScope) {
        self.count += other.count;
        self.symbols.extend(other.symbols);
        if self.symbols.len() > limit.saturating_mul(2) {
            self.keep_best(limit, query, test_scope);
        }
    }

    fn keep_best(&mut self, limit: usize, query: &str, test_scope: &TestScope) {
        sort_by_rank(&mut self.symbols, query, test_scope);
        self.symbols.truncate(limit);
    }
}

impl Rankable for (&'static str, Symbol) {
    fn ranked(&self) -> RankedSymbol<'_> {
        self.1.ranked()
    }
}

/// The files among `files` that spell every word a server's name for what
/// `query` asks can take from the source.
async fn scan_spelling(
    query: &str,
    files: Vec<PathBuf>,
    max_file_size_bytes: u64,
    deadline: Option<tokio::time::Instant>,
) -> Scan<Vec<PathBuf>> {
    let words = NameWords::of(query).without_numbers();
    scan(
        files,
        max_file_size_bytes,
        deadline,
        move |spelling: &mut Vec<PathBuf>, file, content| {
            if words.are_spelled_in(content) {
                spelling.push(file.to_path_buf());
            }
        },
    )
    .await
}

/// The declarations `files` make that the search finds, as their grammars read
/// them.
async fn scan_declarations(
    app: &App,
    search: &SymbolSearch<'_>,
    files: Vec<PathBuf>,
    deadline: Option<tokio::time::Instant>,
) -> Scan<Found> {
    let selection = search.selection();
    let words = NameWords::of(search.query);
    let (source, limit) = (search.source, search.limit);
    let test_scope = app.test_scope().clone();
    scan(
        files,
        app.config().search.max_file_size_bytes(),
        deadline,
        move |found: &mut Found, file, content| {
            if !words.are_spelled_in(content) {
                return;
            }
            let (extractor, language) = (SymbolExtractor::shared(), Language::from_path(file));
            let symbols = match source {
                SymbolSource::Location => extractor.extract(file, content, language),
                _ => extractor.extract_with_signatures(file, content, language),
            };
            let mut matched = selection.of(&symbols);
            let count = matched.len();
            if count > limit {
                sort_by_rank(&mut matched, &selection.query, &test_scope);
                matched.truncate(limit);
            }
            if source == SymbolSource::Body {
                Symbol::attach_bodies(&mut matched, content);
            }
            let symbols = matched.into_iter().map(|symbol| ("ast", symbol)).collect();
            found.add(
                Found { count, symbols },
                limit,
                &selection.query,
                &test_scope,
            );
        },
    )
    .await
}

/// What the language servers of `files` list in them that the search finds.
struct Served {
    found: Found,
    failures: Vec<(Language, LspError)>,
    timed_out: bool,
}

async fn list_served(
    app: &App,
    search: &SymbolSearch<'_>,
    files: Vec<PathBuf>,
    deadline: Option<tokio::time::Instant>,
) -> Served {
    let selection = search.selection();
    let options = FindSymbolsOptions::default().with_depth(u32::MAX);
    let options = match search.source {
        SymbolSource::Location => options,
        _ => options.with_body(),
    };
    let mut served = Served {
        found: Found::default(),
        failures: Vec::new(),
        timed_out: false,
    };
    // A language whose server is absent or lists no symbols says so for each
    // of its files alike.
    let mut unanswering = HashSet::new();
    for file in files {
        if deadline.is_some_and(|end| tokio::time::Instant::now() >= end) {
            served.timed_out = true;
            break;
        }
        let language = Language::from_path(&file);
        if unanswering.contains(&language) {
            continue;
        }
        match app.lsp.find_symbols(&file, options.clone()).await {
            Ok(mut symbols) => {
                Symbol::compute_paths_for_all(&mut symbols);
                let matched = selection.of(&symbols);
                let found = Found {
                    count: matched.len(),
                    symbols: matched.into_iter().map(|s| ("document", s)).collect(),
                };
                served
                    .found
                    .add(found, search.limit, search.query, app.test_scope());
            }
            Err(LspError::FileNotText { .. } | LspError::FileTooLarge { .. }) => {}
            Err(error) => {
                if error.is_unsupported()
                    || matches!(
                        error,
                        LspError::ServerNotInstalled { .. } | LspError::ServerNotConsulted
                    )
                {
                    unanswering.insert(language);
                }
                served.failures.push((language, error));
            }
        }
    }
    served
}

/// Answer from the language servers' own search of the workspace, which holds
/// what no file spells: a declaration a macro or a build step generates.
async fn search_servers(app: &App, search: &SymbolSearch<'_>) -> Result<()> {
    let ctx = &app.output;
    if looks_like_symbol_path(search.query) {
        ctx.print_error(
            OutputError::invalid(
                "A language server's workspace search takes a name, not a path or a pattern",
            )
            .with_hint("Drop --workspace-symbols, or pass the declaration's own name."),
        );
        return Ok(());
    }
    let detected = resolve_search_languages(app, search.language, search.within);
    if detected.languages.is_empty() {
        ctx.print_error(no_languages_error(ctx, &detected, search.language));
        return Ok(());
    }

    let lookup = ask_workspaces(app, search, &detected.languages).await;
    let mut bounds = Vec::from_iter(detected.shortfall(ctx));
    if !lookup.narrowed.is_empty() {
        bounds.push(LowerBound::LiveAnswerNarrowed {
            languages: lookup.narrowed,
        });
    }
    let shortfall = coverage_shortfall(&lookup.failures, &lookup.skipped);
    let mut section = with_coverage_disclosure(
        finish_symbol_search(
            lookup.results,
            lookup.total,
            search,
            app.test_scope(),
            &shortfall,
        )
        // Any language answered under degraded analysis makes the whole list a
        // lower bound.
        .with_indexing(lookup.indexing),
        &shortfall,
        search.rerun(),
        SearchSource::Servers,
        &bounds,
    );
    place_in_source(app, &mut section.items, search.source).await;
    publish(app, search.source, section);
    Ok(())
}

/// What the servers' workspace searches answered, and which languages they
/// answered nothing for.
struct WorkspaceLookup {
    results: Vec<SymbolResultOutput>,
    /// Distinct matches found, before the cut to an overfetched page.
    total: usize,
    failures: Vec<(Language, LspError)>,
    /// Languages never asked, because enough candidates had already been
    /// collected.
    skipped: Vec<Language>,
    indexing: Option<IndexingDegradation>,
    /// Languages whose server answer reached outside the search's paths. A
    /// server answers for the whole workspace, so those rows took places in an
    /// answer it may have capped, and matches inside the paths it held back
    /// are not in `total`.
    narrowed: Vec<Language>,
}

async fn ask_workspaces(
    app: &App,
    search: &SymbolSearch<'_>,
    languages: &[Language],
) -> WorkspaceLookup {
    let ctx = &app.output;
    let overfetch = search.limit.saturating_mul(4);
    let selection = search.selection();
    let mut lookup = WorkspaceLookup {
        results: Vec::new(),
        total: 0,
        failures: Vec::new(),
        skipped: Vec::new(),
        indexing: None,
        narrowed: Vec::new(),
    };
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for (asked, language) in languages.iter().enumerate() {
        if found.len() >= overfetch.saturating_mul(2) {
            lookup.skipped.extend_from_slice(&languages[asked..]);
            break;
        }
        let answer = match app.lsp.workspace_symbols(search.query, *language).await {
            Ok(answer) => answer,
            Err(error) => {
                lookup.failures.push((*language, error));
                continue;
            }
        };
        lookup.indexing = lookup.indexing.max(answer.indexing);
        let mut symbols = answer.data;
        Symbol::assign_workspace_paths(&mut symbols);
        let before = symbols.len();
        symbols.retain(|symbol| is_within(ctx, &symbol.location.file, search.within));
        if symbols.len() < before {
            lookup.narrowed.push(*language);
        }
        for symbol in selection.of(&symbols) {
            let place = (
                symbol.location.file.clone(),
                symbol.location.line,
                symbol.location.column,
                symbol.name.clone(),
            );
            if answers_for(&symbol.location.file, languages) && seen.insert(place) {
                found.push(symbol);
            }
        }
    }
    lookup.total = found.len();
    sort_by_rank(&mut found, search.query, app.test_scope());
    found.truncate(overfetch);
    lookup.results = found
        .into_iter()
        .map(|symbol| result_output(symbol, "workspace", search.query, app))
        .collect();
    lookup
}

/// Whether a file lies at or under one of the project-relative paths a search
/// is confined to; every file does when it names none.
fn is_within(ctx: &OutputContext, file: &Path, within: &[PathBuf]) -> bool {
    within.is_empty() || {
        let relative = PathBuf::from(ctx.relative_path(file));
        within.iter().any(|path| relative.starts_with(path))
    }
}

/// Whether a workspace-symbol row belongs to the search that asked for it. A
/// server answers for a workspace, not for the language it was chosen by: a
/// TypeScript server with `allowJs` returns rows from `.js` files. A path the
/// extension table does not recognise (a shebang script, an extensionless
/// entry point) is kept, since the server gave it for a file it serves.
fn answers_for(file: &Path, languages: &[Language]) -> bool {
    match Language::from_path(file) {
        Language::Unknown => true,
        language => languages.contains(&language),
    }
}

/// Final shaping both routes share: rank, cap emission at `limit`, derive
/// `truncated` from the exact match count, and publish what the answer could
/// not cover. The shortfall is a parameter because no route may emit a result
/// without stating it: a language missing from a partial answer is hidden
/// better than one missing from an empty answer.
fn finish_symbol_search(
    mut candidates: Vec<SymbolResultOutput>,
    count: usize,
    search: &SymbolSearch<'_>,
    test_scope: &TestScope,
    shortfall: &[Uncovered],
) -> Section<SymbolResultOutput> {
    sort_by_rank(&mut candidates, search.query, test_scope);
    candidates.truncate(search.limit);

    let next_commands = symbol_search_next_commands(&candidates, search);
    crate::cli::response::disclosure::with_cap(
        Section::with_total(candidates, count),
        Cap::Option("--limit"),
    )
    .with_next_commands(next_commands)
    .with_coverage_gaps(shortfall.iter().map(CoverageGap::from).collect())
}

fn publish(app: &App, source: SymbolSource, section: Section<SymbolResultOutput>) {
    let body_paths: Vec<String> = section
        .items
        .iter()
        .enumerate()
        .filter(|(_, row)| row.body.is_some())
        .map(|(index, _)| format!("/items/{index}/body"))
        .collect();
    match source {
        SymbolSource::Body => app.output.print_declarations(section, &body_paths, None),
        _ => app.output.print_success(section),
    }
}

/// Place each workspace row at its declaration among those its file makes, as
/// `symbols <file> --symbol` reads them, with the source asked for. A server's
/// workspace search gives a range that may open before the name (ty's opens at
/// a decorator) and may leave out what holds the declaration, so neither the
/// position nor the path it gives addresses the declaration by itself. One
/// read per file, and the grammar's reading of it as well for a row the
/// server's tree does not place ([`declared_addressing`]). A row neither read
/// places, as one a macro generates, stays as the server gave it.
///
/// [`declared_addressing`]: crate::cli::declared_addressing
async fn place_in_source(app: &App, rows: &mut [SymbolResultOutput], source: SymbolSource) {
    let options = FindSymbolsOptions::default().with_depth(u32::MAX);
    let options = match source {
        SymbolSource::Location => options,
        _ => options.with_body(),
    };
    let mut declared: HashMap<String, Option<FileSymbols>> = HashMap::new();
    let mut read: HashMap<String, Vec<Symbol>> = HashMap::new();
    for row in rows {
        let path = app.root().join(&row.file);
        if !declared.contains_key(&row.file) {
            let answer = crate::cli::declared_in(app, &path, options.clone())
                .await
                .ok();
            declared.insert(row.file.clone(), answer);
        }
        let Some(answer) = &declared[&row.file] else {
            continue;
        };
        if answer.backend == SymbolBackend::Document
            && declaration_of(&answer.symbols, row).is_none()
            && !read.contains_key(&row.file)
        {
            let symbols = crate::cli::read_by_grammar(app, &path, &options)
                .await
                .map(|read| read.symbols)
                .unwrap_or_default();
            read.insert(row.file.clone(), symbols);
        }
        let Some(declaration) = declaration_of(&answer.symbols, row)
            .or_else(|| declaration_of(read.get(&row.file)?, row))
        else {
            continue;
        };
        row.line = declaration.location.line;
        row.column = declaration.location.column;
        row.degraded_column = declaration.location.degraded_column;
        row.name_path = declaration.name_path.clone();
        row.container = declaration.container.clone();
        if source != SymbolSource::Location {
            row.signature = declaration.signature.clone();
        }
        if source == SymbolSource::Body {
            row.body = declaration.body.clone();
        }
    }
}

/// The declaration a row names among its file's declarations as read now: one
/// with its path, or with its name where the server gave no more of the path,
/// whose span holds the row, the innermost where such spans nest, whether the
/// read nests them as children (a document tree) or lists them side by side
/// (the grammar's flat list). A path can be declared more than once
/// (overloads, one method in two impl blocks), and a server can list once what
/// its workspace search names twice, so the position decides rather than the
/// count. A row's path carries no kind, so it names a declaration whose path
/// does only to tell it from a same-named sibling.
fn declaration_of<'a>(declared: &'a [Symbol], row: &SymbolResultOutput) -> Option<&'a Symbol> {
    fn holding<'a>(symbols: &'a [Symbol], row: &SymbolResultOutput, found: &mut Vec<&'a Symbol>) {
        let path = row.name_path.as_deref().unwrap_or(&row.name);
        for symbol in symbols {
            let named = symbol.path() == path
                || symbol.unqualified_path() == path
                || (path == row.name && symbol.name == row.name);
            if named && symbol.location.spans(row.line, row.column) {
                found.push(symbol);
            }
            holding(&symbol.children, row, found);
        }
    }
    let mut found = Vec::new();
    holding(declared, row, &mut found);
    found
        .into_iter()
        .max_by_key(|symbol| symbol.location.effective_start())
}

impl Rankable for SymbolResultOutput {
    fn ranked(&self) -> RankedSymbol<'_> {
        RankedSymbol {
            name: &self.name,
            name_path: self.name_path.as_deref(),
            kind: &self.kind,
            file: Path::new(&self.file),
            line: self.line,
            column: self.column,
        }
    }
}

/// A declaration in the emitted shape, scored by the rank that orders it.
fn result_output(
    symbol: Symbol,
    backend: &'static str,
    query: &str,
    app: &App,
) -> SymbolResultOutput {
    SymbolResultOutput {
        score: relevance_of(symbol_rank(query, symbol.ranked(), app.test_scope())),
        file: app.output.relative_path(&symbol.location.file),
        name: symbol.name,
        name_path: symbol.name_path,
        kind: symbol.kind.to_string(),
        line: symbol.location.line,
        column: symbol.location.column,
        degraded_column: symbol.location.degraded_column,
        container: symbol.container,
        backend,
        signature: None,
        body: None,
    }
}

fn symbol_search_next_commands(
    results: &[SymbolResultOutput],
    search: &SymbolSearch<'_>,
) -> Vec<String> {
    if !needs_symbol_follow_up(results) {
        return Vec::new();
    }

    let query = search.query;
    let mut commands = Vec::new();
    if let Some(first) = results.first() {
        let lang_flag = search
            .language
            .map(|lang| format!(" --lang={}", shell_arg(lang)))
            .unwrap_or_default();
        let symbol_key = first.name_path.as_deref().unwrap_or(&first.name);
        commands.push(format!(
            "symora symbols --symbol={} --depth 2 -- {}",
            shell_arg(symbol_key),
            shell_arg(&first.file)
        ));
        if !looks_like_symbol_path(query) {
            commands.push(format!(
                "symora search symbols{}{} --kind={}{} -- {}",
                lang_flag,
                path_flags(search.within),
                shell_arg(&first.kind),
                search.source.flag(),
                shell_arg(query)
            ));
        }
    }
    commands.truncate(3);
    commands
}

fn needs_symbol_follow_up(results: &[SymbolResultOutput]) -> bool {
    if results.len() <= 1 {
        return false;
    }

    let first = &results[0];
    let second = &results[1];
    let score_close = (first.score - second.score).abs() < 0.15;
    let different_file = first.file != second.file;
    let different_symbol = first.name_path != second.name_path || first.kind != second.kind;

    (score_close && different_symbol) || different_file
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(name: &str, file: &str) -> SymbolResultOutput {
        SymbolResultOutput {
            name: name.to_string(),
            name_path: Some(name.to_string()),
            kind: "function".to_string(),
            file: file.to_string(),
            line: 1,
            column: 1,
            degraded_column: None,
            container: None,
            backend: "ast",
            score: 1.0,
            signature: None,
            body: None,
        }
    }

    /// A row names the declaration with its path whose span holds the row, so
    /// two declarations of one path never trade sources. A kind qualifier the
    /// row's path lacks still names it, and where such spans nest the innermost
    /// is the one, as children or side by side.
    #[test]
    fn a_row_takes_the_source_of_the_declaration_that_holds_it() {
        let declared = |path: &str, kind: SymbolKind, line: u32, end: u32| {
            let name = path.rsplit('/').next().unwrap().split('[').next().unwrap();
            let mut symbol = Symbol::new(
                name.to_string(),
                kind,
                crate::models::symbol::Location::full(
                    PathBuf::from("lib.rs"),
                    line,
                    8,
                    line,
                    5,
                    end,
                    40,
                ),
            );
            symbol.name_path = Some(path.to_string());
            symbol
        };
        let mut module = declared("config", SymbolKind::Module, 30, 40);
        module.children = vec![declared("config", SymbolKind::Function, 35, 37)];
        let file = [
            declared("Widget[struct]", SymbolKind::Struct, 2, 2),
            declared("Widget[impl]", SymbolKind::Impl, 3, 13),
            declared("Widget/render", SymbolKind::Method, 4, 6),
            declared("Paint/render", SymbolKind::Method, 16, 16),
            declared("Widget/render", SymbolKind::Method, 20, 22),
            module,
            declared("util", SymbolKind::Namespace, 50, 60),
            declared("util", SymbolKind::Function, 55, 57),
        ];
        let named = |path: &str, line: u32| {
            let row = SymbolResultOutput {
                name: path.rsplit('/').next().unwrap().to_string(),
                name_path: Some(path.to_string()),
                line,
                column: 8,
                ..result("render", "lib.rs")
            };
            declaration_of(&file, &row)
                .map(|symbol| format!("{}@{}", symbol.path(), symbol.location.line))
        };

        assert_eq!(
            named("Widget/render", 4).as_deref(),
            Some("Widget/render@4")
        );
        assert_eq!(
            named("Widget/render", 20).as_deref(),
            Some("Widget/render@20")
        );
        assert_eq!(named("Widget/render", 10), None);
        assert_eq!(named("render", 20).as_deref(), Some("Widget/render@20"));
        assert_eq!(
            named("Paint/render", 16).as_deref(),
            Some("Paint/render@16")
        );
        assert_eq!(named("Paint/render", 15), None);
        assert_eq!(named("Canvas/render", 4), None);
        assert_eq!(named("Widget", 2).as_deref(), Some("Widget[struct]@2"));
        assert_eq!(named("Widget", 9).as_deref(), Some("Widget[impl]@3"));
        assert_eq!(named("config", 36).as_deref(), Some("config@35"));
        assert_eq!(named("util", 56).as_deref(), Some("util@55"));
        assert_eq!(named("util", 51).as_deref(), Some("util@50"));
    }

    /// A server chosen for one language answers for another it also handles, so
    /// a row is kept on the language of its file, not of the request.
    #[test]
    fn a_workspace_row_is_kept_by_the_language_of_its_file() {
        let asked = [Language::JavaScript];
        assert!(answers_for(Path::new("src/b.js"), &asked));
        assert!(!answers_for(Path::new("src/a.ts"), &asked));
        assert!(
            answers_for(Path::new("bin/deploy"), &asked),
            "a file no language claims is attributable to none of them"
        );
    }

    /// A follow-up re-runs the search it follows: the same kind and source.
    #[test]
    fn a_follow_up_reruns_the_search_it_follows() {
        let search = SymbolSearch {
            query: "alpha",
            language: None,
            kind: Some(SymbolKind::Function),
            within: &[],
            source: SymbolSource::Body,
            limit: 2,
        };
        let rows = [result("alpha", "src/a.rs"), result("alpha", "src/b.rs")];
        let commands = symbol_search_next_commands(&rows, &search);
        assert!(
            commands
                .contains(&"symora search symbols --kind='function' --body -- 'alpha'".to_string()),
            "{commands:?}"
        );
    }
}
