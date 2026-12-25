//! Opt-in CLI runners for `import`, `export-html`, `anonymize`, `archive`, `service`, `update`,
//! and `skills` backed by `oms-session-ops`.

#![forbid(unsafe_code)]
#![cfg_attr(
    feature = "session-ops",
    expect(clippy::print_stdout, reason = "command line output")
)]

use std::path::{Path, PathBuf};

#[cfg(feature = "session-ops")]
use oms_admin::json_output::print_json;

use crate::config::OmsResult;
#[cfg(not(feature = "session-ops"))]
use crate::modules::format_enable_hint;

/// Action for `oms-next archive`.
#[derive(Debug, Clone)]
pub enum ArchiveAction {
    Index {
        path: PathBuf,
        project: Option<String>,
    },
    Search {
        query: String,
        limit: usize,
    },
    Stats,
}

/// Action for `oms-next skills`.
#[derive(Debug, Clone)]
pub enum SkillsAction {
    List,
    Inspect { name: String },
    Enable { name: String },
    Disable { name: String },
    Remove { name: String },
    Install { dir: PathBuf, force: bool },
}

/// Run `oms-next import --from <claude|codex|agy> <path>`.
#[cfg(feature = "session-ops")]
pub fn run_import_cmd(
    from: &str,
    path: &Path,
    out: Option<&Path>,
    json_out: bool,
) -> OmsResult<()> {
    use oms_session_ops::{ForeignSource, ImportLimits, import_session_from_path};

    let source = ForeignSource::parse_tag(from)
        .map_err(|error| format!("unsupported import source `{from}`: {error}"))?;

    let session = import_session_from_path(source, path, &ImportLimits::default())
        .map_err(|error| format!("import failed: {error}"))?;

    if let Some(target) = out {
        let encoded = serde_json::to_vec_pretty(&session)
            .map_err(|error| format!("failed serializing imported session: {error}"))?;
        oms_platform_user::replace_public_file(target, &encoded)
            .map_err(|error| format!("failed writing `{}`: {error}", target.display()))?;
    }

    if json_out {
        return print_json(&serde_json::json!({
            "session_id": session.id.as_str(),
            "source": from,
            "messages": session.messages.len(),
            "branches": session.branches.len(),
            "out": out.map(|path| path.display().to_string()),
        }));
    }
    println!(
        "Imported {} session `{}` ({} messages, {} branches).",
        from,
        session.id.as_str(),
        session.messages.len(),
        session.branches.len()
    );
    Ok(())
}

#[cfg(not(feature = "session-ops"))]
pub fn run_import_cmd(
    _from: &str,
    _path: &Path,
    _out: Option<&Path>,
    _json_out: bool,
) -> OmsResult<()> {
    Err(format_enable_hint("session-ops", None))
}

