//! 邀请、设置席位类型、接受邀请与加入流程
//!
//! 对应原实现 `server/index.mjs`：
//! - `join_workspace` 6085-6334（原 `joinWorkspace`，去掉申请模式与 Sub2API 推送）
//! - `cancel_workspace_invitation` 6336-6351（原 `cancelWorkspaceInvitation`）
//! - `cancel_child_invitation` 6353-6378（原 `cancelChildInvitation`）
//! - `assign_invite_seat_type` 6380-6394（原 `assignInviteSeatType`）
//! - `invite_workspace_member` 6396-6457（原 `inviteWorkspaceMember`）
//! - `accept_workspace_invitation` 6459-6491（原 `acceptWorkspaceInvitation`）

use std::time::Duration;

use serde_json::Value;

use crate::{
    auth,
    core::{Ctx, State},
    json,
    json::{arr, at, flag, lower, now_iso, s, set, text, truthy},
    managers, members, model, policy, sync, upstream,
};

macro_rules! json {
    ($($tokens:tt)+) => {
        serde_json::json!($($tokens)+)
    };
}

const MEMBER_POLL_ATTEMPTS: usize = 8;
const MEMBER_POLL_INTERVAL_MS: u64 = 2500;
const INVITES_PAGE_LIMIT: usize = 100;
const INVITES_MAX_PAGES: usize = 200;
const INVITES_ROUTE: &str = "/backend-api/accounts/{account_id}/invites";
const INVITES_ASSIGN_ROUTE: &str = "/backend-api/accounts/{account_id}/invites/{invite_id}";
const INVITES_ACCEPT_ROUTE: &str = "/backend-api/accounts/{account_id}/invites/accept";

