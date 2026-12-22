//! End-to-end smoke tests for command-level wiring.
//!
//! These tests run the released binary against the Symora repo itself —
//! every subcommand must parse, every `--help` must print, and the
//! LSP-less `map` must emit valid JSON.
//! They give us a fast regression net for clap dispatch and the JSON
//! contract without requiring a real LSP server.

use std::io::Write;
use std::process::{Command, Stdio};

mod common;
mod progress;

use common::{SYMORA, no_global_config};

const ALL_SUBCOMMANDS: &[&str] = &[
    "config",
    "doctor",
    "symbols",
    "def",
    "refs",
    "typedef",
    "implementations",
    "callers",
    "callees",
    "hover",
    "context",
    "impact",
    "diff-impact",
    "diagnostics",
    "search",
    "map",
    "edit",
    "rename",
    "daemon",
];

/// An in-process `symora` command isolated from the machine's configuration.
fn symora() -> Command {
    let mut command = common::symora();
    command.env("SYMORA_NO_DAEMON", "1");
    command
}

fn run(args: &[&str]) -> std::process::Output {
    symora()
        .args(args)
        .output()
        .expect("symora binary should exist")
}

/// The JSON of a command that had to succeed.
///
/// Every assertion that a field is ABSENT needs this. An `{"error": ...}`
/// response is missing every other field, so a test that only looks for
/// absence is satisfied just as well by the command failing — and a defect
/// that breaks the command then reads as the property holding.
#[cfg(unix)]
fn json_ok(dir: &std::path::Path, args: &[&str]) -> serde_json::Value {
    let out = run_in(dir, args);
    assert!(
        out.status.success(),
        "{args:?} failed: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let value = common::parse_response(&out.stdout).expect("JSON on stdout");
    common::assert_qualifiers_lead(&value);
    value
}

#[cfg(unix)]
fn run_in(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    symora()
        .args(args)
        .current_dir(dir)
        .output()
        .expect("symora binary should exist")
}

#[test]
fn root_help_lists_every_subcommand() {
    let out = run(&["--help"]);
    assert!(
        out.status.success(),
        "root --help failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    for cmd in ALL_SUBCOMMANDS {
        assert!(stdout.contains(cmd), "root help missing subcommand {cmd}");
    }
}

#[test]
fn every_subcommand_help_succeeds() {
    for sub in ALL_SUBCOMMANDS {
        let out = run(&[sub, "--help"]);
        assert!(
            out.status.success(),
            "{sub} --help failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn map_summary_emits_valid_json_with_compact_format() {
    let out = run(&["--format", "compact", "map", "summary"]);
    assert!(
        out.status.success(),
        "map summary failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value =
        common::parse_response(&out.stdout).expect("map summary stdout must be valid JSON");
    assert!(json.get("languages").is_some());
    assert!(
        json["total_files"].as_u64().unwrap_or(0) > 0,
        "map summary should discover files in this repo"
    );
}

#[test]
fn unknown_subcommand_is_rejected_with_nonzero_exit() {
    let out = run(&["definitelynotacommand"]);
    assert!(!out.status.success());
}

#[test]
fn pretty_format_produces_multiline_output() {
    let out = run(&["--format", "pretty", "map", "summary"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    // Pretty JSON is multi-line; compact is single-line.
    assert!(stdout.lines().count() > 5);
}

#[test]
fn quiet_mode_suppresses_stdout_for_success() {
    let out = run(&["--quiet", "map", "summary"]);
    assert!(out.status.success());
    assert!(
        out.stdout.is_empty(),
        "quiet mode should produce no stdout, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// End-to-end proof that `output.max_response_chars` governs the emitted
/// bytes: config load → App → OutputContext → fitted JSON, through the
/// real binary. A grammar answers the search, so the test needs no language
/// server.
#[cfg(unix)]
#[test]
fn response_size_ceiling_keeps_json_parseable() {
    let dir = tempfile::tempdir().unwrap();
    let mut source = String::new();
    for i in 0..30 {
        source.push_str(&format!("fn needle_{i:02}() {{ let _ = {i}; }}\n"));
    }
    source.push_str("fn main() {}\n");
    std::fs::write(dir.path().join("main.rs"), source).unwrap();

    let config_dir = dir.path().join(".symora");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        "[output]\nmax_response_chars = 800\n",
    )
    .unwrap();

    let args = &["--format", "compact", "search", "symbols", "needle"];
    let out = run_in(dir.path(), args);
    assert!(
        out.status.success(),
        "search symbols failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let json: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("fitted stdout must stay valid JSON");
    assert_eq!(json["truncated"], true);
    assert!(json["showing"].as_u64().unwrap() < json["count"].as_u64().unwrap());
    assert!(
        json["hints"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h.as_str().unwrap().contains("max_response_chars")),
        "size-fitted response must disclose the config key; hints: {}",
        json["hints"]
    );
    assert!(
        stdout.trim().chars().count() <= 800,
        "emitted response must fit the ceiling, got {} chars",
        stdout.trim().chars().count()
    );

    // 0 disables the ceiling: the same query emits every match.
    std::fs::write(
        config_dir.join("config.toml"),
        "[output]\nmax_response_chars = 0\n",
    )
    .unwrap();
    let out = run_in(dir.path(), args);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let json: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert!(json.get("truncated").is_none());
    assert_eq!(json["showing"], json["count"]);
    assert!(json["count"].as_u64().unwrap() >= 30);
    assert!(stdout.trim().chars().count() > 800);
    if let Some(hints) = json.get("hints") {
        assert!(
            hints
                .as_array()
                .unwrap()
                .iter()
                .all(|h| !h.as_str().unwrap().contains("max_response_chars"))
        );
    }
}

#[cfg(unix)]
#[test]
fn a_member_installed_from_another_checkout_is_disclosed_and_guarded() {
    use std::os::unix::fs::PermissionsExt;

    let tree = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let root = tree.path();
    let write = |path: &std::path::Path, text: &str| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(
        &root.join("pyproject.toml"),
        "[project]\nname = \"ws\"\n\n[tool.uv.workspace]\nmembers = [\"packages/*\"]\n",
    );
    write(
        &root.join("packages/core/pyproject.toml"),
        "[project]\nname = \"core\"\n",
    );
    write(
        &root.join("packages/core/src/core/errors.py"),
        "def leaves():\n    return 1\n",
    );
    // No server is asked: the guard refuses before any reference lookup.
    write(
        &root.join(".symora/config.toml"),
        "[lsp.servers.python]\ncommand = \"/nonexistent/pyright-langserver\"\n",
    );
    let interpreter = root.join(".venv/bin/python");
    write(&interpreter, "");
    std::fs::set_permissions(&interpreter, std::fs::Permissions::from_mode(0o755)).unwrap();
    let source = other.path().join("packages/core");
    std::fs::create_dir_all(&source).unwrap();
    let record = root.join(".venv/lib/python3.12/site-packages/core-0.1.0.dist-info");
    write(&record.join("METADATA"), "Name: core\n");
    write(
        &record.join("direct_url.json"),
        &format!(
            r#"{{"url": "file://{}", "dir_info": {{"editable": true}}}}"#,
            source.display()
        ),
    );

    let out = run_in(root, &["--format", "compact", "doctor", "python"]);
    let json = common::parse_response(&out.stdout).expect("doctor stdout must be valid JSON");
    let gaps = &json["languages"][0]["member_gaps"];
    assert_eq!(
        gaps["items"],
        serde_json::json!([{
            "name": "core",
            "path": "packages/core",
            "reason": "member_shadowed",
            "installed_from": source.canonicalize().unwrap().display().to_string(),
        }]),
        "{json}"
    );
    assert!(
        gaps["hints"][0].as_str().unwrap().contains("`uv sync`"),
        "{json}"
    );

    let out = run_in(
        root,
        &[
            "--format",
            "compact",
            "edit",
            "delete",
            "packages/core/src/core/errors.py",
            "--symbol",
            "leaves",
            "--expect-no-references",
            "--dry-run",
        ],
    );
    let json = common::parse_response(&out.stdout).expect("edit stdout must be valid JSON");
    assert_eq!(json["error"]["code"], "precondition_failed", "{json}");
    assert!(
        json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("(member_shadowed)"),
        "{json}"
    );
}

#[cfg(unix)]
#[test]
fn doctor_reports_override_provenance_and_spawnability() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("fake-rust-analyzer");
    std::fs::write(&bin, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let config_dir = dir.path().join(".symora");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        format!("[lsp.servers.rust]\ncommand = \"{}\"\n", bin.display()),
    )
    .unwrap();

    // The override applies: rust resolves to the configured binary and the
    // row discloses provenance.
    let out = run_in(dir.path(), &["--format", "compact", "doctor", "rust"]);
    assert!(out.status.success());
    let json: serde_json::Value =
        common::parse_response(&out.stdout).expect("doctor stdout must be valid JSON");
    let rust = json["languages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["language"] == "rust")
        .expect("doctor must report a rust row");
    assert_eq!(rust["installed"], true);
    assert_eq!(rust["source"], "config");
    assert_eq!(rust["command"], bin.to_str().unwrap());

    // Builtin rows carry neither source nor command, and a clean config
    // emits no config_errors at all.
    let out = run_in(dir.path(), &["--format", "compact", "doctor", "go"]);
    assert!(out.status.success());
    let json: serde_json::Value = common::parse_response(&out.stdout).unwrap();
    let go = json["languages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["language"] == "go")
        .expect("doctor must report a go row");
    assert!(go.get("source").is_none());
    assert!(go.get("command").is_none());
    assert!(json.get("config_errors").is_none());

    // A rejected key is disclosed in config_errors, never applied, and
    // never costs the rest of the config.
    std::fs::write(
        config_dir.join("config.toml"),
        "[lsp]\ntimeout_secs = 99\n\n[lsp.servers.klingon]\ncommand = \"/nope\"\n",
    )
    .unwrap();
    let out = run_in(dir.path(), &["--format", "compact", "doctor", "rust"]);
    assert!(out.status.success());
    let json: serde_json::Value = common::parse_response(&out.stdout).unwrap();
    let errors = json["config_errors"]
        .as_array()
        .expect("config_errors must be present for a rejected key");
    assert!(
        errors
            .iter()
            .any(|e| e.as_str().unwrap().contains("lsp.servers.klingon"))
    );
    let rust = json["languages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["language"] == "rust")
        .unwrap();
    assert!(rust.get("source").is_none());

    // `config show` surfaces the same disclosure under the same field
    // name and presence rule as doctor.
    let out = run_in(dir.path(), &["--format", "compact", "config", "show"]);
    assert!(out.status.success());
    let json: serde_json::Value = common::parse_response(&out.stdout).unwrap();
    assert_eq!(json["config"]["lsp"]["timeout_secs"], 99);
    assert_eq!(json["config"]["lsp"]["servers"], serde_json::json!({}));
    let errors = json["config_errors"]
        .as_array()
        .expect("config show must disclose the rejected key");
    assert!(
        errors
            .iter()
            .any(|e| e.as_str().unwrap().contains("lsp.servers.klingon"))
    );

    // A clean config emits no config_errors on config show either.
    std::fs::write(config_dir.join("config.toml"), "[lsp]\ntimeout_secs = 99\n").unwrap();
    let out = run_in(dir.path(), &["--format", "compact", "config", "show"]);
    assert!(out.status.success());
    let json: serde_json::Value = common::parse_response(&out.stdout).unwrap();
    assert!(json.get("config_errors").is_none());
}

/// A walk turned away from part of the tree learned nothing about what lives
/// there, so no command may draw a conclusion from its absence. "No languages
/// here", "file not in this project", and "no source files" are all such
/// conclusions, and each has an I/O failure standing behind it that the caller
/// can act on instead.
#[cfg(unix)]
#[test]
fn an_unreadable_subtree_is_reported_as_io_rather_than_as_absence() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let blocked = root.join("blocked");
    std::fs::create_dir(&blocked).unwrap();
    std::fs::write(blocked.join("b.rs"), "pub fn beta() {}\n").unwrap();
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();

    let code_of = |args: &[&str]| -> String {
        let out = run_in(root, args);
        let json: serde_json::Value = common::parse_response(&out.stdout).unwrap();
        json["error"]["code"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };

    // Whether the mode bits constrain this user is probed against the tree,
    // never read off the output under test: a guard that consults the answer
    // would take a defect for the environment and pass silently.
    if std::fs::read_dir(&blocked).is_ok() {
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }
    // Every language this project has is behind the blocked directory, so
    // "no languages" would be a claim the walk never got to make.
    assert_eq!(
        code_of(&["--format", "compact", "search", "symbols", "beta"]),
        "io"
    );
    // Beside a language the walk did find, the search answers, and its zero is
    // a lower bound naming the path.
    std::fs::write(root.join("a.rs"), "pub fn alpha() {}\n").unwrap();
    let search = run_in(root, &["--format", "compact", "search", "symbols", "beta"]);
    let answer: serde_json::Value = common::parse_response(&search.stdout).unwrap();
    assert!(search.status.success(), "{answer}");
    assert_eq!(answer["incomplete"], true, "{answer}");
    assert!(
        answer["hints"]
            .as_array()
            .unwrap()
            .iter()
            .all(|hint| hint.as_str().unwrap().contains("(blocked)")),
        "{answer}"
    );
    assert_eq!(
        code_of(&["--format", "compact", "map", "file", "blocked/b.rs"]),
        "io"
    );

    // A path that genuinely is not there still reads as not there.
    assert_eq!(
        code_of(&["--format", "compact", "map", "file", "nope.rs"]),
        "not_found"
    );

    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
#[test]
fn a_symbol_preview_is_bound_to_the_source_and_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.py");
    let original = "def probe():\n    return 1\n";
    let changed = "def probe():\n    return 2\n";
    std::fs::write(&file, original).unwrap();
    let args = [
        "--deterministic",
        "edit",
        "replace-body",
        "a.py",
        "--symbol",
        "probe",
        "--body",
        changed,
    ];
    let preview = json_ok(dir.path(), &[&args[..], &["--dry-run"]].concat());
    let id = preview["preview_id"].as_str().unwrap();
    let external = "def probe():\n    return 99\n";
    std::fs::write(&file, external).unwrap();
    let conflict = run_in(dir.path(), &[&args[..], &["--expect-preview", id]].concat());
    assert!(!conflict.status.success());
    let error: serde_json::Value = common::parse_response(&conflict.stdout).unwrap();
    assert_eq!(error["error"]["code"], "conflict", "{error}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), external);
    let preview = json_ok(dir.path(), &[&args[..], &["--dry-run"]].concat());
    json_ok(
        dir.path(),
        &[
            &args[..],
            &["--expect-preview", preview["preview_id"].as_str().unwrap()],
        ]
        .concat(),
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), changed);
}

/// A list a command's own cap cut says which cap and how to see the rest;
/// raising it as the hint says lists them all. `parse_response` holds every
/// response the suite reads to the same: no truncated list without a hint.
#[cfg(unix)]
#[test]
fn a_capped_list_names_the_cap_that_cut_it() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("main.rs"),
        "fn one() {}\nfn two() {}\nfn three() {}\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("lib.rs"), "fn four() {}\n").unwrap();
    // Entrypoints are the ones a manifest declares.
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"capped\"\n[lib]\npath = \"lib.rs\"\n[[bin]]\nname = \"capped\"\npath = \"main.rs\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.path().join(".symora")).unwrap();
    let run = |args: &[&str]| {
        json_ok(
            dir.path(),
            &[&["--format", "compact", "--deterministic"], args].concat(),
        )
    };
    let cases: [(&[&str], &str); 3] = [
        (&["symbols", "main.rs"], ""),
        (&["search", "symbols", "*"], ""),
        (&["map", "summary"], "/entrypoints"),
    ];
    for (args, list) in cases {
        let whole = run(args);
        let count = whole
            .pointer(&format!("{list}/count"))
            .unwrap()
            .as_u64()
            .unwrap();
        assert!(count > 1, "{args:?}: {whole}");
        let cut = run(&[args, &["--limit", "1"]].concat());
        let section = cut.pointer(list).unwrap();
        assert_eq!(section["truncated"], true, "{args:?}: {cut}");
        let expected =
            format!("--limit cut this list at 1 of {count}; pass --limit {count} to list them all");
        assert!(
            section["hints"]
                .as_array()
                .unwrap()
                .iter()
                .any(|hint| hint == &serde_json::Value::String(expected.clone())),
            "{args:?}: {cut}"
        );
        let all = run(&[args, &["--limit", &count.to_string()]].concat());
        let section = all.pointer(list).unwrap();
        assert!(section.get("truncated").is_none(), "{args:?}: {all}");
    }
}

/// A position past its file's end is refused, stating the file's extent,
/// before any language server is asked: the configured server does not
/// exist, so a command that reached it would answer `server_not_installed`.
#[cfg(unix)]
#[test]
fn a_position_past_its_files_end_reaches_no_server() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("main.rs"), "fn main() {}\nfn helper() {}\n").unwrap();
    std::fs::create_dir_all(dir.path().join(".symora")).unwrap();
    std::fs::write(
        dir.path().join(".symora/config.toml"),
        "[lsp.servers.rust]\ncommand = \"/nonexistent/rust-analyzer-missing\"\n",
    )
    .unwrap();

    let past_line = "Line 3 is past the end of main.rs, which has 2 lines";
    let past_column = "Column 14 is past the end of line 1 of main.rs, which has 12 characters";
    for (args, message) in [
        (&["refs", "main.rs:3"][..], past_line),
        (&["def", "main.rs:1:14"], past_column),
        (&["hover", "main.rs:3:1"], past_line),
        (&["typedef", "main.rs:3"], past_line),
        (&["implementations", "main.rs:3"], past_line),
        (&["callers", "main.rs:3"], past_line),
        (&["callees", "main.rs:3"], past_line),
        (&["callees", "main.rs:3", "--depth", "2"], past_line),
        (&["callees", "main.rs:1", "--to", "main.rs:3"], past_line),
        (&["context", "main.rs:3", "--all"], past_line),
        (&["impact", "main.rs:3"], past_line),
        (
            &["rename", "main.rs:1:14", "renamed", "--dry-run"],
            past_column,
        ),
        (&["edit", "delete", "main.rs:3", "--dry-run"], past_line),
    ] {
        let out = run_in(dir.path(), &[&["--format", "compact"], args].concat());
        assert!(!out.status.success(), "{args:?} succeeded");
        let json = common::parse_response(&out.stdout).expect("JSON on stdout");
        assert_eq!(
            json["error"]["code"], "invalid_argument",
            "{args:?}: {json}"
        );
        assert_eq!(json["error"]["message"], message, "{args:?}: {json}");
        assert!(
            json["error"]["hint"]
                .as_str()
                .is_some_and(|hint| hint.ends_with("symora symbols -- 'main.rs'")),
            "{args:?}: {json}"
        );
    }
}

/// A `--path` the caller named is an assertion about the tree. A typo that
/// searches an empty domain and answers `0` is the worst reading of it, and
/// "could not be read" is not true either — nothing is there to read.
#[test]
fn a_named_path_that_is_not_there_fails_rather_than_answering_zero() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("a.rs"), "pub fn alpha() {}\n").unwrap();

    let search = ["search", "symbols", "alpha", "--path", "a.rs", "--path"];
    let out = run_in(root, &[&search[..], &["does/not/exist"]].concat());
    let json: serde_json::Value = common::parse_response(&out.stdout).unwrap();
    assert_eq!(json["error"]["code"], "not_found", "{json}");
    assert_eq!(
        json["error"]["message"], "Path not found: does/not/exist",
        "the path that is missing is the one named"
    );
}

/// A file that is not there is refused as the other position errors are:
/// by the path as it was given, relative to the project, with a hint the
/// agent can follow — on every surface that takes a file.
#[test]
fn a_file_that_is_not_there_is_refused_by_the_path_given() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir(root.join("packages")).unwrap();
    std::fs::write(
        root.join("packages/real.py"),
        "def alpha():\n    return 1\n",
    )
    .unwrap();

    for args in [
        &["refs", "packages/nope.py:1"][..],
        &["callers", "packages/nope.py:1:5"],
        &["context", "packages/nope.py:1"],
        &["symbols", "packages/nope.py"],
        &["map", "file", "packages/nope.py"],
        &[
            "edit",
            "delete",
            "packages/nope.py",
            "--symbol",
            "alpha",
            "--dry-run",
        ],
    ] {
        let mut command = vec!["--format", "compact"];
        command.extend_from_slice(args);
        let out = run_in(root, &command);
        let json: serde_json::Value = common::parse_response(&out.stdout).unwrap();
        assert!(!out.status.success(), "{args:?}: {json}");
        assert_eq!(json["error"]["code"], "not_found", "{args:?}: {json}");
        assert_eq!(
            json["error"]["message"], "File not found: packages/nope.py",
            "{args:?}: {json}"
        );
        assert!(
            json["error"]["hint"]
                .as_str()
                .is_some_and(|hint| hint.contains("symora map summary")),
            "{args:?}: {json}"
        );
    }
}

/// A path no search reads is refused rather than answered with a zero about
/// files nobody read: one the project's ignore rules exclude, whether it is the
/// ignored directory or a file beneath it, and the repository's own metadata.
#[test]
fn a_named_path_no_search_reads_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join(".gitignore"), "generated/\n").unwrap();
    std::fs::create_dir(root.join("generated")).unwrap();
    std::fs::write(root.join("generated/g.rs"), "pub fn alpha() {}\n").unwrap();
    std::fs::write(root.join("a.rs"), "pub fn alpha() {}\n").unwrap();

    let refusal = |path: &str| {
        let search = ["search", "symbols", "alpha", "--path", "a.rs", "--path"];
        let out = run_in(root, &[&search[..], &[path]].concat());
        common::parse_response(&out.stdout).unwrap()["error"].clone()
    };
    for ignored in ["generated", "generated/g.rs"] {
        let error = refusal(ignored);
        assert_eq!(error["code"], "unsupported", "{error}");
        assert_eq!(
            error["message"],
            format!(
                "The project's ignore rules exclude {ignored}, and no search reads an ignored path"
            )
        );
    }
    std::fs::create_dir(root.join(".git")).unwrap();
    assert_eq!(refusal(".git")["code"], "invalid_argument");
}

/// `--path` confines a symbol search, brings in the hidden files it names, and
/// is kept by a follow-up the answer advises.
#[test]
fn a_symbol_search_answers_only_inside_the_named_paths() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    for file in [
        "pkg/a/mod.py",
        "pkg/b/mod.py",
        "other/mod.py",
        ".hidden/mod.py",
    ] {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "def shared_marker():\n    pass\n").unwrap();
    }
    let search = |paths: &[&str]| {
        let mut args = vec!["search", "symbols", "shared_marker"];
        for path in paths {
            args.extend(["--path", path]);
        }
        json_ok(root, &args)
    };

    for (path, file) in [
        ("pkg/a/mod.py", "pkg/a/mod.py"),
        (".hidden", ".hidden/mod.py"),
    ] {
        let found = search(&[path]);
        assert_eq!(found["count"], 1, "{found}");
        assert_eq!(found["items"][0]["file"], file, "{found}");
    }
    let directory = search(&["pkg"]);
    assert_eq!(directory["count"], 2, "{directory}");
    assert!(
        directory["next_commands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|command| command
                .as_str()
                .unwrap()
                .starts_with("symora search symbols --path='pkg' --kind=")),
        "{directory}"
    );
    for whole in [&[][..], &["."]] {
        assert_eq!(search(whole)["count"], 3, "{whole:?}");
    }
}

/// A search answers from the files as they are when it runs, so a zero is the
/// tree's own and a declaration written a moment ago is found. A language
/// server that cannot start takes nothing out of an answer a grammar gives.
#[test]
fn a_symbol_search_answers_from_the_files_as_they_are() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("main.rs"), "fn main() {}\n").unwrap();
    std::fs::create_dir(dir.path().join(".symora")).unwrap();
    std::fs::write(
        dir.path().join(".symora/config.toml"),
        "[lsp.servers.rust]\ncommand = \"/nonexistent/rust-analyzer-missing\"\n",
    )
    .unwrap();
    for query in ["written_now", "Shape/written_now", "written_*"] {
        let absent = json_ok(dir.path(), &["search", "symbols", query]);
        assert_eq!(absent["count"], 0, "{absent}");
        for qualifier in ["hints", "coverage_gaps", "incomplete", "next_commands"] {
            assert!(absent.get(qualifier).is_none(), "{query}: {absent}");
        }
    }
    std::fs::write(
        dir.path().join("shape.rs"),
        "struct Shape;\nimpl Shape {\n    fn written_now(&self) {}\n}\n",
    )
    .unwrap();
    for query in ["written_now", "Shape/written_now", "written_*"] {
        let found = json_ok(dir.path(), &["search", "symbols", query]);
        assert_eq!(found["count"], 1, "{query}: {found}");
        assert_eq!(found["items"][0]["name_path"], "Shape/written_now");
        assert_eq!(found["items"][0]["backend"], "ast");
    }
}

/// The tier a run answers from is an input, not an outcome. Without the flag
/// `symbols` prefers a language server, so the same file reads differently on
/// a machine that has one; with it the answer comes from the grammar and says
/// so, which is what lets a caller gate on it. A command with no such source
/// refuses instead of degrading into an answer wearing the same shape.
#[test]
fn a_confined_run_answers_from_the_grammar_or_refuses() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("main.rs"),
        "pub struct Widget;
impl Widget {
    pub fn assemble(&self) {}
}
",
    )
    .unwrap();

    let confined = json_ok(dir.path(), &["symbols", "main.rs", "--deterministic"]);
    assert_eq!(
        confined["backend"], "ast",
        "a confined run must read the grammar, never a server: {confined}"
    );
    let names: Vec<&str> = confined["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|i| i["name"].as_str())
        .collect();
    assert!(
        names.contains(&"assemble"),
        "the grammar answer is still a real one: {names:?}"
    );

    let out = run_in(dir.path(), &["refs", "main.rs:3:12", "--deterministic"]);
    let refused: serde_json::Value = common::parse_response(&out.stdout).expect("JSON on stdout");
    assert_eq!(
        refused["error"]["code"], "unsupported",
        "references have no source that derives from the tree alone: {refused}"
    );

    // A count that could not be taken is absent and says why, never a zero.
    let counted = json_ok(
        dir.path(),
        &["symbols", "main.rs", "--refs", "--deterministic"],
    );
    let items = counted["items"].as_array().expect("items");
    assert!(!items.is_empty(), "{counted}");
    for item in items {
        assert_eq!(item["refs_status"], "not_consulted", "{counted}");
        assert!(item.get("refs").is_none(), "{counted}");
    }
    assert!(counted.get("hints").is_none(), "{counted}");
}

#[test]
fn an_unlimited_file_size_still_allows_grammar_based_symbol_reads() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".symora")).unwrap();
    std::fs::write(
        dir.path().join(".symora/config.toml"),
        "[search]\nmax_file_size_mb = 0\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("main.py"),
        "def live_target():\n    return 1\n",
    )
    .unwrap();

    let answer = json_ok(dir.path(), &["symbols", "main.py", "--deterministic"]);
    assert_eq!(answer["backend"], "ast");
    assert_eq!(answer["items"][0]["name"], "live_target");

    let found = json_ok(dir.path(), &["search", "symbols", "live_target"]);
    assert_eq!(found["items"][0]["name"], "live_target");
}

/// A mutation addresses a declaration through the same reader every other
/// surface does, so a file the grammar can read is editable whether or not a
/// language server is installed. Resolving it through the server alone made
/// `edit` refuse the languages `symbols` had just answered for.
#[test]
fn a_declaration_the_grammar_reads_is_editable_without_a_server() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("main.tf"),
        "terraform {\n  required_version = \">= 1.0\"\n}\n\nvariable \"project_id\" {\n  type = string\n}\n",
    )
    .unwrap();
    let config_dir = dir.path().join(".symora");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        "[lsp.servers.terraform]\ncommand = \"/nonexistent/terraform-ls\"\n",
    )
    .unwrap();

    json_ok(
        dir.path(),
        &[
            "edit",
            "replace-body",
            "main.tf",
            "--symbol",
            "project_id",
            "--body",
            "variable \"project_id\" {\n  type    = string\n  default = \"demo\"\n}",
        ],
    );

    let after = std::fs::read_to_string(dir.path().join("main.tf")).unwrap();
    assert!(
        after.contains("default = \"demo\""),
        "the edit did not land: {after}"
    );
    assert!(
        after.contains("required_version"),
        "the edit took a neighbouring block with it: {after}"
    );
}

/// The grammar's answer is flat — a class and its methods are siblings — and
/// a body line addresses the method it is in, as it does in a server's tree,
/// never the class around it.
#[test]
fn a_body_line_the_grammar_reads_addresses_its_method() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("Shop.java"),
        "public class Shop {\n    int total(int a) {\n        return a + 1;\n    }\n\n    \
         int price(int b) {\n        return b * 2;\n    }\n}\n",
    )
    .unwrap();
    let config_dir = dir.path().join(".symora");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        "[lsp.servers.java]\ncommand = \"/nonexistent/jdtls\"\n",
    )
    .unwrap();

    let preview = json_ok(
        dir.path(),
        &[
            "edit",
            "replace-body",
            "Shop.java:3",
            "--body",
            "    int total(int a) {\n        return a;\n    }",
            "--dry-run",
        ],
    );
    assert_eq!(preview["target_symbol"], "Shop/total", "{preview}");
    assert_eq!(preview["lines"]["start"], 2, "{preview}");
    assert_eq!(preview["lines"]["end"], 4, "{preview}");
}

/// A symbol edit is refused before it writes when its source would not do
/// what the edit names: a blank definition would delete the declaration
/// without the report of dangling references `edit delete` makes, and an
/// empty insertion changes nothing. A blank line is still something to
/// insert.
#[test]
fn a_symbol_edit_without_code_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let source = "def total(a):\n    return a + 1\n";
    std::fs::write(dir.path().join("shop.py"), source).unwrap();
    let config_dir = dir.path().join(".symora");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        "[lsp.servers.python]\ncommand = \"/nonexistent/pyright\"\n",
    )
    .unwrap();
    let edit = |operation: &str, flag: &str, code: &str| {
        run_in(
            dir.path(),
            &[
                "edit",
                operation,
                "shop.py",
                "--symbol",
                "total",
                flag,
                code,
                "--dry-run",
            ],
        )
    };

    for (operation, flag, code) in [
        ("replace-body", "--body", ""),
        ("replace-body", "--body", " \n\t"),
        ("insert-before", "--code", ""),
        ("insert-after", "--code", ""),
    ] {
        let out = edit(operation, flag, code);
        assert!(
            !out.status.success(),
            "{operation} {code:?} unexpectedly succeeded"
        );
        let response = common::parse_response(&out.stdout).unwrap();
        assert_eq!(response["error"]["code"], "invalid_argument", "{response}");
        if operation == "replace-body" {
            assert!(
                response["error"]["hint"]
                    .as_str()
                    .is_some_and(|hint| hint.contains("edit delete")),
                "{response}"
            );
        }
    }
    assert!(edit("insert-before", "--code", "\n").status.success());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("shop.py")).unwrap(),
        source
    );
}

