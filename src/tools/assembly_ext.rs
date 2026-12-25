//! Extension and full file-pack tool registration helpers keeping `src/tools/assembly.rs`
//! concise and modular (`CS-25`).

#![forbid(unsafe_code)]

#[cfg(feature = "context-discovery")]
use std::collections::BTreeSet;
use std::path::Path;
#[cfg(any(
    feature = "a2a",
    feature = "tool-docs",
    feature = "tool-eval",
    feature = "tool-files",
    feature = "tool-forge",
    feature = "tool-git",
    feature = "tool-interact",
    feature = "tool-ast",
    feature = "async-jobs",
    feature = "middleware-advanced"
))]
use std::sync::Arc;

use oms_contracts::AuthorizationDomain;
#[cfg(feature = "tool-files")]
use oms_contracts::{ContentDigest, SessionId};
use oms_runtime::ToolRegistry;
#[cfg(feature = "tool-files")]
use oms_sdk::SdkError;
use oms_security_runtime::{LiveEpochFence, StreamingLiteralRedactor};
#[cfg(feature = "tool-files")]
use oms_storage_sqlite::{SqliteSessionStore, session_blob_scope};

use super::assembly::Adapt;
#[cfg(any(
    feature = "a2a",
    feature = "tool-docs",
    feature = "tool-eval",
    feature = "tool-files",
    feature = "tool-forge",
    feature = "tool-git",
    feature = "tool-interact",
    feature = "tool-ast",
    feature = "async-jobs",
    feature = "middleware-advanced"
))]
use super::assembly::register;
#[cfg(all(feature = "tool-files", feature = "tool-ssh"))]
use super::ssh_uri::{SshUriFileTool, SshUriOp};
use crate::config::OmsResult;

/// Populate planned tool IDs for the opt-in extension packs (and the expanded `files` pack).
#[cfg(feature = "context-discovery")]
#[cfg_attr(
    not(any(
        feature = "a2a",
        feature = "tool-git",
        feature = "tool-forge",
        feature = "tool-ast",
        feature = "tool-docs",
        feature = "tool-eval",
        feature = "tool-interact",
        feature = "async-jobs",
        feature = "middleware-advanced"
    )),
    expect(unused_variables, reason = "no extension tool packs compiled")
)]
pub(super) fn append_planned_ext_tool_ids(pack: &str, ids: &mut BTreeSet<String>) {
    match pack {
        #[cfg(feature = "tool-git")]
        "git" => {
            ids.insert(oms_tool_git::GIT_TOOL_ID.to_owned());
        }
        #[cfg(feature = "tool-forge")]
        "forge" => {
            ids.insert(oms_tool_forge::GITHUB_TOOL_ID.to_owned());
            ids.insert(oms_tool_forge::GITLAB_TOOL_ID.to_owned());
        }
        #[cfg(feature = "tool-ast")]
        "ast" => {
            ids.insert(oms_tool_ast::AST_GREP_TOOL_ID.to_owned());
            ids.insert(oms_tool_ast::AST_EDIT_TOOL_ID.to_owned());
        }
        #[cfg(feature = "tool-docs")]
        "docs" => {
            ids.insert(oms_tool_docs::READ_ARCHIVE_TOOL_ID.to_owned());
            ids.insert(oms_tool_docs::READ_PDF_TOOL_ID.to_owned());
            ids.insert(oms_tool_docs::READ_SQLITE_TOOL_ID.to_owned());
            ids.insert(oms_tool_docs::READ_JSON_TOOL_ID.to_owned());
            ids.insert(oms_tool_docs::READ_MEDIA_META_TOOL_ID.to_owned());
        }
        #[cfg(feature = "tool-eval")]
        "eval" => {
            ids.insert(oms_tool_eval::EVAL_TOOL_ID.to_owned());
        }
        #[cfg(feature = "tool-interact")]
        "interact" => {
            ids.insert(oms_tool_interact::ASK_TOOL_ID.to_owned());
            ids.insert(oms_tool_interact::TODO_TOOL_ID.to_owned());
            ids.insert(oms_tool_interact::NOTES_TOOL_ID.to_owned());
        }
        #[cfg(feature = "async-jobs")]
        "async-jobs" => {
            ids.insert(oms_async_jobs::WAIT_TOOL_ID.to_owned());
        }
        #[cfg(feature = "a2a")]
        "a2a" => {
            ids.insert(oms_a2a::tool::A2A_TOOL_NAME.to_owned());
        }
        #[cfg(feature = "middleware-advanced")]
        "middleware-advanced" => {
            ids.insert(oms_middleware_advanced::ADVISE_TOOL_ID.to_owned());
            ids.insert(oms_middleware_advanced::LEARN_TOOL_ID.to_owned());
            ids.insert(oms_middleware_advanced::MANAGE_SKILL_TOOL_ID.to_owned());
            for id in oms_middleware_advanced::VIBE_DIRECTOR_TOOL_IDS {
                ids.insert((*id).to_owned());
            }
        }
        _ => {}
    }
}

