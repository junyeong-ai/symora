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
//! is told of if it uses the name, or imports something its module declares, or what an
//! object made of that comes through: anywhere else what is spelled the same may as well
//! be of anything.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures::future::try_join_all;

use crate::error::LspError;
use crate::infra::ast::{
    Form, Holder, PythonModule, QualifiedName, Through, WrittenName, attribute_at, called_with,
    hands_keywords_to, holder_of, identifier_at, is_made_of, keywords_given_by_value, module_name,
    names_called_by, parameter_of, qualified_at, qualified_names, reads_by_name, stand_ins_for,
    takes_any_keyword,
};
use crate::infra::lsp::LspClient;
use crate::infra::lsp::protocol::LspLocation;
use crate::models::lsp::uri_to_path;
use crate::models::symbol::{Language, Location};
use crate::services::source_scan::{scan, spells_identifier};

use super::attributes::{is_read_by_key, is_untyped, member_above, member_of};
use super::beyond::{Beside, Declared, written_at};
use super::converters::convert_location;
use super::helpers::ProjectSource;
use super::position::PositionConverter;
use super::projects::{
    CONCURRENT_QUESTIONS, DEFINITION, TYPE_DEFINITION, definitions, named_by_server,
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
    let place = (at.line, at.column);
    let is_python = declared.language() == Language::Python;
    let is_keyed = match attribute_at(&content, place).filter(|_| is_python) {
        Some(attribute) => {
            let class = (attribute.class.line, attribute.class.column);
            let class = Location::point(at.file.clone(), class.0, class.1);
            is_read_by_key(client, &class).await?
        }
        None => false,
    };
    let called = match called_with(&content, place).filter(|_| is_python) {
        Some(called) => names_calling(sources_spelling(client, [&called]).await, called).await,
        None => BTreeSet::new(),
    };
    let files_by_name = Files::of(client, declared, owner, known, &called).await?;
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
        called: &called,
        known: Arc::new(known),
        is_keyed,
        source: &source,
        handing_on: Mutex::default(),
    };
    let asked = question.names_in(&files_by_name).await;
    for asked in asked.chunks(CONCURRENT_QUESTIONS) {
        let asking =
            (asked.iter()).map(|names| question.ask(names, files_by_name.relation(&names.file)));
        for (names, found) in asked.iter().zip(try_join_all(asking).await?) {
            beside.uses.extend(found.uses);
            if found.is_unknown {
                beside.unread.push(names.file.clone());
            }
        }
    }
    for asked in (calls_given_by_value(client, &called).await).chunks(CONCURRENT_QUESTIONS) {
        let asking = (asked.iter()).map(|(file, calls)| question.may_be_given_in(file, calls));
        let asked = asked.iter().zip(try_join_all(asking).await?);
        let given = asked.filter(|(_, is_given)| *is_given);
        beside
            .given
            .extend(given.map(|((file, _), _)| file.clone()));
    }
    Ok(beside)
}

/// How what is declared may come to be used in a file.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Relation {
    /// The file uses it, or imports its module.
    Direct,
    /// It imports what does, or what imports that.
    Reached,
    None,
}

/// The files that reach the name through something.
struct Files {
    /// Where one may be a use that the server names nothing at.
    may_use: BTreeSet<PathBuf>,
    related: HashSet<PathBuf>,
    reached: HashSet<PathBuf>,
}

impl Files {
    fn relation(&self, file: &Path) -> Relation {
        match (self.related.contains(file), self.reached.contains(file)) {
            (true, _) => Relation::Direct,
            (_, true) => Relation::Reached,
            _ => Relation::None,
        }
    }

