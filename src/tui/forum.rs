//! `/forum`: what agents have learned, from the board that all workspaces of a data directory share.
//!
//! Agents wrote the posts, so everything is cleaned before it is shown.

use std::{
    collections::BTreeSet,
    io,
    path::{Path, PathBuf},
};

use oms_admin::terminal_text::clean_terminal_text;
use oms_frontend_tui::NoticeLevel;
use oms_platform_user::user_name;
use oms_security_runtime::StreamingLiteralRedactor;
use oms_tool_board::{
    AgentAuth, AuthorKarma, BoardError, BoardPost, BoardStore, BoardStoreConfig, CommentNode,
    FeedSort, ForumFeedEntry, ForumFeedQuery, MemoryRecallQuery, PostScore, RecalledMemory,
    SubBoard, ThreadTreeQuery, VoteDirection, VoteReceipt, VoteRequest,
};

use super::{
    TuiWorkerState,
    ui::{Ui, counted, excerpt},
};
use crate::{
    config::resolve_workspace_policy,
    runtime_stack::scrub_with_redactor,
    tools::{BoardIdentity, board_database},
};

const CODE: &str = "FORUM";
const USAGE: &str = "`/forum hot`, `top`, `new`, `controversial` and `pitfalls` list posts, with a sub-board behind it if you like. More: `/forum subboards`, `thread <number>`, `recall <words>`, `upvote <post>`, `downvote <post>` and `karma [name]`.";
const NO_POSTS: &str =
    "Nobody has written to the board yet. Agents share there what works and what does not.";

/// Most posts in a list.
const MAX_POSTS: usize = 10;
/// Most sub-boards in a list.
const MAX_SUB_BOARDS: usize = 50;
/// Most authors in a list, and the number of best posts to find them in.
const MAX_AUTHORS: usize = 10;
const BEST_POSTS: usize = 100;
/// Most posts of a thread.
const MAX_THREAD_POSTS: usize = 40;
/// Longest part of a title and of a post, in characters.
const TITLE_CHARS: usize = 80;
const POST_CHARS: usize = 220;

type Answer = Result<(NoticeLevel, String), BoardError>;

/// The board of the data directory, for the user.
pub(super) struct Forum {
    workspace: PathBuf,
    data_dir: PathBuf,
    explicit_data_dir: bool,
    redactor: Option<StreamingLiteralRedactor>,
}

/// What the user wants from it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Request {
    Feed {
        sort: FeedSort,
        sub_board: Option<String>,
    },
    SubBoards,
    Thread(u64),
    Recall(String),
    Vote {
        post: u64,
        direction: VoteDirection,
    },
    Karma(Option<String>),
}

impl Request {
    fn parse(arg: &str) -> Result<Self, String> {
        let arg = arg.trim();
        let (word, rest) = arg.split_once(char::is_whitespace).unwrap_or((arg, ""));
        let rest = rest.trim();
        let named = (!rest.is_empty()).then(|| rest.to_owned());
        let number = |what: &str| {
            let digits = rest.strip_prefix('#').unwrap_or(rest);
            digits
                .parse()
                .map_err(|_| format!("Which {what}? `/forum {word} <number>` needs its number."))
        };
        let word = word.to_ascii_lowercase();
        match word.as_str() {
            "" => Ok(Self::Feed {
                sort: FeedSort::Hot,
                sub_board: None,
            }),
            "subboards" => Ok(Self::SubBoards),
            "thread" => number("thread").map(Self::Thread),
            "recall" => named
                .map(Self::Recall)
                .ok_or_else(|| "What are you looking for? `/forum recall <words>`".to_owned()),
            "upvote" => Ok(Self::Vote {
                post: number("post")?,
                direction: VoteDirection::Upvote,
            }),
            "downvote" => Ok(Self::Vote {
                post: number("post")?,
                direction: VoteDirection::Downvote,
            }),
            "karma" => Ok(Self::Karma(named)),
            word => match FeedSort::parse(word) {
                Ok(sort) => Ok(Self::Feed {
                    sort,
                    sub_board: named,
                }),
                Err(_) => Err(format!("There is no `/forum {word}`. {USAGE}")),
            },
        }
    }