/// Run `oms-next export-html --session-id <id> --out <path>`.
#[cfg(feature = "session-ops")]
pub fn run_export_html_cmd(
    data_dir: &Path,
    session_id: u64,
    out_path: &Path,
    theme: &str,
    json_out: bool,
) -> OmsResult<()> {
    use oms_contracts::{ContentBlock, MessageRole as ContractRole, SessionId, ToolOutcome};
    use oms_session_ops::{
        ExportThemeMode, ForeignSource, HtmlExportOptions, ImportedBranch, ImportedBranchId,
        ImportedMessage, ImportedMessageId, ImportedSession, ImportedSessionId,
        MessageContentBlock, MessageRole, write_session_html_file,
    };
    use oms_storage_sqlite::SqliteSessionStore;

    let theme_mode = match theme.trim().to_ascii_lowercase().as_str() {
        "auto" => ExportThemeMode::Auto,
        "dark" => ExportThemeMode::Dark,
        "light" => ExportThemeMode::Light,
        other => {
            return Err(format!(
                "invalid --theme `{other}` (expected `auto`, `dark`, or `light`)"
            ));
        }
    };

    let db_path = data_dir.join("sessions.sqlite");
    let store = SqliteSessionStore::open(&db_path)
        .map_err(|error| format!("failed opening `{}`: {error}", db_path.display()))?;
    let sid = SessionId::new(session_id);
    let summary = store
        .load_session_summary(sid)
        .map_err(|error| format!("failed reading session #{session_id}: {error}"))?
        .ok_or_else(|| format!("session #{session_id} not found"))?;
    let branch_id = summary.header.active_branch_id;
    let transcript = futures_lite_block_on_transcript(&store, sid, branch_id)?;

    let session_key = ImportedSessionId::new(format!("sess-{session_id}"))
        .map_err(|error| format!("invalid session id: {error}"))?;
    let branch_key = ImportedBranchId::new(format!("branch-{}", branch_id.as_u64()))
        .map_err(|error| format!("invalid branch id: {error}"))?;

    let mut messages = Vec::with_capacity(transcript.len());
    for (idx, msg) in transcript.iter().enumerate() {
        let msg_id = ImportedMessageId::new(format!("m-{}", idx.saturating_add(1)))
            .map_err(|error| format!("invalid message id: {error}"))?;
        let role = match msg.role {
            ContractRole::System | ContractRole::Developer => MessageRole::System,
            ContractRole::User => MessageRole::User,
            ContractRole::Assistant => MessageRole::Assistant,
            ContractRole::Tool => MessageRole::ToolResult,
        };
        let mut blocks = Vec::new();
        for block in &msg.content {
            match block {
                ContentBlock::Text { text } => {
                    blocks.push(MessageContentBlock::Text { text: text.clone() });
                }
                ContentBlock::Reasoning { text, .. } => {
                    blocks.push(MessageContentBlock::Thinking {
                        thinking: text.clone(),
                    });
                }
                ContentBlock::ToolCall(call) => {
                    blocks.push(MessageContentBlock::ToolUse {
                        call_id: call.logical_call_id.to_string(),
                        name: call.tool_name.clone(),
                        arguments: call.arguments_json.clone(),
                    });
                }
                ContentBlock::ToolResult(result) => {
                    let (output, is_error) = match &result.outcome {
                        ToolOutcome::Completed { output } => {
                            let text = serde_json::to_string(&output.content_blocks)
                                .unwrap_or_else(|_| format!("{:?}", output.content_blocks));
                            (text, output.is_error)
                        }
                        other => (format!("{other:?}"), true),
                    };
                    blocks.push(MessageContentBlock::ToolResult {
                        call_id: result.logical_call_id.to_string(),
                        tool_name: result.tool_name.clone(),
                        output,
                        is_error,
                    });
                }
                _ => {}
            }
        }
        messages.push(ImportedMessage {
            id: msg_id,
            parent_id: None,
            branch_id: branch_key.clone(),
            role,
            timestamp_ms: i64::try_from(summary.header.updated_at_unix_ms).unwrap_or(0),
            model: None,
            stop_reason: None,
            blocks,
            usage: None,
            is_meta: false,
            error_message: None,
        });
    }

    let head_message_id = messages.last().map(|msg| msg.id.clone());
    let message_count = messages.len();
    let imported = ImportedSession {
        id: session_key,
        source: ForeignSource::Claude,
        title: summary.title,
        cwd: None,
        created_at_ms: i64::try_from(summary.header.created_at_unix_ms).unwrap_or(0),
        modified_at_ms: i64::try_from(summary.header.updated_at_unix_ms).unwrap_or(0),
        forked_from: None,
        messages,
        branches: vec![ImportedBranch {
            id: branch_key.clone(),
            name: format!("Branch {}", branch_id.as_u64()),
            fork_from_message_id: None,
            head_message_id,
            message_count,
        }],
        active_branch_id: branch_key,
        subagent_traces: Vec::new(),
        warnings: Vec::new(),
    };

    let options = HtmlExportOptions {
        theme_mode,
        ..HtmlExportOptions::default()
    };
    let bytes = write_session_html_file(&imported, out_path, &options)
        .map_err(|error| format!("HTML export failed: {error}"))?;
    if json_out {
        return print_json(&serde_json::json!({
            "session_id": session_id,
            "out": out_path.display().to_string(),
            "bytes": bytes,
        }));
    }
    println!(
        "Exported session #{session_id} to `{}` ({bytes} bytes).",
        out_path.display()
    );
    Ok(())
}

