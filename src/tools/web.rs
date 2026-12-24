//! Assembly of SSRF-safe `fetch` and brokered multi-provider `web_search` tools (`oms-tool-web`).
//!
//! # Security Invariants (`R19`)
//! - `#![forbid(unsafe_code)]`
//! - Every search API key from the environment is registered directly into
//!   [`ScopedHttpCredentialBroker`] under an opaque [`SecretHandleId`] scoped strictly to that
//!   provider's canonical origin with [`RedirectPolicy::DenyAll`] AND registered into the
//!   session's [`StreamingLiteralRedactor`] so keys never leak in transcripts, errors, or logs.
//! - Keyless `DuckDuckGoSearchAdapter` is always included as the lowest-priority fallback so
//!   `web_search` remains usable without paid API keys.

use std::sync::Arc;

use oms_contracts::{RedirectPolicy, SecretHandleId};
use oms_sdk::Tool;
use oms_security_runtime::{
    BrokerSecretEntry, LiveEpochFence, MIN_REDACTED_KEY_BYTES, ProtectedSecret,
    ScopedHttpCredentialBroker, StreamingLiteralRedactor, canonical_origin,
};
use oms_tool_web::{
    BRAVE_DEFAULT_ENDPOINT, BraveSearchAdapter, DuckDuckGoFlavor, DuckDuckGoSearchAdapter,
    EXA_DEFAULT_ENDPOINT, ExaSearchAdapter, FIRECRAWL_DEFAULT_ENDPOINT, FetchConfig, FetchTool,
    FirecrawlSearchAdapter, JINA_DEFAULT_BASE_URL, JinaSearchAdapter, KAGI_DEFAULT_ENDPOINT,
    KagiSearchAdapter, PARALLEL_DEFAULT_ENDPOINT, PERPLEXITY_DEFAULT_ENDPOINT,
    ParallelSearchAdapter, PerplexitySearchAdapter, SafeHttpClient, SearchProviderAdapter,
    SearchProviderChain, SearchTransport, SearxngSearchAdapter, SsrfGuard, SsrfPolicy,
    TAVILY_DEFAULT_ENDPOINT, TavilySearchAdapter, WebSearchTool, WebSearchToolConfig,
};
use url::Url;

use crate::config::OmsResult;

const KAGI_ALLOWED_METHODS: &[&str] = &["POST"];

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|val| val.trim().to_owned())
        .filter(|val| !val.is_empty())
}

fn register_search_secret(
    broker: &ScopedHttpCredentialBroker,
    redactor: &StreamingLiteralRedactor,
    handle_name: &str,
    secret_value: String,
    endpoint_url: &str,
    methods: &[&str],
) -> OmsResult<SecretHandleId> {
    if secret_value.len() >= MIN_REDACTED_KEY_BYTES {
        redactor
            .protect(ProtectedSecret::new(
                handle_name,
                secret_value.as_bytes().to_vec(),
                b"[REDACTED]".to_vec(),
            ))
            .map_err(|error| {
                format!("failed registering web_search secret in redactor: {error}")
            })?;
    }

    let handle = SecretHandleId::new(handle_name)
        .map_err(|error| format!("invalid web_search secret handle `{handle_name}`: {error}"))?;
    let parsed = Url::parse(endpoint_url)
        .map_err(|error| format!("invalid web_search endpoint URL: {error}"))?;
    let origin = canonical_origin(&parsed)
        .map_err(|error| format!("invalid web_search endpoint origin: {error}"))?;

    let entry = BrokerSecretEntry::new(handle.clone(), secret_value, vec![origin], Vec::new())
        .map_err(|error| format!("failed building broker entry for `{handle_name}`: {error}"))?
        .with_allowed_methods(methods.iter().copied())
        .with_max_redirect_policy(RedirectPolicy::DenyAll);

    broker
        .register_secret(entry)
        .map_err(|error| format!("failed registering `{handle_name}` in HTTP broker: {error}"))?;
    Ok(handle)
}

