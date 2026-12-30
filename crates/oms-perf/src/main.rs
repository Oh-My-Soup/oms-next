#![forbid(unsafe_code)]
//! Command-line entry point for running and comparing deterministic OMS performance workloads.

use std::{
    fs::File,
    io::{self, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

use clap::{Args, Parser, Subcommand, ValueEnum};
use oms_perf::{
    ALLOCATION_MAX_ITERATIONS, ALLOCATION_MAX_TIMEOUT_SECS, AllocationBenchmarkResult,
    AllocationConfig, BenchmarkResult, ComparisonBudget, ComparisonReport, MAX_ITERATIONS,
    MAX_RESULT_BYTES, MAX_WARMUP_ITERATIONS, MEMORY_MAX_ITERATIONS, MEMORY_MAX_SUBAGENTS,
    MEMORY_MAX_TIMEOUT_SECS, MEMORY_MAX_TURNS, MEMORY_MAX_WARMUP_ITERATIONS, MemoryBenchmarkResult,
    MemoryConfig, PerfError, RunConfig, StartupConfig, compare_results, run_allocation_suite,
    run_memory_suite, run_startup_suite, run_suite,
};
use serde::Serialize;

#[derive(Debug, Parser)]
#[command(
    name = "oms-perf",
    version,
    about = "Deterministic OMS performance harness"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    #[command(flatten)]
    benchmark: BenchmarkArgs,
}

#[derive(Debug, Args)]
struct BenchmarkArgs {
    #[arg(
        long,
        default_value_t = 2,
        value_parser = clap::value_parser!(u32).range(0..=i64::from(MAX_WARMUP_ITERATIONS))
    )]
    warmup: u32,

    #[arg(
        long,
        default_value_t = 10,
        value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_ITERATIONS))
    )]
    iterations: u32,

    #[arg(long)]
    case: Option<String>,

    #[arg(long, value_enum, default_value_t = OutputFormat::Human)]
    format: OutputFormat,
}

#[derive(Debug, Args)]
struct StartupArgs {
    /// Actual optimized oms-next executable to launch for every measurement.
    #[arg(long, value_name = "PATH")]
    oms_binary: PathBuf,

    #[arg(
        long,
        default_value_t = 1,
        value_parser = clap::value_parser!(u32).range(0..=i64::from(MAX_WARMUP_ITERATIONS))
    )]
    warmup: u32,

    #[arg(
        long,
        default_value_t = 3,
        value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_ITERATIONS))
    )]
    iterations: u32,

    /// Deadline for each spawned TUI or single-turn process.
    #[arg(
        long,
        default_value_t = 20,
        value_parser = clap::value_parser!(u64).range(1..=120)
    )]
    timeout_secs: u64,

    #[arg(long, value_enum, default_value_t = OutputFormat::Human)]
    format: OutputFormat,
}

#[derive(Debug, Args)]
struct MemoryArgs {
    /// Actual optimized oms-next executable to launch for every measurement.
    #[arg(long, value_name = "PATH")]
    oms_binary: PathBuf,

    #[arg(
        long,
        default_value_t = 1,
        value_parser = clap::value_parser!(u32).range(0..=i64::from(MEMORY_MAX_WARMUP_ITERATIONS))
    )]
    warmup: u32,

    #[arg(
        long,
        default_value_t = 3,
        value_parser = clap::value_parser!(u32).range(1..=i64::from(MEMORY_MAX_ITERATIONS))
    )]
    iterations: u32,

    #[arg(
        long,
        default_value_t = 16,
        value_parser = clap::value_parser!(u32).range(1..=i64::from(MEMORY_MAX_TURNS))
    )]
    turns: u32,

    #[arg(
        long,
        default_value_t = 4,
        value_parser = clap::value_parser!(u32).range(1..=i64::from(MEMORY_MAX_SUBAGENTS))
    )]
    subagents: u32,

    #[arg(
        long,
        default_value_t = 30,
        value_parser = clap::value_parser!(u64).range(1..=MEMORY_MAX_TIMEOUT_SECS)
    )]
    timeout_secs: u64,

    #[arg(long, value_enum, default_value_t = OutputFormat::Human)]
    format: OutputFormat,
}

