//! Root-aware toolchain discovery for init options.
//!
//! One reusable rule: probe a fixed candidate list, accept the first
//! entry that is a real executable on disk, otherwise decline — the
//! language server then falls back to its own auto-discovery. Declining
//! to guess is the opposite of guessing: handing a server a path that
//! merely *looks* right (an empty `.venv/`, a venv from another project)
//! turns every import into a phantom diagnostic.

use std::path::{Path, PathBuf};

use crate::infra::environment::Environment;

/// Interpreter inside a virtualenv, platform-correct layout.
fn venv_interpreter(venv_root: &Path) -> PathBuf {
    if cfg!(windows) {
        venv_root.join("Scripts").join("python.exe")
    } else {
        venv_root.join("bin").join("python")
    }
}

/// "Demonstrably exists" means an executable file, not merely a file —
/// a venv whose interpreter lost its mode bits is as broken as no venv.
fn is_executable_interpreter(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// The project's venv Python interpreter, when one demonstrably exists.
///
/// Candidate order, each validated as an existing interpreter binary
/// (never a bare directory check):
///
/// 1. `$VIRTUAL_ENV` — accepted only when it canonicalizes *inside* the
///    project root: a shell keeps one active while it moves between projects.
/// 2. `<root>/.venv`
/// 3. `<root>/venv`
///
/// Subpackage venvs are deliberately not searched: picking one of many
/// is picking arbitrarily.
pub fn venv_python(root: &Path, environment: &Environment) -> Option<PathBuf> {
    let canonical_root = root.canonicalize().ok()?;

    if let Some(env_venv) = environment.get("VIRTUAL_ENV").map(PathBuf::from)
        && let Ok(canonical_venv) = env_venv.canonicalize()
        && canonical_venv.starts_with(&canonical_root)
    {
        let interpreter = venv_interpreter(&canonical_venv);
        if is_executable_interpreter(&interpreter) {
            return Some(interpreter);
        }
    }

    [".venv", "venv"]
        .into_iter()
        .map(|name| venv_interpreter(&canonical_root.join(name)))
        .find(|interpreter| is_executable_interpreter(interpreter))
}

/// The environment the project's own ty configuration names, absolute:
/// `environment.python` of `ty.toml`, which ty reads instead of
/// `pyproject.toml` where both are there, or of `[tool.ty]`. An interpreter,
/// or the directory of an environment, whose interpreter this is then.
pub fn ty_environment(root: &Path) -> Option<PathBuf> {
    let read = |name: &str| -> Option<toml::Table> {
        std::fs::read_to_string(root.join(name)).ok()?.parse().ok()
    };
    let configuration = match read("ty.toml") {
        Some(configuration) => configuration,
        None => read("pyproject.toml")?
            .remove("tool")?
            .get("ty")?
            .as_table()?
            .clone(),
    };
    let python = configuration.get("environment")?.get("python")?.as_str()?;
    Some(interpreter_of(root.join(python)))
}

/// The interpreter an environment setting names: itself, or the one inside
/// the environment directory it is.
pub fn interpreter_of(path: PathBuf) -> PathBuf {
    match path.is_dir() {
        true => venv_interpreter(&path),
        false => path,
    }
}

/// `$VIRTUAL_ENV`'s interpreter wherever it lies, when one demonstrably
/// exists there. [`venv_python`] hands it to a server only inside the
/// project root; outside it, it is what a server left to choose for itself
/// may take, so its installs are evidence about that choice, never proof.
pub fn virtual_env_python(environment: &Environment) -> Option<PathBuf> {
    let venv = PathBuf::from(environment.get("VIRTUAL_ENV")?);
    let interpreter = venv_interpreter(&venv);
    is_executable_interpreter(&interpreter).then_some(interpreter)
}

/// A distribution an environment records as installed, and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Install {
    /// Its name as its `METADATA` declares it, PEP 503-normalized.
    pub name: String,
    pub kind: InstallKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallKind {
    /// Editable from a local directory, as PEP 610's `direct_url.json` with
    /// `dir_info.editable` records it: the directory its `url` names,
    /// canonical where it exists, as written where it does not.
    Editable(PathBuf),
    /// Not editable — no `direct_url.json`, or one without
    /// `dir_info.editable` — with its files copied into `site_packages`
    /// (canonical): the top-level modules and packages its `RECORD`
    /// (PEP 376) installs there, never empty.
    Copy {
        site_packages: PathBuf,
        top_level: Vec<String>,
    },
}

/// A distribution name as PEP 503 compares names: lowercase, each run of
/// `-`, `_` and `.` one `-`.
pub fn normalized_distribution_name(name: &str) -> String {
    let mut normalized = String::with_capacity(name.len());
    for c in name.trim().chars() {
        if matches!(c, '-' | '_' | '.') {
            if !normalized.ends_with('-') {
                normalized.push('-');
            }
        } else {
            normalized.extend(c.to_lowercase());
        }
    }
    normalized
}

/// The distributions the environment of `interpreter` installs whose
/// normalized name is one of `names`, read from its `.dist-info` directories
/// as installers record them (PEP 376, 566, 610): editable from a local
/// directory, or copied into site-packages.
///
/// A `.dist-info` directory is named `{name}-{version}`, so one whose
/// normalized stem does not begin with a sought name and a `-` records
/// another distribution; one that does is confirmed by its `METADATA`
/// `Name`, since `app-core-extra` begins with `app-core-` too. Limits: the
/// environment is the interpreter's prefix, `<prefix>/lib/python*/site-packages`
/// (`Lib/site-packages` on Windows), so an interpreter whose packages live
/// elsewhere (a distribution's `dist-packages`, the user site) reads as
/// installing nothing; an install recorded without a `.dist-info` directory
/// (a legacy `.egg-link` or `.egg-info`) is not read; a `direct_url.json`
/// that does not parse, or an editable one naming no local directory, is
/// not read; and a copy's `RECORD` is read for its packages and `.py`
/// modules, so a copy that installs only an extension module (`.so`, `.pyd`)
/// reads as installing none.
pub fn installs(interpreter: &Path, names: &[String]) -> Vec<Install> {
    let Some(Ok(prefix)) = interpreter
        .parent()
        .and_then(Path::parent)
        .map(Path::canonicalize)
    else {
        return Vec::new();
    };
    let mut installs = Vec::new();
    for site in site_packages(&prefix) {
        let mut records: Vec<PathBuf> = std::fs::read_dir(&site)
            .into_iter()
            .flatten()
            .filter_map(|entry| Some(entry.ok()?.path()))
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| name.strip_suffix(".dist-info"))
                    .is_some_and(|stem| {
                        let stem = normalized_distribution_name(stem);
                        names.iter().any(|name| {
                            stem.strip_prefix(name.as_str())
                                .is_some_and(|rest| rest.starts_with('-'))
                        })
                    })
            })
            .collect();
        records.sort();
        for record in records {
            let Some(name) = metadata_name(&record).map(|name| normalized_distribution_name(&name))
            else {
                continue;
            };
            if !names.contains(&name) || installs.iter().any(|i: &Install| i.name == name) {
                continue;
            }
            let kind = match direct_url(&record) {
                DirectUrl::Editable(Some(source)) => InstallKind::Editable(source),
                DirectUrl::Editable(None) | DirectUrl::Unreadable => continue,
                DirectUrl::NotEditable => {
                    let top_level = record_top_level(&record);
                    if top_level.is_empty() {
                        continue;
                    }
                    InstallKind::Copy {
                        site_packages: site.canonicalize().unwrap_or_else(|_| site.clone()),
                        top_level,
                    }
                }
            };
            installs.push(Install { name, kind });
        }
    }
    installs
}