/// Session context passed to [`register_files_pack`].
#[cfg(feature = "tool-files")]
pub(super) struct FilesPackContext<'a> {
    pub(super) session_store: &'a SqliteSessionStore,
    pub(super) session_id: SessionId,
    #[cfg(feature = "context-discovery")]
    pub(super) context_uri_resolver: Option<&'a Arc<dyn oms_tool_files::InternalUriResolver>>,
    #[cfg(feature = "tool-edit")]
    pub(super) edit_requested: bool,
    #[cfg(feature = "tool-edit")]
    pub(super) edit_store: &'a oms_tool_edit::EditStore,
    #[cfg(feature = "tool-ssh")]
    pub(super) ssh_tool: Option<&'a Arc<oms_tool_ssh::SshTool>>,
}

/// Register the read-only `oms-tool-files` suite (`read_file`, `list_dir`, `grep`, `glob`,
/// `tree`), wiring image blob recording, internal URI resolution, `EditStore` provenance, and
/// `ssh://`/TRAMP remote URI support when those companion features are compiled.
#[cfg(feature = "tool-files")]
pub(super) fn register_files_pack(
    registry: &mut ToolRegistry,
    adapt: Adapt<'_>,
    ctx: &FilesPackContext<'_>,
) -> OmsResult<()> {
    use oms_sdk::Tool;

    let img_store = ctx.session_store.clone();
    let img_scope = session_blob_scope(ctx.session_id);
    let image_recorder: oms_tool_files::ImageBlobRecorder =
        Arc::new(move |expected_ref, _media_type, bytes| {
            let digest = ContentDigest::sha256_of(bytes);
            let stored_ref = img_store.store_blob_scoped(&img_scope, &digest, bytes)?;
            if &stored_ref != expected_ref {
                return Err(SdkError::InvalidArgument(format!(
                    "stored image blob ref `{stored_ref}` did not match expected `{expected_ref}`"
                )));
            }
            Ok(())
        });

    #[cfg(feature = "tool-edit")]
    let read_observer = ctx.edit_requested.then(|| {
        let reads = ctx.edit_store.clone();
        Arc::new(
            move |path: &str, lf_text: &str, displayed: Option<&[u32]>| {
                reads.record_read(path, lf_text, displayed);
            },
        ) as oms_tool_files::ReadFileObserver
    });

    let read_builder =
        oms_tool_files::ObservableReadFileTool::new().with_image_blob_recorder(image_recorder);
    #[cfg(feature = "tool-edit")]
    let read_builder = if let Some(observer) = read_observer {
        read_builder
            .with_default_hashline(true)
            .with_observer(observer)
    } else {
        read_builder
    };
    #[cfg(feature = "context-discovery")]
    let read_builder = if let Some(resolver) = ctx.context_uri_resolver {
        read_builder.with_uri_resolver(Arc::clone(resolver))
    } else {
        read_builder
    };
    let read_tool: Arc<dyn Tool> = Arc::new(read_builder);
    let list_tool: Arc<dyn Tool> = Arc::new(oms_tool_files::ListDirTool);

    #[cfg(feature = "tool-ssh")]
    let (read_tool, list_tool): (Arc<dyn Tool>, Arc<dyn Tool>) = if let Some(ssh) = ctx.ssh_tool {
        (
            Arc::new(SshUriFileTool::new(
                read_tool,
                Arc::clone(ssh),
                SshUriOp::ReadFile,
            )),
            Arc::new(SshUriFileTool::new(
                list_tool,
                Arc::clone(ssh),
                SshUriOp::ListDir,
            )),
        )
    } else {
        (read_tool, list_tool)
    };

    register(registry, adapt, "read_file", read_tool)?;
    register(registry, adapt, "list_dir", list_tool)?;

    let grep_tool = oms_tool_files::GrepTool::new();
    #[cfg(feature = "tool-edit")]
    let grep_tool = if ctx.edit_requested {
        let reads = ctx.edit_store.clone();
        grep_tool.with_provenance_recorder(Arc::new(move |record| {
            if let Some(snapshot) = &record.snapshot {
                reads.record_read(
                    record.relative_path.as_str(),
                    &snapshot.file_text,
                    Some(&record.seen_lines),
                );
            }
        }))
    } else {
        grep_tool
    };
    register(registry, adapt, "grep", Arc::new(grep_tool))?;
    register(
        registry,
        adapt,
        "glob",
        Arc::new(oms_tool_files::GlobTool::new()),
    )?;
    register(
        registry,
        adapt,
        oms_tool_files::WORKSPACE_TREE_TOOL_ID,
        Arc::new(oms_tool_files::WorkspaceTreeTool::new()),
    )?;
    Ok(())
}

