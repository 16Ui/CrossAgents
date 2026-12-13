//! Transcript pages and lazily fetched tool and diff bodies.
use super::*;

/// Folds every stored event of `agent` up to now.
async fn fold_agent(
    state: &AppState,
    agent: AgentId,
    head: u64,
) -> Result<crate::transcript::Fold, AppError> {
    let mut fold = crate::transcript::Fold::default();
    while fold.last_seq < head {
        let page = state
            .store()
            .agent_events(agent, fold.last_seq, EVENT_PAGE)
            .await?;
        if page.is_empty() {
            break;
        }
        for event in &page {
            if event.seq > head {
                return Ok(fold);
            }
            fold.push(event);
        }
    }
    Ok(fold)
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct TranscriptQuery {
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    before: Option<MessageId>,
    #[serde(default)]
    slim: Option<bool>,
    #[serde(default)]
    include_active: bool,
}

/// Rebuilds the agent's conversation from its stored events.
/// Supports optional progressive pagination (`limit`, `before`) and `slim=true` (omits heavy tool
/// outputs/diffs so mobile clients open huge sessions in <1s and expand tools lazily).
pub(super) async fn transcript(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
    Query(query): Query<TranscriptQuery>,
) -> ApiResult<Json<Transcript>> {
    // Fence the session before reading mutable metadata. This cursor only covers this agent.
    let head = state.store().latest_event_seq().await?;
    let agent = state.store().get_agent(&AgentKey::parse(&key)).await?;
    let driver_kind = state.runtime.driver_kind(&agent).await;
    let slim = query.slim.unwrap_or(false);
    let paginated = query.limit.is_some() || query.before.is_some() || slim;
    let (fold, total_turns, has_more) = if paginated {
        let selection = crate::transcript::Selection::Page {
            limit: if query.include_active && query.before.is_none() {
                let depth=state.store().active_window(agent.id).await?;
                query.limit.map(|n|n.max(depth))
            }else{query.limit},
            before: query.before,
            slim,
        };
        let (fold, total, more) = match selection
            .read(state.store().as_ref(), agent.id, head)
            .await?
        {
            Some(page) => page,
            None => {
                let mut fold = fold_agent(&state, agent.id, head).await?;
                let (total, more) = fold.slice_turns(query.limit, query.before, slim);
                (fold, total, more)
            }
        };
        (fold, Some(total), Some(more))
    } else {
        (fold_agent(&state, agent.id, head).await?, None, None)
    };
    // The conversation's spend includes its recruits': nothing is spent out of sight.
    // Skip scanning recruits on `slim=true` progressive mobile requests to keep latency minimal.
    let conversation_cost_usd = if slim {
        fold.usage.as_ref().and_then(|u| u.cost_usd)
    } else {
        let mut costs = vec![fold.usage.as_ref().and_then(|u| u.cost_usd)];
        for recruit in state.store().list_agents().await? {
            if recruit.recruiter() == Some(agent.id)
                && let Some(Event {
                    kind: EventKind::AgentUsage { cost_usd, .. },
                    ..
                }) = state.store().latest_agent_usage(recruit.id).await?
            {
                costs.push(cost_usd);
            }
        }
        costs
            .iter()
            .any(Option::is_some)
            .then(|| costs.iter().flatten().sum())
    };
    let in_error = agent.status == crossagents_core::AgentStatus::Error;
    let error = in_error.then_some(fold.last_error).flatten();
    let exit = in_error.then_some(fold.last_exit).flatten();
    let capabilities = state.runtime.capabilities(&agent).await;
    // What the session does with messages, from the hub's inbox: one answer for "busy" and
    // "next" (docs/tasks/DELIVERY-AUDIT.md §8 P1-4).
    let delivery = state.runtime.delivery_state(&agent).await;
    Ok(Json(Transcript {
        agent,
        driver: driver_kind,
        capabilities,
        delivery,
        turns: fold.turns,
        usage: fold.usage,
        switches: fold.switches,
        conversation_cost_usd,
        error,
        exit,
        pending_reads: (!fold.read_early.is_empty()).then(|| fold.read_early.into_iter().collect()),
        last_seq: head,
        total_turns,
        has_more,
    }))
}

/// Full output & structured detail of a single tool call (lazy load for `slim=true` transcripts).
pub(super) async fn tool_call_detail(
    State(state): State<Arc<AppState>>,
    Path((key, tool_call_id)): Path<(String, String)>,
) -> ApiResult<Json<ToolCallDetailResponse>> {
    let agent = state.store().get_agent(&AgentKey::parse(&key)).await?;
    let head = state.store().latest_event_seq().await?;
    let mut fold = match crate::transcript::Selection::Tool(&tool_call_id)
        .read(state.store().as_ref(), agent.id, head)
        .await?
    {
        Some((fold, _, _)) => fold,
        None => fold_agent(&state, agent.id, head).await?,
    };
    let (output, detail) = fold.take_tool_call(&tool_call_id).ok_or_else(|| {
        AppError::new(
            StatusCode::NOT_FOUND,
            ErrorCode::NotFound,
            format!("tool call {tool_call_id} not found for {}", agent.name),
        )
    })?;
    Ok(Json(ToolCallDetailResponse {
        tool_call_id,
        output,
        detail,
    }))
}

/// What one turn changed, as a unified diff.
pub(super) async fn turn_diff(
    State(state): State<Arc<AppState>>,
    Path((key, message_id)): Path<(String, String)>,
) -> ApiResult<Json<TurnDiffResponse>> {
    let agent = state.store().get_agent(&AgentKey::parse(&key)).await?;
    let message_id: MessageId = message_id
        .parse()
        .map_err(|_| AppError::bad_request(format!("invalid message id: {message_id}")))?;
    let head = state.store().latest_event_seq().await?;
    let mut fold = match crate::transcript::Selection::Diff(message_id)
        .read(state.store().as_ref(), agent.id, head)
        .await?
    {
        Some((fold, _, _)) => fold,
        None => fold_agent(&state, agent.id, head).await?,
    };
    let not_found = || {
        AppError::new(
            StatusCode::NOT_FOUND,
            ErrorCode::NotFound,
            format!("turn {message_id} of {} changed nothing", agent.name),
        )
    };
    let stat = fold
        .turns
        .iter()
        .find(|t| t.message_id == message_id)
        .and_then(|t| t.diff.clone())
        .ok_or_else(not_found)?;
    let diff = fold.diffs.remove(&message_id).ok_or_else(not_found)?;
    Ok(Json(TurnDiffResponse {
        message_id,
        diff,
        stat,
    }))
}
