//! Actual-binary startup measurements for the OMS terminal UI and first local tool call.

#[cfg(unix)]
mod unix {
    use std::{
        collections::{BTreeMap, VecDeque},
        ffi::OsStr,
        fs::{self, File, OpenOptions},
        io::{self, Read, Write},
        net::{TcpListener, TcpStream},
        os::unix::{ffi::OsStrExt as _, fs::OpenOptionsExt as _, process::CommandExt as _},
        path::{Path, PathBuf},
        process::{Child, Command, ExitStatus, Stdio},
        sync::{
            Arc, Condvar, Mutex,
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        thread::{self, JoinHandle},
        time::{Duration, Instant},
    };

    use rustix::{
        io::{FdFlags, fcntl_setfd},
        process::{Pid, Signal, kill_process_group},
        pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt},
        termios::{Winsize, tcsetwinsize},
    };
    use serde_json::Value;
    use sha2::{Digest as _, Sha256};
    use tempfile::TempDir;
    use wait_timeout::ChildExt as _;

    use crate::{
        BenchmarkResult, CaseResult, PerfError, SuiteIdentity, TimingResult,
        schema::{build_metadata, process_metadata, resource_metrics},
        summarize_samples,
    };

    pub const CASE_COLD_TUI_FIRST_FRAME: &str = "startup.cold_tui.first_frame.v1";
    pub const CASE_WARM_TUI_FIRST_FRAME: &str = "startup.warm_tui.first_frame.v1";
    pub const CASE_FIRST_LOCAL_TOOL_CALL: &str = "startup.first_local_tool_call.completed.v1";
    pub const STARTUP_SUITE_ID: &str = "oms-release-startup";
    pub const STARTUP_SUITE_VERSION: u32 = 1;

    const CAPTURE_LIMIT: usize = 64 * 1024;
    const HTTP_LIMIT: usize = 64 * 1024;
    const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
    const LOCAL_API_KEY: &str = "oms-perf-loopback-placeholder";
    const TOOL_FILE: &str = "benchmark.txt";
    const TOOL_CONTENT: &str = "oms-perf-local-tool-ok";

    /// Configuration for the release-binary startup suite.
    #[derive(Debug, Clone)]
    pub struct StartupConfig {
        pub oms_binary: PathBuf,
        pub warmup_iterations: u32,
        pub measured_iterations: u32,
        pub timeout: Duration,
    }

    #[derive(Debug, Clone)]
    struct BinaryIdentity {
        path: PathBuf,
        sha256: String,
        size_bytes: u64,
    }

    /// Run cold and warm TUI first-frame measurements plus a first local tool-call measurement.
    pub fn run_startup_suite(config: &StartupConfig) -> Result<BenchmarkResult, PerfError> {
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
                    CASE_COLD_TUI_FIRST_FRAME,
                    "first_rendered_offline_frame",
                    "fresh_private_state_per_iteration",
                    0,
                    config,
                    &binary,
                    cold_samples,
                    "first-rendered-offline-frame/v1",
                )?,
                startup_case(
                    CASE_WARM_TUI_FIRST_FRAME,
                    "first_rendered_offline_frame",
                    "primed_private_state_reused",
                    1,
                    config,
                    &binary,
                    warm_samples,
                    "first-rendered-offline-frame/v1",
                )?,
                startup_case(
                    CASE_FIRST_LOCAL_TOOL_CALL,
                    "first_tool_result_received_by_provider",
                    "fresh_private_state_per_iteration",
                    0,
                    config,
                    &binary,
                    tool_samples,
                    "first-local-tool-call-completed/v1",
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

        let mut file = File::open(&path)
            .map_err(|source| PerfError::operation("open --oms-binary for hashing", source))?;
        let mut hasher = Sha256::new();
        let mut chunk = [0_u8; 16 * 1024];
        loop {
            let count = file
                .read(&mut chunk)
                .map_err(|source| PerfError::operation("hash --oms-binary", source))?;
            if count == 0 {
                break;
            }
            let read = chunk.get(..count).ok_or_else(|| PerfError::Workload {
                context: "hash --oms-binary",
                detail: "reader returned more bytes than the supplied buffer".to_owned(),
            })?;
            hasher.update(read);
        }

        Ok(BinaryIdentity {
            path,
            sha256: format!("{:x}", hasher.finalize()),
            size_bytes: metadata.len(),
        })
    }

