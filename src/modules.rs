//! Zero-bloat modular catalog & compile-time feature introspection for `oms-next`.
//!
//! `oms-next` compiles lean by default (`default = ["frontend-tui"]`). Users pick only
//! the providers, tools, memory systems, observers, middleware, and frontends they want
//! via `oms-next init`, `oms-next module enable|disable|apply`, `./install.sh`, or
//! dynamic out-of-process installation from signed module stores.

#![forbid(unsafe_code)]

use std::{collections::BTreeSet, path::PathBuf};

use serde::Serialize;

use crate::config::{OmsNextConfig, OmsResult};

/// Architectural slot in RFC-0001 v5.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ModuleSlot {
    Provider,
    Tool,
    Auth,
    Context,
    Memory,
    Observer,
    Middleware,
    Frontend,
}

impl ModuleSlot {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Provider => "provider",
            Self::Tool => "tool",
            Self::Auth => "auth",
            Self::Context => "context",
            Self::Memory => "memory",
            Self::Observer => "observer",
            Self::Middleware => "middleware",
            Self::Frontend => "frontend",
        }
    }
}

/// Metadata for a single opt-in module repository in the `Oh-My-Soup` ecosystem.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModuleCatalogEntry {
    /// Cargo feature flag name in `oms-next/Cargo.toml`.
    pub feature: &'static str,
    /// User-friendly short alias (e.g. `anthropic`, `files`, `mnemopi`, `acp`).
    pub short_name: &'static str,
    /// Independent Git repository name under `Oh-My-Soup`.
    pub repo: &'static str,
    /// Architectural slot.
    pub slot: ModuleSlot,
    /// Optional dynamic confined store module ID (can be loaded out-of-process without recompiling).
    /// `None` when the module's repo builds no store artifact.
    pub store_module_id: Option<&'static str>,
    /// Concise description of what this module adds.
    pub description: &'static str,
    /// Whether this module is compiled into the currently running binary.
    pub compiled: bool,
}

