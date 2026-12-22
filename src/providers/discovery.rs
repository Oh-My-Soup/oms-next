//! Discovery of compiled providers and of credentials in the environment or the `~/.oms/agent`
//! catalog.

use std::path::{Path, PathBuf};

use serde::Serialize;

use super::ProviderKind;

/// Compile-time and runtime credential discovery status for one provider.
#[derive(Debug, Clone, Serialize)]
pub struct ProviderStatus {
    pub kind: ProviderKind,
    pub compiled: bool,
    pub configured: bool,
    pub source: String,
    pub default_model: String,
    pub env_hints: Vec<String>,
}

pub(super) fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

pub(super) fn resolve_oms_agent_dir(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return Some(path.to_path_buf());
    }
    if let Some(env_dir) = non_empty_env("OMS_AGENT_DIR") {
        return Some(PathBuf::from(env_dir));
    }
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".oms").join("agent"))
}

pub(super) fn oms_catalog_models_file(agent_dir: Option<&Path>) -> Option<PathBuf> {
    let dir = resolve_oms_agent_dir(agent_dir)?;
    let models_path = dir.join("models.yml");
    models_path.is_file().then_some(models_path)
}

/// Discover compile-time feature presence and runtime credential/catalog configuration
/// for all 9 `ProviderKind`s without ever exposing secret values.
pub fn discover_provider_statuses(oms_agent_dir: Option<&Path>) -> Vec<ProviderStatus> {
    let resolved_agent_dir = resolve_oms_agent_dir(oms_agent_dir);
    let catalog_exists = resolved_agent_dir
        .as_deref()
        .is_some_and(|dir| dir.join("models.yml").is_file());

    ProviderKind::ALL
        .into_iter()
        .map(|kind| {
            let (configured, source, default_model) = match kind {
                ProviderKind::OpenAi => {
                    let base_model = kind.default_model().to_owned();
                    if catalog_exists {
                        #[cfg(feature = "provider-openai")]
                        {
                            if let Some(dir) = resolved_agent_dir.as_deref() {
                                match oms_model_catalog::load_live_model_from_agent_dir(
                                    dir, None, None,
                                ) {
                                    Ok(loaded) => (
                                        true,
                                        format!(
                                            "~/.oms/agent/models.yml ({}/{})",
                                            loaded.profile.provider_id, loaded.profile.model_id
                                        ),
                                        loaded.profile.model_id,
                                    ),
                                    Err(_) if non_empty_env("OPENAI_API_KEY").is_some() => {
                                        (true, "env:OPENAI_API_KEY".to_owned(), base_model)
                                    }
                                    Err(_) => (
                                        true,
                                        "~/.oms/agent/models.yml (catalog detected)".to_owned(),
                                        base_model,
                                    ),
                                }
                            } else {
                                (false, "not configured".to_owned(), base_model)
                            }
                        }
                        #[cfg(not(feature = "provider-openai"))]
                        {
                            (
                                true,
                                "~/.oms/agent/models.yml (catalog detected; enable provider-openai)"
                                    .to_owned(),
                                base_model,
                            )
                        }
                    } else if non_empty_env("OPENAI_API_KEY").is_some() {
                        (true, "env:OPENAI_API_KEY".to_owned(), base_model)
                    } else {
                        (false, "not configured".to_owned(), base_model)
                    }
                }
                ProviderKind::Anthropic => {
                    let base_model = kind.default_model().to_owned();
                    if non_empty_env("ANTHROPIC_API_KEY").is_some() {
                        (true, "env:ANTHROPIC_API_KEY".to_owned(), base_model)
                    } else if non_empty_env("ANTHROPIC_OAUTH_TOKEN").is_some() {
                        (true, "env:ANTHROPIC_OAUTH_TOKEN".to_owned(), base_model)
                    } else {
                        (false, "not configured".to_owned(), base_model)
                    }
                }
                ProviderKind::Google => {
                    let base_model = kind.default_model().to_owned();
                    if non_empty_env("GEMINI_API_KEY").is_some() {
                        (true, "env:GEMINI_API_KEY".to_owned(), base_model)
                    } else if non_empty_env("GOOGLE_API_KEY").is_some() {
                        (true, "env:GOOGLE_API_KEY".to_owned(), base_model)
                    } else if non_empty_env("GOOGLE_OAUTH_ACCESS_TOKEN").is_some() {
                        (true, "env:GOOGLE_OAUTH_ACCESS_TOKEN".to_owned(), base_model)
                    } else {
                        (false, "not configured".to_owned(), base_model)
                    }
                }
                ProviderKind::Bedrock => {
                    let base_model = kind.default_model().to_owned();
                    if non_empty_env("AWS_BEARER_TOKEN_BEDROCK").is_some() {
                        (true, "env:AWS_BEARER_TOKEN_BEDROCK".to_owned(), base_model)
                    } else if non_empty_env("AWS_ACCESS_KEY_ID").is_some()
                        && non_empty_env("AWS_SECRET_ACCESS_KEY").is_some()
                    {
                        (
                            true,
                            "env:AWS_ACCESS_KEY_ID+AWS_SECRET_ACCESS_KEY".to_owned(),
                            base_model,
                        )
                    } else if non_empty_env("AWS_WEB_IDENTITY_TOKEN_FILE").is_some()
                        && non_empty_env("AWS_ROLE_ARN").is_some()
                    {
                        (true, "env:web-identity(EKS IRSA)".to_owned(), base_model)
                    } else if non_empty_env("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI").is_some()
                        || non_empty_env("AWS_CONTAINER_CREDENTIALS_FULL_URI").is_some()
                    {
                        (true, "env:ECS container credentials".to_owned(), base_model)
                    } else {
                        #[cfg(feature = "provider-bedrock")]
                        {
                            let allow_proc = matches!(
                                non_empty_env("OMS_AWS_ALLOW_CREDENTIAL_PROCESS")
                                    .as_deref()
                                    .map(str::to_ascii_lowercase)
                                    .as_deref(),
                                Some("1" | "true")
                            );
                            let probe_opts =
                                oms_provider_bedrock::AwsProfileProbeOptions::default()
                                    .with_allow_credential_process(allow_proc);
                            if oms_provider_bedrock::has_configured_aws_profile_with_options(
                                None,
                                probe_opts,
                                &oms_provider_bedrock::ProcessAwsEnv,
                            ) {
                                let prof = oms_provider_bedrock::resolve_aws_profile(None);
                                (true, format!("aws-profile:{prof}"), base_model)
                            } else {
                                (false, "not configured".to_owned(), base_model)
                            }
                        }
                        #[cfg(not(feature = "provider-bedrock"))]
                        {
                            let aws_creds = std::env::var_os("HOME")
                                .map(|home| PathBuf::from(home).join(".aws").join("credentials"))
                                .is_some_and(|path| path.is_file());
                            let aws_cfg = std::env::var_os("HOME")
                                .map(|home| PathBuf::from(home).join(".aws").join("config"))
                                .is_some_and(|path| path.is_file());
                            if non_empty_env("AWS_PROFILE").is_some() || aws_creds || aws_cfg {
                                (
                                    true,
                                    "aws-profile (detected; enable provider-bedrock)".to_owned(),
                                    base_model,
                                )
                            } else {
                                (false, "not configured".to_owned(), base_model)
                            }
                        }
                    }
                }
                ProviderKind::Ollama => {
                    let base_model = kind.default_model().to_owned();
                    if non_empty_env("OLLAMA_HOST").is_some() {
                        (true, "env:OLLAMA_HOST".to_owned(), base_model)
                    } else if non_empty_env("OLLAMA_BASE_URL").is_some() {
                        (true, "env:OLLAMA_BASE_URL".to_owned(), base_model)
                    } else if non_empty_env("OLLAMA_API_KEY").is_some() {
                        (true, "env:OLLAMA_API_KEY".to_owned(), base_model)
                    } else {
                        (
                            false,
                            "local default http://127.0.0.1:11434".to_owned(),
                            base_model,
                        )
                    }
                }
                ProviderKind::Azure => {
                    let base_model = kind.default_model().to_owned();
                    let has_auth = non_empty_env("AZURE_OPENAI_API_KEY").is_some()
                        || non_empty_env("AZURE_OPENAI_ENTRA_TOKEN").is_some();
                    let has_target = non_empty_env("AZURE_OPENAI_ENDPOINT").is_some()
                        || non_empty_env("AZURE_OPENAI_BASE_URL").is_some()
                        || non_empty_env("AZURE_OPENAI_RESOURCE_NAME").is_some();
                    if has_auth && has_target {
                        let auth_src = if non_empty_env("AZURE_OPENAI_API_KEY").is_some() {
                            "AZURE_OPENAI_API_KEY"
                        } else {
                            "AZURE_OPENAI_ENTRA_TOKEN"
                        };
                        (true, format!("env:{auth_src}"), base_model)
                    } else {
                        (false, "not configured".to_owned(), base_model)
                    }
                }
                ProviderKind::Vertex => {
                    let base_model = kind.default_model().to_owned();
                    let has_project = non_empty_env("GOOGLE_CLOUD_PROJECT").is_some();
                    let has_token = non_empty_env("VERTEX_ACCESS_TOKEN").is_some()
                        || non_empty_env("GOOGLE_OAUTH_ACCESS_TOKEN").is_some();
                    if has_project && has_token {
                        let tok_src = if non_empty_env("VERTEX_ACCESS_TOKEN").is_some() {
                            "VERTEX_ACCESS_TOKEN"
                        } else {
                            "GOOGLE_OAUTH_ACCESS_TOKEN"
                        };
                        (
                            true,
                            format!("env:GOOGLE_CLOUD_PROJECT+{tok_src}"),
                            base_model,
                        )
                    } else {
                        (false, "not configured".to_owned(), base_model)
                    }
                }
                ProviderKind::OpenRouter => {
                    let base_model = kind.default_model().to_owned();
                    if non_empty_env("OPENROUTER_API_KEY").is_some() {
                        (true, "env:OPENROUTER_API_KEY".to_owned(), base_model)
                    } else {
                        (false, "not configured".to_owned(), base_model)
                    }
                }
                ProviderKind::Xai => {
                    let base_model = kind.default_model().to_owned();
                    if non_empty_env("XAI_API_KEY").is_some() {
                        (true, "env:XAI_API_KEY".to_owned(), base_model)
                    } else {
                        (false, "not configured".to_owned(), base_model)
                    }
                }
            };

            ProviderStatus {
                kind,
                compiled: kind.is_compiled(),
                configured,
                source,
                default_model,
                env_hints: kind
                    .env_var_hints()
                    .iter()
                    .map(|hint| (*hint).to_owned())
                    .collect(),
            }
        })
        .collect()
}
