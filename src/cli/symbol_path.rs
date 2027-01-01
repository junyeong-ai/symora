//! The one declaration a `--symbol` path names in a file.

use std::path::Path;

use anyhow::Result;

use crate::app::App;
use crate::cli::utils::shell_arg;
use crate::cli::{FileSymbols, OutputError, declared_source};
use crate::models::lsp::FindSymbolsOptions;
use crate::models::symbol::Symbol;

/// The declaration `pattern` names in `file`, and those it was found among. It
/// is read through the same `matches_path` every `--symbol` is: a bare name, a
/// `/`-anchored path, a `*` wildcard, or a leading `/` for the whole path.
pub async fn declared_by_path(
    app: &App,
    file: &Path,
    pattern: &str,
) -> Result<(Symbol, FileSymbols)> {
    let declared = declared_source(
        app,
        file,
        FindSymbolsOptions::default().with_depth(10),
        |symbols| !Symbol::filter_by_path(symbols, pattern).is_empty(),
    )
    .await?;
    let symbol = only_match(&declared.symbols, pattern, &app.output.relative_path(file))?;
    Ok((symbol, declared))
}

/// The one symbol `pattern` matches. Several are refused with their positions:
/// answering for one of them, or editing it, would be plausible and wrong.
fn only_match(symbols: &[Symbol], pattern: &str, file: &str) -> Result<Symbol, OutputError> {
    match Symbol::filter_by_path(symbols, pattern).as_slice() {
        [] => Err(
            OutputError::not_found(format!("Symbol not found: {pattern} in {file}")).with_hint(
                format!(
                    "List symbol paths with `symora symbols -- {}`",
                    shell_arg(file)
                ),
            ),
        ),
        [only] => Ok((*only).clone()),
        many => Err(ambiguous(pattern, many, file)),
    }
}

/// Candidates rendered inline before `+N more` takes over: the message carries
/// the true total, and the full set stays one `symora symbols <file>` away.
const AMBIGUOUS_CANDIDATE_DISPLAY_LIMIT: usize = 5;

fn ambiguous(pattern: &str, candidates: &[&Symbol], file: &str) -> OutputError {
    let mut listing = candidates
        .iter()
        .take(AMBIGUOUS_CANDIDATE_DISPLAY_LIMIT)
        .map(|s| {
            format!(
                "{} ({}) at {file}:{}:{}",
                s.path(),
                s.kind,
                s.location.line,
                s.location.column
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    if candidates.len() > AMBIGUOUS_CANDIDATE_DISPLAY_LIMIT {
        listing.push_str(&format!(
            ", +{} more",
            candidates.len() - AMBIGUOUS_CANDIDATE_DISPLAY_LIMIT
        ));
    }
    OutputError::invalid(format!(
        "Symbol path '{pattern}' matches {} symbols in {file}",
        candidates.len()
    ))
    .with_hint(format!(
        "Candidates: {listing}. Target one by its location instead."
    ))
}

pub fn conflicting_addressing(target: &str) -> OutputError {
    OutputError::invalid(format!(
        "Target '{target}' is a location and --symbol was also given; pass exactly one"
    ))
    .with_hint("Use file:line[:col] alone, or a plain file path with --symbol")
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::cli::ErrorCode;
    use crate::models::symbol::{Location, SymbolKind};

    #[test]
    fn a_pattern_that_names_no_one_declaration_is_refused_with_what_it_may_mean() {
        let at = |line| Location::point(PathBuf::from("a.rs"), line, 8);
        let holder = |index: u32| {
            let member = Symbol::new("area".to_string(), SymbolKind::Method, at(index * 10 + 1));
            Symbol::new(format!("S{index}"), SymbolKind::Struct, at(index * 10))
                .with_children(vec![member])
        };
        let mut symbols: Vec<Symbol> = (1..=7).map(holder).collect();
        Symbol::compute_paths_for_all(&mut symbols);

        let found = only_match(&symbols, "S2/area", "a.rs").unwrap();
        assert_eq!(found.location.line, 21);

        let several = only_match(&symbols, "area", "a.rs").unwrap_err();
        assert_eq!(several.code, ErrorCode::InvalidArgument);
        assert!(several.message.contains("matches 7 symbols"));
        let hint = several.hint.unwrap();
        assert!(
            hint.contains("S5/area (method) at a.rs:51:8, +2 more"),
            "{hint}"
        );
        assert!(!hint.contains("a.rs:61:8"), "{hint}");

        let none = only_match(&symbols, "volume", "a.rs").unwrap_err();
        assert_eq!(none.code, ErrorCode::NotFound);
        assert!(none.hint.unwrap().contains("symora symbols -- 'a.rs'"));
    }
}
