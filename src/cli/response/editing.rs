//! Outputs for editing-side commands (`rename`, `edit`).

use serde::Serialize;

use super::lsp::DiagnosticOutput;
use super::{LocationOutput, Section};

/// The one output shape every `edit` subcommand emits. One splice, one
/// record: symbol-targeted operations carry `target_*`; pattern
/// operations omit them.
#[derive(Debug, Serialize)]
pub struct EditOutput {
    /// Which operation ran: `replace_body`, `insert_before`,
    /// `insert_after`, `delete`, or `pattern`.
    pub operation: &'static str,
    pub file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_symbol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_kind: Option<String>,
    /// Affected line span in the original file: the replaced span for
    /// replacements, the anchor span for inserts, and for a delete every line
    /// it takes, the blank ones beside the declaration included.
    pub lines: LineRange,
    pub bytes_changed: i64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub dry_run: bool,
    /// Exact diff hunk, present on dry runs. Derived from the splice
    /// itself, so it never misreports unchanged trailing lines.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview_id: Option<String>,
    /// Where the file as edited first reads as a syntax error, when it held none
    /// before. A pattern says it once for the file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub syntax_error: Option<SyntaxErrorOutput>,
    /// `delete` only: references outside the deleted span that would
    /// dangle, at their positions in the file as the response leaves it, so
    /// an applied delete's same-file references below the span move up by
    /// the lines it removed. Present (count 0 included) whenever the check
    /// ran — absent means it could not run; `references_status` says why.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dangling_references: Option<Section<LocationOutput>>,
    /// `delete` only, and only when the reference check could not run:
    /// `unsupported` (language server lacks references) or
    /// `unavailable` (the lookup failed, or the language server reads no
    /// position as the declaration). Never paired with a list —
    /// an empty list is a real "none found", not a fallback.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub references_status: Option<&'static str>,
    /// Post-edit diagnostics for the edited file, present only when
    /// `--with-diagnostics` was passed on an applied (non-dry-run) edit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<EditDiagnostics>,
    /// Post-edit diagnostics for the edited symbol's caller files, present
    /// only when `--verify-callers` was passed on an applied symbol edit.
    /// Closes the read->edit->verify loop across the blast radius in one call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller_verification: Option<CallerVerification>,
}

#[derive(Debug, Serialize)]
pub struct SyntaxErrorOutput {
    pub line: u32,
    pub column: u32,
    /// The command that asks the language's own server: a grammar reads syntax newer than
    /// itself as an error. Absent on a dry run, which leaves nothing to ask about.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirm: Option<String>,
}

/// Diagnostics for the files that reference the edited symbol — the one-hop
/// caller set, never the transitive caller graph. The `Section` carries the
/// honest set completeness (count/showing/truncated/indexing); each file's own
/// `EditDiagnostics.status` carries its confirmation state. Every listed file's
/// diagnostics are its full list as the server last published it, not a delta
/// caused by this edit, so a pre-existing error is never misattributed to it.
#[derive(Debug, Serialize)]
pub struct CallerVerification {
    #[serde(flatten)]
    pub callers: Section<CallerFileDiagnostics>,
    /// Set only when the reference lookup could not run: `unsupported`
    /// (language server lacks references) or `unavailable` (the lookup
    /// failed, or the language server reads no position as the edited
    /// declaration). Never paired with a non-empty list — an empty `Section` under
    /// a status is "could not enumerate callers", not "no callers".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<&'static str>,
}

#[derive(Debug, Serialize)]
pub struct CallerFileDiagnostics {
    pub file: String,
    #[serde(flatten)]
    pub diagnostics: EditDiagnostics,
}

/// Post-edit diagnostics pull. `status` is always present so an empty
/// list is never mistaken for a verified-clean file:
/// `ok` (server confirmed analyzing the written content),
/// `unconfirmed` (no confirmation within the wait window),
/// `unsupported` (language server provides no diagnostics),
/// `unavailable` (the pull itself failed, so nothing was counted and `count`
/// is absent).
#[derive(Debug, Serialize)]
pub struct EditDiagnostics {
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<DiagnosticOutput>,
}

#[derive(Debug, Serialize)]
pub struct LineRange {
    pub start: u32,
    pub end: u32,
}

#[derive(Debug, Serialize)]
pub struct FileChangeOutput {
    pub file: String,
    pub edit_count: usize,
    /// The edits as diff hunks, present on dry runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}
