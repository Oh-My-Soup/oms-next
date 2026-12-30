//! Linux implementation of the real-process memory suite.

mod procfs;
mod provider;
mod pty;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    thread,
    time::{Duration, Instant},
};

use oms_contracts::SessionId;
use oms_storage_sqlite::{SessionListItem, SqliteSessionStore};
use procfs::ProcessTreeRss;
use provider::{ExpectedRequest, MemoryProvider};
use pty::TuiSession;

use super::{
    CASE_ACTIVE_SESSION_RSS, CASE_IDLE_TUI_RSS, CASE_LONG_SESSION_RSS_GROWTH,
    CASE_SUBAGENTS_RSS_CURVE, MEMORY_RESULT_SCHEMA_VERSION, MEMORY_SUITE_ID, MEMORY_SUITE_VERSION,
    MemoryBenchmarkResult, MemoryCaseResult, MemoryCheckpointSample, MemoryConfig,
    MemoryCoordinate, MemoryIterationResult, MemoryMeasurement, MemorySuiteParameters,
    MemorySupport, summarize_memory_iterations,
};
use crate::{PerfError, SuiteIdentity, startup::fixture::StartupFixture};

const ACTIVE_MARKER: &str = "openai/gpt-4o-";
const IDLE_MARKER: &str = "offline";

pub(super) fn run(config: &MemoryConfig) -> Result<MemoryBenchmarkResult, PerfError> {
    let binary = identify_binary(&config.oms_binary)?;
    let idle = run_case(config, CASE_IDLE_TUI_RSS, |deadline| {
        idle_iteration(&binary, deadline)
    })?;
    let active = run_case(config, CASE_ACTIVE_SESSION_RSS, |deadline| {
        active_iteration(&binary, deadline)
    })?;
    let long = run_case(config, CASE_LONG_SESSION_RSS_GROWTH, |deadline| {
        long_iteration(&binary, config.turns, deadline)
    })?;
    let subagents = run_case(config, CASE_SUBAGENTS_RSS_CURVE, |deadline| {
        subagent_iteration(&binary, config.subagents, deadline)
    })?;

    Ok(MemoryBenchmarkResult {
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
            scope: "identity-verified root and descendant process tree (maximum 64 processes)"
                .to_owned(),
            aggregation:
                "checked sum of each stable member's RSS; shared pages may be counted once per process"
                    .to_owned(),
            unit: "bytes".to_owned(),
        },
        parameters: MemorySuiteParameters {
            warmup_iterations: config.warmup_iterations,
            measured_iterations: config.measured_iterations,
            turns: config.turns,
            subagents: config.subagents,
            timeout_secs: config.timeout.as_secs(),
            pty_columns: pty::PTY_COLUMNS,
            pty_rows: pty::PTY_ROWS,
            terminal_capture_limit_bytes: pty::CAPTURE_LIMIT,
            http_request_limit_bytes: provider::HTTP_REQUEST_LIMIT,
            process_limit: procfs::PROCESS_LIMIT,
            stability_retries: procfs::STABILITY_RETRIES,
        },
        cases: vec![idle, active, long, subagents],
    })
}

fn identify_binary(path: &Path) -> Result<std::path::PathBuf, PerfError> {
    let path = fs::canonicalize(path)
        .map_err(|source| PerfError::operation("resolve memory --oms-binary", source))?;
    let metadata = fs::metadata(&path)
        .map_err(|source| PerfError::operation("inspect memory --oms-binary", source))?;
    if !metadata.is_file() {
        return Err(PerfError::Workload {
            context: "inspect memory --oms-binary",
            detail: format!("{} is not a regular file", path.display()),
        });
    }
    Ok(path)
}

fn run_case(
    config: &MemoryConfig,
    case_id: &'static str,
    mut iteration: impl FnMut(Instant) -> Result<Vec<MemoryCheckpointSample>, PerfError>,
) -> Result<MemoryCaseResult, PerfError> {
    let total = config
        .warmup_iterations
        .checked_add(config.measured_iterations)
        .ok_or_else(|| PerfError::Workload {
            context: "plan memory iterations",
            detail: "iteration count overflowed".to_owned(),
        })?;
    let capacity =
        usize::try_from(config.measured_iterations).map_err(|_| PerfError::Workload {
            context: "plan memory iterations",
            detail: "measured iteration count does not fit in usize".to_owned(),
        })?;
    let mut measured = Vec::with_capacity(capacity);
    for index in 0..total {
        let deadline =
            Instant::now()
                .checked_add(config.timeout)
                .ok_or_else(|| PerfError::Workload {
                    context: "set memory case deadline",
                    detail: "deadline overflowed".to_owned(),
                })?;
        let checkpoints = iteration(deadline)?;
        if index >= config.warmup_iterations {
            measured.push(MemoryIterationResult {
                iteration: index - config.warmup_iterations,
                checkpoints,
            });
        }
    }
    let parameters = case_parameters(config, case_id);
    let semantic_checksum = semantic_checksum(case_id, config.turns, config.subagents);
    Ok(MemoryCaseResult {
        id: case_id.to_owned(),
        workload_version: 1,
        parameters,
        warmup_iterations: config.warmup_iterations,
        measured_iterations: config.measured_iterations,
        semantic_checksum,
        summaries: summarize_memory_iterations(&measured)?,
        iterations: measured,
    })
}

