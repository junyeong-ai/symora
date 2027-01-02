//! The uses of a Python name where ty names nothing at it.
//!
//! ty (1.5.0) leaves a name out of every answer, with nothing to say so, as an
//! attribute of a value whose type it does not know or of an instance of a generic
//! `@final` class, as a keyword of a class pattern or of `replace(order, total=0)`,
//! and in code it takes not to run, where it still finds what is written alone. It
//! says what the name is reached through all the same, as an object's class or a
//! function that is called, and that tells what the name is. Where it does not, the
//! file is told of if it uses the name, or imports something its module declares:
//! anywhere else what is spelled the same may as well be of anything.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use futures::future::try_join_all;

use crate::error::LspError;
use crate::infra::ast::{
    Form, Holder, PythonModule, QualifiedName, Through, WrittenName, holder_of, identifier_at,
    may_qualify, parameter_of, qualified_at, qualified_names,
};
use crate::infra::file_filter::FileFilter;
use crate::infra::lsp::LspClient;
use crate::infra::lsp::protocol::LspLocation;
use crate::models::lsp::uri_to_path;
use crate::models::symbol::{Language, Location};

use super::attributes::{member_above, member_of};
use super::beyond::{Beside, Declared, written_at};
use super::converters::convert_location;
use super::helpers::ProjectSource;
use super::position::PositionConverter;
use super::projects::{
    CONCURRENT_QUESTIONS, DEFINITION, TYPE_DEFINITION, definitions, files_matching, named_by_server,
};

/// What the name asked about is reached through.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Owner {
    Module,
    /// A class, and an instance of it.
    Class,
    /// A function, whose parameter it is.
    Function,
}

/// What a name that the server names nothing at is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reached {
    Asked,
    Other,
    Unknown,
}

/// The uses of what `declared` declares that `known` lacks, and the files that may
/// hold another.
pub(super) async fn uses_by_qualifier(
    client: &LspClient,
    declared: &Declared,
    known: &[LspLocation],
) -> Result<Beside, LspError> {
    let mut beside = Beside::default();
    if declared.language() != Language::Python {
        return Ok(beside);
    }
    let at = &declared.at;
    let content = tokio::fs::read_to_string(&at.file).await?;
    let (owner, by) = match holder_of(&content, at.line, at.column) {
        Some(Holder::Module) => (Owner::Module, module_name(&at.file)),
        Some(Holder::Callable(function)) => (Owner::Function, function.name),
        Some(Holder::Class(class)) => (Owner::Class, class.name),
        Some(Holder::Body) | None => return Ok(beside),
    };
    let files = Files::of(client, declared, owner, known).await?;
    let encoding = client.position_encoding().await;
    let mut converter = PositionConverter::new(encoding);
    let known: HashSet<(PathBuf, u32, u32)> = (known.iter())
        .map(|at| convert_location(at, &mut converter))
        .map(|at| (at.file, at.line, at.column))
        .collect();
    let question = Question {
        client,
        declared,
        owner,
        by: &by,
        known: &known,
    };
    for asked in files.may_use.chunks(CONCURRENT_QUESTIONS) {
        let found = try_join_all(asked.iter().map(|file| question.ask_in(file))).await?;
        for (file, found) in asked.iter().zip(found) {
            beside.uses.extend(found.uses);
            if found.is_unknown && files.related.contains(file) {
                beside.unread.push(file.clone());
            }
        }
    }
    Ok(beside)
}

/// The name a module is imported by.
fn module_name(file: &Path) -> String {
    let stem = file.file_stem().unwrap_or_default();
    let named = match stem == "__init__" {
        true => file.parent().and_then(Path::file_name).unwrap_or_default(),
        false => stem,
    };
    named.to_string_lossy().into_owned()
}

/// The files that reach the name through something.
#[derive(Default)]
struct Files {
    /// Where one may be a use that the server names nothing at.
    may_use: Vec<PathBuf>,
    /// Those of them that use it or import something its module declares.
    related: HashSet<PathBuf>,
}

