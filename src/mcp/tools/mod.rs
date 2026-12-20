use std::sync::LazyLock;

use serde_json::Value;

use crate::app::App;
use crate::cli::OutputError;

use super::McpProfile;
use super::protocol::ToolDefinition;
use rmcp::model::ContentBlock as Content;

mod catalog;
mod handlers;
mod schema;

static CATALOG: LazyLock<Vec<ToolDefinition>> = LazyLock::new(catalog::build_catalog);

pub fn catalog() -> &'static [ToolDefinition] {
    &CATALOG
}

/// The catalog filtered to what `profile` exposes. `catalog()` stays the
/// single unfiltered source; this is a pure view over it.
pub fn visible_catalog(profile: McpProfile) -> Vec<ToolDefinition> {
    catalog()
        .iter()
        .filter(|tool| profile.allows(tool))
        .cloned()
        .collect()
}

/// Tool result for the MCP `tools/call` response: the captured command
/// output, the parsed JSON for `structuredContent`, and the truthful
/// `isError` flag.
pub struct ToolOutput {
    pub content: Vec<Content>,
    pub structured: Option<Value>,
    pub is_error: bool,
}

/// Enforce the `additionalProperties: false` every catalog schema
/// advertises: an argument key the schema doesn't declare is rejected
/// with the accepted set, never silently dropped — a typo'd key that
/// silently falls back to another addressing mode would edit the wrong
/// target. Null/absent arguments (the zero-argument call shape) pass
/// through; non-object shapes fall to the handler's own parsing.
fn check_unknown_arguments(tool: &ToolDefinition, arguments: &Value) -> Result<(), OutputError> {
    let Some(args) = arguments.as_object() else {
        return Ok(());
    };
    let Some(props) = tool
        .input_schema
        .get("properties")
        .and_then(Value::as_object)
    else {
        return Ok(());
    };
    if let Some(unknown) = args.keys().find(|k| !props.contains_key(k.as_str())) {
        let mut accepted: Vec<&str> = props.keys().map(String::as_str).collect();
        accepted.sort_unstable();
        return Err(OutputError::invalid(format!(
            "Unknown argument '{unknown}' for tool '{}'",
            tool.name
        ))
        .with_hint(format!("Accepted arguments: {}", accepted.join(", "))));
    }
    Ok(())
}