fn case_parameters(config: &MemoryConfig, case_id: &str) -> BTreeMap<String, serde_json::Value> {
    let mut parameters = BTreeMap::from([
        (
            "deadline_scope".to_owned(),
            serde_json::json!("one absolute deadline per case iteration"),
        ),
        (
            "fixture".to_owned(),
            serde_json::json!("fresh private state per iteration"),
        ),
        (
            "post_milestone_render_required".to_owned(),
            serde_json::json!(true),
        ),
    ]);
    match case_id {
        CASE_IDLE_TUI_RSS => {
            parameters.insert(
                "milestone".to_owned(),
                serde_json::json!("first_rendered_offline_frame"),
            );
        }
        CASE_ACTIVE_SESSION_RSS => {
            parameters.insert(
                "milestone".to_owned(),
                serde_json::json!("ready_normal_before_provider_request"),
            );
        }
        CASE_LONG_SESSION_RSS_GROWTH => {
            parameters.insert("turns".to_owned(), serde_json::json!(config.turns));
            parameters.insert(
                "checkpoints".to_owned(),
                serde_json::json!(long_checkpoints(config.turns)),
            );
            parameters.insert(
                "persisted_main_message_count_required".to_owned(),
                serde_json::json!(true),
            );
        }
        CASE_SUBAGENTS_RSS_CURVE => {
            parameters.insert(
                "resident_subagents".to_owned(),
                serde_json::json!(config.subagents),
            );
            parameters.insert("mesh_required".to_owned(), serde_json::json!(true));
            parameters.insert(
                "persisted_subagent_session_required".to_owned(),
                serde_json::json!(true),
            );
        }
        _ => {}
    }
    parameters
}

fn idle_iteration(
    binary: &Path,
    deadline: Instant,
) -> Result<Vec<MemoryCheckpointSample>, PerfError> {
    let fixture = StartupFixture::new("memory-idle")?;
    let mut session = TuiSession::spawn(binary, &fixture, None, "none")?;
    let collector = ProcessTreeRss::new(session.pid()?)?;
    session.wait_for_frame(0, IDLE_MARKER, deadline, "wait for idle memory milestone")?;
    let samples = vec![sample(&collector, "milestone", 0)?];
    session.shutdown(deadline)?;
    Ok(samples)
}

fn active_iteration(
    binary: &Path,
    deadline: Instant,
) -> Result<Vec<MemoryCheckpointSample>, PerfError> {
    let fixture = StartupFixture::new("memory-active")?;
    let provider = MemoryProvider::start(Vec::new(), deadline)?;
    let mut session = TuiSession::spawn(binary, &fixture, Some(provider.endpoint()), "none")?;
    let collector = ProcessTreeRss::new(session.pid()?)?;
    session.wait_for_frame(
        0,
        ACTIVE_MARKER,
        deadline,
        "wait for active memory milestone",
    )?;
    let samples = vec![sample(&collector, "milestone", 0)?];
    session.shutdown(deadline)?;
    provider.finish()?;
    Ok(samples)
}

