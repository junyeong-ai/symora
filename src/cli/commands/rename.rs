use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::Result;
use clap::Args;
use futures::{StreamExt, TryStreamExt};
use serde::Serialize;

use crate::app::App;
use crate::cli::analysis::anchor_at;
use crate::cli::commands::edit::{EditPreview, apply_workspace_edits};
use crate::cli::exports::exports_of;
use crate::cli::file_symbols::declared_at_line;
use crate::cli::left_out::left_out_hints;
use crate::cli::overrides::{Family, declared_in_family, family_of, parameters_in_family};
use crate::cli::python_members::{Qualifier, qualifier_among};
use crate::cli::response::disclosure::{name_some, name_to_look_at};
use crate::cli::response::{Cutting, FileChangeOutput, LocationOutput, Section};
use crate::cli::utils::{
    self, SymbolResolution, find_named_at_position, line_addressed_symbol, shell_arg,
};
use crate::cli::{ErrorCode, LocationArg, OutputError, ParsedLocation};
use crate::constants::defaults::SERVER_QUERY_CONCURRENCY;
use crate::error::LspError;
use crate::infra::ast::{
    Holder, PythonModule, QualifiedName, Through, WrittenName, attribute_at, can_hold_name,
    declared_in_package_too, holder_of, identifier_at, identifier_start, imports_name, is_alias_at,
    is_identifier_char, module_name, qualified_at, qualified_names,
};
use crate::infra::file_filter::{FileFilter, has_extension};
use crate::models::lsp::{
    FileChangeWithEdits, FindSymbolsOptions, Indexed, IndexingDegradation, Position, Range,
    RenameResult, TextEdit,
};
use crate::models::symbol::{Language, Location, Symbol, SymbolKind};
use crate::services::lsp::LspService;
use crate::services::lsp::helpers::ProjectSource;
use crate::services::symbols::SymbolExtractor;

#[derive(Args, Debug)]
pub struct RenameArgs {
    #[command(flatten)]
    pub loc: LocationArg,

    /// New name for the symbol
    pub new_name: String,

    #[command(flatten)]
    pub preview: EditPreview,

    /// Apply although the language server cannot confirm workspace readiness
    /// (`indexing: unconfirmed`), after reviewing a `--dry-run`; the response
    /// keeps the marker. A readiness wait that timed out and an answer that
    /// leaves files out (`indexing: partial`) are still refused.
    #[arg(long)]
    pub accept_unconfirmed: bool,
}

#[derive(Serialize)]
struct RenameOutput {
    old_name: Option<String>,
    new_name: String,
    dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    preview_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    /// The files edited. A preview whose files' workspace member the Python
    /// server resolves elsewhere (`member_shadowed`) or is not known to resolve
    /// here (`member_unresolved`) is short, and applying it is refused.
    #[serde(flatten)]
    files: Section<FileChangeOutput>,
}

/// How to see a preview the response had no room for.
const OMITTED_PREVIEW_HINT: &str = "Previews marked preview_omitted: response_size had no room in output.max_response_chars: search the old name in those files, or raise the ceiling in .symora/config.toml";

pub async fn execute(args: RenameArgs, app: &App) -> Result<()> {
    if let Err(error) = args.preview.validate() {
        app.output.print_error(error);
        return Ok(());
    }
    let _lock = (!args.preview.dry_run)
        .then(|| super::edit::lock_edits(app.root()))
        .transpose()?;
    let ctx = &app.output;
    let loc = args.loc.resolve(app).await?.resolve(Some(app.root()))?;
    let loc = match loc.column_explicit {
        true => {
            let content = std::fs::read_to_string(&loc.file)?;
            let column = identifier_start(&content, (loc.line, loc.column));
            ParsedLocation { column, ..loc }
        }
        false => declared_on(app, loc).await?,
    };

    if let Some(refusal) = refuse_unwritable_name(&loc, &args.new_name, app.root())? {
        ctx.print_error(refusal);
        return Ok(());
    }
    let old_name = get_symbol_name_at_position(app, &loc).await;

    let (answer, kept) = match rename(app, &loc, &args.new_name).await {
        Ok(renamed) => renamed,
        Err(e) => {
            ctx.print_error(refused_by_server(e, &ctx.relative_path(&loc.file), &loc));
            return Ok(());
        }
    };

    // The edit set is the server's references, so a member it resolves
    // elsewhere leaves it short whatever its readiness: checked first, and
    // `--accept-unconfirmed` does not accept it.
    let edited = answer.data.iter().flat_map(|result| &result.changes);
    let member = qualifier_among(
        app,
        std::iter::once(loc.file.as_path()).chain(edited.map(|change| change.file.as_path())),
    );
    if let Some(member) = member.as_ref().filter(|_| !args.preview.dry_run) {
        ctx.print_error(member.refusal("Rename"));
        return Ok(());
    }
    let left_out = left_out_hints(&answer.left_out, app.root());
    if let Some(refusal) = refuse_partial_rename(
        answer.indexing,
        &left_out,
        args.preview.dry_run,
        args.accept_unconfirmed,
    ) {
        ctx.print_error(refusal);
        return Ok(());
    }

    match answer.data {
        None => ctx.print_error(
            OutputError::invalid(format!(
                "No renameable symbol at {}:{}:{}{}",
                ctx.relative_path(&loc.file),
                loc.line,
                loc.column,
                declared_outside(app, &loc).await?
            ))
            .with_hint(
                "Point at an identifier — `symora hover` or `symora def` at the position shows \
                 what the language server reads there, and `symora symbols <file>` lists the \
                 declarations to target",
            ),
        ),
        Some(result) => {
            // Apply workspace edits to files
            match apply_workspace_edits(&result.changes, &args.preview, app.root(), "rename") {
                Ok(applied) => {
                    let applied_changes = applied.changes;
                    if !args.preview.dry_run {
                        let changed_files: Vec<_> =
                            applied_changes.iter().map(|c| c.file.clone()).collect();
                        app.lsp.note_files_edited(&changed_files).await;
                    }

                    let files: Vec<FileChangeOutput> = applied_changes
                        .into_iter()
                        .map(|fc| FileChangeOutput {
                            file: ctx.relative_path(&fc.file),
                            edit_count: fc.edit_count,
                            preview: fc.preview,
                        })
                        .collect();
                    let previews: Vec<String> = (0..files.len())
                        .map(|index| format!("/items/{index}/preview"))
                        .collect();

                    let response = RenameOutput {
                        old_name,
                        new_name: args.new_name,
                        dry_run: args.preview.dry_run,
                        preview_id: applied.preview_id,
                        message: match &member {
                            Some(_) => Some(
                                "Preview only, and short: the edit set leaves out references \
                                 the language server resolves to another copy of the \
                                 declaration's workspace member, so applying it is refused \
                                 until hints' remedy is applied."
                                    .to_string(),
                            ),
                            None => rename_message(args.preview.dry_run, answer.indexing)
                                .map(str::to_string),
                        },
                        files: Section::new(files)
                            .with_indexing(answer.indexing)
                            .with_coverage_gaps(
                                member.iter().map(Qualifier::coverage_gap).collect(),
                            )
                            .with_hints(
                                member
                                    .into_iter()
                                    .map(|q| q.hint)
                                    .chain(left_out)
                                    .chain(kept)
                                    .collect(),
                            ),
                    };
                    ctx.print_cut(
                        response,
                        &Cutting {
                            sources: &previews,
                            reread: OMITTED_PREVIEW_HINT,
                            narrowing: "see the rest with git diff once applied",
                            ..Cutting::default()
                        },
                    );
                }
                Err(e) => ctx.print_error(e),
            }
        }
    }

    Ok(())
}