/// Session context passed to [`register_extension_pack`].
pub(super) struct ExtensionPackContext<'a> {
    pub(super) workspace: &'a Path,
    pub(super) data_dir: &'a Path,
    pub(super) auth_domain: &'a AuthorizationDomain,
    pub(super) epochs: &'a LiveEpochFence,
    pub(super) redactor: &'a StreamingLiteralRedactor,
    pub(super) skipped_notices: &'a mut Vec<String>,
}

/// Register one of the opt-in extension tool packs (`a2a`, `git`, `forge`, `ast`, `docs`, `eval`,
/// `interact`, `async-jobs`, `middleware-advanced`).
#[cfg_attr(
    not(any(
        feature = "a2a",
        feature = "tool-git",
        feature = "tool-forge",
        feature = "tool-ast",
        feature = "tool-docs",
        feature = "tool-eval",
        feature = "tool-interact",
        feature = "async-jobs",
        feature = "middleware-advanced"
    )),
    expect(
        clippy::unnecessary_wraps,
        reason = "returns registration errors when opt-in extension features are compiled"
    )
)]
pub(super) fn register_extension_pack(
    pack: &str,
    registry: &mut ToolRegistry,
    adapt: Adapt<'_>,
    ctx: ExtensionPackContext<'_>,
) -> OmsResult<()> {
    let ExtensionPackContext {
        workspace,
        data_dir,
        auth_domain,
        epochs,
        redactor,
        skipped_notices,
    } = ctx;
    let _ = (
        &registry,
        adapt,
        workspace,
        data_dir,
        auth_domain,
        epochs,
        redactor,
        &skipped_notices,
    );
    match pack {
        #[cfg(feature = "a2a")]
        "a2a" => {
            let tool = oms_a2a::tool::A2aClientTool::strict().map_err(|error| {
                format!("failed initializing a2a tool: {}", error.public_message())
            })?;
            register(
                registry,
                adapt,
                oms_a2a::tool::A2A_TOOL_NAME,
                Arc::new(tool),
            )?;
        }
        #[cfg(feature = "tool-git")]
        "git" => {
            let config = oms_tool_git::GitToolConfig::new(workspace);
            let tool = oms_tool_git::GitTool::new(config)
                .map_err(|error| format!("failed initializing git tool: {error}"))?;
            register(registry, adapt, oms_tool_git::GIT_TOOL_ID, Arc::new(tool))?;
        }
        #[cfg(feature = "tool-forge")]
        "forge" => {
            register_forge_tools(registry, adapt, epochs, redactor)?;
        }
        #[cfg(feature = "tool-ast")]
        "ast" => {
            register(
                registry,
                adapt,
                oms_tool_ast::AST_GREP_TOOL_ID,
                Arc::new(oms_tool_ast::AstGrepTool::new()),
            )?;
            register(
                registry,
                adapt,
                oms_tool_ast::AST_EDIT_TOOL_ID,
                Arc::new(oms_tool_ast::AstEditTool::new()),
            )?;
        }
        #[cfg(feature = "tool-docs")]
        "docs" => {
            register(
                registry,
                adapt,
                oms_tool_docs::READ_ARCHIVE_TOOL_ID,
                Arc::new(oms_tool_docs::ReadArchiveTool::new()),
            )?;
            register(
                registry,
                adapt,
                oms_tool_docs::READ_PDF_TOOL_ID,
                Arc::new(oms_tool_docs::ReadPdfTool::new()),
            )?;
            register(
                registry,
                adapt,
                oms_tool_docs::READ_SQLITE_TOOL_ID,
                Arc::new(oms_tool_docs::ReadSqliteTool::new()),
            )?;
            register(
                registry,
                adapt,
                oms_tool_docs::READ_JSON_TOOL_ID,
                Arc::new(oms_tool_docs::ReadJsonTool::new()),
            )?;
            register(
                registry,
                adapt,
                oms_tool_docs::READ_MEDIA_META_TOOL_ID,
                Arc::new(oms_tool_docs::ReadMediaMetaTool::new()),
            )?;
        }
        #[cfg(feature = "tool-eval")]
        "eval" => {
            let cfg = oms_tool_eval::EvalConfig::new(workspace)
                .with_authorization_domain_id(auth_domain.as_str());
            let tool = oms_tool_eval::EvalTool::new(cfg)
                .map_err(|error| format!("failed initializing eval tool: {error}"))?;
            register(registry, adapt, oms_tool_eval::EVAL_TOOL_ID, Arc::new(tool))?;
        }
        #[cfg(feature = "tool-interact")]
        "interact" => {
            register_interact_tools(registry, adapt, data_dir, skipped_notices)?;
        }
        #[cfg(feature = "async-jobs")]
        "async-jobs" => {
            let manager = oms_async_jobs::AsyncJobManager::new(
                oms_async_jobs::AsyncJobManagerConfig::default(),
            )
            .map_err(|error| format!("failed initializing async job manager: {error}"))?;
            let wait_tool =
                oms_async_jobs::WaitTool::new(manager, oms_async_jobs::WaitToolConfig::default())
                    .map_err(|error| format!("failed initializing wait tool: {error}"))?;
            register(
                registry,
                adapt,
                oms_async_jobs::WAIT_TOOL_ID,
                Arc::new(wait_tool),
            )?;
        }
        #[cfg(feature = "middleware-advanced")]
        "middleware-advanced" => {
            register_advanced_middleware_tools(registry, adapt, data_dir, skipped_notices)?;
        }
        _ => {}
    }
    Ok(())
}

