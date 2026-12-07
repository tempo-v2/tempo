//! Transport encoding of already-serialized JSON returned by an owned reader.
use axum::response::{IntoResponse, Response};

pub(crate) fn json_view(bytes: Vec<u8>) -> Response {
    ([(axum::http::header::CONTENT_TYPE, "application/json")], bytes).into_response()
}
