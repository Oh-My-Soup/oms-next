//! Credential brokers and redactors shared by the provider builders.

use std::sync::Arc;

use oms_contracts::{
    CapabilitySpec, CredentialScope, NetworkProtocol, ProviderAccountAffinity, RedirectPolicy,
    SecretHandleId,
};
use oms_sdk::{Clock, SystemClock};
#[cfg(any(
    feature = "provider-openai",
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-ollama",
    feature = "provider-azure",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
use oms_security_runtime::account_tag;
use oms_security_runtime::{
    BrokerSecretEntry, DEFAULT_MAX_PATTERN_BYTES, LiveEpochFence, MIN_REDACTED_KEY_BYTES,
    ProtectedSecret, ScopedHttpCredentialBroker, StreamingLiteralRedactor, canonical_origin,
};
use serde_json::Value;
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

/// Name of the account that `api_key` belongs to, so that signed provider state of one account is
/// not sent to another. Only for keys that stay the same, because the name changes with the key.
#[cfg(any(
    feature = "provider-openai",
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-ollama",
    feature = "provider-azure",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
pub(super) fn build_key_affinity(tag: &str, api_key: &str) -> OmsResult<ProviderAccountAffinity> {
    build_account_affinity(&format!("{tag}-{}", account_tag(api_key)))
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

/// What a provider needs for requests to `target_url`. The runtime checks it before each request.
pub(super) fn provider_capabilities(
    target_url: &str,
    secret_handle: Option<&SecretHandleId>,
) -> OmsResult<Vec<CapabilitySpec>> {
    let parsed = Url::parse(target_url)
        .map_err(|error| format!("invalid provider endpoint URL `{target_url}`: {error}"))?;
    let origin = canonical_origin(&parsed)
        .map_err(|error| format!("invalid provider endpoint origin `{target_url}`: {error}"))?;
    let secret_use = secret_handle.map(|handle| CapabilitySpec::SecretUse {
        secret_handle: handle.clone(),
        destination_origin: origin.clone(),
        operation: "POST".to_owned(),
    });
    let connect = CapabilitySpec::NetworkConnect {
        protocol: if parsed.scheme() == "https" {
            NetworkProtocol::Https
        } else {
            NetworkProtocol::Http
        },
        origin,
        redirect_policy: RedirectPolicy::DenyAll,
    };
    Ok(std::iter::once(connect).chain(secret_use).collect())
}

/// A provider key, and the only requests that may carry it.
pub(super) struct HttpSecret<'a> {
    pub(super) handle: SecretHandleId,
    pub(super) value: String,
    pub(super) target_url: &'a str,
    /// Empty for any path on the origin of `target_url`.
    pub(super) allowed_paths: Vec<String>,
    /// Module ID of the provider.
    pub(super) provider: &'static str,
    /// The account in the config of the provider.
    pub(super) account: ProviderAccountAffinity,
}

pub(super) fn build_http_broker(
    epochs: LiveEpochFence,
    redactor: &StreamingLiteralRedactor,
    secret: Option<HttpSecret<'_>>,
) -> OmsResult<Arc<ScopedHttpCredentialBroker>> {
    let broker = ScopedHttpCredentialBroker::new(epochs)
        .map_err(|error| format!("failed to construct HTTP credential broker: {error}"))?
        .with_redactor(redactor.clone());

    if let Some(HttpSecret {
        handle,
        value,
        target_url,
        allowed_paths,
        provider,
        account,
    }) = secret
    {
        let parsed = Url::parse(target_url)
            .map_err(|error| format!("invalid provider endpoint URL `{target_url}`: {error}"))?;
        let origin = canonical_origin(&parsed)
            .map_err(|error| format!("invalid provider endpoint origin `{target_url}`: {error}"))?;
        let expires_at = jwt_expiry_unix_ms(&value);
        if expires_at.is_some_and(|expires_at| SystemClock.now_unix_ms() >= expires_at) {
            return Err(format!(
                "the access token for `{provider}` has expired, set a new one"
            ));
        }
        let mut entry = BrokerSecretEntry::new(handle, value, vec![origin], allowed_paths)
            .map_err(|error| format!("failed to register scoped provider credential: {error}"))?
            .with_credential_scope(CredentialScope {
                provider_instance: provider.to_owned(),
                account,
            })
            .with_allowed_methods(["POST"]);
        if let Some(expires_at) = expires_at {
            entry = entry.with_expires_at_unix_ms(expires_at);
        }
        broker
            .register_secret(entry)
            .map_err(|error| format!("failed to store credential in HTTP broker: {error}"))?;
    }

    Ok(Arc::new(broker))
}

