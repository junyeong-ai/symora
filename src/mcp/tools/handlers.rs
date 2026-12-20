use std::sync::Arc;

use anyhow::Result;
use serde::Deserialize;
use serde_json::Value;

use crate::app::App;
use crate::cli::commands::edit::EditPreview;
use crate::cli::commands::search::{IndexWrites, SymbolQuery};
use crate::cli::commands::{
    actions::{ActionsArgs, ActionsCommand, ApplyArgs, ListArgs},
    callees::CalleesArgs,
    callers::CallersArgs,
    context::ContextArgs,
    def::DefArgs,
    diagnostics::DiagnosticsArgs,
    diff_impact::DiffImpactArgs,
    edit::{EditArgs, EditCommand},
    hover::HoverArgs,
    impact::ImpactArgs,
    implementations::ImplementationsArgs,
    map::{MapArgs, MapCommand},
    refs::RefsArgs,
    rename::RenameArgs,
    search::{SearchArgs, SearchCommand},
    symbols::SymbolsArgs,
};
use crate::cli::output::{BufferedSink, OutputFormat, OutputOptions};
use crate::cli::response::SymbolSource;
use crate::constants::defaults;
use crate::mcp::McpProfile;

use super::schema::{EditTargetInput, LocationInput};

/// Captured command output plus whether the command reported a handled
/// failure (`print_error`), so the MCP layer can set `isError` truthfully.
pub struct CapturedOutput {
    pub body: String,
    pub errored: bool,
}

/// Deserialize tool arguments, surfacing shape errors as
/// `invalid_argument` — the agent can fix its arguments; this is not an
/// internal parse failure.
fn parse_args<T: serde::de::DeserializeOwned>(args: Value) -> Result<T> {
    serde_json::from_value(args).map_err(|e| {
        anyhow::Error::new(crate::cli::OutputError::invalid(format!(
            "Invalid tool arguments: {e}"
        )))
    })
}

pub async fn dispatch(
    name: &str,
    arguments: Value,
    app: &App,
    profile: McpProfile,
) -> Result<CapturedOutput> {
    match name {
        "get_project_overview" => run_project_overview(arguments, app).await,
        "get_file_overview" => run_file_overview(arguments, app).await,
        "search_symbols" => run_search_symbols(arguments, app, profile).await,
        "search_content" => run_search_content(arguments, app).await,
        "check_language_support" => run_check_language_support(arguments, app).await,
        "search_ast" => run_search_ast(arguments, app).await,
        "get_index_status" => run_index_status(arguments, app).await,
        "build_index" => run_build_index(arguments, app).await,
        "list_file_symbols" => run_list_file_symbols(arguments, app).await,
        "find_definition" => run_find_definition(arguments, app).await,
        "find_references" => run_find_references(arguments, app).await,
        "find_callers" => run_find_callers(arguments, app).await,
        "find_callees" => run_find_callees(arguments, app).await,
        "find_call_path" => run_find_call_path(arguments, app).await,
        "find_implementations" => run_find_implementations(arguments, app).await,
        "get_hover" => run_hover(arguments, app).await,
        "get_context" => run_get_context(arguments, app).await,
        "get_impact" => run_get_impact(arguments, app).await,
        "get_diff_impact" => run_diff_impact(arguments, app).await,
        "get_diagnostics" => run_get_diagnostics(arguments, app).await,
        "rename_symbol" => run_rename_symbol(arguments, app).await,
        "list_code_actions" => run_list_code_actions(arguments, app).await,
        "apply_code_action" => run_apply_code_action(arguments, app).await,
        "replace_symbol_body" => run_replace_body(arguments, app).await,
        "insert_before_symbol" => run_insert_before(arguments, app).await,
        "insert_after_symbol" => run_insert_after(arguments, app).await,
        "delete_symbol" => run_delete_symbol(arguments, app).await,
        other => Err(anyhow::Error::new(crate::cli::OutputError::not_found(
            format!("Unknown tool: {other}"),
        ))),
    }
}

