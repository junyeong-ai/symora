use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use clap::Args;
use serde::Serialize;

use crate::app::App;
use crate::cli::analysis::{LocationAnalysis, callables_holding};
use crate::cli::response::disclosure::{Cap, with_cap};
use crate::cli::response::{
    BodyOmission, CallHierarchyOutput, LocationOutput, PositionOutput, RefOutput, Section,
    TargetOutput, TestOutput, TypeInfoOutput,
};
use crate::cli::supertypes::{Given, Supertypes};
use crate::cli::utils::{find_named_at_position, find_symbol_at_position, shell_arg};
use crate::cli::{LocationArg, OutputError};

use super::common::{anchor_of, lsp_error_at};
use crate::error::LspError;
use crate::models::lsp::{CallHierarchyItem, FindSymbolsOptions};
use crate::models::symbol::Symbol;
use crate::services::TestScope;
use crate::services::lsp::LspService;
use crate::utils::estimate_tokens;

#[derive(Args, Debug)]
pub struct ContextArgs {
    #[command(flatten)]
    pub loc: LocationArg,

    /// Include every section (callers, callees, types, tests) and the
    /// target's body under --body-tokens
    #[arg(short, long)]
    pub all: bool,

    /// Include callers (incoming calls)
    #[arg(long)]
    pub callers: bool,

    /// Include callees (outgoing calls)
    #[arg(long)]
    pub callees: bool,

    /// Include type definitions used
    #[arg(long)]
    pub types: bool,

    /// Include the tests whose code references the target: references in
    /// test files or in regions compiled only under test
    #[arg(long)]
    pub tests: bool,

    /// Include source body of target symbol
    #[arg(long)]
    pub body: bool,

    /// Attach complete bodies under --body-tokens: target first, then callees and types
    #[arg(long)]
    pub with_bodies: bool,

    /// Shared approximate token budget for requested bodies (whole bodies only)
    #[arg(long, default_value_t = crate::constants::defaults::CONTEXT_BODY_TOKENS)]
    pub body_tokens: usize,
}

/// Context response with pure fact data
#[derive(Debug, Serialize)]
pub struct ContextOutput {
    /// Target symbol information
    pub target: TargetOutput,
    /// The target's workspace member, where the Python server resolves it
    /// elsewhere (`member_shadowed`) or is not known to resolve it here
    /// (`member_unresolved`): references, callers and callees reaching it
    /// from other files are then not established.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub coverage_gaps: Vec<crate::cli::response::CoverageGap>,
    /// Reference summary (pure fact)
    pub refs: RefOutput,
    /// What the reference summary does not settle. Omitted when it settles it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hints: Vec<String>,
    /// Callers (optional)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub callers: Option<Section<CallHierarchyOutput>>,
    /// Callees (optional)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub callees: Option<Section<CallHierarchyOutput>>,
    /// Type definitions (optional)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub types: Option<Section<TypeInfoOutput>>,
    /// Related tests (optional)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tests: Option<Section<TestOutput>>,
}

struct ContextParams {
    calls: usize,
    tests: usize,
}

pub async fn execute(args: ContextArgs, app: &App) -> Result<()> {
    let ctx = &app.output;
    let loc = args.loc.parse()?.resolve(None)?;
    let config = app.config();
    let params = ContextParams {
        calls: config.lsp.calls_limit,
        tests: config.lsp.tests_limit,
    };

    let analysis = match anchor_of(
        app,
        &loc,
        FindSymbolsOptions::default().with_body().with_depth(10),
    )
    .await
    {
        Ok(anchor) => LocationAnalysis::for_anchor(app.lsp.as_ref(), anchor, ctx.root()).await,
        Err(e) => Err(e),
    };
    let analysis = match analysis {
        Ok(a) => a,
        Err(e) => {
            ctx.print_error(lsp_error_at(e, &ctx.relative_path(&loc.file)));
            return Ok(());
        }
    };

    let member = crate::cli::python_members::qualifier(app, &analysis.anchor().file);
    let mut response = fetch_context(
        app.lsp.as_ref(),
        &args,
        ctx.root(),
        app.test_scope(),
        &params,
        analysis,
    )
    .await;
    if let Some(member) = member {
        response.hints.insert(0, member.hint.clone());
        response.coverage_gaps.push(member.coverage_gap());
    }

    let mut body_paths = Vec::new();
    if response.target.body.is_some() {
        body_paths.push("/target/body".to_string());
    }
    if let Some(section) = &response.callees {
        for (index, item) in section.items.iter().enumerate() {
            if item.body.is_some() {
                body_paths.push(format!("/callees/items/{index}/body"));
            }
        }
    }
    if let Some(section) = &response.types {
        for (index, item) in section.items.iter().enumerate() {
            if item.body.is_some() {
                body_paths.push(format!("/types/items/{index}/body"));
            }
        }
    }
    ctx.print_source(response, &body_paths, None);
    Ok(())
}

