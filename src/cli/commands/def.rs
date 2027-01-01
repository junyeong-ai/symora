use std::path::Path;

use anyhow::Result;
use clap::Args;

use crate::app::App;
use crate::cli::LocationArg;
use crate::cli::commands::common::execute_optional;
use crate::cli::python_members::{Qualifier, qualifier, tree_copy_of};
use crate::cli::response::disclosure::name_some;
use crate::cli::response::{DefinitionOutput, LocationOutput};
use crate::models::lsp::Definition;

#[derive(Args, Debug)]
pub struct DefArgs {
    #[command(flatten)]
    pub loc: LocationArg,
}

pub async fn execute(args: DefArgs, app: &App) -> Result<()> {
    execute_optional(
        app,
        args.loc,
        |file, line, col| async move { app.lsp.goto_definition(&file, line, col).await },
        |named, ctx| {
            let others = other_declarations(&named, ctx.root());
            let def = named.location;
            // A definition outside the project that is another checkout's
            // copy of this tree's file is the server reading that copy.
            let copy = tree_copy_of(ctx.root(), &def.file);
            let member = copy.as_ref().and_then(|_| qualifier(app, &def.file));
            DefinitionOutput {
                definition: Some(LocationOutput::from_location(&def, ctx.root())),
                message: None,
                indexing: None,
                coverage_gaps: member.iter().map(Qualifier::coverage_gap).collect(),
                hints: copy
                    .map(|own| {
                        format!(
                            "The definition is another checkout's copy of this tree's {}",
                            own.display()
                        )
                    })
                    .into_iter()
                    .chain(member.map(|q| q.hint))
                    .chain(others)
                    .collect(),
            }
        },
        |indexing, hint| DefinitionOutput {
            hints: hint.into_iter().collect(),
            ..DefinitionOutput::not_found(indexing)
        },
    )
    .await
}

/// The project's other declarations of a name declared more than once, as on
/// each side of a platform check or as an overload. The one answered is the
/// first, which need not be the one the caller is after.
fn other_declarations(named: &Definition, root: &Path) -> Option<String> {
    let others: Vec<String> = (named.candidates.iter())
        .filter(|at| **at != named.location && at.file.starts_with(root))
        .map(|at| LocationOutput::from_location(at, root))
        .map(|at| format!("{}:{}:{}", at.file, at.line, at.column))
        .collect();
    (!others.is_empty()).then(|| format!("Also declared at {}", name_some(&others)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::symbol::Location;

    #[test]
    fn the_projects_other_declarations_are_named_beside_the_one_answered() {
        let root = Path::new("/project");
        let at = |file: &str, line| Location::point(root.join(file), line, 5);
        let named = |candidates: Vec<Location>| Definition {
            location: candidates[0].clone(),
            is_self: false,
            candidates,
        };
        let several = named(vec![at("a.py", 5), at("a.py", 7), at("/lib/a.pyi", 9)]);
        assert_eq!(
            other_declarations(&several, root).as_deref(),
            Some("Also declared at a.py:7:5")
        );
        assert_eq!(other_declarations(&named(vec![at("a.py", 5)]), root), None);
    }
}