/// Where what is at `loc` is declared, if the project does not hold it, for the end of a
/// sentence that says it is not renamed.
async fn declared_outside(app: &App, loc: &ParsedLocation) -> Result<String> {
    let named = app.lsp.goto_definition(&loc.file, loc.line, loc.column);
    let outside = (named.await?.data)
        .map(|named| named.location)
        .filter(|at| !ProjectSource::of(app.root()).holds(&at.file));
    Ok(outside.map_or_else(String::new, |at| {
        let file = LocationOutput::from_location(&at, app.root()).file;
        format!(": it is declared in {file}, which is no source of this project")
    }))
}

/// A hint of the methods that implement a renamed Go interface method and keep
/// the old name. gopls (0.25.0) renames one where a package it visits from then
/// on holds it, so one declared below the package that uses it as the interface
/// is left. A type need not be meant to implement what it does, so they are
/// named and not renamed.
async fn kept_implementations(
    app: &App,
    loc: &ParsedLocation,
    renamed: &RenameResult,
) -> Result<Option<String>, LspError> {
    let lsp = app.lsp.as_ref();
    let found = match lsp
        .find_implementations(&loc.file, loc.line, loc.column)
        .await
    {
        Ok(found) => found.data,
        // gopls answers so of what is neither a method nor a type, and another
        // server given for Go may not list implementations at all.
        Err(error) if error.is_unsupported() => return Ok(None),
        Err(LspError::ServerError { .. }) => return Ok(None),
        Err(error) => return Err(error),
    };
    let source = ProjectSource::of(app.root());
    let mut kept = Vec::new();
    for at in (found.iter()).filter(|at| source.holds(&at.file) && !renamed.edits(at)) {
        let options = FindSymbolsOptions::default().with_depth(10);
        let symbols = lsp.find_symbols(&at.file, options).await?;
        // A type that implements a renamed one has a name of its own.
        let is_method = find_named_at_position(&symbols, at.line, at.column)
            .is_some_and(|symbol| symbol.kind == SymbolKind::Method);
        if is_method {
            let at = LocationOutput::from_location(at, app.root());
            kept.push(format!("{}:{}:{}", at.file, at.line, at.column));
        }
    }
    Ok((!kept.is_empty()).then(|| {
        format!(
            "{} method(s) that implement or are implemented by the renamed one keep its old name: \
             {}. Where a value of such a type is used as the interface, edit the method and its \
             uses too: symora refs -- {}",
            kept.len(),
            name_some(&kept),
            shell_arg(&kept[0])
        )
    }))
}

/// ty and tsc write any text they are given over the name and its uses.
fn refuse_unwritable_name(
    loc: &ParsedLocation,
    new_name: &str,
    root: &Path,
) -> Result<Option<OutputError>> {
    let language = Language::from_path(&loc.file);
    let content = std::fs::read_to_string(&loc.file)?;
    let holds = can_hold_name(&content, language, (loc.line, loc.column), new_name);
    Ok((!holds).then(|| {
        OutputError::invalid(format!(
            "{language:?} does not take `{new_name}` for the name at {}:{}:{}",
            LocationOutput::from_path(&loc.file, loc.line, loc.column, root).file,
            loc.line,
            loc.column
        ))
        .with_hint("Nothing was changed. Pass one identifier that is no reserved word")
    }))
}

/// A rename the server answers with a reason not to: clangd's of a macro, gopls's
/// of a method an interface asks for. No protocol code stands for that, so what
/// none of them explains is taken as the reason.
fn refused_by_server(error: LspError, file: &str, loc: &ParsedLocation) -> OutputError {
    let classified = OutputError::from(&error);
    match error {
        LspError::ServerError { message, .. } if classified.code == ErrorCode::Internal => {
            OutputError::unsupported(format!(
                "The language server refuses this rename: {message}"
            ))
            .with_hint(format!(
                "Nothing was changed. Where the reason names no rename to make instead, edit \
                     the uses by hand: symora refs -- {}",
                shell_arg(&format!("{file}:{}:{}", loc.line, loc.column))
            ))
        }
        LspError::UnsupportedEdit(_) => classified.with_hint(format!(
            "The places and files that spell the name: symora refs -- {}",
            shell_arg(&format!("{file}:{}:{}", loc.line, loc.column))
        )),
        _ => classified,
    }
}

/// Where the line of `loc` writes the name of the one declaration on it. One
/// around the line is not taken: a rename is not what a line in a body asks of
/// the function that holds it.
async fn declared_on(app: &App, loc: ParsedLocation) -> Result<ParsedLocation> {
    let options = FindSymbolsOptions::default().with_depth(10);
    let declared = declared_at_line(app, &loc.file, options, loc.line).await?;
    let refusal = match line_addressed_symbol(&declared.symbols, loc.line) {
        SymbolResolution::Match(symbol) if symbol.location.line == loc.line => {
            return Ok(ParsedLocation {
                column: symbol.location.column,
                ..loc
            });
        }
        SymbolResolution::Ambiguous(several) => {
            let names: Vec<&str> = several.iter().map(|symbol| symbol.name.as_str()).collect();
            format!("declares multiple symbols ({})", names.join(", "))
        }
        _ => "declares no symbol".to_string(),
    };
    let at = format!("{}:{}", app.output.relative_path(&loc.file), loc.line);
    Err(OutputError::invalid(format!("{at} {refusal}"))
        .with_hint("Pass the column the name to rename starts at (file:line:column)")
        .into())
}

