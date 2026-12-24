//! `/export`: writes the open session into a file of the workspace.

mod markdown;

use std::path::{Path, PathBuf};

use oms_contracts::{BranchId, CanonicalMessage, SessionId};
use oms_platform_fs_safe::{
    ConfinedRoot, FsSafeError, WorkspaceBoundary, check_path_text, slash_text,
};
use oms_platform_user::canonicalize;
use oms_sdk::SessionStore as _;

use self::markdown::{DocumentHead, render};
use super::{
    TuiWorkerState,
    ui::{counted, grouped},
};
use crate::{config::OmsResult, session_resume::open_session_store};

/// How many numbered names are tried if the default one is taken.
const NAME_ATTEMPTS: u32 = 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExportFormat {
    /// The conversation of the open branch, for people.
    Markdown,
    /// The whole session, for `oms-next session import-v4`.
    Jsonl,
}

/// The file that an export creates.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExportTarget {
    /// The path below the workspace, with `/` between the names and without the extension.
    stem: String,
    extension: String,
    format: ExportFormat,
    /// The user did not choose the name, so another one will do too.
    is_default_name: bool,
}

impl ExportTarget {
    /// Check the path that the user gave. An empty one means a new file in the workspace.
    fn parse(arg: &str, workspace: &Path, session_id: SessionId) -> OmsResult<Self> {
        let default_name = format!("oms-session-{}", session_id.as_u64());
        if arg.is_empty() {
            return Ok(Self {
                stem: default_name,
                extension: "md".to_owned(),
                format: ExportFormat::Markdown,
                is_default_name: true,
            });
        }
        let unquoted = arg
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
            .unwrap_or(arg);
        let refused = |reason: String| format!("`{unquoted}` cannot be used: {reason}");
        let text = check_path_text(unquoted).map_err(|error| refused(error.to_string()))?;
        let contained = WorkspaceBoundary::new(workspace)
            .and_then(|boundary| boundary.resolve(Path::new(text)))
            .map_err(|error| refused(error.to_string()))?;
        let is_folder =
            text.ends_with(['/', std::path::MAIN_SEPARATOR]) || contained.absolute.is_dir();
        if is_folder {
            let folder = slash_text(&contained.relative)
                .ok_or_else(|| refused("the name is not valid Unicode".to_owned()))?;
            let stem = if folder.is_empty() {
                default_name
            } else {
                format!("{folder}/{default_name}")
            };
            return Ok(Self {
                stem,
                extension: "md".to_owned(),
                format: ExportFormat::Markdown,
                is_default_name: true,
            });
        }

        let relative = slash_text(&contained.relative)
            .ok_or_else(|| refused("the name is not valid Unicode".to_owned()))?;
        let extension = contained
            .relative
            .extension()
            .and_then(|extension| extension.to_str());
        let Some(extension) = extension else {
            return Ok(Self {
                stem: relative,
                extension: "md".to_owned(),
                format: ExportFormat::Markdown,
                is_default_name: false,
            });
        };
        let format = if extension.eq_ignore_ascii_case("md") {
            ExportFormat::Markdown
        } else if extension.eq_ignore_ascii_case("jsonl") {
            ExportFormat::Jsonl
        } else {
            return Err(refused(
                "the name must end with `.md` or `.jsonl`".to_owned(),
            ));
        };
        let stem = relative
            .strip_suffix(extension)
            .and_then(|rest| rest.strip_suffix('.'))
            .unwrap_or(&relative);
        Ok(Self {
            stem: stem.to_owned(),
            extension: extension.to_owned(),
            format,
            is_default_name: false,
        })
    }

    /// The path of the first, second or a later attempt.
    fn path(&self, attempt: u32) -> String {
        if attempt == 1 {
            format!("{}.{}", self.stem, self.extension)
        } else {
            format!("{}-{attempt}.{}", self.stem, self.extension)
        }
    }

