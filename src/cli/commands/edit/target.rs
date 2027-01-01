//! What an edit addresses: the project file, and the declaration a symbol
//! path or a position names in it.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::app::App;
use crate::cli::ParsedLocation;
use crate::cli::response::LineRange;
use crate::cli::symbol_path::{conflicting_addressing, declared_by_path};
use crate::cli::utils::{declared_with, shell_arg};
use crate::cli::{FileSymbols, declared_at, declared_at_line};
use crate::error::LspError;
use crate::models::lsp::FindSymbolsOptions;
use crate::models::symbol::Symbol;

use super::stale_revision;

/// Resolve file path from target string, handling relative paths.
/// Canonicalizes the result and validates it is within the project root.
pub(crate) fn resolve_file_path(app: &App, target: impl AsRef<Path>) -> Result<PathBuf> {
    let path = target.as_ref();
    // Looked up before canonicalizing, whose failure on a missing path is an
    // opaque io error that reads as an internal fault, when it is really a
    // `not_found` the caller can act on.
    let resolved = crate::cli::resolve_project_file(path, app.root())?;
    let canonical = resolved
        .canonicalize()
        .with_context(|| format!("Cannot resolve path: {}", resolved.display()))?;
    let root = app
        .root()
        .canonicalize()
        .unwrap_or_else(|_| app.root().to_path_buf());
    if !canonical.starts_with(&root) {
        anyhow::bail!(crate::cli::CliInputError::PathOutsideProject(canonical));
    }
    Ok(canonical)
}

/// Find the symbol an edit target addresses, through the shared
/// resolution functions every surface uses (`cli::utils::symbol_nav`).
/// With a column, resolution is position-precise — the position must be on
/// a symbol's declaration, never merely inside one; without a column, the
/// line's own declaration is preferred over the enclosing block
/// (`line_addressed_symbol`). Ambiguity and misses become structured
/// errors the agent can act on — guessing would edit a sibling or an
/// enclosing block the caller didn't address.
async fn find_symbol_at_location(
    app: &App,
    file: PathBuf,
    line: u32,
    column: Option<u32>,
) -> Result<Addressed> {
    use crate::cli::utils::{SymbolResolution, column_addressed_symbol, line_addressed_symbol};
    let expected_hash = crate::infra::hash_content(&fs::read_to_string(&file)?);

    let declared = match column {
        Some(col) => declared_at(app, &file, FindSymbolsOptions::default(), line, col).await?,
        None => declared_at_line(app, &file, FindSymbolsOptions::default(), line).await?,
    };

    let resolution = match column {
        Some(col) => column_addressed_symbol(&declared.symbols, line, col),
        None => line_addressed_symbol(&declared.symbols, line),
    };

    let file_display = app.output.relative_path(&file);
    match resolution {
        SymbolResolution::Match(symbol) => {
            let symbol = symbol.clone();
            Ok(Addressed::among(file, symbol, declared, expected_hash))
        }
        SymbolResolution::NotFound => Err(anyhow::Error::new(match column {
            Some(col) => crate::cli::OutputError::not_found(format!(
                "Column {col} of line {line} in {file_display} is not on a symbol's declaration"
            ))
            .with_hint(format!(
                "Pass the name column of the symbol to edit — `symora symbols -- {}` \
                 lists them; a column-less {file_display}:{line} addresses the symbol declared \
                 on that line, or the one enclosing it",
                shell_arg(&file_display)
            )),
            None => crate::cli::OutputError::not_found(format!(
                "No symbol found at line {line} in {file_display}"
            ))
            .with_hint(format!(
                "List symbol paths with `symora symbols -- {}`",
                shell_arg(&file_display)
            )),
        })),
        SymbolResolution::Ambiguous(declared) => {
            let names: Vec<&str> = declared.iter().map(|s| s.name.as_str()).collect();
            Err(anyhow::Error::new(
                crate::cli::OutputError::invalid(format!(
                    "Line {line} declares multiple symbols ({})",
                    names.join(", "),
                ))
                .with_hint("Pass the exact column of the symbol to edit (file:line:col)"),
            ))
        }
    }
}

/// The symbol an edit addresses, the names its declaration declares with it
/// ([`declared_with`]), which a whole-line edit of it would remove, and the
/// declarations it was found among.
pub(super) struct Addressed {
    pub(super) expected_hash: u64,
    pub(super) file: PathBuf,
    pub(super) symbol: Symbol,
    pub(super) declared_with: Vec<String>,
    declared: FileSymbols,
}

impl Addressed {
    fn among(file: PathBuf, symbol: Symbol, declared: FileSymbols, expected_hash: u64) -> Self {
        let declared_with = declared_with(&declared.symbols, &symbol)
            .into_iter()
            .map(|other| other.name.clone())
            .collect();
        Self {
            expected_hash,
            file,
            symbol,
            declared_with,
            declared,
        }
    }

    /// The symbol the language server reads as the addressed declaration,
    /// which its references are asked at ([`FileSymbols::served_as`]).
    pub(super) async fn served(&self, app: &App) -> Result<Option<Symbol>, LspError> {
        self.declared
            .served_as(app.lsp.as_ref(), &self.file, &self.symbol)
            .await
    }
}

