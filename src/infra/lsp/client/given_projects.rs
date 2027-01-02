//! Giving a server the projects a question about a file reads. Each server
//! searches those it has loaded, says nothing of the rest, and takes them its
//! own way. tsc, which takes documents, is left to the caller, who knows the
//! names to open files for.

use std::path::{Path, PathBuf};

use super::LspClient;
use super::clang_builds::CLANGD;
use super::go_workspace::GOPLS;
use crate::error::LspError;
use crate::infra::lsp::configuration::RUST_ANALYZER;
use crate::models::lsp::IndexingDegradation;

/// The projects a question about a file reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectScope {
    /// The file's own.
    Own,
    /// Every one that can use what the file declares.
    Using,
}

#[derive(Debug, Default)]
pub struct GivenProjects {
    /// The degradation of an answer given before the server has read them.
    pub waited: Option<IndexingDegradation>,
    /// The directories of the projects it was not given.
    pub left_out: Vec<PathBuf>,
}

impl LspClient {
    pub async fn give_projects(
        &self,
        file: &Path,
        scope: ProjectScope,
    ) -> Result<GivenProjects, LspError> {
        match (self.server_name().await.as_deref(), scope) {
            (Some(RUST_ANALYZER), _) => self.link_projects(file, scope).await,
            (Some(GOPLS), ProjectScope::Using) => {
                let given = self.join_modules(file).await?;
                self.open_added_packages().await?;
                Ok(given)
            }
            (Some(CLANGD), ProjectScope::Using) => self.index_builds().await,
            _ => Ok(GivenProjects::default()),
        }
    }
}