#[cfg(feature = "tool-forge")]
fn register_forge_tools(
    registry: &mut ToolRegistry,
    adapt: Adapt<'_>,
    epochs: &LiveEpochFence,
    redactor: &StreamingLiteralRedactor,
) -> OmsResult<()> {
    use oms_contracts::SecretHandleId;
    use oms_security_runtime::{
        MIN_REDACTED_KEY_BYTES, ProtectedSecret, ScopedHttpCredentialBroker,
    };
    use oms_tool_forge::{
        GitHubConfig, GitHubTool, GitLabConfig, GitLabTool, SecretBinding,
        github_broker_secret_entry, gitlab_broker_secret_entry,
    };

    let broker = Arc::new(
        ScopedHttpCredentialBroker::new(epochs.clone())
            .map_err(|error| format!("failed constructing forge HTTP broker: {error}"))?
            .with_redactor(redactor.clone())
            .map_err(|error| format!("failed attaching redactor to forge HTTP broker: {error}"))?,
    );

    let github_token = non_empty_env("GITHUB_TOKEN").or_else(|| non_empty_env("GH_TOKEN"));
    let github_binding = if let Some(token) = github_token {
        if token.len() >= MIN_REDACTED_KEY_BYTES {
            redactor
                .protect(ProtectedSecret::new(
                    "forge-github-token",
                    token.as_bytes().to_vec(),
                    b"[REDACTED]".to_vec(),
                ))
                .map_err(|error| format!("failed protecting GitHub token: {error}"))?;
        }
        let handle = SecretHandleId::new("forge-github-token")
            .map_err(|error| format!("invalid GitHub secret handle: {error}"))?;
        let entry = github_broker_secret_entry(
            handle.clone(),
            token,
            vec!["https://api.github.com".to_owned()],
        )
        .map_err(|error| format!("failed building GitHub broker secret entry: {error}"))?;
        broker
            .register_secret(entry)
            .map_err(|error| format!("failed registering GitHub secret: {error}"))?;
        Some(SecretBinding::github_bearer(handle))
    } else {
        None
    };

    let gitlab_token = non_empty_env("GITLAB_TOKEN").or_else(|| non_empty_env("GL_TOKEN"));
    let gitlab_binding = if let Some(token) = gitlab_token {
        if token.len() >= MIN_REDACTED_KEY_BYTES {
            redactor
                .protect(ProtectedSecret::new(
                    "forge-gitlab-token",
                    token.as_bytes().to_vec(),
                    b"[REDACTED]".to_vec(),
                ))
                .map_err(|error| format!("failed protecting GitLab token: {error}"))?;
        }
        let handle = SecretHandleId::new("forge-gitlab-token")
            .map_err(|error| format!("invalid GitLab secret handle: {error}"))?;
        let entry = gitlab_broker_secret_entry(
            handle.clone(),
            token,
            vec!["https://gitlab.com".to_owned()],
        )
        .map_err(|error| format!("failed building GitLab broker secret entry: {error}"))?;
        broker
            .register_secret(entry)
            .map_err(|error| format!("failed registering GitLab secret: {error}"))?;
        Some(SecretBinding::gitlab_private_token(handle))
    } else {
        None
    };

    let github_tool = GitHubTool::with_scoped_broker(
        Arc::clone(&broker),
        GitHubConfig::github_cloud(github_binding),
    );
    let gitlab_tool =
        GitLabTool::with_scoped_broker(broker, GitLabConfig::gitlab_cloud(gitlab_binding));
    register(
        registry,
        adapt,
        oms_tool_forge::GITHUB_TOOL_ID,
        Arc::new(github_tool),
    )?;
    register(
        registry,
        adapt,
        oms_tool_forge::GITLAB_TOOL_ID,
        Arc::new(gitlab_tool),
    )?;
    Ok(())
}

