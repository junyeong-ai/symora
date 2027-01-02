//! Source mutations share project-boundary validation, revision-checked
//! writes, unified previews, and typed output (`EditOutput`).
//!
//! Symbol-targeted subcommands (`replace-body`, `insert-before`,
//! `insert-after`) operate on whole lines of the symbol's full
//! declaration span — the body the agent supplies is taken verbatim,
//! indentation included. `pattern` is character-precise; all columns at
//! this boundary are 1-indexed *character* counts (the AST layer's byte
//! columns are converted before they reach the core).

use std::path::{Path, PathBuf};

use anyhow::Result;
use clap::{Args, Subcommand};

use crate::app::App;
use crate::cli::exports::exports_of;
use crate::cli::left_out::left_out_hints;
use crate::cli::python_members::qualifier;
use crate::cli::response::disclosure::{Cap, name_some, with_cap};
use crate::cli::response::{LineRange, Section};
use crate::cli::source_text::is_heading;
use crate::cli::supertypes::{Given, Supertypes};
use crate::cli::utils::{shell_arg, text_search};
use crate::infra::ast::is_identifier_char;
use crate::models::lsp::IndexingDegradation;
use crate::models::symbol::{Language, Location, Symbol};
use crate::services::source_scan::spells_identifier;
use crate::utils::char_to_byte_index;

mod pattern;
mod preview;
mod splice;
mod target;
mod workspace_edit;
mod write;

use pattern::pattern_edit;
use splice::{BYTE_ORDER_MARK, FileDocument, LineSplice, to_lines};
use target::{Addressed, resolve_symbol, symbol_line_span};

pub use preview::EditPreview;
pub use workspace_edit::{AppliedFileChange, apply_workspace_edits};
pub(crate) use write::lock_edits;

#[derive(Args, Debug)]
pub struct EditArgs {
    #[command(subcommand)]
    pub command: EditCommand,
}

#[derive(Subcommand, Debug)]
pub enum EditCommand {
    /// Replace a symbol's entire definition — the whole lines `symbols
    /// --body` returns, from the decorator, attribute or doc-comment lines it
    /// opens with through its closing brace — pass the complete definition,
    /// not just the inner code.
    ReplaceBody {
        /// Target: `file:line[:col]` (location) or file path (with --symbol)
        target: String,

        /// Symbol path/pattern when target is a file (name, "Class/method", or "*/method")
        #[arg(short = 's', long)]
        symbol: Option<String>,

        /// Complete replacement for the symbol's definition — signature,
        /// braces, and body, indentation included. Pass `-` to read from
        /// stdin.
        #[arg(long)]
        body: String,

        #[command(flatten)]
        preview: EditPreview,

        /// After an applied edit, pull LSP diagnostics for the file and
        /// attach them to the output. Ignored on dry runs.
        #[arg(long)]
        with_diagnostics: bool,

        /// After an applied edit, also pull diagnostics for the edited
        /// symbol's caller files (its one-hop references). Ignored on dry
        /// runs.
        #[arg(long)]
        verify_callers: bool,
    },

    /// Insert source lines immediately before a symbol.
    InsertBefore {
        /// Target: `file:line[:col]` (location) or file path (with --symbol)
        target: String,

        /// Symbol path/pattern when target is a file (name, "Class/method", or "*/method")
        #[arg(short = 's', long)]
        symbol: Option<String>,

        /// Source code to insert. Pass `-` to read from stdin.
        #[arg(long)]
        code: String,

        #[command(flatten)]
        preview: EditPreview,

        /// After an applied edit, pull LSP diagnostics for the file and
        /// attach them to the output. Ignored on dry runs.
        #[arg(long)]
        with_diagnostics: bool,

        /// After an applied edit, also pull diagnostics for the edited
        /// symbol's caller files (its one-hop references). Ignored on dry
        /// runs.
        #[arg(long)]
        verify_callers: bool,
    },

    /// Insert source lines immediately after a symbol.
    InsertAfter {
        /// Target: `file:line[:col]` (location) or file path (with --symbol)
        target: String,

        /// Symbol path/pattern when target is a file (name, "Class/method", or "*/method")
        #[arg(short = 's', long)]
        symbol: Option<String>,

        /// Source code to insert. Pass `-` to read from stdin.
        #[arg(long)]
        code: String,

        #[command(flatten)]
        preview: EditPreview,

        /// After an applied edit, pull LSP diagnostics for the file and
        /// attach them to the output. Ignored on dry runs.
        #[arg(long)]
        with_diagnostics: bool,

        /// After an applied edit, also pull diagnostics for the edited
        /// symbol's caller files (its one-hop references). Ignored on dry
        /// runs.
        #[arg(long)]
        verify_callers: bool,
    },

    /// Delete a symbol's full definition, with the blank lines that set it
    /// apart from a neighbour it no longer has. Always reports references
    /// outside the deleted span that would dangle; with
    /// `--expect-no-references` the report becomes a checked
    /// precondition and the delete is refused while they exist or
    /// cannot be verified.
    Delete {
        /// Target: `file:line[:col]` (location) or file path (with --symbol)
        target: String,

        /// Symbol path/pattern when target is a file (name, "Class/method", or "*/method")
        #[arg(short = 's', long)]
        symbol: Option<String>,

        /// Make verified reference-freedom a precondition: refuse the delete
        /// (no write) unless the reference check verified zero references
        /// outside the deleted span. Fail-closed: an unsupported or failed
        /// check, a zero computed under degraded indexing, or one that leaves
        /// out uses made through a supertype, also refuses. Evaluated on dry
        /// runs too.
        #[arg(long)]
        expect_no_references: bool,

        #[command(flatten)]
        preview: EditPreview,

        /// After an applied edit, pull LSP diagnostics for the file and
        /// attach them to the output. Ignored on dry runs.
        #[arg(long)]
        with_diagnostics: bool,
    },

    /// Replace code matching a tree-sitter AST pattern: in each match, the
    /// first node it captures, or the whole match where it captures none. For
    /// post-edit health checks run `symora diagnostics <file>` — pattern
    /// output is per-match, so file-level diagnostics are not attached inline.
    Pattern {
        /// File path to edit
        file: String,

        /// Tree-sitter pattern (e.g., "(function_item name: (identifier) @name)").
        /// The first captured node is the one replaced, first in the file's
        /// order, an outer node before what it holds; to test a node that
        /// comes before the one to replace, capture a node holding both
        #[arg(short, long)]
        pattern: String,

        /// Language for tree-sitter grammar
        #[arg(short, long)]
        lang: String,

        /// New text to replace matched code. Pass `-` to read from stdin.
        #[arg(short, long)]
        text: String,

        /// Which match to replace, counted from 0, or "all"; required where the
        /// pattern matches more than once
        #[arg(short, long)]
        index: Option<String>,

        #[command(flatten)]
        preview: EditPreview,
    },
}

