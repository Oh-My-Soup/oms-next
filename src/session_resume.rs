//! Finds the stored session that a run or the terminal UI goes on with.

use std::path::Path;

use oms_contracts::{ExecutionContextScope, SessionHeader, SessionId};
use oms_storage_sqlite::{MoveState, SqliteSessionStore};

use crate::{
    config::{OmsResult, resolve_workspace_policy},
    runtime_stack::RuntimeLaunchOptions,
};

/// The session that a run uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionRequest {
    New,
    /// The one that was used last, if possible in the same workspace. A new one if none was saved.
    Latest,
    /// This one. It must exist.
    Existing(SessionId),
    /// This one. It is created if it does not exist.
    OpenOrCreate(SessionId),
}

/// What became of a [`SessionRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionOrigin {
    New,
    /// There was no session to continue, so this is a new one.
    NothingSaved,
    Resumed {
        /// The session was last used in another workspace, and now belongs to this one.
        is_from_elsewhere: bool,
    },
}

impl SessionOrigin {
    /// What a user should know who sees nothing else of the session.
    pub fn notice(self) -> Option<&'static str> {
        match self {
            Self::New
            | Self::Resumed {
                is_from_elsewhere: false,
            } => None,
            Self::NothingSaved => Some(NOTHING_SAVED),
            Self::Resumed {
                is_from_elsewhere: true,
            } => Some(FROM_ELSEWHERE),
        }
    }
}

pub(crate) const NOTHING_SAVED: &str =
    "There is no saved session to continue, so this is a new one.";
pub(crate) const FROM_ELSEWHERE: &str = "This session is from another workspace. It now belongs to this one, and files that it mentions may not be here.";

/// How the title of a session begins that belongs to a subagent. Such a session can be opened by its
/// number, but nobody looks for it, so it is in no list of sessions to go on with.
pub(crate) const SUBAGENT_TITLE: &str = "↳ ";

pub(crate) fn is_subagent_title(title: Option<&str>) -> bool {
    title.is_some_and(|title| title.starts_with(SUBAGENT_TITLE))
}

/// Set the session in `opts` to the one that `request` asks for.
///
/// Fails if the session cannot be opened, before anything of the runtime was started.
pub fn choose_session(
    request: SessionRequest,
    opts: &mut RuntimeLaunchOptions,
) -> OmsResult<SessionOrigin> {
    let session = match request {
        SessionRequest::New => return Ok(SessionOrigin::New),
        SessionRequest::Latest => {
            let latest = match open_session_store(&opts.data_dir)? {
                Some(store) => {
                    latest_session(&store, &opts.data_dir, &workspace_scope(opts)?, None)?
                }
                None => None,
            };
            match latest {
                Some(session) => session,
                None => return Ok(SessionOrigin::NothingSaved),
            }
        }
        SessionRequest::Existing(session_id) => match open_session_store(&opts.data_dir)? {
            Some(store) => existing_session(&store, session_id)?,
            None => return Err(missing(session_id)),
        },
        SessionRequest::OpenOrCreate(session_id) => {
            opts.session_id = Some(session_id.as_u64());
            let stored = match open_session_store(&opts.data_dir)? {
                Some(store) => load_header(&store, session_id)?,
                None => None,
            };
            match stored {
                Some(session) => session,
                None => return Ok(SessionOrigin::New),
            }
        }
    };
    opts.session_id = Some(session.session_id.as_u64());
    opts.branch_id = Some(session.active_branch_id.as_u64());
    opts.require_existing_session = true;
    Ok(SessionOrigin::Resumed {
        is_from_elsewhere: is_from_elsewhere(&session, &workspace_scope(opts)?),
    })
}

/// The scope that sessions in the workspace of `opts` have.
pub(crate) fn workspace_scope(opts: &RuntimeLaunchOptions) -> OmsResult<ExecutionContextScope> {
    resolve_workspace_policy(&opts.workspace, &opts.data_dir, opts.explicit_data_dir)
        .map(|(scope, _)| scope)
}

