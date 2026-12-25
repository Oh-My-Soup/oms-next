//! Default provider endpoints and normalization of endpoint overrides.

use super::{ProviderKind, discovery::non_empty_env};

fn default_endpoint_for_provider(kind: ProviderKind, model_id: &str) -> String {
    match kind {
        ProviderKind::OpenAi => {
            if let Some(base) = non_empty_env("OPENAI_BASE_URL") {
                normalize_openai_endpoint(&base)
            } else {
                "https://api.openai.com/v1/responses".to_owned()
            }
        }
        ProviderKind::Anthropic => {
            if let Some(base) = non_empty_env("ANTHROPIC_BASE_URL") {
                normalize_anthropic_endpoint(&base)
            } else {
                "https://api.anthropic.com/v1/messages".to_owned()
            }
        }
        ProviderKind::Google => non_empty_env("GEMINI_API_BASE_URL")
            .or_else(|| non_empty_env("GOOGLE_GEMINI_BASE_URL"))
            .unwrap_or_else(|| "https://generativelanguage.googleapis.com/v1beta".to_owned()),
        ProviderKind::Bedrock => {
            let base =
                non_empty_env("AWS_BEDROCK_ENDPOINT").or_else(|| non_empty_env("BEDROCK_BASE_URL"));
            #[cfg(feature = "provider-bedrock")]
            {
                let profile =
                    non_empty_env("AWS_PROFILE").or_else(|| non_empty_env("AWS_DEFAULT_PROFILE"));
                let guardrail_id = non_empty_env("BEDROCK_GUARDRAIL_ID");
                let named_region = base
                    .as_deref()
                    .and_then(oms_provider_bedrock::extract_aws_regional_bedrock_host_region);
                let region = oms_provider_bedrock::resolve_bedrock_region(
                    model_id,
                    named_region.as_deref(),
                    profile.as_deref(),
                    guardrail_id.as_deref(),
                    base.as_deref(),
                );
                oms_provider_bedrock::resolve_bedrock_converse_endpoint(
                    &region,
                    model_id,
                    base.as_deref(),
                )
                // An address that is not valid must not lead to another server. The provider
                // refuses it.
                .unwrap_or_else(|_| {
                    base.unwrap_or_else(|| {
                        format!(
                            "https://bedrock-runtime.{region}.amazonaws.com/model/{model_id}/converse-stream"
                        )
                    })
                })
            }
            #[cfg(not(feature = "provider-bedrock"))]
            {
                if let Some(base) = base {
                    base
                } else {
                    let region = non_empty_env("AWS_REGION")
                        .or_else(|| non_empty_env("AWS_DEFAULT_REGION"))
                        .unwrap_or_else(|| "us-east-1".to_owned());
                    format!(
                        "https://bedrock-runtime.{region}.amazonaws.com/model/{model_id}/converse-stream"
                    )
                }
            }
        }
        ProviderKind::Ollama => {
            let base = non_empty_env("OLLAMA_HOST")
                .or_else(|| non_empty_env("OLLAMA_BASE_URL"))
                .unwrap_or_else(|| "http://127.0.0.1:11434".to_owned());
            normalize_ollama_endpoint(&base)
        }
        ProviderKind::Azure => {
            if let Some(ep) = non_empty_env("AZURE_OPENAI_ENDPOINT")
                .or_else(|| non_empty_env("AZURE_OPENAI_BASE_URL"))
            {
                ep
            } else if let Some(res) = non_empty_env("AZURE_OPENAI_RESOURCE_NAME") {
                format!("https://{res}.openai.azure.com/openai/v1/responses")
            } else {
                "https://<resource>.openai.azure.com/openai/v1/responses".to_owned()
            }
        }
        ProviderKind::Vertex => {
            if let Some(ov) = non_empty_env("VERTEX_ENDPOINT")
                .or_else(|| non_empty_env("VERTEX_ENDPOINT_OVERRIDE"))
            {
                normalize_vertex_base_url(&ov)
            } else {
                let project =
                    non_empty_env("GOOGLE_CLOUD_PROJECT").unwrap_or_else(|| "<project>".to_owned());
                let location =
                    non_empty_env("GOOGLE_CLOUD_LOCATION").unwrap_or_else(|| "global".to_owned());
                let host = if location == "global" {
                    "aiplatform.googleapis.com".to_owned()
                } else if location == "us" || location == "eu" {
                    format!("aiplatform.{location}.rep.googleapis.com")
                } else {
                    format!("{location}-aiplatform.googleapis.com")
                };
                format!(
                    "https://{host}/v1/projects/{project}/locations/{location}/publishers/google/models/{model_id}:streamGenerateContent?alt=sse"
                )
            }
        }
        ProviderKind::OpenRouter => {
            let base = non_empty_env("OPENROUTER_BASE_URL")
                .unwrap_or_else(|| "https://openrouter.ai/api/v1/chat/completions".to_owned());
            normalize_openrouter_endpoint(&base)
        }
        ProviderKind::Xai => {
            if let Some(base) = non_empty_env("XAI_BASE_URL") {
                normalize_xai_endpoint_str(&base)
            } else {
                let base = match non_empty_env("XAI_REGION")
                    .as_deref()
                    .map(str::to_ascii_lowercase)
                    .as_deref()
                {
                    Some("us-east-1") => "https://us-east-1.api.x.ai/v1",
                    Some("eu-west-1") => "https://eu-west-1.api.x.ai/v1",
                    _ => "https://api.x.ai/v1",
                };
                format!("{base}/chat/completions")
            }
        }
        ProviderKind::Copilot => {
            if let Some(base) = non_empty_env("COPILOT_API_BASE_URL") {
                normalize_copilot_endpoint(&base)
            } else if let Some(enterprise_host) = non_empty_env("COPILOT_ENTERPRISE_HOST") {
                copilot_enterprise_default_endpoint(&enterprise_host)
            } else {
                "https://api.githubcopilot.com/chat/completions".to_owned()
            }
        }
    }
}

