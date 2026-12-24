//! Encrypted credential store (`agent.db`) and multi-account broker integration via `oms-auth`
//! (RFC-0001 `R13`, `R19`, `CS-54`, `CS-56`).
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
#![expect(clippy::print_stdout, reason = "command line output")]

use std::path::{Path, PathBuf};
#[cfg(feature = "auth")]
use std::sync::Arc;

use oms_admin::json_output::print_json;
#[cfg(feature = "auth")]
use oms_auth::{
    AccountPoolManager, BrokerRegistrationSpec, BrokeredCredentialHandle, CredentialStore,
    ProviderId, SelectionOptions, StoredCredentialMeta,
};
#[cfg(feature = "auth")]
use oms_contracts::{RedirectPolicy, SessionId};
#[cfg(feature = "auth")]
use oms_security_runtime::{ScopedHttpCredentialBroker, canonical_origin};
use serde::Serialize;
#[cfg(feature = "auth")]
use url::Url;

use crate::config::OmsResult;
#[cfg(feature = "auth")]
use crate::config::path_inside_workspace;
#[cfg(not(feature = "auth"))]
use crate::modules::format_enable_hint;
#[cfg(feature = "auth")]
use crate::providers::ProviderKind;

/// File name of the encrypted SQLite credential database inside `data_dir`.
pub const AUTH_DB_FILENAME: &str = "agent.db";

/// Subdirectory inside `data_dir` storing the private vault key when OS keychain is unused.
pub const AUTH_VAULT_DIRNAME: &str = "vault";

/// Default path of the encrypted credential database inside `data_dir`.
pub fn default_auth_db_path(data_dir: &Path) -> PathBuf {
    data_dir.join(AUTH_DB_FILENAME)
}

/// Default path of the private vault key directory inside `data_dir`.
pub fn default_vault_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(AUTH_VAULT_DIRNAME)
}