/// Open the sessions of a data directory. `None` if none was ever saved there.
pub(crate) fn open_session_store(data_dir: &Path) -> OmsResult<Option<SqliteSessionStore>> {
    let path = data_dir.join("sessions.sqlite");
    if !path.is_file() {
        return Ok(None);
    }
    SqliteSessionStore::open(&path)
        .map(Some)
        .map_err(|error| format!("failed to open `{}`: {error}", path.display()))
}

/// The session that the user used last, besides `open`: in the workspace with the scope `here`, or
/// else in any other. `store` is the one of `data_dir`.
pub(crate) fn latest_session(
    store: &SqliteSessionStore,
    data_dir: &Path,
    here: &ExecutionContextScope,
    open: Option<SessionId>,
) -> OmsResult<Option<SessionHeader>> {
    // The first connection is busy while it goes through the sessions.
    let titles = open_session_store(data_dir)?;
    let is_of_subagent = |header: &SessionHeader| {
        titles
            .as_ref()
            .and_then(|titles| titles.get_title(header.session_id).ok())
            .is_some_and(|title| is_subagent_title(title.as_deref()))
    };
    let find = |accepts: &dyn Fn(&SessionHeader) -> bool| {
        store
            .latest_session(|header| {
                Some(header.session_id) != open && accepts(header) && !is_of_subagent(header)
            })
            .map_err(|error| format!("failed looking for the last session: {error}"))
    };
    match find(&|header| !is_from_elsewhere(header, here))? {
        Some(header) => Ok(Some(header)),
        None => find(&|_| true),
    }
}

/// Check that a session exists and can be opened.
pub(crate) fn existing_session(
    store: &SqliteSessionStore,
    session_id: SessionId,
) -> OmsResult<SessionHeader> {
    let header = load_header(store, session_id)?.ok_or_else(|| missing(session_id))?;
    let state = store
        .move_state(session_id)
        .map_err(|error| format!("failed checking session {}: {error}", session_id.as_u64()))?;
    let problem = match state {
        MoveState::Active => return Ok(header),
        MoveState::Frozen => "is frozen",
        MoveState::PreparingMove | MoveState::PreparedInbound | MoveState::AbortedInbound => {
            "is part of a move to another database that is not finished"
        }
        MoveState::MovedOut => "was moved to another database",
    };
    Err(format!(
        "session {} {problem}, so it cannot be opened here",
        session_id.as_u64()
    ))
}

fn load_header(
    store: &SqliteSessionStore,
    session_id: SessionId,
) -> OmsResult<Option<SessionHeader>> {
    store
        .load_session_summary(session_id)
        .map(|summary| summary.map(|summary| summary.header))
        .map_err(|error| format!("failed reading session {}: {error}", session_id.as_u64()))
}

fn missing(session_id: SessionId) -> String {
    format!(
        "session {} does not exist. `oms-next session list` shows the saved ones",
        session_id.as_u64()
    )
}

