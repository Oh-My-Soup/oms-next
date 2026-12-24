//! Discovery of compiled providers and of credentials in the environment or the `~/.oms/agent`
//! catalog.

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use oms_platform_user::home_dir;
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

pub(crate) fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// Whether the user lets an AWS profile start the program in `credential_process`.
#[cfg(feature = "provider-bedrock")]
pub(crate) fn aws_credential_process_allowed() -> bool {
    non_empty_env("OMS_AWS_ALLOW_CREDENTIAL_PROCESS")
        .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
}

pub(super) fn resolve_oms_agent_dir(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return Some(path.to_path_buf());
    }
    if let Some(env_dir) = non_empty_env("OMS_AGENT_DIR") {
        return Some(PathBuf::from(env_dir));
    }
    home_dir().map(|home| home.join(".oms").join("agent"))
}

/// Whether `agent_dir` has a model catalog, also one that cannot be read. Only a missing catalog
/// may be passed over, because prompts for the servers in it must not go to another provider.
pub(super) fn has_oms_catalog(agent_dir: &Path) -> bool {
    match fs::symlink_metadata(agent_dir.join("models.yml")) {
        Ok(_) => true,
        Err(error) => error.kind() != ErrorKind::NotFound,
    }
}

/// Discover compile-time feature presence and runtime credential/catalog configuration
/// for all 10 `ProviderKind`s without ever exposing secret values.
pub fn discover_provider_statuses(oms_agent_dir: Option<&Path>) -> Vec<ProviderStatus> {
    discover_provider_statuses_in(oms_agent_dir, None)
}

/// Like [`discover_provider_statuses`], inspecting encrypted `oms-auth` credentials inside
/// `data_dir` when provided (falling back to the default host data directory when `None`).
pub fn discover_provider_statuses_in(
    oms_agent_dir: Option<&Path>,
    data_dir: Option<&Path>,
) -> Vec<ProviderStatus> {
    provider_statuses(resolve_oms_agent_dir(oms_agent_dir).as_deref(), data_dir)
}

fn auth_store_has_provider(data_dir: Option<&Path>, kind: ProviderKind) -> bool {
    #[cfg(feature = "auth")]
    {
        if let Some(dir) = data_dir {
            return crate::auth::has_stored_credential(dir, kind);
        }
        crate::config::default_data_dir()
            .is_ok_and(|dir| crate::auth::has_stored_credential(&dir, kind))
    }
    #[cfg(not(feature = "auth"))]
    {
        let _ = (data_dir, kind);
        false
    }
}

/// The same without a look at the catalog.
pub(super) fn environment_statuses(data_dir: Option<&Path>) -> Vec<ProviderStatus> {
    provider_statuses(None, data_dir)
}

fn provider_statuses(agent_dir: Option<&Path>, data_dir: Option<&Path>) -> Vec<ProviderStatus> {
    let catalog_exists = agent_dir.is_some_and(has_oms_catalog);

    ProviderKind::ALL
        .into_iter()
        .map(|kind| {
            let (configured, source, default_model) = match kind {
                ProviderKind::OpenAi => {
                    let base_model = kind.default_model().to_owned();
                    if catalog_exists {
                        #[cfg(feature = "provider-openai")]
                        {
                            let loaded = agent_dir
                                .and_then(|dir| {
                                    oms_model_catalog::ModelCatalog::read(dir).ok().flatten()
                                })
                                .and_then(|catalog| catalog.load(None, None).ok());
                            match loaded {
                                Some(loaded) => (
                                    true,
                                    format!(
                                        "~/.oms/agent/models.yml ({}/{})",
                                        loaded.profile.provider_id, loaded.profile.model_id
                                    ),
                                    loaded.profile.model_id,
                                ),
                                None => (
                                    true,
                                    "~/.oms/agent/models.yml (cannot be used)".to_owned(),
                                    base_model,
                                ),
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
                    } else if auth_store_has_provider(data_dir, kind) {
                        (true, "oms-auth:agent.db".to_owned(), base_model)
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
                    } else if auth_store_has_provider(data_dir, kind) {
                        (true, "oms-auth:agent.db".to_owned(), base_model)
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
                    } else if auth_store_has_provider(data_dir, kind) {
                        (true, "oms-auth:agent.db".to_owned(), base_model)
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
                            let probe_opts = oms_provider_bedrock::AwsProfileProbeOptions::default(
                            )
                            .with_allow_credential_process(aws_credential_process_allowed());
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
                            let has_aws_file = home_dir().is_some_and(|home| {
                                ["credentials", "config"]
                                    .iter()
                                    .any(|name| home.join(".aws").join(name).is_file())
                            });
                            if non_empty_env("AWS_PROFILE").is_some() || has_aws_file {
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
                    } else if auth_store_has_provider(data_dir, kind) {
                        (true, "oms-auth:agent.db".to_owned(), base_model)
                    } else {
                        (false, "not configured".to_owned(), base_model)
                    }
                }
                ProviderKind::Xai => {
                    let base_model = kind.default_model().to_owned();
                    if non_empty_env("XAI_API_KEY").is_some() {
                        (true, "env:XAI_API_KEY".to_owned(), base_model)
                    } else if auth_store_has_provider(data_dir, kind) {
                        (true, "oms-auth:agent.db".to_owned(), base_model)
                    } else {
                        (false, "not configured".to_owned(), base_model)
                    }
                }
                ProviderKind::Copilot => {
                    let base_model = kind.default_model().to_owned();
                    if non_empty_env("GITHUB_COPILOT_TOKEN").is_some() {
                        (true, "env:GITHUB_COPILOT_TOKEN".to_owned(), base_model)
                    } else if non_empty_env("GITHUB_TOKEN").is_some() {
                        (true, "env:GITHUB_TOKEN".to_owned(), base_model)
                    } else if auth_store_has_provider(data_dir, kind) {
                        (true, "oms-auth:agent.db".to_owned(), base_model)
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
