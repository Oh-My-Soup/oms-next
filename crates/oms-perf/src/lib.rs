#![forbid(unsafe_code)]
//! Deterministic workloads, result schemas, and comparison APIs for OMS performance checks.

mod allocation;
#[doc(hidden)]
pub mod allocation_worker;
mod compare;
mod error;
mod memory;
mod schema;
mod startup;
mod workloads;

pub const MAX_RESULT_BYTES: u64 = 1024 * 1024;
pub use allocation::{
    ALLOCATION_MAX_ITERATIONS, ALLOCATION_MAX_TIMEOUT_SECS, ALLOCATION_RESULT_SCHEMA_VERSION,
    ALLOCATION_SCOPE, ALLOCATION_SOURCE, ALLOCATION_SUITE_ID, ALLOCATION_SUITE_VERSION,
    ALLOCATION_WORKER_OUTPUT_LIMIT_BYTES, ALLOCATION_WORKER_PROTOCOL_VERSION,
    AllocationBenchmarkResult, AllocationCaseResult, AllocationConfig, AllocationMeasurement,
    AllocationSample, AllocationSuiteParameters, AllocationSupport, AllocationWorkerObservation,
    CASE_LOAD_TRANSCRIPT, CASE_PROMPT_PLAN, CASE_STATIC_TOOL_TURN, CASE_STREAMED_TURN,
    allocation_cases, run_allocation_suite,
};
pub use compare::{
    CaseComparison, ComparisonBudget, ComparisonReport, ComparisonStatus, compare_results,
};
pub use error::PerfError;
pub use memory::{
    CASE_ACTIVE_SESSION_RSS, CASE_IDLE_TUI_RSS, CASE_LONG_SESSION_RSS_GROWTH,
    CASE_SUBAGENTS_RSS_CURVE, MEMORY_MAX_ITERATIONS, MEMORY_MAX_SUBAGENTS, MEMORY_MAX_TIMEOUT_SECS,
    MEMORY_MAX_TURNS, MEMORY_MAX_WARMUP_ITERATIONS, MEMORY_RESULT_SCHEMA_VERSION, MEMORY_SUITE_ID,
    MEMORY_SUITE_VERSION, MemoryBenchmarkResult, MemoryCaseResult, MemoryCheckpointSample,
    MemoryCheckpointSummary, MemoryConfig, MemoryCoordinate, MemoryIterationResult,
    MemoryMeasurement, MemorySuiteParameters, MemorySupport, run_memory_suite,
    summarize_memory_iterations,
};
pub use schema::{
    BenchmarkResult, BuildMetadata, CaseResult, MetricSupport, OptionalResourceMetric,
    ProcessMetadata, RESULT_SCHEMA_VERSION, ResourceMetrics, SUITE_ID, SUITE_VERSION,
    SuiteIdentity, TimingResult, TimingSummary, summarize_samples,
};
pub use startup::{
    CASE_COLD_TUI_FIRST_FRAME, CASE_FIRST_LOCAL_TOOL_CALL, CASE_WARM_TUI_FIRST_FRAME,
    STARTUP_SUITE_ID, STARTUP_SUITE_VERSION, StartupConfig, run_startup_suite,
};
pub use workloads::{
    CASE_CANONICAL_JSON, CASE_SESSION_STORAGE, CASE_STREAM_REDACTION, MAX_ITERATIONS,
    MAX_WARMUP_ITERATIONS, RunConfig, available_cases, run_suite,
};
