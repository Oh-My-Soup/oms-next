//! Deterministic benchmark workloads for serialization, storage, and streaming redaction.

use std::{collections::BTreeMap, hint::black_box, time::Instant};

use oms_contracts::{
    BranchId, CanonicalMessage, ContentBlock, ContentDigest, EffectLifecycleState, EngineId,
    ExecutionContextScope, JournalEntry, LeaseEpoch, MessageRole, SessionHeader, SessionId,
    StorageFence, TurnId,
};
use oms_redaction_kernel::{LiteralRule, VerifiedMultiLiteralRedactor};
use oms_sdk::SessionStore;
use oms_storage_sqlite::SqliteSessionStore;
use semver::Version;

use crate::{
    PerfError,
    schema::{
        BenchmarkResult, CaseResult, RESULT_SCHEMA_VERSION, SUITE_ID, SUITE_VERSION, SuiteIdentity,
        TimingResult, build_metadata, process_metadata, resource_metrics, summarize_samples,
    },
};

pub const CASE_CANONICAL_JSON: &str = "canonical_message_json";
pub const CASE_SESSION_STORAGE: &str = "sqlite_session_lifecycle";
pub const CASE_STREAM_REDACTION: &str = "bounded_stream_redaction";

const WORKLOAD_VERSION: u32 = 1;
pub const MAX_ITERATIONS: u32 = 10_000;
pub const MAX_WARMUP_ITERATIONS: u32 = 10_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunConfig {
    pub warmup_iterations: u32,
    pub measured_iterations: u32,
    pub case: Option<String>,
}

impl Default for RunConfig {
    fn default() -> Self {
        Self {
            warmup_iterations: 2,
            measured_iterations: 10,
            case: None,
        }
    }
}

impl RunConfig {
    pub fn validate(&self) -> Result<(), PerfError> {
        if self.measured_iterations == 0 || self.measured_iterations > MAX_ITERATIONS {
            return Err(PerfError::InvalidIterationCount {
                field: "measured iterations",
                value: self.measured_iterations,
                min: 1,
                max: MAX_ITERATIONS,
            });
        }
        if self.warmup_iterations > MAX_WARMUP_ITERATIONS {
            return Err(PerfError::InvalidIterationCount {
                field: "warmup iterations",
                value: self.warmup_iterations,
                min: 0,
                max: MAX_WARMUP_ITERATIONS,
            });
        }
        if let Some(selected) = self.case.as_deref() {
            if !available_cases().contains(&selected) {
                return Err(PerfError::UnknownCase {
                    case: selected.to_owned(),
                    available: available_cases().join(", "),
                });
            }
        }
        Ok(())
    }
}

pub fn available_cases() -> &'static [&'static str] {
    &[
        CASE_CANONICAL_JSON,
        CASE_SESSION_STORAGE,
        CASE_STREAM_REDACTION,
    ]
}

pub fn run_suite(config: &RunConfig) -> Result<BenchmarkResult, PerfError> {
    config.validate()?;

    let mut cases = Vec::with_capacity(available_cases().len());
    if selected(config, CASE_CANONICAL_JSON) {
        cases.push(canonical_json_case(config)?);
    }
    if selected(config, CASE_SESSION_STORAGE) {
        cases.push(session_storage_case(config)?);
    }
    if selected(config, CASE_STREAM_REDACTION) {
        cases.push(stream_redaction_case(config)?);
    }

    Ok(BenchmarkResult {
        schema_version: RESULT_SCHEMA_VERSION.to_owned(),
        suite: SuiteIdentity {
            id: SUITE_ID.to_owned(),
            version: SUITE_VERSION,
        },
        build: build_metadata(),
        process: process_metadata(),
        cases,
        resources: resource_metrics(),
    })
}

fn selected(config: &RunConfig, id: &str) -> bool {
    config.case.as_deref().is_none_or(|selected| selected == id)
}