/// Complete catalog of all 30 optional `Oh-My-Soup/oms-*` modules with compile-time status.
pub fn all_module_entries() -> Vec<ModuleCatalogEntry> {
    vec![
        // --- Slot 1: Providers (10 independent repos) ---
        ModuleCatalogEntry {
            feature: "provider-openai",
            short_name: "openai",
            repo: "oms-provider-openai",
            slot: ModuleSlot::Provider,
            store_module_id: None,
            description: "OpenAI Responses & Chat Completions + ~/.oms/agent catalog compat",
            compiled: cfg!(feature = "provider-openai"),
        },
        ModuleCatalogEntry {
            feature: "provider-anthropic",
            short_name: "anthropic",
            repo: "oms-provider-anthropic",
            slot: ModuleSlot::Provider,
            store_module_id: None,
            description: "Anthropic Messages API (Claude, extended thinking, prompt caching)",
            compiled: cfg!(feature = "provider-anthropic"),
        },
        ModuleCatalogEntry {
            feature: "provider-google",
            short_name: "google",
            repo: "oms-provider-google",
            slot: ModuleSlot::Provider,
            store_module_id: None,
            description: "Google Gemini API (streaming, thought signatures, function calls)",
            compiled: cfg!(feature = "provider-google"),
        },
        ModuleCatalogEntry {
            feature: "provider-bedrock",
            short_name: "bedrock",
            repo: "oms-provider-bedrock",
            slot: ModuleSlot::Provider,
            store_module_id: None,
            description: "AWS Bedrock Converse Stream (pure-Rust SigV4 + binary EventStream)",
            compiled: cfg!(feature = "provider-bedrock"),
        },
        ModuleCatalogEntry {
            feature: "provider-ollama",
            short_name: "ollama",
            repo: "oms-provider-ollama",
            slot: ModuleSlot::Provider,
            store_module_id: None,
            description: "Ollama native local /api/chat NDJSON streaming",
            compiled: cfg!(feature = "provider-ollama"),
        },
        ModuleCatalogEntry {
            feature: "provider-azure",
            short_name: "azure",
            repo: "oms-provider-azure",
            slot: ModuleSlot::Provider,
            store_module_id: None,
            description: "Azure OpenAI Responses (deployment map, Entra ID & API key)",
            compiled: cfg!(feature = "provider-azure"),
        },
        ModuleCatalogEntry {
            feature: "provider-vertex",
            short_name: "vertex",
            repo: "oms-provider-vertex",
            slot: ModuleSlot::Provider,
            store_module_id: None,
            description: "Google Cloud Vertex AI Gemini (regional & global endpoints)",
            compiled: cfg!(feature = "provider-vertex"),
        },
        ModuleCatalogEntry {
            feature: "provider-openrouter",
            short_name: "openrouter",
            repo: "oms-provider-openrouter",
            slot: ModuleSlot::Provider,
            store_module_id: None,
            description: "OpenRouter unified gateway (routing prefs, keepalives, generation cost)",
            compiled: cfg!(feature = "provider-openrouter"),
        },
        ModuleCatalogEntry {
            feature: "provider-xai",
            short_name: "xai",
            repo: "oms-provider-xai",
            slot: ModuleSlot::Provider,
            store_module_id: None,
            description: "xAI Grok API (regional endpoints, conversation affinity)",
            compiled: cfg!(feature = "provider-xai"),
        },
        ModuleCatalogEntry {
            feature: "provider-copilot",
            short_name: "copilot",
            repo: "oms-provider-copilot",
            slot: ModuleSlot::Provider,
            store_module_id: None,
            description: "GitHub Copilot provider (Device-Code OAuth & brokered session exchange)",
            compiled: cfg!(feature = "provider-copilot"),
        },
        // --- Slot 3: Tools (13 independent repos; all but `mcp` and `mesh` also dynamically loadable from stores) ---
        ModuleCatalogEntry {
            feature: "tool-files",
            short_name: "files",
            repo: "oms-tool-files",
            slot: ModuleSlot::Tool,
            store_module_id: Some("oms/tool-files"),
            description: "Workspace file read/list mediated via ConfinedFsCapBroker",
            compiled: cfg!(feature = "tool-files"),
        },
        ModuleCatalogEntry {
            feature: "tool-edit",
            short_name: "edit",
            repo: "oms-tool-edit",
            slot: ModuleSlot::Tool,
            store_module_id: Some("oms/tool-edit"),
            description: "Hashline anchored code editing tool (PUT/CUT/REM/MV, 4-hex XXH32 tags, atomic writes)",
            compiled: cfg!(feature = "tool-edit"),
        },
        ModuleCatalogEntry {
            feature: "tool-shell",
            short_name: "shell",
            repo: "oms-tool-shell",
            slot: ModuleSlot::Tool,
            store_module_id: Some("oms/tool-shell"),
            description: "Approval-gated workspace shell & process execution",
            compiled: cfg!(feature = "tool-shell"),
        },
        ModuleCatalogEntry {
            feature: "tool-board",
            short_name: "board",
            repo: "oms-tool-board",
            slot: ModuleSlot::Tool,
            store_module_id: Some("oms/tool-board"),
            description: "Verus-verified Beads task DAG & governed multi-agent blackboard",
            compiled: cfg!(feature = "tool-board"),
        },
        ModuleCatalogEntry {
            feature: "tool-mcp-bridge",
            short_name: "mcp",
            repo: "oms-tool-mcp-bridge",
            slot: ModuleSlot::Tool,
            store_module_id: None,
            description: "Confined Model Context Protocol (MCP) server bridge",
            compiled: cfg!(feature = "tool-mcp-bridge"),
        },
        ModuleCatalogEntry {
            feature: "tool-lsp",
            short_name: "lsp",
            repo: "oms-tool-lsp",
            slot: ModuleSlot::Tool,
            store_module_id: Some("oms/tool-lsp"),
            description: "Language Server Protocol (LSP) workspace code intelligence",
            compiled: cfg!(feature = "tool-lsp"),
        },
        ModuleCatalogEntry {
            feature: "tool-dap",
            short_name: "dap",
            repo: "oms-tool-dap",
            slot: ModuleSlot::Tool,
            store_module_id: Some("oms/tool-dap"),
            description: "Debug Adapter Protocol (DAP) step debugging",
            compiled: cfg!(feature = "tool-dap"),
        },
        ModuleCatalogEntry {
            feature: "tool-re-disasm",
            short_name: "re-disasm",
            repo: "oms-tool-re-disasm",
            slot: ModuleSlot::Tool,
            store_module_id: Some("oms/tool-re-disasm"),
            description: "Binary disassembly & reverse-engineering SQL analysis tool",
            compiled: cfg!(feature = "tool-re-disasm"),
        },
        ModuleCatalogEntry {
            feature: "tool-ssh",
            short_name: "ssh",
            repo: "oms-tool-ssh",
            slot: ModuleSlot::Tool,
            store_module_id: Some("oms/tool-ssh"),
            description: "Confined SSH remote execution with brokered identity handles",
            compiled: cfg!(feature = "tool-ssh"),
        },
        ModuleCatalogEntry {
            feature: "tool-browser",
            short_name: "browser",
            repo: "oms-tool-browser",
            slot: ModuleSlot::Tool,
            store_module_id: Some("oms/tool-browser"),
            description: "Origin-gated headless CDP browser automation",
            compiled: cfg!(feature = "tool-browser"),
        },
        ModuleCatalogEntry {
            feature: "tool-desktop",
            short_name: "desktop",
            repo: "oms-tool-desktop",
            slot: ModuleSlot::Tool,
            store_module_id: Some("oms/tool-desktop"),
            description: "Coordinate-safe desktop observation & gated computer use",
            compiled: cfg!(feature = "tool-desktop"),
        },
        ModuleCatalogEntry {
            feature: "tool-web",
            short_name: "web",
            repo: "oms-tool-web",
            slot: ModuleSlot::Tool,
            store_module_id: Some("oms/tool-web"),
            description: "SSRF-safe URL reader (fetch) & brokered multi-provider web_search",
            compiled: cfg!(feature = "tool-web"),
        },
        ModuleCatalogEntry {
            feature: "mesh",
            short_name: "mesh",
            repo: "oms-mesh",
            slot: ModuleSlot::Tool,
            store_module_id: None,
            description: "Swarm of subagents with chat channels, also across machines (zero-trust agent mesh)",
            compiled: cfg!(feature = "mesh"),
        },
        // --- Encrypted Auth & Context Discovery ---
        ModuleCatalogEntry {
            feature: "auth",
            short_name: "auth",
            repo: "oms-auth",
            slot: ModuleSlot::Auth,
            store_module_id: None,
            description: "Encrypted agent.db credential store, OAuth engine & multi-account pool",
            compiled: cfg!(feature = "auth"),
        },
        ModuleCatalogEntry {
            feature: "context-discovery",
            short_name: "context",
            repo: "oms-context-discovery",
            slot: ModuleSlot::Context,
            store_module_id: None,
            description: "VCS-bounded AGENTS.md context, skills, rules & modular system prompt builder",
            compiled: cfg!(feature = "context-discovery"),
        },
        // --- Slot 2: Memory & Observer ---
        ModuleCatalogEntry {
            feature: "memory-mnemopi",
            short_name: "mnemopi",
            repo: "oms-memory-mnemopi",
            slot: ModuleSlot::Memory,
            store_module_id: None,
            description: "Verus-backed Mnemopi cognitive memory (SQLite FTS5, 5-voice RRF, belief ledger)",
            compiled: cfg!(feature = "memory-mnemopi"),
        },
        ModuleCatalogEntry {
            feature: "observer-observational",
            short_name: "observational",
            repo: "oms-observer-observational",
            slot: ModuleSlot::Observer,
            store_module_id: None,
            description: "Non-blocking redacted trajectory observer & WebSocket ingest",
            compiled: cfg!(feature = "observer-observational"),
        },
        // --- Slot 4: Middleware ---
        ModuleCatalogEntry {
            feature: "middleware-core",
            short_name: "middleware",
            repo: "oms-middleware-core",
            slot: ModuleSlot::Middleware,
            store_module_id: None,
            description: "Tool gating in plan and explore modes",
            compiled: cfg!(feature = "middleware-core"),
        },
        // --- Slot 6: Frontends ---
        ModuleCatalogEntry {
            feature: "frontend-tui",
            short_name: "tui",
            repo: "oms-frontend-tui",
            slot: ModuleSlot::Frontend,
            store_module_id: None,
            description: "1:1 oh-my-soup Ratatui graphical terminal UI & R16 approval dock",
            compiled: cfg!(feature = "frontend-tui"),
        },
        ModuleCatalogEntry {
            feature: "frontend-acp",
            short_name: "acp",
            repo: "oms-frontend-acp",
            slot: ModuleSlot::Frontend,
            store_module_id: None,
            description: "Agent Client Protocol (ACP) JSON-RPC 2.0 IDE server",
            compiled: cfg!(feature = "frontend-acp"),
        },
    ]
}

