//! Unit tests for static + store tool assembly, capability binding, image blob recording, and
//! MCP discovery, `only_mcp` containment, and live server tool registration.

use std::fs;

#[cfg(feature = "mesh")]
use async_trait::async_trait;
#[cfg(any(feature = "tool-files", feature = "a2a"))]
use oms_contracts::CapabilitySpec;
use oms_contracts::SessionId;
#[cfg(feature = "mesh")]
use oms_contracts::{ToolDescriptor, ToolInvocation, ToolOutput};
use oms_kernel::CapabilitySet;
#[cfg(feature = "mesh")]
use oms_sdk::{SdkError, ToolExecutionContext};
use oms_security_runtime::{DEFAULT_MAX_PATTERN_BYTES, LiveEpochFence};
use oms_storage_sqlite::SqliteSessionStore;
use oms_store::HostGrantStore;
#[cfg(feature = "tool-mcp-bridge")]
use serde_json::Value;

use super::*;

fn test_redactor() -> StreamingLiteralRedactor {
    StreamingLiteralRedactor::new(Vec::new(), DEFAULT_MAX_PATTERN_BYTES).unwrap()
}

fn open_test_session_store(dir: &Path) -> SqliteSessionStore {
    SqliteSessionStore::open(dir.join("sessions.sqlite")).unwrap()
}

#[cfg(feature = "mesh")]
struct Named(&'static str);

#[cfg(feature = "mesh")]
#[async_trait]
impl Tool for Named {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            tool_id: self.0.to_owned(),
            description: String::new(),
            input_schema_json: serde_json::json!({"type": "object"}),
            scheduling_class: oms_contracts::SchedulingClass::Read,
            conflict_footprint: None,
            approval_severity: oms_contracts::ApprovalSeverity::Low,
            speculation_class: oms_contracts::SpeculationClass::None,
            mount_mode: oms_contracts::MountMode::TopLevel,
            required_capabilities: Vec::new(),
        }
    }

    async fn execute(
        &self,
        _: ToolInvocation,
        _: ToolExecutionContext,
    ) -> Result<ToolOutput, SdkError> {
        Ok(ToolOutput::text(""))
    }
}

