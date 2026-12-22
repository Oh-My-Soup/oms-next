//! Settings of the built-in tools that start programs or reach other machines.

#[cfg(any(feature = "tool-dap", feature = "tool-lsp", feature = "tool-ssh"))]
use std::{env, path::Path};
#[cfg(any(feature = "tool-dap", feature = "tool-lsp"))]
use std::{ffi::OsStr, path::PathBuf};

use serde::{Deserialize, Serialize};

#[cfg(any(
    feature = "tool-browser",
    feature = "tool-dap",
    feature = "tool-lsp",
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
            .collect()
    })
}

#[cfg(any(feature = "tool-dap", feature = "tool-lsp"))]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;

    path.metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

/// Absolute path of a configured command. A relative path is refused: what it names would depend
/// on the workspace.
#[cfg(any(feature = "tool-dap", feature = "tool-lsp"))]
fn find_program(
    command: &str,
    home: Option<&OsStr>,
    search_path: Option<&OsStr>,
) -> Result<PathBuf, String> {
    if let Some(rest) = command.strip_prefix("~/") {
        let home = home.ok_or_else(|| format!("`{command}`: `HOME` is not set"))?;
        let path = Path::new(home).join(rest);
        return if is_executable(&path) {
            Ok(path)
        } else {
            Err(format!("`{}` is not an executable file", path.display()))
        };
    }
    let path = Path::new(command);
    if path.is_absolute() {
        return if is_executable(path) {
            Ok(path.to_owned())
        } else {
            Err(format!("`{command}` is not an executable file"))
        };
    }
    if command.is_empty() || command.contains('/') {
        return Err(format!(
            "`{command}` must be a program name, or a path that is absolute or starts with `~/`"
        ));
    }
    env::split_paths(search_path.unwrap_or_default())
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(command))
        .find(|candidate| is_executable(candidate))
        .ok_or_else(|| format!("`{command}` was not found in `PATH`"))
}

#[cfg(any(feature = "tool-dap", feature = "tool-lsp"))]
fn find_configured_program(command: &str) -> Result<PathBuf, String> {
    find_program(
        command,
        env::var_os("HOME").as_deref(),
        env::var_os("PATH").as_deref(),
    )
}

/// Settings of the `lsp` tool. A server that cannot be found is left out, with a notice.
#[cfg(feature = "tool-lsp")]
pub(crate) fn lsp_config(
    cfg: &OmsNextConfig,
    workspace: &Path,
    notices: &mut Vec<String>,
) -> oms_tool_lsp::LspToolConfig {
    let mut config = oms_tool_lsp::LspToolConfig::new(workspace);
    for server in &cfg.language_servers {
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
#[cfg(feature = "tool-dap")]
pub(crate) fn dap_config(
    cfg: &OmsNextConfig,
    workspace: &Path,
    notices: &mut Vec<String>,
) -> oms_tool_dap::DapToolConfig {
    let mut config = oms_tool_dap::DapToolConfig::new(workspace);
    for adapter in &cfg.debug_adapters {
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
    match env::var_os("HOME") {
        Some(home) => {
            config = config.with_openssh_client(
                Path::new(&home).join(".ssh/known_hosts"),
                env::var("SSH_AUTH_SOCK")
                    .ok()
                    .filter(|sock| !sock.is_empty()),
            );
        }
        None => notices.push(
            "`ssh` can reach no host: `HOME` is not set, so there is no `known_hosts` file."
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

    #[cfg(any(feature = "tool-dap", feature = "tool-lsp"))]
    #[test]
    fn commands_are_found_in_path_but_never_relative_to_the_workspace() {
        use std::path::Path;

        use super::find_program;

        let found = find_program("sh", None, Some("relative:/nonexistent:/bin".as_ref()));
        assert_eq!(found.as_deref(), Ok(Path::new("/bin/sh")));
        let home = find_program("~/sh", Some("/bin".as_ref()), None);
        assert_eq!(home.as_deref(), Ok(Path::new("/bin/sh")));
        for command in ["./sh", "bin/sh", "", "/bin", "/nonexistent/sh", "~/none"] {
            assert!(
                find_program(command, Some("/bin".as_ref()), Some("/bin".as_ref())).is_err(),
                "{command}"
            );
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
