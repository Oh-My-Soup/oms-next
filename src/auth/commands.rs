//! CLI subcommand handlers for `oms-next auth` (`status`, `list`, `login`, `add`, `remove`).
//!
//! # Security Invariants (`R19`, `CS-54`, `CS-56`)
//! - API keys are accepted ONLY via an environment variable (`--api-key-env`) or stdin, NEVER as a
//!   command-line argument (avoiding exposure via process listings and shell history).
//! - All stdout/stderr and JSON outputs print strictly non-secret metadata.

#![expect(clippy::print_stdout, reason = "command line output")]
#![cfg_attr(
    feature = "auth",
    expect(
        clippy::print_stderr,
        reason = "interactive OAuth login prompts go to stderr so stdout stays JSON-clean"
    )
)]

use std::path::Path;
#[cfg(feature = "auth")]
use std::{
    io::{self, BufRead as _},
    sync::Arc,
};

use oms_admin::json_output::print_json;
#[cfg(feature = "auth")]
use oms_auth::{
    ApiKeySecret, CredentialId, CredentialSecret, DEFAULT_OAUTH_HTTP_TIMEOUT,
    DeviceCodeFlowOptions, LoopbackCallbackConfig, OAuthEngine, OAuthGrantMode, ProviderId,
    ReqwestOAuthTransport, SecretString, StoredCredentialMeta, builtin_oauth_descriptor,
    builtin_oauth_descriptors,
};
#[cfg(feature = "auth")]
use tokio::sync::oneshot;

use super::inspect_auth_store;
#[cfg(feature = "auth")]
use super::{
    default_auth_db_path, list_stored_credentials, open_credential_store,
    open_existing_credential_store,
};
use crate::config::OmsResult;
#[cfg(not(feature = "auth"))]
use crate::modules::format_enable_hint;

/// Canonical `oms-auth` providers that read API keys from `agent.db` in `oms-next`.
#[cfg(feature = "auth")]
const API_KEY_AUTH_PROVIDERS: &[&str] = &["openai", "anthropic", "google", "openrouter", "xai"];

