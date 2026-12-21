//! 子号 Free 与 Team 凭据的获取、续期、切换空间与完整登录入口
//!
//! 对应原 `server/index.mjs`：
//! - 3799-3803 `setChildLoginState` -> `set_child_login_state`
//! - 3805-3810 `freeTokenNeedsRefresh` -> `free_token_needs_refresh`
//! - 3812-3820 `setChildFreeAuthReady` -> `set_child_free_auth_ready`
//! - 3822-3834 `repairStaleTeamJoinLoginState` -> `repair_stale_team_join_login_state`
//! - 3836-3843 `freeAuthRetryBackoffActive` -> `free_auth_retry_backoff_active`
//! - 3845-3850 `freeAuthRequiresManualInput` -> `free_auth_requires_manual_input`
//! - 3852-3862 `ensureChildFreeAuth` -> `ensure_child_free_auth`
//! - 3864-3880 `applyRefreshedChildToken` -> `apply_refreshed_child_token`
//! - 3882-3919 `applyLoggedInChildToken` -> `apply_logged_in_child_token`
//! - 3921-3932 `acquireChildAuth` -> `acquire_child_auth`
//! - 3934-4078 `acquireChildAuthInternal` -> `begin_child_auth_internal` + `finish_child_login`
//! - 4080-4235 `acquireTeamAuth` -> `acquire_team_auth`
//! - 4237-4239 `hasTeamLoginCredentials` -> `has_team_login_credentials`
//! - 4241-4243 `teamAuthRetryBackoffMs` -> `team_auth_retry_backoff_ms`
//! - 4245-4251 `activeTeamAuthBackoff` -> `active_team_auth_backoff`
//! - 4253-4257 `acquireTeamJson` -> `acquire_team_json`
//! - 4268-4336 `renewUnauthorizedTeamToken` -> `renew_unauthorized_team_token`
//! - 6533-6584 `switchWorkspace` -> `switch_workspace`
//! - 6586-6626 `switchWorkspaceWithFreeRecovery` -> `switch_workspace_with_free_recovery`
//! - 登录入口 `protocol_login`：替代 `openai-login.mjs` 的 `loginFreeAccount`
//!
//! 对象级助手直接接收调用方手里的 `&Value` / `&mut Value`：
//! `set_child_login_state`、`free_token_needs_refresh`、`set_child_free_auth_ready`、
//! `free_auth_retry_backoff_active`、`free_auth_requires_manual_input`、
//! `apply_refreshed_child_token`、`apply_logged_in_child_token`、
//! `has_team_login_credentials`、`active_team_auth_backoff`。

use std::time::Duration;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;
use uuid::Uuid;

use crate::{
    core::{Ctx, State},
    json::{self},
    managers, model, rs, sync, upstream,
};

const REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
const AUTH_BASE_URL: &str = "https://auth.openai.com";
const PROTOCOL_TIMEOUT: Duration = Duration::from_secs(300);
const FREE_AUTH_RETRY_BACKOFF_MS: i64 = 300_000;
const TEAM_AUTH_RETRY_BACKOFF_MS: i64 = 300_000;
const TEAM_AUTH_RETRY_MAX_BACKOFF_MS: i64 = 6 * 60 * 60 * 1000;
/// 可重试的失败连续达到这个次数后不再自动重登
const TEAM_AUTH_RETRY_LIMIT: i64 = 5;
/// 自动重登得到这些结果时重试也不会成功，停止自动重登并等待人工处理
const TEAM_AUTH_TERMINAL_CODES: [&str; 13] = [
    "account_banned",
    "credentials_required",
    "totp_required",
    "totp_invalid",
    "password_invalid",
    "email_otp_required",
    "phone_verification_required",
    "protocol_verification_required",
    "fallback_identity",
    "workspace_required",
    "team_workspace_missing",
    "team_workspace_mismatch",
    "team_workspace_selection_required",
];
const TOKEN_REFRESH_SKEW_MS: i64 = 30_000;

struct FailureShape<'a> {
    status: u16,
    code: &'a str,
    message: &'a str,
    stage: &'a str,
    browser: bool,
    needs_input: bool,
    workspaces: Vec<Value>,
    banned: bool,
    auth_url: &'a str,
}

fn failure(shape: FailureShape<'_>) -> Value {
    json!({
        "ok": false,
        "status": shape.status,
        "code": shape.code,
        "message": shape.message,
        "stage": shape.stage,
        "browserRequired": shape.browser,
        "needsInput": shape.needs_input,
        "workspaces": shape.workspaces,
        "banned": shape.banned,
        "authUrl": nullable_text(shape.auth_url),
    })
}

fn nullable_text(value: &str) -> Value {
    if value.is_empty() {
        Value::Null
    } else {
        json!(value)
    }
}

fn first_text(value: &Value, keys: &[&str]) -> String {
    for key in keys {
        let found = json::text(value, key);
        if !found.is_empty() {
            return found;
        }
    }
    String::new()
}

fn result_status(result: &Value, fallback: u16) -> u16 {
    let status = json::status(result);
    if status == 0 { fallback } else { status }
}

fn public_child_of(st: &State, child_id: &str, team_id: Option<&str>) -> Value {
    st.child(child_id)
        .map(|child| model::public_child(child, team_id))
        .unwrap_or(Value::Null)
}

fn fill_missing_text(target: &mut Value, key: &str, value: &str) {
    if !json::truthy(json::at(target, key)) && !value.is_empty() {
        json::set(target, key, json!(value));
    }
}

fn merged_claims(access_token: &str, id_token: &str) -> Value {
    let mut claims = if access_token.is_empty() {
        json!({})
    } else {
        upstream::access_token_claims(access_token)
    };
    if !claims.is_object() {
        claims = json!({});
    }
    if id_token.is_empty() {
        return claims;
    }
    let identity = upstream::decode_jwt_payload(id_token);
    let scoped = json::at(&identity, "https://api.openai.com/auth");
    let auth = if scoped.is_object() {
        scoped.clone()
    } else {
        json::at(&identity, "auth").clone()
    };
    fill_missing_text(&mut claims, "email", &json::text(&identity, "email"));
    let mut value = first_text(&auth, &["chatgpt_account_id"]);
    if value.is_empty() {
        value = json::text(&identity, "chatgpt_account_id");
    }
    fill_missing_text(&mut claims, "accountId", &value);
    let mut value = first_text(&auth, &["chatgpt_user_id"]);
    if value.is_empty() {
        value = json::text(&identity, "chatgpt_user_id");
    }
    if value.is_empty() {
        value = json::text(&identity, "sub");
    }
    fill_missing_text(&mut claims, "userId", &value);
    let mut value = first_text(&auth, &["chatgpt_plan_type"]);
    if value.is_empty() {
        value = json::text(&identity, "chatgpt_plan_type");
    }
    fill_missing_text(&mut claims, "planType", &value);
    if json::text(&claims, "expiresAt").is_empty()
        && let Some(seconds) = json::int(&identity, "exp")
    {
        json::set(
            &mut claims,
            "expiresAt",
            json!(json::iso_from_ms(seconds.saturating_mul(1000))),
        );
    }
    claims
}

fn claims_from_result(result: &Value) -> Value {
    let claims = json::at(result, "claims");
    if claims.is_object() {
        return claims.clone();
    }
    merged_claims(
        &field_text(result, &["accessToken", "access_token"]),
        &field_text(result, &["idToken", "id_token"]),
    )
}

fn field_text(value: &Value, keys: &[&str]) -> String {
    first_text(value, keys)
}

fn valid_workspace_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn workspace_list(output: &Value) -> Vec<Value> {
    let items = json::arr(output, "workspaces");
    if items.len() > 30 {
        return Vec::new();
    }
    let mut seen: Vec<String> = Vec::new();
    let mut result = Vec::new();
    for item in items {
        let id = json::text(item, "id");
        if !valid_workspace_id(&id) || seen.contains(&id) {
            return Vec::new();
        }
        seen.push(id.clone());
        result.push(workspace_choice(&id));
    }
    result
}

fn workspace_choice(id: &str) -> Value {
    json!({ "id": id })
}

fn is_team_plan(plan: &str) -> bool {
    matches!(
        plan.trim().to_ascii_lowercase().as_str(),
        "team" | "business" | "enterprise" | "education" | "edu" | "self_serve_business_prolite"
    )
}

fn normalize_role(role: &str) -> String {
    let lower = role.to_lowercase();
    let mut result = String::new();
    let mut separator = false;
    for character in lower.chars() {
        if character == '_' || character.is_whitespace() {
            if !separator {
                result.push('-');
                separator = true;
            }
        } else {
            result.push(character);
            separator = false;
        }
    }
    result
}

fn normalize_totp_secret(secret: &str) -> String {
    let compact = secret
        .chars()
        .filter(|character| !character.is_whitespace() && *character != '-')
        .collect::<String>();
    compact.trim_end_matches('=').to_uppercase()
}

pub(crate) fn set_child_login_state(child: &mut Value, status: &str, message: &str) {
    json::set(child, "loginStatus", json!(status));
    json::set(child, "loginMessage", json!(message));
    json::set(child, "loginAttemptedAt", json!(json::now_iso()));
}

pub(crate) fn free_token_needs_refresh(child: &Value, skew_ms: i64) -> bool {
    let access_token = json::text(child, "accessToken");
    if access_token.is_empty() || json::truthy(json::at(child, "freeAccessTokenRejectedAt")) {
        return true;
    }
    let claims = upstream::access_token_claims(&access_token);
    let claimed = json::text(&claims, "expiresAt");
    let source = if claimed.is_empty() {
        json::text(child, "expiresAt")
    } else {
        claimed
    };
    json::parse_ms(&source).is_some_and(|expires| expires <= json::now_ms().saturating_add(skew_ms))
}

pub(crate) fn set_child_free_auth_ready(child: &mut Value, message: &str) {
    json::set(child, "authSession", Value::Null);
    json::set(child, "loginUrl", Value::Null);
    json::set(child, "loginBrowserRequired", json!(false));
    json::set(child, "loginErrorCode", Value::Null);
    json::set(child, "freeAccessTokenRejectedAt", Value::Null);
    if !sync::child_is_banned(child) {
        let status = if json::truthy(json::at(child, "team")) {
            "active"
        } else {
            "ready"
        };
        json::set(child, "status", json!(status));
    }
    set_child_login_state(child, "ready", message);
}

pub(crate) fn repair_stale_team_join_login_state(st: &mut State) -> usize {
    let mut repaired = 0usize;
    for index in 0..st.children.len() {
        let should_repair = match st.children.get(index) {
            Some(child) => {
                if sync::child_is_banned(child)
                    || json::text(child, "loginStatus") != "login_required"
                    || !json::truthy(json::at(child, "accessToken"))
                {
                    false
                } else {
                    let message = first_text(child, &["loginMessage"]);
                    let nested = json::text(json::at(child, "login"), "message");
                    let text = if message.is_empty() { nested } else { message };
                    text.to_lowercase()
                        .contains("email domain is not eligible to request workspace access")
                }
            }
            None => false,
        };
        if should_repair && let Some(child) = st.children.get_mut(index) {
            set_child_free_auth_ready(child, "Free 凭据仍有效；Team 加入申请曾被邮箱域名策略拒绝");
            repaired = repaired.saturating_add(1);
        }
    }
    if repaired > 0 {
        st.add_history(
            "修复登录状态",
            &format!("{repaired} 个账号仅因 Team 申请域名限制被标记为需要重新登录，已恢复为可用"),
            "success",
            &Value::Null,
        );
    }
    repaired
}

pub(crate) fn free_auth_retry_backoff_active(child: &Value) -> bool {
    if !free_token_needs_refresh(child, TOKEN_REFRESH_SKEW_MS) {
        return false;
    }
    let Some(last_attempt) = json::parse_ms(&json::text(child, "loginAttemptedAt")) else {
        return false;
    };
    let elapsed = json::now_ms().saturating_sub(last_attempt);
    elapsed < FREE_AUTH_RETRY_BACKOFF_MS
        && matches!(
            json::text(child, "loginStatus").as_str(),
            "login_required" | "credentials_required"
        )
}

