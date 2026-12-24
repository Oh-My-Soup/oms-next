//! Commands about other agents: `/swarm`, also named `/mesh`, `/irc` and `/forum`.
//!
//! None of them needs the runtime of the session, so they also work while it runs a turn.

#[cfg(feature = "tool-board")]
use super::forum::Forum;
use super::{TuiWorkerState, commands::split_command, ui::Ui};
#[cfg(feature = "mesh")]
use super::{commands::NO_RUNTIME, swarm::SwarmDesk};
#[cfg(not(all(feature = "mesh", feature = "tool-board")))]
use crate::modules::format_enable_hint;

/// All that these commands use.
pub(super) struct SideCommands {
    ui: Ui,
    /// `None` while no runtime is there.
    #[cfg(feature = "mesh")]
    desk: Option<SwarmDesk>,
    #[cfg(feature = "tool-board")]
    forum: Forum,
}

impl SideCommands {
    pub(super) fn of(state: &TuiWorkerState) -> Self {
        Self {
            ui: state.ui.clone(),
            #[cfg(feature = "mesh")]
            desk: state.active.as_ref().and_then(|live| live.desk.clone()),
            #[cfg(feature = "tool-board")]
            forum: Forum::of(state),
        }
    }

    pub(super) fn include(command: &str) -> bool {
        let (name, _) = split_command(command);
        ["/swarm", "/mesh", "/irc", "/forum"].contains(&name.as_str())
    }

    /// Run one of the commands that [`Self::include`] knows.
    pub(super) async fn run(&self, command: &str) {
        let (name, arg) = split_command(command);
        match name.as_str() {
            "/forum" => self.run_forum(arg).await,
            name => self.run_swarm(name, arg).await,
        }
    }

    #[cfg(feature = "mesh")]
    async fn run_swarm(&self, name: &str, arg: &str) {
        match &self.desk {
            Some(desk) if name == "/irc" => desk.run_chat(arg).await,
            Some(desk) => desk.run_command(arg).await,
            None => self.ui.warning("SWARM", NO_RUNTIME).await,
        }
    }

    #[cfg(not(feature = "mesh"))]
    async fn run_swarm(&self, _: &str, _: &str) {
        self.ui
            .info("SWARM", format_enable_hint("mesh", None))
            .await;
    }

    #[cfg(feature = "tool-board")]
    async fn run_forum(&self, arg: &str) {
        self.forum.run(&self.ui, arg).await;
    }

    #[cfg(not(feature = "tool-board"))]
    async fn run_forum(&self, _: &str) {
        let hint = format_enable_hint("tool-board", Some("oms/tool-board"));
        self.ui.info("FORUM", hint).await;
    }
}