    /// Create the file in `workspace`. An existing file stays as it is, and a link is not
    /// followed.
    fn write(&self, workspace: &Path, content: &[u8]) -> OmsResult<PathBuf> {
        let real_workspace = canonicalize(workspace)
            .map_err(|error| format!("the workspace was not found: {error}"))?;
        let root = ConfinedRoot::open(&real_workspace).map_err(|error| error.to_string())?;
        for attempt in 1..=NAME_ATTEMPTS {
            let path = self.path(attempt);
            match root.write_file_atomic(&path, content, true, false) {
                Ok(()) => return Ok(real_workspace.join(path)),
                Err(FsSafeError::AlreadyExists { .. }) if self.is_default_name => {}
                Err(FsSafeError::AlreadyExists { .. }) => {
                    return Err(format!("`{path}` exists already, and stays as it is"));
                }
                Err(error) => return Err(error.to_string()),
            }
        }
        Err(format!(
            "there are already {NAME_ATTEMPTS} exports of this session"
        ))
    }
}

pub(super) async fn handle_export_command(state: &TuiWorkerState, arg: &str) {
    const CODE: &str = "EXPORT";
    let Some((session_id, branch_id)) = state.open_session() else {
        state
            .ui
            .warning(
                CODE,
                "No session is open yet, so there is nothing to export.",
            )
            .await;
        return;
    };
    let target = match ExportTarget::parse(arg, &state.opts.workspace, session_id) {
        Ok(target) => target,
        Err(problem) => {
            state.ui.warning(CODE, problem).await;
            return;
        }
    };
    let (content, what) = match export(state, session_id, branch_id, target.format).await {
        Ok(Some(export)) => export,
        Ok(None) => {
            state
                .ui
                .warning(CODE, "This conversation has no messages yet.")
                .await;
            return;
        }
        Err(problem) => {
            let text = format!("Nothing was exported: {problem}");
            state.ui.error(CODE, text).await;
            return;
        }
    };

    let size = content.len() as u64;
    let workspace = state.opts.workspace.clone();
    let written = tokio::task::spawn_blocking(move || target.write(&workspace, content.as_bytes()))
        .await
        .unwrap_or_else(|error| Err(format!("the write stopped: {error}")));
    match written {
        Ok(path) => {
            let text = format!(
                "Wrote {what} to `{}` ({} bytes).",
                path.display(),
                grouped(size)
            );
            state.ui.success(CODE, text).await;
        }
        Err(problem) => {
            let text = format!("Nothing was exported: {problem}.");
            state.ui.error(CODE, text).await;
        }
    }
}

