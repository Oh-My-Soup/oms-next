//! Tool module overview (`oms-next tools`).

#![expect(clippy::print_stdout, reason = "command line output")]

use oms_admin::json_output::print_json;
use serde::Serialize;

use crate::{
    config::OmsResult,
    tools::{ToolPackInfo, all_tool_infos},
};

#[derive(Debug, Serialize)]
struct ToolsCmdOutput {
    tools: Vec<ToolPackInfo>,
}

pub(crate) fn format_tool_line(info: &ToolPackInfo) -> String {
    let mark = if info.compiled { "✓" } else { "○" };
    let state = match (info.compiled, info.store_module_id) {
        (true, _) => "compiled",
        (false, Some(_)) => "store-installable",
        (false, None) => "not compiled",
    };
    format!(
        "  {mark} {:<12} {:<18} store={:<18} {}",
        info.short_name,
        state,
        info.store_module_id.unwrap_or("none"),
        info.description
    )
}

/// Inspect all tool modules (compiled vs dynamically store-installable).
pub fn run_tools_cmd(json_out: bool) -> OmsResult<()> {
    let tools = all_tool_infos();
    let out = ToolsCmdOutput { tools };

    if json_out {
        return print_json(&out);
    }

    println!(
        "oms-next Tools (19 opt-in repositories; all but `mcp`, `a2a` and `mesh` also loadable from signed stores):"
    );
    println!();
    for tool in &out.tools {
        println!("{}", format_tool_line(tool));
    }
    println!("\nCompile a tool in statically:");
    println!("  oms-next module enable <tool> --apply");
    println!("Or load dynamically under Landlock + seccomp-BPF confinement:");
    println!("  oms-next store install oms/tool-<name> ...");
    Ok(())
}
