//! Unit and live-session tests for the headless JSON-line RPC frontend.

use super::*;

fn sample_session_meta() -> Arc<RpcSessionMeta> {
    Arc::new(RpcSessionMeta {
        session_id: SessionId::new(1),
        branch_id: AtomicU64::new(1),
        lease_epoch: AtomicU64::new(1),
        cancel_slot: StdMutex::new(None),
        follow_ups: StdMutex::new(VecDeque::new()),
        last_run_id: AtomicU64::new(0),
        last_turn_id: AtomicU64::new(0),
        retry_attempts: AtomicU32::new(0),
        mode: StdMutex::new(RpcExecutionMode::Default),
        model: StdMutex::new("test-model".to_owned()),
        effort: StdMutex::new(EffortPolicy::Auto),
        active_preset: StdMutex::new(None),
        label: StdMutex::new(None),
        pinned: AtomicBool::new(false),
        todos: StdMutex::new(Vec::new()),
    })
}

#[test]
fn rpc_cancel_slot_guard_clears_streaming_state_on_drop() {
    let meta = sample_session_meta();
    assert!(!meta.is_streaming());
    let (tx, _rx) = CancelSignal::channel();
    *meta.cancel_slot.lock().unwrap() = Some(tx);
    let guard = CancelSlotGuard {
        meta: Arc::clone(&meta),
    };
    assert!(meta.is_streaming());
    drop(guard);
    assert!(!meta.is_streaming());
}

#[test]
fn rpc_pop_follow_up_or_clear_streaming_drains_fifo_and_clears_slot_atomically() {
    let meta = sample_session_meta();
    let (tx, _rx) = CancelSignal::channel();
    *meta.cancel_slot.lock().unwrap() = Some(tx);

    assert_eq!(meta.enqueue_follow_up("first follow-up").unwrap(), 1);
    let streamed =
        meta.try_enqueue_streaming_prompt(Some(StreamingBehavior::FollowUp), "second follow-up");
    assert_eq!(streamed.unwrap(), Some(2));
    assert!(meta.is_streaming());

    assert_eq!(
        meta.pop_follow_up_or_clear_streaming().as_deref(),
        Some("first follow-up")
    );
    assert!(meta.is_streaming());
    assert_eq!(
        meta.pop_follow_up_or_clear_streaming().as_deref(),
        Some("second follow-up")
    );
    assert!(meta.is_streaming());
    assert_eq!(meta.pop_follow_up_or_clear_streaming(), None);
    assert!(!meta.is_streaming());
    let idle = meta.try_enqueue_streaming_prompt(Some(StreamingBehavior::FollowUp), "after idle");
    assert_eq!(idle.unwrap(), None);
}

#[cfg(feature = "provider-ollama")]
mod live_ollama_tests {
    use std::sync::atomic::AtomicUsize;

