//! Amazon Bedrock provider behind a scoped credential broker.

use std::sync::Arc;

use oms_contracts::{
    BlobRef, CredentialScope, ProviderAccountAffinity, RedirectPolicy, SecretHandleId, SessionId,
};
use oms_provider_bedrock::{
    AwsCredentialChain, AwsCredentialChainOptions, BedrockAuthMode, BedrockConfig,
    BedrockConverseProvider, BedrockGuardrailConfig, BedrockGuardrailTrace,
    BedrockModelCapabilities, DynamicAwsCredentialBroker, ImageBlobResolver, PROVIDER_MODULE_ID,
    extract_aws_regional_bedrock_host_region, resolve_bedrock_region,
};
use oms_runtime::SqliteContributionResolver;
use oms_sdk::{EpochProvider, HttpCredentialBroker};
use oms_security_runtime::{LiveEpochFence, account_tag, canonical_origin};
use oms_storage_sqlite::{SqliteSessionStore, session_blob_scope};
use url::Url;

use super::{
    BuiltProvider, ResolvedProviderSpec,
    credentials::{
        HttpSecret, build_account_affinity, build_http_broker, build_redactor_for_secrets,
        provider_capabilities,
    },
    discovery::{aws_credential_process_allowed, non_empty_env},
    endpoints::hide_url_secrets,
    replay::session_replay_store,
};
use crate::config::OmsResult;

struct BedrockImageBlobAdapter {
    store: SqliteSessionStore,
    session_id: SessionId,
}

impl ImageBlobResolver for BedrockImageBlobAdapter {
    fn resolve_image(&self, blob_ref: &BlobRef, _media_type: &str) -> Option<Vec<u8>> {
        let scope = session_blob_scope(self.session_id);
        self.store.load_blob_scoped(blob_ref, &scope).ok()
    }
}

