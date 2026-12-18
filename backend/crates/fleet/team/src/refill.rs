//! 移除并补满、只补位与定时维护周期
//! 所有 `mother_id` 均为 `State::mothers` 的本地记录 ID；空间键与上游工作区 ID 从母号记录读取。
//!
//! 移除并补满（一个网关）：
//! - 子号封禁：母号或管理员可用时，移出该子号、从网关删除，再从 Free 池（GPT Free 分组）补满；
//! - 管理员封禁：母号可用时，移出管理员、从网关删除、补满，并重新设置一个管理员；母号不可用时不动管理员；
//! - 手动移除并补满按网关账号统计近 24 小时内不同请求的过载，至少两次才轮换普通成员；
//! - 额度耗尽轮换只在定时维护且开启「额度耗尽时移出」时执行，受每日轮转上限约束；被轮换的成员回到 ChatGPT Image。
//!
//! 加入 Team 的账号由网关账号直接转成 Team 成员（换凭据、移入成员分组），没有单独的推送步骤。

use serde_json::{Value, json};

use crate::{
    Job, auth,
    core::{Ctx, State},
    gateway, join, managers, members, model, policy, sync, upstream,
};

mod json {
    pub(crate) use crate::json::*;
}

const ROTATION_STAGES: [(&str, &str); 9] = [
    ("sync", "同步 Team"),
    ("kick", "移出符合条件的账号"),
    ("free_auth", "准备 Free 凭据"),
    ("request", "邀请加入"),
    ("approve", "同意进入"),
    ("team_json", "重新授权受邀账号"),
    ("member", "确认 Team 订阅"),
    ("owner", "设置所有者"),
    ("verify", "复核席位"),
];

fn number_value(number: f64) -> Value {
    if !number.is_finite() {
        return Value::Null;
    }
    if number.fract() == 0.0 && number >= i64::MIN as f64 && number <= i64::MAX as f64 {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "整数且已限制在 i64 可表示范围内"
        )]
        return json!(number as i64);
    }
    json!(number)
}

fn truthy_or(values: &[&Value], fallback: Value) -> Value {
    values
        .iter()
        .copied()
        .find(|value| json::truthy(value))
        .map_or(fallback, Value::clone)
}

fn truthy_or_owned(first: Option<&Value>, second: &Value) -> Value {
    first
        .filter(|value| json::truthy(value))
        .map_or_else(|| second.clone(), Value::clone)
}

fn non_nullish_or(values: &[&Value], fallback: Value) -> Value {
    values
        .iter()
        .copied()
        .find(|value| !value.is_null())
        .map_or(fallback, Value::clone)
}

fn js_number_value(value: Option<&Value>) -> Option<f64> {
    match value {
        None => None,
        Some(Value::Null) => Some(0.0),
        Some(Value::String(value)) if value.trim().is_empty() => Some(0.0),
        Some(value) => json::num_of(value),
    }
}

fn status_or(result: &Value, fallback: u16) -> u16 {
    let status = json::status(result);
    if status == 0 { fallback } else { status }
}

fn message_or(result: &Value, fallback: &str) -> String {
    let message = json::text(result, "message");
    if message.is_empty() {
        fallback.to_owned()
    } else {
        message
    }
}

fn elapsed_ms(started_at: &Value, ended_at_ms: i64) -> i64 {
    let start = started_at
        .as_str()
        .and_then(json::parse_ms)
        .unwrap_or(ended_at_ms);
    ended_at_ms.saturating_sub(start).max(0)
}

fn push_unique(values: &mut Vec<String>, value: &Value) {
    let value = json::text_of(value);
    if !value.is_empty() && !values.iter().any(|current| current == &value) {
        values.push(value);
    }
}

fn push_unique_string(values: &mut Vec<String>, value: &str) {
    let value = value.trim().to_lowercase();
    if !value.is_empty() && !values.iter().any(|current| current == &value) {
        values.push(value);
    }
}

fn merge_object(base: Value, extra: &Value) -> Value {
    let mut merged = base;
    if let Some(extra) = extra.as_object() {
        let target = json::object_of(&mut merged);
        for (key, value) in extra {
            target.insert(key.clone(), value.clone());
        }
    }
    merged
}

/// 批量任务的补位选项：已同步过 Free 池；读取失败时明确标记，不能用旧的池摘要补位
fn refill_pool_options(base: &Value, pool_ok: bool) -> Value {
    let mut options = merge_object(
        if base.is_object() {
            base.clone()
        } else {
            json!({})
        },
        &json!({ "poolSynced": true }),
    );
    if pool_ok {
        json::del(&mut options, "poolUnavailable");
    } else {
        json::set(&mut options, "poolUnavailable", json!(true));
    }
    options
}

// 单空间和全量任务共用一次只读统计。即使任务排队，也按实际移出时间复核窗口。
async fn manual_options(ctx: &Ctx, st: &mut State, options: &Value, pool: Option<&Value>) -> Value {
    let mut prepared = options.clone();
    if json::flag(options, "rotateOverloaded") && !json::flag(options, "skipKick") {
        match gateway::overload_expiries(ctx).await {
            Ok(expiries) => json::set(&mut prepared, "overloadExpiries", expiries),
            Err(error) => json::set(&mut prepared, "overloadError", error),
        }
    }
    let has_overloads = json::at(&prepared, "overloadExpiries")
        .as_object()
        .is_some_and(|map| !map.is_empty());
    let synced;
    let pool = match pool {
        Some(pool) => pool,
        None if has_overloads => {
            synced = gateway::sync_pool(ctx, st).await;
            &synced
        }
        None => return prepared,
    };
    if has_overloads {
        let check = if json::ok(pool) {
            gateway::image_group(ctx).await.map(|_| ())
        } else {
            Err(json::fail(
                409,
                "pool_unavailable",
                "无法确认 GPT Free 补位分组",
            ))
        };
        if let Err(error) = check {
            json::del(&mut prepared, "overloadExpiries");
            json::set(&mut prepared, "overloadError", error);
        }
    }
    refill_pool_options(&prepared, json::ok(pool))
}

fn overload_cooldown(child: &Value) -> bool {
    json::arr(child, "workspaceHistory").iter().any(|entry| {
        json::s(entry, "reason") == "server_is_overloaded"
            && json::ms_at(entry, "retryAfter").is_some_and(|at| at > json::now_ms())
    })
}

fn overload_member(summary: &Value, workspace: &str) -> bool {
    gateway::summary_known(summary)
        && !gateway::summary_banned(summary)
        && json::s(summary, "role") == "member"
        && !workspace.is_empty()
        && json::s(summary, "workspaceId") == workspace
        && !json::flag(summary, "groupMismatch")
        && !json::flag(summary, "workspaceMismatch")
        && json::arr(summary, "groups").len() == 1
        && gateway::team_plan(json::s(summary, "planType"))
}

fn overload_expiry(summary: &Value, workspace: &str, expiries: &Value) -> Option<i64> {
    if !overload_member(summary, workspace) {
        return None;
    }
    json::ms_at(expiries, json::s(summary, "accountId")).filter(|at| *at > json::now_ms())
}

fn pool_unavailable_failure(status: u16) -> Value {
    json!({
        "id": null,
        "email": "",
        "ok": false,
        "status": status,
        "phase": "pool",
        "code": "pool_unavailable",
        "message": "Free 池分组读取失败，本轮不补位",
    })
}

fn should_record_pool_unavailable(join_target: f64) -> bool {
    join_target > 0.0
}

fn field_not_false(value: &Value, key: &str) -> bool {
    json::at(value, key).as_bool() != Some(false)
}

fn skipped_team(mother_id: &str, team: &str) -> Value {
    skipped_team_with_reason(mother_id, team, "母号和管理员都已封禁，需要转移 Team")
}

fn skipped_team_with_reason(mother_id: &str, team: &str, reason: &str) -> Value {
    json!({
        "motherId": mother_id,
        "team": team,
        "reason": reason,
    })
}

const MANAGEMENT_UNAVAILABLE_MESSAGE: &str = "母号和管理员都不可用，需要转移 Team";

fn is_management_unavailable(result: &Value) -> bool {
    json::at(result, "skipped").as_bool() == Some(true)
        && json::text(result, "code") == "management_unavailable"
}

fn seat_source_ready(result: &Value) -> bool {
    matches!(json::s(result, "seatSource"), "mother" | "admin")
}

fn all_teams_skipped(processed_teams: usize, skipped_count: usize, cancelled: bool) -> bool {
    !cancelled && processed_teams == 0 && skipped_count > 0
}

fn bulk_cycle_outcome(all_skipped: bool, cancelled: bool, team_failures: bool) -> (bool, u16) {
    (
        !all_skipped && !cancelled && !team_failures,
        if all_skipped {
            409
        } else if cancelled || team_failures {
            207
        } else {
            200
        },
    )
}

fn maintenance_team_failed(checked: &Value, refilled: &Value, management_skipped: bool) -> bool {
    if !field_not_false(checked, "syncOk") {
        return true;
    }
    if management_skipped {
        return false;
    }
    !json::ok(refilled)
}

fn retry_release_failures(retried: &Value) -> Vec<Value> {
    json::arr(retried, "failed")
        .iter()
        .map(|item| {
            json!({
                "id": json::at(item, "id").clone(),
                "email": json::at(item, "email").clone(),
                "ok": false,
                "status": 502,
                "phase": "gateway",
                "code": json::at(item, "code").clone(),
                "message": message_or(item, "网关账号待处理重试失败"),
            })
        })
        .collect()
}

fn ban_block_failure(
    child_id: &str,
    email: &str,
    verdict: &str,
    is_admin: bool,
    management_available: bool,
) -> Option<Value> {
    match verdict {
        "conflict" => Some(json!({
            "id": child_id,
            "email": email,
            "ok": false,
            "status": 409,
            "phase": "kick",
            "code": "ban_unconfirmed",
            "message": "本地记为封禁，但网关账号正常，未移出；请先检测该 Team",
        })),
        "unknown" => Some(json!({
            "id": child_id,
            "email": email,
            "ok": false,
            "status": 502,
            "phase": "kick",
            "code": "gateway_unverified",
            "message": "网关账号状态读取失败，本轮不移出",
        })),
        "banned" if is_admin && !management_available => Some(json!({
            "id": child_id,
            "email": email,
            "ok": false,
            "status": 409,
            "phase": "kick",
            "code": "mother_unavailable",
            "message": "管理员已封禁，但母号不可用，暂不移出（需要恢复母号或转移 Team）",
        })),
        _ => None,
    }
}

pub(crate) fn awaits_ban_sync(child: &Value) -> bool {
    json::flag(child, "banSignal") && !sync::child_is_banned(child)
}

/// 网关明确判定封禁，或账号已被网关删除/不存在，才能按封禁移出成员
pub(crate) fn gateway_ban_or_absent(child: &Value) -> bool {
    let summary = json::at(child, "gateway");
    gateway::summary_banned(summary) || matches!(json::s(summary, "role"), "missing" | "deleted")
}

/// 母号不能进入网关只影响母号分组，不阻断已有管理员执行移除和补位
fn mother_gateway_failure(result: &Value) -> Option<Value> {
    if json::ok(result)
        || matches!(
            json::text(result, "code").as_str(),
            "mother_banned" | "mother_credentials_unavailable"
        )
    {
        return None;
    }
    Some(json!({
        "id": null,
        "email": "",
        "ok": false,
        "status": status_or(result, 502),
        "phase": "mother",
        "code": truthy_or(&[json::at(result, "code")], json!("mother_gateway_failed")),
        "message": message_or(result, "母号放入网关母号分组失败"),
    }))
}

fn needs_gateway_backfill(child: &Value, team: &str) -> bool {
    let summary = json::at(child, "gateway");
    model::is_child_member_of_team(child, team)
        && gateway::ban_verdict(child) == "clear"
        && gateway::summary_known(summary)
        && json::s(summary, "role") != "member"
}

#[derive(Default)]
struct TeamLoginTracker {
    login_ids: Vec<String>,
    relogin_attempts: usize,
}

impl TeamLoginTracker {
    fn note_team_login(&mut self, child_id: &str) {
        if !child_id.is_empty() && !self.login_ids.iter().any(|id| id == child_id) {
            self.login_ids.push(child_id.to_owned());
        }
    }

    fn relogin_allowed(&self, child_id: &str, code: &str, has_credentials: bool) -> bool {
        code == "team_token_missing"
            && has_credentials
            && self.relogin_attempts < 3
            && !self.login_ids.iter().any(|id| id == child_id)
    }

    fn note_relogin(&mut self) {
        self.relogin_attempts = self.relogin_attempts.saturating_add(1);
    }

    fn pending_token_login_allowed(&self, child_id: &str, has_credentials: bool) -> bool {
        !(has_credentials && self.login_ids.iter().any(|id| id == child_id))
    }
}

/// 自动维护选队：只看允许自动维护、有工作区 ID 的 Team；母号与管理员都已封禁的进 skipped
fn maintenance_rotation_teams(st: &State) -> (Vec<Value>, Vec<Value>) {
    let mut automatic = Vec::new();
    let mut skipped = Vec::new();
    for mother in policy::automatic_rotation_teams(&st.mothers, |mother| {
        let id = json::text(mother, "id");
        !id.is_empty() && !json::text(mother, "accountId").is_empty()
    }) {
        let id = json::text(&mother, "id");
        let team = json::text(&mother, "team");
        if managers::needs_ban_review(&mother) {
            skipped.push(skipped_team_with_reason(
                &id,
                &team,
                "授权结果待核实，暂停自动操作",
            ));
            continue;
        }
        if managers::team_management_blocked(st, &id) {
            skipped.push(skipped_team(&id, &team));
            continue;
        }
        automatic.push(mother);
    }
    (automatic, skipped)
}

/// 检测之后是否还能补位：母号未封禁或有未封禁的子号管理员
fn maintenance_refill_allowed(st: &State, mother_id: &str) -> bool {
    st.mother(mother_id)
        .is_some_and(|m| !managers::needs_ban_review(m))
        && !managers::team_management_blocked(st, mother_id)
}

fn active_member_with_email_exact<'a>(members: &'a [Value], email: &str) -> Option<&'a Value> {
    let email = email.to_lowercase();
    members.iter().find(|member| {
        upstream::member_is_active(member)
            && !email.is_empty()
            && json::lower_at(member, "email") == email
    })
}

fn history_has_active_team(child: &Value, team_id: &str) -> bool {
    json::arr(child, "workspaceHistory")
        .iter()
        .any(|entry| json::s(entry, "team") == team_id && json::s(entry, "status") == "active")
}

fn child_has_free_credentials(child: &Value) -> bool {
    json::truthy(json::at(child, "accessToken"))
        || json::truthy(json::at(child, "refreshToken"))
        || (json::truthy(json::at(child, "email")) && json::truthy(json::at(child, "password")))
}

fn is_team_management_account(child: &Value, identities: &Value) -> bool {
    let email = json::lower_at(child, "email");
    if !email.is_empty()
        && json::arr(identities, "emails")
            .iter()
            .any(|candidate| candidate.as_str() == Some(email.as_str()))
    {
        return true;
    }
    let id = json::text(child, "id");
    !id.is_empty()
        && json::arr(identities, "ids")
            .iter()
            .any(|candidate| candidate.as_str() == Some(id.as_str()))
}

#[derive(Clone, Copy)]
enum CandidateAuthMode {
    Normal,
    Backoff,
}

fn candidate_eligible(
    st: &State,
    mother: &Value,
    child: &Value,
    identities: &Value,
    force_free_auth: bool,
    auth_mode: CandidateAuthMode,
) -> bool {
    let team_id = json::s(mother, "team");
    let email = json::lower_at(child, "email");
    if overload_cooldown(child) || sync::child_is_banned(child) || json::flag(child, "banSignal") {
        return false;
    }
    if is_team_management_account(child, identities) {
        return false;
    }
    if json::arr(mother, "members").iter().any(|member| {
        upstream::member_is_active(member) && json::lower_at(member, "email") == email
    }) {
        return false;
    }
    if policy::cross_workspace_membership_conflict(child, mother, &st.mothers).is_some() {
        return false;
    }
    if auth::free_auth_requires_manual_input(child) {
        return false;
    }
    let backoff = auth::free_auth_retry_backoff_active(child);
    match auth_mode {
        CandidateAuthMode::Normal if !force_free_auth && backoff => return false,
        CandidateAuthMode::Backoff if !backoff => return false,
        CandidateAuthMode::Normal | CandidateAuthMode::Backoff => {}
    }
    if !model::can_rejoin_team(child, team_id) {
        return false;
    }
    if model::seat_claim_for_child(st, mother, child).is_some() {
        return false;
    }
    child_has_free_credentials(child) && !history_has_active_team(child, team_id)
}

/// Free 池不可用时补位候选为空，不能拿上次同步留下的旧摘要继续补位
fn refill_candidate_pool(
    st: &State,
    mother: &Value,
    identities: &Value,
    force_free_auth: bool,
    pool_unavailable: bool,
) -> Vec<String> {
    if pool_unavailable {
        return Vec::new();
    }
    st.children
        .iter()
        .filter(|child| {
            gateway::pool_ready(child)
                && !json::arr(json::at(mother, "officialRoster"), "invitations")
                    .iter()
                    .any(|row| json::lower_at(row, "email") == json::lower_at(child, "email"))
                && candidate_eligible(
                    st,
                    mother,
                    child,
                    identities,
                    force_free_auth,
                    CandidateAuthMode::Normal,
                )
        })
        .filter_map(|child| {
            let id = json::text(child, "id");
            (!id.is_empty()).then_some(id)
        })
        .collect()
}

fn exclude_previously_removed_members(
    members: &[Value],
    removed_ids: &[String],
    removed_emails: &[String],
) -> Vec<Value> {
    members
        .iter()
        .filter(|member| {
            let id = json::text_of(json::at(member, "id"));
            let account_user_id = json::text_of(json::at(member, "accountUserId"));
            let email = json::lower_at(member, "email");
            !removed_ids
                .iter()
                .any(|candidate| candidate == &id || candidate == &account_user_id)
                && (email.is_empty() || !removed_emails.iter().any(|candidate| candidate == &email))
        })
        .cloned()
        .collect()
}

async fn query_all_members(ctx: &Ctx, st: &State, mother_id: &str) -> Value {
    let managers = managers::team_manager_contexts(st, mother_id, "");
    if managers.is_empty() {
        return json!({
            "ok": false,
            "status": 401,
            "message": "workspace_owner_token_required",
            "items": [],
            "total": 0,
        });
    }
    let mut last = Value::Null;
    for manager in managers {
        let result = upstream::query_all_workspace_members(ctx, &manager, "").await;
        last = result.clone();
        if !managers::manager_retryable(&result, true) {
            break;
        }
    }
    last
}

fn stage_message(options: &Value, label: &str, stage: &str) -> String {
    let message = json::text(options, "message");
    if !message.is_empty() {
        message
    } else if !label.is_empty() {
        label.to_owned()
    } else {
        stage.to_owned()
    }
}

fn number_text(number: f64) -> String {
    if !number.is_finite() {
        return String::new();
    }
    if number.fract() == 0.0 && number >= i64::MIN as f64 && number <= i64::MAX as f64 {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "整数且已限制在 i64 可表示范围内"
        )]
        return (number as i64).to_string();
    }
    number.to_string()
}

fn max_joins(options: &Value) -> Option<f64> {
    let value = json::at(options, "maxJoins");
    if value.is_null() {
        None
    } else {
        Some(json::num_of(value).unwrap_or(0.0).max(0.0).floor())
    }
}

