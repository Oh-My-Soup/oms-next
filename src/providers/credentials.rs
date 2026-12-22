//! Credential brokers and redactors shared by the provider builders.

use std::sync::Arc;

use oms_contracts::{ProviderAccountAffinity, SecretHandleId};
use oms_security_runtime::{
    BrokerSecretEntry, DEFAULT_MAX_PATTERN_BYTES, LiveEpochFence, MIN_REDACTED_KEY_BYTES,
    ProtectedSecret, ScopedHttpCredentialBroker, StreamingLiteralRedactor, canonical_origin,
};
use url::Url;

#[cfg(any(
    feature = "provider-openai",
    feature = "provider-ollama",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
use super::ThinkingDeltaHook;
#[cfg(any(
    feature = "provider-openai",
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-azure",
    feature = "provider-vertex",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
use super::discovery::non_empty_env;
use crate::config::OmsResult;

pub(super) fn build_redactor_for_secrets(
    secrets: &[(&str, &str)],
) -> OmsResult<StreamingLiteralRedactor> {
    let mut protected = Vec::new();
    let mut max_len = DEFAULT_MAX_PATTERN_BYTES;
    for &(id, val) in secrets {
        if val.len() >= MIN_REDACTED_KEY_BYTES {
            max_len = max_len.max(val.len());
            protected.push(ProtectedSecret::new(
                id,
                val.as_bytes().to_vec(),
                b"[REDACTED]".to_vec(),
            ));
        }
    }
    StreamingLiteralRedactor::new(protected, max_len)
        .map_err(|error| format!("failed to build streaming secret redactor: {error}"))
}

pub(super) fn build_account_affinity(tag: &str) -> OmsResult<ProviderAccountAffinity> {
    let mut sanitized = String::with_capacity(tag.len());
    for ch in tag.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | ':') {
            sanitized.push(ch);
        } else {
            sanitized.push('-');
        }
        if sanitized.len() >= 64 {
            break;
        }
    }
    if sanitized.is_empty() {
        sanitized.push_str("oms-next");
    }
    ProviderAccountAffinity::new(sanitized)
        .map_err(|error| format!("invalid provider account affinity: {error}"))
}

pub(super) fn build_http_broker(
    epochs: LiveEpochFence,
    redactor: &StreamingLiteralRedactor,
    secret: Option<(SecretHandleId, String, &str, Vec<String>)>,
) -> OmsResult<Arc<ScopedHttpCredentialBroker>> {
    let broker = ScopedHttpCredentialBroker::new(epochs)
        .map_err(|error| format!("failed to construct HTTP credential broker: {error}"))?
        .with_redactor(redactor.clone());

    if let Some((handle, value, target_url, allowed_paths)) = secret {
        let parsed = Url::parse(target_url)
            .map_err(|error| format!("invalid provider endpoint URL `{target_url}`: {error}"))?;
        let origin = canonical_origin(&parsed)
            .map_err(|error| format!("invalid provider endpoint origin `{target_url}`: {error}"))?;
        let entry = BrokerSecretEntry::new(handle, value, vec![origin], allowed_paths)
            .map_err(|error| format!("failed to register scoped provider credential: {error}"))?;
        broker
            .register_secret(entry)
            .map_err(|error| format!("failed to store credential in HTTP broker: {error}"))?;
    }

    Ok(Arc::new(broker))
}

#[cfg(any(
    feature = "provider-openai",
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-azure",
    feature = "provider-vertex",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
pub(super) fn require_first_env(
    vars: &[&str],
    provider_label: &str,
) -> OmsResult<(&'static str, String)> {
    // Preserve static names via lookup across provided slice.
    for &name in vars {
        if let Some(val) = non_empty_env(name) {
            return Ok((
                match name {
                    "OPENAI_API_KEY" => "OPENAI_API_KEY",
                    "ANTHROPIC_API_KEY" => "ANTHROPIC_API_KEY",
                    "ANTHROPIC_OAUTH_TOKEN" => "ANTHROPIC_OAUTH_TOKEN",
                    "GEMINI_API_KEY" => "GEMINI_API_KEY",
                    "GOOGLE_API_KEY" => "GOOGLE_API_KEY",
                    "GOOGLE_OAUTH_ACCESS_TOKEN" => "GOOGLE_OAUTH_ACCESS_TOKEN",
                    "AWS_BEARER_TOKEN_BEDROCK" => "AWS_BEARER_TOKEN_BEDROCK",
                    "AWS_ACCESS_KEY_ID" => "AWS_ACCESS_KEY_ID",
                    "AWS_SECRET_ACCESS_KEY" => "AWS_SECRET_ACCESS_KEY",
                    "AZURE_OPENAI_API_KEY" => "AZURE_OPENAI_API_KEY",
                    "AZURE_OPENAI_ENTRA_TOKEN" => "AZURE_OPENAI_ENTRA_TOKEN",
                    "GOOGLE_CLOUD_PROJECT" => "GOOGLE_CLOUD_PROJECT",
                    "VERTEX_ACCESS_TOKEN" => "VERTEX_ACCESS_TOKEN",
                    "OPENROUTER_API_KEY" => "OPENROUTER_API_KEY",
                    "XAI_API_KEY" => "XAI_API_KEY",
                    _ => "PROVIDER_SECRET",
                },
                val,
            ));
        }
    }
    Err(format!(
        "missing credentials for `{provider_label}` provider: set {}",
        vars.join(" or ")
    ))
}

#[cfg(any(
    feature = "provider-openai",
    feature = "provider-ollama",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
pub(super) fn wrap_redacted_thinking_hook(
    hook: Option<ThinkingDeltaHook>,
    redactor: StreamingLiteralRedactor,
) -> Option<ThinkingDeltaHook> {
    hook.map(|inner| -> ThinkingDeltaHook {
        Arc::new(move |delta: &str| {
            if delta.is_empty() {
                return;
            }
            let clean =
                String::from_utf8_lossy(&redactor.redact_bytes(delta.as_bytes())).into_owned();
            if !clean.is_empty() {
                inner(&clean);
            }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_keys_are_redacted_and_short_keys_are_not_rules() {
        let secret = "sk-old-contribution-4242";
        let redactor =
            build_redactor_for_secrets(&[("placeholder", "localxx"), ("api_key", secret)]).unwrap();

        assert_eq!(
            redactor.redact_bytes(format!("deploy src/localxx with {secret}").as_bytes()),
            b"deploy src/localxx with [REDACTED]"
        );
    }
}
