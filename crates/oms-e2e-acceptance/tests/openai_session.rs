//! Session with the real `OpenAI` provider, credential broker, SQLite store and local memory:
//! RFC-0001 v5 scenarios 11 (resume), 12 (continuation expiry) and 15 (split secret redaction).

#![forbid(unsafe_code)]
#![allow(
    clippy::indexing_slicing,
    clippy::let_underscore_must_use,
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code"
)]

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use oms_contracts::{
    ApprovalSeverity, BranchId, DeliveryState, EngineEvent, EngineId, ExecutionContextScope,
    ModuleIdentity, MountMode, PromptContribution, ProviderAccountAffinity, RedirectPolicy,
    RetentionRecord, SchedulingClass, SecretHandleId, SessionId, SpeculationClass, ToolDescriptor,
    ToolInvocation, ToolOutput,
};
use oms_memory_local::LocalMemorySystem;
use oms_provider_openai::{FixedClock, OpenAiResponsesConfig, OpenAiResponsesProvider};
use oms_runtime::{
    SessionCoordinator, SessionCoordinatorConfig, SqliteContributionResolver, ToolRegistry,
};
use oms_sdk::{MemorySystem, SdkError, Tool, ToolExecutionContext};
use oms_security_runtime::{
    BrokerSecretEntry, LiveEpochFence, ProtectedSecret, ScopedHttpCredentialBroker,
    StreamingLiteralRedactor, redact_whole,
};
use oms_storage_sqlite::SqliteSessionStore;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

struct LookupNoteTool;

#[async_trait]
impl Tool for LookupNoteTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            tool_id: "lookup_note".to_owned(),
            description: "Looks up a note by label".to_owned(),
            input_schema_json: json!({
                "type": "object",
                "properties": { "label": { "type": "string" } }
            }),
            scheduling_class: SchedulingClass::Read,
            conflict_footprint: None,
            approval_severity: ApprovalSeverity::Low,
            speculation_class: SpeculationClass::None,
            mount_mode: MountMode::TopLevel,
            required_capabilities: Vec::new(),
        }
    }

    async fn execute(
        &self,
        invocation: ToolInvocation,
        _ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, SdkError> {
        Ok(ToolOutput::text(format!(
            "done:{}",
            invocation.arguments_json
        )))
    }
}

struct NoRetrieveMemoryGuard {
    inner: Arc<LocalMemorySystem>,
    retrieve_calls: Arc<AtomicUsize>,
}

#[async_trait]
impl MemorySystem for NoRetrieveMemoryGuard {
    fn module_identity(&self) -> &ModuleIdentity {
        self.inner.module_identity()
    }

    async fn retrieve_contributions(
        &self,
        session_id: SessionId,
        branch_id: BranchId,
        query: &str,
        scope: &ExecutionContextScope,
    ) -> Result<Vec<PromptContribution>, SdkError> {
        self.retrieve_calls.fetch_add(1, Ordering::SeqCst);
        self.inner
            .retrieve_contributions(session_id, branch_id, query, scope)
            .await
    }

    async fn retain_exchange(
        &self,
        record: RetentionRecord,
        payload: &[u8],
        scope: &ExecutionContextScope,
    ) -> Result<(), SdkError> {
        self.inner.retain_exchange(record, payload, scope).await
    }

    async fn delete_scope(&self, scope: &ExecutionContextScope) -> Result<(), SdkError> {
        self.inner.delete_scope(scope).await
    }
}

#[derive(Debug, Clone)]
struct CapturedHttpRequest {
    auth_header: Option<String>,
    body_json: Value,
}