/// The grammar's answer carries a member's container in its `name_path`, and
/// `edit --symbol` resolves the path `symbols` printed, as it does against a
/// server's tree.
#[test]
fn a_path_the_grammar_answer_prints_addresses_its_member() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("svc.py"),
        "class Service:\n    def start(self):\n        return 1\n\n\
         def start():\n    return 2\n",
    )
    .unwrap();
    let config_dir = dir.path().join(".symora");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        "[lsp.servers.python]\ncommand = \"/nonexistent/pyright\"\n",
    )
    .unwrap();

    let listed = json_ok(dir.path(), &["symbols", "svc.py"]);
    let method = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == "start" && item["line"] == 2)
        .unwrap_or_else(|| panic!("no method row: {listed}"));
    let path = method["name_path"].as_str().unwrap();
    assert_eq!(path, "Service/start", "{listed}");

    for pattern in [path, "*/start"] {
        let preview = json_ok(
            dir.path(),
            &["edit", "delete", "svc.py", "--symbol", pattern, "--dry-run"],
        );
        assert_eq!(preview["lines"]["start"], 2, "{pattern}: {preview}");
        assert_eq!(preview["lines"]["end"], 3, "{pattern}: {preview}");
    }
}

#[test]
fn pattern_batches_refuse_overlapping_original_ranges_before_preview_or_write() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("sample.py");
    for (source, pattern, replacement) in [
        (
            "answer = outer(inner())\ntail = 42\n",
            "(call) @target",
            "replacement",
        ),
        (
            "def outer():\n    def inner():\n        return 1\n    return inner()\n\ndef tail():\n    return 2\n",
            "(function_definition) @target",
            "def replacement():\n    pass",
        ),
    ] {
        std::fs::write(&file, source).unwrap();
        for preview in [true, false] {
            let mut args = vec![
                "edit",
                "pattern",
                "sample.py",
                "--pattern",
                pattern,
                "--lang",
                "python",
                "--text",
                replacement,
                "--index",
                "all",
            ];
            if preview {
                args.push("--dry-run");
            }
            let out = run_in(dir.path(), &args);
            assert!(!out.status.success(), "{args:?} unexpectedly succeeded");
            let response: serde_json::Value = common::parse_response(&out.stdout).unwrap();
            assert_eq!(response["error"]["code"], "invalid_argument", "{response}");
            assert!(
                response["error"]["hint"]
                    .as_str()
                    .is_some_and(|hint| hint.contains("--index")),
                "{response}"
            );
            assert_eq!(std::fs::read_to_string(&file).unwrap(), source);
        }
    }
}

/// Another language's grammar still parses a file, into errors a pattern finds
/// nothing in, so a file whose extension names another language is refused
/// rather than answered with no matches. A file whose name names none is read
/// as the language the caller says it is.
#[test]
fn a_pattern_refuses_a_file_whose_extension_names_another_language() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("lib.rs"), "fn alpha() {}\n").unwrap();
    std::fs::write(dir.path().join("style.css"), "a {}\n").unwrap();
    std::fs::write(dir.path().join("Script.PY"), "x = 1\n").unwrap();
    std::fs::write(dir.path().join("deploy"), "#!/bin/sh\nrelease now\n").unwrap();
    let edit = |file, lang, pattern| {
        [
            "edit",
            "pattern",
            file,
            "--pattern",
            pattern,
            "--lang",
            lang,
            "--text",
            "y",
            "--dry-run",
        ]
    };
    for (file, hint) in [
        ("lib.rs", "--lang rust"),
        ("style.css", "your own editing tool"),
    ] {
        let out = run_in(dir.path(), &edit(file, "python", "(identifier) @name"));
        assert!(!out.status.success(), "{file} unexpectedly succeeded");
        let response: serde_json::Value = common::parse_response(&out.stdout).unwrap();
        assert_eq!(response["error"]["code"], "invalid_argument", "{response}");
        assert!(
            response["error"]["hint"]
                .as_str()
                .is_some_and(|text| text.contains(hint)),
            "{response}"
        );
    }
    for (file, lang, pattern) in [
        ("Script.PY", "python", "(identifier) @name"),
        ("deploy", "shellscript", "(command_name) @name"),
    ] {
        let read = json_ok(dir.path(), &edit(file, lang, pattern));
        assert_eq!(read["count"], 1, "{file}: {read}");
    }
}

#[test]
fn pattern_batches_apply_disjoint_ranges_against_the_original_document() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("sample.py");
    for (source, pattern, replacement, expected) in [
        (
            "label = '가😀'; answer = first() + second()\ntail = 42\n",
            "(call) @target",
            "replacement",
            "label = '가😀'; answer = replacement + replacement\ntail = 42\n",
        ),
        (
            "def first():\r\n    return 1\r\n\r\ndef second():\r\n    return 2\r\n",
            "(function_definition) @target",
            "def replacement():\n    pass",
            "def replacement():\r\n    pass\r\n\r\ndef replacement():\r\n    pass\r\n",
        ),
        // The outer capture is the one replaced, though it is written last.
        (
            "log.warn(a)\nlog.warn(b)\n",
            "(attribute object: (identifier) @o attribute: (identifier) @a) @target",
            "log.warning",
            "log.warning(a)\nlog.warning(b)\n",
        ),
    ] {
        std::fs::write(&file, source).unwrap();
        let args = [
            "edit",
            "pattern",
            "sample.py",
            "--pattern",
            pattern,
            "--lang",
            "python",
            "--text",
            replacement,
            "--index",
            "all",
        ];
        let preview = json_ok(dir.path(), &[&args[..], &["--dry-run"]].concat());
        assert_eq!(preview["count"], 2, "{preview}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), source);
        let applied = json_ok(dir.path(), &args);
        assert_eq!(applied["count"], 2, "{applied}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), expected);
        for (before, after) in preview["items"]
            .as_array()
            .unwrap()
            .iter()
            .zip(applied["items"].as_array().unwrap())
        {
            assert_eq!(before["bytes_changed"], after["bytes_changed"]);
        }
        let actual_delta = expected.len() as i64 - source.len() as i64;
        let reported_delta: i64 = applied["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["bytes_changed"].as_i64().unwrap())
            .sum();
        assert_eq!(reported_delta, actual_delta, "{applied}");
    }
}

#[test]
fn pattern_previews_and_metadata_preserve_original_eof_and_line_endings() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("sample.py");
    for (source, pattern, replacement, expected, hunk) in [
        (
            "x = 1\n",
            "(module)",
            "x = 2",
            "x = 2",
            "@@ -1,1 +1,1 @@\n-x = 1\n+x = 2\n\\ No newline at end of file\n",
        ),
        (
            "x = 1\r\n",
            "(module)",
            "x = 2\n",
            "x = 2\r\n",
            "@@ -1,1 +1,1 @@\n-x = 1\r\n+x = 2\r\n",
        ),
        (
            "x = 1",
            "(module)",
            "x = 2\n",
            "x = 2\n",
            "@@ -1,1 +1,1 @@\n-x = 1\n\\ No newline at end of file\n+x = 2\n",
        ),
        (
            "",
            "(module)",
            "x = 2\n",
            "x = 2\n",
            "@@ -0,0 +1,1 @@\n+x = 2\n",
        ),
        ("x = 1\n", "(module)", "", "", "@@ -1,1 +0,0 @@\n-x = 1\n"),
        (
            "answer = call(\r\n    1,\n    2\r\n)\n",
            "(call)",
            "value",
            "answer = value\n",
            "@@ -1,4 +1,1 @@\n-answer = call(\r\n-    1,\n-    2\r\n-)\n+answer = value\n",
        ),
    ] {
        std::fs::write(&file, source).unwrap();
        let args = [
            "edit",
            "pattern",
            "sample.py",
            "--pattern",
            pattern,
            "--lang",
            "python",
            "--text",
            replacement,
            "--index",
            "all",
        ];
        let preview = json_ok(dir.path(), &[&args[..], &["--dry-run"]].concat());
        assert_eq!(preview["count"], 1, "{preview}");
        assert_eq!(preview["items"][0]["preview"], hunk, "{preview}");
        assert_eq!(std::fs::read(&file).unwrap(), source.as_bytes());

        let applied = json_ok(dir.path(), &args);
        assert_eq!(applied["count"], 1, "{applied}");
        assert_eq!(std::fs::read(&file).unwrap(), expected.as_bytes());
        let delta = expected.len() as i64 - source.len() as i64;
        assert_eq!(applied["items"][0]["bytes_changed"], delta, "{applied}");
        assert_eq!(preview["items"][0]["bytes_changed"], delta, "{preview}");
    }
}

/// A symbol found across the workspace carries its own source: a property's
/// getter and setter share a path, and each keeps the declaration that holds
/// its position.
#[test]
fn a_searched_symbol_carries_its_own_source() {
    let dir = tempfile::tempdir().unwrap();
    let svc = dir.path().join("svc.py");
    std::fs::write(
        &svc,
        "class Service:\n    def start(self):\n        return 1\n\n    @property\n    \
         def port(self):\n        return 1\n\n    @port.setter\n    def port(self, value):\n        \
         pass\n",
    )
    .unwrap();

    let query = ["search", "symbols", "Service/start", "--lang", "python"];
    let bodied = json_ok(dir.path(), &[&query[..], &["--body"]].concat());
    assert_eq!(
        bodied["items"][0]["body"], "    def start(self):\n        return 1",
        "{bodied}"
    );
    let signed = json_ok(dir.path(), &[&query[..], &["--signature"]].concat());
    assert_eq!(
        signed["items"][0]["signature"], "def start(self)",
        "{signed}"
    );
    let accessors = [
        "search",
        "symbols",
        "Service/port",
        "--lang",
        "python",
        "--body",
    ];
    let bodies = |answer: &serde_json::Value| -> Vec<serde_json::Value> {
        answer["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["body"].clone())
            .collect()
    };
    let paired = json_ok(dir.path(), &accessors);
    assert_eq!(
        bodies(&paired),
        [
            "    @property\n    def port(self):\n        return 1",
            "    @port.setter\n    def port(self, value):\n        pass",
        ],
        "{paired}"
    );
}

/// A path query is matched as a path: `E/a` names no part of `Shape/area`,
/// the absolute `/E/a` finds what `E/a` names at the top, and `E/a[method]`
/// the method among them, as a qualified glob does.
#[test]
fn a_path_query_answers_by_path_not_by_substring() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("shapes.py"),
        "class Shape:\n    def area(self):\n        return 1\n\n\
         class E:\n    def a(self):\n        return 2\n",
    )
    .unwrap();

    let answer = json_ok(dir.path(), &["search", "symbols", "E/a"]);
    let paths: Vec<_> = answer["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["name_path"].clone())
        .collect();
    assert_eq!(paths, ["E/a"], "{answer}");
    assert_eq!(answer["count"], 1, "{answer}");

    let absolute = json_ok(dir.path(), &["search", "symbols", "/E/a"]);
    assert_eq!(absolute["count"], 1, "{absolute}");
    assert_eq!(absolute["items"][0]["name_path"], "E/a", "{absolute}");

    let qualified = json_ok(dir.path(), &["search", "symbols", "E/a[method]"]);
    assert_eq!(qualified["count"], 1, "{qualified}");
    let other_kind = json_ok(dir.path(), &["search", "symbols", "E/a[class]"]);
    assert_eq!(other_kind["count"], 0, "{other_kind}");

    for glob in ["*/area[method]", "Shape/*[method]"] {
        let answer = json_ok(dir.path(), &["search", "symbols", glob]);
        assert_eq!(answer["count"], 1, "{glob}: {answer}");
        assert_eq!(answer["items"][0]["name_path"], "Shape/area", "{answer}");
    }
}

/// A computed member is named by its brackets, whatever kind their text
/// spells, alone or under what encloses it.
#[test]
fn a_computed_member_is_found_by_its_brackets() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("c.ts"),
        "const key = \"k\";\nconst method = \"m\";\n\
         export class C {\n  [key](): number {\n    return 1;\n  }\n  \
         [method](): number {\n    return 2;\n  }\n}\n",
    )
    .unwrap();

    let paths = |query: &str| -> Vec<serde_json::Value> {
        let answer = json_ok(dir.path(), &["search", "symbols", query]);
        answer["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["name_path"].clone())
            .collect()
    };
    assert_eq!(paths("[key]"), ["C/[key]"]);
    assert_eq!(paths("C/[key]"), ["C/[key]"]);
    assert_eq!(paths("C/[method]"), ["C/[method]"]);
    assert_eq!(paths("C/[key][method]"), ["C/[key]"]);
}

/// A decorator, an attribute, a Rust doc comment or a C++ template header is
/// part of the declaration it heads, so deleting the declaration without a
/// server takes those lines with it rather than leaving them on whatever
/// follows. So is the statement or token that holds a declaration alone — an
/// `export`, a `const` or Go `type` declaring one name, `extern "C"`, a C++
/// type's closing `;`, a member's `;` or a field's `,` — so a whole-line edit
/// takes it rather than refusing to split its line. A C prototype the grammar
/// read into the function defined after it is no part of that function, so
/// deleting the function leaves it, and leaves whole a directive or a
/// conditional written between the two; one written between the function's
/// own words goes with it.
#[test]
fn a_whole_line_edit_takes_all_the_syntax_of_a_declaration() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("m.py"),
        "import functools\n\n\n@functools.cache\ndef compute(x):\n    return x * 2\n\n\n\
         def other():\n    return 1\n",
    )
    .unwrap();
    std::fs::write(
        root.join("lib.rs"),
        "pub fn keep() {}\n\n/// Doubles.\n#[inline]\npub fn gone(x: u32) -> u32 {\n    x * 2\n\
         }\n\npub fn next() {}\n\npub struct Store {\n    pub items: Vec<u32>,\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("svc.ts"),
        "export function start() {\n  return 1;\n}\n\nexport const handler = () => {\n  \
         return 2;\n};\n\ninterface Runnable {\n  run(): void;\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("m.cpp"),
        "template <typename T>\nT twice(T x) {\n    return x;\n}\n\ntemplate <typename T>\n\
         class Box {\n    T v;\n};\n\nextern \"C\" int cfun() {\n    return 2;\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("types.go"),
        "package p\n\ntype Foo struct {\n\tA int\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("e.c"),
        "#include <stddef.h>\nextern NCURSES_EXPORT(int) PAIR_NUMBER (int);\nextern\n\
         NCURSES_EXPORT(WINDOW *) derwin (WINDOW *,int,int,int,int);\n\
         extern NCURSES_EXPORT(int) doupdate (void);\n\
         static int WIN_CDECL g(void* ctx, const void* lp) {\n    return 0;\n}\n\
         int after(int x);\n",
    )
    .unwrap();
    let curses = "extern NCURSES_EXPORT(char *) NCURSES_SP_NAME(keybound) (SCREEN*, int, int);\n\
                  extern NCURSES_EXPORT(int) NCURSES_SP_NAME(assume_default_colors) (SCREEN*, int, int);\n";
    let g = "static int WIN_CDECL g(int y) { if (y) { return 1; } return y; }";
    for (file, written) in [
        (
            "define.h",
            format!("#define NCURSES_ATTR_SHIFT \\\n     8\n{g}"),
        ),
        ("ifdef.h", format!("#ifdef X\nEXTRA_WORD\n#endif\n{g}")),
        (
            "head.h",
            "static int\n#ifdef WIN\nWIN_CDECL\n#endif\ng(int y) { return y; }".to_string(),
        ),
    ] {
        std::fs::write(
            root.join(file),
            format!("{curses}{written}\nint after(int x);\n"),
        )
        .unwrap();
    }
    let config_dir = root.join(".symora");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        "[lsp.servers.python]\ncommand = \"/nonexistent/pyright\"\n\
         [lsp.servers.rust]\ncommand = \"/nonexistent/rust-analyzer\"\n\
         [lsp.servers.typescript]\ncommand = \"/nonexistent/tsserver\"\n\
         [lsp.servers.cpp]\ncommand = \"/nonexistent/clangd\"\n\
         [lsp.servers.go]\ncommand = \"/nonexistent/gopls\"\n",
    )
    .unwrap();

    for (file, symbol, start, end) in [
        ("m.py", "compute", 4, 6),
        ("lib.rs", "gone", 3, 7),
        ("lib.rs", "items", 12, 12),
        ("svc.ts", "start", 1, 3),
        ("svc.ts", "handler", 5, 7),
        ("svc.ts", "run", 10, 10),
        ("m.cpp", "twice", 1, 4),
        ("m.cpp", "Box", 6, 9),
        ("m.cpp", "cfun", 11, 13),
        ("types.go", "Foo", 3, 5),
        ("e.c", "derwin", 3, 4),
        ("e.c", "doupdate", 5, 5),
        ("e.c", "g", 6, 8),
        ("define.h", "g", 5, 5),
        ("ifdef.h", "g", 6, 6),
        ("head.h", "g", 3, 7),
    ] {
        let preview = json_ok(
            root,
            &[
                "edit",
                "replace-body",
                file,
                "--symbol",
                symbol,
                "--body",
                "x",
                "--dry-run",
            ],
        );
        assert_eq!(preview["lines"]["start"], start, "{preview}");
        assert_eq!(preview["lines"]["end"], end, "{preview}");
    }
}

/// The lines a delete names are the ones it takes, the blank ones beside the
/// declaration included, so the preview, the answer and the file agree.
#[test]
fn a_delete_names_every_line_it_takes() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("m.py");
    let one = "def one():\n    return 1\n";
    let two = "def two():\n    return 2\n";
    let source = format!("{one}\ndef gone():\n    return 0\n\n\n{two}");
    std::fs::write(&file, &source).unwrap();
    std::fs::create_dir(dir.path().join(".symora")).unwrap();
    std::fs::write(
        dir.path().join(".symora/config.toml"),
        "[lsp.servers.python]\ncommand = \"/nonexistent/pyright\"\n",
    )
    .unwrap();
    let delete = ["edit", "delete", "m.py", "--symbol", "gone"];
    let preview = json_ok(dir.path(), &[&delete[..], &["--dry-run"]].concat());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), source);
    let applied = json_ok(dir.path(), &delete);
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        format!("{one}\n\n{two}")
    );
    for answer in [&preview, &applied] {
        assert_eq!(answer["lines"]["start"], 3, "{answer}");
        assert_eq!(answer["lines"]["end"], 5, "{answer}");
    }
}

/// A statement that declares several names is the whole declaration of
/// each: both names are listed, a line of the statement changed both, a
/// declaration inserted after one goes after the statement, a whole-line
/// edit of one is refused rather than taking the other with it, and a column
/// addresses the name it is on, or on the shared keyword neither.
#[test]
fn a_statement_declaring_several_names_is_each_ones_declaration() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    let source = "package p\n\nfunc pick(a, b int) (int, int) { return a, b }\n\n\
                  var lo, hi = pick(\n\t1,\n\t2,\n)\n";
    std::fs::write(repo.join("p.go"), source).unwrap();
    std::fs::create_dir_all(repo.join(".symora")).unwrap();
    std::fs::write(
        repo.join(".symora/config.toml"),
        "[lsp.servers.go]\ncommand = \"/nonexistent/gopls\"\n",
    )
    .unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "init"]);

    let listed = json_ok(repo, &["symbols", "p.go"]);
    let names: Vec<&str> = listed["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|item| item["name"].as_str())
        .collect();
    assert_eq!(names, ["pick", "lo", "hi"], "{listed}");

    let inserted = json_ok(
        repo,
        &[
            "edit",
            "insert-after",
            "p.go",
            "--symbol",
            "hi",
            "--code",
            "func added() {}",
            "--dry-run",
        ],
    );
    assert_eq!(inserted["lines"]["start"], 5, "{inserted}");
    assert_eq!(inserted["lines"]["end"], 8, "{inserted}");

    for (operation, symbol, other) in [("delete", "lo", "'hi'"), ("replace-body", "hi", "'lo'")] {
        let mut args = vec!["edit", operation, "p.go", "--symbol", symbol, "--dry-run"];
        if operation == "replace-body" {
            args.extend(["--body", "var hi = 3"]);
        }
        let out = run_in(repo, &args);
        let refused: serde_json::Value = common::parse_response(&out.stdout).unwrap();
        assert_eq!(refused["error"]["code"], "unsupported", "{refused}");
        let message = refused["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains(other), "{operation} {symbol}: {refused}");
    }

    let on_name = json_ok(
        repo,
        &[
            "edit",
            "insert-after",
            "p.go:5:5",
            "--code",
            "func added() {}",
            "--dry-run",
        ],
    );
    assert_eq!(on_name["target_symbol"], "lo", "{on_name}");
    let out = run_in(repo, &["edit", "delete", "p.go:5:1", "--dry-run"]);
    let on_keyword: serde_json::Value = common::parse_response(&out.stdout).unwrap();
    assert_eq!(
        on_keyword["error"]["code"], "invalid_argument",
        "{on_keyword}"
    );

    std::fs::write(repo.join("p.go"), source.replace("\t2,", "\t3,")).unwrap();
    let page = json_ok(repo, &["diff-impact"]);
    let mut rows: Vec<String> = page["changes"]["items"]
        .as_array()
        .expect("changes")
        .iter()
        .map(|change| format!("{} {}", change["name"], change["change_type"]))
        .collect();
    rows.sort();
    assert_eq!(rows, [r#""hi" "modified""#, r#""lo" "modified""#], "{page}");
}

/// The body `symbols --body` returns is the span `edit replace-body`
/// replaces, so a body read, changed and passed back keeps the decorator its
/// declaration opens with; its signature keeps the decorator and omits the body.
#[test]
fn a_body_read_changed_and_passed_back_keeps_its_decorator() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("m.py"),
        "import functools\n\n\n@functools.cache\ndef top():\n    return 2\n",
    )
    .unwrap();
    let config_dir = root.join(".symora");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        "[lsp.servers.python]\ncommand = \"/nonexistent/pyright\"\n",
    )
    .unwrap();

    let read = json_ok(root, &["symbols", "m.py", "--symbol", "top", "--body"]);
    let body = read["items"][0]["body"].as_str().unwrap_or_default();
    assert_eq!(body, "@functools.cache\ndef top():\n    return 2", "{read}");
    let signed = json_ok(root, &["symbols", "m.py", "--symbol", "top", "--signature"]);
    assert_eq!(
        signed["items"][0]["signature"], "@functools.cache\ndef top()",
        "{signed}"
    );

    let changed = body.replace("return 2", "return 3");
    json_ok(
        root,
        &[
            "edit",
            "replace-body",
            "m.py",
            "--symbol",
            "top",
            "--body",
            &changed,
        ],
    );
    assert_eq!(
        std::fs::read_to_string(root.join("m.py")).unwrap(),
        "import functools\n\n\n@functools.cache\ndef top():\n    return 3\n"
    );
}

/// Ranking orders an answer; it does not decide which declarations a caller
/// is allowed to see. A query that matches both callables and named values
/// returns all of them up to the limit asked for, ranked — dropping the rest
/// would report `truncated`, whose remedy is a larger limit, for rows no
/// limit brings back.
#[test]
fn a_symbol_search_emits_every_match_the_limit_admits() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("mod.py"),
        "def alpha_one():\n    pass\n\n\ndef alpha_two():\n    pass\n\n\ndef alpha_three():\n    pass\n\n\nALPHA_LEFT = 1\nALPHA_RIGHT = 2\n",
    )
    .unwrap();

    let page = json_ok(
        dir.path(),
        &[
            "search",
            "symbols",
            "alpha",
            "--lang",
            "python",
            "--limit",
            "10",
            "--deterministic",
        ],
    );
    let rows = page["items"].as_array().expect("items");
    let names: Vec<&str> = rows.iter().filter_map(|r| r["name"].as_str()).collect();
    assert_eq!(
        rows.len(),
        5,
        "three callables and two named values all match under the limit: {page}"
    );
    assert!(
        names.contains(&"ALPHA_LEFT") && names.contains(&"ALPHA_RIGHT"),
        "a named value is a declaration, not noise to drop: {names:?}"
    );
    assert_eq!(
        page["truncated"].as_bool(),
        None,
        "nothing was held back, so nothing claims it was: {page}"
    );
}

/// `diff-impact` stops at `--max-symbols` before it runs out of changed
/// symbols, and every count it publishes is then a lower bound. Saying so is
/// what lets a reviewer treat it as a gap to close rather than a population to
/// reason from — the counts alone read as the whole blast radius.
#[test]
fn a_capped_diff_analysis_says_its_counts_are_a_lower_bound() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("a.py"), "def one():\n    pass\n").unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "init"]);
    std::fs::write(
        repo.join("a.py"),
        "def one():\n    return 1\n\n\ndef two():\n    pass\n\n\ndef three():\n    pass\n",
    )
    .unwrap();
    // A second cause of a hint, so the order of the hints is tested.
    std::fs::write(repo.join("gen.py"), "x = 1\n").unwrap();
    std::fs::write(repo.join(".git/info/attributes"), "gen.py -diff\n").unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "change"]);

    let capped = json_ok(
        repo,
        &[
            "--deterministic",
            "diff-impact",
            "HEAD~1",
            "--max-symbols",
            "1",
        ],
    );
    assert_eq!(
        capped["incomplete"].as_bool(),
        Some(true),
        "a capped analysis publishes counts that are short: {capped}"
    );
    assert!(
        capped["hints"][0]
            .as_str()
            .is_some_and(|s| s.contains("--max-symbols") && s.contains("--path")),
        "the cause of `incomplete`, the cap, leads the hints with its remedies: {capped}"
    );

    let whole = json_ok(
        repo,
        &[
            "--deterministic",
            "diff-impact",
            "HEAD~1",
            "--max-symbols",
            "0",
        ],
    );
    assert_eq!(
        whole["incomplete"].as_bool(),
        None,
        "an analysis that ran out of candidates claims no shortfall: {whole}"
    );
}

/// A deletion has no references to count, so it takes none of the room
/// `--max-symbols` makes for the symbols whose references are counted: the
/// cap bounds the deletions listed apart from them. The analysis stops at
/// the file the cap leaves no room for a counted symbol in, so the files
/// after it, deletions and all, are not listed, and the answer says it is
/// short.
#[test]
fn a_deletion_takes_none_of_the_caps_room() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    std::fs::write(
        repo.join("a.py"),
        "def gone():\n    pass\n\n\ndef keep():\n    pass\n\n\ndef old_name():\n    pass\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("b.py"),
        "def stays():\n    pass\n\n\ndef dropped():\n    pass\n",
    )
    .unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "init"]);
    std::fs::write(
        repo.join("a.py"),
        "def keep():\n    return 1\n\n\ndef new_name():\n    pass\n",
    )
    .unwrap();
    std::fs::write(repo.join("b.py"), "def stays():\n    pass\n").unwrap();

    let analyse = |max: &str| {
        let page = json_ok(
            repo,
            &["--deterministic", "diff-impact", "--max-symbols", max],
        );
        let mut rows: Vec<String> = page["changes"]["items"]
            .as_array()
            .expect("changes")
            .iter()
            .map(|row| format!("{} {}", row["name"].as_str().unwrap(), row["change_type"]))
            .collect();
        rows.sort();
        (page, rows)
    };
    let (capped, rows) = analyse("1");
    assert_eq!(
        rows.iter()
            .filter(|row| row.ends_with("\"deleted\""))
            .count(),
        1,
        "one deletion is listed beside the one changed symbol the cap admits: {capped}"
    );
    assert_eq!(capped["changes"]["count"], 2, "{capped}");
    assert_eq!(capped["incomplete"].as_bool(), Some(true), "{capped}");
    assert_eq!(
        capped["unmeasured_files"],
        serde_json::json!(["a.py", "b.py"]),
        "a.py, whose rows the cap refused some of, and b.py, which it never read: {capped}"
    );

    let (full, rows) = analyse("2");
    assert_eq!(
        rows,
        [
            "gone \"deleted\"",
            "keep \"modified\"",
            "new_name \"added\"",
            "old_name \"deleted\""
        ],
        "b.py, after the file the cap filled, is not read: {full}"
    );
    assert_eq!(full["incomplete"].as_bool(), Some(true), "{full}");
    assert_eq!(
        full["unmeasured_files"],
        serde_json::json!(["b.py"]),
        "the file the cap stopped before is named, not dropped: {full}"
    );
    assert!(
        full["hints"][0]
            .as_str()
            .is_some_and(|hint| hint.contains("--max-symbols") && hint.contains("b.py")),
        "the cause of `incomplete`, the cap, leads the hints and names the file: {full}"
    );

    let (whole, rows) = analyse("3");
    assert!(rows.contains(&"dropped \"deleted\"".to_string()), "{whole}");
    assert_eq!(rows.len(), 5, "{whole}");
    assert_eq!(whole["incomplete"].as_bool(), None, "{whole}");
    assert!(whole.get("unmeasured_files").is_none(), "{whole}");
    // `--deterministic` counts no reference, so there is no total to state,
    // only the reason none was taken, for each row it was not.
    assert!(whole.get("total_references").is_none(), "{whole}");
    assert_eq!(
        whole["refs_status_counts"],
        serde_json::json!({"not_consulted": 2}),
        "{whole}"
    );
}

