use serde_json::{Value, json};

use super::exclude::lsp_exclude_go_directory_filters;
use crate::infra::file_filter::FileFilter;

/// What symora needs otherwise than gopls does by default, whose defaults change
/// with its versions.
pub(super) fn go_init_options(filter: &FileFilter) -> Value {
    json!({
        // By default it holds a reported change back for 50 ms, and answers what
        // it is asked meanwhile from before it.
        "watchedFileDelay": "0s",
        // Derived from the project's ignore policy so gopls and symora's walk
        // agree on which files exist (see init_options/exclude.rs). gopls skips
        // dotted dirs and testdata itself, so the policy need not name them.
        "directoryFilters": lsp_exclude_go_directory_filters(filter),
        // It serves no pull unless told to (`offers_pull_diagnostics`).
        "pullDiagnostics": true
    })
}
