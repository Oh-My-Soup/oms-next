//! Discovery, confined transport connection, and bridged Slot 3 tool registration for MCP
//! servers (`oms-tool-mcp-bridge`).
//!
//! # Security Invariants (`R13`, `R19`, `CS-34`, `CS-54`)
//! - Project-scoped MCP configs (`.mcp.json`, `mcp.json`, `.oms/mcp.json`) are skipped unless
//!   `cfg.mcp.enable_project_config` is explicitly enabled.
//! - Every connected server runs under an attenuated [`McpServerPrincipal`] derived via
//!   `oms_kernel::delegate_capabilities` (zero authority amplification).
//! - Stdio MCP servers run under fail-closed [`ConfinementPolicy`] (`allow_network = false`,
//!   `allow_subprocess = false`, zero ambient host env); HTTP/SSE MCP servers route exclusively
//!   through [`ScopedHttpCredentialBroker`] with `RedirectPolicy::DenyAll`.
//! - The value of every `${VAR}` in a server config is redacted, wherever it stands in the config.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use oms_confinement::ConfinementPolicy;
use oms_contracts::{AuthorizationDomain, RedirectPolicy, SecretHandleId, SessionId};
use oms_kernel::{CapFlags, CapabilitySet, ResourceScope};
use oms_sdk::{HttpCredentialBroker, Tool};
use oms_security_runtime::{
    BrokerSecretEntry, LiveEpochFence, MIN_REDACTED_KEY_BYTES, ProtectedSecret,
    ScopedHttpCredentialBroker, StreamingLiteralRedactor, canonical_origin,
};
use oms_tool_mcp_bridge::{
    HttpBrokerEpochs, LegacySseMcpClient, MCP_PROTOCOL_VERSION, MODULE_ID, McpAuthorizedRoot,
    McpBridgedCatalog, McpClientConfig, McpDiscoveryOptions, McpServerConfig, McpServerPrincipal,
    McpTransportClient, McpTransportConfig, StdioMcpClient, StreamableHttpMcpClient,
    discover_mcp_configs_with_options, expand_env_references,
};
use url::Url;

use crate::{
    config::{OmsNextConfig, OmsResult, path_inside_workspace},
    runtime_stack::scrub_with_redactor,
};

/// Connected MCP tools and revocable principals assembled for one session.
pub(super) struct ConnectedMcpServers {
    pub(super) tools: Vec<Arc<dyn Tool>>,
    pub(super) principals: Vec<Arc<McpServerPrincipal>>,
    pub(super) notices: Vec<String>,
}

/// Resolve a bare executable name against `PATH`, or validate an explicit path without spawning
/// a shell.
fn resolve_stdio_executable(command: &str) -> OmsResult<PathBuf> {
    let candidate = Path::new(command);
    if candidate.is_absolute()
        || command.contains(std::path::MAIN_SEPARATOR)
        || command.contains('/')
    {
        if candidate.is_file() {
            return Ok(candidate.to_path_buf());
        }
        return Err(format!("MCP stdio executable `{command}` does not exist"));
    }

    let Some(path_env) = std::env::var_os("PATH") else {
        return Err(format!(
            "cannot resolve MCP stdio executable `{command}`: PATH is not set"
        ));
    };
    for dir in std::env::split_paths(&path_env) {
        let joined = dir.join(command);
        if joined.is_file() {
            return Ok(joined);
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{command}.exe"));
            if exe.is_file() {
                return Ok(exe);
            }
        }
    }
    Err(format!(
        "MCP stdio executable `{command}` was not found on PATH"
    ))
}

fn sanitize_handle_segment(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push('-');
        }
        if out.len() >= 32 {
            break;
        }
    }
    if out.is_empty() {
        "server".to_owned()
    } else {
        out
    }
}

