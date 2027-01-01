//! Which Go files some builds leave out.

use std::path::Path;

/// What a file's name can end in to confine it to one system or architecture,
/// as Go's `internal/syslist` lists them. A release may add one and removes none.
const SYSTEMS: [&str; 18] = [
    "aix",
    "android",
    "darwin",
    "dragonfly",
    "freebsd",
    "hurd",
    "illumos",
    "ios",
    "js",
    "linux",
    "nacl",
    "netbsd",
    "openbsd",
    "plan9",
    "solaris",
    "wasip1",
    "windows",
    "zos",
];
const ARCHITECTURES: [&str; 24] = [
    "386",
    "amd64",
    "amd64p32",
    "arm",
    "arm64",
    "arm64be",
    "armbe",
    "loong64",
    "mips",
    "mips64",
    "mips64le",
    "mips64p32",
    "mips64p32le",
    "mipsle",
    "ppc",
    "ppc64",
    "ppc64le",
    "riscv",
    "riscv64",
    "s390",
    "s390x",
    "sparc",
    "sparc64",
    "wasm",
];

/// Whether the name of `file` or a `//go:build` line of its `text` keeps it out
/// of some builds.
pub fn is_constrained(file: &Path, text: &str) -> bool {
    let name = file.file_name().and_then(|name| name.to_str());
    let stem = name.and_then(|name| name.split('.').next()).unwrap_or("");
    let stem = stem.strip_suffix("_test").unwrap_or(stem);
    let confines = |(_, end): (&str, &str)| SYSTEMS.contains(&end) || ARCHITECTURES.contains(&end);
    stem.rsplit_once('_').is_some_and(confines)
        || (text.lines())
            .take_while(|line| !line.starts_with("package "))
            .any(|line| line.starts_with("//go:build "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_kept_out_of_a_build_by_its_name_or_its_build_line() {
        for (name, text, expected) in [
            ("open_windows.go", "package a\n", true),
            ("open_linux_arm64.go", "package a\n", true),
            ("open_windows_test.go", "package a\n", true),
            (
                "gen.go",
                "// Notes.\n\n//go:build ignore\n\npackage main\n",
                true,
            ),
            ("windows.go", "package a\n", false),
            ("user_service.go", "package a\n", false),
            ("gen.go", "package a\n\n//go:build ignore\n", false),
        ] {
            assert_eq!(is_constrained(Path::new(name), text), expected, "{name}");
        }
    }
}