#[cfg(feature = "session-ops")]
fn futures_lite_block_on_transcript(
    store: &oms_storage_sqlite::SqliteSessionStore,
    session_id: oms_contracts::SessionId,
    branch_id: oms_contracts::BranchId,
) -> OmsResult<Vec<oms_contracts::CanonicalMessage>> {
    use oms_sdk::SessionStore as _;
    tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current()
            .block_on(store.load_transcript(session_id, branch_id))
            .map_err(|error| format!("failed loading transcript: {error}"))
    })
}

#[cfg(not(feature = "session-ops"))]
pub fn run_export_html_cmd(
    _data_dir: &Path,
    _session_id: u64,
    _out_path: &Path,
    _theme: &str,
    _json_out: bool,
) -> OmsResult<()> {
    Err(format_enable_hint("session-ops", None))
}

/// Run `oms-next anonymize <path> --out <path>`.
#[cfg(feature = "session-ops")]
fn read_text_file_bounded(path: &Path, max_bytes: usize, label: &str) -> OmsResult<String> {
    use std::io::Read as _;

    let file = std::fs::File::open(path)
        .map_err(|error| format!("failed opening `{}`: {error}", path.display()))?;
    let cap = u64::try_from(max_bytes)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let mut buf = Vec::new();
    file.take(cap)
        .read_to_end(&mut buf)
        .map_err(|error| format!("failed reading `{}`: {error}", path.display()))?;
    if buf.len() > max_bytes {
        return Err(format!(
            "{label} `{}` exceeds maximum size of {max_bytes} bytes",
            path.display()
        ));
    }
    String::from_utf8(buf)
        .map_err(|error| format!("{label} `{}` is not valid UTF-8: {error}", path.display()))
}

#[cfg(feature = "session-ops")]
fn read_text_prefix_bounded(path: &Path, max_bytes: usize) -> Option<String> {
    use std::io::Read as _;

    let file = std::fs::File::open(path).ok()?;
    let cap = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    let mut buf = Vec::new();
    file.take(cap).read_to_end(&mut buf).ok()?;
    let truncated = buf.len() == max_bytes;
    let mut sample = String::from_utf8_lossy(&buf).into_owned();
    if truncated {
        if let Some(last_nl) = sample.rfind('\n') {
            sample.truncate(last_nl);
        }
    }
    Some(sample)
}

#[cfg(feature = "session-ops")]
pub fn run_anonymize_cmd(
    input_path: &Path,
    out_path: &Path,
    salt: Option<&str>,
    json_out: bool,
) -> OmsResult<()> {
    use oms_session_ops::{
        ANONYMIZED_REVIEW_NOTE, AnonymizerConfig, DEFAULT_MAX_ANONYMIZE_BYTES, SecretSalt,
        SessionAnonymizer,
    };

    let raw = read_text_file_bounded(input_path, DEFAULT_MAX_ANONYMIZE_BYTES, "anonymize input")?;
    let salt_bytes = match salt.filter(|val| !val.is_empty()) {
        Some(custom) => custom.as_bytes().to_vec(),
        None => format!(
            "oms-anon-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(1, |dur| dur.as_nanos())
        )
        .into_bytes(),
    };
    let secret_salt =
        SecretSalt::new(salt_bytes).map_err(|error| format!("invalid salt: {error}"))?;
    let mut anonymizer = SessionAnonymizer::new(AnonymizerConfig::with_salt(secret_salt));
    let output = anonymizer
        .anonymize_jsonl(&raw, DEFAULT_MAX_ANONYMIZE_BYTES)
        .map_err(|error| format!("anonymization failed: {error}"))?;
    oms_platform_user::replace_public_file(out_path, output.as_bytes())
        .map_err(|error| format!("failed writing `{}`: {error}", out_path.display()))?;

    let stats = anonymizer.stats().clone();
    if json_out {
        return print_json(&serde_json::json!({
            "out": out_path.display().to_string(),
            "bytes": output.len(),
            "stats": format!("{stats:?}"),
            "note": ANONYMIZED_REVIEW_NOTE,
        }));
    }
    println!(
        "Wrote anonymized transcript ({} bytes) to `{}`.",
        output.len(),
        out_path.display()
    );
    println!("Note: {ANONYMIZED_REVIEW_NOTE}");
    Ok(())
}

