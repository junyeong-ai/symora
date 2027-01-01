use serde_json::{Value, json};

use super::discovery::{ty_environment, venv_python};
use super::exclude::{lsp_exclude_globs, tracked_hidden_globs};
use crate::infra::file_filter::FileFilter;
use crate::models::symbol::Language;

/// What ty is told through `workspace/configuration`, under the `ty` section
/// it asks for. Its `initializationOptions` take the same options without
/// that section and warn about any other key, so none are sent.
pub(super) fn python_settings(filter: &FileFilter) -> Value {
    let root = filter.root();
    // A project narrows `src` to what it type-checks, often leaving its tests
    // out, and ty searches for references there alone, with nothing in the
    // answer to say so. These lists follow the project's own, a later pattern
    // winning, so they undo it and admit the files symora's walk reads. ty's
    // own reading of ignore files is off, as it honours some that walk does
    // not (`.ignore`, `.git/info/exclude`, the user's global one); a file the
    // project ignores by itself rather than by directory is then read.
    let exclude: Vec<String> = std::iter::once("!**".to_string())
        .chain(lsp_exclude_globs(filter))
        .chain(tracked_hidden_globs(filter, Language::Python.extensions()))
        .collect();
    let mut configuration = json!({ "src": {
        "include": ["**"],
        "exclude": exclude,
        "respect-ignore-files": false,
    } });
    // Left to itself ty takes `$VIRTUAL_ENV` before the project's `.venv`, and
    // a daemon's is whichever project started it. A value given here overrides
    // the project's own ty configuration, so one that names an environment is
    // left to say so.
    if ty_environment(root).is_none()
        && let Some(interpreter) = venv_python(root)
    {
        configuration["environment"] = json!({ "python": interpreter.to_string_lossy() });
    }
    json!({ "ty": { "configuration": configuration } })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn environment(root: &Path) -> Value {
        python_settings(&FileFilter::new(root))["ty"]["configuration"]["environment"].clone()
    }

    #[test]
    fn the_projects_environment_is_handed_over_unless_its_configuration_names_one() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(environment(dir.path()), Value::Null);

        let interpreter = super::super::discovery::tests::make_venv(dir.path(), ".venv");
        assert_eq!(
            environment(dir.path())["python"],
            json!(interpreter.canonicalize().unwrap().to_string_lossy())
        );

        std::fs::write(
            dir.path().join("pyproject.toml"),
            "[tool.ty.environment]\npython = \"envs/dev\"\n",
        )
        .unwrap();
        assert_eq!(environment(dir.path()), Value::Null);
    }
}