fn apply_joined_confirmed(child: &mut Value, team_id: &str, joined_member: &Value) {
    let role = truthy_or(&[json::at(joined_member, "role")], json!("standard-user"));
    let joined_as_owner = policy::is_owner_role(&role);
    let joined_at = truthy_or(&[json::at(child, "joinedAt")], json!(json::now_iso()));
    let previous_membership = model::membership_for(child, team_id).cloned();
    let previous = previous_membership.as_ref().unwrap_or(&Value::Null);
    let seat_type = truthy_or(
        &[
            json::at(joined_member, "seatType"),
            json::at(previous, "seatType"),
        ],
        Value::Null,
    );
    let quota_5h = non_nullish_or(
        &[json::at(previous, "quota5h"), json::at(child, "quota5h")],
        Value::Null,
    );
    let quota_7d = non_nullish_or(
        &[json::at(previous, "quota7d"), json::at(child, "quota7d")],
        Value::Null,
    );
    let quota_snapshot = truthy_or(&[json::at(previous, "quotaSnapshot")], Value::Null);
    let quota_updated_at = truthy_or(
        &[
            json::at(previous, "quotaUpdatedAt"),
            json::at(child, "lastQuotaCheckAt"),
        ],
        Value::Null,
    );
    json::set(child, "status", json!("active"));
    json::set(child, "team", json!(team_id));
    json::set(child, "joinedAt", joined_at.clone());
    if json::truthy(joined_member) {
        if json::truthy(json::at(joined_member, "id")) {
            json::set(child, "memberId", json::at(joined_member, "id").clone());
        }
        if json::truthy(json::at(joined_member, "accountUserId")) {
            json::set(
                child,
                "accountUserId",
                json::at(joined_member, "accountUserId").clone(),
            );
        }
        json::set(child, "memberSnapshot", joined_member.clone());
    }
    json::set(
        child,
        "joinStatus",
        json!(if joined_as_owner {
            "owner_confirmed"
        } else {
            "member_confirmed"
        }),
    );
    json::set(
        child,
        "ownerRoleStatus",
        json!(if joined_as_owner {
            "applied"
        } else {
            "skipped"
        }),
    );
    let member_id = truthy_or(
        &[json::at(child, "memberId"), json::at(previous, "memberId")],
        Value::Null,
    );

    let mut membership = previous_membership.unwrap_or_else(|| json!({}));
    json::set(&mut membership, "team", json!(team_id));
    json::set(&mut membership, "joinedAt", joined_at);
    json::set(&mut membership, "status", json!("active"));
    json::set(&mut membership, "role", role);
    json::set(&mut membership, "seatType", seat_type);
    json::set(
        &mut membership,
        "joinStatus",
        json::at(child, "joinStatus").clone(),
    );
    json::set(
        &mut membership,
        "ownerRoleStatus",
        json::at(child, "ownerRoleStatus").clone(),
    );
    json::set(&mut membership, "memberId", member_id);
    json::set(&mut membership, "quota5h", quota_5h);
    json::set(&mut membership, "quota7d", quota_7d);
    json::set(&mut membership, "quotaSnapshot", quota_snapshot);
    json::set(&mut membership, "quotaUpdatedAt", quota_updated_at);
    json::set(&mut membership, "workspaceTokenStatus", json!("ready"));
    json::set(&mut membership, "rejoinEligible", Value::Null);
    json::set(&mut membership, "retryAfter", Value::Null);
    json::set(&mut membership, "reason", Value::Null);

    let history = json::arr(child, "workspaceHistory")
        .iter()
        .filter(|entry| {
            !(json::s(entry, "team") == team_id && json::s(entry, "status") == "active")
        })
        .cloned()
        .collect::<Vec<_>>();
    let mut history = history;
    history.push(membership);
    json::set(child, "workspaceHistory", json!(history));
}

/// 原 `beginRotationProgress`（4498-4511）
pub(crate) fn begin_rotation_progress(st: &mut State, mother_id: &str) {
    let started_at = json::now_iso();
    let steps = ROTATION_STAGES
        .iter()
        .map(|(id, label)| {
            json!({
                "id": id,
                "label": label,
                "status": "pending",
                "startedAt": null,
                "endedAt": null,
                "durationMs": null,
            })
        })
        .collect::<Vec<_>>();
    st.update_mother(mother_id, |mother| {
        json::set(
            mother,
            "rotationProgress",
            json!({
                "status": "running",
                "current": "sync",
                "message": "正在同步 Team 席位和成员",
                "account": "",
                "startedAt": started_at,
                "updatedAt": started_at,
                "durationMs": null,
                "steps": steps,
            }),
        );
    });
    update_rotation_progress(
        st,
        mother_id,
        "sync",
        &json!({ "message": "正在同步 Team 席位和成员" }),
    );
}

/// 原 `updateRotationProgress`（4513-4536）
pub(crate) fn update_rotation_progress(
    st: &mut State,
    mother_id: &str,
    stage: &str,
    options: &Value,
) {
    let updated_at = json::now_iso();
    let updated_at_ms = json::now_ms();
    let requested_account = json::at(options, "account").clone();
    st.update_mother(mother_id, |mother| {
        let Some(progress) = mother
            .get_mut("rotationProgress")
            .and_then(Value::as_object_mut)
        else {
            return;
        };
        let label = progress
            .get("steps")
            .and_then(Value::as_array)
            .and_then(|steps| {
                steps.iter().find_map(|step| {
                    (json::s(step, "id") == stage)
                        .then(|| json::text(step, "label"))
                        .filter(|label| !label.is_empty())
                })
            })
            .unwrap_or_default();
        if let Some(steps) = progress.get_mut("steps").and_then(Value::as_array_mut) {
            for step in steps.iter_mut() {
                if json::s(step, "status") == "running" && json::s(step, "id") != stage {
                    json::set(step, "status", json!("completed"));
                    json::set(step, "endedAt", json!(updated_at));
                    json::set(
                        step,
                        "durationMs",
                        json!(elapsed_ms(json::at(step, "startedAt"), updated_at_ms)),
                    );
                }
            }
            if let Some(target) = steps.iter_mut().find(|step| json::s(step, "id") == stage) {
                json::set(target, "status", json!("running"));
                if !json::truthy(json::at(target, "startedAt")) {
                    json::set(target, "startedAt", json!(updated_at));
                }
                json::set(target, "endedAt", Value::Null);
                json::set(target, "durationMs", Value::Null);
            }
        }
        progress.insert("status".to_owned(), json!("running"));
        progress.insert("current".to_owned(), json!(stage));
        progress.insert(
            "message".to_owned(),
            json!(stage_message(options, &label, stage)),
        );
        progress.insert(
            "account".to_owned(),
            if json::truthy(&requested_account) {
                requested_account
            } else {
                json!("")
            },
        );
        progress.insert("updatedAt".to_owned(), json!(updated_at));
    });
}

/// 原 `finishRotationProgress`（4538-4558）
pub(crate) fn finish_rotation_progress(
    st: &mut State,
    mother_id: &str,
    status: &str,
    message: &str,
    summary: &Value,
) {
    let ended_at = json::now_iso();
    let ended_at_ms = json::now_ms();
    st.update_mother(mother_id, |mother| {
        let Some(progress) = mother
            .get_mut("rotationProgress")
            .and_then(Value::as_object_mut)
        else {
            return;
        };
        if let Some(steps) = progress.get_mut("steps").and_then(Value::as_array_mut) {
            for step in steps.iter_mut() {
                match json::s(step, "status") {
                    "running" => {
                        json::set(
                            step,
                            "status",
                            json!(if status == "failed" {
                                "failed"
                            } else {
                                "completed"
                            }),
                        );
                        json::set(step, "endedAt", json!(ended_at));
                        json::set(
                            step,
                            "durationMs",
                            json!(elapsed_ms(json::at(step, "startedAt"), ended_at_ms)),
                        );
                    }
                    "pending" => {
                        json::set(step, "status", json!("skipped"));
                    }
                    _ => {}
                }
            }
        }
        progress.insert("status".to_owned(), json!(status));
        progress.insert("message".to_owned(), json!(message));
        progress.insert("account".to_owned(), json!(""));
        progress.insert("endedAt".to_owned(), json!(ended_at));
        progress.insert("updatedAt".to_owned(), json!(ended_at));
        let started = progress
            .get("startedAt")
            .cloned()
            .unwrap_or_else(|| json!(ended_at));
        progress.insert(
            "durationMs".to_owned(),
            json!(elapsed_ms(&started, ended_at_ms)),
        );
        progress.insert("summary".to_owned(), summary.clone());
    });
}

#[derive(Clone, Copy)]
pub(crate) enum Removal {
    Banned,
    Scheduled,
    Overloaded { expires: i64 },
}

/// 检测与“移除并补满”共用的单成员安全移出链路。
///
/// 只移除一个已确认身份的成员：重新读取完整名单、保护最低成员数与所有者、由另一名有效
/// 管理者调用删除并读回确认，再同步本地记录和网关账号；不执行补位、改分组或提升管理员。
pub(crate) async fn remove_member_safely(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    child_id: &str,
    reason: Removal,
    removed_member_ids: &mut Vec<String>,
    removed_member_emails: &mut Vec<String>,
) -> Value {
    let Some(child) = st.child(child_id).cloned() else {
        return json::fail(404, "member_not_found", "成员记录不存在");
    };
    let email = json::text(&child, "email");
    let banned = matches!(reason, Removal::Banned) || sync::child_is_banned(&child);
    if banned {
        if awaits_ban_sync(&child)
            || gateway::ban_verdict(&child) != "banned"
            || !gateway_ban_or_absent(&child)
        {
            return json!({
                "ok": false,
                "fatal": false,
                "status": 409,
                "phase": "kick",
                "code": "gateway_unverified",
                "message": "封禁移除前复核未通过，未移出成员",
            });
        }
    } else if gateway::ban_verdict(&child) != "clear" {
        return json!({
            "ok": false,
            "fatal": false,
            "status": 409,
            "phase": "kick",
            "code": "member_state_changed",
            "message": "成员状态已变化，未执行轮换移出",
        });
    }
    let Some(mother) = st.mother(mother_id).cloned() else {
        return json!({
            "ok": false,
            "fatal": true,
            "status": 404,
            "phase": "kick",
            "code": "mother_not_found",
            "message": "母号不存在",
        });
    };
    if !json::truthy(json::at(&mother, "accountId"))
        || managers::team_manager_contexts(st, mother_id, &email).is_empty()
    {
        return json!({
            "ok": false,
            "fatal": true,
            "status": 400,
            "phase": "kick",
            "code": "workspace_owner_token_required",
            "message": "没有可用的其他管理者执行移出",
        });
    }
    let latest_members = query_all_members(ctx, st, mother_id).await;
    if json::at(&latest_members, "ok").as_bool() != Some(true) {
        return json!({
            "ok": false,
            "fatal": true,
            "status": status_or(&latest_members, 502),
            "phase": "kick",
            "code": truthy_or(&[json::at(&latest_members, "code")], json!("workspace_members_refresh_failed")),
            "message": message_or(&latest_members, "workspace_members_refresh_failed"),
        });
    }
    let raw_members = json::arr(&latest_members, "items");
    let filtered_members =
        exclude_previously_removed_members(raw_members, removed_member_ids, removed_member_emails);
    st.update_mother(mother_id, |mother| {
        json::set(mother, "members", json!(filtered_members));
    });
    model::reconcile_seat_claims_with_members(st, mother_id, &json!(filtered_members));
    let Some(mother) = st.mother(mother_id).cloned() else {
        return json::fail(404, "mother_not_found", "母号不存在");
    };
    let current_member_count = sync::workspace_member_count(&mother, 1);
    if current_member_count <= 1 {
        return json!({
            "ok": false,
            "fatal": false,
            "status": 409,
            "phase": "kick",
            "code": "minimum_workspace_member_required",
            "message": "至少保留一个工作区成员",
        });
    }
    let matching_members = json::arr(&mother, "members")
        .iter()
        .filter(|member| {
            upstream::member_is_active(member) && sync::member_matches_child_exact(&child, member)
        })
        .collect::<Vec<_>>();
    let member = match matching_members.as_slice() {
        [member] => (*member).clone(),
        [] => {
            return json!({
                "ok": false,
                "fatal": false,
                "status": 502,
                "phase": "kick",
                "code": "member_snapshot_unavailable",
                "message": "最新成员名单未找到唯一匹配的成员",
            });
        }
        _ => {
            return json!({
                "ok": false,
                "fatal": false,
                "status": 409,
                "phase": "kick",
                "code": "member_identity_ambiguous",
                "message": "最新成员名单存在多个同身份成员，未执行移出",
            });
        }
    };
    if !json::truthy(json::at(&member, "id")) {
        return json!({
            "ok": false,
            "fatal": false,
            "status": 502,
            "phase": "kick",
            "code": "member_snapshot_unavailable",
            "message": "最新成员名单缺少成员 ID",
        });
    }
    if !banned && sync::member_is_protected(&member, &mother) {
        return json!({
            "ok": false,
            "fatal": false,
            "status": 403,
            "phase": "kick",
            "code": "protected_workspace_member",
            "message": "受保护的工作区成员不能轮换移出",
        });
    }
    let kick_window = sync::selected_kick_window(st, &mother);
    if let Removal::Overloaded { expires } = reason {
        let workspace = json::s(&mother, "accountId");
        let id = json::s(json::at(&child, "gateway"), "accountId");
        if banned
            || id.is_empty()
            || upstream::member_is_owner(&member, &mother)
            || gateway::is_team_admin(st, mother_id, child_id)
            || !matches!(
                json::lower_at(&member, "role").as_str(),
                "member" | "standard-user" | "standard_user" | "user"
            )
            || json::lower_at(&member, "email") != json::lower_at(&child, "email")
        {
            return json::fail(
                409,
                "overload_member_unconfirmed",
                "过载账号非普通成员或身份已变化",
            );
        }
        let result = gateway::refresh_child_summary(ctx, st, mother_id, child_id).await;
        let current = json::at(&result, "gateway");
        if !json::ok(&result)
            || json::s(current, "accountId") != id
            || expires <= json::now_ms()
            || !overload_member(current, workspace)
        {
            return json::fail(
                409,
                "overload_unconfirmed",
                "过载记录已过期或网关账号已变化，跳过移出",
            );
        }
    } else if !banned && kick_window != "time" {
        // 排队期间额度可能已经重置，按邮箱重新读取当前网关记录
        let result = gateway::refresh_child_summary(ctx, st, mother_id, child_id).await;
        let current = json::at(&result, "gateway");
        if !json::ok(&result)
            || json::s(current, "workspaceId") != json::s(&mother, "accountId")
            || gateway::exhausted_until(current, &kick_window).is_none()
        {
            return json::fail(
                409,
                "quota_unconfirmed",
                "网关未确认当前窗口额度耗尽，已暂停轮换",
            );
        }
    }
    let was_admin = gateway::is_team_admin(st, mother_id, child_id);
    let remote = members::remove_workspace_member(
        ctx,
        st,
        mother_id,
        &member,
        &json!({ "excludeManagerEmail": json::text(&member, "email") }),
    )
    .await;
    if !json::ok(&remote) {
        let roster_unconfirmed = json::s(&remote, "code") == "roster_unconfirmed";
        let mut failure = merge_object(json!({ "id": child_id, "email": email }), &remote);
        json::set(&mut failure, "ok", json!(false));
        json::set(&mut failure, "fatal", json!(roster_unconfirmed));
        json::set(&mut failure, "phase", json!("kick"));
        return failure;
    }
    push_unique(removed_member_ids, json::at(&member, "id"));
    push_unique(removed_member_ids, json::at(&member, "accountUserId"));
    push_unique_string(removed_member_emails, json::s(&member, "email"));
    let member_id = json::at(&member, "id").clone();
    st.update_mother(mother_id, |mother| {
        let kept = json::arr(mother, "members")
            .iter()
            .filter(|item| json::at(item, "id") != &member_id)
            .cloned()
            .collect::<Vec<_>>();
        json::set(mother, "members", json!(kept));
    });
    let claim = match (st.mother(mother_id), st.child(child_id)) {
        (Some(mother), Some(child)) => model::seat_claim_for_child(st, mother, child),
        _ => None,
    };
    if let Some(claim) = claim {
        model::release_seat_claim(st, &claim);
    }
    let removed_at = json::now_iso();
    let Some(child_now) = st.child(child_id) else {
        return json::fail(404, "member_not_found", "成员记录不存在");
    };
    let banned = banned || sync::child_is_banned(child_now);
    let team = st
        .mother(mother_id)
        .map(|mother| json::text(mother, "team"))
        .unwrap_or_default();
    let (retry_after, retry_reason) = match reason {
        _ if banned => (None, "account_banned".to_owned()),
        Removal::Overloaded { expires } => (
            Some(json::iso_from_ms(expires)),
            "server_is_overloaded".to_owned(),
        ),
        _ => (
            sync::quota_retry_after(st, child_now, &kick_window),
            sync::quota_kick_reason(child_now, &kick_window),
        ),
    };
    let rejoin_eligible = !banned && retry_after.is_some();
    st.update_child(child_id, |child| {
        json::set(
            child,
            "status",
            json!(if banned { "banned" } else { "kicked" }),
        );
        json::set(child, "retryReason", json!(retry_reason));
        json::set(child, "rejoinEligible", json!(rejoin_eligible));
        if let Some(membership) = model::membership_for_mut(child, &team, true) {
            json::set(membership, "status", json!("kicked"));
            json::set(membership, "removedAt", json!(removed_at));
            json::set(membership, "reason", json!(retry_reason));
            json::set(membership, "retryAfter", json!(retry_after));
            json::set(membership, "rejoinEligible", json!(rejoin_eligible));
        }
        if model::workspace_id_key(json::s(child, "team")) == model::workspace_id_key(&team) {
            let replacement = json::arr(child, "workspaceHistory")
                .iter()
                .find(|entry| {
                    json::s(entry, "status") == "active" && json::truthy(json::at(entry, "team"))
                })
                .and_then(|entry| entry.get("team"))
                .cloned()
                .unwrap_or(Value::Null);
            json::set(child, "team", replacement);
        }
    });
    if let Some(child_now) = st.child(child_id).cloned() {
        st.update_mother(mother_id, |mother| {
            managers::remove_team_owner_for_child(mother, &child_now);
        });
    }
    st.update_child(child_id, |child| {
        if !banned && json::truthy(json::at(child, "team")) {
            json::set(child, "status", json!("active"));
        }
    });
    if !banned && matches!(reason, Removal::Overloaded { .. }) {
        gateway::mark_pending_release(
            st,
            child_id,
            mother_id,
            false,
            &json!({"code":"image_return_pending","message":"等待回到 ChatGPT Image"}),
        );
        ctx.checkpoint(st).await;
    }
    let released = gateway::release_member(ctx, st, mother_id, child_id, banned).await;
    let gateway_ok = json::ok(&released);
    let gateway_failure = if gateway_ok {
        Value::Null
    } else {
        json!({
            "id": child_id,
            "email": email,
            "ok": false,
            "status": status_or(&released, 502),
            "phase": "gateway",
            "code": truthy_or(&[json::at(&released, "code")], json!("gateway_release_failed")),
            "message": format!(
                "已移出 Team，但网关账号未处理：{}",
                message_or(&released, "gateway_release_failed")
            ),
        })
    };
    ctx.checkpoint(st).await;
    json!({
        "ok": true,
        "removed": true,
        "id": child_id,
        "email": email,
        "memberId": member_id,
        "banned": banned,
        "admin": was_admin,
        "reason": retry_reason,
        "removedAt": removed_at,
        "gatewayOk": gateway_ok,
        "gatewayRelease": released,
        "gatewayFailure": gateway_failure,
    })
}

/// 原 `refillTeam`（4560-4571）
pub(crate) async fn refill_team(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    options: &Value,
) -> Value {
    if st.mother(mother_id).is_none() {
        return json::fail(404, "mother_not_found", "mother_not_found");
    }
    begin_rotation_progress(st, mother_id);
    if json::flag(options, "rotateOverloaded") && !json::flag(options, "poolSynced") {
        let prepared = manual_options(ctx, st, options, None).await;
        return refill_team_internal(ctx, st, mother_id, &prepared).await;
    }
    refill_team_internal(ctx, st, mother_id, options).await
}