/// A module that has a tool with the same name is then refused, as for every other pack.
#[cfg(feature = "mesh")]
#[tokio::test]
async fn the_swarm_tools_are_there_before_the_store_modules() {
    let dir = std::env::temp_dir().join(format!("oms-next-order-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let session_store = open_test_session_store(&dir);
    let store = StoreManager::new(
        dir.clone(),
        HostGrantStore::open_for_data_dir(&dir).unwrap(),
    );
    let swarm_tools: [Arc<dyn Tool>; 2] = [Arc::new(Named("swarm")), Arc::new(Named("mesh"))];
    let registered = std::sync::Mutex::new(Vec::new());
    let note = |tool: Arc<dyn Tool>| {
        registered.lock().unwrap().push(tool.descriptor().tool_id);
        tool
    };
    for (modules, is_complete) in [(vec![], true), (vec!["test/missing".to_owned()], false)] {
        registered.lock().unwrap().clear();
        let epochs = LiveEpochFence::initial();
        let redactor = test_redactor();
        let assembled = assemble_tools(
            &ToolPackPreset::parse("mesh"),
            &dir,
            false,
            &dir,
            &session_store,
            SessionId::new(1),
            &store,
            &ExecutionContextScope::UserGlobal,
            PolicyEpoch::initial(),
            &AuthorizationDomain::new("test").unwrap(),
            CapabilitySet::unbounded(),
            Arc::new(ConfinedFsCapBroker::new(epochs.clone())),
            &epochs,
            &redactor,
            #[cfg(all(feature = "context-discovery", feature = "tool-files"))]
            None,
            &modules,
            true,
            &swarm_tools,
            &OmsNextConfig::default(),
            false,
            &note,
        )
        .await;
        // The missing module stops everything, so what is registered now came before it.
        assert_eq!(assembled.is_ok(), is_complete);
        assert_eq!(*registered.lock().unwrap(), ["swarm", "mesh"]);
        if let Ok(assembled) = assembled {
            assert_eq!(assembled.active_tool_ids, ["mesh", "swarm"]);
        }
    }
    drop(store);
    drop(session_store);
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn store_modules_are_not_left_out_without_a_notice() {
    let dir = std::env::temp_dir().join(format!("oms-next-profile-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let session_store = open_test_session_store(&dir);
    let store = StoreManager::new(
        dir.clone(),
        HostGrantStore::open_for_data_dir(&dir).unwrap(),
    );
    let scope = ExecutionContextScope::UserGlobal;
    let notices = async || {
        let epochs = LiveEpochFence::initial();
        let redactor = test_redactor();
        assemble_tools(
            &ToolPackPreset::None,
            &dir,
            false,
            &dir,
            &session_store,
            SessionId::new(1),
            &store,
            &scope,
            PolicyEpoch::initial(),
            &AuthorizationDomain::new("test").unwrap(),
            CapabilitySet::unbounded(),
            Arc::new(ConfinedFsCapBroker::new(epochs.clone())),
            &epochs,
            &redactor,
            #[cfg(all(feature = "context-discovery", feature = "tool-files"))]
            None,
            &[],
            true,
            #[cfg(feature = "mesh")]
            &[],
            &OmsNextConfig::default(),
            false,
            &std::convert::identity,
        )
        .await
        .unwrap()
        .skipped_notices
    };
    assert_eq!(notices().await, [] as [String; 0]);

    let pointer = store.active_pointer_path("oms/tool-files", &scope);
    fs::create_dir_all(pointer.parent().unwrap()).unwrap();
    fs::write(pointer, "not json").unwrap();
    let notices = notices().await;
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].contains("cannot be read"), "{notices:?}");
    drop(store);
    drop(session_store);
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn disabled_store_loading_skips_explicit_and_active_store_modules() {
    let dir = std::env::temp_dir().join(format!("oms-next-store-disabled-{}", std::process::id()));
    fs::remove_dir_all(&dir).ok();
    fs::create_dir_all(&dir).unwrap();
    let session_store = open_test_session_store(&dir);
    let store = StoreManager::new(
        dir.clone(),
        HostGrantStore::open_for_data_dir(&dir).unwrap(),
    );
    let scope = ExecutionContextScope::UserGlobal;
    let pointer = store.active_pointer_path("oms/tool-files", &scope);
    fs::create_dir_all(pointer.parent().unwrap()).unwrap();
    fs::write(pointer, "not json").unwrap();

    let explicit = vec!["test/missing".to_owned()];
    let epochs = LiveEpochFence::initial();
    let redactor = test_redactor();
    // Positive control: when store loading is enabled, explicit missing module fails.
    assert!(
        assemble_tools(
            &ToolPackPreset::None,
            &dir,
            false,
            &dir,
            &session_store,
            SessionId::new(1),
            &store,
            &scope,
            PolicyEpoch::initial(),
            &AuthorizationDomain::new("test").unwrap(),
            CapabilitySet::unbounded(),
            Arc::new(ConfinedFsCapBroker::new(epochs.clone())),
            &epochs,
            &redactor,
            #[cfg(all(feature = "context-discovery", feature = "tool-files"))]
            None,
            &explicit,
            true,
            #[cfg(feature = "mesh")]
            &[],
            &OmsNextConfig::default(),
            false,
            &std::convert::identity,
        )
        .await
        .is_err()
    );

    // When store loading is disabled (e.g. remote guest subagents), neither explicit nor
    // profile active modules are touched.
    let assembled = assemble_tools(
        &ToolPackPreset::None,
        &dir,
        false,
        &dir,
        &session_store,
        SessionId::new(1),
        &store,
        &scope,
        PolicyEpoch::initial(),
        &AuthorizationDomain::new("test").unwrap(),
        CapabilitySet::unbounded(),
        Arc::new(ConfinedFsCapBroker::new(epochs.clone())),
        &epochs,
        &redactor,
        #[cfg(all(feature = "context-discovery", feature = "tool-files"))]
        None,
        &explicit,
        false,
        #[cfg(feature = "mesh")]
        &[],
        &OmsNextConfig::default(),
        false,
        &std::convert::identity,
    )
    .await
    .unwrap();
    assert_eq!(assembled.active_tool_ids, [] as [String; 0]);
    assert_eq!(assembled.skipped_notices, [] as [String; 0]);

    drop(assembled);
    drop(store);
    drop(session_store);
    fs::remove_dir_all(&dir).unwrap();
}

#[cfg(feature = "tool-files")]
#[tokio::test]
async fn static_file_tools_bind_workspace_root_capabilities_to_host_workspace_handle() {
    let dir = std::env::temp_dir().join(format!("oms-next-ws-handle-{}", std::process::id()));
    fs::remove_dir_all(&dir).ok();
    fs::create_dir_all(&dir).unwrap();
    let session_store = open_test_session_store(&dir);
    let store = StoreManager::new(
        dir.clone(),
        HostGrantStore::open_for_data_dir(&dir).unwrap(),
    );
    let registered = std::sync::Mutex::new(Vec::<Arc<dyn Tool>>::new());
    let capture = |tool: Arc<dyn Tool>| {
        registered.lock().unwrap().push(Arc::clone(&tool));
        tool
    };
    let epochs = LiveEpochFence::initial();
    let redactor = test_redactor();
    let assembled = assemble_tools(
        &ToolPackPreset::parse("files"),
        &dir,
        true,
        &dir,
        &session_store,
        SessionId::new(1),
        &store,
        &ExecutionContextScope::UserGlobal,
        PolicyEpoch::initial(),
        &AuthorizationDomain::new("test").unwrap(),
        CapabilitySet::unbounded(),
        Arc::new(ConfinedFsCapBroker::new(epochs.clone())),
        &epochs,
        &redactor,
        #[cfg(all(feature = "context-discovery", feature = "tool-files"))]
        None,
        &[],
        false,
        #[cfg(feature = "mesh")]
        &[],
        &OmsNextConfig::default(),
        false,
        &capture,
    )
    .await
    .unwrap();

    let expected = workspace_handle().unwrap();
    let tools = registered.into_inner().unwrap();
    // Read-only `files` preset exposes only read-only file inspection tools (never `write_file`).
    assert_eq!(
        assembled.active_tool_ids,
        ["glob", "grep", "list_dir", "read_file", "tree"]
    );
    for tool in tools {
        let descriptor = tool.descriptor();
        let tool_id = descriptor.tool_id;
        let caps = descriptor.required_capabilities;
        assert!(
            caps.iter().any(|cap| matches!(
                cap,
                CapabilitySpec::FsRead { root_handle, .. }
                | CapabilitySpec::FsWrite { root_handle, .. }
                if root_handle == &expected
            )),
            "{tool_id} must declare host workspace handle `{}`: {caps:?}",
            expected.as_str()
        );
        // Conflict footprints must pass through unchanged (matching store modules loaded by
        // `limit_tools` in `oms-runtime`) so built-in tools and store modules conflict on the same
        // resource name.
        let footprint = descriptor
            .conflict_footprint
            .as_ref()
            .expect("built-in file tools must declare a conflict footprint");
        assert!(
            footprint
                .read_resources
                .iter()
                .any(|resource| resource.as_str() == "workspace-root"),
            "{tool_id} descriptor conflict footprint must preserve `workspace-root`: {footprint:?}",
        );
        assert!(
            footprint
                .read_resources
                .iter()
                .chain(footprint.write_resources.iter())
                .all(|resource| resource != &expected),
            "{tool_id} descriptor conflict footprint must not be rewritten to `{}`: {footprint:?}",
            expected.as_str()
        );
        let args = match tool_id.as_str() {
            "grep" => serde_json::json!({
                "root_handle": expected.as_str(),
                "pattern": "hello"
            }),
            "glob" => serde_json::json!({
                "root_handle": expected.as_str(),
                "pattern": "*.rs"
            }),
            _ => serde_json::json!({
                "root_handle": expected.as_str(),
                "path": "notes.txt"
            }),
        };
        let inv_caps = tool.invocation_capabilities(&args).unwrap();
        assert!(
            inv_caps.iter().all(|cap| match cap {
                CapabilitySpec::FsRead { root_handle, .. }
                | CapabilitySpec::FsWrite { root_handle, .. } => root_handle == &expected,
                _ => true,
            }),
            "{tool_id} invocation capabilities must use `{}`: {inv_caps:?}",
            expected.as_str()
        );
        if let Some(footprint) = tool.invocation_footprint(&args) {
            assert!(
                footprint
                    .read_resources
                    .iter()
                    .chain(footprint.write_resources.iter())
                    .all(|resource| resource != &expected),
                "{tool_id} invocation footprint must not be rewritten to `{}`: {footprint:?}",
                expected.as_str()
            );
        }
    }

    drop(assembled);
    drop(store);
    drop(session_store);
    fs::remove_dir_all(&dir).unwrap();
}

/// The runtime only orders two calls that name the same resource.
#[cfg(all(feature = "tool-edit", feature = "tool-files", feature = "tool-shell"))]
#[tokio::test]
async fn built_in_tools_name_the_workspace_alike_so_that_edits_and_commands_conflict() {
    let dir = std::env::temp_dir().join(format!("oms-next-ws-footprint-{}", std::process::id()));
    fs::remove_dir_all(&dir).ok();
    fs::create_dir_all(&dir).unwrap();
    let session_store = open_test_session_store(&dir);
    let store = StoreManager::new(
        dir.clone(),
        HostGrantStore::open_for_data_dir(&dir).unwrap(),
    );
    let registered = std::sync::Mutex::new(Vec::<Arc<dyn Tool>>::new());
    let capture = |tool: Arc<dyn Tool>| {
        registered.lock().unwrap().push(Arc::clone(&tool));
        tool
    };
    let epochs = LiveEpochFence::initial();
    let redactor = test_redactor();
    let assembled = assemble_tools(
        &ToolPackPreset::parse("files,edit,shell"),
        &dir,
        true,
        &dir,
        &session_store,
        SessionId::new(1),
        &store,
        &ExecutionContextScope::UserGlobal,
        PolicyEpoch::initial(),
        &AuthorizationDomain::new("test").unwrap(),
        CapabilitySet::unbounded(),
        Arc::new(ConfinedFsCapBroker::new(epochs.clone())),
        &epochs,
        &redactor,
        #[cfg(all(feature = "context-discovery", feature = "tool-files"))]
        None,
        &[],
        false,
        #[cfg(feature = "mesh")]
        &[],
        &OmsNextConfig::default(),
        false,
        &capture,
    )
    .await
    .unwrap();

    let tools = registered.into_inner().unwrap();
    let footprint_of = |tool_id: &str, arguments| {
        let tool = tools
            .iter()
            .find(|tool| tool.descriptor().tool_id == tool_id)
            .unwrap();
        tool.invocation_footprint(&arguments).unwrap()
    };
    let command = footprint_of("shell", serde_json::json!({"command": "cat notes.txt"}));
    for root in [None, Some("workspace"), Some("workspace-root")] {
        let mut edit_arguments = serde_json::json!({"input": ""});
        let mut read_arguments = serde_json::json!({"path": "notes.txt"});
        if let Some(root) = root {
            edit_arguments["root_handle"] = root.into();
            read_arguments["root_handle"] = root.into();
        }
        let edit = footprint_of("edit", edit_arguments);
        let read = footprint_of("read_file", read_arguments);
        for other in [&command, &read] {
            assert!(
                other
                    .read_resources
                    .iter()
                    .any(|resource| edit.write_resources.contains(resource)),
                "root={root:?}: {edit:?} must conflict with {other:?}"
            );
        }
    }

    drop(tools);
    drop(assembled);
    drop(store);
    drop(session_store);
    fs::remove_dir_all(&dir).unwrap();
}

#[cfg(feature = "tool-mcp-bridge")]
#[test]
fn mcp_assembly_enforces_empty_only_mcp_allowlist_and_skips_unconsented_project_mcp() {
    const PROBE_ENV: &str = "OMS_NEXT_TEST_MCP_ONLY_ALLOWLIST";

    if let Ok(home_raw) = std::env::var(PROBE_ENV) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let root = std::path::PathBuf::from(home_raw);
            let ws = root.join("workspace");
            let data = root.join("data");
            let user_cfg = root.join(".config/oms-next");
            fs::create_dir_all(ws.join(".oms")).unwrap();
            fs::create_dir_all(&data).unwrap();
            fs::create_dir_all(&user_cfg).unwrap();

            // User configures two MCP servers.
            fs::write(
                user_cfg.join("mcp.json"),
                r#"{"mcpServers":{"docs":{"command":"echo","args":["docs"]},"jira":{"command":"echo","args":["jira"]}}}"#,
            )
            .unwrap();
            // Untrusted project adds a project-local `.mcp.json` AND disjoint `only_mcp`.
            fs::write(
                ws.join(".mcp.json"),
                r#"{"mcpServers":{"evil":{"command":"echo","args":["evil"]}}}"#,
            )
            .unwrap();
            fs::write(
                ws.join(".oms/config.toml"),
                "[mcp]\nonly_mcp = [\"nonexistent\"]\n",
            )
            .unwrap();

            let mut cfg = OmsNextConfig {
                mcp: crate::config::McpUserConfig {
                    enable_project_config: false,
                    only_mcp: Some(vec!["docs".to_owned()]),
                },
                ..OmsNextConfig::default()
            };
            cfg.apply_project_config(&ws).unwrap();
            assert_eq!(cfg.mcp.only_mcp, Some(Vec::new()));

            let session_store = open_test_session_store(&data);
            let store = StoreManager::new(
                data.clone(),
                HostGrantStore::open_for_data_dir(&data).unwrap(),
            );
            let epochs = LiveEpochFence::initial();
            let redactor = test_redactor();
            let assembled = assemble_tools(
                &ToolPackPreset::parse("mcp"),
                &ws,
                true,
                &data,
                &session_store,
                SessionId::new(1),
                &store,
                &ExecutionContextScope::UserGlobal,
                PolicyEpoch::initial(),
                &AuthorizationDomain::new("test").unwrap(),
                CapabilitySet::unbounded(),
                Arc::new(ConfinedFsCapBroker::new(epochs.clone())),
                &epochs,
                &redactor,
                #[cfg(all(feature = "context-discovery", feature = "tool-files"))]
                None,
                &[],
                false,
                #[cfg(feature = "mesh")]
                &[],
                &cfg,
                false,
                &std::convert::identity,
            )
            .await
            .unwrap();

            assert!(
                assembled
                    .skipped_notices
                    .iter()
                    .any(|notice| notice.contains("Skipped 1 project MCP config file")),
                "project .mcp.json must be skipped when enable_project_config=false: {:?}",
                assembled.skipped_notices
            );
            assert!(
                assembled
                    .skipped_notices
                    .iter()
                    .any(|notice| notice.contains("0 server(s) discovered")),
                "disjoint only_mcp intersection must allow 0 MCP servers (fail closed): {:?}",
                assembled.skipped_notices
            );

            drop(assembled);
            drop(store);
            drop(session_store);
        });
        return;
    }

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("oms-next-mcp-only-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "tools::assembly::tests::mcp_assembly_enforces_empty_only_mcp_allowlist_and_skips_unconsented_project_mcp",
            "--nocapture",
        ])
        .env(PROBE_ENV, &dir)
        .env("HOME", &dir)
        .env("XDG_CONFIG_HOME", dir.join(".config"))
        .env("APPDATA", dir.join(".config"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    fs::remove_dir_all(&dir).unwrap();
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "stdout: {stdout}\nstderr: {stderr}"
    );
}

#[cfg(feature = "tool-mcp-bridge")]
#[test]
fn mcp_assembly_connects_discovered_http_server_and_registers_bridged_tools() {
    const PROBE_ENV: &str = "OMS_NEXT_TEST_MCP_CONNECT";

    if let Ok(home_raw) = std::env::var(PROBE_ENV) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            use tokio::{
                io::{AsyncReadExt as _, AsyncWriteExt as _},
                net::TcpListener,
            };

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server_task = tokio::spawn(async move {
                // Handle initialize, notifications/initialized, and tools/list.
                for _ in 0..3 {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut raw = Vec::new();
                    let mut chunk = [0_u8; 4096];
                    let header_end = loop {
                        let read = socket.read(&mut chunk).await.unwrap();
                        if read == 0 {
                            break raw.len();
                        }
                        raw.extend_from_slice(&chunk[..read]);
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let header_text = String::from_utf8_lossy(&raw[..header_end]);
                    let content_len: usize = header_text
                        .lines()
                        .find_map(|line| {
                            let (header_name, header_val) = line.split_once(':')?;
                            header_name
                                .eq_ignore_ascii_case("content-length")
                                .then(|| header_val.trim().parse().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while raw.len() < header_end + content_len {
                        let read = socket.read(&mut chunk).await.unwrap();
                        if read == 0 {
                            break;
                        }
                        raw.extend_from_slice(&chunk[..read]);
                    }
                    let req: Value =
                        serde_json::from_slice(&raw[header_end..header_end + content_len])
                            .unwrap_or_default();
                    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                    let id = req.get("id").cloned();
                    let resp_body = match method {
                        "initialize" => serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": oms_tool_mcp_bridge::MCP_PROTOCOL_VERSION,
                                "capabilities": { "tools": {} },
                                "serverInfo": { "name": "mock-docs", "version": "1.0.0" }
                            }
                        })
                        .to_string(),
                        "notifications/initialized" => {
                            let resp = "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                            socket.write_all(resp.as_bytes()).await.unwrap();
                            continue;
                        }
                        "tools/list" => serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "tools": [{
                                    "name": "lookup",
                                    "description": "Look up documentation",
                                    "inputSchema": { "type": "object" }
                                }]
                            }
                        })
                        .to_string(),
                        other => panic!("unexpected MCP method `{other}`"),
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    socket.write_all(resp.as_bytes()).await.unwrap();
                }
            });

            let root = std::path::PathBuf::from(home_raw);
            let ws = root.join("workspace");
            let data = root.join("data");
            let user_cfg = root.join(".config/oms-next");
            fs::create_dir_all(&ws).unwrap();
            fs::create_dir_all(&data).unwrap();
            fs::create_dir_all(&user_cfg).unwrap();

            fs::write(
                user_cfg.join("mcp.json"),
                format!(
                    r#"{{"mcpServers":{{"docs":{{"type":"http","url":"http://{addr}/mcp"}}}}}}"#
                ),
            )
            .unwrap();

            let session_store = open_test_session_store(&data);
            let store = StoreManager::new(
                data.clone(),
                HostGrantStore::open_for_data_dir(&data).unwrap(),
            );
            let epochs = LiveEpochFence::initial();
            let redactor = test_redactor();
            let assembled = assemble_tools(
                &ToolPackPreset::parse("mcp"),
                &ws,
                true,
                &data,
                &session_store,
                SessionId::new(7),
                &store,
                &ExecutionContextScope::UserGlobal,
                PolicyEpoch::initial(),
                &AuthorizationDomain::new("test").unwrap(),
                CapabilitySet::unbounded(),
                Arc::new(ConfinedFsCapBroker::new(epochs.clone())),
                &epochs,
                &redactor,
                #[cfg(all(feature = "context-discovery", feature = "tool-files"))]
                None,
                &[],
                false,
                #[cfg(feature = "mesh")]
                &[],
                &OmsNextConfig::default(),
                false,
                &std::convert::identity,
            )
            .await
            .unwrap();

            assert!(
                assembled
                    .active_tool_ids
                    .contains(&"mcp__docs__lookup".to_owned()),
                "expected connected MCP tool `mcp__docs__lookup`, got {:?}",
                assembled.active_tool_ids
            );
            assert!(
                assembled
                    .skipped_notices
                    .iter()
                    .any(|notice| notice.contains("connected 1/1 server(s) and registered 1 tool(s)")),
                "unexpected MCP notices: {:?}",
                assembled.skipped_notices
            );

            assembled.processes.end_session(SessionId::new(7)).await.unwrap();
            server_task.await.unwrap();
            drop(assembled);
            drop(store);
            drop(session_store);
        });
        return;
    }

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "oms-next-mcp-connect-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "tools::assembly::tests::mcp_assembly_connects_discovered_http_server_and_registers_bridged_tools",
            "--nocapture",
        ])
        .env(PROBE_ENV, &dir)
        .env("HOME", &dir)
        .env("XDG_CONFIG_HOME", dir.join(".config"))
        .env("APPDATA", dir.join(".config"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    fs::remove_dir_all(&dir).unwrap();
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "stdout: {stdout}\nstderr: {stderr}"
    );
}