fn normalize_openai_endpoint(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    #[cfg(feature = "provider-openai")]
    {
        if let Some(kind) = oms_provider_openai::OpenAiApiKind::from_endpoint(trimmed) {
            return kind.resolve_endpoint(trimmed);
        }
    }
    if trimmed.ends_with("/codex/responses")
        || trimmed.ends_with("/responses")
        || trimmed.ends_with("/chat/completions")
    {
        trimmed.to_owned()
    } else if trimmed.ends_with("/codex") {
        format!("{trimmed}/responses")
    } else if trimmed.ends_with("/backend-api") {
        format!("{trimmed}/codex/responses")
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/responses")
    } else {
        format!("{trimmed}/v1/responses")
    }
}

fn copilot_enterprise_default_endpoint(raw: &str) -> String {
    #[cfg(feature = "provider-copilot")]
    {
        match oms_provider_copilot::CopilotHost::from_optional_enterprise(Some(raw)) {
            Ok(host) => normalize_copilot_endpoint(&host.default_copilot_api_base_url()),
            Err(_) => "https://api.githubcopilot.com/chat/completions".to_owned(),
        }
    }
    #[cfg(not(feature = "provider-copilot"))]
    {
        let trimmed = raw
            .trim()
            .trim_start_matches("https://")
            .trim_end_matches('/')
            .to_ascii_lowercase();
        if trimmed.is_empty()
            || matches!(
                trimmed.as_str(),
                "github.com" | "www.github.com" | "api.github.com"
            )
            || trimmed.contains(['/', '?', '#', '@', '\\'])
        {
            "https://api.githubcopilot.com/chat/completions".to_owned()
        } else if trimmed.starts_with("copilot-api.") {
            format!("https://{trimmed}/chat/completions")
        } else {
            format!("https://copilot-api.{trimmed}/chat/completions")
        }
    }
}

pub(super) fn normalize_copilot_endpoint(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        "https://api.githubcopilot.com/chat/completions".to_owned()
    } else if trimmed.ends_with("/chat/completions") || trimmed.ends_with("/responses") {
        trimmed.to_owned()
    } else {
        format!("{trimmed}/chat/completions")
    }
}

pub(super) fn normalize_anthropic_endpoint(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.ends_with("/messages") {
        trimmed.to_owned()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/messages")
    } else {
        format!("{trimmed}/v1/messages")
    }
}

