//! 网关账号写入的底层：管理接口读取、新建网关账号（单个账号的导入、读回核对）与 refresh token 交接记录。
//! 账号在网关里的角色与分组由 `gateway` 模块决定；这里不再有独立的旧版写入步骤和分组设置。
//!
//! 对应原实现：
//! - `server/index.mjs:350-408`：`rememberRsHandoff`、`refreshTokenHandedToRs`
//! - `server/index.mjs:7430-8016`：`teamOwnerEmailSet`、`rsScopeKey`、`rsRecordForChild`
//! - `server/rs-gateway.mjs`：排除名单、同邮箱身份比对、候选校验、请求构造、错误分类、交接指纹等纯函数
//!
//! 对象级助手（接收 `&Value` / `&mut Value`）：`redact_message`、`rt_fingerprint`、
//! `rs_credential_notes`、`rs_record_identity`、`classify_rs_existing`、
//! `validate_rs_candidate`、`build_rs_credentials`、`build_rs_import_item`。

use std::{collections::HashSet, time::Duration};

use gateway_fleet_kit::{ErrorCode, Fault, HttpReply, SendState};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::{
    core::{Ctx, State},
    gateway, json, managers, model, upstream,
};

const RS_FREE_SCOPE: &str = "free";
const RS_TEAM_SCOPE: &str = "team";
const ADMIN_TIMEOUT: Duration = Duration::from_secs(15);
const HANDOFF_TTL_MS: i64 = 90 * 24 * 60 * 60 * 1000;
const HANDOFF_MAX: usize = 2_000;

/// 同一轮 Team 授权链接和换码共用的后台客户端配置
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct OAuthClientProfile {
    pub originator: String,
    pub user_agent: String,
    pub desktop_version: Option<String>,
}

pub(crate) async fn oauth_client_profile(ctx: &Ctx) -> Option<OAuthClientProfile> {
    let data = ctx.host.oauth_client_profile("openai").await.ok()?;
    serde_json::from_value(data).ok()
}

fn admin_headers(json_body: bool) -> Vec<(String, Vec<u8>)> {
    let mut headers = vec![("accept".to_owned(), b"application/json".to_vec())];
    if json_body {
        headers.push(("content-type".to_owned(), b"application/json".to_vec()));
    }
    headers
}

fn admin_failure(status: u16) -> (String, String) {
    if matches!(status, 401 | 403) {
        (
            "auth".to_owned(),
            "RS 管理鉴权失败，请检查当前管理员身份".to_owned(),
        )
    } else if (300..400).contains(&status) {
        (
            "redirect_refused".to_owned(),
            "RS 管理接口返回了重定向".to_owned(),
        )
    } else if matches!(status, 400 | 404 | 409 | 422) {
        ("validation".to_owned(), "RS 管理接口拒绝了请求".to_owned())
    } else if status >= 500 {
        (
            "upstream".to_owned(),
            "RS 管理接口暂时不可用，请稍后重试".to_owned(),
        )
    } else {
        ("failed".to_owned(), "RS 管理接口返回异常".to_owned())
    }
}

fn envelope_data(reply: &HttpReply) -> Result<Value, (String, String)> {
    if reply.status >= 300 {
        return Err(admin_failure(reply.status));
    }
    let value =
        serde_json::from_slice::<Value>(&reply.body).map_err(|_| admin_failure(reply.status))?;
    if json::int(&value, "code") != Some(200) {
        return Err(admin_failure(reply.status));
    }
    Ok(value.get("data").cloned().unwrap_or(Value::Null))
}

async fn admin_json(
    ctx: &Ctx,
    method: &str,
    uri: &str,
    body: Option<&Value>,
) -> Result<Value, (String, String)> {
    let encoded = match body {
        Some(value) => serde_json::to_vec(value)
            .map_err(|_| ("invalid_request".to_owned(), "请求编码失败".to_owned()))?,
        None => Vec::new(),
    };
    let reply = ctx
        .host
        .admin_http(
            method,
            uri,
            admin_headers(body.is_some()),
            encoded,
            ADMIN_TIMEOUT,
        )
        .await
        .map_err(|_| {
            (
                "rs_lookup_failed".to_owned(),
                "RS 管理接口读取失败".to_owned(),
            )
        })?;
    envelope_data(&reply)
}

pub(crate) async fn load_group_options(ctx: &Ctx) -> Result<Vec<Value>, (String, String)> {
    let mut groups = Vec::new();
    for page in 1..=20 {
        let data = admin_json(
            ctx,
            "GET",
            &format!("/api/admin/account-groups/options?page={page}&pageSize=100"),
            None,
        )
        .await?;
        let items = data
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for group in &items {
            let id = json::text(group, "id");
            if id.is_empty() {
                continue;
            }
            let name = {
                let name = json::text(group, "name");
                if name.is_empty() { id.clone() } else { name }
            };
            groups.push(json!({
                "id": id,
                "name": name,
                "enabled": group.get("enabled") != Some(&Value::Bool(false)),
            }));
        }
        if items.len() < 100 {
            return Ok(groups);
        }
    }
    Err((
        "rs_group_directory_incomplete".to_owned(),
        "RS 分组目录超过分页上限".to_owned(),
    ))
}