pub async fn execute(args: EditArgs, app: &App) -> Result<()> {
    if let Err(e) = run(args.command, app).await {
        app.output.print_error(e);
    }
    Ok(())
}

async fn run(command: EditCommand, app: &App) -> Result<()> {
    ensure_source(&command)?;
    let preview = match &command {
        EditCommand::ReplaceBody { preview, .. }
        | EditCommand::InsertBefore { preview, .. }
        | EditCommand::InsertAfter { preview, .. }
        | EditCommand::Delete { preview, .. }
        | EditCommand::Pattern { preview, .. } => preview,
    };
    preview.validate()?;
    let _lock = (!preview.dry_run)
        .then(|| lock_edits(app.root()))
        .transpose()?;
    match command {
        EditCommand::ReplaceBody {
            target,
            symbol,
            body,
            preview,
            with_diagnostics,
            verify_callers,
        } => {
            let addressed = resolve_symbol(app, &target, symbol).await?;
            symbol_edit(
                app,
                "replace_body",
                &addressed,
                &preview,
                with_diagnostics,
                verify_callers,
                |span| LineSplice {
                    at: span.start as usize - 1,
                    removed: (span.end - span.start + 1) as usize,
                    new_lines: to_lines(&body),
                },
            )
            .await
        }
        EditCommand::InsertBefore {
            target,
            symbol,
            code,
            preview,
            with_diagnostics,
            verify_callers,
        } => {
            let addressed = resolve_symbol(app, &target, symbol).await?;
            symbol_edit(
                app,
                "insert_before",
                &addressed,
                &preview,
                with_diagnostics,
                verify_callers,
                |span| LineSplice {
                    at: span.start as usize - 1,
                    removed: 0,
                    new_lines: to_lines(&code),
                },
            )
            .await
        }
        EditCommand::InsertAfter {
            target,
            symbol,
            code,
            preview,
            with_diagnostics,
            verify_callers,
        } => {
            let addressed = resolve_symbol(app, &target, symbol).await?;
            symbol_edit(
                app,
                "insert_after",
                &addressed,
                &preview,
                with_diagnostics,
                verify_callers,
                |span| LineSplice {
                    at: span.end as usize,
                    removed: 0,
                    new_lines: to_lines(&code),
                },
            )
            .await
        }
        EditCommand::Delete {
            target,
            symbol,
            expect_no_references,
            preview,
            with_diagnostics,
        } => {
            let addressed = resolve_symbol(app, &target, symbol).await?;
            delete_symbol(
                app,
                &addressed,
                &preview,
                with_diagnostics,
                expect_no_references,
            )
            .await
        }
        EditCommand::Pattern {
            file,
            pattern,
            lang,
            text,
            index,
            preview,
        } => {
            pattern_edit(
                app,
                &file,
                &pattern,
                &lang,
                &text,
                index.as_deref(),
                &preview,
            )
            .await
        }
    }
}

/// Refuse source that would not do what the edit names. A definition
/// replaced with blank lines is a delete, which `edit delete` makes while
/// reporting the references it leaves dangling, and inserting an empty
/// string changes nothing. A heading `symbols --body` printed above what it
/// read is no source, and would be written into the file.
fn ensure_source(command: &EditCommand) -> Result<()> {
    let given = match command {
        EditCommand::ReplaceBody { body, .. } => body,
        EditCommand::InsertBefore { code, .. } | EditCommand::InsertAfter { code, .. } => code,
        EditCommand::Pattern { text, .. } => text,
        EditCommand::Delete { .. } => return Ok(()),
    };
    if let Some(heading) = given.lines().find(|line| is_heading(line)) {
        anyhow::bail!(
            crate::cli::OutputError::invalid(format!("Not source but a heading: {heading}"))
                .with_hint("Nothing was changed. Pass the lines below the heading alone")
        );
    }
    match command {
        EditCommand::ReplaceBody { body, .. } if body.trim().is_empty() => {
            anyhow::bail!(
                crate::cli::OutputError::invalid("The replacement definition is blank").with_hint(
                    "To remove the declaration, run `symora edit delete`, which reports the \
                     references its removal leaves dangling",
                )
            )
        }
        EditCommand::InsertBefore { code, .. } | EditCommand::InsertAfter { code, .. }
            if code.is_empty() =>
        {
            anyhow::bail!(crate::cli::OutputError::invalid(
                "The code to insert is empty"
            ))
        }
        _ => Ok(()),
    }
}

/// Shared tail for symbol-targeted line edits: resolve the span with the
/// stale-range guard, splice, emit one `EditOutput`, tell the language layer.
async fn symbol_edit(
    app: &App,
    operation: &'static str,
    addressed: &Addressed,
    preview: &EditPreview,
    with_diagnostics: bool,
    verify_callers: bool,
    make_splice: impl FnOnce(&LineRange) -> LineSplice,
) -> Result<()> {
    let dry_run = preview.dry_run;
    let (file, symbol) = (addressed.file.as_path(), &addressed.symbol);
    let doc = FileDocument::load(file, dry_run)?;
    if crate::infra::hash_content(&doc.content) != addressed.expected_hash {
        anyhow::bail!(stale_revision(format!(
            "{} changed while resolving the symbol",
            file.display()
        )));
    }
    let span = symbol_line_span(symbol, doc.lines.len())?;
    let splice = make_splice(&span);
    if splice.removed > 0 {
        ensure_anchor_not_stale(symbol, &doc.lines)?;
        ensure_exclusive_line_ownership(&doc.lines, symbol, &span, &addressed.declared_with)?;
    }
    // The caller files are the declaration's references, which a member the
    // server resolves elsewhere leaves short: a check that would pass for
    // the files it cannot see is refused before anything is written.
    if verify_callers
        && !dry_run
        && let Some(member) = qualifier(app, file)
    {
        anyhow::bail!(member.refusal("The edit with --verify-callers"));
    }
    // Resolve the caller files BEFORE the edit lands: editing a symbol does not
    // move which files reference it, and resolving against the pre-edit state
    // avoids any post-edit position drift. Their diagnostics are pulled after
    // the write.
    let caller_files = if verify_callers && !dry_run {
        Some(collect_caller_files(app, addressed).await)
    } else {
        None
    };
    let target = Some((symbol.path().to_string(), symbol.kind.to_string()));
    let mut output = doc.commit(app, operation, splice, span, target, preview)?;
    // verify-callers must cover SAME-FILE callers too — they live in the edited
    // file, which collect_caller_files deliberately excludes (to avoid
    // double-diagnosis). So verify-callers implies the edited file's own
    // diagnostics even without --with-diagnostics; otherwise a same-file
    // call-site break would be silently dropped and the empty caller list would
    // read as authoritative.
    output.diagnostics =
        pull_diagnostics(app, file, dry_run, with_diagnostics || verify_callers).await;
    if let Some(callers) = caller_files {
        // Caller diagnostics can reflect the edit only once the server holds
        // it, and the reference lookup opened the edited file's overlay at the
        // old content, so sync it before pulling them. `finish` re-syncs after
        // this returns, which is then a no-op.
        let edited = [file.to_path_buf()];
        app.lsp.note_files_edited(&edited).await;
        output.caller_verification = Some(verify_caller_files(app, callers).await);
    }
    app.output.print_success(output);
    finish(app, file, dry_run).await;
    Ok(())
}