#[derive(Debug, Args)]
struct AllocationArgs {
    /// Dedicated `oms-perf-alloc-worker` executable instrumented with `stats_alloc`.
    #[arg(long, value_name = "PATH")]
    worker: PathBuf,

    #[arg(
        long,
        default_value_t = 1,
        value_parser = clap::value_parser!(u32).range(1..=i64::from(ALLOCATION_MAX_ITERATIONS))
    )]
    iterations: u32,

    #[arg(long)]
    case: Option<String>,

    #[arg(
        long,
        default_value_t = 30,
        value_parser = clap::value_parser!(u64).range(1..=ALLOCATION_MAX_TIMEOUT_SECS)
    )]
    timeout_secs: u64,

    #[arg(long, value_enum, default_value_t = OutputFormat::Human)]
    format: OutputFormat,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Measure actual release-binary startup milestones without external network access.
    Startup(StartupArgs),
    /// Measure real optimized oms-next process-tree resident memory on Linux.
    Memory(MemoryArgs),
    /// Measure Rust global-allocator requests in one fresh instrumented worker per operation.
    Allocations(AllocationArgs),
    Compare {
        baseline: PathBuf,
        candidate: PathBuf,

        #[arg(long, default_value_t = 0.05)]
        relative_budget: f64,

        #[arg(long, default_value_t = 0)]
        absolute_budget_ns: u64,

        #[arg(long, value_enum, default_value_t = OutputFormat::Human)]
        format: OutputFormat,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum OutputFormat {
    Human,
    Json,
}

fn main() -> ExitCode {
    match execute(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            drop(writeln!(io::stderr().lock(), "oms-perf: {error}"));
            ExitCode::from(2)
        }
    }
}

fn execute(cli: Cli) -> Result<(), PerfError> {
    match cli.command {
        Some(Command::Compare {
            baseline,
            candidate,
            relative_budget,
            absolute_budget_ns,
            format,
        }) => {
            let baseline = read_result(&baseline)?;
            let candidate = read_result(&candidate)?;
            let report = compare_results(
                &baseline,
                &candidate,
                ComparisonBudget {
                    relative: relative_budget,
                    absolute_ns: absolute_budget_ns,
                },
            )?;
            emit_comparison(&report, format)
        }
        Some(Command::Startup(args)) => {
            let result = run_startup_suite(&StartupConfig {
                oms_binary: args.oms_binary,
                warmup_iterations: args.warmup,
                measured_iterations: args.iterations,
                timeout: Duration::from_secs(args.timeout_secs),
            })?;
            emit_result(&result, args.format)
        }
        Some(Command::Memory(args)) => {
            let result = run_memory_suite(&MemoryConfig {
                oms_binary: args.oms_binary,
                warmup_iterations: args.warmup,
                measured_iterations: args.iterations,
                turns: args.turns,
                subagents: args.subagents,
                timeout: Duration::from_secs(args.timeout_secs),
            })?;
            emit_memory_result(&result, args.format)
        }
        Some(Command::Allocations(args)) => {
            let result = run_allocation_suite(&AllocationConfig {
                worker: args.worker,
                measured_iterations: args.iterations,
                timeout: Duration::from_secs(args.timeout_secs),
                case: args.case,
            })?;
            emit_allocation_result(&result, args.format)
        }
        None => {
            let result = run_suite(&RunConfig {
                warmup_iterations: cli.benchmark.warmup,
                measured_iterations: cli.benchmark.iterations,
                case: cli.benchmark.case,
            })?;
            emit_result(&result, cli.benchmark.format)
        }
    }
}