#[cfg(not(feature = "session-ops"))]
pub fn run_anonymize_cmd(
    _input_path: &Path,
    _out_path: &Path,
    _salt: Option<&str>,
    _json_out: bool,
) -> OmsResult<()> {
    Err(format_enable_hint("session-ops", None))
}

/// Run `oms-next archive index|search|stats` backed by SQLite FTS5 `TranscriptArchive`.
#[cfg(feature = "session-ops")]
pub fn run_archive_cmd(data_dir: &Path, action: ArchiveAction, json_out: bool) -> OmsResult<()> {
    use oms_session_ops::{
        ArchiveSearchQuery, ForeignSource, ImportLimits, TranscriptArchive, detect_foreign_source,
    };

    let db_path = data_dir.join("transcripts.db");
    let mut archive = TranscriptArchive::open(&db_path)
        .map_err(|error| format!("failed opening archive `{}`: {error}", db_path.display()))?;

    match action {
        ArchiveAction::Index { path, project } => {
            const SOURCE_SNIFF_MAX_BYTES: usize = 256 * 1024;
            let source = match project.as_deref() {
                Some(tag) => ForeignSource::parse_tag(tag).unwrap_or(ForeignSource::Claude),
                None => read_text_prefix_bounded(&path, SOURCE_SNIFF_MAX_BYTES)
                    .and_then(|sample| detect_foreign_source(&sample))
                    .unwrap_or(ForeignSource::Claude),
            };
            let report = archive
                .index_jsonl_file(source, &path, &ImportLimits::default())
                .map_err(|error| format!("archive index failed: {error}"))?;
            if json_out {
                return print_json(&report);
            }
            println!(
                "Indexed `{}` (session `{}`): {} message(s) added.",
                path.display(),
                report.session_id,
                report.messages_added
            );
            Ok(())
        }
        ArchiveAction::Search { query, limit } => {
            let mut search = ArchiveSearchQuery::new(query);
            search.limit = limit;
            let hits = archive
                .search_archive(&search)
                .map_err(|error| format!("archive search failed: {error}"))?;
            if json_out {
                return print_json(&hits);
            }
            if hits.is_empty() {
                println!("No archived transcript matches found.");
            } else {
                println!("Archive Hits ({}):", hits.len());
                for hit in &hits {
                    let cwd = if hit.project_cwd.is_empty() {
                        "-"
                    } else {
                        hit.project_cwd.as_str()
                    };
                    println!("  [{}] {cwd}: {}", hit.session_id, hit.snippet);
                }
            }
            Ok(())
        }
        ArchiveAction::Stats => {
            let stats = archive
                .stats()
                .map_err(|error| format!("archive stats failed: {error}"))?;
            if json_out {
                return print_json(&stats);
            }
            println!(
                "Transcript Archive (`{}`): {} session(s), {} message(s).",
                db_path.display(),
                stats.session_count,
                stats.message_count
            );
            Ok(())
        }
    }
}

#[cfg(not(feature = "session-ops"))]
pub fn run_archive_cmd(_data_dir: &Path, _action: ArchiveAction, _json_out: bool) -> OmsResult<()> {
    Err(format_enable_hint("session-ops", None))
}