/// The edits that rename what is at `loc`, and hints of what they leave with
/// the old name or give a name taken already.
async fn rename(
    app: &App,
    loc: &ParsedLocation,
    new_name: &str,
) -> Result<(Indexed<Option<RenameResult>>, Vec<String>), LspError> {
    let (answer, mut hints) = whole_rename(app, loc, new_name).await?;
    if let Some(renamed) = &answer.data {
        hints.extend(taken_hint(app, loc, renamed, new_name).await?);
    }
    Ok((answer, hints))
}

/// The server's edits and those it leaves out: of a Go declaration's counterparts in
/// other builds ([`add_other_builds`]), of what a Python member overrides
/// or is overridden by ([`family_of`]), of the other declarations of a name
/// ([`add_alternatives`]) and of the strings that name it, in `__all__`
/// ([`exports_of`]) or in what makes its value ([`repeated_names`]).
async fn whole_rename(
    app: &App,
    loc: &ParsedLocation,
    new_name: &str,
) -> Result<(Indexed<Option<RenameResult>>, Vec<String>), LspError> {
    let lsp = app.lsp.as_ref();
    let mut answer = lsp
        .rename(&loc.file, loc.line, loc.column, new_name)
        .await?;
    let language = Language::from_path(&loc.file);
    let Some(renamed) = answer.data.as_mut() else {
        return Ok((answer, Vec::new()));
    };
    let source = ProjectSource::of(app.root());
    if let Some(declared) = declared_by_another(lsp, &source, loc, renamed).await? {
        return Err(keeps_its_declaration(
            app.root(),
            loc,
            &declared,
            renamed,
            new_name,
        ));
    }
    if language == Language::Go {
        let unused = add_other_builds(app, loc, new_name, renamed).await?;
        let implementing = kept_implementations(app, loc, renamed).await?;
        return Ok((answer, unused.into_iter().chain(implementing).collect()));
    }
    if language != Language::Python {
        return Ok((answer, Vec::new()));
    }
    let options = FindSymbolsOptions::default().with_depth(10);
    let symbols = lsp.find_symbols(&loc.file, options.clone()).await?;
    let anchor = anchor_at(lsp, loc, &symbols, loc.line, loc.column, options).await?;
    let declared = Location::point(anchor.file, anchor.line, anchor.column);
    if !renamed.edits(&declared) {
        let Some((alias, name)) = alias_among(app.root(), renamed, new_name) else {
            let declaring = declaring_name(lsp, loc, &declared).await?;
            if let Some(at) = declaring.filter(|at| source.holds(&at.file))
                && let (answer, kept) = Box::pin(whole_rename(app, &at, new_name)).await?
                && answer.data.is_some()
            {
                return Ok((answer, kept));
            }
            return Err(keeps_its_declaration(
                app.root(),
                loc,
                &declared,
                renamed,
                new_name,
            ));
        };
        add_uses_through_module(app, &alias, &name, new_name, renamed).await?;
        add_strings(lsp, app.root(), renamed, new_name).await?;
        let holders = [module_name(&alias.file)].into();
        let kept = kept_in_text(app.root(), renamed, &name, &holders);
        return Ok((answer, kept.into_iter().collect()));
    }
    let content = std::fs::read_to_string(&declared.file)?;
    let at = (declared.line, declared.column);
    let Some(name) = identifier_at(&content, at) else {
        return Ok((answer, Vec::new()));
    };
    let holder = holder_of(&content, Language::Python, at);
    let family = match &holder {
        Some(Holder::Callable(function)) => {
            let at = Location::point(declared.file.clone(), function.line, function.column);
            let members = parameters_in_family(lsp, app.root(), &at, &function.name, name).await?;
            Family {
                members,
                kept: Vec::new(),
            }
        }
        _ => family_of(lsp, app.root(), &declared, name).await?,
    };
    let more: Vec<_> = futures::stream::iter(&family.members)
        .map(|at| lsp.rename(&at.file, at.line, at.column, new_name))
        .buffered(SERVER_QUERY_CONCURRENCY)
        .try_collect()
        .await?;
    for (at, more) in family.members.iter().zip(more) {
        answer.indexing = answer.indexing.max(more.indexing);
        renamed.add(more.data.unwrap_or_default());
        if !renamed.edits(at) {
            return Err(LspError::Protocol(format!(
                "The language server does not rename {}:{}, which overrides what is renamed or \
                 is overridden by it",
                at.file.display(),
                at.line
            )));
        }
    }
    let mut kept = family.kept;
    let files = std::iter::once(&declared).chain(&family.members);
    let files: BTreeSet<&Path> = files.map(|at| at.file.as_path()).collect();
    kept.extend(add_alternatives(app, files, name, new_name, renamed).await?);
    let mut places = add_strings(lsp, app.root(), renamed, new_name).await?;
    places.extend(imported_beside(renamed, name));
    kept.extend(kept_alternatives(app, renamed, &places, name, new_name).await?);
    let holders = match holder {
        Some(Holder::Class(_)) => {
            classes_declaring(std::iter::once(&declared).chain(&family.members))?
        }
        Some(Holder::Module) => modules_holding(app.root(), renamed),
        _ => BTreeSet::new(),
    };
    kept.extend(kept_in_text(app.root(), renamed, name, &holders));
    Ok((answer, kept))
}

/// Where a file that is no source of the project, as one of an installed library is not,
/// declares what `renamed` would give another name there, or leave behind: every server
/// writes wherever it finds the name. What such a file only uses is renamed with the rest.
async fn declared_by_another(
    lsp: &dyn LspService,
    source: &ProjectSource,
    loc: &ParsedLocation,
    renamed: &RenameResult,
) -> Result<Option<Location>, LspError> {
    let declared = |file, line, column| async move {
        match lsp.goto_definition(file, line, column).await {
            Ok(named) => Ok(named.data.map(|named| named.location)),
            Err(error) if error.is_unsupported() => Ok(None),
            Err(error) => Err(error),
        }
    };
    let others = renamed.changes.iter();
    for change in others.filter(|change| !source.holds(&change.file)) {
        for edit in &change.edits {
            let (line, column) = (edit.range.start.line + 1, edit.range.start.character + 1);
            let named = declared(&change.file, line, column).await?;
            if named.is_none_or(|named| !source.holds(&named.file)) {
                let at = Location::point(change.file.clone(), line, column);
                return Ok(Some(at));
            }
        }
    }
    // Python's is told with what an import may be given in its place, and tsc gives one.
    if matches!(
        Language::from_path(&loc.file),
        Language::Python | Language::TypeScript | Language::JavaScript
    ) {
        return Ok(None);
    }
    let named = declared(&loc.file, loc.line, loc.column).await?;
    Ok(named.filter(|at| !source.holds(&at.file)))
}

