#![forbid(unsafe_code)]
//! Deterministic workloads, result schemas, and comparison APIs for OMS performance checks.

mod compare;
mod error;
mod schema;
mod workloads;

pub const MAX_RESULT_BYTES: u64 = 1024 * 1024;

pub use compare::{
    CaseComparison, ComparisonBudget, ComparisonReport, ComparisonStatus, compare_results,
};
pub use error::PerfError;
pub use schema::{
    BenchmarkResult, BuildMetadata, CaseResult, MetricSupport, OptionalResourceMetric,
    ProcessMetadata, RESULT_SCHEMA_VERSION, ResourceMetrics, SUITE_ID, SUITE_VERSION,
    SuiteIdentity, TimingResult, TimingSummary, summarize_samples,
};
pub use workloads::{
    CASE_CANONICAL_JSON, CASE_SESSION_STORAGE, CASE_STREAM_REDACTION, MAX_ITERATIONS,
    MAX_WARMUP_ITERATIONS, RunConfig, available_cases, run_suite,
};