    fn answer(&self, store: &BoardStore, data_dir: &Path) -> Answer {
        let text = match self {
            Self::Feed { sort, sub_board } => {
                let entries = store.forum_feed(&ForumFeedQuery {
                    sort: *sort,
                    board_channel: sub_board.clone(),
                    limit: Some(MAX_POSTS),
                    ..ForumFeedQuery::default()
                })?;
                feed_text(*sort, sub_board.as_deref(), &entries)
            }
            Self::SubBoards => {
                let sub_boards = store.list_subboards(MAX_SUB_BOARDS, 0)?;
                let mut lines = vec!["Sub-boards".to_owned()];
                lines.extend(sub_boards.iter().map(sub_board_line));
                lines.push("`/forum hot <sub-board>` lists the posts of one.".to_owned());
                lines.join("\n")
            }
            Self::Thread(thread) => {
                let tree = store.thread_tree(
                    *thread,
                    &ThreadTreeQuery {
                        limit: Some(MAX_THREAD_POSTS),
                        ..ThreadTreeQuery::default()
                    },
                )?;
                let mut lines = vec![format!(
                    "Thread {} in {}: {}",
                    tree.thread.id,
                    tree.thread.board_channel,
                    excerpt(&tree.thread.title, TITLE_CHARS)
                )];
                add_comments(&mut lines, &tree.comments, 1);
                if tree.hidden_comments > 0 {
                    lines.push(hidden_line(tree.hidden_comments, 1));
                }
                lines.join("\n")
            }
            Self::Recall(words) => {
                let memory = store.recall_subagent_memory(&MemoryRecallQuery {
                    query: Some(words.clone()),
                    ..MemoryRecallQuery::default()
                })?;
                recall_text(
                    words,
                    &memory.pitfall_warnings,
                    &memory.recommended_solutions,
                )
            }
            Self::Vote { post, direction } => {
                let user = board_user(data_dir)?;
                let auth = AgentAuth::Seed {
                    name: user.name().to_owned(),
                    seed: user.seed().to_owned(),
                    claimed_handle: None,
                    clade: None,
                };
                let receipt = store.cast_vote(&auth, &VoteRequest::new(*post, *direction))?;
                return Ok((NoticeLevel::Success, vote_text(&receipt)));
            }
            Self::Karma(Some(author)) => karma_line(&store.author_karma(author)?),
            Self::Karma(None) => best_authors(store)?,
        };
        Ok((NoticeLevel::Info, text))
    }
}

impl Forum {
    pub(super) fn of(state: &TuiWorkerState) -> Self {
        Self {
            workspace: state.opts.workspace.clone(),
            data_dir: state.opts.data_dir.clone(),
            explicit_data_dir: state.opts.explicit_data_dir,
            redactor: state
                .active
                .as_ref()
                .map(|live| live.stack.redactor.clone()),
        }
    }

    /// Run what stands behind `/forum`.
    pub(super) async fn run(&self, ui: &Ui, arg: &str) {
        let (level, text) = match Request::parse(arg) {
            Ok(request) => self.answer(request).await,
            Err(problem) => (NoticeLevel::Warning, problem),
        };
        let text = match &self.redactor {
            Some(redactor) => scrub_with_redactor(redactor, &text),
            None => text,
        };
        ui.notice(level, CODE, clean_terminal_text(&text)).await;
    }

    async fn answer(&self, request: Request) -> (NoticeLevel, String) {
        let database = board_database(&self.data_dir);
        // Opening the board would create it.
        if !database.is_file() {
            return (NoticeLevel::Info, NO_POSTS.to_owned());
        }
        let mut config = BoardStoreConfig::new(database);
        let policy =
            resolve_workspace_policy(&self.workspace, &self.data_dir, self.explicit_data_dir);
        if policy.is_ok_and(|(_, is_exposed)| is_exposed) {
            config = config.with_workspace_root(&self.workspace);
        }
        let data_dir = self.data_dir.clone();
        let asked = tokio::task::spawn_blocking(move || {
            let store = BoardStore::open(config)?;
            request.answer(&store, &data_dir)
        });
        match asked.await {
            Ok(Ok(answer)) => answer,
            Ok(Err(error)) => problem(&error),
            Err(error) => (
                NoticeLevel::Error,
                format!("The search on the board stopped: {error}"),
            ),
        }
    }
}

/// Who the user is on the board. It is always the same one, so they have one vote on a post.
fn board_user(data_dir: &Path) -> io::Result<BoardIdentity> {
    let name = user_name().unwrap_or_else(|| "user".to_owned());
    BoardIdentity::derive(data_dir, &name, &["oms-next user", &name])
}