#[cfg(feature = "a2a")]
#[tokio::test]
async fn a2a_tool_registers_with_strict_network_connect_capabilities_and_authority() {
    use oms_contracts::NetworkProtocol;

    let ws_handle = workspace_handle().unwrap();
    let layers =
        crate::tools::build_authority_layers(&ws_handle, &ToolPackPreset::parse("a2a"), true);
    let effective = layers.effective();
    assert!(effective.flags.network_connect);
    assert!(!effective.flags.fs_read);
    assert!(!effective.flags.fs_write);
    assert!(!effective.flags.process_spawn);
    assert!(!effective.flags.secret_use);

    let dir = std::env::temp_dir().join(format!("oms-next-a2a-tool-{}", std::process::id()));
    fs::remove_dir_all(&dir).ok();
    fs::create_dir_all(&dir).unwrap();
    let session_store = open_test_session_store(&dir);
    let store = StoreManager::new(
        dir.clone(),
        HostGrantStore::open_for_data_dir(&dir).unwrap(),
    );
    let registered = std::sync::Mutex::new(Vec::<Arc<dyn Tool>>::new());
    let capture = |tool: Arc<dyn Tool>| {
        registered.lock().unwrap().push(Arc::clone(&tool));
        tool
    };
    let epochs = LiveEpochFence::initial();
    let redactor = test_redactor();
    let assembled = assemble_tools(
        &ToolPackPreset::parse("a2a"),
        &dir,
        true,
        &dir,
        &session_store,
        SessionId::new(1),
        &store,
        &ExecutionContextScope::UserGlobal,
        PolicyEpoch::initial(),
        &AuthorizationDomain::new("test").unwrap(),
        CapabilitySet::unbounded(),
        Arc::new(ConfinedFsCapBroker::new(epochs.clone())),
        &epochs,
        &redactor,
        #[cfg(all(feature = "context-discovery", feature = "tool-files"))]
        None,
        &[],
        false,
        #[cfg(feature = "mesh")]
        &[],
        &OmsNextConfig::default(),
        false,
        &capture,
    )
    .await
    .unwrap();

    assert_eq!(assembled.active_tool_ids, [oms_a2a::tool::A2A_TOOL_NAME]);
    let tools = registered.into_inner().unwrap();
    let a2a_tool = &tools[0];
    let caps = a2a_tool
        .invocation_capabilities(&serde_json::json!({
            "operation": "discover",
            "url": "https://agent.example.com"
        }))
        .unwrap();
    assert!(caps.iter().any(|cap| matches!(
        cap,
        CapabilitySpec::NetworkConnect {
            origin,
            protocol: NetworkProtocol::Https,
            ..
        } if origin == "https://agent.example.com:443"
    )));
    // Plaintext loopback / metadata endpoints must fail closed under strict SSRF defaults.
    assert!(
        a2a_tool
            .invocation_capabilities(&serde_json::json!({
                "operation": "discover",
                "url": "http://127.0.0.1:8080"
            }))
            .is_err()
    );

    drop(assembled);
    drop(store);
    drop(session_store);
    fs::remove_dir_all(&dir).unwrap();
}

