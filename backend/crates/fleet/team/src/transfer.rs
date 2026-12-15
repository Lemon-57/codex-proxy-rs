//! Team 所有权转移的状态机、候选列表与旧母号转入 RS image 分组。
//!
//! 对应原实现 `server/index.mjs`：
//! - 2798-2815 `transferEmailKey`、`transferCandidatePayload` -> `transfer_email_key`、`transfer_candidate_payload`
//! - 2817-2828 `motherAsTransferManager` -> `mother_as_transfer_manager`
//! - 2830-2877 `ensureTransferSuccessor` -> `ensure_transfer_successor`
//! - 2879-2887 `removeTransferWorkspaceMember` -> `remove_transfer_workspace_member`
//! - 2889-2913 `joinTransferTargetWithManager` -> `join_transfer_target_with_manager`
//! - 2915-2942 `restoreRemovedMother` -> `restore_removed_mother`
//! - 2944-2984 `ensureTransferTargetOwner` -> `ensure_transfer_target_owner`
//! - 2986-3005 `transferOldOwnerSnapshot` -> `transfer_old_owner_snapshot`
//! - 3007-3017 `resolveRsImageGroup` -> `resolve_rs_image_group`
//! - 3019-3094 `pushTransferredOwnerToRs` -> `push_transferred_owner_to_rs`
//! - 3096-3147 `finalizeTeamTransfer` -> `finalize_team_transfer`
//! - 3173-3181 `transferJobStep` -> `transfer_job_step`
//! - 3183-3308 `runTeamTransfer` -> `run_team_transfer`

use serde_json::Value;

use crate::{
    Job, accounts, auth,
    core::{Ctx, State},
    gateway, join, json, managers, members, model, policy, rs, sync, upstream,
};

macro_rules! json {
    ($($value:tt)+) => {
        serde_json::json!($($value)+)
    };
}

/// 原 `transferEmailKey`：邮箱与账号标识统一小写比较。
pub(crate) fn transfer_email_key(value: &str) -> String {
    json::lower(value)
}

/// 原 `transferCandidatePayload`：转移弹窗所需的 Team 与 Free 候选项。
pub(crate) fn transfer_candidate_payload(st: &State) -> Value {
    let teams = st
        .mothers
        .iter()
        .map(|mother| {
            let id = json::text(mother, "id");
            let account_id = json::text(mother, "accountId");
            let identified = json::truthy(json::at(mother, "accountId"));
            json!({
                "id": id,
                "name": model::team_display_name(mother),
                "email": json::text(mother, "email"),
                "accountId": account_id,
                "seats": json::at(mother, "seats").clone(),
                "used": json::at(mother, "used").clone(),
                "identified": identified,
                "manageable": identified && managers::team_has_management_path(st, &json::text(mother, "id")),
            })
        })
        .collect::<Vec<_>>();
    let accounts = policy::transferable_free_accounts(&st.children, &st.mothers)
        .iter()
        .map(policy::public_transfer_candidate)
        .collect::<Vec<_>>();
    json!({ "teams": teams, "accounts": accounts })
}

/// 原 `GET /api/teams/transfer/candidates` 的响应体。
pub(crate) fn transfer_candidates(st: &State) -> Value {
    let payload = transfer_candidate_payload(st);
    json!({
        "ok": true,
        "teams": payload.get("teams").cloned().unwrap_or_else(|| json!([])),
        "accounts": payload.get("accounts").cloned().unwrap_or_else(|| json!([])),
    })
}

/// 原 `motherAsTransferManager`：把选定的管理者令牌套到母号副本上。
pub(crate) fn mother_as_transfer_manager(mother: &Value, manager: &Value) -> Value {
    let mut next = mother.clone();
    json::set(
        &mut next,
        "accessToken",
        first_non_empty(manager, "token", "accessToken").unwrap_or_else(|| serde_json::json!("")),
    );
    json::set(&mut next, "refreshToken", json!(""));
    json::set(&mut next, "idToken", json!(""));
    json::set(
        &mut next,
        "email",
        first_non_empty_single(manager, "email")
            .or_else(|| first_non_empty_single(mother, "email"))
            .unwrap_or_else(|| json!("")),
    );
    json::set(
        &mut next,
        "deviceId",
        first_non_empty_single(manager, "deviceId")
            .or_else(|| first_non_empty_single(mother, "deviceId"))
            .unwrap_or_else(|| json!("")),
    );
    json::set(
        &mut next,
        "cookie",
        first_non_empty_single(manager, "cookie")
            .or_else(|| first_non_empty_single(mother, "cookie"))
            .unwrap_or_else(|| json!("")),
    );
    json::set(&mut next, "ownerAccounts", json!([]));
    next
}

fn first_non_empty(value: &Value, primary: &str, fallback: &str) -> Option<Value> {
    let first = json::at(value, primary);
    if json::truthy(first) {
        return Some(first.clone());
    }
    let second = json::at(value, fallback);
    json::truthy(second).then(|| second.clone())
}

fn first_non_empty_single(value: &Value, key: &str) -> Option<Value> {
    let found = json::at(value, key);
    json::truthy(found).then(|| found.clone())
}