/// Register a single brokered credential header from an MCP HTTP/SSE server's configured
/// headers directly in `broker` scoped strictly to `url`'s origin with `RedirectPolicy::DenyAll`.
///
/// Fails closed if more than one header is configured so security-relevant headers (such as
/// `X-MCP-Readonly`) are never dropped silently. The errors do not quote `url`, which can hold a
/// secret.
fn register_http_server_headers(
    server_name: &str,
    url: &str,
    headers: &BTreeMap<String, String>,
    broker: &ScopedHttpCredentialBroker,
) -> OmsResult<(Option<SecretHandleId>, Option<String>, Option<String>)> {
    if headers.len() > 1 {
        let names: Vec<&str> = headers.keys().map(String::as_str).collect();
        return Err(format!(
            "HTTP/SSE MCP server `{server_name}` configures {} headers ({}), but the MCP HTTP bridge currently supports at most one brokered header; skipping server rather than dropping headers",
            names.len(),
            names.join(", ")
        ));
    }
    let Some((header_name, header_value)) = headers.iter().next() else {
        return Ok((None, None, None));
    };

    let parsed = Url::parse(url)
        .map_err(|error| format!("invalid URL of MCP server `{server_name}`: {error}"))?;
    let origin = canonical_origin(&parsed)
        .map_err(|error| format!("invalid origin of MCP server `{server_name}`: {error}"))?;

    let (prefix, secret_value) = if header_name.eq_ignore_ascii_case("authorization") {
        if let Some(token) = header_value
            .strip_prefix("Bearer ")
            .or_else(|| header_value.strip_prefix("bearer "))
        {
            (Some("Bearer ".to_owned()), token.to_owned())
        } else {
            (None, header_value.clone())
        }
    } else {
        (None, header_value.clone())
    };

    let handle = SecretHandleId::new(format!("mcp-{}", sanitize_handle_segment(server_name)))
        .map_err(|error| format!("invalid MCP secret handle for `{server_name}`: {error}"))?;
    let entry = BrokerSecretEntry::new(handle.clone(), secret_value, vec![origin], Vec::new())
        .map_err(|error| format!("failed building MCP broker entry for `{server_name}`: {error}"))?
        .with_allowed_methods(["GET", "POST", "DELETE"])
        .with_max_redirect_policy(RedirectPolicy::DenyAll);
    broker
        .register_secret(entry)
        .map_err(|error| format!("failed registering MCP secret for `{server_name}`: {error}"))?;

    Ok((Some(handle), Some(header_name.to_ascii_lowercase()), prefix))
}

/// Keep the environment variables that the config of `server` refers to, and the `env` values that
/// contain one, out of everything that a session stores, shows or sends (`CS-55`).
fn protect_env_refs(
    server: &McpServerConfig,
    lookup: impl Fn(&str) -> Option<String>,
    redactor: &StreamingLiteralRedactor,
) -> OmsResult<()> {
    let mut values: Vec<String> = server
        .referenced_env_vars()
        .iter()
        .filter_map(|name| lookup(name))
        .collect();
    if let McpTransportConfig::Stdio { env, .. } = &server.transport {
        let expanded = env
            .values()
            .filter(|value| value.contains("${"))
            .filter_map(|value| expand_env_references(value, &lookup).ok());
        values.extend(expanded);
    }

    let secrets = values
        .into_iter()
        .filter(|value| value.len() >= MIN_REDACTED_KEY_BYTES && !is_existing_path(value))
        .map(|value| {
            ProtectedSecret::new(
                format!("mcp-env-{}", sanitize_handle_segment(&server.name)),
                value,
                b"[REDACTED]".as_slice(),
            )
        });
    redactor
        .protect_all(secrets)
        .map_err(|error| format!("environment variables cannot be kept secret: {error}"))
}

/// Whether `value` is a place such as `$HOME`. That is no secret, and redacting it would garble
/// every path below it in the session.
fn is_existing_path(value: &str) -> bool {
    let path = Path::new(value);
    path.is_absolute() && path.exists()
}

fn build_client_config(
    server: &McpServerConfig,
    workspace: &Path,
    expose_workspace_root: bool,
) -> McpClientConfig {
    let mut client_cfg = McpClientConfig::default();
    if let Some(timeout_ms) = server.timeout_ms.filter(|ms| *ms > 0) {
        client_cfg = client_cfg.with_request_timeout(Duration::from_millis(timeout_ms));
    }
    if expose_workspace_root {
        if let Ok(root) =
            McpAuthorizedRoot::from_workspace_path(workspace, Some("workspace".to_owned()))
        {
            client_cfg = client_cfg.with_authorized_roots(vec![root]);
        }
    }
    client_cfg
}

