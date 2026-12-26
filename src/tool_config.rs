//! Settings of the built-in tools that start programs or reach other machines.

#[cfg(feature = "tool-browser")]
mod browser_eval;
#[cfg(any(feature = "frontend-tui", feature = "tool-dap", feature = "tool-lsp"))]
mod program_lookup;

#[cfg(any(feature = "tool-dap", feature = "tool-lsp", feature = "tool-ssh"))]
use std::env;
#[cfg(any(
    feature = "tool-browser",
    feature = "tool-dap",
    feature = "tool-lsp",
    feature = "tool-shell",
    feature = "tool-ssh"
))]
use std::path::Path;
#[cfg(feature = "tool-browser")]
use std::{collections::BTreeSet, sync::Arc};

#[cfg(feature = "tool-browser")]
use async_trait::async_trait;
#[cfg(feature = "tool-browser")]
use oms_contracts::{
    CapabilitySpec, ConflictFootprint, NetworkProtocol, RedirectPolicy, ToolDescriptor,
    ToolInvocation, ToolOutput,
};
#[cfg(feature = "tool-browser")]
use oms_sdk::{SdkError, Tool, ToolExecutionContext};
use serde::{Deserialize, Serialize};
#[cfg(feature = "tool-browser")]
use serde_json::Value;

#[cfg(feature = "tool-browser")]
pub(crate) use self::browser_eval::GuardedBrowserEvaluateTool;
#[cfg(any(feature = "frontend-tui", feature = "tool-dap", feature = "tool-lsp"))]
pub(crate) use self::program_lookup::find_configured_program;
#[cfg(any(
    feature = "tool-browser",
    feature = "tool-dap",
    feature = "tool-lsp",
    feature = "tool-shell",
    feature = "tool-ssh"
))]
use crate::config::OmsNextConfig;

/// A language server for the `lsp` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LanguageServerConfig {
    /// Program name, looked up in `PATH`, or a path that is absolute or starts with `~/`.
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// LSP language IDs or file extensions. Empty for all that no other server names.
    #[serde(default)]
    pub languages: Vec<String>,
    /// Whether the server runs in the sandbox.
    #[serde(default = "confined_by_default")]
    pub confined: bool,
}

/// A debug adapter for the `debug` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DebugAdapterConfig {
    /// Name that a call uses to choose the adapter.
    pub name: String,
    /// Program name, looked up in `PATH`, or a path that is absolute or starts with `~/`.
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// Languages or file extensions of the programs it debugs. Empty for all that no other adapter
    /// names.
    #[serde(default)]
    pub languages: Vec<String>,
    /// Whether the adapter and the debugged program run in the sandbox.
    #[serde(default = "confined_by_default")]
    pub confined: bool,
}

const fn confined_by_default() -> bool {
    true
}

/// Variables that an unconfined program gets, because toolchains need them. No others, since they
/// can hold credentials.
#[cfg(any(feature = "tool-dap", feature = "tool-lsp"))]
const TOOLCHAIN_ENV: &[&str] = &[
    "HOME",
    "PATH",
    "USER",
    "LANG",
    "LC_ALL",
    "TMPDIR",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "GOPATH",
    "GOROOT",
    "JAVA_HOME",
    "NVM_DIR",
    "VIRTUAL_ENV",
];

#[cfg(any(feature = "tool-dap", feature = "tool-lsp"))]
fn process_env(confined: bool) -> Option<Vec<(String, String)>> {
    (!confined).then(|| {
        TOOLCHAIN_ENV
            .iter()
            .filter_map(|name| Some(((*name).to_owned(), env::var(name).ok()?)))
            .chain(oms_confinement::system_variables())
            .collect()
    })
}

/// Why an unconfined program is left out if nobody is asked before a call runs. The model could
/// make it run any file of the workspace with all rights of the user.
#[cfg(any(feature = "tool-dap", feature = "tool-lsp"))]
const UNCONFINED_WITHOUT_APPROVAL: &str = "it has `confined = false`, and with `--auto-approve` or `--yolo` nobody would be asked before it runs code with all your rights";