fn read_result(path: &Path) -> Result<BenchmarkResult, PerfError> {
    let file = File::open(path).map_err(|source| PerfError::OpenResult {
        path: path.to_path_buf(),
        source,
    })?;
    read_result_from(BufReader::new(file), path)
}

fn read_result_from(reader: impl Read, path: &Path) -> Result<BenchmarkResult, PerfError> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_RESULT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| PerfError::ReadResult {
            path: path.to_path_buf(),
            source,
        })?;
    let bytes_read = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if bytes_read > MAX_RESULT_BYTES {
        return Err(PerfError::ResultTooLarge {
            path: path.to_path_buf(),
            max_bytes: MAX_RESULT_BYTES,
        });
    }
    serde_json::from_slice(&bytes).map_err(|source| PerfError::ParseResult {
        path: path.to_path_buf(),
        source,
    })
}

fn emit_result(result: &BenchmarkResult, format: OutputFormat) -> Result<(), PerfError> {
    match format {
        OutputFormat::Json => emit_json(result),
        OutputFormat::Human => {
            let mut stdout = io::stdout().lock();
            writeln!(
                stdout,
                "{} v{} ({})",
                result.suite.id, result.suite.version, result.schema_version
            )
            .map_err(|source| PerfError::WriteOutput { source })?;
            for case in &result.cases {
                writeln!(
                    stdout,
                    "{:<28} mean {:>12.0} ns  p50 {:>10}  p95 {:>10}  n={}  checksum={}",
                    case.id,
                    case.timing.summary.mean_ns,
                    case.timing.summary.p50_ns,
                    case.timing.summary.p95_ns,
                    case.measured_iterations,
                    case.checksum
                )
                .map_err(|source| PerfError::WriteOutput { source })?;
            }
            let rss = &result.resources.process_peak_rss_bytes;
            match rss.value {
                Some(value) => writeln!(stdout, "process peak RSS: {value} bytes ({})", rss.source),
                None => writeln!(stdout, "process peak RSS: unsupported ({})", rss.source),
            }
            .map_err(|source| PerfError::WriteOutput { source })
        }
    }
}

fn emit_memory_result(
    result: &MemoryBenchmarkResult,
    format: OutputFormat,
) -> Result<(), PerfError> {
    match format {
        OutputFormat::Json => emit_json(result),
        OutputFormat::Human => {
            let mut stdout = io::stdout().lock();
            writeln!(
                stdout,
                "{} v{} ({})",
                result.suite.id, result.suite.version, result.schema_version
            )
            .map_err(|source| PerfError::WriteOutput { source })?;
            writeln!(
                stdout,
                "RSS: {} · {} · {}",
                result.measurement.source, result.measurement.scope, result.measurement.aggregation
            )
            .map_err(|source| PerfError::WriteOutput { source })?;
            for case in &result.cases {
                writeln!(
                    stdout,
                    "{}  n={}  checksum={}",
                    case.id, case.measured_iterations, case.semantic_checksum
                )
                .map_err(|source| PerfError::WriteOutput { source })?;
                for summary in &case.summaries {
                    writeln!(
                        stdout,
                        "  {}={}  mean={:.0} bytes  p50={}  p95={}  processes={}..{}",
                        summary.coordinate.kind,
                        summary.coordinate.value,
                        summary.mean_rss_bytes,
                        summary.p50_rss_bytes,
                        summary.p95_rss_bytes,
                        summary.min_process_count,
                        summary.max_process_count
                    )
                    .map_err(|source| PerfError::WriteOutput { source })?;
                }
            }
            Ok(())
        }
    }
}