/// List of Cargo feature names compiled into this binary.
pub fn compiled_module_features() -> Vec<&'static str> {
    all_module_entries()
        .into_iter()
        .filter(|entry| entry.compiled)
        .map(|entry| entry.feature)
        .collect()
}

/// Resolve a user-provided name (short alias, feature flag, or repo name) to canonical feature name(s).
/// Also accepts aliases `beads` -> `tool-board`, `mcp-bridge` -> `tool-mcp-bridge`, `swarm` -> `mesh`,
/// `all-providers`, `all-tools`, and `full`.
pub fn resolve_module_features(input: &str) -> OmsResult<Vec<&'static str>> {
    let norm = input.trim().to_ascii_lowercase();
    match norm.as_str() {
        "all-providers" => Ok(all_module_entries()
            .into_iter()
            .filter(|entry| entry.slot == ModuleSlot::Provider)
            .map(|entry| entry.feature)
            .collect()),
        "all-tools" => Ok(all_module_entries()
            .into_iter()
            .filter(|entry| entry.slot == ModuleSlot::Tool)
            .map(|entry| entry.feature)
            .collect()),
        "full" | "all" => Ok(all_module_entries()
            .into_iter()
            .map(|entry| entry.feature)
            .collect()),
        "beads" => Ok(vec!["tool-board"]),
        "swarm" => Ok(vec!["mesh"]),
        "hashline" | "hashline-edit" => Ok(vec!["tool-edit"]),
        "mcp-bridge" | "oms/tool-mcp-bridge" => Ok(vec!["tool-mcp-bridge"]),
        "gemini" => Ok(vec!["provider-google"]),
        "grok" => Ok(vec!["provider-xai"]),
        "claude" => Ok(vec!["provider-anthropic"]),
        "github-copilot" => Ok(vec!["provider-copilot"]),
        "fetch" | "web-search" | "web_search" => Ok(vec!["tool-web"]),
        "credentials" => Ok(vec!["auth"]),
        "prompts" => Ok(vec!["context-discovery"]),
        _ => {
            for entry in all_module_entries() {
                if norm == entry.feature
                    || norm == entry.short_name
                    || norm == entry.repo
                    || entry.store_module_id == Some(norm.as_str())
                {
                    return Ok(vec![entry.feature]);
                }
            }
            Err(format!(
                "unknown module `{input}`. Run `oms-next module list` to see all available modules."
            ))
        }
    }
}

