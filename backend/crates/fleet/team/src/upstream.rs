//! ChatGPT 与 OpenAI 上游的 HTTP 调用、响应归一化与令牌刷新
//!
//! 对应原实现：
//! - `server/index.mjs:1518` `bearer`
//! - `server/index.mjs:1520-1536` `chatGptHeaders`
//! - `server/index.mjs:1538-1546` `fetchChatGptResponse`
//! - `server/index.mjs:1548-1572` `fetchChatGptJson`
//! - `server/index.mjs:1574-1585` `readWindow`
//! - `server/index.mjs:1587-1605` `quotaFromExtra`
//! - `server/index.mjs:1607-1623` `quotaSnapshotFromInput`
//! - `server/index.mjs:1857-1870` `probeUsage`
//! - `server/index.mjs:1872-1901` `probeAccountLiveness`
//! - `server/index.mjs:1903-1915` `explicitAccountBanMessage`
//! - `server/index.mjs:1942-1963` `normalizeSubscription`
//! - `server/index.mjs:1965-1983` `normalizeMember`
//! - `server/index.mjs:1985-1987` `memberIsActive`
//! - `server/index.mjs:1989-1994` `memberIsOwner`
//! - `server/index.mjs:2043-2063` `queryWorkspaceMembersPage`（已拆出 `withTeamManager` 令牌轮换）
//! - `server/index.mjs:2065-2084` `queryAllWorkspaceMembers`（已拆出 `withTeamManager` 令牌轮换）
//! - `server/index.mjs:2086-2102` `queryWorkspaceSubscription`
//! - `server/openai-auth.mjs` 全部（JWT 声明解析、认证失败判定、刷新令牌、令牌端点）
//!
//! `fetchChatGptResponse` 原返回 `Response`；这里宿主已把响应完整读入内存，因此返回与
//! `fetchChatGptJson` 相同的 `{ok,status,payload,message,errorCode,location,latencyMs}` 结果对象。
//! 不跟随重定向，也不做 Cloudflare 浏览器回退：原实现会触发浏览器回退的挑战页直接按失败返回。

use std::collections::HashSet;
use std::time::Duration;

use base64::Engine as _;
use gateway_fleet_kit::{ErrorCode, Fault, HttpCall, HttpReply, HttpRoute};
use serde_json::Value;

use crate::{core::Ctx, json, rs};

pub(crate) const CHATGPT_BASE_URL: &str = "https://chatgpt.com";
pub(crate) const OPENAI_OAUTH_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

const DEFAULT_TIMEOUT_MS: u64 = 15_000;
const LIVENESS_TIMEOUT_MS: u64 = 45_000;
const MAXIMUM_TIMEOUT_MS: f64 = 120_000.0;
const MAXIMUM_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const CHATGPT_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/149 Safari/537.36";
const TOKEN_ENDPOINT_API: &str = "https://auth.openai.com/api/oauth/oauth2/token";
const TOKEN_ENDPOINT_LEGACY: &str = "https://auth.openai.com/oauth/token";

static NULL_VALUE: Value = Value::Null;

/// 原 `bearer(token)`
pub(crate) fn bearer(token: &str) -> Value {
    if token.is_empty() {
        json!({})
    } else {
        json!({ "authorization": format!("Bearer {token}") })
    }
}

/// 原 `chatGptHeaders(accessToken, accountId, targetPath, targetRoute, extra = {})`
pub(crate) fn chat_gpt_headers(
    access_token: &str,
    account_id: &str,
    target_path: &str,
    target_route: &str,
    extra: &Value,
) -> Value {
    let mut headers = json!({
        "accept": "application/json, */*",
        "accept-language": "zh-CN,zh;q=0.9,en;q=0.8",
    });
    if let Some(authorization) = bearer(access_token).get("authorization").cloned() {
        json::set(&mut headers, "authorization", authorization);
    }
    if !account_id.is_empty() {
        json::set(&mut headers, "chatgpt-account-id", json!(account_id));
    }
    json::set(&mut headers, "origin", json!(CHATGPT_BASE_URL));
    json::set(
        &mut headers,
        "referer",
        json!(format!("{CHATGPT_BASE_URL}/admin/members")),
    );
    let requested_device = json::at(extra, "oai-device-id");
    let device_id = if json::truthy(requested_device) {
        js_to_string(requested_device)
    } else {
        json::new_id()
    };
    json::set(&mut headers, "oai-device-id", json!(device_id));
    json::set(&mut headers, "oai-language", json!("zh-CN"));
    json::set(&mut headers, "user-agent", json!(CHATGPT_USER_AGENT));
    json::set(&mut headers, "x-openai-target-path", json!(target_path));
    json::set(&mut headers, "x-openai-target-route", json!(target_route));
    if let Some(object) = extra.as_object() {
        for (key, value) in object {
            json::set(&mut headers, key, value.clone());
        }
    }
    headers
}

/// 原 `fetchChatGptResponse(url, options = {})`；无浏览器回退，挑战页直接按失败返回
pub(crate) async fn fetch_chat_gpt_response(ctx: &Ctx, url: &str, options: &Value) -> Value {
    let method = {
        let method = option_string(options, &["method"]);
        if method.is_empty() {
            "GET".to_owned()
        } else {
            method.to_ascii_uppercase()
        }
    };
    let body = match options.get("body") {
        Some(value) => serde_json::to_vec(value).unwrap_or_default(),
        None => Vec::new(),
    };
    let timeout = timeout_ms(options, DEFAULT_TIMEOUT_MS);
    let started = json::now_ms();
    let mut headers = headers_from_value(json::at(options, "headers"));
    if !body.is_empty() {
        ensure_text_content_type(&mut headers);
    }
    let reply = send_headers(ctx, &method, url, headers, body, timeout).await;
    let reply = match reply {
        Ok(reply) => reply,
        Err(fault) => {
            return json!({
                "ok": false,
                "status": 0,
                "payload": {},
                "latencyMs": json::now_ms().saturating_sub(started),
                "message": fault_message(&fault),
            });
        }
    };
    let text = String::from_utf8_lossy(&reply.body);
    let content_type = reply
        .header("content-type")
        .map(|value| String::from_utf8_lossy(value).into_owned())
        .unwrap_or_default();
    let challenge = is_chat_gpt_browser_challenge(reply.status, &content_type, &text);
    let payload = parse_payload(&reply.body, &text);
    let detail = fetch_error_detail(&payload);
    let mut message = detail_to_message(detail, reply.status);
    let ok = (200..=299).contains(&reply.status);
    if ok {
        message = "ok".to_owned();
    } else if challenge {
        message = "cloudflare_challenge".to_owned();
    }
    let error_code = if challenge {
        json!("cloudflare_challenge")
    } else {
        error_code_value(&payload)
    };
    let location = reply.header("location").map_or(Value::Null, |value| {
        json!(String::from_utf8_lossy(value).into_owned())
    });
    json!({
        "ok": ok,
        "status": reply.status,
        "payload": payload,
        "latencyMs": json::now_ms().saturating_sub(started),
        "message": message,
        "errorCode": error_code,
        "location": location,
    })
}

/// 原 `fetchChatGptJson(accessToken, requestPath, options = {})`
pub(crate) async fn fetch_chatgpt_json(ctx: &Ctx, url: &str, options: &Value) -> Value {
    let access_token = option_string(options, &["accessToken", "access_token"]);
    if access_token.is_empty() {
        return json!({ "ok": false, "status": 0, "message": "missing_token", "payload": {} });
    }
    let mut target_path = option_string(options, &["targetPath", "target_path"]);
    if target_path.is_empty() {
        target_path = url.split('?').next().unwrap_or(url).to_owned();
    }
    let mut target_route = option_string(options, &["targetRoute", "target_route"]);
    if target_route.is_empty() {
        target_route = default_target_route(&target_path);
    }
    let account_id = option_string(options, &["accountId", "account_id"]);
    let full_url = if url.starts_with("http") {
        url.to_owned()
    } else {
        format!("{CHATGPT_BASE_URL}{url}")
    };
    let headers = chat_gpt_headers(
        &access_token,
        &account_id,
        &target_path,
        &target_route,
        json::at(options, "headers"),
    );
    let mut call = json!({
        "headers": headers,
        "timeoutMs": timeout_ms(options, DEFAULT_TIMEOUT_MS),
    });
    if let Some(method) = options.get("method") {
        json::set(&mut call, "method", method.clone());
    }
    if let Some(body) = options.get("body") {
        json::set(&mut call, "body", body.clone());
    }
    fetch_chat_gpt_response(ctx, &full_url, &call).await
}

