//! The tool with which an agent starts subagents and talks to the others: `swarm`, also named
//! `mesh`.

use std::sync::{Arc, Weak};

use async_trait::async_trait;
use oms_contracts::{
    ApprovalSeverity, CapabilitySpec, ConflictFootprint, MountMode, NetworkProtocol,
    RedirectPolicy, ResourceHandleId, SchedulingClass, SecretHandleId, SpeculationClass,
    ToolDescriptor, ToolInvocation, ToolOutput,
};
use oms_mesh::{
    address::MemberId,
    command::{MeshCommand, TOOL_NAMES, tool_schema},
};
use oms_sdk::{SdkError, Tool, ToolExecutionContext};
use serde_json::{Value, json};

use super::{
    inbox::{Inbox, shortened},
    swarm::Swarm,
};

/// Longest output of one call.
const MAX_OUTPUT_BYTES: usize = 128 * 1024;

const ABOUT: &str = "Work together with other agents. `add` starts a subagent with a task. It runs beside you with at most your rights, and its result comes back to you as a message. `post` writes to a member or to a `#channel`, `read` shows a channel, `wait` waits for an answer, `steer` interrupts a subagent, `kill` ends one, and `status` shows who is there. What others write to you also appears by itself behind the output of your tools. A subagent does not know what you know, so put everything that it needs into its task, and give no two the same files to change. `kill` those that you no longer need.";

/// The tool of one member. All its members use the same swarm, each under its own name.
pub(super) struct SwarmTool {
    descriptor: ToolDescriptor,
    /// Nothing that runs in the swarm keeps it alive.
    swarm: Weak<Swarm>,
    member: MemberId,
    inbox: Arc<Inbox>,
    /// Whether calls run without anybody seeing them. A message of another machine can lead to a
    /// call, so the rules of the mesh are then out of reach.
    approves_unseen: bool,
}

impl SwarmTool {
    /// The tool under both of its names. Only one of them explains itself, because the model reads
    /// the descriptions with every request.
    pub(super) fn under_both_names(
        swarm: &Weak<Swarm>,
        inbox: &Arc<Inbox>,
        member: &MemberId,
        after_turn: &str,
        approves_unseen: bool,
    ) -> [Self; 2] {
        TOOL_NAMES.map(|name| {
            let (description, input_schema_json) = if name == "swarm" {
                (format!("{ABOUT} {after_turn}"), tool_schema())
            } else {
                (
                    "Another name of the tool `swarm`, with the same arguments.".to_owned(),
                    json!({
                        "type": "object",
                        "properties": {"op": {"type": "string"}},
                        "required": ["op"],
                    }),
                )
            };
            Self {
                descriptor: ToolDescriptor {
                    tool_id: name.to_owned(),
                    description,
                    input_schema_json,
                    // It changes no file, so it also works in the modes for reading. The footprint
                    // keeps its calls in order.
                    scheduling_class: SchedulingClass::Read,
                    conflict_footprint: None,
                    approval_severity: ApprovalSeverity::Low,
                    speculation_class: SpeculationClass::None,
                    mount_mode: MountMode::TopLevel,
                    required_capabilities: Vec::new(),
                },
                swarm: Weak::clone(swarm),
                member: member.clone(),
                inbox: Arc::clone(inbox),
                approves_unseen,
            }
        })
    }

    /// What `command` can do if this agent runs it.
    fn reach(&self, command: &MeshCommand) -> Reach {
        let reach = Reach::of(command);
        match command {
            MeshCommand::Spawn {
                model: Some(model), ..
            } if reach == Reach::Subagent && !model.is_empty() => {
                let needs_other_provider = self.swarm.upgrade().is_none_or(|swarm| {
                    swarm
                        .host()
                        .needs_other_provider(&self.member, model.as_str())
                });
                if needs_other_provider {
                    Reach::OtherProvider
                } else {
                    reach
                }
            }
            _ => reach,
        }
    }

