//! Proactive startup and mid-session OAuth token refresh coordination for brokered HTTP
//! credentials (`oms-auth` + `oms-security-runtime`).
//!
//! # Security Invariants (`R19`, `CS-54`, `CS-56`)
//! - Raw access and refresh tokens NEVER leave [`CredentialStore`] / [`ScopedHttpCredentialBroker`].
//! - Before an OAuth credential is registered for a session AND before every outbound HTTP call
//!   on an OAuth-backed broker, [`OAuthRefreshCoordinator::ensure_fresh_token`] refreshes expiring
//!   tokens through a single-flight lock and registers the rotated token directly inside
//!   [`ScopedHttpCredentialBroker`] (which automatically binds it into the shared
//!   [`oms_security_runtime::StreamingLiteralRedactor`]).

use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
};
#[cfg(any(
    test,
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-openai",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex as StdMutex, PoisonError},
};

#[cfg(any(
    test,
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-openai",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
use async_trait::async_trait;
#[cfg(any(
    test,
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-openai",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
use oms_auth::{
    AccountPoolManager, AuthError, BrokerRegistrationSpec, BrokeredCredentialHandle, CredentialId,
    CredentialKind, CredentialSecret, ProviderId, RefreshOutcome, SelectionOptions,
    StoredCredentialMeta,
};
use oms_auth::{
    CredentialStore, DEFAULT_OAUTH_HTTP_TIMEOUT, OAuthHttpTransport, OAuthRefreshCoordinator,
    ReqwestOAuthTransport, builtin_oauth_descriptors,
};
#[cfg(any(
    test,
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-openai",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
use oms_contracts::{
    HttpBrokerRequest, HttpBrokerResponse, RedirectPolicy, SecretHandleId, SessionId,
};
#[cfg(any(
    test,
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-openai",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
use oms_sdk::{HttpBrokerStreamResponse, HttpCredentialBroker, SdkError};
#[cfg(any(
    test,
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-openai",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
use oms_security_runtime::{ScopedHttpCredentialBroker, canonical_origin};
#[cfg(any(
    test,
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-openai",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
#[cfg(any(
    test,
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-openai",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
use url::Url;

#[cfg(any(
    test,
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-openai",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
use super::{open_existing_credential_store, provider_id_for_kind};
use crate::config::OmsResult;
#[cfg(any(
    test,
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-openai",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
use crate::providers::ProviderKind;

/// Construct a production [`OAuthRefreshCoordinator`] loaded with all built-in provider OAuth
/// descriptors and a redirect-disabled [`ReqwestOAuthTransport`].
pub(crate) fn build_oauth_refresh_coordinator(
    store: Arc<CredentialStore>,
) -> OmsResult<Arc<OAuthRefreshCoordinator>> {
    let transport = ReqwestOAuthTransport::new(DEFAULT_OAUTH_HTTP_TIMEOUT)
        .map_err(|error| format!("failed constructing OAuth HTTP transport: {error}"))?;
    Ok(build_oauth_refresh_coordinator_with_transport(
        store,
        Arc::new(transport),
    ))
}

/// Construct an [`OAuthRefreshCoordinator`] backed by an explicit [`OAuthHttpTransport`]
/// (also used by offline refresh tests).
pub(crate) fn build_oauth_refresh_coordinator_with_transport(
    store: Arc<CredentialStore>,
    transport: Arc<dyn OAuthHttpTransport>,
) -> Arc<OAuthRefreshCoordinator> {
    let mut descriptors = BTreeMap::new();
    for descriptor in builtin_oauth_descriptors() {
        descriptors.insert(descriptor.provider.clone(), descriptor);
    }
    Arc::new(OAuthRefreshCoordinator::new(
        store,
        transport,
        Arc::new(RwLock::new(descriptors)),
    ))
}

/// Parameters for selecting and registering a stored provider credential directly inside
/// [`ScopedHttpCredentialBroker`] (`R19`).
#[cfg(any(
    test,
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-openai",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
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
    pub(crate) oauth_credential_header: Option<&'a str>,
    pub(crate) oauth_credential_prefix: Option<&'a str>,
}

/// Selected and broker-registered provider credential paired with its ready-to-use HTTP broker
/// (automatically wrapped with mid-session OAuth token refresh for OAuth credentials).
#[cfg(any(
    test,
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-openai",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
pub(crate) struct RegisteredProviderCredential {
    #[cfg_attr(
        not(feature = "provider-openai"),
        expect(
            dead_code,
            reason = "Codex provider configuration reads metadata fields"
        )
    )]
    pub(crate) meta: StoredCredentialMeta,
    pub(crate) handle: BrokeredCredentialHandle,
    pub(crate) broker: Arc<dyn HttpCredentialBroker>,
}

