pub mod config;
pub mod diagnostic;
pub mod lsp;
pub mod symbol;

// Re-export commonly used types
pub use config::SymoraConfig;
pub use diagnostic::Diagnostic;
pub use lsp::{
    CallHierarchyItem, FileChangeWithEdits, HoverInfo, Position, Range, RenameResult, TextEdit,
};
pub use symbol::{Language, Location, Symbol, SymbolKind};
