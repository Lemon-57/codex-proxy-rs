//! 一个网关：Free 池、Team 成员与母号都是网关账号，用分组区分角色。
//!
//! - Free 池：GPT Free 分组里的 Free 账号，补位只从这里取人；
//! - Team 成员（含被设为所有者的管理员）：Team 成员分组（默认 `GPT Pro`）里、工作区为该 Team 的账号；
//! - 母号：母号分组（默认 `ChatGPT Team`，不存在时创建）里、工作区为该 Team 的所有者账号。
//!
//! 每个邮箱在网关只有一个账号：加入 Team 时把这个账号的凭据换成 Team 工作区并移入成员分组，
//! 因封禁移出 Team 时删除网关账号，正常移出时刷新凭据并回到 Free 池。
//! 本地子号记录只是 Team 关系与登录资料的缓存：登录资料取自网关账号备注，令牌以网关为准；
//! 交给网关的 RT 本地不再保存也不再刷新。

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use serde_json::{Value, json};

use crate::{
    Job, accounts, auth,
    core::{Ctx, State},
    managers, model, rs, sync, upstream,
};

mod json {
    pub(crate) use crate::json::*;
}

pub(crate) const POOL_GROUP_NAME: &str = gateway_fleet_kit::FREE_GROUP_NAME;
const IMAGE_GROUP_NAME: &str = gateway_fleet_kit::IMAGE_GROUP_NAME;
pub(crate) const MEMBER_GROUP_NAME: &str = "GPT Pro";
pub(crate) const MOTHER_GROUP_NAME: &str = "ChatGPT Team";
const MOTHER_GROUP_COLOR: &str = "#2563EBFF";
const MOTHER_GROUP_DESCRIPTION: &str = "Team 母号（所有者）账号，由 Team 空间维护";
const ACCOUNT_PAGE_SIZE: usize = 100;
const ACCOUNT_PAGES: usize = 60;
const ADMIN_TIMEOUT: Duration = Duration::from_secs(20);
/// 换 RT 时网关要经账号固定出口向上游刷新一次，留足时间
const REPLACE_TIMEOUT: Duration = Duration::from_secs(90);
const DRAIN_POLL_INTERVAL: Duration = Duration::from_secs(3);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(120);
const PENDING_RELEASE_BATCH: usize = 5;
const TOKEN_SKEW_MS: i64 = 120_000;
const IMPORT_DAYS: i64 = 30;
const TEAM_SUPPLIER: &str = "AI_change_future";
const BAN_MESSAGE: &str = "网关账号被封禁（RS 已判定 account_banned）";

// ---------- 设置 ----------

fn group_id_of(value: &Value) -> Option<String> {
    let id = json::text_of(value);
    (!id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')))
    .then_some(id)
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "已夹到 1 到 100 之间的整数"
)]
fn clamp_schedule(value: f64) -> i64 {
    value.floor().clamp(1.0, 100.0) as i64
}

fn schedule(input: &Value, fallback: &Value, concurrency: i64, weight: i64) -> Value {
    let pick = |key: &str, default: i64| {
        json::num(input, key)
            .or_else(|| json::num(fallback, key))
            .map_or(default, clamp_schedule)
    };
    json!({
        "concurrencyLimit": pick("concurrencyLimit", concurrency),
        "weight": pick("weight", weight),
    })
}

/// 网关分组设置。分组 ID 为空时运行时按默认名称解析，解析结果写回设置；
/// Team 成员分组缺省时沿用原 Team 推送分组
pub(crate) fn normalize_settings(raw: &Value, legacy_rs: &Value) -> Value {
    let legacy_team = json::at(legacy_rs, "team");
    let member_group = group_id_of(json::at(raw, "memberGroupId")).or_else(|| {
        json::arr(legacy_team, "groupIds")
            .first()
            .and_then(group_id_of)
    });
    json!({
        "poolGroupId": group_id_of(json::at(raw, "poolGroupId")),
        "memberGroupId": member_group,
        "motherGroupId": group_id_of(json::at(raw, "motherGroupId")),
        "member": schedule(json::at(raw, "member"), legacy_team, 5, 1),
        "mother": schedule(json::at(raw, "mother"), &Value::Null, 5, 1),
    })
}

/// 运维设置页提交的分组设置；分组 ID 传空字符串或 null 表示恢复按默认名称解析
pub(crate) fn apply_patch(current: &Value, patch: &Value) -> Result<Value, Value> {
    if !patch.is_object() {
        return Err(json::fail(
            400,
            "gateway_settings_invalid",
            "网关分组设置无效",
        ));
    }
    let mut next = normalize_settings(current, &Value::Null);
    for key in ["poolGroupId", "memberGroupId", "motherGroupId"] {
        let Some(value) = patch.get(key) else {
            continue;
        };
        if value.is_null() || json::text_of(value).is_empty() {
            json::set(&mut next, key, Value::Null);
            continue;
        }
        let Some(id) = group_id_of(value) else {
            return Err(json::fail(400, "gateway_group_invalid", "分组标识无效"));
        };
        json::set(&mut next, key, json!(id));
    }
    for scope in ["member", "mother"] {
        let Some(value) = patch.get(scope) else {
            continue;
        };
        if !value.is_object() {
            return Err(json::fail(
                400,
                "gateway_schedule_invalid",
                "并发与权重设置无效",
            ));
        }
        let merged = schedule(value, json::at(&next, scope), 5, 1);
        json::set(&mut next, scope, merged);
    }
    let ids = ["poolGroupId", "memberGroupId", "motherGroupId"]
        .iter()
        .map(|key| json::text(&next, key))
        .filter(|id| !id.is_empty())
        .collect::<Vec<_>>();
    if ids.iter().collect::<HashSet<_>>().len() != ids.len() {
        return Err(json::fail(
            400,
            "gateway_group_conflict",
            "Free 池、Team 成员和母号必须是三个不同的分组",
        ));
    }
    Ok(next)
}

fn settings_of(st: &State) -> Value {
    json::at(&st.settings, "gateway").clone()
}

// ---------- 管理接口 ----------

fn admin_headers(json_body: bool) -> Vec<(String, Vec<u8>)> {
    let mut headers = vec![("accept".to_owned(), b"application/json".to_vec())];
    if json_body {
        headers.push(("content-type".to_owned(), b"application/json".to_vec()));
    }
    headers
}

/// 调用网关自身的管理接口，失败时保留网关返回的说明
async fn admin(
    ctx: &Ctx,
    method: &str,
    uri: &str,
    body: Option<&Value>,
    timeout: Duration,
) -> Result<Value, Value> {
    let encoded = match body {
        Some(value) => serde_json::to_vec(value)
            .map_err(|_| json::fail(500, "gateway_request_invalid", "管理请求编码失败"))?,
        None => Vec::new(),
    };
    let reply = ctx
        .host
        .admin_http(method, uri, admin_headers(body.is_some()), encoded, timeout)
        .await
        .map_err(|error| {
            json::fail(
                502,
                "gateway_admin_unavailable",
                &format!(
                    "网关管理接口调用失败：{}",
                    rs::redact_message(&error.message)
                ),
            )
        })?;
    let parsed = serde_json::from_slice::<Value>(&reply.body).ok();
    let envelope_ok = parsed
        .as_ref()
        .and_then(|value| json::int(value, "code"))
        .is_some_and(|code| (200..300).contains(&code));
    if reply.status < 300 && envelope_ok {
        return Ok(parsed
            .as_ref()
            .map_or(Value::Null, |value| json::at(value, "data").clone()));
    }
    let message = parsed
        .as_ref()
        .map(|value| json::text(value, "message"))
        .filter(|message| !message.is_empty())
        .unwrap_or_else(|| format!("HTTP {}", reply.status));
    let status = if reply.status >= 400 {
        reply.status
    } else {
        502
    };
    Err(json::fail(
        status,
        "gateway_admin_rejected",
        &rs::redact_message(&message),
    ))
}

pub(crate) async fn overload_expiries(ctx: &Ctx) -> Result<Value, Value> {
    let data = admin(
        ctx,
        "GET",
        "/api/admin/accounts/overload-expiries",
        None,
        ADMIN_TIMEOUT,
    )
    .await?;
    if !data.as_object().is_some_and(|entries| {
        entries
            .iter()
            .all(|(id, at)| !id.is_empty() && at.as_str().and_then(json::parse_ms).is_some())
    }) {
        return Err(json::fail(
            502,
            "overload_history_invalid",
            "网关过载记录格式异常",
        ));
    }
    Ok(data)
}

async fn host_account_call(ctx: &Ctx, method: &str, account_id: &str) -> Result<Value, Value> {
    let payload = serde_json::to_vec(&json!({ "account_id": account_id }))
        .map_err(|_| json::fail(500, "gateway_request_invalid", "账号请求编码失败"))?;
    let (_, bytes) = ctx
        .host
        .call(method, json!({}), payload)
        .await
        .map_err(|error| {
            json::fail(
                502,
                "gateway_account_unreadable",
                &format!("网关账号读取失败：{}", rs::redact_message(&error.message)),
            )
        })?;
    let value = serde_json::from_slice::<Value>(&bytes)
        .map_err(|_| json::fail(502, "gateway_account_unreadable", "网关账号格式无效"))?;
    if json::text(&value, "account_id") != account_id {
        return Err(json::fail(
            502,
            "gateway_account_mismatch",
            "网关返回的账号不一致",
        ));
    }
    Ok(value)
}

/// 网关保存的完整凭据（含令牌）；只在进程内使用
async fn credential(ctx: &Ctx, account_id: &str) -> Result<Value, Value> {
    host_account_call(ctx, "host.auth.get", account_id).await
}

/// 不含令牌的账号运行状态：凭据版本、凭据状态、是否启用
async fn runtime(ctx: &Ctx, account_id: &str) -> Result<Value, Value> {
    host_account_call(ctx, "host.auth.get_runtime", account_id).await
}

async fn detail(ctx: &Ctx, account_id: &str) -> Result<Option<Value>, Value> {
    let encoded = account_id
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        .then_some(account_id)
        .ok_or_else(|| json::fail(400, "gateway_account_invalid", "网关账号标识无效"))?;
    match admin(
        ctx,
        "GET",
        &format!("/api/admin/accounts/detail?accountId={encoded}"),
        None,
        ADMIN_TIMEOUT,
    )
    .await
    {
        Ok(data) => {
            let account = json::at(&data, "account");
            Ok(Some(if account.is_object() {
                account.clone()
            } else {
                data
            }))
        }
        Err(error) if json::status(&error) == 404 => Ok(None),
        Err(error) => Err(error),
    }
}

/// 同邮箱的网关账号（每个邮箱在网关只应有一个）
pub(crate) async fn accounts_by_email(ctx: &Ctx, email: &str) -> Result<Vec<Value>, Value> {
    rs::load_accounts_by_email(ctx, email)
        .await
        .map_err(|(code, message)| json::fail(502, &code, &message))
}

async fn group_accounts(ctx: &Ctx, group_id: &str) -> Result<Vec<Value>, Value> {
    let mut rows = Vec::new();
    for page in 1..=ACCOUNT_PAGES {
        let data = admin(
            ctx,
            "GET",
            &format!(
                "/api/admin/accounts?provider=openai&groupId={group_id}&page={page}&pageSize={ACCOUNT_PAGE_SIZE}"
            ),
            None,
            ADMIN_TIMEOUT,
        )
        .await?;
        let items = json::arr(&data, "items");
        rows.extend(items.iter().cloned());
        if items.len() < ACCOUNT_PAGE_SIZE {
            return Ok(rows);
        }
    }
    Err(json::fail(
        502,
        "gateway_directory_too_large",
        "分组账号数量超过读取上限",
    ))
}

// ---------- 分组 ----------

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GroupRef {
    pub(crate) id: String,
    pub(crate) name: String,
}

pub(crate) struct Groups {
    pub(crate) pool: GroupRef,
    pub(crate) member: GroupRef,
    pub(crate) mother: Option<GroupRef>,
}

fn group_enabled(group: &Value) -> bool {
    group.get("enabled") != Some(&Value::Bool(false))
}

/// 先按设置里的 ID 找，没有设置时按默认名称找（名称不区分大小写，必须唯一）
fn pick_group(
    options: &[Value],
    configured: Option<String>,
    default_name: &str,
) -> Result<Option<GroupRef>, String> {
    if let Some(id) = configured {
        return match options.iter().find(|group| json::text(group, "id") == id) {
            Some(group) if group_enabled(group) => Ok(Some(GroupRef {
                id,
                name: json::text(group, "name"),
            })),
            Some(group) => Err(format!("分组 {} 已停用", json::text(group, "name"))),
            None => Err(format!("设置里的分组 {id} 已不存在")),
        };
    }
    let matches = options
        .iter()
        .filter(|group| {
            json::text(group, "name")
                .trim()
                .eq_ignore_ascii_case(default_name)
        })
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [] => Ok(None),
        [group] if group_enabled(group) => Ok(Some(GroupRef {
            id: json::text(group, "id"),
            name: json::text(group, "name"),
        })),
        [_] => Err(format!("{default_name} 分组已停用")),
        _ => Err(format!("存在多个名为 {default_name} 的分组")),
    }
}

fn distinct_groups(groups: &Groups) -> bool {
    groups.pool.id != groups.member.id
        && groups
            .mother
            .as_ref()
            .is_none_or(|mother| mother.id != groups.pool.id && mother.id != groups.member.id)
}

/// 解析三个角色分组并把解析结果写回设置；`create_mother` 为真时母号分组不存在就新建
pub(crate) async fn image_group(ctx: &Ctx) -> Result<GroupRef, Value> {
    let options = rs::load_group_options(ctx)
        .await
        .map_err(|(code, message)| json::fail(502, &code, &message))?;
    pick_group(&options, None, IMAGE_GROUP_NAME)
        .map_err(|message| json::fail(409, "gateway_group_invalid", &message))?
        .ok_or_else(|| {
            json::fail(
                409,
                "gateway_image_missing",
                "未找到 ChatGPT Image 回收分组",
            )
        })
}

pub(crate) async fn resolve_groups(
    ctx: &Ctx,
    st: &mut State,
    create_mother: bool,
) -> Result<Groups, Value> {
    let settings = settings_of(st);
    let mut options = rs::load_group_options(ctx)
        .await
        .map_err(|(code, message)| json::fail(502, &code, &message))?;
    let invalid = |message: String| json::fail(409, "gateway_group_invalid", &message);
    // 老版本缓存的 poolGroupId 可能仍指向图片组。按名称重新解析并写回。
    let pool = pick_group(&options, None, POOL_GROUP_NAME)
        .map_err(invalid)?
        .ok_or_else(|| {
            json::fail(
                409,
                "gateway_pool_group_missing",
                &format!("网关里没有 {POOL_GROUP_NAME} 分组，Free 池不可用"),
            )
        })?;
    let member = pick_group(
        &options,
        group_id_of(json::at(&settings, "memberGroupId")),
        MEMBER_GROUP_NAME,
    )
    .map_err(invalid)?
    .ok_or_else(|| {
        json::fail(
            409,
            "gateway_member_group_missing",
            &format!("网关里没有 {MEMBER_GROUP_NAME} 分组，Team 成员无法入组"),
        )
    })?;
    let configured_mother = group_id_of(json::at(&settings, "motherGroupId"));
    let mut mother =
        pick_group(&options, configured_mother.clone(), MOTHER_GROUP_NAME).map_err(invalid)?;
    if mother.is_none() && create_mother && configured_mother.is_none() {
        admin(
            ctx,
            "POST",
            "/api/admin/account-groups/create",
            Some(&json!({
                "name": MOTHER_GROUP_NAME,
                "description": MOTHER_GROUP_DESCRIPTION,
                "color": MOTHER_GROUP_COLOR,
            })),
            ADMIN_TIMEOUT,
        )
        .await?;
        options = rs::load_group_options(ctx)
            .await
            .map_err(|(code, message)| json::fail(502, &code, &message))?;
        mother = pick_group(&options, None, MOTHER_GROUP_NAME).map_err(invalid)?;
        if let Some(created) = &mother {
            st.add_history(
                "创建母号分组",
                &format!("已在网关创建 {} 分组，存放 Team 母号", created.name),
                "success",
                &json!({}),
            );
        }
    }
    let groups = Groups {
        pool,
        member,
        mother,
    };
    if !distinct_groups(&groups)
        || groups.member.name.eq_ignore_ascii_case(IMAGE_GROUP_NAME)
        || groups
            .mother
            .as_ref()
            .is_some_and(|g| g.name.eq_ignore_ascii_case(IMAGE_GROUP_NAME))
    {
        return Err(json::fail(
            409,
            "gateway_group_conflict",
            "Free 池、Team 成员和母号必须是三个不同的分组",
        ));
    }
    let stored = json::object_at(&mut st.settings, "gateway");
    stored.insert("poolGroupId".to_owned(), json!(groups.pool.id));
    stored.insert("memberGroupId".to_owned(), json!(groups.member.id));
    if let Some(mother) = &groups.mother {
        stored.insert("motherGroupId".to_owned(), json!(mother.id));
    }
    Ok(groups)
}

/// 运维设置页用的分组选项与当前解析结果
pub(crate) async fn group_overview(ctx: &Ctx, st: &mut State) -> Value {
    let options = match rs::load_group_options(ctx).await {
        Ok(options) => options,
        Err((code, message)) => return json::fail(502, &code, &message),
    };
    let settings = settings_of(st);
    let describe = |key: &str, default_name: &str| -> Value {
        match pick_group(
            &options,
            if key == "poolGroupId" {
                None
            } else {
                group_id_of(json::at(&settings, key))
            },
            default_name,
        ) {
            Ok(Some(group)) => json!({ "id": group.id, "name": group.name, "error": null }),
            Ok(None) => {
                json!({ "id": null, "name": null, "error": format!("未找到 {default_name} 分组") })
            }
            Err(message) => json!({ "id": null, "name": null, "error": message }),
        }
    };
    json!({
        "ok": true,
        "status": 200,
        "groups": options,
        "resolved": {
            "pool": describe("poolGroupId", POOL_GROUP_NAME),
            "member": describe("memberGroupId", MEMBER_GROUP_NAME),
            "mother": describe("motherGroupId", MOTHER_GROUP_NAME),
        },
        "defaults": {
            "pool": POOL_GROUP_NAME,
            "member": MEMBER_GROUP_NAME,
            "mother": MOTHER_GROUP_NAME,
        },
    })
}

// ---------- 账号摘要 ----------

fn quota_window(quota: &Value, seconds: u64) -> Value {
    let mut matching = json::arr(quota, "windows").iter().filter(|window| {
        json::flag(window, "accountWide") && window["windowSeconds"].as_u64() == Some(seconds)
    });
    let Some(window) = matching.next() else {
        return Value::Null;
    };
    if matching.next().is_some() || json::flag(window, "stale") {
        return Value::Null;
    }
    json!({
        "usedPercent": window["usedPercent"].as_f64(),
        "limitReached": window["limitReached"].as_bool(),
        "resetAt": window["resetAt"].as_str(),
    })
}

