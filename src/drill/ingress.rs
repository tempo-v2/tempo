use crate::{http_result::ApiError, optional_read};
use anyhow::Result;
use axum::{
    Json,
    extract::{FromRequest, Request},
};
use std::time::Instant;

// Acquire before the first body frame. SQL operations transfer the same permit
// to their physical worker, which retains it after caller cancellation.
pub(crate) struct Command<T> {
    pub(super) input: T,
    pub(super) admission: optional_read::Admission,
    pub(super) deadline: Instant,
}

impl<T: serde::de::DeserializeOwned + Send, S: Send + Sync> FromRequest<S> for Command<T> {
    type Rejection = ApiError;
    async fn from_request(request: Request, state: &S) -> Result<Self, ApiError> {
        Self::receive(request, state, optional_read::Reader::Drill).await
    }
}

impl<T: serde::de::DeserializeOwned + Send> Command<T> {
    pub(super) async fn receive<S: Send + Sync>(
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