    use oms_frontend_rpc::{
        ConfigGetParams, FollowUpParams, ModeSetParams, NotesAddParams, NotesClearParams,
        NotesListParams, NotesRemoveParams, PromptParams, RpcExecutionMode, RpcRequest,
        RpcRequestId, RpcTodoItem, RpcTodoStatus, SessionBranchParams, SessionDeleteParams,
        SessionInfoParams, SessionLabelParams, SessionListParams, SessionNewParams,
        SessionPinParams, StreamingBehavior, TodoClearParams, TodoItemId, TodoListParams,
        TodoSetParams, TodoUpdateParams,
    };
    use serde_json::{Value, json};
    use tokio::{
        io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader, duplex},
        net::TcpListener,
        sync::Notify,
    };

    use super::*;
    use crate::{
        config::{MemoryBackendChoice, ObserverChoice, ToolPackPreset},
        mesh_options::MeshOptions,
        providers::Routing,
    };

    fn req_id(num: u32) -> RpcRequestId {
        RpcRequestId::new(format!("req-{num}")).unwrap()
    }

    fn launch_opts(dir: &std::path::Path, endpoint: &str) -> RuntimeLaunchOptions {
        let workspace = dir.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        RuntimeLaunchOptions {
            workspace,
            data_dir: dir.join("data"),
            explicit_data_dir: true,
            session_id: None,
            branch_id: None,
            require_existing_session: false,
            provider_override: Some("ollama".to_owned()),
            model_override: Some("test-model".to_owned()),
            endpoint_override: Some(endpoint.to_owned()),
            thinking_effort_override: None,
            routing: Routing::default(),
            tools_override: Some(ToolPackPreset::None),
            memory_override: Some(MemoryBackendChoice::Off),
            observer_override: Some(ObserverChoice::Off),
            mode_override: None,
            goal_override: None,
            auto_approve: false,
            approval_mode_override: None,
            explicit_store_modules: Vec::new(),
            oms_agent_dir: None,
            context_home_dir: None,
            mesh: MeshOptions::default(),
        }
    }

    async fn read_rpc_response_for(
        reader: &mut tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
        expected_id: &str,
    ) -> Value {
        loop {
            let line = reader
                .next_line()
                .await
                .unwrap()
                .expect("RPC server closed stream before sending expected response");
            let parsed: Value = serde_json::from_str(&line).unwrap();
            if parsed.get("type").and_then(Value::as_str) == Some("response")
                && parsed.get("id").and_then(Value::as_str) == Some(expected_id)
            {
                return parsed;
            }
        }
    }

    async fn send_rpc_request(writer: &mut tokio::io::DuplexStream, req: RpcRequest) {
        let line = format!("{}\n", serde_json::to_string(&req.into_frame()).unwrap());
        writer.write_all(line.as_bytes()).await.unwrap();
    }

    async fn spawn_gated_mock_ollama(
        first_seen: Arc<Notify>,
        release_first: Arc<Notify>,
        recorded_user_prompts: Arc<StdMutex<Vec<String>>>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let counter = Arc::new(AtomicUsize::new(0));
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let idx = counter.fetch_add(1, Ordering::AcqRel);
                let first_seen = Arc::clone(&first_seen);
                let release_first = Arc::clone(&release_first);
                let recorded = Arc::clone(&recorded_user_prompts);
                tokio::spawn(async move {
                    let mut reader = BufReader::new(stream);
                    let mut content_length = 0usize;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        if line.trim().is_empty() {
                            break;
                        }
                        if let Some((name, value)) = line.split_once(':') {
                            if name.eq_ignore_ascii_case("content-length") {
                                content_length = value.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    let mut body_bytes = vec![0u8; content_length];
                    if reader.read_exact(&mut body_bytes).await.is_err() {
                        return;
                    }
                    let payload: Value =
                        serde_json::from_slice(&body_bytes).unwrap_or_else(|_| json!({}));
                    let last_user = payload["messages"]
                        .as_array()
                        .and_then(|msgs| {
                            msgs.iter().rev().find_map(|msg| {
                                (msg["role"].as_str() == Some("user"))
                                    .then(|| msg["content"].as_str().unwrap_or("").to_owned())
                            })
                        })
                        .unwrap_or_default();
                    recorded
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(last_user.clone());

                    if idx == 0 {
                        first_seen.notify_one();
                        release_first.notified().await;
                    }

                    let reply = format!("ack-{}: {last_user}", idx + 1);
                    let chunk = json!({
                        "model": "test-model",
                        "message": { "role": "assistant", "content": reply },
                        "done": false,
                    });
                    let end = json!({
                        "model": "test-model",
                        "message": { "role": "assistant", "content": "" },
                        "done": true,
                        "done_reason": "stop",
                        "prompt_eval_count": 12,
                        "eval_count": 6,
                    });
                    let ndjson = format!("{chunk}\n{end}\n");
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ndjson}",
                        ndjson.len()
                    );
                    let mut stream = reader.into_inner();
                    stream.write_all(response.as_bytes()).await.unwrap();
                    stream.shutdown().await.unwrap();
                });
            }
        });
        (endpoint, task)
    }

    #[tokio::test]
    async fn live_rpc_server_serves_session_lifecycle_notes_todos_and_config_over_json_lines() {
        let dir = std::env::temp_dir().join(format!("oms-rpc-live-{}", std::process::id()));
        let host = Arc::new(LiveRpcHost::new(
            OmsNextConfig::default(),
            None,
            launch_opts(&dir, "http://127.0.0.1:1"),
        ));
        let server = RpcServer::new(Arc::clone(&host));

        let (client_in, server_in) = duplex(16 * 1024);
        let (server_out, client_out) = duplex(16 * 1024);
        let serve_task = tokio::spawn(async move {
            server
                .serve(BufReader::new(server_in), server_out)
                .await
                .unwrap();
        });

        let requests = [
            RpcRequest::new(req_id(1), "rpc.hello", json!({"client_name": "test"})),
            RpcRequest::with_typed_params(
                req_id(2),
                "session.new",
                &SessionNewParams {
                    parent_session_id: None,
                    model: None,
                    label: Some("demo".to_owned()),
                },
            )
            .unwrap(),
            RpcRequest::with_typed_params(req_id(3), "session.info", &SessionInfoParams::default())
                .unwrap(),
            RpcRequest::with_typed_params(
                req_id(4),
                "session.label",
                &SessionLabelParams {
                    session_id: None,
                    entry_id: None,
                    label: Some("renamed".to_owned()),
                },
            )
            .unwrap(),
            RpcRequest::with_typed_params(
                req_id(5),
                "session.pin",
                &SessionPinParams {
                    session_id: None,
                    pinned: true,
                },
            )
            .unwrap(),
            RpcRequest::with_typed_params(
                req_id(6),
                "notes.add",
                &NotesAddParams {
                    session_id: None,
                    id: oms_contracts::SessionNoteId::new("n1").unwrap(),
                    body: "keep invariant intact".to_owned(),
                    pinned: true,
                },
            )
            .unwrap(),
            RpcRequest::with_typed_params(req_id(7), "notes.list", &NotesListParams::default())
                .unwrap(),
            RpcRequest::with_typed_params(
                req_id(8),
                "notes.clear",
                &NotesClearParams {
                    session_id: None,
                    include_pinned: false,
                },
            )
            .unwrap(),
            RpcRequest::with_typed_params(
                req_id(9),
                "notes.remove",
                &NotesRemoveParams {
                    session_id: None,
                    id: oms_contracts::SessionNoteId::new("n1").unwrap(),
                },
            )
            .unwrap(),
            RpcRequest::with_typed_params(
                req_id(10),
                "todo.set",
                &TodoSetParams {
                    session_id: None,
                    items: vec![RpcTodoItem {
                        id: TodoItemId::new("t1").unwrap(),
                        title: "Verify RPC".to_owned(),
                        status: RpcTodoStatus::Pending,
                        details: None,
                    }],
                },
            )
            .unwrap(),
            RpcRequest::with_typed_params(
                req_id(11),
                "todo.update",
                &TodoUpdateParams {
                    session_id: None,
                    id: TodoItemId::new("t1").unwrap(),
                    status: RpcTodoStatus::Completed,
                    title: None,
                },
            )
            .unwrap(),
            RpcRequest::with_typed_params(req_id(12), "todo.list", &TodoListParams::default())
                .unwrap(),
            RpcRequest::with_typed_params(req_id(13), "todo.clear", &TodoClearParams::default())
                .unwrap(),
            RpcRequest::with_typed_params(
                req_id(14),
                "config.get",
                &ConfigGetParams {
                    key: Some("mode".to_owned()),
                },
            )
            .unwrap(),
            RpcRequest::with_typed_params(
                req_id(15),
                "mode.set",
                &ModeSetParams {
                    session_id: None,
                    mode: RpcExecutionMode::Plan,
                },
            )
            .unwrap(),
            RpcRequest::with_typed_params(
                req_id(16),
                "session.list",
                &SessionListParams {
                    limit: Some(10),
                    pinned_only: false,
                },
            )
            .unwrap(),
            RpcRequest::with_typed_params(
                req_id(17),
                "session.delete",
                &SessionDeleteParams {
                    session_id: SessionId::new(1),
                },
            )
            .unwrap(),
        ];

        let mut writer = client_in;
        let mut reader = BufReader::new(client_out).lines();
        for req in &requests {
            let line = format!(
                "{}\n",
                serde_json::to_string(&req.clone().into_frame()).unwrap()
            );
            writer.write_all(line.as_bytes()).await.unwrap();
            let resp_line = reader.next_line().await.unwrap().unwrap();
            let parsed: Value = serde_json::from_str(&resp_line).unwrap();
            assert_eq!(
                parsed["ok"], true,
                "failed request {}: {parsed}",
                req.method
            );
        }

        // Branching an empty or deleted session returns a structured RPC error rather than crashing.
        let empty_branch = RpcRequest::with_typed_params(
            req_id(18),
            "session.branch",
            &SessionBranchParams::default(),
        )
        .unwrap();
        send_rpc_request(&mut writer, empty_branch).await;
        let resp_line = reader.next_line().await.unwrap().unwrap();
        let parsed: Value = serde_json::from_str(&resp_line).unwrap();
        assert_eq!(parsed["ok"], false, "expected structured error: {parsed}");

        drop(writer);
        serve_task.await.unwrap();
        host.shutdown_all().await;
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn live_rpc_session_drains_and_executes_queued_follow_up_prompts_in_order() {
        let dir = std::env::temp_dir().join(format!("oms-rpc-followup-{}", std::process::id()));
        let first_seen = Arc::new(Notify::new());
        let release_first = Arc::new(Notify::new());
        let recorded = Arc::new(StdMutex::new(Vec::<String>::new()));
        let (endpoint, mock_task) = spawn_gated_mock_ollama(
            Arc::clone(&first_seen),
            Arc::clone(&release_first),
            Arc::clone(&recorded),
        )
        .await;

        let host = Arc::new(LiveRpcHost::new(
            OmsNextConfig::default(),
            None,
            launch_opts(&dir, &endpoint),
        ));
        let server = RpcServer::new(Arc::clone(&host));

        let (mut writer, server_in) = duplex(64 * 1024);
        let (server_out, client_out) = duplex(64 * 1024);
        let serve_task = tokio::spawn(async move {
            server
                .serve(BufReader::new(server_in), server_out)
                .await
                .unwrap();
        });
        let mut reader = BufReader::new(client_out).lines();

        send_rpc_request(
            &mut writer,
            RpcRequest::with_typed_params(
                req_id(1),
                "session.new",
                &SessionNewParams {
                    parent_session_id: None,
                    model: None,
                    label: Some("follow-up-drain".to_owned()),
                },
            )
            .unwrap(),
        )
        .await;
        let new_resp = read_rpc_response_for(&mut reader, "req-1").await;
        assert_eq!(new_resp["ok"], true, "{new_resp}");

        // Launch turn #1, which blocks on the mock Ollama server until `release_first` fires.
        send_rpc_request(
            &mut writer,
            RpcRequest::with_typed_params(
                req_id(2),
                "prompt",
                &PromptParams {
                    session_id: None,
                    text: "first turn".to_owned(),
                    streaming_behavior: None,
                    attachments: Vec::new(),
                },
            )
            .unwrap(),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(10), first_seen.notified())
            .await
            .expect("first turn should reach the provider");

        // While turn #1 is actively streaming, queue one `follow_up` and one streaming `prompt`.
        send_rpc_request(
            &mut writer,
            RpcRequest::with_typed_params(
                req_id(3),
                "follow_up",
                &FollowUpParams {
                    session_id: None,
                    text: "second follow-up".to_owned(),
                },
            )
            .unwrap(),
        )
        .await;
        let fu_resp = read_rpc_response_for(&mut reader, "req-3").await;
        assert_eq!(fu_resp["ok"], true, "{fu_resp}");
        assert_eq!(fu_resp["result"]["queued"], true, "{fu_resp}");
        assert_eq!(fu_resp["result"]["queue_len"], 1, "{fu_resp}");

        send_rpc_request(
            &mut writer,
            RpcRequest::with_typed_params(
                req_id(4),
                "prompt",
                &PromptParams {
                    session_id: None,
                    text: "third streamed follow-up".to_owned(),
                    streaming_behavior: Some(StreamingBehavior::FollowUp),
                    attachments: Vec::new(),
                },
            )
            .unwrap(),
        )
        .await;
        let streamed_fu_resp = read_rpc_response_for(&mut reader, "req-4").await;
        assert_eq!(streamed_fu_resp["ok"], true, "{streamed_fu_resp}");
        assert_eq!(
            streamed_fu_resp["result"]["queued"], true,
            "{streamed_fu_resp}"
        );

        // Release turn #1; the live turn loop must drain both queued follow-ups in FIFO order.
        release_first.notify_one();
        let prompt_resp = tokio::time::timeout(
            Duration::from_secs(15),
            read_rpc_response_for(&mut reader, "req-2"),
        )
        .await
        .expect("primary prompt plus follow-up drain should complete");
        assert_eq!(prompt_resp["ok"], true, "{prompt_resp}");

        send_rpc_request(
            &mut writer,
            RpcRequest::with_typed_params(req_id(5), "session.info", &SessionInfoParams::default())
                .unwrap(),
        )
        .await;
        let info_resp = read_rpc_response_for(&mut reader, "req-5").await;
        assert_eq!(info_resp["ok"], true, "{info_resp}");
        assert_eq!(info_resp["result"]["is_streaming"], false, "{info_resp}");
        assert_eq!(info_resp["result"]["queued_follow_ups"], 0, "{info_resp}");
        assert!(
            info_resp["result"]["message_count"].as_u64().unwrap_or(0) >= 6,
            "expected user+assistant messages for all three turns: {info_resp}"
        );

        let seen_prompts = recorded
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert_eq!(
            seen_prompts,
            vec![
                "first turn".to_owned(),
                "second follow-up".to_owned(),
                "third streamed follow-up".to_owned(),
            ]
        );

        drop(writer);
        serve_task.await.unwrap();
        mock_task.abort();
        host.shutdown_all().await;
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn changes_at_once_build_on_each_other_and_keep_the_waiting_follow_up() {
        let dir = std::env::temp_dir().join(format!("oms-rpc-changes-{}", std::process::id()));
        let first_seen = Arc::new(Notify::new());
        let recorded = Arc::new(StdMutex::new(Vec::<String>::new()));
        let (endpoint, mock_task) = spawn_gated_mock_ollama(
            Arc::clone(&first_seen),
            Arc::new(Notify::new()),
            Arc::clone(&recorded),
        )
        .await;
        let host = Arc::new(LiveRpcHost::new(
            OmsNextConfig::default(),
            None,
            launch_opts(&dir, &endpoint),
        ));
        let server = RpcServer::new(Arc::clone(&host));
        let (mut writer, server_in) = duplex(64 * 1024);
        let (server_out, client_out) = duplex(64 * 1024);
        let serve_task = tokio::spawn(async move {
            server
                .serve(BufReader::new(server_in), server_out)
                .await
                .unwrap();
        });
        let mut reader = BufReader::new(client_out).lines();
        let mut send = async |id, method: &str, params| {
            send_rpc_request(&mut writer, RpcRequest::new(req_id(id), method, params)).await;
        };

        send(1, "session.new", json!({})).await;
        read_rpc_response_for(&mut reader, "req-1").await;
        // Behind no turn, a follow-up would wait for a prompt that may never come.
        send(2, "follow_up", json!({"text": "too early"})).await;
        let idle = read_rpc_response_for(&mut reader, "req-2").await;
        assert_eq!(idle["ok"], false, "{idle}");

        send(3, "prompt", json!({"text": "first"})).await;
        tokio::time::timeout(Duration::from_secs(10), first_seen.notified())
            .await
            .unwrap();
        send(4, "steer", json!({"text": "not possible"})).await;
        let steered = read_rpc_response_for(&mut reader, "req-4").await;
        assert_eq!(steered["ok"], false, "{steered}");
        send(5, "follow_up", json!({"text": "waiting"})).await;
        let queued = read_rpc_response_for(&mut reader, "req-5").await;
        assert_eq!(queued["result"]["queue_len"], 1, "{queued}");

        send(6, "mode.set", json!({"mode": RpcExecutionMode::Plan})).await;
        send(7, "model.set", json!({"model_id": "second-model"})).await;
        let mut answers = BTreeMap::new();
        while !(answers.contains_key("req-6") && answers.contains_key("req-7")) {
            let line = reader.next_line().await.unwrap().unwrap();
            let frame: Value = serde_json::from_str(&line).unwrap();
            if let Some(id) = frame["id"].as_str().filter(|_| frame["type"] == "response") {
                answers.insert(id.to_owned(), frame.clone());
            }
        }
        assert_eq!(answers["req-6"]["ok"], true, "{answers:?}");
        assert_eq!(answers["req-7"]["ok"], true, "{answers:?}");

        send(8, "session.info", json!({})).await;
        let info = read_rpc_response_for(&mut reader, "req-8").await;
        assert_eq!(info["result"]["mode"], json!(RpcExecutionMode::Plan));
        assert_eq!(info["result"]["model"], "second-model", "{info}");
        assert_eq!(info["result"]["queued_follow_ups"], 1, "{info}");

        send(9, "prompt", json!({"text": "second"})).await;
        let answer = read_rpc_response_for(&mut reader, "req-9").await;
        assert_eq!(answer["ok"], true, "{answer}");
        assert_eq!(*recorded.lock().unwrap(), ["first", "second", "waiting"]);

        drop(writer);
        serve_task.await.unwrap();
        mock_task.abort();
        host.shutdown_all().await;
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