#[expect(
    clippy::too_many_arguments,
    reason = "single-server connector binds config, workspace, session, domain, parent caps, epochs, and redactor"
)]
async fn connect_single_server(
    server: &McpServerConfig,
    workspace: &Path,
    expose_workspace_root: bool,
    session_id: SessionId,
    auth_domain: &AuthorizationDomain,
    parent_caps: CapabilitySet,
    epochs: &LiveEpochFence,
    redactor: &StreamingLiteralRedactor,
) -> OmsResult<(Arc<McpServerPrincipal>, Vec<Arc<dyn Tool>>)> {
    let lookup = |name: &str| std::env::var(name).ok();
    protect_env_refs(server, lookup, redactor)?;
    let resolved = server
        .resolve_env_refs(lookup)
        .map_err(|error| format!("failed resolving environment references: {error}"))?;

    let mut req_flags = CapFlags::empty();
    let req_resource_scope = match &resolved.transport {
        McpTransportConfig::Stdio { .. } => {
            req_flags.fs_read = expose_workspace_root;
            if expose_workspace_root {
                ResourceScope::Any
            } else {
                ResourceScope::Empty
            }
        }
        McpTransportConfig::StreamableHttp { .. } | McpTransportConfig::LegacySse { .. } => {
            req_flags.network_connect = true;
            ResourceScope::Any
        }
    };
    let requested_caps = CapabilitySet {
        flags: req_flags,
        resource_scope: req_resource_scope,
        secret_scope: ResourceScope::Empty,
    };

    let principal = Arc::new(
        McpServerPrincipal::attenuate(
            &resolved.name,
            session_id,
            auth_domain.clone(),
            parent_caps,
            requested_caps,
        )
        .map_err(|error| format!("authority attenuation denied: {error}"))?,
    );

    let connected = connect_and_load_tools(
        &resolved,
        &principal,
        workspace,
        expose_workspace_root,
        auth_domain,
        epochs,
        redactor,
    )
    .await;
    match connected {
        Ok(tools) => Ok((principal, tools)),
        Err(error) => {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the server is skipped anyway, and `error` says why"
            )]
            let _ = principal.revoke_parent().await;
            Err(error)
        }
    }
}

/// Connect to `server`, whose `${VAR}` references are resolved, on behalf of `principal`.
async fn connect_and_load_tools(
    server: &McpServerConfig,
    principal: &Arc<McpServerPrincipal>,
    workspace: &Path,
    expose_workspace_root: bool,
    auth_domain: &AuthorizationDomain,
    epochs: &LiveEpochFence,
    redactor: &StreamingLiteralRedactor,
) -> OmsResult<Vec<Arc<dyn Tool>>> {
    let client_cfg = build_client_config(server, workspace, expose_workspace_root);

    let client: Arc<dyn McpTransportClient> = match &server.transport {
        McpTransportConfig::Stdio {
            command,
            args,
            env,
            cwd,
        } => {
            let exec_path = resolve_stdio_executable(command)?;
            let mut policy = ConfinementPolicy::new(exec_path, auth_domain.as_str());
            policy.allowed_env = env
                .iter()
                .map(|(key, val)| (key.clone(), val.clone()))
                .collect();
            if expose_workspace_root {
                policy = policy.with_read_only_path(workspace.to_path_buf());
                if let Some(dir) = cwd {
                    let resolved_cwd = if dir.is_absolute() {
                        dir.clone()
                    } else {
                        workspace.join(dir)
                    };
                    if !path_inside_workspace(&resolved_cwd, workspace) {
                        return Err(format!(
                            "MCP server `{}` cwd `{}` escapes the workspace",
                            server.name,
                            dir.display()
                        ));
                    }
                    policy.working_dir = Some(resolved_cwd);
                } else {
                    policy.working_dir = Some(workspace.to_path_buf());
                }
            } else if cwd.is_some() {
                return Err(format!(
                    "MCP server `{}` cwd cannot be exposed while workspace access is disabled",
                    server.name
                ));
            }
            let stdio = StdioMcpClient::spawn_confined(
                Arc::clone(principal),
                policy,
                args.iter(),
                client_cfg,
            )
            .await
            .map_err(|error| format!("stdio connection failed: {error}"))?;
            Arc::new(stdio)
        }
        McpTransportConfig::StreamableHttp { url, headers } => {
            let scoped_broker = ScopedHttpCredentialBroker::new(epochs.clone())
                .map_err(|error| format!("failed creating MCP HTTP broker: {error}"))?
                .with_redactor(redactor.clone())
                .map_err(|error| {
                    format!("failed attaching redactor to MCP HTTP broker: {error}")
                })?;
            let (handle, cred_header, cred_prefix) =
                register_http_server_headers(&server.name, url, headers, &scoped_broker)?;
            let current = epochs.current();
            let broker_epochs = HttpBrokerEpochs {
                lease_epoch: current.lease_epoch,
                policy_epoch: current.policy_epoch,
                capability_epoch: current.capability_epoch,
            };
            let http = StreamableHttpMcpClient::connect(
                Arc::clone(principal),
                url.clone(),
                Arc::new(scoped_broker) as Arc<dyn HttpCredentialBroker>,
                handle,
                cred_header,
                cred_prefix,
                broker_epochs,
                client_cfg,
            )
            .await
            .map_err(|error| format!("Streamable HTTP connection failed: {error}"))?;
            Arc::new(http)
        }
        McpTransportConfig::LegacySse { url, headers } => {
            let scoped_broker = ScopedHttpCredentialBroker::new(epochs.clone())
                .map_err(|error| format!("failed creating MCP SSE broker: {error}"))?
                .with_redactor(redactor.clone())
                .map_err(|error| format!("failed attaching redactor to MCP SSE broker: {error}"))?;
            let (handle, cred_header, cred_prefix) =
                register_http_server_headers(&server.name, url, headers, &scoped_broker)?;
            let current = epochs.current();
            let broker_epochs = HttpBrokerEpochs {
                lease_epoch: current.lease_epoch,
                policy_epoch: current.policy_epoch,
                capability_epoch: current.capability_epoch,
            };
            let sse = LegacySseMcpClient::connect(
                Arc::clone(principal),
                url.clone(),
                Arc::new(scoped_broker) as Arc<dyn HttpCredentialBroker>,
                handle,
                cred_header,
                cred_prefix,
                broker_epochs,
                client_cfg,
            )
            .await
            .map_err(|error| format!("Legacy SSE connection failed: {error}"))?;
            Arc::new(sse)
        }
    };

    let catalog = McpBridgedCatalog::connect(client)
        .await
        .map_err(|error| format!("tools/list failed: {error}"))?;
    let tools = catalog
        .tools()
        .await
        .map_err(|error| format!("failed loading bridged tools: {error}"))?;
    Ok(tools
        .into_iter()
        .map(|tool| tool as Arc<dyn Tool>)
        .collect())
}

