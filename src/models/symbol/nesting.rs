//! What a position lies inside, of the symbols a file declares.

use super::Symbol;

/// Whether a symbol's declared range covers a position. The one reading of
/// containment every navigator here shares, so two of them can never disagree
/// about which symbols a position is inside.
///
/// - `column = None`: line-only matching.
/// - `column = Some(col)`: line+column range matching.
fn contains_position(symbol: &Symbol, line: u32, column: Option<u32>) -> bool {
    let loc = &symbol.location;
    let (start, start_column) = loc.effective_start();
    let end = loc.end_line.unwrap_or(start);

    match column {
        None => line >= start && line <= end,
        Some(col) => {
            if start == end {
                start == line && col >= start_column && loc.end_column.is_none_or(|ec| col <= ec)
            } else {
                (line > start && line < end)
                    || (line == start && col >= start_column)
                    || (line == end && loc.end_column.is_none_or(|ec| col <= ec))
            }
        }
    }
}

/// Every symbol whose declared range covers a position, outermost first.
///
/// A server's tree lists what a symbol holds among its children; a flat
/// answer — the grammar's, or a server's `SymbolInformation` list — lists it
/// beside the symbol, inside its range. Read by range the two are one
/// sequence: by where each symbol begins, and the longer first among those
/// that begin alike, so a symbol comes before what it holds whichever way
/// the answer nests. Every navigator reads a position through it.
pub fn symbols_over(symbols: &[Symbol], line: u32, column: Option<u32>) -> Vec<&Symbol> {
    fn collect<'a>(
        symbols: &'a [Symbol],
        line: u32,
        column: Option<u32>,
        over: &mut Vec<&'a Symbol>,
    ) {
        for symbol in symbols {
            if contains_position(symbol, line, column) {
                over.push(symbol);
                collect(&symbol.children, line, column, over);
            }
        }
    }
    let mut over = Vec::new();
    collect(symbols, line, column, &mut over);
    over.sort_by_key(|symbol| {
        let (start, end) = span(symbol);
        (start, std::cmp::Reverse(end))
    });
    over
}

/// The callable that owns a position: the innermost function, method, or
/// constructor whose range contains it.
///
/// The innermost symbol answers "what is declared here", which for a
/// position inside a body is the binding it landed in — a `const` on the
/// statement, a parameter, a field. That is the right answer for addressing a
/// symbol and the wrong one for naming the code a position *runs in*: a test
/// runner, a caller, and a reader all name the callable, never the local it
/// happens to sit next to. Kind decides, so the answer holds for any language
/// the server describes; a name is required because the answer is an identity
/// and an anonymous frame cannot serve as one — the search continues outward
/// past it rather than reporting a blank.
pub fn enclosing_callable(symbols: &[Symbol], line: u32, column: Option<u32>) -> Option<&Symbol> {
    symbols_over(symbols, line, column)
        .into_iter()
        .rev()
        .find(|symbol| symbol.kind.is_callable() && !symbol.name.trim().is_empty())
}

/// A symbol's declared range as (line, column) ends; a range without an end
/// column runs to the end of its last line.
pub fn span(symbol: &Symbol) -> ((u32, u32), (u32, u32)) {
    let start = symbol.location.effective_start();
    let end = (
        symbol.location.end_line.unwrap_or(start.0),
        symbol.location.end_column.unwrap_or(u32::MAX),
    );
    (start, end)
}