/// Non-secret summary of the encrypted credential store for `oms-next doctor` and `oms-next auth`.
#[derive(Debug, Clone, Serialize)]
pub struct AuthStoreSummary {
    pub compiled: bool,
    pub db_path: PathBuf,
    pub initialized: bool,
    pub credential_count: usize,
    pub providers: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_fingerprint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Map an `oms-next` [`ProviderKind`] to its canonical `oms-auth` [`ProviderId`], if supported.
#[cfg(feature = "auth")]
pub fn provider_id_for_kind(kind: ProviderKind) -> Option<ProviderId> {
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
pub fn open_existing_credential_store(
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
pub fn list_stored_credentials(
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
    let Some(provider_id) = provider_id_for_kind(kind) else {
        return false;
    };
    list_stored_credentials(data_dir, Some(&provider_id)).is_ok_and(|rows| !rows.is_empty())
}

/// Parameters for selecting and registering a stored provider credential directly inside
/// [`ScopedHttpCredentialBroker`] (`R19`).
#[cfg(feature = "auth")]
pub(crate) struct BrokeredAuthRequest<'a> {
    pub(crate) data_dir: &'a Path,
    pub(crate) workspace: Option<&'a Path>,
    pub(crate) kind: ProviderKind,
    pub(crate) session_id: SessionId,
    pub(crate) model_id: &'a str,
    pub(crate) endpoint_url: &'a str,
    pub(crate) allowed_paths: Vec<String>,
    pub(crate) provider_module_id: &'a str,
    pub(crate) credential_header: &'a str,
    pub(crate) credential_prefix: Option<&'a str>,
}

/// Select the highest-ranked active account for `request.kind` from `agent.db` via
/// [`AccountPoolManager`] and register its secret directly inside `broker` with strict origin,
/// path, method, and `RedirectPolicy::DenyAll` bounds, returning ONLY opaque handles (`R19`).
#[cfg(feature = "auth")]
pub(crate) fn select_and_register_provider_credential(
    request: BrokeredAuthRequest<'_>,
    broker: &ScopedHttpCredentialBroker,
) -> OmsResult<Option<BrokeredCredentialHandle>> {
    let Some(provider_id) = provider_id_for_kind(request.kind) else {
        return Ok(None);
    };
    let Some(store) = open_existing_credential_store(request.data_dir, request.workspace)? else {
        return Ok(None);
    };
    let active = store.list_metadata(Some(&provider_id)).map_err(|error| {
        format!("failed querying `{provider_id}` credentials in agent.db: {error}")
    })?;
    if active.is_empty() {
        return Ok(None);
    }

    let parsed = Url::parse(request.endpoint_url)
        .map_err(|error| format!("invalid endpoint URL for brokered credential: {error}"))?;
    let origin = canonical_origin(&parsed)
        .map_err(|error| format!("invalid endpoint origin for brokered credential: {error}"))?;

    let spec = BrokerRegistrationSpec::bearer(request.provider_module_id, vec![origin])
        .with_allowed_path_prefixes(request.allowed_paths)
        .with_allowed_methods(vec!["POST".to_owned()])
        .with_max_redirect_policy(RedirectPolicy::DenyAll)
        .with_credential_header(
            request.credential_header.to_owned(),
            request.credential_prefix.map(str::to_owned),
        );

    let pool = AccountPoolManager::new(Arc::new(store));
    let options = SelectionOptions::for_session(request.session_id).with_model_id(request.model_id);
    let (_selected, handle) = pool
        .select_and_register_in_broker(&provider_id, &options, broker, &spec)
        .map_err(|error| format!("failed selecting brokered `{provider_id}` account: {error}"))?;

    Ok(Some(handle))
}

/// Produce a secret-free [`AuthStoreSummary`] for diagnostics (`oms-next doctor`, `oms-next auth`).
pub fn inspect_auth_store(data_dir: &Path) -> AuthStoreSummary {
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

/// Run `oms-next auth status` (secret-free encrypted store inspection).
pub fn run_auth_status_cmd(data_dir: &Path, json_out: bool) -> OmsResult<()> {
    let summary = inspect_auth_store(data_dir);
    if json_out {
        return print_json(&summary);
    }
    println!("oms-next Encrypted Credential Store (`oms-auth`):");
    println!(
        "  compiled    : {}",
        if summary.compiled {
            "yes"
        } else {
            "no (enable `auth`)"
        }
    );
    println!("  database    : {}", summary.db_path.display());
    println!(
        "  initialized : {}",
        if summary.initialized { "yes" } else { "no" }
    );
    if let Some(fp) = &summary.key_fingerprint {
        println!("  key_fp      : {fp}");
    }
    println!("  credentials : {}", summary.credential_count);
    if !summary.providers.is_empty() {
        println!("  providers   : {}", summary.providers.join(", "));
    }
    if let Some(error) = &summary.error {
        println!("  error       : {error}");
    }
    #[cfg(not(feature = "auth"))]
    println!("\n{}", format_enable_hint("auth", None));
    Ok(())
}

/// Run `oms-next auth list` (non-secret account metadata rows).
pub fn run_auth_list_cmd(
    data_dir: &Path,
    provider_filter: Option<&str>,
    json_out: bool,
) -> OmsResult<()> {
    #[cfg(feature = "auth")]
    {
        let parsed_filter = provider_filter
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .map(ProviderId::new)
            .transpose()
            .map_err(|error| format!("invalid provider filter: {error}"))?;
        let rows = list_stored_credentials(data_dir, parsed_filter.as_ref())?;
        if json_out {
            return print_json(&rows);
        }
        if rows.is_empty() {
            println!(
                "No active credentials stored in `{}`.",
                default_auth_db_path(data_dir).display()
            );
            return Ok(());
        }
        println!(
            "Stored Credentials ({} active in `{}`):",
            rows.len(),
            default_auth_db_path(data_dir).display()
        );
        for row in rows {
            let label = row
                .email
                .as_deref()
                .or(row.label.as_deref())
                .unwrap_or(row.identity_key.as_str());
            println!(
                "  #{:<4} {:<16} {:<14} {}",
                row.id.as_u64(),
                row.provider.as_str(),
                row.kind.as_str(),
                label
            );
        }
        Ok(())
    }
    #[cfg(not(feature = "auth"))]
    {
        let _ = (data_dir, provider_filter, json_out);
        Err(format_enable_hint("auth", None))
    }
}

#[cfg(feature = "auth")]
#[cfg(test)]
mod tests {
    use std::{
        fs,
        time::{SystemTime, UNIX_EPOCH},
    };

    use oms_auth::{ApiKeySecret, CredentialSecret, SecretString};
    use oms_security_runtime::LiveEpochFence;

    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "oms-next-auth-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn credential_store_refuses_opening_inside_workspace() {
        let dir = temp_dir("containment");
        let ws = dir.join("workspace");
        let data_inside = ws.join("data");
        fs::create_dir_all(&data_inside).unwrap();

        let err = open_credential_store(&data_inside, Some(&ws)).unwrap_err();
        assert!(err.contains("inside workspace"), "{err}");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stored_credential_registers_opaque_handle_in_broker_without_exposing_secret() {
        let dir = temp_dir("broker");
        let ws = dir.join("workspace");
        let data = dir.join("data");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&data).unwrap();

        let raw_secret = "sk-test-oms-auth-secret-9876543210";
        let store = open_credential_store(&data, Some(&ws)).unwrap();
        let secret =
            CredentialSecret::ApiKey(ApiKeySecret::new(SecretString::new(raw_secret).unwrap()));
        store
            .upsert_credential(&ProviderId::anthropic(), &secret, false)
            .unwrap();
        drop(store);

        assert!(has_stored_credential(&data, ProviderKind::Anthropic));
        assert!(!has_stored_credential(&data, ProviderKind::Xai));

        let broker = ScopedHttpCredentialBroker::new(LiveEpochFence::initial()).unwrap();
        let handle = select_and_register_provider_credential(
            BrokeredAuthRequest {
                data_dir: &data,
                workspace: Some(&ws),
                kind: ProviderKind::Anthropic,
                session_id: SessionId::new(1),
                model_id: "claude-sonnet-4-6",
                endpoint_url: "https://api.anthropic.com/v1/messages",
                allowed_paths: vec!["/v1/messages".to_owned()],
                provider_module_id: "oms/provider-anthropic",
                credential_header: "x-api-key",
                credential_prefix: None,
            },
            &broker,
        )
        .unwrap()
        .expect("expected brokered handle");

        let debug_str = format!("{handle:?}");
        assert!(!debug_str.contains(raw_secret), "{debug_str}");
        assert_eq!(handle.provider, ProviderId::anthropic());

        let summary = inspect_auth_store(&data);
        assert!(summary.compiled);
        assert!(summary.initialized);
        assert_eq!(summary.credential_count, 1);
        assert_eq!(summary.providers, vec!["anthropic"]);

        fs::remove_dir_all(&dir).unwrap();
    }
}