/// 让一个 Free 子号通过管理员邀请加入 Team
pub(crate) async fn join_workspace(
    ctx: &Ctx,
    st: &mut State,
    child_id: &str,
    body: &Value,
    internal: &Value,
) -> Value {
    let mother_id = text(body, "motherId");
    let Some(child_snapshot) = st.child(child_id).cloned() else {
        return json!({ "ok": false, "status": 404, "message": "account_not_found" });
    };
    let Some(mother_snapshot) = st.mother(&mother_id).cloned() else {
        return json!({ "ok": false, "status": 404, "message": "account_not_found" });
    };
    if sync::child_is_banned(&child_snapshot) {
        let reason = text(&child_snapshot, "banReason");
        let message = if reason.is_empty() {
            "账号已封禁，不能再加入 Team".to_owned()
        } else {
            reason
        };
        return json!({
            "ok": false,
            "status": 409,
            "code": "account_banned",
            "message": message,
        });
    }
    if !truthy(at(body, "workspaceId")) {
        return json!({ "ok": false, "status": 400, "message": "workspace_id_required" });
    }
    let requested_workspace_id = text(body, "workspaceId");
    let mother_account_id = text(&mother_snapshot, "accountId");
    if !mother_account_id.is_empty()
        && model::workspace_id_key(&requested_workspace_id)
            != model::configured_team_key(&mother_snapshot)
    {
        return json!({
            "ok": false,
            "status": 409,
            "code": "workspace_mismatch",
            "message": "workspace_id_does_not_match_team",
        });
    }
    let workspace_id = if mother_account_id.is_empty() {
        requested_workspace_id
    } else {
        mother_account_id
    };
    let child_email = lower(&text(&child_snapshot, "email"));
    let mother_team = text(&mother_snapshot, "team");
    let active_remote_member = arr(&mother_snapshot, "members").iter().any(|member| {
        policy::member_is_active(member) && lower(&text(member, "email")) == child_email
    });
    if team_management_account_for(&child_snapshot, &mother_snapshot)
        || active_remote_member
        || model::is_child_member_of_team(&child_snapshot, &mother_team)
    {
        return json!({
            "ok": false,
            "status": 409,
            "code": "already_in_team",
            "message": "该账号已经是此 Team 的所有者或成员，请同步成员或获取 Team 凭据",
        });
    }
    if let Some(conflict) =
        policy::cross_workspace_membership_conflict(&child_snapshot, &mother_snapshot, &st.mothers)
    {
        return json!({
            "ok": false,
            "status": 409,
            "code": "cross_workspace_membership",
            "message": "该账号已属于其他空间，不能加入多个空间",
            "conflictingTeamId": at(&conflict, "teamId").clone(),
            "reason": at(&conflict, "reason").clone(),
        });
    }
    let approve = at(body, "approve").as_bool() != Some(false);
    let refill = approve && flag(internal, "refill");
    if approve && model::seat_claim_for_child(st, &mother_snapshot, &child_snapshot).is_some() {
        return json!({
            "ok": false,
            "status": 409,
            "code": "seat_claim_pending",
            "message": "该账号已有待核验席位占位，请先同步 Team 成员",
        });
    }
    if approve && managers::team_manager_context(st, &mother_id).is_none() {
        let _ =
            managers::recover_team_manager_token(ctx, st, &mother_id, &json!({ "force": true }))
                .await;
    }
    if approve && managers::team_manager_context(st, &mother_id).is_none() {
        return json!({ "ok": false, "status": 400, "message": "workspace_owner_token_required" });
    }
    let mut requested_seat_type = Value::Null;
    let seat_reservations = {
        let from_internal = at(internal, "seatReservations");
        if truthy(from_internal) {
            from_internal.clone()
        } else {
            model::seat_claim_reservations(st, &mother_snapshot)
        }
    };
    if approve {
        if !truthy(at(internal, "selectedSeatType")) {
            let subscription =
                sync::refresh_mother_subscription(ctx, st, &mother_id, &Value::Null).await;
            if !json::ok(&subscription) {
                let status_code: u16 = {
                    let value = json::status(&subscription);
                    if value == 0 { 502 } else { value }
                };
                let message = {
                    let value = text(&subscription, "message");
                    if value.is_empty() {
                        "seat_capacity_unavailable".to_owned()
                    } else {
                        value
                    }
                };
                return json!({
                    "ok": false,
                    "status": status_code,
                    "phase": "seat_capacity",
                    "code": "seat_capacity_unavailable",
                    "message": message,
                });
            }
        }
        let mother_now = st.mother(&mother_id).cloned().unwrap_or(Value::Null);
        requested_seat_type = {
            let selected = at(internal, "selectedSeatType");
            if truthy(selected) {
                selected.clone()
            } else if truthy(at(body, "seatType")) {
                at(body, "seatType").clone()
            } else {
                at(&mother_now, "inviteSeatType").clone()
            }
        };
        let snapshot = sync::seat_admission_snapshot(st, &mother_id);
        let seat_selection =
            policy::select_invite_seat_type(&requested_seat_type, &snapshot, &seat_reservations);
        if !json::ok(&seat_selection) {
            let code = text(&seat_selection, "code");
            let status_code: u16 =
                if code == "seat_type_capacity_exhausted" || code == "seat_capacity_exhausted" {
                    409
                } else {
                    422
                };
            let mut result = json!({
                "ok": false,
                "status": status_code,
                "phase": "seat_capacity",
            });
            merge(&mut result, &seat_selection);
            return result;
        }
    }
    let free_auth = auth::ensure_child_free_auth(
        ctx,
        st,
        child_id,
        &json!({
            "verificationCode": at(body, "verificationCode").clone(),
            "callbackUrl": at(body, "callbackUrl").clone(),
        }),
    )
    .await;
    if !json::ok(&free_auth) {
        let child_now = st.child(child_id).cloned().unwrap_or(Value::Null);
        let status_code: u16 = {
            let value = json::status(&free_auth);
            if value == 0 { 502 } else { value }
        };
        let code = {
            let value = text(&free_auth, "code");
            if value.is_empty() {
                "free_auth_required".to_owned()
            } else {
                value
            }
        };
        let message = {
            let value = text(&free_auth, "message");
            if value.is_empty() {
                "free_auth_required".to_owned()
            } else {
                value
            }
        };
        let auth_url = at(&free_auth, "authUrl");
        return json!({
            "ok": false,
            "status": status_code,
            "phase": "free_auth",
            "code": code,
            "message": message,
            "needsInput": truthy(at(&free_auth, "needsInput")),
            "browserRequired": truthy(at(&free_auth, "browserRequired")),
            "authUrl": if truthy(auth_url) { auth_url.clone() } else { Value::Null },
            "child": model::public_child(&child_now, None),
        });
    }
    let child_now = st.child(child_id).cloned().unwrap_or(Value::Null);
    let pending_invite_id = text(&child_now, "pendingInviteId");
    let pending_workspace_id = text(&child_now, "pendingWorkspaceId");
    let resume_request = !pending_invite_id.is_empty()
        && model::workspace_id_key(&pending_workspace_id) == model::workspace_id_key(&workspace_id);
    let mut payload = json!({
        "id": if pending_invite_id.is_empty() {
            Value::Null
        } else {
            json!(pending_invite_id)
        },
        "resumed": true,
    });
    if !resume_request {
        let device_id = text(body, "deviceId");
        let email = text(&child_now, "email");
        let request_result =
            invite_workspace_member(ctx, st, &mother_id, &workspace_id, &email, &device_id).await;
        payload = if at(&request_result, "payload").is_object() {
            at(&request_result, "payload").clone()
        } else {
            json!({})
        };
        if !json::ok(&request_result) {
            let status_code: u16 = {
                let value = json::status(&request_result);
                if value == 0 { 502 } else { value }
            };
            let code = {
                let value = at(&request_result, "code");
                if truthy(value) {
                    value.clone()
                } else {
                    Value::Null
                }
            };
            return json!({
                "ok": false,
                "status": status_code,
                "phase": "request",
                "code": code,
                "payload": payload,
                "message": at(&request_result, "message").clone(),
                "fallbackToInvite": false,
            });
        }
        if !refill {
            let roster = sync::read_back(ctx, st, &mother_id).await;
            if !json::ok(&roster)
                || !["items", "invitations"].iter().any(|key| {
                    json::arr(&roster, key)
                        .iter()
                        .any(|row| text(row, "email").eq_ignore_ascii_case(&email))
                })
            {
                return json::fail(409, "roster_unconfirmed", "邀请已提交，成员或邀请尚未确认");
            }
        }
        let invite_id = {
            let from_result = text(&request_result, "inviteId");
            if !from_result.is_empty() {
                from_result
            } else {
                first_non_empty(&[
                    text(&payload, "id"),
                    text(&payload, "invite_id"),
                    text(&payload, "inviteId"),
                ])
                .unwrap_or_default()
            }
        };
        let reused = flag(&request_result, "reused");
        let team_name = st
            .mother(&mother_id)
            .map(|mother| text(mother, "team"))
            .unwrap_or_default();
        let email_now = st
            .child(child_id)
            .map(|child| text(child, "email"))
            .unwrap_or_default();
        let detail = if reused {
            format!("{email_now} 复用待处理邀请 {team_name}")
        } else {
            format!("{email_now} 已受邀加入 {team_name}")
        };
        st.update_child(child_id, |child| {
            set(
                child,
                "pendingInviteId",
                if invite_id.is_empty() {
                    Value::Null
                } else {
                    json!(invite_id)
                },
            );
            set(child, "pendingWorkspaceId", json!(workspace_id));
            set(child, "joinStatus", json!("invite_pending"));
        });
        st.add_history("管理员邀请 Team", &detail, "success", &Value::Null);
        ctx.checkpoint(st).await;
    }
    if approve {
        let latest_subscription =
            sync::refresh_mother_subscription(ctx, st, &mother_id, &Value::Null).await;
        let seat_source = json::at(&latest_subscription, "seatSource").clone();
        if !json::ok(&latest_subscription) {
            ctx.checkpoint(st).await;
            let status_code: u16 = {
                let value = json::status(&latest_subscription);
                if value == 0 { 502 } else { value }
            };
            let message = {
                let value = text(&latest_subscription, "message");
                if value.is_empty() {
                    "seat_capacity_unavailable".to_owned()
                } else {
                    value
                }
            };
            return json!({
                "ok": false,
                "status": status_code,
                "phase": "seat_capacity",
                "code": "seat_capacity_unavailable",
                "message": message,
                "request": payload,
            });
        }
        let snapshot = sync::seat_admission_snapshot(st, &mother_id);
        let seat_selection =
            policy::select_invite_seat_type(&requested_seat_type, &snapshot, &seat_reservations);
        if !json::ok(&seat_selection) {
            ctx.checkpoint(st).await;
            let code = text(&seat_selection, "code");
            let status_code: u16 =
                if code == "seat_type_capacity_exhausted" || code == "seat_capacity_exhausted" {
                    409
                } else {
                    422
                };
            let mut result = json!({
                "ok": false,
                "status": status_code,
                "phase": "seat_capacity",
                "request": payload,
            });
            merge(&mut result, &seat_selection);
            return result;
        }
        let seat_type = {
            let value = text(&seat_selection, "seatType");
            if value.is_empty() {
                "default".to_owned()
            } else {
                value
            }
        };
        let mother_now = st.mother(&mother_id).cloned().unwrap_or(Value::Null);
        let child_now = st.child(child_id).cloned().unwrap_or(Value::Null);
        let promote_joined_child = sync::should_promote_joined_child(st, &mother_now, &child_now);
        if model::workspace_id_key(&workspace_id) != model::configured_team_key(&mother_now) {
            return json!({
                "ok": false,
                "status": 409,
                "phase": "seat_capacity",
                "code": "workspace_changed",
                "message": "team_workspace_changed_during_join",
                "request": payload,
            });
        }
        let pending_invite_id = {
            let value = text(&child_now, "pendingInviteId");
            if value.is_empty() { None } else { Some(value) }
        };
        let seat_claim = model::reserve_seat_claim(
            st,
            &mother_id,
            &child_now,
            &seat_type,
            pending_invite_id.as_deref(),
            Some(workspace_id.as_str()),
        );
        reapply_subscription(st, &mother_id);
        ctx.checkpoint(st).await;
        let mother_check = st.mother(&mother_id).cloned().unwrap_or(Value::Null);
        if model::workspace_id_key(&workspace_id) != model::configured_team_key(&mother_check) {
            if let Some(claim) = &seat_claim {
                model::release_seat_claim(st, claim);
            }
            ctx.checkpoint(st).await;
            return json!({
                "ok": false,
                "status": 409,
                "phase": "seat_capacity",
                "code": "workspace_changed",
                "message": "team_workspace_changed_during_join",
                "request": payload,
            });
        }
        let current_invite_id = st
            .child(child_id)
            .map(|child| text(child, "pendingInviteId"))
            .unwrap_or_default();
        let device_id = text(body, "deviceId");
        if seat_type != "default" {
            let assigned = assign_invite_seat_type(
                ctx,
                st,
                &mother_id,
                &workspace_id,
                &current_invite_id,
                &seat_type,
                &device_id,
            )
            .await;
            if !json::ok(&assigned) {
                if let Some(claim) = &seat_claim {
                    model::release_seat_claim(st, claim);
                }
                reapply_subscription(st, &mother_id);
                ctx.checkpoint(st).await;
                let status_code: u16 = {
                    let value = json::status(&assigned);
                    if value == 0 { 502 } else { value }
                };
                let code = {
                    let value = text(&assigned, "code");
                    if value.is_empty() {
                        "seat_assignment_failed".to_owned()
                    } else {
                        value
                    }
                };
                let message = {
                    let value = text(&assigned, "message");
                    if value.is_empty() {
                        "seat_assignment_failed".to_owned()
                    } else {
                        value
                    }
                };
                return json!({
                    "ok": false,
                    "status": status_code,
                    "phase": "seat_assignment",
                    "code": code,
                    "message": message,
                    "inviteId": if current_invite_id.is_empty() {
                        Value::Null
                    } else {
                        json!(current_invite_id)
                    },
                    "request": payload,
                    "seatClaimed": false,
                    "seatType": seat_type,
                });
            }
        }
        let mut approved = if refill {
            crate::refill::update_rotation_progress(
                st,
                &mother_id,
                "approve",
                &json!({
                    "message":"正在接受 Team 邀请", "account":child_email,
                }),
            );
            let response = submit_acceptance(
                ctx,
                st,
                child_id,
                &workspace_id,
                &current_invite_id,
                &device_id,
            )
            .await;
            if let Some(rejected) = acceptance_rejection(&response) {
                rejected
            } else if json::ok(&response) {
                // 接受邀请只预留席位，订阅由补位流程在本次重新授权后确认。
                let now = now_iso();
                if let Some(claim) = &seat_claim {
                    update_seat_claim(
                        st,
                        claim,
                        &json!({
                            "phase":"accepted_pending_sync", "acceptedAt":now, "updatedAt":now,
                            "expiresAt":policy::seat_claim_expires_at("accepted_pending_sync",json::now_ms()),
                        }),
                    );
                }
                st.update_child(child_id, |child| {
                    set(child, "pendingInviteId", Value::Null);
                    set(child, "joinStatus", json!("approved_pending_sync"));
                    set(child, "pendingWorkspaceId", json!(workspace_id));
                });
                ctx.checkpoint(st).await;
                return json!({"ok":true,"accepted":true,"phase":"invite_accept","seatType":seat_type});
            } else {
                let mut unknown = response;
                set(&mut unknown, "acceptAttempted", json!(true));
                unknown
            }
        } else {
            accept_workspace_invitation(
                ctx,
                st,
                &mother_id,
                child_id,
                &workspace_id,
                &current_invite_id,
                &device_id,
            )
            .await
        };
        let approved_invite = text(&approved, "inviteId");
        if !approved_invite.is_empty() {
            st.update_child(child_id, |child| {
                set(child, "pendingInviteId", json!(approved_invite));
            });
        }
        if !json::ok(&approved) {
            let accept_attempted = flag(&approved, "acceptAttempted")
                || text(&approved, "message") == "pending_invite_not_found";
            if accept_attempted && !refill {
                let email_now = st
                    .child(child_id)
                    .map(|child| text(child, "email"))
                    .unwrap_or_default();
                let verified = query_members_with_managers(ctx, st, &mother_id, &email_now).await;
                let accepted_member = if json::ok(&verified) {
                    arr(&verified, "items")
                        .iter()
                        .find(|member| {
                            policy::member_is_active(member)
                                && lower(&text(member, "email")) == lower(&email_now)
                        })
                        .cloned()
                } else {
                    None
                };
                if let Some(member) = accepted_member {
                    let mut updated = approved.clone();
                    set(&mut updated, "ok", json!(true));
                    set(&mut updated, "status", json!(200));
                    set(
                        &mut updated,
                        "message",
                        json!("approved_verified_by_member_sync"),
                    );
                    set(&mut updated, "recovered", json!(true));
                    set(&mut updated, "member", member);
                    approved = updated;
                }
            }
            if !json::ok(&approved) {
                let retained = policy::should_retain_seat_claim(&approved);
                if retained {
                    if let Some(claim) = &seat_claim {
                        let error_message = {
                            let value = text(&approved, "message");
                            if value.is_empty() {
                                format!("http_{}", json::status(&approved))
                            } else {
                                value
                            }
                        };
                        let patch = json!({
                            "phase": "approval_unknown",
                            "updatedAt": now_iso(),
                            "error": error_message,
                        });
                        update_seat_claim(st, claim, &patch);
                    }
                } else if let Some(claim) = &seat_claim {
                    model::release_seat_claim(st, claim);
                }
                reapply_subscription(st, &mother_id);
                ctx.checkpoint(st).await;
                let status_code: u16 = if truthy(at(&approved, "status")) {
                    json::status(&approved)
                } else {
                    502
                };
                let mut result = json!({
                    "ok": false,
                    "status": status_code,
                    "phase": "invite_accept",
                    "request": payload,
                });
                merge(&mut result, &approved);
                set(&mut result, "seatClaimed", json!(retained));
                set(&mut result, "seatType", json!(seat_type));
                return result;
            }
        }
        let child_now = st.child(child_id).cloned().unwrap_or(Value::Null);
        let approved_member = {
            let value = at(&approved, "member");
            if value.is_object() {
                value.clone()
            } else {
                json!({})
            }
        };
        let observed_input = {
            let from_member = at(&approved_member, "seatType");
            if truthy(from_member) {
                from_member.clone()
            } else {
                at(&approved, "seatType").clone()
            }
        };
        let actual_seat_type = policy::observed_seat_type(&observed_input)
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| seat_type.clone());
        let seat_type_mismatch = actual_seat_type != seat_type;
        let timestamp = now_iso();
        if let Some(claim) = &seat_claim {
            let patch = json!({
                "seatType": actual_seat_type,
                "phase": "accepted_pending_sync",
                "acceptedAt": timestamp,
                "expiresAt": policy::seat_claim_expires_at("accepted_pending_sync", json::now_ms()),
                "updatedAt": timestamp,
                "error": Value::Null,
            });
            update_seat_claim(st, claim, &patch);
        }
        let mother_now = st.mother(&mother_id).cloned().unwrap_or(Value::Null);
        let mother_team_now = text(&mother_now, "team");
        let mother_email_now = text(&mother_now, "email");
        let child_email_now = text(&child_now, "email");
        let approved_role = {
            let role = at(&approved_member, "role");
            if truthy(role) {
                role.clone()
            } else {
                json!("standard-user")
            }
        };
        st.update_child(child_id, |child| {
            set(child, "status", json!("active"));
            set(child, "team", json!(mother_team_now));
            if !truthy(at(child, "joinedAt")) {
                set(child, "joinedAt", json!(now_iso()));
            }
            if let Some(membership) = model::membership_for_mut(child, &mother_team_now, true) {
                set(membership, "role", approved_role.clone());
                set(membership, "seatType", json!(actual_seat_type));
            }
        });
        let child_now = st.child(child_id).cloned().unwrap_or(Value::Null);
        let mut accepted_member = approved_member.clone();
        let member_id =
            first_non_empty(&[text(&approved_member, "id"), text(&child_now, "memberId")]);
        let account_user_id = first_non_empty(&[
            text(&approved_member, "accountUserId"),
            text(&child_now, "accountUserId"),
        ]);
        set(
            &mut accepted_member,
            "id",
            member_id.as_ref().map_or(Value::Null, |value| json!(value)),
        );
        set(
            &mut accepted_member,
            "accountUserId",
            account_user_id
                .as_ref()
                .map_or(Value::Null, |value| json!(value)),
        );
        let accepted_email = {
            let value = text(&approved_member, "email");
            if value.is_empty() {
                text(&child_now, "email")
            } else {
                value
            }
        };
        set(&mut accepted_member, "email", json!(accepted_email));
        set(&mut accepted_member, "role", approved_role.clone());
        set(&mut accepted_member, "seatType", json!(actual_seat_type));
        let accepted_member_id = at(&accepted_member, "id").clone();
        let accepted_member_email = lower(&text(&accepted_member, "email"));
        st.update_mother(&mother_id, |mother| {
            let members = json::array_at(mother, "members");
            let position = members.iter().position(|member| {
                (!accepted_member_id.is_null() && at(member, "id") == &accepted_member_id)
                    || lower(&text(member, "email")) == accepted_member_email
            });
            match position {
                Some(index) => {
                    if let Some(existing) = members.get_mut(index)
                        && let Some(patch) = accepted_member.as_object()
                    {
                        for (key, value) in patch {
                            set(existing, key, value.clone());
                        }
                    }
                }
                None => members.push(accepted_member.clone()),
            }
        });
        if let Some(claim) = &seat_claim {
            model::release_seat_claim(st, claim);
        }
        let mother_now = st.mother(&mother_id).cloned().unwrap_or(Value::Null);
        let active_members = arr(&mother_now, "members")
            .iter()
            .filter(|member| policy::member_is_active(member))
            .count();
        let claim_count = model::seat_claim_entries_for_workspace(st, &mother_now).len();
        let used = i64::try_from(active_members + claim_count).unwrap_or(i64::MAX);
        st.update_mother(&mother_id, |mother| {
            set(mother, "used", json!(used));
        });
        let membership_join_status = if seat_type_mismatch {
            "seat_type_mismatch"
        } else if promote_joined_child {
            "approved_pending_owner"
        } else {
            "member_confirmed"
        };
        let membership_owner_role_status = if seat_type_mismatch {
            "skipped"
        } else if promote_joined_child {
            "pending"
        } else {
            "skipped"
        };
        st.update_child(child_id, |child| {
            if let Some(membership) = model::membership_for_mut(child, &mother_team_now, false) {
                set(membership, "joinStatus", json!(membership_join_status));
                set(
                    membership,
                    "ownerRoleStatus",
                    json!(membership_owner_role_status),
                );
            }
            set(child, "joinStatus", json!(membership_join_status));
            set(
                child,
                "ownerRoleStatus",
                json!(membership_owner_role_status),
            );
            set(child, "ownerRoleError", Value::Null);
            set(child, "pendingInviteId", Value::Null);
            set(child, "pendingWorkspaceId", Value::Null);
        });
        reapply_subscription(st, &mother_id);
        ctx.checkpoint(st).await;
        if seat_type_mismatch {
            st.add_history(
                "席位类型不符",
                &format!(
                    "{child_email_now} 已进入 {mother_team_now}，但远端席位为普通席位，未达到请求的高级席位"
                ),
                "error",
                &Value::Null,
            );
            return json!({
                "ok": false,
                "status": 409,
                "phase": "seat_type_mismatch",
                "code": "seat_type_mismatch",
                "inviteId": Value::Null,
                "request": payload,
                "accepted": true,
                "seatClaimed": true,
                "seatType": actual_seat_type,
                "message": "seat_type_mismatch",
            });
        }
        let history_detail = if actual_seat_type == "prolite" {
            format!(
                "{mother_email_now} 已将 {child_email_now} 设为高级席位并同意进入 {mother_team_now}"
            )
        } else {
            format!("{mother_email_now} 已同意 {child_email_now} 以普通席位进入 {mother_team_now}")
        };
        let roster = sync::read_back(ctx, st, &mother_id).await;
        if !json::ok(&roster)
            || !json::arr(&roster, "items").iter().any(|row| {
                upstream::member_is_active(row)
                    && text(row, "email").eq_ignore_ascii_case(&child_email_now)
            })
        {
            return json!({"ok":false,"status":409,"code":"roster_unconfirmed","accepted":true,"message":"邀请已接受，成员尚未确认"});
        }
        st.add_history("接受邀请进入空间", &history_detail, "success", &Value::Null);
        if promote_joined_child {
            let promoted = members::promote_joined_member_to_owner(
                ctx,
                st,
                &mother_id,
                child_id,
                &workspace_id,
            )
            .await;
            if !json::ok(&promoted) {
                let status_code: u16 = {
                    let value = json::status(&promoted);
                    if value == 0 { 502 } else { value }
                };
                let promoted_message = {
                    let value = text(&promoted, "message");
                    if value.is_empty() {
                        "owner_role_failed".to_owned()
                    } else {
                        value
                    }
                };
                let email_now = st
                    .child(child_id)
                    .map(|child| text(child, "email"))
                    .unwrap_or_default();
                let team_now = st
                    .mother(&mother_id)
                    .map(|mother| text(mother, "team"))
                    .unwrap_or_default();
                let at_time = now_iso();
                st.update_child(child_id, |child| {
                    set(child, "joinStatus", json!("owner_role_failed"));
                    set(child, "ownerRoleStatus", json!("failed"));
                    if let Some(membership) = model::membership_for_mut(child, &team_now, false) {
                        set(membership, "joinStatus", json!("owner_role_failed"));
                        set(membership, "ownerRoleStatus", json!("failed"));
                    }
                    set(
                        child,
                        "ownerRoleError",
                        json!({
                            "status": status_code,
                            "message": promoted_message,
                            "at": at_time,
                        }),
                    );
                });
                st.add_history(
                    "设置 Team 所有者",
                    &format!("{email_now} 进入 {team_now} 后提升所有者失败：{promoted_message}"),
                    "error",
                    &Value::Null,
                );
                ctx.checkpoint(st).await;
                return json!({
                    "ok": false,
                    "status": status_code,
                    "phase": "owner_role",
                    "inviteId": Value::Null,
                    "message": promoted_message,
                    "accepted": true,
                    "seatClaimed": true,
                    "seatType": actual_seat_type,
                });
            }
            let email_now = st
                .child(child_id)
                .map(|child| text(child, "email"))
                .unwrap_or_default();
            let team_now = st
                .mother(&mother_id)
                .map(|mother| text(mother, "team"))
                .unwrap_or_default();
            let at_time = now_iso();
            st.update_child(child_id, |child| {
                set(child, "joinStatus", json!("owner_confirmed"));
                set(child, "ownerRoleStatus", json!("applied"));
                if let Some(membership) = model::membership_for_mut(child, &team_now, false) {
                    set(membership, "joinStatus", json!("owner_confirmed"));
                    set(membership, "ownerRoleStatus", json!("applied"));
                    set(membership, "role", json!("account-owner"));
                }
                set(child, "ownerRoleUpdatedAt", json!(at_time));
                set(child, "ownerRoleError", Value::Null);
            });
            st.add_history(
                "设置 Team 所有者",
                &format!("{email_now} 已设置为 {team_now} 所有者"),
                "success",
                &Value::Null,
            );
        }
        let team_auth = auth::acquire_team_json(
            ctx,
            st,
            &mother_id,
            child_id,
            &json!({
                "verificationCode": at(body, "verificationCode").clone(),
                "callbackUrl": at(body, "callbackUrl").clone(),
            }),
        )
        .await;
        if !json::ok(&team_auth) {
            let pending_status = if promote_joined_child {
                "owner_confirmed_token_pending"
            } else {
                "member_confirmed_token_pending"
            };
            let team_now = st
                .mother(&mother_id)
                .map(|mother| text(mother, "team"))
                .unwrap_or_default();
            st.update_child(child_id, |child| {
                set(child, "joinStatus", json!(pending_status));
                if let Some(membership) = model::membership_for_mut(child, &team_now, false) {
                    set(membership, "joinStatus", json!(pending_status));
                    set(membership, "workspaceTokenStatus", json!("pending"));
                }
            });
            ctx.checkpoint(st).await;
            let status_code: u16 = {
                let value = json::status(&team_auth);
                if value == 0 { 502 } else { value }
            };
            let team_message = {
                let value = text(&team_auth, "message");
                if value.is_empty() {
                    "team_token_failed".to_owned()
                } else {
                    value
                }
            };
            let child_now = st.child(child_id).cloned().unwrap_or(Value::Null);
            let team_now = st
                .mother(&mother_id)
                .map(|mother| text(mother, "team"))
                .unwrap_or_default();
            let auth_url = at(&team_auth, "authUrl");
            return json!({
                "ok": false,
                "status": status_code,
                "phase": "team_token",
                "inviteId": Value::Null,
                "message": format!("账号已加入 Team，Team 凭据待完成：{team_message}"),
                "code": at(&team_auth, "code").clone(),
                "needsInput": truthy(at(&team_auth, "needsInput")),
                "browserRequired": truthy(at(&team_auth, "browserRequired")),
                "authUrl": if truthy(auth_url) { auth_url.clone() } else { Value::Null },
                "child": model::public_child(&child_now, Some(&team_now)),
                "accepted": true,
                "seatClaimed": true,
                "seatType": actual_seat_type,
            });
        }
        let team_now = st
            .mother(&mother_id)
            .map(|mother| text(mother, "team"))
            .unwrap_or_default();
        st.update_child(child_id, |child| {
            if let Some(membership) = model::membership_for_mut(child, &team_now, false) {
                set(membership, "workspaceTokenStatus", json!("ready"));
            }
        });
        ctx.checkpoint(st).await;
        let phase = if promote_joined_child {
            "owner_confirmed"
        } else {
            "member_confirmed"
        };
        let free_source = at(&free_auth, "source");
        let free_source_value = if truthy(free_source) {
            free_source.clone()
        } else {
            Value::Null
        };
        return json!({
            "ok": true,
            "phase": phase,
            "inviteId": Value::Null,
            "payload": payload,
            "freeAuth": { "source": free_source_value },
            "teamAuth": team_auth,
            "seatSource": seat_source,
            "accepted": true,
            "seatClaimed": true,
            "seatType": actual_seat_type,
        });
    }
    ctx.checkpoint(st).await;
    let invite_id_value = st
        .child(child_id)
        .map(|child| at(child, "pendingInviteId").clone())
        .unwrap_or(Value::Null);
    json!({
        "ok": true,
        "phase": if approve { "owner_confirmed" } else { "requested" },
        "inviteId": if truthy(&invite_id_value) { invite_id_value } else { Value::Null },
        "payload": payload,
    })
}