async fn capture<F, Fut>(app: &App, run: F) -> Result<CapturedOutput>
where
    F: FnOnce(App) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let buf = BufferedSink::new();
    let scoped = app.with_output_sink(
        Arc::new(buf.clone()),
        OutputOptions {
            format: OutputFormat::Compact,
            quiet: false,
        },
    );
    // Grab the failure-flag handle before the scoped App moves into the
    // command future; this is the same flag the CLI exit code reads.
    let errored = scoped.output.errored_flag();
    let limit = std::time::Duration::from_secs(scoped.config().lsp.timeout_secs);
    // The command is boxed: the scopes below would otherwise carry its future,
    // a large one, by value, which overflows a worker thread's stack in a
    // debug build.
    let run = Box::pin(run(scoped));
    // One tool call is one command: its daemon requests are answered by one
    // daemon, and the next call by whichever is serving then.
    #[cfg(unix)]
    let command = crate::daemon::client::one_command(run);
    #[cfg(not(unix))]
    let command = run;
    crate::infra::request::scope(
        tokio::time::Instant::now(),
        crate::infra::deadline::scope(limit, command),
    )
    .await?;
    Ok(CapturedOutput {
        body: buf.take().join("\n"),
        errored: errored.load(std::sync::atomic::Ordering::Relaxed),
    })
}

#[derive(Deserialize)]
struct DiffImpactInput {
    #[serde(default = "default_revision")]
    revision: String,
    #[serde(default)]
    staged: bool,
    #[serde(default)]
    path: Option<Vec<std::path::PathBuf>>,
    #[serde(default)]
    callers: bool,
    #[serde(default)]
    call_hierarchy: bool,
    #[serde(default = "default_max_symbols")]
    max_symbols: usize,
}

fn default_revision() -> String {
    "HEAD".to_string()
}
fn default_max_symbols() -> usize {
    defaults::DIFF_IMPACT_MAX_SYMBOLS
}

async fn run_diff_impact(args: Value, app: &App) -> Result<CapturedOutput> {
    let input: DiffImpactInput = parse_args(args)?;
    capture(app, move |app| async move {
        crate::cli::commands::diff_impact::execute(
            DiffImpactArgs {
                revision: input.revision,
                staged: input.staged,
                path: input.path,
                callers: input.callers,
                call_hierarchy: input.call_hierarchy,
                max_symbols: input.max_symbols,
            },
            &app,
        )
        .await
    })
    .await
}

// --- discovery ------------------------------------------------------------

async fn run_project_overview(_args: Value, app: &App) -> Result<CapturedOutput> {
    capture(app, |a| async move {
        crate::cli::commands::map::execute(
            MapArgs {
                command: MapCommand::Summary {
                    limit: defaults::MAP_SUMMARY_LIMIT,
                },
            },
            &a,
        )
        .await
    })
    .await
}

#[derive(Deserialize)]
struct FileOverviewInput {
    path: String,
    #[serde(default = "default_file_overview_depth")]
    depth: u32,
    #[serde(default = "default_tests_limit")]
    tests_limit: usize,
}

fn default_file_overview_depth() -> u32 {
    defaults::MAP_FILE_DEPTH
}

fn default_tests_limit() -> usize {
    defaults::MAP_FILE_TESTS_LIMIT
}

async fn run_file_overview(args: Value, app: &App) -> Result<CapturedOutput> {
    let input: FileOverviewInput = parse_args(args)?;
    capture(app, move |a| async move {
        crate::cli::commands::map::execute(
            MapArgs {
                command: MapCommand::File {
                    path: input.path,
                    depth: input.depth,
                    tests_limit: input.tests_limit,
                },
            },
            &a,
        )
        .await
    })
    .await
}