/// Map friendly CLI aliases (`codex`, `copilot`, `gemini`, `claude`) to canonical `oms-auth`
/// [`ProviderId`]s.
#[cfg(feature = "auth")]
pub(super) fn normalize_auth_provider_id(raw: &str) -> OmsResult<ProviderId> {
    let trimmed = raw.trim().to_ascii_lowercase();
    match trimmed.as_str() {
        "codex" => Ok(ProviderId::openai_codex()),
        "copilot" => Ok(ProviderId::github_copilot()),
        "gemini" => Ok(ProviderId::google()),
        "claude" => Ok(ProviderId::anthropic()),
        other => ProviderId::new(other)
            .map_err(|error| format!("invalid provider identifier `{raw}`: {error}")),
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
            .map(normalize_auth_provider_id)
            .transpose()?;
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

/// Run `oms-next auth login <provider>` using the built-in OAuth 2.0 PKCE or Device-Code flow.
pub async fn run_auth_login_cmd(
    data_dir: &Path,
    provider: &str,
    callback_port: Option<u16>,
    json_out: bool,
) -> OmsResult<()> {
    #[cfg(feature = "auth")]
    {
        let provider_id = normalize_auth_provider_id(provider)?;
        if provider_id == ProviderId::google() {
            return Err(
                "OAuth login for `google` is not yet available (no registered Google OAuth client ID); set `GEMINI_API_KEY` or run `oms-next auth add google`"
                    .to_owned(),
            );
        }
        let Some(descriptor) = builtin_oauth_descriptor(&provider_id) else {
            let descriptors = builtin_oauth_descriptors();
            let supported: Vec<&str> = descriptors
                .iter()
                .filter(|entry| entry.provider != ProviderId::google())
                .map(|entry| entry.provider.as_str())
                .collect();
            return Err(format!(
                "provider `{provider_id}` does not have a built-in OAuth login flow (supported OAuth providers: {}; use `oms-next auth add {provider_id}` to store an API key)",
                supported.join(", ")
            ));
        };

        let store = Arc::new(open_credential_store(data_dir, None)?);
        let transport = ReqwestOAuthTransport::new(DEFAULT_OAUTH_HTTP_TIMEOUT)
            .map_err(|error| format!("failed constructing OAuth HTTP transport: {error}"))?;
        let engine = OAuthEngine::new(store, Arc::new(transport));

        let manual_rx = if descriptor.grant_mode == OAuthGrantMode::AuthorizationCodePkce {
            let (tx, rx) = oneshot::channel::<String>();
            std::thread::spawn(move || {
                let mut line = String::new();
                if io::stdin().lock().read_line(&mut line).is_ok() {
                    let trimmed = line.trim().to_owned();
                    if !trimmed.is_empty() {
                        #[expect(
                            clippy::let_underscore_must_use,
                            reason = "loopback callback may already have completed and dropped the receiver"
                        )]
                        let _ = tx.send(trimmed);
                    }
                }
            });
            Some(rx)
        } else {
            None
        };

        let meta = login_with_engine(
            &engine,
            &provider_id,
            callback_port,
            manual_rx,
            |authorize_url, redirect_uri| {
                eprintln!(
                    "Open this URL in your browser to sign in to `{}`:",
                    descriptor.display_name
                );
                eprintln!("  {authorize_url}");
                eprintln!("Listening for loopback callback on {redirect_uri}");
                eprintln!(
                    "If your browser is on another machine, paste the redirected callback URL or authorization code here and press Enter:"
                );
            },
            |prompt| {
                eprintln!(
                    "Complete device authorization for `{}`:",
                    descriptor.display_name
                );
                if let Some(complete) = &prompt.verification_uri_complete {
                    eprintln!("  Open: {complete}");
                } else {
                    eprintln!("  Open: {}", prompt.verification_uri);
                }
                eprintln!("  Code: {}", prompt.user_code);
                eprintln!("Waiting for authorization...");
            },
        )
        .await?;

        if json_out {
            return print_json(&meta);
        }
        let label = meta
            .email
            .as_deref()
            .or(meta.label.as_deref())
            .unwrap_or(meta.identity_key.as_str());
        println!(
            "Stored OAuth credential #{} for `{}` ({label}) in `{}`.",
            meta.id.as_u64(),
            meta.provider.as_str(),
            default_auth_db_path(data_dir).display()
        );
        Ok(())
    }
    #[cfg(not(feature = "auth"))]
    {
        let _ = (data_dir, provider, callback_port, json_out);
        Err(format_enable_hint("auth", None))
    }
}

#[cfg(feature = "auth")]
pub(super) async fn login_with_engine<FPkce, FDevice>(
    engine: &OAuthEngine,
    provider_id: &ProviderId,
    callback_port: Option<u16>,
    manual_paste_rx: Option<oneshot::Receiver<String>>,
    on_authorize_url: FPkce,
    on_device_prompt: FDevice,
) -> OmsResult<StoredCredentialMeta>
where
    FPkce: FnOnce(&str, &str),
    FDevice: FnOnce(&oms_auth::DeviceCodePrompt),
{
    let descriptor = engine
        .descriptor(provider_id)
        .map_err(|error| format!("OAuth descriptor lookup failed for `{provider_id}`: {error}"))?;
    match descriptor.grant_mode {
        OAuthGrantMode::AuthorizationCodePkce => {
            let config = LoopbackCallbackConfig {
                preferred_port: callback_port.unwrap_or(descriptor.default_callback_port),
                callback_path: descriptor.callback_path,
                ..LoopbackCallbackConfig::default()
            };
            engine
                .login_with_pkce_loopback(provider_id, config, manual_paste_rx, on_authorize_url)
                .await
                .map_err(|error| format!("OAuth PKCE login failed for `{provider_id}`: {error}"))
        }
        OAuthGrantMode::DeviceCode => engine
            .login_with_device_code(
                provider_id,
                DeviceCodeFlowOptions::default(),
                on_device_prompt,
            )
            .await
            .map_err(|error| {
                format!("OAuth device-code login failed for `{provider_id}`: {error}")
            }),
    }
}

