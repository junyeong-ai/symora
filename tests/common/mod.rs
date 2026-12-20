use std::path::PathBuf;
use std::process::Command;

pub const SYMORA: &str = env!("CARGO_BIN_EXE_symora");

/// A `symora` command that reads its global configuration from a directory
/// holding none, so a setting in the developer's own `~/.config/symora`
/// cannot change what a test observes. A test that needs a global
/// configuration sets its own `XDG_CONFIG_HOME` over this one.
pub fn symora() -> Command {
    let mut command = Command::new(SYMORA);
    command.env("XDG_CONFIG_HOME", no_global_config());
    // A project a test makes in the system's temporary directory is in no
    // repository's work tree unless the test makes it one, whichever
    // directory holds the temporary one: git looks no higher than it.
    command.env("GIT_CEILING_DIRECTORIES", std::env::temp_dir());
    command
}

pub fn no_global_config() -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("no-global-config")
}

/// An object's lists: an array, or a `Section`, whose `items` is one. Advice
/// (`hints`, `next_commands`), `config_errors`, `coverage_gaps` and the paths
/// an answer is short by qualify the lists, so they are none.
fn is_list(key: &str, value: &serde_json::Value) -> bool {
    const QUALIFYING: &[&str] = &[
        "config_errors",
        "coverage_gaps",
        "unread_paths",
        "unmeasured_files",
        "hints",
        "next_commands",
    ];
    !QUALIFYING.contains(&key) && (value.is_array() || value.get("items").is_some())
}

/// Every field of an object that is no list precedes its lists, so a reader
/// that sees only the head of a response still has what qualifies them.
pub fn assert_qualifiers_lead(value: &serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            let mut first_list: Option<&str> = None;
            for (key, child) in map {
                if is_list(key, child) {
                    first_list.get_or_insert(key);
                } else if let Some(list) = first_list {
                    panic!("`{key}` follows the list `{list}`: {value}");
                }
                assert_qualifiers_lead(child);
            }
        }
        serde_json::Value::Array(values) => values.iter().for_each(assert_qualifiers_lead),
        _ => {}
    }
}

/// Every list shown short of its count says why in its own hints: the cap
/// that cut it and how to see the rest. A list the size fitter cut is the
/// exception, since the fitter's one hint, naming `output.max_response_chars`,
/// lands on the response's largest list.
pub fn assert_truncation_explained(value: &serde_json::Value) {
    fn walk(value: &serde_json::Value, fitted: bool) {
        match value {
            serde_json::Value::Object(map) => {
                let truncated = map.get("truncated") == Some(&serde_json::Value::Bool(true))
                    && map.get("count").is_some_and(serde_json::Value::is_u64);
                let hinted = map
                    .get("hints")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|hints| !hints.is_empty());
                if truncated && !hinted && !fitted {
                    panic!("a truncated list names no cause: {value}");
                }
                map.values().for_each(|child| walk(child, fitted));
            }
            serde_json::Value::Array(values) => values.iter().for_each(|child| walk(child, fitted)),
            _ => {}
        }
    }
    walk(
        value,
        value.to_string().contains("output.max_response_chars"),
    );
}

/// Parse a response and hold it to the qualifier-order and truncation
/// contracts.
pub fn parse_response(stdout: &[u8]) -> serde_json::Result<serde_json::Value> {
    let value = serde_json::from_slice(stdout)?;
    assert_qualifiers_lead(&value);
    assert_truncation_explained(&value);
    Ok(value)
}
