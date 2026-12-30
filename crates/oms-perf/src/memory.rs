//! Real-process resident-memory measurements with a separate machine-readable contract.

use std::{collections::BTreeMap, path::PathBuf, time::Duration};

use serde::{Deserialize, Serialize};

use crate::{BuildMetadata, PerfError, ProcessMetadata, SuiteIdentity};

pub const MEMORY_RESULT_SCHEMA_VERSION: &str = "oms-perf-memory/v1";
pub const MEMORY_SUITE_ID: &str = "oms-release-memory";
pub const MEMORY_SUITE_VERSION: u32 = 1;
pub const CASE_IDLE_TUI_RSS: &str = "memory.idle_tui.rss.v1";
pub const CASE_ACTIVE_SESSION_RSS: &str = "memory.active_session.rss.v1";
pub const CASE_LONG_SESSION_RSS_GROWTH: &str = "memory.long_session.rss_growth.v1";
pub const CASE_SUBAGENTS_RSS_CURVE: &str = "memory.subagents.rss_curve.v1";
pub const MEMORY_MAX_WARMUP_ITERATIONS: u32 = 5;
pub const MEMORY_MAX_ITERATIONS: u32 = 20;
pub const MEMORY_MAX_TURNS: u32 = 64;
pub const MEMORY_MAX_SUBAGENTS: u32 = 8;
pub const MEMORY_MAX_TIMEOUT_SECS: u64 = 120;

