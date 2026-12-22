//! Parsing of `[provider/]model[:effort]` targets.

use super::ProviderKind;

const VALID_EFFORT_SUFFIXES: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh", "max"];

fn is_valid_effort_token(token: &str) -> bool {
    let lower = token.trim().to_ascii_lowercase();
    VALID_EFFORT_SUFFIXES.contains(&lower.as_str())
}

/// Parse a target string of the form `[provider/]model[:effort]`.
///
/// Only strips a trailing `:effort` suffix when the suffix matches
/// `off|minimal|low|medium|high|xhigh|max`, preserving model tags like `ollama/qwen3:32b`
/// and Bedrock inference IDs like `us.anthropic.claude-sonnet-4-20250514-v1:0`.
pub fn parse_model_target(raw: &str) -> (Option<ProviderKind>, String, Option<String>) {
    parse_model_target_for_provider(raw, None)
}

/// Parse a target string of the form `[provider/]model[:effort]` with an optional explicitly
/// selected provider (`M14`).
///
/// When `explicit_provider` is `Some(exp)` (e.g. `--provider openrouter` or
/// `default_provider = "openrouter"`), a leading `<prefix>/` is stripped ONLY when `prefix`
/// parses to `exp` (so `openrouter/anthropic/claude-sonnet-4` strips only `openrouter/` ->
/// `anthropic/claude-sonnet-4`, while `anthropic/claude-sonnet-4` keeps `anthropic/claude-sonnet-4`
/// intact instead of stripping a different provider's prefix!).
pub fn parse_model_target_for_provider(
    raw: &str,
    explicit_provider: Option<ProviderKind>,
) -> (Option<ProviderKind>, String, Option<String>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (explicit_provider, String::new(), None);
    }

    let (without_effort, effort) = match trimmed.rsplit_once(':') {
        Some((head, tail)) if !head.is_empty() && is_valid_effort_token(tail) => {
            (head, Some(tail.trim().to_ascii_lowercase()))
        }
        _ => (trimmed, None),
    };

    if let Some((prefix, rest)) = without_effort.split_once('/') {
        let rest_trimmed = rest.trim();
        if !rest_trimmed.is_empty() {
            if let Some(prefix_kind) = ProviderKind::parse(prefix) {
                match explicit_provider {
                    Some(exp) if prefix_kind == exp => {
                        return (Some(exp), rest_trimmed.to_owned(), effort);
                    }
                    Some(exp) => {
                        return (Some(exp), without_effort.trim().to_owned(), effort);
                    }
                    None => {
                        return (Some(prefix_kind), rest_trimmed.to_owned(), effort);
                    }
                }
            }
        }
    }

    (explicit_provider, without_effort.trim().to_owned(), effort)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_model_target_handles_prefixes_tags_and_effort_suffixes() {
        assert_eq!(
            parse_model_target("anthropic/claude-sonnet-4-6:high"),
            (
                Some(ProviderKind::Anthropic),
                "claude-sonnet-4-6".to_owned(),
                Some("high".to_owned()),
            )
        );
        assert_eq!(
            parse_model_target("openrouter/anthropic/claude-sonnet-4:medium"),
            (
                Some(ProviderKind::OpenRouter),
                "anthropic/claude-sonnet-4".to_owned(),
                Some("medium".to_owned()),
            )
        );
        assert_eq!(
            parse_model_target("ollama/qwen3:32b"),
            (Some(ProviderKind::Ollama), "qwen3:32b".to_owned(), None)
        );
        assert_eq!(
            parse_model_target("ollama/qwen3:32b:xhigh"),
            (
                Some(ProviderKind::Ollama),
                "qwen3:32b".to_owned(),
                Some("xhigh".to_owned()),
            )
        );
        assert_eq!(
            parse_model_target("gpt-5.4:high"),
            (None, "gpt-5.4".to_owned(), Some("high".to_owned()))
        );
        assert_eq!(
            parse_model_target("bedrock/us.anthropic.claude-sonnet-4-20250514-v1:0"),
            (
                Some(ProviderKind::Bedrock),
                "us.anthropic.claude-sonnet-4-20250514-v1:0".to_owned(),
                None,
            )
        );
    }

    #[test]
    fn m14_explicit_provider_preserves_distinct_vendor_prefix_and_strips_matching_outer() {
        assert_eq!(
            parse_model_target_for_provider(
                "anthropic/claude-sonnet-4",
                Some(ProviderKind::OpenRouter)
            ),
            (
                Some(ProviderKind::OpenRouter),
                "anthropic/claude-sonnet-4".to_owned(),
                None,
            )
        );
        assert_eq!(
            parse_model_target_for_provider(
                "openrouter/anthropic/claude-sonnet-4:medium",
                Some(ProviderKind::OpenRouter)
            ),
            (
                Some(ProviderKind::OpenRouter),
                "anthropic/claude-sonnet-4".to_owned(),
                Some("medium".to_owned()),
            )
        );
        assert_eq!(
            parse_model_target_for_provider(
                "anthropic/claude-sonnet-4:high",
                Some(ProviderKind::OpenRouter)
            ),
            (
                Some(ProviderKind::OpenRouter),
                "anthropic/claude-sonnet-4".to_owned(),
                Some("high".to_owned()),
            )
        );
    }
}
