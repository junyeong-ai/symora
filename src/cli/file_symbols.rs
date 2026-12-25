use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use futures::StreamExt;
use serde::Serialize;

use crate::app::App;
use crate::cli::LocationAnalysis;
use crate::cli::utils::{
    SymbolResolution, column_addressed_symbol, holds, line_addressed_symbol, placed_at,
    symbols_declared_on_line,
};
use crate::constants::defaults::REFERENCE_COUNT_CONCURRENCY;
use crate::error::LspError;
use crate::models::lsp::FindSymbolsOptions;
use crate::models::symbol::{Language, Location, Symbol};
use crate::services::lsp::LspService;
use crate::services::symbols::SymbolExtractor;

/// What produced a file's declarations — the same word `search` uses for
/// the producer of a row, over the two producers a file-scoped answer has.
///
/// The two sources answer the same question at different fidelity, and which
/// one answered decides what the response can be asked for next: a document
/// tree nests and carries the server's own kinds, an AST read is flat and
/// carries containment in `name_path` alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolBackend {
    /// The language server's document-symbol answer.
    Document,
    /// The compiled-in tree-sitter grammar, read from the file's bytes.
    Ast,
}

/// A file's declarations, and what read them.
pub struct FileSymbols {
    pub symbols: Vec<Symbol>,
    pub backend: SymbolBackend,
    /// The language server's tree, where the grammar's reading answered a
    /// path ([`declared_addressing`]) or a line ([`declared_at_line`]) that
    /// tree holds nothing on, which can still hold the same declaration
    /// under another path or kind. Absent as well where the server was not
    /// asked ([`declared_source`]).
    pub served: Option<Vec<Symbol>>,
    /// Why the language server's tree is absent from an answer the grammar
    /// gave in its stead ([`declared_in`]): what asking the server returned.
    pub unserved: Option<LspError>,
}

impl FileSymbols {
    /// The symbol the language server reads as `symbol`, one of these
    /// declarations, which a question to the server about it (its
    /// references) is asked at; `None` where the server reads no position
    /// as that declaration, and the error where asking it failed.
    ///
    /// The server's own tree places each of its symbols where it reads it.
    /// A declaration the grammar answered for is the symbol that tree holds
    /// at its position, if that symbol names it ([`names_one`]): clangd reads
    /// the qualifier where the grammar places `Widget::set` as class
    /// `Widget`, and its own `set` as the member. The tree is the one the
    /// answer kept ([`Self::served`]), or is asked for here where the server
    /// was not asked before. Otherwise the grammar's position serves if a
    /// definition the server names there is the same declaration — an outline
    /// may hold an overloaded function by its implementation alone — and
    /// nothing does where each is another: the analyzer reads the `(` where
    /// the grammar places a Dart enum's primary constructor as the enum.
    pub async fn served_as(
        &self,
        lsp: &dyn LspService,
        file: &Path,
        symbol: &Symbol,
    ) -> Result<Option<Symbol>, LspError> {
        if self.backend == SymbolBackend::Document {
            return Ok(Some(symbol.clone()));
        }
        let (line, column) = (symbol.location.line, symbol.location.column);
        let asked = match (&self.served, &self.unserved) {
            (None, None) => lsp
                .find_symbols(file, FindSymbolsOptions::default())
                .await
                .ok(),
            _ => None,
        };
        if let Some(served) = self.served.as_ref().or(asked.as_ref())
            && let SymbolResolution::Match(alike) = column_addressed_symbol(served, line, column)
            && names_one(alike, symbol, &self.symbols)
        {
            return Ok(Some(alike.clone()));
        }
        let Some(definition) = lsp.goto_definition(file, line, column).await?.data else {
            return Ok(None);
        };
        let name = name_span(symbol);
        Ok(definition
            .candidates
            .iter()
            .any(|defined| {
                defined.file == file
                    && share_a_character(
                        span(defined, defined.end_line.zip(defined.end_column)),
                        name,
                    )
            })
            .then(|| symbol.clone()))
    }

