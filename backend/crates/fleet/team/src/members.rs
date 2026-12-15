//! 成员移出、角色变更、所有者规范化与批量清退
//!
//! 对应原 `server/index.mjs`：
//! - 2445-2459 `removeWorkspaceMember` -> `remove_workspace_member`
//! - 2461-2484 `applyChildWorkspaceRemoval` -> `apply_child_workspace_removal`
//! - 2486-2498 `finalizeChildWorkspaceRemoval` -> `finalize_child_workspace_removal`
//! - 2500-2522 `kickChildFromWorkspace` -> `kick_child_from_workspace`
//! - 2524-2576 `removeWorkspaceMemberTarget` -> `remove_workspace_member_target`
//! - 2578-2598 `setWorkspaceMemberRole` -> `set_workspace_member_role`
//! - 2600-2637 `promoteJoinedMemberToOwner` -> `promote_joined_member_to_owner`
//! - 2639-2700 `normalizeTeamOwnerPolicy` -> `normalize_team_owner_policy`
//! - 2702-2727 `clearTeamMembers` -> `clear_team_members`
//! - 3365-3412 `promoteSelectedTeamMembers` -> `promote_selected_team_members`
//! - 2733-2797 的 `publicClearMemberJob`/`startClearMembersJob` 由 `api.rs` 任务机制取代，不搬

use serde_json::Value;

use crate::{
    Job,
    core::{Ctx, State},
    gateway, json, managers, model, policy, sync, upstream,
};

macro_rules! json {
    ($($tokens:tt)+) => {
        serde_json::json!($($tokens)+)
    };
}