/// 用 Team 管理令牌取消指定邮箱的待处理邀请
pub(crate) async fn cancel_workspace_invitation(
    ctx: &Ctx,
    st: &State,
    mother_id: &str,
    child_id: &str,
    workspace_id: &str,
    invite_id: &str,
    device_id: &str,
) -> Value {
    let email = st
        .child(child_id)
        .map(|child| lower(&text(child, "email")))
        .unwrap_or_default();
    if email.is_empty() {
        return json!({
            "ok": false,
            "status": 400,
            "code": "invite_email_required",
            "message": "invite_email_required",
        });
    }
    if st.mother(mother_id).is_none() || workspace_id.is_empty() {
        return json!({
            "ok": false,
            "status": 400,
            "code": "workspace_id_required",
            "message": "workspace_id_required",
        });
    }
    let path = format!(
        "/backend-api/accounts/{}/invites",
        encode_uri_component(workspace_id)
    );
    let mut attempted: Option<Value> = None;
    for manager in managers::team_manager_contexts(st, mother_id, "") {
        let options = json!({
            "accessToken": text(&manager, "accessToken"),
            "method": "DELETE",
            "accountId": workspace_id,
            "targetPath": path,
            "targetRoute": INVITES_ROUTE,
            "body": { "email_address": email },
            "headers": manager_headers(&manager, device_id),
        });
        let mut result = upstream::fetch_chatgpt_json(ctx, &path, &options).await;
        let accepted = json::ok(&result) || json::status(&result) == 404;
        set(&mut result, "ok", json!(accepted));
        set(
            &mut result,
            "inviteId",
            if invite_id.is_empty() {
                Value::Null
            } else {
                json!(invite_id)
            },
        );
        set(&mut result, "email", json!(email));
        let retry = managers::manager_retryable(&result, false);
        attempted = Some(result);
        if !retry {
            break;
        }
    }
    attempted.unwrap_or_else(|| {
        json!({
            "ok": false,
            "status": 401,
            "code": "workspace_owner_token_required",
            "message": "workspace_owner_token_required",
        })
    })
}