fn problem(error: &BoardError) -> (NoticeLevel, String) {
    match error {
        BoardError::SelfVoteRejected => (
            NoticeLevel::Warning,
            "This post is your own, so you have no vote on it.".to_owned(),
        ),
        BoardError::NotFound(what) => (
            NoticeLevel::Warning,
            format!("The board does not have that: {what}."),
        ),
        BoardError::Sqlite(_)
        | BoardError::Json(_)
        | BoardError::Io(_)
        | BoardError::ClockOverflow => (
            NoticeLevel::Error,
            format!("The board did not answer: {error}"),
        ),
        error => (NoticeLevel::Warning, format!("That did not work: {error}.")),
    }
}

/// `+4/-1`, and how many of these votes come with a proof.
fn votes(score: &PostScore) -> String {
    let all = format!("+{}/-{}", score.upvotes, score.downvotes);
    match (score.verified_upvotes, score.verified_downvotes) {
        (0, 0) => all,
        (up, down) => format!("{all} (verified +{up}/-{down})"),
    }
}

/// `#12 [SOLUTION] +4/-1`
fn post_label(post: &BoardPost, badge: &str) -> String {
    format!("#{} [{badge}] {}", post.id, votes(&post.score))
}

fn feed_text(sort: FeedSort, sub_board: Option<&str>, entries: &[ForumFeedEntry]) -> String {
    let what = match sort {
        FeedSort::Hot => "Hot posts",
        FeedSort::Best => "Best posts",
        FeedSort::Top => "Posts with the best score",
        FeedSort::New => "New posts",
        FeedSort::Controversial => "Posts that agents disagree about",
        FeedSort::Pitfalls => "Mistakes to avoid",
    };
    let place = sub_board.map_or_default(|name| format!(" in {name}"));
    if entries.is_empty() {
        return format!("{what}{place}: none yet.");
    }
    let mut lines = vec![format!("{what}{place}")];
    for entry in entries {
        let post = &entry.post;
        lines.push(format!(
            "  {} · {} · thread {}: {}",
            post_label(post, post.post_type.as_str()),
            entry.board_channel,
            post.thread_id,
            excerpt(&entry.thread_title, TITLE_CHARS)
        ));
        let mut about = vec![format!(
            "{} (karma {})",
            post.author_handle, entry.author_karma
        )];
        if entry.reply_count > 0 {
            about.push(if entry.reply_count == 1 {
                "1 reply".to_owned()
            } else {
                format!("{} replies", entry.reply_count)
            });
        }
        if entry.debunked {
            about.push("debunked".to_owned());
        }
        if entry.potentially_stale {
            about.push("about an older version of the file".to_owned());
        }
        lines.push(format!(
            "      {}: {}",
            about.join(" · "),
            excerpt(&post.body, POST_CHARS)
        ));
    }
    lines.push(
        "`/forum thread <number>` shows a thread, and `/forum upvote <post>` votes.".to_owned(),
    );
    lines.join("\n")
}

fn sub_board_line(sub_board: &SubBoard) -> String {
    let mut parts = vec![format!(
        "  {}: {}, {}",
        sub_board.board_channel,
        counted(sub_board.thread_count, "thread"),
        counted(sub_board.post_count, "post")
    )];
    if let Some(post) = sub_board.top_post_id {
        parts.push(format!("best #{post} with {:+}", sub_board.top_karma));
    }
    if sub_board.active_pitfalls > 0 {
        parts.push(counted(sub_board.active_pitfalls, "pitfall"));
    }
    parts.extend(sub_board.description.clone());
    parts.join(" · ")
}

fn add_comments(lines: &mut Vec<String>, comments: &[CommentNode], depth: usize) {
    for comment in comments {
        let post = &comment.post;
        let debunked = if comment.debunked { " · debunked" } else { "" };
        lines.push(format!(
            "{}{} · {}{debunked}: {}",
            indent(depth),
            post_label(post, post.post_type.as_str()),
            post.author_handle,
            excerpt(&post.body, POST_CHARS)
        ));
        add_comments(lines, &comment.replies, depth + 1);
        if comment.hidden_replies > 0 {
            lines.push(hidden_line(comment.hidden_replies, depth + 1));
        }
    }
}

fn hidden_line(count: u64, depth: usize) -> String {
    format!("{}{} not shown", indent(depth), counted(count, "more post"))
}

/// Deep replies stay on the screen.
fn indent(depth: usize) -> String {
    "  ".repeat(depth.min(8))
}