pub(crate) async fn load_accounts_by_email(
    ctx: &Ctx,
    email: &str,
) -> Result<Vec<Value>, (String, String)> {
    let needle = email.trim().to_lowercase();
    if needle.is_empty() {
        return Ok(Vec::new());
    }
    let encoded = utf8_percent_encode(&needle, NON_ALPHANUMERIC).to_string();
    let mut matches = Vec::new();
    let mut fetched = 0_usize;
    for page in 1..=20 {
        let data = admin_json(
            ctx,
            "GET",
            &format!(
                "/api/admin/accounts?provider=openai&search={encoded}&page={page}&pageSize=100"
            ),
            None,
        )
        .await?;
        let items = data.get("items").and_then(Value::as_array).ok_or_else(|| {
            (
                "directory_incomplete".to_owned(),
                "网关账号目录未完整读回".to_owned(),
            )
        })?;
        fetched = fetched.saturating_add(items.len());
        for account in items {
            let direct = json::at(account, "email");
            let account_email = if json::truthy(direct) {
                json::text_of(direct)
            } else {
                json::text(json::at(account, "credentials"), "email")
            };
            if account_email.trim().to_lowercase() == needle {
                if !matches.is_empty() {
                    return Err((
                        "gateway_ambiguous".to_owned(),
                        "同邮箱存在多个网关账号".to_owned(),
                    ));
                }
                matches.push(account.clone());
            }
        }
        let total =
            json::int(json::at(&data, "page"), "total").or_else(|| json::int(&data, "total"));
        if let Some(total) = total {
            if i64::try_from(fetched).ok() == Some(total) {
                return Ok(matches);
            }
            if items.len() < 100 {
                return Err((
                    "directory_incomplete".to_owned(),
                    "网关账号目录未完整读回".to_owned(),
                ));
            }
        } else if items.len() < 100 {
            return Ok(matches);
        }
    }
    Err((
        "gateway_directory_too_large".to_owned(),
        "网关账号目录超过分页上限，未返回部分结果".to_owned(),
    ))
}

async fn load_account_detail(ctx: &Ctx, account_id: &str) -> Result<Value, (String, String)> {
    let encoded = utf8_percent_encode(account_id.trim(), NON_ALPHANUMERIC).to_string();
    let data = admin_json(
        ctx,
        "GET",
        &format!("/api/admin/accounts/detail?accountId={encoded}"),
        None,
    )
    .await?;
    let account = data
        .get("account")
        .filter(|value| json::truthy(value))
        .cloned();
    Ok(account.unwrap_or(data))
}

fn clamp_integer(value: Option<&Value>, fallback: i64, minimum: i64, maximum: i64) -> i64 {
    let Some(number) = value.and_then(json::num_of) else {
        return fallback;
    };
    let minimum = minimum as f64;
    let maximum = maximum as f64;
    number.clamp(minimum, maximum).floor() as i64
}

#[derive(Clone, Copy)]
enum GroupIdsError {
    Invalid,
    TooMany,
}

impl GroupIdsError {
    fn code(self) -> &'static str {
        match self {
            Self::Invalid => "rs_group_id_invalid",
            Self::TooMany => "rs_group_ids_too_many",
        }
    }

    fn message(self) -> &'static str {
        match self {
            Self::Invalid => "网关分组标识过长",
            Self::TooMany => "网关分组数量过多",
        }
    }
}

fn normalize_group_ids(value: &Value) -> Result<Vec<String>, GroupIdsError> {
    let source = if let Some(items) = value.as_array() {
        items
            .iter()
            .map(json::text_of)
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>()
    } else {
        let text = if json::truthy(value) {
            json::text_of(value)
        } else {
            String::new()
        };
        text.split(|character: char| {
            character.is_whitespace() || matches!(character, ',' | '，' | ';' | '；')
        })
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>()
    };
    let mut seen = HashSet::new();
    let mut groups = Vec::new();
    for id in source {
        if id.len() > 128 {
            return Err(GroupIdsError::Invalid);
        }
        if !seen.insert(id.clone()) {
            continue;
        }
        groups.push(id);
        if groups.len() > 1_000 {
            return Err(GroupIdsError::TooMany);
        }
    }
    Ok(groups)
}

