//! Real-language-server integration tests over committed fixtures.
//!
//! These exercise the full stack — server resolution, venv discovery,
//! workspace configuration, session lifetime — against a real ty on a
//! committed two-package uv workspace whose every assertion crosses the
//! package boundary, and a real tsc, rust-analyzer, gopls and clangd. The defect class
//! they guard (server detection, settings delivery, protocol handling) is
//! invisible to hermetic tests.
//!
//! Gated like the daemon parity test: `#[ignore]` by default, opt in with
//! `cargo test --test lang_fixtures -- --ignored`, once the servers are
//! installed as the Validation section of `CLAUDE.md` shows. A missing one fails
//! the tests that need it.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

mod combined_uses;
mod common;
mod isolated_daemon;
mod marked_uses;

use common::symora;
use isolated_daemon::IsolatedDaemon;

fn fixture_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/python/monorepo")
}

/// 1-indexed (line, column) of the `occurrence`-th appearance of `ident`,
/// resolved from the fixture source so a fixture edit can't silently
/// invalidate hardcoded positions.
fn find_identifier(path: &Path, ident: &str, occurrence: usize) -> (u32, u32) {
    let content = std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("fixture file {} unreadable: {e}", path.display()));
    let mut seen = 0;
    for (line_idx, line) in content.lines().enumerate() {
        let mut from = 0;
        while let Some(pos) = line[from..].find(ident) {
            let col = from + pos;
            let before_ok = col == 0
                || !line[..col]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_');
            let after = line[col + ident.len()..].chars().next();
            let after_ok = !after.is_some_and(|c| c.is_alphanumeric() || c == '_');
            if before_ok && after_ok {
                seen += 1;
                if seen == occurrence {
                    return (line_idx as u32 + 1, col as u32 + 1);
                }
            }
            from = col + ident.len();
        }
    }
    panic!(
        "identifier '{ident}' occurrence {occurrence} not found in {}",
        path.display()
    );
}

/// The 1-indexed Unicode-scalar column `word` first stands at in `line`.
fn word_column(line: &str, word: &str) -> usize {
    let is_part = |c: char| c.is_alphanumeric() || c == '_';
    let (at, _) = (line.match_indices(word))
        .find(|(at, _)| {
            !line[..*at].ends_with(is_part) && !line[at + word.len()..].starts_with(is_part)
        })
        .unwrap_or_else(|| panic!("no `{word}` in {line}"));
    line[..at].chars().count() + 1
}

fn run_in_fixture(args: &[String]) -> Value {
    let output = symora()
        .args(args)
        .args(["--format", "compact"])
        .current_dir(fixture_root())
        .env("SYMORA_NO_DAEMON", "1")
        .stderr(Stdio::null())
        .output()
        .expect("run symora");
    common::parse_response(&output.stdout)
        .unwrap_or_else(|e| panic!("invalid JSON for {args:?}: {e}"))
}

/// The commands one test runs in a project, answered by a daemon of its own,
/// whose language servers stay warm between them.
struct Session {
    daemon: IsolatedDaemon,
    root: PathBuf,
}

impl Session {
    fn new(test: &str, root: &Path) -> Self {
        Self {
            daemon: IsolatedDaemon::for_test(test),
            root: root.to_path_buf(),
        }
    }

    fn ask(&self, args: &[&str]) -> Value {
        let output = self
            .daemon
            .command(&self.root)
            .args(args)
            .args(["--format", "compact"])
            .stderr(Stdio::null())
            .output()
            .expect("run symora");
        common::parse_response(&output.stdout)
            .unwrap_or_else(|error| panic!("invalid JSON for {args:?}: {error}"))
    }

    /// What a command answers once its server has read what `found` rests on.
    ///
    /// The question is asked again while it reads, and the test fails with
    /// `what` and the last answer if `found` never holds.
    fn settled(&self, args: &[&str], found: impl Fn(&Value) -> bool, what: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let page = self.ask(args);
            assert!(page.get("error").is_none(), "{what}: {page}");
            if found(&page) {
                self.daemon.assert_serving();
                return page;
            }
            assert!(Instant::now() < deadline, "{what}: {page}");
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

/// The files that the hints of an answer name, of which it says that uses are not counted
/// or that a line keeps a name.
fn files_told(page: &Value) -> Vec<String> {
    let hints = page["hints"].as_array().into_iter().flatten();
    let told = hints
        .filter_map(Value::as_str)
        .filter(|hint| hint.contains("not counted") || hint.contains("keep the old name"));
    let files = told.flat_map(|hint| {
        let (_, files) = hint.split_once(": ").unwrap_or_else(|| panic!("{hint}"));
        let files = files.split(". ").next().unwrap_or_default();
        assert!(!files.ends_with(" more"), "{hint}");
        files.split(", ")
    });
    files
        .map(|file| file.split(':').next().unwrap_or_default().to_string())
        .collect()
}

/// Fail where `server` does not run: each of these tests is asked for by name or
/// with `--ignored`, and one that returned instead would read as passed.
fn require(server: &str) {
    let (version, install) = match server {
        "ty" => ("--version", "`uv sync --frozen` in the Python fixture"),
        "tsc" => ("--version", "`npm ci` in the TypeScript fixture"),
        "rust-analyzer" => ("--version", "`rustup component add rust-analyzer`"),
        "gopls" => ("version", "`go install golang.org/x/tools/gopls@latest`"),
        "clangd" => ("--version", "LLVM's, or Xcode's command line tools"),
        _ => unreachable!("no test asks {server}"),
    };
    let runs = Command::new(server)
        .arg(version)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    assert!(runs, "{server} does not run here. Install it: {install}");
}

/// [`require`] ty with the environment the Python fixture resolves through.
fn require_monorepo() {
    require("ty");
    let root = fixture_root();
    assert!(
        root.join(".venv/bin/python").is_file(),
        "no environment in {}. Run `uv sync --frozen` there",
        root.display()
    );
}

/// A scratch git repository holding `files`, under a name without the leading
/// dot a temporary directory has by default: gopls reads no package below one.
fn repository(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::Builder::new()
        .prefix("repository")
        .tempdir()
        .unwrap();
    let status = Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir.path())
        .status()
        .expect("git");
    assert!(status.success());
    for (name, content) in files {
        let path = dir.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }
    dir
}

/// The files the entries of `list` are in, each once.
fn files(page: &Value, list: &str) -> Vec<String> {
    let mut files: Vec<String> = page[list]
        .as_array()
        .unwrap_or_else(|| panic!("no {list} in {page}"))
        .iter()
        .map(|item| item["file"].as_str().unwrap().to_string())
        .collect();
    files.sort();
    files.dedup();
    files
}

fn errors(page: &Value) -> usize {
    page["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["severity"] == "error")
        .count()
}

#[test]
#[ignore = "requires ty; run: cargo test --test lang_fixtures -- --ignored"]
fn explicit_settings_resolve_a_package_without_a_virtual_environment() {
    require("ty");
    let root = tempfile::tempdir().unwrap();
    let core = "packages/core/src/fixture_core/geometry.py";
    let app = "packages/app/src/fixture_app/report.py";
    // The whole package: without its `__init__.py` it is a namespace package,
    // which loses to one installed where ty itself runs from.
    let package = "packages/core/src/fixture_core/__init__.py";
    for path in [core, package, app] {
        let destination = root.path().join(path);
        std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
        std::fs::copy(fixture_root().join(path), destination).unwrap();
    }
    std::fs::create_dir(root.path().join(".symora")).unwrap();
    assert!(!root.path().join(".venv").exists());
    let (line, column) = find_identifier(&root.path().join(app), "Circle", 1);
    let run = || {
        let output = symora()
            .args([
                "def",
                &format!("{app}:{line}:{column}"),
                "--format",
                "compact",
            ])
            .current_dir(root.path())
            .env("SYMORA_NO_DAEMON", "1")
            .env_remove("VIRTUAL_ENV")
            .env_remove("PYTHONPATH")
            .output()
            .unwrap();
        let response: Value = common::parse_response(&output.stdout).unwrap();
        assert!(output.status.success(), "{response}");
        assert!(response.get("error").is_none(), "{response}");
        response
    };
    let missing = run();
    assert_ne!(missing["definition"]["file"], core, "{missing}");
    std::fs::write(
        root.path().join(".symora/config.toml"),
        "[lsp.servers.python.settings.ty.configuration.environment]\nextra-paths = [\"packages/core/src\"]\n",
    )
    .unwrap();
    let configured = run();
    assert_eq!(configured["definition"]["file"], core, "{configured}");
}

#[test]
#[ignore = "requires ty + a built fixture venv; run: cargo test --test lang_fixtures -- --ignored"]
fn ty_resolves_across_package_boundaries() {
    require_monorepo();

    let geometry = fixture_root().join("packages/core/src/fixture_core/geometry.py");
    let report = fixture_root().join("packages/app/src/fixture_app/report.py");
    let geometry_rel = "packages/core/src/fixture_core/geometry.py";
    let report_rel = "packages/app/src/fixture_app/report.py";

    // def on the imported `Circle` in app resolves into core.
    let (import_line, import_col) = find_identifier(&report, "Circle", 1);
    let def = run_in_fixture(&[
        "def".into(),
        format!("{report_rel}:{import_line}:{import_col}"),
    ]);
    assert_eq!(
        def["definition"]["file"], geometry_rel,
        "Circle definition must resolve across the package boundary: {def}"
    );
    // Without a column it is the line's first character that is read, and an
    // answer that found nothing there says so.
    for command in ["def", "hover", "typedef"] {
        let read = run_in_fixture(&[command.into(), format!("{report_rel}:{import_line}")]);
        let hint = read["hints"][0].as_str().unwrap_or_default();
        assert!(hint.contains("first column"), "{command}: {read}");
    }

    // The first answer of a server just started is read from the whole
    // workspace, and says so: refs on `area` include the call site in app.
    let (area_line, area_col) = find_identifier(&geometry, "area", 1);
    let refs = run_in_fixture(&[
        "refs".into(),
        format!("{geometry_rel}:{area_line}:{area_col}"),
    ]);
    assert!(
        refs["items"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item["file"] == report_rel)),
        "{refs}"
    );
    assert!(refs.get("indexing").is_none(), "{refs}");

    let session = Session::new("ty_resolves_across_package_boundaries", &fixture_root());

    let signed = run_in_fixture(&[
        "symbols".into(),
        geometry_rel.into(),
        "--symbol".into(),
        "Circle".into(),
        "--signature".into(),
        "--depth".into(),
        "3".into(),
    ]);
    assert_eq!(signed["backend"], "document", "{signed}");
    let items = signed["items"].as_array().expect("signature items");
    let circle = items
        .iter()
        .find(|item| item["name"] == "Circle")
        .expect("Circle signature");
    let perimeter = circle["children"]["items"]
        .as_array()
        .expect("Circle members")
        .iter()
        .find(|item| item["name"] == "perimeter")
        .expect("perimeter method");
    assert!(
        perimeter["signature"]
            .as_str()
            .is_some_and(|signature| signature.contains("perimeter(self) -> float")),
        "nested method signature is missing: {signed}"
    );
    fn has_body(value: &Value) -> bool {
        match value {
            Value::Object(object) => object.contains_key("body") || object.values().any(has_body),
            Value::Array(items) => items.iter().any(has_body),
            _ => false,
        }
    }
    assert!(
        !has_body(&signed),
        "signature output contains source bodies: {signed}"
    );

    // A nested tree lists each declaration once: a method is under its class,
    // not beside it as well.
    let tree = run_in_fixture(&[
        "symbols".into(),
        geometry_rel.into(),
        "--depth".into(),
        "1".into(),
    ]);
    assert_eq!(tree["backend"], "document", "{tree}");
    fn declarations(items: &Value, out: &mut Vec<String>) {
        for item in items.as_array().into_iter().flatten() {
            out.push(item["name_path"].as_str().unwrap_or_default().to_string());
            declarations(&item["children"]["items"], out);
        }
    }
    let mut listed = Vec::new();
    declarations(&tree["items"], &mut listed);
    let distinct: std::collections::HashSet<_> = listed.iter().collect();
    assert!(
        listed.iter().any(|path| path == "Circle/perimeter"),
        "{tree}"
    );
    // What a function declares is listed under it, and its parameters are not.
    assert!(listed.iter().any(|path| path == "area/squared"), "{tree}");
    assert!(!listed.iter().any(|path| path == "area/radius"), "{tree}");
    assert_eq!(distinct.len(), listed.len(), "{tree}");
    assert_eq!(
        tree["count"],
        tree["items"].as_array().unwrap().len(),
        "{tree}"
    );
    // The parameter is still addressed: as the binding it is, under the name
    // it is written with.
    let (radius_line, radius_col) = find_identifier(&geometry, "radius", 1);
    let radius = session.ask(&[
        "refs",
        &format!("{geometry_rel}:{radius_line}:{radius_col}"),
    ]);
    assert_eq!(
        radius["count"], 1,
        "`area` passes its parameter on: {radius}"
    );
    assert_eq!(radius["target"]["name"], "radius", "{radius}");
    assert_eq!(radius["target"]["anchor_status"], "binding", "{radius}");

    // Each row with whether it is internal to something it is inside: what a
    // type or module holds are its members, what anything else holds is not.
    fn flatten<'a>(items: &'a Value, internal: bool, out: &mut Vec<(&'a Value, bool)>) {
        for item in items.as_array().into_iter().flatten() {
            out.push((item, internal));
            let holds_members = matches!(
                item["kind"].as_str(),
                Some(
                    "file"
                        | "module"
                        | "namespace"
                        | "package"
                        | "class"
                        | "interface"
                        | "struct"
                        | "enum"
                        | "object"
                        | "impl"
                )
            );
            flatten(&item["children"]["items"], internal || !holds_members, out);
        }
    }

    // Counting references takes each listed declaration and a class's members,
    // never what a function holds.
    let counted_once = |page: &Value, path: &str, field: &str| {
        let mut rows = Vec::new();
        flatten(&page["items"], false, &mut rows);
        rows.iter()
            .any(|(row, _)| row["name_path"] == path && row[field].as_u64() >= Some(1))
    };
    let counted = session.ask(&["symbols", geometry_rel, "--depth", "2", "--refs"]);
    assert!(
        counted_once(&counted, "area", "prod_refs")
            && counted_once(&counted, "Circle/perimeter", "refs"),
        "both are counted across the package boundary: {counted}"
    );
    let mut rows = Vec::new();
    flatten(&counted["items"], false, &mut rows);
    assert!(rows.iter().any(|(_, internal)| *internal), "{counted}");
    for (row, internal) in &rows {
        let measured = row.get("refs").is_some() || row.get("refs_status").is_some();
        assert_eq!(measured, !internal, "{row}");
    }

    // diagnostics on the importing file are clean: a broken venv or
    // wiped settings surface as phantom missing-import diagnostics.
    let diagnostics = session.ask(&["diagnostics", report_rel]);
    assert!(diagnostics.get("status").is_none(), "{diagnostics}");
    assert_eq!(
        diagnostics["count"], 0,
        "cross-package import must resolve via the fixture venv: {diagnostics}"
    );
}

/// `context --with-bodies` attaches a complete verbatim body —
/// whole-body-or-nothing — and a starved budget discloses zero
/// attachments without touching the items themselves. The type whose body it
/// is crosses the package boundary.
#[test]
#[ignore = "requires ty + a built fixture venv; run: cargo test --test lang_fixtures -- --ignored"]
fn context_with_bodies_attaches_whole_type_bodies() {
    require_monorepo();

    let report = fixture_root().join("packages/app/src/fixture_app/report.py");
    let report_rel = "packages/app/src/fixture_app/report.py";
    let geometry = fixture_root().join("packages/core/src/fixture_core/geometry.py");

    let (line, col) = find_identifier(&report, "circle", 1);
    let context = run_in_fixture(&[
        "context".into(),
        format!("{report_rel}:{line}:{col}"),
        "--types".into(),
        "--with-bodies".into(),
    ]);

    let types = &context["types"];
    let items = types["items"].as_array().expect("types items");
    let circle_body = items
        .iter()
        .find(|i| i["name"].as_str() == Some("Circle"))
        .and_then(|i| i["body"].as_str())
        .unwrap_or_else(|| panic!("Circle type must carry a body: {context}"));

    // Verbatim completeness: the body is a contiguous slice of the real
    // file, spanning the class head through its last method — never a
    // partial or reconstructed fragment.
    let geometry_src = std::fs::read_to_string(&geometry).expect("fixture source");
    assert!(
        geometry_src.contains(circle_body),
        "body must be a verbatim slice of {}: {circle_body:?}",
        geometry.display()
    );
    assert!(circle_body.starts_with("class Circle:"));
    assert!(circle_body.contains("return 2 * PI * self.radius"));
    assert_eq!(
        types["bodies_included"].as_u64().expect("bodies_included") as usize,
        items.iter().filter(|i| i.get("body").is_some()).count(),
        "bodies_included must equal the items carrying a body: {context}"
    );

    // A starved budget admits nothing — whole-body-or-nothing, disclosed
    // as zero, preserving identity and naming the omission reason.
    let starved = run_in_fixture(&[
        "context".into(),
        format!("{report_rel}:{line}:{col}"),
        "--types".into(),
        "--with-bodies".into(),
        "--body-tokens".into(),
        "1".into(),
    ]);
    assert_eq!(
        starved["types"]["bodies_included"], 0,
        "a 1-token budget must disclose zero attachments: {starved}"
    );
    let stripped: Vec<Value> = items
        .iter()
        .map(|i| {
            let mut item = i.clone();
            item.as_object_mut().unwrap().remove("body");
            item["body_omitted"] = Value::String("token_budget".to_string());
            item
        })
        .collect();
    assert_eq!(
        starved["types"]["items"].as_array().expect("items"),
        &stripped,
        "starving the budget preserves identity and discloses omission"
    );

    let (target_line, target_column) = find_identifier(&report, "describe", 1);
    let target = run_in_fixture(&[
        "context".into(),
        format!("{report_rel}:{target_line}:{target_column}"),
        "--body".into(),
        "--body-tokens".into(),
        "1".into(),
    ]);
    assert_eq!(target["target"]["name"], "describe");
    assert_eq!(target["target"]["body_omitted"], "token_budget");
    assert!(target["target"].get("body").is_none());
}

/// An empty reference set means different things for a member and for a free
/// item. A call reaches a member through the type that declares it —
/// construction, dispatch, a protocol satisfied structurally — and none of
/// those name the member, so its zero is not reachability. `Circle.__init__`
/// is the ordinary case: the fixture builds a `Circle`, which names the class
/// and never the constructor. ty's call hierarchy does name that call, so the
/// callers are its answer alone, each once.
/// A free item has no such route, so its zero stands bare rather than being
/// qualified into uselessness.
#[test]
#[ignore = "requires ty + a built fixture venv; run: cargo test --test lang_fixtures -- --ignored"]
fn an_empty_reference_set_says_what_kind_of_empty_it_is() {
    require_monorepo();
    let geometry = fixture_root().join("packages/core/src/fixture_core/geometry.py");
    let at = |ident: &str| {
        let (line, column) = find_identifier(&geometry, ident, 1);
        format!("packages/core/src/fixture_core/geometry.py:{line}:{column}")
    };
    let session = Session::new(
        "an_empty_reference_set_says_what_kind_of_empty_it_is",
        &fixture_root(),
    );

    let counted = |page: &Value| page["count"].as_u64().is_some_and(|n| n > 0);

    let constructed = |page: &Value| {
        page["hints"].as_array().is_some_and(|hints| {
            hints.iter().any(|h| {
                h.as_str().is_some_and(|h| {
                    h.contains("runs where `Circle` is called")
                        && h.contains("the 1 call(s) of `Circle`")
                        && h.contains("lower bound")
                })
            })
        })
    };
    let constructor = session.ask(&["refs", &at("__init__")]);
    assert_eq!(
        constructor["count"], 0,
        "the fixture never names the constructor: {constructor}"
    );
    assert!(constructed(&constructor), "{constructor}");
    let callers = session.ask(&["callers", &at("__init__")]);
    assert!(callers.get("callers_status").is_none(), "{callers}");
    assert!(!constructed(&callers), "{callers}");
    let named: Vec<(&str, Option<u64>)> = callers["items"]
        .as_array()
        .expect("callers")
        .iter()
        .map(|item| {
            (
                item["name"].as_str().unwrap(),
                item["call_site"]["line"].as_u64(),
            )
        })
        .collect();
    assert_eq!(named, [("describe", Some(7))], "{callers}");

    let class = session.ask(&["refs", &at("Circle")]);
    assert!(counted(&class), "the fixture builds a `Circle`: {class}");
    assert!(
        class["hints"].as_array().is_none_or(|h| h
            .iter()
            .all(|x| !x.as_str().is_some_and(|s| s.contains("not evidence")))),
        "a type that IS referenced needs no such qualifier: {class}"
    );

    // `impact` publishes a `risk` verdict derived from the same count, so it
    // is the surface where an unqualified zero does the most damage.
    let (line, column) = find_identifier(&geometry, "__init__", 1);
    let loc = format!("packages/core/src/fixture_core/geometry.py:{line}:{column}");
    for command in ["impact", "context"] {
        let page = run_in_fixture(&[command.to_string(), loc.clone()]);
        assert_eq!(page["refs"]["count"], 0, "{command}: {page}");
        assert!(
            page["hints"].as_array().is_some_and(|h| h
                .iter()
                .any(|x| x.as_str().is_some_and(|s| s.contains("Circle")))),
            "{command} publishes the same zero and must qualify it the same way: {page}"
        );
    }
}

/// A changed parameter or local belongs to its function, which is what
/// callers and tests name and what `diff-impact` counts references for; a
/// function renamed with its parameters is the old name deleted and the new
/// one added.
#[test]
#[ignore = "requires ty; run: cargo test --test lang_fixtures -- --ignored"]
fn diff_impact_hands_a_changed_local_to_its_function() {
    require("ty");
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    let git = |args: &[&str]| {
        let status = Command::new("git")
            .args(args)
            .current_dir(repo)
            .stdout(Stdio::null())
            .status()
            .expect("git");
        assert!(status.success(), "git {args:?}");
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "t@example.com"]);
    git(&["config", "user.name", "t"]);
    std::fs::write(
        repo.join("m.py"),
        "def compute(a):\n    total = a + 1\n    return total\n\n\n\
         def old_name(a):\n    return a\n\n\n\
         def use():\n    return compute(1) + old_name(2)\n",
    )
    .unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-qm", "one"]);
    std::fs::write(
        repo.join("m.py"),
        "def compute(a, b=0):\n    total = a + 2\n    return total\n\n\n\
         def new_name(a):\n    return a\n\n\n\
         def use():\n    return compute(1) + old_name(2)\n",
    )
    .unwrap();

