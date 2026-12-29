use super::{
    Action, Cursor, Filter, Move, Resume, Scope, Start, StartRequest,
    storage::{Advance, Begin, Recover, Source, Stop},
};
use crate::{http_result::ApiError, optional_read};
use anyhow::Result;
use axum::{
    Json,
    extract::{FromRequest, Request},
};
use axum::{extract::State, response::Response};
use std::time::Instant;

// Acquire before the first body frame. SQL operations transfer the same permit
// to their physical worker, which retains it after caller cancellation.
pub(crate) struct Command<T> {
    pub(super) input: T,
    pub(super) admission: optional_read::Admission,
    pub(super) deadline: Instant,
}

impl<T: serde::de::DeserializeOwned + Send> Command<T> {
    pub(crate) async fn receive<S: Send + Sync>(
        request: Request,
        state: &S,
        reader: optional_read::Reader,
    ) -> Result<Self, ApiError> {
        let deadline = Instant::now() + optional_read::DEADLINE;
        let admission = optional_read::Admission::new(reader, deadline).map_err(ApiError)?;
        let Json(input) =
            tokio::time::timeout_at(deadline.into(), Json::from_request(request, state))
                .await
                .map_err(|_| ApiError(optional_read::Unavailable.into()))?
                .map_err(|rejection| ApiError(rejection.into()))?;
        Ok(Self {
            input,
            admission,
            deadline,
        })
    }
}

pub(crate) async fn start(
    State(service): State<Begin>,
    Command {
        input, admission, ..
    }: Command<StartRequest>,
) -> Result<Response, ApiError> {
    if !matches!(input.color.as_str(), "white" | "black") {
        return Err(ApiError(anyhow::anyhow!("Invalid drill color")));
    }
    if input.repertoire_id.is_some() && input.repertoire_ids.is_some() {
        return Err(ApiError(anyhow::anyhow!("Send one repertoire filter")));
    }
    let ids = input
        .repertoire_ids
        .unwrap_or_else(|| input.repertoire_id.into_iter().collect());
    if (input.general && (input.dataset.is_none() || input.line.is_some()))
        || input
        .line
        .as_ref()
        .is_some_and(|line| input.dataset.is_none() || line.is_empty() || line.len() > 128)
        || input.dataset.as_ref().is_some_and(|dataset| {
            dataset.is_empty() || dataset.len() > 64 || (!input.general && (ids.len() != 1 || ids[0].len() > 128))
        })
    {
        return Err(ApiError(anyhow::anyhow!(
            "Selected recall requires a dataset and one repertoire"
        )));
    }
    let source = Start {
        session_id: input.session_id,
        color: input.color,
        scope: Scope::new(ids).map_err(ApiError)?,
        line: input.line,
        // Legacy general launches omitted both general and dataset.
        filterable: input.general || input.dataset.is_none(),
    };
    service
        .execute(admission, source, input.dataset)
        .await
        .map(crate::json_view::json_view)
        .map_err(ApiError)
}
async fn run(
    service: Advance,
    admission: optional_read::Admission,
    cursor: Cursor,
    action: Action,
) -> Result<Response, ApiError> {
    service
        .execute(admission, cursor, action)
        .await
        .map(crate::json_view::json_view)
        .map_err(ApiError)
}
pub(crate) async fn filter(
    State(s): State<Advance>,
    cmd: Command<Filter>,
) -> Result<Response, ApiError> {
    let scope = Scope::new(cmd.input.repertoire_ids).map_err(ApiError)?;
    run(s, cmd.admission, cmd.input.cursor, Action::Filter(scope)).await
}
pub(crate) async fn play(
    State(s): State<Advance>,
    cmd: Command<Move>,
) -> Result<Response, ApiError> {
    run(
        s,
        cmd.admission,
        cmd.input.cursor,
        Action::Move(cmd.input.uci),
    )
    .await
}
pub(crate) async fn reveal(
    State(s): State<Advance>,
    cmd: Command<Cursor>,
) -> Result<Response, ApiError> {
    run(s, cmd.admission, cmd.input, Action::Reveal).await
}
pub(crate) async fn restart(
    State(s): State<Advance>,
    cmd: Command<Cursor>,
) -> Result<Response, ApiError> {
    run(s, cmd.admission, cmd.input, Action::Restart).await
}
pub(crate) async fn continue_page(
    State(s): State<Advance>,
    cmd: Command<Cursor>,
) -> Result<Response, ApiError> {
    run(s, cmd.admission, cmd.input, Action::Continue).await
}
/// Read the existing session, including after a lost reply. Unlike Start,
/// this cannot allocate a new session or reset its issued route.
pub(crate) async fn resume(
    State(service): State<Recover>,
    cmd: Command<Resume>,
) -> Result<Response, ApiError> {
    service
        .execute(cmd.admission, cmd.input)
        .await
        .map(crate::json_view::json_view)
        .map_err(ApiError)
}

// Stop recovery addresses a disposable session, never its exercise. Do
// not allocate, extend the idle lifetime or open a database to return it.
pub(crate) async fn stop_cursor(
    State(service): State<Stop>,
    cmd: Command<Resume>,
) -> Result<Json<Cursor>, ApiError> {
    service
        .cursor(cmd.input, cmd.deadline)
        .map(Json)
        .map_err(ApiError)
}

pub(crate) async fn stop(
    State(s): State<Stop>,
    cmd: Command<Cursor>,
) -> Result<Json<serde_json::Value>, ApiError> {
    s.remove(&cmd.input, cmd.deadline).map_err(ApiError)?;
    Ok(Json(serde_json::json!({"stopped":true})))
}

pub(crate) struct Ranking(pub(crate) Command<super::position::Request>);

pub(crate) async fn resolve(
    State(source): State<Source>,
    Ranking(Command {
        input, admission, ..
    }): Ranking,
) -> Result<Response, ApiError> {
    source
        .execute(admission, input)
        .await
        .map(crate::json_view::json_view)
        .map_err(ApiError)
}