/// Expiry that a JWT names in its `exp` claim, or `None` for any other token.
///
/// The signature is not checked. The claim only ends the use of the token early, so it needs no
/// trust.
fn jwt_expiry_unix_ms(token: &str) -> Option<u64> {
    let mut segments = token.split('.');
    let (Some(header), Some(claims), Some(_signature), None) = (
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
    ) else {
        return None;
    };
    decode_json_segment(header)?.get("alg")?;
    decode_json_segment(claims)?
        .get("exp")?
        .as_u64()
        .filter(|&seconds| seconds > 0)?
        .checked_mul(1_000)
}

fn decode_json_segment(segment: &str) -> Option<Value> {
    serde_json::from_slice(&decode_base64url(segment)?).ok()
}

/// Decode base64url without padding (RFC 7515).
fn decode_base64url(text: &str) -> Option<Vec<u8>> {
    let mut decoded = Vec::with_capacity(text.len() / 4 * 3 + 2);
    let mut bits = 0u32;
    let mut bit_count = 0u32;
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        bits = (bits << 6) | u32::from(value);
        bit_count += 6;
        if bit_count >= 8 {
            bit_count -= 8;
            decoded.push(u8::try_from(bits >> bit_count).ok()?);
            bits &= (1 << bit_count) - 1;
        }
    }
    Some(decoded)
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

    #[cfg(feature = "provider-openai")]
    #[test]
    fn accounts_with_different_keys_have_different_names() {
        let first = build_key_affinity("oms-next-openai", "sk-account-a-0123456789").unwrap();
        assert_eq!(
            first,
            build_key_affinity("oms-next-openai", "sk-account-a-0123456789").unwrap()
        );
        assert_ne!(
            first,
            build_key_affinity("oms-next-openai", "sk-account-b-0123456789").unwrap()
        );
        assert!(!first.as_str().contains("account-a"));
    }

    /// Unsigned token with `claims`, encoded without the code under test.
    fn jwt(claims: &str) -> String {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let encode = |text: &str| {
            let bits: Vec<u8> = text
                .bytes()
                .flat_map(|byte| (0..8).rev().map(move |shift| (byte >> shift) & 1))
                .collect();
            bits.chunks(6)
                .map(|chunk| {
                    let value = (0..6).fold(0, |value, index| {
                        (value << 1) | chunk.get(index).copied().unwrap_or(0)
                    });
                    char::from(ALPHABET[usize::from(value)])
                })
                .collect::<String>()
        };
        format!("{}.{}.c2ln", encode(r#"{"alg":"RS256"}"#), encode(claims))
    }

    #[test]
    fn only_a_jwt_with_a_usable_exp_has_an_expiry() {
        assert_eq!(
            jwt_expiry_unix_ms(&jwt(r#"{"sub":"a?>~","exp":4102444800}"#)),
            Some(4_102_444_800_000)
        );
        let too_large = format!(r#"{{"exp":{}}}"#, u64::MAX);
        for token in [
            jwt(r#"{"sub":"account"}"#),
            jwt(r#"{"exp":0}"#),
            jwt(r#"{"exp":"4102444800"}"#),
            jwt(r#"{"exp":-1}"#),
            jwt(&too_large),
            jwt("not json"),
            "a.b.c".to_owned(),
            format!("{}.d", jwt(r#"{"exp":4102444800}"#)),
            "ya29.a0AfH6SMC-opaque_token".to_owned(),
            "ya29.a0AfH6SMC.opaque".to_owned(),
            "sk-ant-api03-key".to_owned(),
        ] {
            assert_eq!(jwt_expiry_unix_ms(&token), None, "{token}");
        }
    }

    #[test]
    fn an_expired_token_is_refused_without_showing_it() {
        let build = |token: &str| {
            let redactor = build_redactor_for_secrets(&[]).unwrap();
            build_http_broker(
                LiveEpochFence::initial(),
                &redactor,
                Some(HttpSecret {
                    handle: SecretHandleId::new("token").unwrap(),
                    value: token.to_owned(),
                    target_url: "https://example.com/v1",
                    allowed_paths: vec!["/v1".to_owned()],
                    provider: "oms/provider-test",
                    account: build_account_affinity("account").unwrap(),
                }),
            )
        };
        let expired = jwt(r#"{"exp":1000000000}"#);
        let error = build(&expired).unwrap_err();
        assert!(error.contains("has expired"), "{error}");
        for part in expired.split('.') {
            assert!(!error.contains(part), "{error}");
        }

        for usable in [
            jwt(r#"{"exp":4102444800}"#),
            jwt(r#"{"exp":0}"#),
            "ya29.a0AfH6SMC-opaque_token".to_owned(),
        ] {
            assert!(build(&usable).is_ok(), "{usable}");
        }
    }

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