/// 取消一个子号的待接受邀请并清理本地邀请状态与席位占位
pub(crate) async fn cancel_child_invitation(
    ctx: &Ctx,
    st: &mut State,
    child_id: &str,
    body: &Value,
) -> Value {
    let Some(child) = st.child(child_id).cloned() else {
        return json!({
            "ok": false,
            "status": 404,
            "code": "child_not_found",
            "message": "child_not_found",
        });
    };
    let requested_mother = text(body, "motherId");
    let claimed_mother = st
        .mothers
        .iter()
        .find(|mother| model::seat_claim_for_child(st, mother, &child).is_some())
        .map(|mother| s(mother, "id").to_owned());
    let child_team_key = model::workspace_id_key(&text(&child, "team"));
    let team_mother = st
        .mothers
        .iter()
        .find(|mother| {
            model::workspace_id_key(&text(mother, "team")) == child_team_key
                || model::workspace_id_key(&text(mother, "accountId")) == child_team_key
        })
        .map(|mother| s(mother, "id").to_owned());
    let mother_id = if !requested_mother.is_empty() && st.mother(&requested_mother).is_some() {
        Some(requested_mother)
    } else {
        claimed_mother.or(team_mother)
    };
    let Some(mother_id) = mother_id else {
        return json!({
            "ok": false,
            "status": 404,
            "code": "team_not_found",
            "message": "team_not_found",
        });
    };
    let Some(mother) = st.mother(&mother_id).cloned() else {
        return json!({
            "ok": false,
            "status": 404,
            "code": "team_not_found",
            "message": "team_not_found",
        });
    };
    let email = lower(&text(&child, "email"));
    let mother_team = text(&mother, "team");
    let active_member = arr(&mother, "members")
        .iter()
        .any(|member| policy::member_is_active(member) && lower(&text(member, "email")) == email);
    if model::is_child_member_of_team(&child, &mother_team) || active_member {
        return json!({
            "ok": false,
            "status": 409,
            "code": "already_in_team",
            "message": "该账号已经是 Team 成员，不能取消邀请",
        });
    }
    let invite_id = {
        let from_body = text(body, "inviteId");
        if !from_body.is_empty() {
            from_body
        } else {
            text(&child, "pendingInviteId")
        }
    };
    if invite_id.is_empty() && text(&child, "joinStatus") != "invite_pending" {
        return json!({
            "ok": false,
            "status": 409,
            "code": "no_pending_invitation",
            "message": "该账号没有待处理的邀请",
        });
    }
    let workspace_id = {
        let from_body = text(body, "workspaceId");
        if !from_body.is_empty() {
            from_body
        } else {
            let from_mother = text(&mother, "accountId");
            if !from_mother.is_empty() {
                from_mother
            } else {
                text(&child, "pendingWorkspaceId")
            }
        }
    };
    let device_id = text(body, "deviceId");
    let result = cancel_workspace_invitation(
        ctx,
        st,
        &mother_id,
        child_id,
        &workspace_id,
        &invite_id,
        &device_id,
    )
    .await;
    if !json::ok(&result) {
        return result;
    }
    let roster = sync::read_back(ctx, st, &mother_id).await;
    if !json::ok(&roster)
        || json::arr(&roster, "invitations")
            .iter()
            .any(|row| text(row, "email").eq_ignore_ascii_case(&text(&child, "email")))
    {
        return json::fail(409, "roster_unconfirmed", "取消邀请已提交，结果尚未确认");
    }
    if let Some(claim) = model::seat_claim_for_child(st, &mother, &child) {
        model::release_seat_claim(st, &claim);
    }
    st.update_child(child_id, |child| {
        set(child, "pendingInviteId", Value::Null);
        set(child, "pendingWorkspaceId", Value::Null);
        set(child, "joinStatus", json!("invite_canceled"));
        if let Some(membership) = model::membership_for_mut(child, &mother_team, false) {
            set(membership, "joinStatus", json!("invite_canceled"));
        }
    });
    let email_now = st
        .child(child_id)
        .map(|child| text(child, "email"))
        .unwrap_or_default();
    st.add_history(
        "取消 Team 邀请",
        &format!("{email_now} 的 {mother_team} 邀请已取消"),
        "success",
        &Value::Null,
    );
    ctx.checkpoint(st).await;
    let mut view = model::public_state(st);
    let _ = json::del(&mut view, "history");
    json!({
        "ok": true,
        "status": 200,
        "message": "invite_canceled",
        "state": view,
    })
}

