use crate::infra::text_search_for;
use crate::models::symbol::Language;

/// LSP feature categories
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LspFeature {
    /// textDocument/documentSymbol
    FindSymbol,
    /// textDocument/references
    FindReferences,
    /// textDocument/definition
    GotoDefinition,
    /// textDocument/typeDefinition
    GotoTypeDefinition,
    /// textDocument/implementation
    FindImplementations,
    /// textDocument/hover
    Hover,
    /// textDocument/publishDiagnostics
    Diagnostics,
    /// textDocument/rename
    Rename,
    /// callHierarchy/incomingCalls
    IncomingCalls,
    /// callHierarchy/outgoingCalls
    OutgoingCalls,
}

impl LspFeature {
    /// Get human-readable name for the feature
    pub fn display_name(&self) -> &'static str {
        match self {
            Self::FindSymbol => "find symbol",
            Self::FindReferences => "find references",
            Self::GotoDefinition => "go to definition",
            Self::GotoTypeDefinition => "go to type definition",
            Self::FindImplementations => "find implementations",
            Self::Hover => "hover",
            Self::Diagnostics => "diagnostics",
            Self::Rename => "rename",
            Self::IncomingCalls => "incoming calls",
            Self::OutgoingCalls => "outgoing calls",
        }
    }
}

/// Support level for a feature
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupportLevel {
    /// Fully supported and tested
    Full,
    /// Partially supported or unreliable
    Partial,
    /// Not supported by the language server
    None,
}

/// Get the support level for a feature in a specific language
pub fn get_support_level(language: Language, feature: LspFeature) -> SupportLevel {
    use LspFeature::*;
    use SupportLevel::*;

    match (language, feature) {
        // Rust (rust-analyzer) - excellent support
        (Language::Rust, _) => Full,

        // C/C++ (clangd) - excellent support
        (Language::Cpp, IncomingCalls) => Partial,
        (Language::Cpp, OutgoingCalls) => None,
        (Language::Cpp, _) => Full,

        // Go (gopls) - excellent support
        (Language::Go, _) => Full,

        // TypeScript/JavaScript (tsc) - excellent support
        (Language::TypeScript | Language::JavaScript, _) => Full,

        // Python (ty) - excellent support
        (Language::Python, _) => Full,

        // Java (jdtls) - excellent support
        (Language::Java, _) => Full,

        // Kotlin (kotlin-lsp) - class-level only
        (Language::Kotlin, FindSymbol) => Partial,
        (Language::Kotlin, FindReferences) => Partial,
        (Language::Kotlin, FindImplementations) => None,
        (Language::Kotlin, GotoTypeDefinition) => Partial,
        (Language::Kotlin, IncomingCalls | OutgoingCalls) => None,
        (Language::Kotlin, Rename) => Partial,
        (Language::Kotlin, _) => Full,

        // PHP (intelephense) - rename requires premium
        (Language::PHP, Rename) => None,
        (Language::PHP, FindImplementations) => None,
        (Language::PHP, IncomingCalls | OutgoingCalls) => None,
        (Language::PHP, _) => Full,

        // C# (csharp-ls) - requires installation
        (Language::CSharp, _) => Partial,

        // Default for other languages
        _ => Partial,
    }
}

/// What a suggestion holds in the place of the name asked about.
const SYMBOL: &str = "\"<symbol>\"";

/// What to run instead when a server cannot answer a feature. It is followed
/// as written, so every command it names must be one the CLI accepts.
pub fn get_alternative_suggestion(language: Language, feature: LspFeature) -> String {
    use LspFeature::*;

    match (language, feature) {
        // PHP alternatives
        (Language::PHP, Rename) => {
            format!(
                "Rename requires Intelephense Premium. Try: {}",
                text_search_for(SYMBOL)
            )
        }
        (Language::PHP, FindImplementations) => "Try: symora refs <location>".into(),

        // Kotlin alternatives
        (Language::Kotlin, FindSymbol) => {
            "Only class-level symbols. Try: symora --deterministic symbols <file>".into()
        }
        (Language::Kotlin, FindReferences) => {
            format!(
                "References may be incomplete. Try: {}",
                text_search_for(SYMBOL)
            )
        }
        (Language::Kotlin, FindImplementations | IncomingCalls | OutgoingCalls) => {
            "Try: symora refs <location>".into()
        }

        // C/C++ alternatives
        (Language::Cpp, OutgoingCalls) => {
            "Outgoing calls not supported by clangd. Try: symora refs <location>".into()
        }

        // Default
        _ => default_alternative(feature),
    }
}

/// What answers in a feature's place whatever the language: the commands
/// that read the tree or the text rather than this request.
fn default_alternative(feature: LspFeature) -> String {
    use LspFeature::*;

    match feature {
        FindSymbol => "Try: symora --deterministic symbols <file>",
        FindReferences => return format!("Try: {}", text_search_for(SYMBOL)),
        GotoDefinition => "Try: symora search symbols \"<symbol>\"",
        GotoTypeDefinition => "Try: symora hover <location> or symora def <location>",
        FindImplementations | IncomingCalls => "Try: symora refs <location>",
        OutgoingCalls => "Read the calls in its body: symora search symbols \"<symbol>\" --body",
        Hover => "Try: symora search symbols \"<symbol>\" --signature",
        Diagnostics => "Run the project's own compiler or linter for the file's diagnostics.",
        Rename => return format!("Find its occurrences with: {}", text_search_for(SYMBOL)),
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rust_full_support() {
        assert_eq!(
            get_support_level(Language::Rust, LspFeature::FindImplementations),
            SupportLevel::Full
        );
    }

    #[test]
    fn every_suggested_command_parses() {
        use LspFeature::*;

        let features = [
            FindSymbol,
            FindReferences,
            GotoDefinition,
            GotoTypeDefinition,
            FindImplementations,
            Hover,
            Diagnostics,
            Rename,
            IncomingCalls,
            OutgoingCalls,
        ];
        for language in Language::all() {
            for feature in features {
                crate::cli::assert_named_commands_parse(&get_alternative_suggestion(
                    language, feature,
                ));
            }
        }
    }

    /// A server that lacks a feature is answered with what to do instead, in
    /// every language: a command that answers without the request, or for
    /// diagnostics, the project's own checks.
    #[test]
    fn every_feature_a_server_can_lack_names_what_to_run_instead() {
        use LspFeature::*;

        for language in Language::all() {
            for feature in [
                FindSymbol,
                FindReferences,
                GotoDefinition,
                GotoTypeDefinition,
                FindImplementations,
                Hover,
                Rename,
                IncomingCalls,
                OutgoingCalls,
            ] {
                let suggestion = get_alternative_suggestion(language, feature);
                assert!(
                    suggestion.contains("symora ") || suggestion.contains(&text_search_for(SYMBOL)),
                    "{language:?} {feature:?}: {suggestion}"
                );
            }
            assert!(get_alternative_suggestion(language, Diagnostics).contains("compiler"));
        }
    }
}
