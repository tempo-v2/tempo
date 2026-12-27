//! Receive disposable pasted-game reads through separate application capabilities.
use crate::{ViewResult, application, paste_engine::Input};
use axum::{
    Json,
    extract::{FromRequest, Request, State},
    http::StatusCode,
    response::IntoResponse,
};
use tokio::{
    sync::Semaphore,
    time::{Duration, Instant, timeout_at},
};

static PREVIEW: Semaphore = Semaphore::const_new(1);

pub(crate) async fn preview(
    State(app): State<application::PastePreview>,
    request: Request,
) -> ViewResult {
    let Ok(_slot) = PREVIEW.try_acquire() else {
        return Ok(StatusCode::SERVICE_UNAVAILABLE.into_response());
    };
    let deadline = Instant::now() + Duration::from_secs(1);
    match timeout_at(deadline, Json::<crate::paste_book::Input>::from_request(request, &())).await {
        Ok(Ok(Json(input))) => app.call(input).await,
        Ok(Err(error)) => Ok(error.into_response()),
        Err(_) => Ok(StatusCode::REQUEST_TIMEOUT.into_response()),
    }
}

static SLOT: Semaphore = Semaphore::const_new(1);

pub(crate) async fn evaluate(
    State(app): State<application::PasteEvaluation>,
    request: Request,
) -> ViewResult {
    let start = Instant::now();
    let Ok(_slot) = SLOT.try_acquire() else {
        return Ok(StatusCode::SERVICE_UNAVAILABLE.into_response());
    };
    let input = match timeout_at(
        start + Duration::from_secs(1),
        Json::<Input>::from_request(request, &()),
    )
    .await
    {
        Ok(Ok(Json(input))) => input,
        Ok(Err(error)) => return Ok(error.into_response()),
        Err(_) => return Ok(StatusCode::REQUEST_TIMEOUT.into_response()),
    };
    let Some(budget) = input.budget() else {
        return Ok(StatusCode::UNPROCESSABLE_ENTITY.into_response());
    };
    app.call(input, start + budget).await
}