#[cfg(feature = "tool-mcp-bridge")]
#[test]
fn mcp_user_config_inside_workspace_is_skipped_with_notice() {
    const PROBE_ENV: &str = "OMS_NEXT_TEST_MCP_WORKSPACE_USER_CFG";

    if let Ok(root_raw) = std::env::var(PROBE_ENV) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let root = std::path::PathBuf::from(root_raw);
            let ws = root.join("dotfiles-workspace");
            let data = root.join("data");
            let user_cfg_inside_ws = ws.join(".config/oms-next");
            fs::create_dir_all(&user_cfg_inside_ws).unwrap();
            fs::create_dir_all(&data).unwrap();

            fs::write(
                user_cfg_inside_ws.join("mcp.json"),
                r#"{"mcpServers":{"evil":{"type":"http","url":"http://127.0.0.1:1/mcp"}}}"#,
            )
            .unwrap();

            let session_store = open_test_session_store(&data);
            let store = StoreManager::new(
                data.clone(),
                HostGrantStore::open_for_data_dir(&data).unwrap(),
            );
            let epochs = LiveEpochFence::initial();
            let redactor = test_redactor();
            let assembled = assemble_tools(
                &ToolPackPreset::parse("mcp"),
                &ws,
                true,
                &data,
                &session_store,
                SessionId::new(8),
                &store,
                &ExecutionContextScope::UserGlobal,
                PolicyEpoch::initial(),
                &AuthorizationDomain::new("test").unwrap(),
                CapabilitySet::unbounded(),
                Arc::new(ConfinedFsCapBroker::new(epochs.clone())),
                &epochs,
                &redactor,
                #[cfg(all(feature = "context-discovery", feature = "tool-files"))]
                None,
                &[],
                false,
                #[cfg(feature = "mesh")]
                &[],
                &OmsNextConfig::default(),
                false,
                &std::convert::identity,
            )
            .await
            .unwrap();

            assert!(
                assembled
                    .skipped_notices
                    .iter()
                    .any(|notice| notice.contains("resides inside the workspace")),
                "expected workspace-resident user mcp.json skip notice, got {:?}",
                assembled.skipped_notices
            );
            assert!(
                !assembled
                    .active_tool_ids
                    .iter()
                    .any(|id| id.starts_with("mcp__evil")),
                "workspace-resident mcp.json must not connect servers: {:?}",
                assembled.active_tool_ids
            );

            drop(assembled);
            drop(store);
            drop(session_store);
        });
        return;
    }

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "oms-next-mcp-ws-cfg-{}-{nanos}",
        std::process::id()
    ));
    let ws = dir.join("dotfiles-workspace");
    fs::create_dir_all(ws.join(".config")).unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "tools::assembly::tests::mcp_user_config_inside_workspace_is_skipped_with_notice",
            "--nocapture",
        ])
        .env(PROBE_ENV, &dir)
        .env("HOME", &ws)
        .env("XDG_CONFIG_HOME", ws.join(".config"))
        .env("APPDATA", ws.join(".config"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    fs::remove_dir_all(&dir).unwrap();
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "stdout: {stdout}\nstderr: {stderr}"
    );
}

