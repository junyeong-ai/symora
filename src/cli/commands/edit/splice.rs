//! The splice core: line changes planned against a file's live content,
//! and the document they are applied to.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::app::App;
use crate::cli::response::{EditOutput, LineRange, SyntaxErrorOutput};
use crate::cli::utils::shell_arg;
use crate::models::symbol::Language;

use super::EditPreview;
use super::write::{validate_file_for_edit, write_file};

pub(super) const BYTE_ORDER_MARK: &str = "\u{feff}";

/// One planned, contiguous content change in line units: `removed`
/// original lines starting at `at` are replaced by `new_lines`. Inserts
/// are the `removed == 0` case. Symbol edits reduce to this form.
#[derive(Debug)]
pub(super) struct LineSplice {
    /// 0-indexed first affected line.
    pub(super) at: usize,
    /// Number of original lines replaced.
    pub(super) removed: usize,
    pub(super) new_lines: Vec<String>,
}

impl LineSplice {
    /// `text` with the change made, the new lines ended by `eol` and every other as it is.
    /// What ends without a line ending goes on doing so.
    fn apply(&self, text: &str, eol: &str) -> String {
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        let (before, rest) = lines.split_at(self.at);
        let mut out = before.concat();
        if !self.new_lines.is_empty() && !out.is_empty() && !out.ends_with('\n') {
            out.push_str(eol);
        }
        for line in &self.new_lines {
            out.push_str(line);
            out.push_str(eol);
        }
        out.push_str(&rest[self.removed..].concat());
        if !text.ends_with('\n')
            && let Some(ended) = out.strip_suffix('\n')
        {
            out.truncate(ended.strip_suffix('\r').unwrap_or(ended).len());
        }
        out
    }

    /// Exact unified hunk derived from the splice itself — no diff walk,
    /// so an insert can never smear change markers over untouched lines.
    fn unified_hunk(&self, lines: &[String]) -> String {
        let mut out = format!(
            "@@ -{},{} +{},{} @@\n",
            self.at + 1,
            self.removed,
            self.at + 1,
            self.new_lines.len(),
        );
        for line in &lines[self.at..self.at + self.removed] {
            out.push('-');
            out.push_str(line);
            out.push('\n');
        }
        for line in &self.new_lines {
            out.push('+');
            out.push_str(line);
            out.push('\n');
        }
        out
    }
}

/// A file loaded for editing: validated up front and split into lines once.
pub(super) struct FileDocument {
    pub(super) file: PathBuf,
    pub(super) content: String,
    pub(super) lines: Vec<String>,
    /// What ends most of its lines, and so a new one.
    pub(super) eol: &'static str,
}

impl FileDocument {
    /// Existence and the size cap are always enforced; writability only
    /// when the edit will actually hit disk.
    pub(super) fn load(file: &Path, dry_run: bool) -> Result<Self> {
        validate_file_for_edit(file, !dry_run)?;
        let content = fs::read_to_string(file)
            .with_context(|| format!("Failed to read file: {}", file.display()))?;
        let lines: Vec<String> = content.lines().map(String::from).collect();
        let eol = detect_line_ending(&content);
        Ok(Self {
            file: file.to_path_buf(),
            content,
            lines,
            eol,
        })
    }

    /// Apply one splice: write (or preview) and build the typed output.
    pub(super) fn commit(
        &self,
        app: &App,
        operation: &'static str,
        splice: LineSplice,
        span: LineRange,
        target: Option<(String, String)>,
        guard: &EditPreview,
    ) -> Result<EditOutput> {
        let dry_run = guard.dry_run;
        if splice.at + splice.removed > self.lines.len() {
            anyhow::bail!(crate::cli::CliInputError::LineOutOfRange {
                line: (splice.at + splice.removed) as u32,
                total: self.lines.len(),
            });
        }

        // A byte order mark stays ahead of whatever becomes the first line.
        let text = self.content.trim_start_matches(BYTE_ORDER_MARK);
        let mark = &self.content[..self.content.len() - text.len()];
        let new_content = format!("{mark}{}", splice.apply(text, self.eol));
        let bytes_changed = new_content.len() as i64 - self.content.len() as i64;
        let preview_id = guard.check(
            app.root(),
            operation,
            [(
                self.file.as_path(),
                self.content.as_str(),
                new_content.as_str(),
            )],
        )?;

        let preview = if dry_run {
            Some(splice.unified_hunk(&self.lines))
        } else {
            write_file(&self.file, &new_content, &self.content)?;
            None
        };

        let (target_symbol, target_kind) = match target {
            Some((s, k)) => (Some(s), Some(k)),
            None => (None, None),
        };

        Ok(EditOutput {
            operation,
            file: app.output.relative_path(&self.file),
            target_symbol,
            target_kind,
            lines: span,
            bytes_changed,
            dry_run,
            preview,
            preview_id,
            syntax_error: syntax_error_made(app, &self.file, &self.content, &new_content, dry_run),
            dangling_references: None,
            references_status: None,
            diagnostics: None,
            caller_verification: None,
        })
    }
}