/// A cap reached in the changed code leaves every changed file disclosed: the
/// changed Markdown file is listed among the unmeasured files, and so are the
/// code the cap stopped before reading and the file it stopped in. Each file
/// is a row or an unmeasured file with its cause in the hints, never neither.
#[test]
fn a_cap_reached_in_code_leaves_every_changed_file_disclosed() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    let two = |body: &str| format!("def one():\n    {body}\n\n\ndef two():\n    {body}\n");
    std::fs::write(repo.join("a.py"), two("pass")).unwrap();
    std::fs::write(repo.join("c.py"), two("pass")).unwrap();
    std::fs::write(repo.join("README.md"), "# Title\n\nold\n").unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "init"]);
    std::fs::write(repo.join("a.py"), two("return 1")).unwrap();
    std::fs::write(repo.join("c.py"), two("return 1")).unwrap();
    std::fs::write(repo.join("README.md"), "# Title\n\nnew\n").unwrap();

    let page = json_ok(
        repo,
        &["--deterministic", "diff-impact", "--max-symbols", "1"],
    );
    assert_eq!(page["incomplete"].as_bool(), Some(true), "{page}");
    assert_eq!(
        named_rows(&page),
        [("one".to_string(), "modified".to_string())],
        "{page}"
    );
    assert_eq!(
        page["unmeasured_files"],
        serde_json::json!(["README.md", "a.py", "c.py"]),
        "{page}"
    );
    let hints: Vec<&str> = page["hints"]
        .as_array()
        .expect("hints")
        .iter()
        .filter_map(|hint| hint.as_str())
        .collect();
    assert!(
        hints[0].contains("--max-symbols") && hints[0].contains("a.py, c.py"),
        "{page}"
    );
    assert!(
        hints
            .iter()
            .any(|hint| hint.contains("not read as symbols: README.md")),
        "{page}"
    );
}

/// Documentation and configuration — keys a TOML server lists, headings a
/// Markdown one does — are not broken into a row each: the files are listed
/// among the unmeasured ones with a hint saying why, no server is asked
/// about them, and the cap counts the changed code alone.
#[cfg(unix)]
#[test]
fn documentation_and_configuration_are_listed_unmeasured_rather_than_by_key() {
    let Some(dir) = reference_served_repo(&[
        (
            "a.toml",
            "[deps]\nx = \"1\"\ny = \"1\"\n",
            "[deps]\nx = \"2\"\ny = \"2\"\n",
        ),
        ("README.md", "# Title\n\nold\n", "# Title\n\nnew\n"),
        (
            "b.py",
            "def one():\n    pass\n",
            "def one():\n    return 1\n",
        ),
    ]) else {
        return;
    };
    let repo = dir.path();
    let page = diff_impact_in_process(repo, &["--max-symbols", "1"]);
    assert_eq!(
        named_rows(&page),
        [("one".to_string(), "modified".to_string())],
        "{page}"
    );
    assert_eq!(
        page["unmeasured_files"],
        serde_json::json!(["README.md", "a.toml"]),
        "{page}"
    );
    assert!(page.get("incomplete").is_none(), "{page}");
    assert!(
        page["hints"]
            .as_array()
            .is_some_and(|hints| hints.iter().any(|hint| {
                hint.as_str().is_some_and(|hint| {
                    hint.starts_with(
                        "Documentation and configuration files are not read as symbols: \
                         README.md, a.toml.",
                    )
                })
            })),
        "{page}"
    );
    let asked = std::fs::read_to_string(repo.join(".symora/log")).unwrap();
    assert!(
        asked
            .lines()
            .all(|line| !line.ends_with(" a.toml") && !line.ends_with(" README.md")),
        "no server is asked about them: {asked}"
    );
}

/// A repository whose Python, TOML and Markdown files
/// `tests/fixtures/lsp/reference_server.py` serves, logging what it is asked
/// to `.symora/log`, and whose Go server is not installed, with each file's
/// `base` committed and its `head` written over it in the working tree.
/// `None` where python3 does not run, which the fake needs.
#[cfg(unix)]
fn reference_served_repo(files: &[(&str, &str, &str)]) -> Option<tempfile::TempDir> {
    if Command::new("python3").arg("--version").output().is_err() {
        eprintln!("skipped: the reference fixture requires python3");
        return None;
    }
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join(".git/info/exclude"), ".symora/\n").unwrap();
    for (path, base, _) in files {
        std::fs::write(repo.join(path), base).unwrap();
        git(repo, &["add", "--", path]);
    }
    git(repo, &["commit", "-qm", "base"]);
    for (path, _, head) in files {
        std::fs::write(repo.join(path), head).unwrap();
    }
    let server = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/lsp/reference_server.py");
    let fake =
        serde_json::json!({"command": "python3", "args": [server, repo.join(".symora/log")]});
    let config = serde_json::json!({"lsp": {"servers": {
        "python": fake,
        "toml": fake,
        "markdown": fake,
        "go": {"command": "/nonexistent/gopls"},
    }}});
    std::fs::create_dir(repo.join(".symora")).unwrap();
    std::fs::write(
        repo.join(".symora/config.toml"),
        toml::to_string(&config).unwrap(),
    )
    .unwrap();
    Some(dir)
}

/// A workspace-wide answer from a pyright started during the command leads
/// its hints with that fact, since pyright reports no readiness: in process,
/// where every run starts it, and through a daemon for the first command
/// after a start but not the next one it serves warm. A server that does not
/// name itself pyright adds nothing. pyright's answers keep their
/// `unconfirmed` marker throughout.
#[cfg(unix)]
#[test]
fn an_answer_from_a_pyright_started_during_the_command_says_so() {
    if Command::new("python3").arg("--version").output().is_err() {
        eprintln!("skipped: the reference fixture requires python3");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("a.py"), "def target():\n    return 1\n").unwrap();
    std::fs::write(root.join("b.py"), "from a import target\ntarget()\n").unwrap();
    std::fs::create_dir(root.join(".symora")).unwrap();
    let server = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/lsp/reference_server.py");
    let configure = |modes: &[&str]| {
        let mut args = vec![
            serde_json::json!(server),
            serde_json::json!(root.join(".symora/log")),
        ];
        args.extend(modes.iter().map(|mode| serde_json::json!(mode)));
        let config = serde_json::json!({"lsp": {"servers": {"python": {
            "command": "python3", "args": args
        }}}});
        std::fs::write(
            root.join(".symora/config.toml"),
            toml::to_string(&config).unwrap(),
        )
        .unwrap();
    };
    let cold = |page: &serde_json::Value| {
        assert_eq!(page["count"], 2, "{page}");
        page["hints"]
            .as_array()
            .and_then(|hints| hints.first())
            .and_then(serde_json::Value::as_str)
            .is_some_and(|hint| hint.starts_with("Pyright was started during this command"))
    };
    let refs = ["refs", "a.py:1:5"];

    let unconfirmed = |page: &serde_json::Value| page["indexing"] == "unconfirmed";

    configure(&["pyright"]);
    let in_process = json_ok(root, &refs);
    assert!(
        cold(&in_process) && unconfirmed(&in_process),
        "{in_process}"
    );

    // A private copy of the binary under a home of its own, so no daemon
    // another run left behind answers.
    let home = tempfile::tempdir().unwrap();
    let exe = home.path().join("symora");
    assert!(
        Command::new("cp")
            .arg(common::SYMORA)
            .arg(&exe)
            .status()
            .unwrap()
            .success()
    );
    let through_daemon = |args: &[&str]| {
        let output = Command::new(&exe)
            .args(args)
            .args(["--format", "compact"])
            .current_dir(root)
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path())
            .env_remove("SYMORA_NO_DAEMON")
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        common::parse_response(&output.stdout).unwrap()
    };
    let first = through_daemon(&refs);
    let second = through_daemon(&refs);
    through_daemon(&["daemon", "stop"]);
    assert!(cold(&first) && unconfirmed(&first), "{first}");
    assert!(!cold(&second) && unconfirmed(&second), "{second}");

    configure(&["not-pyright"]);
    let other = json_ok(root, &refs);
    assert!(!cold(&other), "{other}");
}

/// `diff-impact` run in process, so the fake its configuration names is
/// the server that answers.
#[cfg(unix)]
fn diff_impact_in_process(repo: &std::path::Path, args: &[&str]) -> serde_json::Value {
    let out = symora()
        .arg("diff-impact")
        .args(args)
        .current_dir(repo)
        .env("SYMORA_NO_DAEMON", "1")
        .output()
        .expect("symora binary should exist");
    assert!(
        out.status.success(),
        "{args:?} failed: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    common::parse_response(&out.stdout).expect("JSON on stdout")
}

/// The summary counts the rows of each reference status, so a row no server
/// could count, here a Go file whose server is not installed, is one row
/// among the counted ones rather than the status of the whole diff.
#[cfg(unix)]
#[test]
fn the_summary_counts_the_rows_of_each_reference_status() {
    let Some(dir) = reference_served_repo(&[
        (
            "a.py",
            "def one():\n    return 1\n\n\ndef two():\n    return one()\n",
            "def one():\n    return 2\n\n\ndef two():\n    return one() + 1\n",
        ),
        (
            "b.go",
            "package b\n\nfunc Three() int { return 3 }\n",
            "package b\n\nfunc Three() int { return 4 }\n",
        ),
    ]) else {
        return;
    };
    let page = diff_impact_in_process(dir.path(), &[]);
    let rows: Vec<(&str, Option<&str>)> = page["changes"]["items"]
        .as_array()
        .expect("changes")
        .iter()
        .map(|row| (row["name"].as_str().unwrap(), row["refs_status"].as_str()))
        .collect();
    assert_eq!(
        rows,
        [
            ("one", None),
            ("two", None),
            ("Three", Some("server_not_installed"))
        ],
        "{page}"
    );
    assert_eq!(
        page["refs_status_counts"],
        serde_json::json!({"server_not_installed": 1}),
        "{page}"
    );
    assert_eq!(page["total_references"], 1, "{page}");
    assert!(page.get("refs_status").is_none(), "{page}");
}

/// A source the reference fixture serves: `target` is a function, `Shape` a
/// class, both changed; `b.py` imports both at module level, calls `target`
/// from `use`, passes it as a value from `keep`, and builds a `Shape` in
/// `make`.
#[cfg(unix)]
fn repo_with_changed_callables() -> Option<tempfile::TempDir> {
    let callers = "from a import target, Shape\n\n\ndef use():\n    return target()\n\n\n\
                   def make() -> Shape:\n    return Shape()\n\n\ndef keep():\n    \
                   register(target)\n";
    reference_served_repo(&[
        (
            "a.py",
            "def target():\n    return 1\n\n\nclass Shape:\n    size = 1\n",
            "def target():\n    return 2\n\n\nclass Shape(object):\n    size = 1\n",
        ),
        ("b.py", callers, callers),
    ])
}

/// The changed rows of a page by name: their callers status, and their
/// callers' names with each call site's line.
#[cfg(unix)]
fn callers_by_row(page: &serde_json::Value) -> Vec<(String, Option<String>, Vec<(String, u64)>)> {
    page["changes"]["items"]
        .as_array()
        .expect("changes")
        .iter()
        .map(|row| {
            let items = row["callers"]["items"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            (
                row["name"].as_str().unwrap().to_string(),
                row["callers_status"].as_str().map(str::to_string),
                items
                    .iter()
                    .map(|item| {
                        (
                            item["name"].as_str().unwrap().to_string(),
                            item["call_site"]["line"].as_u64().unwrap(),
                        )
                    })
                    .collect(),
            )
        })
        .collect()
}

/// `--callers` reads a changed function's callers off the references its
/// count was taken from, without asking the server's call hierarchy: every
/// callable holding one of them, once, at the first it holds. The
/// module-level import holds none, so it names no caller; a type's
/// references are uses rather than calls, so a class row names none and says
/// why.
#[cfg(unix)]
#[test]
fn callers_are_read_off_the_references_counted() {
    let Some(dir) = repo_with_changed_callables() else {
        return;
    };
    let repo = dir.path();
    let page = diff_impact_in_process(repo, &["--callers"]);
    assert_eq!(
        callers_by_row(&page),
        [
            (
                "target".to_string(),
                Some("references_derived".to_string()),
                vec![("use".to_string(), 5), ("keep".to_string(), 13)]
            ),
            (
                "Shape".to_string(),
                Some("not_callable".to_string()),
                vec![]
            ),
        ],
        "{page}"
    );
    assert_eq!(page["changes"]["items"][0]["callers"]["count"], 2, "{page}");
    assert!(
        page["changes"]["items"][0]["callers"]["hints"][0]
            .as_str()
            .is_some_and(|hint| hint.starts_with("1 of the 3 references")),
        "the import names no caller, and the row says so: {page}"
    );
    assert!(
        page["changes"]["items"][1].get("callers").is_none(),
        "{page}"
    );
    assert_eq!(
        page["callers_status_counts"],
        serde_json::json!({"not_callable": 1, "references_derived": 1}),
        "{page}"
    );
    let asked = std::fs::read_to_string(repo.join(".symora/log")).unwrap();
    assert!(
        !asked.contains("callHierarchy"),
        "no call hierarchy is asked: {asked}"
    );
}

/// `--path` confines which changes are analysed, not where their references
/// are looked for: a changed function's references and callers in a file the
/// path leaves out are counted and listed, and the changed file it leaves
/// out is no row and is not read.
#[cfg(unix)]
#[test]
fn a_path_confines_the_changes_not_where_their_references_are_found() {
    let Some(dir) = reference_served_repo(&[
        (
            "a.py",
            "def one():\n    return 1\n",
            "def one():\n    return 2\n",
        ),
        (
            "b.py",
            "from a import one\n\n\ndef use():\n    return one()\n",
            "from a import one\n\n\ndef use():\n    return one()\n",
        ),
        (
            "c.py",
            "def three():\n    return 3\n",
            "def three():\n    return 4\n",
        ),
    ]) else {
        return;
    };
    let repo = dir.path();
    let page = diff_impact_in_process(repo, &["--path", "a.py", "--callers"]);
    assert_eq!(page["changed_files_count"], 1, "{page}");
    assert_eq!(page["excluded_files_count"], 1, "{page}");
    assert_eq!(
        callers_by_row(&page),
        [(
            "one".to_string(),
            Some("references_derived".to_string()),
            vec![("use".to_string(), 5)]
        )],
        "{page}"
    );
    assert_eq!(
        page["changes"]["items"][0]["refs"], 2,
        "the import and the call in b.py: {page}"
    );
    let asked = std::fs::read_to_string(repo.join(".symora/log")).unwrap();
    assert!(
        !asked.lines().any(|line| line.ends_with(" c.py")),
        "the file the path leaves out is not read: {asked}"
    );
}

/// A row whose references the budget ran out before is marked `timed_out`,
/// and the hint gives both ways to take it: a larger budget, or less of the
/// diff at a time, which the rows name as one run over their files.
#[cfg(unix)]
#[test]
fn a_diff_the_budget_cut_short_names_the_budget_and_the_path() {
    let Some(dir) = reference_served_repo(&[(
        "a.py",
        "def one():\n    return 1\n",
        "def one():\n    return 2\n",
    )]) else {
        return;
    };
    let repo = dir.path();
    let server = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/lsp/reference_server.py");
    let config = serde_json::json!({"lsp": {"timeout_secs": 2, "servers": {"python": {
        "command": "python3",
        "args": [server, repo.join(".symora/log"), "unanswered-references"],
    }}}});
    std::fs::write(
        repo.join(".symora/config.toml"),
        toml::to_string(&config).unwrap(),
    )
    .unwrap();
    let page = diff_impact_in_process(repo, &[]);
    assert_eq!(
        page["changes"]["items"][0]["refs_status"], "timed_out",
        "{page}"
    );
    assert!(
        page["hints"]
            .as_array()
            .is_some_and(|hints| hints.iter().any(|h| h
                .as_str()
                .is_some_and(|h| h.contains("lsp.timeout_secs = 2") && h.contains("--path")))),
        "{page}"
    );
    assert_eq!(
        page["changes"]["next_commands"],
        serde_json::json!(["symora diff-impact --path='a.py' -- 'HEAD'"]),
        "the run that takes the row: {page}"
    );
}

/// A row a query failed for says so, in a hint naming the failure and the
/// rows it left: a count `symbols --refs` and `diff-impact` lack, and on
/// `diff-impact --call-hierarchy` the callers of a row whose count was taken.
#[cfg(unix)]
#[test]
fn a_row_a_query_failed_for_names_the_failure() {
    let calls = "\n\ndef two():\n    return one()\n";
    let Some(dir) = reference_served_repo(&[(
        "a.py",
        &format!("def one():\n    return 1\n{calls}"),
        &format!("def one():\n    return 2\n{calls}"),
    )]) else {
        return;
    };
    let repo = dir.path();
    let server = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/lsp/reference_server.py");
    let configure = |mode: &str| {
        let config = serde_json::json!({"lsp": {"servers": {"python": {
            "command": "python3",
            "args": [server, repo.join(".symora/log"), mode],
        }}}});
        std::fs::write(
            repo.join(".symora/config.toml"),
            toml::to_string(&config).unwrap(),
        )
        .unwrap();
    };
    let names = |hints: &serde_json::Value, expected: &str| {
        hints
            .as_array()
            .is_some_and(|hints| hints.iter().any(|hint| hint == expected))
    };

    configure("failed-references");
    let listing = json_ok(repo, &["symbols", "a.py", "--refs"]);
    assert_eq!(
        listing["items"][0]["refs_status"], "unavailable",
        "{listing}"
    );
    assert!(
        names(
            &listing["hints"],
            "No references were counted for one (a.py:1), two (a.py:5): Server error \
             [-32603]: textDocument/references failed."
        ),
        "{listing}"
    );
    let page = diff_impact_in_process(repo, &[]);
    assert_eq!(
        page["changes"]["items"][0]["refs_status"], "unavailable",
        "{page}"
    );
    assert!(
        names(
            &page["hints"],
            "No references were counted for one (a.py:1): Server error [-32603]: \
             textDocument/references failed."
        ),
        "{page}"
    );

    configure("failed-incoming-calls");
    let page = diff_impact_in_process(repo, &["--call-hierarchy"]);
    let row = &page["changes"]["items"][0];
    assert_eq!(row["refs"], 1, "{page}");
    assert_eq!(row["callers_status"], "unavailable", "{page}");
    assert!(
        names(
            &page["hints"],
            "No callers were listed for one (a.py:1): Server error [-32603]: \
             callHierarchy/incomingCalls failed."
        ),
        "{page}"
    );
}

/// The rows are the shared list, so a response past `output.max_response_chars`
/// is cut to fit like any other: a row's callers, the detail one `callers`
/// query lists again, before the rows, which take their counts with them. The
/// size hint names that query at a row's position, which, run, lists every
/// caller.
#[cfg(unix)]
#[test]
fn a_response_past_its_size_target_cuts_callers_before_rows() {
    let changed = |value: u32| {
        (0..6)
            .map(|n| format!("def changed_{n}():\n    return {value}\n\n\n"))
            .collect::<String>()
    };
    let calls = (0..6)
        .map(|n| format!("changed_{n}()"))
        .collect::<Vec<_>>()
        .join(" + ");
    let callers = (0..6)
        .map(|k| format!("def caller_{k}():\n    return {calls}\n\n\n"))
        .collect::<String>();
    let imports = format!(
        "from a import {}\n\n\n{callers}",
        (0..6)
            .map(|n| format!("changed_{n}"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let Some(dir) = reference_served_repo(&[
        ("a.py", &changed(1), &changed(2)),
        ("b.py", &imports, &imports),
    ]) else {
        return;
    };
    let repo = dir.path();
    let config = std::fs::read_to_string(repo.join(".symora/config.toml")).unwrap();
    let analyse = |ceiling: usize, args: &[&str]| {
        std::fs::write(
            repo.join(".symora/config.toml"),
            format!("{config}\n[output]\nmax_response_chars = {ceiling}\n"),
        )
        .unwrap();
        let page = diff_impact_in_process(repo, args);
        let chars = serde_json::to_string(&page).unwrap().chars().count();
        (page, chars)
    };
    // The hint names the ceiling and the way a diff is asked for in parts.
    let sized = |page: &serde_json::Value| {
        page["changes"]["hints"].as_array().is_some_and(|hints| {
            hints.iter().any(|hint| {
                let hint = hint.as_str().unwrap();
                hint.contains("max_response_chars") && hint.contains("narrow the diff with --path")
            })
        })
    };
    let (whole, whole_chars) = analyse(0, &["--callers"]);
    let (_, rows_chars) = analyse(0, &[]);
    assert!(
        whole["changes"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["callers"]["showing"] == 6),
        "{whole}"
    );

    let ceiling = (whole_chars + rows_chars) / 2;
    let (page, chars) = analyse(ceiling, &["--callers"]);
    assert!(chars <= ceiling, "{chars} > {ceiling}: {page}");
    assert_eq!(page["changes"]["count"], 6, "{page}");
    assert_eq!(page["changes"]["showing"], 6, "every row stays: {page}");
    let rows = page["changes"]["items"].as_array().unwrap();
    assert!(
        rows.iter()
            .all(|row| row["refs"] == 7 && row["callers"]["count"] == 6),
        "six calls and the import each: {page}"
    );
    assert!(
        rows.iter().any(|row| row["callers"]["truncated"] == true),
        "{page}"
    );
    assert!(sized(&page), "{page}");
    assert!(
        page["changes"]["hints"]
            .as_array()
            .unwrap()
            .iter()
            .any(|hint| hint
                .as_str()
                .unwrap()
                .ends_with("symora callers --from-references -- <location>")),
        "{page}"
    );
    assert!(!page.to_string().contains("next_commands"), "{page}");
    let cut = rows
        .iter()
        .find(|row| row["callers"]["truncated"] == true)
        .unwrap();
    let at = format!(
        "{}:{}:{}",
        cut["file"].as_str().unwrap(),
        cut["line"],
        cut["column"]
    );
    let listed = json_ok(repo, &["callers", "--from-references", "--", &at]);
    assert_eq!(listed["count"], 6, "{listed}");
    assert_eq!(listed["items"].as_array().unwrap().len(), 6, "{listed}");

    let ceiling = rows_chars / 2;
    let (page, chars) = analyse(ceiling, &[]);
    assert!(chars <= ceiling, "{chars} > {ceiling}: {page}");
    assert_eq!(page["changes"]["count"], 6, "{page}");
    assert_eq!(page["changes"]["truncated"], true, "{page}");
    assert!(page["changes"]["showing"].as_u64().unwrap() < 6, "{page}");
    assert_eq!(page["total_references"], 42, "totals stay whole: {page}");
    assert!(sized(&page), "{page}");
}

/// A declaration's nested symbols are the shared list too, so a `symbols`
/// response past `output.max_response_chars` cuts a large class's members,
/// keeping their count, before it drops the declarations after the class.
/// A list the fitter cuts no longer carries the `--limit` remedy, which
/// raising the limit would not make true, but the fitter's hint.
#[cfg(unix)]
#[test]
fn a_symbols_response_past_its_size_target_cuts_members_before_declarations() {
    let methods: String = (0..60)
        .map(|n| format!("    def method_{n:02}(self):\n        return {n}\n\n"))
        .collect();
    let functions = |prefix: &str, count: usize| {
        (0..count)
            .map(|n| format!("def {prefix}_{n:02}():\n    return {n}\n\n\n"))
            .collect::<String>()
    };
    let source = format!(
        "{}class Big:\n{methods}\n{}",
        functions("before", 5),
        functions("after", 30)
    );
    let Some(dir) = reference_served_repo(&[("big.py", &source, &source)]) else {
        return;
    };
    let repo = dir.path();
    let config = std::fs::read_to_string(repo.join(".symora/config.toml")).unwrap();
    let list = |ceiling: usize, args: &[&str]| {
        std::fs::write(
            repo.join(".symora/config.toml"),
            format!("{config}\n[output]\nmax_response_chars = {ceiling}\n"),
        )
        .unwrap();
        let page = json_ok(repo, &[&["symbols", "big.py"][..], args].concat());
        let chars = serde_json::to_string(&page).unwrap().chars().count();
        (page, chars)
    };
    let hints = |page: &serde_json::Value| -> Vec<String> {
        page["hints"]
            .as_array()
            .map(|hints| {
                hints
                    .iter()
                    .map(|hint| hint.as_str().unwrap().to_string())
                    .collect()
            })
            .unwrap_or_default()
    };
    let (whole, whole_chars) = list(0, &["--depth", "1"]);
    let (_, top_chars) = list(0, &["--depth", "0"]);
    assert_eq!(whole["count"], 36, "{whole}");
    assert_eq!(whole["items"][5]["children"]["showing"], 60, "{whole}");

    let ceiling = (whole_chars + top_chars) / 2;
    let (page, chars) = list(ceiling, &["--depth", "1"]);
    assert!(chars <= ceiling, "{chars} > {ceiling}: {page}");
    assert_eq!(page["showing"], 36, "every declaration stays: {page}");
    let members = &page["items"][5]["children"];
    assert_eq!(page["items"][5]["name"], "Big", "{page}");
    assert_eq!(members["count"], 60, "{page}");
    assert_eq!(members["truncated"], true, "{page}");
    assert!(members["showing"].as_u64().unwrap() < 60, "{page}");
    assert!(
        hints(&page)
            .iter()
            .any(|hint| hint.contains("max_response_chars")),
        "{page}"
    );

    let (page, chars) = list(top_chars / 2, &["--depth", "1", "--limit", "20"]);
    assert!(chars <= top_chars / 2, "{page}");
    assert_eq!(page["count"], 36, "{page}");
    assert!(page["showing"].as_u64().unwrap() < 20, "{page}");
    let said = hints(&page);
    assert!(
        said.iter().any(|hint| hint.contains("max_response_chars")),
        "{page}"
    );
    assert!(
        !said.iter().any(|hint| hint.contains("pass --limit")),
        "raising --limit lists no more of what the fitter cut: {page}"
    );
}

/// `--call-hierarchy` asks the server's call hierarchy for every changed
/// symbol instead, the class's included: this fake, as pyright does, names
/// the calls alone, so the function passed as a value from `keep` is no
/// caller here, and the class's construction in `make` is one.
#[cfg(unix)]
#[test]
fn call_hierarchy_asks_the_server_for_every_changed_symbol() {
    let Some(dir) = repo_with_changed_callables() else {
        return;
    };
    let repo = dir.path();
    let page = diff_impact_in_process(repo, &["--call-hierarchy"]);
    assert_eq!(
        callers_by_row(&page),
        [
            ("target".to_string(), None, vec![("use".to_string(), 5)]),
            ("Shape".to_string(), None, vec![("make".to_string(), 9)]),
        ],
        "{page}"
    );
    assert!(page.get("callers_status_counts").is_none(), "{page}");
    let asked = std::fs::read_to_string(repo.join(".symora/log")).unwrap();
    assert_eq!(
        asked
            .lines()
            .filter(|line| line.starts_with("callHierarchy/incomingCalls"))
            .count(),
        2,
        "{asked}"
    );
}

/// `context --tests` names each test that references the target once, the
/// innermost callable holding it, at its own declaration with the first
/// reference it holds as its `call_site`, as a caller is given; a
/// test-file reference outside every callable, an import, names none.
#[cfg(unix)]
#[test]
fn context_names_each_test_holding_a_reference_once() {
    let tests = "from shapes import target\n\n\nclass TestShapes:\n    def test_twice(self):\n        \
                 assert target() == target()\n\n\ndef test_once():\n    assert target()\n";
    let Some(dir) = reference_served_repo(&[
        (
            "shapes.py",
            "def target() -> int:\n    return 1\n",
            "def target() -> int:\n    return 1\n",
        ),
        ("test_shapes.py", tests, tests),
    ]) else {
        return;
    };
    let out = symora()
        .args(["context", "shapes.py:1", "--tests"])
        .current_dir(dir.path())
        .env("SYMORA_NO_DAEMON", "1")
        .output()
        .expect("symora binary should exist");
    let page: serde_json::Value = common::parse_response(&out.stdout).unwrap();
    let named: Vec<(&str, u64, u64, u64, u64)> = page["tests"]["items"]
        .as_array()
        .unwrap_or_else(|| panic!("{page}"))
        .iter()
        .map(|test| {
            assert_eq!(test["file"], "test_shapes.py", "{page}");
            assert!(test["call_site"].get("file").is_none(), "{page}");
            let at = |position: &serde_json::Value| {
                (
                    position["line"].as_u64().unwrap(),
                    position["column"].as_u64().unwrap(),
                )
            };
            let ((line, column), (call_line, call_column)) = (at(test), at(&test["call_site"]));
            (
                test["name"].as_str().unwrap(),
                line,
                column,
                call_line,
                call_column,
            )
        })
        .collect();
    assert_eq!(
        named,
        [("test_twice", 5, 9, 6, 16), ("test_once", 9, 5, 10, 12)],
        "{page}"
    );
    assert_eq!(page["tests"]["count"], 2, "{page}");
}

/// Without call hierarchy, `callers` reads a function's callers off its
/// references, and a class's not at all: what references a type annotates,
/// imports or passes it, and none of those is a call, so the class reads
/// `not_callable` with no list rather than its annotating functions.
#[cfg(unix)]
#[test]
fn callers_without_call_hierarchy_name_none_for_a_type() {
    let uses = "from shapes import Shape, target\n\n\ndef use() -> int:\n    return target()\n\n\n\
                def annotate(shape: Shape) -> None:\n    return None\n";
    let Some(dir) = reference_served_repo(&[
        (
            "shapes.py",
            "class Shape:\n    size = 1\n\n\ndef target() -> int:\n    return 1\n",
            "class Shape:\n    size = 1\n\n\ndef target() -> int:\n    return 1\n",
        ),
        ("use.py", uses, uses),
    ]) else {
        return;
    };
    let repo = dir.path();
    let server = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/lsp/reference_server.py");
    let config = serde_json::json!({"lsp": {"servers": {"python": {
        "command": "python3",
        "args": [server, repo.join(".symora/log"), "no-call-hierarchy"],
    }}}});
    std::fs::write(
        repo.join(".symora/config.toml"),
        toml::to_string(&config).unwrap(),
    )
    .unwrap();
    let callers_at = |at: &str| {
        let out = symora()
            .args(["callers", at])
            .current_dir(repo)
            .env("SYMORA_NO_DAEMON", "1")
            .output()
            .expect("symora binary should exist");
        common::parse_response(&out.stdout).unwrap()
    };

    let function = callers_at("shapes.py:5");
    assert_eq!(
        function["callers_status"], "references_derived",
        "{function}"
    );
    assert_eq!(function["items"][0]["name"], "use", "{function}");
    assert_eq!(function["count"], 1, "{function}");
    assert!(
        function["hints"]
            .as_array()
            .is_some_and(|hints| hints.iter().any(|hint| hint
                .as_str()
                .is_some_and(|hint| hint.starts_with("1 of the 2 references")))),
        "the import names no caller, and the answer says so: {function}"
    );
    // The target the line resolved to is echoed, as `refs` echoes it.
    assert_eq!(function["target"]["name"], "target", "{function}");
    assert_eq!(function["target"]["line"], 5, "{function}");
    assert_eq!(function["target"]["column"], 5, "{function}");

    let class = callers_at("shapes.py:1");
    assert_eq!(class["target"]["name"], "Shape", "{class}");
    assert_eq!(class["callers_status"], "not_callable", "{class}");
    assert_eq!(class["count"], 0, "{class}");
    assert!(
        class["hints"][0]
            .as_str()
            .is_some_and(|hint| hint.contains("`Shape` (class) is no function")),
        "{class}"
    );
}

/// `edit delete` lists the references it leaves dangling as the file stands
/// once it answers. A preview leaves the file as it was, so a capped list's
/// rest is the references at the declaration; an applied delete moves the
/// file's references below it up by the lines it removed and leaves nothing
/// at the declaration's position to ask about, so the rest is named by a
/// search for the name, which still finds them.
#[cfg(unix)]
#[test]
fn a_deletes_dangling_references_stand_where_the_delete_leaves_them() {
    let source = "def helper():\n    return 1\n\n\ndef user():\n    return helper()\n";
    let uses: String = (0..55).map(|i| format!("x{i} = helper()\n")).collect();
    let Some(dir) = reference_served_repo(&[("a.py", source, source), ("b.py", &uses, &uses)])
    else {
        return;
    };
    let delete = |extra: &[&str]| {
        json_ok(
            dir.path(),
            &[&["--format", "compact", "edit", "delete", "a.py:1"], extra].concat(),
        )
    };

    let preview = delete(&["--dry-run"]);
    let listed = &preview["dangling_references"];
    assert_eq!(listed["count"], 56, "{preview}");
    assert_eq!(listed["items"][0]["file"], "a.py", "{preview}");
    assert_eq!(listed["items"][0]["line"], 6, "{preview}");
    assert_eq!(
        listed["next_commands"],
        serde_json::json!(["symora refs -- 'a.py:1:5'"]),
        "{preview}"
    );

    let applied = delete(&[]);
    let listed = &applied["dangling_references"];
    assert_eq!(listed["count"], 56, "{applied}");
    assert_eq!(listed["items"][0]["file"], "a.py", "{applied}");
    let line = listed["items"][0]["line"].as_u64().unwrap() as usize;
    let left = std::fs::read_to_string(dir.path().join("a.py")).unwrap();
    assert_eq!(
        left.lines().nth(line - 1),
        Some("    return helper()"),
        "the reference stands where the file now holds it: {applied}"
    );
    assert_eq!(listed["items"][1]["file"], "b.py", "{applied}");
    assert_eq!(
        listed["items"][1]["line"], 1,
        "another file does not move: {applied}"
    );
    let search = "rg -nwF -- 'helper'";
    assert_eq!(
        listed["next_commands"],
        serde_json::json!([search]),
        "{applied}"
    );
    assert!(
        listed["hints"]
            .as_array()
            .unwrap()
            .iter()
            .any(|hint| hint.as_str().unwrap().ends_with(search)),
        "{applied}"
    );
}

/// A call chain runs between functions, methods and constructors, so finding
/// none to a class or a variable, or from one, is no verdict on reaching it:
/// the endpoint reads `not_callable` and the verdict stays the non-absolute
/// one, while a function no chain reaches still reads `no_static_path`. This
/// fake names no outgoing calls, so no chain is found from anywhere.
#[cfg(unix)]
#[test]
fn a_call_path_to_or_from_what_is_never_called_is_no_verdict() {
    let source = "class Shape:\n    pass\n\n\nLIMIT = 3\n\n\ndef helper():\n    return LIMIT\n\n\n\
                  def run():\n    return helper()\n";
    let Some(dir) = reference_served_repo(&[("a.py", source, source)]) else {
        return;
    };
    let path = |args: &[&str]| {
        json_ok(
            dir.path(),
            &[&["--format", "compact", "callees"], args].concat(),
        )
    };

    for target in ["a.py:1", "a.py:5"] {
        let answer = path(&["a.py:12", "--to", target]);
        assert_eq!(
            answer["reachability"], "not_reached_within_bound",
            "{answer}"
        );
        assert_eq!(answer["target_status"], "not_callable", "{answer}");
        assert!(
            answer.get("dynamic_dispatch_possible").is_none(),
            "{answer}"
        );
        let column = answer["target"]["column"].as_u64().unwrap();
        assert!(
            answer["hints"].as_array().unwrap().iter().any(|hint| hint
                .as_str()
                .unwrap()
                .ends_with(&format!("symora refs -- '{target}:{column}'"))),
            "{answer}"
        );
    }

    let from_a_class = path(&["a.py:1", "--to", "a.py:8"]);
    assert_eq!(
        from_a_class["reachability"], "not_reached_within_bound",
        "{from_a_class}"
    );
    assert_eq!(
        from_a_class["anchor_status"], "not_callable",
        "{from_a_class}"
    );

    let function = path(&["a.py:12", "--to", "a.py:8"]);
    assert_eq!(function["reachability"], "no_static_path", "{function}");
    assert!(function.get("target_status").is_none(), "{function}");
}

/// A request the server answers with JSON-RPC MethodNotFound is a feature it
/// lacks, and the answer names that feature and what to run instead,
/// whichever command asked — not a pointer to `doctor`, which lists no
/// server's features.
#[cfg(unix)]
#[test]
fn a_request_the_server_does_not_implement_names_an_alternative() {
    let source = "def helper():\n    return 1\n\n\ndef run():\n    return helper()\n";
    let Some(dir) = reference_served_repo(&[("a.py", source, source)]) else {
        return;
    };
    let repo = dir.path();
    let server = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/lsp/reference_server.py");
    let config = serde_json::json!({"lsp": {"servers": {"python": {
        "command": "python3",
        "args": [server, repo.join(".symora/log"), "method-not-found"],
    }}}});
    std::fs::write(
        repo.join(".symora/config.toml"),
        toml::to_string(&config).unwrap(),
    )
    .unwrap();

    for (args, feature) in [
        (&["def", "a.py:6:12"][..], "go to definition"),
        (&["typedef", "a.py:6:12"], "go to type definition"),
        (&["hover", "a.py:6:12"], "hover"),
        (&["rename", "a.py:1:5", "renamed", "--dry-run"], "rename"),
        (&["callees", "a.py:5"], "outgoing calls"),
    ] {
        let out = run_in(repo, args);
        assert!(!out.status.success(), "{args:?} succeeded");
        let json = common::parse_response(&out.stdout).expect("JSON on stdout");
        let error = &json["error"];
        assert_eq!(error["code"], "unsupported", "{args:?}: {json}");
        assert!(
            error["message"]
                .as_str()
                .is_some_and(|message| message.contains(&format!("does not support '{feature}'"))),
            "{args:?}: {json}"
        );
        let hint = error["hint"].as_str().unwrap_or_default();
        assert!(
            (hint.contains("symora ") || hint.contains("rg -nwF ")) && !hint.contains("doctor"),
            "{args:?}: {json}"
        );
        assert!(
            !error["message"].as_str().unwrap().contains(hint),
            "the remedy is stated once, in the hint: {json}"
        );
    }
}

/// What a server logs once told to stop is its own teardown, which no answer
/// depends on: an error it logs then stays off stderr, where it would read as
/// the command's own failure, and shows under `-v`.
#[cfg(unix)]
#[test]
fn an_error_a_server_logs_while_stopping_shows_only_under_verbose() {
    let source = "def helper():\n    return 1\n\n\ndef run():\n    return helper()\n";
    let Some(dir) = reference_served_repo(&[("a.py", source, source)]) else {
        return;
    };
    let repo = dir.path();
    let server = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/lsp/reference_server.py");
    let config = serde_json::json!({"lsp": {"servers": {"python": {
        "command": "python3",
        "args": [server, repo.join(".symora/log"), "error-on-shutdown"],
    }}}});
    std::fs::write(
        repo.join(".symora/config.toml"),
        toml::to_string(&config).unwrap(),
    )
    .unwrap();

    let stderr_of = |flags: &[&str]| {
        let out = symora()
            .env_remove("RUST_LOG")
            .args(flags)
            .args(["refs", "a.py:1:5"])
            .current_dir(repo)
            .output()
            .expect("symora binary should exist");
        let json = common::parse_response(&out.stdout).expect("JSON on stdout");
        assert!(out.status.success(), "{json}");
        assert_eq!(json["count"], 1, "{json}");
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let quiet = stderr_of(&[]);
    assert!(!quiet.contains("teardown failed"), "{quiet}");
    let verbose = stderr_of(&["-v"]);
    assert!(verbose.contains("teardown failed"), "{verbose}");
}

/// Python runs `__init__` where its class is called, and its server reports
/// those calls as references to the class alone, as this fake does: the
/// constructor's own references and incoming calls are none. Its callers are
/// the callables holding the class's references that the syntax tree reads
/// as called — `make` and `total`, not the import or the annotation — marked
/// as derived, and every surface says they are a lower bound: `callers`,
/// both diff-impact modes, and `refs`, whose count stays the references to
/// `__init__` itself.
#[cfg(unix)]
#[test]
fn a_python_constructors_callers_are_its_classs_calls() {
    // `describe` names `Circle` in an annotation and in a string, as this
    // fake reports any word: neither is a call the syntax tree holds.
    let uses = "from shapes import Circle\n\n\ndef make() -> Circle:\n    return Circle(2.0)\n\n\n\
                def total() -> float:\n    return Circle(1.0).area() + make().area()\n\n\n\
                def describe(shape: Circle) -> str:\n    return \"a Circle(radius)\"\n";
    let shapes = |signature: &str| {
        format!(
            "class Circle:\n    def __init__(self, {signature}) -> None:\n        \
             self.radius = radius\n\n    def area(self) -> float:\n        return self.radius\n"
        )
    };
    let Some(dir) = reference_served_repo(&[
        (
            "shapes.py",
            &shapes("radius: float"),
            &shapes("radius: float, name: str = \"\""),
        ),
        ("use.py", uses, uses),
    ]) else {
        return;
    };
    let repo = dir.path();
    let lower_bound = |hints: &serde_json::Value| {
        hints.as_array().is_some_and(|hints| {
            hints.iter().any(|hint| {
                hint.as_str().is_some_and(|hint| {
                    hint.contains("`__init__` runs where `Circle` is called")
                        && hint.contains("lower bound")
                })
            })
        })
    };
    for mode in ["--callers", "--call-hierarchy"] {
        let page = diff_impact_in_process(repo, &[mode]);
        let row = page["changes"]["items"]
            .as_array()
            .expect("changes")
            .iter()
            .find(|row| row["name"] == "__init__")
            .unwrap_or_else(|| panic!("{mode}: {page}"));
        assert_eq!(row["refs"], 0, "{mode}: {page}");
        assert_eq!(
            row["callers_status"], "references_derived",
            "{mode}: {page}"
        );
        let callers: Vec<(&str, u64)> = row["callers"]["items"]
            .as_array()
            .expect("callers")
            .iter()
            .map(|caller| {
                (
                    caller["name"].as_str().unwrap(),
                    caller["call_site"]["line"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(callers, [("make", 5), ("total", 9)], "{mode}: {page}");
        assert!(lower_bound(&page["hints"]), "{mode}: {page}");
    }

    let out = symora()
        .args(["callers", "shapes.py:2"])
        .current_dir(repo)
        .env("SYMORA_NO_DAEMON", "1")
        .output()
        .expect("symora binary should exist");
    let callers: serde_json::Value = common::parse_response(&out.stdout).unwrap();
    assert_eq!(callers["count"], 2, "{callers}");
    assert_eq!(callers["callers_status"], "references_derived", "{callers}");
    assert!(lower_bound(&callers["hints"]), "{callers}");

    let out = symora()
        .args(["refs", "shapes.py:2"])
        .current_dir(repo)
        .env("SYMORA_NO_DAEMON", "1")
        .output()
        .expect("symora binary should exist");
    let refs: serde_json::Value = common::parse_response(&out.stdout).unwrap();
    assert_eq!(refs["count"], 0, "{refs}");
    assert!(lower_bound(&refs["hints"]), "{refs}");
}

/// Asked to, `callers` reads its callers off the references, as diff-impact
/// reads its rows' callers, where the server's call hierarchy would answer:
/// every callable holding one, a use as a value too, marked derived. This
/// fake's call hierarchy names only calls, so the two answers differ.
#[cfg(unix)]
#[test]
fn callers_read_off_references_on_request_name_every_callable_holding_one() {
    let uses = "from lib import area\n\n\ndef total():\n    return area(1.0)\n\n\n\
                def register(table):\n    table.append(area)\n";
    let lib = "def area(r):\n    return r\n";
    let Some(dir) = reference_served_repo(&[("lib.py", lib, lib), ("use.py", uses, uses)]) else {
        return;
    };
    let callers = |args: &[&str]| {
        let page = json_ok(dir.path(), args);
        let names: Vec<String> = page["items"]
            .as_array()
            .unwrap_or_else(|| panic!("{page}"))
            .iter()
            .map(|caller| caller["name"].as_str().unwrap().to_string())
            .collect();
        (page, names)
    };

    let (hierarchy, names) = callers(&["callers", "lib.py:1"]);
    assert_eq!(names, ["total"], "{hierarchy}");
    assert!(hierarchy.get("callers_status").is_none(), "{hierarchy}");

    let (derived, mut names) = callers(&["callers", "--from-references", "lib.py:1"]);
    names.sort();
    assert_eq!(names, ["register", "total"], "{derived}");
    assert_eq!(derived["callers_status"], "references_derived", "{derived}");
}

/// A diff's changed symbols are read through the same reader every other
/// surface uses, so a language with no server still reports WHAT changed.
/// Reference counts stay absent and say so — a count no server can supply is
/// never fabricated, and a file the grammar can read is never called
/// unmeasured.
#[test]
fn a_diff_in_a_serverless_language_still_names_what_changed() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    std::fs::write(
        repo.join("main.tf"),
        "variable \"project_id\" {\n  type = string\n}\n",
    )
    .unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "init"]);
    std::fs::write(
        repo.join("main.tf"),
        "variable \"project_id\" {\n  type    = string\n  default = \"demo\"\n}\n\noutput \"bucket_url\" {\n  value = 1\n}\n",
    )
    .unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "change"]);
    std::fs::create_dir(repo.join(".symora")).unwrap();
    std::fs::write(
        repo.join(".symora/config.toml"),
        "[lsp.servers.terraform]\ncommand = \"/nonexistent/terraform-ls\"\n",
    )
    .unwrap();

    let page = json_ok(repo, &["diff-impact", "HEAD~1"]);
    let names: Vec<&str> = page["changes"]["items"]
        .as_array()
        .expect("changes")
        .iter()
        .filter_map(|c| c["name"].as_str())
        .collect();
    assert!(
        names.contains(&"project_id"),
        "the grammar reads this file, so the diff names what it changed: {page}"
    );
    assert!(
        page["unmeasured_files"].is_null(),
        "a file the grammar read is not unmeasured: {page}"
    );
    for change in page["changes"]["items"].as_array().expect("changes") {
        assert!(
            change["refs"].is_null(),
            "no server can count references here, so none are claimed: {page}"
        );
    }
}

/// A repository whose second commit deletes `gone` from `pkg/m.py` and edits
/// `top.py` beside `pkg`.
#[cfg(unix)]
fn repo_with_a_deleted_function() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    std::fs::create_dir(repo.join("pkg")).unwrap();
    std::fs::write(
        repo.join("pkg/m.py"),
        "def keep():\n    return 1\n\ndef gone():\n    return 2\n",
    )
    .unwrap();
    std::fs::write(repo.join("top.py"), "x = 1\n").unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);
    std::fs::write(repo.join("pkg/m.py"), "def keep():\n    return 1\n").unwrap();
    std::fs::write(repo.join("top.py"), "x = 2\n").unwrap();
    git(repo, &["commit", "-qam", "two"]);
    dir
}

/// A repository with no commit is measured against the empty tree. A file
/// git does not track is in no diff; measuring the working tree, which holds
/// it, says so.
#[cfg(unix)]
#[test]
fn a_repository_with_no_commit_is_measured_against_the_empty_tree() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    std::fs::write(repo.join("m.py"), "def added():\n    return 1\n").unwrap();
    git(repo, &["add", "m.py"]);
    std::fs::write(repo.join("draft.py"), "def draft():\n    return 2\n").unwrap();

    for (args, untracked) in [
        (&["--deterministic", "diff-impact"][..], true),
        (&["--deterministic", "diff-impact", "--staged"], false),
    ] {
        let page = json_ok(repo, args);
        assert_eq!(
            page["changes"]["items"][0]["name"], "added",
            "{args:?}: {page}"
        );
        assert_eq!(
            page["changes"]["items"][0]["change_type"], "added",
            "{args:?}: {page}"
        );
        if untracked {
            assert_eq!(
                page["hints"],
                serde_json::json!(["Untracked files are not in this diff: draft.py. \
                     `git add --intent-to-add -- <file>` puts one in it as a new file."]),
                "{page}"
            );
        } else {
            assert!(page["hints"].is_null(), "{args:?}: {page}");
        }
    }

    let out = run_in(repo, &["--deterministic", "diff-impact", "main"]);
    let json: serde_json::Value = common::parse_response(&out.stdout).unwrap();
    assert_eq!(json["error"]["code"], "invalid_argument", "{json}");
}

/// diff-impact reads the patch git prints, which a user's diff configuration
/// can reshape. None of it may change what is measured.
#[cfg(unix)]
#[test]
fn a_users_diff_configuration_does_not_change_what_is_measured() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    std::fs::write(
        repo.join("m.py"),
        "def a():\n    return 1\n\n\ndef b():\n    return 2\n\n\ndef c():\n    return 3\n",
    )
    .unwrap();
    git(repo, &["add", "m.py"]);
    git(repo, &["commit", "-qm", "one"]);
    std::fs::write(
        repo.join("m.py"),
        "def a():\n    return 10\n\n\ndef b():\n    return 2\n\n\ndef c():\n    return 30\n",
    )
    .unwrap();
    let shift = dir.path().join(".git/shift.sh");
    std::fs::write(&shift, "#!/bin/sh\necho header\ncat \"$1\"\n").unwrap();
    std::fs::set_permissions(&shift, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(repo.join(".git/info/attributes"), "*.py diff=shift\n").unwrap();
    let shift = shift.to_str().unwrap();

    for (key, value) in [
        ("diff.external", "true"),
        ("diff.shift.textconv", shift),
        ("diff.mnemonicPrefix", "true"),
        ("diff.noprefix", "true"),
        ("diff.srcPrefix", "x/"),
        ("diff.dstPrefix", "y/"),
        ("diff.interHunkContext", "10"),
    ] {
        git(repo, &["config", key, value]);
        let page = json_ok(repo, &["--deterministic", "diff-impact"]);
        git(repo, &["config", "--unset", key]);

        let mut changed: Vec<&str> = page["changes"]["items"]
            .as_array()
            .expect("changes")
            .iter()
            .filter_map(|change| change["name"].as_str())
            .collect();
        changed.sort_unstable();
        assert_eq!(changed, ["a", "c"], "{key}={value}: {page}");
    }

    let out = symora()
        .args(["--deterministic", "diff-impact"])
        .env("GIT_DIFF_OPTS", "-u5")
        .current_dir(repo)
        .output()
        .expect("symora binary should exist");
    let page: serde_json::Value = common::parse_response(&out.stdout).expect("JSON on stdout");
    let mut changed: Vec<&str> = page["changes"]["items"]
        .as_array()
        .expect("changes")
        .iter()
        .filter_map(|change| change["name"].as_str())
        .collect();
    changed.sort_unstable();
    assert_eq!(changed, ["a", "c"], "GIT_DIFF_OPTS=-u5: {page}");
}

/// Which lines git pairs as changed decides which declarations a change is
/// read as touching, and a user's `diff.algorithm` would otherwise decide
/// it. Git's default myers pairs the function added
/// here with the lines of the untouched `f2` and of the class removed after
/// it; whatever the configuration, the addition and the removal are read
/// apart.
#[test]
fn which_lines_changed_does_not_depend_on_the_users_diff_algorithm() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    let config_dir = repo.join(".symora");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        "[lsp.servers.python]\ncommand = \"/nonexistent/pyright\"\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("m.py"),
        "def f1(x=None):\n    pass\n\n\ndef f2(x=None):\n    return None\n\n\nclass C3:\n\n    \
         def m30(self, x=None):\n        y = 1\n        return y\n\n    \
         def m32(self, x=None):\n        if x:\n            return None\n        return x\n",
    )
    .unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);
    std::fs::write(
        repo.join("m.py"),
        "def f1(x=None):\n    pass\n\n\ndef g(x=None):\n    if x:\n        return None\n    \
         return x\n\n\ndef f2(x=None):\n    return None\n",
    )
    .unwrap();

    let expected = [
        ("C3", "deleted"),
        ("g", "added"),
        ("m30", "deleted"),
        ("m32", "deleted"),
    ]
    .map(|(name, change)| (name.to_string(), change.to_string()));
    for setting in [
        None,
        Some(("diff.algorithm", "myers")),
        Some(("diff.algorithm", "minimal")),
        Some(("diff.algorithm", "histogram")),
    ] {
        if let Some((key, value)) = setting {
            git(repo, &["config", key, value]);
        }
        let page = json_ok(repo, &["diff-impact"]);
        if let Some((key, _)) = setting {
            git(repo, &["config", "--unset", key]);
        }
        let mut rows: Vec<(String, String)> = page["changes"]["items"]
            .as_array()
            .expect("changes")
            .iter()
            .map(|change| {
                (
                    change["name"].as_str().unwrap_or_default().to_string(),
                    change["change_type"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                )
            })
            .collect();
        rows.sort();
        assert_eq!(rows, expected, "{setting:?}: {page}");
    }
}