/// 给已创建的邀请设置非默认席位类型
pub(crate) async fn assign_invite_seat_type(
    ctx: &Ctx,
    st: &State,
    mother_id: &str,
    workspace_id: &str,
    invite_id: &str,
    seat_type: &str,
    device_id: &str,
) -> Value {
    let seat_value = json!(seat_type);
    let normalized_seat = policy::normalize_seat_type(&seat_value, "default");
    let Some(assignment) = policy::invite_seat_assignment_payload(&seat_value) else {
        return json!({
            "ok": true,
            "status": 200,
            "seatAssigned": false,
            "seatType": normalized_seat,
            "skipped": true,
        });
    };
    if invite_id.is_empty() {
        return json!({
            "ok": false,
            "status": 400,
            "code": "invitation_id_required",
            "message": "invitation_id_required",
            "seatAssigned": false,
        });
    }
    let path = format!(
        "/backend-api/accounts/{}/invites/{}",
        encode_uri_component(workspace_id),
        encode_uri_component(invite_id)
    );
    let mut attempted: Option<Value> = None;
    for manager in managers::team_manager_contexts(st, mother_id, "") {
        let options = json!({
            "accessToken": text(&manager, "accessToken"),
            "method": "PATCH",
            "accountId": workspace_id,
            "targetPath": path,
            "targetRoute": INVITES_ASSIGN_ROUTE,
            "body": assignment,
            "headers": manager_headers(&manager, device_id),
        });
        let mut result = upstream::fetch_chatgpt_json(ctx, &path, &options).await;
        let ok = json::ok(&result);
        set(&mut result, "seatAssigned", json!(ok));
        set(&mut result, "seatType", json!(normalized_seat));
        set(
            &mut result,
            "code",
            if ok {
                Value::Null
            } else {
                json!("seat_assignment_failed")
            },
        );
        let retry = managers::manager_retryable(&result, false);
        attempted = Some(result);
        if !retry {
            break;
        }
    }
    attempted.unwrap_or_else(|| {
        json!({
            "ok": false,
            "status": 401,
            "code": "workspace_owner_token_required",
            "message": "workspace_owner_token_required",
            "seatAssigned": false,
        })
    })
}

