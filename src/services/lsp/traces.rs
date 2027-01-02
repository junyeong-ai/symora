//! What tells by its text alone that a file may use a symbol.

use std::collections::BTreeSet;
use std::path::Path;

use crate::infra::ast::{
    Holder, holder_of, identifier_at, is_identifier_char, module_export, module_name,
    names_of_module,
};
use crate::models::symbol::{Language, Location, Symbol};
use crate::services::source_scan::spells_identifier;
use crate::services::symbols::SymbolExtractor;

/// What the text of a file that uses a symbol holds.
pub(super) struct Traces {
    /// Every one of these, as identifiers.
    pub spelled: Vec<String>,
    /// One of these among what it imports ([`imported_words`]).
    ///
    /// [`imported_words`]: crate::infra::ast::imported_words
    pub imported: BTreeSet<String>,
}

impl Traces {
    /// Those of what is declared at `at`; `None` where no other file can use it, or its
    /// language's imports are not read.
    pub fn of(at: &Location, content: &str) -> Option<Self> {
        let language = Language::from_path(&at.file);
        let place = (at.line, at.column);
        let name = identifier_at(content, place)?.to_string();
        let symbols = SymbolExtractor::shared().extract(&at.file, content, language);
        let export = |place| module_export(content, language, [place]);
        let is_global = |symbol: &&Symbol| {
            symbol.container.is_none()
                && match language {
                    Language::TypeScript | Language::JavaScript => {
                        export((symbol.location.line, symbol.location.column)).is_exported
                    }
                    _ => true,
                }
        };
        let is_listed = || symbols.iter().any(|symbol| symbol.location.is_at(at));
        let mut spelled = vec![name.clone()];
        let mut imported: BTreeSet<String> = match language {
            Language::Python => [module_name(&at.file)].into(),
            Language::TypeScript | Language::JavaScript => {
                names_of_module(&at.file).into_iter().collect()
            }
            Language::Go => {
                let directory = at.file.parent().and_then(Path::file_name);
                let clause = content
                    .lines()
                    .find_map(|line| line.strip_prefix("package "));
                let clause = clause.and_then(|name| name.split(|c| !is_identifier_char(c)).next());
                [
                    directory.unwrap_or_default().to_string_lossy().into_owned(),
                    clause.unwrap_or_default().to_string(),
                ]
                .into()
            }
            Language::Rust => [module_name(&at.file)].into(),
            _ => return None,
        };
        let is_alone = match (language, holder_of(content, language, place)) {
            (Language::Go, _) => {
                let is_shared = name.starts_with(char::is_uppercase) && is_listed();
                return is_shared.then_some(Self { spelled, imported });
            }
            (Language::Rust, _) if !is_listed() => return None,
            (Language::Rust, _) => false,
            (_, Some(Holder::Body)) => return None,
            (_, Some(Holder::Module)) => true,
            (_, Some(Holder::Callable(function))) => {
                // A class is called by its own name.
                if !function.name.starts_with("__") {
                    spelled.push(function.name);
                }
                false
            }
            // Syntax calls it, as `+` does `__add__`, and names it nowhere.
            (_, Some(Holder::Class(_))) if name.starts_with("__") => return None,
            (_, Some(Holder::Class(_) | Holder::Object)) => false,
            (_, None) => {
                let export = export(place);
                if !export.is_exported {
                    return None;
                }
                // Whoever imports it by `default` calls it what they like.
                if export.is_nameless {
                    spelled.clear();
                }
                true
            }
        };
        match is_alone {
            true => _ = imported.insert(name),
            false => {
                let globals = symbols.iter().filter(is_global);
                imported.extend(globals.map(|symbol| symbol.name.clone()));
            }
        }
        Some(Self { spelled, imported })
    }

    pub fn are_spelled_in(&self, text: &str) -> bool {
        self.spelled
            .iter()
            .all(|name| spells_identifier(text, name))
    }
}
