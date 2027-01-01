//! The declarations one Python member is, through inheritance.
//!
//! A call runs whichever declaration its object's class holds or inherits, so a
//! method and those it overrides or that override it are renamed together, or
//! the program runs another. tsc, rust-analyzer and clangd rename them so. ty
//! (1.5.0) renames the one it is asked about, and is asked about each. It also
//! leaves a use through `super()` out of a rename: those are read off the syntax
//! tree, and ty says which declaration a method's is of. It says nothing of an
//! attribute's or a property's.
//!
//! A member is what a class's body declares, a method or an attribute. An
//! attribute only assigned through `self` is none: the server gives a class
//! and its subclass that both assign one two attributes.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use crate::cli::analysis::runs_through_its_type;
use crate::cli::response::LocationOutput;
use crate::cli::response::disclosure::name_some;
use crate::cli::supertypes::{Supertypes, is_private_to_its_class};
use crate::cli::utils::{find_named_at_position, holder_of, shell_arg};
use crate::error::LspError;
use crate::infra::ast::{self, WrittenName};
use crate::models::lsp::FindSymbolsOptions;
use crate::models::symbol::{Language, Location, Symbol, SymbolKind};
use crate::services::lsp::LspService;
use crate::services::lsp::helpers::ProjectSource;

#[derive(Default)]
pub struct Family {
    /// The other declarations, each in the project's source.
    pub members: Vec<Location>,
    /// The uses of any of them through `super()`.
    pub super_uses: Vec<(PathBuf, WrittenName)>,
    /// What a rename of them all leaves with the old name, as hints say it.
    pub kept: Vec<String>,
}

/// The declarations that `member`, declared in a Python file, overrides or that
/// override it, and theirs; none where it is no class's member.
pub async fn family_of(
    lsp: &dyn LspService,
    root: &Path,
    member: &Symbol,
) -> Result<Family, LspError> {
    let name = member.name.as_str();
    if runs_through_its_type(Language::Python, name)
        || is_private_to_its_class(Language::Python, name)
    {
        return Ok(Family::default());
    }
    let source = ProjectSource::of(root);
    let supertypes = Supertypes::new(lsp, root);
    let options = || FindSymbolsOptions::default().with_depth(10);

    let mut members = Vec::new();
    let mut outside = BTreeSet::new();
    let mut satisfied = BTreeSet::new();
    let mut unread = None;
    let mut is_protocol = false;
    // The classes below one that declares the member, by file.
    let mut heirs: BTreeMap<PathBuf, HashSet<(u32, u32)>> = BTreeMap::new();
    let place = |at: &Location| (at.file.clone(), at.line, at.column);
    let mut seen = HashSet::from([place(&member.location)]);
    // Beside each, whether a class above it was asked for its subclasses,
    // which the server gives with theirs.
    let mut pending = VecDeque::from([(member.location.clone(), false)]);
    while let Some((at, is_below)) = pending.pop_front() {
        let symbols = lsp.find_symbols(&at.file, options()).await?;
        let Some(class) = holder_of(&symbols, at.line, at.column)
            .filter(|holder| holder.kind == SymbolKind::Class)
        else {
            continue;
        };
        let mut related = Vec::new();
        let above = supertypes.above(&at.file, name, (at.line, at.column)).await;
        unread = unread.or(above.unread);
        for declared in above.members {
            if declared.unnamed {
                satisfied.insert(supertypes.name(&declared));
            } else if source.holds(&declared.location.file) {
                related.push((declared.location, false));
            } else {
                outside.insert(supertypes.name(&declared));
            }
        }
        is_protocol |= supertypes.is_protocol(&at.file, class);
        if !is_below {
            let (line, column) = (class.location.line, class.location.column);
            let subclasses = lsp.find_implementations(&at.file, line, column).await?;
            for subclass in subclasses.data {
                if !source.holds(&subclass.file) {
                    continue;
                }
                let inheriting = heirs.entry(subclass.file.clone()).or_default();
                inheriting.insert((subclass.line, subclass.column));
                let symbols = lsp.find_symbols(&subclass.file, options()).await?;
                let declared = find_named_at_position(&symbols, subclass.line, subclass.column)
                    .and_then(|class| class.children.iter().find(|child| child.name == name));
                related.extend(declared.map(|declared| (declared.location.clone(), true)));
            }
        }
        for (at, is_below) in related {
            if seen.insert(place(&at)) {
                members.push(at.clone());
                pending.push_back((at, is_below));
            }
        }
    }

    let mut super_uses = Vec::new();
    let mut unresolved = Vec::new();
    for (file, classes) in &heirs {
        for used in ast::super_uses(&std::fs::read_to_string(file)?, name) {
            if !classes.contains(&(used.class.line, used.class.column)) {
                continue;
            }
            let (line, column) = (used.member.line, used.member.column);
            match lsp.goto_definition(file, line, column).await?.data {
                Some(of) if seen.contains(&place(&of.location)) => {
                    super_uses.push((file.clone(), used.member));
                }
                Some(_) => {}
                None => {
                    let at = LocationOutput::from_path(file, line, column, root);
                    unresolved.push(format!("{}:{line}:{column}", at.file));
                }
            }
        }
    }

    let mut kept = Vec::new();
    if !unresolved.is_empty() {
        kept.push(format!(
            "The language server does not say what `{name}` is through `super()`, so it keeps its \
             name at {}. Rename it there where it is a renamed one",
            name_some(&unresolved)
        ));
    }
    let named = |declared: BTreeSet<String>| name_some(&Vec::from_iter(declared));
    if !outside.is_empty() {
        kept.push(format!(
            "What is declared outside the project keeps its name, so the renamed declarations no \
             longer override it: {}",
            named(outside)
        ));
    }
    if !satisfied.is_empty() {
        kept.push(format!(
            "A Protocol a renamed class may satisfy without naming it keeps its name: {}. Rename \
             its member too where the class is used as one",
            named(satisfied)
        ));
    }
    if is_protocol {
        kept.push(format!(
            "A class that satisfies the renamed Protocol without naming it keeps `{name}`. \
             Candidates: symora search symbols -- {}",
            shell_arg(name)
        ));
    }
    if let Some(reason) = unread {
        kept.push(format!(
            "Not every supertype above `{name}` could be read ({}), so one may keep the old name",
            reason.trim_end_matches('.')
        ));
    }
    Ok(Family {
        members,
        super_uses,
        kept,
    })
}

