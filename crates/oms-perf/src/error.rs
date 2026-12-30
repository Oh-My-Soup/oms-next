//! Typed failures produced by the performance harness and comparison tooling.

use std::{error::Error, io, path::PathBuf};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum PerfError {
    #[error("{field} must be between {min} and {max}, got {value}")]
    InvalidIterationCount {
        field: &'static str,
        value: u32,
        min: u32,
        max: u32,
    },

    #[error("unknown case '{case}'; available cases: {available}")]
    UnknownCase { case: String, available: String },

    #[error("at least one timing sample is required")]
    EmptyTimingSamples,

    #[error("timing sample count {count} exceeds the result schema limit of {max}")]
    TooManyTimingSamples { count: usize, max: u32 },

    #[error("relative budget must be finite and non-negative, got {value}")]
    InvalidRelativeBudget { value: f64 },

    #[error("comparison requires schema {required}; baseline={baseline}, candidate={candidate}")]
    SchemaVersionMismatch {
        required: &'static str,
        baseline: String,
        candidate: String,
    },

    #[error("{dataset} contains duplicate case id '{case_id}'")]
    DuplicateCaseId {
        dataset: &'static str,
        case_id: String,
    },

    #[error("comparison arithmetic for case '{case_id}' produced a non-finite {quantity}")]
    NonFiniteComparison {
        case_id: String,
        quantity: &'static str,
    },

    #[error("workload output changed between iterations: {expected:016x} != {actual:016x}")]
    ChecksumMismatch { expected: u64, actual: u64 },

    #[error("failed to open comparison result {}: {source}", path.display())]
    OpenResult {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("failed to read comparison result {}: {source}", path.display())]
    ReadResult {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error(
        "comparison result {} exceeds the {max_bytes}-byte input limit",
        path.display()
    )]
    ResultTooLarge { path: PathBuf, max_bytes: u64 },

    #[error("failed to parse comparison result {}: {source}", path.display())]
    ParseResult {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },

    #[error("failed to serialize JSON output: {source}")]
    SerializeJson {
        #[source]
        source: serde_json::Error,
    },

    #[error("failed to write output: {source}")]
    WriteOutput {
        #[source]
        source: io::Error,
    },

    #[error("{context}: {source}")]
    Operation {
        context: &'static str,
        #[source]
        source: Box<dyn Error + Send + Sync>,
    },

    #[error(
        "allocation timeout must be a whole number of seconds between 1 and {max_seconds}, got {milliseconds} ms"
    )]
    InvalidAllocationTimeout { milliseconds: u64, max_seconds: u64 },

    #[error("failed to spawn allocation worker {} for '{case}': {source}", worker.display())]
    AllocationWorkerSpawn {
        worker: PathBuf,
        case: String,
        #[source]
        source: io::Error,
    },

    #[error("failed to wait for allocation worker for '{case}': {source}")]
    AllocationWorkerWait {
        case: String,
        #[source]
        source: io::Error,
    },

    #[error("allocation worker {stream} for '{case}' exceeds the {max_bytes}-byte capture limit")]
    AllocationWorkerOutputTooLarge {
        case: String,
        stream: &'static str,
        max_bytes: usize,
    },

    #[error(
        "allocation worker for '{case}' exceeded its {timeout_seconds}-second timeout and was reaped"
    )]
    AllocationWorkerTimeout { case: String, timeout_seconds: u64 },

    #[error("allocation worker for '{case}' exited with {status}: {stderr}")]
    AllocationWorkerExit {
        case: String,
        status: String,
        stderr: String,
    },

    #[error("allocation worker for '{case}' returned malformed JSON: {source}")]
    AllocationWorkerJson {
        case: String,
        #[source]
        source: serde_json::Error,
    },

    #[error("allocation worker protocol violation for '{case}': {detail}")]
    AllocationWorkerProtocol { case: String, detail: String },

    #[error("allocation semantic checksum changed for '{case}': expected {expected}, got {actual}")]
    AllocationChecksumMismatch {
        case: String,
        expected: String,
        actual: String,
    },

    #[error("{context}: {detail}")]
    Workload {
        context: &'static str,
        detail: String,
    },
}

impl PerfError {
    pub(crate) fn operation<E>(context: &'static str, source: E) -> Self
    where
        E: Error + Send + Sync + 'static,
    {
        Self::Operation {
            context,
            source: Box::new(source),
        }
    }
}
