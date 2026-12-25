//! Assembly of SSRF-safe `fetch` and brokered multi-provider `web_search` tools (`oms-tool-web`).
//!
//! # Security Invariants (`R19`)
//! - `#![forbid(unsafe_code)]`
//! - Every search API key from the environment is registered directly into
//!   [`ScopedHttpCredentialBroker`] under an opaque [`SecretHandleId`] scoped strictly to that
//!   provider's canonical origin with [`RedirectPolicy::DenyAll`] AND registered into the
//!   session's [`StreamingLiteralRedactor`] so keys never leak in transcripts, errors, or logs.
//! - When `SEARXNG_URL` is configured, requests to that user-chosen origin run via the scoped
//!   broker with [`RedirectPolicy::DenyAll`] (permitting loopback/LAN self-hosted instances without
//!   weakening [`SsrfPolicy::strict`] for any other provider), invalid `SEARXNG_URL` values surface
//!   an explicit notice, and `DuckDuckGoSearchAdapter` is omitted so searches never silently leak
//!   to third-party services.

use std::{collections::BTreeMap, sync::Arc};

use async_trait::async_trait;
use oms_contracts::{HttpBrokerRequest, RedirectPolicy, SecretHandleId};
use oms_sdk::{HttpCredentialBroker, Tool};
use oms_security_runtime::{
    BrokerSecretEntry, LiveEpochFence, MIN_REDACTED_KEY_BYTES, ProtectedSecret,
    ScopedHttpCredentialBroker, StreamingLiteralRedactor, canonical_origin,
};
use oms_tool_web::{
    BRAVE_DEFAULT_ENDPOINT, BraveSearchAdapter, DuckDuckGoFlavor, DuckDuckGoSearchAdapter,
    EXA_DEFAULT_ENDPOINT, ExaSearchAdapter, FIRECRAWL_DEFAULT_ENDPOINT, FetchConfig, FetchTool,
    FirecrawlSearchAdapter, JINA_DEFAULT_BASE_URL, JinaSearchAdapter, KAGI_DEFAULT_ENDPOINT,
    KagiSearchAdapter, MAX_SEARCH_RESPONSE_BYTES, PARALLEL_DEFAULT_ENDPOINT,
    PERPLEXITY_DEFAULT_ENDPOINT, ParallelSearchAdapter, ParsedSearchQuery, PerplexitySearchAdapter,
    SafeHttpClient, SearchContext, SearchProviderAdapter, SearchProviderChain, SearchProviderId,
    SearchQuery, SearchRecency, SearchResponse, SearchResultItem, SearchTransport, SsrfGuard,
    SsrfPolicy, TAVILY_DEFAULT_ENDPOINT, TavilySearchAdapter, WebSearchTool, WebSearchToolConfig,
    WebToolError,
};
use serde_json::Value;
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

/// Parse and validate a user-supplied `SEARXNG_URL`, rejecting non-HTTP(S) schemes, missing hosts,
/// embedded URL userinfo, and anything behind the path, while allowing loopback/LAN self-hosted
/// origins.
fn parse_searxng_base_url(raw: &str) -> Result<(Url, String), String> {
    let trimmed = raw.trim();
    let parsed = Url::parse(trimmed).map_err(|error| format!("cannot parse URL: {error}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "unsupported scheme `{}` (expected `http://` or `https://`)",
            parsed.scheme()
        ));
    }
    if parsed.host_str().is_none() {
        return Err("URL is missing a host".to_owned());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(
            "embedded URL credentials are not allowed; use `SEARXNG_API_KEY` instead".to_owned(),
        );
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("URL must not have a query (`?`) or a fragment (`#`)".to_owned());
    }
    let origin =
        canonical_origin(&parsed).map_err(|error| format!("invalid canonical origin: {error}"))?;
    Ok((parsed, origin))
}

/// Self-hosted `SearXNG` JSON search adapter routed strictly through [`ScopedHttpCredentialBroker`]
/// with [`RedirectPolicy::DenyAll`] to the user-configured `SEARXNG_URL` origin.
///
/// Using the scoped broker permits loopback/LAN self-hosted `SearXNG` instances without weakening
/// [`SsrfPolicy::strict`] for `fetch` or any third-party search adapter.
#[derive(Debug)]
struct BrokeredSearxngAdapter {
    base_url: Url,
    origin: String,
    broker: Arc<ScopedHttpCredentialBroker>,
    secret_handle: Option<SecretHandleId>,
}