/// 保证 Team 有一个可用的子号管理员（被设为所有者的子号）。
/// 已有就不动；没有时母号可用才设置，优先 `preferred`（刚补进来的账号），其次其它未封禁成员，网关账号可用的优先
async fn ensure_team_admin(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    team: &str,
    preferred: &[String],
    admin_removed: bool,
) -> Value {
    if json::at(&st.settings, "promoteJoinedAccounts").as_bool() == Some(false) && !admin_removed {
        return json!({ "ok": true, "action": "disabled" });
    }
    let members = st
        .children
        .iter()
        .filter(|child| {
            model::is_child_member_of_team(child, team)
                && !gateway::child_banned(child)
                && json::s(child, "joinStatus") != "approved_pending_sync"
        })
        .map(|child| json::text(child, "id"))
        .filter(|id| !id.is_empty())
        .collect::<Vec<_>>();
    if members
        .iter()
        .any(|id| gateway::is_team_admin(st, mother_id, id))
    {
        return json!({ "ok": true, "action": "present" });
    }
    let (mother_usable, _) = gateway::management_state(st, mother_id);
    if !mother_usable {
        return if admin_removed {
            json::fail(409, "mother_unavailable", "母号不可用，无法重新设置管理员")
        } else {
            json!({ "ok": true, "action": "skipped" })
        };
    }
    let Some(workspace_id) = st
        .mother(mother_id)
        .map(|mother| json::text(mother, "accountId"))
        .filter(|id| !id.is_empty())
    else {
        return json::fail(400, "workspace_id_required", "Team 缺少工作区 ID");
    };
    let mut candidates = preferred
        .iter()
        .filter(|id| members.contains(id))
        .cloned()
        .collect::<Vec<_>>();
    for id in &members {
        if !candidates.contains(id) {
            candidates.push(id.clone());
        }
    }
    // 网关账号已是可用 Team 成员的优先；排序稳定，同类里保持原顺序
    candidates.sort_by_key(|id| {
        !st.child(id).is_some_and(|child| {
            let summary = json::at(child, "gateway");
            json::s(summary, "role") == "member" && gateway::summary_usable(summary)
        })
    });
    if candidates.is_empty() {
        return if admin_removed {
            json::fail(
                409,
                "admin_candidate_missing",
                "Team 里没有可设为管理员的成员",
            )
        } else {
            json!({ "ok": true, "action": "no_members" })
        };
    }
    let mut last = Value::Null;
    for child_id in candidates.iter().take(3) {
        let promoted =
            members::promote_joined_member_to_owner(ctx, st, mother_id, child_id, &workspace_id)
                .await;
        if !json::ok(&promoted) {
            last = promoted;
            continue;
        }
        let now = json::now_iso();
        st.update_child(child_id, |child| {
            json::set(child, "joinStatus", json!("owner_confirmed"));
            json::set(child, "ownerRoleStatus", json!("applied"));
            json::set(child, "ownerRoleUpdatedAt", json!(now));
            json::set(child, "ownerRoleError", Value::Null);
            if let Some(membership) = model::membership_for_mut(child, team, true) {
                json::set(membership, "joinStatus", json!("owner_confirmed"));
                json::set(membership, "ownerRoleStatus", json!("applied"));
                json::set(membership, "role", json!("account-owner"));
            }
        });
        let child_now = st.child(child_id).cloned().unwrap_or(Value::Null);
        if let Some(token) = managers::workspace_token_for(&child_now, &workspace_id) {
            st.update_mother(mother_id, |mother| {
                managers::upsert_team_owner_from_child(mother, &child_now, &workspace_id, &token);
            });
        }
        let email = json::text(&child_now, "email");
        st.add_history(
            "重新设置管理员",
            &format!("{email} 已设为 {team} 的管理员（所有者）"),
            "success",
            &json!({}),
        );
        ctx.checkpoint(st).await;
        return json!({ "ok": true, "action": "promoted", "id": child_id, "email": email });
    }
    let mut failure = json::fail(
        status_or(&last, 502),
        "admin_promote_failed",
        &format!(
            "设置新管理员失败：{}",
            message_or(&last, "owner_role_failed")
        ),
    );
    if let Some(first) = candidates.first() {
        json::set(&mut failure, "id", json!(first));
    }
    failure
}

struct ManagementEarly<'a> {
    mother_id: &'a str,
    team: &'a str,
    rotate_exhausted: bool,
    mother_usable: bool,
    usable_admins: &'a [String],
    gateway_check: &'a Value,
    gateway_retried: &'a Value,
    mother_gateway: &'a Value,
    workspace: &'a Value,
    kick_failures: &'a [Value],
    join_failures: &'a [Value],
}

async fn management_unavailable_result(
    ctx: &Ctx,
    st: &mut State,
    input: ManagementEarly<'_>,
) -> Value {
    let mother = st
        .mother(input.mother_id)
        .cloned()
        .unwrap_or_else(|| json!({}));
    finish_rotation_progress(
        st,
        input.mother_id,
        "failed",
        MANAGEMENT_UNAVAILABLE_MESSAGE,
        &json!({ "skipped": true, "code": "management_unavailable" }),
    );
    st.add_history(
        "自动补位",
        &format!("{} {MANAGEMENT_UNAVAILABLE_MESSAGE}，已跳过", input.team),
        "partial",
        &json!({}),
    );
    ctx.checkpoint(st).await;
    let mother = st.mother(input.mother_id).cloned().unwrap_or(mother);
    let kick_window = sync::selected_kick_window(st, &mother);
    let kick_after_hours =
        model::normalize_kick_after_hours(json::at(&st.settings, "kickAfterHours"), 12);
    let seats_open = match (
        js_number_value(mother.get("seats")),
        js_number_value(mother.get("used")),
    ) {
        (Some(seats), Some(used)) => number_value((seats - used).max(0.0)),
        _ => Value::Null,
    };
    json!({
        "ok": false,
        "status": 409,
        "code": "management_unavailable",
        "message": MANAGEMENT_UNAVAILABLE_MESSAGE,
        "skipped": true,
        "motherId": input.mother_id,
        "team": input.team,
        "kicked": [],
        "joined": [],
        "acceptedSeats": 0,
        "unfilledSeats": Value::Null,
        "pendingSync": [],
        "kickFailures": input.kick_failures,
        "joinFailures": input.join_failures,
        "rotationLimitSkipped": [],
        "kickWindow": kick_window,
        "kickAfterHours": if kick_window == "time" {
            number_value(kick_after_hours as f64)
        } else {
            Value::Null
        },
        "dailyRotationUsage": model::daily_rotation_budget(&mother),
        "sub2apiPush": {
            "attempted": false,
            "ok": null,
            "status": null,
            "message": null,
            "pushed": 0,
            "failed": 0,
        },
        "rotationProgress": json::at(&mother, "rotationProgress").clone(),
        "seatsInUse": json::at(&mother, "used").clone(),
        "seatsOpen": seats_open,
        "seatSnapshot": truthy_or(
            &[
                json::at(&mother, "seatSnapshot"),
                json::at(input.workspace, "seatSnapshot"),
            ],
            Value::Null,
        ),
        "rotateExhausted": input.rotate_exhausted,
        "management": {
            "motherUsable": input.mother_usable,
            "usableAdmins": input.usable_admins.len(),
        },
        "adminRemoved": false,
        "admin": Value::Null,
        "gateway": {
            "check": input.gateway_check,
            "retried": input.gateway_retried,
            "mother": input.mother_gateway,
            "pool": Value::Null,
            "released": [],
            "adopted": [],
            "relogin": [],
            "deleted": 0,
        },
        "seatSource": json::at(input.workspace, "seatSource").clone(),
        "seatSnapshotAt": json::at(input.workspace, "seatSnapshotAt").clone(),
    })
}

/// 补位只读本次授权后的 RS 账号。名单同步独立更新成员资料。
async fn verify_refill(ctx: &Ctx, st: &State, child_id: &str) -> Result<(), Value> {
    let email = st
        .child(child_id)
        .map(|child| json::lower_at(child, "email"))
        .unwrap_or_default();
    if email.is_empty() {
        return Err(json::fail(
            409,
            "refill_email_missing",
            "补位待确认：缺少账号邮箱",
        ));
    }
    let accounts = gateway::accounts_by_email(ctx, &email).await?;
    let [account] = accounts.as_slice() else {
        return Err(json::fail(
            409,
            "refill_account_missing",
            "重新授权后无法按邮箱唯一匹配网关账号",
        ));
    };
    if json::lower_at(account, "planType") != "team" {
        return Err(json::fail(
            409,
            "team_plan_unconfirmed",
            "重新授权后尚未确认 Team 订阅",
        ));
    }
    if !gateway::refill_verified(account, json::at(&st.settings, "gateway")) {
        return Err(json::fail(
            409,
            "refill_unconfirmed",
            "已确认 Team 订阅，GPT Pro 唯一分组、启用状态或并发权重未通过核验",
        ));
    }
    Ok(())
}

