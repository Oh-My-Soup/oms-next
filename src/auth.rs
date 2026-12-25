//! Encrypted credential store (`agent.db`), OAuth login/refresh coordination, and multi-account
//! broker integration via `oms-auth` (RFC-0001 `R13`, `R19`, `CS-54`, `CS-56`).
//!
//! # Security Invariants
//! - `#![forbid(unsafe_code)]`
//! - `agent.db` and its vault key directory MUST reside strictly outside any project workspace
//!   so workspace tools can never read or tamper with sealed credentials (`R13`).
//! - Provider credential lookup registers secrets directly into
//!   [`oms_security_runtime::ScopedHttpCredentialBroker`] and returns ONLY opaque
//!   `oms_auth::BrokeredCredentialHandle` / [`oms_contracts::SecretHandleId`] handles — never
//!   raw secret strings (`R19`).

#![forbid(unsafe_code)]

mod commands;
#[cfg(all(
    feature = "auth",
    any(
        test,
        feature = "provider-anthropic",
        feature = "provider-copilot",
        feature = "provider-google",
        feature = "provider-openai",
        feature = "provider-openrouter",
        feature = "provider-xai",
    )
))]
mod refresh_broker;
#[cfg(feature = "auth")]
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};

#[cfg(feature = "auth")]
use oms_auth::{CredentialStore, ProviderId, StoredCredentialMeta};
use serde::Serialize;

pub use self::commands::{
    run_auth_add_cmd, run_auth_list_cmd, run_auth_login_cmd, run_auth_remove_cmd,
    run_auth_status_cmd,
};
#[cfg(all(feature = "auth", feature = "provider-copilot"))]
pub(crate) use self::refresh_broker::build_oauth_refresh_coordinator;
#[cfg(all(feature = "auth", feature = "provider-openai"))]
pub(crate) use self::refresh_broker::select_and_register_for_provider_id;
#[cfg(all(
    feature = "auth",
    any(
        test,
        feature = "provider-anthropic",
        feature = "provider-google",
        feature = "provider-openai",
        feature = "provider-openrouter",
        feature = "provider-xai",
    )
))]
pub(crate) use self::refresh_broker::{
    BrokeredAuthRequest, select_and_register_provider_credential,
};
#[cfg(feature = "auth")]
use crate::config::{OmsResult, path_inside_workspace};
#[cfg(feature = "auth")]
use crate::providers::ProviderKind;

/// File name of the encrypted SQLite credential database inside `data_dir`.
const AUTH_DB_FILENAME: &str = "agent.db";

/// Subdirectory inside `data_dir` storing the private vault key when OS keychain is unused.
#[cfg(feature = "auth")]
const AUTH_VAULT_DIRNAME: &str = "vault";

/// Default path of the encrypted credential database inside `data_dir`.
pub(super) fn default_auth_db_path(data_dir: &Path) -> PathBuf {
    data_dir.join(AUTH_DB_FILENAME)
}

/// Default path of the private vault key directory inside `data_dir`.
#[cfg(feature = "auth")]
fn default_vault_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(AUTH_VAULT_DIRNAME)
}

/// Non-secret summary of the encrypted credential store for `oms-next doctor` and `oms-next auth`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct AuthStoreSummary {
    pub(crate) compiled: bool,
    pub(crate) db_path: PathBuf,
    pub(crate) initialized: bool,
    pub(crate) credential_count: usize,
    pub(crate) providers: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) key_fingerprint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
}

/// Map an `oms-next` [`ProviderKind`] to its canonical `oms-auth` [`ProviderId`], if supported.
#[cfg(feature = "auth")]
pub(super) fn provider_id_for_kind(kind: ProviderKind) -> Option<ProviderId> {
    match kind {
        ProviderKind::OpenAi => ProviderId::new("openai").ok(),
        ProviderKind::Anthropic => Some(ProviderId::anthropic()),
        ProviderKind::Google => Some(ProviderId::google()),
        ProviderKind::OpenRouter => Some(ProviderId::openrouter()),
        ProviderKind::Xai => Some(ProviderId::xai()),
        ProviderKind::Copilot => Some(ProviderId::github_copilot()),
        ProviderKind::Bedrock
        | ProviderKind::Ollama
        | ProviderKind::Azure
        | ProviderKind::Vertex => None,
    }
}