fn encode_uri_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        let keep = byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            );
        if keep {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn nonempty_or(value: String, fallback: &str) -> String {
    if value.is_empty() {
        fallback.to_owned()
    } else {
        value
    }
}

fn status_or(value: u16, fallback: u16) -> u16 {
    if value == 0 { fallback } else { value }
}

fn public_state_without_history(st: &State) -> Value {
    let mut view = model::public_state(st);
    json::del(&mut view, "history");
    view
}

/// 成员移出后处理网关账号：封禁的删除，正常的刷新/停用/回到 Free 池。
/// 返回（结果, 失败说明）；失败不改变「已移出」的结论
async fn release_gateway_member(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    child_id: &str,
    banned: bool,
) -> (Value, String) {
    let released = gateway::release_member(ctx, st, mother_id, child_id, banned).await;
    if json::ok(&released) {
        return (released, String::new());
    }
    let message = {
        let message = json::text(&released, "message");
        if message.is_empty() {
            json::text(&released, "code")
        } else {
            message
        }
    };
    let message = if message.is_empty() {
        "gateway_release_failed".to_owned()
    } else {
        message
    };
    (released, message)
}

fn is_active_membership(entry: &Value, team_key: &str) -> bool {
    if json::s(entry, "status") != "active" {
        return false;
    }
    let team = json::at(entry, "team");
    let team = if json::truthy(team) {
        team
    } else {
        json::at(entry, "workspaceId")
    };
    model::workspace_id_key(&json::text_of(team)) == team_key
}

fn active_membership_indices(child: &Value, team_key: &str) -> Vec<usize> {
    json::arr(child, "workspaceHistory")
        .iter()
        .enumerate()
        .filter(|(_, entry)| is_active_membership(entry, team_key))
        .map(|(index, _)| index)
        .collect()
}

/// 原 `queryAllWorkspaceMembers` 里的 `withTeamManager` 轮换：按 `manager_retryable` 换下一个管理者
async fn query_members_with_managers(ctx: &Ctx, st: &State, mother_id: &str, query: &str) -> Value {
    let has_account = st
        .mother(mother_id)
        .is_some_and(|mother| !json::text(mother, "accountId").is_empty());
    if !has_account {
        let mut result = json::fail(400, "workspace_id_required", "workspace_id_required");
        json::set(&mut result, "items", json!([]));
        json::set(&mut result, "total", json!(0));
        return result;
    }
    let mut attempted: Option<Value> = None;
    for manager in managers::team_manager_contexts(st, mother_id, "") {
        let result = upstream::query_all_workspace_members(ctx, &manager, query).await;
        let retry = managers::manager_retryable(&result, true);
        attempted = Some(result);
        if !retry {
            break;
        }
    }
    attempted.unwrap_or_else(|| {
        let mut result = json::fail(
            401,
            "workspace_owner_token_required",
            "workspace_owner_token_required",
        );
        json::set(&mut result, "items", json!([]));
        json::set(&mut result, "total", json!(0));
        result
    })
}

/// 原 `removeWorkspaceMember`（2445-2459）：按 `manager_retryable` 轮换管理令牌调用 DELETE。
pub(crate) async fn remove_workspace_member(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    member: &Value,
    options: &Value,
) -> Value {
    let account_id = st
        .mother(mother_id)
        .map(|mother| json::text(mother, "accountId"))
        .unwrap_or_default();
    let member_id = json::text(member, "id");
    if account_id.is_empty() || member_id.is_empty() {
        return json::fail(
            400,
            "workspace_member_credentials_required",
            "workspace_member_credentials_required",
        );
    }
    let exclude_email = json::lower_at(options, "excludeManagerEmail");
    let path = format!(
        "/backend-api/accounts/{}/users/{}",
        encode_uri_component(&account_id),
        encode_uri_component(&member_id)
    );
    let target_path = format!("/backend-api/accounts/{account_id}/users/{member_id}");
    let target_route = "/backend-api/accounts/{account_id}/users/{user_id}";
    let mut last: Option<Value> = None;
    for manager in managers::team_manager_contexts(st, mother_id, &exclude_email) {
        let access_token = json::text(&manager, "accessToken");
        let mut headers = serde_json::Map::new();
        let device_id = json::text(&manager, "deviceId");
        if !device_id.is_empty() {
            headers.insert("oai-device-id".to_owned(), json!(device_id));
        }
        let cookie = json::text(&manager, "cookie");
        if !cookie.is_empty() {
            headers.insert("cookie".to_owned(), json!(cookie));
        }
        let request = json!({
            "accessToken": access_token,
            "method": "DELETE",
            "accountId": account_id,
            "targetPath": target_path,
            "targetRoute": target_route,
            "headers": Value::Object(headers),
        });
        let result = upstream::fetch_chatgpt_json(ctx, &path, &request).await;
        let retry = managers::manager_retryable(&result, false);
        last = Some(result);
        if !retry {
            break;
        }
    }
    let Some(result) = last else {
        return json::fail(
            401,
            "workspace_owner_token_required",
            "workspace_owner_token_required",
        );
    };
    let payload = json::at(&result, "payload").clone();
    let success = json::at(&payload, "success").as_bool() != Some(false);
    json!({
        "ok": json::ok(&result) && success,
        "status": json::at(&result, "status").clone(),
        "message": json::at(&result, "message").clone(),
        "payload": payload,
    })
}

/// 原 `applyChildWorkspaceRemoval`（2461-2484）：只改本地成员与所有者记录。
pub(crate) fn apply_child_workspace_removal(
    st: &mut State,
    child_id: &str,
    mother_id: &str,
    old_team: &str,
    banned: bool,
    body: &Value,
) {
    let (effective_banned, claim) = match st.child(child_id) {
        Some(child) => {
            let banned = banned || sync::child_is_banned(child);
            let claim = st
                .mother(mother_id)
                .and_then(|mother| model::seat_claim_for_child(st, mother, child));
            (banned, claim)
        }
        None => return,
    };
    if let Some(claim) = claim {
        model::release_seat_claim(st, &claim);
    }
    let reason = if json::truthy(json::at(body, "reason")) {
        json::at(body, "reason").clone()
    } else {
        json!("manual")
    };
    let retry_after = if json::truthy(json::at(body, "retryAfter")) {
        json::at(body, "retryAfter").clone()
    } else {
        Value::Null
    };
    let removed_at = json::now_iso();
    let old_key = model::workspace_id_key(old_team);
    st.update_child(child_id, |child| {
        json::set(
            child,
            "status",
            json!(if effective_banned { "banned" } else { "kicked" }),
        );
        json::set(child, "retryReason", reason.clone());
        let mut indices = active_membership_indices(child, &old_key);
        if indices.is_empty() {
            let _ = model::membership_for_mut(child, old_team, true);
            indices = active_membership_indices(child, &old_key);
        }
        let history = json::array_at(child, "workspaceHistory");
        for index in indices {
            if let Some(entry) = history.get_mut(index) {
                json::set(entry, "status", json!("kicked"));
                json::set(entry, "removedAt", json!(removed_at));
                json::set(entry, "reason", reason.clone());
                json::set(entry, "retryAfter", retry_after.clone());
                json::set(entry, "rejoinEligible", json!(!effective_banned));
            }
        }
        if model::workspace_id_key(&json::text(child, "team")) == old_key {
            json::set(child, "team", Value::Null);
        }
        if !json::truthy(json::at(child, "team")) {
            let replacement = json::arr(child, "workspaceHistory")
                .iter()
                .find(|entry| {
                    json::s(entry, "status") == "active" && json::truthy(json::at(entry, "team"))
                })
                .map(|entry| json::at(entry, "team").clone())
                .unwrap_or(Value::Null);
            json::set(child, "team", replacement);
        }
        if json::truthy(json::at(child, "team")) && !effective_banned {
            json::set(child, "status", json!("active"));
        }
    });
    let child_snapshot = st.child(child_id).cloned().unwrap_or(Value::Null);
    if let Some(mother) = st
        .mothers
        .iter_mut()
        .find(|mother| json::s(mother, "id") == mother_id)
    {
        managers::remove_team_owner_for_child(mother, &child_snapshot);
    }
}

/// 原 `finalizeChildWorkspaceRemoval`（2486-2498）：更新母号成员/席位快照并落盘。
#[expect(
    clippy::too_many_arguments,
    reason = "保留原函数的孩子、母号、旧 Team、成员、请求体与已移除标记参数"
)]
pub(crate) async fn finalize_child_workspace_removal(
    ctx: &Ctx,
    st: &mut State,
    child_id: &str,
    mother_id: &str,
    old_team: &str,
    member: &Value,
    body: &Value,
    already_removed: bool,
) -> Value {
    let _ = gateway::refresh_child_summary(ctx, st, mother_id, child_id).await;
    let banned = st
        .child(child_id)
        .is_some_and(|child| gateway::ban_verdict(child) == "banned");
    apply_child_workspace_removal(st, child_id, mother_id, old_team, banned, body);
    let member_id_value = json::at(member, "id").clone();
    if json::truthy(&member_id_value) {
        st.update_mother(mother_id, |mother| {
            let remaining = json::arr(mother, "members")
                .iter()
                .filter(|item| json::at(item, "id") != &member_id_value)
                .cloned()
                .collect::<Vec<_>>();
            json::set(mother, "members", json!(remaining));
        });
    }
    let now = json::now_iso();
    let (active_count, claim_count) = match st.mother(mother_id) {
        Some(mother) => {
            let active = json::arr(mother, "members")
                .iter()
                .filter(|item| upstream::member_is_active(item))
                .count();
            let claims = model::seat_claim_entries_for_workspace(st, mother).len();
            (active, claims)
        }
        None => (0, 0),
    };
    st.update_mother(mother_id, |mother| {
        let members = json::arr(mother, "members").to_vec();
        let snapshot = if json::truthy(json::at(mother, "seatSnapshot")) {
            json::at(mother, "seatSnapshot").clone()
        } else {
            json::at(mother, "subscription").clone()
        };
        let reconciled = policy::reconcile_member_seat_usage(&snapshot, &members, &now);
        json::set(mother, "used", json!(active_count + claim_count));
        json::set(mother, "lastSuccessfulMembersSyncAt", json!(now));
        json::set(mother, "seatSnapshot", reconciled);
        json::set(
            mother,
            "lastMembersProbe",
            json!({
                "ok": true,
                "status": 200,
                "message": "ok",
                "total": members.len(),
            }),
        );
    });
    let email = st
        .child(child_id)
        .map(|child| json::text(child, "email"))
        .unwrap_or_default();
    let suffix = if already_removed {
        "（远端已移除，本地状态已同步）"
    } else {
        ""
    };
    let detail = format!("{email} 已从 {old_team} 移除{suffix}");
    st.add_history("移出 Team", &detail, "success", &json!({}));
    ctx.checkpoint(st).await;
    let (released, gateway_error) =
        release_gateway_member(ctx, st, mother_id, child_id, banned).await;
    ctx.checkpoint(st).await;
    let mut payload = st
        .child(child_id)
        .map(|child| model::public_child(child, None))
        .unwrap_or_else(|| json!({}));
    json::set(&mut payload, "alreadyRemoved", json!(already_removed));
    json::set(&mut payload, "gateway", released);
    if gateway_error.is_empty() {
        json::set(&mut payload, "gatewayError", Value::Null);
    } else {
        json::set(
            &mut payload,
            "message",
            json!(format!("已移出 Team，但网关账号未处理：{gateway_error}")),
        );
        json::set(&mut payload, "gatewayError", json!(gateway_error));
    }
    json!({ "status": 200, "payload": payload })
}