/// Where `after`, which `file` holds unless the edit of `before` is a dry run, first has a
/// syntax error that the edit made.
pub(super) fn syntax_error_made(
    app: &App,
    file: &Path,
    before: &str,
    after: &str,
    dry_run: bool,
) -> Option<SyntaxErrorOutput> {
    let language = Language::from_path(file);
    let (line, column) = crate::infra::ast::syntax_error_made(before, after, language)?;
    let confirm = || {
        let file = shell_arg(&app.output.relative_path(file));
        format!("symora diagnostics -- {file}")
    };
    Some(SyntaxErrorOutput {
        line,
        column,
        confirm: (!dry_run).then(confirm),
    })
}

pub(super) fn to_lines(text: &str) -> Vec<String> {
    text.lines().map(String::from).collect()
}

/// What ends most lines of `content`.
fn detect_line_ending(content: &str) -> &'static str {
    let carried = content.matches("\r\n").count();
    match 2 * carried > content.matches('\n').count() {
        true => "\r\n",
        false => "\n",
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::lines;
    use super::*;

    #[test]
    fn replace_body_splice_replaces_inclusive_span() {
        let original = "line1\nfn process() {\n    body\n}\nline5\n";
        let splice = LineSplice {
            at: 1,
            removed: 3,
            new_lines: lines(&["fn process() { new() }"]),
        };
        assert_eq!(
            splice.apply(original, "\n"),
            "line1\nfn process() { new() }\nline5\n"
        );
    }

    #[test]
    fn insert_splices_do_not_remove_lines() {
        let original = "line1\nfn process() {\n}\nline4\n";
        let before = LineSplice {
            at: 1,
            removed: 0,
            new_lines: lines(&["// hello"]),
        };
        assert_eq!(
            before.apply(original, "\n"),
            "line1\n// hello\nfn process() {\n}\nline4\n"
        );
        let after = LineSplice {
            at: 3,
            removed: 0,
            new_lines: lines(&["// trailer"]),
        };
        assert_eq!(
            after.apply(original, "\n"),
            "line1\nfn process() {\n}\n// trailer\nline4\n"
        );
    }

    #[test]
    fn a_line_no_edit_is_of_keeps_its_ending() {
        let splice = |at, removed, new: &[&str]| LineSplice {
            at,
            removed,
            new_lines: lines(new),
        };
        let original = "a\nb\r\nc\nd";
        let eol = detect_line_ending(original);
        assert_eq!((eol, detect_line_ending("a\r\nb\r\nc\n")), ("\n", "\r\n"));
        for (splice, expected) in [
            (splice(0, 1, &["x", "y"]), "x\ny\nb\r\nc\nd"),
            (splice(3, 1, &["x"]), "a\nb\r\nc\nx"),
            (splice(4, 0, &["x"]), "a\nb\r\nc\nd\nx"),
            (splice(3, 1, &[]), "a\nb\r\nc"),
            (splice(2, 2, &[]), "a\nb"),
            (splice(0, 4, &[]), ""),
        ] {
            assert_eq!(splice.apply(original, eol), expected);
        }
        assert_eq!(splice(0, 0, &["x"]).apply("", "\n"), "x");
        assert_eq!(splice(1, 0, &["x"]).apply("a\n\n", "\n"), "a\nx\n\n");
    }

    /// The hunk is derived from the splice, so an insert shows exactly
    /// the inserted lines — the positional-diff failure mode (every line
    /// after the insert marked changed) cannot occur.
    #[test]
    fn insert_hunk_contains_only_the_inserted_lines() {
        let original = lines(&["a", "b", "c", "d", "e"]);
        let splice = LineSplice {
            at: 2,
            removed: 0,
            new_lines: lines(&["x"]),
        };
        assert_eq!(splice.unified_hunk(&original), "@@ -3,0 +3,1 @@\n+x\n");
    }

    #[test]
    fn replace_hunk_lists_removed_then_added() {
        let original = lines(&["a", "old1", "old2", "d"]);
        let splice = LineSplice {
            at: 1,
            removed: 2,
            new_lines: lines(&["new"]),
        };
        assert_eq!(
            splice.unified_hunk(&original),
            "@@ -2,2 +2,1 @@\n-old1\n-old2\n+new\n"
        );
    }
}