/// What a `.dist-info` directory's `direct_url.json` (PEP 610) says.
enum DirectUrl {
    /// `dir_info.editable` is true; the local directory its `url` names,
    /// where it names one.
    Editable(Option<PathBuf>),
    /// There is none, or it records no editable install.
    NotEditable,
    /// It cannot be read or parsed, so how it was installed is unknown.
    Unreadable,
}

/// The top-level modules and packages a `.dist-info` directory's `RECORD`
/// (PEP 376) installs into the site-packages directory holding it: each
/// path's first component, a package directory or a `.py` module, leaving
/// out what installs elsewhere (a path through `..` or an absolute one),
/// the metadata directories (`*.dist-info`, `*.data`), `__pycache__`, and
/// every other top-level file, a `.pth` among them. `RECORD` is CSV whose
/// first field is the path, quoted where it holds a comma.
fn record_top_level(record: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(record.join("RECORD")) else {
        return Vec::new();
    };
    let mut top_level: Vec<String> = text
        .lines()
        .filter_map(|line| {
            let path = match line.strip_prefix('"') {
                Some(quoted) => quoted.split('"').next()?,
                None => line.split(',').next()?,
            };
            if path.starts_with('/') {
                return None;
            }
            let (first, rest) = match path.split_once('/') {
                Some((first, rest)) => (first, Some(rest)),
                None => (path, None),
            };
            match rest {
                Some(_)
                    if !first.is_empty()
                        && first != ".."
                        && first != "__pycache__"
                        && !first.ends_with(".dist-info")
                        && !first.ends_with(".data") =>
                {
                    Some(first.to_string())
                }
                Some(_) => None,
                None => first.strip_suffix(".py").map(str::to_string),
            }
        })
        .collect();
    top_level.sort();
    top_level.dedup();
    top_level
}