/// 原 `kickChildFromWorkspace`（2500-2522）：按子号当前 Team 移出成员。
pub(crate) async fn kick_child_from_workspace(
    ctx: &Ctx,
    st: &mut State,
    child_id: &str,
    body: &Value,
) -> Value {
    let Some(child) = st.child(child_id) else {
        return json!({
            "status": 404,
            "payload": { "message": "child_not_found" },
        });
    };
    let old_team = json::text(child, "team");
    let child_email = json::s(child, "email").to_owned();
    let child_member_id = json::s(child, "memberId").to_owned();
    let old_key = model::workspace_id_key(&old_team);
    let mother_id = if old_team.is_empty() {
        String::new()
    } else {
        st.mothers
            .iter()
            .find(|mother| model::configured_team_key(mother) == old_key)
            .map(|mother| json::text(mother, "id"))
            .unwrap_or_default()
    };
    if old_team.is_empty() || mother_id.is_empty() {
        return json!({
            "status": 409,
            "payload": { "message": "child_workspace_not_configured" },
        });
    }
    if managers::team_manager_context(st, &mother_id).is_none() {
        let _ = managers::recover_team_manager_token(ctx, st, &mother_id, &Value::Null).await;
    }
    let has_manager = managers::team_manager_context(st, &mother_id).is_some();
    let account_id = st
        .mother(&mother_id)
        .map(|mother| json::text(mother, "accountId"))
        .unwrap_or_default();
    if !has_manager || account_id.is_empty() {
        return json!({
            "status": 400,
            "payload": { "message": "workspace_credentials_required" },
        });
    }
    let listed = query_members_with_managers(ctx, st, &mother_id, "").await;
    if !json::ok(&listed) {
        let status = status_or(json::status(&listed), 502);
        let message = nonempty_or(
            json::text(&listed, "message"),
            "workspace_members_refresh_failed",
        );
        return json!({
            "status": status,
            "payload": { "message": message },
        });
    }
    let members = json::arr(&listed, "items").to_vec();
    let members_value = Value::Array(members.clone());
    st.update_mother(&mother_id, |mother| {
        json::set(mother, "members", json!(members));
    });
    model::reconcile_seat_claims_with_members(st, &mother_id, &members_value);
    let member = st.mother(&mother_id).and_then(|mother| {
        json::arr(mother, "members")
            .iter()
            .find(|item| {
                let item_id = json::s(item, "id");
                let item_email = json::s(item, "email");
                (!child_member_id.is_empty() && item_id == child_member_id)
                    || (!item_email.is_empty()
                        && !child_email.is_empty()
                        && item_email.to_lowercase() == child_email.to_lowercase())
            })
            .cloned()
    });
    let member = match member {
        Some(member) if json::truthy(json::at(&member, "id")) => member,
        _ => {
            return finalize_child_workspace_removal(
                ctx,
                st,
                child_id,
                &mother_id,
                &old_team,
                &Value::Null,
                body,
                true,
            )
            .await;
        }
    };
    let mother_snapshot = st.mother(&mother_id).cloned().unwrap_or(Value::Null);
    if sync::member_is_protected(&member, &mother_snapshot) {
        return json!({
            "status": 403,
            "payload": { "message": "protected_workspace_member" },
        });
    }
    if sync::workspace_member_count(&mother_snapshot, 2) <= 1 {
        return json!({
            "status": 409,
            "payload": { "message": "minimum_workspace_member_required" },
        });
    }
    let member_email = json::s(&member, "email");
    let exclude_email = if member_email.is_empty() {
        child_email
    } else {
        member_email.to_owned()
    };
    let remote = remove_workspace_member(
        ctx,
        st,
        &mother_id,
        &member,
        &json!({ "excludeManagerEmail": exclude_email }),
    )
    .await;
    if !json::ok(&remote) {
        let raw_status = status_or(json::status(&remote), 502);
        let status = if (200..300).contains(&raw_status) {
            502
        } else {
            raw_status
        };
        let remote_message = json::text(&remote, "message");
        let message = if remote_message.is_empty() || remote_message == "ok" {
            "workspace_member_remove_failed".to_owned()
        } else {
            remote_message
        };
        return json!({
            "status": status,
            "payload": { "message": message, "remote": remote },
        });
    }
    finalize_child_workspace_removal(
        ctx, st, child_id, &mother_id, &old_team, &member, body, false,
    )
    .await
}

