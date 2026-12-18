//! Team 同步、额度与封号检测、踢人判定
//!
//! 原实现对应 `team-rotation/server/index.mjs`：
//! - 1917-1941 `childIsBanned`、`markChildBanned`
//! - 1996-2042 `motherOwnerEmailSet`、`ownerAccountsHaveChildOwner`、
//!   `shouldPromoteJoinedChild`、`workspaceMemberCount`、`memberIsProtected`
//! - 2104-2150 `applyMotherSubscription`、`seatAdmissionSnapshot`、`refreshMotherSubscription`
//! - 2330-2444 `syncMotherWorkspace`、`reconcileMissingWorkspaceMembers`
//! - 3511-3579 `probeMother`、`selectedKickWindow`、`quotaIsExhausted`、
//!   `quotaRetryAfter`、`quotaKickReason`、`membershipQuotaIsExhausted`
//! - 3600-3610 `timeKickExpired`（去掉手动倒计时分支）
//! - 3723-3798 `applyQuotaResult`、`probeChild`
//! - 4357-4497 `checkTeam`、`checkAllTeams`
//!
//! 对单个对象做判断或修改的小助手直接收 `&Value` / `&mut Value`：
//! `child_is_banned`、`mother_owner_email_set`、`owner_accounts_have_child_owner`、
//! `should_promote_joined_child`、`workspace_member_count`、`member_is_protected`。

use serde_json::{Value, json};

use crate::{
    Job, auth,
    core::{Ctx, State},
    gateway, managers, members, model, policy, upstream,
};

mod json {
    pub(crate) use crate::json::*;
}

fn option_bool(options: &Value, key: &str, fallback: bool) -> bool {
    match options.get(key) {
        Some(value) => json::truthy(value),
        None => fallback,
    }
}

fn truthy_value(source: &Value, key: &str) -> Option<Value> {
    let value = json::at(source, key);
    json::truthy(value).then(|| value.clone())
}

fn first_truthy_text(source: &Value, keys: &[&str]) -> String {
    for key in keys {
        let value = json::at(source, key);
        if json::truthy(value) {
            return json::text_of(value);
        }
    }
    String::new()
}

fn numeric_value(value: &Value) -> Option<f64> {
    if value.is_null() || value.as_str() == Some("") {
        return None;
    }
    json::num_of(value)
}

fn display_or_dash(value: &Value) -> String {
    if value.is_null() {
        "-".to_owned()
    } else {
        let shown = json::text_of(value);
        if shown.is_empty() {
            "-".to_owned()
        } else {
            shown
        }
    }
}

fn normalized_role(role: &str) -> String {
    let mut result = String::new();
    let mut separated = false;
    for character in role.to_lowercase().chars() {
        if character.is_whitespace() || character == '_' {
            if !separated {
                result.push('-');
                separated = true;
            }
        } else {
            result.push(character);
            separated = false;
        }
    }
    result
}

fn active_member(member: &Value) -> bool {
    upstream::member_is_active(member)
}

fn merge_object_fields(target: &mut Value, source: &Value) {
    if let Some(object) = source.as_object() {
        for (key, value) in object {
            json::set(target, key, value.clone());
        }
    }
}

fn probe_account(access_token: &str, account_id: &str) -> Value {
    json!({ "accessToken": access_token, "accountId": account_id })
}

fn identity_keys(record: &Value, child_kind: bool) -> Vec<String> {
    let snapshot = if child_kind {
        json::at(record, "memberSnapshot").clone()
    } else {
        Value::Null
    };
    let mut keys = Vec::new();
    for key in ["email", "verifiedEmail", "verified_email"] {
        let normalized = json::lower(&json::text_of(json::at(record, key)));
        if !normalized.is_empty() {
            keys.push(format!("email:{normalized}"));
        }
        if child_kind {
            let normalized = json::lower(&json::text_of(json::at(&snapshot, key)));
            if !normalized.is_empty() {
                keys.push(format!("email:{normalized}"));
            }
        }
    }
    let member_keys = if child_kind {
        ["memberId", "member_id", "chatgptUserId"]
            .into_iter()
            .map(|key| json::at(record, key))
            .chain(
                ["id", "memberId", "member_id"]
                    .into_iter()
                    .map(|key| json::at(&snapshot, key)),
            )
            .collect::<Vec<_>>()
    } else {
        ["id", "memberId", "member_id", "userId", "chatgptUserId"]
            .into_iter()
            .map(|key| json::at(record, key))
            .collect::<Vec<_>>()
    };
    for value in member_keys {
        let normalized = json::lower(&json::text_of(value));
        if !normalized.is_empty() {
            keys.push(format!("member:{normalized}"));
        }
    }
    for key in ["accountUserId", "account_user_id"] {
        let mut values = vec![json::at(record, key)];
        if child_kind {
            values.push(json::at(&snapshot, key));
        }
        for value in values {
            let normalized = json::lower(&json::text_of(value));
            if normalized.is_empty() {
                continue;
            }
            keys.push(format!("account-user:{normalized}"));
            if let Some(member_id) = normalized
                .split_once("__")
                .map(|(member_id, _)| member_id)
                .filter(|member_id| !member_id.is_empty())
            {
                keys.push(format!("member:{member_id}"));
            }
        }
    }
    keys
}

fn roster_identity_keys(member: &Value) -> Vec<String> {
    let mut keys = Vec::new();
    for key in ["email", "verifiedEmail", "verified_email"] {
        let normalized = json::lower(&json::text_of(json::at(member, key)));
        if !normalized.is_empty() {
            keys.push(format!("email:{normalized}"));
        }
    }
    for key in ["id", "memberId", "member_id", "userId", "chatgptUserId"] {
        let normalized = json::lower(&json::text_of(json::at(member, key)));
        if !normalized.is_empty() {
            keys.push(format!("member:{normalized}"));
        }
    }
    for key in ["accountUserId", "account_user_id"] {
        let normalized = json::lower(&json::text_of(json::at(member, key)));
        if normalized.is_empty() {
            continue;
        }
        keys.push(format!("account-user:{normalized}"));
        if let Some(member_id) = normalized
            .split_once("__")
            .map(|(member_id, _)| member_id)
            .filter(|member_id| !member_id.is_empty())
        {
            keys.push(format!("member:{member_id}"));
        }
    }
    keys
}

/// 最新完整成员名单中的同一身份必须邮箱精确一致；双方都有稳定成员 ID 时至少一个精确命中。
pub(crate) fn member_matches_child_exact(child: &Value, member: &Value) -> bool {
    let child_email = json::lower_at(child, "email");
    let member_email = json::lower_at(member, "email");
    if child_email.is_empty() || member_email.is_empty() || child_email != member_email {
        return false;
    }
    let child_keys = identity_keys(child, true);
    let member_keys = roster_identity_keys(member);
    let child_stable = child_keys
        .iter()
        .filter(|key| !key.starts_with("email:"))
        .collect::<Vec<_>>();
    let member_stable = member_keys
        .iter()
        .filter(|key| !key.starts_with("email:"))
        .collect::<Vec<_>>();
    child_stable.is_empty()
        || member_stable.is_empty()
        || child_stable.iter().any(|key| member_stable.contains(key))
}

fn records_share_identity(left: &Value, right: &Value) -> bool {
    let left_keys = identity_keys(left, false);
    let right_keys = identity_keys(right, true);
    left_keys
        .iter()
        .any(|key| right_keys.iter().any(|other| other == key))
}

fn imported_owner_token(st: &State, mother: &Value, child: &Value, workspace_id: &str) -> String {
    let email = json::lower_at(child, "email");
    if email.is_empty() || workspace_id.is_empty() {
        return String::new();
    }
    let team_id = json::text(mother, "team");
    for candidate in &st.children {
        if json::lower_at(candidate, "email") != email
            || !model::is_child_member_of_team(candidate, &team_id)
            || !managers::child_is_workspace_owner(candidate, mother)
        {
            continue;
        }
        if let Some(token) = managers::workspace_token_for(candidate, workspace_id)
            .or_else(|| managers::workspace_token_for(candidate, &team_id))
        {
            let access_token = json::text(&token, "accessToken");
            if managers::team_token_details(&access_token, workspace_id).is_some() {
                return access_token;
            }
        }
    }
    for owner in json::arr(mother, "ownerAccounts") {
        let access_token = json::text(owner, "accessToken");
        if json::lower_at(owner, "email") == email
            && managers::team_token_details(&access_token, workspace_id).is_some()
        {
            return access_token;
        }
    }
    let access_token = json::text(mother, "accessToken");
    if json::lower_at(mother, "email") == email
        && managers::team_token_details(&access_token, workspace_id).is_some()
    {
        return access_token;
    }
    String::new()
}

async fn query_members_with_managers(ctx: &Ctx, st: &State, mother_id: &str, query: &str) -> Value {
    let mut attempted = None;
    let mut contexts = managers::team_manager_contexts(st, mother_id, "");
    contexts.sort_by_key(|context| json::s(context, "managerSource") != "team_primary");
    for manager in contexts {
        let mut result = upstream::query_all_workspace_members(ctx, &manager, query).await;
        if json::ok(&result) {
            match crate::join::pending_invitations(ctx, &manager).await {
                Ok(invites) => json::set(&mut result, "invitations", json!(invites)),
                Err(error) => {
                    result = json::fail(
                        json::status(&error),
                        "invitations_failed",
                        &format!("邀请同步失败：{}", json::text(&error, "message")),
                    );
                }
            }
        }
        let retry = managers::manager_retryable(&result, true);
        attempted = Some(result);
        if !retry {
            break;
        }
    }
    match attempted {
        Some(result) => result,
        None => {
            let mut result = json::fail(
                401,
                "workspace_owner_token_required",
                "没有可用的 Team 管理令牌",
            );
            json::set(&mut result, "items", json!([]));
            json::set(&mut result, "total", json!(0));
            result
        }
    }
}

pub(crate) fn child_is_banned(child: &Value) -> bool {
    json::text(child, "banStatus") == "banned" || json::text(child, "status") == "banned"
}

fn confirmed_ban(evidence: &Value) -> bool {
    !json::ok(evidence)
        && (["code", "errorCode", "errorReason"].iter().any(|key| {
            matches!(
                json::s(evidence, key),
                "account_banned" | "account_deactivated"
            )
        }) || json::at(evidence, "banned").as_bool() == Some(true)
            || matches!(
                json::s(evidence, "message"),
                "OpenAI 账号已被停用或封禁"
                    | "Your account has been deactivated."
                    | "Your account has been banned."
            ))
}

fn record_ban(record: &mut Value, team: &str, source: &str, evidence: &Value) -> bool {
    if !confirmed_ban(evidence) {
        return false;
    }
    let detected_ms = json::ms_at(evidence, "detectedAt")
        .unwrap_or_else(|| i64::try_from(gateway_fleet_kit::now_ms()).unwrap_or(i64::MAX));
    let detected_at = json::iso_from_ms(detected_ms);
    if json::ms_at(record, "banConfirmedAt").is_none_or(|previous| detected_ms > previous) {
        json::set(record, "banConfirmedAt", json!(detected_at));
    }
    if json::s(record, "banStatus") == "banned"
        && json::truthy(json::at(record, "bannedAt"))
        && !json::text(record, "banReason").is_empty()
        && json::at(record, "banEvidence").is_object()
    {
        return false;
    }
    let reason = "OpenAI 账号已被停用或封禁";
    let status = json::int(evidence, "status").or_else(|| json::int(evidence, "httpStatus"));
    json::set(record, "banStatus", json!("banned"));
    if !json::truthy(json::at(record, "bannedAt")) {
        json::set(record, "bannedAt", json!(detected_at));
    }
    if json::text(record, "banReason").is_empty() {
        json::set(record, "banReason", json!(reason));
    }
    if !json::at(record, "banEvidence").is_object() {
        let mut sanitized = json!({"teamId":team,"source":source,"status":status,
            "code":"account_banned","message":reason,"detectedAt":detected_at});
        let request_id = json::text(evidence, "requestId");
        if !request_id.is_empty() {
            json::set(&mut sanitized, "requestId", json!(request_id));
        }
        json::set(record, "banEvidence", sanitized);
    }
    true
}

pub(crate) fn mark_child_banned(
    st: &mut State,
    child_id: &str,
    mother_id: &str,
    evidence: &Value,
) -> bool {
    let team = st.mother(mother_id).map_or_else(
        || {
            st.child(child_id).map_or_else(String::new, |child| {
                let current = json::text(child, "team");
                if !current.is_empty() {
                    return model::canonical_team_id(child);
                }
                json::arr(child, "workspaceHistory")
                    .iter()
                    .find(|entry| {
                        json::s(entry, "status") == "active"
                            && json::truthy(json::at(entry, "team"))
                    })
                    .map_or_else(String::new, model::canonical_team_id)
            })
        },
        model::canonical_team_id,
    );
    let source = evidence
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("team_quota_probe");
    let mut changed = false;
    st.update_child(child_id, |child| {
        changed = record_ban(child, &team, source, evidence);
        if changed {
            json::set(child, "status", json!("banned"));
        }
    });
    if changed {
        st.add_history(
            "检测到封号",
            "已记录成员封禁，停止自动探测和授权",
            "partial",
            &Value::Null,
        );
    }
    changed
}

pub(crate) fn mark_mother_banned(
    st: &mut State,
    mother_id: &str,
    source: &str,
    evidence: &Value,
) -> bool {
    let mut changed = false;
    st.update_mother(mother_id, |mother| {
        let team = json::text(mother, "team");
        changed = record_ban(mother, &team, source, evidence);
        if changed {
            json::set(mother, "accountStatus", json!("banned"));
            json::set(mother, "recoveryBlocked", json!("account_banned"));
        }
    });
    if changed {
        st.add_history(
            "记录母号封禁",
            "已记录母号封禁，停止自动探测和授权",
            "partial",
            &Value::Null,
        );
    }
    changed
}

pub(crate) fn mother_owner_email_set(mother: &Value) -> Vec<String> {
    let mut emails = Vec::new();
    for key in ["email", "primaryOwnerEmail"] {
        let email = json::lower_at(mother, key);
        if !email.is_empty() && !emails.contains(&email) {
            emails.push(email);
        }
    }
    emails
}