#[derive(Deserialize)]
struct SearchSymbolsInput {
    query: String,
    path: Option<Vec<std::path::PathBuf>>,
    language: Option<String>,
    kind: Option<String>,
    #[serde(default)]
    body: bool,
    #[serde(default)]
    signature: bool,
    limit: Option<usize>,
}

/// A read-only server's search writes nothing, so it builds no missing
/// index; the full profile's builds one in a git work tree, as the CLI's does.
async fn run_search_symbols(args: Value, app: &App, profile: McpProfile) -> Result<CapturedOutput> {
    let input: SearchSymbolsInput = parse_args(args)?;
    let index_writes = match profile {
        McpProfile::Full => IndexWrites::Allowed,
        McpProfile::ReadOnly => IndexWrites::Refused,
    };
    capture(app, move |a| async move {
        crate::cli::commands::search::execute_symbol_search(
            &a,
            SymbolQuery {
                query: &input.query,
                language: input.language.as_deref(),
                kind: input.kind.as_deref(),
                paths: input.path.as_deref(),
                workspace_symbols: false,
                source: SymbolSource::new(input.body, input.signature),
                limit: input.limit.unwrap_or(a.config().search.limit),
                index_writes,
            },
        )
        .await
    })
    .await
}

#[derive(Deserialize)]
struct SearchContentInput {
    query: String,
    path: Option<Vec<std::path::PathBuf>>,
    language: Option<String>,
    limit: Option<usize>,
}

async fn run_search_content(args: Value, app: &App) -> Result<CapturedOutput> {
    let input: SearchContentInput = parse_args(args)?;
    capture(app, move |a| async move {
        crate::cli::commands::search::execute(
            SearchArgs {
                command: SearchCommand::Content {
                    query: input.query,
                    path: input.path,
                    language: input.language,
                    limit: input.limit,
                },
            },
            &a,
        )
        .await
    })
    .await
}

#[derive(Deserialize)]
struct CheckLanguageSupportInput {
    language: Option<String>,
}

async fn run_check_language_support(args: Value, app: &App) -> Result<CapturedOutput> {
    let input: CheckLanguageSupportInput = parse_args(args)?;
    capture(app, move |a| async move {
        crate::cli::commands::doctor::execute(
            crate::cli::commands::doctor::DoctorArgs {
                language: input.language,
            },
            &a,
        )
        .await
    })
    .await
}

#[derive(Deserialize)]
struct SearchAstInput {
    pattern: String,
    language: String,
    path: Option<Vec<std::path::PathBuf>>,
    limit: Option<usize>,
}

async fn run_search_ast(args: Value, app: &App) -> Result<CapturedOutput> {
    let input: SearchAstInput = parse_args(args)?;
    capture(app, move |a| async move {
        crate::cli::commands::search::execute(
            SearchArgs {
                command: SearchCommand::Ast {
                    pattern: input.pattern,
                    language: input.language,
                    path: input.path,
                    limit: input.limit,
                },
            },
            &a,
        )
        .await
    })
    .await
}

#[derive(Deserialize)]
struct IndexStatusInput {}

async fn run_index_status(args: Value, app: &App) -> Result<CapturedOutput> {
    let _: IndexStatusInput = parse_args(args)?;
    capture(app, move |a| async move {
        crate::cli::commands::search::execute(
            SearchArgs {
                command: SearchCommand::Index {
                    command: crate::cli::commands::search::IndexCommand::Status,
                },
            },
            &a,
        )
        .await
    })
    .await
}

#[derive(Deserialize)]
struct BuildIndexInput {
    #[serde(default)]
    force: bool,
    languages: Option<String>,
}

async fn run_build_index(args: Value, app: &App) -> Result<CapturedOutput> {
    let input: BuildIndexInput = parse_args(args)?;
    capture(app, move |a| async move {
        crate::cli::commands::search::execute(
            SearchArgs {
                command: SearchCommand::Index {
                    command: crate::cli::commands::search::IndexCommand::Build {
                        force: input.force,
                        languages: input.languages,
                    },
                },
            },
            &a,
        )
        .await
    })
    .await
}

