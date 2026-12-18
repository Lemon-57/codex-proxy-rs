//! Team 管理接口的路由表与定时维护心跳

use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use gateway_fleet_kit::{ErrorCode, Fault};
use serde_json::Value;

use crate::{
    TeamService, accounts, auth, batch, gateway, join, json, managers, members, model, policy,
    refill, sync, transfer,
};

macro_rules! json {
    ($($tokens:tt)+) => {
        serde_json::json!($($tokens)+)
    };
}

static MAINTENANCE_STARTED: Mutex<Option<Instant>> = Mutex::new(None);

fn http_fault(status: u16, message: &str) -> Fault {
    let mut fault = Fault::new(ErrorCode::Rejected, message);
    fault.http_status = Some(status);
    fault
}

fn bad_request(message: &str) -> Fault {
    http_fault(400, message)
}

fn not_found(message: &str) -> Fault {
    http_fault(404, message)
}

/// 结果对象 `{ok:false,...}` 或 `status >= 400` 转为 `Fault`，其余原样返回
fn finish(result: Value) -> Result<Value, Fault> {
    let status = json::status(&result);
    if matches!(status, 202 | 207) {
        return Ok(result);
    }
    let failed = json::at(&result, "ok").as_bool() == Some(false) || status >= 400;
    if !failed {
        return Ok(result);
    }
    let mut message = json::text(&result, "message");
    if message.is_empty() {
        message = json::text(&result, "code");
    }
    if message.is_empty() {
        message = "操作失败".to_owned();
    }
    Err(http_fault(if status == 0 { 400 } else { status }, &message))
}

fn parse_body(body: &[u8]) -> Result<Value, Fault> {
    if body.is_empty() {
        return Ok(json!({}));
    }
    let value: Value =
        serde_json::from_slice(body).map_err(|_| bad_request("请求体不是有效的 JSON"))?;
    if !value.is_object() {
        return Err(bad_request("请求体必须是 JSON 对象"));
    }
    Ok(value)
}

fn decode_uri_segment(value: &str) -> String {
    percent_encoding::percent_decode_str(value)
        .decode_utf8_lossy()
        .into_owned()
}

fn decode_query_component(value: &str) -> String {
    let replaced = value.replace('+', " ");
    percent_encoding::percent_decode_str(&replaced)
        .decode_utf8_lossy()
        .into_owned()
}

fn path_segments(path: &str) -> Vec<String> {
    path.split('/')
        .filter(|segment| !segment.is_empty())
        .map(decode_uri_segment)
        .collect()
}

fn query_get(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let mut parts = pair.splitn(2, '=');
        let name = parts.next().map(decode_query_component).unwrap_or_default();
        if name != key {
            continue;
        }
        let value = parts.next().map(decode_query_component).unwrap_or_default();
        return Some(value);
    }
    None
}

fn query_has(query: &str, key: &str) -> bool {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .any(|pair| {
            pair.split('=')
                .next()
                .map(decode_query_component)
                .is_some_and(|name| name == key)
        })
}

fn query_first_non_empty(query: &str, key: &str) -> Option<String> {
    query_get(query, key).filter(|value| !value.is_empty())
}

/// `Number.parseInt(text, 10)`：只接受可选符号加十进制数字前缀
fn parse_int_prefix(value: &str) -> Option<f64> {
    let mut chars = value.trim_start().chars().peekable();
    let mut sign = 1.0;
    if let Some(&first) = chars.peek()
        && (first == '+' || first == '-')
    {
        if first == '-' {
            sign = -1.0;
        }
        chars.next();
    }
    let mut digits = String::new();
    while let Some(&character) = chars.peek() {
        if character.is_ascii_digit() {
            digits.push(character);
            chars.next();
        } else {
            break;
        }
    }
    if digits.is_empty() {
        return None;
    }
    let number = digits.parse::<f64>().ok()? * sign;
    number.is_finite().then_some(number)
}

#[allow(clippy::cast_possible_truncation)]
fn clamp_f64_to_i64(value: f64, minimum: f64, maximum: f64) -> i64 {
    let clamped = value.trunc().clamp(minimum, maximum);
    clamped as i64
}

async fn backfill_ban_evidence(service: &Arc<TeamService>, body: Value) -> Result<Value, Fault> {
    if json::at(&body, "confirm").as_bool() != Some(true) {
        return Err(bad_request("需要确认后才能回填封禁证据"));
    }
    let mut request_ids = Vec::new();
    for value in json::arr(&body, "requestIds") {
        let Some(value) = value.as_str() else {
            continue;
        };
        let request_id = value.trim().to_owned();
        if request_id.is_empty() || request_ids.contains(&request_id) {
            continue;
        }
        request_ids.push(request_id);
        if request_ids.len() > 50 {
            return Err(bad_request("一次最多回填 50 条封禁证据"));
        }
    }
    if request_ids.is_empty() {
        return Err(bad_request("请指定明确的重新授权任务"));
    }
    let states = service.ctx.reauth.reauth_jobs(request_ids.clone()).await?;
    let result = service
        .with_state(move |_ctx, st| {
            Box::pin(async move {
                crate::reauth_link::backfill_explicit_bans(st, &request_ids, &states)
            })
        })
        .await?;
    finish(result)
}

fn number_value(number: f64) -> Value {
    if !number.is_finite() {
        return Value::Null;
    }
    if number.fract() == 0.0 && (-9.0e15..=9.0e15).contains(&number) {
        #[allow(clippy::cast_possible_truncation)]
        let integer = number as i64;
        json!(integer)
    } else {
        json!(number)
    }
}

fn number_or_null(value: &Value) -> Value {
    json::num_of(value).map_or(Value::Null, number_value)
}

fn js_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        _ => String::new(),
    }
}

fn first_truthy_string(values: &[&Value]) -> String {
    for value in values {
        if json::truthy(value) {
            return js_string(value);
        }
    }
    String::new()
}

fn unique_ids(value: &Value, limit: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    if let Some(items) = value.as_array() {
        for item in items {
            let id = json::text_of(item);
            if id.is_empty() || !seen.insert(id.clone()) {
                continue;
            }
            ids.push(id);
            if ids.len() >= limit {
                break;
            }
        }
    }
    ids
}

fn public_state_no_history(st: &crate::core::State) -> Value {
    let mut view = model::public_state(st);
    json::del(&mut view, "history");
    view
}

fn text_or_null(value: &Value, key: &str) -> Value {
    let found = json::text(value, key);
    if found.is_empty() {
        Value::Null
    } else {
        json!(found)
    }
}

fn status_or(value: &Value, fallback: u16) -> u16 {
    let status = json::status(value);
    if status == 0 { fallback } else { status }
}

async fn snapshot_exists(
    service: &Arc<TeamService>,
    collection: &str,
    id: &str,
) -> Result<bool, Fault> {
    let snapshot = service.snapshot().await?;
    Ok(json::arr(&snapshot, collection)
        .iter()
        .any(|item| json::text(item, "id") == id))
}

async fn ensure_mother_exists(service: &Arc<TeamService>, id: &str) -> Result<(), Fault> {
    if id.is_empty() {
        return Err(bad_request("缺少母号 ID"));
    }
    if !snapshot_exists(service, "mothers", id).await? {
        return Err(not_found("母号不存在"));
    }
    Ok(())
}

async fn ensure_child_exists(service: &Arc<TeamService>, id: &str) -> Result<(), Fault> {
    if id.is_empty() {
        return Err(bad_request("缺少 Free 账号 ID"));
    }
    if !snapshot_exists(service, "children", id).await? {
        return Err(not_found("Free 账号不存在"));
    }
    Ok(())
}

async fn get_state(service: &Arc<TeamService>, query: &str) -> Result<Value, Fault> {
    let include_history = !matches!(
        query_get(query, "includeHistory")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "false" | "0" | "no"
    );
    let snapshot = service.snapshot().await?;
    let overview = query_get(query, "view").as_deref() == Some("overview");
    let mut view = if overview {
        model::team_overview(&snapshot, query_get(query, "detailTeamId").as_deref())
    } else {
        snapshot.as_ref().clone()
    };
    if !include_history {
        json::del(&mut view, "history");
    }
    let polling = query_get(query, "polling").as_deref() == Some("true");
    gateway::project_directory(&service.ctx, &mut view, polling).await;
    if overview {
        json::del(&mut view, "settings");
    }
    Ok(view)
}

