//! Turn execution and the commit/finish acknowledgements exchanged with the event pump.
use super::*;

/// Runs one prompt at a time from the inbox. With `diff_dir` (drivers without
/// `structured_diff`), snapshots that directory around each turn to tell what it changed.
pub(super) async fn run_turns(
    id: AgentId,
    session: Arc<dyn DriverSession>,
    inbox: Arc<Inbox>,
    control: mpsc::UnboundedSender<Control>,
    diff_dir: Option<PathBuf>,
    adopted: Option<MessageId>,
    notices: Arc<NoticeState>,
    store: Arc<dyn Store>,
) {
    // The turn a previous hub started goes on in the process taken over; it ends first.
    if let Some(message_id) = adopted {
        let result = match session.adopted_turn().await {
            Some(result) => result
                .map(|outcome| outcome.stop_reason)
                .map_err(|e| e.to_string()),
            None => Ok(StopReason::Interrupted),
        };
        let ended = matches!(&result, Ok(StopReason::EndTurn));
        notices.settle(store.as_ref(), id, message_id, ended).await;
        inbox.finish_turn();
        if !report_turn(&control, message_id, result, None).await {
            return;
        }
    }
    while let Some((message_id, prompt)) = next_turn(&inbox, &notices).await {
        let started = std::time::Instant::now();
        let base = match &diff_dir {
            Some(dir) => crate::snapshot::take(dir).await,
            None => None,
        };
        let (tx, committed) = tokio::sync::oneshot::channel();
        if control.send(Control::TurnStarted(message_id, tx)).is_err() {
            return;
        }
        let result = match committed.await {
            Err(_) => return,
            Ok(Err(error)) => Err(error),
            Ok(Ok(())) if inbox.is_closed() || inbox.cancelled.load(Ordering::Acquire) => {
                Ok(StopReason::Cancelled)
            }
            Ok(Ok(())) => match session.prompt_with(&prompt).await {
                Ok(outcome) => Ok(outcome.stop_reason),
                Err(CoreError::OutcomeUnknown(reason)) => {
                    tracing::warn!(%id,%message_id,%reason,"execution outcome unknown; no automatic replay");
                    Ok(StopReason::Interrupted)
                }
                Err(err) => Err(err.to_string()),
            },
        };
        tracing::debug!(%id,%message_id,elapsed_ms=started.elapsed().as_millis(),?result,"turn dispatch finished");
        let diff = match (&diff_dir, base) {
            (Some(dir), Some(base)) => match crate::snapshot::take(dir).await {
                Some(head) => crate::snapshot::diff(dir, &base, &head).await,
                None => None,
            },
            _ => None,
        };
        // Deleted only when the turn ends on its own. A failure or interrupt keeps the
        // rows and counts one failed automatic wake.
        let ended = matches!(&result, Ok(StopReason::EndTurn));
        notices.settle(store.as_ref(), id, message_id, ended).await;
        inbox.finish_turn();
        if !report_turn(&control, message_id, result, diff).await {
            return;
        }
    }
}

/// Hands a finished turn to the forwarder and waits until it has published it; `false`
/// when the forwarder is gone (so is the session).
///
/// The next prompt must not reach the session before this: the forwarder would still be
/// reading the last turn's output, and the transcript would file it under the new turn.
async fn report_turn(
    control: &mpsc::UnboundedSender<Control>,
    message_id: MessageId,
    result: Result<StopReason, String>,
    diff: Option<String>,
) -> bool {
    let (done, published) = tokio::sync::oneshot::channel();
    if control
        .send(Control::TurnFinished(message_id, result, diff, done))
        .is_err()
    {
        return false;
    }
    published.await.is_ok()
}

/// The next inbox message, marking its notice versions in flight in the same critical
/// section as the pop so a flush cannot queue them a second time.
async fn next_turn(inbox: &Inbox, notices: &NoticeState) -> Option<(MessageId, Prompt)> {
    loop {
        enum Step {
            Closed,
            Wait,
            Ready((MessageId, Prompt)),
        }
        let step = {
            let _interrupt = inbox.interrupt.lock().await;
            let _admit = inbox.admit.lock().await;
            let _turn = inbox.turn.lock().unwrap();
            if let Some(message) = inbox.pop_turn() {
                notices.mark_inflight(message.0);
                Step::Ready(message)
            } else if inbox.is_closed() {
                Step::Closed
            } else {
                Step::Wait
            }
        };
        match step {
            Step::Closed => return None,
            Step::Ready(message) => return Some(message),
            Step::Wait => inbox.wait_for_message().await,
        }
    }
}