/// 原 `refillTeamInternal`（4573-4996）
pub(crate) async fn refill_team_internal(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    options: &Value,
) -> Value {
    let Some(initial_mother) = st.mother(mother_id).cloned() else {
        return json::fail(404, "mother_not_found", "mother_not_found");
    };
    if managers::needs_ban_review(&initial_mother) {
        return managers::review_required();
    }
    let team = json::s(&initial_mother, "team").to_owned();
    let account_id = json::text(&initial_mother, "accountId");
    let skip_kick = json::flag(options, "skipKick");
    let force_free_auth = json::flag(options, "forceFreeAuth");
    let max_joins = max_joins(options);
    let rotate_exhausted = json::flag(options, "rotateExhausted");
    let pool_synced = json::flag(options, "poolSynced");
    let pool_unavailable_option = json::flag(options, "poolUnavailable");
    if managers::team_management_blocked(st, mother_id) {
        let none = Value::Null;
        let no_admins: Vec<String> = Vec::new();
        return management_unavailable_result(
            ctx,
            st,
            ManagementEarly {
                mother_id,
                team: &team,
                rotate_exhausted,
                mother_usable: false,
                usable_admins: &no_admins,
                gateway_check: &none,
                gateway_retried: &none,
                mother_gateway: &none,
                workspace: &none,
                kick_failures: &[],
                join_failures: &[],
            },
        )
        .await;
    }

    // 0. 令牌与封禁以网关账号为准：母号、管理员、成员
    let gateway_check = gateway::hydrate_team(ctx, st, mother_id).await;
    let mut kick_failures = Vec::new();
    let mut sync_failed = false;

    // B.3 1. 恢复管理凭据并同步空间。
    let _manager_recovery =
        managers::recover_team_manager_token(ctx, st, mother_id, &json!({})).await;
    let mut workspace = sync::sync_mother_workspace(ctx, st, mother_id, &json!({})).await;
    if json::at(&workspace, "ok").as_bool() != Some(true)
        && matches!(json::status(&workspace), 401 | 403)
    {
        let recovery =
            managers::recover_team_manager_token(ctx, st, mother_id, &json!({ "force": true }))
                .await;
        if json::ok(&recovery) {
            workspace = sync::sync_mother_workspace(ctx, st, mother_id, &json!({})).await;
        }
    }
    let member_sync_available = json::ok(&workspace);
    let mut join_failures = Vec::new();
    // A5: 恢复管理凭据并同步成员之后，母号和管理员都不可用则不再踢出或补位
    let (mother_usable_after_sync, usable_admins_after_sync) =
        gateway::management_state(st, mother_id);
    if !mother_usable_after_sync && usable_admins_after_sync.is_empty() {
        let no_mother_gateway = Value::Null;
        return management_unavailable_result(
            ctx,
            st,
            ManagementEarly {
                mother_id,
                team: &team,
                rotate_exhausted,
                mother_usable: mother_usable_after_sync,
                usable_admins: &usable_admins_after_sync,
                gateway_check: &gateway_check,
                gateway_retried: &Value::Null,
                mother_gateway: &no_mother_gateway,
                workspace: &workspace,
                kick_failures: &kick_failures,
                join_failures: &join_failures,
            },
        )
        .await;
    }
    if !member_sync_available {
        let mother = st.mother(mother_id).cloned().unwrap_or(initial_mother);
        let message = message_or(&workspace, "workspace_sync_failed");
        finish_rotation_progress(
            st,
            mother_id,
            "failed",
            &format!("Team 同步失败：{message}"),
            &json!({}),
        );
        let detail = format!(
            "{} 空间同步失败，跳过远端补位：{message}",
            json::s(&mother, "team")
        );
        st.add_history("自动补位", &detail, "partial", &json!({}));
        ctx.checkpoint(st).await;
        return json!({
            "ok": false,
            "status": 207,
            "motherId": mother_id,
            "kicked": [],
            "joined": [],
            "kickFailures": kick_failures,
            "joinFailures": [{
                "ok": false,
                "status": status_or(&workspace, 502),
                "message": message,
            }],
            "seatsInUse": json::at(&mother, "used").clone(),
            "seatsOpen": null,
            "seatSnapshot": truthy_or(
                &[
                    json::at(&workspace, "seatSnapshot"),
                    json::at(&mother, "seatSnapshot"),
                ],
                Value::Null,
            ),
        });
    }

    // 用本轮成员关系排除已重新入组的账号，再重试历史释放
    let gateway_retried = gateway::retry_pending_releases(ctx, st, mother_id).await;
    kick_failures.extend(retry_release_failures(&gateway_retried));
    // B.3 1b. 母号放进网关母号分组；失败记入 joinFailures，不阻止移除与补位
    let mother_gateway = gateway::ensure_mother_account(ctx, st, mother_id).await;
    if let Some(failure) = mother_gateway_failure(&mother_gateway) {
        join_failures.push(failure);
    }
    // A5: 1b 之后再判定一次管理路径
    let (management_mother_usable, management_admins) = gateway::management_state(st, mother_id);
    if !management_mother_usable && management_admins.is_empty() {
        return management_unavailable_result(
            ctx,
            st,
            ManagementEarly {
                mother_id,
                team: &team,
                rotate_exhausted,
                mother_usable: management_mother_usable,
                usable_admins: &management_admins,
                gateway_check: &gateway_check,
                gateway_retried: &gateway_retried,
                mother_gateway: &mother_gateway,
                workspace: &workspace,
                kick_failures: &kick_failures,
                join_failures: &join_failures,
            },
        )
        .await;
    }

    // B.3 2. 重试上一轮遗留的所有者提升和 Team Token。
    let mut owner_role_retry_failures = Vec::new();
    let mut workspace_token_retry_failures = Vec::new();
    let mut team_login_tracker = TeamLoginTracker::default();
    let pending_owner_ids = {
        let mother = st
            .mother(mother_id)
            .cloned()
            .unwrap_or_else(|| initial_mother.clone());
        st.children
            .iter()
            .filter(|child| {
                if sync::child_is_banned(child)
                    || !model::is_child_member_of_team(child, &team)
                    || !sync::should_promote_joined_child(st, &mother, child)
                {
                    return false;
                }
                let membership = model::membership_for(child, &team);
                let owner_role_status = truthy_or_owned(
                    membership.map(|membership| json::at(membership, "ownerRoleStatus")),
                    json::at(child, "ownerRoleStatus"),
                );
                let join_status = truthy_or_owned(
                    membership.map(|membership| json::at(membership, "joinStatus")),
                    json::at(child, "joinStatus"),
                );
                let owner_role_status = json::text_of(&owner_role_status);
                let join_status = json::text_of(&join_status);
                !managers::child_is_workspace_owner(child, &mother)
                    && (owner_role_status != "skipped"
                        || matches!(
                            join_status.as_str(),
                            "requested" | "owner_role_failed" | "approved_pending_owner"
                        ))
            })
            .filter_map(|child| {
                let id = json::text(child, "id");
                (!id.is_empty()).then_some(id)
            })
            .collect::<Vec<_>>()
    };
    for child_id in pending_owner_ids {
        let Some(child) = st.child(&child_id).cloned() else {
            continue;
        };
        let email = json::text(&child, "email");
        let workspace_id = st.mother(mother_id).map_or_else(
            || account_id.clone(),
            |mother| json::text(mother, "accountId"),
        );
        let promoted =
            members::promote_joined_member_to_owner(ctx, st, mother_id, &child_id, &workspace_id)
                .await;
        if json::ok(&promoted) {
            st.update_child(&child_id, |child| {
                json::set(child, "joinStatus", json!("owner_confirmed"));
                json::set(child, "ownerRoleStatus", json!("applied"));
                json::set(child, "ownerRoleUpdatedAt", json!(json::now_iso()));
                json::set(child, "ownerRoleError", Value::Null);
                if let Some(membership) = model::membership_for_mut(child, &team, true) {
                    json::set(membership, "joinStatus", json!("owner_confirmed"));
                    json::set(membership, "ownerRoleStatus", json!("applied"));
                    json::set(membership, "role", json!("account-owner"));
                }
            });
            st.add_history(
                "重试 Team 所有者",
                &format!("{email} 已设置为 {team} 所有者"),
                "success",
                &json!({}),
            );
            if st
                .child(&child_id)
                .is_some_and(auth::has_team_login_credentials)
            {
                team_login_tracker.note_team_login(&child_id);
            }
            let switched = auth::acquire_team_json(ctx, st, mother_id, &child_id, &json!({})).await;
            if !json::ok(&switched) {
                st.update_child(&child_id, |child| {
                    json::set(child, "joinStatus", json!("owner_confirmed_token_pending"));
                    if let Some(membership) = model::membership_for_mut(child, &team, true) {
                        json::set(
                            membership,
                            "joinStatus",
                            json!("owner_confirmed_token_pending"),
                        );
                        json::set(membership, "workspaceTokenStatus", json!("pending"));
                    }
                });
                workspace_token_retry_failures.push(json!({
                    "id": child_id,
                    "email": email,
                    "ok": false,
                    "status": status_or(&switched, 502),
                    "phase": "workspace_token_retry",
                    "message": message_or(&switched, "workspace_token_exchange_failed"),
                }));
            }
        } else {
            st.update_child(&child_id, |child| {
                json::set(child, "joinStatus", json!("owner_role_failed"));
                json::set(child, "ownerRoleStatus", json!("failed"));
                json::set(
                    child,
                    "ownerRoleError",
                    json!({
                        "status": status_or(&promoted, 502),
                        "message": message_or(&promoted, "owner_role_failed"),
                        "at": json::now_iso(),
                    }),
                );
                if let Some(membership) = model::membership_for_mut(child, &team, true) {
                    json::set(membership, "joinStatus", json!("owner_role_failed"));
                    json::set(membership, "ownerRoleStatus", json!("failed"));
                }
            });
            owner_role_retry_failures.push(json!({
                "id": child_id,
                "email": email,
                "ok": false,
                "status": status_or(&promoted, 502),
                "phase": "owner_role_retry",
                "message": message_or(&promoted, "owner_role_failed"),
            }));
        }
    }

    let pending_token_ids = {
        let mother = st
            .mother(mother_id)
            .cloned()
            .unwrap_or_else(|| initial_mother.clone());
        let mother_account_id = json::text(&mother, "accountId");
        st.children
            .iter()
            .filter(|child| {
                if sync::child_is_banned(child) || !model::is_child_member_of_team(child, &team) {
                    return false;
                }
                let membership = model::membership_for(child, &team);
                let workspace_token = managers::workspace_token_for(child, &mother_account_id)
                    .or_else(|| managers::workspace_token_for(child, &team));
                let access_token = workspace_token
                    .as_ref()
                    .map(|token| json::text(token, "accessToken"))
                    .unwrap_or_default();
                let join_status = truthy_or_owned(
                    membership.map(|membership| json::at(membership, "joinStatus")),
                    json::at(child, "joinStatus"),
                );
                let join_status = json::text_of(&join_status);
                membership.is_some_and(|membership| {
                    json::s(membership, "workspaceTokenStatus") == "pending"
                }) || matches!(
                    join_status.as_str(),
                    "team_token_failed"
                        | "owner_confirmed_token_pending"
                        | "member_confirmed_token_pending"
                ) || managers::team_token_details(&access_token, &mother_account_id).is_none()
            })
            .filter_map(|child| {
                let id = json::text(child, "id");
                (!id.is_empty()).then_some(id)
            })
            .collect::<Vec<_>>()
    };
    for child_id in pending_token_ids {
        let Some(child) = st.child(&child_id).cloned() else {
            continue;
        };
        let email = json::text(&child, "email");
        let has_credentials = auth::has_team_login_credentials(&child);
        if !team_login_tracker.pending_token_login_allowed(&child_id, has_credentials) {
            st.update_child(&child_id, |child| {
                if let Some(membership) = model::membership_for_mut(child, &team, true) {
                    json::set(membership, "workspaceTokenStatus", json!("pending"));
                }
            });
            continue;
        }
        if has_credentials {
            team_login_tracker.note_team_login(&child_id);
        }
        let switched = auth::acquire_team_json(ctx, st, mother_id, &child_id, &json!({})).await;
        let (role_status, child_email) = st
            .child(&child_id)
            .map(|child| {
                let mother = st.mother(mother_id).unwrap_or(&initial_mother);
                let status = if managers::child_is_workspace_owner(child, mother) {
                    "owner_confirmed"
                } else {
                    "member_confirmed"
                };
                (status.to_owned(), json::text(child, "email"))
            })
            .unwrap_or_else(|| ("member_confirmed".to_owned(), email.clone()));
        if json::ok(&switched) {
            st.update_child(&child_id, |child| {
                json::set(child, "joinStatus", json!(role_status));
                if let Some(membership) = model::membership_for_mut(child, &team, true) {
                    json::set(membership, "joinStatus", json!(role_status));
                    json::set(membership, "workspaceTokenStatus", json!("ready"));
                }
            });
        } else {
            let pending_status = format!("{role_status}_token_pending");
            st.update_child(&child_id, |child| {
                json::set(child, "joinStatus", json!(pending_status));
                if let Some(membership) = model::membership_for_mut(child, &team, true) {
                    json::set(membership, "joinStatus", json!(pending_status));
                    json::set(membership, "workspaceTokenStatus", json!("pending"));
                }
            });
            workspace_token_retry_failures.push(json!({
                "id": child_id,
                "email": child_email,
                "ok": false,
                "status": status_or(&switched, 502),
                "phase": "workspace_token_retry",
                "message": message_or(&switched, "workspace_token_exchange_failed"),
            }));
        }
    }

    // 补写还没进网关的成员：按网关摘要判断，只处理本轮可见、未确认封禁且角色不是 member 的成员
    let unadopted_ids = st
        .children
        .iter()
        .filter(|child| needs_gateway_backfill(child, &team))
        .filter_map(|child| {
            let id = json::text(child, "id");
            (!id.is_empty()).then_some(id)
        })
        .collect::<Vec<_>>();
    let mut gateway_adopted = Vec::new();
    let mut gateway_relogin = Vec::new();
    for child_id in unadopted_ids {
        let Some(child_snapshot) = st.child(&child_id).cloned() else {
            continue;
        };
        let email = json::text(&child_snapshot, "email");
        let adopted = gateway::adopt_member(ctx, st, mother_id, &child_id).await;
        let adopt_ok = json::ok(&adopted);
        gateway_adopted.push(json!({
            "id": child_id,
            "email": email,
            "ok": adopt_ok,
            "status": status_or(&adopted, 502),
            "action": truthy_or(&[json::at(&adopted, "action")], Value::Null),
            "code": truthy_or(&[json::at(&adopted, "code")], Value::Null),
            "message": if adopt_ok {
                json::text(&adopted, "message")
            } else {
                message_or(&adopted, "成员写入网关失败")
            },
        }));
        if adopt_ok {
            continue;
        }
        let code = json::text(&adopted, "code");
        let child_now = st.child(&child_id).cloned().unwrap_or(child_snapshot);
        if team_login_tracker.relogin_allowed(
            &child_id,
            &code,
            auth::has_team_login_credentials(&child_now),
        ) {
            team_login_tracker.note_relogin();
            let relogin =
                auth::acquire_team_auth(ctx, st, mother_id, &child_id, &json!({ "force": true }))
                    .await;
            let relogin_gateway = json::at(&relogin, "gateway").clone();
            let login_ok = json::ok(&relogin);
            let relogin_ok = login_ok && json::ok(&relogin_gateway);
            let final_status = if login_ok {
                status_or(&relogin_gateway, 502)
            } else {
                status_or(&relogin, 502)
            };
            let final_code = if login_ok {
                truthy_or(&[json::at(&relogin_gateway, "code")], Value::Null)
            } else {
                truthy_or(&[json::at(&relogin, "code")], Value::Null)
            };
            let final_message = if login_ok {
                message_or(&relogin_gateway, "网关账号未转为成员")
            } else {
                message_or(&relogin, "重新获取 Team 凭据失败")
            };
            gateway_relogin.push(json!({
                "id": child_id,
                "email": email,
                "ok": relogin_ok,
                "status": final_status,
                "code": final_code.clone(),
                "message": final_message.clone(),
                "gateway": {
                    "ok": json::ok(&relogin_gateway),
                    "status": status_or(&relogin_gateway, 502),
                    "action": truthy_or(&[json::at(&relogin_gateway, "action")], Value::Null),
                    "code": truthy_or(&[json::at(&relogin_gateway, "code")], Value::Null),
                    "message": message_or(&relogin_gateway, ""),
                },
            }));
            if relogin_ok {
                continue;
            }
            join_failures.push(json!({
                "id": child_id,
                "email": email,
                "ok": false,
                "status": final_status,
                "phase": "gateway",
                "code": final_code,
                "message": format!("成员写入网关失败：{final_message}"),
            }));
            continue;
        }
        join_failures.push(json!({
            "id": child_id,
            "email": email,
            "ok": false,
            "status": status_or(&adopted, 502),
            "phase": "gateway",
            "code": truthy_or(&[json::at(&adopted, "code")], Value::Null),
            "message": format!(
                "成员写入网关失败：{}",
                message_or(&adopted, "网关账号未转为成员")
            ),
        }));
    }

    // B.3 3. 计算移出候选：封禁的子号与管理员；额度耗尽只在定时维护的轮换里移出。尚未落地为本地封禁的 banSignal 仍交给封禁链路。
    let rotation_budget_before = st
        .mother(mother_id)
        .map_or_else(|| json!({}), model::daily_rotation_budget);
    let kick_after_hours =
        model::normalize_kick_after_hours(json::at(&st.settings, "kickAfterHours"), 12);
    let kick_window = st.mother(mother_id).map_or_else(
        || "5h".to_owned(),
        |mother| sync::selected_kick_window(st, mother),
    );
    let expiries = json::at(options, "overloadExpiries");
    if let Some(error) = options.get("overloadError") {
        kick_failures.push(
            json!({"ok":false, "phase":"kick", "code":"overload_check_failed",
            "message":format!("过载轮换跳过：{}", json::s(error,"message"))}),
        );
    }
    let kick_description = if expiries.is_object() {
        "封禁或近 24 小时至少两次过载的账号".to_owned()
    } else if !rotate_exhausted {
        "封禁的子号和管理员".to_owned()
    } else if kick_window == "time" {
        format!("封禁或加入超过 {kick_after_hours} 小时的账号")
    } else {
        "封禁或额度耗尽的账号".to_owned()
    };
    let progress_message = if skip_kick {
        "正在同步席位，跳过移出，仅补空位".to_owned()
    } else if rotate_exhausted {
        format!(
            "正在检查{kick_description}（今日 {}/{}）",
            json::int(&rotation_budget_before, "count").unwrap_or(0),
            json::int(&rotation_budget_before, "limit").unwrap_or(3),
        )
    } else {
        format!("正在检查{kick_description}")
    };
    update_rotation_progress(
        st,
        mother_id,
        if skip_kick { "sync" } else { "kick" },
        &json!({ "message": progress_message }),
    );
    let active_ids = st
        .children
        .iter()
        .filter(|child| model::is_child_member_of_team(child, &team))
        .filter_map(|child| {
            let id = json::text(child, "id");
            (!id.is_empty()).then_some(id)
        })
        .collect::<Vec<_>>();
    let (mother_usable, usable_admins) = gateway::management_state(st, mother_id);
    let management_available = mother_usable || !usable_admins.is_empty();
    let mut banned_candidates = Vec::new();
    let mut ordinary_candidates = Vec::new();
    if !skip_kick {
        for child_id in &active_ids {
            let Some(child) = st.child(child_id) else {
                continue;
            };
            if awaits_ban_sync(child) {
                continue;
            }
            let verdict = gateway::ban_verdict(child);
            if verdict == "banned" && !gateway_ban_or_absent(child) {
                kick_failures.push(json!({"id":child_id,"ok":false,"code":"gateway_unverified","message":"网关未确认封禁，跳过移出"}));
                continue;
            }
            if verdict != "clear" {
                let is_admin = gateway::is_team_admin(st, mother_id, child_id);
                if let Some(failure) = ban_block_failure(
                    child_id,
                    &json::text(child, "email"),
                    verdict,
                    is_admin,
                    management_available,
                ) {
                    kick_failures.push(failure);
                } else if verdict == "banned" {
                    banned_candidates.push(child_id.clone());
                }
                continue;
            }
            let summary = json::at(child, "gateway");
            if !gateway::summary_known(summary)
                || json::flag(summary, "groupMismatch")
                || json::flag(summary, "workspaceMismatch")
                || json::s(summary, "workspaceId") != account_id
            {
                continue;
            }
            let exhausted = rotate_exhausted
                && if kick_window == "time" {
                    sync::time_kick_expired(st, child, &team, kick_after_hours)
                } else {
                    gateway::exhausted_until(summary, &kick_window).is_some()
                };
            if exhausted
                || (overload_expiry(summary, &account_id, expiries).is_some()
                    && !gateway::is_team_admin(st, mother_id, child_id))
            {
                ordinary_candidates.push(child_id.clone());
            }
        }
    }
    let replacements = if !rotate_exhausted && !ordinary_candidates.is_empty() {
        let identities = policy::team_management_identities(&st.mothers);
        st.mother(mother_id).map_or(0, |mother| {
            refill_candidate_pool(
                st,
                mother,
                &identities,
                force_free_auth,
                pool_unavailable_option,
            )
            .len()
        })
    } else {
        0
    };
    let removal_candidates = banned_candidates
        .into_iter()
        .chain(ordinary_candidates)
        .collect::<Vec<_>>();
    let mut rotation_limit_skipped = Vec::new();
    let mut kicked = Vec::new();
    let mut removed_member_ids = Vec::new();
    let mut removed_member_emails = Vec::new();
    let mut gateway_releases = Vec::new();
    let mut admin_removed = false;

    // B.3 4. 逐个重新拉成员、保护最后成员并移出。
    for child_id in removal_candidates {
        let Some(child) = st.child(&child_id).cloned() else {
            continue;
        };
        let email = json::text(&child, "email");
        let banned = gateway::ban_verdict(&child) == "banned";
        let budget = st
            .mother(mother_id)
            .map_or_else(|| json!({}), model::daily_rotation_budget);
        if !banned && json::num(&budget, "remaining").unwrap_or(0.0) <= 0.0 {
            rotation_limit_skipped.push(json!({
                "id": child_id,
                "email": email,
                "banned": banned,
            }));
            continue;
        }
        let reason = if banned {
            Removal::Banned
        } else if rotate_exhausted {
            Removal::Scheduled
        } else if let Some(expires) =
            overload_expiry(json::at(&child, "gateway"), &account_id, expiries)
        {
            if kicked.len() >= replacements {
                kick_failures.push(json!({"ok":false,"phase":"kick","id":child_id,
                    "code":"refill_source_empty","message":"GPT Free 可用候选不足，保留过载成员"}));
                continue;
            }
            Removal::Overloaded { expires }
        } else {
            continue;
        };
        let outcome = remove_member_safely(
            ctx,
            st,
            mother_id,
            &child_id,
            reason,
            &mut removed_member_ids,
            &mut removed_member_emails,
        )
        .await;
        if !json::ok(&outcome) {
            let fatal = json::flag(&outcome, "fatal");
            let mut failure = outcome;
            json::del(&mut failure, "fatal");
            json::set(&mut failure, "id", json!(child_id));
            json::set(&mut failure, "email", json!(email));
            kick_failures.push(failure);
            if fatal {
                sync_failed = true;
                break;
            }
            continue;
        }
        let gateway_failure = json::at(&outcome, "gatewayFailure").clone();
        if !gateway_failure.is_null() {
            kick_failures.push(gateway_failure);
        }
        gateway_releases.push(json!({
            "id": child_id,
            "email": email,
            "banned": json::at(&outcome, "banned").clone(),
            "admin": json::at(&outcome, "admin").clone(),
            "reason": json::at(&outcome, "reason"),
            "result": json::at(&outcome, "gatewayRelease").clone(),
        }));
        if json::flag(&outcome, "admin") {
            admin_removed = true;
        }
        kicked.push(child_id);
        if !json::flag(&outcome, "banned") {
            st.update_mother(mother_id, |mother| {
                model::consume_daily_rotation(mother);
            });
        }
    }

    join_failures.extend(owner_role_retry_failures);
    join_failures.extend(workspace_token_retry_failures);

    // B.3 5. 移出后刷新订阅并计算空位。
    let mut seat_source = json::at(&workspace, "seatSource").clone();
    let mut seat_snapshot_at = json::at(&workspace, "seatSnapshotAt").clone();
    let mut seat_capacity_ready = !sync_failed && seat_source_ready(&workspace);
    if !sync_failed && !kicked.is_empty() {
        update_rotation_progress(
            st,
            mother_id,
            "sync",
            &json!({ "message": "正在刷新移出后的分类席位余量" }),
        );
        let refreshed = sync::refresh_mother_subscription(ctx, st, mother_id, &json!({})).await;
        if !json::ok(&refreshed) {
            seat_capacity_ready = false;
            seat_source = Value::Null;
            seat_snapshot_at = Value::Null;
            join_failures.push(json!({
                "id": null,
                "email": "",
                "ok": false,
                "status": status_or(&refreshed, 502),
                "phase": "seat_capacity",
                "code": "seat_capacity_refresh_failed",
                "message": message_or(&refreshed, "seat_capacity_refresh_failed"),
            }));
        } else {
            seat_source = json::at(&refreshed, "seatSource").clone();
            seat_snapshot_at = json::at(&refreshed, "seatSnapshotAt").clone();
            seat_capacity_ready = seat_source_ready(&refreshed);
        }
    }
    let mother = st
        .mother(mother_id)
        .cloned()
        .unwrap_or_else(|| initial_mother.clone());
    let seats_entitled = json::num(&mother, "seats");
    let used_before_refill = json::num(&mother, "used").unwrap_or_else(|| {
        let active_count = i64::try_from(active_ids.len()).unwrap_or(i64::MAX);
        let kicked_count = i64::try_from(kicked.len()).unwrap_or(i64::MAX);
        let visible =
            sync::workspace_member_count(&mother, active_count).saturating_sub(kicked_count);
        visible.max(0) as f64
    });
    let open = if seat_capacity_ready {
        seats_entitled.map_or(0.0, |entitled| (entitled - used_before_refill).max(0.0))
    } else {
        0.0
    };
    // 已发邀请与本地席位预留可能重合，按较大的占用数扣减
    let roster = json::at(&mother, "officialRoster");
    let occupied = json::arr(roster, "members")
        .iter()
        .filter(|item| upstream::member_is_active(item))
        .count()
        + json::arr(roster, "invitations").len();
    let open = open.min((seats_entitled.unwrap_or_default() - occupied as f64).max(0.0));
    let join_target = max_joins.map_or(open, |limit| open.min(limit));

    // B.3 6. 候选只来自 Free 池（网关 Free 池分组里可用的 Free 账号），按 state.children 原顺序。
    // 池同步失败（或调用方报告不可用）时不能用旧的网关摘要补位，补位候选为空
    let pool_sync = if pool_unavailable_option || pool_synced || join_target <= 0.0 {
        Value::Null
    } else {
        let synced = gateway::sync_pool(ctx, st).await;
        if should_record_pool_unavailable(join_target) && !json::ok(&synced) {
            join_failures.push(pool_unavailable_failure(status_or(&synced, 502)));
        }
        synced
    };
    if should_record_pool_unavailable(join_target) && pool_unavailable_option {
        join_failures.push(pool_unavailable_failure(502));
    }
    let pool_unavailable =
        pool_unavailable_option || (!pool_sync.is_null() && !json::ok(&pool_sync));
    let identities = policy::team_management_identities(&st.mothers);
    let mother = st
        .mother(mother_id)
        .cloned()
        .unwrap_or_else(|| initial_mother.clone());
    let candidate_pool =
        refill_candidate_pool(st, &mother, &identities, force_free_auth, pool_unavailable);
    let mut joined = Vec::new();
    let mut accepted_seats = 0_i64;
    let mut seat_selection_blocked = false;
    let mut candidate_cursor = 0_usize;
    let candidate_failure_start = join_failures.len();

    // B.3 7-8. 每批仍按原批次大小取候选，但批内全部顺序执行。
    while (accepted_seats as f64) < join_target
        && candidate_cursor < candidate_pool.len()
        && !seat_selection_blocked
    {
        let remaining = join_target - accepted_seats as f64;
        let concurrency =
            model::normalize_concurrency(json::at(&st.settings, "concurrency"), 3).max(1);
        let left = candidate_pool.len().saturating_sub(candidate_cursor);
        let batch_count = if left == 0 {
            0
        } else {
            let count = remaining
                .min(concurrency as f64)
                .min(left as f64)
                .ceil()
                .max(1.0);
            usize::try_from(count as u64)
                .unwrap_or(usize::MAX)
                .min(left)
        };
        if batch_count == 0 {
            break;
        }
        let batch = candidate_pool
            .iter()
            .skip(candidate_cursor)
            .take(batch_count)
            .cloned()
            .collect::<Vec<_>>();
        candidate_cursor = candidate_cursor.saturating_add(batch_count);
        update_rotation_progress(
            st,
            mother_id,
            "free_auth",
            &json!({ "message": format!("正在准备 {} 个 Free 账号", batch.len()) }),
        );
        for child_id in batch {
            if (accepted_seats as f64) >= join_target {
                break;
            }
            let free_auth = auth::ensure_child_free_auth(ctx, st, &child_id, &json!({})).await;
            let child_email = st
                .child(&child_id)
                .map(|child| json::text(child, "email"))
                .unwrap_or_default();
            if !json::ok(&free_auth) {
                let ban_message = upstream::explicit_account_ban_message(&[&free_auth]);
                if !ban_message.is_empty() {
                    sync::mark_child_banned(
                        st,
                        &child_id,
                        mother_id,
                        &json!({
                            "source": "free_oauth_before_team_join",
                            "status": json::at(&free_auth, "status").clone(),
                            "code": json::at(&free_auth, "code").clone(),
                            "message": ban_message,
                        }),
                    );
                }
                join_failures.push(json!({
                    "id": child_id,
                    "email": child_email,
                    "ok": false,
                    "status": status_or(&free_auth, 502),
                    "phase": "free_auth",
                    "code": truthy_or(&[json::at(&free_auth, "code")], Value::Null),
                    "message": message_or(&free_auth, "free_auth_required"),
                    "needsInput": json::flag(&free_auth, "needsInput"),
                    "browserRequired": json::flag(&free_auth, "browserRequired"),
                    "authUrl": truthy_or(&[json::at(&free_auth, "authUrl")], Value::Null),
                }));
                continue;
            }
            let mother = st
                .mother(mother_id)
                .cloned()
                .unwrap_or_else(|| initial_mother.clone());
            let workspace_id = json::text(&mother, "accountId");
            if workspace_id.is_empty() || managers::team_manager_context(st, mother_id).is_none() {
                join_failures.push(json!({
                    "id": child_id,
                    "email": child_email,
                    "ok": false,
                    "status": 400,
                    "message": "workspace_credentials_required",
                }));
                continue;
            }
            let seat_reservations = model::seat_claim_reservations(st, &mother);
            let seat_selection = policy::select_invite_seat_type(
                json::at(&mother, "inviteSeatType"),
                &sync::seat_admission_snapshot(st, mother_id),
                &seat_reservations,
            );
            if !json::ok(&seat_selection) {
                let code = json::text(&seat_selection, "code");
                let status = if matches!(
                    code.as_str(),
                    "seat_capacity_exhausted" | "seat_type_capacity_exhausted"
                ) {
                    409
                } else {
                    422
                };
                join_failures.push(merge_object(
                    json!({
                        "id": child_id,
                        "email": child_email,
                        "ok": false,
                        "status": status,
                        "phase": "seat_capacity",
                    }),
                    &seat_selection,
                ));
                seat_selection_blocked = true;
                break;
            }
            let selected_seat_type = json::at(&seat_selection, "seatType").clone();
            update_rotation_progress(
                st,
                mother_id,
                "request",
                &json!({
                    "message": "正在由管理员邀请 Free 账号",
                    "account": child_email,
                }),
            );
            let remote = join::join_workspace(
                ctx,
                st,
                &child_id,
                &json!({
                    "motherId": mother_id,
                    "workspaceId": workspace_id,
                    "approve": true,
                    "pushTeamJson": false,
                }),
                &json!({
                    "refill": true,
                    "selectedSeatType": selected_seat_type,
                    "seatReservations": seat_reservations,
                }),
            )
            .await;
            let accepted = json::flag(&remote, "accepted");
            if accepted {
                accepted_seats = accepted_seats.saturating_add(1);
            }
            if json::s(&remote, "phase") == "seat_capacity"
                || json::flag(&remote, "seatClaimed") && !accepted
            {
                seat_selection_blocked = true;
                join_failures.push(remote);
                break;
            }
            if !json::ok(&remote) {
                let phase = json::text(&remote, "phase");
                if matches!(phase.as_str(), "free_auth" | "request" | "team_token") {
                    let ban_message = upstream::explicit_account_ban_message(&[
                        &remote,
                        json::at(&remote, "teamAuth"),
                    ]);
                    if !ban_message.is_empty() {
                        sync::mark_child_banned(
                            st,
                            &child_id,
                            mother_id,
                            &json!({
                                "source": "team_join_oauth",
                                "status": json::at(&remote, "status").clone(),
                                "code": json::at(&remote, "code").clone(),
                                "message": ban_message,
                            }),
                        );
                    }
                }
                join_failures.push(merge_object(
                    json!({
                        "id": child_id,
                        "email": child_email,
                    }),
                    &remote,
                ));
                continue;
            }
            update_rotation_progress(
                st,
                mother_id,
                "team_json",
                &json!({
                    "message":"正在重新授权受邀账号并核对 Team 订阅", "account":child_email,
                }),
            );
            let team_auth =
                auth::acquire_team_json(ctx, st, mother_id, &child_id, &json!({})).await;
            if !json::ok(&team_auth) {
                let ban_message = upstream::explicit_account_ban_message(&[&team_auth]);
                if !ban_message.is_empty() {
                    sync::mark_child_banned(
                        st,
                        &child_id,
                        mother_id,
                        &json!({
                            "source": "team_json_oauth",
                            "status": json::at(&team_auth, "status").clone(),
                            "code": json::at(&team_auth, "code").clone(),
                            "message": ban_message,
                        }),
                    );
                }
                let join_status = "approved_pending_sync";
                st.update_child(&child_id, |child| {
                    json::set(child, "joinStatus", json!(join_status));
                    if let Some(membership) = model::membership_for_mut(child, &team, true) {
                        json::set(membership, "joinStatus", json!(join_status));
                        json::set(membership, "workspaceTokenStatus", json!("pending"));
                    }
                });
                join_failures.push(json!({
                    "id": child_id,
                    "email": child_email,
                    "ok": false,
                    "status": status_or(&team_auth, 502),
                    "phase": "team_token",
                    "code": truthy_or(&[json::at(&team_auth, "code")], Value::Null),
                    "message": message_or(&team_auth, "team_token_failed"),
                    "needsInput": json::flag(&team_auth, "needsInput"),
                    "browserRequired": json::flag(&team_auth, "browserRequired"),
                    "authUrl": truthy_or(&[json::at(&team_auth, "authUrl")], Value::Null),
                }));
                continue;
            }
            update_rotation_progress(
                st,
                mother_id,
                "member",
                &json!({
                    "message":"正在核对受邀账号的订阅和分组", "account":child_email,
                }),
            );
            if let Err(mut failure) = verify_refill(ctx, st, &child_id).await {
                st.update_child(&child_id, |child| {
                    json::set(child, "joinStatus", json!("approved_pending_sync"));
                    if let Some(membership) = model::membership_for_mut(child, &team, false) {
                        json::set(membership, "joinStatus", json!("approved_pending_sync"));
                    }
                });
                json::set(&mut failure, "phase", json!("gateway"));
                json::set(&mut failure, "id", json!(child_id));
                json::set(&mut failure, "email", json!(child_email));
                join_failures.push(failure);
                continue;
            }
            st.update_child(&child_id, |child| {
                apply_joined_confirmed(child, &team, &Value::Null);
                if let Some(membership) = model::membership_for_mut(child, &team, false) {
                    json::set(
                        membership,
                        "seatType",
                        json::at(&remote, "seatType").clone(),
                    );
                }
                json::set(child, "pendingWorkspaceId", Value::Null);
            });
            joined.push(child_id);
            ctx.checkpoint(st).await;
        }
    }
    let unfilled_seats = (join_target - accepted_seats as f64).max(0.0);
    if unfilled_seats > 0.0 && join_failures.len() == candidate_failure_start {
        let mother = st
            .mother(mother_id)
            .cloned()
            .unwrap_or_else(|| initial_mother.clone());
        let identities = policy::team_management_identities(&st.mothers);
        let retry_deferred = if pool_unavailable {
            0
        } else {
            st.children
                .iter()
                .filter(|child| {
                    gateway::pool_ready(child)
                        && candidate_eligible(
                            st,
                            &mother,
                            child,
                            &identities,
                            force_free_auth,
                            CandidateAuthMode::Backoff,
                        )
                })
                .count()
        };
        let message = if retry_deferred > 0 {
            format!(
                "{} 个空席位等待 Free 登录重试（{retry_deferred} 个账号处于退避期）",
                number_text(unfilled_seats),
            )
        } else {
            format!(
                "{} 个空席位未补齐，Free 池（网关 Free 池分组）没有可用账号",
                number_text(unfilled_seats),
            )
        };
        join_failures.push(json!({
            "id": null,
            "email": "",
            "ok": false,
            "status": 409,
            "phase": "refill",
            "code": if retry_deferred > 0 {
                "free_auth_retry_backoff"
            } else {
                "seat_unfilled"
            },
            "message": message,
            "unfilledSeats": number_value(unfilled_seats),
        }));
    }

    // B.3 8b. 管理员：封禁的管理员移出后（或 Team 里没有可用的子号管理员时），母号可用就重新设置一个，优先刚补进来的账号
    let admin_result = ensure_team_admin(ctx, st, mother_id, &team, &joined, admin_removed).await;
    if json::at(&admin_result, "ok").as_bool() == Some(false) {
        join_failures.push(json!({
            "id": json::at(&admin_result, "id").clone(),
            "email": json::at(&admin_result, "email").clone(),
            "ok": false,
            "status": status_or(&admin_result, 502),
            "phase": "owner",
            "code": json::at(&admin_result, "code").clone(),
            "message": message_or(&admin_result, "设置新管理员失败"),
        }));
    }

    // B.3 9. 更新成员资料和席位。
    update_rotation_progress(
        st,
        mother_id,
        "verify",
        &json!({ "message": "正在更新席位与成员资料" }),
    );
    let synced = sync::sync_mother_workspace(ctx, st, mother_id, &json!({})).await;
    // 末次同步用于更新展示与席位，不以名单可见性否决已确认的 Team 订阅。
    if !json::ok(&synced) && accepted_seats == 0 {
        join_failures.push(json!({"phase":"read_back","ok":false,"message":message_or(&synced,"workspace_sync_failed")}));
    }
    for id in &joined {
        if json::ok(&synced)
            && let Some(child) = st.child(id)
            && let Some(member) = active_member_with_email_exact(
                json::arr(&synced, "members"),
                json::s(child, "email"),
            )
        {
            st.update_child(id, |child| apply_joined_confirmed(child, &team, member));
        }
    }
    if accepted_seats > 0 {
        let mother = st
            .mother(mother_id)
            .cloned()
            .unwrap_or_else(|| initial_mother.clone());
        let reconciled = policy::reconcile_accepted_seat_usage(&json!({
            "syncedUsed": json::at(&mother, "used").clone(),
            "usedBeforeRefill": used_before_refill,
            "acceptedSeats": accepted_seats,
            "seatsEntitled": seats_entitled.map_or(Value::Null, number_value),
        }));
        st.update_mother(mother_id, |mother| {
            json::set(mother, "used", number_value(reconciled));
        });
    }

    // B.3 10. 写进度与历史；Sub2API 推送已删除，不再影响 ok。
    st.update_mother(mother_id, |mother| {
        json::set(mother, "lastCheck", json!(json::now_iso()));
    });
    let mother = st
        .mother(mother_id)
        .cloned()
        .unwrap_or_else(|| initial_mother.clone());
    let rotation_budget_after = model::daily_rotation_budget(&mother);
    let joined_count = joined.len();
    let pending_setup = accepted_seats
        .saturating_sub(i64::try_from(joined_count).unwrap_or(i64::MAX))
        .max(0);
    let mut detail = format!("{team} ");
    if skip_kick {
        detail.push_str("仅补空位，不移出账号，");
    }
    detail.push_str(&format!(
        "移出 {} 个，补位成功 {joined_count} 个",
        kicked.len()
    ));
    let deleted_count = gateway_releases
        .iter()
        .filter(|item| json::text(json::at(item, "result"), "action") == "deleted")
        .count();
    if deleted_count > 0 {
        detail.push_str(&format!("，从网关删除 {deleted_count} 个封禁账号"));
    }
    if json::text(&admin_result, "action") == "promoted" {
        detail.push_str(&format!(
            "，{} 设为新管理员",
            json::text(&admin_result, "email")
        ));
    }
    if pending_setup > 0 {
        detail.push_str(&format!("，{pending_setup} 个账号后续步骤待完成"));
    }
    if unfilled_seats > 0.0 {
        detail.push_str(&format!("，未补齐 {} 个空位", number_text(unfilled_seats)));
    }
    if !rotation_limit_skipped.is_empty() {
        detail.push_str(&format!(
            "，{} 个受每日轮转上限限制",
            rotation_limit_skipped.len()
        ));
    }
    let failure_count = kick_failures.len().saturating_add(join_failures.len());
    if failure_count > 0 {
        detail.push_str(&format!("，失败 {failure_count} 个"));
    }
    let history_result = if failure_count > 0 {
        "partial"
    } else {
        "success"
    };
    let kicked_summary = kicked
        .iter()
        .filter_map(|child_id| {
            st.child(child_id).map(|child| {
                json!({
                    "id": child_id,
                    "email": json::text(child, "email"),
                    "reason": truthy_or(&[json::at(child, "retryReason")], Value::Null),
                })
            })
        })
        .collect::<Vec<_>>();
    let joined_summary = joined
        .iter()
        .filter_map(|child_id| {
            st.child(child_id).map(|child| {
                json!({
                    "id": child_id,
                    "email": json::text(child, "email"),
                    "pendingSync": false,
                })
            })
        })
        .collect::<Vec<_>>();
    let kick_failure_summary = kick_failures
        .iter()
        .map(|item| {
            json!({
                "id": json::at(item, "id").clone(),
                "email": truthy_or(&[json::at(item, "email")], json!("")),
                "phase": truthy_or(&[json::at(item, "phase")], json!("kick")),
                "status": truthy_or(&[json::at(item, "status")], Value::Null),
                "code": json::at(item, "code").clone(),
                "message": truthy_or(&[json::at(item, "message")], json!("")),
            })
        })
        .collect::<Vec<_>>();
    let join_failure_summary = join_failures
        .iter()
        .map(|item| {
            json!({
                "id": json::at(item, "id").clone(),
                "email": truthy_or(&[json::at(item, "email")], json!("")),
                "phase": truthy_or(&[json::at(item, "phase")], json!("join")),
                "status": truthy_or(&[json::at(item, "status")], Value::Null),
                "code": json::at(item, "code").clone(),
                "message": truthy_or(&[json::at(item, "message")], json!("")),
            })
        })
        .collect::<Vec<_>>();
    let history_meta = json!({
        "flow": json::at(&mother, "rotationProgress").clone(),
        "summary": {
            "team": team,
            "acceptedSeats": accepted_seats,
            "pendingSetup": pending_setup,
            "kicked": kicked_summary,
            "joined": joined_summary,
            "kickFailures": kick_failure_summary,
            "joinFailures": join_failure_summary,
            "pushed": 0,
            "pushFailed": 0,
        },
    });
    st.add_history(
        if skip_kick {
            "补满席位"
        } else {
            "自动补位"
        },
        &detail,
        history_result,
        &history_meta,
    );
    let ok = kick_failures.is_empty() && join_failures.is_empty();
    let finish_message = if !rotation_limit_skipped.is_empty() {
        format!(
            "已达到今日轮转上限 {}/{}",
            json::int(&rotation_budget_after, "count").unwrap_or(0),
            json::int(&rotation_budget_after, "limit").unwrap_or(3),
        )
    } else if ok {
        "轮换链路执行完成".to_owned()
    } else {
        "轮换完成，但存在未成功步骤".to_owned()
    };
    finish_rotation_progress(
        st,
        mother_id,
        if ok { "completed" } else { "partial" },
        &finish_message,
        &json!({
            "kicked": kicked.len(),
            "joined": joined_count,
            "accepted": accepted_seats,
            "pendingSetup": pending_setup,
            "pendingSync": 0,
            "pushed": 0,
            "skipped": rotation_limit_skipped.len(),
            "unfilledSeats": number_value(unfilled_seats),
            "failed": failure_count,
        }),
    );
    ctx.checkpoint(st).await;

    let mother = st
        .mother(mother_id)
        .cloned()
        .unwrap_or_else(|| initial_mother.clone());
    let public_kicked = kicked
        .iter()
        .filter_map(|child_id| st.child(child_id))
        .map(|child| model::public_child(child, None))
        .collect::<Vec<_>>();
    let public_joined = joined
        .iter()
        .filter_map(|child_id| st.child(child_id))
        .map(|child| model::public_child(child, None))
        .collect::<Vec<_>>();
    let seats_open = match (
        js_number_value(mother.get("seats")),
        js_number_value(mother.get("used")),
    ) {
        (Some(seats), Some(used)) => number_value((seats - used).max(0.0)),
        _ => Value::Null,
    };
    let seat_snapshot = truthy_or(
        &[
            json::at(&mother, "seatSnapshot"),
            json::at(&workspace, "seatSnapshot"),
        ],
        Value::Null,
    );
    json!({
        "ok": ok,
        "status": if ok { 200 } else { 207 },
        "kicked": public_kicked,
        "joined": public_joined,
        "acceptedSeats": accepted_seats,
        "unfilledSeats": number_value(unfilled_seats),
        "pendingSync": [],
        "kickFailures": kick_failures,
        "joinFailures": join_failures,
        "rotationLimitSkipped": rotation_limit_skipped,
        "kickWindow": kick_window,
        "kickAfterHours": if kick_window == "time" {
            number_value(kick_after_hours as f64)
        } else {
            Value::Null
        },
        "dailyRotationUsage": rotation_budget_after,
        "sub2apiPush": {
            "attempted": false,
            "ok": null,
            "status": null,
            "message": null,
            "pushed": 0,
            "failed": 0,
        },
        "rotationProgress": json::at(&mother, "rotationProgress").clone(),
        "seatsInUse": json::at(&mother, "used").clone(),
        "seatsOpen": seats_open,
        "seatSnapshot": seat_snapshot,
        "seatSource": seat_source,
        "seatSnapshotAt": seat_snapshot_at,
        "rotateExhausted": rotate_exhausted,
        "management": {
            "motherUsable": mother_usable,
            "usableAdmins": usable_admins.len(),
        },
        "adminRemoved": admin_removed,
        "admin": admin_result,
        "gateway": {
            "check": gateway_check,
            "retried": gateway_retried,
            "mother": mother_gateway,
            "pool": pool_sync,
            "released": gateway_releases,
            "adopted": gateway_adopted,
            "relogin": gateway_relogin,
            "deleted": deleted_count,
        },
    })
}