/// Discover configured MCP servers, connect each enabled server under an attenuated principal,
/// and return their bridged Slot 3 [`Tool`] adapters plus revocable principals and status notices.
#[expect(
    clippy::too_many_arguments,
    reason = "discovery and connection bind workspace, session, domain, authority, fencing, redactor, and config once"
)]
pub(super) async fn connect_discovered_mcp_servers(
    workspace: &Path,
    expose_workspace_root: bool,
    session_id: SessionId,
    auth_domain: &AuthorizationDomain,
    parent_caps: CapabilitySet,
    epochs: &LiveEpochFence,
    redactor: &StreamingLiteralRedactor,
    cfg: &OmsNextConfig,
) -> ConnectedMcpServers {
    let mut notices = Vec::new();
    let mut opts = McpDiscoveryOptions::new().with_project_config(cfg.mcp.enable_project_config);
    if let Some(allowlist) = &cfg.mcp.only_mcp {
        opts = opts.with_only_mcp(allowlist.iter().cloned());
    }
    let raw_user_cfg_dir = oms_platform_user::config_home().map(|dir| dir.join("oms-next"));
    let user_cfg_dir = match raw_user_cfg_dir {
        Some(dir) if path_inside_workspace(&dir, workspace) => {
            notices.push(format!(
                "Skipped user MCP config directory `{}` because it resides inside the workspace (R13).",
                dir.display()
            ));
            None
        }
        other => other,
    };
    let discovered = discover_mcp_configs_with_options(
        expose_workspace_root.then_some(workspace),
        user_cfg_dir.as_deref(),
        &opts,
    );
    let found = match discovered {
        Ok(found) => found,
        Err(error) => {
            notices.push(format!(
                "MCP bridge `{MODULE_ID}` config discovery skipped: {error}"
            ));
            return ConnectedMcpServers {
                tools: Vec::new(),
                principals: Vec::new(),
                notices,
            };
        }
    };

    if !found.skipped_project_configs.is_empty() {
        notices.push(format!(
            "Skipped {} project MCP config file(s) (`mcp.enable_project_config = false`; R13).",
            found.skipped_project_configs.len()
        ));
    }

    if found.is_empty() {
        notices.push(format!(
            "MCP bridge `{MODULE_ID}` (protocol {MCP_PROTOCOL_VERSION}, 0 server(s) discovered; project_config={}).",
            cfg.mcp.enable_project_config,
        ));
        return ConnectedMcpServers {
            tools: Vec::new(),
            principals: Vec::new(),
            notices,
        };
    }

    let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
    let mut principals = Vec::new();
    let mut connected_count = 0usize;

    for server in found.servers.values() {
        if !server.enabled {
            continue;
        }
        match connect_single_server(
            server,
            workspace,
            expose_workspace_root,
            session_id,
            auth_domain,
            parent_caps,
            epochs,
            redactor,
        )
        .await
        {
            Ok((principal, server_tools)) => {
                connected_count = connected_count.saturating_add(1);
                tools.extend(server_tools);
                principals.push(principal);
            }
            Err(error) => {
                let reason = scrub_with_redactor(redactor, &error);
                notices.push(format!("Skipped MCP server `{}`: {reason}", server.name));
            }
        }
    }

    notices.push(format!(
        "MCP bridge `{MODULE_ID}` (protocol {MCP_PROTOCOL_VERSION}): connected {connected_count}/{} server(s) and registered {} tool(s).",
        found.len(),
        tools.len(),
    ));

    ConnectedMcpServers {
        tools,
        principals,
        notices,
    }
}

