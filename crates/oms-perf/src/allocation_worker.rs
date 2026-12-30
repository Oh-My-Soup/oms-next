//! Operations executed by the dedicated `stats_alloc` worker binary.

use std::{
    alloc::System,
    collections::BTreeMap,
    hint::black_box,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use oms_contracts::{
    ApprovalSeverity, ArtifactDigest, BlobRef, BranchId, CanonicalMessage, ContentBlock,
    ContentDigest, EffectLifecycleState, EngineId, ExecutionContextScope, ExecutionOwner,
    JournalEntry, LeaseEpoch, LogicalCallId, MessageRole, ModuleId, ModuleIdentity,
    ModuleTransport, MountMode, PromptContribution, PromptRegion, ProviderCallId, ProviderEvent,
    ProviderFinishReason, ProviderRequestPlan, ProviderTurnResult, PublisherId, SchedulingClass,
    SessionHeader, SessionId, SpeculationClass, StorageFence, StoreTrustRootId, TargetTriple,
    TokenUsage, ToolCallSpec, ToolDescriptor, ToolInvocation, ToolOutcome, ToolOutput, TrustClass,
    TurnId,
};
use oms_memory_local::PromptPlanner;
use oms_runtime::{
    AutoApproveTrustedChannel, SessionCoordinator, SessionCoordinatorConfig, ToolRegistry,
};
use oms_sdk::{Provider, SdkError, SessionStore, Tool, ToolExecutionContext};
use oms_security_runtime::{ProtectedSecret, StreamingLiteralRedactor};
use oms_storage_sqlite::SqliteSessionStore;
use semver::Version;
use stats_alloc::{Region, Stats, StatsAlloc};
use tokio::sync::mpsc;

use crate::{
    ALLOCATION_SCOPE, ALLOCATION_SOURCE, ALLOCATION_WORKER_PROTOCOL_VERSION, AllocationCaseResult,
    AllocationSample, AllocationWorkerObservation, CASE_LOAD_TRANSCRIPT, CASE_PROMPT_PLAN,
    CASE_STATIC_TOOL_TURN, CASE_STREAMED_TURN, PerfError, allocation::expected_operation,
    allocation_cases,
};

const PROMPT_TEXT: &str = "Allocation prompt fixture v1.";
const PROMPT_BUDGET_BYTES: usize = 4096;
const PROMPT_MEMORY: &[u8] = b"allocator prompt memory";
const TRANSCRIPT_MESSAGE_COUNT: u64 = 12;
const TRANSCRIPT_TEXT_BYTES: usize = 192;
const STREAM_SECRET: &str = "TOKEN-SECRET";
const STREAM_REDACTION: &str = "[REDACTED]";
const STREAM_FINAL_RAW: &str = "visible TOKEN-SECRET end";
const STREAM_FINAL_REDACTED: &str = "visible [REDACTED] end";
const STREAM_EVENT_COUNT: u64 = 7;
const STREAM_EVENT_PAYLOAD_BYTES: u64 = 43;
const TOOL_ID: &str = "allocation_static_tool";
const TOOL_OUTPUT: &str = "static-tool-result";
const TOOL_FINAL_TEXT: &str = "trusted static tool complete";

/// Execute exactly one primed operation and return its raw allocator snapshot.
#[doc(hidden)]
pub fn observe_case(
    allocator: &'static StatsAlloc<System>,
    case: &str,
) -> Result<AllocationWorkerObservation, PerfError> {
    if !allocation_cases().contains(&case) {
        return Err(PerfError::UnknownCase {
            case: case.to_owned(),
            available: allocation_cases().join(", "),
        });
    }
    let case = match case {
        CASE_PROMPT_PLAN => prompt_plan_case(allocator)?,
        CASE_LOAD_TRANSCRIPT => transcript_case(allocator)?,
        CASE_STREAMED_TURN => streamed_turn_case(allocator)?,
        CASE_STATIC_TOOL_TURN => static_tool_turn_case(allocator)?,
        _ => {
            return Err(PerfError::UnknownCase {
                case: case.to_owned(),
                available: allocation_cases().join(", "),
            });
        }
    };
    Ok(AllocationWorkerObservation {
        protocol_version: ALLOCATION_WORKER_PROTOCOL_VERSION.to_owned(),
        allocator_source: ALLOCATION_SOURCE.to_owned(),
        allocation_scope: ALLOCATION_SCOPE.to_owned(),
        includes_native_allocations: false,
        case,
    })
}

fn prompt_plan_case(
    allocator: &'static StatsAlloc<System>,
) -> Result<AllocationCaseResult, PerfError> {
    const EXPECTED_TOTAL_BYTES: usize = 218;
    let planner = PromptPlanner::default();
    let session_id = SessionId::new(11);
    let branch_id = BranchId::initial();
    let (prime_contribution, prime_bytes) = prompt_contribution(session_id, branch_id)?;
    let prime = planner
        .plan_for_session(
            session_id,
            branch_id,
            PROMPT_TEXT,
            &[],
            vec![prime_contribution],
            &[],
            PROMPT_BUDGET_BYTES,
            |_blob| Ok(prime_bytes.clone()),
        )
        .map_err(|source| PerfError::operation("prime prompt planning fixture", source))?;
    black_box(&prime);

    let (measured_contribution, measured_bytes) = prompt_contribution(session_id, branch_id)?;
    let measured_contributions = vec![measured_contribution];
    let region = Region::new(allocator);
    let plan = planner
        .plan_for_session(
            session_id,
            branch_id,
            PROMPT_TEXT,
            &[],
            measured_contributions,
            &[],
            PROMPT_BUDGET_BYTES,
            |_blob| Ok(measured_bytes.clone()),
        )
        .map_err(|source| {
            PerfError::operation("measure PromptPlanner::plan_for_session", source)
        })?;
    black_box(&plan);
    let stats = region.change();

    if plan.total_bytes != EXPECTED_TOTAL_BYTES
        || plan.segments.len() != 2
        || plan.frozen_receipts.len() != 1
    {
        return Err(PerfError::Workload {
            context: "validate prompt allocation fixture",
            detail: format!(
                "expected two segments, one receipt, and {EXPECTED_TOTAL_BYTES} bytes; got {} segments, {} receipts, and {} bytes",
                plan.segments.len(),
                plan.frozen_receipts.len(),
                plan.total_bytes
            ),
        });
    }
    case_result(
        CASE_PROMPT_PLAN,
        BTreeMap::from([
            (
                "budget_bytes".to_owned(),
                serde_json::json!(PROMPT_BUDGET_BYTES),
            ),
            ("contribution_count".to_owned(), serde_json::json!(1)),
            (
                "contribution_raw_bytes".to_owned(),
                serde_json::json!(PROMPT_MEMORY.len()),
            ),
            ("historical_message_count".to_owned(), serde_json::json!(0)),
            ("tool_definition_count".to_owned(), serde_json::json!(0)),
            (
                "system_instruction_bytes".to_owned(),
                serde_json::json!(PROMPT_TEXT.len()),
            ),
        ]),
        plan.plan_digest.as_hex().to_owned(),
        BTreeMap::from([(
            "frozen_prompt_total_bytes".to_owned(),
            usize_to_u64(plan.total_bytes, "frozen prompt bytes")?,
        )]),
        BTreeMap::from([
            (
                "frozen_injection_receipt_count".to_owned(),
                usize_to_u64(plan.frozen_receipts.len(), "frozen receipt count")?,
            ),
            (
                "prompt_segment_count".to_owned(),
                usize_to_u64(plan.segments.len(), "prompt segment count")?,
            ),
        ]),
        stats,
    )
}

fn prompt_contribution(
    session_id: SessionId,
    branch_id: BranchId,
) -> Result<(PromptContribution, Vec<u8>), PerfError> {
    let digest = ContentDigest::sha256_of(PROMPT_MEMORY);
    let content_ref = BlobRef::new(format!("blob:sha256:{}", digest.as_hex()))
        .map_err(|source| PerfError::operation("create prompt fixture blob reference", source))?;
    let module_id = ModuleId::new("oms-perf-allocation-memory")
        .map_err(|source| PerfError::operation("create prompt fixture module id", source))?;
    let store_trust_root_id = StoreTrustRootId::new("oms-perf-trust-root")
        .map_err(|source| PerfError::operation("create prompt fixture trust root", source))?;
    let publisher_id = PublisherId::new("oms-perf")
        .map_err(|source| PerfError::operation("create prompt fixture publisher", source))?;
    let target_triple = TargetTriple::new("x86_64-unknown-linux-gnu")
        .map_err(|source| PerfError::operation("create prompt fixture target", source))?;
    Ok((
        PromptContribution {
            module_identity: ModuleIdentity {
                store_trust_root_id,
                publisher_id,
                module_id,
                version: Version::new(1, 0, 0),
                target_triple,
                transport: ModuleTransport::StaticRust,
                artifact_digest: ArtifactDigest::sha256_of(b"oms-perf-allocation-memory:v1"),
            },
            contribution_id: "fixture-note".to_owned(),
            placement: PromptRegion::SessionStartMemory,
            trust_class: TrustClass::TrustedStatic,
            priority: 100,
            scope: ExecutionContextScope::Session {
                session_id,
                branch_id,
            },
            content_ref,
            estimated_cost: u64::try_from(PROMPT_MEMORY.len()).unwrap_or(u64::MAX),
            provenance: "oms-perf:allocation:v1".to_owned(),
        },
        PROMPT_MEMORY.to_vec(),
    ))
}

fn transcript_case(
    allocator: &'static StatsAlloc<System>,
) -> Result<AllocationCaseResult, PerfError> {
    let runtime = primed_runtime()?;
    let store = transcript_fixture(&runtime)?;
    let session_id = SessionId::new(21);
    let branch_id = BranchId::initial();
    let prime = runtime
        .block_on(store.load_transcript(session_id, branch_id))
        .map_err(|source| PerfError::operation("prime transcript loading fixture", source))?;
    validate_transcript(&prime)?;
    black_box(&prime);

    let region = Region::new(allocator);
    let transcript = runtime
        .block_on(store.load_transcript(session_id, branch_id))
        .map_err(|source| PerfError::operation("measure SessionStore::load_transcript", source))?;
    black_box(&transcript);
    let stats = region.change();

    validate_transcript(&transcript)?;
    let canonical_json = serde_json::to_vec(&transcript)
        .map_err(|source| PerfError::operation("serialize transcript semantic evidence", source))?;
    let checksum = ContentDigest::sha256_of(&canonical_json)
        .as_hex()
        .to_owned();
    case_result(
        CASE_LOAD_TRANSCRIPT,
        BTreeMap::from([
            (
                "message_count".to_owned(),
                serde_json::json!(TRANSCRIPT_MESSAGE_COUNT),
            ),
            (
                "text_bytes_per_message".to_owned(),
                serde_json::json!(TRANSCRIPT_TEXT_BYTES),
            ),
        ]),
        checksum,
        BTreeMap::from([(
            "transcript_canonical_json_bytes".to_owned(),
            usize_to_u64(canonical_json.len(), "transcript JSON bytes")?,
        )]),
        BTreeMap::from([(
            "transcript_message_count".to_owned(),
            usize_to_u64(transcript.len(), "transcript message count")?,
        )]),
        stats,
    )
}

fn streamed_turn_case(
    allocator: &'static StatsAlloc<System>,
) -> Result<AllocationCaseResult, PerfError> {
    let runtime = primed_runtime()?;
    let (mut prime, prime_evidence) =
        runtime.block_on(build_streamed_coordinator(SessionId::new(31)))?;
    let prime_summary = runtime
        .block_on(prime.run_turn("stream allocation fixture"))
        .map_err(|source| PerfError::operation("prime streamed runtime turn", source))?;
    validate_stream_summary(&prime_summary.final_text, &prime_evidence)?;
    black_box(&prime_summary);

    let (mut measured, measured_evidence) =
        runtime.block_on(build_streamed_coordinator(SessionId::new(32)))?;
    let region = Region::new(allocator);
    let summary = runtime
        .block_on(measured.run_turn("stream allocation fixture"))
        .map_err(|source| {
            PerfError::operation("measure SessionCoordinator::run_turn stream", source)
        })?;
    black_box(&summary);
    let stats = region.change();

    validate_stream_summary(&summary.final_text, &measured_evidence)?;
    let event_count = usize_to_u64(
        measured_evidence.event_count.load(Ordering::SeqCst),
        "provider event count",
    )?;
    let delta_payload_bytes = usize_to_u64(
        measured_evidence.delta_payload_bytes.load(Ordering::SeqCst),
        "streamed delta payload bytes",
    )?;
    let checksum = semantic_digest(&serde_json::json!({
        "final_text": summary.final_text,
        "finish_reason": summary.finish_reason,
        "provider_event_count": event_count,
        "streamed_text_and_reasoning_delta_payload_bytes": delta_payload_bytes,
    }))?;
    case_result(
        CASE_STREAMED_TURN,
        BTreeMap::from([
            (
                "provider_event_count".to_owned(),
                serde_json::json!(event_count),
            ),
            ("text_chunk_count".to_owned(), serde_json::json!(3)),
            ("reasoning_chunk_count".to_owned(), serde_json::json!(2)),
            ("runtime_stream_capacity".to_owned(), serde_json::json!(64)),
        ]),
        checksum,
        BTreeMap::from([
            (
                "streamed_text_and_reasoning_delta_payload_bytes".to_owned(),
                delta_payload_bytes,
            ),
            (
                "redacted_final_output_bytes".to_owned(),
                usize_to_u64(STREAM_FINAL_REDACTED.len(), "redacted output bytes")?,
            ),
        ]),
        BTreeMap::from([("provider_event_count".to_owned(), event_count)]),
        stats,
    )
}

fn static_tool_turn_case(
    allocator: &'static StatsAlloc<System>,
) -> Result<AllocationCaseResult, PerfError> {
    let runtime = primed_runtime()?;
    let prime_counter = Arc::new(AtomicUsize::new(0));
    let (mut prime, _) = runtime.block_on(build_tool_coordinator(
        SessionId::new(41),
        Arc::clone(&prime_counter),
    ))?;
    let prime_summary = runtime
        .block_on(prime.run_turn("invoke the allocation static tool"))
        .map_err(|source| PerfError::operation("prime trusted-static tool turn", source))?;
    validate_tool_summary(
        prime_summary.steps_executed,
        &prime_summary.final_text,
        &prime_summary.tool_results,
        &prime_counter,
    )?;
    black_box(&prime_summary);

    let measured_counter = Arc::new(AtomicUsize::new(0));
    let (mut measured, store) = runtime.block_on(build_tool_coordinator(
        SessionId::new(42),
        Arc::clone(&measured_counter),
    ))?;
    let region = Region::new(allocator);
    let summary = runtime
        .block_on(measured.run_turn("invoke the allocation static tool"))
        .map_err(|source| {
            PerfError::operation(
                "measure trusted-static SessionCoordinator::run_turn",
                source,
            )
        })?;
    black_box(&summary);
    let stats = region.change();

    validate_tool_summary(
        summary.steps_executed,
        &summary.final_text,
        &summary.tool_results,
        &measured_counter,
    )?;
    let transcript = runtime
        .block_on(store.load_transcript(SessionId::new(42), BranchId::initial()))
        .map_err(|source| PerfError::operation("validate persisted tool result", source))?;
    let persisted_completed = transcript
        .iter()
        .flat_map(|message| &message.content)
        .filter(|block| match block {
            ContentBlock::ToolResult(result) => is_expected_completed_tool_result(result),
            _ => false,
        })
        .count();
    if persisted_completed != 1 {
        return Err(PerfError::Workload {
            context: "validate trusted-static allocation fixture",
            detail: format!(
                "expected one persisted completed tool result, got {persisted_completed}"
            ),
        });
    }
    let checksum = semantic_digest(&serde_json::json!({
        "final_text": summary.final_text,
        "tool_name": TOOL_ID,
        "tool_output": TOOL_OUTPUT,
        "executions": measured_counter.load(Ordering::SeqCst),
        "persisted_completed_results": persisted_completed,
    }))?;
    case_result(
        CASE_STATIC_TOOL_TURN,
        BTreeMap::from([
            ("host_tool_call_count".to_owned(), serde_json::json!(1)),
            ("provider_turn_count".to_owned(), serde_json::json!(2)),
            (
                "tool_trust_class".to_owned(),
                serde_json::json!("trusted_static"),
            ),
        ]),
        checksum,
        BTreeMap::from([
            (
                "final_response_bytes".to_owned(),
                usize_to_u64(TOOL_FINAL_TEXT.len(), "tool final response bytes")?,
            ),
            (
                "tool_output_text_bytes".to_owned(),
                usize_to_u64(TOOL_OUTPUT.len(), "tool output bytes")?,
            ),
        ]),
        BTreeMap::from([
            ("persisted_completed_tool_result_count".to_owned(), 1),
            ("trusted_static_tool_execution_count".to_owned(), 1),
        ]),
        stats,
    )
}

fn case_result(
    id: &str,
    parameters: BTreeMap<String, serde_json::Value>,
    semantic_checksum: String,
    semantic_bytes: BTreeMap<String, u64>,
    semantic_counts: BTreeMap<String, u64>,
    stats: Stats,
) -> Result<AllocationCaseResult, PerfError> {
    Ok(AllocationCaseResult {
        id: id.to_owned(),
        workload_version: 1,
        parameters,
        operation_boundary: expected_operation(id).unwrap_or_default().to_owned(),
        semantic_checksum,
        semantic_bytes,
        semantic_counts,
        prime_operation_count: 1,
        samples: vec![sample_from_stats(stats)?],
    })
}

fn sample_from_stats(stats: Stats) -> Result<AllocationSample, PerfError> {
    Ok(AllocationSample {
        iteration: 1,
        allocation_calls: usize_to_u64(stats.allocations, "allocation calls")?,
        reallocation_calls: usize_to_u64(stats.reallocations, "reallocation calls")?,
        deallocation_calls: usize_to_u64(stats.deallocations, "deallocation calls")?,
        allocated_bytes: usize_to_u64(stats.bytes_allocated, "allocated bytes")?,
        deallocated_bytes: usize_to_u64(stats.bytes_deallocated, "deallocated bytes")?,
        net_reallocated_bytes: i64::try_from(stats.bytes_reallocated).map_err(|_| {
            PerfError::Workload {
                context: "convert allocator statistics",
                detail: "signed reallocated byte count does not fit i64".to_owned(),
            }
        })?,
    })
}

fn usize_to_u64(value: usize, field: &'static str) -> Result<u64, PerfError> {
    u64::try_from(value).map_err(|_| PerfError::Workload {
        context: "convert allocation fixture evidence",
        detail: format!("{field} does not fit u64"),
    })
}

fn semantic_digest(value: &serde_json::Value) -> Result<String, PerfError> {
    let bytes = serde_json::to_vec(value)
        .map_err(|source| PerfError::operation("serialize semantic allocation evidence", source))?;
    Ok(ContentDigest::sha256_of(&bytes).as_hex().to_owned())
}

fn primed_runtime() -> Result<tokio::runtime::Runtime, PerfError> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|source| PerfError::operation("create allocation worker Tokio runtime", source))?;
    runtime.block_on(async { tokio::task::yield_now().await });
    Ok(runtime)
}