fn normalize_ollama_endpoint(raw: &str) -> String {
    let mut trimmed = raw.trim().trim_end_matches('/');
    if let Some(rest) = trimmed.strip_suffix("/api/chat") {
        trimmed = rest.trim_end_matches('/');
    } else if let Some(rest) = trimmed.strip_suffix("/api") {
        trimmed = rest.trim_end_matches('/');
    }
    if trimmed.is_empty() {
        "http://127.0.0.1:11434/api/chat".to_owned()
    } else {
        format!("{trimmed}/api/chat")
    }
}

fn normalize_openrouter_endpoint(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") {
        trimmed.to_owned()
    } else if trimmed.ends_with("/api/v1") || trimmed.ends_with("/v1") {
        format!("{trimmed}/chat/completions")
    } else {
        format!("{trimmed}/api/v1/chat/completions")
    }
}

fn normalize_xai_endpoint_str(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") || trimmed.ends_with("/responses") {
        trimmed.to_owned()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/chat/completions")
    } else {
        format!("{trimmed}/v1/chat/completions")
    }
}

/// Normalize a Vertex AI endpoint override (either a base URL such as `https://gateway/v1`
/// or a full `:streamGenerateContent?alt=sse` / `:generateContent` resource URL) into a clean
/// base URL suitable for `VertexGeminiConfig::with_endpoint_override`.
///
/// Unrecognized query parameters (such as `?key=...`) are intentionally preserved verbatim so
/// `VertexGeminiConfig::validate()` still rejects them fail-closed.
pub(super) fn normalize_vertex_base_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some((base, suffix)) = trimmed.split_once("/projects/") {
        let is_vertex_action =
            suffix.contains(":streamGenerateContent") || suffix.contains(":generateContent");
        let query_is_safe = match suffix.split_once('?') {
            None => true,
            Some((_, query)) => query.is_empty() || query == "alt=sse",
        };
        if is_vertex_action && query_is_safe {
            return base.trim_end_matches('/').to_owned();
        }
    }
    trimmed.trim_end_matches('/').to_owned()
}

/// `url` for messages, without the parts that can hold a password or a key: the user information
/// and the query. Works on text, because a URL that is not valid is shown too.
#[cfg(any(
    feature = "observer-observational",
    feature = "provider-anthropic",
    feature = "provider-azure",
    feature = "provider-bedrock",
    feature = "provider-copilot",
    feature = "provider-google",
    feature = "provider-ollama",
    feature = "provider-openai",
    feature = "provider-openrouter",
    feature = "provider-vertex",
    feature = "provider-xai",
))]
pub(crate) fn hide_url_secrets(url: &str) -> String {
    const HIDDEN: &str = "[REDACTED]";

    let (address, query) = url
        .find(['?', '#'])
        .and_then(|start| url.split_at_checked(start))
        .unwrap_or((url, ""));
    let (scheme, rest) = address
        .find("://")
        .and_then(|start| address.split_at_checked(start + "://".len()))
        .unwrap_or(("", address));
    let (authority, path) = rest
        .find('/')
        .and_then(|start| rest.split_at_checked(start))
        .unwrap_or((rest, ""));

    // `me:pa/ss@host` is not valid, and then the text up to the first slash is not the host.
    let port_is_a_number = authority.ends_with(']')
        || authority
            .rsplit_once(':')
            .is_none_or(|(_, port)| port.bytes().all(|byte| byte.is_ascii_digit()));
    let mut shown = scheme.to_owned();
    match authority.rsplit_once('@') {
        Some((_, host)) => shown.extend([HIDDEN, "@", host]),
        None if port_is_a_number => shown.push_str(authority),
        None => {
            shown.push_str(HIDDEN);
            return shown;
        }
    }
    shown.push_str(path);
    if matches!(query, "" | "?" | "?alt=sse") {
        shown.push_str(query);
    } else {
        shown.extend(["?", HIDDEN]);
    }
    shown
}