pub(crate) fn free_auth_requires_manual_input(child: &Value) -> bool {
    if !free_token_needs_refresh(child, TOKEN_REFRESH_SKEW_MS) {
        return false;
    }
    matches!(
        json::text(child, "status").as_str(),
        "login_pending" | "phone_verification_required"
    ) || json::text(child, "loginStatus") == "phone_verification_required"
}

pub(crate) async fn ensure_child_free_auth(
    ctx: &Ctx,
    st: &mut State,
    child_id: &str,
    options: &Value,
) -> Value {
    let step = begin_child_free_auth(ctx, st, child_id, options).await;
    complete_free_auth(ctx, st, child_id, step).await
}

/// `ensure_child_free_auth` 在协议登录之前的部分
pub(crate) async fn begin_child_free_auth(
    ctx: &Ctx,
    st: &mut State,
    child_id: &str,
    options: &Value,
) -> FreeAuthStep {
    // Free 池账号是网关账号：Free 凭据由网关保存和刷新，这里只取用，不在本地刷新或登录
    if let Some(result) = crate::gateway::hydrate_free_token(ctx, st, child_id).await {
        if json::ok(&result) {
            ctx.checkpoint(st).await;
        }
        let mut result = result;
        json::set(&mut result, "child", public_child_of(st, child_id, None));
        return FreeAuthStep::Done(result);
    }
    let Some(child) = st.child(child_id) else {
        return FreeAuthStep::Done(json!({
            "ok": false,
            "status": 404,
            "code": "child_not_found",
            "message": "child_not_found",
        }));
    };
    let force_refresh = json::flag(options, "forceRefresh");
    if !force_refresh && !free_token_needs_refresh(child, TOKEN_REFRESH_SKEW_MS) {
        let dirty = json::text(child, "loginStatus") != "ready"
            || json::truthy(json::at(child, "loginErrorCode"))
            || json::truthy(json::at(child, "loginBrowserRequired"))
            || json::truthy(json::at(child, "authSession"));
        if dirty {
            st.update_child(child_id, |item| {
                set_child_free_auth_ready(item, "已有可用 Free AT");
            });
            ctx.checkpoint(st).await;
        }
        return FreeAuthStep::Done(json!({
            "ok": true,
            "status": 200,
            "source": "access_token",
            "child": public_child_of(st, child_id, None),
        }));
    }
    begin_child_auth_internal(ctx, st, child_id, true, true).await
}

pub(crate) fn apply_refreshed_child_token(child: &mut Value, result: &Value) {
    let claims = claims_from_result(result);
    let access_token = field_text(result, &["accessToken", "access_token"]);
    let refresh_token = field_text(result, &["refreshToken", "refresh_token"]);
    let id_token = field_text(result, &["idToken", "id_token"]);
    let mut expires_at = json::text(&claims, "expiresAt");
    if expires_at.is_empty()
        && let Some(seconds) =
            json::int(result, "expiresIn").or_else(|| json::int(result, "expires_in"))
        && seconds > 0
    {
        expires_at = json::iso_from_ms(json::now_ms().saturating_add(seconds.saturating_mul(1000)));
    }
    json::set(child, "accessToken", json!(access_token));
    if !refresh_token.is_empty() {
        json::set(child, "refreshToken", json!(refresh_token));
    }
    if !id_token.is_empty() {
        json::set(child, "idToken", json!(id_token));
    }
    let client_id = json::text(result, "clientId");
    if !client_id.is_empty() {
        json::set(child, "clientId", json!(client_id));
    }
    let organization_id = json::text(result, "organizationId");
    if !organization_id.is_empty() {
        json::set(child, "organizationId", json!(organization_id));
    }
    let subscription = json::text(result, "subscriptionExpiresAt");
    if !subscription.is_empty() {
        json::set(child, "subscriptionExpiresAt", json!(subscription));
    }
    let account_id = json::text(&claims, "accountId");
    if !account_id.is_empty() {
        json::set(child, "accountId", json!(account_id));
    }
    let user_id = json::text(&claims, "userId");
    if !user_id.is_empty() {
        json::set(child, "chatgptUserId", json!(user_id));
    }
    if !expires_at.is_empty() {
        json::set(child, "expiresAt", json!(expires_at));
    }
    let plan = json::text(&claims, "planType");
    if !plan.is_empty() {
        json::set(child, "plan", json!(plan));
    } else if !json::truthy(json::at(child, "plan")) {
        json::set(child, "plan", json!("待检测"));
    }
    json::set(child, "token", json!(model::preview(&access_token)));
    json::set(child, "authAt", json!(json::now_iso()));
    set_child_free_auth_ready(child, "已通过 refresh token 获取新的 AT");
}

pub(crate) fn apply_logged_in_child_token(child: &mut Value, result: &Value) {
    let claims = claims_from_result(result);
    let access_token = field_text(result, &["accessToken", "access_token"]);
    let refresh_token = field_text(result, &["refreshToken", "refresh_token"]);
    let id_token = field_text(result, &["idToken", "id_token"]);
    json::set(child, "accessToken", json!(access_token));
    if !refresh_token.is_empty() {
        json::set(child, "refreshToken", json!(refresh_token));
    }
    if !id_token.is_empty() {
        json::set(child, "idToken", json!(id_token));
    }
    let client_id = json::text(result, "clientId");
    if !client_id.is_empty() {
        json::set(child, "clientId", json!(client_id));
    }
    let organization_id = json::text(result, "organizationId");
    if !organization_id.is_empty() {
        json::set(child, "organizationId", json!(organization_id));
    }
    let subscription = json::text(result, "subscriptionExpiresAt");
    if !subscription.is_empty() {
        json::set(child, "subscriptionExpiresAt", json!(subscription));
    }
    let account_id = json::text(&claims, "accountId");
    if !account_id.is_empty() {
        json::set(child, "accountId", json!(account_id));
    }
    let user_id = json::text(&claims, "userId");
    if !user_id.is_empty() {
        json::set(child, "chatgptUserId", json!(user_id));
    }
    let expires_at = json::text(&claims, "expiresAt");
    if !expires_at.is_empty() {
        json::set(child, "expiresAt", json!(expires_at));
    }
    let plan = json::text(&claims, "planType");
    if !plan.is_empty() {
        json::set(child, "plan", json!(plan));
    } else if !json::truthy(json::at(child, "plan")) {
        json::set(child, "plan", json!("free"));
    }
    json::set(child, "token", json!(model::preview(&access_token)));
    json::set(child, "authAt", json!(json::now_iso()));
    set_child_free_auth_ready(child, "已完成登录，Free JSON 已生成");
}

/// `ensure_child_free_auth` 在协议登录之前的部分
pub(crate) async fn begin_child_auth(
    ctx: &Ctx,
    st: &mut State,
    child_id: &str,
    options: &Value,
) -> FreeAuthStep {
    if st.child(child_id).is_none() {
        return FreeAuthStep::Done(json!({
            "ok": false,
            "status": 404,
            "message": "child_not_found",
        }));
    }
    let refresh = json::flag(options, "refresh");
    let allow_credential_login = json::flag(options, "allowCredentialLogin");
    begin_child_auth_internal(ctx, st, child_id, refresh, allow_credential_login).await
}

fn refresh_failure_detail(result: &Value) -> String {
    let code = field_text(result, &["code", "errorCode"]);
    if !code.is_empty() {
        return code;
    }
    let status = json::status(result);
    if status == 0 {
        "unknown_error".to_owned()
    } else {
        format!("http_{status}")
    }
}

/// 取 Free 凭据走到一半的状态：要么已经有结论，要么只差一次协议登录
pub(crate) enum FreeAuthStep {
    Done(Value),
    Login { account: Value, email: String },
}

/// 协议登录不碰本地状态，批量任务可以让几个账号同时登录；登录前后的状态读写仍然逐个进行
async fn complete_free_auth(
    ctx: &Ctx,
    st: &mut State,
    child_id: &str,
    step: FreeAuthStep,
) -> Value {
    match step {
        FreeAuthStep::Done(result) => result,
        FreeAuthStep::Login { account, email } => {
            let login = protocol_login(ctx, &account, &Value::Null).await;
            finish_child_login(ctx, st, child_id, &email, &login).await
        }
    }
}

/// 协议登录之前的部分：能直接得出结论就返回结论，否则把登录要用的账号资料交给调用方
async fn begin_child_auth_internal(
    ctx: &Ctx,
    st: &mut State,
    child_id: &str,
    refresh: bool,
    allow_credential_login: bool,
) -> FreeAuthStep {
    let Some(child) = st.child(child_id).cloned() else {
        return FreeAuthStep::Done(json!({
            "ok": false,
            "status": 404,
            "message": "child_not_found",
        }));
    };
    if sync::child_is_banned(&child) {
        let reason = json::text(&child, "banReason");
        return FreeAuthStep::Done(json!({
            "ok": false,
            "status": 409,
            "code": "account_banned",
            "message": if reason.is_empty() { "账号已封禁，不能刷新或重新获取 JSON" } else { &reason },
            "banned": true,
            "child": model::public_child(&child, None),
        }));
    }
    let has_access_token = json::truthy(json::at(&child, "accessToken"));
    let needs_refresh = free_token_needs_refresh(&child, TOKEN_REFRESH_SKEW_MS);
    if has_access_token && !refresh && !needs_refresh {
        st.update_child(child_id, |item| {
            set_child_free_auth_ready(item, "已有可用 Free AT");
        });
        ctx.checkpoint(st).await;
        return FreeAuthStep::Done(json!({
            "ok": true,
            "status": 200,
            "source": "access_token",
            "child": public_child_of(st, child_id, None),
        }));
    }
    let refresh_token = json::text(&child, "refreshToken");
    if !refresh_token.is_empty() && !rs::refresh_token_handed_to_rs(st, &refresh_token) {
        let client_id = json::text(&child, "clientId");
        st.update_child(child_id, |item| {
            set_child_login_state(item, "refreshing", "正在使用 refresh token 更新 AT");
        });
        ctx.checkpoint(st).await;
        let refreshed =
            upstream::refresh_open_ai_access_token(ctx, &refresh_token, &client_id).await;
        if json::ok(&refreshed) {
            let email = json::text(&child, "email");
            st.update_child(child_id, |item| {
                apply_refreshed_child_token(item, &refreshed);
            });
            st.add_history(
                "刷新 Free AT",
                &format!("{email} 已通过 refresh token 更新凭据"),
                "success",
                &Value::Null,
            );
            ctx.checkpoint(st).await;
            return FreeAuthStep::Done(json!({
                "ok": true,
                "status": 200,
                "source": "refresh_token",
                "child": public_child_of(st, child_id, None),
            }));
        }
        let ban_message = upstream::explicit_account_ban_message(&[&refreshed]);
        if !ban_message.is_empty() {
            let evidence = json!({
                "source": "free_refresh_token",
                "status": json::status(&refreshed),
                "code": field_text(&refreshed, &["code", "errorCode"]),
                "message": ban_message,
            });
            sync::mark_child_banned(st, child_id, "", &evidence);
            ctx.checkpoint(st).await;
            return FreeAuthStep::Done(json!({
                "ok": false,
                "status": result_status(&refreshed, 403),
                "code": "account_banned",
                "message": ban_message,
                "banned": true,
                "child": public_child_of(st, child_id, None),
            }));
        }
        let still_valid = st
            .child(child_id)
            .is_some_and(|item| !free_token_needs_refresh(item, TOKEN_REFRESH_SKEW_MS));
        if still_valid {
            let message = format!(
                "RT 刷新失败（{}），现有 Free AT 仍未过期，可继续使用",
                refresh_failure_detail(&refreshed)
            );
            st.update_child(child_id, |item| {
                set_child_free_auth_ready(item, &message);
            });
            ctx.checkpoint(st).await;
            let status = json::status(&refreshed);
            return FreeAuthStep::Done(json!({
                "ok": false,
                "status": if status >= 400 { status } else { 502 },
                "code": "refresh_failed",
                "message": message,
                "accessTokenRetained": true,
                "child": public_child_of(st, child_id, None),
            }));
        }
        st.update_child(child_id, |item| {
            set_child_login_state(
                item,
                "login_required",
                "refresh token 已失效，需要重新登录获取 AT",
            );
            if !sync::child_is_banned(item) {
                json::set(item, "status", json!("login_required"));
            }
        });
        ctx.checkpoint(st).await;
        if !allow_credential_login {
            return FreeAuthStep::Done(json!({
                "ok": false,
                "status": result_status(&refreshed, 502),
                "code": "refresh_failed",
                "message": "refresh token 已失效，需要重新登录",
                "child": public_child_of(st, child_id, None),
            }));
        }
    }
    let Some(child) = st.child(child_id).cloned() else {
        return FreeAuthStep::Done(json!({
            "ok": false,
            "status": 404,
            "message": "child_not_found",
        }));
    };
    if json::truthy(json::at(&child, "accessToken"))
        && !allow_credential_login
        && !free_token_needs_refresh(&child, TOKEN_REFRESH_SKEW_MS)
    {
        st.update_child(child_id, |item| {
            set_child_login_state(item, "ready", "当前账号已有 AT，但没有可用 refresh token");
        });
        ctx.checkpoint(st).await;
        return FreeAuthStep::Done(json!({
            "ok": true,
            "status": 200,
            "source": "access_token",
            "child": public_child_of(st, child_id, None),
        }));
    }
    let email = json::text(&child, "email");
    let password = json::text(&child, "password");
    let totp = json::text(&child, "totp");
    let secret = json::text(&child, "secret");
    if email.is_empty() || password.is_empty() {
        st.update_child(child_id, |item| {
            set_child_login_state(item, "credentials_required", "请先填写邮箱和密码");
        });
        ctx.checkpoint(st).await;
        return FreeAuthStep::Done(json!({
            "ok": false,
            "status": 400,
            "code": "credentials_required",
            "message": "请先填写邮箱和密码",
            "child": public_child_of(st, child_id, None),
        }));
    }
    if totp.is_empty() && secret.is_empty() {
        st.update_child(child_id, |item| {
            set_child_login_state(item, "waiting_code", "Codex OAuth 登录需要现有 2FA Secret");
        });
        ctx.checkpoint(st).await;
        return FreeAuthStep::Done(json!({
            "ok": false,
            "status": 202,
            "code": "totp_required",
            "message": "请先填写账号现有的 2FA Secret",
            "needsInput": true,
            "child": public_child_of(st, child_id, None),
        }));
    }
    st.update_child(child_id, |item| {
        set_child_login_state(
            item,
            "authenticating",
            "正在使用邮箱、密码和 2FA 登录 OpenAI",
        );
        if !sync::child_is_banned(item) {
            json::set(item, "status", json!("login_pending"));
        }
        json::set(item, "loginBrowserRequired", json!(false));
    });
    ctx.checkpoint(st).await;

    let account = json!({
        "email": email,
        "password": password,
        "totp": totp,
        "secret": secret,
        "userId": json::text(&child, "chatgptUserId"),
        "accountId": json::text(&child, "accountId"),
        "planType": if json::text(&child, "planType").is_empty() { json::text(&child, "plan") } else { json::text(&child, "planType") },
        "accessToken": json::text(&child, "accessToken"),
    });
    FreeAuthStep::Login { account, email }
}