/// Settings of the `lsp` tool. A server that cannot be found is left out, with a notice.
///
/// With `automatic_approval`, unconfined servers are left out too.
#[cfg(feature = "tool-lsp")]
pub(crate) fn lsp_config(
    cfg: &OmsNextConfig,
    workspace: &Path,
    automatic_approval: bool,
    notices: &mut Vec<String>,
) -> oms_tool_lsp::LspToolConfig {
    let mut config = oms_tool_lsp::LspToolConfig::new(workspace);
    for server in &cfg.language_servers {
        if automatic_approval && !server.confined {
            notices.push(format!(
                "Skipped the language server `{}`: {UNCONFINED_WITHOUT_APPROVAL}.",
                server.command
            ));
            continue;
        }
        match find_configured_program(&server.command) {
            Ok(program) => {
                config = config.with_language_server(oms_tool_lsp::LanguageServer {
                    program,
                    args: server.args.clone(),
                    languages: server.languages.clone(),
                    execution_mode: if server.confined {
                        oms_tool_lsp::LspExecutionMode::OsConfined
                    } else {
                        oms_tool_lsp::LspExecutionMode::CleanEnvProcess
                    },
                    env: process_env(server.confined),
                });
            }
            Err(reason) => notices.push(format!("Skipped a language server: {reason}.")),
        }
    }
    config
}

/// Settings of the `debug` tool. An adapter that cannot be found is left out, with a notice.
///
/// With `automatic_approval`, unconfined adapters are left out too.
#[cfg(feature = "tool-dap")]
pub(crate) fn dap_config(
    cfg: &OmsNextConfig,
    workspace: &Path,
    automatic_approval: bool,
    notices: &mut Vec<String>,
) -> oms_tool_dap::DapToolConfig {
    let mut config = oms_tool_dap::DapToolConfig::new(workspace);
    for adapter in &cfg.debug_adapters {
        if automatic_approval && !adapter.confined {
            notices.push(format!(
                "Skipped the debug adapter `{}`: {UNCONFINED_WITHOUT_APPROVAL}.",
                adapter.name
            ));
            continue;
        }
        match find_configured_program(&adapter.command) {
            Ok(program) => {
                config = config.with_adapter(oms_tool_dap::DebugAdapter {
                    name: adapter.name.clone(),
                    program,
                    args: adapter.args.clone(),
                    languages: adapter.languages.clone(),
                    execution_mode: if adapter.confined {
                        oms_tool_dap::DapExecutionMode::OsConfined
                    } else {
                        oms_tool_dap::DapExecutionMode::CleanEnvProcess
                    },
                    env: process_env(adapter.confined),
                });
            }
            Err(reason) => notices.push(format!(
                "Skipped the debug adapter `{}`: {reason}.",
                adapter.name
            )),
        }
    }
    config
}

/// Settings of the `shell` tool.
///
/// With `automatic_approval` nobody sees which rights a call asks for, so it gets no more.
#[cfg(feature = "tool-shell")]
pub(crate) fn shell_config(
    cfg: &OmsNextConfig,
    workspace: &Path,
    automatic_approval: bool,
) -> oms_tool_shell::ShellToolConfig {
    use crate::config::ShellSandboxChoice;

    let sandbox = match cfg.shell_sandbox {
        ShellSandboxChoice::Workspace => oms_tool_shell::ShellSandbox::Workspace,
        ShellSandboxChoice::Off => oms_tool_shell::ShellSandbox::Off,
    };
    let config = oms_tool_shell::ShellToolConfig::new(workspace)
        .with_sandbox(sandbox)
        .with_automatic_approval(automatic_approval);
    match &cfg.shell_program {
        Some(program) => config.with_shell_program(program),
        None => config,
    }
}

/// Settings of the `ssh` tool: the OpenSSH client with the `known_hosts` and agent of the user.
///
/// With `automatic_approval` nobody sees the host of a call, so only the listed hosts are left.
#[cfg(feature = "tool-ssh")]
pub(crate) fn ssh_config(
    cfg: &OmsNextConfig,
    workspace: &Path,
    automatic_approval: bool,
    notices: &mut Vec<String>,
) -> oms_tool_ssh::SshToolConfig {
    let mut config = oms_tool_ssh::SshToolConfig::new(workspace);
    match oms_platform_user::home_dir() {
        Some(home) => {
            config = config.with_openssh_client(
                home.join(".ssh").join("known_hosts"),
                env::var("SSH_AUTH_SOCK")
                    .ok()
                    .filter(|sock| !sock.is_empty()),
            );
            match config.clone().with_default_user_ssh_config(&home) {
                Ok(with_cfg) => config = with_cfg,
                Err(error) => notices.push(format!(
                    "Ignored `~/.ssh/config` while configuring `ssh`: {error}"
                )),
            }
        }
        None => notices.push(
            "`ssh` can reach no host: the home directory is not known, so there is no `known_hosts` file."
                .to_owned(),
        ),
    }
    for host in &cfg.ssh_hosts {
        let is_valid = oms_tool_ssh::parse_ssh_destination(host)
            .is_ok_and(|destination| destination.username.is_none());
        if !is_valid {
            notices.push(format!(
                "`ssh_hosts` entry `{host}` is ignored: write `host` or `host:port`."
            ));
        }
    }
    if automatic_approval {
        config = config.with_only_hosts(cfg.ssh_hosts.clone());
    }
    config
}

