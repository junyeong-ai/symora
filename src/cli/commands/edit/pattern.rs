//! AST pattern edits: one replacement per tree-sitter match.

use anyhow::Result;

use crate::app::App;
use crate::cli::OutputError;
use crate::cli::response::disclosure::name_some;
use crate::cli::response::{EditOutput, LineRange, Section, SyntaxErrorOutput};
use crate::infra::ast::grammar;
use crate::infra::ast::pattern::{PatternError, PatternMatch, matches_of};
use crate::infra::file_filter::has_extension;
use crate::models::lsp::{Position, Range as LspRange, TextEdit};
use crate::models::symbol::Language;

use super::splice::{FileDocument, syntax_error_made};
use super::target::resolve_file_path;
use super::workspace_edit::{apply_resolved_edits, resolve_text_edits, text_edit_hunks};
use super::write::write_file;
use super::{EditPreview, finish};

/// AST pattern edit: a list operation, one `EditOutput` per affected
/// match, wrapped in the shared `Section` list shape.
pub(super) async fn pattern_edit(
    app: &App,
    file: &str,
    pattern: &str,
    lang: &str,
    text: &str,
    index: Option<&str>,
    guard: &EditPreview,
) -> Result<()> {
    let dry_run = guard.dry_run;
    let language = lang.parse::<Language>().map_err(|_| {
        OutputError::invalid(format!("Unknown language: {lang}")).with_hint(readable_languages())
    })?;

    let abs_path = resolve_file_path(app, file)?;
    let doc = FileDocument::load(&abs_path, dry_run)?;
    // Another language's grammar still parses the file, into errors a pattern
    // finds nothing in, which would read as "no matches".
    let named = Language::from_path(&abs_path);
    if named != Language::Unknown && !has_extension(&abs_path, language.extensions()) {
        let error = OutputError::invalid(format!(
            "{file} is {} by its extension, not {}",
            named.lsp_id(),
            language.lsp_id()
        ));
        anyhow::bail!(match grammar(named) {
            Some(_) => error.with_hint(format!("Pass `--lang {}`", named.lsp_id())),
            None => error.with_hint(
                "Symora has no grammar for this file; edit it with your own editing tool",
            ),
        });
    }
    let matches = matches_of(pattern, &doc.content, language).map_err(|error| match error {
        PatternError::NoGrammar => {
            OutputError::unsupported(format!("No grammar for {}", language.lsp_id()))
                .with_hint(readable_languages())
        }
        PatternError::Invalid(said) => OutputError::invalid(said),
    })?;

    let replace_all = index.is_some_and(|index| index.eq_ignore_ascii_case("all"));
    let target_index: Option<usize> = match index {
        _ if replace_all => None,
        Some(index) => Some(index.parse().map_err(|_| {
            OutputError::invalid(format!(
                "Invalid index '{index}': must be a number or 'all'"
            ))
        })?),
        None if matches.len() > 1 => {
            let lines: Vec<String> = (matches.iter().enumerate())
                .map(|(index, found)| format!("{index} at line {}", found.start_line))
                .collect();
            anyhow::bail!(
                OutputError::invalid(format!(
                    "The pattern matches {} places in {file}: {}",
                    matches.len(),
                    name_some(&lines)
                ))
                .with_hint("Pass `--index N` for one of them, `--index all` for every one")
            );
        }
        None => Some(0),
    };
    if let Some(idx) = target_index
        && !matches.is_empty()
        && idx >= matches.len()
    {
        anyhow::bail!(OutputError::invalid(format!(
            "Index {} out of range. Found {} matches.",
            idx,
            matches.len()
        )));
    }

    let selected: Vec<_> = matches
        .iter()
        .enumerate()
        .filter(|(i, _)| replace_all || target_index == Some(*i))
        .collect();
    if let Some((outer, inner)) = overlapping(&selected) {
        anyhow::bail!(
            OutputError::invalid(format!(
                "Matches {outer} and {inner} overlap; one replacement cannot be applied inside another"
            ))
            .with_hint("Select one of them with `--index N`, or narrow the pattern")
        );
    }

    if selected.is_empty() {
        guard.check(app.root(), "pattern", std::iter::empty())?;
        let section: Section<EditOutput> =
            Section::new(vec![]).with_hints(vec![format!("No matches for pattern in {file}")]);
        app.output.print_success(section);
        return Ok(());
    }

    let replacement = text.replace("\r\n", "\n").replace('\n', doc.eol);
    let edits: Vec<_> = selected
        .iter()
        .map(|(_, m)| TextEdit {
            range: LspRange::new(
                Position::new(m.start_line - 1, m.start_column - 1),
                Position::new(m.end_line - 1, m.end_column - 1),
            ),
            new_text: replacement.clone(),
        })
        .collect();
    let resolved = resolve_text_edits(&doc.content, &edits)?;
    let new_content = apply_resolved_edits(&doc.content, &resolved);
    let preview_id = guard.check(
        app.root(),
        "pattern",
        [(
            abs_path.as_path(),
            doc.content.as_str(),
            new_content.as_str(),
        )],
    )?;

    let mut outputs = Vec::with_capacity(resolved.len());
    for edit in &resolved {
        let (_, m) = selected[edit.order];
        outputs.push(EditOutput {
            operation: "pattern",
            file: app.output.relative_path(&abs_path),
            target_symbol: None,
            target_kind: None,
            lines: LineRange {
                start: m.start_line,
                end: m.end_line,
            },
            bytes_changed: edit.text.len() as i64 - (edit.end - edit.start) as i64,
            dry_run,
            preview: dry_run.then(|| text_edit_hunks(&doc.content, std::slice::from_ref(edit))),
            preview_id: None,
            syntax_error: None,
            dangling_references: None,
            references_status: None,
            diagnostics: None,
            caller_verification: None,
        });
    }

    if !dry_run {
        write_file(&abs_path, &new_content, &doc.content)?;
    }

    let mut section = Section::with_total(outputs, matches.len());
    if replace_all || matches.len() > 1 {
        section = section.with_hints(vec![format!(
            "{} of {} matches {}",
            selected.len(),
            matches.len(),
            if dry_run {
                "would be replaced"
            } else {
                "replaced"
            },
        )]);
    }
    #[derive(serde::Serialize)]
    struct PatternOutput {
        #[serde(skip_serializing_if = "Option::is_none")]
        preview_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        syntax_error: Option<SyntaxErrorOutput>,
        #[serde(flatten)]
        section: Section<EditOutput>,
    }
    app.output.print_success(PatternOutput {
        preview_id,
        syntax_error: syntax_error_made(app, &abs_path, &doc.content, &new_content, dry_run),
        section,
    });
    finish(app, &abs_path, dry_run).await;
    Ok(())
}

/// The languages a pattern can be matched in.
fn readable_languages() -> String {
    let readable: Vec<&str> = Language::all()
        .into_iter()
        .filter(|language| grammar(*language).is_some())
        .map(|language| language.lsp_id())
        .collect();
    format!("Supported languages: {}", readable.join(", "))
}

/// The indices of two selected matches whose ranges overlap. A query matches a
/// node and the nodes inside it alike (`f(f(1))` holds two calls), and both
/// cannot be replaced.
fn overlapping(selected: &[(usize, &PatternMatch)]) -> Option<(usize, usize)> {
    let start = |m: &PatternMatch| (m.start_line, m.start_column);
    let end = |m: &PatternMatch| (m.end_line, m.end_column);
    let mut ordered = selected.to_vec();
    ordered.sort_by_key(|(_, m)| (start(m), end(m)));
    let mut reach: Option<(usize, (u32, u32))> = None;
    for (index, m) in ordered {
        if let Some((held, until)) = reach
            && start(m) < until
        {
            return Some((held.min(index), held.max(index)));
        }
        if reach.is_none_or(|(_, until)| end(m) > until) {
            reach = Some((index, end(m)));
        }
    }
    None
}