/// 原 `readWindow(source)`
pub(crate) fn read_window(source: &Value) -> Value {
    if !source.is_object() && !source.is_array() {
        return json!({ "usedPercent": null, "resetAfterSeconds": null });
    }
    let used_raw = first_non_null(source, &["used_percent", "usedPercent", "used_percentage"]);
    let used = if used_raw.is_null() {
        None
    } else {
        js_number(used_raw)
    };
    let used_percent = used.map_or(Value::Null, |value| number_value(value.clamp(0.0, 100.0)));
    let reset_raw = first_non_null(
        source,
        &["reset_after_seconds", "resetAfterSeconds", "reset_seconds"],
    );
    let reset_after = if reset_raw.is_null() {
        None
    } else {
        js_number(reset_raw)
    };
    let reset_after_seconds = reset_after.map_or(Value::Null, number_value);
    let reset_at = match json::at(source, "reset_at") {
        Value::Null => match json::at(source, "resetAt") {
            Value::Null => match json::at(source, "reset_time") {
                Value::String(text) => json!(text),
                _ => Value::Null,
            },
            Value::String(text) => json!(text),
            _ => Value::Null,
        },
        Value::String(text) => json!(text),
        _ => Value::Null,
    };
    let window_raw = first_non_null(source, &["window_minutes", "windowMinutes"]);
    let window_minutes = if window_raw.is_null() {
        None
    } else {
        js_number(window_raw)
    };
    let window_minutes = window_minutes.map_or(Value::Null, number_value);
    json!({
        "usedPercent": used_percent,
        "resetAfterSeconds": reset_after_seconds,
        "resetAt": reset_at,
        "windowMinutes": window_minutes,
    })
}

/// 原 `quotaFromExtra(extra = {})`
pub(crate) fn quota_from_extra(extra: &Value) -> Value {
    let primary_source = json!({
        "used_percent": first_non_null(extra, &["codex_5h_used_percent", "codex_primary_used_percent"]).clone(),
        "reset_after_seconds": first_non_null(extra, &["codex_5h_reset_after_seconds", "codex_primary_reset_after_seconds"]).clone(),
        "reset_at": json::at(extra, "codex_5h_reset_at").clone(),
        "window_minutes": first_non_null(extra, &["codex_5h_window_minutes", "codex_primary_window_minutes"]).clone(),
    });
    let secondary_source = json!({
        "used_percent": first_non_null(extra, &["codex_7d_used_percent", "codex_secondary_used_percent"]).clone(),
        "reset_after_seconds": first_non_null(extra, &["codex_7d_reset_after_seconds", "codex_secondary_reset_after_seconds"]).clone(),
        "reset_at": json::at(extra, "codex_7d_reset_at").clone(),
        "window_minutes": first_non_null(extra, &["codex_7d_window_minutes", "codex_secondary_window_minutes"]).clone(),
    });
    let primary = read_window(&primary_source);
    let secondary = read_window(&secondary_source);
    let quota5h = quota_from_window(&primary);
    let quota7d = quota_from_window(&secondary);
    let updated_at = {
        let value = json::at(extra, "codex_usage_updated_at");
        if json::truthy(value) {
            value.clone()
        } else {
            Value::Null
        }
    };
    json!({
        "quota5h": quota5h,
        "quota7d": quota7d,
        "quotaSnapshot": {
            "primary": primary,
            "secondary": secondary,
            "source": "sub2api-extra",
            "updatedAt": updated_at,
        },
    })
}

/// 原 `quotaSnapshotFromInput(input, extra, derived)`
pub(crate) fn quota_snapshot_from_input(input: &Value, extra: &Value, derived: &Value) -> Value {
    let existing = json::at(input, "quotaSnapshot");
    if json::truthy(existing) && (existing.is_object() || existing.is_array()) {
        return existing.clone();
    }
    let mut primary = if json::at(derived, "primary").is_object() {
        json::at(derived, "primary").clone()
    } else {
        json!({})
    };
    let mut secondary = if json::at(derived, "secondary").is_object() {
        json::at(derived, "secondary").clone()
    } else {
        json!({})
    };
    if json::at(&primary, "usedPercent").is_null()
        && let Some(quota) = non_null_number(input, "quota5h")
    {
        let used = (100.0 - quota).clamp(0.0, 100.0);
        json::set(&mut primary, "usedPercent", number_value(used));
    }
    if json::at(&secondary, "usedPercent").is_null()
        && let Some(quota) = non_null_number(input, "quota7d")
    {
        let used = (100.0 - quota).clamp(0.0, 100.0);
        json::set(&mut secondary, "usedPercent", number_value(used));
    }
    if json::at(&primary, "resetAfterSeconds").is_null()
        && let Some(seconds) = input.get("quota5hResetAfterSeconds").and_then(js_number)
    {
        json::set(&mut primary, "resetAfterSeconds", number_value(seconds));
    }
    if json::at(&secondary, "resetAfterSeconds").is_null()
        && let Some(seconds) = input.get("quota7dResetAfterSeconds").and_then(js_number)
    {
        json::set(&mut secondary, "resetAfterSeconds", number_value(seconds));
    }
    if json::at(&primary, "resetAt").is_null() {
        let reset_at = json::at(input, "quota5hResetAt");
        if json::truthy(reset_at) {
            json::set(&mut primary, "resetAt", reset_at.clone());
        }
    }
    if json::at(&secondary, "resetAt").is_null() {
        let reset_at = json::at(input, "quota7dResetAt");
        if json::truthy(reset_at) {
            json::set(&mut secondary, "resetAt", reset_at.clone());
        }
    }
    let has_extra = match extra {
        Value::Object(object) => !object.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::String(text) => !text.is_empty(),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    };
    let updated_at = {
        let candidates = [
            json::at(input, "quotaUpdatedAt"),
            json::at(extra, "codex_usage_updated_at"),
            nested_at(derived, &["quotaSnapshot", "updatedAt"]),
        ];
        first_truthy_of(&candidates).clone()
    };
    json!({
        "primary": primary,
        "secondary": secondary,
        "source": if has_extra { "sub2api-extra" } else { "import" },
        "updatedAt": updated_at,
    })
}

/// 原 `probeUsage(accessToken, accountId)`；`account` 收账号/管理者上下文对象
pub(crate) async fn probe_usage(ctx: &Ctx, account: &Value) -> Value {
    let access_token = option_string(account, &["accessToken", "access_token"]);
    let account_id = option_string(account, &["accountId", "account_id"]);
    if access_token.is_empty() {
        return json!({
            "ok": false,
            "status": 0,
            "message": "missing_token",
            "primary": read_window(&NULL_VALUE),
            "secondary": read_window(&NULL_VALUE),
        });
    }
    let started = json::now_ms();
    let headers = chat_gpt_headers(
        &access_token,
        &account_id,
        "/backend-api/wham/usage",
        "/backend-api/wham/usage",
        &NULL_VALUE,
    );
    let reply = send_headers(
        ctx,
        "GET",
        &format!("{CHATGPT_BASE_URL}/backend-api/wham/usage"),
        headers_from_value(&headers),
        Vec::new(),
        DEFAULT_TIMEOUT_MS,
    )
    .await;
    let reply = match reply {
        Ok(reply) => reply,
        Err(fault) => {
            return json!({
                "ok": false,
                "status": 0,
                "message": fault_message(&fault),
                "latencyMs": json::now_ms().saturating_sub(started),
                "primary": read_window(&NULL_VALUE),
                "secondary": read_window(&NULL_VALUE),
            });
        }
    };
    let payload = serde_json::from_slice::<Value>(&reply.body).unwrap_or_else(|_| json!({}));
    let rate_limit = first_truthy(&payload, &["rate_limit", "rateLimit"]);
    let limit = if rate_limit.is_null() {
        &payload
    } else {
        rate_limit
    };
    let detail = first_truthy_of(&[
        json::at(&payload, "detail"),
        json::at(&payload, "error_description"),
        nested_at(&payload, &["error", "message"]),
        nested_at(&payload, &["error", "code"]),
        json::at(&payload, "error"),
    ]);
    let ok = (200..=299).contains(&reply.status);
    let message = if ok {
        "ok".to_owned()
    } else {
        detail_to_message(detail, reply.status)
    };
    let plan_type = first_truthy(&payload, &["plan_type", "planType"]).clone();
    let limit_reached = json::truthy(first_non_null(limit, &["limit_reached", "limitReached"]));
    let primary = read_window(first_truthy(limit, &["primary_window", "primaryWindow"]));
    let secondary = read_window(first_truthy(
        limit,
        &["secondary_window", "secondaryWindow"],
    ));
    json!({
        "ok": ok,
        "status": reply.status,
        "message": message,
        "errorCode": error_code_value(&payload),
        "latencyMs": json::now_ms().saturating_sub(started),
        "planType": plan_type,
        "limitReached": limit_reached,
        "primary": primary,
        "secondary": secondary,
        "source": "wham/usage",
    })
}

