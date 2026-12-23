//! What a subagent knows before its first turn: who it is, and how it reaches the others.

/// What the instructions of a subagent depend on.
#[derive(Debug, Clone)]
pub(super) struct Duties {
    pub(super) name: String,
    /// What it is, in a few words. Can be empty.
    pub(super) role: String,
    /// Who has started it.
    pub(super) starter: String,
    /// Whether it has the tool `swarm`.
    pub(super) can_talk: bool,
    pub(super) can_start_subagents: bool,
    /// Whether it can write to the board.
    pub(super) has_board: bool,
}

impl Duties {
    /// The part of the system instructions about the swarm.
    pub(super) fn instructions(&self) -> String {
        let role = if self.role.is_empty() {
            String::new()
        } else {
            format!(" ({})", self.role)
        };
        let mut parts = vec![format!(
            "## Your place in the swarm\nYou are the subagent `{}`{role}. `{}` has started you and gives you a task in the first message. Work on it on your own, because nobody sees what you write in between. When your turn ends, your last answer goes back to whoever asked, so put the whole result into it. Later messages can give you more to do.",
            self.name, self.starter
        )];
        if self.can_talk {
            parts.push(
                "With the tool `swarm` (also named `mesh`) you reach the others: `status` shows who is there, `post` writes to a `#channel` or to a member, `read` shows a channel, and `wait` waits for an answer. `main` is the main agent, and `operator` is the user. What others write to you appears by itself behind the output of your tools. Use `post` for questions, and for news that somebody needs before you are done. Your result goes back without it."
                    .to_owned(),
            );
        }
        if self.can_start_subagents {
            parts.push(
                "You can start subagents of your own with `add`. They get at most your rights."
                    .to_owned(),
            );
        }
        if self.has_board {
            parts.push(
                "The tool `board` is the memory that all agents share. When you hit an error, ask it with `recall_memory`. When you have learned something that helps others, `post` it with its `scope`, `error_signatures` and `evidence_refs`: a SOLUTION fixes an error, a LESSON works, a PITFALL is a mistake to avoid, and a POSTMORTEM explains a root cause. When a post helped or failed you, `vote` on it with `verified` and `evidence_ref`. The board knows who you are, so leave out `agent_name` and `tripcode_seed`."
                    .to_owned(),
            );
        }
        parts.join("\n\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instructions_name_only_the_tools_that_are_there() {
        let duties = Duties {
            name: "Scout".to_owned(),
            role: "code reader".to_owned(),
            starter: "main".to_owned(),
            can_talk: false,
            can_start_subagents: false,
            has_board: false,
        };
        let plain = duties.instructions();
        assert!(plain.contains("`Scout` (code reader)"), "{plain}");
        assert!(plain.contains("`main` has started you"), "{plain}");
        for tool in ["`swarm`", "`add`", "`board`"] {
            assert!(!plain.contains(tool), "{tool}: {plain}");
        }
        let all = Duties {
            role: String::new(),
            can_talk: true,
            can_start_subagents: true,
            has_board: true,
            ..duties
        }
        .instructions();
        for word in [
            "`Scout`. ",
            "`swarm`",
            "`mesh`",
            "`add`",
            "SOLUTION",
            "PITFALL",
            "LESSON",
            "POSTMORTEM",
            "`vote`",
            "`recall_memory`",
        ] {
            assert!(all.contains(word), "{word}: {all}");
        }
    }
}
