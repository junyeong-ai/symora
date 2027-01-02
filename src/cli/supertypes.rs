//! The uses of a member its own references leave out: those made through a
//! supertype.
//!
//! A language server attributes a use to the declaration its receiver's type
//! holds. A call of `save` on a value typed as the trait, base class or
//! Protocol `Saver` is a reference to `Saver/save`, and to no implementation
//! of it, though it runs one. An implementation's references and callers are
//! then short of every such use, with nothing in the server's answer to say
//! so. They are not added to the count, since which implementation a use runs
//! is not known; the answer names the declarations that hold them instead.
//!
//! A supertype the declaration names is resolved through the language server,
//! and so is each one above it. A Python Protocol is satisfied without being
//! named, so the project's Protocols are read too, and one is given where the
//! class holds every member it asks for, or where a base that could not be
//! followed may hold the rest. Go's and TypeScript's interfaces are satisfied
//! the same way and are not read, nor is a Protocol declared outside the
//! project; [`crate::infra::ast::supertypes`] says which languages are.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use tokio::sync::OnceCell;

use crate::cli::OutputError;
use crate::cli::analysis::{LocationAnalysis, runs_through_its_type};
use crate::cli::response::LocationOutput;
use crate::cli::response::disclosure::name_some;
use crate::cli::utils::{find_named_at_position, shell_arg};
use crate::error::LspError;
use crate::infra::ast::{
    NamedSupertypes, PythonProtocol, attribute_at, attribute_of, identifier_at, python_protocols,
    supertypes_of_member, supertypes_of_type,
};
use crate::infra::file_filter::FileFilter;
use crate::models::lsp::FindSymbolsOptions;
use crate::models::symbol::{Language, Location, Symbol};
use crate::services::lsp::LspService;

/// A supertype's own declaration of a member, which holds the uses made
/// through that type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SupertypeMember {
    /// The type's name and the member's, `Saver/save`.
    path: String,
    pub(crate) location: Location,
    /// A Protocol the member's class does not name, which it satisfies as far
    /// as member names tell.
    pub(crate) unnamed: bool,
}

/// The supertypes' own declarations of a member.
#[derive(Default)]
pub(crate) struct Above {
    pub(crate) members: Vec<SupertypeMember>,
    /// What kept the supertypes from being read whole.
    pub(crate) unread: Option<String>,
}

/// What an answer gives of a member's uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Given {
    References,
    Callers,
    ReferencesAndCallers,
}

impl Given {
    /// Which part leaves out the uses made through a supertype; `None` where the
    /// language's server counts them among the member's own, as tsc and clangd do.
    fn short(self, language: Language) -> Option<&'static str> {
        if matches!(
            language,
            Language::TypeScript | Language::JavaScript | Language::Cpp
        ) {
            return None;
        }
        Some(match self {
            Self::References => "references",
            Self::Callers => "callers",
            Self::ReferencesAndCallers => "references and callers",
        })
    }
}

/// What an answer about one member leaves out.
#[derive(Debug, Default)]
pub struct Uncounted {
    /// The member as a hint names it.
    row: String,
    /// The part of the answer that is short ([`Given::short`]).
    short: &'static str,
    above: Vec<SupertypeMember>,
    /// What kept the supertypes from being read whole.
    unread: Option<String>,
}

/// Every Protocol the project's Python files declare, and the paths that
/// could not be read for one.
#[derive(Default)]
struct Protocols {
    declared: Vec<(PathBuf, PythonProtocol)>,
    unread: Vec<PathBuf>,
}