async fn spawn_mock_openai_sse_server(
    responses: Vec<String>,
) -> (
    String,
    Arc<Mutex<Vec<CapturedHttpRequest>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let endpoint = format!("http://{addr}/v1/responses");
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_ref = Arc::clone(&captured);

    let handle = tokio::spawn(async move {
        let mut queue: VecDeque<String> = responses.into();
        while let Some(sse_body) = queue.pop_front() {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let mut buf = Vec::new();
            let mut temp = [0u8; 4096];
            let header_end;
            let content_len: usize;
            loop {
                let n = socket.read(&mut temp).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                buf.extend_from_slice(&temp[..n]);
                if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                    header_end = pos + 4;
                    let header_str = String::from_utf8_lossy(&buf[..pos]);
                    content_len = header_str
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            if name.eq_ignore_ascii_case("content-length") {
                                value.trim().parse::<usize>().ok()
                            } else {
                                None
                            }
                        })
                        .unwrap_or(0);
                    break;
                }
            }
            while buf.len() < header_end + content_len {
                let n = socket.read(&mut temp).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&temp[..n]);
            }

            let header_str = String::from_utf8_lossy(&buf[..header_end]);
            let auth_header = header_str.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                if name.eq_ignore_ascii_case("authorization") {
                    Some(value.trim().to_owned())
                } else {
                    None
                }
            });
            let body_bytes = &buf[header_end..header_end + content_len];
            let body_json: Value = serde_json::from_slice(body_bytes).unwrap_or(Value::Null);
            captured_ref.lock().unwrap().push(CapturedHttpRequest {
                auth_header,
                body_json,
            });

            let http_resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse_body.len(),
                sse_body
            );
            let _ = socket.write_all(http_resp.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });

    (endpoint, captured, handle)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[tokio::test]
