//! 保留上游错误事实与本地来源，敏感凭据不得进入运维正文

use gateway_core::{
    error::{
        ClientVisibleUpstreamError, ClientVisibleUpstreamResponse, GatewayError,
        OpaqueUpstreamValue, ProviderDiagnostic, ProviderError, ProviderErrorKind as Kind,
        RawUpstreamError,
    },
    upstream::{UpstreamFailureFields, UpstreamSendState},
};
use reqwest::{Response, StatusCode};
use serde_json::Value;
use std::time::{Duration, SystemTime};

const MAX_ERROR_BYTES: usize = 64 * 1024;
pub(crate) fn unsent(kind: Kind) -> ProviderError {
    ProviderError::new(kind, UpstreamSendState::NotSent)
}
pub(crate) fn sent(kind: Kind) -> ProviderError {
    ProviderError::new(kind, UpstreamSendState::Sent)
}
pub(super) fn network(error: reqwest::Error) -> ProviderError {
    let kind = if error.is_timeout() {
        Kind::Timeout
    } else {
        Kind::Transport
    };
    let state = if error.is_connect() {
        UpstreamSendState::NotSent
    } else {
        UpstreamSendState::Ambiguous
    };
    ProviderError::new(kind, state).with_source(error.without_url())
}
fn status_kind(status: StatusCode) -> Kind {
    match status {
        StatusCode::UNAUTHORIZED => Kind::Unauthorized,
        StatusCode::FORBIDDEN => Kind::PermissionDenied,
        StatusCode::TOO_MANY_REQUESTS => Kind::RateLimited,
        StatusCode::REQUEST_TIMEOUT | StatusCode::GATEWAY_TIMEOUT => Kind::Timeout,
        StatusCode::PAYLOAD_TOO_LARGE => Kind::MessageTooBig,
        s if s.is_server_error() => Kind::Unavailable,
        s if s.is_client_error() => Kind::InvalidRequest,
        _ => Kind::Protocol,
    }
}
pub(super) fn body_error(status: Option<u16>, body: &str, token: &str) -> ProviderError {
    parse_body_error(status, body, token, None, true, false)
}

pub(super) fn stream_body_error(
    status: Option<u16>,
    body: &str,
    token: &str,
    has_retry_after_header: bool,
    header_retry_after: Option<Duration>,
    allow_bare_429: bool,
) -> ProviderError {
    parse_body_error(
        status,
        body,
        token,
        header_retry_after,
        true,
        allow_bare_429 && !has_retry_after_header,
    )
}

fn parse_body_error(
    status: Option<u16>,
    body: &str,
    token: &str,
    header_retry_after: Option<Duration>,
    complete: bool,
    allow_bare_429: bool,
) -> ProviderError {
    let document = (complete && body.len() <= MAX_ERROR_BYTES)
        .then(|| serde_json::from_str::<Value>(body).ok())
        .flatten();
    let failure = document
        .as_ref()
        .and_then(google_error)
        .filter(|error| error.is_object());
    let info = failure.and_then(error_info);
    let status = status
        .filter(|code| (400..=599).contains(code))
        .or_else(|| failure.and_then(rpc_status))
        .or_else(|| status.filter(|code| (300..400).contains(code)));
    let mut kind = status
        .and_then(|code| StatusCode::from_u16(code).ok())
        .map_or(Kind::Unavailable, status_kind);
    match (status, info.and_then(|info| info["reason"].as_str())) {
        (Some(503), Some("MODEL_CAPACITY_EXHAUSTED")) => {
            kind = Kind::UpstreamCapacityUnavailable;
        }
        (
            Some(429),
            Some(
                "QUOTA_EXHAUSTED"
                | "QUOTA_ENDPOINT_EXHAUSTED"
                | "QUOTA_PRODUCT_EXHAUSTED"
                | "QUOTA_RECIPE_EXHAUSTED",
            ),
        ) => kind = Kind::QuotaExhausted,
        _ => {}
    }
    let fields = UpstreamFailureFields {
        status,
        code: None,
        error_type: None,
        message: None,
    };
    let mut error = sent(kind).with_upstream_failure_fields(fields);
    if let Some(status) = status {
        error = error.with_status(status);
    }
    let body_delay = failure.and_then(retry_info);
    let quota_delay = if kind == Kind::QuotaExhausted {
        info.and_then(quota_reset_after)
    } else if body_delay.is_none() {
        failure.and_then(legacy_quota_delay)
    } else {
        None
    };
    if let Some(delay) = header_retry_after.max(body_delay).max(quota_delay) {
        error = error.with_retry_after(delay);
    }
    let error = attach_body(error, body, token, complete, failure, info);
    if allow_bare_429
        && error
            .raw_upstream_error()
            .is_some_and(RawUpstreamError::is_complete)
        && matches_exact_bare_generic_429(&error, body)
    {
        error
            .with_retry_prohibited()
            .with_refusal_origin("upstream_bare_429")
    } else {
        error
    }
}

