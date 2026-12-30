//! Rust global-allocator request measurements collected by a separate instrumented worker.

mod process;

use std::{collections::BTreeMap, path::PathBuf, time::Duration};

use serde::{Deserialize, Serialize};

use crate::{
    BuildMetadata, PerfError, ProcessMetadata, SuiteIdentity,
    schema::{build_metadata, process_metadata},
};

pub const ALLOCATION_RESULT_SCHEMA_VERSION: &str = "oms-perf-allocation/v1";
pub const ALLOCATION_WORKER_PROTOCOL_VERSION: &str = "oms-perf-allocation-worker/v1";
pub const ALLOCATION_SUITE_ID: &str = "oms-rust-allocator-requests";
pub const ALLOCATION_SUITE_VERSION: u32 = 1;
pub const ALLOCATION_MAX_ITERATIONS: u32 = 100;
pub const ALLOCATION_MAX_TIMEOUT_SECS: u64 = 120;
pub const ALLOCATION_WORKER_OUTPUT_LIMIT_BYTES: usize = 64 * 1024;
pub const ALLOCATION_SOURCE: &str = "stats_alloc 0.1.10 wrapping std::alloc::System";
pub const ALLOCATION_SCOPE: &str =
    "Rust global-allocator requests observed during the named operation";

pub const CASE_PROMPT_PLAN: &str = "alloc.prompt.plan_for_session.v1";
pub const CASE_LOAD_TRANSCRIPT: &str = "alloc.storage.load_transcript.v1";
pub const CASE_STREAMED_TURN: &str = "alloc.runtime.streamed_turn.v1";
pub const CASE_STATIC_TOOL_TURN: &str = "alloc.runtime.one_static_tool_turn.v1";

const PROMPT_OPERATION: &str = "oms_memory_local::PromptPlanner::plan_for_session";
const TRANSCRIPT_OPERATION: &str = "oms_sdk::SessionStore::load_transcript on oms_storage_sqlite::SqliteSessionStore, including Tokio scheduling and Rust-side rusqlite work";
const STREAMED_TURN_OPERATION: &str = "oms_runtime::SessionCoordinator::run_turn for one streamed provider turn through the real bounded runtime stream path";
const STATIC_TOOL_TURN_OPERATION: &str = "oms_runtime::SessionCoordinator::run_turn for one trusted-static tool turn through scheduling, authorization, journaling, and storage";

#[derive(Debug, Clone)]
pub struct AllocationConfig {
    pub worker: PathBuf,
    pub measured_iterations: u32,
    pub timeout: Duration,
    pub case: Option<String>,
}