pub(crate) fn owner_accounts_have_child_owner(mother: &Value, exclude_email: &str) -> bool {
    let mother_emails = mother_owner_email_set(mother);
    let skip = json::lower(exclude_email);
    json::arr(mother, "ownerAccounts").iter().any(|owner| {
        let email = json::lower_at(owner, "email");
        !email.is_empty() && email != skip && !mother_emails.iter().any(|item| item == &email)
    })
}

pub(crate) fn should_promote_joined_child(st: &State, mother: &Value, child: &Value) -> bool {
    if json::at(&st.settings, "promoteJoinedAccounts").as_bool() == Some(false) {
        return false;
    }
    let email = json::lower_at(child, "email");
    if email.is_empty() {
        return false;
    }
    let members = json::arr(mother, "members");
    if members
        .iter()
        .find(|member| active_member(member) && json::lower_at(member, "email") == email)
        .is_some_and(|current| policy::is_owner_role(json::at(current, "role")))
    {
        return true;
    }
    if policy::has_additional_child_owner(members, &mother_owner_email_set(mother), &email) {
        return false;
    }
    !owner_accounts_have_child_owner(mother, &email)
}

pub(crate) fn workspace_member_count(mother: &Value, fallback: i64) -> i64 {
    let count = json::arr(mother, "members")
        .iter()
        .filter(|member| active_member(member))
        .count();
    if count > 0 {
        count as i64
    } else {
        fallback.max(1)
    }
}

pub(crate) fn member_is_protected(member: &Value, mother: &Value) -> bool {
    let role_text = json::text(member, "role");
    let role = normalized_role(&role_text);
    let email = json::lower_at(member, "email");
    if json::s(mother, "rotationMode") == "fixed" {
        let primary_email =
            json::lower(&first_truthy_text(mother, &["primaryOwnerEmail", "email"]));
        let primary_owner = model::primary_owner_record(mother);
        let mut primary_user_id = first_truthy_text(primary_owner, &["chatgptUserId"]);
        if primary_user_id.is_empty() {
            primary_user_id = json::text(mother, "chatgptUserId");
        }
        if !primary_email.is_empty() && email == primary_email {
            return true;
        }
        if !primary_user_id.is_empty() && json::text(member, "id") == primary_user_id {
            return true;
        }
    }
    email.is_empty() && matches!(role.as_str(), "account-owner" | "owner")
}

pub(crate) fn apply_mother_subscription(st: &mut State, mother_id: &str, subscription: &Value) {
    if !subscription.is_object() {
        return;
    }
    let Some(mother) = st.mother(mother_id).cloned() else {
        return;
    };
    let remote_used =
        numeric_value(json::at(subscription, "seatsInUse")).map_or(0.0, |value| value.max(0.0));
    let visible_members = model::workspace_visible_member_count(st, &mother) as f64;
    let reservations = model::seat_claim_reservations(st, &mother);
    let claimed = json::num(&reservations, "default").unwrap_or(0.0)
        + json::num(&reservations, "prolite").unwrap_or(0.0);
    let effective_used = remote_used.max(visible_members) + claimed;
    let entitled =
        numeric_value(json::at(subscription, "seatsEntitled")).map(|value| value.max(0.0));
    let used = entitled.map_or(effective_used, |maximum| effective_used.min(maximum));
    let mut snapshot = subscription.clone();
    if json::text(&snapshot, "fetchedAt").is_empty() {
        json::set(&mut snapshot, "fetchedAt", json!(json::now_iso()));
    }
    st.update_mother(mother_id, |mother| {
        json::set(mother, "subscription", snapshot.clone());
        json::set(mother, "seatSnapshot", snapshot.clone());
        json::set(
            mother,
            "seats",
            json::at(&snapshot, "seatsEntitled").clone(),
        );
        json::set(mother, "used", json!(used));
    });
}

pub(crate) fn seat_admission_snapshot(st: &State, mother_id: &str) -> Value {
    let Some(mother) = st.mother(mother_id) else {
        return json!({ "seatsEntitled": null, "seatsInUse": null });
    };
    let snapshot = truthy_value(mother, "seatSnapshot")
        .or_else(|| truthy_value(mother, "subscription"))
        .unwrap_or_else(|| json!({}));
    let mut result = if snapshot.is_object() {
        snapshot
    } else {
        json!({})
    };
    let remote_used = numeric_value(json::at(&result, "seatsInUse")).map(|value| value.max(0.0));
    let visible_members = model::workspace_visible_member_count(st, mother);
    let seats_entitled = if json::at(&result, "seatsEntitled").is_null() {
        json::at(mother, "seats").clone()
    } else {
        json::at(&result, "seatsEntitled").clone()
    };
    let seats_in_use = match remote_used {
        Some(remote) => json!(remote.max(visible_members as f64)),
        None => {
            if visible_members > 0 {
                json!(visible_members)
            } else {
                Value::Null
            }
        }
    };
    json::set(&mut result, "seatsEntitled", seats_entitled);
    json::set(&mut result, "seatsInUse", seats_in_use);
    result
}

fn seat_snapshot_time(st: &State, mother_id: &str) -> Value {
    st.mother(mother_id)
        .and_then(|mother| truthy_value(mother, "seatSnapshot"))
        .map(|snapshot| {
            let fetched_at = json::at(&snapshot, "fetchedAt");
            if json::truthy(fetched_at) {
                fetched_at.clone()
            } else {
                Value::Null
            }
        })
        .unwrap_or(Value::Null)
}

/// 母号记录里上次成功的订阅快照；必须有席位上限与分类容量才能作为补位/选座位的回退
fn cached_subscription_snapshot(mother: &Value) -> Option<(Value, Value)> {
    for key in ["seatSnapshot", "subscription"] {
        let snapshot = json::at(mother, key);
        if !snapshot.is_object() || numeric_value(json::at(snapshot, "seatsEntitled")).is_none() {
            continue;
        }
        if json::arr(snapshot, "seatCapacity").is_empty() {
            continue;
        }
        let snapshot_at = ["fetchedAt", "usageUpdatedAt"]
            .into_iter()
            .map(|field| json::at(snapshot, field).clone())
            .find(json::truthy)
            .unwrap_or(Value::Null);
        return Some((snapshot.clone(), snapshot_at));
    }
    None
}

/// 用刚读到的成员列表重算快照里的使用量与母号 used，保留快照里的席位上限
fn apply_member_usage_snapshot(
    st: &mut State,
    mother_id: &str,
    snapshot: &Value,
    members: &[Value],
    checked_at: &str,
) {
    let Some(mother) = st.mother(mother_id).cloned() else {
        return;
    };
    let reconciled = policy::reconcile_member_seat_usage(snapshot, members, checked_at);
    let active_count = members
        .iter()
        .filter(|member| active_member(member))
        .count();
    let claim_count = model::seat_claim_entries_for_workspace(st, &mother).len();
    let seats_entitled = numeric_value(json::at(snapshot, "seatsEntitled"));
    st.update_mother(mother_id, |mother| {
        json::set(mother, "seatSnapshot", reconciled);
        json::set(mother, "used", json!(active_count + claim_count));
        if let Some(entitled) = seats_entitled {
            json::set(mother, "seats", json!(entitled));
        }
    });
}

/// 订阅查询的可用管理员上下文：排除母号、已封禁管理员和重复令牌，保持 team_manager_contexts 的顺序
fn admin_subscription_contexts(
    contexts: Vec<Value>,
    mother_email: &str,
    banned_admin_emails: &[String],
) -> Vec<Value> {
    let mother_email = json::lower(mother_email);
    let mut seen_tokens: Vec<String> = Vec::new();
    let mut result = Vec::new();
    for context in contexts {
        if json::s(&context, "managerSource") == "team_primary" {
            continue;
        }
        let email = json::lower_at(&context, "managerEmail");
        if email.is_empty()
            || (!mother_email.is_empty() && email == mother_email)
            || banned_admin_emails.iter().any(|banned| banned == &email)
        {
            continue;
        }
        let token = json::text(&context, "accessToken");
        if token.is_empty() || seen_tokens.iter().any(|seen| seen == &token) {
            continue;
        }
        seen_tokens.push(token);
        result.push(context);
    }
    result
}

/// 先母号（有有效令牌时），失败后依次用可用管理员的令牌查订阅；都失败返回最后一次失败结果
async fn query_subscription_with_fallback(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    allow_credential_login: bool,
    unauthorized_only: bool,
) -> (Value, &'static str) {
    let Some(mother) = st.mother(mother_id).cloned() else {
        return (json::fail(404, "mother_not_found", "母号不存在"), "mother");
    };
    if !managers::mother_is_banned(&mother)
        && managers::team_token_details(
            &json::text(&mother, "accessToken"),
            &json::text(&mother, "accountId"),
        )
        .is_none()
    {
        let _ = managers::recover_team_manager_token(
            ctx,
            st,
            mother_id,
            &json!({ "allowCredentialLogin": allow_credential_login, "primaryOnly": true }),
        )
        .await;
    }
    let mut last_result = Value::Null;
    let mother_now = st.mother(mother_id).cloned().unwrap_or(mother);
    let mother_workspace = json::text(&mother_now, "accountId");
    if !managers::mother_is_banned(&mother_now)
        && managers::team_token_details(&json::text(&mother_now, "accessToken"), &mother_workspace)
            .is_some()
    {
        let mut result = upstream::query_workspace_subscription(ctx, &mother_now).await;
        let should_recover = if unauthorized_only {
            json::status(&result) == 401 || json::text(&result, "message") == "missing_token"
        } else {
            upstream::is_open_ai_auth_failure(&result)
        };
        if should_recover {
            let recovered = managers::recover_team_manager_token(
                ctx,
                st,
                mother_id,
                &json!({
                    "force": true,
                    "allowCredentialLogin": allow_credential_login,
                    "primaryOnly": true,
                }),
            )
            .await;
            if json::ok(&recovered) {
                let mother_retry = st
                    .mother(mother_id)
                    .cloned()
                    .unwrap_or_else(|| mother_now.clone());
                result = upstream::query_workspace_subscription(ctx, &mother_retry).await;
            }
        }
        if json::ok(&result) {
            return (result, "mother");
        }
        last_result = result;
    }
    let mother_now = st.mother(mother_id).cloned().unwrap_or(mother_now);
    let mother_email = json::lower_at(&mother_now, "email");
    let banned_admin_emails = st
        .children
        .iter()
        .filter(|child| child_is_banned(child) || gateway::ban_verdict(child) == "banned")
        .map(|child| json::lower_at(child, "email"))
        .filter(|email| !email.is_empty())
        .collect::<Vec<_>>();
    let contexts = admin_subscription_contexts(
        managers::team_manager_contexts(st, mother_id, ""),
        &mother_email,
        &banned_admin_emails,
    );
    for context in contexts {
        let result = upstream::query_workspace_subscription(ctx, &context).await;
        if json::ok(&result) {
            return (result, "admin");
        }
        let retry = managers::manager_retryable(&result, true);
        last_result = result;
        if !retry {
            break;
        }
    }
    if last_result.is_null() {
        last_result = json::fail(
            401,
            "seat_capacity_unavailable",
            "seat_capacity_unavailable",
        );
    }
    (last_result, "mother")
}

pub(crate) async fn refresh_mother_subscription(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    options: &Value,
) -> Value {
    let allow_credential_login = option_bool(options, "allowCredentialLogin", true);
    let unauthorized_only = option_bool(options, "unauthorizedOnly", false);
    if st.mother(mother_id).is_none() {
        return json::fail(404, "mother_not_found", "母号不存在");
    }
    let (mut result, seat_source) = query_subscription_with_fallback(
        ctx,
        st,
        mother_id,
        allow_credential_login,
        unauthorized_only,
    )
    .await;
    if json::ok(&result) {
        let subscription = json::at(&result, "subscription");
        if subscription.is_object() {
            apply_mother_subscription(st, mother_id, subscription);
        }
        json::set(&mut result, "seatSource", json!(seat_source));
        json::set(
            &mut result,
            "seatSnapshotAt",
            seat_snapshot_time(st, mother_id),
        );
        return result;
    }
    if json::text(&result, "message").is_empty() {
        json::set(&mut result, "message", json!("seat_capacity_unavailable"));
    }
    json::set(&mut result, "seatSource", Value::Null);
    json::set(&mut result, "seatSnapshotAt", Value::Null);
    result
}

// 独立保存完整读回结果，操作过程中的席位预估不能覆盖它
pub(crate) fn save_roster(mother: &mut Value, result: &Value, now: &str) {
    json::set(mother, "lastWorkspaceSyncAt", json!(now));
    json::set(
        mother,
        "lastMembersProbe",
        json!({
            "ok": json::ok(result),
            "message": json::text(result,"message"),
            "status": json::status(result),
            "latencyMs": json::at(result,"latencyMs"),
            "total": json::arr(result,"items").len(),
        }),
    );
    if json::ok(result) {
        json::set(mother, "members", json::at(result, "items").clone());
        json::set(
            mother,
            "officialRoster",
            json!({
                "workspace": json::text(mother,"accountId"),
                "members": json::at(result,"items"),
                "invitations": json::at(result,"invitations"),
                "at":now,
            }),
        );
        json::set(mother, "lastSuccessfulMembersSyncAt", json!(now));
    }
}

pub(crate) async fn read_back(ctx: &Ctx, st: &mut State, mother_id: &str) -> Value {
    let result = query_members_with_managers(ctx, st, mother_id, "").await;
    let now = json::now_iso();
    st.update_mother(mother_id, |mother| save_roster(mother, &result, &now));
    result
}

