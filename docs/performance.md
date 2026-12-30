# Performance measurement

OMS performance claims must come from reproducible workloads and machine-readable results. The initial `oms-perf` suite establishes the result contract and representative local workloads; it does not claim that OMS is faster than another harness.

## Principles

- Benchmark real OMS operations, not empty loops or wiring.
- Use deterministic fixtures and verify a checksum or semantic result for every measured sample.
- Separate warmup iterations from recorded iterations.
- Record every sample and derive summaries from those samples.
- Use monotonic time and nanoseconds in the result format.
- Represent unavailable resource metrics as unsupported or null, never as zero.
- Never make ordinary benchmark runs fail because elapsed time is noisy.
- Apply regression budgets only when comparing compatible workloads with explicit thresholds.
- Keep JSON output free of progress messages so automation can parse stdout directly.

## Result contract

A versioned result records:

- suite and schema versions;
- case identity and workload parameters;
- warmup and measured iteration counts;
- raw timing samples and summary statistics;
- a deterministic output checksum;
- operating system, architecture, build profile, `oms-next` revision, and revision-lock digest when supplied by the build;
- optional process-resource metrics with an explicit supported state.

Results from different schema versions, case parameters, or fixture identities are incompatible rather than silently compared.

## Initial workloads

The first cases target hot paths available without model credentials or network access. They should cover distinct behavior such as canonical data processing, durable session/storage operations, and bounded security or stream processing. Each case stays small enough for CI smoke runs while accepting larger parameters for local profiling.

## Running the suite

```bash
cargo run --release -p oms-perf -- --format human --iterations 20
cargo run --release -p oms-perf -- --format json --iterations 20 > result.json
cargo run --release -p oms-perf -- --case <name> --format json --iterations 20
```

The Unix startup suite launches the actual release binary through `--oms-binary`; it does not
benchmark a mock entry point:

```bash
cargo build --release --features preset-openai --bin oms-next
cargo build --release -p oms-perf
target/release/oms-perf startup \
  --oms-binary target/release/oms-next \
  --format json --warmup 1 --iterations 3 --timeout-secs 20 \
  > startup-perf-result.json
```

It reports three versioned informational cases: a cold TUI spawn to the first rendered offline
frame, a TUI spawn to the same milestone with a real persistent `config.toml` loaded and reused,
and a single-turn spawn until a loopback provider receives the completed result of one harmless
`read_file` call. The warmed fixture checks the expected non-empty configuration after priming and
after every launch; it does not use a synthetic marker. TUI measurement uses a real PTY. Every
fixture has private temporary home, config, workspace, and data directories; the provider binds
only to loopback, validates requests, and uses a synthetic key with ambient proxy and credential
variables removed. Output capture, HTTP fixtures, per-process deadlines, and cleanup are bounded.

Startup workload parameters include the milestone and fixture mode, deadline, capture limit, and
PTY dimensions for the PTY cases. Binary and host identity do not participate in workload
compatibility; exact source revision and revision-lock identity are build metadata, while runner
identity is recorded by CI. Startup timing remains informational: no numeric regression threshold
or budget is enforced.

The Linux memory suite uses the same optimized binary and private fixture model, with the `mesh` feature enabled for the resident-subagent case:

```bash
cargo build --release --features preset-openai,mesh --bin oms-next
cargo build --release -p oms-perf
target/release/oms-perf memory \
  --oms-binary target/release/oms-next \
  --format json --warmup 1 --iterations 3 \
  --turns 32 --subagents 4 --timeout-secs 120 \
  > memory-perf-result.json
```

`oms-perf-memory/v1` is separate from the timing contract. It records raw RSS and process-count samples for an idle offline TUI, a fully created active runtime before its first provider request, one long-lived session at turn checkpoints, and completed resident local subagents. Long-session checkpoints are zero, powers of two, and the requested final turn; subagent checkpoints include zero and every completed resident agent.