#[cfg(any(
    test,
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-openai",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
#[derive(Clone)]
struct ActiveBrokerHandle {
    secret_handle: SecretHandleId,
    updated_at_unix_ms: u64,
    expires_at_unix_ms: Option<u64>,
}

/// Lock file placed beside `agent.db` to serialize single-use OAuth refresh-token exchanges
/// across concurrent sessions, subagents, and separate `oms-next` processes.
#[cfg(any(
    test,
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-openai",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
const OAUTH_REFRESH_LOCK_FILENAME: &str = "agent.db.oauth-refresh.lock";

/// Process-wide per-`data_dir` mutexes serializing OAuth refresh exchanges across sessions and
/// subagents in the same process before acquiring the cross-process OS file lock (`CS-21`).
#[cfg(any(
    test,
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-openai",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
static PROCESS_REFRESH_LOCKS: LazyLock<StdMutex<BTreeMap<PathBuf, Arc<AsyncMutex<()>>>>> =
    LazyLock::new(|| StdMutex::new(BTreeMap::new()));

/// Guard holding both the cross-process OS file lock (`_file`, unlocked first on drop) and the
/// in-process async mutex (`_process_guard`) for one `data_dir`.
#[cfg(any(
    test,
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-openai",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
struct RefreshLockGuard {
    _file: File,
    _process_guard: OwnedMutexGuard<()>,
}