#[derive(Debug, Clone)]
pub struct MemoryConfig {
    pub oms_binary: PathBuf,
    pub warmup_iterations: u32,
    pub measured_iterations: u32,
    pub turns: u32,
    pub subagents: u32,
    pub timeout: Duration,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryBenchmarkResult {
    pub schema_version: String,
    pub suite: SuiteIdentity,
    pub build: BuildMetadata,
    pub process: ProcessMetadata,
    pub measurement: MemoryMeasurement,
    pub parameters: MemorySuiteParameters,
    pub cases: Vec<MemoryCaseResult>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryMeasurement {
    pub support: MemorySupport,
    pub source: String,
    pub scope: String,
    pub aggregation: String,
    pub unit: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemorySupport {
    Supported,
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemorySuiteParameters {
    pub warmup_iterations: u32,
    pub measured_iterations: u32,
    pub turns: u32,
    pub subagents: u32,
    pub timeout_secs: u64,
    pub pty_columns: u16,
    pub pty_rows: u16,
    pub terminal_capture_limit_bytes: usize,
    pub http_request_limit_bytes: usize,
    pub process_limit: usize,
    pub stability_retries: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryCaseResult {
    pub id: String,
    pub workload_version: u32,
    pub parameters: BTreeMap<String, serde_json::Value>,
    pub warmup_iterations: u32,
    pub measured_iterations: u32,
    pub semantic_checksum: String,
    pub iterations: Vec<MemoryIterationResult>,
    pub summaries: Vec<MemoryCheckpointSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryIterationResult {
    pub iteration: u32,
    pub checkpoints: Vec<MemoryCheckpointSample>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct MemoryCoordinate {
    pub kind: String,
    pub value: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryCheckpointSample {
    pub coordinate: MemoryCoordinate,
    pub rss_bytes: u64,
    pub process_count: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryCheckpointSummary {
    pub coordinate: MemoryCoordinate,
    pub count: u32,
    pub min_rss_bytes: u64,
    pub max_rss_bytes: u64,
    pub mean_rss_bytes: f64,
    pub p50_rss_bytes: u64,
    pub p95_rss_bytes: u64,
    pub min_process_count: u32,
    pub max_process_count: u32,
}

pub fn summarize_memory_iterations(
    iterations: &[MemoryIterationResult],
) -> Result<Vec<MemoryCheckpointSummary>, PerfError> {
    if iterations.is_empty() {
        return Err(PerfError::Workload {
            context: "summarize memory samples",
            detail: "at least one measured iteration is required".to_owned(),
        });
    }
    let expected = &iterations
        .first()
        .ok_or_else(|| PerfError::Workload {
            context: "summarize memory samples",
            detail: "at least one measured iteration is required".to_owned(),
        })?
        .checkpoints;
    if expected.is_empty() {
        return Err(PerfError::Workload {
            context: "summarize memory samples",
            detail: "at least one checkpoint is required".to_owned(),
        });
    }
    for iteration in iterations {
        let same_coordinates = iteration.checkpoints.len() == expected.len()
            && iteration
                .checkpoints
                .iter()
                .zip(expected)
                .all(|(actual, expected)| actual.coordinate == expected.coordinate);
        if !same_coordinates {
            return Err(PerfError::Workload {
                context: "summarize memory samples",
                detail: format!(
                    "iteration {} has different checkpoint coordinates",
                    iteration.iteration
                ),
            });
        }
    }

    expected
        .iter()
        .map(|sample| sample.coordinate.clone())
        .enumerate()
        .map(|(checkpoint_index, coordinate)| {
            let mut rss = Vec::with_capacity(iterations.len());
            let mut process_counts = Vec::with_capacity(iterations.len());
            for iteration in iterations {
                let sample = iteration.checkpoints.get(checkpoint_index).ok_or_else(|| {
                    PerfError::Workload {
                        context: "summarize memory samples",
                        detail: "validated checkpoint disappeared".to_owned(),
                    }
                })?;
                rss.push(sample.rss_bytes);
                process_counts.push(sample.process_count);
            }
            rss.sort_unstable();
            process_counts.sort_unstable();
            let count = u32::try_from(rss.len()).map_err(|_| PerfError::Workload {
                context: "summarize memory samples",
                detail: "sample count does not fit in u32".to_owned(),
            })?;
            let sum = rss
                .iter()
                .map(|value| crate::schema::u64_to_f64(*value))
                .sum::<f64>();
            let min_rss_bytes = rss.first().copied().ok_or_else(|| PerfError::Workload {
                context: "summarize memory samples",
                detail: "validated RSS samples disappeared".to_owned(),
            })?;
            let max_rss_bytes = rss.last().copied().unwrap_or(min_rss_bytes);
            let min_process_count =
                process_counts
                    .first()
                    .copied()
                    .ok_or_else(|| PerfError::Workload {
                        context: "summarize memory samples",
                        detail: "validated process-count samples disappeared".to_owned(),
                    })?;
            let max_process_count = process_counts.last().copied().unwrap_or(min_process_count);
            Ok(MemoryCheckpointSummary {
                coordinate,
                count,
                min_rss_bytes,
                max_rss_bytes,
                mean_rss_bytes: sum / f64::from(count),
                p50_rss_bytes: nearest_rank(&rss, 50),
                p95_rss_bytes: nearest_rank(&rss, 95),
                min_process_count,
                max_process_count,
            })
        })
        .collect()
}

fn nearest_rank(sorted: &[u64], percentile: usize) -> u64 {
    let rank = percentile.saturating_mul(sorted.len()).div_ceil(100).max(1);
    sorted.get(rank - 1).copied().unwrap_or_default()
}

fn validate_config(config: &MemoryConfig) -> Result<(), PerfError> {
    validate_u32(
        "warmup",
        config.warmup_iterations,
        0,
        MEMORY_MAX_WARMUP_ITERATIONS,
    )?;
    validate_u32(
        "iterations",
        config.measured_iterations,
        1,
        MEMORY_MAX_ITERATIONS,
    )?;
    validate_u32("turns", config.turns, 1, MEMORY_MAX_TURNS)?;
    validate_u32("subagents", config.subagents, 1, MEMORY_MAX_SUBAGENTS)?;
    let seconds = config.timeout.as_secs();
    if config.timeout.subsec_nanos() != 0 || !(1..=MEMORY_MAX_TIMEOUT_SECS).contains(&seconds) {
        return Err(PerfError::Workload {
            context: "validate memory timeout",
            detail: format!(
                "timeout must be a whole number of seconds between 1 and {MEMORY_MAX_TIMEOUT_SECS}, got {} ms",
                config.timeout.as_millis()
            ),
        });
    }
    Ok(())
}

fn validate_u32(field: &'static str, value: u32, min: u32, max: u32) -> Result<(), PerfError> {
    if !(min..=max).contains(&value) {
        return Err(PerfError::InvalidIterationCount {
            field,
            value,
            min,
            max,
        });
    }
    Ok(())
}

#[cfg(target_os = "linux")]
mod linux;

pub fn run_memory_suite(config: &MemoryConfig) -> Result<MemoryBenchmarkResult, PerfError> {
    validate_config(config)?;
    run_memory_suite_platform(config)
}

#[cfg(target_os = "linux")]
fn run_memory_suite_platform(config: &MemoryConfig) -> Result<MemoryBenchmarkResult, PerfError> {
    linux::run(config)
}

#[cfg(not(target_os = "linux"))]
fn run_memory_suite_platform(_config: &MemoryConfig) -> Result<MemoryBenchmarkResult, PerfError> {
    Err(PerfError::Workload {
        context: "run memory benchmark",
        detail:
            "real process-tree RSS measurement is supported only on Linux with /proc; no result was emitted"
                .to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(iteration: u32, values: &[(u32, u64, u32)]) -> MemoryIterationResult {
        MemoryIterationResult {
            iteration,
            checkpoints: values
                .iter()
                .map(|(turn, rss_bytes, process_count)| MemoryCheckpointSample {
                    coordinate: MemoryCoordinate {
                        kind: "turn".to_owned(),
                        value: *turn,
                    },
                    rss_bytes: *rss_bytes,
                    process_count: *process_count,
                })
                .collect(),
        }
    }

    #[test]
    fn memory_result_round_trips_without_timing_fields() {
        let iterations = vec![sample(0, &[(0, 10, 1), (2, 30, 2)])];
        let result = MemoryBenchmarkResult {
            schema_version: MEMORY_RESULT_SCHEMA_VERSION.to_owned(),
            suite: SuiteIdentity {
                id: MEMORY_SUITE_ID.to_owned(),
                version: MEMORY_SUITE_VERSION,
            },
            build: crate::schema::build_metadata(),
            process: crate::schema::process_metadata(),
            measurement: MemoryMeasurement {
                support: MemorySupport::Supported,
                source: "/proc/<pid>/smaps_rollup Rss".to_owned(),
                scope: "identity-verified descendant process tree".to_owned(),
                aggregation: "sum of resident set size across members".to_owned(),
                unit: "bytes".to_owned(),
            },
            parameters: MemorySuiteParameters {
                warmup_iterations: 0,
                measured_iterations: 1,
                turns: 2,
                subagents: 1,
                timeout_secs: 1,
                pty_columns: 120,
                pty_rows: 36,
                terminal_capture_limit_bytes: 65_536,
                http_request_limit_bytes: 2_097_152,
                process_limit: 64,
                stability_retries: 3,
            },
            cases: vec![MemoryCaseResult {
                id: CASE_LONG_SESSION_RSS_GROWTH.to_owned(),
                workload_version: 1,
                parameters: BTreeMap::new(),
                warmup_iterations: 0,
                measured_iterations: 1,
                semantic_checksum: "abc".to_owned(),
                summaries: summarize_memory_iterations(&iterations).expect("summaries"),
                iterations,
            }],
        };
        let bytes = serde_json::to_vec(&result).expect("serialize");
        let text = std::str::from_utf8(&bytes).expect("utf8");
        assert!(!text.contains("timing"));
        let decoded: MemoryBenchmarkResult = serde_json::from_slice(&bytes).expect("deserialize");
        assert_eq!(decoded, result);
    }

    #[test]
    fn summaries_are_per_coordinate_and_use_nearest_rank() {
        let iterations = vec![
            sample(0, &[(0, 40, 2), (2, 100, 3)]),
            sample(1, &[(0, 10, 1), (2, 90, 4)]),
            sample(2, &[(0, 20, 3), (2, 110, 2)]),
        ];
        let summaries = summarize_memory_iterations(&iterations).expect("summaries");
        assert_eq!(summaries[0].min_rss_bytes, 10);
        assert_eq!(summaries[0].p50_rss_bytes, 20);
        assert_eq!(summaries[0].p95_rss_bytes, 40);
        assert_eq!(summaries[0].min_process_count, 1);
        assert_eq!(summaries[0].max_process_count, 3);
        assert_eq!(summaries[1].mean_rss_bytes, 100.0);
    }

    #[test]
    fn library_validation_enforces_memory_bounds_before_platform_dispatch() {
        let mut config = MemoryConfig {
            oms_binary: PathBuf::from("missing"),
            warmup_iterations: 0,
            measured_iterations: 1,
            turns: 1,
            subagents: 1,
            timeout: Duration::from_secs(1),
        };
        config.turns = MEMORY_MAX_TURNS + 1;
        assert!(
            run_memory_suite(&config)
                .unwrap_err()
                .to_string()
                .contains("turns")
        );
        config.turns = 1;
        config.timeout = Duration::from_millis(1500);
        assert!(
            run_memory_suite(&config)
                .unwrap_err()
                .to_string()
                .contains("whole number")
        );
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn supported_bounds_still_return_a_precise_platform_error() {
        let config = MemoryConfig {
            oms_binary: PathBuf::from("unused"),
            warmup_iterations: 0,
            measured_iterations: 1,
            turns: 1,
            subagents: 1,
            timeout: Duration::from_secs(1),
        };
        let error = run_memory_suite(&config).expect_err("platform is unsupported");
        let text = error.to_string();
        assert!(text.contains("only on Linux with /proc"));
        assert!(text.contains("no result was emitted"));
    }
}