/// Name of the AWS account, so that signed reasoning of one account is not sent to another.
///
/// It depends on the region, the profile and the credential in the environment. A replaced
/// credential counts as another account, which only leaves earlier signed reasoning out.
fn bedrock_account(
    region: &str,
    profile: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> OmsResult<ProviderAccountAffinity> {
    let credential = [
        "AWS_BEARER_TOKEN_BEDROCK",
        "AWS_ACCESS_KEY_ID",
        "AWS_ROLE_ARN",
    ]
    .into_iter()
    .find_map(env)
    .unwrap_or_default();
    // The tag covers all parts, because long names are cut.
    let tag = account_tag(&format!(
        "{region}\0{}\0{credential}",
        profile.unwrap_or_default()
    ));
    build_account_affinity(&format!("oms-next-bedrock-{tag}"))
}

/// The region and the base URL that `endpoint` stands for, without `/model/...`. A regional host of
/// AWS gives only the region.
///
/// The endpoint is the one that was chosen, which already includes the one in the environment.
fn region_and_base_url(endpoint: &str) -> (Option<String>, Option<String>) {
    let endpoint = endpoint.trim();
    if endpoint.is_empty() {
        return (None, None);
    }
    let region = extract_aws_regional_bedrock_host_region(endpoint);
    if region.is_some() {
        return (region, None);
    }
    // A gateway can need the query.
    let (address, query) = endpoint
        .split_once('?')
        .map_or((endpoint, None), |(address, query)| (address, Some(query)));
    let base = address
        .rsplit_once("/model/")
        .map_or(address, |(base, _)| base);
    let base_url = query.map_or_else(|| base.to_owned(), |query| format!("{base}?{query}"));
    (None, Some(base_url))
}

pub(super) fn build_bedrock_provider(
    spec: &ResolvedProviderSpec,
    epochs: LiveEpochFence,
    store: SqliteSessionStore,
    session_id: SessionId,
    system_instructions: Option<String>,
) -> OmsResult<BuiltProvider> {
    let profile = non_empty_env("AWS_PROFILE").or_else(|| non_empty_env("AWS_DEFAULT_PROFILE"));
    let guardrail_id = non_empty_env("BEDROCK_GUARDRAIL_ID");
    let guardrail_cfg = guardrail_id.as_deref().map(|id| {
        let mut guardrail = BedrockGuardrailConfig::new(id);
        if let Some(ver) = non_empty_env("BEDROCK_GUARDRAIL_VERSION") {
            guardrail = guardrail.with_version(ver);
        }
        if let Some(trace) = non_empty_env("BEDROCK_GUARDRAIL_TRACE")
            .as_deref()
            .and_then(BedrockGuardrailTrace::parse)
        {
            guardrail = guardrail.with_trace(trace);
        }
        guardrail
    });

    let (explicit_endpoint_region, custom_base) = region_and_base_url(&spec.endpoint_url);
    let region = resolve_bedrock_region(
        &spec.model_id,
        explicit_endpoint_region.as_deref(),
        profile.as_deref(),
        guardrail_id.as_deref(),
        custom_base.as_deref(),
    );

    let caps = BedrockModelCapabilities::for_model(&spec.model_id);
    let thinking_cfg = caps.thinking_config_for_effort(&spec.thinking_effort);
    let force_cache = matches!(
        non_empty_env("AWS_BEDROCK_FORCE_CACHE")
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("1" | "true")
    );

    let affinity = bedrock_account(&region, profile.as_deref(), &non_empty_env)?;
    let epoch_provider: Arc<dyn EpochProvider> = Arc::new(epochs.clone());
    let contrib_store = store.clone();
    let image_adapter: Arc<dyn ImageBlobResolver> =
        Arc::new(BedrockImageBlobAdapter { store, session_id });

    let configure_common = |mut cfg: BedrockConfig| -> BedrockConfig {
        cfg = cfg
            .apply_model_capabilities(&caps)
            .with_force_prompt_caching(force_cache)
            .with_max_retries(2)
            .with_redirect_policy(RedirectPolicy::DenyAll);
        if let Some(ref prof) = profile {
            cfg = cfg.with_profile(prof.clone());
        }
        if let Some(ref base) = custom_base {
            cfg = cfg.with_base_url(base.clone());
        }
        if let Some(sys) = system_instructions {
            cfg = cfg.with_system_override(sys);
        }
        if let Some(ref guardrail) = guardrail_cfg {
            cfg = cfg.with_guardrail(guardrail.clone());
        }
        if let Some(ref thinking) = thinking_cfg {
            cfg = cfg.with_thinking(thinking.clone());
        }
        cfg
    };

    if let Some(bearer) = non_empty_env("AWS_BEARER_TOKEN_BEDROCK") {
        let redactor = build_redactor_for_secrets(&[("bedrock_bearer", &bearer)])?;
        let secret_handle = SecretHandleId::new("bedrock-bearer-token")
            .map_err(|error| format!("invalid secret handle: {error}"))?;
        let cfg = configure_common(BedrockConfig::new(
            region,
            spec.model_id.clone(),
            affinity.clone(),
            BedrockAuthMode::BearerToken {
                secret_handle: secret_handle.clone(),
            },
        ));
        let resolved_url = cfg
            .endpoint_url_for_model(&spec.model_id)
            .map_err(|error| format!("invalid Bedrock endpoint configuration: {error}"))?;
        let parsed = Url::parse(&resolved_url).map_err(|error| {
            format!(
                "invalid Bedrock endpoint URL `{}`: {error}",
                hide_url_secrets(&resolved_url)
            )
        })?;
        let capabilities = provider_capabilities(&resolved_url, Some(&secret_handle))?;
        let broker: Arc<dyn HttpCredentialBroker> = build_http_broker(
            epochs,
            &redactor,
            Some(HttpSecret {
                handle: secret_handle,
                value: bearer,
                target_url: &resolved_url,
                allowed_paths: vec![parsed.path().to_owned()],
                provider: PROVIDER_MODULE_ID,
                account: affinity,
            }),
        )? as _;
        let provider = BedrockConverseProvider::new_with_bearer(cfg, broker)
            .map_err(|error| {
                format!("failed to construct BedrockConverseProvider (bearer): {error}")
            })?
            .with_epoch_provider(epoch_provider)
            .with_replay_store(session_replay_store(&contrib_store, session_id, &redactor))
            .with_contribution_resolver(Arc::new(SqliteContributionResolver::new(
                contrib_store,
                session_id,
                Some(redactor.clone()),
            )))
            .with_image_resolver(image_adapter);
        let mut resolved_spec = spec.clone();
        resolved_spec.endpoint_url = resolved_url;
        resolved_spec.context_window_tokens = caps.default_context_window;
        return Ok(BuiltProvider {
            spec: resolved_spec,
            provider: Arc::new(provider),
            redactor,
            capabilities,
        });
    }

    // Dynamic 5-tier AWS credential chain (env -> Web Identity -> ~/.aws profile/SSO/role_arn -> ECS -> IMDSv2).
    let mut secret_pairs: Vec<(&str, String)> = Vec::new();
    if let Some(sk) = non_empty_env("AWS_SECRET_ACCESS_KEY") {
        secret_pairs.push(("aws_secret_access_key", sk));
    }
    if let Some(st) = non_empty_env("AWS_SESSION_TOKEN") {
        secret_pairs.push(("aws_session_token", st));
    }
    let secret_refs: Vec<(&str, &str)> = secret_pairs
        .iter()
        .map(|(name, value)| (*name, value.as_str()))
        .collect();
    let redactor = build_redactor_for_secrets(&secret_refs)?;
    let secret_handle = SecretHandleId::new("bedrock-sigv4-dynamic")
        .map_err(|error| format!("invalid secret handle: {error}"))?;

    let cfg = configure_common(BedrockConfig::new(
        region,
        spec.model_id.clone(),
        affinity.clone(),
        BedrockAuthMode::SigV4 {
            secret_handle: secret_handle.clone(),
        },
    ));

    let resolved_url = cfg
        .endpoint_url_for_model(&spec.model_id)
        .map_err(|error| format!("invalid Bedrock endpoint configuration: {error}"))?;
    let parsed = Url::parse(&resolved_url).map_err(|error| {
        format!(
            "invalid Bedrock endpoint URL `{}`: {error}",
            hide_url_secrets(&resolved_url)
        )
    })?;
    let origin = canonical_origin(&parsed)
        .map_err(|error| format!("invalid Bedrock endpoint origin: {error}"))?;

    let chain = Arc::new(
        AwsCredentialChain::new_default(
            AwsCredentialChainOptions::default()
                .with_allow_credential_process(aws_credential_process_allowed()),
        )
        .map_err(|error| format!("failed to initialize AWS credential chain: {error}"))?
        .with_secret_redactor(redactor.clone()),
    );

    let underlying_http: Arc<dyn HttpCredentialBroker> =
        build_http_broker(epochs.clone(), &redactor, None)? as _;
    let capabilities = provider_capabilities(&resolved_url, Some(&secret_handle))?;
    let aws_broker = DynamicAwsCredentialBroker::new(
        epochs,
        chain,
        underlying_http,
        secret_handle,
        profile,
        vec![origin],
        vec![parsed.path().to_owned()],
    )
    .map_err(|error| format!("failed to construct DynamicAwsCredentialBroker: {error}"))?
    .with_credential_scope(CredentialScope {
        provider_instance: PROVIDER_MODULE_ID.to_owned(),
        account: affinity,
    })
    .with_allowed_methods(["POST"]);

    let provider = BedrockConverseProvider::new_with_sigv4(cfg, Arc::new(aws_broker))
        .map_err(|error| format!("failed to construct BedrockConverseProvider (SigV4): {error}"))?
        .with_epoch_provider(epoch_provider)
        .with_replay_store(session_replay_store(&contrib_store, session_id, &redactor))
        .with_contribution_resolver(Arc::new(SqliteContributionResolver::new(
            contrib_store,
            session_id,
            Some(redactor.clone()),
        )))
        .with_image_resolver(image_adapter);

    let mut resolved_spec = spec.clone();
    resolved_spec.endpoint_url = resolved_url;
    resolved_spec.context_window_tokens = caps.default_context_window;

    Ok(BuiltProvider {
        spec: resolved_spec,
        provider: Arc::new(provider),
        redactor,
        capabilities,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_chosen_endpoint_gives_the_region_or_the_server() {
        let aws = "https://bedrock-runtime.eu-west-1.amazonaws.com";
        for (endpoint, region, base_url) in [
            ("", None, None),
            (aws, Some("eu-west-1"), None),
            (
                "https://bedrock-runtime.eu-west-1.amazonaws.com/model/a/converse-stream",
                Some("eu-west-1"),
                None,
            ),
            (
                "https://new.example/x/model/a/converse-stream",
                None,
                Some("https://new.example/x"),
            ),
            (
                "https://new.example/x/model/a/converse-stream?tenant=one",
                None,
                Some("https://new.example/x?tenant=one"),
            ),
            ("https://new.example", None, Some("https://new.example")),
        ] {
            let expected = (region.map(str::to_owned), base_url.map(str::to_owned));
            assert_eq!(region_and_base_url(endpoint), expected, "{endpoint}");
        }
    }

    #[test]
    fn the_account_name_depends_on_the_profile_and_the_credential_in_the_environment() {
        let account = |profile: Option<&str>, vars: &[(&str, &str)]| {
            bedrock_account("us-east-1", profile, &|name| {
                vars.iter()
                    .find(|(known, _)| *known == name)
                    .map(|(_, value)| (*value).to_owned())
            })
            .unwrap()
        };
        let long_profile = "a-profile-name-that-is-longer-than-an-account-name-may-be-in-total";
        let accounts = [
            account(None, &[]),
            account(None, &[("AWS_ACCESS_KEY_ID", "AKIAACCOUNTONE000001")]),
            account(None, &[("AWS_ACCESS_KEY_ID", "AKIAACCOUNTTWO000002")]),
            account(None, &[("AWS_BEARER_TOKEN_BEDROCK", "bedrock-key-one")]),
            account(None, &[("AWS_BEARER_TOKEN_BEDROCK", "bedrock-key-two")]),
            account(Some(&format!("{long_profile}-1")), &[]),
            account(Some(&format!("{long_profile}-2")), &[]),
        ];
        for (index, first) in accounts.iter().enumerate() {
            for second in accounts.iter().skip(index + 1) {
                assert_ne!(first, second);
            }
            assert!(!first.as_str().contains("AKIA"));
        }
        assert_eq!(
            accounts[1],
            account(None, &[("AWS_ACCESS_KEY_ID", "AKIAACCOUNTONE000001")])
        );
    }
}