#[derive(Deserialize)]
struct ListFileSymbolsInput {
    file: String,
    #[serde(default)]
    depth: u32,
    #[serde(default)]
    body: bool,
    #[serde(default)]
    signature: bool,
    #[serde(default)]
    refs: bool,
}

async fn run_list_file_symbols(args: Value, app: &App) -> Result<CapturedOutput> {
    let input: ListFileSymbolsInput = parse_args(args)?;
    capture(app, move |a| async move {
        crate::cli::commands::symbols::execute(
            SymbolsArgs {
                file: input.file,
                symbol: None,
                body: input.body,
                signature: input.signature,
                depth: input.depth,
                kind: None,
                exclude: None,
                substring: false,
                structural: false,
                refs: input.refs,
                limit: None,
            },
            &a,
        )
        .await
    })
    .await
}

// --- navigation -----------------------------------------------------------

async fn run_find_definition(args: Value, app: &App) -> Result<CapturedOutput> {
    let loc: LocationInput = parse_args(args)?;
    capture(app, move |a| async move {
        crate::cli::commands::def::execute(
            DefArgs {
                loc: loc.into_arg(),
            },
            &a,
        )
        .await
    })
    .await
}

#[derive(Deserialize)]
struct FindReferencesInput {
    #[serde(flatten)]
    loc: LocationInput,
    #[serde(default)]
    snippet: bool,
    limit: Option<usize>,
}

async fn run_find_references(args: Value, app: &App) -> Result<CapturedOutput> {
    let input: FindReferencesInput = parse_args(args)?;
    capture(app, move |a| async move {
        crate::cli::commands::refs::execute(
            RefsArgs {
                loc: input.loc.into_arg(),
                snippet: input.snippet,
                context: None,
                limit: input.limit,
            },
            &a,
        )
        .await
    })
    .await
}

#[derive(Deserialize)]
struct CallHierarchyInput {
    #[serde(flatten)]
    loc: LocationInput,
    limit: Option<usize>,
}

/// `find_callers` carries `no_fallback` and `from_references`, so — like `find_callees` with its
/// `depth` — it has its own input rather than the shared `CallHierarchyInput`,
/// which would leak the flag to `find_implementations` (a tool with no
/// references fallback to opt out of).
#[derive(Deserialize)]
struct FindCallersInput {
    #[serde(flatten)]
    loc: LocationInput,
    limit: Option<usize>,
    /// Refuse the references-derived approximation when the server lacks call
    /// hierarchy. Omitted defaults to false (fallback enabled), preserving the
    /// CLI default.
    #[serde(default)]
    no_fallback: bool,
    /// Read callers off the references instead of the call hierarchy, as
    /// `get_diff_impact` reads its rows' callers. Omitted defaults to false.
    #[serde(default)]
    from_references: bool,
}

async fn run_find_callers(args: Value, app: &App) -> Result<CapturedOutput> {
    let input: FindCallersInput = parse_args(args)?;
    capture(app, move |a| async move {
        crate::cli::commands::callers::execute(
            CallersArgs {
                loc: input.loc.into_arg(),
                limit: input.limit,
                no_fallback: input.no_fallback,
                from_references: input.from_references,
            },
            &a,
        )
        .await
    })
    .await
}

/// `find_callees` takes an optional transitive `depth`, so it has its own
/// input rather than the shared `CallHierarchyInput` (which would leak `depth`
/// to `find_callers`/`find_implementations`). Path queries (`--to`) are exposed
/// as the separate `find_call_path` tool — their output is a 3-state
/// reachability verdict, not a `Section`.
#[derive(Deserialize)]
struct FindCalleesInput {
    #[serde(flatten)]
    loc: LocationInput,
    limit: Option<usize>,
    /// Transitive callee depth; `>1` returns the downward reachable set.
    depth: Option<u32>,
}