    let output = symora()
        .args(["diff-impact", "--format", "compact"])
        .current_dir(repo)
        .env("SYMORA_NO_DAEMON", "1")
        .stderr(Stdio::null())
        .output()
        .expect("run symora");
    let page: Value = common::parse_response(&output.stdout).expect("JSON on stdout");
    let rows: Vec<String> = page["changes"]["items"]
        .as_array()
        .expect("changes")
        .iter()
        .map(|c| format!("{} {}", c["name"], c["change_type"]))
        .collect();
    assert_eq!(
        rows,
        [r#""compute" "modified""#, r#""new_name" "added""#],
        "{page}"
    );
    assert_eq!(page["deleted"]["items"][0]["name"], "old_name", "{page}");
    assert!(
        page["changes"]["items"][0]["refs"].is_u64(),
        "ty answered, so the function's references are counted: {page}"
    );
}

/// A class's lines that none of its members covers — its decorator, its
/// bases, a comment between its members — are the class's: a change to any
/// one of them modifies the class, as ty's range for it says.
#[test]
#[ignore = "requires ty; run: cargo test --test lang_fixtures -- --ignored"]
fn diff_impact_gives_a_class_the_lines_no_member_covers() {
    require("ty");
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    let git = |args: &[&str]| {
        let status = Command::new("git")
            .args(args)
            .current_dir(repo)
            .stdout(Stdio::null())
            .status()
            .expect("git");
        assert!(status.success(), "git {args:?}");
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "t@example.com"]);
    git(&["config", "user.name", "t"]);
    let service = |decorator: &str, bases: &str, between: &str| {
        format!(
            "import dataclasses\n\n\nclass Base:\n    pass\n\n\nclass Mixin:\n    pass\n\n\n\
             @dataclasses.dataclass{decorator}\nclass Service(\n{bases}):\n    \
             name: str = \"\"\n{between}\n    def run(self):\n        return self.name\n"
        )
    };
    std::fs::write(repo.join("svc.py"), service("", "    Base,\n", "")).unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-qm", "one"]);

