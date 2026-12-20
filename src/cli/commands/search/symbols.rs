use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::app::App;
use crate::cli::OutputContext;
use crate::cli::OutputError;
use crate::cli::response::disclosure::{
    Cap, DisclosureRoute, IndexAbsence, LiveLookup, LowerBound, SymbolRerun, Uncovered,
    WorkspaceSearchRoute, as_paths, coverage_shortfall, index_currency_disclosure,
    index_holes_bound, literal_query, ordered_bounds, path_flags, relative_paths,
    relative_stale_files, unindexed_live_disclosure, with_coverage_disclosure,
};
use crate::cli::response::{CoverageGap, Section, SymbolSource};
use crate::cli::symbol_discovery::{
    DetectedLanguages, Rankable, RankedSymbol, candidate_budget, no_languages_error, relevance_of,
    resolve_search_languages, sort_by_rank, symbol_rank,
};
use crate::cli::utils::shell_arg;
use crate::cli::{FileSymbols, SymbolBackend};
use crate::error::{LspError, StoreError};
use crate::infra::file_filter::FileFilter;
use crate::models::lsp::{FindSymbolsOptions, IndexingDegradation};
use crate::models::symbol::{Language, PathPattern, Symbol, SymbolFilter, SymbolKind};
use crate::services::TestScope;
use crate::services::store::{IndexOptions, SearchPage, SymbolSearchResult};
use crate::services::symbols::SymbolExtractor;

use super::common::{looks_like_symbol_path, resolve_search_paths};
use crate::cli::commands::common::parse_symbol_kind;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct SymbolResultOutput {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_path: Option<String>,
    pub kind: String,
    pub file: String,
    pub line: u32,
    pub column: u32,
    /// Present (true) only when `column` is a degraded wire-offset guess — a
    /// cross-file `workspace/symbol` result decoded against an unreadable line.
    /// Index and same-file results never set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degraded_column: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    pub score: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
}

/// `stale` narrowed to the rows this section actually emitted.
///
/// The index page it was read from is a superset of them — ranking, the merge
/// with live rows, and the limit all cut into it — so a page holding one stale
/// row and one fresh one says nothing about an answer that kept only the fresh
/// one. A live row is current by nature, whatever its file did.
fn with_emitted_stale(
    section: Section<SymbolResultOutput>,
    stale_files: &std::collections::HashSet<String>,
) -> Section<SymbolResultOutput> {
    let stale = section
        .items
        .iter()
        .any(|item| is_stale_row(item, stale_files));
    section.with_stale(stale)
}

/// Whether an index page cut short of its total can hold path matches past
/// its last row. The store orders the rows its text names as a path, case
/// aside, ahead of every row it does not, so a page whose last row that path
/// does not name holds them all.
fn holds_path_matches_past(
    rows: &[SymbolSearchResult],
    total: usize,
    pattern: &PathPattern,
) -> bool {
    let named = pattern.path.to_ascii_lowercase();
    rows.len() < total
        && rows.last().is_some_and(|row| {
            let path = row.name_path.as_deref().unwrap_or(&row.name);
            PathPattern::names(&named, &path.to_ascii_lowercase())
        })
}

/// What the store is asked for a path pattern, and for how many rows: the
/// path every reading of it begins with, without the leading `/` of an
/// absolute pattern, which its substring match cannot find at the top of a
/// path, or a kind qualifier, which no index path carries. The order that
/// bounds the matches of one reading to the head of a page says nothing about
/// a longer one, so a pattern read two ways is read in full.
fn store_path_query<'a>(pattern: &PathPattern<'a>, limit: usize) -> (&'a str, usize) {
    let path = pattern.path;
    let rows = match pattern.literal {
        Some(_) => usize::MAX,
        None => candidate_budget(limit),
    };
    (path.strip_prefix('/').unwrap_or(path), rows)
}

/// Whether an index row answers a path pattern. The index keys a row by its
/// path alone and records its kind beside it, so the kind a pattern's
/// qualifier names is read against that kind.
fn index_row_matches(row: &SymbolSearchResult, pattern: &PathPattern) -> bool {
    pattern.matches(row.name_path.as_deref().unwrap_or(&row.name), row.kind)
}

/// An index row read from a file that has changed since the build: its
/// position is where the declaration was then.
fn is_stale_row(row: &SymbolResultOutput, stale_files: &HashSet<String>) -> bool {
    row.backend.as_deref() == Some("index") && stale_files.contains(&row.file)
}

/// A symbol search as the caller asked for it. Every route answers the same
/// request, and the follow-ups it advises re-run it rather than a wider one.
struct SymbolSearch<'a> {
    query: &'a str,
    language: Option<&'a str>,
    kind: Option<SymbolKind>,
    /// Project-relative files or directories the answer is confined to;
    /// empty confines nothing.
    within: &'a [PathBuf],
    source: SymbolSource,
    limit: usize,
    index_writes: IndexWrites,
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

    /// The languages whose index currency bears on this answer: every one it
    /// drew on, or, when confined, those with files inside its paths. A change
    /// to another language's files moves no row the paths hold.
    fn currency_languages(
        &self,
        drawn_on: Vec<Language>,
        detected: &DetectedLanguages,
    ) -> Vec<Language> {
        if self.within.is_empty() {
            return drawn_on;
        }
        drawn_on
            .into_iter()
            .filter(|language| detected.languages.contains(language))
            .collect()
    }
}

/// A symbol search as the command line or a tool call states it.
pub struct SymbolQuery<'a> {
    pub query: &'a str,
    pub language: Option<&'a str>,
    pub kind: Option<&'a str>,
    pub paths: Option<&'a [PathBuf]>,
    pub workspace_symbols: bool,
    pub source: SymbolSource,
    pub limit: usize,
    pub index_writes: IndexWrites,
}

/// Whether a symbol search may write the index it reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexWrites {
    /// It builds a missing index in a git work tree: the command line, and an
    /// MCP server's full profile.
    Allowed,
    /// It writes nothing, as a read-only MCP server promises. A build someone
    /// else runs is still waited for, since waiting writes nothing.
    Refused,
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
        index_writes,
    } = request;

    let query = query.trim();
    if query.is_empty() {
        ctx.print_error(OutputError::invalid("Search query cannot be empty"));
        return Ok(());
    }

    // A zero cap cannot be answered honestly: the index reports the total
    // it saw through the window, so an empty window would publish a zero
    // for a repository full of matches. Ask for one result to learn the
    // count.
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
    if let Some(refusal) = uncovered_path(app, &within, query) {
        ctx.print_error(refusal);
        return Ok(());
    }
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
        index_writes: if !within.is_empty() && !workspace_symbols {
            IndexWrites::Refused
        } else {
            index_writes
        },
    };

    if !workspace_symbols
        && !within.is_empty()
        && within.iter().all(|path| !app.root().join(path).is_dir())
    {
        return search_source(app, &search).await;
    }

    // `*` wildcards are the file-tree matcher's syntax; neither the LIKE index
    // nor the LSP workspace search honors them (they would fuzzy-strip the star
    // and surface unrelated crates), so resolve a glob against the index with
    // our own matcher instead of routing it to either.
    if query.contains('*') {
        return execute_glob_symbol_search(app, &search).await;
    }

    let detected = resolve_search_languages(app, language, &within);
    let use_workspace = workspace_symbols || looks_like_symbol_path(query);

    if use_workspace {
        let route = if workspace_symbols {
            WorkspaceSearchRoute::Forced
        } else {
            WorkspaceSearchRoute::PathQuery
        };
        return execute_workspace_symbol_search(
            app,
            &search,
            WorkspaceRoute {
                route,
                detected: &detected,
                index_unavailable: None,
                budget_spent: false,
            },
        )
        .await;
    }

    match read_index(
        app,
        search.index_writes,
        query,
        candidate_budget(limit),
        kind,
        explicit_index_language(language),
        &within,
    )
    .await
    {
        Ok(page) => {
            if scoped_needs_source(&search, &page, &detected) {
                return search_source(app, &search).await;
            }
            let mut count = page.total;
            let stale_files = relative_stale_files(ctx, &page.stale_files);
            let mut candidates: Vec<SymbolResultOutput> = page
                .rows
                .into_iter()
                .map(|r| index_result_output(r, ctx))
                .collect();
            let mut failures = Vec::new();
            let mut skipped = Vec::new();
            let mut workspace_indexing = None;
            let mut degraded = Vec::new();
            let covered = page.covered.clone();
            let mut lower_bounds = ordered_bounds(
                detected.shortfall(ctx),
                index_holes_bound(ctx, &page.unread_paths, &covered),
            );
            let uncovered = languages_needing_live_lookup(
                &detected.languages,
                &covered,
                !candidates.is_empty(),
            );
            if !uncovered.is_empty() {
                let lookup =
                    collect_workspace_symbol_results(app, query, kind, limit, &uncovered, &within)
                        .await;
                lower_bounds.extend(narrowed_live_answer(&lookup.narrowed, &covered, true));
                workspace_indexing = lookup.indexing();
                degraded = lookup.degraded_languages();
                let live_total = lookup.total;
                candidates = merge_symbol_results(candidates, lookup.results);
                failures = lookup.failures;
                skipped = lookup.skipped;
                // Disjoint by `languages_needing_live_lookup`, so the union
                // is the sum rather than the larger of the two — taking the
                // larger would report a hundred Rust matches as the whole
                // answer while a hundred Lua ones sat beside them, with
                // nothing in the coverage gaps to say so.
                count += live_total;
            }
            let shortfall = coverage_shortfall(
                &covered,
                LiveLookup::Ran {
                    failures: &failures,
                    skipped: &skipped,
                },
            );
            let mut route_facts = Vec::from_iter(unindexed_live_disclosure(
                DisclosureRoute::IndexConsulted,
                &degraded,
                &covered,
            ));
            route_facts.extend(
                index_currency_disclosure(
                    app.store.as_ref(),
                    &page.currency,
                    &search.currency_languages(covered.clone(), &detected),
                )
                .await,
            );
            let section = with_coverage_disclosure(
                with_emitted_stale(
                    finish_symbol_search(candidates, count, &search, app.test_scope(), &shortfall),
                    &stale_files,
                )
                .with_indexing(workspace_indexing),
                &shortfall,
                search.rerun(),
                DisclosureRoute::IndexConsulted,
                &lower_bounds,
                &route_facts,
            );
            publish(
                app,
                section,
                &search,
                &stale_files,
                &mut ChangedFiles::default(),
            )
            .await;
        }
        // Nothing to read the index for: a build still owned it when the
        // search stopped waiting, the build it ran failed, or it could not be
        // opened at all. Live LSP workspace symbols answer in its place, and
        // the route says which it was — one is cured by waiting, the others
        // by neither a wait nor a build.
        Err(IndexAbsence::ReadOnly)
            if !search.within.is_empty() || outside_work_tree(app.root()).await.is_none() =>
        {
            return search_source(app, &search).await;
        }
        Err(absence) => {
            // A daemon that was never reached says nothing about the store, so
            // there is nothing to answer around: it is reported as itself.
            let Some(route) = absence.route() else {
                ctx.print_error(OutputError::from(absence.into_error()));
                return Ok(());
            };
            return execute_workspace_symbol_search(
                app,
                &search,
                WorkspaceRoute {
                    route,
                    detected: &detected,
                    index_unavailable: absence.disclosure(search.rerun()),
                    budget_spent: matches!(absence, IndexAbsence::Unfinished { .. }),
                },
            )
            .await;
        }
    }

    Ok(())
}

fn scoped_needs_source(
    search: &SymbolSearch<'_>,
    page: &SearchPage<SymbolSearchResult>,
    detected: &DetectedLanguages,
) -> bool {
    !search.within.is_empty()
        && (page.currency != crate::services::store::TreeCurrency::Current
            || !page.unread_paths.is_empty()
            || detected
                .languages
                .iter()
                .any(|language| !page.covered.contains(language)))
}