/// 原 `ensureTransferSuccessor`：腾出席位前选出可接管 Team 的所有者。
pub(crate) async fn ensure_transfer_successor(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    old_email: &str,
) -> Value {
    let Some(mother) = st.mother(mother_id).cloned() else {
        return json::fail(404, "", "mother_not_found");
    };
    let old_key = transfer_email_key(old_email);
    let workspace_id = json::text(&mother, "accountId");
    let usable = managers::team_manager_contexts(st, mother_id, old_email);
    if let Some(manager) = usable.first() {
        let token = value_or_empty(json::at(manager, "accessToken"));
        if json::truthy(&token) {
            let email = first_truthy(&[
                json::at(manager, "managerEmail"),
                json::at(manager, "email"),
            ]);
            return json!({
                "ok": true,
                "status": 200,
                "token": token,
                "email": email.cloned().unwrap_or(Value::Null),
                "deviceId": json::at(manager, "deviceId").clone(),
                "cookie": json::at(manager, "cookie").clone(),
            });
        }
    }

    let listed = query_members_with_managers(ctx, st, mother_id, "", "").await;
    if !json::ok(&listed) {
        return json::fail(
            status_or(&listed, 502),
            "",
            &message_or(&listed, "workspace_members_refresh_failed"),
        );
    }

    let mut candidates = json::arr(&listed, "items")
        .iter()
        .filter(|member| {
            upstream::member_is_active(member)
                && !json::text(member, "id").is_empty()
                && transfer_email_key(&json::text(member, "email")) != old_key
        })
        .filter_map(|member| {
            let email_key = transfer_email_key(&json::text(member, "email"));
            let child = st
                .children
                .iter()
                .find(|item| transfer_email_key(&json::text(item, "email")) == email_key)
                .cloned()?;
            (!sync::child_is_banned(&child)).then(|| (member.clone(), child))
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|(_, left), (_, right)| {
        let left_has = managers::workspace_token_for(left, &workspace_id).is_some();
        let right_has = managers::workspace_token_for(right, &workspace_id).is_some();
        right_has.cmp(&left_has)
    });

    for (member, initial_child) in candidates {
        let member_id = json::text(&member, "id");
        let child_id = json::text(&initial_child, "id");
        let child_email = json::text(&initial_child, "email");
        let mother_now = st
            .mother(mother_id)
            .cloned()
            .unwrap_or_else(|| mother.clone());
        let mut owner = member.clone();
        if !upstream::member_is_owner(&member, &mother_now) {
            let updated = members::set_workspace_member_role(
                ctx,
                st,
                mother_id,
                &workspace_id,
                &member_id,
                "account-owner",
                &Value::Null,
            )
            .await;
            if !json::ok(&updated) {
                continue;
            }
            let verified = query_members_with_managers(ctx, st, mother_id, "", &child_email).await;
            let mother_latest = st
                .mother(mother_id)
                .cloned()
                .unwrap_or_else(|| mother.clone());
            let Some(found) = (if json::ok(&verified) {
                json::arr(&verified, "items").iter().find(|item| {
                    json::text(item, "id") == member_id
                        && upstream::member_is_owner(item, &mother_latest)
                })
            } else {
                None
            }) else {
                continue;
            };
            owner = found.clone();
        }

        let child_now = st
            .child(&child_id)
            .cloned()
            .unwrap_or_else(|| initial_child.clone());
        let mut token = managers::workspace_token_for(&child_now, &workspace_id)
            .map(|record| json::text(&record, "accessToken"))
            .unwrap_or_default();
        if token.is_empty() {
            let exchanged = auth::switch_workspace_with_free_recovery(
                ctx,
                st,
                &child_id,
                &workspace_id,
                &Value::Null,
            )
            .await;
            if !json::ok(&exchanged) {
                continue;
            }
            let refreshed = st
                .child(&child_id)
                .cloned()
                .unwrap_or_else(|| child_now.clone());
            token = managers::workspace_token_for(&refreshed, &workspace_id)
                .map(|record| json::text(&record, "accessToken"))
                .unwrap_or_default();
        }
        if token.is_empty() {
            continue;
        }
        let child_latest = st.child(&child_id).cloned().unwrap_or_else(|| {
            let mut fallback = initial_child.clone();
            json::set(&mut fallback, "accessToken", json!(token));
            fallback
        });
        let Some(token_record) = managers::workspace_token_for(&child_latest, &workspace_id) else {
            continue;
        };
        upsert_team_owner(st, mother_id, &child_latest, &workspace_id, &token_record);

        let mother_team = st
            .mother(mother_id)
            .map(|item| json::text(item, "team"))
            .unwrap_or_default();
        st.update_child(&child_id, |child| {
            if let Some(membership) = model::membership_for_mut(child, &mother_team, true) {
                json::set(membership, "role", json!("account-owner"));
                json::set(membership, "joinStatus", json!("owner_confirmed"));
                json::set(membership, "ownerRoleStatus", json!("applied"));
            }
            json::set(child, "joinStatus", json!("owner_confirmed"));
            json::set(child, "ownerRoleStatus", json!("applied"));
            json::set(child, "ownerRoleError", Value::Null);
        });
        update_mother_member(st, mother_id, &owner, &child_email, Some("account-owner"));
        let team_for_history = st
            .mother(mother_id)
            .map(|item| json::text(item, "team"))
            .unwrap_or_default();
        st.add_history(
            "准备 Team 转移",
            &format!("{child_email} 已临时提升为 {team_for_history} 所有者，用于交接空间"),
            "success",
            &Value::Null,
        );
        ctx.checkpoint(st).await;
        let child_final = st.child(&child_id).cloned().unwrap_or(child_latest);
        return json!({
            "ok": true,
            "status": 200,
            "token": token,
            "email": json::at(&child_final, "email").clone(),
            "deviceId": json::at(&child_final, "deviceId").clone(),
            "cookie": json::at(&child_final, "cookie").clone(),
            "childId": child_id,
        });
    }
    json::fail(
        409,
        "no_successor_owner",
        "该 Team 没有可用的其他所有者或本地子号，无法先移出旧母号；请先补位一个可用子号",
    )
}

/// 原 `removeTransferWorkspaceMember`：用指定管理上下文查成员并按邮箱移出。
pub(crate) async fn remove_transfer_workspace_member(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    old_email: &str,
    options: &Value,
) -> Value {
    let exclude = json::text(options, "excludeManagerEmail");
    let listed = query_members_with_managers(ctx, st, mother_id, &exclude, old_email).await;
    if !json::ok(&listed) {
        return json::fail(
            status_or(&listed, 502),
            "",
            &message_or(&listed, "workspace_members_refresh_failed"),
        );
    }
    let target = transfer_email_key(old_email);
    let Some(member) = json::arr(&listed, "items")
        .iter()
        .find(|item| transfer_email_key(&json::text(item, "email")) == target)
        .cloned()
    else {
        return json!({
            "ok": true,
            "status": 200,
            "alreadyRemoved": true,
            "member": null,
        });
    };
    if json::text(&member, "id").is_empty() {
        return json!({
            "ok": true,
            "status": 200,
            "alreadyRemoved": true,
            "member": null,
        });
    }
    let removed = members::remove_workspace_member(ctx, st, mother_id, &member, options).await;
    if !json::ok(&removed) {
        let mut failed = json::fail(
            status_or(&removed, 502),
            "",
            &message_or(&removed, "workspace_member_remove_failed"),
        );
        json::set(&mut failed, "member", member);
        return failed;
    }
    json!({
        "ok": true,
        "status": if json::status(&removed) == 0 { 200 } else { json::status(&removed) },
        "alreadyRemoved": false,
        "member": member,
    })
}

/// 原 `joinTransferTargetWithManager`：由继任所有者邀请、接受并取得 Team 凭据。
pub(crate) async fn join_transfer_target_with_manager(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    child_id: &str,
    manager: &Value,
) -> Value {
    let Some(mother) = st.mother(mother_id).cloned() else {
        return json::fail(404, "", "mother_not_found");
    };
    let Some(child) = st.child(child_id).cloned() else {
        return json::fail(404, "", "child_not_found");
    };
    let workspace_id = json::text(&mother, "accountId");
    let child_email = json::text(&child, "email");
    let manager_device = json::text(manager, "deviceId");
    let invited = join::invite_workspace_member(
        ctx,
        st,
        mother_id,
        &workspace_id,
        &child_email,
        &manager_device,
    )
    .await;
    if !json::ok(&invited) {
        let mut failed = json::fail(
            status_or(&invited, 502),
            "",
            &message_or(&invited, "workspace_invite_failed"),
        );
        json::set(&mut failed, "phase", json!("invite"));
        json::set(
            &mut failed,
            "payload",
            json::at(&invited, "payload").clone(),
        );
        return failed;
    }
    let invite_id = json::text(&invited, "inviteId");
    st.update_child(child_id, |item| {
        json::set(
            item,
            "pendingInviteId",
            if invite_id.is_empty() {
                Value::Null
            } else {
                json!(invite_id)
            },
        );
        json::set(item, "pendingWorkspaceId", json!(workspace_id));
        json::set(item, "joinStatus", json!("invite_pending"));
    });
    ctx.checkpoint(st).await;

    let free_auth = auth::ensure_child_free_auth(ctx, st, child_id, &Value::Null).await;
    if !json::ok(&free_auth) {
        let mut failed = json::fail(
            status_or(&free_auth, 502),
            &text_or(&free_auth, "code", "free_auth_required"),
            &message_or(&free_auth, "free_auth_required"),
        );
        json::set(&mut failed, "phase", json!("free_auth"));
        json::set(
            &mut failed,
            "needsInput",
            json!(json::flag(&free_auth, "needsInput")),
        );
        json::set(
            &mut failed,
            "browserRequired",
            json!(json::flag(&free_auth, "browserRequired")),
        );
        json::set(
            &mut failed,
            "authUrl",
            if json::truthy(json::at(&free_auth, "authUrl")) {
                json::at(&free_auth, "authUrl").clone()
            } else {
                Value::Null
            },
        );
        return failed;
    }

    let accepted = join::accept_workspace_invitation(
        ctx,
        st,
        mother_id,
        child_id,
        &workspace_id,
        &invite_id,
        "",
    )
    .await;
    if !json::ok(&accepted) {
        let mut failed = json::fail(
            status_or(&accepted, 502),
            &text_or(&accepted, "code", ""),
            &message_or(&accepted, "invitation_accept_failed"),
        );
        json::set(&mut failed, "phase", json!("invite_accept"));
        return failed;
    }
    let original_members = mother_members_snapshot(st, mother_id);
    let promoted =
        members::promote_joined_member_to_owner(ctx, st, mother_id, child_id, &workspace_id).await;
    restore_mother_members(st, mother_id, original_members);
    if !json::ok(&promoted) {
        let mut failed = json::fail(
            status_or(&promoted, 502),
            "",
            &message_or(&promoted, "owner_role_failed"),
        );
        json::set(&mut failed, "phase", json!("owner_role"));
        return failed;
    }

    let mut token_result =
        auth::switch_workspace_with_free_recovery(ctx, st, child_id, &workspace_id, &Value::Null)
            .await;
    if !json::ok(&token_result) {
        token_result = auth::acquire_team_json(ctx, st, mother_id, child_id, &Value::Null).await;
    }
    if !json::ok(&token_result) {
        let mut failed = json::fail(
            status_or(&token_result, 502),
            "",
            &message_or(&token_result, "team_token_failed"),
        );
        json::set(&mut failed, "phase", json!("team_token"));
        return failed;
    }
    let child_now = st.child(child_id).cloned().unwrap_or(child);
    let Some(token) = managers::workspace_token_for(&child_now, &workspace_id) else {
        let mut failed = json::fail(502, "", "workspace_token_missing");
        json::set(&mut failed, "phase", json!("team_token"));
        return failed;
    };
    if json::text(&token, "accessToken").is_empty() {
        let mut failed = json::fail(502, "", "workspace_token_missing");
        json::set(&mut failed, "phase", json!("team_token"));
        return failed;
    }
    st.update_child(child_id, |item| {
        json::set(item, "pendingInviteId", Value::Null);
        json::set(item, "pendingWorkspaceId", Value::Null);
    });
    upsert_team_owner(st, mother_id, &child_now, &workspace_id, &token);
    ctx.checkpoint(st).await;
    let member = first_truthy(&[json::at(&accepted, "member"), json::at(&promoted, "member")])
        .cloned()
        .unwrap_or(Value::Null);
    json!({
        "ok": true,
        "status": 200,
        "member": member,
        "token": token,
    })
}

/// 原 `restoreRemovedMother`：加入目标失败后尽力把旧母号加回 Team。
pub(crate) async fn restore_removed_mother(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    manager: &Value,
    old_owner: &Value,
) -> bool {
    let old_email = json::text(old_owner, "email");
    if old_email.is_empty() || json::text(manager, "token").is_empty() {
        return false;
    }
    let Some(mother) = st.mother(mother_id).cloned() else {
        return false;
    };
    let workspace_id = json::text(&mother, "accountId");
    let manager_device = json::text(manager, "deviceId");
    let invited = join::invite_workspace_member(
        ctx,
        st,
        mother_id,
        &workspace_id,
        &old_email,
        &manager_device,
    )
    .await;
    if !json::ok(&invited) {
        return false;
    }
    let invite_id = json::text(&invited, "inviteId");
    let mut temp_child = accounts::child_from_imported_account(&json!({
        "email": old_email,
        "name": first_non_empty_single(old_owner, "name")
            .unwrap_or_else(|| json!(json::text(old_owner, "email"))),
        "password": json::at(old_owner, "password").clone(),
        "totp": json::at(old_owner, "totp").clone(),
        "mailboxUrl": json::at(old_owner, "mailboxUrl").clone(),
        "planType": "free",
        "source": "team_transfer_restore",
    }));
    json::set(&mut temp_child, "transferTransient", json!(true));
    let temp_id = json::text(&temp_child, "id");
    if temp_id.is_empty() {
        return false;
    }
    st.children.push(temp_child);
    let auth_result = auth::ensure_child_free_auth(ctx, st, &temp_id, &Value::Null).await;
    let restored = if json::ok(&auth_result) {
        let accepted = join::accept_workspace_invitation(
            ctx,
            st,
            mother_id,
            &temp_id,
            &workspace_id,
            &invite_id,
            "",
        )
        .await;
        if json::ok(&accepted) {
            let original_members = mother_members_snapshot(st, mother_id);
            let promoted = members::promote_joined_member_to_owner(
                ctx,
                st,
                mother_id,
                &temp_id,
                &workspace_id,
            )
            .await;
            restore_mother_members(st, mother_id, original_members);
            json::ok(&promoted)
        } else {
            false
        }
    } else {
        false
    };
    st.children.retain(|item| json::text(item, "id") != temp_id);
    if !restored {
        return false;
    }
    let team = st
        .mother(mother_id)
        .map(|item| json::text(item, "team"))
        .unwrap_or_default();
    st.add_history(
        "Team 转移回滚",
        &format!("{old_email} 已重新加入 {team} 并恢复所有者"),
        "partial",
        &Value::Null,
    );
    ctx.checkpoint(st).await;
    true
}

/// 原 `ensureTransferTargetOwner`：确认目标成员可见并提升为 Team 所有者。
pub(crate) async fn ensure_transfer_target_owner(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    child_id: &str,
) -> Value {
    let Some(mother) = st.mother(mother_id).cloned() else {
        return json::fail(404, "", "mother_not_found");
    };
    let Some(child) = st.child(child_id).cloned() else {
        return json::fail(404, "", "child_not_found");
    };
    let workspace_id = json::text(&mother, "accountId");
    let child_email = json::text(&child, "email");
    let listed = query_members_with_managers(ctx, st, mother_id, "", &child_email).await;
    if !json::ok(&listed) {
        return json::fail(
            status_or(&listed, 502),
            "",
            &message_or(&listed, "workspace_members_refresh_failed"),
        );
    }
    let email_key = transfer_email_key(&child_email);
    let Some(mut member) = json::arr(&listed, "items")
        .iter()
        .find(|item| {
            upstream::member_is_active(item)
                && transfer_email_key(&json::text(item, "email")) == email_key
        })
        .cloned()
    else {
        return json::fail(404, "", "member_not_found_after_join");
    };
    let member_id = json::text(&member, "id");
    if member_id.is_empty() {
        return json::fail(404, "", "member_not_found_after_join");
    }
    let mother_now = st
        .mother(mother_id)
        .cloned()
        .unwrap_or_else(|| mother.clone());
    if !upstream::member_is_owner(&member, &mother_now) {
        let updated = members::set_workspace_member_role(
            ctx,
            st,
            mother_id,
            &workspace_id,
            &member_id,
            "account-owner",
            &Value::Null,
        )
        .await;
        if !json::ok(&updated) {
            return json::fail(
                status_or(&updated, 502),
                "",
                &message_or(&updated, "owner_role_failed"),
            );
        }
        let mut confirmed = false;
        for attempt in 0..3 {
            let verified = query_members_with_managers(ctx, st, mother_id, "", &child_email).await;
            let mother_latest = st
                .mother(mother_id)
                .cloned()
                .unwrap_or_else(|| mother_now.clone());
            if json::ok(&verified)
                && let Some(found) = json::arr(&verified, "items").iter().find(|item| {
                    upstream::member_is_active(item)
                        && json::text(item, "id") == member_id
                        && upstream::member_is_owner(item, &mother_latest)
                })
            {
                member = found.clone();
                confirmed = true;
                break;
            }
            if attempt < 2 {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        }
        if !confirmed {
            return json::fail(202, "", "owner_role_not_confirmed");
        }
    }

    let mother_now = st
        .mother(mother_id)
        .cloned()
        .unwrap_or_else(|| mother.clone());
    let mother_team = json::text(&mother_now, "team");
    let member_account_user_id = first_truthy(&[json::at(&member, "accountUserId")])
        .cloned()
        .unwrap_or(Value::Null);
    st.update_child(child_id, |item| {
        json::set(item, "team", json!(mother_team));
        json::set(item, "memberId", json!(member_id));
        if json::truthy(&member_account_user_id) {
            json::set(item, "accountUserId", member_account_user_id.clone());
        } else if !json::truthy(json::at(item, "accountUserId")) {
            json::set(item, "accountUserId", Value::Null);
        }
        json::set(item, "memberSnapshot", member.clone());
        if !sync::child_is_banned(item) {
            json::set(item, "status", json!("active"));
        }
        if let Some(membership) = model::membership_for_mut(item, &mother_team, true) {
            json::set(membership, "role", json!("account-owner"));
            json::set(membership, "memberId", json!(member_id));
            json::set(membership, "joinStatus", json!("owner_confirmed"));
            json::set(membership, "ownerRoleStatus", json!("applied"));
        }
        json::set(item, "joinStatus", json!("owner_confirmed"));
        json::set(item, "ownerRoleStatus", json!("applied"));
        json::set(item, "ownerRoleError", Value::Null);
        json::set(item, "ownerRoleUpdatedAt", json!(json::now_iso()));
    });
    update_mother_member(st, mother_id, &member, &child_email, Some("account-owner"));

    let exchanged =
        auth::switch_workspace_with_free_recovery(ctx, st, child_id, &workspace_id, &Value::Null)
            .await;
    if !json::ok(&exchanged) {
        return json::fail(
            status_or(&exchanged, 502),
            "",
            &message_or(&exchanged, "workspace_token_failed"),
        );
    }
    let child_now = st.child(child_id).cloned().unwrap_or(child);
    let Some(token) = managers::workspace_token_for(&child_now, &workspace_id) else {
        return json::fail(502, "", "workspace_token_missing");
    };
    if json::text(&token, "accessToken").is_empty() {
        return json::fail(502, "", "workspace_token_missing");
    }
    upsert_team_owner(st, mother_id, &child_now, &workspace_id, &token);
    ctx.checkpoint(st).await;
    json!({
        "ok": true,
        "status": 200,
        "member": member,
        "token": token,
    })
}

/// 原 `transferOldOwnerSnapshot`：改绑前保存旧母号凭据快照。
pub(crate) fn transfer_old_owner_snapshot(mother: &Value) -> Value {
    let extra = json::at(mother, "extra");
    let primary_email = json::text(mother, "primaryOwnerEmail");
    let email = if primary_email.is_empty() {
        json::text(mother, "email")
    } else {
        primary_email
    };
    let totp = json::text(mother, "totp");
    let totp = if totp.is_empty() {
        json::text(mother, "secret")
    } else {
        totp
    };
    json!({
        "email": email,
        "name": json::text(mother, "name"),
        "password": json::text(mother, "password"),
        "totp": totp,
        "mailboxUrl": json::text(mother, "mailboxUrl"),
        "accessToken": json::text(mother, "accessToken"),
        "refreshToken": json::text(mother, "refreshToken"),
        "idToken": json::text(mother, "idToken"),
        "clientId": json::text(mother, "clientId"),
        "chatgptUserId": json::text(mother, "chatgptUserId"),
        "accountId": json::text(mother, "accountId"),
        "organizationId": json::text(mother, "organizationId"),
        "plan": json::text(mother, "plan"),
        "expiresAt": truthy_or_null(json::at(mother, "expiresAt")),
        "subscriptionExpiresAt": truthy_or_null(json::at(mother, "subscriptionExpiresAt")),
        "extra": if extra.is_object() || extra.is_array() { extra.clone() } else { json!({}) },
    })
}

fn truthy_or_null(value: &Value) -> Value {
    if json::truthy(value) {
        value.clone()
    } else {
        Value::Null
    }
}

/// 原 `resolveRsImageGroup`：旧母号转出后回到 Free 池，取网关分组设置里的 Free 池分组（默认 ChatGPT Image）。
pub(crate) async fn resolve_rs_image_group(ctx: &Ctx, st: &mut State) -> Value {
    match gateway::resolve_groups(ctx, st, false).await {
        Ok(groups) => json!({
            "ok": true,
            "status": 200,
            "groupId": groups.pool.id,
            "groupName": groups.pool.name,
        }),
        Err(error) => error,
    }
}

/// 原 `pushTransferredOwnerToRs`：已退出 Team 的旧母号作为 Free 账号写入网关 Free 池分组。
pub(crate) async fn push_transferred_owner_to_rs(
    ctx: &Ctx,
    st: &mut State,
    old_owner: &Value,
    image_group: &Value,
) -> Value {
    let email = json::text(old_owner, "email");
    if email.is_empty() {
        return rs_push_failure("email_required", "旧母号邮箱缺失");
    }
    if !json::truthy(json::at(old_owner, "refreshToken"))
        && !(json::truthy(json::at(old_owner, "password"))
            && json::truthy(json::at(old_owner, "totp")))
    {
        return rs_push_failure(
            "refresh_token_required",
            "旧母号缺少 refresh token，也没有可用于重新登录的邮箱密码+2FA",
        );
    }
    let name = {
        let name = json::text(old_owner, "name");
        if name.is_empty() { email.clone() } else { name }
    };
    let temp_child = accounts::child_from_imported_account(&json!({
        "email": email,
        "name": name,
        "password": json::at(old_owner, "password").clone(),
        "totp": json::at(old_owner, "totp").clone(),
        "mailboxUrl": json::at(old_owner, "mailboxUrl").clone(),
        "accessToken": json::at(old_owner, "accessToken").clone(),
        "refreshToken": json::at(old_owner, "refreshToken").clone(),
        "idToken": json::at(old_owner, "idToken").clone(),
        "clientId": json::at(old_owner, "clientId").clone(),
        "chatgptUserId": json::at(old_owner, "chatgptUserId").clone(),
        "accountId": json::at(old_owner, "accountId").clone(),
        "organizationId": json::at(old_owner, "organizationId").clone(),
        "planType": "free",
        "source": "team_transfer",
        "status": "login_required",
    }));
    let temp_id = json::text(&temp_child, "id");
    if temp_id.is_empty() {
        return rs_push_failure("temporary_child_invalid", "无法创建旧母号临时记录");
    }
    st.children.push(temp_child);
    st.update_child(&temp_id, |child| {
        json::set(child, "tokenScope", json!("free"));
        json::set(child, "plan", json!("free"));
        json::set(child, "transferTransient", json!(true));
    });
    ctx.checkpoint(st).await;

    let outcome = push_transferred_owner_inner(ctx, st, &temp_id, old_owner, image_group).await;
    st.children.retain(|item| json::text(item, "id") != temp_id);
    ctx.checkpoint(st).await;
    outcome
}

async fn push_transferred_owner_inner(
    ctx: &Ctx,
    st: &mut State,
    temp_id: &str,
    old_owner: &Value,
    image_group: &Value,
) -> Value {
    let Some(child) = st.child(temp_id).cloned() else {
        return rs_push_failure("temporary_child_missing", "旧母号临时记录不存在");
    };
    let needs_refresh = !json::truthy(json::at(&child, "accessToken"))
        || !json::truthy(json::at(&child, "refreshToken"))
        || auth::free_token_needs_refresh(&child, 30_000)
        || model::workspace_id_key(&json::text(&child, "accountId"))
            == model::workspace_id_key(&json::text(old_owner, "accountId"));
    if needs_refresh {
        let _ =
            auth::ensure_child_free_auth(ctx, st, temp_id, &json!({ "forceRefresh": true })).await;
    }
    st.update_child(temp_id, |child| {
        json::set(child, "tokenScope", json!("free"));
        json::set(child, "plan", json!("free"));
        let status = if json::truthy(json::at(child, "accessToken")) {
            "active"
        } else {
            "login_required"
        };
        json::set(child, "status", json!(status));
    });

    let record = rs::rs_record_for_child(st, temp_id, None, "free");
    let owner_emails = rs::team_owner_email_set(st).into_iter().collect::<Vec<_>>();
    let created = rs::create_gateway_account(
        ctx,
        st,
        &record,
        &json!({
            "groupIds": [json::at(image_group, "groupId").clone()],
            "concurrencyLimit": 3,
            "weight": 1,
            "enabled": true,
            "ownerEmails": owner_emails,
        }),
        "free",
        "",
    )
    .await;
    let account_id = if json::truthy(json::at(&created, "accountId")) {
        json::at(&created, "accountId").clone()
    } else {
        Value::Null
    };
    if json::text(&created, "code") == "exists" {
        return json!({
            "ok": true,
            "code": null,
            "state": "exists",
            "rsAccountId": account_id,
            "message": "网关里已有该账号，未重复写入",
            "groupId": json::at(image_group, "groupId").clone(),
            "groupName": json::at(image_group, "groupName").clone(),
        });
    }
    let ok = json::ok(&created);
    json!({
        "ok": ok,
        "code": if ok { Value::Null } else { json!(text_or(&created, "code", "rs_push_failed")) },
        "message": if ok {
            "已放入网关 Free 池分组".to_owned()
        } else {
            message_or(&created, "写入网关失败")
        },
        "state": if ok { "synced" } else { "failed" },
        "rsAccountId": account_id,
        "groupId": json::at(image_group, "groupId").clone(),
        "groupName": json::at(image_group, "groupName").clone(),
    })
}

/// 原 `finalizeTeamTransfer`：改绑本地母号、移出目标子号并把旧母号写入网关 Free 池。
pub(crate) async fn finalize_team_transfer(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    child_id: &str,
    old_owner: &Value,
    image_group: &Value,
) -> Value {
    let Some(mother) = st.mother(mother_id).cloned() else {
        return json::fail(404, "", "mother_not_found");
    };
    let Some(child) = st.child(child_id).cloned() else {
        return json::fail(404, "", "child_not_found");
    };
    let workspace_id = json::text(&mother, "accountId");
    let Some(token) = managers::workspace_token_for(&child, &workspace_id) else {
        return json::fail(502, "", "workspace_token_missing");
    };
    if json::text(&token, "accessToken").is_empty() {
        return json::fail(502, "", "workspace_token_missing");
    }
    let target_email = json::text(&child, "email");
    let target_key = transfer_email_key(&target_email);
    let old_key = transfer_email_key(&json::text(old_owner, "email"));
    upsert_team_owner(st, mother_id, &child, &workspace_id, &token);

    if let Some(index) = st
        .mothers
        .iter()
        .position(|item| json::text(item, "id") == mother_id)
    {
        let Some(mut next) = st.mothers.get(index).cloned() else {
            return json::fail(404, "", "mother_not_found");
        };
        json::set(&mut next, "primaryOwnerEmail", json!(target_email));
        model::promote_primary_owner(&mut next);
        let token_preview = {
            let access = json::text(&next, "accessToken");
            if access.is_empty() {
                json::text(&next, "token")
            } else {
                model::preview(&access)
            }
        };
        json::set(&mut next, "token", json!(token_preview));
        let owners = json::arr(&next, "ownerAccounts")
            .iter()
            .filter(|owner| {
                let email = transfer_email_key(&json::text(owner, "email"));
                !(email == old_key && email != target_key)
            })
            .cloned()
            .collect::<Vec<_>>();
        json::set(&mut next, "ownerAccounts", json!(owners));
        let target_member = json::arr(&next, "members")
            .iter()
            .find(|member| transfer_email_key(&json::text(member, "email")) == target_key)
            .cloned();
        let mut members = json::arr(&next, "members")
            .iter()
            .filter(|member| transfer_email_key(&json::text(member, "email")) != old_key)
            .cloned()
            .collect::<Vec<_>>();
        if let Some(target_member) = target_member {
            let member_id = json::text(&target_member, "id");
            let position = members.iter().position(|member| {
                (!member_id.is_empty() && json::text(member, "id") == member_id)
                    || transfer_email_key(&json::text(member, "email")) == target_key
            });
            let mut next_member = target_member;
            json::set(&mut next_member, "role", json!("account-owner"));
            match position {
                Some(position) if let Some(slot) = members.get_mut(position) => {
                    *slot = next_member;
                }
                _ => members.push(next_member),
            }
        }
        json::set(&mut next, "members", json!(members));
        if let Some(slot) = st.mothers.get_mut(index) {
            *slot = next;
        }
    }
    if let Some(claim) = st
        .mother(mother_id)
        .and_then(|item| model::seat_claim_for_child(st, item, &child))
    {
        model::release_seat_claim(st, &claim);
    }
    let checked_at = json::now_iso();
    let claims = st
        .mother(mother_id)
        .map(|mother| model::seat_claim_entries_for_workspace(st, mother).len())
        .unwrap_or(0);
    if let Some(mother) = mother_mut(st, mother_id) {
        let members = json::arr(mother, "members").to_vec();
        let active = members
            .iter()
            .filter(|member| upstream::member_is_active(member))
            .count();
        json::set(mother, "used", json!(active.saturating_add(claims)));
        json::set(mother, "lastSuccessfulMembersSyncAt", json!(checked_at));
        let snapshot = first_truthy(&[
            json::at(mother, "seatSnapshot"),
            json::at(mother, "subscription"),
        ])
        .cloned()
        .unwrap_or_else(|| json!({}));
        let reconciled = policy::reconcile_member_seat_usage(&snapshot, &members, &checked_at);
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
    }
    st.children
        .retain(|item| json::text(item, "id") != child_id);
    ctx.checkpoint(st).await;

    let rs_push = push_transferred_owner_to_rs(ctx, st, old_owner, image_group).await;
    let rs_ok = json::ok(&rs_push);
    let old_email = json::text(old_owner, "email");
    let team = st
        .mother(mother_id)
        .map(|item| json::text(item, "team"))
        .unwrap_or_default();
    let image_group_name = json::text(image_group, "groupName");
    let stored_group_name = if image_group_name.is_empty() {
        json::text(&rs_push, "groupName")
    } else {
        image_group_name.clone()
    };
    let history_group_name = if image_group_name.is_empty() {
        "image".to_owned()
    } else {
        image_group_name
    };
    let now = json::now_iso();
    let rs_record = json!({
        "ok": rs_ok,
        "state": if json::truthy(json::at(&rs_push, "state")) {
            json::at(&rs_push, "state").clone()
        } else {
            Value::Null
        },
        "rsAccountId": if json::truthy(json::at(&rs_push, "rsAccountId")) {
            json::at(&rs_push, "rsAccountId").clone()
        } else {
            Value::Null
        },
        "groupName": stored_group_name,
        "message": json::text(&rs_push, "message"),
        "at": now.clone(),
    });
    let transfer = json!({
        "at": now,
        "from": if old_email.is_empty() { Value::Null } else { json!(old_email.clone()) },
        "to": if target_email.is_empty() { Value::Null } else { json!(target_email.clone()) },
        "poolAccount": rs_record,
    });
    st.update_mother(mother_id, |item| {
        json::set(item, "lastTransfer", transfer);
    });
    let detail = format!(
        "{} 已由 {} 转移给 {target_email}，旧母号已移出；{}",
        team,
        if old_email.is_empty() {
            "旧母号"
        } else {
            old_email.as_str()
        },
        if rs_ok {
            format!("已放入 RS {history_group_name} 分组")
        } else {
            format!(
                "放入 RS {history_group_name} 分组失败：{}",
                message_or(&rs_push, "rs_push_failed")
            )
        }
    );
    st.add_history(
        "Team 转移",
        &detail,
        if rs_ok { "success" } else { "partial" },
        &Value::Null,
    );
    ctx.checkpoint(st).await;
    json!({
        "ok": true,
        "status": 200,
        "from": if old_email.is_empty() { Value::Null } else { json!(old_email) },
        "to": target_email,
        "team": team,
        "accountId": workspace_id,
        "poolAccount": rs_push,
    })
}

/// 原 `transferJobStep`：记录当前步骤并向统一任务写百分比进度。
pub(crate) fn transfer_job_step(job: &Job, _step: &str, message: &str, progress: u64) {
    job.progress(progress, 100, message);
}

/// 原 `runTeamTransfer`：按原顺序执行转移、失败补救与收尾同步。
pub(crate) async fn run_team_transfer(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    child_id: &str,
    job: &Job,
) -> Value {
    job.progress(2, 100, "已提交 Team 转移任务");
    let Some(mother) = st.mother(mother_id).cloned() else {
        return json::fail(404, "", "mother_not_found");
    };
    let Some(child) = st.child(child_id).cloned() else {
        return json::fail(404, "", "child_not_found");
    };
    if !json::truthy(json::at(&mother, "accountId")) {
        return json::fail(409, "", "team_not_identified");
    }
    if sync::child_is_banned(&child) {
        return json::fail(409, "", "目标 Free 账号已封禁");
    }
    if model::child_has_active_team_membership(&child) {
        return json::fail(409, "", "目标 Free 账号已在其他 Team 中");
    }
    if is_team_management_account(st, &child) {
        return json::fail(409, "", "目标账号已是 Team 所有者");
    }
    if json::text(&child, "email").is_empty() || !policy::transfer_credential_ready(&child) {
        return json::fail(
            409,
            "",
            "目标 Free 账号缺少可用凭据（AT/RT 或邮箱密码+2FA）",
        );
    }
    let old_owner = transfer_old_owner_snapshot(&mother);
    if json::text(&old_owner, "email").is_empty() {
        return json::fail(409, "", "旧母号邮箱缺失");
    }
    if !json::truthy(json::at(&old_owner, "refreshToken"))
        && !(json::truthy(json::at(&old_owner, "password"))
            && json::truthy(json::at(&old_owner, "totp")))
    {
        return json::fail(
            409,
            "refresh_token_required",
            "旧母号缺少 refresh token，也没有邮箱密码+2FA，无法导入 RS image 分组",
        );
    }
    if transfer_email_key(&json::text(&old_owner, "email"))
        == transfer_email_key(&json::text(&child, "email"))
    {
        return json::fail(409, "", "目标账号不能与旧母号相同");
    }

    let mut outcome = execute_team_transfer(ctx, st, mother_id, child_id, &old_owner, job).await;
    if !json::ok(&outcome) {
        let team = st
            .mother(mother_id)
            .map(model::team_display_name)
            .unwrap_or_default();
        let to = st
            .child(child_id)
            .map(|item| json::text(item, "email"))
            .unwrap_or_default();
        let error = rs::redact_message(&message_or(&outcome, "team_transfer_failed"));
        json::set(&mut outcome, "message", json!(error));
        json::set(&mut outcome, "warning", Value::Null);
        st.add_history(
            "Team 转移",
            &format!("{team} 转移给 {to} 失败：{error}"),
            "error",
            &Value::Null,
        );
        ctx.checkpoint(st).await;
    }
    outcome
}

async fn execute_team_transfer(
    ctx: &Ctx,
    st: &mut State,
    mother_id: &str,
    child_id: &str,
    old_owner: &Value,
    job: &Job,
) -> Value {
    let old_email = json::text(old_owner, "email");
    transfer_job_step(job, "rs_group", "正在确认 RS image 分组", 4);
    let image_group = resolve_rs_image_group(ctx, st).await;
    if !json::ok(&image_group) {
        return json::fail(
            status_or(&image_group, 400),
            &text_or(&image_group, "code", ""),
            &format!(
                "RS image 分组不可用：{}",
                message_or(&image_group, "rs_group_lookup_failed")
            ),
        );
    }

    transfer_job_step(job, "prepare", "正在确认 Team 管理凭据", 5);
    let _ = managers::recover_team_manager_token(
        ctx,
        st,
        mother_id,
        &json!({ "force": true, "allowCredentialLogin": true }),
    )
    .await;
    if managers::team_manager_context(st, mother_id).is_none() {
        return json::fail(401, "", "Team 管理凭据不可用，无法转移");
    }

    transfer_job_step(job, "seat_check", "正在检查席位", 10);
    let subscription = sync::refresh_mother_subscription(
        ctx,
        st,
        mother_id,
        &json!({ "allowCredentialLogin": true }),
    )
    .await;
    if !json::ok(&subscription) {
        return json::fail(
            status_or(&subscription, 502),
            "",
            &format!(
                "读取 Team 席位失败：{}",
                message_or(&subscription, "seat_capacity_unavailable")
            ),
        );
    }
    let snapshot = sync::seat_admission_snapshot(st, mother_id);
    let entitled = js_number(json::at(&snapshot, "seatsEntitled"));
    let in_use = js_number(json::at(&snapshot, "seatsInUse"));
    let open_seats = match (entitled, in_use) {
        (Some(entitled), Some(in_use)) => Some(entitled - in_use),
        _ => None,
    };
    let need_remove_first = open_seats.is_some_and(|open| open < 1.0);
    let mut removed_first = false;
    let mut successor: Option<Value> = None;
    let workspace_id = st
        .mother(mother_id)
        .map(|item| json::text(item, "accountId"))
        .unwrap_or_default();

    if need_remove_first {
        transfer_job_step(job, "successor", "席位已满，正在准备接管所有者", 16);
        let picked = ensure_transfer_successor(ctx, st, mother_id, &old_email).await;
        if !json::ok(&picked) {
            return json::fail(
                status_or(&picked, 409),
                &text_or(&picked, "code", ""),
                &message_or(&picked, "no_successor_owner"),
            );
        }
        let successor_email = json::text(&picked, "email");
        transfer_job_step(
            job,
            "remove_old",
            &format!("正在由 {successor_email} 移出旧母号以释放席位"),
            26,
        );
        let removed = remove_transfer_workspace_member(
            ctx,
            st,
            mother_id,
            &old_email,
            &json!({ "excludeManagerEmail": old_email }),
        )
        .await;
        if !json::ok(&removed) {
            return json::fail(
                status_or(&removed, 502),
                "",
                &format!(
                    "移出旧母号失败：{}",
                    message_or(&removed, "workspace_member_remove_failed")
                ),
            );
        }
        successor = Some(picked);
        removed_first = true;
        remove_mother_member_and_recount(st, mother_id, &old_email);
        ctx.checkpoint(st).await;
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }

    if removed_first {
        let child_email = st
            .child(child_id)
            .map(|item| json::text(item, "email"))
            .unwrap_or_default();
        transfer_job_step(
            job,
            "join",
            &format!("正在邀请 {child_email} 进入 Team"),
            40,
        );
        let Some(successor) = successor.as_ref() else {
            return json::fail(409, "no_successor_owner", "该 Team 没有可用的接管所有者");
        };
        let joined =
            join_transfer_target_with_manager(ctx, st, mother_id, child_id, successor).await;
        if !json::ok(&joined) {
            let restored = restore_removed_mother(ctx, st, mother_id, successor, old_owner).await;
            let suffix = if restored {
                "；已尝试把旧母号重新加回 Team"
            } else {
                "；旧母号回滚未完成，请人工核对 Team 成员"
            };
            let mut failed = json::fail(
                status_or(&joined, 502),
                &text_or(&joined, "code", ""),
                &format!(
                    "加入 Team 失败：{}{suffix}",
                    message_or(&joined, "join_failed")
                ),
            );
            json::set(
                &mut failed,
                "needsInput",
                json!(json::flag(&joined, "needsInput")),
            );
            return failed;
        }
    } else {
        let child_email = st
            .child(child_id)
            .map(|item| json::text(item, "email"))
            .unwrap_or_default();
        transfer_job_step(
            job,
            "join",
            &format!("正在邀请 {child_email} 进入 Team"),
            32,
        );
        let joined = join::join_workspace(
            ctx,
            st,
            child_id,
            &json!({
                "motherId": mother_id,
                "workspaceId": workspace_id,
                "pushTeamJson": false,
            }),
            &json!({}),
        )
        .await;
        if !json::ok(&joined) {
            let joined_code = json::text(&joined, "code");
            let seat_failure = json::text(&joined, "phase") == "seat_capacity"
                || [
                    "seat_capacity_exhausted",
                    "seat_capacity_unavailable",
                    "seat_type_capacity_exhausted",
                ]
                .contains(&joined_code.as_str());
            if !seat_failure {
                let mut failed = json::fail(
                    status_or(&joined, 502),
                    &joined_code,
                    &format!("加入 Team 失败：{}", message_or(&joined, "join_failed")),
                );
                json::set(
                    &mut failed,
                    "needsInput",
                    json!(json::flag(&joined, "needsInput")),
                );
                return failed;
            }

            transfer_job_step(job, "successor", "席位仍被占用，正在准备接管所有者", 34);
            let picked = ensure_transfer_successor(ctx, st, mother_id, &old_email).await;
            if !json::ok(&picked) {
                return json::fail(
                    status_or(&picked, 409),
                    &text_or(&picked, "code", ""),
                    &message_or(&picked, "no_successor_owner"),
                );
            }
            let successor_email = json::text(&picked, "email");
            transfer_job_step(
                job,
                "remove_old",
                &format!("正在由 {successor_email} 移出旧母号以释放席位"),
                40,
            );
            let removed = remove_transfer_workspace_member(
                ctx,
                st,
                mother_id,
                &old_email,
                &json!({ "excludeManagerEmail": old_email }),
            )
            .await;
            if !json::ok(&removed) {
                return json::fail(
                    status_or(&removed, 502),
                    "",
                    &format!(
                        "移出旧母号失败：{}",
                        message_or(&removed, "workspace_member_remove_failed")
                    ),
                );
            }
            remove_mother_member_and_recount(st, mother_id, &old_email);
            removed_first = true;
            ctx.checkpoint(st).await;
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            let rejoined =
                join_transfer_target_with_manager(ctx, st, mother_id, child_id, &picked).await;
            if !json::ok(&rejoined) {
                let restored = restore_removed_mother(ctx, st, mother_id, &picked, old_owner).await;
                let suffix = if restored {
                    "；已尝试把旧母号重新加回 Team"
                } else {
                    "；旧母号回滚未完成，请人工核对 Team 成员"
                };
                let mut failed = json::fail(
                    status_or(&rejoined, 502),
                    &text_or(&rejoined, "code", ""),
                    &format!(
                        "加入 Team 失败：{}{suffix}",
                        message_or(&rejoined, "join_failed")
                    ),
                );
                json::set(
                    &mut failed,
                    "needsInput",
                    json!(json::flag(&rejoined, "needsInput")),
                );
                return failed;
            }
        } else {
            transfer_job_step(job, "owner", "正在确认新所有者", 52);
            let owner = ensure_transfer_target_owner(ctx, st, mother_id, child_id).await;
            if !json::ok(&owner) {
                return json::fail(
                    status_or(&owner, 502),
                    "",
                    &format!(
                        "提升所有者失败：{}",
                        message_or(&owner, "owner_role_failed")
                    ),
                );
            }
        }
    }

    transfer_job_step(job, "token", "正在获取新母号 Team 凭据", 66);
    let team_token = st
        .child(child_id)
        .and_then(|child| managers::workspace_token_for(child, &workspace_id));
    let Some(team_token) = team_token else {
        return json::fail(502, "", "新母号 Team 凭据缺失");
    };
    if json::text(&team_token, "accessToken").is_empty() {
        return json::fail(502, "", "新母号 Team 凭据缺失");
    }

    if !removed_first {
        transfer_job_step(job, "remove_old", "正在移出旧母号", 78);
        let removed = remove_transfer_workspace_member(
            ctx,
            st,
            mother_id,
            &old_email,
            &json!({ "excludeManagerEmail": old_email }),
        )
        .await;
        if !json::ok(&removed) {
            return json::fail(
                status_or(&removed, 502),
                "",
                &format!(
                    "新所有者已就绪，但移出旧母号失败：{}",
                    message_or(&removed, "workspace_member_remove_failed")
                ),
            );
        }
        remove_mother_member_and_recount(st, mother_id, &old_email);
        ctx.checkpoint(st).await;
    }

    transfer_job_step(job, "rebind", "正在改绑母号与本地记录", 88);
    let finalized =
        finalize_team_transfer(ctx, st, mother_id, child_id, old_owner, &image_group).await;
    if !json::ok(&finalized) {
        return json::fail(
            status_or(&finalized, 502),
            &text_or(&finalized, "code", ""),
            &message_or(&finalized, "transfer_rebind_failed"),
        );
    }
    let mut warning = String::new();
    if !json::ok(json::at(&finalized, "poolAccount")) {
        warning = format!(
            "Team 已转移，但旧母号放入 RS {} 失败：{}",
            json::text(&image_group, "groupName"),
            message_or(json::at(&finalized, "poolAccount"), "rs_push_failed")
        );
    }
    let synced = sync::sync_mother_workspace(
        ctx,
        st,
        mother_id,
        &json!({ "allowCredentialLogin": false }),
    )
    .await;
    if !json::ok(&synced) {
        let suffix = format!(
            "转移后成员/席位同步暂未完成：{}",
            message_or(&synced, "workspace_sync_failed")
        );
        warning = if warning.is_empty() {
            suffix
        } else {
            format!("{warning}；{suffix}")
        };
    }
    transfer_job_step(
        job,
        "done",
        if warning.is_empty() {
            "Team 转移完成"
        } else {
            "转移完成（部分收尾未完成）"
        },
        100,
    );
    let mut result = finalized;
    json::set(
        &mut result,
        "warning",
        if warning.is_empty() {
            Value::Null
        } else {
            json!(warning)
        },
    );
    result
}

fn first_truthy<'a>(values: &[&'a Value]) -> Option<&'a Value> {
    for value in values {
        if json::truthy(value) {
            return Some(*value);
        }
    }
    None
}