/// 原 `removeWorkspaceMemberTarget`（2524-2576）：按成员目标移出，支持未关联子号。
pub(crate) async fn remove_workspace_member_target(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    target: &Value,
    body: &Value,
) -> Value {
    let reason = if json::truthy(json::at(body, "reason")) {
        json::at(body, "reason").clone()
    } else {
        json!("manual")
    };
    let account_id = st
        .mother(mother_id)
        .map(|mother| json::text(mother, "accountId"))
        .unwrap_or_default();
    if account_id.is_empty() {
        return json::fail(
            400,
            "workspace_credentials_required",
            "workspace_credentials_required",
        );
    }
    if managers::team_manager_context(st, mother_id).is_none() {
        let _ = managers::recover_team_manager_token(ctx, st, mother_id, &Value::Null).await;
    }
    if managers::team_manager_context(st, mother_id).is_none() {
        return json::fail(
            400,
            "workspace_credentials_required",
            "workspace_credentials_required",
        );
    }
    let target_child_value = json::at(target, "childId").clone();
    let has_target_child = json::truthy(&target_child_value);
    let target_child_id = if has_target_child {
        json::text_of(&target_child_value)
    } else {
        String::new()
    };
    let child = if has_target_child {
        st.child(&target_child_id).cloned()
    } else {
        None
    };
    let mother_team = st
        .mother(mother_id)
        .map(|mother| json::text(mother, "team"))
        .unwrap_or_default();
    if has_target_child {
        let valid = child
            .as_ref()
            .is_some_and(|child| model::is_child_member_of_team(child, &mother_team));
        if !valid {
            return json!({
                "ok": false,
                "status": 409,
                "message": "child_not_in_team",
                "childId": target_child_value,
            });
        }
    }
    let listed = query_members_with_managers(ctx, st, mother_id, "").await;
    if !json::ok(&listed) {
        let status = status_or(json::status(&listed), 502);
        let message = nonempty_or(
            json::text(&listed, "message"),
            "workspace_members_refresh_failed",
        );
        return json::fail(status, &message, &message);
    }
    let members = json::arr(&listed, "items").to_vec();
    let members_value = Value::Array(members.clone());
    st.update_mother(mother_id, |mother| {
        json::set(mother, "members", json!(members));
    });
    model::reconcile_seat_claims_with_members(st, mother_id, &members_value);
    let wanted_email = {
        let raw = {
            let target_email = json::at(target, "email");
            if json::truthy(target_email) {
                target_email.clone()
            } else {
                child
                    .as_ref()
                    .map(|child| json::at(child, "email").clone())
                    .unwrap_or(Value::Null)
            }
        };
        json::text_of(&raw).to_lowercase()
    };
    let wanted_id = {
        let raw = {
            let target_member = json::at(target, "memberId");
            if json::truthy(target_member) {
                target_member.clone()
            } else {
                child
                    .as_ref()
                    .map(|child| json::at(child, "memberId").clone())
                    .unwrap_or(Value::Null)
            }
        };
        json::text_of(&raw)
    };
    let found = st.mother(mother_id).and_then(|mother| {
        json::arr(mother, "members")
            .iter()
            .find(|item| {
                let item_id = json::s(item, "id");
                let item_email = json::text(item, "email").to_lowercase();
                (!wanted_id.is_empty() && item_id == wanted_id)
                    || (!wanted_email.is_empty() && item_email == wanted_email)
            })
            .cloned()
    });
    let member = match found {
        Some(member) if json::truthy(json::at(&member, "id")) => member,
        _ => {
            if let Some(child_value) = child.as_ref() {
                let reason_body = json!({ "reason": reason });
                let result = finalize_child_workspace_removal(
                    ctx,
                    st,
                    &target_child_id,
                    mother_id,
                    &mother_team,
                    &Value::Null,
                    &reason_body,
                    true,
                )
                .await;
                let child_now = st
                    .child(&target_child_id)
                    .cloned()
                    .unwrap_or_else(|| child_value.clone());
                let email = {
                    let child_email = json::at(&child_now, "email");
                    if json::truthy(child_email) {
                        child_email.clone()
                    } else {
                        json!(wanted_email)
                    }
                };
                let member_id = if wanted_id.is_empty() {
                    Value::Null
                } else {
                    json!(wanted_id)
                };
                let payload = json::at(&result, "payload");
                let gateway_error = json::text(payload, "gatewayError");
                let mut response = json!({
                    "ok": true,
                    "status": json::at(&result, "status").clone(),
                    "childId": json::at(&child_now, "id").clone(),
                    "email": email,
                    "memberId": member_id,
                    "alreadyRemoved": true,
                    "gateway": json::at(payload, "gateway").clone(),
                    "gatewayError": if gateway_error.is_empty() {
                        Value::Null
                    } else {
                        json!(gateway_error)
                    },
                });
                if !gateway_error.is_empty() {
                    json::set(
                        &mut response,
                        "message",
                        json!(format!("已移出 Team，但网关账号未处理：{gateway_error}")),
                    );
                }
                return response;
            }
            let member_id = if wanted_id.is_empty() {
                Value::Null
            } else {
                json!(wanted_id)
            };
            return json!({
                "ok": false,
                "status": 404,
                "message": "member_not_found",
                "email": wanted_email,
                "memberId": member_id,
            });
        }
    };
    let mother_snapshot = st.mother(mother_id).cloned().unwrap_or(Value::Null);
    let member_email_raw = json::at(&member, "email").clone();
    let fallback_email = if json::truthy(&member_email_raw) {
        json::text_of(&member_email_raw)
    } else {
        wanted_email.clone()
    };
    let member_id_value = json::at(&member, "id").clone();
    if sync::member_is_protected(&member, &mother_snapshot) {
        return json!({
            "ok": false,
            "status": 403,
            "message": "protected_workspace_member",
            "email": fallback_email,
            "memberId": member_id_value,
        });
    }
    if sync::workspace_member_count(&mother_snapshot, 2) <= 1 {
        return json!({
            "ok": false,
            "status": 409,
            "message": "minimum_workspace_member_required",
            "email": fallback_email,
            "memberId": member_id_value,
        });
    }
    let exclude_email = if json::truthy(&member_email_raw) {
        json::text_of(&member_email_raw)
    } else {
        wanted_email.clone()
    };
    let remote = remove_workspace_member(
        ctx,
        st,
        mother_id,
        &member,
        &json!({ "excludeManagerEmail": exclude_email }),
    )
    .await;
    if !json::ok(&remote) {
        let status = status_or(json::status(&remote), 502);
        let message = nonempty_or(
            json::text(&remote, "message"),
            "workspace_member_remove_failed",
        );
        return json!({
            "ok": false,
            "status": status,
            "message": message,
            "remote": remote,
            "email": fallback_email,
            "memberId": member_id_value,
        });
    }
    if let Some(child_value) = child.as_ref() {
        let reason_body = json!({ "reason": reason });
        let result = finalize_child_workspace_removal(
            ctx,
            st,
            &target_child_id,
            mother_id,
            &mother_team,
            &member,
            &reason_body,
            false,
        )
        .await;
        let remaining = st
            .mother(mother_id)
            .map(|mother| json::arr(mother, "members").to_vec())
            .unwrap_or_default();
        sync::reconcile_missing_workspace_members(st, mother_id, &remaining);
        ctx.checkpoint(st).await;
        let child_now = st
            .child(&target_child_id)
            .cloned()
            .unwrap_or_else(|| child_value.clone());
        let email = {
            let child_email = json::at(&child_now, "email");
            if json::truthy(child_email) {
                child_email.clone()
            } else {
                member_email_raw.clone()
            }
        };
        let payload = json::at(&result, "payload");
        let gateway_error = json::text(payload, "gatewayError");
        let mut response = json!({
            "ok": true,
            "status": json::at(&result, "status").clone(),
            "childId": json::at(&child_now, "id").clone(),
            "email": email,
            "memberId": member_id_value,
            "alreadyRemoved": false,
            "gateway": json::at(payload, "gateway").clone(),
            "gatewayError": if gateway_error.is_empty() {
                Value::Null
            } else {
                json!(gateway_error)
            },
        });
        if !gateway_error.is_empty() {
            json::set(
                &mut response,
                "message",
                json!(format!("已移出 Team，但网关账号未处理：{gateway_error}")),
            );
        }
        return response;
    }
    let removed_id = json::s(&member, "id").to_owned();
    st.update_mother(mother_id, |mother| {
        let remaining = json::arr(mother, "members")
            .iter()
            .filter(|item| json::at(item, "id") != &member_id_value)
            .cloned()
            .collect::<Vec<_>>();
        json::set(mother, "members", json!(remaining));
    });
    let now = json::now_iso();
    let claim_count = st
        .mother(mother_id)
        .map(|mother| model::seat_claim_entries_for_workspace(st, mother).len())
        .unwrap_or(0);
    st.update_mother(mother_id, |mother| {
        let remaining = json::arr(mother, "members").to_vec();
        let active = remaining
            .iter()
            .filter(|item| upstream::member_is_active(item))
            .count();
        let snapshot = if json::truthy(json::at(mother, "seatSnapshot")) {
            json::at(mother, "seatSnapshot").clone()
        } else {
            json::at(mother, "subscription").clone()
        };
        let reconciled = policy::reconcile_member_seat_usage(&snapshot, &remaining, &now);
        json::set(mother, "used", json!(active + claim_count));
        json::set(mother, "lastSuccessfulMembersSyncAt", json!(now));
        json::set(mother, "seatSnapshot", reconciled);
        json::set(
            mother,
            "lastMembersProbe",
            json!({
                "ok": true,
                "status": 200,
                "message": "ok",
                "total": remaining.len(),
            }),
        );
    });
    let remaining = st
        .mother(mother_id)
        .map(|mother| json::arr(mother, "members").to_vec())
        .unwrap_or_default();
    sync::reconcile_missing_workspace_members(st, mother_id, &remaining);
    let team_now = st
        .mother(mother_id)
        .map(|mother| json::text(mother, "team"))
        .unwrap_or_default();
    let history_email = if json::truthy(&member_email_raw) {
        json::text_of(&member_email_raw)
    } else {
        removed_id
    };
    let detail = format!("{history_email} 已从 {team_now} 移除（未关联本地账号）");
    st.add_history("移出 Team", &detail, "success", &json!({}));
    ctx.checkpoint(st).await;
    let email = if json::truthy(&member_email_raw) {
        member_email_raw
    } else {
        json!(wanted_email)
    };
    json!({
        "ok": true,
        "status": 200,
        "email": email,
        "memberId": member_id_value,
        "alreadyRemoved": false,
    })
}