/// Build the SSRF-safe [`FetchTool`] and brokered [`WebSearchTool`] for a session.
pub(super) fn build_web_tools(
    epochs: LiveEpochFence,
    redactor: &StreamingLiteralRedactor,
) -> OmsResult<(Arc<dyn Tool>, Arc<dyn Tool>)> {
    let fetch_tool = FetchTool::new(FetchConfig::default())
        .map_err(|error| format!("failed constructing SSRF-safe fetch tool: {error}"))?;

    let broker = Arc::new(
        ScopedHttpCredentialBroker::new(epochs)
            .map_err(|error| format!("failed constructing web_search HTTP broker: {error}"))?
            .with_redactor(redactor.clone()),
    );

    let mut adapters: Vec<Arc<dyn SearchProviderAdapter>> = Vec::new();

    if let Some(key) = non_empty_env("BRAVE_API_KEY") {
        let handle = register_search_secret(
            &broker,
            redactor,
            "web-search-brave",
            key,
            BRAVE_DEFAULT_ENDPOINT,
            &["GET"],
        )?;
        adapters.push(Arc::new(BraveSearchAdapter::new(handle)));
    }
    if let Some(key) = non_empty_env("TAVILY_API_KEY") {
        let handle = register_search_secret(
            &broker,
            redactor,
            "web-search-tavily",
            key,
            TAVILY_DEFAULT_ENDPOINT,
            &["POST"],
        )?;
        adapters.push(Arc::new(TavilySearchAdapter::new(handle)));
    }
    if let Some(key) = non_empty_env("EXA_API_KEY") {
        let handle = register_search_secret(
            &broker,
            redactor,
            "web-search-exa",
            key,
            EXA_DEFAULT_ENDPOINT,
            &["POST"],
        )?;
        adapters.push(Arc::new(ExaSearchAdapter::new(handle)));
    }
    if let Some(key) = non_empty_env("PERPLEXITY_API_KEY") {
        let handle = register_search_secret(
            &broker,
            redactor,
            "web-search-perplexity",
            key,
            PERPLEXITY_DEFAULT_ENDPOINT,
            &["POST"],
        )?;
        adapters.push(Arc::new(PerplexitySearchAdapter::new(handle)));
    }
    if let Some(key) = non_empty_env("KAGI_API_KEY") {
        let handle = register_search_secret(
            &broker,
            redactor,
            "web-search-kagi",
            key,
            KAGI_DEFAULT_ENDPOINT,
            KAGI_ALLOWED_METHODS,
        )?;
        adapters.push(Arc::new(KagiSearchAdapter::new(handle)));
    }
    if let Some(key) = non_empty_env("FIRECRAWL_API_KEY") {
        let handle = register_search_secret(
            &broker,
            redactor,
            "web-search-firecrawl",
            key,
            FIRECRAWL_DEFAULT_ENDPOINT,
            &["POST"],
        )?;
        adapters.push(Arc::new(FirecrawlSearchAdapter::new(Some(handle))));
    }
    if let Some(key) = non_empty_env("PARALLEL_API_KEY") {
        let handle = register_search_secret(
            &broker,
            redactor,
            "web-search-parallel",
            key,
            PARALLEL_DEFAULT_ENDPOINT,
            &["POST"],
        )?;
        adapters.push(Arc::new(ParallelSearchAdapter::new(handle)));
    }
    if let Some(key) = non_empty_env("JINA_API_KEY") {
        let handle = register_search_secret(
            &broker,
            redactor,
            "web-search-jina",
            key,
            JINA_DEFAULT_BASE_URL,
            &["GET"],
        )?;
        adapters.push(Arc::new(JinaSearchAdapter::new(handle)));
    }
    if let Some(searxng_url) = non_empty_env("SEARXNG_URL") {
        let handle = match non_empty_env("SEARXNG_API_KEY") {
            Some(key) => Some(register_search_secret(
                &broker,
                redactor,
                "web-search-searxng",
                key,
                &searxng_url,
                &["GET"],
            )?),
            None => None,
        };
        if let Ok(adapter) = SearxngSearchAdapter::new(&searxng_url, handle) {
            adapters.push(Arc::new(adapter));
        }
    }

    // Keyless DuckDuckGo fallback ensures `web_search` works cleanly without paid API keys.
    adapters.push(Arc::new(DuckDuckGoSearchAdapter::new(
        DuckDuckGoFlavor::Html,
    )));

    let safe_http = Arc::new(
        SafeHttpClient::new(SsrfGuard::new(SsrfPolicy::strict()))
            .map_err(|error| format!("failed constructing SSRF-safe search client: {error}"))?,
    );
    let transport = SearchTransport::with_scoped_broker(broker, safe_http);
    let chain = Arc::new(SearchProviderChain::new(adapters, transport));
    let search_tool = WebSearchTool::new(chain, WebSearchToolConfig::default());

    Ok((Arc::new(fetch_tool), Arc::new(search_tool)))
}

