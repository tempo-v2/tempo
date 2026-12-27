//! Transport values only. The HTTP router renders rejections.
use axum::{Json, response::Response};
use serde_json::Value;

pub(crate) type ApiResult = std::result::Result<Json<Value>, ApiError>;

pub(crate) struct ApiError(pub(crate) anyhow::Error);
pub(crate) type ViewResult = std::result::Result<Response, ApiError>;
