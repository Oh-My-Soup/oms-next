//! Provider overview (`oms-next providers`) and live Amazon Bedrock model discovery
//! (`oms-next bedrock models`).

#![expect(clippy::print_stdout, reason = "command line output")]
#![cfg_attr(
    feature = "provider-bedrock",
    expect(clippy::print_stderr, reason = "warnings go to stderr")
)]

use std::path::Path;

use oms_admin::json_output::print_json;
use serde::Serialize;

use crate::{
    config::{OmsNextConfig, OmsResult},
    providers::{ProviderStatus, discover_provider_statuses},
};

#[derive(Debug, Serialize)]
struct ProvidersCmdOutput {
    default_provider: Option<String>,
    default_model: Option<String>,
    providers: Vec<ProviderStatus>,
}

pub(crate) fn format_provider_line(status: &ProviderStatus) -> String {
    let id = status.kind.as_str();
    let mark = match (status.compiled, status.configured) {
        (true, true) => "✓",
        (true, false) => "◆",
        (false, true) => "○",
        (false, false) => "·",
    };
    let state = match (status.compiled, status.configured) {
        (true, true) => "compiled + ready",
        (true, false) => "compiled (no credentials)",
        (false, true) => "credentials found (not compiled)",
        (false, false) => "not compiled",
    };
    format!(
        "  {mark} {id:<12} {state:<34} source={:<32} default={}",
        status.source, status.default_model
    )
}

/// Inspect all 9 providers (compiled state + environment/catalog availability).
pub fn run_providers_cmd(cfg: &OmsNextConfig, json_out: bool) -> OmsResult<()> {
    let oms_agent_dir = cfg.oms_agent_dir.as_deref().map(Path::new);
    let providers = discover_provider_statuses(oms_agent_dir);
    let out = ProvidersCmdOutput {
        default_provider: cfg.default_provider.clone(),
        default_model: cfg.default_model.clone(),
        providers,
    };

    if json_out {
        return print_json(&out);
    }

    println!("oms-next Providers (9 opt-in repositories):");
    if let Some(ref provider) = out.default_provider {
        println!("  default_provider : {provider}");
    }
    if let Some(ref model) = out.default_model {
        println!("  default_model    : {model}");
    }
    println!();
    for provider in &out.providers {
        println!("{}", format_provider_line(provider));
    }
    println!("\nEnable any provider without bloat:");
    println!("  oms-next module enable <provider> --apply");
    Ok(())
}

/// Discover live Amazon Bedrock inference profiles and foundation models in `region`
/// (`oms-next bedrock models [--region <r>] [--profile <p>]`).
#[cfg_attr(
    not(feature = "provider-bedrock"),
    expect(
        clippy::unused_async,
        reason = "the function awaits only when this module is compiled in"
    )
)]
pub async fn run_bedrock_models_cmd(
    region: Option<&str>,
    profile: Option<&str>,
    json_out: bool,
) -> OmsResult<()> {
    #[cfg(feature = "provider-bedrock")]
    {
        use std::sync::Arc;

        use oms_provider_bedrock::{
            AwsCredentialChain, AwsCredentialChainOptions, BedrockDiscoveryAuth,
            BedrockDiscoveryClient, resolve_aws_region,
        };

        let resolved_region = resolve_aws_region(region, profile);
        let auth = if let Ok(bearer) = std::env::var("AWS_BEARER_TOKEN_BEDROCK") {
            let trimmed = bearer.trim();
            if trimmed.is_empty() {
                let allow_proc = matches!(
                    std::env::var("OMS_AWS_ALLOW_CREDENTIAL_PROCESS")
                        .ok()
                        .as_deref()
                        .map(str::to_ascii_lowercase)
                        .as_deref(),
                    Some("1" | "true")
                );
                let chain = Arc::new(
                    AwsCredentialChain::new_default(
                        AwsCredentialChainOptions::default()
                            .with_allow_credential_process(allow_proc),
                    )
                    .map_err(|error| {
                        format!("failed initializing AWS credential chain: {error}")
                    })?,
                );
                BedrockDiscoveryAuth::SigV4 {
                    chain,
                    profile: profile.map(ToOwned::to_owned),
                }
            } else {
                BedrockDiscoveryAuth::BearerToken(trimmed.to_owned())
            }
        } else {
            let allow_proc = matches!(
                std::env::var("OMS_AWS_ALLOW_CREDENTIAL_PROCESS")
                    .ok()
                    .as_deref()
                    .map(str::to_ascii_lowercase)
                    .as_deref(),
                Some("1" | "true")
            );
            let chain = Arc::new(
                AwsCredentialChain::new_default(
                    AwsCredentialChainOptions::default().with_allow_credential_process(allow_proc),
                )
                .map_err(|error| format!("failed initializing AWS credential chain: {error}"))?,
            );
            BedrockDiscoveryAuth::SigV4 {
                chain,
                profile: profile.map(ToOwned::to_owned),
            }
        };

        let client = BedrockDiscoveryClient::new_default(auth)
            .map_err(|error| format!("failed creating Bedrock discovery client: {error}"))?;
        let discovered = client
            .discover_all_detailed(&resolved_region)
            .await
            .map_err(|error| format!("Bedrock discovery in `{resolved_region}` failed: {error}"))?;

        if json_out {
            return print_json(&serde_json::json!({
                "region": resolved_region,
                "count": discovered.models.len(),
                "incomplete": discovered.incomplete,
                "truncated": discovered.truncated,
                "next_token": discovered.next_token,
                "warnings": discovered.warnings,
                "models": discovered.models,
            }));
        }

        println!(
            "Amazon Bedrock Models & Inference Profiles in {} ({} discovered{}):",
            resolved_region,
            discovered.models.len(),
            if discovered.incomplete {
                ", INCOMPLETE"
            } else {
                ""
            }
        );
        for warning in &discovered.warnings {
            eprintln!("warning: {warning}");
        }
        if discovered.models.is_empty() {
            println!("  (none)");
            return Ok(());
        }
        for model in &discovered.models {
            let kind_tag = if model.is_inference_profile {
                "profile"
            } else {
                "model  "
            };
            let cache_tag = if model.capabilities.supports_prompt_caching {
                "cache"
            } else {
                "-"
            };
            let stream_tag = if model.response_streaming_supported {
                "stream"
            } else {
                "sync"
            };
            println!(
                "  [{kind_tag}] {:<52} {:<26} reasoning={:?} {cache_tag}/{stream_tag}",
                model.id, model.name, model.capabilities.reasoning_api
            );
        }
        Ok(())
    }

    #[cfg(not(feature = "provider-bedrock"))]
    {
        let _ = (region, profile, json_out);
        Err(crate::modules::format_enable_hint(
            "provider-bedrock",
            Some("oms/provider-bedrock"),
        ))
    }
}