/// 原 `setWorkspaceMemberRole`（2578-2598）：按 `manager_retryable` 轮换管理令牌调用 PATCH。
pub(crate) async fn set_workspace_member_role(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    workspace_id: &str,
    member_id: &str,
    role: &str,
    options: &Value,
) -> Value {
    if workspace_id.is_empty() || member_id.is_empty() {
        return json::fail(
            400,
            "workspace_member_credentials_required",
            "workspace_member_credentials_required",
        );
    }
    let exclude_email = json::lower_at(options, "excludeManagerEmail");
    let path = format!(
        "/backend-api/accounts/{}/users/{}",
        encode_uri_component(workspace_id),
        encode_uri_component(member_id)
    );
    let target_path = format!("/backend-api/accounts/{workspace_id}/users/{member_id}");
    let target_route = "/backend-api/accounts/{account_id}/users/{user_id}";
    let mut last: Option<Value> = None;
    for manager in managers::team_manager_contexts(st, mother_id, &exclude_email) {
        let access_token = json::text(&manager, "accessToken");
        let mut headers = serde_json::Map::new();
        headers.insert("content-type".to_owned(), json!("application/json"));
        headers.insert(
            "x-openai-account-user-update-source".to_owned(),
            json!("web_members_table"),
        );
        let device_id = json::text(&manager, "deviceId");
        if !device_id.is_empty() {
            headers.insert("oai-device-id".to_owned(), json!(device_id));
        }
        let cookie = json::text(&manager, "cookie");
        if !cookie.is_empty() {
            headers.insert("cookie".to_owned(), json!(cookie));
        }
        let request = json!({
            "accessToken": access_token,
            "method": "PATCH",
            "accountId": workspace_id,
            "targetPath": target_path,
            "targetRoute": target_route,
            "body": { "role": role },
            "headers": Value::Object(headers),
        });
        let result = upstream::fetch_chatgpt_json(ctx, &path, &request).await;
        let retry = managers::manager_retryable(&result, false);
        last = Some(result);
        if !retry {
            break;
        }
    }
    let Some(result) = last else {
        return json::fail(
            401,
            "workspace_owner_token_required",
            "workspace_owner_token_required",
        );
    };
    let payload = json::at(&result, "payload").clone();
    let success = json::at(&payload, "success").as_bool() != Some(false);
    json!({
        "ok": json::ok(&result) && success,
        "status": json::at(&result, "status").clone(),
        "message": json::at(&result, "message").clone(),
        "payload": payload,
    })
}

