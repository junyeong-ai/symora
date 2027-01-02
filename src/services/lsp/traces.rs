//! What tells by its text alone that a file may use a symbol.

use std::collections::BTreeSet;
use std::path::Path;

use crate::infra::ast::{
    Form, Holder, called_with, holder_of, identifier_at, is_identifier_char,
    keywords_given_by_value, module_export, module_name, names_of_module, star_of,
};
use crate::infra::cargo_workspaces::crate_around;
use crate::models::symbol::{Language, Location, Symbol};
use crate::services::source_scan::{spells_identifier, spells_one_of};
use crate::services::symbols::SymbolExtractor;

/// What the text of a file that uses a symbol holds.
pub(super) struct Traces {
    /// Every one of these, as identifiers.
    pub spelled: Vec<String>,
    /// One of these among what it imports ([`imported_words`]).
    ///
    /// [`imported_words`]: crate::infra::ast::imported_words
    pub imported: BTreeSet<String>,
    /// Whether a file may use it without importing any of `imported`: an attribute is
    /// taken of an object, and a parameter given to what stands for its function, which
    /// either may come from another module.
    pub is_reached_through_others: bool,
    /// What takes it as a keyword, which a `**value` may hold unseen, as it is declared.
    pub called_as: Option<String>,
    /// The names by which a file may call that.
    pub called: BTreeSet<String>,
    /// Whether a copy of an object may be given it so, whatever the file calls.
    is_field: bool,
    /// Whether a use of it spells one of `called`.
    is_given_by_name: bool,
}

impl Traces {
    /// Those of what is declared at `at`, below `root`; `None` where no file outside can
    /// use it, or its language's imports are not read.
    pub fn of(at: &Location, content: &str, root: &Path) -> Option<Self> {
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
        let of_crate = crate_around(&at.file).filter(|_| language == Language::Rust);
        // Of a declaration listed, and not of a parameter or a local.
        let may_be_visible = || {
            let listed = symbols.iter().find(|symbol| symbol.location.is_at(at));
            // The rest of its crate names what no other can.
            let is_crate_outside = (of_crate.as_ref()).is_some_and(|(at, _)| !at.starts_with(root));
            listed.is_some_and(|symbol| {
                let visibility = SymbolExtractor::shared()
                    .declaration_visibility(&at.file, content, language, symbol);
                is_crate_outside || visibility != Some(false)
            })
        };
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
            Language::Rust => (of_crate.iter())
                .map(|(_, name)| star_of(name))
                .chain([module_name(&at.file)])
                .collect(),
            _ => return None,
        };
        if language == Language::Python {
            let path = at.file.with_extension("");
            let steps = path.components().map(|step| step.as_os_str());
            imported.extend(steps.map(|step| star_of(&step.to_string_lossy())));
        }
        let holder = holder_of(content, language, place);
        let is_python = language == Language::Python;
        let is_reached_through_others = matches!(
            holder,
            Some(Holder::Class(_) | Holder::Callable(_) | Holder::Object)
        );
        let called_as = called_with(content, place).filter(|_| is_python);
        let is_field = called_as.is_some() && matches!(holder, Some(Holder::Class(_)));
        // A class is made by a name of its own, or by that of one derived from it.
        let is_given_by_name = matches!(&holder, Some(Holder::Callable(function))
            if !function.name.starts_with("__"));
        let traces = |spelled, imported| Self {
            spelled,
            imported,
            is_reached_through_others,
            called: called_as.iter().cloned().collect(),
            called_as,
            is_field,
            is_given_by_name,
        };
        let is_alone = match (language, holder) {
            (Language::Go | Language::Rust, _) if !may_be_visible() => return None,
            (Language::Go, _) => return Some(traces(spelled, imported)),
            (Language::Rust, _) => false,
            (_, Some(Holder::Body)) => return None,
            (_, Some(Holder::Module)) => true,
            // Syntax calls it, as `+` does `__add__`, and names it nowhere.
            (_, Some(Holder::Class(_))) if name.starts_with("__") => return None,
            (_, Some(Holder::Class(_) | Holder::Callable(_) | Holder::Object)) => false,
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
        Some(traces(spelled, imported))
    }

    pub fn are_spelled_in(&self, text: &str) -> bool {
        let is_called = spells_one_of(text, &self.called);
        let is_spelled = self
            .spelled
            .iter()
            .all(|name| spells_identifier(text, name));
        is_spelled && (is_called || !self.is_given_by_name)
            || (is_called || self.is_field) && self.may_be_given(text)
    }

    /// Whether a call in `text` may give it by a `**value`.
    fn may_be_given(&self, text: &str) -> bool {
        let mut given = keywords_given_by_value(text, &self.called).into_iter();
        given.any(|given| given.form == Form::Keyword || self.is_field)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_another_crate_cannot_name_leaves_no_trace() {
        let root = tempfile::tempdir().unwrap();
        let manifest = "[package]\nname = \"my-core\"\n";
        std::fs::write(root.path().join("Cargo.toml"), manifest).unwrap();
        let file = root.path().join("src/order.rs");
        let content = "pub struct Order;\nfn parse() {}\npub(crate) fn own() {}\n\
                       pub fn made() {}\nimpl Clone for Order {\n    fn clone(&self) -> Self {}\n}\n";
        let traces = |line, column| {
            Traces::of(
                &Location::point(file.clone(), line, column),
                content,
                root.path(),
            )
        };
        for hidden in [(2, 4), (3, 15)] {
            assert!(traces(hidden.0, hidden.1).is_none(), "{hidden:?}");
        }
        for (line, column, name) in [(4, 8, "made"), (6, 8, "clone")] {
            let traces = traces(line, column).expect(name);
            assert_eq!(traces.spelled, [name]);
            for word in ["order", "Order", "my_core.*"] {
                assert!(traces.imported.contains(word), "{word}");
            }
        }
    }
}