/// Run `oms-next service generate` rendering Linux `systemd --user`, macOS `launchd`, or Windows `WinSW` units.
#[cfg(feature = "session-ops")]
pub fn run_service_generate_cmd(
    platform: Option<&str>,
    id: &str,
    out: Option<&Path>,
    json_out: bool,
) -> OmsResult<()> {
    use std::collections::BTreeMap;

    use oms_session_ops::{
        DEFAULT_RESTART_DELAY_SECONDS, DEFAULT_STOP_GRACE_SECONDS, ServiceId, ServiceManifest,
        TargetServicePlatform, WindowsServiceAccount, generate_service_unit,
    };

    let target_platform = match platform.map(str::trim) {
        None | Some("") => TargetServicePlatform::current(),
        Some(raw) if raw.eq_ignore_ascii_case("linux") || raw.eq_ignore_ascii_case("systemd") => {
            TargetServicePlatform::SystemdUser
        }
        Some(raw) if raw.eq_ignore_ascii_case("macos") || raw.eq_ignore_ascii_case("launchd") => {
            TargetServicePlatform::LaunchdAgent
        }
        Some(raw) if raw.eq_ignore_ascii_case("windows") || raw.eq_ignore_ascii_case("winsw") => {
            TargetServicePlatform::WinSwXml
        }
        Some(other) => {
            return Err(format!(
                "unsupported platform `{other}` (expected `linux`, `macos`, or `windows`)"
            ));
        }
    };

    let service_id =
        ServiceId::new(id).map_err(|error| format!("invalid service id `{id}`: {error}"))?;
    let posix_or_default = |candidate: PathBuf, fallback: &str| -> PathBuf {
        if candidate.to_str().is_some_and(|raw| raw.starts_with('/')) {
            candidate
        } else {
            PathBuf::from(fallback)
        }
    };
    let (exe, cwd, log_dir) = match target_platform {
        TargetServicePlatform::SystemdUser | TargetServicePlatform::LaunchdAgent => {
            let exe = posix_or_default(
                std::env::current_exe()
                    .unwrap_or_else(|_| PathBuf::from("/usr/local/bin/oms-next")),
                "/usr/local/bin/oms-next",
            );
            let cwd = posix_or_default(
                std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/var/lib/oms-next")),
                "/var/lib/oms-next",
            );
            let log_dir = PathBuf::from(format!(
                "{}/.oms-logs",
                cwd.to_string_lossy().trim_end_matches('/')
            ));
            (exe, cwd, log_dir)
        }
        TargetServicePlatform::WinSwXml => {
            let exe = std::env::current_exe()
                .unwrap_or_else(|_| PathBuf::from(r"C:\Program Files\oms-next\oms-next.exe"));
            let cwd = std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from(r"C:\ProgramData\oms-next"));
            let log_dir = cwd.join(".oms-logs");
            (exe, cwd, log_dir)
        }
    };
    let raw_user = oms_platform_user::user_name().unwrap_or_else(|| "oms".to_owned());
    let user = if target_platform == TargetServicePlatform::WinSwXml {
        let bare = raw_user.rsplit('\\').next().unwrap_or("oms").trim();
        if bare.is_empty() || bare.contains('%') {
            "oms".to_owned()
        } else {
            bare.to_owned()
        }
    } else {
        raw_user
    };
    let windows_account = if target_platform == TargetServicePlatform::WinSwXml {
        Some(
            WindowsServiceAccount::new(".", user.clone(), "S-1-5-21-0-0-0-1000")
                .map_err(|error| format!("invalid Windows service account: {error}"))?,
        )
    } else {
        None
    };

    let manifest = ServiceManifest {
        service_id,
        profile: None,
        user,
        executable: exe,
        arguments: vec!["daemon".to_owned(), "serve".to_owned()],
        working_directory: cwd,
        log_directory: log_dir,
        endpoint: "oms-daemon.sock".to_owned(),
        environment: BTreeMap::new(),
        stop_grace_seconds: DEFAULT_STOP_GRACE_SECONDS,
        restart_delay_seconds: DEFAULT_RESTART_DELAY_SECONDS,
        windows_account,
    };
    let generated = generate_service_unit(target_platform, &manifest)
        .map_err(|error| format!("failed generating service unit: {error}"))?;

    if let Some(path) = out {
        oms_platform_user::replace_public_file(path, generated.content.as_bytes())
            .map_err(|error| format!("failed writing `{}`: {error}", path.display()))?;
    }
    if json_out {
        return print_json(&generated);
    }
    if let Some(path) = out {
        println!(
            "Wrote {} unit `{}` to `{}`.",
            generated.unit_filename,
            generated.relative_install_path,
            path.display()
        );
    } else {
        print!("{}", generated.content);
    }
    Ok(())
}