pub async fn dispatch(
    name: &str,
    arguments: Value,
    app: &App,
    profile: McpProfile,
) -> Result<ToolOutput, OutputError> {
    if let Some(tool) = catalog().iter().find(|t| t.name == name) {
        // The profile gates calls, not just the advertised list — a hidden
        // tool that still dispatches would make the boundary cosmetic.
        if !profile.allows(tool) {
            return Err(OutputError::unsupported(format!(
                "Tool '{name}' is excluded by the read-only profile"
            )));
        }
        check_unknown_arguments(tool, &arguments)?;
    }

    let captured = handlers::dispatch(name, arguments, app, profile)
        .await
        .map_err(OutputError::from)?;
    // A body that is one JSON object doubles as `structuredContent`.
    let structured = serde_json::from_str::<Value>(&captured.body)
        .ok()
        .filter(Value::is_object);
    Ok(ToolOutput {
        content: vec![Content::text(captured.body)],
        structured,
        is_error: captured.errored,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn symbol_search_reports_invalid_kind_as_a_tool_error() {
        let dir = tempfile::tempdir().unwrap();
        let app = App::new_at(
            dir.path().to_path_buf(),
            crate::cli::OutputOptions::default(),
            crate::app::Wiring {
                use_daemon: false,
                deterministic: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let result = dispatch(
            "search_symbols",
            serde_json::json!({"query": "Probe", "kind": "nonsense"}),
            &app,
            McpProfile::ReadOnly,
        )
        .await
        .unwrap();
        assert!(result.is_error);
        assert_eq!(
            result.structured.unwrap()["error"]["code"],
            "invalid_argument"
        );
    }

    /// A read-only server writes nothing, so its symbol search leaves a git
    /// work tree no index was built for as it found it, while reading its
    /// declarations. The full profile's search builds one there, which
    /// is what makes the read-only half a test of the gate rather than of an
    /// environment where no build could run.
    #[tokio::test]
    async fn a_read_only_search_builds_no_index_where_a_full_one_does() {
        for (profile, builds) in [(McpProfile::Full, true), (McpProfile::ReadOnly, false)] {
            let dir = tempfile::tempdir().unwrap();
            let init = std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(dir.path())
                .status()
                .unwrap();
            assert!(init.success());
            std::fs::write(dir.path().join("lib.rs"), "pub fn helper_alpha() {}\n").unwrap();
            let app = App::new_at(
                dir.path().to_path_buf(),
                crate::cli::OutputOptions::default(),
                crate::app::Wiring {
                    use_daemon: false,
                    deterministic: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let answer = dispatch(
                "search_symbols",
                serde_json::json!({"query": "helper_alpha"}),
                &app,
                profile,
            )
            .await
            .unwrap()
            .structured
            .unwrap();
            assert!(answer.get("error").is_none(), "{profile:?}: {answer}");
            assert_eq!(
                dir.path().join(".symora").exists(),
                builds,
                "{profile:?}: {answer}"
            );
            match builds {
                true => assert_eq!(answer["items"][0]["backend"], "index", "{answer}"),
                false => {
                    assert_eq!(answer["count"], 1, "{answer}");
                    assert_eq!(answer["items"][0]["backend"], "ast", "{answer}");
                }
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn explicit_content_paths_preserve_project_relative_paths_and_reject_empty_scope() {
        let dir = tempfile::tempdir().unwrap();
        let actual = dir.path().join("actual");
        std::fs::create_dir_all(actual.join(".claude")).unwrap();
        std::fs::write(actual.join(".claude/guide.md"), "scope marker\n").unwrap();
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&actual, &alias).unwrap();
        let app = App::new_at(
            alias,
            crate::cli::OutputOptions::default(),
            crate::app::Wiring {
                use_daemon: false,
                deterministic: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let result = dispatch(
            "search_content",
            serde_json::json!({"query": "scope marker", "path": [".claude"]}),
            &app,
            McpProfile::ReadOnly,
        )
        .await
        .unwrap();
        assert!(!result.is_error);
        assert_eq!(
            result.structured.unwrap()["items"][0]["file"],
            ".claude/guide.md"
        );
        let empty = dispatch(
            "search_content",
            serde_json::json!({"query": "scope marker", "path": []}),
            &app,
            McpProfile::ReadOnly,
        )
        .await
        .unwrap();
        assert!(empty.is_error);
        assert_eq!(
            empty.structured.unwrap()["error"]["code"],
            "invalid_argument"
        );
    }

    #[tokio::test]
    async fn edit_payloads_are_literal_even_when_they_are_a_dash() {
        for (name, field, expected) in [
            ("replace_symbol_body", "body", "-\n"),
            (
                "insert_before_symbol",
                "code",
                "-\nhello() {\n  echo hi\n}\n",
            ),
            (
                "insert_after_symbol",
                "code",
                "hello() {\n  echo hi\n}\n-\n",
            ),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let file = directory.path().join("a.sh");
            let original = "hello() {\n  echo hi\n}\n";
            std::fs::write(&file, original).unwrap();
            let app = App::new_at(
                directory.path().to_path_buf(),
                crate::cli::OutputOptions::default(),
                crate::app::Wiring {
                    use_daemon: false,
                    deterministic: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let mut preview_id = None;
            for dry_run in [true, false] {
                let mut arguments = serde_json::json!({
                    "file": "a.sh", "symbol": "hello", "dry_run": dry_run,
                });
                arguments[field] = Value::String("-".to_string());
                if !dry_run {
                    arguments["expect_preview"] = Value::String(preview_id.take().unwrap());
                }
                let result = dispatch(name, arguments, &app, McpProfile::Full)
                    .await
                    .unwrap();
                assert!(!result.is_error, "{}", result.structured.unwrap());
                if dry_run {
                    let result = result.structured.unwrap();
                    assert!(result["preview"].as_str().unwrap().contains("+-"));
                    preview_id = Some(result["preview_id"].as_str().unwrap().to_string());
                    assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
                } else {
                    assert_eq!(std::fs::read_to_string(&file).unwrap(), expected);
                }
            }
        }
    }

    #[test]
    fn sdk_catalog_preserves_the_cli_contract() {
        for tool in catalog() {
            let converted = rmcp::model::Tool::from(tool);
            assert_eq!(
                serde_json::to_value(converted).unwrap(),
                serde_json::to_value(tool).unwrap()
            );
        }
    }

    #[test]
    fn catalog_lists_all_dispatchable_tools() {
        let names: Vec<&str> = catalog().iter().map(|t| t.name).collect();
        for name in &names {
            assert!(!name.is_empty());
        }
        for required in [
            "get_project_overview",
            "get_file_overview",
            "search_symbols",
            "search_content",
            "list_file_symbols",
            "find_definition",
            "find_references",
            "find_callers",
            "find_callees",
            "find_call_path",
            "find_implementations",
            "get_hover",
            "get_context",
            "get_impact",
            "get_diff_impact",
            "get_diagnostics",
            "rename_symbol",
            "list_code_actions",
            "apply_code_action",
            "replace_symbol_body",
            "insert_before_symbol",
            "insert_after_symbol",
            "delete_symbol",
        ] {
            assert!(names.contains(&required), "tool catalog missing {required}");
        }
    }

    /// The human-readable mutation warning and the typed annotation are
    /// one fact stated twice; this biconditional keeps them from
    /// drifting in either direction across the whole catalog.
    #[test]
    fn mutation_warnings_and_annotations_agree() {
        for tool in catalog() {
            let advertised = tool.description.contains("Mutates");
            let mutating = !tool.annotations.read_only_hint;
            assert_eq!(
                advertised, mutating,
                "{}: description 'Mutates' marker and readOnlyHint disagree",
                tool.name,
            );
        }
    }

    #[test]
    fn read_only_profile_filters_exactly_the_mutating_tools() {
        let visible = visible_catalog(McpProfile::ReadOnly);
        assert!(visible.iter().all(|t| t.annotations.read_only_hint));
        let hidden = catalog().len() - visible.len();
        let mutating = catalog()
            .iter()
            .filter(|t| !t.annotations.read_only_hint)
            .count();
        assert_eq!(hidden, mutating);
        assert!(mutating >= 5, "expected the editing tools to be mutating");
    }

    /// Every tool that advertises an output schema must stay error-tolerant: no
    /// `additionalProperties: false` (which would reject the handled-failure
    /// `{ "error": ... }` envelope and any forward-compatible field) and an
    /// explicit `error` property — so a tool's own error response always
    /// validates against its declared output schema.
    #[test]
    fn output_schemas_accommodate_the_error_envelope() {
        for tool in catalog() {
            let Some(schema) = &tool.output_schema else {
                continue;
            };
            assert_ne!(
                schema.get("additionalProperties"),
                Some(&serde_json::json!(false)),
                "{}: output schema must not set additionalProperties:false — it would \
                 reject the tool's own {{error}} envelope",
                tool.name,
            );
            assert!(
                schema
                    .get("properties")
                    .and_then(|p| p.get("error"))
                    .is_some(),
                "{}: output schema must declare an `error` property so a handled \
                 failure validates",
                tool.name,
            );
        }
    }

    #[test]
    fn output_schemas_accept_serialized_indexing_states() {
        let states = [
            crate::models::lsp::IndexingDegradation::TimedOut,
            crate::models::lsp::IndexingDegradation::Unconfirmed,
        ];
        let reference_schema = tool("find_references").output_schema.as_ref().unwrap();
        assert!(reference_schema["properties"]["indexing"]["enum"].is_array());
        for tool in catalog() {
            let Some(allowed) = tool
                .output_schema
                .as_ref()
                .and_then(|s| s["properties"]["indexing"]["enum"].as_array())
            else {
                continue;
            };
            for state in states {
                let serialized = serde_json::to_value(state).unwrap();
                assert!(
                    allowed.contains(&serialized),
                    "{}: output schema rejects indexing: {serialized}",
                    tool.name
                );
            }
        }
    }

    fn tool(name: &str) -> &'static ToolDefinition {
        catalog()
            .iter()
            .find(|t| t.name == name)
            .unwrap_or_else(|| panic!("tool catalog missing {name}"))
    }

    fn required_of(tool: &ToolDefinition) -> Vec<&str> {
        tool.input_schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect()
    }

    /// The edit tools advertise both addressing modes, so neither `symbol` nor
    /// `line` is individually required — `file` is the only required BASE field
    /// (exactly-one-of is enforced in the handler). The writing tools also
    /// require their mandatory payload field (body/code), pinned separately in
    /// `mandatory_handler_fields_are_advertised_required`; `delete_symbol` has no
    /// extra mandatory field, so its required set is exactly `[file]`.
    #[test]
    fn edit_tools_advertise_symbol_addressing() {
        for name in [
            "replace_symbol_body",
            "insert_before_symbol",
            "insert_after_symbol",
            "delete_symbol",
        ] {
            let tool = tool(name);
            assert!(
                tool.description.contains("exactly one of symbol or line"),
                "{name}: the description states the addressing rule the schema cannot"
            );
            let required = required_of(tool);
            assert!(required.contains(&"file"), "{name}: must require file");
            assert!(
                !required.contains(&"symbol") && !required.contains(&"line"),
                "{name}: neither symbol nor line is individually required (exactly-one-of)"
            );
            let props = tool.input_schema["properties"].as_object().unwrap();
            for prop in ["symbol", "line", "column"] {
                assert!(props.contains_key(prop), "{name}: missing property {prop}");
            }
        }
        assert_eq!(
            required_of(tool("delete_symbol")),
            ["file"],
            "delete_symbol has no extra mandatory field, so required is exactly [file]"
        );
        for name in [
            "find_definition",
            "find_references",
            "find_callers",
            "find_callees",
            "find_call_path",
            "find_implementations",
            "get_hover",
            "get_context",
            "get_impact",
            "rename_symbol",
            "list_code_actions",
            "apply_code_action",
        ] {
            assert!(
                required_of(tool(name)).contains(&"line"),
                "{name}: location tools keep requiring line"
            );
        }
    }

    /// The location schema is split by omitted-column semantics: symbol-level
    /// tools address the symbol on the line for an omitted column, position-exact
    /// tools resolve at the literal column. The two families share an identical
    /// `{file, line, column}` shape, so only the `column` description tells them
    /// apart — this biconditional pins each tool to its family, so a tool wired
    /// to the wrong schema fails here instead of drifting silently.
    #[test]
    fn location_tools_advertise_their_column_semantics() {
        let column_desc = |name: &str| -> String {
            tool(name).input_schema["properties"]["column"]["description"]
                .as_str()
                .unwrap_or_else(|| panic!("{name}: column property missing a description"))
                .to_string()
        };

        // Position-exact: an omitted column resolves at the literal column.
        for name in [
            "find_definition",
            "get_hover",
            "rename_symbol",
            "list_code_actions",
            "apply_code_action",
        ] {
            let desc = column_desc(name);
            assert!(
                desc.contains("does not resolve to a symbol"),
                "{name}: position-exact tool must advertise position-exact column semantics, got: {desc}",
            );
        }

        // Symbol-level: an omitted column addresses the symbol on the line.
        for name in [
            "find_references",
            "find_callers",
            "find_callees",
            "find_call_path",
            "find_implementations",
            "get_context",
            "get_impact",
        ] {
            let desc = column_desc(name);
            assert!(
                desc.contains("address the symbol on the line"),
                "{name}: symbol-level tool must advertise symbol-level column semantics, got: {desc}",
            );
        }
    }

    /// Every tool whose handler input has a mandatory (non-Option, no-default)
    /// field beyond the base file/line must advertise it as required — otherwise
    /// a schema-conformant client omits it and hits a runtime "missing field"
    /// error from deserialization. Pins the whole class so a new `with_extra`
    /// mandatory field cannot silently regress to optional.
    #[test]
    fn mandatory_handler_fields_are_advertised_required() {
        for (name, field) in [
            ("find_call_path", "to"),
            ("rename_symbol", "new_name"),
            ("apply_code_action", "title"),
            ("replace_symbol_body", "body"),
            ("insert_before_symbol", "code"),
            ("insert_after_symbol", "code"),
        ] {
            assert!(
                required_of(tool(name)).contains(&field),
                "{name}: handler field `{field}` is non-Option but the schema does not mark it required"
            );
        }
    }

    #[test]
    fn unknown_arguments_are_rejected_structurally() {
        use serde_json::json;

        let err = check_unknown_arguments(
            tool("delete_symbol"),
            &json!({"file": "a.rs", "symbol": "Foo", "bogus": 1}),
        )
        .unwrap_err();
        assert!(matches!(err.code, crate::cli::ErrorCode::InvalidArgument));
        assert!(err.message.contains("bogus"));
        assert!(err.hint.unwrap().contains("file"));

        assert!(
            check_unknown_arguments(
                tool("delete_symbol"),
                &json!({"file": "a.rs", "symbol": "Foo"})
            )
            .is_ok()
        );
        assert!(check_unknown_arguments(tool("delete_symbol"), &Value::Null).is_ok());
        assert!(
            check_unknown_arguments(tool("get_project_overview"), &json!({"anything": true}))
                .is_err()
        );
        assert!(
            check_unknown_arguments(
                tool("get_file_overview"),
                &json!({"path": "a.rs", "depth": 2, "tests_limit": 4}),
            )
            .is_ok()
        );
    }

    /// The fields a handler input struct deserializes and the properties
    /// its catalog schema advertises must be the same set, in both
    /// directions: `check_unknown_arguments` rejects undeclared keys, so
    /// an unadvertised field would be unreachable at runtime, and an
    /// advertised property no struct consumes would be silently dropped
    /// by serde. Walks the whole catalog so no tool can drift silently.
    #[test]
    fn handler_input_fields_match_advertised_properties_exactly() {
        for tool in catalog() {
            let fields = handlers::input_fields(tool.name)
                .unwrap_or_else(|| panic!("{}: no input-field row in handlers.rs", tool.name));
            let props = tool.input_schema["properties"].as_object().unwrap();
            let mut consumed: Vec<&str> = fields.to_vec();
            consumed.sort_unstable();
            let mut advertised: Vec<&str> = props.keys().map(String::as_str).collect();
            advertised.sort_unstable();
            assert_eq!(
                consumed, advertised,
                "{}: handler input fields and advertised catalog properties \
                 must be the same set",
                tool.name,
            );
        }
    }

    /// The complementary direction: an args object populating every
    /// advertised property (dummy value per declared type) must
    /// deserialize into the handler's input struct. A required struct
    /// field missing from the catalog (and the `input_fields` registry)
    /// fails here as a missing-field error; so does a type mismatch
    /// between a property's declared type and its struct field.
    #[test]
    fn advertised_properties_deserialize_into_handler_inputs() {
        use serde_json::json;

        for tool in catalog() {
            let props = tool.input_schema["properties"].as_object().unwrap();
            let mut args = serde_json::Map::new();
            for (name, schema) in props {
                let value = match schema["type"].as_str().unwrap() {
                    "string" => json!("dummy"),
                    "integer" => json!(1),
                    "boolean" => json!(true),
                    "array" => json!([]),
                    other => panic!("{}.{name}: unhandled property type {other}", tool.name),
                };
                args.insert(name.clone(), value);
            }
            handlers::deserialize_input(tool.name, Value::Object(args))
                .unwrap_or_else(|| panic!("{}: no input-deserialize row in handlers.rs", tool.name))
                .unwrap_or_else(|e| {
                    panic!(
                        "{}: advertised properties failed to deserialize into the \
                         handler input struct: {e}",
                        tool.name
                    )
                });
        }
    }
}