/// 原 `promoteJoinedMemberToOwner`（2600-2637）：查成员、提升并更新本地状态。
pub(crate) async fn promote_joined_member_to_owner(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    child_id: &str,
    workspace_id: &str,
) -> Value {
    let Some(child) = st.child(child_id) else {
        return json::fail(400, "member_email_required", "member_email_required");
    };
    let raw_email = json::text(child, "email");
    let email = raw_email.to_lowercase();
    if email.is_empty() {
        return json::fail(400, "member_email_required", "member_email_required");
    }
    let mut member: Option<Value> = None;
    let mut members_result: Option<Value> = None;
    for attempt in 0..3 {
        let current = query_members_with_managers(ctx, st, mother_id, &raw_email).await;
        let active_member = json::arr(&current, "items")
            .iter()
            .filter(|item| upstream::member_is_active(item))
            .find(|item| json::text(item, "email").to_lowercase() == email)
            .cloned();
        let ok = json::ok(&current);
        let has_member = active_member
            .as_ref()
            .is_some_and(|item| json::truthy(json::at(item, "id")));
        member = active_member;
        members_result = Some(current);
        if has_member || !ok {
            break;
        }
        if attempt < 2 {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    }
    let members_result = members_result.unwrap_or_else(|| json!({}));
    if !json::ok(&members_result) {
        let status = status_or(json::status(&members_result), 502);
        let message = nonempty_or(
            json::text(&members_result, "message"),
            "member_lookup_failed",
        );
        return json::fail(status, &message, &message);
    }
    let Some(member) = member.filter(|item| json::truthy(json::at(item, "id"))) else {
        return json::fail(
            202,
            "membership_not_visible_after_approval",
            "membership_not_visible_after_approval",
        );
    };
    let mother_team = st
        .mother(mother_id)
        .map(|mother| json::text(mother, "team"))
        .unwrap_or_default();
    let member_id = json::text(&member, "id");
    let member_role = json::at(&member, "role").clone();
    let child_banned = st.child(child_id).is_some_and(sync::child_is_banned);
    let now = json::now_iso();
    st.update_child(child_id, |child| {
        let incoming_account_user = json::at(&member, "accountUserId").clone();
        if json::truthy(&incoming_account_user) {
            json::set(child, "accountUserId", incoming_account_user);
        }
        json::set(child, "memberId", json!(member_id));
        json::set(child, "memberSnapshot", member.clone());
        if !child_banned {
            json::set(child, "status", json!("active"));
        }
        json::set(child, "team", json!(mother_team));
        if !json::truthy(json::at(child, "joinedAt")) {
            json::set(child, "joinedAt", json!(now));
        }
        if let Some(membership) = model::membership_for_mut(child, &mother_team, true) {
            let existing_role = json::at(membership, "role").clone();
            let role = if json::truthy(&member_role) {
                member_role.clone()
            } else if json::truthy(&existing_role) {
                existing_role
            } else {
                Value::Null
            };
            json::set(membership, "role", role);
            json::set(membership, "memberId", json!(member_id));
        }
    });
    let updated = set_workspace_member_role(
        ctx,
        st,
        mother_id,
        workspace_id,
        &member_id,
        "account-owner",
        &Value::Null,
    )
    .await;
    if !json::ok(&updated) {
        let mut result = updated;
        json::set(&mut result, "memberId", json!(member_id));
        return result;
    }
    let mut owner_member = member.clone();
    json::set(&mut owner_member, "role", json!("account-owner"));
    let owner_member_for_state = owner_member.clone();
    st.update_mother(mother_id, |mother| {
        let mut members = json::arr(mother, "members").to_vec();
        let index = members.iter().position(|item| {
            json::s(item, "id") == member_id
                || (!json::s(item, "email").is_empty()
                    && json::s(item, "email").to_lowercase() == email)
        });
        if let Some(index) = index
            && let Some(slot) = members.get_mut(index)
        {
            *slot = owner_member_for_state;
        } else {
            members.push(owner_member_for_state);
        }
        json::set(mother, "members", json!(members));
    });
    let owner_account_user = json::at(&owner_member, "accountUserId").clone();
    let owner_member_id = json::at(&owner_member, "id").clone();
    st.update_child(child_id, |child| {
        if json::truthy(&owner_account_user) {
            json::set(child, "accountUserId", owner_account_user);
        }
        json::set(child, "memberId", owner_member_id);
        json::set(child, "memberSnapshot", owner_member.clone());
        if let Some(membership) = model::membership_for_mut(child, &mother_team, true) {
            json::set(membership, "role", json!("account-owner"));
            json::set(
                membership,
                "memberId",
                json::at(&owner_member, "id").clone(),
            );
        }
    });
    json!({
        "ok": true,
        "status": json::at(&updated, "status").clone(),
        "message": "owner_role_confirmed",
        "member": owner_member,
        "payload": json::at(&updated, "payload").clone(),
    })
}

/// 原 `normalizeTeamOwnerPolicy`（2639-2700）：保留最早子号所有者，降级其余。
pub(crate) async fn normalize_team_owner_policy(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
) -> Value {
    let mother = match st.mother(mother_id) {
        Some(mother) if !json::text(mother, "accountId").is_empty() => mother.clone(),
        _ => {
            return json::fail(400, "workspace_id_required", "workspace_id_required");
        }
    };
    let account_id = json::text(&mother, "accountId");
    let members_result = query_members_with_managers(ctx, st, mother_id, "").await;
    if !json::ok(&members_result) {
        let status = status_or(json::status(&members_result), 502);
        let message = nonempty_or(
            json::text(&members_result, "message"),
            "workspace_members_refresh_failed",
        );
        return json::fail(status, &message, &message);
    }
    let items = json::arr(&members_result, "items").to_vec();
    let mother_emails = sync::mother_owner_email_set(&mother);
    let owners = policy::child_owner_members(&items, &mother_emails, "");
    let Some(keep) = policy::select_first_child_owner(&items, &mother_emails) else {
        return json!({
            "ok": true,
            "status": 200,
            "message": "no_child_owner",
            "kept": Value::Null,
            "demoted": [],
            "failed": [],
            "state": public_state_without_history(st),
        });
    };
    let keep_email = json::text(&keep, "email").to_lowercase();
    let mut demoted: Vec<Value> = Vec::new();
    let mut failed: Vec<Value> = Vec::new();
    for owner in &owners {
        let email = json::text(owner, "email").to_lowercase();
        if email == keep_email {
            continue;
        }
        let owner_id_value = json::at(owner, "id").clone();
        if !json::truthy(&owner_id_value) {
            failed.push(json!({
                "email": email,
                "reason": "member_id_missing",
            }));
            continue;
        }
        let owner_id = json::text_of(&owner_id_value);
        let updated = set_workspace_member_role(
            ctx,
            st,
            mother_id,
            &account_id,
            &owner_id,
            "standard-user",
            &json!({ "excludeManagerEmail": email }),
        )
        .await;
        if !json::ok(&updated) {
            let message = json::text(&updated, "message");
            let reason = if message.is_empty() {
                "role_update_failed".to_owned()
            } else {
                message
            };
            failed.push(json!({
                "email": email,
                "status": json::at(&updated, "status").clone(),
                "reason": reason,
            }));
            continue;
        }
        demoted.push(json!({
            "email": email,
            "memberId": owner_id_value,
        }));
        let owner_id_for_match = owner_id_value.clone();
        st.update_mother(mother_id, |mother| {
            if json::at(mother, "members").is_array() {
                let mut members = json::arr(mother, "members").to_vec();
                let index = members.iter().position(|item| {
                    json::at(item, "id") == &owner_id_for_match
                        || json::text(item, "email").to_lowercase() == email
                });
                if let Some(index) = index
                    && let Some(slot) = members.get_mut(index)
                {
                    let mut next = slot.clone();
                    json::set(&mut next, "role", json!("standard-user"));
                    *slot = next;
                }
                json::set(mother, "members", json!(members));
            }
            let accounts = json::arr(mother, "ownerAccounts")
                .iter()
                .filter(|item| json::text(item, "email").to_lowercase() != email)
                .cloned()
                .collect::<Vec<_>>();
            json::set(mother, "ownerAccounts", json!(accounts));
        });
        let team_now = st
            .mother(mother_id)
            .map(|mother| json::text(mother, "team"))
            .unwrap_or_default();
        for child in &mut st.children {
            if json::text(child, "email").to_lowercase() != email
                || !model::is_child_member_of_team(child, &team_now)
            {
                continue;
            }
            json::set(child, "joinStatus", json!("member_confirmed"));
            json::set(child, "ownerRoleStatus", json!("skipped"));
            json::set(child, "ownerRoleError", Value::Null);
            if let Some(membership) = model::membership_for_mut(child, &team_now, false) {
                json::set(membership, "role", json!("standard-user"));
                json::set(membership, "joinStatus", json!("member_confirmed"));
                json::set(membership, "ownerRoleStatus", json!("skipped"));
            }
        }
    }
    let team_now = st
        .mother(mother_id)
        .map(|mother| json::text(mother, "team"))
        .unwrap_or_default();
    let keep_child_id = st
        .children
        .iter()
        .find(|child| {
            json::text(child, "email").to_lowercase() == keep_email
                && model::is_child_member_of_team(child, &team_now)
        })
        .map(|child| json::at(child, "id").clone());
    let keep_email_value = json::at(&keep, "email").clone();
    st.update_mother(mother_id, |mother| {
        let mut accounts = json::arr(mother, "ownerAccounts").to_vec();
        let index = accounts
            .iter()
            .position(|owner| json::text(owner, "email").to_lowercase() == keep_email);
        let linked = keep_child_id.clone().filter(json::truthy);
        match index {
            Some(index) => {
                if let Some(slot) = accounts.get_mut(index) {
                    let mut next = slot.clone();
                    let existing = json::at(slot, "linkedFreeAccountId").clone();
                    let chosen = linked
                        .or_else(|| json::truthy(&existing).then_some(existing))
                        .unwrap_or(Value::Null);
                    json::set(&mut next, "linkedFreeAccountId", chosen);
                    *slot = next;
                }
            }
            None => {
                accounts.push(json!({
                    "email": keep_email_value,
                    "linkedFreeAccountId": linked.unwrap_or(Value::Null),
                }));
            }
        }
        json::set(mother, "ownerAccounts", json!(accounts));
    });
    if let Some(keep_child) = st.children.iter_mut().find(|child| {
        json::text(child, "email").to_lowercase() == keep_email
            && model::is_child_member_of_team(child, &team_now)
    }) {
        json::set(keep_child, "joinStatus", json!("owner_confirmed"));
        json::set(keep_child, "ownerRoleStatus", json!("applied"));
        json::set(keep_child, "ownerRoleError", Value::Null);
        if let Some(membership) = model::membership_for_mut(keep_child, &team_now, false) {
            json::set(membership, "role", json!("account-owner"));
            json::set(membership, "joinStatus", json!("owner_confirmed"));
            json::set(membership, "ownerRoleStatus", json!("applied"));
        }
    }
    let failed_empty = failed.is_empty();
    let detail = format!(
        "{team_now} 保留 {}，降级 {} 个额外所有者{}",
        json::text(&keep, "email"),
        demoted.len(),
        if failed_empty {
            String::new()
        } else {
            format!("，失败 {} 个", failed.len())
        }
    );
    st.add_history(
        "整理 Team 所有者",
        &detail,
        if failed_empty { "success" } else { "partial" },
        &json!({}),
    );
    ctx.checkpoint(st).await;
    json!({
        "ok": failed_empty,
        "status": if failed_empty { 200 } else { 207 },
        "message": if failed_empty { "owner_policy_applied" } else { "owner_policy_partial" },
        "kept": {
            "email": json::at(&keep, "email").clone(),
            "memberId": json::at(&keep, "id").clone(),
        },
        "demoted": demoted,
        "failed": failed,
        "state": public_state_without_history(st),
    })
}

/// 原 `clearTeamMembers`（2702-2727）：逐个移出非受保护成员并向任务汇报进度。
pub(crate) async fn clear_team_members(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    options: &Value,
    job: &Job,
) -> Value {
    let mother = match st.mother(mother_id) {
        Some(mother) => mother.clone(),
        None => {
            return json!({
                "ok": false,
                "status": 400,
                "message": "workspace_id_required",
                "motherId": Value::Null,
                "removed": [],
                "failed": [],
            });
        }
    };
    let mother_id_value = if json::truthy(json::at(&mother, "id")) {
        json::at(&mother, "id").clone()
    } else {
        Value::Null
    };
    if json::text(&mother, "accountId").is_empty() {
        return json!({
            "ok": false,
            "status": 400,
            "message": "workspace_id_required",
            "motherId": mother_id_value,
            "removed": [],
            "failed": [],
        });
    }
    let reason = options
        .as_object()
        .and_then(|object| object.get("reason"))
        .cloned()
        .unwrap_or_else(|| json!("bulk_clear_all_members"));
    let listed = query_members_with_managers(ctx, st, mother_id, "").await;
    if !json::ok(&listed) {
        let status = status_or(json::status(&listed), 502);
        let message = nonempty_or(
            json::text(&listed, "message"),
            "workspace_members_refresh_failed",
        );
        return json!({
            "ok": false,
            "status": status,
            "message": message,
            "motherId": mother_id_value,
            "removed": [],
            "failed": [],
        });
    }
    let members = json::arr(&listed, "items").to_vec();
    st.update_mother(mother_id, |mother| {
        json::set(mother, "members", json!(members));
    });
    let protected_emails = sync::mother_owner_email_set(&mother);
    let protected_emails_for_closure = protected_emails.clone();
    let targets = members
        .iter()
        .filter(|member| {
            if !upstream::member_is_active(member) {
                return false;
            }
            let email = json::text(member, "email").to_lowercase();
            !email.is_empty()
                && !protected_emails_for_closure
                    .iter()
                    .any(|protected| protected == &email)
                && !sync::member_is_protected(member, &mother)
        })
        .cloned()
        .collect::<Vec<_>>();
    let total = targets.len() as u64;
    let mut removed: Vec<Value> = Vec::new();
    let mut failed: Vec<Value> = Vec::new();
    let mut gateway_failures = 0_usize;
    for (index, member) in targets.iter().enumerate() {
        let email = json::text(member, "email").to_lowercase();
        if job.cancelled() {
            let member_id_value = json::at(member, "id").clone();
            failed.push(json!({
                "childId": Value::Null,
                "memberId": if json::truthy(&member_id_value) { member_id_value } else { Value::Null },
                "email": email,
                "reason": "cancelled",
                "status": 409,
            }));
            continue;
        }
        let team_now = st
            .mother(mother_id)
            .map(|mother| json::text(mother, "team"))
            .unwrap_or_default();
        let child_id = st
            .children
            .iter()
            .find(|item| {
                json::text(item, "email").to_lowercase() == email
                    && model::is_child_member_of_team(item, &team_now)
            })
            .map(|item| json::text(item, "id"))
            .unwrap_or_default();
        let member_id_text = json::text(member, "id");
        let target = json!({
            "childId": child_id,
            "memberId": member_id_text,
            "email": email,
        });
        let result = remove_workspace_member_target(
            ctx,
            st,
            mother_id,
            &target,
            &json!({ "reason": reason }),
        )
        .await;
        if json::ok(&result) {
            let result_child = json::at(&result, "childId");
            let result_member = json::at(&result, "memberId");
            let result_email = json::at(&result, "email");
            let gateway_error = json::text(&result, "gatewayError");
            if !gateway_error.is_empty() {
                gateway_failures = gateway_failures.saturating_add(1);
            }
            removed.push(json!({
                "childId": if json::truthy(result_child) { result_child.clone() } else { Value::Null },
                "memberId": if json::truthy(result_member) { result_member.clone() } else { Value::Null },
                "email": if json::truthy(result_email) { result_email.clone() } else { json!(email) },
                "alreadyRemoved": json::at(&result, "alreadyRemoved").as_bool() == Some(true),
                "gateway": json::at(&result, "gateway").clone(),
                "gatewayError": if gateway_error.is_empty() {
                    Value::Null
                } else {
                    json!(gateway_error)
                },
            }));
        } else {
            let message = json::text(&result, "message");
            let reason_text = if message.is_empty() {
                "workspace_member_remove_failed".to_owned()
            } else {
                message
            };
            let status = status_or(json::status(&result), 500);
            let member_id_value = json::at(member, "id").clone();
            failed.push(json!({
                "childId": if child_id.is_empty() { Value::Null } else { json!(child_id) },
                "memberId": if json::truthy(&member_id_value) { member_id_value } else { Value::Null },
                "email": email,
                "reason": reason_text,
                "status": status,
            }));
        }
        let done = (index + 1) as u64;
        job.note(&format!("当前 Team 已处理 {done}/{total} 个成员"));
    }
    if !targets.is_empty() {
        let team_now = st
            .mother(mother_id)
            .map(|mother| json::text(mother, "team"))
            .unwrap_or_default();
        let suffix = if failed.is_empty() {
            String::new()
        } else {
            format!("，失败 {} 个", failed.len())
        };
        let gateway_suffix = if gateway_failures == 0 {
            String::new()
        } else {
            format!("，{gateway_failures} 个网关账号未处理")
        };
        let detail = format!(
            "{team_now} 移出 {} 个成员{suffix}{gateway_suffix}",
            removed.len()
        );
        st.add_history(
            "批量移出 Team 成员",
            &detail,
            if failed.is_empty() && gateway_failures == 0 {
                "success"
            } else {
                "partial"
            },
            &json!({}),
        );
        ctx.checkpoint(st).await;
    }
    let mother_now = st
        .mother(mother_id)
        .cloned()
        .unwrap_or_else(|| mother.clone());
    let current_len = json::arr(&mother_now, "members").len() as i64;
    let skipped = std::cmp::max(0, current_len - targets.len() as i64);
    let ok_all = failed.is_empty() && gateway_failures == 0;
    let mut message = format!("移出 {} 个成员", removed.len());
    if !failed.is_empty() {
        message.push_str(&format!("，{} 个失败", failed.len()));
    }
    if gateway_failures > 0 {
        message.push_str(&format!("，{gateway_failures} 个网关账号未处理"));
    }
    json!({
        "ok": ok_all,
        "status": if ok_all { 200 } else { 207 },
        "message": message,
        "motherId": json::at(&mother_now, "id").clone(),
        "team": json::at(&mother_now, "team").clone(),
        "removed": removed,
        "failed": failed,
        "skipped": skipped,
    })
}

/// 原 `promoteSelectedTeamMembers`（3365-3412）：手动把选中的 Team 子号提升为所有者。
pub(crate) async fn promote_selected_team_members(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    ids: &[Value],
) -> Value {
    let mother = match st.mother(mother_id) {
        Some(mother) if !json::text(mother, "accountId").is_empty() => mother.clone(),
        _ => {
            return json::fail(400, "workspace_id_required", "workspace_id_required");
        }
    };
    let account_id = json::text(&mother, "accountId");
    let team = json::text(&mother, "team");
    let members_result = query_members_with_managers(ctx, st, mother_id, "").await;
    if !json::ok(&members_result) {
        let status = status_or(json::status(&members_result), 502);
        let message = nonempty_or(
            json::text(&members_result, "message"),
            "workspace_members_refresh_failed",
        );
        return json::fail(status, &message, &message);
    }
    let mut members = json::arr(&members_result, "items").to_vec();
    let clean_ids = {
        let mut list: Vec<String> = Vec::new();
        for id in ids {
            let text = json::text_of(id);
            if !text.is_empty() && !list.contains(&text) {
                list.push(text);
            }
        }
        list
    };
    let selection = policy::select_promotion_targets(&clean_ids, &st.children, &members, &team);
    let skipped = json::arr(&selection, "skipped").to_vec();
    let targets = json::arr(&selection, "targets").to_vec();
    let mut promoted: Vec<Value> = Vec::new();
    let mut failed: Vec<Value> = Vec::new();
    for target in &targets {
        let child = json::at(target, "child").clone();
        let member = json::at(target, "member").clone();
        let child_id = json::text(&child, "id");
        let child_email_value = json::at(&child, "email").clone();
        let member_id_text = json::text(&member, "id");
        let updated = set_workspace_member_role(
            ctx,
            st,
            mother_id,
            &account_id,
            &member_id_text,
            "account-owner",
            &Value::Null,
        )
        .await;
        if !json::ok(&updated) {
            let message = json::text(&updated, "message");
            let reason = if message.is_empty() {
                "owner_role_failed".to_owned()
            } else {
                message
            };
            failed.push(json!({
                "id": json::at(&child, "id").clone(),
                "email": child_email_value,
                "status": json::at(&updated, "status").clone(),
                "reason": reason,
            }));
            continue;
        }
        let query_email = json::text(&child, "email");
        let mut verified: Option<Value> = None;
        let mut verification_error: Option<String> = None;
        for attempt in 0..3 {
            let current = query_members_with_managers(ctx, st, mother_id, &query_email).await;
            if !json::ok(&current) {
                let message = json::text(&current, "message");
                verification_error = Some(if message.is_empty() {
                    "workspace_members_refresh_failed".to_owned()
                } else {
                    message
                });
            } else {
                verified = json::arr(&current, "items")
                    .iter()
                    .find(|item| {
                        json::s(item, "id") == member_id_text && upstream::member_is_active(item)
                    })
                    .cloned();
            }
            let mother_now = st
                .mother(mother_id)
                .cloned()
                .unwrap_or_else(|| mother.clone());
            let is_owner = verified
                .as_ref()
                .is_some_and(|item| upstream::member_is_owner(item, &mother_now));
            if is_owner {
                break;
            }
            if attempt < 2 {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        }
        let mother_now = st
            .mother(mother_id)
            .cloned()
            .unwrap_or_else(|| mother.clone());
        let verified_owner = verified
            .as_ref()
            .is_some_and(|item| upstream::member_is_owner(item, &mother_now));
        if !verified_owner {
            let reason =
                verification_error.unwrap_or_else(|| "owner_role_not_confirmed".to_owned());
            failed.push(json!({
                "id": json::at(&child, "id").clone(),
                "email": child_email_value,
                "status": 202,
                "reason": reason,
            }));
            continue;
        }
        let Some(verified) = verified else {
            continue;
        };
        let verified_id_text = json::text(&verified, "id");
        let verified_id_value = json::at(&verified, "id").clone();
        let verified_role = json::at(&verified, "role").clone();
        let verified_account_user = json::at(&verified, "accountUserId").clone();
        let now = json::now_iso();
        let team_now = st
            .mother(mother_id)
            .map(|mother| json::text(mother, "team"))
            .unwrap_or_default();
        st.update_child(&child_id, |child_state| {
            json::set(child_state, "memberId", verified_id_value);
            if json::truthy(&verified_account_user) {
                json::set(child_state, "accountUserId", verified_account_user);
            }
            json::set(child_state, "memberSnapshot", verified.clone());
            json::set(child_state, "ownerRoleStatus", json!("applied"));
            json::set(child_state, "ownerRoleUpdatedAt", json!(now));
            json::set(child_state, "ownerRoleError", Value::Null);
            json::set(child_state, "joinStatus", json!("owner_confirmed"));
            if let Some(membership) = model::membership_for_mut(child_state, &team_now, true) {
                json::set(membership, "role", verified_role);
                json::set(membership, "memberId", json!(verified_id_text));
                json::set(membership, "ownerRoleStatus", json!("applied"));
                json::set(membership, "joinStatus", json!("owner_confirmed"));
            }
        });
        if let Some(index) = members
            .iter()
            .position(|item| json::s(item, "id") == verified_id_text)
            && let Some(slot) = members.get_mut(index)
        {
            *slot = verified.clone();
        }
        let token_child = st
            .child(&child_id)
            .cloned()
            .unwrap_or_else(|| child.clone());
        let workspace_token = managers::workspace_token_for(&token_child, &account_id)
            .or_else(|| managers::workspace_token_for(&token_child, &team_now));
        if let Some(token) = workspace_token {
            let access = json::text(&token, "accessToken");
            if managers::team_token_details(&access, &account_id).is_some() {
                let child_snapshot = st
                    .child(&child_id)
                    .cloned()
                    .unwrap_or_else(|| child.clone());
                if let Some(mother_mut) = st
                    .mothers
                    .iter_mut()
                    .find(|candidate| json::s(candidate, "id") == mother_id)
                {
                    managers::upsert_team_owner_from_child(
                        mother_mut,
                        &child_snapshot,
                        &account_id,
                        &token,
                    );
                }
            }
        }
        promoted.push(json!({
            "id": json::at(&child, "id").clone(),
            "email": child_email_value,
        }));
    }
    let now = json::now_iso();
    let team_display = st
        .mother(mother_id)
        .map(model::team_display_name)
        .unwrap_or_default();
    let total_members = members.len();
    st.update_mother(mother_id, |mother| {
        json::set(mother, "members", json!(members));
        json::set(
            mother,
            "lastMembersProbe",
            json!({
                "ok": true,
                "status": 200,
                "message": "ok",
                "total": total_members,
            }),
        );
        json::set(mother, "lastWorkspaceSyncAt", json!(now));
    });
    let ok_all = failed.is_empty();
    let detail = format!(
        "{team_display} 成功 {} 个，失败 {} 个，跳过 {} 个",
        promoted.len(),
        failed.len(),
        skipped.len()
    );
    st.add_history(
        "手动设置 Team 所有者",
        &detail,
        if ok_all { "success" } else { "partial" },
        &json!({
            "promoted": promoted.clone(),
            "failed": failed.clone(),
            "skipped": skipped.clone(),
        }),
    );
    ctx.checkpoint(st).await;
    let status = match (promoted.len(), failed.len()) {
        (_, 0) => 200,
        (0, _) => 502,
        _ => 207,
    };
    json!({
        "ok": ok_all,
        "status": status,
        "message": detail,
        "promoted": promoted,
        "failed": failed,
        "skipped": skipped,
        "state": public_state_without_history(st),
    })
}