async fn fetch_context(
    lsp: &dyn LspService,
    args: &ContextArgs,
    root: &Path,
    test_scope: &TestScope,
    params: &ContextParams,
    analysis: LocationAnalysis,
) -> ContextOutput {
    let resolved_line = analysis.anchor.line;
    let resolved_column = analysis.anchor.column;

    let mut target = {
        let mut t = TargetOutput::from_analysis(&analysis, root);
        if let Some(sym) = analysis.target() {
            t = t.with_signature(sym.signature.clone());
            if args.body || args.all || args.with_bodies {
                t = t.with_body(sym.body.clone());
            }
        }
        t
    };

    // `refs` here is a summary, not a list — nothing to cap, and `count`
    // is the true total the output contract promises.
    let classified = analysis.classify(test_scope);

    let refs_summary = RefOutput {
        count: classified.total,
        test: classified.test,
        prod: classified.prod,
        files: Some(classified.unique_files),
        modules: Some(classified.unique_modules),
        is_exported: analysis.is_exported(),
        // Disclose a warming-index lower bound on the same query the `refs`
        // command discloses it for; the summary counts are otherwise read as
        // authoritative.
        indexing: analysis.indexing(),
        incomplete: analysis.omits_input(root),
    };

    let file = analysis.anchor.file.as_path();

    // Fetch optional sections in parallel
    let want_callers = args.callers || args.all;
    let want_callees = args.callees || args.all;
    let want_types = args.types || args.all;
    let want_tests = args.tests || args.all;

    let (callers, mut callees, mut types, tests) = tokio::join!(
        async {
            if want_callers {
                Some(
                    fetch_calls(
                        lsp,
                        file,
                        resolved_line,
                        resolved_column,
                        root,
                        params.calls,
                        true,
                    )
                    .await,
                )
            } else {
                None
            }
        },
        async {
            if want_callees {
                Some(
                    fetch_calls(
                        lsp,
                        file,
                        resolved_line,
                        resolved_column,
                        root,
                        params.calls,
                        false,
                    )
                    .await,
                )
            } else {
                None
            }
        },
        async {
            if want_types {
                Some(fetch_types(lsp, file, resolved_line, resolved_column, root).await)
            } else {
                None
            }
        },
        async {
            if want_tests {
                Some(fetch_tests(lsp, &classified.test_refs, root, params.tests).await)
            } else {
                None
            }
        },
    );

    let mut remaining = args.body_tokens;
    if let Some(body) = &target.body
        && !admit_body(body, &mut remaining)
    {
        target.body = None;
        target.body_omitted = Some(BodyOmission::TokenBudget);
    }
    if args.with_bodies {
        apply_section_bodies(lsp, root, remaining, callees.as_mut(), types.as_mut()).await;
    }

    let uncounted = Supertypes::new(lsp, root)
        .hints_of(&analysis, Given::ReferencesAndCallers)
        .await;
    ContextOutput {
        target,
        coverage_gaps: Vec::new(),
        refs: refs_summary,
        hints: analysis
            .member_reach_hint()
            .into_iter()
            .chain(uncounted)
            .chain(analysis.anchor().outside_project_hint(root, "references"))
            .collect(),
        callers,
        callees,
        types,
        tests,
    }
}

/// Attach whole bodies in display order, callees before types. Oversized
/// bodies leave the budget for later items; an exhausted budget skips all
/// further body lookups. Each qualifying section reports `bodies_included`.
async fn apply_section_bodies(
    lsp: &dyn LspService,
    root: &Path,
    budget_tokens: usize,
    callees: Option<&mut Section<CallHierarchyOutput>>,
    types: Option<&mut Section<TypeInfoOutput>>,
) {
    let mut remaining = budget_tokens;
    let mut symbols_by_file: HashMap<PathBuf, Vec<Symbol>> = HashMap::new();

    if let Some(section) = callees
        && section.error.is_none()
        && section.showing > 0
    {
        let mut admitted = 0;
        for item in &mut section.items {
            item.body = None;
            item.body_omitted = None;
            if remaining == 0 {
                item.body_omitted = Some(BodyOmission::TokenBudget);
                continue;
            }
            // Joining an already-absolute path replaces the base, so
            // out-of-root locations (emitted absolute) resolve too.
            let file = root.join(&item.location.file);
            if let Some(body) = resolve_body(
                lsp,
                &file,
                item.location.line,
                item.location.column,
                &item.name,
                &mut symbols_by_file,
            )
            .await
            {
                if admit_body(body, &mut remaining) {
                    item.body = Some(body.to_owned());
                    admitted += 1;
                } else {
                    item.body_omitted = Some(BodyOmission::TokenBudget);
                }
            }
        }
        section.bodies_included = Some(admitted);
    }

    if let Some(section) = types
        && section.error.is_none()
        && section.showing > 0
    {
        let mut admitted = 0;
        for item in &mut section.items {
            item.body = None;
            item.body_omitted = None;
            if remaining == 0 {
                item.body_omitted = Some(BodyOmission::TokenBudget);
                continue;
            }
            let file = root.join(&item.location.file);
            if let Some(body) = resolve_body(
                lsp,
                &file,
                item.location.line,
                item.location.column,
                &item.name,
                &mut symbols_by_file,
            )
            .await
            {
                if admit_body(body, &mut remaining) {
                    item.body = Some(body.to_owned());
                    admitted += 1;
                } else {
                    item.body_omitted = Some(BodyOmission::TokenBudget);
                }
            }
        }
        section.bodies_included = Some(admitted);
    }
}