impl Protocols {
    fn read(root: &Path) -> Self {
        let found = FileFilter::new(root).discover_files(Language::Python.extensions());
        let shares = crate::infra::in_shares(&found.files, |share| {
            let mut read = Self::default();
            for file in share {
                match std::fs::read_to_string(file) {
                    Ok(content) if content.contains("Protocol") => read.declared.extend(
                        python_protocols(&content)
                            .into_iter()
                            .map(|protocol| (file.clone(), protocol)),
                    ),
                    Ok(_) => {}
                    Err(e) if crate::infra::hides_text(&e) => read.unread.push(file.clone()),
                    // What is no text declares nothing.
                    Err(_) => {}
                }
            }
            read
        });
        let mut protocols = Self {
            declared: Vec::new(),
            unread: found.unreadable,
        };
        for share in shares {
            protocols.declared.extend(share.declared);
            protocols.unread.extend(share.unread);
        }
        protocols
            .declared
            .sort_by(|(a, one), (b, other)| (a, one.class.line).cmp(&(b, other.class.line)));
        protocols.unread.sort();
        protocols
    }

    fn declare(&self, file: &Path, class: &Symbol) -> bool {
        let at = (class.location.line, class.location.column);
        self.declared.iter().any(|(path, protocol)| {
            path == file && (protocol.class.line, protocol.class.column) == at
        })
    }
}

/// Whether the language gives `name` to its class alone: Python mangles one
/// that starts with two underscores and does not end with them, so that no
/// subclass's overrides it.
pub(crate) fn is_private_to_its_class(language: Language, name: &str) -> bool {
    language == Language::Python && name.starts_with("__") && !name.ends_with("__")
}

/// Whether what is at `at` is one of the functions of `typing` that stand as a class's
/// base and give it nothing to override.
fn declares_no_member(at: &Location) -> bool {
    let is_typing = ["typing.py", "typing_extensions.py"]
        .iter()
        .any(|module| at.file.ends_with(module));
    is_typing
        && std::fs::read_to_string(&at.file).is_ok_and(|content| {
            identifier_at(&content, (at.line, at.column))
                .is_some_and(|name| matches!(name, "NamedTuple" | "TypedDict"))
        })
}

/// Where `class` declares the member `name` itself. The server lists none that a
/// Python class only assigns through `self`.
pub(crate) fn declared_in(class: &Symbol, name: &str) -> Option<Location> {
    let listed = class.children.iter().find(|child| child.name == name);
    if let Some(child) = listed {
        return Some(child.location.clone());
    }
    let at = &class.location;
    if Language::from_path(&at.file) != Language::Python {
        return None;
    }
    let content = std::fs::read_to_string(&at.file).ok()?;
    let attribute = attribute_of(&content, (at.line, at.column), name)?;
    let (line, column) = (attribute.name.line, attribute.name.column);
    Some(Location::point(at.file.clone(), line, column))
}

/// Reads what stands above members, the project's Protocols once for all.
pub struct Supertypes<'a> {
    lsp: &'a dyn LspService,
    root: &'a Path,
    protocols: OnceCell<Protocols>,
}

impl<'a> Supertypes<'a> {
    pub fn new(lsp: &'a dyn LspService, root: &'a Path) -> Self {
        Self {
            lsp,
            root,
            protocols: OnceCell::new(),
        }
    }

    /// What `given` about `member`, declared in `file`, leaves out.
    pub async fn uncounted(&self, file: &Path, member: &Symbol, given: Given) -> Uncounted {
        let language = Language::from_path(file);
        // A constructor runs where its type is called, which is disclosed as
        // its constructions.
        let Some(short) = given
            .short(language)
            .filter(|_| !runs_through_its_type(language, &member.name))
        else {
            return Uncounted::default();
        };
        let at = (member.location.line, member.location.column);
        let above = self.above(file, &member.name, at).await;
        Uncounted {
            row: format!("{} ({})", member.name, self.position(&member.location)),
            short,
            above: above.members,
            unread: above.unread,
        }
    }

    /// Every supertype's declaration of the member `name`, declared at a
    /// position of `file`.
    pub(crate) async fn above(&self, file: &Path, name: &str, at: (u32, u32)) -> Above {
        let mut members = Vec::new();
        let unread = match self.read_above(file, name, at, &mut members).await {
            Ok(unread) => unread,
            Err(e) => Some(OutputError::from(e).message),
        };
        Above { members, unread }
    }