// 展示和轮换共用窗口校验，跨过重置点的旧快照失效
pub(crate) fn current_window(summary: &Value, key: &str) -> Option<Value> {
    let seconds = match key {
        "5h" => 18_000,
        "7d" => 604_800,
        _ => return None,
    };
    let quota = json::at(summary, "quota");
    let window = json::at(quota, key);
    let refreshed = json::ms_at(quota, "refreshedAt")?;
    let reset = json::ms_at(window, "resetAt")?;
    let now = json::now_ms();
    let used = window["usedPercent"].as_f64()?;
    let reached = window["limitReached"].as_bool()?;
    if json::flag(summary, "stale")
        || json::flag(summary, "workspaceMismatch")
        || refreshed > now
        || reset <= now
        || reset.saturating_sub(refreshed) > seconds * 1000 + 1000
        || !(0.0..=100.0).contains(&used)
        || reached != (used >= 100.0)
    {
        return None;
    }
    Some(json!({"remaining": 100.0 - used, "resetAt": json::iso_from_ms(reset)}))
}

pub(crate) fn exhausted_until(summary: &Value, key: &str) -> Option<String> {
    if !summary_healthy(summary)
        || json::flag(summary, "groupMismatch")
        || json::s(summary, "role") != "member"
        || json::s(summary, "status") != "quota_exhausted"
    {
        return None;
    }
    let window = current_window(summary, key)?;
    (json::at(&window, "remaining").as_f64()? <= 0.0).then(|| json::text(&window, "resetAt"))
}

/// 记在本地记录上的网关账号摘要；不含任何凭据
pub(crate) fn account_summary(account: &Value, role: &str) -> Value {
    let groups = json::arr(account, "groups")
        .iter()
        .map(|group| json!({ "id": json::text(group, "id"), "name": json::text(group, "name") }))
        .collect::<Vec<_>>();
    json!({
        "accountId": json::text(account, "id"),
        "role": role,
        "groups": groups,
        "workspaceId": account_workspace(account),
        "planType": json::lower_at(account, "planType"),
        "enabled": json::at(account, "enabled").as_bool() == Some(true),
        "status": json::text(account, "status"),
        "quota": {
            "refreshedAt": json::at(json::at(account, "quota"), "refreshedAt").as_str(),
            "5h": quota_window(json::at(account, "quota"), 18_000),
            "7d": quota_window(json::at(account, "quota"), 604_800),
        },
        "errorReason": json::text(account, "errorReason"),
        "hasRefreshToken": json::at(account, "hasRefreshToken").as_bool() == Some(true),
        "checkedAt": json::now_iso(),
    })
}

fn in_group(account: &Value, group_id: &str) -> bool {
    json::arr(account, "groups")
        .iter()
        .any(|group| json::text(group, "id") == group_id)
}

/// 网关已判定封禁
pub(crate) fn summary_banned(summary: &Value) -> bool {
    json::s(summary, "errorReason") == "account_banned"
}

/// 网关当前认为该账号正常
pub(crate) fn summary_healthy(summary: &Value) -> bool {
    summary.is_object()
        && !json::text(summary, "accountId").is_empty()
        && !matches!(json::s(summary, "role"), "missing" | "deleted" | "unknown")
        && !json::flag(summary, "stale")
        && json::at(summary, "enabled").as_bool() == Some(true)
        && json::at(summary, "hasRefreshToken").as_bool() == Some(true)
        && !matches!(json::s(summary, "status"), "error" | "disabled")
        && json::s(summary, "errorReason").trim().is_empty()
}

/// 本轮读到了该账号的网关状态（missing、deleted 也算已知）
pub(crate) fn summary_known(summary: &Value) -> bool {
    summary.is_object() && !json::flag(summary, "stale") && json::s(summary, "role") != "unknown"
}

/// 启用、带 RT、凭据没有错误
pub(crate) fn summary_usable(summary: &Value) -> bool {
    json::at(summary, "enabled").as_bool() == Some(true)
        && json::at(summary, "hasRefreshToken").as_bool() == Some(true)
        && json::s(summary, "status") != "error"
        && !json::s(summary, "accountId").is_empty()
}

/// 是否是可以拿来补位的 Free 池账号
fn refill_source(account: &Value) -> bool {
    let groups = json::arr(account, "groups");
    groups
        .iter()
        .any(|g| json::s(g, "name").eq_ignore_ascii_case(POOL_GROUP_NAME))
        && !groups
            .iter()
            .any(|g| json::s(g, "name").eq_ignore_ascii_case(IMAGE_GROUP_NAME))
}

pub(crate) fn pool_ready(child: &Value) -> bool {
    let summary = json::at(child, "gateway");
    summary_known(summary)
        && json::s(summary, "role") == "pool"
        && refill_source(summary)
        && json::s(summary, "planType") == "free"
        && summary_usable(summary)
        && !summary_banned(summary)
}

/// 网关账号备注里的登录资料：`邮箱----密码----[其它]----2FA 密钥`
pub(crate) fn login_from_notes(email: &str, notes: &str) -> Option<(String, String)> {
    let trimmed = notes.trim();
    if email.trim().is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    gateway_fleet_kit::credential_field_candidates(trimmed)
        .into_iter()
        .find_map(|parts| {
            if !(3..=5).contains(&parts.len())
                || !parts
                    .first()
                    .is_some_and(|first| first.trim().eq_ignore_ascii_case(email.trim()))
            {
                return None;
            }
            let password = parts.get(1)?.clone();
            let totp = parts.last()?.trim().replace(' ', "");
            (!password.is_empty() && !totp.is_empty()).then_some((password, totp))
        })
}

fn set_child_gateway(st: &mut State, child_id: &str, summary: Value) {
    st.update_child(child_id, |child| {
        json::set(child, "gateway", summary);
    });
}

fn stale_summary(previous: &Value, message: &str) -> Value {
    let mut next = if previous.is_object() {
        previous.clone()
    } else {
        json!({})
    };
    if json::s(&next, "role").is_empty() {
        json::set(&mut next, "role", json!("unknown"));
    }
    json::set(&mut next, "stale", json!(true));
    json::set(&mut next, "checkError", json!(rs::redact_message(message)));
    json::set(&mut next, "checkedAt", json!(json::now_iso()));
    next
}

fn absent_summary(previous: &Value) -> Value {
    if json::s(previous, "role") == "deleted" {
        let mut kept = previous.clone();
        json::del(&mut kept, "stale");
        json::del(&mut kept, "checkError");
        json::set(&mut kept, "checkedAt", json!(json::now_iso()));
        kept
    } else {
        json!({ "role": "missing", "checkedAt": json::now_iso() })
    }
}

async fn checked_account_summary(ctx: &Ctx, account: &Value, role: &str) -> Value {
    let mut summary = account_summary(account, role);
    if json::at(account, "enabled").as_bool() != Some(false)
        || !json::text(&summary, "errorReason").is_empty()
    {
        return summary;
    }
    let account_id = json::text(account, "id");
    if account_id.is_empty() {
        return summary;
    }
    if let Ok(current) = runtime(ctx, &account_id).await
        && json::s(&current, "credential_state") == "banned"
    {
        json::set(&mut summary, "errorReason", json!("account_banned"));
    }
    summary
}

fn management_summary_allowed(summary: &Value) -> bool {
    !summary_banned(summary)
        && (!summary.is_object()
            || json::s(summary, "role") == "missing"
            || summary_healthy(summary))
}

fn child_id_by_email(st: &State, email: &str) -> Option<String> {
    let email = json::lower(email);
    if email.is_empty() {
        return None;
    }
    st.children
        .iter()
        .find(|child| json::lower_at(child, "email") == email)
        .map(|child| json::text(child, "id"))
        .filter(|id| !id.is_empty())
}

fn pool_account_role(st: &State, account: &Value) -> &'static str {
    let workspace = account_workspace(account);
    if !workspace.is_empty()
        && st
            .mothers
            .iter()
            .any(|mother| json::text(mother, "accountId") == workspace)
    {
        "other"
    } else {
        "pool"
    }
}

// ---------- Free 池 ----------

/// 把 Free 池分组里的账号同步成本地记录：新账号建记录，已有记录更新登录资料与网关摘要；
/// 已离开 Free 池分组的记录不再作为补位候选
pub(crate) async fn sync_pool(ctx: &Ctx, st: &mut State) -> Value {
    let groups = match resolve_groups(ctx, st, false).await {
        Ok(groups) => groups,
        Err(error) => return error,
    };
    let accounts = match group_accounts(ctx, &groups.pool.id).await {
        Ok(accounts) => accounts,
        Err(error) => return error,
    };
    let mut seen = HashSet::new();
    let mut duplicates = HashSet::new();
    for account in &accounts {
        let email = json::lower_at(account, "email");
        if !email.is_empty() && !seen.insert(email.clone()) {
            duplicates.insert(email);
        }
    }
    for child in &mut st.children {
        if duplicates.contains(&json::lower_at(child, "email")) {
            json::set(
                child,
                "gateway",
                stale_summary(&Value::Null, "同邮箱存在多个网关账号"),
            );
        }
    }
    seen.clear();
    let mut adopted = 0_usize;
    let mut updated = 0_usize;
    let mut without_login = 0_usize;
    let mut ready = 0_usize;
    for account in &accounts {
        let email = json::lower_at(account, "email");
        if email.is_empty() || duplicates.contains(&email) || !seen.insert(email.clone()) {
            continue;
        }
        let role = if refill_source(account) {
            pool_account_role(st, account)
        } else {
            "other"
        };
        let summary = checked_account_summary(ctx, account, role).await;
        if role == "pool"
            && json::s(&summary, "planType") == "free"
            && summary_usable(&summary)
            && !summary_banned(&summary)
        {
            ready = ready.saturating_add(1);
        }
        let login = login_from_notes(&email, json::s(account, "notes"));
        if login.is_none() {
            without_login = without_login.saturating_add(1);
        }
        if let Some(child_id) = child_id_by_email(st, &email) {
            st.update_child(&child_id, |child| {
                json::set(child, "gateway", summary);
                if let Some((password, totp)) = &login {
                    json::set(child, "password", json!(password));
                    json::set(child, "totp", json!(totp));
                }
            });
            updated = updated.saturating_add(1);
            continue;
        }
        let (password, totp) = login.unwrap_or_default();
        let mut child = accounts::child_from_imported_account(&json!({
            "email": email,
            "name": email,
            "password": password,
            "totp": totp,
            "planType": "free",
            "status": "ready",
        }));
        json::set(&mut child, "source", json!("gateway"));
        json::set(&mut child, "gateway", summary);
        st.children.push(child);
        adopted = adopted.saturating_add(1);
    }
    let mut left = 0_usize;
    for child in &mut st.children {
        let role = json::text(json::at(child, "gateway"), "role");
        if role == "pool" && !seen.contains(&json::lower_at(child, "email")) {
            let summary = json::object_at(child, "gateway");
            summary.insert("role".to_owned(), json!("left_pool"));
            summary.insert("checkedAt".to_owned(), json!(json::now_iso()));
            left = left.saturating_add(1);
        }
    }
    json!({
        "ok": true,
        "status": 200,
        "poolGroup": groups.pool.name,
        "accounts": seen.len(),
        "ambiguous": duplicates.len(),
        "ready": ready,
        "adopted": adopted,
        "updated": updated,
        "left": left,
        "withoutLogin": without_login,
    })
}

fn expires_iso(facts: &Value) -> Value {
    json::int(facts, "access_token_expires_at_ms")
        .map_or(Value::Null, |ms| json!(json::iso_from_ms(ms)))
}

fn fresh_access(facts: &Value) -> Option<String> {
    let token = json::text(json::at(facts, "material"), "access_token");
    let expires = json::int(facts, "access_token_expires_at_ms")?;
    (!token.is_empty() && expires > json::now_ms().saturating_add(TOKEN_SKEW_MS)).then_some(token)
}

/// Free 池账号取 Free 凭据：直接用网关保存的 AT，本地不保存 RT，也不自行刷新或登录。
/// 不是 Free 池账号时返回 `None`，由调用方走原来的本地流程
pub(crate) async fn hydrate_free_token(ctx: &Ctx, st: &mut State, child_id: &str) -> Option<Value> {
    let summary = json::at(st.child(child_id)?, "gateway").clone();
    let account_id = json::text(&summary, "accountId");
    if account_id.is_empty() || json::s(&summary, "role") != "pool" {
        return None;
    }
    let credential = match credential(ctx, &account_id).await {
        Ok(credential) => credential,
        Err(error) => return Some(error),
    };
    let facts = json::at(&credential, "facts");
    if json::lower_at(facts, "plan_type") != "free" {
        return Some(json::fail(
            409,
            "gateway_account_not_free",
            "网关账号已不是 Free 套餐，不能再作为 Free 池账号",
        ));
    }
    let Some(access_token) = fresh_access(facts) else {
        return Some(json::fail(
            409,
            "gateway_credential_unavailable",
            "网关账号的 Free 凭据已过期，等待网关刷新或重新授权",
        ));
    };
    let workspace = json::text(facts, "upstream_account_id");
    let user = json::text(facts, "upstream_user_id");
    let expires_at = expires_iso(facts);
    st.update_child(child_id, |child| {
        json::set(child, "accessToken", json!(access_token));
        json::set(child, "refreshToken", json!(""));
        json::set(child, "expiresAt", expires_at);
        json::set(child, "token", json!(model::preview(&access_token)));
        json::set(child, "plan", json!("free"));
        if !workspace.is_empty() {
            json::set(child, "accountId", json!(workspace));
        }
        if !user.is_empty() {
            json::set(child, "chatgptUserId", json!(user));
        }
        crate::auth::set_child_free_auth_ready(child, "已取用网关账号的 Free 凭据");
    });
    Some(json!({ "ok": true, "status": 200, "source": "gateway" }))
}

// ---------- Team 侧读取 ----------

fn mother_workspace(st: &State, mother_id: &str) -> Option<(String, String, String)> {
    let mother = st.mother(mother_id)?;
    let workspace = json::text(mother, "accountId");
    if workspace.is_empty() {
        return None;
    }
    Some((
        workspace,
        json::text(mother, "team"),
        json::lower_at(mother, "email"),
    ))
}

/// 网关账号的工作区
fn account_workspace(account: &Value) -> String {
    let workspace = json::text(account, "accountId");
    if workspace.is_empty() {
        json::text(account, "upstreamAccountId")
    } else {
        workspace
    }
}

/// 同邮箱网关账号里工作区为该 Team 的那个
fn team_account<'a>(accounts: &'a [Value], workspace: &str) -> Option<&'a Value> {
    accounts
        .iter()
        .find(|account| account_workspace(account) == workspace)
}

fn role_for(account: &Value, groups: Option<&Groups>, workspace: &str) -> &'static str {
    let Some(groups) = groups else {
        return "other";
    };
    if groups
        .mother
        .as_ref()
        .is_some_and(|mother| in_group(account, &mother.id))
        && json::text(account, "accountId") == workspace
    {
        "mother"
    } else if in_group(account, &groups.member.id) && json::text(account, "accountId") == workspace
    {
        "member"
    } else if json::arr(account, "groups")
        .iter()
        .any(|group| json::s(group, "name").eq_ignore_ascii_case(IMAGE_GROUP_NAME))
    {
        "image"
    } else if in_group(account, &groups.pool.id) {
        "pool"
    } else {
        "other"
    }
}

/// 用网关保存的 Team 令牌刷新本地记录里的 AT，并清掉本地 RT
async fn hydrate_team_token(
    ctx: &Ctx,
    account_id: &str,
    workspace: &str,
) -> Option<(String, Value)> {
    let credential = credential(ctx, account_id).await.ok()?;
    let facts = json::at(&credential, "facts");
    if json::text(facts, "upstream_account_id") != workspace {
        return None;
    }
    let token = fresh_access(facts)?;
    Some((token, expires_iso(facts)))
}

fn store_member_token(child: &mut Value, workspace: &str, token: &str, expires_at: &Value) {
    let tokens = json::object_at(child, "workspaceTokens");
    let entry = tokens
        .entry(workspace.to_owned())
        .or_insert_with(|| json!({}));
    json::set(entry, "accessToken", json!(token));
    json::set(entry, "expiresAt", expires_at.clone());
    json::set(entry, "refreshToken", json!(""));
    json::set(entry, "source", json!("gateway"));
}