/// Resolve the complete tree-sitter body of the symbol at `line:column`
/// in `file`, memoizing one `find_symbols` call per file (a failed fetch
/// memoizes an empty tree — one attempt per file). Column-precise
/// resolution falls back to line-only, then the resolved symbol must
/// match `expected_name` — a mismatch signals position drift, where the
/// body would belong to a different symbol, so it fails closed to
/// omission rather than attaching a plausible-but-wrong body.
async fn resolve_body<'a>(
    lsp: &dyn LspService,
    file: &Path,
    line: u32,
    column: u32,
    expected_name: &str,
    symbols_by_file: &'a mut HashMap<PathBuf, Vec<Symbol>>,
) -> Option<&'a str> {
    if !symbols_by_file.contains_key(file) {
        let symbols = lsp
            .find_symbols(file, FindSymbolsOptions::default().with_body())
            .await
            .unwrap_or_default();
        symbols_by_file.insert(file.to_path_buf(), symbols);
    }
    let symbols = &symbols_by_file[file];
    let symbol = find_symbol_at_position(symbols, line, Some(column))
        .or_else(|| find_symbol_at_position(symbols, line, None))?;
    if !is_same_symbol_name(expected_name, &symbol.name) {
        return None;
    }
    symbol.body.as_deref().filter(|b| !b.is_empty())
}

fn admit_body(body: &str, remaining: &mut usize) -> bool {
    let cost = estimate_tokens(body);
    if cost > *remaining {
        return false;
    }
    *remaining -= cost;
    true
}

/// True when the two names denote the same symbol: exact, or one is the
/// `::`/`.`-qualified form of the other (e.g. `Type.method` vs `method`).
/// Both names come from the same language server, so a mismatch means
/// the position resolved to a different symbol.
fn is_same_symbol_name(item_name: &str, symbol_name: &str) -> bool {
    if item_name == symbol_name {
        return true;
    }
    let qualified_tail = |qualified: &str, tail: &str| {
        qualified.ends_with(&format!("::{tail}")) || qualified.ends_with(&format!(".{tail}"))
    };
    qualified_tail(item_name, symbol_name) || qualified_tail(symbol_name, item_name)
}

async fn fetch_calls(
    lsp: &dyn LspService,
    file: &Path,
    line: u32,
    column: u32,
    root: &Path,
    limit: usize,
    incoming: bool,
) -> Section<CallHierarchyOutput> {
    let result: Result<crate::models::lsp::Indexed<Vec<CallHierarchyItem>>, _> = if incoming {
        lsp.incoming_calls(file, line, column).await
    } else {
        lsp.outgoing_calls(file, line, column).await
    };

    match result {
        Ok(calls) => {
            let total = calls.data.len();
            let items: Vec<CallHierarchyOutput> = calls
                .data
                .iter()
                .take(limit)
                .map(|c| match incoming {
                    true => CallHierarchyOutput::caller(c, root),
                    false => CallHierarchyOutput::callee(c, root),
                })
                .collect();
            let file_rel = file
                .strip_prefix(root)
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| file.display().to_string());
            with_cap(
                Section::with_total(items, total)
                    .with_next_commands(call_hierarchy_next_commands(
                        incoming, &file_rel, line, column, total, limit,
                    ))
                    // The same computation-time marker every cross-file
                    // section carries: a cold-start caller/callee list is a
                    // lower bound and must say so.
                    .with_indexing(calls.indexing),
                Cap::Config("lsp.calls_limit"),
            )
        }
        Err(e) => Section::error(section_error(e, || {
            let anchor = shell_arg(&format!("{}:{line}:{column}", file.display()));
            OutputError::unsupported("Call hierarchy is not supported at this position")
                .with_hint(format!("Use `symora refs -- {anchor}` for usages."))
        })),
    }
}

/// Truncation-only steering for a callers/callees section: the per-call
/// cap is config-only (`lsp.calls_limit` has no `context` flag), so the
/// standalone command with `--limit <total>` is the one runnable way to
/// see the complete list. Complete sections emit nothing.
fn call_hierarchy_next_commands(
    incoming: bool,
    file_rel: &str,
    line: u32,
    column: u32,
    total: usize,
    limit: usize,
) -> Vec<String> {
    if total > limit {
        vec![format!(
            "symora {} --limit {total} -- {}",
            if incoming { "callers" } else { "callees" },
            shell_arg(&format!("{file_rel}:{line}:{column}"))
        )]
    } else {
        Vec::new()
    }
}

async fn fetch_types(
    lsp: &dyn LspService,
    file: &Path,
    line: u32,
    column: u32,
    root: &Path,
) -> Section<TypeInfoOutput> {
    match lsp.goto_type_definition(file, line, column).await {
        Ok(answer) => {
            let mut items = Vec::with_capacity(answer.data.len());
            for type_loc in &answer.data {
                let type_symbols = lsp
                    .find_symbols(&type_loc.file, FindSymbolsOptions::default())
                    .await
                    .unwrap_or_default();

                // Named by the declaration whose name the answer is on: a
                // one-line `interface Order { id: string }` also covers `id`.
                let type_sym = find_named_at_position(
                    &type_symbols,
                    type_loc.line,
                    type_loc.column,
                )
                .or_else(|| {
                    find_symbol_at_position(&type_symbols, type_loc.line, Some(type_loc.column))
                });
                items.push(TypeInfoOutput {
                    name: type_sym
                        .map(|s| s.name.clone())
                        .unwrap_or_else(|| "unknown".to_string()),
                    kind: type_sym
                        .map(|s| s.kind.to_string())
                        .unwrap_or_else(|| "type".to_string()),
                    location: LocationOutput::from_location(type_loc, root),
                    body: None,
                    body_omitted: None,
                });
            }
            Section::new(items).with_indexing(answer.indexing)
        }
        Err(e) => Section::error(section_error(e, || {
            OutputError::unsupported("Type definition lookup is not supported at this position")
                .with_hint(format!(
                    "Use `symora hover -- {}` or inspect the target body in this context output \
                     instead.",
                    shell_arg(&format!("{}:{line}:{column}", file.display())),
                ))
        })),
    }
}

