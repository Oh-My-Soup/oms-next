//! One turn of an agent that is a member of the swarm.

use std::{pin::pin, sync::Weak};

use oms_mesh::{
    address::{MemberAddress, Recipient},
    channels::{MemberEvent, MemberHandle, OutgoingMessage, TurnOutcome},
};
use oms_runtime::{RuntimeError, SessionCoordinator, TurnSummary, UserMessageState};
use oms_sdk::CancelSignal;
use oms_security_runtime::StreamingLiteralRedactor;
use tokio::time::sleep;

use super::{
    inbox::{Batch, Inbox},
    relayed_turns::{MAX_RELAYED_TURNS, Permit},
    swarm::Swarm,
};
use crate::{runtime_stack::scrub_with_redactor, termination::CANCELLED_TURN_LIMIT};

/// Explanation given to callers when subagents hit `MAX_RELAYED_TURNS`.
pub(super) const RELAYED_TURN_LIMIT_REASON: &str = "subagents have started too many turns for each other, and wait for a message of `main` or `operator`";

/// Whether mid-turn swarm events for this member are governed by the relayed-turn budget.
#[derive(Clone, Copy)]
pub(super) enum TurnLimit<'a> {
    /// Main agent: subagent replies and instructions are never throttled by `RelayedTurns`.
    Unlimited,
    /// Subagent: mid-turn events from other local subagents must pass `Inbox::permit`.
    Relayed(&'a Weak<Swarm>),
}

/// Report the first relayed-turn limit breach to the user and tell a steering sender that its
/// instruction is waiting.
pub(super) async fn notify_relayed_limit(
    swarm: &Weak<Swarm>,
    member: &MemberHandle,
    permit: Permit,
    instructor: Option<MemberAddress>,
) {
    if permit == Permit::JustUsedUp {
        if let Some(swarm) = swarm.upgrade() {
            swarm.report_problem(format!(
                "The subagents have started {MAX_RELAYED_TURNS} turns for each other, so they get no more until you or the main agent write to one of them. `{}` was the first one that had to stop.",
                member.id()
            ));
        }
    }
    // Whoever asks gets the failure of the turn, but an instruction is no question.
    if let Some(from) = instructor {
        let text = format!("Your instruction waits, because {RELAYED_TURN_LIMIT_REASON}.");
        if let Ok(text) = text.parse() {
            let message = OutgoingMessage::new(Recipient::Member(from.into()), text);
            // Somebody who has ended does not need it.
            member.send(message).await.ok();
        }
    }
}

/// Store a mid-turn `event` in `inbox` and return whether it may cancel and restart the active
/// turn.
async fn take_mid_turn_event(
    member: &MemberHandle,
    inbox: &Inbox,
    event: MemberEvent,
    limit: TurnLimit<'_>,
) -> bool {
    let TurnLimit::Relayed(swarm) = limit else {
        inbox.take_in(event);
        return true;
    };
    let permit = inbox.permit(&event);
    let instructor = match &event {
        MemberEvent::Steer(note) => Some(note.from.clone()),
        MemberEvent::Wake(_) => None,
    };
    inbox.take_in(event);
    if permit == Permit::Granted {
        return true;
    }
    notify_relayed_limit(swarm, member, permit, instructor).await;
    false
}

/// What [`run_turn`] needs from a session coordinator.
trait TurnRunner {
    async fn run_turn_cancellable(
        &mut self,
        user_prompt: &str,
        cancel: CancelSignal,
    ) -> Result<TurnSummary, RuntimeError>;

    fn last_user_message_state(&self) -> UserMessageState;
}

impl TurnRunner for SessionCoordinator {
    async fn run_turn_cancellable(
        &mut self,
        user_prompt: &str,
        cancel: CancelSignal,
    ) -> Result<TurnSummary, RuntimeError> {
        SessionCoordinator::run_turn_cancellable(self, user_prompt, cancel).await
    }

    fn last_user_message_state(&self) -> UserMessageState {
        SessionCoordinator::last_user_message_state(self)
    }
}