/// Settings of the `browser` tool.
///
/// Kept module-private (RFC-0002 CS-26) so callers must go through [`browser_tools`] or
/// [`browser_tool`], which wrap the tool in [`GuardedBrowserTool`] and narrow global
/// loopback/private flags back down to the explicitly listed `browser_origins`.
///
/// With `automatic_approval` nobody sees the origin of a call, so only the listed ones are left.
#[cfg(feature = "tool-browser")]
fn browser_config_with_mode(
    cfg: &OmsNextConfig,
    cdp_url: Option<String>,
    workspace: Option<&Path>,
    data_dir: Option<&Path>,
    automatic_approval: bool,
    notices: &mut Vec<String>,
) -> oms_tool_browser::BrowserToolConfig {
    use oms_tool_browser::{BrowserSecurityPolicy, GrantRule, SubresourceRule};

    let mut policy = BrowserSecurityPolicy::new();
    if cfg.browser_public_subresources {
        policy = policy.with_subresource_rule(SubresourceRule::PublicOrigins);
    }
    if automatic_approval {
        policy = policy.with_grant_rule(GrantRule::AllowedOrigins);
    }
    for origin in &cfg.browser_origins {
        // `BrowserSecurityPolicy` requires its global loopback/private flags to admit a local or
        // LAN origin at all; `GuardedBrowserTool` below narrows those flags back down strictly to
        // the explicitly listed origins so unlisted loopback/LAN addresses remain blocked.
        let allowed = policy
            .clone()
            .with_allowed_origin(origin)
            .or_else(|_| {
                policy
                    .clone()
                    .with_allow_loopback(true)
                    .with_allowed_origin(origin)
            })
            .or_else(|_| {
                policy
                    .clone()
                    .with_allow_private_networks(true)
                    .with_allowed_origin(origin)
            });
        match allowed {
            Ok(allowed) => policy = allowed,
            Err(error) => {
                notices.push(format!(
                    "`browser_origins` entry `{origin}` is ignored: {error}"
                ));
            }
        }
    }
    let mut config = match cdp_url {
        Some(url) => oms_tool_browser::BrowserToolConfig::new(url),
        None => oms_tool_browser::BrowserToolConfig::managed(),
    }
    .with_policy(policy);
    if let Some(ws) = workspace {
        config = config.with_workspace_root(ws);
    }
    if let Some(dir) = data_dir {
        config = config
            .with_download_dir(dir.join("browser-downloads"))
            .with_storage_state_dir(dir.join("browser-state"));
    }
    config
}

#[cfg(all(test, feature = "tool-browser"))]
fn browser_config(
    cfg: &OmsNextConfig,
    cdp_url: String,
    automatic_approval: bool,
    notices: &mut Vec<String>,
) -> oms_tool_browser::BrowserToolConfig {
    browser_config_with_mode(cfg, Some(cdp_url), None, None, automatic_approval, notices)
}

/// Construct the `browser` tool with per-origin SSRF guarding for loopback and private networks.
#[cfg(all(test, feature = "tool-browser"))]
pub(crate) fn browser_tool(
    cfg: &OmsNextConfig,
    cdp_url: String,
    automatic_approval: bool,
    notices: &mut Vec<String>,
) -> GuardedBrowserTool {
    let config = browser_config(cfg, cdp_url, automatic_approval, notices);
    GuardedBrowserTool::new(config)
}

/// Construct the SSRF-guarded `browser` and `browser_evaluate` tools sharing a single managed
/// [`oms_tool_browser::BrowserSupervisor`]. When `cdp_url` is `None`, managed auto-launch is
/// enabled automatically without requiring `OMS_BROWSER_CDP_URL`.
#[cfg(feature = "tool-browser")]
pub(crate) fn browser_tools(
    cfg: &OmsNextConfig,
    cdp_url: Option<String>,
    workspace: Option<&Path>,
    data_dir: &Path,
    automatic_approval: bool,
    notices: &mut Vec<String>,
) -> (
    GuardedBrowserTool,
    GuardedBrowserEvaluateTool,
    Arc<tokio::sync::Mutex<oms_tool_browser::BrowserSupervisor>>,
) {
    let config = browser_config_with_mode(
        cfg,
        cdp_url,
        workspace,
        Some(data_dir),
        automatic_approval,
        notices,
    );
    let browser = GuardedBrowserTool::new(config);
    let supervisor = Arc::clone(browser.supervisor());
    let evaluate =
        GuardedBrowserEvaluateTool::new(Arc::clone(&supervisor), browser.allowed_origins.clone());
    (browser, evaluate, supervisor)
}