/// Where `renamed` writes `new_name`.
fn places_of(renamed: &RenameResult, new_name: &str) -> Vec<Location> {
    let places = renamed.changes.iter().flat_map(|change| {
        let edits = (change.edits.iter()).filter(|edit| edit.new_text == new_name);
        edits.map(|edit| {
            let at = &edit.range.start;
            Location::point(change.file.clone(), at.line + 1, at.character + 1)
        })
    });
    places.collect()
}

/// Add to `renamed` the edits of the strings that name what it renames, and return
/// where it writes the name in code.
async fn add_strings(
    lsp: &dyn LspService,
    root: &Path,
    renamed: &mut RenameResult,
    new_name: &str,
) -> Result<Vec<Location>, LspError> {
    let places = places_of(renamed, new_name);
    let exports = exports_of(lsp, root, places.iter().cloned()).await?;
    let strings = exports.into_iter().chain(repeated_names(&places));
    for (file, name) in strings {
        write_over(renamed, file, &name, new_name);
    }
    Ok(places)
}

/// Where an import gives the name that `renamed` edits, and that name: `t` in `from core
/// import total as t`, which is renamed alone.
fn alias_among(root: &Path, renamed: &RenameResult, new_name: &str) -> Option<(Location, String)> {
    let places = places_of(renamed, new_name).into_iter();
    let mut own = places.filter(|place| place.file.starts_with(root));
    own.find_map(|place| {
        let content = std::fs::read_to_string(&place.file).ok()?;
        let at = (place.line, place.column);
        let name =
            identifier_at(&content, at).filter(|_| is_alias_at(&content, Language::Python, at))?;
        Some((place.clone(), name.to_string()))
    })
}

/// Where to ask for a rename that ty (1.5.0) gives no declaration of when asked at `loc`:
/// at the import that gives a module the name, for `shop.build` after `from .orders
/// import make as build`, and else at what is `declared`, for the `total` that `from core
/// import total as total` takes. `None` where that is `loc`.
async fn declaring_name(
    lsp: &dyn LspService,
    loc: &ParsedLocation,
    declared: &Location,
) -> Result<Option<ParsedLocation>, LspError> {
    let content = std::fs::read_to_string(&loc.file)?;
    let at = (loc.line, loc.column);
    let Some(name) = identifier_at(&content, at) else {
        return Ok(None);
    };
    let placed = |file: PathBuf, (line, column)| ParsedLocation {
        file,
        line,
        column,
        ..loc.clone()
    };
    if let Some(taken) = qualified_at(&content, at) {
        for module in modules_of(lsp, &loc.file, &taken).await? {
            let content = std::fs::read_to_string(&module)?;
            let place = PythonModule::read(&content).and_then(|module| module.place_of(name));
            if let Some(at) = place.filter(|at| is_alias_at(&content, Language::Python, *at)) {
                return Ok(Some(placed(module, at)));
            }
        }
    }
    let content = std::fs::read_to_string(&declared.file)?;
    let at = (declared.line, declared.column);
    let is_loc = declared.covers(&loc.file, loc.line, loc.column);
    let is_named = identifier_at(&content, at) == Some(name) && !is_loc;
    Ok(is_named.then(|| placed(declared.file.clone(), at)))
}

/// The files of the modules that `taken`, in `file`, may be taken of: after `import shop`
/// and `import shop.orders` the server leads from `shop` to both.
async fn modules_of(
    lsp: &dyn LspService,
    file: &Path,
    taken: &QualifiedName,
) -> Result<Vec<PathBuf>, LspError> {
    let Through::Value((line, column)) = taken.through else {
        return Ok(Vec::new());
    };
    let named = lsp.goto_definition(file, line, column).await?.data;
    let places = named.into_iter().flat_map(|named| named.candidates);
    let modules = places.filter(|at| (at.line, at.column) == (1, 1));
    Ok(modules.map(|at| at.file).collect())
}

/// Add to `renamed` the edits of the places that take `name` of the module to which the
/// import at `alias` gives it ([`alias_through_module`]).
async fn add_uses_through_module(
    app: &App,
    alias: &Location,
    name: &str,
    new_name: &str,
    renamed: &mut RenameResult,
) -> Result<(), LspError> {
    let content = std::fs::read_to_string(&alias.file)?;
    let place = PythonModule::read(&content).and_then(|module| module.place_of(name));
    if place != Some((alias.line, alias.column)) {
        return Ok(());
    }
    let files = FileFilter::new(app.root())
        .discover_files(Language::Python.extensions())
        .files;
    let shares = crate::infra::in_shares(&files, |share| {
        let taken = share.flat_map(|file| {
            let content = std::fs::read_to_string(file).unwrap_or_default();
            let taken = qualified_names(&content, Language::Python, name).into_iter();
            taken.map(move |taken| (file.clone(), taken))
        });
        taken.collect::<Vec<_>>()
    });
    let taken: Vec<(PathBuf, QualifiedName)> = shares.into_iter().flatten().collect();
    let modules: Vec<_> = futures::stream::iter(&taken)
        .map(|(file, taken)| modules_of(app.lsp.as_ref(), file, taken))
        .buffered(SERVER_QUERY_CONCURRENCY)
        .try_collect()
        .await?;
    for ((file, taken), modules) in taken.iter().zip(modules) {
        let (line, column) = taken.at;
        let at = Location::point(file.clone(), line, column);
        if modules.contains(&alias.file) && !renamed.edits(&at) {
            let name = WrittenName {
                name: name.to_string(),
                line,
                column,
            };
            write_over(renamed, at.file, &name, new_name);
        }
    }
    Ok(())
}

/// The refusal of a rename of what the project does not declare by that name: a module,
/// which its file names, or what a library declares.
fn keeps_its_declaration(
    root: &Path,
    loc: &ParsedLocation,
    declared: &Location,
    renamed: &RenameResult,
    new_name: &str,
) -> LspError {
    let content = std::fs::read_to_string(&loc.file).unwrap_or_default();
    let name = identifier_at(&content, (loc.line, loc.column)).unwrap_or_default();
    let file = LocationOutput::from_location(declared, root).file;
    let is_imported = places_of(renamed, new_name).iter().any(|place| {
        let content = std::fs::read_to_string(&place.file).unwrap_or_default();
        PythonModule::read(&content)
            .is_some_and(|module| module.is_imported_at((place.line, place.column)))
    });
    let why = match (declared.line, declared.column) {
        (1, 1) => format!(
            "`{name}` is the module {file} and takes its name from the file, so a rename of its \
             uses alone would break them."
        ),
        _ => format!(
            "`{name}` is declared in {file}, which is no source of this project, and a rename \
             would part it from what else uses it."
        ),
    };
    let instead = match is_imported {
        true => format!(
            " To call it `{new_name}` in one file, have its import say `as {new_name}` and edit \
             its uses there."
        ),
        false => String::new(),
    };
    LspError::UnsupportedEdit(format!("{why}{instead} Nothing was changed"))
}