async fn get_history(service: &Arc<TeamService>, query: &str) -> Result<Value, Fault> {
    let snapshot = service.snapshot().await?;
    let all = json::at(snapshot.as_ref(), "history")
        .as_array()
        .cloned()
        .unwrap_or_default();
    let has_pagination = ["page", "pageSize", "page_size", "limit", "offset"]
        .iter()
        .any(|key| query_has(query, key));
    if !has_pagination {
        return Ok(Value::Array(all));
    }
    let requested_page =
        parse_int_prefix(&query_first_non_empty(query, "page").unwrap_or_else(|| "1".to_owned()));
    let page_size_text = query_first_non_empty(query, "pageSize")
        .or_else(|| query_first_non_empty(query, "page_size"))
        .or_else(|| query_first_non_empty(query, "limit"))
        .unwrap_or_else(|| "20".to_owned());
    let page_size = parse_int_prefix(&page_size_text)
        .map_or(20.0, |value| clamp_f64_to_i64(value, 1.0, 200.0) as f64);
    let total = i64::try_from(all.len()).unwrap_or(i64::MAX);
    #[allow(clippy::cast_possible_truncation)]
    let page_size_i = page_size as i64;
    let total_pages = if total <= page_size_i {
        1
    } else {
        (total + page_size_i - 1) / page_size_i
    };
    let requested_offset = parse_int_prefix(&query_get(query, "offset").unwrap_or_default());
    let offset_page = requested_offset.map(|value| (value.max(0.0) / page_size).floor() + 1.0);
    let page_value = if requested_page.is_some() && !query_has(query, "offset") {
        requested_page.unwrap_or(1.0)
    } else {
        offset_page.unwrap_or(1.0)
    };
    #[allow(clippy::cast_precision_loss)]
    let total_pages_f = total_pages as f64;
    let page = clamp_f64_to_i64(page_value, 1.0, total_pages_f);
    let start = (page - 1) * page_size_i;
    let start_usize = usize::try_from(start.max(0)).unwrap_or(usize::MAX);
    let page_size_usize = usize::try_from(page_size_i.max(0)).unwrap_or(0);
    let items = all
        .iter()
        .skip(start_usize)
        .take(page_size_usize)
        .cloned()
        .collect::<Vec<_>>();
    Ok(json!({
        "items": items,
        "page": page,
        "pageSize": page_size_i,
        "offset": start,
        "limit": page_size_i,
        "total": total,
        "totalPages": total_pages,
        "hasPreviousPage": page > 1,
        "hasNextPage": page < total_pages,
    }))
}

async fn patch_settings(service: &Arc<TeamService>, body: Value) -> Result<Value, Fault> {
    let result = service
        .with_state(move |_ctx, st| {
            Box::pin(async move {
                let allowed = [
                    "autoRefill",
                    "promoteJoinedAccounts",
                    "threshold",
                    "checkInterval",
                    "concurrency",
                    "kickOnExhausted",
                    "kickWindow",
                    "kickAfterHours",
                ];
                for key in allowed {
                    let Some(value) = body.get(key) else {
                        continue;
                    };
                    match key {
                        "autoRefill" | "promoteJoinedAccounts" | "kickOnExhausted" => {
                            json::set(&mut st.settings, key, json!(json::truthy(value)));
                        }
                        "kickWindow" => {
                            let fallback = {
                                let current = json::text(&st.settings, "kickWindow");
                                if current.is_empty() {
                                    "5h".to_owned()
                                } else {
                                    current
                                }
                            };
                            let next = model::normalize_kick_window(value, &fallback);
                            json::set(&mut st.settings, key, json!(next));
                        }
                        "kickAfterHours" => {
                            let fallback = json::int(&st.settings, "kickAfterHours").unwrap_or(12);
                            let next = model::normalize_kick_after_hours(value, fallback);
                            json::set(&mut st.settings, key, json!(next));
                        }
                        "concurrency" => {
                            let fallback = json::int(&st.settings, "concurrency").unwrap_or(3);
                            let next = model::normalize_concurrency(value, fallback);
                            json::set(&mut st.settings, key, json!(next));
                        }
                        _ => {
                            let incoming = json::num_of(value).unwrap_or(0.0);
                            let previous = json::num(&st.settings, key).unwrap_or(0.0);
                            let chosen = if incoming == 0.0 { previous } else { incoming };
                            json::set(&mut st.settings, key, number_value(chosen.max(1.0)));
                        }
                    }
                }
                st.add_history("更新设置", "自动化策略已更新", "success", &json!({}));
                let state = public_state_no_history(st);
                json!({
                    "settings": json::at(&state, "settings").clone(),
                    "state": state,
                })
            })
        })
        .await?;
    finish(result)
}

/// 网关分组设置：Free 池、Team 成员、母号三个分组与成员、母号账号的并发和权重
async fn patch_gateway(service: &Arc<TeamService>, body: Value) -> Result<Value, Fault> {
    let result = service
        .with_state(move |_ctx, st| {
            Box::pin(async move {
                let current = json::at(&st.settings, "gateway").clone();
                let next = match gateway::apply_patch(&current, &body) {
                    Ok(next) => next,
                    Err(error) => return error,
                };
                json::set(&mut st.settings, "gateway", next);
                st.add_history("更新网关分组", "网关分组设置已更新", "success", &json!({}));
                let state = public_state_no_history(st);
                json!({
                    "settings": json::at(&state, "settings").clone(),
                    "state": state,
                })
            })
        })
        .await?;
    finish(result)
}