    /// Add to `above` every supertype's declaration of `member`, and give
    /// what could not be followed.
    async fn read_above(
        &self,
        file: &Path,
        member: &str,
        (line, column): (u32, u32),
        above: &mut Vec<SupertypeMember>,
    ) -> Result<Option<String>, LspError> {
        let language = Language::from_path(file);
        if is_private_to_its_class(language, member) {
            return Ok(None);
        }
        let content = std::fs::read_to_string(file)?;
        let Some(named) = supertypes_of_member(&content, language, line, column) else {
            return Ok(None);
        };

        let mut types = Vec::new();
        let walked = self.read_types(file, named, &mut types).await;
        above.extend(types.iter().filter_map(|supertype| {
            Some(SupertypeMember {
                path: format!("{}/{member}", supertype.name),
                location: declared_in(supertype, member)?,
                unnamed: false,
            })
        }));
        let mut unread = walked?;
        if language == Language::Python {
            let options = FindSymbolsOptions::default().with_depth(10);
            let symbols = self.lsp.find_symbols(file, options).await?;
            let class = attribute_at(&content, (line, column)).map(|attribute| attribute.class);
            let class =
                class.and_then(|class| find_named_at_position(&symbols, class.line, class.column));
            if let Some(class) = class {
                let types = types.iter().chain([class]);
                let held = types.flat_map(|class| &class.children);
                let held: HashSet<String> = held.map(|child| child.name.clone()).collect();
                let open = unread.is_some();
                let unopened = self.add_protocols(file, class, member, &held, open, above);
                unread = unread.or(unopened.await);
            }
        }
        Ok(unread)
    }

    /// Every type above the one whose own name stands at `class`, as its file
    /// lists it, and what could not be followed.
    pub(crate) async fn types_above(
        &self,
        class: &Location,
    ) -> Result<(Vec<Symbol>, Option<String>), LspError> {
        let content = std::fs::read_to_string(&class.file)?;
        let language = Language::from_path(&class.file);
        let mut types = Vec::new();
        let unread = match supertypes_of_type(&content, language, class.line, class.column) {
            Some(named) => self.read_types(&class.file, named, &mut types).await?,
            None => None,
        };
        Ok((types, unread))
    }

    /// Add to `types` those `named` in `file` and every one above them, and give
    /// what could not be followed.
    async fn read_types(
        &self,
        file: &Path,
        named: NamedSupertypes,
        types: &mut Vec<Symbol>,
    ) -> Result<Option<String>, LspError> {
        let language = Language::from_path(file);
        let options = || FindSymbolsOptions::default().with_depth(10);
        let mut unread = None;
        let mut seen: HashSet<(PathBuf, u32, u32)> = HashSet::new();
        let mut pending = VecDeque::from([(file.to_path_buf(), named)]);
        while let Some((from, named)) = pending.pop_front() {
            if named.unnamed {
                unread.get_or_insert_with(|| {
                    "one is written as an expression rather than a name".to_string()
                });
            }
            for name in named.names {
                let named = (self.lsp)
                    .goto_definition(&from, name.line, name.column)
                    .await?
                    .data
                    .filter(|definition| !definition.is_self);
                // A name can be given to something else before its type is
                // declared, as `enum.py` gives `Enum` to `None`.
                let mut supertype = None;
                let mut is_memberless = false;
                for at in named.iter().flat_map(|definition| &definition.candidates) {
                    let symbols = self.lsp.find_symbols(&at.file, options()).await?;
                    supertype = find_named_at_position(&symbols, at.line, at.column)
                        .filter(|symbol| symbol.kind.holds_members())
                        .cloned();
                    if supertype.is_some() {
                        break;
                    }
                    is_memberless |= language == Language::Python && declares_no_member(at);
                }
                if supertype.is_none() && is_memberless {
                    continue;
                }
                let Some(supertype) = supertype else {
                    unread.get_or_insert_with(|| {
                        format!("no declaration of a type was found for `{}`", name.name)
                    });
                    continue;
                };
                let at = supertype.location.clone();
                if !seen.insert((at.file.clone(), at.line, at.column)) {
                    continue;
                }
                types.push(supertype);
                let content = std::fs::read_to_string(&at.file)?;
                pending.extend(
                    supertypes_of_type(&content, language, at.line, at.column)
                        .map(|named| (at.file.clone(), named)),
                );
            }
        }
        Ok(unread)
    }

