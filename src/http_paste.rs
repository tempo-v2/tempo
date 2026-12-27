//! Receive disposable pasted-game reads through separate application capabilities.
use crate::http_result::ViewResult;
use crate::{application, paste_engine::Input};
use axum::{
    Json,
    extract::{FromRequest, Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use tokio::{
    sync::Semaphore,
    time::{Duration, Instant, timeout_at},
};

static PREVIEW: Semaphore = Semaphore::const_new(1);
static EVALUATION: Semaphore = Semaphore::const_new(1);

async fn receive<T: serde::de::DeserializeOwned>(
    request: Request,
    start: Instant,
) -> Result<T, Response> {
    let until = start + Duration::from_secs(1);
    // Tokio may poll a buffered body before its expired timer. A ready
    // extraction, including a JSON rejection, must still be timely.
    match timeout_at(until, Json::<T>::from_request(request, &())).await {
        Ok(result) if Instant::now() < until => result
            .map(|Json(input)| input)
            .map_err(IntoResponse::into_response),
        _ => Err(StatusCode::REQUEST_TIMEOUT.into_response()),
    }
}

pub(crate) async fn preview(
    State(app): State<application::PastePreview>,
    request: Request,
) -> ViewResult {
    let start = Instant::now();
    let Ok(_slot) = PREVIEW.try_acquire() else {
        return Ok(StatusCode::SERVICE_UNAVAILABLE.into_response());
    };
    match receive(request, start).await {
        Ok(input) => app.call(input, start.into_std()).await,
        Err(response) => Ok(response),
    }
}

pub(crate) async fn evaluate(
    State(app): State<application::PasteEvaluation>,
    request: Request,
) -> ViewResult {
    let start = Instant::now();
    let Ok(_slot) = EVALUATION.try_acquire() else {
        return Ok(StatusCode::SERVICE_UNAVAILABLE.into_response());
    };
    let input = match receive::<Input>(request, start).await {
        Ok(input) => input,
        Err(response) => return Ok(response),
    };
    let Some(budget) = input.budget() else {
        return Ok(StatusCode::UNPROCESSABLE_ENTITY.into_response());
    };
    app.call(input, start + budget).await
}