/// Resolve full symbol from target. Auto-detects location format
/// (`file:line[:col]`) vs file path (requires --symbol); passing both
/// addressing modes at once is refused rather than silently picking one.
pub(super) async fn resolve_symbol(
    app: &App,
    target: &str,
    symbol_path: Option<String>,
) -> Result<Addressed> {
    // Location mode: find symbol at position. An omitted column is its
    // own addressing mode (line-declared symbol first), not column 1.
    if ParsedLocation::is_location_format(target) {
        if symbol_path.is_some() {
            anyhow::bail!(conflicting_addressing(target));
        }
        let loc = ParsedLocation::parse(target)?.resolve(Some(app.root()))?;
        let column = loc.column_explicit.then_some(loc.column);
        return find_symbol_at_location(app, loc.file, loc.line, column).await;
    }

    // Symbol mode: --symbol is required
    let pattern = symbol_path.ok_or_else(|| {
        anyhow::Error::new(
            crate::cli::OutputError::invalid("--symbol is required when target is a file path")
                .with_hint(
                    "Pass file:line[:col] for position addressing, or a file path plus --symbol",
                ),
        )
    })?;

    let file = resolve_file_path(app, target)?;
    let expected_hash = crate::infra::hash_content(&fs::read_to_string(&file)?);
    let (symbol, declared) = declared_by_path(app, &file, &pattern).await?;
    Ok(Addressed::among(file, symbol, declared, expected_hash))
}

/// The symbol's full declaration span (1-indexed, inclusive), with the
/// stale-range guard: an LSP range past EOF means the server analyzed an
/// older revision, and splicing by it would corrupt the file.
pub(super) fn symbol_line_span(symbol: &Symbol, total_lines: usize) -> Result<LineRange> {
    let (start, _) = symbol.location.effective_start();
    let start = start.max(1);
    let end = symbol
        .location
        .end_line
        .unwrap_or(symbol.location.line)
        .max(start);
    // `> total_lines`, not `total_lines.max(1)`: an emptied file has 0 lines, so
    // a stale line-1 anchor (end == 1 > 0) must fail closed here rather than
    // reach the splice and surface as a misleading out-of-range error. A symbol
    // can never legitimately resolve into a 0-line file.
    if (end as usize) > total_lines {
        anyhow::bail!(stale_revision(format!(
            "Symbol end line {end} exceeds file length {total_lines}; LSP range is stale, retry"
        )));
    }
    Ok(LineRange { start, end })
}

#[cfg(test)]
mod tests {
    use super::super::test_support::sample_symbol;
    use super::*;
    use crate::cli::utils::{
        SymbolResolution, column_addressed_symbol, line_addressed_symbol, symbols_declared_on_line,
    };
    use crate::models::symbol::{Location, SymbolKind};

    /// A method inside an impl/class, addressed line-only: the symbol
    /// DECLARED on the line wins over the enclosing block whose range
    /// also contains it.
    #[test]
    fn line_addressing_prefers_the_symbol_declared_on_the_line() {
        let symbols = impl_with_method();
        match line_addressed_symbol(&symbols, 26) {
            SymbolResolution::Match(symbol) => assert_eq!(symbol.name, "new"),
            _ => panic!("expected the method declared on line 26"),
        }
    }

    /// A body line (no declaration) still resolves to the innermost
    /// enclosing symbol.
    #[test]
    fn line_addressing_falls_back_to_the_enclosing_symbol_inside_a_body() {
        let symbols = impl_with_method();
        match line_addressed_symbol(&symbols, 27) {
            SymbolResolution::Match(symbol) => assert_eq!(symbol.name, "new"),
            _ => panic!("expected the enclosing method for a body line"),
        }
        match line_addressed_symbol(&symbols, 31) {
            SymbolResolution::Match(symbol) => assert_eq!(symbol.name, "Rect"),
            _ => panic!("expected the enclosing impl for a line between methods"),
        }
    }

    #[test]
    fn line_addressing_reports_multiple_declarations_as_ambiguous() {
        let symbols = vec![
            Symbol::new(
                "A".to_string(),
                SymbolKind::Constant,
                Location::full(PathBuf::from("/tmp/foo.rs"), 5, 7, 5, 1, 5, 18),
            ),
            Symbol::new(
                "B".to_string(),
                SymbolKind::Constant,
                Location::full(PathBuf::from("/tmp/foo.rs"), 5, 26, 5, 20, 5, 37),
            ),
        ];
        match line_addressed_symbol(&symbols, 5) {
            SymbolResolution::Ambiguous(declared) => assert_eq!(declared.len(), 2),
            _ => panic!("two declarations on one line must stay ambiguous"),
        }
    }