/// 原 `refillAllTeams`（4998-5017）
pub(crate) async fn refill_all_teams(
    ctx: &Ctx,
    st: &mut State,
    options: &Value,
    job: &Job,
) -> Value {
    job.note("正在同步网关 Free 池");
    let pool = gateway::sync_pool(ctx, st).await;
    let pool_ok = json::ok(&pool);
    let pool_error = if pool_ok {
        String::new()
    } else {
        message_or(&pool, "Free 池同步失败")
    };
    ctx.checkpoint(st).await;
    let mut configured = Vec::new();
    let mut skipped = Vec::new();
    for mother in &st.mothers {
        let id = json::text(mother, "id");
        if id.is_empty() || json::text(mother, "accountId").is_empty() {
            continue;
        }
        let team = json::text(mother, "team");
        if managers::needs_ban_review(mother) {
            skipped.push(skipped_team_with_reason(
                &id,
                &team,
                "授权结果待核实，暂停自动操作",
            ));
            continue;
        }
        if managers::team_management_blocked(st, &id) {
            skipped.push(skipped_team(&id, &team));
            continue;
        }
        configured.push(id);
    }
    let team_options = manual_options(ctx, st, options, Some(&pool)).await;
    let total = u64::try_from(configured.len()).unwrap_or(u64::MAX);
    let mut teams = Vec::with_capacity(configured.len());
    let mut cancelled = false;
    let mut processed = 0_usize;
    for (index, mother_id) in configured.iter().enumerate() {
        if job.cancelled() {
            cancelled = true;
            break;
        }
        job.progress(
            u64::try_from(index).unwrap_or(u64::MAX),
            total,
            &format!("正在处理 {}/{}", index.saturating_add(1), configured.len()),
        );
        let result = refill_team(ctx, st, mother_id, &team_options).await;
        processed = processed.saturating_add(1);
        if is_management_unavailable(&result) {
            let team = json::text(&result, "team");
            skipped.push(skipped_team_with_reason(
                mother_id,
                &team,
                MANAGEMENT_UNAVAILABLE_MESSAGE,
            ));
        } else {
            teams.push(result);
        }
        ctx.checkpoint(st).await;
    }
    job.progress(
        u64::try_from(processed).unwrap_or(u64::MAX),
        total,
        &format!("已处理 {processed}/{} 个 Team", configured.len()),
    );
    let mut kicked = Vec::new();
    let mut joined = Vec::new();
    let mut accepted_seats = 0_i64;
    let mut deleted = 0_i64;
    let mut admins_replaced = 0_i64;
    for result in &teams {
        if let Some(items) = json::at(result, "kicked").as_array() {
            kicked.extend(items.iter().cloned());
        }
        if let Some(items) = json::at(result, "joined").as_array() {
            joined.extend(items.iter().cloned());
        }
        accepted_seats =
            accepted_seats.saturating_add(json::int(result, "acceptedSeats").unwrap_or(0).max(0));
        deleted =
            deleted.saturating_add(json::int(json::at(result, "gateway"), "deleted").unwrap_or(0));
        if json::text(json::at(result, "admin"), "action") == "promoted" {
            admins_replaced = admins_replaced.saturating_add(1);
        }
    }
    let all_skipped = all_teams_skipped(teams.len(), skipped.len(), cancelled);
    let team_failures = teams
        .iter()
        .any(|result| json::at(result, "ok").as_bool() != Some(true));
    let (base_ok, status) = bulk_cycle_outcome(all_skipped, cancelled, team_failures);
    let all_ok = base_ok && !configured.is_empty();
    let mut result = json!({
        "ok": all_ok,
        "status": status,
        "teamCount": configured.len(),
        "kicked": kicked,
        "joined": joined,
        "acceptedSeats": accepted_seats,
        "deleted": deleted,
        "adminsReplaced": admins_replaced,
        "skipped": skipped,
        "pool": pool,
        "cancelled": cancelled,
        "teams": teams,
    });
    let skipped_count = skipped.len();
    if all_skipped {
        json::set(&mut result, "code", json!("management_unavailable"));
    }
    let mut message = if all_skipped {
        format!("{skipped_count} 个 Team 都需要转移")
    } else {
        String::new()
    };
    if cancelled {
        message = format!("已取消，已处理 {processed}/{} 个 Team", configured.len());
    }
    if !pool_error.is_empty() {
        let note = format!("Free 池同步失败，补位候选为空：{pool_error}");
        if message.is_empty() {
            message = note;
        } else {
            message.push_str(&format!("；{note}"));
        }
    }
    if !message.is_empty() {
        json::set(&mut result, "message", json!(message));
    }
    result
}