    async fn run(&self, command: MeshCommand) -> ToolOutput {
        let is_for_user = || {
            matches!(
                self.reach(&command),
                Reach::OtherProvider | Reach::Credential | Reach::OtherMachine
            )
        };
        if self.approves_unseen && is_for_user() {
            return failure(
                "Calls run here without a question, so only the user can use another provider or the credential of this node, change the rules of the mesh or start something on another machine. Ask them to do it with `/swarm` in the terminal UI.",
            );
        }
        let shows_messages = matches!(command, MeshCommand::Read { .. } | MeshCommand::Wait { .. });
        let waits = match &command {
            // The model and its provider would keep these secrets for ever.
            MeshCommand::Invite { .. } | MeshCommand::ShowToken => {
                return failure(
                    "Mesh credentials are secrets. Only the user can inspect them or create invitations with `/swarm token` commands.",
                );
            }
            MeshCommand::Read { channel: None, .. } => true,
            // What waits here already has left the mailbox, so nothing would end this wait.
            MeshCommand::Wait { .. } => self.inbox.has_waiting(),
            _ => false,
        };
        if waits {
            let mail = self.inbox.next_batch();
            return ToolOutput::text(if mail.is_empty() {
                "Nothing new.".to_owned()
            } else {
                mail.text()
            });
        }
        let Some(swarm) = self.swarm.upgrade() else {
            return failure("The swarm has ended.");
        };
        match swarm.node().execute(&self.member, command).await {
            Ok(output) => {
                // The message that ends a wait does not come through the inbox.
                let sender = output.data.pointer("/message/from");
                let sender = sender.and_then(Value::as_str);
                if let Some(Ok(sender)) = sender.map(str::parse) {
                    self.inbox.heard_from(&sender);
                }
                let text = shortened(output.text, MAX_OUTPUT_BYTES);
                ToolOutput::text(if shows_messages {
                    self.inbox.as_mail(&text)
                } else {
                    text
                })
            }
            Err(error) => failure(&error.to_string()),
        }
    }
}

fn failure(text: &str) -> ToolOutput {
    ToolOutput {
        is_error: true,
        ..ToolOutput::text(text)
    }
}

fn parse(arguments: &Value) -> Result<MeshCommand, SdkError> {
    MeshCommand::from_tool(arguments).map_err(|error| SdkError::InvalidArgument(error.to_string()))
}

/// What a command can do beyond this conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// It only reads or writes messages.
    Talk,
    /// It starts a subagent here, which gets a part of the rights of this agent.
    Subagent,
    /// It also starts a subagent here, but with the credential of another provider.
    OtherProvider,
    /// It makes another machine do something.
    OtherMachine,
    /// It uses the credential of this node, or decides who may do what in the mesh.
    Credential,
}

impl Reach {
    fn of(command: &MeshCommand) -> Self {
        match command {
            MeshCommand::Spawn { member, .. } if member.node.is_none() => Self::Subagent,
            MeshCommand::Spawn { .. } => Self::OtherMachine,
            MeshCommand::Steer { member, .. } | MeshCommand::Kill { member, .. }
                if member.node.is_some() =>
            {
                Self::OtherMachine
            }
            MeshCommand::Expose(Some(_))
            | MeshCommand::Withdraw(_)
            | MeshCommand::Call { .. }
            | MeshCommand::AddRule { .. }
            | MeshCommand::RemoveRule(_)
            | MeshCommand::Revoke { .. }
            | MeshCommand::WithdrawInvite(_)
            | MeshCommand::BumpPolicyEpoch
            | MeshCommand::Invite { .. }
            | MeshCommand::RegisterNode { .. }
            | MeshCommand::Delegate { .. } => Self::Credential,
            _ => Self::Talk,
        }
    }

    /// The rights that the runtime checks, and the user approves, before the call runs. All of them
    /// need the right to pass rights on, which only agents have that may start others.
    fn capabilities(self) -> Result<Vec<CapabilitySpec>, SdkError> {
        const MESH: &str = "mesh://oms";
        let delegatable = match self {
            Self::Talk => return Ok(Vec::new()),
            Self::Subagent => Vec::new(),
            Self::OtherProvider => vec![CapabilitySpec::SecretUse {
                secret_handle: SecretHandleId::new("provider-credential")?,
                destination_origin: String::new(),
                operation: "start a subagent with another provider".to_owned(),
            }],
            Self::OtherMachine => vec![CapabilitySpec::NetworkConnect {
                origin: MESH.to_owned(),
                protocol: NetworkProtocol::Tcp,
                redirect_policy: RedirectPolicy::default(),
            }],
            Self::Credential => vec![CapabilitySpec::SecretUse {
                secret_handle: SecretHandleId::new("mesh-credential")?,
                destination_origin: MESH.to_owned(),
                operation: "mesh".to_owned(),
            }],
        };
        Ok(vec![CapabilitySpec::Delegate {
            delegatable,
            max_depth: 1,
        }])
    }
}