/// 原 `probeAccountLiveness(accessToken, accountId)`；`account` 收账号/管理者上下文对象
pub(crate) async fn probe_account_liveness(ctx: &Ctx, account: &Value) -> Value {
    let access_token = option_string(account, &["accessToken", "access_token"]);
    let account_id = option_string(account, &["accountId", "account_id"]);
    if access_token.is_empty() {
        return json!({ "ok": false, "status": 0, "message": "missing_token", "banned": false });
    }
    let started = json::now_ms();
    let mut headers = vec![
        (
            "accept".to_owned(),
            b"text/event-stream, application/json".to_vec(),
        ),
        ("content-type".to_owned(), b"application/json".to_vec()),
        (
            "authorization".to_owned(),
            format!("Bearer {access_token}").into_bytes(),
        ),
        ("openai-beta".to_owned(), b"responses=experimental".to_vec()),
        ("originator".to_owned(), b"opencode".to_vec()),
    ];
    if !account_id.is_empty() {
        headers.push((
            "chatgpt-account-id".to_owned(),
            account_id.clone().into_bytes(),
        ));
    }
    let body = serde_json::to_vec(&json!({
        "model": "gpt-5",
        "input": [{ "role": "user", "content": [{ "type": "input_text", "text": "hi" }] }],
        "instructions": "You are a helpful assistant.",
        "stream": true,
        "store": false,
    }))
    .unwrap_or_default();
    let reply = send_headers(
        ctx,
        "POST",
        &format!("{CHATGPT_BASE_URL}/backend-api/codex/responses"),
        headers,
        body,
        LIVENESS_TIMEOUT_MS,
    )
    .await;
    let reply = match reply {
        Ok(reply) => reply,
        Err(fault) => {
            return json!({
                "ok": false,
                "status": 0,
                "message": fault_message(&fault),
                "banned": false,
                "latencyMs": json::now_ms().saturating_sub(started),
                "source": "codex/responses",
            });
        }
    };
    let raw = String::from_utf8_lossy(&reply.body);
    let payload = serde_json::from_slice::<Value>(&reply.body).unwrap_or_else(|_| json!({}));
    let raw_fallback = if raw.is_empty() {
        Value::Null
    } else {
        json!(truncate_chars(&raw, 500))
    };
    let detail = first_truthy_of(&[
        nested_at(&payload, &["error", "message"]),
        nested_at(&payload, &["error", "code"]),
        json::at(&payload, "detail"),
        json::at(&payload, "message"),
        &raw_fallback,
    ]);
    let ok = (200..=299).contains(&reply.status);
    let message = if ok {
        "ok".to_owned()
    } else {
        detail_to_message(detail, reply.status)
    };
    let evidence = Value::String(message.clone());
    let banned = !ok && !explicit_account_ban_message(&[&evidence]).is_empty();
    json!({
        "ok": ok,
        "status": reply.status,
        "message": message,
        "banned": banned,
        "latencyMs": json::now_ms().saturating_sub(started),
        "source": "codex/responses",
    })
}

/// 原 `explicitAccountBanMessage(...values)`；按给定顺序逐个检查
pub(crate) fn explicit_account_ban_message(values: &[&Value]) -> String {
    for value in values {
        let message = match value {
            Value::String(text) => text.clone(),
            Value::Object(_) => {
                let mut parts = Vec::new();
                for key in ["message", "errorCode", "code"] {
                    let part = json::at(value, key);
                    if json::truthy(part) {
                        parts.push(js_string(part));
                    }
                }
                parts.join(" ")
            }
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::Array(_) => String::new(),
        };
        if !contains_account_ban(&message) {
            continue;
        }
        if value.is_object() {
            let own = json::at(value, "message");
            if json::truthy(own) {
                let own = js_string(own);
                if !own.is_empty() {
                    return own;
                }
            }
        }
        return message;
    }
    String::new()
}

/// 原 `normalizeSubscription(payload, accountId)`
pub(crate) fn normalize_subscription(payload: &Value, account_id: &str) -> Value {
    let record = if payload.is_object() || payload.is_array() {
        payload
    } else {
        &NULL_VALUE
    };
    let seat_capacity = if json::at(record, "seat_capacity").is_array() {
        json::at(record, "seat_capacity").clone()
    } else if json::at(record, "seatCapacity").is_array() {
        json::at(record, "seatCapacity").clone()
    } else {
        json!([])
    };
    let id = {
        let value = first_truthy(record, &["id"]);
        if value.is_null() && !account_id.is_empty() {
            json!(account_id)
        } else {
            value.clone()
        }
    };
    let assigned = json::at(record, "assigned");
    let assigned = if assigned.is_object() || assigned.is_array() {
        assigned.clone()
    } else {
        json!({})
    };
    let will_renew = match record.get("will_renew") {
        Some(Value::Bool(value)) => json!(value),
        _ => match record.get("willRenew") {
            Some(value) if !value.is_null() => value.clone(),
            _ => Value::Null,
        },
    };
    let is_delinquent = match record.get("is_delinquent") {
        Some(Value::Bool(value)) => json!(value),
        _ => match record.get("isDelinquent") {
            Some(value) if !value.is_null() => value.clone(),
            _ => Value::Null,
        },
    };
    json!({
        "id": id,
        "planType": first_truthy(record, &["plan_type", "planType"]).clone(),
        "seatsInUse": nullable_number(record, &["seats_in_use", "seatsInUse"]),
        "seatsEntitled": nullable_number(record, &["seats_entitled", "seatsEntitled"]),
        "seatCapacity": seat_capacity,
        "assigned": assigned,
        "activeStart": first_truthy(record, &["active_start", "activeStart"]).clone(),
        "activeUntil": first_truthy(record, &["active_until", "activeUntil"]).clone(),
        "billingPeriod": first_truthy(record, &["billing_period", "billingPeriod"]).clone(),
        "willRenew": will_renew,
        "isDelinquent": is_delinquent,
        "fetchedAt": json::now_iso(),
    })
}

/// 原 `normalizeMember(value)`
pub(crate) fn normalize_member(value: &Value) -> Value {
    let record = if value.is_object() || value.is_array() {
        value
    } else {
        &NULL_VALUE
    };
    let seat_type = observed_seat_type(first_truthy(record, &["seat_type", "seatType"]));
    let pending_seat_type = observed_seat_type(first_truthy(
        record,
        &["pending_seat_type", "pendingSeatType"],
    ));
    let reclaimable_seat_type = observed_seat_type(first_truthy(
        record,
        &["reclaimable_seat_type", "reclaimableSeatType"],
    ));
    json!({
        "id": first_truthy(record, &["id", "user_id", "account_user_id"]).clone(),
        "accountUserId": first_truthy(record, &["account_user_id", "accountUserId"]).clone(),
        "email": first_truthy(record, &["email", "email_address"]).clone(),
        "verifiedEmail": first_truthy(record, &["verified_email", "verifiedEmail"]).clone(),
        "role": first_truthy(record, &["role"]).clone(),
        "seatType": seat_type,
        "creditLimits": first_truthy(record, &["credit_limits", "creditLimits"]).clone(),
        "name": first_truthy(record, &["name", "full_name"]).clone(),
        "createdTime": first_truthy(record, &["created_time", "createdTime"]).clone(),
        "isScimManaged": first_non_null(record, &["is_scim_managed", "isScimManaged"]).clone(),
        "creationSource": first_truthy(record, &["creation_source", "creationSource"]).clone(),
        "deactivatedTime": first_truthy(record, &["deactivated_time", "deactivatedTime"]).clone(),
        "pendingSeatType": pending_seat_type,
        "reclaimableSeatType": reclaimable_seat_type,
    })
}

/// 原 `memberIsActive(member)`
pub(crate) fn member_is_active(member: &Value) -> bool {
    let identified = ["email", "id", "accountUserId"]
        .iter()
        .any(|key| json::truthy(json::at(member, key)));
    identified && !json::truthy(json::at(member, "deactivatedTime"))
}