    /// Add to `above` the project's Protocols that ask for `member` and that
    /// its `class`, with the members `held` by it and what it inherits from,
    /// can satisfy: each it lacks nothing of, or any where `open`, since what
    /// could not be followed may hold the rest. A Protocol implements none.
    async fn add_protocols(
        &self,
        file: &Path,
        class: &Symbol,
        member: &str,
        held: &HashSet<String>,
        open: bool,
        above: &mut Vec<SupertypeMember>,
    ) -> Option<String> {
        let protocols = self
            .protocols
            .get_or_init(|| async {
                let root = self.root.to_path_buf();
                tokio::task::spawn_blocking(move || Protocols::read(&root))
                    .await
                    .expect("reading Protocols does not panic")
            })
            .await;
        if protocols.declare(file, class) {
            return None;
        }
        for (path, protocol) in &protocols.declared {
            let Some(method) = protocol.methods.iter().find(|m| m.name == member) else {
                continue;
            };
            let mut asked = protocol
                .methods
                .iter()
                .map(|method| &method.name)
                .chain(&protocol.attributes);
            if !open && !asked.all(|name| held.contains(name)) {
                continue;
            }
            let position = (path, method.line, method.column);
            let named = above.iter().any(|named| {
                let at = &named.location;
                (&at.file, at.line, at.column) == position
            });
            if !named {
                above.push(SupertypeMember {
                    path: format!("{}/{}", protocol.class.name, method.name),
                    location: Location::point(path.clone(), method.line, method.column),
                    unnamed: true,
                });
            }
        }
        let unread: Vec<String> = protocols
            .unread
            .iter()
            .map(|path| LocationOutput::from_path(path, 1, 1, self.root).file)
            .collect();
        (!unread.is_empty()).then(|| {
            format!(
                "{} may declare a Protocol and could not be read",
                name_some(&unread)
            )
        })
    }

    /// [`Self::uncounted`] for the declaration `analysis` answered for, if it
    /// answered for one.
    pub async fn uncounted_of(
        &self,
        analysis: &LocationAnalysis,
        given: Given,
    ) -> Option<Uncounted> {
        let member = analysis.target()?;
        Some(self.uncounted(&analysis.anchor().file, member, given).await)
    }

    /// [`Self::hints`] for that one declaration.
    pub async fn hints_of(&self, analysis: &LocationAnalysis, given: Given) -> Vec<String> {
        self.hints(self.uncounted_of(analysis, given).await.as_slice())
    }

    /// Whether `class`, read by [`Self::above`] before, is a Protocol.
    pub(crate) fn is_protocol(&self, file: &Path, class: &Symbol) -> bool {
        let protocols = self.protocols.get();
        protocols.is_some_and(|protocols| protocols.declare(file, class))
    }

    /// `declared` as a hint names it, with where to ask about it.
    pub(crate) fn name(&self, declared: &SupertypeMember) -> String {
        format!("`{}` ({})", declared.path, self.place(declared))
    }

    fn place(&self, declared: &SupertypeMember) -> String {
        let position = self.position(&declared.location);
        format!("{position}:{}", declared.location.column)
    }

    fn position(&self, location: &Location) -> String {
        let at = LocationOutput::from_location(location, self.root);
        format!("{}:{}", at.file, at.line)
    }

