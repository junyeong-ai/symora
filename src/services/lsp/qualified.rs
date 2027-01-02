//! The uses of a name where the server names nothing at it.
//!
//! ty (1.5.0) leaves a name out of every answer, with nothing to say so, as an
//! attribute of a value whose type it does not know or of an instance of a generic
//! `@final` class, as a keyword of a class pattern or of `replace(order, total=0)`,
//! and in code it takes not to run, where it still finds what is written alone. It
//! says what the name is reached through all the same, as an object's class or a
//! function that is called, and that tells what the name is. tsc (7.1.2) leaves out a
//! member of a value it has no type of, as a parameter of plain JavaScript, and says
//! nothing else of it.
//!
//! Where nothing tells what the name is, as of a keyword that a call hands on, the file
//! is told of if it uses the name, or imports something its module declares: anywhere
//! else what is spelled the same may as well be of anything.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use futures::future::try_join_all;

use crate::error::LspError;
use crate::infra::ast::{
    Form, Holder, PythonModule, QualifiedName, Through, WrittenName, holder_of, identifier_at,
    imported_at, imports_by_path, may_qualify, module_export, module_name, names_of_module,
    parameter_of, qualified_at, qualified_names, taken_at, takes_any_keyword,
    words_of_module_imports, words_of_python_imports,
};
use crate::infra::file_filter::FileFilter;
use crate::infra::lsp::LspClient;
use crate::infra::lsp::protocol::LspLocation;
use crate::models::lsp::uri_to_path;
use crate::models::symbol::{Language, Location, Symbol};
use crate::services::symbols::SymbolExtractor;

use super::attributes::{member_above, member_of};
use super::beyond::{Beside, Declared, written_at};
use super::converters::convert_location;
use super::helpers::ProjectSource;
use super::position::PositionConverter;
use super::projects::{
    CONCURRENT_QUESTIONS, DEFINITION, TYPE_DEFINITION, definitions, files_matching, named_by_server,
};

/// Where typeshed declares the builtins and what they inherit.
const BUILTINS: [&str; 2] = ["stdlib/builtins.pyi", "stdlib/typing.pyi"];