#[cfg(test)]
mod tests {
    use oms_security_runtime::DEFAULT_MAX_PATTERN_BYTES;

    use super::*;

    #[test]
    fn web_tools_build_fetch_and_web_search_with_redacted_search_secret() {
        let redactor =
            StreamingLiteralRedactor::new(Vec::new(), DEFAULT_MAX_PATTERN_BYTES).unwrap();
        let epochs = LiveEpochFence::initial();
        let (fetch, search) = build_web_tools(epochs.clone(), &redactor).unwrap();
        assert_eq!(fetch.descriptor().tool_id, oms_tool_web::FETCH_TOOL_ID);
        assert_eq!(
            search.descriptor().tool_id,
            oms_tool_web::WEB_SEARCH_TOOL_ID
        );

        let broker = ScopedHttpCredentialBroker::new(epochs)
            .unwrap()
            .with_redactor(redactor.clone());
        let raw_key = "BSA-super-secret-search-key-123456";
        let handle = register_search_secret(
            &broker,
            &redactor,
            "web-search-test",
            raw_key.to_owned(),
            BRAVE_DEFAULT_ENDPOINT,
            &["GET"],
        )
        .unwrap();
        assert_eq!(handle.as_str(), "web-search-test");
        assert_eq!(
            redactor.redact_bytes(format!("leaked {raw_key} here").as_bytes()),
            b"leaked [REDACTED] here"
        );
    }

    #[tokio::test]
    async fn kagi_search_adapter_uses_post_and_is_authorized_by_kagi_broker_methods() {
        use oms_tool_web::{ParsedSearchQuery, SearchContext, SearchFencingEpochs, SearchQuery};
        use tokio::{
            io::{AsyncReadExt as _, AsyncWriteExt as _},
            net::TcpListener,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let endpoint = format!("http://{addr}/api/v1/search");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0_u8; 1024];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 8192 {
                let read = socket.read(&mut chunk).await.unwrap();
                if read == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..read]);
            }
            let body = r#"{"data":{"search":[{"url":"https://example.com","title":"Example","snippet":"Result"}]}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&buf).into_owned()
        });

        let epochs = LiveEpochFence::initial();
        let redactor =
            StreamingLiteralRedactor::new(Vec::new(), DEFAULT_MAX_PATTERN_BYTES).unwrap();
        let broker = Arc::new(
            ScopedHttpCredentialBroker::new(epochs.clone())
                .unwrap()
                .with_redactor(redactor.clone()),
        );
        let raw_key = "kagi-secret-token-for-post-check-1234";
        let handle = register_search_secret(
            &broker,
            &redactor,
            "web-search-kagi",
            raw_key.to_owned(),
            &endpoint,
            KAGI_ALLOWED_METHODS,
        )
        .unwrap();

        let adapter = KagiSearchAdapter::new(handle)
            .with_endpoint(&endpoint)
            .unwrap();
        let safe_http = Arc::new(
            SafeHttpClient::new(SsrfGuard::new(
                SsrfPolicy::strict().with_loopback_allowed_for_tests(true),
            ))
            .unwrap(),
        );
        let transport = SearchTransport::with_scoped_broker(broker, safe_http);
        let query = SearchQuery::new("rust");
        let parsed = ParsedSearchQuery::from_request(&query);
        let current = epochs.current();
        let ctx = SearchContext {
            transport: &transport,
            epochs: SearchFencingEpochs {
                lease_epoch: current.lease_epoch,
                policy_epoch: current.policy_epoch,
                capability_epoch: current.capability_epoch,
            },
            now_unix_ms: 1_700_000_000_000,
        };
        let response = adapter.search(&query, &parsed, &ctx).await.unwrap();
        assert_eq!(response.results.len(), 1);

        let captured = server.await.unwrap();
        assert!(captured.starts_with("POST /api/v1/search"), "{captured}");
        assert!(
            captured
                .to_ascii_lowercase()
                .contains(&format!("authorization: bearer {raw_key}")),
            "{captured}"
        );
        assert_eq!(
            redactor.redact_bytes(format!("err {raw_key}").as_bytes()),
            b"err [REDACTED]"
        );
    }
}
