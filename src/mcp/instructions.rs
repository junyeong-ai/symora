use super::McpProfile;

const COMMON: &str = "\
Symora answers questions about this project's code by declaration rather than by text: where a name is declared, what references or calls it, and what a change reaches. Search for these tools when a task needs one of those; plain text search is enough for prose and unknown strings.

Choosing a tool: `search_symbols` for a name whose file is unknown, `search_ast` for syntax, `search_content` for strings. For a known file use `get_file_overview` or `list_file_symbols`, whose refs option counts every listed declaration's references at once. For one declaration use `get_context`, `get_impact`, `get_hover` or the find_* tools; for a change, `get_diff_impact`.

Naming a target: lines and columns are 1-indexed, and columns count Unicode characters; pass back the positions results give. A symbol path is a name, Class/method, */method or a returned name_path, and a trailing [kind] selects among same-named declarations (Svc[class], not its constructors). Read the echoed target: an anchor_status of not_a_symbol or unavailable means the counts are about no declaration.

Reading an answer: an absent marker is false. truncated means fewer shown than counted, with the count exact. incomplete, coverage_gaps and indexing_degraded make a count a lower bound. stale means refresh the index first. indexing unconfirmed cannot be cleared by retrying except with rust-analyzer; timed_out can, once the server is warm. A pyright started during the call answers from its open files alone, as the first hint says: wait before asking again. member_shadowed and member_unresolved leave references and edit sets short until the hint's remedy is run. callers marked references_derived are uses, not verified calls. config_errors means settings were ignored, so the answer rests on defaults: fix them first. Check the source before editing at a position marked degraded_column.

Zero references does not mean unused, and a caller graph does not show a change is safe: look for registration, reflection, serialization, external callers, and uses through an interface or base class, which a hint names for Python, Rust and C++ alone.

Errors carry code, message and hint. On conflict wait and read again; on cancelled resolve the target again; on unsupported use another source; on server_not_installed or lsp_unavailable call `check_language_support` and read serves, not installed. Installing or configuring a server is the user's step. Hints and next_commands are CLI command lines: call the tool backed by the same command (symora refs is `find_references`), and ask the user to run one that no tool backs.";

const MUTATIONS: &str = "\
Editing: `replace_symbol_body` (the whole definition, signature and decorators included), `insert_before_symbol`, `insert_after_symbol`, `delete_symbol`, `rename_symbol` and `apply_code_action` write source unless dry_run is true. Preview first and check target_symbol, lines and preview. Apply with expect_preview set to the returned preview_id; on conflict, preview again. A rename or code action that fails partway leaves earlier files modified: inspect the files its error names before retrying. Afterwards call `get_diagnostics`, where a status means unknown rather than clean, and run the project's own checks. `build_index` refreshes the index.";

pub fn for_profile(profile: McpProfile) -> String {
    let specific = match profile {
        McpProfile::Full => MUTATIONS,
        McpProfile::ReadOnly => {
            "A stale index needs a refresh through the CLI or a full-profile session for workspace-wide enumeration."
        }
    };
    format!("{COMMON}\n\n{specific}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instructions_reference_only_tools_visible_in_the_profile() {
        for profile in [McpProfile::Full, McpProfile::ReadOnly] {
            let catalog = crate::mcp::visible_catalog(profile);
            let instructions = for_profile(profile);
            let mut rest = instructions.as_str();
            let mut seen = 0;
            while let Some(start) = rest.find('`') {
                let after = &rest[start + 1..];
                let end = after.find('`').expect("balanced tool quotes");
                let name = &after[..end];
                assert!(
                    catalog.iter().any(|tool| tool.name == name),
                    "{profile:?}: {name}"
                );
                seen += 1;
                rest = &after[end + 1..];
            }
            assert!(seen >= 10);
        }
    }

    /// Claude Code shows a server's instructions only up to 4,096 characters
    /// and puts a truncation marker in place of the rest, so whatever the
    /// playbook says past that never reaches the agent. A detail that concerns
    /// one tool belongs in that tool's description, which loads with the tool.
    /// Bytes bound the count in characters and UTF-16 units alike.
    #[test]
    fn instructions_fit_the_host_instruction_limit() {
        for profile in [McpProfile::Full, McpProfile::ReadOnly] {
            let length = for_profile(profile).len();
            assert!(length <= 4096, "{profile:?}: {length} bytes");
        }
    }
}
