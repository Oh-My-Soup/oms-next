//! Unit tests for `ActiveRuntimeStack` lifecycle, observer teardown, and context-discovery wiring.

use std::fs;

use super::*;
use crate::{
    config::{MemoryBackendChoice, ObserverChoice, ToolPackPreset},
    mesh_options::MeshOptions,
};

async fn build(cfg: &OmsNextConfig, opts: &RuntimeLaunchOptions) -> ActiveRuntimeStack {
    let keeper = MeshKeeper::default();
    let role = StackRole::Main(&keeper, Client::SingleTurn);
    let approvals = Arc::new(AutoApproveTrustedChannel);
    build_runtime_stack(cfg, opts, approvals, None, None, role)
        .await
        .unwrap()
}

fn observed_session(
    name: &str,
    observer_ws_url: &str,
) -> (PathBuf, OmsNextConfig, RuntimeLaunchOptions) {
    let dir = std::env::temp_dir().join(format!("oms-next-{name}-{}", std::process::id()));
    let workspace = dir.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let cfg = OmsNextConfig {
        observer_ws_url: Some(observer_ws_url.to_owned()),
        ..OmsNextConfig::default()
    };
    let opts = RuntimeLaunchOptions {
        workspace,
        data_dir: dir.join("data"),
        explicit_data_dir: true,
        session_id: None,
        branch_id: None,
        require_existing_session: false,
        provider_override: Some("ollama".to_owned()),
        model_override: Some("test-model".to_owned()),
        endpoint_override: Some("http://127.0.0.1:1".to_owned()),
        thinking_effort_override: None,
        routing: Routing::default(),
        tools_override: Some(ToolPackPreset::None),
        memory_override: Some(MemoryBackendChoice::Off),
        observer_override: Some(ObserverChoice::Observational),
        mode_override: None,
        goal_override: None,
        goal_budget: GoalLaunchBudget::default(),
        auto_approve: false,
        approval_mode_override: None,
        explicit_store_modules: Vec::new(),
        oms_agent_dir: None,
        context_home_dir: Some(dir.join("home")),
        mesh: MeshOptions::default(),
    };
    (dir, cfg, opts)
}