async fn create_mother(service: &Arc<TeamService>, body: Value) -> Result<Value, Fault> {
    let result = service
        .with_state(move |_ctx, st| {
            Box::pin(async move {
                let imported = accounts::mother_from_imported_account(&body);
                let imported_team = if body.get("team").is_some() {
                    json::text(&body, "team")
                } else if json::truthy(json::at(&body, "accountId")) {
                    json::text(&body, "accountId")
                } else {
                    json::text(&imported, "team")
                };
                let mut mother = imported.clone();
                let id = if json::truthy(json::at(&body, "id")) {
                    js_string(json::at(&body, "id"))
                } else {
                    json::text(&imported, "id")
                };
                json::set(&mut mother, "id", json!(id));
                let email =
                    first_truthy_string(&[json::at(&body, "email"), json::at(&imported, "email")]);
                json::set(&mut mother, "email", json!(email));
                let name =
                    first_truthy_string(&[json::at(&body, "name"), json::at(&imported, "name")]);
                json::set(&mut mother, "name", json!(name));
                json::set(&mut mother, "team", json!(imported_team));
                let team_name = first_truthy_string(&[
                    json::at(&body, "teamName"),
                    json::at(&body, "displayName"),
                ]);
                let team_name = if team_name.is_empty() {
                    json::text(&imported, "teamName")
                } else {
                    team_name
                };
                json::set(&mut mother, "teamName", json!(team_name));
                let rotation_mode = if json::at(&body, "rotationMode").as_str() == Some("rotating")
                {
                    "rotating"
                } else {
                    "fixed"
                };
                json::set(&mut mother, "rotationMode", json!(rotation_mode));
                let rotation_input = body
                    .get("rotationEnabled")
                    .filter(|value| !value.is_null())
                    .cloned()
                    .unwrap_or_else(|| json::at(&imported, "rotationEnabled").clone());
                let rotation_enabled =
                    policy::normalize_team_rotation_enabled(&rotation_input, true);
                json::set(&mut mother, "rotationEnabled", json!(rotation_enabled));
                let invite_input = body
                    .get("inviteSeatType")
                    .filter(|value| !value.is_null())
                    .cloned()
                    .unwrap_or_else(|| json::at(&imported, "inviteSeatType").clone());
                let invite_seat_type = policy::normalize_invite_seat_type(&invite_input, "auto");
                json::set(&mut mother, "inviteSeatType", json!(invite_seat_type));
                let limit_input = body
                    .get("dailyRotationLimit")
                    .filter(|value| !value.is_null())
                    .cloned()
                    .unwrap_or_else(|| json::at(&imported, "dailyRotationLimit").clone());
                let limit_fallback = json::int(&imported, "dailyRotationLimit").unwrap_or(3);
                let daily_limit =
                    model::normalize_daily_rotation_limit(&limit_input, limit_fallback);
                json::set(&mut mother, "dailyRotationLimit", json!(daily_limit));
                let primary_owner_email = first_truthy_string(&[
                    json::at(&body, "primaryOwnerEmail"),
                    json::at(&imported, "primaryOwnerEmail"),
                    json::at(&body, "email"),
                    json::at(&imported, "email"),
                ]);
                json::set(&mut mother, "primaryOwnerEmail", json!(primary_owner_email));
                let seats = match body.get("seats") {
                    None | Some(Value::Null) => json::at(&imported, "seats").clone(),
                    Some(value) => number_or_null(value),
                };
                json::set(&mut mother, "seats", seats);
                let used = match body.get("used") {
                    None | Some(Value::Null) => json::at(&imported, "used").clone(),
                    Some(value) => number_or_null(value),
                };
                json::set(&mut mother, "used", used);
                json::set(&mut mother, "status", json!("unconfigured"));
                json::set(&mut mother, "lastCheck", Value::Null);
                if body.get("accountId").is_some() {
                    let account_id = if json::truthy(json::at(&body, "accountId")) {
                        json::text(&body, "accountId")
                    } else {
                        String::new()
                    };
                    json::set(&mut mother, "accountId", json!(account_id));
                }
                if json::truthy(json::at(&mother, "accountId")) {
                    let account_id = json::text(&mother, "accountId");
                    json::set(&mut mother, "team", json!(account_id));
                }
                let incoming_team_id = model::configured_team_id(&mother);
                let incoming_key = model::workspace_id_key(&incoming_team_id);
                let mother_email = json::text(&mother, "email").to_lowercase();
                let duplicate_index = st.mothers.iter().position(|item| {
                    if !incoming_team_id.is_empty() {
                        model::configured_team_key(item) == incoming_key
                    } else {
                        model::configured_team_id(item).is_empty()
                            && !mother_email.is_empty()
                            && !json::text(item, "email").is_empty()
                            && json::text(item, "email").to_lowercase() == mother_email
                    }
                });
                if let Some(index) = duplicate_index {
                    let existing_id = st
                        .mothers
                        .get(index)
                        .map(|item| json::text(item, "id"))
                        .unwrap_or_default();
                    let include_rotation = body.get("rotationEnabled").is_some()
                        || body.get("rotation_enabled").is_some();
                    if let Some(object) = mother.as_object()
                        && let Some(target) = st.mothers.get_mut(index)
                    {
                        for (key, value) in object {
                            if value.is_null() || value.as_str() == Some("") {
                                continue;
                            }
                            if key == "rotationEnabled" && !include_rotation {
                                continue;
                            }
                            json::set(target, key, value.clone());
                        }
                        json::set(target, "id", json!(existing_id));
                    }
                    let email = st
                        .mothers
                        .get(index)
                        .map(|item| json::text(item, "email"))
                        .unwrap_or_default();
                    st.add_history(
                        "更新母号",
                        &format!("{email} 已从导入记录更新"),
                        "success",
                        &json!({}),
                    );
                    return public_state_no_history(st);
                }
                let email = json::text(&mother, "email");
                st.mothers.push(mother);
                st.add_history(
                    "添加母号",
                    &format!("{email} 已加入母号列表"),
                    "success",
                    &json!({}),
                );
                public_state_no_history(st)
            })
        })
        .await?;
    finish(result)
}

async fn patch_mother(service: &Arc<TeamService>, id: String, body: Value) -> Result<Value, Fault> {
    let result = service
        .with_state(move |_ctx, st| {
            Box::pin(async move {
                let Some(mother) = model::find_mother(st, &id).cloned() else {
                    return json::fail(404, "mother_not_found", "母号不存在");
                };
                let fields = accounts::credential_fields(&body);
                let previous_team = model::canonical_team_id(&mother);
                let body_has_account_id = body.get("accountId").is_some();
                let body_has_team = body.get("team").is_some();
                let next_account_id: Option<String> = {
                    let from_fields = json::text(&fields, "accountId");
                    if !from_fields.is_empty() {
                        Some(from_fields)
                    } else {
                        let middle = if body_has_account_id {
                            json::text(&body, "accountId")
                        } else {
                            String::new()
                        };
                        if !middle.is_empty() {
                            Some(middle)
                        } else if body_has_team {
                            Some(json::text(&body, "team"))
                        } else if mother.get("accountId").is_some() {
                            Some(json::text(&mother, "accountId"))
                        } else {
                            None
                        }
                    }
                };
                let next_team: Option<String> = if body_has_team {
                    Some(json::text(&body, "team"))
                } else if body_has_account_id {
                    next_account_id.clone()
                } else if mother.get("team").is_some() {
                    Some(json::text(&mother, "team"))
                } else {
                    None
                };
                let mut prospective = mother.clone();
                if let Some(value) = &next_account_id {
                    json::set(&mut prospective, "accountId", json!(value));
                }
                if let Some(value) = &next_team {
                    json::set(&mut prospective, "team", json!(value));
                }
                let prospective_team_id = model::configured_team_id(&prospective);
                let workspace_changes = model::workspace_id_key(&previous_team)
                    != model::workspace_id_key(&prospective_team_id);
                if workspace_changes
                    && !model::seat_claim_entries_for_workspace(st, &mother).is_empty()
                {
                    return json::fail(
                        409,
                        "team_has_pending_seat_claims",
                        "该 Team 还有待确认的席位占位，不能更换工作区",
                    );
                }
                if !prospective_team_id.is_empty() {
                    let prospective_key = model::workspace_id_key(&prospective_team_id);
                    let exists_other = st.mothers.iter().any(|candidate| {
                        json::text(candidate, "id") != id
                            && model::configured_team_key(candidate) == prospective_key
                    });
                    if exists_other {
                        return json::fail(409, "team_workspace_exists", "该 Team 空间已存在");
                    }
                }
                let email_before = json::text(&mother, "email");
                st.update_mother(&id, |mother| {
                    for key in ["email", "name", "teamName", "displayName"] {
                        if let Some(value) = body.get(key) {
                            json::set(mother, key, value.clone());
                        }
                    }
                    if let Some(value) = body.get("seats") {
                        json::set(
                            mother,
                            "seats",
                            if value.is_null() {
                                Value::Null
                            } else {
                                number_or_null(value)
                            },
                        );
                    }
                    if body.get("primaryOwnerEmail").is_some() {
                        let mut primary = json::text(&body, "primaryOwnerEmail");
                        if primary.is_empty() {
                            primary = json::text(mother, "email");
                        }
                        json::set(mother, "primaryOwnerEmail", json!(primary));
                    }
                    if let Some(value) = &next_account_id {
                        json::set(mother, "accountId", json!(value));
                    }
                    if let Some(value) = &next_team {
                        let team = if !value.is_empty() {
                            value.clone()
                        } else {
                            let account_id = json::text(mother, "accountId");
                            if !account_id.is_empty() {
                                account_id
                            } else {
                                json::text(mother, "id")
                            }
                        };
                        json::set(mother, "team", json!(team));
                    }
                    if body.get("rotationMode").is_some() {
                        let rotating = json::at(&body, "rotationMode").as_str() == Some("rotating");
                        json::set(
                            mother,
                            "rotationMode",
                            json!(if rotating { "rotating" } else { "fixed" }),
                        );
                    }
                    if body.get("rotationEnabled").is_some() {
                        let fallback = json::at(mother, "rotationEnabled")
                            .as_bool()
                            .unwrap_or(true);
                        let next = policy::normalize_team_rotation_enabled(
                            json::at(&body, "rotationEnabled"),
                            fallback,
                        );
                        json::set(mother, "rotationEnabled", json!(next));
                    }
                    if body.get("inviteSeatType").is_some() {
                        let next = policy::normalize_invite_seat_type(
                            json::at(&body, "inviteSeatType"),
                            "auto",
                        );
                        json::set(mother, "inviteSeatType", json!(next));
                    }
                    if body.get("dailyRotationLimit").is_some() {
                        let fallback = json::int(mother, "dailyRotationLimit").unwrap_or(3);
                        let next = model::normalize_daily_rotation_limit(
                            json::at(&body, "dailyRotationLimit"),
                            fallback,
                        );
                        json::set(mother, "dailyRotationLimit", json!(next));
                    }
                    for key in [
                        "accessToken",
                        "refreshToken",
                        "password",
                        "totp",
                        "chatgptUserId",
                        "planType",
                    ] {
                        if json::truthy(json::at(&fields, key)) {
                            json::set(mother, key, json::at(&fields, key).clone());
                        }
                    }
                    if json::truthy(json::at(&fields, "accountId")) {
                        json::set(mother, "accountId", json::at(&fields, "accountId").clone());
                    }
                    model::promote_primary_owner(mother);
                    if json::truthy(json::at(mother, "accountId")) {
                        let account_id = json::text(mother, "accountId");
                        json::set(mother, "team", json!(account_id));
                    }
                });
                let new_team = st
                    .mother(&id)
                    .map(model::canonical_team_id)
                    .unwrap_or_default();
                let email = st
                    .mother(&id)
                    .map(|item| json::text(item, "email"))
                    .unwrap_or(email_before);
                accounts::migrate_team_memberships(st, &previous_team, &new_team);
                st.add_history(
                    "更新母号",
                    &format!("{email} 配置已更新"),
                    "success",
                    &json!({}),
                );
                public_state_no_history(st)
            })
        })
        .await?;
    finish(result)
}

