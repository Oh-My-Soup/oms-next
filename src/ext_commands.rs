//! Opt-in extension CLI command implementations (`a2a`, `worktree`, `commit`, `secrets`, `toks`,
//! `ttsr`, `import`, `export-html`, `anonymize`, `archive`, `service`, and `update`).
//!
//! Every extension command fails cleanly with `oms_next::modules::format_enable_hint` when its
//! corresponding Cargo feature is not compiled into the binary.

#![forbid(unsafe_code)]

pub mod a2a_ops;
pub mod secrets_stats;
pub mod session_ops;
pub mod workspace_ops;

pub use self::{
    a2a_ops::run_a2a_cmd,
    secrets_stats::{SecretsAction, run_secrets_cmd, run_toks_cmd},
    session_ops::{
        ArchiveAction, run_anonymize_cmd, run_archive_cmd, run_export_html_cmd, run_import_cmd,
        run_service_generate_cmd, run_update_cmd,
    },
    workspace_ops::{TtsrAction, WorktreeAction, run_commit_cmd, run_ttsr_cmd, run_worktree_cmd},
};
