//! Turns that the main agent starts by itself, because another agent has written to it.

/// Most of them in a row. Then the user has to say something, so that agents who keep answering each
/// other do not go on for ever.
const MAX_IN_A_ROW: u32 = 10;

const AFTER_CANCEL: &str = "Another agent has written to the main agent. It reads that with your next prompt, because you have stopped it.";
const TOO_MANY: &str = "The agent has gone on by itself several times. What others write to it now waits for your next prompt.";

/// Decides whether the main agent goes on by itself.
#[derive(Debug, Default)]
pub(super) struct OwnTurns {
    in_a_row: u32,
    is_stopped: bool,
    has_told: bool,
}

/// What becomes of a message to the main agent while it has nothing to do.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum NextTurn {
    Now,
    /// With the next prompt of the user, who has to know this if there is a text.
    Later(Option<&'static str>),
}

impl OwnTurns {
    /// The user has written a prompt, so they see what happens.
    pub(super) fn user_is_here(&mut self) {
        *self = Self::default();
    }

    /// The user has cancelled a turn, and does not want another one.
    pub(super) fn stop(&mut self) {
        self.is_stopped = true;
    }

    pub(super) fn next(&mut self) -> NextTurn {
        let reason = if self.is_stopped {
            AFTER_CANCEL
        } else if self.in_a_row >= MAX_IN_A_ROW {
            TOO_MANY
        } else {
            self.in_a_row = self.in_a_row.saturating_add(1);
            return NextTurn::Now;
        };
        let has_told = std::mem::replace(&mut self.has_told, true);
        NextTurn::Later((!has_told).then_some(reason))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_agent_goes_on_until_the_user_stops_it_or_it_was_too_often() {
        let mut turns = OwnTurns::default();
        for _ in 0..MAX_IN_A_ROW {
            assert_eq!(turns.next(), NextTurn::Now);
        }
        assert_eq!(turns.next(), NextTurn::Later(Some(TOO_MANY)));
        assert_eq!(turns.next(), NextTurn::Later(None));
        turns.user_is_here();
        assert_eq!(turns.next(), NextTurn::Now);
        turns.stop();
        assert_eq!(turns.next(), NextTurn::Later(Some(AFTER_CANCEL)));
        assert_eq!(turns.next(), NextTurn::Later(None));
    }
}