/// Whole-line operations (replace-body, delete) must not take neighbour
/// code with them. This is an exact check, not a heuristic: if the
/// symbol's declaration declares other names too (`declared_with`: `var a,
/// b = f(…)`), its first line has non-whitespace before its declaration
/// start, or its last line has non-whitespace after its declared end
/// column, the operation is refused with the edits that can reach it —
/// never a silent over-splice.
fn ensure_exclusive_line_ownership(
    lines: &[String],
    symbol: &Symbol,
    span: &LineRange,
    declared_with: &[String],
) -> Result<()> {
    let refused = |message: String| {
        anyhow::Error::new(
            crate::cli::OutputError::unsupported(message)
                .with_hint(
                    "Rewrite it with `edit pattern`, which matches syntax rather than whole lines, or edit the text with your own editing tool",
                ),
        )
    };
    let shared = |what: &str| {
        refused(format!(
            "Symbol '{}' shares its {what} line with other code; \
             whole-line edits would remove it",
            symbol.name,
        ))
    };
    if !declared_with.is_empty() {
        let names: Vec<String> = declared_with
            .iter()
            .map(|name| format!("'{name}'"))
            .collect();
        return Err(refused(format!(
            "Symbol '{}' is declared together with {}; whole-line edits would remove {} too",
            symbol.name,
            names.join(", "),
            if names.len() == 1 { "it" } else { "them" },
        )));
    }

    let (_, start_col) = symbol.location.effective_start();
    let first = &lines[span.start as usize - 1];
    let prefix = &first[..char_to_byte_index(first, (start_col.saturating_sub(1)) as usize)];
    if !prefix.trim_start_matches(BYTE_ORDER_MARK).trim().is_empty() {
        return Err(shared("first"));
    }

    // `end_column` is the exclusive end (1-indexed); without it the LSP
    // gave no end position and there is nothing to check against.
    if let Some(end_col) = symbol.location.end_column {
        let last = &lines[span.end as usize - 1];
        let suffix = &last[char_to_byte_index(last, (end_col.saturating_sub(1)) as usize)..];
        if !suffix.trim().is_empty() {
            return Err(shared("last"));
        }
    }
    Ok(())
}

/// Refuse a destructive splice whose resolved anchor no longer matches the
/// bytes on disk. The symbol's span is computed from language-server state
/// that can lag the file about to be spliced (an overlay behind disk); if the file changed since, the span may now cover a different
/// symbol entirely, and a delete/replace there is unrecoverable. A named
/// symbol absent from its resolved NAME line is the unambiguous signal of
/// that drift — fail closed and send the agent back to re-resolve. Anonymous
/// or non-identifier names carry no such textual anchor, so they are left to
/// the EOF and line-ownership guards rather than risk a false refusal.
fn ensure_anchor_not_stale(symbol: &Symbol, lines: &[String]) -> Result<()> {
    let name = symbol.name.trim();
    let is_identifier = !name.is_empty() && name.chars().all(is_identifier_char);
    if !is_identifier {
        return Ok(());
    }
    // Check the NAME line — where the identifier literally appears — NOT the
    // declaration-range start: for a doc-commented or attributed item the range
    // begins on a leading `///`/`#[…]` line the name never occurs on, and
    // anchoring there would falsely refuse a destructive edit on every
    // documented symbol. An absent name line means the file drifted under the
    // resolved position — fail closed either way. The whole identifier, since
    // a substring would let a stale `process` pass on a replacement line like
    // `fn preprocess()`.
    let name_line = symbol.location.line;
    let on_name_line = name_line
        .checked_sub(1)
        .and_then(|i| lines.get(i as usize))
        .is_some_and(|declaration| spells_identifier(declaration, name));
    if !on_name_line {
        anyhow::bail!(stale_revision(format!(
            "Symbol '{name}' is no longer on line {name_line} of the current file — it moved or was \
             replaced since it was resolved, so a destructive edit there would hit the wrong \
             code. Re-query its position (search symbols / symbols) and rerun the edit."
        )));
    }
    Ok(())
}

/// Delete = splice to zero lines ([`deleted_lines`]), plus the safety check
/// that always runs — dry-run included. The destructive path never skips it.
/// With `expect_no_references`, the check's verified-zero result becomes a
/// precondition for the write.
async fn delete_symbol(
    app: &App,
    addressed: &Addressed,
    preview: &EditPreview,
    with_diagnostics: bool,
    expect_no_references: bool,
) -> Result<()> {
    let dry_run = preview.dry_run;
    let (file, symbol) = (addressed.file.as_path(), &addressed.symbol);
    let doc = FileDocument::load(file, dry_run)?;
    if crate::infra::hash_content(&doc.content) != addressed.expected_hash {
        anyhow::bail!(stale_revision(format!(
            "{} changed while resolving the symbol",
            file.display()
        )));
    }
    let span = symbol_line_span(symbol, doc.lines.len())?;
    ensure_anchor_not_stale(symbol, &doc.lines)?;
    ensure_exclusive_line_ownership(&doc.lines, symbol, &span, &addressed.declared_with)?;

    // A member the server resolves elsewhere hides the references the check
    // would find from other files, so no answer of it verifies their absence.
    let member = qualifier(app, file);
    if expect_no_references && let Some(member) = &member {
        anyhow::bail!(member.refusal("Delete with --expect-no-references"));
    }
    let deleted = deleted_lines(&doc.lines, &span);
    let check = check_dangling_references(app, addressed, &deleted, dry_run).await;
    if expect_no_references {
        ensure_no_dangling_references(&symbol.name, &check)?;
    }

    let splice = LineSplice {
        at: deleted.start as usize - 1,
        removed: (deleted.end - deleted.start + 1) as usize,
        new_lines: Vec::new(),
    };
    let target = Some((symbol.path().to_string(), symbol.kind.to_string()));
    let mut output = doc.commit(app, "delete", splice, deleted, target, preview)?;
    match check {
        ReferenceCheck::Checked { mut section, .. } => {
            if let Some(member) = member {
                section.hints.insert(0, member.hint.clone());
                section.coverage_gaps.push(member.coverage_gap());
            }
            output.dangling_references = Some(*section);
        }
        ReferenceCheck::Unverifiable(status) => output.references_status = Some(status),
        ReferenceCheck::Unplaced => output.references_status = Some("unavailable"),
    }
    output.diagnostics = pull_diagnostics(app, file, dry_run, with_diagnostics).await;
    app.output.print_success(output);
    finish(app, file, dry_run).await;
    Ok(())
}