/// A confined search reads the requested files now. The same read-only
/// scan also answers a fresh work tree where creating an index is forbidden.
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
        .flat_map(|lang| lang.extensions().iter().copied())
        .collect();
    let filter = if search.within.is_empty() {
        FileFilter::new(app.root())
    } else {
        FileFilter::for_visible_paths(
            app.root(),
            search
                .within
                .iter()
                .map(|path| app.root().join(path))
                .collect(),
        )
    };
    let discovery = filter.discover_files(&extensions);
    let mut files = discovery.files;
    files.sort();
    let mut unread = discovery.unreadable;
    let mut failures = Vec::new();
    let mut skipped = Vec::new();
    let mut candidates = Vec::new();
    let mut count = 0;
    let mut timed_out = false;
    let budget_secs = app.config().lsp.timeout_secs;
    let deadline = crate::infra::deadline::expires_at(std::time::Duration::from_secs(budget_secs));
    let query = search.query;
    let path_query = looks_like_symbol_path(query);
    let document_first = path_query
        && !search.within.is_empty()
        && search
            .within
            .iter()
            .all(|path| !app.root().join(path).is_dir());
    let selection = SymbolFilter {
        pattern: path_query.then_some(query),
        include_kinds: search.kind.as_ref().map(std::slice::from_ref),
        ..SymbolFilter::default()
    };
    for file in files {
        if deadline.is_some_and(|end| tokio::time::Instant::now() >= end) {
            timed_out = true;
            break;
        }
        let language = Language::from_path(&file);
        match tokio::fs::metadata(&file).await {
            Ok(meta) if meta.len() > app.config().search.max_file_size_bytes() => continue,
            Ok(_) => {}
            Err(error) => {
                if crate::infra::hides_content(&error) {
                    unread.push(file);
                }
                continue;
            }
        }
        let (symbols, backend, content) = if SymbolExtractor::is_supported(language) {
            let content = match tokio::fs::read_to_string(&file).await {
                Ok(content) if !content.contains('\0') => content,
                Ok(_) => continue,
                Err(error) => {
                    if crate::infra::hides_text(&error) {
                        unread.push(file);
                    }
                    continue;
                }
            };
            // A path addressing declarations in a known file keeps the
            // document-symbol semantics of `symbols --symbol`. The grammar
            // supplies a declaration the server does not read or cannot serve.
            let document = if document_first {
                let options = FindSymbolsOptions::default().with_depth(u32::MAX);
                let options = if search.source == SymbolSource::Location {
                    options
                } else {
                    options.with_body()
                };
                crate::cli::declared_addressing(app, &file, options, |symbols| {
                    !selection.matches(symbols).is_empty()
                })
                .await
                .ok()
            } else {
                None
            };
            match document {
                Some(answer) => {
                    let backend = match answer.backend {
                        SymbolBackend::Document => "document",
                        SymbolBackend::Ast => "ast",
                    };
                    (answer.symbols, backend, None)
                }
                None => {
                    let symbols = match search.source {
                        SymbolSource::Location => {
                            SymbolExtractor::shared().extract(&file, &content, language)
                        }
                        _ => SymbolExtractor::shared()
                            .extract_with_signatures(&file, &content, language),
                    };
                    (symbols, "ast", Some(content))
                }
            }
        } else {
            if skipped.contains(&language) {
                continue;
            }
            let options = FindSymbolsOptions::default().with_depth(u32::MAX);
            let options = if search.source == SymbolSource::Location {
                options
            } else {
                options.with_body()
            };
            match app.lsp.find_symbols(&file, options).await {
                Ok(mut symbols) => {
                    Symbol::compute_paths_for_all(&mut symbols);
                    (symbols, "document", None)
                }
                Err(LspError::FileNotText { .. } | LspError::FileTooLarge { .. }) => continue,
                Err(error) => {
                    if error.is_unsupported()
                        || matches!(
                            error,
                            LspError::ServerNotInstalled { .. } | LspError::ServerNotConsulted
                        )
                    {
                        skipped.push(language);
                    }
                    failures.push((language, error));
                    continue;
                }
            }
        };
        let mut matched = selection.matches(&symbols);
        if !path_query {
            matched.retain(|symbol| {
                crate::cli::symbol_discovery::symbol_match_priority(
                    query,
                    &symbol.name,
                    symbol.path(),
                ) > 0
            });
        }
        if matched.is_empty() {
            continue;
        }
        count += matched.len();
        if matched.len() > search.limit {
            sort_by_rank(&mut matched, query, app.test_scope());
            matched.truncate(search.limit);
        }
        if search.source == SymbolSource::Body
            && let Some(content) = content
        {
            Symbol::attach_bodies(&mut matched, &content);
        }
        for symbol in matched {
            let signature = symbol.signature.clone();
            let body = symbol.body.clone();
            let mut row = live_result_output(symbol, backend, query, app);
            if search.source != SymbolSource::Location {
                row.signature = signature;
            }
            if search.source == SymbolSource::Body {
                row.body = body;
            }
            candidates.push(row);
        }
        if candidates.len() > search.limit {
            sort_by_rank(&mut candidates, query, app.test_scope());
            candidates.truncate(search.limit);
        }
    }
    let mut bounds = Vec::new();
    if !unread.is_empty() {
        bounds.push(LowerBound::ScanCouldNotReadPaths(relative_paths(
            ctx,
            &as_paths(&unread),
        )));
    }
    if timed_out {
        bounds.push(LowerBound::SourceSearchTimedOut { secs: budget_secs });
    }
    let shortfall = coverage_shortfall(
        &[],
        LiveLookup::Ran {
            failures: &failures,
            skipped: &[],
        },
    );
    let section = with_coverage_disclosure(
        finish_symbol_search(candidates, count, search, app.test_scope(), &shortfall),
        &shortfall,
        search.rerun(),
        DisclosureRoute::SourceScan,
        &bounds,
        &[],
    );
    let body_paths: Vec<String> = section
        .items
        .iter()
        .enumerate()
        .filter(|(_, row)| row.body.is_some())
        .map(|(index, _)| format!("/items/{index}/body"))
        .collect();
    ctx.print_source(section, &body_paths, None);
    Ok(())
}

/// Resolve a `*`-glob query against the index: seed the substring search with
/// the pattern's longest literal run, then keep only the rows whose path the
/// shared matcher accepts. The index can't `LIKE`-glob and the LSP workspace
/// search can't honor `*` at all, so this is the one path that globs against
/// real project symbols without fuzzy-stripped noise.
async fn execute_glob_symbol_search(app: &App, search: &SymbolSearch<'_>) -> Result<()> {
    let ctx = &app.output;
    let &SymbolSearch {
        query,
        language,
        kind,
        within,
        ..
    } = search;

    let pattern = PathPattern::parse(query);
    let seed = pattern
        .path
        .split(['*', '/', '[', ']'])
        .filter(|s| !s.is_empty())
        .max_by_key(|s| s.len())
        .unwrap_or("");

    // Scan every seed match — `usize::MAX` lands as SQLite `LIMIT -1`
    // (unlimited) — so the glob `count` is the exact total rather than a
    // page-capped lower bound. A literal seed keeps the set small; a pattern
    // that spells none walks the whole index, which is what it asks for: a
    // bare `*`, or `*/[key]`, whose reading as a name ending in `/` holds no
    // literal run. `finish_symbol_search` caps the emitted page at the display
    // `limit`.
    // A wildcard is answered from the index alone, so an index that took no
    // part leaves nothing to answer with.
    let page = match read_index(
        app,
        search.index_writes,
        seed,
        usize::MAX,
        kind,
        explicit_index_language(language),
        within,
    )
    .await
    {
        Ok(page) => page,
        Err(IndexAbsence::NotBuilt { outside_work_tree }) => {
            ctx.print_error(
                OutputError::not_found(format!(
                    "Search index not built, and a search builds one only for a git work tree, \
                     which the project root is not ({outside_work_tree})"
                ))
                .with_hint("Run 'symora search index build', then retry the wildcard query"),
            );
            return Ok(());
        }
        Err(IndexAbsence::ReadOnly)
            if !search.within.is_empty() || outside_work_tree(app.root()).await.is_none() =>
        {
            return search_source(app, search).await;
        }
        Err(IndexAbsence::ReadOnly) => {
            ctx.print_error(
                OutputError::not_found(
                    "Search index not built, and a search on a read-only MCP server builds none",
                )
                .with_hint("Run 'symora search index build' outside this server, or search through a full-profile server, then retry the wildcard query"),
            );
            return Ok(());
        }
        Err(IndexAbsence::Unfinished { budget_secs }) => {
            ctx.print_error(
                OutputError::new(
                    OutputError::from(StoreError::Rebuilding).code,
                    format!(
                        "No build of the search index completed within this search's \
                         {budget_secs}s budget (lsp.timeout_secs), and a wildcard query is \
                         answered from the index alone"
                    ),
                )
                .with_hint("The next search continues the build; run 'symora search index build' to finish it, then retry the wildcard query"),
            );
            return Ok(());
        }
        Err(IndexAbsence::BuildFailed(error)) => {
            let error = OutputError::from(error);
            ctx.print_error(
                OutputError::new(
                    error.code,
                    format!(
                        "The search index could not be built in .symora/: {}",
                        error.message
                    ),
                )
                .with_hint("A wildcard query is answered from the index alone; name the symbol without '*' to search language servers instead"),
            );
            return Ok(());
        }
        Err(absence) => {
            ctx.print_error(OutputError::from(absence.into_error()));
            return Ok(());
        }
    };

    let stale_files = relative_stale_files(ctx, &page.stale_files);
    let covered = page.covered.clone();
    // No live lookup runs on this route, so the index answers for everything
    // its scope covers — including the zeroes.
    let detected = resolve_search_languages(app, language, within);
    if scoped_needs_source(search, &page, &detected) {
        return search_source(app, search).await;
    }
    let lower_bounds = ordered_bounds(
        detected.shortfall(ctx),
        index_holes_bound(ctx, &page.unread_paths, &covered),
    );
    // Keep every glob match for an accurate count; finish_symbol_search caps
    // the emitted page at `limit` and sets `truncated`.
    let matches: Vec<SymbolResultOutput> = page
        .rows
        .into_iter()
        .filter(|r| index_row_matches(r, &pattern))
        .map(|r| index_result_output(r, ctx))
        .collect();
    let count = matches.len();

    let shortfall = coverage_shortfall(
        &covered,
        LiveLookup::NotRun {
            requested: &detected.languages,
        },
    );
    // Wildcards consult only the index, including for positive results.
    let currency_facts = index_currency_disclosure(
        app.store.as_ref(),
        &page.currency,
        &search.currency_languages(covered.clone(), &detected),
    )
    .await;
    let section = with_coverage_disclosure(
        with_emitted_stale(
            finish_symbol_search(matches, count, search, app.test_scope(), &shortfall),
            &stale_files,
        ),
        &shortfall,
        search.rerun(),
        DisclosureRoute::IndexConsulted,
        &lower_bounds,
        &currency_facts,
    );
    publish(
        app,
        section,
        search,
        &stale_files,
        &mut ChangedFiles::default(),
    )
    .await;
    Ok(())
}

/// Map a raw index row to the emitted output shape, relativizing the path
/// and tagging the backend.
fn index_result_output(row: SymbolSearchResult, ctx: &OutputContext) -> SymbolResultOutput {
    SymbolResultOutput {
        name: row.name,
        name_path: row.name_path,
        kind: row.kind.to_string(),
        file: ctx.relative_path(&row.file),
        line: row.line,
        column: row.column,
        // Index rows are extracted exactly from source — never a decoded guess.
        degraded_column: None,
        container: row.container,
        backend: Some("index".to_string()),
        score: row.score,
        signature: None,
        body: None,
    }
}

/// What routed a search to live workspace symbols, and what that route owes
/// the answer: the walk that chose the languages to fan out over — which is
/// also what reported the shortfall those languages are short by — and what an
/// index this run could not consult costs.
struct WorkspaceRoute<'a> {
    route: WorkspaceSearchRoute,
    detected: &'a DetectedLanguages,
    index_unavailable: Option<(String, String)>,
    /// The search's budget went on an index build that did not complete
    /// within it, so no server is asked: there is nothing left to ask one
    /// with, and the lookup would only report as failed a lookup that never
    /// had the time to run.
    budget_spent: bool,
}

