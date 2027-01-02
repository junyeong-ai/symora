//! A Python declaration written twice: in a module and in the stub beside it.
//!
//! What imports the module runs the one and is checked by the other, so both are the
//! same declaration. ty (1.5.0) counts the uses for that of the stub alone.

use std::path::{Path, PathBuf};

use crate::infra::ast::{Holder, attribute_at, attribute_of, holder_of, parameter_of};
use crate::models::symbol::{Language, Location, Symbol};
use crate::services::symbols::SymbolExtractor;

/// Where the stub or the module beside that of `at` declares what `content` declares
/// there as `name`: in several places where it is overloaded.
pub(super) async fn declared_beside(at: &Location, content: &str, name: &str) -> Vec<Location> {
    let Some(file) = beside(&at.file) else {
        return Vec::new();
    };
    let Ok(other) = tokio::fs::read_to_string(&file).await else {
        return Vec::new();
    };
    let place = (at.line, at.column);
    let extract = |file: &Path, content: &str| {
        SymbolExtractor::shared().extract(file, content, Language::Python)
    };
    let (own, others) = (extract(&at.file, content), extract(&file, &other));
    // The places `other` declares what is declared at `place` at, by its path.
    let alike = |place: (u32, u32)| -> Vec<(u32, u32)> {
        let at = |symbol: &Symbol| (symbol.location.line, symbol.location.column);
        let declared = own.iter().find(|symbol| at(symbol) == place);
        let is_alike = |symbol: &&Symbol| {
            declared.is_some_and(|own| own.unqualified_path() == symbol.unqualified_path())
        };
        others.iter().filter(is_alike).map(at).collect()
    };
    let mut places = match holder_of(content, Language::Python, place) {
        Some(Holder::Callable(function)) => (alike((function.line, function.column)).into_iter())
            .filter_map(|function| parameter_of(&other, function, name))
            .map(|parameter| (parameter.line, parameter.column))
            .collect(),
        Some(Holder::Body) | None => Vec::new(),
        Some(_) => alike(place),
    };
    if places.is_empty()
        && let Some(attribute) = attribute_at(content, place)
    {
        let class = alike((attribute.class.line, attribute.class.column));
        let declared = (class.into_iter()).filter_map(|class| attribute_of(&other, class, name));
        places.extend(declared.map(|declared| (declared.name.line, declared.name.column)));
    }
    let placed = |(line, column)| Location::point(file.clone(), line, column);
    places.into_iter().map(placed).collect()
}

fn beside(file: &Path) -> Option<PathBuf> {
    let other = match file.extension()?.to_str()? {
        "py" => "pyi",
        "pyi" => "py",
        _ => return None,
    };
    Some(file.with_extension(other)).filter(|file| file.is_file())
}