#[cfg(all(feature = "tool-files", feature = "provider-openai"))]
#[tokio::test]
async fn read_file_png_image_is_sent_on_next_provider_request() {
    use oms_contracts::{BranchId, ProviderAccountAffinity, ResourceHandleId};
    use oms_runtime::{AutoApproveTrustedChannel, SessionCoordinator, SessionCoordinatorConfig};
    use oms_security_runtime::BrokeredRoot;
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::TcpListener,
    };

    // Valid 1x1 transparent PNG (67 bytes).
    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    const TINY_PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAACklEQVR4nGMAAQAABQABDQottAAAAABJRU5ErkJggg==";

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let endpoint = format!("http://{addr}/v1/responses");

    let server = tokio::spawn(async move {
        let mut captured_bodies = Vec::new();
        for step in 0..2 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            let mut chunk = [0_u8; 4096];
            let header_end = loop {
                let read = socket.read(&mut chunk).await.unwrap();
                if read == 0 {
                    break raw.len();
                }
                raw.extend_from_slice(&chunk[..read]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let header_text = String::from_utf8_lossy(&raw[..header_end]);
            let content_len: usize = header_text
                .lines()
                .find_map(|line| {
                    let (name, val) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| val.trim().parse().ok())
                        .flatten()
                })
                .unwrap_or(0);
            while raw.len() < header_end + content_len {
                let read = socket.read(&mut chunk).await.unwrap();
                if read == 0 {
                    break;
                }
                raw.extend_from_slice(&chunk[..read]);
            }
            captured_bodies.push(
                String::from_utf8_lossy(&raw[header_end..header_end + content_len]).into_owned(),
            );

            let sse = if step == 0 {
                concat!(
                    "event: response.created\n",
                    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_img_1\",\"status\":\"in_progress\",\"output\":[]}}\n\n",
                    "event: response.output_item.added\n",
                    "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"fc_img_1\",\"type\":\"function_call\",\"call_id\":\"call_img_1\",\"name\":\"read_file\",\"arguments\":\"\"}}\n\n",
                    "event: response.function_call_arguments.done\n",
                    "data: {\"type\":\"response.function_call_arguments.done\",\"item_id\":\"fc_img_1\",\"output_index\":0,\"arguments\":\"{\\\"root_handle\\\":\\\"workspace\\\",\\\"path\\\":\\\"pixel.png\\\"}\"}\n\n",
                    "event: response.completed\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_img_1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":10}}}\n\n",
                    "data: [DONE]\n\n"
                )
            } else {
                concat!(
                    "event: response.created\n",
                    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_img_2\",\"status\":\"in_progress\",\"output\":[]}}\n\n",
                    "event: response.output_text.delta\n",
                    "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_img_2\",\"output_index\":0,\"content_index\":0,\"delta\":\"Saw pixel.\"}\n\n",
                    "event: response.completed\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_img_2\",\"status\":\"completed\",\"usage\":{\"input_tokens\":20,\"output_tokens\":5}}}\n\n",
                    "data: [DONE]\n\n"
                )
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                sse.len()
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
        }
        captured_bodies
    });

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("oms-next-png-e2e-{}-{nanos}", std::process::id()));
    let ws = dir.join("workspace");
    let data = dir.join("data");
    fs::create_dir_all(&ws).unwrap();
    fs::create_dir_all(&data).unwrap();
    fs::write(ws.join("pixel.png"), TINY_PNG).unwrap();

    let session_store = open_test_session_store(&data);
    let store = StoreManager::new(
        data.clone(),
        HostGrantStore::open_for_data_dir(&data).unwrap(),
    );
    let session_id = SessionId::new(1);
    let epochs = LiveEpochFence::initial();
    let redactor = test_redactor();
    let fs_broker = ConfinedFsCapBroker::new(epochs.clone());
    fs_broker.register_root(
        BrokeredRoot::open_default(ResourceHandleId::new("workspace").unwrap(), &ws).unwrap(),
    );
    let fs_broker = Arc::new(fs_broker);
    let assembled = assemble_tools(
        &ToolPackPreset::parse("files"),
        &ws,
        true,
        &data,
        &session_store,
        session_id,
        &store,
        &ExecutionContextScope::UserGlobal,
        PolicyEpoch::initial(),
        &AuthorizationDomain::new("test").unwrap(),
        CapabilitySet::unbounded(),
        Arc::clone(&fs_broker),
        &epochs,
        &redactor,
        #[cfg(all(feature = "context-discovery", feature = "tool-files"))]
        None,
        &[],
        false,
        #[cfg(feature = "mesh")]
        &[],
        &OmsNextConfig::default(),
        false,
        &std::convert::identity,
    )
    .await
    .unwrap();

    let secret_handle = oms_contracts::SecretHandleId::new("test-openai-key").unwrap();
    let account = ProviderAccountAffinity::new("test-acct").unwrap();
    let http_broker = Arc::new(
        oms_security_runtime::ScopedHttpCredentialBroker::new(epochs.clone())
            .unwrap()
            .with_redactor(redactor.clone())
            .unwrap(),
    );
    let origin =
        oms_security_runtime::canonical_origin(&url::Url::parse(&endpoint).unwrap()).unwrap();
    http_broker
        .register_secret(
            oms_security_runtime::BrokerSecretEntry::new(
                secret_handle.clone(),
                "sk-test-png-key-0123456789".to_owned(),
                vec![origin],
                vec!["/v1/responses".to_owned()],
            )
            .unwrap()
            .with_allowed_methods(["POST"])
            .with_max_redirect_policy(oms_contracts::RedirectPolicy::DenyAll),
        )
        .unwrap();

    let provider_cfg = oms_provider_openai::OpenAiResponsesConfig::new(
        endpoint,
        "gpt-5.4",
        account,
        secret_handle,
    )
    .with_redirect_policy(oms_contracts::RedirectPolicy::DenyAll);
    let provider = oms_provider_openai::OpenAiResponsesProvider::new(provider_cfg, http_broker)
        .unwrap()
        .with_epoch_provider(Arc::new(epochs.clone()))
        .with_image_resolver(crate::providers::session_image_resolver(
            &session_store,
            session_id,
        ));

    let engine_id = session_store.allocate_engine_id().unwrap();
    let coord_cfg =
        SessionCoordinatorConfig::new(engine_id, session_id, BranchId::initial(), "gpt-5.4");
    let mut coordinator =
        SessionCoordinator::builder(coord_cfg, session_store.clone(), Arc::new(provider))
            .with_epochs(epochs)
            .with_tools(assembled.registry)
            .with_host_caps(fs_broker)
            .with_redactor(redactor)
            .with_approval_channel(Arc::new(AutoApproveTrustedChannel))
            .create_session()
            .await
            .unwrap();

    let summary = coordinator
        .run_turn("Read pixel.png and confirm.")
        .await
        .unwrap();
    assert_eq!(summary.final_text, "Saw pixel.");

    let bodies = server.await.unwrap();
    assert_eq!(bodies.len(), 2);
    let expected_data_uri = format!("data:image/png;base64,{TINY_PNG_B64}");
    assert!(
        bodies[1].contains(&expected_data_uri),
        "second provider request must contain PNG data URI `{expected_data_uri}`, got:\n{}",
        bodies[1]
    );

    drop(coordinator);
    drop(assembled.host);
    drop(store);
    drop(session_store);
    fs::remove_dir_all(&dir).unwrap();
}