/// The names of the classes that declare the attributes `declared`.
fn classes_declaring<'a>(
    declared: impl Iterator<Item = &'a Location>,
) -> Result<BTreeSet<String>, LspError> {
    let mut classes = BTreeSet::new();
    for at in declared {
        let content = std::fs::read_to_string(&at.file)?;
        let attribute = attribute_at(&content, (at.line, at.column));
        classes.extend(attribute.map(|attribute| attribute.class.name));
    }
    Ok(classes)
}

/// The names of the modules that an edit shows to hold a global, and of the packages
/// above them.
fn modules_holding(root: &Path, renamed: &RenameResult) -> BTreeSet<String> {
    let mut modules = BTreeSet::new();
    for file in renamed.changes.iter().map(|change| &change.file) {
        let within = file.strip_prefix(root).unwrap_or(file);
        let packages = within.parent().into_iter().flat_map(Path::components);
        modules.extend(packages.map(|name| name.as_os_str().to_string_lossy().into_owned()));
        modules.insert(module_name(file));
    }
    modules
}

/// The strings that give what is declared at one of `places` its name once more.
fn repeated_names(places: &[Location]) -> Vec<(PathBuf, WrittenName)> {
    let files: BTreeSet<&PathBuf> = places.iter().map(|at| &at.file).collect();
    let mut repeated = Vec::new();
    for file in files {
        let content = std::fs::read_to_string(file).unwrap_or_default();
        let in_file = places.iter().filter(|at| at.file == *file);
        let names = PythonModule::read(&content)
            .into_iter()
            .flat_map(|module| module.repeated_at(in_file.clone().map(|at| (at.line, at.column))));
        repeated.extend(names.map(|name| (file.clone(), name)));
    }
    repeated
}

/// The extensions of what is written for a reader and no program.
const DOCUMENTS: [&str; 6] = ["md", "markdown", "mdx", "rst", "adoc", "txt"];

/// A hint of the text that keeps the old name and may stand for what was renamed: a
/// string that is the name in a file that is edited, and a path that comes to it from
/// one of `holders`, as `shop.orders:Order.make` in `patch`, in `pyproject.toml` or in a
/// Dockerfile. What a program does with text is not known.
fn kept_in_text(
    root: &Path,
    renamed: &RenameResult,
    old_name: &str,
    holders: &BTreeSet<String>,
) -> Option<String> {
    let edited: BTreeSet<&Path> = (renamed.changes.iter())
        .map(|change| change.file.as_path())
        .collect();
    let lines_of = |file: &Path| {
        let content = std::fs::read_to_string(file).unwrap_or_default();
        let mut lines = BTreeSet::new();
        if !content.contains(old_name) {
            return lines;
        }
        let paths_in = |text: &str, first: u32| {
            let lines = text.lines().zip(first..);
            let named = lines.filter(|(line, _)| leads_to(line, old_name, holders));
            named.map(|(_, line)| line).collect::<Vec<u32>>()
        };
        if Language::from_path(file) != Language::Python {
            lines.extend(paths_in(&content, 1));
            return lines;
        }
        let module = PythonModule::read(&content);
        for (text, at) in module.iter().flat_map(PythonModule::strings) {
            if text == old_name {
                let is_kept = edited.contains(file)
                    && !renamed.edits(&Location::point(file.to_path_buf(), at.0, at.1));
                lines.extend(is_kept.then_some(at.0));
            } else {
                lines.extend(paths_in(text, at.0));
            }
        }
        lines
    };
    let files = FileFilter::new(root).discover_files(&[]).files;
    let shares = crate::infra::in_shares(&files, |share| {
        share
            .flat_map(|file| {
                lines_of(file)
                    .into_iter()
                    .map(move |line| (file.clone(), line))
            })
            .collect::<Vec<_>>()
    });
    let mut kept: Vec<(PathBuf, u32)> = shares.into_iter().flatten().collect();
    // What a program reads comes before what only tells of it.
    let is_document = |file: &Path| has_extension(file, &DOCUMENTS);
    kept.sort_by(|(one, at), (other, beside)| {
        (is_document(one), one, at).cmp(&(is_document(other), other, beside))
    });
    let shown = kept.iter().map(|(file, line)| {
        let file = LocationOutput::from_path(file, *line, 1, root).file;
        format!("{file}:{line}")
    });
    let shown: Vec<String> = shown.collect();
    (!shown.is_empty()).then(|| {
        format!(
            "{} line(s) keep the old name in a string or outside the code: {}. Edit those that \
             stand for what was renamed",
            shown.len(),
            name_to_look_at(&shown)
        )
    })
}

/// Whether `text` writes a path, its steps apart by `.` or `:`, that comes to `name` from
/// one of `holders`.
fn leads_to(text: &str, name: &str, holders: &BTreeSet<String>) -> bool {
    let is_step = |c: char| is_identifier_char(c) || matches!(c, '.' | ':');
    let paths = text.split(|c| !is_step(c));
    paths.into_iter().any(|path| {
        let steps: Vec<&str> = path.split(['.', ':']).collect();
        (steps.windows(2)).any(|pair| pair[1] == name && holders.contains(pair[0]))
    })
}

/// Where a module that a renamed import gives the global `old_name` is given it by another
/// import too, as under the other side of a condition.
fn imported_beside(renamed: &RenameResult, old_name: &str) -> Vec<Location> {
    let mut beside = Vec::new();
    for change in &renamed.changes {
        let Ok(content) = std::fs::read_to_string(&change.file) else {
            continue;
        };
        let Some(module) = PythonModule::read(&content) else {
            continue;
        };
        let imports = module.globals_imported(old_name).into_iter();
        let imports =
            imports.map(|(line, column)| Location::point(change.file.clone(), line, column));
        let (given, kept): (Vec<_>, Vec<_>) = imports.partition(|at| renamed.edits(at));
        if !given.is_empty() {
            beside.extend(kept);
        }
    }
    beside
}