async fn delete_mother(service: &Arc<TeamService>, id: String) -> Result<Value, Fault> {
    let result = service
        .with_state(move |_ctx, st| {
            Box::pin(async move {
                let Some(mother) = model::find_mother(st, &id).cloned() else {
                    return json::fail(404, "mother_not_found", "母号不存在");
                };
                if !model::seat_claim_entries_for_workspace(st, &mother).is_empty() {
                    return json::fail(
                        409,
                        "team_has_pending_seat_claims",
                        "该 Team 还有待确认的席位占位，不能删除",
                    );
                }
                let team_id = model::canonical_team_id(&mother);
                let keys = [
                    team_id.clone(),
                    json::text(&mother, "team"),
                    json::text(&mother, "accountId"),
                ]
                .into_iter()
                .filter(|value| !value.is_empty())
                .map(|value| model::workspace_id_key(&value))
                .collect::<Vec<_>>();
                let display_name = model::team_display_name(&mother);
                let mother_id = json::text(&mother, "id");
                let mut detached = 0i64;
                for child in &mut st.children {
                    let mut changed = false;
                    if let Some(history) = child
                        .get_mut("workspaceHistory")
                        .and_then(Value::as_array_mut)
                    {
                        for membership in history.iter_mut() {
                            let workspace = {
                                let team = json::text(membership, "team");
                                if team.is_empty() {
                                    json::text(membership, "workspaceId")
                                } else {
                                    team
                                }
                            };
                            if keys.contains(&model::workspace_id_key(&workspace))
                                && json::text(membership, "status") == "active"
                            {
                                json::set(membership, "status", json!("team_removed"));
                                json::set(membership, "removedAt", json!(json::now_iso()));
                                json::set(membership, "reason", json!("team_deleted_local"));
                                json::set(membership, "retryAfter", Value::Null);
                                json::set(membership, "rejoinEligible", json!(false));
                                changed = true;
                            }
                        }
                    }
                    if let Some(tokens) = child
                        .get_mut("workspaceTokens")
                        .and_then(Value::as_object_mut)
                    {
                        let remove = tokens
                            .keys()
                            .filter(|key| keys.contains(&model::workspace_id_key(key)))
                            .cloned()
                            .collect::<Vec<_>>();
                        for key in remove {
                            tokens.remove(&key);
                        }
                    }
                    let pending_key =
                        model::workspace_id_key(&json::text(child, "pendingWorkspaceId"));
                    if !pending_key.is_empty() && keys.contains(&pending_key) {
                        json::set(child, "pendingWorkspaceId", Value::Null);
                        json::set(child, "pendingInviteId", Value::Null);
                    }
                    let child_team_key = model::workspace_id_key(&json::text(child, "team"));
                    if changed || keys.contains(&child_team_key) {
                        let replacement = child
                            .get("workspaceHistory")
                            .and_then(Value::as_array)
                            .and_then(|history| {
                                history
                                    .iter()
                                    .find(|entry| {
                                        let workspace = {
                                            let team = json::text(entry, "team");
                                            if team.is_empty() {
                                                json::text(entry, "workspaceId")
                                            } else {
                                                team
                                            }
                                        };
                                        json::text(entry, "status") == "active"
                                            && !keys.contains(&model::workspace_id_key(&workspace))
                                    })
                                    .map(|entry| json::text(entry, "team"))
                                    .filter(|team| !team.is_empty())
                            });
                        json::set(
                            child,
                            "team",
                            replacement.map_or(Value::Null, |team| json!(team)),
                        );
                        if !sync::child_is_banned(child) {
                            let status = if json::truthy(json::at(child, "team")) {
                                "active"
                            } else if json::truthy(json::at(child, "accessToken")) {
                                "ready"
                            } else if json::truthy(json::at(child, "password")) {
                                "login_required"
                            } else {
                                "unconfigured"
                            };
                            json::set(child, "status", json!(status));
                        }
                    }
                    if changed {
                        detached += 1;
                    }
                }
                st.mothers
                    .retain(|item| json::text(item, "id") != mother_id);
                st.add_history(
                    "删除 Team",
                    &format!(
                        "{display_name} 已从本项目删除，解除 {detached} 个账号关联；未操作远端 Team"
                    ),
                    "success",
                    &json!({}),
                );
                json!({
                    "ok": true,
                    "deleted": { "id": mother_id, "teamId": team_id, "detached": detached },
                    "state": public_state_no_history(st),
                })
            })
        })
        .await?;
    finish(result)
}

/// 批量操作的结果状态：全部成功 200，部分成功 207，全部失败 502
fn batch_status(succeeded: usize, failed: usize) -> u16 {
    match (succeeded, failed) {
        (_, 0) => 200,
        (0, _) => 502,
        _ => 207,
    }
}

fn batch_final_outcome(
    succeeded: usize,
    failed: usize,
    blocked: usize,
    gateway_failed: usize,
) -> (bool, u16) {
    let ok = failed == 0 && blocked == 0 && gateway_failed == 0;
    (
        ok,
        batch_status(
            succeeded,
            failed
                .saturating_add(blocked)
                .saturating_add(gateway_failed),
        ),
    )
}

fn batch_message(succeeded: usize, failed: usize) -> String {
    if failed == 0 {
        format!("已完成 {succeeded} 个")
    } else {
        format!("成功 {succeeded} 个，失败 {failed} 个")
    }
}

fn kick_parts(result: &Value) -> (bool, u16, Value) {
    let status = json::status(result);
    if let Some(payload) = result.get("payload") {
        let effective_status = if status == 0 { 500 } else { status };
        let refused = json::at(payload, "ok").as_bool() == Some(false)
            || json::at(payload, "success").as_bool() == Some(false);
        return (
            effective_status == 200 && !refused,
            effective_status,
            payload.clone(),
        );
    }
    let refused = json::at(result, "ok").as_bool() == Some(false)
        || json::at(result, "success").as_bool() == Some(false);
    let ok = !refused && (json::ok(result) || status == 200);
    let effective_status = if status == 0 {
        if ok { 200 } else { 500 }
    } else {
        status
    };
    (ok, effective_status, result.clone())
}

