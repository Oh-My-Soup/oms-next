//! Memory status and recall (`oms-next memory ...`).

#![expect(clippy::print_stdout, reason = "command line output")]

use std::path::Path;

use oms_admin::json_output::print_json;
use oms_contracts::ExecutionContextScope;
use serde_json::Value;

use crate::{
    config::{MemoryBackendChoice, OmsResult},
    inspection::{MemoryInspectionReport, query_memory_status_and_recall},
};

fn json_str_field<'a>(val: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(text) = val.get(*key).and_then(Value::as_str) {
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    None
}

/// Inspect active memory backend status or run a recall query.
pub fn run_memory_cmd(
    data_dir: &Path,
    choice: MemoryBackendChoice,
    scope: &ExecutionContextScope,
    query: Option<&str>,
    limit: usize,
    json_out: bool,
) -> OmsResult<()> {
    let report: MemoryInspectionReport =
        query_memory_status_and_recall(data_dir, choice, scope, query, limit)?;

    if json_out {
        return print_json(&report);
    }

    let report_val = serde_json::to_value(&report)
        .map_err(|error| format!("failed formatting memory inspection report: {error}"))?;

    println!("oms-next Memory ({}):", report.backend);
    println!("  compiled    : {}", report.compiled);
    println!("  initialized : {}", report.initialized);
    println!("  scope       : {}", report.scope_label);
    if let Some(db_path) = json_str_field(&report_val, &["db_path"]) {
        println!("  db_path     : {db_path}");
    }
    if let Some(entry_count) = report_val.get("entry_count").and_then(Value::as_u64) {
        println!("  entry_count : {entry_count}");
    }
    if let Some(notes_count) = report_val.get("notes_count").and_then(Value::as_u64) {
        println!("  notes_count : {notes_count}");
    }
    if let Some(fts_total) = report_val.get("fts_total_count").and_then(Value::as_u64) {
        println!("  fts_total   : {fts_total}");
    }
    if let Some(hint) = json_str_field(&report_val, &["hint"]) {
        println!("\n{hint}");
    }

    if let Some(needle) = query.map(str::trim).filter(|value| !value.is_empty()) {
        println!("  query       : {needle}");
        let hits = report_val
            .get("hits")
            .or_else(|| report_val.get("results"))
            .and_then(Value::as_array);
        match hits {
            Some(arr) if !arr.is_empty() => {
                println!("  matches     : {}", arr.len());
                for (idx, item) in arr.iter().enumerate() {
                    let key = json_str_field(item, &["key", "id", "title", "label"]).unwrap_or("");
                    let body = json_str_field(item, &["content", "value", "text", "snippet"])
                        .unwrap_or("");
                    let score_suffix = item
                        .get("score")
                        .and_then(Value::as_f64)
                        .map_or_default(|score| format!(" (score={score:.3})"));
                    if !key.is_empty() && !body.is_empty() {
                        println!("    {}. [{}]{} {}", idx + 1, key, score_suffix, body);
                    } else if !body.is_empty() {
                        println!("    {}.{} {}", idx + 1, score_suffix, body);
                    } else {
                        println!("    {}. {}", idx + 1, item);
                    }
                }
            }
            _ => println!("  matches     : 0"),
        }
    }
    Ok(())
}