/// Run `oms-next auth add <provider>` to store an encrypted API key read from `--api-key-env` or
/// standard input (never from a command-line argument).
pub fn run_auth_add_cmd(
    data_dir: &Path,
    provider: &str,
    api_key_env: Option<&str>,
    label: Option<&str>,
    json_out: bool,
) -> OmsResult<()> {
    #[cfg(feature = "auth")]
    {
        let raw_key = if let Some(var_name) = api_key_env {
            let trimmed_var = var_name.trim();
            if trimmed_var.is_empty() {
                return Err("--api-key-env must not be empty".to_owned());
            }
            let value = std::env::var(trimmed_var).map_err(|_| {
                format!("environment variable `{trimmed_var}` is not set for `oms-next auth add`")
            })?;
            value.trim_end_matches(['\r', '\n']).to_owned()
        } else {
            let mut buf = String::new();
            io::stdin()
                .lock()
                .read_line(&mut buf)
                .map_err(|error| format!("failed reading API key from stdin: {error}"))?;
            buf.trim_end_matches(['\r', '\n']).to_owned()
        };

        let meta = add_api_key_credential(data_dir, provider, raw_key, label)?;
        if json_out {
            return print_json(&meta);
        }
        let display_label = meta.label.as_deref().unwrap_or(meta.identity_key.as_str());
        println!(
            "Stored API key credential #{} for `{}` ({display_label}) in `{}`.",
            meta.id.as_u64(),
            meta.provider.as_str(),
            default_auth_db_path(data_dir).display()
        );
        Ok(())
    }
    #[cfg(not(feature = "auth"))]
    {
        let _ = (data_dir, provider, api_key_env, label, json_out);
        Err(format_enable_hint("auth", None))
    }
}

#[cfg(feature = "auth")]
pub(super) fn add_api_key_credential(
    data_dir: &Path,
    provider: &str,
    raw_key: String,
    label: Option<&str>,
) -> OmsResult<StoredCredentialMeta> {
    if raw_key.trim().is_empty() {
        return Err(
            "API key must not be empty (pipe the key on stdin or pass `--api-key-env <VAR>`)"
                .to_owned(),
        );
    }
    let provider_id = normalize_auth_provider_id(provider)?;
    if !API_KEY_AUTH_PROVIDERS.contains(&provider_id.as_str()) {
        return Err(format!(
            "provider `{provider_id}` does not read API keys from `agent.db` (supported providers for `oms-next auth add`: {})",
            API_KEY_AUTH_PROVIDERS.join(", ")
        ));
    }
    let secret_str =
        SecretString::new(raw_key).map_err(|error| format!("invalid API key secret: {error}"))?;
    let mut api_key = ApiKeySecret::new(secret_str);
    if let Some(lbl) = label.map(str::trim).filter(|val| !val.is_empty()) {
        api_key = api_key.with_label(lbl);
    }
    let store = open_credential_store(data_dir, None)?;
    store
        .upsert_credential(&provider_id, &CredentialSecret::api_key(api_key), false)
        .map_err(|error| format!("failed storing `{provider_id}` credential: {error}"))
}

/// Run `oms-next auth remove <id>` to permanently delete one credential row from `agent.db`.
pub fn run_auth_remove_cmd(data_dir: &Path, credential_id: u64, json_out: bool) -> OmsResult<()> {
    #[cfg(feature = "auth")]
    {
        let Some(store) = open_existing_credential_store(data_dir, None)? else {
            return Err(format!(
                "credential #{credential_id} not found: `{}` does not exist",
                default_auth_db_path(data_dir).display()
            ));
        };
        let id = CredentialId::new(credential_id)
            .map_err(|error| format!("invalid credential ID #{credential_id}: {error}"))?;
        let removed = store
            .delete_credential(id)
            .map_err(|error| format!("failed removing credential #{credential_id}: {error}"))?;
        if !removed {
            return Err(format!(
                "credential #{credential_id} not found in `{}`",
                default_auth_db_path(data_dir).display()
            ));
        }
        if json_out {
            return print_json(&serde_json::json!({
                "removed": true,
                "id": credential_id,
            }));
        }
        println!(
            "Removed credential #{credential_id} from `{}`.",
            default_auth_db_path(data_dir).display()
        );
        Ok(())
    }
    #[cfg(not(feature = "auth"))]
    {
        let _ = (data_dir, credential_id, json_out);
        Err(format_enable_hint("auth", None))
    }
}