/// What the name asked about is reached through.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Owner {
    Module,
    /// A class and an instance of it, or any other object.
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
    let at = &declared.at;
    let content = tokio::fs::read_to_string(&at.file).await?;
    let source = ProjectSource::of(client.root());
    let (owner, by) = match holder_of(&content, declared.language(), (at.line, at.column)) {
        Some(Holder::Module) => (Owner::Module, Some(module_name(&at.file))),
        Some(Holder::Callable(function)) => (Owner::Function, Some(function.name)),
        Some(Holder::Class(class)) => (Owner::Class, Some(class.name)),
        // What a library declares, as an array's `map`, is spelled everywhere.
        Some(Holder::Object) if source.holds(&at.file) => (Owner::Class, None),
        Some(Holder::Object | Holder::Body) | None => return Ok(beside),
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
        by: by.as_deref(),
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
        let language = declared.language();
        let reaches = move |text: &str| may_qualify(text, language, &name);
        let modules: BTreeSet<&PathBuf> = declared.places().map(|at| &at.file).collect();
        let mut related: HashSet<PathBuf> = known.iter().map(|at| uri_to_path(&at.uri)).collect();
        related.extend(modules.iter().map(|file| file.to_path_buf()));
        for module in modules {
            let mut given: BTreeSet<String> = match language {
                Language::Python => [module_name(module)].into(),
                _ => names_of_module(module).into_iter().collect(),
            };
            match owner {
                // A package may give what a module in it declares.
                Owner::Module => given.extend(packages_of(client.root(), module)),
                Owner::Class | Owner::Function => {
                    let content = tokio::fs::read_to_string(module).await?;
                    let declared = SymbolExtractor::shared().extract(module, &content, language);
                    let is_given = |symbol: &Symbol| {
                        let at = (symbol.location.line, symbol.location.column);
                        symbol.container.is_none()
                            && (language == Language::Python
                                || module_export(&content, language, [at]).is_exported)
                    };
                    let global = declared.into_iter().filter(is_given);
                    given.extend(global.map(|global| global.name));
                }
            }
            let spelled = std::slice::from_ref(&declared.name);
            let mut importing = client.importing(&given, spelled).await;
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

/// Whether `file` imports one of `names` that leads into `module`, or takes it after a
/// dot from what it imports.
async fn imports(
    client: &LspClient,
    file: &Path,
    names: &BTreeSet<String>,
    module: &Path,
) -> Result<bool, LspError> {
    let Ok(content) = tokio::fs::read_to_string(file).await else {
        return Ok(false);
    };
    let language = Language::from_path(file);
    let (words, mut places) = match language {
        Language::Python => {
            let module = PythonModule::read(&content);
            let places = module.map(|module| module.imported(names));
            (
                words_of_python_imports(file, &content, None),
                places.unwrap_or_default(),
            )
        }
        _ if imports_by_path(file, &content, module) => return Ok(true),
        _ => {
            let places = imported_at(file, &content, names);
            (words_of_module_imports(file, &content, None), places)
        }
    };
    places.extend(taken_at(&content, language, names, &words));
    for at in places {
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
    /// The name of what it is to be reached through, where that has one.
    by: Option<&'a str>,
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
        let language = Language::from_path(file);
        let mut names = qualified_names(&content, language, &self.declared.name);
        names.retain(|name| {
            let (line, column) = name.at;
            !self.known.contains(&(file.to_path_buf(), line, column))
        });
        for asked in names.chunks(CONCURRENT_QUESTIONS) {
            // What nothing names can be no use that is found, and one is enough to tell.
            if found.is_unknown && asked.iter().all(|name| name.through == Through::Unnamed) {
                break;
            }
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
        // A call may make one of its class, or call the function it is given.
        let may_take_it = self.owner == Owner::Class
            || self.by == Some("__init__")
            || name
                .beside
                .iter()
                .any(|given| Some(given.as_str()) == self.by);
        let may_be_handed_on = name.form == Form::Keyword && may_take_it;
        let named = named_by_server(client, DEFINITION, file, content, name.at).await?;
        if let Some(named) = named.first()
            && !(may_be_handed_on && is_of_a_class(named).await?)
        {
            return Ok(Reached::Other);
        }
        let led = definitions_through(client, file, content, name, &self.declared.name).await?;
        if led.iter().any(|to| self.declared.is_at(to)) {
            return Ok(Reached::Asked);
        }
        let is_by_name = self.by.is_some()
            && (name.by.as_deref() == self.by
                || self.may_be_of_callee(file, content, name).await?);
        let may_be = led.is_empty()
            && match (self.owner, name.form) {
                (Owner::Module, form) => form == Form::Attribute && is_by_name,
                (_, Form::Keyword) => {
                    is_by_name
                        || may_be_handed_on && hands_on(client, file, content, name.through).await?
                }
                (owner, _) => owner == Owner::Class,
            };
        Ok(match may_be {
            true => Reached::Unknown,
            false => Reached::Other,
        })
    }

    /// Whether the keyword `name` may be one of what is called, which hands it on in the
    /// library alone: that has the name asked about, and the server does not say what it is.
    async fn may_be_of_callee(
        &self,
        file: &Path,
        content: &str,
        name: &QualifiedName,
    ) -> Result<bool, LspError> {
        let Some(at) = name.handed_on_by else {
            return Ok(false);
        };
        if identifier_at(content, at) != self.by {
            return Ok(false);
        }
        let named = named_by_server(self.client, DEFINITION, file, content, at).await?;
        Ok(named.is_empty())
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

/// Whether a class declares what is at `at`: of a keyword, a field of what is called, or
/// a key of the `Options` that a `**rest: Unpack[Options]` takes and hands on.
async fn is_of_a_class(at: &Location) -> Result<bool, LspError> {
    let content = tokio::fs::read_to_string(&at.file).await?;
    let holder = holder_of(
        &content,
        Language::from_path(&at.file),
        (at.line, at.column),
    );
    Ok(matches!(holder, Some(Holder::Class(_))))
}

/// Whether what is called `through` may hand a keyword it does not name to what it calls
/// in turn: it takes any, or is not known. Of the builtins `dict`, its
/// `update` and `str.format` take any, and hand them to none.
async fn hands_on(
    client: &LspClient,
    file: &Path,
    content: &str,
    through: Through,
) -> Result<bool, LspError> {
    let Through::Class(called) = through else {
        return Ok(true);
    };
    let called = Box::pin(definitions(client, file, content, called)).await?;
    let is_builtin =
        |at: &&Location| (BUILTINS.iter()).any(|declaring| at.file.ends_with(declaring));
    for at in called.iter().filter(|at| !is_builtin(at)) {
        let takes_any = |at: Location| async move {
            let content = tokio::fs::read_to_string(&at.file).await?;
            Ok::<_, LspError>(takes_any_keyword(&content, (at.line, at.column)))
        };
        if takes_any(at.clone()).await? == Some(true) {
            return Ok(true);
        }
        for constructor in ["__init__", "__new__"] {
            // One may be another function by a name of its own.
            if let Some(constructor) = member_of(client, at.clone(), constructor).await?
                && takes_any(constructor.name).await? != Some(false)
            {
                return Ok(true);
            }
        }
    }
    Ok(called.is_empty())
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