fn transcript_fixture(runtime: &tokio::runtime::Runtime) -> Result<SqliteSessionStore, PerfError> {
    let store = SqliteSessionStore::open_in_memory()
        .map_err(|source| PerfError::operation("open transcript allocation fixture", source))?;
    let session_id = SessionId::new(21);
    let branch_id = BranchId::initial();
    let writer_id = EngineId::new(7);
    let lease_epoch = LeaseEpoch::initial();
    store
        .create_session(
            SessionHeader {
                session_id,
                active_branch_id: branch_id,
                revision: 0,
                lease_holder: writer_id,
                lease_epoch,
                context_scope: ExecutionContextScope::Session {
                    session_id,
                    branch_id,
                },
                schema_version: Version::new(0, 1, 0),
                created_at_unix_ms: 1_700_100_000_000,
                updated_at_unix_ms: 1_700_100_000_000,
            },
            writer_id,
            lease_epoch,
        )
        .map_err(|source| PerfError::operation("create transcript allocation session", source))?;
    runtime
        .block_on(async {
            for entry_id in 1..=TRANSCRIPT_MESSAGE_COUNT {
                let message = transcript_message(entry_id);
                let payload_json = serde_json::json!({
                    "kind": "allocation_transcript_fixture",
                    "entry_id": entry_id,
                });
                let journal = JournalEntry {
                    journal_seq: 0,
                    session_id,
                    branch_id,
                    turn_id: message.turn_id,
                    effect_id: None,
                    logical_call_id: None,
                    state: EffectLifecycleState::Recorded,
                    payload_digest: ContentDigest::sha256_of(payload_json.to_string().as_bytes()),
                    payload_json,
                    recorded_at_unix_ms: 1_700_100_000_000 + entry_id,
                };
                store
                    .commit_exchange_atomic(
                        &StorageFence {
                            session_id,
                            branch_id,
                            writer_id,
                            expected_rev: entry_id - 1,
                            expected_lease_epoch: lease_epoch,
                        },
                        message,
                        journal,
                        Vec::new(),
                    )
                    .await?;
            }
            Ok::<(), SdkError>(())
        })
        .map_err(|source| PerfError::operation("populate transcript allocation fixture", source))?;
    Ok(store)
}