/// 记下已交给网关的 RT；网关会轮换它，本地再用旧 RT 刷新可能让整条令牌链失效
pub(crate) fn remember_rs_handoff(st: &mut State, refresh_token: &str, meta: &Value) {
    let fingerprint = rt_fingerprint(refresh_token);
    if fingerprint.is_empty() {
        return;
    }
    let cutoff = json::now_ms().saturating_sub(HANDOFF_TTL_MS);
    let mut entries = st
        .meta
        .get("rsTokenHandoffs")
        .and_then(Value::as_object)
        .map(|handoffs| {
            handoffs
                .iter()
                .filter_map(|(key, value)| {
                    let at = json::parse_ms(&json::text(value, "at"))?;
                    (at > cutoff).then(|| (key.clone(), value.clone(), at))
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    entries.sort_by_key(|(_, _, at)| *at);
    if entries.len() >= HANDOFF_MAX {
        entries.drain(..entries.len().saturating_sub(HANDOFF_MAX - 1));
    }
    let mut handoffs = Map::new();
    for (key, value, _) in entries {
        handoffs.insert(key, value);
    }
    handoffs.insert(
        fingerprint,
        json!({
            "email": json::lower_at(meta, "email"),
            "workspaceId": json::text(meta, "workspaceId"),
            "at": json::now_iso(),
        }),
    );
    json::set(&mut st.meta, "rsTokenHandoffs", Value::Object(handoffs));
}

/// 网关明确没有拿走这枚 RT 时撤销交接记录，本地之后仍可继续使用它
pub(crate) fn forget_rs_handoff(st: &mut State, refresh_token: &str) {
    let fingerprint = rt_fingerprint(refresh_token);
    if fingerprint.is_empty() {
        return;
    }
    let Some(handoffs) = st.meta.get("rsTokenHandoffs").and_then(Value::as_object) else {
        return;
    };
    if !handoffs.contains_key(&fingerprint) {
        return;
    }
    let mut kept = Map::new();
    for (key, value) in handoffs {
        if key != &fingerprint {
            kept.insert(key.clone(), value.clone());
        }
    }
    json::set(&mut st.meta, "rsTokenHandoffs", Value::Object(kept));
}

pub(crate) fn refresh_token_handed_to_rs(st: &State, refresh_token: &str) -> bool {
    let fingerprint = rt_fingerprint(refresh_token);
    !fingerprint.is_empty()
        && st
            .meta
            .get("rsTokenHandoffs")
            .and_then(Value::as_object)
            .is_some_and(|handoffs| handoffs.contains_key(&fingerprint))
}

pub(crate) fn build_excluded_owner_emails(
    mothers: &[Value],
    children: &[Value],
) -> HashSet<String> {
    let linked_free_ids = children
        .iter()
        .map(|child| json::text(child, "id"))
        .filter(|id| !id.is_empty())
        .collect::<HashSet<_>>();
    let mut emails = HashSet::new();
    for mother in mothers {
        for email in [
            json::text(mother, "email"),
            json::text(mother, "primaryOwnerEmail"),
        ] {
            let email = email.trim().to_lowercase();
            if !email.is_empty() {
                emails.insert(email);
            }
        }
        for owner in json::arr(mother, "ownerAccounts") {
            let email = json::text(owner, "email").trim().to_lowercase();
            if email.is_empty() {
                continue;
            }
            let linked_free_id = json::text(owner, "linkedFreeAccountId");
            if !linked_free_id.is_empty() && linked_free_ids.contains(&linked_free_id) {
                continue;
            }
            emails.insert(email);
        }
    }
    emails
}

pub(crate) fn team_owner_email_set(st: &State) -> HashSet<String> {
    build_excluded_owner_emails(&st.mothers, &st.children)
}

pub(crate) fn rs_scope_key(scope: &str, mother_id: &str) -> String {
    if scope == RS_TEAM_SCOPE {
        format!("team:{mother_id}")
    } else {
        RS_FREE_SCOPE.to_owned()
    }
}

pub(crate) fn rs_record_for_child(
    st: &State,
    child_id: &str,
    mother_id: Option<&str>,
    _scope: &str,
) -> Value {
    let Some(child) = model::find_child(st, child_id) else {
        return Value::Null;
    };
    let mother = mother_id.and_then(|id| model::find_mother(st, id));
    let workspace_id = mother.map_or_else(String::new, |mother| {
        let account_id = json::text(mother, "accountId");
        if account_id.is_empty() {
            json::text(mother, "team")
        } else {
            account_id
        }
    });
    let workspace_token = mother.and_then(|mother| {
        managers::workspace_token_for(child, &workspace_id).or_else(|| {
            let team = json::text(mother, "team");
            managers::workspace_token_for(child, &team)
        })
    });
    let fallback_account_id = {
        let stored = json::text(child, "accountId");
        if stored.is_empty() {
            json::text(
                &upstream::access_token_claims(&json::text(child, "accessToken")),
                "accountId",
            )
        } else {
            stored
        }
    };
    let mut record = child.clone();
    let email = json::text(child, "email");
    let name = {
        let name = json::text(child, "name");
        if name.is_empty() { email.clone() } else { name }
    };
    let totp = {
        let totp = json::text(child, "totp");
        if totp.is_empty() {
            json::text(child, "secret")
        } else {
            totp
        }
    };
    json::set(&mut record, "email", json!(email));
    json::set(&mut record, "name", json!(name));
    json::set(
        &mut record,
        "password",
        json!(json::text(child, "password")),
    );
    json::set(&mut record, "totp", json!(totp));
    if let Some(mother) = mother {
        let token = workspace_token.as_ref().unwrap_or(&Value::Null);
        let client_id = {
            let value = json::text(token, "clientId");
            if value.is_empty() {
                json::text(child, "clientId")
            } else {
                value
            }
        };
        let user_id = {
            let value = json::text(token, "userId");
            if value.is_empty() {
                json::text(child, "chatgptUserId")
            } else {
                value
            }
        };
        let expires_at = token
            .get("expiresAt")
            .filter(|value| json::truthy(value))
            .cloned()
            .or_else(|| {
                child
                    .get("expiresAt")
                    .filter(|value| json::truthy(value))
                    .cloned()
            })
            .unwrap_or(Value::Null);
        let team = {
            let team = json::text(mother, "team");
            if team.is_empty() {
                workspace_id.clone()
            } else {
                team
            }
        };
        json::set(
            &mut record,
            "accessToken",
            json!(json::text(token, "accessToken")),
        );
        json::set(
            &mut record,
            "refreshToken",
            json!(json::text(token, "refreshToken")),
        );
        json::set(&mut record, "idToken", json!(json::text(token, "idToken")));
        json::set(&mut record, "clientId", json!(client_id));
        json::set(&mut record, "chatgptUserId", json!(user_id));
        json::set(&mut record, "accountId", json!(workspace_id));
        json::set(&mut record, "team", json!(team));
        json::set(&mut record, "plan", json!("team"));
        json::set(&mut record, "planType", json!("team"));
        json::set(&mut record, "tokenScope", json!("team"));
        json::set(&mut record, "expiresAt", expires_at);
    } else {
        let plan = {
            let plan = json::text(child, "plan");
            if plan.is_empty() {
                "free".to_owned()
            } else {
                plan
            }
        };
        let plan_type = {
            let value = json::text(child, "planType");
            if value.is_empty() {
                plan.clone()
            } else {
                value
            }
        };
        let expires_at = child
            .get("expiresAt")
            .filter(|value| json::truthy(value))
            .cloned()
            .unwrap_or(Value::Null);
        json::set(
            &mut record,
            "accessToken",
            json!(json::text(child, "accessToken")),
        );
        json::set(
            &mut record,
            "refreshToken",
            json!(json::text(child, "refreshToken")),
        );
        json::set(&mut record, "idToken", json!(json::text(child, "idToken")));
        json::set(
            &mut record,
            "clientId",
            json!(json::text(child, "clientId")),
        );
        json::set(
            &mut record,
            "chatgptUserId",
            json!(json::text(child, "chatgptUserId")),
        );
        json::set(&mut record, "accountId", json!(fallback_account_id));
        json::set(&mut record, "plan", json!(plan));
        json::set(&mut record, "planType", json!(plan_type));
        json::set(&mut record, "tokenScope", json!("free"));
        json::set(&mut record, "expiresAt", expires_at);
    }
    json::set(
        &mut record,
        "status",
        child.get("status").cloned().unwrap_or(Value::Null),
    );
    json::set(
        &mut record,
        "banStatus",
        child.get("banStatus").cloned().unwrap_or(Value::Null),
    );
    record
}

fn is_jwt_char(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '_' | '-')
}

fn is_broad_token_char(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '+' | '/' | '_' | '=' | '-')
}

fn take_run(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    predicate: fn(char) -> bool,
) -> String {
    let mut run = String::new();
    while let Some(character) = chars.next_if(|character| predicate(*character)) {
        run.push(character);
    }
    run
}

fn replace_token_runs(
    value: &str,
    predicate: fn(char) -> bool,
    minimum: usize,
    keep_three_part: bool,
) -> String {
    let mut output = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(character) = chars.next() {
        if !predicate(character) {
            output.push(character);
            continue;
        }
        let mut first = String::new();
        first.push(character);
        first.push_str(&take_run(&mut chars, predicate));
        if keep_three_part && first.len() >= minimum && chars.peek() == Some(&'.') {
            let mut probe = chars.clone();
            let _ = probe.next();
            let second = take_run(&mut probe, predicate);
            if second.len() >= minimum && probe.next_if_eq(&'.').is_some() {
                let third = take_run(&mut probe, predicate);
                if third.len() >= minimum {
                    output.push_str("<token>");
                    chars = probe;
                    continue;
                }
            }
        }
        if !keep_three_part && first.len() >= minimum {
            output.push_str("<token>");
        } else {
            output.push_str(&first);
        }
    }
    output
}

pub(crate) fn redact_message(value: &str) -> String {
    let collapsed = value.split_whitespace().collect::<Vec<_>>().join(" ");
    let jwt = replace_token_runs(&collapsed, is_jwt_char, 20, true);
    let tokens = replace_token_runs(&jwt, is_broad_token_char, 40, false);
    tokens.chars().take(300).collect()
}

struct PushOutcome {
    success: bool,
    account_id: Option<String>,
    failure: Value,
}

fn plugin_failure(payload: &Value) -> PushOutcome {
    let plugin_code = json::text(payload, "code").to_lowercase();
    let message = {
        let message = redact_message(&json::text(payload, "message"));
        if message.is_empty() {
            if plugin_code.is_empty() {
                "新建网关账号未完成".to_owned()
            } else {
                plugin_code.clone()
            }
        } else {
            message
        }
    };
    let (code, retryable, stop_batch) = match plugin_code.as_str() {
        "exists" => ("exists_active", false, false),
        "capacity" => ("capacity", false, true),
        "pool" => ("upstream", true, false),
        "unresolved" => ("submission_unresolved", false, false),
        "validation" => ("validation", false, false),
        "import_rejected" | "plan_unsupported" => ("failed", false, false),
        _ => ("failed", false, false),
    };
    let mut failure = json!({
        "code": code,
        "message": message,
        "retryable": retryable,
        "stopBatch": stop_batch,
        "pluginCode": plugin_code,
    });
    if let Some(account_id) = payload
        .get("accountId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        json::set(&mut failure, "accountId", json!(account_id));
    }
    PushOutcome {
        success: false,
        account_id: None,
        failure,
    }
}

fn classify_push_reply(payload: &Value) -> PushOutcome {
    let status = json::text(payload, "status").to_lowercase();
    if status == "succeeded" {
        if let Some(account_id) = payload
            .get("accountId")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            return PushOutcome {
                success: true,
                account_id: Some(account_id.to_owned()),
                failure: json!({
                    "code": "succeeded",
                    "message": "",
                    "retryable": false,
                    "stopBatch": false,
                }),
            };
        }
        return PushOutcome {
            success: false,
            account_id: None,
            failure: json!({
                "code": "submission_unresolved",
                "message": "新建网关账号的回复缺少成功状态或账号标识",
                "retryable": false,
                "stopBatch": false,
            }),
        };
    }
    if status == "failed" {
        return plugin_failure(payload);
    }
    PushOutcome {
        success: false,
        account_id: None,
        failure: json!({
            "code": "submission_unresolved",
            "message": "新建网关账号的回复状态无效",
            "retryable": false,
            "stopBatch": false,
        }),
    }
}

fn classify_push_fault(error: &Fault) -> PushOutcome {
    let status = error.http_status;
    let (code, stop_batch) =
        if matches!(status, Some(401 | 403)) || error.code == ErrorCode::PermissionDenied {
            ("auth", true)
        } else if status.is_some_and(|status| (300..400).contains(&status)) {
            ("redirect_refused", false)
        } else if status.is_some_and(|status| matches!(status, 400 | 404 | 405 | 415 | 422)) {
            ("validation", false)
        } else if error.send_state != SendState::NotSent {
            ("submission_unresolved", false)
        } else if error.code == ErrorCode::Capacity {
            ("capacity", true)
        } else if matches!(
            error.code,
            ErrorCode::Timeout
                | ErrorCode::Uncertain
                | ErrorCode::Conflict
                | ErrorCode::Upstream
                | ErrorCode::Fault
        ) || status
            .is_some_and(|status| matches!(status, 408 | 409 | 425 | 429) || status >= 500)
        {
            ("submission_unresolved", false)
        } else if matches!(error.code, ErrorCode::InvalidInput) {
            ("validation", false)
        } else if error.code == ErrorCode::Cancelled {
            ("cancelled", false)
        } else {
            ("failed", false)
        };
    let message = {
        let message = redact_message(&error.message);
        if message.is_empty() {
            "新建网关账号调用失败".to_owned()
        } else {
            message
        }
    };
    PushOutcome {
        success: false,
        account_id: None,
        failure: json!({
            "code": code,
            "message": message,
            "retryable": false,
            "stopBatch": stop_batch,
        }),
    }
}

async fn push_with_retry(ctx: &Ctx, payload: &Value) -> PushOutcome {
    for attempt in 0..4_u8 {
        let outcome = match ctx.pusher.push(payload.clone()).await {
            Ok(reply) => classify_push_reply(&reply),
            Err(error) => classify_push_fault(&error),
        };
        let retryable = outcome.failure.get("retryable").and_then(Value::as_bool) == Some(true);
        if outcome.success || !retryable || attempt == 3 {
            return outcome;
        }
        let delay = match attempt {
            0 => 5,
            1 => 15,
            _ => 30,
        };
        tokio::time::sleep(Duration::from_secs(delay)).await;
    }
    PushOutcome {
        success: false,
        account_id: None,
        failure: json!({
            "code": "failed",
            "message": "新建网关账号重试次数已用尽",
            "retryable": false,
            "stopBatch": false,
        }),
    }
}

/// 新建网关账号的失败码明确表示网关没有拿走 RT（未建账号或未开始导入）时可以撤销交接记录；
/// 不确定是否已到达网关的失败必须保留，避免本地复用可能已被网关轮换的 RT
fn push_failure_releases_handoff(code: &str) -> bool {
    matches!(
        code,
        "validation" | "capacity" | "upstream" | "exists_active"
    )
}

fn readback_issues(
    detail: &Value,
    identity: &Value,
    settings: &Value,
    scope: &str,
    workspace_id: &str,
) -> Vec<String> {
    let mut issues = Vec::new();
    let account_id = {
        let account_id = json::text(detail, "accountId");
        if account_id.is_empty() {
            json::text(detail, "upstreamAccountId")
        } else {
            account_id
        }
    };
    if !workspace_id.trim().is_empty() && account_id.trim() != workspace_id.trim() {
        issues.push("workspace".to_owned());
    }
    let user_id = {
        let user_id = json::text(detail, "userId");
        if user_id.is_empty() {
            json::text(detail, "upstreamUserId")
        } else {
            user_id
        }
    };
    let detail_identity = rs_record_identity(&json!({
        "email": json::text(detail, "email"),
        "accessToken": "",
        "accountId": account_id,
        "chatgptUserId": user_id,
    }));
    let detail_email = json::text(&detail_identity, "email");
    if !detail_email.is_empty() && detail_email != json::text(identity, "email") {
        issues.push("email".to_owned());
    }
    let requested_enabled = settings.get("enabled").and_then(Value::as_bool);
    if detail.get("enabled").and_then(Value::as_bool) != requested_enabled {
        issues.push("enabled".to_owned());
    }
    if detail.get("hasRefreshToken").and_then(Value::as_bool) != Some(true) {
        issues.push("refresh_token".to_owned());
    }
    if !detail
        .get("outboundProxyEndpoint")
        .is_some_and(json::truthy)
    {
        issues.push("fixed_proxy".to_owned());
    }
    let plan = json::text(detail, "planType").trim().to_lowercase();
    if scope == RS_TEAM_SCOPE && !gateway::team_plan(&plan) {
        issues.push("plan".to_owned());
    }
    let plan_override = matches!(
        plan.as_str(),
        "pro" | "prolite" | "self_serve_business_prolite"
    );
    if !plan_override {
        let actual_groups = json::arr(detail, "groups")
            .iter()
            .map(|group| json::text(group, "id"))
            .collect::<HashSet<_>>();
        if json::arr(settings, "groupIds")
            .iter()
            .map(json::text_of)
            .any(|group_id| !actual_groups.contains(&group_id))
        {
            issues.push("groups".to_owned());
        }
        if !numbers_equal(
            detail.get("concurrencyLimit"),
            settings.get("concurrencyLimit"),
        ) {
            issues.push("concurrency".to_owned());
        }
        if !numbers_equal(detail.get("weight"), settings.get("weight")) {
            issues.push("weight".to_owned());
        }
    }
    issues
}

fn numbers_equal(left: Option<&Value>, right: Option<&Value>) -> bool {
    match (left.and_then(json::num_of), right.and_then(json::num_of)) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

/// 新建一个网关账号：本地持有这个账号的 RT（Free 或 Team 工作区），按 `settings` 写入分组、并发、权重与启用状态，
/// 备注写入登录资料。同邮箱已有网关账号时不新建，返回 `code = exists` 与已有账号 ID。
/// 交出去的 RT 记入交接记录，本地之后不再用它刷新
pub(crate) async fn create_gateway_account(
    ctx: &Ctx,
    st: &mut State,
    record: &Value,
    settings: &Value,
    scope: &str,
    workspace_id: &str,
) -> Value {
    let validation = validate_rs_candidate(
        record,
        &json!({
            "scope": scope,
            "workspaceId": workspace_id,
            "ownerEmails": json::at(settings, "ownerEmails").clone(),
        }),
    );
    if !json::ok(&validation) {
        let reason = json::text(&validation, "reason");
        return json::fail(409, &reason, &format!("账号不能写入网关：{reason}"));
    }
    let identity = json::at(&validation, "identity").clone();
    let email = json::text(&identity, "email");
    let existing = match load_accounts_by_email(ctx, &email).await {
        Ok(accounts) => accounts,
        Err((code, message)) => return json::fail(502, &code, &redact_message(&message)),
    };
    if let Some(account) = existing.first() {
        let mut result = json::fail(409, "exists", "网关里已有同邮箱账号，未新建");
        json::set(&mut result, "accountId", json!(json::text(account, "id")));
        return result;
    }
    let mut import_settings = settings.clone();
    json::del(&mut import_settings, "ownerEmails");
    let notes = rs_credential_notes(record);
    if !notes.is_empty() {
        json::set(&mut import_settings, "notes", json!(notes));
    }
    let item = build_rs_import_item(record, &import_settings);
    if item.get("ok").and_then(Value::as_bool) == Some(false) {
        return item;
    }
    remember_rs_handoff(
        st,
        &json::text(record, "refreshToken"),
        &json!({ "email": email, "workspaceId": json::text(&identity, "accountId") }),
    );
    ctx.checkpoint(st).await;
    let payload = json!({ "submissionId": json::new_id(), "item": item });
    let outcome = push_with_retry(ctx, &payload).await;
    if !outcome.success {
        let raw_code = json::text(&outcome.failure, "code");
        let code = if raw_code.is_empty() {
            "failed".to_owned()
        } else {
            raw_code
        };
        if push_failure_releases_handoff(&code) {
            forget_rs_handoff(st, &json::text(record, "refreshToken"));
            ctx.checkpoint(st).await;
        }
        let mut result = json::fail(502, &code, &json::text(&outcome.failure, "message"));
        if let Some(account_id) = outcome
            .failure
            .get("accountId")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            json::set(&mut result, "accountId", json!(account_id));
        }
        return result;
    }
    let Some(account_id) = outcome.account_id else {
        return json::fail(
            502,
            "rs_import_account_missing",
            "网关导入成功的回复没有账号标识",
        );
    };
    let detail = match load_account_detail(ctx, &account_id).await {
        Ok(detail) => detail,
        Err((code, message)) => {
            let mut result = json::fail(502, &code, &redact_message(&message));
            json::set(&mut result, "accountId", json!(account_id));
            return result;
        }
    };
    let issues = readback_issues(&detail, &identity, &import_settings, scope, workspace_id);
    if !issues.is_empty() {
        let mut result = json::fail(
            502,
            "verify_mismatch",
            &format!("网关账号读回核对不一致：{}", issues.join(", ")),
        );
        json::set(&mut result, "accountId", json!(account_id));
        return result;
    }
    json!({ "ok": true, "status": 200, "accountId": account_id, "account": detail })
}

pub(crate) fn rt_fingerprint(token: &str) -> String {
    let token = token.trim();
    if token.is_empty() {
        return String::new();
    }
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    let digest = hasher.finalize();
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        for nibble in [byte >> 4, byte & 0x0f] {
            output.push(char::from_digit(u32::from(nibble), 16).unwrap_or('0'));
        }
    }
    output
}

