//! Modular Slot 3 tool pack assembler & least-privilege `AuthorityLayers` builder
//! for lean-by-default `oms-next`.
//!
//! # Security Invariants
//! - `#![forbid(unsafe_code)]`
//! - Every static tool crate (`oms-tool-*`) is strictly `#[cfg(feature = "...")]`-gated.
//! - `$HOME` protection (`expose_workspace_root == false`) blocks registering workspace-scoped
//!   file/shell/LSP/DAP/disasm tools against `$HOME`.
//! - Dynamic OS-confined store modules (`host.load_active_from_store`) always work even in
//!   lean builds with zero static tools compiled in.

#![forbid(unsafe_code)]

mod assembly;
mod assembly_ext;
mod authority;
#[cfg(feature = "tool-board")]
mod board_identity;
#[cfg(feature = "tool-mcp-bridge")]
mod mcp;
#[cfg(feature = "tool-board")]
mod signed_board;
#[cfg(all(feature = "tool-files", feature = "tool-ssh"))]
mod ssh_uri;
#[cfg(feature = "tool-web")]
mod web;
#[cfg(any(
    feature = "a2a",
    feature = "async-jobs",
    feature = "mesh",
    feature = "middleware-advanced",
    feature = "tool-ast",
    feature = "tool-board",
    feature = "tool-browser",
    feature = "tool-dap",
    feature = "tool-desktop",
    feature = "tool-docs",
    feature = "tool-edit",
    feature = "tool-eval",
    feature = "tool-files",
    feature = "tool-forge",
    feature = "tool-git",
    feature = "tool-interact",
    feature = "tool-lsp",
    feature = "tool-mcp-bridge",
    feature = "tool-re-disasm",
    feature = "tool-shell",
    feature = "tool-ssh",
    feature = "tool-web"
))]
mod workspace_handle;

#[cfg(feature = "tool-board")]
use std::path::{Path, PathBuf};

use serde::Serialize;

#[cfg(any(
    feature = "context-discovery",
    feature = "mesh",
    feature = "tool-board"
))]
pub(crate) use self::assembly::has_tool_pack;
#[cfg(feature = "context-discovery")]
pub(crate) use self::assembly::planned_tool_ids;
pub(crate) use self::{
    assembly::{assemble_tools, requested_tool_packs},
    authority::{build_authority_layers, readonly_fs_authority_layers},
};
#[cfg(feature = "tool-board")]
pub(crate) use self::{board_identity::BoardIdentity, signed_board::sign_board};

/// Names of the tools that the packs below can register.
pub(crate) const BUILT_IN_TOOL_IDS: [&str; 44] = [
    "a2a",
    "advise",
    "ask",
    "ast_edit",
    "ast_grep",
    "beads",
    "board",
    "browser",
    "browser_evaluate",
    "debug",
    "desktop",
    "desktop_observe",
    "disasm",
    "edit",
    "eval",
    "fetch",
    "git",
    "github",
    "gitlab",
    "glob",
    "goal",
    "grep",
    "learn",
    "list_dir",
    "lsp",
    "manage_skill",
    "mesh",
    "notes",
    "read_archive",
    "read_file",
    "read_json",
    "read_media_meta",
    "read_pdf",
    "read_sqlite",
    "shell",
    "ssh",
    "swarm",
    "todo",
    "tree",
    "vibe_assign",
    "vibe_review",
    "vibe_status",
    "wait",
    "web_search",
];

/// Metadata describing an opt-in static (and dynamically loadable) tool pack.
#[derive(Debug, Clone, Serialize)]
pub struct ToolPackInfo {
    pub short_name: &'static str,
    pub feature: &'static str,
    /// Module ID in a signed store, or `None` when the tool's repo builds no store artifact.
    pub store_module_id: Option<&'static str>,
    pub compiled: bool,
    pub description: &'static str,
}