    /// The references of `symbol`, one of these declarations, asked where
    /// the language server reads it ([`Self::served_as`]); `None` where it
    /// reads no position as that declaration, so nothing was asked.
    pub async fn references_of(
        &self,
        lsp: &dyn LspService,
        file: &Path,
        symbol: &Symbol,
        root: &Path,
    ) -> Result<Option<LocationAnalysis>, LspError> {
        let Some(served) = self.served_as(lsp, file, symbol).await? else {
            return Ok(None);
        };
        LocationAnalysis::for_symbol(lsp, file, served, root)
            .await
            .map(Some)
    }
}

/// Each file's declarations ([`declared_in`]), read once and a bounded
/// number at a time, or why nothing could read them. What
/// [`callers_from_references`](crate::cli::analysis::callers_from_references)
/// reads the callables holding references off.
pub async fn declarations_of(
    app: &App,
    files: impl IntoIterator<Item = PathBuf>,
) -> HashMap<PathBuf, Result<Vec<Symbol>, LspError>> {
    let files: BTreeSet<PathBuf> = files.into_iter().collect();
    futures::stream::iter(files)
        .map(|file| async move {
            let read = declared_in(app, &file, FindSymbolsOptions::default().with_depth(10))
                .await
                .map(|read| read.symbols);
            (file, read)
        })
        .buffer_unordered(REFERENCE_COUNT_CONCURRENCY)
        .collect()
        .await
}

/// The declarations a file makes.
///
/// The language server answers when it can; its answer nests and carries the
/// kinds the server itself assigns. When it cannot — not installed, not
/// serving, or the project it needs is not built — the grammar compiled into
/// this binary reads the same file. That is a weaker answer, not a synthesized
/// one: the same `Symbol` fields, filled from the bytes on disk, with the
/// backend stated so a caller never mistakes one for the other.
///
/// A language with neither surfaces the server's own error, because then
/// nothing read the file and there is nothing to disclose but why.
pub async fn declared_in(
    app: &App,
    file: &Path,
    options: FindSymbolsOptions,
) -> Result<FileSymbols, LspError> {
    let error = match app.lsp.find_symbols(file, options.clone()).await {
        Ok(mut symbols) => {
            Symbol::compute_paths_for_all(&mut symbols);
            return Ok(FileSymbols {
                symbols,
                backend: SymbolBackend::Document,
                served: None,
                unserved: None,
            });
        }
        Err(e) => e,
    };

    match read_by_grammar(app, file, &options).await {
        Some(read) => Ok(FileSymbols {
            unserved: Some(error),
            ..read
        }),
        None => Err(error),
    }
}

/// A file's declarations, read for the source of the ones `addresses` finds:
/// by the grammar, and by the language server ([`declared_in`]) where the
/// grammar's reading holds none.
///
/// Reading or replacing a declaration's source takes its range alone. The
/// grammar reads that off the file, as `search symbols` does, where a server
/// may first have to start, on every call where no daemon can run. One order
/// for reading and editing makes the source an agent read the source its edit
/// replaces: a server may start a declaration elsewhere (rust-analyzer's
/// takes in a plain `//` comment above it).
pub async fn declared_source(
    app: &App,
    file: &Path,
    options: FindSymbolsOptions,
    addresses: impl Fn(&[Symbol]) -> bool,
) -> Result<FileSymbols, LspError> {
    match read_by_grammar(app, file, &options).await {
        Some(read) if addresses(&read.symbols) => Ok(read),
        _ => declared_in(app, file, options).await,
    }
}

/// A file's declarations ([`declared_in`]), read by the grammar where the
/// language server's tree holds nothing `addresses` finds and the grammar's
/// reading of the same file does.
///
/// A server's tree can lack a declaration the grammar reads, and with it a
/// search and `--deterministic`: the Dart analyzer outlines no primary
/// constructor of an extension type or an enum, nor the fields their
/// parameters declare, and lists an extension type as a namespace, which
/// qualifies no member's path (`E/twice` is `twice` there). A request naming
/// one by its path would otherwise be answered as absent. The answer carries
/// the backend that produced it.
pub async fn declared_addressing(
    app: &App,
    file: &Path,
    options: FindSymbolsOptions,
    addresses: impl Fn(&[Symbol]) -> bool,
) -> Result<FileSymbols, LspError> {
    let answer = declared_in(app, file, options.clone()).await?;
    if answer.backend == SymbolBackend::Ast || addresses(&answer.symbols) {
        return Ok(answer);
    }
    Ok(match read_by_grammar(app, file, &options).await {
        Some(read) if addresses(&read.symbols) => FileSymbols {
            served: Some(answer.symbols),
            ..read
        },
        _ => answer,
    })
}