/// 一个 Team 开始任何上游操作之前调用：母号、管理员与成员的令牌和封禁状态以网关为准。
/// 网关判定封禁的成员记为封禁（证据来源为网关）
pub(crate) async fn hydrate_team(ctx: &Ctx, st: &mut State, mother_id: &str) -> Value {
    if st.mother(mother_id).is_some_and(managers::needs_ban_review) {
        return managers::review_required();
    }
    let Some((workspace, team, mother_email)) = mother_workspace(st, mother_id) else {
        return json::fail(400, "workspace_id_required", "Team 缺少工作区 ID");
    };
    let groups = resolve_groups(ctx, st, false).await.ok();
    let mut checked = 0_usize;
    let mut hydrated = 0_usize;
    let mut banned = Vec::new();
    let mut warnings = Vec::new();

    if !mother_email.is_empty() && !st.mother(mother_id).is_some_and(managers::mother_is_banned) {
        match accounts_by_email(ctx, &mother_email).await {
            Ok(found) => {
                if let Some(account) = team_account(&found, &workspace) {
                    checked = checked.saturating_add(1);
                    let summary = checked_account_summary(
                        ctx,
                        account,
                        role_for(account, groups.as_ref(), &workspace),
                    )
                    .await;
                    let account_id = json::text(account, "id");
                    let mother_banned = summary_banned(&summary);
                    let usable = summary_usable(&summary) && !mother_banned;
                    let recorded_summary = summary.clone();
                    st.update_mother(mother_id, |mother| {
                        json::set(mother, "gateway", summary);
                    });
                    if mother_banned {
                        sync::mark_mother_banned(st, mother_id, "gateway", &recorded_summary);
                    }
                    if usable
                        && let Some((token, expires_at)) =
                            hydrate_team_token(ctx, &account_id, &workspace).await
                    {
                        st.update_mother(mother_id, |mother| {
                            json::set(mother, "accessToken", json!(token));
                            json::set(mother, "refreshToken", json!(""));
                            json::set(mother, "expiresAt", expires_at);
                            json::set(mother, "token", json!(model::preview(&token)));
                        });
                        hydrated = hydrated.saturating_add(1);
                    }
                } else {
                    st.update_mother(mother_id, |mother| {
                        let previous = json::at(mother, "gateway").clone();
                        json::set(mother, "gateway", absent_summary(&previous));
                    });
                }
            }
            Err(error) => {
                let message = json::text(&error, "message");
                warnings.push(message.clone());
                st.update_mother(mother_id, |mother| {
                    let previous = json::at(mother, "gateway").clone();
                    json::set(mother, "gateway", stale_summary(&previous, &message));
                });
            }
        }
    }

    let member_ids = st
        .children
        .iter()
        .filter(|child| model::is_child_member_of_team(child, &team))
        .map(|child| json::text(child, "id"))
        .filter(|id| !id.is_empty())
        .collect::<Vec<_>>();
    let owner_emails = st
        .mother(mother_id)
        .map(|mother| {
            json::arr(mother, "ownerAccounts")
                .iter()
                .map(|owner| json::lower_at(owner, "email"))
                .filter(|email| !email.is_empty() && *email != mother_email)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let mut emails = member_ids
        .iter()
        .filter_map(|id| {
            st.child(id)
                .map(|child| (Some(id.clone()), json::lower_at(child, "email")))
        })
        .collect::<Vec<_>>();
    for email in owner_emails {
        if !emails.iter().any(|(_, known)| *known == email) {
            emails.push((child_id_by_email(st, &email), email));
        }
    }
    for (child_id, email) in emails {
        if email.is_empty() {
            continue;
        }
        let found = match accounts_by_email(ctx, &email).await {
            Ok(found) => found,
            Err(error) => {
                let message = json::text(&error, "message");
                warnings.push(message.clone());
                if let Some(child_id) = &child_id {
                    st.update_child(child_id, |child| {
                        let previous = json::at(child, "gateway").clone();
                        json::set(child, "gateway", stale_summary(&previous, &message));
                    });
                }
                continue;
            }
        };
        checked = checked.saturating_add(1);
        let account = found.first();
        let Some(account) = account else {
            if let Some(child_id) = &child_id {
                st.update_child(child_id, |child| {
                    let previous = json::at(child, "gateway").clone();
                    json::set(child, "gateway", absent_summary(&previous));
                });
            }
            continue;
        };
        let summary =
            checked_account_summary(ctx, account, role_for(account, groups.as_ref(), &workspace))
                .await;
        let account_id = json::text(account, "id");
        let same_workspace = account_workspace(account) == workspace;
        let usable = summary_usable(&summary)
            && !summary_banned(&summary)
            && !child_id
                .as_ref()
                .and_then(|id| st.child(id))
                .is_some_and(sync::child_is_banned);
        if summary_banned(&summary)
            && let Some(child_id) = &child_id
        {
            let already = st.child(child_id).is_some_and(sync::child_is_banned);
            if !already {
                sync::mark_child_banned(
                    st,
                    child_id,
                    mother_id,
                    &json!({ "source": "gateway", "code": "account_banned", "message": BAN_MESSAGE }),
                );
            }
            banned.push(email.clone());
        }
        if let Some(child_id) = &child_id {
            set_child_gateway(st, child_id, summary);
        }
        if !(same_workspace && usable) {
            continue;
        }
        let Some((token, expires_at)) = hydrate_team_token(ctx, &account_id, &workspace).await
        else {
            continue;
        };
        if let Some(child_id) = &child_id {
            st.update_child(child_id, |child| {
                store_member_token(child, &workspace, &token, &expires_at);
            });
        }
        st.update_mother(mother_id, |mother| {
            for owner in json::array_at(mother, "ownerAccounts").iter_mut() {
                if json::lower_at(owner, "email") == email {
                    json::set(owner, "accessToken", json!(token));
                    json::set(owner, "refreshToken", json!(""));
                    json::set(owner, "expiresAt", expires_at.clone());
                }
            }
        });
        hydrated = hydrated.saturating_add(1);
    }
    json!({
        "ok": warnings.is_empty(),
        "status": if warnings.is_empty() { 200 } else { 207 },
        "checked": checked,
        "hydrated": hydrated,
        "banned": banned,
        "warnings": warnings,
    })
}

fn confirmed_member(account: &Value, id: &str, email: &str, workspace: &str) -> bool {
    !id.is_empty()
        && !workspace.is_empty()
        && !email.is_empty()
        && json::s(account, "id") == id
        && json::lower_at(account, "email") == email
        && account_workspace(account) == workspace
        && team_plan(json::s(account, "planType"))
}

async fn correct_group(
    ctx: &Ctx,
    account: &Value,
    email: &str,
    workspace: &str,
    target: &GroupRef,
) -> Result<Value, Value> {
    let id = json::text(account, "id");
    let unconfirmed = || json::fail(409, "group_unconfirmed", "网关订阅、工作区或分组尚未核实");
    if id.is_empty() || json::lower_at(account, "email") != email || summary_banned(account) {
        return Err(unconfirmed());
    }
    admin(
        ctx,
        "POST",
        "/api/admin/accounts/refresh",
        Some(&json!({"accountId":id})),
        REPLACE_TIMEOUT,
    )
    .await?;
    let current = detail(ctx, &id).await?.ok_or_else(unconfirmed)?;
    if !confirmed_member(&current, &id, email, workspace) || summary_banned(&current) {
        return Err(unconfirmed());
    }
    if !in_group(&current, &target.id) || json::arr(&current, "groups").len() != 1 {
        set_groups(ctx, &id, &[&target.id], None).await?;
    }
    let checked = detail(ctx, &id).await?.ok_or_else(unconfirmed)?;
    if !confirmed_member(&checked, &id, email, workspace)
        || !in_group(&checked, &target.id)
        || json::arr(&checked, "groups").len() != 1
    {
        return Err(unconfirmed());
    }
    Ok(checked)
}

// 仅完整同步得到的在组成员参与核对，邀请和仅存于历史记录的账号不参与
pub(crate) async fn reconcile_roster(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    members: &[Value],
) {
    let Some(mother) = st.mother(mother_id) else {
        return;
    };
    let workspace = json::text(mother, "accountId");
    let primary = json::lower_at(mother, "email");
    let groups = resolve_groups(ctx, st, false).await.ok();
    let mut summaries = json!({});
    for member in members
        .iter()
        .filter(|item| crate::upstream::member_is_active(item))
    {
        let email = json::lower_at(member, "email");
        if email.is_empty() || summaries.get(&email).is_some() {
            continue;
        }
        let target = groups.as_ref().and_then(|g| {
            if email == primary {
                g.mother.as_ref()
            } else {
                Some(&g.member)
            }
        });
        let summary = match accounts_by_email(ctx, &email).await {
            Ok(found) if found.is_empty() => absent_summary(&Value::Null),
            Ok(found) if found.len() == 1 => {
                let Some(account) = found.first() else {
                    continue;
                };
                let role = role_for(account, groups.as_ref(), &workspace);
                let mut summary = checked_account_summary(ctx, account, role).await;
                if workspace.is_empty()
                    || account_workspace(account) != workspace
                    || !team_plan(json::s(account, "planType"))
                {
                    json::set(&mut summary, "workspaceMismatch", json!(true));
                } else if let Some(target) = target {
                    if !in_group(account, &target.id) || json::arr(account, "groups").len() != 1 {
                        json::set(&mut summary, "groupMismatch", json!(true));
                        if !summary_banned(&summary)
                            && (email != primary
                                || crate::policy::is_owner_role(json::at(member, "role")))
                        {
                            match correct_group(ctx, account, &email, &workspace, target).await {
                                Ok(current) => {
                                    summary = account_summary(
                                        &current,
                                        role_for(&current, groups.as_ref(), &workspace),
                                    )
                                }
                                Err(error) => {
                                    json::set(
                                        &mut summary,
                                        "checkError",
                                        json!(rs::redact_message(&json::text(&error, "message"))),
                                    );
                                    json::set(&mut summary, "stale", json!(true));
                                }
                            }
                        }
                    }
                } else {
                    summary = stale_summary(&summary, "目标分组未核实");
                }
                summary
            }
            Ok(_) => stale_summary(&Value::Null, "同邮箱存在多个网关账号"),
            Err(_) => stale_summary(&Value::Null, "网关账号查询失败"),
        };
        if email == primary {
            st.update_mother(mother_id, |mother| {
                json::set(mother, "gateway", summary.clone())
            });
        } else if let Some(id) = child_id_by_email(st, &email) {
            set_child_gateway(st, &id, summary.clone());
        } else {
            json::set(&mut summaries, &email, summary);
        }
    }
    st.update_mother(mother_id, |mother| {
        json::set(mother, "rosterGateways", summaries)
    });
}

fn refreshed_account_role(
    gateway_settings: &Value,
    account: &Value,
    workspace: &str,
) -> &'static str {
    let mother_group = json::text(gateway_settings, "motherGroupId");
    let member_group = json::text(gateway_settings, "memberGroupId");
    let group_named = |expected: &str| {
        json::arr(account, "groups").iter().any(|group| {
            json::text(group, "name")
                .trim()
                .eq_ignore_ascii_case(expected)
        })
    };
    let matched_workspace = account_workspace(account) == workspace;
    if matched_workspace
        && ((!mother_group.is_empty() && in_group(account, &mother_group))
            || (mother_group.is_empty() && group_named(MOTHER_GROUP_NAME)))
    {
        "mother"
    } else if matched_workspace
        && ((!member_group.is_empty() && in_group(account, &member_group))
            || (member_group.is_empty() && group_named(MEMBER_GROUP_NAME)))
    {
        "member"
    } else if group_named(IMAGE_GROUP_NAME) {
        "image"
    } else if group_named(POOL_GROUP_NAME) {
        "pool"
    } else {
        "other"
    }
}

// 只缓存本次名单需要的无凭据摘要，任务轮询共享短期结果
pub(crate) struct TeamDirectory {
    observed: std::time::Instant,
    settings: Value,
    entries: HashMap<String, Value>,
}

async fn read_directory(
    ctx: &Ctx,
    settings: &Value,
    emails: HashSet<String>,
) -> Result<TeamDirectory, Value> {
    const STATUS_PAGE_SIZE: usize = 200;
    let mut entries = emails
        .into_iter()
        .map(|email| (email, Value::Null))
        .collect::<HashMap<_, _>>();
    let mut ids = HashSet::new();
    let mut expected = None;
    let incomplete = || json::fail(502, "directory_incomplete", "网关账号目录未完整读回");
    for page in 1..=ACCOUNT_PAGES {
        let data = admin(
            ctx,
            "GET",
            &format!(
                "/api/admin/accounts/status-page?provider=openai&page={page}&pageSize={STATUS_PAGE_SIZE}"
            ),
            None,
            ADMIN_TIMEOUT,
        )
        .await?;
        let rows = json::at(&data, "items").as_array().ok_or_else(incomplete)?;
        let total = json::at(json::at(&data, "page"), "total")
            .as_u64()
            .ok_or_else(incomplete)?;
        if expected.replace(total).is_some_and(|old| old != total) {
            return Err(incomplete());
        }
        for account in rows {
            let id = json::text(account, "id");
            if id.is_empty() || !ids.insert(id) {
                return Err(incomplete());
            }
            let email = json::lower_at(account, "email");
            let Some(slot) = entries.get_mut(&email) else {
                continue;
            };
            if !slot.is_null() {
                *slot = stale_summary(&Value::Null, "同邮箱存在多个网关账号");
                continue;
            }
            let role = refreshed_account_role(settings, account, &account_workspace(account));
            *slot = checked_account_summary(ctx, account, role).await;
        }
        if u64::try_from(ids.len()).ok() == Some(total) {
            return Ok(TeamDirectory {
                observed: std::time::Instant::now(),
                settings: settings.clone(),
                entries,
            });
        }
        if rows.len() < STATUS_PAGE_SIZE {
            return Err(incomplete());
        }
    }
    Err(incomplete())
}

fn project_account(
    row: &mut Value,
    workspace: &str,
    expected_role: &str,
    directory: Option<&TeamDirectory>,
) {
    let email = json::lower_at(row, "email");
    let summary = match directory.and_then(|data| data.entries.get(&email)) {
        None => stale_summary(&Value::Null, "网关账号待核实"),
        Some(Value::Null) => absent_summary(&Value::Null),
        Some(value) => {
            let mut summary = value.clone();
            if !json::flag(value, "stale") {
                let plan = json::s(value, "planType");
                let different = workspace.is_empty()
                    || json::s(value, "workspaceId") != workspace
                    || (!plan.is_empty() && !team_plan(plan));
                if different {
                    json::set(&mut summary, "workspaceMismatch", json!(true));
                } else if !expected_role.is_empty()
                    && (json::s(value, "role") != expected_role
                        || json::arr(value, "groups").len() != 1)
                {
                    json::set(&mut summary, "groupMismatch", json!(true));
                }
            }
            summary
        }
    };
    let public = model::public_gateway(&summary);
    let authorization = json::at(row, "authorizationResult");
    let recovered = json::s(authorization, "status") == "success"
        && summary_healthy(&summary)
        && !json::flag(&summary, "groupMismatch")
        && !json::flag(&summary, "workspaceMismatch")
        && json::s(authorization, "verifiedAccountId") == json::s(&summary, "accountId")
        && json::s(authorization, "verifiedEmail") == email
        && json::int(authorization, "finishedAt").is_some_and(|finished| {
            finished
                > json::ms_at(row, "banConfirmedAt")
                    .or_else(|| json::ms_at(row, "bannedAt"))
                    .unwrap_or(0)
                && json::ms_at(&summary, "checkedAt").is_some_and(|checked| checked >= finished)
        });
    json::set(row, "recoveryVerified", json!(recovered));
    if !matches!(json::s(&summary, "role"), "missing" | "deleted") {
        for key in ["quota5h", "quota7d"] {
            json::set(
                row,
                key,
                json::at(json::at(&public, key), "remaining").clone(),
            );
        }
        json::del(row, "quotaSnapshot");
        json::set(
            row,
            "quotaUpdatedAt",
            json::at(&public, "quotaRefreshedAt").clone(),
        );
    }
    json::set(row, "gateway", public);
}

pub(crate) async fn project_directory(ctx: &Ctx, view: &mut Value, polling: bool) {
    let mothers = json::arr(view, "mothers");
    if mothers.is_empty() {
        for team in json::array_at(view, "teams") {
            json::del(team, "_memberFacts");
        }
        return;
    }
    let mut emails: HashSet<_> = mothers
        .iter()
        .map(|row| json::lower_at(row, "email"))
        .collect();
    for team in json::arr(view, "teams") {
        if let Some(members) = team.get("memberEmails").and_then(Value::as_array) {
            emails.extend(members.iter().filter_map(Value::as_str).map(json::lower));
        } else {
            emails.extend(
                json::arr(team, "currentAccounts")
                    .iter()
                    .map(|row| json::lower_at(row, "email")),
            );
        }
    }
    emails.remove("");
    let settings = json::at(json::at(view, "settings"), "gateway");
    let requested = std::time::Instant::now();
    let mut cache = ctx.directory.lock().await;
    let reuse = cache.as_ref().is_some_and(|data| {
        (data.observed >= requested
            || (polling && data.observed.elapsed() < Duration::from_secs(30)))
            && &data.settings == settings
            && emails.iter().all(|email| data.entries.contains_key(email))
    });
    if !reuse {
        *cache = tokio::time::timeout(
            Duration::from_secs(8),
            read_directory(ctx, settings, emails),
        )
        .await
        .ok()
        .and_then(Result::ok);
    }
    let mut workspaces = HashMap::new();
    let mut names = HashMap::new();
    for mother in json::array_at(view, "mothers") {
        let workspace = json::text(mother, "accountId");
        let email = json::lower_at(mother, "email");
        project_account(mother, &workspace, "mother", cache.as_ref());
        let name = model::team_display_name(mother);
        if !workspace.is_empty() && !name.is_empty() {
            names.insert(workspace.clone(), name);
        }
        workspaces.insert(
            json::text(mother, "id"),
            (workspace, email, display_banned(mother)),
        );
    }
    for team in json::array_at(view, "teams") {
        let mut facts = json::del(team, "_memberFacts").unwrap_or(Value::Null);
        let Some((workspace, owner, owner_banned)) = workspaces.get(json::s(team, "id")) else {
            continue;
        };
        let Some(rows) = facts.as_array_mut().or_else(|| {
            team.get_mut("currentAccounts")
                .and_then(Value::as_array_mut)
        }) else {
            continue;
        };
        let mut total = 0;
        let mut banned = 0;
        let mut mismatches = 0;
        for row in rows {
            let invite = json::s(row, "status") == "invite_pending";
            let email = json::lower_at(row, "email");
            let is_owner = !email.is_empty() && &email == owner;
            let role = if invite {
                ""
            } else if is_owner {
                "mother"
            } else {
                "member"
            };
            project_account(row, workspace, role, cache.as_ref());
            if invite {
                continue;
            }
            total += 1;
            let is_banned = if is_owner {
                *owner_banned
            } else {
                display_banned(row)
            };
            if is_banned {
                banned += 1;
            }
            let gateway = json::at(row, "gateway");
            if json::flag(gateway, "workspaceMismatch") {
                if let Some(name) = names.get(json::s(gateway, "workspaceId")) {
                    json::object_at(row, "gateway").insert("workspaceName".to_owned(), json!(name));
                }
            } else if json::flag(gateway, "groupMismatch") {
                mismatches += 1;
            }
        }
        json::set(
            team,
            "memberSummary",
            json!({"total":total,"banned":banned,"groupMismatch":mismatches}),
        );
    }
}

fn display_banned(record: &Value) -> bool {
    let gateway = json::at(record, "gateway");
    !json::flag(gateway, "stale")
        && (summary_banned(gateway)
            || (managers::mother_is_banned(record)
                && !json::flag(record, "recoveryVerified")
                && !json::flag(gateway, "healthy")))
}

pub(crate) async fn refresh_mother_summary(ctx: &Ctx, st: &mut State, mother_id: &str) {
    let Some((workspace, _, email)) = mother_workspace(st, mother_id) else {
        return;
    };
    let summary = if email.is_empty() {
        stale_summary(&Value::Null, "母号邮箱待核实")
    } else {
        match accounts_by_email(ctx, &email).await {
            Ok(found) => match found.as_slice() {
                [] => absent_summary(&Value::Null),
                [account] => {
                    let role = refreshed_account_role(
                        json::at(&st.settings, "gateway"),
                        account,
                        &workspace,
                    );
                    checked_account_summary(ctx, account, role).await
                }
                _ => stale_summary(&Value::Null, "同邮箱存在多个网关账号"),
            },
            Err(_) => stale_summary(&Value::Null, "网关账号待核实"),
        }
    };
    st.update_mother(mother_id, |mother| json::set(mother, "gateway", summary));
}

/// 手动移出前只刷新一个子号的网关摘要；查询失败按 stale 规则保留旧摘要
pub(crate) async fn refresh_child_summary(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    child_id: &str,
) -> Value {
    let Some((workspace, _, _)) = mother_workspace(st, mother_id) else {
        return json::fail(400, "workspace_id_required", "Team 缺少工作区 ID");
    };
    let Some(child) = st.child(child_id).cloned() else {
        return json::fail(404, "child_not_found", "成员记录不存在");
    };
    let email = json::lower_at(&child, "email");
    if email.is_empty() {
        let message = "成员缺少邮箱，无法刷新网关摘要";
        let previous = json::at(&child, "gateway").clone();
        let stale = stale_summary(&previous, message);
        st.update_child(child_id, |current| {
            json::set(current, "gateway", stale.clone());
        });
        let mut result = json::fail(400, "email_required", message);
        json::set(&mut result, "gateway", stale);
        json::set(&mut result, "stale", json!(true));
        return result;
    }
    let found = match accounts_by_email(ctx, &email).await {
        Ok(found) => found,
        Err(error) => {
            let message = json::text(&error, "message");
            let previous = json::at(&child, "gateway").clone();
            let stale = stale_summary(&previous, &message);
            st.update_child(child_id, |current| {
                json::set(current, "gateway", stale.clone());
            });
            let mut result = if error.is_object() {
                error
            } else {
                json::fail(502, "gateway_lookup_failed", "网关账号查询失败")
            };
            json::set(&mut result, "ok", json!(false));
            if json::status(&result) == 0 {
                json::set(&mut result, "status", json!(502));
            }
            json::set(&mut result, "gateway", stale);
            json::set(&mut result, "stale", json!(true));
            return result;
        }
    };
    let summary = if let Some(account) = found.first() {
        let role = refreshed_account_role(json::at(&st.settings, "gateway"), account, &workspace);
        checked_account_summary(ctx, account, role).await
    } else {
        let previous = json::at(&child, "gateway").clone();
        absent_summary(&previous)
    };
    st.update_child(child_id, |current| {
        json::set(current, "gateway", summary.clone());
    });
    json!({
        "ok": true,
        "status": 200,
        "gateway": summary,
        "stale": false,
    })
}

// ---------- 写入网关 ----------

fn handed_refresh_token(st: &State, refresh_token: &str) -> bool {
    refresh_token.trim().is_empty() || rs::refresh_token_handed_to_rs(st, refresh_token)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrainState {
    Ready,
    Waiting,
    Unknown,
}

fn drain_state_from_used_slots(used_slots: &Value) -> DrainState {
    match used_slots.as_u64() {
        Some(0) => DrainState::Ready,
        Some(_) => DrainState::Waiting,
        None => DrainState::Unknown,
    }
}

fn account_drain_state(account: &Value) -> DrainState {
    drain_state_from_used_slots(json::at(json::at(account, "capacity"), "usedSlots"))
}

fn replace_rt_body(
    account_id: &str,
    revision: i64,
    refresh_token: &str,
    allow_change: bool,
) -> Value {
    let mut body = json!({
        "accountId": account_id,
        "expectedCredentialRevision": revision,
        "refreshToken": refresh_token,
        "allowAnyStatus": true,
    });
    if allow_change {
        json::set(&mut body, "allowWorkspaceAndPlanChange", json!(true));
        json::set(&mut body, "allowPlanMismatch", json!(true));
    }
    body
}

struct ReplaceRefreshOutcome {
    disabled: bool,
    result: Result<(), Value>,
}

fn replace_outcome(disabled: bool, result: Result<(), Value>) -> ReplaceRefreshOutcome {
    ReplaceRefreshOutcome { disabled, result }
}

async fn quota_account(ctx: &Ctx, account_id: &str) -> Result<Value, Value> {
    let encoded = account_id
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        .then_some(account_id)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| json::fail(400, "gateway_account_invalid", "网关账号标识无效"))?;
    let data = admin(
        ctx,
        "GET",
        &format!("/api/admin/accounts/quota?accountId={encoded}"),
        None,
        ADMIN_TIMEOUT,
    )
    .await?;
    let account = json::at(&data, "account").clone();
    if account.is_object() {
        Ok(account)
    } else {
        Ok(data)
    }
}

/// 用本地刚取得的 RT 替换网关账号的凭据；`allow_change` 为真时允许改工作区和套餐（Free 加入 Team）
async fn replace_refresh_token(
    ctx: &Ctx,
    account_id: &str,
    refresh_token: &str,
    allow_change: bool,
) -> ReplaceRefreshOutcome {
    let initial = match quota_account(ctx, account_id).await {
        Ok(account) => account,
        Err(error) => return replace_outcome(false, Err(error)),
    };
    let enabled = json::at(&initial, "enabled").as_bool() == Some(true);
    let mut disabled = false;
    let mut seeded = if enabled { None } else { Some(initial) };
    if enabled {
        if let Err(error) = disable_account(ctx, account_id).await {
            return replace_outcome(true, Err(error));
        }
        disabled = true;
    }
    let deadline = tokio::time::Instant::now() + DRAIN_TIMEOUT;
    loop {
        let account = if let Some(account) = seeded.take() {
            account
        } else {
            match quota_account(ctx, account_id).await {
                Ok(account) => account,
                Err(error) => return replace_outcome(disabled, Err(error)),
            }
        };
        match account_drain_state(&account) {
            DrainState::Ready => break,
            DrainState::Unknown => {
                return replace_outcome(
                    disabled,
                    Err(json::fail(
                        502,
                        "gateway_capacity_unknown",
                        "网关账号并发状态未知，未更换凭据",
                    )),
                );
            }
            DrainState::Waiting => {
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    return replace_outcome(
                        disabled,
                        Err(json::fail(
                            409,
                            "gateway_account_busy",
                            "等待网关账号在途请求排空超时，未更换凭据",
                        )),
                    );
                }
                tokio::time::sleep((deadline - now).min(DRAIN_POLL_INTERVAL)).await;
            }
        }
    }
    let current = match runtime(ctx, account_id).await {
        Ok(current) => current,
        Err(error) => return replace_outcome(disabled, Err(error)),
    };
    let Some(revision) = json::int(&current, "credential_revision").filter(|value| *value > 0)
    else {
        return replace_outcome(
            disabled,
            Err(json::fail(
                502,
                "gateway_revision_missing",
                "网关账号凭据版本无效",
            )),
        );
    };
    let body = replace_rt_body(account_id, revision, refresh_token, allow_change);
    let reply = match admin(
        ctx,
        "POST",
        "/api/admin/accounts/oauth/replace-rt",
        Some(&body),
        REPLACE_TIMEOUT,
    )
    .await
    {
        Ok(reply) => reply,
        Err(error) => return replace_outcome(disabled, Err(error)),
    };
    if json::text(&reply, "accountId") != account_id
        || json::int(&reply, "credentialRevision") != Some(revision.saturating_add(1))
    {
        return replace_outcome(
            disabled,
            Err(json::fail(
                502,
                "gateway_replace_unconfirmed",
                "网关换凭据的回执不一致，请在账号管理里核对",
            )),
        );
    }
    replace_outcome(disabled, Ok(()))
}