fn canonical_json_case(config: &RunConfig) -> Result<CaseResult, PerfError> {
    const MESSAGE_COUNT: u64 = 48;
    const TEXT_BYTES: usize = 384;
    let messages = (1..=MESSAGE_COUNT)
        .map(|entry_id| CanonicalMessage {
            entry_id,
            parent_entry_id: entry_id.checked_sub(1).filter(|parent| *parent > 0),
            turn_id: TurnId::new(entry_id.div_ceil(2)),
            role: if entry_id % 2 == 0 {
                MessageRole::Assistant
            } else {
                MessageRole::User
            },
            content: vec![
                ContentBlock::Text {
                    text: deterministic_text(entry_id, TEXT_BYTES),
                },
                ContentBlock::Reasoning {
                    text: format!("deterministic reasoning block {entry_id:04}"),
                    signature: None,
                },
            ],
            created_at_unix_ms: 1_700_000_000_000 + entry_id,
            injection_receipts: Vec::new(),
        })
        .collect::<Vec<_>>();

    let measured = measure(config, || {
        let encoded = serde_json::to_vec(black_box(&messages)).map_err(|source| {
            PerfError::operation("failed to serialize canonical messages", source)
        })?;
        let decoded: Vec<CanonicalMessage> =
            serde_json::from_slice(black_box(&encoded)).map_err(|source| {
                PerfError::operation("failed to deserialize canonical messages", source)
            })?;
        let mut checksum = fnv1a64(&encoded);
        checksum = mix(checksum, decoded.len() as u64);
        checksum = mix(
            checksum,
            decoded.last().map_or(0, |message| message.entry_id),
        );
        Ok(black_box(checksum))
    })?;

    case_result(
        CASE_CANONICAL_JSON,
        BTreeMap::from([
            ("message_count".to_owned(), serde_json::json!(MESSAGE_COUNT)),
            (
                "text_bytes_per_message".to_owned(),
                serde_json::json!(TEXT_BYTES),
            ),
            (
                "operation".to_owned(),
                serde_json::json!("serialize+deserialize"),
            ),
        ]),
        config,
        measured,
    )
}