async fn run_find_callees(args: Value, app: &App) -> Result<CapturedOutput> {
    let input: FindCalleesInput = parse_args(args)?;
    capture(app, move |a| async move {
        crate::cli::commands::callees::execute(
            CalleesArgs {
                loc: input.loc.into_arg(),
                limit: input.limit,
                depth: input.depth,
                to: None,
            },
            &a,
        )
        .await
    })
    .await
}

/// `find_call_path` carries a `to` target and an optional `depth`; its output
/// is a 3-state reachability verdict, not a `Section`, so it is its own tool
/// rather than a mode on find_callees.
#[derive(Deserialize)]
struct FindCallPathInput {
    #[serde(flatten)]
    loc: LocationInput,
    to: String,
    depth: Option<u32>,
}

async fn run_find_call_path(args: Value, app: &App) -> Result<CapturedOutput> {
    let input: FindCallPathInput = parse_args(args)?;
    capture(app, move |a| async move {
        crate::cli::commands::callees::execute(
            CalleesArgs {
                loc: input.loc.into_arg(),
                limit: None,
                depth: input.depth,
                to: Some(input.to),
            },
            &a,
        )
        .await
    })
    .await
}

async fn run_find_implementations(args: Value, app: &App) -> Result<CapturedOutput> {
    let input: CallHierarchyInput = parse_args(args)?;
    capture(app, move |a| async move {
        crate::cli::commands::implementations::execute(
            ImplementationsArgs {
                loc: input.loc.into_arg(),
                limit: input.limit,
            },
            &a,
        )
        .await
    })
    .await
}

async fn run_hover(args: Value, app: &App) -> Result<CapturedOutput> {
    let loc: LocationInput = parse_args(args)?;
    capture(app, move |a| async move {
        crate::cli::commands::hover::execute(
            HoverArgs {
                loc: loc.into_arg(),
            },
            &a,
        )
        .await
    })
    .await
}

// --- analysis -------------------------------------------------------------

#[derive(Deserialize)]
struct GetContextInput {
    #[serde(flatten)]
    loc: LocationInput,
    #[serde(default)]
    callers: bool,
    #[serde(default)]
    callees: bool,
    #[serde(default)]
    types: bool,
    #[serde(default)]
    tests: bool,
    #[serde(default = "default_context_all")]
    all: bool,
    #[serde(default)]
    with_bodies: bool,
    #[serde(default = "default_body_tokens")]
    body_tokens: usize,
}

fn default_context_all() -> bool {
    true
}

fn default_body_tokens() -> usize {
    defaults::CONTEXT_BODY_TOKENS
}

async fn run_get_context(args: Value, app: &App) -> Result<CapturedOutput> {
    let input: GetContextInput = parse_args(args)?;
    capture(app, move |a| async move {
        crate::cli::commands::context::execute(
            ContextArgs {
                loc: input.loc.into_arg(),
                all: input.all,
                callers: input.callers,
                callees: input.callees,
                types: input.types,
                tests: input.tests,
                body: false,
                with_bodies: input.with_bodies,
                body_tokens: input.body_tokens,
            },
            &a,
        )
        .await
    })
    .await
}

#[derive(Deserialize)]
struct GetImpactInput {
    #[serde(flatten)]
    loc: LocationInput,
    #[serde(default = "default_impact_limit")]
    limit: usize,
    #[serde(default = "default_impact_depth")]
    depth: u32,
}

fn default_impact_limit() -> usize {
    defaults::IMPACT_FILES_LIMIT
}

fn default_impact_depth() -> u32 {
    defaults::IMPACT_DEFAULT_DEPTH
}

async fn run_get_impact(args: Value, app: &App) -> Result<CapturedOutput> {
    let input: GetImpactInput = parse_args(args)?;
    capture(app, move |a| async move {
        crate::cli::commands::impact::execute(
            ImpactArgs {
                loc: input.loc.into_arg(),
                limit: input.limit,
                depth: input.depth,
            },
            &a,
        )
        .await
    })
    .await
}