/// A change the patch names no lines for, an empty file or a mode change,
/// is still a changed file, with nothing in it left unmeasured.
#[cfg(unix)]
#[test]
fn a_change_that_names_no_lines_is_still_counted() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("run.py"), "def run():\n    return 1\n").unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);
    std::fs::set_permissions(repo.join("run.py"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(repo.join("empty.py"), "").unwrap();
    git(repo, &["add", "-A"]);

    let page = json_ok(repo, &["--deterministic", "diff-impact"]);
    assert_eq!(page["changed_files_count"], 2, "{page}");
    assert_eq!(page["changes"]["count"], 0, "{page}");
    assert!(page["unmeasured_files"].is_null(), "{page}");
    assert!(page["hints"].is_null(), "{page}");
}

/// Rename detection is git's default whatever the user set, so a rename, a
/// copy and the deletions inside a renamed file are measured the same under
/// any `diff.renames`, and a deletion is read from the path the base held it
/// at.
#[cfg(unix)]
#[test]
fn a_rename_is_measured_the_same_whatever_the_rename_setting() {
    let functions = |names: &[&str]| {
        names
            .iter()
            .map(|name| format!("def {name}():\n    return 1\n\n\n"))
            .collect::<String>()
    };
    let rows = |page: &serde_json::Value| {
        let mut rows: Vec<String> = page["changes"]["items"]
            .as_array()
            .expect("changes")
            .iter()
            .map(|c| {
                format!(
                    "{} {} {} {}",
                    c["name"], c["change_type"], c["deletion"], c["file"]
                )
            })
            .collect();
        rows.sort_unstable();
        rows
    };
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("orig.py"), functions(&["a", "b", "c", "d"])).unwrap();
    std::fs::write(
        repo.join("old.py"),
        functions(&["keep", "gone", "e1", "e2", "e3", "edit"]),
    )
    .unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);
    std::fs::write(
        repo.join("orig.py"),
        functions(&["a", "b", "c", "d"]).replacen("return 1", "return 10", 1),
    )
    .unwrap();
    std::fs::write(
        repo.join("copy.py"),
        functions(&["a", "b", "c", "d", "extra"]),
    )
    .unwrap();
    git(repo, &["mv", "old.py", "new.py"]);
    std::fs::write(
        repo.join("new.py"),
        functions(&["keep", "e1", "e2", "e3", "edit"])
            .replace("def edit():\n    return 1", "def edit():\n    return 30"),
    )
    .unwrap();
    git(repo, &["add", "-A"]);

    let baseline = rows(&json_ok(repo, &["--deterministic", "diff-impact"]));
    for row in [
        r#""gone" "deleted" "resolved" "old.py""#,
        r#""edit" "modified" null "new.py""#,
        r#""a" "added" null "copy.py""#,
        r#""extra" "added" null "copy.py""#,
    ] {
        assert!(baseline.iter().any(|r| r == row), "{row} in {baseline:#?}");
    }
    for (key, value) in [("diff.renames", "false"), ("diff.renames", "copies")] {
        git(repo, &["config", key, value]);
        let page = json_ok(repo, &["--deterministic", "diff-impact"]);
        git(repo, &["config", "--unset", key]);
        assert_eq!(rows(&page), baseline, "{key}={value}");
    }
}

/// A file git diffs as binary is unmeasured only when its content changed: a
/// mode change or a pure rename changes none of its lines.
#[cfg(unix)]
#[test]
fn a_binary_file_whose_content_is_unchanged_is_not_unmeasured() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("gen.py"), "def g():\n    return 1\n").unwrap();
    std::fs::write(repo.join("blob.py"), "def b():\n    return 1\n").unwrap();
    std::fs::write(repo.join(".git/info/attributes"), "*.py -diff\n").unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);
    std::fs::set_permissions(repo.join("gen.py"), std::fs::Permissions::from_mode(0o755)).unwrap();
    git(repo, &["mv", "blob.py", "moved.py"]);
    git(repo, &["add", "-A"]);

    let page = json_ok(repo, &["--deterministic", "diff-impact"]);
    assert_eq!(page["changed_files_count"], 2, "{page}");
    assert!(page["unmeasured_files"].is_null(), "{page}");
    assert!(page["hints"].is_null(), "{page}");
}

/// git quotes a file name holding a double quote or a backslash; the
/// file is measured under the name it has, and a deletion in it is read
/// from the base under that name.
#[cfg(unix)]
#[test]
fn a_file_name_git_quotes_is_measured_under_its_own_name() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("we\"ird.py"), "def w():\n    return 1\n").unwrap();
    std::fs::write(
        repo.join("back\\slash.py"),
        "def keep():\n    return 1\n\n\ndef gone():\n    return 2\n",
    )
    .unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);
    std::fs::write(repo.join("we\"ird.py"), "def w():\n    return 2\n").unwrap();
    std::fs::write(repo.join("back\\slash.py"), "def keep():\n    return 1\n").unwrap();

    let page = json_ok(repo, &["--deterministic", "diff-impact"]);
    let rows: Vec<String> = page["changes"]["items"]
        .as_array()
        .expect("changes")
        .iter()
        .map(|c| format!("{} {} {}", c["name"], c["change_type"], c["file"]))
        .collect();
    assert!(
        rows.contains(&r#""w" "modified" "we\"ird.py""#.to_string()),
        "{page}"
    );
    assert!(
        rows.contains(&r#""gone" "deleted" "back\\slash.py""#.to_string()),
        "{page}"
    );
}

/// A Linux file name need not be UTF-8; such a file is measured under its
/// own bytes, and a deletion in it is read from the base under them.
#[cfg(target_os = "linux")]
#[test]
fn a_file_name_that_is_not_utf8_is_measured() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    let name = std::ffi::OsStr::from_bytes(b"caf\xe9.py");
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    std::fs::write(
        repo.join(name),
        "def f():\n    return 1\n\n\ndef keep():\n    return 0\n\n\ndef gone():\n    return 2\n",
    )
    .unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);
    std::fs::write(
        repo.join(name),
        "def f():\n    return 3\n\n\ndef keep():\n    return 0\n",
    )
    .unwrap();

    let page = json_ok(repo, &["--deterministic", "diff-impact"]);
    let rows: Vec<String> = page["changes"]["items"]
        .as_array()
        .expect("changes")
        .iter()
        .map(|c| format!("{} {} {}", c["name"], c["change_type"], c["deletion"]))
        .collect();
    assert!(
        rows.contains(&r#""f" "modified" null"#.to_string()),
        "{page}"
    );
    assert!(
        rows.contains(&r#""gone" "deleted" "resolved""#.to_string()),
        "{page}"
    );
    assert!(page["unmeasured_files"].is_null(), "{page}");
}

/// Two file names that are not UTF-8 can render alike; each is still
/// listed, since they are two files.
#[cfg(target_os = "linux")]
#[test]
fn two_files_whose_names_render_alike_are_each_unmeasured() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    let names =
        [b"caf\xe9.py".as_slice(), b"caf\xea.py".as_slice()].map(std::ffi::OsStr::from_bytes);
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    for name in names {
        std::fs::write(repo.join(name), b"\0one").unwrap();
    }
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);
    for name in names {
        std::fs::write(repo.join(name), b"\0two").unwrap();
    }

    let page = json_ok(repo, &["--deterministic", "diff-impact"]);
    assert_eq!(page["changed_files_count"], 2, "{page}");
    assert_eq!(
        page["unmeasured_files"],
        serde_json::json!(["caf\u{FFFD}.py", "caf\u{FFFD}.py"]),
        "{page}"
    );
}