/// The lines a delete takes: the declaration's `span`, and the blank lines
/// that set it apart from a neighbour it no longer has. Between two
/// neighbours the shorter run goes and the longer stays, so the gap left is
/// one the file already had, never the two added up; at the start or the end
/// of the file there is nothing to set apart, and both go.
///
/// A type's first or last member leaves the run on its one side, since where
/// a type's body opens and closes is not read here.
fn deleted_lines(lines: &[String], span: &LineRange) -> LineRange {
    let blank = |line: &&String| line.trim().is_empty();
    let (before, after) = (
        &lines[..span.start as usize - 1],
        &lines[span.end as usize..],
    );
    let above = before.iter().rev().take_while(blank).count();
    let below = after.iter().take_while(blank).count();
    let (above, below) = if above == before.len() || below == after.len() {
        (above, below)
    } else if above < below {
        (above, 0)
    } else {
        (0, below)
    };
    LineRange {
        start: span.start - above as u32,
        end: span.end + below as u32,
    }
}

/// Cap on inline dangling-reference listings; the full set stays one
/// `find_references` call away and the section says it was truncated.
const DELETE_REFS_DISPLAY_LIMIT: usize = 50;

/// Outcome of the pre-delete reference lookup. A check that ran fills
/// `EditOutput`'s `dangling_references`, every other its exactly-one-of
/// `references_status`, so the presence rule is enforced at the producer's
/// type rather than by convention.
enum ReferenceCheck {
    /// The lookup ran; the section lists span-filtered dangling
    /// references and carries the `indexing` marker when the count is a
    /// lower bound, and `refs_command` lists the same references.
    /// `exports` is where `__all__` entries name the declaration, which the
    /// section holds and `refs_command` does not list. `uncounted` says what
    /// the section's count leaves out, as its hints do, and is empty where
    /// nothing is known to be.
    Checked {
        section: Box<Section<crate::cli::response::LocationOutput>>,
        refs_command: String,
        exports: Vec<String>,
        uncounted: Vec<String>,
    },
    /// The lookup could not run; the status string is the
    /// `references_status` value emitted on `EditOutput`
    /// (`"unsupported"` | `"unavailable"`).
    Unverifiable(&'static str),
    /// The language server reads no position as the declaration — the
    /// grammar answered for it, and no definition the server names at its
    /// position is it — so it was not asked. Emitted as
    /// `references_status: unavailable`.
    Unplaced,
}

/// References at the *name* position (not the declaration start the
/// splice uses — nothing references the `pub` keyword) of the symbol the
/// language server reads as the deleted declaration
/// ([`Addressed::served`]), that live outside the deleted span. Honest per
/// invariant 4: when the language can't answer, return a status instead of
/// implying "none".
///
/// `deleted` is every line the delete takes ([`deleted_lines`]); what it
/// holds beside the declaration is blank, so it holds no reference.
///
/// The section describes the file as the response leaves it. A delete that
/// is applied moves the edited file's references below the span up by the
/// lines it removed, and leaves no declaration at the position `refs` would
/// be asked at, so the rest of a capped list is named by a search for the
/// name, which still finds them. `refs_command`, for a refusal made before
/// anything is written, asks at the declaration.
async fn check_dangling_references(
    app: &App,
    addressed: &Addressed,
    deleted: &LineRange,
    dry_run: bool,
) -> ReferenceCheck {
    use crate::cli::response::LocationOutput;

    let file = addressed.file.as_path();
    use crate::infra::lsp::capabilities::{LspFeature, SupportLevel, get_support_level};

    if get_support_level(Language::from_path(file), LspFeature::FindReferences)
        == SupportLevel::None
    {
        return ReferenceCheck::Unverifiable("unsupported");
    }
    let symbol = match addressed.served(app).await {
        Ok(Some(symbol)) => symbol,
        Ok(None) => return ReferenceCheck::Unplaced,
        Err(e) => {
            tracing::warn!("Definition lookup for delete's reference check failed: {e}");
            return ReferenceCheck::Unverifiable("unavailable");
        }
    };

    let refs = match app
        .lsp
        .find_references(file, symbol.location.line, symbol.location.column)
        .await
    {
        Ok(refs) => refs,
        Err(e) => {
            tracing::warn!("Reference check for delete failed: {e}");
            return ReferenceCheck::Unverifiable("unavailable");
        }
    };

    let removed = match dry_run {
        true => 0,
        false => deleted.end - deleted.start + 1,
    };
    let exports = match Language::from_path(file) {
        Language::Python => {
            let places = std::iter::once(&symbol.location).chain(&refs.data).cloned();
            exports_of(app.lsp.as_ref(), app.root(), places).await
        }
        _ => Ok(Vec::new()),
    };
    let exports: Vec<Location> = match exports {
        Ok(exports) => exports
            .into_iter()
            .map(|(file, entry)| Location::point(file, entry.line, entry.column))
            .collect(),
        Err(e) => {
            tracing::warn!("Export lookup for delete's reference check failed: {e}");
            return ReferenceCheck::Unverifiable("unavailable");
        }
    };
    let dangling: Vec<LocationOutput> = refs
        .data
        .iter()
        .chain(&exports)
        .filter(|r| r.file != file || r.line < deleted.start || r.line > deleted.end)
        .map(|r| {
            let mut reference = LocationOutput::from_location(r, app.output.root());
            if r.file == file && r.line > deleted.end {
                reference.line -= removed;
                reference.end_line = reference.end_line.map(|line| line - removed);
            }
            reference
        })
        .collect();
    let total = dangling.len();
    // A server still indexing returns a *lower bound*, not the truth —
    // the canonical `indexing` marker (captured when the reference query
    // ran, not re-read afterwards) keeps a cold-start zero from reading
    // as "confirmed no references".
    let indexing = refs.indexing;
    let mut section = Section::with_total(
        dangling
            .into_iter()
            .take(DELETE_REFS_DISPLAY_LIMIT)
            .collect(),
        total,
    )
    .with_indexing(indexing);
    if total == 0 {
        section = section.with_hints(Vec::from_iter(
            crate::cli::analysis::member_reach_hint_of(
                app.lsp.as_ref(),
                file,
                &symbol,
                app.output.root(),
            )
            .await,
        ));
    }
    let supertypes = Supertypes::new(app.lsp.as_ref(), app.output.root());
    let above = supertypes.uncounted(file, &symbol, Given::References).await;
    let root = app.output.root();
    let mut uncounted = left_out_hints(&refs.left_out, root);
    uncounted.extend(supertypes.hints(&[above]));
    section.hints.extend(uncounted.iter().cloned());
    let refs_command = format!(
        "symora refs -- {}",
        shell_arg(&format!(
            "{}:{}:{}",
            app.output.relative_path(file),
            symbol.location.line,
            symbol.location.column
        )),
    );
    if total > DELETE_REFS_DISPLAY_LIMIT {
        let (remedy, command) = match dry_run {
            true => ("all of them", refs_command.clone()),
            false => (
                "the rest are among the occurrences of its name",
                text_search(&symbol.name),
            ),
        };
        section = with_cap(
            section.with_next_commands(vec![command.clone()]),
            Cap::Fixed(format!("{remedy}: {command}")),
        );
    }
    ReferenceCheck::Checked {
        section: Box::new(section),
        refs_command,
        exports: exports
            .iter()
            .map(|entry| {
                let file = app.output.relative_path(&entry.file);
                format!("{file}:{}:{}", entry.line, entry.column)
            })
            .collect(),
        uncounted,
    }
}

/// The no-references precondition, fail-closed: the ONLY state that
/// passes is a completed check with zero dangling references and no
/// indexing degradation. A non-answer or a documented lower bound must
/// never read as "confirmed reference-free" (invariant 4) — every other
/// state refuses, naming its exact reason in the message and a working
/// alternative in the hint.
fn ensure_no_dangling_references(symbol_name: &str, check: &ReferenceCheck) -> Result<()> {
    fn refuse(message: String, hint: String) -> anyhow::Error {
        anyhow::Error::new(crate::cli::OutputError::precondition_failed(message).with_hint(hint))
    }

    match check {
        ReferenceCheck::Unverifiable(status) => {
            let message = format!(
                "Delete of '{symbol_name}' refused: the no-references precondition \
                 cannot be verified (references_status: {status})"
            );
            let hint = if *status == "unsupported" {
                format!(
                    "Reference lookup is unsupported for this language; verify call \
                     sites manually (try: {}) and \
                     rerun without --expect-no-references.",
                    text_search(symbol_name)
                )
            } else {
                "The reference lookup failed; retry once, check 'symora doctor', or \
                 verify manually and rerun without --expect-no-references."
                    .to_string()
            };
            anyhow::bail!(refuse(message, hint))
        }
        ReferenceCheck::Unplaced => anyhow::bail!(refuse(
            format!(
                "Delete of '{symbol_name}' refused: the no-references precondition \
                 cannot be verified (references_status: unavailable)"
            ),
            format!(
                "The language server's symbols lack this declaration, and no definition the \
                 server names at its position is it, so its references cannot be asked for; \
                 verify call sites manually (try: {}) and rerun \
                 without --expect-no-references.",
                text_search(symbol_name)
            ),
        )),
        ReferenceCheck::Checked {
            section,
            refs_command,
            exports,
            uncounted,
        } => {
            let count = section.count;
            let message = match (count, section.indexing) {
                (0, None) if uncounted.is_empty() => return Ok(()),
                (0, None) => format!(
                    "Delete of '{symbol_name}' refused: the reference count of 0 leaves uses \
                     out, which does not verify the no-references precondition"
                ),
                (0, Some(degradation)) => format!(
                    "Delete of '{symbol_name}' refused: the reference count of 0 is a \
                     lower bound under degraded indexing (indexing: {}), which does \
                     not verify the no-references precondition",
                    degradation.as_str(),
                ),
                (_, None) => format!(
                    "Delete of '{symbol_name}' refused: {count} dangling references \
                     outside the deleted span violate the no-references precondition"
                ),
                (_, Some(degradation)) => format!(
                    "Delete of '{symbol_name}' refused: at least {count} dangling \
                     references outside the deleted span violate the no-references \
                     precondition (indexing: {} — the count is a lower bound)",
                    degradation.as_str(),
                ),
            };
            let mut hint: Vec<String> = Vec::new();
            if count > 0 {
                hint.push(format!("List them: {refs_command}"));
                if !exports.is_empty() {
                    let entries = name_some(exports);
                    hint.push(format!("It leaves out the entries of `__all__`: {entries}"));
                }
            }
            hint.extend(uncounted.iter().cloned());
            hint.push(match (count, section.indexing) {
                (0, Some(IndexingDegradation::TimedOut)) => format!(
                    "The readiness wait exhausted its budget; retrying may help once the \
                     language server confirms readiness. Otherwise check `{refs_command}` \
                     yourself and rerun without --expect-no-references."
                ),
                (0, Some(IndexingDegradation::Unconfirmed)) => format!(
                    "The language server has not confirmed workspace readiness, and \
                     retrying alone does not establish completeness. Check \
                     `{refs_command}` yourself and rerun without --expect-no-references."
                ),
                (0, _) if uncounted.is_empty() => format!(
                    "Check the occurrences of its name yourself ({}) and rerun without \
                     --expect-no-references.",
                    text_search(symbol_name)
                ),
                (0, _) => {
                    "Check those yourself and rerun without --expect-no-references.".to_string()
                }
                _ => "Fix those call sites and retry, or rerun without --expect-no-references."
                    .to_string(),
            });
            anyhow::bail!(refuse(message, hint.join(". ")))
        }
    }
}

/// Post-edit diagnostics pull, gated on the flag and on the edit having
/// actually hit disk. The tri-state from the service layer is passed
/// through verbatim — an empty list under `unconfirmed` stays labelled
/// as unknown, never implied clean.
async fn pull_diagnostics(
    app: &App,
    file: &Path,
    dry_run: bool,
    with_diagnostics: bool,
) -> Option<crate::cli::response::EditDiagnostics> {
    if !with_diagnostics || dry_run {
        return None;
    }
    Some(diagnostics_for(app, file).await)
}

/// Pull one file's LSP diagnostics into the honest tri-state `EditDiagnostics`.
/// The single place that maps a diagnostics report (or a failed pull) to the
/// `ok`/`unconfirmed`/`unsupported`/`unavailable` status, shared by the
/// edited-file and caller-file verification paths.
async fn diagnostics_for(app: &App, file: &Path) -> crate::cli::response::EditDiagnostics {
    use crate::cli::response::{DiagnosticOutput, EditDiagnostics};
    use crate::models::diagnostic::DiagnosticsStatus;

    match app.lsp.diagnostics(file).await {
        Ok(report) => EditDiagnostics {
            status: match report.status {
                DiagnosticsStatus::Ok => "ok",
                DiagnosticsStatus::Unconfirmed => "unconfirmed",
                DiagnosticsStatus::Unsupported => "unsupported",
            },
            count: Some(report.items.len()),
            items: report
                .items
                .iter()
                .map(|d| DiagnosticOutput::of(d, app.output.root()))
                .collect(),
        },
        Err(e) => {
            tracing::warn!("Diagnostics pull failed for {}: {e}", file.display());
            EditDiagnostics {
                status: "unavailable",
                count: None,
                items: Vec::new(),
            }
        }
    }
}

/// The most caller files `--verify-callers` will pull diagnostics for. Bounds
/// the LSP fan-out; the overflow is disclosed via the `Section`'s truncation.
const VERIFY_CALLERS_FILE_LIMIT: usize = 10;

/// The one-hop caller files of `symbol`, resolved before the edit lands.
struct CallerFiles {
    files: Vec<PathBuf>,
    total: usize,
    indexing: Option<IndexingDegradation>,
    /// What keeps files out of `files`.
    left_out: Vec<String>,
    status: Option<&'static str>,
}

/// Resolve the distinct files that reference the addressed declaration,
/// EXCLUDING the edited file — its same-file callers are covered by the edit's
/// own edited-file diagnostics (which verify-callers forces on), so listing it
/// here too would double-diagnose it. Capped and deterministic. `status` is set
/// only when the reference lookup could not run — never paired with files —
/// which includes a declaration the language server reads at no position
/// ([`Addressed::served`]).
async fn collect_caller_files(app: &App, addressed: &Addressed) -> CallerFiles {
    use crate::infra::lsp::capabilities::{LspFeature, SupportLevel, get_support_level};

    let file = addressed.file.as_path();
    let empty = |status| CallerFiles {
        files: Vec::new(),
        total: 0,
        indexing: None,
        left_out: Vec::new(),
        status: Some(status),
    };
    if get_support_level(Language::from_path(file), LspFeature::FindReferences)
        == SupportLevel::None
    {
        return empty("unsupported");
    }
    let symbol = match addressed.served(app).await {
        Ok(Some(symbol)) => symbol,
        Ok(None) => return empty("unavailable"),
        Err(e) => {
            tracing::warn!("verify-callers definition lookup failed: {e}");
            return empty("unavailable");
        }
    };
    let refs = match app
        .lsp
        .find_references(file, symbol.location.line, symbol.location.column)
        .await
    {
        Ok(refs) => refs,
        Err(e) => {
            tracing::warn!("verify-callers reference lookup failed: {e}");
            return empty("unavailable");
        }
    };
    let indexing = refs.indexing;
    let left_out = left_out_hints(&refs.left_out, app.root());
    // Compare candidates by canonical form: the edited file's path is canonical,
    // but a server-returned reference URI may be spelled differently (symlinked
    // root, case-folded FS), and an exact-string compare would then list the
    // edited file as its own caller. Dedup on the same canonical key.
    let canonical_edited = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    let mut seen = std::collections::HashSet::new();
    let mut files: Vec<PathBuf> = refs
        .data
        .iter()
        .map(|r| r.file.clone())
        .filter(|f| {
            let canon = f.canonicalize().unwrap_or_else(|_| f.clone());
            canon != canonical_edited && seen.insert(canon)
        })
        .collect();
    files.sort();
    let total = files.len();
    files.truncate(VERIFY_CALLERS_FILE_LIMIT);
    CallerFiles {
        files,
        total,
        indexing,
        left_out,
        status: None,
    }
}

/// Pull each caller file's diagnostics concurrently and assemble the honest
/// `CallerVerification`. Wall-clock is bounded by one diagnostics-wait budget
/// (the pulls run in parallel) and the file cap.
async fn verify_caller_files(
    app: &App,
    callers: CallerFiles,
) -> crate::cli::response::CallerVerification {
    use crate::cli::response::{CallerFileDiagnostics, CallerVerification};

    let items = futures::future::join_all(callers.files.iter().map(|f| async move {
        CallerFileDiagnostics {
            file: app.output.relative_path(f),
            diagnostics: diagnostics_for(app, f).await,
        }
    }))
    .await;

    // The files past the cap are not named: they are among the files the
    // edited declaration's references name, which its position before the
    // edit may no longer address.
    let rest = Cap::Fixed(
        "the rest are among the files the edited declaration's references name; run \
         diagnostics on each"
            .to_string(),
    );
    CallerVerification {
        callers: with_cap(
            Section::with_total(items, callers.total)
                .with_hints(callers.left_out)
                .with_indexing(callers.indexing),
            rest,
        ),
        status: callers.status,
    }
}

async fn finish(app: &App, file: &Path, dry_run: bool) {
    if !dry_run {
        app.lsp.note_files_edited(&[file.to_path_buf()]).await;
    }
}

/// A computed or asserted edit range no longer matches the on-disk file —
/// the analysis (LSP range or AST match) ran against a different revision
/// than the bytes on disk. Surfaced as
/// `ErrorCode::Conflict` so an agent branches on it to re-read and retry
/// instead of treating a recoverable staleness as an internal failure.
fn stale_revision(message: String) -> anyhow::Error {
    anyhow::Error::new(crate::cli::OutputError::conflict(message))
}

#[cfg(test)]
mod test_support {
    use std::path::PathBuf;