#[derive(Deserialize)]
struct GetDiagnosticsInput {
    file: String,
    severity: Option<String>,
    source: Option<String>,
    #[serde(default)]
    with_context: bool,
    #[serde(default)]
    with_suggestions: bool,
}

async fn run_get_diagnostics(args: Value, app: &App) -> Result<CapturedOutput> {
    let input: GetDiagnosticsInput = parse_args(args)?;
    capture(app, move |a| async move {
        crate::cli::commands::diagnostics::execute(
            DiagnosticsArgs {
                file: input.file.into(),
                severity: input
                    .severity
                    .map(|s| s.split(',').map(str::to_string).collect()),
                source: input.source,
                // Opt-in and off by default: the per-diagnostic
                // definition/type-definition and quickfix probes multiply LSP
                // round-trips, so an agent batches them only when fixing a
                // multi-error file is worth it; the navigation and code-action
                // tools remain the targeted follow-up.
                with_context: input.with_context,
                with_suggestions: input.with_suggestions,
            },
            &a,
        )
        .await
    })
    .await
}

// --- mutation -------------------------------------------------------------

#[derive(Deserialize)]
struct RenameSymbolInput {
    #[serde(flatten)]
    loc: LocationInput,
    new_name: String,
    #[serde(flatten)]
    preview: EditPreview,
    #[serde(default)]
    accept_unconfirmed: bool,
}

async fn run_rename_symbol(args: Value, app: &App) -> Result<CapturedOutput> {
    let input: RenameSymbolInput = parse_args(args)?;
    capture(app, move |a| async move {
        crate::cli::commands::rename::execute(
            RenameArgs {
                location: input.loc.to_string(),
                new_name: input.new_name,
                preview: input.preview,
                accept_unconfirmed: input.accept_unconfirmed,
            },
            &a,
        )
        .await
    })
    .await
}

#[derive(Deserialize)]
struct ListCodeActionsInput {
    #[serde(flatten)]
    loc: LocationInput,
    kind: Option<String>,
    #[serde(default)]
    preferred: bool,
}

async fn run_list_code_actions(args: Value, app: &App) -> Result<CapturedOutput> {
    let input: ListCodeActionsInput = parse_args(args)?;
    capture(app, move |a| async move {
        crate::cli::commands::actions::execute(
            ActionsArgs {
                command: ActionsCommand::List(ListArgs {
                    location: input.loc.to_string(),
                    kind: input.kind,
                    preferred: input.preferred,
                }),
            },
            &a,
        )
        .await
    })
    .await
}

#[derive(Deserialize)]
struct ApplyCodeActionInput {
    #[serde(flatten)]
    loc: LocationInput,
    title: String,
    #[serde(flatten)]
    preview: EditPreview,
}

async fn run_apply_code_action(args: Value, app: &App) -> Result<CapturedOutput> {
    let input: ApplyCodeActionInput = parse_args(args)?;
    capture(app, move |a| async move {
        crate::cli::commands::actions::execute(
            ActionsArgs {
                command: ActionsCommand::Apply(ApplyArgs {
                    location: input.loc.to_string(),
                    title: input.title,
                    preview: input.preview,
                }),
            },
            &a,
        )
        .await
    })
    .await
}

#[derive(Deserialize)]
struct ReplaceBodyInput {
    #[serde(flatten)]
    target: EditTargetInput,
    body: String,
    #[serde(flatten)]
    preview: EditPreview,
    #[serde(default)]
    with_diagnostics: bool,
    #[serde(default)]
    verify_callers: bool,
}

async fn run_replace_body(args: Value, app: &App) -> Result<CapturedOutput> {
    let input: ReplaceBodyInput = parse_args(args)?;
    let (target, symbol) = input.target.into_target()?;
    run_edit(app, move || EditCommand::ReplaceBody {
        target,
        symbol,
        body: input.body,
        preview: input.preview,
        with_diagnostics: input.with_diagnostics,
        verify_callers: input.verify_callers,
    })
    .await
}

