//! Service layer for Symora

pub mod config;
#[cfg(unix)]
pub mod daemon_lsp;
pub mod dist;
pub mod imports;
pub mod lsp;
pub mod source_scan;
pub(crate) mod state_dir;
pub mod symbols;
pub mod test_scope;

pub use config::{ConfigService, DefaultConfigService};
#[cfg(unix)]
pub use daemon_lsp::DaemonLspService;
pub use lsp::{DefaultLspService, LspService};
pub use test_scope::{TestClassifier, TestScope};