    for (change, content) in [
        ("decorator", service("(frozen=True)", "    Base,\n", "")),
        ("bases", service("", "    Base,\n    Mixin,\n", "")),
        (
            "between members",
            service("", "    Base,\n", "    # runs it\n"),
        ),
    ] {
        std::fs::write(repo.join("svc.py"), content).unwrap();
        let output = symora()
            .args(["diff-impact", "--format", "compact"])
            .current_dir(repo)
            .env("SYMORA_NO_DAEMON", "1")
            .stderr(Stdio::null())
            .output()
            .expect("run symora");
        let page: Value = common::parse_response(&output.stdout).expect("JSON on stdout");
        let rows: Vec<String> = page["changes"]["items"]
            .as_array()
            .expect("changes")
            .iter()
            .map(|c| format!("{} {}", c["name"], c["change_type"]))
            .collect();
        assert_eq!(rows, [r#""Service" "modified""#], "{change}: {page}");
        assert!(
            page["changes"]["items"][0]["refs"].is_u64(),
            "{change}: ty answered, so the class's references are counted: {page}"
        );
    }
}

/// A variable is edited as its whole assignment. One that binds several names
/// is the whole declaration of each, so a declaration inserted after one goes
/// after all of it, and deleting one is refused rather than taking the
/// others, as is deleting a name an assignment binds along with an attribute.
/// The line of a function's head addresses the function.
#[test]
#[ignore = "requires ty; run: cargo test --test lang_fixtures -- --ignored"]
fn a_variable_ty_answers_for_is_edited_as_its_whole_assignment() {
    require("ty");
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    let status = Command::new("git")
        .args(["init", "-q"])
        .current_dir(repo)
        .status()
        .expect("git");
    assert!(status.success());
    std::fs::write(
        repo.join("svc.py"),
        "class Service:\n    timeout = 30\n\n    def start(self):\n        return self.timeout\n\n\n\
         LIMIT = 5\nunused = shared = dict(\n    a=1,\n)\nTOTAL = Service.timeout = 60\n\
         def handle(cart):\n    return cart\n",
    )
    .unwrap();
    let run = |args: &[&str]| -> Value {
        let output = symora()
            .args(args)
            .args(["--format", "compact"])
            .current_dir(repo)
            .env("SYMORA_NO_DAEMON", "1")
            .stderr(Stdio::null())
            .output()
            .expect("run symora");
        common::parse_response(&output.stdout).expect("JSON on stdout")
    };

    let listed = run(&["symbols", "svc.py"]);
    assert_eq!(listed["backend"], "document", "ty answered: {listed}");
    for (symbol, line) in [("Service/timeout", 2), ("LIMIT", 8)] {
        let preview = run(&["edit", "delete", "svc.py", "--symbol", symbol, "--dry-run"]);
        assert_eq!(preview["lines"]["start"], line, "{symbol}: {preview}");
        assert_eq!(preview["lines"]["end"], line, "{symbol}: {preview}");
    }
    let inserted = run(&[
        "edit",
        "insert-after",
        "svc.py",
        "--symbol",
        "shared",
        "--code",
        "OTHER = 1",
        "--dry-run",
    ]);
    assert_eq!(inserted["lines"]["start"], 9, "{inserted}");
    assert_eq!(inserted["lines"]["end"], 11, "{inserted}");
    let refused = run(&[
        "edit",
        "delete",
        "svc.py",
        "--symbol",
        "unused",
        "--dry-run",
    ]);
    assert_eq!(refused["error"]["code"], "unsupported", "{refused}");
    let message = refused["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("'shared'"), "{refused}");
    let refused = run(&["edit", "delete", "svc.py", "--symbol", "TOTAL", "--dry-run"]);
    assert_eq!(refused["error"]["code"], "unsupported", "{refused}");
    let addressed = run(&[
        "edit",
        "insert-before",
        "svc.py:13",
        "--code",
        "# x",
        "--dry-run",
    ]);
    assert_eq!(addressed["target_symbol"], "handle", "{addressed}");
}

/// ty renames one declaration of a Python member and leaves those that override
/// it, or that it overrides, with the old name. All are renamed, from whichever
/// is asked about: past a class that declares none, and across the bases of a
/// class with several. What only shares the name keeps it, and what is declared
/// outside the project is named, as is a use through `super()` that ty does not
/// resolve.
#[test]
#[ignore = "requires ty; run: cargo test --test lang_fixtures -- --ignored"]
fn a_python_member_is_renamed_with_every_override() {
    require("ty");
    let fee = "class Fee:\n    def charge(self): ...\n\n\n\
               class Late(Fee):\n    def charge(self): ...\n";
    let pay = "from threading import Thread\n\nfrom fee import Fee\n\n\n\
               class Base:\n    kind = 1\n    __rate = 1\n\n    def charge(self): ...\n\n\n\
               class Gateway(Base): ...\n\n\n\
               class Card(Gateway):\n    kind = 2\n    __rate = 2\n\n    \
               def charge(self):\n        return super().charge() + super().kind\n\n\n\
               class Mixed(Card, Fee):\n    def charge(self): ...\n\n\n\
               class Other:\n    def charge(self): ...\n\n\n\
               class Worker(Thread):\n    def run(self):\n        super().run()\n\n\n\
               Card().charge()\nOther().charge()\n";
    let repo = repository(&[("fee.py", fee), ("pay.py", pay)]);
    let session = Session::new(
        "a_python_member_is_renamed_with_every_override",
        repo.path(),
    );
    let file = repo.path().join("pay.py");
    let at = |name: &str, occurrence| {
        let (line, column) = find_identifier(&file, name, occurrence);
        format!("pay.py:{line}:{column}")
    };
    let edits = |name: &str, occurrence| {
        let page = session.ask(&["rename", &at(name, occurrence), "renamed", "--dry-run"]);
        let count = page["items"][0]["edit_count"].as_u64();
        (count.unwrap_or_else(|| panic!("{page}")), page)
    };
    let (attributes, kind) = edits("kind", 1);
    assert_eq!(attributes, 3, "an attribute is a member too: {kind}");
    assert_eq!(edits("__rate", 1).0, 1, "no class overrides another's");
    let (runs, worker) = edits("run", 1);
    assert!(
        runs == 1 && worker["hints"].to_string().contains("`Thread/run`"),
        "{worker}"
    );

    let applied = session.ask(&["rename", &at("charge", 6), "bill"]);
    assert!(applied.get("error").is_none(), "{applied}");
    let read = |name: &str| std::fs::read_to_string(repo.path().join(name)).unwrap();
    assert_eq!(read("fee.py"), fee.replace("charge", "bill"));
    let other = "class Other:\n    def charge";
    let expected = pay
        .replace("charge", "bill")
        .replace(&other.replace("charge", "bill"), other)
        .replace("Other().bill", "Other().charge");
    assert_eq!(read("pay.py"), expected);
}

/// What a value of either of two classes is asked for, either may answer, and a name
/// may be declared under each side of a condition. ty renames the one asked about
/// with the use, and the other is told.
#[test]
#[ignore = "requires ty; run: cargo test --test lang_fixtures -- --ignored"]
fn a_python_member_a_renamed_use_may_run_as_well_is_told() {
    require("ty");
    let source = "import io\n\n\nclass One:\n    def close(self): ...\n\n\n\
                  class Two:\n    def close(self): ...\n    def open(self): ...\n\n\n\
                  def shut(one: One, either: One | Two, file: Two | io.StringIO):\n    \
                  one.close()\n    either.close()\n    file.close()\n    either.open()\n\n\n\
                  if io:\n    def alone(): ...\nelse:\n    def alone(): ...\n";
    let repo = repository(&[("a.py", source)]);
    let session = Session::new("a_python_member_a_renamed_use_may_run", repo.path());
    let hints = |at: &str| {
        let page = session.ask(&["rename", at, "renamed", "--dry-run"]);
        assert_eq!(page["count"], 1, "{page}");
        page["hints"].to_string()
    };
    let one = hints("a.py:5:9");
    assert!(
        one.contains("a.py:9:9, as at a.py:15:12") && one.contains("symora rename -- 'a.py:9:9'"),
        "{one}"
    );
    let two = hints("a.py:9:9");
    assert!(two.contains("a.py:5:9, one outside the project"), "{two}");
    assert_eq!(hints("a.py:10:9"), "null");
    let alone = hints("a.py:21:9");
    assert!(alone.contains("symora rename -- 'a.py:23:9'"), "{alone}");

    let repo = repository(&[
        ("win.py", "def slot(): ...\n"),
        ("nix.py", "def slot(): ...\n"),
        (
            "slots.py",
            "import sys\nif sys.platform == \"win32\":\n    from win import slot\nelse:\n    \
             from nix import slot\n",
        ),
    ]);
    let session = Session::new("a_python_name_either_import_gives", repo.path());
    for (at, other) in [("win.py:1:5", "nix.py:1:5"), ("nix.py:1:5", "win.py:1:5")] {
        let page = session.ask(&["rename", at, "renamed", "--dry-run"]);
        assert!(page["hints"].to_string().contains(other), "{page}");
    }
}

/// What a program does with text cannot be told, so a rename says where the old name
/// stays as it: alone in a file it edits, or in a path that comes to it, wherever the
/// project writes one.
#[test]
#[ignore = "requires ty; run: cargo test --test lang_fixtures -- --ignored"]
fn text_that_keeps_the_old_name_of_a_python_rename_is_told() {
    require("ty");
    let repo = repository(&[
        (
            "node.py",
            "class Node:\n    fields = (\"left\", \"right\")\n    left: int = 1\n\n\n\
             def main(): ...\n",
        ),
        ("other.py", "sides = [\"left\"]\n"),
        (
            "test_node.py",
            "patch(\"node.Node.left\", 2)\npatch(\"other.left\", 2)\nrun(\"node:Node.left.real\")\n",
        ),
        ("README.md", "`Node.left` is a side, and left is left.\n"),
        (
            "pyproject.toml",
            "[project.scripts]\nnode = \"node:main\"\nmain = \"other:main\"\n",
        ),
        (
            "Dockerfile",
            "FROM scratch\nCMD [\"uvicorn\", \"node:main\"]\n",
        ),
    ]);
    let session = Session::new("text_that_keeps_the_old_name", repo.path());
    for (at, told) in [
        (
            "node.py:3:5",
            "4 line(s) keep the old name in a string or outside the code: node.py:2, \
             test_node.py:1, test_node.py:3, README.md:1.",
        ),
        (
            "node.py:1:7",
            "2 line(s) keep the old name in a string or outside the code: test_node.py:1, \
             test_node.py:3.",
        ),
        (
            "node.py:6:5",
            "2 line(s) keep the old name in a string or outside the code: Dockerfile:2, \
             pyproject.toml:2.",
        ),
    ] {
        let page = session.ask(&["rename", at, "first", "--dry-run"]);
        assert!(page["hints"].to_string().contains(told), "{page}");
    }
}

/// A rename edits what declares the name or nothing. ty gives the uses alone of what a
/// library declares, and of a module, which its file names.
#[test]
#[ignore = "requires ty; run: cargo test --test lang_fixtures -- --ignored"]
fn a_python_name_whose_declaration_stays_is_not_renamed() {
    require("ty");
    let repo = repository(&[
        ("orders.py", "def make(): return 1\n"),
        (
            "app.py",
            "import json as j\nimport orders\nfrom typing import cast\n\
             j.dumps(1, indent=2)\ncast(int, orders.make())\n",
        ),
    ]);
    let session = Session::new("a_name_whose_declaration_stays", repo.path());
    for (at, why) in [
        ("app.py:1:8", "is the module"),
        ("app.py:2:8", "is the module orders.py"),
        ("app.py:3:20", "have its import say `as renamed`"),
        ("app.py:4:3", "json/__init__.py"),
        ("app.py:4:12", "`indent` is declared in"),
        ("app.py:5:1", "typing.py"),
        ("app.py:5:6", "`int` is declared in"),
    ] {
        let page = session.ask(&["rename", at, "renamed", "--dry-run"]);
        assert_eq!(page["error"]["code"], "unsupported", "{at}: {page}");
        let message = page["error"]["message"].as_str().unwrap();
        assert!(message.contains(why), "{at}: {message}");
    }
    let page = session.ask(&["rename", "app.py:1:16", "renamed", "--dry-run"]);
    assert_eq!(page["items"][0]["edit_count"], 2, "{page}");
}

/// Every server finds the name in the files of a library kept below the root, where no git
/// gives them back, and writes the new one over it or over the uses alone.
#[test]
#[ignore = "requires language servers; run: cargo test --test lang_fixtures -- --ignored"]
fn what_a_library_below_the_root_declares_is_not_renamed() {
    let cases: [(&str, &str, &[(&str, &str)]); 5] = [
        (
            "ty",
            "app.py:3:1",
            &[
                ("ty.toml", "[environment]\nextra-paths = [\"deps\"]\n"),
                ("deps/lib1.py", "def greet(): ...\n"),
                ("app.py", "from lib1 import greet\n\ngreet()\n"),
            ],
        ),
        (
            "tsc",
            "app.ts:2:5",
            &[
                ("tsconfig.json", "{\"files\": [\"app.ts\"]}"),
                ("deps/lib1.ts", "export function greet() {}\n"),
                (
                    "app.ts",
                    "import * as l from \"./deps/lib1\";\nl.greet();\n",
                ),
            ],
        ),
        (
            "gopls",
            "main.go:5:21",
            &[
                ("go.mod", "module ex.com/app\n\ngo 1.24\n"),
                ("deps/lib1/a.go", "package lib1\n\nfunc Greet() {}\n"),
                (
                    "main.go",
                    "package main\n\nimport \"ex.com/app/deps/lib1\"\n\nfunc main() { lib1.Greet() }\n",
                ),
            ],
        ),
        (
            "rust-analyzer",
            "src/main.rs:1:19",
            &[
                (
                    "Cargo.toml",
                    "[package]\nname = \"app\"\nedition = \"2024\"\n[dependencies]\nlib1.path = \"deps/lib1\"\n",
                ),
                (
                    "deps/lib1/Cargo.toml",
                    "[package]\nname = \"lib1\"\nedition = \"2024\"\n",
                ),
                ("deps/lib1/src/lib.rs", "pub fn greet() {}\n"),
                ("src/main.rs", "fn main() { lib1::greet(); }\n"),
            ],
        ),
        (
            "clangd",
            "main.cpp:2:21",
            &[
                ("deps/lib1.h", "int greet();\n"),
                (
                    "main.cpp",
                    "#include \"deps/lib1.h\"\nint main() { return greet(); }\n",
                ),
            ],
        ),
    ];
    for (server, at, sources) in cases {
        require(server);
        let repo = repository(sources);
        std::fs::write(repo.path().join(".gitignore"), "deps\ntarget\n").unwrap();
        let session = Session::new(&format!("a_library_read_by_{server}"), repo.path());
        session.ask(&["symbols", at.split(':').next().unwrap()]);
        let page = session.ask(&["rename", at, "Renamed", "--accept-unconfirmed"]);
        let message = page["error"]["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("no source of this project"),
            "{server}: {page}"
        );
        for (file, content) in sources {
            let now = std::fs::read_to_string(repo.path().join(file)).unwrap();
            assert_eq!(now, *content, "{server} wrote {file}");
        }
    }
}

/// A module and the stub beside it declare one thing, which runs by the one and is
/// checked by the other. ty counts the uses for the stub alone, and renames the two apart.
#[test]
#[ignore = "requires ty; run: cargo test --test lang_fixtures -- --ignored"]
fn a_python_module_and_its_stub_are_renamed_as_one() {
    require("ty");
    let repo = repository(&[
        (
            "shop.py",
            "class Box:\n    def weigh(self, unit): ...\n\n\ndef pay(amount): ...\ndef lonely(): ...\n",
        ),
        (
            "shop.pyi",
            "def pay(amount: int) -> int: ...\nclass Box:\n    def weigh(self, unit: str) -> int: ...\n\
             def lonely() -> None: ...\n",
        ),
        (
            "app.py",
            "from shop import Box, pay\n\npay(amount=1)\nBox().weigh(unit=\"g\")\n\n\n\
             class Crate(Box):\n    def weigh(self, unit): ...\n",
        ),
    ]);
    let session = Session::new("a_module_and_its_stub", repo.path());
    for (places, edits) in [
        (["shop.py:5:5", "shop.pyi:1:5", "app.py:3:1"], 2),
        (["shop.py:5:9", "shop.pyi:1:9", "app.py:3:5"], 1),
        (["shop.py:2:9", "shop.pyi:3:9", "app.py:4:7"], 2),
    ] {
        for at in places {
            let page = session.ask(&["rename", at, "renamed", "--dry-run"]);
            let count = |file: &str| {
                let items = page["items"]
                    .as_array()
                    .unwrap_or_else(|| panic!("{at}: {page}"));
                let edited = items.iter().find(|item| item["file"] == file);
                edited.map_or(0, |item| item["edit_count"].as_u64().unwrap())
            };
            let counted = ["shop.py", "shop.pyi", "app.py"].map(count);
            assert_eq!(counted, [1, 1, edits], "{at}: {page}");
        }
    }
    for at in ["shop.py:6:5", "shop.pyi:4:5"] {
        let page = session.ask(&["refs", at]);
        assert_eq!(page["count"], 0, "{page}");
    }
}

/// A package the environment does not hold leads from the files that import it to
/// nothing, and the configuration the hint names has their uses counted.
#[test]
#[ignore = "requires ty; run: cargo test --test lang_fixtures -- --ignored"]
fn python_uses_behind_an_import_that_leads_to_nothing_are_told() {
    require("ty");
    let repo = repository(&[
        ("svc/src/cart/__init__.py", ""),
        (
            "svc/src/cart/shop.py",
            "class Order:\n    def pay(self): ...\n\n\ndef settle(way): ...\n",
        ),
        (
            "svc/tests/test_shop.py",
            "from cart.shop import Order, settle\n\nOrder().pay()\nsettle(way=1)\n",
        ),
        ("other.py", "from missing import Order\n\nOrder().pay()\n"),
        // A directory without an `__init__.py` is a package, which lies in no file.
        ("rack/bins.py", "def make(): ...\n"),
        (
            "tools/own.py",
            "from rack import bins\n\n\nclass Own:\n    def make(self): ...\n",
        ),
        (
            "other/own.py",
            "from rack import *\n\n\nclass Own:\n    def make(self): ...\n",
        ),
        (
            "example.py",
            "\"\"\"Use it so::\n\n    from cart.shop import Order, settle\n    \
             Order().pay(way=1)\n\"\"\"\n",
        ),
    ]);
    let session = Session::new("an_import_that_leads_to_nothing", repo.path());
    let places = [
        "svc/src/cart/shop.py:1:7",
        "svc/src/cart/shop.py:2:9",
        "svc/src/cart/shop.py:5:5",
        "svc/src/cart/shop.py:5:12",
    ];
    for at in places {
        let page = session.ask(&["refs", at]);
        assert_eq!(page["indexing"], "partial", "{page}");
        let told = page["hints"].to_string();
        assert!(
            told.contains("1 file(s) use the name and import `cart.shop`")
                && told.contains("svc/tests/test_shop.py"),
            "{told}"
        );
        let refused = session.ask(&["rename", at, "renamed"]);
        assert_eq!(refused["error"]["code"], "precondition_failed", "{refused}");
    }
    let page = session.ask(&["refs", "rack/bins.py:1:5"]);
    assert_eq!(page["count"], 0, "{page}");
    assert!(page.get("indexing").is_none(), "{page}");

    let config = "[environment]\nroot = [\"./svc/src\"]\n";
    std::fs::write(repo.path().join("ty.toml"), config).unwrap();
    for at in places {
        let page = session.ask(&["refs", at]);
        assert_eq!(files(&page, "items"), ["svc/tests/test_shop.py"], "{page}");
        assert!(page.get("indexing").is_none(), "{page}");
    }
}

/// What an import calls a name is renamed with every use of it, whichever of them is
/// asked about: ty takes the one made through the module for a use of what is imported.
#[test]
#[ignore = "requires ty; run: cargo test --test lang_fixtures -- --ignored"]
fn a_name_a_package_gives_is_renamed_where_it_is_taken_of_the_package() {
    require("ty");
    let repo = repository(&[
        (
            "shop/__init__.py",
            "from .orders import make as build\nfrom .orders import kept as kept\n__all__ = [\"build\"]\n",
        ),
        (
            "shop/orders.py",
            "def make(): return 1\ndef kept(): return 1\nbuild = 1\n",
        ),
        (
            "app.py",
            "import shop\nimport shop.orders\nfrom shop import build\nshop.build()\nbuild()\n\
             shop.orders.build\nshop.kept()\n",
        ),
    ]);
    let session = Session::new("a_name_a_package_gives", repo.path());
    let edited = |at: &str| {
        let page = session.ask(&["rename", at, "renamed", "--dry-run"]);
        let items = page["items"].as_array().unwrap_or_else(|| panic!("{page}"));
        let counts = items.iter().map(|item| {
            let file = item["file"].as_str().unwrap().to_string();
            (file, item["edit_count"].as_u64().unwrap())
        });
        counts.collect::<std::collections::BTreeMap<String, u64>>()
    };
    let file = |name: &str, count| (name.to_string(), count);
    for at in [
        "app.py:4:6",
        "app.py:5:1",
        "app.py:3:18",
        "shop/__init__.py:1:29",
    ] {
        assert_eq!(
            edited(at),
            [file("app.py", 3), file("shop/__init__.py", 2)].into(),
            "{at}"
        );
    }
    let whole = [
        file("app.py", 1),
        file("shop/__init__.py", 2),
        file("shop/orders.py", 1),
    ];
    for at in ["app.py:7:6", "shop/__init__.py:2:21", "shop/orders.py:2:5"] {
        assert_eq!(edited(at), whole.clone().into(), "{at}");
    }
}

/// ty assumes no operating system where it is asked about symbols, so a use on
/// another one is counted. A name declared for each system is then any of them
/// at once, which a check of the project does not say and a diagnosis must not.
#[test]
#[ignore = "requires ty; run: cargo test --test lang_fixtures -- --ignored"]
fn a_python_file_is_diagnosed_for_its_own_platform_alone() {
    require("ty");
    let source = "import sys\n\n\nclass Job:\n    def stop(self): ...\n\n\n\
                  if sys.platform == \"win32\":\n    Job().stop()\n    name = 1\nelse:\n    \
                  name = \"job\"\nname.upper()\n";
    let repo = repository(&[("app.py", source)]);
    let session = Session::new(
        "a_python_file_is_diagnosed_for_its_own_platform",
        repo.path(),
    );
    let errors = || {
        let page = session.ask(&["diagnostics", "app.py"]);
        let items = page["items"].as_array().unwrap_or_else(|| panic!("{page}"));
        let faults = items.iter().filter(|item| item["severity"] != "hint");
        faults
            .map(|item| item["line"].as_u64().unwrap())
            .collect::<Vec<_>>()
    };
    assert!(errors().is_empty());
    assert_eq!(session.ask(&["refs", "app.py:5"])["count"], 1);
    std::fs::write(repo.path().join("app.py"), format!("{source}Job().go()\n")).unwrap();
    assert_eq!(errors(), [14]);
}

/// gopls publishes what does not compile first and what its analyses find a while
/// later, and of a file in no build nothing at first. The first answer that is one holds all.
#[test]
#[ignore = "requires gopls; run: cargo test --test lang_fixtures -- --ignored"]
fn a_go_file_is_diagnosed_whole_from_the_first() {
    require("gopls");
    let repo = repository(&[
        ("go.mod", "module example.com/x\n\ngo 1.24\n"),
        (
            "main.go",
            "package main\n\nimport \"fmt\"\n\nfunc main() { fmt.Printf(\"%d\", \"a\") }\n",
        ),
        ("tagged.go", "//go:build release\n\npackage main\n"),
    ]);
    let session = Session::new("a_go_file_is_diagnosed_whole", repo.path());
    for (file, said) in [("main.go", "wrong type"), ("tagged.go", "build tags")] {
        let page = session.settled(
            &["diagnostics", file],
            |page| page["status"] != "unconfirmed",
            "gopls says what it finds",
        );
        assert_eq!(page["count"], 1, "{page}");
        let message = page["items"][0]["message"].as_str().unwrap();
        assert!(message.contains(said), "{message}");
    }
}

/// A member given a name that a class above or below its own declares hides it
/// or is hidden by it, and no check of the program says so.
#[test]
#[ignore = "requires ty, tsc 7 and clangd; run: cargo test --test lang_fixtures -- --ignored"]
fn a_rename_onto_a_name_of_a_class_above_or_below_is_told() {
    let python = "import threading\n\n\nclass Top(threading.Thread):\n    def close(self): ...\n\
                  class Mid(Top):\n    def __init__(self):\n        self.memo = 1\n\
                  class Low(Mid):\n    def halt(self): ...\n";
    let typescript = "class Top {\n  close() {}\n}\nclass Mid extends Top {\n  memo = 1;\n}\n\
                      class Low extends Mid {\n  halt() {}\n}\n";
    let cpp = "struct Top {\n  void close() {}\n};\nstruct Mid : Top {\n  int memo = 1;\n};\n\
               struct Low : Mid {\n  void halt() {}\n};\n";
    for (server, file, source, close, memo, halt) in [
        ("ty", "a.py", python, "5:9", "8:14", "10:9"),
        ("tsc", "a.ts", typescript, "2:3", "5:3", "8:3"),
        ("clangd", "a.cpp", cpp, "2:8", "5:7", "8:8"),
    ] {
        require(server);
        let repo = repository(&[(file, source)]);
        let session = Session::new(&format!("a_rename_onto_a_name_{server}"), repo.path());
        let told = |at: &str, new_name: &str| {
            let page = session.ask(&["rename", &format!("{file}:{at}"), new_name, "--dry-run"]);
            assert_eq!(page["count"], 1, "{page}");
            let hints = page["hints"].as_array().into_iter().flatten();
            let mut hints = hints.filter_map(|hint| hint.as_str());
            hints
                .find(|hint| hint.contains("already names something else"))
                .map(String::from)
        };
        let line = |at: &str| format!("{file}:{}", at.split(':').next().unwrap());
        for (at, new_name, taken) in [
            (close, "memo", memo),
            (close, "halt", halt),
            (memo, "close", close),
            (memo, "halt", halt),
            (halt, "close", close),
            (halt, "memo", memo),
        ] {
            let hint = told(at, new_name).unwrap_or_else(|| panic!("{file}:{at} to {new_name}"));
            assert!(hint.contains(&line(taken)), "{hint}");
        }
        assert_eq!(told(halt, "other"), None);
        if server == "ty" {
            let hint = told(halt, "start").expect("a base outside the project is read");
            assert!(hint.contains("threading.py"), "{hint}");
        }
    }
}

/// gopls started where `go` is not to be found answers nothing from then on. The
/// command is told why, and the next one, run where it is, has another started.
#[test]
#[cfg(unix)]
#[ignore = "requires gopls; run: cargo test --test lang_fixtures -- --ignored"]
fn a_gopls_that_loaded_no_workspace_says_why_and_is_replaced() {
    require("gopls");
    let repo = repository(&[
        ("go.mod", "module example.com/x\n\ngo 1.24\n"),
        (
            "main.go",
            "package main\n\nfunc run() {}\n\nfunc main() { run() }\n",
        ),
    ]);
    let found = Command::new("which").arg("gopls").output().unwrap();
    let gopls = String::from_utf8(found.stdout).unwrap();
    let tools = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(gopls.trim(), tools.path().join("gopls")).unwrap();
    let session = Session::new("a_gopls_that_loaded_no_workspace", repo.path());
    for asked in [["refs", "main.go:3:6"], ["diagnostics", "main.go"]] {
        let mut without_go = session.daemon.command(repo.path());
        without_go.args(asked).args(["--format", "compact"]);
        let refused = without_go.env("PATH", tools.path()).output().unwrap();
        let refused = common::parse_response(&refused.stdout).unwrap();
        assert_eq!(refused["error"]["code"], "lsp_unavailable", "{refused}");
        let message = refused["error"]["message"].as_str().unwrap();
        assert!(message.contains("go command required"), "{message}");
    }

    let answered = session.ask(&["refs", "main.go:3:6"]);
    assert_eq!(answered["count"], 1, "{answered}");
    session.daemon.assert_serving();
}

/// An entry of `__all__` is left dangling by the delete of what it names,
/// though ty counts it as no reference: the guard refuses over it and says
/// where it is, and a delete without the guard lists it.
#[test]
#[ignore = "requires ty; run: cargo test --test lang_fixtures -- --ignored"]
fn a_delete_counts_the_python_export_it_leaves_dangling() {
    require("ty");
    let repo = repository(&[
        (
            "core.py",
            "def exported():\n    return 1\n\n\n__all__ = [\"exported\"]\n",
        ),
        ("hub.py", "from core import *\n\n__all__ = [\"exported\"]\n"),
    ]);
    let delete = |guard: &[&str]| -> Value {
        let output = symora()
            .args(["edit", "delete", "core.py", "--symbol", "exported"])
            .args(guard)
            .current_dir(repo.path())
            .env("SYMORA_NO_DAEMON", "1")
            .output()
            .unwrap();
        common::parse_response(&output.stdout).unwrap()
    };
    let refused = delete(&["--expect-no-references"]);
    assert_eq!(refused["error"]["code"], "precondition_failed", "{refused}");
    let hint = refused["error"]["hint"].as_str().unwrap();
    assert!(
        hint.contains("`__all__`: core.py:5:13, hub.py:3:13"),
        "{hint}"
    );

    let deleted = delete(&[]);
    let dangling = &deleted["dangling_references"];
    assert_eq!(dangling["count"], 2, "{deleted}");
    assert_eq!(dangling["items"][0]["line"], 1, "{deleted}");
    let left = std::fs::read_to_string(repo.path().join("core.py")).unwrap();
    assert_eq!(left, "__all__ = [\"exported\"]\n");
}

/// ty gives the construction of a class as a call of the class, which calls
/// nothing itself: a chain runs on through the constructor it runs, the
/// class's own or the one it inherits.
#[test]
#[ignore = "requires ty; run: cargo test --test lang_fixtures -- --ignored"]
fn a_call_path_runs_through_a_python_constructor() {
    require("ty");
    let repo = repository(&[
        ("net.py", "def connect():\n    return 1\n"),
        (
            "base.py",
            "from net import connect\n\n\nclass Base:\n    def __init__(self):\n        connect()\n",
        ),
        (
            "app.py",
            "from base import Base\n\n\nclass Service(Base):\n    pass\n\n\n\
             def own():\n    return Base()\n\n\ndef inherited():\n    return Service()\n",
        ),
    ]);
    for (from, class) in [("app.py:8", "Base"), ("app.py:12", "Service")] {
        let output = symora()
            .args(["callees", from, "--to", "net.py:1", "--format", "compact"])
            .current_dir(repo.path())
            .env("SYMORA_NO_DAEMON", "1")
            .output()
            .unwrap();
        let answer: Value = common::parse_response(&output.stdout).unwrap();
        assert_eq!(answer["found"], true, "{answer}");
        let frames: Vec<&str> = answer["chain"]
            .as_array()
            .unwrap()
            .iter()
            .map(|frame| frame["name"].as_str().unwrap())
            .collect();
        assert_eq!(frames, [class, "connect"], "{answer}");
    }
}

/// ty searches for references in the files the project type-checks. One that
/// checks its sources alone still has its tests' uses counted, and so have the
/// files only an ignore file other than `.gitignore` leaves out.
#[test]
#[ignore = "requires ty; run: cargo test --test lang_fixtures -- --ignored"]
fn a_project_that_narrows_what_ty_checks_is_searched_whole() {
    require("ty");
    let repo = repository(&[
        (
            "pyproject.toml",
            "[project]\nname = \"narrow\"\nversion = \"0\"\n\n\
             [tool.ty.src]\ninclude = [\"src\"]\nexclude = [\"tests\"]\n",
        ),
        ("src/m.py", "def target():\n    return 1\n"),
        ("tests/test_m.py", "from m import target\n\ntarget()\n"),
        (".ignore", "generated.py\n"),
        ("src/generated.py", "from m import target\n"),
    ]);
    let session = Session::new(
        "a_project_that_narrows_what_ty_checks_is_searched_whole",
        repo.path(),
    );
    let refs = session.ask(&["refs", "src/m.py:1"]);
    let files: Vec<&str> = refs["items"]
        .as_array()
        .expect("references")
        .iter()
        .map(|item| item["file"].as_str().unwrap())
        .collect();
    assert_eq!(
        files,
        ["src/generated.py", "tests/test_m.py", "tests/test_m.py"],
        "{refs}"
    );
}

/// What git tracks is source to ty under a name it is told to skip, as what lies
/// beside it is not, from the moment git tracks it.
#[test]
#[ignore = "requires ty; run: cargo test --test lang_fixtures -- --ignored"]
fn a_use_is_counted_and_renamed_wherever_git_tracks_it() {
    require("ty");
    let using = "from m import target\n";
    let repo = repository(&[
        ("src/m.py", "def target():\n    return 1\n"),
        ("src/build/job.py", using),
        ("build/job.py", using),
        (".ci/scripts/nightly.py", using),
        (".ci/trees/other/job.py", using),
    ]);
    let session = Session::new(
        "a_use_is_counted_and_renamed_wherever_git_tracks_it",
        repo.path(),
    );
    let refs = || files(&session.ask(&["refs", "src/m.py:1"]), "items");
    assert_eq!(refs(), [""; 0]);
    let added = Command::new("git")
        .args(["add", "src", ".ci/scripts"])
        .current_dir(repo.path())
        .status();
    assert!(added.unwrap().success());
    assert_eq!(refs(), [".ci/scripts/nightly.py", "src/build/job.py"]);

    let rename = |at| session.ask(&["rename", at, "renamed", "--dry-run"]);
    assert_eq!(
        files(&rename("src/m.py:1"), "items"),
        [".ci/scripts/nightly.py", "src/build/job.py", "src/m.py"]
    );
    // A line of its body does not ask for the function to be renamed.
    assert_eq!(rename("src/m.py:2")["error"]["code"], "invalid_argument");
}

/// tsc is told of no exclusion, and the files no project includes are given to it
/// as they were last found.
#[test]
#[ignore = "requires tsc 7; run: cargo test --test lang_fixtures -- --ignored"]
fn a_use_in_a_hidden_file_reaches_tsc_once_git_tracks_it() {
    require("tsc");
    let using = "import { area } from \"../src/index.js\";\n\nexport const used = area(1);\n";
    let repo = repository(&[
        ("tsconfig.json", "{\"include\": [\"src\"]}\n"),
        (
            "src/index.ts",
            "export function area(r: number) {\n  return r;\n}\n",
        ),
        (".ops/a.ts", using),
    ]);
    let session = Session::new(
        "a_use_in_a_hidden_file_reaches_tsc_once_git_tracks_it",
        repo.path(),
    );
    let refs = || files(&session.ask(&["refs", "src/index.ts:1"]), "items");
    assert_eq!(refs(), [""; 0]);
    let added = Command::new("git")
        .args(["add", ".ops"])
        .current_dir(repo.path())
        .status();
    assert!(added.unwrap().success());
    assert_eq!(refs(), [".ops/a.ts"]);
}

/// tsc searches the projects it has loaded alone, so each answer here is of a
/// workspace whose projects no other references: the first one asked for, and
/// the one after a project joined.
#[test]
#[ignore = "requires tsc 7; run: cargo test --test lang_fixtures -- --ignored"]
fn tsc_finds_the_uses_in_projects_nothing_has_opened() {
    require("tsc");
    let project = "{\"compilerOptions\": {\"module\": \"nodenext\"}, \"include\": [\"src\"]}\n";
    let uses = |import: &str, call: &str| {
        format!(
            "import {import} from \"../../core/src/index.js\";\n\nexport const used = {call};\n"
        )
    };
    let repo = repository(&[
        ("core/tsconfig.json", project),
        (
            "core/src/index.ts",
            "export function area(radius: number): number {\n  return 3 * radius ** 2;\n}\n\
             export { area as surface };\nexport default function edge(): number {\n  return 1;\n}\n",
        ),
        ("named/tsconfig.json", project),
        ("named/src/a.ts", &uses("{ area }", "area(1)")),
        ("renamed/tsconfig.json", project),
        ("renamed/src/a.ts", &uses("{ surface }", "surface(1)")),
        ("default/tsconfig.json", project),
        ("default/src/a.ts", &uses("anything", "anything()")),
        // The project's own configuration leaves this one out.
        ("named/test/a.ts", &uses("{ area }", "area(2)")),
    ]);
    let session = Session::new(
        "tsc_finds_the_uses_in_projects_nothing_has_opened",
        repo.path(),
    );

    let renamed = session.ask(&["rename", "core/src/index.ts:1:17", "size", "--dry-run"]);
    assert_eq!(
        files(&renamed, "items"),
        ["core/src/index.ts", "named/src/a.ts", "named/test/a.ts"],
        "{renamed}"
    );
    let callers = session.ask(&["callers", "core/src/index.ts:1"]);
    assert_eq!(
        files(&callers, "items"),
        ["named/src/a.ts", "named/test/a.ts", "renamed/src/a.ts"],
        "{callers}"
    );
    let defaulted = session.ask(&["refs", "core/src/index.ts:5"]);
    assert_eq!(
        files(&defaulted, "items"),
        ["default/src/a.ts"],
        "{defaulted}"
    );

    let late = repo.path().join("late");
    std::fs::create_dir_all(late.join("src")).unwrap();
    std::fs::write(late.join("tsconfig.json"), project).unwrap();
    std::fs::write(late.join("src/a.ts"), uses("{ area }", "area(3)")).unwrap();
    session.settled(
        &["refs", "core/src/index.ts:1"],
        |page| files(page, "items").contains(&"late/src/a.ts".to_string()),
        "a project added while the server runs is searched",
    );
}

/// More files that no project includes than tsc is given at once: those that
/// spell the name are found, and where they are too many, or one is over the
/// size cap, the answer says it is short and no rename is applied from it.
#[test]
#[ignore = "requires tsc 7; run: cargo test --test lang_fixtures -- --ignored"]
fn tsc_uses_beyond_what_it_holds_open_are_found_by_name_or_disclosed() {
    require("tsc");
    let bulky = format!(
        "import {{ bulky }} from \"./core.js\";\nbulky(\"{}\");\n",
        "x".repeat(1 << 20)
    );
    let repo = repository(&[
        (
            "core.js",
            "export function common() {}\nexport function rare() {}\nexport function bulky() {}\n",
        ),
        ("bulky.js", &bulky),
        (".symora/config.toml", "[search]\nmax_file_size_mb = 1\n"),
    ]);
    for file in 0..120 {
        let name = if file == 119 { "rare" } else { "common" };
        std::fs::write(
            repo.path().join(format!("use{file:03}.js")),
            format!("import {{ {name} }} from \"./core.js\";\n{name}();\n"),
        )
        .unwrap();
    }
    let session = Session::new(
        "tsc_uses_beyond_what_it_holds_open_are_found_by_name_or_disclosed",
        repo.path(),
    );
    let rare = session.ask(&["refs", "core.js:2"]);
    assert_eq!(rare["count"], 2, "{rare}");
    assert_eq!(rare["indexing"], "unconfirmed", "{rare}");
    for line in [1, 3] {
        let short = session.ask(&["refs", &format!("core.js:{line}")]);
        assert_eq!(short["indexing"], "partial", "{short}");
    }
    let refused = session.ask(&["rename", "core.js:1:17", "usual", "--accept-unconfirmed"]);
    assert_eq!(refused["error"]["code"], "precondition_failed", "{refused}");
}

/// tsc answers for each file its configuration includes, also where the
/// project's ignore rules leave the file out. Every count leaves its uses out
/// alike and names it, at each depth of a caller graph; a rename edits it.
#[test]
#[ignore = "requires tsc 7; run: cargo test --test lang_fixtures -- --ignored"]
fn tsc_uses_in_ignored_files_are_named_wherever_they_are_not_counted() {
    require("tsc");
    let repo = repository(&[
        (".gitignore", "legacy\n"),
        ("tsconfig.json", "{\"include\": [\"src\", \"legacy\"]}\n"),
        ("src/total.ts", "export function total() {}\n"),
        (
            "src/mid.ts",
            "import { total } from \"./total\";\nexport function mid() {\n  total();\n}\n",
        ),
        (
            "legacy/direct.ts",
            "import { total } from \"../src/total\";\nfunction direct() {\n  total();\n}\n",
        ),
        (
            "legacy/deep.ts",
            "import { mid } from \"../src/mid\";\nfunction deep() {\n  mid();\n}\n",
        ),
    ]);
    let session = Session::new(
        "tsc_uses_in_ignored_files_are_named_wherever_they_are_not_counted",
        repo.path(),
    );
    let names = |page: &Value, file: &str| page["hints"].to_string().contains(file);

    let refs = session.ask(&["refs", "src/total.ts:1"]);
    assert_eq!(files(&refs, "items"), ["src/mid.ts"], "{refs}");
    let callers = session.ask(&["callers", "src/total.ts:1"]);
    assert_eq!(files(&callers, "items"), ["src/mid.ts"], "{callers}");
    let impact = session.ask(&["impact", "src/total.ts:1", "--depth", "2"]);
    assert_eq!(impact["blast_radius"]["transitive_callers"], 1, "{impact}");
    assert!(names(&impact, "legacy/deep.ts"), "{impact}");
    let listed = session.ask(&["symbols", "src/total.ts", "--refs"]);
    for page in [&refs, &callers, &impact, &listed] {
        assert!(names(page, "legacy/direct.ts"), "{page}");
    }

    let from_there = session.ask(&["refs", "legacy/direct.ts:3:3"]);
    assert!(
        from_there.get("incomplete").is_none() && names(&from_there, "legacy/direct.ts"),
        "{from_there}"
    );
    let rename = session.ask(&["rename", "src/total.ts:1:17", "sum", "--dry-run"]);
    assert_eq!(
        files(&rename, "items"),
        ["legacy/direct.ts", "src/mid.ts", "src/total.ts"],
        "{rename}"
    );
}

/// A package is imported by a name that leads to its source only once it is
/// installed, and then only through a declaration map. Short of that the files
/// that use a symbol are named, and with them the copy of the package they
/// use, or where a built one has their uses counted. A release of another
/// version is no copy: what imports it uses that.
#[cfg(unix)]
#[test]
#[ignore = "requires tsc 7; run: cargo test --test lang_fixtures -- --ignored"]
fn tsc_uses_behind_a_package_name_are_named_where_it_does_not_lead_to_the_source() {
    require("tsc");
    let config = "{\"compilerOptions\": {\"module\": \"nodenext\"}, \"include\": [\"src\"]}\n";
    let repo = repository(&[
        (".gitignore", "node_modules\ndist\n"),
        (
            "core/package.json",
            "{\"name\": \"@acme/core\", \"version\": \"1.0.0\", \"type\": \"module\", \
             \"exports\": \"./dist/index.js\"}\n",
        ),
        ("core/tsconfig.json", config),
        (
            "core/src/index.ts",
            "export function area() {}\nfunction inner() {}\ninner();\n",
        ),
        (
            "app/package.json",
            "{\"name\": \"app\", \"type\": \"module\"}\n",
        ),
        ("app/tsconfig.json", config),
        (
            "app/src/a.ts",
            "import { area } from \"@acme/core\";\narea();\n",
        ),
        (
            "app/src/b.ts",
            "import type { gone } from \"@acme/core\";\nimport \"@acme/core/x.css\";\n\
             // area\nfunction area() {}\narea();\nfunction inner() {}\n",
        ),
    ]);
    let session = Session::new(
        "tsc_uses_behind_a_package_name_are_named_where_it_does_not_lead_to_the_source",
        repo.path(),
    );
    let hints_of = |page: &Value| page["hints"].to_string();

    let uninstalled = session.ask(&["refs", "core/src/index.ts:1"]);
    assert_eq!(uninstalled["indexing"], "partial", "{uninstalled}");
    let hints = hints_of(&uninstalled);
    assert!(
        hints.contains("1 file(s)") && hints.contains("app/src/a.ts"),
        "{uninstalled}"
    );
    let implementing = session.ask(&["implementations", "core/src/index.ts:1"]);
    assert!(
        hints_of(&implementing).contains("app/src/a.ts"),
        "{implementing}"
    );
    let refused = session.ask(&["rename", "core/src/index.ts:1:17", "surface"]);
    let hint = refused["error"]["hint"].to_string();
    assert!(hint.contains("app/src/a.ts"), "{refused}");
    let inner = session.ask(&["refs", "core/src/index.ts:2"]);
    assert_eq!(inner["indexing"], "unconfirmed", "{inner}");

    let declared = "export declare function area(): void;\n";
    let manifest = |version: &str| {
        format!(
            "{{\"name\": \"@acme/core\", \"version\": \"{version}\", \"type\": \"module\", \
             \"exports\": \"./dist/index.js\"}}\n"
        )
    };
    let another = repository(&[
        ("core/package.json", &manifest("1.0.0")),
        ("core/dist/index.d.ts", declared),
    ]);
    let installed = repo.path().join("node_modules/@acme/core");
    std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(another.path().join("core"), &installed).unwrap();
    let copied = session.settled(
        &["refs", "core/src/index.ts:1"],
        |page| hints_of(page).contains("another copy"),
        "an install that links another checkout is followed",
    );
    assert_eq!(copied["indexing"], "partial", "{copied}");
    assert!(hints_of(&copied).contains("app/src/a.ts"), "{copied}");

    let is_built =
        |page: &Value| hints_of(page).contains("symora refs -- 'core/dist/index.d.ts:1:25'");
    std::fs::create_dir_all(repo.path().join("core/dist")).unwrap();
    std::fs::write(repo.path().join("core/dist/index.d.ts"), declared).unwrap();
    std::fs::remove_file(&installed).unwrap();
    std::os::unix::fs::symlink(repo.path().join("core"), &installed).unwrap();
    session.settled(
        &["refs", "core/src/index.ts:1"],
        is_built,
        "a link to this tree in the place of one to another is followed",
    );

    std::fs::remove_file(&installed).unwrap();
    std::fs::create_dir_all(installed.join("dist")).unwrap();
    std::fs::write(installed.join("package.json"), manifest("0.9.0")).unwrap();
    std::fs::write(installed.join("dist/index.d.ts"), declared).unwrap();
    session.settled(
        &["refs", "core/src/index.ts:1"],
        |page| page["indexing"] == "unconfirmed",
        "a release of another version is no copy",
    );

    std::fs::remove_dir_all(&installed).unwrap();
    std::os::unix::fs::symlink(repo.path().join("core"), &installed).unwrap();
    let built = session.settled(
        &["refs", "core/src/index.ts:1"],
        is_built,
        "an install is followed",
    );
    assert_eq!(built["indexing"], "partial", "{built}");
    let there = session.ask(&["refs", "core/dist/index.d.ts:1:25"]);
    assert_eq!(files(&there, "items"), ["app/src/a.ts"], "{there}");
}

/// Modules tied by a `replace` answer as one: a use, an implementation and a
/// rename cross them, and a module that cannot be joined is named.
#[test]
#[ignore = "requires gopls; run: cargo test --test lang_fixtures -- --ignored"]
fn gopls_answers_across_the_modules_that_replace_one_another() {
    require("gopls");
    let user = |name: &str| {
        format!(
            "module example.com/{name}\n\ngo 1.21\n\nrequire example.com/core v0.0.0\n\n\
             replace example.com/core => ../core\n"
        )
    };
    let main = "package main\n\nimport \"example.com/core\"\n\nfunc main() { core.Area() }\n";
    let repo = repository(&[
        ("core/go.mod", "module example.com/core\n\ngo 1.21\n"),
        ("core/area.go", "package core\n\nfunc Area() {}\n"),
        ("app/go.mod", &user("app")),
        ("app/main.go", main),
        ("tool/go.mod", &user("tool")),
        ("tool/main.go", main),
        (
            "tool/vendor/modules.txt",
            "# example.com/core v0.0.0 => ../core\n",
        ),
    ]);
    let session = Session::new(
        "gopls_answers_across_the_modules_that_replace_one_another",
        repo.path(),
    );
    let refs = session.ask(&["refs", "core/area.go:3"]);
    assert_eq!(files(&refs, "items"), ["app/main.go"], "{refs}");
    assert_eq!(refs["indexing"], "partial", "{refs}");
    assert!(refs["hints"].to_string().contains("tool/main.go"), "{refs}");

    std::fs::remove_dir_all(repo.path().join("tool/vendor")).unwrap();
    let renamed = session.ask(&[
        "rename",
        "core/area.go:3:6",
        "Surface",
        "--accept-unconfirmed",
    ]);
    assert_eq!(renamed["count"], 3, "{renamed}");
    for file in ["app/main.go", "tool/main.go"] {
        let content = std::fs::read_to_string(repo.path().join(file)).unwrap();
        assert!(content.contains("core.Surface()"), "{file}: {content}");
    }
}

/// gopls renames a method with the interface method it implements only where it
/// meets the one after the other, and one it leaves is named.
#[test]
#[ignore = "requires gopls; run: cargo test --test lang_fixtures -- --ignored"]
fn a_go_method_a_rename_of_its_interface_leaves_is_named() {
    require("gopls");
    let core = "package core\n\ntype Opener interface{ Open() }\n\n\
                type Door struct{}\n\nfunc (Door) Open() {}\n";
    let main = "package main\n\nimport \"ex.com/x/core\"\n\n\
                func use(o core.Opener) { o.Open() }\n\nfunc main() { use(core.Door{}) }\n";
    let repo = repository(&[
        ("go.mod", "module ex.com/x\n\ngo 1.25\n"),
        ("core/core.go", core),
        ("main.go", main),
    ]);
    let session = Session::new("a_go_method_a_rename_leaves_is_named", repo.path());
    let preview = session.ask(&["rename", "core/core.go:3:24", "Unlock", "--dry-run"]);
    assert_eq!(
        files(&preview, "items"),
        ["core/core.go", "main.go"],
        "{preview}"
    );
    let is_edited = preview.to_string().contains("-func (Door) Open()");
    let is_named = preview["hints"].to_string().contains("core/core.go:7:13");
    assert!(is_edited != is_named, "{preview}");
}

/// The first answer about a header no build is found for has the uses in every
/// build of the tree.
#[test]
#[ignore = "requires clangd; run: cargo test --test lang_fixtures -- --ignored"]
fn clangd_answers_from_every_build_of_the_tree() {
    require("clangd");
    let source = "#include \"../common/area.h\"\nint use() { return area(); }\n";
    let repo = repository(&[
        ("common/area.h", "int area();\n"),
        ("a/use.cpp", source),
        ("b/use.cpp", source),
    ]);
    for (build, database) in [
        ("a", "a/compile_commands.json"),
        ("b", "b/build/compile_commands.json"),
    ] {
        let directory = repo.path().join(build).canonicalize().unwrap();
        let file = directory.join("use.cpp");
        let commands = serde_json::json!([{
            "directory": directory, "file": file, "arguments": ["c++", "-c", file],
        }]);
        let database = repo.path().join(database);
        std::fs::create_dir_all(database.parent().unwrap()).unwrap();
        std::fs::write(database, commands.to_string()).unwrap();
    }
    let session = Session::new("clangd_answers_from_every_build_of_the_tree", repo.path());
    let refs = session.ask(&["refs", "common/area.h:1"]);
    assert_eq!(files(&refs, "items"), ["a/use.cpp", "b/use.cpp"], "{refs}");
}

/// tsc serves a workspace whose root `tsconfig.json` references its packages:
/// references cross the package boundary, diagnostics answer for the content
/// just written, and a function passed to a call is no declaration.
#[test]
#[ignore = "requires tsc 7; run: cargo test --test lang_fixtures -- --ignored"]
fn tsc_answers_across_the_packages_a_workspace_references() {
    require("tsc");
    let package = |references: &str| {
        format!(
            "{{\"compilerOptions\": {{\"composite\": true, \"module\": \"nodenext\"}}, \
             \"references\": [{references}]}}\n"
        )
    };
    let app = "import { area } from \"../core/index.js\";\n\ndescribe(\"area\", () => {\n  \
               area(2);\n});\ndeclare function describe(name: string, body: () => void): void;\n";
    let repo = repository(&[
        (
            "tsconfig.json",
            "{\"files\": [], \"references\": [{\"path\": \"core\"}, {\"path\": \"app\"}]}\n",
        ),
        ("core/tsconfig.json", &package("")),
        (
            "core/index.ts",
            "export function area(radius: number): number {\n  return 3 * radius ** 2;\n}\n",
        ),
        ("app/tsconfig.json", &package("{\"path\": \"../core\"}")),
        ("app/index.ts", app),
    ]);
    let session = Session::new(
        "tsc_answers_across_the_packages_a_workspace_references",
        repo.path(),
    );
    let refs = session.settled(
        &["refs", "core/index.ts:1"],
        |page| page["count"] == 2,
        "tsc loads the packages the root references",
    );
    assert_eq!(refs["items"][1]["file"], "app/index.ts", "{refs}");

    let listed = session.ask(&["symbols", "app/index.ts"]);
    assert_eq!(listed["backend"], "document", "{listed}");
    let lines: Vec<_> = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| (item["name"].as_str().unwrap(), item["line"].as_u64()))
        .collect();
    assert_eq!(lines, [("describe", Some(6))], "{listed}");

    for (argument, broken) in [("\"two\"", 1), ("2", 0)] {
        let content = app.replace("area(2)", &format!("area({argument})"));
        std::fs::write(repo.path().join("app/index.ts"), content).unwrap();
        let page = session.ask(&["diagnostics", "app/index.ts"]);
        assert!(page.get("status").is_none(), "{argument}: {page}");
        assert_eq!(errors(&page), broken, "{argument}: {page}");
    }
}

/// A caller's diagnostics read right after an edit to what it calls answer
/// for the edit, in both directions: ty is read by pull, answered for the
/// content it holds.
#[test]
#[ignore = "requires ty; run: cargo test --test lang_fixtures -- --ignored"]
fn a_caller_read_right_after_an_edit_answers_for_it() {
    require("ty");
    let repo = repository(&[
        ("lib.py", "def f(x: int) -> int:\n    return x\n"),
        ("app.py", "from lib import f\n\nf(1)\n"),
    ]);
    let session = Session::new(
        "a_caller_read_right_after_an_edit_answers_for_it",
        repo.path(),
    );
    let caller = ["diagnostics", "app.py"];
    let before = session.ask(&caller);
    assert!(before.get("status").is_none(), "{before}");
    assert_eq!(errors(&before), 0, "{before}");
    for (parameter, broken) in [("str", 1), ("int", 0), ("bytes", 1)] {
        let body = format!("def f(x: {parameter}) -> int:\n    return 0\n");
        let edited = session.ask(&[
            "edit",
            "replace-body",
            "lib.py",
            "--symbol",
            "f",
            "--body",
            &body,
        ]);
        assert!(edited.get("error").is_none(), "{edited}");
        let page = session.ask(&caller);
        assert!(page.get("status").is_none(), "{parameter}: {page}");
        assert_eq!(errors(&page), broken, "{parameter}: {page}");
    }
}

/// rust-analyzer is read by pull once it reports its workspace loaded, so a
/// read right after an edit answers for the edited content, including an
/// edit that leaves its diagnostics as they were, which it publishes no
/// second time. A file outside its workspace gets the same empty answer as
/// a clean one, and stays unconfirmed.
#[test]
#[ignore = "requires rust-analyzer; run: cargo test --test lang_fixtures -- --ignored"]
fn rust_analyzer_diagnostics_answer_for_each_edit() {
    require("rust-analyzer");
    let repo = repository(&[
        (
            "Cargo.toml",
            "[package]\nname = \"pull_fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        ),
        ("src/lib.rs", "pub fn f() -> u32 {\n    \"s\"\n}\n"),
    ]);
    let session = Session::new(
        "rust_analyzer_diagnostics_answer_for_each_edit",
        repo.path(),
    );
    let read = ["diagnostics", "src/lib.rs"];
    session.settled(
        &read,
        |page| page.get("status").is_none() && errors(page) == 1,
        "rust-analyzer reports the type error once its workspace is ready",
    );
    for (body, expected) in [("1", 0), ("2", 0), ("\"t\"", 1)] {
        let content = format!("pub fn f() -> u32 {{\n    {body}\n}}\n");
        std::fs::write(repo.path().join("src/lib.rs"), &content).unwrap();
        let page = session.ask(&read);
        assert!(page.get("status").is_none(), "{content}: {page}");
        assert_eq!(errors(&page), expected, "{content}: {page}");
    }

    let elsewhere = tempfile::tempdir().unwrap();
    let outside = elsewhere.path().join("outside.rs");
    std::fs::write(&outside, "pub fn g() -> u32 {\n    \"s\"\n}\n").unwrap();
    let page = session.ask(&["diagnostics", outside.to_str().unwrap()]);
    assert_eq!(page["status"], "unconfirmed", "{page}");
}

/// ty counts a use through a base class or a Protocol at that type's
/// declaration, so an implementation's answer names the declaration and the
/// one asked there lists the use.
#[test]
#[ignore = "requires ty; run: cargo test --test lang_fixtures -- --ignored"]
fn ty_uses_through_a_supertype_are_named_where_they_are_counted() {
    require("ty");
    let repo = repository(&[
        (
            "store.py",
            "from typing import Protocol\n\n\nclass Saver(Protocol):\n    \
             def save(self) -> bool: ...\n\n\nclass Base:\n    def ping(self) -> int:\n        \
             return 1\n\n\nclass Store(Base):\n    def save(self) -> bool:\n        return True\n\n    \
             def ping(self) -> int:\n        return 2\n",
        ),
        (
            "use.py",
            "from store import Base, Saver\n\n\ndef sync(target: Saver) -> bool:\n    \
             return target.save()\n\n\ndef poke(base: Base) -> int:\n    return base.ping()\n",
        ),
    ]);
    let session = Session::new(
        "ty_uses_through_a_supertype_are_named_where_they_are_counted",
        repo.path(),
    );
    for (line, above, supertype, caller) in [
        (14, 5, "`Saver/save` (store.py:5:9, a Protocol", "sync"),
        (17, 9, "`Base/ping` (store.py:9:9)", "poke"),
    ] {
        let through = session.ask(&["callers", &format!("store.py:{above}")]);
        assert_eq!(through["items"][0]["name"], caller, "{through}");
        for command in ["callers", "refs"] {
            let page = session.ask(&[command, &format!("store.py:{line}")]);
            assert_eq!(page["count"], 0, "{command}: {page}");
            assert!(
                page["hints"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|hint| hint.as_str().unwrap().contains(supertype)),
                "{command}: {page}"
            );
        }
    }
}

/// rust-analyzer loads the root's workspace alone and reports itself ready, so
/// a use in a crate that workspace leaves out has to be loaded for the
/// question, and a crate the question is not about leaves the answer confirmed.
#[test]
#[ignore = "requires rust-analyzer; run: cargo test --test lang_fixtures -- --ignored"]
fn rust_analyzer_finds_the_uses_in_crates_the_root_workspace_leaves_out() {
    require("rust-analyzer");
    let package = |name: &str, rest: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{rest}")
    };
    let repo = repository(&[
        (".gitignore", "target\n"),
        (
            "Cargo.toml",
            &package("shape", "[workspace]\nexclude = [\"tools\"]\n"),
        ),
        (
            "src/lib.rs",
            "pub fn area(radius: u32) -> u32 {\n    3 * radius * radius\n}\n",
        ),
        (
            "tools/gen/Cargo.toml",
            &package("gen", "[dependencies]\nshape = { path = \"../..\" }\n"),
        ),
        (
            "tools/gen/src/lib.rs",
            "pub fn unit() -> u32 {\n    shape::area(1)\n}\n",
        ),
        // It cannot be resolved, which the server would report of them all.
        (
            "tools/broken/Cargo.toml",
            &package(
                "broken",
                "[dependencies]\nabsent = { path = \"../absent\" }\n",
            ),
        ),
        ("tools/broken/src/lib.rs", ""),
    ]);
    let session = Session::new(
        "rust_analyzer_finds_the_uses_in_crates_the_root_workspace_leaves_out",
        repo.path(),
    );
    let settled = |args: &[&str]| {
        session.settled(
            args,
            |page| page["indexing"] != "timed_out",
            "rust-analyzer loads the crates",
        )
    };
    let renamed = settled(&["rename", "src/lib.rs:1:8", "size", "--dry-run"]);
    assert!(renamed.get("indexing").is_none(), "{renamed}");
    assert_eq!(renamed["count"], 2, "{renamed}");
    let refs = settled(&["refs", "src/lib.rs:1"]);
    assert!(refs.get("indexing").is_none(), "{refs}");
    assert_eq!(refs["items"][0]["file"], "tools/gen/src/lib.rs", "{refs}");
}

/// rust-analyzer goes on answering from before a change for some milliseconds after it is
/// told of it, so an edit is followed by a question often enough to meet them.
#[test]
#[ignore = "requires rust-analyzer; run: cargo test --test lang_fixtures -- --ignored"]
fn rust_analyzer_is_asked_once_it_has_read_an_edit() {
    require("rust-analyzer");
    let uses = |count: usize| format!("pub fn f() {{{}}}\n", " crate::area(1);".repeat(count));
    let repo = repository(&[
        (
            "Cargo.toml",
            "[package]\nname = \"shape\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "src/lib.rs",
            "mod uses;\npub fn area(radius: u32) -> u32 {\n    3 * radius * radius\n}\n",
        ),
        ("src/uses.rs", &uses(1)),
    ]);
    let session = Session::new(
        "rust_analyzer_is_asked_once_it_has_read_an_edit",
        repo.path(),
    );
    let question = ["refs", "src/lib.rs:2"];
    session.settled(
        &question,
        |page| page["count"] == 1 && page.get("indexing").is_none(),
        "rust-analyzer loads the crate",
    );
    let wrong: Vec<String> = (2..60)
        .filter_map(|count| {
            std::fs::write(repo.path().join("src/uses.rs"), uses(count)).unwrap();
            let page = session.ask(&question);
            (page["count"] != count).then(|| format!("{count} uses: {page}"))
        })
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A crate that joins a workspace whose root is no package is where rust-analyzer watches
/// nothing.
#[test]
#[ignore = "requires rust-analyzer; run: cargo test --test lang_fixtures -- --ignored"]
fn rust_analyzer_reads_a_crate_that_joins_its_workspace() {
    require("rust-analyzer");
    let package = |name: &str, rest: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{rest}")
    };
    let repo = repository(&[
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n",
        ),
        ("crates/shape/Cargo.toml", &package("shape", "")),
        (
            "crates/shape/src/lib.rs",
            "pub fn area(radius: u32) -> u32 {\n    3 * radius * radius\n}\n",
        ),
    ]);
    let session = Session::new(
        "rust_analyzer_reads_a_crate_that_joins_its_workspace",
        repo.path(),
    );
    let question = ["refs", "crates/shape/src/lib.rs:1"];
    session.settled(
        &question,
        |page| page["count"] == 0 && page.get("indexing").is_none(),
        "rust-analyzer loads the workspace",
    );
    let joining = repo.path().join("crates/disc");
    std::fs::create_dir_all(joining.join("src")).unwrap();
    let depends = "[dependencies]\nshape = { path = \"../shape\" }\n";
    std::fs::write(joining.join("Cargo.toml"), package("disc", depends)).unwrap();
    std::fs::write(
        joining.join("src/lib.rs"),
        "pub fn unit() -> u32 {\n    shape::area(1)\n}\n",
    )
    .unwrap();
    let page = session.ask(&question);
    assert_eq!(page["count"], 1, "{page}");
}

/// rust-analyzer reads a file as one module of each crate that holds it, and
/// answers at a declaration for one of them: a helper the integration tests
/// share, and a member of the root's workspace that another one builds.
#[test]
#[ignore = "requires rust-analyzer; run: cargo test --test lang_fixtures -- --ignored"]
fn rust_analyzer_answers_for_every_crate_that_holds_a_file() {
    require("rust-analyzer");
    let package = |name: &str, rest: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{rest}")
    };
    let outside = "[dependencies]\nshape = { path = \"../shape\" }\n[workspace]\n";
    let test = "mod common;\nuse common::check;\n#[test]\nfn holds() {\n    check();\n}\n";
    let repo = repository(&[
        (".gitignore", "target\n"),
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"shape\"]\nexclude = [\"tool\", \"facade\"]\nresolver = \"2\"\n",
        ),
        ("shape/Cargo.toml", &package("shape", "")),
        (
            "shape/src/lib.rs",
            "pub trait Shape {\n    fn area(&self) {}\n}\npub fn draw() {}\n",
        ),
        ("shape/tests/common/mod.rs", "pub fn check() {}\n"),
        ("shape/tests/one.rs", test),
        ("shape/tests/two.rs", test),
        ("tool/Cargo.toml", &package("tool", outside)),
        (
            "tool/src/main.rs",
            "struct Square;\nimpl shape::Shape for Square {}\nfn main() {\n    shape::draw();\n}\n",
        ),
        ("facade/Cargo.toml", &package("facade", outside)),
        ("facade/src/lib.rs", "pub use shape::draw;\n"),
    ]);
    let session = Session::new(
        "rust_analyzer_answers_for_every_crate_that_holds_a_file",
        repo.path(),
    );
    let named = |args: &[&str], list: &str| {
        let page = session.settled(
            args,
            |page| page.get("indexing").is_none(),
            "rust-analyzer loads the crates",
        );
        files(&page, list)
    };
    let tests = ["shape/tests/one.rs", "shape/tests/two.rs"];
    assert_eq!(
        named(&["refs", "shape/tests/common/mod.rs:1"], "items"),
        tests
    );
    assert_eq!(
        named(&["callers", "shape/tests/common/mod.rs:1"], "items"),
        tests
    );
    assert_eq!(
        named(&["implementations", "shape/src/lib.rs:1"], "items"),
        ["tool/src/main.rs"]
    );
    assert_eq!(
        named(
            &["rename", "shape/src/lib.rs:4:8", "paint", "--dry-run"],
            "items"
        ),
        ["facade/src/lib.rs", "shape/src/lib.rs", "tool/src/main.rs"]
    );
}

