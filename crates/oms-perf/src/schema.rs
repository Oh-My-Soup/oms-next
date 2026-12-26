//! Versioned benchmark result structures and timing summary calculations.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::PerfError;

pub const RESULT_SCHEMA_VERSION: &str = "oms-perf/v1";
pub const SUITE_ID: &str = "oms-core-hot-paths";
pub const SUITE_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchmarkResult {
    pub schema_version: String,
    pub suite: SuiteIdentity,
    pub build: BuildMetadata,
    pub process: ProcessMetadata,
    pub cases: Vec<CaseResult>,
    pub resources: ResourceMetrics,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuiteIdentity {
    pub id: String,
    pub version: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildMetadata {
    pub package_version: String,
    pub profile: String,
    pub target_os: String,
    pub target_arch: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision_lock_sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessMetadata {
    pub pid: u32,
    pub logical_cpus: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CaseResult {
    pub id: String,
    pub workload_version: u32,
    pub parameters: BTreeMap<String, serde_json::Value>,
    pub warmup_iterations: u32,
    pub measured_iterations: u32,
    pub checksum: String,
    pub timing: TimingResult,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimingResult {
    pub unit: String,
    pub samples_ns: Vec<u64>,
    pub summary: TimingSummary,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimingSummary {
    pub count: u32,
    pub min_ns: u64,
    pub max_ns: u64,
    pub mean_ns: f64,
    pub p50_ns: u64,
    pub p95_ns: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceMetrics {
    pub process_peak_rss_bytes: OptionalResourceMetric,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionalResourceMetric {
    pub support: MetricSupport,
    pub value: Option<u64>,
    pub unit: String,
    pub source: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricSupport {
    Supported,
    Unsupported,
}

pub fn summarize_samples(samples_ns: &[u64]) -> Result<TimingSummary, PerfError> {
    if samples_ns.is_empty() {
        return Err(PerfError::EmptyTimingSamples);
    }

    let mut sorted = samples_ns.to_vec();
    sorted.sort_unstable();
    let count = u32::try_from(sorted.len()).map_err(|_| PerfError::TooManyTimingSamples {
        count: sorted.len(),
        max: u32::MAX,
    })?;
    let sum = sorted.iter().map(|sample| u64_to_f64(*sample)).sum::<f64>();
    let min_ns = sorted.first().copied().unwrap_or_default();
    let max_ns = sorted.last().copied().unwrap_or_default();

    Ok(TimingSummary {
        count,
        min_ns,
        max_ns,
        mean_ns: sum / f64::from(count),
        p50_ns: nearest_rank(&sorted, 50),
        p95_ns: nearest_rank(&sorted, 95),
    })
}

pub(crate) fn u64_to_f64(value: u64) -> f64 {
    let high = u32::try_from(value >> 32).unwrap_or(0);
    let low = u32::try_from(value & u64::from(u32::MAX)).unwrap_or(0);
    f64::from(high).mul_add(4_294_967_296.0, f64::from(low))
}

fn nearest_rank(sorted: &[u64], percentile: usize) -> u64 {
    let numerator = percentile.saturating_mul(sorted.len());
    let rank = numerator.div_ceil(100).max(1);
    sorted.get(rank - 1).copied().unwrap_or_default()
}

pub(crate) fn build_metadata() -> BuildMetadata {
    BuildMetadata {
        package_version: env!("CARGO_PKG_VERSION").to_owned(),
        profile: if cfg!(debug_assertions) {
            "debug".to_owned()
        } else {
            "release".to_owned()
        },
        target_os: std::env::consts::OS.to_owned(),
        target_arch: std::env::consts::ARCH.to_owned(),
        git_revision: option_env!("OMS_GIT_REVISION").map(str::to_owned),
        revision_lock_sha256: option_env!("OMS_REVISION_LOCK_SHA256").map(str::to_owned),
    }
}

pub(crate) fn process_metadata() -> ProcessMetadata {
    ProcessMetadata {
        pid: std::process::id(),
        logical_cpus: std::thread::available_parallelism().ok().map(usize::from),
    }
}

pub(crate) fn resource_metrics() -> ResourceMetrics {
    ResourceMetrics {
        process_peak_rss_bytes: peak_rss_metric(),
    }
}

#[cfg(target_os = "linux")]
fn peak_rss_metric() -> OptionalResourceMetric {
    const SOURCE: &str = "/proc/self/status VmHWM (process-wide high-water mark)";
    let value = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status.lines().find_map(|line| {
                let rest = line.strip_prefix("VmHWM:")?.trim();
                let kib = rest.strip_suffix("kB")?.trim().parse::<u64>().ok()?;
                kib.checked_mul(1024)
            })
        });
    match value {
        Some(bytes) => OptionalResourceMetric {
            support: MetricSupport::Supported,
            value: Some(bytes),
            unit: "bytes".to_owned(),
            source: SOURCE.to_owned(),
        },
        None => OptionalResourceMetric {
            support: MetricSupport::Unsupported,
            value: None,
            unit: "bytes".to_owned(),
            source: format!("{SOURCE}; unavailable or unparseable"),
        },
    }
}

#[cfg(not(target_os = "linux"))]
fn peak_rss_metric() -> OptionalResourceMetric {
    OptionalResourceMetric {
        support: MetricSupport::Unsupported,
        value: None,
        unit: "bytes".to_owned(),
        source: "process peak RSS collection is implemented only for Linux /proc".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_uses_nearest_rank_percentiles() {
        let summary = summarize_samples(&[100, 1, 4, 3, 2]).expect("valid samples");
        assert_eq!(summary.count, 5);
        assert_eq!(summary.min_ns, 1);
        assert_eq!(summary.max_ns, 100);
        assert_eq!(summary.mean_ns, 22.0);
        assert_eq!(summary.p50_ns, 3);
        assert_eq!(summary.p95_ns, 100);

        let even = summarize_samples(&[1, 2, 3, 4]).expect("valid samples");
        assert_eq!(even.p50_ns, 2);
    }

    #[test]
    fn integer_to_float_conversion_preserves_u32_boundary() {
        assert_eq!(u64_to_f64(u64::from(u32::MAX) + 1), 4_294_967_296.0);
        assert!(u64_to_f64(u64::MAX).is_finite());
    }

    #[test]
    fn schema_round_trips_without_loss() {
        let result = BenchmarkResult {
            schema_version: RESULT_SCHEMA_VERSION.to_owned(),
            suite: SuiteIdentity {
                id: SUITE_ID.to_owned(),
                version: SUITE_VERSION,
            },
            build: build_metadata(),
            process: process_metadata(),
            cases: vec![CaseResult {
                id: "fixture".to_owned(),
                workload_version: 1,
                parameters: BTreeMap::from([("items".to_owned(), serde_json::json!(4))]),
                warmup_iterations: 1,
                measured_iterations: 2,
                checksum: "0123456789abcdef".to_owned(),
                timing: TimingResult {
                    unit: "nanoseconds".to_owned(),
                    samples_ns: vec![3, 5],
                    summary: summarize_samples(&[3, 5]).expect("valid samples"),
                },
            }],
            resources: ResourceMetrics {
                process_peak_rss_bytes: OptionalResourceMetric {
                    support: MetricSupport::Unsupported,
                    value: None,
                    unit: "bytes".to_owned(),
                    source: "fixture".to_owned(),
                },
            },
        };

        let encoded = serde_json::to_vec(&result).expect("serialize result");
        let decoded: BenchmarkResult = serde_json::from_slice(&encoded).expect("parse result");
        assert_eq!(decoded, result);
    }
}
