//! Receive disposable pasted-game reads through separate application capabilities.
use crate::application;
use crate::http_result::ViewResult;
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
static COMMAND: Semaphore = Semaphore::const_new(2);
static STATUS: Semaphore = Semaphore::const_new(4);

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

pub(crate) async fn command(
    State(app): State<application::ReviewCommand>,
    axum::extract::Path(action): axum::extract::Path<String>,
    request: Request,
) -> ViewResult {
    let start = Instant::now();
    let Ok(_slot) = COMMAND.try_acquire() else {
        return Ok(StatusCode::SERVICE_UNAVAILABLE.into_response());
    };
    match receive(request, start).await {
        Ok(input) => app.call(action, input, start.into_std()).await,
        Err(response) => Ok(response),
    }
}
pub(crate) async fn status(
    State(app): State<application::ReviewStatus>,
    request: Request,
) -> ViewResult {
    let Ok(_slot) = STATUS.try_acquire() else {
        return Ok(StatusCode::SERVICE_UNAVAILABLE.into_response());
    };
    match receive(request, Instant::now()).await {
        Ok(input) => app.call(input).await,
        Err(response) => Ok(response),
    }
}
