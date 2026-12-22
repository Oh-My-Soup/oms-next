//! Read-only reports on the persistent memory, the Beads issue DAG and the governed Board store
//! for the CLI, `doctor` and the TUI. They do not start a runtime.

use std::path::Path;

use oms_contracts::ExecutionContextScope;
use oms_memory_local::LocalMemorySystem;
use serde::Serialize;
use serde_json::json;

use crate::config::{MemoryBackendChoice, OmsResult};

/// Typed memory status & recall report shared across CLI, doctor, and TUI.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct MemoryInspectionReport {
    pub backend: String,
    pub compiled: bool,
    pub initialized: bool,
    pub scope_label: String,
    pub db_path: Option<String>,
    pub entry_count: u64,
    pub notes_count: u64,
    pub fts_total_count: u64,
    pub hits: Vec<serde_json::Value>,
    pub hint: Option<String>,
}

/// Typed Beads DAG summary report preserving true `stats.ready` counts.
#[cfg(feature = "frontend-tui")]
#[derive(Debug, Clone, Serialize)]
pub(crate) struct BeadsSummaryReport {
    pub compiled: bool,
    pub initialized: bool,
    pub total: usize,
    pub open: usize,
    pub in_progress: usize,
    pub blocked: usize,
    pub closed: usize,
    pub ready_count: usize,
    pub ready_preview: Vec<serde_json::Value>,
    pub hint: Option<String>,
}

/// Typed governed Board store inspection report for `/board` & diagnostics.
#[cfg(feature = "frontend-tui")]
#[derive(Debug, Clone, Serialize)]
pub(crate) struct BoardSummaryReport {
    pub compiled: bool,
    pub initialized: bool,
    pub db_path: String,
    pub halted: bool,
    pub watermark_clock: u64,
    pub active_dibs_count: usize,
    pub thread_count: usize,
    pub post_count: usize,
    pub hint: Option<String>,
}

pub(crate) fn format_scope_label(scope: &ExecutionContextScope) -> String {
    match scope {
        ExecutionContextScope::UserGlobal => "user_global".to_owned(),
        ExecutionContextScope::Profile { profile_id } => format!("profile:{profile_id}"),
        ExecutionContextScope::Project {
            project_fingerprint,
            label,
        } => match label
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            Some(lbl) => format!("project:{lbl}"),
            None => format!("project:{}", project_fingerprint.as_hex()),
        },
        ExecutionContextScope::Session {
            session_id,
            branch_id,
        } => format!(
            "session:{}:branch:{}",
            session_id.as_u64(),
            branch_id.as_u64()
        ),
    }
}