async fn execute_workspace_symbol_search(
    app: &App,
    search: &SymbolSearch<'_>,
    routed: WorkspaceRoute<'_>,
) -> Result<()> {
    let WorkspaceRoute {
        route,
        detected,
        index_unavailable,
        budget_spent,
    } = routed;
    let &SymbolSearch {
        query,
        language,
        kind,
        within,
        limit,
        ..
    } = search;
    let ctx = &app.output;
    let languages = &detected.languages;
    if languages.is_empty() {
        ctx.print_error(no_languages_error(ctx, detected, language));
        return Ok(());
    }

    let lookup = match budget_spent {
        true => WorkspaceSymbolLookup::none(),
        false => collect_workspace_symbol_results(app, query, kind, limit, languages, within).await,
    };
    let indexing = lookup.indexing();
    let degraded = lookup.degraded_languages();
    let mut narrowed = lookup.narrowed;
    // The fan-out overfetches and then cuts, so its rows are the whole live
    // answer only when nothing was cut. Read before the rows are moved.
    let mut live = Contribution {
        found: lookup.total > 0,
        cut_short: lookup.results.len() < lookup.total,
    };
    let mut candidates = lookup.results;
    let mut failures = lookup.failures;
    let mut skipped = lookup.skipped;
    let mut count = lookup.total;
    let mut stale_files: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut changed = ChangedFiles::default();
    let mut index_consulted = false;
    let mut index_currency = crate::services::store::TreeCurrency::Unknown;
    let mut index_covered: Vec<Language> = Vec::new();
    let mut index_bounds: Vec<LowerBound> = Vec::new();
    let mut lower_bounds: Vec<LowerBound> = Vec::new();

    if looks_like_symbol_path(query) && !budget_spent {
        if candidates.len() < limit {
            // Document expansion is part of the same live answer: what it finds
            // is live, and what it had to leave behind leaves the live side cut
            // short just as the fan-out's own cap does.
            let expanded = collect_document_path_results(
                app,
                query,
                kind,
                limit,
                languages,
                within,
                &candidates,
            )
            .await;
            narrowed.extend(expanded.narrowed);
            live.found |= !expanded.results.is_empty();
            live.cut_short |= expanded.capped;
            // Said on its own, not only through `unmerged_overlap`: rows left
            // behind by the widening's own cap shorten the answer whether or
            // not an index also contributed, and a widening that was cut short
            // before finding anything is exactly the case the overlap
            // predicate cannot see.
            if expanded.capped {
                lower_bounds.push(LowerBound::LiveWideningCapped);
            }
            if expanded.undescribed {
                lower_bounds.push(LowerBound::LiveFileNotDescribed);
            }
            failures.extend(expanded.failures);
            skipped.extend(expanded.skipped);
            candidates = merge_symbol_results(candidates, expanded.results);
        } else {
            // The page filled before the widening ran, so it never ran at all.
            // That is the same fact the cap inside it states — files this
            // answer never opened, holding path matches `count` never counted
            // — and the same thing raises the limit past both.
            live.cut_short = true;
            lower_bounds.push(LowerBound::LiveWideningCapped);
        }
    }

    // Scope the supplement to an EXPLICIT `--lang` only — never to an
    // auto-detected single language (which the user did not request). Same
    // rule and helper as every other index-query path. `None` where the route
    // never asks: a route that skipped the index has no store outcome, and
    // standing in a failure for it would let the route the caller chose be
    // overwritten by one it never met.
    let pattern = PathPattern::parse(query);
    let supplement = match route.supplements_from_index() {
        true => Some({
            let (searched, rows) = store_path_query(&pattern, limit);
            read_index(
                app,
                search.index_writes,
                searched,
                rows,
                kind,
                explicit_index_language(language),
                within,
            )
            .await
        }),
        false => None,
    };
    let mut route = route;
    let mut supplement_unavailable = None;
    let page = match supplement {
        // An index that took no part is not the same as there being nothing
        // to supplement with: the answer rests on the live lookup alone, and
        // that is worth saying rather than reading as one the index
        // confirmed. The route becomes what kept the index out, so the remedy
        // fits the state rather than the query that asked — a path query
        // prescribing a build to an index still building otherwise.
        Some(Err(IndexAbsence::ReadOnly))
            if !search.within.is_empty() || outside_work_tree(app.root()).await.is_none() =>
        {
            return search_source(app, search).await;
        }
        Some(Err(absence)) => {
            // Except when the store never answered at all, which is the
            // transport failing and is reported as itself.
            let Some(reason) = absence.route() else {
                ctx.print_error(OutputError::from(absence.into_error()));
                return Ok(());
            };
            supplement_unavailable = absence.disclosure(search.rerun());
            route = reason;
            None
        }
        Some(Ok(page)) => Some(page),
        None => None,
    };
    if let Some(page) = page {
        if scoped_needs_source(search, &page, detected) {
            return search_source(app, search).await;
        }
        index_consulted = true;
        index_currency = page.currency.clone();
        index_covered = page.covered.clone();
        // A vouched language is one this answer stopped asking about live, so
        // the index is its authority here exactly as on the plain route — a
        // path-like query does not change what the index's holes cost.
        index_bounds = index_holes_bound(ctx, &page.unread_paths, &index_covered);
        // The store matches a query as a substring of a name or path, so
        // `E/A` finds `Shape/area`; the live side reads it as a path, and the
        // index's rows are held to the same reading. Asked without the
        // leading `/` of an absolute path, the store finds its rows too.
        let cut_short = holds_path_matches_past(&page.rows, page.total, &pattern);
        if cut_short {
            index_bounds.push(LowerBound::IndexPageCapped);
        }
        let matched: Vec<SymbolSearchResult> = page
            .rows
            .into_iter()
            .filter(|row| index_row_matches(row, &pattern))
            .collect();
        lower_bounds.extend(unmerged_overlap(
            live,
            Contribution {
                found: !matched.is_empty(),
                cut_short,
            },
        ));
        count = count.max(matched.len());
        // The merged output contains index rows, so the page's staleness
        // applies to it; the live workspace results are current by nature.
        stale_files = relative_stale_files(ctx, &page.stale_files);
        let mut placed = Vec::new();
        let mut unplaced = Vec::new();
        for mut row in matched.into_iter().map(|r| index_result_output(r, ctx)) {
            if is_stale_row(&row, &stale_files) {
                // A stale row's position is from before its file changed, so
                // the merge, which matches rows by position, may take it only
                // once the grammar has placed it; an unplaced one is kept
                // apart rather than matched to whatever now sits there.
                match changed.place(app, &row).await {
                    Some((line, column)) => {
                        row.line = line;
                        row.column = column;
                    }
                    None => {
                        unplaced.push(row);
                        continue;
                    }
                }
            }
            placed.push(row);
        }
        candidates = merge_symbol_results(candidates, placed);
        candidates.extend(unplaced);
    }

    let mut lower_bounds = {
        let mut bounds = ordered_bounds(detected.shortfall(ctx), index_bounds);
        bounds.extend(lower_bounds);
        let buildable = !matches!(
            route,
            WorkspaceSearchRoute::Forced
                | WorkspaceSearchRoute::IndexRebuilding
                | WorkspaceSearchRoute::IndexUnreadable
        );
        bounds.extend(narrowed_live_answer(&narrowed, &index_covered, buildable));
        if names_an_unenclosed_computed_member(query) {
            bounds.extend(live_only(languages, &index_covered, buildable).map(
                |(languages, indexable)| LowerBound::LiveNameUnasked {
                    languages,
                    indexable,
                },
            ));
        }
        bounds
    };
    lower_bounds.dedup();

    count = count.max(candidates.len());
    let shortfall = coverage_shortfall(
        &index_covered,
        match budget_spent {
            true => LiveLookup::BudgetSpent {
                requested: languages,
            },
            false => LiveLookup::Ran {
                failures: &failures,
                skipped: &skipped,
            },
        },
    );
    let disclosure_route = match index_consulted {
        true => DisclosureRoute::IndexConsulted,
        false => DisclosureRoute::WorkspaceOnly(route),
    };
    let mut route_facts = Vec::from_iter(supplement_unavailable.or(index_unavailable));
    route_facts.extend(unindexed_live_disclosure(
        disclosure_route,
        &degraded,
        &index_covered,
    ));
    route_facts.extend(
        index_currency_disclosure(
            app.store.as_ref(),
            &index_currency,
            &search.currency_languages(index_covered.clone(), detected),
        )
        .await,
    );
    let section = with_coverage_disclosure(
        with_emitted_stale(
            finish_symbol_search(candidates, count, search, app.test_scope(), &shortfall),
            &stale_files,
        )
        // Any emitted language having run timed-out makes the whole
        // list a lower bound — captured when each query ran.
        .with_indexing(indexing),
        &shortfall,
        search.rerun(),
        disclosure_route,
        &lower_bounds,
        &route_facts,
    );
    publish(app, section, search, &stale_files, &mut changed).await;
    Ok(())
}

/// Final shaping shared by every search path: suppress low-value noise,
/// cap emission at `limit`, derive `truncated` from the exact candidate
/// count — never from limit saturation — and publish what the answer could
/// not cover. The shortfall is a parameter because no route may emit a
/// result without stating it: a language missing from a partial answer is
/// hidden better than one missing from an empty answer.
fn finish_symbol_search(
    mut candidates: Vec<SymbolResultOutput>,
    count: usize,
    search: &SymbolSearch<'_>,
    test_scope: &TestScope,
    shortfall: &[Uncovered],
) -> Section<SymbolResultOutput> {
    rank_symbol_results(&mut candidates, search.query, test_scope);
    candidates.truncate(search.limit);

    let hints = symbol_search_hints(search, count, candidates.len());
    let next_commands = symbol_search_next_commands(&candidates, search);
    Section::with_total(candidates, count)
        .with_hints(hints)
        .with_next_commands(next_commands)
        .with_coverage_gaps(shortfall.iter().map(CoverageGap::from).collect())
}

/// Emit a finished answer with the source the search asked for attached to
/// the rows it kept.
async fn publish(
    app: &App,
    mut section: Section<SymbolResultOutput>,
    search: &SymbolSearch<'_>,
    stale_files: &HashSet<String>,
    changed: &mut ChangedFiles,
) {
    attach_source(app, &mut section.items, search.source, stale_files, changed).await;
    let body_paths: Vec<String> = section
        .items
        .iter()
        .enumerate()
        .filter(|(_, row)| row.body.is_some())
        .map(|(index, _)| format!("/items/{index}/body"))
        .collect();
    app.output.print_source(section, &body_paths, None);
}

/// Read each row's source from its file's declarations, as `symbols <file>
/// --symbol` reads them: an index or workspace row carries only where its
/// name is. One read per file, and the grammar's reading of it as well for a
/// row the language server's tree does not place ([`declared_addressing`]).
/// A row takes its position from the declaration it takes its source from,
/// so both describe the file as it is now. A row whose declaration neither
/// read places carries no source rather than a neighbour's.
///
/// [`declared_addressing`]: crate::cli::declared_addressing
async fn attach_source(
    app: &App,
    rows: &mut [SymbolResultOutput],
    source: SymbolSource,
    stale_files: &HashSet<String>,
    changed: &mut ChangedFiles,
) {
    if source == SymbolSource::Location {
        return;
    }
    let options = FindSymbolsOptions::default()
        .with_depth(u32::MAX)
        .with_body();
    let mut declared: HashMap<String, Option<FileSymbols>> = HashMap::new();
    let mut read: HashMap<String, Vec<Symbol>> = HashMap::new();
    for row in rows {
        if is_stale_row(row, stale_files) {
            let Some((line, column)) = changed.place(app, row).await else {
                continue;
            };
            row.line = line;
            row.column = column;
        }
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
        row.signature = declaration.signature.clone();
        if source == SymbolSource::Body {
            row.body = declaration.body.clone();
        }
    }
}

/// The files changed since the index build that this answer has read, each
/// once however many of its stale rows the answer places.
#[derive(Default)]
struct ChangedFiles(HashMap<String, Option<ChangedFile>>);

impl ChangedFiles {
    async fn place(&mut self, app: &App, row: &SymbolResultOutput) -> Option<(u32, u32)> {
        if !self.0.contains_key(&row.file) {
            let read = ChangedFile::read(app, &row.file).await;
            self.0.insert(row.file.clone(), read);
        }
        self.0[&row.file].as_ref()?.place(row)
    }
}

/// A file changed since the index build, as the index's snapshot holds it
/// and as the grammar that built that snapshot reads it now: read once for
/// every stale row it backs.
struct ChangedFile {
    /// How many snapshot rows each path names.
    indexed: HashMap<String, usize>,
    declared: Vec<Symbol>,
}