    /// What `rows` leave out, said once for all that are short alike.
    pub fn hints(&self, rows: &[Uncounted]) -> Vec<String> {
        let mut by_short: BTreeMap<&str, Vec<&Uncounted>> = BTreeMap::new();
        for row in rows {
            by_short.entry(row.short).or_default().push(row);
        }
        by_short
            .into_iter()
            .flat_map(|(short, rows)| {
                [self.through_hint(short, &rows), unread_hint(short, &rows)]
                    .into_iter()
                    .flatten()
            })
            .collect()
    }

    fn through_hint(&self, short: &str, rows: &[&Uncounted]) -> Option<String> {
        let mut by_supertype: Vec<(&SupertypeMember, Vec<String>)> = Vec::new();
        for row in rows {
            for declared in &row.above {
                match by_supertype.iter_mut().find(|(held, _)| *held == declared) {
                    Some((_, members)) => members.push(row.row.clone()),
                    None => by_supertype.push((declared, vec![row.row.clone()])),
                }
            }
        }
        let (first, _) = by_supertype.first()?;
        let command = match short {
            "callers" => "callers",
            _ => "refs",
        };
        let named: Vec<String> = by_supertype
            .iter()
            .map(|(declared, members)| {
                let inside = declared.location.file.starts_with(self.root);
                let note = match (declared.unnamed, inside) {
                    (true, _) => ", a Protocol its class may satisfy",
                    (_, false) => ", declared outside the project",
                    _ => "",
                };
                format!(
                    "{} through `{}` ({}{note})",
                    name_some(members),
                    declared.path,
                    self.place(declared)
                )
            })
            .collect();
        let list = match named.len() {
            1 => format!(
                "List them: symora {command} -- {}",
                shell_arg(&self.place(first))
            ),
            _ => format!("List one's, at its position here: symora {command} -- <location>"),
        };
        Some(format!(
            "A use through a supertype is counted at that type's own declaration, so the {short} \
             here leave out those of {}. {list}",
            name_some(&named)
        ))
    }
}