pub(crate) async fn sync_mother_workspace(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    options: &Value,
) -> Value {
    let Some(mother) = st.mother(mother_id).cloned() else {
        return json::fail(404, "mother_not_found", "母号不存在");
    };
    // 每次同步都记录尝试，只有成功读回的成员名单才能更新最后成功时间
    let record_blocked = |state: &mut State, failure: &Value| {
        state.update_mother(mother_id, |record| {
            save_roster(record, failure, &json::now_iso());
            json::set(record, "managementStatus", json!("unavailable"));
        });
    };
    if managers::needs_ban_review(&mother) {
        let failure = managers::review_required();
        record_blocked(st, &failure);
        return failure;
    }
    if let Some(failure) = managers::recorded_ban_failure(st, mother_id) {
        record_blocked(st, &failure);
        let message = json::text(&failure, "message");
        return json!({
            "ok": false,
            "status": 409,
            "code": "account_banned",
            "message": message,
            "skipped": true,
            "motherId": mother_id,
            "accountId": json::at(&mother, "accountId"),
            "subscription": Value::Null,
            "seatSnapshot": truthy_value(&mother, "seatSnapshot").unwrap_or(Value::Null),
            "members": [],
            "subscriptionResult": {
                "ok": false,
                "status": 409,
                "message": message,
                "seatSource": null,
            },
            "membersResult": {
                "ok": false,
                "status": 409,
                "message": message,
            },
            "seatSource": null,
            "seatSnapshotAt": null,
        });
    }
    let allow_credential_login = option_bool(options, "allowCredentialLogin", true);
    let query = json::text(options, "query");
    if managers::team_manager_context(st, mother_id).is_none() {
        let _ = managers::recover_team_manager_token(
            ctx,
            st,
            mother_id,
            &json!({ "allowCredentialLogin": allow_credential_login }),
        )
        .await;
    }
    if managers::team_manager_context(st, mother_id).is_none() {
        let failure = json!({"ok":false,"status":409,"skipped":true,"code":"management_unavailable","message":"管理凭据不可用，已保留上次同步结果"});
        record_blocked(st, &failure);
        return failure;
    }
    let (subscription_result, seat_source) =
        query_subscription_with_fallback(ctx, st, mother_id, allow_credential_login, false).await;
    let mut members_result = query_members_with_managers(ctx, st, mother_id, "").await;
    if upstream::is_open_ai_auth_failure(&members_result) {
        let recovered = managers::recover_team_manager_token(
            ctx,
            st,
            mother_id,
            &json!({
                "force": true,
                "allowCredentialLogin": allow_credential_login,
            }),
        )
        .await;
        if json::ok(&recovered) {
            members_result = query_members_with_managers(ctx, st, mother_id, "").await;
        }
    }
    let subscription = json::at(&subscription_result, "subscription").clone();
    let members = if json::ok(&members_result) {
        json::arr(&members_result, "items").to_vec()
    } else {
        Vec::new()
    };
    let last_sync = json::now_iso();
    let subscription_probe = json!({
        "ok": json::flag(&subscription_result, "ok"),
        "status": json::at(&subscription_result, "status").clone(),
        "message": json::at(&subscription_result, "message").clone(),
        "latencyMs": json::at(&subscription_result, "latencyMs").clone(),
        "seatSource": json::ok(&subscription_result).then_some(seat_source),
    });
    st.update_mother(mother_id, |mother| {
        let health = policy::management_health(&members_result, &subscription_result);
        json::set(mother, "managementStatus", json!(health));
        json::set(mother, "lastSubscriptionProbe", subscription_probe);
        save_roster(mother, &members_result, &last_sync);
    });
    if json::flag(&members_result, "ok") {
        model::reconcile_seat_claims_with_members(st, mother_id, &json!(members));
        reconcile_missing_workspace_members(st, mother_id, &members);
    }

    let mut resolved_seat_source = Value::Null;
    let mut seat_snapshot_at = Value::Null;
    if subscription.is_object() {
        apply_mother_subscription(st, mother_id, &subscription);
        if json::flag(&subscription_result, "ok") {
            resolved_seat_source = json!(seat_source);
            seat_snapshot_at = seat_snapshot_time(st, mother_id);
        }
    } else if json::flag(&members_result, "ok") {
        if !json::flag(&subscription_result, "ok")
            && let Some((cached, cached_at)) =
                st.mother(mother_id).and_then(cached_subscription_snapshot)
        {
            apply_member_usage_snapshot(st, mother_id, &cached, &members, &last_sync);

            resolved_seat_source = json!("cached");
            seat_snapshot_at = cached_at;
        } else if let Some(mother_now) = st.mother(mother_id).cloned() {
            let snapshot = truthy_value(&mother_now, "seatSnapshot")
                .or_else(|| truthy_value(&mother_now, "subscription"))
                .unwrap_or_else(|| json!({}));
            apply_member_usage_snapshot(st, mother_id, &snapshot, &members, &last_sync);
        }
    }
    let Some(mother) = st.mother(mother_id).cloned() else {
        return json::fail(404, "mother_not_found", "母号不存在");
    };
    let team_id = json::text(&mother, "team");
    let account_id = json::text(&mother, "accountId");
    let active_members = if json::flag(&members_result, "ok") {
        members
            .iter()
            .filter(|member| active_member(member))
            .cloned()
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let child_ids = st
        .children
        .iter()
        .map(|child| json::text(child, "id"))
        .collect::<Vec<_>>();
    for child_id in child_ids {
        let Some(child) = st.child(&child_id).cloned() else {
            continue;
        };
        let email = json::lower_at(&child, "email");
        let Some(member) = active_members.iter().find(|member| {
            !json::lower_at(member, "email").is_empty()
                && !email.is_empty()
                && json::lower_at(member, "email") == email
        }) else {
            continue;
        };
        if member_is_protected(member, &mother) {
            continue;
        }
        let latest_membership = model::latest_membership_history_for(&child, &team_id);
        let retry_at = latest_membership
            .as_ref()
            .and_then(|membership| json::ms_at(membership, "retryAfter"));
        let locally_cooling = latest_membership.as_ref().is_some_and(|membership| {
            matches!(
                json::text(membership, "status").as_str(),
                "kicked" | "cooldown"
            ) && (retry_at.is_some_and(|value| value > json::now_ms())
                || json::at(membership, "rejoinEligible").as_bool() == Some(false))
        });
        if json::text(&child, "status") == "kicked" || locally_cooling {
            continue;
        }
        let existing_membership = model::membership_for(&child, &team_id).is_some();
        let promote_joined = should_promote_joined_child(st, &mother, &child);
        let pending_invite = json::text(&child, "joinStatus") == "invite_pending"
            || json::truthy(json::at(&child, "pendingInviteId"));
        let pending_owner_role = matches!(
            json::text(&child, "joinStatus").as_str(),
            "approved_pending_owner" | "owner_role_failed" | "requested"
        ) || matches!(
            json::text(&child, "ownerRoleStatus").as_str(),
            "pending" | "failed"
        );
        let workspace_token = managers::workspace_token_for(&child, &account_id)
            .or_else(|| managers::workspace_token_for(&child, &team_id));
        let workspace_ready = workspace_token.as_ref().is_some_and(|token| {
            managers::team_token_details(&json::text(token, "accessToken"), &account_id).is_some()
        });
        let member_role = json::at(member, "role").clone();
        let member_seat = json::at(member, "seatType").clone();
        let member_created = json::at(member, "createdTime").clone();
        st.update_child(&child_id, |child| {
            let existing_join_status = json::text(child, "joinStatus");
            let existing_owner_status = json::text(child, "ownerRoleStatus");
            let existing_account_user = json::at(child, "accountUserId").clone();
            let existing_member_id = json::at(child, "memberId").clone();
            let existing_team = json::at(child, "team").clone();
            let existing_joined = json::at(child, "joinedAt").clone();
            if let Some(account_user) = truthy_value(member, "accountUserId") {
                json::set(child, "accountUserId", account_user);
            } else if !existing_account_user.is_null() {
                json::set(child, "accountUserId", existing_account_user);
            }
            if let Some(member_id) = truthy_value(member, "id") {
                json::set(child, "memberId", member_id);
            } else if !existing_member_id.is_null() {
                json::set(child, "memberId", existing_member_id);
            }
            json::set(child, "memberSnapshot", member.clone());
            let (membership_join, membership_owner, membership_joined) = {
                let membership = model::membership_for_mut(child, &team_id, true);
                match membership {
                    Some(membership) => {
                        if !existing_membership && json::truthy(&member_created) {
                            json::set(membership, "joinedAt", member_created);
                        }
                        if !json::truthy(json::at(membership, "source")) {
                            json::set(membership, "source", json!("member_sync"));
                        }
                        let role_value = if json::truthy(&member_role) {
                            member_role
                        } else if json::truthy(json::at(membership, "role")) {
                            json::at(membership, "role").clone()
                        } else {
                            Value::Null
                        };
                        json::set(membership, "role", role_value.clone());
                        let seat_value = policy::observed_seat_type(&member_seat)
                            .map_or(Value::Null, |value| json!(value));
                        let seat_value = if seat_value.is_null()
                            && json::truthy(json::at(membership, "seatType"))
                        {
                            json::at(membership, "seatType").clone()
                        } else {
                            seat_value
                        };
                        json::set(membership, "seatType", seat_value);
                        let role_text = normalized_role(&json::text_of(&role_value));
                        let owner_confirmed =
                            matches!(role_text.as_str(), "owner" | "account-owner");
                        let (join_status, owner_status) = if owner_confirmed {
                            ("owner_confirmed", "applied")
                        } else if promote_joined && (pending_invite || pending_owner_role) {
                            ("approved_pending_owner", "pending")
                        } else {
                            ("member_confirmed", "skipped")
                        };
                        json::set(membership, "joinStatus", json!(join_status));
                        json::set(membership, "ownerRoleStatus", json!(owner_status));
                        if workspace_ready {
                            json::set(membership, "workspaceTokenStatus", json!("ready"));
                        }
                        (
                            join_status.to_owned(),
                            owner_status.to_owned(),
                            json::at(membership, "joinedAt").clone(),
                        )
                    }
                    None => (
                        existing_join_status,
                        existing_owner_status,
                        existing_joined.clone(),
                    ),
                }
            };
            json::set(child, "joinStatus", json!(membership_join));
            json::set(child, "ownerRoleStatus", json!(membership_owner));
            if pending_invite {
                json::set(child, "pendingInviteId", Value::Null);
                json::set(child, "pendingWorkspaceId", Value::Null);
            }
            json::set(child, "ownerRoleError", Value::Null);
            if !json::truthy(&existing_team) {
                json::set(child, "team", json!(team_id));
            }
            if !json::truthy(&existing_joined) && json::truthy(&membership_joined) {
                json::set(child, "joinedAt", membership_joined);
            }
            if !child_is_banned(child) {
                json::set(
                    child,
                    "status",
                    json!(if json::truthy(json::at(child, "accessToken")) {
                        "active"
                    } else {
                        "ready"
                    }),
                );
            }
        });
    }
    let Some(mother) = st.mother(mother_id) else {
        return json::fail(404, "mother_not_found", "母号不存在");
    };
    let used_text = display_or_dash(json::at(mother, "used"));
    let seats_text = display_or_dash(json::at(mother, "seats"));
    let synced = json::ok(&subscription_result) && json::ok(&members_result);
    if synced {
        gateway::reconcile_roster(ctx, st, mother_id, &active_members).await;
    }
    let detail = if synced {
        format!("席位 {used_text} / {seats_text}，成员 {}", members.len())
    } else if json::ok(&members_result) {
        "成员已同步，订阅席位未核实".to_owned()
    } else {
        "成员或邀请同步失败，保留上次快照".to_owned()
    };
    st.add_history(
        "同步空间",
        &detail,
        if synced { "success" } else { "partial" },
        &Value::Null,
    );
    ctx.checkpoint(st).await;
    let normalized_query = json::lower(&query);
    let returned_members = if normalized_query.is_empty() {
        members.clone()
    } else {
        members
            .iter()
            .filter(|member| {
                ["email", "name", "id", "accountUserId"]
                    .into_iter()
                    .any(|key| json::lower_at(member, key).contains(&normalized_query))
            })
            .cloned()
            .collect()
    };
    let subscription_ok = json::flag(&subscription_result, "ok");
    let members_ok = json::flag(&members_result, "ok");
    let ok = subscription_ok && members_ok;
    let failed_result = if subscription_ok {
        &members_result
    } else {
        &subscription_result
    };
    let failed_part = if subscription_ok {
        "Team 成员同步失败"
    } else {
        "Team 订阅席位同步失败"
    };
    let failed_message = json::text(failed_result, "message");
    let mother_now = st.mother(mother_id).cloned().unwrap_or_else(|| json!({}));
    json!({
        "ok": ok,
        "status": if ok {
            200
        } else {
            match json::status(failed_result) {
                0 => 502,
                status => status,
            }
        },
        "message": if ok {
            "ok".to_owned()
        } else if failed_message.is_empty() {
            format!("{failed_part}：unknown_error")
        } else {
            format!("{failed_part}：{failed_message}")
        },
        "motherId": mother_id,
        "accountId": account_id,
        "subscription": if subscription.is_object() { subscription } else { Value::Null },
        "seatSnapshot": truthy_value(&mother_now, "seatSnapshot").unwrap_or(Value::Null),
        "members": returned_members,
        "subscriptionResult": {
            "ok": subscription_ok,
            "status": json::at(&subscription_result, "status").clone(),
            "message": json::at(&subscription_result, "message").clone(),
            "seatSource": resolved_seat_source.clone(),
        },
        "membersResult": {
            "ok": members_ok,
            "status": json::at(&members_result, "status").clone(),
            "message": json::at(&members_result, "message").clone(),
        },
        "seatSource": resolved_seat_source,
        "seatSnapshotAt": seat_snapshot_at,
    })
}

pub(crate) fn reconcile_missing_workspace_members(
    st: &mut State,
    mother_id: &str,
    members: &[Value],
) {
    let Some(mother) = st.mother(mother_id).cloned() else {
        return;
    };
    let team_id = json::text(&mother, "team");
    let active_members = members
        .iter()
        .filter(|member| active_member(member))
        .cloned()
        .collect::<Vec<_>>();
    let child_ids = st
        .children
        .iter()
        .map(|child| json::text(child, "id"))
        .collect::<Vec<_>>();
    for child_id in child_ids {
        let Some(child) = st.child(&child_id) else {
            continue;
        };
        if !model::is_child_member_of_team(child, &team_id)
            || model::seat_claim_for_child(st, &mother, child).is_some()
        {
            continue;
        }
        if active_members
            .iter()
            .any(|member| records_share_identity(member, child))
        {
            continue;
        }
        let banned = gateway::ban_verdict(child) == "banned";
        members::apply_child_workspace_removal(
            st,
            &child_id,
            mother_id,
            &team_id,
            banned,
            &json!({ "reason": "remote_removed" }),
        );
        gateway::mark_pending_release(
            st,
            &child_id,
            mother_id,
            banned,
            &json!({
                "code": "remote_removed",
                "message": "成员已不在 Team，等待处理网关账号",
            }),
        );
        st.add_history(
            "同步成员移除",
            "1 个子号已不在远端成员名单，本地成员关系已同步",
            "success",
            &Value::Null,
        );
    }
    let Some(mother) = st.mother(mother_id).cloned() else {
        return;
    };
    let primary_email = json::lower_at(&mother, "email");
    let owners = json::arr(&mother, "ownerAccounts")
        .iter()
        .filter(|owner| {
            let email = json::lower_at(owner, "email");
            email == primary_email
                || active_members
                    .iter()
                    .any(|member| records_share_identity(member, owner))
                || model::seat_claim_for_child(st, &mother, owner).is_some()
        })
        .cloned()
        .collect::<Vec<_>>();
    st.update_mother(mother_id, |mother| {
        json::set(mother, "ownerAccounts", json!(owners));
    });
}

// 已绑定账号只使用网关的账号和窗口结论，查询失败时保留待核实状态
fn gateway_probe(record: &Value, workspace: &str) -> Option<Value> {
    let summary = json::at(record, "gateway");
    if !summary.is_object()
        || (gateway::summary_known(summary)
            && matches!(json::s(summary, "role"), "missing" | "deleted"))
    {
        return None;
    }
    let verified = gateway::summary_known(summary)
        && !json::flag(summary, "groupMismatch")
        && !json::flag(summary, "workspaceMismatch")
        && !workspace.is_empty()
        && json::s(summary, "workspaceId") == workspace;
    let ok =
        verified && gateway::summary_healthy(summary) && !json::s(summary, "status").is_empty();
    let reason = json::s(summary, "errorReason");
    let credential_error = verified
        && matches!(
            reason,
            "access_token_expired" | "credential_expired" | "credential_invalid"
        );
    let quota = |key| {
        if !verified {
            return Value::Null;
        }
        gateway::current_window(summary, key)
            .map_or(Value::Null, |window| json::at(&window, "remaining").clone())
    };
    let short = quota("5h");
    let week = quota("7d");
    let empty = short.as_f64() == Some(0.0) || week.as_f64() == Some(0.0);
    let quota_status = if !verified || empty != (json::s(summary, "status") == "quota_exhausted") {
        "review"
    } else if empty {
        "exhausted"
    } else if short.is_null() && week.is_null() {
        "unknown"
    } else {
        "available"
    };
    Some(json!({
        "id":json::text(record,"id"), "email":json::text(record,"email"),
        "ok":ok,"status": if ok {200} else if credential_error {401} else {409},
        "authFailure":credential_error,"banned":verified && gateway::summary_banned(summary),
        "message":if !verified {"网关账号待核实"} else if !reason.is_empty() {reason} else {json::s(summary,"status")},
        "quotaSource":"gateway", "quotaStatus":quota_status, "quota5h":short, "quota7d":week,
        "quotaUpdatedAt":json::at(json::at(summary,"quota"),"refreshedAt"),
    }))
}

async fn probe_primary(ctx: &Ctx, st: &mut State, mother_id: &str) -> Option<Value> {
    let mother = st.mother(mother_id)?;
    if let Some(probe) = gateway_probe(mother, json::s(mother, "accountId")) {
        return Some(probe);
    }
    // 管理员的额度与封禁证据只归属于该成员
    let primary = managers::team_manager_contexts(st, mother_id, "")
        .into_iter()
        .find(|manager| json::s(manager, "managerSource") == "team_primary")?;
    let probe = upstream::probe_usage(ctx, &primary).await;
    let reason = if confirmed_ban(&probe) {
        "account_banned"
    } else {
        ""
    };
    if !json::ok(&probe) {
        mark_mother_banned(st, mother_id, "team_owner_probe", &probe);
    }
    st.update_mother(mother_id, |mother| {
        json::set(mother, "lastProbe", probe.clone());
        if !managers::mother_is_banned(mother) {
            merge_object_fields(mother, &policy::quota_health(&probe, reason));
        }
    });
    Some(probe)
}

pub(crate) async fn probe_mother(ctx: &Ctx, st: &mut State, mother_id: &str) -> Value {
    let Some(mother) = st.mother(mother_id).cloned() else {
        return json::fail(404, "mother_not_found", "母号不存在");
    };
    if managers::needs_ban_review(&mother) {
        return managers::review_required();
    }
    if managers::mother_is_banned(&mother) {
        return json!({"ok":false,"status":409,"skipped":true,"code":"account_banned","message":"母号已确认封禁，跳过探测"});
    }
    gateway::refresh_mother_summary(ctx, st, mother_id).await;
    let Some(mut result) = probe_primary(ctx, st, mother_id).await else {
        return json::fail(401, "auth_required", "母号缺少有效授权");
    };
    if st.mother(mother_id).is_some_and(managers::mother_is_banned) {
        return result;
    }
    let workspace = sync_mother_workspace(ctx, st, mother_id, &json!({ "force": true })).await;
    if upstream::is_open_ai_auth_failure(&result)
        && json::ok(&workspace)
        && let Some(retried) = probe_primary(ctx, st, mother_id).await
    {
        result = retried;
    }
    let management_status = policy::management_health(
        json::at(&workspace, "membersResult"),
        json::at(&workspace, "subscriptionResult"),
    );
    st.update_mother(mother_id, |mother| {
        json::set(mother, "lastCheck", json!(json::now_iso()));
        json::set(mother, "managementStatus", json!(management_status));
    });
    let Some(mother) = st.mother(mother_id) else {
        return json::fail(404, "mother_not_found", "母号不存在");
    };
    if let Some(object) = workspace.as_object() {
        for key in [
            "seatSnapshot",
            "members",
            "membersResult",
            "subscriptionResult",
        ] {
            if let Some(value) = object.get(key) {
                json::set(&mut result, key, value.clone());
            }
        }
    }
    json::set(
        &mut result,
        "subscriptionOk",
        json!(json::flag(json::at(&workspace, "subscriptionResult"), "ok")),
    );
    json::set(
        &mut result,
        "membersOk",
        json!(json::flag(json::at(&workspace, "membersResult"), "ok")),
    );
    for key in ["seatSource", "seatSnapshotAt"] {
        let value = json::at(&workspace, key);
        if !value.is_null() {
            json::set(&mut result, key, value.clone());
        }
    }
    let account_status = if json::s(&result, "quotaSource") == "gateway" {
        json::at(json::at(mother, "gateway"), "status").clone()
    } else {
        json::at(mother, "accountStatus").clone()
    };
    json::set(&mut result, "accountStatus", account_status);
    json::set(
        &mut result,
        "managementStatus",
        json::at(mother, "managementStatus").clone(),
    );
    json::set(
        &mut result,
        "banReason",
        truthy_value(mother, "banReason").unwrap_or(Value::Null),
    );
    result
}

pub(crate) fn selected_kick_window(st: &State, mother: &Value) -> String {
    let configured = model::normalize_kick_window(json::at(&st.settings, "kickWindow"), "5h");
    if configured == "time" {
        return "time".to_owned();
    }
    if json::text(mother, "rotationMode") == "rotating" {
        return "7d".to_owned();
    }
    configured
}

fn quota_exhausted(result: &Value, window: &str) -> bool {
    if window == "time" || !json::truthy(json::at(result, "ok")) {
        return false;
    }
    let selected = if window == "7d" {
        json::at(result, "secondary")
    } else {
        json::at(result, "primary")
    };
    let used = json::at(selected, "usedPercent");
    !used.is_null() && json::num_of(used).is_some_and(|value| value >= 100.0)
}

pub(crate) fn quota_retry_after(st: &State, child: &Value, window: &str) -> Option<String> {
    let now_ms = json::now_ms();
    if window == "time" {
        let hours = model::normalize_kick_after_hours(json::at(&st.settings, "kickAfterHours"), 12);
        return Some(json::iso_from_ms(
            now_ms.saturating_add(
                hours
                    .saturating_mul(60)
                    .saturating_mul(60)
                    .saturating_mul(1000),
            ),
        ));
    }
    gateway::exhausted_until(json::at(child, "gateway"), window)
}

pub(crate) fn quota_kick_reason(_child: &Value, window: &str) -> String {
    if window == "time" {
        return "time_elapsed".to_owned();
    }
    if window == "7d" {
        "quota_7d".to_owned()
    } else {
        "quota_5h".to_owned()
    }
}

pub(crate) fn time_kick_expired(
    st: &State,
    child: &Value,
    team_id: &str,
    after_hours: i64,
) -> bool {
    let membership = model::membership_for(child, team_id);
    let joined_at = membership
        .and_then(|membership| truthy_value(membership, "joinedAt"))
        .or_else(|| {
            if json::text(child, "team") == team_id {
                truthy_value(child, "joinedAt")
            } else {
                None
            }
        });
    let Some(joined_at) = joined_at else {
        return false;
    };
    let Some(joined_ms) = json::parse_ms(&json::text_of(&joined_at)) else {
        return false;
    };
    let hours = model::normalize_kick_after_hours(&json!(after_hours), 12);
    let deadline = joined_ms.saturating_add(
        hours
            .saturating_mul(60)
            .saturating_mul(60)
            .saturating_mul(1000),
    );
    let _ = st;
    json::now_ms() >= deadline
}

fn quota_member_field(
    child: &Value,
    membership: Option<&Value>,
    key: &str,
    should_update: bool,
) -> Value {
    membership
        .and_then(|membership| {
            let value = json::at(membership, key);
            (!value.is_null()).then(|| value.clone())
        })
        .or_else(|| {
            if should_update {
                let value = json::at(child, key);
                (!value.is_null()).then(|| value.clone())
            } else {
                None
            }
        })
        .unwrap_or(Value::Null)
}

pub(crate) fn apply_quota_result(
    st: &mut State,
    child_id: &str,
    result: &Value,
    team_id: &str,
    window: &str,
    options: &Value,
) {
    let Some(mut child) = st.child(child_id).cloned() else {
        return;
    };
    let create_membership = json::truthy(json::at(options, "createMembership"));
    let should_update_account = team_id.is_empty() || json::text(&child, "team") == team_id;
    let checked_at = json::now_iso();
    json::set(&mut child, "lastQuotaCheckAt", json!(checked_at));
    if should_update_account {
        json::set(&mut child, "lastProbe", result.clone());
    }
    let primary = json::at(result, "primary");
    let secondary = json::at(result, "secondary");
    let has_primary = !json::at(primary, "usedPercent").is_null();
    let has_secondary = !json::at(secondary, "usedPercent").is_null();
    let has_measured = has_primary || has_secondary;
    let membership_before = if team_id.is_empty() {
        None
    } else {
        model::membership_for(&child, team_id).cloned()
    };
    let previous_snapshot = json::at(&child, "quotaSnapshot").clone();
    let child_quota5h = json::at(&child, "quota5h").clone();
    let child_quota7d = json::at(&child, "quota7d").clone();
    let previous_quota5h = membership_before
        .as_ref()
        .and_then(|membership| {
            let value = json::at(membership, "quota5h");
            (!value.is_null()).then(|| value.clone())
        })
        .or_else(|| {
            if should_update_account && !child_quota5h.is_null() {
                Some(child_quota5h)
            } else {
                None
            }
        })
        .unwrap_or(Value::Null);
    let previous_quota7d = membership_before
        .as_ref()
        .and_then(|membership| {
            let value = json::at(membership, "quota7d");
            (!value.is_null()).then(|| value.clone())
        })
        .or_else(|| {
            if should_update_account && !child_quota7d.is_null() {
                Some(child_quota7d)
            } else {
                None
            }
        })
        .unwrap_or(Value::Null);
    let next_quota5h = if has_primary {
        let remaining =
            (100.0 - json::num(primary, "usedPercent").unwrap_or(0.0)).clamp(0.0, 100.0);
        json!(remaining)
    } else {
        previous_quota5h
    };
    let next_quota7d = if has_secondary {
        let remaining =
            (100.0 - json::num(secondary, "usedPercent").unwrap_or(0.0)).clamp(0.0, 100.0);
        json!(remaining)
    } else {
        previous_quota7d
    };
    let primary_has_reset = !json::at(primary, "resetAfterSeconds").is_null();
    let secondary_has_reset = !json::at(secondary, "resetAfterSeconds").is_null();
    let next_reset5h = if primary_has_reset {
        json::at(primary, "resetAfterSeconds").clone()
    } else {
        quota_member_field(
            &child,
            membership_before.as_ref(),
            "quota5hResetAfterSeconds",
            should_update_account,
        )
    };
    let next_reset7d = if secondary_has_reset {
        json::at(secondary, "resetAfterSeconds").clone()
    } else {
        quota_member_field(
            &child,
            membership_before.as_ref(),
            "quota7dResetAfterSeconds",
            should_update_account,
        )
    };
    let primary_has_reset_at = json::truthy(json::at(primary, "resetAt"));
    let secondary_has_reset_at = json::truthy(json::at(secondary, "resetAt"));
    let next_reset_at5h = if primary_has_reset_at {
        json::at(primary, "resetAt").clone()
    } else if primary_has_reset {
        json::num(primary, "resetAfterSeconds").map_or_else(
            || {
                quota_member_field(
                    &child,
                    membership_before.as_ref(),
                    "quota5hResetAt",
                    should_update_account,
                )
            },
            |seconds| {
                json!(json::iso_from_ms(
                    json::now_ms().saturating_add((seconds as i64).saturating_mul(1000))
                ))
            },
        )
    } else {
        quota_member_field(
            &child,
            membership_before.as_ref(),
            "quota5hResetAt",
            should_update_account,
        )
    };
    let next_reset_at7d = if secondary_has_reset_at {
        json::at(secondary, "resetAt").clone()
    } else if secondary_has_reset {
        json::num(secondary, "resetAfterSeconds").map_or_else(
            || {
                quota_member_field(
                    &child,
                    membership_before.as_ref(),
                    "quota7dResetAt",
                    should_update_account,
                )
            },
            |seconds| {
                json!(json::iso_from_ms(
                    json::now_ms().saturating_add((seconds as i64).saturating_mul(1000))
                ))
            },
        )
    } else {
        quota_member_field(
            &child,
            membership_before.as_ref(),
            "quota7dResetAt",
            should_update_account,
        )
    };
    let snapshot_at = json::now_iso();
    let next_snapshot = if has_measured {
        let previous_primary = json::at(&previous_snapshot, "primary");
        let previous_secondary = json::at(&previous_snapshot, "secondary");
        let primary_snapshot = if has_primary {
            primary.clone()
        } else if json::truthy(previous_primary) {
            previous_primary.clone()
        } else if json::truthy(primary) {
            primary.clone()
        } else {
            json!({})
        };
        let secondary_snapshot = if has_secondary {
            secondary.clone()
        } else if json::truthy(previous_secondary) {
            previous_secondary.clone()
        } else if json::truthy(secondary) {
            secondary.clone()
        } else {
            json!({})
        };
        json!({
            "primary": primary_snapshot,
            "secondary": secondary_snapshot,
            "source": truthy_value(result, "source").unwrap_or_else(|| json!("wham/usage")),
            "updatedAt": snapshot_at,
        })
    } else {
        previous_snapshot
    };
    if should_update_account {
        if has_primary {
            json::set(&mut child, "quota5h", next_quota5h.clone());
        }
        if has_secondary {
            json::set(&mut child, "quota7d", next_quota7d.clone());
        }
        if primary_has_reset {
            json::set(&mut child, "quota5hResetAfterSeconds", next_reset5h.clone());
        }
        if secondary_has_reset {
            json::set(&mut child, "quota7dResetAfterSeconds", next_reset7d.clone());
        }
        if primary_has_reset || primary_has_reset_at {
            json::set(&mut child, "quota5hResetAt", next_reset_at5h.clone());
        }
        if secondary_has_reset || secondary_has_reset_at {
            json::set(&mut child, "quota7dResetAt", next_reset_at7d.clone());
        }
        if has_measured {
            json::set(&mut child, "quotaSnapshot", next_snapshot.clone());
            json::set(
                &mut child,
                "quotaUpdatedAt",
                json::at(&next_snapshot, "updatedAt").clone(),
            );
        }
    }
    let mut membership = if team_id.is_empty() {
        None
    } else {
        model::membership_for_mut(&mut child, team_id, create_membership)
    };
    if let Some(entry) = membership.as_deref_mut() {
        json::set(entry, "lastProbe", result.clone());
    }
    if let Some(membership) = membership.filter(|_| has_measured) {
        let previous_membership_snapshot = json::at(membership, "quotaSnapshot").clone();
        let previous_primary = json::at(&previous_membership_snapshot, "primary");
        let previous_secondary = json::at(&previous_membership_snapshot, "secondary");
        let primary_snapshot = if has_primary {
            primary.clone()
        } else if json::truthy(previous_primary) {
            previous_primary.clone()
        } else if json::truthy(primary) {
            primary.clone()
        } else {
            json!({})
        };
        let secondary_snapshot = if has_secondary {
            secondary.clone()
        } else if json::truthy(previous_secondary) {
            previous_secondary.clone()
        } else if json::truthy(secondary) {
            secondary.clone()
        } else {
            json!({})
        };
        let membership_at = json::now_iso();
        let membership_snapshot = json!({
            "primary": primary_snapshot,
            "secondary": secondary_snapshot,
            "source": truthy_value(result, "source").unwrap_or_else(|| json!("wham/usage")),
            "updatedAt": membership_at,
        });
        json::set(membership, "quota5h", next_quota5h);
        json::set(membership, "quota7d", next_quota7d);
        json::set(membership, "quotaSnapshot", membership_snapshot.clone());
        json::set(
            membership,
            "quotaUpdatedAt",
            json::at(&membership_snapshot, "updatedAt").clone(),
        );
        json::set(membership, "quota5hResetAfterSeconds", next_reset5h);
        json::set(membership, "quota7dResetAfterSeconds", next_reset7d);
        if primary_has_reset || primary_has_reset_at {
            json::set(membership, "quota5hResetAt", next_reset_at5h);
        }
        if secondary_has_reset || secondary_has_reset_at {
            json::set(membership, "quota7dResetAt", next_reset_at7d);
        }
        json::set(
            membership,
            "quotaSource",
            truthy_value(result, "source").unwrap_or_else(|| json!("wham/usage")),
        );
        json::set(
            membership,
            "quotaStatus",
            json!(if quota_exhausted(result, window) {
                "exhausted"
            } else if json::truthy(json::at(result, "ok")) {
                "available"
            } else {
                "unknown"
            }),
        );
        json::set(membership, "quotaStatusWindow", json!(window));
    }
    let banned = child_is_banned(&child);
    if !banned && should_update_account && quota_exhausted(result, window) {
        json::set(&mut child, "status", json!("exhausted"));
    } else if !banned && should_update_account && (has_primary || has_secondary) {
        let membership_after = if team_id.is_empty() {
            None
        } else {
            model::membership_for(&child, team_id)
        };
        let quota5h = membership_after
            .and_then(|membership| {
                let value = json::at(membership, "quota5h");
                (!value.is_null()).then(|| value.clone())
            })
            .or_else(|| {
                let value = json::at(&child, "quota5h");
                (!value.is_null()).then(|| value.clone())
            });
        let quota7d = membership_after
            .and_then(|membership| {
                let value = json::at(membership, "quota7d");
                (!value.is_null()).then(|| value.clone())
            })
            .or_else(|| {
                let value = json::at(&child, "quota7d");
                (!value.is_null()).then(|| value.clone())
            });
        let remaining = [quota5h, quota7d]
            .into_iter()
            .flatten()
            .filter_map(|value| json::num_of(&value))
            .collect::<Vec<_>>();
        let threshold = json::num(&st.settings, "threshold");
        let minimum = remaining
            .iter()
            .copied()
            .reduce(|left, right| left.min(right));
        let below_threshold = minimum
            .zip(threshold)
            .is_some_and(|(value, limit)| value <= limit);
        if below_threshold {
            json::set(&mut child, "status", json!("warning"));
        } else if json::truthy(json::at(result, "ok")) {
            json::set(&mut child, "status", json!("active"));
        }
    }
    st.update_child(child_id, |target| {
        *target = child;
    });
}

/// 检测一个成员在该 Team 的额度与授权；Team AT 被拒时先用 RT 续期，再按停止标记与退避决定是否用账密重登。
/// `mother` 是本轮检测时的母号快照；成员不存在时返回 `None`
fn skipped_banned_member_row(child: &Value, team_id: &str) -> Value {
    let mut reason = json::text(child, "banReason");
    if reason.is_empty() {
        reason = "OpenAI 账号已被停用或封禁".to_owned();
    }
    let mut row = json!({
        "id": json::at(child, "id").clone(),
        "email": json::at(child, "email").clone(),
        "team": team_id,
        "ok": false,
        "status": 409,
        "banned": true,
        "banReason": reason,
        "probeSkipped": true,
        "tokenRecovery": {
            "attempted": false,
            "ok": false,
            "status": 409,
            "code": "account_banned",
            "message": "此前已确认封禁，未再恢复凭据或探测",
        },
    });
    describe_check_row(&mut row);
    row
}

pub(crate) async fn check_member(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    mother: &Value,
    child_id: &str,
    kick_window: &str,
) -> Option<Value> {
    let team_id = json::text(mother, "team");
    let account_id = json::text(mother, "accountId");
    let child = st.child(child_id).cloned()?;
    if child_is_banned(&child) {
        return Some(skipped_banned_member_row(&child, &team_id));
    }
    if managers::needs_ban_review(&child) {
        return Some(
            json!({"id":child_id,"team":team_id,"ok":false,"status":409,"probeSkipped":true,"code":"ban_review","message":"成员身份待核实，已跳过检测"}),
        );
    }
    if let Some(mut row) = gateway_probe(&child, &account_id) {
        json::set(&mut row, "team", json!(team_id));
        return Some(row);
    }
    let workspace_token = managers::workspace_token_for(&child, &account_id)
        .or_else(|| managers::workspace_token_for(&child, &team_id));
    let imported_token = imported_owner_token(st, mother, &child, &account_id);
    let quota_token = workspace_token
        .as_ref()
        .map(|token| json::text(token, "accessToken"))
        .filter(|token| !token.is_empty())
        .unwrap_or(imported_token);
    let mut result = upstream::probe_usage(ctx, &probe_account(&quota_token, &account_id)).await;
    let auth_failure = json::status(&result) != 0 && upstream::is_open_ai_auth_failure(&result);
    let mut token_recovery = Value::Null;
    let mut liveness = Value::Null;
    let initial_ban_message = upstream::explicit_account_ban_message(&[&result]);
    if initial_ban_message.is_empty()
        && !json::flag(&result, "ok")
        && !policy::is_challenge(&result)
    {
        liveness =
            upstream::probe_account_liveness(ctx, &probe_account(&quota_token, &account_id)).await;
    }
    let liveness_ban_message = upstream::explicit_account_ban_message(&[&liveness]);
    if initial_ban_message.is_empty()
        && liveness_ban_message.is_empty()
        && upstream::is_open_ai_auth_failure(&result)
    {
        token_recovery = auth::renew_unauthorized_team_token(
            ctx,
            st,
            mother_id,
            child_id,
            &json!({ "allowCredentialLogin": true }),
        )
        .await;
        if json::ok(&token_recovery) {
            let renewed_child = st.child(child_id).cloned().unwrap_or_else(|| child.clone());
            let renewed_token = managers::workspace_token_for(&renewed_child, &account_id)
                .or_else(|| managers::workspace_token_for(&renewed_child, &team_id));
            let renewed_access = renewed_token
                .as_ref()
                .map(|token| json::text(token, "accessToken"))
                .unwrap_or_default();
            result = upstream::probe_usage(ctx, &probe_account(&renewed_access, &account_id)).await;
            if !json::flag(&result, "ok")
                && !policy::is_challenge(&result)
                && upstream::explicit_account_ban_message(&[&result]).is_empty()
            {
                liveness = upstream::probe_account_liveness(
                    ctx,
                    &probe_account(&renewed_access, &account_id),
                )
                .await;
            }
        }
    }
    apply_quota_result(st, child_id, &result, &team_id, kick_window, &Value::Null);
    if json::flag(&result, "ok") {
        clear_recovered_markers(st, child_id, &team_id);
    }
    let mut ban_message = initial_ban_message;
    if ban_message.is_empty() {
        ban_message = liveness_ban_message;
    }
    if ban_message.is_empty() {
        ban_message =
            upstream::explicit_account_ban_message(&[&result, &liveness, &token_recovery]);
    }
    if ![&result, &liveness, &token_recovery]
        .into_iter()
        .any(confirmed_ban)
    {
        ban_message.clear();
    } else if ban_message.is_empty() {
        ban_message = "OpenAI 账号已被停用或封禁".to_owned();
    }
    if !ban_message.is_empty() {
        let recovery_failed = token_recovery.is_object() && !json::ok(&token_recovery);
        mark_child_banned(
            st,
            child_id,
            mother_id,
            &json!({
                "banned":true,
                "source": if recovery_failed { "team_oauth_recovery" } else { "team_quota_probe" },
                "status": if recovery_failed {
                    json::at(&token_recovery, "status").clone()
                } else {
                    json::at(&result, "status").clone()
                },
                "code": if recovery_failed {
                    json::at(&token_recovery, "code").clone()
                } else {
                    json::at(&result, "errorCode").clone()
                },
                "message": ban_message,
            }),
        );
    }
    let membership = st
        .child(child_id)
        .and_then(|child| model::membership_for(child, &team_id));
    let quota5h = membership
        .and_then(|membership| membership.get("quota5h").cloned())
        .unwrap_or(Value::Null);
    let quota7d = membership
        .and_then(|membership| membership.get("quota7d").cloned())
        .unwrap_or(Value::Null);
    let mut row = json!({
        "id": json::at(&child, "id").clone(),
        "email": json::at(&child, "email").clone(),
    });
    if let Some(object) = result.as_object() {
        for (key, value) in object {
            json::set(&mut row, key, value.clone());
        }
    }
    json::set(&mut row, "team", json!(team_id));
    json::set(&mut row, "authFailure", json!(auth_failure));
    json::set(&mut row, "banned", json!(!ban_message.is_empty()));
    json::set(
        &mut row,
        "banReason",
        if ban_message.is_empty() {
            Value::Null
        } else {
            json!(ban_message)
        },
    );
    json::set(
        &mut row,
        "liveness",
        if liveness.is_object() {
            json!({
                "ok": json::flag(&liveness, "ok"),
                "status": json::at(&liveness, "status").clone(),
                "message": json::at(&liveness, "message").clone(),
                "banned": json::flag(&liveness, "banned"),
                "latencyMs": json::at(&liveness, "latencyMs").clone(),
            })
        } else {
            Value::Null
        },
    );
    json::set(
        &mut row,
        "quotaSource",
        json!(if quota_token.is_empty() {
            "team_token_missing"
        } else {
            "team"
        }),
    );
    json::set(&mut row, "quota5h", quota5h);
    json::set(&mut row, "quota7d", quota7d);
    json::set(
        &mut row,
        "tokenRecovery",
        if token_recovery.is_object() {
            json!({
                "attempted": true,
                "ok": json::flag(&token_recovery, "ok"),
                "status": json::at(&token_recovery, "status").clone(),
                "code": truthy_value(&token_recovery, "code").unwrap_or(Value::Null),
                "message": json::at(&token_recovery, "message").clone(),
                "retryAfter": truthy_value(&token_recovery, "retryAfter").unwrap_or(Value::Null),
                "terminal": json::flag(&token_recovery, "terminal"),
                "freeRefreshed": json::at(&token_recovery, "freeRefreshed").clone(),
                "credentialLogin": json::flag(&token_recovery, "credentialLogin"),
                "credentialLoginAttempted": json::truthy(json::at(&token_recovery, "credentialLoginAttempted")),
                "needsInput": json::truthy(json::at(&token_recovery, "needsInput")),
                "browserRequired": json::truthy(json::at(&token_recovery, "browserRequired")),
                "partial": json::truthy(json::at(&token_recovery, "partial")),
                "oauthFallback": truthy_value(&token_recovery, "oauthFallback").unwrap_or(Value::Null),
            })
        } else {
            Value::Null
        },
    );
    Some(row)
}

/// 单独复检一个成员并落盘；母号或成员不存在时返回 `None`
pub(crate) async fn recheck_member(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    child_id: &str,
) -> Option<Value> {
    let mother = st.mother(mother_id).cloned()?;
    let kick_window = selected_kick_window(st, &mother);
    let _ = gateway::refresh_child_summary(ctx, st, mother_id, child_id).await;
    let mut row = check_member(ctx, st, mother_id, &mother, child_id, &kick_window).await?;
    describe_check_row(&mut row);
    ctx.checkpoint(st).await;
    Some(row)
}

/// Team 授权已恢复：清掉自动重登的停止标记与退避，以及已结束的 RS 重新授权结果；仍在跟踪的提交保留
fn clear_recovered_markers(st: &mut State, child_id: &str, team_id: &str) {
    st.update_child(child_id, |child| {
        if model::membership_for(child, team_id).is_none() {
            return;
        }
        let Some(membership) = model::membership_for_mut(child, team_id, false) else {
            return;
        };
        let stale_auth = ["teamAuthTerminal", "teamAuthFailures", "teamAuthRetryAfter"]
            .iter()
            .any(|key| json::truthy(json::at(membership, key)));
        if stale_auth {
            auth::clear_team_auth_failure(membership);
        }
        let marker = json::at(membership, "rsReauth");
        if marker.is_object() && json::s(marker, "status") != "submitted" {
            json::set(membership, "rsReauth", Value::Null);
        }
    });
}

fn minutes_until(iso: &str) -> Option<i64> {
    let at = json::parse_ms(iso)?;
    let remaining = at.saturating_sub(json::now_ms());
    Some(remaining.saturating_add(59_999) / 60_000).filter(|minutes| *minutes > 0)
}

/// 给检测结果行补一句处理说明 `resolution`：自动重登、封禁确认与 RS 重新授权各自的结果
pub(crate) fn describe_check_row(row: &mut Value) {
    let mut parts: Vec<String> = Vec::new();
    let recovery = json::at(row, "tokenRecovery").clone();
    let recovery_code = json::text(&recovery, "code");
    let recovery_message = json::text(&recovery, "message");
    if json::flag(row, "banned") {
        let reason = json::text(row, "banReason");
        if recovery_code == "account_banned" && json::status(&recovery) == 409 {
            parts.push(format!("此前已确认封禁，未再重登：{reason}"));
        } else if recovery_code == "account_banned" {
            parts.push(format!("自动重登时确认封禁：{reason}"));
        } else {
            parts.push(format!("已确认封禁：{reason}"));
        }
    } else if json::flag(&recovery, "attempted") {
        if json::ok(&recovery) {
            let how = if json::flag(&recovery, "credentialLogin") {
                "已自动重新登录 Team OAuth"
            } else {
                "已用 refresh token 自动续期"
            };
            if json::at(row, "ok").as_bool() == Some(true) {
                parts.push(format!("{how}，已恢复"));
            } else {
                parts.push(format!(
                    "{how}，但复检仍失败：{}",
                    json::text(row, "message")
                ));
            }
        } else if recovery_code == "team_auth_manual_required" {
            parts.push(recovery_message);
        } else if recovery_code == "team_auth_retry_backoff" {
            let wait = minutes_until(&json::text(&recovery, "retryAfter"))
                .map_or_else(String::new, |minutes| format!("，约 {minutes} 分钟后再试"));
            parts.push(format!("{recovery_message}{wait}"));
        } else {
            let mut text = format!("自动重登失败：{recovery_message}");
            if json::flag(&recovery, "terminal") {
                text.push_str("；已停止自动重登，需人工处理");
            } else if let Some(minutes) = minutes_until(&json::text(&recovery, "retryAfter")) {
                text.push_str(&format!("；约 {minutes} 分钟后再自动重试"));
            }
            parts.push(text);
        }
    }
    let reauth = json::at(row, "rsReauth").clone();
    if reauth.is_object() {
        let message = json::text(&reauth, "message");
        match json::s(&reauth, "outcome") {
            "submitted" => parts.push("已提交 RS 重新授权，完成后自动复检".to_owned()),
            "active" => parts.push("RS 重新授权已在进行中，完成后自动复检".to_owned()),
            _ => parts.push(format!("未提交 RS 重新授权：{message}")),
        }
    }
    json::set(
        row,
        "resolution",
        if parts.is_empty() {
            Value::Null
        } else {
            json!(parts.join("；"))
        },
    );
}

/// 需要人工处理的行：已停止自动重登，或 RS 侧已明确不能自动重新授权
pub(crate) fn row_needs_manual(row: &Value) -> bool {
    if json::flag(row, "banned") {
        return false;
    }
    let recovery = json::at(row, "tokenRecovery");
    let stopped = !json::ok(recovery)
        && (json::flag(recovery, "terminal")
            || json::s(recovery, "code") == "team_auth_manual_required");
    stopped || crate::reauth_link::outcome_needs_manual(json::at(row, "rsReauth"))
}

fn banned_team_check_result(
    st: &State,
    mother_id: &str,
    message: &str,
    manager_recovery: Value,
    gateway_check: Value,
) -> Value {
    let mother = st.mother(mother_id).cloned().unwrap_or_else(|| json!({}));
    let kick_window = selected_kick_window(st, &mother);
    let ban_reason = {
        let reason = json::text(&mother, "banReason");
        if reason.is_empty() {
            "OpenAI 账号已被停用或封禁".to_owned()
        } else {
            reason
        }
    };
    json!({
        "ok": false,
        "status": 409,
        "code": "account_banned",
        "banned": true,
        "skipped": true,
        "message": message,
        "motherId": mother_id,
        "team": json::text(&mother, "team"),
        "ownerProbe": Value::Null,
        "checked": 0,
        "results": [],
        "seatSnapshot": truthy_value(&mother, "seatSnapshot").unwrap_or(Value::Null),
        "members": truthy_value(&mother, "members").unwrap_or_else(|| json!([])),
        "syncOk": false,
        "probesOk": false,
        "renewedTeamTokens": 0,
        "renewedFreeTokens": 0,
        "reloggedTeamAccounts": 0,
        "rsReauthSubmitted": 0,
        "rsReauthInactive": false,
        "manualRequired": 0,
        "kickWindow": kick_window,
        "kickAfterHours": if kick_window == "time" {
            json!(model::normalize_kick_after_hours(
                json::at(&st.settings, "kickAfterHours"),
                12
            ))
        } else {
            Value::Null
        },
        "bannedAccounts": [{
            "id": mother_id,
            "email": json::text(&mother, "email"),
            "reason": ban_reason,
        }],
        "managerRecovery": manager_recovery,
        "gateway": gateway_check,
        "seatSource": Value::Null,
    })
}

fn management_unavailable_check_result(
    st: &State,
    mother_id: &str,
    message: &str,
    manager_recovery: Value,
    gateway_check: Value,
) -> Value {
    let mut result =
        banned_team_check_result(st, mother_id, message, manager_recovery, gateway_check);
    json::set(&mut result, "code", json!("management_unavailable"));
    json::set(&mut result, "banned", json!(false));
    json::set(&mut result, "managementUnavailable", json!(true));
    json::set(&mut result, "bannedAccounts", json!([]));
    result
}

pub(crate) async fn check_team(ctx: &Ctx, st: &mut State, mother_id: &str) -> Value {
    let Some(existing) = st.mother(mother_id).cloned() else {
        return json::fail(404, "mother_not_found", "母号不存在");
    };
    if managers::needs_ban_review(&existing) {
        return managers::review_required();
    }
    if let Some(recovery) = managers::recorded_ban_failure(st, mother_id) {
        let gateway_check = json::at(&existing, "gateway").clone();
        return banned_team_check_result(
            st,
            mother_id,
            "母号已记录封禁且没有可用管理员，已跳过检测",
            recovery,
            gateway_check,
        );
    }
    let gateway_check = gateway::hydrate_team(ctx, st, mother_id).await;
    if let Some(recovery) = managers::recorded_ban_failure(st, mother_id) {
        return banned_team_check_result(
            st,
            mother_id,
            "网关已确认母号封禁且没有可用管理员，已记录封禁并跳过检测",
            recovery,
            gateway_check,
        );
    }
    let manager_recovery = managers::recover_team_manager_token(
        ctx,
        st,
        mother_id,
        &json!({ "allowCredentialLogin": false }),
    )
    .await;
    if managers::team_manager_context(st, mother_id).is_none() {
        return management_unavailable_check_result(
            st,
            mother_id,
            "管理凭据不可用，已跳过同步与探测",
            manager_recovery,
            gateway_check,
        );
    }
    let workspace = sync_mother_workspace(
        ctx,
        st,
        mother_id,
        &json!({ "allowCredentialLogin": false }),
    )
    .await;
    if !json::ok(&workspace) && upstream::is_open_ai_auth_failure(&workspace) {
        return management_unavailable_check_result(
            st,
            mother_id,
            "空间同步认证失败，已跳过后续探测",
            manager_recovery,
            gateway_check,
        );
    }
    if !json::ok(json::at(&workspace, "membersResult")) {
        return json!({"ok":false,"status":207,"motherId":mother_id,"checked":0,"syncOk":false,"code":"roster_unconfirmed","message":"成员名单同步失败，已跳过探测并保留上次快照"});
    }
    let Some(mother) = st.mother(mother_id).cloned() else {
        return json::fail(404, "mother_not_found", "母号不存在");
    };
    let team_id = json::text(&mother, "team");
    let member_ids = st
        .children
        .iter()
        .filter(|child| model::is_child_member_of_team(child, &team_id))
        .map(|child| json::text(child, "id"))
        .collect::<Vec<_>>();
    let owner_probe = probe_primary(ctx, st, mother_id)
        .await
        .unwrap_or(Value::Null);
    if let Some(failure) = managers::recorded_ban_failure(st, mother_id) {
        return banned_team_check_result(
            st,
            mother_id,
            "母号已封禁，跳过后续检测",
            failure,
            gateway_check,
        );
    }
    let management_status = policy::management_health(
        json::at(&workspace, "membersResult"),
        json::at(&workspace, "subscriptionResult"),
    );
    st.update_mother(mother_id, |mother| {
        json::set(mother, "managementStatus", json!(management_status));
    });
    let Some(mother) = st.mother(mother_id).cloned() else {
        return json::fail(404, "mother_not_found", "母号不存在");
    };
    let kick_window = selected_kick_window(st, &mother);
    let mut results = Vec::new();
    for child_id in member_ids {
        if let Some(row) = check_member(ctx, st, mother_id, &mother, &child_id, &kick_window).await
        {
            results.push(row);
        }
    }
    let skipped_banned_members = results
        .iter()
        .filter(|row| json::flag(row, "probeSkipped") && json::flag(row, "banned"))
        .count();
    let reauth = crate::reauth_link::nominate_after_check(ctx, st, mother_id, &mut results).await;
    for row in &mut results {
        if json::at(row, "ok").as_bool() != Some(true)
            || json::flag(row, "banned")
            || json::flag(json::at(row, "tokenRecovery"), "attempted")
        {
            describe_check_row(row);
        }
    }
    let mut banned_removals = Vec::new();
    let mut removal_failures = Vec::new();
    let mut removed_member_ids = Vec::new();
    let mut removed_member_emails = Vec::new();
    for row in &results {
        if !json::flag(row, "banned") {
            continue;
        }
        let child_id = json::text(row, "id");
        let Some(child) = st.child(&child_id).cloned() else {
            continue;
        };
        let verdict = gateway::ban_verdict(&child);
        if crate::refill::awaits_ban_sync(&child)
            || verdict != "banned"
            || !crate::refill::gateway_ban_or_absent(&child)
        {
            removal_failures.push(json!({
                "id": child_id,
                "email": json::text(&child, "email"),
                "ok": false,
                "status": if verdict == "conflict" { 409 } else { 502 },
                "phase": "kick",
                "code": if verdict == "conflict" { "ban_unconfirmed" } else { "gateway_unverified" },
                "message": if verdict == "conflict" {
                    "本地记为封禁，但网关账号正常，未移出；请先核对网关账号状态"
                } else {
                    "网关封禁状态未确认，本轮不移出"
                },
            }));
            continue;
        }
        let outcome = crate::refill::remove_member_safely(
            ctx,
            st,
            mother_id,
            &child_id,
            crate::refill::Removal::Banned,
            &mut removed_member_ids,
            &mut removed_member_emails,
        )
        .await;
        if !json::ok(&outcome) {
            let fatal = json::flag(&outcome, "fatal");
            let mut failure = outcome;
            json::del(&mut failure, "fatal");
            json::set(&mut failure, "id", json!(child_id));
            json::set(&mut failure, "email", json!(json::text(&child, "email")));
            removal_failures.push(failure);
            if fatal {
                break;
            }
            continue;
        }
        if !json::flag(&outcome, "gatewayOk") {
            removal_failures.push(json::at(&outcome, "gatewayFailure").clone());
        }
        banned_removals.push(json!({
            "id": child_id,
            "email": json::text(&child, "email"),
            "memberId": json::at(&outcome, "memberId").clone(),
            "removedAt": json::at(&outcome, "removedAt").clone(),
            "admin": json::flag(&outcome, "admin"),
            "gatewayOk": json::flag(&outcome, "gatewayOk"),
        }));
    }
    let manual_required = results
        .iter()
        .filter(|row| row_needs_manual(row) || json::s(row, "code") == "ban_review")
        .count();
    let successful_renewals = results
        .iter()
        .filter(|row| {
            json::ok(json::at(row, "tokenRecovery")) && json::at(row, "ok").as_bool() == Some(true)
        })
        .cloned()
        .collect::<Vec<_>>();
    let renewed_team_tokens = successful_renewals.len();
    let renewed_free_tokens = successful_renewals
        .iter()
        .filter(|row| json::flag(json::at(row, "tokenRecovery"), "freeRefreshed"))
        .count();
    let relogged_team_accounts = successful_renewals
        .iter()
        .filter(|row| json::flag(json::at(row, "tokenRecovery"), "credentialLogin"))
        .count();
    let banned_accounts = results
        .iter()
        .filter(|row| json::at(row, "banned").as_bool() == Some(true))
        .cloned()
        .collect::<Vec<_>>();
    st.update_mother(mother_id, |mother| {
        json::set(mother, "lastCheck", json!(json::now_iso()));
    });
    let owner_ok = owner_probe.is_null() || json::ok(&owner_probe);
    let probes_ok = owner_ok
        && results
            .iter()
            .all(|row| json::flag(row, "probeSkipped") || json::ok(row));
    let sync_ok = json::flag(&workspace, "ok");
    let failed_probes = results
        .iter()
        .filter(|row| !json::flag(row, "probeSkipped") && !json::ok(row))
        .count();
    let mut renewal_detail = String::new();
    if renewed_team_tokens > 0 {
        renewal_detail = format!("，刷新 {renewed_team_tokens} 个 Team JSON");
        if relogged_team_accounts > 0 {
            renewal_detail.push_str(&format!(
                "，重新完成 {relogged_team_accounts} 个 Team OAuth"
            ));
        }
    }
    let mut failure_detail = String::new();
    if failed_probes > 0 || !sync_ok {
        failure_detail = format!("，失败 {failed_probes} 个");
        if !sync_ok {
            failure_detail.push_str("，Team 同步失败");
        }
    }
    let mother_now = st.mother(mother_id).cloned().unwrap_or_else(|| json!({}));
    let used_text = display_or_dash(json::at(&mother_now, "used"));
    let seats_text = display_or_dash(json::at(&mother_now, "seats"));
    let removed_banned_members = banned_removals.len();
    let pending_removal = banned_accounts.len().saturating_sub(removed_banned_members);
    let banned_detail = if banned_accounts.is_empty()
        && banned_removals.is_empty()
        && removal_failures.is_empty()
    {
        String::new()
    } else {
        format!(
            "，新增封禁 {} 个，安全移出 {} 个，待移出 {} 个",
            banned_accounts.len().saturating_sub(skipped_banned_members),
            removed_banned_members,
            pending_removal
        )
    };
    let checked = results
        .iter()
        .filter(|row| !json::flag(row, "probeSkipped"))
        .count();
    let cleanup_detail = if skipped_banned_members > 0 {
        format!("，跳过历史封禁 {skipped_banned_members} 个")
    } else {
        String::new()
    };
    let mut follow_up_detail = String::new();
    if reauth.submitted > 0 {
        follow_up_detail.push_str(&format!("，提交 RS 重新授权 {} 个", reauth.submitted));
    }
    if manual_required > 0 {
        follow_up_detail.push_str(&format!("，需人工处理 {manual_required} 个"));
    }
    let detail = format!(
        "检测 {} 个子号，席位 {used_text} / {seats_text}{banned_detail}{cleanup_detail}{renewal_detail}{follow_up_detail}{failure_detail}",
        checked
    );
    let mut causes: Vec<String> = Vec::new();
    if !sync_ok {
        let message = json::text(&workspace, "message");
        if !message.is_empty() {
            causes.push(message);
        }
    }
    if !owner_ok {
        causes.push(format!(
            "母号额度检测失败：{}",
            display_or_dash(json::at(&owner_probe, "message"))
        ));
    }
    let message = if causes.is_empty() {
        detail.clone()
    } else {
        format!("{detail}；{}", causes.join("；"))
    };
    st.add_history(
        "额度检测",
        &detail,
        if sync_ok && probes_ok && banned_accounts.is_empty() {
            "success"
        } else {
            "partial"
        },
        &Value::Null,
    );
    ctx.checkpoint(st).await;
    let mother_now = st.mother(mother_id).cloned().unwrap_or_else(|| json!({}));
    let seat_snapshot = truthy_value(&workspace, "seatSnapshot")
        .or_else(|| truthy_value(&mother_now, "seatSnapshot"))
        .unwrap_or(Value::Null);
    let workspace_members = truthy_value(&workspace, "members")
        .or_else(|| truthy_value(&mother_now, "members"))
        .unwrap_or_else(|| json!([]));
    json!({
        "ok": sync_ok && probes_ok,
        "status": if sync_ok && probes_ok { 200 } else { 207 },
        "message": message,
        "motherId": mother_id,
        "team": json::text(&mother_now, "team"),
        "ownerProbe": owner_probe,
        "checked": checked,
        "results": results,
        "seatSnapshot": seat_snapshot,
        "members": workspace_members,
        "syncOk": sync_ok,
        "probesOk": probes_ok,
        "renewedTeamTokens": renewed_team_tokens,
        "renewedFreeTokens": renewed_free_tokens,
        "reloggedTeamAccounts": relogged_team_accounts,
        "rsReauthSubmitted": reauth.submitted,
        "rsReauthInactive": reauth.inactive,
        "manualRequired": manual_required,
        "skippedBannedMembers": skipped_banned_members,
        "pendingRemoval": pending_removal,
        "removedBannedMembers": removed_banned_members,
        "bannedRemovals": banned_removals,
        "removalFailures": removal_failures,
        "kickWindow": kick_window,
        "kickAfterHours": if kick_window == "time" {
            json!(model::normalize_kick_after_hours(
                json::at(&st.settings, "kickAfterHours"),
                12
            ))
        } else {
            Value::Null
        },
        "bannedAccounts": banned_accounts
            .iter()
            .map(|row| json!({
                "id": json::at(row, "id").clone(),
                "email": json::at(row, "email").clone(),
                "reason": json::at(row, "banReason").clone(),
            }))
            .collect::<Vec<_>>(),
        "managerRecovery": manager_recovery,
        "gateway": gateway_check,
        "seatSource": json::at(&workspace, "seatSource").clone(),
    })
}

fn checkable_teams(st: &State) -> (Vec<String>, Vec<Value>) {
    let mut configured = Vec::new();
    let mut skipped = Vec::new();
    for mother in &st.mothers {
        let id = json::text(mother, "id");
        if id.is_empty() || json::text(mother, "accountId").is_empty() {
            continue;
        }
        if managers::needs_ban_review(mother) {
            skipped.push(json!({"motherId":id,"team":json::text(mother,"team"),"reason":"授权结果待核实","code":"ban_review"}));
            continue;
        }
        if managers::team_management_blocked(st, &id) {
            skipped.push(json!({
                "motherId": id,
                "team": json::text(mother, "team"),
                "reason": "母号已记录封禁且没有可用管理员，需要转移 Team",
            }));
            continue;
        }
        if !managers::team_has_management_path(st, &id) {
            skipped.push(json!({"motherId":id,"team":json::text(mother,"team"),"reason":"缺少可用管理凭据","code":"management_unavailable"}));
            continue;
        }
        configured.push(id);
    }
    (configured, skipped)
}

pub(crate) async fn check_all_teams(ctx: &Ctx, st: &mut State, job: &Job) -> Value {
    let (configured, mut skipped) = checkable_teams(st);
    let prefiltered = skipped.len();
    let team_count = configured.len() + prefiltered;
    let total = u64::try_from(configured.len()).unwrap_or(u64::MAX);
    let mut teams = Vec::new();
    let mut cancelled = false;
    for (index, mother_id) in configured.iter().enumerate() {
        if job.cancelled() {
            cancelled = true;
            break;
        }
        job.progress(
            u64::try_from(index).unwrap_or(u64::MAX),
            total,
            &format!("正在检测 {}/{}", index.saturating_add(1), configured.len()),
        );
        let result = check_team(ctx, st, mother_id).await;
        if json::flag(&result, "skipped") {
            skipped.push(json!({"motherId":mother_id,"team":json::at(&result,"team"),"reason":json::at(&result,"message"),"code":json::at(&result,"code")}));
        } else {
            teams.push(result);
        }
        ctx.checkpoint(st).await;
    }
    let skipped_count = skipped.len();
    let processed = teams.len();
    let visited = processed + skipped_count.saturating_sub(prefiltered);
    let checked = teams
        .iter()
        .map(|result| json::int(result, "checked").unwrap_or(0))
        .fold(0_i64, i64::saturating_add);
    let sum = |key: &str| {
        teams
            .iter()
            .map(|result| json::int(result, key).unwrap_or(0))
            .fold(0_i64, i64::saturating_add)
    };
    let banned = teams
        .iter()
        .map(|result| i64::try_from(json::arr(result, "bannedAccounts").len()).unwrap_or(0))
        .fold(0_i64, i64::saturating_add);
    let rs_reauth_submitted = sum("rsReauthSubmitted");
    let manual_required = sum("manualRequired");
    let management_unavailable = skipped
        .iter()
        .filter(|result| json::s(result, "code") == "management_unavailable")
        .count();
    let skipped_members = sum("skippedBannedMembers");
    let reauth_inactive = teams
        .iter()
        .any(|result| json::flag(result, "rsReauthInactive"));
    job.progress(
        u64::try_from(visited).unwrap_or(u64::MAX),
        total,
        &format!("已处理 {visited}/{} 个 Team", configured.len()),
    );
    let failed = teams
        .iter()
        .filter(|result| json::at(result, "ok").as_bool() != Some(true))
        .count();
    let all_skipped = processed == 0 && skipped_count > 0 && !cancelled;
    let mut summary = if all_skipped {
        format!("{skipped_count} 个 Team 已跳过检测，原因见任务详情")
    } else if failed > 0 {
        format!("{failed} 个 Team 未通过检测")
    } else {
        format!("{processed} 个 Team 检测通过")
    };
    if !all_skipped && skipped_count > 0 {
        summary.push_str(&format!("，跳过 Team {skipped_count} 个"));
    }
    if banned > 0 {
        summary.push_str(&format!(
            "，新增封禁 {} 个，待核实移出 {banned} 个",
            banned.saturating_sub(skipped_members)
        ));
    }
    if skipped_members > 0 {
        summary.push_str(&format!("，跳过历史封禁成员 {skipped_members} 个"));
    }
    if management_unavailable > 0 {
        summary.push_str(&format!("，管理凭据均失效 {management_unavailable} 个"));
    }
    if rs_reauth_submitted > 0 {
        summary.push_str(&format!(
            "，已提交 RS 重新授权 {rs_reauth_submitted} 个（完成后自动复检）"
        ));
    }
    if manual_required > 0 {
        summary.push_str(&format!("，需人工处理 {manual_required} 个"));
    }
    if reauth_inactive {
        summary.push_str("，重新授权后台已关闭，未提交 RS 重新授权");
    }
    let mut result = json!({
        "ok": !all_skipped && !configured.is_empty() && failed == 0 && !cancelled,
        "status": if all_skipped {
            409
        } else if failed > 0 || cancelled {
            207
        } else {
            200
        },
        "message": summary,
        "checked": checked,
        "teamCount": team_count,
        "processedCount": processed,
        "succeeded": processed.saturating_sub(failed),
        "failed": failed,
        "bannedCount": banned,
        "newBannedCount": banned.saturating_sub(skipped_members),
        "rsReauthSubmitted": rs_reauth_submitted,
        "manualRequired": manual_required,
        "managementUnavailable": management_unavailable,
        "skippedBannedMembers": skipped_members,
        "pendingRemoval": sum("pendingRemoval"),
        "cancelled": cancelled,
        "skipped": skipped,
        "skippedCount": skipped_count,
        "teams": teams,
    });
    if all_skipped {
        json::set(&mut result, "code", json!("management_unavailable"));
    }
    if cancelled {
        json::set(
            &mut result,
            "message",
            json!(format!(
                "已取消，已检测 {processed}/{} 个 Team",
                configured.len()
            )),
        );
    }
    result
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn roster_survives_partial_reads_and_hides_local_only_accounts() {
        let mut mother =
            json!({"id":"m","accountId":"ws","team":"ws","email":"primary@example.test"});
        let mut state = State::for_test(json!({}), vec![], vec![]);
        state
            .children
            .push(json!({"id":"old","team":"ws","email":"old@example.test","status":"active"}));
        let roster = json!({"ok":true,"items":[{"id":"a","email":"a@example.test","role":"standard-user"}],"invitations":[{"email":"A@example.test"},{"email":"b@example.test"}]});
        save_roster(&mut mother, &roster, "first");
        save_roster(&mut mother, &json!({"ok":false,"items":[]}), "failed");
        let team = model::public_team(&state, &mother);
        assert_eq!(team["lastSync"], "first");
        assert_eq!(mother["lastWorkspaceSyncAt"], "failed");
        assert_eq!(mother["lastSuccessfulMembersSyncAt"], "first");
        assert_eq!(json::arr(&team, "currentAccounts").len(), 2);
        assert_eq!(team["currentAccounts"][1]["status"], "invite_pending");
        save_roster(
            &mut mother,
            &json!({"ok":true,"items":[],"invitations":[]}),
            "empty",
        );
        assert!(json::arr(&model::public_team(&state, &mother), "currentAccounts").is_empty());
    }

    #[test]
    fn banned_rows_explain_where_the_ban_was_confirmed() {
        let mut row = json!({
            "ok": false,
            "banned": true,
            "banReason": "账号已停用",
            "message": "Encountered invalidated oauth token for user, failing request",
            "tokenRecovery": {"attempted": true, "ok": false, "status": 409, "code": "account_banned"},
        });
        describe_check_row(&mut row);
        assert_eq!(row["resolution"], "此前已确认封禁，未再重登：账号已停用");
        row["tokenRecovery"]["status"] = json!(403);
        describe_check_row(&mut row);
        assert_eq!(row["resolution"], "自动重登时确认封禁：账号已停用");
        assert!(!row_needs_manual(&row));
    }

    #[test]
    fn failed_relogin_reports_stop_and_rs_submission() {
        let mut row = json!({
            "ok": false,
            "banned": false,
            "message": "Encountered invalidated oauth token for user, failing request",
            "tokenRecovery": {
                "attempted": true,
                "ok": false,
                "code": "workspace_required",
                "message": "授权页未返回目标 Team 空间",
                "terminal": true,
            },
            "rsReauth": {"outcome": "submitted", "code": "submitted"},
        });
        describe_check_row(&mut row);
        assert_eq!(
            row["resolution"],
            "自动重登失败：授权页未返回目标 Team 空间；已停止自动重登，需人工处理；已提交 RS 重新授权，完成后自动复检"
        );
        assert!(row_needs_manual(&row));
    }

    #[test]
    fn stopped_relogin_and_rs_skips_are_described() {
        let mut row = json!({
            "ok": false,
            "banned": false,
            "tokenRecovery": {
                "attempted": true,
                "ok": false,
                "code": "team_auth_manual_required",
                "message": "Team OAuth 自动重登已停止，需人工处理：无法确认登录返回的账号身份",
                "terminal": true,
            },
            "rsReauth": {
                "outcome": "skipped",
                "code": "attempted",
                "message": "本次异常已自动重新授权过一次，不再重复提交，需人工处理",
            },
        });
        describe_check_row(&mut row);
        assert_eq!(
            row["resolution"],
            "Team OAuth 自动重登已停止，需人工处理：无法确认登录返回的账号身份；未提交 RS 重新授权：本次异常已自动重新授权过一次，不再重复提交，需人工处理"
        );
        assert!(row_needs_manual(&row));
    }

    #[test]
    fn recovered_rows_and_transient_skips_are_not_manual() {
        let mut row = json!({
            "ok": true,
            "banned": false,
            "tokenRecovery": {"attempted": true, "ok": true, "credentialLogin": true},
            "rsReauth": {"outcome": "skipped", "code": "busy", "message": "RS 账号仍有在途请求，本次未提交，下次检测再试"},
        });
        describe_check_row(&mut row);
        assert_eq!(
            row["resolution"],
            "已自动重新登录 Team OAuth，已恢复；未提交 RS 重新授权：RS 账号仍有在途请求，本次未提交，下次检测再试"
        );
        assert!(!row_needs_manual(&row));
    }

    #[test]
    fn cached_snapshot_requires_capacity_and_reports_snapshot_time() {
        let mother = json!({
            "seatSnapshot": {
                "seatsEntitled": 5,
                "seatsInUse": 5,
                "seatCapacity": [{ "type": "default", "paid": 5 }],
                "assigned": { "default": 5 },
                "fetchedAt": "2026-12-15T08:00:00.000Z",
            },
        });
        let (snapshot, snapshot_at) = cached_subscription_snapshot(&mother).unwrap();
        assert_eq!(snapshot_at, "2026-12-15T08:00:00.000Z");
        assert_eq!(snapshot["seatsEntitled"], 5);

        let incomplete = json!({
            "seatSnapshot": { "seatsEntitled": 5, "seatCapacity": [] },
        });
        assert!(cached_subscription_snapshot(&incomplete).is_none());
        let no_entitled = json!({
            "seatSnapshot": { "seatCapacity": [{ "type": "default", "paid": 5 }] },
        });
        assert!(cached_subscription_snapshot(&no_entitled).is_none());
    }

    #[test]
    fn cached_snapshot_reconciles_usage_and_allows_seat_selection() {
        let mother = json!({
            "id": "m1",
            "team": "team-a",
            "accountId": "ws-a",
            "seats": 5,
            "used": 5,
            "seatSnapshot": {
                "seatsEntitled": 5,
                "seatsInUse": 5,
                "seatCapacity": [{ "type": "default", "paid": 5 }],
                "assigned": { "default": 5 },
                "fetchedAt": "2026-12-15T08:00:00.000Z",
            },
        });
        let mut st = State::for_test(json!({}), vec![mother], vec![]);
        let cached = st
            .mother("m1")
            .and_then(cached_subscription_snapshot)
            .unwrap()
            .0;
        let members = vec![
            json!({ "id": "r1", "email": "a@example.com", "role": "member", "seatType": "default" }),
            json!({ "id": "r2", "email": "b@example.com", "role": "member", "seatType": "default" }),
        ];
        apply_member_usage_snapshot(&mut st, "m1", &cached, &members, "2026-12-15T09:00:00.000Z");
        let mother = st.mother("m1").unwrap();
        assert_eq!(mother["used"], 2);
        let snapshot = mother["seatSnapshot"].clone();
        assert_eq!(snapshot["seatsInUse"], 2);
        assert_eq!(snapshot["usageSource"], "members");
        let selection = policy::select_invite_seat_type(&json!("auto"), &snapshot, &json!({}));
        assert_eq!(json::at(&selection, "ok").as_bool(), Some(true));
        assert_eq!(json::s(&selection, "seatType"), "default");
    }

    #[test]
    fn admin_contexts_skip_mother_banned_admins_and_duplicate_tokens() {
        let contexts = vec![
            json!({ "managerSource": "team_primary", "managerEmail": "mother@example.com", "accessToken": "m" }),
            json!({ "managerSource": "team_owner", "managerEmail": "mother@example.com", "accessToken": "m2" }),
            json!({ "managerSource": "team_owner", "managerEmail": "banned@example.com", "accessToken": "b" }),
            json!({ "managerSource": "team_owner", "managerEmail": "admin1@example.com", "accessToken": "a1" }),
            json!({ "managerSource": "free_account_team_owner", "managerEmail": "admin1@example.com", "accessToken": "a1" }),
            json!({ "managerSource": "free_account_team_owner", "managerEmail": "admin2@example.com", "accessToken": "a2" }),
        ];
        let banned = vec!["banned@example.com".to_owned()];
        let filtered = admin_subscription_contexts(contexts, "Mother@Example.com", &banned);
        let emails = filtered
            .iter()
            .map(|context| json::s(context, "managerEmail"))
            .collect::<Vec<_>>();
        assert_eq!(emails, vec!["admin1@example.com", "admin2@example.com"]);
        let tokens = filtered
            .iter()
            .map(|context| json::text(context, "accessToken"))
            .collect::<Vec<_>>();
        assert_eq!(tokens, vec!["a1", "a2"]);
    }

    #[test]
    fn explicit_mother_ban_is_recorded_once_and_projected() {
        let mother = json!({
            "id": "m1",
            "team": "team-a",
            "accountId": "ws-a",
            "email": "mother@example.com",
            "status": "unconfigured",
            "managementStatus": "auth_required",
        });
        let mut st = State::for_test(json!({}), vec![mother], vec![]);
        let evidence = json!({
            "ok": false,
            "status": 403,
            "code": "account_banned",
            "message": "OpenAI 账号已被停用或封禁",
            "accessToken": "must-not-enter-evidence",
        });
        assert!(mark_mother_banned(
            &mut st,
            "m1",
            "team_credential_login",
            &evidence
        ));
        let stored = st.mother("m1").unwrap();
        assert_eq!(stored["banStatus"], "banned");
        assert_eq!(stored["recoveryBlocked"], "account_banned");
        assert_eq!(stored["banReason"], "OpenAI 账号已被停用或封禁");
        assert_eq!(stored["banEvidence"]["source"], "team_credential_login");
        assert_eq!(stored["banEvidence"]["status"], 403);
        assert_eq!(stored["banEvidence"]["code"], "account_banned");
        assert_eq!(stored["banEvidence"]["teamId"], "team-a");
        assert!(!stored["banEvidence"].to_string().contains("must-not"));
        assert!(json::truthy(&stored["bannedAt"]));
        let banned_at = stored["bannedAt"].clone();
        assert!(!mark_mother_banned(
            &mut st,
            "m1",
            "team_owner_probe",
            &json!({ "status": 403, "code": "account_banned" })
        ));
        assert_eq!(st.mother("m1").unwrap()["bannedAt"], banned_at);
        let public = model::public_mother(&st, st.mother("m1").unwrap());
        assert_eq!(public["banStatus"], "banned");
        assert_eq!(public["recoveryBlocked"], "account_banned");
        assert_eq!(public["banEvidence"]["code"], "account_banned");
    }

    #[test]
    fn repeated_ban_confirmation_preserves_first_evidence_and_updates_last_confirmed_at() {
        let mother = json!({
            "id": "m1",
            "team": "team-a",
            "email": "mother@example.com",
        });
        let mut st = State::for_test(json!({}), vec![mother], vec![]);
        assert!(mark_mother_banned(
            &mut st,
            "m1",
            "team_credential_login",
            &json!({
                "status": 403,
                "code": "account_banned",
                "detectedAt": "2026-12-16T00:00:00.000Z",
            })
        ));
        assert!(!mark_mother_banned(
            &mut st,
            "m1",
            "team_quota_probe",
            &json!({
                "status": 403,
                "code": "account_banned",
                "detectedAt": "2026-12-17T00:00:00.000Z",
            })
        ));
        assert!(!mark_mother_banned(
            &mut st,
            "m1",
            "replayed_older_evidence",
            &json!({
                "status": 403,
                "code": "account_banned",
                "detectedAt": "2026-12-15T00:00:00.000Z",
            })
        ));
        let stored = st.mother("m1").unwrap();
        assert_eq!(stored["bannedAt"], "2026-12-16T00:00:00.000Z");
        assert_eq!(stored["banConfirmedAt"], "2026-12-17T00:00:00.000Z");
        assert_eq!(stored["banEvidence"]["source"], "team_credential_login");
        let public = model::public_mother(&st, stored);
        assert_eq!(public["banConfirmedAt"], "2026-12-17T00:00:00.000Z");
    }

    #[test]
    fn exact_member_identity_requires_email_and_matching_stable_id() {
        let child = json!({
            "email": "member@example.com",
            "memberId": "member-1",
            "accountUserId": "member-1__workspace-a",
        });
        assert!(member_matches_child_exact(
            &child,
            &json!({"id":"member-1","email":"MEMBER@example.com"})
        ));
        assert!(member_matches_child_exact(
            &child,
            &json!({"id":"other","accountUserId":"member-1__workspace-a","email":"member@example.com"})
        ));
        assert!(!member_matches_child_exact(
            &child,
            &json!({"id":"other-member","email":"member@example.com"})
        ));
        assert!(!member_matches_child_exact(
            &child,
            &json!({"id":"member-1","email":"other@example.com"})
        ));
        assert!(member_matches_child_exact(
            &json!({"email":"member@example.com"}),
            &json!({"id":"member-1","email":"member@example.com"})
        ));
    }

    #[test]
    fn transient_auth_failures_are_not_recorded_as_account_ban() {
        let mother = json!({
            "id": "m1",
            "team": "team-a",
            "accountId": "ws-a",
            "status": "unconfigured",
        });
        let mut st = State::for_test(json!({}), vec![mother], vec![]);
        assert!(!mark_mother_banned(
            &mut st,
            "m1",
            "team_refresh_token",
            &json!({
                "ok": false,
                "status": 401,
                "code": "token_revoked",
                "message": "Unauthorized",
            })
        ));
        let stored = st.mother("m1").unwrap();
        assert!(stored.get("banStatus").is_none());
        assert!(stored.get("recoveryBlocked").is_none());
        assert!(stored.get("banEvidence").is_none());
    }

    #[test]
    fn checkable_teams_skip_recorded_bans_only_without_unbanned_admin() {
        let mothers = vec![
            json!({
                "id": "healthy",
                "team": "team-healthy",
                "accountId": "ws-healthy",
                "accessToken": "stored",
            }),
            json!({
                "id": "dead",
                "team": "team-dead",
                "accountId": "ws-dead",
                "accessToken": "stored",
                "banStatus": "banned",
                "recoveryBlocked": "account_banned",
            }),
            json!({
                "id": "rescued",
                "team": "team-rescued",
                "accountId": "ws-rescued",
                "accessToken": "stored",
                "banStatus": "banned",
                "recoveryBlocked": "account_banned",
            }),
            json!({
                "id": "missing-workspace",
                "team": "team-missing",
                "banStatus": "banned",
            }),
        ];
        let children = vec![json!({
            "id": "admin",
            "email": "admin@example.com",
            "accessToken":"stored",
            "status": "active",
            "workspaceHistory": [{
                "team": "team-rescued",
                "status": "active",
                "role": "account-owner",
            }],
        })];
        let st = State::for_test(json!({}), mothers, children);
        let (configured, skipped) = checkable_teams(&st);
        assert_eq!(configured, vec!["healthy".to_owned(), "rescued".to_owned()]);
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0]["motherId"], "dead");
        assert_eq!(skipped[0]["team"], "team-dead");
        assert!(json::text(&skipped[0], "reason").contains("封禁"));
    }

    #[test]
    fn skipped_banned_member_keeps_ban_markers_without_new_login() {
        let child = json!({
            "id": "c1",
            "email": "banned@example.com",
            "status": "banned",
            "banStatus": "banned",
            "banReason": "OpenAI 账号已被停用或封禁",
            "bannedAt": "2026-12-16T00:00:00Z",
        });
        let row = skipped_banned_member_row(&child, "team-a");
        assert_eq!(row["banned"], true);
        assert_eq!(row["probeSkipped"], true);
        assert_eq!(row["status"], 409);
        assert_eq!(row["tokenRecovery"]["attempted"], false);
        assert_eq!(row["tokenRecovery"]["code"], "account_banned");
        assert!(json::text(&row, "resolution").contains("此前已确认封禁"));
        assert_eq!(child["banStatus"], "banned");
        assert_eq!(child["bannedAt"], "2026-12-16T00:00:00Z");
    }
}