/// Deduplicated, sorted canonical feature list for a `cargo install --no-default-features --features ...` call.
pub fn normalize_feature_list(features: &[String]) -> Vec<String> {
    let valid: BTreeSet<&'static str> = all_module_entries()
        .into_iter()
        .map(|entry| entry.feature)
        .collect();
    let mut set = BTreeSet::new();
    for raw in features {
        if let Ok(resolved) = resolve_module_features(raw) {
            for feature in resolved {
                if valid.contains(feature) {
                    set.insert(feature.to_owned());
                }
            }
        }
    }
    set.into_iter().collect()
}

/// Locate the `oms-next` Cargo package source directory for `oms-next module apply`.
pub(crate) fn detect_source_dir(cfg: &OmsNextConfig) -> Option<PathBuf> {
    if let Some(dir) = &cfg.source_dir {
        let path = PathBuf::from(dir);
        if path.join("Cargo.toml").is_file() {
            return Some(path);
        }
    }
    let compile_time = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    if compile_time.join("Cargo.toml").is_file() {
        return Some(compile_time);
    }
    None
}

/// Helpful user-facing message when an opt-in module wasn't compiled into the current lean binary.
pub fn format_enable_hint(feature: &str, store_module_id: Option<&str>) -> String {
    let mut msg = format!(
        "Module `{feature}` is not enabled in this lean `oms-next` build.\n  Enable & rebuild with only your chosen modules:\n    oms-next module enable {feature} && oms-next module apply"
    );
    if let Some(store_id) = store_module_id {
        msg.extend([
            "\n  Or load `",
            store_id,
            "` dynamically from a signed store without recompiling:\n    oms-next store install ",
            store_id,
            " ...",
        ]);
    }
    msg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_is_not_offered_from_a_store_but_its_old_id_still_resolves() {
        let mcp = all_module_entries()
            .into_iter()
            .find(|entry| entry.feature == "tool-mcp-bridge")
            .unwrap();
        assert_eq!(mcp.store_module_id, None);
        assert!(!format_enable_hint(mcp.feature, mcp.store_module_id).contains("store install"));
        assert_eq!(
            resolve_module_features("oms/tool-mcp-bridge").unwrap(),
            vec!["tool-mcp-bridge"]
        );
    }
}
