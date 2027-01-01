use serde_json::{Value, json};

use super::discovery::{ty_environment, venv_python};
use super::exclude::{lsp_exclude_globs, tracked_hidden_globs};
use crate::infra::environment::Environment;
use crate::infra::file_filter::FileFilter;
use crate::infra::lsp::servers::Purpose;
use crate::models::symbol::Language;

/// What ty is told through `workspace/configuration`, under the `ty` section
/// it asks for. Its `initializationOptions` take the same options without
/// that section and warn about any other key, so none are sent.
pub(super) fn python_settings(
    purpose: Purpose,
    filter: &FileFilter,
    environment: &Environment,
) -> Value {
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
    let mut options = serde_json::Map::new();
    // ty reads no member used in code it takes not to run, which is what another
    // operating system's is. Asked about symbols it assumes none. Its
    // diagnostics would then be of code the project's own check does not read.
    if purpose == Purpose::Symbols {
        options.insert("python-platform".into(), "all".into());
    }
    // Left to itself ty takes `$VIRTUAL_ENV` before the project's `.venv`, and a
    // shell may hold another project's. A value given here overrides
    // the project's own ty configuration, so one that names an environment is
    // left to say so.
    if ty_environment(root).is_none()
        && let Some(interpreter) = venv_python(root, environment)
    {
        options.insert("python".into(), interpreter.to_string_lossy().into());
    }
    configuration["environment"] = options.into();
    json!({ "ty": { "configuration": configuration } })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn interpreter_given(root: &Path) -> Value {
        let settings = python_settings(
            Purpose::Symbols,
            &FileFilter::new(root),
            &Environment::of_process(),
        );
        settings["ty"]["configuration"]["environment"]["python"].clone()
    }

    #[test]
    fn the_projects_environment_is_handed_over_unless_its_configuration_names_one() {
        let dir = tempfile::tempdir().unwrap();
        let given = || interpreter_given(dir.path());
        assert_eq!(given(), Value::Null);

        let interpreter = super::super::discovery::tests::make_venv(dir.path(), ".venv");
        assert_eq!(
            given(),
            json!(interpreter.canonicalize().unwrap().to_string_lossy())
        );

        std::fs::write(
            dir.path().join("pyproject.toml"),
            "[tool.ty.environment]\npython = \"envs/dev\"\n",
        )
        .unwrap();
        assert_eq!(given(), Value::Null);
    }
}
