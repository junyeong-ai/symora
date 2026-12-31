use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use crate::common::{no_global_config, parse_response};

/// A daemon only one test talks to. A copy of the binary is an installation
/// of its own, so its daemon starts from this suite's isolated environment
/// instead of joining one a manual run of the same build left behind, and
/// two tests never stop each other's. Dropping it stops the daemon.
pub struct IsolatedDaemon {
    exe: PathBuf,
    home: tempfile::TempDir,
}

impl IsolatedDaemon {
    pub fn for_test(name: &str) -> Self {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join("isolated-daemon")
            .join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let daemon = Self {
            exe: dir.join("symora"),
            home: tempfile::tempdir().unwrap(),
        };
        if daemon.exe.exists() {
            // A copy written over one that has run is new code in a file the
            // kernel already verified, and macOS kills whatever executes it:
            // replace the file, not its contents.
            std::fs::remove_file(&daemon.exe).unwrap();
        }
        // Copy in a child so this process never holds the executable open for
        // writing, which a concurrent fork could inherit (ETXTBSY on Linux).
        let copied = Command::new("cp")
            .arg(env!("CARGO_BIN_EXE_symora"))
            .arg(&daemon.exe)
            .status()
            .unwrap();
        assert!(copied.success());
        daemon
    }

    /// The daemon keeps its socket and pid files under its home, so it gets
    /// one of its own rather than the user's, short enough for a socket's
    /// path; rustup and cargo, which the language server runs, still find the
    /// toolchains the user's home holds.
    pub fn command(&self, root: &Path) -> Command {
        let home = PathBuf::from(std::env::var_os("HOME").expect("HOME"));
        let toolchain = |var: &str, dir: &str| {
            std::env::var_os(var).map_or_else(|| home.join(dir), PathBuf::from)
        };
        let mut command = Command::new(&self.exe);
        command
            .current_dir(root)
            .env("HOME", self.home.path())
            .env("CARGO_HOME", toolchain("CARGO_HOME", ".cargo"))
            .env("RUSTUP_HOME", toolchain("RUSTUP_HOME", ".rustup"))
            .env("XDG_CONFIG_HOME", no_global_config())
            .env_remove("SYMORA_NO_DAEMON");
        command
    }

    /// Assert that this installation's daemon is serving from this test's own
    /// home: a command that could not reach one runs in process and agrees
    /// with the direct run without comparing anything, and one that served
    /// from another home left its socket and pid files there.
    pub fn assert_serving(&self) {
        let output = self
            .command(Path::new(env!("CARGO_TARGET_TMPDIR")))
            .args(["daemon", "status", "--format", "compact"])
            .output()
            .unwrap();
        let status: Value = parse_response(&output.stdout).unwrap();
        assert_eq!(status["running"], true, "{status}");
        let socket = Path::new(status["socket_path"].as_str().unwrap_or_default());
        assert!(socket.starts_with(self.home.path()), "{status}");
    }

    fn stop(&self) {
        let _ = self
            .command(Path::new(env!("CARGO_TARGET_TMPDIR")))
            .args(["daemon", "stop"])
            .output();
    }
}

impl Drop for IsolatedDaemon {
    fn drop(&mut self) {
        self.stop();
    }
}
