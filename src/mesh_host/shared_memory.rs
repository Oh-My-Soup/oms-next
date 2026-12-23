//! What agents have learned about tasks like the one that a subagent gets, from the board of the
//! workspace.

use std::{
    collections::BTreeSet,
    path::{Component, Path, PathBuf},
};

use oms_admin::terminal_text::clean_terminal_text;
use oms_tool_board::{BoardStore, BoardStoreConfig, MemoryRecallQuery};

use crate::{config::OmsResult, tools::board_database};

/// Longest start of a task that the board is searched for.
const MAX_QUERY_BYTES: usize = 16 * 1024;
/// Longest text from the board in the instructions.
const MAX_MEMORY_BYTES: usize = 16 * 1024;
/// Most files and folders of a task that the board is searched for.
const MAX_SCOPES: usize = 32;

/// Search the board for what helps with `task`. Empty if there is no board, or nothing on it that
/// fits.
///
/// `workspace` is the folder that the board belongs to, unless its files are protected. Other
/// agents wrote the posts. The board makes one short line of each, says that they are no
/// instructions, and limits the length. All of that is cleaned and cut once more here.
pub(super) async fn recall(
    data_dir: &Path,
    workspace: Option<PathBuf>,
    task: &str,
) -> OmsResult<String> {
    let database = board_database(data_dir);
    // Opening the board would create it.
    if !database.is_file() {
        return Ok(String::new());
    }
    let task = start_of(task, MAX_QUERY_BYTES).to_owned();
    let recalled = tokio::task::spawn_blocking(move || {
        let query = MemoryRecallQuery {
            scopes: workspace
                .as_deref()
                .map_or_default(|workspace| mentioned_paths(&task, workspace)),
            query: Some(task),
            ..MemoryRecallQuery::default()
        };
        let mut config = BoardStoreConfig::new(database);
        if let Some(workspace) = workspace {
            config = config.with_workspace_root(workspace);
        }
        BoardStore::open(config)?.recall_subagent_memory(&query)
    });
    let memory = recalled
        .await
        .map_err(|error| format!("the search on the board stopped: {error}"))?
        .map_err(|error| format!("the board was not searched: {error}"))?;
    let block = clean_terminal_text(&memory.compact_prompt_block);
    Ok(start_of(block.trim(), MAX_MEMORY_BYTES).to_owned())
}

fn start_of(text: &str, max_bytes: usize) -> &str {
    text.get(..text.floor_char_boundary(max_bytes))
        .unwrap_or(text)
}

/// The files and folders of the workspace that a task names, such as `src/auth.rs`.
fn mentioned_paths(task: &str, workspace: &Path) -> Vec<String> {
    let is_part = |ch: char| ch.is_alphanumeric() || "/\\._-+@".contains(ch);
    let mut found = BTreeSet::new();
    for word in task.split(|ch| !is_part(ch)) {
        // A sentence can end behind a path.
        let word = word.trim_end_matches(['.', '/', '\\']).replace('\\', "/");
        let word = word.trim_start_matches("./");
        let path = Path::new(word);
        let is_inside = !word.is_empty()
            && path
                .components()
                .all(|part| matches!(part, Component::Normal(_)));
        if is_inside && workspace.join(path).exists() {
            found.insert(word.to_owned());
        }
        if found.len() == MAX_SCOPES {
            break;
        }
    }
    found.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn only_paths_that_exist_in_the_workspace_are_searched_for() {
        let dir = std::env::temp_dir().join(format!("oms-next-scopes-{}", std::process::id()));
        fs::create_dir_all(dir.join("src/auth")).unwrap();
        fs::write(dir.join("src/lib.rs"), "").unwrap();
        let task = "Fix ./src/lib.rs, then (`src/auth/`) and src/lib.rs again. Not ../src, /etc, \
                    src/missing.rs or e.g. this.";
        assert_eq!(mentioned_paths(task, &dir), ["src/auth", "src/lib.rs"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn without_a_board_there_is_no_memory_and_none_is_created() {
        let dir = std::env::temp_dir().join(format!("oms-next-no-board-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(recall(&dir, None, "anything").await, Ok(String::new()));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        fs::remove_dir_all(&dir).unwrap();
    }
}