    async fn of(
        client: &LspClient,
        declared: &Declared,
        owner: Owner,
        known: &[LspLocation],
        called: &BTreeSet<String>,
    ) -> Result<Self, LspError> {
        let name = declared.name.clone();
        let modules: BTreeSet<&PathBuf> = declared.places().map(|at| &at.file).collect();
        let mut related: HashSet<PathBuf> = known.iter().map(|at| uri_to_path(&at.uri)).collect();
        related.extend(modules.iter().map(|file| file.to_path_buf()));
        let mut reached = HashSet::new();
        for module in modules {
            if owner == Owner::Module {
                // A package may give what a module in it declares.
                let mut given: BTreeSet<String> = [module_name(module)].into();
                given.extend(packages_of(client.root(), module));
                related.extend(client.importing(&given, std::slice::from_ref(&name)).await);
                continue;
            }
            for (file, is_direct) in client.reached_from(module, &name).await {
                match is_direct {
                    true => related.insert(file),
                    false => reached.insert(file),
                };
            }
        }
        if owner == Owner::Function {
            let calling = sources_spelling(client, called).await;
            reached.retain(|file| calling.contains(file));
        }
        let source = ProjectSource::of(client.root());
        related.retain(|file| source.holds(file));
        let mut files: BTreeSet<PathBuf> = related.union(&reached).cloned().collect();
        match owner == Owner::Class && is_read_through(client, declared).await? {
            true => files.extend(sources_spelling(client, [&declared.name]).await),
            false => files.extend(client.blind_spots(&declared.name).await),
        }
        Ok(Self {
            may_use: files,
            related,
            reached,
        })
    }
}

/// The names of the directories that hold `module`, each a package it may be
/// imported from.
pub(super) fn packages_of(root: &Path, module: &Path) -> Vec<String> {
    let within = module.strip_prefix(root).unwrap_or(module);
    let holding = within.parent().into_iter().flat_map(Path::components);
    holding
        .map(|name| name.as_os_str().to_string_lossy().into_owned())
        .collect()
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
    /// The names by which a call may give it as a keyword ([`names_calling`]).
    called: &'a BTreeSet<String>,
    known: Arc<HashSet<(PathBuf, u32, u32)>>,
    /// Whether it is a member that is read by a key too ([`is_read_by_key`]).
    is_keyed: bool,
    source: &'a ProjectSource,
    /// Of each function called, whether it hands on what has the one asked about.
    handing_on: Mutex<HashMap<(PathBuf, u32, u32), bool>>,
}

/// What a file reaches through something by the name asked about, where that is not known
/// for a use yet.
struct NamesIn {
    file: PathBuf,
    content: String,
    names: Vec<QualifiedName>,
    /// The names by which the file may call what takes it as a keyword.
    called: BTreeSet<String>,
}

#[derive(Default)]
struct Found {
    uses: Vec<LspLocation>,
    is_unknown: bool,
}