fn merge_state_into_result(mut result: Value, st: &crate::core::State) -> Value {
    if result.is_object() {
        json::set(&mut result, "state", public_state_no_history(st));
        return result;
    }
    json::fail(500, "invalid_result", "上游返回格式异常")
}

fn merge_mother_into_result(mut result: Value, st: &crate::core::State, mother_id: &str) -> Value {
    if !result.is_object() {
        result = json::fail(500, "invalid_result", "上游返回格式异常");
    }
    let mother = st
        .mother(mother_id)
        .map(|mother| model::public_mother(st, mother))
        .unwrap_or(Value::Null);
    json::set(&mut result, "mother", mother);
    result
}

pub(crate) async fn route(
    service: &Arc<TeamService>,
    method: &str,
    path: &str,
    query: &str,
    body: &[u8],
) -> Result<Value, Fault> {
    let method = method.to_ascii_uppercase();
    let segments = path_segments(path);
    let body = if matches!(method.as_str(), "POST" | "PATCH" | "PUT") {
        parse_body(body)?
    } else {
        json!({})
    };
    match (method.as_str(), segments.as_slice()) {
        ("GET", [first]) if first.as_str() == "state" => get_state(service, query).await,
        ("GET", [first]) if first.as_str() == "history" => get_history(service, query).await,
        ("GET", [first]) if first.as_str() == "jobs" => Ok(json!({ "jobs": service.jobs() })),
        ("GET", [first, id]) if first.as_str() == "jobs" => {
            service.job(id).ok_or_else(|| not_found("任务不存在"))
        }
        ("POST", [first, id, action])
            if first.as_str() == "jobs" && action.as_str() == "cancel" =>
        {
            let job = service
                .cancel_job(id)
                .ok_or_else(|| not_found("任务不存在"))?;
            if json::text(&job, "status") == "running"
                && json::at(&job, "cancelRequested").as_bool() != Some(true)
            {
                return Err(http_fault(409, "这个任务只处理一项，开始后不能取消"));
            }
            Ok(job)
        }
        ("PATCH", [first]) if first.as_str() == "settings" => patch_settings(service, body).await,
        ("PATCH", [first]) if first.as_str() == "gateway" => patch_gateway(service, body).await,
        ("GET", [first, second]) if first.as_str() == "gateway" && second.as_str() == "groups" => {
            let result = service
                .with_state(|ctx, st| {
                    Box::pin(async move { gateway::group_overview(ctx, st).await })
                })
                .await?;
            finish(result)
        }
        ("POST", [first, second]) if first.as_str() == "gateway" && second.as_str() == "sync" => {
            Ok(
                service.spawn_job("gateway-sync", "同步网关账号", |ctx, st, job| {
                    Box::pin(async move { gateway::sync_all(ctx, st, job).await })
                }),
            )
        }
        ("POST", [first, second])
            if first.as_str() == "gateway" && second.as_str() == "migrate-legacy" =>
        {
            Ok(service.spawn_job(
                "gateway-migrate",
                "旧 Free 池账号入网关",
                |ctx, st, job| {
                    Box::pin(async move { batch::migrate_legacy_pool(ctx, st, job).await })
                },
            ))
        }
        (_, [first, ..]) if matches!(first.as_str(), "integrations" | "rs") => Err(not_found(
            "该旧接口已删除，请使用 /api/admin/fleet/team/gateway/ 下的接口",
        )),
        ("GET", [first, second, third])
            if first.as_str() == "teams"
                && second.as_str() == "transfer"
                && third.as_str() == "candidates" =>
        {
            let result = service
                .with_state(|_ctx, st| Box::pin(async move { transfer::transfer_candidates(st) }))
                .await?;
            finish(result)
        }
        ("POST", [first, second]) if first.as_str() == "teams" && second.as_str() == "transfer" => {
            if json::at(&body, "confirm").as_bool() != Some(true) {
                return Err(bad_request("需要确认后才能转移 Team"));
            }
            let mother_id = json::text(&body, "motherId");
            let child_id = json::text(&body, "childId");
            ensure_mother_exists(service, &mother_id).await?;
            ensure_child_exists(service, &child_id).await?;
            Ok(
                service.spawn_job("transfer", "转移 Team", move |ctx, st, job| {
                    Box::pin(async move {
                        transfer::run_team_transfer(ctx, st, &mother_id, &child_id, job).await
                    })
                }),
            )
        }
        ("POST", [first, second])
            if first.as_str() == "mothers" && second.as_str() == "discover" =>
        {
            if json::truthy(json::at(&body, "motherId")) {
                let mother_id = json::text(&body, "motherId");
                ensure_mother_exists(service, &mother_id).await?;
            }
            if json::truthy(json::at(&body, "childId")) {
                let child_id = json::text(&body, "childId");
                ensure_child_exists(service, &child_id).await?;
            }
            Ok(
                service.spawn_job("discover", "发现 Team 空间", move |ctx, st, _job| {
                    Box::pin(async move { accounts::discover_and_save_team(ctx, st, &body).await })
                }),
            )
        }
        ("POST", [first]) if first.as_str() == "mothers" => create_mother(service, body).await,
        ("PATCH", [first, id]) if first.as_str() == "mothers" => {
            patch_mother(service, id.clone(), body).await
        }
        ("DELETE", [first, id]) if first.as_str() == "mothers" => {
            delete_mother(service, id.clone()).await
        }
        ("POST", [first, id, action]) if first.as_str() == "mothers" => match action.as_str() {
            "recover" => {
                ensure_mother_exists(service, id).await?;
                let mother_id = id.clone();
                Ok(service.spawn_job(
                    "recover-manager",
                    "恢复 Team 管理凭据",
                    move |ctx, st, _job| {
                        Box::pin(async move {
                            let fields = accounts::credential_fields(&body);
                            st.update_mother(&mother_id, |mother| {
                                for key in ["email", "password", "totp"] {
                                    if json::truthy(json::at(&fields, key)) {
                                        json::set(mother, key, json::at(&fields, key).clone());
                                    }
                                }
                            });
                            let options = json!({
                                "force": true,
                                "allowCredentialLogin": true,
                                "primaryOnly": true,
                                "bypassCooldown": true,
                            });
                            let result =
                                managers::recover_team_manager_token(ctx, st, &mother_id, &options)
                                    .await;
                            let message = {
                                let message = json::text(&result, "message");
                                if !message.is_empty() {
                                    json!(message)
                                } else {
                                    let source = json::text(&result, "source");
                                    if !source.is_empty() {
                                        json!(source)
                                    } else {
                                        Value::Null
                                    }
                                }
                            };
                            let recovery = json!({
                                "ok": json::at(&result, "ok").as_bool() == Some(true),
                                "status": if json::truthy(json::at(&result, "status")) {
                                    json::at(&result, "status").clone()
                                } else {
                                    Value::Null
                                },
                                "code": if json::truthy(json::at(&result, "code")) {
                                    json::at(&result, "code").clone()
                                } else {
                                    Value::Null
                                },
                                "message": message,
                                "attemptedAt": json::now_iso(),
                            });
                            st.update_mother(&mother_id, |mother| {
                                json::set(mother, "lastManagerRecovery", recovery);
                            });
                            merge_mother_into_result(result, st, &mother_id)
                        })
                    },
                ))
            }
            "sync" => {
                ensure_mother_exists(service, id).await?;
                let mother_id = id.clone();
                Ok(service.spawn_job(
                    "sync-mother",
                    "同步 Team 空间",
                    move |ctx, st, _job| {
                        Box::pin(async move {
                            gateway::hydrate_team(ctx,st,&mother_id).await;
                            let query_value = if json::truthy(json::at(&body, "query")) {
                                json::at(&body, "query").clone()
                            } else {
                                json!("")
                            };
                            let options = json!({
                                "query": query_value,
                                "force": true,
                                "allowCredentialLogin": json::at(&body, "allowCredentialLogin").as_bool() != Some(false),
                            });
                            let result =
                                sync::sync_mother_workspace(ctx, st, &mother_id, &options).await;
                            merge_state_into_result(result, st)
                        })
                    },
                ))
            }
            "probe" => {
                ensure_mother_exists(service, id).await?;
                let mother_id = id.clone();
                Ok(service.spawn_job(
                    "probe-mother",
                    "探测 Team 母号",
                    move |ctx, st, _job| {
                        Box::pin(async move { sync::probe_mother(ctx, st, &mother_id).await })
                    },
                ))
            }
            "promote-members" => {
                ensure_mother_exists(service, id).await?;
                let ids = unique_ids(json::at(&body, "ids"), usize::MAX);
                if ids.is_empty() || ids.len() > 100 {
                    return Err(bad_request("请选择 1–100 个要提升的成员"));
                }
                let values = ids.into_iter().map(Value::String).collect::<Vec<_>>();
                let mother_id = id.clone();
                Ok(service.spawn_job(
                    "promote-members",
                    "提升 Team 成员为所有者",
                    move |ctx, st, _job| {
                        Box::pin(async move {
                            members::promote_selected_team_members(ctx, st, &mother_id, &values)
                                .await
                        })
                    },
                ))
            }
            _ => Err(not_found("接口不存在")),
        },
        ("POST", [first, id, third, fourth])
            if first.as_str() == "mothers"
                && third.as_str() == "owners"
                && fourth.as_str() == "normalize" =>
        {
            ensure_mother_exists(service, id).await?;
            let mother_id = id.clone();
            Ok(service.spawn_job(
                "normalize-owners",
                "规范化 Team 所有者",
                move |ctx, st, _job| {
                    Box::pin(async move {
                        members::normalize_team_owner_policy(ctx, st, &mother_id).await
                    })
                },
            ))
        }
        ("POST", [first, second]) if first.as_str() == "children" => match second.as_str() {
            "batch-kick" => {
                let ids = unique_ids(json::at(&body, "ids"), 100);
                if ids.is_empty() {
                    return Err(bad_request("请选择要移出的账号"));
                }
                let mother_id = json::text(&body, "motherId");
                ensure_mother_exists(service, &mother_id).await?;
                let reason = {
                    let value = json::text(&body, "reason");
                    if value.is_empty() {
                        "manual".to_owned()
                    } else {
                        value
                    }
                };
                Ok(service.spawn_job(
                    "batch-kick",
                    "批量移出 Team 成员",
                    move |ctx, st, job| {
                        Box::pin(async move {
                            let team_key = st
                                .mother(&mother_id)
                                .map(model::configured_team_key)
                                .unwrap_or_default();
                            let mother_team = st
                                .mother(&mother_id)
                                .map(|mother| json::text(mother, "team"))
                                .unwrap_or_default();
                            let mut kicked: Vec<Value> = Vec::new();
                            let mut failed: Vec<Value> = Vec::new();
                            let mut gateway_failures = 0_usize;
                            for id in &ids {
                                if job.cancelled() {
                                    failed.push(json!({
                                        "id": id,
                                        "reason": "cancelled",
                                    }));
                                    continue;
                                }
                                let Some(child) = st.child(id).cloned() else {
                                    failed.push(json!({
                                        "id": id,
                                        "reason": "child_not_found",
                                    }));
                                    continue;
                                };
                                let email = json::text(&child, "email");
                                if team_key.is_empty()
                                    || model::workspace_id_key(&json::text(&child, "team"))
                                        != team_key
                                {
                                    let removed = model::latest_membership_history_for(
                                        &child,
                                        &mother_team,
                                    );
                                    let already_removed = removed.as_ref().is_some_and(|entry| {
                                        json::text(entry, "status") == "kicked"
                                            && json::truthy(json::at(entry, "removedAt"))
                                            && !model::is_child_member_of_team(
                                                &child,
                                                &mother_team,
                                            )
                                    });
                                    if already_removed {
                                        kicked.push(json!({
                                            "id": id,
                                            "email": email,
                                            "alreadyRemoved": true,
                                        }));
                                    } else {
                                        failed.push(json!({
                                            "id": id,
                                            "email": email,
                                            "reason": "child_not_in_team",
                                        }));
                                    }
                                    continue;
                                }
                                let kick_body = json!({
                                    "reason": reason,
                                    "retryAfter": Value::Null,
                                });
                                let result = members::kick_child_from_workspace(
                                    ctx, st, id, &kick_body,
                                )
                                .await;
                                let (ok, status, payload) = kick_parts(&result);
                                if ok && status == 200 {
                                    let gateway_error = json::text(&payload, "gatewayError");
                                    if !gateway_error.is_empty() {
                                        gateway_failures = gateway_failures.saturating_add(1);
                                    }
                                    kicked.push(json!({
                                        "id": id,
                                        "email": email,
                                        "alreadyRemoved": json::at(&payload, "alreadyRemoved").as_bool() == Some(true),
                                        "gateway": json::at(&payload, "gateway").clone(),
                                        "gatewayError": if gateway_error.is_empty() {
                                            Value::Null
                                        } else {
                                            json!(gateway_error)
                                        },
                                    }));
                                } else {
                                    let mut reason_text = json::text(&payload, "message");
                                    if reason_text.is_empty() {
                                        reason_text = "workspace_member_remove_failed".to_owned();
                                    }
                                    failed.push(json!({
                                        "id": id,
                                        "email": email,
                                        "reason": reason_text,
                                        "status": status,
                                    }));
                                }
                            }
                            let mut message = batch_message(kicked.len(), failed.len());
                            if gateway_failures > 0 {
                                message.push_str(&format!(
                                    "，{gateway_failures} 个网关账号未处理"
                                ));
                            }
                            let (ok, status) = batch_final_outcome(
                                kicked.len(),
                                failed.len(),
                                0,
                                gateway_failures,
                            );
                            json!({
                                "ok": ok,
                                "status": status,
                                "message": message,
                                "gatewayFailed": gateway_failures,
                                "kicked": kicked,
                                "failed": failed,
                                "state": public_state_no_history(st),
                            })
                        })
                    },
                ))
            }
            "batch-remove-members" => {
                let targets = json::at(&body, "members")
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .take(100)
                            .map(|item| {
                                json!({
                                    "childId": json::text(item, "childId"),
                                    "memberId": json::text(item, "memberId"),
                                    "email": json::lower(&json::text(item, "email")),
                                })
                            })
                            .filter(|target| {
                                !json::text(target, "childId").is_empty()
                                    || !json::text(target, "memberId").is_empty()
                                    || !json::text(target, "email").is_empty()
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                if targets.is_empty() {
                    return Err(bad_request("请选择要移出的成员"));
                }
                let mother_id = json::text(&body, "motherId");
                ensure_mother_exists(service, &mother_id).await?;
                let reason = {
                    let value = json::text(&body, "reason");
                    if value.is_empty() {
                        "manual".to_owned()
                    } else {
                        value
                    }
                };
                Ok(service.spawn_job(
                    "batch-remove-members",
                    "批量移出 Team 成员",
                    move |ctx, st, job| {
                        Box::pin(async move {
                            let options = json!({ "reason": reason });
                            let mut removed: Vec<Value> = Vec::new();
                            let mut failed: Vec<Value> = Vec::new();
                            let mut gateway_failures = 0_usize;
                            let mut seen = HashSet::new();
                            for target in &targets {
                                let child_id = json::text(target, "childId");
                                let member_id = json::text(target, "memberId");
                                let email = json::text(target, "email");
                                let key = if !child_id.is_empty() {
                                    child_id.clone()
                                } else if !member_id.is_empty() {
                                    member_id.clone()
                                } else {
                                    email.clone()
                                };
                                if !seen.insert(key.clone()) {
                                    continue;
                                }
                                if job.cancelled() {
                                    failed.push(json!({
                                        "id": key,
                                        "childId": text_or_null(target, "childId"),
                                        "memberId": text_or_null(target, "memberId"),
                                        "email": email,
                                        "reason": "cancelled",
                                    }));
                                    continue;
                                }
                                let result = members::remove_workspace_member_target(
                                    ctx, st, &mother_id, target, &options,
                                )
                                .await;
                                let result_email = {
                                    let value = json::text(&result, "email");
                                    if value.is_empty() { email.clone() } else { value }
                                };
                                if json::ok(&result) {
                                    let id = {
                                        let child_value = json::text(&result, "childId");
                                        if !child_value.is_empty() {
                                            child_value
                                        } else {
                                            let member_value =
                                                json::text(&result, "memberId");
                                            if !member_value.is_empty() {
                                                member_value
                                            } else {
                                                key.clone()
                                            }
                                        }
                                    };
                                    let gateway_error = json::text(&result, "gatewayError");
                                    if !gateway_error.is_empty() {
                                        gateway_failures = gateway_failures.saturating_add(1);
                                    }
                                    removed.push(json!({
                                        "id": id,
                                        "childId": text_or_null(&result, "childId"),
                                        "memberId": text_or_null(&result, "memberId"),
                                        "email": result_email,
                                        "alreadyRemoved": json::at(&result, "alreadyRemoved").as_bool() == Some(true),
                                        "gateway": json::at(&result, "gateway").clone(),
                                        "gatewayError": if gateway_error.is_empty() {
                                            Value::Null
                                        } else {
                                            json!(gateway_error)
                                        },
                                    }));
                                } else {
                                    let message = {
                                        let value = json::text(&result, "message");
                                        if value.is_empty() {
                                            "workspace_member_remove_failed".to_owned()
                                        } else {
                                            value
                                        }
                                    };
                                    failed.push(json!({
                                        "id": key,
                                        "childId": text_or_null(target, "childId"),
                                        "memberId": text_or_null(target, "memberId"),
                                        "email": result_email,
                                        "reason": message,
                                        "status": status_or(&result, 500),
                                    }));
                                }
                            }
                            let mut message = batch_message(removed.len(), failed.len());
                            if gateway_failures > 0 {
                                message.push_str(&format!(
                                    "，{gateway_failures} 个网关账号未处理"
                                ));
                            }
                            let (ok, status) = batch_final_outcome(
                                removed.len(),
                                failed.len(),
                                0,
                                gateway_failures,
                            );
                            json!({
                                "ok": ok,
                                "status": status,
                                "message": message,
                                "gatewayFailed": gateway_failures,
                                "removed": removed,
                                "failed": failed,
                                "state": public_state_no_history(st),
                            })
                        })
                    },
                ))
            }
            _ => Err(not_found("接口不存在")),
        },
        ("POST", [first, id, action]) if first.as_str() == "children" => match action.as_str() {
            "team-auth" => {
                ensure_child_exists(service, id).await?;
                let snapshot = service.snapshot().await?;
                let requested_mother_id = json::text(&body, "motherId");
                let requested_workspace = json::text(&body, "workspaceId");
                let mothers = json::arr(snapshot.as_ref(), "mothers");
                let mother_id = {
                    let by_id = if requested_mother_id.is_empty() {
                        None
                    } else {
                        mothers
                            .iter()
                            .find(|mother| json::text(mother, "id") == requested_mother_id)
                    };
                    let found = by_id.or_else(|| {
                        if requested_workspace.is_empty() {
                            None
                        } else {
                            mothers.iter().find(|mother| {
                                json::text(mother, "accountId") == requested_workspace
                            })
                        }
                    });
                    match found {
                        Some(mother) => json::text(mother, "id"),
                        None => return Err(not_found("母号不存在")),
                    }
                };
                let child_id = id.clone();
                let options = json!({
                    "force": json::at(&body, "force").as_bool() != Some(false),
                    "verificationCode": json::at(&body, "verificationCode").clone(),
                    "callbackUrl": json::at(&body, "callbackUrl").clone(),
                });
                Ok(
                    service.spawn_job("team-auth", "获取 Team 凭据", move |ctx, st, _job| {
                        Box::pin(async move {
                            auth::acquire_team_auth(ctx, st, &mother_id, &child_id, &options).await
                        })
                    }),
                )
            }
            "join" => {
                ensure_child_exists(service, id).await?;
                let mother_id = json::text(&body, "motherId");
                ensure_mother_exists(service, &mother_id).await?;
                if json::text(&body, "workspaceId").is_empty() {
                    return Err(bad_request("缺少目标 Team 空间 ID"));
                }
                let child_id = id.clone();
                Ok(service.spawn_job(
                    "join",
                    "让 Free 账号加入 Team",
                    move |ctx, st, _job| {
                        Box::pin(async move {
                            let internal = json!({});
                            join::join_workspace(ctx, st, &child_id, &body, &internal).await
                        })
                    },
                ))
            }
            "switch" => {
                ensure_child_exists(service, id).await?;
                let workspace_id = json::text(&body, "workspaceId");
                if workspace_id.is_empty() {
                    return Err(bad_request("缺少目标空间 ID"));
                }
                let child_id = id.clone();
                let options = json!({
                    "verificationCode": json::at(&body, "verificationCode").clone(),
                    "callbackUrl": json::at(&body, "callbackUrl").clone(),
                });
                Ok(service.spawn_job(
                    "switch-workspace",
                    "切换 Team 空间",
                    move |ctx, st, _job| {
                        Box::pin(async move {
                            auth::switch_workspace_with_free_recovery(
                                ctx,
                                st,
                                &child_id,
                                &workspace_id,
                                &options,
                            )
                            .await
                        })
                    },
                ))
            }
            "kick" => {
                ensure_child_exists(service, id).await?;
                let child_id = id.clone();
                Ok(
                    service.spawn_job("kick", "移出 Team 成员", move |ctx, st, _job| {
                        Box::pin(async move {
                            let result =
                                members::kick_child_from_workspace(ctx, st, &child_id, &body).await;
                            let (ok, status, payload) = kick_parts(&result);
                            let mut outcome = if payload.is_object() {
                                payload
                            } else {
                                json!({})
                            };
                            json::set(&mut outcome, "ok", json!(ok && status == 200));
                            json::set(&mut outcome, "status", json!(status));
                            outcome
                        })
                    }),
                )
            }
            "cancel-invite" => {
                ensure_child_exists(service, id).await?;
                let child_id = id.clone();
                Ok(service.spawn_job(
                    "cancel-invite",
                    "取消 Team 邀请",
                    move |ctx, st, _job| {
                        Box::pin(async move {
                            join::cancel_child_invitation(ctx, st, &child_id, &body).await
                        })
                    },
                ))
            }
            _ => Err(not_found("接口不存在")),
        },
        ("POST", [first, second])
            if first.as_str() == "maintenance" && second.as_str() == "check" =>
        {
            let mother_id = json::text(&body, "motherId");
            ensure_mother_exists(service, &mother_id).await?;
            Ok(
                service.spawn_job("check", "检测 Team 空间", move |ctx, st, _job| {
                    Box::pin(async move { sync::check_team(ctx, st, &mother_id).await })
                }),
            )
        }
        ("POST", [first, second])
            if first.as_str() == "maintenance" && second.as_str() == "check-all" =>
        {
            Ok(
                service.spawn_job("check-all", "检测全部 Team 空间", |ctx, st, job| {
                    Box::pin(async move { sync::check_all_teams(ctx, st, job).await })
                }),
            )
        }
        ("POST", [first, second])
            if first.as_str() == "maintenance" && second.as_str() == "refill" =>
        {
            let mother_id = json::text(&body, "motherId");
            ensure_mother_exists(service, &mother_id).await?;
            Ok(
                service.spawn_job("refill", "踢出并补位 Team", move |ctx, st, _job| {
                    Box::pin(async move {
                        let options = json!({ "forceFreeAuth": true, "rotateOverloaded": true });
                        refill::refill_team(ctx, st, &mother_id, &options).await
                    })
                }),
            )
        }
        ("POST", [first, second])
            if first.as_str() == "maintenance" && second.as_str() == "refill-all" =>
        {
            Ok(service.spawn_job(
                "refill-all",
                "踢出并补位全部 Team",
                |ctx, st, job| {
                    Box::pin(async move {
                        let options = json!({ "forceFreeAuth": true, "rotateOverloaded": true });
                        refill::refill_all_teams(ctx, st, &options, job).await
                    })
                },
            ))
        }
        ("POST", [first, second])
            if first.as_str() == "maintenance" && second.as_str() == "fill" =>
        {
            let mother_id = json::text(&body, "motherId");
            ensure_mother_exists(service, &mother_id).await?;
            Ok(
                service.spawn_job("fill", "只补位 Team 空席", move |ctx, st, _job| {
                    Box::pin(async move {
                        let options = json!({ "forceFreeAuth": true, "skipKick": true });
                        refill::refill_team(ctx, st, &mother_id, &options).await
                    })
                }),
            )
        }
        ("POST", [first, second])
            if first.as_str() == "maintenance" && second.as_str() == "fill-all" =>
        {
            Ok(
                service.spawn_job("fill-all", "只补位全部 Team 空席", |ctx, st, job| {
                    Box::pin(async move {
                        let options = json!({ "forceFreeAuth": true, "skipKick": true });
                        refill::refill_all_teams(ctx, st, &options, job).await
                    })
                }),
            )
        }
        ("POST", [first, second])
            if first.as_str() == "maintenance" && second.as_str() == "backfill-ban-evidence" =>
        {
            backfill_ban_evidence(service, body).await
        }
        ("POST", [first, second])
            if first.as_str() == "teams" && second.as_str() == "batch-clear-members" =>
        {
            if json::at(&body, "confirm").as_bool() != Some(true) {
                return Err(bad_request("需要确认后才能批量移出成员"));
            }
            let ids = unique_ids(json::at(&body, "motherIds"), 100);
            if ids.is_empty() {
                return Err(bad_request("请选择要处理的 Team"));
            }
            let reason = {
                let value = json::text(&body, "reason");
                if value.is_empty() {
                    "bulk_clear_all_members".to_owned()
                } else {
                    value
                }
            };
            Ok(service.spawn_job(
                "clear-members",
                "批量移出 Team 成员",
                move |ctx, st, job| {
                    Box::pin(async move {
                        let total = u64::try_from(ids.len()).unwrap_or(u64::MAX);
                        let mut teams: Vec<Value> = Vec::new();
                        let mut removed_total = 0usize;
                        let mut failed_total = 0usize;
                        let mut gateway_failed_total = 0usize;
                        // 整个 Team 没处理成：成员列表取不到、记录不存在或任务已取消
                        let mut blocked_teams = 0usize;
                        for (index, mother_id) in ids.iter().enumerate() {
                            let processed = u64::try_from(index).unwrap_or(0);
                            job.progress(
                                processed,
                                total,
                                &format!("正在处理 {}/{}", index.saturating_add(1), ids.len()),
                            );
                            let result = if job.cancelled() {
                                let mut failure = json::fail(409, "cancelled", "任务已取消");
                                json::set(&mut failure, "motherId", json!(mother_id));
                                json::set(&mut failure, "removed", json!([]));
                                json::set(&mut failure, "failed", json!([]));
                                failure
                            } else if st.mother(mother_id).is_some() {
                                let options = json!({ "reason": reason });
                                members::clear_team_members(ctx, st, mother_id, &options, job).await
                            } else {
                                let mut failure = json::fail(404, "mother_not_found", "母号不存在");
                                json::set(&mut failure, "motherId", json!(mother_id));
                                json::set(&mut failure, "removed", json!([]));
                                json::set(&mut failure, "failed", json!([]));
                                failure
                            };
                            let removed_count = json::arr(&result, "removed").len();
                            let failed_count = json::arr(&result, "failed").len();
                            let gateway_failed_count = json::arr(&result, "removed")
                                .iter()
                                .filter(|item| !json::text(item, "gatewayError").is_empty())
                                .count();
                            removed_total += removed_count;
                            failed_total += failed_count;
                            gateway_failed_total += gateway_failed_count;
                            let team_ok = json::at(&result, "ok").as_bool() == Some(true);
                            if !team_ok && failed_count == 0 && gateway_failed_count == 0 {
                                blocked_teams += 1;
                            }
                            teams.push(json!({
                                "motherId": mother_id,
                                "ok": team_ok,
                                "status": json::at(&result, "status").clone(),
                                "team": json::at(&result, "team").clone(),
                                "message": json::at(&result, "message").clone(),
                                "removed": json::arr(&result, "removed").to_vec(),
                                "failed": json::arr(&result, "failed").to_vec(),
                            }));
                        }
                        let mut final_message = if blocked_teams > 0 {
                            format!(
                                "移出 {removed_total} 个成员，{failed_total} 个失败，{blocked_teams} 个 Team 未处理"
                            )
                        } else if failed_total > 0 {
                            format!("移出完成，{failed_total} 个失败")
                        } else {
                            format!("移出完成，共 {removed_total} 个成员")
                        };
                        if gateway_failed_total > 0 {
                            final_message.push_str(&format!(
                                "，{gateway_failed_total} 个网关账号未处理"
                            ));
                        }
                        job.progress(total, total, &final_message);
                        let (ok, status) = batch_final_outcome(
                            removed_total,
                            failed_total,
                            blocked_teams,
                            gateway_failed_total,
                        );
                        json!({
                            "ok": ok,
                            "status": status,
                            "message": final_message,
                            "total": ids.len(),
                            "processed": ids.len(),
                            "removed": removed_total,
                            "failed": failed_total,
                            "gatewayFailed": gateway_failed_total,
                            "blockedTeams": blocked_teams,
                            "teams": teams,
                        })
                    })
                },
            ))
        }
        ("POST", [first, second])
            if first.as_str() == "teams" && second.as_str() == "acquire-missing-json" =>
        {
            Ok(service.spawn_job(
                "acquire-team-json",
                "批量补取 Team 凭据",
                |ctx, st, job| {
                    Box::pin(async move { batch::acquire_missing_team_json(ctx, st, job).await })
                },
            ))
        }
        _ => Err(not_found("接口不存在")),
    }
}

pub(crate) async fn maintenance_tick(service: &Arc<TeamService>) {
    if service.has_active_job() {
        return;
    }
    crate::reauth_link::follow_up(service).await;
    if service.has_active_job() {
        return;
    }
    let Ok(snapshot) = service.snapshot().await else {
        return;
    };
    let settings = json::at(snapshot.as_ref(), "settings");
    if json::at(settings, "autoRefill").as_bool() != Some(true) {
        return;
    }
    let interval = json::int(settings, "checkInterval").unwrap_or(60).max(30);
    let interval = u64::try_from(interval).unwrap_or(30);
    {
        let mut guard = match MAINTENANCE_STARTED.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let due = match *guard {
            None => true,
            Some(started) => started.elapsed() >= Duration::from_secs(interval),
        };
        if !due || service.has_active_job() {
            return;
        }
        *guard = Some(Instant::now());
    }
    let _ = service.spawn_job("maintenance", "定时维护", |ctx, st, job| {
        Box::pin(async move { refill::run_maintenance_cycle(ctx, st, &Value::Null, job).await })
    });
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )]

    use super::*;

    #[test]
    fn batch_final_outcome_counts_gateway_failures() {
        assert_eq!(batch_final_outcome(2, 0, 0, 0), (true, 200));
        assert_eq!(batch_final_outcome(1, 0, 0, 1), (false, 207));
        assert_eq!(batch_final_outcome(0, 0, 0, 2), (false, 502));
        assert_eq!(batch_final_outcome(0, 1, 0, 0), (false, 502));
        assert_eq!(batch_final_outcome(1, 0, 1, 0), (false, 207));
        assert_eq!(batch_final_outcome(0, 0, 1, 0), (false, 502));
        assert_eq!(batch_final_outcome(1, 1, 0, 1), (false, 207));
    }
}