impl ChangedFile {
    async fn read(app: &App, file: &str) -> Option<Self> {
        // An empty query names every row the file holds; the first read
        // learns how many, so the second counts them all.
        let within = [PathBuf::from(file)];
        let probe = app
            .store
            .search_symbols("", 1, None, None, &within)
            .await
            .ok()?;
        let snapshot = app
            .store
            .search_symbols("", probe.total.max(1), None, None, &within)
            .await
            .ok()?;
        if snapshot.rows.len() < snapshot.total {
            return None;
        }
        let mut indexed = HashMap::new();
        for row in snapshot.rows {
            *indexed
                .entry(row.name_path.unwrap_or(row.name))
                .or_insert(0) += 1;
        }
        let path = app.root().join(file);
        if tokio::fs::metadata(&path).await.ok()?.len() > app.config().search.max_file_size_bytes()
        {
            return None;
        }
        let content = tokio::fs::read_to_string(&path).await.ok()?;
        let declared =
            SymbolExtractor::shared().extract(&path, &content, Language::from_path(&path));
        Some(Self { indexed, declared })
    }

    /// Where a stale row's declaration is now. Its position is from before
    /// the change, so its path has to place it instead, and does only where
    /// it names one declaration of the row's kind both in the snapshot and in
    /// the file now. A path held twice, or once where the snapshot held two,
    /// places nothing: either of the snapshot's could be the one that is gone.
    fn place(&self, row: &SymbolResultOutput) -> Option<(u32, u32)> {
        let path = row.name_path.as_deref().unwrap_or(&row.name);
        if self.indexed.get(path) != Some(&1) {
            return None;
        }
        let mut held = self.declared.iter().filter(|symbol| symbol.path() == path);
        match (held.next(), held.next()) {
            (Some(only), None) if only.kind.as_str() == row.kind => {
                Some((only.location.line, only.location.column))
            }
            _ => None,
        }
    }
}

/// The declaration a row names among its file's declarations as read now: one
/// with its path whose span holds the row, the innermost where such spans
/// nest, whether the read nests them as children (a document tree) or lists
/// them side by side (the grammar's flat list). A path can be declared more
/// than once (overloads, one method in two impl blocks), and a server can list
/// once what the index holds twice (pyright lists a property's setter alone),
/// so the position decides rather than the count. A row's path carries no
/// kind, so it names a declaration whose path does only to tell it from a
/// same-named sibling.
fn declaration_of<'a>(declared: &'a [Symbol], row: &SymbolResultOutput) -> Option<&'a Symbol> {
    fn holding<'a>(
        symbols: &'a [Symbol],
        path: &str,
        position: (u32, u32),
        found: &mut Vec<&'a Symbol>,
    ) {
        for symbol in symbols {
            if (symbol.path() == path || symbol.unqualified_path() == path)
                && symbol.location.spans(position.0, position.1)
            {
                found.push(symbol);
            }
            holding(&symbol.children, path, position, found);
        }
    }
    let mut found = Vec::new();
    holding(
        declared,
        row.name_path.as_deref().unwrap_or(&row.name),
        (row.line, row.column),
        &mut found,
    );
    found
        .into_iter()
        .max_by_key(|symbol| symbol.location.effective_start())
}

/// How often a search waiting on a build reads the index again. A read while
/// a build owns the index answers at once, so looking often costs little.
const BUILD_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(200);

/// The index's page for a symbol query, read once the index has had its build.
///
/// Where no build has completed and the project root is in a repository's
/// work tree, the search builds the index first — the same incremental build
/// `search index build` runs, written to `.symora/` — rather than leave the
/// answer to language servers, whose zero after a long wait reads as absence.
/// Anywhere else the build is left to the caller ([`outside_work_tree`]), as
/// it is where the search may write nothing ([`IndexWrites::Refused`]). A
/// build already running is waited for rather than raced: the read finds it
/// rebuilding and looks again.
///
/// Building and waiting spend the search's own budget (`lsp.timeout_secs`),
/// the one its language servers are asked within, so the whole search
/// answers within it; the live lookup gets what a completed build left. A
/// budget that runs out before a build completes is spent on the build: the
/// index takes no part, no server is asked, and the build goes on — one sent
/// to a daemon runs on there, and one cut off in process resumes with the
/// next build. A cold server's answer is no stand-in for the index: pyright
/// answers a few seconds after it starts, before it has read the tree, with
/// none of the names the index holds, and rust-analyzer not within its
/// readiness wait. The steps go through the store service, so a daemon and
/// an in-process run take the same ones and answer from the same index.
async fn read_index(
    app: &App,
    writes: IndexWrites,
    query: &str,
    rows: usize,
    kind: Option<SymbolKind>,
    language: Option<Language>,
    within: &[PathBuf],
) -> Result<SearchPage<SymbolSearchResult>, IndexAbsence> {
    let budget = std::time::Duration::from_secs(app.config().lsp.timeout_secs);
    let end = crate::infra::deadline::expires_at(budget);
    let spent = || end.is_some_and(|end| tokio::time::Instant::now() >= end);
    let unfinished = || IndexAbsence::Unfinished {
        budget_secs: budget.as_secs(),
    };
    let mut failed = None;
    // Whether the search has met a build that owns the index. A store's read
    // connection answers one request at a time, so a read can still wait
    // there behind other reads; one made while waiting on a build spends the
    // budget as the wait does. The first read is not bounded: a completed
    // index answers it at once, and refusing it for want of budget, which a
    // path query's live lookup may have spent, would leave the index out of
    // an answer it could join.
    let mut waiting = false;
    loop {
        let read = app
            .store
            .search_symbols(query, rows, kind, language, within);
        let read = match waiting {
            true => match crate::infra::deadline::run(budget, async { Ok(read.await) }).await {
                Ok(read) => read,
                Err(_) => return Err(unfinished()),
            },
            false => read.await,
        };
        let error = match read {
            Ok(page) => return Ok(page),
            Err(error) => error,
        };
        match error {
            StoreError::NotInitialized => {
                if let Some(error) = failed {
                    return Err(IndexAbsence::BuildFailed(error));
                }
                // The budget went on a build that stopped without completing.
                if spent() {
                    return Err(unfinished());
                }
                if writes == IndexWrites::Refused {
                    return Err(IndexAbsence::ReadOnly);
                }
                if let Some(why) = outside_work_tree(app.root()).await {
                    return Err(IndexAbsence::NotBuilt {
                        outside_work_tree: why,
                    });
                }
                let built = crate::infra::deadline::run(budget, async {
                    Ok(app.store.index(IndexOptions::default()).await)
                })
                .await;
                match built {
                    Ok(Ok(_)) => {}
                    // Another build took the index first; the next read finds
                    // it rebuilding and waits for it.
                    Ok(Err(StoreError::AlreadyIndexing)) => waiting = true,
                    // The budget ran out first: in process it cut the build
                    // off, and a daemon answers, before the budget's end, that
                    // its build runs on.
                    Err(_) | Ok(Err(StoreError::Rebuilding)) => return Err(unfinished()),
                    // The daemon's answer did not come back within the budget.
                    Ok(Err(StoreError::Unreachable(error)))
                        if spent() && matches!(*error, LspError::Timeout(_)) =>
                    {
                        return Err(unfinished());
                    }
                    Ok(Err(error)) => failed = Some(error),
                }
            }
            StoreError::Rebuilding if spent() => return Err(unfinished()),
            StoreError::Rebuilding => {
                waiting = true;
                let next = tokio::time::Instant::now() + BUILD_POLL_INTERVAL;
                tokio::time::sleep_until(end.map_or(next, |end| next.min(end))).await;
            }
            error if !error.describes_the_store() => return Err(IndexAbsence::Unreachable(error)),
            error => return Err(IndexAbsence::Unreadable(error)),
        }
    }
}

/// Why a search may not build the index of the tree it searches, or `None`
/// where it may: the project root is in a repository's work tree, as git
/// itself reads it — a clone, a directory inside one, a linked worktree, a
/// submodule. A home directory, a downloads folder or an unpacked tarball is
/// none of those, and a build there could walk far more than a project and
/// write an index nobody asked for, so it is left to an explicit
/// `search index build`. Decided by where the root sits, never by how much it
/// holds, and asked in the process that runs the command, so a daemon and an
/// in-process run decide alike. Git's own words say why, where it says no;
/// a git that cannot be run says no as well.
async fn outside_work_tree(root: &Path) -> Option<String> {
    let output = tokio::process::Command::new("git")
        .current_dir(root)
        .args(["rev-parse", "--is-inside-work-tree"])
        .stdin(std::process::Stdio::null())
        .output()
        .await;
    match output {
        Ok(output) if output.status.success() => {
            match String::from_utf8_lossy(&output.stdout).trim() {
                "true" => None,
                // Inside a repository's own directory or a bare one, whose
                // files are git's rather than a project's.
                _ => Some("git reads it as part of a repository's own directory".to_string()),
            }
        }
        Ok(output) => Some(
            String::from_utf8_lossy(&output.stderr)
                .lines()
                .next()
                .unwrap_or("git rev-parse failed")
                .trim()
                .to_string(),
        ),
        Err(error) => Some(format!("git could not be run: {error}")),
    }
}

/// The single language to scope an index `search_symbols` query to: `Some` only
/// for an explicit, recognized `--lang`, so `--lang rust` returns no indexed
/// symbols of another language. An absent or unknown `--lang` leaves the query
/// unscoped.
fn explicit_index_language(language: Option<&str>) -> Option<Language> {
    let lang = Language::parse_or_default(language?);
    (lang != Language::Unknown).then_some(lang)
}

/// Workspace-symbol fan-out outcome: the ranked results plus each failed
/// language with its error, so an empty result can disclose which
/// languages it does not actually cover instead of swallowing them.
struct WorkspaceSymbolLookup {
    results: Vec<SymbolResultOutput>,
    /// Distinct matches the fan-out found, before the emission cap. The
    /// results are overfetched and then cut, so their length is what this
    /// call chose to carry rather than what it saw; a count taken from it
    /// would report a capped list as a complete enumeration.
    total: usize,
    failures: Vec<(Language, LspError)>,
    /// Languages the fan-out never asked, because enough candidates had
    /// already been collected. Their absence from the result says nothing
    /// about them, so they are disclosed exactly as a failure is.
    skipped: Vec<Language>,
    /// The languages whose server answered under degraded workspace
    /// analysis, each with its marker.
    degraded: Vec<(Language, IndexingDegradation)>,
    /// Languages whose server answer reached outside `within`. A server
    /// answers for the whole workspace, so those rows took places in an answer
    /// it may have capped, and matches inside `within` it held back are not
    /// in `total`.
    narrowed: Vec<Language>,
}

impl WorkspaceSymbolLookup {
    /// A lookup that asked no language.
    fn none() -> Self {
        Self {
            results: Vec::new(),
            total: 0,
            failures: Vec::new(),
            skipped: Vec::new(),
            degraded: Vec::new(),
            narrowed: Vec::new(),
        }
    }

    /// The marker the combined rows carry: any degraded language makes them a
    /// lower bound.
    fn indexing(&self) -> Option<IndexingDegradation> {
        self.degraded.iter().map(|(_, marker)| *marker).max()
    }

    fn degraded_languages(&self) -> Vec<Language> {
        self.degraded
            .iter()
            .map(|(language, _)| *language)
            .collect()
    }
}

async fn collect_workspace_symbol_results(
    app: &App,
    query: &str,
    kind: Option<SymbolKind>,
    limit: usize,
    languages: &[Language],
    within: &[PathBuf],
) -> WorkspaceSymbolLookup {
    let ctx = &app.output;
    let mut failures = Vec::new();
    if languages.is_empty() {
        return WorkspaceSymbolLookup::none();
    }
    let mut degraded = Vec::new();

    let names = workspace_names(query);
    let overfetch_limit = if looks_like_symbol_path(query) {
        limit
    } else {
        limit.saturating_mul(4)
    };
    let mut seen = HashSet::new();
    let mut results = Vec::new();
    let mut skipped: Vec<Language> = Vec::new();
    let mut narrowed: Vec<Language> = Vec::new();

    'languages: for (queried, language) in languages.iter().enumerate() {
        if results.len() >= overfetch_limit.saturating_mul(2) {
            skipped.extend_from_slice(&languages[queried..]);
            break;
        }
        let mut symbols = Vec::new();
        let mut indexing = None;
        for asked in &names {
            match app.lsp.workspace_symbols(&asked.name, *language).await {
                Ok(answer) => {
                    indexing = indexing.max(answer.indexing);
                    symbols.extend(answer.data);
                }
                Err(e) => {
                    failures.push((*language, e));
                    continue 'languages;
                }
            }
        }
        degraded.extend(indexing.map(|marker| (*language, marker)));

        Symbol::assign_workspace_paths(&mut symbols);
        let before = symbols.len();
        symbols.retain(|symbol| is_within(ctx, &symbol.location.file, within));
        if symbols.len() < before {
            narrowed.push(*language);
        }

        let filtered = if looks_like_symbol_path(query) {
            SymbolFilter {
                pattern: Some(query),
                include_kinds: kind.as_ref().map(std::slice::from_ref),
                ..SymbolFilter::default()
            }
            .matches(&symbols)
        } else {
            symbols
                .into_iter()
                .filter(|symbol| {
                    kind_matches(symbol, kind.as_ref())
                        && symbol
                            .name
                            .to_ascii_lowercase()
                            .contains(&query.to_ascii_lowercase())
                })
                .collect()
        };

        for symbol in filtered {
            if !answers_for(&symbol.location.file, languages) {
                continue;
            }
            let key = format!(
                "{}:{}:{}:{}",
                symbol.location.file.display(),
                symbol.location.line,
                symbol.location.column,
                symbol.name
            );
            if seen.insert(key) {
                results.push(symbol);
            }
        }
    }

    let total = results.len();
    let mut outputs: Vec<_> = results
        .into_iter()
        .map(|symbol| live_result_output(symbol, "workspace", query, app))
        .collect();
    sort_by_rank(&mut outputs, query, app.test_scope());
    outputs.truncate(overfetch_limit);
    WorkspaceSymbolLookup {
        results: outputs,
        total,
        failures,
        skipped,
        degraded,
        narrowed,
    }
}

