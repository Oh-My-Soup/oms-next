//! Isolated runtime profiles (`--profile` / `OMS_PROFILE`), session-resume profile inference,
//! and shell wrapper alias generation (`--alias` / `oms-next profile alias`).
//!
//! # Security Invariants
//! - `#![forbid(unsafe_code)]`
//! - Profile and alias identifiers reject path separators, `..`, leading `-`/`.`, control chars,
//!   and Windows reserved device names (`CS-27`, `CS-34`), preventing directory traversal and shell
//!   command injection.
//! - Profile directory discovery skips symlinked directories (`CS-48`).

#![forbid(unsafe_code)]

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use oms_contracts::SessionId;
use oms_platform_user::config_home;
use oms_storage_sqlite::SqliteSessionStore;

use crate::config::{CONFIG_HOME_UNKNOWN, OmsResult, default_data_dir};

/// Environment variable selecting an isolated runtime profile when `--profile` is omitted.
pub const OMS_PROFILE_ENV: &str = "OMS_PROFILE";

/// Maximum permitted byte length of a profile or shell alias identifier (`CS-37`).
const MAX_IDENTIFIER_LEN: usize = 64;

/// Windows reserved device basenames rejected on every platform for portability (`CS-27`).
const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// Supported shell dialects for wrapper aliases and shell completions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellKind {
    Bash,
    Zsh,
    Fish,
    PowerShell,
}

impl ShellKind {
    /// Parse a shell dialect name (`bash`, `zsh`, `fish`, `powershell`/`pwsh`).
    pub fn parse(raw: &str) -> OmsResult<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "bash" => Ok(Self::Bash),
            "zsh" => Ok(Self::Zsh),
            "fish" => Ok(Self::Fish),
            "powershell" | "pwsh" | "ps" => Ok(Self::PowerShell),
            other => Err(format!(
                "unsupported shell `{other}` (expected `bash`, `zsh`, `fish`, or `powershell`)"
            )),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::Zsh => "zsh",
            Self::Fish => "fish",
            Self::PowerShell => "powershell",
        }
    }

    /// Infer the user's preferred shell from `$SHELL` (falling back to PowerShell on Windows and
    /// Bash on Unix).
    pub fn detect_default() -> Self {
        if let Ok(shell_env) = std::env::var("SHELL") {
            let lower = shell_env.to_ascii_lowercase();
            if lower.contains("zsh") {
                return Self::Zsh;
            }
            if lower.contains("fish") {
                return Self::Fish;
            }
            if lower.contains("pwsh") || lower.contains("powershell") {
                return Self::PowerShell;
            }
            if lower.contains("bash") {
                return Self::Bash;
            }
        }
        if cfg!(windows) {
            Self::PowerShell
        } else {
            Self::Bash
        }
    }
}

/// Validate and normalize a runtime profile name (`[A-Za-z0-9][A-Za-z0-9_-]{0,63}`).
pub fn validate_profile_name(raw: &str) -> OmsResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("profile name must not be empty".to_owned());
    }
    if trimmed.len() > MAX_IDENTIFIER_LEN {
        return Err(format!(
            "profile name `{trimmed}` exceeds maximum length of {MAX_IDENTIFIER_LEN} characters"
        ));
    }
    let mut bytes = trimmed.bytes();
    let Some(first) = bytes.next() else {
        return Err("profile name must not be empty".to_owned());
    };
    if !first.is_ascii_alphanumeric()
        || !bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(format!(
            "invalid profile name `{trimmed}` (must start with ASCII letter/digit and contain only letters, digits, `-`, or `_`)"
        ));
    }
    let lower = trimmed.to_ascii_lowercase();
    if WINDOWS_RESERVED_NAMES.contains(&lower.as_str()) {
        return Err(format!(
            "invalid profile name `{trimmed}` (reserved platform device name)"
        ));
    }
    Ok(lower)
}

/// Validate a shell alias/function identifier (`[A-Za-z][A-Za-z0-9_-]{0,63}`).
pub fn validate_alias_name(raw: &str) -> OmsResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("alias name must not be empty".to_owned());
    }
    if trimmed.len() > MAX_IDENTIFIER_LEN {
        return Err(format!(
            "alias name `{trimmed}` exceeds maximum length of {MAX_IDENTIFIER_LEN} characters"
        ));
    }
    let mut bytes = trimmed.bytes();
    let Some(first) = bytes.next() else {
        return Err("alias name must not be empty".to_owned());
    };
    if !first.is_ascii_alphabetic()
        || !bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(format!(
            "invalid alias name `{trimmed}` (must start with an ASCII letter and contain only letters, digits, `-`, or `_`)"
        ));
    }
    Ok(trimmed.to_owned())
}