/// The `Name` header of a `.dist-info` directory's `METADATA`: the headers
/// end at the first empty line, and a header's name is read without case.
fn metadata_name(record: &Path) -> Option<String> {
    let text = std::fs::read_to_string(record.join("METADATA")).ok()?;
    text.lines()
        .take_while(|line| !line.trim().is_empty())
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case("name")
                .then(|| value.trim().to_string())
        })
}

/// What a `.dist-info` directory's `direct_url.json` records: an editable
/// install (PEP 610: `dir_info.editable` true) and the local directory a
/// `file://` `url` names, or no editable install, where there is none or
/// it says otherwise.
fn direct_url(record: &Path) -> DirectUrl {
    let text = match std::fs::read_to_string(record.join("direct_url.json")) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return DirectUrl::NotEditable,
        Err(_) => return DirectUrl::Unreadable,
    };
    let Ok(direct) = serde_json::from_str::<serde_json::Value>(&text) else {
        return DirectUrl::Unreadable;
    };
    if direct["dir_info"]["editable"].as_bool() != Some(true) {
        return DirectUrl::NotEditable;
    }
    let source = direct["url"]
        .as_str()
        // A `file:` URL names a local path, with an empty or `localhost` host.
        .and_then(|url| url.strip_prefix("file://"))
        .map(|rest| rest.strip_prefix("localhost").unwrap_or(rest))
        .filter(|rest| rest.starts_with('/'))
        .map(|rest| {
            let source = crate::models::lsp::uri_to_path(&format!("file://{rest}"));
            source.canonicalize().unwrap_or(source)
        });
    DirectUrl::Editable(source)
}