/// Maximum nesting depth permitted when inspecting `CapabilitySpec::Delegate` trees.
#[cfg(feature = "tool-browser")]
const MAX_CAPABILITY_DELEGATION_DEPTH: usize = 64;

/// Wraps [`oms_tool_browser::BrowserTool`] so listing one loopback or private-network origin in
/// `browser_origins` admits ONLY that exact normalized origin instead of lifting the SSRF guard
/// for every other loopback port or LAN address.
#[cfg(feature = "tool-browser")]
pub(crate) struct GuardedBrowserTool {
    inner: oms_tool_browser::BrowserTool,
    allowed_origins: BTreeSet<oms_tool_browser::NormalizedOrigin>,
}

#[cfg(feature = "tool-browser")]
impl GuardedBrowserTool {
    fn new(config: oms_tool_browser::BrowserToolConfig) -> Self {
        let allowed_origins = config.policy.allowed_origins.clone();
        Self {
            inner: oms_tool_browser::BrowserTool::new(config),
            allowed_origins,
        }
    }

    /// Gives the model the images of screenshots, which `recorder` stores.
    pub(crate) fn with_image_recorder(
        mut self,
        recorder: oms_tool_browser::ImageBlobRecorder,
    ) -> Self {
        self.inner = self.inner.with_image_blob_recorder(recorder);
        self
    }

    pub(crate) fn supervisor(
        &self,
    ) -> &Arc<tokio::sync::Mutex<oms_tool_browser::BrowserSupervisor>> {
        self.inner.supervisor()
    }

    fn check_url(&self, raw_url: &str) -> Result<(), SdkError> {
        check_browser_url(&self.allowed_origins, raw_url)
    }

    fn check_arguments_url(&self, arguments: &Value) -> Result<(), SdkError> {
        let is_navigation = matches!(
            arguments.get("action").and_then(Value::as_str),
            Some("open" | "navigate")
        );
        if !is_navigation {
            return Ok(());
        }
        if let Some(url) = arguments
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|url| !url.is_empty() && *url != "about:blank")
        {
            self.check_url(url)?;
        }
        Ok(())
    }

    fn check_capabilities(&self, capabilities: &[CapabilitySpec]) -> Result<(), SdkError> {
        check_browser_capabilities(&self.allowed_origins, capabilities)
    }
}

#[cfg(feature = "tool-browser")]
fn check_browser_url(
    allowed_origins: &BTreeSet<oms_tool_browser::NormalizedOrigin>,
    raw_url: &str,
) -> Result<(), SdkError> {
    if matches!(
        oms_tool_browser::validate_navigation_url(raw_url, false),
        Ok(Some(_))
    ) {
        return Ok(());
    }
    let origin = oms_tool_browser::validate_navigation_url_with_options(raw_url, false, true, true)
        .map_err(SdkError::from)?
        .ok_or_else(|| {
            SdkError::CapabilityDenied(format!("browser URL `{raw_url}` is not permitted"))
        })?;
    if allowed_origins.contains(&origin) {
        return Ok(());
    }
    Err(SdkError::CapabilityDenied(format!(
        "non-public origin `{}` is blocked unless explicitly listed in `browser_origins`",
        origin.as_str()
    )))
}

#[cfg(feature = "tool-browser")]
fn check_browser_connection(
    allowed_origins: &BTreeSet<oms_tool_browser::NormalizedOrigin>,
    origin: &str,
    protocol: NetworkProtocol,
    redirect_policy: &RedirectPolicy,
) -> Result<(), SdkError> {
    match protocol {
        NetworkProtocol::Http | NetworkProtocol::Https => {}
        NetworkProtocol::Tcp | NetworkProtocol::Wss => return Ok(()),
    }
    check_browser_url(allowed_origins, origin)?;
    match redirect_policy {
        RedirectPolicy::DenyAll | RedirectPolicy::SameOriginOnly => Ok(()),
        RedirectPolicy::AllowListedOrigins { origins } => origins
            .iter()
            .try_for_each(|redirect| check_browser_url(allowed_origins, redirect)),
    }
}