#[cfg(feature = "tool-forge")]
fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|val| val.trim().to_owned())
        .filter(|val| !val.is_empty())
}

#[cfg(feature = "tool-interact")]
fn register_interact_tools(
    registry: &mut ToolRegistry,
    adapt: Adapt<'_>,
    data_dir: &Path,
    skipped_notices: &mut Vec<String>,
) -> OmsResult<()> {
    use oms_tool_interact::{
        ASK_TOOL_ID, AskTool, ConfinedFileNotesBackend, ConfinedFileTodoStore,
        InMemoryNotesBackend, InMemoryTodoStore, NOTES_TOOL_ID, NotesTool, SessionNotesBackend,
        TODO_TOOL_ID, TodoStore, TodoTool,
    };

    register(registry, adapt, ASK_TOOL_ID, Arc::new(AskTool::headless()))?;

    let todos_dir = data_dir.join("todos");
    let todo_store: Arc<dyn TodoStore> = if let Some(store) =
        oms_platform_user::private::create_dir_all(&todos_dir)
            .ok()
            .and_then(|()| ConfinedFileTodoStore::open(&todos_dir).ok())
    {
        Arc::new(store)
    } else {
        skipped_notices.push(
            "Interactive `todo` tool fell back to in-memory store (private `todos/` unavailable)."
                .to_owned(),
        );
        Arc::new(InMemoryTodoStore::new())
    };
    register(
        registry,
        adapt,
        TODO_TOOL_ID,
        Arc::new(TodoTool::new(todo_store)),
    )?;

    let notes_dir = data_dir.join("notes");
    let notes_backend: Arc<dyn SessionNotesBackend> = if let Some(store) =
        oms_platform_user::private::create_dir_all(&notes_dir)
            .ok()
            .and_then(|()| ConfinedFileNotesBackend::open(&notes_dir).ok())
    {
        Arc::new(store)
    } else {
        skipped_notices.push(
            "Interactive `notes` tool fell back to in-memory store (private `notes/` unavailable)."
                .to_owned(),
        );
        Arc::new(InMemoryNotesBackend::new())
    };
    register(
        registry,
        adapt,
        NOTES_TOOL_ID,
        Arc::new(NotesTool::new(notes_backend)),
    )?;
    Ok(())
}

