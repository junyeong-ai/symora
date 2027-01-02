use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::symbol::{Location, SymbolKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Position {
    pub line: u32,
    pub character: u32,
}

/// Why a result set may be an incomplete lower bound.
///
/// Surfaced on `refs` / `callers` / `callees` / `impact` so an agent can
/// distinguish "few results" from "not everything was searched". Absence
/// means no readiness degradation; source and coverage limits still apply.
///
/// Ordered by what a retry can still recover, so an answer drawn from several
/// queries carries the greatest of their markers: a timed-out part may yet
/// settle, which an unconfirmed one beside it does not change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexingDegradation {
    /// Workspace readiness was not confirmed throughout the query.
    Unconfirmed,
    /// Files that may hold an answer were not searched for it ([`LeftOut`]).
    /// Results are a lower bound that no retry raises.
    Partial,
    /// The workspace-indexing wait hit its budget; results are a lower
    /// bound. Retrying after the server warms up may return more.
    TimedOut,
}

impl IndexingDegradation {
    /// The single wire spelling, shared by serde and by the prose that
    /// names the marker in a refusal.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TimedOut => "timed_out",
            Self::Partial => "partial",
            Self::Unconfirmed => "unconfirmed",
        }
    }
}

/// A workspace-dependent result qualified by readiness throughout its query.
/// A later completion cannot certify an earlier result, and workspace work
/// that starts during the query invalidates its initial confirmation.
#[derive(Debug, Clone, Default)]
pub struct Indexed<T> {
    pub data: T,
    /// `Some` when the query ran under degraded workspace indexing —
    /// `data` is then a lower bound, not a complete enumeration.
    pub indexing: Option<IndexingDegradation>,
    /// The files that keep uses out of `data`, for an answer about a symbol's.
    pub left_out: Vec<LeftOut>,
}

/// Files that may use a symbol, or do, and whose uses an answer about it does
/// not count.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LeftOut {
    pub files: Vec<std::path::PathBuf>,
    pub cause: LeftOutCause,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeftOutCause {
    /// The server was not given them or their project.
    NotGiven,
    /// They import the package by a name that leads to nothing from there.
    Unresolved { package: String },
    /// They import the package by a name that leads to another copy of it.
    Copied { package: String, directory: PathBuf },
    /// They import a declaration the package was built to, and the server
    /// counts their uses there.
    Built {
        declaration: crate::models::symbol::Location,
    },
    /// They spell the name where the server names nothing.
    Unread,
    /// They call what takes the name as a keyword, or hands it on, with a `**value`.
    Given,
    /// They write the path to it in a string, or are no source and write it.
    Written,
    /// The server names uses in them, and they are not the project's source:
    /// its ignore rules leave them out, or they lie outside its root.
    NotSource,
    /// They may use the symbol, and lie outside the root in the repository whose top
    /// directory is `top`, where a command that counts them runs.
    OutsideRoot { top: PathBuf },
}

impl LeftOutCause {
    /// Whether the files were not searched, which `indexing` says. Of the others the
    /// server said what it had to say.
    pub fn is_partial(&self) -> bool {
        !matches!(
            self,
            Self::Unread | Self::Given | Self::Written | Self::NotSource
        )
    }
}

impl<T> Indexed<T> {
    pub fn new(data: T, indexing: Option<IndexingDegradation>) -> Self {
        Self {
            data,
            indexing,
            left_out: Vec::new(),
        }
    }

    /// A result whose computation did not depend on workspace indexing
    /// (or that was verified complete).
    pub fn complete(data: T) -> Self {
        Self::new(data, None)
    }

    pub fn leaving_out(mut self, left_out: Vec<LeftOut>) -> Self {
        if left_out.iter().any(|part| part.cause.is_partial()) {
            self.indexing = self.indexing.max(Some(IndexingDegradation::Partial));
        }
        self.left_out = left_out;
        self
    }
}

