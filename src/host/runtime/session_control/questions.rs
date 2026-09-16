//! Questions a child asks its parent, the answers, and who holds the live
//! input for them.
use super::*;
use crate::host::runtime_services::child_questions;

pub(super) fn question_request(
    action: SessionAction,
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    params: &Map<String, Value>,
    lease: Option<&ExecutorLease>,
) -> Result<Value, RuntimeError> {
    if action == SessionAction::Ask {
        let lease = lease.ok_or_else(|| {
            RuntimeError::new("asking a question requires an active agent executor")
        })?;
        let text = child_field(params, "text")?;
        if lease.strict_filter {
            append_child_fact(
                dispatch,
                "blocked",
                &lease.session,
                &lease.session,
                serde_json::json!({"run": lease.run, "reason": "a strict filter needs a decision", "question": text}),
                None,
            )?;
            let item = state
                .active_agents
                .values()
                .find(|active| active.run == lease.run)
                .map(|active| active.claim.queue_item_id().clone())
                .ok_or_else(|| RuntimeError::new("the filter is no longer running"))?;
            let now = current_time_ms()?;
            dispatch.cancel_queue_item(
                &item,
                Some(&lease.session),
                Some("a strict filter needs a decision"),
                ansi_dispatch::CancellationIdentities::new(
                    runtime_identity(now),
                    runtime_identity(now),
                ),
            )?;
            cancel_turn_tree(dispatch, state, &item)?;
            return Err(RuntimeError::new(
                "a strict filter cannot ask for a decision",
            ));
        }
        let id = format!("question-{}", Uuid::new_v4());
        let question = serde_json::json!({
            "question_id": id, "text": text, "run": lease.run,
            "actor": format!("agent:{}", lease.session), "answer": null, "owner": null,
        });
        append_child_fact(
            dispatch,
            "question",
            &lease.session,
            &lease.session,
            question.clone(),
            Some(id.clone()),
        )?;
        set_executor_waiting(dispatch, state, &lease.token, &id, true)?;
        return Ok(question);
    }
    let session = match lease {
        Some(lease) if action == SessionAction::QuestionShow => lease.session.as_str(),
        Some(_) | None => child_field(params, "id")?,
    };
    let requested = params.get("question_id").and_then(Value::as_str);
    let view = question_view(dispatch, session, action, requested)?;
    if action == SessionAction::Questions {
        return Ok(view);
    }
    let mut question = view;
    let id = question["question_id"]
        .as_str()
        .expect("questions carry identities");
    if action == SessionAction::QuestionShow {
        if !question["answer"].is_null()
            && let Some(lease) = lease
        {
            set_executor_waiting(dispatch, state, &lease.token, id, false)?;
            question["ready"] = Value::Bool(resume_child_run(dispatch, state, &lease.run)?);
        }
        return Ok(question);
    }
    if action == SessionAction::ClaimInput {
        let owner = child_field(params, "owner")?;
        if question["owner"]["owner"] == owner {
            return Ok(question);
        }
        if !question["answer"].is_null() || input_owner_alive(&question["owner"]) {
            return Err(RuntimeError::new("another live client owns this question"));
        }
        let pid = params
            .get("pid")
            .and_then(Value::as_u64)
            .ok_or_else(|| RuntimeError::new("input ownership requires the client process"))?;
        let started = process_stamp(pid)
            .ok_or_else(|| RuntimeError::new("the input client is no longer alive"))?;
        let claim =
            serde_json::json!({"question_id": id, "owner": owner, "pid": pid, "started": started});
        append_child_fact(
            dispatch,
            "input_claimed",
            session,
            session,
            claim.clone(),
            None,
        )?;
        let mut question = question;
        question["owner"] = claim;
        return Ok(question);
    }
    if action != SessionAction::Answer {
        return Err(RuntimeError::new("unknown question operation"));
    }
    let text = params
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| RuntimeError::new("an answer requires text"))?;
    let actor = match lease {
        Some(lease) => {
            let children = state.children(dispatch)?;
            if !children
                .iter()
                .any(|child| child.session_id == session && child.parent_session == lease.session)
            {
                return Err(RuntimeError::new(
                    "an agent can answer only its direct children's questions",
                ));
            }
            format!("agent:{}", lease.session)
        }
        None => "human".to_owned(),
    };
    if !question["answer"].is_null() {
        if question["answer"]["text"] == text && question["answer"]["actor"] == actor {
            return Ok(question["answer"].clone());
        }
        return Err(RuntimeError::new("the question already has an answer"));
    }
    if input_owner_alive(&question["owner"])
        && params.get("owner") != question["owner"].get("owner")
    {
        return Err(RuntimeError::new(
            "another live client owns this question; foreground that client first",
        ));
    }
    let answer = serde_json::json!({"question_id": id, "text": text, "actor": actor, "owner": params.get("owner")});
    append_child_fact(
        dispatch,
        "answer",
        session,
        session,
        answer.clone(),
        Some(format!("answer:{id}")),
    )?;
    Ok(answer)
}

/// A session's questions, or the one question `requested` names, else the
/// oldest still pending.
pub(super) fn question_view(
    dispatch: &Dispatch,
    session: &str,
    action: SessionAction,
    requested: Option<&str>,
) -> Result<Value, RuntimeError> {
    let questions = child_questions(dispatch, session)?;
    if action == SessionAction::Questions {
        return Ok(serde_json::json!({"questions": questions}));
    }
    questions
        .into_iter()
        .find(|question| match requested {
            Some(id) => question["question_id"] == id,
            None => question["answer"].is_null() && question["closed"] != true,
        })
        .ok_or_else(|| RuntimeError::new("there is no matching pending question"))
}