/// The venv's site-packages directories: `lib/<python>/site-packages`, and
/// `Lib/site-packages` on Windows.
fn site_packages(venv: &Path) -> Vec<PathBuf> {
    if cfg!(windows) {
        return vec![venv.join("Lib").join("site-packages")];
    }
    let mut directories: Vec<PathBuf> = std::fs::read_dir(venv.join("lib"))
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path().join("site-packages")))
        .filter(|directory| directory.is_dir())
        .collect();
    directories.sort();
    directories
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in super::super) fn make_venv(root: &Path, name: &str) -> PathBuf {
        let venv = root.join(name);
        let bin = venv.join(if cfg!(windows) { "Scripts" } else { "bin" });
        std::fs::create_dir_all(&bin).unwrap();
        let interpreter = bin.join(if cfg!(windows) {
            "python.exe"
        } else {
            "python"
        });
        std::fs::write(&interpreter, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&interpreter, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        interpreter
    }

    #[test]
    fn finds_dot_venv_interpreter() {
        let dir = tempfile::tempdir().unwrap();
        let interpreter = make_venv(dir.path(), ".venv");
        assert_eq!(
            venv_python(dir.path(), &Environment::of_process()),
            Some(interpreter.canonicalize().unwrap_or(interpreter))
        );
    }

    #[test]
    fn dot_venv_wins_over_venv() {
        let dir = tempfile::tempdir().unwrap();
        let dot = make_venv(dir.path(), ".venv");
        make_venv(dir.path(), "venv");
        assert_eq!(
            venv_python(dir.path(), &Environment::of_process()),
            Some(dot.canonicalize().unwrap_or(dot))
        );
    }

    #[test]
    fn empty_venv_dir_is_declined() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".venv")).unwrap();
        assert_eq!(venv_python(dir.path(), &Environment::of_process()), None);
    }

    #[test]
    fn venv_as_plain_file_is_declined() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".venv"), "not a venv").unwrap();
        assert_eq!(venv_python(dir.path(), &Environment::of_process()), None);
    }

    #[test]
    fn a_ty_configuration_names_the_environment_it_is_read_from() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(ty_environment(dir.path()), None);

        let interpreter = make_venv(dir.path(), "envs/dev");
        std::fs::write(
            dir.path().join("pyproject.toml"),
            "[tool.ty.environment]\npython = \"envs/dev\"\n",
        )
        .unwrap();
        assert_eq!(ty_environment(dir.path()), Some(interpreter));

        std::fs::write(
            dir.path().join("ty.toml"),
            "[environment]\npython = \"/opt/python/bin/python3\"\n",
        )
        .unwrap();
        assert_eq!(
            ty_environment(dir.path()),
            Some(PathBuf::from("/opt/python/bin/python3"))
        );
    }

    /// A `.dist-info` directory recording `name`, with `direct_url` as its
    /// `direct_url.json` and `files` as its `RECORD` where they are given.
    fn record(
        site: &Path,
        stem: &str,
        name: &str,
        direct_url: Option<&str>,
        files: Option<&[&str]>,
    ) {
        let record = site.join(format!("{stem}.dist-info"));
        std::fs::create_dir_all(&record).unwrap();
        std::fs::write(
            record.join("METADATA"),
            format!("Metadata-Version: 2.4\nname: {name}\nVersion: 0.1.0\n\nName: not-a-header\n"),
        )
        .unwrap();
        if let Some(direct_url) = direct_url {
            std::fs::write(record.join("direct_url.json"), direct_url).unwrap();
        }
        if let Some(files) = files {
            let rows: Vec<String> = files
                .iter()
                .map(|file| format!("{file},sha256=x,1"))
                .collect();
            std::fs::write(record.join("RECORD"), rows.join("\n")).unwrap();
        }
    }

    /// Each sought distribution the environment records, by its METADATA
    /// name: editable from the directory its `direct_url.json` names,
    /// percent-decoded, or a copy of the top-level packages and modules its
    /// `RECORD` installs into site-packages, with no `direct_url.json` or one
    /// recording no editable install. Not one whose `RECORD` installs no
    /// module there, one whose stem merely begins with a sought name, or one
    /// not sought.
    #[cfg(unix)]
    #[test]
    fn installs_are_the_editable_and_copied_records_of_sought_names() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let source = elsewhere.path().join("core lib");
        std::fs::create_dir_all(&source).unwrap();
        let interpreter = make_venv(dir.path(), ".venv");
        let site = dir.path().join(".venv/lib/python3.12/site-packages");
        let editable =
            |path: &str| format!(r#"{{"url": "file://{path}", "dir_info": {{"editable": true}}}}"#);
        let encoded = format!("{}/core%20lib", elsewhere.path().display());
        record(
            &site,
            "Core_Lib-0.1.0",
            "Core.Lib",
            Some(&editable(&encoded)),
            Some(&["_core_lib.pth", "core_lib-0.1.0.dist-info/RECORD"]),
        );
        record(
            &site,
            "core_lib_extra-1.0",
            "core-lib-extra",
            Some(&editable("/x")),
            None,
        );
        record(
            &site,
            "copied-1.0",
            "copied",
            Some(r#"{"url": "file:///y", "dir_info": {}}"#),
            Some(&[
                "copied/__init__.py",
                "copied/sub/x.py",
                "\"copied/a,b.py\"",
                "copied-1.0.dist-info/METADATA",
                "copied-1.0.data/scripts/run",
                "../../../bin/copied",
                "__pycache__/single.cpython-312.pyc",
                "single.py",
                "hook.pth",
            ]),
        );
        record(
            &site,
            "plain-1.0",
            "plain",
            None,
            Some(&["plain/__init__.py"]),
        );
        record(
            &site,
            "archived-1.0",
            "archived",
            Some(r#"{"url": "https://h/a.whl", "archive_info": {}}"#),
            Some(&["archived-1.0.dist-info/METADATA", "../../../bin/archived"]),
        );
        record(
            &site,
            "unread-1.0",
            "unread",
            Some("{"),
            Some(&["unread.py"]),
        );
        record(
            &site,
            "unsought-1.0",
            "unsought",
            None,
            Some(&["unsought.py"]),
        );

        let names: Vec<String> = ["core-lib", "copied", "plain", "archived", "unread"]
            .map(String::from)
            .to_vec();
        let site = site.canonicalize().unwrap();
        let copy = |top_level: &[&str]| InstallKind::Copy {
            site_packages: site.clone(),
            top_level: top_level.iter().map(|top| top.to_string()).collect(),
        };
        assert_eq!(
            installs(&interpreter, &names),
            vec![
                Install {
                    name: "core-lib".to_string(),
                    kind: InstallKind::Editable(source.canonicalize().unwrap()),
                },
                Install {
                    name: "copied".to_string(),
                    kind: copy(&["copied", "single"]),
                },
                Install {
                    name: "plain".to_string(),
                    kind: copy(&["plain"]),
                },
            ]
        );
    }

    #[test]
    fn distribution_names_normalize_as_pep_503_compares_them() {
        for (written, normalized) in [
            ("app-core", "app-core"),
            ("App_Core", "app-core"),
            ("app.__core", "app-core"),
            ("  PyYAML ", "pyyaml"),
        ] {
            assert_eq!(
                normalized_distribution_name(written),
                normalized,
                "{written}"
            );
        }
    }

    #[test]
    fn missing_root_yields_none() {
        assert_eq!(
            venv_python(
                Path::new("/definitely/not/a/root"),
                &Environment::of_process()
            ),
            None
        );
    }
}