#[derive(Deserialize)]
struct InsertInput {
    #[serde(flatten)]
    target: EditTargetInput,
    code: String,
    #[serde(flatten)]
    preview: EditPreview,
    #[serde(default)]
    with_diagnostics: bool,
    #[serde(default)]
    verify_callers: bool,
}

async fn run_insert_before(args: Value, app: &App) -> Result<CapturedOutput> {
    let input: InsertInput = parse_args(args)?;
    let (target, symbol) = input.target.into_target()?;
    run_edit(app, move || EditCommand::InsertBefore {
        target,
        symbol,
        code: input.code,
        preview: input.preview,
        with_diagnostics: input.with_diagnostics,
        verify_callers: input.verify_callers,
    })
    .await
}

async fn run_insert_after(args: Value, app: &App) -> Result<CapturedOutput> {
    let input: InsertInput = parse_args(args)?;
    let (target, symbol) = input.target.into_target()?;
    run_edit(app, move || EditCommand::InsertAfter {
        target,
        symbol,
        code: input.code,
        preview: input.preview,
        with_diagnostics: input.with_diagnostics,
        verify_callers: input.verify_callers,
    })
    .await
}

#[derive(Deserialize)]
struct DeleteSymbolInput {
    #[serde(flatten)]
    target: EditTargetInput,
    #[serde(default)]
    expect_no_references: bool,
    #[serde(flatten)]
    preview: EditPreview,
    #[serde(default)]
    with_diagnostics: bool,
}

async fn run_delete_symbol(args: Value, app: &App) -> Result<CapturedOutput> {
    let input: DeleteSymbolInput = parse_args(args)?;
    let (target, symbol) = input.target.into_target()?;
    run_edit(app, move || EditCommand::Delete {
        target,
        symbol,
        expect_no_references: input.expect_no_references,
        preview: input.preview,
        with_diagnostics: input.with_diagnostics,
    })
    .await
}

async fn run_edit(
    app: &App,
    command: impl FnOnce() -> EditCommand + Send + 'static,
) -> Result<CapturedOutput> {
    capture(app, move |a| async move {
        crate::cli::commands::edit::execute(EditArgs { command: command() }, &a).await
    })
    .await
}

/// Field names each tool's input struct deserializes, keyed by tool name.
/// Kept beside the structs so a new field and its row land together; the
/// catalog lockstep test asserts every row equals the tool's advertised
/// schema property set — `dispatch` rejects undeclared keys, so an
/// unadvertised field would be unreachable at runtime, and an advertised
/// property no struct consumes would be silently dropped by serde.
#[cfg(test)]
pub(super) fn input_fields(tool: &str) -> Option<&'static [&'static str]> {
    Some(match tool {
        "get_project_overview" => &[],
        "get_file_overview" => &["path", "depth", "tests_limit"],
        "search_symbols" => &[
            "query",
            "path",
            "language",
            "kind",
            "body",
            "signature",
            "limit",
        ],
        "search_content" => &["query", "path", "language", "limit"],
        "check_language_support" => &["language"],
        "search_ast" => &["pattern", "language", "path", "limit"],
        "get_index_status" => &[],
        "build_index" => &["force", "languages"],
        "list_file_symbols" => &["file", "depth", "body", "signature", "refs"],
        "find_definition" | "get_hover" => &["file", "line", "column"],
        "find_references" => &["file", "line", "column", "snippet", "limit"],
        "find_callers" => &[
            "file",
            "line",
            "column",
            "limit",
            "no_fallback",
            "from_references",
        ],
        "find_implementations" => &["file", "line", "column", "limit"],
        "find_callees" => &["file", "line", "column", "limit", "depth"],
        "find_call_path" => &["file", "line", "column", "to", "depth"],
        "get_context" => &[
            "file",
            "line",
            "column",
            "callers",
            "callees",
            "types",
            "tests",
            "all",
            "with_bodies",
            "body_tokens",
        ],
        "get_impact" => &["file", "line", "column", "limit", "depth"],
        "get_diff_impact" => &[
            "revision",
            "staged",
            "path",
            "callers",
            "call_hierarchy",
            "max_symbols",
        ],
        "get_diagnostics" => &[
            "file",
            "severity",
            "source",
            "with_context",
            "with_suggestions",
        ],
        "rename_symbol" => &[
            "file",
            "line",
            "column",
            "new_name",
            "dry_run",
            "expect_preview",
            "accept_unconfirmed",
        ],
        "list_code_actions" => &["file", "line", "column", "kind", "preferred"],
        "apply_code_action" => &[
            "file",
            "line",
            "column",
            "title",
            "dry_run",
            "expect_preview",
        ],
        "replace_symbol_body" => &[
            "file",
            "line",
            "column",
            "symbol",
            "body",
            "dry_run",
            "expect_preview",
            "with_diagnostics",
            "verify_callers",
        ],
        "insert_before_symbol" | "insert_after_symbol" => &[
            "file",
            "line",
            "column",
            "symbol",
            "code",
            "dry_run",
            "expect_preview",
            "with_diagnostics",
            "verify_callers",
        ],
        "delete_symbol" => &[
            "file",
            "line",
            "column",
            "symbol",
            "expect_no_references",
            "dry_run",
            "expect_preview",
            "with_diagnostics",
        ],
        _ => return None,
    })
}