impl Files {
    async fn of(
        client: &LspClient,
        declared: &Declared,
        owner: Owner,
        known: &[LspLocation],
    ) -> Result<Self, LspError> {
        let name = declared.name.clone();
        let reaches = move |text: &str| may_qualify(text, &name);
        let modules: BTreeSet<&PathBuf> = declared.places().map(|at| &at.file).collect();
        let mut related: HashSet<PathBuf> = known.iter().map(|at| uri_to_path(&at.uri)).collect();
        related.extend(modules.iter().map(|file| file.to_path_buf()));
        for module in modules {
            let content = tokio::fs::read_to_string(module).await?;
            let mut given = BTreeSet::from([module_name(module)]);
            match owner {
                // A package may give what a module in it declares.
                Owner::Module => given.extend(packages_of(client.root(), module)),
                Owner::Class | Owner::Function => {
                    let module = PythonModule::read(&content);
                    let declared = module.iter().flat_map(PythonModule::declared);
                    given.extend(declared.map(str::to_string));
                }
            }
            let mut importing = client.importing(&given).await;
            importing.retain(|file| !related.contains(file));
            let importing = files_matching(&importing, reaches.clone()).await;
            for asked in importing.chunks(CONCURRENT_QUESTIONS) {
                let asking = asked.iter().map(|file| async {
                    Ok::<_, LspError>(
                        owner == Owner::Module || imports(client, file, &given, module).await?,
                    )
                });
                let asked = asked.iter().zip(try_join_all(asking).await?);
                related.extend(asked.filter(|(_, is)| *is).map(|(file, _)| file.clone()));
            }
        }
        let source = ProjectSource::of(client.root());
        related.retain(|file| source.holds(file));
        let mut files: BTreeSet<PathBuf> = related.iter().cloned().collect();
        match owner == Owner::Class && is_read_through(client, declared).await? {
            true => files.extend(
                FileFilter::new(client.root())
                    .discover_files(Language::Python.extensions())
                    .files,
            ),
            false => files.extend(client.blind_spots(&declared.name).await),
        }
        let files: Vec<PathBuf> = files.into_iter().collect();
        Ok(Self {
            may_use: files_matching(&files, reaches).await,
            related,
        })
    }
}

/// The names of the directories that hold `module`, each a package it may be
/// imported from.
fn packages_of(root: &Path, module: &Path) -> Vec<String> {
    let within = module.strip_prefix(root).unwrap_or(module);
    let holding = within.parent().into_iter().flat_map(Path::components);
    holding
        .map(|name| name.as_os_str().to_string_lossy().into_owned())
        .collect()
}

/// Whether an import of `file` names one of `names` that leads into `module`.
async fn imports(
    client: &LspClient,
    file: &Path,
    names: &BTreeSet<String>,
    module: &Path,
) -> Result<bool, LspError> {
    let Ok(content) = tokio::fs::read_to_string(file).await else {
        return Ok(false);
    };
    let places = PythonModule::read(&content).map(|module| module.imported(names));
    for at in places.unwrap_or_default() {
        let named = named_by_server(client, DEFINITION, file, &content, at).await?;
        if named.iter().any(|to| to.file == module) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether an instance of a generic `@final` class has the attribute `declared` is:
/// then any file may use it with the server naming nothing.
async fn is_read_through(client: &LspClient, declared: &Declared) -> Result<bool, LspError> {
    for asked in (client.final_generic_classes().await).chunks(CONCURRENT_QUESTIONS) {
        let members = (asked.iter()).map(|class| member_of(client, class.clone(), &declared.name));
        let mut members = try_join_all(members).await?.into_iter().flatten();
        if members.any(|member| declared.is_at(&member.name)) {
            return Ok(true);
        }
    }
    Ok(false)
}

struct Question<'a> {
    client: &'a LspClient,
    declared: &'a Declared,
    owner: Owner,
    /// The name of what it is to be reached through.
    by: &'a str,
    known: &'a HashSet<(PathBuf, u32, u32)>,
}

#[derive(Default)]
struct Found {
    uses: Vec<LspLocation>,
    is_unknown: bool,
}

impl Question<'_> {
    async fn ask_in(&self, file: &Path) -> Result<Found, LspError> {
        let mut found = Found::default();
        let Ok(content) = tokio::fs::read_to_string(file).await else {
            return Ok(found);
        };
        let mut names = qualified_names(&content, &self.declared.name);
        names.retain(|name| {
            let (line, column) = name.at;
            !self.known.contains(&(file.to_path_buf(), line, column))
        });
        for asked in names.chunks(CONCURRENT_QUESTIONS) {
            let reached = asked.iter().map(|name| self.reach(file, &content, name));
            for (name, reached) in asked.iter().zip(try_join_all(reached).await?) {
                match reached {
                    Reached::Asked => {
                        let name = WrittenName {
                            name: self.declared.name.clone(),
                            line: name.at.0,
                            column: name.at.1,
                        };
                        found
                            .uses
                            .push(written_at(self.client, file, &content, &name).await);
                    }
                    Reached::Other => {}
                    Reached::Unknown => found.is_unknown = true,
                }
            }
        }
        Ok(found)
    }

    async fn reach(
        &self,
        file: &Path,
        content: &str,
        name: &QualifiedName,
    ) -> Result<Reached, LspError> {
        let client = self.client;
        let named = named_by_server(client, DEFINITION, file, content, name.at).await?;
        if !named.is_empty() {
            return Ok(Reached::Other);
        }
        let led = definitions_through(client, file, content, name, &self.declared.name).await?;
        if led.iter().any(|to| self.declared.is_at(to)) {
            return Ok(Reached::Asked);
        }
        let is_by_name = name.by.as_deref() == Some(self.by);
        let may_be = match self.owner {
            Owner::Class => name.form != Form::Keyword || is_by_name,
            Owner::Module => name.form == Form::Attribute && is_by_name,
            Owner::Function => name.form == Form::Keyword && is_by_name,
        };
        Ok(match led.is_empty() && may_be {
            true => Reached::Unknown,
            false => Reached::Other,
        })
    }
}

