use serde_json::{Value, json};

/// What symora needs otherwise than rust-analyzer does by default. Its defaults
/// change with its versions, and one repeated here would hold it to an old one.
pub(super) fn rust_init_options() -> Value {
    json!({
        "cargo": {
            // Code behind a feature is the project's too.
            "features": "all",
            // By default it assumes `miri` as well, which leaves out the code
            // that every ordinary build has under `#[cfg(not(miri))]`.
            "cfgs": ["debug_assertions"]
        },
        // Diagnostics are pulled, and a pull answers from rust-analyzer's own
        // analysis. A cargo check run would add results only as publishes,
        // which carry no sign of the content they checked.
        "checkOnSave": false,
        // A name, a field or a method that does not exist is told by these
        // alone (1.101.0).
        "diagnostics": { "experimental": { "enable": true } }
    })
}