/// Whether a file lies at or under one of the project-relative paths a search
/// is confined to; every file does when it names none.
fn is_within(ctx: &OutputContext, file: &Path, within: &[PathBuf]) -> bool {
    within.is_empty() || {
        let relative = PathBuf::from(ctx.relative_path(file));
        within.iter().any(|path| relative.starts_with(path))
    }
}

/// Why a confined symbol search cannot answer for a path it was given, if it
/// cannot.
///
/// Discovery skips hidden paths, so the index holds nothing under one and its
/// zero would read as an answer about it. Content search takes a named hidden
/// path as given and reads it.
fn uncovered_path(app: &App, within: &[PathBuf], query: &str) -> Option<OutputError> {
    let discovery = FileFilter::new(app.root());
    let path = within
        .iter()
        .find(|path| discovery.is_ignored(&app.root().join(path)))?;
    let shown = path.display().to_string();
    Some(
        OutputError::unsupported(format!(
            "Symbol search does not cover {shown}: hidden paths are not indexed"
        ))
        .with_hint(format!(
            "Read its text with `symora search content --path={}{}`.",
            shell_arg(&shown),
            literal_query(query)
                .map(|literal| format!(" -- {}", shell_arg(&literal)))
                .unwrap_or_default()
        )),
    )
}

/// The bound a path-confined live answer is, for the languages it alone
/// answered.
fn narrowed_live_answer(
    narrowed: &[Language],
    answered_by_index: &[Language],
    buildable: bool,
) -> Option<LowerBound> {
    live_only(narrowed, answered_by_index, buildable).map(|(languages, indexable)| {
        LowerBound::LiveAnswerNarrowed {
            languages,
            indexable,
        }
    })
}

/// The languages a shortfall of the live answer bounds, and whether a build
/// can take the server's place for them. Where the index answered a language,
/// its rows already hold every match as of the build, so what the server left
/// out costs that language nothing. `buildable` is whether building the index
/// would answer the search again: not while it is rebuilding or unreadable,
/// nor for a search that bypasses it.
fn live_only(
    languages: &[Language],
    answered_by_index: &[Language],
    buildable: bool,
) -> Option<(Vec<Language>, bool)> {
    let mut languages: Vec<Language> = languages
        .iter()
        .copied()
        .filter(|language| !answered_by_index.contains(language))
        .collect();
    languages.sort_by_key(|language| language.lsp_id());
    languages.dedup();
    let indexable = buildable
        && languages
            .iter()
            .all(|language| crate::services::symbols::SymbolExtractor::is_supported(*language));
    (!languages.is_empty()).then_some((languages, indexable))
}

/// What one source of an answer brought, in the only two terms the union
/// depends on: whether it found anything at all, and whether the rows it
/// found are all still in hand.
#[derive(Clone, Copy, Debug)]
struct Contribution {
    found: bool,
    cut_short: bool,
}

/// Whether the union of a live answer and an index answer can be counted or
/// only bounded from below.
///
/// A path query reaches both sources for the SAME languages, so unlike every
/// other route their answers can name the same symbol and the union is not
/// the sum. Deduplication settles it whenever both sets are in hand; when
/// either was cut short the overlap is unobservable, and the larger source is
/// then a floor under the union rather than a count of it. A source that
/// found nothing leaves no overlap to miss, and the other's total stands.
fn unmerged_overlap(live: Contribution, index: Contribution) -> Option<LowerBound> {
    (live.found && index.found && (live.cut_short || index.cut_short))
        .then_some(LowerBound::UnmergedOverlap)
}

/// Whether a workspace-symbol row belongs to the fan-out that produced it.
/// A server answers for a workspace, not for the language it was chosen by:
/// a TypeScript server with `allowJs` returns rows from `.js` files, and one
/// asked about JavaScript hands back `.ts` ones. Dropping rows that belong to
/// ANOTHER requested language is what makes the fan-out disjoint from an index
/// answer for that language — without it the two sources can count the same
/// symbol twice.
///
/// A path the extension table does not recognise (a shebang script, an
/// extensionless entry point) is kept. What makes that safe is not that the
/// index never holds such a FILE — a build can — but that it never holds a
/// SYMBOL from one: symbol extraction is per language and `Language::Unknown`
/// has no extractor, so no index row exists to double-count against. Dropping
/// the row would discard a real answer a server gave for a file it serves.
fn answers_for(file: &std::path::Path, languages: &[Language]) -> bool {
    match Language::from_path(file) {
        Language::Unknown => true,
        language => languages.contains(&language),
    }
}

/// The requested languages to ask a language server about.
///
/// Everything outside the index's scope, always. Plus everything inside it
/// when the index matched nothing at all — a miss is the one result a server
/// can still improve on, by naming a symbol written since the last build or
/// one declared outside the indexed tree.
///
/// Escalating only from an empty page is also what keeps the two result sets
/// countable as a sum: an index that contributed no rows has nothing for the
/// live answer to overlap with, and one that did is asked about only the
/// languages it does not hold.
fn languages_needing_live_lookup(
    requested: &[Language],
    covered: &[Language],
    index_matched: bool,
) -> Vec<Language> {
    requested
        .iter()
        .copied()
        .filter(|language| !index_matched || !covered.contains(language))
        .collect()
}

/// The union of two result sets, each match kept once. Ranking and the
/// emission cap happen together in `finish_symbol_search`, so the candidate
/// count stays exact and no route can order an answer differently.
fn merge_symbol_results(
    primary: Vec<SymbolResultOutput>,
    secondary: Vec<SymbolResultOutput>,
) -> Vec<SymbolResultOutput> {
    let mut seen = HashSet::new();
    let mut merged = Vec::new();

    for result in primary.into_iter().chain(secondary) {
        let symbol_key = Symbol::unqualified(
            result.name_path.as_deref().unwrap_or(&result.name),
            &result.name,
            &result.kind,
        );
        let key = format!("{}:{}:{}", result.file, result.line, symbol_key);
        if seen.insert(key) {
            merged.push(result);
        }
    }

    merged
}

async fn collect_document_path_results(
    app: &App,
    query: &str,
    kind: Option<SymbolKind>,
    limit: usize,
    languages: &[Language],
    within: &[PathBuf],
    seed_results: &[SymbolResultOutput],
) -> DocumentExpansion {
    let names = workspace_names(query);
    if names.is_empty() {
        return DocumentExpansion::default();
    }

    let mut candidate_files = Vec::new();
    let mut seen_files = HashSet::new();
    let mut capped = false;
    let mut undescribed = false;

    for result in seed_results {
        let file = app.root().join(&result.file);
        if seen_files.insert(file.clone()) {
            candidate_files.push(file);
        }
    }

    let mut failures = Vec::new();
    let mut skipped = Vec::new();
    let mut narrowed = Vec::new();
    if candidate_files.len() < limit {
        for asked in &names {
            // What encloses a computed member is not of the member's kind.
            let kind = kind.filter(|_| !asked.enclosing);
            let seeds = collect_workspace_symbol_results(
                app,
                &asked.name,
                kind,
                limit * 2,
                languages,
                within,
            )
            .await;
            // The leaf requery is a fan-out like any other, and what it could
            // not ask about is a coverage fact — discarding it here would leave
            // the caller publishing a set of languages it never actually
            // covered.
            narrowed.extend(seeds.narrowed);
            failures.extend(seeds.failures);
            skipped.extend(seeds.skipped);
            // The fan-out returns its rows already cut to its own overfetch
            // limit while reporting the total it saw, so seeds can run out here
            // while more existed upstream.
            capped |= seeds.total > seeds.results.len();
            // Reaching the cap on the last seed omitted nothing. Only a seed
            // in a file left unread does.
            for result in seeds.results {
                let file = app.root().join(&result.file);
                if seen_files.contains(&file) {
                    continue;
                }
                if candidate_files.len() >= limit * 2 {
                    capped = true;
                    break;
                }
                seen_files.insert(file.clone());
                candidate_files.push(file);
            }
        }
    }

    let mut expanded = Vec::new();
    let mut seen_symbols = HashSet::new();
    for file in candidate_files {
        let symbols = app
            .lsp
            .find_symbols(&file, FindSymbolsOptions::default().with_depth(10))
            .await;
        let mut symbols = match symbols {
            Ok(symbols) => symbols,
            // A file whose symbols the server would not give up is a gap in
            // the language it belongs to, recorded the way every other
            // per-language failure is rather than silently skipped. A file
            // whose extension names no language cannot be one — a gap names a
            // language, and `--lang unknown` is not a command anyone can run —
            // so it shortens the widening instead.
            Err(e) => {
                let language = Language::from_path(&file);
                if languages.contains(&language) {
                    failures.push((language, e));
                } else {
                    undescribed = true;
                }
                continue;
            }
        };

        crate::models::symbol::Symbol::compute_paths_for_all(&mut symbols);
        let matched = SymbolFilter {
            pattern: Some(query),
            include_kinds: kind.as_ref().map(std::slice::from_ref),
            ..SymbolFilter::default()
        }
        .matches(&symbols);

        for symbol in matched {
            let key = format!(
                "{}:{}:{}:{}",
                symbol.location.file.display(),
                symbol.location.line,
                symbol.location.column,
                symbol.path()
            );
            if seen_symbols.insert(key) {
                expanded.push(live_result_output(symbol, "document", query, app));
            }
        }
    }

    sort_by_rank(&mut expanded, query, app.test_scope());
    capped |= expanded.len() > limit;
    expanded.truncate(limit);
    DocumentExpansion {
        results: expanded,
        capped,
        undescribed,
        failures,
        skipped,
        narrowed,
    }
}

/// What widening a path query into document symbols found, what it could not
/// cover, and whether it had to stop before it was done.
///
/// The expansion is a fan-out of its own: it requeries the leaf across the
/// same languages, so its failures and skips are coverage facts the caller has
/// to publish, and the languages it narrowed bound the answer as the fan-out's
/// own do. `capped` and `undescribed` are narrower and separate: rows left
/// behind by a cap are cured by raising `--limit`, a file no server would
/// describe is not, and only the cap makes the union with an index answer
/// uncountable.
#[derive(Default)]
struct DocumentExpansion {
    results: Vec<SymbolResultOutput>,
    capped: bool,
    undescribed: bool,
    failures: Vec<(Language, LspError)>,
    skipped: Vec<Language>,
    narrowed: Vec<Language>,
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

/// Orders the rows and publishes each one's rank as its `score`, so an index
/// row's own ladder never reaches the output beside a live row's.
fn rank_symbol_results(results: &mut [SymbolResultOutput], query: &str, test_scope: &TestScope) {
    sort_by_rank(results, query, test_scope);
    for result in results.iter_mut() {
        result.score = relevance_of(symbol_rank(query, result.ranked(), test_scope));
    }
}

/// A language server's row in the emitted shape, scored by the rank that
/// orders it.
fn live_result_output(symbol: Symbol, backend: &str, query: &str, app: &App) -> SymbolResultOutput {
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
        backend: Some(backend.to_string()),
        signature: None,
        body: None,
    }
}