/// Run a turn with `prompt` and with everything that others have written to the member. Without a
/// prompt, only the messages are there.
///
/// The turn is cancelled if `cancel` says so, and if somebody ends the member. Every permitted
/// event for the member also cancels it, and then it starts again with what the event brings: an
/// instruction comes before everything else, and a turn that the bus has just started belongs to
/// somebody who waits for its answer.
pub(super) async fn run_turn(
    member: &MemberHandle,
    inbox: &Inbox,
    coordinator: &mut SessionCoordinator,
    prompt: String,
    cancel: CancelSignal,
    limit: TurnLimit<'_>,
) -> Result<TurnSummary, RuntimeError> {
    run_turn_with(member, inbox, coordinator, prompt, cancel, limit).await
}

async fn run_turn_with(
    member: &MemberHandle,
    inbox: &Inbox,
    coordinator: &mut impl TurnRunner,
    mut prompt: String,
    mut cancel: CancelSignal,
    limit: TurnLimit<'_>,
) -> Result<TurnSummary, RuntimeError> {
    let mut unread_mail: Vec<Batch> = Vec::new();
    loop {
        let mail = inbox.next_batch();
        if !mail.is_empty() {
            if !prompt.is_empty() {
                prompt.push_str("\n\n");
            }
            prompt.push_str(&mail.text());
            unread_mail.push(mail);
        }

        let Attempt {
            result,
            has_news,
            is_over,
        } = run_attempt(member, inbox, coordinator, &prompt, &mut cancel, limit).await;

        // What the session does not have, the model has not seen.
        let is_unread = result.is_err()
            && coordinator.last_user_message_state() == UserMessageState::NotCommitted;
        if !is_unread {
            prompt.clear();
            unread_mail.clear();
        }
        if is_over || !has_news {
            for batch in unread_mail.into_iter().rev() {
                inbox.put_back(batch);
            }
            return result;
        }
    }
}

/// How one attempt of [`run_turn`] ended.
struct Attempt {
    result: Result<TurnSummary, RuntimeError>,
    /// An event arrived with which the turn has to start again.
    has_news: bool,
    /// The turn was cancelled from outside, or somebody ended the member.
    is_over: bool,
}

/// Run `prompt` until the turn ends, and cancel it as soon as something else has to come first.
async fn run_attempt(
    member: &MemberHandle,
    inbox: &Inbox,
    coordinator: &mut impl TurnRunner,
    prompt: &str,
    cancel: &mut CancelSignal,
    limit: TurnLimit<'_>,
) -> Attempt {
    let mut has_news = false;
    let mut is_over = false;
    let (stop, stopped) = CancelSignal::channel();
    let mut turn = pin!(coordinator.run_turn_cancellable(prompt, stopped));

    loop {
        tokio::select! {
            biased;
            result = &mut turn => {
                return Attempt {
                    result,
                    has_news,
                    is_over,
                };
            }
            () = cancel.cancelled(), if !is_over => {
                is_over = true;
                stop.send_replace(true);
            }
            event = member.next_event(), if !is_over => {
                let Some(event) = event else {
                    is_over = true;
                    stop.send_replace(true);
                    continue;
                };
                if take_mid_turn_event(member, inbox, event, limit).await {
                    has_news = true;
                    stop.send_replace(true);
                }
            }
        }
    }
}

/// Resolves when a member that somebody has ended had enough time to stop its turn. Dropping the
/// turn then ends its tools.
pub(super) async fn is_overdue(member: &MemberHandle) {
    member.killed().await;
    sleep(CANCELLED_TURN_LIMIT).await;
}