/// The endpoint of `kind`: the `explicit` one, or else the one in the environment or the default.
pub(super) fn resolve_endpoint_for_spec(
    kind: ProviderKind,
    model_id: &str,
    explicit: Option<&str>,
) -> String {
    match explicit {
        Some(raw) => match kind {
            ProviderKind::OpenAi => normalize_openai_endpoint(raw),
            ProviderKind::Anthropic => normalize_anthropic_endpoint(raw),
            ProviderKind::Ollama => normalize_ollama_endpoint(raw),
            ProviderKind::OpenRouter => normalize_openrouter_endpoint(raw),
            ProviderKind::Xai => normalize_xai_endpoint_str(raw),
            ProviderKind::Copilot => normalize_copilot_endpoint(raw),
            ProviderKind::Vertex => normalize_vertex_base_url(raw),
            ProviderKind::Google | ProviderKind::Bedrock | ProviderKind::Azure => raw.to_owned(),
        },
        None => default_endpoint_for_provider(kind, model_id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(
        feature = "observer-observational",
        feature = "provider-anthropic",
        feature = "provider-azure",
        feature = "provider-bedrock",
        feature = "provider-copilot",
        feature = "provider-google",
        feature = "provider-ollama",
        feature = "provider-openai",
        feature = "provider-openrouter",
        feature = "provider-vertex",
        feature = "provider-xai",
    ))]
    #[test]
    fn a_shown_url_has_neither_a_password_nor_a_query() {
        for (url, shown) in [
            ("https://api.example/v1/chat", "https://api.example/v1/chat"),
            (
                "https://a.example/m:x?alt=sse",
                "https://a.example/m:x?alt=sse",
            ),
            ("http://[::1]:1/v1", "http://[::1]:1/v1"),
            ("http://[::1]/v1", "http://[::1]/v1"),
            ("https://me:pa/ss@a.example/v1", "https://[REDACTED]"),
            ("https://me:pa?ss@a.example/v1", "https://[REDACTED]"),
            (
                "http://me:secret@host:1/v1?key=secret",
                "http://[REDACTED]@host:1/v1?[REDACTED]",
            ),
            ("ws://host/#secret", "ws://host/?[REDACTED]"),
            ("me:secret@host", "[REDACTED]@host"),
        ] {
            assert_eq!(hide_url_secrets(url), shown, "{url}");
        }
    }

    #[test]
    fn normalize_openai_endpoint_preserves_codex_backend_api_paths() {
        assert_eq!(
            normalize_openai_endpoint("https://chatgpt.com/backend-api"),
            "https://chatgpt.com/backend-api/codex/responses"
        );
        assert_eq!(
            normalize_openai_endpoint("https://chatgpt.com/backend-api/codex"),
            "https://chatgpt.com/backend-api/codex/responses"
        );
        assert_eq!(
            normalize_openai_endpoint("https://api.openai.com/v1"),
            "https://api.openai.com/v1/responses"
        );
        assert_eq!(
            normalize_openai_endpoint("https://api.openai.com/v1/chat/completions"),
            "https://api.openai.com/v1/chat/completions"
        );
    }

    #[test]
    fn normalize_vertex_base_url_handles_full_and_base_urls_and_preserves_bad_query() {
        assert_eq!(
            normalize_vertex_base_url(
                "https://psc.example.com/v1/projects/p1/locations/us-central1/publishers/google/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
            ),
            "https://psc.example.com/v1"
        );
        assert_eq!(
            normalize_vertex_base_url("https://psc.example.com/v1/"),
            "https://psc.example.com/v1"
        );
        assert_eq!(
            normalize_vertex_base_url("https://psc.example.com/v1?key=secret"),
            "https://psc.example.com/v1?key=secret"
        );
    }

    #[test]
    fn copilot_default_endpoint_honors_enterprise_host_and_explicit_override() {
        const PROBE_ENV: &str = "OMS_NEXT_TEST_COPILOT_ENTERPRISE_EP";

        if std::env::var_os(PROBE_ENV).is_some() {
            assert_eq!(
                resolve_endpoint_for_spec(ProviderKind::Copilot, "gpt-4.1", None),
                "https://copilot-api.company.ghe.com/chat/completions"
            );
            assert_eq!(
                resolve_endpoint_for_spec(
                    ProviderKind::Copilot,
                    "gpt-4.1",
                    Some("https://custom.example/responses")
                ),
                "https://custom.example/responses"
            );
            return;
        }

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "providers::endpoints::tests::copilot_default_endpoint_honors_enterprise_host_and_explicit_override",
                "--nocapture",
            ])
            .env(PROBE_ENV, "1")
            .env("COPILOT_ENTERPRISE_HOST", "company.ghe.com")
            .env_remove("COPILOT_API_BASE_URL")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "stdout: {stdout}\nstderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