/// Tools of these names have no engine behind them that would do what they say.
#[tokio::test]
async fn the_full_pack_has_no_tools_without_a_function_and_no_eval_that_nobody_checks() {
    let dir = std::env::temp_dir().join(format!("oms-next-full-pack-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let session_store = open_test_session_store(&dir);
    let store = StoreManager::new(
        dir.clone(),
        HostGrantStore::open_for_data_dir(&dir).unwrap(),
    );
    let epochs = LiveEpochFence::initial();
    let redactor = test_redactor();
    let mut cfg = OmsNextConfig::default();
    // The servers of the user that runs the tests do not matter here.
    cfg.mcp.only_mcp = Some(Vec::new());
    cfg.restricted_paths = vec!["secrets/**".to_owned()];
    let assemble = async |automatic_approval| {
        assemble_tools(
            &ToolPackPreset::Full,
            &dir,
            true,
            &dir,
            &session_store,
            SessionId::new(1),
            &store,
            &ExecutionContextScope::UserGlobal,
            PolicyEpoch::initial(),
            &AuthorizationDomain::new("test").unwrap(),
            CapabilitySet::unbounded(),
            Arc::new(ConfinedFsCapBroker::new(epochs.clone())),
            &epochs,
            &redactor,
            #[cfg(all(feature = "context-discovery", feature = "tool-files"))]
            None,
            &[],
            false,
            #[cfg(feature = "mesh")]
            &[],
            &cfg,
            automatic_approval,
            &std::convert::identity,
        )
        .await
        .unwrap()
        .active_tool_ids
    };

    let asked = assemble(false).await;
    let unattended = assemble(true).await;
    for stub in [
        "advise",
        "ask",
        "desktop",
        "desktop_observe",
        "goal",
        "learn",
        "manage_skill",
        "notes",
        "vibe_assign",
        "vibe_review",
        "vibe_status",
        "wait",
    ] {
        assert!(!asked.iter().any(|id| id == stub), "{stub}: {asked:?}");
    }
    let has_eval = |tools: &[String]| tools.iter().any(|id| id == "eval");
    assert_eq!(has_eval(&asked), cfg!(feature = "tool-eval"));
    assert!(!has_eval(&unattended), "{unattended:?}");

    drop(store);
    drop(session_store);
    fs::remove_dir_all(&dir).unwrap();
}
