//! Settings of the built-in tools that start programs or reach other machines.

#[cfg(any(feature = "frontend-tui", feature = "tool-dap", feature = "tool-lsp"))]
mod program_lookup;

#[cfg(any(feature = "tool-dap", feature = "tool-lsp", feature = "tool-ssh"))]
use std::env;
#[cfg(any(
    feature = "tool-dap",
    feature = "tool-lsp",
    feature = "tool-shell",
    feature = "tool-ssh"
))]
use std::path::Path;

use serde::{Deserialize, Serialize};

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
/// With `automatic_approval` nobody sees the origin of a call, so only the listed ones are left.
#[cfg(feature = "tool-browser")]
pub(crate) fn browser_config(
    cfg: &OmsNextConfig,
    cdp_url: String,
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
        // An address on this machine or a private network is blocked until the user lists one.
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
    oms_tool_browser::BrowserToolConfig::new(cdp_url).with_policy(policy)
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
            let config = super::browser_config(
                &cfg,
                "ws://127.0.0.1:9222/devtools/browser".to_owned(),
                automatic_approval,
                &mut notices,
            );
            assert_eq!(notices, Vec::<String>::new());
            oms_tool_browser::BrowserTool::new(config)
                .invocation_capabilities(&serde_json::json!({ "action": "open", "url": url }))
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
}
