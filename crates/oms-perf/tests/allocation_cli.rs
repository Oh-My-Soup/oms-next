//! End-to-end JSON contract for the parent allocation command and instrumented worker.

use std::process::Command;

use oms_perf::{ALLOCATION_RESULT_SCHEMA_VERSION, AllocationBenchmarkResult, CASE_PROMPT_PLAN};

#[test]
fn allocation_json_mode_is_clean_and_case_filter_is_exact() {
    let output = Command::new(env!("CARGO_BIN_EXE_oms-perf"))
        .args([
            "allocations",
            "--worker",
            env!("CARGO_BIN_EXE_oms-perf-alloc-worker"),
            "--case",
            CASE_PROMPT_PLAN,
            "--iterations",
            "1",
            "--timeout-secs",
            "30",
            "--format",
            "json",
        ])
        .output()
        .expect("run allocation benchmark");

    assert!(
        output.status.success(),
        "allocation CLI failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stderr, Vec::<u8>::new());
    let result: AllocationBenchmarkResult =
        serde_json::from_slice(&output.stdout).expect("JSON-only allocation stdout");
    assert_eq!(result.schema_version, ALLOCATION_RESULT_SCHEMA_VERSION);
    assert!(!result.measurement.includes_native_allocations);
    assert_eq!(result.cases.len(), 1);
    assert_eq!(result.cases[0].id, CASE_PROMPT_PLAN);
    assert_eq!(result.cases[0].samples.len(), 1);
}
