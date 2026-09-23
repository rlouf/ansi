//! Questions a child asks its parent, the answers, and who holds the live
//! input for them.
use super::*;
use crate::host::runtime_services::child_questions;

pub(super) fn question_request(
    request: &SessionRequest,
    dispatch: &mut Dispatch,
    state: &mut ActorState,
    lease: Option<&ExecutorLease>,
) -> Result<Value, RuntimeError> {
    if let SessionRequest::Ask { text } = request {
        let lease = lease.ok_or_else(|| {
            RuntimeError::new("asking a question requires an active agent executor")
        })?;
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
    let (session, requested) = match request {
        SessionRequest::QuestionShow { id, question_id } => (
            match lease {
                Some(lease) => lease.session.as_str(),
                None => required(id.as_deref(), "id")?,
            },
            question_id,
        ),
        SessionRequest::ClaimInput {
            id, question_id, ..
        }
        | SessionRequest::Answer {
            id, question_id, ..
        } => (id.as_str(), question_id),
        _other => return Err(RuntimeError::new("unknown question operation")),
    };
    let mut question = question_view(dispatch, session, false, requested.as_deref())?;
    let id = question["question_id"]
        .as_str()
        .expect("questions carry identities");
    if let SessionRequest::QuestionShow { .. } = request {
        if !question["answer"].is_null()
            && let Some(lease) = lease
        {
            set_executor_waiting(dispatch, state, &lease.token, id, false)?;
            question["ready"] = Value::Bool(resume_child_run(dispatch, state, &lease.run)?);
        }
        return Ok(question);
    }
    if let SessionRequest::ClaimInput { owner, pid, .. } = request {
        if question["owner"]["owner"] == owner.as_str() {
            return Ok(question);
        }
        if !question["answer"].is_null() || input_owner_alive(&question["owner"]) {
            return Err(RuntimeError::new("another live client owns this question"));
        }
        let pid =
            pid.ok_or_else(|| RuntimeError::new("input ownership requires the client process"))?;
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
    let SessionRequest::Answer { text, owner, .. } = request else {
        return Err(RuntimeError::new("unknown question operation"));
    };
    let text = text
        .as_deref()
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
        && owner.as_deref() != question["owner"].get("owner").and_then(Value::as_str)
    {
        return Err(RuntimeError::new(
            "another live client owns this question; foreground that client first",
        ));
    }
    let answer =
        serde_json::json!({"question_id": id, "text": text, "actor": actor, "owner": owner});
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

/// A session's questions when `all`, or else the one question `requested`
/// names, else the oldest still pending.
pub(super) fn question_view(
    dispatch: &Dispatch,
    session: &str,
    all: bool,
    requested: Option<&str>,
) -> Result<Value, RuntimeError> {
    let questions = child_questions(dispatch, session)?;
    if all {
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
