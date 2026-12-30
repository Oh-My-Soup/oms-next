//! Actual-binary startup measurements for the OMS terminal UI and first local tool call.

use std::{path::PathBuf, time::Duration};

use crate::{BenchmarkResult, PerfError};

pub const CASE_COLD_TUI_FIRST_FRAME: &str = "startup.cold_tui.first_frame.v1";
pub const CASE_WARM_TUI_FIRST_FRAME: &str = "startup.warm_tui.first_frame.v1";
pub const CASE_FIRST_LOCAL_TOOL_CALL: &str = "startup.first_local_tool_call.completed.v1";
pub const STARTUP_SUITE_ID: &str = "oms-release-startup";
pub const STARTUP_SUITE_VERSION: u32 = 1;

/// Configuration for the release-binary startup suite.
#[derive(Debug, Clone)]
pub struct StartupConfig {
    pub oms_binary: PathBuf,
    pub warmup_iterations: u32,
    pub measured_iterations: u32,
    pub timeout: Duration,
}

#[cfg(unix)]
pub(crate) mod fixture;
#[cfg(unix)]
pub(crate) mod process;
#[cfg(unix)]
mod provider;
#[cfg(unix)]
mod pty;

#[cfg(unix)]
mod unix {
    use std::{collections::BTreeMap, fs, path::Path, time::Duration};

    use super::{
        CASE_COLD_TUI_FIRST_FRAME, CASE_FIRST_LOCAL_TOOL_CALL, CASE_WARM_TUI_FIRST_FRAME,
        STARTUP_SUITE_ID, STARTUP_SUITE_VERSION, StartupConfig, fixture::StartupFixture,
        provider::measure_first_tool_call, pty::measure_tui_first_frame,
    };
    use crate::{
        BenchmarkResult, CaseResult, PerfError, SuiteIdentity, TimingResult,
        schema::{build_metadata, process_metadata, resource_metrics},
        summarize_samples,
    };

    const CAPTURE_LIMIT: usize = 64 * 1024;

    #[derive(Debug, Clone)]
    pub(crate) struct BinaryIdentity {
        pub(crate) path: std::path::PathBuf,
    }