/// Inspect persistent memory status and optionally execute a bounded recall query
/// strictly scoped to `scope`.
pub(crate) fn query_memory_status_and_recall(
    data_dir: &Path,
    choice: MemoryBackendChoice,
    scope: &ExecutionContextScope,
    query: Option<&str>,
    limit: usize,
) -> OmsResult<MemoryInspectionReport> {
    let bounded_limit = limit.clamp(1, 100);
    let trimmed_query = query.map(str::trim).filter(|text| !text.is_empty());
    let scope_label = format_scope_label(scope);

    match choice {
        MemoryBackendChoice::Off => Ok(MemoryInspectionReport {
            backend: "off".to_owned(),
            compiled: true,
            initialized: false,
            scope_label,
            db_path: None,
            entry_count: 0,
            notes_count: 0,
            fts_total_count: 0,
            hits: Vec::new(),
            hint: None,
        }),
        MemoryBackendChoice::Mnemopi => {
            let db_path = data_dir.join("mnemopi.sqlite");
            let db_path_str = db_path.display().to_string();
            #[cfg(feature = "memory-mnemopi")]
            {
                if !db_path.is_file() {
                    return Ok(MemoryInspectionReport {
                        backend: "mnemopi".to_owned(),
                        compiled: true,
                        initialized: false,
                        scope_label,
                        db_path: Some(db_path_str),
                        entry_count: 0,
                        notes_count: 0,
                        fts_total_count: 0,
                        hits: Vec::new(),
                        hint: None,
                    });
                }

                let mem = oms_memory_mnemopi::MnemopiMemorySystem::open(&db_path)
                    .map_err(|error| format!("failed opening `{}`: {error}", db_path.display()))?;
                let count_error = |error: oms_memory_mnemopi::MnemopiError| {
                    format!(
                        "failed counting entries in `{}`: {error}",
                        db_path.display()
                    )
                };
                let fts_total =
                    u64::try_from(mem.fts_total_count().map_err(count_error)?).unwrap_or(u64::MAX);
                let counts = mem.scope_counts(scope).map_err(count_error)?;
                let entry_count = u64::try_from(
                    counts
                        .working_memory
                        .saturating_add(counts.episodic_memory)
                        .saturating_add(counts.facts)
                        .saturating_add(counts.triples),
                )
                .unwrap_or(u64::MAX);

                let hits: Vec<serde_json::Value> = if let Some(recall_query) = trimmed_query {
                    let opts = oms_memory_mnemopi::RecallOptions {
                        top_k: bounded_limit,
                        ..oms_memory_mnemopi::RecallOptions::default()
                    };
                    let recall_hits = mem
                        .recall(scope, recall_query, &opts)
                        .map_err(|error| format!("mnemopi recall failed: {error}"))?;
                    recall_hits
                        .into_iter()
                        .map(|hit| {
                            json!({
                                "id": hit.episode.id,
                                "scope_key": hit.episode.scope_key,
                                "score": hit.score,
                                "content": hit.episode.content,
                                "tier": hit.episode.tier,
                                "belief_status": hit.belief_status,
                            })
                        })
                        .collect()
                } else {
                    Vec::new()
                };

                Ok(MemoryInspectionReport {
                    backend: "mnemopi".to_owned(),
                    compiled: true,
                    initialized: true,
                    scope_label,
                    db_path: Some(db_path_str),
                    entry_count,
                    notes_count: 0,
                    fts_total_count: fts_total,
                    hits,
                    hint: None,
                })
            }
            #[cfg(not(feature = "memory-mnemopi"))]
            {
                Ok(MemoryInspectionReport {
                    backend: "mnemopi".to_owned(),
                    compiled: false,
                    initialized: db_path.is_file(),
                    scope_label,
                    db_path: Some(db_path_str),
                    entry_count: 0,
                    notes_count: 0,
                    fts_total_count: 0,
                    hits: Vec::new(),
                    hint: Some(crate::modules::format_enable_hint("memory-mnemopi", None)),
                })
            }
        }
        MemoryBackendChoice::Local => {
            let db_path = data_dir.join("memory.sqlite");
            let db_path_str = db_path.display().to_string();
            if !db_path.is_file() {
                return Ok(MemoryInspectionReport {
                    backend: "local".to_owned(),
                    compiled: true,
                    initialized: false,
                    scope_label,
                    db_path: Some(db_path_str),
                    entry_count: 0,
                    notes_count: 0,
                    fts_total_count: 0,
                    hits: Vec::new(),
                    hint: None,
                });
            }

            let mem = LocalMemorySystem::open(&db_path)
                .map_err(|error| format!("failed opening `{}`: {error}", db_path.display()))?;
            let notes = mem
                .list_notes(scope)
                .map_err(|error| format!("failed listing local memory notes: {error}"))?;
            let total = u64::try_from(notes.len()).unwrap_or(u64::MAX);

            let needle = trimmed_query.map(str::to_ascii_lowercase);
            let hits: Vec<serde_json::Value> = notes
                .into_iter()
                .filter(|note| match &needle {
                    Some(wanted) => {
                        note.key.to_ascii_lowercase().contains(wanted)
                            || note.content.to_ascii_lowercase().contains(wanted)
                    }
                    None => true,
                })
                .take(bounded_limit)
                .map(|note| {
                    json!({
                        "key": note.key,
                        "content": note.content,
                        "priority": note.priority,
                        "updated_at_unix_ms": note.updated_at_unix_ms,
                    })
                })
                .collect();

            Ok(MemoryInspectionReport {
                backend: "local".to_owned(),
                compiled: true,
                initialized: true,
                scope_label,
                db_path: Some(db_path_str),
                entry_count: total,
                notes_count: total,
                fts_total_count: 0,
                hits,
                hint: None,
            })
        }
    }
}