/// Whether a command changes nothing, not even what has been read.
const fn only_looks(command: &MeshCommand) -> bool {
    matches!(
        command,
        MeshCommand::Help
            | MeshCommand::Status
            | MeshCommand::Peers
            | MeshCommand::ListChannels
            | MeshCommand::Read {
                channel: Some(_),
                ..
            }
            | MeshCommand::Expose(None)
            | MeshCommand::Discover(_)
            | MeshCommand::ShowPolicy
            | MeshCommand::ShowToken
            | MeshCommand::InspectToken(_)
    )
}

#[async_trait]
impl Tool for SwarmTool {
    fn descriptor(&self) -> ToolDescriptor {
        self.descriptor.clone()
    }

    fn invocation_capabilities(&self, arguments: &Value) -> Result<Vec<CapabilitySpec>, SdkError> {
        self.reach(&parse(arguments)?).capabilities()
    }

    /// Calls of one answer take effect in their order: a message can only reach a subagent that
    /// was started before.
    fn invocation_footprint(&self, arguments: &Value) -> Option<ConflictFootprint> {
        let swarm = vec![ResourceHandleId::new("swarm").ok()?];
        let looks = parse(arguments).is_ok_and(|command| only_looks(&command));
        let (read_resources, write_resources) = if looks {
            (swarm, Vec::new())
        } else {
            (Vec::new(), swarm)
        };
        Some(ConflictFootprint {
            read_resources,
            write_resources,
            exclusive_lock_keys: Vec::new(),
        })
    }