fn mother_mut<'a>(st: &'a mut State, mother_id: &str) -> Option<&'a mut Value> {
    let index = st
        .mothers
        .iter()
        .position(|item| json::text(item, "id") == mother_id)?;
    st.mothers.get_mut(index)
}

fn value_or_empty(value: &Value) -> Value {
    if json::truthy(value) {
        value.clone()
    } else {
        json!("")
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

fn rs_push_failure(code: &str, message: &str) -> Value {
    json!({
        "ok": false,
        "code": code,
        "message": message,
    })
}

fn text_or(result: &Value, key: &str, fallback: &str) -> String {
    let value = json::text(result, key);
    if value.is_empty() {
        fallback.to_owned()
    } else {
        value
    }
}

async fn query_members_with_managers(
    ctx: &Ctx,
    st: &State,
    mother_id: &str,
    exclude_email: &str,
    query: &str,
) -> Value {
    let contexts = managers::team_manager_contexts(st, mother_id, exclude_email);
    let mother = st.mother(mother_id).cloned();
    let mut attempted: Option<Value> = None;
    for manager in contexts {
        let manager_mother = mother.as_ref().map_or(manager.clone(), |mother| {
            mother_as_transfer_manager(mother, &manager)
        });
        let result = upstream::query_all_workspace_members(ctx, &manager_mother, query).await;
        let retry = matches!(json::status(&result), 401 | 403);
        attempted = Some(result);
        if !retry {
            break;
        }
    }
    attempted.unwrap_or_else(|| json::fail(401, "", "workspace_owner_token_required"))
}

fn upsert_team_owner(
    st: &mut State,
    mother_id: &str,
    child: &Value,
    workspace_id: &str,
    token: &Value,
) {
    let Some(index) = st
        .mothers
        .iter()
        .position(|item| json::text(item, "id") == mother_id)
    else {
        return;
    };
    if let Some(mother) = st.mothers.get_mut(index) {
        managers::upsert_team_owner_from_child(mother, child, workspace_id, token);
    }
}

fn update_mother_member(
    st: &mut State,
    mother_id: &str,
    member: &Value,
    child_email: &str,
    role: Option<&str>,
) {
    let Some(index) = st
        .mothers
        .iter()
        .position(|item| json::text(item, "id") == mother_id)
    else {
        return;
    };
    let member_id = json::text(member, "id");
    let wanted_email = transfer_email_key(child_email);
    let Some(mut rows) = st
        .mothers
        .get(index)
        .map(|mother| json::arr(mother, "members").to_vec())
    else {
        return;
    };
    let position = rows.iter().position(|item| {
        (!member_id.is_empty() && json::text(item, "id") == member_id)
            || (!wanted_email.is_empty()
                && transfer_email_key(&json::text(item, "email")) == wanted_email)
    });
    let mut next = position
        .and_then(|position| rows.get(position).cloned())
        .unwrap_or_else(|| json!({}));
    if let (Some(target), Some(source)) = (next.as_object_mut(), member.as_object()) {
        for (key, value) in source {
            target.insert(key.clone(), value.clone());
        }
    }
    if let Some(role) = role {
        json::set(&mut next, "role", json!(role));
    }
    match position {
        Some(position) if let Some(slot) = rows.get_mut(position) => {
            *slot = next;
        }
        _ => rows.push(next),
    }
    if let Some(mother) = st.mothers.get_mut(index) {
        json::set(mother, "members", json!(rows));
    }
}

fn mother_members_snapshot(st: &State, mother_id: &str) -> Option<Value> {
    st.mother(mother_id)
        .and_then(|mother| mother.get("members").cloned())
}

fn restore_mother_members(st: &mut State, mother_id: &str, snapshot: Option<Value>) {
    let Some(index) = st
        .mothers
        .iter()
        .position(|item| json::text(item, "id") == mother_id)
    else {
        return;
    };
    match snapshot {
        Some(members) => {
            if let Some(mother) = st.mothers.get_mut(index) {
                json::set(mother, "members", members);
            }
        }
        None => {
            if let Some(mother) = st.mothers.get_mut(index) {
                json::del(mother, "members");
            }
        }
    }
}

fn remove_mother_member_and_recount(st: &mut State, mother_id: &str, email: &str) {
    let key = transfer_email_key(email);
    let Some(index) = st
        .mothers
        .iter()
        .position(|item| json::text(item, "id") == mother_id)
    else {
        return;
    };
    let rows = st
        .mothers
        .get(index)
        .map(|mother| json::arr(mother, "members"))
        .unwrap_or(&[])
        .iter()
        .filter(|member| transfer_email_key(&json::text(member, "email")) != key)
        .cloned()
        .collect::<Vec<_>>();
    let claims = st
        .mothers
        .get(index)
        .map(|mother| model::seat_claim_entries_for_workspace(st, mother).len())
        .unwrap_or(0);
    let active = rows
        .iter()
        .filter(|member| upstream::member_is_active(member))
        .count();
    if let Some(mother) = st.mothers.get_mut(index) {
        json::set(mother, "members", json!(rows));
        json::set(mother, "used", json!(active.saturating_add(claims)));
    }
}

fn is_team_management_account(st: &State, child: &Value) -> bool {
    let identities = policy::team_management_identities(&st.mothers);
    let email = transfer_email_key(&json::text(child, "email"));
    let child_id = json::text(child, "id");
    (!email.is_empty()
        && json::arr(&identities, "emails")
            .iter()
            .any(|item| transfer_email_key(&json::text_of(item)) == email))
        || (!child_id.is_empty()
            && json::arr(&identities, "ids")
                .iter()
                .any(|item| json::text_of(item) == child_id))
}

fn js_number(value: &Value) -> Option<f64> {
    match value {
        Value::Null => Some(0.0),
        Value::Number(number) => number.as_f64().filter(|number| number.is_finite()),
        Value::Bool(value) => Some(if *value { 1.0 } else { 0.0 }),
        Value::String(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                Some(0.0)
            } else {
                trimmed
                    .parse::<f64>()
                    .ok()
                    .filter(|number| number.is_finite())
            }
        }
        Value::Array(items) => match items.len() {
            0 => Some(0.0),
            1 => items.first().and_then(js_number),
            _ => None,
        },
        Value::Object(_) => None,
    }
}