impl AllocationConfig {
    pub fn validate(&self) -> Result<(), PerfError> {
        if !(1..=ALLOCATION_MAX_ITERATIONS).contains(&self.measured_iterations) {
            return Err(PerfError::InvalidIterationCount {
                field: "allocation iterations",
                value: self.measured_iterations,
                min: 1,
                max: ALLOCATION_MAX_ITERATIONS,
            });
        }
        let timeout_secs = self.timeout.as_secs();
        if self.timeout.subsec_nanos() != 0
            || !(1..=ALLOCATION_MAX_TIMEOUT_SECS).contains(&timeout_secs)
        {
            return Err(PerfError::InvalidAllocationTimeout {
                milliseconds: u64::try_from(self.timeout.as_millis()).unwrap_or(u64::MAX),
                max_seconds: ALLOCATION_MAX_TIMEOUT_SECS,
            });
        }
        if let Some(case) = self.case.as_deref() {
            if !allocation_cases().contains(&case) {
                return Err(PerfError::UnknownCase {
                    case: case.to_owned(),
                    available: allocation_cases().join(", "),
                });
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AllocationBenchmarkResult {
    pub schema_version: String,
    pub suite: SuiteIdentity,
    pub build: BuildMetadata,
    pub process: ProcessMetadata,
    pub measurement: AllocationMeasurement,
    pub parameters: AllocationSuiteParameters,
    pub cases: Vec<AllocationCaseResult>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllocationMeasurement {
    pub support: AllocationSupport,
    pub source: String,
    pub scope: String,
    pub unit: String,
    pub includes_native_allocations: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AllocationSupport {
    Supported,
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllocationSuiteParameters {
    pub measured_iterations: u32,
    pub timeout_secs: u64,
    pub worker_output_limit_bytes: usize,
    pub fresh_worker_per_operation: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllocationCaseResult {
    pub id: String,
    pub workload_version: u32,
    pub parameters: BTreeMap<String, serde_json::Value>,
    pub operation_boundary: String,
    pub semantic_checksum: String,
    pub semantic_bytes: BTreeMap<String, u64>,
    pub semantic_counts: BTreeMap<String, u64>,
    pub prime_operation_count: u32,
    pub samples: Vec<AllocationSample>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllocationSample {
    pub iteration: u32,
    pub allocation_calls: u64,
    pub reallocation_calls: u64,
    pub deallocation_calls: u64,
    pub allocated_bytes: u64,
    pub deallocated_bytes: u64,
    pub net_reallocated_bytes: i64,
}

/// One fresh worker's single-operation result. This is intentionally a private orchestration
/// protocol rather than the public aggregate result contract.
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllocationWorkerObservation {
    pub protocol_version: String,
    pub allocator_source: String,
    pub allocation_scope: String,
    pub includes_native_allocations: bool,
    pub case: AllocationCaseResult,
}

pub fn allocation_cases() -> &'static [&'static str] {
    &[
        CASE_PROMPT_PLAN,
        CASE_LOAD_TRANSCRIPT,
        CASE_STREAMED_TURN,
        CASE_STATIC_TOOL_TURN,
    ]
}

pub(crate) fn expected_operation(case: &str) -> Option<&'static str> {
    match case {
        CASE_PROMPT_PLAN => Some(PROMPT_OPERATION),
        CASE_LOAD_TRANSCRIPT => Some(TRANSCRIPT_OPERATION),
        CASE_STREAMED_TURN => Some(STREAMED_TURN_OPERATION),
        CASE_STATIC_TOOL_TURN => Some(STATIC_TOOL_TURN_OPERATION),
        _ => None,
    }
}

pub fn run_allocation_suite(
    config: &AllocationConfig,
) -> Result<AllocationBenchmarkResult, PerfError> {
    config.validate()?;
    let selected = allocation_cases().iter().copied().filter(|case| {
        config
            .case
            .as_deref()
            .is_none_or(|selected| selected == *case)
    });
    let mut cases = Vec::with_capacity(if config.case.is_some() {
        1
    } else {
        allocation_cases().len()
    });

    for case_id in selected {
        let mut merged: Option<AllocationCaseResult> = None;
        for iteration in 1..=config.measured_iterations {
            let observation = process::run_worker(
                &config.worker,
                case_id,
                config.timeout,
                ALLOCATION_WORKER_OUTPUT_LIMIT_BYTES,
            )?;
            validate_worker_observation(case_id, &observation)?;
            let mut observed_case = observation.case;
            let mut sample =
                observed_case
                    .samples
                    .pop()
                    .ok_or_else(|| PerfError::AllocationWorkerProtocol {
                        case: case_id.to_owned(),
                        detail: "worker returned no raw allocation sample".to_owned(),
                    })?;
            sample.iteration = iteration;

            match &mut merged {
                None => {
                    observed_case.samples.push(sample);
                    merged = Some(observed_case);
                }
                Some(accumulated) => {
                    ensure_semantics_match(accumulated, &observed_case)?;
                    accumulated.samples.push(sample);
                }
            }
        }
        cases.push(merged.ok_or_else(|| PerfError::AllocationWorkerProtocol {
            case: case_id.to_owned(),
            detail: "validated iteration count produced no worker observations".to_owned(),
        })?);
    }

    Ok(AllocationBenchmarkResult {
        schema_version: ALLOCATION_RESULT_SCHEMA_VERSION.to_owned(),
        suite: SuiteIdentity {
            id: ALLOCATION_SUITE_ID.to_owned(),
            version: ALLOCATION_SUITE_VERSION,
        },
        build: build_metadata(),
        process: process_metadata(),
        measurement: AllocationMeasurement {
            support: AllocationSupport::Supported,
            source: ALLOCATION_SOURCE.to_owned(),
            scope: ALLOCATION_SCOPE.to_owned(),
            unit: "allocator requests and bytes".to_owned(),
            includes_native_allocations: false,
        },
        parameters: AllocationSuiteParameters {
            measured_iterations: config.measured_iterations,
            timeout_secs: config.timeout.as_secs(),
            worker_output_limit_bytes: ALLOCATION_WORKER_OUTPUT_LIMIT_BYTES,
            fresh_worker_per_operation: true,
        },
        cases,
    })
}

fn validate_worker_observation(
    requested_case: &str,
    observation: &AllocationWorkerObservation,
) -> Result<(), PerfError> {
    if observation.protocol_version != ALLOCATION_WORKER_PROTOCOL_VERSION {
        return Err(PerfError::AllocationWorkerProtocol {
            case: requested_case.to_owned(),
            detail: format!(
                "unsupported protocol version '{}'; expected '{}'",
                observation.protocol_version, ALLOCATION_WORKER_PROTOCOL_VERSION
            ),
        });
    }
    if observation.allocator_source != ALLOCATION_SOURCE
        || observation.allocation_scope != ALLOCATION_SCOPE
        || observation.includes_native_allocations
    {
        return Err(PerfError::AllocationWorkerProtocol {
            case: requested_case.to_owned(),
            detail:
                "worker returned an unexpected allocator source, scope, or native-allocation claim"
                    .to_owned(),
        });
    }
    let case = &observation.case;
    if case.id != requested_case {
        return Err(PerfError::AllocationWorkerProtocol {
            case: requested_case.to_owned(),
            detail: format!("worker returned case '{}'", case.id),
        });
    }
    if case.workload_version != 1 {
        return Err(PerfError::AllocationWorkerProtocol {
            case: requested_case.to_owned(),
            detail: format!("worker returned workload version {}", case.workload_version),
        });
    }
    if case.operation_boundary != expected_operation(requested_case).unwrap_or_default() {
        return Err(PerfError::AllocationWorkerProtocol {
            case: requested_case.to_owned(),
            detail: "worker returned an unexpected operation boundary".to_owned(),
        });
    }
    if case.prime_operation_count != 1 {
        return Err(PerfError::AllocationWorkerProtocol {
            case: requested_case.to_owned(),
            detail: format!(
                "worker returned prime-operation count {}; expected 1",
                case.prime_operation_count
            ),
        });
    }
    if case.samples.len() != 1 {
        return Err(PerfError::AllocationWorkerProtocol {
            case: requested_case.to_owned(),
            detail: format!(
                "worker returned {} samples; exactly one operation is required",
                case.samples.len()
            ),
        });
    }
    if case.semantic_checksum.is_empty() || case.semantic_bytes.is_empty() {
        return Err(PerfError::AllocationWorkerProtocol {
            case: requested_case.to_owned(),
            detail: "worker omitted semantic checksum or semantic-byte evidence".to_owned(),
        });
    }
    Ok(())
}

fn ensure_semantics_match(
    expected: &AllocationCaseResult,
    actual: &AllocationCaseResult,
) -> Result<(), PerfError> {
    if expected.semantic_checksum != actual.semantic_checksum {
        return Err(PerfError::AllocationChecksumMismatch {
            case: expected.id.clone(),
            expected: expected.semantic_checksum.clone(),
            actual: actual.semantic_checksum.clone(),
        });
    }
    let metadata_matches = expected.id == actual.id
        && expected.workload_version == actual.workload_version
        && expected.parameters == actual.parameters
        && expected.operation_boundary == actual.operation_boundary
        && expected.semantic_bytes == actual.semantic_bytes
        && expected.semantic_counts == actual.semantic_counts
        && expected.prime_operation_count == actual.prime_operation_count;
    if !metadata_matches {
        return Err(PerfError::AllocationWorkerProtocol {
            case: expected.id.clone(),
            detail: "worker semantic metadata changed between fresh invocations".to_owned(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocation_schema_round_trips_without_loss() {
        let result = AllocationBenchmarkResult {
            schema_version: ALLOCATION_RESULT_SCHEMA_VERSION.to_owned(),
            suite: SuiteIdentity {
                id: ALLOCATION_SUITE_ID.to_owned(),
                version: ALLOCATION_SUITE_VERSION,
            },
            build: build_metadata(),
            process: process_metadata(),
            measurement: AllocationMeasurement {
                support: AllocationSupport::Supported,
                source: ALLOCATION_SOURCE.to_owned(),
                scope: ALLOCATION_SCOPE.to_owned(),
                unit: "allocator requests and bytes".to_owned(),
                includes_native_allocations: false,
            },
            parameters: AllocationSuiteParameters {
                measured_iterations: 1,
                timeout_secs: 5,
                worker_output_limit_bytes: ALLOCATION_WORKER_OUTPUT_LIMIT_BYTES,
                fresh_worker_per_operation: true,
            },
            cases: vec![AllocationCaseResult {
                id: CASE_PROMPT_PLAN.to_owned(),
                workload_version: 1,
                parameters: BTreeMap::from([("budget_bytes".to_owned(), serde_json::json!(4096))]),
                operation_boundary: PROMPT_OPERATION.to_owned(),
                semantic_checksum: "abc".to_owned(),
                semantic_bytes: BTreeMap::from([("frozen_prompt_total_bytes".to_owned(), 31)]),
                semantic_counts: BTreeMap::from([("prompt_segment_count".to_owned(), 1)]),
                prime_operation_count: 1,
                samples: vec![AllocationSample {
                    iteration: 1,
                    allocation_calls: 2,
                    reallocation_calls: 3,
                    deallocation_calls: 4,
                    allocated_bytes: 5,
                    deallocated_bytes: 6,
                    net_reallocated_bytes: -7,
                }],
            }],
        };
        let encoded = serde_json::to_vec(&result).expect("serialize allocation result");
        let decoded: AllocationBenchmarkResult =
            serde_json::from_slice(&encoded).expect("parse allocation result");
        assert_eq!(decoded, result);
    }

    #[test]
    fn allocation_config_enforces_every_bound_and_exact_case_ids() {
        let mut config = AllocationConfig {
            worker: PathBuf::from("worker"),
            measured_iterations: 1,
            timeout: Duration::from_secs(1),
            case: None,
        };
        assert!(config.validate().is_ok());
        config.measured_iterations = ALLOCATION_MAX_ITERATIONS;
        config.timeout = Duration::from_secs(ALLOCATION_MAX_TIMEOUT_SECS);
        config.case = Some(CASE_STATIC_TOOL_TURN.to_owned());
        assert!(config.validate().is_ok());

        config.measured_iterations = 0;
        assert!(config.validate().is_err());
        config.measured_iterations = ALLOCATION_MAX_ITERATIONS + 1;
        assert!(config.validate().is_err());
        config.measured_iterations = 1;
        config.timeout = Duration::ZERO;
        assert!(config.validate().is_err());
        config.timeout = Duration::from_secs(ALLOCATION_MAX_TIMEOUT_SECS + 1);
        assert!(config.validate().is_err());
        config.timeout = Duration::from_millis(1_500);
        assert!(config.validate().is_err());
        config.timeout = Duration::from_secs(1);
        config.case = Some(format!("{CASE_PROMPT_PLAN}.prefix"));
        assert!(matches!(
            config.validate(),
            Err(PerfError::UnknownCase { .. })
        ));
    }
    #[cfg(unix)]
    fn write_script(directory: &tempfile::TempDir, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let path = directory.path().join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write fake worker");
        let mut permissions = std::fs::metadata(&path)
            .expect("fake worker metadata")
            .permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&path, permissions).expect("make fake worker executable");
        path
    }

    #[cfg(unix)]
    fn valid_worker_body(checksum_setup: &str) -> String {
        use std::fmt::Write as _;
        let mut body = String::from("case_id=\"$2\"\ncase \"$case_id\" in\n");
        for case in allocation_cases() {
            writeln!(
                body,
                "  '{case}') operation='{}';;",
                expected_operation(case).expect("known operation")
            )
            .expect("write fake worker case arm");
        }
        body.push_str("  *) exit 9;;\nesac\n");
        body.push_str(checksum_setup);
        body.push_str(
            r#"
cat <<JSON
{"protocol_version":"oms-perf-allocation-worker/v1","allocator_source":"stats_alloc 0.1.10 wrapping std::alloc::System","allocation_scope":"Rust global-allocator requests observed during the named operation","includes_native_allocations":false,"case":{"id":"$case_id","workload_version":1,"parameters":{},"operation_boundary":"$operation","semantic_checksum":"$checksum","semantic_bytes":{"fixture_output_bytes":1},"semantic_counts":{},"prime_operation_count":1,"samples":[{"iteration":1,"allocation_calls":1,"reallocation_calls":2,"deallocation_calls":3,"allocated_bytes":4,"deallocated_bytes":5,"net_reallocated_bytes":-6}]}}
JSON
"#,
        );
        body
    }

    #[cfg(unix)]
    fn process_config(
        worker: PathBuf,
        iterations: u32,
        case: Option<&str>,
        timeout_secs: u64,
    ) -> AllocationConfig {
        AllocationConfig {
            worker,
            measured_iterations: iterations,
            timeout: Duration::from_secs(timeout_secs),
            case: case.map(str::to_owned),
        }
    }

    #[cfg(unix)]
    #[test]
    fn parent_filters_exact_case_and_runs_every_case_when_omitted() {
        let directory = tempfile::tempdir().expect("temp directory");
        let worker = write_script(
            &directory,
            "valid-worker",
            &valid_worker_body("checksum=\"checksum-$case_id\"\n"),
        );
        let selected = run_allocation_suite(&process_config(
            worker.clone(),
            2,
            Some(CASE_STREAMED_TURN),
            5,
        ))
        .expect("run selected allocation case");
        assert_eq!(selected.cases.len(), 1);
        assert_eq!(selected.cases[0].id, CASE_STREAMED_TURN);
        assert_eq!(selected.cases[0].samples.len(), 2);

        let all = run_allocation_suite(&process_config(worker, 1, None, 5))
            .expect("run all allocation cases");
        assert_eq!(
            all.cases
                .iter()
                .map(|case| case.id.as_str())
                .collect::<Vec<_>>(),
            allocation_cases()
        );
    }

    #[cfg(unix)]
    #[test]
    fn parent_rejects_malformed_and_oversized_worker_output() {
        let directory = tempfile::tempdir().expect("temp directory");
        let malformed = write_script(&directory, "malformed-worker", "printf 'not-json'");
        let malformed_error = process::run_worker(
            &malformed,
            CASE_PROMPT_PLAN,
            Duration::from_secs(5),
            ALLOCATION_WORKER_OUTPUT_LIMIT_BYTES,
        )
        .expect_err("malformed worker output must fail");
        assert!(
            matches!(malformed_error, PerfError::AllocationWorkerJson { .. }),
            "{malformed_error:?}"
        );

        let oversized = write_script(
            &directory,
            "oversized-worker",
            "i=0\nwhile [ \"$i\" -le 65536 ]; do printf x; i=$((i + 1)); done",
        );
        let oversized_error = process::run_worker(
            &oversized,
            CASE_PROMPT_PLAN,
            Duration::from_secs(5),
            ALLOCATION_WORKER_OUTPUT_LIMIT_BYTES,
        )
        .expect_err("oversized worker output must fail");
        assert!(matches!(
            oversized_error,
            PerfError::AllocationWorkerOutputTooLarge {
                stream: "stdout",
                ..
            }
        ));
        let oversized_stderr = write_script(
            &directory,
            "oversized-stderr-worker",
            "i=0\nwhile [ \"$i\" -le 65536 ]; do printf x >&2; i=$((i + 1)); done",
        );
        let oversized_stderr_error = process::run_worker(
            &oversized_stderr,
            CASE_PROMPT_PLAN,
            Duration::from_secs(5),
            ALLOCATION_WORKER_OUTPUT_LIMIT_BYTES,
        )
        .expect_err("oversized worker stderr must fail");
        assert!(matches!(
            oversized_stderr_error,
            PerfError::AllocationWorkerOutputTooLarge {
                stream: "stderr",
                ..
            }
        ));
    }

    #[cfg(unix)]
    #[test]
    fn parent_rejects_timeout_nonzero_exit_and_checksum_mismatch() {
        let directory = tempfile::tempdir().expect("temp directory");
        let timeout = write_script(&directory, "timeout-worker", "sleep 60");
        let timeout_error = process::run_worker(
            &timeout,
            CASE_PROMPT_PLAN,
            Duration::from_secs(1),
            ALLOCATION_WORKER_OUTPUT_LIMIT_BYTES,
        )
        .expect_err("timed out worker must fail");
        assert!(
            matches!(timeout_error, PerfError::AllocationWorkerTimeout { .. }),
            "{timeout_error:?}"
        );

        let nonzero = write_script(
            &directory,
            "nonzero-worker",
            "printf 'worker failed' >&2\nexit 7",
        );
        let exit_error = process::run_worker(
            &nonzero,
            CASE_PROMPT_PLAN,
            Duration::from_secs(5),
            ALLOCATION_WORKER_OUTPUT_LIMIT_BYTES,
        )
        .expect_err("nonzero worker must fail");
        assert!(matches!(exit_error, PerfError::AllocationWorkerExit { .. }));

        let state = directory.path().join("checksum-state");
        let checksum_setup = format!(
            "if [ -e '{}' ]; then checksum=second; else : >'{}'; checksum=first; fi\n",
            state.display(),
            state.display()
        );
        let inconsistent = write_script(
            &directory,
            "checksum-worker",
            &valid_worker_body(&checksum_setup),
        );
        let checksum_error =
            run_allocation_suite(&process_config(inconsistent, 2, Some(CASE_PROMPT_PLAN), 5))
                .expect_err("inconsistent checksum must fail");
        assert!(matches!(
            checksum_error,
            PerfError::AllocationChecksumMismatch { .. }
        ));
    }

    #[cfg(unix)]
    #[test]
    fn timeout_reaps_the_worker_process() {
        use rustix::{
            io::Errno,
            process::{Pid, test_kill_process},
        };

        let directory = tempfile::tempdir().expect("temp directory");
        let pid_file = directory.path().join("worker.pid");
        let worker = write_script(
            &directory,
            "cleanup-worker",
            &format!("printf '%s' \"$$\" >'{}'\nsleep 60", pid_file.display()),
        );
        let error = process::run_worker(
            &worker,
            CASE_PROMPT_PLAN,
            Duration::from_secs(1),
            ALLOCATION_WORKER_OUTPUT_LIMIT_BYTES,
        )
        .expect_err("worker must time out");
        assert!(matches!(error, PerfError::AllocationWorkerTimeout { .. }));
        let raw_pid = std::fs::read_to_string(pid_file)
            .expect("read worker pid")
            .parse::<i32>()
            .expect("parse worker pid");
        let pid = Pid::from_raw(raw_pid).expect("positive worker pid");
        assert!(matches!(test_kill_process(pid), Err(Errno::SRCH)));
    }
}