/// 协议登录返回之后的部分：写回凭据，或记下登录失败的原因
pub(crate) async fn finish_child_login(
    ctx: &Ctx,
    st: &mut State,
    child_id: &str,
    email: &str,
    login: &Value,
) -> Value {
    if json::ok(login) {
        st.update_child(child_id, |item| {
            json::set(item, "loginErrorCode", Value::Null);
            apply_logged_in_child_token(item, login);
        });
        st.add_history(
            "登录 Free 账号",
            &format!("{email} 已完成 Codex OAuth 并生成 Free JSON"),
            "success",
            &Value::Null,
        );
        ctx.checkpoint(st).await;
        return json!({
            "ok": true,
            "status": 200,
            "code": "ready",
            "source": "email_password_2fa",
            "format": "free-json",
            "partial": false,
            "oauthFallback": Value::Null,
            "sub2api": Value::Null,
            "child": public_child_of(st, child_id, None),
            "exportable": true,
        });
    }
    let raw_code = field_text(login, &["code"]);
    let login_error_code = if raw_code.is_empty() {
        "login_failed".to_owned()
    } else {
        raw_code.clone()
    };
    let ban_message = upstream::explicit_account_ban_message(&[login]);
    let banned = !ban_message.is_empty();
    let phone_required = raw_code == "phone_verification_required";
    let waiting = matches!(
        raw_code.as_str(),
        "email_otp_required" | "email_otp_timeout" | "totp_required" | "totp_invalid"
    );
    let browser_required =
        json::flag(login, "browserRequired") || raw_code == "browser_verification_required";
    let return_code = if banned {
        "account_banned".to_owned()
    } else if !raw_code.is_empty() {
        raw_code
    } else if browser_required {
        "verification_required".to_owned()
    } else {
        login_error_code.clone()
    };
    let login_state = if phone_required {
        "phone_verification_required"
    } else if browser_required {
        "verification_required"
    } else if waiting {
        "waiting_code"
    } else {
        "login_required"
    };
    let child_status = if phone_required {
        "phone_verification_required"
    } else if waiting || browser_required {
        "login_pending"
    } else {
        "login_required"
    };
    let login_message = json::text(login, "message");
    let message = if phone_required {
        "账号需要手机号验证，自动登录已停止，请完成接码后重试".to_owned()
    } else if browser_required {
        "登录需要浏览器验证，请打开授权链接完成验证后重试".to_owned()
    } else if !login_message.is_empty() {
        login_message
    } else if waiting {
        "登录需要验证码，请填写验证码后重试".to_owned()
    } else {
        "登录失败，请检查凭据或稍后重试".to_owned()
    };
    let status = result_status(login, 202);
    let auth_url = json::text(login, "authUrl");
    st.update_child(child_id, |item| {
        json::set(item, "loginErrorCode", json!(login_error_code));
        json::set(item, "loginUrl", nullable_text(&auth_url));
        json::set(item, "loginBrowserRequired", json!(browser_required));
        set_child_login_state(item, login_state, &message);
        if !sync::child_is_banned(item) {
            json::set(item, "status", json!(child_status));
        }
    });
    if banned {
        let evidence = json!({
            "source": "free_oauth_login",
            "status": status,
            "code": login_error_code,
            "message": ban_message,
        });
        sync::mark_child_banned(st, child_id, "", &evidence);
    }
    st.add_history(
        "登录 Free 账号",
        &format!("{email} {message}"),
        "partial",
        &Value::Null,
    );
    ctx.checkpoint(st).await;
    json!({
        "ok": false,
        "status": status,
        "code": return_code,
        "message": if banned { ban_message.as_str() } else { message.as_str() },
        "banned": banned,
        "stage": json::text(login, "stage"),
        "browserRequired": browser_required,
        "needsInput": json::flag(login, "needsInput"),
        "authUrl": nullable_text(&auth_url),
        "child": public_child_of(st, child_id, None),
    })
}