fn append_error_context(mut error: Value, context: &str, detail: &Value) -> Value {
    if !error.is_object() {
        error = json::fail(500, "gateway_error", context);
    }
    let base = json::text(&error, "message");
    let suffix = if detail.is_null() {
        String::new()
    } else {
        release_error_text(detail)
    };
    let message = if suffix.is_empty() {
        if base.is_empty() {
            context.to_owned()
        } else {
            format!("{base}；{context}")
        }
    } else if base.is_empty() {
        format!("{context}：{suffix}")
    } else {
        format!("{base}；{context}：{suffix}")
    };
    json::set(&mut error, "message", json!(message));
    error
}

async fn restore_account_enabled_confirmed(ctx: &Ctx, account_id: &str) -> Result<Value, Value> {
    let set_error = set_account_enabled(ctx, account_id, true).await.err();
    match detail(ctx, account_id).await {
        Ok(Some(account)) if json::at(&account, "enabled").as_bool() == Some(true) => Ok(account),
        Ok(Some(_)) => match set_error {
            Some(error) => Err(append_error_context(
                error,
                "读回账号仍为停用",
                &Value::Null,
            )),
            None => Err(json::fail(
                502,
                "gateway_restore_unconfirmed",
                "恢复启用后读回账号仍为停用",
            )),
        },
        Ok(None) => Err(json::fail(
            502,
            "gateway_restore_unconfirmed",
            "恢复启用后网关账号已不存在",
        )),
        Err(read_error) => match set_error {
            Some(mut error) => {
                let base = json::text(&error, "message");
                let message = format!(
                    "{base}；读回账号启用状态失败：{}",
                    release_error_text(&read_error)
                );
                json::set(&mut error, "message", json!(message));
                Err(error)
            }
            None => Err(read_error),
        },
    }
}

fn restore_pending_failure(mut error: Value, account_id: &str, context: &str) -> Value {
    let detail = release_error_text(&error);
    error = append_error_context(error, context, &Value::Null);
    if error.is_object() {
        json::set(&mut error, "accountId", json!(account_id));
        json::set(&mut error, "restorePending", json!(true));
        json::set(&mut error, "restoreError", json!(detail));
    }
    error
}

fn restore_pending_after_replace(account_id: &str, restore_error: &Value) -> Value {
    let detail = release_error_text(restore_error);
    let context = "网关换凭据成功，但恢复账号启用失败";
    let mut error = json::fail(502, "gateway_restore_pending", context);
    json::set(&mut error, "message", json!(format!("{context}：{detail}")));
    json::set(&mut error, "accountId", json!(account_id));
    json::set(&mut error, "restorePending", json!(true));
    json::set(&mut error, "restoreError", json!(detail));
    error
}

async fn restore_adopt_failure(ctx: &Ctx, account_id: &str, disabled: bool, error: Value) -> Value {
    if !disabled {
        return error;
    }
    match restore_account_enabled_confirmed(ctx, account_id).await {
        Ok(_) => error,
        Err(restore_error) => {
            let detail = release_error_text(&restore_error);
            let mut output = append_error_context(error, "恢复账号启用失败", &restore_error);
            if output.is_object() {
                json::set(&mut output, "accountId", json!(account_id));
                json::set(&mut output, "restorePending", json!(true));
                json::set(&mut output, "restoreError", json!(detail));
            }
            output
        }
    }
}

fn rfc3339(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap_or(chrono::DateTime::UNIX_EPOCH)
        .to_rfc3339()
}

/// 账号转为 Team 成员后的资料：名称为邮箱、成员分组、并发权重、起止 30 天、默认供应商；备注与模型权限不变
async fn apply_member_profile(
    ctx: &Ctx,
    account: &Value,
    group: &GroupRef,
    schedule: &Value,
) -> Result<(), Value> {
    let start = json::now_ms();
    let end = start.saturating_add(IMPORT_DAYS.saturating_mul(24 * 60 * 60 * 1000));
    let supplier = {
        let current = json::text(account, "supplier");
        if current.is_empty() {
            TEAM_SUPPLIER.to_owned()
        } else {
            current
        }
    };
    let mut body = json!({
        "accountId": json::text(account, "id"),
        "name": json::lower_at(account, "email"),
        "enabled": true,
        "concurrencyLimit": json::int(schedule, "concurrencyLimit").unwrap_or(5),
        "weight": json::int(schedule, "weight").unwrap_or(1),
        "groupIds": [group.id],
        "supplier": supplier,
        "manualStartsAt": rfc3339(start),
        "manualExpiresAt": rfc3339(end),
    });
    let notes = json::at(account, "notes");
    if notes.is_string() {
        json::set(&mut body, "notes", notes.clone());
    }
    let model_access = json::at(account, "modelAccess");
    if model_access.is_object() {
        json::set(&mut body, "modelAccess", model_access.clone());
    }
    admin(
        ctx,
        "POST",
        "/api/admin/accounts/update",
        Some(&body),
        ADMIN_TIMEOUT,
    )
    .await
    .map(|_| ())
}

async fn set_groups(
    ctx: &Ctx,
    account_id: &str,
    group_ids: &[&str],
    enabled: Option<bool>,
) -> Result<(), Value> {
    let mut body = json!({ "accountIds": [account_id], "groupIds": group_ids });
    if let Some(enabled) = enabled {
        json::set(&mut body, "enabled", json!(enabled));
    }
    admin(
        ctx,
        "POST",
        "/api/admin/accounts/batch-update",
        Some(&body),
        ADMIN_TIMEOUT,
    )
    .await
    .map(|_| ())
}

async fn set_account_enabled(ctx: &Ctx, account_id: &str, enabled: bool) -> Result<(), Value> {
    admin(
        ctx,
        "POST",
        "/api/admin/accounts/batch-update",
        Some(&json!({ "accountIds": [account_id], "enabled": enabled })),
        ADMIN_TIMEOUT,
    )
    .await
    .map(|_| ())
}

async fn disable_account(ctx: &Ctx, account_id: &str) -> Result<(), Value> {
    set_account_enabled(ctx, account_id, false).await
}

pub(crate) fn team_plan(plan: &str) -> bool {
    let plan = plan.trim().to_ascii_lowercase();
    plan == "team" || plan.contains("business") || plan.contains("enterprise") || plan == "edu"
}

fn member_configuration_matches(account: &Value, schedule: &Value) -> bool {
    json::at(account, "enabled").as_bool() == Some(true)
        && json::int(account, "concurrencyLimit")
            == Some(json::int(schedule, "concurrencyLimit").unwrap_or(5))
        && json::int(account, "weight") == Some(json::int(schedule, "weight").unwrap_or(1))
}

/// 补位结果以 RS 当前读回为准。成员名单和工作区校验由实际操作流程单独处理。
pub(crate) fn refill_verified(account: &Value, settings: &Value) -> bool {
    let [group] = json::arr(account, "groups") else {
        return false;
    };
    json::s(account, "planType")
        .trim()
        .eq_ignore_ascii_case("team")
        && json::s(group, "name")
            .trim()
            .eq_ignore_ascii_case(MEMBER_GROUP_NAME)
        && member_configuration_matches(account, json::at(settings, "member"))
}

fn member_profile_matches(
    account: &Value,
    email: &str,
    group: &GroupRef,
    schedule: &Value,
) -> bool {
    json::arr(account, "groups").len() == 1
        && in_group(account, &group.id)
        && json::text(account, "name").eq_ignore_ascii_case(email.trim())
        && member_configuration_matches(account, schedule)
}

/// 成员拿到 Team 凭据后写入网关：已有网关账号（通常是 Free 池账号）就把凭据换成该 Team 工作区、
/// 移入 Team 成员分组；没有就新建。写入后本地不再保存这枚 RT
pub(crate) async fn adopt_member(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    child_id: &str,
) -> Value {
    let Some((workspace, team, _)) = mother_workspace(st, mother_id) else {
        return json::fail(400, "workspace_id_required", "Team 缺少工作区 ID");
    };
    let Some(child) = st.child(child_id).cloned() else {
        return json::fail(404, "child_not_found", "成员记录不存在");
    };
    let email = json::lower_at(&child, "email");
    let refresh_token = managers::workspace_token_for(&child, &workspace)
        .map(|token| json::text(&token, "refreshToken"))
        .unwrap_or_default();
    let local_ready = !handed_refresh_token(st, &refresh_token);
    let groups = match resolve_groups(ctx, st, false).await {
        Ok(groups) => groups,
        Err(error) => return error,
    };
    let schedule = json::at(&settings_of(st), "member").clone();
    let found = match accounts_by_email(ctx, &email).await {
        Ok(found) => found,
        Err(error) => return error,
    };
    let action;
    let account_id;
    let mut replace_disabled = false;
    match found.as_slice() {
        [] => {
            if !local_ready {
                return json::fail(
                    409,
                    "team_token_missing",
                    "成员没有可交给网关的该 Team RT，请重新获取 Team 凭据",
                );
            }
            let record = rs::rs_record_for_child(st, child_id, Some(mother_id), "team");
            let created = rs::create_gateway_account(
                ctx,
                st,
                &record,
                &json!({
                    "groupIds": [groups.member.id],
                    "concurrencyLimit": json::int(&schedule, "concurrencyLimit").unwrap_or(5),
                    "weight": json::int(&schedule, "weight").unwrap_or(1),
                    "enabled": true,
                }),
                "team",
                &workspace,
            )
            .await;
            if !json::ok(&created) {
                return created;
            }
            action = "created";
            account_id = json::text(&created, "accountId");
        }
        [account] => {
            account_id = json::text(account, "id");
            let same_workspace = account_workspace(account) == workspace;
            if !same_workspace {
                if !local_ready {
                    return json::fail(
                        409,
                        "team_token_missing",
                        "成员没有可交给网关的该 Team RT，请重新获取 Team 凭据",
                    );
                }
                let outcome = replace_refresh_token(ctx, &account_id, &refresh_token, true).await;
                replace_disabled = outcome.disabled;
                if let Err(error) = outcome.result {
                    return restore_adopt_failure(ctx, &account_id, replace_disabled, error).await;
                }
                rs::remember_rs_handoff(
                    st,
                    &refresh_token,
                    &json!({ "email": email, "workspaceId": workspace }),
                );
                ctx.checkpoint(st).await;
            }
            let current = match detail(ctx, &account_id).await {
                Ok(Some(current)) => current,
                Ok(None) => {
                    let error = json::fail(409, "gateway_account_missing", "网关账号已不存在");
                    return restore_adopt_failure(ctx, &account_id, replace_disabled, error).await;
                }
                Err(error) => {
                    return restore_adopt_failure(ctx, &account_id, replace_disabled, error).await;
                }
            };
            if json::text(&current, "accountId") != workspace
                || !team_plan(json::s(&current, "planType"))
            {
                let error = json::fail(
                    502,
                    "gateway_workspace_unconfirmed",
                    "网关账号的工作区或套餐没有变成该 Team，请在账号管理里核对",
                );
                return restore_adopt_failure(ctx, &account_id, replace_disabled, error).await;
            }
            action = if same_workspace {
                if member_profile_matches(&current, &email, &groups.member, &schedule) {
                    "already"
                } else {
                    "updated"
                }
            } else {
                "converted"
            };
            if action != "already"
                && let Err(error) =
                    apply_member_profile(ctx, &current, &groups.member, &schedule).await
            {
                return restore_adopt_failure(ctx, &account_id, replace_disabled, error).await;
            }
        }
        _ => {
            return json::fail(
                409,
                "gateway_account_ambiguous",
                "网关里同一邮箱有多个账号，请先在账号管理里清理",
            );
        }
    }
    let current = match detail(ctx, &account_id).await {
        Ok(Some(current)) => current,
        Ok(None) => {
            let error = json::fail(409, "gateway_account_missing", "网关账号已不存在");
            return restore_adopt_failure(ctx, &account_id, replace_disabled, error).await;
        }
        Err(error) => {
            return restore_adopt_failure(ctx, &account_id, replace_disabled, error).await;
        }
    };
    st.update_child(child_id, |child| {
        json::set(child, "gateway", account_summary(&current, "member"));
        let tokens = json::object_at(child, "workspaceTokens");
        if let Some(entry) = tokens.get_mut(&workspace) {
            json::set(entry, "refreshToken", json!(""));
        }
    });
    let label = match action {
        "created" => "已新建网关账号",
        "converted" => "网关账号已换成 Team 凭据并移入成员分组",
        "updated" => "网关账号的成员资料已补齐",
        _ => "网关账号已是该 Team 成员",
    };
    if action != "already" {
        st.add_history(
            "Team 成员入网关",
            &format!("{email} {label}（{team}）"),
            "success",
            &json!({}),
        );
    }
    json!({ "ok": true, "status": 200, "action": action, "accountId": account_id, "message": label })
}

/// 删除指定的同邮箱网关账号并核对已删除
async fn delete_accounts(ctx: &Ctx, ids: &[String]) -> Result<(), Value> {
    if ids.is_empty() {
        return Ok(());
    }
    let reply = admin(
        ctx,
        "POST",
        "/api/admin/accounts/delete",
        Some(&json!({ "provider": "openai", "accountIds": ids })),
        ADMIN_TIMEOUT,
    )
    .await?;
    let returned = json::arr(&reply, "accountIds")
        .iter()
        .map(json::text_of)
        .collect::<HashSet<_>>();
    let wanted = ids.iter().cloned().collect::<HashSet<_>>();
    if returned != wanted {
        return Err(json::fail(
            502,
            "gateway_delete_unconfirmed",
            "网关删除回执与请求不一致，请在账号管理里核对",
        ));
    }
    for id in ids {
        if detail(ctx, id).await?.is_some() {
            return Err(json::fail(
                502,
                "gateway_delete_unconfirmed",
                "网关返回删除成功，但账号仍可读到，请在账号管理里核对",
            ));
        }
    }
    Ok(())
}

fn clear_pending_release(st: &mut State, child_id: &str) {
    st.update_child(child_id, |child| {
        json::del(child, "gatewayRelease");
    });
}