/// A file's declarations ([`declared_in`]), read by the grammar where it
/// places a declaration's name at a position that the language server's tree
/// places none at, and reads as no symbol or as another declaration.
///
/// A position where a name is placed addresses that declaration. The
/// analyzer outlines no primary constructor of a Dart extension type or
/// enum, and the grammar places one where the type's name ends, which the
/// server's tree reads as the type itself: an edit there would address the
/// whole type. A symbol of the server's that names the grammar's
/// declaration ([`names_one`]) answers for it, so a C++ definition the
/// grammar places at its qualifier stays clangd's, whatever part of the
/// name clangd selects.
pub async fn declared_at(
    app: &App,
    file: &Path,
    options: FindSymbolsOptions,
    line: u32,
    column: u32,
) -> Result<FileSymbols, LspError> {
    let answer = declared_in(app, file, options.clone()).await?;
    if answer.backend == SymbolBackend::Ast || placed_at(&answer.symbols, line, column).is_some() {
        return Ok(answer);
    }
    let Some(read) = read_by_grammar(app, file, &options).await else {
        return Ok(answer);
    };
    let Some(placed) = placed_at(&read.symbols, line, column) else {
        return Ok(answer);
    };
    Ok(
        match column_addressed_symbol(&answer.symbols, line, column) {
            SymbolResolution::Match(served) if names_one(served, placed, &read.symbols) => answer,
            _ => read,
        },
    )
}

/// A file's declarations ([`declared_in`]), read by the grammar where the
/// declaration a line addresses there is one the language server's tree
/// lacks, keeping that tree ([`FileSymbols::served`]).
///
/// A line addresses the declaration on it, else the innermost one enclosing
/// it ([`line_addressed_symbol`]). A server may outline a property once and
/// an overloaded function by its implementation alone, so on the lines of
/// the property's other accessor or of an overload its tree addresses the
/// enclosing class. Where the tree declares nothing on the line, the
/// grammar's declaration answers if the tree addresses none, or one that
/// holds it and does not name it ([`names_one`]).
pub async fn declared_at_line(
    app: &App,
    file: &Path,
    options: FindSymbolsOptions,
    line: u32,
) -> Result<FileSymbols, LspError> {
    let answer = declared_in(app, file, options.clone()).await?;
    if answer.backend == SymbolBackend::Ast
        || !symbols_declared_on_line(&answer.symbols, line).is_empty()
    {
        return Ok(answer);
    }
    Ok(match read_by_grammar(app, file, &options).await {
        Some(read) if lacks_line_declaration(&answer.symbols, &read.symbols, line) => FileSymbols {
            served: Some(answer.symbols),
            ..read
        },
        _ => answer,
    })
}

/// Whether the declaration a line addresses in the grammar's flat
/// `declarations` is one the language server's `tree` lacks: the tree
/// addresses none there, or one that holds it without naming it.
fn lacks_line_declaration(tree: &[Symbol], declarations: &[Symbol], line: u32) -> bool {
    match line_addressed_symbol(declarations, line) {
        SymbolResolution::Match(declared) => match line_addressed_symbol(tree, line) {
            SymbolResolution::Match(served) => {
                holds(served, declared) && !names_one(served, declared, declarations)
            }
            SymbolResolution::Ambiguous(_) => false,
            SymbolResolution::NotFound => true,
        },
        SymbolResolution::Ambiguous(_) => symbols_declared_on_line(tree, line).is_empty(),
        SymbolResolution::NotFound => false,
    }
}