fn session_storage_case(config: &RunConfig) -> Result<CaseResult, PerfError> {
    const MESSAGE_COUNT: u64 = 8;
    const TEXT_BYTES: usize = 256;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .map_err(|source| PerfError::operation("failed to create Tokio runtime", source))?;

    let measured = measure(config, || {
        let store = SqliteSessionStore::open_in_memory().map_err(|source| {
            PerfError::operation("failed to open in-memory SQLite store", source)
        })?;
        let session_id = SessionId::new(1);
        let branch_id = BranchId::initial();
        let writer_id = EngineId::new(7);
        let lease_epoch = LeaseEpoch::initial();
        let header = SessionHeader {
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
            created_at_unix_ms: 1_700_000_000_000,
            updated_at_unix_ms: 1_700_000_000_000,
        };
        store
            .create_session(header, writer_id, lease_epoch)
            .map_err(|source| PerfError::operation("failed to create benchmark session", source))?;

        runtime.block_on(async {
            for entry_id in 1..=MESSAGE_COUNT {
                let message = CanonicalMessage {
                    entry_id,
                    parent_entry_id: entry_id.checked_sub(1).filter(|parent| *parent > 0),
                    turn_id: TurnId::new(entry_id.div_ceil(2)),
                    role: if entry_id % 2 == 0 {
                        MessageRole::Assistant
                    } else {
                        MessageRole::User
                    },
                    content: vec![ContentBlock::Text {
                        text: deterministic_text(entry_id, TEXT_BYTES),
                    }],
                    created_at_unix_ms: 1_700_000_000_000 + entry_id,
                    injection_receipts: Vec::new(),
                };
                let payload_json = serde_json::json!({
                    "kind": "oms_perf_fixture",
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
                    recorded_at_unix_ms: 1_700_000_000_000 + entry_id,
                };
                let fence = StorageFence {
                    session_id,
                    branch_id,
                    writer_id,
                    expected_rev: entry_id - 1,
                    expected_lease_epoch: lease_epoch,
                };
                store
                    .commit_exchange_atomic(&fence, message, journal, Vec::new())
                    .await
                    .map_err(|source| {
                        PerfError::operation("failed to commit benchmark exchange", source)
                    })?;
            }

            let parent = store
                .load_transcript(session_id, branch_id)
                .await
                .map_err(|source| {
                    PerfError::operation("failed to load parent transcript", source)
                })?;
            let child_id = SessionId::new(2);
            let child_header = store
                .fork_session(session_id, branch_id, child_id, Some("perf-fixture"))
                .map_err(|source| {
                    PerfError::operation("failed to fork benchmark session", source)
                })?;
            let child = store
                .load_transcript(child_id, BranchId::initial())
                .await
                .map_err(|source| {
                    PerfError::operation("failed to load child transcript", source)
                })?;
            let jsonl = store.export_jsonl_v4(session_id).map_err(|source| {
                PerfError::operation("failed to export benchmark session", source)
            })?;

            let parent_json = serde_json::to_vec(&parent).map_err(|source| {
                PerfError::operation("failed to serialize parent transcript", source)
            })?;
            let child_json = serde_json::to_vec(&child).map_err(|source| {
                PerfError::operation("failed to serialize child transcript", source)
            })?;
            let mut checksum = fnv1a64(&parent_json);
            checksum = mix(checksum, fnv1a64(&child_json));
            checksum = mix(checksum, jsonl.len() as u64);
            checksum = mix(checksum, jsonl.lines().count() as u64);
            checksum = mix(checksum, child_header.session_id.as_u64());
            Ok(black_box(checksum))
        })
    })?;

    case_result(
        CASE_SESSION_STORAGE,
        BTreeMap::from([
            ("message_count".to_owned(), serde_json::json!(MESSAGE_COUNT)),
            (
                "text_bytes_per_message".to_owned(),
                serde_json::json!(TEXT_BYTES),
            ),
            ("backend".to_owned(), serde_json::json!("sqlite_in_memory")),
            (
                "operations".to_owned(),
                serde_json::json!(["append", "read", "fork", "jsonl_v4_export"]),
            ),
        ]),
        config,
        measured,
    )
}

fn stream_redaction_case(config: &RunConfig) -> Result<CaseResult, PerfError> {
    const INPUT_BYTES: usize = 32 * 1024;
    const CHUNK_BYTES: usize = 31;
    let rules = vec![
        LiteralRule::new(b"sk-test-0123456789".to_vec(), b"[REDACTED]".to_vec()),
        LiteralRule::new(
            b"Bearer deterministic-token".to_vec(),
            b"Bearer [REDACTED]".to_vec(),
        ),
        LiteralRule::new(
            b"x-api-key=fixture-key".to_vec(),
            b"x-api-key=[REDACTED]".to_vec(),
        ),
        LiteralRule::new(b"fixture-key".to_vec(), b"[REDACTED]".to_vec()),
    ];
    let template =
        VerifiedMultiLiteralRedactor::new(rules, 64).map_err(|error| PerfError::Workload {
            context: "failed to construct redactor",
            detail: format!("{error:?}"),
        })?;
    let input = deterministic_redaction_input(INPUT_BYTES);

    let measured = measure(config, || {
        let mut redactor = template.clone();
        let mut output = Vec::with_capacity(input.len());
        for chunk in black_box(input.as_slice()).chunks(CHUNK_BYTES) {
            output.extend(redactor.push_chunk(chunk));
        }
        output.extend(redactor.finish());
        Ok(black_box(fnv1a64(&output)))
    })?;

    case_result(
        CASE_STREAM_REDACTION,
        BTreeMap::from([
            ("input_bytes".to_owned(), serde_json::json!(INPUT_BYTES)),
            ("chunk_bytes".to_owned(), serde_json::json!(CHUNK_BYTES)),
            ("rule_count".to_owned(), serde_json::json!(4)),
            ("max_pattern_bytes".to_owned(), serde_json::json!(64)),
        ]),
        config,
        measured,
    )
}

struct Measurement {
    samples_ns: Vec<u64>,
    checksum: u64,
}

fn measure<F>(config: &RunConfig, mut operation: F) -> Result<Measurement, PerfError>
where
    F: FnMut() -> Result<u64, PerfError>,
{
    let mut expected_checksum = None;
    for _ in 0..config.warmup_iterations {
        let checksum = black_box(operation()?);
        check_checksum(&mut expected_checksum, checksum)?;
    }

    let mut samples_ns = Vec::with_capacity(config.measured_iterations as usize);
    for _ in 0..config.measured_iterations {
        let started = Instant::now();
        let checksum = black_box(operation()?);
        let elapsed = started.elapsed();
        check_checksum(&mut expected_checksum, checksum)?;
        samples_ns.push(u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX));
    }

    Ok(Measurement {
        samples_ns,
        checksum: expected_checksum.unwrap_or_default(),
    })
}

