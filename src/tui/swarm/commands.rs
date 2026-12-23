//! `/swarm` and `/mesh`, which are the same command.

use oms_frontend_tui::NoticeLevel;
use oms_mesh::{address::MemberId, channels::WaitRequest, command::MeshCommand, error::MeshError};

use super::SwarmDesk;

impl SwarmDesk {
    /// Run what stands behind the name of the command.
    pub(in crate::tui) async fn run_command(&self, arg: &str) {
        match MeshCommand::parse(arg) {
            Ok(command) => self.execute(command).await,
            Err(error) => self.report(&error).await,
        }
    }

    async fn execute(&self, command: MeshCommand) {
        match command {
            MeshCommand::Wait {
                from,
                channel,
                timeout,
            } => {
                let from = match from.map(|member| self.bus().resolve(&member)).transpose() {
                    Ok(from) => from,
                    Err(error) => return self.report(&error).await,
                };
                let desk = self.clone();
                // The user goes on in the meantime. There is only one such task: the next wait ends
                // this one, and so does the end of the session.
                tokio::spawn(async move {
                    desk.wait(WaitRequest {
                        from,
                        channel,
                        timeout,
                        independent: false,
                    })
                    .await;
                });
            }
            command => {
                match &command {
                    MeshCommand::JoinChannel(channel) => self.swarm.show(channel),
                    MeshCommand::LeaveChannel(channel) => self.swarm.hide(channel),
                    _ => {}
                }
                let desk = self.clone();
                let waits_for_others = !stays_here(&command);
                let work = Box::pin(async move { desk.carry_out(command).await });
                self.run(waits_for_others, work).await;
            }
        }
    }

    async fn carry_out(&self, command: MeshCommand) {
        let level = if only_asks(&command) {
            NoticeLevel::Info
        } else {
            NoticeLevel::Success
        };
        let done = self
            .swarm
            .node()
            .execute(&MemberId::operator(), command)
            .await;
        match done {
            Ok(output) => self.say(level, output.text.trim_end()).await,
            Err(error) => self.report(&error).await,
        }
    }

    /// Tell the user when the message arrives. The news show all of it.
    async fn wait(&self, request: WaitRequest) {
        let operator = MemberId::operator();
        match self.bus().wait(&operator, request).await {
            Ok(Some(message)) => {
                let text = format!("The wait is over. {}", self.quote(&message));
                self.say(NoticeLevel::Success, &text).await;
            }
            Ok(None) => {
                let text = "No message has arrived in this time.";
                self.say(NoticeLevel::Info, text).await;
            }
            // Another wait of the user has taken the place of this one, or the session is closed.
            Err(MeshError::NotRunning(member)) if member == operator.as_str() => {}
            Err(error) => self.report(&error).await,
        }
    }
}

/// Whether a command needs nothing but what this node knows. All others can wait for another one.
const fn stays_here(command: &MeshCommand) -> bool {
    matches!(
        command,
        MeshCommand::Help
            | MeshCommand::Status
            | MeshCommand::ListChannels
            | MeshCommand::JoinChannel(_)
            | MeshCommand::LeaveChannel(_)
            | MeshCommand::Read { .. }
            | MeshCommand::Peers
            | MeshCommand::Expose(None)
            | MeshCommand::ShowToken
            | MeshCommand::InspectToken(_)
            | MeshCommand::Delegate { .. }
    )
}

/// Whether a command only answers something. All others change something.
const fn only_asks(command: &MeshCommand) -> bool {
    matches!(
        command,
        MeshCommand::Help
            | MeshCommand::Status
            | MeshCommand::ListChannels
            | MeshCommand::Read { .. }
            | MeshCommand::Wait { .. }
            | MeshCommand::Peers
            | MeshCommand::Expose(None)
            | MeshCommand::Discover(_)
            | MeshCommand::Call { .. }
            | MeshCommand::ShowPolicy
            | MeshCommand::ShowToken
            | MeshCommand::InspectToken(_)
    )
}