pub(crate) fn rs_credential_notes(record: &Value) -> String {
    let email = json::text(record, "email");
    let password = json::text(record, "password");
    let mut totp = json::text(record, "totp");
    if totp.is_empty() {
        totp = json::text(record, "secret");
    }
    if email.is_empty() || password.is_empty() || totp.is_empty() {
        return String::new();
    }
    for value in [&email, &password, &totp] {
        if value.contains("----") || value.chars().any(char::is_control) {
            return String::new();
        }
    }
    let notes = format!("{email}----{password}----{totp}");
    if notes.chars().count() <= 2_000 {
        notes
    } else {
        String::new()
    }
}

pub(crate) fn rs_record_identity(_record: &Value) -> Value {
    let record = _record;
    let claims = upstream::decode_jwt_payload(&json::text(record, "accessToken"));
    let profile = json::at(&claims, "https://api.openai.com/profile");
    let first_text = |values: [String; 3]| {
        values
            .into_iter()
            .find(|value| !value.is_empty())
            .unwrap_or_default()
    };
    let email = first_text([
        json::text(record, "email"),
        json::text(&claims, "email"),
        json::text(profile, "email"),
    ])
    .to_lowercase();
    let user_id = first_text([
        json::text(record, "chatgptUserId"),
        json::text(&claims, "chatgpt_user_id"),
        json::text(&claims, "sub"),
    ]);
    let account_id = first_text([
        json::text(record, "accountId"),
        json::text(&claims, "chatgpt_account_id"),
        json::text(&claims, "account_id"),
    ]);
    let plan_type = first_text([
        json::text(record, "planType"),
        json::text(record, "plan"),
        json::text(&claims, "plan_type"),
    ]);
    json!({
        "email": email,
        "userId": user_id,
        "accountId": account_id,
        "planType": plan_type,
    })
}