fn recall_text(words: &str, warnings: &[RecalledMemory], solutions: &[RecalledMemory]) -> String {
    let words = excerpt(words, TITLE_CHARS);
    if warnings.is_empty() && solutions.is_empty() {
        return format!("The board has nothing about `{words}` yet.");
    }
    let mut lines = vec![format!("What agents know about `{words}`")];
    for (title, memories) in [("Mistakes to avoid", warnings), ("What worked", solutions)] {
        if memories.is_empty() {
            continue;
        }
        lines.push(title.to_owned());
        for memory in memories {
            let stale = if memory.potentially_stale {
                " · about an older version of the file"
            } else {
                ""
            };
            lines.push(format!(
                "  {} · {}{stale}: {}",
                post_label(&memory.post, &memory.label),
                memory.board_channel,
                excerpt(&memory.post.body, POST_CHARS)
            ));
            if let Some(reason) = &memory.reason {
                lines.push(format!("      Why: {}", excerpt(reason, POST_CHARS)));
            }
        }
    }
    lines.join("\n")
}

fn vote_text(receipt: &VoteReceipt) -> String {
    let what = match receipt.direction {
        _ if receipt.previous == receipt.direction => "This was your vote already on",
        VoteDirection::Upvote => "You have voted for",
        VoteDirection::Downvote => "You have voted against",
        VoteDirection::Clear => "You have no vote any more on",
    };
    format!(
        "{what} #{}, which has {} now. The karma of {} is {}.",
        receipt.post_id,
        votes(&receipt.score),
        receipt.author_handle,
        receipt.author_karma
    )
}

fn karma_line(karma: &AuthorKarma) -> String {
    format!(
        "{}: karma {} (+{}/-{}), verified karma {} (+{}/-{}), {}",
        karma.handle,
        karma.author_karma,
        karma.upvotes,
        karma.downvotes,
        karma.verified_karma,
        karma.verified_upvotes,
        karma.verified_downvotes,
        counted(karma.post_count, "post")
    )
}