fn transcript_message(entry_id: u64) -> CanonicalMessage {
    CanonicalMessage {
        entry_id,
        parent_entry_id: entry_id.checked_sub(1).filter(|parent| *parent > 0),
        turn_id: TurnId::new(entry_id.div_ceil(2)),
        role: if entry_id.is_multiple_of(2) {
            MessageRole::Assistant
        } else {
            MessageRole::User
        },
        content: vec![ContentBlock::Text {
            text: deterministic_text(entry_id, TRANSCRIPT_TEXT_BYTES),
        }],
        created_at_unix_ms: 1_700_100_000_000 + entry_id,
        injection_receipts: Vec::new(),
    }
}

fn validate_transcript(transcript: &[CanonicalMessage]) -> Result<(), PerfError> {
    let count = u64::try_from(transcript.len()).unwrap_or(u64::MAX);
    if count != TRANSCRIPT_MESSAGE_COUNT {
        return Err(PerfError::Workload {
            context: "validate transcript allocation fixture",
            detail: format!("expected {TRANSCRIPT_MESSAGE_COUNT} messages, got {count}"),
        });
    }
    for (index, message) in transcript.iter().enumerate() {
        let entry_id = u64::try_from(index).unwrap_or(u64::MAX).saturating_add(1);
        if message != &transcript_message(entry_id) {
            return Err(PerfError::Workload {
                context: "validate transcript allocation fixture",
                detail: format!("message {entry_id} was not the expected ordered fixture entry"),
            });
        }
    }
    Ok(())
}