#[async_trait]
impl SearchProviderAdapter for BrokeredSearxngAdapter {
    fn id(&self) -> SearchProviderId {
        SearchProviderId::Searxng
    }

    fn label(&self) -> &'static str {
        "SearXNG"
    }

    fn is_keyless(&self) -> bool {
        self.secret_handle.is_none()
    }

    fn secret_handle(&self) -> Option<&SecretHandleId> {
        self.secret_handle.as_ref()
    }

    fn endpoint_origin(&self) -> String {
        self.origin.clone()
    }

    async fn search(
        &self,
        query: &SearchQuery,
        parsed: &ParsedSearchQuery,
        ctx: &SearchContext<'_>,
    ) -> Result<SearchResponse, WebToolError> {
        let base = self.base_url.as_str().trim_end_matches('/');
        let mut url = Url::parse(&format!("{base}/search")).map_err(|error| {
            WebToolError::InvalidArgument(format!("invalid SearXNG search URL: {error}"))
        })?;

        let safe_query: String = parsed
            .format_with_inline_domains()
            .split_whitespace()
            .filter(|part| !part.starts_with("!!"))
            .collect::<Vec<_>>()
            .join(" ");

        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("q", &safe_query);
            pairs.append_pair("format", "json");
            pairs.append_pair("pageno", "1");
            if let Some(recency) = query.recency {
                let time_range = match recency {
                    SearchRecency::Day => "day",
                    SearchRecency::Week | SearchRecency::Month => "month",
                    SearchRecency::Year => "year",
                };
                pairs.append_pair("time_range", time_range);
            }
        }

        let mut headers = BTreeMap::new();
        headers.insert("accept".to_owned(), "application/json".to_owned());
        let req = HttpBrokerRequest {
            method: "GET".to_owned(),
            url: url.into(),
            headers,
            body: Vec::new(),
            secret_handle: self.secret_handle.clone(),
            credential_header: self
                .secret_handle
                .as_ref()
                .map(|_| "authorization".to_owned()),
            credential_prefix: self.secret_handle.as_ref().map(|_| "Bearer ".to_owned()),
            credential_scope: None,
            redirect_policy: RedirectPolicy::DenyAll,
            timeout_ms: query.timeout_ms,
            lease_epoch: ctx.epochs.lease_epoch,
            policy_epoch: ctx.epochs.policy_epoch,
            capability_epoch: ctx.epochs.capability_epoch,
        };

        let reply = self
            .broker
            .execute_http(req)
            .await
            .map_err(WebToolError::Sdk)?;

        if reply.body.len() > MAX_SEARCH_RESPONSE_BYTES {
            return Err(WebToolError::MalformedResponse(format!(
                "SearXNG response exceeded {MAX_SEARCH_RESPONSE_BYTES} bytes"
            )));
        }

        if !(200..300).contains(&reply.status) {
            let excerpt = self.broker.scrubbed_error_excerpt(&reply, 256);
            return Err(WebToolError::search_provider(
                "searxng",
                Some(reply.status),
                None,
                format!("HTTP {}: {excerpt}", reply.status),
            ));
        }

        let payload: Value = serde_json::from_slice(&reply.body).map_err(|error| {
            WebToolError::MalformedResponse(format!("invalid SearXNG JSON payload: {error}"))
        })?;
        let mut results = Vec::new();
        if let Some(items) = payload.get("results").and_then(Value::as_array) {
            for item in items {
                let Some(link) = item.get("url").and_then(Value::as_str) else {
                    continue;
                };
                let snippet = item
                    .get("content")
                    .or_else(|| item.get("snippet"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(str::to_owned);
                let published_date = item
                    .get("publishedDate")
                    .or_else(|| item.get("published_date"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                results.push(SearchResultItem {
                    title: item
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or(link)
                        .to_owned(),
                    url: link.to_owned(),
                    snippet,
                    published_date,
                });
            }
        }

        let answer = payload
            .get("answers")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|first| {
                first
                    .as_str()
                    .or_else(|| first.get("answer").and_then(Value::as_str))
            })
            .map(str::to_owned);

        let related_questions = payload
            .get("suggestions")
            .and_then(Value::as_array)
            .map_or_default(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            });

        Ok(SearchResponse {
            provider: SearchProviderId::Searxng,
            answer,
            results,
            citations: Vec::new(),
            related_questions,
        })
    }
}

