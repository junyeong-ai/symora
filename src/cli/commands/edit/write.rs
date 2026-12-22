//! Writing an edit: the checks a target passes first, an atomic
//! replacement checked against the content it was planned on, and the
//! project-wide edit lock.

use std::fs;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};

use crate::infra::file_lock::FileLock;

use super::stale_revision;

/// Maximum file size for editing (100MB)
const MAX_EDIT_FILE_SIZE: u64 = 100 * 1024 * 1024;

/// Validate a file for editing. Existence and the size cap always apply;
/// `for_write` adds the writability probe.
pub(super) fn validate_file_for_edit(path: &Path, for_write: bool) -> Result<()> {
    use crate::cli::CliInputError;

    if !path.exists() {
        anyhow::bail!(CliInputError::FileNotFound(path.to_path_buf()));
    }

    let metadata = fs::metadata(path).context("Failed to read file metadata")?;

    if metadata.len() > MAX_EDIT_FILE_SIZE {
        anyhow::bail!(CliInputError::FileTooLarge {
            size_mb: metadata.len() / (1024 * 1024),
            limit_mb: MAX_EDIT_FILE_SIZE / (1024 * 1024),
        });
    }

    if for_write && fs::OpenOptions::new().write(true).open(path).is_err() {
        anyhow::bail!(CliInputError::FileNotWritable(path.to_path_buf()));
    }

    Ok(())
}

/// The project's one edit at a time, held from resolving what to edit to the
/// last write. Standard input is read before it is taken, or a slow writer
/// keeps every other edit out; a dry run takes none.
pub(crate) fn lock_edits(root: &Path) -> Result<FileLock> {
    let state = crate::services::state_dir::create(root)?;
    match FileLock::exclusive(&state.join("edit.lock"))? {
        Some(lock) => Ok(lock),
        None => Err(stale_revision(
            "Another edit is running in this project; retry when it finishes".to_string(),
        )),
    }
}

/// Write `content` to `target` atomically: stage into a dotfile in the
/// target's directory, fsync, carry the target's permissions over, rename
/// into place, then best-effort fsync the directory to make the rename
/// durable. A crash at any point can never leave a truncated source file —
/// the worst case is an orphaned staging file, which the drop guard removes
/// on every in-process failure path. Staging next to the target (not in a
/// temp dir) keeps the rename on one filesystem, where it is atomic.
///
/// It is refused where the target no longer holds `expected`, the content the
/// edit was planned on.
pub(crate) fn write_file(target: &Path, content: &str, expected: &str) -> Result<()> {
    let target = target
        .canonicalize()
        .unwrap_or_else(|_| target.to_path_buf());
    let parent = target
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Target has no parent: {}", target.display()))?;
    let mut staging = tempfile::Builder::new()
        .prefix(".symora-edit-")
        .tempfile_in(parent)
        .with_context(|| format!("Failed to stage write: {}", target.display()))?;
    staging.write_all(content.as_bytes())?;
    if let Ok(meta) = fs::metadata(&target) {
        fs::set_permissions(staging.path(), meta.permissions())?;
    }
    staging.as_file().sync_all()?;
    if fs::read_to_string(&target)? != expected {
        anyhow::bail!(stale_revision(format!(
            "{} changed while the edit was being prepared",
            target.display()
        )));
    }
    staging
        .persist(&target)
        .with_context(|| format!("Failed to write file: {}", target.display()))?;
    if let Ok(dir) = fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_edit_lock_keeps_the_state_directory_out_of_history() {
        let root = tempfile::tempdir().unwrap();
        let _lock = lock_edits(root.path()).unwrap();
        assert!(root.path().join(".symora/.gitignore").is_file());
    }

    #[test]
    fn a_write_preserves_foreign_staging_files_and_refuses_changed_content() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("a.py");
        fs::write(&target, "original").unwrap();
        let foreign = directory
            .path()
            .join(format!(".a.py.symora-edit.{}", std::process::id()));
        fs::write(&foreign, "owned by another operation").unwrap();
        write_file(&target, "current", "original").unwrap();
        assert_eq!(
            fs::read_to_string(&foreign).unwrap(),
            "owned by another operation"
        );
        let error = write_file(&target, "replacement", "original").unwrap_err();
        assert_eq!(
            crate::cli::OutputError::from(error).code,
            crate::cli::errors::ErrorCode::Conflict
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "current");
    }

    #[test]
    fn edits_of_one_project_require_exclusive_ownership() {
        let directory = tempfile::tempdir().unwrap();
        let first = lock_edits(directory.path()).unwrap();
        assert!(lock_edits(directory.path()).is_err());
        drop(first);
        assert!(lock_edits(directory.path()).is_ok());
    }

    #[test]
    fn a_write_round_trips_content_including_crlf() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("file.rs");
        fs::write(&target, "old").unwrap();

        let content = "fn main() {}\r\nfn aux() {}\r\n";
        write_file(&target, content, "old").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), content);
    }

    #[test]
    fn a_write_leaves_no_staging_file_behind() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("file.rs");
        fs::write(&target, "old").unwrap();

        write_file(&target, "new", "old").unwrap();
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
            .collect();
        assert!(leftovers.is_empty(), "staging file leaked: {leftovers:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_write_preserves_target_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("script.sh");
        fs::write(&target, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();

        write_file(&target, "#!/bin/sh\necho hi\n", "#!/bin/sh\n").unwrap();
        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }

    #[cfg(unix)]
    #[test]
    fn a_write_edits_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.rs");
        let link = dir.path().join("link.rs");
        fs::write(&real, "old").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        write_file(&link, "new", "old").unwrap();
        // The link must still be a symlink and the real file must hold the
        // new content — a rename onto the link itself would sever it.
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&real).unwrap(), "new");
    }
}