/// 原 `memberIsOwner(member, mother)`
pub(crate) fn member_is_owner(member: &Value, mother: &Value) -> bool {
    let role = normalize_member_role(first_truthy(member, &["role"]));
    let email = js_string(first_truthy(member, &["email"])).to_lowercase();
    let mother_email = js_string(first_truthy(mother, &["email"])).to_lowercase();
    (!email.is_empty() && !mother_email.is_empty() && email == mother_email)
        || role == "owner"
        || role == "account-owner"
}

/// 原 `queryWorkspaceMembersPage(mother, { offset, limit, query })`；
/// 只使用给定的一个管理者上下文，不再内部轮换令牌
pub(crate) async fn query_workspace_members_page(
    ctx: &Ctx,
    manager: &Value,
    options: &Value,
) -> Value {
    let raw_offset = json::num(options, "offset").unwrap_or(0.0);
    let safe_offset = raw_offset.max(0.0);
    let raw_limit = json::num(options, "limit")
        .filter(|value| *value != 0.0)
        .unwrap_or(25.0);
    let safe_limit = raw_limit.clamp(1.0, 100.0);
    let offset_value = number_value(safe_offset);
    let limit_value = number_value(safe_limit);
    let query = js_string(first_truthy(options, &["query"]));
    let account_id = option_string(manager, &["accountId", "account_id"]);
    if account_id.is_empty() {
        return json!({
            "ok": false,
            "status": 400,
            "message": "workspace_id_required",
            "items": [],
            "total": 0,
            "offset": offset_value,
            "limit": limit_value,
        });
    }
    let access_token = option_string(manager, &["accessToken", "access_token"]);
    if access_token.is_empty() {
        return json!({
            "ok": false,
            "status": 401,
            "message": "workspace_owner_token_required",
            "items": [],
            "total": 0,
            "offset": offset_value,
            "limit": limit_value,
        });
    }
    let encoded_account = encode_uri_component(&account_id);
    let params = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("offset", &js_to_string(&offset_value))
        .append_pair("limit", &js_to_string(&limit_value))
        .append_pair("query", &query)
        .finish();
    let request_path = format!("/backend-api/accounts/{encoded_account}/users?{params}");
    let mut headers = json!({});
    let device_id = option_string(manager, &["deviceId", "device_id"]);
    if !device_id.is_empty() {
        json::set(&mut headers, "oai-device-id", json!(device_id));
    }
    let cookie = option_string(manager, &["cookie"]);
    if !cookie.is_empty() {
        json::set(&mut headers, "cookie", json!(cookie));
    }
    let call = json!({
        "accessToken": access_token,
        "accountId": account_id.as_str(),
        "targetPath": format!("/backend-api/accounts/{account_id}/users"),
        "targetRoute": "/backend-api/accounts/{account_id}/users",
        "headers": headers,
    });
    let result = fetch_chatgpt_json(ctx, &request_path, &call).await;
    let payload = json::at(&result, "payload");
    let record = if payload.is_object() {
        payload
    } else {
        &NULL_VALUE
    };
    if json::ok(&result) && !json::at(record, "items").is_array() {
        return json!({
            "ok": false,
            "status": 502,
            "message": "workspace_members_invalid_response",
            "items": [],
        });
    }
    let mut items = Vec::new();
    if let Some(rows) = json::at(record, "items").as_array() {
        for row in rows {
            let item = normalize_member(row);
            if json::truthy(json::at(&item, "id")) || json::truthy(json::at(&item, "email")) {
                items.push(item);
            }
        }
    }
    let total_raw = json::at(record, "total");
    let total_number = if total_raw.is_null() {
        None
    } else {
        js_number(total_raw)
    };
    let has_total = !total_raw.is_null()
        && total_raw.as_str() != Some("")
        && total_number.is_some_and(|value| value >= 0.0);
    let total = if has_total {
        number_value(total_number.unwrap_or(0.0))
    } else {
        json!(items.len())
    };
    let offset_raw = first_non_null(record, &["offset"]);
    let offset = if offset_raw.is_null() {
        offset_value
    } else {
        js_number(offset_raw).map_or_else(|| offset_value.clone(), number_value)
    };
    let limit_raw = first_non_null(record, &["limit"]);
    let limit = if limit_raw.is_null() {
        limit_value
    } else {
        js_number(limit_raw).map_or_else(|| limit_value.clone(), number_value)
    };
    let mut output = result;
    json::set(&mut output, "accountId", json!(account_id));
    json::set(&mut output, "items", Value::Array(items));
    json::set(&mut output, "hasTotal", json!(has_total));
    json::set(&mut output, "total", total);
    json::set(&mut output, "offset", offset);
    json::set(&mut output, "limit", limit);
    output
}

/// 原 `queryAllWorkspaceMembers(mother, query = '')`；
/// 只使用给定的一个管理者上下文，不再内部轮换令牌
pub(crate) async fn query_all_workspace_members(ctx: &Ctx, manager: &Value, query: &str) -> Value {
    let account_id = option_string(manager, &["accountId", "account_id"]);
    let mut members: Vec<Value> = Vec::new();
    let mut seen = HashSet::new();
    let mut offset: i64 = 0;
    let page_limit = 100;
    for _page in 0..200 {
        let result = query_workspace_members_page(
            ctx,
            manager,
            &json!({ "offset": offset, "limit": page_limit, "query": query }),
        )
        .await;
        if !json::ok(&result) {
            let total = members.len();
            let mut output = result;
            json::set(&mut output, "items", Value::Array(members));
            json::set(&mut output, "total", json!(total));
            return output;
        }
        let page_items = json::arr(&result, "items").to_vec();
        for member in &page_items {
            let id = json::at(member, "id");
            let key = if json::truthy(id) {
                js_string(id)
            } else {
                format!(
                    "{}:{}",
                    js_string(first_truthy(member, &["email"])),
                    js_string(first_truthy(member, &["createdTime"]))
                )
            };
            if seen.insert(key) {
                members.push(member.clone());
            }
        }
        let has_total = json::flag(&result, "hasTotal");
        let complete = if has_total {
            let total = json::num(&result, "total").unwrap_or(0.0);
            count_as_f64(members.len()) >= total
        } else {
            let limit = json::num(&result, "limit").unwrap_or(count_as_f64(page_limit));
            count_as_f64(page_items.len()) < limit
        };
        if complete {
            let total = members.len();
            return json!({
                "ok": true,
                "status": 200,
                "message": "ok",
                "accountId": account_id,
                "items": members,
                "total": total,
                "offset": 0,
                "limit": page_limit,
            });
        }
        if page_items.is_empty() {
            break;
        }
        let step = i64::try_from(page_items.len().max(1)).unwrap_or(1);
        offset = offset.saturating_add(step);
    }
    let total = members.len();
    json!({
        "ok": false,
        "status": 502,
        "message": "workspace_members_incomplete",
        "items": members,
        "total": total,
    })
}

/// 原 `queryWorkspaceSubscription(mother)`
pub(crate) async fn query_workspace_subscription(ctx: &Ctx, manager: &Value) -> Value {
    let account_id = option_string(manager, &["accountId", "account_id"]);
    if account_id.is_empty() {
        return json!({
            "ok": false,
            "status": 400,
            "message": "workspace_id_required",
            "subscription": null,
        });
    }
    let access_token = option_string(manager, &["accessToken", "access_token"]);
    let encoded_account = encode_uri_component(&account_id);
    let request_path = format!("/backend-api/subscriptions?account_id={encoded_account}");
    let mut headers = json!({});
    let device_id = option_string(manager, &["deviceId", "device_id"]);
    if !device_id.is_empty() {
        json::set(&mut headers, "oai-device-id", json!(device_id));
    }
    let cookie = option_string(manager, &["cookie"]);
    if !cookie.is_empty() {
        json::set(&mut headers, "cookie", json!(cookie));
    }
    let result = fetch_chatgpt_json(
        ctx,
        &request_path,
        &json!({
            "accessToken": access_token,
            "accountId": account_id.as_str(),
            "targetPath": "/backend-api/subscriptions",
            "targetRoute": "/backend-api/subscriptions",
            "headers": headers,
        }),
    )
    .await;
    if result.is_null() {
        return json!({
            "ok": false,
            "status": 401,
            "message": "workspace_owner_token_required",
            "subscription": null,
        });
    }
    let subscription = if json::ok(&result) {
        normalize_subscription(json::at(&result, "payload"), &account_id)
    } else {
        Value::Null
    };
    let mut output = result;
    json::set(&mut output, "accountId", json!(account_id));
    json::set(&mut output, "subscription", subscription);
    output
}