/// The complementary lockstep direction: deserialize `args` into the
/// tool's input struct and discard the value. The catalog lockstep test
/// feeds this an object covering every advertised property, so a
/// required struct field the catalog (and the `input_fields` row above)
/// doesn't advertise fails here as a missing-field error instead of
/// surfacing as a runtime invalid_argument.
#[cfg(test)]
pub(super) fn deserialize_input(tool: &str, args: Value) -> Option<Result<(), String>> {
    fn check<T: serde::de::DeserializeOwned>(args: Value) -> Result<(), String> {
        serde_json::from_value::<T>(args)
            .map(drop)
            .map_err(|e| e.to_string())
    }
    Some(match tool {
        "get_project_overview" => Ok(()),
        "get_file_overview" => check::<FileOverviewInput>(args),
        "search_symbols" => check::<SearchSymbolsInput>(args),
        "search_content" => check::<SearchContentInput>(args),
        "check_language_support" => check::<CheckLanguageSupportInput>(args),
        "search_ast" => check::<SearchAstInput>(args),
        "get_index_status" => check::<IndexStatusInput>(args),
        "build_index" => check::<BuildIndexInput>(args),
        "list_file_symbols" => check::<ListFileSymbolsInput>(args),
        "find_definition" | "get_hover" => check::<LocationInput>(args),
        "find_references" => check::<FindReferencesInput>(args),
        "find_callers" => check::<FindCallersInput>(args),
        "find_implementations" => check::<CallHierarchyInput>(args),
        "find_callees" => check::<FindCalleesInput>(args),
        "find_call_path" => check::<FindCallPathInput>(args),
        "get_context" => check::<GetContextInput>(args),
        "get_impact" => check::<GetImpactInput>(args),
        "get_diff_impact" => check::<DiffImpactInput>(args),
        "get_diagnostics" => check::<GetDiagnosticsInput>(args),
        "rename_symbol" => check::<RenameSymbolInput>(args),
        "list_code_actions" => check::<ListCodeActionsInput>(args),
        "apply_code_action" => check::<ApplyCodeActionInput>(args),
        "replace_symbol_body" => check::<ReplaceBodyInput>(args),
        "insert_before_symbol" | "insert_after_symbol" => check::<InsertInput>(args),
        "delete_symbol" => check::<DeleteSymbolInput>(args),
        _ => return None,
    })
}