fn unread_hint(short: &str, rows: &[&Uncounted]) -> Option<String> {
    let unread = || {
        rows.iter()
            .filter_map(|row| Some((&row.row, row.unread.as_ref()?)))
    };
    let (_, reason) = unread().next()?;
    let named: Vec<String> = unread().map(|(row, _)| row.clone()).collect();
    Some(format!(
        "Not every supertype above {} could be read ({}), so the {short} here may leave out uses \
         made through one",
        name_some(&named),
        reason.trim_end_matches('.')
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::cli::analysis::tests::{AnchorStub, definition};
    use crate::models::symbol::SymbolKind;

    /// A project of Python or Rust files, with the symbol tree a server gives
    /// each and the definitions it names.
    struct Project {
        dir: tempfile::TempDir,
        stub: AnchorStub,
    }

    impl Project {
        fn new(files: &[(&str, &str)]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            for (name, content) in files {
                std::fs::write(dir.path().join(name), content).unwrap();
            }
            Self {
                dir,
                stub: AnchorStub::default(),
            }
        }

        fn path(&self, file: &str) -> PathBuf {
            self.dir.path().join(file)
        }

        /// `file` declares the type `name` at a position, holding `members`.
        fn class(
            mut self,
            file: &str,
            (name, line, column): (&str, u32, u32),
            members: &[(&str, u32, u32)],
        ) -> Self {
            let path = self.path(file);
            let symbol = |name: &str, kind, line, column: u32, end| {
                Symbol::new(
                    name.to_string(),
                    kind,
                    Location::full(path.clone(), line, column, line, 1, end, 99)
                        .with_name_end(line, column + name.len() as u32),
                )
            };
            let end = members.last().map_or(line, |member| member.1);
            let children = members
                .iter()
                .map(|(name, line, column)| symbol(name, SymbolKind::Method, *line, *column, *line))
                .collect();
            let class = symbol(name, SymbolKind::Class, line, column, end).with_children(children);
            self.stub
                .symbols_by_file
                .entry(path)
                .or_default()
                .push(class);
            self
        }

        /// The name at a position of `from` is defined at one of `to`.
        fn defines(mut self, from: (&str, u32, u32), to: (&str, u32, u32)) -> Self {
            let target = Location::point(self.path(to.0), to.1, to.2);
            self.stub.definitions.insert(
                (self.path(from.0), from.1, from.2),
                definition(target, false),
            );
            self
        }

        /// What an answer about the member at a position leaves out.
        async fn above(&self, file: &str, class: &str, member: &str) -> Uncounted {
            self.above_from(file, class, member, Given::References)
                .await
        }

        async fn above_from(
            &self,
            file: &str,
            class: &str,
            member: &str,
            given: Given,
        ) -> Uncounted {
            let file = self.path(file);
            let member = self.stub.symbols_by_file[&file]
                .iter()
                .find(|symbol| symbol.name == class)
                .and_then(|class| class.children.iter().find(|m| m.name == member))
                .unwrap()
                .clone();
            Supertypes::new(&self.stub, self.dir.path())
                .uncounted(&file, &member, given)
                .await
        }
    }

    fn paths(uncounted: &Uncounted) -> Vec<&str> {
        uncounted
            .above
            .iter()
            .map(|member| member.path.as_str())
            .collect()
    }

    /// Every supertype is followed to its own, past one that declares no such
    /// member, and one reached twice is named once.
    #[tokio::test]
    async fn each_supertype_that_declares_the_member_is_named() {
        let project = Project::new(&[(
            "a.py",
            "class Base:\n    def ping(self): ...\nclass Left(Base): ...\nclass Right(Base):\n    \
             def ping(self): ...\nclass Child(Left, Right):\n    def ping(self): ...\n",
        )])
        .class("a.py", ("Base", 1, 7), &[("ping", 2, 9)])
        .class("a.py", ("Left", 3, 7), &[])
        .class("a.py", ("Right", 4, 7), &[("ping", 5, 9)])
        .class("a.py", ("Child", 6, 7), &[("ping", 7, 9)])
        .defines(("a.py", 6, 13), ("a.py", 3, 7))
        .defines(("a.py", 6, 19), ("a.py", 4, 7))
        .defines(("a.py", 3, 12), ("a.py", 1, 7))
        .defines(("a.py", 4, 13), ("a.py", 1, 7));

        let child = project.above("a.py", "Child", "ping").await;
        assert_eq!(paths(&child), ["Right/ping", "Base/ping"]);
        assert!(paths(&project.above("a.py", "Base", "ping").await).is_empty());
    }

    /// A Protocol no base names is given where the class, with what it
    /// inherits, holds every member the Protocol asks for, and where a base
    /// the server does not resolve may hold the rest. A Protocol implements
    /// none itself.
    #[tokio::test]
    async fn a_protocol_is_named_where_the_class_can_satisfy_it() {
        let project = Project::new(&[
            (
                "p.py",
                "class Saver(Protocol):\n    def save(self): ...\n\n\nclass Repo(Protocol):\n    \
                 def load(self): ...\n    def save(self): ...\n",
            ),
            (
                "s.py",
                "class Loads:\n    def load(self): ...\nclass Log:\n    def save(self): ...\n\
                 class Store(Loads):\n    def save(self): ...\nclass Other(Unknown):\n    \
                 def save(self): ...\n",
            ),
        ])
        .class("p.py", ("Saver", 1, 7), &[("save", 2, 9)])
        .class("s.py", ("Loads", 1, 7), &[("load", 2, 9)])
        .class("s.py", ("Log", 3, 7), &[("save", 4, 9)])
        .class("s.py", ("Store", 5, 7), &[("save", 6, 9)])
        .class("s.py", ("Other", 7, 7), &[("save", 8, 9)])
        .defines(("s.py", 5, 13), ("s.py", 1, 7));

        let log = project.above("s.py", "Log", "save").await;
        assert_eq!(paths(&log), ["Saver/save"], "it has no `load`");
        assert_eq!(log.unread, None);
        let other = project.above("s.py", "Other", "save").await;
        let unread = other.unread.unwrap();
        assert!(unread.contains("`Unknown`"), "{unread}");
        for class in ["Store", "Other"] {
            let above = project.above("s.py", class, "save").await;
            assert_eq!(paths(&above), ["Saver/save", "Repo/save"], "{class}");
        }
        assert!(paths(&project.above("p.py", "Saver", "save").await).is_empty());
        assert!(paths(&project.above("s.py", "Loads", "load").await).is_empty());
    }

    /// A declaration no type's body holds is no member, so nothing is read
    /// for it, the project's Protocols included.
    #[tokio::test]
    async fn what_is_no_member_reads_no_protocol() {
        let project = Project::new(&[(
            "a.py",
            "class Saver(Protocol):\n    def save(self): ...\n\n\ndef save(): ...\n",
        )]);
        let file = project.path("a.py");
        let function = Symbol::new(
            "save".to_string(),
            SymbolKind::Function,
            Location::point(file.clone(), 5, 5),
        );
        let supertypes = Supertypes::new(&project.stub, project.dir.path());
        let above = supertypes
            .uncounted(&file, &function, Given::References)
            .await;
        assert!(paths(&above).is_empty() && above.unread.is_none());
        assert!(!supertypes.protocols.initialized());
    }

    /// One supertype's declaration is named once for all the members under it
    /// and listed by a command that runs as printed; several are named with
    /// where to ask; a lookup that failed says what it leaves unknown rather
    /// than nothing.
    #[tokio::test]
    async fn the_hint_says_where_the_uses_are_counted() {
        let mut project = Project::new(&[(
            "a.py",
            "class Base:\n    def ping(self): ...\nclass Child(Base):\n    def ping(self): ...\n",
        )])
        .class("a.py", ("Base", 1, 7), &[("ping", 2, 9)])
        .class("a.py", ("Child", 3, 7), &[("ping", 4, 9)])
        .defines(("a.py", 3, 13), ("a.py", 1, 7));
        let hints = |project: &Project, rows: &[Uncounted]| {
            Supertypes::new(&project.stub, project.dir.path()).hints(rows)
        };

        for (given, short, command) in [
            (Given::References, "references", "refs"),
            (Given::Callers, "callers", "callers"),
            (
                Given::ReferencesAndCallers,
                "references and callers",
                "refs",
            ),
        ] {
            let row = project.above_from("a.py", "Child", "ping", given).await;
            let one = hints(&project, &[row]);
            assert_eq!(
                one,
                [format!(
                    "A use through a supertype is counted at that type's own declaration, so the \
                     {short} here leave out those of ping (a.py:4) through `Base/ping` \
                     (a.py:2:9). List them: symora {command} -- 'a.py:2:9'"
                )]
            );
            crate::cli::assert_named_commands_parse(&one[0]);
        }

        let row = || project.above("a.py", "Child", "ping");
        let alike = hints(&project, &[row().await, row().await]);
        assert!(
            alike[0].contains("those of ping (a.py:4), ping (a.py:4) through `Base/ping` ("),
            "{alike:?}"
        );
        let mut other = row().await;
        other.above[0].location.line = 9;
        let two = hints(&project, &[row().await, other]);
        assert!(two[0].ends_with("symora refs -- <location>"), "{two:?}");
        crate::cli::assert_named_commands_parse(&two[0]);

        assert!(hints(&project, &[project.above("a.py", "Base", "ping").await]).is_empty());
        project.stub.definition_failure = Some(|| LspError::timeout("spent"));
        let failed = hints(&project, &[project.above("a.py", "Child", "ping").await]);
        assert!(
            failed[0].starts_with("Not every supertype above ping (a.py:4) could be read ("),
            "{failed:?}"
        );
    }
}