Every checkpoint sums `Rss` from `/proc/<pid>/smaps_rollup` across a stable, identity-verified descendant tree of at most 64 processes. The collector rechecks process identities and membership around each sample and retries an unstable snapshot at most three times. Shared mappings can therefore be counted once per process; the result retains `process_count` and states that aggregation explicitly. Non-Linux systems return an unsupported error and emit no zero-valued result.

The provider is loopback-only and validates the deterministic request sequence. The idle and initial active PTY gates require their rendered startup milestones. Each long-session checkpoint requires its unique response sentinel and the corresponding durable main-session message count; each subagent checkpoint requires the unique finished-agent completion sentinel and a distinct durable subagent session with a completed exchange. One absolute deadline covers each process iteration, and every exit path reaps the process group and joins its bounded provider and reader threads.

RSS curves are not allocation counts, leak rates, or per-component attribution. In particular, a resident-subagent curve must not be reduced to a scalar “bytes per subagent.” Allocation evidence is collected separately because Rust allocator counters and process RSS answer different questions.

The allocation suite runs each measured operation in a fresh dedicated worker so `stats_alloc` never perturbs timing or RSS cases:

```bash
cargo build --release -p oms-perf
target/release/oms-perf allocations \
  --worker target/release/oms-perf-alloc-worker \
  --format json --iterations 20 --timeout-secs 60 \
  > allocation-perf-result.json
```

`oms-perf-allocation/v1` records raw allocator calls and requested byte counts for `PromptPlanner::plan_for_session`, `SessionStore::load_transcript`, one real streamed `SessionCoordinator::run_turn`, and one real trusted-static-tool `SessionCoordinator::run_turn`. Each worker primes its runtime and fixture, measures exactly one named operation, keeps the output alive through the allocator snapshot, verifies deterministic semantic evidence, and serializes only after measurement. The parent applies a single deadline, bounded 64 KiB stdout/stderr capture, process-tree cleanup, exact case filtering, protocol validation, and checksum consistency across fresh workers.

These values are Rust global-allocator requests observed by `stats_alloc 0.1.10` over `std::alloc::System`, not heap residency, peak memory, bytes copied, or total process allocations. They include allocations from every Rust thread active during the operation and exclude native allocations that bypass Rust’s global allocator, including bundled SQLite internals. Instrumented timing is invalid and is deliberately absent. Allocation evidence remains informational until stable runners establish variance.

Comparison uses two result files and explicit relative or absolute budgets. It reports regressions, improvements, unchanged metrics, missing metrics, and incompatible workloads separately.

The CLI accepts at most 10,000 measured iterations and 10,000 warmup iterations. Comparison inputs are capped at 1 MiB and rejected before unbounded deserialization. Library callers receive typed `PerfError` variants for invalid limits, oversized or malformed result files, incompatible schemas, checksum changes, and non-finite comparison arithmetic.

## CI policy

The first CI stage is informational:

1. Build `oms-perf` in release mode from the exact `oms-revisions.lock` source set.
2. Run a short deterministic smoke configuration.
3. Validate the JSON result.
4. Upload the result and exact `oms-revisions.lock` as artifacts with the source revision and runner identity.

Timing does not gate merges until a stable runner has enough history to establish variance. Schema validity, workload correctness, crashes, missing cases, and unsupported required functionality do gate merges.

Once stable baselines exist, budgets are defined per runner class and case. A baseline update is an explicit reviewed change. Cross-project comparisons must publish the harness versions, fixture, machine, operating system, build profile, warmup, sample count, and raw output.

## Roadmap evidence

PERF-002 adds measured cold and warm startup plus first local tool dispatch against an actual
release binary. The JSON artifact, exact source revision and revision lock, runner identity, raw
samples, and workload parameters are retained by CI. This establishes evidence collection only;
optimization and regression thresholds remain deferred until stable-runner variance is known.

## Planned expansion

The suite should grow toward idle and active RSS, allocations, context compilation, session
resume/fork/compaction, tool dispatch cancellation, SQLite write amplification, binary size,
module startup, and release-artifact smoke tests. Optimization work begins only after a workload
identifies a material cost.