/// 发送管理员邀请；已有待处理邀请时复用，必要时重列查找邀请 ID
pub(crate) async fn invite_workspace_member(
    ctx: &Ctx,
    st: &State,
    mother_id: &str,
    workspace_id: &str,
    email: &str,
    device_id: &str,
) -> Value {
    let target_email = lower(email);
    if target_email.is_empty() {
        return json!({
            "ok": false,
            "status": 400,
            "message": "invite_email_required",
            "payload": {},
        });
    }
    let target_workspace_id = st
        .mother(mother_id)
        .map(|mother| text(mother, "accountId"))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| workspace_id.trim().to_owned());
    let members = query_members_with_managers(ctx, st, mother_id, &target_email).await;
    if !json::ok(&members) {
        let mut result = members;
        set(&mut result, "payload", json!({}));
        return result;
    }
    let already_member = arr(&members, "items").iter().any(|member| {
        policy::member_is_active(member) && lower(&text(member, "email")) == target_email
    });
    if already_member {
        return json!({
            "ok": false,
            "status": 409,
            "message": "already_workspace_member",
            "payload": {},
        });
    }
    let base = format!(
        "/backend-api/accounts/{}/invites",
        encode_uri_component(&target_workspace_id)
    );
    let mut attempted: Option<Value> = None;
    for manager in managers::team_manager_contexts(st, mother_id, "") {
        let result = invite_with_manager(
            ctx,
            &manager,
            &target_workspace_id,
            &base,
            &target_email,
            device_id,
        )
        .await;
        let retry = managers::manager_retryable(&result, false);
        attempted = Some(result);
        if !retry {
            break;
        }
    }
    attempted.unwrap_or_else(|| {
        json!({
            "ok": false,
            "status": 401,
            "message": "workspace_owner_token_required",
            "payload": {},
        })
    })
}

fn acceptance_rejection(accepted: &Value) -> Option<Value> {
    if at(accepted, "acceptAttempted").as_bool() == Some(false) {
        return Some(accepted.clone());
    }
    let payload = at(accepted, "payload");
    if at(payload, "success").as_bool() == Some(false) {
        let status_code: u16 = if json::ok(accepted) {
            502
        } else {
            let value = json::status(accepted);
            if value == 0 { 502 } else { value }
        };
        let message = {
            let value = text(payload, "message");
            if value.is_empty() {
                "invitation_accept_rejected".to_owned()
            } else {
                value
            }
        };
        return Some(json!({
            "ok": false,
            "status": status_code,
            "upstreamStatus": json::status(accepted),
            "message": message,
            "payload": payload.clone(),
            "acceptAttempted": false,
            "seatAssigned": false,
        }));
    }
    let accepted_status = json::status(accepted);
    if !json::ok(accepted) && matches!(accepted_status, 400 | 401 | 403 | 404 | 422) {
        let mut result = accepted.clone();
        set(&mut result, "acceptAttempted", json!(false));
        set(&mut result, "seatAssigned", json!(false));
        return Some(result);
    }
    None
}

async fn submit_acceptance(
    ctx: &Ctx,
    st: &mut State,
    child_id: &str,
    workspace_id: &str,
    invite_id: &str,
    device_id: &str,
) -> Value {
    if invite_id.is_empty() {
        return json!({
            "ok": false,
            "status": 400,
            "message": "invitation_id_required",
            "acceptAttempted": false,
        });
    }
    let Some(child) = st.child(child_id).cloned() else {
        return json!({
            "ok": false,
            "status": 404,
            "message": "child_not_found",
            "acceptAttempted": false,
        });
    };
    let path = format!(
        "/backend-api/accounts/{}/invites/accept",
        encode_uri_component(workspace_id)
    );
    let request_options = {
        let device = {
            let requested = device_id.trim();
            if !requested.is_empty() {
                requested.to_owned()
            } else {
                let from_child = text(&child, "deviceId");
                if from_child.is_empty() {
                    json::new_id()
                } else {
                    from_child
                }
            }
        };
        json!({
            "accessToken": text(&child, "accessToken"),
            "method": "POST",
            "accountId": workspace_id,
            "targetPath": path,
            "targetRoute": INVITES_ACCEPT_ROUTE,
            "headers": {
                "content-type": "application/json",
                "oai-device-id": device,
                "referer": format!("{}/", upstream::CHATGPT_BASE_URL),
            },
        })
    };
    let mut accepted = upstream::fetch_chatgpt_json(ctx, &path, &request_options).await;
    if json::status(&accepted) == 401 {
        let refreshed =
            auth::ensure_child_free_auth(ctx, st, child_id, &json!({ "forceRefresh": true })).await;
        if json::ok(&refreshed) {
            let access_token = st
                .child(child_id)
                .map(|item| text(item, "accessToken"))
                .unwrap_or_default();
            let mut retry_options = request_options.clone();
            set(&mut retry_options, "accessToken", json!(access_token));
            accepted = upstream::fetch_chatgpt_json(ctx, &path, &retry_options).await;
        } else {
            let mut result = refreshed;
            set(&mut result, "acceptAttempted", json!(false));
            set(&mut result, "seatAssigned", json!(false));
            return result;
        }
    }
    accepted
}