fn long_iteration(
    binary: &Path,
    turns: u32,
    deadline: Instant,
) -> Result<Vec<MemoryCheckpointSample>, PerfError> {
    let fixture = StartupFixture::new("memory-long")?;
    let expected = (1..=turns)
        .map(|turn| {
            let mut required_text = vec![long_prompt(turn)];
            if turn > 1 {
                required_text.push(long_response(turn - 1));
            }
            ExpectedRequest {
                required_text,
                response: long_response(turn),
            }
        })
        .collect();
    let provider = MemoryProvider::start(expected, deadline)?;
    let mut session = TuiSession::spawn(binary, &fixture, Some(provider.endpoint()), "none")?;
    let collector = ProcessTreeRss::new(session.pid()?)?;
    session.wait_for_frame(0, ACTIVE_MARKER, deadline, "wait for long-session runtime")?;
    let store = open_active_store(&fixture)?;
    let main_session_id = single_active_session(&store)?;

    let checkpoints: BTreeSet<_> = long_checkpoints(turns).into_iter().collect();
    let mut samples = vec![sample(&collector, "turn", 0)?];
    for turn in 1..=turns {
        let prompt = long_prompt(turn);
        let mark = session.send_line(&prompt)?;
        let response_marker = long_response_marker(turn);
        session.wait_for_markers(
            mark,
            &[response_marker.as_bytes()],
            deadline,
            "wait for long-session response sentinel",
        )?;
        let expected_messages =
            u64::from(turn)
                .checked_mul(2)
                .ok_or_else(|| PerfError::Workload {
                    context: "calculate long-session message checkpoint",
                    detail: "message count overflowed".to_owned(),
                })?;
        wait_for_session_state(
            &store,
            deadline,
            "wait for long-session persistence",
            |sessions| {
                sessions.iter().any(|item| {
                    item.session_id == main_session_id && item.message_count >= expected_messages
                })
            },
        )?;
        if checkpoints.contains(&turn) {
            samples.push(sample(&collector, "turn", turn)?);
        }
    }
    session.shutdown(deadline)?;
    provider.finish()?;
    Ok(samples)
}

fn subagent_iteration(
    binary: &Path,
    subagents: u32,
    deadline: Instant,
) -> Result<Vec<MemoryCheckpointSample>, PerfError> {
    let fixture = StartupFixture::new("memory-subagents")?;
    let expected = (1..=subagents)
        .map(|number| ExpectedRequest {
            required_text: vec![subagent_name(number), subagent_task(number)],
            response: subagent_response(number),
        })
        .collect();
    let provider = MemoryProvider::start(expected, deadline)?;
    let mut session = TuiSession::spawn(binary, &fixture, Some(provider.endpoint()), "mesh")?;
    let collector = ProcessTreeRss::new(session.pid()?)?;
    session.wait_for_frame(0, ACTIVE_MARKER, deadline, "wait for subagent runtime")?;
    let store = open_active_store(&fixture)?;
    let main_session_id = single_active_session(&store)?;

    let mut samples = vec![sample(&collector, "resident_agents", 0)?];
    for number in 1..=subagents {
        let name = subagent_name(number);
        let task = subagent_task(number);
        let command = format!("/swarm add {name} {task}");
        let mark = session.send_line(&command)?;
        let response = subagent_response(number);
        session.wait_for_markers(
            mark,
            &[response.as_bytes()],
            deadline,
            "wait for resident subagent completion sentinel",
        )?;
        wait_for_session_state(
            &store,
            deadline,
            "wait for resident subagent persistence",
            |sessions| {
                sessions
                    .iter()
                    .filter(|item| item.session_id != main_session_id && item.message_count >= 2)
                    .count()
                    >= usize::try_from(number).unwrap_or(usize::MAX)
            },
        )?;
        samples.push(sample(&collector, "resident_agents", number)?);
    }
    session.shutdown(deadline)?;
    provider.finish()?;
    Ok(samples)
}

fn open_active_store(fixture: &StartupFixture) -> Result<SqliteSessionStore, PerfError> {
    SqliteSessionStore::open(fixture.data_dir.join("sessions.sqlite"))
        .map_err(|source| PerfError::operation("open memory benchmark session store", source))
}

fn single_active_session(store: &SqliteSessionStore) -> Result<SessionId, PerfError> {
    let sessions = store
        .list_sessions(2, 0)
        .map_err(|source| PerfError::operation("list initial memory benchmark session", source))?;
    match sessions.as_slice() {
        [session] => Ok(session.session_id),
        _ => Err(PerfError::Workload {
            context: "identify active memory benchmark session",
            detail: format!(
                "expected exactly one main session before measured turns, found {}",
                sessions.len()
            ),
        }),
    }
}

fn wait_for_session_state(
    store: &SqliteSessionStore,
    deadline: Instant,
    context: &'static str,
    ready: impl Fn(&[SessionListItem]) -> bool,
) -> Result<(), PerfError> {
    loop {
        let sessions = store
            .list_sessions(
                usize::try_from(super::MEMORY_MAX_SUBAGENTS)
                    .unwrap_or(8)
                    .saturating_add(1),
                0,
            )
            .map_err(|source| PerfError::operation(context, source))?;
        if ready(&sessions) {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            let observed = sessions
                .iter()
                .map(|item| (item.session_id.as_u64(), item.message_count))
                .collect::<Vec<_>>();
            return Err(PerfError::Workload {
                context,
                detail: format!("deadline expired with persisted session counts {observed:?}"),
            });
        }
        thread::sleep(remaining.min(Duration::from_millis(10)));
    }
}