fn deterministic_text(seed: u64, bytes: usize) -> String {
    let prefix = format!("allocation-message-{seed:04}:");
    let alphabet = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut output = String::with_capacity(bytes);
    output.push_str(&prefix);
    while output.len() < bytes {
        let index = (output.len() + usize::try_from(seed).unwrap_or_default()) % alphabet.len();
        output.push(char::from(alphabet.get(index).copied().unwrap_or(b'a')));
    }
    output.truncate(bytes);
    output
}

#[derive(Default)]
struct StreamEvidence {
    event_count: AtomicUsize,
    delta_payload_bytes: AtomicUsize,
}

struct StreamProvider {
    evidence: Arc<StreamEvidence>,
}

#[async_trait]
impl Provider for StreamProvider {
    fn provider_id(&self) -> &'static str {
        "oms-perf-allocation-stream-provider"
    }

    async fn projection_constraints(
        &self,
        _plan: &ProviderRequestPlan,
    ) -> Result<oms_contracts::ProjectionConstraints, SdkError> {
        Ok(oms_contracts::ProjectionConstraints::default())
    }

    async fn stream_turn(
        &self,
        _plan: ProviderRequestPlan,
        event_tx: mpsc::Sender<ProviderEvent>,
    ) -> Result<ProviderTurnResult, SdkError> {
        let result = ProviderTurnResult {
            response_id: Some("allocation-stream-response".to_owned()),
            assistant_content: vec![
                ContentBlock::Reasoning {
                    text: "reason TOKEN-SECRET".to_owned(),
                    signature: None,
                },
                ContentBlock::Text {
                    text: STREAM_FINAL_RAW.to_owned(),
                },
            ],
            tool_calls: Vec::new(),
            finish_reason: ProviderFinishReason::Stop,
            usage: TokenUsage {
                input_tokens: 8,
                output_tokens: 5,
                cached_input_tokens: 0,
                reasoning_tokens: 2,
            },
            replay_attachments: Vec::new(),
            continuation: None,
        };
        self.emit(
            &event_tx,
            ProviderEvent::RequestAcknowledged {
                response_id: result.response_id.clone(),
                acknowledged_at_unix_ms: 1_700_100_001_000,
            },
            0,
        )
        .await?;
        for delta in ["visible ", "TOKEN-", "SECRET end"] {
            self.emit(
                &event_tx,
                ProviderEvent::TextDelta {
                    delta: delta.to_owned(),
                },
                delta.len(),
            )
            .await?;
        }
        for delta in ["reason ", "TOKEN-SECRET"] {
            self.emit(
                &event_tx,
                ProviderEvent::ReasoningDelta {
                    delta: delta.to_owned(),
                },
                delta.len(),
            )
            .await?;
        }
        self.emit(&event_tx, ProviderEvent::Completed(result.clone()), 0)
            .await?;
        Ok(result)
    }
}
impl StreamProvider {
    async fn emit(
        &self,
        event_tx: &mpsc::Sender<ProviderEvent>,
        event: ProviderEvent,
        delta_payload_bytes: usize,
    ) -> Result<(), SdkError> {
        send_event(event_tx, event).await?;
        self.evidence.event_count.fetch_add(1, Ordering::SeqCst);
        self.evidence
            .delta_payload_bytes
            .fetch_add(delta_payload_bytes, Ordering::SeqCst);
        Ok(())
    }
}