/// 被邀请子号用自己的 Free 令牌接受邀请并轮询成员列表确认
pub(crate) async fn accept_workspace_invitation(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    child_id: &str,
    workspace_id: &str,
    invite_id: &str,
    device_id: &str,
) -> Value {
    let accepted = submit_acceptance(ctx, st, child_id, workspace_id, invite_id, device_id).await;
    if at(&accepted, "acceptAttempted").as_bool() == Some(false) {
        return accepted;
    }
    let child_email = st
        .child(child_id)
        .map(|item| text(item, "email"))
        .unwrap_or_default();
    let child_email_key = lower(&child_email);
    let mut members = Value::Null;
    let mut member: Option<Value> = None;
    for attempt in 0..MEMBER_POLL_ATTEMPTS {
        members = query_members_with_managers(ctx, st, mother_id, &child_email).await;
        member = if json::ok(&members) {
            arr(&members, "items")
                .iter()
                .find(|item| {
                    policy::member_is_active(item) && lower(&text(item, "email")) == child_email_key
                })
                .cloned()
        } else {
            None
        };
        if member.is_some() {
            break;
        }
        if attempt + 1 < MEMBER_POLL_ATTEMPTS {
            tokio::time::sleep(Duration::from_millis(MEMBER_POLL_INTERVAL_MS)).await;
        }
    }
    if let Some(member) = member {
        let seat_type = {
            let value = at(&member, "seatType");
            if truthy(value) {
                value.clone()
            } else {
                Value::Null
            }
        };
        return json!({
            "ok": true,
            "status": 200,
            "member": member,
            "seatType": seat_type,
            "inviteId": invite_id,
            "acceptAttempted": true,
            "seatAssignmentAttempted": false,
            "seatAssigned": false,
            "payload": at(&accepted, "payload").clone(),
        });
    }
    if let Some(rejected) = acceptance_rejection(&accepted) {
        return rejected;
    }
    let payload = at(&accepted, "payload");
    let members_ok = json::ok(&members);
    let message = if members_ok {
        "邀请已接受，等待成员列表确认".to_owned()
    } else {
        let value = text(&members, "message");
        if value.is_empty() {
            "member_verification_failed".to_owned()
        } else {
            value
        }
    };
    json!({
        "ok": false,
        "status": 202,
        "phase": "invite_accept",
        "code": if members_ok { "membership_pending" } else { "member_verification_failed" },
        "message": message,
        "acceptAttempted": true,
        "seatAssignmentAttempted": false,
        "seatAssigned": false,
        "payload": payload.clone(),
    })
}

/// 在已选定的管理者上下文上尝试发邀请（原 `withTeamManager` 循环体）
async fn invite_with_manager(
    ctx: &Ctx,
    manager: &Value,
    workspace_id: &str,
    base: &str,
    target_email: &str,
    device_id: &str,
) -> Value {
    let headers = manager_headers(manager, device_id);
    match list_target_invite(ctx, manager, workspace_id, base, target_email, &headers).await {
        InviteLookup::Failed(error) => return error,
        InviteLookup::Found { invite_id, payload } => {
            return json!({
                "ok": true,
                "status": 200,
                "reused": true,
                "inviteId": invite_id,
                "payload": payload,
            });
        }
        InviteLookup::Missing | InviteLookup::All(_) => {}
    }
    let options = json!({
        "accessToken": text(manager, "accessToken"),
        "method": "POST",
        "accountId": workspace_id,
        "targetPath": base,
        "targetRoute": INVITES_ROUTE,
        "body": {
            "email_addresses": [target_email],
            "role": "standard-user",
            "resend_emails": false,
        },
        "headers": headers.clone(),
    });
    let invited = upstream::fetch_chatgpt_json(ctx, base, &options).await;
    let payload = at(&invited, "payload").clone();
    let failure = policy::invitation_error(&payload);
    let failure_code = text(&failure, "code");
    let failure_message = text(&failure, "message");
    let has_entries = !arr(&failure, "entries").is_empty();
    let payload_rejected = at(&payload, "success").as_bool() == Some(false);
    let rejected = !json::ok(&invited) || payload_rejected || has_entries;
    if rejected {
        let upstream_status = json::status(&invited);
        if (json::ok(&invited) || upstream_status >= 500 || upstream_status == 0)
            && let InviteLookup::Found {
                invite_id,
                payload: found,
            } =
                list_target_invite(ctx, manager, workspace_id, base, target_email, &headers).await
        {
            let mut recovered = invited.clone();
            set(&mut recovered, "ok", json!(true));
            set(&mut recovered, "status", json!(200));
            set(&mut recovered, "reused", json!(true));
            set(&mut recovered, "recovered", json!(true));
            set(&mut recovered, "outcomeUnknown", json!(true));
            set(&mut recovered, "inviteId", json!(invite_id));
            set(&mut recovered, "payload", found);
            return recovered;
        }
        let status_code: u16 = if failure_code == "invite_rate_limited" {
            429
        } else if json::ok(&invited) {
            422
        } else if upstream_status == 0 {
            502
        } else {
            upstream_status
        };
        let mut result = invited.clone();
        set(&mut result, "ok", json!(false));
        set(&mut result, "status", json!(status_code));
        set(&mut result, "upstreamStatus", json!(upstream_status));
        set(
            &mut result,
            "code",
            json!(if failure_code.is_empty() {
                "invitation_rejected".to_owned()
            } else {
                failure_code
            }),
        );
        let invited_message = text(&invited, "message");
        let message = if !failure_message.is_empty() {
            failure_message
        } else if !invited_message.is_empty() {
            invited_message
        } else {
            "invitation_rejected".to_owned()
        };
        set(&mut result, "message", json!(message));
        set(&mut result, "payload", payload);
        return result;
    }
    let invitation = invite_response_rows(&payload).and_then(|rows| {
        rows.iter()
            .find(|item| invite_row_email(item) == target_email)
            .cloned()
    });
    if let Some(invitation) = invitation.as_ref()
        && let Some(invite_id) = invite_row_id(invitation)
    {
        let mut result = invited.clone();
        set(&mut result, "inviteId", json!(invite_id));
        return result;
    }
    if let InviteLookup::Found {
        invite_id,
        payload: found,
    } = list_target_invite(ctx, manager, workspace_id, base, target_email, &headers).await
    {
        let mut recovered = invited.clone();
        set(&mut recovered, "status", json!(200));
        set(&mut recovered, "recovered", json!(true));
        set(&mut recovered, "outcomeUnknown", json!(true));
        set(&mut recovered, "inviteId", json!(invite_id));
        set(&mut recovered, "payload", found);
        return recovered;
    }
    json!({
        "ok": false,
        "status": 502,
        "code": "invitation_not_created_for_target",
        "message": "invitation_not_created_for_target",
        "payload": payload,
    })
}

enum InviteLookup {
    All(Vec<Value>),
    Found { invite_id: String, payload: Value },
    Missing,
    Failed(Value),
}

