use std::path::Path;

use anyhow::Result;
use clap::Args;
use serde::Deserialize;

use crate::cli::OutputError;
use crate::infra::hash_content;

#[derive(Args, Debug, Default, Deserialize)]
pub struct EditPreview {
    /// Preview changes without writing.
    #[arg(long)]
    #[serde(default)]
    pub dry_run: bool,

    /// Apply only the exact change identified by a previous dry-run.
    #[arg(long, conflicts_with = "dry_run")]
    pub expect_preview: Option<String>,
}

impl EditPreview {
    pub(crate) fn validate(&self) -> Result<(), OutputError> {
        if self.dry_run && self.expect_preview.is_some() {
            return Err(OutputError::invalid(
                "dry_run and expect_preview are mutually exclusive",
            ));
        }
        Ok(())
    }

    /// The preview identifies the entire staged edit, including the original
    /// bytes of every affected file. It carries no stored session state.
    pub(crate) fn check<'a>(
        &self,
        root: &Path,
        operation: &str,
        files: impl IntoIterator<Item = (&'a Path, &'a str, &'a str)>,
    ) -> Result<Option<String>> {
        if !self.dry_run && self.expect_preview.is_none() {
            return Ok(None);
        }
        let mut changes = files
            .into_iter()
            .map(|(file, before, after)| {
                Ok((
                    file.canonicalize()?,
                    hash_content(before),
                    hash_content(after),
                ))
            })
            .collect::<std::io::Result<Vec<_>>>()?;
        changes.sort_by(|left, right| left.0.cmp(&right.0));
        let changes: Vec<_> = changes
            .iter()
            .map(|(file, before, after)| (file.as_os_str().as_encoded_bytes(), before, after))
            .collect();
        let root = root.canonicalize()?;
        let framed =
            serde_json::to_string(&(root.as_os_str().as_encoded_bytes(), operation, changes))?;
        let id = format!("{:016x}", hash_content(&framed));
        if self
            .expect_preview
            .as_ref()
            .is_some_and(|expected| expected != &id)
        {
            anyhow::bail!(
                OutputError::conflict("The staged edit differs from its preview").with_hint(
                    "Run the dry run again, review the changes, and apply with its preview_id."
                )
            );
        }
        Ok(self.dry_run.then_some(id))
    }
}