pub(crate) fn local_guard_429(retry_after: Duration) -> ProviderError {
    let body = serde_json::json!({
        "error": {
            "code": 429,
            "message": "Resource has been exhausted (local refusal guard active).",
            "status": "RESOURCE_EXHAUSTED"
        }
    })
    .to_string();
    // 本地护栏未接触上游：不得写入 upstream_status，客户端 429 由下方可见响应与 Kind 共同保证
    unsent(Kind::RateLimited)
        .with_retry_after(retry_after)
        .with_retry_prohibited()
        .with_refusal_origin("local_guard")
        .with_client_visible_upstream_response(ClientVisibleUpstreamResponse::new(
            429,
            Some(b"application/json".to_vec()),
            bytes::Bytes::from(body),
        ))
}

/// 本地内容级护栏签发的拒绝：未发送上游，不得计入账号反馈或冷却
pub(crate) fn is_local_guard_refusal(error: &ProviderError) -> bool {
    error.kind() == Kind::RateLimited
        && error.send_state() == UpstreamSendState::NotSent
        && error.refusal_origin() == Some("local_guard")
}

pub(crate) fn is_bare_generic_429(error: &ProviderError) -> bool {
    error.refusal_origin() == Some("upstream_bare_429")
        && error.retry_is_prohibited()
        && error.kind() == Kind::RateLimited
        && error.upstream_status() == Some(429)
}

const PLACEHOLDER_ONLY_EOF_STAGE: &str = "stream_prelude";
const PLACEHOLDER_ONLY_EOF_CODE: &str = "placeholder_only_eof";

pub(super) fn placeholder_only_eof(
    buffered_frames: usize,
    usage: Option<&gateway_core::metering::Usage>,
) -> ProviderError {
    let input = usage.and_then(|u| u.input_tokens).unwrap_or(0);
    let output = usage.and_then(|u| u.output_tokens).unwrap_or(0);
    let reasoning = usage.and_then(|u| u.reasoning_output_tokens).unwrap_or(0);
    let cached = usage.and_then(|u| u.cached_input_tokens).unwrap_or(0);
    let diagnostic = ProviderDiagnostic::new(format!(
        "Antigravity stream ended at EOF after {buffered_frames} placeholder frame(s) without deliverable content or finishReason (input_tokens={input}, cached_input_tokens={cached}, output_tokens={output}, reasoning_output_tokens={reasoning})."
    ))
    .with_classification(PLACEHOLDER_ONLY_EOF_STAGE, PLACEHOLDER_ONLY_EOF_CODE);
    sent(Kind::Protocol)
        .with_retry_prohibited()
        .with_diagnostic(diagnostic)
}

pub(crate) fn is_placeholder_only_eof(error: &ProviderError) -> bool {
    error.kind() == Kind::Protocol
        && error.diagnostic().and_then(ProviderDiagnostic::code) == Some(PLACEHOLDER_ONLY_EOF_CODE)
}