/// 原 `inviteWorkspaceMember` 里的 `listTargetInvite`
async fn list_target_invite(
    ctx: &Ctx,
    manager: &Value,
    workspace_id: &str,
    base: &str,
    target_email: &str,
    headers: &Value,
) -> InviteLookup {
    let access_token = text(manager, "accessToken");
    let mut pending = Vec::new();
    let mut offset: i64 = 0;
    for page in 0..INVITES_MAX_PAGES {
        let params = format!(
            "include_pending=true&include_requests=false&offset={offset}&limit={INVITES_PAGE_LIMIT}&query={}",
            encode_query_value(target_email)
        );
        let path = format!("{base}?{params}");
        let options = json!({
            "accessToken": access_token,
            "accountId": workspace_id,
            "targetPath": base,
            "targetRoute": INVITES_ROUTE,
            "headers": headers.clone(),
        });
        let listed = upstream::fetch_chatgpt_json(ctx, &path, &options).await;
        if !json::ok(&listed) {
            return InviteLookup::Failed(listed);
        }
        let payload = at(&listed, "payload").clone();
        let Some(rows) = invite_list_rows(&payload) else {
            return InviteLookup::Failed(json!({
                "ok": false,
                "status": 502,
                "message": "invalid_invitation_list",
                "payload": payload,
            }));
        };
        if target_email.is_empty() {
            for row in rows {
                let email = invite_row_email(row);
                if email.is_empty() {
                    return InviteLookup::Failed(json::fail(502, "invalid_invite", "邀请缺少邮箱"));
                }
                pending.push(json!({"email":email,"inviteId":invite_row_id(row)}));
            }
        } else if let Some(existing) = rows
            .iter()
            .find(|item| invite_row_email(item) == target_email)
        {
            return match invite_row_id(existing) {
                Some(invite_id) => InviteLookup::Found {
                    invite_id,
                    payload: existing.clone(),
                },
                None => InviteLookup::Failed(json!({
                    "ok": false,
                    "status": 502,
                    "message": "pending_invitation_id_missing",
                    "payload": existing,
                })),
            };
        }
        offset = offset.saturating_add(i64::try_from(rows.len()).unwrap_or(0));
        let total = payload.get("total").and_then(invite_total_number);
        let complete = rows.is_empty() || total.is_some_and(|value| offset as f64 >= value);
        if complete {
            if target_email.is_empty() {
                if total.is_some_and(|value| offset as f64 != value) {
                    return InviteLookup::Failed(json::fail(
                        502,
                        "incomplete_invites",
                        "邀请列表不完整",
                    ));
                }
                return InviteLookup::All(pending);
            }
            return InviteLookup::Missing;
        }
        if page + 1 == INVITES_MAX_PAGES {
            return InviteLookup::Failed(json!({
                "ok": false,
                "status": 502,
                "message": "invitation_list_incomplete",
                "payload": payload,
            }));
        }
    }
    InviteLookup::Missing
}

pub(crate) async fn pending_invitations(ctx: &Ctx, manager: &Value) -> Result<Vec<Value>, Value> {
    let workspace = text(manager, "accountId");
    let base = format!(
        "/backend-api/accounts/{}/invites",
        encode_uri_component(&workspace)
    );
    let headers = manager_headers(manager, &text(manager, "deviceId"));
    match list_target_invite(ctx, manager, &workspace, &base, "", &headers).await {
        InviteLookup::All(rows) => Ok(rows),
        InviteLookup::Failed(error) => Err(error),
        _ => Err(json::fail(502, "incomplete_invites", "邀请列表不完整")),
    }
}

fn invite_total_number(value: &Value) -> Option<f64> {
    match value {
        Value::Null => Some(0.0),
        Value::String(text) if text.trim().is_empty() => Some(0.0),
        _ => json::num_of(value),
    }
}

fn invite_list_rows(payload: &Value) -> Option<&Vec<Value>> {
    invite_rows_in_order(payload, &["items", "invites", "account_invites"])
}

fn invite_response_rows(payload: &Value) -> Option<&Vec<Value>> {
    invite_rows_in_order(payload, &["account_invites", "items", "invites"])
}

fn invite_rows_in_order<'a>(payload: &'a Value, keys: &[&str]) -> Option<&'a Vec<Value>> {
    for key in keys {
        let value = at(payload, key);
        if truthy(value) {
            return value.as_array();
        }
    }
    None
}

fn invite_row_email(item: &Value) -> String {
    let primary = at(item, "email_address");
    if truthy(primary) {
        return lower(&text(item, "email_address"));
    }
    let secondary = at(item, "email");
    if truthy(secondary) {
        return lower(&text(item, "email"));
    }
    lower(&text(item, "target_email"))
}

fn invite_row_id(item: &Value) -> Option<String> {
    first_non_empty(&[
        text(item, "id"),
        text(item, "invite_id"),
        text(item, "inviteId"),
    ])
}

fn first_non_empty(values: &[String]) -> Option<String> {
    values
        .iter()
        .map(|value| value.trim())
        .find(|value| !value.is_empty())
        .map(str::to_owned)
}

fn manager_headers(manager: &Value, device_id: &str) -> Value {
    let device = {
        let requested = device_id.trim();
        if !requested.is_empty() {
            requested.to_owned()
        } else {
            let from_manager = text(manager, "deviceId");
            if from_manager.is_empty() {
                json::new_id()
            } else {
                from_manager
            }
        }
    };
    let mut headers = serde_json::Map::new();
    headers.insert("content-type".to_owned(), json!("application/json"));
    headers.insert("oai-device-id".to_owned(), json!(device));
    let cookie = text(manager, "cookie");
    if !cookie.is_empty() {
        headers.insert("cookie".to_owned(), json!(cookie));
    }
    Value::Object(headers)
}

async fn query_members_with_managers(ctx: &Ctx, st: &State, mother_id: &str, query: &str) -> Value {
    let account_id = st
        .mother(mother_id)
        .map(|mother| text(mother, "accountId"))
        .unwrap_or_default();
    if account_id.is_empty() {
        return json!({
            "ok": false,
            "status": 400,
            "message": "workspace_id_required",
            "items": [],
            "total": 0,
            "offset": 0,
            "limit": 100,
        });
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
        json!({
            "ok": false,
            "status": 401,
            "message": "workspace_owner_token_required",
            "items": [],
            "total": 0,
            "offset": 0,
            "limit": 100,
        })
    })
}

fn team_management_account_for(child: &Value, mother: &Value) -> bool {
    let email = lower(&text(child, "email"));
    let id = at(child, "id").as_str().unwrap_or("");
    let primary_owner_email = lower(&text(mother, "primaryOwnerEmail"));
    if !email.is_empty() && primary_owner_email == email {
        return true;
    }
    let owners = std::iter::once(mother).chain(arr(mother, "ownerAccounts").iter());
    for owner in owners {
        if !email.is_empty() && lower(&text(owner, "email")) == email {
            return true;
        }
        if !id.is_empty() && at(owner, "linkedFreeAccountId").as_str() == Some(id) {
            return true;
        }
    }
    false
}

fn merge(target: &mut Value, source: &Value) {
    if let (Some(target), Some(source)) = (target.as_object_mut(), source.as_object()) {
        for (key, value) in source {
            target.insert(key.clone(), value.clone());
        }
    }
}

fn reapply_subscription(st: &mut State, mother_id: &str) {
    let subscription = st
        .mother(mother_id)
        .map(|mother| {
            let snapshot = at(mother, "seatSnapshot");
            if truthy(snapshot) {
                snapshot.clone()
            } else {
                at(mother, "subscription").clone()
            }
        })
        .filter(truthy);
    if let Some(subscription) = subscription {
        sync::apply_mother_subscription(st, mother_id, &subscription);
    }
}

fn update_seat_claim(st: &mut State, claim: &Value, patch: &Value) {
    let claim_id = text(claim, "id");
    if claim_id.is_empty() {
        return;
    }
    let Some(fields) = patch.as_object() else {
        return;
    };
    for mother in &mut st.mothers {
        let Some(entries) = mother
            .as_object_mut()
            .and_then(|object| object.get_mut("seatClaims"))
            .and_then(Value::as_array_mut)
        else {
            continue;
        };
        for entry in entries.iter_mut() {
            if text(entry, "id") == claim_id {
                for (key, value) in fields {
                    set(entry, key, value.clone());
                }
            }
        }
    }
}

fn encode_uri_component(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            )
        {
            output.push(char::from(*byte));
        } else {
            output.push_str(&format!("%{byte:02X}"));
        }
    }
    output
}

fn encode_query_value(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'*') {
            output.push(char::from(*byte));
        } else if *byte == b' ' {
            output.push('+');
        } else {
            output.push_str(&format!("%{byte:02X}"));
        }
    }
    output
}