/// Assembled `fetch` and optional `web_search` tools plus any configuration notices.
pub(super) struct BuiltWebTools {
    pub(super) fetch: Arc<dyn Tool>,
    pub(super) search: Option<Arc<dyn Tool>>,
    pub(super) notices: Vec<String>,
}

/// Build the SSRF-safe [`FetchTool`] and brokered [`WebSearchTool`] for a session.
pub(super) fn build_web_tools(
    epochs: LiveEpochFence,
    redactor: &StreamingLiteralRedactor,
) -> OmsResult<BuiltWebTools> {
    let fetch_tool = FetchTool::new(FetchConfig::default())
        .map_err(|error| format!("failed constructing SSRF-safe fetch tool: {error}"))?;

    let broker = Arc::new(
        ScopedHttpCredentialBroker::new(epochs)
            .map_err(|error| format!("failed constructing web_search HTTP broker: {error}"))?
            .with_redactor(redactor.clone())
            .map_err(|error| {
                format!("failed attaching redactor to web_search HTTP broker: {error}")
            })?,
    );

    let mut adapters: Vec<Arc<dyn SearchProviderAdapter>> = Vec::new();
    let mut notices = Vec::new();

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

    let searxng_configured = non_empty_env("SEARXNG_URL");
    if let Some(searxng_url) = &searxng_configured {
        match parse_searxng_base_url(searxng_url) {
            Ok((parsed_url, origin)) => {
                let handle = match non_empty_env("SEARXNG_API_KEY") {
                    Some(key) => Some(register_search_secret(
                        &broker,
                        redactor,
                        "web-search-searxng",
                        key,
                        parsed_url.as_str(),
                        &["GET"],
                    )?),
                    None => None,
                };
                adapters.push(Arc::new(BrokeredSearxngAdapter {
                    base_url: parsed_url,
                    origin,
                    broker: Arc::clone(&broker),
                    secret_handle: handle,
                }));
            }
            Err(reason) => {
                notices.push(format!(
                    "Invalid `SEARXNG_URL`: {reason}. Skipped SearXNG and omitted DuckDuckGo fallback so search queries are not sent to a third-party service."
                ));
            }
        }
    } else {
        // Keyless DuckDuckGo fallback ensures `web_search` works cleanly without paid API keys
        // when the user has not explicitly opted into self-hosted SearXNG.
        adapters.push(Arc::new(DuckDuckGoSearchAdapter::new(
            DuckDuckGoFlavor::Html,
        )));
    }

    let search = if adapters.is_empty() {
        None
    } else {
        let safe_http = Arc::new(
            SafeHttpClient::new(SsrfGuard::new(SsrfPolicy::strict()))
                .map_err(|error| format!("failed constructing SSRF-safe search client: {error}"))?,
        );
        let transport = SearchTransport::with_scoped_broker(broker, safe_http);
        let chain = Arc::new(SearchProviderChain::new(adapters, transport));
        Some(Arc::new(WebSearchTool::new(chain, WebSearchToolConfig::default())) as Arc<dyn Tool>)
    };

    Ok(BuiltWebTools {
        fetch: Arc::new(fetch_tool),
        search,
        notices,
    })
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
        let built = build_web_tools(epochs.clone(), &redactor).unwrap();
        assert_eq!(
            built.fetch.descriptor().tool_id,
            oms_tool_web::FETCH_TOOL_ID
        );
        assert_eq!(
            built.search.unwrap().descriptor().tool_id,
            oms_tool_web::WEB_SEARCH_TOOL_ID
        );

        let broker = ScopedHttpCredentialBroker::new(epochs)
            .unwrap()
            .with_redactor(redactor.clone())
            .unwrap();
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
                .with_redactor(redactor.clone())
                .unwrap(),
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

    #[test]
    fn searxng_url_routes_to_localhost_via_broker_without_duckduckgo_fallback() {
        const PROBE_ENV: &str = "OMS_NEXT_TEST_SEARXNG_LOCALHOST";

        if std::env::var_os(PROBE_ENV).is_some() {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                use oms_contracts::{BranchId, LogicalCallId, SessionId, ToolInvocation, TurnId};
                use oms_sdk::{
                    CancelSignal, DenyAllHostCapProxy, EarlierSettled, ProgressReporter,
                    ToolExecutionContext,
                };

                let redactor =
                    StreamingLiteralRedactor::new(Vec::new(), DEFAULT_MAX_PATTERN_BYTES).unwrap();
                let built = build_web_tools(LiveEpochFence::initial(), &redactor).unwrap();
                assert!(
                    built.notices.is_empty(),
                    "valid SEARXNG_URL should emit no warning notices: {:?}",
                    built.notices
                );
                let search_tool = built
                    .search
                    .expect("valid SEARXNG_URL must enable web_search tool");

                let ctx = ToolExecutionContext {
                    host_caps: Arc::new(DenyAllHostCapProxy::new("web search uses no host fs")),
                    progress: ProgressReporter::noop(LogicalCallId::initial()),
                    cancel: CancelSignal::never(),
                    earlier_settled: EarlierSettled::default(),
                };
                let invocation = ToolInvocation {
                    logical_call_id: LogicalCallId::initial(),
                    tool_id: oms_tool_web::WEB_SEARCH_TOOL_ID.to_owned(),
                    arguments_json: serde_json::json!({ "query": "rust confinement" }),
                    session_id: SessionId::initial(),
                    branch_id: BranchId::initial(),
                    turn_id: TurnId::initial(),
                    binding: None,
                    granted_capabilities: Vec::new(),
                };
                let out = search_tool.execute(invocation, ctx).await.unwrap();
                assert!(!out.is_error, "{out:?}");
            });
            return;
        }

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let searxng_base = format!("http://{addr}");
        let server = std::thread::spawn(move || {
            use std::io::{Read as _, Write as _};

            let (mut socket, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0_u8; 1024];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 8192 {
                let read = socket.read(&mut chunk).unwrap();
                if read == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..read]);
            }
            let body = r#"{"results":[{"url":"https://docs.rs/oms","title":"OMS Docs","content":"Self-hosted result"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(resp.as_bytes()).unwrap();
            String::from_utf8_lossy(&buf).into_owned()
        });

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tools::web::tests::searxng_url_routes_to_localhost_via_broker_without_duckduckgo_fallback",
                "--nocapture",
            ])
            .env(PROBE_ENV, "1")
            .env("SEARXNG_URL", &searxng_base)
            .env_remove("SEARXNG_API_KEY")
            .env_remove("BRAVE_API_KEY")
            .env_remove("TAVILY_API_KEY")
            .env_remove("EXA_API_KEY")
            .env_remove("PERPLEXITY_API_KEY")
            .env_remove("KAGI_API_KEY")
            .env_remove("FIRECRAWL_API_KEY")
            .env_remove("PARALLEL_API_KEY")
            .env_remove("JINA_API_KEY")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "stdout: {stdout}\nstderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let captured = server.join().unwrap();
        assert!(
            captured.starts_with("GET /search?q=rust+confinement&format=json"),
            "{captured}"
        );
    }

    #[test]
    fn searxng_url_must_end_with_its_path() {
        for url in [
            "https://search.example/?key=1",
            "https://search.example/x#top",
        ] {
            assert!(parse_searxng_base_url(url).is_err(), "{url}");
        }
        assert!(parse_searxng_base_url("https://search.example/searxng/").is_ok());
    }

    #[test]
    fn invalid_searxng_url_emits_notice_and_omits_duckduckgo_fallback() {
        const PROBE_ENV: &str = "OMS_NEXT_TEST_SEARXNG_INVALID";

        if std::env::var_os(PROBE_ENV).is_some() {
            let redactor =
                StreamingLiteralRedactor::new(Vec::new(), DEFAULT_MAX_PATTERN_BYTES).unwrap();
            let built = build_web_tools(LiveEpochFence::initial(), &redactor).unwrap();
            assert!(
                built.search.is_none(),
                "invalid SEARXNG_URL must not fall back to DuckDuckGo"
            );
            assert!(
                built
                    .notices
                    .iter()
                    .any(|notice| notice.contains("Invalid `SEARXNG_URL`")),
                "expected explicit invalid SEARXNG_URL notice: {:?}",
                built.notices
            );
            return;
        }

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tools::web::tests::invalid_searxng_url_emits_notice_and_omits_duckduckgo_fallback",
                "--nocapture",
            ])
            .env(PROBE_ENV, "1")
            .env("SEARXNG_URL", "not-a-valid-url")
            .env_remove("BRAVE_API_KEY")
            .env_remove("TAVILY_API_KEY")
            .env_remove("EXA_API_KEY")
            .env_remove("PERPLEXITY_API_KEY")
            .env_remove("KAGI_API_KEY")
            .env_remove("FIRECRAWL_API_KEY")
            .env_remove("PARALLEL_API_KEY")
            .env_remove("JINA_API_KEY")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "stdout: {stdout}\nstderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