/// A hint of the declarations of `old_name` that one of the renamed `places` may
/// run as well and that keep it: where a value is of one of two classes, as one
/// chosen by platform is, a call runs the method of either.
async fn kept_alternatives(
    app: &App,
    renamed: &RenameResult,
    places: &[Location],
    old_name: &str,
    new_name: &str,
) -> Result<Option<String>, LspError> {
    let named: Vec<_> = futures::stream::iter(places)
        .map(|at| app.lsp.goto_definition(&at.file, at.line, at.column))
        .buffered(SERVER_QUERY_CONCURRENCY)
        .try_collect()
        .await?;
    let mut kept: Vec<(Location, &Location)> = Vec::new();
    for (place, named) in places.iter().zip(named) {
        for at in named.data.into_iter().flat_map(|named| named.candidates) {
            let is_known = renamed.edits(&at) || kept.iter().any(|(known, _)| known.is_at(&at));
            let spells = |content: String| {
                identifier_at(&content, (at.line, at.column)).is_some_and(|name| name == old_name)
            };
            if !is_known && std::fs::read_to_string(&at.file).is_ok_and(spells) {
                kept.push((at, place));
            }
        }
    }
    let Some((_, place)) = kept.first() else {
        return Ok(None);
    };
    let shown = |at: &Location| {
        let at = LocationOutput::from_location(at, app.root());
        format!("{}:{}:{}", at.file, at.line, at.column)
    };
    let (own, outside): (Vec<_>, Vec<_>) =
        (kept.iter()).partition(|(at, _)| at.file.starts_with(app.root()));
    let own: Vec<String> = own.iter().map(|(at, _)| shown(at)).collect();
    let mut declarations = own.clone();
    declarations.extend((!outside.is_empty()).then(|| "one outside the project".to_string()));
    let remedy = match own.is_empty() {
        true => String::new(),
        false => format!(". Rename it too: {}", renames_of(&own, new_name)),
    };
    Ok(Some(format!(
        "A renamed use may run another `{old_name}` as well, which keeps its name: {}, as at \
         {}{remedy}",
        name_some(&declarations),
        shown(place),
    )))
}

/// Add to `renamed` the edits of the other declarations of the name `old_name`
/// in `files` that a use renamed by it may run: a Python scope can declare one
/// under each side of a condition. ty (1.5.0) renames a use with whichever of
/// them it is asked at, and leaves the rest. A hint names those that no such use
/// tells of.
async fn add_alternatives(
    app: &App,
    files: BTreeSet<&Path>,
    old_name: &str,
    new_name: &str,
    renamed: &mut RenameResult,
) -> Result<Option<String>, LspError> {
    fn add_named<'a>(symbols: &'a [Symbol], name: &str, found: &mut Vec<&'a Symbol>) {
        for symbol in symbols {
            found.extend((symbol.name == name).then_some(symbol));
            add_named(&symbol.children, name, found);
        }
    }
    let mut kept: Vec<Location> = Vec::new();
    for file in files {
        let options = FindSymbolsOptions::default().with_depth(10);
        let symbols = app.lsp.find_symbols(file, options).await?;
        let mut declared = Vec::new();
        add_named(&symbols, old_name, &mut declared);
        loop {
            let (known, others): (Vec<&Symbol>, Vec<&Symbol>) =
                (declared.iter().copied()).partition(|symbol| renamed.edits(&symbol.location));
            let beside = |other: &&Symbol| known.iter().any(|known| known.scope() == other.scope());
            let others: Vec<&Symbol> = others.into_iter().filter(beside).collect();
            let mut is_whole = true;
            for other in &others {
                let at = &other.location;
                let more = app
                    .lsp
                    .rename(&at.file, at.line, at.column, new_name)
                    .await?;
                if let Some(more) = more.data.filter(|more| shares_an_edit(renamed, more)) {
                    renamed.add(more);
                    is_whole = false;
                }
            }
            if is_whole {
                kept.extend(others.iter().map(|other| other.location.clone()));
                break;
            }
        }
    }
    Ok(kept_hint("The file", &kept, app.root(), new_name))
}

/// A hint of the other declarations of a renamed name that nothing tells are the
/// same as it.
fn kept_hint(declaring: &str, kept: &[Location], root: &Path, new_name: &str) -> Option<String> {
    let shown = |at: &Location| {
        let at = LocationOutput::from_location(at, root);
        format!("{}:{}:{}", at.file, at.line, at.column)
    };
    let kept: Vec<String> = kept.iter().map(shown).collect();
    (!kept.is_empty()).then(|| {
        format!(
            "{declaring} declares the name {} more time(s), where it is kept. Rename it where it \
             stands for the same: {}",
            kept.len(),
            renames_of(&kept, new_name)
        )
    })
}

/// The commands that rename what is declared at each of `places`.
fn renames_of(places: &[String], new_name: &str) -> String {
    let new_name = shell_arg(new_name);
    let rename = |at: &String| format!("`symora rename -- {} {new_name}`", shell_arg(at));
    name_some(&places.iter().map(rename).collect::<Vec<String>>())
}

/// Add to `renamed` the edits of what other builds declare in place of a Go
/// declaration, as a file for another system does, where a use renamed with it runs
/// that too; and a hint of those that no such use tells are its counterparts. gopls
/// (0.25.0) renames the one it is asked at with every use, which leaves the other
/// builds without what they call.
async fn add_other_builds(
    app: &App,
    loc: &ParsedLocation,
    new_name: &str,
    renamed: &mut RenameResult,
) -> Result<Option<String>, LspError> {
    let lsp = app.lsp.as_ref();
    let named = lsp.goto_definition(&loc.file, loc.line, loc.column).await?;
    let Some(declared) = (named.data)
        .map(|named| named.location)
        .filter(|at| renamed.edits(at))
    else {
        return Ok(None);
    };
    let mut kept = Vec::new();
    for at in declared_in_other_builds(&declared)? {
        let more = match lsp.rename(&at.file, at.line, at.column, new_name).await {
            Ok(more) => more.data.filter(|more| shares_an_edit(renamed, more)),
            Err(LspError::ServerError { .. }) => None,
            Err(error) => return Err(error),
        };
        match more {
            Some(more) => renamed.add(more),
            None => kept.push(at),
        }
    }
    Ok(kept_hint("Another build", &kept, app.root(), new_name))
}

/// Where the other files of its package declare what `declared` does.
fn declared_in_other_builds(declared: &Location) -> Result<Vec<Location>, LspError> {
    let content = std::fs::read_to_string(&declared.file)?;
    let mut found = Vec::new();
    for entry in std::fs::read_dir(declared.file.parent().unwrap_or(Path::new(".")))? {
        let file = entry?.path();
        if file == declared.file || Language::from_path(&file) != Language::Go {
            continue;
        }
        let Ok(other) = std::fs::read_to_string(&file) else {
            continue;
        };
        let at = declared_in_package_too(&content, (declared.line, declared.column), &other);
        found.extend(at.map(|(line, column)| Location::point(file, line, column)));
    }
    found.sort_by(|one, other| one.file.cmp(&other.file));
    Ok(found)
}