/// A name a server's workspace search is asked for, and whether it is the
/// name of what encloses the declaration a pattern names rather than its own.
#[derive(Debug, PartialEq)]
struct ServerName {
    name: String,
    enclosing: bool,
}

/// The names a server's workspace search is asked for to find a pattern's
/// matches: for each way the pattern reads, the name its path ends in, without
/// type parameters or wildcards. A computed member (`[key]`) has no name a
/// query can spell — tsserver's navigation search lists none — so the name of
/// what encloses it is asked instead, and its document lists the member; one
/// that nothing encloses is asked for nowhere.
fn workspace_names(pattern: &str) -> Vec<ServerName> {
    let pattern = PathPattern::parse(pattern.trim());
    let mut names: Vec<ServerName> = Vec::new();
    for path in std::iter::once(pattern.path).chain(pattern.literal) {
        let (name, enclosing) = match PathPattern::split_name(path) {
            (Some(enclosing), name) if PathPattern::is_computed(name) => {
                (PathPattern::split_name(enclosing).1, true)
            }
            (None, name) if PathPattern::is_computed(name) => continue,
            (_, name) => (name, false),
        };
        let name = PathPattern::bare_name(name).trim_matches('*');
        if name.is_empty() {
            continue;
        }
        match names.iter_mut().find(|asked| asked.name == name) {
            Some(asked) => asked.enclosing |= enclosing,
            None => names.push(ServerName {
                name: name.to_string(),
                enclosing,
            }),
        }
    }
    names
}

/// Whether a pattern names a computed member that nothing in it encloses,
/// which no server search can be asked for.
fn names_an_unenclosed_computed_member(pattern: &str) -> bool {
    let pattern = PathPattern::parse(pattern.trim());
    matches!(PathPattern::split_name(pattern.path), (None, name) if PathPattern::is_computed(name))
}

fn kind_matches(
    symbol: &crate::models::symbol::Symbol,
    kind: Option<&crate::models::symbol::SymbolKind>,
) -> bool {
    kind.is_none_or(|expected| &symbol.kind == expected)
}