#[cfg(test)]
mod tests {
    use oms_security_runtime::DEFAULT_MAX_PATTERN_BYTES;
    use oms_tool_mcp_bridge::{McpConfigScope, parse_mcp_config_str};

    use super::*;

    #[test]
    fn http_server_with_multiple_headers_is_refused_naming_all_headers() {
        let broker = ScopedHttpCredentialBroker::new(LiveEpochFence::initial()).unwrap();
        let headers = BTreeMap::from([
            (
                "Authorization".to_owned(),
                "Bearer ghp_test_token_1234567890".to_owned(),
            ),
            ("X-MCP-Readonly".to_owned(), "true".to_owned()),
        ]);
        let err = register_http_server_headers(
            "github",
            "https://api.githubcopilot.com/mcp/",
            &headers,
            &broker,
        )
        .unwrap_err();
        assert!(
            err.contains("Authorization") && err.contains("X-MCP-Readonly"),
            "error must name every configured header: {err}"
        );
    }

    fn server(json: &str) -> McpServerConfig {
        let parsed =
            parse_mcp_config_str(json, McpConfigScope::User, Path::new("mcp.json")).unwrap();
        parsed.servers.into_values().next().unwrap()
    }

    #[test]
    fn every_referenced_variable_is_redacted_wherever_it_stands() {
        let home = std::env::temp_dir().to_string_lossy().into_owned();
        let lookup = |name: &str| match name {
            "TOKEN" => Some("super-secret-token-987654".to_owned()),
            "PIN" => Some("1234".to_owned()),
            "HOME" => Some(home.clone()),
            _ => None,
        };
        for json in [
            r#"{"mcpServers":{"svc":{"command":"run","env":{"AUTH":"Bearer ${TOKEN}"}}}}"#,
            r#"{"mcpServers":{"svc":{"command":"run","args":["--key=${TOKEN}"]}}}"#,
            r#"{"mcpServers":{"svc":{"url":"https://host.example/mcp?key=${TOKEN}"}}}"#,
            r#"{"mcpServers":{"svc":{"url":"https://host.example","headers":{"X-Key":"a ${TOKEN}"}}}}"#,
        ] {
            let redactor =
                StreamingLiteralRedactor::new(Vec::new(), DEFAULT_MAX_PATTERN_BYTES).unwrap();
            protect_env_refs(&server(json), lookup, &redactor).unwrap();
            assert_eq!(
                redactor.redact_bytes(b"got super-secret-token-987654"),
                b"got [REDACTED]",
                "{json}"
            );
        }

        // A short secret is hidden together with its `env` value. Literal text and folders stay.
        let redactor =
            StreamingLiteralRedactor::new(Vec::new(), DEFAULT_MAX_PATTERN_BYTES).unwrap();
        let json = r#"{"mcpServers":{"svc":{"command":"run","args":["${HOME}"],
            "env":{"DB":"db://me:${PIN}@host","PLAIN":"plain-visible-value","HOME":"${HOME}"}}}}"#;
        protect_env_refs(&server(json), lookup, &redactor).unwrap();
        let text = format!("db://me:1234@host plain-visible-value {home}");
        assert_eq!(
            scrub_with_redactor(&redactor, &text),
            format!("[REDACTED] plain-visible-value {home}")
        );
    }

    #[test]
    fn an_error_about_a_url_does_not_quote_its_secrets() {
        let broker = ScopedHttpCredentialBroker::new(LiveEpochFence::initial()).unwrap();
        let headers = BTreeMap::from([("X-Key".to_owned(), "header-value-123".to_owned())]);
        for url in [
            "https://user:hunter2@host.example/mcp",
            "https://host.example:port/?key=hunter2",
        ] {
            let error = register_http_server_headers("svc", url, &headers, &broker).unwrap_err();
            assert!(
                error.contains("svc") && !error.contains("hunter2"),
                "{error}"
            );
        }
    }
}
