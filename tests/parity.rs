//! Daemon and in-process parity.
//!
//! A command means the same thing whether a daemon or its own process answers
//! it. Payloads are compared as parsed `serde_json::Value`, never as bytes:
//! formatting is a transport concern, meaning is the contract.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

mod common;
mod isolated_daemon;

use common::symora;
use isolated_daemon::IsolatedDaemon;

fn run_daemon_cli(daemon: &IsolatedDaemon, root: &Path, args: &[&str]) -> Value {
    let mut command = daemon.command(root);
    command.args(args).args(["--format", "compact"]);
    let output = command.output().expect("run fixture command");
    let payload: Value = common::parse_response(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "invalid output for {args:?}: {error}; stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    assert!(
        output.status.success(),
        "fixture command {args:?} failed: {payload}"
    );
    daemon.assert_serving();
    payload
}

/// `payload` without the `indexing` markers it carries at any depth. The marker
/// says how far a server had read the workspace when it answered, which is a
/// fact about the run: an in-process command starts its server cold.
fn without_readiness(payload: Value) -> Value {
    match payload {
        Value::Object(map) => map
            .into_iter()
            .filter(|(key, _)| key != "indexing")
            .map(|(key, value)| (key, without_readiness(value)))
            .collect(),
        Value::Array(items) => items.into_iter().map(without_readiness).collect(),
        other => other,
    }
}

/// Parity of the commands a language server answers. Needs rust-analyzer and a
/// startable daemon, so it is opt-in: `cargo test --test parity -- --ignored`.
///
/// A server that has not read the workspace yet can answer short, so each
/// command is asked again until the two modes agree, and fails with both
/// answers if they never do.
#[test]
#[ignore = "requires rust-analyzer and a daemon-capable environment"]
fn daemon_and_direct_emit_identical_payloads() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"parity_fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/lib.rs"),
        "pub fn add(a: u32, b: u32) -> u32 { a + b }\npub fn answer() -> u32 { add(20, 22) }\n\
         pub struct Counter(u32);\nimpl Counter {\n    pub fn get(&self) -> u32 { self.0 }\n}\n",
    )
    .unwrap();
    let daemon = IsolatedDaemon::for_test("daemon_and_direct_emit_identical_payloads");
    let run_direct = |args: &[&str]| {
        let output = symora()
            .args(args)
            .args(["--format", "compact"])
            .current_dir(root)
            .env("SYMORA_NO_DAEMON", "1")
            .output()
            .unwrap();
        common::parse_response(&output.stdout).unwrap()
    };
    // Each command with a value only the language server's own answer holds:
    // two modes that failed alike, fell back alike or resolved no symbol are
    // equal, and say nothing about parity.
    for (args, served, value) in [
        (
            &["symbols", "src/lib.rs", "--depth", "1"][..],
            "/backend",
            "document",
        ),
        (&["refs", "src/lib.rs:1:8"], "/items/0/file", "src/lib.rs"),
        (&["callers", "src/lib.rs:1:8"], "/items/0/name", "answer"),
        (
            &["def", "src/lib.rs:2:26"],
            "/definition/file",
            "src/lib.rs",
        ),
    ] {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let direct = without_readiness(run_direct(args));
            let through_daemon = without_readiness(run_daemon_cli(&daemon, root, args));
            if direct == through_daemon
                && direct.pointer(served).and_then(Value::as_str) == Some(value)
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{args:?} never agreed: {direct} in process, {through_daemon} through a daemon"
            );
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