/// Whether a language server's symbol names `declaration`, one of the
/// grammar's flat `declarations`: their names share a character, and the
/// server's name shares none with a declaration that `declaration` does not
/// hold.
///
/// A server can select any part of a name the grammar reads whole. clangd
/// selects the last part of a qualified name (`set` in `Widget::set`), the
/// `~` of an out-of-line destructor (`Widget::~Widget`, `Box<T>::~Box`) and
/// the keyword of an operator or a conversion operator
/// (`Widget::operator==`, `Widget::operator bool`), where the grammar's
/// name runs from the qualifier to the end. A server can also select more
/// than a name: a whole declaration, members included, and sourcekit-lsp
/// selects a Swift tuple pattern `(a, b)` as one symbol, which
/// names neither `a` nor `b`. A name that ends where another begins shares
/// no character with it: the analyzer's name of a Dart type, and the
/// primary constructor the grammar places at the `(` or `<` after it.
pub fn names_one(served: &Symbol, declaration: &Symbol, declarations: &[Symbol]) -> bool {
    let named = name_span(served);
    let placed = |symbol: &Symbol| (symbol.location.line, symbol.location.column);
    share_a_character(named, name_span(declaration))
        && declarations.iter().all(|other| {
            placed(other) == placed(declaration)
                || holds(declaration, other)
                || !share_a_character(named, name_span(other))
        })
}

/// Where a name begins, and where it ends, exclusive.
type Span = ((u32, u32), (u32, u32));

fn share_a_character(one: Span, other: Span) -> bool {
    one.0 < other.1 && other.0 < one.1
}

fn name_span(symbol: &Symbol) -> Span {
    let location = &symbol.location;
    span(
        location,
        location.name_end_line.zip(location.name_end_column),
    )
}

/// The span of a name that begins at `location` and ends at `end`. A
/// reading that states no end for it, or one at its start, places only its
/// first character.
fn span(location: &Location, end: Option<(u32, u32)>) -> Span {
    let start = (location.line, location.column);
    let end = end
        .filter(|&end| end > start)
        .unwrap_or((location.line, location.column + 1));
    (start, end)
}