/// Open (or create) the encrypted `oms-auth` [`CredentialStore`] under `data_dir`, failing closed
/// if `data_dir`, `agent.db`, or the vault directory resides inside `workspace` (`R13`/`R19`).
#[cfg(feature = "auth")]
pub fn open_credential_store(
    data_dir: &Path,
    workspace: Option<&Path>,
) -> OmsResult<CredentialStore> {
    let db_path = default_auth_db_path(data_dir);
    let vault_dir = default_vault_dir(data_dir);
    if let Some(ws) = workspace {
        if path_inside_workspace(&db_path, ws) || path_inside_workspace(&vault_dir, ws) {
            return Err(format!(
                "refusing to open encrypted credential store inside workspace `{}` (R13/R19)",
                ws.display()
            ));
        }
    }
    CredentialStore::open_with_private_file_vault(&db_path, vault_dir).map_err(|error| {
        format!(
            "failed opening encrypted credential store `{}`: {error}",
            db_path.display()
        )
    })
}

/// Open an existing `agent.db` read/write without creating a new database if none exists yet.
#[cfg(feature = "auth")]
pub(crate) fn open_existing_credential_store(
    data_dir: &Path,
    workspace: Option<&Path>,
) -> OmsResult<Option<CredentialStore>> {
    let db_path = default_auth_db_path(data_dir);
    if !db_path.is_file() {
        return Ok(None);
    }
    open_credential_store(data_dir, workspace).map(Some)
}

/// Inspect non-secret metadata for all active credentials in `data_dir/agent.db`.
#[cfg(feature = "auth")]
pub(super) fn list_stored_credentials(
    data_dir: &Path,
    provider_filter: Option<&ProviderId>,
) -> OmsResult<Vec<StoredCredentialMeta>> {
    let Some(store) = open_existing_credential_store(data_dir, None)? else {
        return Ok(Vec::new());
    };
    store
        .list_metadata(provider_filter)
        .map_err(|error| format!("failed listing stored credentials: {error}"))
}

/// Check whether `data_dir/agent.db` holds at least one active credential for `kind` without
/// decrypting any secret payload.
#[cfg(feature = "auth")]
pub(crate) fn has_stored_credential(data_dir: &Path, kind: ProviderKind) -> bool {
    if kind == ProviderKind::OpenAi {
        let has_openai = ProviderId::new("openai").is_ok_and(|provider_id| {
            list_stored_credentials(data_dir, Some(&provider_id)).is_ok_and(|rows| !rows.is_empty())
        });
        let has_codex = list_stored_credentials(data_dir, Some(&ProviderId::openai_codex()))
            .is_ok_and(|rows| !rows.is_empty());
        return has_openai || has_codex;
    }
    let Some(provider_id) = provider_id_for_kind(kind) else {
        return false;
    };
    list_stored_credentials(data_dir, Some(&provider_id)).is_ok_and(|rows| !rows.is_empty())
}

/// Produce a secret-free [`AuthStoreSummary`] for diagnostics (`oms-next doctor`, `oms-next auth`).
pub(crate) fn inspect_auth_store(data_dir: &Path) -> AuthStoreSummary {
    let db_path = default_auth_db_path(data_dir);
    #[cfg(feature = "auth")]
    {
        if !db_path.is_file() {
            return AuthStoreSummary {
                compiled: true,
                db_path,
                initialized: false,
                credential_count: 0,
                providers: Vec::new(),
                key_fingerprint: None,
                error: None,
            };
        }
        match open_credential_store(data_dir, None) {
            Ok(store) => {
                let fingerprint = store.active_key_fingerprint().ok();
                match store.list_metadata(None) {
                    Ok(rows) => {
                        let mut providers: Vec<String> = rows
                            .iter()
                            .map(|row| row.provider.as_str().to_owned())
                            .collect();
                        providers.sort();
                        providers.dedup();
                        AuthStoreSummary {
                            compiled: true,
                            db_path,
                            initialized: true,
                            credential_count: rows.len(),
                            providers,
                            key_fingerprint: fingerprint,
                            error: None,
                        }
                    }
                    Err(error) => AuthStoreSummary {
                        compiled: true,
                        db_path,
                        initialized: true,
                        credential_count: 0,
                        providers: Vec::new(),
                        key_fingerprint: fingerprint,
                        error: Some(error.to_string()),
                    },
                }
            }
            Err(error) => AuthStoreSummary {
                compiled: true,
                db_path,
                initialized: true,
                credential_count: 0,
                providers: Vec::new(),
                key_fingerprint: None,
                error: Some(error),
            },
        }
    }
    #[cfg(not(feature = "auth"))]
    {
        AuthStoreSummary {
            compiled: false,
            initialized: db_path.is_file(),
            db_path,
            credential_count: 0,
            providers: Vec::new(),
            key_fingerprint: None,
            error: None,
        }
    }
}
