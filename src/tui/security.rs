//! `/security`: who is asked before a tool runs, and what tools can reach.

use super::TuiWorkerState;
use crate::{
    config::{ApprovalModeChoice, SHELL_SANDBOX_AVAILABLE, ShellSandboxChoice},
    doctor::{sandbox_lines, verus_line},
};

pub(super) async fn handle_security_command(state: &TuiWorkerState) {
    let cfg = &state.cfg;
    let is_unattended =
        state.opts.auto_approve || state.opts.approval_mode(cfg) == ApprovalModeChoice::Yolo;
    let auto_approve = if state.opts.auto_approve {
        "on: it answers yes to every question, also for restricted paths"
    } else {
        "off"
    };
    let shell = match cfg.shell_sandbox {
        ShellSandboxChoice::Off => "no sandbox: commands have all your rights",
        ShellSandboxChoice::Workspace if !SHELL_SANDBOX_AVAILABLE => {
            "this system has no sandbox for commands, so they are refused unless you approve one without it"
        }
        ShellSandboxChoice::Workspace => {
            "sandbox: commands write only to the workspace and have no network"
        }
    };
    let ssh = reachable("any host", "ssh_hosts", &cfg.ssh_hosts, is_unattended);
    let browser = reachable(
        "any public site",
        "browser_origins",
        &cfg.browser_origins,
        is_unattended,
    );
    let public_files = if cfg.browser_public_subresources {
        "from any public address"
    } else {
        "only from the site itself and from `browser_origins`"
    };

    let mut lines = vec![
        "Questions".to_owned(),
        format!("  Approval mode     {}", state.approval_text()),
        format!("  --auto-approve    {auto_approve}"),
        "Rules of the config, in every mode".to_owned(),
        format!(
            "  Always refused    {}",
            listed(&cfg.denied_tools, "no tool (`denied_tools`)")
        ),
        format!(
            "  Always asks for   {}",
            listed(&cfg.restricted_paths, "no path (`restricted_paths`)")
        ),
        "What tools can reach".to_owned(),
        format!("  Shell             {shell}"),
        format!("  SSH               {ssh}"),
        format!("  Browser           {browser}"),
        format!("  Files of a page   {public_files}"),
        "Sandbox of this system for modules and shell commands".to_owned(),
    ];
    let sandbox = sandbox_lines();
    match &sandbox {
        Ok([backend, enforced, missing]) => lines.extend([
            format!("  Uses              {backend}"),
            format!("  Enforces          {enforced}"),
            format!("  Not available     {missing}"),
        ]),
        Err(reason) => lines.push(format!("  Not available     {reason}")),
    }
    lines.push(format!("Proofs: {}.", verus_line()));
    lines.push(
        "`/settings` changes the approval mode and the shell sandbox. The lists are in the config file."
            .to_owned(),
    );
    state.ui.info("SECURITY", lines.join("\n")).await;

    if sandbox.is_err() {
        state
            .ui
            .warning(
                "SECURITY",
                "Without a sandbox, modules from a store do not start.",
            )
            .await;
    }
}

/// What a tool can reach whose calls name a host. The list from the config is the limit only while
/// nobody is asked.
fn reachable(everything: &str, key: &str, items: &[String], is_unattended: bool) -> String {
    match (is_unattended, items.is_empty()) {
        (true, true) => format!("nothing, because nobody is asked and `{key}` is empty"),
        (true, false) => format!("only {} (`{key}`)", items.join(", ")),
        (false, true) => format!("{everything} after you approve it (`{key}` is empty)"),
        (false, false) => format!(
            "{everything} after you approve it (`{key}` has {})",
            items.join(", ")
        ),
    }
}

fn listed(items: &[String], none: &str) -> String {
    if items.is_empty() {
        none.to_owned()
    } else {
        items.join(", ")
    }
}