#[tokio::test]
async fn observer_losses_are_reported_if_another_step_fails() {
    let (dir, cfg, opts) = observed_session("shutdown", "ws://127.0.0.1:1");
    let mut stack = build(&cfg, &opts).await;
    stack.coordinator.run_turn("hello").await.unwrap_err();
    // The report cannot be saved below a file.
    let file = dir.join("file");
    fs::write(&file, "").unwrap();
    stack.data_dir = file.join("data");

    let notices = stack.close().await.notices();
    assert_eq!(notices.len(), 2, "{notices:?}");
    assert!(notices[0].contains("failed saving"), "{notices:?}");
    assert!(notices[1].contains("not acknowledged"), "{notices:?}");
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn observer_losses_are_known_before_the_tools_are_stopped() {
    use std::{
        future::{Future as _, poll_fn},
        pin::pin,
        task::Poll,
    };

    let (dir, cfg, opts) = observed_session("partial", "ws://127.0.0.1:1");
    let mut stack = build(&cfg, &opts).await;
    stack.coordinator.run_turn("hello").await.unwrap_err();

    // The report is saved right after the flush. Stop waiting as soon as the file exists, which
    // is what the limit does if a tool does not end.
    let saved = stack.data_dir.join("observer-losses.json");
    let mut report = ShutdownReport::default();
    {
        let mut shutdown = pin!(stack.shut_down(&mut report));
        poll_fn(|cx| {
            let ended = shutdown.as_mut().poll(cx).is_ready();
            if ended || saved.exists() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }
    assert!(report.observer_losses.is_some());
    // Windows cannot delete files that are open.
    drop(stack);
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn wss_observer_address_leaves_the_observer_off_with_a_notice() {
    let (dir, cfg, opts) = observed_session("wss", "wss://127.0.0.1:1");
    let stack = build(&cfg, &opts).await;

    assert_eq!(stack.observer_label, "off (wss:// not supported)");
    assert!(stack.observer_losses().is_none());
    assert!(
        stack
            .skipped_notices
            .iter()
            .any(|notice| notice.contains("`wss://`") && notice.contains("`ws://`")),
        "{:?}",
        stack.skipped_notices
    );
    assert_eq!(stack.close().await.errors, [] as [String; 0]);
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn closing_a_runtime_stack_waits_for_background_storage_senders_to_drop() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let (dir, cfg, mut opts) = observed_session("bg-close", "ws://127.0.0.1:1");
    opts.observer_override = Some(ObserverChoice::Off);

    let (event_tx, _event_rx) = broadcast::channel::<EngineEvent>(16);
    let bg_tx = event_tx.clone();
    let keeper = MeshKeeper::default();
    let role = StackRole::Main(&keeper, Client::SingleTurn);
    let approvals = Arc::new(AutoApproveTrustedChannel);
    let stack = build_runtime_stack(&cfg, &opts, approvals, Some(event_tx), None, role)
        .await
        .unwrap();

    // Simulate a detached `collect_session_blobs` blocking task still holding a cloned
    // `SqliteSessionStore` and `event_tx` when shutdown runs.
    let bg_store = stack.coordinator.store().clone();
    let released = Arc::new(AtomicBool::new(false));
    let released_bg = Arc::clone(&released);
    let bg = tokio::task::spawn_blocking(move || {
        std::thread::sleep(Duration::from_millis(80));
        drop(bg_store);
        released_bg.store(true, Ordering::Release);
        drop(bg_tx);
    });

    assert_eq!(stack.close().await.errors, [] as [String; 0]);
    assert!(
        released.load(Ordering::Acquire),
        "teardown returned before background storage task released its SQLite handle"
    );
    bg.await.unwrap();
    fs::remove_dir_all(&dir).unwrap();
}

#[cfg(feature = "context-discovery")]
#[tokio::test]
async fn discovered_agents_md_reaches_built_provider_wire_instructions() {
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::TcpListener,
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let capture_task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut req_bytes = Vec::new();
        let mut buf = [0_u8; 4096];
        // Read headers + body based on Content-Length.
        let mut header_end = None;
        let mut content_length = 0usize;
        loop {
            let read = socket.read(&mut buf).await.unwrap();
            if read == 0 {
                break;
            }
            req_bytes.extend_from_slice(&buf[..read]);
            if header_end.is_none() {
                if let Some(pos) = req_bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                    let end = pos + 4;
                    header_end = Some(end);
                    let headers = String::from_utf8_lossy(&req_bytes[..end]);
                    for line in headers.lines() {
                        if let Some((header_name, header_val)) = line.split_once(':') {
                            if header_name.trim().eq_ignore_ascii_case("content-length") {
                                content_length = header_val.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                }
            }
            if let Some(end) = header_end {
                if req_bytes.len() >= end + content_length {
                    break;
                }
            }
        }
        let body = r#"{"model":"test-model","message":{"role":"assistant","content":"ok"},"done":true,"done_reason":"stop"}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(resp.as_bytes()).await.unwrap();
        String::from_utf8_lossy(&req_bytes).into_owned()
    });

    let (dir, cfg, mut opts) = observed_session("ctx-wire", "ws://127.0.0.1:1");
    opts.observer_override = Some(ObserverChoice::Off);
    opts.endpoint_override = Some(format!("http://{addr}"));
    let agent_dir = dir.join("isolated-agent");
    fs::create_dir_all(&agent_dir).unwrap();
    opts.oms_agent_dir = Some(agent_dir);

    let marker = "UNIQUE_AGENTS_MD_WIRE_MARKER_98765";
    fs::create_dir_all(opts.workspace.join(".git")).unwrap();
    fs::write(
        opts.workspace.join("AGENTS.md"),
        format!("# Policy\n{marker}\n"),
    )
    .unwrap();

    let mut stack = build(&cfg, &opts).await;
    let _turn = stack.coordinator.run_turn("hello").await;
    let wire_request = capture_task.await.unwrap();
    assert!(
        wire_request.contains(marker),
        "discovered AGENTS.md content must reach built provider wire request:\n{wire_request}"
    );

    assert_eq!(stack.close().await.errors, [] as [String; 0]);
    fs::remove_dir_all(&dir).unwrap();
}