fn sample(
    collector: &ProcessTreeRss,
    kind: &str,
    value: u32,
) -> Result<MemoryCheckpointSample, PerfError> {
    let tree = collector.sample()?;
    Ok(MemoryCheckpointSample {
        coordinate: MemoryCoordinate {
            kind: kind.to_owned(),
            value,
        },
        rss_bytes: tree.rss_bytes,
        process_count: tree.process_count,
    })
}

fn long_checkpoints(turns: u32) -> Vec<u32> {
    let mut checkpoints = vec![0];
    let mut power = 1_u32;
    while power <= turns {
        checkpoints.push(power);
        let Some(next) = power.checked_mul(2) else {
            break;
        };
        power = next;
    }
    if checkpoints.last().copied() != Some(turns) {
        checkpoints.push(turns);
    }
    checkpoints
}

fn long_prompt(turn: u32) -> String {
    format!("PERF-LONG-{turn:04}-PROMPT fixed deterministic payload 0123456789abcdef")
}

fn long_response_marker(turn: u32) -> String {
    format!("PERF-LONG-{turn:04}-DONE")
}

fn long_response(turn: u32) -> String {
    format!("{} fixed deterministic reply", long_response_marker(turn))
}

fn subagent_name(number: u32) -> String {
    format!("Perf{number:02}")
}

fn subagent_task(number: u32) -> String {
    format!("PERF-SUBAGENT-{number:02}-TASK return only its completion sentinel")
}

fn subagent_response(number: u32) -> String {
    format!("PERF-SUBAGENT-{number:02}-DONE")
}

fn semantic_checksum(case_id: &str, turns: u32, subagents: u32) -> String {
    let mut hash = Fnv1a::new();
    hash.feed(case_id);
    match case_id {
        CASE_IDLE_TUI_RSS => {
            hash.feed("first_rendered_offline_frame");
            hash.feed(IDLE_MARKER);
            hash.feed("composer_redraw");
        }
        CASE_ACTIVE_SESSION_RSS => {
            hash.feed("runtime_created_before_provider_request");
            hash.feed(ACTIVE_MARKER);
            hash.feed("composer_redraw");
        }
        CASE_LONG_SESSION_RSS_GROWTH => {
            hash.feed(ACTIVE_MARKER);
            for turn in 1..=turns {
                hash.feed(&long_prompt(turn));
                hash.feed(&long_response(turn));
                hash.feed("persisted_turn_message_count");
            }
            for checkpoint in long_checkpoints(turns) {
                hash.feed(&format!("checkpoint:{checkpoint}"));
            }
        }
        CASE_SUBAGENTS_RSS_CURVE => {
            hash.feed(ACTIVE_MARKER);
            for number in 1..=subagents {
                let name = subagent_name(number);
                hash.feed(&name);
                hash.feed(&subagent_task(number));
                hash.feed(&subagent_response(number));
                hash.feed("persisted_subagent_session");
            }
        }
        _ => {}
    }
    format!("fnv1a64:{:016x}", hash.value)
}

struct Fnv1a {
    value: u64,
}

impl Fnv1a {
    const fn new() -> Self {
        Self {
            value: 0xcbf2_9ce4_8422_2325,
        }
    }

    fn feed(&mut self, text: &str) {
        for byte in text.bytes().chain(std::iter::once(0)) {
            self.value ^= u64::from(byte);
            self.value = self.value.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_checkpoints_are_zero_powers_of_two_and_final() {
        assert_eq!(long_checkpoints(1), vec![0, 1]);
        assert_eq!(long_checkpoints(6), vec![0, 1, 2, 4, 6]);
        assert_eq!(long_checkpoints(64), vec![0, 1, 2, 4, 8, 16, 32, 64]);
    }

    #[test]
    fn semantic_checksum_changes_with_protocol_not_rss() {
        let first = semantic_checksum(CASE_LONG_SESSION_RSS_GROWTH, 4, 1);
        let same = semantic_checksum(CASE_LONG_SESSION_RSS_GROWTH, 4, 8);
        let more_turns = semantic_checksum(CASE_LONG_SESSION_RSS_GROWTH, 5, 1);
        assert_eq!(first, same);
        assert_ne!(first, more_turns);
        assert_ne!(
            semantic_checksum(CASE_SUBAGENTS_RSS_CURVE, 1, 1),
            semantic_checksum(CASE_SUBAGENTS_RSS_CURVE, 1, 2)
        );
    }
}