#[cfg(feature = "tool-browser")]
pub(super) fn check_browser_capabilities(
    allowed_origins: &BTreeSet<oms_tool_browser::NormalizedOrigin>,
    capabilities: &[CapabilitySpec],
) -> Result<(), SdkError> {
    check_browser_capabilities_at_depth(allowed_origins, capabilities, 0)
}

#[cfg(feature = "tool-browser")]
fn check_browser_capabilities_at_depth(
    allowed_origins: &BTreeSet<oms_tool_browser::NormalizedOrigin>,
    capabilities: &[CapabilitySpec],
    depth: usize,
) -> Result<(), SdkError> {
    for capability in capabilities {
        match capability {
            CapabilitySpec::NetworkConnect {
                origin,
                protocol,
                redirect_policy,
            } => check_browser_connection(allowed_origins, origin, *protocol, redirect_policy)?,
            CapabilitySpec::Delegate {
                delegatable,
                max_depth: _,
            } => {
                let next_depth = depth.checked_add(1).ok_or_else(|| {
                    SdkError::CapabilityDenied(
                        "delegated capability nesting depth exceeded".to_owned(),
                    )
                })?;
                if next_depth > MAX_CAPABILITY_DELEGATION_DEPTH {
                    return Err(SdkError::CapabilityDenied(format!(
                        "delegated capability nesting exceeds maximum depth {MAX_CAPABILITY_DELEGATION_DEPTH}"
                    )));
                }
                check_browser_capabilities_at_depth(allowed_origins, delegatable, next_depth)?;
            }
            CapabilitySpec::FsRead { .. }
            | CapabilitySpec::FsWrite { .. }
            | CapabilitySpec::ProcessSpawn { .. }
            | CapabilitySpec::SecretUse { .. }
            | CapabilitySpec::SessionRead { .. }
            | CapabilitySpec::SessionAppend { .. }
            | CapabilitySpec::ArtifactRead { .. } => {}
        }
    }
    Ok(())
}

#[cfg(feature = "tool-browser")]
#[async_trait]
impl Tool for GuardedBrowserTool {
    fn descriptor(&self) -> ToolDescriptor {
        self.inner.descriptor()
    }

    fn invocation_capabilities(&self, arguments: &Value) -> Result<Vec<CapabilitySpec>, SdkError> {
        let capabilities = self.inner.invocation_capabilities(arguments)?;
        self.check_arguments_url(arguments)?;
        self.check_capabilities(&capabilities)?;
        Ok(capabilities)
    }

    fn invocation_footprint(&self, arguments: &Value) -> Option<ConflictFootprint> {
        self.inner.invocation_footprint(arguments)
    }

    async fn execute(
        &self,
        invocation: ToolInvocation,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, SdkError> {
        self.check_arguments_url(&invocation.arguments_json)?;
        self.check_capabilities(&invocation.granted_capabilities)?;
        self.inner.execute(invocation, ctx).await
    }
}

#[cfg(test)]
mod tests {
    use crate::config::OmsNextConfig;

    #[test]
    fn servers_and_adapters_are_confined_by_default_and_survive_a_save() {
        let raw = r#"
            ssh_hosts = ["build.example"]
            [[language_servers]]
            command = "rust-analyzer"
            languages = ["rust"]
            confined = false
            [[language_servers]]
            command = "clangd"
            [[debug_adapters]]
            name = "lldb"
            command = "lldb-dap"
        "#;
        let config: OmsNextConfig = toml::from_str(raw).expect("valid config");
        assert!(!config.language_servers[0].confined);
        assert!(config.language_servers[1].confined);
        assert!(config.debug_adapters[0].confined);

        let saved = toml::to_string_pretty(&config).expect("serialize");
        assert_eq!(toml::from_str::<OmsNextConfig>(&saved), Ok(config));

        let typo = "[[language_servers]]\ncommand = \"x\"\nconfned = true\n";
        assert!(toml::from_str::<OmsNextConfig>(typo).is_err());
    }