/// A changed file is a row or an unmeasured file whose cause a hint names,
/// never neither, whatever kept it from being measured: documentation, a
/// binary file, a symbolic link, a file in no language symora reads, removed
/// lines no grammar reads, added lines nothing read, a base that is not
/// text, changes outside every declaration (a comment, blank lines, a
/// module docstring) that give no row, and with `--staged` unstaged edits
/// over the staged lines. An import only removed is a deletion row instead,
/// and a file with a row of its own is not also unmeasured for a comment.
#[cfg(unix)]
#[test]
fn every_unmeasured_file_has_a_hint_naming_its_cause() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    let write = |name: &str, content: &[u8]| std::fs::write(repo.join(name), content).unwrap();
    write("code.py", b"def keep():\n    return 1\n");
    write("later.py", b"def other():\n    return 1\n");
    write("README.md", b"# one\n");
    write("blob.dat", b"\0one");
    write("Justfile", b"build:\n\tcargo build\n");
    write("lib.ex", b"defmodule M do\n  def gone, do: 2\nend\n");
    write("latin.py", b"NAME = \"caf\xe9\"\n");
    let module =
        "\"\"\"Module.\"\"\"\nimport os\n\n\ndef a():\n    return 1\n\n\ndef b():\n    return 2\n";
    let outside = [
        ("commented.py", module.replace("def b", "# note\ndef b")),
        ("spaced.py", module.replace("def b", "\n\ndef b")),
        ("documented.py", module.replace("Module.", "The module.")),
    ];
    for (name, _) in &outside {
        write(name, module.as_bytes());
    }
    write("unimported.py", module.as_bytes());
    write("beside.py", module.as_bytes());
    std::os::unix::fs::symlink("code.py", repo.join("link.py")).unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);
    for (name, changed) in &outside {
        write(name, changed.as_bytes());
    }
    write(
        "unimported.py",
        module.replace("import os\n", "").as_bytes(),
    );
    // A row of its own makes a file disclosed: the comment beside it does
    // not list it as unmeasured too.
    write(
        "beside.py",
        module
            .replace("def b", "# note\ndef b")
            .replace("return 1", "return 10")
            .as_bytes(),
    );
    write("code.py", b"def keep():\n    return 2\n");
    write("later.py", b"def other():\n    return 2\n");
    write("README.md", b"# two\n");
    write("blob.dat", b"\0two");
    write("Justfile", b"build:\n\tcargo build --release\n");
    write("lib.ex", b"defmodule M do\n  def kept, do: 3\nend\n");
    write("added.ex", b"defmodule N do\nend\n");
    write("latin.py", b"def name():\n    return 1\n");
    std::fs::remove_file(repo.join("link.py")).unwrap();
    std::os::unix::fs::symlink("later.py", repo.join("link.py")).unwrap();
    git(repo, &["add", "-A"]);

    let disclosed = |page: &serde_json::Value, staged: bool| {
        let mut args = vec!["diff", "--name-only", "--no-renames", "HEAD"];
        if staged {
            args.insert(2, "--cached");
        }
        let out = Command::new("git")
            .args(&args)
            .current_dir(repo)
            .output()
            .expect("git");
        let changed = String::from_utf8(out.stdout).unwrap();
        let rows: Vec<&str> = page["changes"]["items"]
            .as_array()
            .expect("changes")
            .iter()
            .filter_map(|row| row["file"].as_str())
            .collect();
        let unmeasured: Vec<&str> = page["unmeasured_files"]
            .as_array()
            .map(|files| files.iter().filter_map(|file| file.as_str()).collect())
            .unwrap_or_default();
        let hints: Vec<&str> = page["hints"]
            .as_array()
            .map(|hints| hints.iter().filter_map(|hint| hint.as_str()).collect())
            .unwrap_or_default();
        for file in changed.lines() {
            if rows.contains(&file) {
                continue;
            }
            assert!(
                unmeasured.contains(&file),
                "{file} is neither a row nor unmeasured: {page}"
            );
            assert!(
                hints.iter().any(|hint| hint.contains(file)),
                "no hint names {file}'s cause: {page}"
            );
        }
        unmeasured.len()
    };

    let page = json_ok(repo, &["--deterministic", "diff-impact"]);
    assert_eq!(disclosed(&page, false), 10, "{page}");
    let outside_hint = page["hints"]
        .as_array()
        .expect("hints")
        .iter()
        .filter_map(|hint| hint.as_str())
        .find(|hint| hint.starts_with("The changes to "))
        .unwrap_or_else(|| panic!("no hint for changes outside declarations: {page}"));
    for (name, _) in &outside {
        assert!(outside_hint.contains(name), "{name}: {page}");
    }
    assert!(
        page["changes"]["items"]
            .as_array()
            .expect("changes")
            .iter()
            .any(|row| row["file"] == "unimported.py" && row["deletion"] == "no_symbol_in_range"),
        "{page}"
    );

    write("later.py", b"def other():\n    return 3\n");
    let page = json_ok(repo, &["--deterministic", "diff-impact", "--staged"]);
    assert_eq!(disclosed(&page, true), 11, "{page}");
}

/// Removed lines are read by the grammar compiled into symora. In a language
/// without one, what they declared is unknown, so the file is listed as
/// unmeasured rather than reported as having lost no declaration.
#[cfg(unix)]
#[test]
fn removed_lines_no_grammar_reads_are_unmeasured() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("m.py"), "def a():\n    return 1\n").unwrap();
    std::fs::write(
        repo.join("lib.ex"),
        "defmodule M do\n  def gone, do: 2\nend\n",
    )
    .unwrap();
    std::fs::write(repo.join("notes.txt"), "one\ntwo\n").unwrap();
    std::fs::write(
        repo.join("was.txt"),
        "def b():\n    return 1\n\n\ndef c():\n    return 2\n",
    )
    .unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);
    std::fs::write(repo.join("m.py"), "def a():\n    return 2\n").unwrap();
    std::fs::remove_file(repo.join("lib.ex")).unwrap();
    std::fs::write(repo.join("notes.txt"), "one\n").unwrap();
    // A rename to a language with a grammar: its current lines are read,
    // the lines it replaced from the base's `.txt` are not.
    git(repo, &["mv", "was.txt", "now.py"]);
    std::fs::write(
        repo.join("now.py"),
        "def b():\n    return 1\n\n\ndef c():\n    return 3\n",
    )
    .unwrap();

    let page = json_ok(repo, &["--deterministic", "diff-impact"]);
    assert_eq!(page["changed_files_count"], 4, "{page}");
    let names: Vec<&str> = page["changes"]["items"]
        .as_array()
        .expect("changes")
        .iter()
        .map(|c| c["name"].as_str().expect("every row is named"))
        .collect();
    assert_eq!(names, ["a", "c"], "{page}");
    assert_eq!(
        page["unmeasured_files"],
        serde_json::json!(["lib.ex", "notes.txt", "now.py"]),
        "{page}"
    );
}

/// A declaration's change type is whether its identity is declared in the
/// base and in the current revision, never the shape of the hunks that
/// wrote or removed it. A function moved and given a parameter, which git
/// writes as an addition and removes in another hunk, is one row, modified
/// where it now stands; so is one moved inside a renamed file, which git
/// writes as a pure addition and a pure deletion. One renamed in place is
/// its old name deleted and its new one added.
#[cfg(unix)]
#[test]
fn a_change_type_is_whether_each_revision_declares_it() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    let compare = "def compare(one, other):\n    left = one\n    right = other\n    \
                   return left == right\n\n\n";
    let alpha = "def alpha():\n    a = 1\n    b = 2\n    return a + b\n";
    let beta = "def beta():\n    return 2\n";
    std::fs::write(
        repo.join("m.py"),
        format!(
            "def first():\n    return 1\n\n\n{compare}def plan_diff(one, other):\n    \
             return [one, other]\n\n\ndef set_aside_drawn(drawn, paths):\n    return drawn\n"
        ),
    )
    .unwrap();
    std::fs::write(repo.join("old.py"), format!("{alpha}\n\n{beta}")).unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);
    std::fs::write(
        repo.join("m.py"),
        format!(
            "def first():\n    return 1\n\n\ndef plan_diff(one, other, *, paths=()):\n    \
             return [one, other, paths]\n\n\n{compare}def set_aside_records(drawn, paths):\n    \
             return drawn\n"
        ),
    )
    .unwrap();
    git(repo, &["mv", "old.py", "new.py"]);
    std::fs::write(repo.join("new.py"), format!("{beta}\n\n{alpha}")).unwrap();

    let page = json_ok(repo, &["--deterministic", "diff-impact"]);
    let rows: Vec<String> = page["changes"]["items"]
        .as_array()
        .expect("changes")
        .iter()
        .map(|c| {
            format!(
                "{} {} {}:{}",
                c["name"], c["change_type"], c["file"], c["line"]
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            r#""set_aside_drawn" "deleted" "m.py":15"#,
            r#""plan_diff" "modified" "m.py":5"#,
            r#""set_aside_records" "added" "m.py":15"#,
            r#""beta" "modified" "new.py":1"#,
        ],
        "{page}"
    );
    assert!(page["hints"].is_null(), "{page}");
}

/// Where the grammar read no base version of a file, whether the base
/// declared a declaration whose name the diff wrote is unknown: its change
/// type is read from the lines that wrote it, and a hint says so.
#[cfg(unix)]
#[test]
fn a_change_type_the_base_was_not_read_for_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    let body = "    a = 1\n    b = 2\n    c = 3\n    return a + b + c\n";
    std::fs::write(repo.join("was.txt"), format!("def b():\n{body}")).unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);
    git(repo, &["mv", "was.txt", "now.py"]);
    std::fs::write(repo.join("now.py"), format!("def renamed():\n{body}")).unwrap();

    let page = json_ok(repo, &["--deterministic", "diff-impact"]);
    assert_eq!(
        named_rows(&page),
        [("renamed".to_string(), "modified".to_string())],
        "{page}"
    );
    assert!(
        page["hints"].as_array().expect("hints").iter().any(|hint| {
            hint.as_str().is_some_and(|hint| {
                hint.contains("Whether the base revision declared renamed (now.py:1) is unknown")
            })
        }),
        "{page}"
    );
}

/// Lines replaced in place can remove a declaration, as a rename does, or
/// keep it, as a signature edit does; only the one the file no longer
/// declares is reported deleted, read from the base's version. A same-named
/// declaration a pure deletion removed is not counted again against one
/// edited in place.
#[cfg(unix)]
#[test]
fn a_declaration_replaced_in_place_is_deleted_only_when_it_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    std::fs::write(
        repo.join("m.py"),
        "def old_name():\n    return 1\n\n\ndef keep():\n    return 2\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("twice.py"),
        "def twice():\n    return 3\n\n\ndef keep():\n    return 2\n\n\ndef twice():\n    return 4\n",
    )
    .unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);
    std::fs::write(
        repo.join("m.py"),
        "def new_name():\n    return 1\n\n\ndef keep(x=0):\n    return 2\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("twice.py"),
        "def keep():\n    return 2\n\n\ndef twice(x=0):\n    return 4\n",
    )
    .unwrap();

    let page = json_ok(repo, &["--deterministic", "diff-impact"]);
    let deleted: Vec<String> = page["changes"]["items"]
        .as_array()
        .expect("changes")
        .iter()
        .filter(|c| c["change_type"] == "deleted")
        .map(|c| format!("{} {} {}", c["name"], c["file"], c["line"]))
        .collect();
    assert_eq!(
        deleted,
        [r#""old_name" "m.py" 1"#, r#""twice" "twice.py" 1"#],
        "{page}"
    );
    assert!(page["unmeasured_files"].is_null(), "{page}");
}

/// Declarations of one identity — Java overloads, or same-named Go methods,
/// whose receiver the grammar does not record — are told apart by the lines
/// that replaced them: one edited in place is declared there again, so the
/// one that is not is the one removed, wherever it stands in the file.
#[cfg(unix)]
#[test]
fn of_same_named_declarations_the_one_not_declared_again_is_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    let config_dir = repo.join(".symora");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        "[lsp.servers.go]\ncommand = \"/nonexistent/gopls\"\n\n\
         [lsp.servers.java]\ncommand = \"/nonexistent/jdtls\"\n",
    )
    .unwrap();
    let go = |first: &str, second: &str| {
        format!(
            "package m\n\ntype A struct{{}}\n\ntype B struct{{}}\n\n{first} string {{\n\
             \treturn \"a\"\n}}\n\n{second} string {{\n\treturn \"b\"\n}}\n"
        )
    };
    let java = |first: &str, second: &str| {
        format!(
            "class K {{\n    {first} {{\n        return 1;\n    }}\n\n    {second} {{\n        \
             return 0;\n    }}\n}}\n"
        )
    };
    std::fs::write(
        repo.join("m.go"),
        go("func (a A) String()", "func (b B) String()"),
    )
    .unwrap();
    std::fs::write(repo.join("K.java"), java("int f(int a)", "int f(String s)")).unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);
    std::fs::write(
        repo.join("m.go"),
        go("func (a *A) String()", "func (b B) Label()"),
    )
    .unwrap();
    std::fs::write(
        repo.join("K.java"),
        java("int f(long a)", "int g(String s)"),
    )
    .unwrap();

    let page = json_ok(repo, &["diff-impact"]);
    let mut deleted: Vec<String> = page["changes"]["items"]
        .as_array()
        .expect("changes")
        .iter()
        .filter(|c| c["change_type"] == "deleted")
        .map(|c| format!("{} {} {}", c["name"], c["file"], c["line"]))
        .collect();
    deleted.sort();
    assert_eq!(
        deleted,
        [r#""String" "m.go" 11"#, r#""f" "K.java" 6"#],
        "{page}"
    );
}

/// The grammar reads a Go `var` in a function body among a file's
/// declarations. A local renamed or removed is the function's own business,
/// on the function's own line too: the function is modified, and no local is
/// reported deleted.
#[cfg(unix)]
#[test]
fn a_local_the_grammar_reads_is_never_reported_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    std::fs::write(
        repo.join("m.go"),
        "package main\n\nfunc h() int {\n\tvar unused = 3\n\treturn 4\n}\n\n\
         func f() int {\n\tvar total = 1\n\tvar spare = 2\n\treturn total + spare\n}\n\n\
         func k() int { var y = 1; return y }\n",
    )
    .unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);
    std::fs::write(
        repo.join("m.go"),
        "package main\n\nfunc h() int {\n\treturn 4\n}\n\n\
         func f() int {\n\tvar sum = 1\n\treturn sum\n}\n\n\
         func k() int { return 1 }\n",
    )
    .unwrap();

    let page = json_ok(repo, &["--deterministic", "diff-impact"]);
    let rows: Vec<String> = page["changes"]["items"]
        .as_array()
        .expect("changes")
        .iter()
        .map(|c| format!("{} {}", c["name"], c["change_type"]))
        .collect();
    assert_eq!(
        rows,
        [
            r#""h" "modified""#,
            r#""f" "modified""#,
            r#""k" "modified""#
        ],
        "{page}"
    );
}

/// A body a declaration stands for (a Kotlin class's `init` block, a const's
/// arrow function) holds declarations of its own. Renaming one there changes
/// the body's member: no local is reported, deleted or modified.
#[cfg(unix)]
#[test]
fn a_local_in_a_body_a_member_stands_for_is_never_reported() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    let kotlin = |local: &str| {
        format!(
            "class Svc(val id: Int) {{\n    init {{\n        val {local} = id * 2\n        \
             println({local})\n    }}\n\n    fun run(): Int = id\n}}\n"
        )
    };
    let handler = |inner: &str| {
        format!(
            "export const handler = () => {{\n  function {inner}() {{\n    return 1;\n  }}\n  \
             return {inner}();\n}};\n"
        )
    };
    std::fs::write(repo.join("Svc.kt"), kotlin("doubled")).unwrap();
    std::fs::write(repo.join("handler.ts"), handler("inner")).unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);
    std::fs::write(repo.join("Svc.kt"), kotlin("twice")).unwrap();
    std::fs::write(repo.join("handler.ts"), handler("helper")).unwrap();

    let page = json_ok(repo, &["--deterministic", "diff-impact"]);
    let rows = named_rows(&page);
    assert!(rows.iter().all(|(_, change)| change != "deleted"), "{page}");
    for local in ["doubled", "twice", "inner", "helper"] {
        assert!(
            rows.iter().all(|(name, _)| name != local),
            "{local}: {page}"
        );
    }
    for member in ["Svc", "handler"] {
        assert!(
            rows.iter().any(|(name, _)| name == member),
            "{member}: {page}"
        );
    }
}

/// A body no declaration stands for (a callback passed at the top of a test
/// file, a function called where it is written) absorbs nothing: a function
/// declared in it stands for itself, so renaming it deletes the old name and
/// an edit inside it modifies it.
#[cfg(unix)]
#[test]
fn a_function_in_a_body_no_member_stands_for_stands_for_itself() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    let test_file = |helper: &str| {
        format!(
            "describe(\"svc\", () => {{\n  function {helper}() {{\n    return 1;\n  }}\n\n  \
             it(\"runs\", () => {{\n    {helper}();\n  }});\n}});\n"
        )
    };
    let iife = |value: u32| {
        format!(
            "(function () {{\n  function once() {{\n    return {value};\n  }}\n  once();\n}})();\n"
        )
    };
    std::fs::write(repo.join("svc.test.ts"), test_file("makeInput")).unwrap();
    std::fs::write(repo.join("boot.ts"), iife(1)).unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);
    std::fs::write(repo.join("svc.test.ts"), test_file("buildInput")).unwrap();
    std::fs::write(repo.join("boot.ts"), iife(2)).unwrap();

    let page = json_ok(repo, &["--deterministic", "diff-impact"]);
    let rows = named_rows(&page);
    assert!(
        rows.contains(&("makeInput".to_string(), "deleted".to_string())),
        "{page}"
    );
    assert!(
        rows.contains(&("once".to_string(), "modified".to_string())),
        "{page}"
    );
}

/// An answer need not list every member: the grammar reads no Java
/// constructor. A line of a type that no listed member covers is the type's,
/// so a change there is reported rather than dropped — lines removed right
/// after a member's last line as well as lines edited.
#[test]
fn a_change_no_listed_member_covers_is_its_types() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    let config_dir = repo.join(".symora");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        "[lsp.servers.java]\ncommand = \"/nonexistent/jdtls\"\n",
    )
    .unwrap();
    let java = |stored: &str, returned: &str, trailing: &str| {
        format!(
            "public class Svc {{\n    private final int id;\n\n    Svc(int id) {{\n        \
             this.id = {stored};\n    }}\n\n    int run() {{\n        return {returned};\n    \
             }}\n{trailing}}}\n"
        )
    };
    let trailing = "    // run last\n";
    std::fs::write(repo.join("Svc.java"), java("id", "id", trailing)).unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);

    for (content, owner) in [
        (java("id + 1", "id", trailing), "Svc"),
        (java("id", "id", ""), "Svc"),
        (java("id", "id * 2", trailing), "run"),
    ] {
        std::fs::write(repo.join("Svc.java"), content).unwrap();
        let page = json_ok(repo, &["diff-impact"]);
        assert_eq!(
            named_rows(&page),
            [(owner.to_string(), "modified".to_string())],
            "{page}"
        );
    }
}

/// Lines between members go with a declaration the same hunk adds, removes
/// or rewrites, while a hunk that changes none modifies the type. Lines a
/// hunk put in place of removed ones answer for them where they now stand.
#[test]
fn lines_between_members_go_with_a_declaration_the_hunk_changes() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    let config_dir = repo.join(".symora");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        "[lsp.servers.java]\ncommand = \"/nonexistent/jdtls\"\n",
    )
    .unwrap();
    let java = |between: &str, above_stop: &str| {
        format!(
            "public class Svc {{\n    int run() {{\n        return 1;\n    }}\n{between}\n    \
             {above_stop}\n    void stop() {{\n    }}\n}}\n"
        )
    };
    std::fs::write(repo.join("Svc.java"), java("", "// keep going")).unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);

    for (content, rows) in [
        (
            java(
                "\n    int size() {\n        return 0;\n    }\n",
                "// keep going",
            ),
            vec![("size", "added")],
        ),
        (
            java("\n    Svc() {\n    }\n", "// keep going"),
            vec![("Svc", "added")],
        ),
        (
            java("\n    // no member here\n", "// keep going"),
            vec![("Svc", "modified")],
        ),
        (java("", "@Deprecated"), vec![("stop", "modified")]),
        (
            java("", "// keep going").replace(
                "    int run() {\n        return 1;\n    }\n",
                "    // run moved to Util\n",
            ),
            vec![("run", "deleted")],
        ),
    ] {
        std::fs::write(repo.join("Svc.java"), content).unwrap();
        let page = json_ok(repo, &["diff-impact"]);
        let expected: Vec<(String, String)> = rows
            .into_iter()
            .map(|(name, change)| (name.to_string(), change.to_string()))
            .collect();
        assert_eq!(named_rows(&page), expected, "{page}");
    }
}

/// A type's header — its name, bases and clauses, on however many lines —
/// is the type's own, so a change there reports the type even when the same
/// hunk changes a member. A comment inside the body is not header, and goes
/// with a member declared beside it.
#[test]
fn a_types_header_is_its_own_whatever_else_the_hunk_changes() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    let config_dir = repo.join(".symora");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        "[lsp.servers.java]\ncommand = \"/nonexistent/jdtls\"\n",
    )
    .unwrap();
    let base = "public class Service\n        implements Runnable {\n    public void run() {\n    }\n\n    \
                void other() {\n    }\n}\n";
    std::fs::write(repo.join("Service.java"), base).unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);

    for (content, rows) in [
        (
            base.replace(
                "        implements Runnable {\n    public void run() {\n",
                "        implements Callable<Integer> {\n    public Integer call() {\n",
            ),
            vec![
                ("run", "deleted"),
                ("Service", "modified"),
                ("call", "added"),
            ],
        ),
        (
            base.replace(
                "implements Runnable {\n",
                "implements Runnable {\n    /** Starts. */\n    public void start() {\n    }\n\n",
            ),
            vec![("start", "added")],
        ),
    ] {
        std::fs::write(repo.join("Service.java"), content).unwrap();
        let page = json_ok(repo, &["diff-impact"]);
        let expected: Vec<(String, String)> = rows
            .into_iter()
            .map(|(name, change)| (name.to_string(), change.to_string()))
            .collect();
        assert_eq!(named_rows(&page), expected, "{page}");
    }
}

/// The lines that head a declaration — a decorator, an attribute, a Rust doc
/// comment, a C++ template header — are its own, so removing or rewriting
/// one modifies that declaration rather than the type or namespace around
/// it, or nothing.
#[test]
fn a_heading_line_changed_modifies_the_declaration_it_headed() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    let config_dir = repo.join(".symora");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        "[lsp.servers.python]\ncommand = \"/nonexistent/pyright\"\n\
         [lsp.servers.rust]\ncommand = \"/nonexistent/rust-analyzer\"\n\
         [lsp.servers.cpp]\ncommand = \"/nonexistent/clangd\"\n",
    )
    .unwrap();
    let python = "import functools\n\n\n@functools.cache\ndef compute(x):\n    return x * 2\n";
    let rust = "pub struct Store;\n\nimpl Store {\n    pub fn new() -> Self {\n        Store\n    \
                }\n\n    /// How many.\n    #[inline]\n    pub fn len(&self) -> usize {\n        0\n    \
                }\n}\n";
    let cpp = "template <typename T>\nT twice(T x) {\n    return x * 2;\n}\n\nnamespace app {\n\
               template <typename T>\nT half(T x) {\n    return x / 2;\n}\n}\n";
    std::fs::write(repo.join("m.py"), python).unwrap();
    std::fs::write(repo.join("lib.rs"), rust).unwrap();
    std::fs::write(repo.join("m.cpp"), cpp).unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);

    for (file, base, from, to, owner) in [
        ("m.py", python, "@functools.cache\n", "", "compute"),
        ("lib.rs", rust, "    /// How many.\n", "", "len"),
        ("lib.rs", rust, "    #[inline]\n", "", "len"),
        (
            "m.cpp",
            cpp,
            "template <typename T>\nT twice",
            "template <typename T, typename U = T>\nT twice",
            "twice",
        ),
        (
            "m.cpp",
            cpp,
            "template <typename T>\nT half",
            "template <typename T, typename U = T>\nT half",
            "half",
        ),
    ] {
        std::fs::write(repo.join(file), base.replacen(from, to, 1)).unwrap();
        let page = json_ok(repo, &["diff-impact"]);
        assert_eq!(
            named_rows(&page),
            [(owner.to_string(), "modified".to_string())],
            "{page}"
        );
        std::fs::write(repo.join(file), base).unwrap();
    }
}

/// A Rust impl block is an `impl` wherever the grammar answers for it: a
/// file's listing, a `[kind]` qualifier and its `extension` alias, a `--kind`
/// filter, a search, and the diff-impact row of a
/// change to its header. It is named for the type it implements, beside
/// which it stays addressable by its kind.
#[test]
fn an_impl_block_is_an_impl_wherever_the_grammar_answers() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    let config_dir = repo.join(".symora");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        "[lsp.servers.rust]\ncommand = \"/nonexistent/rust-analyzer\"\n",
    )
    .unwrap();
    let source = "pub struct Circle(pub f64);\n\nimpl Circle {\n    pub fn area(&self) -> f64 {\n        \
                  self.0 * self.0\n    }\n}\n";
    std::fs::write(repo.join("lib.rs"), source).unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);
    let rows = |page: &serde_json::Value| -> Vec<(String, String, u64)> {
        page["items"]
            .as_array()
            .expect("items")
            .iter()
            .map(|item| {
                (
                    item["name_path"].as_str().unwrap_or_default().to_string(),
                    item["kind"].as_str().unwrap_or_default().to_string(),
                    item["line"].as_u64().unwrap_or_default(),
                )
            })
            .collect()
    };
    let row = |path: &str, kind: &str, line: u64| (path.to_string(), kind.to_string(), line);

    let listed = json_ok(repo, &["--deterministic", "symbols", "lib.rs"]);
    assert_eq!(listed["backend"], "ast", "{listed}");
    assert_eq!(
        rows(&listed),
        [
            row("Circle", "struct", 1),
            row("Circle", "impl", 3),
            row("Circle/area", "method", 4),
        ],
        "{listed}"
    );
    for args in [
        &["--symbol", "Circle[impl]"][..],
        &["--symbol", "Circle[extension]"],
        &["--kind", "impl"],
    ] {
        let page = json_ok(
            repo,
            &[&["--deterministic", "symbols", "lib.rs"][..], args].concat(),
        );
        assert_eq!(rows(&page), [row("Circle", "impl", 3)], "{args:?}: {page}");
    }

    let found = json_ok(
        repo,
        &[
            "--deterministic",
            "search",
            "symbols",
            "--kind=impl",
            "--",
            "Circle",
        ],
    );
    assert_eq!(rows(&found), [row("Circle", "impl", 3)], "{found}");
    assert_eq!(found["items"][0]["backend"], "ast", "{found}");

    std::fs::write(
        repo.join("lib.rs"),
        source.replacen("impl Circle {", "impl Circle where Self: Sized {", 1),
    )
    .unwrap();
    let page = json_ok(repo, &["diff-impact"]);
    let changed: Vec<(&str, &str, &str)> = page["changes"]["items"]
        .as_array()
        .expect("changes")
        .iter()
        .map(|change| {
            (
                change["name"].as_str().unwrap_or_default(),
                change["kind"].as_str().unwrap_or_default(),
                change["change_type"].as_str().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(changed, [("Circle", "impl", "modified")], "{page}");
}

/// Dart's grammar reads a function by its signature, and the declaration
/// around the signature holds the annotations and the body, so a change to
/// either is the function's and deleting it takes both.
#[test]
fn a_dart_function_spans_its_annotations_and_body() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    let config_dir = repo.join(".symora");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        "[lsp.servers.dart]\ncommand = \"/nonexistent/dart\"\n",
    )
    .unwrap();
    let base = "class Shape {\n  @override\n  String toString() {\n    return \"s\";\n  }\n}\n\n\
                int top() {\n  return 2;\n}\n";
    std::fs::write(repo.join("shape.dart"), base).unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);

    for (content, owner) in [
        (base.replace("return 2;", "return 4;"), "top"),
        (base.replace("  @override\n", ""), "toString"),
    ] {
        std::fs::write(repo.join("shape.dart"), content).unwrap();
        let page = json_ok(repo, &["diff-impact"]);
        assert_eq!(
            named_rows(&page),
            [(owner.to_string(), "modified".to_string())],
            "{page}"
        );
    }

    std::fs::write(repo.join("shape.dart"), base).unwrap();
    let preview = json_ok(
        repo,
        &[
            "edit",
            "delete",
            "shape.dart",
            "--symbol",
            "toString",
            "--dry-run",
        ],
    );
    assert_eq!(preview["lines"]["start"], 2, "{preview}");
    assert_eq!(preview["lines"]["end"], 5, "{preview}");
}

/// A Python function has no closing line, so once its last lines are
/// removed its range ends where they were, as it does when lines after it
/// are removed. The base tells the two apart: removed lines that lay inside
/// a member modified it, those between members modified the type, and a
/// declaration removed with them is deleted, taking the lines around it.
#[test]
fn removed_lines_belong_to_what_held_them_in_the_base() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    let config_dir = repo.join(".symora");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        "[lsp.servers.python]\ncommand = \"/nonexistent/pyright\"\n",
    )
    .unwrap();
    let base = "class Service:\n    def start(self, a, b):\n        total = a + b\n        \
                return total\n\n    # helpers below\n    def compute(self):\n        \
                return 0\n\n    def finish(self):\n        return 1\n\n\ndef helper():\n    \
                value = 1\n    return value\n";
    std::fs::write(repo.join("svc.py"), base).unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);

    for (removed, rows) in [
        ("        return total\n", vec![("start", "modified")]),
        ("    # helpers below\n", vec![("Service", "modified")]),
        ("    return value\n", vec![("helper", "modified")]),
        (
            "        return total\n\n    # helpers below\n",
            vec![("start", "modified"), ("Service", "modified")],
        ),
        (
            "        return 1\n\n\ndef helper():\n    value = 1\n    return value\n",
            vec![("helper", "deleted"), ("finish", "modified")],
        ),
        (
            "    # helpers below\n    def compute(self):\n        return 0\n\n",
            vec![("compute", "deleted")],
        ),
    ] {
        std::fs::write(repo.join("svc.py"), base.replacen(removed, "", 1)).unwrap();
        let page = json_ok(repo, &["diff-impact"]);
        let expected: Vec<(String, String)> = rows
            .iter()
            .map(|(name, change)| (name.to_string(), change.to_string()))
            .collect();
        assert_eq!(named_rows(&page), expected, "{removed:?}: {page}");
    }
}

/// The grammar's range for a Java member opens on its annotations, so a
/// removed annotation lay at the head of the member it annotated: that
/// member now begins right after the deletion point, and the member ending
/// at the point is left alone; a field renamed there is not modified but
/// added, its old name deleted.
#[test]
fn an_annotation_removed_from_a_member_modifies_that_member() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    let config_dir = repo.join(".symora");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        "[lsp.servers.java]\ncommand = \"/nonexistent/jdtls\"\n",
    )
    .unwrap();
    let base = "class OrderService {\n    private Orders orders;\n    @Autowired\n    \
                private Payments payments;\n\n    void run() {\n        orders.go();\n    }\n    \
                @Override\n    public String toString() {\n        return \"s\";\n    }\n}\n";
    std::fs::write(repo.join("OrderService.java"), base).unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);

    for (removed, added, owners) in [
        ("    @Autowired\n", "", vec!["payments"]),
        ("    @Override\n", "", vec!["toString"]),
        (
            "    private Orders orders;\n    @Autowired\n",
            "    private Orders pending;\n",
            vec!["payments"],
        ),
    ] {
        std::fs::write(
            repo.join("OrderService.java"),
            base.replacen(removed, added, 1),
        )
        .unwrap();
        let page = json_ok(repo, &["diff-impact"]);
        let mut modified: Vec<String> = named_rows(&page)
            .into_iter()
            .filter(|(_, change)| change == "modified")
            .map(|(name, _)| name)
            .collect();
        modified.sort();
        assert_eq!(modified, owners, "{removed:?}: {page}");
    }
}