pub(crate) async fn acquire_team_auth(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    child_id: &str,
    options: &Value,
) -> Value {
    let Some(mother) = st.mother(mother_id).cloned() else {
        return json::fail(400, "workspace_id_required", "请先配置目标 Team ID");
    };
    let Some(child) = st.child(child_id).cloned() else {
        return json::fail(400, "workspace_id_required", "请先配置目标 Team ID");
    };
    let workspace_id = json::text(&mother, "accountId");
    if workspace_id.is_empty() {
        return json::fail(400, "workspace_id_required", "请先配置目标 Team ID");
    }
    let mut team_scope = json::text(&mother, "team");
    if team_scope.is_empty() {
        team_scope = workspace_id.clone();
    }
    let team_ref = if team_scope.is_empty() {
        None
    } else {
        Some(team_scope.as_str())
    };
    if sync::child_is_banned(&child) {
        let reason = json::text(&child, "banReason");
        return json!({
            "ok": false,
            "status": 409,
            "code": "account_banned",
            "message": if reason.is_empty() { "账号已封禁，不能生成 Team JSON".to_owned() } else { reason },
            "banned": true,
            "child": model::public_child(&child, team_ref),
        });
    }
    let force = json::flag(options, "force");
    if !force
        && let Some(existing) = managers::workspace_token_for(&child, &workspace_id)
        && json::truthy(json::at(&existing, "accessToken"))
    {
        return json!({
            "ok": true,
            "status": 200,
            "code": "ready",
            "source": "stored_team_token",
            "format": "team-json",
            "tokenScope": "team",
            "child": model::public_child(&child, team_ref),
        });
    }
    let email = json::text(&child, "email");
    let password = json::text(&child, "password");
    let totp = json::text(&child, "totp");
    let secret = json::text(&child, "secret");
    if email.is_empty() || password.is_empty() {
        let message = "Team JSON 生成需要 Free 账号邮箱和密码";
        st.update_child(child_id, |item| {
            record_team_auth_failure(
                item,
                &team_scope,
                "credentials_required",
                message,
                true,
                false,
            );
        });
        return json!({
            "ok": false,
            "status": 400,
            "code": "credentials_required",
            "message": message,
            "terminal": true,
            "child": model::public_child(&child, team_ref),
        });
    }
    if totp.is_empty() && secret.is_empty() {
        let message = "Team JSON 生成需要 Free 账号 2FA Secret";
        st.update_child(child_id, |item| {
            record_team_auth_failure(item, &team_scope, "totp_required", message, true, false);
        });
        return json!({
            "ok": false,
            "status": 202,
            "code": "totp_required",
            "message": message,
            "needsInput": true,
            "terminal": true,
            "child": model::public_child(&child, team_ref),
        });
    }
    let attempted = json::now_iso();
    st.update_child(child_id, |item| {
        if let Some(membership) = model::membership_for_mut(item, &team_scope, true) {
            json::set(membership, "teamAuthAttemptedAt", json!(attempted.clone()));
            json::set(membership, "workspaceTokenStatus", json!("authenticating"));
        }
        json::set(item, "teamLoginAttemptedAt", json!(attempted));
        json::set(item, "teamLoginStatus", json!("authenticating"));
        json::set(
            item,
            "teamLoginMessage",
            json!(format!("正在通过 OAuth 登录并选择 Team {workspace_id}")),
        );
        json::set(item, "teamLoginStatus", json!("authenticating"));
    });
    ctx.checkpoint(st).await;

    let account = json!({
        "email": email,
        "password": password,
        "totp": totp,
        "secret": secret,
        "userId": json::text(&child, "chatgptUserId"),
        "accountId": json::text(&child, "accountId"),
        "planType": if json::text(&child, "planType").is_empty() { json::text(&child, "plan") } else { json::text(&child, "planType") },
        "accessToken": json::text(&child, "accessToken"),
    });
    let login_options = json!({ "workspaceId": workspace_id });
    let login = protocol_login(ctx, &account, &login_options).await;
    let team_label = team_scope.clone();
    if !json::ok(&login) {
        let login_code = field_text(&login, &["code"]);
        let login_code = if login_code.is_empty() {
            "team_login_failed".to_owned()
        } else {
            login_code
        };
        let ban_message = upstream::explicit_account_ban_message(&[&login]);
        let banned = !ban_message.is_empty();
        let workspace_mismatch = login_code == "team_workspace_mismatch";
        let mut stage = if workspace_mismatch {
            "login_required".to_owned()
        } else {
            json::text(&login, "stage")
        };
        if stage.is_empty() {
            stage = "login_required".to_owned();
        }
        let login_message = if workspace_mismatch {
            "OAuth 登录后返回的空间不是目标 Team".to_owned()
        } else {
            json::text(&login, "message")
        };
        let message = if login_message.is_empty() {
            "Team OAuth 登录失败".to_owned()
        } else {
            login_message
        };
        let status = result_status(&login, 202);
        let terminal =
            banned || workspace_mismatch || team_auth_failure_is_terminal(&login_code, &login);
        if banned {
            let evidence = json!({
                "source": "team_oauth_login",
                "status": status,
                "code": login_code,
                "message": ban_message,
            });
            sync::mark_child_banned(st, child_id, mother_id, &evidence);
        }
        let mut recorded = TeamAuthFailure::default();
        st.update_child(child_id, |item| {
            json::set(item, "teamLoginStatus", json!(stage));
            json::set(item, "teamLoginMessage", json!(message));
            recorded =
                record_team_auth_failure(item, &team_scope, &login_code, &message, terminal, true);
        });
        let meta = json!({
            "summary": {
                "team": team_label,
                "childId": child_id,
                "code": login_code,
                "status": status,
            }
        });
        if !workspace_mismatch {
            st.add_history(
                "Team OAuth 登录",
                &format!("{email} 登录 {team_label} 失败：{message}"),
                "partial",
                &meta,
            );
        }
        ctx.checkpoint(st).await;
        let auth_url = json::text(&login, "authUrl");
        let mut response = json!({
            "ok": false,
            "status": status,
            "code": if banned { "account_banned" } else { login_code.as_str() },
            "message": if banned { ban_message.as_str() } else { message.as_str() },
            "banned": banned,
            "stage": stage,
            "needsInput": json::flag(&login, "needsInput"),
            "browserRequired": json::flag(&login, "browserRequired"),
            "authUrl": nullable_text(&auth_url),
            "terminal": recorded.terminal,
            "retryAfter": recorded.retry_after.map_or(Value::Null, |at| json!(at)),
            "child": public_child_of(st, child_id, team_ref),
        });
        if workspace_mismatch {
            json::set(
                &mut response,
                "accountId",
                json::at(&login, "accountId").clone(),
            );
        }
        return response;
    }
    let claims = claims_from_result(&login);
    let claim_account = json::text(&claims, "accountId");
    if claim_account != workspace_id {
        let message = "OAuth 登录后返回的空间不是目标 Team";
        st.update_child(child_id, |item| {
            json::set(item, "teamLoginStatus", json!("login_required"));
            json::set(item, "teamLoginMessage", json!(message));
            record_team_auth_failure(
                item,
                &team_scope,
                "team_workspace_mismatch",
                message,
                true,
                true,
            );
        });
        ctx.checkpoint(st).await;
        return json!({
            "ok": false,
            "status": 502,
            "code": "team_workspace_mismatch",
            "message": "OAuth 登录后未选择目标 Team 空间",
            "accountId": nullable_text(&claim_account),
            "terminal": true,
            "child": public_child_of(st, child_id, team_ref),
        });
    }
    let access_token = field_text(&login, &["accessToken", "access_token"]);
    let refresh_token = field_text(&login, &["refreshToken", "refresh_token"]);
    let id_token = field_text(&login, &["idToken", "id_token"]);
    let client_id = json::text(&child, "clientId");
    let oauth = json!({
        "refreshToken": refresh_token,
        "idToken": id_token,
        "clientId": client_id,
        "source": "team_oauth_email_password_2fa",
    });
    let mut workspace_token: Option<Value> = None;
    st.update_child(child_id, |item| {
        let saved =
            managers::save_workspace_token(item, &workspace_id, &access_token, &claims, &oauth);
        workspace_token = saved.clone();
        if saved.is_some() {
            json::set(item, "teamLoginStatus", json!("ready"));
            json::set(
                item,
                "teamLoginMessage",
                json!("已通过 OAuth 登录并生成 Team JSON"),
            );
            json::set(item, "pendingWorkspaceId", Value::Null);
            let member = model::is_child_member_of_team(item, &team_scope);
            let snapshot_role = json::text(json::at(item, "memberSnapshot"), "role");
            let membership_role = model::membership_for(item, &team_scope)
                .map(|entry| json::text(entry, "role"))
                .unwrap_or_default();
            let role = normalize_role(&if snapshot_role.is_empty() {
                membership_role
            } else {
                snapshot_role
            });
            let owner = matches!(role.as_str(), "owner" | "account-owner");
            let join_status = if owner {
                "owner_confirmed"
            } else {
                "member_confirmed"
            };
            let owner_role_status = if owner { "applied" } else { "skipped" };
            let acquired_at = workspace_token
                .as_ref()
                .map(|entry| json::text(entry, "acquiredAt"))
                .unwrap_or_default();
            if member {
                json::set(item, "joinStatus", json!(join_status));
                json::set(item, "ownerRoleStatus", json!(owner_role_status));
            }
            if let Some(membership) = model::membership_for_mut(item, &team_scope, true) {
                json::set(membership, "workspaceTokenStatus", json!("ready"));
                json::set(
                    membership,
                    "workspaceTokenUpdatedAt",
                    nullable_text(&acquired_at),
                );
                clear_team_auth_failure(membership);
                if member {
                    json::set(membership, "joinStatus", json!(join_status));
                    json::set(membership, "ownerRoleStatus", json!(owner_role_status));
                }
            }
            if !sync::child_is_banned(item)
                && member
                && matches!(
                    json::text(item, "status").as_str(),
                    "login_required" | "login_pending" | "ready"
                )
            {
                json::set(item, "status", json!("active"));
            }
        }
    });
    let Some(workspace_token) = workspace_token else {
        ctx.checkpoint(st).await;
        return json::fail(
            502,
            "workspace_token_save_failed",
            "Team 凭据保存失败，请稍后重试",
        );
    };
    let child_after = st.child(child_id).cloned().unwrap_or(Value::Null);
    let mother_after = st.mother(mother_id).cloned().unwrap_or(Value::Null);
    if managers::child_is_workspace_owner(&child_after, &mother_after)
        || managers::child_matches_known_team_owner(&child_after, &mother_after)
    {
        st.update_mother(mother_id, |mother| {
            managers::upsert_team_owner_from_child(
                mother,
                &child_after,
                &workspace_id,
                &workspace_token,
            );
        });
    }
    st.add_history(
        "生成 Team JSON",
        &format!("{email} 已通过 OAuth 登录并选择 {team_label}"),
        "success",
        &Value::Null,
    );
    ctx.checkpoint(st).await;
    // Team 成员本来就是网关账号：拿到 Team 凭据后立即写入网关（换成该 Team 工作区并移入成员分组）
    let gateway = crate::gateway::adopt_member(ctx, st, mother_id, child_id).await;
    let gateway_status = if json::ok(&gateway) {
        "ready"
    } else {
        "failed"
    };
    st.update_child(child_id, |item| {
        if let Some(membership) = model::membership_for_mut(item, &team_scope, true) {
            json::set(membership, "gatewayStatus", json!(gateway_status));
            json::set(
                membership,
                "gatewayMessage",
                if json::ok(&gateway) {
                    Value::Null
                } else {
                    json!(json::text(&gateway, "message"))
                },
            );
        }
    });
    ctx.checkpoint(st).await;
    let expires_at = json::at(&workspace_token, "expiresAt").clone();
    json!({
        "ok": true,
        "status": 200,
        "code": "ready",
        "source": "oauth_email_password_2fa_team",
        "format": "team-json",
        "tokenScope": "team",
        "accountId": workspace_id,
        "expiresAt": expires_at,
        "partial": false,
        "oauthFallback": Value::Null,
        "sub2api": Value::Null,
        "exportable": true,
        "gateway": gateway,
        "child": public_child_of(st, child_id, team_ref),
    })
}

pub(crate) fn has_team_login_credentials(child: &Value) -> bool {
    json::truthy(json::at(child, "email"))
        && json::truthy(json::at(child, "password"))
        && (json::truthy(json::at(child, "totp")) || json::truthy(json::at(child, "secret")))
}

/// 第 `failures` 次连续可重试失败后的退避：5、15、45 分钟……最长 6 小时
pub(crate) fn team_auth_backoff_ms(failures: i64) -> i64 {
    let exponent = u32::try_from(failures.saturating_sub(1).clamp(0, 10)).unwrap_or(0);
    TEAM_AUTH_RETRY_BACKOFF_MS
        .saturating_mul(3_i64.saturating_pow(exponent))
        .min(TEAM_AUTH_RETRY_MAX_BACKOFF_MS)
}

/// 自动重登的失败是否需要人工处理：凭据缺失或错误、需要验证码或浏览器、空间不可用、身份无法确认、已封禁
pub(crate) fn team_auth_failure_is_terminal(code: &str, result: &Value) -> bool {
    TEAM_AUTH_TERMINAL_CODES.contains(&code)
        || json::flag(result, "needsInput")
        || json::flag(result, "browserRequired")
        || json::flag(result, "banned")
}