#[cfg(not(feature = "session-ops"))]
pub fn run_service_generate_cmd(
    _platform: Option<&str>,
    _id: &str,
    _out: Option<&Path>,
    _json_out: bool,
) -> OmsResult<()> {
    Err(format_enable_hint("session-ops", None))
}

/// Run `oms-next update --check` inspecting installation ownership & release status.
#[cfg(feature = "session-ops")]
pub async fn run_update_cmd(check_only: bool, repo: Option<&str>, json_out: bool) -> OmsResult<()> {
    use oms_session_ops::{
        DEFAULT_GITHUB_REPO, OwnershipProbeContext, ReleaseCheckConfig, ReqwestReleaseTransport,
        SelfUpdater, detect_install_ownership,
    };

    let current_exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("oms-next"));
    let ownership =
        detect_install_ownership(&OwnershipProbeContext::standalone(current_exe.clone()));
    let current_version = semver::Version::parse(env!("CARGO_PKG_VERSION"))
        .unwrap_or_else(|_| semver::Version::new(0, 2, 0));
    let asset_name = format!(
        "oms-next-{}-{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    let mut cfg = ReleaseCheckConfig::new(current_version.clone(), asset_name);
    cfg.repo = repo.unwrap_or(DEFAULT_GITHUB_REPO).to_owned();

    if !check_only {
        let report = serde_json::json!({
            "current_version": current_version.to_string(),
            "binary": current_exe.display().to_string(),
            "ownership": format!("{ownership:?}"),
            "hint": "Pass `--check` to query GitHub Releases or delegate updates to your package manager.",
        });
        if json_out {
            return print_json(&report);
        }
        println!("Current version: {current_version}");
        println!("Install ownership: {ownership:?}");
        println!("Pass `--check` to check GitHub Releases for a newer verified binary.");
        return Ok(());
    }

    let transport = ReqwestReleaseTransport::new(15_000)
        .map_err(|error| format!("failed initializing release HTTP transport: {error}"))?;
    let updater = SelfUpdater::new(transport, cfg);
    let eval = updater
        .check_for_update()
        .await
        .map_err(|error| format!("update check failed: {error}"))?;
    if json_out {
        return print_json(&serde_json::json!({
            "current_version": current_version.to_string(),
            "evaluation": format!("{eval:?}"),
        }));
    }
    println!("Update check completed: {eval:?}");
    Ok(())
}

#[cfg(not(feature = "session-ops"))]
pub async fn run_update_cmd(
    _check_only: bool,
    _repo: Option<&str>,
    _json_out: bool,
) -> OmsResult<()> {
    Err(format_enable_hint("session-ops", None))
}