async fn send_event(
    event_tx: &mpsc::Sender<ProviderEvent>,
    event: ProviderEvent,
) -> Result<(), SdkError> {
    event_tx
        .send(event)
        .await
        .map_err(|_| SdkError::Internal("runtime stream receiver closed".to_owned()))
}

async fn build_streamed_coordinator(
    session_id: SessionId,
) -> Result<(SessionCoordinator, Arc<StreamEvidence>), PerfError> {
    let redactor = StreamingLiteralRedactor::with_default_limit(vec![ProtectedSecret::new(
        "allocation-secret",
        STREAM_SECRET.as_bytes().to_vec(),
        STREAM_REDACTION.as_bytes().to_vec(),
    )])
    .map_err(|source| PerfError::operation("create allocation stream redactor", source))?;
    let evidence = Arc::new(StreamEvidence::default());
    let coordinator = SessionCoordinator::builder(
        SessionCoordinatorConfig::new(
            EngineId::new(1),
            session_id,
            BranchId::initial(),
            "allocation-model",
        ),
        SqliteSessionStore::open_in_memory()
            .map_err(|source| PerfError::operation("open stream allocation store", source))?,
        Arc::new(StreamProvider {
            evidence: Arc::clone(&evidence),
        }),
    )
    .with_redactor(redactor)
    .create_session()
    .await
    .map_err(|source| PerfError::operation("create streamed allocation session", source))?;
    Ok((coordinator, evidence))
}