async fn release_failure(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    child_id: &str,
    banned: bool,
    gateway_account_id: Option<&str>,
    error: Value,
) -> Value {
    write_pending_release(st, child_id, mother_id, banned, gateway_account_id, &error);
    ctx.checkpoint(st).await;
    error
}

fn release_error_text(error: &Value) -> String {
    let message = json::text(error, "message");
    if message.is_empty() {
        let code = json::text(error, "code");
        if code.is_empty() {
            "未知错误".to_owned()
        } else {
            code
        }
    } else {
        rs::redact_message(&message)
    }
}

fn should_delete_banned_account(account: &Value, workspace: &str, gateway_banned: bool) -> bool {
    account_workspace(account) == workspace || gateway_banned
}

enum BannedSelectionOutcome {
    Selected { ids: Vec<String>, kept: usize },
    Unconfirmed(Value),
}

enum BannedDeleteOutcome {
    Done(Value),
    Unconfirmed(Value),
}

struct BannedDeleteOptions<'a> {
    source: &'a str,
    reason: &'a str,
    require_live_confirmation: bool,
    preferred_account: Option<&'a Value>,
}

fn live_ban_conflict(summary: &Value, runtime_banned: bool) -> bool {
    summary_healthy(summary) && !summary_banned(summary) && !runtime_banned
}

/// 封禁删除的安全选号：只选本 Team 工作区的同邮箱账号，以及网关自己判封禁的同邮箱账号
async fn banned_delete_selection(
    ctx: &Ctx,
    accounts: &[Value],
    workspace: &str,
    allow_unconfirmed: bool,
) -> BannedSelectionOutcome {
    let mut ids = Vec::new();
    let mut kept = 0_usize;
    for account in accounts {
        let account_id = json::text(account, "id");
        if account_id.is_empty() {
            continue;
        }
        let summary = checked_account_summary(ctx, account, "other").await;
        if allow_unconfirmed && account_workspace(account) == workspace && summary_healthy(&summary)
        {
            let runtime_banned = runtime(ctx, &account_id)
                .await
                .ok()
                .is_some_and(|current| json::s(&current, "credential_state") == "banned");
            if live_ban_conflict(&summary, runtime_banned) {
                return BannedSelectionOutcome::Unconfirmed(account.clone());
            }
        }
        if should_delete_banned_account(account, workspace, summary_banned(&summary)) {
            ids.push(account_id);
        } else {
            kept = kept.saturating_add(1);
        }
    }
    BannedSelectionOutcome::Selected { ids, kept }
}

async fn delete_banned_member_accounts(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    child_id: &str,
    options: BannedDeleteOptions<'_>,
) -> BannedDeleteOutcome {
    let Some((workspace, team, _)) = mother_workspace(st, mother_id) else {
        let error = json::fail(400, "workspace_id_required", "Team 缺少工作区 ID");
        return BannedDeleteOutcome::Done(
            release_failure(ctx, st, mother_id, child_id, true, None, error).await,
        );
    };
    let Some(child) = st.child(child_id).cloned() else {
        return BannedDeleteOutcome::Done(json::fail(404, "child_not_found", "成员记录不存在"));
    };
    let email = json::lower_at(&child, "email");
    let mut found = match accounts_by_email(ctx, &email).await {
        Ok(found) => found,
        Err(error) => {
            return BannedDeleteOutcome::Done(
                release_failure(ctx, st, mother_id, child_id, true, None, error).await,
            );
        }
    };
    if let Some(preferred) = options.preferred_account {
        let preferred_id = json::text(preferred, "id");
        if !preferred_id.is_empty() {
            if let Some(slot) = found
                .iter_mut()
                .find(|account| json::text(account, "id") == preferred_id)
            {
                *slot = preferred.clone();
            } else {
                found.push(preferred.clone());
            }
        }
    }
    let (ids, kept) =
        match banned_delete_selection(ctx, &found, &workspace, options.require_live_confirmation)
            .await
        {
            BannedSelectionOutcome::Selected { ids, kept } => (ids, kept),
            BannedSelectionOutcome::Unconfirmed(account) => {
                return BannedDeleteOutcome::Unconfirmed(account);
            }
        };
    let target_account_id = found
        .iter()
        .find(|account| account_workspace(account) == workspace)
        .map(|account| json::text(account, "id"))
        .filter(|id| !id.is_empty())
        .or_else(|| ids.first().cloned());
    if !sync::child_is_banned(&child) {
        let evidence = json!({
            "source": options.source,
            "code": "account_banned",
            "message": options.reason,
        });
        let _ = sync::mark_child_banned(st, child_id, mother_id, &evidence);
    }
    if let Err(error) = delete_accounts(ctx, &ids).await {
        return BannedDeleteOutcome::Done(
            release_failure(
                ctx,
                st,
                mother_id,
                child_id,
                true,
                target_account_id.as_deref(),
                error,
            )
            .await,
        );
    }
    clear_pending_release(st, child_id);
    let now = json::now_iso();
    set_child_gateway(
        st,
        child_id,
        json!({
            "role": "deleted",
            "deletedAt": now,
            "checkedAt": now,
            "errorReason": "account_banned",
        }),
    );
    if ids.is_empty() {
        if kept > 0 {
            st.add_history(
                "保留同邮箱健康账号",
                &format!(
                    "{email} 已封禁并移出 {team}；网关没有本 Team 账号可删，保留了 {kept} 个非本 Team 或健康账号"
                ),
                "success",
                &json!({}),
            );
        }
    } else {
        let kept_note = if kept > 0 {
            format!("，保留 {kept} 个非本 Team 或健康账号")
        } else {
            String::new()
        };
        st.add_history(
            "删除网关账号",
            &format!(
                "{email} 已封禁，移出 {team} 后从网关删除 {} 个账号{kept_note}",
                ids.len()
            ),
            "success",
            &json!({}),
        );
    }
    BannedDeleteOutcome::Done(json!({
        "ok": true,
        "status": 200,
        "action": if ids.is_empty() { "absent" } else { "deleted" },
        "deleted": ids.len(),
        "kept": kept,
    }))
}

async fn returned_account_state(
    ctx: &Ctx,
    account_id: &str,
    pool_id: &str,
) -> Result<Value, Value> {
    let Some(current) = detail(ctx, account_id).await? else {
        return Err(json::fail(
            502,
            "gateway_release_unconfirmed",
            "网关账号回到 ChatGPT Image 后已不存在",
        ));
    };
    if json::lower_at(&current, "planType") != "free"
        || json::arr(&current, "groups").len() != 1
        || !in_group(&current, pool_id)
        || json::at(&current, "enabled").as_bool() != Some(true)
    {
        return Err(json::fail(
            502,
            "gateway_release_unconfirmed",
            "网关账号回到 ChatGPT Image 后的读回状态不符合预期",
        ));
    }
    Ok(current)
}