/// 原 `decodeJwtPayload(token)`（不校验签名）
pub(crate) fn decode_jwt_payload(token: &str) -> Value {
    let mut parts = token.split('.');
    parts.next();
    let Some(payload) = parts.next() else {
        return json!({});
    };
    let Some(bytes) = decode_base64_url(payload) else {
        return json!({});
    };
    let text = String::from_utf8_lossy(&bytes);
    let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
        return json!({});
    };
    if parsed.is_object() || parsed.is_array() {
        parsed
    } else {
        json!({})
    }
}

/// 原 `accessTokenClaims(accessToken)`
pub(crate) fn access_token_claims(access_token: &str) -> Value {
    let claims = decode_jwt_payload(access_token);
    let auth = {
        let direct = json::at(&claims, "https://api.openai.com/auth");
        if json::truthy(direct) {
            direct
        } else {
            json::at(&claims, "auth")
        }
    };
    let email = first_truthy_string(&claims, &["email", "https://api.openai.com/email"]);
    let client_id = first_truthy_string(&claims, &["client_id"]);
    let account_id = first_truthy_string_of(&[
        json::at(auth, "chatgpt_account_id"),
        json::at(&claims, "chatgpt_account_id"),
    ]);
    let user_id = first_truthy_string_of(&[
        json::at(auth, "chatgpt_user_id"),
        json::at(&claims, "chatgpt_user_id"),
        json::at(&claims, "sub"),
    ]);
    let plan_type = first_truthy_string_of(&[
        json::at(auth, "chatgpt_plan_type"),
        json::at(&claims, "chatgpt_plan_type"),
    ]);
    let expires_at = match claims.get("exp") {
        Some(value) => js_number(value)
            .and_then(iso_from_seconds)
            .map_or(Value::Null, |text| json!(text)),
        None => Value::Null,
    };
    json!({
        "email": email,
        "clientId": client_id,
        "accountId": account_id,
        "userId": user_id,
        "planType": plan_type,
        "expiresAt": expires_at,
    })
}

/// 原 `isOpenAiAuthFailure(result = {})`
pub(crate) fn is_open_ai_auth_failure(result: &Value) -> bool {
    let status = js_number(json::at(result, "status"));
    if status == Some(401.0) || json::at(result, "message").as_str() == Some("missing_token") {
        return true;
    }
    let mut parts = Vec::new();
    for key in ["code", "errorCode", "message"] {
        let value = json::at(result, key);
        if json::truthy(value) {
            parts.push(js_string(value));
        }
    }
    let value = parts.join(" ").to_lowercase();
    if status != Some(403.0) {
        return false;
    }
    for line in split_js_lines(&value) {
        if line_contains_ordered(
            line,
            &[
                "token",
                "oauth",
                "authentication",
                "authorization",
                "sign-in session",
            ],
            &["expired", "invalid", "invalidated", "revoked", "required"],
        ) || line_contains_ordered(
            line,
            &["expired", "invalid", "invalidated", "revoked"],
            &["token", "oauth", "authentication", "authorization"],
        ) {
            return true;
        }
    }
    false
}

fn oauth_token_headers(
    profile: &rs::OAuthClientProfile,
    authorization_code: bool,
) -> Vec<(String, Vec<u8>)> {
    let mut headers = vec![
        ("accept".to_owned(), b"application/json".to_vec()),
        (
            "user-agent".to_owned(),
            profile.user_agent.as_bytes().to_vec(),
        ),
        (
            "originator".to_owned(),
            profile.originator.as_bytes().to_vec(),
        ),
        (
            "content-type".to_owned(),
            b"application/x-www-form-urlencoded".to_vec(),
        ),
    ];
    if authorization_code {
        headers.push((
            "accept-language".to_owned(),
            b"zh-CN,zh;q=0.9,en;q=0.8".to_vec(),
        ));
    }
    headers
}

/// 令牌请求沿用各自的端点顺序和回退规则，换码和续期共用网关的客户端信息
pub(crate) async fn oauth_token_request(
    ctx: &Ctx,
    form: &Value,
    profile: &rs::OAuthClientProfile,
) -> Value {
    let grant_type = js_string(first_truthy(form, &["grant_type"]));
    let authorization_code = grant_type == "authorization_code";
    let endpoints = oauth_token_endpoints(authorization_code);
    let encoded = encode_form(form);
    let headers = oauth_token_headers(profile, authorization_code);
    let mut last = json!({
        "ok": false,
        "status": 502,
        "payload": {},
        "message": "token_request_failed",
        "code": "",
    });
    for endpoint in endpoints {
        match send_headers(
            ctx,
            "POST",
            endpoint,
            headers.clone(),
            encoded.clone().into_bytes(),
            DEFAULT_TIMEOUT_MS,
        )
        .await
        {
            Ok(reply) => {
                let payload =
                    serde_json::from_slice::<Value>(&reply.body).unwrap_or_else(|_| json!({}));
                let ok = (200..=299).contains(&reply.status);
                if authorization_code && ok && authorization_code_tokens_incomplete(&payload) {
                    return json!({
                        "ok": false,
                        "status": 502,
                        "payload": payload,
                        "message": "token_incomplete",
                        "code": "token_incomplete",
                    });
                }
                let message = if ok {
                    "ok".to_owned()
                } else {
                    detail_to_message(oauth_error_detail(&payload), reply.status)
                };
                last = json!({
                    "ok": ok,
                    "status": reply.status,
                    "payload": payload,
                    "message": message,
                    "code": oauth_error_code(&payload),
                });
                if ok || !oauth_endpoint_fallback(reply.status) {
                    return last;
                }
            }
            Err(fault) => {
                last = json!({
                    "ok": false,
                    "status": 0,
                    "payload": {},
                    "message": fault_message(&fault),
                    "code": "",
                });
                if authorization_code {
                    return last;
                }
            }
        }
    }
    last
}

/// 原 `refreshOpenAiAccessToken(refreshToken, clientId = DEFAULT_CLIENT_ID, timeoutMs = 15000)`
pub(crate) async fn refresh_open_ai_access_token(
    ctx: &Ctx,
    refresh_token: &str,
    client_id: &str,
) -> Value {
    let token = refresh_token.trim();
    if token.is_empty() {
        return json!({ "ok": false, "status": 400, "message": "refresh_token_required" });
    }
    let client_id = if client_id.is_empty() {
        OPENAI_OAUTH_CLIENT_ID
    } else {
        client_id
    };
    let Some(profile) = rs::oauth_client_profile(ctx).await else {
        return json!({"ok": false, "status": 503, "code": "oauth_profile_unavailable", "message": "读取网关 OAuth 客户端配置失败"});
    };
    let oauth = oauth_token_request(
        ctx,
        &json!({
            "grant_type": "refresh_token",
            "refresh_token": token,
            "client_id": client_id,
        }),
        &profile,
    )
    .await;
    if !json::ok(&oauth) {
        let mut failure = json!({
            "ok": false,
            "status": json::at(&oauth, "status").clone(),
            "message": json::at(&oauth, "message").clone(),
        });
        if json::status(&oauth) != 0 {
            json::set(&mut failure, "code", json::at(&oauth, "code").clone());
        }
        return failure;
    }
    let payload = json::at(&oauth, "payload");
    let access_token = js_string(first_truthy(payload, &["access_token", "accessToken"]))
        .trim()
        .to_owned();
    if access_token.is_empty() {
        return json!({
            "ok": false,
            "status": json::at(&oauth, "status").clone(),
            "code": oauth_error_code(payload),
            "message": detail_to_message(oauth_error_detail(payload), json::status(&oauth)),
        });
    }
    let refresh = {
        let value = first_truthy(payload, &["refresh_token", "refreshToken"]);
        if value.is_null() {
            token.to_owned()
        } else {
            js_string(value)
        }
    };
    let id_token = js_string(first_truthy(payload, &["id_token", "idToken"]));
    let expires_in = match payload.get("expires_in") {
        Some(value) => js_number(value).map_or(Value::Null, number_value),
        None => Value::Null,
    };
    let claims = access_token_claims(&access_token);
    json!({
        "ok": true,
        "status": json::at(&oauth, "status").clone(),
        "accessToken": access_token,
        "refreshToken": refresh,
        "idToken": id_token,
        "expiresIn": expires_in,
        "claims": claims,
    })
}

async fn send_headers(
    ctx: &Ctx,
    method: &str,
    url: &str,
    headers: Vec<(String, Vec<u8>)>,
    body: Vec<u8>,
    timeout: u64,
) -> Result<HttpReply, Fault> {
    let call = HttpCall {
        method: method.to_owned(),
        url: url.to_owned(),
        headers,
        body,
        timeout: Duration::from_millis(timeout.max(1)),
        maximum_response_bytes: MAXIMUM_RESPONSE_BYTES,
    };
    ctx.host.http(HttpRoute::Direct, call).await
}