impl Question<'_> {
    /// Those in each of `files` that has any.
    async fn names_in(&self, files: &Files) -> Vec<NamesIn> {
        let (name, owner, is_keyed) = (self.declared.name.clone(), self.owner, self.is_keyed);
        let (known, called) = (Arc::clone(&self.known), self.called.clone());
        let direct = files.related.clone();
        let names_in = move |file: &Path, content: &str| {
            let language = Language::from_path(file);
            let mut names = qualified_names(content, language, &name);
            let is_text_read =
                owner == Owner::Class && (is_keyed || reads_by_name(content, language));
            let called = match called.iter().any(|name| spells_identifier(content, name)) {
                true => names_called_by(content, &called),
                false => BTreeSet::new(),
            };
            // What a file calls that imports nothing of the module takes the keyword where
            // it is the function asked about by some name, or is given that.
            let may_be_called = |name: &QualifiedName| {
                let mut named = name.by.iter().chain(&name.beside);
                direct.contains(file) || named.any(|name| called.contains(name))
            };
            names.retain(|name| {
                let (line, column) = name.at;
                let may_be_of = match (owner, name.form) {
                    (Owner::Module, form) => form == Form::Attribute,
                    (_, Form::Keyword) => may_be_called(name),
                    (Owner::Function, _) => false,
                    (Owner::Class, form) => form != Form::Text || is_text_read,
                };
                may_be_of && !known.contains(&(file.to_path_buf(), line, column))
            });
            (!names.is_empty()).then(|| NamesIn {
                file: file.to_path_buf(),
                content: content.to_string(),
                names,
                called,
            })
        };
        let scan = scan(
            files.may_use.iter().cloned().collect(),
            u64::MAX,
            crate::infra::deadline::current(),
            move |found: &mut Vec<NamesIn>, file, text| found.extend(names_in(file, text)),
        );
        let mut found: Vec<NamesIn> = scan.await.gathered.into_iter().flatten().collect();
        found.sort_by(|one, other| one.file.cmp(&other.file));
        found
    }

    async fn ask(&self, asked: &NamesIn, relation: Relation) -> Result<Found, LspError> {
        let NamesIn {
            file,
            content,
            names,
            called,
        } = asked;
        let mut found = Found::default();
        for asked in names.chunks(CONCURRENT_QUESTIONS) {
            // What nothing names can be no use that is found, and one is enough to tell.
            if found.is_unknown && asked.iter().all(|name| name.through == Through::Unnamed) {
                break;
            }
            let reached =
                (asked.iter()).map(|name| self.reach(file, content, name, relation, called));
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
                            .push(written_at(self.client, file, content, &name).await);
                    }
                    Reached::Other => {}
                    Reached::Unknown => found.is_unknown |= relation != Relation::None,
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
        relation: Relation,
        called: &BTreeSet<String>,
    ) -> Result<Reached, LspError> {
        let client = self.client;
        match name.form {
            Form::Text => return Ok(Reached::Unknown),
            Form::Key => return self.reach_by_key(file, content, name).await,
            _ => {}
        }
        let is_keyword = name.form == Form::Keyword && self.owner != Owner::Module;
        let named = named_by_server(client, DEFINITION, file, content, name.at).await?;
        if let Some(named) = named.first()
            && !(is_keyword && is_of_a_class(named).await?)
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
                (Owner::Module, form) => {
                    form == Form::Attribute
                        && (is_by_name || is_some_module(client, file, content, name).await?)
                }
                (_, Form::Keyword) => {
                    // A call may make one of its class, or call the function it is given.
                    let may_take_it = name.beside.iter().any(|given| called.contains(given))
                        || relation == Relation::Direct
                            && (self.owner == Owner::Class || self.by == Some("__init__"));
                    is_by_name
                        || may_take_it && takes_any(client, file, content, name.through).await?
                        || self.is_handed_on(file, content, name.through).await?
                }
                (owner, _) => owner == Owner::Class,
            };
        Ok(match may_be {
            true => Reached::Unknown,
            false => Reached::Other,
        })
    }

    /// What the key `name` is, of a mapping whose type may declare each.
    async fn reach_by_key(
        &self,
        file: &Path,
        content: &str,
        name: &QualifiedName,
    ) -> Result<Reached, LspError> {
        let client = self.client;
        let mut of = match name.through {
            Through::Value(at) => {
                named_by_server(client, TYPE_DEFINITION, file, content, at).await?
            }
            Through::Class(at) => definitions(client, file, content, at).await?,
            Through::Above(_) | Through::Unnamed => Vec::new(),
        };
        of.retain(|of| !is_untyped(of));
        for class in &of {
            let member = member_of(client, class.clone(), &self.declared.name).await?;
            if member.is_some_and(|member| self.declared.is_at(&member.name))
                && is_read_by_key(client, class).await?
            {
                return Ok(Reached::Asked);
            }
        }
        Ok(match self.is_keyed && of.is_empty() {
            true => Reached::Unknown,
            false => Reached::Other,
        })
    }

    /// Whether one of the `calls` of `file` may give the one asked about by a `**value`.
    async fn may_be_given_in(
        &self,
        file: &Path,
        calls: &[QualifiedName],
    ) -> Result<bool, LspError> {
        let Ok(content) = tokio::fs::read_to_string(file).await else {
            return Ok(false);
        };
        for given in calls {
            let spelled = &self.declared.name;
            let led = definitions_through(self.client, file, &content, given, spelled).await?;
            if led.iter().any(|to| self.declared.is_at(to))
                || self.is_handed_on(file, &content, given.through).await?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether what is called `through` hands the keywords it does not name on to what has
    /// the one asked about, itself or by what it calls in turn, or is a variable made of
    /// that.
    async fn is_handed_on(
        &self,
        file: &Path,
        content: &str,
        through: Through,
    ) -> Result<bool, LspError> {
        let Through::Class(called) = through else {
            return Ok(false);
        };
        for called in Box::pin(definitions(self.client, file, content, called)).await? {
            let of = (called.file.clone(), called.line, called.column);
            let known = || self.handing_on.lock().expect("functions lock poisoned");
            let told = known().get(&of).copied();
            let is_handing_on = match told {
                Some(is_handing_on) => is_handing_on,
                None => self.hands_on(called).await?,
            };
            known().insert(of, is_handing_on);
            if is_handing_on {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// [`Self::is_handed_on`] of what is declared at `called`.
    async fn hands_on(&self, called: Location) -> Result<bool, LspError> {
        let client = self.client;
        let mut pending = vec![called];
        let mut seen = HashSet::new();
        while let Some(called) = pending.pop() {
            let at = (called.line, called.column);
            if !self.source.holds(&called.file) || !seen.insert((called.file.clone(), at)) {
                continue;
            }
            let content = tokio::fs::read_to_string(&called.file).await?;
            if self.by.is_some_and(|by| is_made_of(&content, at, by)) {
                return Ok(true);
            }
            let mut functions = vec![called.clone()];
            for constructor in ["__init__", "__new__"] {
                let own = member_of(client, called.clone(), constructor).await?;
                functions.extend(own.map(|own| own.name));
            }
            for function in functions {
                let content = tokio::fs::read_to_string(&function.file).await?;
                let at = (function.line, function.column);
                if takes_any_keyword(&content, at) != Some(true) {
                    continue;
                }
                for handed_to in hands_keywords_to(&content, at) {
                    let led = definitions(client, &function.file, &content, handed_to);
                    for to in Box::pin(led).await? {
                        let given = argument_of(client, to.clone(), &self.declared.name).await?;
                        if given.is_some_and(|given| self.declared.is_at(&given)) {
                            return Ok(true);
                        }
                        pending.push(to);
                    }
                }
            }
        }
        Ok(false)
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

/// The names by which a file may call what is `called`: that, and what stands for it in
/// one of the `files` that spell it ([`stand_ins_for`]).
pub(super) async fn names_calling(
    files: impl IntoIterator<Item = PathBuf>,
    called: String,
) -> BTreeSet<String> {
    let name = called.clone();
    let stand_ins = scan(
        files.into_iter().collect(),
        u64::MAX,
        crate::infra::deadline::current(),
        move |found: &mut Vec<String>, _, text| found.extend(stand_ins_for(text, &name)),
    );
    let stand_ins = stand_ins.await.gathered.into_iter().flatten();
    stand_ins.chain([called]).collect()
}

/// The Python files that may spell one of `names`.
async fn sources_spelling(
    client: &LspClient,
    names: impl IntoIterator<Item = &String>,
) -> BTreeSet<PathBuf> {
    let mut files = BTreeSet::new();
    for name in names {
        files.extend(client.spelling(&[name]).await);
    }
    files.retain(|file| Language::from_path(file) == Language::Python);
    files
}

/// The calls in each file that may give one of `called` keywords by a `**value`.
async fn calls_given_by_value(
    client: &LspClient,
    called: &BTreeSet<String>,
) -> Vec<(PathBuf, Vec<QualifiedName>)> {
    let names = called.clone();
    let calls = scan(
        sources_spelling(client, called).await.into_iter().collect(),
        u64::MAX,
        crate::infra::deadline::current(),
        move |found: &mut Vec<_>, file, text| {
            let calls = keywords_given_by_value(text, &names);
            if !calls.is_empty() {
                found.push((file.to_path_buf(), calls));
            }
        },
    );
    let mut calls: Vec<_> = calls.await.gathered.into_iter().flatten().collect();
    calls.sort_by(|(one, _), (other, _)| one.cmp(other));
    calls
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
            (_, Form::Key) if !is_read_by_key(client, &to).await? => None,
            _ => member_of(client, to, spelled).await?.map(|m| m.name),
        });
    }
    // A variable is called by the function it holds.
    if let (Through::Class(at), Form::Keyword) = (name.through, name.form)
        && found.is_empty()
    {
        for to in named_by_server(client, TYPE_DEFINITION, file, content, at).await? {
            found.extend(argument_of(client, to, spelled).await?);
        }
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

/// Whether `name` is reached through a module of which the server does not say which it is,
/// as `sys.modules["shop"]`.
async fn is_some_module(
    client: &LspClient,
    file: &Path,
    content: &str,
    name: &QualifiedName,
) -> Result<bool, LspError> {
    let Through::Value(at) = name.through else {
        return Ok(false);
    };
    let of = named_by_server(client, TYPE_DEFINITION, file, content, at).await?;
    Ok((of.iter()).any(|of| of.file.ends_with("stdlib/types.pyi")))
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

/// Whether what is called `through` takes a keyword it does not name, which it may hand to
/// what it calls in turn, or is not known. Of the builtins `dict`, its `update` and
/// `str.format` take any, and hand them to none.
async fn takes_any(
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