fn shares_an_edit(one: &RenameResult, other: &RenameResult) -> bool {
    other.changes.iter().any(|change| {
        let edits = change.edits.iter().map(|edit| &edit.range.start);
        let mut at = edits.map(|at| (at.line + 1, at.character + 1));
        at.any(|(line, column)| one.edits(&Location::point(change.file.clone(), line, column)))
    })
}

/// A hint of where `new_name` already names something that the renamed symbol
/// would hide or be hidden by: a declaration or an import in a scope it
/// shares ([`taken_beside`]), or a member of a class above or below its own. What
/// runs then is another, and nothing says so. A local variable is not looked
/// for.
async fn taken_hint(
    app: &App,
    loc: &ParsedLocation,
    renamed: &RenameResult,
    new_name: &str,
) -> Result<Option<String>, LspError> {
    let (mut taken, mut classes) = taken_beside(app.root(), renamed, new_name);
    if Language::from_path(&loc.file) == Language::Python
        && let Some(declared) = (app
            .lsp
            .goto_definition(&loc.file, loc.line, loc.column)
            .await?)
            .data
    {
        let at = declared.location;
        let content = std::fs::read_to_string(&at.file)?;
        let class = attribute_at(&content, (at.line, at.column)).map(|attribute| attribute.class);
        classes.extend(class.map(|class| Location::point(at.file, class.line, class.column)));
    }
    for class in &classes {
        for at in declared_in_family(app.lsp.as_ref(), app.root(), class, new_name).await? {
            let at = LocationOutput::from_location(&at, app.root());
            let at = format!("{}:{}", at.file, at.line);
            if !taken.contains(&at) {
                taken.push(at);
            }
        }
    }
    Ok((!taken.is_empty()).then(|| {
        format!(
            "`{new_name}` already names something else where the renamed symbol is declared or \
             used, or in a class above or below: {}. After the rename one hides the other there",
            name_some(&taken)
        )
    }))
}

/// Where `new_name` names something else beside a renamed declaration, or for
/// one no type holds at the top of a file that uses it; and the types that hold
/// a renamed one.
fn taken_beside(
    root: &Path,
    renamed: &RenameResult,
    new_name: &str,
) -> (Vec<String>, Vec<Location>) {
    let mut sources = Vec::new();
    for change in &renamed.changes {
        let Ok(content) = std::fs::read_to_string(&change.file) else {
            continue;
        };
        let language = Language::from_path(&change.file);
        let declared = SymbolExtractor::shared().extract(&change.file, &content, language);
        sources.push((&change.file, content, declared));
    }
    let declared = || sources.iter().flat_map(|(_, _, declared)| declared);
    let (renamed, named): (Vec<&Symbol>, Vec<&Symbol>) = declared()
        .filter(|symbol| symbol.name == new_name || renamed.edits(&symbol.location))
        .partition(|symbol| symbol.name != new_name);
    let is_global = renamed.iter().any(|symbol| symbol.scope().is_none());
    let mut taken = Vec::new();
    for (file, content, _) in &sources {
        let at = LocationOutput::from_path(file, 1, 1, root).file;
        let beside = named.iter().filter(|symbol| {
            symbol.location.file == **file
                && (renamed.iter()).any(|renamed| {
                    // A C++ namespace goes on from one file to the next.
                    renamed.scope() == symbol.scope()
                        && (renamed.container.is_none() || renamed.location.file == **file)
                })
        });
        let lines: Vec<String> = beside
            .map(|symbol| format!("{at}:{}", symbol.location.line))
            .collect();
        let language = Language::from_path(file);
        let is_imported = || {
            is_global
                && match language {
                    Language::Python => {
                        PythonModule::read(content).is_some_and(|module| module.binds(new_name))
                    }
                    Language::TypeScript | Language::JavaScript => {
                        imports_name(content, language, new_name)
                    }
                    _ => false,
                }
        };
        match lines.is_empty() {
            false => taken.extend(lines),
            true if is_imported() => taken.push(at),
            true => {}
        }
    }
    let mut holders: Vec<Location> = Vec::new();
    for at in renamed.iter().map(|symbol| &symbol.location) {
        let listed = sources.iter().find(|(file, ..)| **file == at.file);
        let holder = listed.and_then(|(.., listed)| utils::holder_of(listed, at.line, at.column));
        let holder = holder.filter(|holder| holder.kind.holds_members());
        let is_known = |at: &Location| holders.iter().any(|known| known.is_at(at));
        if let Some(at) = holder
            .map(|holder| &holder.location)
            .filter(|at| !is_known(at))
        {
            holders.push(at.clone());
        }
    }
    (taken, holders)
}

/// Add the edit that writes `new_name` over `name` in `file`, where the server
/// gave none: two there would overlap.
fn write_over(renamed: &mut RenameResult, file: PathBuf, name: &WrittenName, new_name: &str) {
    if renamed.edits(&Location::point(file.clone(), name.line, name.column)) {
        return;
    }
    let at = |character| Position {
        line: name.line - 1,
        character,
    };
    let start = name.column - 1;
    renamed.changes.push(FileChangeWithEdits {
        file,
        edits: vec![TextEdit {
            range: Range {
                start: at(start),
                end: at(start + name.name.chars().count() as u32),
            },
            new_text: new_name.to_string(),
        }],
        expected_hash: None,
    });
}

/// A rename is the language server's reference set turned into edits, so a
/// set computed while the workspace was still indexing renames some call
/// sites and leaves the rest — a broken tree the disclosure cannot undo.
/// A preview still runs: it shows what has been computed so far, marked as
/// the lower bound it is.
///
/// The degradations differ in what can settle them. A timed-out wait is one a
/// retry can still see confirmed, and an edit set known to be partial would
/// leave the files it lacks with the old name, so neither is ever applied. An
/// unconfirmed one is usually a server with no readiness channel at all,
/// where no retry ever confirms, so the caller may accept it once they have
/// reviewed the preview.
fn refuse_partial_rename(
    indexing: Option<IndexingDegradation>,
    left_out: &[String],
    dry_run: bool,
    accept_unconfirmed: bool,
) -> Option<OutputError> {
    let degradation = indexing.filter(|_| !dry_run)?;
    let hint = match degradation {
        IndexingDegradation::TimedOut => {
            "Use `--dry-run` to inspect the edits. The readiness wait exhausted its budget; \
             retrying may help when the language server subsequently confirms readiness."
                .to_string()
        }
        IndexingDegradation::Partial => format!(
            "The edits would leave files with the old name. {}",
            left_out.join(". ")
        ),
        IndexingDegradation::Unconfirmed if accept_unconfirmed => return None,
        IndexingDegradation::Unconfirmed => {
            "Use `--dry-run` to inspect the edits, then apply them with `--accept-unconfirmed`. \
             The language server has not confirmed workspace readiness; retrying alone does \
             not establish completeness."
                .to_string()
        }
    };
    Some(
        OutputError::precondition_failed(format!(
            "Rename refused: workspace completeness is not confirmed for the edit set \
             (indexing: {})",
            degradation.as_str(),
        ))
        .with_hint(hint),
    )
}