/// Resolve the active runtime profile from explicit `--profile` or `OMS_PROFILE`.
///
/// Returns `Ok(None)` when neither is set or when `"default"` is explicitly selected.
pub fn resolve_active_profile_name(cli_profile: Option<&str>) -> OmsResult<Option<String>> {
    let raw = match cli_profile.map(str::trim).filter(|val| !val.is_empty()) {
        Some(value) => Some(value.to_owned()),
        None => std::env::var(OMS_PROFILE_ENV)
            .ok()
            .map(|val| val.trim().to_owned())
            .filter(|val| !val.is_empty()),
    };
    let Some(raw_name) = raw else {
        return Ok(None);
    };
    let normalized = validate_profile_name(&raw_name)?;
    if normalized == "default" {
        return Ok(None);
    }
    Ok(Some(normalized))
}

/// Isolated `config.toml` path for `profile` (`<config_home>/oms-next/profiles/<profile>/config.toml`).
pub fn profile_config_path(profile: &str) -> OmsResult<PathBuf> {
    let valid = validate_profile_name(profile)?;
    let root = config_home()
        .ok_or_else(|| format!("cannot resolve config directory ({CONFIG_HOME_UNKNOWN})"))?;
    Ok(root
        .join("oms-next")
        .join("profiles")
        .join(valid)
        .join("config.toml"))
}

/// Isolated data directory for `profile` (`<default_data_dir>/profiles/<profile>`).
pub fn profile_data_dir(profile: &str) -> OmsResult<PathBuf> {
    let valid = validate_profile_name(profile)?;
    Ok(default_data_dir()?.join("profiles").join(valid))
}

/// Return sorted, validated profile names discovered under the config and data profile roots.
pub fn list_profiles() -> Vec<String> {
    let mut names = BTreeSet::new();
    if let Some(cfg_root) = config_home() {
        collect_profile_dirs(&cfg_root.join("oms-next").join("profiles"), &mut names);
    }
    if let Ok(data_root) = default_data_dir() {
        collect_profile_dirs(&data_root.join("profiles"), &mut names);
    }
    names.into_iter().collect()
}

fn collect_profile_dirs(root: &Path, out: &mut BTreeSet<String>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        if let Some(name) = entry.file_name().to_str() {
            if let Ok(valid) = validate_profile_name(name) {
                out.insert(valid);
            }
        }
    }
}

/// Infer which isolated profile owns `session_id` when resuming without an explicit `--profile`
/// and the session is absent from the default data directory.
///
/// Returns `Some((profile_name, data_dir))` ONLY when exactly one profile contains `session_id`
/// (fail-closed on ambiguity so we never silently open the wrong profile).
pub fn infer_profile_for_session(session_id: u64) -> Option<(String, PathBuf)> {
    let Ok(base_data_dir) = default_data_dir() else {
        return None;
    };
    infer_profile_for_session_in(&base_data_dir, session_id)
}

pub(crate) fn infer_profile_for_session_in(
    base_data_dir: &Path,
    session_id: u64,
) -> Option<(String, PathBuf)> {
    if session_id == 0 {
        return None;
    }
    if session_exists_in_data_dir(base_data_dir, session_id) {
        return None;
    }
    let mut profiles = BTreeSet::new();
    collect_profile_dirs(&base_data_dir.join("profiles"), &mut profiles);

    let mut matches = Vec::new();
    for profile in profiles {
        let dir = base_data_dir.join("profiles").join(&profile);
        if session_exists_in_data_dir(&dir, session_id) {
            matches.push((profile, dir));
        }
    }
    if matches.len() == 1 {
        matches.into_iter().next()
    } else {
        None
    }
}

fn session_exists_in_data_dir(data_dir: &Path, session_id: u64) -> bool {
    let db_path = data_dir.join("sessions.sqlite");
    let Ok(meta) = fs::symlink_metadata(&db_path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return false;
    }
    let Ok(store) = SqliteSessionStore::open(&db_path) else {
        return false;
    };
    let target = SessionId::new(session_id);
    store
        .inspect_session_leases(&[target])
        .is_ok_and(|rows| rows.iter().any(|row| row.session_id == target))
}