async fn scenario_11_12_15_e2e_openai_provider_memory_continuation_and_redactor() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let db_path = tmp.path().join("e2e_session.sqlite3");
    let mem_path = tmp.path().join("e2e_memory.sqlite3");

    let secret_literal = "sk-live-SUPERSECRET-9999";
    let api_bearer = "sk-broker-injected-token-xyz";

    // Script 4 real OpenAI Responses API SSE streams:
    // 1. Turn 1 step 1 -> tool call `lookup_note` (`call_lookup_1`), response_id `resp_1a`.
    let sse_turn1_tool_call = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1a\"}}\n\n",
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_lookup_1\",\"name\":\"lookup_note\",\"arguments\":\"\"}}\n\n",
        "event: response.function_call_arguments.delta\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"item_id\":\"fc_1\",\"delta\":\"{\\\"label\\\":\\\"item42\\\"}\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1a\",\"status\":\"completed\",\"usage\":{\"input_tokens\":20,\"output_tokens\":8}}}\n\n",
    )
    .to_owned();

    // 2. Turn 1 step 2 -> text split across chunk boundaries containing `sk-live-SUPERSECRET-9999`!
    let sse_turn1_redacted_text = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1b\"}}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"Answer=42 key=\"}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"sk-live-\"}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"SUPERSE\"}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"CRET-9999\"}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\" done!\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1b\",\"status\":\"completed\",\"usage\":{\"input_tokens\":30,\"output_tokens\":12}}}\n\n",
    )
    .to_owned();

    // 3. Turn 2 after continuation TTL expiry (Scenario 12 fallback).
    let sse_turn2_fallback = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_2\"}}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"Full history replay succeeded.\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_2\",\"status\":\"completed\",\"usage\":{\"input_tokens\":40,\"output_tokens\":6}}}\n\n",
    )
    .to_owned();

    // 4. Turn 3 after session close + memory mutation + resume (Scenario 11).
    let sse_turn3_resumed = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_3\"}}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"Resumed cleanly.\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_3\",\"status\":\"completed\",\"usage\":{\"input_tokens\":45,\"output_tokens\":5}}}\n\n",
    )
    .to_owned();

    let (endpoint, captured_reqs, server_handle) = spawn_mock_openai_sse_server(vec![
        sse_turn1_tool_call,
        sse_turn1_redacted_text,
        sse_turn2_fallback,
        sse_turn3_resumed,
    ])
    .await;

    let session_id = SessionId::new(115);
    let branch_id = BranchId::new(1);
    let scope = ExecutionContextScope::Session {
        session_id,
        branch_id,
    };

    let epochs = LiveEpochFence::initial();
    let clock = Arc::new(FixedClock::new(1_700_000_000_000));
    let secret_handle = SecretHandleId::new("openai-api-key").unwrap();

    // Register secret on `ScopedHttpCredentialBroker` strictly scoped to the loopback origin.
    let origin = endpoint.trim_end_matches("/v1/responses").to_owned();
    let http_broker = Arc::new(ScopedHttpCredentialBroker::new(epochs.clone()).unwrap());
    http_broker
        .register_secret(
            BrokerSecretEntry::new(
                secret_handle.clone(),
                api_bearer,
                vec![origin],
                vec!["/v1/responses".to_owned()],
            )
            .unwrap(),
        )
        .unwrap();

    // Seed `LocalMemorySystem` with an initial note.
    let memory = Arc::new(LocalMemorySystem::open(&mem_path).expect("open local memory"));
    memory
        .add_note(
            &scope,
            "project-rule",
            "Always preserve Verus invariants across restarts.",
        )
        .expect("add note");

    let protected_secrets = vec![ProtectedSecret::new(
        "openai_secret",
        secret_literal.as_bytes().to_vec(),
        b"[REDACTED]".to_vec(),
    )];
    let redactor = StreamingLiteralRedactor::with_default_limit(protected_secrets.clone()).unwrap();

    let turn1_frozen_bytes: Vec<u8>;

    // ── Session Run 1 (Turns 1 & 2) ──
    {
        let store = SqliteSessionStore::open(&db_path).expect("open disk sqlite");
        let provider_cfg = OpenAiResponsesConfig::new(
            &endpoint,
            "gpt-5-codex",
            ProviderAccountAffinity::new("acct-test").unwrap(),
            secret_handle.clone(),
        )
        .with_redirect_policy(RedirectPolicy::DenyAll)
        .with_continuation_ttl_ms(Some(60_000));

        let provider = Arc::new(
            OpenAiResponsesProvider::new(provider_cfg, Arc::clone(&http_broker) as _)
                .unwrap()
                .with_clock(Arc::clone(&clock) as _)
                .with_epoch_provider(Arc::new(epochs.clone()))
                .with_contribution_resolver(Arc::new(SqliteContributionResolver::new(
                    store.clone(),
                    session_id,
                    None,
                ))),
        );

        let mut registry = ToolRegistry::new();
        registry.register_static(Arc::new(LookupNoteTool)).unwrap();

        let cfg =
            SessionCoordinatorConfig::new(EngineId::new(1), session_id, branch_id, "gpt-5-codex");
        let mut coord = SessionCoordinator::builder(cfg, store.clone(), provider)
            .with_epochs(epochs.clone())
            .with_local_memory(Arc::clone(&memory))
            .with_tools(registry)
            .with_redactor(redactor.clone())
            .create_session()
            .await
            .unwrap();

        let mut ev_rx = coord.subscribe_events();
        let summary1 = coord.run_turn("Look up item 42").await.unwrap();

        // Scenario 15: Verify chunk-split streaming secret redaction!
        let mut streamed_deltas = Vec::new();
        while let Ok(ev) = ev_rx.try_recv() {
            if let EngineEvent::AssistantTextDelta { delta, .. } = ev {
                assert!(
                    !delta.contains(secret_literal)
                        && !delta.contains("SUPERSECRET")
                        && !delta.contains("sk-live-"),
                    "streaming delta leaked unredacted secret chunk: {delta:?}"
                );
                streamed_deltas.push(delta);
            }
        }
        let combined_streamed = streamed_deltas.concat();
        let raw_full = format!("Answer=42 key={secret_literal} done!");
        let expected_redacted =
            String::from_utf8(redact_whole(&protected_secrets, raw_full.as_bytes()).unwrap())
                .unwrap();
        assert_eq!(combined_streamed, expected_redacted);
        assert_eq!(summary1.final_text, expected_redacted);

        // Verify frozen receipt was canonically adopted with `delivered_at` populated!
        let adopted = store.load_adopted_receipts(session_id, branch_id).unwrap();
        assert_eq!(adopted.len(), 1);
        assert_eq!(adopted[0].delivery_state, DeliveryState::CanonicallyAdopted);
        assert!(adopted[0].delivered_at_unix_ms.is_some());
        turn1_frozen_bytes = store
            .load_receipt_content(&adopted[0].injection_id, session_id)
            .unwrap();
        assert!(
            String::from_utf8_lossy(&turn1_frozen_bytes)
                .contains("Always preserve Verus invariants across restarts.")
        );

        // Verify retention outbox was delivered idempotently to `LocalMemorySystem`!
        coord.drain_pending_retention().await.unwrap();
        let retained = memory.retained_records(session_id).unwrap();
        assert_ne!(retained, [] as [RetentionRecord; 0]);

        // Verify Request 1 & Request 2: broker injected Authorization header, and Request 2
        // used valid Continuation (`previous_response_id = "resp_1a"`).
        {
            let reqs = captured_reqs.lock().unwrap();
            assert_eq!(reqs.len(), 2);
            assert_eq!(
                reqs[0].auth_header.as_deref(),
                Some(format!("Bearer {api_bearer}").as_str())
            );
            assert!(reqs[0].body_json.get("previous_response_id").is_none());
            assert_eq!(
                reqs[1]
                    .body_json
                    .get("previous_response_id")
                    .and_then(Value::as_str),
                Some("resp_1a")
            );
        }

        // Scenario 12: Advance clock past continuation TTL (60_000 ms) -> clean full-history fallback!
        clock.advance_ms(120_000);
        let summary2 = coord.run_turn("Follow up after expiry").await.unwrap();
        assert_eq!(summary2.final_text, "Full history replay succeeded.");

        {
            let reqs = captured_reqs.lock().unwrap();
            assert_eq!(reqs.len(), 3);
            assert!(
                reqs[2].body_json.get("previous_response_id").is_none(),
                "expired continuation MUST drop previous_response_id and fall back to full history"
            );
            let input_items = reqs[2].body_json["input"].as_array().unwrap();
            // Must contain user memory + user1 + function_call + function_call_output + assistant1 + user2
            // with ZERO duplicate function_calls!
            let fc_count = input_items
                .iter()
                .filter(|item| item.get("type").and_then(Value::as_str) == Some("function_call"))
                .count();
            let output_count = input_items
                .iter()
                .filter(|item| {
                    item.get("type").and_then(Value::as_str) == Some("function_call_output")
                })
                .count();
            assert_eq!(fc_count, 1, "zero duplicated native function_call items");
            assert_eq!(output_count, 1, "exact 1 function_call_output item");
        }
    }

    // ── Scenario 11: Mutate Memory Backend After Session Close -> Resume Replays Identical Frozen Receipt ──
    memory
        .update_note(
            &scope,
            "project-rule",
            "MUTATED MEMORY CONTENT THAT MUST NOT REPLACE FROZEN RECEIPT",
        )
        .expect("mutate memory after session close");

    let retrieve_calls = Arc::new(AtomicUsize::new(0));
    let guarded_memory = Arc::new(NoRetrieveMemoryGuard {
        inner: Arc::clone(&memory),
        retrieve_calls: Arc::clone(&retrieve_calls),
    });

    {
        let reopened_store = SqliteSessionStore::open(&db_path).expect("reopen disk sqlite");
        let provider_cfg = OpenAiResponsesConfig::new(
            &endpoint,
            "gpt-5-codex",
            ProviderAccountAffinity::new("acct-test").unwrap(),
            secret_handle,
        )
        .with_redirect_policy(RedirectPolicy::DenyAll);

        let provider = Arc::new(
            OpenAiResponsesProvider::new(provider_cfg, http_broker as _)
                .unwrap()
                .with_clock(clock as _)
                .with_epoch_provider(Arc::new(epochs.clone()))
                .with_contribution_resolver(Arc::new(SqliteContributionResolver::new(
                    reopened_store.clone(),
                    session_id,
                    None,
                ))),
        );

        let cfg =
            SessionCoordinatorConfig::new(EngineId::new(1), session_id, branch_id, "gpt-5-codex");
        let (mut resumed_coord, report) =
            SessionCoordinator::builder(cfg, reopened_store, provider)
                .with_epochs(epochs)
                .with_memory(guarded_memory, None)
                .with_redactor(redactor)
                .recover_session(false)
                .await
                .expect("resume session");

        // `MemorySystem::retrieve_contributions` MUST NOT be called on resume!
        assert_eq!(retrieve_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            report.replayed_contributions.render_combined_bytes(),
            turn1_frozen_bytes,
            "replayed frozen receipt bytes must match Turn 1 byte-for-byte despite memory mutation"
        );

        let summary3 = resumed_coord
            .run_turn("Third turn on resumed session")
            .await
            .unwrap();
        assert_eq!(summary3.final_text, "Resumed cleanly.");
        assert_eq!(
            retrieve_calls.load(Ordering::SeqCst),
            0,
            "resumed turn must replay frozen receipts without re-querying retrieve_contributions"
        );

        // Verify Request 4 sent the EXACT Turn 1 frozen text (NOT the mutated memory note)!
        let reqs = captured_reqs.lock().unwrap();
        assert_eq!(reqs.len(), 4);
        let req4_serialized = serde_json::to_string(&reqs[3].body_json).unwrap();
        assert!(req4_serialized.contains("Always preserve Verus invariants across restarts."));
        assert!(!req4_serialized.contains("MUTATED MEMORY CONTENT"));
    }

    let _ = server_handle.await;
}