fn emit_allocation_result(
    result: &AllocationBenchmarkResult,
    format: OutputFormat,
) -> Result<(), PerfError> {
    match format {
        OutputFormat::Json => emit_json(result),
        OutputFormat::Human => {
            let mut stdout = io::stdout().lock();
            writeln!(
                stdout,
                "{} v{} ({})",
                result.suite.id, result.suite.version, result.schema_version
            )
            .map_err(|source| PerfError::WriteOutput { source })?;
            writeln!(
                stdout,
                "{}; native allocations included: {}",
                result.measurement.scope, result.measurement.includes_native_allocations
            )
            .map_err(|source| PerfError::WriteOutput { source })?;
            for case in &result.cases {
                writeln!(
                    stdout,
                    "{}  n={}  checksum={}",
                    case.id,
                    case.samples.len(),
                    case.semantic_checksum
                )
                .map_err(|source| PerfError::WriteOutput { source })?;
            }
            Ok(())
        }
    }
}

fn emit_comparison(report: &ComparisonReport, format: OutputFormat) -> Result<(), PerfError> {
    match format {
        OutputFormat::Json => emit_json(report),
        OutputFormat::Human => {
            let mut stdout = io::stdout().lock();
            writeln!(
                stdout,
                "comparison {} -> {} (relative budget {:.2}%, absolute budget {} ns)",
                report.baseline_suite,
                report.candidate_suite,
                report.budget.relative * 100.0,
                report.budget.absolute_ns
            )
            .map_err(|source| PerfError::WriteOutput { source })?;
            for case in &report.cases {
                writeln!(
                    stdout,
                    "{:<28} {:?}  baseline={:?} candidate={:?}",
                    case.id, case.status, case.baseline, case.candidate
                )
                .map_err(|source| PerfError::WriteOutput { source })?;
            }
            Ok(())
        }
    }
}