    #[cfg(all(feature = "tool-dap", feature = "tool-lsp"))]
    #[test]
    fn unconfined_programs_are_left_out_if_nobody_is_asked() {
        let program = std::env::current_exe().unwrap();
        let program = program.to_str().unwrap();
        let mut cfg = OmsNextConfig::default();
        for confined in [false, true] {
            cfg.language_servers.push(super::LanguageServerConfig {
                command: program.to_owned(),
                args: Vec::new(),
                languages: Vec::new(),
                confined,
            });
            cfg.debug_adapters.push(super::DebugAdapterConfig {
                name: format!("confined-{confined}"),
                command: program.to_owned(),
                args: Vec::new(),
                languages: Vec::new(),
                confined,
            });
        }
        for (automatic_approval, left_out) in [(false, 0), (true, 1)] {
            let mut notices = Vec::new();
            let workspace = std::env::temp_dir();
            let lsp = super::lsp_config(&cfg, &workspace, automatic_approval, &mut notices);
            let dap = super::dap_config(&cfg, &workspace, automatic_approval, &mut notices);
            assert_eq!(lsp.language_servers.len(), 2 - left_out);
            assert_eq!(dap.adapters.len(), 2 - left_out);
            assert_eq!(notices.len(), 2 * left_out, "{notices:?}");
        }
    }

    #[cfg(feature = "tool-ssh")]
    #[test]
    fn ssh_hosts_limit_calls_only_if_nobody_is_asked() {
        use oms_sdk::Tool as _;

        let cfg = OmsNextConfig {
            ssh_hosts: vec!["build.example".to_owned(), "root@bad.example".to_owned()],
            ..OmsNextConfig::default()
        };
        for (automatic_approval, allowed) in [(false, true), (true, false)] {
            let mut notices = Vec::new();
            let config = super::ssh_config(
                &cfg,
                std::path::Path::new("/tmp"),
                automatic_approval,
                &mut notices,
            );
            assert!(notices.iter().any(|notice| notice.contains("bad.example")));
            let tool = oms_tool_ssh::SshTool::new(config);
            let connect = |host: &str| {
                tool.invocation_capabilities(&serde_json::json!({ "op": "connect", "host": host }))
            };
            assert!(connect("build.example").is_ok());
            assert_eq!(connect("other.example").is_ok(), allowed);
        }
    }

    #[cfg(feature = "tool-browser")]
    #[test]
    fn browser_origins_open_local_servers_and_limit_unattended_calls() {
        use oms_sdk::Tool as _;

        let open = |origins: &[&str], automatic_approval: bool, url: &str| {
            let cfg = OmsNextConfig {
                browser_origins: origins.iter().map(|&origin| origin.to_owned()).collect(),
                ..OmsNextConfig::default()
            };
            let mut notices = Vec::new();
            let tool = super::browser_tool(
                &cfg,
                "ws://127.0.0.1:9222/devtools/browser".to_owned(),
                automatic_approval,
                &mut notices,
            );
            assert_eq!(notices, Vec::<String>::new());
            tool.invocation_capabilities(&serde_json::json!({ "action": "open", "url": url }))
                .is_ok()
        };
        let local = "http://127.0.0.1:3000";
        assert!(open(&[], false, "https://docs.example.com/a"));
        assert!(!open(&[], true, "https://docs.example.com/a"));
        assert!(!open(&[], false, local));
        assert!(open(&[local], false, local));
        assert!(open(&[local], true, local));
        assert!(!open(&[local], true, "http://127.0.0.1:4000"));
        assert!(!open(&[local], false, "http://169.254.169.254/"));
    }

    #[cfg(feature = "tool-browser")]
    #[test]
    fn listing_a_loopback_or_private_origin_does_not_open_other_local_or_lan_origins() {
        let build_tool = |origins: &[&str], automatic_approval: bool, public_subresources: bool| {
            let cfg = OmsNextConfig {
                browser_origins: origins.iter().map(|&origin| origin.to_owned()).collect(),
                browser_public_subresources: public_subresources,
                ..OmsNextConfig::default()
            };
            let mut notices = Vec::new();
            let config = super::browser_config(
                &cfg,
                "ws://127.0.0.1:9222/devtools/browser".to_owned(),
                automatic_approval,
                &mut notices,
            );
            assert_eq!(notices, Vec::<String>::new());
            let policy = config.policy.clone();
            (policy, super::GuardedBrowserTool::new(config))
        };

        let local = "http://127.0.0.1:3000";
        let (local_policy, local_tool) = build_tool(&[local], false, true);
        let can = |tool: &dyn oms_sdk::Tool, action: &str, url: &str| {
            tool.invocation_capabilities(&serde_json::json!({ "action": action, "url": url }))
                .is_ok()
        };
        assert!(can(&local_tool, "open", "http://127.0.0.1:3000/app"));
        assert!(can(&local_tool, "open", "https://docs.example.com/a"));
        assert!(!can(&local_tool, "open", "http://127.0.0.1:4000"));
        assert!(!can(&local_tool, "open", "http://127.0.0.1:9222/json/list"));
        assert!(!can(&local_tool, "navigate", "http://localhost:11434/"));
        assert!(!can(&local_tool, "open", "http://[::1]:3000/"));

        let doc = oms_tool_browser::NormalizedOrigin::parse("https://docs.example.com").unwrap();
        assert!(
            local_policy
                .authorize_subresource("https://cdn.example.com/app.js", Some(&doc), &[])
                .is_ok()
        );
        assert!(
            local_policy
                .authorize_subresource("http://127.0.0.1:3000/api", Some(&doc), &[])
                .is_ok()
        );
        assert!(
            local_policy
                .authorize_subresource("http://127.0.0.1:9222/json/list", Some(&doc), &[])
                .is_err()
        );

        let lan = "http://10.0.0.5:8080";
        let (_, lan_tool) = build_tool(&[lan], false, true);
        assert!(can(&lan_tool, "open", "http://10.0.0.5:8080/dashboard"));
        assert!(can(&lan_tool, "open", "https://docs.example.com/a"));
        assert!(!can(&lan_tool, "open", "http://10.0.0.1/admin"));
        assert!(!can(&lan_tool, "open", "http://192.168.1.1/"));
        assert!(!can(&lan_tool, "navigate", "http://secret.internal/"));
        assert!(!can(&lan_tool, "open", "http://[fd00::1]/"));
        assert!(!can(&lan_tool, "open", "http://127.0.0.1:9222/"));
    }