/// rust-analyzer confirms its workspace, so the zero it gives an
/// implementation used only through its trait carries no marker: the answer
/// names the trait's declaration, and a delete asked to verify there are no
/// references refuses.
#[test]
#[ignore = "requires rust-analyzer; run: cargo test --test lang_fixtures -- --ignored"]
fn rust_analyzer_uses_through_a_trait_keep_an_implementation_from_reading_unused() {
    require("rust-analyzer");
    let repo = repository(&[
        (
            "Cargo.toml",
            "[package]\nname = \"trait_fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        ),
        (
            "src/lib.rs",
            "pub trait Saver {\n    fn save(&self) -> bool;\n}\n\npub struct Store;\n\n\
             impl Saver for Store {\n    fn save(&self) -> bool {\n        true\n    }\n}\n\n\
             pub fn sync(target: &dyn Saver) -> bool {\n    target.save()\n}\n",
        ),
    ]);
    let session = Session::new(
        "rust_analyzer_uses_through_a_trait_keep_an_implementation_from_reading_unused",
        repo.path(),
    );
    let page = session.settled(
        &["refs", "src/lib.rs:8"],
        |page| page.get("indexing").is_none(),
        "rust-analyzer confirms its workspace",
    );
    assert_eq!(page["count"], 0, "{page}");
    let named = |text: &Value| text.to_string().contains("`Saver/save` (src/lib.rs:2:8)");
    assert!(named(&page["hints"]), "{page}");

    let refused = session.ask(&[
        "edit",
        "delete",
        "src/lib.rs:8",
        "--expect-no-references",
        "--dry-run",
    ]);
    assert_eq!(refused["error"]["code"], "precondition_failed", "{refused}");
    assert!(named(&refused["error"]["hint"]), "{refused}");
}

/// rust-analyzer sends an impl block as an object, the kind LSP gives a
/// value; it reads as an `impl`, as the grammar reads it, named for the type
/// it implements, so its members are `Circle/area` and `Circle[impl]` selects
/// the blocks rather than the struct.
#[test]
#[ignore = "requires rust-analyzer; run: cargo test --test lang_fixtures -- --ignored"]
fn an_impl_block_reads_as_an_impl_from_rust_analyzer_and_the_grammar() {
    require("rust-analyzer");
    let repo = repository(&[
        (
            "Cargo.toml",
            "[package]\nname = \"impl_fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        ),
        (
            "src/lib.rs",
            "pub trait Shape {\n    fn area(&self) -> f64;\n}\n\npub struct Circle(pub f64);\n\n\
             impl Circle {\n    pub fn new(r: f64) -> Self {\n        Circle(r)\n    }\n}\n\n\
             impl Shape for Circle {\n    fn area(&self) -> f64 {\n        self.0 * self.0\n    }\n}\n",
        ),
    ]);
    fn rows(items: &Value, out: &mut Vec<(String, String, u64)>) {
        for item in items.as_array().into_iter().flatten() {
            out.push((
                item["name_path"].as_str().unwrap_or_default().to_string(),
                item["kind"].as_str().unwrap_or_default().to_string(),
                item["line"].as_u64().unwrap_or_default(),
            ));
            rows(&item["children"]["items"], out);
        }
    }
    fn impls(rows: &[(String, String, u64)]) -> Vec<u64> {
        rows.iter()
            .filter(|(_, kind, _)| kind == "impl")
            .map(|(_, _, line)| *line)
            .collect()
    }
    let read = |args: &[&str]| -> Value {
        let output = symora()
            .args(args)
            .args(["--format", "compact"])
            .current_dir(repo.path())
            .env("SYMORA_NO_DAEMON", "1")
            .stderr(Stdio::null())
            .output()
            .expect("run symora");
        let page = common::parse_response(&output.stdout).expect("JSON on stdout");
        assert!(page.get("error").is_none(), "{args:?}: {page}");
        page
    };

    let session = Session::new(
        "an_impl_block_reads_as_an_impl_from_rust_analyzer_and_the_grammar",
        repo.path(),
    );
    let served = session.settled(
        &["symbols", "src/lib.rs", "--depth", "1"],
        |page| page["backend"] == "document",
        "rust-analyzer lists the file's symbols",
    );
    let mut listed = Vec::new();
    rows(&served["items"], &mut listed);
    let row = |path: &str, kind: &str, line: u64| (path.to_string(), kind.to_string(), line);
    for expected in [
        row("Circle[struct]", "struct", 5),
        row("Circle", "impl", 7),
        row("Circle/new", "function", 8),
        row("Circle", "impl", 13),
        row("Circle/area", "method", 14),
    ] {
        assert!(listed.contains(&expected), "{expected:?}: {served}");
    }
    assert!(
        !listed.iter().any(|(_, kind, _)| kind == "object"),
        "{served}"
    );

    let grammar = read(&["--deterministic", "symbols", "src/lib.rs"]);
    assert_eq!(grammar["backend"], "ast", "{grammar}");
    let mut declared = Vec::new();
    rows(&grammar["items"], &mut declared);
    assert_eq!(impls(&listed), [7, 13], "{served}");
    assert_eq!(impls(&declared), impls(&listed), "{grammar}");

    let selected = session.ask(&["symbols", "src/lib.rs", "--symbol", "Circle[impl]"]);
    assert_eq!(selected["backend"], "document", "{selected}");
    let mut chosen = Vec::new();
    rows(&selected["items"], &mut chosen);
    assert_eq!(impls(&chosen), [7, 13], "{selected}");
}

/// A server reads the directory a command runs in. What the rest of the repository may
/// use is told with where to count it, and keeps a rename and a checked delete from
/// going ahead; a file there that imports another module of the same name is no use.
#[test]
#[ignore = "requires ty, tsc 7 and gopls; run: cargo test --test lang_fixtures -- --ignored"]
fn uses_outside_the_directory_of_a_command_are_told() {
    for server in ["ty", "tsc", "gopls"] {
        require(server);
    }
    let config = "{\"compilerOptions\": {\"module\": \"nodenext\"}, \"include\": [\"*.ts\"]}\n";
    let repo = repository(&[
        (
            "py/shop/pricing.py",
            "def pay(): ...\n\n\nclass Box:\n    def weigh(self): ...\n\n\ndef lonely(): ...\n",
        ),
        ("py/shop/__init__.py", "from .pricing import *\n"),
        (
            "scripts/run.py",
            "from py.shop import *\n\npay()\nBox().weigh()\n",
        ),
        ("scripts/own/a.py", "from .b import lonely\n\nlonely()\n"),
        ("scripts/own/b.py", "def lonely(): ...\n"),
        (
            "lib/package.json",
            "{\"name\": \"@acme/lib\", \"type\": \"module\"}\n",
        ),
        ("lib/tsconfig.json", config),
        (
            "lib/index.ts",
            "export function pay() {}\nexport class Box {\n  weigh() {}\n}\n\
             export function lonely() {}\nexport default function settle() {}\n",
        ),
        ("app/tsconfig.json", config),
        (
            "app/main.ts",
            "import paid, { Box, pay } from \"@acme/lib\";\npay();\nnew Box().weigh();\npaid();\n",
        ),
        (
            "app/own.ts",
            "import { lonely } from \"./index.js\";\nlonely();\n",
        ),
        ("app/index.ts", "export function lonely() {}\n"),
        ("core/go.mod", "module acme.com/core\n\ngo 1.22\n"),
        (
            "core/a.go",
            "package core\n\nfunc Pay() {}\n\ntype Box struct{}\n\nfunc (Box) Weigh() {}\n\n\
             func Lonely() {}\n",
        ),
        (
            "cmd/go.mod",
            "module acme.com/cmd\n\ngo 1.22\n\nrequire acme.com/core v0.0.0\n\n\
             replace acme.com/core => ../core\n",
        ),
        (
            "cmd/main.go",
            "package main\n\nimport \"acme.com/core\"\n\nfunc main() {\n\tcore.Pay()\n\t\
             core.Box{}.Weigh()\n}\n",
        ),
    ]);
    let status = Command::new("git")
        .args(["add", "--all"])
        .current_dir(repo.path())
        .status();
    assert!(status.expect("git").success());
    for (directory, file, used, unused, user) in [
        (
            "py",
            "shop/pricing.py",
            &["pay", "Box/weigh"][..],
            "lonely",
            "scripts/run.py",
        ),
        (
            "lib",
            "index.ts",
            &["pay", "Box/weigh", "settle"],
            "lonely",
            "app/main.ts",
        ),
        ("core", "a.go", &["Pay", "Weigh"], "Lonely", "cmd/main.go"),
    ] {
        let session = Session::new(
            &format!("uses_outside_the_directory_{directory}"),
            &repo.path().join(directory),
        );
        for symbol in used {
            let page = session.ask(&["refs", file, "--symbol", symbol]);
            assert_eq!(page["indexing"], "partial", "{directory}: {page}");
            let told = page["hints"].to_string();
            assert!(
                told.contains(&format!("not counted: {user}. Run")),
                "{told}"
            );
            for refused in [
                session.ask(&["rename", file, "--symbol", symbol, "Renamed"]),
                session.ask(&[
                    "edit",
                    "delete",
                    file,
                    "--symbol",
                    symbol,
                    "--expect-no-references",
                ]),
            ] {
                assert_eq!(refused["error"]["code"], "precondition_failed", "{refused}");
                let hint = refused["error"]["hint"].as_str().unwrap();
                assert!(hint.contains(user), "{hint}");
            }
        }
        let page = session.ask(&["refs", file, "--symbol", unused]);
        assert_eq!(page["count"], 0, "{page}");
        assert_ne!(page["indexing"], "partial", "{page}");
    }
}

/// A configuration that is renamed away leaves the files it included to no project.
#[test]
#[ignore = "requires tsc 7; run: cargo test --test lang_fixtures -- --ignored"]
fn tsc_uses_are_found_after_a_configuration_moves_away() {
    require("tsc");
    let config = "{\"compilerOptions\": {\"strict\": true}, \"include\": [\"*.ts\"]}\n";
    let user = "import { pay } from \"../lib/a\";\npay();\n";
    let repo = repository(&[
        ("lib/tsconfig.json", config),
        ("lib/a.ts", "export function pay() {}\n"),
        ("app/tsconfig.json", config),
        ("app/b.ts", user),
        ("app/c.ts", user),
    ]);
    let session = Session::new("a_configuration_moves_away", repo.path());
    for moved in [false, true] {
        if moved {
            let app = repo.path().join("app");
            std::fs::rename(app.join("tsconfig.json"), app.join("off.bak")).unwrap();
        }
        let page = session.ask(&["refs", "lib/a.ts:1:17"]);
        assert_eq!(page["count"], 4, "{page}");
    }
}

/// tsc renames the importers of what a module exports by its name and by `default` too,
/// and goes on exporting it by the old name.
#[test]
#[ignore = "requires tsc 7; run: cargo test --test lang_fixtures -- --ignored"]
fn a_typescript_export_is_renamed_with_its_importers() {
    require("tsc");
    let repo = repository(&[
        (
            "tsconfig.json",
            "{\"compilerOptions\": {\"module\": \"nodenext\"}, \"include\": [\"*.ts\"]}\n",
        ),
        (
            "a.ts",
            "function pay() {}\nexport { pay };\nexport default pay;\n\
             function kept() {}\nexport { kept };\n",
        ),
        (
            "b.ts",
            "import given, { kept, pay } from \"./a.js\";\ngiven();\nkept();\npay();\n",
        ),
        ("c.ts", "export { pay } from \"./a.js\";\n"),
    ]);
    let session = Session::new("an_export_renamed_with_its_importers", repo.path());
    for (at, name) in [("a.ts:1:10", "charge"), ("a.ts:4:10", "held")] {
        let page = session.ask(&["rename", at, name, "--accept-unconfirmed"]);
        assert!(page["count"].as_u64() > Some(0), "{page}");
    }
    let read = |file: &str| std::fs::read_to_string(repo.path().join(file)).unwrap();
    assert_eq!(
        read("a.ts"),
        "function charge() {}\nexport { charge };\nexport default charge;\n\
         function held() {}\nexport { held as kept };\n"
    );
    assert_eq!(
        read("b.ts"),
        "import given, { kept, charge } from \"./a.js\";\ngiven();\nkept();\ncharge();\n"
    );
    assert_eq!(read("c.ts"), "export { charge as pay } from \"./a.js\";\n");
}

/// Hold what asks about each name of `uses` to counting every use of it or telling of its
/// file: the references and a rename from the top of the repository, and the references
/// from a directory of it that the uses lie outside of, where a rename is refused.
fn assert_combined_uses(test: &str, uses: &combined_uses::Combined) {
    let files: Vec<(&str, &str)> = (uses.files.iter())
        .map(|(file, content)| (file.as_str(), content.as_str()))
        .collect();
    let repo = repository(&files);
    // Git tracks what the directory holds and nothing around it yet.
    let added = Command::new("git")
        .args(["add", "lib"])
        .current_dir(repo.path())
        .status()
        .expect("git");
    assert!(added.success());
    let top = Session::new(test, repo.path());
    let within = Session::new(&format!("{test}_within"), &repo.path().join("lib"));
    let mut silent = Vec::new();
    for (name, users) in &uses.users {
        let at = uses.place(name);
        let refs = top.ask(&["refs", &format!("lib/{at}"), "--limit", "99"]);
        let rename = top.ask(&["rename", &format!("lib/{at}"), "renamed", "--dry-run"]);
        for (command, page) in [("refs", &refs), ("rename", &rename)] {
            assert!(page.get("error").is_none(), "{command} of {name}: {page}");
            let said = combined_uses::files_said(page);
            let missed = users.iter().filter(|file| !said.contains(*file));
            silent.extend(missed.map(|file| format!("{command} of `{name}`: {file}")));
        }
        let refs = within.ask(&["refs", &at]);
        let told = refs["hints"].to_string();
        let told = told.split(" file(s) elsewhere").next().unwrap_or_default();
        let told = told.rsplit('"').next().and_then(|count| count.parse().ok());
        if told.is_none_or(|told: usize| told < users.len()) {
            silent.push(format!("refs of `{name}` within a directory: {refs}"));
        }
        let refused = within.ask(&["rename", &at, "renamed"]);
        assert_eq!(refused["error"]["code"], "precondition_failed", "{refused}");
    }
    assert!(silent.is_empty(), "\n{}", silent.join("\n"));
}

#[test]
#[ignore = "requires ty; run: cargo test --test lang_fixtures -- --ignored"]
fn every_combined_use_is_answered_or_told_in_python() {
    require("ty");
    assert_combined_uses("combined_python", &combined_uses::Combined::python());
}

#[test]
#[ignore = "requires tsc 7; run: cargo test --test lang_fixtures -- --ignored"]
fn every_combined_use_is_answered_or_told_in_typescript() {
    require("tsc");
    assert_combined_uses(
        "combined_typescript",
        &combined_uses::Combined::typescript(),
    );
}

/// Hold one language's server to its sample (see [`marked_uses`]).
fn assert_marked_uses(
    language: &str,
    comment: &'static str,
    confirms: bool,
    prepare: impl Fn(&Path),
) {
    let repo = repository(&[]);
    let session = Session::new(&format!("marked_uses_{language}"), repo.path());
    let sample = marked_uses::Sample::read(language, comment, confirms);
    marked_uses::assert_every_use_is_answered(&session, &sample, prepare);
}

#[test]
#[ignore = "requires ty; run: cargo test --test lang_fixtures -- --ignored"]
fn every_marked_use_is_answered_in_python() {
    require("ty");
    assert_marked_uses("python", "#", true, |_| {});
}

#[test]
#[ignore = "requires tsc 7; run: cargo test --test lang_fixtures -- --ignored"]
fn every_marked_use_is_answered_in_typescript() {
    require("tsc");
    assert_marked_uses("typescript", "//", false, |_| {});
}

#[test]
#[ignore = "requires rust-analyzer; run: cargo test --test lang_fixtures -- --ignored"]
fn every_marked_use_is_answered_in_rust() {
    require("rust-analyzer");
    assert_marked_uses("rust", "//", true, |_| {});
}

#[test]
#[ignore = "requires gopls; run: cargo test --test lang_fixtures -- --ignored"]
fn every_marked_use_is_answered_in_go() {
    require("gopls");
    assert_marked_uses("go", "//", false, |_| {});
}

#[test]
#[ignore = "requires clangd; run: cargo test --test lang_fixtures -- --ignored"]
fn every_marked_use_is_answered_in_cpp() {
    require("clangd");
    assert_marked_uses("cpp", "//", false, marked_uses::write_compile_commands);
}