impl Position {
    pub fn new(line: u32, character: u32) -> Self {
        Self { line, character }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Range {
    pub start: Position,
    pub end: Position,
}

/// A `textDocument/definition` answer: the target declaration, whether
/// the server said the queried token IS its own definition — the target
/// lies inside the origin token it identified at the query position
/// (`LocationLink.originSelectionRange`), or, for a server answering plain
/// `Location`s, exactly at the queried position — and every definition the
/// server named. A self-definition names no other position (a declaration
/// keyword — rust-analyzer's `fn` — or a binding queried at its own
/// declaration), so readers treat it exactly as they treat "no definition".
#[derive(Debug, Clone)]
pub struct Definition {
    pub location: crate::models::symbol::Location,
    pub is_self: bool,
    /// Every definition the server named, in its order, `location` among
    /// them. A server names each declaration of a symbol declared more than
    /// once: ty each `@overload` stub of a function and each accessor
    /// of a property.
    pub candidates: Vec<crate::models::symbol::Location>,
}

impl Range {
    pub fn new(start: Position, end: Position) -> Self {
        Self { start, end }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextEdit {
    pub range: Range,
    pub new_text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HoverInfo {
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub range: Option<Location>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrepareRenameResult {
    pub placeholder: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RenameResult {
    pub changes: Vec<FileChangeWithEdits>,
}

impl RenameResult {
    /// Whether an edit starts where `declared` does.
    pub fn edits(&self, declared: &Location) -> bool {
        let at = (declared.line, declared.column);
        self.changes
            .iter()
            .filter(|change| change.file == declared.file)
            .flat_map(|change| &change.edits)
            .map(|edit| &edit.range.start)
            .any(|start| (start.line + 1, start.character + 1) == at)
    }

    /// Add the edits of `more` this does not hold. Those read from another
    /// revision of a file stay apart, which refuses the whole when applied.
    pub fn add(&mut self, more: Self) {
        for change in more.changes {
            let known = self.changes.iter_mut().find(|known| {
                (&known.file, known.expected_hash) == (&change.file, change.expected_hash)
            });
            let Some(known) = known else {
                self.changes.push(change);
                continue;
            };
            for edit in change.edits {
                if !known.edits.iter().any(|known| known.range == edit.range) {
                    known.edits.push(edit);
                }
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallHierarchyItem {
    pub name: String,
    pub kind: SymbolKind,
    pub location: Location,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_site: Option<Location>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileChangeWithEdits {
    pub file: PathBuf,
    pub edits: Vec<TextEdit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_hash: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct FindSymbolsOptions {
    pub include_body: bool,
    pub depth: u32,
}

impl Default for FindSymbolsOptions {
    fn default() -> Self {
        Self {
            include_body: false,
            depth: u32::MAX,
        }
    }
}

impl FindSymbolsOptions {
    pub fn with_body(mut self) -> Self {
        self.include_body = true;
        self
    }

    pub fn with_depth(mut self, depth: u32) -> Self {
        self.depth = depth;
        self
    }
}

pub fn path_to_uri(path: &Path) -> String {
    let abs_path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };

    let path_str = abs_path.to_string_lossy();
    let encoded: String = path_str
        .chars()
        .map(|c| match c {
            '/' | ':' | '.' | '-' | '_' | '~' => c.to_string(),
            c if c.is_ascii_alphanumeric() => c.to_string(),
            c => {
                let mut buf = [0u8; 4];
                c.encode_utf8(&mut buf)
                    .bytes()
                    .map(|b| format!("%{:02X}", b))
                    .collect()
            }
        })
        .collect();

    format!("file://{encoded}")
}

pub fn uri_to_path(uri: &str) -> PathBuf {
    let path = match uri.strip_prefix("file://") {
        Some(p) => p,
        None => {
            tracing::warn!("Invalid file URI (missing file:// prefix): {}", uri);
            return PathBuf::from(uri);
        }
    };

    // Windows: file:///C:/path → C:/path (strip leading /)
    #[cfg(windows)]
    let path = path.strip_prefix('/').unwrap_or(path);

    PathBuf::from(percent_decode(path))
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut result = Vec::with_capacity(bytes.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2]))
        {
            result.push((h << 4) | l);
            i += 3;
            continue;
        }
        result.push(bytes[i]);
        i += 1;
    }

    String::from_utf8_lossy(&result).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The order is the merge rule, and derived from declaration order, so a
    /// reshuffled enum would silently hide a timeout behind its neighbour.
    #[test]
    fn a_merged_answer_keeps_the_marker_a_retry_can_still_settle() {
        let markers = [
            None,
            Some(IndexingDegradation::TimedOut),
            Some(IndexingDegradation::Unconfirmed),
        ];
        assert_eq!(
            markers.into_iter().flatten().max(),
            Some(IndexingDegradation::TimedOut)
        );
        assert_eq!(
            None.max(Some(IndexingDegradation::Unconfirmed)),
            Some(IndexingDegradation::Unconfirmed)
        );
    }

    #[test]
    fn test_uri_roundtrip_simple() {
        let path = PathBuf::from("/test/file.rs");
        let uri = path_to_uri(&path);
        let back = uri_to_path(&uri);
        assert_eq!(back, path);
    }

    #[test]
    fn test_uri_with_spaces() {
        let path = PathBuf::from("/path with spaces/file.rs");
        let uri = path_to_uri(&path);
        assert!(uri.contains("%20"));
        let back = uri_to_path(&uri);
        assert_eq!(back, path);
    }

    #[test]
    fn test_uri_with_unicode() {
        let path = PathBuf::from("/tmp/한글_테스트.rs");
        let uri = path_to_uri(&path);
        let back = uri_to_path(&uri);
        assert_eq!(back, path);
    }

    #[test]
    fn test_percent_decode() {
        assert_eq!(percent_decode("hello%20world"), "hello world");
        assert_eq!(percent_decode("test%2Fpath"), "test/path");
        assert_eq!(percent_decode("normal"), "normal");
        // Malformed sequences: bytes should be preserved, not lost
        assert_eq!(percent_decode("%GG"), "%GG");
        assert_eq!(percent_decode("a%2"), "a%2");
        assert_eq!(percent_decode("a%"), "a%");
    }
}