    #[cfg(feature = "tool-browser")]
    #[tokio::test]
    async fn guarded_browser_execute_rejects_unlisted_loopback_urls_and_grants() {
        use std::sync::Arc;

        use oms_contracts::{
            BranchId, CapabilitySpec, LogicalCallId, NetworkProtocol, RedirectPolicy, SessionId,
            ToolInvocation, TurnId,
        };
        use oms_sdk::{
            CancelSignal, DenyAllHostCapProxy, EarlierSettled, ProgressReporter, SdkError,
            Tool as _,
        };

        let cfg = OmsNextConfig {
            browser_origins: vec!["http://127.0.0.1:3000".to_owned()],
            ..OmsNextConfig::default()
        };
        let mut notices = Vec::new();
        let tool = super::browser_tool(
            &cfg,
            "ws://127.0.0.1:1/devtools/browser".to_owned(),
            false,
            &mut notices,
        );
        let ctx = |call_id| oms_sdk::ToolExecutionContext {
            host_caps: Arc::new(DenyAllHostCapProxy::new("test")),
            cancel: CancelSignal::never(),
            progress: ProgressReporter::noop(call_id),
            earlier_settled: EarlierSettled::hidden(),
        };

        let call_one = LogicalCallId::new(1);
        let unlisted_open = ToolInvocation {
            logical_call_id: call_one,
            tool_id: "browser".to_owned(),
            arguments_json: serde_json::json!({
                "action": "open",
                "url": "http://127.0.0.1:9222/json/list"
            }),
            binding: None,
            granted_capabilities: vec![CapabilitySpec::NetworkConnect {
                origin: "http://127.0.0.1:9222".to_owned(),
                protocol: NetworkProtocol::Http,
                redirect_policy: RedirectPolicy::SameOriginOnly,
            }],
            session_id: SessionId::new(1),
            branch_id: BranchId::new(1),
            turn_id: TurnId::new(1),
        };
        assert!(matches!(
            tool.execute(unlisted_open, ctx(call_one)).await,
            Err(SdkError::CapabilityDenied(_))
        ));

        let call_two = LogicalCallId::new(2);
        let forged_redirect = ToolInvocation {
            logical_call_id: call_two,
            tool_id: "browser".to_owned(),
            arguments_json: serde_json::json!({
                "action": "open",
                "url": "http://127.0.0.1:3000/app"
            }),
            binding: None,
            granted_capabilities: vec![CapabilitySpec::NetworkConnect {
                origin: "http://127.0.0.1:3000".to_owned(),
                protocol: NetworkProtocol::Http,
                redirect_policy: RedirectPolicy::AllowListedOrigins {
                    origins: vec!["http://10.0.0.1".to_owned()],
                },
            }],
            session_id: SessionId::new(1),
            branch_id: BranchId::new(1),
            turn_id: TurnId::new(1),
        };
        assert!(matches!(
            tool.execute(forged_redirect, ctx(call_two)).await,
            Err(SdkError::CapabilityDenied(_))
        ));
    }