async fn settle_release_failure(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    child_id: &str,
    account_id: &str,
    already_disabled: bool,
    error: Value,
) -> Value {
    let error = if already_disabled {
        error
    } else {
        match disable_account(ctx, account_id).await {
            Ok(()) => error,
            Err(disable_error) => append_error_context(error, "停用账号失败", &disable_error),
        }
    };
    release_failure(ctx, st, mother_id, child_id, false, Some(account_id), error).await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingTargetKind {
    CurrentTeam,
    OtherTeam,
    PersonalFree,
}

fn workspace_belongs_to_other_team(
    st: &State,
    account_workspace: &str,
    current_workspace: &str,
) -> bool {
    let target = model::workspace_id_key(account_workspace);
    let current = model::workspace_id_key(current_workspace);
    !target.is_empty()
        && !current.is_empty()
        && target != current
        && st.mothers.iter().any(|mother| {
            let workspace = json::text(mother, "accountId");
            let key = model::workspace_id_key(&workspace);
            !key.is_empty() && key == target
        })
}

fn pending_target_kind(st: &State, account: &Value, current_workspace: &str) -> PendingTargetKind {
    let workspace = account_workspace(account);
    if model::workspace_id_key(&workspace) == model::workspace_id_key(current_workspace) {
        PendingTargetKind::CurrentTeam
    } else if workspace_belongs_to_other_team(st, &workspace, current_workspace) {
        PendingTargetKind::OtherTeam
    } else if json::lower_at(account, "planType") == "free" {
        PendingTargetKind::PersonalFree
    } else {
        PendingTargetKind::OtherTeam
    }
}

async fn complete_pool_return(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    child_id: &str,
    account_id: &str,
) -> Value {
    let email = st
        .child(child_id)
        .map(|child| json::lower_at(child, "email"))
        .unwrap_or_default();
    let image = match image_group(ctx).await {
        Ok(image) => image,
        Err(error) => {
            return release_failure(ctx, st, mother_id, child_id, false, Some(account_id), error)
                .await;
        }
    };
    if let Err(error) = set_groups(ctx, account_id, &[image.id.as_str()], Some(true)).await {
        return settle_release_failure(ctx, st, mother_id, child_id, account_id, false, error)
            .await;
    }
    let current = match returned_account_state(ctx, account_id, &image.id).await {
        Ok(current) => current,
        Err(error) => {
            return settle_release_failure(ctx, st, mother_id, child_id, account_id, false, error)
                .await;
        }
    };
    set_child_gateway(st, child_id, account_summary(&current, "image"));
    clear_pending_release(st, child_id);
    st.add_history(
        "回到 ChatGPT Image",
        &format!("{email} 的网关账号已在个人空间，已补入 ChatGPT Image 分组"),
        "success",
        &json!({}),
    );
    json!({
        "ok": true,
        "status": 200,
        "action": "returned",
        "via": "retry",
    })
}

async fn disable_released_account(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    child_id: &str,
    account_id: &str,
    reason: &str,
) -> Value {
    if let Err(error) = disable_account(ctx, account_id).await {
        return release_failure(ctx, st, mother_id, child_id, false, Some(account_id), error).await;
    }
    if let Ok(Some(current)) = detail(ctx, account_id).await {
        set_child_gateway(st, child_id, account_summary(&current, "released"));
    }
    clear_pending_release(st, child_id);
    let email = st
        .child(child_id)
        .map(|child| json::lower_at(child, "email"))
        .unwrap_or_default();
    let team = st
        .mother(mother_id)
        .map(|mother| json::text(mother, "team"))
        .unwrap_or_default();
    let reason = {
        let trimmed = reason.trim();
        if trimmed.is_empty() {
            "网关账号未能回到 ChatGPT Image".to_owned()
        } else {
            rs::redact_message(trimmed)
        }
    };
    let message = format!("{reason}；已停用网关账号，等待重新授权");
    st.add_history(
        "停用网关账号",
        &format!("{email} 移出 {team} 后{message}"),
        "partial",
        &json!({}),
    );
    json!({
        "ok": true,
        "status": 200,
        "action": "disabled",
        "message": message,
    })
}

/// 成员已从 Team 移出后处理它的网关账号：封禁的删除；
/// 未封禁的刷新凭据，变回 Free 后回到 ChatGPT Image 分组，否则停用等待重新授权
pub(crate) async fn release_member(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    child_id: &str,
    banned: bool,
) -> Value {
    let Some(child) = st.child(child_id).cloned() else {
        return json::fail(404, "child_not_found", "成员记录不存在");
    };
    let Some((workspace, _, _)) = mother_workspace(st, mother_id) else {
        let error = json::fail(400, "workspace_id_required", "Team 缺少工作区 ID");
        return release_failure(ctx, st, mother_id, child_id, banned, None, error).await;
    };
    let pending_account_id = json::text(json::at(&child, "gatewayRelease"), "accountId");
    let preferred_account = if pending_account_id.is_empty() {
        None
    } else {
        match detail(ctx, &pending_account_id).await {
            Err(error) => {
                return release_failure(
                    ctx,
                    st,
                    mother_id,
                    child_id,
                    banned,
                    Some(&pending_account_id),
                    error,
                )
                .await;
            }
            Ok(None) => {
                clear_pending_release(st, child_id);
                return json!({ "ok": true, "status": 200, "action": "absent" });
            }
            Ok(Some(account))
                if json::s(&child, "retryReason") == "server_is_overloaded"
                    && (json::s(&account, "id") != pending_account_id
                        || json::lower_at(&account, "email")
                            != json::lower_at(&child, "email")) =>
            {
                let error = json::fail(
                    409,
                    "image_return_identity_changed",
                    "回收账号身份变化，未修改分组",
                );
                return release_failure(
                    ctx,
                    st,
                    mother_id,
                    child_id,
                    false,
                    Some(&pending_account_id),
                    error,
                )
                .await;
            }
            Ok(Some(account)) => match pending_target_kind(st, &account, &workspace) {
                PendingTargetKind::CurrentTeam => Some(account),
                PendingTargetKind::OtherTeam => {
                    let email = json::lower_at(&child, "email");
                    clear_pending_release(st, child_id);
                    st.add_history(
                        "跳过待释放",
                        &format!("{email} 的网关账号已不属于本 Team，未改动"),
                        "success",
                        &json!({}),
                    );
                    return json!({
                        "ok": true,
                        "status": 200,
                        "action": "absent",
                        "message": "网关账号已不属于本 Team，未改动",
                    });
                }
                PendingTargetKind::PersonalFree => {
                    let mut result =
                        complete_pool_return(ctx, st, mother_id, child_id, &pending_account_id)
                            .await;
                    if banned && result.is_object() {
                        json::set(&mut result, "banUnconfirmed", json!(true));
                    }
                    return result;
                }
            },
        }
    };
    if banned {
        match delete_banned_member_accounts(
            ctx,
            st,
            mother_id,
            child_id,
            BannedDeleteOptions {
                source: "gateway",
                reason: BAN_MESSAGE,
                require_live_confirmation: true,
                preferred_account: preferred_account.as_ref(),
            },
        )
        .await
        {
            BannedDeleteOutcome::Done(value) => return value,
            BannedDeleteOutcome::Unconfirmed(account) => {
                let live_account = preferred_account.as_ref().map_or(&account, |value| value);
                let mut result =
                    release_member_normal(ctx, st, mother_id, child_id, Some(live_account)).await;
                if result.is_object() {
                    json::set(&mut result, "banUnconfirmed", json!(true));
                }
                return result;
            }
        }
    }
    release_member_normal(ctx, st, mother_id, child_id, preferred_account.as_ref()).await
}

async fn release_member_normal(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    child_id: &str,
    preferred_account: Option<&Value>,
) -> Value {
    let Some(child) = st.child(child_id).cloned() else {
        return json::fail(404, "child_not_found", "成员记录不存在");
    };
    let Some((workspace, team, _)) = mother_workspace(st, mother_id) else {
        let error = json::fail(400, "workspace_id_required", "Team 缺少工作区 ID");
        return release_failure(ctx, st, mother_id, child_id, false, None, error).await;
    };
    let email = json::lower_at(&child, "email");
    let account = if let Some(account) = preferred_account {
        account.clone()
    } else {
        let found = match accounts_by_email(ctx, &email).await {
            Ok(found) => found,
            Err(error) => {
                return release_failure(ctx, st, mother_id, child_id, false, None, error).await;
            }
        };
        let Some(account) = team_account(&found, &workspace).cloned() else {
            clear_pending_release(st, child_id);
            return json!({ "ok": true, "status": 200, "action": "absent" });
        };
        account
    };
    let account_id = json::text(&account, "id");
    if account_id.is_empty() {
        let error = json::fail(502, "gateway_account_invalid", "网关账号标识为空");
        return release_failure(ctx, st, mother_id, child_id, false, None, error).await;
    }
    let image = match image_group(ctx).await {
        Ok(image) => image,
        Err(error) => {
            return release_failure(
                ctx,
                st,
                mother_id,
                child_id,
                false,
                Some(&account_id),
                error,
            )
            .await;
        }
    };
    let refreshed = admin(
        ctx,
        "POST",
        "/api/admin/accounts/refresh",
        Some(&json!({ "accountId": account_id })),
        REPLACE_TIMEOUT,
    )
    .await;
    let refresh_reason = match refreshed {
        Ok(_) => match detail(ctx, &account_id).await {
            Ok(Some(current)) if json::lower_at(&current, "planType") == "free" => {
                if let Err(error) =
                    set_groups(ctx, &account_id, &[image.id.as_str()], Some(true)).await
                {
                    return settle_release_failure(
                        ctx,
                        st,
                        mother_id,
                        child_id,
                        &account_id,
                        false,
                        error,
                    )
                    .await;
                }
                let current = match returned_account_state(ctx, &account_id, &image.id).await {
                    Ok(current) => current,
                    Err(error) => {
                        return settle_release_failure(
                            ctx,
                            st,
                            mother_id,
                            child_id,
                            &account_id,
                            false,
                            error,
                        )
                        .await;
                    }
                };
                set_child_gateway(st, child_id, account_summary(&current, "image"));
                clear_pending_release(st, child_id);
                st.add_history(
                    "回到 ChatGPT Image",
                    &format!("{email} 移出 {team} 后网关账号已刷新回 ChatGPT Image 分组"),
                    "success",
                    &json!({}),
                );
                return json!({
                    "ok": true,
                    "status": 200,
                    "action": "returned",
                    "via": "refresh",
                });
            }
            Ok(Some(current)) => {
                let plan = json::lower_at(&current, "planType");
                let label = if plan.is_empty() {
                    "未知"
                } else {
                    plan.as_str()
                };
                format!("刷新后套餐为 {}，仍未变回 Free", label)
            }
            Ok(None) => {
                clear_pending_release(st, child_id);
                return json!({ "ok": true, "status": 200, "action": "absent" });
            }
            Err(error) => format!("刷新后读取账号失败：{}", release_error_text(&error)),
        },
        Err(error) => format!("刷新网关凭据失败：{}", release_error_text(&error)),
    };
    if json::s(&child, "retryReason") == "server_is_overloaded" {
        let failure = json::fail(
            409,
            "image_return_pending",
            &format!("{refresh_reason}，等待回到 ChatGPT Image"),
        );
        return release_failure(
            ctx,
            st,
            mother_id,
            child_id,
            false,
            Some(&account_id),
            failure,
        )
        .await;
    }
    let mut password = json::text(&child, "password");
    let mut totp = json::text(&child, "totp");
    if totp.is_empty() {
        totp = json::text(&child, "secret");
    }
    if (password.is_empty() || totp.is_empty())
        && let Some((note_password, note_totp)) =
            login_from_notes(&email, json::s(&account, "notes"))
    {
        if password.is_empty() {
            password = note_password;
        }
        if totp.is_empty() {
            totp = note_totp;
        }
    }
    if email.is_empty() || password.is_empty() || totp.is_empty() {
        let reason = format!("{refresh_reason}；缺少邮箱密码或 2FA 登录资料");
        return disable_released_account(ctx, st, mother_id, child_id, &account_id, &reason).await;
    }
    let login = auth::protocol_login(
        ctx,
        &json!({
            "email": email,
            "password": password,
            "totp": totp,
        }),
        &Value::Null,
    )
    .await;
    let explicit_ban = upstream::explicit_account_ban_message(&[&login]);
    if !explicit_ban.is_empty() || json::flag(&login, "banned") {
        let reason = if explicit_ban.is_empty() {
            let message = json::text(&login, "message");
            if message.is_empty() {
                "OpenAI 账号已被停用或封禁".to_owned()
            } else {
                message
            }
        } else {
            explicit_ban
        };
        let redacted_reason = rs::redact_message(&reason);
        match delete_banned_member_accounts(
            ctx,
            st,
            mother_id,
            child_id,
            BannedDeleteOptions {
                source: "team_release",
                reason: &redacted_reason,
                require_live_confirmation: false,
                preferred_account: Some(&account),
            },
        )
        .await
        {
            BannedDeleteOutcome::Done(mut result) => {
                if json::ok(&result) {
                    json::set(&mut result, "bannedBy", json!("login"));
                }
                return result;
            }
            BannedDeleteOutcome::Unconfirmed(_) => {
                return json::fail(
                    409,
                    "gateway_ban_unconfirmed",
                    "网关封禁状态未确认，未删除账号",
                );
            }
        }
    }
    let plan = {
        let top = json::lower_at(&login, "planType");
        if top.is_empty() {
            json::lower_at(json::at(&login, "claims"), "planType")
        } else {
            top
        }
    };
    if json::ok(&login) && plan == "free" {
        let refresh_token = json::text(&login, "refreshToken");
        if refresh_token.is_empty() {
            let reason = format!("{refresh_reason}；个人空间登录未返回刷新令牌");
            return disable_released_account(ctx, st, mother_id, child_id, &account_id, &reason)
                .await;
        }
        let personal_workspace = {
            let workspace = json::text(&login, "workspaceId");
            if workspace.is_empty() {
                json::text(&login, "accountId")
            } else {
                workspace
            }
        };
        rs::remember_rs_handoff(
            st,
            &refresh_token,
            &json!({ "email": email, "workspaceId": personal_workspace }),
        );
        ctx.checkpoint(st).await;
        let outcome = replace_refresh_token(ctx, &account_id, &refresh_token, true).await;
        if let Err(error) = outcome.result {
            return settle_release_failure(ctx, st, mother_id, child_id, &account_id, false, error)
                .await;
        }
        if let Err(error) = set_groups(ctx, &account_id, &[image.id.as_str()], Some(true)).await {
            return settle_release_failure(ctx, st, mother_id, child_id, &account_id, false, error)
                .await;
        }
        let current = match returned_account_state(ctx, &account_id, &image.id).await {
            Ok(current) => current,
            Err(error) => {
                return settle_release_failure(
                    ctx,
                    st,
                    mother_id,
                    child_id,
                    &account_id,
                    false,
                    error,
                )
                .await;
            }
        };
        set_child_gateway(st, child_id, account_summary(&current, "image"));
        clear_pending_release(st, child_id);
        st.add_history(
            "回到 ChatGPT Image",
            &format!("{email} 移出 {team} 后登录个人空间并回到 ChatGPT Image 分组"),
            "success",
            &json!({}),
        );
        return json!({
            "ok": true,
            "status": 200,
            "action": "returned",
            "via": "login",
        });
    }
    let login_reason = if !json::ok(&login) {
        format!("个人空间登录失败：{}", release_error_text(&login))
    } else if plan.is_empty() {
        "个人空间套餐未知，不是 Free".to_owned()
    } else {
        format!("个人空间套餐为 {plan}，不是 Free")
    };
    let reason = format!("{refresh_reason}；{login_reason}");
    disable_released_account(ctx, st, mother_id, child_id, &account_id, &reason).await
}

fn pending_release_batch(st: &State, mother_id: &str) -> (Vec<String>, usize) {
    let mut entries = st
        .children
        .iter()
        .filter(|child| json::text(json::at(child, "gatewayRelease"), "motherId") == mother_id)
        .map(|child| {
            (
                json::text(child, "id"),
                json::text(json::at(child, "gatewayRelease"), "updatedAt"),
            )
        })
        .filter(|(id, _)| !id.is_empty())
        .collect::<Vec<_>>();
    entries.sort_by_key(|(_, updated_at)| json::parse_ms(updated_at).unwrap_or(i64::MIN));
    let remaining = entries.len().saturating_sub(PENDING_RELEASE_BATCH);
    let ids = entries
        .into_iter()
        .take(PENDING_RELEASE_BATCH)
        .map(|(id, _)| id)
        .collect();
    (ids, remaining)
}

fn pending_release_rejoined(child: &Value, team: &str) -> bool {
    model::is_child_member_of_team(child, team)
}

/// 重试上一轮远端已移出、但网关账号没处理成功的子号
pub(crate) async fn retry_pending_releases(ctx: &Ctx, st: &mut State, mother_id: &str) -> Value {
    let Some(mother) = st.mother(mother_id).cloned() else {
        let mut result = json::fail(404, "mother_not_found", "母号不存在");
        json::set(&mut result, "attempted", json!(0));
        json::set(&mut result, "released", json!(0));
        json::set(&mut result, "failed", json!([]));
        json::set(&mut result, "remaining", json!(0));
        return result;
    };
    let team = json::text(&mother, "team");
    let (pending_ids, remaining) = pending_release_batch(st, mother_id);
    let mut attempted = 0_usize;
    let mut released = 0_usize;
    let mut failed = Vec::new();
    for child_id in pending_ids {
        let Some(child) = st.child(&child_id).cloned() else {
            continue;
        };
        if pending_release_rejoined(&child, &team) {
            st.update_child(&child_id, |current| {
                json::del(current, "gatewayRelease");
            });
            continue;
        }
        let release = json::at(&child, "gatewayRelease");
        let banned = json::at(release, "banned").as_bool() == Some(true);
        let previous_attempts = json::int(release, "attempts").unwrap_or(0);
        let email = json::lower_at(&child, "email");
        attempted = attempted.saturating_add(1);
        let result = release_member(ctx, st, mother_id, &child_id, banned).await;
        if json::ok(&result) {
            st.update_child(&child_id, |current| {
                json::del(current, "gatewayRelease");
            });
            released = released.saturating_add(1);
            continue;
        }
        let current_attempts = st
            .child(&child_id)
            .and_then(|current| json::int(json::at(current, "gatewayRelease"), "attempts"))
            .unwrap_or(previous_attempts);
        if current_attempts <= previous_attempts {
            mark_pending_release(st, &child_id, mother_id, banned, &result);
        } else {
            st.update_child(&child_id, |current| {
                let release = json::object_at(current, "gatewayRelease");
                release.insert(
                    "lastError".to_owned(),
                    json!({
                        "code": json::text(&result, "code"),
                        "message": rs::redact_message(&json::text(&result, "message")),
                    }),
                );
                release.insert("updatedAt".to_owned(), json!(json::now_iso()));
            });
        }
        failed.push(json!({
            "id": child_id,
            "email": email,
            "code": json::text(&result, "code"),
            "message": json::text(&result, "message"),
        }));
    }
    let ok = failed.is_empty();
    json!({
        "ok": ok,
        "status": if ok { 200 } else { 207 },
        "attempted": attempted,
        "released": released,
        "failed": failed,
        "remaining": remaining,
    })
}

/// 母号放进母号分组：网关里已有该 Team 工作区的同邮箱账号就只核对分组；
/// 没有就用本地恢复到的母号凭据新建；网关凭据失效而本地刚登录拿到新 RT 时换上新 RT
pub(crate) async fn ensure_mother_account(ctx: &Ctx, st: &mut State, mother_id: &str) -> Value {
    let Some(mother) = st.mother(mother_id).cloned() else {
        return json::fail(404, "mother_not_found", "母号不存在");
    };
    let workspace = json::text(&mother, "accountId");
    let email = json::lower_at(&mother, "email");
    if workspace.is_empty() || email.is_empty() {
        return json::fail(400, "workspace_id_required", "母号缺少邮箱或工作区 ID");
    }
    if managers::needs_ban_review(&mother) {
        return managers::review_required();
    }
    if managers::mother_is_banned(&mother) {
        return json::fail(409, "mother_banned", "母号已封禁，不放入母号分组");
    }
    let groups = match resolve_groups(ctx, st, true).await {
        Ok(groups) => groups,
        Err(error) => return error,
    };
    let Some(mother_group) = groups.mother.clone() else {
        return json::fail(409, "gateway_mother_group_missing", "母号分组不存在");
    };
    let schedule = json::at(&settings_of(st), "mother").clone();
    let found = match accounts_by_email(ctx, &email).await {
        Ok(found) => found,
        Err(error) => return error,
    };
    let local_token = json::text(&mother, "accessToken");
    let local_refresh = json::text(&mother, "refreshToken");
    let local_ready = managers::team_token_details(&local_token, &workspace).is_some()
        && !handed_refresh_token(st, &local_refresh);
    let account_id = match found.as_slice() {
        [] => {
            if !local_ready {
                return json::fail(
                    409,
                    "mother_credentials_unavailable",
                    "母号没有可交给网关的有效凭据，先恢复管理凭据",
                );
            }
            let record = json!({
                "email": email,
                "name": email,
                "password": json::text(&mother, "password"),
                "totp": json::text(&mother, "totp"),
                "accessToken": local_token,
                "refreshToken": local_refresh,
                "idToken": json::text(&mother, "idToken"),
                "clientId": json::text(&mother, "clientId"),
                "chatgptUserId": json::text(&mother, "chatgptUserId"),
                "accountId": workspace,
                "planType": "team",
                "plan": "team",
                "tokenScope": "team",
                "expiresAt": json::at(&mother, "expiresAt").clone(),
            });
            let created = rs::create_gateway_account(
                ctx,
                st,
                &record,
                &json!({
                    "groupIds": [mother_group.id],
                    "concurrencyLimit": json::int(&schedule, "concurrencyLimit").unwrap_or(5),
                    "weight": json::int(&schedule, "weight").unwrap_or(1),
                    "enabled": true,
                }),
                "team",
                &workspace,
            )
            .await;
            if !json::ok(&created) {
                return created;
            }
            st.update_mother(mother_id, |mother| {
                json::set(mother, "refreshToken", json!(""));
            });
            st.add_history(
                "母号入网关",
                &format!("{email} 已写入网关 {} 分组", mother_group.name),
                "success",
                &json!({}),
            );
            json::text(&created, "accountId")
        }
        [account] => {
            if json::text(account, "accountId") != workspace {
                return json::fail(
                    409,
                    "gateway_account_conflict",
                    "网关里同邮箱账号属于其他工作区，未改动",
                );
            }
            let account_id = json::text(account, "id");
            let mut summary = account_summary(account, "mother");
            if json::at(account, "enabled").as_bool() == Some(false)
                && !summary_banned(&summary)
                && json::s(&summary, "status") != "error"
            {
                match restore_account_enabled_confirmed(ctx, &account_id).await {
                    Ok(current) => summary = account_summary(&current, "mother"),
                    Err(error) => {
                        return restore_pending_failure(
                            error,
                            &account_id,
                            "母号网关账号停用，自动恢复启用失败",
                        );
                    }
                }
            }
            if !summary_usable(&summary) && !summary_banned(&summary) && local_ready {
                let outcome = replace_refresh_token(ctx, &account_id, &local_refresh, false).await;
                let replace_disabled = outcome.disabled;
                if let Err(error) = outcome.result {
                    return restore_adopt_failure(ctx, &account_id, replace_disabled, error).await;
                }
                if replace_disabled
                    && let Err(error) = restore_account_enabled_confirmed(ctx, &account_id).await
                {
                    return restore_pending_after_replace(&account_id, &error);
                }
                rs::remember_rs_handoff(
                    st,
                    &local_refresh,
                    &json!({ "email": email, "workspaceId": workspace }),
                );
                st.update_mother(mother_id, |mother| {
                    json::set(mother, "refreshToken", json!(""));
                });
                ctx.checkpoint(st).await;
            }
            let groups_now = json::arr(account, "groups");
            if groups_now.len() != 1 || !in_group(account, &mother_group.id) {
                if let Err(error) =
                    set_groups(ctx, &account_id, &[mother_group.id.as_str()], None).await
                {
                    return error;
                }
                st.add_history(
                    "母号入网关",
                    &format!("{email} 的网关账号已移入 {} 分组", mother_group.name),
                    "success",
                    &json!({}),
                );
            }
            account_id
        }
        _ => {
            return json::fail(
                409,
                "gateway_account_ambiguous",
                "网关里同一邮箱有多个账号，请先在账号管理里清理",
            );
        }
    };
    match detail(ctx, &account_id).await {
        Ok(Some(current)) => {
            let summary = account_summary(&current, "mother");
            st.update_mother(mother_id, |mother| {
                json::set(mother, "gateway", summary);
            });
            json!({ "ok": true, "status": 200, "accountId": account_id })
        }
        Ok(None) => json::fail(409, "gateway_account_missing", "网关账号已不存在"),
        Err(error) => error,
    }
}

/// 母号与管理员是否还能管理 Team：母号可用、可用管理员（非封禁且持有效 Team 令牌）的邮箱
pub(crate) fn management_state(st: &State, mother_id: &str) -> (bool, Vec<String>) {
    let Some(mother) = st.mother(mother_id) else {
        return (false, Vec::new());
    };
    let workspace = json::text(mother, "accountId");
    let mother_ok = !managers::identity_blocked(st, mother, mother)
        && managers::team_token_details(&json::text(mother, "accessToken"), &workspace).is_some()
        && management_summary_allowed(json::at(mother, "gateway"));
    let team = json::text(mother, "team");
    let admins = st
        .children
        .iter()
        .filter(|child| {
            !managers::identity_blocked(st, mother, child)
                && management_summary_allowed(json::at(child, "gateway"))
                && model::is_child_member_of_team(child, &team)
                && (managers::child_is_workspace_owner(child, mother)
                    || managers::child_matches_known_team_owner(child, mother))
                && managers::workspace_token_for(child, &workspace).is_some_and(|token| {
                    managers::team_token_details(&json::text(&token, "accessToken"), &workspace)
                        .is_some()
                })
        })
        .map(|child| json::lower_at(child, "email"))
        .collect::<Vec<_>>();
    (mother_ok, admins)
}

/// 封禁成员是否是该 Team 的管理员（被设为所有者的子号）
pub(crate) fn is_team_admin(st: &State, mother_id: &str, child_id: &str) -> bool {
    match (st.mother(mother_id), st.child(child_id)) {
        (Some(mother), Some(child)) => {
            managers::child_is_workspace_owner(child, mother)
                || managers::child_matches_known_team_owner(child, mother)
        }
        _ => false,
    }
}

/// 账号是否已被上游明确判定封禁：本地记录或网关摘要任一处确认
pub(crate) fn child_banned(child: &Value) -> bool {
    sync::child_is_banned(child) || summary_banned(json::at(child, "gateway"))
}

/// 本轮是否允许按封禁移出并删除：只有网关与本地证据一致确认封禁才返回 banned
pub(crate) fn ban_verdict(child: &Value) -> &'static str {
    let summary = json::at(child, "gateway");
    let known = summary_known(summary);
    let gateway_banned = known && summary_banned(summary);
    let local_banned = sync::child_is_banned(child);
    if gateway_banned {
        return "banned";
    }
    if !local_banned {
        if !known && summary_banned(summary) {
            return "unknown";
        }
        return "clear";
    }
    if !known {
        return "unknown";
    }
    if summary_healthy(summary) {
        "conflict"
    } else {
        "banned"
    }
}

/// 记录成员已从 Team 移出、但网关账号尚未处理，等待下一轮重试
pub(crate) fn mark_pending_release(
    st: &mut State,
    child_id: &str,
    mother_id: &str,
    banned: bool,
    error: &Value,
) {
    write_pending_release(st, child_id, mother_id, banned, None, error);
}

fn write_pending_release(
    st: &mut State,
    child_id: &str,
    mother_id: &str,
    banned: bool,
    gateway_account_id: Option<&str>,
    error: &Value,
) {
    let team = st
        .mother(mother_id)
        .map(|mother| json::text(mother, "team"))
        .unwrap_or_default();
    let workspace_id = st
        .mother(mother_id)
        .map(|mother| json::text(mother, "accountId"))
        .unwrap_or_default();
    let now = json::now_iso();
    let code = json::text(error, "code");
    let message = rs::redact_message(&json::text(error, "message"));
    let explicit_account = gateway_account_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let error_account = json::text(error, "accountId");
    st.update_child(child_id, |child| {
        let existing = json::at(child, "gatewayRelease");
        let since_text = json::text(existing, "since");
        let since = if since_text.is_empty() {
            now.clone()
        } else {
            since_text
        };
        let attempts = json::int(existing, "attempts")
            .unwrap_or(0)
            .saturating_add(1);
        let account_id = explicit_account
            .clone()
            .filter(|value| !value.is_empty())
            .or_else(|| (!error_account.is_empty()).then(|| error_account.clone()))
            .or_else(|| {
                let current = json::text(json::at(child, "gateway"), "accountId");
                (!current.is_empty()).then_some(current)
            })
            .or_else(|| {
                let previous = json::text(existing, "accountId");
                (!previous.is_empty()).then_some(previous)
            })
            .unwrap_or_default();
        json::set(
            child,
            "gatewayRelease",
            json!({
                "motherId": mother_id,
                "team": team,
                "workspaceId": workspace_id,
                "accountId": if account_id.is_empty() { Value::Null } else { json!(account_id) },
                "banned": banned,
                "since": since,
                "attempts": attempts,
                "lastError": { "code": code, "message": message },
                "updatedAt": now,
            }),
        );
    });
}

/// 汇总：Free 池可补位账号数，旧 Free 池里还没有网关账号的记录数
pub(crate) fn pool_counts(st: &State) -> Value {
    let ready = st.children.iter().filter(|child| pool_ready(child)).count();
    let pool = st
        .children
        .iter()
        .filter(|child| json::s(json::at(child, "gateway"), "role") == "pool")
        .count();
    let legacy = st
        .children
        .iter()
        .filter(|child| legacy_pool_account(child))
        .count();
    json!({ "pool": pool, "ready": ready, "legacy": legacy })
}

fn sync_all_partial(pool_ok: bool, failed: usize, cancelled: bool, skipped_banned: usize) -> bool {
    !pool_ok || failed > 0 || cancelled || skipped_banned > 0
}