/// The declarations that `name`, spelled `spelled`, may be of: one for each thing
/// that what it is reached through may be.
async fn definitions_through(
    client: &LspClient,
    file: &Path,
    content: &str,
    name: &QualifiedName,
    spelled: &str,
) -> Result<Vec<Location>, LspError> {
    // What it is reached through may be reached through something itself.
    let led_from = |at| Box::pin(definitions(client, file, content, at));
    let led = match name.through {
        Through::Value(at) => named_by_server(client, TYPE_DEFINITION, file, content, at).await?,
        Through::Class(at) | Through::Above(at) => led_from(at).await?,
        Through::Unnamed => Vec::new(),
    };
    let mut found = Vec::new();
    for to in led {
        found.extend(match (name.through, name.form) {
            (Through::Above(_), _) => member_above(client, &to, spelled).await?.map(|m| m.name),
            (_, Form::Keyword) => argument_of(client, to, spelled).await?,
            _ => member_of(client, to, spelled).await?.map(|m| m.name),
        });
    }
    if let Through::Value(at) = name.through
        && found.is_empty()
    {
        for to in led_from(at).await? {
            found.extend(global_of(client, &to, name.by.as_deref(), spelled).await?);
        }
    }
    Ok(found)
}

/// What the keyword `name` is in a call of what is declared at `called`: a parameter
/// of a function or of a class's `__init__`, and a field where the class has none, as
/// of a dataclass. What an `__init__` hands on is not followed.
async fn argument_of(
    client: &LspClient,
    called: Location,
    name: &str,
) -> Result<Option<Location>, LspError> {
    let parameter = |at: Location| async move {
        let content = tokio::fs::read_to_string(&at.file).await?;
        let found = parameter_of(&content, (at.line, at.column), name);
        Ok::<_, LspError>(found.map(|name| Location::point(at.file, name.line, name.column)))
    };
    if let Some(found) = parameter(called.clone()).await? {
        return Ok(Some(found));
    }
    match member_of(client, called.clone(), "__init__").await? {
        Some(init) => parameter(init.name).await,
        None => Ok(member_of(client, called, name)
            .await?
            .map(|member| member.name)),
    }
}

/// The global `name` of the module at `module`, which the server gives by the first
/// place of its file; `by` is what it is called where it is asked about, and a
/// variable so named is no module.
async fn global_of(
    client: &LspClient,
    module: &Location,
    by: Option<&str>,
    name: &str,
) -> Result<Option<Location>, LspError> {
    if (module.line, module.column) != (1, 1) {
        return Ok(None);
    }
    let Ok(content) = tokio::fs::read_to_string(&module.file).await else {
        return Ok(None);
    };
    let at = PythonModule::read(&content)
        .filter(|module| module.globals_at([(1, 1)]).first().copied() != by)
        .and_then(|module| module.place_of(name));
    let Some(at) = at else {
        return Ok(None);
    };
    let named = named_by_server(client, DEFINITION, &module.file, &content, at).await?;
    Ok(named.into_iter().next())
}

/// The definitions of a name that the server names none of, by what it is reached
/// through.
pub(super) async fn definitions_by_qualifier(
    client: &LspClient,
    file: &Path,
    content: &str,
    at: (u32, u32),
) -> Result<Vec<LspLocation>, LspError> {
    let mut definitions = Vec::new();
    if Language::from_path(file) == Language::Python
        && let Some(spelled) = identifier_at(content, at)
        && let Some(name) = qualified_at(content, at)
    {
        for at in definitions_through(client, file, content, &name, spelled).await? {
            let declaring = tokio::fs::read_to_string(&at.file).await?;
            let name = WrittenName {
                name: spelled.to_string(),
                line: at.line,
                column: at.column,
            };
            definitions.push(written_at(client, &at.file, &declaring, &name).await);
        }
    }
    Ok(definitions)
}