/// A type's range opens on its annotations too: an annotation removed from
/// a type, nested or at the top, modified that type.
#[test]
fn an_annotation_removed_from_a_type_modifies_that_type() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    let config_dir = repo.join(".symora");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        "[lsp.servers.java]\ncommand = \"/nonexistent/jdtls\"\n",
    )
    .unwrap();
    let base = "@Deprecated\nclass Top {\n    int size;\n    @Deprecated\n    static class Inner {\n        \
                int depth;\n    }\n}\n";
    std::fs::write(repo.join("Top.java"), base).unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);

    for (removed, owner) in [("    @Deprecated\n", "Inner"), ("@Deprecated\n", "Top")] {
        std::fs::write(repo.join("Top.java"), base.replacen(removed, "", 1)).unwrap();
        let page = json_ok(repo, &["diff-impact"]);
        assert_eq!(
            named_rows(&page),
            [(owner.to_string(), "modified".to_string())],
            "{removed:?}: {page}"
        );
    }
}

fn named_rows(page: &serde_json::Value) -> Vec<(String, String)> {
    page["changes"]["items"]
        .as_array()
        .expect("changes")
        .iter()
        .map(|c| {
            (
                c["name"].as_str().unwrap_or_default().to_string(),
                c["change_type"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect()
}

/// git reads a base whose bytes are not UTF-8 as well as any other; only the
/// grammar cannot, so the file is unmeasured, as its current version is,
/// rather than reported as a deletion per hunk that no base could be read for.
#[cfg(unix)]
#[test]
fn a_base_that_is_not_text_leaves_its_file_unmeasured() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    std::fs::write(
        repo.join("m.py"),
        b"def a():\n    return \"caf\xe9\"\n\n\ndef b():\n    return 1\n",
    )
    .unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);
    std::fs::write(
        repo.join("m.py"),
        b"def a():\n    return \"th\xe9\"\n\n\ndef b():\n    return 2\n",
    )
    .unwrap();

    let page = json_ok(repo, &["--deterministic", "diff-impact"]);
    assert!(
        page["changes"]["items"]
            .as_array()
            .expect("changes")
            .iter()
            .all(|c| c["change_type"] != "deleted"),
        "{page}"
    );
    assert_eq!(
        page["unmeasured_files"],
        serde_json::json!(["m.py"]),
        "{page}"
    );
}

/// A symbolic link's lines are where it points, not source, so a link that
/// appears or is retargeted is counted but no symbol is taken from the
/// file it points to.
#[cfg(unix)]
#[test]
fn a_symbolic_link_is_counted_but_not_read_through() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("v1.py"), "def one():\n    return 1\n").unwrap();
    std::fs::write(repo.join("v2.py"), "def two():\n    return 2\n").unwrap();
    std::os::unix::fs::symlink("v1.py", repo.join("current.py")).unwrap();
    std::os::unix::fs::symlink("v1.py", repo.join("was_link.py")).unwrap();
    std::fs::write(repo.join("blob.py"), b"\0binary").unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);
    std::fs::remove_file(repo.join("current.py")).unwrap();
    std::os::unix::fs::symlink("v2.py", repo.join("current.py")).unwrap();
    std::os::unix::fs::symlink("v1.py", repo.join("alias.py")).unwrap();
    std::fs::remove_file(repo.join("was_link.py")).unwrap();
    std::fs::write(repo.join("was_link.py"), "def three():\n    return 3\n").unwrap();
    std::fs::remove_file(repo.join("blob.py")).unwrap();
    std::os::unix::fs::symlink("v1.py", repo.join("blob.py")).unwrap();
    git(repo, &["add", "-A"]);

    let page = json_ok(repo, &["--deterministic", "diff-impact"]);
    assert_eq!(page["changed_files_count"], 4, "{page}");
    assert_eq!(page["changes"]["items"][0]["name"], "three", "{page}");
    assert_eq!(
        page["changes"]["items"].as_array().map(Vec::len),
        Some(1),
        "{page}"
    );
    assert_eq!(
        page["unmeasured_files"],
        serde_json::json!(["blob.py", "alias.py", "current.py"]),
        "a link or binary is listed once, a regular file measured is not: {page}"
    );
}

/// A staged change with no lines, a pure rename or a mode change, leaves
/// nothing unmeasured under the unstaged edits made after it.
#[cfg(unix)]
#[test]
fn a_staged_change_with_no_lines_is_not_unmeasured_under_edits() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("old.py"), "def o():\n    return 1\n").unwrap();
    std::fs::write(repo.join("mode.py"), "def m():\n    return 1\n").unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);
    git(repo, &["mv", "old.py", "new.py"]);
    std::fs::set_permissions(repo.join("mode.py"), std::fs::Permissions::from_mode(0o755)).unwrap();
    git(repo, &["add", "-A"]);
    std::fs::write(repo.join("new.py"), "def o():\n    return 2\n").unwrap();
    std::fs::write(repo.join("mode.py"), "def m():\n    return 2\n").unwrap();

    let page = json_ok(repo, &["--deterministic", "diff-impact", "--staged"]);
    assert_eq!(page["changed_files_count"], 2, "{page}");
    assert!(page["unmeasured_files"].is_null(), "{page}");
    assert!(page["hints"].is_null(), "{page}");
}

/// A change of the executable bit alone leaves the lines on disk the staged
/// ones, so the staged change under it is measured.
#[cfg(unix)]
#[test]
fn a_staged_change_under_a_mode_change_alone_is_measured() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("m.py"), "def a():\n    return 1\n").unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);
    std::fs::write(repo.join("m.py"), "def a():\n    return 2\n").unwrap();
    git(repo, &["add", "-A"]);
    std::fs::set_permissions(repo.join("m.py"), std::fs::Permissions::from_mode(0o755)).unwrap();

    let page = json_ok(repo, &["--deterministic", "diff-impact", "--staged"]);
    assert_eq!(page["changes"]["items"][0]["name"], "a", "{page}");
    assert!(page["unmeasured_files"].is_null(), "{page}");
    assert!(page["hints"].is_null(), "{page}");
}

/// A file in an unresolved merge conflict has no single staged version, so
/// `--staged` discloses it rather than counting it with nothing measured.
#[cfg(unix)]
#[test]
fn a_conflicted_file_is_disclosed_by_a_staged_diff() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q", "-b", "main"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("m.py"), "def a():\n    return 1\n").unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);
    git(repo, &["checkout", "-qb", "side"]);
    std::fs::write(repo.join("m.py"), "def a():\n    return 2\n").unwrap();
    git(repo, &["commit", "-qam", "side"]);
    git(repo, &["checkout", "-q", "main"]);
    std::fs::write(repo.join("m.py"), "def a():\n    return 3\n").unwrap();
    git(repo, &["commit", "-qam", "main"]);
    let merge = Command::new("git")
        .args(["merge", "-q", "side"])
        .current_dir(repo)
        .output()
        .expect("git");
    assert!(!merge.status.success(), "the merge conflicts");

    let page = json_ok(repo, &["--deterministic", "diff-impact", "--staged"]);
    assert_eq!(
        page["unmeasured_files"],
        serde_json::json!(["m.py"]),
        "{page}"
    );
    assert!(
        page["hints"][0]
            .as_str()
            .is_some_and(|hint| hint.contains("m.py")),
        "{page}"
    );
}

/// A file git reports as binary names no changed lines, so it is counted
/// and disclosed rather than dropped.
#[cfg(unix)]
#[test]
fn a_file_git_reports_as_binary_is_counted_and_disclosed() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("m.py"), "def a():\n    return 1\n").unwrap();
    std::fs::write(repo.join("gen.py"), "def g():\n    return 1\n").unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "one"]);
    std::fs::write(repo.join("m.py"), "def a():\n    return 2\n").unwrap();
    std::fs::write(repo.join("gen.py"), "def g():\n    return 2\n").unwrap();
    std::fs::write(repo.join(".git/info/attributes"), "gen.py -diff\n").unwrap();

    let page = json_ok(repo, &["--deterministic", "diff-impact"]);
    assert_eq!(page["changed_files_count"], 2, "{page}");
    assert_eq!(page["changes"]["items"][0]["name"], "a", "{page}");
    assert_eq!(
        page["unmeasured_files"],
        serde_json::json!(["gen.py"]),
        "{page}"
    );
    assert!(
        page["hints"][0]
            .as_str()
            .is_some_and(|hint| hint.contains("gen.py as binary")),
        "{page}"
    );
}

/// The other side of a diff is always read from the working tree, so a range
/// names a second tree nothing reads. git answers `git show A..B:path` with an
/// empty file, which turned every deletion into "no symbol in range"; the
/// range is refused instead, with the single revisions that say what was meant.
#[cfg(unix)]
#[test]
fn a_diff_range_is_refused_with_the_revisions_that_express_it() {
    let repo = repo_with_a_deleted_function();
    for range in ["HEAD~1..HEAD", "HEAD~1...HEAD"] {
        let out = run_in(repo.path(), &["--deterministic", "diff-impact", range]);
        let json: serde_json::Value = common::parse_response(&out.stdout).unwrap();
        assert_eq!(json["error"]["code"], "invalid_argument", "{json}");
        assert!(
            json["error"]["hint"]
                .as_str()
                .is_some_and(|hint| hint.contains("$(git merge-base -- 'HEAD~1' HEAD)")),
            "the refusal names the revision that measures the branch: {json}"
        );
    }

    let single = json_ok(repo.path(), &["--deterministic", "diff-impact", "HEAD~1"]);
    assert!(
        single["changes"]["items"]
            .as_array()
            .expect("changes")
            .iter()
            .any(|c| c["name"] == "gone" && c["deletion"] == "resolved"),
        "a single revision reads the deletion from its own tree: {single}"
    );
}

/// git names paths from the repository's top, while the project is the
/// directory symora runs in. Run from a subdirectory, the diff covers that
/// subdirectory and names its files from there.
#[cfg(unix)]
#[test]
fn a_diff_run_from_a_subdirectory_measures_that_subdirectory() {
    let repo = repo_with_a_deleted_function();
    let page = json_ok(
        &repo.path().join("pkg"),
        &["--deterministic", "diff-impact", "HEAD~1"],
    );
    assert_eq!(
        page["changed_files_count"], 1,
        "top.py lies outside the project: {page}"
    );
    let gone = page["changes"]["items"]
        .as_array()
        .expect("changes")
        .iter()
        .find(|c| c["name"] == "gone")
        .unwrap_or_else(|| panic!("the deletion is found: {page}"));
    assert_eq!(gone["deletion"], "resolved", "{page}");
    assert_eq!(gone["file"], "m.py", "{page}");
}

/// With `--staged` the diff describes the index while symbols are read from
/// disk. Where unstaged edits sit on top of staged ones those are different
/// lines, so the file is reported as unmeasured rather than misattributed.
#[cfg(unix)]
#[test]
fn staged_lines_under_unstaged_edits_are_unmeasured_and_say_why() {
    let repo = repo_with_a_deleted_function();
    let repo = repo.path();
    std::fs::write(
        repo.join("pkg/m.py"),
        "def keep():\n    return 1\n\ndef added():\n    return 3\n",
    )
    .unwrap();
    git(repo, &["add", "pkg/m.py"]);
    std::fs::write(
        repo.join("pkg/m.py"),
        "def later():\n    return 4\n\ndef keep():\n    return 1\n\ndef added():\n    return 3\n",
    )
    .unwrap();

    let page = json_ok(repo, &["--deterministic", "diff-impact", "--staged"]);
    assert_eq!(
        page["unmeasured_files"],
        serde_json::json!(["pkg/m.py"]),
        "{page}"
    );
    assert_eq!(page["changes"]["count"], 0, "{page}");
    assert_eq!(
        page["changed_files_count"], 1,
        "an unmeasured file is still a changed one: {page}"
    );
    assert!(
        page["hints"].as_array().is_some_and(|hints| hints
            .iter()
            .any(|h| h.as_str().is_some_and(|h| h.contains("stage or stash")))),
        "the cause and its remedy are named: {page}"
    );

    git(repo, &["add", "pkg/m.py"]);
    let staged = json_ok(repo, &["--deterministic", "diff-impact", "--staged"]);
    assert!(
        staged["unmeasured_files"].is_null(),
        "fully staged, the index is what is on disk: {staged}"
    );
}

/// A base that is not an ancestor of HEAD makes the diff also take back what
/// the base gained after the branch left it. Valid, but rarely what a review
/// of the branch means, so it is said.
#[cfg(unix)]
#[test]
fn a_base_off_the_branch_says_what_else_the_diff_takes_back() {
    let repo = repo_with_a_deleted_function();
    let repo = repo.path();
    git(repo, &["checkout", "-q", "-b", "side", "HEAD~1"]);
    std::fs::write(repo.join("side.py"), "y = 1\n").unwrap();
    git(repo, &["add", "side.py"]);
    git(repo, &["commit", "-qm", "side"]);
    git(repo, &["checkout", "-q", "-"]);

    let off = json_ok(repo, &["--deterministic", "diff-impact", "side"]);
    assert!(
        off["hints"]
            .as_array()
            .is_some_and(|hints| hints.iter().any(|h| h
                .as_str()
                .is_some_and(|h| h.contains("$(git merge-base -- 'side' HEAD)")))),
        "{off}"
    );

    let on = json_ok(repo, &["--deterministic", "diff-impact", "HEAD~1"]);
    assert!(
        on["hints"].is_null(),
        "an ancestor base needs no warning: {on}"
    );

    // The command it suggests measures the same paths again.
    let scoped = json_ok(
        repo,
        &["--deterministic", "diff-impact", "side", "--path", "pkg"],
    );
    assert!(
        scoped["hints"]
            .as_array()
            .is_some_and(
                |hints| hints.iter().any(|h| h.as_str().is_some_and(|h| h.contains(
                    "symora diff-impact --path='pkg' -- \"$(git merge-base -- 'side' HEAD)\""
                )))
            ),
        "{scoped}"
    );
    let out = run_in(
        repo,
        &[
            "--deterministic",
            "diff-impact",
            "HEAD~1..HEAD",
            "-p",
            "pkg",
        ],
    );
    let refused: serde_json::Value = common::parse_response(&out.stdout).unwrap();
    assert!(
        refused["error"]["hint"]
            .as_str()
            .is_some_and(|hint| hint.contains("symora diff-impact --path='pkg' -- 'HEAD~1'")),
        "{refused}"
    );
}

/// The rows of a diff-impact `--path` confines, as `(name, change_type,
/// file)`, sorted.
#[cfg(unix)]
fn rows_of(page: &serde_json::Value) -> Vec<String> {
    let mut rows: Vec<String> = page["changes"]["items"]
        .as_array()
        .unwrap_or_else(|| panic!("changes: {page}"))
        .iter()
        .map(|c| {
            format!(
                "{} {} {}",
                c["name"].as_str().unwrap_or("?"),
                c["change_type"].as_str().unwrap_or("?"),
                c["file"].as_str().unwrap_or("?")
            )
        })
        .collect();
    rows.sort_unstable();
    rows
}

/// `--path` analyses the changed files its git pathspecs match, and the
/// answer counts the changed files it leaves out, so a part of a diff never
/// reads as the whole of it: `changed_files_count` and every list but the
/// excluded count speak for the matched files alone. A directory, a glob,
/// an exclusion and a deleted file each select as git selects them.
#[cfg(unix)]
#[test]
fn a_path_confines_the_diff_and_counts_the_files_it_leaves_out() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    for package in ["pkg/a", "pkg/b", "pkg/c"] {
        std::fs::create_dir_all(repo.join(package)).unwrap();
    }
    std::fs::write(repo.join("pkg/a/m.py"), "def one():\n    return 1\n").unwrap();
    std::fs::write(repo.join("pkg/b/n.py"), "def three():\n    return 3\n").unwrap();
    std::fs::write(repo.join("pkg/b/gone.py"), "def retired():\n    return 0\n").unwrap();
    std::fs::write(repo.join("pkg/c/k.py"), "def still():\n    return 5\n").unwrap();
    std::fs::write(repo.join("README.md"), "# Title\n").unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "base"]);
    std::fs::write(repo.join("pkg/a/m.py"), "def one():\n    return 10\n").unwrap();
    std::fs::write(repo.join("pkg/b/n.py"), "def three():\n    return 30\n").unwrap();
    git(repo, &["rm", "-q", "pkg/b/gone.py"]);
    std::fs::write(repo.join("README.md"), "# Title\n\nMore.\n").unwrap();
    std::fs::write(repo.join("pkg/a/draft.py"), "def draft():\n    pass\n").unwrap();
    std::fs::write(repo.join("pkg/b/draft.py"), "def draft():\n    pass\n").unwrap();

    let whole = json_ok(repo, &["--deterministic", "diff-impact"]);
    assert_eq!(whole["changed_files_count"], 4, "{whole}");
    assert!(
        whole["excluded_files_count"].is_null(),
        "nothing is left out without --path: {whole}"
    );

    let package = json_ok(repo, &["--deterministic", "diff-impact", "--path", "pkg/a"]);
    assert_eq!(rows_of(&package), ["one modified pkg/a/m.py"], "{package}");
    assert_eq!(package["changed_files_count"], 1, "{package}");
    assert_eq!(package["excluded_files_count"], 3, "{package}");
    assert!(package["unmeasured_files"].is_null(), "{package}");
    let hints: Vec<&str> = package["hints"]
        .as_array()
        .unwrap_or_else(|| panic!("hints: {package}"))
        .iter()
        .filter_map(|h| h.as_str())
        .collect();
    assert!(
        hints
            .iter()
            .any(|h| h.contains("--path leaves out 3 of the 4 files")),
        "{package}"
    );
    let untracked = hints
        .iter()
        .find(|h| h.starts_with("Untracked files"))
        .unwrap_or_else(|| panic!("untracked: {package}"));
    assert!(
        untracked.contains("pkg/a/draft.py") && !untracked.contains("pkg/b/draft.py"),
        "only the untracked files under the path are named: {package}"
    );

    for (paths, rows, changed, excluded) in [
        (
            &["--path", "pkg/b/gone.py"][..],
            &["retired deleted pkg/b/gone.py"][..],
            1,
            3,
        ),
        (
            &["--path", "*.py"],
            &[
                "one modified pkg/a/m.py",
                "retired deleted pkg/b/gone.py",
                "three modified pkg/b/n.py",
            ],
            3,
            1,
        ),
        (&["--path", ":!pkg/b"], &["one modified pkg/a/m.py"], 2, 2),
        (&["-p", "pkg/c"], &[], 0, 4),
    ] {
        let page = json_ok(
            repo,
            &[&["--deterministic", "diff-impact"][..], paths].concat(),
        );
        assert_eq!(rows_of(&page), rows, "{paths:?}: {page}");
        assert_eq!(page["changed_files_count"], changed, "{paths:?}: {page}");
        assert_eq!(page["excluded_files_count"], excluded, "{paths:?}: {page}");
    }

    let documented = json_ok(
        repo,
        &[
            "--deterministic",
            "diff-impact",
            "--path",
            "pkg/a",
            "--path",
            "README.md",
        ],
    );
    assert_eq!(documented["changed_files_count"], 2, "{documented}");
    assert_eq!(
        documented["unmeasured_files"],
        serde_json::json!(["README.md"]),
        "{documented}"
    );

    let all = json_ok(repo, &["--deterministic", "diff-impact", "--path", "."]);
    assert_eq!(all["excluded_files_count"], 0, "{all}");
    assert!(
        !all["hints"].as_array().is_some_and(|hints| hints
            .iter()
            .any(|h| h.as_str().is_some_and(|h| h.contains("--path leaves out")))),
        "a path that leaves nothing out says nothing about it: {all}"
    );

    // Measuring the staging area, the pathspecs are matched against it: a
    // change staged and then undone on disk is in the staged diff alone.
    std::fs::write(repo.join("pkg/c/k.py"), "def still():\n    return 50\n").unwrap();
    git(repo, &["add", "pkg/c/k.py"]);
    std::fs::write(repo.join("pkg/c/k.py"), "def still():\n    return 5\n").unwrap();
    let staged = json_ok(
        repo,
        &[
            "--deterministic",
            "diff-impact",
            "--staged",
            "--path",
            "pkg/c",
        ],
    );
    assert_eq!(staged["changed_files_count"], 1, "{staged}");
    assert_eq!(
        staged["excluded_files_count"], 1,
        "the staged removal of gone.py: {staged}"
    );
}

/// git detects a rename only between the paths a diff compares, so a diff
/// confined to a pathspec reads a file moved into it as added and one moved
/// out of it as deleted. The renames are those of the whole diff: either
/// path of a rename puts it under `--path`, and its rows are the rows the
/// whole diff gives it. A directory the change removed is a path it names.
#[cfg(unix)]
#[test]
fn a_rename_across_a_path_is_measured_as_the_rename_it_is() {
    let functions = |names: &[&str]| {
        names
            .iter()
            .map(|name| format!("def {name}():\n    return 1\n\n\n"))
            .collect::<String>()
    };
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    std::fs::create_dir(repo.join("old")).unwrap();
    std::fs::write(
        repo.join("old/m.py"),
        functions(&["keep", "gone", "e1", "e2", "e3", "edit"]),
    )
    .unwrap();
    std::fs::write(repo.join("top.py"), functions(&["elsewhere"])).unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "base"]);
    std::fs::create_dir(repo.join("new")).unwrap();
    git(repo, &["mv", "old/m.py", "new/m.py"]);
    std::fs::write(
        repo.join("new/m.py"),
        functions(&["keep", "e1", "e2", "e3", "edit"])
            .replace("def edit():\n    return 1", "def edit():\n    return 30"),
    )
    .unwrap();
    std::fs::write(
        repo.join("top.py"),
        functions(&["elsewhere"]).replace("return 1", "return 2"),
    )
    .unwrap();
    git(repo, &["add", "-A"]);
    // The directory the move emptied is gone from disk as from the index.
    std::fs::remove_dir(repo.join("old")).unwrap();

    let moved: Vec<String> = rows_of(&json_ok(repo, &["--deterministic", "diff-impact"]))
        .into_iter()
        .filter(|row| !row.ends_with(" top.py"))
        .collect();
    for row in ["edit modified new/m.py", "gone deleted old/m.py"] {
        assert!(moved.iter().any(|r| r == row), "{row} in {moved:#?}");
    }
    for path in ["new", "old", "new/m.py", "old/m.py"] {
        let page = json_ok(repo, &["--deterministic", "diff-impact", "--path", path]);
        assert_eq!(rows_of(&page), moved, "--path {path}: {page}");
        assert_eq!(page["changed_files_count"], 1, "--path {path}: {page}");
        assert_eq!(page["excluded_files_count"], 1, "--path {path}: {page}");
    }
}

/// A pathspec that names nothing git knows in the project is refused, so a
/// mistyped path does not read as one whose files did not change, and a
/// path outside the project is refused as `search --path` refuses one.
#[cfg(unix)]
#[test]
fn a_path_that_names_nothing_in_the_project_is_refused() {
    let repo = repo_with_a_deleted_function();
    let repo = repo.path();
    std::fs::write(repo.join("draft.py"), "x = 0\n").unwrap();
    for (dir, args, code, named) in [
        (
            repo,
            &["--path", "pkg", "--path", "pgk"][..],
            "not_found",
            "pgk",
        ),
        (repo, &["--path", "draft.py"], "not_found", "draft.py"),
        (repo, &["--path", "/"], "invalid_argument", "/"),
        (
            &repo.join("pkg"),
            &["--path", "../top.py"],
            "invalid_argument",
            "../top.py",
        ),
    ] {
        let out = run_in(
            dir,
            &[&["--deterministic", "diff-impact", "HEAD~1"][..], args].concat(),
        );
        assert!(!out.status.success(), "{args:?}");
        let refused: serde_json::Value = common::parse_response(&out.stdout).unwrap();
        assert_eq!(refused["error"]["code"], code, "{args:?}: {refused}");
        assert!(
            refused["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains(named)),
            "{args:?}: {refused}"
        );
    }
    let out = run_in(
        repo,
        &[
            "--deterministic",
            "diff-impact",
            "--path",
            "pkg",
            "--path",
            "pgk",
        ],
    );
    let refused: serde_json::Value = common::parse_response(&out.stdout).unwrap();
    assert!(
        refused["error"]["message"]
            .as_str()
            .is_some_and(|message| !message.contains("pkg")),
        "a path that matches is not named among those that do not: {refused}"
    );
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// An answer is ranked before it is cut, so a small limit returns the best
/// matches rather than whichever ones the scan met first: the ranking demotes
/// test files, and below a cut a demotion is a removal.
#[test]
fn a_short_answer_holds_the_best_matches_not_the_first_met() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("tests")).unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    // Bare `handler` at the top of each test file: the same textual relevance
    // as the production method and a shorter symbol path.
    for n in 0..6 {
        std::fs::write(
            dir.path().join(format!("tests/test_{n}.py")),
            "def handler():\n    pass\n",
        )
        .unwrap();
    }
    std::fs::write(
        dir.path().join("src/api.py"),
        "class RequestDispatcher:\n    def handler(self):\n        pass\n",
    )
    .unwrap();

    let short = json_ok(
        dir.path(),
        &[
            "search",
            "symbols",
            "handler",
            "--limit",
            "2",
            "--deterministic",
        ],
    );
    let files: Vec<&str> = short["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|i| i["file"].as_str())
        .collect();
    assert_eq!(files.len(), 2, "the limit admits two rows: {short}");
    assert!(
        files[0].starts_with("src/"),
        "the ranking leads with the production declaration: {short}"
    );

    let whole = json_ok(
        dir.path(),
        &[
            "search",
            "symbols",
            "handler",
            "--limit",
            "50",
            "--deterministic",
        ],
    );
    let head: Vec<&str> = whole["items"]
        .as_array()
        .expect("items")
        .iter()
        .take(2)
        .filter_map(|i| i["file"].as_str())
        .collect();
    assert_eq!(
        files, head,
        "a limit bounds the answer; it does not change which matches lead it: {whole}"
    );
}

#[cfg(unix)]
#[test]
fn an_unknown_kind_is_refused_before_any_source_is_consulted() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("lib.rs"), "fn probe() {}\n").unwrap();
    for args in [
        &[
            "search", "symbols", "Probe", "--kind", "nonsense", "--lang", "rust",
        ][..],
        &[
            "search", "symbols", "*Probe*", "--kind", "nonsense", "--lang", "rust",
        ],
        &[
            "search",
            "symbols",
            "Probe",
            "--workspace-symbols",
            "--kind",
            "nonsense",
        ],
        &["symbols", "lib.rs", "--kind", "function,nonsense"],
        &["symbols", "lib.rs", "--exclude", "nonsense"],
    ] {
        let out = run_in(dir.path(), args);
        assert!(!out.status.success(), "{args:?}");
        let response: serde_json::Value = common::parse_response(&out.stdout).unwrap();
        assert_eq!(response["error"]["code"], "invalid_argument", "{response}");
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap()
                .contains("nonsense")
        );
        assert!(
            response["error"]["hint"]
                .as_str()
                .unwrap()
                .contains("function")
        );
    }
}

#[cfg(unix)]
#[test]
fn a_symbol_search_filters_canonical_and_alias_kinds() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("lib.rs"),
        "pub fn ProbeHandler() {}\npub trait ProbeInterface {}\n",
    )
    .unwrap();
    for query in ["Probe", "*Probe*"] {
        for (kind, expected) in [("function", "ProbeHandler"), ("trait", "ProbeInterface")] {
            let response = json_ok(
                dir.path(),
                &["search", "symbols", query, "--kind", kind, "--lang", "rust"],
            );
            assert_eq!(response["count"], 1, "{response}");
            assert_eq!(response["items"][0]["name"], expected, "{response}");
        }
    }
}

/// A row's published relevance is the value that ordered it, so a caller can
/// cut a tail by number instead of guessing where the answer stops being
/// good. Two numbers — one deciding the order, another printed beside it —
/// let a threshold discard the very rows it was meant to keep.
#[test]
fn a_symbol_answer_publishes_the_relevance_it_was_ordered_by() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("tests")).unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(
        dir.path().join("src/settings.py"),
        "config = {}\n\n\nclass ConfigLoader:\n    def load(self):\n        pass\n",
    )
    .unwrap();

    let page = json_ok(
        dir.path(),
        &[
            "search",
            "symbols",
            "config",
            "--lang",
            "python",
            "--deterministic",
        ],
    );
    let leading = page["items"][0]["name"].as_str().unwrap_or_default();
    assert_eq!(
        leading, "config",
        "exact identifiers precede broader names: {page}"
    );
    let scores: Vec<f64> = page["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|i| i["score"].as_f64())
        .collect();
    assert!(
        scores.len() >= 2,
        "the fixture matches several rows: {page}"
    );
    assert!(
        scores.windows(2).all(|w| w[0] >= w[1]),
        "the published relevance must not climb as the answer descends: {page}"
    );
}

/// `map` answers orientation questions — what a project's entrypoints are,
/// what a directory holds, what sits beside a file — and each is a list the
/// `--limit` cuts. A list that reports only what survived reads as the whole
/// set, and the cut is invisible precisely when it matters: the reader who
/// would have raised the limit is the one who cannot tell there is more.
#[cfg(unix)]
#[test]
fn a_map_list_says_how_much_the_limit_cut_from_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for i in 0..15 {
        let pkg = root.join(format!("pkg_{i:02}"));
        std::fs::create_dir(&pkg).unwrap();
        std::fs::write(pkg.join("__main__.py"), "def run():\n    return 1\n").unwrap();
    }
    let flat = root.join("flat");
    std::fs::create_dir(&flat).unwrap();
    for i in 0..20 {
        std::fs::write(flat.join(format!("f_{i:02}.py")), "VALUE = 1\n").unwrap();
    }

    let summary = json_ok(
        root,
        &["--format", "compact", "map", "summary", "--limit", "5"],
    );
    assert_eq!(summary["entrypoints"]["count"], 15, "{summary}");
    assert_eq!(summary["entrypoints"]["showing"], 5, "{summary}");
    assert_eq!(summary["entrypoints"]["truncated"], true, "{summary}");
    assert_eq!(summary["top_directories"]["count"], 16, "{summary}");
    assert_eq!(summary["top_directories"]["showing"], 5, "{summary}");

    let file = json_ok(
        root,
        &["--format", "compact", "map", "file", "flat/f_00.py"],
    );
    assert_eq!(file["siblings"]["count"], 19, "{file}");
    assert_eq!(file["siblings"]["showing"], 8, "{file}");
}

