//! Bind Drill handlers to HTTP without exposing the application runtime.
use crate::{
    drill::{
        Service,
        ingress::{self, Command, Ranking},
    },
    http_result::ApiError,
    optional_read,
};
use axum::extract::{FromRequest, Request};
use axum::{Router, extract::DefaultBodyLimit, routing::post};

impl<T: serde::de::DeserializeOwned + Send, S: Send + Sync> FromRequest<S> for Command<T> {
    type Rejection = ApiError;
    async fn from_request(request: Request, state: &S) -> Result<Self, ApiError> {
        Self::receive(request, state, optional_read::Reader::Drill).await
    }
}

impl<S: Send + Sync> FromRequest<S> for Ranking {
    type Rejection = ApiError;
    async fn from_request(request: Request, state: &S) -> Result<Self, ApiError> {
        Command::receive(request, state, optional_read::Reader::DrillPosition)
            .await
            .map(Self)
    }
}

// Filter requests carry a list of IDs. Other commands retain their 1 KiB bound.
const FILTER_BODY_LIMIT: usize = 64 * 1024;

pub(super) fn routes() -> Router<Service> {
    Router::new()
        .route(
            "/api/drill/position",
            post(ingress::resolve).layer(DefaultBodyLimit::max(FILTER_BODY_LIMIT)),
        )
        .route(
            "/api/drill/start",
            post(ingress::start).layer(DefaultBodyLimit::max(FILTER_BODY_LIMIT)),
        )
        .route(
            "/api/drill/filter",
            post(ingress::filter).layer(DefaultBodyLimit::max(FILTER_BODY_LIMIT)),
        )
        .route(
            "/api/drill/move",
            post(ingress::play).layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            "/api/drill/reveal",
            post(ingress::reveal).layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            "/api/drill/restart",
            post(ingress::restart).layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            "/api/drill/continue",
            post(ingress::continue_page).layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            "/api/drill/stop-cursor",
            post(ingress::stop_cursor).layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            "/api/drill/resume",
            post(ingress::resume).layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            "/api/drill/stop",
            post(ingress::stop).layer(DefaultBodyLimit::max(1024)),
        )
}