    use crate::models::symbol::{Location, Symbol, SymbolKind};

    pub(super) fn lines(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    pub(super) fn sample_symbol(start: u32, end: u32) -> Symbol {
        Symbol::new(
            "process".to_string(),
            SymbolKind::Function,
            Location::full(PathBuf::from("/tmp/foo.rs"), start, 1, start, 1, end, 1),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{lines, sample_symbol};
    use super::*;
    use crate::models::symbol::{Location, SymbolKind};

    /// A delete leaves the longer of the two gaps around the declaration, and
    /// none where the file begins or ends.
    #[test]
    fn a_delete_takes_the_blank_lines_its_neighbours_no_longer_need() {
        let taken = |text: &[&str], start, end| {
            let range = deleted_lines(&lines(text), &LineRange { start, end });
            (range.start, range.end)
        };
        let gaps = ["a", "", "", "x", "", "", "b"];
        assert_eq!(taken(&gaps, 4, 4), (4, 6), "equal gaps");
        assert_eq!(taken(&["a", "", "x", "", "", "b"], 3, 3), (2, 3));
        assert_eq!(taken(&["a", "", "", "x", "\t", "b"], 4, 4), (4, 5));
        assert_eq!(taken(&["a", "x", "", "b"], 2, 2), (2, 2), "one gap stays");
        assert_eq!(taken(&["a", "x", "b"], 2, 2), (2, 2));
        assert_eq!(taken(&["", "x", "", "", "b"], 2, 2), (1, 4), "file start");
        assert_eq!(taken(&["a", "", "", "x", ""], 4, 4), (2, 5), "file end");
        assert_eq!(taken(&["", "x", "y", ""], 2, 3), (1, 4), "whole file");
    }

    /// The only state that satisfies the no-references precondition: the
    /// check ran, found zero dangling references, with no degradation, and
    /// knows of no use that zero leaves out.
    #[test]
    fn no_references_guard_passes_on_verified_zero() {
        let check = |uncounted| ReferenceCheck::Checked {
            section: Box::new(Section::new(vec![])),
            refs_command: "symora refs src/foo.rs:2:1".into(),
            exports: Vec::new(),
            uncounted,
        };
        assert!(ensure_no_dangling_references("process", &check(Vec::new())).is_ok());
        let through = vec!["Uses through `Saver/save`: symora refs -- 'a.rs:2:8'".to_string()];
        let refused: crate::cli::OutputError =
            ensure_no_dangling_references("process", &check(through.clone()))
                .unwrap_err()
                .into();
        assert!(matches!(
            refused.code,
            crate::cli::ErrorCode::PreconditionFailed
        ));
        assert!(refused.hint.unwrap().contains(&through[0]));
    }

    /// Dangling references refuse with the pre-cap total in the message, and
    /// in the hint the ready-to-run refs command with what its answer leaves
    /// out, which is to be fixed too.
    #[test]
    fn no_references_guard_refuses_dangling_references() {
        use crate::cli::{ErrorCode, OutputError};
        let left_out = "1 file(s) spell the name: src/bar.rs";
        let check = ReferenceCheck::Checked {
            section: Box::new(Section::with_total(Vec::new(), 2)),
            refs_command: "symora refs src/foo.rs:2:1".into(),
            exports: Vec::new(),
            uncounted: vec![left_out.to_string()],
        };
        let err = ensure_no_dangling_references("process", &check).unwrap_err();
        let out: OutputError = err.into();
        assert!(matches!(out.code, ErrorCode::PreconditionFailed));
        assert!(out.message.contains("2 dangling references"));
        assert!(out.message.contains("outside the deleted span"));
        let hint = out.hint.unwrap();
        assert!(hint.contains("symora refs src/foo.rs:2:1"), "{hint}");
        assert!(hint.contains(left_out), "{hint}");
    }

    /// An unsupported reference lookup fails closed, disclosing the
    /// status verbatim and routing to the manual alternative.
    #[test]
    fn no_references_guard_refuses_unsupported_status() {
        use crate::cli::{ErrorCode, OutputError};
        let check = ReferenceCheck::Unverifiable("unsupported");
        let err = ensure_no_dangling_references("process", &check).unwrap_err();
        let out: OutputError = err.into();
        assert!(matches!(out.code, ErrorCode::PreconditionFailed));
        assert!(out.message.contains("references_status: unsupported"));
        assert!(out.hint.unwrap().contains(&text_search("process")));
    }

    /// A failed lookup also fails closed — "could not check" never reads
    /// as "no references".
    #[test]
    fn no_references_guard_refuses_unavailable_status() {
        use crate::cli::{ErrorCode, OutputError};
        let check = ReferenceCheck::Unverifiable("unavailable");
        let err = ensure_no_dangling_references("process", &check).unwrap_err();
        let out: OutputError = err.into();
        assert!(matches!(out.code, ErrorCode::PreconditionFailed));
        assert!(out.message.contains("references_status: unavailable"));
        assert!(out.hint.unwrap().contains("doctor"));
    }

    /// A declaration the language server reads at no position was asked
    /// nothing, which fails closed too, and retrying would ask nothing again.
    #[test]
    fn no_references_guard_refuses_an_unplaced_declaration() {
        use crate::cli::{ErrorCode, OutputError};
        let err = ensure_no_dangling_references("process", &ReferenceCheck::Unplaced).unwrap_err();
        let out: OutputError = err.into();
        assert!(matches!(out.code, ErrorCode::PreconditionFailed));
        assert!(out.message.contains("references_status: unavailable"));
        let hint = out.hint.unwrap();
        assert!(hint.contains(&text_search("process")), "{hint}");
        assert!(!hint.contains("retry"), "{hint}");
    }

    /// A zero computed under degraded indexing is a lower bound, not a
    /// verified zero — it refuses, naming the degradation.
    #[test]
    fn no_references_guard_refuses_degraded_zero_as_unverified() {
        use crate::cli::{ErrorCode, OutputError};
        use crate::models::lsp::IndexingDegradation;
        let check = ReferenceCheck::Checked {
            section: Box::new(
                Section::new(vec![]).with_indexing(Some(IndexingDegradation::TimedOut)),
            ),
            refs_command: "symora refs src/foo.rs:2:1".into(),
            exports: Vec::new(),
            uncounted: Vec::new(),
        };
        let err = ensure_no_dangling_references("process", &check).unwrap_err();
        let out: OutputError = err.into();
        assert!(matches!(out.code, ErrorCode::PreconditionFailed));
        assert!(out.message.contains("lower bound"));
        assert!(out.message.contains("timed_out"));
        assert!(out.hint.unwrap().contains("retrying may help"));

        let check = ReferenceCheck::Checked {
            section: Box::new(
                Section::new(vec![]).with_indexing(Some(IndexingDegradation::Unconfirmed)),
            ),
            refs_command: "symora refs src/foo.rs:2:1".into(),
            exports: Vec::new(),
            uncounted: Vec::new(),
        };
        let out: OutputError = ensure_no_dangling_references("process", &check)
            .unwrap_err()
            .into();
        let hint = out.hint.unwrap();
        assert!(hint.contains("retrying alone does not"), "{hint}");
        assert!(hint.contains("symora refs src/foo.rs:2:1"), "{hint}");
    }

    /// A non-zero count under degradation is stated as "at least" so the
    /// agent never treats it as exhaustive when fixing call sites.
    #[test]
    fn no_references_guard_marks_degraded_count_as_lower_bound() {
        use crate::cli::{ErrorCode, OutputError};
        use crate::models::lsp::IndexingDegradation;
        let check = ReferenceCheck::Checked {
            section: Box::new(
                Section::with_total(Vec::new(), 3)
                    .with_indexing(Some(IndexingDegradation::TimedOut)),
            ),
            refs_command: "symora refs src/foo.rs:2:1".into(),
            exports: Vec::new(),
            uncounted: Vec::new(),
        };
        let err = ensure_no_dangling_references("process", &check).unwrap_err();
        let out: OutputError = err.into();
        assert!(matches!(out.code, ErrorCode::PreconditionFailed));
        assert!(out.message.contains("at least 3"));
    }

    /// A symbol sharing its first or last line with other code must be
    /// refused by whole-line operations — silently removing a neighbour
    /// is the plausible-but-wrong failure invariant 4 forbids.
    #[test]
    fn line_ownership_guard_refuses_shared_lines() {
        // `fn main() { .. } fn helper() { .. }` on one line: helper's
        // declaration starts at char column 25.
        let content = lines(&[r#"fn main() { helper(); } fn helper() { x(); }"#]);
        let shared = Symbol::new(
            "helper".to_string(),
            SymbolKind::Function,
            Location::full(PathBuf::from("/tmp/a.rs"), 1, 28, 1, 25, 1, 46),
        );
        let span = LineRange { start: 1, end: 1 };
        let err = ensure_exclusive_line_ownership(&content, &shared, &span, &[]).unwrap_err();
        assert!(err.to_string().contains("shares its first line"));

        // Sole occupant of its lines passes (ends at exclusive column 24,
        // one past the 23-char line).
        let solo = lines(&["fn process() { body() }"]);
        let alone = Symbol::new(
            "process".to_string(),
            SymbolKind::Function,
            Location::full(PathBuf::from("/tmp/a.rs"), 1, 4, 1, 1, 1, 24),
        );
        assert!(ensure_exclusive_line_ownership(&solo, &alone, &span, &[]).is_ok());
    }

    #[test]
    fn line_ownership_guard_refuses_trailing_neighbour() {
        let content = lines(&["fn a() {", "} fn b() {}"]);
        let sym = Symbol::new(
            "a".to_string(),
            SymbolKind::Function,
            // ends at exclusive char column 2 on line 2; `fn b() {}` follows
            Location::full(PathBuf::from("/tmp/a.rs"), 1, 4, 1, 1, 2, 2),
        );
        let span = LineRange { start: 1, end: 2 };
        let err = ensure_exclusive_line_ownership(&content, &sym, &span, &[]).unwrap_err();
        assert!(err.to_string().contains("shares its last line"));
    }

    #[test]
    fn destructive_edit_refuses_a_stale_anchor() {
        let sym = sample_symbol(2, 4); // named "process", name on line 2
        // The name line still hosts the symbol — the edit is allowed.
        let fresh = vec![
            "// header".to_string(),
            "fn process() {".to_string(),
            "    work();".to_string(),
            "}".to_string(),
        ];
        assert!(ensure_anchor_not_stale(&sym, &fresh).is_ok());

        // The file shifted since resolution: line 2 now declares a different
        // symbol. A delete/replace there would be unrecoverable, so refuse.
        let stale = vec![
            "// header".to_string(),
            "fn unrelated() {".to_string(),
            "    work();".to_string(),
            "}".to_string(),
        ];
        let err = ensure_anchor_not_stale(&sym, &stale).unwrap_err();
        assert!(err.to_string().contains("no longer on line 2"));

        // The name must match as a WHOLE identifier, not a substring: a stale
        // `process` reappearing only inside `preprocess` / `process_status` is
        // still the wrong symbol and must be refused, never approved.
        for trap in ["fn preprocess() {", "    let process_status = 0;"] {
            let shifted = vec!["// header".to_string(), trap.to_string(), "}".to_string()];
            assert!(
                ensure_anchor_not_stale(&sym, &shifted).is_err(),
                "substring-only match must not pass the guard: {trap}"
            );
        }
    }

    #[test]
    fn anchor_check_uses_the_name_line_not_the_declaration_range_start() {
        // A doc-commented / attributed symbol: its declaration RANGE starts on
        // the leading `///`/`#[…]` lines, but the identifier lives on a later
        // NAME line. The guard must check the name line — anchoring on the
        // range start would never find the name there and would falsely refuse
        // a destructive edit on every documented symbol (the regression this
        // pins). location.line = 3 (the `fn` line); range start = 1 (the doc).
        let sym = Symbol::new(
            "process".to_string(),
            SymbolKind::Function,
            Location::full(PathBuf::from("/tmp/foo.rs"), 3, 4, 1, 1, 5, 1),
        );
        let lines = vec![
            "/// Does the thing.".to_string(),
            "#[inline]".to_string(),
            "fn process() {".to_string(),
            "    work();".to_string(),
            "}".to_string(),
        ];
        assert!(
            ensure_anchor_not_stale(&sym, &lines).is_ok(),
            "a documented symbol whose name is on its name line must not be refused"
        );
    }

    #[test]
    fn anchor_check_skips_names_without_a_textual_anchor() {
        // An anonymous / non-identifier name has no name to find in the source,
        // so the guard must never produce a false refusal for it.
        let sym = Symbol::new(
            "<closure>".to_string(),
            SymbolKind::Function,
            Location::full(PathBuf::from("/tmp/foo.rs"), 1, 1, 1, 1, 1, 1),
        );
        assert!(ensure_anchor_not_stale(&sym, &["let f = || {};".to_string()]).is_ok());
    }
}