#[cfg(feature = "middleware-advanced")]
fn register_advanced_middleware_tools(
    registry: &mut ToolRegistry,
    adapt: Adapt<'_>,
    data_dir: &Path,
    skipped_notices: &mut Vec<String>,
) -> OmsResult<()> {
    use oms_contracts::{
        ArtifactDigest, ModuleId, ModuleIdentity, ModuleTransport, PublisherId, StoreTrustRootId,
    };
    use oms_middleware_advanced::{
        ADVISE_TOOL_ID, ADVISOR_DEFAULT_BUDGET_PER_UPDATE, ADVISOR_DEFAULT_HISTORY_CAPACITY,
        AdviseTool, AdvisorEmissionGuard, AutolearnConfig, AutolearnManager, InMemoryLessonStore,
        InMemoryWorkerMesh, LEARN_TOOL_ID, LearnTool, MANAGE_SKILL_TOOL_ID, ManageSkillTool,
        VibeDirector, VibeDirectorConfig, create_vibe_tools,
    };

    let guard = AdvisorEmissionGuard::new(
        ADVISOR_DEFAULT_HISTORY_CAPACITY,
        ADVISOR_DEFAULT_BUDGET_PER_UPDATE,
    );
    register(
        registry,
        adapt,
        ADVISE_TOOL_ID,
        Arc::new(AdviseTool::new(None, guard)),
    )?;

    let skills_dir = data_dir.join("managed-skills");
    match AutolearnManager::open_dir(&skills_dir, AutolearnConfig::default()) {
        Ok(manager) => {
            let mgr = Arc::new(manager);
            let lessons = Arc::new(InMemoryLessonStore::default());
            register(
                registry,
                adapt,
                LEARN_TOOL_ID,
                Arc::new(LearnTool::new(Arc::clone(&mgr), lessons, None)),
            )?;
            register(
                registry,
                adapt,
                MANAGE_SKILL_TOOL_ID,
                Arc::new(ManageSkillTool::new(mgr, None)),
            )?;
        }
        Err(error) => skipped_notices.push(format!(
            "Skipped `learn`/`manage_skill` tools (`managed-skills` root unavailable): {error}"
        )),
    }

    let identity = ModuleIdentity {
        store_trust_root_id: StoreTrustRootId::new("local-builtin")
            .map_err(|error| format!("invalid vibe trust root: {error}"))?,
        publisher_id: PublisherId::new("oms-dev")
            .map_err(|error| format!("invalid vibe publisher: {error}"))?,
        module_id: ModuleId::new("oms/middleware-advanced")
            .map_err(|error| format!("invalid vibe module id: {error}"))?,
        version: semver::Version::new(0, 1, 0),
        target_triple: oms_store::current_target_triple(),
        transport: ModuleTransport::StaticRust,
        artifact_digest: ArtifactDigest::sha256_of(b"oms/middleware-advanced:0.1.0"),
    };
    let director = Arc::new(
        VibeDirector::new(
            identity,
            Arc::new(InMemoryWorkerMesh::default()),
            VibeDirectorConfig::default(),
        )
        .map_err(|error| format!("failed initializing vibe director: {error}"))?,
    );
    for tool in create_vibe_tools(director) {
        let name = tool.descriptor().tool_id;
        register(registry, adapt, &name, tool)?;
    }
    Ok(())
}