/// Render a shell wrapper function binding `alias_name` to `OMS_PROFILE=<profile> oms-next`.
pub fn render_profile_alias_script(
    alias_name: &str,
    profile: &str,
    shell: ShellKind,
) -> OmsResult<String> {
    let alias = validate_alias_name(alias_name)?;
    let prof = validate_profile_name(profile)?;
    let script = match shell {
        ShellKind::Bash | ShellKind::Zsh => format!(
            "# oms-next profile wrapper for `{prof}`\n{alias}() {{\n    OMS_PROFILE='{prof}' command oms-next \"$@\"\n}}\n"
        ),
        ShellKind::Fish => format!(
            "# oms-next profile wrapper for `{prof}`\nfunction {alias} --wraps oms-next --description 'oms-next ({prof} profile)'\n    env OMS_PROFILE='{prof}' oms-next $argv\nend\n"
        ),
        ShellKind::PowerShell => format!(
            "# oms-next profile wrapper for `{prof}`\nfunction {alias} {{\n    $prev = $env:OMS_PROFILE\n    $env:OMS_PROFILE = '{prof}'\n    try {{\n        & oms-next @args\n    }} finally {{\n        if ($null -eq $prev) {{ Remove-Item Env:OMS_PROFILE -ErrorAction SilentlyContinue }} else {{ $env:OMS_PROFILE = $prev }}\n    }}\n}}\n"
        ),
    };
    Ok(script)
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use oms_contracts::{BranchId, EngineId, ExecutionContextScope, LeaseEpoch, SessionHeader};

    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "oms-next-profile-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn profile_and_alias_validation_rejects_traversal_injection_and_reserved_names() {
        assert_eq!(validate_profile_name("Work_1-a").unwrap(), "work_1-a");
        assert_eq!(validate_alias_name("oms-work").unwrap(), "oms-work");

        for bad_profile in [
            "",
            "   ",
            "../escape",
            "a/b",
            "a\\b",
            "-flag",
            ".hidden",
            "semi;colon",
            "con",
            "NUL",
            &"a".repeat(65),
        ] {
            assert!(
                validate_profile_name(bad_profile).is_err(),
                "expected invalid profile: `{bad_profile}`"
            );
        }

        for bad_alias in [
            "",
            "1bad",
            "foo;rm",
            "foo bar",
            "$(whoami)",
            &"a".repeat(65),
        ] {
            assert!(
                validate_alias_name(bad_alias).is_err(),
                "expected invalid alias: `{bad_alias}`"
            );
        }
    }

    #[test]
    fn alias_wrapper_renders_for_all_four_shells() {
        for (shell, expected) in [
            (
                ShellKind::Bash,
                "OMS_PROFILE='work' command oms-next \"$@\"",
            ),
            (ShellKind::Zsh, "OMS_PROFILE='work' command oms-next \"$@\""),
            (ShellKind::Fish, "env OMS_PROFILE='work' oms-next $argv"),
            (ShellKind::PowerShell, "$env:OMS_PROFILE = 'work'"),
        ] {
            let rendered = render_profile_alias_script("oms-work", "work", shell).unwrap();
            assert!(rendered.contains("oms-work"), "{rendered}");
            assert!(rendered.contains(expected), "{rendered}");
        }
    }

    fn dummy_header(session_id: u64) -> SessionHeader {
        SessionHeader {
            session_id: SessionId::new(session_id),
            active_branch_id: BranchId::initial(),
            revision: 0,
            lease_holder: EngineId::new(1),
            lease_epoch: LeaseEpoch::initial(),
            context_scope: ExecutionContextScope::UserGlobal,
            schema_version: semver::Version::new(2, 0, 0),
            created_at_unix_ms: 1,
            updated_at_unix_ms: 1,
        }
    }

    #[test]
    fn profile_inference_finds_unique_owner_and_fails_closed_on_ambiguity() {
        let dir = temp_dir("infer");
        let work_dir = dir.join("profiles").join("work");
        let personal_dir = dir.join("profiles").join("personal");
        fs::create_dir_all(&work_dir).unwrap();
        fs::create_dir_all(&personal_dir).unwrap();

        let work_store = SqliteSessionStore::open(work_dir.join("sessions.sqlite")).unwrap();
        work_store
            .create_session(dummy_header(42), EngineId::new(1), LeaseEpoch::initial())
            .unwrap();

        let inferred = infer_profile_for_session_in(&dir, 42);
        assert_eq!(inferred, Some(("work".to_owned(), work_dir)));

        // If a second profile also has session 42, inference must fail closed (`None`).
        let personal_store =
            SqliteSessionStore::open(personal_dir.join("sessions.sqlite")).unwrap();
        personal_store
            .create_session(dummy_header(42), EngineId::new(1), LeaseEpoch::initial())
            .unwrap();
        assert_eq!(infer_profile_for_session_in(&dir, 42), None);

        drop(work_store);
        drop(personal_store);
        fs::remove_dir_all(&dir).unwrap();
    }
}
