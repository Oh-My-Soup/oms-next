#![forbid(unsafe_code)]
//! Fresh-process allocator instrumentation worker for `oms-perf allocations`.

use std::{alloc::System, io, io::Write, process::ExitCode};

use clap::{Parser, ValueEnum};
use oms_perf::allocation_worker::observe_case;
use stats_alloc::StatsAlloc;

#[global_allocator]
static GLOBAL: StatsAlloc<System> = StatsAlloc::system();

#[derive(Debug, Parser)]
#[command(name = "oms-perf-alloc-worker", version)]
struct WorkerCli {
    #[arg(long)]
    case: String,

    #[arg(long, value_enum, default_value_t = WorkerOutputFormat::Json)]
    format: WorkerOutputFormat,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum WorkerOutputFormat {
    Json,
}

fn main() -> ExitCode {
    let cli = WorkerCli::parse();
    match run(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            drop(writeln!(
                io::stderr().lock(),
                "oms-perf-alloc-worker: {error}"
            ));
            ExitCode::from(2)
        }
    }
}

fn run(cli: &WorkerCli) -> Result<(), oms_perf::PerfError> {
    match cli.format {
        WorkerOutputFormat::Json => {
            let observation = observe_case(&GLOBAL, &cli.case)?;
            let mut stdout = io::stdout().lock();
            serde_json::to_writer(&mut stdout, &observation)
                .map_err(|source| oms_perf::PerfError::SerializeJson { source })?;
            writeln!(stdout).map_err(|source| oms_perf::PerfError::WriteOutput { source })
        }
    }
}