fn first_nonempty(values: impl IntoIterator<Item = String>) -> String {
    values
        .into_iter()
        .find(|value| !value.trim().is_empty())
        .unwrap_or_default()
}

pub(crate) fn validate_rs_candidate(record: &Value, options: &Value) -> Value {
    let scope = if json::text(options, "scope") == RS_TEAM_SCOPE {
        RS_TEAM_SCOPE
    } else {
        RS_FREE_SCOPE
    };
    let identity = rs_record_identity(record);
    let email = json::text(&identity, "email");
    let owner_emails = json::arr(options, "ownerEmails")
        .iter()
        .map(json::text_of)
        .map(|value| value.trim().to_lowercase())
        .collect::<HashSet<_>>();
    let failed = |reason: &str| {
        json!({
            "ok": false,
            "reason": reason,
            "identity": identity.clone(),
        })
    };
    if email.is_empty() {
        return failed("email_required");
    }
    if owner_emails.contains(&email) {
        return failed("team_owner_excluded");
    }
    if record.get("banned").is_some_and(json::truthy)
        || json::text(record, "banStatus") == "banned"
        || json::text(record, "status") == "banned"
    {
        return failed("banned");
    }
    if json::text(record, "refreshToken").is_empty() {
        return failed("refresh_token_required");
    }
    let identity_account_id = json::text(&identity, "accountId");
    if scope == RS_TEAM_SCOPE {
        let workspace_id = json::text(options, "workspaceId");
        if !workspace_id.is_empty()
            && !identity_account_id.is_empty()
            && identity_account_id != workspace_id
        {
            return failed("workspace_mismatch");
        }
    } else if json::text(record, "tokenScope") == RS_TEAM_SCOPE {
        return failed("plan_mismatch");
    }
    let expires_at = json::parse_ms(&json::text(record, "expiresAt"));
    json!({
        "ok": true,
        "reason": "",
        "identity": identity,
        "accessTokenExpired": expires_at.is_some_and(|time| time <= json::now_ms()),
    })
}