fn symbol_search_hints(
    search: &SymbolSearch<'_>,
    count: usize,
    result_count: usize,
) -> Vec<String> {
    let truncated = result_count < count;
    if result_count <= 1 && !truncated {
        return Vec::new();
    }

    let mut hints = Vec::new();
    // Only when the emission cap is what bound the list. A count above the
    // rows can also come from matches noise suppression removed, or from a
    // source total larger than the rows in hand — raising `--limit` surfaces
    // neither, so prescribing it would send an agent after results that
    // cannot arrive.
    if truncated && result_count >= search.limit {
        hints.push(Cap::Option("--limit").hint(result_count, count));
    }
    if !looks_like_symbol_path(search.query) {
        hints.push("Query a path such as Class/method or */update for precise matches".to_string());
    }
    if search.language.is_none() {
        hints.push("Add --lang to constrain search in mixed-language workspaces".to_string());
    }
    if search.kind.is_none() {
        hints.push(
            "Add --kind to focus on classes, methods, functions, or other symbol kinds".to_string(),
        );
    }
    hints.truncate(3);
    hints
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
        commands.push(format!("symora map file -- {}", shell_arg(&first.file)));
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
    use crate::cli::response::disclosure::{
        CoverageReason, symbol_coverage_hints, symbol_coverage_next_commands,
    };

    /// A path query is the one route whose two sources answer for the same
    /// languages, so their union is not the sum and `count` is exact only
    /// while both sets are still in hand to deduplicate.
    #[test]
    fn an_overlap_is_counted_when_both_sources_are_whole_and_bounded_otherwise() {
        let cut = Contribution {
            found: true,
            cut_short: true,
        };
        let whole = Contribution {
            found: true,
            cut_short: false,
        };
        let nothing = Contribution {
            found: false,
            cut_short: false,
        };

        assert_eq!(
            unmerged_overlap(cut, cut),
            Some(LowerBound::UnmergedOverlap)
        );
        assert_eq!(
            unmerged_overlap(whole, cut),
            Some(LowerBound::UnmergedOverlap),
            "one whole source does not make the other's cut rows observable"
        );
        assert_eq!(
            unmerged_overlap(cut, whole),
            Some(LowerBound::UnmergedOverlap)
        );
        assert_eq!(unmerged_overlap(whole, whole), None);
        assert_eq!(
            unmerged_overlap(cut, nothing),
            None,
            "a source that found nothing leaves no overlap to miss"
        );
        assert_eq!(unmerged_overlap(nothing, cut), None);
    }

    /// A narrowed server answer bounds only the languages nothing else
    /// answered: the index already holds every match inside the paths for the
    /// languages it covers.
    #[test]
    fn a_narrowed_live_answer_bounds_only_the_languages_it_alone_answered() {
        let narrowed = |languages: Vec<Language>, indexable| {
            Some(LowerBound::LiveAnswerNarrowed {
                languages,
                indexable,
            })
        };
        assert_eq!(narrowed_live_answer(&[], &[], true), None);
        assert_eq!(
            narrowed_live_answer(&[Language::Rust, Language::Go], &[Language::Rust], true),
            narrowed(vec![Language::Go], true)
        );
        assert_eq!(
            narrowed_live_answer(&[Language::Rust, Language::Rust], &[], false),
            narrowed(vec![Language::Rust], false),
            "an index that cannot be built now is no remedy"
        );
        assert_eq!(
            narrowed_live_answer(&[Language::Rust], &[Language::Rust], true),
            None
        );
    }

    #[test]
    fn symbol_hints_are_empty_for_exact_single_result() {
        let hints = symbol_search_hints(&search("SearchCommand/Content", 10), 1, 1);
        assert!(hints.is_empty());
    }

    fn search(query: &str, limit: usize) -> SymbolSearch<'_> {
        SymbolSearch {
            query,
            language: None,
            kind: None,
            within: &[],
            source: SymbolSource::Location,
            limit,
            index_writes: IndexWrites::Allowed,
        }
    }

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
            backend: Some("index".to_string()),
            score: 1.0,
            signature: None,
            body: None,
        }
    }

    /// A row names the declaration with its path whose span holds the row, so
    /// two declarations of one path never trade sources, and one a server
    /// lists once where the index holds two goes only to the row it holds. A
    /// kind qualifier the row's path lacks still names it, and where such
    /// spans nest the innermost is the one, as children or side by side.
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

    #[test]
    fn finish_symbol_search_derives_truncation_from_exact_count() {
        let candidates = vec![
            result("alpha", "src/a.rs"),
            result("beta", "src/b.rs"),
            result("gamma", "src/c.rs"),
        ];
        let section =
            finish_symbol_search(candidates, 3, &search("alpha", 2), &TestScope::new(), &[]);

        assert_eq!(section.count, 3);
        assert_eq!(section.showing, 2);
        assert!(section.truncated);
    }

    /// The disjointness the merged `count` rests on. A server chosen for one
    /// language routinely answers for another it also handles, so a row is
    /// kept on the language of its FILE, not on the language of the request
    /// that produced it — otherwise a JavaScript lookup served by the
    /// TypeScript server returns the very rows the index already counted.
    #[test]
    fn a_fan_out_keeps_only_files_of_the_languages_it_asked_about() {
        use std::path::Path;
        let asked = [Language::JavaScript];
        assert!(answers_for(Path::new("src/b.js"), &asked));
        assert!(!answers_for(Path::new("src/a.ts"), &asked));
        // The language of the request never widens what its answer covers.
        assert!(!answers_for(Path::new("src/a.ts"), &[Language::Rust]));
        // A file no language claims is attributable to none of them.
        assert!(
            answers_for(Path::new("bin/deploy"), &asked),
            "an unrecognised path is not in the index either, so keeping it cannot double-count"
        );
        // Both asked for, both kept — the fan-out's own domain is honored.
        let both = [Language::TypeScript, Language::JavaScript];
        assert!(answers_for(Path::new("src/a.ts"), &both));
        assert!(answers_for(Path::new("src/b.js"), &both));
    }

    #[test]
    fn explicit_index_language_scopes_only_a_recognized_lang() {
        // A recognized --lang scopes the index query (no cross-language leak);
        // an absent or unknown --lang leaves it unscoped.
        assert_eq!(explicit_index_language(Some("rust")), Some(Language::Rust));
        assert_eq!(explicit_index_language(Some("lua")), Some(Language::Lua));
        assert_eq!(explicit_index_language(None), None);
        assert_eq!(explicit_index_language(Some("not-a-language")), None);
    }

    /// The shortfall an answer publishes is the shortfall it was built
    /// with — a route cannot emit a result without stating what it could
    /// not cover, and that statement does not depend on the result being
    /// empty: a language missing from a partial answer is hidden better
    /// than one missing from an empty one.
    #[test]
    fn a_partial_answer_publishes_its_shortfall_too() {
        let shortfall = vec![Uncovered {
            language: Language::Go,
            reason: CoverageReason::ServerNotInstalled,
            message: None,
            budget_spent: false,
        }];
        let published = vec![CoverageGap {
            language: "go".to_string(),
            reason: "server_not_installed".to_string(),
            message: None,
        }];
        let partial = finish_symbol_search(
            vec![result("foo", "src/a.rs")],
            1,
            &search("foo", 10),
            &TestScope::new(),
            &shortfall,
        );
        assert_eq!(partial.coverage_gaps, published);

        let empty =
            finish_symbol_search(vec![], 0, &search("foo", 10), &TestScope::new(), &shortfall);
        assert_eq!(empty.coverage_gaps, published);

        let complete = finish_symbol_search(
            vec![result("foo", "src/a.rs")],
            1,
            &search("foo", 10),
            &TestScope::new(),
            &[],
        );
        assert!(complete.coverage_gaps.is_empty());
    }

    #[test]
    fn a_covered_language_that_matched_is_answered_from_the_index() {
        assert!(
            languages_needing_live_lookup(&[Language::Rust], &[Language::Rust, Language::Go], true)
                .is_empty()
        );
        // An uncovered language has no other source, matched or not.
        assert_eq!(
            languages_needing_live_lookup(&[Language::Lua], &[Language::Rust], true),
            vec![Language::Lua]
        );
        // A bare query spanning both narrows to the uncovered half.
        assert_eq!(
            languages_needing_live_lookup(
                &[Language::Rust, Language::Lua, Language::Markdown],
                &[Language::Rust],
                true
            ),
            vec![Language::Lua, Language::Markdown]
        );
        // A build that covered nothing leaves every language to the server.
        assert_eq!(
            languages_needing_live_lookup(&[Language::Rust], &[], true),
            vec![Language::Rust]
        );
    }

    /// A symbol written since the last build is in the tree and not in the
    /// index. If a miss stopped at the index, the search would report the
    /// symbol does not exist.
    #[test]
    fn a_miss_is_carried_to_the_language_server_even_for_a_covered_language() {
        assert_eq!(
            languages_needing_live_lookup(
                &[Language::Rust, Language::Go],
                &[Language::Rust, Language::Go],
                false
            ),
            vec![Language::Rust, Language::Go]
        );
    }

    #[test]
    fn finish_symbol_search_complete_results_are_not_truncated() {
        let candidates = vec![result("alpha", "src/a.rs")];
        let section =
            finish_symbol_search(candidates, 1, &search("alpha", 10), &TestScope::new(), &[]);

        assert_eq!(section.count, 1);
        assert_eq!(section.showing, 1);
        assert!(!section.truncated);
    }

    fn gaps(failures: &[(Language, LspError)], vouched: &[Language]) -> Vec<Uncovered> {
        coverage_shortfall(
            vouched,
            LiveLookup::Ran {
                failures,
                skipped: &[],
            },
        )
    }

    /// A stale row is placed by its path only where the path names one
    /// declaration of the row's kind in the snapshot and in the file now: a
    /// function turned class, a path held twice on either side, or one gone,
    /// places nothing.
    #[test]
    fn a_stale_row_is_placed_only_by_a_path_that_names_one_declaration_then_and_now() {
        let declared = |path: &str, kind: SymbolKind, line: u32| {
            let mut symbol = Symbol::new(
                path.rsplit('/').next().unwrap().to_string(),
                kind,
                crate::models::symbol::Location::point(PathBuf::from("m.py"), line, 5),
            );
            symbol.name_path = Some(path.to_string());
            symbol
        };
        let file = ChangedFile {
            indexed: HashMap::from([
                ("start".to_string(), 1),
                ("config".to_string(), 1),
                ("port".to_string(), 2),
                ("stop".to_string(), 1),
                ("gone".to_string(), 1),
            ]),
            declared: vec![
                declared("start", SymbolKind::Function, 6),
                declared("config", SymbolKind::Class, 9),
                declared("port", SymbolKind::Function, 12),
                declared("stop", SymbolKind::Function, 15),
                declared("stop", SymbolKind::Function, 18),
            ],
        };
        let row = |path: &str| SymbolResultOutput {
            name: path.to_string(),
            name_path: Some(path.to_string()),
            ..result(path, "m.py")
        };

        assert_eq!(file.place(&row("start")), Some((6, 5)));
        assert_eq!(file.place(&row("config")), None);
        assert_eq!(file.place(&row("port")), None);
        assert_eq!(file.place(&row("stop")), None);
        assert_eq!(file.place(&row("gone")), None);
    }

    /// The merge keeps one row per declaration, and a live row's kind
    /// qualifier, which an index row never carries, does not make two.
    #[test]
    fn a_merge_keeps_one_row_of_a_declaration_whatever_its_qualifier() {
        let row = |path: &str, line: u32, backend: &str| SymbolResultOutput {
            name_path: Some(path.to_string()),
            kind: "struct".to_string(),
            line,
            backend: Some(backend.to_string()),
            ..result("Widget", "lib.rs")
        };
        let merged = merge_symbol_results(
            vec![row("Widget[struct]", 5, "document")],
            vec![row("Widget", 5, "index"), row("Widget", 7, "index")],
        );
        let kept: Vec<_> = merged
            .iter()
            .map(|row| format!("{}@{}", row.backend.as_deref().unwrap(), row.line))
            .collect();
        assert_eq!(kept, ["document@5", "index@7"]);
    }

    /// A path query's page is short of path matches only while its last row
    /// is one, case aside: the store orders them ahead of every other row.
    #[test]
    fn a_page_is_short_of_path_matches_only_while_it_ends_among_them() {
        let page = |paths: &[&str]| -> Vec<SymbolSearchResult> {
            paths
                .iter()
                .map(|path| SymbolSearchResult {
                    name: path.rsplit('/').next().unwrap().to_string(),
                    name_path: Some(path.to_string()),
                    kind: SymbolKind::Function,
                    file: PathBuf::from("a.py"),
                    line: 1,
                    column: 1,
                    container: None,
                    score: 1.0,
                })
                .collect()
        };
        let past = |paths: &[&str], total: usize, pattern: &str| {
            holds_path_matches_past(&page(paths), total, &PathPattern::parse(pattern))
        };
        assert!(past(&["E/a", "X/E/a"], 5, "E/a"));
        assert!(past(&["E/a", "x/e/A"], 5, "E/a"));
        assert!(!past(&["E/a", "Shape/area"], 5, "E/a"));
        assert!(!past(&["a", "K1/a"], 5, "/a"));
        assert!(!past(&["E/a", "X/E/a"], 2, "E/a"));
        assert!(past(&["E/a", "X/E/a"], 5, "E/a[function]"));
    }

    /// An index row answers a pattern by its path, and the kind a pattern's
    /// qualifier names by the kind the index records beside it; the store is
    /// asked for the path alone.
    #[test]
    fn an_index_row_answers_a_qualified_pattern_by_its_recorded_kind() {
        let row = |path: &str, kind: SymbolKind| SymbolSearchResult {
            name: PathPattern::split_name(path).1.to_string(),
            name_path: Some(path.to_string()),
            kind,
            file: PathBuf::from("a.py"),
            line: 1,
            column: 1,
            container: None,
            score: 1.0,
        };
        let answers = |row: &SymbolSearchResult, pattern: &str| {
            index_row_matches(row, &PathPattern::parse(pattern))
        };
        assert!(answers(&row("C/x", SymbolKind::Function), "C/x"));
        assert!(answers(&row("C/x", SymbolKind::Function), "C/x[function]"));
        assert!(!answers(&row("C/x", SymbolKind::Variable), "C/x[function]"));
        assert!(answers(&row("C/x", SymbolKind::Variable), "/C/x[variable]"));

        let operator = row("Derived/operator/", SymbolKind::Function);
        assert!(answers(&operator, "Derived/operator/[function]"));
        assert!(answers(&operator, "operator/[function]"));
        assert!(!answers(&operator, "operator/[method]"));
        let computed = row("C/[key]", SymbolKind::Method);
        assert!(answers(&computed, "C/[key]"));
        assert!(!answers(&computed, "C/[method]"));

        let budget = candidate_budget(10);
        fn query(pattern: &str) -> (&str, usize) {
            store_path_query(&PathPattern::parse(pattern), 10)
        }
        assert_eq!(query("/C/x[function]"), ("C/x", budget));
        assert_eq!(query("C/x"), ("C/x", budget));
        assert_eq!(query("C/[key]"), ("C/", usize::MAX));
    }

    /// A server is asked for the name each reading of a pattern ends in, and
    /// for what encloses a computed member, which no server search lists. A
    /// name that only begins with a bracket is asked for as it is spelled.
    #[test]
    fn a_server_is_asked_for_names_it_can_list() {
        let asked = |pattern| -> Vec<(String, bool)> {
            workspace_names(pattern)
                .into_iter()
                .map(|asked| (asked.name, asked.enclosing))
                .collect()
        };
        let own = |name: &str| (name.to_string(), false);
        let enclosing = |name: &str| (name.to_string(), true);
        assert_eq!(asked("Shape/area"), [own("area")]);
        assert_eq!(asked("*/area[method]"), [own("area")]);
        assert_eq!(asked("Foo[A]"), [own("Foo")]);
        assert_eq!(asked("C/[Symbol.iterator]"), [enclosing("C")]);
        assert_eq!(asked("C/[key][method]"), [enclosing("C")]);
        assert_eq!(asked("C/[key]"), [own("C/"), enclosing("C")]);
        assert_eq!(asked("Derived/operator/"), [own("operator/")]);
        assert_eq!(
            asked("Derived/operator/[method]"),
            [own("operator/"), enclosing("operator")]
        );
        assert_eq!(asked("Grid/[]"), [own("[]")]);
        assert_eq!(asked("[]="), [own("[]=")]);
        assert!(asked("[key]").is_empty());

        assert!(names_an_unenclosed_computed_member("[key]"));
        assert!(names_an_unenclosed_computed_member("/[key]"));
        assert!(!names_an_unenclosed_computed_member("C/[key]"));
        assert!(!names_an_unenclosed_computed_member("[]"));
    }

    /// A follow-up re-runs the search it follows: the same kind, language and
    /// source, changed only where its remedy is about one of them, as a
    /// never-searched language is about the language.
    #[test]
    fn a_follow_up_reruns_the_search_it_follows() {
        let search = SymbolSearch {
            kind: Some(SymbolKind::Function),
            source: SymbolSource::Body,
            ..search("alpha", 2)
        };
        let rows = [result("alpha", "src/a.rs"), result("alpha", "src/b.rs")];
        let commands = symbol_search_next_commands(&rows, &search);
        assert!(
            commands
                .contains(&"symora search symbols --kind='function' --body -- 'alpha'".to_string()),
            "{commands:?}"
        );

        let unreached = coverage_shortfall(
            &[],
            LiveLookup::Ran {
                failures: &[],
                skipped: &[Language::Go],
            },
        );
        assert_eq!(
            symbol_coverage_next_commands(
                search.rerun(),
                &unreached,
                DisclosureRoute::IndexConsulted
            ),
            ["symora search symbols --lang go --kind='function' --body -- 'alpha'"]
        );

        let search = SymbolSearch {
            language: Some("rust"),
            ..search
        };
        let failures = vec![server_failure(Language::Rust)];
        assert_eq!(
            symbol_coverage_next_commands(
                search.rerun(),
                &gaps(&failures, &[]),
                DisclosureRoute::WorkspaceOnly(WorkspaceSearchRoute::Forced)
            ),
            [
                "symora search symbols --lang='rust' --kind='function' --body -- 'alpha'",
                "symora doctor rust"
            ]
        );
    }

    /// A language the fan-out stopped before reaching is as unanswered as
    /// one whose server failed: the result says nothing about it, so it
    /// says so.
    #[test]
    fn a_language_the_fan_out_never_asked_is_disclosed() {
        let shortfall = coverage_shortfall(
            &[Language::Rust],
            LiveLookup::Ran {
                failures: &[],
                skipped: &[Language::Go, Language::Rust],
            },
        );
        assert_eq!(shortfall.len(), 1);
        assert_eq!(shortfall[0].language, Language::Go);
        assert_eq!(shortfall[0].reason, CoverageReason::NotSearched);

        // Every route words it and offers the remedy — the structured gap
        // and the prose come from the same set, so neither can be alone.
        for route in [
            DisclosureRoute::IndexConsulted,
            DisclosureRoute::WorkspaceOnly(WorkspaceSearchRoute::IndexNotBuilt),
            DisclosureRoute::WorkspaceOnly(WorkspaceSearchRoute::IndexUnreadable),
        ] {
            let section = with_coverage_disclosure(
                Section::with_total(Vec::<SymbolResultOutput>::new(), 0),
                &shortfall,
                search("common", 10).rerun(),
                route,
                &[],
                &[],
            );
            assert!(section.hints[0].contains("never searched"), "{route:?}");
            assert_eq!(
                section.next_commands,
                vec!["symora search symbols --lang go -- 'common'"],
                "{route:?}"
            );
        }
    }

    #[test]
    fn coverage_disclosure_fires_for_an_uncovered_language_with_a_failed_server() {
        let failures = vec![(
            Language::Lua,
            LspError::ServerNotInstalled {
                name: "lua-language-server".to_string(),
                searched: Vec::new(),
                install_hint: "brew install lua-language-server".to_string(),
            },
        )];
        let shortfall = gaps(&failures, &[Language::Rust]);

        assert_eq!(shortfall.len(), 1);
        assert_eq!(shortfall[0].language, Language::Lua);
        assert_eq!(shortfall[0].reason, CoverageReason::ServerNotInstalled);

        let hints = symbol_coverage_hints(&shortfall, DisclosureRoute::IndexConsulted);
        assert_eq!(hints.len(), 1);
        assert!(hints[0].contains("lua"));
        assert!(hints[0].contains("server_not_installed"));
        assert_eq!(
            symbol_coverage_next_commands(
                search("q", 10).rerun(),
                &shortfall,
                DisclosureRoute::IndexConsulted
            ),
            vec![
                "symora search content --lang lua -- 'q'",
                "symora doctor lua"
            ]
        );
    }

    #[test]
    fn coverage_disclosure_silent_for_a_language_the_index_answered_for() {
        // The index answered for Rust in this very call: a failed server
        // does not make its zero non-exhaustive, so nothing is disclosed.
        let failures = vec![(
            Language::Rust,
            LspError::ServerNotInstalled {
                name: "rust-analyzer".to_string(),
                searched: Vec::new(),
                install_hint: "rustup component add rust-analyzer".to_string(),
            },
        )];
        let shortfall = gaps(&failures, &[Language::Rust]);
        assert!(shortfall.is_empty());
        assert!(symbol_coverage_hints(&shortfall, DisclosureRoute::IndexConsulted).is_empty());
        assert!(
            symbol_coverage_next_commands(
                search("q", 10).rerun(),
                &shortfall,
                DisclosureRoute::IndexConsulted
            )
            .is_empty()
        );
    }

    /// A language the binary CAN extract but this build did not index is
    /// answered live, so a failed server leaves a gap the index cannot fill.
    #[test]
    fn coverage_disclosure_fires_for_an_extractor_language_outside_the_build_scope() {
        let failures = vec![(
            Language::Go,
            LspError::ServerNotInstalled {
                name: "gopls".to_string(),
                searched: Vec::new(),
                install_hint: "go install golang.org/x/tools/gopls@latest".to_string(),
            },
        )];
        let shortfall = gaps(&failures, &[Language::Rust]);
        assert_eq!(shortfall.len(), 1);
        assert_eq!(shortfall[0].language, Language::Go);
        assert_eq!(
            symbol_coverage_next_commands(
                search("q", 10).rerun(),
                &shortfall,
                DisclosureRoute::IndexConsulted
            ),
            vec!["symora search content --lang go -- 'q'", "symora doctor go"]
        );
    }

    /// A dead server must not turn a covered language into a coverage gap.
    /// The build covers rust, so rust is not missing from the answer's domain;
    /// what the dead server cost is the confirmation that the zero still holds
    /// on disk, which is a currency question and is answered against the tree
    /// (`search_symbols_zero_is_authoritative_until_the_tree_moves`).
    #[test]
    fn a_covered_language_is_never_a_gap_however_its_server_fared() {
        let failures = vec![(
            Language::Rust,
            LspError::ServerNotInstalled {
                name: "rust-analyzer".to_string(),
                searched: Vec::new(),
                install_hint: "rustup component add rust-analyzer".to_string(),
            },
        )];
        assert!(gaps(&failures, &[Language::Rust]).is_empty());
        // A language the build does not cover is genuinely outside the
        // answer's domain, and stays a gap.
        assert_eq!(gaps(&failures, &[]).len(), 1);
    }

    /// A route that never asks a language server discloses what the index
    /// does not hold — and only that. A language the index holds WAS
    /// searched, so its lack of a match is an answer, not a gap; calling
    /// it `not_indexed` would name a cause that is false and send the
    /// agent to rebuild an index that is already there.
    #[test]
    fn an_index_only_route_discloses_only_what_the_index_lacks() {
        let shortfall = coverage_shortfall(
            &[Language::Rust],
            LiveLookup::NotRun {
                requested: &[Language::Rust, Language::Go],
            },
        );
        assert_eq!(shortfall.len(), 1);
        assert_eq!(shortfall[0].language, Language::Go);
        assert_eq!(shortfall[0].reason, CoverageReason::NotIndexed);
        assert!(
            symbol_coverage_hints(&shortfall, DisclosureRoute::IndexConsulted)[0]
                .contains("wildcard")
        );

        assert!(
            coverage_shortfall(
                &[Language::Rust],
                LiveLookup::NotRun {
                    requested: &[Language::Rust],
                },
            )
            .is_empty()
        );
    }

    #[test]
    fn coverage_disclosure_silent_with_no_failures() {
        assert!(gaps(&[], &[Language::Rust]).is_empty());
    }

    fn server_failure(language: Language) -> (Language, LspError) {
        (
            language,
            LspError::ServerNotInstalled {
                name: "server".to_string(),
                searched: Vec::new(),
                install_hint: "install it".to_string(),
            },
        )
    }

    /// A built index covering rust + the rust LSP failing + a path-like query:
    /// the index answered for rust in this same call, so its zero covers
    /// rust — no coverage claim, no index-build no-op.
    #[test]
    fn index_answered_route_stays_bare_for_a_covered_failure() {
        let failures = vec![server_failure(Language::Rust)];
        let shortfall = gaps(&failures, &[Language::Rust]);
        let section = with_coverage_disclosure(
            Section::with_total(Vec::<SymbolResultOutput>::new(), 0),
            &shortfall,
            search("Nonexistent/missing_xyz", 10).rerun(),
            DisclosureRoute::IndexConsulted,
            &[],
            &[],
        );
        assert!(section.hints.is_empty());
        assert!(section.next_commands.is_empty());
    }

    /// With the index answered, a failure outside what it covered is a
    /// genuine gap and gets the index path's hint/command family — never a
    /// `search index build` that would not cover the language.
    #[test]
    fn index_answered_route_steers_uncovered_failure_to_content_search() {
        let failures = vec![server_failure(Language::Lua)];
        let shortfall = gaps(&failures, &[Language::Rust]);
        let section = with_coverage_disclosure(
            Section::with_total(Vec::<SymbolResultOutput>::new(), 0),
            &shortfall,
            search("Mod/handler", 10).rerun(),
            DisclosureRoute::IndexConsulted,
            &[],
            &[],
        );
        assert_eq!(section.hints.len(), 1);
        assert!(section.hints[0].contains("lua"));
        assert!(section.hints[0].contains("not authoritative for"));
        // The remedy is a LITERAL text search, so the path structure a symbol
        // query carries is stripped from it: `Mod/handler` names a container
        // and what it holds, and no source file contains that spelling.
        assert_eq!(
            section.next_commands,
            vec![
                "symora search content --lang lua -- 'handler'",
                "symora doctor lua"
            ]
        );
    }

    /// A search outside a work tree builds no index, so the build is the
    /// remedy for a language its extractor covers — offered once, beside the
    /// fact that says why the search did not run it.
    #[test]
    fn index_not_built_route_steers_extractor_covered_failure_to_index_build() {
        let failures = vec![server_failure(Language::Rust)];
        let search = search("alpha", 10);
        let declined = IndexAbsence::NotBuilt {
            outside_work_tree: "fatal: not a git repository".to_string(),
        };
        assert_eq!(declined.route(), Some(WorkspaceSearchRoute::IndexNotBuilt));
        let section = with_coverage_disclosure(
            Section::with_total(Vec::<SymbolResultOutput>::new(), 0),
            &gaps(&failures, &[]),
            search.rerun(),
            DisclosureRoute::WorkspaceOnly(WorkspaceSearchRoute::IndexNotBuilt),
            &[],
            &Vec::from_iter(declined.disclosure(search.rerun())),
        );
        assert!(
            section.hints[0].contains("only for a git work tree"),
            "{:?}",
            section.hints
        );
        assert!(section.hints[1].contains("workspace symbol lookup failed"));
        assert!(section.hints[1].contains("server_not_installed"));
        assert_eq!(
            section.next_commands,
            vec!["symora search index build", "symora doctor rust"]
        );
    }

    /// `search index build` can never help a language with no extractor;
    /// the unbuilt-index route steers those to content search instead.
    #[test]
    fn index_not_built_route_never_suggests_index_build_for_extractor_less_language() {
        let language = Language::all()
            .into_iter()
            .find(|language| !crate::services::symbols::SymbolExtractor::is_supported(*language))
            .expect("a language with no extraction query");
        let failures = vec![server_failure(language)];
        let section = with_coverage_disclosure(
            Section::with_total(Vec::<SymbolResultOutput>::new(), 0),
            &gaps(&failures, &[]),
            search("alpha", 10).rerun(),
            DisclosureRoute::WorkspaceOnly(WorkspaceSearchRoute::IndexNotBuilt),
            &[],
            &[],
        );
        assert_eq!(section.hints.len(), 1);
        assert!(section.hints[0].contains(language.lsp_id()));
        assert_eq!(
            section.next_commands,
            vec![
                format!("symora search content --lang {language} -- 'alpha'"),
                format!("symora doctor {language}"),
            ]
        );
    }

    /// A search whose build of a never-built index failed answers from its
    /// language servers, and says what kept the index out beside what the
    /// servers could not cover. It never prescribes the build it just ran:
    /// the remedy left is the name's text, read by a content search.
    #[test]
    fn a_failed_build_steers_to_the_text_rather_than_another_build() {
        let failures = vec![server_failure(Language::Rust)];
        let search = search("alpha", 10);
        let failed =
            IndexAbsence::BuildFailed(StoreError::Io(std::io::Error::other("Permission denied")));
        let section = with_coverage_disclosure(
            Section::with_total(Vec::<SymbolResultOutput>::new(), 0),
            &gaps(&failures, &[]),
            search.rerun(),
            DisclosureRoute::WorkspaceOnly(failed.route().unwrap()),
            &[],
            &Vec::from_iter(failed.disclosure(search.rerun())),
        );
        assert!(
            section.hints[0].contains("could not be built"),
            "{:?}",
            section.hints
        );
        assert!(section.hints[1].contains("workspace symbol lookup failed"));
        assert_eq!(
            section.next_commands,
            vec!["symora search content -- 'alpha'", "symora doctor rust"]
        );
    }

    /// Where the index answered and its last build left out a language a
    /// server answered alone without confirming readiness, a build is
    /// advised; nowhere a build changes nothing — a search that bypassed the
    /// index, or one whose own build of it failed.
    #[test]
    fn a_build_is_advised_only_where_it_would_answer() {
        let narrowed = unindexed_live_disclosure(
            DisclosureRoute::IndexConsulted,
            &[Language::Python],
            &[Language::Rust],
        )
        .expect("a build without --lang adds python");
        assert!(narrowed.0.contains("left out python"), "{}", narrowed.0);
        assert_eq!(narrowed.1, "symora search index build");
        let confined =
            unindexed_live_disclosure(DisclosureRoute::IndexConsulted, &[Language::Python], &[])
                .expect("a build answers a language confined away from the built ones");
        assert!(confined.0.contains("left out python"), "{}", confined.0);
        assert!(
            unindexed_live_disclosure(DisclosureRoute::IndexConsulted, &[], &[Language::Rust])
                .is_none(),
            "a server that confirmed readiness answered in full"
        );
        assert!(
            unindexed_live_disclosure(
                DisclosureRoute::IndexConsulted,
                &[Language::Rust],
                &[Language::Rust]
            )
            .is_none(),
            "the index already answers rust"
        );
        for bypassed in [
            WorkspaceSearchRoute::Forced,
            WorkspaceSearchRoute::IndexRebuilding,
            WorkspaceSearchRoute::IndexUnreadable,
        ] {
            assert!(
                unindexed_live_disclosure(
                    DisclosureRoute::WorkspaceOnly(bypassed),
                    &[Language::Rust],
                    &[]
                )
                .is_none(),
                "{bypassed:?}: a search the index took no part in gains nothing from a build"
            );
        }
        let extractorless = Language::all()
            .into_iter()
            .find(|language| {
                language.is_code()
                    && !crate::services::symbols::SymbolExtractor::is_supported(*language)
            })
            .expect("some code language has no extractor");
        assert!(
            unindexed_live_disclosure(
                DisclosureRoute::IndexConsulted,
                &[extractorless],
                &[Language::Rust]
            )
            .is_none()
        );
    }

    /// A forced live lookup skipped the index deliberately; the cure is
    /// dropping the flag so the index can answer, not rebuilding it.
    #[test]
    fn forced_route_suggests_dropping_the_flag() {
        let failures = vec![server_failure(Language::Rust)];
        let section = with_coverage_disclosure(
            Section::with_total(Vec::<SymbolResultOutput>::new(), 0),
            &gaps(&failures, &[]),
            search("alpha", 10).rerun(),
            DisclosureRoute::WorkspaceOnly(WorkspaceSearchRoute::Forced),
            &[],
            &[],
        );
        assert_eq!(section.hints.len(), 1);
        assert!(section.hints[0].contains("workspace symbol lookup failed"));
        assert_eq!(
            section.next_commands,
            vec!["symora search symbols -- 'alpha'", "symora doctor rust"]
        );
    }

    /// A non-empty answer discloses its shortfall too. A missing language
    /// hides better among results than in an empty list: the agent reads
    /// the rows it got as the whole answer.
    #[test]
    fn workspace_failure_disclosure_reaches_non_empty_results() {
        let failures = vec![server_failure(Language::Rust)];
        let section = with_coverage_disclosure(
            Section::with_total(vec![result("alpha", "src/a.rs")], 1),
            &gaps(&failures, &[]),
            search("alpha", 10).rerun(),
            DisclosureRoute::WorkspaceOnly(WorkspaceSearchRoute::IndexUnreadable),
            &[],
            &[],
        );
        assert_eq!(section.hints.len(), 1);
        assert!(section.hints[0].contains("rust"));
        assert!(!section.next_commands.is_empty());
    }

    /// A workspace-symbol row must carry the same `name_path` the index and
    /// documentSymbol surfaces emit: a structural impl self type collapses to
    /// its nominal head (so a path copied from `search` resolves under
    /// `symbols`/`edit`), while plain and module-qualified containers keep
    /// their path.
    #[test]
    fn workspace_name_path_matches_the_index_self_type_segment() {
        use crate::models::symbol::Location;
        use std::path::PathBuf;
        let m = |container: &str| {
            Symbol::new(
                "tm".to_string(),
                SymbolKind::Method,
                Location::point(PathBuf::from("a.rs"), 1, 1),
            )
            .with_container(container)
            .workspace_name_path()
        };
        // structural self types collapse to their first nominal head
        assert_eq!(m("(Foo, Bar)").as_deref(), Some("Foo/tm"));
        assert_eq!(m("[Elem; 4]").as_deref(), Some("Elem/tm"));
        assert_eq!(m("*const Ptr").as_deref(), Some("Ptr/tm"));
        assert_eq!(m("<Qual as Baz>::Out").as_deref(), Some("Qual/tm"));
        // a module-qualified self type reduces to the bare type, exactly as the
        // index does — both call `self_type_segment` (`fn_mod::Named` → `Named`)
        assert_eq!(m("Language").as_deref(), Some("Language/tm"));
        assert_eq!(m("fn_mod::Named").as_deref(), Some("Named/tm"));
    }
}
