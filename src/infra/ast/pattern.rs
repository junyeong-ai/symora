//! A tree-sitter query matched against one source text.

use std::collections::BTreeSet;

use streaming_iterator::StreamingIterator;
use tree_sitter::{Parser, Query, QueryCursor, QueryError, QueryErrorKind};

use super::grammar::grammar;
use crate::models::symbol::Language;

/// Where one match of a pattern is: the first node it captures, the node a
/// pattern edit replaces. First is in the file's order, an outer node before
/// what it holds, whatever order the pattern writes its captures in. A pattern
/// that captures none is placed at the node it matches.
///
/// Lines and columns are 1-indexed, columns count characters, and the end is
/// one past the last.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatternMatch {
    pub start_line: u32,
    pub start_column: u32,
    pub end_line: u32,
    pub end_column: u32,
}

#[derive(Debug)]
pub enum PatternError {
    NoGrammar,
    /// The pattern is no query of the grammar.
    Invalid(String),
}

/// Every match of `pattern` in `content`, in the order they start.
pub fn matches_of(
    pattern: &str,
    content: &str,
    language: Language,
) -> Result<Vec<PatternMatch>, PatternError> {
    let grammar = grammar(language).ok_or(PatternError::NoGrammar)?;
    let compile = |source: &str| {
        Query::new(&grammar, source).map_err(|error| PatternError::Invalid(said(&error, &grammar)))
    };
    let query = match compile(pattern)? {
        query if query.capture_names().is_empty() => compile(&format!("{pattern}\n@match"))?,
        query => query,
    };

    let mut parser = Parser::new();
    parser
        .set_language(&grammar)
        .expect("a compiled-in grammar is of a version its library reads");
    let tree = parser
        .parse(content, None)
        .expect("a parse nothing cancels gives a tree");
    let mut cursor = QueryCursor::new();
    let mut found = cursor.matches(&query, tree.root_node(), content.as_bytes());
    let mut matches = Vec::new();
    while let Some(one) = found.next() {
        let Some(capture) = one.captures().first() else {
            continue;
        };
        let (start, end) = (capture.node.start_position(), capture.node.end_position());
        matches.push(PatternMatch {
            start_line: start.row as u32 + 1,
            start_column: char_column(content, capture.node.start_byte(), start.column),
            end_line: end.row as u32 + 1,
            end_column: char_column(content, capture.node.end_byte(), end.column),
        });
    }
    matches.sort_by_key(|m| (m.start_line, m.start_column, m.end_line, m.end_column));
    Ok(matches)
}

/// A query error in tree-sitter's words, with the node types a misnamed one
/// may have meant: those of the grammar that share a word with it.
fn said(error: &QueryError, grammar: &tree_sitter::Language) -> String {
    let message = error.to_string();
    if error.kind != QueryErrorKind::NodeType {
        return message;
    }
    let words: Vec<&str> = error
        .message
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.len() > 2)
        .collect();
    let alike: BTreeSet<&str> = (0..grammar.node_kind_count() as u16)
        .filter(|id| grammar.node_kind_is_named(*id) && grammar.node_kind_is_visible(*id))
        .filter_map(|id| grammar.node_kind_for_id(id))
        .filter(|kind| kind.split('_').any(|word| words.contains(&word)))
        .collect();
    match alike.is_empty() {
        true => message,
        false => format!(
            "{message}. This grammar names: {}",
            alike.into_iter().collect::<Vec<_>>().join(", ")
        ),
    }
}

/// A tree-sitter byte column as the 1-indexed character column every position
/// here is given in.
fn char_column(content: &str, byte_offset: usize, byte_column: usize) -> u32 {
    let line_start = byte_offset.saturating_sub(byte_column);
    content
        .get(line_start..byte_offset)
        .map(|prefix| prefix.chars().count() as u32)
        .unwrap_or(byte_column as u32)
        + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_match_is_placed_by_characters_at_its_first_capture() {
        let placed = |pattern: &str| {
            matches_of(pattern, "é = f(\"😀\", g(1))\n", Language::Python)
                .unwrap()
                .iter()
                .map(|m| (m.start_column, m.end_column))
                .collect::<Vec<_>>()
        };
        assert_eq!(placed("(integer)"), [(14, 15)]);
        assert_eq!(placed("(call)"), [(5, 17), (12, 16)]);
        assert_eq!(placed("(call (identifier) @name)"), [(5, 6), (12, 13)]);
        // A quoted `@` is no capture.
        assert_eq!(placed("\"(\" ; @ is text here"), [(6, 7), (13, 14)]);
    }

    #[test]
    fn a_misnamed_node_type_is_answered_with_the_ones_the_grammar_has() {
        let Err(PatternError::Invalid(said)) = matches_of("(function_def)", "", Language::Python)
        else {
            panic!("function_def is no Python node type");
        };
        assert!(said.contains("function_definition"), "{said}");
    }
}