/// Whether a session was last used in another workspace than the one with the scope `here`.
pub(crate) fn is_from_elsewhere(session: &SessionHeader, here: &ExecutionContextScope) -> bool {
    // The label is only for people, and can have changed.
    session.context_scope.scope_key() != here.scope_key()
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use oms_contracts::{BranchId, EngineId, LeaseEpoch, StorageFence};
    use oms_platform_user::canonicalize;
    use oms_store::project_context_scope;

    use super::*;
    use crate::{mesh_options::MeshOptions, providers::Routing};

    /// Two workspaces with one data directory.
    struct Folders(PathBuf);

    impl Folders {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("oms-next-resume-{label}-{}", std::process::id()));
            for name in ["here", "elsewhere", "data"] {
                fs::create_dir_all(dir.join(name)).unwrap();
            }
            Self(dir)
        }

        /// Save a session, which has a title only if somebody used it.
        fn save(&self, id: u64, workspace: &str, title: Option<&str>) {
            let workspace = canonicalize(&self.0.join(workspace)).unwrap();
            let store = SqliteSessionStore::open(self.0.join("data/sessions.sqlite")).unwrap();
            let header = SessionHeader {
                session_id: SessionId::new(id),
                active_branch_id: BranchId::initial(),
                revision: 0,
                lease_holder: EngineId::new(1),
                lease_epoch: LeaseEpoch::initial(),
                context_scope: project_context_scope(&workspace),
                schema_version: semver::Version::new(0, 1, 0),
                created_at_unix_ms: 0,
                updated_at_unix_ms: 0,
            };
            let header = store
                .create_session(header, EngineId::new(1), LeaseEpoch::initial())
                .unwrap();
            if let Some(title) = title {
                let fence = StorageFence {
                    session_id: header.session_id,
                    branch_id: header.active_branch_id,
                    writer_id: header.lease_holder,
                    expected_lease_epoch: header.lease_epoch,
                    expected_rev: header.revision,
                };
                store.update_title(&fence, title).unwrap();
            }
        }

        /// Ask for a session in the workspace `here`. Returns its ID too.
        fn choose(&self, request: SessionRequest) -> OmsResult<(SessionOrigin, Option<u64>)> {
            let mut opts = RuntimeLaunchOptions {
                workspace: self.0.join("here"),
                data_dir: self.0.join("data"),
                explicit_data_dir: true,
                session_id: None,
                branch_id: None,
                require_existing_session: false,
                provider_override: None,
                model_override: None,
                endpoint_override: None,
                thinking_effort_override: None,
                routing: Routing::default(),
                tools_override: None,
                memory_override: None,
                observer_override: None,
                mode_override: None,
                goal_override: None,
                goal_budget: crate::runtime_stack::GoalLaunchBudget::default(),
                auto_approve: false,
                approval_mode_override: None,
                explicit_store_modules: Vec::new(),
                oms_agent_dir: None,
                context_home_dir: None,
                mesh: MeshOptions::default(),
            };
            let origin = choose_session(request, &mut opts)?;
            let is_stored = matches!(origin, SessionOrigin::Resumed { .. });
            assert_eq!(opts.require_existing_session, is_stored);
            Ok((origin, opts.session_id))
        }
    }

    impl Drop for Folders {
        fn drop(&mut self) {
            // A failed test has already reported its own problem.
            fs::remove_dir_all(&self.0).ok();
        }
    }

    const fn resumed(is_from_elsewhere: bool) -> SessionOrigin {
        SessionOrigin::Resumed { is_from_elsewhere }
    }

    #[test]
    fn the_last_used_session_is_continued_and_one_of_this_workspace_comes_first() {
        let folders = Folders::new("latest");
        let nothing = Ok((SessionOrigin::NothingSaved, None));
        assert_eq!(folders.choose(SessionRequest::Latest), nothing);
        // Every start saves a session, also if nobody writes a prompt.
        folders.save(1, "here", None);
        assert_eq!(folders.choose(SessionRequest::Latest), nothing);

        folders.save(2, "elsewhere", Some("Other"));
        let latest = folders.choose(SessionRequest::Latest);
        assert_eq!(latest, Ok((resumed(true), Some(2))));
        folders.save(3, "here", Some("First"));
        folders.save(4, "here", Some("Second"));
        folders.save(5, "elsewhere", Some("Newest"));
        // Newer still, but not of the user.
        folders.save(6, "here", Some("↳ Scout: code reader"));
        let latest = folders.choose(SessionRequest::Latest);
        assert_eq!(latest, Ok((resumed(false), Some(4))));
        assert_eq!(
            folders.choose(SessionRequest::New),
            Ok((SessionOrigin::New, None))
        );
    }

    #[test]
    fn a_session_that_is_named_must_exist_unless_it_may_be_new() {
        let folders = Folders::new("named");
        let existing = |id| SessionRequest::Existing(SessionId::new(id));
        let any = |id| SessionRequest::OpenOrCreate(SessionId::new(id));
        for _ in ["without a database", "with one"] {
            let problem = folders.choose(existing(7)).unwrap_err();
            assert!(problem.contains("session 7 does not exist"), "{problem}");
            assert_eq!(folders.choose(any(7)), Ok((SessionOrigin::New, Some(7))));
            if folders.0.join("data/sessions.sqlite").exists() {
                break;
            }
            folders.save(1, "here", None);
        }
        for request in [existing(1), any(1)] {
            assert_eq!(folders.choose(request), Ok((resumed(false), Some(1))));
        }
    }
}