/// Complete catalog of all 21 opt-in tool packs with compile-time presence flags.
pub fn all_tool_infos() -> Vec<ToolPackInfo> {
    vec![
        ToolPackInfo {
            short_name: "files",
            feature: "tool-files",
            store_module_id: Some("oms/tool-files"),
            compiled: cfg!(feature = "tool-files"),
            description: "Workspace file read/list mediated via ConfinedFsCapBroker",
        },
        ToolPackInfo {
            short_name: "edit",
            feature: "tool-edit",
            store_module_id: Some("oms/tool-edit"),
            compiled: cfg!(feature = "tool-edit"),
            description: "Hashline anchored code editing tool (PUT/CUT/REM/MV, 4-hex XXH32 tags)",
        },
        ToolPackInfo {
            short_name: "shell",
            feature: "tool-shell",
            store_module_id: Some("oms/tool-shell"),
            compiled: cfg!(feature = "tool-shell"),
            description: "Approval-gated workspace POSIX shell execution",
        },
        ToolPackInfo {
            short_name: "board",
            feature: "tool-board",
            store_module_id: Some("oms/tool-board"),
            compiled: cfg!(feature = "tool-board"),
            description: "Verus-verified Beads task DAG & governed multi-agent blackboard",
        },
        ToolPackInfo {
            short_name: "mcp",
            feature: "tool-mcp-bridge",
            store_module_id: None,
            compiled: cfg!(feature = "tool-mcp-bridge"),
            description: "Confined Model Context Protocol (MCP) server bridge",
        },
        ToolPackInfo {
            short_name: "lsp",
            feature: "tool-lsp",
            store_module_id: Some("oms/tool-lsp"),
            compiled: cfg!(feature = "tool-lsp"),
            description: "Language Server Protocol (LSP) workspace code intelligence",
        },
        ToolPackInfo {
            short_name: "dap",
            feature: "tool-dap",
            store_module_id: Some("oms/tool-dap"),
            compiled: cfg!(feature = "tool-dap"),
            description: "Debug Adapter Protocol (DAP) step debugging",
        },
        ToolPackInfo {
            short_name: "re-disasm",
            feature: "tool-re-disasm",
            store_module_id: Some("oms/tool-re-disasm"),
            compiled: cfg!(feature = "tool-re-disasm"),
            description: "Binary disassembly & reverse-engineering SQL analysis tool",
        },
        ToolPackInfo {
            short_name: "ssh",
            feature: "tool-ssh",
            store_module_id: Some("oms/tool-ssh"),
            compiled: cfg!(feature = "tool-ssh"),
            description: "Hardened SSH remote execution with brokered identity handles",
        },
        ToolPackInfo {
            short_name: "browser",
            feature: "tool-browser",
            store_module_id: Some("oms/tool-browser"),
            compiled: cfg!(feature = "tool-browser"),
            description: "Origin-gated headless CDP browser automation",
        },
        ToolPackInfo {
            short_name: "desktop",
            feature: "tool-desktop",
            store_module_id: Some("oms/tool-desktop"),
            compiled: cfg!(feature = "tool-desktop"),
            description: "Coordinate-safe desktop observation & gated computer use",
        },
        ToolPackInfo {
            short_name: "web",
            feature: "tool-web",
            store_module_id: Some("oms/tool-web"),
            compiled: cfg!(feature = "tool-web"),
            description: "SSRF-safe URL reader (fetch) & brokered multi-provider web_search",
        },
        ToolPackInfo {
            short_name: "git",
            feature: "tool-git",
            store_module_id: Some("oms/tool-git"),
            compiled: cfg!(feature = "tool-git"),
            description: "Workspace-confined Git/Jujutsu VCS tool, hunk staging & conventional commits",
        },
        ToolPackInfo {
            short_name: "forge",
            feature: "tool-forge",
            store_module_id: Some("oms/tool-forge"),
            compiled: cfg!(feature = "tool-forge"),
            description: "Structured brokered GitHub and GitLab forge tools (`github`, `gitlab`)",
        },
        ToolPackInfo {
            short_name: "ast",
            feature: "tool-ast",
            store_module_id: Some("oms/tool-ast"),
            compiled: cfg!(feature = "tool-ast"),
            description: "Structural AST search (`ast_grep`) and multi-file rewrite (`ast_edit`)",
        },
        ToolPackInfo {
            short_name: "docs",
            feature: "tool-docs",
            store_module_id: Some("oms/tool-docs"),
            compiled: cfg!(feature = "tool-docs"),
            description: "Bounded PDF/Office, archive, SQLite, JSON/YAML/TOML & media metadata readers",
        },
        ToolPackInfo {
            short_name: "eval",
            feature: "tool-eval",
            store_module_id: Some("oms/tool-eval"),
            compiled: cfg!(feature = "tool-eval"),
            description: "Confined stateful Python/JavaScript eval kernels & pure-Rust expr evaluator",
        },
        ToolPackInfo {
            short_name: "interact",
            feature: "tool-interact",
            store_module_id: Some("oms/tool-interact"),
            compiled: cfg!(feature = "tool-interact"),
            description: "R16-isolated `ask` forms, session `todo` checklists & `notes`",
        },
        ToolPackInfo {
            short_name: "async-jobs",
            feature: "async-jobs",
            store_module_id: Some("oms/async-jobs"),
            compiled: cfg!(feature = "async-jobs"),
            description: "Cross-turn async job manager, unified `wait` tool, widgets & scheduler",
        },
        ToolPackInfo {
            short_name: "a2a",
            feature: "a2a",
            store_module_id: None,
            compiled: cfg!(feature = "a2a"),
            description: "Agent2Agent (A2A) v1.0.1 + v0.3.0 external agent client tool",
        },
        ToolPackInfo {
            short_name: "mesh",
            feature: "mesh",
            store_module_id: None,
            compiled: cfg!(feature = "mesh"),
            description: "Swarm of subagents with chat channels, also across machines",
        },
    ]
}