    /// A declaration whose parameters or members begin on its own line is
    /// what the line declares, whether the answer nests them (`def
    /// process_order(self, cart):` with `cart` under it) or lists them
    /// beside it inside its range (a one-line struct's field). A statement
    /// declaring several names gives each the same range, so it does not.
    #[test]
    fn line_addressing_takes_a_declaration_over_what_it_holds_on_its_line() {
        let symbol = |name: &str, kind, at: (u32, u32), range: (u32, u32, u32, u32)| {
            let path = PathBuf::from("/tmp/x");
            Symbol::new(
                name.to_string(),
                kind,
                Location::full(path, at.0, at.1, range.0, range.1, range.2, range.3),
            )
        };
        let nested = vec![
            symbol(
                "process_order",
                SymbolKind::Method,
                (12, 9),
                (12, 5, 14, 37),
            )
            .with_children(vec![symbol(
                "cart",
                SymbolKind::Variable,
                (12, 29),
                (12, 29, 12, 33),
            )]),
        ];
        let flat = vec![
            symbol("P", SymbolKind::Struct, (1, 8), (1, 1, 1, 22)),
            symbol("x", SymbolKind::Field, (1, 12), (1, 12, 1, 18)),
        ];
        for (symbols, line, name) in [(&nested, 12, "process_order"), (&flat, 1, "P")] {
            match line_addressed_symbol(symbols, line) {
                SymbolResolution::Match(symbol) => assert_eq!(symbol.name, name),
                _ => panic!("line {line} declares {name}"),
            }
        }
        let statement = vec![
            symbol("a", SymbolKind::Variable, (3, 5), (3, 1, 3, 10)),
            symbol("b", SymbolKind::Variable, (3, 8), (3, 1, 3, 10)),
        ];
        match line_addressed_symbol(&statement, 3) {
            SymbolResolution::Ambiguous(declared) => assert_eq!(declared.len(), 2),
            _ => panic!("`int a, b;` declares both names"),
        }
    }

    /// `file:line:col` is position-precise: the column must be on a symbol's
    /// declaration. The indent before a method and a line inside its body
    /// address nothing — resolving either to the enclosing impl would let a
    /// destructive edit land on a block the caller never named.
    #[test]
    fn column_addressing_keeps_position_precise() {
        let symbols = impl_with_method();
        match column_addressed_symbol(&symbols, 26, 12) {
            SymbolResolution::Match(symbol) => assert_eq!(symbol.name, "new"),
            _ => panic!("the method name column must address the method"),
        }
        match column_addressed_symbol(&symbols, 24, 1) {
            SymbolResolution::Match(symbol) => assert_eq!(symbol.name, "Rect"),
            _ => panic!("the impl's own declaration start addresses the impl"),
        }
        assert!(matches!(
            column_addressed_symbol(&symbols, 26, 1),
            SymbolResolution::NotFound
        ));
        assert!(matches!(
            column_addressed_symbol(&symbols, 27, 9),
            SymbolResolution::NotFound
        ));
    }

    /// `impl Rect` spanning lines 24..=32 with `pub fn new` declared on
    /// line 26 (name at column 12), body through line 29.
    fn impl_with_method() -> Vec<Symbol> {
        let method = Symbol::new(
            "new".to_string(),
            SymbolKind::Function,
            Location::full(PathBuf::from("/tmp/foo.rs"), 26, 12, 26, 5, 29, 6),
        );
        vec![
            Symbol::new(
                "Rect".to_string(),
                SymbolKind::Struct,
                Location::full(PathBuf::from("/tmp/foo.rs"), 24, 6, 24, 1, 32, 2),
            )
            .with_children(vec![method]),
        ]
    }

    /// A symbol on a multi-symbol line resolves only with a matching
    /// column; nothing is guessed on a precise miss.
    #[test]
    fn declared_on_line_finds_same_line_siblings() {
        let a = Symbol::new(
            "alpha".to_string(),
            SymbolKind::Function,
            Location::full(PathBuf::from("/tmp/a.rs"), 1, 4, 1, 1, 1, 20),
        );
        let b = Symbol::new(
            "beta".to_string(),
            SymbolKind::Function,
            Location::full(PathBuf::from("/tmp/a.rs"), 1, 28, 1, 25, 1, 44),
        );
        let symbols = vec![a, b];
        let found = symbols_declared_on_line(&symbols, 1);
        assert_eq!(found.len(), 2);
        assert!(symbols_declared_on_line(&symbols, 2).is_empty());
    }

    #[test]
    fn symbol_line_span_rejects_stale_lsp_data() {
        let sym = sample_symbol(1, 100);
        let err = symbol_line_span(&sym, 5).unwrap_err();
        assert!(err.to_string().contains("exceeds file length"));
    }

    #[test]
    fn symbol_line_span_rejects_a_stale_anchor_into_an_emptied_file() {
        // The file was emptied since the symbol resolved (0 lines): a line-1
        // anchor must fail closed as stale, not slip past `total_lines.max(1)`
        // into the splice where it would surface as a misleading range error.
        let sym = sample_symbol(1, 1);
        let err = symbol_line_span(&sym, 0).unwrap_err();
        assert!(err.to_string().contains("exceeds file length"));
    }

    #[test]
    fn symbol_line_span_includes_full_declaration() {
        let sym = sample_symbol(2, 4);
        let span = symbol_line_span(&sym, 10).unwrap();
        assert_eq!((span.start, span.end), (2, 4));
    }
}
