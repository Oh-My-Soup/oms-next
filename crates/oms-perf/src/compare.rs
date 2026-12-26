//! Compatibility checks and budget-based classification for benchmark result comparisons.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{
    PerfError,
    schema::{BenchmarkResult, RESULT_SCHEMA_VERSION, u64_to_f64},
};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ComparisonBudget {
    pub relative: f64,
    pub absolute_ns: u64,
}

impl ComparisonBudget {
    pub fn validate(self) -> Result<Self, PerfError> {
        if !self.relative.is_finite() || self.relative < 0.0 {
            return Err(PerfError::InvalidRelativeBudget {
                value: self.relative,
            });
        }
        Ok(self)
    }

    fn allowed_delta_ns(self, case_id: &str, baseline_ns: f64) -> Result<f64, PerfError> {
        let allowed = (baseline_ns * self.relative).max(u64_to_f64(self.absolute_ns));
        if !allowed.is_finite() {
            return Err(PerfError::NonFiniteComparison {
                case_id: case_id.to_owned(),
                quantity: "allowed delta",
            });
        }
        Ok(allowed)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComparisonReport {
    pub schema_version: String,
    pub baseline_suite: String,
    pub candidate_suite: String,
    pub budget: ComparisonBudget,
    pub cases: Vec<CaseComparison>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CaseComparison {
    pub id: String,
    pub metric: String,
    pub status: ComparisonStatus,
    pub baseline: Option<f64>,
    pub candidate: Option<f64>,
    pub delta: Option<f64>,
    pub relative_delta: Option<f64>,
    pub allowed_delta: Option<f64>,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonStatus {
    Regression,
    Improvement,
    Unchanged,
    MissingMetric,
    IncompatibleWorkload,
}

pub fn compare_results(
    baseline: &BenchmarkResult,
    candidate: &BenchmarkResult,
    budget: ComparisonBudget,
) -> Result<ComparisonReport, PerfError> {
    let budget = budget.validate()?;
    if baseline.schema_version != RESULT_SCHEMA_VERSION
        || candidate.schema_version != RESULT_SCHEMA_VERSION
    {
        return Err(PerfError::SchemaVersionMismatch {
            required: RESULT_SCHEMA_VERSION,
            baseline: baseline.schema_version.clone(),
            candidate: candidate.schema_version.clone(),
        });
    }

    ensure_unique_case_ids("baseline", baseline)?;
    ensure_unique_case_ids("candidate", candidate)?;
    let suites_compatible = baseline.suite == candidate.suite;

    let baseline_cases = baseline
        .cases
        .iter()
        .map(|case| (case.id.as_str(), case))
        .collect::<BTreeMap<_, _>>();
    let candidate_cases = candidate
        .cases
        .iter()
        .map(|case| (case.id.as_str(), case))
        .collect::<BTreeMap<_, _>>();
    let ids = baseline_cases
        .keys()
        .chain(candidate_cases.keys())
        .copied()
        .collect::<BTreeSet<_>>();

    let mut cases = Vec::with_capacity(ids.len());
    for id in ids {
        let pair = (baseline_cases.get(id), candidate_cases.get(id));
        let comparison = match pair {
            (Some(baseline_case), Some(candidate_case)) => {
                let baseline_mean = baseline_case.timing.summary.mean_ns;
                let candidate_mean = candidate_case.timing.summary.mean_ns;
                if finite_non_negative(baseline_mean).is_none()
                    || finite_non_negative(candidate_mean).is_none()
                {
                    classify_timing(id, baseline_mean, candidate_mean, budget)?
                } else {
                    let incompatibility = if !suites_compatible {
                        Some("suite identity or version differs")
                    } else if baseline_case.workload_version != candidate_case.workload_version
                        || baseline_case.parameters != candidate_case.parameters
                    {
                        Some("workload version or parameters differ")
                    } else if baseline_case.checksum != candidate_case.checksum {
                        Some("workload output checksum differs")
                    } else if baseline_case.timing.unit != candidate_case.timing.unit {
                        Some("timing units differ")
                    } else {
                        None
                    };
                    if let Some(detail) = incompatibility {
                        CaseComparison {
                            id: id.to_owned(),
                            metric: "timing.mean_ns".to_owned(),
                            status: ComparisonStatus::IncompatibleWorkload,
                            baseline: Some(baseline_mean),
                            candidate: Some(candidate_mean),
                            delta: None,
                            relative_delta: None,
                            allowed_delta: None,
                            detail: detail.to_owned(),
                        }
                    } else {
                        classify_timing(id, baseline_mean, candidate_mean, budget)?
                    }
                }
            }
            (baseline_case, candidate_case) => CaseComparison {
                id: id.to_owned(),
                metric: "timing.mean_ns".to_owned(),
                status: ComparisonStatus::MissingMetric,
                baseline: baseline_case
                    .and_then(|case| finite_non_negative(case.timing.summary.mean_ns)),
                candidate: candidate_case
                    .and_then(|case| finite_non_negative(case.timing.summary.mean_ns)),
                delta: None,
                relative_delta: None,
                allowed_delta: None,
                detail: if baseline_case.is_none() {
                    "case is missing from baseline".to_owned()
                } else {
                    "case is missing from candidate".to_owned()
                },
            },
        };
        cases.push(comparison);
    }

    Ok(ComparisonReport {
        schema_version: "oms-perf-comparison/v1".to_owned(),
        baseline_suite: baseline.suite.id.clone(),
        candidate_suite: candidate.suite.id.clone(),
        budget,
        cases,
    })
}

fn ensure_unique_case_ids(
    dataset: &'static str,
    result: &BenchmarkResult,
) -> Result<(), PerfError> {
    let mut ids = BTreeSet::new();
    for case in &result.cases {
        if !ids.insert(case.id.as_str()) {
            return Err(PerfError::DuplicateCaseId {
                dataset,
                case_id: case.id.clone(),
            });
        }
    }
    Ok(())
}

fn classify_timing(
    id: &str,
    baseline: f64,
    candidate: f64,
    budget: ComparisonBudget,
) -> Result<CaseComparison, PerfError> {
    let baseline_value = finite_non_negative(baseline);
    let candidate_value = finite_non_negative(candidate);
    if baseline_value.is_none() || candidate_value.is_none() {
        return Ok(CaseComparison {
            id: id.to_owned(),
            metric: "timing.mean_ns".to_owned(),
            status: ComparisonStatus::MissingMetric,
            baseline: baseline_value,
            candidate: candidate_value,
            delta: None,
            relative_delta: None,
            allowed_delta: None,
            detail: "timing metric is not a finite non-negative value".to_owned(),
        });
    }

    let delta = candidate - baseline;
    let allowed = budget.allowed_delta_ns(id, baseline)?;
    let status = if delta > allowed {
        ComparisonStatus::Regression
    } else if delta < -allowed {
        ComparisonStatus::Improvement
    } else {
        ComparisonStatus::Unchanged
    };
    let relative_delta = if baseline == 0.0 {
        None
    } else {
        let relative = delta / baseline;
        if !relative.is_finite() {
            return Err(PerfError::NonFiniteComparison {
                case_id: id.to_owned(),
                quantity: "relative delta",
            });
        }
        Some(relative)
    };

    Ok(CaseComparison {
        id: id.to_owned(),
        metric: "timing.mean_ns".to_owned(),
        status,
        baseline: Some(baseline),
        candidate: Some(candidate),
        delta: Some(delta),
        relative_delta,
        allowed_delta: Some(allowed),
        detail: "allowed delta is max(relative budget, absolute budget)".to_owned(),
    })
}

fn finite_non_negative(value: f64) -> Option<f64> {
    (value.is_finite() && value >= 0.0).then_some(value)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::schema::{
        BenchmarkResult, BuildMetadata, CaseResult, MetricSupport, OptionalResourceMetric,
        ProcessMetadata, ResourceMetrics, SuiteIdentity, TimingResult, TimingSummary,
    };

    fn result(mean: f64, parameter: u64) -> BenchmarkResult {
        BenchmarkResult {
            schema_version: RESULT_SCHEMA_VERSION.to_owned(),
            suite: SuiteIdentity {
                id: "suite".to_owned(),
                version: 1,
            },
            build: BuildMetadata {
                package_version: "1".to_owned(),
                profile: "test".to_owned(),
                target_os: "test".to_owned(),
                target_arch: "test".to_owned(),
                git_revision: None,
                revision_lock_sha256: None,
            },
            process: ProcessMetadata {
                pid: 1,
                logical_cpus: Some(1),
            },
            cases: vec![CaseResult {
                id: "case".to_owned(),
                workload_version: 1,
                parameters: BTreeMap::from([("items".to_owned(), serde_json::json!(parameter))]),
                warmup_iterations: 0,
                measured_iterations: 1,
                checksum: "0".to_owned(),
                timing: TimingResult {
                    unit: "nanoseconds".to_owned(),
                    samples_ns: vec![1],
                    summary: TimingSummary {
                        count: 1,
                        min_ns: 1,
                        max_ns: 1,
                        mean_ns: mean,
                        p50_ns: 1,
                        p95_ns: 1,
                    },
                },
            }],
            resources: ResourceMetrics {
                process_peak_rss_bytes: OptionalResourceMetric {
                    support: MetricSupport::Unsupported,
                    value: None,
                    unit: "bytes".to_owned(),
                    source: "test".to_owned(),
                },
            },
        }
    }

    #[test]
    fn budget_boundaries_are_inclusive() {
        let budget = ComparisonBudget {
            relative: 0.10,
            absolute_ns: 5,
        };
        let at_upper =
            compare_results(&result(100.0, 4), &result(110.0, 4), budget).expect("comparison");
        assert_eq!(at_upper.cases[0].status, ComparisonStatus::Unchanged);

        let regression =
            compare_results(&result(100.0, 4), &result(110.01, 4), budget).expect("comparison");
        assert_eq!(regression.cases[0].status, ComparisonStatus::Regression);

        let at_lower =
            compare_results(&result(100.0, 4), &result(90.0, 4), budget).expect("comparison");
        assert_eq!(at_lower.cases[0].status, ComparisonStatus::Unchanged);

        let improvement =
            compare_results(&result(100.0, 4), &result(89.99, 4), budget).expect("comparison");
        assert_eq!(improvement.cases[0].status, ComparisonStatus::Improvement);
    }

    #[test]
    fn absolute_budget_boundary_is_inclusive() {
        let budget = ComparisonBudget {
            relative: 0.0,
            absolute_ns: 10,
        };
        let report =
            compare_results(&result(100.0, 4), &result(110.0, 4), budget).expect("comparison");
        assert_eq!(report.cases[0].status, ComparisonStatus::Unchanged);
    }

    #[test]
    fn changed_parameters_are_incompatible() {
        let report = compare_results(
            &result(100.0, 4),
            &result(100.0, 5),
            ComparisonBudget {
                relative: 0.0,
                absolute_ns: 0,
            },
        )
        .expect("comparison");
        assert_eq!(
            report.cases[0].status,
            ComparisonStatus::IncompatibleWorkload
        );
    }

    #[test]
    fn changed_suite_or_checksum_is_incompatible() {
        let baseline = result(100.0, 4);
        let mut changed_suite = baseline.clone();
        changed_suite.suite.version += 1;
        let suite_report = compare_results(
            &baseline,
            &changed_suite,
            ComparisonBudget {
                relative: 0.0,
                absolute_ns: 0,
            },
        )
        .expect("comparison");
        assert_eq!(
            suite_report.cases[0].status,
            ComparisonStatus::IncompatibleWorkload
        );

        let mut changed_checksum = baseline.clone();
        changed_checksum.cases[0].checksum = "different".to_owned();
        let checksum_report = compare_results(
            &baseline,
            &changed_checksum,
            ComparisonBudget {
                relative: 0.0,
                absolute_ns: 0,
            },
        )
        .expect("comparison");
        assert_eq!(
            checksum_report.cases[0].status,
            ComparisonStatus::IncompatibleWorkload
        );
    }

    #[test]
    fn duplicate_case_ids_are_rejected() {
        let baseline = result(100.0, 4);
        let mut duplicate = baseline.clone();
        duplicate.cases.push(duplicate.cases[0].clone());
        let error = compare_results(
            &duplicate,
            &baseline,
            ComparisonBudget {
                relative: 0.0,
                absolute_ns: 0,
            },
        )
        .expect_err("duplicate IDs must fail");
        assert!(matches!(
            error,
            PerfError::DuplicateCaseId {
                dataset: "baseline",
                ref case_id
            } if case_id == "case"
        ));
    }

    #[test]
    fn absent_case_is_a_missing_metric() {
        let baseline = result(100.0, 4);
        let mut candidate = result(100.0, 4);
        candidate.cases.clear();
        let report = compare_results(
            &baseline,
            &candidate,
            ComparisonBudget {
                relative: 0.0,
                absolute_ns: 0,
            },
        )
        .expect("comparison");
        assert_eq!(report.cases[0].status, ComparisonStatus::MissingMetric);
    }

    #[test]
    fn non_finite_budget_has_a_typed_error() {
        let error = ComparisonBudget {
            relative: f64::INFINITY,
            absolute_ns: 0,
        }
        .validate()
        .expect_err("infinite budget must fail");
        assert!(matches!(
            error,
            PerfError::InvalidRelativeBudget { value } if value.is_infinite()
        ));
    }

    #[test]
    fn non_finite_timing_is_an_explicit_missing_metric() {
        let report = compare_results(
            &result(f64::INFINITY, 4),
            &result(100.0, 4),
            ComparisonBudget {
                relative: 0.0,
                absolute_ns: 0,
            },
        )
        .expect("non-finite source metric is classified");
        let case = &report.cases[0];
        assert_eq!(case.status, ComparisonStatus::MissingMetric);
        assert_eq!(case.baseline, None);
        assert_eq!(case.candidate, Some(100.0));
        assert_eq!(case.delta, None);
    }

    #[test]
    fn non_finite_comparison_arithmetic_has_typed_errors() {
        let allowed_error = compare_results(
            &result(f64::MAX, 4),
            &result(f64::MAX, 4),
            ComparisonBudget {
                relative: f64::MAX,
                absolute_ns: 0,
            },
        )
        .expect_err("overflowing allowed delta must fail");
        assert!(matches!(
            allowed_error,
            PerfError::NonFiniteComparison {
                quantity: "allowed delta",
                ..
            }
        ));

        let relative_error = compare_results(
            &result(f64::MIN_POSITIVE, 4),
            &result(f64::MAX, 4),
            ComparisonBudget {
                relative: 0.0,
                absolute_ns: 0,
            },
        )
        .expect_err("overflowing relative delta must fail");
        assert!(matches!(
            relative_error,
            PerfError::NonFiniteComparison {
                quantity: "relative delta",
                ..
            }
        ));
    }
}