#[cfg(any(
    test,
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-openai",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
async fn acquire_cross_process_refresh_lock(
    data_dir: &Path,
) -> Result<RefreshLockGuard, AuthError> {
    let lock_dir = oms_platform_user::canonicalize(data_dir)
        .or_else(|_| std::path::absolute(data_dir))
        .unwrap_or_else(|_| data_dir.to_path_buf());
    let process_mutex = {
        let mut map = PROCESS_REFRESH_LOCKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Arc::clone(
            map.entry(lock_dir.clone())
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    };
    let process_guard = process_mutex.lock_owned().await;
    let lock_path = lock_dir.join(OAUTH_REFRESH_LOCK_FILENAME);
    let file = tokio::task::spawn_blocking(move || -> std::io::Result<File> {
        let file = oms_platform_user::private::open_or_create_file(&lock_path)?;
        file.lock()?;
        Ok(file)
    })
    .await
    .map_err(|error| AuthError::OAuthHttp {
        status: None,
        message: format!("OAuth refresh lock task failed: {error}"),
    })?
    .map_err(|error| AuthError::OAuthHttp {
        status: None,
        message: format!("failed acquiring OAuth refresh lock file: {error}"),
    })?;
    Ok(RefreshLockGuard {
        _file: file,
        _process_guard: process_guard,
    })
}

/// Serialize OAuth token freshness checks and refreshes across concurrent sessions, subagents,
/// and separate `oms-next` processes via a file lock beside `agent.db`.
///
/// If a proactive refresh fails with a transient error (anything other than
/// [`AuthError::OAuthGrantRevoked`]) while the stored access token is still unexpired, keeps
/// using the current valid token until it actually expires.
#[cfg(any(
    test,
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-openai",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
async fn ensure_fresh_or_still_valid_token(
    data_dir: &Path,
    store: &CredentialStore,
    refresher: &OAuthRefreshCoordinator,
    credential_id: CredentialId,
) -> Result<RefreshOutcome, AuthError> {
    let _lock = acquire_cross_process_refresh_lock(data_dir).await?;
    match refresher.ensure_fresh_token(credential_id).await {
        Ok(outcome) => Ok(outcome),
        Err(error @ AuthError::OAuthGrantRevoked { .. }) => Err(error),
        Err(error) => {
            if let Ok((meta, CredentialSecret::OAuth(ref oauth))) = store.load_secret(credential_id)
            {
                let now_ms = store.clock().now_unix_ms();
                if meta.disabled_reason.is_none() && !oauth.needs_refresh(now_ms, 0) {
                    return Ok(RefreshOutcome {
                        meta,
                        refreshed: false,
                        coalesced: false,
                    });
                }
            }
            Err(error)
        }
    }
}

/// [`HttpCredentialBroker`] wrapper that keeps a provider's logical [`SecretHandleId`] stable
/// across mid-session OAuth refreshes by calling [`OAuthRefreshCoordinator::ensure_fresh_token`]
/// under a cross-process lock beside `agent.db` and re-registering rotated access tokens directly
/// inside [`ScopedHttpCredentialBroker`].
#[cfg(any(
    test,
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-openai",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
pub(crate) struct OAuthRefreshingBroker {
    data_dir: PathBuf,
    inner: Arc<ScopedHttpCredentialBroker>,
    store: Arc<CredentialStore>,
    refresher: Arc<OAuthRefreshCoordinator>,
    credential_id: CredentialId,
    spec: BrokerRegistrationSpec,
    logical_handle: SecretHandleId,
    active: RwLock<ActiveBrokerHandle>,
    re_register_lock: AsyncMutex<()>,
}

#[cfg(any(
    test,
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-openai",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
impl OAuthRefreshingBroker {
    fn new(
        data_dir: PathBuf,
        inner: Arc<ScopedHttpCredentialBroker>,
        store: Arc<CredentialStore>,
        refresher: Arc<OAuthRefreshCoordinator>,
        credential_id: CredentialId,
        spec: BrokerRegistrationSpec,
        initial: ActiveBrokerHandle,
    ) -> Self {
        Self {
            data_dir,
            inner,
            store,
            refresher,
            credential_id,
            spec,
            logical_handle: initial.secret_handle.clone(),
            active: RwLock::new(initial),
            re_register_lock: AsyncMutex::new(()),
        }
    }

    async fn resolve_current_handle(&self) -> Result<SecretHandleId, SdkError> {
        let outcome = ensure_fresh_or_still_valid_token(
            &self.data_dir,
            &self.store,
            &self.refresher,
            self.credential_id,
        )
        .await
        .map_err(|error| {
            SdkError::Internal(format!(
                "failed refreshing OAuth token for credential {}: {error}",
                self.credential_id
            ))
        })?;

        let current = self
            .active
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let needs_reregister = outcome.refreshed
            || outcome.meta.updated_at_unix_ms != current.updated_at_unix_ms
            || outcome.meta.expires_at_unix_ms != current.expires_at_unix_ms;
        if !needs_reregister {
            return Ok(current.secret_handle);
        }

        let _guard = self.re_register_lock.lock().await;
        let latest = self
            .active
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if outcome.meta.updated_at_unix_ms == latest.updated_at_unix_ms
            && outcome.meta.expires_at_unix_ms == latest.expires_at_unix_ms
            && !outcome.refreshed
        {
            return Ok(latest.secret_handle);
        }

        let new_handle = self
            .store
            .register_in_broker(self.credential_id, &self.inner, &self.spec)
            .map_err(|error| {
                SdkError::Internal(format!(
                    "failed registering refreshed OAuth token in HTTP broker: {error}"
                ))
            })?;
        let next_secret_handle = new_handle.secret_handle;
        let mut write = self.active.write().unwrap_or_else(PoisonError::into_inner);
        write.secret_handle = next_secret_handle.clone();
        write.updated_at_unix_ms = outcome.meta.updated_at_unix_ms;
        write.expires_at_unix_ms = outcome.meta.expires_at_unix_ms;
        Ok(next_secret_handle)
    }

    async fn rewrite_request(
        &self,
        mut req: HttpBrokerRequest,
    ) -> Result<HttpBrokerRequest, SdkError> {
        if req.secret_handle.as_ref() == Some(&self.logical_handle) {
            req.secret_handle = Some(self.resolve_current_handle().await?);
        }
        Ok(req)
    }
}

#[cfg(any(
    test,
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-openai",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
#[async_trait]
impl HttpCredentialBroker for OAuthRefreshingBroker {
    async fn execute_http(&self, req: HttpBrokerRequest) -> Result<HttpBrokerResponse, SdkError> {
        let req = self.rewrite_request(req).await?;
        self.inner.execute_http(req).await
    }

    async fn execute_http_pinned(
        &self,
        req: HttpBrokerRequest,
        pinned_addrs: &[std::net::SocketAddr],
    ) -> Result<HttpBrokerResponse, SdkError> {
        let req = self.rewrite_request(req).await?;
        self.inner.execute_http_pinned(req, pinned_addrs).await
    }

    async fn execute_http_stream(
        &self,
        req: HttpBrokerRequest,
    ) -> Result<HttpBrokerStreamResponse, SdkError> {
        let req = self.rewrite_request(req).await?;
        self.inner.execute_http_stream(req).await
    }
}

/// Select the highest-ranked active account for `request.kind` from `agent.db` via
/// [`AccountPoolManager`], proactively refresh expiring OAuth tokens before registration, and
/// register the secret directly inside `broker` with strict origin, path, method, and
/// `RedirectPolicy::DenyAll` bounds, returning ONLY opaque handles (`R19`).
#[cfg(any(
    test,
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-openai",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
pub(crate) async fn select_and_register_provider_credential(
    request: BrokeredAuthRequest<'_>,
    broker: Arc<ScopedHttpCredentialBroker>,
) -> OmsResult<Option<RegisteredProviderCredential>> {
    let Some(provider_id) = provider_id_for_kind(request.kind) else {
        return Ok(None);
    };
    let parsed = Url::parse(request.endpoint_url)
        .map_err(|error| format!("invalid endpoint URL for brokered credential: {error}"))?;
    let origin = canonical_origin(&parsed)
        .map_err(|error| format!("invalid endpoint origin for brokered credential: {error}"))?;

    let mut spec = BrokerRegistrationSpec::bearer(request.provider_module_id, vec![origin])
        .with_allowed_path_prefixes(request.allowed_paths)
        .with_allowed_methods(vec!["POST".to_owned()])
        .with_max_redirect_policy(RedirectPolicy::DenyAll)
        .with_credential_header(
            request.credential_header.to_owned(),
            request.credential_prefix.map(str::to_owned),
        );
    if let Some(oauth_header) = request.oauth_credential_header {
        spec = spec.with_oauth_header(oauth_header, request.oauth_credential_prefix);
    }

    select_and_register_for_provider_id_with_transport(
        request.data_dir,
        request.workspace,
        &provider_id,
        request.session_id,
        request.model_id,
        spec,
        broker,
        None,
    )
    .await
}

/// Select and register the highest-ranked credential for an explicit [`ProviderId`] (such as
/// `openai-codex`), running proactive OAuth refresh before registration and wrapping OAuth
/// credentials in [`OAuthRefreshingBroker`] for mid-session refresh.
#[cfg(feature = "provider-openai")]
pub(crate) async fn select_and_register_for_provider_id(
    data_dir: &Path,
    workspace: Option<&Path>,
    provider_id: &ProviderId,
    session_id: SessionId,
    model_id: &str,
    spec: BrokerRegistrationSpec,
    broker: Arc<ScopedHttpCredentialBroker>,
) -> OmsResult<Option<RegisteredProviderCredential>> {
    select_and_register_for_provider_id_with_transport(
        data_dir,
        workspace,
        provider_id,
        session_id,
        model_id,
        spec,
        broker,
        None,
    )
    .await
}

#[cfg(any(
    test,
    feature = "provider-anthropic",
    feature = "provider-google",
    feature = "provider-openai",
    feature = "provider-openrouter",
    feature = "provider-xai",
))]
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper accepts optional mock OAuth transport for offline refresh tests"
)]
pub(crate) async fn select_and_register_for_provider_id_with_transport(
    data_dir: &Path,
    workspace: Option<&Path>,
    provider_id: &ProviderId,
    session_id: SessionId,
    model_id: &str,
    spec: BrokerRegistrationSpec,
    broker: Arc<ScopedHttpCredentialBroker>,
    oauth_transport: Option<Arc<dyn OAuthHttpTransport>>,
) -> OmsResult<Option<RegisteredProviderCredential>> {
    let Some(store) = open_existing_credential_store(data_dir, workspace)? else {
        return Ok(None);
    };
    let active = store.list_metadata(Some(provider_id)).map_err(|error| {
        format!("failed querying `{provider_id}` credentials in agent.db: {error}")
    })?;
    if active.is_empty() {
        return Ok(None);
    }

    let store = Arc::new(store);
    let pool = AccountPoolManager::new(Arc::clone(&store));
    let options = SelectionOptions::for_session(session_id).with_model_id(model_id);
    let selected = pool
        .select_account(provider_id, &options)
        .map_err(|error| format!("failed selecting `{provider_id}` account: {error}"))?;

    if selected.meta.kind == CredentialKind::OAuth {
        let refresher = match oauth_transport {
            Some(transport) => {
                build_oauth_refresh_coordinator_with_transport(Arc::clone(&store), transport)
            }
            None => build_oauth_refresh_coordinator(Arc::clone(&store))?,
        };
        let refresh_result =
            ensure_fresh_or_still_valid_token(data_dir, &store, &refresher, selected.meta.id)
                .await
                .map_err(|error| {
                    format!("failed refreshing `{provider_id}` OAuth token: {error}")
                })?;
        let meta = refresh_result.meta;
        let handle = store
            .register_in_broker(meta.id, &broker, &spec)
            .map_err(|error| format!("failed registering `{provider_id}` OAuth handle: {error}"))?;
        let refreshing_broker = OAuthRefreshingBroker::new(
            data_dir.to_path_buf(),
            broker,
            store,
            refresher,
            meta.id,
            spec,
            ActiveBrokerHandle {
                secret_handle: handle.secret_handle.clone(),
                updated_at_unix_ms: meta.updated_at_unix_ms,
                expires_at_unix_ms: meta.expires_at_unix_ms,
            },
        );
        return Ok(Some(RegisteredProviderCredential {
            meta,
            handle,
            broker: Arc::new(refreshing_broker),
        }));
    }

    let handle = store
        .register_in_broker(selected.meta.id, &broker, &spec)
        .map_err(|error| {
            format!("failed registering `{provider_id}` credential handle: {error}")
        })?;
    Ok(Some(RegisteredProviderCredential {
        meta: selected.meta,
        handle,
        broker: broker as Arc<dyn HttpCredentialBroker>,
    }))
}