/// A query reads, and writes nothing into the tree it reads: every read
/// command — searches, navigation, analysis, previews, status — leaves a
/// directory as it found it, with no `.symora/`, in process and through a
/// daemon alike. The language server cannot start, so each command answers as
/// far as it can without one. Each read has a directory of its own, so they
/// run at once.
#[test]
#[cfg(unix)]
fn a_read_leaves_the_tree_as_it_found_it() {
    const READS: &[&[&str]] = &[
        &["search", "symbols", "helper_alpha"],
        &["search", "symbols", "helper*"],
        &["search", "symbols", "Shape/area"],
        &["search", "symbols", "helper_alpha", "--workspace-symbols"],
        &["--deterministic", "search", "symbols", "helper_alpha"],
        &["symbols", "main.rs"],
        &["def", "main.rs:8:4"],
        &["refs", "main.rs:8"],
        &["typedef", "main.rs:8:4"],
        &["implementations", "main.rs:2"],
        &["callers", "main.rs:8"],
        &["callees", "main.rs:1"],
        &["hover", "main.rs:8:4"],
        &["context", "main.rs:8"],
        &["impact", "main.rs:8"],
        &["diff-impact"],
        &["diagnostics", "main.rs"],
        &["rename", "main.rs:8:4", "helper_omega", "--dry-run"],
        &[
            "edit",
            "delete",
            "main.rs",
            "--symbol",
            "helper_alpha",
            "--dry-run",
        ],
        &["doctor", "rust"],
        &["config", "show"],
    ];
    let config = tempfile::tempdir().unwrap();
    std::fs::create_dir(config.path().join("symora")).unwrap();
    std::fs::write(
        config.path().join("symora/config.toml"),
        "[lsp.servers.rust]\ncommand = \"/nonexistent/rust-analyzer-missing\"\n",
    )
    .unwrap();
    let daemon = IsolatedDaemon::for_test("a_read_leaves_the_tree");
    // One read in a plain directory of its own: what it answered, and whether
    // it left `.symora/` there.
    let read = |through_daemon: bool, args: &[&str]| {
        let project = tempfile::tempdir().unwrap();
        std::fs::write(
            project.path().join("main.rs"),
            "fn main() {}\nstruct Shape;\nimpl Shape {\n    fn area(&self) -> u32 {\n        \
             0\n    }\n}\nfn helper_alpha() {}\n",
        )
        .unwrap();
        let mut command = match through_daemon {
            true => daemon.command(project.path()),
            false => {
                let mut command = symora();
                command
                    .current_dir(project.path())
                    .env("SYMORA_NO_DAEMON", "1");
                command
            }
        };
        let output = command
            .args(args)
            .args(["--format", "compact"])
            .env("XDG_CONFIG_HOME", config.path())
            .env("GIT_CEILING_DIRECTORIES", std::env::temp_dir())
            .stderr(Stdio::null())
            .output()
            .unwrap();
        let answer = common::parse_response(&output.stdout)
            .unwrap_or_else(|error| panic!("{args:?} answered no JSON: {error}"));
        (answer, project.path().join(".symora").exists())
    };

    // The first read through the daemon starts it before any other read runs
    // beside it. Where pipes cannot be made close-on-exec atomically (macOS), a
    // daemon started while another thread makes one can inherit its writing end
    // and hold it for as long as it serves, so the command the pipe belongs to
    // never sees its output end.
    let mut outcomes = vec![(true, READS[0], read(true, READS[0]))];
    let read = &read;
    std::thread::scope(|scope| {
        let in_process: Vec<_> = READS
            .iter()
            .map(|args| (false, *args, scope.spawn(move || read(false, args))))
            .collect();
        let through_daemon: Vec<_> = READS[1..]
            .iter()
            .map(|args| (true, *args, scope.spawn(move || read(true, args))))
            .collect();
        outcomes.extend(
            in_process
                .into_iter()
                .chain(through_daemon)
                .map(|(through_daemon, args, run)| (through_daemon, args, run.join().unwrap())),
        );
    });
    for (through_daemon, args, (answer, wrote)) in outcomes {
        assert!(
            !wrote,
            "{args:?} wrote .symora/ {}: {answer}",
            if through_daemon {
                "through the daemon"
            } else {
                "in process"
            }
        );
    }
    daemon.assert_serving();
}

