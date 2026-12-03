//! 保留上游错误事实与本地来源，敏感凭据不得进入运维正文

use gateway_core::{
    error::{
        ClientVisibleUpstreamError, GatewayError, ProviderDiagnostic, ProviderError,
        ProviderErrorKind as Kind, RawUpstreamError,
    },
    upstream::UpstreamSendState,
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
pub(super) fn body_error(
    status: Option<u16>,
    body: &str,
    token: &str,
    has_retry_after_header: bool,
    header_retry_after: Option<Duration>,
    allow_in_stream_bare_429: bool,
) -> ProviderError {
    let status = status.and_then(|code| StatusCode::from_u16(code).ok());
    let mut error = sent(status.map_or(Kind::Unavailable, status_kind));
    if let Some(status) = status {
        error = error.with_status(status.as_u16());
    }
    if let Some(delay) = header_retry_after {
        error = error.with_retry_after(delay);
    }
    let redacted = !token.is_empty() && body.contains(token);
    let error = attach_body(error, body, token, true);
    if allow_in_stream_bare_429
        && !has_retry_after_header
        && !redacted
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
    let mut error = unsent(Kind::RateLimited)
        .with_retry_after(retry_after)
        .with_retry_prohibited()
        .with_refusal_origin("local_guard");
    error = error.with_client_visible_upstream_response(
        gateway_core::error::ClientVisibleUpstreamResponse::new(
            429,
            Some(b"application/json".to_vec()),
            bytes::Bytes::from(body),
        ),
    );
    error
}

/// 本地内容级护栏签发的拒绝：未发送上游，不得计入账号反馈或冷却
pub(crate) fn is_local_guard_refusal(error: &ProviderError) -> bool {
    error.kind() == Kind::RateLimited
        && error.send_state() == UpstreamSendState::NotSent
        && error.refusal_origin() == Some("local_guard")
}

pub(crate) fn is_bare_generic_429(error: &ProviderError) -> bool {
    error.retry_is_prohibited()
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
fn attach_body(error: ProviderError, body: &str, token: &str, complete: bool) -> ProviderError {
    let error = if let Some(delay) = retry_info(body) {
        let delay = error
            .retry_after()
            .map_or(delay, |header| header.max(delay));
        error.with_retry_after(delay)
    } else {
        error
    };
    if !token.is_empty() && body.contains(token) {
        return error.redact_sensitive_context(body);
    }
    if body.is_empty() {
        return error;
    }
    let end = body.floor_char_boundary(MAX_ERROR_BYTES.min(body.len()));
    let text = if end < body.len() {
        format!("{}\n[truncated]", &body[..end])
    } else {
        body.to_owned()
    };
    let error = if error.upstream_status() == Some(400)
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
pub(crate) fn connection_test_error(error: ProviderError, token: &str) -> ProviderError {
    let Some(document) = error
        .raw_upstream_error()
        .and_then(|raw| serde_json::from_str::<Value>(raw.as_str()).ok())
    else {
        return error;
    };
    let Some(failure) = google_error(&document) else {
        return error;
    };
    let info = google_error_detail(failure, "type.googleapis.com/google.rpc.ErrorInfo");
    let safe_text = |value: &Value| {
        value
            .as_str()
            .filter(|s| {
                !s.trim().is_empty()
                    && !s.contains("://")
                    && (token.is_empty() || !s.contains(token))
            })
            .map(str::to_owned)
    };
    let code = info.and_then(|detail| safe_text(&detail["reason"]));
    let error_type = safe_text(&failure["status"]);
    let message = info
        .and_then(|detail| safe_text(&detail["metadata"]["validation_error_message"]))
        .or_else(|| safe_text(&failure["message"]));
    if code.is_none() && error_type.is_none() && message.is_none() {
        return error;
    }
    let message = message.unwrap_or_else(|| {
        GatewayError::from_provider(&error)
            .safe_message()
            .to_owned()
    });
    error.with_client_visible_upstream_error(ClientVisibleUpstreamError::new(
        message, code, error_type,
    ))
}

pub(super) fn google_error(document: &Value) -> Option<&Value> {
    document
        .get("error")
        .or_else(|| document.pointer("/response/error"))
}

fn google_error_detail<'a>(error: &'a Value, kind: &str) -> Option<&'a Value> {
    error
        .get("details")?
        .as_array()?
        .iter()
        .find(|detail| detail["@type"] == kind)
}

const MAX_QUOTA_RESET_COOLDOWN: Duration = Duration::from_secs(300);

fn retry_info(body: &str) -> Option<Duration> {
    let document: Value = serde_json::from_str(body).ok()?;
    let error = google_error(&document)?;
    if let Some(delay) = google_error_detail(error, "type.googleapis.com/google.rpc.RetryInfo")
        .and_then(|detail| detail.get("retryDelay"))
        .and_then(Value::as_str)
        .and_then(parse_google_seconds)
    {
        return Some(delay);
    }
    let metadata = google_error_detail(error, "type.googleapis.com/google.rpc.ErrorInfo")
        .and_then(|detail| detail.get("metadata"))?;
    if let Some(delay) = metadata
        .get("quotaResetDelay")
        .and_then(Value::as_str)
        .and_then(parse_go_duration)
    {
        return Some(delay.min(MAX_QUOTA_RESET_COOLDOWN));
    }
    if let Some(ts) = metadata
        .get("quotaResetTimeStamp")
        .and_then(Value::as_str)
        .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
    {
        let until: SystemTime = ts.into();
        if let Ok(delay) = until.duration_since(SystemTime::now())
            && !delay.is_zero()
        {
            return Some(delay.min(MAX_QUOTA_RESET_COOLDOWN));
        }
    }
    None
}

fn parse_google_seconds(raw: &str) -> Option<Duration> {
    let delay = raw.strip_suffix('s')?;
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
    let duration = Duration::new(secs, nanos);
    (!duration.is_zero()).then_some(duration)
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
    let mut error = sent(status_kind(status)).with_status(status.as_u16());
    if let Some(delay) = retry_after {
        error = error.with_retry_after(delay);
    }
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
    match read {
        Ok(Ok(())) => {}
        Ok(Err(source)) => error = error.with_source(source.without_url()),
        Err(source) => error = error.with_source(source),
    }
    let strict_utf8 = if body_complete {
        std::str::from_utf8(&body).ok()
    } else {
        None
    };
    let text = String::from_utf8_lossy(&body).into_owned();
    if truncated {
        return Err(error.redact_sensitive_context(&text));
    }
    let redacted = !token.is_empty() && text.contains(token);
    let error = attach_body(error, &text, token, strict_utf8.is_some());
    if !has_retry_after_header
        && !redacted
        && strict_utf8.is_some_and(|raw| matches_exact_bare_generic_429(&error, raw))
    {
        Err(error
            .with_retry_prohibited()
            .with_refusal_origin("upstream_bare_429"))
    } else {
        Err(error)
    }
}