fn fault_message(fault: &Fault) -> &'static str {
    if fault.code == ErrorCode::Timeout {
        "timeout"
    } else {
        "network_error"
    }
}

fn headers_from_value(value: &Value) -> Vec<(String, Vec<u8>)> {
    let mut headers = Vec::new();
    if let Some(object) = value.as_object() {
        for (name, value) in object {
            if name.is_empty() {
                continue;
            }
            headers.push((name.clone(), js_to_string(value).into_bytes()));
        }
    }
    headers
}

fn ensure_text_content_type(headers: &mut Vec<(String, Vec<u8>)>) {
    if headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("content-type"))
    {
        return;
    }
    headers.push((
        "content-type".to_owned(),
        b"text/plain;charset=UTF-8".to_vec(),
    ));
}

fn parse_payload(body: &[u8], text: &str) -> Value {
    if text.is_empty() {
        return json!({});
    }
    serde_json::from_slice::<Value>(body)
        .unwrap_or_else(|_| json!({ "raw": truncate_chars(text, 500) }))
}

fn is_chat_gpt_browser_challenge(status: u16, content_type: &str, body: &str) -> bool {
    if status != 403 || !content_type.to_lowercase().contains("text/html") {
        return false;
    }
    let html = body.to_lowercase();
    html.contains("<html")
        && (html.contains("meta http-equiv=\"refresh\"")
            || html.contains("cloudflare")
            || html.contains("cf-chl")
            || html.contains("just a moment"))
}

fn default_target_route(target_path: &str) -> String {
    let mut best: Option<(usize, usize)> = None;
    for marker in ["/users", "/subscriptions"] {
        let mut search_from = 0usize;
        while search_from <= target_path.len() {
            let Some(tail) = target_path.get(search_from..) else {
                break;
            };
            let Some(relative) = tail.find(marker) else {
                break;
            };
            let marker_start = search_from.saturating_add(relative);
            if let Some(prefix) = target_path.get(..marker_start)
                && let Some(slash) = prefix.rfind('/')
                && slash.saturating_add(1) < marker_start
                && best.is_none_or(|(current, _)| slash < current)
            {
                best = Some((slash, marker_start));
            }
            let next = marker_start.saturating_add(marker.len().max(1));
            if next <= search_from {
                break;
            }
            search_from = next;
        }
    }
    if let Some((slash, marker_start)) = best
        && let (Some(head), Some(tail)) =
            (target_path.get(..slash), target_path.get(marker_start..))
    {
        return format!("{head}/{{account_id}}{tail}");
    }
    target_path.to_owned()
}

fn option_string(value: &Value, keys: &[&str]) -> String {
    js_string(first_truthy(value, keys))
}

fn first_truthy<'a>(value: &'a Value, keys: &[&str]) -> &'a Value {
    for key in keys {
        let candidate = json::at(value, key);
        if json::truthy(candidate) {
            return candidate;
        }
    }
    &NULL_VALUE
}

fn first_non_null<'a>(value: &'a Value, keys: &[&str]) -> &'a Value {
    for key in keys {
        if let Some(candidate) = value.get(*key)
            && !candidate.is_null()
        {
            return candidate;
        }
    }
    &NULL_VALUE
}

fn first_truthy_of<'a>(values: &[&'a Value]) -> &'a Value {
    for value in values {
        if json::truthy(value) {
            return value;
        }
    }
    &NULL_VALUE
}

fn first_truthy_string(value: &Value, keys: &[&str]) -> String {
    for key in keys {
        let candidate = json::at(value, key);
        if json::truthy(candidate) {
            return js_string(candidate);
        }
    }
    String::new()
}

fn first_truthy_string_of(values: &[&Value]) -> String {
    js_string(first_truthy_of(values))
}

fn nested_at<'a>(value: &'a Value, keys: &[&str]) -> &'a Value {
    let mut current = value;
    for key in keys {
        current = json::at(current, key);
    }
    current
}

fn fetch_error_detail(payload: &Value) -> &Value {
    first_truthy_of(&[
        json::at(payload, "detail"),
        json::at(payload, "error_description"),
        nested_at(payload, &["error", "message"]),
        nested_at(payload, &["error", "code"]),
        json::at(payload, "error"),
        json::at(payload, "message"),
    ])
}

fn oauth_error_detail(payload: &Value) -> &Value {
    first_truthy_of(&[
        json::at(payload, "error_description"),
        nested_at(payload, &["error", "message"]),
        nested_at(payload, &["error", "code"]),
        json::at(payload, "error"),
        json::at(payload, "message"),
    ])
}

fn error_code_value(payload: &Value) -> Value {
    let direct = json::at(payload, "code");
    if json::truthy(direct) {
        return direct.clone();
    }
    let nested = nested_at(payload, &["error", "code"]);
    if json::truthy(nested) {
        nested.clone()
    } else {
        Value::Null
    }
}

fn oauth_error_code(payload: &Value) -> String {
    let nested = nested_at(payload, &["error", "code"]);
    if json::truthy(nested) {
        return js_string(nested);
    }
    let direct = json::at(payload, "code");
    if json::truthy(direct) {
        js_string(direct)
    } else {
        String::new()
    }
}

fn oauth_token_endpoints(authorization_code: bool) -> [&'static str; 2] {
    if authorization_code {
        [TOKEN_ENDPOINT_LEGACY, TOKEN_ENDPOINT_API]
    } else {
        [TOKEN_ENDPOINT_API, TOKEN_ENDPOINT_LEGACY]
    }
}

fn oauth_endpoint_fallback(status: u16) -> bool {
    matches!(status, 404 | 405)
}

fn authorization_code_tokens_incomplete(payload: &Value) -> bool {
    let access_token = first_truthy(payload, &["access_token", "accessToken"])
        .as_str()
        .unwrap_or("")
        .trim();
    let refresh_token = first_truthy(payload, &["refresh_token", "refreshToken"])
        .as_str()
        .unwrap_or("")
        .trim();
    access_token.is_empty() || refresh_token.is_empty()
}

fn detail_to_message(detail: &Value, status: u16) -> String {
    if let Some(text) = detail.as_str() {
        return text.to_owned();
    }
    if json::truthy(detail)
        && let Ok(encoded) = serde_json::to_string(detail)
    {
        return encoded;
    }
    format!("http_{status}")
}

fn js_string(value: &Value) -> String {
    if !json::truthy(value) {
        return String::new();
    }
    js_to_string(value)
}

