//! End-to-end checks for the `oms-perf` command-line JSON contract.

use std::process::Command;

use oms_perf::{BenchmarkResult, CASE_STREAM_REDACTION, RESULT_SCHEMA_VERSION};

#[test]
fn json_mode_is_clean_and_case_filter_is_exact() {
    let output = Command::new(env!("CARGO_BIN_EXE_oms-perf"))
        .args([
            "--format",
            "json",
            "--warmup",
            "0",
            "--iterations",
            "1",
            "--case",
            CASE_STREAM_REDACTION,
        ])
        .output()
        .expect("run oms-perf");

    assert!(output.status.success());
    assert_eq!(output.stderr, Vec::<u8>::new());
    let result: BenchmarkResult = serde_json::from_slice(&output.stdout).expect("JSON-only stdout");
    assert_eq!(result.schema_version, RESULT_SCHEMA_VERSION);
    assert_eq!(result.cases.len(), 1);
    assert_eq!(result.cases[0].id, CASE_STREAM_REDACTION);
    assert_eq!(result.cases[0].measured_iterations, 1);
}