    async fn execute(
        &self,
        invocation: ToolInvocation,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, SdkError> {
        let command = parse(&invocation.arguments_json)?;
        let mut cancel = ctx.cancel;
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(SdkError::Cancelled("the turn was cancelled".to_owned())),
            output = self.run(command) => Ok(output),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use oms_contracts::SessionId;
    use oms_mesh::{
        channels::{MemberSpec, OutgoingMessage},
        one::{MeshOne, MeshOneConfig},
        text::Label,
    };

    use super::*;
    use crate::{
        mesh_host::{relayed_turns::Permit, swarm::MeshKeeper},
        mesh_options::{MeshReach, MeshSettings},
    };

    fn reach(arguments: &Value) -> Reach {
        Reach::of(&parse(arguments).unwrap_or_else(|error| panic!("{arguments}: {error}")))
    }

    /// The tool of a main agent, whose swarm has ended.
    fn tools(mesh: &MeshOne, approves_unseen: bool) -> [SwarmTool; 2] {
        let main = MemberId::main();
        let inbox = Inbox::new(mesh.bus().clone(), main.clone(), Arc::default()).unwrap();
        SwarmTool::under_both_names(&Weak::new(), &Arc::new(inbox), &main, "", approves_unseen)
    }

    #[test]
    fn only_what_goes_beyond_messages_needs_rights() {
        for (arguments, expected) in [
            (json!({"op": "status"}), Reach::Talk),
            (
                json!({"op": "post", "to": "#main", "text": "hi"}),
                Reach::Talk,
            ),
            (json!({"op": "kill", "member": "Scout"}), Reach::Talk),
            (json!({"op": "token show"}), Reach::Talk),
            (
                json!({"op": "add", "member": "Scout", "task": "look"}),
                Reach::Subagent,
            ),
            (
                json!({"op": "add", "member": "laptop/Scout", "task": "look"}),
                Reach::OtherMachine,
            ),
            (
                json!({"op": "steer", "member": "laptop/Scout", "note": "stop"}),
                Reach::OtherMachine,
            ),
            (
                json!({"op": "call", "service": "mcp://x", "operation": "y"}),
                Reach::Credential,
            ),
            (json!({"op": "policy bump"}), Reach::Credential),
            (
                json!({"op": "policy allow", "subject": "*", "caps": "all", "target": "*"}),
                Reach::Credential,
            ),
        ] {
            assert_eq!(reach(&arguments), expected, "{arguments}");
            let capabilities = expected.capabilities().unwrap();
            assert_eq!(capabilities.is_empty(), expected == Reach::Talk);
        }
    }

    #[tokio::test]
    async fn the_model_facing_tool_never_returns_the_mesh_credential() {
        let mesh = MeshOne::start(MeshOneConfig::in_memory()).await.unwrap();
        let [tool, _] = tools(&mesh, false);
        let output = tool.run(MeshCommand::ShowToken).await;
        assert!(output.is_error);
    }

    #[tokio::test]
    async fn without_a_question_only_the_user_rules_the_mesh() {
        let mesh = MeshOne::start(MeshOneConfig::in_memory()).await.unwrap();
        for approves_unseen in [true, false] {
            for tool in &tools(&mesh, approves_unseen) {
                for (arguments, is_for_user) in [
                    (
                        json!({"op": "policy allow", "subject": "*", "caps": "all", "target": "*"}),
                        true,
                    ),
                    (json!({"op": "policy bump"}), true),
                    (
                        json!({"op": "add", "member": "laptop/Scout", "task": "look"}),
                        true,
                    ),
                    (json!({"op": "kill", "member": "laptop/Scout"}), true),
                    (
                        json!({"op": "call", "service": "mcp://x", "operation": "y"}),
                        true,
                    ),
                    (
                        json!({"op": "add", "member": "Scout", "task": "look"}),
                        false,
                    ),
                    (
                        json!({"op": "post", "to": "laptop/main", "text": "hi"}),
                        false,
                    ),
                    // Nobody knows which provider that is.
                    (
                        json!({"op": "add", "member": "Scout", "model": "a/b", "task": "look"}),
                        true,
                    ),
                ] {
                    let output = tool.run(parse(&arguments).unwrap()).await;
                    let text = format!("{:?}", output.content_blocks);
                    assert!(output.is_error, "{arguments}: {text}");
                    assert_eq!(
                        text.contains("`/swarm`"),
                        approves_unseen && is_for_user,
                        "{arguments}: {text}"
                    );
                }
            }
        }
    }

    /// The user follows the notice about the limit and writes to a subagent that waits for them.
    #[tokio::test]
    async fn a_message_that_ends_a_wait_lets_the_subagents_go_on() {
        let settings = MeshSettings {
            reach: MeshReach::Process,
            node_name: None,
        };
        let (session, dir) = (SessionId::new(1), Path::new("unused"));
        let keeper = MeshKeeper::default();
        let swarm = keeper
            .swarm_for(session, settings, dir, &mut Vec::new())
            .await
            .unwrap();
        let bus = swarm.bus();
        let name: MemberId = "Scout".parse().unwrap();
        let _scout = bus
            .register(MemberSpec::worker(name.clone(), Label::default()))
            .unwrap();
        let operator = bus.register(MemberSpec::operator()).unwrap();
        // Nobody waits while no other member works.
        let main = bus.register(MemberSpec::main()).unwrap();
        main.begin_turn().unwrap();
        let relayed = swarm.host().relayed();
        while relayed.request() == Permit::Granted {}
        let inbox = Inbox::new(bus.clone(), name.clone(), Arc::clone(&relayed)).unwrap();
        let weak = Arc::downgrade(&swarm);
        let [tool, _] = SwarmTool::under_both_names(&weak, &Arc::new(inbox), &name, "", false);

        let wait = parse(&json!({"op": "wait", "seconds": 20})).unwrap();
        let text = "go on".parse().unwrap();
        let message = OutgoingMessage::new("Scout".parse().unwrap(), text);
        let (output, sent) = tokio::join!(tool.run(wait), operator.send(message));
        sent.unwrap();
        let text = format!("{:?}", output.content_blocks);
        assert!(text.contains("go on"), "{text}");
        assert_eq!(relayed.request(), Permit::Granted);
    }

    #[tokio::test]
    async fn a_call_that_changes_something_waits_for_the_calls_before_it() {
        let mesh = MeshOne::start(MeshOneConfig::in_memory()).await.unwrap();
        for tool in &tools(&mesh, false) {
            let writes = |arguments: Value| {
                let footprint = tool.invocation_footprint(&arguments).unwrap();
                assert_ne!(
                    footprint.read_resources.is_empty(),
                    footprint.write_resources.is_empty()
                );
                !footprint.write_resources.is_empty()
            };
            assert!(!writes(json!({"op": "status"})));
            assert!(!writes(json!({"op": "read", "channel": "#main"})));
            for arguments in [
                json!({"op": "read"}),
                json!({"op": "wait"}),
                json!({"op": "add", "member": "Scout", "task": "look"}),
                json!({"op": "no such thing"}),
            ] {
                assert!(writes(arguments.clone()), "{arguments}");
            }
        }
    }
}