/// 登录资料（邮箱、密码、2FA）的指纹；资料修改后，之前记下的停止标记与失败次数不再生效
pub(crate) fn credential_mark(child: &Value) -> String {
    let mut hasher = Sha256::new();
    for key in ["email", "password", "totp", "secret"] {
        hasher.update(json::text(child, key).as_bytes());
        hasher.update([0_u8]);
    }
    hasher
        .finalize()
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[derive(Default)]
pub(crate) struct TeamAuthFailure {
    pub(crate) terminal: bool,
    pub(crate) retry_after: Option<String>,
}

/// 记录一次 Team OAuth 失败：需要人工处理的直接停止；其余按次数退避，连续失败达到上限后停止。
/// `create` 为 false 时只更新已有的成员关系
pub(crate) fn record_team_auth_failure(
    item: &mut Value,
    team_scope: &str,
    code: &str,
    message: &str,
    terminal: bool,
    create: bool,
) -> TeamAuthFailure {
    let mark = credential_mark(item);
    if !create && model::membership_for(item, team_scope).is_none() {
        return TeamAuthFailure {
            terminal,
            retry_after: None,
        };
    }
    let Some(membership) = model::membership_for_mut(item, team_scope, create) else {
        return TeamAuthFailure {
            terminal,
            retry_after: None,
        };
    };
    let previous = if json::text(membership, "teamAuthCredentialMark") == mark {
        json::int(membership, "teamAuthFailures")
            .unwrap_or(0)
            .max(0)
    } else {
        0
    };
    let failures = previous.saturating_add(1);
    let exhausted = !terminal && failures >= TEAM_AUTH_RETRY_LIMIT;
    json::set(membership, "workspaceTokenStatus", json!("login_required"));
    json::set(membership, "teamAuthLastError", json!(message));
    json::set(membership, "teamAuthFailures", json!(failures));
    json::set(membership, "teamAuthCredentialMark", json!(mark));
    if terminal || exhausted {
        let (code, message) = if exhausted {
            (
                "retry_exhausted".to_owned(),
                format!("连续 {failures} 次自动重登失败，已停止自动重试：{message}"),
            )
        } else {
            (code.to_owned(), message.to_owned())
        };
        json::set(membership, "teamAuthRetryAfter", Value::Null);
        json::set(
            membership,
            "teamAuthTerminal",
            json!({ "code": code, "message": message, "at": json::now_iso() }),
        );
        return TeamAuthFailure {
            terminal: true,
            retry_after: None,
        };
    }
    let retry_after =
        json::iso_from_ms(json::now_ms().saturating_add(team_auth_backoff_ms(failures)));
    json::set(membership, "teamAuthRetryAfter", json!(retry_after));
    json::set(membership, "teamAuthTerminal", Value::Null);
    TeamAuthFailure {
        terminal: false,
        retry_after: Some(retry_after),
    }
}

/// 授权已恢复：清掉退避、失败次数与停止标记
pub(crate) fn clear_team_auth_failure(membership: &mut Value) {
    for key in [
        "teamAuthRetryAfter",
        "teamAuthLastError",
        "teamAuthFailures",
        "teamAuthTerminal",
        "teamAuthCredentialMark",
    ] {
        json::set(membership, key, Value::Null);
    }
}

/// 解除指定子号在该 Team 的自动重登停止标记；用于 RS 重新授权已证明账号可登录之后
pub(crate) fn release_team_auth_latch(st: &mut State, child_id: &str, team_scope: &str) {
    st.update_child(child_id, |item| {
        if model::membership_for(item, team_scope).is_none() {
            return;
        }
        if let Some(membership) = model::membership_for_mut(item, team_scope, false) {
            for key in [
                "teamAuthRetryAfter",
                "teamAuthFailures",
                "teamAuthTerminal",
                "teamAuthCredentialMark",
            ] {
                json::set(membership, key, Value::Null);
            }
        }
    });
}

/// 仍然有效的停止标记：`{code, message, at}`；登录资料修改过则视为已解除
pub(crate) fn active_team_auth_terminal(child: &Value, team_id: &str) -> Option<Value> {
    let membership = model::membership_for(child, team_id)?;
    let terminal = json::at(membership, "teamAuthTerminal");
    if !terminal.is_object() {
        return None;
    }
    if json::text(membership, "teamAuthCredentialMark") != credential_mark(child) {
        return None;
    }
    Some(terminal.clone())
}

pub(crate) fn active_team_auth_backoff(child: &Value, team_id: &str) -> Option<Value> {
    let membership = model::membership_for(child, team_id)?;
    let mark = json::text(membership, "teamAuthCredentialMark");
    if !mark.is_empty() && mark != credential_mark(child) {
        return None;
    }
    let retry_after = json::text(membership, "teamAuthRetryAfter");
    let retry_at = json::parse_ms(&retry_after)?;
    if retry_at <= json::now_ms() {
        return None;
    }
    let mut message = json::text(membership, "teamAuthLastError");
    if message.is_empty() {
        message = json::text(child, "teamLoginMessage");
    }
    if message.is_empty() {
        message = "Team OAuth 登录暂时失败".to_owned();
    }
    Some(json!({
        "retryAfter": retry_after,
        "message": message,
    }))
}

pub(crate) async fn acquire_team_json(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    child_id: &str,
    options: &Value,
) -> Value {
    let Some(mother) = st.mother(mother_id).cloned() else {
        return json::fail(404, "mother_not_found", "mother_not_found");
    };
    let Some(child) = st.child(child_id).cloned() else {
        return json::fail(404, "child_not_found", "child_not_found");
    };
    if has_team_login_credentials(&child) {
        let mut with_force = options.clone();
        if !with_force.is_object() {
            with_force = json!({});
        }
        json::set(&mut with_force, "force", json!(true));
        acquire_team_auth(ctx, st, mother_id, child_id, &with_force).await
    } else {
        let workspace_id = json::text(&mother, "accountId");
        switch_workspace_with_free_recovery(ctx, st, child_id, &workspace_id, options).await
    }
}

pub(crate) async fn renew_unauthorized_team_token(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    child_id: &str,
    options: &Value,
) -> Value {
    let Some(mother) = st.mother(mother_id).cloned() else {
        return json!({
            "ok": false,
            "status": 400,
            "message": "workspace_id_or_child_missing",
            "freeRefreshed": false,
        });
    };
    let workspace_id = json::text(&mother, "accountId");
    let Some(child) = st.child(child_id).cloned() else {
        return json!({
            "ok": false,
            "status": 400,
            "message": "workspace_id_or_child_missing",
            "freeRefreshed": false,
        });
    };
    if workspace_id.is_empty() {
        return json!({
            "ok": false,
            "status": 400,
            "message": "workspace_id_or_child_missing",
            "freeRefreshed": false,
        });
    }
    let mut team_scope = json::text(&mother, "team");
    if team_scope.is_empty() {
        team_scope = workspace_id.clone();
    }
    let stored = managers::workspace_token_for(&child, &workspace_id)
        .or_else(|| managers::workspace_token_for(&child, &team_scope));
    let child_email = json::lower_at(&child, "email");
    let mut imported_owner = Value::Null;
    if !child_email.is_empty() {
        let candidates = std::iter::once(mother.clone())
            .chain(json::arr(&mother, "ownerAccounts").iter().cloned());
        for owner in candidates {
            let owner_email = json::lower_at(&owner, "email");
            let owner_account = {
                let value = json::text(&owner, "accountId");
                if value.is_empty() {
                    workspace_id.clone()
                } else {
                    value
                }
            };
            if owner_email == child_email && owner_account == workspace_id {
                imported_owner = owner;
                break;
            }
        }
    }
    let stored = stored.unwrap_or(Value::Null);
    let mut team_refresh_token = json::text(&stored, "refreshToken");
    if team_refresh_token.is_empty() {
        team_refresh_token = json::text(&imported_owner, "refreshToken");
    }
    let mut team_client_id = json::text(&stored, "clientId");
    if team_client_id.is_empty() {
        team_client_id = json::text(&imported_owner, "clientId");
    }
    if team_client_id.is_empty() {
        team_client_id = json::text(&child, "clientId");
    }
    if !team_refresh_token.is_empty() && !rs::refresh_token_handed_to_rs(st, &team_refresh_token) {
        let refreshed =
            upstream::refresh_open_ai_access_token(ctx, &team_refresh_token, &team_client_id).await;
        let access_token = field_text(&refreshed, &["accessToken", "access_token"]);
        let claims = if json::at(&refreshed, "claims").is_object() {
            json::at(&refreshed, "claims").clone()
        } else {
            upstream::access_token_claims(&access_token)
        };
        if json::ok(&refreshed) && json::text(&claims, "accountId") == workspace_id {
            let mut refreshed_token = field_text(&refreshed, &["refreshToken", "refresh_token"]);
            if refreshed_token.is_empty() {
                refreshed_token = team_refresh_token;
            }
            let mut id_token = field_text(&refreshed, &["idToken", "id_token"]);
            if id_token.is_empty() {
                id_token = json::text(&stored, "idToken");
            }
            if id_token.is_empty() {
                id_token = json::text(&imported_owner, "idToken");
            }
            let oauth = json!({
                "refreshToken": refreshed_token,
                "idToken": id_token,
                "clientId": team_client_id,
                "source": "team_refresh_token",
            });
            let mut workspace_token: Option<Value> = None;
            st.update_child(child_id, |item| {
                let saved = managers::save_workspace_token(
                    item,
                    &workspace_id,
                    &access_token,
                    &claims,
                    &oauth,
                );
                workspace_token = saved.clone();
                if saved.is_none() {
                    return;
                }
                let acquired_at = workspace_token
                    .as_ref()
                    .map(|entry| json::text(entry, "acquiredAt"))
                    .unwrap_or_default();
                if let Some(membership) = model::membership_for_mut(item, &team_scope, true) {
                    json::set(membership, "workspaceTokenStatus", json!("ready"));
                    json::set(
                        membership,
                        "workspaceTokenUpdatedAt",
                        nullable_text(&acquired_at),
                    );
                    clear_team_auth_failure(membership);
                }
                json::set(item, "teamLoginStatus", json!("ready"));
                json::set(
                    item,
                    "teamLoginMessage",
                    json!("已通过 Team refresh token 自动恢复授权"),
                );
                if !sync::child_is_banned(item)
                    && model::is_child_member_of_team(item, &team_scope)
                    && matches!(
                        json::text(item, "status").as_str(),
                        "login_required" | "login_pending" | "ready"
                    )
                {
                    json::set(item, "status", json!("active"));
                }
            });
            let Some(workspace_token) = workspace_token else {
                ctx.checkpoint(st).await;
                return json!({
                    "ok": false,
                    "status": 502,
                    "code": "workspace_token_save_failed",
                    "message": "Team 凭据保存失败，请稍后重试",
                    "freeRefreshed": false,
                    "credentialLogin": false,
                    "credentialLoginAttempted": false,
                });
            };
            let child_after = st.child(child_id).cloned().unwrap_or(Value::Null);
            let mother_after = st.mother(mother_id).cloned().unwrap_or(Value::Null);
            if managers::child_is_workspace_owner(&child_after, &mother_after)
                || managers::child_matches_known_team_owner(&child_after, &mother_after)
            {
                st.update_mother(mother_id, |mother| {
                    managers::upsert_team_owner_from_child(
                        mother,
                        &child_after,
                        &workspace_id,
                        &workspace_token,
                    );
                });
            }
            let email = json::text(&child, "email");
            st.add_history(
                "刷新 Team JSON",
                &format!("{email} 已使用 {team_scope} 自己的 refresh token 更新 OAuth 授权"),
                "success",
                &Value::Null,
            );
            ctx.checkpoint(st).await;
            return json!({
                "ok": true,
                "status": 200,
                "message": "team_token_renewed",
                "source": "team_refresh_token",
                "freeRefreshed": false,
                "credentialLogin": false,
                "credentialLoginAttempted": false,
            });
        }
    }
    let allow_credential_login = json::flag(options, "allowCredentialLogin");
    if !allow_credential_login {
        return json!({
            "ok": false,
            "status": 401,
            "code": "team_token_refresh_failed",
            "message": "Team AT 已失效，未找到可用 RT；额度检测不会启动登录流程",
            "freeRefreshed": false,
            "credentialLogin": false,
            "credentialLoginAttempted": false,
        });
    }
    if let Some(terminal) = active_team_auth_terminal(&child, &team_scope) {
        return json!({
            "ok": false,
            "status": 409,
            "code": "team_auth_manual_required",
            "message": format!(
                "Team OAuth 自动重登已停止，需人工处理：{}",
                json::text(&terminal, "message")
            ),
            "terminal": true,
            "terminalCode": json::at(&terminal, "code").clone(),
            "freeRefreshed": false,
            "credentialLogin": false,
            "credentialLoginAttempted": false,
        });
    }
    if let Some(backoff) = active_team_auth_backoff(&child, &team_scope) {
        return json!({
            "ok": false,
            "status": 429,
            "code": "team_auth_retry_backoff",
            "message": format!("Team OAuth 自动重登正在退避：{}", json::text(&backoff, "message")),
            "retryAfter": json::at(&backoff, "retryAfter").clone(),
            "freeRefreshed": false,
            "credentialLogin": false,
            "credentialLoginAttempted": false,
        });
    }
    let team_oauth =
        acquire_team_auth(ctx, st, mother_id, child_id, &json!({ "force": true })).await;
    if !json::ok(&team_oauth) {
        let status = result_status(&team_oauth, 502);
        let mut code = field_text(&team_oauth, &["code"]);
        if code.is_empty() {
            code = "team_oauth_refresh_failed".to_owned();
        }
        let mut message = json::text(&team_oauth, "message");
        if message.is_empty() {
            message = "team_oauth_refresh_failed".to_owned();
        }
        let auth_url = json::text(&team_oauth, "authUrl");
        return json!({
            "ok": false,
            "status": status,
            "code": code,
            "message": message,
            "freeRefreshed": false,
            "credentialLogin": false,
            "credentialLoginAttempted": true,
            "needsInput": json::flag(&team_oauth, "needsInput"),
            "browserRequired": json::flag(&team_oauth, "browserRequired"),
            "authUrl": nullable_text(&auth_url),
            "banned": json::flag(&team_oauth, "banned"),
            "terminal": json::flag(&team_oauth, "terminal"),
            "retryAfter": json::at(&team_oauth, "retryAfter").clone(),
        });
    }
    let Some(child_after) = st.child(child_id).cloned() else {
        return json!({
            "ok": false,
            "status": 502,
            "message": "renewed_workspace_token_missing",
            "freeRefreshed": false,
            "credentialLogin": true,
            "credentialLoginAttempted": true,
        });
    };
    let workspace_token = managers::workspace_token_for(&child_after, &workspace_id)
        .or_else(|| managers::workspace_token_for(&child_after, &team_scope));
    let Some(workspace_token) =
        workspace_token.filter(|entry| json::truthy(json::at(entry, "accessToken")))
    else {
        return json!({
            "ok": false,
            "status": 502,
            "message": "renewed_workspace_token_missing",
            "freeRefreshed": false,
            "credentialLogin": true,
            "credentialLoginAttempted": true,
        });
    };
    let mother_after = st.mother(mother_id).cloned().unwrap_or(Value::Null);
    if managers::child_is_workspace_owner(&child_after, &mother_after)
        || managers::child_matches_known_team_owner(&child_after, &mother_after)
    {
        st.update_mother(mother_id, |mother| {
            managers::upsert_team_owner_from_child(
                mother,
                &child_after,
                &workspace_id,
                &workspace_token,
            );
        });
    }
    let email = json::text(&child_after, "email");
    let partial = json::flag(&team_oauth, "partial");
    st.add_history(
        "刷新 Team JSON",
        &format!("{email} 已重新完成 OAuth 登录并选择 {team_scope}"),
        if partial { "partial" } else { "success" },
        &Value::Null,
    );
    ctx.checkpoint(st).await;
    json!({
        "ok": true,
        "status": 200,
        "message": "team_token_renewed",
        "source": "team_oauth_email_password_2fa",
        "freeRefreshed": false,
        "credentialLogin": true,
        "credentialLoginAttempted": true,
        "partial": partial,
        "oauthFallback": Value::Null,
        "sub2api": Value::Null,
    })
}

fn session_exchange_options(access_token: &str, workspace_id: &str) -> Value {
    json!({
        "accessToken": access_token,
        "token": access_token,
        "accountId": workspace_id,
        "targetPath": "/api/auth/session",
        "targetRoute": "/api/auth/session",
        "headers": {
            "referer": format!("{}/", upstream::CHATGPT_BASE_URL),
        },
    })
}

pub(crate) async fn switch_workspace(
    ctx: &Ctx,
    st: &mut State,
    child_id: &str,
    workspace_id: &str,
) -> Value {
    let workspace_id = workspace_id.trim().to_owned();
    let Some(child) = st.child(child_id).cloned() else {
        return json!({
            "ok": false,
            "status": 400,
            "message": "child_and_workspace_required",
        });
    };
    if workspace_id.is_empty() {
        return json!({
            "ok": false,
            "status": 400,
            "message": "child_and_workspace_required",
        });
    }
    if sync::child_is_banned(&child) {
        let reason = json::text(&child, "banReason");
        return json!({
            "ok": false,
            "status": 409,
            "code": "account_banned",
            "message": if reason.is_empty() { "账号已封禁，不能切换 Team 空间".to_owned() } else { reason },
            "banned": true,
        });
    }
    let access_token = json::text(&child, "accessToken");
    if access_token.is_empty() {
        return json!({
            "ok": false,
            "status": 400,
            "message": "access_token_required",
        });
    }
    let email = json::text(&child, "email");
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("exchange_workspace_token", "true")
        .append_pair("workspace_id", &workspace_id)
        .append_pair("reason", "team_rotation")
        .finish();
    let path = format!("/api/auth/session?{query}");
    let options = session_exchange_options(&access_token, &workspace_id);
    let result = upstream::fetch_chatgpt_json(ctx, &path, &options).await;
    let selected_at = json::now_iso();
    if !json::ok(&result) {
        let message = {
            let value = json::text(&result, "message");
            if value.is_empty() {
                "workspace_session_exchange_failed".to_owned()
            } else {
                value
            }
        };
        st.update_child(child_id, |item| {
            json::set(item, "lastWorkspaceSelectAt", json!(selected_at));
        });
        st.add_history(
            "切换空间",
            &format!("{email} 切换到 {workspace_id} 失败：{message}"),
            "partial",
            &Value::Null,
        );
        ctx.checkpoint(st).await;
        return json!({
            "ok": false,
            "status": result_status(&result, 502),
            "message": message,
            "payload": json::at(&result, "payload").clone(),
        });
    }
    let payload = json::at(&result, "payload").clone();
    let workspace_access_token = managers::access_token_from_session_payload(&payload);
    if workspace_access_token.is_empty() {
        st.update_child(child_id, |item| {
            json::set(item, "lastWorkspaceSelectAt", json!(selected_at));
        });
        st.add_history(
            "切换空间",
            &format!("{email} 切换到 {workspace_id} 后未返回 Team AT"),
            "partial",
            &Value::Null,
        );
        ctx.checkpoint(st).await;
        return json!({
            "ok": false,
            "status": 502,
            "message": "workspace_access_token_missing",
            "payload": payload,
        });
    }
    let claims = upstream::access_token_claims(&workspace_access_token);
    let claim_account = json::text(&claims, "accountId");
    if claim_account.is_empty() || claim_account != workspace_id {
        st.update_child(child_id, |item| {
            json::set(item, "lastWorkspaceSelectAt", json!(selected_at));
        });
        st.add_history(
            "切换空间",
            &format!("{email} 返回的 AT 未匹配目标 Team"),
            "partial",
            &Value::Null,
        );
        ctx.checkpoint(st).await;
        return json!({
            "ok": false,
            "status": 502,
            "message": "workspace_access_token_mismatch",
            "accountId": nullable_text(&claim_account),
        });
    }
    let mother_id = st
        .mothers
        .iter()
        .find(|item| {
            json::text(item, "accountId") == workspace_id
                || json::text(item, "team") == workspace_id
        })
        .map(|item| json::text(item, "id"))
        .filter(|id| !id.is_empty());
    let team_scope = mother_id
        .as_deref()
        .and_then(|id| st.mother(id))
        .map(|mother| {
            let team = json::text(mother, "team");
            if team.is_empty() {
                workspace_id.clone()
            } else {
                team
            }
        })
        .unwrap_or_else(|| workspace_id.clone());
    let mut workspace_token: Option<Value> = None;
    st.update_child(child_id, |item| {
        json::set(item, "lastWorkspaceSelectAt", json!(selected_at));
        workspace_token = managers::save_workspace_token(
            item,
            &workspace_id,
            &workspace_access_token,
            &claims,
            &json!({}),
        );
        if let Some(membership) = model::membership_for_mut(item, &team_scope, true) {
            let acquired_at = workspace_token
                .as_ref()
                .map(|entry| json::text(entry, "acquiredAt"))
                .unwrap_or_default();
            json::set(membership, "workspaceTokenStatus", json!("ready"));
            json::set(
                membership,
                "workspaceTokenUpdatedAt",
                nullable_text(&acquired_at),
            );
        }
    });
    let Some(workspace_token) = workspace_token else {
        ctx.checkpoint(st).await;
        return json::fail(
            502,
            "workspace_token_save_failed",
            "Team 凭据保存失败，请稍后重试",
        );
    };
    if let Some(mother_id) = mother_id.as_deref() {
        let child_after = st.child(child_id).cloned().unwrap_or(Value::Null);
        let mother = st.mother(mother_id).cloned().unwrap_or(Value::Null);
        let child_email = json::lower_at(&child_after, "email");
        let mother_email = json::lower_at(&mother, "email");
        let known_owner = managers::child_matches_known_team_owner(&child_after, &mother);
        let workspace_owner = managers::child_is_workspace_owner(&child_after, &mother);
        let expires_at = json::at(&workspace_token, "expiresAt").clone();
        st.update_mother(mother_id, |item| {
            if !child_email.is_empty() && child_email == mother_email {
                json::set(item, "accessToken", json!(workspace_access_token));
                json::set(
                    item,
                    "token",
                    json!(model::preview(&workspace_access_token)),
                );
                if !expires_at.is_null() {
                    json::set(item, "expiresAt", expires_at.clone());
                }
            }
            if workspace_owner || known_owner {
                managers::upsert_team_owner_from_child(
                    item,
                    &child_after,
                    &workspace_id,
                    &workspace_token,
                );
            }
        });
    }
    st.add_history(
        "切换空间",
        &format!("{email} 已取得 {workspace_id} 的 Team AT"),
        "success",
        &Value::Null,
    );
    ctx.checkpoint(st).await;
    json!({
        "ok": true,
        "status": result_status(&result, 200),
        "accountId": workspace_id,
        "expiresAt": json::at(&workspace_token, "expiresAt").clone(),
        "tokenScope": "team",
    })
}

pub(crate) async fn switch_workspace_with_free_recovery(
    ctx: &Ctx,
    st: &mut State,
    child_id: &str,
    workspace_id: &str,
    options: &Value,
) -> Value {
    let has_refresh_token = st
        .child(child_id)
        .is_some_and(|child| json::truthy(json::at(child, "refreshToken")));
    let force_refresh_first = json::flag(options, "forceRefreshFirst") && has_refresh_token;
    let initial = ensure_child_free_auth(
        ctx,
        st,
        child_id,
        &json!({ "forceRefresh": force_refresh_first }),
    )
    .await;
    if !json::ok(&initial) {
        let source = json::text(&initial, "source");
        let message = {
            let value = json::text(&initial, "message");
            if value.is_empty() {
                "free_auth_required".to_owned()
            } else {
                value
            }
        };
        let code = {
            let value = json::text(&initial, "code");
            if value.is_empty() {
                "free_auth_required".to_owned()
            } else {
                value
            }
        };
        let auth_url = json::text(&initial, "authUrl");
        return json!({
            "ok": false,
            "status": result_status(&initial, 502),
            "message": message,
            "code": code,
            "needsInput": json::flag(&initial, "needsInput"),
            "browserRequired": json::flag(&initial, "browserRequired"),
            "authUrl": nullable_text(&auth_url),
            "freeAuth": {
                "attempted": true,
                "ok": false,
                "source": nullable_text(&source),
            },
        });
    }
    let initial_source = json::text(&initial, "source");
    let mut result = switch_workspace(ctx, st, child_id, workspace_id).await;
    if json::ok(&result) || json::status(&result) != 401 {
        json::set(
            &mut result,
            "freeAuth",
            json!({
                "attempted": true,
                "ok": true,
                "source": nullable_text(&initial_source),
            }),
        );
        return result;
    }
    st.update_child(child_id, |item| {
        json::set(item, "freeAccessTokenRejectedAt", json!(json::now_iso()));
    });
    ctx.checkpoint(st).await;
    let refreshed =
        ensure_child_free_auth(ctx, st, child_id, &json!({ "forceRefresh": true })).await;
    if !json::ok(&refreshed) {
        let result_message = json::text(&result, "message");
        let refreshed_message = json::text(&refreshed, "message");
        let message = if !refreshed_message.is_empty() {
            refreshed_message
        } else if !result_message.is_empty() {
            result_message
        } else {
            "free_auth_refresh_failed".to_owned()
        };
        let refreshed_code = json::text(&refreshed, "code");
        let code = if !refreshed_code.is_empty() {
            refreshed_code.clone()
        } else {
            "free_auth_refresh_failed".to_owned()
        };
        let source = json::text(&refreshed, "source");
        let auth_url = json::text(&refreshed, "authUrl");
        let fallback_status = result_status(&result, 502);
        let refreshed_status = json::status(&refreshed);
        return json!({
            "ok": false,
            "status": result_status(&refreshed, fallback_status),
            "message": message,
            "code": code,
            "needsInput": json::flag(&refreshed, "needsInput"),
            "browserRequired": json::flag(&refreshed, "browserRequired"),
            "authUrl": nullable_text(&auth_url),
            "freeAuth": {
                "attempted": true,
                "ok": false,
                "source": nullable_text(&source),
                "status": if refreshed_status == 0 { Value::Null } else { json!(refreshed_status) },
                "code": nullable_text(&refreshed_code),
            },
        });
    }
    let refreshed_source = json::text(&refreshed, "source");
    result = switch_workspace(ctx, st, child_id, workspace_id).await;
    let result_ok = json::ok(&result);
    json::set(
        &mut result,
        "freeAuth",
        json!({
            "attempted": true,
            "ok": result_ok,
            "source": nullable_text(&refreshed_source),
            "retriedAfter401": true,
        }),
    );
    result
}

fn build_pkce() -> (String, String) {
    let verifier = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let digest = Sha256::digest(verifier.as_bytes());
    let challenge = URL_SAFE_NO_PAD.encode(digest);
    (verifier, challenge)
}

fn build_authorization_url(
    state: &str,
    challenge: &str,
    profile: &rs::OAuthClientProfile,
) -> Option<String> {
    let mut url = Url::parse(&format!("{AUTH_BASE_URL}/oauth/authorize")).ok()?;
    url.query_pairs_mut()
        .append_pair("client_id", upstream::OPENAI_OAUTH_CLIENT_ID)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", REDIRECT_URI)
        .append_pair("scope", "openid email profile offline_access")
        .append_pair("state", state)
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("prompt", "login")
        .append_pair("id_token_add_organizations", "true")
        .append_pair("codex_cli_simplified_flow", "true")
        .append_pair("originator", &profile.originator);
    if let Some(version) = &profile.desktop_version {
        url.query_pairs_mut()
            .append_pair("codex_app_version", version);
    }
    Some(url.to_string())
}

fn callback_value(
    callback_url: &str,
    expected_state: &str,
) -> Result<String, (u16, &'static str, &'static str)> {
    let parsed =
        Url::parse(callback_url).map_err(|_| (400, "callback_invalid", "OAuth 回调地址无效"))?;
    let mut code = String::new();
    let mut state = String::new();
    for (key, value) in parsed.query_pairs() {
        if key == "code" {
            code = value.into_owned();
        } else if key == "state" {
            state = value.into_owned();
        }
    }
    if code.trim().is_empty() {
        return Err((400, "callback_code_missing", "OAuth 回调缺少授权码"));
    }
    if state.trim() != expected_state {
        return Err((400, "callback_state_mismatch", "OAuth 回调状态不匹配"));
    }
    Ok(code.trim().to_owned())
}

fn protocol_failure(
    output: &Value,
    target_workspace: &str,
    discover: bool,
    auth_url: &str,
) -> Value {
    let code = json::text(output, "code");
    let diagnostic = json::at(output, "diagnostic");
    let reason = json::text(diagnostic, "reason");
    let mut stage = json::text(diagnostic, "stage");
    if stage.is_empty() {
        stage = "login".to_owned();
    }
    let http = json::int(diagnostic, "httpStatus")
        .and_then(|value| u16::try_from(value).ok())
        .filter(|value| (100..=599).contains(value));
    let workspaces = workspace_list(output);
    let shape = |status: u16,
                 failure_code: &str,
                 message: &str,
                 browser: bool,
                 needs_input: bool,
                 banned: bool| {
        failure(FailureShape {
            status,
            code: failure_code,
            message,
            stage: &stage,
            browser,
            needs_input,
            workspaces: workspaces.clone(),
            banned,
            auth_url,
        })
    };
    if code == "account" || reason == "account_banned" {
        return shape(
            http.unwrap_or(403),
            "account_banned",
            "OpenAI 账号已被停用或封禁",
            false,
            false,
            true,
        );
    }
    if code == "mfa" {
        if reason == "mfa_secret_missing" {
            return shape(
                202,
                "totp_required",
                "请先填写账号现有的 2FA Secret",
                false,
                true,
                false,
            );
        }
        return shape(
            http.unwrap_or(400),
            "totp_invalid",
            "2FA 验证失败，请检查 2FA 密钥",
            false,
            false,
            false,
        );
    }
    if code == "human" {
        let stage_lower = stage.to_lowercase();
        if matches!(
            reason.as_str(),
            "phone_required" | "phone_verification_failed"
        ) || stage_lower.starts_with("phone")
        {
            return shape(
                202,
                "phone_verification_required",
                "账号需要手机号验证，自动登录已停止，请完成接码后重试",
                false,
                true,
                false,
            );
        }
        if matches!(
            reason.as_str(),
            "email_code_required"
                | "email_verification_failed"
                | "email_code_rejected"
                | "email_send_failed"
        ) || matches!(stage_lower.as_str(), "email_verify" | "email_send")
        {
            return shape(
                202,
                "email_otp_required",
                "登录需要邮箱验证码，请人工完成验证后重试",
                false,
                true,
                false,
            );
        }
        return shape(
            http.unwrap_or(403),
            "protocol_verification_required",
            "登录需要浏览器或人工验证，请稍后重试",
            true,
            true,
            false,
        );
    }
    if code == "limited" || http == Some(429) {
        return shape(
            429,
            "login_rate_limited",
            "上游登录限流，请稍后重试",
            false,
            false,
            false,
        );
    }
    if code == "workspace"
        || matches!(
            reason.as_str(),
            "workspace_unmatched"
                | "free_workspace_missing"
                | "free_workspace_ambiguous"
                | "workspace_evidence_invalid"
        )
    {
        if discover && !target_workspace.is_empty() {
            if workspaces.is_empty() {
                return shape(
                    409,
                    "team_workspace_missing",
                    "账号未返回 Team 空间，请确认已开通套餐并完成空间初始化",
                    false,
                    false,
                    false,
                );
            }
            return shape(
                409,
                "team_workspace_mismatch",
                "所选空间不属于本次登录账号，请重新选择",
                false,
                false,
                false,
            );
        }
        if discover {
            if workspaces.is_empty() {
                return shape(
                    409,
                    "team_workspace_missing",
                    "账号未返回 Team 空间，请确认已开通套餐并完成空间初始化",
                    false,
                    false,
                    false,
                );
            }
            return shape(
                202,
                "team_workspace_selection_required",
                "发现多个 Team 空间，请选择要管理的空间",
                false,
                true,
                false,
            );
        }
        if !target_workspace.is_empty() {
            return shape(
                409,
                "workspace_required",
                "授权页未返回目标 Team 空间，请确认账号已加入该 Team",
                false,
                false,
                false,
            );
        }
        let message = if reason == "free_workspace_ambiguous" {
            "授权页返回多个个人空间，无法唯一确定目标空间"
        } else {
            "授权页未返回可用的个人空间，请检查账号空间状态"
        };
        return shape(409, "workspace_required", message, false, false, false);
    }
    if reason == "login_state_invalid" {
        return shape(
            409,
            "authorize_state_invalid",
            "OAuth 登录会话已失效，请重试",
            false,
            false,
            false,
        );
    }
    if code == "state" || reason == "state_mismatch" {
        return shape(
            400,
            "callback_state_mismatch",
            "OAuth 回调状态不匹配",
            false,
            false,
            false,
        );
    }
    if code == "fallback_identity" || reason == "identity_unconfirmed" {
        return shape(
            409,
            "fallback_identity",
            "无法确认登录返回的账号身份，已停止登录",
            false,
            false,
            false,
        );
    }
    if code == "protocol" {
        let specific = match reason.as_str() {
            "token_exchange_failed" => Some(shape(
                http.unwrap_or(502),
                "token_exchange_failed",
                "授权码交换令牌失败，请稍后重试",
                false,
                false,
                false,
            )),
            "callback_missing" | "callback_hops_exhausted" => Some(shape(
                502,
                "oauth_callback_missing",
                "未能取得 OAuth 回调地址，请稍后重试",
                false,
                false,
                false,
            )),
            "workspace_selection_failed" => Some(shape(
                http.unwrap_or(502),
                "workspace_select_failed",
                "空间选择失败，请稍后重试",
                false,
                false,
                false,
            )),
            _ => None,
        };
        if let Some(result) = specific {
            return result;
        }
        if http != Some(403) {
            return shape(
                http.unwrap_or(502),
                "login_failed",
                "登录未完成，请检查账号凭据或稍后重试",
                false,
                false,
                false,
            );
        }
    }
    if http == Some(403) {
        return shape(
            403,
            "protocol_verification_required",
            "登录需要浏览器或人工验证，请稍后重试",
            true,
            true,
            false,
        );
    }
    if code == "credentials" {
        return shape(
            400,
            "totp_invalid",
            "2FA Secret 格式无效，请检查账号现有的 2FA 密钥",
            false,
            false,
            false,
        );
    }
    if code == "authorization" {
        return shape(
            500,
            "login_failed",
            "登录授权链接无效，未发起账号登录",
            false,
            false,
            false,
        );
    }
    if code == "password" {
        return shape(
            http.unwrap_or(400),
            "password_invalid",
            "邮箱或密码错误，请检查账号凭据",
            false,
            false,
            false,
        );
    }
    if code == "proxy"
        || matches!(
            reason.as_str(),
            "request_timeout"
                | "dns_failed"
                | "tls_failed"
                | "connection_failed"
                | "transport_failed"
        )
    {
        if reason == "request_timeout" {
            return shape(
                502,
                "network_timeout",
                "登录请求超时，请稍后重试",
                false,
                false,
                false,
            );
        }
        return shape(
            502,
            "network_error",
            "登录网络请求失败，请稍后重试",
            false,
            false,
            false,
        );
    }
    shape(
        http.unwrap_or(502),
        "login_failed",
        "登录失败，请检查账号凭据或稍后重试",
        false,
        false,
        false,
    )
}

fn login_context_hints(account: &Value) -> (String, String, String) {
    let mut user_id = first_text(account, &["userId", "chatgptUserId"]);
    let mut account_id = json::text(account, "accountId");
    let mut plan = first_text(account, &["planType", "plan"]).to_lowercase();
    let access_token = json::text(account, "accessToken");
    if !access_token.is_empty() {
        let claims = upstream::access_token_claims(&access_token);
        if user_id.is_empty() {
            user_id = json::text(&claims, "userId");
        }
        if account_id.is_empty() {
            account_id = json::text(&claims, "accountId");
        }
        if plan.is_empty() {
            plan = json::text(&claims, "planType").to_lowercase();
        }
    }
    (user_id, account_id, plan)
}

/// 用账号的邮箱、密码、2FA 密钥走一次完整登录并换取令牌。
/// account: 至少含 email、password、totp（或 secret）的对象。
/// options: { "workspaceId": "<目标 Team 空间>"（缺省表示个人空间）, "discover": bool（不指定空间，返回可选空间列表） }
/// 返回与原 loginFreeAccount() 相同形状的结果对象：
/// { ok, status, code, message, accessToken, refreshToken, idToken, expiresAt, accountId, workspaces, needsInput, ... }
pub(crate) async fn protocol_login(ctx: &Ctx, account: &Value, options: &Value) -> Value {
    let email = json::text(account, "email").to_lowercase();
    let password = json::text(account, "password");
    let mut totp = json::text(account, "totp");
    if totp.is_empty() {
        totp = json::text(account, "secret");
    }
    if email.is_empty() || password.is_empty() {
        return failure(FailureShape {
            status: 400,
            code: "credentials_required",
            message: "请先填写邮箱和密码",
            stage: "login",
            browser: false,
            needs_input: false,
            workspaces: Vec::new(),
            banned: false,
            auth_url: "",
        });
    }
    if totp.is_empty() {
        return failure(FailureShape {
            status: 202,
            code: "totp_required",
            message: "请先填写账号现有的 2FA Secret",
            stage: "login",
            browser: false,
            needs_input: true,
            workspaces: Vec::new(),
            banned: false,
            auth_url: "",
        });
    }
    let totp = normalize_totp_secret(&totp);
    if totp.is_empty() {
        return failure(FailureShape {
            status: 400,
            code: "totp_invalid",
            message: "2FA Secret 格式无效，请检查账号现有的 2FA 密钥",
            stage: "login",
            browser: false,
            needs_input: false,
            workspaces: Vec::new(),
            banned: false,
            auth_url: "",
        });
    }
    let Some(profile) = rs::oauth_client_profile(ctx).await else {
        return failure(FailureShape {
            status: 503,
            code: "oauth_profile_unavailable",
            message: "读取网关 OAuth 客户端配置失败",
            stage: "initializing",
            browser: false,
            needs_input: false,
            workspaces: Vec::new(),
            banned: false,
            auth_url: "",
        });
    };
    let (verifier, challenge) = build_pkce();
    let state = Uuid::new_v4().to_string();
    let Some(authorization_url) = build_authorization_url(&state, &challenge, &profile) else {
        return failure(FailureShape {
            status: 500,
            code: "login_failed",
            message: "登录授权链接生成失败，请稍后重试",
            stage: "initializing",
            browser: false,
            needs_input: false,
            workspaces: Vec::new(),
            banned: false,
            auth_url: "",
        });
    };
    let target_workspace = json::text(options, "workspaceId");
    let discover = json::flag(options, "discover");
    let (user_id, account_id_hint, plan_hint) = login_context_hints(account);
    let mut input = json!({
        "notes": format!("{email}----{password}----{totp}"),
        "email": email,
        "proxy": "",
        "direct": true,
        "authorizationUrl": authorization_url,
        "accountId": "",
        "userId": user_id,
        "planType": "free",
        "newAccount": false,
        "allowFreeNew": false,
        "forceFree": false,
        "recoverWorkspace": false,
        "acceptCurrentProfile": false,
    });
    if discover && !target_workspace.is_empty() {
        json::set(&mut input, "forceWorkspaceId", json!(target_workspace));
        json::set(&mut input, "planType", json!("team"));
    } else if discover {
        json::set(&mut input, "newAccount", json!(true));
        json::set(&mut input, "allowFreeNew", json!(true));
        json::set(&mut input, "planType", json!("free"));
    } else if !target_workspace.is_empty() {
        json::set(&mut input, "forceWorkspaceId", json!(target_workspace));
        json::set(&mut input, "planType", json!("team"));
    } else if !account_id_hint.is_empty() && !is_team_plan(&plan_hint) {
        json::set(&mut input, "forceWorkspaceId", json!(account_id_hint));
        json::set(&mut input, "planType", json!("free"));
    } else if !user_id.is_empty() {
        json::set(&mut input, "forceFree", json!(true));
        json::set(&mut input, "planType", json!("free"));
    } else {
        json::set(&mut input, "newAccount", json!(true));
        json::set(&mut input, "allowFreeNew", json!(true));
        json::set(&mut input, "planType", json!("free"));
    }
    let output = match ctx.runner.run(input, PROTOCOL_TIMEOUT).await {
        Ok(output) => output,
        Err(_) => {
            return failure(FailureShape {
                status: 502,
                code: "login_failed",
                message: "协议登录进程未返回结果，请稍后重试",
                stage: "session",
                browser: false,
                needs_input: false,
                workspaces: Vec::new(),
                banned: false,
                auth_url: &authorization_url,
            });
        }
    };
    let event = json::text(&output, "event");
    if event == "error" {
        return protocol_failure(&output, &target_workspace, discover, &authorization_url);
    }
    let callback_url = json::text(&output, "callbackUrl");
    if callback_url.is_empty() {
        return protocol_failure(
            &json!({
                "code": "protocol",
                "diagnostic": { "stage": "callback", "reason": "callback_missing" },
            }),
            &target_workspace,
            discover,
            &authorization_url,
        );
    }
    let code = match callback_value(&callback_url, &state) {
        Ok(code) => code,
        Err((status, failure_code, message)) => {
            return failure(FailureShape {
                status,
                code: failure_code,
                message,
                stage: "callback",
                browser: false,
                needs_input: false,
                workspaces: Vec::new(),
                banned: false,
                auth_url: &authorization_url,
            });
        }
    };
    let form = json!({
        "grant_type": "authorization_code",
        "client_id": upstream::OPENAI_OAUTH_CLIENT_ID,
        "code": code,
        "redirect_uri": REDIRECT_URI,
        "code_verifier": verifier,
    });
    let tokens = upstream::oauth_token_request(ctx, &form, &profile).await;
    let token_payload = json::at(&tokens, "payload");
    let access_token = field_text(token_payload, &["access_token", "accessToken"]);
    let refresh_token = field_text(token_payload, &["refresh_token", "refreshToken"]);
    let id_token = field_text(token_payload, &["id_token", "idToken"]);
    let response_ok = json::ok(&tokens);
    if !response_ok || access_token.is_empty() || refresh_token.is_empty() {
        let ban_message = upstream::explicit_account_ban_message(&[&tokens]);
        if !ban_message.is_empty() {
            return failure(FailureShape {
                status: result_status(&tokens, 403),
                code: "account_banned",
                message: "OpenAI 账号已被停用或封禁",
                stage: "token_exchange",
                browser: false,
                needs_input: false,
                workspaces: Vec::new(),
                banned: true,
                auth_url: &authorization_url,
            });
        }
        let raw_code = field_text(&tokens, &["code", "errorCode"]);
        let raw_status = json::status(&tokens);
        let status = if raw_status == 0 { 502 } else { raw_status };
        let (failure_code, message) = if raw_code == "token_incomplete"
            || (response_ok && (access_token.is_empty() || refresh_token.is_empty()))
        {
            ("token_incomplete", "OAuth 返回缺少访问令牌或刷新令牌")
        } else if raw_code == "limited" || status == 429 {
            ("login_rate_limited", "上游登录限流，请稍后重试")
        } else if raw_code == "account_banned" {
            ("account_banned", "OpenAI 账号已被停用或封禁")
        } else if raw_status == 0 {
            ("network_error", "登录网络请求失败，请稍后重试")
        } else {
            ("token_exchange_failed", "授权码交换令牌失败，请稍后重试")
        };
        return failure(FailureShape {
            status: if failure_code == "login_rate_limited" {
                429
            } else if failure_code == "token_incomplete" {
                502
            } else {
                status
            },
            code: failure_code,
            message,
            stage: "token_exchange",
            browser: false,
            needs_input: false,
            workspaces: Vec::new(),
            banned: failure_code == "account_banned",
            auth_url: &authorization_url,
        });
    }
    let mut claims = merged_claims(&access_token, &id_token);
    if json::text(&claims, "expiresAt").is_empty()
        && let Some(seconds) =
            json::int(token_payload, "expires_in").or_else(|| json::int(token_payload, "expiresIn"))
        && seconds > 0
    {
        json::set(
            &mut claims,
            "expiresAt",
            json!(json::iso_from_ms(
                json::now_ms().saturating_add(seconds.saturating_mul(1000))
            )),
        );
    }
    let claim_account = json::text(&claims, "accountId");
    let claim_plan = json::text(&claims, "planType");
    if !target_workspace.is_empty() && claim_account != target_workspace {
        let workspaces = if discover && valid_workspace_id(&claim_account) {
            vec![workspace_choice(&claim_account)]
        } else {
            Vec::new()
        };
        let (status, message) = if discover {
            (409, "所选空间不属于本次登录账号，请重新选择")
        } else {
            (502, "OAuth 登录后未选择目标 Team 空间")
        };
        let mut result = failure(FailureShape {
            status,
            code: "team_workspace_mismatch",
            message,
            stage: "workspace",
            browser: false,
            needs_input: false,
            workspaces,
            banned: false,
            auth_url: &authorization_url,
        });
        json::set(&mut result, "accountId", nullable_text(&claim_account));
        return result;
    }
    if discover && target_workspace.is_empty() && !is_team_plan(&claim_plan) {
        let mut result = failure(FailureShape {
            status: 409,
            code: "team_workspace_missing",
            message: "账号未返回 Team 空间，请确认已开通套餐并完成空间初始化",
            stage: "workspace",
            browser: false,
            needs_input: false,
            workspaces: Vec::new(),
            banned: false,
            auth_url: &authorization_url,
        });
        json::set(&mut result, "accountId", nullable_text(&claim_account));
        return result;
    }
    if !discover && target_workspace.is_empty() && is_team_plan(&claim_plan) {
        let mut result = failure(FailureShape {
            status: 409,
            code: "workspace_required",
            message: "授权页未返回可用的个人空间，请检查账号空间状态",
            stage: "workspace",
            browser: false,
            needs_input: false,
            workspaces: Vec::new(),
            banned: false,
            auth_url: &authorization_url,
        });
        json::set(&mut result, "accountId", nullable_text(&claim_account));
        return result;
    }
    let mut workspaces = workspace_list(&output);
    let output_workspace = json::text(&output, "workspaceId");
    let selected_workspace = if !claim_account.is_empty() {
        claim_account.clone()
    } else {
        output_workspace
    };
    if discover && workspaces.is_empty() && valid_workspace_id(&selected_workspace) {
        workspaces.push(workspace_choice(&selected_workspace));
    }
    let device_id = json::text(&output, "deviceId");
    json!({
        "ok": true,
        "status": 200,
        "code": "ready",
        "message": "",
        "stage": "ready",
        "accessToken": access_token,
        "refreshToken": refresh_token,
        "idToken": id_token,
        "claims": claims,
        "expiresAt": json::at(&claims, "expiresAt").clone(),
        "accountId": nullable_text(&claim_account),
        "userId": nullable_text(&json::text(&claims, "userId")),
        "planType": nullable_text(&json::text(&claims, "planType")),
        "email": nullable_text(&json::text(&claims, "email")),
        "workspaceId": nullable_text(&selected_workspace),
        "workspaces": workspaces,
        "event": event,
        "needsInput": false,
        "deviceId": nullable_text(&device_id),
        "session": { "deviceId": device_id },
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn team_oauth_uses_the_selected_origin_and_only_appends_an_available_desktop_version() {
        for version in [None, Some("1.2.3")] {
            let profile: rs::OAuthClientProfile = serde_json::from_value(json!({
                "originator": "test app", "userAgent": "test app/1.0", "desktopVersion": version
            }))
            .unwrap();
            let url = build_authorization_url("state", "challenge", &profile).unwrap();
            let url = Url::parse(&url).unwrap();
            let fields = url
                .query_pairs()
                .collect::<std::collections::BTreeMap<_, _>>();
            assert_eq!(fields["originator"], "test app");
            assert_eq!(
                fields.get("codex_app_version").map(|value| value.as_ref()),
                version
            );
            assert_eq!(fields["state"], "state");
            assert!(!fields.contains_key("userAgent"));
        }
    }

    fn member(team: &str) -> Value {
        json!({
            "id": "c1",
            "email": "a@example.com",
            "password": "p",
            "totp": "JBSWY3DPEHPK3PXP",
            "workspaceHistory": [{ "team": team, "status": "active" }],
        })
    }

    #[test]
    fn backoff_grows_and_is_capped() {
        assert_eq!(team_auth_backoff_ms(0), 300_000);
        assert_eq!(team_auth_backoff_ms(1), 300_000);
        assert_eq!(team_auth_backoff_ms(2), 900_000);
        assert_eq!(team_auth_backoff_ms(3), 2_700_000);
        assert_eq!(team_auth_backoff_ms(4), 8_100_000);
        assert_eq!(team_auth_backoff_ms(9), TEAM_AUTH_RETRY_MAX_BACKOFF_MS);
    }

    #[test]
    fn terminal_codes_and_flags_stop_retries() {
        for code in [
            "fallback_identity",
            "workspace_required",
            "totp_invalid",
            "password_invalid",
            "email_otp_required",
            "credentials_required",
        ] {
            assert!(team_auth_failure_is_terminal(code, &json!({})), "{code}");
        }
        assert!(team_auth_failure_is_terminal(
            "login_failed",
            &json!({"needsInput": true})
        ));
        assert!(team_auth_failure_is_terminal(
            "login_failed",
            &json!({"browserRequired": true})
        ));
        for code in [
            "login_rate_limited",
            "network_error",
            "network_timeout",
            "token_exchange_failed",
            "login_failed",
            "team_login_failed",
        ] {
            assert!(!team_auth_failure_is_terminal(code, &json!({})), "{code}");
        }
    }

    #[test]
    fn retryable_failures_stop_after_limit() {
        let mut child = member("team-a");
        for attempt in 1..TEAM_AUTH_RETRY_LIMIT {
            let outcome = record_team_auth_failure(
                &mut child,
                "team-a",
                "network_error",
                "网络失败",
                false,
                false,
            );
            assert!(!outcome.terminal, "attempt {attempt}");
            assert!(outcome.retry_after.is_some());
            assert!(active_team_auth_terminal(&child, "team-a").is_none());
            assert!(active_team_auth_backoff(&child, "team-a").is_some());
        }
        let outcome = record_team_auth_failure(
            &mut child,
            "team-a",
            "network_error",
            "网络失败",
            false,
            false,
        );
        assert!(outcome.terminal);
        assert!(outcome.retry_after.is_none());
        let terminal = active_team_auth_terminal(&child, "team-a").unwrap();
        assert_eq!(terminal["code"], "retry_exhausted");
        assert!(active_team_auth_backoff(&child, "team-a").is_none());
    }

    #[test]
    fn terminal_latch_releases_when_credentials_change_or_auth_recovers() {
        let mut child = member("team-a");
        let outcome = record_team_auth_failure(
            &mut child,
            "team-a",
            "fallback_identity",
            "无法确认身份",
            true,
            false,
        );
        assert!(outcome.terminal);
        assert_eq!(
            active_team_auth_terminal(&child, "team-a").unwrap()["code"],
            "fallback_identity"
        );
        assert!(active_team_auth_terminal(&child, "team-b").is_none());
        child["password"] = json!("new-password");
        assert!(active_team_auth_terminal(&child, "team-a").is_none());
        child["password"] = json!("p");
        assert!(active_team_auth_terminal(&child, "team-a").is_some());
        let membership = model::membership_for_mut(&mut child, "team-a", false).unwrap();
        clear_team_auth_failure(membership);
        assert!(active_team_auth_terminal(&child, "team-a").is_none());
        assert!(active_team_auth_backoff(&child, "team-a").is_none());
    }

    #[test]
    fn credential_changes_reset_the_failure_count() {
        let mut child = member("team-a");
        for _ in 1..TEAM_AUTH_RETRY_LIMIT {
            record_team_auth_failure(
                &mut child,
                "team-a",
                "network_error",
                "网络失败",
                false,
                false,
            );
        }
        child["totp"] = json!("KRSXG5CTMVRXEZLU");
        let outcome = record_team_auth_failure(
            &mut child,
            "team-a",
            "network_error",
            "网络失败",
            false,
            false,
        );
        assert!(!outcome.terminal);
        let membership = model::membership_for(&child, "team-a").unwrap();
        assert_eq!(membership["teamAuthFailures"], 1);
    }

    #[test]
    fn precheck_failures_do_not_create_memberships() {
        let mut child = json!({ "id": "c1", "email": "a@example.com" });
        let outcome = record_team_auth_failure(
            &mut child,
            "team-a",
            "credentials_required",
            "缺少密码",
            true,
            false,
        );
        assert!(outcome.terminal);
        assert!(child.get("workspaceHistory").is_none());
    }
}
