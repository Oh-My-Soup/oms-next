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
                let region = oms_provider_bedrock::resolve_bedrock_region(
                    model_id,
                    None,
                    profile.as_deref(),
                    guardrail_id.as_deref(),
                    base.as_deref(),
                );
                oms_provider_bedrock::resolve_bedrock_converse_endpoint(
                    &region,
                    model_id,
                    base.as_deref(),
                )
                .unwrap_or_else(|_| {
                    format!(
                        "https://bedrock-runtime.{region}.amazonaws.com/model/{model_id}/converse-stream"
                    )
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
    }
}

fn normalize_openai_endpoint(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.ends_with("/responses") || trimmed.ends_with("/chat/completions") {
        trimmed.to_owned()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/responses")
    } else {
        format!("{trimmed}/v1/responses")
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
/// base URL suitable for `VertexGeminiConfig::with_endpoint_override` (`M16`).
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

pub(super) fn resolve_endpoint_for_spec(
    kind: ProviderKind,
    model_id: &str,
    cli_endpoint: Option<&str>,
    cfg_endpoint: Option<&str>,
) -> String {
    let explicit = cli_endpoint
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            cfg_endpoint
                .map(str::trim)
                .filter(|value| !value.is_empty())
        });

    match explicit {
        Some(raw) => match kind {
            ProviderKind::OpenAi => normalize_openai_endpoint(raw),
            ProviderKind::Anthropic => normalize_anthropic_endpoint(raw),
            ProviderKind::Ollama => normalize_ollama_endpoint(raw),
            ProviderKind::OpenRouter => normalize_openrouter_endpoint(raw),
            ProviderKind::Xai => normalize_xai_endpoint_str(raw),
            ProviderKind::Vertex => normalize_vertex_base_url(raw),
            ProviderKind::Google | ProviderKind::Bedrock | ProviderKind::Azure => raw.to_owned(),
        },
        None => default_endpoint_for_provider(kind, model_id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn m16_normalize_vertex_base_url_handles_full_and_base_urls_and_preserves_bad_query() {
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
}