fn validate_stream_summary(final_text: &str, evidence: &StreamEvidence) -> Result<(), PerfError> {
    let events = evidence.event_count.load(Ordering::SeqCst);
    let payload_bytes = evidence.delta_payload_bytes.load(Ordering::SeqCst);
    if final_text != STREAM_FINAL_REDACTED
        || final_text.contains(STREAM_SECRET)
        || events != usize::try_from(STREAM_EVENT_COUNT).unwrap_or(usize::MAX)
        || payload_bytes != usize::try_from(STREAM_EVENT_PAYLOAD_BYTES).unwrap_or(usize::MAX)
    {
        return Err(PerfError::Workload {
            context: "validate streamed-turn allocation fixture",
            detail: format!(
                "unexpected stream evidence: final={final_text:?}, events={events}, payload_bytes={payload_bytes}"
            ),
        });
    }
    Ok(())
}

struct ToolProvider {
    calls: AtomicUsize,
    call: ToolCallSpec,
}

#[async_trait]
impl Provider for ToolProvider {
    fn provider_id(&self) -> &'static str {
        "oms-perf-allocation-tool-provider"
    }

    async fn projection_constraints(
        &self,
        _plan: &ProviderRequestPlan,
    ) -> Result<oms_contracts::ProjectionConstraints, SdkError> {
        Ok(oms_contracts::ProjectionConstraints::default())
    }

    async fn stream_turn(
        &self,
        _plan: ProviderRequestPlan,
        event_tx: mpsc::Sender<ProviderEvent>,
    ) -> Result<ProviderTurnResult, SdkError> {
        let step = self.calls.fetch_add(1, Ordering::SeqCst);
        let result = if step == 0 {
            ProviderTurnResult {
                response_id: Some("allocation-tool-call-response".to_owned()),
                assistant_content: vec![ContentBlock::ToolCall(self.call.clone())],
                tool_calls: vec![self.call.clone()],
                finish_reason: ProviderFinishReason::ToolCalls,
                usage: TokenUsage {
                    input_tokens: 9,
                    output_tokens: 2,
                    ..TokenUsage::default()
                },
                replay_attachments: Vec::new(),
                continuation: None,
            }
        } else if step == 1 {
            ProviderTurnResult {
                response_id: Some("allocation-tool-final-response".to_owned()),
                assistant_content: vec![ContentBlock::Text {
                    text: TOOL_FINAL_TEXT.to_owned(),
                }],
                tool_calls: Vec::new(),
                finish_reason: ProviderFinishReason::Stop,
                usage: TokenUsage {
                    input_tokens: 14,
                    output_tokens: 5,
                    ..TokenUsage::default()
                },
                replay_attachments: Vec::new(),
                continuation: None,
            }
        } else {
            return Err(SdkError::Internal(
                "allocation tool provider received an extra turn".to_owned(),
            ));
        };
        send_event(
            &event_tx,
            ProviderEvent::RequestAcknowledged {
                response_id: result.response_id.clone(),
                acknowledged_at_unix_ms: 1_700_100_002_000 + u64::try_from(step).unwrap_or(0),
            },
        )
        .await?;
        if step == 0 {
            send_event(
                &event_tx,
                ProviderEvent::ToolCallProposed(self.call.clone()),
            )
            .await?;
        } else {
            send_event(
                &event_tx,
                ProviderEvent::TextDelta {
                    delta: TOOL_FINAL_TEXT.to_owned(),
                },
            )
            .await?;
        }
        send_event(&event_tx, ProviderEvent::Completed(result.clone())).await?;
        Ok(result)
    }
}

