//! `oms-next` — Lean-by-default, pick-your-own-modules OMS v2 package.
//!
//! By default, ONLY the Verus-verified core engine, confinement supervisor, SQLite WAL
//! session journal, lightweight local memory, signed store manager, profile builder, and
//! 1:1 `oh-my-soup` graphical TUI are compiled in. Every provider, tool, cognitive memory
//! system (`mnemopi`), trajectory observer (`observational`), middleware pack, and extra
//! frontend (`acp`) is strictly opt-in via Cargo features (`oms-next module enable ...` /
//! `./install.sh`) or loaded dynamically as OS-confined modules from signed stores.

#![forbid(unsafe_code)]

pub mod auth;
pub mod beads_command;
pub mod completions;
pub mod config;
#[cfg(feature = "context-discovery")]
pub mod context_discovery;
pub mod daemon_client;
pub mod doctor;
pub mod ext_commands;
pub mod init_wizard;
mod inspection;
pub mod memory_command;
#[cfg(feature = "mesh")]
mod mesh_host;
pub mod mesh_options;
pub mod model_presets;
pub mod module_selection;
pub mod modules;
pub mod ops;
pub mod profiles;
pub mod provider_listing;
pub mod providers;
pub mod runtime_stack;
pub mod session_resume;
mod termination;
mod tool_config;
pub mod tool_listing;
mod tool_processes;
pub mod tools;
pub mod usage_cli;

#[cfg(feature = "frontend-tui")]
pub mod tui;

#[cfg(feature = "frontend-acp")]
pub mod acp;

#[cfg(feature = "frontend-rpc")]
pub mod rpc;