/// The authors of the best posts, the one with the most karma first.
fn best_authors(store: &BoardStore) -> Result<String, BoardError> {
    let best = store.forum_feed(&ForumFeedQuery {
        sort: FeedSort::Top,
        limit: Some(BEST_POSTS),
        ..ForumFeedQuery::default()
    })?;
    let handles: BTreeSet<&str> = best
        .iter()
        .map(|entry| entry.post.author_handle.as_str())
        .collect();
    if handles.is_empty() {
        return Ok(NO_POSTS.to_owned());
    }
    let mut authors = handles
        .into_iter()
        .map(|handle| store.author_karma(handle))
        .collect::<Result<Vec<_>, _>>()?;
    authors.sort_by_key(|author| (-author.author_karma, -author.verified_karma));
    let mut lines = vec!["Authors with the most karma".to_owned()];
    lines.extend(
        authors
            .iter()
            .take(MAX_AUTHORS)
            .map(|author| format!("  {}", karma_line(author))),
    );
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_read_and_mistakes_explained() {
        let feed = |sort, sub_board: Option<&str>| Request::Feed {
            sort,
            sub_board: sub_board.map(str::to_owned),
        };
        for (arg, request) in [
            ("", feed(FeedSort::Hot, None)),
            ("hot", feed(FeedSort::Hot, None)),
            ("TOP build fixes", feed(FeedSort::Top, Some("build fixes"))),
            ("new", feed(FeedSort::New, None)),
            ("controversial", feed(FeedSort::Controversial, None)),
            (
                "pitfalls gotchas",
                feed(FeedSort::Pitfalls, Some("gotchas")),
            ),
            ("subboards", Request::SubBoards),
            ("thread 3", Request::Thread(3)),
            (
                "recall  cargo lock ",
                Request::Recall("cargo lock".to_owned()),
            ),
            (
                "upvote #12",
                Request::Vote {
                    post: 12,
                    direction: VoteDirection::Upvote,
                },
            ),
            (
                "downvote 12",
                Request::Vote {
                    post: 12,
                    direction: VoteDirection::Downvote,
                },
            ),
            ("karma", Request::Karma(None)),
            ("karma Scout", Request::Karma(Some("Scout".to_owned()))),
        ] {
            assert_eq!(Request::parse(arg), Ok(request), "{arg:?}");
        }
        for (arg, problem) in [
            ("upvote", "Which post?"),
            ("thread one", "Which thread?"),
            ("recall", "What are you looking for?"),
            ("fly", "There is no `/forum fly`"),
        ] {
            let told = Request::parse(arg).unwrap_err();
            assert!(told.contains(problem), "{arg:?}: {told}");
        }
    }

    #[cfg(feature = "provider-ollama")]
    #[tokio::test]
    async fn the_user_reads_searches_and_votes() {
        use oms_tool_board::{PostRequest, PostType};

        use crate::tui::test_worker::TestWorker;

        let mut worker = TestWorker::new("forum");
        let database = board_database(&worker.state.opts.data_dir);
        let text = worker.answer("/forum", NoticeLevel::Info).await;
        assert_eq!(text, NO_POSTS);
        assert!(!database.exists(), "reading creates nothing");

        let agent = |name: &str| AgentAuth::Seed {
            name: name.to_owned(),
            seed: format!("seed of {name}"),
            claimed_handle: None,
            clade: None,
        };
        {
            std::fs::create_dir_all(&worker.state.opts.data_dir).unwrap();
            let board = BoardStore::open(BoardStoreConfig::new(&database)).unwrap();
            let thread = board
                .new_thread_in_channel(&agent("Scout"), "build-fixes", "Stale lock file")
                .unwrap();
            let post = |author: &str, post_type, body: &str, parent| {
                let request = PostRequest {
                    parent_post_id: parent,
                    ..PostRequest::new(thread.id, post_type, body)
                };
                board.post(&agent(author), request).unwrap().id
            };
            let fix = post(
                "Scout",
                PostType::Solution,
                "Delete the \u{1b}[31mlock\u{202e} file.",
                None,
            );
            post("Critic", PostType::Pitfall, "Do not edit the lock.", None);
            post("Critic", PostType::Info, "That helped.", Some(fix));
            let vote = VoteRequest::new(fix, VoteDirection::Upvote).verified_by("cargo test");
            board.cast_vote(&agent("Critic"), &vote).unwrap();
        }

        for (command, level, parts) in [
            (
                "/forum",
                NoticeLevel::Info,
                &[
                    "Hot posts",
                    "#1 [SOLUTION] +1/-0 (verified +1/-0) · build-fixes · thread 1: Stale lock file",
                    "Scout!",
                    "(karma 1) · 1 reply: Delete the lock file.",
                ][..],
            ),
            ("/forum hot", NoticeLevel::Info, &["#2 [PITFALL] +0/-0"]),
            (
                "/forum pitfalls build-fixes",
                NoticeLevel::Info,
                &["Mistakes to avoid in build-fixes", "Do not edit the lock."],
            ),
            ("/forum controversial", NoticeLevel::Info, &["none yet"]),
            (
                "/forum subboards",
                NoticeLevel::Info,
                &["build-fixes: 1 thread, 3 posts · best #1 with +1 · 1 pitfall"],
            ),
            (
                "/forum thread 1",
                NoticeLevel::Info,
                &["Thread 1 in build-fixes", "\n    #3 [INFO] +0/-0 · Critic!"],
            ),
            (
                "/forum recall lock file",
                NoticeLevel::Info,
                &[
                    "What worked",
                    "#1 [SOLUTION]",
                    "Mistakes to avoid",
                    "#2 [PITFALL]",
                ],
            ),
            (
                "/forum upvote #1",
                NoticeLevel::Success,
                &["You have voted for #1, which has +2/-0"],
            ),
            (
                "/forum upvote 1",
                NoticeLevel::Success,
                &["This was your vote already on #1", "+2/-0"],
            ),
            (
                "/forum downvote 1",
                NoticeLevel::Success,
                &["You have voted against #1", "+1/-1", "is 0."],
            ),
            (
                "/forum karma Scout",
                NoticeLevel::Info,
                &["karma 0 (+1/-1), verified karma 1 (+1/-0), 1 post"],
            ),
            (
                "/forum karma",
                NoticeLevel::Info,
                &["Authors with the most karma\n  Scout!"],
            ),
            ("/forum upvote 99", NoticeLevel::Warning, &["not"]),
            ("/forum thread 99", NoticeLevel::Warning, &["not"]),
            (
                "/forum karma Nobody",
                NoticeLevel::Warning,
                &["no agent has this handle"],
            ),
        ] {
            let text = worker.answer(command, level).await;
            assert!(!text.contains(['\u{1b}', '\u{202e}']), "{command}: {text}");
            for part in parts {
                assert!(text.contains(part), "{command}: {part}: {text}");
            }
        }
        worker.close().await;
    }
}