fn emit_json(value: &impl Serialize) -> Result<(), PerfError> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer_pretty(&mut stdout, value)
        .map_err(|source| PerfError::SerializeJson { source })?;
    writeln!(stdout).map_err(|source| PerfError::WriteOutput { source })
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, io::Cursor};

    use oms_perf::{
        BuildMetadata, CaseResult, MetricSupport, OptionalResourceMetric, ProcessMetadata,
        RESULT_SCHEMA_VERSION, ResourceMetrics, SUITE_ID, SUITE_VERSION, SuiteIdentity,
        TimingResult, TimingSummary,
    };

    use super::*;

    fn result_fixture() -> BenchmarkResult {
        BenchmarkResult {
            schema_version: RESULT_SCHEMA_VERSION.to_owned(),
            suite: SuiteIdentity {
                id: SUITE_ID.to_owned(),
                version: SUITE_VERSION,
            },
            build: BuildMetadata {
                package_version: "test".to_owned(),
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
                id: "fixture".to_owned(),
                workload_version: 1,
                parameters: BTreeMap::new(),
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
                        mean_ns: 1.0,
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
    fn cli_iteration_limits_accept_maximum_and_reject_next_value() {
        let accepted = Cli::try_parse_from([
            "oms-perf",
            "--iterations",
            &MAX_ITERATIONS.to_string(),
            "--warmup",
            &MAX_WARMUP_ITERATIONS.to_string(),
        ]);
        assert!(accepted.is_ok());

        let rejected_iterations = Cli::try_parse_from([
            "oms-perf",
            "--iterations",
            &(MAX_ITERATIONS + 1).to_string(),
        ]);
        assert!(rejected_iterations.is_err());

        let rejected_warmup = Cli::try_parse_from([
            "oms-perf",
            "--warmup",
            &(MAX_WARMUP_ITERATIONS + 1).to_string(),
        ]);
        assert!(rejected_warmup.is_err());
    }

    #[test]
    fn startup_cli_requires_binary_and_bounds_timeout() {
        let accepted = Cli::try_parse_from([
            "oms-perf",
            "startup",
            "--oms-binary",
            "/tmp/oms-next",
            "--timeout-secs",
            "120",
        ]);
        assert!(accepted.is_ok());

        assert!(Cli::try_parse_from(["oms-perf", "startup"]).is_err());
        assert!(
            Cli::try_parse_from([
                "oms-perf",
                "startup",
                "--oms-binary",
                "/tmp/oms-next",
                "--timeout-secs",
                "121",
            ])
            .is_err()
        );
    }

    #[test]
    fn memory_cli_enforces_every_bound() {
        let accepted = Cli::try_parse_from([
            "oms-perf",
            "memory",
            "--oms-binary",
            "/tmp/oms-next",
            "--warmup",
            &MEMORY_MAX_WARMUP_ITERATIONS.to_string(),
            "--iterations",
            &MEMORY_MAX_ITERATIONS.to_string(),
            "--turns",
            &MEMORY_MAX_TURNS.to_string(),
            "--subagents",
            &MEMORY_MAX_SUBAGENTS.to_string(),
            "--timeout-secs",
            &MEMORY_MAX_TIMEOUT_SECS.to_string(),
            "--format",
            "json",
        ]);
        assert!(accepted.is_ok());
        assert!(Cli::try_parse_from(["oms-perf", "memory"]).is_err());
        for (flag, value) in [
            ("--warmup", u64::from(MEMORY_MAX_WARMUP_ITERATIONS) + 1),
            ("--iterations", u64::from(MEMORY_MAX_ITERATIONS) + 1),
            ("--turns", u64::from(MEMORY_MAX_TURNS) + 1),
            ("--subagents", u64::from(MEMORY_MAX_SUBAGENTS) + 1),
            ("--timeout-secs", MEMORY_MAX_TIMEOUT_SECS + 1),
        ] {
            assert!(
                Cli::try_parse_from([
                    "oms-perf",
                    "memory",
                    "--oms-binary",
                    "/tmp/oms-next",
                    flag,
                    &value.to_string(),
                ])
                .is_err(),
                "{flag} accepted {value}"
            );
        }
    }

    #[test]
    fn allocation_cli_requires_worker_and_enforces_every_bound() {
        let accepted = Cli::try_parse_from([
            "oms-perf",
            "allocations",
            "--worker",
            "/tmp/oms-perf-alloc-worker",
            "--iterations",
            &ALLOCATION_MAX_ITERATIONS.to_string(),
            "--timeout-secs",
            &ALLOCATION_MAX_TIMEOUT_SECS.to_string(),
            "--format",
            "json",
        ]);
        assert!(accepted.is_ok());
        assert!(Cli::try_parse_from(["oms-perf", "allocations"]).is_err());
        for (flag, value) in [
            ("--iterations", 0),
            ("--iterations", u64::from(ALLOCATION_MAX_ITERATIONS) + 1),
            ("--timeout-secs", 0),
            ("--timeout-secs", ALLOCATION_MAX_TIMEOUT_SECS + 1),
        ] {
            assert!(
                Cli::try_parse_from([
                    "oms-perf",
                    "allocations",
                    "--worker",
                    "/tmp/oms-perf-alloc-worker",
                    flag,
                    &value.to_string(),
                ])
                .is_err(),
                "{flag} accepted {value}"
            );
        }
    }

    #[test]
    fn comparison_input_accepts_exact_size_limit() {
        let mut bytes = serde_json::to_vec(&result_fixture()).expect("serialize fixture");
        bytes.resize(
            usize::try_from(MAX_RESULT_BYTES).expect("limit fits usize"),
            b' ',
        );
        let decoded = read_result_from(Cursor::new(bytes), Path::new("exact.json"))
            .expect("exact-size input is accepted");
        assert_eq!(decoded.schema_version, RESULT_SCHEMA_VERSION);
    }

    #[test]
    fn comparison_input_rejects_first_byte_over_limit() {
        let mut bytes = serde_json::to_vec(&result_fixture()).expect("serialize fixture");
        bytes.resize(
            usize::try_from(MAX_RESULT_BYTES + 1).expect("limit fits usize"),
            b' ',
        );
        let error = read_result_from(Cursor::new(bytes), Path::new("oversized.json"))
            .expect_err("oversized input must fail");
        assert!(matches!(
            error,
            PerfError::ResultTooLarge {
                max_bytes: MAX_RESULT_BYTES,
                ..
            }
        ));
    }
}