/// 「同步网关账号」任务：同步 Free 池分组，核对每个 Team 的成员账号，并把母号放进母号分组。
/// 母号还没有网关账号时先恢复管理凭据（必要时用母号的邮箱密码登录）再写入
pub(crate) async fn sync_all(ctx: &Ctx, st: &mut State, job: &Job) -> Value {
    job.progress(0, 1, "正在同步 Free 池分组");
    let pool = sync_pool(ctx, st).await;
    let pool_ok = json::ok(&pool);
    let pool_error = if pool_ok { Value::Null } else { pool.clone() };
    ctx.checkpoint(st).await;
    let mother_ids = st
        .mothers
        .iter()
        .map(|mother| json::text(mother, "id"))
        .filter(|id| !id.is_empty())
        .collect::<Vec<_>>();
    let total = u64::try_from(mother_ids.len())
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let mut teams = Vec::new();
    let mut placed = 0_usize;
    let mut skipped_banned = 0_usize;
    let mut failed = 0_usize;
    let mut release_failed = 0_usize;
    let mut cancelled = false;
    for (index, mother_id) in mother_ids.iter().enumerate() {
        if job.cancelled() {
            cancelled = true;
            break;
        }
        let done = u64::try_from(index).unwrap_or(u64::MAX).saturating_add(1);
        job.progress(
            done,
            total,
            &format!(
                "正在核对 Team {}/{}",
                index.saturating_add(1),
                mother_ids.len()
            ),
        );
        let hydrated = hydrate_team(ctx, st, mother_id).await;
        let pending_release = retry_pending_releases(ctx, st, mother_id).await;
        if !json::ok(&pending_release) {
            release_failed = release_failed.saturating_add(1);
        }
        let Some(mother) = st.mother(mother_id).cloned() else {
            continue;
        };
        let team = model::team_display_name(&mother);
        if managers::mother_is_banned(&mother) {
            skipped_banned = skipped_banned.saturating_add(1);
            teams.push(json!({
                "motherId": mother_id,
                "team": team,
                "ok": false,
                "code": "mother_banned",
                "message": "母号已封禁，未放入母号分组；需要转移 Team",
                "members": hydrated,
                "pendingRelease": pending_release,
            }));
            ctx.checkpoint(st).await;
            continue;
        }
        if json::text(json::at(&mother, "gateway"), "role") != "mother" {
            let _ = managers::recover_team_manager_token(ctx, st, mother_id, &json!({})).await;
        }
        let ensured = ensure_mother_account(ctx, st, mother_id).await;
        if json::ok(&ensured) {
            placed = placed.saturating_add(1);
        } else {
            failed = failed.saturating_add(1);
        }
        let ensured_ok = json::ok(&ensured);
        let pending_ok = json::ok(&pending_release);
        let (code, message) = if ensured_ok && pending_ok {
            (Value::Null, Value::Null)
        } else if ensured_ok {
            (
                json!("gateway_release_failed"),
                json!("网关待释放账号处理失败"),
            )
        } else {
            (
                json::at(&ensured, "code").clone(),
                json::at(&ensured, "message").clone(),
            )
        };
        teams.push(json!({
            "motherId": mother_id,
            "team": team,
            "ok": ensured_ok && pending_ok,
            "code": code,
            "message": message,
            "members": hydrated,
            "pendingRelease": pending_release,
        }));
        ctx.checkpoint(st).await;
    }
    let processed = teams.len();
    let pool_message = if pool_ok {
        format!(
            "Free 池 {} 个账号（可补位 {}，新纳入 {}）",
            json::int(&pool, "accounts").unwrap_or(0),
            json::int(&pool, "ready").unwrap_or(0),
            json::int(&pool, "adopted").unwrap_or(0),
        )
    } else {
        format!("Free 池同步失败：{}", release_error_text(&pool))
    };
    let release_suffix = if release_failed > 0 {
        format!("、待释放失败 {} 个", release_failed)
    } else {
        String::new()
    };
    let message = format!(
        "{}{}，母号已在母号分组 {} 个、封禁跳过 {} 个、失败 {} 个{}",
        if cancelled { "已取消，" } else { "" },
        pool_message,
        placed,
        skipped_banned,
        failed,
        release_suffix,
    );
    let partial =
        sync_all_partial(pool_ok, failed, cancelled, skipped_banned) || release_failed > 0;
    st.add_history(
        "同步网关账号",
        &message,
        if partial { "partial" } else { "success" },
        &json!({}),
    );
    json!({
        "ok": !partial,
        "status": if partial { 207 } else { 200 },
        "message": message,
        "pool": pool,
        "poolError": pool_error,
        "teams": teams,
        "processed": processed,
        "mothersPlaced": placed,
        "mothersBanned": skipped_banned,
        "mothersFailed": failed,
        "pendingReleaseFailed": release_failed,
        "cancelled": cancelled,
    })
}

/// 旧 Free 池里还没有网关账号、未封禁、不在任何 Team 的记录
pub(crate) fn legacy_pool_account(child: &Value) -> bool {
    json::at(child, "gateway").is_null()
        && !sync::child_is_banned(child)
        && !model::child_has_active_team_membership(child)
        && json::truthy(json::at(child, "email"))
        && json::truthy(json::at(child, "password"))
}

