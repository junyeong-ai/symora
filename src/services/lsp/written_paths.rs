//! The files that write the path to what is declared where a program may follow it: a
//! Python string, as `patch("shop.orders.make")`, and a file that is no source, as
//! `pyproject.toml` names an entry point. What a program does with text is not known, so
//! they are told of and not counted.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use crate::error::LspError;
use crate::infra::ast::{Holder, PythonModule, attribute_at, holder_of, leads_to, module_name};
use crate::infra::lsp::LspClient;
use crate::infra::lsp::protocol::LspLocation;
use crate::models::lsp::{LeftOut, LeftOutCause};
use crate::models::symbol::{Language, Location};
use crate::services::source_scan::scan;

use super::beyond::Declared;
use super::converters::convert_location;
use super::position::PositionConverter;
use super::qualified::packages_of;

/// A path by which a program may come to a declaration.
pub(super) struct WrittenPath {
    name: String,
    /// What holds it: its module and the packages above that, or its class.
    holders: BTreeSet<String>,
}

impl WrittenPath {
    /// That to `name`, which Python declares at `places` below `root`.
    pub async fn to<'a>(
        name: &str,
        places: impl Iterator<Item = &'a Location>,
        root: &Path,
    ) -> Result<Self, LspError> {
        let mut holders = BTreeSet::new();
        for at in places {
            let content = tokio::fs::read_to_string(&at.file).await?;
            let place = (at.line, at.column);
            match holder_of(&content, Language::Python, place) {
                Some(Holder::Module) => {
                    holders.insert(module_name(&at.file));
                    holders.extend(packages_of(root, &at.file));
                }
                Some(Holder::Class(_)) => {
                    holders.extend(attribute_at(&content, place).map(|a| a.class.name));
                }
                _ => {}
            }
        }
        Ok(Self {
            name: name.to_string(),
            holders,
        })
    }

    /// The words of which a file that writes it spells each, for one of its holders.
    pub fn words(&self) -> impl Iterator<Item = [&str; 2]> {
        (self.holders.iter()).map(|holder| [self.name.as_str(), holder.as_str()])
    }

    /// Those of `files` that write it, beside the uses that are `counted`.
    pub async fn written_in(
        self,
        files: BTreeSet<PathBuf>,
        counted: HashSet<(PathBuf, u32, u32)>,
    ) -> Vec<PathBuf> {
        let Self { name, holders } = self;
        let quoted = ['"', '\''].map(|quote| format!("{quote}{name}{quote}"));
        let writes = move |file: &Path, text: &str| {
            let is_written = leads_to(text, &name, &holders);
            if Language::from_path(file) != Language::Python {
                return is_written;
            }
            let is_counted = |(line, column)| counted.contains(&(file.to_path_buf(), line, column));
            (is_written || quoted.iter().any(|name| text.contains(name)))
                && PythonModule::read(text)
                    .is_some_and(|module| module.writes_path(&name, &holders, is_counted))
        };
        let scan = scan(
            files.into_iter().collect(),
            u64::MAX,
            crate::infra::deadline::current(),
            move |found: &mut Vec<PathBuf>, file, text| {
                if writes(file, text) {
                    found.push(file.to_path_buf());
                }
            },
        );
        let mut files: Vec<PathBuf> = scan.await.gathered.into_iter().flatten().collect();
        files.sort();
        files
    }
}

/// The files below the client's root that write the path to what is declared, beside the
/// `known` uses of it.
pub(super) async fn writing_path(
    client: &LspClient,
    declared: &Declared,
    known: &[LspLocation],
) -> Result<Option<LeftOut>, LspError> {
    if declared.language() != Language::Python {
        return Ok(None);
    }
    let path = WrittenPath::to(&declared.name, declared.places(), client.root()).await?;
    let mut spelling = BTreeSet::new();
    for words in path.words() {
        spelling.extend(client.spelling(&words).await);
    }
    let mut converter = PositionConverter::new(client.position_encoding().await);
    let known = (known.iter()).map(|at| convert_location(at, &mut converter));
    let counted = known.map(|at| (at.file, at.line, at.column)).collect();
    let files = path.written_in(spelling, counted).await;
    Ok((!files.is_empty()).then_some(LeftOut {
        files,
        cause: LeftOutCause::Written,
    }))
}