struct CountingStaticTool {
    executions: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for CountingStaticTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            tool_id: TOOL_ID.to_owned(),
            description: "Deterministic trusted-static allocation fixture".to_owned(),
            input_schema_json: serde_json::json!({
                "type": "object",
                "properties": { "value": { "type": "integer" } },
                "required": ["value"],
                "additionalProperties": false
            }),
            scheduling_class: SchedulingClass::Exec,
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
        _context: ToolExecutionContext,
    ) -> Result<ToolOutput, SdkError> {
        if invocation.arguments_json != serde_json::json!({ "value": 42 }) {
            return Err(SdkError::InvalidArgument(
                "allocation static tool expected value 42".to_owned(),
            ));
        }
        self.executions.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::text(TOOL_OUTPUT))
    }
}

async fn build_tool_coordinator(
    session_id: SessionId,
    executions: Arc<AtomicUsize>,
) -> Result<(SessionCoordinator, SqliteSessionStore), PerfError> {
    let provider_call_id = ProviderCallId::new("allocation-tool-call")
        .map_err(|source| PerfError::operation("create allocation provider call id", source))?;
    let call = ToolCallSpec {
        logical_call_id: LogicalCallId::new(999),
        provider_call_id: Some(provider_call_id),
        provider_item_id: None,
        execution_owner: ExecutionOwner::Host,
        tool_name: TOOL_ID.to_owned(),
        arguments_json: serde_json::json!({ "value": 42 }),
    };
    let provider = Arc::new(ToolProvider {
        calls: AtomicUsize::new(0),
        call,
    });
    let mut tools = ToolRegistry::new();
    tools
        .register_static(Arc::new(CountingStaticTool { executions }))
        .map_err(|source| {
            PerfError::operation("register trusted-static allocation tool", source)
        })?;
    let store = SqliteSessionStore::open_in_memory()
        .map_err(|source| PerfError::operation("open static-tool allocation store", source))?;
    let coordinator = SessionCoordinator::builder(
        SessionCoordinatorConfig::new(
            EngineId::new(1),
            session_id,
            BranchId::initial(),
            "allocation-model",
        ),
        store.clone(),
        provider,
    )
    .with_tools(tools)
    .with_approval_channel(Arc::new(AutoApproveTrustedChannel))
    .create_session()
    .await
    .map_err(|source| PerfError::operation("create static-tool allocation session", source))?;
    Ok((coordinator, store))
}