/// 把旧 Free 池里还没有网关账号的一个记录写入 Free 池分组；调用方先保证它持有新登录得到的 Free 凭据
pub(crate) async fn import_legacy_pool_account(
    ctx: &Ctx,
    st: &mut State,
    child_id: &str,
    pool: &GroupRef,
) -> Value {
    let record = rs::rs_record_for_child(st, child_id, None, "free");
    let created = rs::create_gateway_account(
        ctx,
        st,
        &record,
        &json!({ "groupIds": [pool.id], "concurrencyLimit": 3, "weight": 1, "enabled": true }),
        "free",
        "",
    )
    .await;
    let existing_id = json::text(&created, "accountId");
    if !json::ok(&created) && json::text(&created, "code") != "exists" {
        return created;
    }
    match detail(ctx, &existing_id).await {
        Ok(Some(current)) => {
            let role = if in_group(&current, &pool.id) {
                "pool"
            } else {
                "other"
            };
            st.update_child(child_id, |child| {
                json::set(child, "gateway", account_summary(&current, role));
                json::set(child, "refreshToken", json!(""));
            });
            json!({ "ok": true, "status": 200, "accountId": existing_id, "action": if json::ok(&created) { "created" } else { "linked" } })
        }
        Ok(None) => json::fail(409, "gateway_account_missing", "网关账号已不存在"),
        Err(error) => error,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

    fn team_token(workspace: &str, offset_seconds: i64) -> String {
        let expires = json::now_ms() / 1000 + offset_seconds;
        let payload = json!({
            "exp": expires,
            "https://api.openai.com/auth": {
                "chatgpt_account_id": workspace,
                "chatgpt_plan_type": "team",
                "chatgpt_user_id": "user-test",
            },
        });
        let encoded = URL_SAFE_NO_PAD.encode(payload.to_string());
        format!("e30.{encoded}.sig")
    }

    fn healthy_summary(role: &str) -> Value {
        json!({
            "accountId": "acct_1",
            "role": role,
            "enabled": true,
            "hasRefreshToken": true,
            "status": "normal",
            "errorReason": "",
        })
    }

    #[test]
    fn group_change_requires_same_gateway_account_subscription_and_workspace() {
        let current = json!({"id":"a","email":"A@example.test","accountId":"ws","planType":"team"});
        let matches = |account: &Value| confirmed_member(account, "a", "a@example.test", "ws");
        assert!(matches(&current));
        for key in ["id", "email", "accountId", "planType"] {
            let mut changed = current.clone();
            json::set(&mut changed, key, json!("free"));
            assert!(!matches(&changed));
        }
    }

    #[test]
    fn notes_carry_login_material_only_for_the_same_email() {
        assert_eq!(
            login_from_notes(
                "a@b.c",
                "A@B.C----pass word----RECOVERY----JBSWY3DPEHPK3PXP"
            ),
            Some(("pass word".to_owned(), "JBSWY3DPEHPK3PXP".to_owned()))
        );
        assert_eq!(login_from_notes("a@b.c", "x@b.c----p----SECRET"), None);
        assert_eq!(login_from_notes("a@b.c", "a@b.c----p"), None);
        assert_eq!(login_from_notes("a@b.c", "a@b.c--------SECRET"), None);
        assert_eq!(login_from_notes("a@b.c", "a@b.c----p----\u{7}"), None);
    }

    #[test]
    fn login_notes_recover_long_delimiter_runs() {
        let totp = "JBSWY3DPEHPK3PXP";
        for (notes, password) in [
            (
                format!("user@example.invalid----Ab+*&cDe-----{totp}"),
                "Ab+*&cDe-",
            ),
            (
                format!("user@example.invalid-----Ab+*&cDe----{totp}"),
                "-Ab+*&cDe",
            ),
            (
                format!("user@example.invalid----Ab+*&cDe----mail-secret-----{totp}"),
                "Ab+*&cDe",
            ),
        ] {
            assert_eq!(
                login_from_notes("user@example.invalid", &notes),
                Some((password.to_owned(), totp.to_owned()))
            );
        }
        assert_eq!(
            login_from_notes("user@example.invalid", "user@example.invalid----p-----bad"),
            Some(("p-".to_owned(), "bad".to_owned()))
        );
        assert_eq!(
            login_from_notes("user@example.invalid", "user@example.invalid----p"),
            None
        );
    }

    #[test]
    fn settings_migrate_the_old_team_group_and_reject_shared_groups() {
        let legacy =
            json!({ "team": { "groupIds": ["grp_pro"], "concurrencyLimit": 5, "weight": 2 } });
        let settings = normalize_settings(&json!({}), &legacy);
        assert_eq!(settings["memberGroupId"], "grp_pro");
        assert_eq!(settings["poolGroupId"], Value::Null);
        assert_eq!(settings["member"]["weight"], 2);
        assert_eq!(settings["mother"]["concurrencyLimit"], 5);
        let patched = apply_patch(
            &settings,
            &json!({ "poolGroupId": "grp_img", "motherGroupId": "" }),
        )
        .unwrap();
        assert_eq!(patched["poolGroupId"], "grp_img");
        assert_eq!(patched["motherGroupId"], Value::Null);
        assert!(apply_patch(&settings, &json!({ "poolGroupId": "grp_pro" })).is_err());
        assert!(apply_patch(&settings, &json!({ "memberGroupId": "../x" })).is_err());
        let clamped =
            apply_patch(&settings, &json!({ "member": { "concurrencyLimit": 500 } })).unwrap();
        assert_eq!(clamped["member"]["concurrencyLimit"], 100);
        assert_eq!(clamped["member"]["weight"], 2);
    }

    #[test]
    fn groups_resolve_by_configured_id_then_unique_default_name() {
        let options = vec![
            json!({ "id": "g1", "name": "GPT Free", "enabled": true }),
            json!({ "id": "g2", "name": "GPT Pro", "enabled": true }),
            json!({ "id": "g3", "name": "chatgpt team", "enabled": false }),
        ];
        assert_eq!(
            pick_group(&options, None, POOL_GROUP_NAME).unwrap(),
            Some(GroupRef {
                id: "g1".to_owned(),
                name: "GPT Free".to_owned()
            })
        );
        assert!(pick_group(&options, None, MOTHER_GROUP_NAME).is_err());
        assert!(pick_group(&options, Some("missing".to_owned()), POOL_GROUP_NAME).is_err());
        assert_eq!(pick_group(&options, None, "Nothing").unwrap(), None);
        let doubled = vec![
            json!({ "id": "a", "name": "GPT Free" }),
            json!({ "id": "b", "name": "gpt free" }),
        ];
        assert!(pick_group(&doubled, None, POOL_GROUP_NAME).is_err());
    }

    #[test]
    fn recovery_needs_fresh_gateway_confirmation_for_the_same_identity() {
        let now = json::now_ms();
        let email = "owner+test@example.org";
        let summary = account_summary(
            &json!({
                "id":"account", "accountId":"workspace", "status":"normal", "groups":[{"name":"ChatGPT Team"}],
                "enabled":true,"hasRefreshToken":true
            }),
            "mother",
        );
        let directory = TeamDirectory {
            observed: std::time::Instant::now(),
            settings: Value::Null,
            entries: HashMap::from([(email.to_owned(), summary)]),
        };
        let mut owner = json!({
            "email":email, "banStatus":"banned", "banConfirmedAt":json::iso_from_ms(now-2000),
            "authorizationResult":{"status":"success","verifiedEmail":email,"verifiedAccountId":"account","finishedAt":now-1000}
        });
        project_account(&mut owner, "workspace", "mother", Some(&directory));
        assert_eq!(owner["recoveryVerified"], true);
        assert_eq!(owner["banStatus"], "banned");
        project_account(&mut owner, "different", "mother", Some(&directory));
        assert_eq!(owner["recoveryVerified"], false);
        owner["authorizationResult"]["verifiedAccountId"] = json!("other");
        project_account(&mut owner, "workspace", "mother", Some(&directory));
        assert_eq!(owner["recoveryVerified"], false);
        owner["authorizationResult"]["verifiedAccountId"] = json!("account");
        owner["banConfirmedAt"] = json!(json::iso_from_ms(now));
        project_account(&mut owner, "workspace", "mother", Some(&directory));
        assert_eq!(owner["recoveryVerified"], false);
    }

    #[test]
    fn rotation_requires_current_matching_gateway_window() {
        let now = json::now_ms();
        let reset = json::iso_from_ms(now + 60_000);
        let mut account = json!({"id":"acct", "enabled":true, "hasRefreshToken":true,
        "status":"quota_exhausted", "quota":{"refreshedAt":json::iso_from_ms(now),"windows":[
            {"accountWide":true,"windowSeconds":18000,"usedPercent":1,"limitReached":false,"resetAt":reset},
            {"accountWide":false,"windowSeconds":18000,"usedPercent":100,"limitReached":true,"resetAt":reset}
        ]}});
        let summary = account_summary(&account, "member");
        assert_eq!(
            model::public_gateway(&summary)["quota5h"]["remaining"],
            99.0
        );
        assert!(exhausted_until(&summary, "5h").is_none());
        account["quota"]["windows"][0]["usedPercent"] = json!(100);
        account["quota"]["windows"][0]["limitReached"] = json!(true);
        let mut summary = account_summary(&account, "member");
        assert_eq!(exhausted_until(&summary, "5h"), Some(reset));
        let mut misplaced = summary.clone();
        misplaced["groupMismatch"] = json!(true);
        assert!(current_window(&misplaced, "5h").is_some());
        assert!(exhausted_until(&misplaced, "5h").is_none());
        misplaced["workspaceMismatch"] = json!(true);
        assert!(current_window(&misplaced, "5h").is_none());
        assert!(exhausted_until(&summary, "7d").is_none());
        summary["status"] = json!("normal");
        assert!(exhausted_until(&summary, "5h").is_none());
        summary["status"] = json!("quota_exhausted");
        summary["quota"]["5h"]["resetAt"] = json!(json::iso_from_ms(now - 1));
        assert!(exhausted_until(&summary, "5h").is_none());
        assert!(model::public_gateway(&summary)["quota5h"].is_null());
    }

    #[test]
    fn pool_readiness_follows_the_gateway_summary() {
        let account = json!({
            "id": "acct_1", "email": "a@b.c", "accountId": "ws_personal", "planType": "Free",
            "enabled": true, "status": "normal", "hasRefreshToken": true,
            "groups": [{ "id": "g1", "name": "GPT Free" }],
        });
        let mut child = json!({ "gateway": account_summary(&account, "pool") });
        assert!(pool_ready(&child));
        let mut returned = child.clone();
        returned["gateway"]["groups"] = json!([{"name":"ChatGPT Image"}]);
        assert!(!pool_ready(&returned));
        returned["gateway"]["groups"] = json!([{"name":"GPT Free"},{"name":"ChatGPT Image"}]);
        assert!(!pool_ready(&returned));
        child["gateway"]["status"] = json!("error");
        assert!(!pool_ready(&child));
        child["gateway"]["status"] = json!("quota_exhausted");
        assert!(pool_ready(&child));
        child["gateway"]["errorReason"] = json!("account_banned");
        assert!(!pool_ready(&child));
        child["gateway"]["errorReason"] = json!("");
        child["gateway"]["enabled"] = json!(false);
        assert!(!pool_ready(&child));
        let banned = account_summary(&json!({ "errorReason": "account_banned" }), "member");
        assert!(summary_banned(&banned));
        assert!(child_banned(&json!({ "gateway": banned })));
    }

    #[test]
    fn pool_role_excludes_accounts_in_any_mother_workspace() {
        let st = State::for_test(
            json!({}),
            vec![
                json!({ "id": "m1", "accountId": "ws-mother-a" }),
                json!({ "id": "m2", "accountId": "ws-mother-b" }),
            ],
            Vec::new(),
        );
        assert_eq!(
            pool_account_role(&st, &json!({ "accountId": "ws-mother-a" })),
            "other"
        );
        assert_eq!(
            pool_account_role(&st, &json!({ "upstreamAccountId": "ws-mother-b" })),
            "other"
        );
        assert_eq!(
            pool_account_role(&st, &json!({ "accountId": "ws-personal" })),
            "pool"
        );
        assert_eq!(pool_account_role(&st, &json!({ "accountId": "" })), "pool");
    }

    #[test]
    fn adopt_profile_comparison_detects_group_and_schedule_drift() {
        let group = GroupRef {
            id: "grp_member".to_owned(),
            name: "GPT Pro".to_owned(),
        };
        let schedule = json!({ "concurrencyLimit": 5, "weight": 1 });
        let account = json!({
            "name": "A@B.C",
            "enabled": true,
            "concurrencyLimit": 5,
            "weight": 1,
            "groups": [{ "id": "grp_member", "name": "GPT Pro" }],
        });
        assert!(member_profile_matches(&account, "a@b.c", &group, &schedule));
        let mut wrong_group = account.clone();
        json::set(
            &mut wrong_group,
            "groups",
            json!([{ "id": "grp_pool", "name": "ChatGPT Image" }]),
        );
        assert!(!member_profile_matches(
            &wrong_group,
            "a@b.c",
            &group,
            &schedule
        ));
        let mut wrong_weight = account.clone();
        json::set(&mut wrong_weight, "weight", json!(2));
        assert!(!member_profile_matches(
            &wrong_weight,
            "a@b.c",
            &group,
            &schedule
        ));
        let mut disabled = account;
        json::set(&mut disabled, "enabled", json!(false));
        assert!(!member_profile_matches(
            &disabled, "a@b.c", &group, &schedule
        ));
    }

    #[test]
    fn summary_health_and_known_require_a_current_gateway_state() {
        let healthy = healthy_summary("member");
        assert!(summary_healthy(&healthy));
        assert!(summary_known(&healthy));

        let mut broken = healthy.clone();
        json::set(&mut broken, "accountId", json!(""));
        assert!(!summary_healthy(&broken));
        json::set(&mut broken, "accountId", json!("acct_1"));
        json::set(&mut broken, "stale", json!(true));
        assert!(!summary_healthy(&broken));
        assert!(!summary_known(&broken));
        json::set(&mut broken, "stale", json!(false));
        json::set(&mut broken, "enabled", json!(false));
        assert!(!summary_healthy(&broken));
        json::set(&mut broken, "enabled", json!(true));
        json::set(&mut broken, "hasRefreshToken", json!(false));
        assert!(!summary_healthy(&broken));
        json::set(&mut broken, "hasRefreshToken", json!(true));
        json::set(&mut broken, "status", json!("disabled"));
        assert!(!summary_healthy(&broken));
        json::set(&mut broken, "status", json!("error"));
        assert!(!summary_healthy(&broken));
        json::set(&mut broken, "status", json!("quota_exhausted"));
        assert!(summary_healthy(&broken));
        json::set(&mut broken, "errorReason", json!("account_banned"));
        assert!(!summary_healthy(&broken));

        for role in ["missing", "deleted"] {
            let mut summary = healthy.clone();
            json::set(&mut summary, "role", json!(role));
            assert!(!summary_healthy(&summary), "{role}");
            assert!(summary_known(&summary), "{role}");
        }
        let unknown = json!({ "role": "unknown" });
        assert!(!summary_healthy(&unknown));
        assert!(!summary_known(&unknown));
        assert!(!summary_known(&Value::Null));
    }

    #[test]
    fn stale_and_absent_summaries_preserve_known_evidence() {
        let empty = stale_summary(&Value::Null, "lookup failed");
        assert_eq!(json::text(&empty, "role"), "unknown");
        assert_eq!(json::at(&empty, "stale").as_bool(), Some(true));
        assert_eq!(json::text(&empty, "checkError"), "lookup failed");
        assert!(!json::text(&empty, "checkedAt").is_empty());
        assert!(!summary_known(&empty));

        let previous = json!({
            "accountId": "acct_1",
            "role": "member",
            "stale": true,
            "checkError": "old failure",
        });
        let fresh = absent_summary(&previous);
        assert_eq!(json::text(&fresh, "role"), "missing");
        assert!(fresh.get("stale").is_none());
        assert!(fresh.get("checkError").is_none());
        assert!(summary_known(&fresh));
        assert!(!summary_healthy(&fresh));

        let deleted = absent_summary(&json!({
            "role": "deleted",
            "deletedAt": "2026-12-15T00:00:00Z",
            "errorReason": "account_banned",
            "stale": true,
            "checkError": "lookup failed",
        }));
        assert_eq!(json::text(&deleted, "role"), "deleted");
        assert_eq!(json::text(&deleted, "errorReason"), "account_banned");
        assert!(deleted.get("stale").is_none());
    }

    #[test]
    fn ban_verdict_only_deletes_when_gateway_and_local_agree() {
        let healthy = healthy_summary("member");
        let clear = json!({
            "status": "active",
            "gateway": healthy,
        });
        assert_eq!(ban_verdict(&clear), "clear");

        let conflict = json!({
            "status": "banned",
            "banStatus": "banned",
            "gateway": healthy,
        });
        assert_eq!(ban_verdict(&conflict), "conflict");

        let unknown = json!({
            "status": "banned",
            "banStatus": "banned",
            "gateway": { "role": "unknown", "stale": true, "enabled": true },
        });
        assert_eq!(ban_verdict(&unknown), "unknown");
        let missing = json!({
            "status": "banned",
            "banStatus": "banned",
            "gateway": { "role": "missing" },
        });
        assert_eq!(ban_verdict(&missing), "banned");
        let local_nonhealthy = json!({
            "status": "banned",
            "banStatus": "banned",
            "gateway": { "accountId": "acct_1", "role": "member", "enabled": false },
        });
        assert_eq!(ban_verdict(&local_nonhealthy), "banned");

        let gateway_banned = json!({
            "status": "active",
            "gateway": {
                "accountId": "acct_1",
                "role": "member",
                "enabled": true,
                "hasRefreshToken": true,
                "status": "normal",
                "errorReason": "account_banned",
            },
        });
        assert_eq!(ban_verdict(&gateway_banned), "banned");

        let stale_banned = json!({
            "accountId": "acct_1",
            "role": "member",
            "stale": true,
            "enabled": true,
            "hasRefreshToken": true,
            "status": "normal",
            "errorReason": "account_banned",
        });
        let local_banned = json!({
            "status": "banned",
            "banStatus": "banned",
            "gateway": stale_banned,
        });
        assert_eq!(ban_verdict(&local_banned), "unknown");
        let local_clear = json!({
            "status": "active",
            "gateway": stale_banned,
        });
        assert_eq!(ban_verdict(&local_clear), "unknown");
    }

    #[test]
    fn replace_rt_body_carries_required_flags() {
        let changed = replace_rt_body("acct_1", 7, "rt-placeholder", true);
        assert_eq!(json::at(&changed, "allowAnyStatus").as_bool(), Some(true));
        assert_eq!(
            json::at(&changed, "allowWorkspaceAndPlanChange").as_bool(),
            Some(true)
        );
        assert_eq!(
            json::at(&changed, "allowPlanMismatch").as_bool(),
            Some(true)
        );
        assert_eq!(json::text(&changed, "accountId"), "acct_1");
        assert_eq!(json::text(&changed, "refreshToken"), "rt-placeholder");
        assert_eq!(json::int(&changed, "expectedCredentialRevision"), Some(7));

        let same = replace_rt_body("acct_1", 7, "rt-placeholder", false);
        assert_eq!(json::at(&same, "allowAnyStatus").as_bool(), Some(true));
        assert!(same.get("allowWorkspaceAndPlanChange").is_none());
        assert!(same.get("allowPlanMismatch").is_none());
    }

    #[test]
    fn drain_state_distinguishes_zero_busy_and_unknown_slots() {
        let ready = json!({ "capacity": { "usedSlots": 0, "totalSlots": 5 } });
        let busy = json!({ "capacity": { "usedSlots": 2, "totalSlots": 5 } });
        let missing = json!({ "capacity": {} });
        let null_slots = json!({ "capacity": { "usedSlots": null } });
        assert_eq!(account_drain_state(&ready), DrainState::Ready);
        assert_eq!(account_drain_state(&busy), DrainState::Waiting);
        assert_eq!(account_drain_state(&missing), DrainState::Unknown);
        assert_eq!(account_drain_state(&null_slots), DrainState::Unknown);
        assert_eq!(
            drain_state_from_used_slots(&json!("0")),
            DrainState::Unknown
        );
    }

    #[test]
    fn live_ban_conflict_requires_healthy_and_unbanned_gateway_account() {
        let healthy = healthy_summary("member");
        assert!(live_ban_conflict(&healthy, false));
        assert!(!live_ban_conflict(&healthy, true));
        let mut banned = healthy;
        json::set(&mut banned, "errorReason", json!("account_banned"));
        assert!(!live_ban_conflict(&banned, false));
    }

    #[test]
    fn banned_delete_selection_keeps_other_healthy_workspaces() {
        let other = json!({ "id": "acct_other", "accountId": "ws-personal" });
        let target = json!({ "id": "acct_team", "accountId": "ws-team" });
        let upstream = json!({ "id": "acct_upstream", "upstreamAccountId": "ws-team" });
        assert!(!should_delete_banned_account(&other, "ws-team", false));
        assert!(should_delete_banned_account(&other, "ws-team", true));
        assert!(should_delete_banned_account(&target, "ws-team", false));
        assert!(should_delete_banned_account(&upstream, "ws-team", false));
    }

    #[test]
    fn pending_target_kind_classifies_workspaces_and_free_accounts() {
        let st = State::for_test(
            json!({}),
            vec![
                json!({ "id": "m1", "team": "team-a", "accountId": "ws-a" }),
                json!({ "id": "m2", "team": "team-b", "accountId": "ws-b" }),
            ],
            Vec::new(),
        );
        assert_eq!(
            pending_target_kind(&st, &json!({ "accountId": "ws-a" }), "ws-a"),
            PendingTargetKind::CurrentTeam
        );
        assert_eq!(
            pending_target_kind(&st, &json!({ "accountId": "ws-b" }), "ws-a"),
            PendingTargetKind::OtherTeam
        );
        assert_eq!(
            pending_target_kind(
                &st,
                &json!({ "accountId": "ws-personal", "planType": "free" }),
                "ws-a"
            ),
            PendingTargetKind::PersonalFree
        );
        assert_eq!(
            pending_target_kind(
                &st,
                &json!({ "accountId": "ws-personal", "planType": "pro" }),
                "ws-a"
            ),
            PendingTargetKind::OtherTeam
        );
        assert_eq!(
            pending_target_kind(
                &st,
                &json!({ "accountId": "ws-unregistered", "planType": "free" }),
                "ws-a"
            ),
            PendingTargetKind::PersonalFree
        );
        assert_eq!(
            pending_target_kind(
                &st,
                &json!({ "accountId": "ws-unregistered", "planType": "team" }),
                "ws-a"
            ),
            PendingTargetKind::OtherTeam
        );
        assert_eq!(
            pending_target_kind(
                &st,
                &json!({ "accountId": "ws-unregistered", "planType": "prolite" }),
                "ws-a"
            ),
            PendingTargetKind::OtherTeam
        );
        assert_eq!(
            pending_target_kind(
                &st,
                &json!({ "accountId": "ws-b", "planType": "free" }),
                "ws-a"
            ),
            PendingTargetKind::OtherTeam
        );
    }

    #[test]
    fn management_state_requires_local_and_gateway_health() {
        let future = team_token("ws-a", 3600);
        let mother = json!({
            "id": "m1",
            "team": "team-a",
            "accountId": "ws-a",
            "email": "owner@example.com",
            "accessToken": future,
        });
        let admin = json!({
            "id": "a1",
            "email": "admin@example.com",
            "status": "active",
            "team": "team-a",
            "workspaceHistory": [{
                "team": "team-a",
                "status": "active",
                "role": "account-owner",
            }],
            "workspaceTokens": { "ws-a": { "accessToken": future } },
        });
        let build = |mother: &Value, admin: &Value| {
            State::for_test(json!({}), vec![mother.clone()], vec![admin.clone()])
        };
        let admins = vec!["admin@example.com".to_owned()];
        assert_eq!(
            management_state(&build(&mother, &admin), "m1"),
            (true, admins.clone())
        );

        let mut missing_gateway = mother.clone();
        json::set(
            &mut missing_gateway,
            "gateway",
            json!({ "role": "missing" }),
        );
        assert_eq!(
            management_state(&build(&missing_gateway, &admin), "m1"),
            (true, admins.clone())
        );

        let mut healthy_gateway = mother.clone();
        json::set(&mut healthy_gateway, "gateway", healthy_summary("mother"));
        assert_eq!(
            management_state(&build(&healthy_gateway, &admin), "m1"),
            (true, admins.clone())
        );

        let mut deleted_gateway = mother.clone();
        json::set(
            &mut deleted_gateway,
            "gateway",
            json!({ "accountId": "acct_1", "role": "deleted", "enabled": true }),
        );
        assert_eq!(
            management_state(&build(&deleted_gateway, &admin), "m1"),
            (false, admins.clone())
        );

        let mut locally_banned_mother = healthy_gateway.clone();
        json::set(&mut locally_banned_mother, "banStatus", json!("banned"));
        assert_eq!(
            management_state(&build(&locally_banned_mother, &admin), "m1"),
            (false, admins.clone())
        );

        let mut admin_disabled = admin.clone();
        json::set(
            &mut admin_disabled,
            "gateway",
            json!({
                "accountId": "acct_a",
                "role": "member",
                "enabled": false,
                "hasRefreshToken": true,
                "status": "normal",
                "errorReason": "",
            }),
        );
        assert_eq!(
            management_state(&build(&mother, &admin_disabled), "m1"),
            (true, Vec::new())
        );

        let mut admin_missing = admin.clone();
        json::set(&mut admin_missing, "gateway", json!({ "role": "missing" }));
        assert_eq!(
            management_state(&build(&mother, &admin_missing), "m1"),
            (true, admins.clone())
        );

        let mut admin_conflict = admin.clone();
        json::set(&mut admin_conflict, "gateway", healthy_summary("member"));
        json::set(&mut admin_conflict, "banStatus", json!("banned"));
        assert_eq!(
            management_state(&build(&mother, &admin_conflict), "m1"),
            (true, Vec::new())
        );

        let expired = team_token("ws-a", -3600);
        let mut expired_mother = mother.clone();
        json::set(&mut expired_mother, "accessToken", json!(expired));
        let mut expired_admin = admin.clone();
        json::set(
            &mut expired_admin,
            "workspaceTokens",
            json!({ "ws-a": { "accessToken": expired } }),
        );
        assert_eq!(
            management_state(&build(&expired_mother, &admin), "m1"),
            (false, admins)
        );
        assert_eq!(
            management_state(&build(&mother, &expired_admin), "m1"),
            (true, Vec::new())
        );
    }

    #[test]
    fn pending_release_records_keep_since_and_filter_by_mother() {
        let mut st = State::for_test(
            json!({}),
            vec![
                json!({ "id": "m1", "team": "team-a", "accountId": "ws-a" }),
                json!({ "id": "m2", "team": "team-b", "accountId": "ws-b" }),
            ],
            vec![
                json!({ "id": "c1", "email": "one@example.com" }),
                json!({ "id": "c2", "email": "two@example.com" }),
            ],
        );
        mark_pending_release(
            &mut st,
            "c1",
            "m1",
            true,
            &json!({ "code": "delete_failed", "message": "first" }),
        );
        let first = json::at(st.child("c1").unwrap(), "gatewayRelease").clone();
        let since = json::text(&first, "since");
        assert!(!since.is_empty());
        assert_eq!(json::text(&first, "motherId"), "m1");
        assert_eq!(json::text(&first, "team"), "team-a");
        assert_eq!(json::text(&first, "workspaceId"), "ws-a");
        assert!(json::at(&first, "accountId").is_null());
        assert_eq!(json::at(&first, "banned").as_bool(), Some(true));
        assert_eq!(json::int(&first, "attempts"), Some(1));
        assert_eq!(
            json::text(json::at(&first, "lastError"), "code"),
            "delete_failed"
        );

        st.update_child("c1", |child| {
            json::set(child, "gateway", json!({ "accountId": "acct_1" }));
        });
        mark_pending_release(
            &mut st,
            "c1",
            "m1",
            true,
            &json!({ "code": "still_failed", "message": "second" }),
        );
        let second = json::at(st.child("c1").unwrap(), "gatewayRelease").clone();
        assert_eq!(json::text(&second, "since"), since);
        assert_eq!(json::text(&second, "accountId"), "acct_1");
        assert_eq!(json::int(&second, "attempts"), Some(2));
        assert_eq!(
            json::text(json::at(&second, "lastError"), "code"),
            "still_failed"
        );
        mark_pending_release(
            &mut st,
            "c2",
            "m2",
            false,
            &json!({ "code": "other", "message": "other" }),
        );
        assert_eq!(pending_release_batch(&st, "m1"), (vec!["c1".to_owned()], 0));
        assert_eq!(pending_release_batch(&st, "m2"), (vec!["c2".to_owned()], 0));

        let active = json!({
            "team": "team-a",
            "status": "active",
            "workspaceHistory": [],
        });
        let kicked = json!({
            "team": Value::Null,
            "status": "banned",
            "workspaceHistory": [{ "team": "team-a", "status": "kicked" }],
        });
        assert!(pending_release_rejoined(&active, "team-a"));
        assert!(!pending_release_rejoined(&kicked, "team-a"));
    }

    #[test]
    fn pending_release_batch_is_oldest_first_and_caps_at_five() {
        let children = (0..7_i64)
            .map(|index| {
                let updated = format!("2026-12-15T00:00:0{}Z", 7 - index);
                json!({
                    "id": format!("c{index}"),
                    "gatewayRelease": {
                        "motherId": "m1",
                        "updatedAt": updated,
                    },
                })
            })
            .collect::<Vec<_>>();
        let st = State::for_test(json!({}), vec![json!({ "id": "m1" })], children);
        let (ids, remaining) = pending_release_batch(&st, "m1");
        assert_eq!(
            ids,
            vec![
                "c6".to_owned(),
                "c5".to_owned(),
                "c4".to_owned(),
                "c3".to_owned(),
                "c2".to_owned(),
            ]
        );
        assert_eq!(remaining, 2);
    }

    #[test]
    fn public_child_exposes_gateway_release_without_extra_fields() {
        let raw = json!({
            "id": "c1",
            "email": "a@b.c",
            "gateway": {
                "accountId": "acct_1",
                "role": "member",
                "stale": true,
                "checkError": "lookup failed",
            },
            "gatewayRelease": {
                "motherId": "m1",
                "team": "team-a",
                "workspaceId": "ws-a",
                "accountId": "acct_1",
                "banned": true,
                "since": "2026-12-15T00:00:00Z",
                "attempts": 2,
                "lastError": { "code": "gateway_admin_unavailable", "message": "timeout" },
                "updatedAt": "2026-12-15T00:01:00Z",
                "accessToken": "should-not-leak",
                "refreshToken": "should-not-leak",
            },
        });
        let public = model::public_child(&raw, None);
        let gateway = json::at(&public, "gateway");
        assert_eq!(json::at(gateway, "stale").as_bool(), Some(true));
        assert_eq!(json::text(gateway, "checkError"), "lookup failed");
        let release = json::at(&public, "gatewayRelease");
        assert_eq!(json::text(release, "motherId"), "m1");
        assert_eq!(json::text(release, "team"), "team-a");
        assert_eq!(json::text(release, "workspaceId"), "ws-a");
        assert_eq!(json::text(release, "accountId"), "acct_1");
        assert_eq!(json::at(release, "banned").as_bool(), Some(true));
        assert_eq!(json::int(release, "attempts"), Some(2));
        assert_eq!(
            json::text(json::at(release, "lastError"), "code"),
            "gateway_admin_unavailable"
        );
        assert!(release.get("accessToken").is_none());
        assert!(release.get("refreshToken").is_none());
        assert!(
            model::public_child(&json!({ "id": "c2" }), None)
                .get("gatewayRelease")
                .is_some_and(Value::is_null)
        );
        let fresh_gateway = model::public_child(
            &json!({
                "id": "c3",
                "gateway": { "accountId": "acct_3", "role": "member" },
            }),
            None,
        );
        assert_eq!(
            json::at(json::at(&fresh_gateway, "gateway"), "stale").as_bool(),
            Some(false)
        );
        assert!(json::at(json::at(&fresh_gateway, "gateway"), "checkError").is_null());
    }

    #[test]
    fn sync_all_marks_pool_failure_as_partial() {
        assert!(sync_all_partial(false, 0, false, 0));
        assert!(!sync_all_partial(true, 0, false, 0));
        assert!(sync_all_partial(true, 1, false, 0));
        assert!(sync_all_partial(true, 0, true, 0));
        assert!(sync_all_partial(true, 0, false, 1));
    }

    #[test]
    fn legacy_transfer_result_field_migrates_to_pool_account() {
        let mut st = State::for_test(
            json!({}),
            vec![json!({
                "id": "m1",
                "lastTransfer": {
                    "from": "old@b.c",
                    "rsPush": { "ok": true, "state": "exists" },
                },
            })],
            Vec::new(),
        );
        model::normalize_loaded_state(&mut st);
        let transfer = json::at(st.mother("m1").unwrap(), "lastTransfer");
        assert!(transfer.get("rsPush").is_none());
        assert_eq!(
            json::text(json::at(transfer, "poolAccount"), "state"),
            "exists"
        );
        assert_eq!(json::text(transfer, "from"), "old@b.c");
    }

    #[test]
    fn roles_require_the_team_workspace_for_member_and_mother_groups() {
        let groups = Groups {
            pool: GroupRef {
                id: "p".to_owned(),
                name: "GPT Free".to_owned(),
            },
            member: GroupRef {
                id: "m".to_owned(),
                name: "GPT Pro".to_owned(),
            },
            mother: Some(GroupRef {
                id: "t".to_owned(),
                name: "ChatGPT Team".to_owned(),
            }),
        };
        let member = json!({ "accountId": "ws", "groups": [{ "id": "m" }] });
        assert_eq!(role_for(&member, Some(&groups), "ws"), "member");
        assert_eq!(role_for(&member, Some(&groups), "other"), "other");
        let mother = json!({ "accountId": "ws", "groups": [{ "id": "t" }] });
        assert_eq!(role_for(&mother, Some(&groups), "ws"), "mother");
        let pool = json!({ "accountId": "personal", "groups": [{ "id": "p" }] });
        assert_eq!(role_for(&pool, Some(&groups), "ws"), "pool");
        assert!(distinct_groups(&groups));
        assert!(
            team_plan("team") && team_plan("self_serve_business_prolite") && !team_plan("free")
        );
    }
}