/// A workspace's packages are what its manifests list, each a row of its
/// own: a workspace under one directory is otherwise one `top_directories`
/// row holding all of them.
#[cfg(unix)]
#[test]
fn map_summary_lists_the_packages_workspace_manifests_declare() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let write = |path: &str, content: &str| {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    };
    let packages = |summary: &serde_json::Value| {
        summary["packages"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|package| {
                format!(
                    "{} {} {} {}",
                    package["path"].as_str().unwrap(),
                    package["name"].as_str().unwrap_or("-"),
                    package["manifest"].as_str().unwrap(),
                    package["file_count"]
                )
            })
            .collect::<Vec<_>>()
    };

    // No workspace manifest: no packages row at all, rather than an empty
    // list that would read as a workspace of none.
    write("Cargo.toml", "[package]\nname = \"solo\"\n");
    write("src/lib.rs", "pub fn f() {}\n");
    let solo = json_ok(root, &["--deterministic", "map", "summary"]);
    assert!(solo.get("packages").is_none(), "{solo}");

    write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"crates/skip\"]\n",
    );
    std::fs::remove_file(root.join("src/lib.rs")).unwrap();
    write("crates/a/Cargo.toml", "[package]\nname = \"crate-a\"\n");
    write("crates/a/src/lib.rs", "pub fn a() {}\n");
    write("crates/a/src/extra.rs", "pub fn x() {}\n");
    write("crates/skip/Cargo.toml", "[package]\nname = \"skipped\"\n");
    write("crates/skip/src/lib.rs", "pub fn s() {}\n");
    write(
        "crates/a/tests/fixture/Cargo.toml",
        "[workspace]\nmembers = [\"*\"]\n",
    );

    // A flow sequence over several lines, which a line reading takes for
    // no packages at all.
    write(
        "pnpm-workspace.yaml",
        "packages: [\n  'web/*',\n  '!web/old'\n  ]\n",
    );
    write("package.json", "{\"private\": true}\n");
    write("web/app/package.json", "{\"name\": \"@acme/app\"}\n");
    write("web/app/index.ts", "export const a = 1;\n");
    write("web/old/package.json", "{\"name\": \"old\"}\n");

    write(
        "py/pyproject.toml",
        "[project]\nname = \"py-root\"\n[tool.uv.workspace]\nmembers = [\"libs/*\"]\n",
    );
    write("py/libs/one/pyproject.toml", "[project]\nname = \"one\"\n");
    write("py/libs/one/src/one/__init__.py", "");
    write("py/tool.py", "X = 1\n");

    write("go.work", "go 1.22\n\nuse (\n\t`./svc` // the service\n)\n");
    write("svc/go.mod", "module example.com/svc\n");
    write("svc/main.go", "package main\n\nfunc main() {}\n");

    let summary = json_ok(root, &["--deterministic", "map", "summary"]);
    assert_eq!(
        packages(&summary),
        [
            "crates/a crate-a Cargo.toml 2",
            "py py-root pyproject.toml 1",
            "py/libs/one one pyproject.toml 1",
            "svc example.com/svc go.mod 1",
            "web/app @acme/app package.json 1",
        ],
        "{summary}"
    );

    // A manifest that does not parse is named, not taken for no workspace.
    let says = |summary: &serde_json::Value, opening: &str| {
        summary["hints"].as_array().is_some_and(|hints| {
            hints
                .iter()
                .any(|hint| hint.as_str().is_some_and(|hint| hint.starts_with(opening)))
        })
    };
    write("Cargo.toml", "[workspace\n");
    let broken = json_ok(root, &["--deterministic", "map", "summary"]);
    assert!(says(&broken, "Cargo.toml could not be parsed"), "{broken}");
    write("go.work", "go 1.22\n\nuse (\n\t./svc\n");
    let broken = json_ok(root, &["--deterministic", "map", "summary"]);
    assert!(says(&broken, "go.work could not be parsed"), "{broken}");

    // A flow sequence closed at the margin, which pnpm reads.
    let pnpm = tempfile::tempdir().unwrap();
    std::fs::write(pnpm.path().join("package.json"), "{\"name\": \"root\"}\n").unwrap();
    std::fs::create_dir_all(pnpm.path().join("packages/a")).unwrap();
    std::fs::write(
        pnpm.path().join("packages/a/package.json"),
        "{\"name\": \"@x/a\"}\n",
    )
    .unwrap();
    std::fs::write(
        pnpm.path().join("pnpm-workspace.yaml"),
        "packages: [\n  \"packages/*\"\n]\n",
    )
    .unwrap();
    let listed = json_ok(pnpm.path(), &["--deterministic", "map", "summary"]);
    assert_eq!(
        packages(&listed),
        [". root package.json 0", "packages/a @x/a package.json 0"],
        "{listed}"
    );

    // A pnpm-workspace.yaml declares a workspace whether or not it parses:
    // its root is still a package, and what it lists is said to be unread.
    std::fs::write(
        pnpm.path().join("pnpm-workspace.yaml"),
        "packages:\n\t- \"packages/*\"\n",
    )
    .unwrap();
    let broken = json_ok(pnpm.path(), &["--deterministic", "map", "summary"]);
    assert!(
        says(
            &broken,
            "pnpm-workspace.yaml could not be parsed (tabs disallowed within this context \
             (block indentation) at line 2, column 2), so what it declares is not listed."
        ),
        "{broken}"
    );
    assert_eq!(broken["packages"]["items"][0]["name"], "root", "{broken}");
}

/// An entrypoint is what a manifest or the language's build declares one —
/// a Cargo target, a Python script or `__main__.py`, a `package.json` `bin`
/// or `main`, a Go `main` package — never a file whose name looks like one.
#[cfg(unix)]
#[test]
fn map_summary_lists_the_entrypoints_manifests_declare() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let write = |path: &str, content: &str| {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    };
    write(
        "Cargo.toml",
        "[package]\nname = \"my-tool\"\n\n[[bin]]\nname = \"extra\"\npath = \"tools/extra.rs\"\n",
    );
    write("src/lib.rs", "pub fn f() {}\n");
    write("src/main.rs", "fn main() {}\n");
    write("src/bin/helper.rs", "fn main() {}\n");
    write("tools/extra.rs", "fn main() {}\n");
    write(
        "py/pyproject.toml",
        "[project]\nname = \"py\"\n[project.scripts]\nrun-py = \"py_app.cli:main\"\n\
         gone = \"py_app.missing:main\"\n",
    );
    write("py/src/py_app/__init__.py", "");
    write("py/src/py_app/cli.py", "def main(): pass\n");
    write("py/src/py_app/__main__.py", "");
    write(
        "js/package.json",
        "{\"name\": \"@acme/js\", \"main\": \"./lib/index.js\", \"bin\": {\"js-run\": \"bin/run.js\"}}\n",
    );
    write("js/lib/index.js", "module.exports = 1;\n");
    write("js/bin/run.js", "require('../lib');\n");
    write("cmd/serve/main.go", "package main\n\nfunc main() {}\n");
    write("internal/main.go", "package internal\n");
    // Names that look like a start and are declared as none.
    write("app.py", "app = 1\n");
    write("web/server.ts", "export const s = 1;\n");

    let summary = json_ok(
        root,
        &["--deterministic", "map", "summary", "--limit", "20"],
    );
    let entrypoints: Vec<_> = summary["entrypoints"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            format!(
                "{} {} {}",
                entry["file"].as_str().unwrap(),
                entry["kind"].as_str().unwrap(),
                entry["name"].as_str().unwrap_or("-")
            )
        })
        .collect();
    assert_eq!(
        entrypoints,
        [
            "cmd/serve/main.go bin -",
            "js/bin/run.js bin js-run",
            "js/lib/index.js lib @acme/js",
            "py/src/py_app/__main__.py main_module py_app",
            "py/src/py_app/cli.py script run-py",
            "src/bin/helper.rs bin helper",
            "src/lib.rs lib my_tool",
            "src/main.rs bin my-tool",
            "tools/extra.rs bin extra",
        ],
        "{summary}"
    );
    // A declaration naming no file is said, not dropped.
    assert!(
        summary["hints"][0]
            .as_str()
            .is_some_and(|hint| hint.contains("py/pyproject.toml script gone")),
        "{summary}"
    );
}

/// `map file` names a file's tests by evidence: an import naming it, its
/// package's build, a region its language compiles only under test. A file
/// sharing its name is none of those — in a workspace several packages hold
/// a `deadline.py`, and listing their tests beside this one's reads as
/// "related" while it is not.
#[cfg(unix)]
#[test]
fn map_file_names_the_tests_that_import_a_file_and_no_namesake() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let write = |path: &str, content: &str| {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    };
    write("core/src/app/__init__.py", "");
    write("core/src/app/deadline.py", "LIMIT = 1\n");
    write("other/src/other/__init__.py", "");
    write("other/src/other/deadline.py", "LIMIT = 2\n");
    write("tests/__init__.py", "");
    write(
        "tests/test_budget.py",
        "def test_limit():\n    from app.deadline import LIMIT\n    assert LIMIT\n",
    );
    write("tests/test_submodule.py", "from app import deadline\n");
    write("tests/test_relative.py", "from .helpers import deadline\n");
    write("tests/helpers/__init__.py", "");
    write("tests/helpers/deadline.py", "");
    write("tests/test_other.py", "from other.deadline import LIMIT\n");
    // Spelled in a comment and a string, and sharing the file's name: no import.
    write(
        "tests/test_deadline.py",
        "# app.deadline\nTEXT = \"from app.deadline import LIMIT\"\n",
    );

    write("web/src/util.ts", "export const u = 1;\n");
    write("web/src/util.test.ts", "import { u } from './util';\n");
    write(
        "web/test/other.test.ts",
        "import { u } from '../src/util.js';\n",
    );
    write("web/test/alias.test.ts", "import { u } from '@app/util';\n");

    write("go.mod", "module example.com/m\n\ngo 1.22\n");
    write("store/store.go", "package store\n");
    write("store/store_test.go", "package store\n");
    write(
        "api/api_test.go",
        "package api\n\nimport \"example.com/m/store\"\n",
    );
    write(
        "api/other_test.go",
        "package api\n\nimport \"example.com/m/storex\"\n",
    );

    write(
        "src/main/java/com/x/Foo.java",
        "package com.x;\npublic class Foo {}\n",
    );
    write(
        "src/test/java/com/y/BarTest.java",
        "package com.y;\nimport com.x.Foo;\nclass BarTest {}\n",
    );
    write(
        "src/test/java/com/y/BazTest.java",
        "package com.y;\nimport com.x.Foobar;\nclass BazTest {}\n",
    );

    write(
        "src/lib.rs",
        "pub fn f() {}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {}\n}\n",
    );
    write("lib/a.rb", "def a; end\n");

    // A pubspec read as YAML, here a flow mapping no line of which starts
    // with `name:`.
    write(
        "dart/pubspec.yaml",
        "{name: dart_pkg, environment: {sdk: '>=3.0.0 <4.0.0'}}\n",
    );
    write("dart/lib/src/util.dart", "int util() => 1;\n");
    write(
        "dart/test/util_test.dart",
        "import 'package:dart_pkg/src/util.dart';\n",
    );
    // A go.mod that does not read is said, not taken for no module.
    write("broken/go.mod", "module \"example.com/broken\n");
    write("broken/b.go", "package broken\n");
    write("broken/b_test.go", "package broken\n");

    let tests = |file: &str| {
        let value = json_ok(root, &["--deterministic", "map", "file", file]);
        let tests = value["tests"].clone();
        assert!(tests["hints"][0].is_string(), "{value}");
        tests["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                let mut row = format!(
                    "{} {}",
                    item["file"].as_str().unwrap(),
                    item["evidence"].as_str().unwrap()
                );
                if let Some(line) = item["line"].as_u64() {
                    row.push_str(&format!(" {line}-{}", item["end_line"]));
                }
                row
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        tests("core/src/app/deadline.py"),
        [
            "tests/test_budget.py imports",
            "tests/test_submodule.py imports"
        ]
    );
    assert_eq!(
        tests("other/src/other/deadline.py"),
        ["tests/test_other.py imports"]
    );
    assert_eq!(
        tests("tests/helpers/deadline.py"),
        ["tests/test_relative.py imports"]
    );
    assert_eq!(
        tests("web/src/util.ts"),
        [
            "web/src/util.test.ts imports",
            "web/test/other.test.ts imports"
        ]
    );
    assert_eq!(
        tests("store/store.go"),
        [
            "store/store_test.go same_package",
            "api/api_test.go imports_package"
        ]
    );
    assert_eq!(
        tests("src/main/java/com/x/Foo.java"),
        ["src/test/java/com/y/BarTest.java imports"]
    );
    assert_eq!(tests("src/lib.rs"), ["src/lib.rs test_region 3-7"]);
    assert_eq!(
        tests("dart/lib/src/util.dart"),
        ["dart/test/util_test.dart imports"]
    );
    assert_eq!(tests("broken/b.go"), ["broken/b_test.go same_package"]);
    let broken = json_ok(root, &["--deterministic", "map", "file", "broken/b.go"]);
    assert!(
        broken["tests"]["hints"]
            .as_array()
            .unwrap()
            .iter()
            .any(|hint| hint
                .as_str()
                .is_some_and(|hint| hint.starts_with("broken/go.mod could not be read"))),
        "{broken}"
    );

    // A language no reading covers says so, rather than "no tests".
    let ruby = json_ok(root, &["--deterministic", "map", "file", "lib/a.rb"]);
    assert_eq!(ruby["tests"]["error"]["code"], "unsupported", "{ruby}");
}

#[cfg(unix)]
#[test]
fn doctor_server_env_preserves_json_shape() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("fake-ls");
    std::fs::write(
        &bin,
        r#"#!/bin/sh
[ "$NODE_OPTIONS" = --max-old-space-size=2048 ] || exit 1
case "$1" in
  version|--version) echo 'fake-ls 1.0'; exit 0 ;;
esac
IFS= read -r _
body='{"jsonrpc":"2.0","id":1,"result":{"capabilities":{}}}'
printf 'Content-Length: %s\r\n\r\n%s' "${#body}" "$body"
exec cat > /dev/null
"#,
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::create_dir(dir.path().join(".symora")).unwrap();
    std::fs::write(
        dir.path().join(".symora/config.toml"),
        format!(
            "[lsp.servers.go]\ncommand = {:?}\nargs = []\nenv = {{ NODE_OPTIONS = \"--max-old-space-size=2048\" }}\n",
            bin.to_str().unwrap()
        ),
    )
    .unwrap();
    let out = symora()
        .args(["--format", "compact", "doctor", "go"])
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("HOME", dir.path())
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value = common::parse_response(&out.stdout).unwrap();
    assert!(json.get("error").is_none(), "{json}");
    assert!(json.get("config_errors").is_none(), "{json}");
    assert_eq!(json["summary"]["serving"], 1);
    let row = &json["languages"][0];
    assert_eq!(row["installed"], true);
    assert_eq!(row["serves"], true);
    assert_eq!(row["version"], "fake-ls 1.0");
    assert_eq!(row["source"], "config");
    let mut keys: Vec<_> = row
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "command",
            "installed",
            "language",
            "pattern_edit",
            "server",
            "serves",
            "source",
            "symbol_extraction",
            "tier",
            "version"
        ]
    );
}

/// An agent reads a usage error from stdout and never sees clap's prose, so
/// the JSON carries what clap said: what is wrong, with the arguments it
/// names, and how the command is used.
#[test]
fn a_usage_error_names_what_is_wrong_and_how_the_command_is_used() {
    let refused = |args: &[&str]| {
        let out = run(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let field = |name: &str| json["error"][name].as_str().unwrap_or_default().to_string();
        (field("message"), field("hint"))
    };

    let (message, hint) = refused(&["symbols"]);
    assert_eq!(
        message,
        "the following required arguments were not provided: <FILE>"
    );
    assert!(hint.starts_with("Usage: symora symbols <FILE>."), "{hint}");

    let (message, hint) = refused(&["symbolz"]);
    assert_eq!(message, "unrecognized subcommand 'symbolz'");
    assert!(hint.contains("'symbols'"), "{hint}");
}

#[test]
#[cfg(unix)]
fn a_rename_is_refused_where_its_source_changed_during_the_request() {
    if Command::new("python3").arg("--version").output().is_err() {
        eprintln!("rename protocol fixture requires python3");
        return;
    }
    for mutate in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("main.go");
        std::fs::write(&source, "abc()\n").unwrap();
        std::fs::write(
            root.path().join("go.mod"),
            "module example.com/fixture\n\ngo 1.25\n",
        )
        .unwrap();
        std::fs::create_dir(root.path().join(".symora")).unwrap();
        let server = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/lsp/scripted_server.py");
        let config = serde_json::json!({"lsp": {"servers": {"go": {"command": "python3", "args": [server.to_str().unwrap(), source.to_str().unwrap(), if mutate { "mutate" } else { "keep" }]}}}});
        let config: symora::models::config::SymoraConfig = serde_json::from_value(config).unwrap();
        std::fs::write(
            root.path().join(".symora/config.toml"),
            toml::to_string(&config).unwrap(),
        )
        .unwrap();
        let output = run_in(
            root.path(),
            &["rename", "main.go:1:1", "renamed", "--accept-unconfirmed"],
        );
        let payload: serde_json::Value = common::parse_response(&output.stdout).unwrap();
        if mutate {
            assert!(!output.status.success(), "{payload}");
            assert_eq!(payload["error"]["code"], "cancelled", "{payload}");
            assert_eq!(std::fs::read_to_string(&source).unwrap(), "prefixabc()\n");
        } else {
            assert!(output.status.success(), "{payload}");
            assert_eq!(std::fs::read_to_string(&source).unwrap(), "renamed()\n");
        }
    }
}

