//! HTTP API 共用错误响应：统一 `{"detail": ...}` 形状与状态码。

use axum::http::StatusCode;
use axum::Json;
use serde_json::{json, Value};

pub(crate) type ApiError = (StatusCode, Json<Value>);

pub(crate) fn with_status(status: StatusCode, detail: impl Into<String>) -> ApiError {
    (status, Json(json!({"detail": detail.into()})))
}

pub(crate) fn bad_request(detail: impl Into<String>) -> ApiError {
    with_status(StatusCode::BAD_REQUEST, detail)
}

pub(crate) fn not_found(detail: impl Into<String>) -> ApiError {
    with_status(StatusCode::NOT_FOUND, detail)
}

pub(crate) fn internal(detail: impl Into<String>) -> ApiError {
    with_status(StatusCode::INTERNAL_SERVER_ERROR, detail)
}