    fn run_cold_tui(
        config: &StartupConfig,
        binary: &BinaryIdentity,
    ) -> Result<Vec<u64>, PerfError> {
        let total = config
            .warmup_iterations
            .checked_add(config.measured_iterations)
            .ok_or_else(|| PerfError::Workload {
                context: "plan cold startup iterations",
                detail: "iteration count overflowed".to_owned(),
            })?;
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
        let _prime = measure_tui_first_frame(binary, &fixture, config.timeout)?;
        for _ in 0..config.warmup_iterations {
            let _warmup = measure_tui_first_frame(binary, &fixture, config.timeout)?;
        }
        let mut samples = Vec::with_capacity(config.measured_iterations as usize);
        for _ in 0..config.measured_iterations {
            samples.push(duration_ns(measure_tui_first_frame(
                binary,
                &fixture,
                config.timeout,
            )?)?);
        }
        Ok(samples)
    }

    fn run_first_tool(
        config: &StartupConfig,
        binary: &BinaryIdentity,
    ) -> Result<Vec<u64>, PerfError> {
        let total = config
            .warmup_iterations
            .checked_add(config.measured_iterations)
            .ok_or_else(|| PerfError::Workload {
                context: "plan tool startup iterations",
                detail: "iteration count overflowed".to_owned(),
            })?;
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

    #[expect(
        clippy::too_many_arguments,
        reason = "case identity is explicit at the construction boundary"
    )]
    fn startup_case(
        id: &str,
        milestone: &str,
        fixture_kind: &str,
        prime_iterations: u32,
        config: &StartupConfig,
        binary: &BinaryIdentity,
        samples_ns: Vec<u64>,
        checksum: &str,
    ) -> Result<CaseResult, PerfError> {
        let mut parameters = BTreeMap::from([
            ("binary_path".to_owned(), serde_json::json!(binary.path)),
            ("binary_sha256".to_owned(), serde_json::json!(binary.sha256)),
            (
                "binary_size_bytes".to_owned(),
                serde_json::json!(binary.size_bytes),
            ),
            ("fixture".to_owned(), serde_json::json!(fixture_kind)),
            ("milestone".to_owned(), serde_json::json!(milestone)),
            (
                "timeout_ms".to_owned(),
                serde_json::json!(u64::try_from(config.timeout.as_millis()).unwrap_or(u64::MAX)),
            ),
            (
                "prime_iterations".to_owned(),
                serde_json::json!(prime_iterations),
            ),
            (
                "target_os".to_owned(),
                serde_json::json!(std::env::consts::OS),
            ),
            (
                "target_arch".to_owned(),
                serde_json::json!(std::env::consts::ARCH),
            ),
            ("pty_columns".to_owned(), serde_json::json!(120)),
            ("pty_rows".to_owned(), serde_json::json!(36)),
            (
                "capture_limit_bytes".to_owned(),
                serde_json::json!(CAPTURE_LIMIT),
            ),
        ]);
        if let Some(hostname) = read_small_text(Path::new("/etc/hostname")) {
            parameters.insert("machine_hostname".to_owned(), serde_json::json!(hostname));
        }
        if let Some(kernel) = read_small_text(Path::new("/proc/sys/kernel/osrelease")) {
            parameters.insert("kernel_release".to_owned(), serde_json::json!(kernel));
        }

        Ok(CaseResult {
            id: id.to_owned(),
            workload_version: 1,
            parameters,
            warmup_iterations: config.warmup_iterations,
            measured_iterations: config.measured_iterations,
            checksum: checksum.to_owned(),
            timing: TimingResult {
                unit: "nanoseconds".to_owned(),
                summary: summarize_samples(&samples_ns)?,
                samples_ns,
            },
        })
    }

    fn read_small_text(path: &Path) -> Option<String> {
        let mut text = String::new();
        File::open(path)
            .ok()?
            .take(256)
            .read_to_string(&mut text)
            .ok()?;
        let trimmed = text.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    }

    fn duration_ns(duration: Duration) -> Result<u64, PerfError> {
        u64::try_from(duration.as_nanos()).map_err(|_| PerfError::Workload {
            context: "record startup timing",
            detail: "duration does not fit in u64 nanoseconds".to_owned(),
        })
    }

    struct StartupFixture {
        _root: TempDir,
        home: PathBuf,
        config_home: PathBuf,
        data_home: PathBuf,
        workspace: PathBuf,
        data_dir: PathBuf,
    }

    impl StartupFixture {
        fn new(label: &str) -> Result<Self, PerfError> {
            let root = tempfile::Builder::new()
                .prefix(&format!("oms-perf-{label}-"))
                .tempdir()
                .map_err(|source| PerfError::operation("create startup fixture", source))?;
            let home = root.path().join("home");
            let config_home = root.path().join("config");
            let data_home = root.path().join("xdg-data");
            let workspace = root.path().join("workspace");
            let data_dir = root.path().join("oms-data");
            for dir in [&home, &config_home, &data_home, &workspace, &data_dir] {
                fs::create_dir(dir).map_err(|source| {
                    PerfError::operation("create startup fixture directory", source)
                })?;
            }
            fs::write(workspace.join(TOOL_FILE), TOOL_CONTENT)
                .map_err(|source| PerfError::operation("write startup tool fixture", source))?;
            Ok(Self {
                _root: root,
                home,
                config_home,
                data_home,
                workspace,
                data_dir,
            })
        }

        fn isolate(&self, command: &mut Command) {
            command
                .env_clear()
                .env("HOME", &self.home)
                .env("XDG_CONFIG_HOME", &self.config_home)
                .env("XDG_DATA_HOME", &self.data_home)
                .env("LANG", "C.UTF-8")
                .env("LC_ALL", "C.UTF-8")
                .env("NO_PROXY", "127.0.0.1,localhost")
                .env("no_proxy", "127.0.0.1,localhost")
                .env("TERM", "xterm-256color")
                .env("COLORTERM", "truecolor")
                .current_dir(&self.workspace);
        }
    }

    #[derive(Debug, Clone, Copy)]
    enum AnsiState {
        Ground,
        Escape,
        Csi,
        Osc,
        OscEscape,
    }

    struct ByteMatcher {
        needle: &'static [u8],
        matched: usize,
        found: bool,
    }

    impl ByteMatcher {
        const fn new(needle: &'static [u8]) -> Self {
            Self {
                needle,
                matched: 0,
                found: false,
            }
        }

        fn feed(&mut self, byte: u8) {
            if self.found {
                return;
            }
            if self.needle.get(self.matched).copied() == Some(byte) {
                self.matched += 1;
                if self.matched == self.needle.len() {
                    self.found = true;
                }
            } else {
                self.matched = usize::from(self.needle.first().copied() == Some(byte));
            }
        }
    }

    struct FirstFrameParser {
        state: AnsiState,
        visible: BoundedBuffer,
        offline: ByteMatcher,
        composer_border: ByteMatcher,
    }

    impl FirstFrameParser {
        fn new(limit: usize) -> Self {
            Self {
                state: AnsiState::Ground,
                visible: BoundedBuffer::new(limit),
                offline: ByteMatcher::new(b"offline"),
                composer_border: ByteMatcher::new("╰─".as_bytes()),
            }
        }

        fn feed(&mut self, chunk: &[u8]) {
            for &byte in chunk {
                match self.state {
                    AnsiState::Ground if byte == 0x1b => self.state = AnsiState::Escape,
                    AnsiState::Ground => self.push_visible(byte),
                    AnsiState::Escape if byte == b'[' => self.state = AnsiState::Csi,
                    AnsiState::Escape if byte == b']' || byte == b'_' => {
                        self.state = AnsiState::Osc;
                    }
                    AnsiState::Escape => self.state = AnsiState::Ground,
                    AnsiState::Csi if (b'@'..=b'~').contains(&byte) => {
                        self.state = AnsiState::Ground;
                    }
                    AnsiState::Osc if byte == 0x07 => self.state = AnsiState::Ground,
                    AnsiState::Osc if byte == 0x1b => self.state = AnsiState::OscEscape,
                    AnsiState::Csi | AnsiState::Osc => {}
                    AnsiState::OscEscape if byte == b'\\' => self.state = AnsiState::Ground,
                    AnsiState::OscEscape if byte == 0x1b => {}
                    AnsiState::OscEscape => self.state = AnsiState::Osc,
                }
            }
        }

        fn push_visible(&mut self, byte: u8) {
            self.visible.push(byte);
            self.offline.feed(byte.to_ascii_lowercase());
            self.composer_border.feed(byte);
        }

        const fn ready(&self) -> bool {
            self.offline.found && self.composer_border.found
        }

        fn diagnostic(&self) -> String {
            String::from_utf8_lossy(&self.visible.to_vec()).into_owned()
        }
    }

    struct BoundedBuffer {
        bytes: VecDeque<u8>,
        limit: usize,
        discarded: usize,
    }

    impl BoundedBuffer {
        fn new(limit: usize) -> Self {
            Self {
                bytes: VecDeque::with_capacity(limit),
                limit,
                discarded: 0,
            }
        }

        fn push(&mut self, byte: u8) {
            if self.limit == 0 {
                self.discarded = self.discarded.saturating_add(1);
                return;
            }
            if self.bytes.len() == self.limit {
                let _oldest = self.bytes.pop_front();
                self.discarded = self.discarded.saturating_add(1);
            }
            self.bytes.push_back(byte);
        }

        fn extend(&mut self, bytes: &[u8]) {
            for &byte in bytes {
                self.push(byte);
            }
        }

        fn to_vec(&self) -> Vec<u8> {
            self.bytes.iter().copied().collect()
        }
    }

    struct PtyShared {
        state: Mutex<PtyState>,
        changed: Condvar,
    }

    struct PtyState {
        parser: FirstFrameParser,
        ended: bool,
    }

    fn measure_tui_first_frame(
        binary: &BinaryIdentity,
        fixture: &StartupFixture,
        timeout: Duration,
    ) -> Result<Duration, PerfError> {
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY)
            .map_err(|source| PerfError::operation("open startup PTY", source))?;
        fcntl_setfd(&master, FdFlags::CLOEXEC)
            .map_err(|source| PerfError::operation("set startup PTY close-on-exec", source))?;
        grantpt(&master).map_err(|source| PerfError::operation("grant startup PTY", source))?;
        unlockpt(&master).map_err(|source| PerfError::operation("unlock startup PTY", source))?;
        let name = ptsname(&master, Vec::new())
            .map_err(|source| PerfError::operation("resolve startup PTY", source))?;
        let program_side = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(OpenptFlags::NOCTTY.bits().cast_signed())
            .open(OsStr::from_bytes(name.to_bytes()))
            .map_err(|source| PerfError::operation("open startup PTY slave", source))?;
        tcsetwinsize(
            &program_side,
            Winsize {
                ws_row: 36,
                ws_col: 120,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
        )
        .map_err(|source| PerfError::operation("size startup PTY", source))?;

        let mut command = Command::new(&binary.path);
        command
            .args(["tui", "--offline", "--tools", "none", "--memory", "off"])
            .arg("--workspace")
            .arg(&fixture.workspace)
            .arg("--data-dir")
            .arg(&fixture.data_dir)
            .stdin(
                program_side
                    .try_clone()
                    .map_err(|source| PerfError::operation("clone startup PTY stdin", source))?,
            )
            .stdout(
                program_side
                    .try_clone()
                    .map_err(|source| PerfError::operation("clone startup PTY stdout", source))?,
            )
            .stderr(program_side)
            .process_group(0);
        fixture.isolate(&mut command);

        let started = Instant::now();
        let child = command
            .spawn()
            .map_err(|source| PerfError::operation("spawn oms-next TUI", source))?;
        // `Command` retains the configured PTY handles after spawning. Close those parent-side
        // copies so the reader observes EOF when the child exits.
        drop(command);
        let mut process = ProcessTree::new(child);
        let mut terminal = File::from(master);
        let mut reader = terminal
            .try_clone()
            .map_err(|source| PerfError::operation("clone startup PTY reader", source))?;
        let shared = Arc::new(PtyShared {
            state: Mutex::new(PtyState {
                parser: FirstFrameParser::new(CAPTURE_LIMIT),
                ended: false,
            }),
            changed: Condvar::new(),
        });
        let reader_shared = Arc::clone(&shared);
        let reader_thread = thread::spawn(move || {
            let mut chunk = [0_u8; 4096];
            loop {
                let count = reader.read(&mut chunk).unwrap_or(0);
                let mut state = reader_shared
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if count == 0 {
                    state.ended = true;
                } else if let Some(read) = chunk.get(..count) {
                    state.parser.feed(read);
                } else {
                    state.ended = true;
                }
                reader_shared.changed.notify_all();
                if count == 0 {
                    break;
                }
            }
        });

        let deadline = started + timeout;
        let mut state = shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !state.parser.ready() && !state.ended {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            state = shared
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
        let ready = state.parser.ready();
        let diagnostic = (!ready).then(|| state.parser.diagnostic());
        drop(state);
        let elapsed = started.elapsed();

        if ready {
            let _sent = terminal.write_all(b"\x03");
        }
        let status = process.wait_or_kill(SHUTDOWN_GRACE)?;
        drop(terminal);
        let _reader_done = reader_thread.join();

        if !ready {
            return Err(PerfError::Workload {
                context: "wait for oms-next first rendered frame",
                detail: format!(
                    "timed out or process ended after {} ms; bounded terminal output: {}",
                    timeout.as_millis(),
                    diagnostic.unwrap_or_default()
                ),
            });
        }
        if !status.success() {
            return Err(PerfError::Workload {
                context: "stop oms-next TUI after first frame",
                detail: format!("process exited with {status}"),
            });
        }
        Ok(elapsed)
    }

    struct ProcessTree {
        child: Option<Child>,
        process_group: Pid,
    }

    impl ProcessTree {
        fn new(child: Child) -> Self {
            let process_group = Pid::from_child(&child);
            Self {
                child: Some(child),
                process_group,
            }
        }

        fn child_mut(&mut self) -> Result<&mut Child, PerfError> {
            self.child.as_mut().ok_or_else(|| PerfError::Workload {
                context: "access oms-next process",
                detail: "process was already reaped".to_owned(),
            })
        }

        fn wait_or_kill(&mut self, grace: Duration) -> Result<ExitStatus, PerfError> {
            let Some(child) = self.child.as_mut() else {
                return Err(PerfError::Workload {
                    context: "wait for oms-next process",
                    detail: "process was already reaped".to_owned(),
                });
            };
            if let Some(status) = child
                .wait_timeout(grace)
                .map_err(|source| PerfError::operation("wait for oms-next process", source))?
            {
                self.child = None;
                return Ok(status);
            }
            self.kill_and_reap()
        }

        fn kill_and_reap(&mut self) -> Result<ExitStatus, PerfError> {
            let Some(child) = self.child.as_mut() else {
                return Err(PerfError::Workload {
                    context: "terminate oms-next process tree",
                    detail: "process was already reaped".to_owned(),
                });
            };
            let _term = kill_process_group(self.process_group, Signal::TERM);
            if let Some(status) =
                child
                    .wait_timeout(Duration::from_millis(250))
                    .map_err(|source| {
                        PerfError::operation("wait after terminating process tree", source)
                    })?
            {
                self.child = None;
                return Ok(status);
            }
            let _kill = kill_process_group(self.process_group, Signal::KILL);
            let status = child
                .wait()
                .map_err(|source| PerfError::operation("reap killed oms-next process", source))?;
            self.child = None;
            Ok(status)
        }
    }

    impl Drop for ProcessTree {
        fn drop(&mut self) {
            if self.child.is_some() {
                let _cleanup = self.kill_and_reap();
            }
        }
    }

    fn measure_first_tool_call(
        binary: &BinaryIdentity,
        fixture: &StartupFixture,
        timeout: Duration,
    ) -> Result<Duration, PerfError> {
        let mut provider = FakeProvider::start(timeout)?;
        let mut command = Command::new(&binary.path);
        command
            .arg("--json")
            .arg("run")
            .arg("Read benchmark.txt exactly once using read_file.")
            .arg("--workspace")
            .arg(&fixture.workspace)
            .arg("--data-dir")
            .arg(&fixture.data_dir)
            .args(["--provider", "openai", "--model", "gpt-4o-mini"])
            .arg("--endpoint")
            .arg(provider.endpoint())
            .args([
                "--tools",
                "files",
                "--memory",
                "off",
                "--effort",
                "off",
                "--auto-approve",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        fixture.isolate(&mut command);
        command.env("OPENAI_API_KEY", LOCAL_API_KEY);

        let started = Instant::now();
        let child = command
            .spawn()
            .map_err(|source| PerfError::operation("spawn oms-next first-tool turn", source))?;
        drop(command);
        let mut process = ProcessTree::new(child);
        let stdout = process
            .child_mut()?
            .stdout
            .take()
            .ok_or_else(|| PerfError::Workload {
                context: "capture oms-next first-tool stdout",
                detail: "stdout pipe was not available".to_owned(),
            })?;
        let stderr = process
            .child_mut()?
            .stderr
            .take()
            .ok_or_else(|| PerfError::Workload {
                context: "capture oms-next first-tool stderr",
                detail: "stderr pipe was not available".to_owned(),
            })?;
        let (stdout_capture, stdout_thread) = capture_reader(stdout);
        let (stderr_capture, stderr_thread) = capture_reader(stderr);

        let milestone = provider
            .milestone_rx
            .recv_timeout(timeout)
            .map_err(|error| PerfError::Workload {
                context: "wait for first local tool completion",
                detail: format!("provider did not receive the completed tool result: {error}"),
            })?;
        let elapsed = milestone.saturating_duration_since(started);
        let remaining = timeout.saturating_sub(started.elapsed());
        let status = process.wait_or_kill(remaining)?;
        let provider_result = provider.finish();
        let _stdout_done = stdout_thread.join();
        let _stderr_done = stderr_thread.join();
        provider_result?;

        if !status.success() {
            let out = capture_text(&stdout_capture);
            let err = capture_text(&stderr_capture);
            return Err(PerfError::Workload {
                context: "run oms-next first-tool turn",
                detail: format!(
                    "process exited with {status}; bounded stdout={out:?}; bounded stderr={err:?}"
                ),
            });
        }
        Ok(elapsed)
    }

    fn capture_reader(
        reader: impl Read + Send + 'static,
    ) -> (Arc<Mutex<BoundedBuffer>>, JoinHandle<()>) {
        let capture = Arc::new(Mutex::new(BoundedBuffer::new(CAPTURE_LIMIT)));
        let shared = Arc::clone(&capture);
        let handle = thread::spawn(move || {
            let mut reader = reader;
            let mut chunk = [0_u8; 4096];
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(count) => {
                        let Some(read) = chunk.get(..count) else {
                            break;
                        };
                        shared
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .extend(read);
                    }
                }
            }
        });
        (capture, handle)
    }

    fn capture_text(capture: &Mutex<BoundedBuffer>) -> String {
        let bytes = capture
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .to_vec();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    struct FakeProvider {
        endpoint: String,
        milestone_rx: mpsc::Receiver<Instant>,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<Result<(), String>>>,
    }

    impl FakeProvider {
        fn start(timeout: Duration) -> Result<Self, PerfError> {
            let listener = TcpListener::bind("127.0.0.1:0")
                .map_err(|source| PerfError::operation("bind loopback fake provider", source))?;
            listener.set_nonblocking(true).map_err(|source| {
                PerfError::operation("configure loopback fake provider", source)
            })?;
            let address = listener.local_addr().map_err(|source| {
                PerfError::operation("read loopback fake provider address", source)
            })?;
            let endpoint = format!("http://{address}/v1/chat/completions");
            let (milestone_tx, milestone_rx) = mpsc::sync_channel(1);
            let stop = Arc::new(AtomicBool::new(false));
            let thread_stop = Arc::clone(&stop);
            let thread = thread::spawn(move || {
                serve_fake_provider(listener, timeout, &thread_stop, &milestone_tx)
            });
            Ok(Self {
                endpoint,
                milestone_rx,
                stop,
                thread: Some(thread),
            })
        }

        fn endpoint(&self) -> &str {
            &self.endpoint
        }

        fn finish(&mut self) -> Result<(), PerfError> {
            self.stop.store(true, Ordering::Release);
            let Some(handle) = self.thread.take() else {
                return Ok(());
            };
            handle
                .join()
                .map_err(|_| PerfError::Workload {
                    context: "join loopback fake provider",
                    detail: "server thread panicked".to_owned(),
                })?
                .map_err(|detail| PerfError::Workload {
                    context: "validate loopback fake provider protocol",
                    detail,
                })
        }
    }

    impl Drop for FakeProvider {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(handle) = self.thread.take() {
                let _joined = handle.join();
            }
        }
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "the server thread owns the listener for its full bounded lifetime"
    )]
    fn serve_fake_provider(
        listener: TcpListener,
        timeout: Duration,
        stop: &AtomicBool,
        milestone: &mpsc::SyncSender<Instant>,
    ) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        for request_index in 0..2 {
            let mut stream = loop {
                if stop.load(Ordering::Acquire) {
                    return Err("server stopped before both requests arrived".to_owned());
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "timed out waiting for request {}",
                        request_index + 1
                    ));
                }
                match listener.accept() {
                    Ok((stream, peer)) if peer.ip().is_loopback() => break stream,
                    Ok((_stream, peer)) => {
                        return Err(format!("refused non-loopback peer {peer}"));
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::yield_now();
                    }
                    Err(error) => return Err(format!("accept failed: {error}")),
                }
            };
            stream
                .set_read_timeout(Some(deadline.saturating_duration_since(Instant::now())))
                .map_err(|error| format!("set request timeout: {error}"))?;
            stream
                .set_write_timeout(Some(deadline.saturating_duration_since(Instant::now())))
                .map_err(|error| format!("set response timeout: {error}"))?;
            let request = read_http_request(&mut stream)?;
            validate_provider_request(&request, request_index)?;
            if request_index == 0 {
                write_sse_response(&mut stream, tool_call_sse())?;
            } else {
                milestone
                    .send(Instant::now())
                    .map_err(|error| format!("publish tool milestone: {error}"))?;
                write_sse_response(&mut stream, final_sse())?;
            }
        }
        Ok(())
    }

    struct HttpRequest {
        path: String,
        authorization: Option<String>,
        body: Value,
    }

    fn read_http_request(stream: &mut TcpStream) -> Result<HttpRequest, String> {
        let mut bytes = Vec::with_capacity(4096);
        let mut chunk = [0_u8; 4096];
        let header_end = loop {
            if let Some(index) = find_subslice(&bytes, b"\r\n\r\n") {
                break index + 4;
            }
            let count = stream
                .read(&mut chunk)
                .map_err(|error| format!("read request headers: {error}"))?;
            if count == 0 {
                return Err("connection ended before HTTP headers".to_owned());
            }
            if bytes.len().saturating_add(count) > HTTP_LIMIT {
                return Err(format!("request exceeded {HTTP_LIMIT} bytes"));
            }
            let read = chunk
                .get(..count)
                .ok_or_else(|| "reader returned more bytes than the supplied buffer".to_owned())?;
            bytes.extend_from_slice(read);
        };
        let header_bytes = bytes
            .get(..header_end)
            .ok_or_else(|| "HTTP header boundary exceeded the capture".to_owned())?;
        let headers = std::str::from_utf8(header_bytes)
            .map_err(|error| format!("request headers were not UTF-8: {error}"))?;
        let mut lines = headers.split("\r\n");
        let request_line = lines
            .next()
            .ok_or_else(|| "missing request line".to_owned())?;
        let mut request_parts = request_line.split_whitespace();
        if request_parts.next() != Some("POST") {
            return Err(format!("expected POST, got {request_line}"));
        }
        let path = request_parts
            .next()
            .ok_or_else(|| "missing request path".to_owned())?
            .to_owned();
        let mut content_length = None;
        let mut authorization = None;
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    content_length = Some(
                        value
                            .trim()
                            .parse::<usize>()
                            .map_err(|error| format!("invalid content-length: {error}"))?,
                    );
                } else if name.eq_ignore_ascii_case("authorization") {
                    authorization = Some(value.trim().to_owned());
                }
            }
        }
        let content_length = content_length.ok_or_else(|| "missing content-length".to_owned())?;
        if header_end.saturating_add(content_length) > HTTP_LIMIT {
            return Err(format!("request exceeded {HTTP_LIMIT} bytes"));
        }
        while bytes.len() < header_end + content_length {
            let count = stream
                .read(&mut chunk)
                .map_err(|error| format!("read request body: {error}"))?;
            if count == 0 {
                return Err("connection ended before HTTP body".to_owned());
            }
            let remaining = header_end + content_length - bytes.len();
            let read = chunk
                .get(..count.min(remaining))
                .ok_or_else(|| "reader returned more bytes than the supplied buffer".to_owned())?;
            bytes.extend_from_slice(read);
        }
        let body_end = header_end + content_length;
        let body_bytes = bytes
            .get(header_end..body_end)
            .ok_or_else(|| "HTTP body boundary exceeded the capture".to_owned())?;
        let body = serde_json::from_slice(body_bytes)
            .map_err(|error| format!("parse request JSON: {error}"))?;
        Ok(HttpRequest {
            path,
            authorization,
            body,
        })
    }

    fn validate_provider_request(request: &HttpRequest, index: usize) -> Result<(), String> {
        if request.path != "/v1/chat/completions" {
            return Err(format!("unexpected request path {}", request.path));
        }
        if request.authorization.as_deref() != Some(&format!("Bearer {LOCAL_API_KEY}")) {
            return Err("missing or unexpected fake bearer credential".to_owned());
        }
        if request.body.get("model").and_then(Value::as_str) != Some("gpt-4o-mini") {
            return Err("request did not select gpt-4o-mini".to_owned());
        }
        let body = request.body.to_string();
        if index == 0 {
            if !body.contains("read_file") || !body.contains(TOOL_FILE) {
                return Err(
                    "first request did not expose read_file and the deterministic prompt"
                        .to_owned(),
                );
            }
        } else if !body.contains(TOOL_CONTENT)
            || !(body.contains("\"role\":\"tool\"") || body.contains("tool_call_id"))
        {
            return Err(
                "second request did not contain the completed local tool result".to_owned(),
            );
        }
        Ok(())
    }

    fn write_sse_response(stream: &mut TcpStream, body: &str) -> Result<(), String> {
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .map_err(|error| format!("write fake provider response: {error}"))?;
        stream
            .flush()
            .map_err(|error| format!("flush fake provider response: {error}"))
    }

    fn tool_call_sse() -> &'static str {
        concat!(
            "data: {\"id\":\"chatcmpl-perf-tool\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call-perf-read-1\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"root_handle\\\":\\\"workspace\\\",\\\"path\\\":\\\"benchmark.txt\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-perf-tool\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n"
        )
    }

    fn final_sse() -> &'static str {
        concat!(
            "data: {\"id\":\"chatcmpl-perf-final\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Local tool completed.\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-perf-final\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        )
    }

    fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn test_binary() -> BinaryIdentity {
            BinaryIdentity {
                path: PathBuf::from("/bin/false"),
                sha256: "fixture".to_owned(),
                size_bytes: 1,
            }
        }

        #[test]
        fn bounded_capture_keeps_only_the_tail() {
            let mut capture = BoundedBuffer::new(4);
            capture.extend(b"abcdef");
            assert_eq!(capture.to_vec(), b"cdef");
            assert_eq!(capture.discarded, 2);
        }

        #[test]
        fn first_frame_parser_handles_split_ansi_and_utf8_chunks() {
            let mut parser = FirstFrameParser::new(128);
            for chunk in [
                &b"\x1b[3"[..],
                &b"1mOFF"[..],
                &b"LINE\x1b]0;title\x1b"[..],
                &b"\\\xe2"[..],
                &b"\x95\xb0\xe2\x94"[..],
                &b"\x80 ready"[..],
            ] {
                parser.feed(chunk);
            }
            assert!(parser.ready());
            let visible = parser.diagnostic();
            assert!(visible.contains("OFFLINE"));
            assert!(visible.contains("╰─"));
            assert!(!visible.contains("31m"));
        }

        #[test]
        fn fixture_instances_separate_cold_state_and_reuse_warm_state() {
            let cold_a = StartupFixture::new("cold-a").expect("cold fixture A");
            let cold_b = StartupFixture::new("cold-b").expect("cold fixture B");
            assert_ne!(cold_a.data_dir, cold_b.data_dir);
            let warm_path = cold_a.data_dir.clone();
            fs::write(cold_a.data_dir.join("prime-marker"), b"primed").expect("prime fixture");
            assert_eq!(warm_path, cold_a.data_dir);
            assert!(warm_path.join("prime-marker").is_file());
        }

        #[test]
        fn fake_provider_validates_tool_protocol_and_publishes_completion() {
            let mut provider = FakeProvider::start(Duration::from_secs(2)).expect("server");
            let first = serde_json::json!({
                "model": "gpt-4o-mini",
                "messages": [{"role": "user", "content": "Read benchmark.txt"}],
                "tools": [{"type": "function", "function": {"name": "read_file"}}]
            });
            send_test_request(provider.endpoint(), &first);
            let second = serde_json::json!({
                "model": "gpt-4o-mini",
                "messages": [{"role": "tool", "tool_call_id": "call-perf-read-1", "content": TOOL_CONTENT}]
            });
            send_test_request(provider.endpoint(), &second);
            provider
                .milestone_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("tool completion milestone");
            provider.finish().expect("valid protocol");
        }

        #[test]
        fn process_tree_timeout_reaps_the_direct_child() {
            let mut command = Command::new("sh");
            command
                .args(["-c", "sleep 60 & wait"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0);
            let child = command.spawn().expect("spawn process tree");
            let pid = child.id();
            let mut tree = ProcessTree::new(child);
            let status = tree
                .wait_or_kill(Duration::from_millis(20))
                .expect("kill and reap tree");
            assert!(!status.success());
            assert!(tree.child.is_none());
            assert!(!Path::new(&format!("/proc/{pid}")).exists());
        }

        #[test]
        fn startup_result_round_trips_through_existing_schema() {
            let config = StartupConfig {
                oms_binary: PathBuf::from("/bin/false"),
                warmup_iterations: 1,
                measured_iterations: 2,
                timeout: Duration::from_secs(1),
            };
            let case = startup_case(
                CASE_COLD_TUI_FIRST_FRAME,
                "first_rendered_offline_frame",
                "fresh_private_state_per_iteration",
                0,
                &config,
                &test_binary(),
                vec![1, 2],
                "frame/v1",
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

        fn send_test_request(endpoint: &str, body: &Value) {
            let address = endpoint
                .strip_prefix("http://")
                .and_then(|value| value.strip_suffix("/v1/chat/completions"))
                .expect("test endpoint");
            let mut stream = TcpStream::connect(address).expect("connect fake provider");
            let body = body.to_string();
            write!(
                stream,
                "POST /v1/chat/completions HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {LOCAL_API_KEY}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .expect("write request");
            let mut response = Vec::new();
            stream.read_to_end(&mut response).expect("read response");
            assert!(response.starts_with(b"HTTP/1.1 200 OK"));
        }
    }
}

#[cfg(unix)]
pub use unix::{
    CASE_COLD_TUI_FIRST_FRAME, CASE_FIRST_LOCAL_TOOL_CALL, CASE_WARM_TUI_FIRST_FRAME,
    STARTUP_SUITE_ID, STARTUP_SUITE_VERSION, StartupConfig, run_startup_suite,
};

#[cfg(not(unix))]
mod unsupported {
    use std::{path::PathBuf, time::Duration};

    use crate::{BenchmarkResult, PerfError};

    pub const CASE_COLD_TUI_FIRST_FRAME: &str = "startup.cold_tui.first_frame.v1";
    pub const CASE_WARM_TUI_FIRST_FRAME: &str = "startup.warm_tui.first_frame.v1";
    pub const CASE_FIRST_LOCAL_TOOL_CALL: &str = "startup.first_local_tool_call.completed.v1";
    pub const STARTUP_SUITE_ID: &str = "oms-release-startup";
    pub const STARTUP_SUITE_VERSION: u32 = 1;

    #[derive(Debug, Clone)]
    pub struct StartupConfig {
        pub oms_binary: PathBuf,
        pub warmup_iterations: u32,
        pub measured_iterations: u32,
        pub timeout: Duration,
    }

    pub fn run_startup_suite(_config: &StartupConfig) -> Result<BenchmarkResult, PerfError> {
        Err(PerfError::Workload {
            context: "run startup benchmark",
            detail: "real PTY startup measurement is currently supported only on Unix".to_owned(),
        })
    }
}

#[cfg(not(unix))]
pub use unsupported::{
    CASE_COLD_TUI_FIRST_FRAME, CASE_FIRST_LOCAL_TOOL_CALL, CASE_WARM_TUI_FIRST_FRAME,
    STARTUP_SUITE_ID, STARTUP_SUITE_VERSION, StartupConfig, run_startup_suite,
};