#[test]
#[cfg(unix)]
fn an_unconfirmed_rename_is_refused_in_process_and_through_a_daemon() {
    if !Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
    {
        eprintln!("rename protocol fixture requires python3");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("main.go");
    let original = "package main\nfunc abc() {}\nfunc caller() { abc() }\n";
    std::fs::write(&source, original).unwrap();
    std::fs::write(root.path().join("go.mod"), "module example.com/fixture\n").unwrap();
    std::fs::create_dir(root.path().join(".symora")).unwrap();
    let server =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/lsp/scripted_server.py");
    let config = json!({"lsp":{"servers":{"go":{
        "command":"python3", "args":[server, source, "unconfirmed-rename"]
    }}}});
    std::fs::write(
        root.path().join(".symora/config.toml"),
        toml::to_string(&config).unwrap(),
    )
    .unwrap();

    let daemon = IsolatedDaemon::for_test("an_unconfirmed_rename_is_refused");
    let mut expected = None;
    for direct in [true, false] {
        let mut command = if direct {
            let mut command = symora();
            command
                .current_dir(root.path())
                .env("SYMORA_NO_DAEMON", "1");
            command
        } else {
            daemon.command(root.path())
        };
        command.args(["rename", "main.go:3:17", "Renamed", "--format", "compact"]);
        let output = command.output().unwrap();
        let result: Value = common::parse_response(&output.stdout).unwrap();
        assert!(!output.status.success(), "{result}");
        assert_eq!(result["error"]["code"], "precondition_failed", "{result}");
        if let Some(ref expected) = expected {
            assert_eq!(&result, expected);
        } else {
            expected = Some(result);
        }
        assert_eq!(std::fs::read_to_string(&source).unwrap(), original);
        if !direct {
            daemon.assert_serving();
        }
    }
}

/// A daemon outlives the shell it was started from. A server it starts for a
/// command run in another is found and run in that command's environment, with
/// nothing of the first one's.
#[test]
#[cfg(unix)]
fn a_daemon_starts_a_server_in_the_environment_of_the_command_it_answers() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let tools = tempfile::tempdir().unwrap();
    let server = tools.path().join("shell-ls");
    let script = "#!/bin/sh\nprintf '%s,%s' \"$SHELL_NAME\" \"$OF_THE_FIRST\" > \"$0.ran\"\n\
                  exec python3 \"$@\"\n";
    std::fs::write(&server, script).unwrap();
    std::fs::set_permissions(&server, PermissionsExt::from_mode(0o755)).unwrap();
    std::fs::write(
        root.path().join("app.py"),
        "def run():\n    pass\n\n\nrun()\n",
    )
    .unwrap();
    std::fs::create_dir(root.path().join(".symora")).unwrap();
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/lsp/reference_server.py");
    let config = json!({"lsp":{"servers":{"python":{
        "command":"shell-ls", "args":[fixture, tools.path().join("log")]
    }}}});
    std::fs::write(
        root.path().join(".symora/config.toml"),
        toml::to_string(&config).unwrap(),
    )
    .unwrap();

    let daemon = IsolatedDaemon::for_test("a_server_starts_in_the_environment");
    let refs = |environment: &[(&str, &str)]| -> Value {
        let mut command = daemon.command(root.path());
        command.args(["refs", "app.py:1:5", "--format", "compact"]);
        command.envs(environment.iter().copied());
        common::parse_response(&command.output().unwrap().stdout).unwrap()
    };
    let refused = refs(&[("SHELL_NAME", "first"), ("OF_THE_FIRST", "set")]);
    assert_eq!(
        refused["error"]["code"], "server_not_installed",
        "{refused}"
    );
    daemon.assert_serving();

    let inherited = std::env::var("PATH").unwrap();
    let path = format!("{}:{inherited}", tools.path().display());
    let answered = refs(&[("SHELL_NAME", "second"), ("PATH", &path)]);
    assert_eq!(answered["count"], 1, "{answered}");
    let ran = std::fs::read_to_string(tools.path().join("shell-ls.ran")).unwrap();
    assert_eq!(ran, "second,");
    daemon.assert_serving();
}
