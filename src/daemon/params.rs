use serde::Deserialize;

fn default_depth() -> u32 {
    u32::MAX
}

#[derive(Debug, Deserialize)]
pub(crate) struct PositionParams {
    pub file: String,
    pub line: u32,
    pub column: u32,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ProjectParams {
    pub project: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct FileParams {
    pub file: String,
    #[serde(default)]
    pub body: bool,
    #[serde(default = "default_depth")]
    pub depth: u32,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RenameParams {
    pub file: String,
    pub line: u32,
    pub column: u32,
    pub new_name: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WorkspaceSymbolParams {
    pub query: String,
    pub language: Option<String>,
}

/// A batch of files symora just wrote, so a rename costs one request, not
/// one per file.
#[derive(Debug, Deserialize)]
pub(crate) struct EditedFilesParams {
    pub files: Vec<String>,
}