fn matches_exact_bare_generic_429(error: &ProviderError, body: &str) -> bool {
    if error.kind() != Kind::RateLimited
        || error.upstream_status() != Some(429)
        || error.retry_after().is_some()
    {
        return false;
    }
    let Ok(document) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    // 外层 Envelope 只允许 {"error": <obj>}（len 1）或 {"response": {"error": <obj>}}
    // （len 1 且 response len 1）；任何额外顶层/外层键（含 null 值）一律不视为纯 429
    let Some(document_obj) = document.as_object() else {
        return false;
    };
    if document_obj.len() != 1 {
        return false;
    }
    let err_value = if let Some(error) = document_obj.get("error") {
        Some(error)
    } else if let Some(response) = document_obj.get("response") {
        match response.as_object() {
            Some(response_obj) if response_obj.len() == 1 => response_obj.get("error"),
            _ => None,
        }
    } else {
        None
    };
    let Some(err_obj) = err_value.and_then(serde_json::Value::as_object) else {
        return false;
    };
    if err_obj.get("code").and_then(serde_json::Value::as_u64) != Some(429) {
        return false;
    }
    if err_obj.get("status").and_then(serde_json::Value::as_str) != Some("RESOURCE_EXHAUSTED") {
        return false;
    }
    if err_obj
        .get("message")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        != Some("Resource has been exhausted (e.g. check quota).")
    {
        return false;
    }
    for (key, value) in err_obj {
        match key.as_str() {
            "code" | "status" | "message" => {}
            "details" => {
                let empty =
                    value.is_null() || value.as_array().is_some_and(|items| items.is_empty());
                if !empty {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}
fn attach_body(
    mut error: ProviderError,
    body: &str,
    token: &str,
    complete: bool,
    failure: Option<&Value>,
    info: Option<&Value>,
) -> ProviderError {
    if !token.is_empty() && body.contains(token) {
        return error.redact_sensitive_context(body);
    }
    if body.is_empty() {
        return error;
    }
    if let Some(failure) = failure {
        let code = info
            .and_then(|info| info["reason"].as_str())
            .map(str::to_owned)
            .or_else(|| failure["code"].as_u64().map(|code| code.to_string()));
        let status = error.upstream_status();
        error = error.with_upstream_failure_fields(UpstreamFailureFields {
            status,
            code: code.clone(),
            error_type: failure["status"].as_str().map(str::to_owned),
            message: failure["message"].as_str().map(str::to_owned),
        });
        if let Some(code) = code {
            error = error.with_upstream_code(OpaqueUpstreamValue::new(code));
        }
    }
    let end = body.floor_char_boundary(MAX_ERROR_BYTES.min(body.len()));
    let text = if end < body.len() {
        format!("{}\n[truncated]", &body[..end])
    } else {
        body.to_owned()
    };
    let error = if error.upstream_status() == Some(400)
        && complete
        && end == body.len()
        && unsupported_tool_schema(body)
    {
        error.with_client_visible_upstream_error(ClientVisibleUpstreamError::new(
            "A Gemini tool parameter schema uses propertyNames, exclusiveMinimum, or exclusiveMaximum in an unsupported location.",
            Some("unsupported_tool_schema".to_owned()),
            None,
        ))
    } else {
        error
    };
    let raw = RawUpstreamError::new(text);
    error.with_raw_upstream_error(if complete && end == body.len() {
        raw
    } else {
        raw.incomplete()
    })
}

fn unsupported_tool_schema(body: &str) -> bool {
    let Ok(document) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    let Some(error) = google_error(&document) else {
        return false;
    };
    if error.get("status").and_then(Value::as_str) != Some("INVALID_ARGUMENT") {
        return false;
    }
    google_error_detail(error, "type.googleapis.com/google.rpc.BadRequest")
        .and_then(|detail| detail.get("fieldViolations"))
        .and_then(Value::as_array)
        .is_some_and(|violations| {
            violations.iter().any(|violation| {
                let Some(path) = violation.get("field").and_then(Value::as_str) else {
                    return false;
                };
                let Some(description) = violation.get("description").and_then(Value::as_str) else {
                    return false;
                };
                let Some(path_tail) = path.strip_prefix("request.tools[") else {
                    return false;
                };
                let Some((tool, declaration)) = path_tail.split_once("].function_declarations[")
                else {
                    return false;
                };
                let Some((declaration, schema)) = declaration.split_once("].parameters") else {
                    return false;
                };
                if [tool, declaration].iter().any(|index| {
                    index.is_empty() || !index.bytes().all(|byte| byte.is_ascii_digit())
                }) || (!schema.is_empty() && !schema.starts_with('.'))
                {
                    return false;
                }
                // 只识别 Google 报告的关键字与路径，响应不使用上游字符串
                description
                    .strip_prefix("Invalid JSON payload received. Unknown name \"")
                    .and_then(|rest| rest.split_once("\" at '"))
                    .is_some_and(|(name, rest)| {
                        matches!(
                            name,
                            "propertyNames" | "exclusiveMinimum" | "exclusiveMaximum"
                        ) && rest.strip_suffix("': Cannot find field.") == Some(path)
                    })
            })
        })
}

/// 连接测试只取 Google 的错误字段，验证链接和其他 metadata 留在受控详情中
pub(crate) fn connection_test_error(error: ProviderError, secrets: &[&str]) -> ProviderError {
    match client_error_details(&error, secrets) {
        Some(detail) => error.with_client_visible_upstream_error(detail),
        None => error,
    }
}

fn client_error_details(
    error: &ProviderError,
    secrets: &[&str],
) -> Option<ClientVisibleUpstreamError> {
    let document = error
        .raw_upstream_error()
        .filter(|raw| raw.is_complete())
        .and_then(|raw| serde_json::from_str::<Value>(raw.as_str()).ok())?;
    let failure = google_error(&document)?;
    let info = error_info(failure);
    let safe_text = |value: &Value| {
        value
            .as_str()
            .filter(|s| {
                !s.trim().is_empty()
                    && !s.contains("://")
                    && !secrets
                        .iter()
                        .any(|secret| !secret.is_empty() && s.contains(secret))
            })
            .map(str::to_owned)
    };
    let code = info.and_then(|detail| safe_text(&detail["reason"]));
    let error_type = safe_text(&failure["status"]);
    let message = info
        .and_then(|detail| safe_text(&detail["metadata"]["validation_error_message"]))
        .or_else(|| safe_text(&failure["message"]));
    if code.is_none() && error_type.is_none() && message.is_none() {
        return None;
    }
    let message =
        message.unwrap_or_else(|| GatewayError::from_provider(error).safe_message().to_owned());
    Some(ClientVisibleUpstreamError::new(message, code, error_type))
}

pub(super) fn google_error(document: &Value) -> Option<&Value> {
    document
        .get("error")
        .or_else(|| document.pointer("/response/error"))
}

fn error_info(error: &Value) -> Option<&Value> {
    error
        .get("details")?
        .as_array()?
        .iter()
        .filter(|detail| {
            detail["@type"] == "type.googleapis.com/google.rpc.ErrorInfo"
                && detail["reason"]
                    .as_str()
                    .is_some_and(|reason| !reason.is_empty())
        })
        .max_by_key(|detail| {
            let reason = detail["reason"].as_str().unwrap_or_default();
            match account_rejection_reason(reason) {
                Some(AccountRejection::Banned) => 4,
                Some(AccountRejection::VerificationRequired) => 3,
                None if request_rejection(reason) => 2,
                None => 1,
            }
        })
}

#[derive(Clone, Copy)]
pub(crate) enum AccountRejection {
    VerificationRequired,
    Banned,
}

pub(crate) fn account_rejection(error: &ProviderError) -> Option<AccountRejection> {
    if error.send_state() != UpstreamSendState::Sent || error.upstream_status() != Some(403) {
        return None;
    }
    account_rejection_reason(error.upstream_code()?.as_str())
}

fn account_rejection_reason(reason: &str) -> Option<AccountRejection> {
    match reason {
        "VALIDATION_REQUIRED" => Some(AccountRejection::VerificationRequired),
        "TOS_VIOLATION"
        | "WORKSPACE_TOS_VIOLATION_CONTACT_SUPPORT"
        | "ACCOUNT_SUSPENDED"
        | "ACCOUNT_DISABLED"
        | "USER_SUSPENDED"
        | "USER_DISABLED" => Some(AccountRejection::Banned),
        _ => None,
    }
}

pub(crate) fn is_request_rejection(error: &ProviderError) -> bool {
    error.upstream_status() == Some(403)
        && error
            .upstream_code()
            .is_some_and(|code| request_rejection(code.as_str()))
}

fn request_rejection(reason: &str) -> bool {
    matches!(
        reason,
        "AI_POLICY_REQUIRED"
            | "AI_POLICY_SOFT_BLOCK_BANNER"
            | "AI_POLICY_SOFT_BLOCK_CLI"
            | "UNSUPPORTED_CLIENT"
    )
}

fn rpc_status(error: &Value) -> Option<u16> {
    let code = error["code"].as_u64();
    if let Some(code @ 400..=599) = code {
        return u16::try_from(code).ok();
    }
    match error["status"].as_str() {
        Some("INVALID_ARGUMENT" | "FAILED_PRECONDITION" | "OUT_OF_RANGE") => Some(400),
        Some("UNAUTHENTICATED") => Some(401),
        Some("PERMISSION_DENIED") => Some(403),
        Some("NOT_FOUND") => Some(404),
        Some("ALREADY_EXISTS" | "ABORTED") => Some(409),
        Some("RESOURCE_EXHAUSTED") => Some(429),
        Some("CANCELLED") => Some(499),
        Some("UNKNOWN" | "INTERNAL" | "DATA_LOSS") => Some(500),
        Some("UNIMPLEMENTED") => Some(501),
        Some("UNAVAILABLE") => Some(503),
        Some("DEADLINE_EXCEEDED") => Some(504),
        _ => match code {
            Some(1) => Some(499),
            Some(2 | 13 | 15) => Some(500),
            Some(3 | 9 | 11) => Some(400),
            Some(4) => Some(504),
            Some(5) => Some(404),
            Some(6 | 10) => Some(409),
            Some(7) => Some(403),
            Some(8) => Some(429),
            Some(12) => Some(501),
            Some(14) => Some(503),
            Some(16) => Some(401),
            _ => None,
        },
    }
}

/// 模型客户端只收到协议字段，账号验证链接和其他 metadata 留在受控诊断中
pub(crate) fn client_error(
    error: ProviderError,
    secrets: &[&str],
    native: bool,
    account_access_failure: bool,
    client_output_started: bool,
) -> ProviderError {
    let details = client_error_details(&error, secrets);
    let error = if !account_access_failure && error.client_visible_upstream_error().is_none() {
        match details.as_ref() {
            Some(detail) => error.with_client_visible_upstream_error(detail.clone()),
            None => error,
        }
    } else {
        error
    };
    let Some(status) = error
        .upstream_status()
        .filter(|status| (400..=599).contains(status))
    else {
        return error;
    };
    let gateway = GatewayError::from_provider(&error);
    let detail = error.client_visible_upstream_error().or(details.as_ref());
    // 账号访问失败使用 Core 解析出的静态文案，与换号耗尽后的兜底响应一致
    let message = if account_access_failure {
        gateway.safe_message()
    } else {
        detail.map_or(gateway.safe_message(), ClientVisibleUpstreamError::message)
    };
    let code = detail.and_then(ClientVisibleUpstreamError::code);
    let body = if native {
        let rpc = match status {
            400 | 413 | 422 => "INVALID_ARGUMENT",
            401 => "UNAUTHENTICATED",
            403 => "PERMISSION_DENIED",
            404 => "NOT_FOUND",
            408 | 504 => "DEADLINE_EXCEEDED",
            409 => "ABORTED",
            429 => "RESOURCE_EXHAUSTED",
            499 => "CANCELLED",
            501 => "UNIMPLEMENTED",
            502 | 503 => "UNAVAILABLE",
            _ => "INTERNAL",
        };
        let mut body = serde_json::json!({"error":{"code":status,"status":rpc,"message":message}});
        if let Some(kind) = detail.and_then(ClientVisibleUpstreamError::error_type) {
            body["error"]["status"] = Value::String(kind.into());
        }
        if let Some(code) = code {
            body["error"]["details"] = serde_json::json!([{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":code}]);
        }
        if let Some(delay) = error.retry_after() {
            let detail = serde_json::json!({"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":format!("{}.{:09}s", delay.as_secs(), delay.subsec_nanos())});
            let details = body["error"].as_object_mut().and_then(|error| {
                error
                    .entry("details")
                    .or_insert_with(|| serde_json::json!([]))
                    .as_array_mut()
            });
            if let Some(details) = details {
                details.push(detail);
            }
        }
        body
    } else {
        serde_json::json!({"error":{"message":message,"type":detail.and_then(ClientVisibleUpstreamError::error_type).unwrap_or("upstream_error"),"code":code}})
    };
    // 下游尚未提交时按健康合同返回 502，已提交时由 Core 交付原生终止帧
    let (http_status, http_body) = if account_access_failure {
        let body = if native {
            serde_json::json!({"error":{"code":502,"status":"UNAVAILABLE","message":message}})
        } else {
            serde_json::json!({"error":{"type":"server_error","code":"upstream_unavailable","message":message}})
        };
        (502, body.to_string())
    } else {
        (status, body.to_string())
    };
    let mut response = ClientVisibleUpstreamResponse::new(
        http_status,
        Some(b"application/json".to_vec()),
        http_body.into(),
    );
    if let Some(delay) = error.retry_after() {
        let seconds = delay
            .as_secs()
            .saturating_add(u64::from(delay.subsec_nanos() != 0));
        response = response.with_headers(vec![gateway_core::event::ProviderResponseHeader::new(
            "retry-after",
            seconds.to_string().into(),
        )]);
    }
    let error = error.with_client_visible_upstream_response(response);
    if native
        && (!account_access_failure || client_output_started)
        && let Ok(wire) = gateway_core::event::ProtocolWireEvent::json(
            gateway_protocol::genai::GENAI_PROTOCOL,
            None,
            body,
        )
    {
        return error
            .with_atomic_client_events(vec![gateway_core::event::ProviderEvent::wire(wire)]);
    }
    error
}

fn google_error_detail<'a>(error: &'a Value, kind: &str) -> Option<&'a Value> {
    error
        .get("details")?
        .as_array()?
        .iter()
        .find(|detail| detail["@type"] == kind)
}

const MAX_QUOTA_RESET_COOLDOWN: Duration = Duration::from_secs(300);

fn retry_info(failure: &Value) -> Option<Duration> {
    let detail = google_error_detail(failure, "type.googleapis.com/google.rpc.RetryInfo")?;
    let delay = detail.get("retryDelay")?.as_str()?.strip_suffix('s')?;
    let (seconds, fraction) = delay.split_once('.').unwrap_or((delay, ""));
    if seconds.is_empty()
        || !seconds.bytes().all(|byte| byte.is_ascii_digit())
        || fraction.len() > 9
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let nanos = if fraction.is_empty() {
        0
    } else {
        fraction
            .parse::<u32>()
            .ok()?
            .checked_mul(10_u32.pow(9 - u32::try_from(fraction.len()).ok()?))?
    };
    Some(Duration::new(seconds.parse().ok()?, nanos))
}

fn legacy_quota_delay(failure: &Value) -> Option<Duration> {
    let detail = google_error_detail(failure, "type.googleapis.com/google.rpc.ErrorInfo")?;
    let metadata = &detail["metadata"];
    let delay = metadata["quotaResetDelay"]
        .as_str()
        .and_then(parse_go_duration)
        .filter(|delay| !delay.is_zero())
        .or_else(|| {
            metadata["quotaResetTimeStamp"]
                .as_str()
                .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
                .and_then(|reset| {
                    SystemTime::from(reset)
                        .duration_since(SystemTime::now())
                        .ok()
                })
                .filter(|delay| !delay.is_zero())
        })?;
    Some(delay.min(MAX_QUOTA_RESET_COOLDOWN))
}

/// Cloud Code 在 ErrorInfo 中给出 RFC3339 重置时刻或带时分秒单位的延迟
fn quota_reset_after(info: &Value) -> Option<Duration> {
    let metadata = &info["metadata"];
    let reset = metadata["quotaResetTimeStamp"]
        .as_str()
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        .map(|reset| {
            SystemTime::from(reset)
                .duration_since(SystemTime::now())
                .unwrap_or_default()
        });
    reset.max(
        metadata["quotaResetDelay"]
            .as_str()
            .and_then(parse_go_duration),
    )
}

fn parse_go_duration(raw: &str) -> Option<Duration> {
    let mut rest = raw.trim();
    if rest.is_empty() || rest.starts_with('-') {
        return None;
    }
    let mut total_nanos: u128 = 0;
    while !rest.is_empty() {
        let num_end = rest
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(rest.len());
        if num_end == 0 {
            return None;
        }
        let (num_str, after_num) = rest.split_at(num_end);
        let unit_end = after_num
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(after_num.len());
        let (unit, next) = after_num.split_at(unit_end);
        let factor_nanos: u128 = match unit {
            "h" => 3_600_000_000_000,
            "m" => 60_000_000_000,
            "s" => 1_000_000_000,
            "ms" => 1_000_000,
            "us" | "µs" => 1_000,
            "ns" => 1,
            _ => return None,
        };
        let (int_part, frac_part) = num_str.split_once('.').unwrap_or((num_str, ""));
        if int_part.is_empty() && frac_part.is_empty() {
            return None;
        }
        let whole: u128 = if int_part.is_empty() {
            0
        } else {
            int_part.parse().ok()?
        };
        total_nanos = total_nanos.checked_add(whole.checked_mul(factor_nanos)?)?;
        if !frac_part.is_empty() {
            let frac_val: u128 = frac_part.parse().ok()?;
            let denom = 10_u128.checked_pow(u32::try_from(frac_part.len()).ok()?)?;
            total_nanos = total_nanos.checked_add(frac_val.checked_mul(factor_nanos)? / denom)?;
        }
        rest = next;
    }
    let secs = u64::try_from(total_nanos / 1_000_000_000).ok()?;
    let nanos = u32::try_from(total_nanos % 1_000_000_000).ok()?;
    Some(Duration::new(secs, nanos))
}

pub(super) fn parse_retry_after_header(
    headers: &reqwest::header::HeaderMap,
) -> (bool, Option<Duration>) {
    let present = headers.contains_key(reqwest::header::RETRY_AFTER);
    let parsed = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(retry_after);
    (present, parsed)
}

fn retry_after(value: &str) -> Option<Duration> {
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let until: SystemTime = chrono::DateTime::parse_from_rfc2822(value).ok()?.into();
    Some(until.duration_since(SystemTime::now()).unwrap_or_default())
}
pub(super) async fn successful(
    mut response: Response,
    token: &str,
) -> Result<Response, ProviderError> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let (has_retry_after_header, retry_after) = parse_retry_after_header(response.headers());
    let mut body = Vec::new();
    let mut truncated = false;
    let read = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(chunk) = response.chunk().await? {
            let remaining = MAX_ERROR_BYTES.saturating_sub(body.len());
            body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
            if chunk.len() > remaining {
                truncated = true;
                break;
            }
        }
        Ok::<_, reqwest::Error>(())
    })
    .await;
    let body_complete = matches!(read, Ok(Ok(()))) && !truncated;
    let complete = body_complete && std::str::from_utf8(&body).is_ok();
    let text = String::from_utf8_lossy(&body);
    let mut error = parse_body_error(
        Some(status.as_u16()),
        if truncated { "" } else { &text },
        token,
        retry_after,
        complete,
        !has_retry_after_header,
    );
    match read {
        Ok(Ok(())) => {}
        Ok(Err(source)) => error = error.with_source(source.without_url()),
        Err(source) => error = error.with_source(source),
    }
    if truncated {
        return Err(error.redact_sensitive_context(&text));
    }
    Err(error)
}