fn js_to_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => js_number_text(number),
        Value::Bool(flag) => flag.to_string(),
        Value::Null => "null".to_owned(),
        Value::Array(items) => items
            .iter()
            .map(|item| {
                if item.is_null() {
                    String::new()
                } else {
                    js_to_string(item)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

fn js_number_text(number: &serde_json::Number) -> String {
    if let Some(value) = number.as_i64() {
        return value.to_string();
    }
    if let Some(value) = number.as_u64() {
        return value.to_string();
    }
    if let Some(value) = number.as_f64() {
        if value == 0.0 {
            return "0".to_owned();
        }
        if value.fract() == 0.0 && value.abs() < 1e21 {
            return format!("{value:.0}");
        }
        return value.to_string();
    }
    number.to_string()
}

fn js_number(value: &Value) -> Option<f64> {
    let number = match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => {
            let text = text.trim();
            if text.is_empty() {
                Some(0.0)
            } else {
                text.parse::<f64>().ok()
            }
        }
        Value::Bool(flag) => Some(if *flag { 1.0 } else { 0.0 }),
        Value::Null => Some(0.0),
        Value::Array(items) => match items.as_slice() {
            [] => Some(0.0),
            [item] => js_number(item),
            _ => None,
        },
        Value::Object(_) => None,
    }?;
    number.is_finite().then_some(number)
}

fn non_null_number(value: &Value, key: &str) -> Option<f64> {
    value
        .get(key)
        .filter(|value| !value.is_null())
        .and_then(js_number)
}

fn number_value(number: f64) -> Value {
    if !number.is_finite() {
        return Value::Null;
    }
    if number.fract() == 0.0 {
        let text = format!("{number:.0}");
        if let Ok(integer) = text.parse::<i64>() {
            return json!(integer);
        }
        if let Ok(integer) = text.parse::<u64>() {
            return json!(integer);
        }
    }
    serde_json::Number::from_f64(number).map_or(Value::Null, Value::Number)
}

fn count_as_f64(count: usize) -> f64 {
    format!("{count}").parse::<f64>().unwrap_or(f64::MAX)
}

fn timeout_ms(options: &Value, default_ms: u64) -> u64 {
    let value = json::num(options, "timeoutMs").or_else(|| json::num(options, "timeout_ms"));
    match value {
        Some(value) if value > 0.0 => {
            let rounded = value.min(MAXIMUM_TIMEOUT_MS).round().max(1.0);
            format!("{rounded:.0}").parse::<u64>().unwrap_or(default_ms)
        }
        _ => default_ms,
    }
}

fn quota_from_window(window: &Value) -> Value {
    match json::num(window, "usedPercent") {
        Some(used) => number_value((100.0 - used).max(0.0).round()),
        None => Value::Null,
    }
}

fn nullable_number(record: &Value, keys: &[&str]) -> Value {
    let raw = first_non_null(record, keys);
    if raw.is_null() || raw.as_str() == Some("") {
        return Value::Null;
    }
    match js_number(raw) {
        Some(number) => number_value(number),
        None => Value::Null,
    }
}

fn observed_seat_type(value: &Value) -> Value {
    let coerced = Value::String(js_string(value));
    crate::policy::observed_seat_type(&coerced).map_or(Value::Null, |seat| json!(seat))
}

fn normalize_member_role(value: &Value) -> String {
    let text = js_string(value).to_lowercase();
    let mut normalized = String::with_capacity(text.len());
    let mut in_separator = false;
    for character in text.chars() {
        if character.is_whitespace() || character == '_' || character == '\u{feff}' {
            if !in_separator {
                normalized.push('-');
                in_separator = true;
            }
        } else {
            normalized.push(character);
            in_separator = false;
        }
    }
    normalized
}

fn decode_base64_url(value: &str) -> Option<Vec<u8>> {
    let normalized = value.replace('-', "+").replace('_', "/");
    let trimmed = normalized.trim_end_matches('=');
    let mut padded = String::with_capacity(trimmed.len().saturating_add(3));
    padded.push_str(trimmed);
    while !padded.len().is_multiple_of(4) {
        padded.push('=');
    }
    base64::engine::general_purpose::STANDARD
        .decode(padded.as_bytes())
        .ok()
}

fn iso_from_seconds(seconds: f64) -> Option<String> {
    let milliseconds = (seconds * 1000.0).trunc();
    if !milliseconds.is_finite() || milliseconds.abs() > 8.64e15 {
        return None;
    }
    let milliseconds = format!("{milliseconds:.0}").parse::<i64>().ok()?;
    chrono::DateTime::from_timestamp_millis(milliseconds)
        .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

fn encode_form(form: &Value) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    if let Some(object) = form.as_object() {
        for (key, value) in object {
            serializer.append_pair(key, &js_to_string(value));
        }
    }
    serializer.finish()
}

fn encode_uri_component(text: &str) -> String {
    const ENCODE_SET: &percent_encoding::AsciiSet = &percent_encoding::CONTROLS
        .add(b' ')
        .add(b'"')
        .add(b'#')
        .add(b'$')
        .add(b'%')
        .add(b'&')
        .add(b'+')
        .add(b',')
        .add(b'/')
        .add(b':')
        .add(b';')
        .add(b'<')
        .add(b'=')
        .add(b'>')
        .add(b'?')
        .add(b'@')
        .add(b'[')
        .add(b'\\')
        .add(b']')
        .add(b'^')
        .add(b'`')
        .add(b'{')
        .add(b'|')
        .add(b'}');
    percent_encoding::utf8_percent_encode(text, ENCODE_SET).to_string()
}

fn truncate_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

fn split_js_lines(value: &str) -> impl Iterator<Item = &str> {
    value.split(['\n', '\r', '\u{2028}', '\u{2029}'])
}

fn line_contains_ordered(line: &str, first: &[&str], second: &[&str]) -> bool {
    first
        .iter()
        .any(|word| line_mentions_followed_by_keyword(line, word, second))
}

fn contains_account_ban(message: &str) -> bool {
    const DIRECT: &[&str] = &[
        "account_deactivated",
        "account disabled",
        "account has been deleted",
        "account has been deactivated",
        "account has been disabled",
        "account has been suspended",
        "account has been banned",
        "account has been terminated",
        "账号已停用",
        "账户已停用",
        "账号已被删除",
        "账户已被删除",
        "账号已封",
        "账号被封",
        "封号",
        "被封禁",
        "账户被封",
        "停用",
    ];
    let lower = message.to_lowercase();
    if DIRECT.iter().any(|pattern| lower.contains(pattern)) {
        return true;
    }
    const STATES: &[&str] = &[
        "suspended",
        "banned",
        "terminated",
        "deactivated",
        "disabled",
    ];
    for line in split_js_lines(&lower) {
        if line_mentions_followed_by_keyword(line, "account", STATES)
            || line_mentions_followed_by_keyword(line, "user", STATES)
        {
            return true;
        }
    }
    false
}

fn line_mentions_followed_by_keyword(line: &str, word: &str, keywords: &[&str]) -> bool {
    let mut search_from = 0usize;
    while search_from <= line.len() {
        let Some(tail) = line.get(search_from..) else {
            break;
        };
        let Some(found) = tail.find(word) else {
            break;
        };
        let after = search_from.saturating_add(found).saturating_add(word.len());
        if let Some(rest) = line.get(after..)
            && keywords.iter().any(|keyword| rest.contains(keyword))
        {
            return true;
        }
        if after >= line.len() {
            break;
        }
        search_from = after;
    }
    false
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing,
        clippy::string_slice
    )]

    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use serde_json::json;

    use super::{
        access_token_claims, authorization_code_tokens_incomplete, chat_gpt_headers,
        default_target_route, detail_to_message, ensure_text_content_type, error_code_value,
        explicit_account_ban_message, fetch_error_detail, headers_from_value,
        oauth_endpoint_fallback, oauth_error_code, oauth_token_endpoints, read_window,
    };

    fn ban_message(value: &serde_json::Value) -> String {
        explicit_account_ban_message(&[value])
    }

    fn header<'a>(headers: &'a [(String, Vec<u8>)], name: &str) -> Option<&'a [u8]> {
        headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_slice())
    }

    #[test]
    fn headers_match_original_defaults_and_overrides() {
        let defaults = chat_gpt_headers("TOKEN", "ACCOUNT", "/target", "/route", &json!({}));
        assert_eq!(defaults["accept"], "application/json, */*");
        assert_eq!(defaults["authorization"], "Bearer TOKEN");
        assert_eq!(defaults["chatgpt-account-id"], "ACCOUNT");
        assert_eq!(defaults["origin"], "https://chatgpt.com");
        assert_eq!(defaults["referer"], "https://chatgpt.com/admin/members");
        assert_eq!(defaults["x-openai-target-path"], "/target");
        assert_eq!(defaults["x-openai-target-route"], "/route");
        assert!(defaults.get("cookie").is_none());
        assert!(defaults.get("content-type").is_none());
        assert!(
            defaults["oai-device-id"]
                .as_str()
                .is_some_and(|value| !value.is_empty())
        );

        let anonymous = chat_gpt_headers("", "", "/target", "/route", &json!({}));
        assert!(anonymous.get("authorization").is_none());
        assert!(anonymous.get("chatgpt-account-id").is_none());

        let overridden = chat_gpt_headers(
            "TOKEN",
            "ACCOUNT",
            "/target",
            "/route",
            &json!({
                "cookie": "session=1",
                "content-type": "application/json",
                "referer": "https://example.test/custom",
                "oai-device-id": "fixed-device",
                "x-openai-target-route": "/custom"
            }),
        );
        assert_eq!(overridden["cookie"], "session=1");
        assert_eq!(overridden["content-type"], "application/json");
        assert_eq!(overridden["referer"], "https://example.test/custom");
        assert_eq!(overridden["oai-device-id"], "fixed-device");
        assert_eq!(overridden["x-openai-target-route"], "/custom");

        let empty_device = chat_gpt_headers(
            "TOKEN",
            "ACCOUNT",
            "/target",
            "/route",
            &json!({"oai-device-id": ""}),
        );
        assert_eq!(empty_device["oai-device-id"], "");

        let serialized = headers_from_value(&json!({
            "x-null": null,
            "x-array": ["a", "b"],
            "x-bool": false
        }));
        assert_eq!(header(&serialized, "x-null"), Some(b"null".as_slice()));
        assert_eq!(header(&serialized, "x-array"), Some(b"a,b".as_slice()));
        assert_eq!(header(&serialized, "x-bool"), Some(b"false".as_slice()));
    }

    #[test]
    fn adds_text_content_type_only_when_absent() {
        let mut headers = headers_from_value(&json!({"accept": "application/json"}));
        ensure_text_content_type(&mut headers);
        assert_eq!(
            header(&headers, "content-type"),
            Some(b"text/plain;charset=UTF-8".as_slice())
        );

        let mut explicit = headers_from_value(&json!({"Content-Type": "application/json"}));
        ensure_text_content_type(&mut explicit);
        assert_eq!(explicit.len(), 1);
        assert_eq!(
            header(&explicit, "content-type"),
            Some(b"application/json".as_slice())
        );
    }

    #[test]
    fn derives_target_route_like_original_replace() {
        assert_eq!(
            default_target_route("/backend-api/accounts/acct/users?x=1"),
            "/backend-api/accounts/{account_id}/users?x=1"
        );
        assert_eq!(
            default_target_route("/backend-api/subscriptions?account_id=acct"),
            "/{account_id}/subscriptions?account_id=acct"
        );
        assert_eq!(
            default_target_route("/users/foo/users"),
            "/users/{account_id}/users"
        );
        assert_eq!(default_target_route("/foo/users"), "/{account_id}/users");
        assert_eq!(
            default_target_route("/api/auth/session?x=1"),
            "/api/auth/session?x=1"
        );
    }

    #[test]
    fn error_detail_and_code_precedence_match_original() {
        let payload = json!({
            "detail": "detail",
            "error_description": "description",
            "error": {"message": "inner", "code": "inner_code"},
            "message": "top",
            "code": "surface_code"
        });
        assert_eq!(
            detail_to_message(fetch_error_detail(&payload), 400),
            "detail"
        );
        assert_eq!(error_code_value(&payload), "surface_code");
        assert_eq!(oauth_error_code(&payload), "inner_code");

        for (payload, expected) in [
            (json!({"error_description": "description"}), "description"),
            (json!({"error": {"message": "inner"}}), "inner"),
            (json!({"error": {"code": "inner_code"}}), "inner_code"),
            (json!({"error": "plain"}), "plain"),
            (json!({"message": "top"}), "top"),
        ] {
            assert_eq!(
                detail_to_message(fetch_error_detail(&payload), 400),
                expected
            );
        }
        assert_eq!(
            detail_to_message(fetch_error_detail(&json!({"raw": "raw body"})), 403),
            "http_403"
        );
        assert_eq!(oauth_error_code(&json!({"code": "direct"})), "direct");
    }

    #[test]
    fn quota_window_clamps_percent_and_parses_reset_fields() {
        let window = read_window(&json!({
            "used_percent": -3,
            "reset_seconds": "30",
            "reset_time": "2026-12-15T00:00:00.000Z",
            "window_minutes": "300"
        }));
        assert_eq!(window["usedPercent"], 0);
        assert_eq!(window["resetAfterSeconds"], 30);
        assert_eq!(window["resetAt"], "2026-12-15T00:00:00.000Z");
        assert_eq!(window["windowMinutes"], 300);

        let high = read_window(&json!({
            "usedPercent": 150,
            "reset_at": null,
            "resetAt": "later",
            "windowMinutes": "invalid"
        }));
        assert_eq!(high["usedPercent"], 100);
        assert_eq!(high["resetAt"], "later");
        assert!(high["windowMinutes"].is_null());

        assert_eq!(
            read_window(&json!(7)),
            json!({"usedPercent": null, "resetAfterSeconds": null})
        );
    }

    #[test]
    fn jwt_claims_read_auth_scope_and_convert_expiry() {
        let payload = json!({
            "email": "user@example.test",
            "client_id": "client-id",
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "account-id",
                "chatgpt_user_id": "user-id",
                "chatgpt_plan_type": "team"
            },
            "exp": 1_700_000_000
        });
        let encoded = URL_SAFE_NO_PAD.encode(payload.to_string());
        let token = format!("header.{encoded}.signature");
        let claims = access_token_claims(&token);
        assert_eq!(claims["email"], "user@example.test");
        assert_eq!(claims["clientId"], "client-id");
        assert_eq!(claims["accountId"], "account-id");
        assert_eq!(claims["userId"], "user-id");
        assert_eq!(claims["planType"], "team");
        assert_eq!(claims["expiresAt"], "2023-11-14T22:13:20.000Z");

        let invalid = access_token_claims("not-a-jwt");
        assert_eq!(invalid["email"], "");
        assert!(invalid["expiresAt"].is_null());
    }

    #[test]
    fn oauth_exchange_and_refresh_use_only_the_assigned_native_identity() {
        let profile = crate::rs::OAuthClientProfile {
            originator: "test-app".to_owned(),
            user_agent: "test-app/1.0".to_owned(),
            desktop_version: None,
        };
        for exchange in [false, true] {
            let headers = super::oauth_token_headers(&profile, exchange);
            assert_eq!(
                header(&headers, "user-agent"),
                Some(profile.user_agent.as_bytes())
            );
            assert_eq!(
                header(&headers, "originator"),
                Some(profile.originator.as_bytes())
            );
            assert_eq!(header(&headers, "accept-language").is_some(), exchange);
            assert!(!headers.iter().any(|(name, _)| name.starts_with("sec-ch-")));
        }
    }

    #[test]
    fn oauth_endpoint_order_and_completeness_follow_grant_type() {
        assert_eq!(
            oauth_token_endpoints(true),
            [
                "https://auth.openai.com/oauth/token",
                "https://auth.openai.com/api/oauth/oauth2/token"
            ]
        );
        assert_eq!(
            oauth_token_endpoints(false),
            [
                "https://auth.openai.com/api/oauth/oauth2/token",
                "https://auth.openai.com/oauth/token"
            ]
        );
        assert!(oauth_endpoint_fallback(404));
        assert!(oauth_endpoint_fallback(405));
        assert!(!oauth_endpoint_fallback(429));
        assert!(!oauth_endpoint_fallback(500));

        assert!(authorization_code_tokens_incomplete(
            &json!({"access_token": "access"})
        ));
        assert!(authorization_code_tokens_incomplete(
            &json!({"refresh_token": "refresh"})
        ));
        assert!(!authorization_code_tokens_incomplete(
            &json!({"access_token": "access", "refresh_token": "refresh"})
        ));
    }

    #[test]
    fn detects_every_team_api_ban_pattern() {
        let mut cases = vec![
            "account_deactivated".to_owned(),
            "account disabled".to_owned(),
            "ACCOUNT DISABLED".to_owned(),
        ];
        for state in [
            "deleted",
            "deactivated",
            "disabled",
            "suspended",
            "banned",
            "terminated",
        ] {
            cases.push(format!("account has been {state}"));
        }
        for state in [
            "suspended",
            "banned",
            "terminated",
            "deactivated",
            "disabled",
        ] {
            cases.push(format!("account retry {state}"));
            cases.push(format!("user retry {state}"));
        }
        cases.extend([
            "账号已停用".to_owned(),
            "账户已停用".to_owned(),
            "账号已被删除".to_owned(),
            "账户已被删除".to_owned(),
            "账号已封".to_owned(),
            "账号被封".to_owned(),
            "封号".to_owned(),
            "被封禁".to_owned(),
            "账户被封".to_owned(),
            "停用".to_owned(),
        ]);
        for message in cases {
            let value = json!(message.as_str());
            assert!(!ban_message(&value).is_empty(), "未命中：{message}");
        }
    }

    #[test]
    fn ignores_unrelated_and_newline_crossing_text() {
        for message in [
            "token expired, please sign in again",
            "rate limit exceeded",
            "workspace deactivated",
            "account\nbanned",
            "user\r\ndisabled",
            "account\u{2028}terminated",
            "account\u{2029}disabled",
            "user status active",
        ] {
            let value = json!(message);
            assert!(ban_message(&value).is_empty(), "误命中：{message}");
        }
    }

    #[test]
    fn reads_object_message_fields() {
        let value = json!({ "message": "Account disabled", "code": "account_disabled" });
        assert_eq!(ban_message(&value), "Account disabled");

        let code_only = json!({ "message": "", "code": "account disabled" });
        assert_eq!(ban_message(&code_only), "account disabled");

        let array_value = json!({ "errorCode": ["account disabled"] });
        assert_eq!(ban_message(&array_value), "account disabled");

        let first = json!({"message": "token expired"});
        let second = json!({"errorCode": "user banned"});
        assert_eq!(
            explicit_account_ban_message(&[&first, &second]),
            "user banned"
        );
    }
}