/// The text of the file and what it holds. `None` if there is no message.
async fn export(
    state: &TuiWorkerState,
    session_id: SessionId,
    branch_id: BranchId,
    format: ExportFormat,
) -> OmsResult<Option<(String, String)>> {
    let Some(store) = open_session_store(&state.opts.data_dir)? else {
        return Ok(None);
    };
    let messages: Vec<CanonicalMessage> = store
        .load_transcript(session_id, branch_id)
        .await
        .map_err(|error| error.to_string())?;
    if messages.is_empty() {
        return Ok(None);
    }
    match format {
        ExportFormat::Markdown => {
            let summary = store
                .load_session_summary(session_id)
                .map_err(|error| error.to_string())?;
            let head = DocumentHead {
                session_id,
                branch_id,
                title: summary.and_then(|summary| summary.title),
                model: state
                    .active
                    .as_ref()
                    .map(|live| live.stack.provider_spec.display_name.clone()),
            };
            let text = state.redact(&render(&head, &messages));
            // Whoever reads the file could write messages that look real.
            #[cfg(feature = "mesh")]
            let text = crate::mesh_host::without_mail_codes(&text);
            let what = counted(messages.len() as u64, "message");
            Ok(Some((text, what)))
        }
        ExportFormat::Jsonl => {
            let text = tokio::task::spawn_blocking(move || store.export_jsonl_v4(session_id))
                .await
                .map_err(|error| format!("the export stopped: {error}"))?
                .map_err(|error| error.to_string())?;
            // The format has checksums, so nothing can be taken out of it.
            if state.redact(&text) != text {
                return Err(
                    "the session contains a secret that is in use now. Export it as `.md`, which leaves the secret out"
                        .to_owned(),
                );
            }
            #[cfg(feature = "mesh")]
            if state.mesh.has_code_in(&text).await {
                return Err(
                    "the session contains the code that marks the messages of its agents, which is in use until this program ends. Export it as `.md`, which leaves the code out"
                        .to_owned(),
                );
            }
            Ok(Some((text, "the whole session".to_owned())))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn temp_workspace(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("oms-next-export-{label}-{}", std::process::id()));
        fs::create_dir_all(dir.join("notes")).unwrap();
        canonicalize(&dir).unwrap()
    }

    fn parse(arg: &str, workspace: &Path) -> OmsResult<(String, ExportFormat)> {
        ExportTarget::parse(arg, workspace, SessionId::new(7))
            .map(|target| (target.path(1), target.format))
    }

    #[test]
    fn a_target_is_a_markdown_or_jsonl_file_in_the_workspace() {
        let dir = temp_workspace("target");
        let inside = dir.join("notes/a.md");
        for (arg, path, format) in [
            ("", "oms-session-7.md", ExportFormat::Markdown),
            ("notes", "notes/oms-session-7.md", ExportFormat::Markdown),
            ("new/", "new/oms-session-7.md", ExportFormat::Markdown),
            ("./talk", "talk.md", ExportFormat::Markdown),
            ("\"my talk.MD\"", "my talk.MD", ExportFormat::Markdown),
            ("notes/v1.2.jsonl", "notes/v1.2.jsonl", ExportFormat::Jsonl),
            (
                inside.to_str().unwrap(),
                "notes/a.md",
                ExportFormat::Markdown,
            ),
        ] {
            assert_eq!(parse(arg, &dir), Ok((path.to_owned(), format)), "{arg}");
        }
        let outside = dir.with_extension("md");
        for arg in [
            "../a.md",
            "notes/../../a.md",
            "~/a.md",
            "a.txt",
            "a\0.md",
            outside.to_str().unwrap(),
        ] {
            assert!(parse(arg, &dir).is_err(), "{arg}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_export_never_replaces_a_file() {
        let dir = temp_workspace("exists");
        let default = ExportTarget::parse("", &dir, SessionId::new(7)).unwrap();
        assert_eq!(
            default.write(&dir, b"one"),
            Ok(dir.join("oms-session-7.md"))
        );
        assert_eq!(
            default.write(&dir, b"two"),
            Ok(dir.join("oms-session-7-2.md"))
        );
        let named = ExportTarget::parse("oms-session-7.md", &dir, SessionId::new(7)).unwrap();
        let problem = named.write(&dir, b"three").unwrap_err();
        assert!(problem.contains("exists already"), "{problem}");
        assert_eq!(fs::read(dir.join("oms-session-7.md")).unwrap(), b"one");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(all(feature = "mesh", feature = "provider-ollama"))]
    #[tokio::test]
    async fn an_export_leaves_out_the_code_of_messages() {
        use oms_frontend_tui::NoticeLevel;

        use crate::tui::test_worker::TestWorker;

        let mut worker = TestWorker::new("export-code");
        worker.start().await;
        worker.run("/swarm post main look at the parser").await;
        worker.prompt("go on").await;
        worker.answer("/export", NoticeLevel::Success).await;
        let workspace = worker.dir.join("workspace");
        let document = fs::read_to_string(workspace.join("oms-session-1.md")).unwrap();
        assert!(document.contains("look at the parser"), "{document}");
        assert!(
            document.contains("Messages from the swarm [[removed]]:"),
            "{document}"
        );
        assert!(!worker.state.mesh.has_code_in(&document).await);

        // Nothing can be taken out of this format.
        let problem = worker
            .answer("/export whole.jsonl", NoticeLevel::Error)
            .await;
        assert!(problem.contains("Export it as `.md`"), "{problem}");
        assert!(!workspace.join("whole.jsonl").exists());
        worker.close().await;
    }

    /// Creating a symlink on Windows needs a privilege that a test runner can lack.
    #[cfg(unix)]
    #[test]
    fn an_export_does_not_follow_links() {
        use std::os::unix::fs::symlink;

        let dir = temp_workspace("links");
        let outside = temp_workspace("links-outside");
        symlink(&outside, dir.join("escape")).unwrap();
        symlink(dir.join("notes"), dir.join("alias")).unwrap();
        symlink(outside.join("new.md"), dir.join("dangling.md")).unwrap();
        for arg in ["escape/a.md", "alias/a.md", "dangling.md"] {
            let written = ExportTarget::parse(arg, &dir, SessionId::new(7))
                .and_then(|target| target.write(&dir, b"text"));
            assert!(written.is_err(), "{arg}: {written:?}");
        }
        assert_eq!(fs::read_dir(dir.join("notes")).unwrap().count(), 0);
        assert!(!outside.join("a.md").exists() && !outside.join("new.md").exists());
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&outside).unwrap();
    }
}