pub(crate) fn build_rs_credentials(record: &Value) -> Value {
    let identity = rs_record_identity(record);
    let id_claims = upstream::decode_jwt_payload(&json::text(record, "idToken"));
    let id_account = first_nonempty([
        json::text(&id_claims, "chatgpt_account_id"),
        json::text(&id_claims, "account_id"),
    ]);
    let account_id = json::text(&identity, "accountId");
    let mut credentials = json!({
        "access_token": json::text(record, "accessToken"),
        "refresh_token": json::text(record, "refreshToken"),
        "chatgpt_account_id": account_id,
        "chatgpt_user_id": json::text(&identity, "userId"),
        "plan_type": json::text(&identity, "planType"),
    });
    let id_token = json::text(record, "idToken");
    if !id_token.is_empty()
        && (id_account.is_empty() || account_id.is_empty() || id_account == account_id)
    {
        json::set(&mut credentials, "id_token", json!(id_token));
    }
    if let Some(object) = credentials.as_object_mut() {
        object.retain(|_, value| match value {
            Value::String(text) => !text.is_empty(),
            Value::Null => false,
            _ => true,
        });
    }
    credentials
}

pub(crate) fn build_rs_import_item(record: &Value, settings: &Value) -> Value {
    let identity = rs_record_identity(record);
    let email = json::text(&identity, "email");
    let name = if email.is_empty() {
        let name = json::text(record, "name");
        if name.is_empty() {
            "OpenAI Account".to_owned()
        } else {
            name
        }
    } else {
        email.clone()
    };
    let group_source = settings.get("groupIds").unwrap_or(&Value::Null);
    let group_ids = match normalize_group_ids(group_source) {
        Ok(groups) => groups,
        Err(error) => return json::fail(400, error.code(), error.message()),
    };
    let concurrency_limit = clamp_integer(settings.get("concurrencyLimit"), 3, 1, 100);
    let weight = clamp_integer(settings.get("weight"), 1, 1, 100);
    let enabled = settings.get("enabled") != Some(&Value::Bool(false));
    let mut item_settings = json!({
        "enabled": enabled,
        "concurrencyLimit": concurrency_limit,
        "weight": weight,
        "groupIds": group_ids,
    });
    let notes = json::text(settings, "notes");
    if !notes.is_empty() {
        json::set(&mut item_settings, "notes", json!(notes));
    }
    json!({
        "provider": "openai",
        "settings": item_settings,
        "data": {
            "accounts": [{
                "name": name,
                "email": email,
                "platform": "openai",
                "type": "oauth",
                "credentials": build_rs_credentials(record),
            }],
        },
    })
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
    fn push_failures_that_prove_no_handoff_release_the_token() {
        for code in ["validation", "capacity", "upstream", "exists_active"] {
            assert!(push_failure_releases_handoff(code), "{code}");
        }
        for code in [
            "submission_unresolved",
            "failed",
            "auth",
            "redirect_refused",
            "cancelled",
            "",
        ] {
            assert!(!push_failure_releases_handoff(code), "{code}");
        }
    }

    #[test]
    fn plugin_pool_failure_maps_to_revoked_upstream_failure() {
        let outcome = plugin_failure(&json!({
            "status": "failed",
            "code": "pool",
            "message": "没有可用固定出口",
        }));
        let code = json::text(&outcome.failure, "code");
        assert_eq!(code, "upstream");
        assert!(push_failure_releases_handoff(&code));
    }

    #[test]
    fn forgotten_handoff_only_removes_the_target_token() {
        let mut st = State::for_test(json!({}), Vec::new(), Vec::new());
        remember_rs_handoff(
            &mut st,
            "rt-one",
            &json!({ "email": "a@b.c", "workspaceId": "ws-one" }),
        );
        remember_rs_handoff(
            &mut st,
            "rt-two",
            &json!({ "email": "c@d.e", "workspaceId": "ws-two" }),
        );
        assert!(refresh_token_handed_to_rs(&st, "rt-one"));
        assert!(refresh_token_handed_to_rs(&st, "rt-two"));

        forget_rs_handoff(&mut st, "rt-one");
        assert!(!refresh_token_handed_to_rs(&st, "rt-one"));
        assert!(refresh_token_handed_to_rs(&st, "rt-two"));
        let second = rt_fingerprint("rt-two");
        let handoffs = json::at(&st.meta, "rsTokenHandoffs");
        assert_eq!(
            json::at(handoffs, &second)
                .get("email")
                .and_then(Value::as_str),
            Some("c@d.e")
        );

        forget_rs_handoff(&mut st, "rt-missing");
        forget_rs_handoff(&mut st, "");
        assert!(refresh_token_handed_to_rs(&st, "rt-two"));
    }

    fn detail(account_id: &str, plan: &str) -> Value {
        json!({
            "email": "member@example.com",
            "accountId": account_id,
            "planType": plan,
            "enabled": true,
            "hasRefreshToken": true,
            "outboundProxyEndpoint": "socks5://127.0.0.1:1080",
            "groups": [{ "id": "grp_member", "name": "GPT Pro" }],
            "concurrencyLimit": 5,
            "weight": 1,
        })
    }

    fn readback_settings() -> Value {
        json!({
            "enabled": true,
            "groupIds": ["grp_member"],
            "concurrencyLimit": 5,
            "weight": 1,
        })
    }

    fn readback_identity() -> Value {
        json!({ "email": "member@example.com" })
    }

    #[test]
    fn readback_checks_workspace_only_when_given() {
        assert!(
            readback_issues(
                &detail("ws-team", "team"),
                &readback_identity(),
                &readback_settings(),
                "team",
                "ws-team"
            )
            .is_empty()
        );
        assert_eq!(
            readback_issues(
                &detail("ws-other", "team"),
                &readback_identity(),
                &readback_settings(),
                "team",
                "ws-team"
            ),
            vec!["workspace".to_owned()]
        );
        let upstream_fallback = json!({
            "email": "member@example.com",
            "upstreamAccountId": "ws-team",
            "planType": "team",
            "enabled": true,
            "hasRefreshToken": true,
            "outboundProxyEndpoint": "socks5://127.0.0.1:1080",
            "groups": [{ "id": "grp_member" }],
            "concurrencyLimit": 5,
            "weight": 1,
        });
        assert!(
            readback_issues(
                &upstream_fallback,
                &readback_identity(),
                &readback_settings(),
                "team",
                "ws-team"
            )
            .is_empty()
        );
        assert!(
            readback_issues(
                &detail("ws-other", "team"),
                &readback_identity(),
                &readback_settings(),
                "team",
                ""
            )
            .is_empty()
        );
    }

    #[test]
    fn readback_requires_team_plan_for_team_scope() {
        for plan in [
            "team",
            "business",
            "Self_serve_Business",
            "enterprise",
            "edu",
        ] {
            let issues = readback_issues(
                &detail("ws-team", plan),
                &readback_identity(),
                &readback_settings(),
                "team",
                "ws-team",
            );
            assert!(!issues.contains(&"plan".to_owned()), "{plan}: {issues:?}");
        }
        for plan in ["free", "pro", "plus", ""] {
            let issues = readback_issues(
                &detail("ws-team", plan),
                &readback_identity(),
                &readback_settings(),
                "team",
                "ws-team",
            );
            assert!(issues.contains(&"plan".to_owned()), "{plan}: {issues:?}");
        }
        let free_issues = readback_issues(
            &detail("ws-personal", "free"),
            &readback_identity(),
            &readback_settings(),
            "free",
            "",
        );
        assert!(!free_issues.contains(&"plan".to_owned()), "{free_issues:?}");
    }
}