/// What a rename that went through says about itself: a preview names how
/// its edits can be applied, and an application the server could not confirm
/// names what is left to check.
fn rename_message(dry_run: bool, indexing: Option<IndexingDegradation>) -> Option<&'static str> {
    match (dry_run, indexing) {
        (true, None) => Some("Preview only. Run without --dry-run to apply changes."),
        (true, Some(IndexingDegradation::Unconfirmed)) => Some(
            "Preview only. Workspace readiness was not confirmed; review the edits, then apply \
             them with --accept-unconfirmed.",
        ),
        (true, Some(IndexingDegradation::Partial)) => Some(
            "Preview only. The edits leave out the files hints name, so application is refused.",
        ),
        (true, Some(IndexingDegradation::TimedOut)) => Some(
            "Preview only. The readiness wait timed out; application is refused until a retry \
             confirms readiness.",
        ),
        (false, Some(_)) => Some(
            "Applied without confirmed workspace readiness; check that no reference kept the \
             old name.",
        ),
        (false, None) => None,
    }
}

async fn get_symbol_name_at_position(app: &App, loc: &ParsedLocation) -> Option<String> {
    // 1. Try prepareRename (LSP standard)
    if let Ok(Some(result)) = app
        .lsp
        .prepare_rename(&loc.file, loc.line, loc.column)
        .await
    {
        return Some(result.placeholder);
    }

    // 2. Try find_symbols: the symbol whose name the position is on
    if let Ok(symbols) = app
        .lsp
        .find_symbols(&loc.file, FindSymbolsOptions::default().with_depth(10))
        .await
        && let Some(sym) = find_named_at_position(&symbols, loc.line, loc.column)
    {
        return Some(sym.name.clone());
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::errors::ErrorCode;

    /// One name hides another only in a scope they share: beside the renamed
    /// declaration, and for a global in each file that takes it.
    #[test]
    fn a_new_name_something_else_has_in_the_same_scope_is_told() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, content: &str| {
            std::fs::write(dir.path().join(name), content).unwrap();
        };
        write(
            "core.py",
            "def fetch(): ...\ndef load(): ...\nclass A:\n    def go(self): ...\n    \
             def run(self): ...\nclass B:\n    def stop(self): ...\n",
        );
        write(
            "use.py",
            "import os.path\nfrom core import fetch\nfrom json import load, dump\n",
        );
        write(
            "use.ts",
            "import { load } from \"./a.js\";\nfunction fetch() {}\n",
        );
        write(
            "lib.rs",
            "fn fetch() {}\nmod tests {\n    fn load() {}\n}\nfn dump() {}\n",
        );
        write("core.h", "namespace n { void fetch(); }\n");
        write(
            "core.cpp",
            "namespace n { void load(); }\nnamespace m { void dump(); }\nauto f = n::fetch;\n",
        );
        let told = |new_name: &str, edited: &[(&str, u32, u32)]| {
            let mut renamed = RenameResult::default();
            for (file, line, column) in edited {
                let name = WrittenName {
                    name: "old".to_string(),
                    line: *line,
                    column: *column,
                };
                write_over(&mut renamed, dir.path().join(file), &name, new_name);
            }
            let (taken, _) = taken_beside(dir.path(), &renamed, new_name);
            (!taken.is_empty()).then(|| taken.join(", "))
        };
        let global = [("core.py", 1, 5), ("use.py", 2, 18)];
        assert_eq!(told("load", &global).unwrap(), "core.py:2, use.py");
        assert_eq!(told("dump", &global).unwrap(), "use.py");
        assert_eq!(told("os", &global).unwrap(), "use.py");
        assert_eq!(told("path", &global), None);
        assert_eq!(told("load", &[("use.ts", 2, 10)]).unwrap(), "use.ts");
        assert_eq!(told("stop", &global), None);
        assert_eq!(told("run", &[("core.py", 4, 9)]).unwrap(), "core.py:5");
        assert_eq!(told("stop", &[("core.py", 4, 9)]), None);
        assert_eq!(told("load", &[("core.py", 4, 9)]), None);
        assert_eq!(told("load", &[("lib.rs", 1, 4)]), None);
        assert_eq!(told("dump", &[("lib.rs", 1, 4)]).unwrap(), "lib.rs:5");
        let in_namespace = [("core.h", 1, 20), ("core.cpp", 3, 13)];
        assert_eq!(told("load", &in_namespace).unwrap(), "core.cpp:1");
        assert_eq!(told("dump", &in_namespace), None);
    }

    /// A server that renames the name itself has it edited once.
    #[test]
    fn a_name_the_server_edits_is_written_over_once() {
        let name = |line| WrittenName {
            name: "run".to_string(),
            line,
            column: 13,
        };
        let file = PathBuf::from("core.py");
        let mut renamed = RenameResult::default();
        for line in [2, 2, 3] {
            write_over(&mut renamed, file.clone(), &name(line), "go");
        }
        let edits = renamed.changes.iter().flat_map(|change| &change.edits);
        let lines: Vec<u32> = edits.map(|edit| edit.range.start.line).collect();
        assert_eq!(lines, [1, 2]);
    }

    #[test]
    fn unverified_rename_edits_are_preview_only_unless_an_unconfirmed_one_is_accepted() {
        for degradation in [
            IndexingDegradation::TimedOut,
            IndexingDegradation::Partial,
            IndexingDegradation::Unconfirmed,
        ] {
            let error = refuse_partial_rename(Some(degradation), &[], false, false).unwrap();
            assert_eq!(error.code, ErrorCode::PreconditionFailed);
            assert!(error.message.contains(degradation.as_str()));
            assert!(refuse_partial_rename(Some(degradation), &[], true, false).is_none());
        }
        assert!(
            refuse_partial_rename(Some(IndexingDegradation::Unconfirmed), &[], false, true)
                .is_none()
        );
        for degradation in [IndexingDegradation::TimedOut, IndexingDegradation::Partial] {
            assert!(
                refuse_partial_rename(Some(degradation), &[], false, true).is_some(),
                "an edit set known to be short is never accepted: {degradation:?}"
            );
        }
        assert!(refuse_partial_rename(None, &[], false, false).is_none());
        assert!(refuse_partial_rename(None, &[], true, false).is_none());
    }
}
