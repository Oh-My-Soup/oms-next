//! One turn of an agent that is a member of the swarm.

use std::pin::pin;

use oms_mesh::channels::{MemberHandle, TurnOutcome};
use oms_runtime::{RuntimeError, SessionCoordinator, TurnSummary, UserMessageState};
use oms_sdk::CancelSignal;
use oms_security_runtime::StreamingLiteralRedactor;
use tokio::time::sleep;

use super::inbox::Inbox;
use crate::{runtime_stack::scrub_with_redactor, termination::CANCELLED_TURN_LIMIT};

/// Run a turn with `prompt` and with everything that others have written to the member. Without a
/// prompt, only the messages are there.
///
/// The turn is cancelled if `cancel` says so, and if somebody ends the member. Every event for the
/// member also cancels it, and then it starts again with what the event brings: an instruction
/// comes before everything else, and a turn that the bus has just started belongs to somebody who
/// waits for its answer.
pub(super) async fn run_turn(
    member: &MemberHandle,
    inbox: &Inbox,
    coordinator: &mut SessionCoordinator,
    mut prompt: String,
    mut cancel: CancelSignal,
) -> Result<TurnSummary, RuntimeError> {
    loop {
        let mail = inbox.next_batch();
        if !mail.is_empty() {
            if !prompt.is_empty() {
                prompt.push_str("\n\n");
            }
            prompt.push_str(&mail.text());
        }

        let mut has_news = false;
        let mut is_over = false;
        let result = {
            let (stop, stopped) = CancelSignal::channel();
            let mut turn = pin!(coordinator.run_turn_cancellable(&prompt, stopped));
            loop {
                tokio::select! {
                    biased;
                    result = &mut turn => break result,
                    () = cancel.cancelled(), if !is_over => {
                        is_over = true;
                        stop.send_replace(true);
                    }
                    event = member.next_event(), if !is_over => {
                        if let Some(event) = event {
                            has_news = true;
                            inbox.take_in(event);
                        } else {
                            is_over = true;
                        }
                        stop.send_replace(true);
                    }
                }
            }
        };

        // What the session does not have, the model has not seen.
        let is_unread = result.is_err()
            && coordinator.last_user_message_state() == UserMessageState::NotCommitted;
        if is_over || !has_news {
            if is_unread {
                inbox.put_back(mail);
            }
            return result;
        }
        if !is_unread {
            prompt.clear();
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
        let turn = Box::pin(run_turn(
            &scout,
            &inbox,
            &mut coordinator,
            "Count the files.".to_owned(),
            CancelSignal::never(),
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
}