fn check_checksum(expected: &mut Option<u64>, actual: u64) -> Result<(), PerfError> {
    match *expected {
        Some(value) if value != actual => Err(PerfError::ChecksumMismatch {
            expected: value,
            actual,
        }),
        Some(_) => Ok(()),
        None => {
            *expected = Some(actual);
            Ok(())
        }
    }
}

fn case_result(
    id: &str,
    parameters: BTreeMap<String, serde_json::Value>,
    config: &RunConfig,
    measurement: Measurement,
) -> Result<CaseResult, PerfError> {
    let summary = summarize_samples(&measurement.samples_ns)?;
    Ok(CaseResult {
        id: id.to_owned(),
        workload_version: WORKLOAD_VERSION,
        parameters,
        warmup_iterations: config.warmup_iterations,
        measured_iterations: config.measured_iterations,
        checksum: format!("{:016x}", measurement.checksum),
        timing: TimingResult {
            unit: "nanoseconds".to_owned(),
            samples_ns: measurement.samples_ns,
            summary,
        },
    })
}

fn deterministic_text(seed: u64, bytes: usize) -> String {
    let line = format!(
        "OMS deterministic transcript entry {seed:04}: preserve semantic content and tool context. "
    );
    line.as_bytes()
        .iter()
        .copied()
        .cycle()
        .take(bytes)
        .map(char::from)
        .collect()
}

fn deterministic_redaction_input(bytes: usize) -> Vec<u8> {
    const LINE: &[u8] = b"event key=sk-test-0123456789 auth='Bearer deterministic-token' x-api-key=fixture-key safe payload\n";
    LINE.iter().copied().cycle().take(bytes).collect()
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn mix(hash: u64, value: u64) -> u64 {
    hash.rotate_left(13) ^ value.wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_filter_runs_exactly_one_known_workload() {
        let result = run_suite(&RunConfig {
            warmup_iterations: 0,
            measured_iterations: 1,
            case: Some(CASE_CANONICAL_JSON.to_owned()),
        })
        .expect("filtered benchmark");
        assert_eq!(result.cases.len(), 1);
        assert_eq!(result.cases[0].id, CASE_CANONICAL_JSON);
    }

    #[test]
    fn unknown_case_is_rejected_before_running() {
        let error = run_suite(&RunConfig {
            warmup_iterations: 0,
            measured_iterations: 1,
            case: Some("unknown".to_owned()),
        })
        .expect_err("unknown case must fail");
        assert!(matches!(
            error,
            PerfError::UnknownCase { ref case, .. } if case == "unknown"
        ));
    }

    #[test]
    fn iteration_limits_validate_without_allocating_samples() {
        RunConfig {
            warmup_iterations: MAX_WARMUP_ITERATIONS,
            measured_iterations: MAX_ITERATIONS,
            case: Some(CASE_CANONICAL_JSON.to_owned()),
        }
        .validate()
        .expect("maximum iteration counts are accepted");

        let measured_error = RunConfig {
            warmup_iterations: 0,
            measured_iterations: MAX_ITERATIONS + 1,
            case: None,
        }
        .validate()
        .expect_err("first measured count over limit must fail");
        assert!(matches!(
            measured_error,
            PerfError::InvalidIterationCount {
                field: "measured iterations",
                value,
                max: MAX_ITERATIONS,
                ..
            } if value == MAX_ITERATIONS + 1
        ));

        let warmup_error = RunConfig {
            warmup_iterations: MAX_WARMUP_ITERATIONS + 1,
            measured_iterations: 1,
            case: None,
        }
        .validate()
        .expect_err("first warmup count over limit must fail");
        assert!(matches!(
            warmup_error,
            PerfError::InvalidIterationCount {
                field: "warmup iterations",
                value,
                max: MAX_WARMUP_ITERATIONS,
                ..
            } if value == MAX_WARMUP_ITERATIONS + 1
        ));
    }
}
