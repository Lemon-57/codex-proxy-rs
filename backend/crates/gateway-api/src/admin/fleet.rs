//! 账号运维模块统一管理入口的 HTTP 转交与响应封装

use crate::SessionState;

use axum::{
    Router,
    body::to_bytes,
    extract::{Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::any,
};
use gateway_admin::ports::fleet::{FleetFailure, FleetRequest};

use super::{AdminAuth, AdminEnvelope, AdminErrorBody, AdminErrorCode, AdminResponse};

const MAXIMUM_BODY_BYTES: usize = 4 * 1024 * 1024;

pub fn router<S>() -> Router<S>
where
    S: SessionState + Clone + Send + Sync + 'static,
{
    Router::new().route("/api/admin/fleet/{*path}", any(handle::<S>))
}

async fn handle<S>(_: AdminAuth, State(state): State<S>, request: Request) -> Response
where
    S: SessionState + Send + Sync,
{
    let method = request.method().as_str().to_owned();
    let path = request
        .uri()
        .path()
        .strip_prefix("/api/admin/fleet/")
        .unwrap_or_default()
        .trim_start_matches('/')
        .to_owned();
    let query = request.uri().query().unwrap_or_default().to_owned();
    let body = match to_bytes(request.into_body(), MAXIMUM_BODY_BYTES).await {
        Ok(body) => body.to_vec(),
        Err(_) => {
            return error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                AdminErrorCode::BAD_REQUEST,
                "账号运维请求正文过大或无法读取",
            );
        }
    };
    let Some(fleet) = state.admin_services().fleet() else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            AdminErrorCode::SERVICE_UNAVAILABLE,
            "账号运维模块未启用",
        );
    };
    match fleet
        .handle(FleetRequest {
            method,
            path,
            query,
            body,
        })
        .await
    {
        Ok(data) => AdminResponse::new(StatusCode::OK, AdminEnvelope::ok(data)).into_response(),
        Err(failure) => failure_response(failure),
    }
}

fn failure_response(failure: FleetFailure) -> Response {
    let status = StatusCode::from_u16(failure.status)
        .ok()
        .filter(|status| status.is_client_error() || status.is_server_error())
        .unwrap_or(StatusCode::BAD_REQUEST);
    // 管理员鉴权在进入模块之前已经完成，模块返回的 401 只可能来自账号上游；
    // 原样返回会被管理端当成登录失效
    let status = if status == StatusCode::UNAUTHORIZED {
        StatusCode::BAD_GATEWAY
    } else {
        status
    };
    error_response(status, error_code(status), failure.message)
}

/// 只选用管理端会原样展示后端说明的错误码，保证操作员看到模块给出的中文原因
fn error_code(status: StatusCode) -> AdminErrorCode {
    match status.as_u16() {
        404 => AdminErrorCode::NOT_FOUND,
        409 => AdminErrorCode::CONFLICT,
        429 => AdminErrorCode::RATE_LIMITED,
        400..=499 => AdminErrorCode::BAD_REQUEST,
        503 => AdminErrorCode::SERVICE_UNAVAILABLE,
        _ => AdminErrorCode::BAD_GATEWAY,
    }
}

fn error_response(
    status: StatusCode,
    code: AdminErrorCode,
    message: impl Into<String>,
) -> Response {
    // FleetFailure 允许动态状态码与文案，现有 AdminError 构造器无法同时保留两者
    (status, axum::Json(AdminErrorBody::new(code, message))).into_response()
}