/// A server that rejects an implementation lookup as MethodNotFound, under a
/// language the static table lists as supporting it, is reported like any
/// other unsupported feature: the server and the feature named, with the
/// table's alternative as the hint, not a bare JSON-RPC error.
#[test]
#[cfg(unix)]
fn an_implementation_lookup_the_server_does_not_implement_is_unsupported() {
    if Command::new("python3").arg("--version").output().is_err() {
        eprintln!("method-not-found protocol fixture requires python3");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("main.go");
    std::fs::write(&source, "package main\ntype Shape interface{}\n").unwrap();
    std::fs::write(
        root.path().join("go.mod"),
        "module example.com/fixture\n\ngo 1.25\n",
    )
    .unwrap();
    std::fs::create_dir(root.path().join(".symora")).unwrap();
    let server = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/lsp/scripted_server.py");
    let config = serde_json::json!({"lsp": {"servers": {"go": {
        "command": "python3", "args": [server, source, "method-not-found"]
    }}}});
    std::fs::write(
        root.path().join(".symora/config.toml"),
        toml::to_string(&config).unwrap(),
    )
    .unwrap();
    let output = run_in(root.path(), &["implementations", "main.go:2:6"]);
    let payload: serde_json::Value = common::parse_response(&output.stdout).unwrap();
    assert!(!output.status.success(), "{payload}");
    assert_eq!(payload["error"]["code"], "unsupported", "{payload}");
    let message = payload["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("does not support 'find implementations'"),
        "{payload}"
    );
    let suggestion = symora::infra::lsp::get_alternative_suggestion(
        symora::models::symbol::Language::Go,
        symora::infra::lsp::LspFeature::FindImplementations,
    );
    assert_eq!(payload["error"]["hint"], suggestion, "{payload}");
}

/// What a language server started stops with it when a command run without
/// the daemon ends: when it answers, when it reports a failure, and when a
/// hangup stops it; and one it started in a session of its own, which only
/// the server can stop, stops as the server is asked to exit, by a command
/// or by a daemon a signal stops.
#[test]
#[cfg(unix)]
fn a_command_stops_what_its_language_server_started() {
    use serde_json::json;
    use std::path::Path;
    use std::time::{Duration, Instant};

    if Command::new("python3").arg("--version").output().is_err() {
        eprintln!("protocol fixtures require python3");
        return;
    }
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/lsp");
    // The server runs through a launcher that first starts a `sleep` and
    // records its pid in `helper.pid`: `sh` in the server's own group, or
    // Python in a session of its own, which it stops once the server exits.
    let in_group = [
        "sh",
        "-c",
        "sleep 60 & echo $! > \"$1\"; shift; exec python3 \"$@\"",
        "sh",
    ];
    let in_session = [
        "python3",
        "-c",
        "import subprocess, sys\n\
         helper = subprocess.Popen(['sleep', '60'], start_new_session=True)\n\
         open(sys.argv[1], 'w').write(str(helper.pid))\n\
         code = subprocess.call([sys.executable] + sys.argv[2:])\n\
         helper.kill()\n\
         sys.exit(code)",
    ];
    let served = |launcher: &[&str],
                  server: &str,
                  args: &dyn Fn(&Path) -> Vec<serde_json::Value>| {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("main.go"), "abc()\n").unwrap();
        std::fs::write(
            root.path().join("go.mod"),
            "module example.com/fixture\n\ngo 1.25\n",
        )
        .unwrap();
        std::fs::create_dir(root.path().join(".symora")).unwrap();
        let mut argv: Vec<serde_json::Value> = launcher[1..].iter().map(|arg| json!(arg)).collect();
        argv.push(json!(root.path().join("helper.pid")));
        argv.push(json!(fixtures.join(server)));
        argv.extend(args(root.path()));
        let config = json!({"lsp": {"servers": {"go": {"command": launcher[0], "args": argv}}}});
        std::fs::write(
            root.path().join(".symora/config.toml"),
            toml::to_string(&config).unwrap(),
        )
        .unwrap();
        root
    };
    let pid_in = |file: &Path| -> libc::pid_t {
        std::fs::read_to_string(file)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    };
    // SAFETY: signal 0 only asks whether the process exists.
    let alive = |pid: libc::pid_t| unsafe { libc::kill(pid, 0) } == 0;
    let stops = |pid: libc::pid_t| {
        let deadline = Instant::now() + progress::wait();
        while alive(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let outlived = alive(pid);
        if outlived {
            // SAFETY: the pid is a process this test's fixture started.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        !outlived
    };

    for (launcher, fails) in [
        (&in_group[..], false),
        (&in_group, true),
        (&in_session, false),
    ] {
        let root = served(launcher, "scripted_server.py", &|root| {
            vec![
                json!(root.join("main.go")),
                json!(if fails { "mutate" } else { "keep" }),
            ]
        });
        let output = symora()
            .args(["rename", "main.go:1:1", "renamed", "--accept-unconfirmed"])
            .args(["--format", "compact"])
            .current_dir(root.path())
            .output()
            .unwrap();
        let stopped = stops(pid_in(&root.path().join("helper.pid")));
        let payload: serde_json::Value = common::parse_response(&output.stdout).unwrap();
        assert_eq!(output.status.success(), !fails, "{payload}");
        assert!(stopped, "the server's child outlived the command");
    }

    // A server held in `initialize` keeps the command running until a
    // hangup reaches it, or under `nohup`, which ignores hangups, a SIGTERM.
    let exits = |command: &mut std::process::Child, within: Duration| {
        let deadline = Instant::now() + within;
        while command.try_wait().unwrap().is_none() {
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    };
    for nohup in [false, true] {
        let root = served(&in_group, "configuration_server.py", &|root| {
            vec![json!(root.join("server.pid")), json!(root.join("never"))]
        });
        let mut command = symora();
        command
            .args(["hover", "main.go:1:1", "--format", "compact"])
            .current_dir(root.path())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if nohup {
            use std::os::unix::process::CommandExt;
            // SAFETY: `signal` is async-signal-safe, which `pre_exec` requires.
            unsafe {
                command.pre_exec(|| {
                    libc::signal(libc::SIGHUP, libc::SIG_IGN);
                    Ok(())
                });
            }
        }
        let mut command = command.spawn().unwrap();
        let server = root.path().join("server.pid");
        let deadline = Instant::now() + progress::wait();
        while !server.exists() && command.try_wait().unwrap().is_none() && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(server.exists(), "the server never recorded its pid");
        let (server, helper) = (pid_in(&server), pid_in(&root.path().join("helper.pid")));
        let pid = command.id() as libc::pid_t;
        // SAFETY: the pid is the command this test started.
        unsafe { libc::kill(pid, libc::SIGHUP) };
        // A command that ignores hangups has a second to show it, which a
        // passing run waits out; one that stops waits only for its exit.
        let hung_up = exits(
            &mut command,
            if nohup {
                Duration::from_secs(1)
            } else {
                progress::wait()
            },
        );
        if nohup {
            // SAFETY: as above.
            unsafe { libc::kill(pid, libc::SIGTERM) };
            exits(&mut command, progress::wait());
        }
        let _ = command.kill();
        let stopped = [stops(helper), stops(server)];
        assert_eq!(
            hung_up, !nohup,
            "a hangup stops the command unless it ignores hangups"
        );
        assert_eq!(
            stopped,
            [true, true],
            "the server or its child outlived the command"
        );
    }

    // The daemon runs a private copy of the binary under a home of its own,
    // so no daemon another run left behind answers.
    let home = tempfile::tempdir().unwrap();
    let exe = home.path().join("symora");
    assert!(
        Command::new("cp")
            .arg(SYMORA)
            .arg(&exe)
            .status()
            .unwrap()
            .success()
    );
    let root = served(&in_session, "scripted_server.py", &|root| {
        vec![json!(root.join("main.go")), json!("keep")]
    });
    let through_daemon = |args: &[&str]| {
        Command::new(&exe)
            .args(args)
            .args(["--format", "compact"])
            .current_dir(root.path())
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path())
            .env_remove("SYMORA_NO_DAEMON")
            .output()
            .unwrap()
    };
    let output = through_daemon(&["rename", "main.go:1:1", "renamed", "--accept-unconfirmed"]);
    let status: serde_json::Value =
        serde_json::from_slice(&through_daemon(&["daemon", "status"]).stdout).unwrap();
    assert_eq!(status["running"], true, "{status}");
    let daemon: libc::pid_t = status["pid"].as_u64().unwrap().try_into().unwrap();
    // SAFETY: the pid is the daemon this test's command started.
    unsafe { libc::kill(daemon, libc::SIGTERM) };
    let stopped = [
        stops(pid_in(&root.path().join("helper.pid"))),
        stops(daemon),
    ];
    let payload: serde_json::Value = common::parse_response(&output.stdout).unwrap();
    assert!(output.status.success(), "{payload}");
    assert_eq!(
        stopped,
        [true, true],
        "the server's child or the daemon outlived the signal"
    );
}

/// A language no grammar reads is listed by its server, which is asked only
/// about the files that spell the query: the scripted server lists `use()` in
/// whatever file it is asked about.
#[test]
#[cfg(unix)]
fn a_language_without_a_grammar_is_searched_through_its_server() {
    if !Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        eprintln!("outline protocol fixture requires python3");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    std::fs::write(dir.join("a.css"), "a { }\n.use { }\n").unwrap();
    std::fs::write(dir.join("b.css"), "a { }\n.other { }\n").unwrap();
    std::fs::write(dir.join("lib.rs"), "fn use_it() {}\n").unwrap();
    std::fs::create_dir(dir.join(".symora")).unwrap();
    let server = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/lsp/scripted_server.py");
    let config = |command: &str| {
        let config = serde_json::json!({"lsp": {"servers": {"css": {
            "command": command, "args": [server, dir.join("a.css"), "sourcekit-outline"]
        }}}});
        std::fs::write(
            dir.join(".symora/config.toml"),
            toml::to_string(&config).unwrap(),
        )
        .unwrap();
    };
    let found = |answer: &serde_json::Value| -> Vec<(String, String)> {
        answer["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                (
                    row["file"].as_str().unwrap().to_string(),
                    row["backend"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    };
    let row = |file: &str, backend: &str| (file.to_string(), backend.to_string());

    config("python3");
    let answer = json_ok(dir, &["search", "symbols", "use"]);
    let mut rows = found(&answer);
    rows.sort();
    assert_eq!(
        rows,
        [row("a.css", "document"), row("lib.rs", "ast")],
        "{answer}"
    );
    assert!(answer.get("coverage_gaps").is_none(), "{answer}");

    config("/nonexistent/css-language-server");
    let answer = json_ok(dir, &["search", "symbols", "use"]);
    assert_eq!(found(&answer), [row("lib.rs", "ast")], "{answer}");
    assert_eq!(
        answer["coverage_gaps"],
        serde_json::json!([{"language": "css", "reason": "server_not_installed"}]),
        "{answer}"
    );
    let answer = json_ok(dir, &["search", "symbols", "use_it"]);
    assert!(
        answer.get("coverage_gaps").is_none(),
        "no style sheet spells it, so none is missing from the answer: {answer}"
    );
}

/// A workspace search's answer is cut to its limit after the ranking every
/// symbol surface shares has ordered it, so the cut keeps the match the
/// answer leads with, not the one the server happened to list first.
#[test]
#[cfg(unix)]
fn a_workspace_search_cut_to_its_limit_keeps_the_match_the_ranking_leads_with() {
    if !Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        eprintln!("workspace-symbol protocol fixture requires python3");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let declaration = "package main\nfunc (s Svc) Go() {}\n";
    std::fs::write(root.path().join("svc.go"), declaration).unwrap();
    std::fs::write(root.path().join("svc_test.go"), declaration).unwrap();
    std::fs::write(root.path().join("go.mod"), "module example.com/fixture\n").unwrap();
    std::fs::create_dir(root.path().join(".symora")).unwrap();
    let server = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/lsp/scripted_server.py");
    let config = serde_json::json!({"lsp": {"servers": {"go": {
        "command": "python3",
        "args": [server, root.path().canonicalize().unwrap().join("svc.go"), "ranked-symbols"]
    }}}});
    std::fs::write(
        root.path().join(".symora/config.toml"),
        toml::to_string(&config).unwrap(),
    )
    .unwrap();

    let output = symora()
        .args(["search", "symbols", "Go", "--workspace-symbols"])
        .args(["--limit", "1", "--format", "compact"])
        .current_dir(root.path())
        .env("SYMORA_NO_DAEMON", "1")
        .output()
        .unwrap();
    let answer: serde_json::Value = common::parse_response(&output.stdout).unwrap();
    assert!(output.status.success(), "{answer}");
    assert_eq!(answer["count"], 2, "{answer}");
    assert_eq!(answer["items"][0]["file"], "svc.go", "{answer}");
}

/// A declaration the grammar reads and the language server's tree lacks — the
/// Dart analyzer outlines no extension type's or enum's primary constructor —
/// is answered from the grammar by every surface that names it, by path or by
/// where its name is placed, never as absent or as the type whose name ends
/// there. The extension type the analyzer sends as a namespace is the class
/// the grammar reads at its name, so the tree qualifies its members.
#[cfg(unix)]
#[test]
fn a_declaration_the_servers_tree_lacks_is_answered_from_the_grammar() {
    if !Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        eprintln!("outline protocol fixture requires python3");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    std::fs::write(
        dir.join("f.dart"),
        "extension type X(int raw) {\n  int get twice => raw * 2;\n}\n\n\
         enum E(final int v) {\n  a(1);\n}\n\n\
         class N.named(final int n);\n",
    )
    .unwrap();
    std::fs::create_dir(dir.join(".symora")).unwrap();
    let server = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/lsp/scripted_server.py");
    let config = serde_json::json!({"lsp": {"servers": {"dart": {
        "command": "python3",
        "args": [server, dir.canonicalize().unwrap().join("f.dart"), "dart-outline"]
    }}}});
    std::fs::write(
        dir.join(".symora/config.toml"),
        toml::to_string(&config).unwrap(),
    )
    .unwrap();
    let rows = |answer: &serde_json::Value| -> Vec<(String, String, u64, u64)> {
        answer["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                (
                    item["name_path"].as_str().unwrap().to_string(),
                    item["kind"].as_str().unwrap().to_string(),
                    item["line"].as_u64().unwrap(),
                    item["column"].as_u64().unwrap(),
                )
            })
            .collect()
    };
    let row =
        |path: &str, kind: &str, line, column| (path.to_string(), kind.to_string(), line, column);

    // By path: the server's tree answers what it holds, the grammar what it
    // lacks, each with its own backend.
    for (path, expected) in [
        ("X/X", row("X/X", "constructor", 1, 17)),
        ("E/v", row("E/v", "field", 5, 18)),
    ] {
        let answer = json_ok(dir, &["symbols", "f.dart", "--symbol", path]);
        assert_eq!(answer["backend"], "ast", "{path}: {answer}");
        assert_eq!(rows(&answer), [expected], "{path}: {answer}");
    }
    for (path, expected) in [
        ("E", row("E", "enum", 5, 6)),
        ("X[class]", row("X", "class", 1, 16)),
        ("X/twice", row("X/twice", "property", 2, 11)),
    ] {
        let answer = json_ok(dir, &["symbols", "f.dart", "--symbol", path]);
        assert_eq!(answer["backend"], "document", "{path}: {answer}");
        assert_eq!(rows(&answer), [expected], "{path}: {answer}");
    }
    let answer = json_ok(dir, &["symbols", "f.dart", "--symbol", "Nope"]);
    assert_eq!(answer["backend"], "document", "{answer}");
    assert_eq!(answer["count"], 0, "{answer}");

    // A row's references are asked where the server reads its declaration:
    // the analyzer's definition at the representation field's name is the
    // field, and at the `(` where the grammar places the enum's constructor
    // is the enum, so no count is taken for the constructor.
    let answer = json_ok(dir, &["symbols", "f.dart", "--symbol", "X/raw", "--refs"]);
    assert_eq!(answer["items"][0]["refs"], 1, "{answer}");
    let answer = json_ok(dir, &["symbols", "f.dart", "--symbol", "E/E", "--refs"]);
    assert_eq!(answer["items"][0]["name_path"], "E/E", "{answer}");
    assert_eq!(answer["items"][0]["refs_status"], "unavailable", "{answer}");
    assert!(answer["items"][0].get("refs").is_none(), "{answer}");

    let edit = json_ok(
        dir,
        &[
            "edit",
            "delete",
            "f.dart",
            "--symbol",
            "X/twice",
            "--dry-run",
        ],
    );
    assert_eq!(edit["target_symbol"], "X/twice", "{edit}");
    assert_eq!(
        edit["lines"],
        serde_json::json!({"start": 2, "end": 2}),
        "{edit}"
    );

    // By position: where the grammar places a name the server's tree places
    // none, the grammar's declaration answers, unless the server's symbol
    // there names it too, the two names sharing a character.
    for (at, path, kind, lines) in [
        ("f.dart:5:7", "E/E", "constructor", (5, 5)),
        ("f.dart:1:22", "X/raw", "field", (1, 1)),
        ("f.dart:1:16", "X", "class", (1, 3)),
        ("f.dart:9:9", "N/N.named", "method", (9, 9)),
    ] {
        let edit = json_ok(
            dir,
            &["edit", "insert-after", at, "--code", "// x", "--dry-run"],
        );
        assert_eq!(edit["target_symbol"], path, "{at}: {edit}");
        assert_eq!(edit["target_kind"], kind, "{at}: {edit}");
        assert_eq!(
            edit["lines"],
            serde_json::json!({"start": lines.0, "end": lines.1}),
            "{at}: {edit}"
        );
    }

    let answer = json_ok(dir, &["search", "symbols", "X/X", "--signature"]);
    assert_eq!(answer["items"][0]["name_path"], "X/X", "{answer}");
    assert_eq!(answer["items"][0]["signature"], "X(int raw)", "{answer}");

    // The analyzer reads the enum constructor's `(` as the enum, so its
    // callers are not asked for either.
    let edit = json_ok(
        dir,
        &[
            "edit",
            "insert-after",
            "f.dart",
            "--symbol",
            "E/E",
            "--code",
            "// x",
            "--verify-callers",
        ],
    );
    assert_eq!(
        edit["caller_verification"]["status"], "unavailable",
        "{edit}"
    );
}

/// A C++ project served by a scripted server that answers as clangd 21 does
/// for `w.cpp`: a class `Widget`, then out-of-line definitions of its
/// destructor, `operator==`, `operator bool` and `set`, and a function using
/// each of them.
#[cfg(unix)]
fn clangd_shaped_project() -> Option<tempfile::TempDir> {
    if !Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        eprintln!("clangd-shaped protocol fixture requires python3");
        return None;
    }
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    std::fs::write(
        dir.join("w.cpp"),
        "struct Widget {\n  ~Widget();\n  bool operator==(const Widget &) const;\n  \
         explicit operator bool() const;\n  void set(int);\n};\n\n\
         Widget::~Widget() {}\n\
         bool Widget::operator==(const Widget &) const { return true; }\n\
         Widget::operator bool() const { return true; }\n\
         void Widget::set(int) {}\n\n\
         bool use(Widget &w) { w.set(1); return w == w && bool(w); }\n",
    )
    .unwrap();
    std::fs::create_dir(dir.join(".symora")).unwrap();
    let server = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/lsp/scripted_server.py");
    let config = serde_json::json!({"lsp": {"servers": {"cpp": {
        "command": "python3",
        "args": [server, dir.canonicalize().unwrap().join("w.cpp"), "clangd-outline"]
    }}}});
    std::fs::write(
        dir.join(".symora/config.toml"),
        toml::to_string(&config).unwrap(),
    )
    .unwrap();
    Some(root)
}

/// The `file:line:col` of each reference an edit's answer lists in `field`.
#[cfg(unix)]
fn listed_references(answer: &serde_json::Value, field: &str) -> Vec<String> {
    answer[field]["items"]
        .as_array()
        .unwrap_or_else(|| panic!("no {field} in {answer}"))
        .iter()
        .map(|item| {
            let file = item["file"].as_str().unwrap();
            format!("{file}:{}:{}", item["line"], item["column"])
        })
        .collect()
}

/// clangd selects an out-of-line destructor at its `~` and an operator or a
/// conversion operator at its `operator` keyword, where the grammar's name
/// begins at the qualifier. At the position a search publishes, the
/// server's own declaration answers an edit, so its references are asked
/// where clangd reads that declaration and not at the qualifier, which names
/// the class.
#[cfg(unix)]
#[test]
fn an_edit_at_a_qualified_cpp_definition_is_the_servers_whatever_part_of_its_name_it_selects() {
    let Some(root) = clangd_shaped_project() else {
        return;
    };
    let dir = root.path();
    for (at, kind, dangling) in [
        ("w.cpp:8:1", "constructor", vec!["w.cpp:2:3"]),
        ("w.cpp:9:6", "method", vec!["w.cpp:3:8", "w.cpp:13:42"]),
        ("w.cpp:10:1", "function", vec!["w.cpp:4:12", "w.cpp:13:55"]),
        ("w.cpp:11:6", "method", vec!["w.cpp:5:8", "w.cpp:13:25"]),
    ] {
        let edit = json_ok(dir, &["edit", "delete", at, "--dry-run"]);
        assert_eq!(edit["target_kind"], kind, "{at}: {edit}");
        assert_eq!(
            listed_references(&edit, "dangling_references"),
            dangling,
            "{at}: {edit}"
        );
    }
}

/// A row or an edit target the grammar answered in the server's place is
/// asked about where the server reads the same declaration. The grammar
/// places `Widget::set` at its qualifier, which clangd reads as the class,
/// and clangd places its own `Widget::set` at `set`, so a kind only the
/// grammar gives it is counted and checked there, as the server's row is.
#[cfg(unix)]
#[test]
fn a_grammar_answered_cpp_definitions_references_are_asked_where_clangd_reads_it() {
    let Some(root) = clangd_shaped_project() else {
        return;
    };
    let dir = root.path();
    for (path, backend, kind) in [
        ("Widget::set", "document", "method"),
        ("Widget::set[function]", "ast", "function"),
    ] {
        let answer = json_ok(dir, &["symbols", "w.cpp", "--symbol", path, "--refs"]);
        assert_eq!(answer["backend"], backend, "{path}: {answer}");
        assert_eq!(answer["items"][0]["kind"], kind, "{path}: {answer}");
        assert_eq!(answer["items"][0]["refs"], 2, "{path}: {answer}");
    }
    let edit = json_ok(
        dir,
        &[
            "edit",
            "delete",
            "w.cpp",
            "--symbol",
            "Widget::set[function]",
            "--dry-run",
        ],
    );
    assert_eq!(edit["target_kind"], "function", "{edit}");
    assert_eq!(
        listed_references(&edit, "dangling_references"),
        ["w.cpp:5:8", "w.cpp:13:25"],
        "{edit}"
    );
}

/// sourcekit-lsp selects a Swift tuple pattern `(ta, tb)` as one symbol
/// over both names, which names neither: an edit at either name addresses
/// the grammar's declaration, which a whole-line delete refuses for the
/// declaration it shares a statement with, and its references are asked at
/// its own name, since the server reads nothing at the pattern's `(`.
#[cfg(unix)]
#[test]
fn a_server_symbol_over_two_declarations_answers_for_neither() {
    if !Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        eprintln!("sourcekit-shaped protocol fixture requires python3");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    std::fs::write(
        dir.join("p.swift"),
        "let (ta, tb) = (1, 2)\nfunc use() -> Int { ta + tb }\n",
    )
    .unwrap();
    std::fs::create_dir(dir.join(".symora")).unwrap();
    let server = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/lsp/scripted_server.py");
    let config = serde_json::json!({"lsp": {"servers": {"swift": {
        "command": "python3",
        "args": [server, dir.canonicalize().unwrap().join("p.swift"), "sourcekit-outline"]
    }}}});
    std::fs::write(
        dir.join(".symora/config.toml"),
        toml::to_string(&config).unwrap(),
    )
    .unwrap();

    let refused = run_in(dir, &["edit", "delete", "p.swift:1:10", "--dry-run"]);
    assert!(!refused.status.success());
    let refused: serde_json::Value = common::parse_response(&refused.stdout).unwrap();
    let message = refused["error"]["message"].as_str().unwrap();
    assert!(message.contains("declared together with 'ta'"), "{refused}");

    let answer = json_ok(dir, &["symbols", "p.swift", "--symbol", "tb", "--refs"]);
    assert_eq!(answer["backend"], "ast", "{answer}");
    assert_eq!(answer["items"][0]["refs"], 1, "{answer}");
}

/// A Python project served by a scripted server that answers as pyright
/// does for `o.py`: a class `O` whose method `f` has two `@overload` stubs
/// before its implementation, which its tree lists alone, and a call to it.
/// Its definition at any of the method's declarations names all three.
#[cfg(unix)]
fn pyright_shaped_project() -> Option<tempfile::TempDir> {
    if !Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        eprintln!("pyright-shaped protocol fixture requires python3");
        return None;
    }
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    std::fs::write(
        dir.join("o.py"),
        "from typing import overload\n\n\nclass O:\n    @overload\n    \
         def f(self, x: int) -> int: ...\n    @overload\n    \
         def f(self, x: str) -> str: ...\n    def f(self, x):\n        return x\n\n\n\
         O().f(1)\n",
    )
    .unwrap();
    std::fs::create_dir(dir.join(".symora")).unwrap();
    let server = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/lsp/scripted_server.py");
    let config = serde_json::json!({"lsp": {"servers": {"python": {
        "command": "python3",
        "args": [server, dir.canonicalize().unwrap().join("o.py"), "pyright-outline"]
    }}}});
    std::fs::write(
        dir.join(".symora/config.toml"),
        toml::to_string(&config).unwrap(),
    )
    .unwrap();
    Some(root)
}

/// The grammar answers an edit at an `@overload` stub, and each stub's
/// references are asked at its own name: a delete lists the method's other
/// declarations and its call.
#[cfg(unix)]
#[test]
fn a_declaration_among_the_definitions_a_server_names_is_asked_at_its_name() {
    let Some(root) = pyright_shaped_project() else {
        return;
    };
    let dir = root.path();

    let edit = json_ok(dir, &["edit", "delete", "o.py:6:9", "--dry-run"]);
    assert_eq!(
        listed_references(&edit, "dangling_references"),
        ["o.py:8:9", "o.py:9:9", "o.py:13:5"],
        "{edit}"
    );
    let edit = json_ok(dir, &["edit", "delete", "o.py:8:9", "--dry-run"]);
    assert_eq!(
        edit["lines"],
        serde_json::json!({"start": 7, "end": 8}),
        "{edit}"
    );
    assert_eq!(
        listed_references(&edit, "dangling_references"),
        ["o.py:6:9", "o.py:9:9", "o.py:13:5"],
        "{edit}"
    );
}

/// The tree declares nothing on an `@overload` stub's line, which a
/// column-less line would read as the enclosing class; the grammar's
/// declaration on it answers instead, for an edit and for navigation alike,
/// as the name's column does.
#[cfg(unix)]
#[test]
fn a_line_only_the_grammar_declares_a_name_on_addresses_that_declaration() {
    let Some(root) = pyright_shaped_project() else {
        return;
    };
    let dir = root.path();

    let edit = json_ok(dir, &["edit", "delete", "o.py:8", "--dry-run"]);
    assert_eq!(edit["target_symbol"], "O/f", "{edit}");
    assert_eq!(
        edit["lines"],
        serde_json::json!({"start": 7, "end": 8}),
        "{edit}"
    );

    let by_line = json_ok(dir, &["refs", "o.py:8"]);
    let by_column = json_ok(dir, &["refs", "o.py:8:9"]);
    assert_eq!(by_line["target"], by_column["target"], "{by_line}");
    assert_eq!(by_line["items"], by_column["items"], "{by_line}");
    assert!(by_line.get("incomplete").is_none(), "{by_line}");
}

/// A Go project served by the scripted rename server in `mode`, which never
/// confirms workspace readiness: `main.go` declares and calls `abc`, and
/// `other.go` calls it too.
#[cfg(unix)]
struct UnconfirmedRename {
    root: tempfile::TempDir,
    original: &'static str,
    other: &'static str,
}

#[cfg(unix)]
impl UnconfirmedRename {
    fn served_by(mode: &str) -> Option<Self> {
        if !Command::new("python3")
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
        {
            eprintln!("rename protocol fixture requires python3");
            return None;
        }
        let fixture = Self {
            root: tempfile::tempdir().unwrap(),
            original: "package main\nfunc abc() {}\nfunc caller() { abc() }\n",
            other: "package main\nfunc other() { abc() }\n",
        };
        let root = fixture.root.path();
        std::fs::write(fixture.source(), fixture.original).unwrap();
        std::fs::write(root.join("other.go"), fixture.other).unwrap();
        std::fs::write(root.join("go.mod"), "module example.com/fixture\n").unwrap();
        std::fs::create_dir(root.join(".symora")).unwrap();
        let server = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/lsp/scripted_server.py");
        let config = serde_json::json!({"lsp": {"servers": {"go": {
            "command": "python3", "args": [server, fixture.source(), mode]
        }}}});
        std::fs::write(
            root.join(".symora/config.toml"),
            toml::to_string(&config).unwrap(),
        )
        .unwrap();
        Some(fixture)
    }

    fn source(&self) -> std::path::PathBuf {
        self.root.path().join("main.go")
    }

    fn assert_untouched(&self) {
        assert_eq!(
            std::fs::read_to_string(self.source()).unwrap(),
            self.original
        );
        assert_eq!(
            std::fs::read_to_string(self.root.path().join("other.go")).unwrap(),
            self.other
        );
    }
}

#[test]
#[cfg(unix)]
fn unconfirmed_rename_previews_the_edit_set_without_applying_it() {
    for mode in [
        "unconfirmed-rename",
        "warning-rename",
        "error-rename",
        "busy-rename",
        "late-ready-rename",
    ] {
        let Some(fixture) = UnconfirmedRename::served_by(mode) else {
            return;
        };
        let root = fixture.root.path();

        let preview = json_ok(root, &["rename", "main.go:3:17", "Renamed", "--dry-run"]);
        assert_eq!(preview["affected_files"], 1, "{preview}");
        assert_eq!(preview["indexing"], "unconfirmed", "{preview}");
        assert_eq!(preview["dry_run"], true, "{preview}");
        assert!(preview.get("config_errors").is_none(), "{preview}");
        assert!(
            preview["message"]
                .as_str()
                .unwrap()
                .contains("--accept-unconfirmed"),
            "{preview}"
        );
        fixture.assert_untouched();

        let output = run_in(root, &["rename", "main.go:3:17", "Renamed"]);
        let refusal: serde_json::Value = common::parse_response(&output.stdout).unwrap();
        assert!(!output.status.success(), "{refusal}");
        assert_eq!(refusal["error"]["code"], "precondition_failed");
        assert!(
            refusal["error"]["message"]
                .as_str()
                .unwrap()
                .contains("unconfirmed")
        );
        fixture.assert_untouched();
    }
}

/// Accepting an unconfirmed edit set applies exactly the set the preview
/// showed and keeps the marker that says how far it can be trusted.
#[test]
#[cfg(unix)]
fn an_accepted_unconfirmed_rename_applies_and_keeps_its_marker() {
    let Some(fixture) = UnconfirmedRename::served_by("unconfirmed-rename") else {
        return;
    };
    let applied = json_ok(
        fixture.root.path(),
        &["rename", "main.go:3:17", "Renamed", "--accept-unconfirmed"],
    );
    assert_eq!(applied["dry_run"], false, "{applied}");
    assert_eq!(applied["affected_files"], 1, "{applied}");
    assert_eq!(applied["indexing"], "unconfirmed", "{applied}");
    assert_eq!(
        std::fs::read_to_string(fixture.source()).unwrap(),
        "package main\nfunc Renamed() {}\nfunc caller() { Renamed() }\n"
    );
}

#[test]
#[cfg(unix)]
fn unrelated_hover_text_cannot_suppress_a_rename() {
    let python = std::path::Path::new("/usr/bin/python3");
    if !Command::new(python)
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        eprintln!("rename protocol fixture requires /usr/bin/python3");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("main.go");
    std::fs::write(
        &source,
        "package main\nfunc abc() {}\nfunc caller() { abc() }\n",
    )
    .unwrap();
    std::fs::write(
        root.path().join("go.mod"),
        "module example.com/fixture\n\ngo 1.25\n",
    )
    .unwrap();
    std::fs::create_dir(root.path().join(".symora")).unwrap();
    let server = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/lsp/scripted_server.py");
    let config = serde_json::json!({"lsp": {"servers": {"go": {
        "command": python, "args": [server, source, "unrelated-hover"]
    }}}});
    let config: symora::models::config::SymoraConfig = serde_json::from_value(config).unwrap();
    std::fs::write(
        root.path().join(".symora/config.toml"),
        toml::to_string(&config).unwrap(),
    )
    .unwrap();
    let output = run_in(
        root.path(),
        &["rename", "main.go:3:17", "Renamed", "--format", "compact"],
    );
    let payload: serde_json::Value = common::parse_response(&output.stdout).unwrap();
    assert!(output.status.success(), "{payload}");
    assert!(payload.get("error").is_none(), "{payload}");
    assert_eq!(payload["affected_files"], 1, "{payload}");
    assert_eq!(payload["dry_run"], false, "{payload}");
    assert!(payload["old_name"].is_null(), "{payload}");
    assert_eq!(
        std::fs::read_to_string(&source).unwrap(),
        "package main\nfunc Renamed() {}\nfunc caller() { Renamed() }\n"
    );
}

/// A composite type names a definition per type it is built from, and the
/// project's own type is often not the first: `typedef` lists every one the
/// server names, in its order, once each, with every column decoded.
#[test]
#[cfg(unix)]
fn typedef_lists_every_type_the_server_names() {
    let python = std::path::Path::new("/usr/bin/python3");
    if !Command::new(python)
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        eprintln!("typedef protocol fixture requires /usr/bin/python3");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("main.go");
    std::fs::write(
        &source,
        "package main\ntype Wrapper[T any] struct{ v T }\ntype /*😀*/ Item struct{}\nvar xs Wrapper[Item]\n",
    )
    .unwrap();
    std::fs::write(
        root.path().join("go.mod"),
        "module example.com/fixture\n\ngo 1.25\n",
    )
    .unwrap();
    std::fs::create_dir(root.path().join(".symora")).unwrap();
    let server = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/lsp/scripted_server.py");
    let quoted = |text: &str| toml::Value::String(text.to_string()).to_string();
    let configure = |limits: &str| {
        std::fs::write(
            root.path().join(".symora/config.toml"),
            format!(
                "[lsp]\n{limits}\n[lsp.servers.go]\ncommand = {}\nargs = [{}, {}, \"type-definitions\"]\n",
                quoted(python.to_str().unwrap()),
                quoted(server.to_str().unwrap()),
                // Canonical, as the project root is, so the answer reads relative.
                quoted(source.canonicalize().unwrap().to_str().unwrap()),
            ),
        )
        .unwrap();
    };
    // Another feature's limit does not reach typedef.
    configure("impl_limit = 1");

    let listed = json_ok(
        root.path(),
        &["typedef", "main.go:4:8", "--format", "compact"],
    );
    assert!(listed.get("config_errors").is_none(), "{listed}");
    assert_eq!(listed["count"], 2, "{listed}");
    assert_eq!(listed["showing"], 2, "{listed}");
    assert!(listed.get("truncated").is_none(), "{listed}");
    let at: Vec<(u64, u64)> = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            assert_eq!(item["file"], "main.go", "{listed}");
            (
                item["line"].as_u64().unwrap(),
                item["column"].as_u64().unwrap(),
            )
        })
        .collect();
    // `Item` sits past a non-BMP character: wire UTF-16 offset 11 is
    // scalar column 11, where a raw offset would read 12.
    assert_eq!(at, [(2, 6), (3, 11)], "{listed}");

    let limited = json_ok(
        root.path(),
        &[
            "typedef",
            "main.go:4:8",
            "--limit",
            "1",
            "--format",
            "compact",
        ],
    );
    assert_eq!(limited["count"], 2, "{limited}");
    assert_eq!(limited["showing"], 1, "{limited}");
    assert_eq!(limited["truncated"], true, "{limited}");
    assert_eq!(limited["items"][0]["line"], 2, "{limited}");

    // Its own key sets the default `--limit` overrides.
    configure("typedef_limit = 1");
    let configured = json_ok(
        root.path(),
        &["typedef", "main.go:4:8", "--format", "compact"],
    );
    assert!(configured.get("config_errors").is_none(), "{configured}");
    assert_eq!(configured["count"], 2, "{configured}");
    assert_eq!(configured["showing"], 1, "{configured}");
    assert_eq!(configured["truncated"], true, "{configured}");
}

#[test]
fn stdin_edit_payload_is_interpreted_once() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("a.py");
    std::fs::write(&file, "original\n").unwrap();
    let mut child = symora()
        .args([
            "edit",
            "pattern",
            "a.py",
            "--pattern",
            "(identifier) @name",
            "--lang",
            "python",
            "--text",
            "-",
        ])
        .current_dir(directory.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"-").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{:?}", output);
    assert_eq!(std::fs::read_to_string(file).unwrap(), "-\n");
}

#[test]
fn a_large_body_keeps_the_selected_declaration_and_discloses_omission() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".symora")).unwrap();
    std::fs::write(
        dir.path().join(".symora/config.toml"),
        "[output]\nmax_response_chars = 2000\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("large.py"),
        format!(
            "def large():\n{}",
            "    value = '한글과 emoji 😀'\n".repeat(1400)
        ),
    )
    .unwrap();
    let answer = json_ok(
        dir.path(),
        &[
            "symbols",
            "large.py",
            "--symbol",
            "large",
            "--body",
            "--deterministic",
        ],
    );
    assert_eq!(answer["count"], 1);
    assert_eq!(answer["showing"], 1);
    assert_eq!(answer["items"][0]["name"], "large");
    assert_eq!(answer["items"][0]["body_omitted"], "response_size");
    assert!(answer["items"][0].get("body").is_none());
    assert!(
        answer["items"][0]["signature"]
            .as_str()
            .unwrap()
            .contains("def large")
    );
    assert!(serde_json::to_string(&answer).unwrap().chars().count() <= 2000);
}

#[cfg(unix)]
#[test]
fn generated_followups_preserve_shell_arguments_and_option_boundaries() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let directory = "-$(printf expanded) O'Reilly";
    std::fs::create_dir(root.join(directory)).unwrap();
    let file = format!("{directory}/main.py");
    std::fs::write(root.join(&file), "def main():\n    return 1\n").unwrap();
    // A second match in another file is what makes search suggest a file's
    // follow-ups at all.
    std::fs::write(
        root.join(format!("{directory}/second.py")),
        "def main():\n    return 2\n",
    )
    .unwrap();
    let query = "-O'Reilly $(printf expanded)";
    std::fs::write(root.join("style.css"), format!("/* {query} */\n")).unwrap();

    let execute_followup = |command: &str| {
        let script =
            format!("symora() {{ \"$SYMORA_TEST_BINARY\" --deterministic \"$@\"; }}\n{command}");
        let output = Command::new("sh")
            .args(["-c", &script])
            .env("SYMORA_TEST_BINARY", SYMORA)
            .env("SYMORA_NO_DAEMON", "1")
            .env("XDG_CONFIG_HOME", no_global_config())
            .current_dir(root)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{command}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };

    let found = json_ok(
        root,
        &[
            "--deterministic",
            "search",
            "symbols",
            "--lang",
            "python",
            "main",
        ],
    );
    let first = found["items"][0]["file"].clone();
    assert!(first.as_str().unwrap().starts_with(directory), "{found}");
    let map_file = found["next_commands"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(serde_json::Value::as_str)
        .find(|command| command.starts_with("symora map file "))
        .expect("file follow-up");
    assert_eq!(execute_followup(map_file)["file"], first);

    // Only a language server lists what a style sheet declares, and none is
    // asked here, so the answer advises the same search without the flag.
    let unasked = json_ok(
        root,
        &[
            "--deterministic",
            "search",
            "symbols",
            "--lang",
            "css",
            "--",
            query,
        ],
    );
    let again = unasked["next_commands"][0].as_str().unwrap();
    assert!(again.starts_with("symora search symbols "), "{unasked}");
    assert_eq!(execute_followup(again), unasked);
}

#[cfg(unix)]
#[test]
fn lifecycle_subprocess_output_preserves_json_and_interactive_input() {
    use std::os::unix::fs::PermissionsExt;

    // rust-analyzer is looked for in these system directories whatever PATH
    // says; where the host installed it there, its installer never runs.
    if ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"]
        .iter()
        .any(|dir| std::path::Path::new(dir).join("rust-analyzer").exists())
    {
        eprintln!("skipped: rust-analyzer is installed in a system directory");
        return;
    }

    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let bin = root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let rustup = bin.join("rustup");
    std::fs::write(
        &rustup,
        "#!/bin/sh\nprintf 'installer stdout\\n'\nprintf 'installer stderr\\n' >&2\nIFS= read -r answer || exit 9\nprintf 'installer input: %s\\n' \"$answer\"\nexit 7\n",
    )
    .unwrap();
    std::fs::set_permissions(&rustup, std::fs::Permissions::from_mode(0o755)).unwrap();
    let installed = bin.join("installed-lsp");
    std::fs::write(&installed, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&installed, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::create_dir(root.join(".symora")).unwrap();
    let command = serde_json::to_string(installed.to_str().unwrap()).unwrap();
    // rust-analyzer stays unresolvable so its installer (the fake `rustup`)
    // runs; the other core servers resolve and are skipped.
    let config: String = ["typescript", "python", "go"]
        .into_iter()
        .map(|language| format!("[lsp.servers.{language}]\ncommand = {command}\n"))
        .collect();
    std::fs::write(root.join(".symora/config.toml"), config).unwrap();

    let mut child = symora()
        .args(["setup", "--yes", "deps", "--group", "core"])
        .current_dir(root)
        .env("PATH", &bin)
        // Keeps the user's `~/.cargo/bin` and `~/.local/bin` out of the lookup.
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root.join("xdg"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"installer reply\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let response: serde_json::Value =
        common::parse_response(&output.stdout).expect("lifecycle stdout must contain only JSON");
    assert_eq!(response["status"], "ok");
    let items = response["deps"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 4, "{response}");
    assert_eq!(items[0]["name"], "rust-analyzer");
    assert_eq!(items[0]["status"], "failed");
    assert!(items[0]["note"].as_str().unwrap().contains("status 7"));
    assert!(
        items[1..]
            .iter()
            .all(|item| item["status"] == "already_installed"),
        "{response}"
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    for expected in [
        "installer stdout",
        "installer stderr",
        "installer input: installer reply",
    ] {
        assert!(stderr.contains(expected), "{stderr}");
    }
}