/// 原 `runMaintenanceCycle`（5449-5475）
pub(crate) async fn run_maintenance_cycle(
    ctx: &Ctx,
    st: &mut State,
    _options: &Value,
    job: &Job,
) -> Value {
    if json::at(&st.settings, "autoRefill").as_bool() != Some(true) {
        return json!({ "ok": false, "status": 204, "message": "auto_refill_disabled" });
    }
    let (automatic, mut skipped) = maintenance_rotation_teams(st);
    if automatic.is_empty() {
        if !skipped.is_empty() {
            return json!({
                "ok": false,
                "status": 409,
                "code": "management_unavailable",
                "message": format!("{} 个 Team 都需要转移", skipped.len()),
                "pool": null,
                "teams": [],
                "skipped": skipped,
            });
        }
        return json!({
            "ok": true,
            "status": 200,
            "message": "no_automatic_rotation_teams",
            "pool": null,
            "teams": [],
            "skipped": skipped,
        });
    }
    job.note("正在同步网关 Free 池");
    let pool = gateway::sync_pool(ctx, st).await;
    let pool_ok = json::ok(&pool);
    ctx.checkpoint(st).await;
    let rotate_exhausted = json::at(&st.settings, "kickOnExhausted").as_bool() != Some(false);
    let team_options =
        refill_pool_options(&json!({ "rotateExhausted": rotate_exhausted }), pool_ok);
    let total = u64::try_from(automatic.len()).unwrap_or(u64::MAX);
    let team_count = automatic.len();
    let mut teams = Vec::with_capacity(automatic.len());
    let mut team_skipped_flags: Vec<bool> = Vec::with_capacity(automatic.len());
    let mut unskipped_teams = 0_usize;
    let mut cancelled = false;
    for (index, mother) in automatic.into_iter().enumerate() {
        if cancelled || job.cancelled() {
            cancelled = true;
            break;
        }
        job.progress(
            u64::try_from(index).unwrap_or(u64::MAX),
            total,
            &format!("正在维护 {}/{team_count}", index.saturating_add(1)),
        );
        let mother_id = json::text(&mother, "id");
        let checked = sync::check_team(ctx, st, &mother_id).await;
        let refilled = if json::truthy(json::at(&checked, "syncOk"))
            && maintenance_refill_allowed(st, &mother_id)
        {
            Some(refill_team(ctx, st, &mother_id, &team_options).await)
        } else {
            None
        };
        let management_skipped = refilled.as_ref().is_some_and(is_management_unavailable);
        if management_skipped {
            let team_name = refilled
                .as_ref()
                .map_or_else(String::new, |result| json::text(result, "team"));
            skipped.push(skipped_team_with_reason(
                &mother_id,
                &team_name,
                MANAGEMENT_UNAVAILABLE_MESSAGE,
            ));
        } else {
            unskipped_teams = unskipped_teams.saturating_add(1);
        }
        let refilled_value = if management_skipped {
            Value::Null
        } else {
            refilled.unwrap_or(Value::Null)
        };
        teams.push(json!({
            "motherId": mother_id,
            "checked": checked,
            "refilled": refilled_value,
        }));
        team_skipped_flags.push(management_skipped);
        ctx.checkpoint(st).await;
    }
    let all_skipped = all_teams_skipped(unskipped_teams, skipped.len(), cancelled);
    let failed = teams
        .iter()
        .zip(team_skipped_flags.iter())
        .any(|(team, management_skipped)| {
            maintenance_team_failed(
                json::at(team, "checked"),
                json::at(team, "refilled"),
                *management_skipped,
            )
        });
    let processed = teams.len();
    let (ok, status) = bulk_cycle_outcome(all_skipped, cancelled, failed);
    let mut result = json!({
        "ok": ok,
        "status": status,
        "pool": pool,
        "cancelled": cancelled,
        "teams": teams,
        "skipped": skipped,
    });
    let skipped_count = skipped.len();
    if all_skipped {
        json::set(&mut result, "code", json!("management_unavailable"));
    }
    if all_skipped {
        json::set(
            &mut result,
            "message",
            json!(format!("{skipped_count} 个 Team 都需要转移")),
        );
    } else if cancelled {
        json::set(
            &mut result,
            "message",
            json!(format!("已取消，已维护 {processed}/{team_count} 个 Team")),
        );
    } else if !pool_ok {
        json::set(
            &mut result,
            "message",
            json!(format!(
                "Free 池同步失败，补位候选为空：{}",
                message_or(&pool, "Free 池同步失败")
            )),
        );
    }
    result
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )]

    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use gateway_fleet_kit::{
        Doc, Fault, FleetHost, HttpCall, HttpReply, HttpRoute, ProtocolRunner, RsPusher,
        RsReauthorizer, fault,
    };

    use super::*;

    #[derive(Default)]
    struct Offline {
        responses: std::sync::Mutex<std::collections::VecDeque<(&'static str, u16, Value)>>,
    }

    #[async_trait]
    impl FleetHost for Offline {
        async fn call(&self, _: &str, _: Value, _: Vec<u8>) -> Result<(Value, Vec<u8>), Fault> {
            Err(fault("offline"))
        }
        async fn admin_http(
            &self,
            _: &str,
            _: &str,
            _: Vec<(String, Vec<u8>)>,
            _: Vec<u8>,
            _: Duration,
        ) -> Result<HttpReply, Fault> {
            Err(fault("offline"))
        }
        async fn http(&self, _: HttpRoute, call: HttpCall) -> Result<HttpReply, Fault> {
            let Some((path, status, body)) = self.responses.lock().unwrap().pop_front() else {
                return Err(fault("offline"));
            };
            assert_eq!(call.method, "GET");
            assert!(call.url.contains(path));
            Ok(HttpReply {
                status,
                headers: vec![],
                body: serde_json::to_vec(&body).unwrap(),
            })
        }
        async fn doc_get(&self, _: &str, _: &str) -> Result<Option<Doc>, Fault> {
            Ok(None)
        }
        async fn doc_put(&self, _: &str, _: &str, _: Value, _: Option<u64>) -> Result<u64, Fault> {
            Ok(1)
        }
        async fn doc_set(&self, _: &str, _: &str, _: Value) -> Result<u64, Fault> {
            Ok(1)
        }
        async fn doc_delete(&self, _: &str, _: &str) -> Result<bool, Fault> {
            Ok(true)
        }
        async fn doc_list(&self, _: &str) -> Result<Vec<Doc>, Fault> {
            Ok(Vec::new())
        }
        fn data_dir(&self) -> &Path {
            Path::new(".")
        }
    }

    #[async_trait]
    impl ProtocolRunner for Offline {
        async fn run(&self, _: Value, _: Duration) -> Result<Value, Fault> {
            Err(fault("offline"))
        }
    }

    #[async_trait]
    impl RsPusher for Offline {
        async fn push(&self, _: Value) -> Result<Value, Fault> {
            Err(fault("offline"))
        }
    }

    #[async_trait]
    impl RsReauthorizer for Offline {
        async fn reauthorize(&self, _: Value) -> Result<Value, Fault> {
            Err(fault("offline"))
        }
        async fn reauth_jobs(&self, _: Vec<String>) -> Result<Value, Fault> {
            Ok(json!({}))
        }
    }

    #[derive(Default)]
    struct WorkspaceHost {
        invite_response: Option<Value>,
        released_account: std::sync::Mutex<Option<Value>>,
        directory: Option<Vec<Value>>,
        members: std::sync::Mutex<Vec<Value>>,
        requests: std::sync::Mutex<Vec<(String, String)>>,
    }

    #[async_trait]
    impl FleetHost for WorkspaceHost {
        async fn call(&self, _: &str, _: Value, _: Vec<u8>) -> Result<(Value, Vec<u8>), Fault> {
            Err(fault("offline"))
        }
        async fn admin_http(
            &self,
            method: &str,
            uri: &str,
            _: Vec<(String, Vec<u8>)>,
            body: Vec<u8>,
            _: Duration,
        ) -> Result<HttpReply, Fault> {
            let Some(items) = &self.directory else {
                return Err(fault("offline"));
            };
            let reply = |data: Value| {
                Ok(HttpReply {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(&json!({"code":200,"data":data})).unwrap(),
                })
            };
            if uri.starts_with("/api/admin/account-groups/options?") {
                return reply(
                    json!({"items":[{"id":"img","name":"ChatGPT Image"},{"id":"free","name":"GPT Free"},{"id":"pro","name":"GPT Pro"}]}),
                );
            }
            if uri == "/api/admin/accounts/overload-expiries" {
                return reply(json!({"rs":json::iso_from_ms(json::now_ms()+60000)}));
            }
            let mut released = self.released_account.lock().unwrap();
            match (method, uri) {
                ("GET", "/api/admin/accounts/detail?accountId=rs") => {
                    return reply(released.clone().unwrap_or_else(|| items[0].clone()));
                }
                ("POST", "/api/admin/accounts/refresh") => {
                    assert_eq!(
                        serde_json::from_slice::<Value>(&body).unwrap()["accountId"],
                        "rs"
                    );
                    *released = Some(
                        json!({"id":"rs","email":"target@example.com","accountId":"personal","planType":"free","enabled":true,"hasRefreshToken":true}),
                    );
                    return reply(json!({}));
                }
                ("POST", "/api/admin/accounts/batch-update") => {
                    let patch: Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(patch["accountIds"], json!(["rs"]));
                    assert_eq!(patch["groupIds"], json!(["img"]));
                    released.as_mut().unwrap()["groups"] =
                        json!([{"id":"img","name":"ChatGPT Image"}]);
                    return reply(json!({}));
                }
                _ => {}
            }
            assert_eq!(method, "GET");
            assert!(
                uri.starts_with("/api/admin/accounts?")
                    || uri.starts_with("/api/admin/accounts/status-page?")
            );
            Ok(HttpReply {
                status: 200,
                headers: vec![],
                body: serde_json::to_vec(
                    &json!({"code":200,"data":{"items":items,"page":{"total":items.len()}}}),
                )
                .unwrap(),
            })
        }
        async fn http(&self, _: HttpRoute, call: HttpCall) -> Result<HttpReply, Fault> {
            self.requests
                .lock()
                .unwrap()
                .push((call.method.clone(), call.url.clone()));
            let reply = |status: u16, body: Value| {
                Ok(HttpReply {
                    status,
                    headers: vec![],
                    body: serde_json::to_vec(&body).unwrap(),
                })
            };
            if let Some(response) = &self.invite_response {
                if call.method == "POST" && call.url.ends_with("/invites") {
                    return reply(
                        200,
                        json!({"account_invites":[{"id":"invite-a","email":"target@example.com"}]}),
                    );
                }
                if call.method == "POST" && call.url.ends_with("/invites/accept") {
                    return reply(200, response.clone());
                }
                if call.url.contains("/subscriptions?") {
                    return reply(
                        200,
                        json!({"seats_entitled":5,"seats_in_use":1,"seat_capacity":[{"type":"default","paid":5,"available":4,"held":0}]}),
                    );
                }
            }
            if call.method == "GET" && call.url.contains("/users?") {
                let members = self.members.lock().unwrap().clone();
                return reply(
                    200,
                    json!({
                        "items": members,
                        "total": members.len(),
                        "hasTotal": true,
                        "offset": 0,
                        "limit": 100,
                    }),
                );
            }
            if call.method == "GET" && call.url.contains("/invites?") {
                return reply(200, json!({"items": [], "total": 0}));
            }
            if call.method == "DELETE" && call.url.contains("/users/") {
                let member_id = call
                    .url
                    .rsplit('/')
                    .next()
                    .unwrap_or_default()
                    .split('?')
                    .next()
                    .unwrap_or_default()
                    .to_owned();
                self.members
                    .lock()
                    .unwrap()
                    .retain(|member| json::s(member, "id") != member_id);
                return reply(200, json!({"success": true}));
            }
            Err(fault("unexpected_workspace_http"))
        }
        async fn doc_get(&self, _: &str, _: &str) -> Result<Option<Doc>, Fault> {
            Ok(None)
        }
        async fn doc_put(&self, _: &str, _: &str, _: Value, _: Option<u64>) -> Result<u64, Fault> {
            Ok(1)
        }
        async fn doc_set(&self, _: &str, _: &str, _: Value) -> Result<u64, Fault> {
            Ok(1)
        }
        async fn doc_delete(&self, _: &str, _: &str) -> Result<bool, Fault> {
            Ok(true)
        }
        async fn doc_list(&self, _: &str) -> Result<Vec<Doc>, Fault> {
            Ok(Vec::new())
        }
        fn data_dir(&self) -> &Path {
            Path::new(".")
        }
    }

    #[async_trait]
    impl ProtocolRunner for WorkspaceHost {
        async fn run(&self, _: Value, _: Duration) -> Result<Value, Fault> {
            Err(fault("offline"))
        }
    }

    #[async_trait]
    impl RsPusher for WorkspaceHost {
        async fn push(&self, _: Value) -> Result<Value, Fault> {
            Err(fault("offline"))
        }
    }

    #[async_trait]
    impl RsReauthorizer for WorkspaceHost {
        async fn reauthorize(&self, _: Value) -> Result<Value, Fault> {
            Err(fault("offline"))
        }
        async fn reauth_jobs(&self, _: Vec<String>) -> Result<Value, Fault> {
            Ok(json!({}))
        }
    }

    fn workspace_ctx(host: Arc<WorkspaceHost>) -> Ctx {
        Ctx::new(host.clone(), host.clone(), host.clone(), host)
    }

    #[test]
    fn overview_keeps_search_emails_and_only_expands_the_requested_team() {
        let snapshot = json!({
            "mothers":[{"id":"a","email":"owner@example.org","members":[{}],"token":"excluded"}],
            "teams":[
                {"id":"a","currentAccounts":[{"email":" A+1@Example.org ","role":"account-owner"}]},
                {"id":"b","currentAccounts":[{"email":"a+2@example.org"}]}
            ],
            "children":[
                {"id":"c1","email":"a+1@example.org","joinedTeams":[{"team":"ws-a"}]},
                {"id":"c2","email":"a+2@example.org"}
            ]
        });
        let list = model::team_overview(&snapshot, None);
        assert_eq!(list["teams"][0]["memberEmails"], json!(["a+1@example.org"]));
        assert!(list["teams"][0].get("currentAccounts").is_none());
        assert!(list["mothers"][0].get("members").is_none());
        assert!(!list.to_string().contains("excluded"));
        assert_eq!(list["children"], json!([]));
        let detail = model::team_overview(&snapshot, Some("a"));
        assert_eq!(
            detail["teams"][0]["currentAccounts"],
            snapshot["teams"][0]["currentAccounts"]
        );
        assert!(detail["teams"][1].get("currentAccounts").is_none());
        assert_eq!(detail["children"], json!([snapshot["children"][0]]));
        assert_eq!(model::team_overview(&snapshot, Some("gone")), list);
    }

    #[tokio::test]
    async fn summary_excludes_invites_and_separates_workspace_from_group() {
        let snapshot = json!({
        "mothers":[
            {"id":"a","email":"a@example.org","accountId":"ws-a","banStatus":"banned"},
            {"id":"b","email":"b@example.org","accountId":"ws-b","teamName":"team-42"}
        ],
        "teams":[
            {"id":"a","currentAccounts":[{"email":"a@example.org"},{"email":"child@example.org","status":"banned"},{"email":"invite@example.org","status":"invite_pending"}]},
            {"id":"b","currentAccounts":[{"email":"other@example.org"},{"email":"wrong@example.org"},{"email":"pool@example.org"}]},
            {"id":"empty","currentAccounts":[]}
        ]});
        let ctx = workspace_ctx(Arc::new(WorkspaceHost {
            directory: Some(vec![
                json!({"id":"x","email":"other@example.org","accountId":"ws-a","planType":"team","groups":[{"name":"GPT Pro"}]}),
                json!({"id":"y","email":"wrong@example.org","accountId":"ws-b","planType":"team","groups":[{"name":"ChatGPT Team"}]}),
                json!({"id":"z","email":"pool@example.org","accountId":"personal","planType":"free","groups":[{"name":"ChatGPT Image"}]}),
            ]),
            ..Default::default()
        }));
        for id in [None, Some("a"), Some("b")] {
            let mut view = model::team_overview(&snapshot, id);
            gateway::project_directory(&ctx, &mut view, true).await;
            assert!(!view.to_string().contains("_memberFacts"));
            assert_eq!(
                view["teams"][0]["memberSummary"],
                json!({"total":2,"banned":2,"groupMismatch":0})
            );
            assert_eq!(view["teams"][1]["memberSummary"]["groupMismatch"], 1);
            if id == Some("b") {
                let rows = &view["teams"][1]["currentAccounts"];
                assert_eq!(rows[0]["gateway"]["workspaceMismatch"], true);
                assert_eq!(rows[0]["gateway"]["groupMismatch"], false);
                assert_eq!(rows[1]["gateway"]["groupMismatch"], true);
                assert_eq!(rows[2]["gateway"]["workspaceMismatch"], true);
                assert_eq!(rows[2]["gateway"]["groupMismatch"], false);
            }
        }
    }

    #[tokio::test]
    async fn detail_links_unique_emails_without_merging_plus_aliases() {
        let mut view = json!({
            "mothers":[{"id":"m","email":" Owner+1@example.com ","accountId":"ws-a"}],
            "teams":[{"id":"m","currentAccounts":[{"email":"owner+1@example.com"},{"email":"owner+2@example.com"},{"email":"owner@example.com"}]}]
        });
        let account = json!({"id":"one","accountId":"ws-a","email":"OWNER+1@example.com","status":"error","errorReason":"account_banned","groups":[{"name":"ChatGPT Team"}]});
        let duplicate = json!({"id":"two","email":"owner+2@example.com"});
        let ctx = workspace_ctx(Arc::new(WorkspaceHost {
            directory: Some(vec![
                account,
                duplicate,
                json!({"id":"three","email":"owner+2@example.com"}),
            ]),
            ..Default::default()
        }));
        gateway::project_directory(&ctx, &mut view, false).await;
        let rows = &view["teams"][0]["currentAccounts"];
        assert_eq!(rows[0]["gateway"], view["mothers"][0]["gateway"]);
        assert_eq!(rows[0]["gateway"]["errorReason"], "account_banned");
        assert_eq!(rows[1]["gateway"]["stale"], true);
        assert_eq!(rows[2]["gateway"]["role"], "missing");
        view["mothers"][0]["gateway"] = json!({"status":"normal"});
        gateway::project_directory(&ctx, &mut view, true).await;
        assert_eq!(
            view["mothers"][0]["gateway"]["errorReason"],
            "account_banned"
        );
        assert!(
            gateway::accounts_by_email(&ctx, "OWNER+2@example.com")
                .await
                .is_err()
        );
        gateway::project_directory(&offline_ctx(), &mut view, false).await;
        assert_eq!(view["mothers"][0]["gateway"]["stale"], true);
        assert_eq!(
            view["teams"][0]["currentAccounts"][0]["gateway"]["stale"],
            true
        );
    }

    fn removal_member(id: &str, email: &str, role: &str) -> Value {
        json!({
            "id": id,
            "email": email,
            "role": role,
            "status": "active",
            "accountUserId": format!("{id}__ws-a"),
        })
    }

    fn removal_state(host: &WorkspaceHost, child: Value) -> State {
        let members = host.members.lock().unwrap().clone();
        let mother = json!({
            "id": "m1",
            "team": "team-a",
            "accountId": "ws-a",
            "email": "mother@example.com",
            "accessToken": team_token("ws-a"),
            "members": members,
            "ownerAccounts": [],
        });
        State::for_test(json!({}), vec![mother], vec![child])
    }

    fn banned_removal_child() -> Value {
        json!({
            "id": "target",
            "email": "target@example.com",
            "status": "banned",
            "banStatus": "banned",
            "banReason": "OpenAI 账号已被停用或封禁",
            "bannedAt": "2026-12-16T00:00:00.000Z",
            "memberId": "remote-target",
            "accountUserId": "remote-target__ws-a",
            "team": "team-a",
            "workspaceHistory": [{
                "team": "team-a",
                "status": "active",
                "role": "member",
            }],
            "gateway": {
                "accountId": "acct-target",
                "role": "deleted",
                "status": "error",
                "errorReason": "account_banned",
                "enabled": false,
                "hasRefreshToken": false,
                "workspaceId": "ws-a",
                "checkedAt": "2026-12-17T00:00:00.000Z",
            },
        })
    }

    fn offline_ctx() -> Ctx {
        let host = Arc::new(Offline::default());
        Ctx::new(host.clone(), host.clone(), host.clone(), host)
    }

    #[tokio::test]
    async fn refill_acceptance_does_not_poll_rosters_or_confirm_membership() {
        for accepted in [true, false] {
            let host = Arc::new(WorkspaceHost {
                invite_response: Some(json!({"success":accepted})),
                ..Default::default()
            });
            let child = json!({"id":"target","email":"target@example.com","accessToken":"fixture","status":"ready"});
            let mut st = removal_state(&host, child);
            st.update_mother("m1",|m| m["seatSnapshot"]=json!({"seatsEntitled":5,"seatsInUse":1,"seatCapacity":[{"type":"default","paid":5,"available":4,"held":0}]}));
            let result = join::join_workspace(
                &workspace_ctx(host.clone()),
                &mut st,
                "target",
                &json!({"motherId":"m1","workspaceId":"ws-a","approve":true}),
                &json!({"refill":true,"selectedSeatType":"default"}),
            )
            .await;
            assert_eq!(json::ok(&result), accepted, "{result}");
            assert_eq!(json::flag(&result, "accepted"), accepted);
            let child = st.child("target").unwrap();
            assert!(!model::is_child_member_of_team(child, "team-a"));
            assert_eq!(
                model::seat_claim_for_child(&st, st.mother("m1").unwrap(), child).is_some(),
                accepted
            );
            let calls = host.requests.lock().unwrap();
            let invite = calls
                .iter()
                .position(|(method, url)| method == "POST" && url.ends_with("/invites"))
                .unwrap();
            assert!(
                calls
                    .iter()
                    .skip(invite + 1)
                    .all(|(_, url)| !url.contains("/users?") && !url.contains("/invites?"))
            );
            assert_eq!(
                calls
                    .iter()
                    .filter(|(_, url)| url.ends_with("/invites/accept"))
                    .count(),
                1
            );
        }
    }

    #[tokio::test]
    async fn refill_count_uses_gateway_plan_group_and_configuration_only() {
        let account = json!({"id":"a", "email":"user+1@example.org", "name":"Display",
            "accountId":"another-workspace", "planType":"Team", "enabled":true,
            "groups":[{"name":"GPT Pro"}], "concurrencyLimit":3, "weight":2});
        let settings = json!({"gateway":{"member":{"concurrencyLimit":3,"weight":2}}});
        let child = json!({"id":"child", "email":"User+1@example.org"});
        let st = State::for_test(settings, vec![], vec![child]);
        for (patch, expected) in [
            (json!({}), true),
            (json!({"planType":"free"}), false),
            (json!({"groups":[{"name":"ChatGPT Image"}]}), false),
            (
                json!({"groups":[{"name":"GPT Pro"},{"name":"GPT Free"}]}),
                false,
            ),
            (json!({"enabled":false}), false),
            (json!({"weight":1}), false),
            (json!({"concurrencyLimit":5}), false),
        ] {
            let host = Arc::new(WorkspaceHost {
                directory: Some(vec![merge_object(account.clone(), &patch)]),
                ..Default::default()
            });
            let result = verify_refill(&workspace_ctx(host), &st, "child").await;
            assert_eq!(result.is_ok(), expected, "{patch}");
            if !expected {
                let error = result.unwrap_err();
                let code = if patch.get("planType").is_some() {
                    "team_plan_unconfirmed"
                } else {
                    "refill_unconfirmed"
                };
                assert_eq!(error["code"], code);
            }
        }
        assert!(verify_refill(&offline_ctx(), &st, "child").await.is_err());
    }

    #[tokio::test]
    async fn overload_returns_to_image_and_cannot_refill_from_it() {
        let account = json!({"id":"rs","email":"target@example.com","accountId":"ws-a","planType":"team",
            "enabled":true,"hasRefreshToken":true,"status":"normal","groups":[{"id":"pro","name":"GPT Pro"}]});
        let host = Arc::new(WorkspaceHost {
            directory: Some(vec![account.clone()]),
            ..Default::default()
        });
        *host.members.lock().unwrap() = vec![
            removal_member("admin", "admin@example.com", "account-owner"),
            removal_member("remote-target", "target@example.com", "standard-user"),
        ];
        let child = json!({"id":"target","email":"target@example.com","team":"team-a","status":"active","memberId":"remote-target",
            "gateway":gateway::account_summary(&account,"member")});
        let mut st = removal_state(&host, child.clone());
        st.settings["gateway"] = json!({"poolGroupId":"img"});
        let ctx = workspace_ctx(host.clone());
        let groups = gateway::resolve_groups(&ctx, &mut st, false).await.unwrap();
        assert_eq!(groups.pool.id, "free");
        let expiries = gateway::overload_expiries(&ctx).await.unwrap();
        let summary = &child["gateway"];
        let expires = overload_expiry(summary, "ws-a", &expiries).unwrap();
        assert!(overload_expiry(summary, "other", &expiries).is_none());
        assert!(overload_expiry(summary, "ws-a", &json!({})).is_none());
        let expired = Removal::Overloaded {
            expires: json::now_ms() - 1,
        };
        let skipped = remove_member_safely(
            &ctx,
            &mut st,
            "m1",
            "target",
            expired,
            &mut vec![],
            &mut vec![],
        )
        .await;
        assert_eq!(skipped["code"], "overload_unconfirmed", "{skipped}");
        assert_eq!(host.members.lock().unwrap().len(), 2);
        let result = remove_member_safely(
            &ctx,
            &mut st,
            "m1",
            "target",
            Removal::Overloaded { expires },
            &mut vec![],
            &mut vec![],
        )
        .await;
        assert_eq!(result["gatewayRelease"]["action"], "returned", "{result}");
        assert_eq!(result["banned"], false);
        let returned = st.child("target").unwrap();
        assert_eq!(returned["gateway"]["role"], "image");
        assert_eq!(returned["retryReason"], "server_is_overloaded");
        assert!(overload_cooldown(returned));
        assert!(!gateway::pool_ready(returned));
        assert!(returned.get("gatewayRelease").is_none());
    }

    #[tokio::test]
    async fn quota_recheck_keeps_member_when_gateway_has_recovered() {
        let host = Arc::new(WorkspaceHost {
            directory: Some(vec![json!({
                "id":"rs", "email":"target@example.com", "accountId":"ws-a",
                "status":"normal", "enabled":true, "hasRefreshToken":true,
                "groups":[{"name":"GPT Pro"}]
            })]),
            ..Default::default()
        });
        *host.members.lock().unwrap() = vec![
            removal_member("remote-admin", "admin@example.com", "account-owner"),
            removal_member("remote-target", "target@example.com", "member"),
        ];
        let child = json!({
            "id":"target", "email":"target@example.com", "memberId":"remote-target",
            "team":"team-a", "status":"active", "gateway":{"role":"member","accountId":"rs","status":"quota_exhausted"}
        });
        let mut st = removal_state(&host, child);
        let result = remove_member_safely(
            &workspace_ctx(host.clone()),
            &mut st,
            "m1",
            "target",
            Removal::Scheduled,
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .await;
        assert_eq!(result["code"], "quota_unconfirmed", "{result}");
        assert_eq!(st.child("target").unwrap()["gateway"]["status"], "normal");
        assert!(
            host.requests
                .lock()
                .unwrap()
                .iter()
                .all(|(method, _)| method == "GET")
        );
    }

    #[tokio::test]
    async fn safe_removal_deletes_only_the_exact_member_and_reads_back() {
        let host = Arc::new(WorkspaceHost::default());
        *host.members.lock().unwrap() = vec![
            removal_member("remote-admin", "admin@example.com", "account-owner"),
            removal_member("remote-target", "target@example.com", "member"),
            removal_member("remote-other", "other@example.com", "member"),
        ];
        let mut st = removal_state(&host, banned_removal_child());
        let ctx = workspace_ctx(host.clone());
        let mut removed_ids = Vec::new();
        let mut removed_emails = Vec::new();
        let result = remove_member_safely(
            &ctx,
            &mut st,
            "m1",
            "target",
            Removal::Banned,
            &mut removed_ids,
            &mut removed_emails,
        )
        .await;
        assert!(json::ok(&result), "{result}");
        assert!(json::flag(&result, "removed"));
        assert_eq!(result["memberId"], "remote-target");
        assert_eq!(result["banned"], true);
        assert_eq!(result["gatewayOk"], false);
        let requests = host.requests.lock().unwrap().clone();
        assert_eq!(
            requests
                .iter()
                .filter(|(method, _)| method == "DELETE")
                .count(),
            1
        );
        assert!(
            requests
                .iter()
                .all(|(method, _)| method == "GET" || method == "DELETE")
        );
        assert!(
            requests
                .iter()
                .any(|(_, url)| url.ends_with("/users/remote-target"))
        );
        assert_eq!(host.members.lock().unwrap().len(), 2);
        assert_eq!(st.child("target").unwrap()["status"], "banned");
        assert_eq!(
            st.mother("m1").unwrap()["members"].as_array().map(Vec::len),
            Some(2)
        );
        assert_eq!(removed_ids, vec!["remote-target", "remote-target__ws-a"]);
        assert_eq!(removed_emails, vec!["target@example.com"]);
        assert!(st.mother("m1").unwrap().get("rotationProgress").is_none());
    }

    #[tokio::test]
    async fn safe_removal_refuses_gateway_conflict_before_touching_roster() {
        let host = Arc::new(WorkspaceHost::default());
        let mut child = banned_removal_child();
        child["gateway"] = json!({
            "accountId": "acct-target",
            "role": "member",
            "status": "active",
            "errorReason": "",
            "enabled": true,
            "hasRefreshToken": true,
            "workspaceId": "ws-a",
            "checkedAt": "2026-12-17T00:00:00.000Z",
        });
        let mut st = removal_state(&host, child);
        let ctx = workspace_ctx(host.clone());
        let result = remove_member_safely(
            &ctx,
            &mut st,
            "m1",
            "target",
            Removal::Banned,
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .await;
        assert_eq!(result["code"], "gateway_unverified");
        assert!(host.requests.lock().unwrap().is_empty());
        assert_eq!(st.child("target").unwrap()["status"], "banned");
    }

    #[tokio::test]
    async fn safe_removal_requires_another_valid_manager() {
        let host = Arc::new(WorkspaceHost::default());
        let mother = json!({
            "id": "m1",
            "team": "team-a",
            "accountId": "ws-a",
            "email": "mother@example.com",
            "status": "banned",
            "banStatus": "banned",
            "bannedAt": "2026-12-16T00:00:00.000Z",
            "accessToken": team_token("ws-a"),
            "members": [
                removal_member("remote-target", "target@example.com", "account-owner"),
                removal_member("remote-other", "other@example.com", "member"),
            ],
        });
        let mut child = banned_removal_child();
        child["workspaceHistory"][0]["role"] = json!("account-owner");
        child["workspaceTokens"] = json!({
            "ws-a": {"accessToken": team_token("ws-a")},
        });
        let mut st = State::for_test(json!({}), vec![mother], vec![child]);
        let ctx = workspace_ctx(host.clone());
        let result = remove_member_safely(
            &ctx,
            &mut st,
            "m1",
            "target",
            Removal::Banned,
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .await;
        assert_eq!(result["code"], "workspace_owner_token_required");
        assert!(host.requests.lock().unwrap().is_empty());
        assert_eq!(st.child("target").unwrap()["status"], "banned");
    }

    #[tokio::test]
    async fn safe_removal_protects_last_member_and_ambiguous_roster_identity() {
        let host = Arc::new(WorkspaceHost::default());
        *host.members.lock().unwrap() = vec![removal_member(
            "remote-target",
            "target@example.com",
            "member",
        )];
        let mut st = removal_state(&host, banned_removal_child());
        let ctx = workspace_ctx(host.clone());
        let result = remove_member_safely(
            &ctx,
            &mut st,
            "m1",
            "target",
            Removal::Banned,
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .await;
        assert_eq!(result["code"], "minimum_workspace_member_required");
        assert!(
            host.requests
                .lock()
                .unwrap()
                .iter()
                .all(|(method, _)| method != "DELETE")
        );

        let ambiguous_host = Arc::new(WorkspaceHost::default());
        *ambiguous_host.members.lock().unwrap() = vec![
            removal_member("remote-a", "target@example.com", "member"),
            removal_member("remote-b", "target@example.com", "member"),
        ];
        let mut child = banned_removal_child();
        json::del(&mut child, "memberId");
        json::del(&mut child, "accountUserId");
        let mut st = removal_state(&ambiguous_host, child);
        let ctx = workspace_ctx(ambiguous_host.clone());
        let result = remove_member_safely(
            &ctx,
            &mut st,
            "m1",
            "target",
            Removal::Banned,
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .await;
        assert_eq!(result["code"], "member_identity_ambiguous");
        assert!(
            ambiguous_host
                .requests
                .lock()
                .unwrap()
                .iter()
                .all(|(method, _)| method != "DELETE")
        );
    }

    #[tokio::test]
    async fn owner_fallback_reads_both_lists_and_failed_invite_read_preserves_snapshot() {
        let members =
            json!({"items":[{"id":"a","email":"a@example.test","role":"account-owner"}],"total":1});
        let host=Arc::new(Offline {responses:std::sync::Mutex::new([
            ("/users?",401,json!({})),
            ("/users?",200,members.clone()),
            ("/invites?",200,json!({"items":[{"email_address":"new@example.test","id":"invite"}],"total":1})),
            ("/users?",200,json!({"items":[],"total":0})),
            ("/invites?",200,json!({"items":[],"total":1})),
        ].into())});
        let ctx = Ctx::new(host.clone(), host.clone(), host.clone(), host.clone());
        let token = team_token("ws");
        let mother = json!({"id":"m","accountId":"ws","team":"ws","email":"a@example.test","accessToken":token,
            "ownerAccounts":[{"email":"other@example.test","accessToken":format!("{token}2")}]});
        let mut st = State::for_test(json!({}), vec![mother], vec![]);
        let result = sync::read_back(&ctx, &mut st, "m").await;
        assert!(json::ok(&result), "{}", json::text(&result, "message"));
        let roster = st.mothers[0]["officialRoster"].clone();
        assert_eq!(roster["invitations"][0]["inviteId"], "invite");
        assert!(!json::ok(&sync::read_back(&ctx, &mut st, "m").await));
        assert_eq!(st.mothers[0]["officialRoster"], roster);
        assert_eq!(st.mothers[0]["email"], "a@example.test");
        assert!(host.responses.lock().unwrap().is_empty());
    }

    fn team_token(account_id: &str) -> String {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        let header = URL_SAFE_NO_PAD.encode("{}");
        let exp = json::now_ms() / 1000 + 3600;
        let payload = URL_SAFE_NO_PAD.encode(
            json!({ "exp": exp, "auth": { "chatgpt_account_id": account_id } }).to_string(),
        );
        format!("{header}.{payload}.sig")
    }

    fn admin_child(id: &str, team: &str, banned: bool) -> Value {
        json!({
            "id": id,
            "email": format!("{id}@example.com"),
            "status": if banned { "banned" } else { "active" },
            "workspaceHistory": [{
                "team": team,
                "status": "active",
                "role": "account-owner",
            }],
        })
    }

    #[test]
    fn refill_pool_options_mark_unavailable_only_on_pool_failure() {
        let base = json!({ "skipKick": true, "maxJoins": 2 });
        let synced = refill_pool_options(&base, true);
        assert_eq!(json::at(&synced, "poolSynced").as_bool(), Some(true));
        assert_eq!(json::at(&synced, "skipKick").as_bool(), Some(true));
        assert_eq!(json::at(&synced, "maxJoins").as_i64(), Some(2));
        assert!(json::at(&synced, "poolUnavailable").is_null());
        assert!(json::at(&base, "poolSynced").is_null());

        let failed = refill_pool_options(&Value::Null, false);
        assert_eq!(json::at(&failed, "poolSynced").as_bool(), Some(true));
        assert_eq!(json::at(&failed, "poolUnavailable").as_bool(), Some(true));
        let cleared = refill_pool_options(&json!({ "poolUnavailable": true }), true);
        assert!(json::at(&cleared, "poolUnavailable").is_null());
    }

    #[test]
    fn pool_unavailable_failure_uses_pool_phase_and_fixed_message() {
        let failure = pool_unavailable_failure(502);
        assert_eq!(json::s(&failure, "phase"), "pool");
        assert_eq!(json::s(&failure, "code"), "pool_unavailable");
        assert_eq!(
            json::s(&failure, "message"),
            "Free 池分组读取失败，本轮不补位"
        );
    }

    #[test]
    fn maintenance_selection_uses_workspace_and_admin_fallback() {
        let mothers = vec![
            json!({ "id": "healthy", "team": "team-healthy", "accountId": "ws-healthy" }),
            json!({
                "id": "banned-no-admin",
                "team": "team-dead",
                "accountId": "ws-dead",
                "status": "banned",
            }),
            json!({
                "id": "banned-with-admin",
                "team": "team-admin",
                "accountId": "ws-admin",
                "banStatus": "banned",
            }),
            json!({ "id": "no-workspace", "team": "team-nows" }),
            json!({
                "id": "disabled",
                "team": "team-off",
                "accountId": "ws-off",
                "rotationEnabled": false,
            }),
        ];
        let children = vec![
            admin_child("admin-ok", "team-admin", false),
            admin_child("admin-banned", "team-dead", true),
            admin_child("admin-off", "team-off", false),
        ];
        let st = State::for_test(json!({}), mothers, children);
        let (automatic, skipped) = maintenance_rotation_teams(&st);
        let ids = automatic
            .iter()
            .map(|mother| json::text(mother, "id"))
            .collect::<Vec<_>>();
        assert_eq!(
            ids,
            vec!["healthy".to_owned(), "banned-with-admin".to_owned()]
        );
        assert_eq!(
            skipped,
            vec![json!({
                "motherId": "banned-no-admin",
                "team": "team-dead",
                "reason": "母号和管理员都已封禁，需要转移 Team",
            })]
        );
    }

    #[test]
    fn maintenance_refill_allowed_needs_mother_or_unbanned_admin() {
        let mothers = vec![
            json!({ "id": "healthy", "team": "team-healthy", "accountId": "ws1" }),
            json!({
                "id": "banned-with-admin",
                "team": "team-admin",
                "accountId": "ws2",
                "status": "banned",
            }),
            json!({
                "id": "banned-no-admin",
                "team": "team-dead",
                "accountId": "ws3",
                "status": "banned",
            }),
        ];
        let children = vec![
            admin_child("admin-ok", "team-admin", false),
            admin_child("admin-banned", "team-dead", true),
        ];
        let st = State::for_test(json!({}), mothers, children);
        assert!(maintenance_refill_allowed(&st, "healthy"));
        assert!(maintenance_refill_allowed(&st, "banned-with-admin"));
        assert!(!maintenance_refill_allowed(&st, "banned-no-admin"));
        assert!(!maintenance_refill_allowed(&st, "missing"));
    }

    #[test]
    fn pool_unavailable_empties_refill_candidates_even_with_stale_summaries() {
        let mother = json!({
            "id": "m1",
            "team": "team-pool",
            "accountId": "ws-pool",
            "members": [],
        });
        let stale_pool_child = json!({
            "id": "c1",
            "email": "pool@example.com",
            "password": "pw",
            "status": "ready",
            "workspaceHistory": [],
            "gateway": {
                "role": "pool",
                "planType": "free",
                "enabled": true,
                "hasRefreshToken": true,
                "status": "normal",
                "accountId": "acct_pool",
                "groups":[{"name":"GPT Free"}],
            },
        });
        let st = State::for_test(json!({}), vec![mother.clone()], vec![stale_pool_child]);
        let identities = policy::team_management_identities(&st.mothers);
        assert_eq!(
            refill_candidate_pool(&st, &mother, &identities, false, false),
            vec!["c1".to_owned()]
        );
        assert!(refill_candidate_pool(&st, &mother, &identities, false, true).is_empty());
    }

    #[test]
    fn ban_verdict_four_outcomes_match_refill_contract() {
        let healthy = json!({
            "role": "member",
            "accountId": "acct_1",
            "enabled": true,
            "hasRefreshToken": true,
            "status": "normal",
            "errorReason": "",
            "checkedAt": "2026-12-15T09:00:00.000Z",
        });
        let gateway_banned = json!({
            "role": "member",
            "accountId": "acct_1",
            "enabled": true,
            "hasRefreshToken": true,
            "status": "normal",
            "errorReason": "account_banned",
            "checkedAt": "2026-12-15T09:00:00.000Z",
        });
        let stale = json!({
            "role": "member",
            "accountId": "acct_1",
            "enabled": true,
            "hasRefreshToken": true,
            "status": "normal",
            "errorReason": "",
            "stale": true,
        });
        assert_eq!(
            gateway::ban_verdict(&json!({ "status": "active", "gateway": healthy })),
            "clear"
        );
        assert_eq!(
            gateway::ban_verdict(&json!({ "status": "banned", "gateway": healthy })),
            "conflict"
        );
        assert_eq!(
            gateway::ban_verdict(&json!({ "status": "banned", "gateway": stale })),
            "unknown"
        );
        assert_eq!(
            gateway::ban_verdict(&json!({ "status": "banned", "gateway": gateway_banned })),
            "banned"
        );
    }

    #[test]
    fn ban_block_failures_match_review_contract() {
        let conflict = ban_block_failure("c1", "a@example.com", "conflict", false, true).unwrap();
        assert_eq!(json::s(&conflict, "phase"), "kick");
        assert_eq!(json::s(&conflict, "code"), "ban_unconfirmed");
        assert_eq!(
            json::s(&conflict, "message"),
            "本地记为封禁，但网关账号正常，未移出；请先检测该 Team"
        );
        let unknown = ban_block_failure("c2", "b@example.com", "unknown", true, true).unwrap();
        assert_eq!(json::s(&unknown, "phase"), "kick");
        assert_eq!(json::s(&unknown, "code"), "gateway_unverified");
        assert_eq!(
            json::s(&unknown, "message"),
            "网关账号状态读取失败，本轮不移出"
        );
        let admin_blocked =
            ban_block_failure("c3", "c@example.com", "banned", true, false).unwrap();
        assert_eq!(json::s(&admin_blocked, "code"), "mother_unavailable");
        assert!(ban_block_failure("c4", "d@example.com", "banned", false, false).is_none());
        assert!(ban_block_failure("c5", "e@example.com", "banned", true, true).is_none());
        assert!(ban_block_failure("c6", "f@example.com", "clear", false, true).is_none());
    }

    #[test]
    fn confirmed_local_bans_with_historical_signals_are_not_deferred() {
        let confirmed = json!({
            "status": "banned",
            "banStatus": "banned",
            "banSignal": { "state": "confirmed", "source": "rs+plugin" },
        });
        let pending = json!({
            "status": "active",
            "banStatus": "clear",
            "banSignal": { "state": "pending", "source": "rs" },
        });
        assert!(!awaits_ban_sync(&confirmed));
        assert!(awaits_ban_sync(&pending));
        assert!(!awaits_ban_sync(&json!({ "status": "active" })));
    }

    #[test]
    fn ban_removal_accepts_gateway_ban_or_absent_account() {
        let child = |gateway: Value| json!({ "status": "banned", "gateway": gateway });
        let missing = child(json!({ "role": "missing", "checkedAt": "2026-12-16T15:50:00Z" }));
        let deleted = child(json!({ "role": "deleted", "errorReason": "account_banned" }));
        let reported = child(json!({
            "role": "member",
            "accountId": "acct_1",
            "enabled": true,
            "hasRefreshToken": true,
            "status": "normal",
            "errorReason": "account_banned",
        }));
        let healthy = child(json!({
            "role": "member",
            "accountId": "acct_1",
            "enabled": true,
            "hasRefreshToken": true,
            "status": "normal",
            "errorReason": "",
        }));
        let unconfirmed_active = child(json!({
            "role": "pool",
            "accountId": "acct_1",
            "enabled": true,
            "hasRefreshToken": false,
            "status": "normal",
            "errorReason": "",
        }));
        assert_eq!(gateway::ban_verdict(&missing), "banned");
        assert_eq!(gateway::ban_verdict(&healthy), "conflict");
        assert!(gateway_ban_or_absent(&missing));
        assert!(gateway_ban_or_absent(&deleted));
        assert!(gateway_ban_or_absent(&reported));
        assert!(!gateway_ban_or_absent(&healthy));
        assert!(!gateway_ban_or_absent(&unconfirmed_active));
    }

    #[test]
    fn mother_gateway_failure_records_only_unexpected_codes() {
        assert!(mother_gateway_failure(&json!({ "ok": true, "status": 200 })).is_none());
        assert!(
            mother_gateway_failure(&json!({
                "ok": false,
                "status": 409,
                "code": "mother_banned",
            }))
            .is_none()
        );
        assert!(
            mother_gateway_failure(&json!({
                "ok": false,
                "status": 409,
                "code": "mother_credentials_unavailable",
            }))
            .is_none()
        );
        let failure = mother_gateway_failure(&json!({
            "ok": false,
            "status": 409,
            "code": "gateway_account_conflict",
            "message": "网关里同邮箱账号属于其他工作区，未改动",
        }))
        .unwrap();
        assert_eq!(json::s(&failure, "phase"), "mother");
        assert_eq!(json::s(&failure, "code"), "gateway_account_conflict");
        assert_eq!(json::at(&failure, "status").as_i64(), Some(409));
    }

    #[test]
    fn pool_unavailable_failure_only_recorded_when_seats_are_open() {
        assert!(!should_record_pool_unavailable(0.0));
        assert!(should_record_pool_unavailable(1.0));
    }

    #[test]
    fn retry_release_failures_map_to_gateway_kick_failures() {
        let retried = json!({
            "failed": [{
                "id": "c1",
                "email": "a@example.com",
                "code": "gateway_delete_unconfirmed",
                "message": "删除未确认",
            }],
        });
        let failures = retry_release_failures(&retried);
        assert_eq!(failures.len(), 1);
        assert_eq!(json::s(&failures[0], "phase"), "gateway");
        assert_eq!(json::s(&failures[0], "code"), "gateway_delete_unconfirmed");
        assert_eq!(json::s(&failures[0], "id"), "c1");
        assert_eq!(json::at(&failures[0], "status").as_i64(), Some(502));
    }

    #[test]
    fn gateway_backfill_requires_known_clear_non_member_summary() {
        let summary = |role: &str, stale: bool| {
            json!({
                "role": role,
                "stale": stale,
                "accountId": "acct_1",
                "enabled": true,
                "hasRefreshToken": true,
                "status": "normal",
                "errorReason": "",
            })
        };
        let child = |gateway: Value, status: &str| {
            json!({
                "id": "c1",
                "email": "c@example.com",
                "status": status,
                "workspaceHistory": [{ "team": "team-a", "status": "active" }],
                "gateway": gateway,
            })
        };
        assert!(needs_gateway_backfill(
            &child(summary("pool", false), "active"),
            "team-a"
        ));
        assert!(!needs_gateway_backfill(
            &child(summary("member", false), "active"),
            "team-a"
        ));
        assert!(!needs_gateway_backfill(
            &child(summary("pool", true), "active"),
            "team-a"
        ));
        assert!(!needs_gateway_backfill(
            &child(summary("pool", false), "banned"),
            "team-a"
        ));
        assert!(!needs_gateway_backfill(
            &child(Value::Null, "active"),
            "team-a"
        ));
        assert!(!needs_gateway_backfill(
            &child(summary("pool", false), "active"),
            "team-b"
        ));
    }

    #[tokio::test]
    async fn admin_promotion_runs_after_admin_removed_even_when_setting_disabled() {
        let ctx = offline_ctx();
        let mother = json!({
            "id": "m1",
            "team": "team-a",
            "accountId": "ws-a",
            "email": "mother@example.com",
            "accessToken": team_token("ws-a"),
        });
        let mut st = State::for_test(
            json!({ "promoteJoinedAccounts": false }),
            vec![mother],
            vec![],
        );
        let disabled = ensure_team_admin(&ctx, &mut st, "m1", "team-a", &[], false).await;
        assert_eq!(json::at(&disabled, "ok").as_bool(), Some(true));
        assert_eq!(json::s(&disabled, "action"), "disabled");
        let forced = ensure_team_admin(&ctx, &mut st, "m1", "team-a", &[], true).await;
        assert_eq!(json::at(&forced, "ok").as_bool(), Some(false));
        assert_eq!(json::s(&forced, "code"), "admin_candidate_missing");
    }

    #[tokio::test]
    async fn management_unavailable_returns_skipped_result_early() {
        let ctx = offline_ctx();
        let mother = json!({
            "id": "m1",
            "team": "team-a",
            "accountId": "ws-a",
            "status": "unconfigured",
        });
        let mut st = State::for_test(json!({ "autoRefill": true }), vec![mother], vec![]);
        let result = refill_team_internal(&ctx, &mut st, "m1", &json!({})).await;
        assert_eq!(json::at(&result, "ok").as_bool(), Some(false));
        assert_eq!(json::at(&result, "status").as_i64(), Some(409));
        assert_eq!(json::s(&result, "code"), "management_unavailable");
        assert_eq!(
            json::s(&result, "message"),
            "母号和管理员都不可用，需要转移 Team"
        );
        assert_eq!(json::at(&result, "skipped").as_bool(), Some(true));
        assert_eq!(json::s(&result, "motherId"), "m1");
        assert_eq!(json::s(&result, "team"), "team-a");
        assert!(is_management_unavailable(&result));
        assert!(!is_management_unavailable(
            &json!({ "ok": true, "skipped": true })
        ));
        assert!(!is_management_unavailable(
            &json!({ "ok": false, "code": "management_unavailable" })
        ));
    }

    #[tokio::test]
    async fn recorded_mother_ban_skips_credential_recovery_and_refill() {
        let ctx = offline_ctx();
        let mother = json!({
            "id": "m1",
            "team": "team-a",
            "accountId": "ws-a",
            "email": "mother@example.com",
            "status": "unconfigured",
            "managementStatus": "auth_required",
            "banStatus": "banned",
            "recoveryBlocked": "account_banned",
            "banReason": "OpenAI 账号已被停用或封禁",
            "ownerAccounts": [{
                "email": "mother@example.com",
                "password": "offline-fixture",
                "totp": "offline-fixture",
                "refreshToken": "offline-fixture",
            }],
        });
        let mut st = State::for_test(json!({ "autoRefill": true }), vec![mother], vec![]);

        let recovery = managers::recover_team_manager_token(
            &ctx,
            &mut st,
            "m1",
            &json!({ "force": true, "allowCredentialLogin": true }),
        )
        .await;
        assert_eq!(json::s(&recovery, "code"), "account_banned");
        assert_eq!(recovery["source"], "recorded_account_ban");
        assert!(
            st.mother("m1")
                .unwrap()
                .get("lastManagerRecoveryAttemptAt")
                .is_none()
        );

        let blocked = sync::sync_mother_workspace(&ctx, &mut st, "m1", &json!({})).await;
        assert!(!json::ok(&blocked));
        let stored = st.mother("m1").unwrap();
        assert!(json::ms_at(stored, "lastWorkspaceSyncAt").is_some());
        assert!(!json::ok(&stored["lastMembersProbe"]));
        assert!(stored["lastSuccessfulMembersSyncAt"].is_null());

        let result = refill_team_internal(&ctx, &mut st, "m1", &json!({})).await;
        assert_eq!(result["status"], 409);
        assert_eq!(result["code"], "management_unavailable");
        assert_eq!(result["skipped"], true);
        assert_eq!(result["team"], "team-a");
        assert!(is_management_unavailable(&result));
        assert!(
            st.mother("m1")
                .unwrap()
                .get("lastManagerRecoveryAttemptAt")
                .is_none()
        );
    }

    #[tokio::test]
    async fn linked_member_check_reads_gateway_windows_and_preserves_local_history() {
        let now = json::now_ms();
        let account = json!({
            "id":"rs", "accountId":"ws-a", "enabled":true, "status":"quota_exhausted", "hasRefreshToken":true,
            "quota":{"refreshedAt":json::iso_from_ms(now),"windows":[
                {"accountWide":true,"windowSeconds":18000,"usedPercent":100,"limitReached":true,"resetAt":json::iso_from_ms(now + 60_000)}
            ]}
        });
        let mother = json!({"id":"m1","accountId":"ws-a","team":"team-a"});
        let child = json!({"id":"c1","team":"team-a","email":"member@example.org","quota5h":92,
            "gateway":gateway::account_summary(&account,"member")});
        let mut st = State::for_test(json!({}), vec![mother.clone()], vec![child.clone()]);
        let result = sync::check_member(&offline_ctx(), &mut st, "m1", &mother, "c1", "5h")
            .await
            .unwrap();
        assert_eq!(result["quotaSource"], "gateway");
        assert_eq!(result["quota5h"], 0.0);
        assert!(result["quota7d"].is_null());
        assert_eq!(st.child("c1"), Some(&child));
    }

    #[tokio::test]
    async fn check_member_skips_recorded_ban_without_probe_or_marker_loss() {
        let ctx = offline_ctx();
        let mother = json!({
            "id": "m1",
            "team": "team-a",
            "accountId": "ws-a",
        });
        let child = json!({
            "id": "c1",
            "email": "banned-child@example.com",
            "team": "team-a",
            "status": "banned",
            "banStatus": "banned",
            "banReason": "OpenAI 账号已被停用或封禁",
            "bannedAt": "2026-12-16T00:00:00Z",
        });
        let mut st = State::for_test(json!({}), vec![mother.clone()], vec![child]);
        let row = sync::check_member(&ctx, &mut st, "m1", &mother, "c1", "5h")
            .await
            .expect("member row");
        assert_eq!(row["banned"], true);
        assert_eq!(row["probeSkipped"], true);
        assert_eq!(row["tokenRecovery"]["attempted"], false);
        let stored = st.child("c1").unwrap();
        assert_eq!(stored["banStatus"], "banned");
        assert_eq!(stored["bannedAt"], "2026-12-16T00:00:00Z");
        assert_eq!(stored["banReason"], "OpenAI 账号已被停用或封禁");
    }

    #[tokio::test]
    async fn recover_skips_recorded_banned_admin_credentials() {
        let ctx = offline_ctx();
        let mother = json!({
            "id": "m1",
            "team": "team-a",
            "accountId": "ws-a",
            "email": "mother@example.com",
            "status": "online",
            "ownerAccounts": [{
                "email": "banned-admin@example.com",
                "password": "offline-fixture",
                "totp": "offline-fixture",
                "refreshToken": "offline-fixture",
            }],
        });
        let child = json!({
            "id": "c1",
            "email": "banned-admin@example.com",
            "status": "banned",
            "banStatus": "banned",
            "workspaceHistory": [{
                "team": "team-a",
                "status": "active",
                "role": "account-owner",
            }],
        });
        let mut st = State::for_test(json!({}), vec![mother], vec![child]);
        let result = managers::recover_team_manager_token(
            &ctx,
            &mut st,
            "m1",
            &json!({ "force": true, "allowCredentialLogin": true }),
        )
        .await;
        assert!(!json::ok(&result));
        assert_eq!(json::s(&result, "code"), "");
        assert!(json::arr(&result, "failures").is_empty());
        assert_eq!(st.child("c1").unwrap()["banStatus"], "banned");
    }

    #[tokio::test]
    async fn check_team_stops_after_all_management_credentials_fail() {
        let ctx = offline_ctx();
        let mother = json!({
            "id": "m1",
            "team": "team-a",
            "accountId": "ws-a",
            "email": "mother@example.com",
            "status": "unconfigured",
            "managementStatus": "auth_required",
            "password": "offline-fixture",
            "totp": "offline-fixture",
            "ownerAccounts": [],
        });
        let mut st = State::for_test(json!({}), vec![mother], vec![]);
        let result = sync::check_team(&ctx, &mut st, "m1").await;
        assert_eq!(result["code"], "management_unavailable");
        assert_eq!(result["managementUnavailable"], true);
        assert_eq!(result["skipped"], true);
        assert_eq!(result["ownerProbe"], Value::Null);
        assert!(json::arr(&result, "results").is_empty());
        assert_eq!(json::int(&result, "checked"), Some(0));
    }

    #[tokio::test]
    async fn ambiguous_ban_skips_without_writing_an_account_ban() {
        let ctx = offline_ctx();
        let mother = json!({"id":"m","accountId":"ws","team":"ws","authorizationResult":{"status":"ban_review"}});
        let mut st = State::for_test(json!({}), vec![mother.clone()], vec![]);
        assert!(maintenance_rotation_teams(&st).0.is_empty());
        assert_eq!(
            sync::check_team(&ctx, &mut st, "m").await["code"],
            "ban_review"
        );
        assert_eq!(
            refill_team_internal(&ctx, &mut st, "m", &json!({})).await["code"],
            "ban_review"
        );
        assert_eq!(st.mothers[0], mother);
    }

    #[test]
    fn bulk_all_skipped_and_partial_skipped_outcomes_differ() {
        assert!(all_teams_skipped(0, 2, false));
        assert!(!all_teams_skipped(1, 1, false));
        assert!(!all_teams_skipped(0, 0, false));
        assert!(!all_teams_skipped(0, 2, true));
        assert_eq!(bulk_cycle_outcome(true, false, false), (false, 409));
        assert_eq!(bulk_cycle_outcome(false, false, false), (true, 200));
        assert_eq!(bulk_cycle_outcome(false, false, true), (false, 207));
        assert_eq!(bulk_cycle_outcome(false, true, false), (false, 207));

        let checked_ok = json!({ "syncOk": true });
        let checked_failed = json!({ "syncOk": false });
        let refilled_ok = json!({ "ok": true });
        let refilled_failed = json!({ "ok": false });
        assert!(!maintenance_team_failed(&checked_ok, &Value::Null, true));
        assert!(maintenance_team_failed(&checked_ok, &Value::Null, false));
        assert!(maintenance_team_failed(&checked_failed, &Value::Null, true));
        assert!(!maintenance_team_failed(&checked_ok, &refilled_ok, false));
        assert!(maintenance_team_failed(
            &checked_ok,
            &refilled_failed,
            false
        ));
    }

    #[test]
    fn team_login_tracker_prevents_duplicate_relogin_in_same_round() {
        let mut tracker = TeamLoginTracker::default();
        assert!(tracker.relogin_allowed("c1", "team_token_missing", true));
        tracker.note_team_login("c1");
        tracker.note_team_login("c1");
        assert_eq!(tracker.login_ids.len(), 1);
        assert!(!tracker.relogin_allowed("c1", "team_token_missing", true));
        assert!(!tracker.relogin_allowed("c2", "team_token_missing", false));
        assert!(!tracker.relogin_allowed("c2", "other_error", true));
        assert!(tracker.relogin_allowed("c2", "team_token_missing", true));
        tracker.note_relogin();
        tracker.note_relogin();
        assert!(tracker.relogin_allowed("c2", "team_token_missing", true));
        tracker.note_relogin();
        assert!(!tracker.relogin_allowed("c2", "team_token_missing", true));
    }

    #[test]
    fn pending_token_loop_skips_child_after_owner_loop_login_attempt() {
        let mut tracker = TeamLoginTracker::default();
        tracker.note_team_login("c1");
        assert!(!tracker.pending_token_login_allowed("c1", true));
        assert!(tracker.pending_token_login_allowed("c2", true));
        assert!(tracker.pending_token_login_allowed("c1", false));
    }

    #[tokio::test]
    async fn maintenance_cycle_all_skipped_returns_management_unavailable() {
        let ctx = offline_ctx();
        let mother = json!({
            "id": "m1",
            "team": "team-a",
            "accountId": "ws-a",
            "status": "banned",
        });
        let mut st = State::for_test(json!({ "autoRefill": true }), vec![mother], vec![]);
        let job = Job {
            id: "test".to_owned(),
            table: Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new())),
        };
        let result = run_maintenance_cycle(&ctx, &mut st, &Value::Null, &job).await;
        assert_eq!(json::at(&result, "ok").as_bool(), Some(false));
        assert_eq!(json::at(&result, "status").as_i64(), Some(409));
        assert_eq!(json::s(&result, "code"), "management_unavailable");
        assert_eq!(json::s(&result, "message"), "1 个 Team 都需要转移");
        assert_eq!(json::arr(&result, "skipped").len(), 1);
    }
}