/// The declarations the grammar compiled into this binary reads in a file:
/// `None` where it has no grammar for the file's language, or the file is
/// over the size limit or unreadable.
pub async fn read_by_grammar(
    app: &App,
    file: &Path,
    options: &FindSymbolsOptions,
) -> Option<FileSymbols> {
    let language = Language::from_path(file);
    if !SymbolExtractor::is_supported(language) {
        return None;
    }
    let max_bytes = app.config().search.max_file_size_bytes();
    if tokio::fs::metadata(file).await.ok()?.len() > max_bytes {
        return None;
    }
    let content = tokio::fs::read_to_string(file).await.ok()?;
    let mut symbols = SymbolExtractor::shared().extract_with_signatures(file, &content, language);
    Symbol::qualify_shared_paths(&mut symbols);
    if options.include_body {
        Symbol::attach_bodies(&mut symbols, &content);
    }
    Some(FileSymbols {
        symbols,
        backend: SymbolBackend::Ast,
        served: None,
        unserved: None,
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::models::symbol::{Location, SymbolKind};

    /// A name a reading places at `line:column`, ending at `end` where the
    /// reading states an end.
    fn named(line: u32, column: u32, end: Option<u32>) -> Symbol {
        let location = Location::full(PathBuf::from("w.cpp"), line, column, line, 1, line, 80);
        let location = match end {
            Some(end) => location.with_name_end(line, end),
            None => location,
        };
        Symbol::new("name".to_string(), SymbolKind::Function, location)
    }

    /// A declaration named from `name` to `name_end`, declared over `range`.
    fn declared(name: (u32, u32), name_end: (u32, u32), range: ((u32, u32), (u32, u32))) -> Symbol {
        let ((start_line, start_column), (end_line, end_column)) = range;
        let location = Location::full(
            PathBuf::from("f"),
            name.0,
            name.1,
            start_line,
            start_column,
            end_line,
            end_column,
        )
        .with_name_end(name_end.0, name_end.1);
        Symbol::new("name".to_string(), SymbolKind::Variable, location)
    }

    /// The grammar reads a qualified C++ definition's name from its
    /// qualifier, and clangd selects a part of it; a name that ends where
    /// another begins, as the Dart analyzer's enum name does where the
    /// grammar places the enum's primary constructor, is another one's.
    #[test]
    fn a_servers_symbol_names_a_declaration_its_name_shares_a_character_with() {
        for (grammar, server) in [
            // `Widget::~Widget` and clangd's `~`.
            (named(7, 1, Some(16)), named(7, 9, Some(10))),
            // `Widget::operator==` and clangd's `operator`.
            (named(13, 6, Some(24)), named(13, 14, Some(22))),
            // `Widget::set` and clangd's `set`.
            (named(9, 6, Some(17)), named(9, 14, Some(17))),
            // A name whose reading states no end, placed inside another,
            // and one whose end is at its start, placed where another
            // begins.
            (named(5, 3, Some(8)), named(5, 7, None)),
            (named(5, 3, Some(8)), named(5, 3, Some(3))),
        ] {
            let declarations = std::slice::from_ref(&grammar);
            assert!(
                names_one(&server, &grammar, declarations),
                "{grammar:?} {server:?}"
            );
        }
        for (grammar, server) in [
            // `P11/P11` at its `(`, and the analyzer's enum `P11` before it.
            (named(25, 9, Some(10)), named(25, 6, Some(9))),
            // A name whose reading states no end, placed where another ends.
            (named(5, 3, Some(8)), named(5, 8, None)),
            (named(5, 3, Some(8)), named(6, 3, Some(8))),
        ] {
            let declarations = std::slice::from_ref(&grammar);
            assert!(
                !names_one(&server, &grammar, declarations),
                "{grammar:?} {server:?}"
            );
        }
    }

    /// A server's name over several declarations' names names the one that
    /// holds the others, as one over a whole namespace does its members, and
    /// none of declarations that hold none: a Swift
    /// tuple pattern `(ta, tb)` that sourcekit-lsp selects whole.
    #[test]
    fn a_servers_name_over_several_declarations_names_the_one_holding_the_others() {
        let statement = ((22, 1), (22, 22));
        let ta = declared((22, 6), (22, 8), statement);
        let tb = declared((22, 10), (22, 12), statement);
        let pattern = declared((22, 5), (22, 13), statement);
        let both = [ta.clone(), tb.clone()];
        assert!(!names_one(&pattern, &ta, &both));
        assert!(!names_one(&pattern, &tb, &both));
        assert!(names_one(&pattern, &ta, std::slice::from_ref(&ta)));

        let namespace = declared((10, 11), (10, 12), ((10, 1), (14, 2)));
        let member = declared((11, 16), (11, 17), ((11, 3), (11, 22)));
        let whole = declared((10, 1), (14, 2), ((10, 1), (14, 2)));
        let declarations = [namespace.clone(), member.clone()];
        assert!(names_one(&whole, &namespace, &declarations));
        assert!(!names_one(&whole, &member, &declarations));
    }

    /// A tree that outlines a property by its setter alone. The getter's lines,
    /// its name's and its body's, address the getter, which the tree holds
    /// nowhere, rather than the class enclosing it there; the setter's and
    /// the class's own lines stay the tree's, and so does a line the grammar
    /// addresses nothing on. So do a declaration the tree reads over a wider
    /// range, and one it holds that the grammar does not read.
    #[test]
    fn a_line_addresses_the_grammars_declaration_where_the_tree_lacks_it() {
        let setter = declared((10, 9), (10, 10), ((9, 5), (11, 13)));
        let class = declared((4, 7), (4, 8), ((4, 1), (11, 13)));
        let tree = [Symbol {
            children: vec![setter.clone()],
            ..class.clone()
        }];
        let getter = declared((6, 9), (6, 10), ((5, 5), (7, 17)));
        let declarations = [class, getter, setter];
        for line in [5, 6, 7] {
            assert!(lacks_line_declaration(&tree, &declarations, line), "{line}");
        }
        for line in [4, 8, 10, 11, 12] {
            assert!(
                !lacks_line_declaration(&tree, &declarations, line),
                "{line}"
            );
        }
        assert!(lacks_line_declaration(&[], &declarations, 6));

        let read = declared((3, 5), (3, 6), ((3, 1), (10, 2)));
        let wider = declared((3, 5), (3, 6), ((2, 1), (10, 2)));
        assert!(!lacks_line_declaration(
            &[wider],
            std::slice::from_ref(&read),
            5
        ));
        let local = declared((5, 9), (5, 10), ((5, 5), (7, 6)));
        let tree = [Symbol {
            children: vec![local],
            ..read.clone()
        }];
        assert!(!lacks_line_declaration(&tree, &[read], 6));
    }
}