    #[cfg(feature = "tool-browser")]
    #[tokio::test]
    async fn guarded_browser_rejects_nested_delegated_unlisted_origins_and_excessive_depth() {
        use std::sync::Arc;

        use oms_contracts::{
            BranchId, CapabilitySpec, LogicalCallId, NetworkProtocol, RedirectPolicy, SessionId,
            ToolInvocation, TurnId,
        };
        use oms_sdk::{
            CancelSignal, DenyAllHostCapProxy, EarlierSettled, ProgressReporter, SdkError,
            Tool as _,
        };

        let cfg = OmsNextConfig {
            browser_origins: vec!["http://127.0.0.1:3000".to_owned()],
            ..OmsNextConfig::default()
        };
        let mut notices = Vec::new();
        let tool = super::browser_tool(
            &cfg,
            "ws://127.0.0.1:1/devtools/browser".to_owned(),
            false,
            &mut notices,
        );
        let wrap_delegates = |leaf: CapabilitySpec, levels: usize| {
            let mut wrapped = leaf;
            for _ in 0..levels {
                wrapped = CapabilitySpec::Delegate {
                    delegatable: vec![wrapped],
                    max_depth: 1,
                };
            }
            wrapped
        };

        // Positive controls: listed loopback origin, public origin, and CDP TCP capabilities pass
        // even across multiple Delegate nesting levels.
        let allowed_nested = wrap_delegates(
            CapabilitySpec::NetworkConnect {
                origin: "http://127.0.0.1:3000".to_owned(),
                protocol: NetworkProtocol::Http,
                redirect_policy: RedirectPolicy::AllowListedOrigins {
                    origins: vec!["https://docs.example.com".to_owned()],
                },
            },
            3,
        );
        let cdp_tcp = CapabilitySpec::NetworkConnect {
            origin: "http://127.0.0.1:9222".to_owned(),
            protocol: NetworkProtocol::Tcp,
            redirect_policy: RedirectPolicy::SameOriginOnly,
        };
        assert!(tool.check_capabilities(&[allowed_nested, cdp_tcp]).is_ok());

        // Multi-level nested Delegate smuggling an unlisted loopback origin must be denied.
        let nested_unlisted_origin = wrap_delegates(
            CapabilitySpec::NetworkConnect {
                origin: "http://127.0.0.1:9222".to_owned(),
                protocol: NetworkProtocol::Http,
                redirect_policy: RedirectPolicy::SameOriginOnly,
            },
            3,
        );
        assert!(matches!(
            tool.check_capabilities(std::slice::from_ref(&nested_unlisted_origin)),
            Err(SdkError::CapabilityDenied(_))
        ));

        // Multi-level nested Delegate smuggling an unlisted private redirect target must be denied
        // through `Tool::execute` as well.
        let nested_unlisted_redirect = wrap_delegates(
            CapabilitySpec::NetworkConnect {
                origin: "http://127.0.0.1:3000".to_owned(),
                protocol: NetworkProtocol::Http,
                redirect_policy: RedirectPolicy::AllowListedOrigins {
                    origins: vec!["http://10.0.0.1".to_owned()],
                },
            },
            3,
        );
        let call_id = LogicalCallId::new(3);
        let invocation = ToolInvocation {
            logical_call_id: call_id,
            tool_id: "browser".to_owned(),
            arguments_json: serde_json::json!({
                "action": "open",
                "url": "http://127.0.0.1:3000/app"
            }),
            binding: None,
            granted_capabilities: vec![nested_unlisted_redirect],
            session_id: SessionId::new(1),
            branch_id: BranchId::new(1),
            turn_id: TurnId::new(1),
        };
        let ctx = oms_sdk::ToolExecutionContext {
            host_caps: Arc::new(DenyAllHostCapProxy::new("test")),
            cancel: CancelSignal::never(),
            progress: ProgressReporter::noop(call_id),
            earlier_settled: EarlierSettled::hidden(),
        };
        assert!(matches!(
            tool.execute(invocation, ctx).await,
            Err(SdkError::CapabilityDenied(_))
        ));

        // Excessive Delegate nesting must fail closed even when wrapping a public origin.
        let excessive_nesting = wrap_delegates(
            CapabilitySpec::NetworkConnect {
                origin: "https://docs.example.com".to_owned(),
                protocol: NetworkProtocol::Https,
                redirect_policy: RedirectPolicy::DenyAll,
            },
            super::MAX_CAPABILITY_DELEGATION_DEPTH + 1,
        );
        assert!(matches!(
            tool.check_capabilities(&[excessive_nesting]),
            Err(SdkError::CapabilityDenied(_))
        ));
    }
}