fn is_expected_completed_tool_result(result: &oms_contracts::ToolResultBlock) -> bool {
    if result.tool_name != TOOL_ID {
        return false;
    }
    let ToolOutcome::Completed { output } = &result.outcome else {
        return false;
    };
    matches!(
        output.content_blocks.as_slice(),
        [ContentBlock::Text { text }] if text.as_str() == TOOL_OUTPUT
    ) && !output.is_error
        && output.artifacts.is_empty()
}

fn validate_tool_summary(
    steps_executed: usize,
    final_text: &str,
    tool_results: &[oms_contracts::ToolResultBlock],
    counter: &AtomicUsize,
) -> Result<(), PerfError> {
    let completed = tool_results
        .iter()
        .filter(|result| is_expected_completed_tool_result(result));
    if steps_executed != 2
        || final_text != TOOL_FINAL_TEXT
        || counter.load(Ordering::SeqCst) != 1
        || completed.count() != 1
    {
        return Err(PerfError::Workload {
            context: "validate trusted-static allocation fixture",
            detail: "turn did not execute exactly one completed trusted-static tool call"
                .to_owned(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_ALLOCATOR: StatsAlloc<System> = StatsAlloc::system();

    #[test]
    fn prompt_fixture_has_deterministic_digest_and_exact_total_bytes() {
        let first = prompt_plan_case(&TEST_ALLOCATOR).expect("first prompt fixture");
        let second = prompt_plan_case(&TEST_ALLOCATOR).expect("second prompt fixture");
        assert_eq!(PROMPT_TEXT.len(), 29);
        assert_eq!(first.semantic_bytes["frozen_prompt_total_bytes"], 218);
        assert_eq!(first.semantic_checksum, second.semantic_checksum);
    }

    #[test]
    fn transcript_fixture_has_exact_order_and_checksum() {
        let observed = transcript_case(&TEST_ALLOCATOR).expect("transcript fixture");
        let expected_messages = (1..=TRANSCRIPT_MESSAGE_COUNT)
            .map(transcript_message)
            .collect::<Vec<_>>();
        let expected_json =
            serde_json::to_vec(&expected_messages).expect("serialize expected transcript");
        let expected_checksum = ContentDigest::sha256_of(&expected_json);
        assert_eq!(observed.semantic_counts["transcript_message_count"], 12);
        assert_eq!(
            observed.semantic_checksum.as_str(),
            expected_checksum.as_hex()
        );
    }

    #[test]
    fn streamed_turn_has_exact_events_payload_and_redaction() {
        let observed = streamed_turn_case(&TEST_ALLOCATOR).expect("streamed turn fixture");
        assert_eq!(observed.semantic_counts["provider_event_count"], 7);
        assert_eq!(
            observed.semantic_bytes["streamed_text_and_reasoning_delta_payload_bytes"],
            43
        );
        assert_eq!(observed.semantic_bytes["redacted_final_output_bytes"], 22);
    }

    #[test]
    fn trusted_static_tool_runs_once_and_persists_completion() {
        let observed = static_tool_turn_case(&TEST_ALLOCATOR).expect("static tool fixture");
        assert_eq!(
            observed.semantic_counts["trusted_static_tool_execution_count"],
            1
        );
        assert_eq!(
            observed.semantic_counts["persisted_completed_tool_result_count"],
            1
        );
    }
}