    struct StartupCaseSpec<'a> {
        id: &'a str,
        milestone: &'a str,
        fixture_kind: &'a str,
        prime_iterations: u32,
        uses_pty: bool,
        checksum: &'a str,
    }

    /// Run cold and warm TUI first-frame measurements plus a first local tool-call measurement.
    pub(super) fn run(config: &StartupConfig) -> Result<BenchmarkResult, PerfError> {
        validate_config(config)?;
        let binary = identify_binary(&config.oms_binary)?;

        let cold_samples = run_cold_tui(config, &binary)?;
        let warm_samples = run_warm_tui(config, &binary)?;
        let tool_samples = run_first_tool(config, &binary)?;

        Ok(BenchmarkResult {
            schema_version: crate::RESULT_SCHEMA_VERSION.to_owned(),
            suite: SuiteIdentity {
                id: STARTUP_SUITE_ID.to_owned(),
                version: STARTUP_SUITE_VERSION,
            },
            build: build_metadata(),
            process: process_metadata(),
            cases: vec![
                startup_case(
                    &StartupCaseSpec {
                        id: CASE_COLD_TUI_FIRST_FRAME,
                        milestone: "first_rendered_offline_frame",
                        fixture_kind: "fresh_private_state_per_iteration",
                        prime_iterations: 0,
                        uses_pty: true,
                        checksum: "first-rendered-offline-frame/v1",
                    },
                    config,
                    cold_samples,
                )?,
                startup_case(
                    &StartupCaseSpec {
                        id: CASE_WARM_TUI_FIRST_FRAME,
                        milestone: "first_rendered_offline_frame",
                        fixture_kind: "persistent_config_loaded_and_reused",
                        prime_iterations: 1,
                        uses_pty: true,
                        checksum: "first-rendered-offline-frame/v1",
                    },
                    config,
                    warm_samples,
                )?,
                startup_case(
                    &StartupCaseSpec {
                        id: CASE_FIRST_LOCAL_TOOL_CALL,
                        milestone: "first_tool_result_received_by_provider",
                        fixture_kind: "fresh_private_state_per_iteration",
                        prime_iterations: 0,
                        uses_pty: false,
                        checksum: "first-local-tool-call-completed/v1",
                    },
                    config,
                    tool_samples,
                )?,
            ],
            resources: resource_metrics(),
        })
    }

    fn validate_config(config: &StartupConfig) -> Result<(), PerfError> {
        if config.measured_iterations == 0 || config.measured_iterations > crate::MAX_ITERATIONS {
            return Err(PerfError::InvalidIterationCount {
                field: "iterations",
                min: 1,
                max: crate::MAX_ITERATIONS,
                value: config.measured_iterations,
            });
        }
        if config.warmup_iterations > crate::MAX_WARMUP_ITERATIONS {
            return Err(PerfError::InvalidIterationCount {
                field: "warmup",
                min: 0,
                max: crate::MAX_WARMUP_ITERATIONS,
                value: config.warmup_iterations,
            });
        }
        if config.timeout.is_zero() || config.timeout > Duration::from_secs(120) {
            return Err(PerfError::Workload {
                context: "validate startup timeout",
                detail: format!(
                    "timeout must be between 1 ms and 120 s, got {} ms",
                    config.timeout.as_millis()
                ),
            });
        }
        Ok(())
    }

    fn identify_binary(path: &Path) -> Result<BinaryIdentity, PerfError> {
        let path = fs::canonicalize(path)
            .map_err(|source| PerfError::operation("resolve --oms-binary", source))?;
        let metadata = fs::metadata(&path)
            .map_err(|source| PerfError::operation("inspect --oms-binary", source))?;
        if !metadata.is_file() {
            return Err(PerfError::Workload {
                context: "inspect --oms-binary",
                detail: format!("{} is not a regular file", path.display()),
            });
        }
        Ok(BinaryIdentity { path })
    }

    fn run_cold_tui(
        config: &StartupConfig,
        binary: &BinaryIdentity,
    ) -> Result<Vec<u64>, PerfError> {
        let total = total_iterations(config, "plan cold startup iterations")?;
        let mut samples = Vec::with_capacity(config.measured_iterations as usize);
        for index in 0..total {
            let fixture = StartupFixture::new("cold")?;
            let elapsed = measure_tui_first_frame(binary, &fixture, config.timeout)?;
            if index >= config.warmup_iterations {
                samples.push(duration_ns(elapsed)?);
            }
        }
        Ok(samples)
    }

    fn run_warm_tui(
        config: &StartupConfig,
        binary: &BinaryIdentity,
    ) -> Result<Vec<u64>, PerfError> {
        let fixture = StartupFixture::new("warm")?;
        fixture.install_warm_config()?;
        let _prime = measure_tui_first_frame(binary, &fixture, config.timeout)?;
        fixture.assert_warm_config()?;
        for _ in 0..config.warmup_iterations {
            let _warmup = measure_tui_first_frame(binary, &fixture, config.timeout)?;
            fixture.assert_warm_config()?;
        }
        let mut samples = Vec::with_capacity(config.measured_iterations as usize);
        for _ in 0..config.measured_iterations {
            samples.push(duration_ns(measure_tui_first_frame(
                binary,
                &fixture,
                config.timeout,
            )?)?);
            fixture.assert_warm_config()?;
        }
        Ok(samples)
    }

    fn run_first_tool(
        config: &StartupConfig,
        binary: &BinaryIdentity,
    ) -> Result<Vec<u64>, PerfError> {
        let total = total_iterations(config, "plan tool startup iterations")?;
        let mut samples = Vec::with_capacity(config.measured_iterations as usize);
        for index in 0..total {
            let fixture = StartupFixture::new("tool")?;
            let elapsed = measure_first_tool_call(binary, &fixture, config.timeout)?;
            if index >= config.warmup_iterations {
                samples.push(duration_ns(elapsed)?);
            }
        }
        Ok(samples)
    }

    fn total_iterations(config: &StartupConfig, context: &'static str) -> Result<u32, PerfError> {
        config
            .warmup_iterations
            .checked_add(config.measured_iterations)
            .ok_or_else(|| PerfError::Workload {
                context,
                detail: "iteration count overflowed".to_owned(),
            })
    }

    fn startup_case(
        spec: &StartupCaseSpec<'_>,
        config: &StartupConfig,
        samples_ns: Vec<u64>,
    ) -> Result<CaseResult, PerfError> {
        let mut parameters = BTreeMap::from([
            ("fixture".to_owned(), serde_json::json!(spec.fixture_kind)),
            ("milestone".to_owned(), serde_json::json!(spec.milestone)),
            (
                "timeout_ms".to_owned(),
                serde_json::json!(u64::try_from(config.timeout.as_millis()).unwrap_or(u64::MAX)),
            ),
            (
                "prime_iterations".to_owned(),
                serde_json::json!(spec.prime_iterations),
            ),
            (
                "capture_limit_bytes".to_owned(),
                serde_json::json!(CAPTURE_LIMIT),
            ),
        ]);
        if spec.uses_pty {
            parameters.insert("pty_columns".to_owned(), serde_json::json!(120));
            parameters.insert("pty_rows".to_owned(), serde_json::json!(36));
        }

        Ok(CaseResult {
            id: spec.id.to_owned(),
            workload_version: 1,
            parameters,
            warmup_iterations: config.warmup_iterations,
            measured_iterations: config.measured_iterations,
            checksum: spec.checksum.to_owned(),
            timing: TimingResult {
                unit: "nanoseconds".to_owned(),
                summary: summarize_samples(&samples_ns)?,
                samples_ns,
            },
        })
    }

    fn duration_ns(duration: Duration) -> Result<u64, PerfError> {
        u64::try_from(duration.as_nanos()).map_err(|_| PerfError::Workload {
            context: "record startup timing",
            detail: "duration does not fit in u64 nanoseconds".to_owned(),
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn startup_result_round_trips_through_existing_schema() {
            let config = StartupConfig {
                oms_binary: std::path::PathBuf::from("/bin/false"),
                warmup_iterations: 1,
                measured_iterations: 2,
                timeout: Duration::from_secs(1),
            };
            let case = startup_case(
                &StartupCaseSpec {
                    id: CASE_COLD_TUI_FIRST_FRAME,
                    milestone: "first_rendered_offline_frame",
                    fixture_kind: "fresh_private_state_per_iteration",
                    prime_iterations: 0,
                    uses_pty: true,
                    checksum: "frame/v1",
                },
                &config,
                vec![1, 2],
            )
            .expect("startup case");
            let result = BenchmarkResult {
                schema_version: crate::RESULT_SCHEMA_VERSION.to_owned(),
                suite: SuiteIdentity {
                    id: STARTUP_SUITE_ID.to_owned(),
                    version: STARTUP_SUITE_VERSION,
                },
                build: build_metadata(),
                process: process_metadata(),
                cases: vec![case],
                resources: resource_metrics(),
            };
            let bytes = serde_json::to_vec(&result).expect("serialize");
            let decoded: BenchmarkResult = serde_json::from_slice(&bytes).expect("deserialize");
            assert_eq!(decoded, result);
        }

        #[test]
        fn local_tool_case_omits_pty_and_machine_identity_parameters() {
            let config = StartupConfig {
                oms_binary: std::path::PathBuf::from("/bin/false"),
                warmup_iterations: 0,
                measured_iterations: 1,
                timeout: Duration::from_secs(1),
            };
            let case = startup_case(
                &StartupCaseSpec {
                    id: CASE_FIRST_LOCAL_TOOL_CALL,
                    milestone: "first_tool_result_received_by_provider",
                    fixture_kind: "fresh_private_state_per_iteration",
                    prime_iterations: 0,
                    uses_pty: false,
                    checksum: "tool/v1",
                },
                &config,
                vec![1],
            )
            .expect("startup case");
            for field in [
                "pty_columns",
                "pty_rows",
                "binary_path",
                "binary_sha256",
                "binary_size_bytes",
                "machine_hostname",
                "kernel_release",
                "target_os",
                "target_arch",
            ] {
                assert!(!case.parameters.contains_key(field), "unexpected {field}");
            }
        }
    }
}

#[cfg(unix)]
pub fn run_startup_suite(config: &StartupConfig) -> Result<BenchmarkResult, PerfError> {
    unix::run(config)
}

#[cfg(not(unix))]
pub fn run_startup_suite(_config: &StartupConfig) -> Result<BenchmarkResult, PerfError> {
    Err(PerfError::Workload {
        context: "run startup benchmark",
        detail: "real PTY startup measurement is currently supported only on Unix".to_owned(),
    })
}