/// Where the board of a data directory is.
#[cfg(feature = "tool-board")]
pub(crate) fn board_database(data_dir: &Path) -> PathBuf {
    data_dir.join("board.sqlite")
}

/// Whether a list of tools can have this name in it.
#[cfg(feature = "frontend-tui")]
pub(crate) fn is_tool_pack(name: &str) -> bool {
    normalize_tool_pack_name(name).is_some()
}

fn normalize_tool_pack_name(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "files" | "tool-files" | "oms/tool-files" => Some("files"),
        "edit" | "hashline" | "hashline-edit" | "tool-edit" | "oms/tool-edit" => Some("edit"),
        "shell" | "tool-shell" | "oms/tool-shell" => Some("shell"),
        "board" | "beads" | "tool-board" | "oms/tool-board" => Some("board"),
        "mcp" | "mcp-bridge" | "tool-mcp-bridge" | "oms/tool-mcp-bridge" => Some("mcp"),
        "lsp" | "tool-lsp" | "oms/tool-lsp" => Some("lsp"),
        "dap" | "debug" | "tool-dap" | "oms/tool-dap" => Some("dap"),
        "re-disasm" | "disasm" | "tool-re-disasm" | "oms/tool-re-disasm" => Some("re-disasm"),
        "ssh" | "tool-ssh" | "oms/tool-ssh" => Some("ssh"),
        "browser" | "tool-browser" | "oms/tool-browser" => Some("browser"),
        "desktop" | "tool-desktop" | "oms/tool-desktop" => Some("desktop"),
        "web" | "fetch" | "web-search" | "web_search" | "tool-web" | "oms/tool-web" => Some("web"),
        "git" | "commit" | "tool-git" | "oms/tool-git" => Some("git"),
        "forge" | "github" | "gitlab" | "tool-forge" | "oms/tool-forge" => Some("forge"),
        "ast" | "ast-grep" | "ast_grep" | "ast-edit" | "ast_edit" | "tool-ast" | "oms/tool-ast" => {
            Some("ast")
        }
        "docs" | "markit" | "tool-docs" | "oms/tool-docs" => Some("docs"),
        "eval" | "tool-eval" | "oms/tool-eval" => Some("eval"),
        "interact" | "ask" | "todo" | "notes" | "tool-interact" | "oms/tool-interact" => {
            Some("interact")
        }
        "async-jobs" | "jobs" | "wait" | "scheduler" | "oms/async-jobs" => Some("async-jobs"),
        "a2a" | "agent2agent" | "oms-a2a" => Some("a2a"),
        "middleware-advanced" | "advisor" | "autolearn" | "vibe" | "oms-middleware-advanced" => {
            Some("middleware-advanced")
        }
        "mesh" | "swarm" | "oms-mesh" => Some("mesh"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_tool_infos_lists_twenty_one_packs() {
        let infos = all_tool_infos();
        assert_eq!(infos.len(), 21);
        assert!(infos.iter().any(|info| info.short_name == "files"));
        assert!(infos.iter().any(|info| info.short_name == "edit"));
        assert!(infos.iter().any(|info| info.short_name == "board"));
        assert!(infos.iter().any(|info| info.short_name == "desktop"));
        assert!(infos.iter().any(|info| info.short_name == "web"));
        assert!(infos.iter().any(|info| info.short_name == "git"));
        assert!(infos.iter().any(|info| info.short_name == "forge"));
        assert!(infos.iter().any(|info| info.short_name == "ast"));
        assert!(infos.iter().any(|info| info.short_name == "docs"));
        assert!(infos.iter().any(|info| info.short_name == "eval"));
        assert!(infos.iter().any(|info| info.short_name == "interact"));
        assert!(infos.iter().any(|info| info.short_name == "async-jobs"));
        assert!(infos.iter().any(|info| info.short_name == "a2a"));
    }

    #[test]
    fn compiled_tools_have_a_known_name() {
        let compiled: &[&str] = &[
            #[cfg(feature = "a2a")]
            oms_a2a::tool::A2A_TOOL_NAME,
            #[cfg(feature = "tool-board")]
            oms_tool_board::BEADS_TOOL_ID,
            #[cfg(feature = "tool-board")]
            oms_tool_board::BOARD_TOOL_ID,
            #[cfg(feature = "tool-browser")]
            oms_tool_browser::BROWSER_TOOL_ID,
            #[cfg(feature = "tool-browser")]
            oms_tool_browser::BROWSER_EVALUATE_TOOL_ID,
            #[cfg(feature = "tool-dap")]
            oms_tool_dap::DAP_TOOL_ID,
            #[cfg(feature = "tool-desktop")]
            oms_tool_desktop::DESKTOP_OBSERVE_TOOL_ID,
            #[cfg(feature = "tool-desktop")]
            oms_tool_desktop::DESKTOP_TOOL_ID,
            #[cfg(feature = "tool-edit")]
            oms_tool_edit::EDIT_TOOL_ID,
            #[cfg(feature = "tool-files")]
            oms_tool_files::WORKSPACE_TREE_TOOL_ID,
            #[cfg(feature = "tool-lsp")]
            oms_tool_lsp::LSP_TOOL_ID,
            #[cfg(feature = "mesh")]
            oms_mesh::command::TOOL_NAMES[0],
            #[cfg(feature = "mesh")]
            oms_mesh::command::TOOL_NAMES[1],
            #[cfg(feature = "tool-re-disasm")]
            oms_tool_re_disasm::DISASM_TOOL_ID,
            #[cfg(feature = "tool-shell")]
            oms_tool_shell::SHELL_TOOL_ID,
            #[cfg(feature = "tool-web")]
            oms_tool_web::FETCH_TOOL_ID,
            #[cfg(feature = "tool-web")]
            oms_tool_web::WEB_SEARCH_TOOL_ID,
            #[cfg(feature = "tool-git")]
            oms_tool_git::GIT_TOOL_ID,
            #[cfg(feature = "tool-forge")]
            oms_tool_forge::GITHUB_TOOL_ID,
            #[cfg(feature = "tool-forge")]
            oms_tool_forge::GITLAB_TOOL_ID,
            #[cfg(feature = "tool-ast")]
            oms_tool_ast::AST_GREP_TOOL_ID,
            #[cfg(feature = "tool-ast")]
            oms_tool_ast::AST_EDIT_TOOL_ID,
            #[cfg(feature = "tool-docs")]
            oms_tool_docs::READ_ARCHIVE_TOOL_ID,
            #[cfg(feature = "tool-docs")]
            oms_tool_docs::READ_PDF_TOOL_ID,
            #[cfg(feature = "tool-docs")]
            oms_tool_docs::READ_SQLITE_TOOL_ID,
            #[cfg(feature = "tool-docs")]
            oms_tool_docs::READ_JSON_TOOL_ID,
            #[cfg(feature = "tool-docs")]
            oms_tool_docs::READ_MEDIA_META_TOOL_ID,
            #[cfg(feature = "tool-eval")]
            oms_tool_eval::EVAL_TOOL_ID,
            #[cfg(feature = "tool-interact")]
            oms_tool_interact::ASK_TOOL_ID,
            #[cfg(feature = "tool-interact")]
            oms_tool_interact::TODO_TOOL_ID,
            #[cfg(feature = "tool-interact")]
            oms_tool_interact::NOTES_TOOL_ID,
            #[cfg(feature = "async-jobs")]
            oms_async_jobs::WAIT_TOOL_ID,
            #[cfg(feature = "middleware-advanced")]
            oms_middleware_advanced::ADVISE_TOOL_ID,
            #[cfg(feature = "middleware-advanced")]
            oms_middleware_advanced::LEARN_TOOL_ID,
            #[cfg(feature = "middleware-advanced")]
            oms_middleware_advanced::MANAGE_SKILL_TOOL_ID,
            #[cfg(feature = "middleware-advanced")]
            oms_middleware_advanced::VIBE_ASSIGN_TOOL_ID,
            #[cfg(feature = "middleware-advanced")]
            oms_middleware_advanced::VIBE_STATUS_TOOL_ID,
            #[cfg(feature = "middleware-advanced")]
            oms_middleware_advanced::VIBE_REVIEW_TOOL_ID,
        ];
        for name in compiled {
            assert!(BUILT_IN_TOOL_IDS.contains(name), "{name}");
        }
    }

    #[test]
    fn tool_and_module_catalogs_agree_on_store_ids() {
        let modules = crate::modules::all_module_entries();
        for info in all_tool_infos() {
            let module = modules
                .iter()
                .find(|entry| entry.feature == info.feature)
                .unwrap();
            assert_eq!(info.store_module_id, module.store_module_id);
        }
    }

    #[test]
    fn middleware_advanced_pack_aliases_normalize_cleanly() {
        for alias in [
            "middleware-advanced",
            "advisor",
            "autolearn",
            "vibe",
            "oms-middleware-advanced",
        ] {
            assert_eq!(
                normalize_tool_pack_name(alias),
                Some("middleware-advanced"),
                "alias `{alias}` should resolve to middleware-advanced"
            );
        }
    }
}