/// A section's failure, mapped by its type as the same failure is for a
/// command's error, so a spent budget reads `timeout` with its hint; where
/// the server lacks the section's capability, the section's own refusal
/// built by `unsupported`, which names what answers instead.
fn section_error(error: LspError, unsupported: impl FnOnce() -> OutputError) -> OutputError {
    match error.is_unsupported() {
        true => unsupported(),
        false => error.into(),
    }
}

/// The distinct tests that exercise the target: for each reference the scope
/// classified as test code, the callable it runs in, as callers are read off
/// references ([`callables_holding`]).
///
/// The alternative — scanning backwards for annotation text — cannot tell
/// `test(` in a spec file from a call to a function named `test`, and every
/// language needs its own vocabulary of markers to guess with. Asking the
/// symbol tree which callable owns the position is one question, exact for
/// every language that serves document symbols.
///
/// A test that touches the target twice is one test, so the answer is a set:
/// the same callable resolved again adds no entry, and each entry keeps the
/// first reference that reached it. `count` is what that set held before the
/// emission cap, so a capped list says so rather than presenting its head as
/// the whole. A test file whose declarations cannot be read leaves its tests
/// unknown, so the section is that read's failure rather than a list
/// without them. Each test is given at its own declaration, the reference
/// it makes nested as its `call_site`, as a caller is.
async fn fetch_tests(
    lsp: &dyn LspService,
    test_refs: &[&crate::models::symbol::Location],
    root: &Path,
    limit: usize,
) -> Section<TestOutput> {
    let mut symbols_by_file: HashMap<PathBuf, Vec<Symbol>> = HashMap::new();
    for r in test_refs {
        if !symbols_by_file.contains_key(&r.file) {
            match lsp
                .find_symbols(&r.file, FindSymbolsOptions::default().with_depth(10))
                .await
            {
                Ok(symbols) => symbols_by_file.insert(r.file.clone(), symbols),
                Err(error) => return Section::error(error),
            };
        }
    }
    let mut items: Vec<TestOutput> = callables_holding(test_refs.iter().copied(), |file| {
        symbols_by_file.get(file).map(Vec::as_slice)
    })
    .expect("every test file's symbols were read")
    .into_iter()
    .map(|(test, reference)| TestOutput {
        name: test.name_path.clone().unwrap_or_else(|| test.name.clone()),
        location: LocationOutput::from_location(&test.location, root),
        call_site: PositionOutput::from_location(reference),
    })
    .collect();

    let found = items.len();
    items.truncate(limit);
    with_cap(
        Section::with_total(items, found),
        Cap::Config("lsp.tests_limit"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    use async_trait::async_trait;

    use crate::error::LspError;
    use crate::models::lsp::{
        ApplyActionResult, CodeAction, HoverInfo, Indexed, PrepareRenameResult, RenameResult,
    };
    use crate::models::symbol::{Language, Location, SymbolKind};

    #[test]
    fn truncated_callers_steer_to_callers_with_limit() {
        assert_eq!(
            call_hierarchy_next_commands(true, "f.rs", 12, 4, 12, 8),
            vec!["symora callers --limit 12 -- 'f.rs:12:4'"]
        );
    }

    #[test]
    fn complete_calls_emit_nothing() {
        assert!(call_hierarchy_next_commands(true, "f.rs", 12, 4, 8, 8).is_empty());
        assert!(call_hierarchy_next_commands(false, "f.rs", 12, 4, 0, 8).is_empty());
    }

    #[test]
    fn callees_use_callees_command() {
        assert_eq!(
            call_hierarchy_next_commands(false, "f.rs", 12, 4, 9, 8),
            vec!["symora callees --limit 9 -- 'f.rs:12:4'"]
        );
    }

    #[test]
    fn same_symbol_name_accepts_exact_and_qualified_tails() {
        assert!(is_same_symbol_name("process", "process"));
        assert!(is_same_symbol_name("Handler::process", "process"));
        assert!(is_same_symbol_name("process", "Handler::process"));
        assert!(is_same_symbol_name("Handler.process", "process"));
        assert!(is_same_symbol_name("process", "Handler.process"));
    }

    #[test]
    fn same_symbol_name_rejects_different_symbols() {
        assert!(!is_same_symbol_name("process", "prepare"));
        assert!(!is_same_symbol_name("Handler::process", "prepare"));
        // A bare suffix without a qualification separator is a different
        // identifier, not a qualified form.
        assert!(!is_same_symbol_name("reprocess", "process"));
        assert!(!is_same_symbol_name("process", "reprocess"));
    }

    #[test]
    fn budget_fit_admits_an_exact_fit_boundary() {
        // 8 chars = exactly 2 tokens under the 4-chars-per-token estimate.
        let mut remaining = 2;
        assert!(admit_body("12345678", &mut remaining));
        assert_eq!(remaining, 0);
    }

    #[tokio::test]
    async fn budget_fit_skips_an_oversized_body_and_admits_a_smaller_later_one() {
        let root = Path::new("/repo");
        let file = root.join("src/a.rs");
        let big = "x".repeat(100); // 25 tokens
        let small = "y".repeat(20); // 5 tokens
        let stub = stub_with(vec![(
            "/repo/src/a.rs",
            vec![
                body_symbol("alpha", &file, 10, 12, &big),
                body_symbol("beta", &file, 20, 22, &small),
            ],
        )]);
        let mut callees = Section::new(vec![
            callee_item("alpha", "src/a.rs", 10),
            callee_item("beta", "src/a.rs", 20),
        ]);

        apply_section_bodies(&stub, root, 10, Some(&mut callees), None).await;

        assert_eq!(callees.items[0].body, None);
        assert!(matches!(
            callees.items[0].body_omitted,
            Some(BodyOmission::TokenBudget)
        ));
        assert_eq!(callees.items[1].body.as_deref(), Some(small.as_str()));
        assert!(callees.items[1].body_omitted.is_none());
        assert_eq!(callees.bodies_included, Some(1));
        assert_eq!(*stub.symbol_requests.lock().unwrap(), vec![file]);
    }

    #[test]
    fn budget_fit_shares_remaining_across_sequential_calls() {
        let mut remaining = 12;
        assert!(admit_body(&"a".repeat(40), &mut remaining)); // 10 tokens
        assert_eq!(remaining, 2);
        // The second (types) call only sees what the first left over.
        assert!(!admit_body(&"b".repeat(40), &mut remaining));
        assert_eq!(remaining, 2);
    }

    #[test]
    fn budget_fit_admits_nothing_under_a_zero_budget() {
        let mut remaining = 0;
        assert!(!admit_body("fn f() {}", &mut remaining));
        assert_eq!(remaining, 0);
    }

    /// Body-lookup stub: serves canned per-file `documentSymbol` trees
    /// with bodies, and type definitions. `failure`, where set, answers the
    /// call hierarchy, type definitions and a file it has no tree for, as
    /// a section's reads fail. Every other `LspService` method is unreachable
    /// from the sections and panics loudly if that ever changes.
    struct BodyLookupStub {
        symbols_by_file: HashMap<PathBuf, Vec<Symbol>>,
        type_definitions: Vec<Location>,
        symbol_requests: std::sync::Mutex<Vec<PathBuf>>,
        failure: Option<fn() -> LspError>,
    }

    impl BodyLookupStub {
        fn failed(&self) -> LspError {
            (self.failure.expect("a failure to answer with"))()
        }
    }

    fn body_symbol(name: &str, file: &Path, line: u32, end_line: u32, body: &str) -> Symbol {
        Symbol::new(
            name.to_string(),
            SymbolKind::Function,
            Location::full(file.to_path_buf(), line, 1, line, 1, end_line, 1),
        )
        .with_body(body.to_string())
    }

    #[async_trait]
    impl LspService for BodyLookupStub {
        async fn find_symbols(
            &self,
            file: &Path,
            _options: FindSymbolsOptions,
        ) -> Result<Vec<Symbol>, LspError> {
            self.symbol_requests
                .lock()
                .unwrap()
                .push(file.to_path_buf());
            match (self.symbols_by_file.get(file), self.failure) {
                (Some(symbols), _) => Ok(symbols.clone()),
                (None, Some(_)) => Err(self.failed()),
                (None, None) => Err(LspError::server_error_friendly(
                    -1,
                    "no symbols".to_string(),
                )),
            }
        }

        async fn workspace_symbols(
            &self,
            _query: &str,
            _language: Language,
        ) -> Result<crate::models::lsp::Indexed<Vec<Symbol>>, LspError> {
            unreachable!()
        }
        async fn find_references(
            &self,
            _file: &Path,
            _line: u32,
            _column: u32,
        ) -> Result<crate::models::lsp::Indexed<Vec<Location>>, LspError> {
            unreachable!()
        }
        async fn goto_definition(
            &self,
            _file: &Path,
            _line: u32,
            _column: u32,
        ) -> Result<Indexed<Option<crate::models::lsp::Definition>>, LspError> {
            unreachable!()
        }
        async fn goto_type_definition(
            &self,
            _file: &Path,
            _line: u32,
            _column: u32,
        ) -> Result<Indexed<Vec<Location>>, LspError> {
            match self.failure {
                Some(_) => Err(self.failed()),
                None => Ok(Indexed::complete(self.type_definitions.clone())),
            }
        }
        async fn find_implementations(
            &self,
            _file: &Path,
            _line: u32,
            _column: u32,
        ) -> Result<crate::models::lsp::Indexed<Vec<Location>>, LspError> {
            unreachable!()
        }
        async fn hover(
            &self,
            _file: &Path,
            _line: u32,
            _column: u32,
        ) -> Result<Indexed<Option<HoverInfo>>, LspError> {
            unreachable!()
        }
        async fn diagnostics(
            &self,
            _file: &Path,
        ) -> Result<crate::models::diagnostic::DiagnosticsReport, LspError> {
            unreachable!()
        }
        async fn prepare_rename(
            &self,
            _file: &Path,
            _line: u32,
            _column: u32,
        ) -> Result<Option<PrepareRenameResult>, LspError> {
            unreachable!()
        }
        async fn rename(
            &self,
            _file: &Path,
            _line: u32,
            _column: u32,
            _new_name: &str,
        ) -> Result<Indexed<Option<RenameResult>>, LspError> {
            unreachable!()
        }
        async fn incoming_calls(
            &self,
            _file: &Path,
            _line: u32,
            _column: u32,
        ) -> Result<crate::models::lsp::Indexed<Vec<CallHierarchyItem>>, LspError> {
            Err(self.failed())
        }
        async fn outgoing_calls(
            &self,
            _file: &Path,
            _line: u32,
            _column: u32,
        ) -> Result<crate::models::lsp::Indexed<Vec<CallHierarchyItem>>, LspError> {
            Err(self.failed())
        }
        async fn code_actions(
            &self,
            _file: &Path,
            _line: u32,
            _column: u32,
        ) -> Result<Vec<CodeAction>, LspError> {
            unreachable!()
        }
        async fn apply_code_action(
            &self,
            _file: &Path,
            _action: &CodeAction,
        ) -> Result<ApplyActionResult, LspError> {
            unreachable!()
        }
    }

    fn callee_item(name: &str, file: &str, line: u32) -> CallHierarchyOutput {
        CallHierarchyOutput {
            name: name.to_string(),
            kind: "function".to_string(),
            location: LocationOutput {
                file: file.to_string(),
                line,
                column: 1,
                end_line: None,
                end_column: None,
                snippet: None,
                degraded_column: None,
            },
            call_site: None,
            body: None,
            body_omitted: None,
        }
    }

    fn type_item(name: &str, file: &str, line: u32) -> TypeInfoOutput {
        TypeInfoOutput {
            name: name.to_string(),
            kind: "struct".to_string(),
            location: LocationOutput {
                file: file.to_string(),
                line,
                column: 1,
                end_line: None,
                end_column: None,
                snippet: None,
                degraded_column: None,
            },
            body: None,
            body_omitted: None,
        }
    }

    fn stub_with(symbols: Vec<(&str, Vec<Symbol>)>) -> BodyLookupStub {
        BodyLookupStub {
            symbols_by_file: symbols
                .into_iter()
                .map(|(file, syms)| (PathBuf::from(file), syms))
                .collect(),
            type_definitions: Vec::new(),
            symbol_requests: std::sync::Mutex::new(Vec::new()),
            failure: None,
        }
    }

    /// A section whose read failed carries that failure mapped by its type,
    /// as the command's own error would be: a spent budget is `timeout`,
    /// naming `lsp.timeout_secs`, and a lost daemon `lsp_unavailable`. Only a
    /// capability the server lacks reads as the section's own refusal, with
    /// what answers instead.
    #[tokio::test]
    async fn a_failed_section_reads_as_its_failure_is_typed() {
        use crate::cli::ErrorCode;

        let file = Path::new("/repo/src/a.rs");
        let root = Path::new("/repo");
        let failing = |failure: fn() -> LspError| BodyLookupStub {
            failure: Some(failure),
            ..stub_with(Vec::new())
        };

        let spent = failing(|| LspError::timeout("LSP work exceeded its shared time budget"));
        let lost = failing(|| LspError::ConnectionLost("incoming_calls".into()));
        for (stub, code) in [
            (&spent, ErrorCode::Timeout),
            (&lost, ErrorCode::LspUnavailable),
        ] {
            let sections = [
                fetch_calls(stub, file, 3, 4, root, 8, true).await.error,
                fetch_calls(stub, file, 3, 4, root, 8, false).await.error,
                fetch_types(stub, file, 3, 4, root).await.error,
            ];
            for error in sections {
                let error = error.expect("the failure is the section's error");
                assert_eq!(error.code, code, "{error:?}");
                assert!(error.hint.is_some(), "{error:?}");
            }
        }
        let error = fetch_types(&spent, file, 3, 4, root).await.error.unwrap();
        assert!(
            error.hint.as_deref().unwrap().contains("lsp.timeout_secs"),
            "{error:?}"
        );

        let unsupported = failing(|| {
            LspError::feature_not_supported(Language::Python, "pyright", "call hierarchy", "")
        });
        let callers = fetch_calls(&unsupported, file, 3, 4, root, 8, true)
            .await
            .error
            .unwrap();
        assert_eq!(callers.code, ErrorCode::Unsupported);
        assert!(callers.hint.unwrap().contains("symora refs"));
        let types = fetch_types(&unsupported, file, 3, 4, root)
            .await
            .error
            .unwrap();
        assert_eq!(types.code, ErrorCode::Unsupported);
        assert!(types.hint.unwrap().contains("symora hover"));
    }

    /// The tests a test file's declarations would name are unknown where
    /// that file cannot be read, so the section is the read's failure rather
    /// than a list missing them.
    #[tokio::test]
    async fn a_test_file_that_cannot_be_read_fails_the_tests_section() {
        use crate::cli::ErrorCode;

        let read = Path::new("/repo/tests/read.rs");
        let unread = Path::new("/repo/tests/unread.rs");
        let stub = BodyLookupStub {
            failure: Some(|| LspError::timeout("LSP work exceeded its shared time budget")),
            ..stub_with(vec![(
                "/repo/tests/read.rs",
                vec![body_symbol("reads", read, 1, 5, "fn reads() {}")],
            )])
        };
        let references = [
            Location::point(read.to_path_buf(), 2, 5),
            Location::point(unread.to_path_buf(), 2, 5),
        ];
        let references: Vec<&Location> = references.iter().collect();

        let section = fetch_tests(&stub, &references, Path::new("/repo"), 10).await;
        assert!(section.items.is_empty(), "{:?}", section.items);
        assert_eq!(
            section.error.map(|error| error.code),
            Some(ErrorCode::Timeout)
        );

        let section = fetch_tests(&stub, &references[..1], Path::new("/repo"), 10).await;
        assert!(section.error.is_none());
        assert_eq!(section.count, 1);
    }

    #[tokio::test]
    async fn a_type_is_named_by_the_declaration_its_name_is_on() {
        let models = Path::new("/repo/src/models.ts");
        // `export interface Order { id: string }`: one line, two declarations.
        let order = Symbol::new(
            "Order".to_string(),
            SymbolKind::Interface,
            Location::full(models.to_path_buf(), 4, 18, 4, 1, 4, 38).with_name_end(4, 23),
        )
        .with_children(vec![Symbol::new(
            "id".to_string(),
            SymbolKind::Property,
            Location::full(models.to_path_buf(), 4, 26, 4, 26, 4, 36).with_name_end(4, 28),
        )]);
        let mut stub = stub_with(vec![("/repo/src/models.ts", vec![order])]);
        stub.type_definitions = vec![Location::point(models.to_path_buf(), 4, 18)];

        let section = fetch_types(
            &stub,
            Path::new("/repo/src/checkout.ts"),
            48,
            9,
            Path::new("/repo"),
        )
        .await;

        assert_eq!(section.items[0].name, "Order");
        assert_eq!(section.items[0].kind, "interface");
    }

    #[tokio::test]
    async fn bodies_attach_in_display_order_with_disclosed_count() {
        let root = Path::new("/repo");
        let file = Path::new("/repo/src/a.rs");
        let stub = stub_with(vec![(
            "/repo/src/a.rs",
            vec![
                body_symbol("alpha", file, 10, 12, "fn alpha() { 1 }"),
                body_symbol("beta", file, 20, 22, "fn beta() { 2 }"),
            ],
        )]);
        let mut callees = Some(Section::new(vec![
            callee_item("alpha", "src/a.rs", 10),
            callee_item("beta", "src/a.rs", 20),
        ]));

        apply_section_bodies(&stub, root, 1000, callees.as_mut(), None).await;

        let section = callees.unwrap();
        assert_eq!(section.items[0].body.as_deref(), Some("fn alpha() { 1 }"));
        assert_eq!(section.items[1].body.as_deref(), Some("fn beta() { 2 }"));
        assert_eq!(section.bodies_included, Some(2));
        assert_eq!(
            *stub.symbol_requests.lock().unwrap(),
            vec![file.to_path_buf()]
        );
    }

    #[tokio::test]
    async fn exhausting_callee_budget_skips_remaining_callee_and_type_lookups() {
        let root = Path::new("/repo");
        let file = root.join("src/a.rs");
        let body = "fn alpha() { 1 }";
        let stub = stub_with(vec![(
            "/repo/src/a.rs",
            vec![body_symbol("alpha", &file, 10, 12, body)],
        )]);
        let mut callees = Section::new(vec![
            callee_item("alpha", "src/a.rs", 10),
            callee_item("beta", "src/b.rs", 20),
        ]);
        let mut types = Section::new(vec![type_item("MyType", "src/t.rs", 5)]);

        apply_section_bodies(
            &stub,
            root,
            estimate_tokens(body),
            Some(&mut callees),
            Some(&mut types),
        )
        .await;

        assert_eq!(*stub.symbol_requests.lock().unwrap(), vec![file]);
        assert_eq!(callees.items[0].body.as_deref(), Some(body));
        assert_eq!(callees.items[1].body, None);
        assert!(matches!(
            callees.items[1].body_omitted,
            Some(BodyOmission::TokenBudget)
        ));
        assert_eq!(callees.bodies_included, Some(1));
        assert_eq!(types.items[0].body, None);
        assert!(matches!(
            types.items[0].body_omitted,
            Some(BodyOmission::TokenBudget)
        ));
        assert_eq!(types.bodies_included, Some(0));
    }

    #[tokio::test]
    async fn exhausting_type_budget_skips_remaining_type_lookups() {
        let root = Path::new("/repo");
        let file = root.join("src/t.rs");
        let body = "struct MyType { x: u32 }";
        let stub = stub_with(vec![(
            "/repo/src/t.rs",
            vec![body_symbol("MyType", &file, 5, 9, body)],
        )]);
        let mut types = Section::new(vec![
            type_item("MyType", "src/t.rs", 5),
            type_item("OtherType", "src/other.rs", 15),
        ]);

        apply_section_bodies(&stub, root, estimate_tokens(body), None, Some(&mut types)).await;

        assert_eq!(*stub.symbol_requests.lock().unwrap(), vec![file]);
        assert_eq!(types.items[0].body.as_deref(), Some(body));
        assert_eq!(types.items[1].body, None);
        assert!(matches!(
            types.items[1].body_omitted,
            Some(BodyOmission::TokenBudget)
        ));
        assert_eq!(types.bodies_included, Some(1));
    }

    #[tokio::test]
    async fn unresolvable_file_omits_its_body_and_the_pass_continues() {
        let root = Path::new("/repo");
        let file = Path::new("/repo/src/a.rs");
        let stub = stub_with(vec![(
            "/repo/src/a.rs",
            vec![body_symbol("alpha", file, 10, 12, "fn alpha() { 1 }")],
        )]);
        let mut callees = Some(Section::new(vec![
            callee_item("ghost", "src/missing.rs", 5),
            callee_item("alpha", "src/a.rs", 10),
        ]));

        apply_section_bodies(&stub, root, 1000, callees.as_mut(), None).await;

        let section = callees.unwrap();
        assert_eq!(section.items[0].body, None);
        assert_eq!(section.items[1].body.as_deref(), Some("fn alpha() { 1 }"));
        assert_eq!(section.bodies_included, Some(1));
    }

    #[tokio::test]
    async fn name_mismatch_fails_closed_to_disclosed_omission() {
        let root = Path::new("/repo");
        let file = Path::new("/repo/src/a.rs");
        let stub = stub_with(vec![(
            "/repo/src/a.rs",
            vec![body_symbol("alpha", file, 10, 12, "fn alpha() { 1 }")],
        )]);
        // The item claims a different symbol at alpha's position — stale
        // index drift; attaching alpha's body would be plausible-but-wrong.
        let mut callees = Some(Section::new(vec![callee_item("other", "src/a.rs", 10)]));

        apply_section_bodies(&stub, root, 1000, callees.as_mut(), None).await;

        let section = callees.unwrap();
        assert_eq!(section.items[0].body, None);
        assert_eq!(section.bodies_included, Some(0));
        assert!(section.items[0].body_omitted.is_none());
    }

    #[tokio::test]
    async fn zero_budget_still_discloses_that_attachment_ran() {
        let root = Path::new("/repo");
        let file = Path::new("/repo/src/a.rs");
        let stub = stub_with(vec![(
            "/repo/src/a.rs",
            vec![body_symbol("alpha", file, 10, 12, "fn alpha() { 1 }")],
        )]);
        let mut callees = Some(Section::new(vec![callee_item("alpha", "src/a.rs", 10)]));

        apply_section_bodies(&stub, root, 0, callees.as_mut(), None).await;

        let section = callees.unwrap();
        assert_eq!(section.items[0].body, None);
        assert_eq!(section.bodies_included, Some(0));
        assert!(matches!(
            section.items[0].body_omitted,
            Some(BodyOmission::TokenBudget)
        ));
        assert!(stub.symbol_requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn errored_section_gets_no_bodies_included() {
        let root = Path::new("/repo");
        let stub = stub_with(vec![]);
        let mut callees: Option<Section<CallHierarchyOutput>> = Some(Section::error(
            OutputError::unsupported("no call hierarchy"),
        ));

        apply_section_bodies(&stub, root, 1000, callees.as_mut(), None).await;

        assert_eq!(callees.unwrap().bodies_included, None);
    }

    #[tokio::test]
    async fn types_draw_only_the_budget_callees_left_over() {
        let root = Path::new("/repo");
        let a = Path::new("/repo/src/a.rs");
        let t = Path::new("/repo/src/t.rs");
        let callee_body = "a".repeat(40); // 10 tokens
        let type_body = "t".repeat(40); // 10 tokens — over the 2 left
        let stub = stub_with(vec![
            (
                "/repo/src/a.rs",
                vec![body_symbol("alpha", a, 10, 12, &callee_body)],
            ),
            (
                "/repo/src/t.rs",
                vec![body_symbol("MyType", t, 5, 9, &type_body)],
            ),
        ]);
        let mut callees = Some(Section::new(vec![callee_item("alpha", "src/a.rs", 10)]));
        let mut types = Some(Section::new(vec![type_item("MyType", "src/t.rs", 5)]));

        apply_section_bodies(&stub, root, 12, callees.as_mut(), types.as_mut()).await;

        let callees = callees.unwrap();
        assert_eq!(callees.items[0].body.as_deref(), Some(callee_body.as_str()));
        assert_eq!(callees.bodies_included, Some(1));
        let types = types.unwrap();
        assert_eq!(types.items[0].body, None);
        assert_eq!(types.bodies_included, Some(0));
    }

    #[tokio::test]
    async fn type_body_attaches_when_budget_remains() {
        let root = Path::new("/repo");
        let t = Path::new("/repo/src/t.rs");
        let stub = stub_with(vec![(
            "/repo/src/t.rs",
            vec![body_symbol("MyType", t, 5, 9, "struct MyType { x: u32 }")],
        )]);
        let mut types = Some(Section::new(vec![type_item("MyType", "src/t.rs", 5)]));

        apply_section_bodies(&stub, root, 1000, None, types.as_mut()).await;

        let types = types.unwrap();
        assert_eq!(
            types.items[0].body.as_deref(),
            Some("struct MyType { x: u32 }")
        );
        assert_eq!(types.bodies_included, Some(1));
    }
}
