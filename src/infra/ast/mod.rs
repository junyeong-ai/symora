pub mod call_sites;
pub mod class_patterns;
pub mod grammar;
pub mod import_aliases;
pub mod line_starts;
pub mod module_exports;
pub mod module_imports;
pub mod names;
pub mod pattern;
pub mod python_exports;
pub mod qualified_names;
pub mod supertypes;
pub mod test_regions;
pub mod unread_names;

pub use call_sites::{called_names, reads_calls};
pub use class_patterns::{
    class_of_attribute, declares_attribute, keywords_in_case_clauses, pattern_keywords,
};
pub use grammar::grammar;
pub use import_aliases::import_aliases;
pub use line_starts::LineStarts;
pub use module_exports::{module_export, name_given_to};
pub use module_imports::{ModuleImport, module_imports, names_in};
pub use names::can_hold_name;
pub use python_exports::PythonModule;
pub use qualified_names::{Holder, holder_of, qualified_names};
pub use supertypes::{
    NamedSupertypes, PythonProtocol, SuperUse, WrittenName, python_protocols, super_uses,
    supertypes_of_member, supertypes_of_type,
};
pub use test_regions::{has_test_regions, test_regions};
pub use unread_names::{may_leave_names_unread, unread_names};

pub fn is_identifier_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}