/// Where the class whose name stands at `class`, or one above or below it,
/// declares `name`. A member of the one is hidden by that of the other, whether
/// a method, an attribute of the body or one set through `self`. None in Rust and
/// Go, where no type takes its members from another.
pub async fn declared_in_family(
    lsp: &dyn LspService,
    root: &Path,
    class: &Location,
    name: &str,
) -> Result<Vec<Location>, LspError> {
    let language = Language::from_path(&class.file);
    if matches!(language, Language::Rust | Language::Go)
        || runs_through_its_type(language, name)
        || is_private_to_its_class(language, name)
    {
        return Ok(Vec::new());
    }
    let (mut classes, _) = Supertypes::new(lsp, root).types_above(class).await?;
    let mut below = vec![class.clone()];
    let mut asked = 0;
    while let Some(at) = below.get(asked).cloned() {
        asked += 1;
        let options = FindSymbolsOptions::default().with_depth(10);
        let symbols = lsp.find_symbols(&at.file, options).await?;
        classes.extend(find_named_at_position(&symbols, at.line, at.column).cloned());
        // ty and tsc give every one below at once, and clangd those one step down.
        if asked > 1 && language != Language::Cpp {
            continue;
        }
        let next = match lsp.find_implementations(&at.file, at.line, at.column).await {
            Ok(next) => next.data,
            Err(error) if error.is_unsupported() => Vec::new(),
            Err(LspError::ServerError { .. }) => Vec::new(),
            Err(error) => return Err(error),
        };
        for at in next {
            if !below.iter().any(|known| known.is_at(&at)) {
                below.push(at);
            }
        }
    }
    let mut declared = Vec::new();
    for class in classes {
        let at = &class.location;
        let listed = class.children.iter().find(|child| child.name == name);
        declared.extend(listed.map(|child| child.location.clone()));
        if listed.is_none() && language == Language::Python {
            let content = std::fs::read_to_string(&at.file)?;
            let assigned = ast::attribute_of(&content, (at.line, at.column), name);
            declared.extend(
                assigned.map(|name| Location::point(at.file.clone(), name.line, name.column)),
            );
        }
    }
    Ok(declared)
}
