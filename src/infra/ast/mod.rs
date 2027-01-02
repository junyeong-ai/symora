pub mod call_sites;
pub mod class_attributes;
mod go_declarations;
pub mod grammar;
pub mod import_aliases;
mod imported_words;
mod importers;
pub mod line_starts;
pub mod module_exports;
pub mod module_imports;
pub mod names;
pub mod pattern;
pub mod python_exports;
pub mod qualified_names;
pub mod supertypes;
mod syntax_errors;
mod templates;
pub mod test_regions;
pub mod unread_names;

pub use call_sites::called_names;
pub use class_attributes::{ClassAttribute, DeclaredAs, attribute_at, attribute_of};
pub use go_declarations::{GoInterface, declared_in_package_too, interface_at, methods_named};
pub use grammar::grammar;
pub use import_aliases::{import_aliases, is_alias_at};
pub use imported_words::{imported_words, star_of};
pub use importers::{files_reached, modules_imported};
pub use line_starts::LineStarts;
pub use module_exports::{is_listed_export, module_export, name_given_to};
pub use module_imports::{
    ModuleImport, imports_name, module_imports, names_in, names_of_module, words_of_module_imports,
};
pub use names::can_hold_name;
pub use python_exports::{
    PythonModule, leads_to, module_name, python_modules_giving, words_of_python_imports,
};
pub use qualified_names::{
    COPIES_WITH_CHANGES, Form, Holder, QualifiedName, StandIn, Through, attributes_read_past,
    called_with, hands_keywords_to, holder_of, is_made_of, keywords_given_by_value,
    names_called_by, parameter_in_overloads, parameter_of, qualified_at, qualified_names,
    reads_by_name, returned_names, stand_ins_for, taken_of, takes_any_keyword,
};
pub use supertypes::{
    NamedSupertypes, PythonProtocol, WrittenName, final_generic_classes, is_brought_in_at,
    python_protocols, subtype_at, supertypes_of_member, supertypes_of_type, tags_with_typedef,
};
pub use syntax_errors::syntax_error_made;
pub use templates::{TemplateDeclaration, is_primary_template_at, template_declarations};
pub use test_regions::{declares_module_for_tests, has_test_regions, test_regions};
pub use unread_names::{may_leave_names_unread, unread_names};

use crate::models::symbol::Language;

pub fn is_identifier_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The identifier that begins at a 1-indexed line and Unicode-scalar column.
pub fn identifier_at(content: &str, (line, column): (u32, u32)) -> Option<&str> {
    let start = LineStarts::new(content).byte(line, column)?;
    let rest = &content[start..];
    let end = rest.find(ends_identifier).unwrap_or(rest.len());
    (end > 0).then(|| &rest[..end])
}

/// The column where the identifier that a position is in begins: the position's own
/// outside any. A `$` before it is part of the name in some languages, and in others, as
/// Bash and the strings of Kotlin, what has its value taken.
pub fn identifier_start(content: &str, language: Language, (line, column): (u32, u32)) -> u32 {
    let text = content.lines().nth(line as usize - 1).unwrap_or_default();
    let before: Vec<char> = text.chars().take(column as usize - 1).collect();
    let is_in_one = text
        .chars()
        .nth(before.len())
        .is_some_and(|c| !ends_identifier(c));
    let within = before.iter().rev().take_while(|c| !ends_identifier(**c));
    let within = if is_in_one { within.count() } else { 0 };
    let has_sigil = within > 0
        && before[before.len() - within] == '$'
        && !matches!(
            language,
            Language::JavaScript | Language::TypeScript | Language::Java | Language::PHP
        );
    column - within as u32 + u32::from(has_sigil)
}

fn ends_identifier(character: char) -> bool {
    !is_identifier_char(character) && character != '$'
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sigil_begins_a_name_where_the_language_has_it_in_names() {
        let content = "echo \"$name\" a$b";
        let start = |language, column| identifier_start(content, language, (1, column));
        assert_eq!(start(Language::Bash, 9), 8);
        assert_eq!(start(Language::TypeScript, 9), 7);
        assert_eq!((start(Language::Bash, 7), start(Language::Bash, 8)), (7, 8));
        assert_eq!(start(Language::Java, 16), 14);
    }
}