/// Run `oms-next skills list|inspect|enable|disable|remove|install`.
#[cfg(feature = "session-ops")]
pub fn run_skills_cmd(skills_root: &Path, action: SkillsAction, json_out: bool) -> OmsResult<()> {
    use oms_session_ops::{InstallSkillOptions, SkillName, SkillRegistryManager};

    let manager = SkillRegistryManager::open(skills_root).map_err(|error| {
        format!(
            "failed opening skills registry `{}`: {error}",
            skills_root.display()
        )
    })?;

    match action {
        SkillsAction::List => {
            let list = manager
                .list()
                .map_err(|error| format!("failed listing skills: {error}"))?;
            if json_out {
                return print_json(&list);
            }
            if list.is_empty() {
                println!("No skills installed in `{}`.", skills_root.display());
            } else {
                println!("Installed Skills ({}):", list.len());
                for skill in &list {
                    let state = if skill.enabled { "enabled" } else { "disabled" };
                    println!("  - {} [{state}] {}", skill.name, skill.description);
                }
            }
            Ok(())
        }
        SkillsAction::Inspect { name } => {
            let skill_name = SkillName::new(&name)
                .map_err(|error| format!("invalid skill name `{name}`: {error}"))?;
            let info = manager
                .inspect(&skill_name)
                .map_err(|error| format!("failed inspecting skill `{name}`: {error}"))?;
            if json_out {
                return print_json(&serde_json::json!({
                    "record": info.record,
                    "frontmatter": info.frontmatter,
                    "integrity_status": format!("{:?}", info.integrity_status),
                }));
            }
            println!(
                "Skill `{}`: enabled={}, integrity={:?}, description={}",
                info.record.name,
                info.record.enabled,
                info.integrity_status,
                info.frontmatter.description
            );
            Ok(())
        }
        SkillsAction::Enable { name } => {
            let skill_name = SkillName::new(&name)
                .map_err(|error| format!("invalid skill name `{name}`: {error}"))?;
            let record = manager
                .enable(&skill_name)
                .map_err(|error| format!("failed enabling skill `{name}`: {error}"))?;
            if json_out {
                return print_json(&record);
            }
            println!("Enabled skill `{}`.", record.name);
            Ok(())
        }
        SkillsAction::Disable { name } => {
            let skill_name = SkillName::new(&name)
                .map_err(|error| format!("invalid skill name `{name}`: {error}"))?;
            let record = manager
                .disable(&skill_name)
                .map_err(|error| format!("failed disabling skill `{name}`: {error}"))?;
            if json_out {
                return print_json(&record);
            }
            println!("Disabled skill `{}`.", record.name);
            Ok(())
        }
        SkillsAction::Remove { name } => {
            let skill_name = SkillName::new(&name)
                .map_err(|error| format!("invalid skill name `{name}`: {error}"))?;
            let removed = manager
                .remove(&skill_name)
                .map_err(|error| format!("failed removing skill `{name}`: {error}"))?;
            if json_out {
                return print_json(&serde_json::json!({
                    "name": name,
                    "removed": removed,
                }));
            }
            if removed {
                println!("Removed skill `{name}`.");
            } else {
                println!("Skill `{name}` not found.");
            }
            Ok(())
        }
        SkillsAction::Install { dir, force } => {
            let opts = InstallSkillOptions {
                overwrite: force,
                ..InstallSkillOptions::default()
            };
            let record = manager
                .install_from_dir(&dir, None, &opts)
                .map_err(|error| {
                    format!("failed installing skill from `{}`: {error}", dir.display())
                })?;
            if json_out {
                return print_json(&record);
            }
            println!(
                "Installed skill `{}` from `{}`.",
                record.name,
                dir.display()
            );
            Ok(())
        }
    }
}

#[cfg(not(feature = "session-ops"))]
pub fn run_skills_cmd(
    _skills_root: &Path,
    _action: SkillsAction,
    _json_out: bool,
) -> OmsResult<()> {
    Err(format_enable_hint("session-ops", None))
}

#[cfg(all(test, feature = "session-ops"))]
mod tests {
    use super::*;

    #[test]
    fn bounded_text_readers_reject_oversized_inputs_and_bound_source_sniffing() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "oms-next-session-ops-bounded-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sample.jsonl");
        std::fs::write(&file, "line1\nline2\nline3\nline4\n").unwrap();

        assert_eq!(
            read_text_file_bounded(&file, 64, "test input").unwrap(),
            "line1\nline2\nline3\nline4\n"
        );
        let err = read_text_file_bounded(&file, 10, "test input").unwrap_err();
        assert!(err.contains("exceeds maximum size"), "{err}");

        let prefix = read_text_prefix_bounded(&file, 14).unwrap();
        assert!(prefix.len() <= 14);
        assert_eq!(prefix, "line1\nline2");

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