/// How a turn ended, for whoever asked for it, without the secrets of the session and the code of
/// its inbox.
pub(super) fn outcome(
    result: &Result<TurnSummary, RuntimeError>,
    redactor: &StreamingLiteralRedactor,
    inbox: &Inbox,
) -> TurnOutcome {
    let clean = |text: &str| inbox.without_code(&scrub_with_redactor(redactor, text));
    match result {
        Ok(summary) => TurnOutcome::Finished(clean(&summary.final_text)),
        Err(error) => TurnOutcome::Failed(clean(&error.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };

    use async_trait::async_trait;
    use oms_contracts::{
        BranchId, ContentBlock, EngineId, ProjectionConstraints, ProviderEvent,
        ProviderFinishReason, ProviderRequestPlan, ProviderTurnResult, SessionId, TokenUsage,
    };
    use oms_mesh::{
        address::MemberId,
        channels::{MemberEvent, MemberSpec, OutgoingMessage},
        one::{MeshOne, MeshOneConfig},
        text::Label,
    };
    use oms_runtime::SessionCoordinatorConfig;
    use oms_sdk::{Provider, SdkError};
    use oms_storage_sqlite::SqliteSessionStore;
    use tokio::sync::{Notify, mpsc};

    use super::*;

    /// A model that never answers its first request.
    #[derive(Default)]
    struct SlowAtFirst {
        is_asked: Notify,
        was_asked: AtomicBool,
        requests: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl Provider for SlowAtFirst {
        fn provider_id(&self) -> &'static str {
            "slow-at-first"
        }

        async fn projection_constraints(
            &self,
            _: &ProviderRequestPlan,
        ) -> Result<ProjectionConstraints, SdkError> {
            Ok(ProjectionConstraints::default())
        }

        async fn stream_turn(
            &self,
            plan: ProviderRequestPlan,
            _: mpsc::Sender<ProviderEvent>,
        ) -> Result<ProviderTurnResult, SdkError> {
            let last = format!("{:?}", plan.messages.last());
            self.requests.lock().unwrap().push(last);
            if !self.was_asked.swap(true, Ordering::SeqCst) {
                self.is_asked.notify_one();
                std::future::pending::<()>().await;
            }
            Ok(ProviderTurnResult {
                response_id: None,
                assistant_content: vec![ContentBlock::Text {
                    text: "It is 42.".to_owned(),
                }],
                tool_calls: Vec::new(),
                finish_reason: ProviderFinishReason::Stop,
                usage: TokenUsage::default(),
                replay_attachments: Vec::new(),
                continuation: None,
            })
        }
    }

    /// The bus starts a turn for a question while the host still works on something else. The
    /// output of that work is no answer to the question.
    #[tokio::test]
    async fn a_question_that_starts_a_turn_gets_its_own_answer() {
        let mesh = MeshOne::start(MeshOneConfig::in_memory()).await.unwrap();
        let bus = mesh.bus();
        let main = bus.register(MemberSpec::main()).unwrap();
        let name: MemberId = "Scout".parse().unwrap();
        let scout = bus
            .register(MemberSpec::worker(name.clone(), Label::default()))
            .unwrap();
        let inbox = Inbox::new(bus.clone(), name, Arc::default()).unwrap();
        let model = Arc::new(SlowAtFirst::default());
        let config = SessionCoordinatorConfig::new(
            EngineId::new(1),
            SessionId::new(1),
            BranchId::new(1),
            "test-model",
        );
        let store = SqliteSessionStore::open_in_memory().unwrap();
        let provider = Arc::clone(&model) as Arc<dyn Provider>;
        let mut coordinator = SessionCoordinator::builder(config, store, provider)
            .create_session()
            .await
            .unwrap();

        // The bus does not know of this turn.
        let ended = Weak::new();
        let turn = Box::pin(run_turn(
            &scout,
            &inbox,
            &mut coordinator,
            "Count the files.".to_owned(),
            CancelSignal::never(),
            TurnLimit::Relayed(&ended),
        ));
        let ask = async {
            model.is_asked.notified().await;
            let text = "What is the answer?".parse().unwrap();
            let question = OutgoingMessage::new("Scout".parse().unwrap(), text);
            main.send(question).await.unwrap();
        };
        let (result, ()) = tokio::join!(turn, ask);

        let requests = model.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 2, "{requests:?}");
        assert!(requests[0].contains("Count the files."), "{requests:?}");
        assert!(requests[1].contains("What is the answer?"), "{requests:?}");
        let redactor = StreamingLiteralRedactor::with_default_limit(Vec::new()).unwrap();
        scout.finish_turn(outcome(&result, &redactor, &inbox)).await;
        let Some(MemberEvent::Wake(answer)) = main.next_event().await else {
            panic!("an answer was expected");
        };
        assert_eq!(answer.messages[0].body.as_str(), "It is 42.");
    }

    /// A model that notifies on every call and waits until released.
    #[derive(Default)]
    struct GatedProvider {
        is_asked: Notify,
        release: Notify,
        requests: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl Provider for GatedProvider {
        fn provider_id(&self) -> &'static str {
            "gated"
        }

        async fn projection_constraints(
            &self,
            _: &ProviderRequestPlan,
        ) -> Result<ProjectionConstraints, SdkError> {
            Ok(ProjectionConstraints::default())
        }

        async fn stream_turn(
            &self,
            plan: ProviderRequestPlan,
            _: mpsc::Sender<ProviderEvent>,
        ) -> Result<ProviderTurnResult, SdkError> {
            let last = format!("{:?}", plan.messages.last());
            self.requests.lock().unwrap().push(last);
            self.is_asked.notify_one();
            self.release.notified().await;
            Ok(ProviderTurnResult {
                response_id: None,
                assistant_content: vec![ContentBlock::Text {
                    text: "done".to_owned(),
                }],
                tool_calls: Vec::new(),
                finish_reason: ProviderFinishReason::Stop,
                usage: TokenUsage::default(),
                replay_attachments: Vec::new(),
                continuation: None,
            })
        }
    }

    #[tokio::test]
    async fn mid_turn_steers_beyond_relayed_limit_do_not_restart_a_subagent_turn() {
        use std::time::Duration;

        use oms_mesh::{caps::MeshCap, channels::WaitRequest};

        use crate::mesh_host::relayed_turns::{MAX_RELAYED_TURNS, Permit, RelayedTurns};

        let mesh = MeshOne::start(MeshOneConfig::in_memory()).await.unwrap();
        let bus = mesh.bus();
        let _main = bus.register(MemberSpec::main()).unwrap();
        let lead_name: MemberId = "Lead".parse().unwrap();
        let scout_name: MemberId = "Scout".parse().unwrap();
        let lead = bus
            .register(MemberSpec {
                capabilities: MeshCap::ALL,
                ..MemberSpec::worker(lead_name.clone(), Label::default())
            })
            .unwrap();
        let scout = bus
            .register(MemberSpec {
                spawned_by: Some(lead.address().clone()),
                ..MemberSpec::worker(scout_name.clone(), Label::default())
            })
            .unwrap();

        // Leave exactly one relayed turn remaining so we test both allowed and refused steers.
        let relayed = Arc::new(RelayedTurns::default());
        for _ in 1..MAX_RELAYED_TURNS {
            assert_eq!(relayed.request(), Permit::Granted);
        }
        let inbox = Inbox::new(bus.clone(), scout_name, relayed).unwrap();

        let model = Arc::new(GatedProvider::default());
        let config = SessionCoordinatorConfig::new(
            EngineId::new(1),
            SessionId::new(1),
            BranchId::new(1),
            "test-model",
        );
        let store = SqliteSessionStore::open_in_memory().unwrap();
        let mut coordinator =
            SessionCoordinator::builder(config, store, Arc::clone(&model) as Arc<dyn Provider>)
                .create_session()
                .await
                .unwrap();

        let ended = Weak::new();
        let turn = Box::pin(run_turn(
            &scout,
            &inbox,
            &mut coordinator,
            "initial work".to_owned(),
            CancelSignal::never(),
            TurnLimit::Relayed(&ended),
        ));
        let drive = async {
            // Wait for initial turn to reach the model.
            model.is_asked.notified().await;
            let target = "Scout".parse().unwrap();
            // Positive control (CS-53): final allowed relayed steer restarts the turn.
            bus.steer(&lead_name, &target, "allowed steer".parse().unwrap())
                .await
                .unwrap();
            model.is_asked.notified().await;
            // Beyond MAX_RELAYED_TURNS: steer must NOT cancel/restart the turn and must notify Lead.
            bus.steer(&lead_name, &target, "blocked steer".parse().unwrap())
                .await
                .unwrap();
            let notice = lead
                .wait(WaitRequest::for_anyone(Duration::from_secs(2)))
                .await
                .unwrap();
            let text = notice
                .expect("lead should be told the over-limit steer waits")
                .body
                .as_str()
                .to_owned();
            assert!(text.contains("Your instruction waits"), "{text}");
            model.release.notify_one();
        };
        let (result, ()) = tokio::join!(turn, drive);
        assert!(result.is_ok(), "{result:?}");

        let requests = model.requests.lock().unwrap().clone();
        assert_eq!(
            requests.len(),
            2,
            "over-limit steer must not trigger a 3rd turn: {requests:?}"
        );
        assert!(requests[0].contains("initial work"), "{requests:?}");
        assert!(requests[1].contains("allowed steer"), "{requests:?}");
        assert!(
            inbox.next_batch().text().contains("blocked steer"),
            "over-limit steer must remain waiting in inbox"
        );
    }

    /// Holds the first turn attempt open until the turn loop observes the mid-turn steer and
    /// cancels it, preventing the first commit failure from racing ahead of `member.next_event()`.
    struct GatedFirstTurn {
        inner: SessionCoordinator,
        attempts: usize,
    }

    impl TurnRunner for GatedFirstTurn {
        async fn run_turn_cancellable(
            &mut self,
            user_prompt: &str,
            mut cancel: CancelSignal,
        ) -> Result<TurnSummary, RuntimeError> {
            self.attempts += 1;
            if self.attempts == 1 {
                cancel.cancelled().await;
            }
            self.inner.run_turn_cancellable(user_prompt, cancel).await
        }

        fn last_user_message_state(&self) -> UserMessageState {
            self.inner.last_user_message_state()
        }
    }

    #[tokio::test]
    async fn cancelling_a_retried_turn_before_commit_restores_every_unread_inbox_batch() {
        use oms_contracts::LeaseEpoch;
        use oms_security_runtime::LiveEpochFence;

        let mesh = MeshOne::start(MeshOneConfig::in_memory()).await.unwrap();
        let bus = mesh.bus();
        let _main = bus.register(MemberSpec::main()).unwrap();
        let scout_name: MemberId = "Scout".parse().unwrap();
        let scout = bus
            .register(MemberSpec::worker(scout_name.clone(), Label::default()))
            .unwrap();
        let inbox = Inbox::new(bus.clone(), scout_name, Arc::default()).unwrap();

        let model = Arc::new(SlowAtFirst::default());
        let config = SessionCoordinatorConfig::new(
            EngineId::new(1),
            SessionId::new(1),
            BranchId::new(1),
            "test-model",
        );
        let store = SqliteSessionStore::open_in_memory().unwrap();
        let coordinator = SessionCoordinator::builder(
            config,
            store.clone(),
            Arc::clone(&model) as Arc<dyn Provider>,
        )
        .create_session()
        .await
        .unwrap();

        // Force commit_user_message to fail with StaleEpoch (`UserMessageState::NotCommitted`).
        let other_fence = LiveEpochFence::initial();
        SessionCoordinator::take_over_lease(
            &store,
            SessionId::new(1),
            EngineId::new(2),
            LeaseEpoch::new(2),
            &other_fence,
        )
        .unwrap();

        // Queue batch M1 in inbox, and pre-stage mid-turn steer M2 so iteration 1 waits until the
        // turn loop takes M2 and cancels it before committing, then retries into iteration 2,
        // which fails uncommitted.
        inbox.note("first unread batch".to_owned());
        bus.steer(
            &MemberId::main(),
            &"Scout".parse().unwrap(),
            "second unread batch".parse().unwrap(),
        )
        .await
        .unwrap();

        let mut gated = GatedFirstTurn {
            inner: coordinator,
            attempts: 0,
        };
        let result = run_turn_with(
            &scout,
            &inbox,
            &mut gated,
            String::new(),
            CancelSignal::never(),
            TurnLimit::Unlimited,
        )
        .await;
        assert!(result.is_err(), "{result:?}");
        assert_eq!(
            gated.attempts, 2,
            "turn must retry after steer cancels attempt 1"
        );

        let restored = inbox.next_batch().text();
        assert!(
            restored.contains("first unread batch"),
            "earlier unread batch M1 must not be dropped: {restored}"
        );
        assert!(
            restored.contains("second unread batch"),
            "later unread batch M2 must also be restored: {restored}"
        );
    }
}