/// Inspect the native Verus-verified Beads issue DAG summary for `workspace`.
///
/// Always reports true total counts from `repo.stats()` (never confusing the 10-item
/// `ready_preview` slice with `ready_count`).
#[cfg(feature = "frontend-tui")]
#[cfg_attr(
    not(feature = "tool-board"),
    expect(
        clippy::unnecessary_wraps,
        reason = "only a compiled tool has a store that can fail to open"
    )
)]
pub(crate) fn inspect_beads_summary(workspace: &Path) -> OmsResult<BeadsSummaryReport> {
    let db_path = workspace.join(".beads").join("oms-beads.sqlite");
    #[cfg(feature = "tool-board")]
    {
        if !db_path.is_file() {
            return Ok(BeadsSummaryReport {
                compiled: true,
                initialized: false,
                total: 0,
                open: 0,
                in_progress: 0,
                blocked: 0,
                closed: 0,
                ready_count: 0,
                ready_preview: Vec::new(),
                hint: Some(format!(
                    "No Beads database found at `{}`; create an issue with the `beads` tool to initialize.",
                    db_path.display()
                )),
            });
        }

        let repo = oms_tool_board::BeadsRepository::open(workspace).map_err(|error| {
            format!(
                "failed opening Beads repository in `{}`: {error}",
                workspace.display()
            )
        })?;
        let stats = repo
            .stats()
            .map_err(|error| format!("failed computing Beads stats: {error}"))?;
        let ready = repo
            .ready(10, 0)
            .map_err(|error| format!("failed listing ready beads: {error}"))?;
        let ready_preview: Vec<serde_json::Value> = ready
            .into_iter()
            .map(serde_json::to_value)
            .collect::<Result<_, _>>()
            .map_err(|error| format!("failed formatting ready beads: {error}"))?;

        Ok(BeadsSummaryReport {
            compiled: true,
            initialized: true,
            total: stats.total,
            open: stats.open,
            in_progress: stats.in_progress,
            blocked: stats.blocked,
            closed: stats.closed,
            ready_count: stats.ready,
            ready_preview,
            hint: None,
        })
    }
    #[cfg(not(feature = "tool-board"))]
    {
        Ok(BeadsSummaryReport {
            compiled: false,
            initialized: db_path.is_file(),
            total: 0,
            open: 0,
            in_progress: 0,
            blocked: 0,
            closed: 0,
            ready_count: 0,
            ready_preview: Vec::new(),
            hint: Some(crate::modules::format_enable_hint(
                "tool-board",
                Some("oms/tool-board"),
            )),
        })
    }
}

/// Inspect the governed multi-agent Board store (`<data_dir>/board.sqlite`).
#[cfg(feature = "frontend-tui")]
#[cfg_attr(
    not(feature = "tool-board"),
    expect(
        clippy::unnecessary_wraps,
        reason = "only a compiled tool has a store that can fail to open"
    )
)]
pub(crate) fn inspect_board_summary(data_dir: &Path) -> OmsResult<BoardSummaryReport> {
    let db_path = data_dir.join("board.sqlite");
    let db_path_str = db_path.display().to_string();
    #[cfg(feature = "tool-board")]
    {
        const PAGE_SIZE: usize = 200;

        if !db_path.is_file() {
            return Ok(BoardSummaryReport {
                compiled: true,
                initialized: false,
                db_path: db_path_str,
                halted: false,
                watermark_clock: 0,
                active_dibs_count: 0,
                thread_count: 0,
                post_count: 0,
                hint: Some(format!(
                    "No governed Board database found at `{}`; invoke the `board` tool to initialize.",
                    db_path.display()
                )),
            });
        }

        let store = oms_tool_board::BoardStore::open_path(&db_path).map_err(|error| {
            format!(
                "failed opening Board store `{}`: {error}",
                db_path.display()
            )
        })?;
        let turf = store
            .turf(None)
            .map_err(|error| format!("failed reading Board governance turf state: {error}"))?;
        let watermark_clock = turf.watermark;
        let halted = turf.halts.iter().any(|halt| halt.active);
        let active_dibs_count = turf.locks.iter().filter(|lock| !lock.stale).count();

        let mut thread_count = 0usize;
        let mut post_count = 0usize;
        let mut offset = 0usize;
        loop {
            let page = store
                .threads(None, PAGE_SIZE, offset)
                .map_err(|error| format!("failed listing Board threads: {error}"))?;
            let page_len = page.len();
            thread_count = thread_count.saturating_add(page_len);
            for thread in page {
                post_count = post_count
                    .saturating_add(usize::try_from(thread.post_count).unwrap_or(usize::MAX));
            }
            if page_len < PAGE_SIZE {
                break;
            }
            offset = offset.saturating_add(page_len);
        }

        Ok(BoardSummaryReport {
            compiled: true,
            initialized: true,
            db_path: db_path_str,
            halted,
            watermark_clock,
            active_dibs_count,
            thread_count,
            post_count,
            hint: None,
        })
    }
    #[cfg(not(feature = "tool-board"))]
    {
        Ok(BoardSummaryReport {
            compiled: false,
            initialized: db_path.is_file(),
            db_path: db_path_str,
            halted: false,
            watermark_clock: 0,
            active_dibs_count: 0,
            thread_count: 0,
            post_count: 0,
            hint: Some(crate::modules::format_enable_hint(
                "tool-board",
                Some("oms/tool-board"),
            )),
        })
    }
}
